//! Checks the node trees components make ([`super::script`]): known
//! props, ids that are unique, actions that exist and get what they need.
//! The first thing that is wrong fails the component, which is reported.

use std::collections::HashSet;

use schemars::{JsonSchema, schema_for};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use super::action::{self, ActionProp, ActionSpec, ArgKind};
use super::model::*;
use super::{Node, NodeKind, PRIMITIVES, data, shortcut};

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
    "layer",
];

type Checked<T = ()> = Result<T, String>;

/// Property names of a props type, from its schema.
fn prop_names<T: JsonSchema>() -> Vec<String> {
    let schema = serde_json::to_value(schema_for!(T)).unwrap_or(Value::Null);
    schema["properties"]
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default()
}

/// "; did you mean `x`?" with the name nearest to `name`, if one is near.
fn hint(name: &str, known: &[String]) -> String {
    data::nearest(name, known)
        .map(|n| format!("; did you mean `{n}`?"))
        .unwrap_or_default()
}

/// Checks one node tree a script made.
pub(crate) fn check_node(v: &Value) -> Checked<Node> {
    Checker::default().node("", v)
}

#[derive(Default)]
struct Checker {
    ids: HashSet<String>,
    /// Keys bound by a node so far, in canonical form.
    keys: HashSet<String>,
    /// Inside a `toast_stack`.
    in_stack: bool,
}

fn props<T: DeserializeOwned + JsonSchema>(ty: &str, props: &Map<String, Value>) -> Checked<T> {
    serde_json::from_value::<T>(Value::Object(props.clone())).map_err(|e| {
        let mut allowed = prop_names::<T>();
        if ty == "layer" {
            allowed.push("background".into());
        }
        let e = e.to_string();
        let near = match e.strip_prefix("unknown field `") {
            Some(rest) => hint(rest.split('`').next().unwrap_or(""), &allowed),
            None => String::new(),
        };
        allowed.extend(["id", "visible"].map(String::from));
        if CONTAINERS.contains(&ty) {
            allowed.push("children".into());
        }
        format!(
            "invalid props for `{ty}`: {e}{near} (`{ty}` takes {})",
            allowed.join(", ")
        )
    })
}

/// An action prop: known, with the arguments it needs.
fn action(a: &ActionProp) -> Checked {
    match a {
        ActionProp::Valid(spec) => valid_action(spec),
        ActionProp::Invalid { raw, .. } => Err(invalid_action(raw)),
        ActionProp::Handler(_) => Ok(()),
    }
}

fn opt_action(a: &Option<ActionProp>) -> Checked {
    a.as_ref().map_or(Ok(()), action)
}

fn valid_action(spec: &ActionSpec) -> Checked {
    match spec.problems().first() {
        Some(p) => Err(format!(
            "{}: {} (use {})",
            spec.name(),
            p.message,
            p.expected
        )),
        None => Ok(()),
    }
}

/// What is wrong with an action that does not parse.
fn invalid_action(raw: &Value) -> String {
    let empty = Map::new();
    let (name, args) = match raw {
        Value::String(s) => (s.as_str(), &empty),
        Value::Object(o) => match o.get("name") {
            Some(Value::String(s)) => (s.as_str(), o),
            _ => return "an action needs a string `name`".into(),
        },
        _ => return "an action is a function, a name, or a table with `name`".into(),
    };
    let Some(info) = action::info(name) else {
        let names: Vec<String> = action::names().iter().map(|n| (*n).to_owned()).collect();
        return format!("no action `{name}`{}", hint(name, &names));
    };
    let known: Vec<String> = info.args.iter().map(|a| a.name.clone()).collect();
    for (key, value) in args.iter().filter(|(k, _)| *k != "name") {
        let Some(arg) = info.arg(key) else {
            return format!(
                "`{name}` takes no `{key}`{} ({})",
                hint(key, &known),
                info.arg_list()
            );
        };
        match (&arg.kind, value) {
            (ArgKind::Json, _) => {}
            (ArgKind::Choice { what, values }, Value::String(v)) => {
                if !values.contains(v) {
                    return format!("{name}: unknown {what} `{v}` (use {})", arg.expected());
                }
            }
            (_, Value::String(_)) => {}
            _ => return format!("`{key}` of `{name}` must be a string"),
        }
    }
    if let Some(arg) = info
        .args
        .iter()
        .find(|a| a.required && !args.contains_key(&a.name))
    {
        return format!("`{name}` needs a `{}`: {}", arg.name, arg.expected());
    }
    let mut object = args.clone();
    object.insert("name".into(), name.into());
    let why = serde_json::from_value::<ActionSpec>(Value::Object(object))
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    format!("invalid `{name}` action: {why}")
}

fn menu_entries(items: &[MenuEntry]) -> Checked {
    for (i, e) in items.iter().enumerate() {
        let kinds = [e.label.is_some(), e.header.is_some(), e.separator];
        let what = if kinds.iter().filter(|k| **k).count() != 1 {
            Some("is one of: `label` (an item), `header` or `separator`".to_owned())
        } else if e.label.is_none() && (e.action.is_some() || e.checked.is_some()) {
            Some("takes `action` and `checked` with a `label` only".to_owned())
        } else {
            opt_action(&e.action)
                .err()
                .map(|m| format!("`{}`: {m}", e.label.as_deref().unwrap_or("")))
        };
        if let Some(what) = what {
            return Err(format!("menu entry {}: {what}", i + 1));
        }
    }
    Ok(())
}

fn resizable(ty: &str, width: Option<Length>, r: &Resizable) -> Checked {
    // None of them follows the text size.
    let min = r.min.unscaled();
    let max = r.max.map_or(f32::INFINITY, Length::unscaled);
    let wrong = if ty == "scroll" {
        "is for rows and columns".to_owned()
    } else if !(min.is_finite() && (r.max.is_none() || max.is_finite()) && min > 0. && min <= max) {
        format!("needs 0 < min <= max, not min {min} and max {max}")
    } else if r.max.is_none() && r.leave.is_none() {
        "needs `max` or `leave` (it would grow over the whole window)".into()
    } else if r
        .leave
        .map(Length::unscaled)
        .is_some_and(|l| !(l.is_finite() && l >= 0.))
    {
        "needs a `leave` of 0 or more".into()
    } else if !width
        .map(Length::unscaled)
        .is_some_and(|w| min <= w && w <= max)
    {
        format!("needs a fixed `width` between {min} and {max}")
    } else {
        return Ok(());
    };
    Err(format!("`resizable` {wrong}"))
}

/// The keys of a textarea: valid, each once, with actions that exist.
fn textarea_keys(keys: &[Shortcut]) -> Checked {
    let mut seen = HashSet::new();
    for k in keys {
        if !seen.insert(shortcut::parse_focused(&k.key)?) {
            return Err(format!("`{}` is bound twice in this textarea", k.key));
        }
        action(&k.action).map_err(|m| format!("key `{}`: {m}", k.key))?;
    }
    Ok(())
}

impl Checker {
    /// A node's `shortcut`: valid, and not bound before.
    fn shortcut(&mut self, key: &Option<String>) -> Checked {
        match key {
            Some(k) if !self.keys.insert(shortcut::parse(k)?) => {
                Err(format!("`{k}` is bound twice"))
            }
            _ => Ok(()),
        }
    }

    fn node(&mut self, ptr: &str, v: &Value) -> Checked<Node> {
        let ty = v["type"].as_str().unwrap_or("").to_owned();
        let id = v["id"].as_str().unwrap_or("").to_owned();
        let at = |m: String| match &*id {
            "" => format!("{ty} at `{ptr}`: {m}"),
            _ => format!("{ty} `{id}`: {m}"),
        };
        if id.is_empty() {
            return Err(at("needs an `id`, a string".into()));
        }
        if !self.ids.insert(id.clone()) {
            return Err(at(format!("duplicate id `{id}`")));
        }
        let mut own = v.as_object().cloned().unwrap_or_default();
        for k in ["id", "type", "visible", "children"] {
            own.remove(k);
        }
        let visible = match &v["visible"] {
            Value::Null => true,
            Value::Bool(b) => *b,
            _ => return Err(at("`visible` must be true or false".into())),
        };
        let mut children = Vec::new();
        match &v["children"] {
            Value::Null => {}
            Value::Array(list) if CONTAINERS.contains(&&*ty) => {
                let outer = self.in_stack;
                self.in_stack |= ty == "toast_stack";
                for (i, c) in list.iter().enumerate() {
                    children.push(self.node(&format!("{ptr}/children/{i}"), c)?);
                }
                self.in_stack = outer;
            }
            Value::Array(_) => return Err(at("has no children".into())),
            // `children = {}` of a script.
            Value::Object(o) if o.is_empty() => {}
            _ => return Err(at("`children` must be a list of nodes".into())),
        }
        let background = match (&*ty, own.remove("background")) {
            ("layer", Some(Value::Null) | None) => false,
            ("layer", Some(b)) => {
                children.insert(0, self.node(&format!("{ptr}/background"), &b)?);
                true
            }
            (_, Some(b)) => {
                own.insert("background".into(), b);
                false
            }
            (_, None) => false,
        };
        let mut kind = self.kind(&ty, &own, &children).map_err(at)?;
        if let NodeKind::Layer(p) = &mut kind {
            p.background = background;
        }
        Ok(Node {
            id,
            pointer: ptr.to_owned(),
            visible,
            kind,
            children,
        })
    }

    fn kind(&mut self, ty: &str, p: &Map<String, Value>, children: &[Node]) -> Checked<NodeKind> {
        Ok(match ty {
            "row" | "column" | "scroll" => {
                let c: ContainerProps = props(ty, p)?;
                if let Some(r) = &c.resizable {
                    resizable(ty, c.width, r)?;
                }
                if ty == "scroll" && (c.hidden || c.overlay) {
                    return Err("`hidden` and `overlay` are for rows and columns".into());
                }
                match ty {
                    "row" => NodeKind::Row(c),
                    "column" => NodeKind::Column(c),
                    _ => NodeKind::Scroll(c),
                }
            }
            "sheet" => {
                let t: SheetProps = props(ty, p)?;
                if let Some(f) = &t.focus {
                    let known = children.iter().any(|c| {
                        c.has_component()
                            || c.find(f)
                                .is_some_and(|n| matches!(n.kind, NodeKind::Textarea(_)))
                    });
                    if !known {
                        return Err(format!("focus: no textarea with id `{f}` in this sheet"));
                    }
                }
                opt_action(&t.dismiss)?;
                NodeKind::Sheet(t)
            }
            "toast_stack" if self.in_stack => {
                return Err("cannot be in another toast_stack".into());
            }
            "toast_stack" => NodeKind::ToastStack(props(ty, p)?),
            "toast" => {
                let t: ToastProps = props(ty, p)?;
                if t.max_width
                    .map(Length::unscaled)
                    .is_some_and(|w| !(w.is_finite() && w > 0.))
                {
                    return Err("`max_width` must be positive".into());
                }
                opt_action(&t.dismiss)?;
                NodeKind::Toast(t)
            }
            "progress" => NodeKind::Progress(props(ty, p)?),
            "text" => {
                let t: TextProps = props(ty, p)?;
                opt_action(&t.action)?;
                NodeKind::Text(t)
            }
            "icon" => NodeKind::Icon(props(ty, p)?),
            "spans" => NodeKind::Spans(props(ty, p)?),
            "menu_button" => {
                let t: MenuButtonProps = props(ty, p)?;
                if t.icon.is_some() == t.text.is_some() {
                    return Err("shows one of `icon` or `text`".into());
                }
                menu_entries(&t.items)?;
                NodeKind::MenuButton(t)
            }
            "markdown" => NodeKind::Markdown(props(ty, p)?),
            "virtual_list" => {
                let t: VirtualListProps = props(ty, p)?;
                opt_action(&t.on_reach_start)?;
                NodeKind::VirtualList(t)
            }
            "raw_json" => NodeKind::RawJson(props(ty, p)?),
            "images" => {
                let t: ImagesProps = props(ty, p)?;
                opt_action(&t.action)?;
                NodeKind::Images(t)
            }
            "image_viewer" => {
                let t: ImageViewerProps = props(ty, p)?;
                let margin = t.margin.unscaled();
                if !(margin.is_finite() && margin >= 0.) {
                    return Err("`margin` must be 0 or more".into());
                }
                opt_action(&t.on_zoom)?;
                opt_action(&t.on_tap)?;
                NodeKind::ImageViewer(t)
            }
            "layer" => {
                let t: LayerProps = props(ty, p)?;
                if !(0. ..=1.).contains(&t.dim) {
                    return Err("`dim` must be between 0 and 1".into());
                }
                opt_action(&t.dismiss)?;
                NodeKind::Layer(t)
            }
            "collapsible" => {
                let t: CollapsibleProps = props(ty, p)?;
                let Some(header) = children.first() else {
                    return Err("needs children: the header first, then the body".into());
                };
                // The toggle target: a node of the header, drawn once.
                if let Some(id) = &t.toggle
                    && header.find(id).is_none()
                    && !header.has_component()
                {
                    return Err(format!(
                        "toggle: no node `{id}` in the header `{}`",
                        header.id
                    ));
                }
                NodeKind::Collapsible(t)
            }
            "textarea" => {
                let t: TextareaProps = props(ty, p)?;
                textarea_keys(&t.keys)?;
                self.shortcut(&t.shortcut)?;
                opt_action(&t.submit)?;
                opt_action(&t.change)?;
                NodeKind::Textarea(t)
            }
            "session_view" => {
                let t: SessionViewProps = props(ty, p)?;
                if t.target().is_none() {
                    return Err("`session` must be a session's row or `host/id`".into());
                }
                NodeKind::SessionView(t)
            }
            super::COMPONENT => NodeKind::Component(props(ty, p)?),
            "select" => {
                let t: SelectProps = props(ty, p)?;
                opt_action(&t.change)?;
                NodeKind::Select(t)
            }
            "pressable" => {
                let t: PressableProps = props(ty, p)?;
                menu_entries(t.context_menu.as_deref().unwrap_or_default())?;
                opt_action(&t.action)?;
                for d in &t.drop {
                    if d.accepts.trim().is_empty() {
                        return Err("drop: `accepts` is empty".into());
                    }
                    action(&d.action)?;
                }
                if t.drag.as_ref().is_some_and(|d| d.trim().is_empty()) {
                    return Err("`drag` is empty".into());
                }
                NodeKind::Pressable(t)
            }
            "button" => {
                let t: ButtonProps = props(ty, p)?;
                if t.label.is_none() && t.icon.is_none() {
                    return Err("needs a `label` or an `icon`".into());
                }
                self.shortcut(&t.shortcut)?;
                action(&t.action)?;
                NodeKind::Button(t)
            }
            other => {
                let known: Vec<String> = PRIMITIVES.iter().map(|p| (*p).to_owned()).collect();
                return Err(format!("no node type `{other}`{}", hint(other, &known)));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::check_node;

    fn wrong(v: Value) -> String {
        check_node(&v).expect_err("something is wrong")
    }

    #[test]
    fn a_right_tree_is_taken_as_it_is() {
        let n = check_node(&json!({"type": "row", "id": "r", "visible": false, "gap": 4, "children": [
            {"type": "button", "id": "b", "icon": "plus", "action": "begin_new_session", "shortcut": "cmd-k"},
            {"type": "text", "id": "t", "text": "{{ $.x }}"},
        ]}))
        .unwrap();
        assert!(!n.visible && n.children.len() == 2);
        assert_eq!(n.children[1].pointer, "/children/1");
    }

    #[test]
    fn a_length_follows_the_text_unless_it_is_px() {
        use crate::ui::{Length, NodeKind};
        let n = check_node(&json!({"type": "row", "id": "r",
            "gap": 8, "width": {"px": 64}, "height": 30, "padding": {"px": 4.5}}))
        .unwrap();
        let NodeKind::Row(p) = &n.kind else {
            panic!("{n:?}");
        };
        let (gap, width) = (p.gap.unwrap(), p.width.unwrap());
        assert_eq!((gap, width), (Length::Text(8.), Length::Px(64.)));
        assert_eq!((gap.at(1.5), width.at(1.5)), (12., 64.));
        assert_eq!((gap.at(0.5), width.at(0.5)), (4., 64.));
        // A height does not shrink.
        let height = p.height.unwrap();
        assert_eq!((height.height_at(1.5), height.height_at(0.5)), (45., 30.));
        assert_eq!(width.height_at(0.5), 64.);
        for l in [gap, width, height, p.padding.unwrap()] {
            let json = serde_json::to_value(l).unwrap();
            assert_eq!(serde_json::from_value::<Length>(json).unwrap(), l);
        }
        // What the user drags divides the window: either is real points.
        for width in [json!(260), json!({"px": 260})] {
            check_node(&json!({"type": "row", "id": "r", "width": width,
                "resizable": {"min": 200, "leave": {"px": 400}}}))
            .unwrap();
        }
    }

    #[test]
    fn a_layers_background_is_its_first_child() {
        use crate::ui::{NodeKind, Picture};
        let picture = Picture::new("image/png", None, std::sync::Arc::new(()));
        let n = check_node(&json!({"type": "layer", "id": "l",
            "background": {"type": "image_viewer", "id": "i", "image": picture},
            "children": [{"type": "text", "id": "t", "text": ""}],
        }))
        .unwrap();
        let NodeKind::Layer(p) = &n.kind else {
            panic!("{n:?}");
        };
        assert!(p.background && p.dismiss_outside && p.dim == 0.55);
        assert_eq!(n.children[0].pointer, "/background");
        let NodeKind::ImageViewer(p) = &n.children[0].kind else {
            panic!("{n:?}");
        };
        assert_eq!(p.image, picture);
        let n = check_node(&json!({"type": "layer", "id": "l"})).unwrap();
        assert!(matches!(&n.kind, NodeKind::Layer(p) if !p.background));
    }

    #[test]
    fn what_is_wrong_is_said_with_its_node() {
        let row = |children: Value| json!({"type": "row", "id": "r", "children": children});
        let text = |id: &str| json!({"type": "text", "id": id, "text": ""});
        let button =
            |action: Value| json!({"type": "button", "id": "b", "label": "", "action": action});
        let menu = |entry: Value| json!({"type": "menu_button", "id": "m", "icon": "plus", "items": [entry]});
        for (tree, said) in [
            (json!({"type": "row"}), "needs an `id`"),
            (row(json!([text("a"), text("a")])), "text `a`: duplicate id"),
            (
                json!({"type": "txt", "id": "a"}),
                "no node type `txt`; did you mean `text`?",
            ),
            (
                json!({"type": "text", "id": "a", "text": "", "tnt": "red"}),
                "did you mean `tint`?",
            ),
            (
                json!({"type": "text", "id": "a", "text": "", "children": [text("b")]}),
                "has no children",
            ),
            (
                json!({"type": "text", "id": "a", "text": "", "visible": "yes"}),
                "true or false",
            ),
            (
                button(json!("resett_filter")),
                "no action `resett_filter`; did you mean `reset_filter`?",
            ),
            (
                button(json!({"name": "set_view", "value": "logs"})),
                "unknown view `logs`",
            ),
            (
                button(json!({"name": "set_view"})),
                "`set_view` needs a `value`",
            ),
            (
                button(json!({"name": "set_view", "valu": "log"})),
                "did you mean `value`?",
            ),
            (
                button(json!({"name": "copy_text", "text": 3})),
                "must be a string",
            ),
            (
                json!({"type": "button", "id": "b", "action": "abort"}),
                "`label` or an `icon`",
            ),
            (
                json!({"type": "button", "id": "b", "label": "", "action": "abort", "shortcut": "cmd-q"}),
                "cmd-q",
            ),
            (
                row(json!([
                    {"type": "button", "id": "a", "label": "", "action": "abort", "shortcut": "cmd-k"},
                    {"type": "button", "id": "b", "label": "", "action": "abort", "shortcut": "cmd-k"},
                ])),
                "bound twice",
            ),
            (menu(json!({"label": "a", "header": "b"})), "menu entry 1"),
            (
                menu(json!({"header": "b", "checked": true})),
                "with a `label` only",
            ),
            (
                menu(json!({"label": "a", "action": "nope"})),
                "no action `nope`",
            ),
            (json!({"type": "collapsible", "id": "c"}), "needs children"),
            (
                json!({"type": "collapsible", "id": "c", "toggle": "x", "children": [text("h")]}),
                "no node `x`",
            ),
            (
                json!({"type": "sheet", "id": "s", "focus": "x", "children": [text("h")]}),
                "no textarea with id `x`",
            ),
            (
                json!({"type": "row", "id": "r", "width": 10, "resizable": {"min": 20, "max": 30}}),
                "fixed `width`",
            ),
            (
                json!({"type": "row", "id": "r", "width": 20, "resizable": {"min": 20}}),
                "`max` or `leave`",
            ),
            (
                json!({"type": "scroll", "id": "s", "overlay": true}),
                "rows and columns",
            ),
            (
                json!({"type": "textarea", "id": "t", "keys": [
                    {"key": "escape", "action": "abort"}, {"key": "escape", "action": "abort"},
                ]}),
                "bound twice in this textarea",
            ),
            (
                json!({"type": "session_view", "id": "v", "session": "x"}),
                "host/id",
            ),
            (
                json!({"type": "row", "id": "r", "gap": "8"}),
                "a length is a number or `px(number)`, not \"8\"",
            ),
            (
                json!({"type": "row", "id": "r", "gap": {"px": 8, "x": 1}}),
                "a length is a number",
            ),
            (json!({"type": "layer", "id": "l", "dim": 2}), "`dim` must"),
            (
                json!({"type": "layer", "id": "l", "background": text("l")}),
                "duplicate id",
            ),
            (
                json!({"type": "layer", "id": "l", "backgrond": text("b")}),
                "did you mean `background`?",
            ),
            (
                json!({"type": "row", "id": "r", "background": text("b")}),
                "unknown field `background`",
            ),
            (
                json!({"type": "image_viewer", "id": "i"}),
                "missing field `image`",
            ),
            (
                json!({"type": "image_viewer", "id": "i", "image": 0}),
                "no such image",
            ),
        ] {
            let got = wrong(tree.clone());
            assert!(got.contains(said), "{tree}: `{got}` does not say `{said}`");
        }
    }
}
