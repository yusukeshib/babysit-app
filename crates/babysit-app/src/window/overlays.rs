//! What opens over the layout: the new-session, rename and Settings
//! sheets (`$.view.new_session`, `$.view.rename`, `$.view.rename_host`,
//! `$.view.settings`) and the focus of shown sheets,
//! and the context menu of a row (the image preview is in `preview`).

use std::rc::Rc;

use babysit_app_core::ui::path::{self, Scope};
use gpui_kit::*;
use serde_json::Value;

use babysit_app_core::engine::Action;

use super::actions::Then;
use super::layout::{collect, sheet_focus, shown_sheets};
use super::{RenameTarget, WindowView};
use crate::menu::{self, ContextMenuState, MenuCommand};

impl WindowView {
    /// Opens the new-session sheet (`$.view.new_session`), where the host
    /// is chosen, `host` (the one given, else the open session's) first.
    /// On the Mac a host the definition gave (`given`, e.g. a host
    /// header's +) needs no choice: a session starts there at once, in its
    /// home folder, without the sheet.
    pub(super) fn begin_new_session(
        &mut self,
        host: Option<String>,
        given: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.touch
            && given
            && let Some(host) = host
        {
            return self.send_action(Action::NewSession { host }, Then::Nothing, cx);
        }
        self.rename_target = None;
        self.settings_open = false;
        self.new_session = Some(host);
        self.compose();
        // (Re)opened: its field starts again, even if it was open.
        self.shown_sheets.clear();
        self.focus_shown_sheets(window, cx);
        cx.notify();
    }

    /// Opens the rename sheet for `target`: a session (`$.view.rename`)
    /// or a host (`$.view.rename_host`).
    pub(super) fn begin_rename(
        &mut self,
        target: RenameTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_session = None;
        self.settings_open = false;
        self.rename_target = Some(target);
        self.compose();
        self.shown_sheets.clear();
        self.focus_shown_sheets(window, cx);
        cx.notify();
    }

    /// Opens the Settings sheet (`$.view.settings`). The installed fonts
    /// are listed again, so a font installed since is there (and a chosen
    /// one that was missing is used now).
    pub(super) fn show_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.new_session = None;
        self.rename_target = None;
        self.settings_open = true;
        self.font_families = Some(Rc::new(crate::style::font_families(cx)));
        self.apply_fonts(cx);
        self.compose();
        // Reopened: its selects show the fonts in use again.
        self.shown_sheets.clear();
        self.focus_shown_sheets(window, cx);
        window.refresh();
        cx.notify();
    }

    /// A sheet that is shown now and was not at the last check gives its
    /// `focus` textarea (else its first) keyboard focus: its text is set to
    /// its `value` (empty without one) and selected, so typing replaces it
    /// (as renaming in Finder does).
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
            for (id, _) in selects {
                if let Some(state) = self.selects.get(&id) {
                    state.update(cx, |s, cx| s.set_selected_index(None, window, cx));
                }
            }
            let Some((id, props)) = sheet_focus(sheet) else {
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
