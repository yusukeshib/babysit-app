//! Textarea and select states: created for the UI's nodes,
//! their options and values kept in line with `$`, their values as
//! `$.input`, and their `submit` and `change` actions. A textarea inside a
//! list item has a state per list item ([`ItemInput`]).

use std::collections::HashSet;
use std::rc::Rc;

use babysit_app_core::ui::path::Scope;
use babysit_app_core::ui::{ActionProp, TextareaProps, script, select_option};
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

/// The text field of a textarea in a list item; by
/// its element id (`<list>-<item key>-<node id>`).
pub(super) struct ItemInput {
    pub(super) state: Entity<TextareaState>,
    /// The key of its list item (`item_key`).
    pub(super) item_key: String,
    /// The textarea's node id (its `$.input.<id>` in the item's actions).
    pub(super) node: String,
    /// The list it is in.
    list: String,
    _subscription: Subscription,
}

/// A new textarea state for `props`, with `initial` text.
fn textarea_state(
    props: &TextareaProps,
    initial: Option<String>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<TextareaState> {
    let rows = props.rows.unwrap_or(1).max(1) as usize;
    let max_rows = (props.max_rows.unwrap_or(8) as usize).max(rows);
    let code = props.code;
    let placeholder = props.placeholder.clone().unwrap_or_default();
    cx.new(|cx| {
        let s = TextareaState::new(window, cx)
            .auto_grow(rows, max_rows)
            .placeholder(placeholder)
            .submit_on_enter(!code);
        match initial {
            Some(v) => s.default_value(v),
            None => s,
        }
    })
}

impl WindowView {
    /// Drops the text fields of list items that are gone. They are made as
    /// their item is first drawn ([`Self::add_item_inputs`]).
    pub(super) fn sync_item_inputs(&mut self) {
        let lists = &self.lists;
        self.item_inputs.retain(|_, input| {
            lists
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
                self.add_item_input(list, item, field, window, cx);
            }
        }
    }

    fn add_item_input(
        &mut self,
        list: &str,
        item: &Value,
        (node, props): (String, TextareaProps),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = item_key(item);
        let id = format!("{list}-{key}-{node}");
        let initial = props.value.as_deref();
        let initial = initial.map(|v| v.to_owned());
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
                _subscription: subscription,
            },
        );
    }

    /// The textarea of `input` as it is drawn now, and its item; `None` when
    /// it is not shown (e.g. once the dialog it answers is over).
    fn item_field(&self, input: &ItemInput, _cx: &App) -> Option<(TextareaProps, Value)> {
        let mut items = self.lists.get(&input.list)?.items.iter();
        let item = items.find(|i| item_key(i) == input.item_key)?;
        let mut shown = Vec::new();
        let key = format!("{}{}-{}-", self.scope(), input.list, input.item_key);
        let own = Rc::new(item.clone());
        let node = script::current().draw(row_component(item)?, &key, &own, &self.data)?;
        shown_textareas(&node, &mut shown);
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
    /// the item's row (e.g. not once the dialog it answers is over).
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
        for (id, props) in textareas {
            if let (Some(v), Some(state)) = (&props.value, self.inputs.get(&id)) {
                let text = v.to_owned();
                state.update(cx, |s, cx| s.set_value(text, window, cx));
            }
        }
        for (id, props) in selects {
            if let (Some(d), Some(state)) = (&props.default, self.selects.get(&id)) {
                let value = d.to_owned();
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
            let initial = props.value.as_deref().map(|v| v.to_owned());
            let state = textarea_state(&props, initial, window, cx);
            let (input_id, code) = (id.clone(), props.code);
            let subscription = cx.subscribe_in(
                &state,
                window,
                move |view, _, event: &InputEvent, window, cx| match event {
                    // ⇧Return (and ⌥Return) inserted a line break: GPUI Kit
                    // reports the press all the same.
                    InputEvent::PressEnter { shift: false, .. } if !code => {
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
                    let (value, label) = select_option(v);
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
            let default = props.default.as_deref().map(|d| d.to_owned());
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
