//! The data model `$` that bindings read, and its shape.
//!
//! [`DataModel`] describes `$` for the JSON Schema (`x-data-model` in
//! `babysit-app schema`) and for the checker: [`shape`] turns its schema into
//! a [`Shape`], which [`super::check()`] resolves every `$.` and `item.`
//! path against. It is made of the types the engine builds `$` from
//! (`engine::data`, the transcript's `transcript::data` and the agent's
//! sections (`agent::AgentData`), the session list's
//! rows, the filter's and the log's data), so the schema is what the
//! engine serializes. `view`, which the window adds (the engine never
//! builds or sees it), is [`ViewData`], which the window serializes; only
//! `input` (the controls' values, by node id) is described here alone. A
//! test (`tests/data_model.rs`) checks the two against each other.
//!
//! List items carry a `kind` (the template `match.kind`): the item types
//! are unions of structs with a constant `kind` ([`const_str`]), so an
//! `item.` path resolves against the fields of the kinds its template
//! matches.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use schemars::{JsonSchema, schema_for};
use serde::Serialize;
use serde_json::{Map, Value};

use super::path::Segment;
use super::script::Problem;
use crate::engine::data::{CurrentData, DeckData, HiddenHostItem, ScreenData, SessionData};
use crate::filter::FilterData;
use crate::host_labels::HostItem;
use crate::sessions::{AnySessionRow, GroupBy, SidebarItem, SortBy};
use crate::tail::LogData;
use crate::transport::SessionRef;

/// Declares a unit type that serializes as the string `$value` and whose
/// schema is that constant: the `kind` of a list item (which templates
/// match on), and other fixed strings of `$`.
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
    /// `children` counted by kind, e.g. `4 agents, 1 process running`
    /// (agents: deck and pi RPC sessions; a kind with none is left out);
    /// empty without children.
    children_summary: String,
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
    /// unless the definition reads it (the control socket's clients get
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
    /// The window's own state: its toasts, the definition's load status and
    /// its size (set by the window; the engine never sees it).
    view: ViewData,
    /// While a `drop` action of a `pressable` runs: the template item of
    /// the `pressable` dropped on it (see its `drag`). Null otherwise.
    drag: Option<Value>,
}

/// `$.app`: what the engine keeps of the app besides sessions: the sheets
/// (one open at a time), the settings (saved in
/// `~/.config/babysit-app/state.json`) and the app update.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct AppData {
    /// The sheets, null while closed.
    pub sheets: SheetsData,
    /// The settings as saved.
    pub settings: AppSettings,
    /// A verified update of Babysit.app is ready (only when the app runs
    /// from its app bundle).
    pub update: Option<UpdateData>,
    /// A check the user asked for with Check for Updates… (app menu) and
    /// its result, null without one (and once a newer version is offered:
    /// then `update` shows it).
    pub update_check: Option<UpdateCheckData>,
}

/// `$.app.sheets`: the sheets, at most one open.
#[derive(Debug, Clone, Default, PartialEq, Serialize, JsonSchema)]
pub struct SheetsData {
    /// The new-session sheet is open (`begin_new_session`).
    pub new_session: Option<NewSessionData>,
    /// The Rename sheet is open (`begin_rename`).
    pub rename: Option<RenameData>,
    /// The Rename sheet of a host is open (`begin_rename_host`).
    pub rename_host: Option<RenameHostData>,
    /// The Section sheet is open: a new sidebar section
    /// (`begin_new_section`) or the rename of one
    /// (`begin_rename_section`).
    pub section: Option<SectionSheetData>,
    /// The Settings sheet is open (`show_settings`; babysit > Settings… on
    /// the Mac).
    pub settings: Option<SettingsData>,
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
    /// The definition's load status.
    pub ui: UiData,
    /// The window is on a touch screen (the iOS app): nothing shows on
    /// hover and there is no right click, so what the default definition
    /// puts there needs a visible control too.
    pub touch: bool,
    /// A touch window too narrow to show the session list beside the
    /// session (narrower than 700 pt): the session fills it and the list
    /// is a drawer over it.
    pub compact: bool,
    /// The session column (the node with id `main`) is drawn narrower
    /// than 600 pt, on any device (the Mac too): the default definition
    /// shows tools as icons instead of names.
    pub narrow: bool,
    /// How wide the session column is drawn, in points (null until it was).
    /// `ctx.view.at_least(600)` asks for a width without being drawn again
    /// at every change of it.
    pub width: Option<f32>,
    /// Hide the session list in the layout: `compact` (the window shows it
    /// in its drawer, `show_list` / `hide_list`). False elsewhere, so a
    /// definition read without `$.view` shows both.
    pub hide_list: bool,
}

/// How a toast looks and how long it stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToastLevel {
    /// Goes after about 4 s.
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
    /// `detail` of an error toast (empty otherwise), for a definition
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
}

impl ToastData {
    /// A toast `key` at `level` saying `title`.
    pub fn new(key: impl Into<String>, level: ToastLevel, title: impl Into<String>) -> Self {
        ToastData {
            key: key.into(),
            level,
            info: level == ToastLevel::Info,
            success: level == ToastLevel::Success,
            warning: level == ToastLevel::Warning,
            error: level == ToastLevel::Error,
            progress: level == ToastLevel::Progress,
            title: title.into(),
            detail: String::new(),
            error_detail: String::new(),
            secondary_detail: String::new(),
            fraction: None,
            percent_text: String::new(),
            has_bar: false,
            restart: false,
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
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
    pub level: ToastLevel,
    pub text: String,
    pub detail: String,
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

    /// `12.3 MB / 48.0 MB`, or `12.3 MB` without a known size.
    pub fn text(&self) -> String {
        let received = size_text(self.received);
        match self.total() {
            Some(total) => format!("{received} / {}", size_text(total)),
            None => received,
        }
    }
}

/// `bytes` in decimal units, as the Finder shows sizes.
fn size_text(bytes: u64) -> String {
    let b = bytes as f64;
    match bytes {
        0..1_000 => format!("{bytes} bytes"),
        // Up to what still rounds below 1000 KB (and 1000.0 MB).
        1_000..999_500 => format!("{:.0} KB", b / 1e3),
        999_500..999_950_000 => format!("{:.1} MB", b / 1e6),
        _ => format!("{:.2} GB", b / 1e9),
    }
}

impl ViewNotice {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_error(&self) -> bool {
        self.level == ToastLevel::Error
    }

    fn new(level: ToastLevel, text: impl Into<String>) -> Self {
        ViewNotice {
            level,
            text: text.into(),
            detail: String::new(),
            transfer: None,
        }
    }

    /// An informational notice saying `text`.
    pub fn info(text: impl Into<String>) -> Self {
        Self::new(ToastLevel::Info, text)
    }

    /// Something done (a download finished).
    pub fn success(text: impl Into<String>) -> Self {
        Self::new(ToastLevel::Success, text)
    }

    /// Something under way (an upload), until its result replaces it.
    pub fn progress(text: impl Into<String>) -> Self {
        Self::new(ToastLevel::Progress, text)
    }

    /// A download under way, `transfer` far.
    pub fn transfer(text: impl Into<String>, transfer: Transfer) -> Self {
        ViewNotice {
            detail: transfer.text(),
            transfer: Some(transfer),
            ..Self::progress(text)
        }
    }

    /// An error notice saying `text`.
    pub fn error(text: impl Into<String>) -> Self {
        Self::new(ToastLevel::Error, text)
    }

    /// An error saying `text`, with why as its detail.
    pub fn error_with(text: impl Into<String>, detail: impl Into<String>) -> Self {
        ViewNotice {
            detail: detail.into(),
            ..Self::new(ToastLevel::Error, text)
        }
    }

    /// Its toast, keyed `key`.
    pub fn toast(&self, key: impl Into<String>) -> ToastData {
        let toast = ToastData::new(key, self.level, &self.text).with_detail(&self.detail);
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
        let v = &self.version;
        match self.state.as_str() {
            "ready" => ToastData::new(
                "update",
                ToastLevel::Success,
                format!("Babysit {v} is ready"),
            )
            .with_restart(),
            "installing" => ToastData::new(
                "update",
                ToastLevel::Progress,
                format!("Installing Babysit {v}…"),
            ),
            _ => ToastData::new(
                "update",
                ToastLevel::Error,
                format!("Babysit {v} could not be installed"),
            )
            .with_detail(self.error.clone().unwrap_or_default())
            .with_restart(),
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
        let version = self.version.as_deref().unwrap_or_default();
        let key = "update-check";
        match self.state.as_str() {
            "checking" => ToastData::new(key, ToastLevel::Progress, "Checking for Updates…"),
            "downloading" => ToastData::new(
                key,
                ToastLevel::Progress,
                format!("Downloading Babysit {version}…"),
            )
            .with_bar(self.fraction),
            "verifying" => ToastData::new(
                key,
                ToastLevel::Progress,
                format!("Verifying Babysit {version}…"),
            ),
            "up_to_date" => ToastData::new(
                key,
                ToastLevel::Success,
                format!("Babysit {version} is up to date"),
            ),
            _ => ToastData::new(key, ToastLevel::Error, "Could not check for updates")
                .with_detail(self.error.clone().unwrap_or_default()),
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

/// `$.app.sheets.section`.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct SectionSheetData {
    /// The section being renamed, null for a new one.
    section: Option<String>,
    /// A new section, not a rename (`section` is null).
    new: bool,
    /// The section's name now (empty for a new one).
    name: String,
    /// The session a new section takes (`begin_new_section` from a
    /// session), null without one.
    host: Option<String>,
    id: Option<String>,
}

impl SectionSheetData {
    /// The sheet renaming `section`, named `name` now, or making a new
    /// one (no `section`) that takes `session`.
    pub fn new(
        section: Option<&str>,
        name: Option<&str>,
        session: Option<&crate::transport::SessionRef>,
    ) -> Self {
        SectionSheetData {
            section: section.map(str::to_owned),
            new: section.is_none(),
            name: name.unwrap_or_default().to_owned(),
            host: session.map(|s| s.host.clone()),
            id: session.map(|s| s.id.clone()),
        }
    }
}

/// `$.app.sheets.rename_host`.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct RenameHostData {
    /// The host being renamed.
    host: String,
    /// Its own name (`This Mac`, node name, ...).
    name: String,
    /// The name the app shows now: `custom_label`, else `name`.
    label: String,
    /// Its label (`begin_rename_host`'s `label`), null
    /// without one.
    custom_label: Option<String>,
}

impl RenameHostData {
    /// The sheet renaming `host`, named `custom_label` by the user now.
    pub fn new(host: &str, custom_label: Option<String>) -> Self {
        let name = crate::sessions::host_name(host);
        RenameHostData {
            host: host.to_owned(),
            label: custom_label.clone().unwrap_or_else(|| name.clone()),
            name,
            custom_label,
        }
    }
}

/// `$.app.sheets.rename`.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct RenameData {
    /// The session being renamed.
    host: String,
    id: String,
    /// Its title, else its id.
    label: String,
    /// Its title (`begin_rename`'s `title`), null without one.
    title: Option<String>,
}

impl RenameData {
    /// The sheet renaming `session`, whose title is `title`.
    pub fn new(session: &SessionRef, title: Option<String>) -> Self {
        RenameData {
            host: session.host.clone(),
            id: session.id.clone(),
            label: title.clone().unwrap_or_else(|| session.id.clone()),
            title,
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

/// `$.app.sheets.settings`: the Settings sheet, on the Mac and on iOS.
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

/// `$.app.sheets.settings.text_size`: the text size, whatever its unit (points
/// on the Mac, percent of the system's sizes on iOS).
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct TextSizeData {
    /// As shown, e.g. `13 pt` or `120%`.
    pub text: String,
    /// There is a smaller size (`make_text_smaller` changes it).
    pub smaller: bool,
    /// There is a larger size (`make_text_bigger` changes it).
    pub larger: bool,
    /// It is the normal size (`make_text_normal_size` changes nothing).
    pub normal: bool,
}

/// A font of `$.app.sheets.settings.fonts`.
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
                smaller: next_text_scale(scale, false).is_some(),
                larger: next_text_scale(scale, true).is_some(),
                normal: scale == DEFAULT_TEXT_SCALE,
            }
        }
        TextUnit::Points => {
            let size = settings.text_size;
            TextSizeData {
                text: format!("{size} pt"),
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
}

impl UiData {
    /// The status after a load with `errors` (none: it loaded).
    pub fn new(errors: Vec<Problem>) -> Self {
        UiData {
            status: if errors.is_empty() { "ok" } else { "error" }.into(),
            errors,
        }
    }
}

/// The field of a list item that a template's `match.type` is compared
/// with, by the item's kind: the record type of a `raw` item, the role of
/// a `message` and the tool name of a `tool`. Items of other kinds have
/// none, so a `type` never matches them.
pub fn type_field(kind: &str) -> Option<&'static str> {
    match kind {
        "raw" => Some("type"),
        "message" => Some("role"),
        "tool" => Some("tool_name"),
        _ => None,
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

static ANY: Shape = Shape::Any;

/// The shape of `$`.
pub fn shape() -> &'static Shape {
    static SHAPE: LazyLock<Shape> = LazyLock::new(|| {
        let schema = serde_json::to_value(schema_for!(DataModel)).expect("schema");
        Shape::from_schema(&schema)
    });
    &SHAPE
}

/// Why a path does not resolve.
#[derive(Debug, Clone, PartialEq)]
pub struct Miss {
    /// The segments that resolved (the parent of the missing one).
    pub resolved: usize,
    pub reason: MissReason,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MissReason {
    /// No such key; the keys there are.
    UnknownKey { key: String, keys: Vec<String> },
    /// A key on a list, or an index on an object.
    WrongSegment { expected: &'static str },
    /// A segment below a string, number or boolean.
    Scalar,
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

    /// The item shape of a list shape (`Any` for anything else).
    pub fn items(&self) -> &Shape {
        match self {
            Shape::Array(items) => items,
            _ => &ANY,
        }
    }

    /// The shape at `segments` below this one, if they resolve (`Any`
    /// below `Any`; the first variant that resolves in a union).
    pub fn at(&self, segments: &[Segment]) -> Option<&Shape> {
        let Some((seg, rest)) = segments.split_first() else {
            return Some(self);
        };
        match (self, seg) {
            (Shape::Any, _) => Some(&ANY),
            (Shape::Object { fields, .. }, Segment::Key(k)) => fields.get(k)?.at(rest),
            (Shape::Map(inner), Segment::Key(_)) | (Shape::Array(inner), Segment::Index(_)) => {
                inner.at(rest)
            }
            (Shape::Union(variants), _) => variants.iter().find_map(|v| v.at(segments)),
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

    /// Resolves `segments` below this shape.
    pub fn resolve(&self, segments: &[Segment]) -> Result<(), Miss> {
        self.resolve_from(segments, 0)
    }

    fn resolve_from(&self, segments: &[Segment], at: usize) -> Result<(), Miss> {
        let Some(seg) = segments.get(at) else {
            return Ok(());
        };
        let miss = |reason| {
            Err(Miss {
                resolved: at,
                reason,
            })
        };
        match (self, seg) {
            (Shape::Any, _) => Ok(()),
            (Shape::Leaf(_), _) => miss(MissReason::Scalar),
            (Shape::Object { fields, .. }, Segment::Key(k)) => match fields.get(k) {
                Some(s) => s.resolve_from(segments, at + 1),
                None => miss(MissReason::UnknownKey {
                    key: k.clone(),
                    keys: fields.keys().cloned().collect(),
                }),
            },
            (Shape::Object { .. } | Shape::Map(_), Segment::Index(_)) => {
                miss(MissReason::WrongSegment { expected: "a key" })
            }
            (Shape::Map(inner), Segment::Key(_)) => inner.resolve_from(segments, at + 1),
            (Shape::Array(inner), Segment::Index(_)) => inner.resolve_from(segments, at + 1),
            (Shape::Array(_), Segment::Key(_)) => miss(MissReason::WrongSegment {
                expected: "an index `[n]`",
            }),
            (Shape::Union(variants), _) => {
                let mut misses = Vec::new();
                for v in variants {
                    match v.resolve_from(segments, at) {
                        Ok(()) => return Ok(()),
                        Err(m) => misses.push(m),
                    }
                }
                Err(merge(misses).unwrap_or(Miss {
                    resolved: at,
                    reason: MissReason::Scalar,
                }))
            }
        }
    }
}

/// The shape at `segments` in the first of `shapes` where they resolve.
pub fn at<'a>(shapes: &[&'a Shape], segments: &[Segment]) -> Option<&'a Shape> {
    shapes.iter().find_map(|s| s.at(segments))
}

/// The item shapes of the lists in `$` whose items have a `kind` (the
/// lists templates render: transcript items, session rows, log lines).
pub fn list_items() -> &'static [&'static Shape] {
    static LISTS: LazyLock<Vec<&'static Shape>> = LazyLock::new(|| {
        let mut out = Vec::new();
        collect_lists(shape(), &mut out);
        out
    });
    &LISTS
}

fn collect_lists(s: &'static Shape, out: &mut Vec<&'static Shape>) {
    match s {
        Shape::Array(items) => {
            let kinded = items
                .variants("*")
                .iter()
                .any(|v| matches!(v, Shape::Object { kind: Some(_), .. }));
            if kinded {
                out.push(items);
            }
            collect_lists(items, out);
        }
        Shape::Object { fields, .. } => fields.values().for_each(|f| collect_lists(f, out)),
        Shape::Map(inner) => collect_lists(inner, out),
        Shape::Union(variants) => variants.iter().for_each(|v| collect_lists(v, out)),
        Shape::Any | Shape::Leaf(_) => {}
    }
}

/// Resolves `segments` against any of `shapes`: the first that resolves
/// wins; else the miss that got furthest (unknown keys merged).
pub fn resolve_any(shapes: &[&Shape], segments: &[Segment]) -> Result<(), Miss> {
    let mut misses = Vec::new();
    for s in shapes {
        match s.resolve(segments) {
            Ok(()) => return Ok(()),
            Err(m) => misses.push(m),
        }
    }
    match merge(misses) {
        Some(m) => Err(m),
        None => Ok(()),
    }
}

/// The miss that resolved most segments; unknown-key misses at the same
/// depth merge their keys.
fn merge(misses: Vec<Miss>) -> Option<Miss> {
    let deepest = misses.iter().map(|m| m.resolved).max()?;
    let mut at: Vec<Miss> = misses
        .into_iter()
        .filter(|m| m.resolved == deepest)
        .collect();
    let mut keys = BTreeSet::new();
    let mut key = None;
    for m in &at {
        if let MissReason::UnknownKey { key: k, keys: ks } = &m.reason {
            key = Some(k.clone());
            keys.extend(ks.iter().cloned());
        }
    }
    Some(match key {
        Some(key) => Miss {
            resolved: deepest,
            reason: MissReason::UnknownKey {
                key,
                keys: keys.into_iter().collect(),
            },
        },
        None => at.remove(0),
    })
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
    use crate::ui::path::Path;

    fn resolve(path: &str) -> Result<(), Miss> {
        let p = Path::parse(path).unwrap();
        shape().resolve(&p.segments)
    }

    #[test]
    fn a_transfer_says_how_far_it_is() {
        let toast = |received, total| {
            let t = ViewNotice::transfer("Downloading a…", Transfer { received, total }).toast("k");
            assert!(t.progress && t.has_bar);
            (t.secondary_detail, t.percent_text, t.fraction)
        };
        assert_eq!(toast(12_340_000, Some(48_000_000)).0, "12.3 MB / 48.0 MB");
        assert_eq!(toast(12_000_000, Some(48_000_000)).1, "25%");
        // No size (an older babysit), or a file that grew: what arrived.
        assert_eq!(toast(1_500, None), ("2 KB".into(), "".into(), None));
        assert_eq!(toast(20, Some(10)), ("20 bytes".into(), "".into(), None));
        assert_eq!(toast(0, Some(0)).2, Some(1.));
        assert_eq!(size_text(999_499), "999 KB");
        assert_eq!(size_text(999_500), "1.0 MB");
        assert_eq!(size_text(999_950_000), "1.00 GB");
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
    fn paths_resolve_through_lists_options_and_kinds() {
        for ok in [
            "$.session.can_stop",
            "$.current.prepended",
            "$.current.items[0].tool_name",
            "$.current.items[0].result.content",
            "$.current.pi.state.model.id",
            "$.sessions[0].collapsed",
            "$.sessions[0].raw.cmd",
            "$.deck.notices[0].text",
            "$.app.sheets.rename.title",
            "$.view.toasts[0].percent_text",
            "$.session.connection_note",
            "$.deck.confirm_stop.kind",
            "$.filter.host_items[1].checked",
            "$.input.anything",
            "$.log.lines[3].text",
            "$.view.ui.errors[0].plugin",
            "$.actions.send_prompt.enabled",
            "$.actions.stop_session.reason",
        ] {
            assert_eq!(resolve(ok), Ok(()), "{ok}");
        }
        let unknown = |path: &str| match resolve(path) {
            Err(Miss {
                reason: MissReason::UnknownKey { key, keys },
                resolved,
            }) => {
                let near = nearest_owned(&key, &keys);
                (resolved, key, near)
            }
            other => panic!("{path}: {other:?}"),
        };
        assert_eq!(
            unknown("$.session.can_stopp"),
            (1, "can_stopp".into(), Some("can_stop".into()))
        );
        assert_eq!(
            unknown("$.actions.send_promt.enabled"),
            (1, "send_promt".into(), Some("send_prompt".into()))
        );
        assert_eq!(
            unknown("$.current.items[0].tool_nam"),
            (3, "tool_nam".into(), Some("tool_name".into()))
        );
        assert!(matches!(
            resolve("$.session.id.x"),
            Err(Miss {
                reason: MissReason::Scalar,
                resolved: 2
            })
        ));
        assert!(matches!(
            resolve("$.hosts.first"),
            Err(Miss {
                reason: MissReason::WrongSegment { .. },
                ..
            })
        ));
        // Item kinds.
        let items = shape()
            .field("current")
            .unwrap()
            .field("items")
            .unwrap()
            .items();
        assert_eq!(
            list_items().len(),
            4,
            "transcript, sessions, all sessions, log lines"
        );
        let tool = items.variants("tool");
        assert_eq!(tool.len(), 1);
        let seg = |p: &str| Path::parse(p).unwrap().segments;
        assert_eq!(resolve_any(&tool, &seg("item.tool_name")), Ok(()));
        assert!(resolve_any(&tool, &seg("item.thinking")).is_err());
        assert_eq!(
            resolve_any(&items.variants("*"), &seg("item.thinking")),
            Ok(())
        );
        assert!(items.variants("nope").is_empty());
    }

    fn nearest_owned(key: &str, keys: &[String]) -> Option<String> {
        nearest(key, keys).map(str::to_owned)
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
