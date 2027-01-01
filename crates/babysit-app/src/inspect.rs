//! What the window shows, for the control socket's `view` and `screenshot`
//! (`docs/control.md`).
//!
//! Both draw one frame of the window for the request, as GPUI Kit's
//! driver does: nothing is drawn, recorded or kept between requests, so
//! the window costs nothing more while nobody asks.
//!
//! - `view`: the frame is drawn with a [`Recorder`] in the interpreter's
//!   [`Env`]: [`crate::interpret::render_node`] records each node as it
//!   draws it, from the same evaluation (its text, its conditions, its
//!   actions resolved as a click would resolve them), and a [`Probe`]
//!   around its element takes the bounds GPUI lays it out at. A node whose
//!   element was not laid out in the frame (a list row only measured) is
//!   not in the answer; a virtual list has the rows it drew.
//! - `screenshot`: the frame's scene is rendered to an offscreen texture
//!   by the window's own renderer (`Window::render_to_image`, the
//!   rendering `ui render` uses), not read from the screen.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use babysit_app_core::control::protocol::WindowQuery;
use babysit_app_core::engine::SessionHeader;
use babysit_app_core::ui::action::{self as ui_action, LocalAction, Resolved};
use babysit_app_core::ui::path::Scope;
use babysit_app_core::ui::{ActionProp, MenuEntry, Node, NodeKind};
use gpui_kit::*;
use serde_json::{Map, Value, json};

use crate::interpret::{Env, collapsible_open, item_key, pretty_json};
use crate::menu::{self, MenuCommand, Row};
use crate::window::WindowView;
use babysit_app_core::ui::script;

/// One node as it was drawn.
struct Rec {
    parent: Option<usize>,
    id: String,
    element_id: String,
    kind: String,
    visible: bool,
    disabled: bool,
    props: Map<String, Value>,
    actions: Vec<Value>,
    /// A list row's index in its list.
    index: Option<usize>,
    /// Where it was laid out, and its part not clipped (window points).
    bounds: Option<(Bounds<Pixels>, Bounds<Pixels>)>,
}

/// Records the nodes drawn in one frame.
pub struct Recorder {
    nodes: RefCell<Vec<Rec>>,
    header: SessionHeader,
    /// Nodes whose `visible` is false are recorded too.
    all: bool,
    /// The text fields of list items: item key → (node id, text), as an
    /// action of the item reads them.
    item_inputs: HashMap<String, Vec<(String, String)>>,
}

impl Recorder {
    pub fn new(
        header: SessionHeader,
        all: bool,
        item_inputs: HashMap<String, Vec<(String, String)>>,
    ) -> Self {
        Self {
            nodes: RefCell::default(),
            header,
            all,
            item_inputs,
        }
    }

    fn push(&self, mut rec: Rec) -> usize {
        let mut nodes = self.nodes.borrow_mut();
        if rec.index.is_some()
            && rec
                .parent
                .is_none_or(|p| nodes.get(p).is_none_or(|n| n.kind != "virtual_list"))
        {
            rec.index = None;
        }
        nodes.push(rec);
        nodes.len() - 1
    }

    /// Draws `node` with `draw`, recorded.
    pub fn node(
        self: &Rc<Self>,
        node: &Node,
        env: &Env,
        cx: &App,
        draw: fn(&Node, &Env, &App) -> AnyElement,
    ) -> AnyElement {
        let visible = node.visible;
        if !visible {
            self.hidden(node, env, cx);
            return draw(node, env, cx);
        }
        let idx = self.push(self.describe(node, env, true, cx));
        let mut inner = env.clone();
        inner.record_parent = Some(idx);
        let el = draw(node, &inner, cx);
        Probe {
            inner: el,
            rec: self.clone(),
            idx,
        }
        .into_any_element()
    }

    /// A list row drawn no component draws.
    pub fn unknown_item(self: &Rc<Self>, item: &Value, env: &Env, el: AnyElement) -> AnyElement {
        let mut props = Map::new();
        props.insert("text".into(), json!(item.to_string()));
        let idx = self.push(Rec {
            parent: env.record_parent,
            id: String::new(),
            element_id: env.prefix.to_string(),
            kind: "unknown_item".into(),
            visible: true,
            disabled: false,
            props,
            actions: Vec::new(),
            index: env.list_item.as_ref().map(|(_, ix)| *ix),
            bounds: None,
        });
        Probe {
            inner: el,
            rec: self.clone(),
            idx,
        }
        .into_any_element()
    }

    /// `node`, not shown: recorded with its children when hidden nodes
    /// are asked for.
    pub fn hidden(&self, node: &Node, env: &Env, cx: &App) {
        if !self.all {
            return;
        }
        let idx = self.push(self.describe(node, env, false, cx));
        let mut inner = env.clone();
        inner.record_parent = Some(idx);
        for c in &node.children {
            self.hidden_tree(c, &inner, cx);
        }
    }

    fn hidden_tree(&self, node: &Node, env: &Env, cx: &App) {
        let idx = self.push(self.describe(node, env, false, cx));
        let mut inner = env.clone();
        inner.record_parent = Some(idx);
        for c in &node.children {
            self.hidden_tree(c, &inner, cx);
        }
    }

    /// `$.input` as an action of `scope`'s item reads it (its own text
    /// fields; see `WindowView::item_input_values`).
    fn input_of(&self, env: &Env) -> Value {
        let mut input = (*env.input).clone();
        if let (Some(item), Value::Object(o)) = (&env.item, &mut input)
            && item.get("key").is_some()
            && let Some(fields) = self.item_inputs.get(&item_key(item))
        {
            for (node, text) in fields {
                o.insert(node.clone(), json!(text));
            }
        }
        input
    }

    /// `prop` resolved as running it here would resolve it.
    fn action(&self, on: &str, prop: &ActionProp, env: &Env, textarea: Option<&str>) -> Value {
        let mut out = Map::new();
        out.insert("on".into(), json!(on));
        if matches!(prop, ActionProp::Handler(_)) {
            out.insert("kind".into(), json!("function"));
            return Value::Object(out);
        }
        let Some(spec) = prop.spec() else {
            out.insert("name".into(), json!(prop.name()));
            out.insert("kind".into(), json!("invalid"));
            out.insert("error".into(), json!(prop.invalid_reason()));
            return Value::Object(out);
        };
        let input = self.input_of(env);
        let mut scope = Scope::new(&env.data).with_input(&input);
        if let Some(item) = &env.item {
            scope = scope.with_item(item);
        }
        let resolved = ui_action::resolve(
            spec,
            ui_action::Context {
                scope,
                header: &self.header,
                textarea,
            },
        );
        match resolved {
            Ok(Resolved::Engine(action)) => {
                let action = serde_json::to_value(&action).expect("an action");
                let name = action["name"].as_str().unwrap_or_default().to_owned();
                debug_assert_eq!(spec.engine_kind().map(|k| k.name()), Some(name.as_str()));
                out.insert("kind".into(), json!("engine"));
                out.insert("action".into(), action);
            }
            Ok(Resolved::Local(local)) => {
                out.insert("kind".into(), json!("local"));
                out.insert("action".into(), local_json(&local));
            }
            Ok(Resolved::Nothing) => {
                out.insert("kind".into(), json!("none"));
                out.insert("action".into(), json!({"name": spec.name()}));
            }
            Err(e) => {
                out.insert("kind".into(), json!("error"));
                out.insert("action".into(), json!({"name": spec.name()}));
                out.insert("error".into(), json!(e));
            }
        }
        // What the engine's guard says now (`$.actions`) of the engine
        // action it comes to (the composer's `send_prompt` too), as the
        // window disables it (`ActionSpec::refusal`).
        if let Some(kind) = spec.engine_kind()
            && !env.data["actions"][kind.name()].is_null()
        {
            let refusal = spec.refusal(&env.data);
            out.insert("enabled".into(), json!(refusal.is_none()));
            out.insert("reason".into(), json!(refusal));
        }
        Value::Object(out)
    }

    /// The actions of a menu of `entries` (a menu button's, a row's
    /// context menu), as its rows would be when it opens.
    fn menu_actions(&self, on: &str, entries: &[MenuEntry], env: &Env) -> Vec<Value> {
        rows_actions(
            self,
            on,
            &menu::entry_rows(entries, env.item.clone(), env),
            env,
        )
    }

    fn describe(&self, node: &Node, env: &Env, visible: bool, cx: &App) -> Rec {
        let mut props = Map::new();
        let mut actions = Vec::new();
        let mut disabled = false;
        let mut prop = |k: &str, v: Value| {
            props.insert(k.to_owned(), v);
        };
        let kind = match &node.kind {
            NodeKind::Row(p) | NodeKind::Column(p) => {
                if p.hidden {
                    prop("hidden", json!(true));
                }
                if matches!(node.kind, NodeKind::Row(_)) {
                    "row"
                } else {
                    "column"
                }
            }
            NodeKind::Scroll(_) => "scroll",
            NodeKind::Sheet(p) => {
                if let Some(a) = &p.dismiss {
                    actions.push(self.action("dismiss", a, env, None));
                }
                "sheet"
            }
            NodeKind::Toast(p) => {
                if let Some(a) = &p.dismiss {
                    actions.push(self.action("dismiss", a, env, None));
                }
                "toast"
            }
            NodeKind::ToastStack(_) => "toast_stack",
            NodeKind::Pressable(p) => {
                if p.selected {
                    prop("selected", json!(true));
                }
                if p.dimmed {
                    prop("dimmed", json!(true));
                }
                if let Some(a) = &p.action {
                    actions.push(self.action("click", a, env, None));
                }
                if let Some(entries) = &p.context_menu {
                    actions.extend(self.menu_actions("context_menu", entries, env));
                }
                "pressable"
            }
            NodeKind::Text(p) => {
                prop("text", json!(p.text.clone()));
                if let Some(u) = p
                    .url
                    .as_deref()
                    .map(|u| u.to_owned())
                    .filter(|u| !u.is_empty())
                {
                    prop("url", json!(u));
                }
                if let Some(a) = &p.action {
                    actions.push(self.action("click", a, env, None));
                }
                if let Some(f) = p
                    .file
                    .as_deref()
                    .map(|f| f.to_owned())
                    .filter(|f| !f.trim().is_empty())
                {
                    prop("file", json!(f));
                }
                "text"
            }
            NodeKind::Icon(p) => {
                let symbol = p
                    .value
                    .as_deref()
                    .and_then(|v| babysit_app_core::ui::Symbol::from_name(v.to_owned().trim()))
                    .unwrap_or(p.symbol);
                prop("symbol", serde_json::to_value(symbol).unwrap_or_default());
                "icon"
            }
            NodeKind::Progress(p) => {
                prop("value", json!(p.value));
                "progress"
            }
            NodeKind::Markdown(p) => {
                prop("text", json!(p.text.clone()));
                "markdown"
            }
            NodeKind::Collapsible(p) => {
                prop("open", json!(collapsible_open(node, p, env)));
                "collapsible"
            }
            NodeKind::RawJson(p) => {
                prop(
                    "text",
                    json!(pretty_json(
                        p.value.eval(env.scope()),
                        p.max_lines,
                        p.more_lines.as_deref()
                    )),
                );
                "raw_json"
            }
            NodeKind::Images(p) => {
                let n = p
                    .value
                    .eval(env.scope())
                    .as_array()
                    .map_or(0, |a| a.iter().filter(|b| b["type"] == "image").count());
                prop("images", json!(n));
                if let Some(a) = &p.action {
                    actions.push(self.action("click", a, env, None));
                }
                "images"
            }
            NodeKind::ImageViewer(p) => {
                prop("type_of_image", json!(p.image.mime()));
                if let Some((w, h)) = p.image.size() {
                    prop("size", json!([w, h]));
                }
                for (on, a) in [("zoom", &p.on_zoom), ("tap", &p.on_tap)] {
                    actions.extend(a.iter().map(|a| self.action(on, a, env, None)));
                }
                "image_viewer"
            }
            NodeKind::Layer(p) => {
                if let Some(a) = &p.dismiss {
                    actions.push(self.action("dismiss", a, env, None));
                }
                "layer"
            }
            NodeKind::Textarea(p) => {
                let state = match &env.item {
                    None => env.inputs.get(&node.id),
                    Some(_) => env.item_inputs.get(env.element_id(&node.id).as_ref()),
                };
                if let Some(s) = state {
                    prop("value", json!(s.read(cx).value().to_string()));
                }
                if let Some(ph) = &p.placeholder {
                    prop("placeholder", json!(ph));
                }
                if let Some(k) = &p.shortcut {
                    prop("shortcut", json!(k));
                }
                disabled = p.is_disabled(env.scope());
                if let Some(a) = &p.submit {
                    actions.push(self.action("submit", a, env, Some(&node.id)));
                }
                if let Some(a) = &p.change {
                    actions.push(self.action("change", a, env, Some(&node.id)));
                }
                for k in &p.keys {
                    let mut a =
                        self.action(&format!("key {}", k.key), &k.action, env, Some(&node.id));
                    if k.when.is_some() {
                        a["when"] = json!(k.when.unwrap_or(true));
                    }
                    actions.push(a);
                }
                "textarea"
            }
            NodeKind::Select(p) => {
                prop("value", env.input[node.id.as_str()].clone());
                if let Some(ph) = &p.placeholder {
                    prop("placeholder", json!(ph));
                }
                if let Some(a) = &p.change {
                    actions.push(self.action("change", a, env, None));
                }
                "select"
            }
            NodeKind::Button(p) => {
                if let Some(l) = &p.label {
                    prop("label", json!(l.to_owned()));
                }
                if let Some(t) = &p.tooltip {
                    prop("tooltip", json!(t.to_owned()));
                }
                if let Some(i) = p.icon {
                    prop("icon", serde_json::to_value(i).unwrap_or_default());
                }
                if let Some(k) = &p.shortcut {
                    prop("shortcut", json!(k));
                }
                if p.hover_only {
                    prop("hover_only", json!(true));
                    if !env.in_hover && !env.touch {
                        prop("hidden_until_hover", json!(true));
                    }
                }
                disabled = p.is_disabled(env.scope());
                actions.push(self.action("click", &p.action, env, None));
                "button"
            }
            NodeKind::MenuButton(p) => {
                if let Some(t) = &p.text {
                    prop("text", json!(t.to_owned()));
                }
                if let Some(t) = &p.tooltip {
                    prop("tooltip", json!(t.to_owned()));
                }
                if let Some(i) = p.icon {
                    prop("icon", serde_json::to_value(i).unwrap_or_default());
                }
                actions.extend(self.menu_actions("menu", &p.items, env));
                "menu_button"
            }
            NodeKind::Spans(p) => {
                let runs = p
                    .value
                    .eval(env.scope())
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let texts: Vec<String> = runs
                    .iter()
                    .filter_map(|r| r["text"].as_str().map(str::to_owned))
                    .collect();
                prop(
                    "text",
                    json!(texts.join(p.separator.as_deref().unwrap_or(""))),
                );
                let links: Vec<&Value> = runs.iter().filter_map(|r| r.get("url")).collect();
                if !links.is_empty() {
                    prop("links", json!(links));
                }
                "spans"
            }
            NodeKind::VirtualList(p) => {
                let count = env.lists.get(&node.id).map_or(0, |(_, items)| items.len());
                prop("count", json!(count));
                if let Some(a) = &p.on_reach_start {
                    actions.push(self.action("reach_start", a, env, None));
                }
                "virtual_list"
            }
            NodeKind::SessionView(p) => {
                prop("session", json!(p.session));
                "session_view"
            }
            NodeKind::Component(_) => "component",
            NodeKind::Failed(name) => {
                prop("unsupported", json!(name));
                "failed"
            }
        };
        Rec {
            parent: env.record_parent,
            id: node.id.clone(),
            element_id: env.element_id(&node.id).to_string(),
            kind: kind.to_owned(),
            visible,
            disabled,
            props,
            actions,
            index: env.list_item.as_ref().map(|(_, ix)| *ix),
            bounds: None,
        }
    }

    /// The nodes drawn, as trees (the layout's, then any other root).
    fn trees(&self) -> Vec<Value> {
        let nodes = self.nodes.borrow();
        let mut kids: HashMap<Option<usize>, Vec<usize>> = HashMap::new();
        for (i, n) in nodes.iter().enumerate() {
            // Not laid out in the frame (a row only measured): not drawn.
            if n.visible && n.bounds.is_none() {
                continue;
            }
            kids.entry(n.parent).or_default().push(i);
        }
        kids.get(&None)
            .into_iter()
            .flatten()
            .map(|&i| tree(&nodes, &kids, i))
            .collect()
    }
}

/// Window points, rounded to a tenth.
fn rect(b: &Bounds<Pixels>) -> Value {
    let r = |p: Pixels| (f32::from(p) * 10.).round() / 10.;
    json!([
        r(b.origin.x),
        r(b.origin.y),
        r(b.size.width),
        r(b.size.height)
    ])
}

fn tree(nodes: &[Rec], kids: &HashMap<Option<usize>, Vec<usize>>, i: usize) -> Value {
    let n = &nodes[i];
    let mut out = Map::new();
    out.insert("id".into(), json!(n.id));
    out.insert("type".into(), json!(n.kind));
    if n.element_id != n.id {
        out.insert("element_id".into(), json!(n.element_id));
    }
    if let Some(ix) = n.index {
        out.insert("index".into(), json!(ix));
    }
    out.insert("visible".into(), json!(n.visible));
    out.insert("disabled".into(), json!(n.disabled));
    for (k, v) in &n.props {
        out.insert(k.clone(), v.clone());
    }
    if !n.actions.is_empty() {
        out.insert("actions".into(), json!(n.actions));
    }
    if let Some((b, clip)) = &n.bounds {
        out.insert("bounds".into(), rect(b));
        if clip != b {
            out.insert("shown_bounds".into(), rect(clip));
        }
    }
    let mut children: Vec<usize> = kids.get(&Some(i)).cloned().unwrap_or_default();
    if n.kind == "virtual_list" {
        // The rows drawn on screen, once each (the last laid out), in order.
        let mut rows: std::collections::BTreeMap<usize, usize> = Default::default();
        // What is drawn over them (`JumpToEnd`) comes last.
        let over: Vec<usize> = children
            .iter()
            .copied()
            .filter(|&c| nodes[c].index.is_none())
            .collect();
        for c in children {
            let row = &nodes[c];
            let on_screen = row
                .bounds
                .is_some_and(|(_, clip)| clip.size.width > px(0.) && clip.size.height > px(0.));
            if let Some(ix) = row.index
                && on_screen
            {
                rows.insert(ix, c);
            }
        }
        out.insert(
            "rows".into(),
            json!({
                "first": rows.keys().next(),
                "last": rows.keys().next_back(),
                "count": n.props.get("count"),
            }),
        );
        children = rows.into_values().chain(over).collect();
    }
    if !children.is_empty() {
        out.insert(
            "children".into(),
            Value::Array(children.into_iter().map(|c| tree(nodes, kids, c)).collect()),
        );
    }
    Value::Object(out)
}

/// The actions of a menu's rows.
fn rows_actions(rec: &Recorder, on: &str, rows: &[Row], env: &Env) -> Vec<Value> {
    let mut out = Vec::new();
    for r in rows {
        let Row::Item {
            label,
            action,
            item,
            checked,
            ..
        } = r
        else {
            continue;
        };
        let mut a = match action {
            Some(MenuCommand::Action(prop)) => {
                let mut env = env.clone();
                env.item = item.clone();
                rec.action(on, prop, &env, None)
            }
            Some(MenuCommand::Select { id, value, .. }) => {
                json!({"on": on, "kind": "local", "action": {"name": "select", "id": id, "value": value}})
            }
            None => json!({"on": on, "kind": "none"}),
        };
        a["label"] = json!(label);
        if checked.is_some() {
            a["checked"] = json!(true);
        }
        out.push(a);
    }
    out
}

/// A window-only action as JSON, tagged by `name` as engine actions are.
fn local_json(local: &LocalAction) -> Value {
    match local {
        LocalAction::SendPrompt { input } => json!({"name": "send_prompt", "input": input}),
        LocalAction::DismissToast { key } => json!({"name": "dismiss_toast", "key": key}),
        LocalAction::AttachFiles { input, from } => {
            let mut out = json!({"name": "attach_files", "input": input});
            if let Some(from) = from {
                out["from"] = json!(from);
            }
            out
        }
        LocalAction::DownloadFile { path } => json!({"name": "download", "file": path}),
        LocalAction::DownloadImage { image } => json!({"name": "download", "image": image}),
        LocalAction::ScrollToEnd { list } => json!({"name": "scroll_to_end", "list": list}),
        LocalAction::ShowList => json!({"name": "show_list"}),
        LocalAction::HideList => json!({"name": "hide_list"}),
    }
}

/// An element as it is, which records the bounds it is laid out at: it
/// lays out as its child (no layout node of its own), so it changes
/// nothing drawn.
struct Probe {
    inner: AnyElement,
    rec: Rc<Recorder>,
    idx: usize,
}

impl Element for Probe {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.inner.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let clip = bounds
            .intersect(&window.content_mask().bounds)
            .intersect(&Bounds::new(Point::default(), window.viewport_size()));
        if let Some(n) = self.rec.nodes.borrow_mut().get_mut(self.idx) {
            n.bounds = Some((bounds, clip));
        }
        self.inner.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.inner.paint(window, cx);
    }
}

/// The node `id` (an id, else an element id) in `trees`, depth first.
fn find<'a>(trees: &'a [Value], id: &str) -> Option<&'a Value> {
    fn walk<'a>(v: &'a Value, id: &str, by: &str) -> Option<&'a Value> {
        if v[by] == id {
            return Some(v);
        }
        v["children"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|c| walk(c, id, by))
    }
    ["element_id", "id"]
        .iter()
        .find_map(|by| trees.iter().find_map(|t| walk(t, id, by)))
}

/// Draws a frame of `view`'s window, recorded: the trees drawn.
fn record(
    view: &Entity<WindowView>,
    all: bool,
    window: &mut Window,
    cx: &mut App,
) -> (Vec<Value>, Rc<Recorder>) {
    use gpui_kit::test::TestWindowExt as _;
    let rec = view.update(cx, |v, cx| v.start_recording(all, cx));
    window.render_frame(cx);
    view.update(cx, |v, _| v.stop_recording());
    // The frame drawn here was not presented: the next one is.
    window.refresh();
    (rec.trees(), rec)
}

/// The window's answer to `query`.
pub fn answer(
    view: &Entity<WindowView>,
    query: WindowQuery,
    window: &mut Window,
    cx: &mut App,
) -> Result<Value, String> {
    match query {
        WindowQuery::View { node, all } => {
            let (trees, rec) = record(view, all, window, cx);
            let size = window.viewport_size();
            let mut out = json!({
                "rev": view.read(cx).rev(),
                "window": {
                    "width": f32::from(size.width),
                    "height": f32::from(size.height),
                    "scale": window.scale_factor(),
                },
            });
            match node {
                Some(id) => {
                    out["root"] = find(&trees, &id)
                        .cloned()
                        .ok_or_else(|| format!("no node `{id}` is drawn"))?;
                }
                None => {
                    let mut trees = trees.into_iter();
                    out["root"] = trees.next().unwrap_or(Value::Null);
                    let others: Vec<Value> = trees.collect();
                    if !others.is_empty() {
                        out["others"] = Value::Array(others);
                    }
                    let extras = view.read(cx).inspect_extras(&rec, cx);
                    for (k, v) in extras {
                        out[k] = v;
                    }
                }
            }
            Ok(out)
        }
        WindowQuery::Screenshot { node, scale } => {
            let crop = match &node {
                Some(id) => {
                    let (trees, _) = record(view, false, window, cx);
                    let n = find(&trees, id).ok_or_else(|| format!("no node `{id}` is drawn"))?;
                    let b = n
                        .get("shown_bounds")
                        .or_else(|| n.get("bounds"))
                        .cloned()
                        .unwrap_or_default();
                    Some(b)
                }
                None => {
                    use gpui_kit::test::TestWindowExt as _;
                    window.render_frame(cx);
                    window.refresh();
                    None
                }
            };
            let image = window
                .render_to_image()
                .map_err(|e| format!("screenshot: {e:#}"))?;
            let native = window.scale_factor();
            let image = shape(image, crop.as_ref(), native, scale)?;
            Ok(png_answer(
                view.read(cx).rev(),
                &image,
                scale.unwrap_or(native),
            ))
        }
    }
}

/// `image` (at `native` pixels per point) cut to `crop` (`[x, y, w, h]`
/// in points) and scaled to `scale` pixels per point.
pub fn shape(
    image: image::RgbaImage,
    crop: Option<&Value>,
    native: f32,
    scale: Option<f32>,
) -> Result<image::RgbaImage, String> {
    let mut image = image;
    if let Some(c) = crop {
        let v = |i: usize| c[i].as_f64().unwrap_or(0.) as f32 * native;
        let x = v(0).max(0.).floor() as u32;
        let y = v(1).max(0.).floor() as u32;
        let w = (v(2).ceil() as u32).min(image.width().saturating_sub(x));
        let h = (v(3).ceil() as u32).min(image.height().saturating_sub(y));
        if w == 0 || h == 0 {
            return Err("the node is not on screen".into());
        }
        image = image::imageops::crop_imm(&image, x, y, w, h).to_image();
    }
    if let Some(s) = scale
        && (s - native).abs() > 1e-3
    {
        let f = s / native;
        let w = ((image.width() as f32 * f).round() as u32).max(1);
        let h = ((image.height() as f32 * f).round() as u32).max(1);
        image = image::imageops::resize(&image, w, h, image::imageops::FilterType::Triangle);
    }
    Ok(image)
}

/// The screenshot answer: `{rev, width, height, scale, screen_hash,
/// png_base64}`.
pub fn png_answer(rev: u64, image: &image::RgbaImage, scale: f32) -> Value {
    use base64::Engine as _;
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(image.clone())
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("PNG encoding to memory");
    json!({
        "rev": rev,
        "width": image.width(),
        "height": image.height(),
        "scale": scale,
        "screen_hash": screen_hash(image),
        "png_base64": base64::engine::general_purpose::STANDARD.encode(png),
    })
}

/// A hash of what `image` shows: its size and pixels (FNV-1a, 64 bits),
/// the same for the same pixels.
pub fn screen_hash(image: &image::RgbaImage) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    eat(&image.width().to_le_bytes());
    eat(&image.height().to_le_bytes());
    eat(image.as_raw());
    format!("{h:016x}")
}

/// The window's own parts besides the layout, for `view`: the
/// commands' keys and an open context menu.
pub fn extras(
    rec: &Recorder,
    env: &Env,
    context_menu: Option<&menu::ContextMenuState>,
) -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    let script = script::current();
    let mut keys = Vec::new();
    for c in script.commands().iter() {
        for key in &c.keys {
            let mut a = rec.action(&format!("key {key}"), &c.run, env, None);
            if !script.enabled(c, &env.data) {
                a["when"] = json!(false);
            }
            keys.push(a);
        }
    }
    if !keys.is_empty() {
        out.push(("shortcuts", Value::Array(keys)));
    }
    if let Some(m) = context_menu {
        let mut env = env.clone();
        env.item = m.item.clone();
        out.push((
            "context_menu",
            json!({"actions": rows_actions(rec, "menu", &m.rows(&env), &env)}),
        ));
    }
    out
}
