//! A connection to a session: how it opens (by kind and liveness), its
//! driver and the updates it applies, and the actions on it (commands,
//! view, load earlier).
//!
//! The engine keeps connections to any number of sessions, one of them
//! shown (see [`super::conns`]): everything here takes the session it
//! acts on, unless it exists only for the display (the screen poller,
//! the view, loading earlier output), which works on the shown session.
//! What a connection holds besides its
//! connection, driver and transcript depends on how it was opened
//! ([`Body`]), so no field is there for a kind it does not apply to.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_executor::Task;
use async_io::Timer;
use futures::StreamExt as _;
use futures::channel::{mpsc, oneshot};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::cache::Cached;
use super::mirror::{self, Mirrored, Recorder, Source};
use super::outbox::OutboxNews;
use super::stale::Seen;
use super::{Engine, Reply, now_secs};
use crate::agent::{
    AgentCommand, AgentId, Answer, Command, CommandResponse, ControlPath, Controller, Keep,
    LineFacts, PendingRequest, RawKind, RequestScan, SessionClass, client_prefix, run_attached,
};
use crate::driver::{ConnState, NoticeLevel};
use crate::filter::SavedView;
use crate::framing::Frame;
use crate::screen::Screen;
use crate::sessions::SessionKind;
use crate::tail::{
    LOG_STEP_BYTES, LogBuffer, TRANSCRIPT_STEP_BYTES, TailMode, fetch_earlier, fetch_earlier_log,
    run_tail, strip_ansi,
};
use crate::transcript::Transcript;
use crate::transport::{
    KeyedSend, SessionInfo, SessionRef, SessionScope, SessionStatus, Transport as _,
};
use crate::ui::data::{Notice, NoticeKind, ToastLevel};
use crate::update::{Update, gap_source, line_source};

/// Who waits for a session's row from its host's full list (see
/// [`Engine::look_up_session`]).
#[derive(Debug, Clone, Copy)]
enum LookUp {
    /// The pending open numbered `seq` (a link's or not).
    Open { seq: u64, link: bool },
    /// A connection opened from a stored row its host's list (with its
    /// ended rows) does not have (see [`Engine::follow_row`]).
    Unconfirmed,
    /// A background connection waiting for its row, numbered `seq` (see
    /// [`Engine::connect`]).
    Connect { seq: u64 },
}

/// Now, in milliseconds since the epoch (the clock of dialog timeouts:
/// the app's own, never compared with pi's timestamps).
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// How the app writes to a session of `class` (see
/// [`Connection::control`] and [`Connection::keyed`]): `(attached,
/// keyed)`. Neither when its backend does not say the app controls it, or
/// when it `may` not be written to now (its row says it ended, nothing
/// says it runs, or the engine only observes); else as its agent's
/// [`ControlPath`] says.
fn write_path(class: SessionClass, may: bool) -> (bool, bool) {
    if !may || !class.controlled() {
        return (false, false);
    }
    match class.transcript_agent().control_path() {
        ControlPath::Attached => (true, false),
        ControlPath::KeyedSend => (false, true),
    }
}

/// How often the Screen view takes a screenshot.
const SCREEN_INTERVAL: Duration = Duration::from_secs(1);
/// How long opening a session waits for its row in the session list.
/// (Short in tests, where every host has reported at once.)
pub(super) const PENDING_OPEN_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(15)
};
/// How long a link to a session its host does not list waits for the row,
/// when the host has reported its sessions: a session started a moment ago
/// can be in the transcript before it is in the list. (Short in tests.)
const LINK_ROW_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(3)
};
/// While a read-only backlog is replayed: how often its progress is shown.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);

/// The open session's view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum View {
    Transcript,
    Log,
    Screen,
}

impl View {
    pub fn as_str(self) -> &'static str {
        match self {
            View::Transcript => "transcript",
            View::Log => "log",
            View::Screen => "screen",
        }
    }
}

/// The open session's connection, shown through `$.session`.
#[derive(Debug, Clone)]
pub struct Connection {
    pub host: String,
    pub id: String,
    /// What the session runs and who may write to it (its agent, access,
    /// capabilities and label come from it); its public name is
    /// [`Self::kind`].
    pub class: SessionClass,
    /// Opened with the agent's attached driver ([`ControlPath::Attached`]:
    /// commands can be written). A deck session that no longer runs is
    /// opened read-only (replayed).
    pub control: bool,
    /// Opened to take keyed sends only ([`ControlPath::KeyedSend`]): a
    /// controlled session that runs, followed by the read-only driver,
    /// whose prompts go through the outbox (nothing goes on a live path).
    pub keyed: bool,
    pub state: ConnState,
    pub offset: u64,
    /// While replaying the backlog of a read-only session: the start of the
    /// replay and the output size when reading began. Cleared once the
    /// offset reaches the end; until then the view is not redrawn per batch.
    pub catch_up: Option<(u64, u64)>,
    /// How the connection is doing while it does not work yet (a status
    /// call retried, commands unanswered, the transcript loaded again):
    /// `$.session.connection_note`, cleared once it is live again.
    pub note: Option<String>,
}

impl Connection {
    /// A connection to `session` of `class`, opened attached (`control`)
    /// or to take keyed sends (`keyed`), or neither (read-only).
    pub fn new(session: &SessionRef, class: SessionClass, control: bool, keyed: bool) -> Self {
        Self {
            host: session.host.clone(),
            id: session.id.clone(),
            class,
            control,
            keyed,
            state: ConnState::Connecting,
            offset: 0,
            catch_up: None,
            note: None,
        }
    }

    /// Replay progress in percent while catching up.
    pub(super) fn loading_percent(&self) -> Option<u64> {
        let (start, end) = self.catch_up?;
        let total = end.saturating_sub(start).max(1);
        Some(self.offset.saturating_sub(start).min(total) * 100 / total)
    }

    pub fn session_ref(&self) -> SessionRef {
        SessionRef::new(self.host.clone(), self.id.clone())
    }

    /// The session's kind: the public name of its class.
    pub fn kind(&self) -> SessionKind {
        SessionKind::from(self.class)
    }

    /// Synced and attached (deck) or reading (read-only kinds).
    pub fn is_live(&self) -> bool {
        self.state == ConnState::Live
    }
}

/// The open session.
pub(super) struct OpenSession {
    pub(super) session: SessionRef,
    pub(super) conn: Connection,
    /// `None` without a transport (`ui render`), and once closed.
    pub(super) driver: Option<Driver>,
    /// What the session shows as a transcript: its records (pi sessions)
    /// and, for every kind, its connection and command notices.
    pub(super) transcript: Transcript,
    pub(super) body: Body,
    /// When its connection was last known to work
    /// (`$.session.stale_text`).
    pub(super) seen: Seen,
    /// Opened from a row kept from an earlier run (see
    /// [`super::list::SessionList::unconfirmed`]): its kind is known, not
    /// whether it runs. A deck session such a row says runs waits without
    /// a driver (nothing is written to it) and takes outbox entries, which
    /// wait too; any other opens read-only and is not told that it ended.
    /// Once its host's list arrives, it opens again as that row says,
    /// unless it was opened that way already, and read-only when the list
    /// does not have it ([`Engine::follow_row`]).
    pub(super) unconfirmed: bool,
    /// Last progress redraw while replaying a read-only backlog.
    last_progress: Option<Instant>,
    /// When the next pending dialog times out (milliseconds since the
    /// epoch), and the timer that marks it then.
    expiry: Option<(u64, Task<()>)>,
    /// When something last named it (see [`super::conns`]): a background
    /// connection nothing names goes after a while.
    pub(super) used: Instant,
    /// When it was connected.
    pub(super) connected_at: Instant,
    /// The subscriptions naming it: while there are any, it stays.
    pub(super) holds: usize,
    /// Its row did not say the session ended when it was connected: a
    /// background connection goes when the session ends (one connected
    /// to a session that had ended goes as an idle one does).
    pub(super) ran: bool,
}

/// What an open session holds for the way it was opened.
pub(super) enum Body {
    /// A deck session that runs, attached: commands are written to it.
    Deck {
        /// To the driver, which writes them while attached.
        commands: mpsc::UnboundedSender<Command>,
        /// Commands whose answer the engine waits for (the one that takes
        /// the queue back), by id. Dropped with the session: the waiters
        /// then give up.
        awaiting: HashMap<String, oneshot::Sender<CommandResponse>>,
        /// The attached driver's state (pi's command ids and what decides
        /// the dialogs), kept with the transcript when the session is
        /// switched away from.
        controller: Controller,
        /// The transcript holds its window and every line read since: every
        /// line before `conn.offset` is applied to it and none after (from
        /// [`Update::Window`], or resumed from the cache).
        synced: bool,
        /// The dialogs pi may still wait for are in the transcript: those
        /// the scan of the output before the window found were applied
        /// (`Update::Dialogs`), or it resumed a kept transcript, which has
        /// them. Only then can it be kept and resumed: a resumed transcript
        /// never reads the output before its offset, so dialogs not reported
        /// before it was kept would never show.
        dialogs_reported: bool,
        /// What the transcript was built from (its window, the lines since,
        /// notices and dialogs), to rebuild it with earlier output in front,
        /// as a read-only transcript does.
        replay: Replay,
    },
    /// A transcript replayed from the session's output, with load earlier:
    /// `pi_rpc` sessions, deck sessions that do not run (or when the
    /// engine only observes), and Claude sessions. Nothing is written to
    /// it on a live path; a controlled session on the
    /// [`ControlPath::KeyedSend`] path ([`Connection::keyed`]) takes
    /// prompts through the outbox.
    Replay(Replay),
    /// A process: read-only Log and Screen views.
    Process(Process),
}

/// A transcript built from the output, which can load earlier output: see
/// [`Body::Replay`] and [`Body::Deck`].
#[derive(Default)]
pub(super) struct Replay {
    /// What the transcript was built from, to rebuild it (notices, dialogs
    /// and the session's end included) when earlier output is loaded.
    pub(super) history: History,
    /// Where the transcript's output starts, when it does not start at
    /// byte 0 (`$.current.items` has an `earlier` row first).
    pub(super) from: Option<u64>,
    /// Earlier output being read, and the request to answer when it is
    /// shown (taken by whoever answers it first).
    pub(super) loading: Option<Loading>,
    /// How far the items of `$.current.items` moved down by loading earlier
    /// output since the session opened (`$.current.prepended`; negative
    /// when only the `earlier` row went): clients keep their scroll
    /// position with it.
    pub(super) prepended: i64,
    /// Rebuilt from its mirror ([`super::mirror`]), the transcript ends
    /// with the line that ends here, and its driver was asked to read on
    /// from there: until reading starts ([`Update::Tail`]), which says
    /// whether it does.
    pub(super) resume: Option<u64>,
    /// The transcript rebuilt from its mirror, when the driver could not
    /// read on from it (too far behind) and replays the end of the output
    /// instead: shown (with how old it is) until that replay has caught
    /// up.
    pub(super) stored: Option<Box<Transcript>>,
    /// The bytes of lines the history held right after earlier output was
    /// last loaded (0 once lines went for the bound): the bound allows that
    /// much more (see [`Replay::push_line_within`]).
    loaded: usize,
}

/// Earlier output being read ([`Replay::loading`]): the task, and the
/// request it answers unless something else answered it first.
pub(super) type Loading = (Task<()>, Rc<RefCell<Option<Reply>>>);

/// See [`Body::Process`].
pub(super) struct Process {
    pub(super) view: ProcessView,
    /// The Log view's lines.
    pub(super) log: LogBuffer,
    /// Where the Log view's lines start, when not at byte 0 of the output
    /// (`$.log.lines` has a `log_earlier` row first): reading started
    /// there, or the first lines went to keep within the log's bound.
    pub(super) log_from: Option<u64>,
    /// Earlier output being read for the Log view.
    pub(super) log_loading: Option<Task<()>>,
    /// How far the lines of `$.log.lines` moved down since the session
    /// opened (`$.log.prepended`; see [`Replay::prepended`]).
    pub(super) log_prepended: i64,
    pub(super) screen: Option<Screen>,
    pub(super) screen_error: Option<String>,
    /// Takes screenshots while the Screen view is shown, until one is
    /// taken after the driver finished (the process ended: its screen no
    /// longer changes).
    pub(super) poller: Option<Task<()>>,
}

/// A process's view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProcessView {
    Log,
    Screen,
}

impl Body {
    /// The body of a session opened with `conn` (its driver's `commands`
    /// and controller for a deck session, and whether it resumes a kept
    /// transcript), whose transcript was built from `replay` (a kept
    /// one's, or none yet); a process shows `process_view`.
    fn new(
        conn: &Connection,
        deck: Option<(mpsc::UnboundedSender<Command>, Controller, bool)>,
        replay: Replay,
        process_view: SavedView,
    ) -> Self {
        if conn.control {
            // Without a driver (`ui render`): nothing reads the commands.
            let (commands, controller, resumed) = deck.unwrap_or_else(|| {
                let agent = conn.class.transcript_agent();
                (mpsc::unbounded().0, Controller::new(agent), false)
            });
            Body::Deck {
                commands,
                awaiting: HashMap::new(),
                controller,
                synced: resumed,
                dialogs_reported: resumed,
                replay,
            }
        } else if conn.class == SessionClass::Process {
            Body::Process(Process {
                view: match process_view {
                    SavedView::Log => ProcessView::Log,
                    SavedView::Screen => ProcessView::Screen,
                },
                log: LogBuffer::default(),
                log_from: None,
                log_loading: None,
                log_prepended: 0,
                screen: None,
                screen_error: None,
                poller: None,
            })
        } else {
            Body::Replay(replay)
        }
    }

    /// The view `$.session.view` shows.
    pub(super) fn view(&self) -> View {
        match self {
            Body::Process(p) => match p.view {
                ProcessView::Log => View::Log,
                ProcessView::Screen => View::Screen,
            },
            Body::Deck { .. } | Body::Replay(_) => View::Transcript,
        }
    }
}

impl OpenSession {
    /// A session shown without a driver (`ui render`): `conn` with
    /// `transcript`.
    pub(super) fn detached(conn: Connection, transcript: Transcript) -> Self {
        Self {
            session: conn.session_ref(),
            body: Body::new(&conn, None, Replay::default(), SavedView::Log),
            conn,
            driver: None,
            transcript,
            seen: Seen::default(),
            unconfirmed: false,
            last_progress: None,
            expiry: None,
            used: Instant::now(),
            connected_at: Instant::now(),
            holds: 0,
            ran: true,
        }
    }

    /// Whether work on it can run: it is connected and has caught up
    /// (a deck session has reported its dialogs, a read-only one has read
    /// its backlog), or its session ended or its driver gave up (work then
    /// says why it cannot).
    pub(super) fn usable(&self) -> bool {
        match &self.conn.state {
            ConnState::Connecting | ConnState::Reconnecting { .. } => self.driver.is_none(),
            ConnState::Live => match &self.body {
                Body::Deck {
                    dialogs_reported, ..
                } => *dialogs_reported,
                _ => self.conn.catch_up.is_none(),
            },
            ConnState::Exited(_) | ConnState::Error(_) => true,
        }
    }

    /// The tasks it runs (to drop them).
    pub(super) fn into_tasks(self) -> Vec<Task<()>> {
        let mut tasks = Vec::new();
        if let Some(d) = self.driver {
            tasks.extend([d.run, d.pump]);
        }
        tasks.extend(self.expiry.map(|(_, t)| t));
        match self.body {
            Body::Replay(r) | Body::Deck { replay: r, .. } => {
                tasks.extend(r.loading.map(|(task, _)| task))
            }
            Body::Process(p) => tasks.extend(p.poller.into_iter().chain(p.log_loading)),
        }
        tasks
    }

    /// The transcript whose items `$.current.items` shows: a replay's
    /// mirror while it catches up without it ([`Replay::stored`]), else the
    /// transcript.
    pub(super) fn shown_transcript(&self) -> &Transcript {
        match &self.body {
            Body::Replay(Replay {
                stored: Some(t), ..
            }) => t,
            _ => &self.transcript,
        }
    }

    /// A replay shows the transcript of its mirror while it catches up
    /// without it ([`Replay::stored`]).
    pub(super) fn shows_stored(&self) -> bool {
        self.replay().is_some_and(|r| r.stored.is_some())
    }

    /// What a transcript built from the output was built from (a read-only
    /// replay's, or a deck session's).
    pub(super) fn replay(&self) -> Option<&Replay> {
        match &self.body {
            Body::Replay(r) | Body::Deck { replay: r, .. } => Some(r),
            Body::Process(_) => None,
        }
    }

    fn replay_mut(&mut self) -> Option<&mut Replay> {
        match &mut self.body {
            Body::Replay(r) | Body::Deck { replay: r, .. } => Some(r),
            Body::Process(_) => None,
        }
    }

    pub(super) fn process(&self) -> Option<&Process> {
        match &self.body {
            Body::Process(p) => Some(p),
            _ => None,
        }
    }

    pub(super) fn process_mut(&mut self) -> Option<&mut Process> {
        match &mut self.body {
            Body::Process(p) => Some(p),
            _ => None,
        }
    }
}

/// A session to open once its list row tells its kind (see
/// [`Engine::open_session`]).
pub(super) struct PendingOpen {
    pub(super) session: SessionRef,
    /// The number of the one timer that ends the wait.
    seq: u64,
    /// Opened by a link ([`Engine::open_link`]): a session its host does not
    /// list is not found rather than opened.
    pub(super) link: bool,
}

/// The running driver of the open session.
pub(super) struct Driver {
    /// Tells the driver that the session's row says it ended (taken once
    /// sent).
    end: Option<oneshot::Sender<SessionStatus>>,
    /// Set when the driver has returned (session exited, or an error).
    pub(super) done: Rc<Cell<bool>>,
    run: Task<()>,
    /// Applies the driver's updates.
    pump: Task<()>,
}

/// Why the session of a link did not open.
fn link_notice(kind: NoticeKind, session: &SessionRef, error: Option<String>) -> Notice {
    Notice {
        id: Some(session.id.clone()),
        host: Some(session.host.clone()),
        name: Some(crate::sessions::host_name(&session.host)),
        error,
        ..Notice::new(kind, ToastLevel::Error)
    }
}

impl Engine {
    /// The class of `session` from its list row. Sessions not in the list
    /// are treated as processes (read-only), so the app never writes to a
    /// session it cannot classify.
    pub(super) fn class_of(&self, session: &SessionRef) -> SessionClass {
        self.list
            .row(session)
            .map(crate::agent::detect)
            .or_else(|| self.conn(session).map(|o| o.conn.class))
            .unwrap_or(SessionClass::Process)
    }

    /// Keeps `session`'s connection in line with its row: a session
    /// connected before its row arrived connects again when the row gives
    /// another kind, one connected from a stored row connects again when
    /// this run's row says it opens another way (see
    /// [`OpenSession::unconfirmed`]), and a driver still reading is told
    /// when the row says the session ended (a dead session's output never
    /// ends on its own). A stored row says nothing about whether the
    /// session ended.
    pub(super) fn follow_row(&mut self, session: &SessionRef) {
        let Some(open) = self.conns.get(session) else {
            return;
        };
        let Some(row) = self.list.row(&open.session) else {
            // Opened from a stored row, and this run's list of its host
            // does not have it: it ended before the host's stream started,
            // or went. It is found as any session the rows do not have:
            // its host's ended rows, then its host's full list (see
            // `look_up_session`). Until then, it stays as it opened
            // (opened again without its row, it would lose its start, and
            // its mirror with it); not found, it is opened again read-only
            // (see `open_as`).
            if open.unconfirmed && !self.list.unconfirmed.contains(&open.session.host) {
                let (session, class) = (open.session.clone(), open.conn.class);
                if self.ended_rows_pending(&session.host) {
                    return self.want_ended_of(&session.host);
                }
                // Not among them either: an older one is looked up in its
                // host's full list, as an open does.
                if self.list.healthy_hosts.contains(&session.host) {
                    return self.look_up_session(session, LookUp::Unconfirmed);
                }
                self.connect_as(session, class, true);
            }
            return;
        };
        let class = crate::agent::detect(row);
        let ended = row.ended_status();
        if class != open.conn.class {
            let session = open.session.clone();
            self.connect_as(session, class, false);
            return;
        }
        if self.list.row_is_stored(&open.session) {
            return;
        }
        if open.unconfirmed {
            let (control, keyed) = write_path(class, ended.is_none() && !self.observe_only);
            if open.driver.is_none() || open.conn.control != control || open.conn.keyed != keyed {
                let session = open.session.clone();
                self.connect_as(session, class, true);
                return;
            }
            if let Some(open) = self.conns.get_mut(session) {
                open.unconfirmed = false;
            }
        }
        if let Some(status) = ended
            && let Some(driver) = self.conns.get_mut(session).and_then(|o| o.driver.as_mut())
            && let Some(end) = driver.end.take()
        {
            let _ = end.send(status);
        }
    }

    /// Whether `session` is connected, opened without a stored row (one
    /// just started, say): nothing of it waits for its host's ended rows
    /// (its row comes with the stream).
    pub(super) fn opened_live(&self, session: &SessionRef) -> bool {
        self.conn(session).is_some_and(|o| !o.unconfirmed)
    }

    /// [`Self::follow_row`] for every connection (`hosts`: those of these
    /// hosts only); a background one whose session ended goes (see
    /// [`Self::drop_if_ended`]).
    pub(super) fn follow_rows(&mut self, hosts: Option<&std::collections::BTreeSet<String>>) {
        for s in self.conn_refs() {
            if hosts.is_none_or(|h| h.contains(&s.host)) {
                self.follow_row(&s);
                self.drop_if_ended(&s);
            }
        }
    }

    /// Reopens the session opened last once the list shows it. Hosts
    /// report separately, so it waits up to [`PENDING_OPEN_TIMEOUT`] for its
    /// row; a session no longer listed is not opened.
    pub(super) fn restore_session(&mut self) {
        let Some(session) = self.list.last_session.clone() else {
            return;
        };
        if self.shown.is_some() || self.pending_open.is_some() {
            return;
        }
        if self.list.is_listed(&session) {
            return self.open_session(session);
        }
        self.pending_restore = Some(session.clone());
        // It may have ended before its host's stream started.
        self.want_ended_rows();
        self.spawn_task(|weak| async move {
            Timer::after(PENDING_OPEN_TIMEOUT).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            if e.pending_restore.as_ref() == Some(&session) {
                e.pending_restore = None;
            }
        })
        .detach();
    }

    /// Opens `session` with the class of its list row (see [`Self::class_of`]),
    /// once the first list has arrived.
    pub(super) fn open_session(&mut self, session: SessionRef) {
        self.open_listed(session, false);
    }

    /// Opens the session a `babysit://open` link names, shown in the view
    /// of a session on `from` (`None`: from outside), with its host
    /// resolved (see [`crate::link::resolve`]). Opened as
    /// [`Self::open_session`] does, whether the filter or a closed host
    /// section hides its row or not, and one that ended before its host's
    /// list window too (see [`Self::look_up_session`]); a session its host
    /// does not have is not found (a notice), not opened. A host the app
    /// does not know is never connected to (see
    /// [`Self::unknown_link_host`]).
    pub(super) fn open_link(&mut self, session: SessionRef, from: Option<&str>) {
        let session = crate::link::resolve(session, from, self.list.this_host.as_deref());
        if !self.list.may_know_host(&session.host) {
            return self.unknown_link_host(&session);
        }
        self.open_listed(session, true);
    }

    /// A link names a session on a host the app does not read sessions
    /// from: refused with a notice. Any web page or document can open a
    /// `babysit://` URL, and opening it would make babysit connect (ssh)
    /// to whatever host it names, with the user's keys.
    fn unknown_link_host(&mut self, session: &SessionRef) {
        let text = format!(
            "unknown host {}: session {} not opened",
            session.host, session.id
        );
        // An error, as an action that failed: the open did.
        let about = link_notice(NoticeKind::LinkUnknownHost, session, None);
        self.notify_about(NoticeLevel::Error, text, about);
        self.mark();
    }

    /// See [`Self::open_session`] and [`Self::open_link`] (`link`).
    pub(super) fn open_listed(&mut self, session: SessionRef, link: bool) {
        // Any open replaces a pending restore.
        self.pending_restore = None;
        // Its kind comes from its list row. Each host's list arrives on its
        // own, so a session not listed yet waits for its row, up to
        // PENDING_OPEN_TIMEOUT (then it opens as what the list says now).
        // A session that ended before its host's stream started is not in
        // it: the host's ended rows are read. A link waits only
        // LINK_ROW_GRACE when its host has reported with its ended rows
        // (or once they arrive, see `ended_rows_arrived`). A session its
        // host still does not list then is looked up in the host's full
        // list (see `look_up_session`). One timer (or lookup) per open:
        // asking again while it waits starts no other.
        // When the row arrives later with another kind, the session reopens
        // as that (see `follow_row`).
        if self.transport.is_some() && !self.list.is_listed(&session) {
            if self
                .pending_open
                .as_ref()
                .is_some_and(|p| p.session == session && p.link == link)
            {
                return;
            }
            self.pending_open_seq += 1;
            let seq = self.pending_open_seq;
            self.pending_open = Some(PendingOpen {
                session: session.clone(),
                seq,
                link,
            });
            let wait = if link && self.host_lists_all(&session.host) {
                LINK_ROW_GRACE
            } else {
                PENDING_OPEN_TIMEOUT
            };
            self.want_ended_rows();
            self.spawn_task(|weak| async move {
                Timer::after(wait).await;
                let Some(e) = weak.upgrade() else { return };
                let mut e = e.borrow_mut();
                if e.pending_open.as_ref().map(|p| p.seq) == Some(seq) {
                    e.pending_open = None;
                    e.pending_open_ended(session, link, seq);
                    e.mark();
                }
            })
            .detach();
            return;
        }
        self.pending_open = None;
        let class = self.class_of(&session);
        self.open_session_as(session, class);
    }

    /// Whether `host`'s list says which sessions it has: it is read
    /// without an error, with its ended rows.
    fn host_lists_all(&self, host: &str) -> bool {
        self.list.healthy_hosts.contains(host) && self.list.ended_hosts.contains(host)
    }

    /// The wait for `session`'s row is over and the row is not there. A
    /// session its host lists fine without it is looked up in the host's
    /// full list ([`Self::look_up_session`]); anything else opens as what
    /// the list says now (a host that has not reported, or cannot be read,
    /// may still have it). `seq`: the number of the wait that ended.
    fn pending_open_ended(&mut self, session: SessionRef, link: bool, seq: u64) {
        // A link waited for its host to become known (see `open_link`):
        // one still unknown (`babysit hosts` failing, or this machine's
        // tailnet name never told) is not connected to.
        if link && !self.list.knows_host(&session.host) {
            return self.unknown_link_host(&session);
        }
        if self.list.healthy_hosts.contains(&session.host) {
            return self.look_up_session(session, LookUp::Open { seq, link });
        }
        let class = self.class_of(&session);
        self.open_session_as(session, class);
    }

    /// The last step of finding a session the rows do not have (one way
    /// for every open, link and restore, and for the open session): its
    /// host's ended rows were wanted first (see
    /// [`Engine::want_ended_rows`]), and `session`'s host lists fine
    /// without it, ended rows and all. Its list leaves out the sessions
    /// that ended before the `--recent` window (see
    /// [`SessionScope::RECENT`]), so its full list is read for the row:
    /// found, it is kept ([`super::list::SessionList::looked_up`]) and
    /// serves as the session's list row. Then `waiter` goes on:
    ///
    /// - [`LookUp::Open`]: the session opens as the row says (an ended
    ///   deck session read-only, as from its list row). Not found there
    ///   (or the full list cannot be read), a link's session is not opened
    ///   (a notice says why), and anything else opens as what the list says
    ///   now. It goes on with the wait for the row (the [`PendingOpen`]
    ///   numbered `seq`): asking again meanwhile starts no other lookup, a
    ///   row that arrives opens the session at once, and any other open
    ///   drops its answer.
    /// - [`LookUp::Unconfirmed`]: a connection opened from a stored row
    ///   keeps going as the row says (see [`Self::follow_row`]); without
    ///   one, it connects again read-only. One lookup per session at a
    ///   time; its connection going drops its answer.
    /// - [`LookUp::Connect`]: a background connection waiting for its row
    ///   (see [`Self::connect`]) connects; without one, the work waiting
    ///   for it is refused.
    fn look_up_session(&mut self, session: SessionRef, waiter: LookUp) {
        let Some(transport) = self.transport.clone() else {
            if let LookUp::Open { link, .. } = waiter {
                self.open_unlisted(session, link);
            }
            return;
        };
        if let LookUp::Connect { seq } = waiter {
            self.connecting.insert(session.clone(), seq);
        }
        match waiter {
            LookUp::Open { seq, link } => {
                self.pending_open = Some(PendingOpen {
                    session: session.clone(),
                    seq,
                    link,
                });
            }
            LookUp::Unconfirmed => {
                if !self.list.looking_up.insert(session.clone()) {
                    return;
                }
            }
            LookUp::Connect { .. } => {}
        }
        self.spawn_task(|weak| async move {
            let rows = transport.list(&session.host, SessionScope::ALL).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            let waits = match waiter {
                LookUp::Open { seq, .. } => e.pending_open.as_ref().map(|p| p.seq) == Some(seq),
                LookUp::Unconfirmed => e.list.looking_up.contains(&session),
                LookUp::Connect { seq } => e.connecting.get(&session) == Some(&seq),
            };
            if !waits {
                return;
            }
            match waiter {
                LookUp::Open { .. } => e.pending_open = None,
                LookUp::Unconfirmed => {
                    e.list.looking_up.remove(&session);
                }
                LookUp::Connect { .. } => {
                    e.connecting.remove(&session);
                }
            }
            let found = rows.map(|rows| {
                rows.into_iter()
                    .find(|r| r.host == session.host && r.id == session.id)
            });
            if let Ok(Some(row)) = &found {
                e.list
                    .looked_up
                    .insert(session.clone(), Arc::new(row.clone()));
            }
            match (waiter, found) {
                (LookUp::Connect { .. }, Ok(Some(_))) => e.connected_or_refused(&session),
                (LookUp::Connect { .. }, Ok(None)) => {
                    e.refuse_held(&session, super::conns::not_listed(&session))
                }
                (LookUp::Connect { .. }, Err(err)) => {
                    let why = format!(
                        "cannot look up session {} on {}: {err:#}",
                        session.id,
                        crate::sessions::host_name(&session.host)
                    );
                    e.refuse_held(&session, why)
                }
                (LookUp::Open { link, .. }, Ok(Some(_))) => e.open_listed(session, link),
                (LookUp::Open { link: true, .. }, Err(err)) => {
                    let text = format!(
                        "cannot look up session {} on {}: {err:#}",
                        session.id,
                        crate::sessions::host_name(&session.host)
                    );
                    // An error, as an action that failed: the open did.
                    let why = Some(format!("{err:#}"));
                    let about = link_notice(NoticeKind::LinkLookupFailed, &session, why);
                    e.notify_about(NoticeLevel::Error, text, about);
                }
                (LookUp::Open { link, .. }, _) => e.open_unlisted(session, link),
                (LookUp::Unconfirmed, Ok(Some(_))) => e.follow_row(&session),
                (LookUp::Unconfirmed, _) => {
                    // Nothing says it runs: it is only read.
                    if let Some(open) = e.conns.get(&session)
                        && open.unconfirmed
                    {
                        let class = open.conn.class;
                        e.connect_as(session, class, true);
                    }
                }
            }
            e.mark();
        })
        .detach();
    }

    /// Looks `session` up in its host's full list for the background
    /// connection numbered `seq` waiting for its row (see
    /// [`Self::connect_waited`]).
    pub(super) fn look_up_for_connect(&mut self, session: SessionRef, seq: u64) {
        self.look_up_session(session, LookUp::Connect { seq });
    }

    /// No row tells how to open `session` (its host's full list does not
    /// have it, or cannot be read): a link's session was not found;
    /// anything else opens as what the list says (read-only, see
    /// [`Self::class_of`]).
    fn open_unlisted(&mut self, session: SessionRef, link: bool) {
        if link {
            let text = format!(
                "session {} not found on {}",
                session.id,
                crate::sessions::host_name(&session.host)
            );
            // An error, as an action that failed: the open did.
            let about = link_notice(NoticeKind::LinkNotFound, &session, None);
            return self.notify_about(NoticeLevel::Error, text, about);
        }
        let class = self.class_of(&session);
        self.open_session_as(session, class);
    }

    /// Opens `session` as `class`: connects it ([`Self::connect_as`]), then
    /// shows it ([`Self::show`]). The session shown before stays
    /// connected, in the background.
    pub(super) fn open_session_as(&mut self, session: SessionRef, class: SessionClass) {
        if self.connect_as(session.clone(), class, false) {
            self.show(&session);
        }
    }

    /// Connects `session` as `class`, shown or not: a controlled session
    /// that runs (by its row) with its agent's attached driver (a deck
    /// session), or, on the [`ControlPath::KeyedSend`] path, with the
    /// read-only driver and the outbox taking its prompts; anything else
    /// read-only. A session connected already only connects again when its
    /// driver has stopped, when it would now connect as another class, or
    /// when `again`: it was connected from a stored row, and its host's
    /// list arrived (see [`Self::follow_row`]); connected again so while
    /// the list does not have it, it is read-only.
    ///
    /// A deck session whose connection went keeps its transcript in the
    /// cache ([`super::cache`]); connected again, it shows that at once
    /// and resumes from its offset, unless its row says it started again
    /// since. Without one, a transcript's mirror in the store
    /// ([`super::mirror`]: a deck session's, a replay's) shows at once,
    /// and its driver reads on from where it ends; so does a deck session
    /// connected from a stored row, until its driver starts.
    ///
    /// A session whose row is a stored one (its host's list has not arrived
    /// in this run) connects as [`OpenSession::unconfirmed`] says.
    ///
    /// Whether `session` is connected now (not without a transport).
    pub(super) fn connect_as(
        &mut self,
        session: SessionRef,
        class: SessionClass,
        again: bool,
    ) -> bool {
        // Liveness comes from the row (`babysit status` says running for a
        // dead session). A session without a row is taken as running. A
        // stored row says what kind the session is, not whether it ended:
        // read-only sessions are not told it did, and a deck session it
        // says runs opens without its driver until this run's row arrives
        // (see `OpenSession::unconfirmed`).
        let stored = self.list.row_is_stored(&session);
        let row_ended = self.list.row(&session).and_then(SessionInfo::ended_status);
        let ended = if stored { None } else { row_ended.clone() };
        // Opened again because this run's list does not have the session a
        // stored row showed: nothing says it runs, so it is only read.
        let unlisted = again && !self.list.is_listed(&session);
        let (control, keyed) = write_path(
            class,
            row_ended.is_none() && !unlisted && !self.observe_only,
        );
        // The format its transcript is read in.
        let agent = class.transcript_agent();
        // A session taking keyed sends opens with its (read-only) driver
        // from a stored row too: its outbox entries wait for this run's
        // row anyway (see `outbox::next_job`).
        let deferred = stored && control;
        // A deck session that ends while connected keeps its driver (told
        // by `follow_row`) and its transcript.
        let alive = |o: &OpenSession| {
            o.conn.class == class && o.driver.as_ref().is_some_and(|d| !d.done.get())
        };
        if !again && self.conns.get(&session).is_some_and(alive) {
            return true;
        }
        // Its connection before (if any) is left as a session is left.
        self.leave_session(&session);
        // A deck driver reports the dialogs that wait, and those kept from
        // earlier join them then (see `apply_updates`); until then the row
        // keeps `needs_attention`. An ended session's (this one's, or the
        // one just left, whose row ended before its driver read the end) no
        // longer wait.
        self.drop_ended_waiting();
        // After `leave_session`, which reads its transcript. The new
        // connection replaces it.
        self.keep_transcript(&session);
        self.close_driver(&session);
        let Some(transport) = self.transport.clone() else {
            self.notify(
                NoticeLevel::Error,
                "cannot open sessions here (no transport)",
            );
            self.mark();
            return false;
        };
        let mut conn = Connection::new(&session, class, control, keyed);
        // What a stored row shows is as old as the host's stored list.
        let host_seen = Seen::stored(self.list.host_seen.get(&session.host).copied());
        // A mirror or a kept transcript belongs to this start only.
        let started_at = self.list.row(&session).and_then(|r| r.started_at.clone());
        if deferred {
            // Its mirror shows (as old as it is) until the driver starts.
            let mirrored =
                self.load_mirror(&session, mirror::Kind::Deck, agent, started_at.as_deref());
            let (transcript, replay, seen) = match mirrored {
                Some((
                    Mirrored {
                        source:
                            Source::Deck {
                                transcript,
                                history,
                                from,
                                offset,
                            },
                        ..
                    },
                    seen,
                )) => {
                    conn.offset = offset;
                    let replay = Replay {
                        history,
                        from: (from > 0).then_some(from),
                        ..Replay::default()
                    };
                    (transcript, replay, seen)
                }
                _ => (Transcript::for_agent(agent), Replay::default(), host_seen),
            };
            self.mirror_opened(&session, None);
            let open = OpenSession {
                session: session.clone(),
                body: Body::new(&conn, None, replay, self.list.process_view),
                conn,
                driver: None,
                transcript,
                seen,
                unconfirmed: true,
                last_progress: None,
                expiry: None,
                used: Instant::now(),
                connected_at: Instant::now(),
                holds: 0,
                ran: true,
            };
            self.connected(open);
            return true;
        }
        let unconfirmed_seen = stored.then_some(host_seen);
        // Kept when switched away from: only a deck session that runs and
        // has not started again resumes (any other open drops the entry).
        let cached = self
            .cache
            .take(&session)
            .filter(|c| control && c.started_at == started_at);
        // Without one, its mirror (of a transcript, not a process's Log).
        let mirror_kind = match class {
            SessionClass::Process => None,
            _ if control => Some(mirror::Kind::Deck),
            _ => Some(mirror::Kind::Replay),
        };
        let mirrored = match (&cached, mirror_kind) {
            (None, Some(k)) => self.load_mirror(&session, k, agent, started_at.as_deref()),
            _ => None,
        };
        let from_cache = cached.is_some();
        // How long the mirror file is that the recorder appends to, and
        // where its output starts (when known).
        let mut mirror_len = None;
        let mut mirror_from = None;
        // The transcript, how its driver starts (a controlled session's
        // driver state, `None` for a new one, and the offset a kept
        // transcript resumes from), what it was built from (to load earlier
        // output) and how old it is.
        let (transcript, start, replay, seen) = match (cached, mirrored) {
            (Some(c), _) => {
                // Shown as it was, reconnecting until attached. Its mirror
                // (when it has one) was recorded up to its offset.
                conn.offset = c.offset;
                conn.state = ConnState::Reconnecting { offset: c.offset };
                let start = (Some(Controller::resume(c.controller)), Some(c.offset));
                mirror_len = self.mirror_len(&session);
                // It loads earlier output as it did.
                let replay = Replay {
                    history: c.history,
                    from: c.from,
                    ..Replay::default()
                };
                (c.transcript, start, replay, c.seen)
            }
            (None, Some((m, seen))) => {
                mirror_len = Some(m.len);
                mirror_from = Some(match &m.source {
                    Source::Deck { from, .. } | Source::Replay { from, .. } => *from,
                });
                match m.source {
                    // As a kept transcript resumes, with new command ids.
                    Source::Deck {
                        transcript,
                        history,
                        from,
                        offset,
                    } => {
                        conn.offset = offset;
                        conn.state = ConnState::Reconnecting { offset };
                        let start = (None, Some(offset));
                        let replay = Replay {
                            history,
                            from: (from > 0).then_some(from),
                            ..Replay::default()
                        };
                        (transcript, start, replay, seen)
                    }
                    // Its driver reads on from where it ends.
                    Source::Replay {
                        transcript,
                        history,
                        from,
                        end,
                    } => {
                        conn.offset = end;
                        let replay = Replay {
                            history,
                            from: (from > 0).then_some(from),
                            resume: Some(end),
                            ..Replay::default()
                        };
                        (transcript, (None, None), replay, seen)
                    }
                }
            }
            (None, None) => (
                Transcript::for_agent(agent),
                (None, None),
                Replay::default(),
                unconfirmed_seen.unwrap_or_default(),
            ),
        };
        let rec = mirror_kind.map(|k| match (k, mirror_len) {
            // A kept transcript whose mirror is gone: until its next
            // window.
            (mirror::Kind::Deck, None) if from_cache => {
                Recorder::off(session.clone(), started_at.clone())
            }
            (k, len) => Recorder::new(session.clone(), started_at.clone(), k, len, mirror_from),
        });
        self.mirror_opened(&session, rec);
        let resume_tail = replay.resume;
        let (up_tx, mut up_rx) = mpsc::unbounded();
        let target = session.clone();
        let done = Rc::new(Cell::new(false));
        let done_flag = done.clone();
        let (end_tx, end_rx) = oneshot::channel();
        let ran = ended.is_none();
        // Known to have ended: the driver reads what is there and stops.
        let end = match ended {
            Some(status) => {
                let _ = end_tx.send(status);
                None
            }
            None => Some(end_tx),
        };
        let wake = self.wake.clone();
        let (controller, resume) = start;
        let (deck, run) = if control {
            let (cmd_tx, cmd_rx) = mpsc::unbounded();
            let controller = controller.unwrap_or_else(|| Controller::new(agent));
            let driver_controller = controller.clone();
            let run = self.ex.spawn(async move {
                let r = run_attached(
                    &transport,
                    target,
                    &driver_controller,
                    resume,
                    cmd_rx,
                    end_rx,
                    up_tx,
                    wake,
                )
                .await;
                if let Err(e) = r {
                    eprintln!("babysit-app: session driver: {e:#}");
                }
                done_flag.set(true);
            });
            (Some((cmd_tx, controller, resume.is_some())), run)
        } else {
            let mode = if class == SessionClass::Process {
                TailMode::Log
            } else {
                TailMode::Transcript {
                    skip: agent.transcript_skip(),
                }
            };
            let run = self.ex.spawn(async move {
                let r = run_tail(&transport, target, mode, resume_tail, end_rx, up_tx, wake).await;
                if let Err(e) = r {
                    eprintln!("babysit-app: read-only driver: {e:#}");
                }
                done_flag.set(true);
            });
            (None, run)
        };
        let pumped = session.clone();
        let pump = self.spawn_task(|weak| async move {
            while let Some(u) = up_rx.next().await {
                // Apply everything available as one batch.
                let mut batch = vec![u];
                while let Ok(u) = up_rx.try_recv() {
                    batch.push(u);
                }
                let Some(e) = weak.upgrade() else { break };
                e.borrow_mut().apply_updates(&pumped, batch);
            }
        });
        let open = OpenSession {
            session,
            body: Body::new(&conn, deck, replay, self.list.process_view),
            conn,
            driver: Some(Driver {
                end,
                done,
                run,
                pump,
            }),
            transcript,
            seen,
            unconfirmed: stored,
            last_progress: None,
            expiry: None,
            used: Instant::now(),
            connected_at: Instant::now(),
            holds: 0,
            ran,
        };
        self.connected(open);
        true
    }

    /// `open` is the connection to its session now (replacing the one
    /// before, whose subscriptions it keeps): its dialogs are tracked, its
    /// outbox entries go on, and the shown one's display follows.
    fn connected(&mut self, mut open: OpenSession) {
        let session = open.session.clone();
        if let Some(before) = self.conns.get(&session) {
            open.holds = before.holds;
        }
        self.conns.insert(session.clone(), open);
        // A kept transcript's dialogs may have timed out while away.
        self.track_dialogs(&session);
        self.outbox_opened(&session);
        // The shown process in the Screen view (the view chosen last).
        self.sync_screen_poller();
        self.mark();
    }

    /// `session` is shown now: a looked-up row serves the sessions
    /// connected only, a lookup for a session that is not connected is
    /// dropped, a restore waiting is over, and it is the session opened
    /// last.
    pub(super) fn shown_now(&mut self, session: &SessionRef) {
        let keep: Vec<SessionRef> = self
            .list
            .looked_up
            .keys()
            .filter(|s| *s == session || self.is_connected(s))
            .cloned()
            .collect();
        self.list.looked_up.retain(|s, _| keep.contains(s));
        let connected: Vec<SessionRef> = self.conn_refs();
        self.list
            .looking_up
            .retain(|s| s == session || connected.contains(s));
        self.pending_restore = None;
        if self.list.last_session.as_ref() != Some(session) {
            self.list.last_session = Some(session.clone());
            self.save_state();
        }
    }

    /// Keeps `session`'s transcript in the cache when it can resume later,
    /// as its connection goes or is replaced: a synced deck session whose
    /// dialogs were reported and that has not exited. Left before, the
    /// next connection reads a window and scans again (the dialogs pending
    /// in it are kept apart by `leave_session`).
    pub(super) fn keep_transcript(&mut self, session: &SessionRef) {
        // Its mirror gets what was recorded, whether or not it is kept.
        self.mirror_left(session);
        let Some(open) = self.conns.get_mut(session) else {
            return;
        };
        let Body::Deck {
            controller,
            synced: true,
            dialogs_reported: true,
            replay,
            ..
        } = &mut open.body
        else {
            return;
        };
        if !open.conn.control
            || open.driver.is_none()
            || matches!(open.conn.state, ConnState::Exited(_))
        {
            return;
        }
        // Within the bound: earlier output loaded may have taken it past.
        replay.trim(
            HISTORY_MAX_BYTES,
            &mut open.transcript,
            &self.answered,
            self.list.quiet_shown,
        );
        let cached = Cached {
            transcript: std::mem::take(&mut open.transcript),
            history: std::mem::take(&mut replay.history),
            from: replay.from,
            offset: open.conn.offset,
            controller: controller.keep(),
            started_at: self
                .list
                .row(&open.session)
                .and_then(|r| r.started_at.clone()),
            seen: open.seen,
        };
        self.cache.put(open.session.clone(), cached);
    }

    /// Connects again at once (see [`super::Action::Reconnect`]): new list
    /// watchers, whose first `babysit events` start now, and a new
    /// driver for every connection. A deck session resumes from its offset
    /// with its transcript kept (as when switched back to); a read-only
    /// one reads its output again.
    pub(super) fn reconnect(&mut self) {
        crate::diag!("reconnect");
        self.start_list();
        for s in self.conn_refs() {
            self.reconnect_conn(&s);
        }
    }

    /// A new driver for `session`'s connection (see [`Self::reconnect`]).
    fn reconnect_conn(&mut self, session: &SessionRef) {
        let Some(class) = self.conns.get(session).map(|o| o.conn.class) else {
            return;
        };
        self.keep_transcript(session);
        self.close_driver(session);
        self.connect_as(session.clone(), class, false);
    }

    /// Ends `session`'s driver (and its screenshots). The session keeps
    /// running.
    pub(super) fn close_driver(&mut self, session: &SessionRef) {
        // Closing the command channel makes `run_session` return; dropping
        // its task also cancels it while it waits elsewhere (status,
        // reconnect delay). Either way the attachment is dropped, which kills
        // the attach process. The pump goes too, so late updates of the old
        // session never reach the new transcript.
        if let Some(open) = self.conns.get_mut(session) {
            open.driver = None;
            if let Some(p) = open.process_mut() {
                p.poller = None;
            }
        }
    }

    /// Applies a batch of updates of `target`'s driver to its connection,
    /// then runs the work that waited for it to be usable; a background
    /// connection whose session ended goes.
    pub(super) fn apply_updates(&mut self, target: &SessionRef, updates: Vec<Update>) {
        if !self.is_connected(target) {
            return;
        }
        self.apply_to_conn(target, &updates);
        self.release_held(target);
        self.drop_if_ended(target);
    }

    /// Applies a batch of updates to `target`'s connection.
    fn apply_to_conn(&mut self, target: &SessionRef, updates: &[Update]) {
        let shown = self.is_shown(target);
        let Some(open) = self.conns.get_mut(target) else {
            return;
        };
        let OpenSession {
            session,
            conn,
            transcript,
            body,
            ..
        } = open;
        let mut waiting_changed = false;
        // Responses to the outbox's prompts, and the agent saying it is
        // no longer busy, in their order: looked at after the batch.
        let mut outbox_news = Vec::new();
        // The model settings to ask for after the batch (see
        // `Self::ask_model_settings`): `Some(true)` with the options.
        let mut ask_settings: Option<bool> = None;
        let agent = transcript.agent();
        // Load-earlier requests a new window dropped: answered after.
        let mut unanswered = Vec::new();
        for u in updates {
            // The oldest lines went for the bound: the earlier row was
            // shown before (see `Replay::push_line_within`).
            let mut trimmed = None;
            let deck = matches!(body, Body::Deck { .. });
            // A line is parsed once, here, in the transcript's agent's
            // format, with what the engine needs to know about it.
            let line = match u {
                Update::Frame { bytes, .. } => {
                    let line = transcript.agent().parse(bytes);
                    let facts = line.facts(deck);
                    Some((line, facts))
                }
                _ => None,
            };
            match (u, &mut *body) {
                (
                    Update::Tail {
                        start,
                        output_bytes,
                    },
                    body,
                ) => {
                    conn.state = ConnState::Live;
                    conn.catch_up = (*output_bytes > *start).then_some((*start, *output_bytes));
                    // Keyed sends work from now on: the model settings
                    // and their options are asked for (again, after a
                    // reconnection: they may have changed meanwhile).
                    if conn.keyed && agent.asks_model_settings() {
                        ask_settings = Some(true);
                    }
                    match body {
                        Body::Replay(r) => match r.resume.take() {
                            // Reads on from the transcript rebuilt from its
                            // mirror, shown as it grows.
                            Some(at) if at == *start => conn.catch_up = None,
                            resumed => {
                                // Too far behind its mirror: the end of the
                                // output replays into a new transcript, and
                                // the mirror's shows until it has caught up.
                                if resumed.is_some() {
                                    let old = std::mem::take(transcript);
                                    r.history = History::default();
                                    if conn.catch_up.is_some() {
                                        r.stored = Some(Box::new(old));
                                    }
                                }
                                r.from = (*start > 0).then_some(*start);
                                // Notices before the first line come after
                                // the output before it.
                                r.history.next = r.history.next.max(*start);
                                if *start > 0 {
                                    transcript.run_state_unknown();
                                }
                                if let Some(rec) = self.mirrors.recs.get_mut(target) {
                                    rec.tail(*start);
                                }
                            }
                        },
                        Body::Process(p) => p.log_from = (*start > 0).then_some(*start),
                        Body::Deck { .. } => {}
                    }
                }
                (
                    Update::Frame { bytes, start, end },
                    Body::Replay(r) | Body::Deck { replay: r, .. },
                ) => {
                    let had_row = r.from.is_some();
                    let (_, facts) = line.as_ref().expect("parsed above");
                    let pushed = r.push_line(bytes, *start, *end, facts.keep);
                    if pushed.trimmed {
                        trimmed = Some(had_row);
                    }
                    // The mirror holds what the history holds: a line a
                    // rebuild does not need is not recorded. Written anew
                    // when it holds much more (the `message_update` lines
                    // of messages that ended).
                    if pushed.kept
                        && let Some(rec) = self.mirrors.recs.get_mut(target)
                    {
                        rec.frame(bytes, *start, *end);
                        if !pushed.trimmed && rec.outgrew(&r.history) {
                            rec.rebase(&r.history, r.from.unwrap_or(0));
                        }
                    }
                }
                (
                    Update::Notice { .. } | Update::State(_),
                    Body::Replay(r) | Body::Deck { replay: r, .. },
                ) => {
                    r.history.push_other(transcript.source(), u.clone());
                }
                (Update::Synced | Update::Resumed, _) => conn.state = ConnState::Live,
                (Update::Offset(o), _) => conn.offset = *o,
                (Update::LogLine { text, start }, Body::Process(p)) => {
                    // The first lines went to keep within the bound: they
                    // load again on scrolling up (once there is room).
                    let dropped = p.log.push(text.clone(), *start);
                    if dropped > 0 {
                        let earlier_row = i64::from(p.log_from.is_none());
                        p.log_from = p.log.first_start();
                        p.log_prepended += earlier_row - dropped as i64;
                    }
                }
                _ => {}
            }
            // An answer the engine waits for (the one that takes the queue
            // back), and those the outbox looks for after the batch.
            if let (
                Some((
                    _,
                    LineFacts {
                        response: Some(resp),
                        ..
                    },
                )),
                Body::Deck { awaiting, .. },
            ) = (&line, &mut *body)
            {
                if let Some(tx) = resp.id.as_ref().and_then(|id| awaiting.remove(id)) {
                    let _ = tx.send(resp.clone());
                }
                outbox_news.push(OutboxNews::Response(resp.clone()));
            }
            if let Some((
                _,
                LineFacts {
                    idle_again: true, ..
                },
            )) = &line
                && conn.control
            {
                outbox_news.push(OutboxNews::IdleAgain);
            }
            // This process changed the model or the effort: what is in use
            // now is asked for (the answer to the change does not say).
            if let Some((
                _,
                LineFacts {
                    response: Some(resp),
                    ..
                },
            )) = &line
                && conn.keyed
                && agent.changed_model_settings(resp)
            {
                ask_settings.get_or_insert(false);
            }
            if let Update::State(s) = u {
                conn.state = s.clone();
            }
            match u {
                Update::State(s) => crate::diag!("{} {}: {s:?}", session.host, session.id),
                Update::Status(text) => {
                    crate::diag!("{} {}: {text}", session.host, session.id)
                }
                Update::Synced | Update::Resumed | Update::Tail { .. } => {
                    crate::diag!("{} {}: live ({u:?})", session.host, session.id)
                }
                _ => {}
            }
            match u {
                Update::Status(text) => conn.note = Some(text.clone()),
                // Working again (or over): the note is old news.
                Update::State(ConnState::Live | ConnState::Exited(_))
                | Update::Synced
                | Update::Resumed
                | Update::Tail { .. } => conn.note = None,
                _ => {}
            }
            if let Body::Deck {
                synced,
                dialogs_reported,
                ..
            } = &mut *body
            {
                match u {
                    // The scan of the output before the window reports the
                    // dialogs asked before it.
                    Update::Window { .. } => (*synced, *dialogs_reported) = (true, false),
                    Update::Dialogs(_) => *dialogs_reported = true,
                    Update::Resumed => (*synced, *dialogs_reported) = (true, true),
                    // Starting over (the session restarted, or a kept
                    // transcript was too far behind): a window comes.
                    Update::State(ConnState::Connecting) => {
                        (*synced, *dialogs_reported) = (false, false)
                    }
                    _ => {}
                }
            }
            match u {
                Update::Window { frames, from } => {
                    let Body::Deck { replay, .. } = &mut *body else {
                        continue;
                    };
                    // It replaces what the transcript showed (notices
                    // before it, or the transcript of the session before
                    // it restarted): those dialogs that are pending are
                    // kept and restored with the ones the scan reports.
                    let pending = transcript.pending_requests();
                    if conn.control && !pending.is_empty() {
                        let kept = self.waiting.entry(session.clone()).or_default();
                        for d in pending {
                            if !kept.iter().any(|k| k.id() == d.id()) {
                                kept.push(d);
                            }
                        }
                        waiting_changed = true;
                    }
                    unanswered.extend(replay.start_window(frames, *from, transcript.agent()));
                    *transcript = rebuilt(replay, transcript, &self.answered);
                    // A new mirror starts with it (the lines its history
                    // kept).
                    if let Some(rec) = self.mirrors.recs.get_mut(target) {
                        rec.window(&replay.history, *from);
                    }
                }
                Update::Resumed if conn.control => {
                    // A kept transcript continues: its dialogs are in it,
                    // and the lines since its offset follow. Those kept
                    // apart (left before they were reported) join them.
                    if let Some(kept) = self.waiting.remove(&*session) {
                        if let Body::Deck { replay, .. } = &mut *body {
                            let restored = Update::Dialogs(RequestScan {
                                open: kept.clone(),
                                ..RequestScan::default()
                            });
                            replay.history.push_other(transcript.source(), restored);
                        }
                        transcript.add_open_requests(&kept);
                        mark_answered(transcript, &kept, &self.answered);
                        if let Some(rec) = self.mirrors.recs.get_mut(target) {
                            rec.dialogs(&kept);
                        }
                        waiting_changed = true;
                    }
                }
                Update::Dialogs(scan) => {
                    // The dialogs this session left pending in an earlier
                    // visit join those found before the window, unless what
                    // was read since closes them.
                    let mut scan = scan.clone();
                    if conn.control {
                        scan.restore(self.waiting.remove(&*session).unwrap_or_default());
                        waiting_changed = true;
                    }
                    // Kept as reported, for a rebuild.
                    if let Body::Replay(r) | Body::Deck { replay: r, .. } = &mut *body {
                        let source = transcript.source();
                        r.history.push_other(source, Update::Dialogs(scan.clone()));
                    }
                    transcript.add_open_requests(&scan.open);
                    // Those the app answered already (e.g. before it
                    // opened another session).
                    mark_answered(transcript, &scan.open, &self.answered);
                    if let Some(rec) = self.mirrors.recs.get_mut(target) {
                        rec.dialogs(&scan.open);
                    }
                }
                Update::State(ConnState::Exited(_)) => {
                    // Nothing waits in an ended session.
                    waiting_changed |= self.waiting.remove(&*session).is_some();
                    u.apply_to(transcript);
                }
                Update::Frame { start, .. } => {
                    let (line, facts) = line.as_ref().expect("parsed above");
                    // Before the kept dialogs are restored: a run settling
                    // now settles theirs.
                    if conn.control
                        && facts.run_settled
                        && let Some(kept) = self.waiting.get_mut(&*session)
                    {
                        kept.retain(|d| !d.in_run);
                        waiting_changed = true;
                    }
                    transcript.set_source(line_source(*start));
                    line.apply(transcript);
                }
                _ => u.apply_to(transcript),
            }
            // After the line was applied: the transcript shown starts at
            // the first line kept now, its items before go, and the view
            // keeps its scroll position (`$.current.prepended`). Its mirror
            // is written anew from what is kept.
            if let Some(had_row) = trimmed
                && let Body::Replay(r) | Body::Deck { replay: r, .. } = &mut *body
            {
                rebuild_shown(
                    r,
                    transcript,
                    &self.answered,
                    had_row,
                    true,
                    self.list.quiet_shown,
                );
                if let Some(rec) = self.mirrors.recs.get_mut(target) {
                    rec.rebase(&r.history, r.from.unwrap_or(0));
                }
            }
            // A deck transcript starts over: nothing is recorded until its
            // window.
            if let (Update::State(ConnState::Connecting), Some(rec)) =
                (u, self.mirrors.recs.get_mut(target))
            {
                rec.connecting();
            }
        }
        // A deck session that ended opens as a replay: its mirror goes.
        let ended = updates
            .iter()
            .any(|u| matches!(u, Update::State(ConnState::Exited(_))));
        if ended && self.conns.get(target).is_some_and(|o| o.conn.control) {
            self.drop_open_mirror(target);
        }
        if self.mirror_has_news() {
            self.store_touched();
        }
        // The connection works again after a failure (or a kept transcript
        // resumed): the network may work again for the others too.
        if updates
            .iter()
            .any(|u| matches!(u, Update::Resumed | Update::State(ConnState::Live)))
        {
            self.wake.notify();
        }
        // The outbox: responses to its prompts, the session's end, a start
        // over from a window (which may start after the responses to what
        // it wrote), and a live attachment for a session it writes over it.
        for news in &outbox_news {
            match news {
                OutboxNews::Response(resp) => self.outbox_response(target, resp),
                OutboxNews::IdleAgain => self.outbox_idle_again(target),
            }
        }
        for u in updates {
            match u {
                Update::State(ConnState::Connecting) => self.outbox_resync(target),
                Update::State(ConnState::Exited(_)) => self.outbox_exited(target),
                _ => {}
            }
        }
        if updates.iter().any(|u| {
            matches!(
                u,
                Update::Synced | Update::Resumed | Update::State(ConnState::Live)
            )
        }) {
            self.pump_outbox(target);
        }
        if waiting_changed {
            self.track_waiting();
        }
        if let Some(options) = ask_settings {
            self.ask_model_settings(target, options);
        }
        for reply in unanswered {
            self.done(reply, Ok(json!({})));
        }
        self.track_dialogs(target);
        let Some(OpenSession {
            conn,
            seen,
            last_progress,
            body,
            ..
        }) = self.conns.get_mut(target)
        else {
            return;
        };
        // What arrives while the connection works confirms it (not the
        // mirror's transcript shown meanwhile).
        let stored = matches!(
            body,
            Body::Replay(Replay {
                stored: Some(_),
                ..
            })
        );
        if conn.is_live() && !stored {
            seen.confirmed(now_secs());
        }
        // Replaying the backlog: publishing per batch scrolled the
        // transcript through the whole history for seconds. Publish only a
        // progress status (throttled) until the offset reaches the output
        // size at open, then the whole transcript once. The progress is
        // the display's: only the shown session's redraws.
        if let Some((_, end)) = conn.catch_up {
            let exited = updates.iter().any(|u| {
                matches!(
                    u,
                    Update::State(ConnState::Exited(_)) | Update::State(ConnState::Error(_))
                )
            });
            if conn.offset < end && !exited {
                let now = Instant::now();
                if shown && last_progress.is_none_or(|t| now.duration_since(t) >= PROGRESS_INTERVAL)
                {
                    *last_progress = Some(now);
                    self.mark();
                }
                return;
            }
            conn.catch_up = None;
            *last_progress = None;
        }
        // Caught up (or ended): the new transcript shows.
        if let Body::Replay(r) = body {
            r.stored = None;
        }
        self.mark();
    }

    /// Reads the output before what a transcript built from the output
    /// shows (one step: about [`TRANSCRIPT_STEP_BYTES`] of the lines it
    /// shows, see [`fetch_earlier`]; a read-only replay's or a deck
    /// session's) and rebuilds the transcript with it: the shown
    /// session's (scrolling up is the display's).
    /// The reply comes when it is shown (or failed, or not possible).
    pub(super) fn load_earlier(&mut self, session: &SessionRef, reply: Reply) {
        let (Some(transport), Some(open)) = (self.transport.clone(), self.conn(session)) else {
            return self.done(reply, Ok(json!({})));
        };
        if open.process().is_some() {
            return self.load_earlier_log(session, reply);
        }
        let (Some(until), None) = (
            open.replay().and_then(|r| r.from),
            open.replay().and_then(|r| r.loading.as_ref()),
        ) else {
            return self.done(reply, Ok(json!({})));
        };
        if open.conn.catch_up.is_some() {
            return self.done(reply, Ok(json!({})));
        }
        let target = session;
        let session = open.session.clone();
        // Only the records a transcript omits are left out, as its live
        // lines leave them out.
        let skip = open.transcript.agent().transcript_skip();
        // Answered by the task, or first by a new window that drops it
        // (see `apply_updates`).
        let slot = Rc::new(RefCell::new(Some(reply)));
        let answer = slot.clone();
        let task = self.spawn_task(|weak| async move {
            let r = fetch_earlier(&transport, &session, until, TRANSCRIPT_STEP_BYTES, skip).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            let Some(reply) = answer.borrow_mut().take() else {
                return;
            };
            // The task belongs to the session's replay: a new connection
            // to it (or none) would have dropped it.
            let Some(replay) = e.conns.get_mut(&session).and_then(OpenSession::replay_mut) else {
                return e.done(reply, Ok(json!({})));
            };
            replay.loading = None;
            if replay.from != Some(until) {
                return e.done(reply, Ok(json!({})));
            }
            let result = match r {
                Ok((frames, from)) => {
                    e.prepend_history(&session, frames, from);
                    Ok(json!({}))
                }
                Err(err) => {
                    let text = format!("loading earlier output failed: {err:#}");
                    e.notify(NoticeLevel::Error, text.clone());
                    Err(text)
                }
            };
            e.done(reply, result);
        });
        if let Some(replay) = self.conn_mut(target).and_then(OpenSession::replay_mut) {
            replay.loading = Some((task, slot));
        }
        self.mark();
    }

    /// Reads the output before a process's Log view (one [`LOG_STEP_BYTES`]
    /// step) and puts its lines in front, keeping the lines shown where
    /// they are (`$.log.prepended`). Nothing while the log holds all it can
    /// keep ([`LogBuffer::kept_all`]). The reply comes when they are shown
    /// (or failed, or not possible).
    fn load_earlier_log(&mut self, session: &SessionRef, reply: Reply) {
        let (Some(transport), Some(open)) = (self.transport.clone(), self.conn(session)) else {
            return self.done(reply, Ok(json!({})));
        };
        let Some(p) = open.process() else {
            return self.done(reply, Ok(json!({})));
        };
        let (Some(until), None, false, None) = (
            p.log_from,
            p.log_loading.as_ref(),
            p.log.kept_all(),
            open.conn.catch_up,
        ) else {
            return self.done(reply, Ok(json!({})));
        };
        let target = session;
        let session = open.session.clone();
        let from = until.saturating_sub(LOG_STEP_BYTES);
        let task = self.spawn_task(|weak| async move {
            let r = fetch_earlier_log(&transport, &session, from, until).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            // The task belongs to the process's connection: a new one (or
            // none) would have dropped it.
            let Some(p) = e.conns.get_mut(&session).and_then(OpenSession::process_mut) else {
                return e.done(reply, Ok(json!({})));
            };
            p.log_loading = None;
            if p.log_from != Some(until) {
                return e.done(reply, Ok(json!({})));
            }
            let result = match r {
                Ok(frames) => {
                    let lines: Vec<(u64, String)> = frames
                        .iter()
                        .map(|f| (f.start, strip_ansi(&f.bytes)))
                        .collect();
                    let all = lines.len();
                    let added = p.log.prepend(lines);
                    if added > 0 || all == 0 {
                        // Not all fit: the log starts at its first line
                        // kept, and keeps all it can.
                        p.log_from = if added < all {
                            p.log.first_start()
                        } else {
                            (from > 0).then_some(from)
                        };
                        // The `log_earlier` row stays first, or goes.
                        let added = i64::try_from(added).unwrap_or(i64::MAX);
                        p.log_prepended += added + i64::from(p.log_from.is_some()) - 1;
                    }
                    e.mark();
                    Ok(json!({}))
                }
                Err(err) => {
                    let text = format!("loading earlier output failed: {err:#}");
                    e.notify(NoticeLevel::Error, text.clone());
                    Err(text)
                }
            };
            e.done(reply, result);
        });
        if let Some(p) = self.conn_mut(target).and_then(OpenSession::process_mut) {
            p.log_loading = Some(task);
        }
        self.mark();
    }

    /// Rebuilds a transcript built from the output (a read-only replay's or
    /// a deck session's) with the lines of `frames` (the output from
    /// `from`) in front: the earlier lines, then every update it was built
    /// from, so live lines, notices, reported dialogs and the session's end
    /// stay, the dialogs keep their expiry (when the app saw them is not in
    /// the output) and those the app answered stay answered.
    /// Items keep their keys (they derive from the offsets of their lines,
    /// and the other updates keep their place by offset, see [`History`]),
    /// and `$.current.prepended` grows by exactly how far the items shown
    /// before moved in `$.current.items`. The history may hold more than
    /// [`HISTORY_MAX_BYTES`] now (see [`Replay::push_line_within`]).
    pub(super) fn prepend_history(&mut self, target: &SessionRef, frames: Vec<Frame>, from: u64) {
        let Some(open) = self.conns.get_mut(target) else {
            return;
        };
        let OpenSession {
            transcript, body, ..
        } = open;
        let (Body::Replay(replay) | Body::Deck { replay, .. }) = body else {
            return;
        };
        replay.history.prepend(&frames);
        replay.from = (from > 0).then_some(from);
        replay.loaded = replay.history.bytes.len();
        // Before `track_dialogs` stamps the dialogs it does not know.
        // `$.current.items` had the `earlier` row first.
        rebuild_shown(
            replay,
            transcript,
            &self.answered,
            true,
            false,
            self.list.quiet_shown,
        );
        // Its mirror gets the newest lines it lacks (see
        // `Recorder::prepended`).
        if let Some(rec) = self.mirrors.recs.get_mut(target) {
            rec.prepended(&replay.history, from);
        }
        self.track_dialogs(target);
        if self.mirror_has_news() {
            self.store_touched();
        }
        self.mark();
    }

    /// Sends a command to `target` (a deck session) on the live path: the
    /// driver writes it to the attachment, and the reply comes once it did
    /// (or failed to). Refused, never queued, while the live path does not
    /// take commands ([`Self::live_refusal`]; the actions' guards refuse
    /// those that take only it then), and a prompt while the outbox has
    /// unsent entries for the session (see [`super::outbox`]), which it
    /// would overtake. A refusal or failure
    /// is a warning notice (`$.deck.notices`, a toast) and the action's
    /// error; the transcript keeps only what the session did. A dialog
    /// answer marks its dialog as answered once written.
    pub(super) fn send(&mut self, target: &SessionRef, cmd: AgentCommand<'_>, reply: Reply) {
        let (agent, encoded) = match self.encode(target, cmd, None) {
            Ok(e) => e,
            Err(text) => return self.done(reply, Err(text)),
        };
        let cmd = encoded.value;
        let ty = agent.command_name(&cmd);
        let kind = agent.describe(&cmd);
        // Behind the outbox's prompts, never before them.
        if let Some(text) = self.overtakes_outbox(target, &kind, &ty) {
            self.notify(NoticeLevel::Warning, text.clone());
            return self.done(reply, Err(text));
        }
        match self.submit(target, &cmd) {
            Ok(written) => self.sending(target, cmd, kind, ty, written, reply),
            Err(text) => self.done(reply, Err(text)),
        }
    }

    /// Sends a raw command in `target`'s agent's format (see
    /// [`super::Action::SendRpc`]) on the live path ([`Self::send`]).
    /// (Its guard needs an agent taking raw commands, and the live path.)
    pub(super) fn send_rpc(&mut self, target: &SessionRef, rpc: Value, reply: Reply) {
        self.send(target, AgentCommand::Raw(&rpc), reply);
    }

    /// Switches `target`'s model (see [`super::Action::SetModel`]) on the
    /// live path ([`Self::send`]): only to a model its agent offers now.
    /// (Its guard needs an agent taking model changes, and the live path.)
    pub(super) fn set_model(&mut self, target: &SessionRef, value: &str, reply: Reply) {
        if self.offered(target).is_some_and(|s| !s.offers_model(value)) {
            let text = format!("model `{value}` is not offered: not sent");
            self.notify(NoticeLevel::Warning, text.clone());
            return self.done(reply, Err(text));
        }
        self.send(target, AgentCommand::SetModel { value }, reply);
    }

    /// Switches `target`'s thinking level (see
    /// [`super::Action::SetThinking`]), as [`Self::set_model`].
    pub(super) fn set_thinking(&mut self, target: &SessionRef, value: &str, reply: Reply) {
        if self
            .offered(target)
            .is_some_and(|s| !s.offers_thinking(value))
        {
            let text = format!("thinking level `{value}` is not offered: not sent");
            self.notify(NoticeLevel::Warning, text.clone());
            return self.done(reply, Err(text));
        }
        self.send(target, AgentCommand::SetThinking { value }, reply);
    }

    /// Asks `target`'s agent for the model and the thinking level in use,
    /// and with `options` for those on offer
    /// ([`AgentCommand::AskModelSettings`]), on the keyed path: the answers
    /// come in its output, where the reducer reads them. Only for an agent
    /// the app asks itself ([`AgentId::asks_model_settings`]). Nothing
    /// waits for the answers, and a send that fails is only logged: the
    /// status line goes without what it would have said, and the next
    /// connection asks again.
    fn ask_model_settings(&mut self, target: &SessionRef, options: bool) {
        let asks = [options.then_some(true), Some(false)];
        for options in asks.into_iter().flatten() {
            let cmd = match self.encode(target, AgentCommand::AskModelSettings { options }, None) {
                Ok((_, e)) => e.value,
                Err(text) => return crate::diag!("{} {}: {text}", target.host, target.id),
            };
            if self.live_refusal(Some(target), "model settings").is_some() {
                return;
            }
            let Ok(written) = self.submit(target, &cmd) else {
                return;
            };
            let target = target.clone();
            self.spawn_task(|_| async move {
                if let Ok(Err(e)) = written.await {
                    crate::diag!(
                        "{} {}: model settings not asked: {e}",
                        target.host,
                        target.id
                    );
                }
            })
            .detach();
        }
    }

    /// What `target`'s agent offers to switch to (the guards of
    /// `set_model` and `set_thinking` let them run only while the live
    /// path takes commands).
    fn offered(&self, target: &SessionRef) -> Option<crate::agent::ModelSettingsData> {
        Some(self.conns.get(target)?.transcript.model_settings())
    }

    /// `cmd` in `target`'s agent's format, with command id `id` when
    /// given.
    pub(super) fn encode(
        &self,
        target: &SessionRef,
        cmd: AgentCommand<'_>,
        id: Option<&str>,
    ) -> Result<(AgentId, crate::agent::Encoded), String> {
        let agent = self
            .conns
            .get(target)
            .map(|o| o.transcript.agent())
            .ok_or("no session is open: not sent")?;
        let encoded = agent
            .encode(cmd, id)
            .map_err(|crate::agent::Unsupported(why)| format!("{why}: not sent"))?;
        Ok((agent, encoded))
    }

    /// Answers `target`'s pending dialog `request_id` (see
    /// [`super::Action::AnswerDialog`]) through the outbox (see
    /// [`super::outbox`]), or on the live path where the outbox does not
    /// take it. A dialog that is not shown, no longer pending, already
    /// being answered (its answer not sent yet) or of a method that does
    /// not take `answer` is refused (a warning notice). (Its guard needs
    /// an agent taking dialog answers, a dialog that waits, and the outbox
    /// or the live path.)
    pub(super) fn answer_dialog(
        &mut self,
        target: &SessionRef,
        request_id: String,
        answer: Answer,
        reply: Reply,
    ) {
        let refused = match self
            .conns
            .get(target)
            .map(|o| o.transcript.request(&request_id))
        {
            None => None, // `submit` says why
            Some(None) => Some(format!("no dialog {request_id}: answer not sent")),
            Some(Some(_)) if self.answering.contains(&request_id) => Some(format!(
                "dialog {request_id} is being answered already: answer not sent"
            )),
            Some(Some((_, false))) => Some(format!(
                "dialog {request_id} no longer waits: answer not sent"
            )),
            Some(Some((method, true))) if !answer.fits(method) => Some(format!(
                "a {method} dialog takes {}: answer not sent",
                Answer::expected(method)
            )),
            Some(Some(_)) => None,
        };
        if let Some(text) = refused {
            self.notify(NoticeLevel::Warning, text.clone());
            return self.done(reply, Err(text));
        }
        let Err(reply) = self.queue_answer(target, &request_id, &answer, reply) else {
            return;
        };
        let dialog_answer = AgentCommand::Answer {
            request_id: &request_id,
            answer: &answer,
        };
        let (agent, cmd) = match self.encode(target, dialog_answer, None) {
            Ok((agent, e)) => (agent, e.value),
            Err(text) => return self.done(reply, Err(text)),
        };
        match self.submit(target, &cmd) {
            Ok(written) => {
                // Until it is written (or fails), another answer is
                // refused: pi takes only the first.
                self.answering.insert(request_id);
                let (kind, ty) = (agent.describe(&cmd), agent.command_name(&cmd));
                self.sending(target, cmd, kind, ty, written, reply)
            }
            Err(text) => self.done(reply, Err(text)),
        }
    }

    /// `session`'s connection is about to go or be replaced: the dialogs
    /// pending in it (a deck session's) are kept, to show again when it is
    /// connected again, and its row keeps `needs_attention` meanwhile (see
    /// [`Engine::waiting`](super::Engine)).
    pub(super) fn leave_session(&mut self, session: &SessionRef) {
        let Some(open) = self.conns.get(session).filter(|o| o.conn.control) else {
            return;
        };
        let session = open.session.clone();
        // Kept ones not restored yet (left before the dialogs were
        // reported) stay kept.
        let mut pending: Vec<PendingRequest> = self
            .waiting
            .remove(&session)
            .unwrap_or_default()
            .into_iter()
            .filter(|d| open.transcript.request(d.id()).is_none())
            .collect();
        pending.extend(open.transcript.pending_requests());
        if pending.is_empty() {
            self.waiting.remove(&session);
        } else {
            self.waiting.insert(session, pending);
        }
        self.track_waiting();
    }

    /// Drops the kept dialogs of the sessions whose row says they ended:
    /// nothing waits in them any more. A session without a row (its host
    /// cannot be read, or its row has not arrived yet), or with only a
    /// stored one, keeps them.
    pub(super) fn drop_ended_waiting(&mut self) {
        let list = &self.list;
        let before = self.waiting.len();
        self.waiting.retain(|s, _| {
            list.live_row(s)
                .and_then(SessionInfo::ended_status)
                .is_none()
        });
        if self.waiting.len() != before {
            self.track_waiting();
        }
    }

    /// Drops the kept dialogs that have timed out (and the `waiting`
    /// sessions left without any), and sets a timer for the next one.
    pub(super) fn track_waiting(&mut self) {
        let now = now_ms();
        self.waiting.retain(|_, dialogs| {
            dialogs.retain(|d| d.expires_at.is_none_or(|at| at > now));
            !dialogs.is_empty()
        });
        let next = self
            .waiting
            .values()
            .flatten()
            .filter_map(|d| d.expires_at)
            .min();
        if self.waiting_timer.as_ref().map(|(at, _)| *at) == next {
            return;
        }
        self.waiting_timer = next.map(|at| {
            let wait = Duration::from_millis(at.saturating_sub(now));
            let task = self.spawn_task(|weak| async move {
                Timer::after(wait).await;
                let Some(e) = weak.upgrade() else { return };
                let mut e = e.borrow_mut();
                e.waiting_timer = None;
                e.track_waiting();
                e.mark();
            });
            (at, task)
        });
    }

    /// Keeps `session`'s transcript's dialog timeouts: dialogs seen now get
    /// their latest expiry, those past it are marked `timed out`, and a
    /// timer marks the next one when it expires.
    pub(super) fn track_dialogs(&mut self, session: &SessionRef) {
        let now = now_ms();
        let Some(open) = self.conns.get_mut(session) else {
            return;
        };
        open.transcript.stamp_requests(now);
        let next = open.transcript.expire_requests(now);
        if open.expiry.as_ref().map(|(at, _)| *at) == next {
            return;
        }
        let expiry = next.map(|at| {
            let wait = Duration::from_millis(at.saturating_sub(now));
            let session = session.clone();
            let task = self.spawn_task(|weak| async move {
                Timer::after(wait).await;
                let Some(e) = weak.upgrade() else { return };
                let mut e = e.borrow_mut();
                let Some(open) = e.conns.get_mut(&session) else {
                    return;
                };
                open.expiry = None;
                e.track_dialogs(&session);
                e.mark();
            });
            (at, task)
        });
        if let Some(open) = self.conns.get_mut(session) {
            open.expiry = expiry;
        }
    }

    /// Gives a command (encoded) to `target`'s driver (a deck session's);
    /// the receiver says whether it was written. Refused (see
    /// [`Self::send`] and [`Self::live_refusal`]) with the error, shown as
    /// a warning notice when it is connected.
    fn submit(
        &mut self,
        target: &SessionRef,
        cmd: &Value,
    ) -> Result<oneshot::Receiver<Result<(), String>>, String> {
        let Some(open) = self.conns.get(target) else {
            return Err("no session is open: not sent".into());
        };
        let ty = open.transcript.agent().command_name(cmd);
        if let Some(refused) = self.live_refusal(Some(target), &ty) {
            self.notify(NoticeLevel::Warning, refused.clone());
            return Err(refused);
        }
        let Some(open) = self.conns.get(target) else {
            return Err("no session is open: not sent".into());
        };
        let refused = match &open.body {
            // A one-off keyed send (an interrupt): never queued, as one
            // written late would end a later run; the key (the command's
            // `request_id`) keeps babysit's own retry of it idempotent.
            _ if open.conn.keyed => {
                let session = open.session.clone();
                let key = cmd
                    .get("request_id")
                    .and_then(Value::as_str)
                    .map_or_else(live_key, str::to_owned);
                let line = cmd.to_string();
                let transport = self.guarded_transport();
                let (tx, rx) = oneshot::channel();
                self.spawn_task(|weak| async move {
                    let r = match transport.send_keyed(&session, &key, &line).await {
                        Ok(KeyedSend::Sent { .. }) => Ok(()),
                        // Perhaps written: not a refusal (it may take
                        // effect), so it succeeds with a warning that says so.
                        Ok(KeyedSend::Maybe { error }) => {
                            if let Some(e) = weak.upgrade() {
                                let text = format!("{ty} may not have been written: {error}");
                                let about = Notice {
                                    action: Some(ty),
                                    error: Some(error),
                                    ..Notice::new(NoticeKind::MaybeWritten, ToastLevel::Warning)
                                };
                                e.borrow_mut()
                                    .notify_about(NoticeLevel::Warning, text, about);
                            }
                            Ok(())
                        }
                        Ok(KeyedSend::Unwritten { error } | KeyedSend::Unsupported { error }) => {
                            Err(error)
                        }
                        Err(e) => Err(format!("{e:#}")),
                    };
                    let _ = tx.send(r);
                })
                .detach();
                return Ok(rx);
            }
            Body::Deck { commands, .. } => {
                let (command, written) = Command::new(cmd.clone());
                match commands.unbounded_send(command) {
                    Ok(()) => return Ok(written),
                    Err(_) => format!("not connected: {ty} not sent"),
                }
            }
            // `live_refusal` refused these already.
            Body::Replay(_) | Body::Process(_) => format!("not connected: {ty} not sent"),
        };
        self.notify(NoticeLevel::Warning, refused.clone());
        Err(refused)
    }

    /// Takes the queued steering and follow-up messages out of `target`
    /// ([`AgentCommand::ClearQueue`]), then, when `abort`,
    /// interrupts the run ([`AgentCommand::Abort`], also when taking the
    /// queue fails), as pi's TUI does on Esc (an interrupt alone would go
    /// on with the queued messages). Replies with the texts taken (see
    /// [`super::Action::Abort`] and [`super::Action::Dequeue`]). (Their
    /// guards need an agent taking them, and the live path.)
    pub(super) fn take_queue(&mut self, target: &SessionRef, abort: bool, reply: Reply) {
        // An agent that takes the queue back is asked to first; one that
        // only interrupts (Claude: what was written mid-turn stays and runs
        // after the interrupt) only interrupts, and answers no texts.
        let dequeue = self
            .conns
            .get(target)
            .is_some_and(|o| o.conn.class.capabilities().dequeue);
        let id = clear_queue_id();
        let agent = match self.conns.get(target) {
            Some(o) => o.transcript.agent(),
            None => return self.done(reply, Err("no session is open: not sent".into())),
        };
        let clear = if dequeue {
            match self.encode(target, AgentCommand::ClearQueue, Some(&id)) {
                Ok((_, e)) => Some(e.value),
                Err(text) => return self.done(reply, Err(text)),
            }
        } else {
            None
        };
        let clear_name = clear
            .as_ref()
            .map(|c| agent.command_name(c))
            .unwrap_or_default();
        let cleared = clear.map(|clear| {
            self.submit(target, &clear).map(|written| {
                let (tx, rx) = oneshot::channel();
                if let Some(OpenSession {
                    body: Body::Deck { awaiting, .. },
                    ..
                }) = self.conns.get_mut(target)
                {
                    awaiting.insert(id.clone(), tx);
                }
                (written, rx)
            })
        });
        if !abort && let Some(Err(e)) = &cleared {
            return self.done(reply, Err(e.clone()));
        }
        let aborted = abort.then(|| {
            let abort = agent.encode(AgentCommand::Abort, None);
            let abort = abort.map_err(|crate::agent::Unsupported(why)| format!("{why}: not sent"));
            abort.and_then(|e| {
                let name = agent.command_name(&e.value);
                self.submit(target, &e.value).map(|written| (name, written))
            })
        });
        let session = target.clone();
        self.spawn_task(|weak| async move {
            // Refusals are notices already; failures after that become ones.
            let mut notices = Vec::new();
            let queue = match cleared {
                Some(Ok((written, rx))) => {
                    queue_response(written, rx, agent).await.map_err(|why| {
                        let text = format!("{clear_name} failed: {why}");
                        notices.push(text.clone());
                        text
                    })
                }
                Some(Err(e)) => Err(e),
                None => Ok((Vec::new(), Vec::new())),
            };
            let aborted = match aborted {
                None => Ok(()),
                Some(Err(e)) => Err(e),
                Some(Ok((name, written))) => written
                    .await
                    .unwrap_or_else(|_| Err("not connected: not sent".into()))
                    .map_err(|why| {
                        let text = format!("{name} not sent: {why}");
                        notices.push(text.clone());
                        text
                    }),
            };
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            if let Some(open) = e.conn_mut(&session)
                && let Body::Deck { awaiting, .. } = &mut open.body
            {
                awaiting.remove(&id);
            }
            for text in notices {
                e.notify(NoticeLevel::Warning, text);
            }
            // The texts taken from the queue go back to the client even
            // when the interrupt failed: the agent no longer has them.
            // Without any, the interrupt failed only when it did.
            let result = match (queue, aborted) {
                (Ok((steering, follow_up)), _) if !steering.is_empty() || !follow_up.is_empty() => {
                    Ok(json!({"steering": steering, "follow_up": follow_up}))
                }
                (_, Err(why)) => Err(why),
                (Err(why), Ok(())) if !abort => Err(why),
                _ => Ok(json!({"steering": [], "follow_up": []})),
            };
            e.done(reply, result);
        })
        .detach();
    }

    /// Waits for a command given to `target`'s driver (`cmd`, of kind
    /// `kind`, named `ty`) to be written, then replies: a prompt may name
    /// the session, and a dialog answer shows on its dialog.
    fn sending(
        &mut self,
        target: &SessionRef,
        cmd: Value,
        kind: RawKind,
        ty: String,
        written: oneshot::Receiver<Result<(), String>>,
        reply: Reply,
    ) {
        let session = target.clone();
        let (prompt, answer) = match kind {
            RawKind::Prompt { title } => (title, None),
            RawKind::DialogAnswer { request_id } => (None, request_id),
            RawKind::Other => (None, None),
        };
        self.spawn_task(|weak| async move {
            let r = written
                .await
                .unwrap_or_else(|_| Err("not connected: not sent".into()));
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            if let Some(id) = &answer {
                e.answering.remove(id);
            }
            let result = match r {
                Ok(()) => {
                    if let Some(id) = answer {
                        // Kept answered when the transcript is rebuilt
                        // (`answered`); shown so by the session's
                        // connection, if it is still there.
                        if let Some(o) = e.conn_mut(&session) {
                            o.transcript.request_answered(&id, &cmd);
                        }
                        e.answered.insert(id, cmd.clone());
                    }
                    if let Some(text) = prompt {
                        e.title_from_prompt(session, &text);
                    }
                    Ok(json!({}))
                }
                Err(why) => {
                    let text = format!("{ty} not sent: {why}");
                    e.notify(NoticeLevel::Warning, text.clone());
                    Err(text)
                }
            };
            e.done(reply, result);
        })
        .detach();
    }

    /// Switches the open session's view. Log and Screen exist for processes
    /// only; the Screen view polls screenshots while shown. The process
    /// view chosen is the one every process opens with from then on
    /// (`process_view` in `state.json`).
    pub(super) fn set_view(&mut self, session: &SessionRef, view: View) -> Result<(), String> {
        let Some(open) = self.conn_mut(session) else {
            return self.fail("set_view: no session is open");
        };
        let kind = open.conn.kind();
        let chosen = match (&mut open.body, view) {
            (Body::Deck { .. } | Body::Replay(_), View::Transcript) => return Ok(()),
            (Body::Process(p), View::Log) => {
                p.view = ProcessView::Log;
                SavedView::Log
            }
            (Body::Process(p), View::Screen) => {
                p.view = ProcessView::Screen;
                SavedView::Screen
            }
            (_, v) => {
                let (v, kind) = (v.as_str(), kind.as_str());
                return self.fail(format!("set_view: no `{v}` view for {kind} sessions"));
            }
        };
        if self.is_shown(session) && self.list.process_view != chosen {
            self.list.process_view = chosen;
            self.save_state();
        }
        self.sync_screen_poller();
        Ok(())
    }

    /// Polls screenshots of each process a client displays (one with a
    /// driver) in its Screen view, and stops the others.
    pub(super) fn sync_screen_poller(&mut self) {
        for session in self.conn_refs() {
            self.sync_poller_of(&session);
        }
    }

    fn sync_poller_of(&mut self, session: &SessionRef) {
        let displayed = self.is_displayed(session);
        let Some(open) = self.conns.get_mut(session) else {
            return;
        };
        let has_driver = open.driver.is_some();
        let target = session;
        let session = open.session.clone();
        let Body::Process(p) = &mut open.body else {
            return;
        };
        let Some(transport) = self.transport.clone().filter(|_| has_driver) else {
            return;
        };
        if !displayed || p.view != ProcessView::Screen {
            p.poller = None;
            return;
        }
        if p.poller.is_some() {
            return;
        }
        let poller = self.spawn_task(|weak| async move {
            loop {
                let r = transport.screenshot(&session).await;
                let failed = r.is_err();
                {
                    let Some(e) = weak.upgrade() else { return };
                    let mut e = e.borrow_mut();
                    // The poller belongs to the shown process: showing
                    // another one (or a new connection to it) would have
                    // dropped it.
                    if let Some(p) = e.conns.get_mut(&session).and_then(OpenSession::process_mut) {
                        match r {
                            Ok(screen) => {
                                p.screen = Some(screen);
                                p.screen_error = None;
                            }
                            Err(err) => {
                                p.screen_error = Some(format!("screenshot failed: {err:#}"))
                            }
                        }
                    }
                    e.mark();
                    // Taken after the process ended (its driver read the
                    // end): the screen no longer changes. (Showing the
                    // Screen view again takes another.)
                    let ended = e
                        .conns
                        .get(&session)
                        .and_then(|o| o.driver.as_ref())
                        .is_none_or(|d| d.done.get());
                    if ended {
                        return;
                    }
                }
                let delay = if failed {
                    SCREEN_INTERVAL * 3
                } else {
                    SCREEN_INTERVAL
                };
                Timer::after(delay).await;
            }
        });
        if let Some(p) = self.conn_mut(target).and_then(OpenSession::process_mut) {
            p.poller = Some(poller);
        }
    }
}

/// The most bytes of lines a [`History`] keeps. Beyond it the oldest go
/// ([`Replay::push_line_within`]): the transcript then starts later in the
/// output (its `from` moves on to the first line kept) and is rebuilt from
/// what is kept, and scrolling up reads what went from the session's output
/// again, as for any earlier output. The output is the source of truth, so
/// nothing is lost. Loading earlier output may take a history past it
/// while the session is open (see [`Replay::push_line_within`]); a
/// transcript kept in the cache ([`super::cache`], up to 8) is cut back to
/// it when kept (`Engine::keep_transcript`).
pub(super) const HISTORY_MAX_BYTES: usize = 4 * 1024 * 1024;

/// What a history past [`HISTORY_MAX_BYTES`] is cut back to (three
/// quarters of it: the oldest lines go in batches), and the most bytes of
/// lines a mirror written after loading earlier output keeps
/// ([`super::mirror::Recorder::prepended`]).
pub(super) const HISTORY_CUT_BYTES: usize = HISTORY_MAX_BYTES * 3 / 4;

/// What [`Replay::push_line`] did with a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(super) struct Pushed {
    /// The history kept it (see [`History::push_line`]).
    pub(super) kept: bool,
    /// The oldest lines went for the bound.
    pub(super) trimmed: bool,
}

/// What a transcript built from the output was built from
/// ([`Replay::history`]), in order, to rebuild it with earlier output in
/// front.
///
/// Only what a rebuild needs is kept, as the agent says of each line
/// ([`Keep`]): the records a transcript omits are not (see
/// [`crate::agent::AgentId::transcript_skip`]: its window and earlier output are read without
/// them), and the
/// `message_update` lines of a message go once its `message_end` is kept
/// (that replaces the item its `message_start` made with the whole
/// message, so the rebuilt transcript is the same) unless it calls tools:
/// its tool items are made from those lines. At most
/// [`HISTORY_MAX_BYTES`] of lines are kept (more for a while after earlier
/// output was loaded).
///
/// Every update that is not a line is placed by an offset of the output
/// ([`HistoryOther::at`]), never by a count of lines: putting earlier
/// lines in front or dropping the first ones does not move it, so a
/// rebuild applies it where it was applied, with the key source it had.
#[derive(Debug, Default, Clone)]
pub(super) struct History {
    /// The lines as read, each followed by a LF (see [`history_lines`]):
    /// parsed again to rebuild. Raw bytes take a fraction of the memory of
    /// parsed lines (a quarter to a sixth).
    pub(super) bytes: Vec<u8>,
    /// Where each line starts in the output (its items' keys derive from
    /// it).
    starts: Vec<u64>,
    /// Where each line ends in the output (after its LF): the last one's
    /// is where a replay of its mirror reads on.
    ends: Vec<u64>,
    /// Where each line starts in `bytes`.
    pos: Vec<usize>,
    /// The other updates (notices, connection states, reported dialogs),
    /// in order.
    others: Vec<HistoryOther>,
    /// Where the next line starts at the earliest: past the start of the
    /// last line read (kept or not), or where reading starts. The other
    /// updates are placed here.
    next: u64,
    /// The `message_update` lines (indices) of the message whose
    /// `message_start` was kept last, until its `message_end` (`None` once
    /// it calls a tool).
    streaming: Option<Vec<usize>>,
}

/// What a transcript's mirror keeps of its [`History`] (see
/// [`History::sources`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum HistorySource<'a> {
    /// A line's bytes, from offset `.1` to `.2` (after its LF).
    Line(&'a [u8], u64, u64),
    /// Dialogs reported apart from the output.
    Dialogs(&'a [PendingRequest]),
}

/// An update of [`History`] that is not a line.
#[derive(Debug, Clone)]
struct HistoryOther {
    /// Applied after the lines that start before this offset and before
    /// those that start at it or later.
    at: u64,
    /// The transcript's key source when it was applied.
    source: u64,
    update: Update,
}

impl History {
    /// An empty history of a transcript whose output starts at byte
    /// `from`: the updates kept before its first line are placed there.
    pub(super) fn starting_at(from: u64) -> Self {
        Self {
            next: from,
            ..Self::default()
        }
    }

    /// Keeps a line read, as `keep` (what its agent says of it, see
    /// [`crate::agent::LineFacts`]) asks, unless a rebuild does not need it
    /// (see [`History`]). True when it was kept (for now: the
    /// `message_update` lines of a message may go at its `message_end`):
    /// what is not kept is not recorded in the transcript's mirror either,
    /// which holds what the history holds ([`super::mirror`]).
    pub(super) fn push_line(&mut self, bytes: &[u8], start: u64, end: u64, keep: Keep) -> bool {
        self.next = self.next.max(start.saturating_add(1));
        match keep {
            Keep::Skip => return false,
            Keep::MessageStart => self.streaming = Some(Vec::new()),
            Keep::MessageUpdate { needed } => {
                if let Some(updates) = &mut self.streaming {
                    if needed {
                        // Its tool items come from these lines (keys,
                        // streamed arguments): all are kept.
                        self.streaming = None;
                    } else {
                        updates.push(self.starts.len());
                    }
                }
            }
            Keep::Line | Keep::MessageEnd => {}
        }
        self.add(bytes, start, end);
        if keep == Keep::MessageEnd
            && let Some(updates) = self.streaming.take()
        {
            self.remove(&updates);
        }
        true
    }

    /// Where the newest lines of at most `max` bytes start (one line at
    /// least), when older lines are kept too: what a mirror written of
    /// this history after earlier output was loaded starts with
    /// ([`super::mirror::Recorder::prepended`]).
    pub(super) fn newest_start(&self, max: usize) -> Option<u64> {
        let k = self.first_within(max);
        (k > 0).then(|| self.starts[k])
    }

    /// The first of the newest lines of at most `max` bytes (the last line
    /// when it alone is more; 0 without lines).
    fn first_within(&self, max: usize) -> usize {
        let len = self.bytes.len();
        self.pos
            .iter()
            .position(|&p| len - p <= max)
            .unwrap_or(self.pos.len())
            .min(self.pos.len().saturating_sub(1))
    }

    fn add(&mut self, bytes: &[u8], start: u64, end: u64) {
        self.pos.push(self.bytes.len());
        self.bytes.extend_from_slice(bytes);
        self.bytes.push(b'\n');
        self.starts.push(start);
        self.ends.push(end);
    }

    /// What the mirror of its transcript keeps ([`super::mirror`]), in
    /// order: its lines, each with where it starts and ends, and the
    /// dialogs reported apart from the output, each before the first line
    /// that starts at or after its offset. Notices and connection states
    /// are left out.
    pub(super) fn sources(&self) -> Vec<HistorySource<'_>> {
        let mut out = Vec::new();
        let mut others = self.others.iter().peekable();
        let lines = history_lines(&self.bytes).zip(&self.starts).zip(&self.ends);
        let lines = lines.map(Some).chain([None]);
        for line in lines {
            let upto = line.map_or(u64::MAX, |((_, start), _)| *start);
            while let Some(o) = others.next_if(|o| o.at <= upto) {
                if let Update::Dialogs(scan) = &o.update {
                    out.push(HistorySource::Dialogs(&scan.open));
                }
            }
            if let Some(((line, start), end)) = line {
                out.push(HistorySource::Line(line, *start, *end));
            }
        }
        out
    }

    /// The bytes of line `i` in `bytes`, its LF included.
    fn span(&self, i: usize) -> std::ops::Range<usize> {
        self.pos[i]..self.pos.get(i + 1).copied().unwrap_or(self.bytes.len())
    }

    /// Removes the lines at `indices` (ascending).
    fn remove(&mut self, indices: &[usize]) {
        let Some(&first) = indices.first() else {
            return;
        };
        let cut = self.pos[first];
        let mut tail = Vec::new();
        let (mut starts, mut ends, mut pos) = (Vec::new(), Vec::new(), Vec::new());
        for i in first..self.starts.len() {
            if indices.binary_search(&i).is_ok() {
                continue;
            }
            pos.push(cut + tail.len());
            tail.extend_from_slice(&self.bytes[self.span(i)]);
            starts.push(self.starts[i]);
            ends.push(self.ends[i]);
        }
        self.bytes.truncate(cut);
        self.bytes.append(&mut tail);
        self.starts.truncate(first);
        self.starts.append(&mut starts);
        self.ends.truncate(first);
        self.ends.append(&mut ends);
        self.pos.truncate(first);
        self.pos.append(&mut pos);
    }

    /// Drops the first lines until at most `max` bytes are left (keeping
    /// one line at least): where the first line kept starts, when any
    /// went. The other updates stay where they are (by offset): those of
    /// the lines that went come first.
    fn drop_front(&mut self, max: usize) -> Option<u64> {
        let k = self.first_within(max);
        if k == 0 {
            return None;
        }
        let cut = self.pos[k];
        self.bytes.drain(..cut);
        self.starts.drain(..k);
        self.ends.drain(..k);
        self.pos.drain(..k);
        for p in &mut self.pos {
            *p -= cut;
        }
        if let Some(updates) = &mut self.streaming {
            updates.retain(|&i| i >= k);
            for i in updates.iter_mut() {
                *i -= k;
            }
        }
        self.starts.first().copied()
    }

    /// Keeps an update that is not a line, applied now (after every line
    /// read so far) with the key source `source`.
    pub(super) fn push_other(&mut self, source: u64, update: Update) {
        self.others.push(HistoryOther {
            at: self.next,
            source,
            update,
        });
    }

    /// Puts the lines of `frames` (earlier output, from byte `from`) in
    /// front.
    fn prepend(&mut self, frames: &[Frame]) {
        let mut earlier = History::default();
        for f in frames {
            earlier.add(&f.bytes, f.start, f.end);
        }
        let n = frames.len();
        let shift = earlier.bytes.len();
        earlier.bytes.append(&mut self.bytes);
        earlier.starts.append(&mut self.starts);
        earlier.ends.append(&mut self.ends);
        earlier.pos.extend(self.pos.iter().map(|p| p + shift));
        self.bytes = earlier.bytes;
        self.starts = earlier.starts;
        self.ends = earlier.ends;
        self.pos = earlier.pos;
        if let Some(updates) = &mut self.streaming {
            for i in updates.iter_mut() {
                *i += n;
            }
        }
    }

    /// Applies every update to `t`, in order, each with the key source it
    /// had: the lines, each other update before the first line that starts
    /// at or after its offset.
    pub(super) fn replay(&self, t: &mut Transcript) {
        let mut others = self.others.iter().peekable();
        let mut apply_others = |t: &mut Transcript, upto: u64| {
            while let Some(o) = others.next_if(|o| o.at <= upto) {
                t.set_source(o.source);
                o.update.apply_to(t);
            }
        };
        let lines = history_lines(&self.bytes).zip(self.starts.iter().copied());
        for (line, start) in lines {
            apply_others(t, start);
            apply_frame(t, line, start);
        }
        apply_others(t, u64::MAX);
    }
}

impl Replay {
    /// Keeps a line read for a rebuild, as `keep` asks, within
    /// [`HISTORY_MAX_BYTES`] (see [`Self::push_line_within`]).
    fn push_line(&mut self, bytes: &[u8], start: u64, end: u64, keep: Keep) -> Pushed {
        self.push_line_within(bytes, start, end, keep, HISTORY_MAX_BYTES)
    }

    /// [`Self::push_line`] keeping at most `max` bytes of lines more than
    /// the history held after earlier output was last loaded
    /// ([`Self::loaded`]); beyond, it is cut back to three quarters of
    /// `max` (the oldest lines go in batches; [`HISTORY_CUT_BYTES`] for
    /// [`HISTORY_MAX_BYTES`]). Says whether the line was kept (see
    /// [`History::push_line`]) and whether lines went: then the caller
    /// rebuilds the transcript shown (see [`Self::trim`]).
    ///
    /// The allowance keeps what the user just loaded by scrolling up: cut
    /// at the next line, it would vanish under the view (which would load
    /// it again, and so on) while the session prints.
    pub(super) fn push_line_within(
        &mut self,
        bytes: &[u8],
        start: u64,
        end: u64,
        keep: Keep,
        max: usize,
    ) -> Pushed {
        let kept = self.history.push_line(bytes, start, end, keep);
        let trimmed = self.history.bytes.len() > max.saturating_add(self.loaded)
            && self.history.drop_front(max * 3 / 4).is_some_and(|first| {
                self.from = Some(first);
                self.loaded = 0;
                true
            });
        Pushed { kept, trimmed }
    }

    /// Cuts the history back to at most `max` bytes of lines; when lines
    /// went, the transcript starts at the first line kept (`from`) and `t`,
    /// the transcript shown, is rebuilt from what is kept (see
    /// [`rebuild_shown`]). True when lines went.
    fn trim(
        &mut self,
        max: usize,
        t: &mut Transcript,
        answered: &Answered,
        quiet_shown: bool,
    ) -> bool {
        if self.history.bytes.len() <= max {
            return false;
        }
        let had_row = self.from.is_some();
        let Some(first) = self.history.drop_front(max) else {
            return false;
        };
        self.from = Some(first);
        self.loaded = 0;
        rebuild_shown(self, t, answered, had_row, true, quiet_shown);
        true
    }

    /// Starts over with a deck session's window ([`Update::Window`]): the
    /// lines of `frames`, the output from `from`, after the notices the
    /// history had. Those are keyed from the gap before the window: the
    /// output's offsets need not follow the old ones (a restarted session's
    /// start again from 0). Reported dialogs are not kept: the new scan
    /// reports them. Earlier output still being read is dropped: returns
    /// its request, for the caller to answer first. The lines are of
    /// `agent`'s format.
    #[must_use]
    fn start_window(&mut self, frames: &[Frame], from: u64, agent: AgentId) -> Option<Reply> {
        let pending = self
            .loading
            .take()
            .and_then(|(_, reply)| reply.borrow_mut().take());
        let others = std::mem::take(&mut self.history.others)
            .into_iter()
            .filter(|o| !matches!(o.update, Update::Dialogs(_)))
            .map(|o| HistoryOther {
                at: from,
                source: gap_source(from),
                update: o.update,
            })
            .collect();
        self.history = History::starting_at(from);
        for f in frames {
            let keep = agent.parse(&f.bytes).keep();
            let _ = self.history.push_line(&f.bytes, f.start, f.end, keep);
        }
        self.history.others = others;
        self.from = (from > 0).then_some(from);
        self.loaded = 0;
        pending
    }
}

/// The transcript `replay` was built from, rebuilt, keeping what `old`,
/// the transcript it replaces, knows and the output does not: the dialogs'
/// expiry (see [`Transcript::carry_request_stamps`]), and the dialogs the
/// app answered (`answered`, by request id; pi says nothing when a dialog
/// is answered). Items equal to `old`'s keep their revisions
/// ([`Transcript::keep_revs_of`]): only what changed is published again.
fn rebuilt(replay: &Replay, old: &Transcript, answered: &Answered) -> Transcript {
    let mut t = replay_from(replay.from.unwrap_or(0), old.agent());
    replay.history.replay(&mut t);
    t.carry_request_stamps(old);
    let pending = t.pending_requests();
    mark_answered(&mut t, &pending, answered);
    t.keep_revs_of(old);
    t
}

/// [`rebuilt`] for the same output, more or less of it (`old` built from
/// it too): the status line `old` had from command responses carries over
/// when the rebuild read none (a deck transcript's earlier output is read
/// without them, and the lines that had them may have gone for the bound).
fn rebuilt_keeping_status(replay: &Replay, old: &Transcript, answered: &Answered) -> Transcript {
    let mut t = rebuilt(replay, old, answered);
    t.keep_status_of(old);
    t
}

/// Rebuilds `t`, the transcript `replay` shows, in place after its history
/// changed (earlier output in front, or the oldest lines gone; see
/// [`rebuilt_keeping_status`]), and moves `$.current.prepended` by exactly
/// how far the items shown before moved in `$.current.items`, so a client
/// keeps its scroll position. `had_row`: `$.current.items` had the
/// `earlier` row first. With `keep_pending` (the oldest lines went), the
/// dialogs still pending whose request went with them stay pending: they
/// are kept as reported, before the first line (as the dialogs restored on
/// resuming are), until the output that asked them is loaded again.
/// `quiet_shown`: the rows of `$.current.items` (see [`super::data::shows`]).
fn rebuild_shown(
    replay: &mut Replay,
    t: &mut Transcript,
    answered: &Answered,
    had_row: bool,
    keep_pending: bool,
    quiet_shown: bool,
) {
    let rows_of = |t: &Transcript| -> Vec<u64> {
        t.items
            .iter()
            .filter(|i| super::data::shows(i, quiet_shown))
            .map(|i| i.key)
            .collect()
    };
    let old_keys = rows_of(t);
    let mut new = rebuilt_keeping_status(replay, t, answered);
    let shown = if keep_pending {
        new.pending_requests()
    } else {
        t.pending_requests()
    };
    let lost: Vec<PendingRequest> = t
        .pending_requests()
        .into_iter()
        .filter(|d| !shown.iter().any(|s| s.id() == d.id()))
        .collect();
    if !lost.is_empty() {
        let from = replay.from.unwrap_or(0);
        let others = &mut replay.history.others;
        let i = others.partition_point(|o| o.at <= from);
        others.insert(
            i,
            HistoryOther {
                at: from,
                source: gap_source(from),
                update: Update::Dialogs(RequestScan {
                    open: lost,
                    ..RequestScan::default()
                }),
            },
        );
        new = rebuilt_keeping_status(replay, t, answered);
    }
    let new_first = i64::from(replay.from.is_some());
    let old_first = i64::from(had_row);
    let new_keys = rows_of(&new);
    let new_index: HashMap<u64, usize> = new_keys
        .iter()
        .enumerate()
        .map(|(i, key)| (*key, i))
        .collect();
    let row = |i: usize| i64::try_from(i).unwrap_or(i64::MAX);
    let shift = old_keys
        .iter()
        .enumerate()
        .find_map(|(i, k)| Some(row(*new_index.get(k)?) + new_first - (row(i) + old_first)))
        .unwrap_or(row(new_keys.len()) + new_first - (row(old_keys.len()) + old_first));
    replay.prepended += shift;
    *t = new;
}

/// An empty transcript (of `agent`'s format) of a replay whose output
/// starts at byte `from`, as reading from there starts it
/// ([`Update::Tail`]): what comes before its first line is keyed from
/// `from`, and a transcript that starts inside the output does not know
/// whether a run is active.
pub(super) fn replay_from(from: u64, agent: AgentId) -> Transcript {
    let mut t = Transcript::for_agent(agent);
    t.set_source(gap_source(from));
    if from > 0 {
        t.run_state_unknown();
    }
    t
}

/// Applies a replay's line (`bytes`, starting at byte `start` of the
/// output) to `t`, as [`Update::Frame`] does: its items are keyed from
/// its offset.
pub(super) fn apply_frame(t: &mut Transcript, bytes: &[u8], start: u64) {
    t.set_source(line_source(start));
    t.apply_line(bytes);
}

/// How long [`Engine::take_queue`] waits for the answer to taking the
/// queue back.
const QUEUE_RESPONSE_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(5)
};

/// A key for a one-off keyed send whose command has no request id.
fn live_key() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-live-{n}", client_prefix())
}

/// An id for taking the queue back that no other command (of any client)
/// has: its answer is matched by it.
fn clear_queue_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-clear-queue-{n}", client_prefix())
}

/// The steering and follow-up texts taking the queue back took, once it
/// was written and the agent (`agent`) answered (within
/// [`QUEUE_RESPONSE_TIMEOUT`]).
async fn queue_response(
    written: oneshot::Receiver<Result<(), String>>,
    response: oneshot::Receiver<CommandResponse>,
    agent: AgentId,
) -> Result<(Vec<String>, Vec<String>), String> {
    written
        .await
        .unwrap_or_else(|_| Err("not connected: not sent".into()))
        .map_err(|why| format!("not sent: {why}"))?;
    let timeout = async {
        Timer::after(QUEUE_RESPONSE_TIMEOUT).await;
        None
    };
    let response = async { response.await.ok() };
    let resp = futures::future::select(Box::pin(response), Box::pin(timeout))
        .await
        .factor_first()
        .0
        .ok_or("no response")?;
    if !resp.success {
        return Err(resp.error.unwrap_or_else(|| "failed".into()));
    }
    Ok(agent.queue_taken(&resp))
}

/// The lines of [`History::bytes`] (each is followed by a LF).
fn history_lines(history: &[u8]) -> impl Iterator<Item = &[u8]> {
    history
        .split_inclusive(|b| *b == b'\n')
        .map(|l| &l[..l.len() - 1])
}

/// Shows the dialogs of `dialogs` that the app answered (`answered`, by
/// request id) as answered.
fn mark_answered(t: &mut Transcript, dialogs: &[PendingRequest], answered: &Answered) {
    for d in dialogs {
        if let Some((id, response)) = answered.get_key_value(d.id()) {
            t.request_answered(id, response);
        }
    }
}

/// The extension dialogs the app answered (written), by request id: the
/// response (see [`Engine::answered`](super::Engine)). The last
/// [`Answered::MAX`] answers, the oldest forgotten first: they are kept
/// across runs ([`super::store`]), and a dialog that old no longer waits.
#[derive(Debug, Default)]
pub(super) struct Answered {
    responses: HashMap<String, Value>,
    /// The request ids, oldest first.
    order: std::collections::VecDeque<String>,
}

impl Answered {
    pub(super) const MAX: usize = 1024;

    /// Remembers the answer `response` to dialog `id`.
    pub(super) fn insert(&mut self, id: String, response: Value) {
        if self.responses.insert(id.clone(), response).is_none() {
            self.order.push_back(id);
        }
        while self.order.len() > Self::MAX {
            if let Some(old) = self.order.pop_front() {
                self.responses.remove(&old);
            }
        }
    }

    pub(super) fn get_key_value(&self, id: &str) -> Option<(&String, &Value)> {
        self.responses.get_key_value(id)
    }

    /// Every answer, oldest first.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.order
            .iter()
            .filter_map(|id| self.responses.get_key_value(id))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rec(v: serde_json::Value) -> Vec<u8> {
        v.to_string().into_bytes()
    }

    /// The transcript `replay`'s history rebuilds.
    fn rebuild(replay: &Replay) -> Transcript {
        let mut t = replay_from(replay.from.unwrap_or(0), AgentId::Pi);
        replay.history.replay(&mut t);
        t
    }

    /// The history keeps only what a rebuild needs, and the rebuild is the
    /// transcript the lines make.
    #[test]
    fn a_history_leaves_out_what_a_rebuild_does_not_need() {
        let text = |kind: &str, delta: &str| json!({"type": "message_update", "assistantMessageEvent": {"type": kind, "contentIndex": 0, "delta": delta}});
        let assistant =
            json!({"role": "assistant", "content": [{"type": "text", "text": "hello"}]});
        let records = [
            json!({"type": "agent_start"}),
            json!({"type": "turn_start"}),
            json!({"type": "message_start", "message": {"role": "assistant", "content": []}}),
            text("text_start", ""),
            text("text_delta", "hel"),
            text("text_delta", "lo"),
            json!({"type": "message_end", "message": assistant}),
            json!({"type": "turn_end"}),
            json!({"type": "agent_end"}),
            json!({"type": "agent_settled", "aborted": false}),
        ];
        let mut replay = Replay::default();
        let mut plain = replay_from(0, AgentId::Pi);
        let mut start = 0u64;
        let mut kept = Vec::new();
        for r in &records {
            let bytes = rec(r.clone());
            let line = AgentId::Pi.parse(&bytes);
            let end = start + bytes.len() as u64 + 1;
            let pushed = replay.push_line(&bytes, start, end, line.keep());
            assert!(!pushed.trimmed);
            kept.push(pushed.kept);
            plain.set_source(line_source(start));
            line.apply(&mut plain);
            start += bytes.len() as u64 + 1;
        }
        // agent_start, turn_start, message_start, message_end,
        // agent_settled (`turn_end` and `agent_end` are omitted); the
        // `message_update` lines were kept until the `message_end`.
        assert_eq!(replay.history.starts.len(), 5);
        assert_eq!(
            kept,
            [true, true, true, true, true, true, true, false, false, true]
        );
        assert_eq!(rebuild(&replay).to_value(), plain.to_value());
    }

    /// A history leaves out the records a transcript omits (pi's
    /// `TRANSCRIPT_SKIP`, e.g. the `toolResult` messages), and its
    /// rebuild shows the same as the live transcript.
    #[test]
    fn a_history_leaves_out_omitted_records() {
        let result = json!({"content": [{"type": "text", "text": "ok"}], "details": {}});
        let tool_result = json!({"role": "toolResult", "toolCallId": "c1", "toolName": "job",
            "content": [{"type": "text", "text": "ok"}], "isError": false, "timestamp": 3});
        let records = [
            json!({"type": "agent_start"}),
            json!({"type": "message_end", "message": {"role": "assistant", "timestamp": 2,
                "content": [{"type": "toolCall", "id": "c1", "name": "job",
                    "arguments": {"command": "a"}}]}}),
            json!({"type": "tool_execution_start", "toolCallId": "c1", "toolName": "job",
                "args": {"command": "a"}}),
            json!({"type": "tool_execution_end", "toolCallId": "c1", "toolName": "job",
                "result": result, "isError": false}),
            json!({"type": "message_start", "message": tool_result}),
            json!({"type": "message_end", "message": tool_result}),
            json!({"type": "agent_settled", "aborted": false}),
        ];
        let mut replay = Replay::default();
        let mut plain = replay_from(0, AgentId::Pi);
        let mut start = 0u64;
        let mut kept = Vec::new();
        for r in &records {
            let bytes = rec(r.clone());
            let line = AgentId::Pi.parse(&bytes);
            let end = start + bytes.len() as u64 + 1;
            kept.push(replay.push_line(&bytes, start, end, line.keep()).kept);
            plain.set_source(line_source(start));
            line.apply(&mut plain);
            start = end;
        }
        assert_eq!(kept, [true, true, true, true, false, false, true]);
        assert_eq!(rebuild(&replay).to_value(), plain.to_value());
    }

    /// An empty history of output that starts later places the updates
    /// kept before its first line there: earlier output put in front comes
    /// before them.
    #[test]
    fn a_history_starting_later_places_its_first_updates_there() {
        let early = rec(user("early"));
        let late = rec(user("late"));
        let from = early.len() as u64 + 1;
        let mut h = History::starting_at(from);
        h.push_other(
            gap_source(from),
            Update::Notice {
                level: NoticeLevel::Info,
                text: "before late".into(),
            },
        );
        let end = from + late.len() as u64 + 1;
        assert!(h.push_line(&late, from, end, AgentId::Pi.parse(&late).keep()));
        let frame = Frame {
            bytes: early,
            start: 0,
            end: from,
            marker: false,
        };
        h.prepend(&[frame]);
        let mut t = replay_from(0, AgentId::Pi);
        h.replay(&mut t);
        let texts: Vec<String> = t.items.iter().map(|i| i.to_value().to_string()).collect();
        assert_eq!(texts.len(), 3, "{texts:#?}");
        assert!(texts[0].contains("early"), "{texts:#?}");
        assert!(texts[1].contains("before late"), "{texts:#?}");
        assert!(texts[2].contains("late"), "{texts:#?}");
    }

    /// Beyond its bound the oldest lines go: the transcript then starts at
    /// the first line kept, whose earlier output loads again.
    #[test]
    fn a_history_beyond_its_bound_starts_later() {
        let mut replay = Replay::default();
        let mut start = 0u64;
        let mut starts = Vec::new();
        for i in 0..100 {
            let bytes = rec(json!({"type": "message_end",
                "message": {"role": "user", "content": format!("{i} {}", "x".repeat(100))}}));
            starts.push(start);
            let end = start + bytes.len() as u64 + 1;
            let _ =
                replay.push_line_within(&bytes, start, end, AgentId::Pi.parse(&bytes).keep(), 2000);
            start += bytes.len() as u64 + 1;
        }
        assert!(replay.history.bytes.len() <= 2000);
        let first = replay.from.expect("starts later");
        assert_eq!(replay.history.starts.first(), Some(&first));
        assert!(starts.contains(&first));
        let t = rebuild(&replay);
        assert_eq!(t.items.len(), replay.history.starts.len());
    }

    fn user(text: &str) -> serde_json::Value {
        json!({"type": "message_end", "message": {"role": "user", "content": text}})
    }

    /// A transcript built from the output as `apply_updates` builds it,
    /// with its history bounded to `max` bytes, next to the same updates
    /// applied plainly to one transcript (`plain`: what a rebuild from the
    /// whole output must show).
    struct Live {
        replay: Replay,
        t: Transcript,
        plain: Transcript,
        frames: Vec<Frame>,
        start: u64,
        max: usize,
        trims: usize,
    }

    impl Live {
        fn new(max: usize) -> Self {
            Self {
                replay: Replay::default(),
                t: replay_from(0, AgentId::Pi),
                plain: replay_from(0, AgentId::Pi),
                frames: Vec::new(),
                start: 0,
                max,
                trims: 0,
            }
        }

        fn line(&mut self, v: serde_json::Value) -> u64 {
            let bytes = rec(v);
            let line = AgentId::Pi.parse(&bytes);
            let start = self.start;
            let had_row = self.replay.from.is_some();
            let end = start + bytes.len() as u64 + 1;
            let trimmed = self
                .replay
                .push_line_within(&bytes, start, end, line.keep(), self.max)
                .trimmed;
            for t in [&mut self.t, &mut self.plain] {
                t.set_source(line_source(start));
                line.apply(t);
            }
            if trimmed {
                self.trims += 1;
                rebuild_shown(
                    &mut self.replay,
                    &mut self.t,
                    &Answered::default(),
                    had_row,
                    true,
                    true,
                );
            }
            self.start += bytes.len() as u64 + 1;
            self.frames.push(Frame {
                start,
                end: self.start,
                bytes,
                marker: false,
            });
            start
        }

        fn other(&mut self, u: Update) {
            self.replay.history.push_other(self.t.source(), u.clone());
            u.apply_to(&mut self.t);
            u.apply_to(&mut self.plain);
        }

        /// Loads the whole output before the transcript's start again, the
        /// lines `keep` keeps (as `prepend_history` does).
        fn load_all(&mut self, keep: impl Fn(&Frame) -> bool) {
            let until = self.replay.from.expect("starts later");
            let frames: Vec<Frame> = self
                .frames
                .iter()
                .filter(|f| f.start < until && keep(f))
                .cloned()
                .collect();
            self.replay.history.prepend(&frames);
            self.replay.from = None;
            self.replay.loaded = self.replay.history.bytes.len();
            rebuild_shown(
                &mut self.replay,
                &mut self.t,
                &Answered::default(),
                true,
                false,
                true,
            );
        }

        fn keys_unique(&self) -> bool {
            let mut keys: Vec<u64> = self.t.items.iter().map(|i| i.key).collect();
            let n = keys.len();
            keys.sort_unstable();
            keys.dedup();
            keys.len() == n
        }
    }

    /// A notice applied after a line that went for the bound keeps its
    /// place by offset: when that line is read again, the notice follows
    /// it, keyed as it was, never after the earlier lines with the key of
    /// that line's first item.
    #[test]
    fn a_notice_of_a_line_that_went_keeps_its_place_and_key() {
        let pad = "x".repeat(200);
        let mut live = Live::new(1500);
        live.line(user(&format!("a {pad}")));
        let b = live.line(user(&format!("b {pad}")));
        live.other(Update::Notice {
            level: NoticeLevel::Info,
            text: "after b".into(),
        });
        live.line(user(&format!("c {pad}")));
        for i in 0..10 {
            live.line(user(&format!("{i} {pad}")));
        }
        assert!(live.replay.from.is_some_and(|f| f > b), "b went");
        assert!(live.trims > 0);
        assert!(live.keys_unique());
        // The notice is shown first, after the `earlier` row.
        assert_eq!(live.t.items[0].to_value()["text"], "after b");
        live.load_all(|_| true);
        assert!(live.keys_unique(), "{:#?}", live.t.items);
        assert_eq!(live.t.to_value(), live.plain.to_value());
    }

    /// A command response that went for the bound comes back with the
    /// output read again, as every response is read (only the records a
    /// transcript omits are left out): its row and its error notice show
    /// once. The status line from a successful response that went stays.
    #[test]
    fn a_response_that_went_comes_back_in_place() {
        let pad = "x".repeat(200);
        let response = |cmd: &str, ok: bool| {
            json!({"type": "response", "id": "babysit-app-1-1", "command": cmd, "success": ok,
                "error": (!ok).then_some("nope"), "data": ok.then(|| json!({"model": "m"}))})
        };
        let mut live = Live::new(1500);
        live.line(user(&format!("a {pad}")));
        live.line(response("get_state", true));
        live.line(response("prompt", false));
        live.line(user(&format!("b {pad}")));
        for i in 0..10 {
            live.line(user(&format!("{i} {pad}")));
        }
        assert!(live.trims > 0);
        assert_eq!(
            live.t.pi().state,
            Some(json!({"model": "m"})),
            "carried over"
        );
        live.load_all(|_| true);
        assert!(live.keys_unique(), "{:#?}", live.t.items);
        let notices = live
            .t
            .items
            .iter()
            .filter(|i| i.to_value()["text"] == "prompt failed: nope")
            .count();
        assert_eq!(notices, 1, "{:#?}", live.t.items);
        assert_eq!(live.t.to_value(), live.plain.to_value());
    }

    /// A dialog still pending whose request went for the bound stays
    /// pending, and shows once when that output is read again.
    #[test]
    fn a_pending_dialog_whose_request_went_stays() {
        let pad = "x".repeat(200);
        let mut live = Live::new(1500);
        live.line(
            json!({"type": "extension_ui_request", "id": "q1", "method": "confirm",
            "title": "Proceed?", "message": ""}),
        );
        for i in 0..12 {
            live.line(user(&format!("{i} {pad}")));
        }
        assert!(live.trims > 0);
        let pending = |t: &Transcript| t.pending_requests().len();
        assert_eq!(pending(&live.t), 1);
        live.load_all(|_| true);
        assert_eq!(pending(&live.t), 1);
        assert!(live.keys_unique(), "{:#?}", live.t.items);
        let dialogs = live
            .t
            .items
            .iter()
            .filter(|i| matches!(i.body, crate::transcript::ItemBody::Request { .. }))
            .count();
        assert_eq!(dialogs, 1, "{:#?}", live.t.items);
    }

    /// When the oldest lines go, the transcript shown is rebuilt from the
    /// first line kept, and `prepended` moves by exactly how far the items
    /// still shown moved, the `earlier` row included.
    #[test]
    fn lines_that_go_for_the_bound_leave_the_view_where_it_was() {
        let pad = "x".repeat(200);
        let mut live = Live::new(1500);
        // The rows of the items shown (the `earlier` row counts).
        let rows = |live: &Live| -> HashMap<u64, i64> {
            let first = i64::from(live.replay.from.is_some());
            live.t
                .items
                .iter()
                .enumerate()
                .map(|(i, item)| (item.key, i as i64 + first))
                .collect()
        };
        for i in 0..20 {
            let (trims, old_rows, old_prepended) = (live.trims, rows(&live), live.replay.prepended);
            live.line(user(&format!("{i} {pad}")));
            // The transcript shown is what its history rebuilds.
            assert_eq!(live.t.to_value(), rebuild(&live.replay).to_value());
            if live.trims == trims {
                assert_eq!(live.replay.prepended, old_prepended);
                continue;
            }
            let new_rows = rows(&live);
            let kept: Vec<(i64, i64)> = old_rows
                .iter()
                .filter_map(|(k, old)| Some((*old, *new_rows.get(k)?)))
                .collect();
            assert!(!kept.is_empty() && kept.len() < old_rows.len());
            for (old, new) in kept {
                assert_eq!(new - old, live.replay.prepended - old_prepended);
            }
        }
        assert!(live.trims >= 2);
    }

    /// Kept in the cache, a history past its bound (earlier output loaded)
    /// is cut back to it, and the transcript kept is rebuilt from it.
    #[test]
    fn a_history_is_cut_back_to_its_bound_when_kept() {
        let pad = "x".repeat(200);
        let mut live = Live::new(1500);
        for i in 0..12 {
            live.line(user(&format!("{i} {pad}")));
        }
        live.load_all(|_| true);
        assert!(live.replay.history.bytes.len() > 1500);
        assert!(
            live.replay
                .trim(1500, &mut live.t, &Answered::default(), true)
        );
        assert!(live.replay.history.bytes.len() <= 1500);
        assert_eq!(
            live.replay.history.starts.first().copied(),
            live.replay.from
        );
        assert_eq!(live.t.to_value(), rebuild(&live.replay).to_value());
        assert!(
            !live
                .replay
                .trim(1500, &mut live.t, &Answered::default(), true)
        );
    }

    /// Loading earlier output rebuilds the transcript, but the items shown
    /// before keep their revisions: only the earlier ones are published.
    #[test]
    fn loading_earlier_output_keeps_the_revisions_of_items_shown() {
        let pad = "x".repeat(200);
        let mut live = Live::new(1500);
        for i in 0..12 {
            live.line(user(&format!("{i} {pad}")));
        }
        assert!(live.replay.from.is_some());
        let before: HashMap<u64, u64> = live.t.items.iter().map(|i| (i.key, i.rev())).collect();
        live.load_all(|_| true);
        let mut kept = 0;
        for item in &live.t.items {
            match before.get(&item.key) {
                Some(rev) => {
                    assert_eq!(item.rev(), *rev, "item {} kept its revision", item.key);
                    kept += 1;
                }
                None => assert!(!before.values().any(|r| *r == item.rev())),
            }
        }
        assert_eq!(kept, before.len());
        assert!(live.t.items.len() > kept);
        assert_eq!(live.t.to_value(), rebuild(&live.replay).to_value());
    }
}
