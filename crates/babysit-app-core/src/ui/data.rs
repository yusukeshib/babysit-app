//! The data model `$` that components read, and its shape.
//!
//! [`DataModel`] describes `$` for the JSON Schema (`x-data-model` in
//! `babysit-app schema`) and for the plugins' types ([`super::types`]). It
//! is made of the types the engine builds `$` from (`engine::data`, the
//! transcript's `transcript::data`, the agent's sections
//! (`agent::AgentData`), the session list's rows, the filter's and the
//! log's data), so the schema is what the engine serializes. `view`, which
//! the window adds (the engine never builds or sees it), is [`ViewData`],
//! which the window serializes; only `input` (the controls' values, by node
//! id) is described here alone. [`shape`] turns the schema into a
//! [`Shape`], which a test (`tests/data_model.rs`) checks real data
//! against.
//!
//! List items carry a `kind` (which component draws them): the item types
//! are unions of structs with a constant `kind` ([`const_str`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use schemars::{JsonSchema, schema_for};
use serde::Serialize;
use serde_json::{Map, Value};

use super::script::Problem;
use crate::engine::data::{CurrentData, DeckData, HiddenHostItem, ScreenData, SessionData};
use crate::filter::FilterData;
use crate::host_labels::HostItem;
use crate::sessions::{AnySessionRow, GroupBy, SidebarItem, SortBy};
use crate::tail::LogData;
use crate::transport::SessionRef;

/// Declares a unit type that serializes as the string `$value` and whose
/// schema is that constant: the `kind` of a list item, and other fixed strings of `$`.
macro_rules! const_str {
    ($name:ident = $value:literal) => {
        #[doc = concat!("Always `", $value, "`.")]
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
        pub struct $name;

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str($value)
            }
        }

        impl ::schemars::JsonSchema for $name {
            fn inline_schema() -> bool {
                true
            }
            fn schema_name() -> ::std::borrow::Cow<'static, str> {
                $value.into()
            }
            fn json_schema(_: &mut ::schemars::SchemaGenerator) -> ::schemars::Schema {
                ::schemars::json_schema!({"type": "string", "const": $value})
            }
        }
    };
}
pub(crate) use const_str;

/// The data bindings evaluate against (`$`).
#[allow(dead_code)]
#[derive(JsonSchema)]
pub struct DataModel {
    /// The open session.
    session: SessionData,
    /// The open session's transcript.
    current: CurrentData<'static>,
    /// The running sessions started from the open one (whose babysit
    /// `parent` is its id, on any host), oldest first; durations tick every
    /// second.
    children: Vec<crate::sessions::ChildRow<'static>>,
    /// Text of each textarea and the value of each select, by node id (set
    /// by the window).
    input: BTreeMap<String, String>,
    /// The sidebar, by `$.group_by`. By host: per host (`local`, then
    /// `babysit hosts`, then other hosts seen; only the filter's hosts
    /// when it names some) a `host` item, then that host's sessions that
    /// pass `$.filter`, by kind, then in `$.sort_by` order. By type: per type of
    /// session that the filter's kinds show (agents: agent, subagents:
    /// subagent, processes: process) a `group` item, then its
    /// sessions that pass `$.filter` on those hosts, in `$.sort_by` order. By
    /// parent: no heading item, the sessions that pass `$.filter` on those
    /// hosts as by host, children nested under visible parents on any host
    /// (`depth`), except in or below a cycle. A
    /// section's sessions are left out while it is closed. Kept current
    /// from each host's `babysit events` (or `babysit list` every 5 s
    /// where a host has no events); a host's last rows are kept while it
    /// is unreachable.
    sessions: Vec<SidebarItem<'static>>,
    /// Every session babysit lists, in the order chosen, with whether it
    /// passes the filter. null unless the client reads it (see `DataUses`).
    all_sessions: Option<Vec<AnySessionRow<'static>>>,
    /// How `sessions` is divided: `host` (a section per host, the
    /// default), `kind` (a section per type of session) or `parent` (no
    /// sections, each session under its parent); set with
    /// `set_group_by`, saved in `~/.config/babysit-app/state.json`.
    group_by: GroupBy,
    /// `group_by` is `host`.
    group_by_host: bool,
    /// `group_by` is `kind`.
    group_by_kind: bool,
    /// `group_by` is `parent`.
    group_by_parent: bool,
    /// How each section of `sessions` is ordered: `recent` (newest first,
    /// the default) or `label` (by title, else id, A to Z); set with
    /// `set_sort_by`, saved in `~/.config/babysit-app/state.json`.
    sort_by: SortBy,
    /// `sort_by` is `label`.
    sort_by_label: bool,
    /// The session list filter (persisted in `~/.config/babysit-app/state.json`).
    filter: FilterData<'static>,
    /// The open process session's Log view.
    log: LogData<'static>,
    /// The open process session's Screen view.
    screen: ScreenData<'static>,
    /// Hosts a session can be started on: `local`, then `babysit hosts`
    /// (read again every minute).
    hosts: Vec<String>,
    /// The hosts of `hosts`, in its order, with their names: their own,
    /// their label (`babysit host-label`, set with `rename_host`), and the
    /// one the app shows. A hidden host (`$.hidden_hosts`) is left out
    /// while its list is not followed.
    host_items: Vec<HostItem>,
    /// The hosts hidden with `hide_host` (Hide While Offline), in the
    /// order they were hidden: each is left out of `sessions`, `filter`
    /// and `host_items` while its list is not followed, until `show_host`.
    /// Saved in `~/.config/babysit-app/state.json`.
    hidden_hosts: Vec<HiddenHostItem>,
    /// Session list and action status.
    deck: DeckData<'static>,
    /// Every session's outbox entries, open or not (`$.session.outbox`
    /// has the open session's), in the order they were queued, each with
    /// its session's `host` and `id`. An entry of a session that is not
    /// open leaves once written (its agent's answer is not read). Null
    /// unless the UI reads it (the control socket's clients get
    /// it unless they say otherwise).
    outbox: Option<Vec<crate::engine::OutboxEntryData>>,
    /// Whether each engine action can run now, by name (`enabled`), and
    /// why not (`reason`, the error it is refused with). The engine
    /// decides it from its state alone: an action it allows may still be
    /// refused for its arguments (a model not offered, another session
    /// than the open one). Window-only actions (sheets, text size, ...)
    /// are not here. `send_prompt` and `cancel_outbox`
    /// say it of the open session only: named another session, they are
    /// decided by that session's list row instead, whatever these say.
    actions: crate::engine::ActionsData,
    /// The app's state the engine keeps for every client: its sheets,
    /// Back, the settings and the app update.
    app: AppData,
    /// The window's own state: its toasts, the UI's load status and
    /// its size (set by the window; the engine never sees it).
    view: ViewData,
    /// While a `drop` action of a `pressable` runs: the list item of
    /// the `pressable` dropped on it (see its `drag`). Null otherwise.
    drag: Option<Value>,
}

/// `$.app`: what the engine keeps of the app besides sessions: two sheets
/// (one open at a time), the actions the UI carries out, the settings (saved in
/// `~/.config/babysit-app/state.json`) and the app update.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct AppData {
    /// The sheets the engine keeps, null while closed.
    pub sheets: SheetsData,
    /// The latest actions that are the UI's to carry out, the oldest first.
    /// A UI runs those that come while it follows the data
    /// (`ui.on("action")` in Luau), not those there were before.
    pub requests: Vec<UiRequest>,
    /// The settings as saved.
    pub settings: AppSettings,
    /// The settings as the Settings sheet shows them.
    pub settings_info: SettingsData,
    /// A verified update of Babysit.app is ready (only when the app runs
    /// from its app bundle).
    pub update: Option<UpdateData>,
    /// A check the user asked for with Check for Updates… (app menu) and
    /// its result, null without one (and once a newer version is offered:
    /// then `update` shows it).
    pub update_check: Option<UpdateCheckData>,
}

/// An item of `$.app.requests`.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct UiRequest {
    /// Counts the requests since the app started.
    pub n: u64,
    pub action: UiAction,
}

/// An action that is the UI's to carry out, whoever ran it: the window, a
/// menu, a plugin or the control socket. The built-in UI opens and closes
/// its sheets with them.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiAction {
    /// Open the Rename sheet of a session.
    BeginRename {
        /// The session being renamed.
        host: String,
        id: String,
        /// Its title, else its id.
        label: String,
        /// Its title, null without one.
        title: Option<String>,
    },
    /// Open the Rename sheet of a host.
    BeginRenameHost {
        /// The host being renamed.
        host: String,
        /// Its own name (`This Mac`, node name, ...).
        name: String,
        /// The name the app shows now: `custom_label`, else `name`.
        label: String,
        /// Its label, null without one.
        custom_label: Option<String>,
    },
    /// Close them, also when a rename is sent (`rename_session`,
    /// `rename_host`).
    CancelRename,
    ShowSettings,
    HideSettings,
}

impl UiAction {
    /// Rename `session`, whose title is `title`.
    pub fn begin_rename(session: SessionRef, title: Option<String>) -> Self {
        UiAction::BeginRename {
            label: title.clone().unwrap_or_else(|| session.id.clone()),
            host: session.host,
            id: session.id,
            title,
        }
    }

    /// Rename `host`, named `custom_label` by the user now.
    pub fn begin_rename_host(host: String, custom_label: Option<String>) -> Self {
        let name = crate::sessions::host_name(&host);
        UiAction::BeginRenameHost {
            label: custom_label.clone().unwrap_or_else(|| name.clone()),
            host,
            name,
            custom_label,
        }
    }

    /// It opens a sheet.
    pub fn opens_sheet(&self) -> bool {
        match self {
            UiAction::BeginRename { .. }
            | UiAction::BeginRenameHost { .. }
            | UiAction::ShowSettings => true,
            UiAction::CancelRename | UiAction::HideSettings => false,
        }
    }
}

/// `$.app.sheets`: the sheets the engine keeps, at most one open. Whether
/// the Rename and Settings sheets are open is the UI's (`ui.state`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, JsonSchema)]
pub struct SheetsData {
    /// The new-session sheet is open (`begin_new_session`).
    pub new_session: Option<NewSessionData>,
}

/// `$.app.settings`: the settings (the Settings sheet shows them), which
/// the window's style follows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize, JsonSchema)]
#[serde(default)]
pub struct AppSettings {
    /// The Mac's text size, in points (⌘+ / ⌘-; one of 10, 11, 12, 13,
    /// 14, 15, 16, 18 and 20).
    pub text_size: u16,
    /// The iOS app's text scale, in percent (one of [`TEXT_SCALES`]).
    pub text_scale: u16,
    /// The family of text chosen, null for the system's (it may not be
    /// installed: then the system's is used).
    pub ui_font: Option<String>,
    /// The family of monospaced text chosen, null for the system's.
    pub mono_font: Option<String>,
    /// The names of the plugins that do not run here (`disable_plugin`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugins_off: Vec<String>,
}

impl AppSettings {
    /// Each setting a step there is (else the nearest text size, the
    /// default scale), and no empty family.
    pub fn normalized(mut self) -> Self {
        self.text_size = clamp_text_size(f32::from(self.text_size));
        if !is_text_scale(self.text_scale) {
            self.text_scale = DEFAULT_TEXT_SCALE;
        }
        for f in [&mut self.ui_font, &mut self.mono_font] {
            if f.as_deref().is_some_and(|f| f.trim().is_empty()) {
                *f = None;
            }
        }
        self
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            text_size: DEFAULT_TEXT_SIZE,
            text_scale: DEFAULT_TEXT_SCALE,
            ui_font: None,
            mono_font: None,
            plugins_off: Vec::new(),
        }
    }
}

/// The body text size by default on the Mac, in points.
pub const DEFAULT_TEXT_SIZE: u16 = 13;
/// The body text sizes ⌘+ and ⌘- step through on the Mac (as in Mail and
/// Terminal, whole points up to 16, then 2 pt steps).
pub const TEXT_SIZES: [u16; 9] = [10, 11, 12, 13, 14, 15, 16, 18, 20];

/// The next text size of [`TEXT_SIZES`] below (`bigger` false) or above
/// `size`, if any.
pub fn next_text_size(size: u16, bigger: bool) -> Option<u16> {
    if bigger {
        TEXT_SIZES.iter().copied().find(|s| *s > size)
    } else {
        TEXT_SIZES.iter().rev().copied().find(|s| *s < size)
    }
}

/// `size` (points) limited to the sizes there are steps for, rounded.
pub fn clamp_text_size(size: f32) -> u16 {
    if !size.is_finite() {
        return DEFAULT_TEXT_SIZE;
    }
    let (min, max) = (TEXT_SIZES[0], TEXT_SIZES[TEXT_SIZES.len() - 1]);
    (size.round().clamp(f32::from(min), f32::from(max))) as u16
}

/// `$.view`: the window's state. The window builds `$.view` by
/// serializing this type, which is also what the schema describes, so the
/// two cannot differ.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ViewData {
    /// The toasts to show, newest first, at most 3: the engine's notices
    /// (`$.deck.notices`), the window's own (an action it could not carry
    /// out, an upload or download, the engine stopped), the app update
    /// and Check for Updates…. Info and success toasts go after about 4 s
    /// (not while the pointer is on one); the others stay until closed
    /// (`dismiss_toast`) or, for progress, until replaced by the result.
    /// An older toast pushed past 3 is dropped.
    pub toasts: Vec<ToastData>,
    /// The UI's load status.
    pub ui: UiData,
    /// The window is on a touch screen (the iOS app): nothing shows on
    /// hover and there is no right click, so what the built-in UI
    /// puts there needs a visible control too.
    pub touch: bool,
    /// The window is too narrow to show the session list beside the
    /// session, on any device: the session fills it and the list is a page
    /// under it, which `show_list` uncovers. The component `Compact`
    /// decides it from the window's width (built in: under 700 pt).
    pub compact: bool,
    /// The session column (the node with id `main`) is narrow, on any
    /// device. The component `Narrow` decides it from `width` (built in:
    /// under 600 pt): the built-in UI then shows tools as icons instead of
    /// names and a shorter status line, and folds diffs at first.
    pub narrow: bool,
    /// How wide the session column is drawn, in points at the default text
    /// size, as the lengths of nodes: with larger text the same column is
    /// less wide (null until it was drawn).
    /// `ctx.view.at_least(600)` asks for a width without being drawn again
    /// at every change of it.
    pub width: Option<f32>,
    /// Hide the session list in the layout: `compact` (the window shows it
    /// in its drawer, `show_list` / `hide_list`). False elsewhere, so a
    /// component read without `$.view` shows both.
    pub hide_list: bool,
}

/// How a toast looks and how long it stays.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, serde::Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ToastLevel {
    /// Goes after about 4 s.
    #[default]
    Info,
    /// Something done; goes after about 4 s.
    Success,
    /// Stays until closed.
    Warning,
    /// Stays until closed.
    Error,
    /// Something under way; stays until its result replaces it.
    Progress,
}

impl ToastLevel {
    /// It goes on its own after a while.
    pub fn hides_itself(self) -> bool {
        matches!(self, ToastLevel::Info | ToastLevel::Success)
    }
}

/// What a notice tells of.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, serde::Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    /// Only `text`: why an action failed or was refused, and problems of
    /// the app's own files.
    #[default]
    Message,
    /// The engine stopped: nothing updates any more.
    EngineStopped,
    /// There was no queued message to take back.
    NothingToRestore,
    /// `name` downloads: `received` bytes of `total`.
    Downloading,
    /// `name` is in Downloads.
    Downloaded,
    /// `name` is downloaded and shown in the Finder, not opened.
    Revealed,
    /// `name`, `error`.
    DownloadFailed,
    /// `name`, `error`: it was downloaded, but did not open.
    OpenFailed,
    /// `name` uploads.
    Uploading,
    /// The files are on `host` at `paths`, which could not be put into the
    /// text field.
    UploadedNotInserted,
    /// `name`, and `error` or `folder`; `more` others failed too.
    UploadFailed,
    /// A chosen photo or video did not load: `name` and `error` when known;
    /// `more` others failed too.
    AttachFailed,
    /// `version` can be installed.
    UpdateReady,
    /// `version`.
    UpdateInstalling,
    /// `version`, `error`.
    UpdateFailed,
    /// Check for Updates… runs.
    UpdateChecking,
    /// `version`.
    UpdateDownloading,
    /// `version`.
    UpdateVerifying,
    /// `version` runs, and is the newest.
    UpToDate,
    /// `error`.
    UpdateCheckFailed,
    /// `agent` ran `action`, which changed what the window shows: of the
    /// session `id` on `host`, with its `title`, `direction` or `confirm`.
    AgentAction,
    /// What was cancelled (`action`: `send_prompt` or `answer_dialog`) may
    /// have been sent already.
    MaybeSent,
    /// The command `action` may not have been written: `error`.
    MaybeWritten,
    /// A link names session `id` on `host`, which the app does not know.
    LinkUnknownHost,
    /// A link's session `id` is not on `host` (shown as `name`).
    LinkNotFound,
    /// Looking a link's session `id` up on `host` (shown as `name`) failed:
    /// `error`.
    LinkLookupFailed,
}

/// What a notice tells, for `ToastText`, which finds the words: what
/// happened (`kind`), and what of the rest that kind has.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize, JsonSchema)]
pub struct Notice {
    pub kind: NoticeKind,
    pub level: ToastLevel,
    /// The app's own words, where it has some: a `message`, and the
    /// notices `babysit-app notices` prints.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The name of a file, or of a host as the app shows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Why it failed, as the system or a host says it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// A session's id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Paths on `host`, quoted for a shell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths: Option<String>,
    /// A version of the app (`X.Y.Z`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The bytes here so far.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub received: Option<u64>,
    /// The bytes there are, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// `name` is a folder, which cannot be uploaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<bool>,
    /// How many others failed too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more: Option<u64>,
    /// Who ran `action`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// An action by its name (`send_prompt`), or an agent's command.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// The new title, label or section; none when it was removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `next` or `previous` (`open_adjacent_session`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// `stop_session` only asked to confirm.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirm: Option<bool>,
}

impl Notice {
    pub fn new(kind: NoticeKind, level: ToastLevel) -> Self {
        Notice {
            kind,
            level,
            ..Self::default()
        }
    }

    /// One that only has its words.
    pub fn message(level: ToastLevel, text: impl Into<String>) -> Self {
        Notice {
            text: Some(text.into()),
            ..Self::new(NoticeKind::Message, level)
        }
    }

    /// A title and a detail without Luau, for when no `ToastText` says
    /// one: `text`, else the kind's name and what it is about. Plain, but
    /// no notice is lost.
    pub fn plain(&self) -> (String, String) {
        let error = self.error.clone().unwrap_or_default();
        if let Some(text) = &self.text {
            return (text.clone(), String::new());
        }
        let kind = serde_json::to_value(self.kind).expect("a kind serializes");
        let mut title = kind.as_str().unwrap_or_default().replace('_', " ");
        if let Some(first) = title.get(..1).map(str::to_uppercase) {
            title.replace_range(..1, &first);
        }
        let about = [&self.name, &self.version, &self.host, &self.paths];
        let about: Vec<&str> = about.into_iter().flatten().map(String::as_str).collect();
        if !about.is_empty() {
            title = format!("{title}: {}", about.join(" "));
        }
        (title, error)
    }
}

/// An element of `$.view.toasts`.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ToastData {
    /// Its key: `notice-<id>` (an engine notice), `window-<n>` (the
    /// window's), `update` or `update-check`; `dismiss_toast` takes it.
    pub key: String,
    pub level: ToastLevel,
    /// One flag per level, for conditions.
    pub info: bool,
    pub success: bool,
    pub warning: bool,
    pub error: bool,
    pub progress: bool,
    /// What happened, one line.
    pub title: String,
    /// More about it (e.g. why it failed), empty without.
    pub detail: String,
    /// `detail` of an error toast (empty otherwise), for a plugin
    /// that shows it in red.
    pub error_detail: String,
    /// `detail` of any other toast (empty otherwise).
    pub secondary_detail: String,
    /// progress: the fraction done (0 to 1); null when unknown (and for
    /// other levels).
    pub fraction: Option<f64>,
    /// `fraction` as a percentage, e.g. `42%`; empty when unknown.
    pub percent_text: String,
    /// progress: a progress bar belongs to it (a download); otherwise a
    /// spinner is enough.
    pub has_bar: bool,
    /// It offers Restart to Update (`apply_update`).
    pub restart: bool,
    /// What it tells: `ToastText` makes `title` and `detail` of it.
    #[serde(skip)]
    pub notice: Notice,
}

impl ToastData {
    /// The toast `key` of `notice`, in the plain words of
    /// [`Notice::plain`] until [`Self::say`].
    pub fn new(key: impl Into<String>, notice: Notice) -> Self {
        let level = notice.level;
        let (title, detail) = notice.plain();
        ToastData {
            key: key.into(),
            level,
            info: level == ToastLevel::Info,
            success: level == ToastLevel::Success,
            warning: level == ToastLevel::Warning,
            error: level == ToastLevel::Error,
            progress: level == ToastLevel::Progress,
            title: String::new(),
            detail: String::new(),
            error_detail: String::new(),
            secondary_detail: String::new(),
            fraction: None,
            percent_text: String::new(),
            has_bar: false,
            restart: false,
            notice,
        }
        .say(title, detail)
    }

    /// Says `title`, with `detail` (empty: none) below it.
    pub fn say(mut self, title: impl Into<String>, detail: impl Into<String>) -> Self {
        self.title = title.into();
        self.with_detail(detail)
    }

    fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        let (shown, other) = if self.error {
            (&mut self.error_detail, &mut self.secondary_detail)
        } else {
            (&mut self.secondary_detail, &mut self.error_detail)
        };
        *shown = self.detail.clone();
        other.clear();
        self
    }

    /// A progress bar, `fraction` done (`None`: unknown).
    pub fn with_bar(mut self, fraction: Option<f64>) -> Self {
        let fraction = fraction.map(|f| f.clamp(0., 1.));
        self.has_bar = true;
        self.fraction = fraction;
        self.percent_text = fraction
            .map(|f| format!("{}%", (f * 100.).floor() as u32))
            .unwrap_or_default();
        self
    }

    pub fn with_restart(mut self) -> Self {
        self.restart = true;
        self
    }

    /// It goes on its own after a while: info and success, but not one
    /// that offers an action (Restart to Update).
    pub fn hides_itself(&self) -> bool {
        self.level.hides_itself() && !self.restart
    }
}

/// A notice of the window itself (an action it could not carry out, an
/// upload or a download), shown as a toast.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewNotice {
    pub notice: Notice,
    /// progress: how far a transfer is, shown as a bar and in words.
    pub transfer: Option<Transfer>,
}

/// How far a download is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transfer {
    /// The bytes here so far.
    pub received: u64,
    /// The bytes there are, when known.
    pub total: Option<u64>,
}

impl Transfer {
    /// The size, unless more has arrived (the file grew): then nobody
    /// knows how much is left.
    fn total(&self) -> Option<u64> {
        self.total.filter(|t| *t >= self.received)
    }

    /// The fraction done (0 to 1), `None` when unknown.
    pub fn fraction(&self) -> Option<f64> {
        let total = self.total()?;
        Some(if total == 0 {
            1.
        } else {
            self.received as f64 / total as f64
        })
    }
}

impl From<Notice> for ViewNotice {
    fn from(notice: Notice) -> Self {
        ViewNotice {
            notice,
            transfer: None,
        }
    }
}

impl ViewNotice {
    /// A notice of `kind` with no more to it.
    pub fn of(kind: NoticeKind, level: ToastLevel) -> Self {
        Notice::new(kind, level).into()
    }

    /// One about the file `name`.
    pub fn file(kind: NoticeKind, level: ToastLevel, name: impl Into<String>) -> Self {
        Notice {
            name: Some(name.into()),
            ..Notice::new(kind, level)
        }
        .into()
    }

    /// What failed with the file `name`, and why.
    pub fn file_failed(
        kind: NoticeKind,
        name: impl Into<String>,
        error: impl Into<String>,
    ) -> Self {
        Notice {
            name: Some(name.into()),
            error: Some(error.into()),
            ..Notice::new(kind, ToastLevel::Error)
        }
        .into()
    }

    /// The download of `name` under way, `transfer` far.
    pub fn downloading(name: impl Into<String>, transfer: Transfer) -> Self {
        ViewNotice {
            notice: Notice {
                name: Some(name.into()),
                received: Some(transfer.received),
                total: transfer.total(),
                ..Notice::new(NoticeKind::Downloading, ToastLevel::Progress)
            },
            transfer: Some(transfer),
        }
    }

    /// An error notice saying `text`.
    pub fn error(text: impl Into<String>) -> Self {
        Notice::message(ToastLevel::Error, text).into()
    }

    /// Its toast, keyed `key`.
    pub fn toast(&self, key: impl Into<String>) -> ToastData {
        let toast = ToastData::new(key, self.notice.clone());
        match self.transfer {
            Some(t) => toast.with_bar(t.fraction()),
            None => toast,
        }
    }
}

/// What an offered update is doing, for [`UpdateData::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStage {
    Ready,
    Installing,
    /// The last `apply_update` failed, for this reason.
    Failed(String),
}

/// `$.app.update`.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize, JsonSchema)]
pub struct UpdateData {
    /// The version it updates to (`X.Y.Z`).
    version: String,
    /// `ready`, `installing` or `failed`.
    state: String,
    /// `state` is ready: offered, not being installed, no failure.
    ready: bool,
    /// `state` is installing: the bundle is being replaced.
    installing: bool,
    /// `state` is failed: the last `apply_update` failed (see `error`).
    failed: bool,
    /// The update toast is shown: not dismissed (`dismiss_update`) for
    /// this version since the app started (or Check for Updates… or a
    /// failed install showed it again), and `update_check` has no toast.
    toast: bool,
    /// Why the last `apply_update` failed (the app keeps running the old
    /// version), null otherwise.
    error: Option<String>,
}

impl UpdateData {
    /// The update to `version`, at `stage`; `toast`: its toast is shown.
    pub fn new(version: impl Into<String>, stage: UpdateStage, toast: bool) -> Self {
        let (state, error) = match stage {
            UpdateStage::Ready => ("ready", None),
            UpdateStage::Installing => ("installing", None),
            UpdateStage::Failed(e) => ("failed", Some(e)),
        };
        UpdateData {
            version: version.into(),
            state: state.into(),
            ready: state == "ready",
            installing: state == "installing",
            failed: state == "failed",
            toast,
            error,
        }
    }

    /// Its toast, keyed `update`.
    pub fn toast_data(&self) -> ToastData {
        let (kind, level) = match self.state.as_str() {
            "ready" => (NoticeKind::UpdateReady, ToastLevel::Success),
            "installing" => (NoticeKind::UpdateInstalling, ToastLevel::Progress),
            _ => (NoticeKind::UpdateFailed, ToastLevel::Error),
        };
        let toast = ToastData::new(
            "update",
            Notice {
                version: Some(self.version.clone()),
                error: self.error.clone(),
                ..Notice::new(kind, level)
            },
        );
        match self.installing {
            true => toast,
            false => toast.with_restart(),
        }
    }

    /// Its toast is to be shown.
    pub fn shows_toast(&self) -> bool {
        self.toast
    }

    /// The version it updates to (`X.Y.Z`).
    pub fn version(&self) -> &str {
        &self.version
    }

    /// It is being installed.
    pub fn is_installing(&self) -> bool {
        self.installing
    }
}

/// Where Check for Updates… is, for [`UpdateCheckData::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckStage {
    Checking,
    /// Downloading `version`: `received` of `total` bytes (`total` 0:
    /// unknown).
    Downloading {
        version: String,
        received: u64,
        total: u64,
    },
    /// Verifying and staging the download of `version`.
    Verifying(String),
    /// Nothing newer than the running version, this one.
    UpToDate(String),
    /// The check failed, for this reason.
    Failed(String),
}

/// `$.app.update_check`.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize, JsonSchema)]
pub struct UpdateCheckData {
    /// `checking`, `downloading`, `verifying`, `up_to_date` or `failed`.
    state: String,
    /// `state` is checking: the check runs.
    checking: bool,
    /// `state` is downloading: a newer version downloads (see
    /// `fraction`).
    downloading: bool,
    /// `state` is verifying: the download is verified and staged.
    verifying: bool,
    /// downloading: the fraction downloaded (0 to 1), null when the size
    /// is unknown.
    fraction: Option<f64>,
    /// `state` is up_to_date: nothing newer than the running version.
    up_to_date: bool,
    /// `state` is failed (see `error`).
    failed: bool,
    /// Its toast is shown (in `$.view.toasts`): not closed yet
    /// (`dismiss_update`, `dismiss_toast`).
    toast: bool,
    /// The running version (`X.Y.Z`) when up to date, the newer one
    /// while downloading or verifying, null otherwise.
    version: Option<String>,
    /// Why the check failed, null otherwise.
    error: Option<String>,
}

impl UpdateCheckData {
    /// The check still runs (no result yet).
    pub fn runs(&self) -> bool {
        self.checking || self.downloading || self.verifying
    }

    pub fn new(stage: UpdateCheckStage) -> Self {
        let mut fraction = None;
        let (state, version, error) = match stage {
            UpdateCheckStage::Checking => ("checking", None, None),
            UpdateCheckStage::Downloading {
                version,
                received,
                total,
            } => {
                fraction = (total > 0).then(|| (received as f64 / total as f64).min(1.));
                ("downloading", Some(version), None)
            }
            UpdateCheckStage::Verifying(v) => ("verifying", Some(v), None),
            UpdateCheckStage::UpToDate(v) => ("up_to_date", Some(v), None),
            UpdateCheckStage::Failed(e) => ("failed", None, Some(e)),
        };
        UpdateCheckData {
            state: state.into(),
            checking: state == "checking",
            downloading: state == "downloading",
            verifying: state == "verifying",
            fraction,
            up_to_date: state == "up_to_date",
            failed: state == "failed",
            toast: true,
            version,
            error,
        }
    }

    /// Its toast, keyed `update-check`.
    pub fn toast(&self) -> ToastData {
        let (kind, level) = match self.state.as_str() {
            "checking" => (NoticeKind::UpdateChecking, ToastLevel::Progress),
            "downloading" => (NoticeKind::UpdateDownloading, ToastLevel::Progress),
            "verifying" => (NoticeKind::UpdateVerifying, ToastLevel::Progress),
            "up_to_date" => (NoticeKind::UpToDate, ToastLevel::Success),
            _ => (NoticeKind::UpdateCheckFailed, ToastLevel::Error),
        };
        let toast = ToastData::new(
            "update-check",
            Notice {
                version: self.version.clone(),
                error: self.error.clone(),
                ..Notice::new(kind, level)
            },
        );
        match self.downloading {
            true => toast.with_bar(self.fraction),
            false => toast,
        }
    }
}

/// `$.app.sheets.new_session`.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct NewSessionData {
    /// The host chosen when the sheet opened (`""`: none), and its name
    /// as the app shows it.
    host: String,
    label: String,
    /// The hosts to choose from (`$.hosts`), with their names as the app
    /// shows them (`$.host_items`).
    hosts: Vec<HostChoiceData>,
    /// The agents to choose from, pi first (the default).
    agents: Vec<AgentChoiceData>,
}

/// An item of `$.app.sheets.new_session.agents`.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct AgentChoiceData {
    /// `pi` or `claude`, the `agent` of `new_session`.
    agent: String,
    /// `pi`, `Claude Code`.
    label: String,
}

/// An item of `$.app.sheets.new_session.hosts`.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct HostChoiceData {
    host: String,
    label: String,
}

impl NewSessionData {
    /// The sheet for a session on one of `hosts` (`$.host_items`), `host`
    /// chosen first.
    pub fn new(host: Option<&str>, hosts: &[HostItem]) -> Self {
        let host = host.unwrap_or_default();
        let label = |h: &str| {
            hosts
                .iter()
                .find(|i| i.host == h)
                .map_or_else(|| crate::sessions::host_name(h), |i| i.label.clone())
        };
        NewSessionData {
            host: host.to_owned(),
            label: if host.is_empty() {
                String::new()
            } else {
                label(host)
            },
            hosts: hosts
                .iter()
                .map(|h| HostChoiceData {
                    host: h.host.clone(),
                    label: h.label.clone(),
                })
                .collect(),
            agents: crate::agent::AgentId::ALL
                .into_iter()
                .map(|a| AgentChoiceData {
                    agent: a.name().to_owned(),
                    label: a.label().to_owned(),
                })
                .collect(),
        }
    }
}

/// The text scales of the iOS app's Text Size setting, in percent of the
/// system's Dynamic Type sizes.
pub const TEXT_SCALES: [u16; 7] = [85, 90, 100, 110, 120, 135, 150];
/// The text scale that matches the system's text size (the default).
pub const DEFAULT_TEXT_SCALE: u16 = 100;

/// Whether `scale` is one of [`TEXT_SCALES`].
pub fn is_text_scale(scale: u16) -> bool {
    TEXT_SCALES.contains(&scale)
}

/// `$.app.settings_info`: what the Settings sheet shows, on the Mac and on
/// iOS.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct SettingsData {
    /// The text size, in the platform's unit (`make_text_bigger`,
    /// `make_text_smaller`, `make_text_normal_size`).
    text_size: TextSizeData,
    /// The fonts to choose from (`set_font`), the system's first (its
    /// `family` empty).
    fonts: Vec<FontOption>,
    /// The family of text (`role: ui`), empty for the system's.
    ui_font: String,
    /// The family of monospaced text (`role: mono`), empty for the
    /// system's.
    mono_font: String,
    /// The iOS app's text scale, in percent of the system's (Dynamic Type)
    /// sizes: 85, 90, 100, 110, 120, 135 or 150 (for `set_text_scale`).
    text_scale: u16,
    /// `text_scale` as shown, e.g. `120%`.
    text_scale_text: String,
    /// The next smaller scale, null at the smallest (for `set_text_scale`).
    smaller: Option<u16>,
    /// The next larger scale, null at the largest.
    larger: Option<u16>,
    /// `text_scale` is 100: the text is the system's size.
    matches_system: bool,
}

/// `$.app.settings_info.text_size`: the text size, whatever its unit (points
/// on the Mac, percent of the system's sizes on iOS).
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct TextSizeData {
    /// As shown, e.g. `13 pt` or `120%`.
    pub text: String,
    /// The number in `text`.
    pub size: u16,
    /// The unit of `size`: `pt` or `percent`.
    pub unit: &'static str,
    /// There is a smaller size (`make_text_smaller` changes it).
    pub smaller: bool,
    /// There is a larger size (`make_text_bigger` changes it).
    pub larger: bool,
    /// It is the normal size (`make_text_normal_size` changes nothing).
    pub normal: bool,
}

/// A font of `$.app.settings_info.fonts`.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct FontOption {
    /// The family (`set_font`'s `value`); empty for the system's font.
    family: String,
    /// As shown: the family, or `System Font`.
    label: String,
}

/// The label of the system font among [`FontOption`]s.
pub const SYSTEM_FONT_LABEL: &str = "System Font";

impl SettingsData {
    /// The sheet with the text size `text_size` and the iOS text scale
    /// `text_scale` (one of [`TEXT_SCALES`]). `fonts` are the families
    /// to choose from besides the system's; `ui_font` and `mono_font` the families in use (`None`: the
    /// system's).
    pub fn new(
        text_size: TextSizeData,
        text_scale: u16,
        fonts: &[String],
        ui_font: Option<&str>,
        mono_font: Option<&str>,
    ) -> Self {
        let fonts = std::iter::once(FontOption {
            family: String::new(),
            label: SYSTEM_FONT_LABEL.to_owned(),
        })
        .chain(fonts.iter().map(|f| FontOption {
            family: f.clone(),
            label: f.clone(),
        }))
        .collect();
        SettingsData {
            text_size,
            fonts,
            ui_font: ui_font.unwrap_or_default().to_owned(),
            mono_font: mono_font.unwrap_or_default().to_owned(),
            text_scale,
            text_scale_text: format!("{text_scale}%"),
            smaller: next_text_scale(text_scale, false),
            larger: next_text_scale(text_scale, true),
            matches_system: text_scale == DEFAULT_TEXT_SCALE,
        }
    }
}

/// The unit of the text size a platform steps through with
/// `make_text_bigger` and `make_text_smaller`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TextUnit {
    /// Points of [`TEXT_SIZES`] (the Mac).
    #[default]
    Points,
    /// Percent of the system's sizes, of [`TEXT_SCALES`] (iOS).
    Percent,
}

/// The text size of `settings` as the Settings sheet shows it, in `unit`.
pub fn text_size_data(unit: TextUnit, settings: &AppSettings) -> TextSizeData {
    match unit {
        TextUnit::Percent => {
            let scale = settings.text_scale;
            TextSizeData {
                text: format!("{scale}%"),
                size: scale,
                unit: "percent",
                smaller: next_text_scale(scale, false).is_some(),
                larger: next_text_scale(scale, true).is_some(),
                normal: scale == DEFAULT_TEXT_SCALE,
            }
        }
        TextUnit::Points => {
            let size = settings.text_size;
            TextSizeData {
                text: format!("{size} pt"),
                size,
                unit: "pt",
                smaller: next_text_size(size, false).is_some(),
                larger: next_text_size(size, true).is_some(),
                normal: size == DEFAULT_TEXT_SIZE,
            }
        }
    }
}

/// The next text scale of [`TEXT_SCALES`] below (`bigger` false) or above
/// `scale`, if any.
pub fn next_text_scale(scale: u16, bigger: bool) -> Option<u16> {
    if bigger {
        TEXT_SCALES.iter().copied().find(|s| *s > scale)
    } else {
        TEXT_SCALES.iter().rev().copied().find(|s| *s < scale)
    }
}

/// `$.view.ui`.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct UiData {
    /// `ok` or `error`.
    status: String,
    /// Errors of the last failed load.
    errors: Vec<Problem>,
    #[serde(flatten)]
    plugins: PluginsData,
}

/// The plugins, in `$.view.ui`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
pub struct PluginsData {
    /// The plugins there are, in the order they load.
    pub plugins: Vec<PluginItem>,
    /// The folder they are in, for `app.fs`; null when the app was started
    /// with one plugin (`--ui PATH`).
    pub folder: Option<String>,
    /// None runs until Settings closes: the app was opened to mend them
    /// (`babysit://plugins`).
    pub paused: bool,
    /// Their copy in iCloud; null where the app keeps none (Linux, or
    /// plugins named with `--ui PATH`).
    pub sync: Option<PluginsSync>,
}

/// `$.view.ui.sync`: the Mac sends its plugins, an iPhone or iPad puts them
/// in place of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct PluginsSync {
    /// When the plugins last sent or received were sent.
    pub at_unix_ms: Option<u64>,
    /// Why they are not copied now.
    pub problem: Option<SyncProblem>,
}

/// `$.view.ui.sync.problem`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SyncProblem {
    /// This build may not use iCloud.
    Unavailable,
    /// The plugins are more than iCloud's store holds.
    TooLarge,
    /// A plugin's file, or what was received, cannot be read.
    Unreadable,
    /// This device could not write its files.
    NotSaved,
}

/// An element of `$.view.ui.plugins`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct PluginItem {
    /// Its file or folder, as in an error's `plugin`.
    pub name: String,
    /// False: turned off on this device (`disable_plugin`).
    pub on: bool,
    /// Its `.luau` files, as paths in `folder`. One, or those of a plugin
    /// that is a folder.
    pub files: Vec<String>,
}

impl UiData {
    /// The status after a load of `plugins` with `errors` (none: it loaded).
    pub fn new(errors: Vec<Problem>, plugins: PluginsData) -> Self {
        UiData {
            status: if errors.is_empty() { "ok" } else { "error" }.into(),
            errors,
            plugins,
        }
    }
}

// ---------------------------------------------------------------------------
// Shape

/// What a JSON Schema says a value looks like, as far as paths go.
#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    /// Any JSON (e.g. a raw record): paths below it are not checked.
    Any,
    /// A string, number or boolean (JSON Schema type names; `null` is
    /// allowed everywhere and left out).
    Leaf(BTreeSet<String>),
    /// An object with these keys. `kind`: the constant `kind` of a list
    /// item.
    Object {
        kind: Option<String>,
        fields: BTreeMap<String, Shape>,
    },
    /// An object with any keys (e.g. `$.input`).
    Map(Box<Shape>),
    Array(Box<Shape>),
    /// One of these (the kinds of a list item).
    Union(Vec<Shape>),
}

/// The shape of `$`.
pub fn shape() -> &'static Shape {
    static SHAPE: LazyLock<Shape> = LazyLock::new(|| {
        let schema = serde_json::to_value(schema_for!(DataModel)).expect("schema");
        Shape::from_schema(&schema)
    });
    &SHAPE
}

impl Shape {
    /// Builds the shape of a JSON Schema (with its `$defs`).
    pub fn from_schema(schema: &Value) -> Shape {
        let defs = schema
            .get("$defs")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        Self::build(schema, &defs, 0)
    }

    fn build(schema: &Value, defs: &Map<String, Value>, depth: usize) -> Shape {
        let Some(o) = schema.as_object() else {
            return Shape::Any;
        };
        if depth > 32 {
            return Shape::Any;
        }
        if let Some(r) = o.get("$ref").and_then(Value::as_str) {
            let name = r.rsplit('/').next().unwrap_or_default();
            return match defs.get(name) {
                Some(d) => Self::build(d, defs, depth + 1),
                None => Shape::Any,
            };
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(variants) = o.get(key).and_then(Value::as_array) {
                let mut shapes = Vec::new();
                for v in variants
                    .iter()
                    .filter(|v| v.get("type").and_then(Value::as_str) != Some("null"))
                {
                    match Self::build(v, defs, depth + 1) {
                        // A union of unions (a list item type made of
                        // other item types) is one union.
                        Shape::Union(inner) => shapes.extend(inner),
                        s => shapes.push(s),
                    }
                }
                let leaves =
                    !shapes.is_empty() && shapes.iter().all(|s| matches!(s, Shape::Leaf(_)));
                return match shapes.len() {
                    1 => shapes.remove(0),
                    _ if shapes.contains(&Shape::Any) => Shape::Any,
                    // Constants (an enum whose values are documented one
                    // by one): a leaf of their types.
                    _ if leaves => Shape::Leaf(
                        shapes
                            .into_iter()
                            .flat_map(|s| match s {
                                Shape::Leaf(types) => types,
                                _ => BTreeSet::new(),
                            })
                            .collect(),
                    ),
                    _ => Shape::Union(shapes),
                };
            }
        }
        let types: BTreeSet<String> = match o.get("type") {
            Some(Value::String(t)) => [t.clone()].into(),
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(Into::into).collect(),
            _ => BTreeSet::new(),
        };
        let types: BTreeSet<String> = types.into_iter().filter(|t| t != "null").collect();
        if let Some(props) = o.get("properties").and_then(Value::as_object) {
            let kind = props
                .get("kind")
                .and_then(|k| k.get("const").or_else(|| k.get("enum")?.get(0)))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let fields = props
                .iter()
                .map(|(k, v)| (k.clone(), Self::build(v, defs, depth + 1)))
                .collect();
            return Shape::Object { kind, fields };
        }
        if types.contains("array") {
            return Shape::Array(Box::new(match o.get("items") {
                Some(items) => Self::build(items, defs, depth + 1),
                None => Shape::Any,
            }));
        }
        if types.contains("object") {
            return match o.get("additionalProperties") {
                Some(v @ Value::Object(_)) => Shape::Map(Box::new(Self::build(v, defs, depth + 1))),
                _ => Shape::Any,
            };
        }
        if types.is_empty() {
            Shape::Any
        } else {
            Shape::Leaf(types)
        }
    }

    /// The field `key` of an object shape.
    pub fn field(&self, key: &str) -> Option<&Shape> {
        match self {
            Shape::Object { fields, .. } => fields.get(key),
            _ => None,
        }
    }

    /// The variants of a list item shape whose `kind` is `kind` (every
    /// variant for `*`).
    pub fn variants(&self, kind: &str) -> Vec<&Shape> {
        let all: Vec<&Shape> = match self {
            Shape::Union(v) => v.iter().collect(),
            other => vec![other],
        };
        all.into_iter()
            .filter(|s| {
                kind == "*" || matches!(s, Shape::Object { kind: Some(k), .. } if k == kind)
            })
            .collect()
    }
}

/// The key in `keys` closest to `key` (edit distance), if close enough to
/// be a likely typo.
pub fn nearest<'a>(key: &str, keys: &'a [String]) -> Option<&'a str> {
    let limit = (key.chars().count() / 3).max(2);
    keys.iter()
        .map(|k| (distance(key, k), k))
        .filter(|(d, _)| *d <= limit)
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| k.as_str())
}

/// Levenshtein distance.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::DATA_ROOTS;

    #[test]
    fn text_size_steps_and_how_the_settings_sheet_shows_them() {
        assert_eq!(next_text_size(13, true), Some(14));
        assert_eq!(next_text_size(13, false), Some(12));
        assert_eq!(next_text_size(16, true), Some(18));
        assert_eq!(next_text_size(20, true), None);
        assert_eq!(next_text_size(10, false), None);
        assert_eq!(clamp_text_size(50.), 20);
        assert_eq!(clamp_text_size(2.), 10);
        assert_eq!(clamp_text_size(f32::NAN), DEFAULT_TEXT_SIZE);
        let points = |text_size, text_scale| {
            let d = text_size_data(
                TextUnit::Points,
                &AppSettings {
                    text_size,
                    text_scale,
                    ..AppSettings::default()
                },
            );
            (d.text, d.smaller, d.larger, d.normal)
        };
        assert_eq!(points(13, 150), ("13 pt".into(), true, true, true));
        assert_eq!(points(20, 100), ("20 pt".into(), true, false, false));
        let d = text_size_data(
            TextUnit::Percent,
            &AppSettings {
                text_scale: 150,
                ..AppSettings::default()
            },
        );
        assert_eq!(
            (d.text.as_str(), d.larger, d.normal),
            ("150%", false, false)
        );
    }

    #[test]
    fn a_transfer_says_how_far_it_is() {
        let toast = |received, total| {
            let t = ViewNotice::downloading("a", Transfer { received, total }).toast("k");
            assert!(t.progress && t.has_bar);
            (t.notice.total, t.percent_text, t.fraction)
        };
        assert_eq!(toast(12_000_000, Some(48_000_000)).1, "25%");
        // No size (an older babysit), or a file that grew: what arrived.
        assert_eq!(toast(1_500, None), (None, "".into(), None));
        assert_eq!(toast(20, Some(10)), (None, "".into(), None));
        assert_eq!(toast(0, Some(0)).2, Some(1.));
    }

    /// Without Luau a notice still says what happened.
    #[test]
    fn a_notice_has_plain_words() {
        let plain = |n: ViewNotice| n.notice.plain();
        assert_eq!(
            plain(ViewNotice::file_failed(
                NoticeKind::DownloadFailed,
                "a.png",
                "no space"
            )),
            ("Download failed: a.png".into(), "no space".into())
        );
        assert_eq!(
            plain(ViewNotice::error("not sent")),
            ("not sent".into(), "".into())
        );
        let stopped = ViewNotice::of(NoticeKind::EngineStopped, ToastLevel::Error);
        assert_eq!(plain(stopped), ("Engine stopped".into(), "".into()));
    }

    #[test]
    fn data_roots_are_the_model_keys() {
        let Shape::Object { fields, .. } = shape() else {
            panic!("{:?}", shape())
        };
        let mut roots: Vec<&str> = DATA_ROOTS.to_vec();
        roots.sort_unstable();
        assert_eq!(fields.keys().map(String::as_str).collect::<Vec<_>>(), roots);
    }

    #[test]
    fn nearest_keys() {
        let keys: Vec<String> = ["can_stop", "can_abort", "connected"]
            .map(String::from)
            .to_vec();
        assert_eq!(nearest("can_stopp", &keys), Some("can_stop"));
        assert_eq!(nearest("conected", &keys), Some("connected"));
        assert_eq!(nearest("title", &keys), None);
    }
}
