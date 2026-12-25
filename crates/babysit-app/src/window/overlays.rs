//! What opens over the layout: the focus of shown sheets (the engine's
//! `$.app.sheets` and the definition's own),
//! and the context menu of a row (the image preview is in `preview`).

use std::rc::Rc;

use babysit_app_core::ui::path::{self, Scope};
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
    /// arrows do nothing and Return confirms the sheet as it opened.
    pub(super) fn focus_shown_sheets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.input_values(cx);
        let scope = Scope::new(&self.data).with_input(&input);
        let mut shown = Vec::new();
        shown_sheets(&self.definition.layout, scope, &mut shown);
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
            let value = props
                .value
                .as_deref()
                .map(|v| path::interpolate(v, scope))
                .unwrap_or_default();
            state.update(cx, |s, cx| {
                s.set_value(value, window, cx);
                s.focus(window, cx);
                s.select_all(window, cx);
            });
        }
        self.shown_sheets = shown.into_iter().map(|n| n.id.clone()).collect();
    }

    /// A sheet closed: its field (hidden now) gives up focus, which goes
    /// back to the composer on the next render.
    pub(super) fn sheet_closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        self.compose();
    }

    /// Opens a row's context menu at `at` (window coordinates); the window
    /// takes focus, so the arrow keys, Return and Esc go to the menu.
    pub fn open_context_menu(
        &mut self,
        at: Point<Pixels>,
        entries: Vec<babysit_app_core::ui::MenuEntry>,
        item: Option<Rc<Value>>,
        cx: &mut Context<Self>,
    ) {
        // The window takes focus on the next render (see
        // `keep_composer_focus`), so the menu's keys reach it.
        self.open_menu_at(at, gpui::Anchor::TopLeft, entries, item, cx);
    }

    /// Opens the `long_press_menu` a long press at `at` asked for: on iOS
    /// the system's edit menu; the window's own where there is none (a
    /// test's touch screen, or when UIKit cannot show it).
    pub fn open_long_press_menu(
        &mut self,
        at: Point<Pixels>,
        entries: Vec<babysit_app_core::ui::MenuEntry>,
        item: Option<Rc<Value>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(target_os = "ios")]
        {
            let shown = self.system_menu_entries(&entries, item.clone(), window, cx);
            // No entry is shown for this item: no menu.
            if shown.is_empty() {
                return;
            }
            match crate::ios_item_text::open_menu(window, at, shown) {
                Ok(()) => return,
                Err(e) => eprintln!("babysit-app: edit menu: {e:#}"),
            }
        }
        #[cfg(not(target_os = "ios"))]
        let _ = window;
        self.open_context_menu(at, entries, item, cx);
    }

    /// The items of a menu of `entries` for `item` as the system's edit
    /// menu takes them, each running its action in this window.
    #[cfg(target_os = "ios")]
    fn system_menu_entries(
        &self,
        entries: &[babysit_app_core::ui::MenuEntry],
        item: Option<Rc<Value>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<crate::ios_item_text::Entry> {
        let env = self.env(cx);
        let handle = window.window_handle();
        menu::entry_rows(entries, item, &env)
            .into_iter()
            .filter_map(|row| {
                let menu::Row::Item {
                    label,
                    action: Some(command),
                    item,
                    disabled,
                    ..
                } = row
                else {
                    return None;
                };
                let (view, cx) = (cx.entity().downgrade(), cx.to_async());
                let run = Box::new(move || {
                    let _ = cx.clone().update_window(handle, |_, window, cx| {
                        let _ = view.update(cx, |v, cx| {
                            v.run_menu_command(&command, item.as_deref(), window, cx)
                        });
                    });
                });
                Some(crate::ios_item_text::Entry {
                    label,
                    disabled,
                    run,
                })
            })
            .collect()
    }

    /// Opens a menu with its `corner` at `at` (a button's menu on a touch
    /// screen, aligned with the button).
    pub fn open_menu_at(
        &mut self,
        at: Point<Pixels>,
        corner: gpui::Anchor,
        entries: Vec<babysit_app_core::ui::MenuEntry>,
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
        });
        cx.notify();
    }

    /// Makes the open menu searchable (a `menu_button`'s `searchable`):
    /// typing filters its items (see [`Self::menu_type`]).
    pub fn set_menu_searchable(&mut self, searchable: bool, cx: &mut Context<Self>) {
        if let Some(m) = &mut self.context_menu {
            m.filter = searchable.then(String::new);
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

    /// Opens the app's own menu at `at`: `commands` alone.
    pub fn open_command_menu(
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
        });
        cx.notify();
    }

    /// Runs the menu item's `command` (`item`: the template item a
    /// definition's action runs with).
    pub fn run_menu_command(
        &mut self,
        command: &MenuCommand,
        item: Option<&Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            MenuCommand::Action(a) => self.run_action(a, None, item, window, cx),
            MenuCommand::Download(d) => self.download(d.clone(), cx),
            MenuCommand::Select { id, value, .. } => {
                if let Some(state) = self.selects.get(id).cloned() {
                    state.update(cx, |s, cx| s.set_selected_value(value, window, cx));
                    self.select_changed(id, window, cx);
                    cx.notify();
                }
            }
            #[cfg(target_os = "ios")]
            MenuCommand::Attach { input, from } => self.attach_from(input, *from, window, cx),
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
