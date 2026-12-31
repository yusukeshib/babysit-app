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
pub mod script;
pub mod shortcut;
pub mod types;
pub mod uses;

pub use action::{ActionProp, ActionSpec};
pub use data::DataModel;
pub use model::*;
pub use types::luau_types;
pub use uses::DataUses;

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

/// A checked layout node.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    /// Stable id: keeps focus, input text and scroll across reloads.
    pub id: String,
    /// Where the node is in its component's tree (a JSON pointer).
    pub pointer: String,
    /// The node takes room and is drawn.
    pub visible: bool,
    pub kind: NodeKind,
    pub children: Vec<Node>,
}

impl Node {
    /// Whether the node is shown, given that its ancestors are:
    /// its `visible` is true and, for a `row` or `column`, its
    /// `hidden` is not (a hidden container keeps its room but shows
    /// nothing and takes no input).
    pub fn shown(&self) -> bool {
        let hidden = match &self.kind {
            NodeKind::Row(p) | NodeKind::Column(p) => p.hidden,
            _ => false,
        };
        self.visible && !hidden
    }

    /// For a `collapsible`, the node in its header that toggles it with
    /// the chevron: the one its `toggle` names, else the
    /// header's leading element ([`Node::leading`]). `None` for other
    /// nodes and when there is no such node.
    pub fn toggle_target(&self) -> Option<&Node> {
        let NodeKind::Collapsible(p) = &self.kind else {
            return None;
        };
        let header = self.children.first()?;
        match &p.toggle {
            Some(id) => header.find(id),
            None => header.leading(),
        }
    }

    /// The leading element of a node: the node itself, or for a
    /// `row` or `column` the leading element of its first shown child
    /// (`None` when it has none).
    pub fn leading(&self) -> Option<&Node> {
        match &self.kind {
            NodeKind::Row(_) | NodeKind::Column(_) => {
                self.children.iter().find(|c| c.shown())?.leading()
            }
            _ => Some(self),
        }
    }

    pub fn has_component(&self) -> bool {
        matches!(self.kind, NodeKind::Component(_)) || self.children.iter().any(Node::has_component)
    }

    /// The node with id `id` in this subtree.
    pub fn find(&self, id: &str) -> Option<&Node> {
        if self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|c| c.find(id))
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
    /// A component drawn for another session (see [`SessionViewProps`]).
    SessionView(SessionViewProps),
    /// A component of a script, drawn apart (see [`script`]).
    Component(ComponentProps),
    /// A component that failed, by its name.
    Failed(String),
}
