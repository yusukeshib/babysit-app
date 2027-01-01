//! The window: a client of the engine. It holds view state only (the
//! layout, input and select states, list states, expanded blocks,
//! resized containers, focus, the new-session and rename sheets, the
//! appearance, the history of sessions shown), keeps a local copy of the engine's data model `$` and its
//! [`SessionHeader`] from its events, and sends it resolved actions.
//!
//! The boundary: the window writes only `$.view` (and `$.input`, which is
//! never stored in `$`), keys the engine never builds; it reads the engine
//! only through the UI's bindings and the typed header, never by
//! fixed paths into `$`.
//!
//! [`WindowView`] is defined here with what ties it together: following
//! the engine's events, composing `$.view`, the window's geometry (resized
//! containers, hover, text size) and rendering. By concern:
//!
//! - [`lists`]: virtual list states kept in line with `$` (snapshots and
//!   patch splices, earlier output prepended), collapsibles and
//!   `on_reach_start`;
//! - [`widgets`]: textarea and select states for the UI's nodes,
//!   their values (`$.input`) and their `submit` / `change` actions;
//! - [`actions`]: running the UI's actions (resolving them, sending
//!   engine actions, carrying out window-only ones) and handling the
//!   answers;
//! - [`overlays`]: the new-session and rename sheets and the context menu;
//! - [`downloads`]: downloading images and files (context menu, drags out
//!   of the window);
//! - [`viewer`]: the images of `image_viewer` nodes, their zoom and pan;
//! - [`keys`]: the app's key bindings and menus, and the keys a plugin
//!   binds;
//! - [`focus`]: keeping keyboard focus on the composer;
//! - [`editing`]: readline keys and dropped files in text fields;
//! - [`update_offer`]: the app update offered in `$.view.update`;
//! - [`toasts`]: the toast stack (`$.view.toasts`): the engine's notices,
//!   the window's own, the update's, their order and timers;
//! - [`stack`]: a compact window's stack navigation (a session opened
//!   from within the one shown slides in, Back slides it out);
//! - [`layout`]: queries over the UI's layout (its widgets, what is
//!   shown, sheets).

mod actions;
mod downloads;
mod drawer;
mod editing;
mod focus;
mod keys;
pub(crate) mod layout;
mod lists;
mod overlays;
mod panes;
mod stack;
mod toasts;
mod update_offer;
pub(crate) mod viewer;
mod widgets;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;

use babysit_app_core::engine::{
    Action as EngineAction, EngineHandle, Event, Op, Report, SessionHeader, patch,
};
use babysit_app_core::transport::SessionRef;
use babysit_app_core::ui::data::{
    AppSettings, NoticeKind, PluginsData, ToastLevel, UiData, ViewData, ViewNotice,
};
use babysit_app_core::ui::script;
use babysit_app_core::ui::script::Problem;
use babysit_app_core::ui::{ActionProp, ActionSpec, DataUses, Node, Resizable, ResizeEdge};
use futures::StreamExt as _;
use gpui_kit::component::input::{Enter, TextareaState};
use gpui_kit::*;
use serde_json::{Value, json};
use std::time::Instant;

use crate::interpret::{Env, render_node};
use crate::menu::{self, ContextMenuState};
use crate::style::{self, Accent, Palette, TextScale, TextSize, ui_font};
use crate::window_state;

use drawer::Drawer;
use gpui_kit::prelude::FluentBuilder as _;
use keys::{
    FocusNext, FocusPrevious, HideApp, HideOtherApps, MenuConfirm, MenuDown, MenuUp, Minimize,
    NewSessionSheet, OpenSettings, RestartToUpdate, ShowAllApps, ToggleFullScreen, Zoom,
    bind_layout_keys,
};
use lists::ListEntry;
use stack::{Move, Page, Stack};
use toasts::{Source, Toasts};
use update_offer::Updates;
use viewer::Viewer;

pub use downloads::Download;
#[cfg_attr(not(target_os = "ios"), allow(unused_imports))]
pub(crate) use drawer::ListSwipe;
pub use keys::{CheckForUpdates, Quit, bind_keys, set_menus};
pub use layout::empty_window;
use widgets::ItemInput;
pub use widgets::OptionSelect;

/// The view that fills the window: renders the UI against `$`.
pub struct WindowView {
    /// What the window shows: `App`, drawn again when what it read changes
    /// (see `refresh_layout`).
    layout: Rc<Node>,
    ui_errors: Vec<Problem>,
    /// The plugins there are.
    ui_plugins: PluginsData,
    /// No plugin runs until Settings closes (`mend_plugins`).
    plugins_paused: bool,
    /// Settings opens once none runs.
    show_plugins: bool,
    /// `None` in `ui render`: data is set directly.
    engine: Option<EngineHandle>,
    window_handle: AnyWindowHandle,
    /// The engine's data model plus the window's `$.view` (which the
    /// engine never builds).
    data: Rc<Value>,
    /// The engine's header of the revision `data` shows.
    header: SessionHeader,
    /// The engine revision `data` shows.
    rev: u64,
    /// Reapply widget values once this revision is shown.
    reapply_at: Option<u64>,
    /// The toasts (`$.view.toasts`): the window's own notices (an action
    /// it could not resolve, an upload or download, the engine stopped),
    /// their order and timers.
    toasts: Toasts,
    /// Engine notices pushed out of the stack, to dismiss in the engine.
    dropped_notices: Vec<u64>,
    /// The timer that hides the next info toast, and when it fires.
    toast_timer: Option<(Instant, Task<()>)>,
    /// The clock toasts are timed by (the executor's: simulated in tests).
    clock: BackgroundExecutor,
    /// The clock of the `busy` icons drawn, and their next redraw.
    busy: Rc<crate::busy::Ticker>,
    /// The engine's event stream ended (said in a toast).
    engine_stopped: bool,
    /// Counts subscriptions to the engine's events (see `follow_events`).
    events_generation: u64,
    inputs: Rc<HashMap<String, Entity<TextareaState>>>,
    /// The text fields of textareas in list items, one per list item,
    /// by element id.
    item_inputs: HashMap<String, ItemInput>,
    selects: Rc<HashMap<String, Entity<OptionSelect>>>,
    select_options: HashMap<String, Vec<widgets::SelectOption>>,
    /// The ids of the `searchable` selects, as their states were made.
    searchable_selects: std::collections::HashSet<String>,
    /// The subscriptions to the events of `inputs` and `selects`, by node
    /// id: dropped with their state.
    widget_subscriptions: HashMap<String, Subscription>,
    lists: HashMap<String, ListEntry>,
    /// Collapsibles the user toggled (element id → open), for the open
    /// session.
    expanded: Rc<HashMap<SharedString, bool>>,
    focus_pending: bool,
    /// The composer's text not sent yet of each session left for another
    /// (none: empty), given back when the session is shown again. View
    /// state: kept while the app runs.
    drafts: HashMap<SessionRef, String>,
    /// A sheet without a text field was shown at the last focus check
    /// (see `keep_composer_focus`): when it closes, focus leaves the
    /// controls it had.
    keyless_sheet_shown: bool,
    title: String,
    /// The title the system's window has.
    title_shown: String,
    /// A sheet was asked to open (again): once the data is of this
    /// revision, its field and selects start again, even if it was open.
    sheet_opened_at: Option<u64>,
    /// An update toast was pushed out of the stack: closed in the engine
    /// at the next render.
    dropped_update: bool,
    /// The font families there are to choose from, listed when the
    /// Settings sheet opens (`None` before they are first listed), and
    /// reported to the engine.
    font_families: Option<Rc<Vec<String>>>,
    /// The settings (`$.app.settings`) the style globals follow now.
    applied: Option<AppSettings>,
    /// On a touch screen (the iOS app): `$.view.touch`.
    touch: bool,
    /// Touch and narrower than [`COMPACT_WIDTH`]: the session fills the
    /// window and the list is a drawer (`$.view.compact`), measured at each
    /// frame.
    compact: bool,
    /// How wide the session column (node `main`) is drawn, in real points
    /// (see [`Self::text_width`]).
    main_width: Option<f32>,
    /// In a compact window, the session list drawer over the session
    /// (`show_list`, Back or the leading edge swipe without a parent opens it; opening a session
    /// or a swipe to the left on it closes it).
    drawer: Drawer,
    /// In a compact window, the push or pop expected or sliding.
    stack: Stack,
    /// The sheets shown at the last check (see `focus_shown_sheets`).
    shown_sheets: Vec<String>,
    /// The updates of a release app bundle (the offer and the check are
    /// the engine's, `$.app.update` and `$.app.update_check`).
    updates: Option<Updates>,
    /// The pressable under the pointer.
    hovered: Option<SharedString>,
    /// Widths the user gave `resizable` containers, by node id (clamped to
    /// each node's limits when rendered).
    widths: Rc<HashMap<String, f32>>,
    /// The edge drag in progress.
    resizing: Option<Resize>,
    /// A press on a downloadable item that may become a drag out of the
    /// window.
    pending_drag: Option<downloads::PendingDrag>,
    /// What a click asked to download and open (tests do neither).
    #[cfg(test)]
    opened: Vec<Download>,
    /// Tests: actions sent the engine has not answered yet, and the
    /// revision of its latest answer.
    #[cfg(test)]
    in_flight: (usize, u64),
    /// Tests: the engine's platform (to give it an update thread).
    #[cfg(test)]
    test_platform: Option<std::sync::Arc<crate::platform::AppPlatform>>,
    /// The states of the layout's `image_viewer` nodes, by node id.
    viewers: HashMap<String, Viewer>,
    /// What had focus when a `layer` was shown, which gets it back.
    layer_return: Option<FocusHandle>,
    /// A row's context menu, while it is open.
    context_menu: Option<ContextMenuState>,
    /// The text ⌃K, ⌃U and ⌃W cut last, for ⌃Y.
    kill_buffer: String,
    /// Textareas whose prompt (`send_prompt`) the engine has not answered
    /// yet: they send nothing more until it has.
    prompts_in_flight: HashSet<String>,
    /// `window.json`, where the bounds and `widths` are saved (`None` in
    /// `ui render` and tests).
    window_state: Option<PathBuf>,
    /// Bounds a move or resize gave that are not saved yet, and the timer
    /// that saves them (see [`Self::window_bounds_changed`]).
    unsaved_bounds: Option<WindowBounds>,
    bounds_save: Option<Task<()>>,
    accent: Accent,
    /// Reads the system's accent color ([`Accent::from_system`]; tests
    /// give their own).
    read_accent: fn() -> Accent,
    /// The accent color being read again, while it is.
    accent_read: Option<Task<()>>,
    focus_handle: FocusHandle,
    /// Records what is drawn, only in a frame drawn for the control
    /// socket's `view` or `screenshot` (see [`crate::inspect`]).
    recording: Option<Rc<crate::inspect::Recorder>>,
    _events: Option<Task<()>>,
    /// Set in the view of a `session_view` node: the session it shows
    /// and what it draws (see [`panes`]).
    pane: Option<panes::Pane>,
    /// The views of the layout's `session_view` nodes, by node id.
    panes: Rc<HashMap<String, Entity<WindowView>>>,
    /// What the plugins last said of the sessions of the list.
    list_rules: Option<Rc<babysit_app_core::sessions::ListRules>>,
    /// The groups of sessions they last named.
    session_groups: Rc<Vec<babysit_app_core::sessions::ListGroup>>,
    /// How `$.all_sessions` changed since the plugins last judged it.
    row_changes: script::RowChanges,
    /// The optional fields of `$` the engine was told this window reads.
    uses: DataUses,
    /// Runs the timers of `ui.every`.
    script_timers: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// A touch window narrower than this shows the list and the session one
/// at a time (an iPhone, an iPad in a narrow split view).
const COMPACT_WIDTH: f32 = 700.;
/// Below this width, at the default text size, the session column is narrow
/// (`$.view.narrow`).
const NARROW_WIDTH: f32 = 600.;

/// How long the window's bounds stay unchanged before they are saved.
const SAVE_BOUNDS_AFTER: std::time::Duration = std::time::Duration::from_millis(500);

/// A drag on the edge of a `resizable` container.
struct Resize {
    /// Its node id.
    id: String,
    /// Where the pointer went down, in window coordinates.
    down_x: Pixels,
    /// Its width then.
    start: f32,
    /// The width changed: save it when the drag ends.
    changed: bool,
}

impl WindowView {
    /// A window on `engine`.
    pub fn new(engine: Option<EngineHandle>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(engine, None, window, cx)
    }

    /// The window's view, or that of a `session_view` node (`pane`).
    fn build(
        engine: Option<EngineHandle>,
        pane: Option<panes::Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let in_pane = pane.is_some();
        // Read here, once, so the first frame has the right accent; later
        // reads are off the UI thread (see `refresh_accent`).
        let accent = Accent::from_system();
        style::load_fonts(cx);
        style::apply_appearance(accent, window, cx);
        let appearance = cx.observe_window_appearance(window, |v: &mut Self, window, cx| {
            style::apply_appearance(v.accent, window, cx);
            v.refresh_accent(window, cx);
            cx.notify();
        });
        let activation = cx.observe_window_activation(window, |v: &mut Self, window, cx| {
            if window.is_window_active() {
                if let Some(u) = &v.updates {
                    u.checker.activated();
                }
                v.refresh_accent(window, cx);
            }
            cx.notify();
        });
        let mut view = Self {
            layout: layout::empty_window(),
            ui_errors: Vec::new(),
            ui_plugins: PluginsData::default(),
            plugins_paused: false,
            show_plugins: false,
            engine: engine.clone(),
            window_handle: window.window_handle(),
            data: Rc::new(json!({})),
            header: SessionHeader::default(),
            rev: 0,
            reapply_at: None,
            toasts: Toasts::default(),
            dropped_notices: Vec::new(),
            toast_timer: None,
            clock: cx.background_executor().clone(),
            busy: Rc::new(crate::busy::Ticker::new(
                cx.entity().downgrade(),
                cx.background_executor().now(),
            )),
            engine_stopped: false,
            events_generation: 0,
            inputs: Rc::new(HashMap::new()),
            item_inputs: HashMap::new(),
            selects: Rc::new(HashMap::new()),
            select_options: HashMap::new(),
            searchable_selects: Default::default(),
            widget_subscriptions: HashMap::new(),
            lists: HashMap::new(),
            expanded: Rc::new(HashMap::new()),
            focus_pending: !in_pane,
            drafts: HashMap::new(),
            keyless_sheet_shown: false,
            title: String::new(),
            title_shown: String::new(),
            sheet_opened_at: None,
            dropped_update: false,
            font_families: None,
            applied: None,
            touch: cfg!(target_os = "ios"),
            compact: false,
            main_width: None,
            drawer: Drawer::default(),
            stack: Stack::default(),
            shown_sheets: Vec::new(),
            updates: None,
            hovered: None,
            widths: Rc::new(HashMap::new()),
            resizing: None,
            pending_drag: None,
            #[cfg(test)]
            opened: Vec::new(),
            #[cfg(test)]
            in_flight: (0, 0),
            #[cfg(test)]
            test_platform: None,
            viewers: HashMap::new(),
            layer_return: None,
            context_menu: None,
            kill_buffer: String::new(),
            prompts_in_flight: HashSet::new(),
            window_state: None,
            unsaved_bounds: None,
            bounds_save: None,
            accent,
            read_accent: Accent::from_system,
            accent_read: None,
            focus_handle: cx.focus_handle(),
            recording: None,
            _events: None,
            script_timers: None,
            list_rules: None,
            session_groups: Rc::default(),
            row_changes: script::RowChanges::Any,
            uses: uses_of(&script::current()),
            pane,
            panes: Rc::default(),
            _subscriptions: vec![appearance, activation],
        };
        if in_pane {
            // Its data comes once its session is connected.
            view.compose();
            view.refresh_layout(window, cx);
            return view;
        }
        // Bounds a move left unsaved are written when the app quits or the
        // window closes (which drops the view). Quitting also has the
        // engine write its store now (GPUI waits a moment for it); a
        // closed window drops the engine, which writes it as it stops.
        cx.on_app_quit(|v: &mut Self, _| {
            v.flush_window_state();
            let engine = v.engine.clone();
            async move {
                let flush = babysit_app_core::engine::Action::Flush;
                if let Some(engine) = engine
                    && let Err(e) = engine.action(flush).await
                {
                    eprintln!("babysit-app: the store was not written: {e}");
                }
            }
        })
        .detach();
        view.start_script_timers(window, cx);
        cx.on_release(|v: &mut Self, _| v.flush_window_state())
            .detach();
        bind_layout_keys(&view.layout, cx);
        if let Some(engine) = engine {
            // Before subscribing: the snapshot has only the fields in use.
            engine.set_uses(view.uses);
            let mut rx = engine.window_events(None);
            // The snapshot comes at once. Data first: textareas take their
            // initial `value` from it.
            match futures::executor::block_on(rx.next()) {
                Some(Event::Snapshot {
                    rev, data, header, ..
                }) => {
                    view.set_engine_data(rev, data, header);
                    // The settings, before the first render.
                    view.apply_settings(None, cx);
                    // What changes from here on is the watches'.
                    view.tick_script(window, cx);
                }
                _ => view.engine_stopped = true,
            }
            view.follow_events(rx, window, cx);
        }
        view.compose();
        view.refresh_layout(window, cx);
        // Also when it is the same as without data.
        view.sync_widgets(window, cx);
        view.sync_all_lists();
        view.sync_item_inputs();
        view
    }

    #[cfg(test)]
    pub fn data(&self) -> &Value {
        &self.data
    }

    /// The toast of the newest of the window's own notices.
    #[cfg(test)]
    pub fn newest_local_toast(&self) -> Option<babysit_app_core::ui::data::ToastData> {
        let toast = self.toasts.newest_local()?.toast("window");
        let said = script::current().toast_text(&toast.notice, &self.data);
        Some(match said {
            Some((title, detail)) => toast.say(title, detail),
            None => toast,
        })
    }

    /// A redraw for the `busy` icons drawn is asked for.
    #[cfg(test)]
    pub fn busy_redraw_waiting(&self) -> bool {
        self.busy.waiting()
    }

    #[cfg(test)]
    pub fn list_item_count(&self, id: &str) -> usize {
        self.lists[id].state.item_count()
    }

    /// Applies the events of `rx` as they come. When the stream ends (the
    /// engine stopped), says so.
    fn follow_events(
        &mut self,
        mut rx: babysit_app_core::engine::WindowEvents,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A later subscription replaces this one: its task stops applying
        // events even before it is dropped.
        self.events_generation += 1;
        let generation = self.events_generation;
        self._events = Some(cx.spawn_in(window, async move |this, cx| {
            while let Some(e) = rx.next().await {
                // Apply everything available as one batch.
                let mut batch = vec![e];
                while let Some(e) = rx.try_next() {
                    batch.push(e);
                }
                let current = this.update_in(cx, |v, window, cx| {
                    let current = v.events_generation == generation;
                    if current {
                        v.apply_events(batch, window, cx);
                    }
                    current
                });
                if !matches!(current, Ok(true)) {
                    return;
                }
            }
            let _ = this.update(cx, |v, cx| {
                if v.events_generation == generation {
                    v.set_engine_stopped(cx);
                }
            });
        }));
    }

    /// Subscribes again: the engine sends a fresh snapshot (after a patch
    /// that did not apply, the local copy of `$` differs from the
    /// engine's).
    fn resubscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(engine) = &self.engine else { return };
        let rx = engine.window_events(self.pane.as_ref().map(|p| p.session.clone()));
        // Replaces (and so ends) the task that follows the old stream.
        self.follow_events(rx, window, cx);
    }

    fn set_engine_stopped(&mut self, cx: &mut Context<Self>) {
        if !std::mem::replace(&mut self.engine_stopped, true) {
            let stopped = ViewNotice::of(NoticeKind::EngineStopped, ToastLevel::Error);
            self.toasts.push(stopped);
        }
        self.compose();
        cx.notify();
    }

    /// Shows a data model without an engine (`ui render`), with the
    /// engine's `header` of it (its notices show as toasts).
    pub fn show_data(
        &mut self,
        data: Value,
        header: SessionHeader,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_engine_data(0, data, header);
        self.compose();
        self.refresh_layout(window, cx);
        self.sync_all_lists();
        self.sync_item_inputs();
        cx.notify();
    }

    /// Draws with the plugins installed now ([`script::install`]). Widget
    /// state is kept by node id.
    pub fn plugins_changed(
        &mut self,
        errors: Vec<Problem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ui_errors = errors;
        // The plugins' colors.
        style::apply_appearance(self.accent, window, cx);
        self.compose();
        self.refresh_layout(window, cx);
        for pane in self.panes.values() {
            pane.update(cx, |v, cx| v.plugins_changed(Vec::new(), window, cx));
        }
        if self.pane.is_none() {
            cx.set_global(self.app_menu_state());
            set_menus(&self.layout, cx);
            self.start_script_timers(window, cx);
            // What changes from here on is the new watches'.
            self.tick_script(window, cx);
        }
        self.sync_all_lists();
        self.sync_item_inputs();
        cx.notify();
    }

    /// The names of the plugins turned off here, once the engine said.
    pub fn plugins_off(&self) -> Option<Vec<String>> {
        let settings = self.data["app"]["settings"].as_object()?;
        let names = settings.get("plugins_off").and_then(Value::as_array);
        let names = names.into_iter().flatten().filter_map(Value::as_str);
        Some(names.map(str::to_owned).collect())
    }

    pub fn plugins_paused(&self) -> bool {
        self.plugins_paused
    }

    /// Opens Settings when [`Self::mend_plugins`] asked for it: the plugins
    /// are stopped now.
    pub fn show_plugins(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.show_plugins) {
            let show = ActionProp::Valid(ActionSpec::ShowSettings {});
            self.run_action(&show, None, None, window, cx);
        }
    }

    /// The plugins there are, shown with the next [`Self::plugins_changed`]
    /// or [`Self::set_ui_errors`].
    pub fn set_ui_plugins(&mut self, plugins: PluginsData) {
        self.ui_plugins = plugins;
    }

    /// Shows what is wrong with the plugins now.
    pub fn set_ui_errors(&mut self, errors: Vec<Problem>, cx: &mut Context<Self>) {
        self.ui_errors = errors;
        self.compose();
        cx.notify();
    }

    fn set_engine_data(&mut self, rev: u64, data: Value, header: SessionHeader) {
        self.rev = rev;
        self.header = header;
        self.data = Rc::new(data);
        self.row_changes = script::RowChanges::Any;
    }

    /// The open session (from the engine's header).
    fn current_session(&self) -> Option<SessionRef> {
        self.header.session.clone()
    }

    /// Another session is shown: the composer's text stays with the
    /// session left (`from`), and the one `to` had when it was left comes
    /// back (empty when none).
    fn swap_draft(
        &mut self,
        from: Option<&SessionRef>,
        to: Option<&SessionRef>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(composer) = self.composer_state() else {
            return;
        };
        let text = composer.read(cx).value().to_string();
        if let Some(from) = from {
            if text.is_empty() {
                self.drafts.remove(from);
            } else {
                self.drafts.insert(from.clone(), text.clone());
            }
        }
        let draft = to.and_then(|s| self.drafts.remove(s)).unwrap_or_default();
        if draft != text {
            composer.update(cx, |s, cx| s.set_value(draft, window, cx));
        }
    }

    /// Applies engine events to the data and the list states.
    fn apply_events(&mut self, events: Vec<Event>, window: &mut Window, cx: &mut Context<Self>) {
        let session_before = self.current_session();
        let app_before = self.header.app.clone();
        // A push or pop to the session these events show slides from the
        // page shown now: keep what it shows.
        let coming = events.last().and_then(|e| {
            let (Event::Snapshot { header, .. } | Event::Patch { header, .. }) = e;
            self.coming_move(header.session.clone().as_ref())
        });
        let page_before = coming.map(|_| (self.data.clone(), self.expanded.clone()));
        let mut full = false;
        let mut diverged = false;
        let mut ops: Vec<Op> = Vec::new();
        for e in events {
            match e {
                Event::Snapshot {
                    rev, data, header, ..
                } => {
                    self.set_engine_data(rev, data, header);
                    full = true;
                    ops.clear();
                }
                Event::Patch {
                    rev,
                    ops: patch_ops,
                    header,
                    ..
                } => {
                    self.header = header;
                    for op in &patch_ops {
                        self.row_changes.note(op);
                    }
                    let data = self.data_mut();
                    for op in &patch_ops {
                        if let Err(e) = patch::apply(data, op) {
                            eprintln!("babysit-app: bad patch: {e}; subscribing again");
                            full = true;
                            diverged = true;
                        }
                    }
                    self.rev = rev;
                    ops.extend(patch_ops);
                }
            }
        }
        // Another session: its own collapsibles and focus, and a visit.
        let session = self.current_session();
        if session != session_before {
            if let (Some(kind), Some((data, expanded))) = (coming, page_before) {
                let lists = self.frozen_lists();
                let from = Page {
                    data,
                    lists,
                    expanded,
                };
                self.start_slide(kind, session_before.as_ref(), from, cx);
            }
            // A session opened from the list slides in over it.
            self.session_shown(cx);
            self.expanded = Rc::new(HashMap::new());
            self.focus_pending = self.pane.is_none();
            self.swap_draft(session_before.as_ref(), session.as_ref(), window, cx);
        }
        self.compose();
        self.refresh_layout(window, cx);
        self.sync_lists(&ops, full, session != session_before);
        self.sync_item_inputs();
        if diverged {
            self.resubscribe(window, cx);
        }
        if self.reapply_at.is_some_and(|r| self.rev >= r) {
            self.reapply_at = None;
            self.reapply_widget_values(window, cx);
        }
        if self.pane.is_none() {
            // What the script does with the change shows with it: a sheet
            // it opens takes focus now.
            if self.tick_script(window, cx) {
                self.refresh_layout(window, cx);
            }
            self.app_changed(window, cx);
        } else if self.header.app.settings != app_before.settings {
            self.remeasure_lists();
        }
        cx.notify();
    }

    /// After the engine's data changed: the style follows the settings, a
    /// sheet shown takes focus and one closed gives it up, and the app menu
    /// follows the update.
    fn app_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_settings(Some(window), cx);
        if self.sheet_opened_at.is_some_and(|r| self.rev >= r) {
            self.sheet_opened_at = None;
            self.sheet_opened(window, cx);
        } else {
            self.focus_shown_sheets(window, cx);
        }
        self.update_changed(cx);
    }

    /// A sheet opened (again), the engine's answer of `rev` says: once the
    /// data shows it, it starts again (its field, its selects).
    pub(super) fn sheet_answered(&mut self, rev: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.rev >= rev {
            self.sheet_opened(window, cx);
        } else {
            self.sheet_opened_at = Some(rev);
        }
    }

    fn sheet_opened(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shown_sheets.clear();
        self.focus_shown_sheets(window, cx);
        cx.notify();
    }

    /// Puts the window's keys into the data: `$.view` (its sheets, toasts,
    /// update, plugin status and navigation). Nothing else of `$` is
    /// written. Toasts pushed out of the stack are closed here (an engine
    /// notice is dismissed at the next render, see [`Self::settle_toasts`]).
    fn compose(&mut self) {
        let in_pane = self.pane.is_some();
        let app = &self.header.app;
        let extra: Vec<_> = app
            .update
            .iter()
            .filter(|u| !in_pane && u.shows_toast())
            .map(|u| u.toast_data())
            .chain(
                app.update_check
                    .iter()
                    .filter(|_| !in_pane)
                    .map(|c| c.toast()),
            )
            .collect();
        let arranged = self
            .toasts
            // Those of the engine are the window's to show.
            .arrange(
                if in_pane { &[] } else { &self.header.notices },
                extra,
                self.clock.now(),
            );
        for source in arranged.dropped {
            match source {
                Source::Engine(id) => self.dropped_notices.push(id),
                // Pushed out of the stack: closed as `dismiss_update`
                // closes it (at the next render, see `settle_toasts`).
                Source::Update | Source::UpdateCheck => self.dropped_update = true,
                Source::Local(_) => {}
            }
        }
        // In the UI's words; in plain ones when it has none (see
        // `Notice::plain`): no notice is lost.
        let script = script::current();
        let said =
            arranged
                .shown
                .into_iter()
                .map(|t| match script.toast_text(&t.notice, &self.data) {
                    Some((title, detail)) => t.say(title, detail),
                    None => t,
                });
        let width = self.text_width();
        let view = ViewData {
            toasts: said.collect(),
            ui: UiData::new(self.ui_errors.clone(), self.ui_plugins.clone()),
            touch: self.touch,
            compact: self.compact,
            narrow: width.is_some_and(|w| w < NARROW_WIDTH),
            width,
            // A compact window shows the list only in its drawer.
            hide_list: self.compact,
        };
        self.data_mut()["view"] = serde_json::to_value(view).expect("`$.view` serializes");
        self.title =
            script
                .window_title(&self.data)
                .unwrap_or_else(|| match self.current_session() {
                    Some(s) => format!("Babysit — {} on {}", s.id, s.host),
                    None => "Babysit".to_owned(),
                });
    }

    /// The data, to change in place: the script's hold on it would make
    /// this a copy of all of it.
    fn data_mut(&mut self) -> &mut Value {
        script::current().release_data();
        Rc::make_mut(&mut self.data)
    }

    /// Tells the engine what the plugins say of the sessions of the list,
    /// and whether they need every session, when that changed.
    fn judge_sessions(&mut self) {
        let script = script::current();
        if self.pane.is_none() {
            self.send_groups(&script);
        }
        let Some(engine) = self.engine.as_ref().filter(|_| self.pane.is_none()) else {
            return;
        };
        let uses = DataUses {
            ended_sessions: script.needs_ended_sessions(&self.data),
            ..uses_of(&script)
        };
        if uses != self.uses {
            self.uses = uses;
            engine.set_uses(uses);
        }
        // Asked for, and not here yet: nothing can be said of them.
        if script.judges() && self.data["all_sessions"].is_null() {
            return;
        }
        let rules = script.judge(&self.data, self.row_changes.take());
        let same = match (&rules, &self.list_rules) {
            (Some(a), Some(b)) => Rc::ptr_eq(a, b) || a == b,
            (a, b) => a.is_none() && b.is_none(),
        };
        if !same {
            self.list_rules.clone_from(&rules);
            let rules = rules.map(|r| (*r).clone());
            drop(engine.action(babysit_app_core::engine::Action::SetListRules { rules }));
        }
    }

    /// Tells the engine which groups of sessions the plugins name, when that
    /// changed.
    fn send_groups(&mut self, script: &script::Script) {
        let Some(engine) = &self.engine else {
            return;
        };
        let groups = script.session_groups(&self.data);
        if !Rc::ptr_eq(&groups, &self.session_groups) && groups != self.session_groups {
            let groups = (*groups).clone();
            drop(engine.action(babysit_app_core::engine::Action::SetSessionGroups { groups }));
        }
        self.session_groups = groups;
    }

    /// Draws `App` with the data and the text fields as they are; when it
    /// changed, makes the states its new nodes need. A new field's value
    /// can change it again.
    fn refresh_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let start = std::time::Instant::now();
        self.draw_layout(window, cx);
        crate::interpret::time("layout", start.elapsed());
    }

    fn draw_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.judge_sessions();
        for _ in 0..3 {
            let input = Rc::new(self.input_values(cx));
            let (component, key, props) = self.root();
            match layout::draw_component(&component, &key, &props, &self.data, &input) {
                Some(drawn) if !Rc::ptr_eq(&drawn, &self.layout) && drawn != self.layout => {
                    self.layout = drawn
                }
                _ => return,
            }
            bind_layout_keys(&self.layout, cx);
            self.sync_widgets(window, cx);
            self.sync_selects(window, cx);
            self.sync_panes(window, cx);
            self.sync_viewers(window, cx);
        }
    }

    /// After a change of the toasts: dismisses the engine notices pushed
    /// out of the stack, and sets the timer for the next info toast to go.
    fn settle_toasts(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.dropped_update) {
            self.dismiss_update();
        }
        for id in std::mem::take(&mut self.dropped_notices) {
            if let Some(engine) = &self.engine {
                drop(engine.action(babysit_app_core::engine::Action::DismissNotice { id }));
            }
        }
        let now = self.clock.now();
        let next = self.toasts.next_expiry(now);
        if self.toast_timer.as_ref().map(|(at, _)| *at) == next {
            return;
        }
        self.toast_timer = next.map(|at| {
            let task = cx.spawn(async move |this, cx| {
                let clock = cx.background_executor().clone();
                clock.timer(at.saturating_duration_since(clock.now())).await;
                let _ = this.update(cx, |v, cx| {
                    v.toast_timer = None;
                    v.toasts_expired(cx);
                });
            });
            (at, task)
        });
    }

    /// Closes the info toasts whose time ran out.
    fn toasts_expired(&mut self, cx: &mut Context<Self>) {
        for key in self.toasts.expired(self.clock.now()) {
            self.close_toast(&key, cx);
        }
        self.compose();
        cx.notify();
    }

    /// The pointer entered or left the toast `key` (its timer pauses).
    pub fn set_toast_hovered(&mut self, key: &str, hovered: bool, cx: &mut Context<Self>) {
        self.toasts.hover(key, hovered, self.clock.now());
        self.toast_timer = None;
        cx.notify();
    }

    /// Closes the toast `key` (`dismiss_toast`, or its time ran out): an
    /// engine notice is dismissed in the engine, a window notice goes, the
    /// update toasts close as `dismiss_update` closes them.
    pub(super) fn close_toast(&mut self, key: &str, cx: &mut Context<Self>) {
        match Source::of(key) {
            Some(Source::Engine(id)) => {
                if let Some(engine) = &self.engine {
                    drop(engine.action(babysit_app_core::engine::Action::DismissNotice { id }));
                }
            }
            Some(Source::Local(id)) => {
                self.toasts.remove_local(id);
            }
            Some(Source::Update | Source::UpdateCheck) => self.dismiss_update(),
            None => {}
        }
        self.compose();
        cx.notify();
    }

    /// Closes the update toast shown (`dismiss_update`) in the engine.
    fn dismiss_update(&self) {
        if let Some(engine) = &self.engine {
            drop(engine.action(EngineAction::DismissUpdate));
        }
    }

    /// A step of the swipe to the right from the leading edge (iOS). In a
    /// compact window the page follows the finger off the list or off the
    /// parent's kept page, and on release slides on to either end; any
    /// other swipe goes back once released
    /// ([`Self::swipe_from_leading_edge`]).
    fn back_gesture(&mut self, phase: BackGesturePhase, progress: f32, cx: &mut Context<Self>) {
        match phase {
            // UIKit asks whether the swipe may begin for any touch at the
            // edge, and ends no swipe that then never began: only a
            // swipe that moves takes the page.
            BackGesturePhase::Started => {}
            BackGesturePhase::Progressed => {
                if self.drawer_drag_allowed(cx) {
                    self.drag_drawer(progress, cx);
                } else if self.stack_drag_allowed(cx) {
                    self.drag_stack(progress, cx);
                }
            }
            BackGesturePhase::Committed => {
                if !self.release_drawer(true, cx) && !self.release_stack(true, cx) {
                    self.swipe_from_leading_edge(cx);
                }
            }
            BackGesturePhase::Cancelled => {
                self.release_drawer(false, cx);
                self.release_stack(false, cx);
            }
        }
    }

    /// A swipe to the right from the leading edge (iOS) released: Back, as
    /// the button does ([`Self::go_back`]) in every window: the parent
    /// session slides in, else a compact window uncovers the list.
    /// In a compact window it does nothing while the list, a layer, a
    /// sheet or a menu is shown.
    pub(crate) fn swipe_from_leading_edge(&mut self, cx: &mut Context<Self>) {
        if !self.compact || (!self.drawer_shown() && !self.modal_shown(cx)) {
            self.go_back(cx);
        }
    }

    /// Back (`go_back`): on the Mac the engine shows the session shown
    /// before, as a browser. On a touch screen it shows the open session's parent
    /// session (the listed session it was started from), and a compact
    /// window slides the page out to the right; without one, a compact
    /// window slides the page off the list under it, a wide one shows the
    /// list beside the session already and does nothing.
    pub(super) fn go_back(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.current_session() else {
            return;
        };
        // On the Mac Back goes through the sessions shown, which the
        // engine keeps (and refuses without one).
        if self.touch && self.header.parent.is_none() {
            if self.compact {
                self.open_drawer(cx);
                self.compose();
                cx.notify();
            }
            return;
        }
        self.arm_move(Move::Pop);
        self.send_action(
            babysit_app_core::engine::Action::GoBack {
                host: open.host,
                id: open.id,
            },
            actions::Then::Nothing,
            cx,
        );
    }

    /// Reads the accent color again and applies it when it changed: the
    /// user can change it in System Settings while the app runs. The read
    /// runs a process (`defaults`), so it is off the UI thread; a newer read
    /// replaces one still running.
    fn refresh_accent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let read = self.read_accent;
        let accent = cx.background_spawn(async move { read() });
        self.accent_read = Some(cx.spawn_in(window, async move |this, cx| {
            let accent = accent.await;
            let _ = this.update_in(cx, |v, window, cx| {
                if accent != v.accent {
                    v.accent = accent;
                    style::apply_appearance(accent, window, cx);
                    cx.notify();
                }
            });
        }));
    }

    /// Restores the widths of `resizable` containers and saves them (with
    /// the window bounds) to `path` from now on.
    pub fn keep_window_state(&mut self, path: PathBuf, widths: HashMap<String, f32>) {
        self.widths = Rc::new(widths);
        self.window_state = Some(path);
    }

    /// Saves the window bounds and container widths now.
    pub fn save_window_state(&mut self, window: &Window) {
        self.bounds_save = None;
        self.unsaved_bounds = None;
        self.write_window_state(window.window_bounds());
    }

    /// The window moved or was resized: its bounds are saved once they
    /// have stayed for [`SAVE_BOUNDS_AFTER`] (a live move or resize reports
    /// every step, and each save writes the file), or when the app quits
    /// or the window closes.
    pub fn window_bounds_changed(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.window_state.is_none() {
            return;
        }
        self.unsaved_bounds = Some(window.window_bounds());
        // Replacing the timer cancels the one before.
        self.bounds_save = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_BOUNDS_AFTER).await;
            let _ = this.update(cx, |v, _| v.flush_window_state());
        }));
    }

    /// Writes the bounds a move or resize left unsaved, if any.
    fn flush_window_state(&mut self) {
        self.bounds_save = None;
        if let Some(bounds) = self.unsaved_bounds.take() {
            self.write_window_state(bounds);
        }
    }

    fn write_window_state(&self, bounds: WindowBounds) {
        if let Some(path) = &self.window_state {
            window_state::save(path, bounds, &self.widths);
        }
    }

    /// How wide the session column is in points at the default text size
    /// (`$.view.width`), as the lengths of nodes are: what fits in it
    /// depends on the text. Both change it: a measure and the settings.
    fn text_width(&self) -> Option<f32> {
        let size = TextSize(f32::from(self.header.app.settings.text_size));
        self.main_width.map(|w| (w / size.scale()).round())
    }

    /// The session column was drawn `width` wide: `$.view.width` and
    /// `narrow` follow it, redrawing when it changes.
    pub fn measure_main(&mut self, width: f32, cx: &mut Context<Self>) {
        let width = width.round();
        if self.main_width != Some(width) {
            self.main_width = Some(width);
            self.compose();
            cx.notify();
        }
    }

    /// The pointer went down at `x` on the edge of the resizable container
    /// `id`, which is `width` wide.
    pub fn press_resize_edge(&mut self, id: String, x: Pixels, width: f32) {
        self.resizing = Some(Resize {
            id,
            down_x: x,
            start: width,
            changed: false,
        });
    }

    /// The pointer dragging the edge of `id` moved to `x`: its width
    /// follows, within `limits` in a window `window_width` wide.
    pub fn drag_resize_edge(
        &mut self,
        id: &str,
        x: Pixels,
        limits: Resizable,
        window_width: f32,
        cx: &mut Context<Self>,
    ) {
        let Some(r) = self.resizing.as_mut().filter(|r| r.id == id) else {
            return;
        };
        let moved = f32::from(x - r.down_x);
        let wider = match limits.edge {
            ResizeEdge::Left => -moved,
            ResizeEdge::Right => moved,
        };
        let width = limits.clamp(r.start + wider, window_width);
        if self.widths.get(id) != Some(&width) {
            r.changed = true;
            Rc::make_mut(&mut self.widths).insert(id.to_owned(), width);
            cx.notify();
        }
    }

    /// The pointer went up: an edge drag ends and its width is saved.
    pub fn release_resize_edge(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(r) = self.resizing.take() else {
            return;
        };
        if r.changed {
            self.save_window_state(window);
        }
        cx.notify();
    }

    /// Records that the pointer entered or left the container `id`, so its
    /// `hover_only` buttons show or hide on the next render.
    pub fn set_hovered(&mut self, id: SharedString, hovered: bool, cx: &mut Context<Self>) {
        let next = if hovered {
            Some(id)
        } else if self.hovered.as_ref() == Some(&id) {
            None
        } else {
            return;
        };
        if self.hovered != next {
            self.hovered = next;
            cx.notify();
        }
    }

    /// The style follows the engine's settings (`$.app.settings`): the text
    /// size (the Mac's), the text scale (the iOS app's) and the fonts,
    /// those installed. The lists are measured again when they change.
    fn apply_settings(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let settings = self.header.app.settings.clone();
        if self.applied.as_ref() == Some(&settings) {
            return;
        }
        style::set_text_size(TextSize(f32::from(settings.text_size)), cx);
        style::set_text_scale(TextScale(settings.text_scale), cx);
        let fonts_chosen = settings.ui_font.is_some() || settings.mono_font.is_some();
        if fonts_chosen && self.font_families.is_none() {
            self.list_fonts(cx);
        }
        style::set_fonts(
            settings.ui_font.as_deref(),
            settings.mono_font.as_deref(),
            self.font_families.as_deref().map_or(&[], Vec::as_slice),
            cx,
        );
        self.applied = Some(settings);
        self.remeasure_lists();
        if let Some(window) = window {
            window.refresh();
        }
    }

    /// Lists the installed font families again (the Settings sheet's
    /// choices) and tells the engine. The style uses a chosen font
    /// installed since.
    pub(super) fn list_fonts(&mut self, cx: &mut Context<Self>) {
        let fonts = Rc::new(style::font_families(cx));
        self.report(Report::Fonts(fonts.to_vec()));
        self.font_families = Some(fonts);
        // Applied again with the fonts listed now.
        self.applied = None;
    }

    /// Every list's rows are measured again (the text size changed).
    fn remeasure_lists(&self) {
        for entry in self.lists.values() {
            let n = entry.state.item_count();
            if n > 0 {
                entry.state.remeasure_items(0..n);
            }
        }
    }

    /// Records the next frame drawn (the control socket's `view`).
    #[cfg_attr(target_os = "ios", allow(dead_code))]
    pub(crate) fn start_recording(&mut self, all: bool, cx: &App) -> Rc<crate::inspect::Recorder> {
        let mut item_inputs: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for i in self.item_inputs.values() {
            item_inputs
                .entry(i.item_key.clone())
                .or_default()
                .push((i.node.clone(), i.state.read(cx).value().to_string()));
        }
        let rec = Rc::new(crate::inspect::Recorder::new(
            self.header.clone(),
            all,
            item_inputs,
        ));
        self.recording = Some(rec.clone());
        rec
    }

    #[cfg_attr(target_os = "ios", allow(dead_code))]
    pub(crate) fn stop_recording(&mut self) {
        self.recording = None;
    }

    /// The engine revision the window shows.
    #[cfg_attr(target_os = "ios", allow(dead_code))]
    pub(crate) fn rev(&self) -> u64 {
        self.rev
    }

    /// The parts of `view` besides the layout (see [`crate::inspect::extras`]).
    #[cfg_attr(target_os = "ios", allow(dead_code))]
    pub(crate) fn inspect_extras(
        &self,
        rec: &crate::inspect::Recorder,
        cx: &App,
    ) -> Vec<(&'static str, Value)> {
        crate::inspect::extras(rec, &self.env(cx), self.context_menu.as_ref())
    }

    fn env(&self, cx: &App) -> Env {
        Env {
            data: self.data.clone(),
            input: Rc::new(self.input_values(cx)),
            item: None,
            scope: self.scope().to_owned().into(),
            panes: self.panes.clone(),
            prefix: SharedString::default(),
            view: None,
            inputs: self.inputs.clone(),
            item_inputs: self.item_input_states(),
            selects: self.selects.clone(),
            viewers: self.viewer_frames(),
            in_layer: false,
            lists: Rc::new(
                self.lists
                    .iter()
                    .map(|(k, v)| (k.clone(), (v.state.clone(), v.items.clone())))
                    .collect(),
            ),
            expanded: self.expanded.clone(),
            list_item: None,
            on_accent: false,
            dimmed: false,
            window_active: true,
            hovered: self.hovered.clone(),
            in_hover: false,
            widths: self.widths.clone(),
            scale: TextSize::global(cx).scale(),
            touch: self.touch,
            selectable: true,
            sheet_selectable: true,
            inert: false,
            in_toast_stack: false,
            in_page: false,
            toggle: None,
            compact: self.compact,
            safe_area: Edges::default(),
            window_width: f32::INFINITY,
            busy: self.busy.clone(),
            record: self.recording.clone(),
            record_parent: None,
        }
    }
}

impl WindowView {
    /// The element of a view, with the keys and the mouse it takes.
    fn handlers(&self, cx: &mut Context<Self>) -> Div {
        div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle)
            .key_context(if self.context_menu.is_some() {
                "BabysitAppWindow ContextMenuOpen"
            } else {
                "BabysitAppWindow"
            })
            .on_action(cx.listener(Self::on_dismiss))
            .on_action(cx.listener(Self::on_confirm_sheet))
            .on_action(cx.listener(Self::on_bound_key))
            .on_action(cx.listener(Self::on_run_command))
            .on_action(cx.listener(Self::on_kill_to_end))
            .on_action(cx.listener(Self::on_kill_to_start))
            .on_action(cx.listener(Self::on_kill_word))
            .on_action(cx.listener(Self::on_yank))
            .on_action(cx.listener(|v, _: &MenuDown, w, cx| {
                v.menu_key("down", w, cx);
            }))
            .on_action(cx.listener(|v, _: &MenuUp, w, cx| {
                v.menu_key("up", w, cx);
            }))
            .on_action(cx.listener(|v, _: &MenuConfirm, w, cx| {
                v.menu_key("enter", w, cx);
            }))
            .on_key_down(cx.listener(Self::on_key_down))
            // After a click or a drag, see where focus went (a click outside
            // text fields gives it back to the composer).
            .capture_any_mouse_up(cx.listener(|v, _: &MouseUpEvent, _, cx| {
                v.release_download();
                cx.notify()
            }))
            // A press on a downloadable item, moved far enough wherever the
            // pointer goes, drags it out of the window.
            .on_mouse_move(cx.listener(|v, e: &MouseMoveEvent, window, _| {
                if e.pressed_button == Some(MouseButton::Left) {
                    v.drag_download(e.position, window);
                }
            }))
            // A text field passes on the Return that submits it (it reports
            // the press as `PressEnter`); taken here, so the key is not
            // inserted as text as well.
            .on_action(|_: &Enter, _, _| {})
    }

    /// The layers and the menu of a view, over the window.
    fn overlays(&self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut layers = Vec::new();
        layout::shown_layers(&self.layout, &mut layers);
        let layers: Vec<AnyElement> = if layers.is_empty() {
            Vec::new()
        } else {
            let mut env = self.shown_env(window, cx);
            // UIKit's selection would lie over a menu.
            env.selectable = !self.touch || self.context_menu.is_none();
            env.safe_area = safe_area(window);
            layers
                .into_iter()
                .map(|l| crate::interpret::layer(l, &env, cx))
                .collect()
        };
        let menu = self.context_menu.as_ref().map(|m| {
            let env = self.shown_env(window, cx);
            menu::render(m, &env, window.viewport_size(), cx)
        });
        layers.into_iter().chain(menu).collect()
    }

    /// [`Self::env`] of the view as it is drawn now.
    fn shown_env(&self, window: &Window, cx: &mut Context<Self>) -> Env {
        let mut env = self.env(cx);
        env.view = Some(cx.entity().downgrade());
        env.window_active = window.is_window_active();
        env.window_width = f32::from(window.viewport_size().width);
        env
    }

    /// The view of a `session_view` node.
    fn render_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        self.refresh_layout(window, cx);
        self.fill_new_lists();
        self.sync_selects(window, cx);
        self.focus_shown_sheets(window, cx);
        self.keep_composer_focus(window, cx);
        let env = self.shown_env(window, cx);
        self.handlers(cx).child(render_node(&self.layout, &env, cx))
    }
}

/// The window's insets: the status bar, the notch, and the home indicator
/// or the keyboard (none on the Mac).
fn safe_area(window: &mut Window) -> Edges<Pixels> {
    let insets = window.insets();
    let bottom = insets.safe_area.bottom.max(insets.ime.bottom);
    #[cfg(target_os = "ios")]
    let bottom = crate::ios_text_selection::steady_bottom(bottom, window);
    Edges {
        top: insets.safe_area.top,
        bottom,
        left: insets.safe_area.left,
        right: insets.safe_area.right,
    }
}

impl Render for WindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.tick_viewers(window, cx);
        if self.pane.is_some() {
            return self.render_pane(window, cx).into_any_element();
        }
        self.settle_toasts(cx);
        let compact = self.touch && window.viewport_size().width < px(COMPACT_WIDTH);
        if compact != self.compact {
            self.compact = compact;
            self.compose();
        }
        self.refresh_layout(window, cx);
        self.fill_new_lists();
        self.sync_selects(window, cx);
        self.focus_shown_sheets(window, cx);
        self.keep_composer_focus(window, cx);
        self.cover_panes(cx);
        #[cfg(target_os = "ios")]
        self.hold_lists();
        if self.title != self.title_shown {
            window.set_window_title(&self.title);
            self.title_shown.clone_from(&self.title);
        }
        let mut env = self.env(cx);
        env.view = Some(cx.entity().downgrade());
        env.window_active = window.is_window_active();
        if self.touch {
            env.sheet_selectable = !self.menu_or_layer_shown();
            env.selectable = !self.modal_shown(cx) && !self.drawer_shown();
        }
        env.window_width = f32::from(window.viewport_size().width);
        let p = *Palette::global(cx);
        // Clear of the status bar, the notch, the home indicator and the
        // keyboard (none on the Mac).
        env.safe_area = safe_area(window);
        let insets = window.insets();
        let bottom = env.safe_area.bottom;
        // The pages and the list leave the toasts out: drawn once over
        // them all, they stay put while a page slides.
        let page_env = Env {
            in_page: true,
            ..env.clone()
        };
        let weak = cx.entity().downgrade();
        // On a touch screen the padding above and below takes the color of
        // the page shown (the Mac keeps its translucent window).
        let band = self.touch.then(|| {
            if self.data["view"]["hide_list"] == true {
                p.content
            } else {
                p.sidebar
            }
        });
        self.handlers(cx)
            // The leading edge swipe (see `back_gesture`).
            .on_back_gesture(move |e, _, cx| {
                let _ = weak.update(cx, |v, cx| v.back_gesture(e.phase, e.progress, cx));
            })
            .flex()
            .flex_col()
            .on_action(|_: &FocusNext, window, cx| window.focus_next(cx))
            .on_action(|_: &FocusPrevious, window, cx| window.focus_prev(cx))
            .on_action(|_: &Minimize, window, _| window.minimize_window())
            .on_action(|_: &Zoom, window, _| window.zoom_window())
            .on_action(|_: &ToggleFullScreen, window, _| window.toggle_fullscreen())
            .on_action(|_: &HideApp, _, cx| cx.hide())
            .on_action(|_: &HideOtherApps, _, cx| cx.hide_other_apps())
            .on_action(|_: &ShowAllApps, _, cx| cx.unhide_other_apps())
            .on_action(cx.listener(|v, _: &NewSessionSheet, window, cx| {
                // As a plugin's key: nothing while a sheet is shown.
                if v.modal_shown(cx) {
                    return;
                }
                let action = ActionProp::Valid(ActionSpec::BeginNewSession { host: None });
                v.run_action(&action, None, None, window, cx);
            }))
            // The app menu's update items are enabled only while these
            // are handled (macOS asks GPUI whether an action is available).
            .when(self.can_apply_update(), |d| {
                d.on_action(cx.listener(|v, _: &RestartToUpdate, _, cx| {
                    v.send_action(EngineAction::ApplyUpdate, actions::Then::Nothing, cx)
                }))
            })
            .when(self.can_check_for_updates(), |d| {
                d.on_action(cx.listener(|v, _: &CheckForUpdates, _, cx| {
                    v.send_action(EngineAction::CheckForUpdates, actions::Then::Nothing, cx)
                }))
            })
            .on_action(cx.listener(|v, _: &OpenSettings, window, cx| {
                // Nothing while another sheet is shown (as a plugin's
                // key).
                if v.modal_shown(cx) && !v.settings_shown() {
                    return;
                }
                let action = ActionProp::Valid(ActionSpec::ShowSettings {});
                v.run_action(&action, None, None, window, cx);
            }))
            .on_action(cx.listener(Self::on_text_bigger))
            .on_action(cx.listener(Self::on_text_smaller))
            .on_action(cx.listener(Self::on_text_normal))
            .font_family(ui_font())
            .text_size(px(style::base_text_size(env.scale)))
            .text_color(p.label)
            // In a compact window the list lies under the page while the
            // page slides over it, and over it while it rests shown.
            .children(self.render_drawer(&page_env, bottom, window, cx))
            .child({
                let page = render_node(&self.layout, &page_env, cx);
                let page = self.render_page(page, &page_env, window, cx);
                self.render_page_layer(page, band, bottom, window, cx)
            })
            .children(self.render_drawer_shield())
            // Over the pages and the list (drawn after the resting list,
            // at its priority), under sheets and menus; over a layer, where
            // a download from it says how it went.
            .children(
                crate::interpret::find_toast_stack(&self.layout).map(|stack| {
                    deferred(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .pt(insets.safe_area.top)
                            .pl(insets.safe_area.left)
                            .pr(insets.safe_area.right)
                            .child(
                                div()
                                    .relative()
                                    .size_full()
                                    .child(render_node(stack, &env, cx)),
                            ),
                    )
                    .with_priority(if self.layer_shown() {
                        crate::interpret::priority::TOASTS_OVER_LAYER
                    } else {
                        0
                    })
                }),
            )
            .children(self.overlays(window, cx))
            .children(self.pane_overlays(window, cx))
            .children(self.native_text_selection(cx))
            // The resize cursor stays while an edge is dragged, wherever the
            // pointer is.
            .children(self.resizing.is_some().then(|| {
                canvas(
                    |_, _, _| (),
                    |_, _, window, _| window.set_window_cursor_style(CursorStyle::ResizeColumn),
                )
                .absolute()
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests;

/// The optional fields of `$` that a window drawn by `script` reads.
fn uses_of(script: &script::Script) -> DataUses {
    DataUses {
        all_sessions: script.needs_all_sessions(),
        ..DataUses::ALL
    }
}
