//! UI definition files: model, validation, bindings and template selection.
//!
//! A definition is JSON:
//!
//! ```json
//! { "version": 1, "layout": { "id": "root", "type": "column", "children": [...] },
//!   "templates": [ { "name": "user", "match": { "kind": "user" }, "layout": {...} } ],
//!   "shortcuts": [ { "key": "cmd-n", "action": "begin_new_session" } ] }
//! ```
//!
//! Everything here is pure; the app interprets the checked [`Definition`].
//!
//! - [`model`]: the props of each primitive.
//! - [`action`]: every action ([`ActionSpec`]) and its arguments, and
//!   resolving actions in the window.
//! - [`check`](mod@check): validation of a definition file, which yields a
//!   [`Definition`] and its [`Issue`]s.
//! - [`data`]: the data model `$` that bindings read, and the shape the
//!   checker resolves `$.` and `item.` paths against.
//! - [`schema`]: the JSON Schema of definition files (`babysit-app schema`).
//! - [`template`]: which template renders a list item.
//! - [`path`]: the binding language; [`uses`]: which optional fields a
//!   definition reads; [`shortcut`]: the keys a definition binds.

pub mod action;
pub mod check;
pub mod data;
pub mod markdown;
pub mod model;
pub mod path;
pub mod schema;
pub mod script;
pub mod shortcut;
pub mod template;
pub mod uses;

pub use action::{ActionProp, ActionSpec};
pub use check::{Checked, Issue, Severity, check, prop_names};
pub use data::DataModel;
pub use model::*;
pub use schema::json_schema;
pub use template::{Template, select_template};
pub use uses::DataUses;

/// The built-in default definition.
pub const DEFAULT_DEFINITION: &str = include_str!("default.json");

/// Top-level names under `$`. The engine builds all but `input`,
/// `view` and `drag`, which are the window's.
pub const DATA_ROOTS: &[&str] = &[
    "actions",
    "session",
    "current",
    "children",
    "children_summary",
    "input",
    "sessions",
    "group_by",
    "group_by_host",
    "group_by_kind",
    "group_by_parent",
    "sort_by",
    "sort_by_label",
    "hosts",
    "host_items",
    "hidden_hosts",
    "deck",
    "outbox",
    "all_sessions",
    "app",
    "view",
    "drag",
    "filter",
    "log",
    "screen",
];

/// The keys of `$` only the window sets; the engine never builds them.
pub const WINDOW_ROOTS: &[&str] = &["input", "view", "drag"];

/// Primitive types known to this build.
pub const PRIMITIVES: &[&str] = &[
    "row",
    "column",
    "scroll",
    "sheet",
    "toast",
    "toast_stack",
    "text",
    "progress",
    "icon",
    "spans",
    "markdown",
    "virtual_list",
    "textarea",
    "button",
    "menu_button",
    "raw_json",
    "images",
    "select",
    "pressable",
    "collapsible",
    "for_each",
    "session_view",
];

/// The type of a [`NodeKind::Component`], which only scripts make.
pub(crate) const COMPONENT: &str = "component";

/// Which of a script result's components a node is.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ComponentProps {
    pub slot: usize,
    /// Put before the ids in it, when it was given one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// A checked definition (see [`check()`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Definition {
    pub layout: Node,
    pub templates: Vec<Template>,
    /// Keys bound to actions (besides buttons' and textareas' own
    /// `shortcut`).
    pub shortcuts: Vec<Shortcut>,
    /// The optional raw fields of `$` its bindings read (the engine leaves
    /// the others out).
    pub uses: DataUses,
}

/// A checked layout node.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    /// Stable id: keeps focus, input text and scroll across reloads.
    pub id: String,
    /// JSON pointer of the node in the definition file.
    pub pointer: String,
    /// Condition (`path` / `!path`); the node renders only while it holds.
    pub visible: Option<String>,
    pub kind: NodeKind,
    pub children: Vec<Node>,
}

impl Node {
    /// Whether the node is shown in `scope`, given that its ancestors are:
    /// its `visible` condition holds and, for a `row` or `column`, its
    /// `hidden` one does not (a hidden container keeps its room but shows
    /// nothing and takes no input).
    pub fn shown_in(&self, scope: path::Scope<'_>) -> bool {
        let visible = self
            .visible
            .as_ref()
            .is_none_or(|c| path::condition(c, scope));
        let hidden = match &self.kind {
            NodeKind::Row(p) | NodeKind::Column(p) => {
                p.hidden.as_ref().is_some_and(|c| path::condition(c, scope))
            }
            _ => false,
        };
        visible && !hidden
    }

    /// For a `collapsible`, the node in its header that toggles it with
    /// the chevron in `scope`: the one its `toggle` names, else the
    /// header's leading element ([`Node::leading`]). `None` for other
    /// nodes and when there is no such node.
    pub fn toggle_target(&self, scope: path::Scope<'_>) -> Option<&Node> {
        let NodeKind::Collapsible(p) = &self.kind else {
            return None;
        };
        let header = self.children.first()?;
        match &p.toggle {
            Some(id) => header.find_outside_each(id),
            None => header.leading(scope),
        }
    }

    /// The leading element of a node in `scope`: the node itself, or for a
    /// `row` or `column` the leading element of its first shown child
    /// (`None` when it has none or that child is a `for_each`).
    pub fn leading(&self, scope: path::Scope<'_>) -> Option<&Node> {
        match &self.kind {
            NodeKind::Row(_) | NodeKind::Column(_) => self
                .children
                .iter()
                .find(|c| c.shown_in(scope))?
                .leading(scope),
            NodeKind::ForEach(_) => None,
            _ => Some(self),
        }
    }

    pub fn has_component(&self) -> bool {
        matches!(self.kind, NodeKind::Component(_)) || self.children.iter().any(Node::has_component)
    }

    /// The node with id `id` in this subtree, not inside a `for_each`
    /// (there it would be drawn once per element).
    pub fn find_outside_each(&self, id: &str) -> Option<&Node> {
        if matches!(self.kind, NodeKind::ForEach(_)) {
            return None;
        }
        if self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|c| c.find_outside_each(id))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum NodeKind {
    Row(ContainerProps),
    Column(ContainerProps),
    Scroll(ContainerProps),
    Sheet(SheetProps),
    Toast(ToastProps),
    ToastStack(ToastStackProps),
    Text(TextProps),
    Progress(ProgressProps),
    Icon(IconProps),
    Spans(SpansProps),
    Markdown(MarkdownProps),
    VirtualList(VirtualListProps),
    Textarea(TextareaProps),
    Button(ButtonProps),
    MenuButton(MenuButtonProps),
    RawJson(RawJsonProps),
    Images(ImagesProps),
    Select(SelectProps),
    Pressable(PressableProps),
    Collapsible(CollapsibleProps),
    ForEach(ForEachProps),
    /// A component drawn for another session (see [`SessionViewProps`]).
    SessionView(SessionViewProps),
    /// A component of a script, drawn apart (see [`script`]).
    Component(ComponentProps),
    /// Unknown primitive or action: renders as a placeholder.
    Unsupported {
        type_name: String,
        reason: String,
    },
}
