//! Keys and menus: the app's actions and key bindings, the app menus,
//! and the keys a plugin binds (a button's or textarea's `shortcut`,
//! a textarea's `keys`, `shortcuts`) with what they run.

use babysit_app_core::ui::path::Scope;
use babysit_app_core::ui::script;
use babysit_app_core::ui::{ActionProp, ActionSpec, ButtonVariant, Node, NodeKind, shortcut};
use gpui_kit::component::input::{
    Copy as CopyText, Cut, Delete, Enter, MoveToNextWord, MoveToPreviousWord, Paste, Redo,
    SelectAll, Undo,
};
use gpui_kit::*;

use super::WindowView;
use super::layout::{
    layer_dismiss, sheet_dismiss, sheet_shown, shown_layers, shown_nodes, shown_sheets,
    shown_textareas,
};
use babysit_app_core::engine::Action as EngineAction;

actions!(
    babysit_app,
    [
        /// Quit the app (⌘Q).
        Quit,
        /// File > New Session without a key in the UI: runs
        /// `begin_new_session`.
        NewSessionSheet,
        /// babysit > Restart to Update (X.Y.Z)…: runs `apply_update`.
        RestartToUpdate,
        /// babysit > Check for Updates…: checks at once.
        CheckForUpdates,
        /// babysit > Settings… (⌘,): runs `show_settings`.
        OpenSettings,
        /// Close the sheet (Esc).
        Dismiss,
        /// One text size step up (⌘+).
        MakeTextBigger,
        /// One text size step down (⌘-).
        MakeTextSmaller,
        /// The default text size (⌘0).
        MakeTextNormalSize,
        /// Readline ⌃K: cut to the end of the line into the kill buffer.
        KillToEndOfLine,
        /// Readline ⌃U: cut to the start of the line into the kill buffer.
        KillToStartOfLine,
        /// Readline ⌃W: cut the word before the cursor into the kill buffer.
        KillWordBackward,
        /// Readline ⌃Y: insert the kill buffer.
        Yank,
        /// The open context menu: highlight the next / previous item.
        MenuDown,
        MenuUp,
        /// The open context menu: choose the highlighted item.
        MenuConfirm,
        /// Return while a sheet is shown and focus is on the window: presses
        /// the sheet's default button (`variant: "default"`), as a macOS
        /// dialog does.
        ConfirmSheet,
        /// ⌃Tab / ⌃⇧Tab: keyboard focus to the next / previous control,
        /// also out of a textarea (where Tab indents), as on macOS.
        FocusNext,
        FocusPrevious,
        /// Window > Minimize (⌘M).
        Minimize,
        /// Window > Zoom.
        Zoom,
        /// ⌃⌘F: full screen on or off (macOS adds View > Enter Full
        /// Screen itself for a window that can go full screen).
        ToggleFullScreen,
        /// babysit > Hide Babysit (⌘H).
        HideApp,
        /// babysit > Hide Others (⌥⌘H).
        HideOtherApps,
        /// babysit > Show All.
        ShowAllApps,
    ]
);

/// A key the UI binds (a button's or textarea's `shortcut`, or a
/// command's), in its canonical form.
#[derive(Clone, PartialEq, serde::Deserialize, Action)]
#[action(namespace = babysit_app, no_json)]
pub struct BoundKey {
    key: String,
}

#[cfg(test)]
impl BoundKey {
    pub(super) fn new(key: &str) -> Self {
        Self { key: key.into() }
    }
}

/// A menu item of a command without a key.
#[derive(Clone, PartialEq, serde::Deserialize, Action)]
#[action(namespace = babysit_app, no_json)]
pub struct RunCommand {
    id: String,
}

/// The menus the app has; a plugin's command can go in one, or in another.
const BUILTIN_MENUS: &[&str] = &["Babysit", "File", "Session", "Go", "Edit", "View", "Window"];

/// The keys bound to [`BoundKey`] so far (bindings stay for the
/// app's life; a key a later layout dropped does nothing).
#[derive(Default)]
struct BoundKeys(std::collections::HashSet<String>);

impl Global for BoundKeys {}

/// Binds the keys of `layout` that are not bound yet. Keys GPUI
/// Kit's text fields bind too ([`shortcut::TEXT_FIELD_KEYS`]) are bound in
/// their context as well, so the UI's binding comes first there
/// (and passes a caret key on to the field while it has text, see
/// [`WindowView::on_bound_key`]).
pub(super) fn bind_layout_keys(layout: &Node, cx: &mut App) {
    let keys: Vec<String> = layout_keys(layout)
        .into_iter()
        .filter(|k| !cx.default_global::<BoundKeys>().0.contains(k))
        .collect();
    // Binding keys draws every window again, also when there are none.
    if keys.is_empty() {
        return;
    }
    let input = KeyBindingContextPredicate::parse(INPUT_CONTEXT)
        .ok()
        .map(std::rc::Rc::new);
    let mut bindings: Vec<KeyBinding> = Vec::new();
    for k in &keys {
        let mut contexts = vec![None];
        if shortcut::TEXT_FIELD_KEYS.contains(&k.as_str()) {
            contexts.push(input.clone());
        }
        for context in contexts {
            let action = Box::new(BoundKey { key: k.clone() });
            match KeyBinding::load(k, action, context, false, None, cx) {
                Ok(b) => bindings.push(b),
                Err(e) => eprintln!("babysit-app: cannot bind `{k}`: {e}"),
            }
        }
    }
    cx.bind_keys(bindings);
    cx.default_global::<BoundKeys>().0.extend(keys);
}

/// The key `layout` or a command binds to an action `matches` takes (a button's
/// `shortcut`, else a command's), in canonical form: a menu item
/// runs that key, so the menu shows it and it does what the key does.
fn action_key(layout: &Node, matches: &dyn Fn(&ActionSpec) -> bool) -> Option<String> {
    let takes = |a: &ActionProp| a.spec().is_some_and(matches);
    fn walk(n: &Node, f: &dyn Fn(&ActionProp) -> bool) -> Option<String> {
        if let NodeKind::Button(p) = &n.kind
            && f(&p.action)
            && let Some(k) = &p.shortcut
        {
            return Some(k.clone());
        }
        n.children.iter().find_map(|c| walk(c, f))
    }
    walk(layout, &takes)
        .or_else(|| {
            let commands = script::current().commands();
            let command = commands.iter().find(|c| takes(&c.run))?;
            command.keys.first().cloned()
        })
        .and_then(|k| shortcut::parse(&k).ok())
}

/// The key of `begin_new_session` (without a host), if `layout` or a command
/// binds one: File > New Session runs that key, and shows it.
pub(super) fn new_session_key(layout: &Node) -> Option<String> {
    action_key(layout, &|a| {
        matches!(a, ActionSpec::BeginNewSession { host: None })
    })
}

/// The items of the commands in `menu`. One with a key runs that key, so
/// the menu shows it.
fn command_items(menu: &str, checked: &[String]) -> Vec<MenuItem> {
    let commands = script::current().commands();
    let mut out = Vec::new();
    for c in commands.iter().filter(|c| c.menu() == Some(menu)) {
        let title = c.title.clone().unwrap_or_else(|| c.id.clone());
        if c.line_above && !out.is_empty() {
            out.push(MenuItem::separator());
        }
        let item = match c.keys.first() {
            Some(key) => MenuItem::action(title, BoundKey { key: key.clone() }),
            None => MenuItem::action(title, RunCommand { id: c.id.clone() }),
        };
        out.push(item.checked(checked.contains(&c.id)));
    }
    out
}

/// The update offered, as the app menu shows it.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum UpdateMenu {
    /// No item.
    #[default]
    None,
    /// Restart to Update (`X.Y.Z`)…
    Ready(String),
    /// Installing Update…, disabled.
    Installing,
}

/// What the app menu's update items show (set by the window, see
/// `WindowView::app_menu_state`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppMenuState {
    pub update: UpdateMenu,
    /// Check for Updates… can run: the app runs from a release app bundle.
    pub can_check: bool,
    /// A check asked for with Check for Updates… is running.
    pub checking: bool,
    /// The ids of the commands with a check mark.
    pub checked: Vec<String>,
}

impl Global for AppMenuState {}

/// Sets the menus again when `state` differs from the one they show.
pub(super) fn set_app_menu_state(state: AppMenuState, layout: &Node, cx: &mut App) {
    if cx.try_global::<AppMenuState>() == Some(&state) {
        return;
    }
    cx.set_global(state);
    set_menus(layout, cx);
}

/// The app's menus. File > New Session runs the UI's key for
/// `begin_new_session` (and shows it) when it binds one. Binds the
/// commands' keys first: macOS reads an item's key from the keymap when
/// the menus are set.
///
/// The babysit menu has Check for Updates… (always there; disabled while a
/// check runs or an update installs, and in builds that are not a release
/// app bundle) and, while an update is offered, Restart to Update
/// (X.Y.Z)… (Installing Update…, disabled, while it installs). The
/// window's [`AppMenuState`] says which. Then Settings… (⌘,), which runs
/// `show_settings`, and Quit. An item is enabled only while
/// the window handles its action too (macOS asks GPUI on opening a menu).
pub fn set_menus(layout: &Node, cx: &mut App) {
    let checked = cx
        .try_global::<AppMenuState>()
        .map(|s| s.checked.clone())
        .unwrap_or_default();
    bind_layout_keys(layout, cx);
    let new_session = match new_session_key(layout) {
        Some(key) => MenuItem::action("New Session", BoundKey { key }),
        None => MenuItem::action("New Session", NewSessionSheet),
    };
    let state = cx.try_global::<AppMenuState>().cloned().unwrap_or_default();
    let mut app_items = vec![
        MenuItem::action("Check for Updates…", CheckForUpdates)
            .disabled(!state.can_check || state.checking || state.update == UpdateMenu::Installing),
    ];
    match &state.update {
        UpdateMenu::None => {}
        UpdateMenu::Ready(version) => app_items.push(MenuItem::action(
            format!("Restart to Update ({version})…"),
            RestartToUpdate,
        )),
        UpdateMenu::Installing => {
            app_items.push(MenuItem::action("Installing Update…", RestartToUpdate).disabled(true))
        }
    }
    app_items.extend([
        MenuItem::separator(),
        MenuItem::action("Settings…", OpenSettings),
        MenuItem::separator(),
        MenuItem::os_submenu("Services", SystemMenuType::Services),
        MenuItem::separator(),
        MenuItem::action("Hide Babysit", HideApp),
        MenuItem::action("Hide Others", HideOtherApps),
        MenuItem::action("Show All", ShowAllApps),
        MenuItem::separator(),
        MenuItem::action("Quit Babysit", Quit),
    ]);
    // Menus of plugins, before Window.
    let commands = script::current().commands();
    let mut names: Vec<&str> = Vec::new();
    for name in commands.iter().filter_map(|c| c.menu()) {
        if !BUILTIN_MENUS.contains(&name) && !names.contains(&name) {
            names.push(name);
        }
    }
    let own: Vec<Menu> = names
        .into_iter()
        .map(|name| Menu {
            name: name.to_owned().into(),
            items: command_items(name, &checked),
            disabled: false,
        })
        .collect();
    let mut menus = vec![
        Menu {
            name: "Babysit".into(),
            items: app_items,
            disabled: false,
        },
        Menu {
            name: "File".into(),
            items: std::iter::once(new_session)
                .chain(command_items("File", &checked))
                .collect(),
            disabled: false,
        },
        Menu {
            name: "Session".into(),
            items: command_items("Session", &checked),
            disabled: false,
        },
        Menu {
            name: "Go".into(),
            items: command_items("Go", &checked),
            disabled: false,
        },
        // The standard Edit items: they act on the focused text field or
        // the selected text, and are enabled only while it handles them.
        // As OS actions, macOS sends them through the responder chain
        // too (assistive tools and the Services menu rely on it).
        Menu {
            name: "Edit".into(),
            items: vec![
                MenuItem::os_action("Undo", Undo, OsAction::Undo),
                MenuItem::os_action("Redo", Redo, OsAction::Redo),
                MenuItem::separator(),
                MenuItem::os_action("Cut", Cut, OsAction::Cut),
                MenuItem::os_action("Copy", CopyText, OsAction::Copy),
                MenuItem::os_action("Paste", Paste, OsAction::Paste),
                MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
            ],
            disabled: false,
        },
        Menu {
            name: "View".into(),
            items: vec![
                MenuItem::action("Make Text Bigger", MakeTextBigger),
                MenuItem::action("Make Text Smaller", MakeTextSmaller),
                MenuItem::action("Make Text Normal Size", MakeTextNormalSize),
            ]
            .into_iter()
            .chain({
                let own = command_items("View", &checked);
                let line = (!own.is_empty()).then(MenuItem::separator);
                line.into_iter().chain(own)
            })
            .collect(),
            disabled: false,
        },
        Menu {
            name: "Window".into(),
            items: vec![
                MenuItem::action("Minimize", Minimize),
                MenuItem::action("Zoom", Zoom),
            ],
            disabled: false,
        },
    ];
    let last = menus.len() - 1;
    menus.splice(last..last, own);
    cx.set_menus(menus);
}

/// The keys a plugin binds, in canonical form (`ui check` rejects
/// invalid ones).
pub(super) fn layout_keys(layout: &Node) -> Vec<String> {
    fn walk(n: &Node, out: &mut Vec<String>) {
        let key = match &n.kind {
            NodeKind::Button(p) => p.shortcut.as_deref(),
            NodeKind::Textarea(p) => {
                out.extend(
                    p.keys
                        .iter()
                        .filter_map(|k| shortcut::parse_focused(&k.key).ok()),
                );
                p.shortcut.as_deref()
            }
            _ => None,
        };
        out.extend(key.and_then(|k| shortcut::parse(k).ok()));
        for c in &n.children {
            walk(c, out);
        }
    }
    let mut out = Vec::new();
    walk(layout, &mut out);
    for c in script::current().commands().iter() {
        out.extend(c.keys.iter().cloned());
    }
    out
}

/// GPUI Kit's key context of text fields.
const INPUT_CONTEXT: &str = "Input";
/// GPUI Kit's key context of a (Markdown) text view.
pub(super) const TEXT_VIEW_CONTEXT: &str = "TextView";
/// GPUI Kit's key context of plain selectable text.
pub(super) const SELECTABLE_TEXT_CONTEXT: &str = "SelectableText";
/// GPUI Kit's key context of a select (its trigger).
const SELECT_CONTEXT: &str = "Select";

/// Key bindings of the window itself (keys a plugin cannot bind:
/// see `babysit_app_core::ui::shortcut::RESERVED`). Call after
/// `gpui_kit::init`: the readline keys here replace GPUI Kit's bindings of
/// the same keys. The UI's keys are bound by each [`WindowView`].
pub fn bind_keys(cx: &mut App) {
    let input = Some(INPUT_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-h", HideApp, None),
        KeyBinding::new("alt-cmd-h", HideOtherApps, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
        KeyBinding::new("ctrl-tab", FocusNext, None),
        KeyBinding::new("ctrl-shift-tab", FocusPrevious, None),
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("escape", Dismiss, None),
        // Return on the window itself (no text field or control has
        // focus, as while a sheet without a text field is shown): the
        // sheet's default button. A focused text field or button takes
        // Return first (deeper key contexts win).
        KeyBinding::new(
            "enter",
            ConfirmSheet,
            Some("BabysitAppWindow && !ContextMenuOpen"),
        ),
        // And on a closed select, as on a Mac dialog's popup button (Space
        // and the arrows open it): bound after GPUI Kit's Return of the
        // select, which opens it, so it is tried first; passed on to it
        // outside a sheet with a default button. An open select's list
        // (a deeper context) takes Return to choose.
        KeyBinding::new("enter", ConfirmSheet, Some(SELECT_CONTEXT)),
        // While a context menu is open the window holds focus (no text
        // field), so these reach it.
        KeyBinding::new("down", MenuDown, Some("ContextMenuOpen")),
        KeyBinding::new("up", MenuUp, Some("ContextMenuOpen")),
        KeyBinding::new("enter", MenuConfirm, Some("ContextMenuOpen")),
        KeyBinding::new("space", MenuConfirm, Some("ContextMenuOpen")),
        KeyBinding::new("cmd-=", MakeTextBigger, None),
        KeyBinding::new("cmd-+", MakeTextBigger, None),
        KeyBinding::new("cmd-shift-=", MakeTextBigger, None),
        KeyBinding::new("cmd--", MakeTextSmaller, None),
        KeyBinding::new("cmd-0", MakeTextNormalSize, None),
        // Readline keys GPUI Kit's text fields lack on macOS (it binds
        // ⌃A/E/B/F/H; ⌃K deletes without keeping the text, so it is
        // replaced to feed ⌃Y).
        KeyBinding::new("ctrl-k", KillToEndOfLine, input),
        KeyBinding::new("ctrl-u", KillToStartOfLine, input),
        KeyBinding::new("ctrl-w", KillWordBackward, input),
        KeyBinding::new("ctrl-y", Yank, input),
        KeyBinding::new("ctrl-d", Delete, input),
        KeyBinding::new("alt-b", MoveToPreviousWord, input),
        KeyBinding::new("alt-f", MoveToNextWord, input),
        // ⌥Return inserts a line break, as ⇧Return does.
        KeyBinding::new(
            "alt-enter",
            Enter {
                secondary: false,
                shift: true,
            },
            input,
        ),
    ]);
}

impl WindowView {
    pub(super) fn on_dismiss(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        if self.context_menu.is_some() {
            self.close_context_menu(cx);
        } else if self.layer_shown() {
            // One without a `dismiss` keeps the key all the same.
            if let Some(dismiss) = layer_dismiss(&self.layout) {
                self.run_action(&dismiss, None, None, window, cx);
            }
        } else if let Some(cancel) = self.header.app.sheet.as_deref().map(|sheet| match sheet {
            "new_session" => EngineAction::CancelNewSession,
            "settings" => EngineAction::HideSettings,
            _ => EngineAction::CancelRename,
        }) {
            // The app's sheet (the engine's): closed there.
            self.send_action(cancel, super::actions::Then::Nothing, cx);
        } else if let Some(dismiss) = sheet_dismiss(&self.layout) {
            // A sheet the data shows: its `dismiss` action closes it.
            self.run_action(&dismiss, None, None, window, cx);
        } else {
            cx.propagate();
        }
    }

    /// Return on the window: presses the default button (`variant:
    /// "default"`, shown and enabled) of the topmost sheet, as a macOS
    /// dialog does, also from a focused closed select. Passed on while
    /// focus is elsewhere (a focused text field or button takes Return
    /// itself), while a menu or a layer is open, or when no sheet or
    /// default button is shown.
    pub(super) fn on_confirm_sheet(
        &mut self,
        _: &ConfirmSheet,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A closed select's trigger: the focused context is the select's
        // own (an open one's list is a context of its own within).
        let on_closed_select = || {
            window
                .context_stack()
                .last()
                .is_some_and(|c| c.contains(SELECT_CONTEXT))
                && self
                    .selects
                    .values()
                    .any(|s| s.read(cx).focus_handle(cx).is_focused(window))
        };
        if self.context_menu.is_some()
            || self.layer_shown()
            || !(self.focus_handle.is_focused(window) || on_closed_select())
        {
            return cx.propagate();
        }
        match self.sheet_default_action(cx) {
            Some(action) => self.run_action(&action, None, None, window, cx),
            None => cx.propagate(),
        }
    }

    /// The action of the topmost shown sheet's first shown, enabled
    /// default button.
    pub(super) fn sheet_default_action(&self, cx: &App) -> Option<ActionProp> {
        let input = self.input_values(cx);
        let scope = Scope::new(&self.data).with_input(&input);
        let mut sheets = Vec::new();
        shown_sheets(&self.layout, &mut sheets);
        let mut shown = Vec::new();
        shown_nodes(sheets.last()?, &mut shown);
        shown.into_iter().find_map(|node| match &node.kind {
            NodeKind::Button(p)
                if p.variant == Some(ButtonVariant::Default) && !p.is_disabled(scope) =>
            {
                Some(p.action.clone())
            }
            _ => None,
        })
    }

    /// A key the UI binds: runs the focused textarea's `keys`
    /// entry (while it is enabled and no menu, layer or sheet is open),
    /// else presses the button, or focuses the textarea, whose `shortcut`
    /// it is while it is shown and enabled, else runs the `shortcuts`
    /// entry's action. An entry runs only while its `when` holds. A sheet
    /// is modal, as on macOS: while one is shown only the nodes of the
    /// topmost take keys and `shortcuts` do not run (⌘. would interrupt the
    /// session behind the Rename sheet, ⌘N drop the rename), and so is a
    /// layer, over the sheets; while a menu is open nothing does. Passed on when nothing
    /// takes it (e.g. to Esc's Dismiss), and a caret key
    /// ([`shortcut::CARET_KEYS`]) while the focused text field has text,
    /// to move its caret.
    pub(super) fn on_bound_key(
        &mut self,
        key: &BoundKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if shortcut::CARET_KEYS.contains(&key.key.as_str())
            && self
                .focused_input(window, cx)
                .is_some_and(|s| !s.read(cx).value().is_empty())
        {
            return cx.propagate();
        }
        if let Some((input, action)) = self.focused_key(&key.key, window, cx) {
            return self.run_action(&action, Some(&input), None, window, cx);
        }
        let input = self.input_values(cx);
        let scope = Scope::new(&self.data).with_input(&input);
        let binds = |k: &Option<String>| {
            k.as_deref()
                .is_some_and(|k| shortcut::parse(k).ok().as_ref() == Some(&key.key))
        };
        let overlay = self.context_menu.is_some() || self.covered();
        let mut sheets = Vec::new();
        shown_sheets(&self.layout, &mut sheets);
        // Over the sheets.
        shown_layers(&self.layout, &mut sheets);
        let mut shown = Vec::new();
        if !overlay {
            // Later ones draw on top of earlier ones.
            let root = sheets.last().copied().unwrap_or(&self.layout);
            shown_nodes(root, &mut shown);
        }
        for node in shown {
            match &node.kind {
                NodeKind::Button(p) if binds(&p.shortcut) && !p.is_disabled(scope) => {
                    let action = p.action.clone();
                    return self.run_action(&action, None, None, window, cx);
                }
                NodeKind::Textarea(p) if binds(&p.shortcut) && !p.is_disabled(scope) => {
                    if let Some(state) = self.inputs.get(&node.id).cloned() {
                        state.update(cx, |s, cx| s.focus(window, cx));
                    }
                    return;
                }
                _ => {}
            }
        }
        if overlay || !sheets.is_empty() {
            return cx.propagate();
        }
        let script = script::current();
        let commands = script.commands();
        // Of two with the same key, the later one goes first.
        let command = commands
            .iter()
            .rev()
            .find(|c| c.keys.contains(&key.key) && script.enabled(c, &self.data));
        match command {
            Some(c) if !self.left_to_window(&c.run) => {
                self.run_action(&c.run, None, None, window, cx)
            }
            _ => cx.propagate(),
        }
    }

    pub(super) fn on_run_command(
        &mut self,
        command: &RunCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // As a key: nothing while a sheet is shown.
        if self.modal_shown(cx) {
            return;
        }
        let script = script::current();
        let commands = script.commands();
        if let Some(c) = commands.iter().find(|c| c.id == command.id)
            && script.enabled(c, &self.data)
            && !self.left_to_window(&c.run)
        {
            self.run_action(&c.run, None, None, window, cx);
        } else if self.pane.is_some() {
            cx.propagate();
        }
    }

    pub(super) fn layer_shown(&self) -> bool {
        let mut layers = Vec::new();
        shown_layers(&self.layout, &mut layers);
        !layers.is_empty()
    }

    /// Whether a menu or a layer is open: over the sheets too.
    pub(super) fn menu_or_layer_shown(&self) -> bool {
        self.context_menu.is_some() || self.layer_shown()
    }

    /// Whether a sheet, a menu or a layer is open: the window
    /// behind takes no keys or menu commands.
    pub(super) fn modal_shown(&self, _cx: &App) -> bool {
        self.menu_or_layer_shown() || self.covered() || sheet_shown(&self.layout)
    }

    /// The focused textarea and the action of its `keys` entry for `key`,
    /// if it takes the key now (see [`Self::on_bound_key`]).
    fn focused_key(&self, key: &str, window: &Window, cx: &App) -> Option<(String, ActionProp)> {
        if self.modal_shown(cx) {
            return None;
        }
        let input = self.input_values(cx);
        let scope = Scope::new(&self.data).with_input(&input);
        let mut shown = Vec::new();
        shown_textareas(&self.layout, &mut shown);
        let (id, props) = shown.into_iter().find(|(id, _)| {
            self.inputs
                .get(id)
                .is_some_and(|s| s.read(cx).focus_handle(cx).is_focused(window))
        })?;
        if props.is_disabled(scope) {
            return None;
        }
        let entry = props.keys.iter().find(|k| {
            shortcut::parse_focused(&k.key).ok().as_deref() == Some(key) && k.is_active(scope)
        })?;
        Some((id, entry.action.clone()))
    }

    pub(super) fn on_text_bigger(
        &mut self,
        _: &MakeTextBigger,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = window;
        self.send_action(
            EngineAction::MakeTextBigger,
            super::actions::Then::Nothing,
            cx,
        );
    }

    pub(super) fn on_text_smaller(
        &mut self,
        _: &MakeTextSmaller,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = window;
        self.send_action(
            EngineAction::MakeTextSmaller,
            super::actions::Then::Nothing,
            cx,
        );
    }

    pub(super) fn on_text_normal(
        &mut self,
        _: &MakeTextNormalSize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = window;
        self.send_action(
            EngineAction::MakeTextNormalSize,
            super::actions::Then::Nothing,
            cx,
        );
    }
}
