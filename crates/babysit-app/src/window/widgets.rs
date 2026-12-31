//! Textarea and select states: created for the definition's nodes,
//! their options and values kept in line with `$`, their values as
//! `$.input`, and their `submit` and `change` actions. A textarea inside a
//! template has a state per list item ([`ItemInput`]).

use std::collections::HashSet;
use std::rc::Rc;

use babysit_app_core::ui::path::{self, Scope};
use babysit_app_core::ui::{ActionProp, TextareaProps, script, select_template};
use gpui_kit::component::input::{InputEvent, TextareaState};
use gpui_kit::component::searchable_list::SearchableListItem;
use gpui_kit::component::select::{SearchableVec, SelectEvent, SelectState};
use gpui_kit::*;
use serde_json::{Value, json};

use super::WindowView;
use super::layout::{collect, shown_textareas};
use super::lists::ListEntry;
use crate::interpret::{item_key, row_component};

/// State of a `select` node. A `SearchableVec`, not a `Vec`: a
/// searchable select filters its options by what is typed in its search
/// field (GPUI Kit's `Vec` ignores the search).
pub type OptionSelect = SelectState<SearchableVec<SelectOption>>;

/// An option of a `select` node: its value (`$.input.<id>`) and its label.
#[derive(Clone, Debug, PartialEq)]
pub struct SelectOption {
    value: String,
    label: SharedString,
}

impl SelectOption {
    pub fn value(&self) -> &String {
        &self.value
    }

    pub fn label(&self) -> &SharedString {
        &self.label
    }
}

impl SearchableListItem for SelectOption {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &String {
        &self.value
    }
}

/// The text field of a textarea inside a template, for one list item; by
/// its element id (`<list>-<item key>-<node id>`).
pub(super) struct ItemInput {
    pub(super) state: Entity<TextareaState>,
    /// The key of its list item (`item_key`).
    pub(super) item_key: String,
    /// The textarea's node id (its `$.input.<id>` in the item's actions).
    pub(super) node: String,
    /// The list it is in.
    list: String,
    /// A component made it, when it was first drawn.
    scripted: bool,
    _subscription: Subscription,
}

/// A new textarea state for `props`, with `initial` text.
fn textarea_state(
    props: &TextareaProps,
    initial: Option<String>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<TextareaState> {
    let max_rows = props.max_rows.unwrap_or(8).max(1) as usize;
    let placeholder = props.placeholder.clone().unwrap_or_default();
    cx.new(|cx| {
        let s = TextareaState::new(window, cx)
            .auto_grow(1, max_rows)
            .placeholder(placeholder)
            .submit_on_enter(true);
        match initial {
            Some(v) => s.default_value(v),
            None => s,
        }
    })
}

impl WindowView {
    /// Keeps a text field for every textarea of the template of every list
    /// item: created (with its `value` from the item) when the item
    /// appears, dropped when it goes; its props follow the definition (a
    /// hot reload). Items without a key (`item_key`) have no text field:
    /// they would share one (`ui check` rejects such textareas).
    pub(super) fn sync_item_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let definition = self.definition.clone();
        let templates = &definition.templates;
        // The textareas of each template that has some.
        let fields: Vec<Vec<(String, TextareaProps)>> = templates
            .iter()
            .map(|t| {
                let mut textareas = Vec::new();
                collect(&t.layout, &mut textareas, &mut Vec::new(), &mut Vec::new());
                textareas
            })
            .collect();
        let kinds: Vec<&str> = templates
            .iter()
            .zip(&fields)
            .filter(|(_, f)| !f.is_empty())
            .map(|(t, _)| t.matcher.kind.as_str())
            .collect();
        let mut wanted = HashSet::new();
        if !kinds.is_empty() {
            let data = self.data.clone();
            let input = self.input_values(cx);
            let lists: Vec<(String, Rc<Vec<Value>>)> = self
                .lists
                .iter()
                .map(|(id, e)| (id.clone(), e.items.clone()))
                .collect();
            for (list, items) in lists {
                for item in items.iter() {
                    let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
                    // Without a key, items would share one field.
                    if item.get("key").is_none() || !kinds.iter().any(|k| *k == "*" || *k == kind) {
                        continue;
                    }
                    let scope = Scope::new(&data).with_input(&input);
                    let Some(t) = select_template(templates, item, scope) else {
                        continue;
                    };
                    let index = templates
                        .iter()
                        .position(|x| std::ptr::eq(x, t))
                        .unwrap_or_default();
                    let key = item_key(item);
                    for (node, props) in &fields[index] {
                        let id = format!("{list}-{key}-{node}");
                        if !self.item_inputs.contains_key(&id) {
                            let field = (node.clone(), props.clone());
                            self.add_item_input(&list, item, field, false, window, cx);
                        }
                        wanted.insert(id);
                    }
                }
            }
        }
        // A component's fields stay while their item is listed.
        let lists = &self.lists;
        self.item_inputs.retain(|id, input| {
            wanted.contains(id)
                || input.scripted
                    && lists
                        .get(&input.list)
                        .is_some_and(|l| l.items.iter().any(|i| item_key(i) == input.item_key))
        });
    }

    /// Makes the text fields of a component that draws `item` of `list`,
    /// those that are not there yet.
    pub(crate) fn add_item_inputs(
        &mut self,
        list: &str,
        item: &Value,
        fields: Vec<(String, TextareaProps)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Without a key, items would share one field.
        if item.get("key").is_none() {
            return;
        }
        for field in fields {
            let element = format!("{list}-{}-{}", item_key(item), field.0);
            if !self.item_inputs.contains_key(&element) {
                self.add_item_input(list, item, field, true, window, cx);
            }
        }
    }

    fn add_item_input(
        &mut self,
        list: &str,
        item: &Value,
        (node, props): (String, TextareaProps),
        scripted: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = item_key(item);
        let id = format!("{list}-{key}-{node}");
        let scope = Scope::new(&self.data).with_item(item);
        let initial = props.value.as_deref();
        let initial = initial.map(|v| path::interpolate(v, scope));
        let state = textarea_state(&props, initial, window, cx);
        let element = id.clone();
        let subscription = cx.subscribe_in(
            &state,
            window,
            move |view, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift: false, .. } = event {
                    view.submit_item(&element, window, cx)
                }
            },
        );
        self.item_inputs.insert(
            id,
            ItemInput {
                state,
                item_key: key,
                node,
                list: list.to_owned(),
                scripted,
                _subscription: subscription,
            },
        );
    }

    /// The textarea of `input` as it is drawn now, and its item; `None` when
    /// it is not shown (e.g. once the dialog it answers is over).
    fn item_field(&self, input: &ItemInput, cx: &App) -> Option<(TextareaProps, Value)> {
        let mut items = self.lists.get(&input.list)?.items.iter();
        let item = items.find(|i| item_key(i) == input.item_key)?;
        let values = self.item_input_values(self.input_values(cx), item, cx);
        let scope = Scope::new(&self.data).with_input(&values);
        let mut shown = Vec::new();
        match select_template(&self.definition.templates, item, scope) {
            Some(t) => shown_textareas(&t.layout, scope.with_item(item), &mut shown),
            None => {
                let key = format!("{}{}-{}-", self.scope(), input.list, input.item_key);
                let own = Rc::new(item.clone());
                let node = script::current().draw(row_component(item)?, &key, &own, &self.data)?;
                shown_textareas(&node, scope.with_item(item), &mut shown);
            }
        }
        let (_, props) = shown.into_iter().find(|(id, _)| *id == input.node)?;
        Some((props, item.clone()))
    }

    /// Return in the text field `element` of a list item: runs its
    /// textarea's `submit` with the item (unless it is disabled).
    pub(super) fn submit_item(
        &mut self,
        element: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(input) = self.item_inputs.get(element) else {
            return;
        };
        let Some((props, item)) = self.item_field(input, cx) else {
            return;
        };
        let Some(action) = &props.submit else {
            return;
        };
        // A function gets the text; an action says itself what it sends.
        let node = input.node.clone();
        let of = matches!(action, ActionProp::Handler(_)).then_some(&*node);
        if !props.is_disabled(Scope::new(&self.data).with_item(&item)) {
            self.run_action(action, of, Some(&item), window, cx);
        }
    }

    /// Whether `state` is the text field of a list item, and if so whether
    /// it is shown: its item is still listed and its textarea is shown in
    /// the item's template (e.g. not once the dialog it answers is over).
    pub(super) fn item_input_shown(&self, state: &Entity<TextareaState>, cx: &App) -> Option<bool> {
        let input = self.item_inputs.values().find(|i| &i.state == state)?;
        Some(self.item_field(input, cx).is_some())
    }

    /// `$.input` for an action run from `item`: its own text fields' text
    /// under their node ids, over the layout's.
    pub(super) fn item_input_values(&self, mut input: Value, item: &Value, cx: &App) -> Value {
        let key = item_key(item);
        if let Value::Object(o) = &mut input
            && item.get("key").is_some()
        {
            for i in self.item_inputs.values().filter(|i| i.item_key == key) {
                o.insert(i.node.clone(), json!(i.state.read(cx).value().to_string()));
            }
        }
        input
    }

    /// The text fields of list items, by element id (for rendering).
    pub(crate) fn item_input_states(
        &self,
    ) -> Rc<std::collections::HashMap<String, Entity<TextareaState>>> {
        Rc::new(
            self.item_inputs
                .iter()
                .map(|(id, i)| (id.clone(), i.state.clone()))
                .collect(),
        )
    }
    pub(super) fn submit(&mut self, input_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let mut textareas = Vec::new();
        collect(
            &self.layout,
            &mut textareas,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        let Some((_, props)) = textareas.iter().find(|(id, _)| id == input_id) else {
            return;
        };
        let disabled = props.is_disabled(Scope::new(&self.data));
        if disabled {
            return;
        }
        if let Some(a) = props.submit.clone() {
            self.run_action(&a, Some(input_id), None, window, cx);
        }
    }

    /// Sets textareas with a `value` and selects with a `default` to those
    /// (after the data they bind to changed, e.g. a filter reset).
    pub(super) fn reapply_widget_values(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (mut textareas, mut selects) = (Vec::new(), Vec::new());
        collect(&self.layout, &mut textareas, &mut selects, &mut Vec::new());
        let scope = Scope::new(&self.data);
        for (id, props) in textareas {
            if let (Some(v), Some(state)) = (&props.value, self.inputs.get(&id)) {
                let text = path::interpolate(v, scope);
                state.update(cx, |s, cx| s.set_value(text, window, cx));
            }
        }
        for (id, props) in selects {
            if let (Some(d), Some(state)) = (&props.default, self.selects.get(&id)) {
                let value = path::interpolate(d, scope);
                state.update(cx, |s, cx| s.set_selected_value(&value, window, cx));
            }
        }
    }

    /// Creates textarea, select and list states for the nodes of the
    /// layout that need them, and drops those of nodes it no longer has (a
    /// hot reload that removed or renamed them), with their subscriptions:
    /// a removed textarea's value would still be sent as `$.input.<id>`.
    pub(super) fn sync_widgets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut textareas = Vec::new();
        let mut selects = Vec::new();
        let mut lists = Vec::new();
        collect(&self.layout, &mut textareas, &mut selects, &mut lists);
        let textarea_ids: HashSet<&str> = textareas.iter().map(|(id, _)| id.as_str()).collect();
        let select_ids: HashSet<&str> = selects.iter().map(|(id, _)| id.as_str()).collect();
        let list_ids: HashSet<&str> = lists.iter().map(|(id, ..)| id.as_str()).collect();
        let mut inputs = (*self.inputs).clone();
        inputs.retain(|id, _| textarea_ids.contains(id.as_str()));
        // A select made searchable or not since its state was made gets a
        // new state (GPUI Kit sets it only when making one).
        let searchable: HashSet<String> = selects
            .iter()
            .filter(|(_, p)| p.searchable)
            .map(|(id, _)| id.clone())
            .collect();
        let mut select_states = (*self.selects).clone();
        select_states.retain(|id, _| {
            select_ids.contains(id.as_str())
                && searchable.contains(id) == self.searchable_selects.contains(id)
        });
        self.searchable_selects = searchable;
        self.select_options
            .retain(|id, _| select_states.contains_key(id));
        self.widget_subscriptions.retain(|id, _| {
            textarea_ids.contains(id.as_str()) && inputs.contains_key(id)
                || select_ids.contains(id.as_str()) && select_states.contains_key(id)
        });
        self.lists.retain(|id, _| list_ids.contains(id.as_str()));
        self.prompts_in_flight
            .retain(|id| textarea_ids.contains(id.as_str()));
        for (id, props) in textareas {
            if inputs.contains_key(&id) {
                continue;
            }
            let initial = props
                .value
                .as_deref()
                .map(|v| path::interpolate(v, Scope::new(&self.data)));
            let state = textarea_state(&props, initial, window, cx);
            let input_id = id.clone();
            let subscription = cx.subscribe_in(
                &state,
                window,
                move |view, _, event: &InputEvent, window, cx| match event {
                    // ⇧Return (and ⌥Return) inserted a line break: GPUI Kit
                    // reports the press all the same.
                    InputEvent::PressEnter { shift: false, .. } => {
                        view.submit(&input_id, window, cx)
                    }
                    InputEvent::Change => view.input_changed(&input_id, window, cx),
                    _ => {}
                },
            );
            self.widget_subscriptions.insert(id.clone(), subscription);
            inputs.insert(id, state);
        }
        self.inputs = Rc::new(inputs);
        for (id, props) in selects {
            if select_states.contains_key(&id) {
                continue;
            }
            let searchable = props.searchable;
            let state = cx.new(|cx| {
                OptionSelect::new(SearchableVec::new(Vec::new()), None, window, cx)
                    .searchable(searchable)
            });
            let select_id = id.clone();
            let subscription = cx.subscribe_in(
                &state,
                window,
                move |view, _, event: &SelectEvent<SearchableVec<SelectOption>>, window, cx| {
                    let SelectEvent::Confirm(_) = event;
                    view.select_changed(&select_id, window, cx);
                    cx.notify();
                },
            );
            self.widget_subscriptions.insert(id.clone(), subscription);
            select_states.insert(id, state);
        }
        self.selects = Rc::new(select_states);
        for (id, follow_tail, items_path, _) in lists {
            let entry = self
                .lists
                .entry(id)
                .or_insert_with(|| ListEntry::new(follow_tail, items_path.clone()));
            entry.set_items_path(items_path);
        }
    }

    /// Keeps each select's options and default in line with the data model.
    pub(super) fn sync_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut nodes = Vec::new();
        collect(&self.layout, &mut Vec::new(), &mut nodes, &mut Vec::new());
        for (id, props) in nodes {
            let Some(state) = self.selects.get(&id).cloned() else {
                continue;
            };
            let scope = Scope::new(&self.data);
            let options: Vec<SelectOption> = props
                .options
                .eval(scope)
                .as_array()
                .into_iter()
                .flatten()
                .map(|v| {
                    let (value, label) = props.option(v, scope);
                    SelectOption {
                        value,
                        label: label.into(),
                    }
                })
                .collect();
            if self.select_options.get(&id) != Some(&options) {
                self.select_options.insert(id.clone(), options.clone());
                let items = SearchableVec::new(options.clone());
                state.update(cx, |s, cx| s.set_items(items, window, cx));
            }
            let default = props
                .default
                .as_deref()
                .map(|d| path::interpolate(d, scope));
            if let Some(default) = default
                && state.read(cx).selected_value().is_none()
                && options.iter().any(|o| o.value == default)
            {
                state.update(cx, |s, cx| s.set_selected_value(&default, window, cx));
            }
        }
    }

    /// Runs a textarea's `change` action after the user edited it.
    pub fn input_changed(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let mut textareas = Vec::new();
        collect(
            &self.layout,
            &mut textareas,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        if let Some(a) = textareas
            .into_iter()
            .find(|(i, _)| i == id)
            .and_then(|(_, p)| p.change)
        {
            self.run_action(&a, Some(id), None, window, cx);
        }
    }

    /// Runs a select's `change` action after the user picked a value.
    pub fn select_changed(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let mut selects = Vec::new();
        collect(&self.layout, &mut Vec::new(), &mut selects, &mut Vec::new());
        if let Some(a) = selects
            .into_iter()
            .find(|(i, _)| i == id)
            .and_then(|(_, p)| p.change)
        {
            self.run_action(&a, Some(id), None, window, cx);
        }
    }

    pub(super) fn input_values(&self, cx: &App) -> Value {
        let mut out: serde_json::Map<String, Value> = self
            .inputs
            .iter()
            .map(|(k, v)| (k.clone(), json!(v.read(cx).value().to_string())))
            .collect();
        for (k, v) in self.selects.iter() {
            let value = v.read(cx).selected_value().cloned().unwrap_or_default();
            out.insert(k.clone(), json!(value));
        }
        Value::Object(out)
    }
}
