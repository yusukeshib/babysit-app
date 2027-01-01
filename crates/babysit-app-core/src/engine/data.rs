//! The data model `$`, built from typed structs.
//!
//! Each top-level key ([`DATA_KEYS`]) is built from a struct that derives
//! `Serialize` and `JsonSchema`; the data model schema
//! ([`crate::ui::data::DataModel`]) is made of the same types, so the two
//! cannot differ. Building `$` whole ([`Engine::data`]) is the reference
//! publishing must equal (see [`super::publish`]).

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use super::open::{Body, OpenSession, ProcessView};

/// What `$.log` changes with: its lines' revision, where they start and
/// whether earlier output is loading.
pub(super) type LogRevision = ((u64, u64), Option<u64>, bool);
use super::protocol::{EngineNotice, Status};
use super::stale::updated_text;
use super::{Connection, Engine, Options, SessionHeader, View};
use crate::agent::{AgentData, SessionClass};
use crate::driver::{ConnState, NoticeLevel, exit_text};
use crate::screen::Screen;
use crate::sessions::{self, SessionKind};
use crate::tail::LogData;
use crate::transcript::Transcript;
use crate::transcript::data::ItemData;
use crate::transport::{SessionInfo, SessionRef, SessionState};
use crate::ui::DataUses;
use crate::ui::data::const_str;

/// The top-level keys of the data model, in order (see [`Engine::key_value`]).
pub(super) const DATA_KEYS: [&str; 21] = [
    "session",
    "current",
    "children",
    "sessions",
    "all_sessions",
    "group_by",
    "group_by_host",
    "group_by_kind",
    "group_by_parent",
    "sort_by",
    "sort_by_label",
    "filter",
    "log",
    "screen",
    "hosts",
    "host_items",
    "hidden_hosts",
    "deck",
    "outbox",
    "actions",
    "app",
];

/// The data model of a session shown without an engine (`ui render`):
/// `connection` with `transcript`, and the session list `sessions`, with
/// the optional fields in `uses`.
pub fn render_data(
    connection: Connection,
    transcript: Transcript,
    sessions: Option<Vec<SessionInfo>>,
    uses: DataUses,
) -> Value {
    // A preview: `$.actions` as the app would have them for this session,
    // although this engine has neither a transport nor a driver.
    let engine = Engine::new(
        None,
        Options {
            preview: true,
            ..Options::default()
        },
    );
    let mut e = engine.borrow_mut();
    let open = OpenSession::detached(connection, transcript);
    e.shown = Some(open.session.clone());
    e.conns.insert(open.session.clone(), open);
    if let Some(rows) = sessions {
        e.set_sessions(
            rows.into_iter().map(Arc::new).collect(),
            true,
            &Default::default(),
        );
    }
    e.data_with(uses)
}

/// `$.session`: the open session.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SessionData {
    /// A session is open.
    open: bool,
    /// The host as the app names it: the name the user gave it, else its
    /// own (`This Mac`, node name, ...; see `$.host_items`).
    host_label: String,
    /// The agent's name: `pi` (agents and subagents alike: the header
    /// looks the same whether the app controls the session or only reads
    /// it; the composer area says which), `Claude`, or `process`.
    kind_label: &'static str,
    /// The transcript view is shown and its history has loaded.
    show_transcript: bool,
    /// Stop applies (running, no confirmation pending).
    can_stop: bool,
    /// The open session has not exited (connecting, live or reconnecting).
    running: bool,
    /// Synced and attached to a deck session that runs: commands can be
    /// sent (status `live`). A controlled Claude session (keyed sends
    /// only) is connected while its output is read live.
    connected: bool,
    /// `writable` but not `connected` (connecting, reconnecting, or an
    /// engine that only observes): the composer shows; prompts and dialog
    /// answers wait in the outbox (`$.actions.send_prompt`), and live-only commands
    /// (Interrupt) cannot be sent.
    disconnected: bool,
    /// The output stream is attached (any kind; `connected` also needs
    /// `writable`).
    live: bool,
    /// Status flags, one per status, for conditions.
    connecting: bool,
    /// A read-only session's history is still being read.
    loading: bool,
    reconnecting: bool,
    exited: bool,
    /// Connected and an extension dialog waits for the user's answer
    /// (its session row's `needs_attention`).
    needs_attention: bool,
    /// agent, subagent or process (empty when none is open).
    kind: &'static str,
    /// A session the app controls (a deck session, or a Claude session
    /// babysit runs directly with stream-json input) that has not ended:
    /// prompts, and what else its agent takes (abort, dialogs), while
    /// `connected`. False once it exited or its row says it ended
    /// (killed, dead): such a session is replayed from its output, never
    /// `connected`, and shows no composer.
    writable: bool,
    /// The app only reads this session (a subagent, a process, or an
    /// agent it does not control).
    read_only: bool,
    /// The open session is a process (Log and Screen views).
    is_process: bool,
    /// transcript (agent, subagent), log or screen (process).
    view: View,
    /// One flag per view.
    view_transcript: bool,
    view_log: bool,
    view_screen: bool,
    /// `Stop`, or `Confirm Stop` while a Stop of this session waits for
    /// its confirmation (`$.deck.confirm_stop`).
    stop_label: &'static str,
    /// `local`, an SSH destination, or `ts://<name>` (empty when none is open).
    host: String,
    /// babysit session id (empty when none is open).
    id: String,
    /// none, connecting, loading (a read-only backlog is being read),
    /// live, reconnecting, exited, error.
    status: Status,
    /// Human-readable status, e.g. `reconnecting…`,
    /// `loading history… 40%` or `session exited (killed, exit code 143)`.
    status_text: String,
    /// The connection at a glance, one flag at a time (none with no
    /// session open): it works (`live`, `loading`), it is being made
    /// (`connecting`, `reconnecting`), it failed (`error`), or the
    /// session ended (`exited`). The default layout draws them as a
    /// green, a pulsing orange, a red and a gray dot.
    link_live: bool,
    link_waiting: bool,
    link_failed: bool,
    link_ended: bool,
    /// How much of the history is read, in percent, while `loading`.
    loading_percent: Option<u64>,
    /// How old what the session shows is, as `stale_text` says it, in
    /// seconds: whole minutes under an hour, whole hours under a day, then
    /// whole days; absent while `stale_text` is empty.
    stale_secs: Option<u64>,
    /// How old what the session shows is while its connection does not
    /// work (reconnecting, connecting again, error) after it worked:
    /// `updated 3 min ago`, `updated 2 h ago`, from when it was last known
    /// to work (or, for a transcript kept since it was switched away from,
    /// when that was). Empty while it works, under a minute after, before
    /// it ever worked and once the session exited.
    stale_text: String,
    /// How the connection is doing while it does not work yet, e.g.
    /// `status failed, retrying: …` or `commands unanswered after 5.0 s;
    /// sending them again`; empty once it is live (and otherwise). The
    /// connection's state is `status_text`; neither goes in the
    /// transcript.
    connection_note: String,
    /// The prompts and dialog answers on their way to this session (the
    /// outbox), in order: queued, being sent, written to pi and not yet
    /// accepted by it, or failed. One leaves when pi accepts it (pi's own
    /// user message replaces it in the transcript) or it is cancelled.
    outbox: Vec<super::outbox::OutboxItemData>,
    /// Byte offset read so far.
    offset: u64,
    /// reconnecting: the offset it resumes from.
    reconnect_offset: Option<u64>,
    /// exited: babysit state and exit code.
    exit_state: Option<String>,
    exit_code: Option<i64>,
    /// error: what failed (status or attach).
    error: Option<String>,
    /// The open session's title from its list row, null without one.
    title: Option<String>,
    /// The title, else the id (empty when none is open).
    label: String,
    /// The command line it runs, from its list row, in full on one line
    /// (an exec wrapper left out); empty when unknown.
    command: String,
    /// The directory the command started in (babysit 0.26.0), null when
    /// babysit does not say.
    cwd: Option<String>,
    /// The collapsibles of this session's page (those with `remember`)
    /// the user opened (true) or closed (false), by node id; saved in the
    /// state file (`set_collapsible`).
    collapsibles: std::collections::BTreeMap<String, bool>,
}

fn stop_label(pending: bool) -> &'static str {
    if pending { "Confirm Stop" } else { "Stop" }
}

impl SessionData {
    /// No session is open.
    fn closed() -> Self {
        Self {
            open: false,
            host_label: String::new(),
            kind_label: "",
            show_transcript: false,
            can_stop: false,
            running: false,
            connected: false,
            disconnected: false,
            live: false,
            connecting: false,
            loading: false,
            reconnecting: false,
            exited: false,
            needs_attention: false,
            kind: "",
            writable: false,
            read_only: false,
            is_process: false,
            view: View::Transcript,
            view_transcript: true,
            view_log: false,
            view_screen: false,
            stop_label: stop_label(false),
            host: String::new(),
            id: String::new(),
            status: Status::None,
            status_text: String::new(),
            link_live: false,
            link_waiting: false,
            link_failed: false,
            link_ended: false,
            loading_percent: None,
            stale_secs: None,
            stale_text: String::new(),
            connection_note: String::new(),
            outbox: Vec::new(),
            offset: 0,
            reconnect_offset: None,
            exit_state: None,
            exit_code: None,
            error: None,
            title: None,
            label: String::new(),
            command: String::new(),
            cwd: None,
            collapsibles: Default::default(),
        }
    }
}

impl Connection {
    /// The status and its text.
    pub(super) fn status(&self) -> (Status, String) {
        match &self.state {
            ConnState::Connecting => (Status::Connecting, "connecting…".to_owned()),
            ConnState::Live => match self.loading_percent() {
                Some(p) => (Status::Loading, format!("loading history… {p}%")),
                None => (Status::Live, "live".to_owned()),
            },
            ConnState::Reconnecting { .. } => (Status::Reconnecting, "reconnecting…".to_owned()),
            ConnState::Exited(s) => (Status::Exited, format!("session {}", exit_text(s))),
            ConnState::Error(e) => (Status::Error, format!("error: {e}")),
        }
    }

    /// `$.session` (without the title, which comes from the list row).
    /// `ended`: the session's row says it ended.
    fn data(&self, view: View, stop_pending: bool, ended: bool) -> SessionData {
        let (status, status_text) = self.status();
        let (exit_state, exit_code) = match &self.state {
            ConnState::Exited(s) => (
                Some(match &s.state {
                    SessionState::Running => "running".to_owned(),
                    SessionState::Stopped(x) => x.clone(),
                }),
                s.exit_code,
            ),
            _ => (None, None),
        };
        let live = self.is_live();
        let exited = status == Status::Exited;
        // A session the app controls, while it runs. Commands can be sent
        // only while it is `connected` (the composer shows why it is
        // disabled while connecting or reconnecting); a deck session that
        // no longer runs is replayed read-only and has no composer. One
        // taking keyed sends only is connected while its output is read.
        let class = self.class;
        let writable = class.controlled() && !exited && !ended;
        let connected = writable && live && (self.control || self.keyed);
        SessionData {
            open: true,
            // Named as the app names the host by `Engine::session_data`.
            host_label: sessions::host_name(&self.host),
            kind_label: class.label(),
            show_transcript: view == View::Transcript && status != Status::Loading,
            // Not from a guard: about the open session (`stop_session`
            // names its session, and its guard is the same for every
            // one). An element that runs `stop_session` is disabled
            // besides while `$.actions.stop_session` is not enabled.
            can_stop: !exited && !stop_pending,
            running: !exited,
            connected,
            disconnected: writable && !connected,
            live,
            connecting: status == Status::Connecting,
            loading: status == Status::Loading,
            reconnecting: status == Status::Reconnecting,
            exited,
            // By `Engine::session_data`.
            needs_attention: false,
            kind: self.kind().as_str(),
            writable,
            read_only: !class.controlled(),
            is_process: class == SessionClass::Process,
            view,
            view_transcript: view == View::Transcript,
            view_log: view == View::Log,
            view_screen: view == View::Screen,
            stop_label: stop_label(stop_pending),
            host: self.host.clone(),
            id: self.id.clone(),
            link_live: matches!(status, Status::Live | Status::Loading),
            link_waiting: matches!(status, Status::Connecting | Status::Reconnecting),
            link_failed: status == Status::Error,
            link_ended: status == Status::Exited,
            status,
            status_text,
            loading_percent: match status {
                Status::Loading => self.loading_percent(),
                _ => None,
            },
            stale_secs: None,
            stale_text: String::new(),
            connection_note: self.note.clone().unwrap_or_default(),
            outbox: Vec::new(),
            offset: self.offset,
            reconnect_offset: match &self.state {
                ConnState::Reconnecting { offset } => Some(*offset),
                _ => None,
            },
            exit_state,
            exit_code,
            error: match &self.state {
                ConnState::Error(e) => Some(e.clone()),
                _ => None,
            },
            title: None,
            label: String::new(),
            command: String::new(),
            cwd: None,
            collapsibles: Default::default(),
        }
    }
}

const_str!(EarlierKey = "earlier");

/// `$.current.items` has a row for `item`: every item but what the
/// agent's interface does not display ([`crate::transcript::Item::quiet`])
/// while the user leaves that out (`quiet_shown` false, the default).
pub(super) fn shows(item: &crate::transcript::Item, quiet_shown: bool) -> bool {
    quiet_shown || !item.quiet()
}

/// `$.current`: the open session's transcript.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CurrentData<'a> {
    /// Transcript items. A transcript that does not start at the beginning
    /// of the output has an `earlier` row first. Keys stay the
    /// same when earlier output is loaded.
    items: Vec<Row<'a>>,
    /// A run is active (between agent_start and agent_settled).
    streaming: bool,
    /// What the transcript's agent shows besides its items: `state`,
    /// `stats`, `footer`, `model_settings`, and the agent's own `pi` or
    /// `claude` section (see [`AgentData`]).
    #[serde(flatten)]
    agent: AgentData<'a>,
    /// How far the items moved down in `items` since the session opened,
    /// by loading earlier output (negative when only the `earlier` row
    /// went): clients keep their scroll position with it.
    prepended: i64,
    /// `items` has the rows of what the agent's interface does not
    /// display (a `display: false` message, records it does not show):
    /// the user's choice (`show_quiet_records`), off by default.
    quiet_shown: bool,
}

/// A row of `$.current.items`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum Row<'a> {
    Earlier(EarlierRow),
    Item(ItemData<'a>),
}

/// Output not loaded yet before a transcript (the first item; loaded when
/// scrolled to).
#[derive(Debug, Serialize, JsonSchema)]
pub struct EarlierRow {
    /// Always `earlier`.
    key: EarlierKey,
    kind: EarlierKey,
    /// The earlier output is being read.
    loading: bool,
}

/// `$.screen`: the open process session's Screen view.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenData<'a> {
    /// The screen as text (trailing blank rows removed).
    text: String,
    cols: usize,
    rows: usize,
    seq: Option<u64>,
    hash: Option<&'a str>,
    alternate: bool,
    /// A screenshot has arrived.
    loaded: bool,
    /// The last screenshot failed.
    error: Option<&'a str>,
}

impl<'a> ScreenData<'a> {
    fn new(screen: Option<&'a Screen>, error: Option<&'a str>) -> Self {
        Self {
            text: screen.map(Screen::text).unwrap_or_default(),
            cols: screen.map_or(0, |s| s.cols),
            rows: screen.map_or(0, |s| s.rows),
            seq: screen.and_then(|s| s.seq),
            hash: screen.and_then(|s| s.hash.as_deref()),
            alternate: screen.is_some_and(|s| s.alternate),
            loaded: screen.is_some(),
            error,
        }
    }
}

/// A started action in progress (`$.deck.busy_with`).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct Started {
    /// Which action.
    pub(super) kind: StartedKind,
    /// The host it is on, as babysit names it.
    pub(super) host: String,
    /// `start`: the agent it starts, e.g. `pi`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) agent: Option<&'static str>,
    /// `stop`: the session it stops.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum StartedKind {
    /// A session is being started.
    Start,
    /// A session is being stopped.
    Stop,
    /// A host that is not followed yet is asked for its sessions.
    Connect,
}

impl Started {
    pub(super) fn new(kind: StartedKind, host: &str) -> Self {
        Self {
            kind,
            host: host.to_owned(),
            agent: None,
            id: None,
        }
    }

    /// It in plain words (`$.deck.busy`, and why another action is
    /// refused, which the CLI prints too).
    pub(super) fn text(&self) -> String {
        let host = &self.host;
        match self.kind {
            StartedKind::Start => {
                format!("starting {} on {host}…", self.agent.unwrap_or("a session"))
            }
            StartedKind::Stop => {
                format!("stopping {} on {host}…", self.id.as_deref().unwrap_or(""))
            }
            StartedKind::Connect => format!("connecting to {host}…"),
        }
    }
}

/// `$.deck`: the session list's and the actions' status.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DeckData<'a> {
    /// Hosts whose session list is unreachable, with why (their last rows
    /// are kept).
    list_error: Option<&'a str>,
    /// `babysit hosts` failed (the last hosts are kept; at first only
    /// `local`).
    hosts_error: Option<&'a str>,
    /// Every known host (`local` and `babysit hosts`) has reported its list
    /// or an error at least once. A host's list holds the sessions that
    /// have not finished (and those that ended while it was followed);
    /// the others are read when needed (see `ended_loading`).
    list_loaded: bool,
    /// The list is loaded, the filter shows ended sessions, and some
    /// host's are still being read (each host's are read once, when first
    /// needed).
    ended_loading: bool,
    /// How old the rows are, as `list_stale_text` says it, in seconds:
    /// whole minutes under an hour, whole hours under a day, then whole
    /// days; absent while `list_stale_text` is empty.
    list_stale_secs: Option<u64>,
    /// While the list has rows but no host's list is followed (every
    /// stream failed): how old the rows are, from when a host's list was
    /// last known to be followed, e.g. `list updated 3 min ago` (the
    /// default layout puts a red dot before it).
    /// Empty otherwise.
    list_stale_text: String,
    /// A started action is in progress (e.g. starting a session).
    busy: Option<String>,
    /// What `busy` says: which action, and of what.
    busy_with: Option<&'a Started>,
    /// The outcomes of the user's actions (started, stopped, a failure),
    /// newest first, at most 3, until dismissed (`dismiss_toast`); the
    /// window shows them as toasts in `$.view.toasts`.
    notices: Vec<NoticeData<'a>>,
    /// A Stop waiting for its confirming click.
    confirm_stop: Option<ConfirmStopData<'a>>,
}

/// An entry of `$.deck.notices`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct NoticeData<'a> {
    /// `notice-<id>`: its toast's key in `$.view.toasts`.
    key: String,
    id: u64,
    /// info, warning or error.
    level: NoticeLevel,
    /// `level` is error.
    error: bool,
    /// `level` is warning.
    warning: bool,
    text: &'a str,
}

impl<'a> NoticeData<'a> {
    fn new(n: &'a super::actions::Notice) -> Self {
        NoticeData {
            key: format!("notice-{}", n.id),
            id: n.id,
            level: n.level,
            error: n.level == NoticeLevel::Error,
            warning: n.level == NoticeLevel::Warning,
            text: &n.text,
        }
    }
}

/// An element of `$.hidden_hosts`: a host hidden with `hide_host` (Hide
/// While Offline), left out of the sidebar, the filter's hosts and the
/// hosts to start a session on while its list is not followed.
#[derive(Debug, Serialize, JsonSchema)]
pub struct HiddenHostItem {
    /// `hidden:<host>`.
    key: String,
    /// The host as babysit names it (`ts://<name>`, ...).
    host: String,
    /// The host's own name (see `$.host_items`).
    name: String,
    /// How the app names it: `custom_label`, else `name`.
    label: String,
    /// The host's label (`babysit host-label`), null without one.
    custom_label: Option<String>,
    /// Its list is followed now: it shows anyway.
    connected: bool,
}

/// `$.deck.confirm_stop`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ConfirmStopData<'a> {
    host: &'a str,
    /// The host as the app names it (see `$.host_items`).
    host_label: String,
    id: &'a str,
    /// The session's title, else its id.
    label: &'a str,
    /// agent, subagent or process.
    kind: SessionKind,
    /// The app only reads it (pi or Claude Code behind a wrapper, a
    /// process).
    read_only: bool,
    /// Its owner may still need it: the app only reads it, or another
    /// session started it (a child, e.g. a pi-babysit subagent, which the
    /// app controls too).
    owned_elsewhere: bool,
}

/// A row of `$.current.items`: rows with equal ids are equal (for the same
/// [`DataUses`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum RowId {
    /// The first row of a transcript that does not start at the beginning
    /// of the output.
    Earlier { loading: bool },
    /// A transcript item at a revision.
    Item { key: u64, rev: u64 },
}

fn to_value(data: impl Serialize) -> Value {
    serde_json::to_value(data).expect("the data model serializes")
}

impl Engine {
    /// The data model `$` with every optional field (see
    /// [`Self::data_with`]).
    pub(super) fn data(&self) -> Value {
        self.data_with(DataUses::ALL)
    }

    /// The data model `$`, without the window's `input` and `view`, with
    /// the optional fields in `uses`, built whole. Publishing builds only
    /// what changed ([`Self::changes`]); this is the reference it must
    /// equal.
    pub(super) fn data_with(&self, uses: DataUses) -> Value {
        self.data_of(uses, self.shown_conn())
    }

    /// [`Self::data_with`], the keys that speak of one session for the
    /// connection `open`.
    pub(super) fn data_of(&self, uses: DataUses, open: Option<&OpenSession>) -> Value {
        let mut shown = None;
        Value::Object(
            DATA_KEYS
                .iter()
                .map(|k| (k.to_string(), self.key_value(k, open, &mut shown, uses)))
                .collect(),
        )
    }

    /// The top-level key `key` of `$` (one of [`DATA_KEYS`]) with the
    /// optional fields in `uses`, for the connection `open` when it speaks
    /// of one session; `shown`: the rows that pass the filter, computed
    /// once when needed.
    pub(super) fn key_value<'a>(
        &'a self,
        key: &str,
        open: Option<&OpenSession>,
        shown: &mut Option<Vec<&'a SessionInfo>>,
        uses: DataUses,
    ) -> Value {
        let rows = || self.list.shown();
        match key {
            k if super::conns::SESSION_KEYS.contains(&k) => self.session_key_value(k, open, uses),
            "sessions" => self.sessions_value(shown.get_or_insert_with(rows), uses),
            // Only for a client that reads it.
            "all_sessions" if uses.all_sessions => self.all_sessions_value(uses),
            "all_sessions" => Value::Null,
            "group_by" => to_value(self.list.group_by),
            "group_by_host" => Value::from(self.list.group_by == sessions::GroupBy::Host),
            "group_by_kind" => Value::from(self.list.group_by == sessions::GroupBy::Kind),
            "group_by_parent" => Value::from(self.list.group_by == sessions::GroupBy::Parent),
            "sort_by" => to_value(self.list.sort_by),
            "sort_by_label" => Value::from(self.list.sort_by == sessions::SortBy::Label),
            "filter" => self.filter_value(shown.get_or_insert_with(rows)),
            "hosts" => to_value(self.list.host_options()),
            "host_items" => to_value(self.host_items()),
            "hidden_hosts" => to_value(self.hidden_host_items()),
            "deck" => self.deck_value(),
            // Only for a client that reads it (see `DataUses::outbox`).
            "outbox" if uses.outbox => to_value(self.all_outbox_data()),
            "outbox" => Value::Null,
            "app" => to_value(self.app_data()),
            other => unreachable!("`{other}` is not in DATA_KEYS"),
        }
    }

    /// The top-level key `key` of `$` that speaks of one session (one of
    /// [`super::conns::SESSION_KEYS`]), for the connection `open` (the
    /// shown one, or the one a read names), with the optional fields in
    /// `uses`.
    pub(super) fn session_key_value(
        &self,
        key: &str,
        open: Option<&OpenSession>,
        uses: DataUses,
    ) -> Value {
        match key {
            "session" => to_value(self.session_data(open)),
            "current" => {
                let mut current = self.current_meta(open);
                current["items"] = Value::Array(
                    row_ids(open, self.list.quiet_shown)
                        .iter()
                        .enumerate()
                        .map(|(i, id)| row_value(open, *id, i, uses))
                        .collect(),
                );
                current
            }
            "children" => self.children_value(open),
            "log" => log_value(open),
            "screen" => screen_value(open),
            "actions" => to_value(self.actions_data(open.map(|o| &o.session))),
            other => unreachable!("`{other}` is not in SESSION_KEYS"),
        }
    }

    /// The [`SessionHeader`] of the state now: what `$` shows of it.
    pub(super) fn header(&self) -> SessionHeader {
        self.header_of(self.shown_conn())
    }

    /// [`Self::header`] for a client whose `$` speaks of the connection
    /// `open`.
    pub(super) fn header_of(&self, open: Option<&OpenSession>) -> SessionHeader {
        let notices: Vec<EngineNotice> = self
            .notices
            .iter()
            .rev()
            .map(|n| EngineNotice {
                id: n.id,
                level: n.level,
                text: n.text.clone(),
                about: n.about.clone(),
            })
            .collect();
        let listed = self.list.listed.clone();
        let list_loaded = self.list.list_loaded;
        let app = super::AppHeader {
            sheet: self.app.sheet.as_ref().map(|s| s.key().to_owned()),
            settings: self.list.settings.clone(),
            update: self.update_data(),
            update_check: self.update_check_data(),
        };
        let Some(open) = open else {
            return SessionHeader {
                notices,
                listed,
                list_loaded,
                app,
                ..SessionHeader::default()
            };
        };
        let replay = open.replay();
        // A process has a log (`$.log.lines`), anything else a transcript
        // (`$.current.items`).
        let log = open.process();
        let log_view = log.is_some_and(|p| p.view == ProcessView::Log);
        let (prepended, can_load_earlier) = match log {
            // Its `log_earlier` row, not loading, while it can keep more.
            Some(p) => (
                p.log_prepended,
                p.log_from.is_some() && p.log_loading.is_none() && !p.log.kept_all(),
            ),
            // The `earlier` row (see `row_ids`), not loading, and not
            // while a replay's mirror shows (see `Replay::stored`).
            None => (
                replay.map_or(0, |r| r.prepended),
                replay
                    .is_some_and(|r| r.from.is_some() && r.loading.is_none() && r.stored.is_none()),
            ),
        };
        SessionHeader {
            session: Some(open.session.clone()),
            parent: self.list.parent_of(&open.session),
            status: open.conn.status().0,
            list_loaded,
            title: self.list.title_of(&open.session).map(str::to_owned),
            log_view,
            prepended,
            can_load_earlier: !replaying(Some(open)) && can_load_earlier,
            notices,
            listed,
            app,
        }
    }

    /// `$.session` of the connection `open`.
    fn session_data(&self, open: Option<&OpenSession>) -> SessionData {
        let Some(open) = open else {
            return SessionData::closed();
        };
        let stop_pending = self
            .pending_stop
            .as_ref()
            .is_some_and(|p| p.session == open.session);
        let ended = self
            .list
            .row(&open.session)
            .is_some_and(|r| r.ended_status().is_some());
        let mut session = open.conn.data(open.body.view(), stop_pending, ended);
        // The title comes from the list row; the label falls back to the id.
        let title = self.list.title_of(&open.session);
        session.title = title.map(str::to_owned);
        session.label = title.unwrap_or(&open.session.id).to_owned();
        session.host_label = self.list.host_labels.label(&open.session.host);
        session.collapsibles = self
            .list
            .collapsibles
            .iter()
            .filter(|c| c.host == open.session.host && c.id == open.session.id)
            .map(|c| (c.key.clone(), c.open))
            .collect();
        if let Some(row) = self.list.row(&open.session) {
            session.command = crate::sessions::command_text(&row.cmd);
            session.cwd = row.cwd.clone();
        }
        // A replay catching up without its mirror shows the mirror's
        // transcript meanwhile, not the progress.
        if open.shows_stored() {
            session.loading = false;
            session.show_transcript = session.view_transcript;
        }
        session.needs_attention = attention_of(open).is_some();
        session.stale_secs = self.session_age(open);
        session.stale_text = updated_text(session.stale_secs);
        session.outbox = self.outbox_data(&open.session);
        session
    }

    /// `$.session.stale_secs` of the connection `open`.
    fn session_age(&self, open: &OpenSession) -> Option<u64> {
        let current = open.conn.is_live() && !open.shows_stored();
        if current || matches!(open.conn.state, ConnState::Exited(_)) {
            return None;
        }
        open.seen.age(self.clock)
    }

    /// `$.deck.list_stale_secs`.
    fn list_age(&self) -> Option<u64> {
        if self.list.up || self.list.sessions.is_empty() {
            return None;
        }
        self.list.seen.age(self.clock)
    }

    /// `$.session.stale_secs` and `$.deck.list_stale_secs`: the clock
    /// publishes `$` again when they change.
    /// (Those of every session a client displays.)
    pub(super) fn ages(&self) -> Vec<Option<u64>> {
        self.displayed_conns()
            .map(|o| self.session_age(o))
            .chain([self.list_age()])
            .collect()
    }

    fn displayed_conns(&self) -> impl Iterator<Item = &OpenSession> {
        self.conns
            .iter()
            .filter(|(s, _)| self.is_displayed(s))
            .map(|(_, o)| o)
    }

    /// The sessions whose rows `needs_attention`: the connected ones a
    /// dialog waits in (see [`attention_of`]) and those left while a
    /// dialog waited ([`Engine::waiting`](super::Engine)), sorted.
    pub(super) fn attention_rows(&self) -> Vec<SessionRef> {
        let mut out: Vec<SessionRef> = self.waiting.keys().cloned().collect();
        out.extend(self.conns.values().filter_map(|o| attention_of(o).cloned()));
        out.sort_by(|a, b| (&a.host, &a.id).cmp(&(&b.host, &b.id)));
        out.dedup();
        out
    }

    /// `$.current` of the connection `open`, with no `items` (see
    /// [`row_ids`]).
    pub(super) fn current_meta(&self, open: Option<&OpenSession>) -> Value {
        static EMPTY: std::sync::LazyLock<Transcript> = std::sync::LazyLock::new(Transcript::new);
        let (t, prepended) = match open {
            // The mirror's transcript while a replay catches up without it
            // (a deck session's preview has the transcript's state).
            Some(o) if o.shows_stored() => (o.shown_transcript(), 0),
            Some(o) => (&o.transcript, o.replay().map_or(0, |r| r.prepended)),
            None => (&*EMPTY, 0),
        };
        to_value(CurrentData {
            items: Vec::new(),
            streaming: t.streaming,
            agent: t.agent_data(),
            prepended,
            quiet_shown: self.list.quiet_shown,
        })
    }

    /// `$.sessions`: the sidebar.
    /// `$.children`: the running sessions started from the open one.
    fn children_value(&self, open: Option<&OpenSession>) -> Value {
        match open {
            Some(open) => to_value(crate::sessions::child_rows(
                self.list.sessions.iter().map(|s| &**s),
                &open.session,
                &self.list.host_labels,
                self.clock,
            )),
            None => Value::Array(Vec::new()),
        }
    }

    /// Whether a session a client displays has a running child (see
    /// [`Self::children_value`]): its durations tick.
    pub(super) fn has_children(&self) -> bool {
        self.displayed_conns().any(|open| {
            self.list
                .sessions
                .iter()
                .any(|s| crate::sessions::is_running_child(s, &open.session))
        })
    }

    pub(super) fn sessions_value(&self, shown: &[&SessionInfo], uses: DataUses) -> Value {
        let hosts = self.list.sidebar_hosts();
        let stop_pending = self.pending_stop.as_ref().map(|p| &p.session);
        let named = self.list.group_rows();
        let attention = self.attention_rows();
        let items = sessions::sidebar_items(
            shown,
            &named,
            &hosts,
            self.list.sections(),
            sessions::HostStates {
                labels: &self.list.host_labels,
                errors: &self.list.host_errors,
                connected: &self.list.connected_hosts,
                hidden: &self.list.hidden_hosts,
            },
            sessions::RowMarks {
                selected: self.shown.as_ref(),
                stop_pending,
                attention: &attention,
                this_host: self.list.this_host.as_deref(),
            },
            uses.session_raw,
        );
        Value::Array(items.into_iter().map(to_value).collect())
    }

    /// `$.all_sessions`: every session babysit lists, and whether it passes
    /// the filter.
    fn all_sessions_value(&self, uses: DataUses) -> Value {
        let attention = self.attention_rows();
        to_value(sessions::all_rows(
            self.list.sessions.iter().map(|s| &**s),
            &self.list.passing(),
            self.list.group_ids(),
            self.list.sections(),
            sessions::RowMarks {
                selected: self.shown.as_ref(),
                stop_pending: self.pending_stop.as_ref().map(|p| &p.session),
                attention: &attention,
                this_host: self.list.this_host.as_deref(),
            },
            &self.list.host_labels,
            uses.session_raw,
        ))
    }

    /// `$.host_items`: the hosts of `$.hosts` with their names, without
    /// those left out because they are hidden.
    pub(super) fn host_items(&self) -> Vec<crate::host_labels::HostItem> {
        self.list
            .shown_host_options()
            .iter()
            .map(|h| self.list.host_labels.item(h))
            .collect()
    }

    /// `$.hidden_hosts`: the hidden hosts, in the order they were hidden.
    pub(super) fn hidden_host_items(&self) -> Vec<HiddenHostItem> {
        self.list
            .hidden_hosts
            .iter()
            .map(|h| {
                let crate::host_labels::HostItem {
                    host,
                    name,
                    label,
                    custom_label,
                } = self.list.host_labels.item(h);
                HiddenHostItem {
                    key: format!("hidden:{host}"),
                    host,
                    name,
                    label,
                    custom_label,
                    connected: self.list.connected_hosts.contains(h),
                }
            })
            .collect()
    }

    /// `$.filter`.
    pub(super) fn filter_value(&self, shown: &[&SessionInfo]) -> Value {
        to_value(self.list.filter.data(
            &self.list.sessions,
            &self.list.host_options(),
            &self.list.host_labels,
            |h| self.list.hides_host(h),
            shown.len(),
        ))
    }

    /// The revision of the log of the process `open` (`None`: no log).
    pub(super) fn log_revision(open: Option<&OpenSession>) -> Option<LogRevision> {
        open.and_then(OpenSession::process)
            .map(|p| (p.log.revision(), p.log_from, p.log_loading.is_some()))
    }

    /// `$.deck`.
    pub(super) fn deck_value(&self) -> Value {
        to_value(DeckData {
            list_error: self.list.list_error.as_deref(),
            hosts_error: self.list.hosts_error.as_deref(),
            list_loaded: self.list.list_loaded,
            ended_loading: self.list.ended_loading(),
            list_stale_secs: self.list_age(),
            list_stale_text: match self.list_age() {
                None => String::new(),
                age => format!("list {}", updated_text(age)),
            },
            busy: self.busy.as_ref().map(Started::text),
            busy_with: self.busy.as_ref(),
            notices: self.notices.iter().rev().map(NoticeData::new).collect(),
            confirm_stop: self.pending_stop.as_ref().map(|p| ConfirmStopData {
                host: &p.session.host,
                host_label: self.list.host_labels.label(&p.session.host),
                id: &p.session.id,
                label: self.list.title_of(&p.session).unwrap_or(&p.session.id),
                kind: SessionKind::from(self.class_of(&p.session)),
                read_only: !self.class_of(&p.session).controlled(),
                owned_elsewhere: !self.class_of(&p.session).controlled()
                    || self.class_of(&p.session).child(),
            }),
        })
    }
}

/// While a read-only backlog is replayed (by the connection `open`), the
/// transcript and log lists stay empty: filling them at every progress
/// update showed the history scrolling by from the start. They are filled
/// once the replay reaches the end. (A transcript rebuilt from its mirror
/// shows meanwhile, see [`super::open::Replay::stored`].)
pub(super) fn replaying(open: Option<&OpenSession>) -> bool {
    open.is_some_and(|o| o.conn.catch_up.is_some() && !o.shows_stored())
}

/// The rows of `$.current.items` of the connection `open`: none while
/// replaying, else the items after a first row for the earlier part when
/// a transcript does not start at the beginning of the output (loaded on
/// scrolling up). `quiet_shown`: the gray rows show.
pub(super) fn row_ids(open: Option<&OpenSession>, quiet_shown: bool) -> Vec<RowId> {
    let Some(open) = open.filter(|o| !replaying(Some(o))) else {
        return Vec::new();
    };
    let earlier = open
        .replay()
        .filter(|r| r.from.is_some() && r.stored.is_none())
        .map(|r| RowId::Earlier {
            loading: r.loading.is_some(),
        });
    earlier
        .into_iter()
        .chain(
            open.shown_transcript()
                .items
                .iter()
                .filter(|i| shows(i, quiet_shown))
                .map(|i| RowId::Item {
                    key: i.key,
                    rev: i.rev(),
                }),
        )
        .collect()
}

/// Row `index` of `$.current.items` of the connection `open`, whose id is
/// `id`, with the optional fields in `uses`.
pub(super) fn row_value(
    open: Option<&OpenSession>,
    id: RowId,
    index: usize,
    uses: DataUses,
) -> Value {
    let row = match id {
        RowId::Earlier { loading } => Row::Earlier(EarlierRow {
            key: EarlierKey,
            kind: EarlierKey,
            loading,
        }),
        RowId::Item { key, .. } => {
            let open = open.expect("items of a connection");
            let offset = usize::from(
                open.replay()
                    .is_some_and(|r| r.from.is_some() && r.stored.is_none()),
            );
            // Rows leave items out (see `shows`), never add any: the
            // item is at the row's index or after it.
            let item = open.shown_transcript().items[index - offset..]
                .iter()
                .find(|i| i.key == key)
                .expect("a row's item");
            Row::Item(item.data(uses))
        }
    };
    to_value(row)
}

/// `$.log` of the connection `open`.
pub(super) fn log_value(open: Option<&OpenSession>) -> Value {
    let lines = !replaying(open);
    match open.and_then(OpenSession::process) {
        Some(p) => {
            let earlier = p.log_from.map(|_| p.log_loading.is_some());
            to_value(p.log.data(lines, earlier, p.log_prepended))
        }
        None => to_value(LogData::empty()),
    }
}

/// `$.screen` of the connection `open`.
pub(super) fn screen_value(open: Option<&OpenSession>) -> Value {
    let data = match open.map(|o| &o.body) {
        Some(Body::Process(p)) => ScreenData::new(p.screen.as_ref(), p.screen_error.as_deref()),
        _ => ScreenData::new(None, None),
    };
    to_value(data)
}

/// `open`'s session while it is connected and an extension dialog in it
/// waits for the user's answer (`$.session.needs_attention`).
fn attention_of(open: &super::open::OpenSession) -> Option<&SessionRef> {
    let dialogs = open.conn.class.capabilities().dialogs;
    (open.conn.control && open.conn.is_live() && dialogs && open.transcript.has_pending_request())
        .then_some(&open.session)
}
