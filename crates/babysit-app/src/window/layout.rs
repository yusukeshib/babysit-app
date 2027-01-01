//! Queries over the UI's layout: its textareas, selects and
//! virtual lists, which nodes are shown, and its sheets.

use std::rc::Rc;

use babysit_app_core::ui::{
    ActionProp, Node, NodeKind, SelectProps, SessionViewProps, TextareaProps, script,
};
use serde_json::{Value, json};

/// A virtual list of a layout: id, follow tail, items, `on_reach_start`.
type ListNode = (String, bool, String, Option<ActionProp>);

/// Textareas, selects and virtual lists of a layout, in layout order.
/// The window's tree: the component `App` drawn with `data` (`$`) and the
/// text fields' `input`. `None` when it failed.
pub(crate) fn draw_window(key: &str, data: &Rc<Value>, input: &Rc<Value>) -> Option<Rc<Node>> {
    draw_component("App", key, &Rc::new(Value::Null), data, input)
}

/// [`draw_window`] for `component` with `props`.
pub(super) fn draw_component(
    component: &str,
    key: &str,
    props: &Rc<Value>,
    data: &Rc<Value>,
    input: &Rc<Value>,
) -> Option<Rc<Node>> {
    let script = script::current();
    script.set_input(input);
    script.draw(component, key, props, data)
}

/// The window's tree without any data, for the keys it binds.
pub fn empty_window() -> Rc<Node> {
    let empty = Rc::new(json!({}));
    draw_window("start", &empty, &empty).expect("the built-in window draws")
}

/// The `session_view` nodes of a layout.
pub(super) fn session_views(node: &Node, out: &mut Vec<(String, SessionViewProps)>) {
    if let NodeKind::SessionView(p) = &node.kind {
        out.push((node.id.clone(), p.clone()));
    }
    for c in &node.children {
        session_views(c, out);
    }
}

pub(super) fn collect(
    node: &Node,
    textareas: &mut Vec<(String, TextareaProps)>,
    selects: &mut Vec<(String, SelectProps)>,
    lists: &mut Vec<ListNode>,
) {
    match &node.kind {
        NodeKind::Textarea(p) => textareas.push((node.id.clone(), p.clone())),
        NodeKind::Select(p) => selects.push((node.id.clone(), p.clone())),
        NodeKind::VirtualList(p) => lists.push((
            node.id.clone(),
            p.follow_tail,
            p.items.clone(),
            p.on_reach_start.clone(),
        )),
        _ => {}
    }
    for c in &node.children {
        collect(c, textareas, selects, lists);
    }
}

/// Whether `node` and its ancestors (the caller checked those) are shown:
/// what a `hidden` container holds is not (it takes no focus or keys).
fn node_shown(node: &Node) -> bool {
    node.shown()
}

/// Whether a `sheet` node of the layout is shown.
pub(super) fn sheet_shown(node: &Node) -> bool {
    if !node_shown(node) {
        return false;
    }
    matches!(node.kind, NodeKind::Sheet(_)) || node.children.iter().any(sheet_shown)
}

/// The textareas of the layout that are shown (with every ancestor), in
/// layout order.
pub(crate) fn shown_textareas(node: &Node, out: &mut Vec<(String, TextareaProps)>) {
    if !node_shown(node) {
        return;
    }
    if let NodeKind::Textarea(p) = &node.kind {
        out.push((node.id.clone(), p.clone()));
    }
    for c in &node.children {
        shown_textareas(c, out);
    }
}

/// The `dismiss` action of the first `sheet` node shown.
pub(super) fn sheet_dismiss(node: &Node) -> Option<ActionProp> {
    if !node_shown(node) {
        return None;
    }
    if let NodeKind::Sheet(p) = &node.kind {
        return p.dismiss.clone();
    }
    node.children.iter().find_map(sheet_dismiss)
}

/// The `dismiss` action of the layer on top.
pub(super) fn layer_dismiss(node: &Node) -> Option<ActionProp> {
    let mut layers = Vec::new();
    shown_layers(node, &mut layers);
    match &layers.last()?.kind {
        NodeKind::Layer(p) => p.dismiss.clone(),
        _ => None,
    }
}

/// The `sheet` nodes of the layout shown, in layout order.
pub(super) fn shown_sheets<'a>(node: &'a Node, out: &mut Vec<&'a Node>) {
    if !node_shown(node) {
        return;
    }
    if let NodeKind::Sheet(_) = node.kind {
        out.push(node);
    }
    for c in &node.children {
        shown_sheets(c, out);
    }
}

/// The `layer` nodes of the layout shown, in layout order: the last one is
/// on top.
pub(super) fn shown_layers<'a>(node: &'a Node, out: &mut Vec<&'a Node>) {
    if !node_shown(node) {
        return;
    }
    if let NodeKind::Layer(_) = node.kind {
        out.push(node);
    }
    for c in &node.children {
        shown_layers(c, out);
    }
}

/// The nodes of the layout that are shown (with every ancestor), in
/// layout order.
pub(super) fn shown_nodes<'a>(node: &'a Node, out: &mut Vec<&'a Node>) {
    if !node_shown(node) {
        return;
    }
    out.push(node);
    for c in &node.children {
        shown_nodes(c, out);
    }
}

/// The textarea a sheet focuses when it is shown: its `focus`, else its
/// first textarea.
pub(super) fn sheet_focus(sheet: &Node) -> Option<(String, TextareaProps)> {
    let NodeKind::Sheet(props) = &sheet.kind else {
        return None;
    };
    let mut textareas = Vec::new();
    collect(sheet, &mut textareas, &mut Vec::new(), &mut Vec::new());
    match &props.focus {
        Some(id) => textareas.into_iter().find(|(t, _)| t == id),
        None => textareas.into_iter().next(),
    }
}
