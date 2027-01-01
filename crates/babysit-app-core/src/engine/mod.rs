//! The engine: every piece of state and behavior below the views. The
//! window (and `ui render --live`) is a client of it, through
//! [`EngineHandle`] and the [`protocol`].
//!
//! It owns the transport, the session list with its host set and host
//! watchers, the filter and the persisted state (`state.json`), collapsed
//! hosts, the open session (its driver, connection, transcript and the
//! state of its kind), notices, the busy state and a Stop waiting for its
//! confirmation, and builds the data model `$` from them (without the
//! window's `$.input` and `$.view`), and the typed
//! [`SessionHeader`] clients act on. By concern:
//!
//! - [`handle`]: [`EngineHandle`], the engine thread and its messages;
//! - [`list`]: the session list and hosts (watchers, filter, collapsed
//!   hosts, the persisted state);
//! - [`open`]: a connection to a session ([`open::OpenSession`]: its
//!   connection, driver, transcript and [`open::Body`], the state of its
//!   kind), the open session's and every other;
//! - [`conns`]: the connections to sessions, which one is shown, and those
//!   made in the background for actions and reads naming a session;
//! - [`actions`]: Stop, New, Rename, the busy state and notices;
//! - [`actor`]: who takes an action, and the notices of an agent's
//!   actions that change what the human sees;
//! - [`guard`]: whether each action can run now, which makes both
//!   `$.actions` and the refusal of an action that cannot run;
//! - [`outbox`]: prompts and dialog answers on their way to deck sessions
//!   (`babysit send --key`), whether or not the open session is connected;
//! - [`data`]: `$`, built from typed structs (the data model schema's
//!   types, see [`crate::ui::data`]);
//! - [`publish`]: what changed, and the patches built from it;
//! - [`stale`]: how old the open transcript and the session list are
//!   while their connections do not work;
//! - [`store`]: what is kept on disk between runs (the session list, the
//!   outbox, the dialogs' state), loaded at start and written as it
//!   changes;
//! - [`mirror`]: the sources of the transcripts of the sessions opened
//!   last, in the store, to show a transcript again at once (also after a
//!   restart) and read on from where it stopped.
//!
//! It holds one [`Wake`] (see [`crate::wake`]): the list watchers and the
//! open session's driver end their pauses before trying again after a
//! failure when it is notified, which the engine does when the network
//! seems to work again (a host's list streams again after it failed, the
//! open session's connection works again, `babysit hosts` answers again
//! after it failed) or the window says the network path changed
//! ([`Action::NetworkChanged`]).
//!
//! It runs on its own thread with a single-threaded executor; the drivers
//! are runtime-agnostic futures (async-process / async-io), no tokio.
//!
//! One connection per session: the open session's (the one the window
//! shows) and background ones, made for actions and reads that name
//! another session, which stay a while (see [`conns`]). Dropping one ends
//! its driver (its command channel and task), which ends the attached
//! driver ([`crate::agent::run_attached`]) or `run_tail` and kills its
//! attach (or log) process. The session itself keeps running. A deck
//! transcript left once its dialogs were reported is kept ([`cache`]),
//! and resumes from its offset when the session is connected again. With
//! a store, the transcripts' sources are kept on disk too ([`mirror`]): a
//! session opened again without a kept transcript (after a restart too)
//! shows the one rebuilt from them at once and reads on from where it
//! stopped.
//!
//! How a session opens depends on its kind and liveness, both taken from
//! its list row (babysit's `status`; `babysit status` says `running` for a
//! dead session):
//! - `deck` (a top-level `pi --mode rpc`, without a parent session) that
//!   runs: the end of its output, then attach and full control (with load
//!   earlier; [`open::Body::Deck`]);
//! - `deck` that does not run (exited, killed, dead), and `pi_rpc` (another
//!   `pi --mode rpc`: a child of another session, or pi behind a wrapper):
//!   read-only transcript replayed from `babysit log` (with load earlier);
//!   the driver has no command channel at all ([`open::Body::Replay`]);
//! - `claude` (Claude Code in stream-json mode): its transcript replayed
//!   as a read-only one is; a Claude session the app controls (babysit
//!   runs `claude` itself with stream-json input) that runs also takes
//!   prompts, through the outbox only
//!   ([`crate::agent::ControlPath::KeyedSend`]);
//! - `process` (anything else, and sessions not in the list): read-only Log
//!   view, and a Screen view refreshed from `babysit screenshot` while shown
//!   (once the process ended, taken once) ([`open::Body::Process`]).
//!
//! A host's list holds its sessions that run and, when needed, those that
//! ended lately (`--recent`). A session the rows do not have (one opened,
//! by a link, say, or the open session whose stored row this run's list
//! does not have) is found one way: its host's ended rows first
//! ([`Engine::want_ended_rows`]), then, when its host lists fine without
//! it, the host's full list (`Engine::look_up_session`); it goes on as
//! that row says.
//!
//! A session whose row says it no longer runs is never followed: its driver
//! is told ([`crate::driver::EndSignal`]) and reads only what is there. A
//! row the [`store`] kept from an earlier run tells the kind, not whether
//! the session runs: until its host's list arrives, a deck session it says
//! runs opens without a driver, anything else read-only without being told
//! that it ended (see [`open::OpenSession::unconfirmed`]). An engine that
//! only observes (`ui render --live`, [`Options::observe_only`]) opens
//! every session read-only, refuses every action that would write to,
//! start, stop or rename a session, and keeps no store.

pub mod patch;
pub mod protocol;

mod actions;
mod actor;
mod app;
mod atomic;
mod cache;
mod conns;
pub(crate) mod data;
mod events;
pub(crate) mod guard;
mod handle;
mod history;
mod list;
mod mirror;
mod open;
mod outbox;
pub mod platform;
mod publish;
mod stale;
mod store;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::rc::{Rc, Weak};

use async_executor::{LocalExecutor, Task};
use futures::channel::oneshot;
use serde_json::{Value, json};

use crate::agent::PendingRequest;
use crate::filter::Filter;
use crate::transport::{SessionRef, SharedTransport};
use crate::ui::DataUses;
use crate::wake::Wake;
use actions::{Notice, PendingStop};
use list::SessionList;
use open::{OpenSession, PendingOpen};
use publish::Publishing;

pub use actions::{CONFIRM_DELAY, MAX_NOTICES};
pub use data::render_data;
pub use events::WindowEvents;
pub use guard::{ActionKind, ActionsData, Availability};
pub use handle::EngineHandle;
pub use open::{Connection, View};
pub use outbox::{OutboxEntryData, OutboxItemData};
pub use platform::{AppVersion, NoPlatform, Platform, Report, SharedPlatform};
pub use protocol::{
    Action, Actor, AppHeader, EngineNotice, Event, Method, Op, Request, Response, SessionHeader,
    Status,
};

/// How an engine runs.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// The app the engine runs in ([`NoPlatform`] without one).
    pub platform: Option<SharedPlatform>,
    /// The settings an earlier app kept in its own file
    /// (`settings.json`): used, and saved in the state file, when the
    /// state file has none yet. Read once: the state file has them from
    /// then on.
    pub legacy_settings: Option<crate::ui::data::AppSettings>,
    /// Where the persisted state (filter, collapsed hosts, last session)
    /// is loaded from, and saved to unless it is read-only. `None`:
    /// defaults, not persisted.
    pub state: Option<StateFile>,
    /// The directory of the store, what the engine keeps between runs (see
    /// [`store`]): loaded at start and written as it changes. `None`:
    /// nothing is kept. An engine that only observes never uses it.
    pub store: Option<PathBuf>,
    /// Never write to or change a session (`ui render --live`): every
    /// session opens read-only (deck sessions are replayed), and commands,
    /// New, Stop and Rename are refused.
    pub observe_only: bool,
    /// The engine shows what the app would show (`ui render`): `$.actions`
    /// says what the app's engine would allow, as if it had a transport
    /// and the open session's driver and did more than observe, so a
    /// UI draws the controls the app enables (the
    /// composer, Stop, New Session). What runs is refused as without the
    /// flag: a preview engine writes nothing. The app's engines (desktop,
    /// iOS) never set it.
    pub preview: bool,
}

/// Where the engine persists its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateFile {
    pub path: PathBuf,
    /// Load only: `ui render --live` must not change the app's saved state.
    pub read_only: bool,
}

impl StateFile {
    /// Loaded at start and saved on every change (the app).
    pub fn read_write(path: PathBuf) -> Self {
        Self {
            path,
            read_only: false,
        }
    }

    /// Loaded at start, never written (`ui render --live`).
    pub fn read_only(path: PathBuf) -> Self {
        Self {
            path,
            read_only: true,
        }
    }
}

/// Answers one request.
struct Reply {
    id: u64,
    tx: oneshot::Sender<Response>,
    /// An agent's action that changes what the human sees: the agent's
    /// name and the action, for the notice that says so once it succeeds
    /// (see [`Engine::done`]).
    agent: Option<Box<(String, Action)>>,
    /// An action's name, whether its guard let it run when it began and
    /// every guard's reason then: its result is checked against them
    /// (see [`guard`]).
    #[cfg(test)]
    guarded: Option<(&'static str, Availability, Vec<String>)>,
}

impl Reply {
    fn new(id: u64, tx: oneshot::Sender<Response>) -> Self {
        Self {
            id,
            tx,
            agent: None,
            #[cfg(test)]
            guarded: None,
        }
    }

    fn send(self, result: Result<Value, String>) {
        #[cfg(test)]
        if let Some((name, before, reasons)) = &self.guarded {
            guard::check_guarded(name, before, reasons, &result);
        }
        let _ = self.tx.send(Response {
            id: self.id,
            result,
        });
    }
}

/// The engine's state. Lives on the engine thread in an
/// `Rc<RefCell<Engine>>`; no borrow is held across an await.
pub struct Engine {
    this: Weak<RefCell<Engine>>,
    ex: Rc<LocalExecutor<'static>>,
    /// `None` in `ui render`: no list, no sessions.
    transport: Option<SharedTransport>,
    /// See [`Options::observe_only`].
    observe_only: bool,
    /// See [`Options::preview`].
    preview: bool,
    /// The app the engine runs in.
    platform: SharedPlatform,
    /// The sheets, the fonts and the app update (`$.app`).
    app: app::AppState,
    /// The optional fields of `$` each client reads that said so
    /// ([`Method::Uses`]); the others read every field.
    clients: HashMap<handle::ClientId, DataUses>,
    /// The session list, its hosts, the filter and the persisted state.
    list: SessionList,
    /// The session list's tasks.
    pollers: Vec<Task<()>>,
    /// Every connection to a session, shown or not (see [`conns`]).
    conns: HashMap<SessionRef, OpenSession>,
    /// The session the window shows (the open session): one of `conns`.
    shown: Option<SessionRef>,
    /// The sessions shown so far, for Back and Forward (see [`history`]).
    history: history::History,
    /// Sessions to connect in the background once their row is known,
    /// with the number of their wait.
    connecting: HashMap<SessionRef, u64>,
    /// Work naming a session that waits for its connection.
    held: HashMap<SessionRef, conns::Holding>,
    /// The task dropping idle background connections runs.
    sweeping: bool,
    /// Tests: a session shown before goes at once (see `Engine::hide`).
    #[cfg(test)]
    drop_left: bool,
    /// Transcripts of deck sessions switched away from.
    cache: cache::SessionCache,
    /// A session to open once its list row tells its kind.
    pending_open: Option<PendingOpen>,
    pending_open_seq: u64,
    /// `restore_session` waiting for the last session's list row.
    pending_restore: Option<SessionRef>,
    /// A started action in progress (`$.deck.busy`).
    busy: Option<String>,
    /// The outcomes of the user's actions not dismissed yet, oldest first
    /// (`$.deck.notices`, at most [`actions::MAX_NOTICES`]).
    notices: std::collections::VecDeque<Notice>,
    /// The id of the last notice.
    next_notice: u64,
    /// A Stop of a read-only session waiting for its confirming call.
    pending_stop: Option<PendingStop>,
    /// Deck sessions the app has titled (or tried to) from a prompt.
    titled: HashSet<SessionRef>,
    /// The extension dialogs the app answered (written), by request id:
    /// the response. A session opened again shows them answered, although
    /// its output does not say so.
    answered: open::Answered,
    /// The dialogs whose answer is being sent (queued in the outbox, or
    /// being written), by request id: another answer to one is refused (pi
    /// takes only the first).
    answering: HashSet<String>,
    /// Prompts and dialog answers on their way to deck sessions.
    outbox: outbox::Outbox,
    /// Deck sessions left (another one was opened) while dialogs in them
    /// waited for the user: those dialogs. Opened again, the session shows
    /// them once its driver reports the dialogs that wait (unless what it
    /// read since closes them, see
    /// [`RequestScan::restore`](crate::agent::RequestScan::restore)).
    /// Their rows `needs_attention` until then, until each times out, or
    /// until the session ends.
    waiting: HashMap<SessionRef, Vec<PendingRequest>>,
    /// The timer that drops the next `waiting` entry when it times out.
    waiting_timer: Option<(u64, Task<()>)>,
    /// What was published, and to whom.
    publishing: Publishing,
    /// Now, in seconds since the epoch, for the durations of
    /// `$.children` and how old what is shown is (`$.session.stale_text`,
    /// `$.deck.list_stale_text`): set every second by the clock task.
    clock: u64,
    /// Ends the pauses before trying again after a failure: notified when
    /// the network seems to work again (see [`crate::wake`]). Shared with
    /// the list watchers and the open session's driver.
    wake: Wake,
    /// The clock task.
    clock_task: Option<Task<()>>,
    /// What is kept between runs.
    store: store::Store,
    /// The transcripts' sources kept in the store, and the open session's
    /// recorder.
    mirrors: mirror::Mirrors,
}

impl Engine {
    fn new(transport: Option<SharedTransport>, options: Options) -> Rc<RefCell<Self>> {
        let Options {
            platform,
            legacy_settings,
            state: state_file,
            store: store_dir,
            observe_only,
            preview,
        } = options;
        let (mut list, state_error) = SessionList::load(state_file);
        list.migrate_settings(legacy_settings);
        // An engine that only observes changes nothing of the app's.
        let (store, stored) = store::Store::open(store_dir.filter(|_| !observe_only));
        // Over the store's mirrors, only a small layer in memory.
        let cache = match store.dir() {
            Some(_) => cache::SessionCache::new(cache::CAPACITY_OVER_MIRRORS),
            None => cache::SessionCache::default(),
        };
        let engine = Rc::new_cyclic(|this| {
            RefCell::new(Self {
                this: this.clone(),
                ex: Rc::new(LocalExecutor::new()),
                transport,
                observe_only,
                preview,
                platform: platform.unwrap_or_else(|| std::sync::Arc::new(NoPlatform)),
                app: app::AppState::default(),
                clients: HashMap::new(),
                list,
                pollers: Vec::new(),
                conns: HashMap::new(),
                shown: None,
                history: history::History::default(),
                connecting: HashMap::new(),
                held: HashMap::new(),
                sweeping: false,
                #[cfg(test)]
                drop_left: false,
                cache,
                pending_open: None,
                pending_open_seq: 0,
                pending_restore: None,
                busy: None,
                notices: std::collections::VecDeque::new(),
                next_notice: 0,
                pending_stop: None,
                titled: HashSet::new(),
                answered: open::Answered::default(),
                answering: HashSet::new(),
                outbox: outbox::Outbox::default(),
                waiting: HashMap::new(),
                waiting_timer: None,
                publishing: Publishing::new(),
                clock: now_secs(),
                wake: Wake::default(),
                clock_task: None,
                store,
                mirrors: mirror::Mirrors::default(),
            })
        });
        {
            let mut e = engine.borrow_mut();
            if let Some((level, text)) = state_error {
                e.notify(level, text);
            }
            e.restore_stored(stored);
            let data = e.data();
            e.publishing.start(data);
            e.publishing.header = e.header();
        }
        engine
    }

    /// Spawns a task on the engine's executor with a weak reference to the
    /// engine.
    fn spawn_task<F>(&self, f: impl FnOnce(Weak<RefCell<Engine>>) -> F) -> Task<()>
    where
        F: Future<Output = ()> + 'static,
    {
        self.ex.spawn(f(self.this.clone()))
    }

    /// Starts the publisher and, with a transport, the session list.
    fn start(&mut self) {
        self.start_publisher();
        self.start_list();
        self.clock_task = Some(self.spawn_task(clock));
    }

    /// The tasks to drop when the engine stops.
    fn shutdown(&mut self) -> Vec<Task<()>> {
        // While the connections are there: their mirrors get what was
        // recorded.
        for s in self.conn_refs() {
            self.mirror_left(&s);
        }
        let mut tasks = std::mem::take(&mut self.pollers);
        self.shown = None;
        for (_, conn) in self.conns.drain() {
            tasks.extend(conn.into_tasks());
        }
        self.held.clear();
        tasks.extend(self.publishing.task.take());
        tasks.extend(self.clock_task.take());
        tasks.extend(self.waiting_timer.take().map(|(_, t)| t));
        self.publishing.subscribers.clear();
        self.publishing.waiting.clear();
        self.flush_store_at_exit();
        tasks
    }

    // -- Requests ------------------------------------------------------------

    fn handle(
        &mut self,
        client: handle::ClientId,
        request: Request,
        tx: oneshot::Sender<Response>,
    ) {
        let reply = Reply::new(request.id, tx);
        match request.method {
            Method::State {
                uses,
                min_rev,
                session,
            } => {
                let uses = uses.unwrap_or(DataUses::ALL);
                match session.filter(|s| self.shown.as_ref() != Some(s)) {
                    // Named, not shown: built for its connection, once it
                    // is usable.
                    Some(s) => self.on_named(s, conns::Held::State { uses, reply }),
                    None => self.state(uses, min_rev, reply),
                }
            }
            Method::Uses(uses) => {
                self.clients.insert(client, uses);
                self.done(reply, Ok(json!({})));
            }
            Method::Action(a) => {
                self.publishing.took_action(&request.actor);
                self.action(a, &request.actor, reply)
            }
            Method::Report(r) => {
                self.report(r);
                self.done(reply, Ok(json!({})));
            }
        }
    }

    /// The optional fields `client` reads (every field until it says).
    fn client_uses(&self, client: handle::ClientId) -> DataUses {
        self.clients.get(&client).copied().unwrap_or(DataUses::ALL)
    }

    /// The last handle of `client` was dropped.
    fn forget_client(&mut self, client: handle::ClientId) {
        self.clients.remove(&client);
    }

    fn action(&mut self, action: Action, actor: &Actor, reply: Reply) {
        // A host the UI gave starts a session there at once where
        // the platform says so: it is `new_session`, with its guard.
        if let Action::BeginNewSession {
            host: Some(host),
            given: true,
        } = &action
            && self.platform.starts_given_host_at_once()
        {
            let host = host.clone();
            let agent = crate::agent::AgentId::Pi;
            return self.action(Action::NewSession { host, agent }, actor, reply);
        }
        // The action that confirms a sheet closes it as it is taken (as
        // the window closed it on sending): the outcome is a notice.
        match &action {
            Action::NewSession { .. } => self.close_sheet(&["new_session"]),
            Action::RenameSession { .. } | Action::RenameHost { .. } => {
                self.close_sheet(&["rename", "rename_host"])
            }
            Action::CreateSection { .. } | Action::RenameSection { .. } => {
                self.close_sheet(&["section"])
            }
            _ => {}
        }
        let kind = action.kind();
        // Any other action cancels a Stop waiting for confirmation; loading
        // earlier output, a change of the network and writing the store are
        // not ones the user chose (a list scrolled to its start runs the
        // first, the system the second, the app going to the background or
        // quitting the third); a notice is dismissed by its timer as
        // often as by a click.
        if !matches!(
            action,
            Action::StopSession { .. }
                | Action::LoadEarlier { .. }
                | Action::NetworkChanged
                | Action::Flush
                | Action::DismissNotice { .. }
                | Action::SetListRules { .. }
                // The app's own state, which a Stop's confirmation does
                // not depend on.
                | Action::BeginNewSession { .. }
                | Action::CancelNewSession
                | Action::BeginRename { .. }
                | Action::BeginRenameHost { .. }
                | Action::BeginNewSection { .. }
                | Action::BeginRenameSection { .. }
                | Action::CancelRename
                | Action::ShowSettings
                | Action::HideSettings
                | Action::MakeTextBigger
                | Action::MakeTextSmaller
                | Action::MakeTextNormalSize
                | Action::SetTextScale { .. }
                | Action::SetFont { .. }
                | Action::CheckForUpdates
                | Action::ApplyUpdate
                | Action::DismissUpdate
                | Action::CopyText { .. }
        ) {
            self.cancel_pending_stop();
        }
        // Its guard: an engine that only observes first, then (once the
        // action is known to be for the open session) the state it needs.
        if let Some(r) = self.observe_refusal(kind) {
            return self.refuse(reply, r);
        }
        // Actions of the display name the shown session: the client may not
        // know yet that another one was opened. One for a session that is
        // not shown (a list of its transcript that reached its start, a
        // click that raced the switch, a client naming another session) is
        // refused by its guard, against that session (see
        // `Engine::not_shown`), without connecting it.
        if let Some((host, id)) = action.shown_session_target()
            && !self.shown_is(host, id)
        {
            let target = SessionRef::new(host, id);
            if let Some(r) = self.refusal(kind, Some(&target)) {
                return self.refuse(reply, r);
            }
            // A client displays it beside the shown one.
            return self.run_action(action, actor, Some(&target), reply);
        }
        // An action on a session that is not shown runs against that
        // session's connection (made in the background if need be), with
        // the same guard and handler; nothing is shown.
        if let Some((host, id)) = action.session_target()
            && !self.shown_is(host, id)
        {
            let session = SessionRef::new(host, id);
            let actor = actor.clone();
            return self.on_named(
                session,
                conns::Held::Action {
                    action,
                    actor,
                    reply,
                },
            );
        }
        // Any other runs against the shown session's connection (when it
        // acts on a session at all).
        let target = self.shown.clone();
        self.run_action(action, actor, target.as_ref(), reply);
    }

    /// Runs `action` against `target`'s connection (the session it names,
    /// or the shown one: see [`conns`]): its guard, then its handler.
    fn run_action(
        &mut self,
        action: Action,
        actor: &Actor,
        target: Option<&SessionRef>,
        mut reply: Reply,
    ) {
        let kind = action.kind();
        // Every engine test checks the action's outcome against its guard
        // (`$.actions`) as it stands now; but a preview engine's, whose
        // `$.actions` says what the app's engine would allow, not what it
        // runs (see `Options::preview`).
        #[cfg(test)]
        if !self.preview {
            let actions = self.actions_data(target);
            let reasons = actions.reasons();
            reply.guarded = Some((kind.name(), self.availability(kind, target), reasons));
        }
        if let Some(r) = self.refusal(kind, target) {
            return self.refuse(reply, r);
        }
        // A guard that lets a session's action run found its connection.
        let on = |target: Option<&SessionRef>| target.cloned().expect("its guard needs a session");
        if let Actor::Agent(name) = actor
            && actor::changes_what_the_human_sees(&action)
        {
            reply.agent = Some(Box::new((name.clone(), action.clone())));
        }
        let result = match action {
            Action::SendPrompt { text, .. } => return self.send_prompt(&on(target), &text, reply),
            Action::Abort { .. } => return self.take_queue(&on(target), true, reply),
            Action::Dequeue { .. } => return self.take_queue(&on(target), false, reply),
            Action::SendRpc { rpc, .. } => return self.send_rpc(&on(target), rpc, reply),
            Action::SetModel { value, .. } => return self.set_model(&on(target), &value, reply),
            Action::SetThinking { value, .. } => {
                return self.set_thinking(&on(target), &value, reply);
            }
            Action::AnswerDialog {
                request_id, answer, ..
            } => return self.answer_dialog(&on(target), request_id, answer, reply),
            Action::CancelOutbox { host, id, key } => {
                return self.cancel_outbox(&SessionRef::new(host, id), &key, reply);
            }
            Action::OpenSession { host, id } => {
                self.open_session(SessionRef::new(host, id));
                Ok(())
            }
            Action::OpenLink { host, id, from } => {
                self.open_link(SessionRef::new(host, id), from.as_deref());
                Ok(())
            }
            Action::OpenAdjacentSession { direction } => {
                self.open_adjacent_session(direction);
                Ok(())
            }
            Action::RestoreSession => {
                self.restore_session();
                Ok(())
            }
            Action::RenameSession { host, id, title } => {
                return self.rename_session(SessionRef::new(host, id), title, reply);
            }
            Action::NewSession { host, agent } => return self.new_session(host, agent, reply),
            Action::StopSession {
                host,
                id,
                confirmed,
            } => {
                return self.stop_session(SessionRef::new(host, id), confirmed, reply);
            }
            Action::ToggleHost { host } => {
                self.toggle_host(host);
                Ok(())
            }
            Action::SetGroupBy { value } => {
                self.set_group_by(value);
                Ok(())
            }
            Action::SetSortBy { value } => {
                self.set_sort_by(value);
                Ok(())
            }
            Action::ToggleGroup { group } => self.toggle_group(&group),
            Action::SetListRules { rules } => {
                self.list.rules = rules.map(|mut r| {
                    r.index();
                    std::sync::Arc::new(r)
                });
                Ok(())
            }
            Action::SetCollapsible {
                host,
                id,
                key,
                open,
            } => {
                self.set_collapsible(SessionRef::new(host, id), key, open);
                Ok(())
            }
            Action::AddHost { host } => return self.add_host(&host, reply),
            Action::RenameHost { host, label } => return self.rename_host(host, label, reply),
            Action::CreateSection { label, host, id } => {
                let session =
                    id.map(|id| SessionRef::new(host.unwrap_or_else(|| "local".into()), id));
                self.create_section(&label, session)
            }
            Action::RenameSection { section, label } => self.rename_section(&section, &label),
            Action::DeleteSection { section } => self.delete_section(&section),
            Action::MoveSection { section, to } => self.move_section(&section, &to),
            Action::ToggleSection { section } => self.toggle_section(&section),
            Action::MoveToSection { host, id, section } => {
                // An empty section, as none: out of every section.
                let section = section.as_deref().map(str::trim).filter(|s| !s.is_empty());
                self.move_to_section(SessionRef::new(host, id), section)
            }
            Action::HideHost { host } => self.hide_host(host),
            Action::ShowHost { host } => {
                self.show_host(&host);
                Ok(())
            }
            Action::ShowQuietRecords { shown } => {
                self.show_quiet_records(shown);
                Ok(())
            }
            Action::ToggleQuietRecords => {
                self.show_quiet_records(!self.list.quiet_shown);
                Ok(())
            }
            Action::Reconnect => {
                self.reconnect();
                Ok(())
            }
            Action::NetworkChanged => {
                self.wake.notify();
                Ok(())
            }
            Action::Flush => return self.flush_store(true, Some(reply)),
            Action::SetFilter { field, value } => self.change_filter(|f| f.set(field, &value)),
            Action::ToggleFilter { field, value } => {
                self.change_filter(|f| f.toggle(field, value.as_deref()))
            }
            // Cancelled above, as by any other action.
            Action::CancelStop => Ok(()),
            Action::DismissNotice { id } => {
                self.dismiss_notice(id);
                Ok(())
            }
            Action::ResetFilter => self.change_filter(|f| {
                *f = Filter::default();
                Ok(())
            }),
            Action::SetView { view, .. } => self.set_view(&on(target), view),
            Action::LoadEarlier { .. } => return self.load_earlier(&on(target), reply),
            Action::GoBack { .. } => {
                self.go(history::Step::Back);
                Ok(())
            }
            Action::GoForward { .. } => {
                self.go(history::Step::Forward);
                Ok(())
            }
            Action::BeginNewSession { host, .. } => {
                self.open_sheet(app::Sheet::NewSession { host });
                Ok(())
            }
            Action::BeginRename { host, id, title } => {
                self.open_sheet(app::Sheet::Rename {
                    session: SessionRef::new(host, id),
                    title,
                });
                Ok(())
            }
            Action::BeginRenameHost { host, label } => {
                self.open_sheet(app::Sheet::RenameHost { host, label });
                Ok(())
            }
            Action::BeginNewSection { host, id } => {
                let session =
                    id.map(|id| SessionRef::new(host.unwrap_or_else(|| "local".into()), id));
                self.open_sheet(app::Sheet::Section {
                    section: None,
                    session,
                });
                Ok(())
            }
            Action::BeginRenameSection { section } => {
                if self.list.user_sections.iter().any(|u| u.id == section) {
                    self.open_sheet(app::Sheet::Section {
                        section: Some(section),
                        session: None,
                    });
                    Ok(())
                } else {
                    self.fail(format!("begin_rename_section: no section `{section}`"))
                }
            }
            Action::ShowSettings => {
                self.open_sheet(app::Sheet::Settings);
                Ok(())
            }
            Action::CancelNewSession => {
                self.close_sheet(&["new_session"]);
                Ok(())
            }
            Action::CancelRename => {
                self.close_sheet(&["rename", "rename_host", "section"]);
                Ok(())
            }
            Action::HideSettings => {
                self.close_sheet(&["settings"]);
                Ok(())
            }
            Action::MakeTextBigger => {
                self.step_text_size(Some(true));
                Ok(())
            }
            Action::MakeTextSmaller => {
                self.step_text_size(Some(false));
                Ok(())
            }
            Action::MakeTextNormalSize => {
                self.step_text_size(None);
                Ok(())
            }
            Action::SetTextScale { scale } => self.set_text_scale(scale),
            Action::SetFont { role, family } => {
                self.set_font(role, family);
                Ok(())
            }
            Action::CheckForUpdates => {
                self.check_for_updates();
                Ok(())
            }
            Action::ApplyUpdate => {
                self.apply_update();
                Ok(())
            }
            Action::DismissUpdate => {
                self.dismiss_update();
                Ok(())
            }
            Action::CopyText { text } => {
                self.platform.copy_text(text);
                Ok(())
            }
        };
        self.done(reply, result.map(|()| json!({})));
    }
}

#[cfg(test)]
mod tests;

/// Now, in seconds since the epoch.
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Ticks [`Engine::clock`] every second (see [`Engine::tick`]).
async fn clock(weak: Weak<RefCell<Engine>>) {
    loop {
        // At the next whole second, so every duration ticks together.
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_millis());
        async_io::Timer::after(std::time::Duration::from_millis(1000 - u64::from(ms))).await;
        let Some(e) = weak.upgrade() else { return };
        e.borrow_mut().tick(now_secs());
    }
}

impl Engine {
    /// A second of the clock, at `now`: sets [`Engine::clock`] and moves on
    /// when the open session and the session list were last known to be
    /// connected (see [`stale`]). The data model changes with it only while
    /// the open session has running children (their durations) or when how
    /// old the transcript or the list is reads differently (once a minute
    /// at most).
    fn tick(&mut self, now: u64) {
        let before = self.stale_texts();
        let gap = now > self.clock + stale::CLOCK_GAP;
        self.clock = now;
        let up = self.list.up;
        self.list.seen.tick(now, up, gap);
        for open in self.conns.values_mut() {
            let live = open.conn.is_live();
            open.seen.tick(now, live, gap);
        }
        if self.has_children() || self.stale_texts() != before {
            self.mark();
        }
    }
}
