//! The open session: how it opens (by kind and liveness), its driver and
//! the updates it applies, and the actions on it (commands, view, load
//! earlier).
//!
//! One session is open at a time ([`Engine::open`]). What it holds besides
//! its connection, driver and transcript depends on how it was opened
//! ([`Body`]), so no field is there for a kind it does not apply to.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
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
use super::stale::Seen;
use super::{Engine, Reply, now_secs};
use crate::framing::Frame;
use crate::pi::reducer::{NoticeLevel, OpenDialog, Transcript, apply};
use crate::pi::rpc::{DialogAnswer, Kind, Line, Response, command};
use crate::pi::sync::{
    Command, ConnState, Start, SyncState, Update, client_prefix, gap_source, line_source,
    run_session_from,
};
use crate::screen::Screen;
use crate::sessions::{SessionKind, classify};
use crate::tail::{LogBuffer, TRANSCRIPT_STEP_BYTES, TailMode, fetch_earlier, run_tail};
use crate::transport::{SessionInfo, SessionRef, SessionStatus, Transport as _};

/// Now, in milliseconds since the epoch (the clock of dialog timeouts:
/// the app's own, never compared with pi's timestamps).
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// How often the Screen view takes a screenshot.
const SCREEN_INTERVAL: Duration = Duration::from_secs(1);
/// How long opening a session waits for its row in the session list.
/// (Short in tests, where every host has reported at once.)
const PENDING_OPEN_TIMEOUT: Duration = if cfg!(test) {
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
    pub kind: SessionKind,
    /// Opened with the deck driver (attached; commands can be written). A
    /// deck session that no longer runs is opened read-only (replayed).
    pub control: bool,
    pub state: ConnState,
    pub offset: u64,
    /// While replaying the backlog of a read-only session: the start of the
    /// replay and the output size when reading began. Cleared once the
    /// offset reaches the end; until then the view is not redrawn per batch.
    pub catch_up: Option<(u64, u64)>,
}

impl Connection {
    pub fn new(session: &SessionRef, kind: SessionKind, control: bool) -> Self {
        Self {
            host: session.host.clone(),
            id: session.id.clone(),
            kind,
            control,
            state: ConnState::Connecting,
            offset: 0,
            catch_up: None,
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
    /// does not have it ([`Engine::follow_open_row`]).
    pub(super) unconfirmed: bool,
    /// Last progress redraw while replaying a read-only backlog.
    last_progress: Option<Instant>,
    /// When the next pending dialog times out (milliseconds since the
    /// epoch), and the timer that marks it then.
    expiry: Option<(u64, Task<()>)>,
}

/// What an open session holds for the way it was opened.
pub(super) enum Body {
    /// A deck session that runs, attached: commands are written to it.
    Deck {
        /// To the driver, which writes them while attached.
        commands: mpsc::UnboundedSender<Command>,
        /// Commands whose response the engine waits for (`clear_queue`),
        /// by id. Dropped with the session: the waiters then give up.
        awaiting: HashMap<String, oneshot::Sender<Response>>,
        /// The driver's command ids and sync phase, kept with the
        /// transcript when the session is switched away from.
        sync: Rc<RefCell<SyncState>>,
        /// The transcript is synced: every line before `conn.offset` is
        /// applied to it and none after (from a snapshot, or resumed from
        /// the cache).
        synced: bool,
        /// The dialogs pi may still wait for are in the transcript: those
        /// the scan of the output before the snapshot found were applied
        /// (`Update::Dialogs`), or it resumed a kept transcript, which has
        /// them. Only then can it be kept and resumed: a resumed transcript
        /// never reads the output before its offset, so dialogs not reported
        /// before it was kept would never show.
        dialogs_reported: bool,
        /// Until the transcript syncs: the last output before the attach,
        /// replayed as a read-only transcript would show it
        /// ([`Update::Preview`]), whose items `$.current.items` shows
        /// meanwhile. Only shown: never written to, kept or cached, and
        /// without an `earlier` row; everything else (state, stats,
        /// dialogs) is the transcript's, and its pending dialogs show as
        /// closed (nobody answers in it). Dropped whenever `synced` changes
        /// and when the driver ends (exited, or failed).
        preview: Option<Box<Transcript>>,
    },
    /// A read-only transcript replayed from the session's output, with
    /// load earlier: `pi_rpc` sessions, and deck sessions that do not run
    /// (or when the engine only observes). Nothing can be written to it.
    Replay(Replay),
    /// A process: read-only Log and Screen views.
    Process(Process),
}

/// See [`Body::Replay`].
#[derive(Default)]
pub(super) struct Replay {
    /// What the transcript was built from, to rebuild it (notices and the
    /// session's end included) when earlier output is loaded.
    pub(super) history: History,
    /// Where the transcript's output starts, when it does not start at
    /// byte 0 (`$.current.items` has an `earlier` row first).
    pub(super) from: Option<u64>,
    /// Earlier output being read.
    pub(super) loading: Option<Task<()>>,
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
}

/// See [`Body::Process`].
pub(super) struct Process {
    pub(super) view: ProcessView,
    pub(super) log: LogBuffer,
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
    /// and `start` for a deck session).
    fn new(conn: &Connection, deck: Option<(mpsc::UnboundedSender<Command>, &Start)>) -> Self {
        if conn.control {
            // Without a driver (`ui render`): nothing reads the commands.
            let (commands, sync, resumed) = match deck {
                Some((commands, start)) => (commands, start.sync.clone(), start.resume.is_some()),
                None => (mpsc::unbounded().0, Rc::default(), false),
            };
            Body::Deck {
                commands,
                awaiting: HashMap::new(),
                sync,
                synced: resumed,
                dialogs_reported: resumed,
                preview: None,
            }
        } else if conn.kind == SessionKind::Process {
            Body::Process(Process {
                view: ProcessView::Log,
                log: LogBuffer::default(),
                screen: None,
                screen_error: None,
                poller: None,
            })
        } else {
            Body::Replay(Replay::default())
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
            body: Body::new(&conn, None),
            conn,
            driver: None,
            transcript,
            seen: Seen::default(),
            unconfirmed: false,
            last_progress: None,
            expiry: None,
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
            Body::Replay(r) => tasks.extend(r.loading),
            Body::Process(p) => tasks.extend(p.poller),
            Body::Deck { .. } => {}
        }
        tasks
    }

    /// The transcript whose items `$.current.items` shows: a deck session's
    /// preview while it has one ([`Body::Deck`]), a replay's mirror while
    /// it catches up without it ([`Replay::stored`]), else the transcript.
    pub(super) fn shown_transcript(&self) -> &Transcript {
        match &self.body {
            Body::Deck {
                preview: Some(p), ..
            } => p,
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

    pub(super) fn replay(&self) -> Option<&Replay> {
        match &self.body {
            Body::Replay(r) => Some(r),
            _ => None,
        }
    }

    fn replay_mut(&mut self) -> Option<&mut Replay> {
        match &mut self.body {
            Body::Replay(r) => Some(r),
            _ => None,
        }
    }

    pub(super) fn process(&self) -> Option<&Process> {
        match &self.body {
            Body::Process(p) => Some(p),
            _ => None,
        }
    }

    fn process_mut(&mut self) -> Option<&mut Process> {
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

impl Engine {
    /// The open session's ref.
    pub(super) fn current_ref(&self) -> Option<SessionRef> {
        self.open.as_ref().map(|o| o.session.clone())
    }

    /// The kind of `session` from its list row. Sessions not in the list are
    /// treated as processes (read-only), so the app never writes to a
    /// session it cannot classify.
    pub(super) fn kind_of(&self, session: &SessionRef) -> SessionKind {
        self.list
            .row(session)
            .map(classify)
            .or_else(|| {
                self.open
                    .as_ref()
                    .filter(|o| o.session == *session)
                    .map(|o| o.conn.kind)
            })
            .unwrap_or(SessionKind::Process)
    }

    /// Keeps the open session in line with its row: a session opened before
    /// its row arrived reopens when the row gives another kind, one opened
    /// from a stored row reopens when this run's row says it opens another
    /// way (see [`OpenSession::unconfirmed`]), and a driver still reading
    /// is told when the row says the session ended (a dead session's output
    /// never ends on its own). A stored row says nothing about whether the
    /// session ended.
    pub(super) fn follow_open_row(&mut self) {
        let Some(open) = &self.open else { return };
        let Some(row) = self.list.row(&open.session) else {
            // Opened from a stored row, and this run's list of its host
            // does not have it: opened again read-only (see `open_as`).
            if open.unconfirmed && !self.list.unconfirmed.contains(&open.session.host) {
                let (session, kind) = (open.session.clone(), open.conn.kind);
                self.open_as(session, kind, true);
            }
            return;
        };
        let kind = classify(row);
        let ended = row.ended_status();
        if kind != open.conn.kind {
            let session = open.session.clone();
            self.open_session_as(session, kind);
            return;
        }
        if self.list.row_is_stored(&open.session) {
            return;
        }
        if open.unconfirmed {
            let control = kind == SessionKind::Deck && ended.is_none() && !self.observe_only;
            if open.driver.is_none() || open.conn.control != control {
                let session = open.session.clone();
                return self.open_as(session, kind, true);
            }
            if let Some(open) = self.open.as_mut() {
                open.unconfirmed = false;
            }
        }
        if let Some(status) = ended
            && let Some(driver) = self.open.as_mut().and_then(|o| o.driver.as_mut())
            && let Some(end) = driver.end.take()
        {
            let _ = end.send(status);
        }
    }

    /// Reopens the session opened last once the list shows it. Hosts
    /// report separately, so it waits up to [`PENDING_OPEN_TIMEOUT`] for its
    /// row; a session no longer listed is not opened.
    pub(super) fn restore_session(&mut self) {
        let Some(session) = self.list.last_session.clone() else {
            return;
        };
        if self.open.is_some() || self.pending_open.is_some() {
            return;
        }
        if self.list.is_listed(&session) {
            return self.open_session(session);
        }
        self.pending_restore = Some(session.clone());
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

    /// Opens `session` with the kind of its list row (see [`Self::kind_of`]),
    /// once the first list has arrived.
    pub(super) fn open_session(&mut self, session: SessionRef) {
        self.open_listed(session, false);
    }

    /// Opens the session a `babysit://open` link names, shown in the view
    /// of a session on `from` (`None`: from outside), with its host
    /// resolved (see [`crate::link::resolve`]). Opened as
    /// [`Self::open_session`] does, whether the filter or a closed host
    /// section hides its row or not; a session its host does not list is
    /// not found (a notice), not opened. A host the app does not know is
    /// never connected to (see [`Self::unknown_link_host`]).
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
        self.notify(NoticeLevel::Error, text);
        self.mark();
    }

    /// See [`Self::open_session`] and [`Self::open_link`] (`link`).
    fn open_listed(&mut self, session: SessionRef, link: bool) {
        // Any open replaces a pending restore.
        self.pending_restore = None;
        // Its kind comes from its list row. Each host's list arrives on its
        // own, so a session not listed yet waits for its row, up to
        // PENDING_OPEN_TIMEOUT (then it opens as what the list says now).
        // A link waits only LINK_ROW_GRACE when its host has reported, and
        // a session its host still does not list then was not found. One
        // timer per open: asking again while it waits starts no other.
        // When the row arrives later with another kind, the session reopens
        // as that (see `follow_open_row`).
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
            let wait = if link && self.list.healthy_hosts.contains(&session.host) {
                LINK_ROW_GRACE
            } else {
                PENDING_OPEN_TIMEOUT
            };
            self.spawn_task(|weak| async move {
                Timer::after(wait).await;
                let Some(e) = weak.upgrade() else { return };
                let mut e = e.borrow_mut();
                if e.pending_open.as_ref().map(|p| p.seq) == Some(seq) {
                    e.pending_open = None;
                    e.pending_open_ended(session, link);
                    e.mark();
                }
            })
            .detach();
            return;
        }
        self.pending_open = None;
        let kind = self.kind_of(&session);
        self.open_session_as(session, kind);
    }

    /// The wait for `session`'s row is over and the row is not there. A
    /// link's session that its host lists fine without it was not found;
    /// anything else opens as what the list says now (a host that has not
    /// reported, or cannot be read, may still have it).
    fn pending_open_ended(&mut self, session: SessionRef, link: bool) {
        // A link waited for its host to become known (see `open_link`):
        // one still unknown (`babysit hosts` failing, or this machine's
        // tailnet name never told) is not connected to.
        if link && !self.list.knows_host(&session.host) {
            return self.unknown_link_host(&session);
        }
        if link && self.list.healthy_hosts.contains(&session.host) {
            let text = format!(
                "session {} not found on {}",
                session.id,
                crate::sessions::host_label(&session.host)
            );
            // An error, as an action that failed: the open did.
            return self.notify(NoticeLevel::Error, text);
        }
        let kind = self.kind_of(&session);
        self.open_session_as(session, kind);
    }

    /// Opens `session` as `kind`, replacing the open one: a deck session
    /// that runs (by its row) with the deck driver, anything else
    /// read-only. Opening the open session again only reconnects when its
    /// driver has stopped or it would now open as another kind.
    ///
    /// A deck session switched away from keeps its transcript in the cache
    /// ([`super::cache`]); reopened, it shows that at once and resumes from
    /// its offset, unless its row says it started again since. Without one,
    /// a transcript's mirror in the store ([`super::mirror`]: a deck
    /// session's, a replay's) shows at once, and its driver reads on from
    /// where it ends; so does a deck session opened from a stored row,
    /// until its driver starts.
    ///
    /// A session whose row is a stored one (its host's list has not arrived
    /// in this run) opens as [`OpenSession::unconfirmed`] says.
    pub(super) fn open_session_as(&mut self, session: SessionRef, kind: SessionKind) {
        self.open_as(session, kind, false);
    }

    /// See [`Self::open_session_as`]; `again`: opens the open session again
    /// even when its driver runs (it was opened from a stored row, and its
    /// host's list arrived, see [`Self::follow_open_row`]). Opened again
    /// so while the list does not have it, it opens read-only.
    fn open_as(&mut self, session: SessionRef, kind: SessionKind, again: bool) {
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
        let control =
            kind == SessionKind::Deck && row_ended.is_none() && !unlisted && !self.observe_only;
        let deferred = stored && control;
        // A deck session that ends while open keeps its driver (told by
        // `follow_open_row`) and its transcript.
        if !again
            && self.open.as_ref().is_some_and(|o| {
                o.session == session
                    && o.conn.kind == kind
                    && o.driver.as_ref().is_some_and(|d| !d.done.get())
            })
        {
            return;
        }
        if let Some(left) = self.current_ref().filter(|s| *s != session) {
            self.outbox_left(&left);
        }
        self.leave_open_session();
        // A deck driver reports the dialogs that wait, and those kept from
        // earlier join them then (see `apply_updates`); until then the row
        // keeps `needs_attention`. An ended session's (this one's, or the
        // one just left, whose row ended before its driver read the end) no
        // longer wait.
        self.drop_ended_waiting();
        // After `leave_open_session`, which reads the open transcript.
        self.keep_open_transcript();
        self.close_session();
        self.pending_restore = None;
        if self.list.last_session.as_ref() != Some(&session) {
            self.list.last_session = Some(session.clone());
            self.save_state();
        }
        let Some(transport) = self.transport.clone() else {
            self.notify(
                NoticeLevel::Error,
                "cannot open sessions here (no transport)",
            );
            return self.mark();
        };
        let mut conn = Connection::new(&session, kind, control);
        // What a stored row shows is as old as the host's stored list.
        let host_seen = Seen::stored(self.list.host_seen.get(&session.host).copied());
        // A mirror or a kept transcript belongs to this start only.
        let started_at = self.list.row(&session).and_then(|r| r.started_at.clone());
        if deferred {
            // Its mirror shows (as old as it is) until the driver starts.
            let mirrored = self.load_mirror(&session, mirror::Kind::Deck, started_at.as_deref());
            let (transcript, seen) = match mirrored {
                Some((
                    Mirrored {
                        source: Source::Deck { transcript, offset },
                        ..
                    },
                    seen,
                )) => {
                    conn.offset = offset;
                    (transcript, seen)
                }
                _ => (Transcript::new(), host_seen),
            };
            self.mirror_opened(&session, None);
            self.open = Some(OpenSession {
                session,
                body: Body::new(&conn, None),
                conn,
                driver: None,
                transcript,
                seen,
                unconfirmed: true,
                last_progress: None,
                expiry: None,
            });
            self.track_dialogs();
            self.outbox_opened();
            return self.mark();
        }
        let unconfirmed_seen = stored.then_some(host_seen);
        // Kept when switched away from: only a deck session that runs and
        // has not started again resumes (any other open drops the entry).
        let cached = self
            .cache
            .take(&session)
            .filter(|c| control && c.started_at == started_at);
        // Without one, its mirror (of a transcript, not a process's Log).
        let mirror_kind = match kind {
            SessionKind::Process => None,
            _ if control => Some(mirror::Kind::Deck),
            _ => Some(mirror::Kind::Replay),
        };
        let mirrored = match (&cached, mirror_kind) {
            (None, Some(k)) => self.load_mirror(&session, k, started_at.as_deref()),
            _ => None,
        };
        let from_cache = cached.is_some();
        // A replay rebuilt from its mirror, and where it reads on.
        let mut replay = Replay::default();
        // How long the mirror file is that the recorder appends to.
        let mut mirror_len = None;
        let (transcript, start, seen) = match (cached, mirrored) {
            (Some(c), _) => {
                // Shown as it was, reconnecting until attached. Its mirror
                // (when it has one) was recorded up to its offset.
                conn.offset = c.offset;
                conn.state = ConnState::Reconnecting { offset: c.offset };
                let start = Start {
                    sync: Rc::new(RefCell::new(c.sync)),
                    resume: Some(c.offset),
                };
                mirror_len = self.mirror_len(&session);
                (c.transcript, start, c.seen)
            }
            (None, Some((m, seen))) => {
                mirror_len = Some(m.len);
                match m.source {
                    // As a kept transcript resumes, with new command ids.
                    Source::Deck { transcript, offset } => {
                        conn.offset = offset;
                        conn.state = ConnState::Reconnecting { offset };
                        let start = Start {
                            sync: Rc::default(),
                            resume: Some(offset),
                        };
                        (transcript, start, seen)
                    }
                    Source::Replay {
                        transcript,
                        history,
                        from,
                        end,
                    } => {
                        conn.offset = end;
                        replay.history = history;
                        replay.from = (from > 0).then_some(from);
                        replay.resume = Some(end);
                        (transcript, Start::default(), seen)
                    }
                }
            }
            (None, None) => (
                Transcript::new(),
                Start::default(),
                unconfirmed_seen.unwrap_or_default(),
            ),
        };
        let rec = mirror_kind.map(|k| match (k, mirror_len) {
            // A kept transcript whose mirror is gone: until its next
            // snapshot.
            (mirror::Kind::Deck, None) if from_cache => {
                Recorder::off(session.clone(), started_at.clone())
            }
            (k, len) => Recorder::new(session.clone(), started_at.clone(), k, len),
        });
        self.mirror_opened(&session, rec);
        let resume_tail = replay.resume;
        let (up_tx, mut up_rx) = mpsc::unbounded();
        let target = session.clone();
        let done = Rc::new(Cell::new(false));
        let done_flag = done.clone();
        let (end_tx, end_rx) = oneshot::channel();
        // Known to have ended: the driver reads what is there and stops.
        let end = match ended {
            Some(status) => {
                let _ = end_tx.send(status);
                None
            }
            None => Some(end_tx),
        };
        let wake = self.wake.clone();
        let (commands, run) = if control {
            let (cmd_tx, cmd_rx) = mpsc::unbounded();
            let driver_start = start.clone();
            let run = self.ex.spawn(async move {
                let r = run_session_from(
                    &transport,
                    target,
                    driver_start,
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
            (Some(cmd_tx), run)
        } else {
            let mode = if kind == SessionKind::Process {
                TailMode::Log
            } else {
                TailMode::Transcript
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
        let pump = self.spawn_task(|weak| async move {
            while let Some(u) = up_rx.next().await {
                // Apply everything available as one batch.
                let mut batch = vec![u];
                while let Ok(u) = up_rx.try_recv() {
                    batch.push(u);
                }
                let Some(e) = weak.upgrade() else { break };
                e.borrow_mut().apply_updates(batch);
            }
        });
        let mut body = Body::new(&conn, commands.map(|c| (c, &start)));
        if let Body::Replay(r) = &mut body {
            *r = replay;
        }
        self.open = Some(OpenSession {
            session,
            body,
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
        });
        // A kept transcript's dialogs may have timed out while away.
        self.track_dialogs();
        self.outbox_opened();
        self.mark();
    }

    /// Keeps the open session's transcript in the cache when it can resume
    /// later: a synced deck session whose dialogs were reported and that
    /// has not exited. Left before, the next open syncs from a snapshot and
    /// scans again (the dialogs pending in it are kept apart by
    /// `leave_open_session`).
    fn keep_open_transcript(&mut self) {
        // Its mirror gets what was recorded, whether or not it is kept.
        self.mirror_left();
        let Some(open) = self.open.as_mut() else {
            return;
        };
        let Body::Deck {
            sync,
            synced: true,
            dialogs_reported: true,
            ..
        } = &open.body
        else {
            return;
        };
        if !open.conn.control
            || open.driver.is_none()
            || matches!(open.conn.state, ConnState::Exited(_))
        {
            return;
        }
        let cached = Cached {
            transcript: std::mem::take(&mut open.transcript),
            offset: open.conn.offset,
            sync: sync.borrow().clone(),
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
    /// driver for the open session. A deck session resumes from its offset
    /// with its transcript kept (as when switched back to); a read-only
    /// one reads its output again.
    pub(super) fn reconnect(&mut self) {
        self.start_list();
        let Some((session, kind)) = self.open.as_ref().map(|o| (o.session.clone(), o.conn.kind))
        else {
            return;
        };
        self.keep_open_transcript();
        self.close_session();
        self.open_session_as(session, kind);
    }

    /// Ends the open session's driver (and its screenshots). The session
    /// keeps running.
    pub(super) fn close_session(&mut self) {
        // Closing the command channel makes `run_session` return; dropping
        // its task also cancels it while it waits elsewhere (status,
        // reconnect delay). Either way the attachment is dropped, which kills
        // the attach process. The pump goes too, so late updates of the old
        // session never reach the new transcript.
        if let Some(open) = &mut self.open {
            open.driver = None;
            if let Some(p) = open.process_mut() {
                p.poller = None;
            }
        }
    }

    /// Applies a batch of session updates.
    pub(super) fn apply_updates(&mut self, updates: Vec<Update>) {
        let Some(open) = self.open.as_mut() else {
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
        // Responses to the outbox's prompts are looked for after the batch.
        let mut responses = Vec::new();
        for u in &updates {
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
                    if let Body::Replay(r) = body {
                        match r.resume.take() {
                            // Reads on from the transcript rebuilt from
                            // its mirror, shown as it grows.
                            Some(at) if at == *start => conn.catch_up = None,
                            resumed => {
                                // Too far behind its mirror: the end of
                                // the output replays into a new
                                // transcript, and the mirror's shows
                                // until it has caught up.
                                if resumed.is_some() {
                                    let old = std::mem::take(transcript);
                                    r.history = History::default();
                                    if conn.catch_up.is_some() {
                                        r.stored = Some(Box::new(old));
                                    }
                                }
                                r.from = (*start > 0).then_some(*start);
                                if *start > 0 {
                                    transcript.run_state_unknown();
                                }
                                if let Some(rec) = self.mirrors.rec.as_mut() {
                                    rec.tail(*start);
                                }
                            }
                        }
                    }
                }
                (Update::Frame { bytes, start, end }, Body::Replay(r)) => {
                    r.history.push_line(bytes, *start, *end);
                    if let Some(rec) = self.mirrors.rec.as_mut() {
                        rec.frame(bytes, *start, *end);
                    }
                }
                (Update::Notice { .. } | Update::State(_), Body::Replay(r)) => {
                    r.history.push_other(transcript.source(), u.clone());
                }
                (Update::Reset { .. } | Update::Resumed, _) => conn.state = ConnState::Live,
                (Update::Offset(o), _) => conn.offset = *o,
                (Update::LogLine(text), Body::Process(p)) => p.log.push(text.clone()),
                (Update::Line(Line::Json(r)), Body::Deck { awaiting, .. }) => {
                    if let Kind::Response(resp) = &r.kind {
                        if let Some(tx) = resp.id.as_ref().and_then(|id| awaiting.remove(id)) {
                            let _ = tx.send(resp.clone());
                        }
                        responses.push(resp.clone());
                    }
                }
                _ => {}
            }
            if let Update::State(s) = u {
                conn.state = s.clone();
            }
            if let Body::Deck {
                synced,
                dialogs_reported,
                preview,
                ..
            } = &mut *body
            {
                match u {
                    // A snapshot has no dialogs: the scan reports them.
                    Update::Reset { .. } => {
                        (*synced, *dialogs_reported) = (true, false);
                        *preview = None;
                    }
                    Update::Dialogs(_) => *dialogs_reported = true,
                    Update::Resumed => {
                        (*synced, *dialogs_reported) = (true, true);
                        *preview = None;
                    }
                    // Syncing (again) from a snapshot.
                    Update::State(ConnState::Connecting) => {
                        (*synced, *dialogs_reported) = (false, false);
                        *preview = None;
                    }
                    // The driver ended (every end the open session sees
                    // says so): no snapshot will supersede the preview,
                    // and the transcript shows its notices.
                    Update::State(ConnState::Exited(_) | ConnState::Error(_)) => {
                        *preview = None;
                    }
                    // Shown until the snapshot comes, which supersedes it.
                    // Nobody answers in it: its pending dialogs show as
                    // closed (those pi waits for come with the snapshot).
                    Update::Preview { frames, from } if !*synced => {
                        let mut t = replay_from(*from);
                        for f in frames {
                            apply_frame(&mut t, &f.bytes, f.start);
                        }
                        t.close_pending_dialogs();
                        *preview = Some(Box::new(t));
                    }
                    _ => {}
                }
            }
            match u {
                Update::Reset { .. } if conn.control => {
                    // The snapshot has no dialogs: those pending are kept
                    // and restored with the ones the scan reports.
                    let pending = transcript.pending_dialogs();
                    if !pending.is_empty() {
                        let kept = self.waiting.entry(session.clone()).or_default();
                        for d in pending {
                            if !kept.iter().any(|k| k.id() == d.id()) {
                                kept.push(d);
                            }
                        }
                        waiting_changed = true;
                    }
                    u.apply_to(transcript);
                }
                Update::Resumed if conn.control => {
                    // A kept transcript continues: its dialogs are in it,
                    // and the lines since its offset follow. Those kept
                    // apart (left before they were reported) join them.
                    if let Some(kept) = self.waiting.remove(&*session) {
                        transcript.add_open_dialogs(&kept);
                        mark_answered(transcript, &kept, &self.answered);
                        if let Some(rec) = self.mirrors.rec.as_mut() {
                            rec.dialogs(&kept);
                        }
                        waiting_changed = true;
                    }
                    u.apply_to(transcript);
                }
                Update::Dialogs(scan) => {
                    // The dialogs this session left pending in an earlier
                    // visit join those found before the snapshot, unless
                    // what was read since closes them.
                    let mut scan = scan.clone();
                    if conn.control {
                        scan.restore(self.waiting.remove(&*session).unwrap_or_default());
                        waiting_changed = true;
                    }
                    transcript.add_open_dialogs(&scan.open);
                    // Those the app answered already (e.g. before it
                    // opened another session).
                    mark_answered(transcript, &scan.open, &self.answered);
                    if let Some(rec) = self.mirrors.rec.as_mut() {
                        rec.dialogs(&scan.open);
                    }
                }
                Update::State(ConnState::Exited(_)) => {
                    // Nothing waits in an ended session.
                    waiting_changed |= self.waiting.remove(&*session).is_some();
                    u.apply_to(transcript);
                }
                Update::Line(Line::Json(r)) if matches!(r.kind, Kind::AgentSettled { .. }) => {
                    // Before the kept dialogs are restored: a run settling
                    // now settles theirs.
                    if let Some(kept) = self.waiting.get_mut(&*session) {
                        kept.retain(|d| !d.in_run);
                        waiting_changed = true;
                    }
                    u.apply_to(transcript);
                }
                _ => u.apply_to(transcript),
            }
            // The sources of a deck transcript (the dialogs above).
            if let Some(rec) = self.mirrors.rec.as_mut() {
                match u {
                    Update::State(ConnState::Connecting) => rec.connecting(),
                    Update::Reset { messages } => rec.reset(messages),
                    Update::Line(line) => rec.line(line),
                    _ => {}
                }
            }
        }
        // A deck session that ended opens as a replay: its mirror goes.
        let ended = updates
            .iter()
            .any(|u| matches!(u, Update::State(ConnState::Exited(_))));
        if ended && let Some(open) = self.open.as_ref().filter(|o| o.conn.control) {
            let session = open.session.clone();
            self.drop_open_mirror(&session);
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
        // The outbox: responses to its prompts, the session's end, a sync
        // from a snapshot (which may start after the responses to what it
        // wrote), and a live attachment for a session it writes over it.
        if let Some(session) = self.current_ref() {
            for resp in &responses {
                self.outbox_response(resp);
            }
            for u in &updates {
                match u {
                    Update::State(ConnState::Connecting) => self.outbox_resync(&session),
                    Update::State(ConnState::Exited(_)) => self.outbox_exited(&session),
                    _ => {}
                }
            }
            if updates.iter().any(|u| {
                matches!(
                    u,
                    Update::Reset { .. } | Update::Resumed | Update::State(ConnState::Live)
                )
            }) {
                self.pump_outbox(&session);
            }
        }
        if waiting_changed {
            self.track_waiting();
        }
        self.track_dialogs();
        let Some(OpenSession {
            conn,
            seen,
            last_progress,
            body,
            ..
        }) = self.open.as_mut()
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
        // size at open, then the whole transcript once.
        if let Some((_, end)) = conn.catch_up {
            let exited = updates.iter().any(|u| {
                matches!(
                    u,
                    Update::State(ConnState::Exited(_)) | Update::State(ConnState::Error(_))
                )
            });
            if conn.offset < end && !exited {
                let now = Instant::now();
                if last_progress.is_none_or(|t| now.duration_since(t) >= PROGRESS_INTERVAL) {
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

    /// Reads the output before what a read-only transcript shows (one
    /// [`TRANSCRIPT_STEP_BYTES`] step) and rebuilds the transcript with it.
    /// The reply comes when it is shown (or failed, or not possible).
    pub(super) fn load_earlier(&mut self, reply: Reply) {
        let (Some(transport), Some(open)) = (self.transport.clone(), self.open.as_ref()) else {
            return self.done(reply, Ok(json!({})));
        };
        let (Some(until), None) = (
            open.replay().and_then(|r| r.from),
            open.replay().and_then(|r| r.loading.as_ref()),
        ) else {
            return self.done(reply, Ok(json!({})));
        };
        if open.conn.catch_up.is_some() {
            return self.done(reply, Ok(json!({})));
        }
        let session = open.session.clone();
        let from = until.saturating_sub(TRANSCRIPT_STEP_BYTES);
        let task = self.spawn_task(|weak| async move {
            let r = fetch_earlier(&transport, &session, from, until).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            // The task belongs to the open session's replay: another
            // session opened meanwhile would have dropped it.
            let Some(replay) = e
                .open
                .as_mut()
                .filter(|o| o.session == session)
                .and_then(OpenSession::replay_mut)
            else {
                return e.done(reply, Ok(json!({})));
            };
            replay.loading = None;
            if replay.from != Some(until) {
                return e.done(reply, Ok(json!({})));
            }
            let result = match r {
                Ok(frames) => {
                    e.prepend_history(frames, from);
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
        if let Some(replay) = self.open.as_mut().and_then(OpenSession::replay_mut) {
            replay.loading = Some(task);
        }
        self.mark();
    }

    /// Rebuilds a replayed transcript with the lines of `frames` (the output
    /// from `from`) in front: the earlier lines, then every update it was
    /// built from, so notices and the session's end stay, and the dialogs
    /// keep their expiry (when the app saw them is not in the output).
    /// Items keep their keys (they derive from the offsets of their lines),
    /// and `$.current.prepended` grows by exactly how far the items shown
    /// before moved in `$.current.items`.
    pub(super) fn prepend_history(&mut self, frames: Vec<Frame>, from: u64) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        let OpenSession {
            transcript, body, ..
        } = open;
        let Body::Replay(replay) = body else {
            return;
        };
        // `$.current.items` had the `earlier` row first.
        let old_keys: Vec<u64> = transcript.items.iter().map(|i| i.key).collect();
        replay.history.prepend(&frames);
        let mut t = replay_from(from);
        replay.history.replay(&mut t);
        replay.from = (from > 0).then_some(from);
        let new_first = i64::from(replay.from.is_some());
        let new_index: HashMap<u64, usize> = t
            .items
            .iter()
            .enumerate()
            .map(|(i, item)| (item.key, i))
            .collect();
        let row = |i: usize| i64::try_from(i).unwrap_or(i64::MAX);
        let shift = old_keys
            .iter()
            .enumerate()
            .find_map(|(i, k)| Some(row(*new_index.get(k)?) + new_first - (row(i) + 1)))
            .unwrap_or(row(t.items.len()) + new_first - (row(old_keys.len()) + 1));
        replay.prepended += shift;
        if let Some(rec) = self.mirrors.rec.as_mut() {
            rec.rebase(&replay.history, from);
        }
        // Before `track_dialogs` stamps the dialogs it does not know.
        t.carry_dialog_stamps(transcript);
        *transcript = t;
        self.track_dialogs();
        if self.mirror_has_news() {
            self.store_touched();
        }
        self.mark();
    }

    /// Sends a pi command to the open (deck) session on the live path: the
    /// driver writes it to the attachment, and the reply comes once it did
    /// (or failed to). Refused, never queued, while the session is not live
    /// (connecting, reconnecting, exited) or read-only (nothing is ever
    /// written to a read-only session), and a prompt while the outbox has
    /// unsent entries for the session (see [`super::outbox`]), which it
    /// would overtake. A refusal or failure
    /// is shown as a notice in the session's transcript (where the command
    /// would have shown its effect). An `extension_ui_response` marks its
    /// dialog as answered once written.
    pub(super) fn send(&mut self, cmd: Value, reply: Reply) {
        let ty = command_type(&cmd);
        // Behind the outbox's prompts, never before them.
        if let Some(text) = self.overtakes_outbox(&cmd) {
            if let Some(open) = self.open.as_mut() {
                open.transcript
                    .push_notice(NoticeLevel::Warning, text.clone());
            }
            self.mark();
            return self.done(reply, Err(text));
        }
        match self.submit(&cmd) {
            Ok(written) => self.sending(cmd, ty, written, reply),
            Err(text) => self.done(reply, Err(text)),
        }
    }

    /// Answers the open session's pending dialog `request_id` (see
    /// [`super::Action::AnswerDialog`]) through the outbox (see
    /// [`super::outbox`]), or on the live path where the outbox does not
    /// take it. A dialog that is not shown, no longer pending, already
    /// being answered (its answer not sent yet) or of a method that does
    /// not take `answer` is refused (a transcript notice), as the live path
    /// refuses any command when the session is not connected.
    pub(super) fn answer_dialog(&mut self, request_id: String, answer: DialogAnswer, reply: Reply) {
        let refused = match self.open.as_ref().map(|o| o.transcript.dialog(&request_id)) {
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
                DialogAnswer::expected(method)
            )),
            Some(Some(_)) => None,
        };
        if let Some(text) = refused {
            if let Some(open) = self.open.as_mut() {
                open.transcript
                    .push_notice(NoticeLevel::Warning, text.clone());
            }
            self.mark();
            return self.done(reply, Err(text));
        }
        let Err(reply) = self.queue_answer(&request_id, &answer, reply) else {
            return;
        };
        let cmd = command::extension_ui_response(&request_id, &answer);
        match self.submit(&cmd) {
            Ok(written) => {
                // Until it is written (or fails), another answer is
                // refused: pi takes only the first.
                self.answering.insert(request_id);
                self.sending(cmd, "extension_ui_response".into(), written, reply)
            }
            Err(text) => self.done(reply, Err(text)),
        }
    }

    /// The open session is about to be replaced: the dialogs pending in it
    /// (a deck session's) are kept, to show again when it is opened again,
    /// and its row keeps `needs_attention` meanwhile (see
    /// [`Engine::waiting`](super::Engine)).
    fn leave_open_session(&mut self) {
        let Some(open) = self.open.as_ref().filter(|o| o.conn.control) else {
            return;
        };
        let session = open.session.clone();
        // Kept ones not restored yet (left before the dialogs were
        // reported) stay kept.
        let mut pending: Vec<OpenDialog> = self
            .waiting
            .remove(&session)
            .unwrap_or_default()
            .into_iter()
            .filter(|d| open.transcript.dialog(d.id()).is_none())
            .collect();
        pending.extend(open.transcript.pending_dialogs());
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

    /// Keeps the open transcript's dialog timeouts: dialogs seen now get
    /// their latest expiry, those past it are marked `timed out`, and a
    /// timer marks the next one when it expires.
    pub(super) fn track_dialogs(&mut self) {
        let now = now_ms();
        let Some(open) = self.open.as_mut() else {
            return;
        };
        open.transcript.stamp_dialogs(now);
        let next = open.transcript.expire_dialogs(now);
        if open.expiry.as_ref().map(|(at, _)| *at) == next {
            return;
        }
        let expiry = next.map(|at| {
            let wait = Duration::from_millis(at.saturating_sub(now));
            let task = self.spawn_task(|weak| async move {
                Timer::after(wait).await;
                let Some(e) = weak.upgrade() else { return };
                let mut e = e.borrow_mut();
                if let Some(open) = e.open.as_mut() {
                    open.expiry = None;
                }
                e.track_dialogs();
                e.mark();
            });
            (at, task)
        });
        if let Some(open) = self.open.as_mut() {
            open.expiry = expiry;
        }
    }

    /// Gives a pi command to the open deck session's driver; the receiver
    /// says whether it was written. Refused (see [`Self::send`]) with the
    /// error, shown as a transcript notice when a session is open.
    fn submit(&mut self, cmd: &Value) -> Result<oneshot::Receiver<Result<(), String>>, String> {
        let ty = command_type(cmd);
        let Some(open) = self.open.as_mut() else {
            return Err(format!("no session is open: {ty} not sent"));
        };
        let refused = match &open.body {
            _ if !open.conn.control => format!("read-only session: {ty} not sent"),
            _ if !open.conn.is_live() => {
                format!("not connected ({}): {ty} not sent", open.conn.status().1)
            }
            Body::Deck { commands, .. } => {
                let (command, written) = Command::new(cmd.clone());
                match commands.unbounded_send(command) {
                    Ok(()) => return Ok(written),
                    Err(_) => format!("not connected: {ty} not sent"),
                }
            }
            Body::Replay(_) | Body::Process(_) => format!("not connected: {ty} not sent"),
        };
        open.transcript
            .push_notice(NoticeLevel::Warning, refused.clone());
        Err(refused)
    }

    /// Takes the queued steering and follow-up messages out of the open
    /// session with `clear_queue`, then, when `abort`, sends `abort` (also
    /// when `clear_queue` fails), as pi's TUI does on Esc (`abort` alone
    /// would go on with the queued messages). Replies with the texts taken
    /// (see [`super::Action::Abort`] and [`super::Action::Dequeue`]).
    pub(super) fn take_queue(&mut self, abort: bool, reply: Reply) {
        let id = clear_queue_id();
        let mut cmd = command::clear_queue();
        cmd["id"] = json!(id);
        let cleared = self.submit(&cmd).map(|written| {
            let (tx, rx) = oneshot::channel();
            if let Some(OpenSession {
                body: Body::Deck { awaiting, .. },
                ..
            }) = self.open.as_mut()
            {
                awaiting.insert(id.clone(), tx);
            }
            (written, rx)
        });
        if !abort && let Err(e) = &cleared {
            return self.done(reply, Err(e.clone()));
        }
        let aborted = abort.then(|| self.submit(&command::abort()));
        let session = self.current_ref();
        self.spawn_task(|weak| async move {
            // Refusals are notices already; failures after that become ones.
            let mut notices = Vec::new();
            let queue = match cleared {
                Ok((written, rx)) => queue_response(written, rx).await.map_err(|why| {
                    let text = format!("clear_queue failed: {why}");
                    notices.push(text.clone());
                    text
                }),
                Err(e) => Err(e),
            };
            let aborted = match aborted {
                None => Ok(()),
                Some(Err(e)) => Err(e),
                Some(Ok(written)) => written
                    .await
                    .unwrap_or_else(|_| Err("not connected: not sent".into()))
                    .map_err(|why| {
                        let text = format!("abort not sent: {why}");
                        notices.push(text.clone());
                        text
                    }),
            };
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            let still_open = e.current_ref() == session;
            if let Some(open) = e.open.as_mut().filter(|_| still_open) {
                if let Body::Deck { awaiting, .. } = &mut open.body {
                    awaiting.remove(&id);
                }
                for text in notices {
                    open.transcript.push_notice(NoticeLevel::Warning, text);
                }
            }
            // The texts taken from the queue go back to the client even
            // when `abort` failed: pi no longer has them. Without any, the
            // interrupt failed only when `abort` did.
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

    /// Waits for a command given to the driver to be written, then replies.
    fn sending(
        &mut self,
        cmd: Value,
        ty: String,
        written: oneshot::Receiver<Result<(), String>>,
        reply: Reply,
    ) {
        let session = self.current_ref();
        let prompt = (ty == "prompt")
            .then(|| {
                cmd.get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .flatten();
        self.spawn_task(|weak| async move {
            let r = written
                .await
                .unwrap_or_else(|_| Err("not connected: not sent".into()));
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            if ty == "extension_ui_response"
                && let Some(id) = cmd.get("id").and_then(Value::as_str)
            {
                e.answering.remove(id);
            }
            // Another session was opened meanwhile: its transcript is not
            // this one's.
            let still_open = e.current_ref() == session;
            let transcript = e
                .open
                .as_mut()
                .filter(|_| still_open)
                .map(|o| &mut o.transcript);
            let result = match r {
                Ok(()) => {
                    if ty == "extension_ui_response"
                        && let Some(id) = cmd.get("id").and_then(Value::as_str)
                    {
                        if let Some(t) = transcript {
                            t.extension_ui_responded(id, &cmd);
                        }
                        e.answered.insert(id.to_owned(), cmd.clone());
                    }
                    if let (Some(text), Some(s)) = (prompt, session) {
                        e.title_from_prompt(s, &text);
                    }
                    Ok(json!({}))
                }
                Err(why) => {
                    let text = format!("{ty} not sent: {why}");
                    if let Some(t) = transcript {
                        t.push_notice(NoticeLevel::Warning, text.clone());
                    }
                    Err(text)
                }
            };
            e.done(reply, result);
        })
        .detach();
    }

    /// Switches the open session's view. Log and Screen exist for processes
    /// only; the Screen view polls screenshots while shown.
    pub(super) fn set_view(&mut self, view: View) -> Result<(), String> {
        let Some(open) = self.open.as_mut() else {
            return self.fail("set_view: no session is open");
        };
        let has_driver = open.driver.is_some();
        let session = open.session.clone();
        let kind = open.conn.kind;
        let p = match (&mut open.body, view) {
            (Body::Deck { .. } | Body::Replay(_), View::Transcript) => return Ok(()),
            (Body::Process(p), View::Log) => {
                p.view = ProcessView::Log;
                p
            }
            (Body::Process(p), View::Screen) => {
                p.view = ProcessView::Screen;
                p
            }
            (_, v) => {
                let (v, kind) = (v.as_str(), kind.as_str());
                return self.fail(format!("set_view: no `{v}` view for {kind} sessions"));
            }
        };
        let Some(transport) = self.transport.clone().filter(|_| has_driver) else {
            return Ok(());
        };
        if p.view != ProcessView::Screen {
            p.poller = None;
            return Ok(());
        }
        if p.poller.is_some() {
            return Ok(());
        }
        let poller = self.spawn_task(|weak| async move {
            loop {
                let r = transport.screenshot(&session).await;
                let failed = r.is_err();
                {
                    let Some(e) = weak.upgrade() else { return };
                    let mut e = e.borrow_mut();
                    // The poller belongs to the open process: another
                    // session opened meanwhile would have dropped it.
                    if let Some(p) = e.open.as_mut().and_then(OpenSession::process_mut) {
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
                        .open
                        .as_ref()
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
        if let Some(p) = self.open.as_mut().and_then(OpenSession::process_mut) {
            p.poller = Some(poller);
        }
        Ok(())
    }
}

/// What a replayed transcript was built from ([`Replay::history`]), in
/// order, to rebuild it with earlier output in front.
#[derive(Debug, Default)]
pub(super) struct History {
    /// The lines as read, each followed by a LF (see [`history_lines`]):
    /// parsed again to rebuild. Raw bytes take a fraction of the memory of
    /// parsed lines (a quarter to a sixth).
    pub(super) bytes: Vec<u8>,
    /// Where each line starts in the output (its items' keys derive from
    /// it).
    starts: Vec<u64>,
    /// Where each line ends (after its LF): the last one's is where a
    /// replay of its mirror reads on.
    ends: Vec<u64>,
    /// The other updates (notices, connection states).
    others: Vec<HistoryOther>,
}

/// An update of [`History`] that is not a line.
#[derive(Debug)]
struct HistoryOther {
    /// Applied after this many lines.
    lines: usize,
    /// The transcript's key source when it was applied.
    source: u64,
    update: Update,
}

impl History {
    /// A line, from `start` to `end`, as read.
    pub(super) fn push_line(&mut self, bytes: &[u8], start: u64, end: u64) {
        self.bytes.extend_from_slice(bytes);
        self.bytes.push(b'\n');
        self.starts.push(start);
        self.ends.push(end);
    }

    /// The lines, each with where it starts and ends.
    pub(super) fn lines(&self) -> impl Iterator<Item = (&[u8], u64, u64)> {
        history_lines(&self.bytes)
            .zip(&self.starts)
            .zip(&self.ends)
            .map(|((line, start), end)| (line, *start, *end))
    }

    fn push_other(&mut self, source: u64, update: Update) {
        self.others.push(HistoryOther {
            lines: self.starts.len(),
            source,
            update,
        });
    }

    /// Puts the lines of `frames` (earlier output) in front.
    fn prepend(&mut self, frames: &[Frame]) {
        let earlier: usize = frames.iter().map(|f| f.bytes.len() + 1).sum();
        let mut bytes = Vec::with_capacity(earlier + self.bytes.len());
        for f in frames {
            bytes.extend_from_slice(&f.bytes);
            bytes.push(b'\n');
        }
        bytes.append(&mut self.bytes);
        self.bytes = bytes;
        let mut starts: Vec<u64> = frames.iter().map(|f| f.start).collect();
        starts.append(&mut self.starts);
        self.starts = starts;
        let mut ends: Vec<u64> = frames.iter().map(|f| f.end).collect();
        ends.append(&mut self.ends);
        self.ends = ends;
        for o in &mut self.others {
            o.lines += frames.len();
        }
    }

    /// Applies every update to `t`, in order, each with the key source it
    /// had.
    pub(super) fn replay(&self, t: &mut Transcript) {
        let mut others = self.others.iter().peekable();
        let mut apply_others = |t: &mut Transcript, upto: usize| {
            while let Some(o) = others.next_if(|o| o.lines <= upto) {
                t.set_source(o.source);
                o.update.apply_to(t);
            }
        };
        for (i, (line, start)) in history_lines(&self.bytes).zip(&self.starts).enumerate() {
            apply_others(t, i);
            apply_frame(t, line, *start);
        }
        apply_others(t, usize::MAX);
    }
}

/// An empty transcript of a replay whose output starts at byte `from`,
/// as reading from there starts it ([`Update::Tail`]): what comes before
/// its first line is keyed from `from`, and a transcript that starts
/// inside the output does not know whether a run is active.
pub(super) fn replay_from(from: u64) -> Transcript {
    let mut t = Transcript::new();
    t.set_source(gap_source(from));
    if from > 0 {
        t.run_state_unknown();
    }
    t
}

/// Applies a replay's line (`bytes`, starting at byte `start` of the
/// output) to `t`, as [`Update::Frame`] does: its items are keyed from
/// its offset.
fn apply_frame(t: &mut Transcript, bytes: &[u8], start: u64) {
    t.set_source(line_source(start));
    apply(t, &Line::parse(bytes));
}

/// How long [`Engine::take_queue`] waits for the `clear_queue` response.
const QUEUE_RESPONSE_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(5)
};

/// A command's `type`, for messages.
fn command_type(cmd: &Value) -> String {
    cmd.get("type")
        .and_then(Value::as_str)
        .unwrap_or("command")
        .to_owned()
}

/// A `clear_queue` id no other command (of any client) has: its response
/// is matched by it.
fn clear_queue_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-clear-queue-{n}", client_prefix())
}

/// The steering and follow-up texts a `clear_queue` took, once it was
/// written and pi answered (within [`QUEUE_RESPONSE_TIMEOUT`]).
async fn queue_response(
    written: oneshot::Receiver<Result<(), String>>,
    response: oneshot::Receiver<Response>,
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
    let texts = |key: &str| -> Vec<String> {
        resp.data
            .as_ref()
            .and_then(|d| d.get(key))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    Ok((texts("steering"), texts("followUp")))
}

/// The lines of [`History::bytes`] (each is followed by a LF).
fn history_lines(history: &[u8]) -> impl Iterator<Item = &[u8]> {
    history
        .split_inclusive(|b| *b == b'\n')
        .map(|l| &l[..l.len() - 1])
}

/// Shows the dialogs of `dialogs` that the app answered (`answered`, by
/// request id) as answered.
fn mark_answered(t: &mut Transcript, dialogs: &[OpenDialog], answered: &Answered) {
    for d in dialogs {
        if let Some((id, response)) = answered.get_key_value(d.id()) {
            t.extension_ui_responded(id, response);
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
