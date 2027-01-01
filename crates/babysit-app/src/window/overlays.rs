//! What opens over the layout: the focus of shown sheets,
//! and the context menu of a row (the images of a `layer` are in `viewer`).

use std::rc::Rc;

use babysit_app_core::ui::{MenuEntry, script};
use gpui_kit::*;
use serde_json::Value;

use super::WindowView;
use super::layout::{collect, sheet_focus, shown_sheets};
use crate::menu::{self, ContextMenuState, MenuCommand};

impl WindowView {
    /// A sheet that is shown now and was not at the last check gives its
    /// `focus` textarea (else its first) keyboard focus: its text is set to
    /// its `value` (empty without one) and selected, so typing replaces it
    /// (as renaming in Finder does). A sheet without textareas gives its
    /// first select focus instead, as a Mac dialog its first control: the
    /// arrow keys open it and Return presses the default button (see
    /// `on_confirm_sheet`). Otherwise the keys go to the window, where the
    /// arrows do nothing and Return confirms the sheet as it opened. When
    /// the last one closed, its field (hidden now) gives up focus, which
    /// goes back to the composer on the next render.
    pub(super) fn focus_shown_sheets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut shown = Vec::new();
        shown_sheets(&self.layout, &mut shown);
        for sheet in &shown {
            if self.shown_sheets.contains(&sheet.id) {
                continue;
            }
            // It opens at its top.
            crate::interpret::sheet_scroll().set_offset(Point::default());
            // Its selects start again from their `default` (see
            // `sync_selects`).
            let mut selects = Vec::new();
            collect(sheet, &mut Vec::new(), &mut selects, &mut Vec::new());
            for (id, _) in &selects {
                if let Some(state) = self.selects.get(id) {
                    state.update(cx, |s, cx| s.set_selected_index(None, window, cx));
                }
            }
            let Some((id, props)) = sheet_focus(sheet) else {
                if let Some(state) = selects.first().and_then(|(id, _)| self.selects.get(id)) {
                    state.update(cx, |s, cx| s.focus(window, cx));
                }
                continue;
            };
            let Some(state) = self.inputs.get(&id).cloned() else {
                continue;
            };
            // Made with its text; typing over all of it would be a mistake.
            if props.code {
                if !self.touch {
                    state.update(cx, |s, cx| s.focus(window, cx));
                }
                continue;
            }
            let value = props
                .value
                .as_deref()
                .map(|v| v.to_owned())
                .unwrap_or_default();
            state.update(cx, |s, cx| {
                s.set_value(value, window, cx);
                s.focus(window, cx);
                s.select_all(window, cx);
            });
        }
        let closed = shown.is_empty() && !self.shown_sheets.is_empty();
        self.shown_sheets = shown.into_iter().map(|n| n.id.clone()).collect();
        if closed {
            window.focus(&self.focus_handle, cx);
        }
    }

    /// Opens a row's context menu at `at` (window coordinates); the window
    /// takes focus, so the arrow keys, Return and Esc go to the menu.
    pub fn open_context_menu(
        &mut self,
        at: Point<Pixels>,
        entries: Vec<MenuEntry>,
        item: Option<Rc<Value>>,
        cx: &mut Context<Self>,
    ) {
        // The window takes focus on the next render (see
        // `keep_composer_focus`), so the menu's keys reach it.
        self.open_menu_at(at, gpui::Anchor::TopLeft, entries, item, cx);
    }

    /// While text is selected, the lists that follow their end stay where
    /// they are: the selected text would scroll away under the handles as a
    /// reply is written. A list still at its end follows again once the
    /// selection is gone.
    #[cfg(target_os = "ios")]
    pub(super) fn hold_lists(&self) {
        if crate::ios_text_selection::has_selection() {
            for entry in self.lists.values() {
                entry.state.pause_following_tail();
            }
        }
    }

    /// Painted after everything else: puts UIKit's text selection on the
    /// selectable texts of the frame (iOS).
    pub(super) fn native_text_selection(&self, cx: &App) -> Option<AnyElement> {
        #[cfg(target_os = "ios")]
        {
            // Behind a sheet nothing scrolls.
            let lists: Vec<_> = match self.modal_shown(cx) {
                true => Vec::new(),
                false => self.lists.values().map(|e| e.state.clone()).collect(),
            };
            let layer = canvas(
                |_, _, _| (),
                move |_, _, window, cx| {
                    crate::ios_text_selection::sync(
                        window,
                        crate::text_document::painted(window, cx),
                    );
                    let async_window = window.to_async(cx);
                    crate::ios_text_selection::on_scroll(Rc::new(move |at, by| {
                        for list in lists.iter().filter(|l| l.viewport_bounds().contains(&at)) {
                            list.scroll_by(by);
                        }
                        // The window may be closing.
                        let _ = async_window.clone().update(|window, _| window.refresh());
                    }));
                    window.on_mouse_event(|e: &MouseDownEvent, phase, _, _| {
                        if phase.capture() {
                            crate::ios_text_selection::tapped(e.position);
                        }
                    });
                },
            )
            .absolute();
            Some(deferred(layer).with_priority(9).into_any_element())
        }
        #[cfg(test)]
        {
            let _ = cx;
            let layer = canvas(
                |_, _, _| (),
                |_, _, window, cx| {
                    crate::text_document::PAINTED.set(crate::text_document::painted(window, cx));
                },
            )
            .absolute();
            Some(deferred(layer).with_priority(9).into_any_element())
        }
        #[cfg(not(any(target_os = "ios", test)))]
        {
            let _ = cx;
            None
        }
    }

    /// Opens a menu with its `corner` at `at` (a button's menu on a touch
    /// screen, aligned with the button).
    pub fn open_menu_at(
        &mut self,
        at: Point<Pixels>,
        corner: gpui::Anchor,
        entries: Vec<MenuEntry>,
        item: Option<Rc<Value>>,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = Some(ContextMenuState {
            at,
            corner,
            entries,
            item,
            highlighted: None,
            commands: Vec::new(),
            filter: None,
            search: Default::default(),
            of_session: false,
        });
        cx.notify();
    }

    /// Makes the open menu searchable (a `menu_button`'s `searchable`):
    /// typing filters its items (see [`Self::menu_type`]).
    pub fn set_menu_searchable(&mut self, search: Option<menu::Search>, cx: &mut Context<Self>) {
        if let Some(m) = &mut self.context_menu {
            m.filter = search.is_some().then(String::new);
            m.search = search.unwrap_or_default();
            cx.notify();
        }
    }

    /// Text typed while a searchable menu is open: `text` is added to its
    /// filter, `None` takes the last character away (Backspace). The first
    /// item that is left is highlighted, so Return chooses it. Returns
    /// whether the menu took it.
    pub(super) fn menu_type(&mut self, text: Option<&str>, cx: &mut Context<Self>) -> bool {
        let Some(filter) = self.context_menu.as_mut().and_then(|m| m.filter.as_mut()) else {
            return false;
        };
        match text {
            Some(t) => filter.push_str(t),
            None => {
                filter.pop();
            }
        }
        let typed = !filter.is_empty();
        let mut env = self.env(cx);
        env.view = Some(cx.entity().downgrade());
        if let Some(m) = &mut self.context_menu {
            let rows = m.rows(&env);
            m.highlighted = typed.then(|| menu::step(&rows, None, true)).flatten();
        }
        cx.notify();
        true
    }

    /// Opens select `id`'s options as a pop-up button's menu (a touch
    /// screen), its corner at `at`, the chosen one checked.
    pub fn open_select_menu(
        &mut self,
        at: Point<Pixels>,
        corner: gpui::Anchor,
        id: &str,
        cx: &mut Context<Self>,
    ) {
        let current = self
            .selects
            .get(id)
            .and_then(|s| s.read(cx).selected_value().cloned());
        let commands = self
            .select_options
            .get(id)
            .map(|options| {
                options
                    .iter()
                    .map(|o| {
                        let command = MenuCommand::Select {
                            id: id.to_owned(),
                            value: o.value().clone(),
                            current: current.as_ref() == Some(o.value()),
                        };
                        (o.label().to_string(), command)
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.open_command_menu(at, commands, cx);
        if let Some(m) = &mut self.context_menu {
            m.corner = corner;
        }
    }

    /// The entries shown of the menu that `component` gives for `about`.
    pub(super) fn component_menu<'a>(
        &self,
        component: &str,
        about: impl Into<script::Given<'a>>,
    ) -> Vec<MenuEntry> {
        let mut entries = script::current().menu(component, about, &self.data);
        entries.retain(|e| e.visible != Some(false));
        entries
    }

    /// Opens a menu of `commands` alone at `at`.
    fn open_command_menu(
        &mut self,
        at: Point<Pixels>,
        commands: Vec<(String, MenuCommand)>,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = Some(ContextMenuState {
            at,
            corner: gpui::Anchor::TopLeft,
            entries: Vec::new(),
            item: None,
            highlighted: None,
            commands,
            filter: None,
            search: Default::default(),
            of_session: false,
        });
        cx.notify();
    }

    /// Runs the menu item's `command` (`item`: the list item a
    /// node's action runs with).
    pub fn run_menu_command(
        &mut self,
        command: &MenuCommand,
        item: Option<&Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            MenuCommand::Action(a) => self.run_action(a, None, item, window, cx),
            MenuCommand::Select { id, value, .. } => {
                if let Some(state) = self.selects.get(id).cloned() {
                    state.update(cx, |s, cx| s.set_selected_value(value, window, cx));
                    self.select_changed(id, window, cx);
                    cx.notify();
                }
            }
        }
    }

    pub fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            self.compose();
            cx.notify();
        }
    }

    /// The pointer entered (or left) row `i` of the menu.
    pub fn highlight_menu_row(&mut self, i: usize, hovered: bool, cx: &mut Context<Self>) {
        if let Some(m) = &mut self.context_menu {
            if hovered {
                m.highlighted = Some(i);
            } else if m.highlighted == Some(i) {
                m.highlighted = None;
            }
            cx.notify();
        }
    }

    /// Arrow keys, Return and Esc while the context menu is open. Returns
    /// whether the key was the menu's.
    pub(super) fn menu_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(m) = &self.context_menu else {
            return false;
        };
        let mut env = self.env(cx);
        env.view = Some(cx.entity().downgrade());
        let rows = m.rows(&env);
        match key {
            "down" | "up" => {
                let next = menu::step(&rows, m.highlighted, key == "down");
                if let Some(m) = &mut self.context_menu {
                    m.highlighted = next;
                }
                cx.notify();
            }
            "enter" | "space" => {
                let chosen = m.highlighted.and_then(|i| match rows.get(i) {
                    Some(menu::Row::Item {
                        action: Some(a),
                        item,
                        disabled: false,
                        ..
                    }) => Some((a.clone(), item.clone())),
                    _ => None,
                });
                self.close_context_menu(cx);
                if let Some((a, item)) = chosen {
                    self.run_menu_command(&a, item.as_deref(), window, cx);
                }
            }
            "escape" => self.close_context_menu(cx),
            // Other keys are eaten while the menu is open.
            _ => {}
        }
        true
    }
}
