//! Keyboard focus: the composer (the first `autofocus` textarea) gets it
//! when nothing else should have it, and typing outside text fields goes
//! to it.

use babysit_app_core::ui::path::Scope;
use gpui_kit::base::TextSelection;
use gpui_kit::component::input::TextareaState;
use gpui_kit::*;

use super::WindowView;
use super::keys::{SELECTABLE_TEXT_CONTEXT, TEXT_VIEW_CONTEXT};
use super::layout::{
    collect, sheet_focus, sheet_shown, shown_layers, shown_sheets, shown_textareas,
};

impl WindowView {
    /// The composer's state (the first `autofocus` textarea of the
    /// built-in UI), shown or not: the queued messages go back to it even
    /// while a sheet hides it.
    pub(super) fn composer_state(&self) -> Option<Entity<TextareaState>> {
        let mut textareas = Vec::new();
        collect(
            &self.layout,
            &mut textareas,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        let (id, _) = textareas.into_iter().find(|(_, p)| p.autofocus)?;
        self.inputs.get(&id).cloned()
    }

    /// The composer (the first `autofocus` textarea) while it can take
    /// focus: shown and enabled, with no sheet, no layer and no session
    /// list over it.
    fn composer(&self, cx: &App) -> Option<Entity<TextareaState>> {
        if self.layer_shown() || self.drawer_shown() {
            return None;
        }
        let input = self.input_values(cx);
        let scope = Scope::new(&self.data).with_input(&input);
        if sheet_shown(&self.layout) {
            return None;
        }
        let mut shown = Vec::new();
        shown_textareas(&self.layout, &mut shown);
        let (id, props) = shown.into_iter().find(|(_, p)| p.autofocus)?;
        let disabled = props.is_disabled(scope);
        if disabled {
            return None;
        }
        self.inputs.get(&id).cloned()
    }

    /// Gives the composer focus when nothing else should have it: after a
    /// session opened (`focus_pending`), or while focus is on the window
    /// itself (at launch, after a sheet closed, after a click outside text
    /// fields) or in a text field the data hides now. A focused text field
    /// that is shown (the Filter, a sheet's field) keeps it. Without a
    /// composer, the window itself takes it.
    pub(super) fn keep_composer_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // One beside the window's own session takes focus only from within.
        if self.pane.is_some() && !self.focus_handle.contains_focused(window, cx) {
            return;
        }
        self.return_focus(window, cx);
        let pending = std::mem::take(&mut self.focus_pending);
        // And keeps it, but for what covers the window.
        if !pending && self.pane_focused(window, cx) {
            if self.modal_shown(cx) {
                window.focus(&self.focus_handle, cx);
            }
            return;
        }
        if self.menu_or_layer_shown() {
            if !self.focus_handle.is_focused(window) && !self.layer_input_focused(window, cx) {
                window.focus(&self.focus_handle, cx);
            }
            return;
        }
        // A sheet without a text field (e.g. one the engine's data shows,
        // such as the Stop confirmation) takes the keys from the composer
        // (and the other text fields of the layout): the window holds
        // focus. A control of the sheet that took focus keeps it (the
        // search field of a select's list, in Settings).
        let mut sheets = Vec::new();
        shown_sheets(&self.layout, &mut sheets);
        if sheets.first().is_some_and(|s| sheet_focus(s).is_none()) {
            self.keyless_sheet_shown = true;
            if window.focused(cx).is_none() || self.focused_input(window, cx).is_some() {
                window.focus(&self.focus_handle, cx);
            }
            return;
        }
        // Closed: a control of it that kept focus is gone from the window
        // (GPUI keeps focus on it all the same); the window takes focus,
        // and then the composer as after any sheet.
        if std::mem::take(&mut self.keyless_sheet_shown) && self.focused_input(window, cx).is_none()
        {
            window.focus(&self.focus_handle, cx);
        }
        // A text field the data hides now (e.g. the composer of a session
        // shown before a read-only one) holds no focus: keys would reach
        // nothing.
        let hidden = self.focus_is_hidden(window, cx);
        // Text that a selection gesture focused (at the press, before
        // anything is selected) keeps focus during the gesture and while the
        // selection lasts: assistive apps read the selected text from the
        // focused element (macOS `AXSelectedText`). Typing still reaches the
        // composer (`on_key_down`).
        let idle = hidden
            || (self.focus_is_idle(window, cx)
                && !TextSelection::has_selection(window, cx)
                && !TextSelection::is_selecting(window, cx));
        match self.composer(cx) {
            // A touch screen opens its keyboard for a focused text field:
            // the composer takes focus only when tapped.
            Some(_) if self.touch => {}
            Some(state) if pending || idle => {
                if !state.read(cx).focus_handle(cx).is_focused(window) {
                    state.update(cx, |s, cx| s.focus(window, cx));
                }
            }
            // Something must hold focus for key bindings (⌘N, Esc) to
            // reach the window.
            _ if hidden || window.focused(cx).is_none() => window.focus(&self.focus_handle, cx),
            _ => {}
        }
    }

    /// When a layer comes, notes what has focus; when it went, gives focus
    /// back: to the text field that had it (not on a touch screen, where
    /// that opens the keyboard), or to the view it was in.
    fn return_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.layer_shown() {
            if self.layer_return.is_none() {
                self.layer_return = Some(self.focus_to_return(window, cx));
            }
        } else if let Some(back) = self.layer_return.take() {
            window.focus(&back, cx);
            if self.focused_input(window, cx).is_none() && !self.pane_focused(window, cx) {
                window.focus(&self.focus_handle, cx);
            }
        }
    }

    fn focus_to_return(&self, window: &Window, cx: &App) -> FocusHandle {
        for pane in self.panes.values() {
            let pane = pane.read(cx);
            if pane.focus_handle.contains_focused(window, cx) {
                return pane.focus_to_return(window, cx);
            }
        }
        self.focused_input(window, cx)
            .filter(|_| !self.touch)
            .map_or_else(|| self.focus_handle.clone(), |s| s.focus_handle(cx))
    }

    /// Focus is in a text field of the layer on top, with no menu over it.
    fn layer_input_focused(&self, window: &Window, cx: &App) -> bool {
        if self.context_menu.is_some() {
            return false;
        }
        let mut layers = Vec::new();
        shown_layers(&self.layout, &mut layers);
        let Some(layer) = layers.last() else {
            return false;
        };
        let mut fields = Vec::new();
        shown_textareas(layer, &mut fields);
        fields.iter().any(|(id, _)| {
            let state = self.inputs.get(id);
            state.is_some_and(|s| s.read(cx).focus_handle(cx).is_focused(window))
        })
    }

    /// Whether focus is in a textarea that is not shown: one of the layout,
    /// or the text field of a list item (a dialog's).
    fn focus_is_hidden(&self, window: &Window, cx: &App) -> bool {
        let Some(focused) = self.focused_input(window, cx) else {
            return false;
        };
        if let Some(shown) = self.item_input_shown(&focused, cx) {
            return !shown;
        }
        let mut shown = Vec::new();
        // The drawer shows the list the page hides, with its fields
        // (Filter).
        if self.drawer_shown()
            && let Some(list) = self.drawer_page()
        {
            shown_textareas(&list, &mut shown);
            // And covers the composer.
            if self.composer_state().as_ref() == Some(&focused) {
                return true;
            }
        }
        shown_textareas(&self.layout, &mut shown);
        !shown
            .iter()
            .any(|(id, _)| self.inputs.get(id) == Some(&focused))
    }

    /// Whether focus is somewhere that takes no typing: nowhere, the window
    /// itself (after a click outside text fields or a closed sheet), or
    /// selectable text (a selection gesture focuses the text it starts in).
    /// Not in a text field, menu or other control.
    fn focus_is_idle(&self, window: &Window, cx: &App) -> bool {
        match window.focused(cx) {
            None => true,
            Some(f) if f == self.focus_handle => true,
            Some(_) => window.context_stack().last().is_some_and(|c| {
                c.contains(TEXT_VIEW_CONTEXT) || c.contains(SELECTABLE_TEXT_CONTEXT)
            }),
        }
    }

    /// A printable key typed while focus is not in a text field (see
    /// [`Self::focus_is_idle`]) goes to the composer.
    pub(super) fn on_key_down(
        &mut self,
        e: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let m = &e.keystroke.modifiers;
        // A searchable menu takes what is typed as its filter.
        if self
            .context_menu
            .as_ref()
            .is_some_and(|c| c.filter.is_some())
            && !(m.control || m.platform || m.function)
        {
            let typed = if e.keystroke.key == "backspace" {
                Some(None)
            } else {
                e.keystroke
                    .key_char
                    .as_deref()
                    .filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
                    .map(Some)
            };
            if let Some(text) = typed
                && self.menu_type(text, cx)
            {
                cx.stop_propagation();
                return;
            }
        }
        if m.control || m.platform || m.function || !self.focus_is_idle(window, cx) {
            return;
        }
        let Some(text) = e
            .keystroke
            .key_char
            .as_deref()
            .filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
        else {
            return;
        };
        let Some(state) = self.composer(cx) else {
            return;
        };
        let text = text.to_owned();
        state.update(cx, |s, cx| {
            s.focus(window, cx);
            s.replace(text, window, cx);
        });
        cx.stop_propagation();
    }
}
