//! Validation of a definition file: [`check`] turns its text into a
//! [`Definition`] and [`Issue`]s, each with a JSON pointer into the file.
//!
//! Errors reject the definition; warnings let it load (an unknown primitive
//! or action renders as a placeholder). Every `$.` and `item.` path in
//! bindings, conditions, interpolations, action arguments and template
//! matches is resolved against the data model ([`super::data`]); a path
//! that does not resolve is a warning naming the nearest valid key, since
//! it evaluates to `null` rather than failing.

use std::collections::HashSet;

use schemars::{JsonSchema, schema_for};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::action::{self, ActionProp, ActionSpec, ArgKind, ItemDefault};
use super::data::{self, Miss, MissReason, Shape};
use super::model::*;
use super::path::{self, Path, Root, Segment};
use super::shortcut;
use super::{DATA_ROOTS, DataUses, Definition, Node, NodeKind, PRIMITIVES, Template};
use crate::engine::ActionKind;

/// Fields of the data model that were removed, below `$`, with what to
/// use instead: whether an action can run is `$.actions.<name>`, from
/// the engine's guards. A definition that reads one is an error.
pub const REMOVED_FIELDS: &[(&str, &str)] = &[
    ("session.can_send", "$.actions.send_prompt.enabled"),
    ("session.can_dequeue", "$.actions.dequeue.enabled"),
    (
        "session.can_abort",
        "$.actions.abort.enabled (and `$.current.streaming`: a run to interrupt)",
    ),
    ("session.can_set_model", "$.actions.set_model.enabled"),
    ("session.can_set_thinking", "$.actions.set_thinking.enabled"),
    ("app.nav.can_go_back", "$.actions.go_back.enabled"),
    ("app.nav", "$.actions.go_back.enabled"),
];

/// The keys `p` starts with, up to its first index.
fn key_prefix(p: &Path) -> Vec<&str> {
    p.segments
        .iter()
        .map_while(|s| match s {
            Segment::Key(k) => Some(k.as_str()),
            Segment::Index(_) => None,
        })
        .collect()
}

/// Primitives that take `children` (a test checks them against the
/// schema's node types).
pub(super) const CONTAINERS: &[&str] = &[
    "row",
    "column",
    "scroll",
    "sheet",
    "toast",
    "toast_stack",
    "pressable",
    "collapsible",
    "for_each",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The definition is rejected.
    Error,
    /// The definition loads, but this part of it may not do what was
    /// meant: an unknown primitive or action renders as a placeholder, a
    /// path that does not resolve evaluates to `null`, a prop without
    /// effect is ignored.
    Warning,
}

/// One validation finding.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Issue {
    pub severity: Severity,
    /// JSON pointer (RFC 6901) into the definition file.
    pub pointer: String,
    pub message: String,
    /// What would have been valid here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
}

/// Result of [`check`].
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    /// Present when there are no errors (warnings allowed).
    pub definition: Option<Definition>,
    pub issues: Vec<Issue>,
}

impl Checked {
    pub fn ok(&self) -> bool {
        self.definition.is_some()
    }
    pub fn errors(&self) -> impl Iterator<Item = &Issue> {
        self.issues.iter().filter(|i| i.severity == Severity::Error)
    }
    /// Machine-readable report (`babysit-app ui check --json`).
    pub fn to_json(&self) -> Value {
        json!({
            "ok": self.ok(),
            "errors": self.issues.iter().filter(|i| i.severity == Severity::Error).collect::<Vec<_>>(),
            "warnings": self.issues.iter().filter(|i| i.severity == Severity::Warning).collect::<Vec<_>>(),
        })
    }
}

fn escape(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

struct Checker {
    issues: Vec<Issue>,
    uses: DataUses,
    /// The keys bound so far (canonical form, pointer), to find a key
    /// bound twice.
    shortcuts: Vec<(String, String)>,
    /// Every valid action checked in the layout or template being
    /// checked, with its pointer ([`check()`] takes them after each): their
    /// `input` and `$.input.<id>` references are checked once the inputs
    /// of the layout (and template) are known.
    /// Every action prop passes through [`Checker::action`], so none is
    /// missed, wherever it sits (a menu entry, a shortcut, a node).
    actions: Vec<(String, ActionSpec)>,
    /// Checking the children of a `toast_stack`: a toast in its
    /// `for_each` is one per element, not one inside a template.
    in_toast_stack: bool,
}

/// What runs an action, which decides the defaults it can rely on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunBy {
    /// A node, a menu entry or a shortcut.
    Node,
    /// A textarea of the layout (its `submit`, `change` or `keys`):
    /// `send_prompt` sends its text by default.
    Textarea,
}

/// Where a node tree lives: the main layout (no `item`) or a template (or
/// a menu entry's `for_each`), whose `item` has one of the given shapes.
#[derive(Clone, Copy)]
enum Ctx<'a> {
    Layout,
    Template(Item<'a>),
}

/// What `item` is in a template: one of `shapes` (unchecked when empty),
/// `what` names it in messages. `each`: an element of a `for_each` (or a
/// menu entry's), not a list item.
#[derive(Clone, Copy)]
struct Item<'a> {
    shapes: &'a [&'a Shape],
    what: &'a str,
    each: bool,
}

impl Ctx<'_> {
    fn in_template(self) -> bool {
        matches!(self, Ctx::Template(_))
    }

    /// Inside a `for_each`.
    fn in_each(self) -> bool {
        matches!(self, Ctx::Template(Item { each: true, .. }))
    }
}

/// The shape of an entry of the list at path `list` (a menu's `for_each`),
/// if it resolves.
fn list_entry<'a>(list: &str, ctx: Ctx<'a>) -> Option<&'a Shape> {
    let p = Path::parse(list).ok()?;
    let list = match (&p.root, ctx) {
        (Root::Data, _) => data::at(&[data::shape()], &p.segments),
        (Root::Item, Ctx::Template(item)) => data::at(item.shapes, &p.segments),
        (Root::Item, Ctx::Layout) => None,
    }?;
    Some(list.items())
}

/// The shapes of list items of kind `kind` (`*`: any).
fn item_kinds(kind: &str) -> Vec<&'static Shape> {
    data::list_items()
        .iter()
        .flat_map(|items| items.variants(kind))
        .collect()
}

/// The kinds of the list item `shapes` without a `key` (whose items the
/// window cannot tell apart: a textarea in their template would be one
/// field for all of them).
fn keyless_kinds<'a>(shapes: &[&'a Shape]) -> Vec<&'a str> {
    shapes
        .iter()
        .filter(|s| s.at(&[Segment::Key("key".into())]).is_none())
        .map(|s| match s {
            Shape::Object { kind: Some(k), .. } => k.as_str(),
            _ => "?",
        })
        .collect()
}

/// Every kind of list item.
fn known_kinds() -> Vec<&'static str> {
    let mut kinds: Vec<&str> = item_kinds("*")
        .into_iter()
        .filter_map(|s| match s {
            Shape::Object { kind: Some(k), .. } => Some(k.as_str()),
            _ => None,
        })
        .collect();
    kinds.sort_unstable();
    kinds.dedup();
    kinds
}

/// `root` and `segments` as path text.
fn path_text(root: &Root, segments: &[Segment]) -> String {
    let mut s = match root {
        Root::Data => "$".to_owned(),
        Root::Item => "item".to_owned(),
    };
    for seg in segments {
        match seg {
            Segment::Key(k) => {
                s.push('.');
                s.push_str(k);
            }
            Segment::Index(i) => s.push_str(&format!("[{i}]")),
        }
    }
    s
}

impl Checker {
    /// Checks the entries of a `menu_button`, a `context_menu` or a
    /// `long_press_menu` at `ptr`.
    /// Returns false when an action is unknown.
    fn menu_entries(&mut self, ptr: &str, items: &[MenuEntry], ctx: Ctx<'_>) -> bool {
        let mut ok = true;
        for (i, e) in items.iter().enumerate() {
            let ep = format!("{ptr}/{i}");
            let kinds = [e.label.is_some(), e.header.is_some(), e.separator]
                .iter()
                .filter(|x| **x)
                .count();
            if kinds != 1 {
                self.error(
                    &ep,
                    "a menu entry is one of: `label` (an item), `header` or `separator`",
                    None,
                );
            } else if e.separator || e.header.is_some() {
                // What only items use (a header repeats per `for_each`
                // element; a separator does not).
                let what = if e.separator { "separator" } else { "header" };
                let ignored = [
                    ("action", e.action.is_some()),
                    ("checked", e.checked.is_some()),
                    ("for_each", e.separator && e.for_each.is_some()),
                ];
                for (k, _) in ignored.into_iter().filter(|(_, set)| *set) {
                    self.warning(
                        &format!("{ep}/{k}"),
                        format!("a `{what}` entry ignores `{k}`"),
                        Some("`action` and `checked` on a `label` entry".into()),
                    );
                }
            }
            if let Some(f) = &e.for_each {
                self.list_path(&format!("{ep}/for_each"), f, ctx, false);
            }
            // In a `for_each` entry, `item` is an entry of its list.
            let entry = e.for_each.as_deref().and_then(|f| list_entry(f, ctx));
            let entries = entry.as_slice();
            let what = format!("an entry of `{}`", e.for_each.as_deref().unwrap_or(""));
            let ectx = if e.for_each.is_some() {
                Ctx::Template(Item {
                    shapes: entries,
                    what: &what,
                    each: true,
                })
            } else {
                ctx
            };
            for (k, s) in [("label", &e.label), ("header", &e.header)] {
                if let Some(s) = s {
                    self.template_string(&format!("{ep}/{k}"), s, ectx);
                }
            }
            if let Some(c) = &e.checked {
                self.condition(&format!("{ep}/checked"), c, ectx);
            }
            if let Some(c) = &e.visible {
                self.condition(&format!("{ep}/visible"), c, ectx);
            }
            if let Some(g) = &e.group {
                if e.for_each.is_some() && e.label.is_some() {
                    self.path(&format!("{ep}/group"), g, ectx, false);
                } else {
                    self.warning(
                        &format!("{ep}/group"),
                        "`group` applies to a `label` entry with `for_each`; ignored",
                        Some("`group` with `for_each` and `label`".into()),
                    );
                }
            }
            if let Some(a) = &e.action {
                ok &= self.action(&format!("{ep}/action"), a, ectx, RunBy::Node);
            }
        }
        ok
    }

    /// A prop that is shown as written: `{{ path }}` in it would appear
    /// literally.
    fn static_text(&mut self, pointer: &str, text: &str) {
        if text.contains("{{") {
            self.error(
                pointer,
                "this text is not interpolated; `{{ path }}` would show literally",
                Some("plain text".into()),
            );
        }
    }

    fn error(&mut self, pointer: &str, message: impl Into<String>, expected: Option<String>) {
        self.issues.push(Issue {
            severity: Severity::Error,
            pointer: pointer.to_owned(),
            message: message.into(),
            expected,
        });
    }
    fn warning(&mut self, pointer: &str, message: impl Into<String>, expected: Option<String>) {
        self.issues.push(Issue {
            severity: Severity::Warning,
            pointer: pointer.to_owned(),
            message: message.into(),
            expected,
        });
    }

    /// Checks a path; `whole`: its value is shown or copied as a whole (see
    /// [`DataUses`]).
    fn check_path(&mut self, ptr: &str, p: &Path, ctx: Ctx<'_>, whole: bool) {
        if p.root == Root::Data {
            let keys = key_prefix(p);
            if let Some((old, new)) = REMOVED_FIELDS
                .iter()
                .find(|(old, _)| keys.starts_with(&old.split('.').collect::<Vec<_>>()))
            {
                self.error(
                    ptr,
                    format!("`$.{old}` was removed: use `{new}`"),
                    Some(format!("`{new}`")),
                );
                return;
            }
            if let ["actions", name, ..] = keys.as_slice()
                && !ActionKind::ALL.iter().any(|k| k.name() == *name)
            {
                let names: Vec<String> = ActionKind::ALL
                    .iter()
                    .map(|k| k.name().to_owned())
                    .collect();
                let hint = data::nearest(name, &names)
                    .map(|n| format!("; did you mean `{n}`?"))
                    .unwrap_or_default();
                self.warning(
                    ptr,
                    format!(
                        "`$.actions.{name}`: the engine has no action `{name}`{hint} \
                         (it evaluates to null)"
                    ),
                    Some("`$.actions.<an engine action>`, e.g. `$.actions.send_prompt`".into()),
                );
                self.uses.note(p, whole);
                return;
            }
        }
        self.uses.note(p, whole);
        match p.root {
            Root::Item if !ctx.in_template() => self.error(
                ptr,
                "`item` is only available inside templates",
                Some(format!(
                    "a path starting with `$.` ({})",
                    DATA_ROOTS.join(", ")
                )),
            ),
            Root::Data => match p.first_key() {
                Some(k) if DATA_ROOTS.contains(&k) => {}
                other => self.error(
                    ptr,
                    format!("unknown data root `{}`", other.unwrap_or("")),
                    Some(
                        DATA_ROOTS
                            .iter()
                            .map(|r| format!("$.{r}"))
                            .collect::<Vec<_>>()
                            .join(", "),
                    ),
                ),
            },
            _ => {}
        }
        self.resolve(ptr, p, ctx);
    }

    /// Warns when `p` does not resolve in the data model (or, for `item.`,
    /// in the shapes of the template's items). Such a path evaluates to
    /// `null`: a typo shows as an empty text or a false condition.
    fn resolve(&mut self, ptr: &str, p: &Path, ctx: Ctx<'_>) {
        let root = [data::shape()];
        let (shapes, what): (&[&Shape], String) = match (&p.root, ctx) {
            (Root::Data, _) if p.first_key().is_some_and(|k| DATA_ROOTS.contains(&k)) => {
                (&root, String::new())
            }
            (Root::Item, Ctx::Template(item)) if !item.shapes.is_empty() => {
                (item.shapes, format!(" ({})", item.what))
            }
            _ => return,
        };
        let Err(Miss { resolved, reason }) = data::resolve_any(shapes, &p.segments) else {
            return;
        };
        let full = path_text(&p.root, &p.segments);
        let parent = path_text(&p.root, &p.segments[..resolved]);
        let (message, expected) = match reason {
            MissReason::UnknownKey { key, keys } => {
                let hint = data::nearest(&key, &keys)
                    .map(|k| format!("; did you mean `{k}`?"))
                    .unwrap_or_default();
                (
                    format!("`{full}`: `{parent}`{what} has no key `{key}`{hint}"),
                    format!("a key of `{parent}`: {}", keys.join(", ")),
                )
            }
            MissReason::WrongSegment { expected } => (
                format!("`{full}`: `{parent}`{what} needs {expected} here"),
                expected.to_owned(),
            ),
            MissReason::Scalar => (
                format!("`{full}`: `{parent}`{what} is a single value without fields"),
                format!("`{parent}` itself"),
            ),
        };
        self.warning(
            ptr,
            format!("{message} (it evaluates to null)"),
            Some(expected),
        );
    }

    fn path(&mut self, ptr: &str, s: &str, ctx: Ctx<'_>, whole: bool) {
        match Path::parse(s) {
            Ok(p) => self.check_path(ptr, &p, ctx, whole),
            Err(e) => self.error(
                ptr,
                e,
                Some("a path like `$.current.items` or `item.text`".into()),
            ),
        }
    }

    /// Checks the path of a list source (`for_each`, `virtual_list`, a
    /// menu entry's `for_each`, `select` options, `spans`, `images`) like
    /// any path, and warns when it resolves to a single value or an
    /// object: such a list shows nothing, and the `item.` paths below it go
    /// unchecked.
    fn list_path(&mut self, ptr: &str, s: &str, ctx: Ctx<'_>, whole: bool) {
        self.path(ptr, s, ctx, whole);
        if let Ok(p) = Path::parse(s) {
            self.list_shape(ptr, &p, ctx);
        }
    }

    /// The warning of [`Checker::list_path`] for a parsed path.
    fn list_shape(&mut self, ptr: &str, p: &Path, ctx: Ctx<'_>) {
        let root = [data::shape()];
        let shapes: &[&Shape] = match (&p.root, ctx) {
            (Root::Data, _) => &root,
            (Root::Item, Ctx::Template(item)) => item.shapes,
            (Root::Item, Ctx::Layout) => return,
        };
        // Paths that do not resolve are reported already.
        let found: Vec<&Shape> = shapes.iter().filter_map(|s| s.at(&p.segments)).collect();
        fn is_list(s: &Shape) -> bool {
            match s {
                Shape::Any | Shape::Array(_) => true,
                Shape::Union(variants) => variants.iter().any(is_list),
                Shape::Leaf(_) | Shape::Object { .. } | Shape::Map(_) => false,
            }
        }
        if found.is_empty() || found.iter().any(|s| is_list(s)) {
            return;
        }
        let what = match found[0] {
            Shape::Leaf(_) => "a single value",
            _ => "an object",
        };
        self.warning(
            ptr,
            format!(
                "`{}` is {what}, not a list: nothing shows",
                path_text(&p.root, &p.segments)
            ),
            Some("a path to a list".into()),
        );
    }

    fn condition(&mut self, ptr: &str, s: &str, ctx: Ctx<'_>) {
        match path::parse_condition(s) {
            Ok((_, p)) => self.check_path(ptr, &p, ctx, false),
            Err(e) => self.error(ptr, e, Some("`path` or `!path`".into())),
        }
    }

    /// Warns when the `disabled` condition `cond` (at `ptr`) of a node
    /// whose action is `action` reads `$.actions.<name>` of another
    /// engine action than the one `action` comes to: likely a slip (the
    /// node is disabled anyway while its own action cannot run).
    fn disabled_action(&mut self, ptr: &str, cond: &str, action: Option<&ActionProp>) {
        let Some(own) = action.and_then(|a| a.spec()?.engine_kind()) else {
            return;
        };
        let Ok((_, p)) = path::parse_condition(cond) else {
            return;
        };
        if p.root != Root::Data {
            return;
        }
        if let ["actions", name, ..] = key_prefix(&p).as_slice()
            && *name != own.name()
        {
            self.warning(
                ptr,
                format!(
                    "`disabled` reads `$.actions.{name}`, but the node runs `{}`: \
                     it is disabled anyway while `$.actions.{}.enabled` is false",
                    own.name(),
                    own.name()
                ),
                Some(format!("`!$.actions.{}.enabled`", own.name())),
            );
        }
    }

    fn template_string(&mut self, ptr: &str, s: &str, ctx: Ctx<'_>) {
        match path::parse_template(s) {
            Ok(pieces) => {
                for p in pieces {
                    if let path::Piece::Path(p) = p {
                        self.check_path(ptr, &p, ctx, true);
                    }
                }
            }
            Err(e) => self.error(ptr, e, Some("text with `{{ path }}` placeholders".into())),
        }
    }

    /// Checks an action prop at `ptr`. Returns false when the action is
    /// unknown (the node becomes a placeholder).
    fn action(&mut self, ptr: &str, a: &ActionProp, ctx: Ctx<'_>, by: RunBy) -> bool {
        match a {
            ActionProp::Valid(spec) => {
                self.valid_action(ptr, spec, ctx, by);
                self.actions.push((ptr.to_owned(), spec.clone()));
                true
            }
            ActionProp::Invalid { raw, .. } => self.invalid_action(ptr, raw),
        }
    }

    /// Resolves the bindings in a valid action's arguments and reports what
    /// its types do not rule out.
    fn valid_action(&mut self, ptr: &str, spec: &ActionSpec, ctx: Ctx<'_>, by: RunBy) {
        for (arg, value) in spec.args() {
            let at = format!("{ptr}/{}", escape(&arg.name));
            match (&arg.kind, &value) {
                (ArgKind::Text | ArgKind::Choice { template: true, .. }, Value::String(s)) => {
                    self.template_string(&at, s, ctx)
                }
                (ArgKind::Json, v) => {
                    let mut texts = Vec::new();
                    json_strings(&at, v, &mut texts);
                    for (at, text) in texts {
                        self.template_string(&at, text, ctx);
                    }
                }
                _ => {}
            }
        }
        self.context_defaults(ptr, spec, ctx, by);
        if let ActionSpec::ToggleFilter {
            field:
                field @ (crate::filter::FilterField::RunningOnly
                | crate::filter::FilterField::OnlineOnly
                | crate::filter::FilterField::ActiveOnly),
            value: Some(_),
        } = spec
        {
            self.warning(
                &format!("{ptr}/value"),
                format!(
                    "toggle_filter flips `{}`; its `value` is ignored",
                    field.as_str()
                ),
                Some("no `value` (set_filter sets one)".into()),
            );
        }
        for p in spec.problems() {
            let at = match p.arg {
                Some(arg) => format!("{ptr}/{arg}"),
                None => ptr.to_owned(),
            };
            self.error(&at, p.message, Some(p.expected));
        }
    }

    /// Reports an argument left out whose default comes from where the
    /// action runs, when that place cannot give it: the action would fail
    /// every time it runs. The item's defaults are
    /// [`ActionSpec::item_default`], which the action resolves with too.
    /// Warns about a `session` given without `host` where the item has a
    /// `host`: the session is taken on `local`.
    fn context_defaults(&mut self, ptr: &str, spec: &ActionSpec, ctx: Ctx<'_>, by: RunBy) {
        if let ActionSpec::SendPrompt { input: None } = spec
            && by != RunBy::Textarea
        {
            self.error(
                ptr,
                "send_prompt needs an `input` (a textarea id) outside a textarea of the layout",
                Some("\"input\": \"<textarea id>\", or the action in a textarea's submit, change or keys".into()),
            );
        }
        // A `session` without `host` is on `local`: the item's `host` does
        // not come along as it does when `session` is left out.
        if let ActionSpec::OpenSession {
            host: None,
            session: Some(_),
        }
        | ActionSpec::StopSession {
            host: None,
            session: Some(_),
            ..
        }
        | ActionSpec::BeginRename {
            host: None,
            session: Some(_),
            ..
        }
        | ActionSpec::RenameSession {
            host: None,
            session: Some(_),
            ..
        } = spec
            && let Ctx::Template(item) = ctx
            && item
                .shapes
                .iter()
                .any(|s| s.at(&[Segment::Key("host".into())]).is_some())
        {
            self.warning(
                &format!("{ptr}/session"),
                format!(
                    "`{}`: `session` without `host` is a session on `local`, though {} has a `host`",
                    spec.name(),
                    item.what
                ),
                Some("\"host\": \"{{ item.host }}\" with `session`, or neither (the item's)".into()),
            );
        }
        // The item key the action reads when its argument is left out,
        // where it has nothing else to take.
        let Some(ItemDefault { arg, key, .. }) = spec
            .item_default()
            .filter(|d| d.given.is_none() && !d.or_open)
        else {
            return;
        };
        let name = spec.name();
        match ctx {
            Ctx::Layout => self.error(
                ptr,
                format!("`{name}` needs a `{arg}` outside a template (there is no item)"),
                Some(format!("\"{arg}\": \"...\" ({{{{ path }}}} interpolation)")),
            ),
            Ctx::Template(item)
                if !item.shapes.is_empty()
                    && item
                        .shapes
                        .iter()
                        .all(|s| s.at(&[Segment::Key(key.into())]).is_none()) =>
            {
                self.error(
                    ptr,
                    format!(
                        "`{name}` needs a `{arg}`: {} has no `{key}` to default to",
                        item.what
                    ),
                    Some(format!("\"{arg}\": \"...\", or items with `{key}`")),
                )
            }
            Ctx::Template(_) => {}
        }
    }

    /// Says what is wrong with an action that does not parse: an unknown
    /// name (a warning; returns false), or arguments that do not fit its
    /// [`ActionSpec`] variant (errors).
    fn invalid_action(&mut self, ptr: &str, raw: &Value) -> bool {
        let names = action::names();
        let (name, args, name_ptr) = match raw {
            Value::String(s) => (s.as_str(), None, ptr.to_owned()),
            Value::Object(o) => match o.get("name") {
                Some(Value::String(s)) => (s.as_str(), Some(o), format!("{ptr}/name")),
                _ => {
                    self.error(
                        ptr,
                        "an action needs a string `name`",
                        Some(names.join(", ")),
                    );
                    return true;
                }
            },
            _ => {
                self.error(
                    ptr,
                    "an action is a name or an object with `name` and arguments",
                    Some(r#""<name>" or {"name": "<name>", ...}"#.into()),
                );
                return true;
            }
        };
        let Some(info) = action::info(name) else {
            let owned: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
            let hint = data::nearest(name, &owned)
                .map(|n| format!("; did you mean `{n}`?"))
                .unwrap_or_default();
            self.warning(
                &name_ptr,
                format!("unknown action `{name}`; the node renders as unsupported{hint}"),
                Some(names.join(", ")),
            );
            return false;
        };
        let before = self.issues.len();
        let empty = Map::new();
        let args = args.unwrap_or(&empty);
        let known: Vec<String> = info.args.iter().map(|a| a.name.clone()).collect();
        for (key, value) in args.iter().filter(|(k, _)| *k != "name") {
            let at = format!("{ptr}/{}", escape(key));
            let Some(arg) = info.arg(key) else {
                let hint = data::nearest(key, &known)
                    .map(|n| format!("; did you mean `{n}`?"))
                    .unwrap_or_default();
                self.error(
                    &at,
                    format!("`{name}` takes no `{key}`{hint}"),
                    Some(info.arg_list()),
                );
                continue;
            };
            match (&arg.kind, value) {
                (ArgKind::Json, _) => {}
                (
                    ArgKind::Choice {
                        what,
                        values,
                        template,
                    },
                    Value::String(v),
                ) => {
                    if !(values.contains(v) || *template && v.contains("{{")) {
                        self.error(&at, format!("unknown {what} `{v}`"), Some(arg.expected()));
                    }
                }
                (_, Value::String(_)) => {}
                _ => self.error(
                    &at,
                    format!("`{key}` of `{name}` must be a string"),
                    Some(arg.expected()),
                ),
            }
        }
        for arg in info.args.iter().filter(|a| a.required) {
            if !args.contains_key(&arg.name) {
                self.error(
                    ptr,
                    format!("`{name}` needs a `{}`", arg.name),
                    Some(format!("\"{}\": {}", arg.name, arg.expected())),
                );
            }
        }
        if self.issues.len() == before {
            // Whatever else serde found.
            let mut object = args.clone();
            object.insert("name".into(), Value::String(name.to_owned()));
            let why = serde_json::from_value::<ActionSpec>(Value::Object(object))
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            self.error(
                ptr,
                format!("invalid `{name}` action: {why}"),
                Some(info.arg_list()),
            );
        }
        true
    }

    /// Checks the `resizable` prop of the container `ty` at `ptr`.
    fn resizable(&mut self, ptr: &str, ty: &str, width: Option<Px>, r: &Resizable, ctx: Ctx<'_>) {
        let at = format!("{ptr}/resizable");
        if ty == "scroll" {
            self.error(
                &at,
                "`resizable` is only for `row` and `column`",
                Some("a `row` or `column` with a fixed `width`".into()),
            );
        }
        if ctx.in_template() {
            self.error(
                &at,
                "`resizable` cannot be used inside a template",
                Some("a container in `layout`".into()),
            );
        }
        let max = r.max.unwrap_or(Px::INFINITY);
        if !(r.min.is_finite() && r.max.is_none_or(|m| m.is_finite()) && r.min > 0. && r.min <= max)
        {
            self.error(
                &at,
                format!("invalid limits: min {} and max {max}", r.min),
                Some("0 < min <= max".into()),
            );
        }
        if r.max.is_none() && r.leave.is_none() {
            self.error(
                &at,
                "`resizable` needs `max` or `leave` (it would grow over the whole window)",
                Some("`max`, `leave`, or both".into()),
            );
        }
        if let Some(l) = r.leave
            && !(l.is_finite() && l >= 0.)
        {
            self.error(
                &format!("{at}/leave"),
                format!("invalid leave {l}"),
                Some("a width of 0 or more".into()),
            );
        }
        match width {
            None => self.error(
                &at,
                "`resizable` needs a fixed `width`",
                Some(format!("`width` between {} and {max}", r.min)),
            ),
            Some(w) if !(r.min <= w && w <= max) => self.error(
                &format!("{ptr}/width"),
                format!("width {w} is outside `resizable` ({} to {max})", r.min),
                Some(format!("min <= width <= max ({} to {max})", r.min)),
            ),
            Some(_) => {}
        }
    }

    /// A key bound at `ptr` (a node's `shortcut` or a `shortcuts` entry's
    /// `key`): valid, outside templates, and not bound before.
    fn shortcut(&mut self, ptr: &str, key: &str, ctx: Ctx<'_>) {
        if ctx.in_template() {
            return self.error(
                ptr,
                "a shortcut cannot be used inside a template (it would press every item's)",
                Some("`shortcut` on a node of `layout`, or `shortcuts`".into()),
            );
        }
        match shortcut::parse(key) {
            Err(e) => self.error(
                ptr,
                e,
                Some(
                    "modifiers (cmd, ctrl, alt, shift) and a key joined by `-`, e.g. `cmd-k`"
                        .into(),
                ),
            ),
            Ok(canonical) => {
                if let Some((_, first)) = self.shortcuts.iter().find(|(k, _)| *k == canonical) {
                    let first = first.clone();
                    self.error(
                        ptr,
                        format!("`{key}` is bound twice (first at {first})"),
                        Some("a key bound once".into()),
                    );
                } else {
                    self.shortcuts.push((canonical, ptr.to_owned()));
                }
            }
        }
    }

    /// A textarea's `keys` at `ptr`: valid keys, each once, known actions
    /// (an entry with an unknown action is dropped, with a warning).
    fn textarea_keys(&mut self, ptr: &str, keys: &mut Vec<Shortcut>, ctx: Ctx<'_>) {
        let mut seen: Vec<(String, String)> = Vec::new();
        let mut known = Vec::new();
        for (i, k) in keys.iter().enumerate() {
            let p = format!("{ptr}/keys/{i}");
            match shortcut::parse_focused(&k.key) {
                Err(e) => self.error(
                    &format!("{p}/key"),
                    e,
                    Some(
                        "modifiers (cmd, ctrl, alt, shift) and a key joined by `-`, or `escape`"
                            .into(),
                    ),
                ),
                Ok(c) => match seen.iter().find(|(s, _)| *s == c) {
                    Some((_, first)) => {
                        let first = first.clone();
                        self.error(
                            &format!("{p}/key"),
                            format!(
                                "`{}` is bound twice in this textarea (first at {first})",
                                k.key
                            ),
                            Some("a key bound once".into()),
                        );
                    }
                    None => seen.push((c, format!("{p}/key"))),
                },
            }
            if let Some(w) = &k.when {
                self.condition(&format!("{p}/when"), w, ctx);
            }
            known.push(self.action(&format!("{p}/action"), &k.action, ctx, RunBy::Textarea));
        }
        let mut known = known.into_iter();
        keys.retain(|_| known.next().unwrap_or(false));
    }

    fn props<T: serde::de::DeserializeOwned + JsonSchema>(
        &mut self,
        ptr: &str,
        ty: &str,
        props: &Map<String, Value>,
    ) -> Option<T> {
        match serde_json::from_value::<T>(Value::Object(props.clone())) {
            Ok(v) => Some(v),
            Err(e) => {
                let msg = e.to_string();
                let allowed = prop_names::<T>();
                let field = msg
                    .split('`')
                    .nth(1)
                    .filter(|f| msg.starts_with("unknown field") || props.contains_key(*f));
                let pointer = match field {
                    Some(f) if props.contains_key(f) => format!("{ptr}/{}", escape(f)),
                    _ => ptr.to_owned(),
                };
                self.error(
                    &pointer,
                    format!("invalid props for `{ty}`: {msg}"),
                    Some(format!(
                        "props of `{ty}`: {} (plus id, type, visible{})",
                        allowed.join(", "),
                        if CONTAINERS.contains(&ty) {
                            ", children"
                        } else {
                            ""
                        }
                    )),
                );
                None
            }
        }
    }

    fn node(
        &mut self,
        ptr: &str,
        v: &Value,
        ctx: Ctx<'_>,
        ids: &mut HashSet<String>,
    ) -> Option<Node> {
        let Some(obj) = v.as_object() else {
            self.error(
                ptr,
                "a node must be an object",
                Some("{\"id\": ..., \"type\": ...}".into()),
            );
            return None;
        };
        let id = match obj.get("id") {
            Some(Value::String(s)) if !s.is_empty() => {
                if !ids.insert(s.clone()) {
                    self.error(
                        &format!("{ptr}/id"),
                        format!("duplicate id `{s}`"),
                        Some("an id unique in this layout or template".into()),
                    );
                }
                Some(s.clone())
            }
            Some(_) => {
                self.error(
                    &format!("{ptr}/id"),
                    "id must be a non-empty string",
                    Some("a stable string id".into()),
                );
                None
            }
            None => {
                self.error(
                    ptr,
                    "missing required `id`",
                    Some("a stable string id".into()),
                );
                None
            }
        };
        let ty = match obj.get("type") {
            Some(Value::String(s)) => Some(s.clone()),
            _ => {
                self.error(
                    &format!("{ptr}/type"),
                    "missing or non-string `type`",
                    Some(PRIMITIVES.join(", ")),
                );
                None
            }
        };
        let visible = match obj.get("visible") {
            None => None,
            Some(Value::String(s)) => {
                self.condition(&format!("{ptr}/visible"), s, ctx);
                Some(s.clone())
            }
            Some(_) => {
                self.error(
                    &format!("{ptr}/visible"),
                    "visible must be a string condition",
                    Some("`path` or `!path`".into()),
                );
                None
            }
        };
        let ty = ty?;
        let mut props: Map<String, Value> = obj.clone();
        for k in ["id", "type", "visible", "children"] {
            props.remove(k);
        }
        // Inside a `for_each`, `item` is an element of its list.
        let each_list = (ty == "for_each")
            .then(|| obj.get("items").and_then(Value::as_str))
            .flatten();
        let each_entry = each_list.and_then(|l| list_entry(l, ctx));
        let each_what = format!("an element of `{}`", each_list.unwrap_or(""));
        let child_ctx = if ty == "for_each" {
            Ctx::Template(Item {
                shapes: each_entry.as_slice(),
                what: &each_what,
                each: true,
            })
        } else {
            ctx
        };
        let mut children = Vec::new();
        if let Some(c) = obj.get("children") {
            if !CONTAINERS.contains(&ty.as_str()) && PRIMITIVES.contains(&ty.as_str()) {
                self.error(
                    &format!("{ptr}/children"),
                    format!("`{ty}` has no children"),
                    Some(format!("children only on {}", CONTAINERS.join(", "))),
                );
            } else if let Some(arr) = c.as_array() {
                let outer = self.in_toast_stack;
                self.in_toast_stack |= ty == "toast_stack";
                for (i, child) in arr.iter().enumerate() {
                    let at = format!("{ptr}/children/{i}");
                    if let Some(n) = self.node(&at, child, child_ctx, ids) {
                        children.push(n);
                    }
                }
                self.in_toast_stack = outer;
            } else {
                self.error(
                    &format!("{ptr}/children"),
                    "children must be an array",
                    Some("an array of nodes".into()),
                );
            }
        }
        let p = ptr;
        let kind = match ty.as_str() {
            "row" | "column" | "scroll" => {
                let c: ContainerProps = self.props(p, &ty, &props)?;
                if let Some(r) = &c.resizable {
                    self.resizable(p, &ty, c.width, r, ctx);
                }
                if c.drop_files.is_some() && ctx.in_template() {
                    self.error(
                        &format!("{p}/drop_files"),
                        "`drop_files` cannot be used inside a template",
                        Some("a container in `layout`".into()),
                    );
                }
                if let Some(cond) = &c.hidden {
                    self.condition(&format!("{p}/hidden"), cond, ctx);
                }
                if let Some(cond) = &c.fill {
                    self.condition(&format!("{p}/fill"), cond, ctx);
                }
                if c.wrap && ty != "row" {
                    self.warning(
                        &format!("{p}/wrap"),
                        format!("`wrap` applies to `row` only; a `{ty}` does not wrap"),
                        Some("a row".into()),
                    );
                }
                let menu_ok = match &c.long_press_menu {
                    Some(entries) => {
                        self.menu_entries(&format!("{p}/long_press_menu"), entries, ctx)
                    }
                    None => true,
                };
                for (key, set) in [
                    ("hidden", c.hidden.is_some()),
                    ("overlay", c.overlay),
                    ("long_press_menu", c.long_press_menu.is_some()),
                ] {
                    if set && ty == "scroll" {
                        self.error(
                            &format!("{p}/{key}"),
                            format!("`{key}` applies to `row` and `column` only"),
                            Some("a row or column".into()),
                        );
                    }
                }
                match ty.as_str() {
                    _ if !menu_ok => NodeKind::Unsupported {
                        type_name: ty.clone(),
                        reason: "unknown action in a long press menu entry".into(),
                    },
                    "row" => NodeKind::Row(c),
                    "column" => NodeKind::Column(c),
                    _ => NodeKind::Scroll(c),
                }
            }
            "sheet" => {
                let t: SheetProps = self.props(p, &ty, &props)?;
                if ctx.in_template() {
                    self.error(p, "sheet cannot be used inside a template", None);
                }
                if let Some(f) = &t.focus {
                    let mut textareas = Vec::new();
                    for c in &children {
                        textareas_in(c, &mut textareas);
                    }
                    if !textareas.contains(f) {
                        self.error(
                            &format!("{p}/focus"),
                            format!("no textarea with id `{f}` in this sheet"),
                            Some(format!("one of: {}", textareas.join(", "))),
                        );
                    }
                }
                match &t.dismiss {
                    Some(a) if !self.action(&format!("{p}/dismiss"), a, ctx, RunBy::Node) => {
                        NodeKind::Unsupported {
                            type_name: ty.clone(),
                            reason: format!("unknown action `{}`", a.name().unwrap_or_default()),
                        }
                    }
                    _ => NodeKind::Sheet(t),
                }
            }
            "toast_stack" => {
                let t: ToastStackProps = self.props(p, &ty, &props)?;
                if ctx.in_template() || self.in_toast_stack {
                    self.error(
                        p,
                        "toast_stack cannot be used inside a template or another toast_stack",
                        Some("a toast_stack in `layout` (e.g. a child of the root)".into()),
                    );
                }
                NodeKind::ToastStack(t)
            }
            "progress" => {
                let t: ProgressProps = self.props(p, &ty, &props)?;
                self.path(&format!("{p}/value"), &t.value, ctx, false);
                NodeKind::Progress(t)
            }
            "toast" => {
                let t: ToastProps = self.props(p, &ty, &props)?;
                // In a stack's `for_each`: one toast per element.
                if ctx.in_template() && !(self.in_toast_stack && ctx.in_each()) {
                    self.error(
                        p,
                        "toast cannot be used inside a template",
                        Some(
                            "a toast in `layout` (e.g. a child of the root), or in a `for_each` of a toast_stack"
                                .into(),
                        ),
                    );
                }
                if let Some(w) = t.max_width
                    && !(w.is_finite() && w > 0.)
                {
                    self.error(
                        &format!("{p}/max_width"),
                        format!("max_width must be positive, not {w}"),
                        Some("a width in logical pixels, e.g. 560".into()),
                    );
                }
                match &t.dismiss {
                    Some(a) if !self.action(&format!("{p}/dismiss"), a, ctx, RunBy::Node) => {
                        NodeKind::Unsupported {
                            type_name: ty.clone(),
                            reason: format!("unknown action `{}`", a.name().unwrap_or_default()),
                        }
                    }
                    _ => NodeKind::Toast(t),
                }
            }
            "text" => {
                let t: TextProps = self.props(p, &ty, &props)?;
                self.template_string(&format!("{p}/text"), &t.text, ctx);
                if let Some(u) = &t.url {
                    self.template_string(&format!("{p}/url"), u, ctx);
                }
                if let Some(f) = &t.file {
                    self.template_string(&format!("{p}/file"), f, ctx);
                }
                if let Some(l) = &t.language {
                    self.template_string(&format!("{p}/language"), l, ctx);
                }
                match &t.action {
                    Some(a) if !self.action(&format!("{p}/action"), a, ctx, RunBy::Node) => {
                        NodeKind::Unsupported {
                            type_name: ty.clone(),
                            reason: format!("unknown action `{}`", a.name().unwrap_or_default()),
                        }
                    }
                    _ => NodeKind::Text(t),
                }
            }
            "icon" => {
                let t: IconProps = self.props(p, &ty, &props)?;
                if let Some(v) = &t.value {
                    self.template_string(&format!("{p}/value"), v, ctx);
                }
                NodeKind::Icon(t)
            }
            "spans" => {
                let t: SpansProps = self.props(p, &ty, &props)?;
                self.list_path(&format!("{p}/value"), &t.value, ctx, false);
                NodeKind::Spans(t)
            }
            "menu_button" => {
                let t: MenuButtonProps = self.props(p, &ty, &props)?;
                if t.icon.is_some() == t.text.is_some() {
                    self.error(
                        p,
                        "a menu_button shows one of `icon` or `text`",
                        Some("\"icon\": \"filter\", or \"text\": \"{{ path }}\"".into()),
                    );
                }
                if let Some(s) = &t.text {
                    self.template_string(&format!("{p}/text"), s, ctx);
                }
                if t.style.is_some() && t.text.is_none() {
                    self.warning(
                        &format!("{p}/style"),
                        "`style` applies to a menu_button's `text`; an icon ignores it",
                        Some("`style` with `text`".into()),
                    );
                }
                if let Some(a) = &t.active {
                    self.condition(&format!("{p}/active"), a, ctx);
                }
                if let Some(s) = &t.tooltip {
                    self.template_string(&format!("{p}/tooltip"), s, ctx);
                }
                let ok = self.menu_entries(&format!("{p}/items"), &t.items, ctx);
                if ok {
                    NodeKind::MenuButton(t)
                } else {
                    NodeKind::Unsupported {
                        type_name: ty.clone(),
                        reason: "unknown action in a menu entry".into(),
                    }
                }
            }
            "markdown" => {
                let t: MarkdownProps = self.props(p, &ty, &props)?;
                self.template_string(&format!("{p}/text"), &t.text, ctx);
                NodeKind::Markdown(t)
            }
            "virtual_list" => {
                let t: VirtualListProps = self.props(p, &ty, &props)?;
                if ctx.in_template() || ctx.in_each() {
                    self.error(p, "virtual_list cannot be used inside a template", None);
                }
                self.list_path(&format!("{p}/items"), &t.items, ctx, false);
                match &t.on_reach_start {
                    Some(a)
                        if !self.action(&format!("{p}/on_reach_start"), a, ctx, RunBy::Node) =>
                    {
                        NodeKind::Unsupported {
                            type_name: ty.clone(),
                            reason: format!("unknown action `{}`", a.name().unwrap_or_default()),
                        }
                    }
                    _ => NodeKind::VirtualList(t),
                }
            }
            "raw_json" => {
                let t: RawJsonProps = self.props(p, &ty, &props)?;
                self.path(&format!("{p}/value"), &t.value, ctx, true);
                NodeKind::RawJson(t)
            }
            "images" => {
                let t: ImagesProps = self.props(p, &ty, &props)?;
                let ptr = format!("{p}/value");
                match Path::parse(&t.value) {
                    Ok(path) => {
                        // Checked like any path; what it reads is noted
                        // as an `images` node's.
                        let uses = self.uses;
                        self.check_path(&ptr, &path, ctx, true);
                        self.uses = uses;
                        self.uses.note_images(&path);
                        self.list_shape(&ptr, &path, ctx);
                    }
                    Err(_) => self.path(&ptr, &t.value, ctx, true),
                }
                NodeKind::Images(t)
            }
            "collapsible" => {
                let t: CollapsibleProps = self.props(p, &ty, &props)?;
                if let Some(o) = &t.open {
                    self.condition(&format!("{p}/open"), o, ctx);
                }
                // The children after the header: the first `preview` show
                // while closed, the others while open.
                let body = children.len().saturating_sub(1);
                if let Some(n) = t.preview.filter(|&n| n > 0 && n as usize >= body) {
                    self.warning(
                        &format!("{p}/preview"),
                        format!(
                            "preview {n} takes every one of the {body} children after the header: opened, it shows nothing"
                        ),
                        Some(format!(
                            "a preview of at most {} children",
                            body.saturating_sub(1)
                        )),
                    );
                }
                // The toggle target: a node of the header, drawn once.
                if let Some(id) = &t.toggle
                    && let Some(header) = children.first()
                    && header.find_outside_each(id).is_none()
                {
                    self.error(
                        &format!("{p}/toggle"),
                        format!("toggle `{id}` is not a node of the header (outside a `for_each`)"),
                        Some(format!("the id of a node in the header `{}`", header.id)),
                    );
                }
                if !obj
                    .get("children")
                    .is_some_and(|c| c.as_array().is_some_and(|a| !a.is_empty()))
                {
                    self.error(
                        p,
                        "collapsible needs children: the header first, then the body",
                        Some("\"children\": [<header>, <body>...]".into()),
                    );
                }
                NodeKind::Collapsible(t)
            }
            "textarea" => {
                let mut t: TextareaProps = self.props(p, &ty, &props)?;
                if ctx.in_each() {
                    self.error(
                        p,
                        "textarea cannot be used inside a `for_each` (one field per element)",
                        Some("a textarea in `layout` or in a template".into()),
                    );
                } else if let Ctx::Template(item) = ctx {
                    // One field per list item, found by the item's `key`:
                    // items without one would share it.
                    let keyless = keyless_kinds(item.shapes);
                    if !keyless.is_empty() {
                        self.error(
                            p,
                            format!(
                                "a textarea inside a template needs list items with a `key` \
                                 (one field per item); items of kind {} have none",
                                keyless
                                    .iter()
                                    .map(|k| format!("`{k}`"))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                            Some("a template matching keyed items only".into()),
                        );
                    }
                    // What acts on one field of the window does not apply.
                    let window_only = [
                        ("autofocus", t.autofocus),
                        ("keys", !t.keys.is_empty()),
                        ("change", t.change.is_some()),
                    ];
                    for (k, _) in window_only.into_iter().filter(|(_, set)| *set) {
                        self.error(
                            &format!("{p}/{k}"),
                            format!("a textarea inside a template takes no `{k}`"),
                            Some(
                                "placeholder, variant, submit, max_rows, grow, disabled, value"
                                    .into(),
                            ),
                        );
                    }
                }
                self.textarea_keys(p, &mut t.keys, ctx);
                if let Some(ph) = &t.placeholder {
                    self.static_text(&format!("{p}/placeholder"), ph);
                }
                if let Some(d) = &t.disabled {
                    self.condition(&format!("{p}/disabled"), d, ctx);
                    self.disabled_action(&format!("{p}/disabled"), d, t.submit.as_ref());
                }
                if let Some(v) = &t.value {
                    self.template_string(&format!("{p}/value"), v, ctx);
                }
                if let Some(k) = &t.shortcut {
                    self.shortcut(&format!("{p}/shortcut"), k, ctx);
                }
                // A template's textarea is an item's field: its action runs
                // for the item, not with the textarea as its input.
                let by = if ctx.in_template() {
                    RunBy::Node
                } else {
                    RunBy::Textarea
                };
                let unknown = [("submit", &t.submit), ("change", &t.change)]
                    .into_iter()
                    .filter_map(|(k, a)| Some((k, a.as_ref()?)))
                    .filter(|(k, a)| !self.action(&format!("{p}/{k}"), a, ctx, by))
                    .map(|(_, a)| a.name().unwrap_or_default().to_owned())
                    .collect::<Vec<_>>();
                match unknown.first() {
                    Some(name) => NodeKind::Unsupported {
                        type_name: ty.clone(),
                        reason: format!("unknown action `{name}`"),
                    },
                    None => NodeKind::Textarea(t),
                }
            }
            "for_each" => {
                let t: ForEachProps = self.props(p, &ty, &props)?;
                self.list_path(&format!("{p}/items"), &t.items, ctx, false);
                if !obj
                    .get("children")
                    .is_some_and(|c| c.as_array().is_some_and(|a| !a.is_empty()))
                {
                    self.error(
                        p,
                        "for_each needs children: the nodes shown per element",
                        Some("\"children\": [<node>...]".into()),
                    );
                }
                NodeKind::ForEach(t)
            }
            "select" => {
                let t: SelectProps = self.props(p, &ty, &props)?;
                if ctx.in_template() {
                    self.error(p, "select cannot be used inside a template", None);
                }
                if let Some(ph) = &t.placeholder {
                    self.static_text(&format!("{p}/placeholder"), ph);
                }
                self.list_path(&format!("{p}/options"), &t.options, ctx, true);
                // `option_value` and `option_label` are templates whose
                // `item` is an option.
                let option = list_entry(&t.options, ctx);
                let what = format!("an option of `{}`", t.options);
                let octx = Ctx::Template(Item {
                    shapes: option.as_slice(),
                    what: &what,
                    each: true,
                });
                for (k, s) in [
                    ("option_value", &t.option_value),
                    ("option_label", &t.option_label),
                ] {
                    if let Some(s) = s {
                        self.template_string(&format!("{p}/{k}"), s, octx);
                    }
                }
                if let Some(d) = &t.default {
                    self.template_string(&format!("{p}/default"), d, ctx);
                }
                match &t.change {
                    Some(a) if !self.action(&format!("{p}/change"), a, ctx, RunBy::Node) => {
                        NodeKind::Unsupported {
                            type_name: ty.clone(),
                            reason: format!("unknown action `{}`", a.name().unwrap_or_default()),
                        }
                    }
                    _ => NodeKind::Select(t),
                }
            }
            "pressable" => {
                let t: PressableProps = self.props(p, &ty, &props)?;
                for (k, c) in [("selected", &t.selected), ("dimmed", &t.dimmed)] {
                    if let Some(c) = c {
                        self.condition(&format!("{p}/{k}"), c, ctx);
                    }
                }
                if let Some(level) = &t.level {
                    self.path(&format!("{p}/level"), level, ctx, false);
                }
                // Every action is checked, so that the errors of one are
                // reported even when another is unknown.
                let menu_ok = match &t.context_menu {
                    Some(entries) => self.menu_entries(&format!("{p}/context_menu"), entries, ctx),
                    None => true,
                };
                let action_ok = match &t.action {
                    Some(a) => self.action(&format!("{p}/action"), a, ctx, RunBy::Node),
                    None => true,
                };
                let mut drop_ok = true;
                for (i, d) in t.drop.iter().enumerate() {
                    if d.accepts.trim().is_empty() {
                        self.error(
                            &format!("{p}/drop/{i}/accepts"),
                            "`accepts` is empty",
                            Some("a `drag` type name, e.g. `session`".into()),
                        );
                    }
                    drop_ok &=
                        self.action(&format!("{p}/drop/{i}/action"), &d.action, ctx, RunBy::Node);
                }
                for (k, set) in [("drag", t.drag.is_some()), ("drop", !t.drop.is_empty())] {
                    if set && !ctx.in_template() {
                        self.warning(
                            &format!("{p}/{k}"),
                            format!("`{k}` applies inside templates only; ignored"),
                            Some("a pressable of a template".into()),
                        );
                    }
                }
                if let Some(d) = &t.drag
                    && d.trim().is_empty()
                {
                    self.error(
                        &format!("{p}/drag"),
                        "`drag` is empty",
                        Some("a type name, e.g. `session`".into()),
                    );
                }
                if !drop_ok {
                    NodeKind::Unsupported {
                        type_name: ty.clone(),
                        reason: "unknown action in a drop entry".into(),
                    }
                } else if !menu_ok {
                    NodeKind::Unsupported {
                        type_name: ty.clone(),
                        reason: "unknown action in a context menu entry".into(),
                    }
                } else if action_ok {
                    NodeKind::Pressable(t)
                } else {
                    NodeKind::Unsupported {
                        type_name: ty.clone(),
                        reason: format!(
                            "unknown action `{}`",
                            t.action.as_ref().and_then(|a| a.name()).unwrap_or_default()
                        ),
                    }
                }
            }
            "button" => {
                let t: ButtonProps = self.props(p, &ty, &props)?;
                if t.label.is_none() && t.icon.is_none() {
                    self.error(p, "a button needs a `label` or an `icon`", None);
                }
                for (k, s) in [("label", &t.label), ("tooltip", &t.tooltip)] {
                    if let Some(s) = s {
                        self.template_string(&format!("{p}/{k}"), s, ctx);
                    }
                }
                if let Some(d) = &t.disabled {
                    self.condition(&format!("{p}/disabled"), d, ctx);
                    self.disabled_action(&format!("{p}/disabled"), d, Some(&t.action));
                }
                if let Some(k) = &t.shortcut {
                    self.shortcut(&format!("{p}/shortcut"), k, ctx);
                }
                if self.action(&format!("{p}/action"), &t.action, ctx, RunBy::Node) {
                    NodeKind::Button(t)
                } else {
                    NodeKind::Unsupported {
                        type_name: ty.clone(),
                        reason: format!("unknown action `{}`", t.action.name().unwrap_or_default()),
                    }
                }
            }
            other => {
                self.warning(
                    &format!("{p}/type"),
                    format!("unknown primitive `{other}`; it renders as unsupported"),
                    Some(PRIMITIVES.join(", ")),
                );
                NodeKind::Unsupported {
                    type_name: other.to_owned(),
                    reason: "unknown primitive".into(),
                }
            }
        };
        Some(Node {
            id: id?,
            pointer: ptr.to_owned(),
            visible,
            kind,
            children,
        })
    }
}

/// Property names of a props type, from its schema.
pub fn prop_names<T: JsonSchema>() -> Vec<String> {
    let schema = serde_json::to_value(schema_for!(T)).unwrap_or(Value::Null);
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default()
}

/// Validates a definition file's text.
pub fn check(text: &str) -> Checked {
    let mut c = Checker {
        issues: Vec::new(),
        uses: DataUses::NONE,
        shortcuts: Vec::new(),
        actions: Vec::new(),
        in_toast_stack: false,
    };
    let root: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            c.error(
                "",
                format!(
                    "invalid JSON at line {} column {}: {e}",
                    e.line(),
                    e.column()
                ),
                Some("a JSON object".into()),
            );
            return Checked {
                definition: None,
                issues: c.issues,
            };
        }
    };
    let Some(obj) = root.as_object() else {
        c.error(
            "",
            "the definition must be a JSON object",
            Some("{\"version\": 1, \"layout\": ..., \"templates\": [...]}".into()),
        );
        return Checked {
            definition: None,
            issues: c.issues,
        };
    };
    for k in obj.keys() {
        if !["$schema", "version", "layout", "templates", "shortcuts"].contains(&k.as_str()) {
            c.error(
                &format!("/{}", escape(k)),
                format!("unknown top-level key `{k}`"),
                Some("$schema, version, layout, templates, shortcuts".into()),
            );
        }
    }
    match obj.get("version") {
        Some(v) if v == 1 => {}
        Some(_) => c.error("/version", "unsupported version", Some("1".into())),
        None => c.error("", "missing `version`", Some("\"version\": 1".into())),
    }
    let layout = match obj.get("layout") {
        Some(v) => c.node("/layout", v, Ctx::Layout, &mut HashSet::new()),
        None => {
            c.error("", "missing `layout`", Some("a root node".into()));
            None
        }
    };
    let shortcuts = top_level_shortcuts(&mut c, obj.get("shortcuts"));
    let layout_actions = std::mem::take(&mut c.actions);
    let mut templates = Vec::new();
    // The actions of each template in `templates`.
    let mut template_actions = Vec::new();
    // The valid matches so far, by template index, to find a template
    // that an earlier one always takes the items of.
    let mut matches: Vec<(usize, TemplateMatch)> = Vec::new();
    match obj.get("templates") {
        None => {}
        Some(Value::Array(arr)) => {
            for (i, t) in arr.iter().enumerate() {
                let p = format!("/templates/{i}");
                let Some(o) = t.as_object() else {
                    c.error(
                        &p,
                        "a template must be an object",
                        Some("{\"name\", \"match\", \"layout\"}".into()),
                    );
                    continue;
                };
                for k in o.keys() {
                    if !["name", "match", "layout"].contains(&k.as_str()) {
                        c.error(
                            &format!("{p}/{}", escape(k)),
                            format!("unknown template key `{k}`"),
                            Some("name, match, layout".into()),
                        );
                    }
                }
                let name = o
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if name.is_empty() {
                    c.error(
                        &format!("{p}/name"),
                        "template needs a non-empty `name`",
                        None,
                    );
                }
                let matcher = match o.get("match") {
                    Some(m) => match serde_json::from_value::<TemplateMatch>(m.clone()) {
                        Ok(m) => Some(m),
                        Err(e) => {
                            c.error(
                                &format!("{p}/match"),
                                format!("invalid match: {e}"),
                                Some(format!("{{{}}}", prop_names::<TemplateMatch>().join(", "))),
                            );
                            None
                        }
                    },
                    None => {
                        c.error(&p, "template needs `match`", Some("{\"kind\": ...}".into()));
                        None
                    }
                };
                // `item` is a list item of the kind the template matches.
                let kind = matcher.as_ref().map(|m| m.kind.as_str());
                let shapes = kind.map(item_kinds).unwrap_or_default();
                if let Some(kind) = kind
                    && shapes.is_empty()
                {
                    c.warning(
                        &format!("{p}/match/kind"),
                        format!(
                            "no list in `$` has items of kind `{kind}`; the template is never used"
                        ),
                        Some(format!("*, {}", known_kinds().join(", "))),
                    );
                }
                if let Some(m) = &matcher {
                    template_match(&mut c, &p, m, &shapes, &matches);
                    matches.push((i, m.clone()));
                }
                let what = match kind {
                    Some("*") => "a list item of any kind".to_owned(),
                    k => format!("an item of kind `{}`", k.unwrap_or_default()),
                };
                let ctx = Ctx::Template(Item {
                    shapes: &shapes,
                    what: &what,
                    each: false,
                });
                if let Some(w) = matcher.as_ref().and_then(|m| m.when.as_ref()) {
                    c.condition(&format!("{p}/match/when"), w, ctx);
                }
                let layout = match o.get("layout") {
                    Some(v) => c.node(&format!("{p}/layout"), v, ctx, &mut HashSet::new()),
                    None => {
                        c.error(&p, "template needs `layout`", Some("a node".into()));
                        None
                    }
                };
                let actions = std::mem::take(&mut c.actions);
                if let (Some(matcher), Some(layout)) = (matcher, layout) {
                    templates.push(Template {
                        name,
                        matcher,
                        layout,
                    });
                    template_actions.push(actions);
                }
            }
        }
        Some(_) => c.error(
            "/templates",
            "templates must be an array",
            Some("an array of templates".into()),
        ),
    }
    if let Some(l) = &layout {
        let mut inputs = Inputs::default();
        collect_inputs(l, &mut inputs);
        check_drop_files(&mut c, l, &inputs);
        for (ptr, spec) in &layout_actions {
            check_action_inputs(&mut c, ptr, spec, &inputs);
        }
        for (t, actions) in templates.iter().zip(&template_actions) {
            // In a template, `$.input.<id>` may also name the item's own
            // textarea.
            let mut own = Vec::new();
            textareas_in(&t.layout, &mut own);
            let inputs = Inputs {
                item_textareas: own,
                ..inputs.clone()
            };
            for (ptr, spec) in actions {
                check_action_inputs(&mut c, ptr, spec, &inputs);
            }
        }
    }
    let has_errors = c.issues.iter().any(|i| i.severity == Severity::Error);
    c.uses.untemplated(&templates);
    let uses = c.uses;
    Checked {
        definition: match (has_errors, layout) {
            (false, Some(layout)) => Some(Definition {
                layout,
                templates,
                shortcuts,
                uses,
            }),
            _ => None,
        },
        issues: c.issues,
    }
}

/// Warns about a template match at `p` that never applies: a `type` on a
/// kind whose items have none (see [`data::type_field`]), or a match that
/// an earlier one (`earlier`) covers, since the first match wins. `shapes`:
/// the items of its kind (none when the kind is unknown, which is
/// reported already).
fn template_match(
    c: &mut Checker,
    p: &str,
    m: &TemplateMatch,
    shapes: &[&Shape],
    earlier: &[(usize, TemplateMatch)],
) {
    if shapes.is_empty() {
        return;
    }
    let typed = |kind: &str| kind == "*" || data::type_field(kind).is_some();
    if m.record_type.is_some() && !typed(&m.kind) {
        c.warning(
            &format!("{p}/match/type"),
            format!(
                "items of kind `{}` have no type; `match.type` never matches them",
                m.kind
            ),
            Some("`type` on raw (record type), message (role) or tool (tool name)".into()),
        );
        return;
    }
    let covers = |e: &TemplateMatch| {
        e.when.is_none()
            && (e.kind == "*" || e.kind == m.kind)
            && (e.record_type.is_none() || e.record_type == m.record_type)
            && (e.record_type.is_none() || typed(&e.kind))
    };
    if let Some((j, _)) = earlier.iter().find(|(_, e)| covers(e)) {
        let items = if m.kind == "*" {
            "every item".to_owned()
        } else {
            format!("every `{}` item", m.kind)
        };
        let items = match &m.record_type {
            Some(ty) => format!("{items} of type `{ty}`"),
            None => items,
        };
        c.warning(
            &format!("{p}/match"),
            format!("never used: {items} matches /templates/{j} first"),
            Some(format!(
                "this template before /templates/{j}, or a narrower match"
            )),
        );
    }
}

/// The definition's `shortcuts`: each a valid key with a known action. An
/// entry with an unknown action is left out (a warning, as for nodes).
fn top_level_shortcuts(c: &mut Checker, v: Option<&Value>) -> Vec<Shortcut> {
    let Some(v) = v else {
        return Vec::new();
    };
    let Some(entries) = v.as_array() else {
        c.error(
            "/shortcuts",
            "shortcuts must be an array",
            Some("[{\"key\": \"cmd-n\", \"action\": ...}]".into()),
        );
        return Vec::new();
    };
    let mut out = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        let p = format!("/shortcuts/{i}");
        let s: Shortcut = match serde_json::from_value(e.clone()) {
            Ok(s) => s,
            Err(err) => {
                c.error(
                    &p,
                    format!("invalid shortcut: {err}"),
                    Some(format!("{{{}}}", prop_names::<Shortcut>().join(", "))),
                );
                continue;
            }
        };
        c.shortcut(&format!("{p}/key"), &s.key, Ctx::Layout);
        if let Some(w) = &s.when {
            c.condition(&format!("{p}/when"), w, Ctx::Layout);
        }
        if c.action(&format!("{p}/action"), &s.action, Ctx::Layout, RunBy::Node) {
            out.push(s);
        }
    }
    out
}

/// Ids of the textareas in `n`, in layout order.
fn textareas_in(n: &Node, out: &mut Vec<String>) {
    if let NodeKind::Textarea(_) = n.kind {
        out.push(n.id.clone());
    }
    for c in &n.children {
        textareas_in(c, out);
    }
}

/// Ids of the main layout's input nodes (their values are `$.input.<id>`),
/// and in a template its own textareas (one per item).
#[derive(Default, Clone)]
struct Inputs {
    textareas: Vec<String>,
    selects: Vec<String>,
    item_textareas: Vec<String>,
}

impl Inputs {
    fn all(&self) -> Vec<String> {
        self.textareas
            .iter()
            .chain(&self.selects)
            .chain(&self.item_textareas)
            .cloned()
            .collect()
    }
}

fn collect_inputs(n: &Node, out: &mut Inputs) {
    match n.kind {
        NodeKind::Textarea(_) => out.textareas.push(n.id.clone()),
        NodeKind::Select(_) => out.selects.push(n.id.clone()),
        _ => {}
    }
    for c in &n.children {
        collect_inputs(c, out);
    }
}

/// `$.input.<id>` keys an interpolated string refers to.
fn input_refs(template: &str) -> Vec<String> {
    let Ok(pieces) = path::parse_template(template) else {
        return Vec::new();
    };
    pieces
        .into_iter()
        .filter_map(|p| match p {
            path::Piece::Path(p) if p.root == Root::Data && p.first_key() == Some("input") => {
                match p.segments.get(1) {
                    Some(path::Segment::Key(k)) => Some(k.clone()),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

/// The textareas and selects an action names: `send_prompt`'s `input` and
/// `attach_files`' `value` (a textarea of `layout`), and `$.input.<id>` in
/// its interpolated arguments (the strings of a JSON argument such as
/// `send_rpc`'s `rpc` included).
fn check_action_inputs(c: &mut Checker, ptr: &str, spec: &ActionSpec, inputs: &Inputs) {
    let textarea = match spec {
        ActionSpec::SendPrompt { input: Some(input) } => Some(("input", input)),
        ActionSpec::AttachFiles { value } => Some(("value", value)),
        _ => None,
    };
    if let Some((arg, input)) = textarea
        && !inputs.textareas.iter().any(|t| t == input)
    {
        c.error(
            &format!("{ptr}/{arg}"),
            format!("no textarea with id `{input}`"),
            Some(format!("one of: {}", inputs.textareas.join(", "))),
        );
    }
    for (arg, value) in spec.args() {
        let at = format!("{ptr}/{}", escape(&arg.name));
        let mut texts = Vec::new();
        match (&arg.kind, &value) {
            (ArgKind::Text | ArgKind::Choice { template: true, .. }, Value::String(text)) => {
                texts.push((at, text.as_str()))
            }
            (ArgKind::Json, v) => json_strings(&at, v, &mut texts),
            _ => {}
        }
        for (at, text) in texts {
            for key in input_refs(text) {
                if !inputs.all().contains(&key) {
                    c.error(
                        &at,
                        format!("no textarea or select with id `{key}`"),
                        Some(format!("one of: {}", inputs.all().join(", "))),
                    );
                }
            }
        }
    }
}

/// The strings in a JSON value, with their pointers under `ptr`.
fn json_strings<'a>(ptr: &str, v: &'a Value, out: &mut Vec<(String, &'a str)>) {
    match v {
        Value::String(s) => out.push((ptr.to_owned(), s)),
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                json_strings(&format!("{ptr}/{i}"), x, out);
            }
        }
        Value::Object(o) => {
            for (k, x) in o {
                json_strings(&format!("{ptr}/{}", escape(k)), x, out);
            }
        }
        _ => {}
    }
}

/// Checks that every `drop_files` names a textarea of the layout.
fn check_drop_files(c: &mut Checker, n: &Node, inputs: &Inputs) {
    if let NodeKind::Row(p) | NodeKind::Column(p) | NodeKind::Scroll(p) = &n.kind
        && let Some(t) = &p.drop_files
        && !inputs.textareas.contains(t)
    {
        c.error(
            &format!("{}/drop_files", n.pointer),
            format!("no textarea with id `{t}`"),
            Some(format!("one of: {}", inputs.textareas.join(", "))),
        );
    }
    for ch in &n.children {
        check_drop_files(c, ch, inputs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::DEFAULT_DEFINITION;

    #[test]
    fn default_definition_is_valid() {
        let c = check(DEFAULT_DEFINITION);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);
        assert!(c.ok());
    }

    /// The node with id `id` in `n`, if any.
    fn find<'a>(n: &'a Node, id: &str) -> Option<&'a Node> {
        if n.id == id {
            return Some(n);
        }
        n.children.iter().find_map(|c| find(c, id))
    }

    /// design.md: a dialog's Cancel is on its own line below the other
    /// controls, for every kind of dialog.
    #[test]
    fn default_dialogs_have_cancel_on_its_own_line() {
        let d = check(DEFAULT_DEFINITION).definition.unwrap();
        let pending = d
            .templates
            .iter()
            .find_map(|t| find(&t.layout, "ext-pending"))
            .unwrap();
        let last = pending.children.last().unwrap();
        assert!(find(last, "ext-cancel").is_some());
        assert!(matches!(&last.kind, NodeKind::Row(_)));
        assert_eq!(last.children.len(), 1);
        let buttons = find(pending, "ext-buttons").unwrap();
        assert!(find(buttons, "ext-cancel").is_none());
    }

    /// The optional fields a definition reads; definitions that read them
    /// are valid and get them.
    #[test]
    fn definitions_name_the_optional_fields_they_read() {
        let uses = |text: &str| check(text).definition.expect("valid").uses;
        // The default reads tool results only for their images.
        assert_eq!(
            uses(DEFAULT_DEFINITION),
            DataUses {
                result_images: true,
                ..DataUses::NONE
            }
        );
        let def = |tool: &str, menu: &str| {
            format!(
                r#"{{"version": 1, "layout": {{"id": "root", "type": "column", "children": [
                    {{"id": "l", "type": "virtual_list", "items": "$.current.items"}},
                    {{"id": "m", "type": "menu_button", "icon": "filter", "tooltip": "{menu}", "items": [{{"label": "x"}}]}}
                ]}}, "templates": [
                    {{"name": "t", "match": {{"kind": "tool"}}, "layout": {{"id": "t", "type": "text", "text": "{tool}"}}}},
                    {{"name": "a", "match": {{"kind": "assistant"}}, "layout": {{"id": "a", "type": "text", "text": "{{{{ item.text }}}}"}}}},
                    {{"name": "s", "match": {{"kind": "session"}}, "layout": {{"id": "s", "type": "text", "text": "{{{{ item.id }}}}"}}}}
                ]}}"#
            )
        };
        assert_eq!(uses(&def("{{ item.summary }}", "")), DataUses::NONE);
        assert_eq!(
            uses(&def("{{ item.result.content }}", "")),
            DataUses {
                result: true,
                result_images: true,
                ..DataUses::NONE
            }
        );
        // Menu tooltips are interpolated too.
        assert_eq!(
            uses(&def("", "{{ $.sessions[0].raw.cmd }}")),
            DataUses {
                session_raw: true,
                ..DataUses::NONE
            }
        );
        // Every session's outbox, once read.
        assert_eq!(
            uses(&def("", "{{ $.outbox[0].host }} {{ $.outbox[0].text }}")),
            DataUses {
                outbox: true,
                ..DataUses::NONE
            }
        );
        // Items without a template are shown whole (`$.outbox` is not an
        // item's field).
        let untemplated = r#"{"version": 1, "layout": {"id": "l", "type": "virtual_list", "items": "$.current.items"}}"#;
        assert_eq!(
            uses(untemplated),
            DataUses {
                outbox: false,
                ..DataUses::ALL
            }
        );
    }

    /// A dialog template answers with a `for_each` of buttons over
    /// `item.choices` (whose `item` is a choice) and a textarea of its own
    /// (one per item, named by `$.input.<id>` in the item's actions).
    #[test]
    fn dialog_templates_repeat_and_take_text() {
        let def = |template: &str| {
            format!(
                r#"{{"version": 1, "layout": {{"id": "root", "type": "column", "children": [
                    {{"id": "l", "type": "virtual_list", "items": "$.current.items"}},
                    {{"id": "composer", "type": "textarea"}}
                ]}}, "templates": [
                    {{"name": "d", "match": {{"kind": "request"}}, "layout": {template}}}
                ]}}"#
            )
        };
        let ok = def(r#"{"id": "d", "type": "column", "children": [
                {"id": "each", "type": "for_each", "items": "item.choices", "children": [
                    {"id": "b", "type": "button", "label": "{{ item.value }}",
                     "action": {"name": "answer_dialog", "value": "{{ item.value }}"}}]},
                {"id": "t", "type": "textarea", "value": "{{ item.prefill }}",
                 "submit": {"name": "answer_dialog", "value": "{{ $.input.t }}"}},
                {"id": "y", "type": "button", "label": "Yes",
                 "action": {"name": "answer_dialog", "confirmed": true}},
                {"id": "c", "type": "button", "label": "Cancel",
                 "action": {"name": "answer_dialog", "cancelled": true, "request_id": "{{ item.request_id }}"}}
            ]}"#);
        let c = check(&ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);
        let t = &c.definition.unwrap().templates[0];
        assert!(
            matches!(&t.layout.children[0].kind, NodeKind::ForEach(f) if f.items == "item.choices")
        );

        let issues = |template: &str| -> Vec<(Severity, String, String)> {
            check(&def(template))
                .issues
                .into_iter()
                .map(|i| (i.severity, i.pointer, i.message))
                .collect()
        };
        let at = |template: &str, pointer: &str| {
            let found = issues(template);
            assert!(
                found.iter().any(|(_, p, _)| p == pointer),
                "{pointer} in {found:#?}"
            );
            found
        };
        // Inside `for_each`, `item` is an element: a typo is found against
        // the element's keys.
        let found = at(
            r#"{"id": "each", "type": "for_each", "items": "item.choices", "children": [
                {"id": "b", "type": "text", "text": "{{ item.vale }}"}]}"#,
            "/templates/0/layout/children/0/text",
        );
        assert!(found[0].2.contains("did you mean `value`"), "{found:?}");
        assert_eq!(found[0].0, Severity::Warning);
        // A list that is not one, and no children.
        at(
            r#"{"id": "each", "type": "for_each", "items": "item.choises", "children": [
                {"id": "b", "type": "text", "text": "x"}]}"#,
            "/templates/0/layout/items",
        );
        at(
            r#"{"id": "each", "type": "for_each", "items": "item.choices"}"#,
            "/templates/0/layout",
        );
        // No textarea inside a for_each, and none of the window's own
        // textarea props in a template.
        at(
            r#"{"id": "each", "type": "for_each", "items": "item.choices", "children": [
                {"id": "t", "type": "textarea"}]}"#,
            "/templates/0/layout/children/0",
        );
        for (prop, value) in [
            ("autofocus", "true"),
            ("change", r#""send_prompt""#),
            ("keys", r#"[{"key": "escape", "action": "abort"}]"#),
        ] {
            let found = at(
                &format!(r#"{{"id": "t", "type": "textarea", "{prop}": {value}}}"#),
                &format!("/templates/0/layout/{prop}"),
            );
            assert!(found.iter().all(|i| i.0 == Severity::Error), "{found:?}");
        }
        // `$.input.<id>` names a textarea of the layout or of the template.
        at(
            r#"{"id": "b", "type": "button", "label": "x",
                "action": {"name": "answer_dialog", "value": "{{ $.input.nope }}"}}"#,
            "/templates/0/layout/action/value",
        );
        assert!(
            issues(
                r#"{"id": "b", "type": "button", "label": "x",
                "action": {"name": "answer_dialog", "value": "{{ $.input.composer }}"}}"#
            )
            .is_empty()
        );
        // Exactly one answer.
        for action in [
            r#"{"name": "answer_dialog"}"#,
            r#"{"name": "answer_dialog", "value": "x", "cancelled": true}"#,
        ] {
            let found = at(
                &format!(r#"{{"id": "b", "type": "button", "label": "x", "action": {action}}}"#),
                "/templates/0/layout/action",
            );
            assert!(found[0].2.contains("exactly one"), "{found:?}");
        }
        // `confirmed` is a boolean.
        let found = at(
            r#"{"id": "b", "type": "button", "label": "x",
                "action": {"name": "answer_dialog", "confirmed": "yes"}}"#,
            "/templates/0/layout/action",
        );
        assert!(found[0].2.contains("expected a boolean"), "{found:?}");
    }

    fn pointers(text: &str) -> Vec<(Severity, String)> {
        check(text)
            .issues
            .into_iter()
            .map(|i| (i.severity, i.pointer))
            .collect()
    }

    #[test]
    fn inputs_are_checked_in_every_action() {
        // Menu entries, context-menu entries and the strings of a
        // `send_rpc` payload name inputs too.
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "t", "type": "textarea", "submit": "send_prompt"},
            {"id": "m", "type": "menu_button", "icon": "filter", "items": [
                {"label": "a", "action": {"name": "send_prompt", "input": "nope"}},
                {"label": "b", "action": {"name": "set_filter", "field": "query", "value": "{{ $.input.nope2 }}"}}
            ]},
            {"id": "p", "type": "pressable", "action": "cancel_stop", "context_menu": [
                {"label": "c", "action": {"name": "set_filter", "field": "query", "value": "{{ $.input.nope3 }}"}}
            ], "children": [{"id": "pt", "type": "text", "text": "x"}]}
        ]}, "shortcuts": [
            {"key": "cmd-k", "action": {"name": "send_rpc", "rpc": {"type": "prompt", "message": "{{ $.input.nope }}"}}},
            {"key": "cmd-j", "action": {"name": "send_rpc", "rpc": {"type": "prompt", "message": "{{ $.input.t }}"}}}
        ]}"#;
        let p = pointers(text);
        let errors: Vec<&str> = p
            .iter()
            .filter(|(s, _)| *s == Severity::Error)
            .map(|(_, ptr)| ptr.as_str())
            .collect();
        assert_eq!(
            errors,
            [
                "/layout/children/1/items/0/action/input",
                "/layout/children/1/items/1/action/value",
                "/layout/children/2/context_menu/0/action/value",
                "/shortcuts/0/action/rpc/message",
            ]
        );
    }

    #[test]
    fn defaults_from_where_an_action_runs_must_exist() {
        let errors = |text: &str| -> Vec<String> {
            check(text)
                .issues
                .into_iter()
                .filter(|i| i.severity == Severity::Error)
                .map(|i| format!("{} {}", i.pointer, i.message))
                .collect()
        };
        // In the layout there is no item, and only a textarea's own
        // actions send its text by default.
        let layout = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "button", "label": "a", "action": "send_prompt"},
            {"id": "b", "type": "button", "label": "b", "action": "open_session"},
            {"id": "c", "type": "button", "label": "c", "action": {"name": "answer_dialog", "cancelled": true}},
            {"id": "d", "type": "button", "label": "d", "action": "toggle_host"},
            {"id": "t", "type": "textarea", "submit": "send_prompt", "keys": [{"key": "cmd-k", "action": "send_prompt"}]},
            {"id": "e", "type": "button", "label": "e", "action": {"name": "open_session", "session": "s"}}
        ]}}"#;
        let e = errors(layout);
        assert_eq!(e.len(), 4, "{e:#?}");
        assert!(e[0].starts_with("/layout/children/0/action send_prompt needs an `input`"));
        assert!(e[1].starts_with("/layout/children/1/action `open_session` needs a `session`"));
        assert!(e[2].starts_with("/layout/children/2/action `answer_dialog` needs a `request_id`"));
        assert!(e[3].starts_with("/layout/children/3/action `toggle_host` needs a `value`"));
        // In a template, the item must have the key the action defaults to:
        // tool items have no `id`, session rows have one.
        let template = r#"{"version": 1, "layout": {"id": "root", "type": "column"}, "templates": [
            {"name": "tool", "match": {"kind": "tool"}, "layout": {"id": "b", "type": "button", "label": "b", "action": "open_session"}},
            {"name": "session", "match": {"kind": "session"}, "layout": {"id": "b", "type": "button", "label": "b", "action": "open_session"}}
        ]}"#;
        let e = errors(template);
        assert_eq!(e.len(), 1, "{e:#?}");
        assert!(
            e[0].starts_with("/templates/0/layout/action `open_session` needs a `session`: an item of kind `tool` has no `id`"),
            "{e:#?}"
        );
    }

    /// Every argument of `ActionSpec::item_default` is checked where it is
    /// left out, the same table the action resolves with: in the layout
    /// (no item) it is an error unless the action takes the open session;
    /// in a template the item must have its key.
    #[test]
    fn every_item_default_is_checked() {
        let errors = |text: &str| -> Vec<String> {
            check(text)
                .issues
                .into_iter()
                .filter(|i| i.severity == Severity::Error)
                .map(|i| format!("{} {}", i.pointer, i.message))
                .collect()
        };
        let bare = |name: &str| match name {
            "answer_dialog" => json!({"name": name, "cancelled": true}),
            "rename_section" => json!({"name": name, "value": "Name"}),
            "move_section" => json!({"name": name, "to": "s9"}),
            "move_to_section" => json!({"name": name, "section": "s9"}),
            _ => json!(name),
        };
        let mut checked = Vec::new();
        for name in action::names() {
            let Some(spec) = ActionProp::parse(bare(name)).spec().cloned() else {
                continue;
            };
            let Some(d) = spec.item_default() else {
                continue;
            };
            let layout = json!({"version": 1, "layout": {"id": "root", "type": "column", "children": [
                {"id": "b", "type": "button", "label": "b", "action": bare(name)}
            ]}});
            let e = errors(&layout.to_string());
            if d.or_open {
                assert!(e.is_empty(), "{name}: {e:#?}");
            } else {
                assert_eq!(
                    e,
                    [format!(
                        "/layout/children/0/action `{name}` needs a `{}` outside a template (there is no item)",
                        d.arg
                    )],
                    "{name}"
                );
                checked.push(name);
            }
        }
        checked.sort_unstable();
        assert_eq!(
            checked,
            [
                "answer_dialog",
                "begin_rename_host",
                "begin_rename_section",
                "cancel_outbox",
                "copy_item",
                "delete_section",
                "dismiss_toast",
                "hide_host",
                "move_section",
                "open_session",
                "rename_host",
                "rename_section",
                "select_item_text",
                "set_model",
                "set_thinking",
                "share_item",
                "show_host",
                "toggle_group",
                "toggle_host",
                "toggle_section",
            ]
        );
        // Items that have the key: a host row's `host`, a model option's
        // `value`, an outbox entry's `key`. Items that do not: a tool's.
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "m", "type": "menu_button", "icon": "filter", "items": [
                {"label": "{{ item.label }}", "for_each": "$.current.model_settings.models", "action": "set_model"},
                {"label": "{{ item.label }}", "for_each": "$.filter.host_items", "action": "set_thinking"}
            ]},
            {"id": "o", "type": "for_each", "items": "$.session.outbox", "children": [
                {"id": "ob", "type": "button", "label": "x", "action": "cancel_outbox"}
            ]}
        ]}, "templates": [
            {"name": "host", "match": {"kind": "host"}, "layout": {"id": "b", "type": "button", "label": "b", "action": "hide_host"}},
            {"name": "tool", "match": {"kind": "tool"}, "layout": {"id": "b", "type": "button", "label": "b", "action": "rename_host"}}
        ]}"#;
        let e = errors(text);
        assert_eq!(
            e,
            [
                "/layout/children/0/items/1/action `set_thinking` needs a `value`: an entry of `$.filter.host_items` has no `value` to default to",
                "/templates/1/layout/action `rename_host` needs a `host`: an item of kind `tool` has no `host` to default to",
            ],
            "{e:#?}"
        );
    }

    /// A `session` given without `host` is on `local`: where the item has
    /// a `host`, that is a warning.
    #[test]
    fn a_session_without_its_host_is_a_warning() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "button", "label": "a", "action": {"name": "open_session", "session": "x"}}
        ]}, "templates": [
            {"name": "row", "match": {"kind": "session"}, "layout": {"id": "r", "type": "column", "children": [
                {"id": "a", "type": "button", "label": "a", "action": {"name": "open_session", "session": "{{ item.id }}"}},
                {"id": "b", "type": "button", "label": "b", "action": {"name": "stop_session", "session": "{{ item.id }}"}},
                {"id": "c", "type": "button", "label": "c", "action": {"name": "begin_rename", "session": "{{ item.id }}"}},
                {"id": "d", "type": "button", "label": "d", "action": {"name": "rename_session", "session": "{{ item.id }}", "value": "t"}},
                {"id": "e", "type": "button", "label": "e", "action": {"name": "open_session", "session": "{{ item.id }}", "host": "{{ item.host }}"}},
                {"id": "f", "type": "button", "label": "f", "action": "open_session"}
            ]}},
            {"name": "tool", "match": {"kind": "tool"}, "layout": {"id": "a", "type": "button", "label": "a",
             "action": {"name": "open_session", "session": "x"}}}
        ]}"#;
        let c = check(text);
        assert!(c.ok(), "{:#?}", c.issues);
        let w: Vec<&str> = c
            .issues
            .iter()
            .filter(|i| i.severity == Severity::Warning)
            .map(|i| i.pointer.as_str())
            .collect();
        assert_eq!(
            w,
            [
                "/templates/0/layout/children/0/action/session",
                "/templates/0/layout/children/1/action/session",
                "/templates/0/layout/children/2/action/session",
                "/templates/0/layout/children/3/action/session",
            ],
            "{:#?}",
            c.issues
        );
        assert!(
            c.issues[0]
                .message
                .contains("`session` without `host` is a session on `local`"),
            "{:#?}",
            c.issues
        );
    }

    /// A select's `option_value` and `option_label` are templates whose
    /// `item` is an option.
    #[test]
    fn select_option_templates_are_checked() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "select", "options": "$.filter.host_items",
             "option_value": "{{ item.host }}", "option_label": "{{ item.label }}"},
            {"id": "b", "type": "select", "options": "$.filter.host_items",
             "option_value": "{{ item.hots }}", "option_label": "{{ $.filter.nope }}"},
            {"id": "c", "type": "select", "options": "$.filter.host_items", "option_value": "{{ item.host"}
        ]}}"#;
        let c = check(text);
        let p: Vec<(Severity, &str)> = c
            .issues
            .iter()
            .map(|i| (i.severity, i.pointer.as_str()))
            .collect();
        assert_eq!(
            p,
            [
                (Severity::Warning, "/layout/children/1/option_value"),
                (Severity::Warning, "/layout/children/1/option_label"),
                (Severity::Error, "/layout/children/2/option_value"),
            ],
            "{:#?}",
            c.issues
        );
        assert!(
            c.issues[0].message.contains("did you mean `host`?"),
            "{:#?}",
            c.issues
        );
    }

    #[test]
    fn a_pressables_actions_are_all_checked() {
        // An unknown context-menu action does not hide the errors of the
        // other actions.
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "p", "type": "pressable", "action": {"name": "stop_session", "host": "h"},
             "context_menu": [{"label": "x", "action": "bogus"}],
             "children": [{"id": "pt", "type": "text", "text": "x"}]}
        ]}}"#;
        let p = pointers(text);
        assert!(
            p.contains(&(Severity::Error, "/layout/children/0/action/host".to_owned())),
            "{p:?}"
        );
        assert!(p.contains(&(
            Severity::Warning,
            "/layout/children/0/context_menu/0/action".to_owned()
        )));
    }

    #[test]
    fn menu_button_tooltips_are_templates() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "m", "type": "menu_button", "icon": "filter", "tooltip": "{{ $.session.label", "items": [{"label": "x"}]}
        ]}}"#;
        assert_eq!(
            pointers(text),
            [(Severity::Error, "/layout/children/0/tooltip".to_owned())]
        );
    }

    #[test]
    fn list_sources_must_be_lists() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "f", "type": "for_each", "items": "$.deck.busy", "children": [{"id": "ft", "type": "text", "text": "x"}]},
            {"id": "l", "type": "virtual_list", "items": "$.deck"},
            {"id": "s", "type": "select", "options": "$.filter"},
            {"id": "sp", "type": "spans", "value": "$.deck.busy"},
            {"id": "m", "type": "menu_button", "icon": "filter", "items": [{"for_each": "$.session", "label": "x"}]},
            {"id": "ok", "type": "for_each", "items": "$.hosts", "children": [{"id": "okt", "type": "text", "text": "x"}]}
        ]}, "templates": [
            {"name": "tool", "match": {"kind": "tool"}, "layout": {"id": "i", "type": "images", "value": "item.summary"}}
        ]}"#;
        let warnings: Vec<String> = check(text)
            .issues
            .into_iter()
            .filter(|i| i.message.contains("not a list"))
            .map(|i| i.pointer)
            .collect();
        assert_eq!(
            warnings,
            [
                "/layout/children/0/items",
                "/layout/children/1/items",
                "/layout/children/2/options",
                "/layout/children/3/value",
                "/layout/children/4/items/0/for_each",
                "/templates/0/layout/value",
            ]
        );
    }

    #[test]
    fn type_fields_are_fields_of_their_kinds() {
        let typed: Vec<&str> = known_kinds()
            .into_iter()
            .filter(|k| data::type_field(k).is_some())
            .collect();
        assert_eq!(typed, ["message", "raw", "tool"]);
        for kind in typed {
            let field = data::type_field(kind).unwrap();
            for shape in item_kinds(kind) {
                assert!(
                    shape.at(&[Segment::Key(field.into())]).is_some(),
                    "{kind} items have no `{field}`"
                );
            }
        }
    }

    #[test]
    fn templates_that_never_apply_are_warnings() {
        let text = r#"{"version": 1, "layout": {"id": "r", "type": "column"}, "templates": [
            {"name": "deck", "match": {"kind": "session", "type": "deck"}, "layout": {"id": "a", "type": "text", "text": "x"}},
            {"name": "bash", "match": {"kind": "tool", "type": "bash"}, "layout": {"id": "b", "type": "text", "text": "x"}},
            {"name": "busy", "match": {"kind": "tool", "when": "item.running"}, "layout": {"id": "c", "type": "text", "text": "x"}},
            {"name": "tool", "match": {"kind": "tool"}, "layout": {"id": "d", "type": "text", "text": "x"}},
            {"name": "bash2", "match": {"kind": "tool", "type": "bash"}, "layout": {"id": "e", "type": "text", "text": "x"}},
            {"name": "any", "match": {"kind": "*"}, "layout": {"id": "f", "type": "text", "text": "x"}},
            {"name": "user", "match": {"kind": "user"}, "layout": {"id": "g", "type": "text", "text": "x"}},
            {"name": "any2", "match": {"kind": "*", "type": "x"}, "layout": {"id": "h", "type": "text", "text": "x"}}
        ]}"#;
        let found: Vec<(String, String)> = check(text)
            .issues
            .into_iter()
            .map(|i| {
                assert_eq!(i.severity, Severity::Warning, "{i:?}");
                (i.pointer, i.message)
            })
            .collect();
        let expected = [
            (
                "/templates/0/match/type",
                "items of kind `session` have no type; `match.type` never matches them",
            ),
            (
                "/templates/4/match",
                "never used: every `tool` item of type `bash` matches /templates/1 first",
            ),
            (
                "/templates/6/match",
                "never used: every `user` item matches /templates/5 first",
            ),
            (
                "/templates/7/match",
                "never used: every item of type `x` matches /templates/5 first",
            ),
        ];
        assert_eq!(found, expected.map(|(p, m)| (p.to_owned(), m.to_owned())));
    }

    #[test]
    fn props_without_effect_are_warnings() {
        let warnings = |children: &str| -> Vec<String> {
            let text = format!(
                r#"{{"version": 1, "layout": {{"id": "root", "type": "column", "children": [{children}]}}}}"#
            );
            let c = check(&text);
            assert!(c.ok(), "{:#?}", c.issues);
            c.issues
                .into_iter()
                .map(|i| {
                    assert_eq!(i.severity, Severity::Warning, "{i:?}");
                    i.pointer
                })
                .collect()
        };
        // Menu entries that are not items.
        assert_eq!(
            warnings(
                r#"{"id": "m", "type": "menu_button", "icon": "filter", "items": [
                    {"separator": true, "action": "cancel_stop", "checked": "$.deck.busy", "for_each": "$.hosts"},
                    {"header": "{{ item }}", "for_each": "$.hosts", "action": "cancel_stop"},
                    {"label": "x", "action": "cancel_stop", "checked": "$.deck.busy"}
                ]}"#
            ),
            [
                "/layout/children/0/items/0/action",
                "/layout/children/0/items/0/checked",
                "/layout/children/0/items/0/for_each",
                "/layout/children/0/items/1/action",
            ]
        );
        // Only rows wrap.
        assert_eq!(
            warnings(
                r#"{"id": "a", "type": "column", "wrap": true}, {"id": "b", "type": "scroll", "wrap": true},
                   {"id": "c", "type": "row", "wrap": true}"#
            ),
            ["/layout/children/0/wrap", "/layout/children/1/wrap"]
        );
        // A preview of every child after the header leaves nothing to open.
        let collapsible = |preview: u32| {
            format!(
                r#"{{"id": "c", "type": "collapsible", "preview": {preview}, "children": [
                    {{"id": "h", "type": "text", "text": "h"}},
                    {{"id": "p", "type": "text", "text": "p"}},
                    {{"id": "b", "type": "text", "text": "b"}}
                ]}}"#
            )
        };
        assert!(warnings(&collapsible(1)).is_empty());
        assert_eq!(warnings(&collapsible(2)), ["/layout/children/0/preview"]);
        // running_only is flipped, not set.
        assert_eq!(
            warnings(
                r#"{"id": "t", "type": "button", "label": "t",
                    "action": {"name": "toggle_filter", "field": "running_only", "value": "true"}}"#
            ),
            ["/layout/children/0/action/value"]
        );
    }

    #[test]
    fn errors_have_pointers() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "text", "text": "{{ $.nope }}"},
            {"id": "a", "type": "text", "txt": "x"},
            {"type": "icon", "symbol": "plus"},
            {"id": "b", "type": "button", "label": "go", "action": {"name": "send_prompt", "input": "missing"}},
            {"id": "c", "type": "text", "text": "{{ item.text }}"},
            {"id": "d", "type": "text", "text": "{{ $.current"}
        ]}}"#;
        let c = check(text);
        assert!(!c.ok());
        let p = pointers(text);
        let e = |s: &str| (Severity::Error, s.to_owned());
        assert!(p.contains(&e("/layout/children/0/text")), "{p:?}");
        assert!(p.contains(&e("/layout/children/1/id")), "{p:?}");
        assert!(p.contains(&e("/layout/children/1/txt")), "{p:?}");
        assert!(p.contains(&e("/layout/children/2")), "{p:?}");
        assert!(p.contains(&e("/layout/children/3/action/input")), "{p:?}");
        assert!(p.contains(&e("/layout/children/4/text")), "{p:?}");
        assert!(p.contains(&e("/layout/children/5/text")), "{p:?}");
        assert!(
            c.issues.iter().all(|i| i.expected.is_some()),
            "{:#?}",
            c.issues
        );
    }

    #[test]
    fn resizable_needs_a_width_within_its_limits() {
        let def = |nodes: &str| {
            format!(
                r#"{{"version": 1, "layout": {{"id": "root", "type": "row", "children": [{nodes}]}},
                "templates": [{{"name": "t", "match": {{"kind": "user"}}, "layout":
                    {{"id": "t", "type": "column", "width": 100, "resizable": {{"min": 50, "max": 200}}}}}}]}}"#
            )
        };
        let ok = def(
            r#"{"id": "a", "type": "column", "width": 260, "resizable": {"min": 200, "max": 480}},
            {"id": "b", "type": "row", "width": 200, "resizable": {"min": 200, "max": 200}},
            {"id": "h", "type": "column", "width": 260, "resizable": {"min": 200, "leave": 400}}"#,
        );
        let p = pointers(&ok);
        let e = |s: &str| (Severity::Error, s.to_owned());
        // Only the template's container is wrong.
        assert_eq!(p, vec![e("/templates/0/layout/resizable")]);

        let bad = def(
            r#"{"id": "a", "type": "column", "resizable": {"min": 200, "max": 480}},
            {"id": "b", "type": "column", "width": 100, "resizable": {"min": 200, "max": 480}},
            {"id": "c", "type": "column", "width": 300, "resizable": {"min": 400, "max": 200}},
            {"id": "d", "type": "scroll", "width": 300, "resizable": {"min": 200, "max": 400}},
            {"id": "f", "type": "column", "width": 300, "resizable": {"min": 200}},
            {"id": "g", "type": "column", "width": 300, "resizable": {"min": 0, "max": 400}}"#,
        );
        let c = check(&bad);
        assert!(!c.ok());
        let p = pointers(&bad);
        for ptr in [
            "/layout/children/0/resizable",
            "/layout/children/1/width",
            "/layout/children/2/resizable",
            "/layout/children/3/resizable",
            "/layout/children/4/resizable",
            "/layout/children/5/resizable",
        ] {
            assert!(p.contains(&e(ptr)), "{ptr}: {p:?}");
        }
        assert!(
            c.issues.iter().all(|i| i.expected.is_some()),
            "{:#?}",
            c.issues
        );
    }

    #[test]
    fn hidden_and_overlay_are_for_rows_and_columns() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "row", "hidden": "!$.session.writable"},
            {"id": "b", "type": "column", "overlay": true},
            {"id": "c", "type": "scroll", "hidden": "$.session.open", "overlay": true},
            {"id": "d", "type": "row", "hidden": "$.session.nope"}
        ]}}"#;
        let c = check(text);
        let e = |s: &str| (Severity::Error, s.to_owned());
        assert_eq!(
            pointers(text),
            vec![
                e("/layout/children/2/hidden"),
                e("/layout/children/2/overlay"),
                // An unknown path, as in any condition.
                (Severity::Warning, "/layout/children/3/hidden".to_owned()),
            ]
        );
        assert!(!c.ok());
    }

    #[test]
    fn drop_files_names_a_layout_textarea() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "in", "type": "textarea"},
            {"id": "a", "type": "column", "drop_files": "in"},
            {"id": "b", "type": "row", "drop_files": "nope"}
        ]}, "templates": [{"name": "t", "match": {"kind": "user"}, "layout":
            {"id": "t", "type": "column", "drop_files": "in"}}]}"#;
        let c = check(text);
        assert!(!c.ok());
        let e = |s: &str| (Severity::Error, s.to_owned());
        assert_eq!(
            pointers(text),
            vec![
                e("/templates/0/layout/drop_files"),
                e("/layout/children/2/drop_files"),
            ]
        );
        assert!(c.issues.iter().all(|i| i.expected.is_some()));
        // The default definition drops onto its composer.
        let default = crate::ui::DEFAULT_DEFINITION;
        assert!(check(default).ok());
        assert!(default.contains(r#""drop_files": "input""#));
    }

    /// A `long_press_menu` is checked as other menus are: its bindings
    /// against the template's items, its actions, and where it goes.
    #[test]
    fn long_press_menus_are_checked() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "l", "type": "virtual_list", "items": "$.current.items"},
            {"id": "s", "type": "scroll", "long_press_menu": []},
            {"id": "c", "type": "row", "long_press_menu": [{"label": "x", "action": "copy_item"}]}
        ]}, "templates": [
            {"name": "tool", "match": {"kind": "tool"}, "layout": {"id": "t", "type": "column", "long_press_menu": [
                {"label": "Copy Command", "visible": "item.has_command", "action": {"name": "copy_item", "part": "command"}},
                {"label": "y", "visible": "item.has_comand", "action": "copy_item"},
                {"label": "z", "action": {"name": "copy_item", "part": "nope"}}
            ]}},
            {"name": "any", "match": {"kind": "*"}, "layout": {"id": "a", "type": "column", "long_press_menu": [
                {"label": "x", "action": "bogus"}
            ]}}
        ]}"#;
        let c = check(text);
        let at: Vec<(Severity, &str)> = c
            .issues
            .iter()
            .map(|i| (i.severity, i.pointer.as_str()))
            .collect();
        let menu = "/templates/0/layout/long_press_menu";
        for (severity, pointer) in [
            (
                Severity::Error,
                "/layout/children/1/long_press_menu".to_owned(),
            ),
            (
                Severity::Error,
                "/layout/children/2/long_press_menu/0/action".into(),
            ),
            (Severity::Warning, format!("{menu}/1/visible")),
            (Severity::Error, format!("{menu}/2/action/part")),
            (
                Severity::Warning,
                "/templates/1/layout/long_press_menu/0/action".into(),
            ),
        ] {
            assert!(at.contains(&(severity, &pointer)), "{pointer}: {at:#?}");
        }
        assert!(
            !at.iter().any(|(_, p)| p.starts_with(&format!("{menu}/0"))),
            "{at:#?}"
        );
    }

    #[test]
    fn attach_files_names_a_layout_textarea() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "in", "type": "textarea"},
            {"id": "a", "type": "button", "icon": "paperclip",
             "action": {"name": "attach_files", "value": "in"}},
            {"id": "b", "type": "button", "label": "B",
             "action": {"name": "attach_files", "value": "nope"}},
            {"id": "c", "type": "button", "label": "C", "action": "attach_files"}
        ]}, "templates": [{"name": "t", "match": {"kind": "user", "when": "item.key"}, "layout":
            {"id": "t", "type": "column", "children": [
                {"id": "own", "type": "textarea"},
                {"id": "d", "type": "button", "label": "D",
                 "action": {"name": "attach_files", "value": "in"}},
                {"id": "e", "type": "button", "label": "E",
                 "action": {"name": "attach_files", "value": "own"}}
            ]}}]}"#;
        let c = check(text);
        assert!(!c.ok());
        let e = |s: &str| (Severity::Error, s.to_owned());
        // Not a textarea, no textarea named, an item's own textarea (one
        // per item, not the composer's).
        assert_eq!(
            pointers(text),
            vec![
                e("/layout/children/3/action"),
                e("/layout/children/2/action/value"),
                e("/templates/0/layout/children/2/action/value"),
            ]
        );
        assert!(c.issues.iter().all(|i| i.expected.is_some()));
    }

    #[test]
    fn resizable_clamps_to_its_limits() {
        let r = Resizable {
            min: 200.,
            max: Some(480.),
            leave: None,
        };
        assert_eq!(r.clamp(100., 1000.), 200.);
        assert_eq!(r.clamp(300., 1000.), 300.);
        assert_eq!(r.clamp(900., 1000.), 480.);
        // Without `max`, the window less `leave` bounds it, never under
        // `min`.
        let r = Resizable {
            min: 200.,
            max: None,
            leave: Some(400.),
        };
        assert_eq!(r.clamp(900., 1600.), 900.);
        assert_eq!(r.clamp(900., 1000.), 600.);
        assert_eq!(r.clamp(900., 500.), 200.);
    }

    #[test]
    fn unknown_primitive_and_action_are_warnings() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "x", "type": "hologram", "beam": 3},
            {"id": "y", "type": "button", "label": "fly", "action": "teleport"}
        ]}}"#;
        let c = check(text);
        assert!(c.ok(), "{:#?}", c.issues);
        let def = c.definition.unwrap();
        assert!(matches!(
            def.layout.children[0].kind,
            NodeKind::Unsupported { .. }
        ));
        assert!(matches!(
            def.layout.children[1].kind,
            NodeKind::Unsupported { .. }
        ));
        assert_eq!(c.issues.len(), 2);
        assert_eq!(c.issues[0].pointer, "/layout/children/0/type");
        assert_eq!(c.issues[1].pointer, "/layout/children/1/action");
    }

    #[test]
    fn filter_controls_and_views() {
        let ok = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "q", "type": "textarea", "value": "{{ $.filter.query }}",
             "change": {"name": "set_filter", "field": "query", "value": "{{ $.input.q }}"}},
            {"id": "h", "type": "select", "options": "$.filter.host_choices", "default": "{{ $.filter.host_choice }}",
             "change": {"name": "set_filter", "field": "hosts", "value": "{{ $.input.h }}"}},
            {"id": "k", "type": "pressable", "selected": "$.filter.kind_agent",
             "action": {"name": "toggle_filter", "field": "kinds", "value": "agent"}},
            {"id": "r", "type": "button", "label": "x", "action": {"name": "toggle_filter", "field": "running_only"}},
            {"id": "z", "type": "button", "label": "x", "action": "reset_filter"},
            {"id": "v", "type": "button", "label": "x", "action": {"name": "set_view", "value": "screen"}},
            {"id": "l", "type": "virtual_list", "items": "$.log.lines"},
            {"id": "s", "type": "text", "text": "{{ $.screen.text }}"}
        ]}}"#;
        let c = check(ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);

        let bad = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "button", "label": "x", "action": {"name": "set_filter", "value": "x"}},
            {"id": "b", "type": "button", "label": "x", "action": {"name": "set_filter", "field": "color", "value": "x"}},
            {"id": "c", "type": "button", "label": "x", "action": {"name": "set_filter", "field": "query"}},
            {"id": "d", "type": "button", "label": "x", "action": {"name": "toggle_filter", "field": "kinds"}},
            {"id": "e", "type": "button", "label": "x", "action": {"name": "toggle_filter", "field": "query", "value": "x"}},
            {"id": "f", "type": "button", "label": "x", "action": {"name": "set_view", "value": "movie"}},
            {"id": "g", "type": "button", "label": "x", "action": "set_view"},
            {"id": "h", "type": "button", "label": "x", "action": {"name": "reset_filter", "field": "query"}},
            {"id": "i", "type": "textarea", "change": {"name": "set_filter", "field": "query", "value": "{{ $.input.nope }}"}},
            {"id": "j", "type": "textarea", "value": "{{ $.filter"}
        ]}}"#;
        let c = check(bad);
        assert!(!c.ok());
        let p = pointers(bad);
        let e = |s: &str| (Severity::Error, s.to_owned());
        for ptr in [
            "/layout/children/0/action",
            "/layout/children/1/action/field",
            "/layout/children/2/action",
            "/layout/children/3/action",
            "/layout/children/4/action/field",
            "/layout/children/5/action/value",
            "/layout/children/6/action",
            "/layout/children/7/action/field",
            "/layout/children/8/change/value",
            "/layout/children/9/value",
        ] {
            assert!(p.contains(&e(ptr)), "{ptr}: {p:?}");
        }
        // An unknown action in `change` makes a placeholder.
        let unknown = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "q", "type": "textarea", "change": "teleport"}
        ]}}"#;
        let c = check(unknown);
        assert!(c.ok());
        assert!(matches!(
            c.definition.unwrap().layout.children[0].kind,
            NodeKind::Unsupported { .. }
        ));
    }

    #[test]
    fn unknown_actions_in_context_menus_make_placeholders() {
        // An unknown action in a context menu makes a placeholder.
        let unknown = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "d", "type": "pressable", "action": "cancel_stop", "context_menu": [
                {"label": "x", "action": "teleport"}
            ]}
        ]}}"#;
        let c = check(unknown);
        assert!(c.ok());
        assert!(matches!(
            c.definition.unwrap().layout.children[0].kind,
            NodeKind::Unsupported { .. }
        ));
    }

    /// Action issues point at the action or the argument, say what is
    /// wrong and what would be valid, with a close name where there is one.
    #[test]
    fn action_issues_name_the_argument_and_suggest() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "button", "label": "x", "action": "stop_sesion"},
            {"id": "b", "type": "button", "label": "x", "action": {"name": "teleport", "to": "mars"}},
            {"id": "c", "type": "button", "label": "x", "action": {"name": "abort", "cwd": "/"}},
            {"id": "d", "type": "button", "label": "x", "action": {"name": "new_session", "hots": "local"}},
            {"id": "e", "type": "button", "label": "x", "action": {"name": "set_filter", "field": "color", "value": "x"}},
            {"id": "f", "type": "button", "label": "x", "action": {"name": "set_view", "value": "movie"}},
            {"id": "g", "type": "button", "label": "x", "action": {"name": "set_view", "value": "{{ $.session.view }}"}},
            {"id": "h", "type": "button", "label": "x", "action": {"name": "toggle_filter", "field": "kinds", "value": "robot"}},
            {"id": "i", "type": "button", "label": "x", "action": {"name": "open_session", "session": 3}},
            {"id": "j", "type": "button", "label": "x", "action": {"value": "x"}},
            {"id": "k", "type": "button", "label": "x", "action": {"name": "send_rpc"}},
            {"id": "l", "type": "button", "label": "x", "action": {"name": "rename_session", "value": "{{ $.nope }}"}},
            {"id": "m", "type": "button", "label": "x", "action": {"name": "set_group_by", "value": "type"}},
            {"id": "n", "type": "button", "label": "x", "action": {"name": "toggle_group", "value": "hosts"}},
            {"id": "o", "type": "button", "label": "x", "action": {"name": "toggle_group", "value": "{{ $.group_by }}"}}
        ]}}"#;
        let c = check(text);
        assert!(!c.ok());
        let issue = |ptr: &str| {
            c.issues
                .iter()
                .find(|i| i.pointer == ptr)
                .unwrap_or_else(|| panic!("no issue at {ptr}: {:#?}", c.issues))
        };
        let has = |ptr: &str, severity: Severity, message: &str, expected: &str| {
            let i = issue(ptr);
            assert_eq!(i.severity, severity, "{i:?}");
            assert!(i.message.contains(message), "{i:?}");
            assert!(
                i.expected.as_deref().unwrap_or_default().contains(expected),
                "{i:?}"
            );
        };
        let w = Severity::Warning;
        let e = Severity::Error;
        let at = |i: usize, rest: &str| format!("/layout/children/{i}/action{rest}");
        has(
            &at(0, ""),
            w,
            "unknown action `stop_sesion`; the node renders as unsupported; did you mean `stop_session`?",
            "send_prompt, abort, dequeue, open_session",
        );
        has(&at(1, "/name"), w, "unknown action `teleport`", "set_view");
        has(&at(2, "/cwd"), e, "`abort` takes no `cwd`", "no arguments");
        has(
            &at(3, "/hots"),
            e,
            "`new_session` takes no `hots`; did you mean `host`?",
            "host",
        );
        has(
            &at(3, ""),
            e,
            "`new_session` needs a `host`",
            "babysit host",
        );
        has(
            &at(4, "/field"),
            e,
            "unknown filter field `color`",
            "query, hosts, kinds, running_only, online_only, active_only",
        );
        has(
            &at(5, "/value"),
            e,
            "unknown view `movie`",
            "transcript, log, screen",
        );
        has(
            &at(7, "/value"),
            e,
            "unknown session kind `robot`",
            "agent, subagent, process",
        );
        has(&at(8, "/session"), e, "must be a string", "Session id");
        has(&at(9, ""), e, "needs a string `name`", "send_prompt");
        has(&at(10, ""), e, "`send_rpc` needs a `rpc`", "\"rpc\"");
        // Bindings in arguments resolve against the data model.
        has(
            &at(11, "/value"),
            e,
            "unknown data root `nope`",
            "$.session",
        );
        has(
            &at(12, "/value"),
            e,
            "unknown group by `type`",
            "host, kind",
        );
        has(
            &at(13, "/value"),
            e,
            "unknown group `hosts`",
            "agents, subagents, processes",
        );
        // A view or a group from a binding is checked when it runs.
        assert!(!c.issues.iter().any(|i| i.pointer.starts_with(&at(6, ""))));
        assert!(!c.issues.iter().any(|i| i.pointer.starts_with(&at(14, ""))));
        // Unknown actions make placeholders; the others are rejected.
        assert_eq!(
            c.issues.iter().filter(|i| i.severity == w).count(),
            2,
            "{:#?}",
            c.issues
        );
        assert!(c.issues.iter().all(|i| i.expected.is_some()));
    }

    #[test]
    fn session_primitives_and_action_arguments() {
        let ok = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "host", "type": "select", "options": "$.hosts", "default": "local"},
            {"id": "go", "type": "button", "label": "Start", "action": {"name": "new_session", "host": "{{ $.input.host }}"}},
            {"id": "stop", "type": "button", "label": "Stop", "action": "stop_session"},
            {"id": "list", "type": "virtual_list", "items": "$.sessions", "follow_tail": false}
        ]}, "templates": [
            {"name": "row", "match": {"kind": "session"}, "layout": {"id": "r", "type": "pressable",
             "action": "open_session", "selected": "item.selected", "direction": "row",
             "indent": 19, "level": "item.depth",
             "children": [{"id": "t", "type": "text", "text": "{{ item.id }}"}]}}
        ]}"#;
        let c = check(ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);
        let def = c.definition.unwrap();
        assert!(matches!(def.layout.children[0].kind, NodeKind::Select(_)));
        assert!(matches!(
            def.templates[0].layout.kind,
            NodeKind::Pressable(_)
        ));
        assert_eq!(def.templates[0].layout.children.len(), 1);

        let bad = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "button", "label": "x", "action": "new_session"},
            {"id": "b", "type": "button", "label": "x", "action": {"name": "new_session", "host": "{{ $.input.nope }}"}},
            {"id": "c", "type": "button", "label": "x", "action": {"name": "abort", "cwd": "/"}},
            {"id": "d", "type": "button", "label": "x", "action": {"name": "open_session", "host": "local"}},
            {"id": "e", "type": "select", "options": "hosts"},
            {"id": "f", "type": "pressable", "action": "open_session", "selected": "$.nope"},
            {"id": "g", "type": "button", "label": "x", "action": {"name": "send_prompt", "input": "e"}},
            {"id": "h", "type": "pressable", "action": "open_session", "level": "$.nope"}
        ]}, "templates": [
            {"name": "t", "match": {"kind": "*"}, "layout": {"id": "s", "type": "select", "options": "item.x"}}
        ]}"#;
        let c = check(bad);
        assert!(!c.ok());
        let p = pointers(bad);
        let e = |s: &str| (Severity::Error, s.to_owned());
        for want in [
            "/layout/children/0/action",
            "/layout/children/1/action/host",
            "/layout/children/2/action/cwd",
            "/layout/children/3/action/host",
            "/layout/children/4/options",
            "/layout/children/5/selected",
            "/layout/children/6/action/input",
            "/layout/children/7/level",
            "/templates/0/layout",
        ] {
            assert!(p.contains(&e(want)), "{want} missing in {p:?}");
        }
        assert!(
            c.issues
                .iter()
                .all(|i| i.expected.is_some() || i.message.contains("inside a template")),
            "{:#?}",
            c.issues
        );
    }

    #[test]
    fn collapsible_markdown_breaks_and_disabled_textarea() {
        let ok = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "in", "type": "textarea", "disabled": "!$.session.connected"}
        ]}, "templates": [
            {"name": "t", "match": {"kind": "tool"}, "layout": {"id": "c", "type": "collapsible",
             "open": "item.running", "surface": "card", "children": [
                {"id": "h", "type": "text", "text": "{{ item.tool_name }}"},
                {"id": "b", "type": "markdown", "text": "{{ item.result_text }}", "breaks": true}
             ]}}
        ]}"#;
        let c = check(ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);
        let def = c.definition.unwrap();
        assert!(matches!(
            def.templates[0].layout.kind,
            NodeKind::Collapsible(CollapsibleProps {
                surface: Some(Surface::Card),
                ..
            })
        ));
        assert_eq!(def.templates[0].layout.children.len(), 2);
        assert!(matches!(
            &def.templates[0].layout.children[1].kind,
            NodeKind::Markdown(MarkdownProps { breaks: true, .. })
        ));

        let bad = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "in", "type": "textarea", "disabled": "$.nope"},
            {"id": "c1", "type": "collapsible"},
            {"id": "c2", "type": "collapsible", "open": "item.x", "children": [{"id": "h", "type": "text", "text": "h"}]}
        ]}}"#;
        let p = pointers(bad);
        let e = |s: &str| (Severity::Error, s.to_owned());
        for want in [
            "/layout/children/0/disabled",
            "/layout/children/1",
            "/layout/children/2/open",
        ] {
            assert!(p.contains(&e(want)), "{want} missing in {p:?}");
        }
    }

    /// A collapsible's `toggle` names a node of its header outside a
    /// `for_each`; the target defaults to the header's leading element.
    #[test]
    fn collapsible_toggle_target() {
        let def = |toggle: &str| {
            format!(
                r#"{{"version": 1, "layout": {{"id": "root", "type": "column", "children": [
                {{"id": "c", "type": "collapsible", {toggle} "children": [
                    {{"id": "head", "type": "row", "children": [
                        {{"id": "gone", "type": "text", "text": "x", "visible": "$.session.open"}},
                        {{"id": "name", "type": "text", "text": "name"}},
                        {{"id": "each", "type": "for_each", "items": "$.children", "children": [
                            {{"id": "child", "type": "text", "text": "{{{{ item.label }}}}"}}
                        ]}}
                    ]}},
                    {{"id": "body", "type": "text", "text": "body"}}
                ]}}
            ]}}}}"#
            )
        };
        let target = |toggle: &str, data: Value| {
            let c = check(&def(toggle));
            assert!(c.issues.is_empty(), "{:#?}", c.issues);
            let d = c.definition.unwrap();
            let node = &d.layout.children[0];
            node.toggle_target(path::Scope::new(&data))
                .map(|n| n.id.clone())
        };
        let open = json!({"session": {"open": true}});
        let closed = json!({"session": {"open": false}});
        assert_eq!(
            target(r#""toggle": "name","#, open.clone()).as_deref(),
            Some("name")
        );
        // Without `toggle`: the first shown leaf of the header.
        assert_eq!(target("", open).as_deref(), Some("gone"));
        assert_eq!(target("", closed).as_deref(), Some("name"));

        let e = |s: &str| (Severity::Error, s.to_owned());
        for bad in [
            r#""toggle": "body","#,
            r#""toggle": "child","#,
            r#""toggle": "each","#,
        ] {
            let p = pointers(&def(bad));
            assert!(p.contains(&e("/layout/children/0/toggle")), "{bad}: {p:?}");
        }
    }

    #[test]
    fn design_system_primitives() {
        let ok = r#"{"version": 1, "layout": {"id": "root", "type": "row", "children": [
            {"id": "bar", "type": "row", "surface": "bar", "separator": ["top"], "drag": true, "children": [
                {"id": "i", "type": "icon", "symbol": "globe", "style": "tertiary"},
                {"id": "t", "type": "text", "text": "x", "style": "headline", "truncate": true},
                {"id": "plus", "type": "button", "icon": "plus", "variant": "borderless", "hover_only": true,
                 "action": {"name": "begin_new_session", "host": "local"}},
                {"id": "m", "type": "menu_button", "icon": "filter", "upward": true, "active": "!$.filter.is_default", "items": [
                    {"header": "Hosts"},
                    {"label": "{{ item.label }}", "for_each": "$.filter.host_items", "checked": "item.checked",
                     "action": {"name": "toggle_filter", "field": "hosts", "value": "{{ item.host }}"}},
                    {"separator": true},
                    {"label": "Running Only", "checked": "$.filter.running_only", "action": {"name": "toggle_filter", "field": "running_only"}}
                ]}
            ]},
            {"id": "sheet", "type": "sheet", "visible": "$.app.sheets.new_session", "dismiss": "cancel_new_session", "children": [
                {"id": "create", "type": "button", "label": "Create", "action": {"name": "new_session", "host": "{{ $.app.sheets.new_session.host }}"}}
            ]}
        ]}}"#;
        let c = check(ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);

        let bad = r#"{"version": 1, "layout": {"id": "root", "type": "row", "children": [
            {"id": "a", "type": "text", "text": "x", "color": "red"},
            {"id": "b", "type": "button", "action": "abort"},
            {"id": "c", "type": "menu_button", "icon": "filter", "items": [{"label": "x", "separator": true}]},
            {"id": "d", "type": "icon", "symbol": "rocket"}
        ]}}"#;
        let p = pointers(bad);
        let e = |s: &str| (Severity::Error, s.to_owned());
        for want in [
            "/layout/children/0/color",
            "/layout/children/1",
            "/layout/children/2/items/0",
            "/layout/children/3",
        ] {
            assert!(p.contains(&e(want)), "{want} missing in {p:?}");
        }
    }

    /// A `toast` is a container in `layout` with an optional `dismiss`
    /// action; it is checked like a sheet.
    #[test]
    fn toast_is_a_layout_container_with_a_dismiss_action() {
        let ok = r#"{"version": 1, "layout": {"id": "root", "type": "row", "children": [
            {"id": "t", "type": "toast", "visible": "$.app.update.toast", "dismiss": "dismiss_update",
             "gap": 8, "max_width": 480, "children": [
                {"id": "t-icon", "type": "icon", "symbol": "check_circle", "visible": "$.app.update.ready"},
                {"id": "t-busy", "type": "icon", "symbol": "download_circle", "visible": "$.app.update.installing"},
                {"id": "t-text", "type": "text", "text": "babysit {{ $.app.update.version }} is ready", "style": "title"},
                {"id": "t-err", "type": "text", "text": "{{ $.app.update.error }}", "visible": "$.app.update.failed"},
                {"id": "t-go", "type": "button", "label": "Restart to Update", "variant": "default", "action": "apply_update"}
            ]},
            {"id": "plain", "type": "toast", "children": [{"id": "p", "type": "text", "text": "hi"}]}
        ]}}"#;
        let c = check(ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);
        let root = &c.definition.unwrap().layout;
        match &root.children[0].kind {
            NodeKind::Toast(t) => {
                assert_eq!(
                    t.dismiss,
                    Some(ActionProp::Valid(ActionSpec::DismissUpdate {}))
                );
                assert_eq!((t.gap, t.max_width), (Some(8.), Some(480.)));
            }
            other => panic!("not a toast: {other:?}"),
        }
        assert_eq!(root.children[0].children.len(), 5);
        assert!(matches!(&root.children[1].kind, NodeKind::Toast(t) if t.dismiss.is_none()));

        let bad = r#"{"version": 1, "layout": {"id": "root", "type": "row", "children": [
            {"id": "a", "type": "toast", "position": "bottom"},
            {"id": "b", "type": "toast", "max_width": 0},
            {"id": "c", "type": "toast", "visible": "$.app.update.toastt"},
            {"id": "in", "type": "textarea"},
            {"id": "d", "type": "toast", "dismiss": {"name": "set_filter", "field": "query", "value": "{{ $.input.nope }}"}}
        ]}, "templates": [{"name": "t", "match": {"kind": "user"}, "layout":
            {"id": "t", "type": "toast", "children": []}}]}"#;
        let c = check(bad);
        assert!(!c.ok());
        let p = pointers(bad);
        let e = |s: &str| (Severity::Error, s.to_owned());
        let w = |s: &str| (Severity::Warning, s.to_owned());
        for want in [
            e("/layout/children/0/position"),
            e("/layout/children/1/max_width"),
            w("/layout/children/2/visible"),
            e("/layout/children/4/dismiss/value"),
            e("/templates/0/layout"),
        ] {
            assert!(p.contains(&want), "{want:?} missing in {p:?}");
        }
        assert!(
            c.issues.iter().all(|i| i.expected.is_some()),
            "{:#?}",
            c.issues
        );

        // An unknown dismiss action renders the toast as a placeholder.
        let unknown = r#"{"version": 1, "layout": {"id": "root", "type": "row", "children": [
            {"id": "a", "type": "toast", "dismiss": "dismiss_updat"}
        ]}}"#;
        let c = check(unknown);
        assert!(c.ok(), "{:#?}", c.issues);
        assert_eq!(pointers(unknown), vec![w("/layout/children/0/dismiss")]);
        assert!(matches!(
            c.definition.unwrap().layout.children[0].kind,
            NodeKind::Unsupported { .. }
        ));
    }

    /// Paths that do not resolve in the data model are warnings with the
    /// nearest key; `item.` resolves through the template's kind, or a
    /// menu entry's `for_each` list.
    #[test]
    fn unknown_paths_are_warnings_with_the_nearest_key() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "button", "label": "Stop", "disabled": "!$.session.can_stopp", "action": "stop_session"},
            {"id": "b", "type": "text", "text": "{{ $.current.items[0].tool_name }} {{ $.deck.notices[0].txt }}"},
            {"id": "c", "type": "menu_button", "icon": "filter", "tooltip": "{{ $.filter.host_choise }}", "items": [
                {"label": "{{ item.lable }}", "for_each": "$.filter.host_items", "checked": "item.checked",
                 "action": {"name": "toggle_filter", "field": "hosts", "value": "{{ item.host }}"}}
            ]},
            {"id": "d", "type": "button", "label": "x", "action": {"name": "send_rpc", "rpc": {"type": "x", "id": "{{ $.session.idd }}"}}},
            {"id": "e", "type": "text", "text": "{{ $.session.id.x }} {{ $.hosts.first }}"},
            {"id": "l", "type": "virtual_list", "items": "$.current.itemz"}
        ]}, "templates": [
            {"name": "tool", "match": {"kind": "tool", "when": "item.runing"}, "layout": {"id": "t", "type": "text", "text": "{{ item.tool_nam }} {{ item.result.content }}"}},
            {"name": "user", "match": {"kind": "user"}, "layout": {"id": "u", "type": "text", "text": "{{ item.tool_name }}"}},
            {"name": "host", "match": {"kind": "host"}, "layout": {"id": "h", "type": "text", "text": "{{ item.label }} {{ item.count }}"}},
            {"name": "any", "match": {"kind": "*"}, "layout": {"id": "z", "type": "text", "text": "{{ item.thinking }} {{ item.nope }}"}},
            {"name": "odd", "match": {"kind": "hologram"}, "layout": {"id": "o", "type": "text", "text": "{{ item.anything }}"}}
        ]}"#;
        let c = check(text);
        assert!(c.ok(), "warnings only: {:#?}", c.issues);
        let found: Vec<(&str, &str)> = c
            .issues
            .iter()
            .map(|i| {
                assert_eq!(i.severity, Severity::Warning, "{i:?}");
                assert!(i.expected.is_some(), "{i:?}");
                (i.pointer.as_str(), i.message.as_str())
            })
            .collect();
        let has = |ptr: &str, text: &str| {
            assert!(
                found.iter().any(|(p, m)| *p == ptr && m.contains(text)),
                "{ptr}: {text} not in {found:#?}"
            );
        };
        has("/layout/children/0/disabled", "did you mean `can_stop`?");
        has("/layout/children/1/text", "did you mean `text`?");
        has("/layout/children/2/tooltip", "did you mean `host_choice`?");
        has("/layout/children/2/items/0/label", "did you mean `label`?");
        has("/layout/children/3/action/rpc/id", "did you mean `id`?");
        has(
            "/layout/children/4/text",
            "`$.session.id` is a single value",
        );
        has("/layout/children/4/text", "`$.hosts` needs an index");
        has("/layout/children/5/items", "did you mean `items`?");
        has("/templates/0/match/when", "did you mean `running`?");
        has("/templates/0/layout/text", "did you mean `tool_name`?");
        has("/templates/1/layout/text", "an item of kind `user`");
        has("/templates/3/layout/text", "`item.nope`");
        has(
            "/templates/4/match/kind",
            "no list in `$` has items of kind `hologram`",
        );
        assert_eq!(found.len(), 13, "{found:#?}");
    }

    #[test]
    fn placeholders_are_not_interpolated() {
        let c = check(
            r#"{"version": 1, "layout": {"id": "r", "type": "column", "children": [
            {"id": "t", "type": "textarea", "placeholder": "{{ $.session.id }}"}
        ]}}"#,
        );
        assert!(!c.ok());
        assert_eq!(c.issues[0].pointer, "/layout/children/0/placeholder");
    }

    #[test]
    fn invalid_json_is_reported() {
        let c = check("{ not json");
        assert!(!c.ok());
        assert_eq!(c.issues[0].pointer, "");
    }

    /// Keys are bound by `shortcut` on buttons and textareas and by
    /// `shortcuts`: valid keys, outside templates, each bound once, none of
    /// the window's own.
    #[test]
    fn shortcuts_are_valid_keys_bound_once() {
        let ok = r#"{"version": 1,
          "shortcuts": [{"key": "cmd-n", "action": "begin_new_session", "when": "!$.app.sheets.new_session"}],
          "layout": {"id": "root", "type": "column", "children": [
            {"id": "q", "type": "textarea", "variant": "search", "shortcut": "cmd-f"},
            {"id": "stop", "type": "button", "label": "Stop", "action": "abort", "shortcut": "cmd-."}
          ]}}"#;
        let c = check(ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);
        let def = c.definition.unwrap();
        assert_eq!(def.shortcuts.len(), 1);
        assert_eq!(def.shortcuts[0].key, "cmd-n");
        assert_eq!(
            def.shortcuts[0].when.as_deref(),
            Some("!$.app.sheets.new_session")
        );

        let bad = r#"{"version": 1,
          "shortcuts": [
            {"key": "cmd-shift-k", "action": "abort"},
            {"key": "shift-cmd-k", "action": "reset_filter"},
            {"key": "k", "action": "abort"},
            {"key": "cmd-c", "action": "abort"},
            {"key": "cmd-j", "action": "abort", "when": "$.session.nope"},
            {"key": "cmd-l"},
            {"key": "cmd-y", "action": "fly"}
          ],
          "layout": {"id": "root", "type": "column", "children": [
            {"id": "q", "type": "textarea", "shortcut": "cmd-k"},
            {"id": "q2", "type": "textarea", "shortcut": "cmd-K"},
            {"id": "b", "type": "button", "label": "x", "action": "abort", "shortcut": "cmd-k"},
            {"id": "t", "type": "text", "text": "x", "shortcut": "cmd-t"}
          ]},
          "templates": [{"name": "s", "match": {"kind": "session"}, "layout":
            {"id": "r", "type": "button", "label": "x", "action": "open_session", "shortcut": "cmd-o"}}]
        }"#;
        let c = check(bad);
        assert!(!c.ok());
        let p = pointers(bad);
        let e = |s: &str| (Severity::Error, s.to_owned());
        for want in [
            "/layout/children/1/shortcut",
            "/layout/children/2/shortcut",
            "/layout/children/3/shortcut",
            "/shortcuts/1/key",
            "/shortcuts/2/key",
            "/shortcuts/3/key",
            "/shortcuts/5",
            "/templates/0/layout/shortcut",
        ] {
            assert!(p.contains(&e(want)), "{want} missing in {p:#?}");
        }
        for want in ["/shortcuts/4/when", "/shortcuts/6/action"] {
            assert!(
                p.contains(&(Severity::Warning, want.to_owned())),
                "{want} missing in {p:#?}"
            );
        }
        let message = |ptr: &str| {
            c.issues
                .iter()
                .find(|i| i.pointer == ptr)
                .map(|i| i.message.clone())
                .unwrap()
        };
        assert!(
            message("/layout/children/2/shortcut").contains("first at /layout/children/0/shortcut")
        );
        assert!(message("/shortcuts/1/key").contains("bound twice"));
        assert!(message("/shortcuts/3/key").contains("keeps for itself"));
        assert!(message("/shortcuts/2/key").contains("add `cmd` or `ctrl`"));
        // Not an array.
        let p =
            pointers(r#"{"version": 1, "shortcuts": {}, "layout": {"id": "r", "type": "column"}}"#);
        assert!(p.contains(&e("/shortcuts")), "{p:?}");
    }

    /// A textarea's `keys` run while it has focus: Esc and alt with a
    /// named key too, each once per textarea, actions checked.
    #[test]
    fn a_textareas_keys() {
        let ok = r#"{"version": 1, "shortcuts": [{"key": "cmd-k", "action": "reset_filter"}],
          "layout": {"id": "root", "type": "column", "children": [
            {"id": "in", "type": "textarea", "keys": [
                {"key": "escape", "action": "abort", "when": "$.current.streaming"},
                {"key": "alt-up", "action": "dequeue"},
                {"key": "cmd-k", "action": {"name": "send_prompt", "input": "in"}}
            ]}
          ]}}"#;
        let c = check(ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);
        let def = c.definition.unwrap();
        let NodeKind::Textarea(t) = &def.layout.children[0].kind else {
            panic!()
        };
        assert_eq!(t.keys.len(), 3);

        let bad = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "in", "type": "textarea", "keys": [
                {"key": "up", "action": "abort"},
                {"key": "alt-up", "action": "dequeue"},
                {"key": "alt-up", "action": "abort"},
                {"key": "alt-left", "action": "abort"},
                {"key": "cmd-j", "action": "fly"},
                {"key": "cmd-l", "action": {"name": "send_prompt", "input": "nope"}}
            ]}
        ]}}"#;
        let p = pointers(bad);
        let e = |s: &str| (Severity::Error, s.to_owned());
        for want in [
            "/layout/children/0/keys/0/key",
            "/layout/children/0/keys/2/key",
            "/layout/children/0/keys/3/key",
        ] {
            assert!(p.contains(&e(want)), "{want} missing in {p:#?}");
        }
        assert!(p.contains(&(
            Severity::Warning,
            "/layout/children/0/keys/4/action".to_owned()
        )));
        // The input it names is checked.
        assert!(
            p.iter()
                .any(|(s, ptr)| *s == Severity::Error && ptr.ends_with("/action/input")),
            "{p:#?}"
        );
    }

    /// Whether an action can run is `$.actions.<name>`: the fields it
    /// replaced are errors that name it, an action the engine does not
    /// have is a warning, and so is a `disabled` that reads another
    /// action's than its node runs.
    #[test]
    fn actions_paths() {
        let def = r#"{"version": 1,
          "shortcuts": [{"key": "cmd-.", "action": "abort", "when": "$.session.can_abort"}],
          "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "textarea", "disabled": "!$.session.can_send", "submit": "send_prompt"},
            {"id": "b", "type": "button", "label": "Back", "action": "go_back",
             "disabled": "!$.app.nav.can_go_back"},
            {"id": "c", "type": "button", "label": "Stop", "action": "abort",
             "disabled": "!$.actions.abortt.enabled"},
            {"id": "d", "type": "button", "label": "Send", "action": {"name": "send_prompt", "input": "a"},
             "disabled": "!$.actions.abort.enabled"},
            {"id": "e", "type": "textarea", "submit": "send_prompt",
             "disabled": "!$.actions.answer_dialog.enabled"},
            {"id": "f", "type": "button", "label": "Ok", "action": "go_back",
             "disabled": "!$.actions.go_back.enabled"},
            {"id": "g", "type": "button", "label": "Attach",
             "action": {"name": "attach_files", "value": "a"},
             "disabled": "!$.actions.send_prompt.enabled"},
            {"id": "h", "type": "text", "text": "{{ $.session.can_dequeue }} {{ $.app.nav }}"}
          ]}}"#;
        let c = check(def);
        let at = |ptr: &str| -> Vec<(Severity, String)> {
            c.issues
                .iter()
                .filter(|i| i.pointer == ptr)
                .map(|i| (i.severity, i.message.clone()))
                .collect()
        };
        let error = |ptr: &str, text: &str| {
            assert!(
                at(ptr)
                    .iter()
                    .any(|(s, m)| *s == Severity::Error && m.contains(text)),
                "{ptr}: {text} in {:#?}",
                c.issues
            )
        };
        error(
            "/shortcuts/0/when",
            "`$.session.can_abort` was removed: use `$.actions.abort.enabled",
        );
        error(
            "/layout/children/0/disabled",
            "`$.session.can_send` was removed: use `$.actions.send_prompt.enabled`",
        );
        error(
            "/layout/children/1/disabled",
            "`$.app.nav.can_go_back` was removed: use `$.actions.go_back.enabled`",
        );
        error(
            "/layout/children/7/text",
            "`$.session.can_dequeue` was removed",
        );
        error("/layout/children/7/text", "`$.app.nav` was removed");
        let warning = |ptr: &str, text: &str| {
            assert!(
                at(ptr)
                    .iter()
                    .any(|(s, m)| *s == Severity::Warning && m.contains(text)),
                "{ptr}: {text} in {:#?}",
                c.issues
            )
        };
        warning(
            "/layout/children/2/disabled",
            "no action `abortt`; did you mean `abort`?",
        );
        warning(
            "/layout/children/3/disabled",
            "reads `$.actions.abort`, but the node runs `send_prompt`",
        );
        warning(
            "/layout/children/4/disabled",
            "reads `$.actions.answer_dialog`, but the node runs `send_prompt`",
        );
        // Its own action, and a window-only action, are fine.
        assert!(
            at("/layout/children/5/disabled").is_empty(),
            "{:#?}",
            c.issues
        );
        assert!(
            at("/layout/children/6/disabled").is_empty(),
            "{:#?}",
            c.issues
        );
        assert!(
            c.definition.is_none(),
            "removed fields reject the definition"
        );
    }

    /// The Back and adjacent-session actions, and the keys a definition
    /// may bind although text fields bind them too (⌘ arrows, ⌘[, ⌘]),
    /// in `shortcuts`, a button's `shortcut` or a textarea's `keys`; the
    /// selection keys stay the window's. `go_forward` (a browser-like
    /// history, removed) is an unknown action like any other.
    #[test]
    fn back_actions_and_text_field_keys() {
        let ok = r#"{"version": 1,
          "shortcuts": [
            {"key": "cmd-left", "action": "go_back"},
            {"key": "cmd-right", "action": {"name": "open_adjacent_session", "direction": "next"}},
            {"key": "cmd-up", "action": {"name": "open_adjacent_session", "direction": "previous"}},
            {"key": "cmd-down", "action": {"name": "open_adjacent_session", "direction": "next"}}
          ],
          "layout": {"id": "root", "type": "column", "children": [
            {"id": "back", "type": "button", "icon": "chevron_left", "action": "go_back",
             "shortcut": "cmd-[", "disabled": "!$.actions.go_back.enabled"},
            {"id": "in", "type": "textarea", "keys": [{"key": "cmd-]", "action": "go_back"}]}
          ]}}"#;
        let c = check(ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);

        let bad = r#"{"version": 1,
          "shortcuts": [
            {"key": "cmd-left", "action": "go_back"},
            {"key": "cmd-left", "action": "show_list"},
            {"key": "shift-cmd-left", "action": "go_back"},
            {"key": "alt-cmd-up", "action": "go_back"},
            {"key": "cmd-up", "action": "open_adjacent_session"},
            {"key": "cmd-down", "action": {"name": "open_adjacent_session", "direction": "down"}},
            {"key": "cmd-[", "action": {"name": "go_back", "session": "s1"}},
            {"key": "cmd-]", "action": "go_forward"}
          ],
          "layout": {"id": "root", "type": "column", "children": [
            {"id": "t", "type": "text", "text": "{{ $.app.sheets.can_go_up }}"},
            {"id": "h", "type": "text", "text": "{{ $.view.history.can_go_back }}"}
          ]}}"#;
        let c = check(bad);
        let p = pointers(bad);
        let e = |s: &str| (Severity::Error, s.to_owned());
        for want in [
            "/shortcuts/1/key",
            "/shortcuts/2/key",
            "/shortcuts/3/key",
            "/shortcuts/4/action",
            "/shortcuts/5/action/direction",
            "/shortcuts/6/action/session",
        ] {
            assert!(p.contains(&e(want)), "{want} missing in {p:#?}");
        }
        for warn in [
            "/shortcuts/7/action",
            "/layout/children/0/text",
            "/layout/children/1/text",
        ] {
            assert!(
                p.contains(&(Severity::Warning, warn.to_owned())),
                "{warn} missing in {p:#?}"
            );
        }
        let message = |ptr: &str| {
            c.issues
                .iter()
                .find(|i| i.pointer == ptr)
                .map(|i| i.message.clone())
                .unwrap()
        };
        assert!(message("/shortcuts/1/key").contains("bound twice"));
        assert!(message("/shortcuts/2/key").contains("keeps for itself"));
        assert!(message("/shortcuts/5/action/direction").contains("unknown direction `down`"));
        assert!(message("/shortcuts/7/action").contains("unknown action `go_forward`"));
        let expected = c
            .issues
            .iter()
            .find(|i| i.pointer == "/shortcuts/5/action/direction")
            .and_then(|i| i.expected.clone());
        assert_eq!(expected.as_deref(), Some("previous, next"));
    }

    /// A virtual list's `on_reach_start` is checked as any action; a
    /// sheet's `focus` names one of its textareas.
    #[test]
    fn reach_start_and_sheet_focus() {
        let ok = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "l", "type": "virtual_list", "items": "$.current.items", "on_reach_start": "load_earlier"},
            {"id": "s", "type": "sheet", "visible": "$.app.sheets.rename", "focus": "b", "children": [
                {"id": "a", "type": "textarea"},
                {"id": "row", "type": "row", "children": [{"id": "b", "type": "textarea", "value": "{{ $.app.sheets.rename.title }}"}]}
            ]}
        ]}}"#;
        let c = check(ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);
        let def = c.definition.unwrap();
        let NodeKind::VirtualList(l) = &def.layout.children[0].kind else {
            panic!()
        };
        assert_eq!(
            l.on_reach_start.as_ref().and_then(ActionProp::name),
            Some("load_earlier")
        );

        let bad = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "l", "type": "virtual_list", "items": "$.current.items", "on_reach_start": {"name": "set_view", "value": "movie"}},
            {"id": "l2", "type": "virtual_list", "items": "$.log.lines", "on_reach_start": "load_later"},
            {"id": "t", "type": "textarea"},
            {"id": "s", "type": "sheet", "focus": "t", "children": [{"id": "a", "type": "textarea"}]}
        ]}}"#;
        let p = pointers(bad);
        for want in [
            (Severity::Error, "/layout/children/0/on_reach_start/value"),
            (Severity::Warning, "/layout/children/1/on_reach_start"),
            (Severity::Error, "/layout/children/3/focus"),
        ] {
            assert!(
                p.contains(&(want.0, want.1.to_owned())),
                "{want:?} missing in {p:#?}"
            );
        }
    }

    /// The window's keys are under `$.view`: the old places of its sheets
    /// and status do not resolve.
    #[test]
    fn window_keys_are_under_view() {
        let def = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "text", "text": "{{ $.app.sheets.new_session.label }} {{ $.app.sheets.rename.label }} {{ $.app.update.version }} {{ $.view.toasts[0].title }} {{ $.view.ui.status }}"},
            {"id": "b", "type": "text", "text": "{{ $.deck.new_session.label }}"},
            {"id": "c", "type": "text", "text": "{{ $.ui.status }}"}
        ]}}"#;
        let p = pointers(def);
        assert!(
            !p.iter().any(|(_, ptr)| ptr == "/layout/children/0/text"),
            "{p:?}"
        );
        // A key `$.deck` lacks: a warning; `$.ui`, a root `$` lacks: an
        // error.
        assert!(
            p.contains(&(Severity::Warning, "/layout/children/1/text".to_owned())),
            "{p:?}"
        );
        assert!(
            p.contains(&(Severity::Error, "/layout/children/2/text".to_owned())),
            "{p:?}"
        );
    }

    /// A template's textarea is one field per list item, found by the
    /// item's `key`: `ui check` rejects it for items without one. Every
    /// list item in `$` has a key today.
    #[test]
    fn template_textareas_need_keyed_items() {
        assert!(keyless_kinds(&item_kinds("*")).is_empty());
        let keyed = Shape::Object {
            kind: Some("a".into()),
            fields: [("key".to_owned(), Shape::Any)].into_iter().collect(),
        };
        let keyless = Shape::Object {
            kind: Some("b".into()),
            fields: Default::default(),
        };
        assert_eq!(keyless_kinds(&[&keyed, &keyless]), ["b"]);
    }
}
