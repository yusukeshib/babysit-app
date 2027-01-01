//! The session list and its hosts: one watcher per host, the rows they
//! report, the filter, the collapsed hosts and the persisted state
//! (`state.json`). At start, the rows and hosts the store kept show until
//! each host's list arrives (see [`SessionList::unconfirmed`]).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_executor::{LocalExecutor, Task};
use async_io::Timer;
use futures::channel::mpsc;
use futures::future::{Either, select};
use futures::{FutureExt, StreamExt as _};

use serde_json::json;

use super::stale::Seen;
use super::{Engine, Reply, StateFile, now_secs};
use crate::driver::NoticeLevel;
use crate::filter::{Filter, HostState, SavedSection, SavedSession, SavedState};
use crate::host_labels::HostLabels;
use crate::sessions::{
    self, Direction, GroupBy, ListRules, POLL_INTERVAL, SectionRows, SessionGroup, SortBy,
    UserSection,
};
use crate::transport::{
    LabelChange, RemoteHost, SessionInfo, SessionRef, SessionScope, SharedTransport, Transport as _,
};
use crate::wake::Wake;
use crate::watch::{ENDED_GRACE, HostEvent, HostSessions, NeededRows, watch_host};

/// How long changes of the session list are gathered before they are
/// applied, so a burst of them is published once. A host's first report is
/// applied at once. (Long in tests, to tell the two apart.)
pub(super) const LIST_COALESCE: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_millis(500)
};
/// How long after an answer `babysit hosts` is read again (after a failed
/// call, [`POLL_INTERVAL`]). (Short in tests.)
const HOSTS_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(60)
};

/// How often the label of a host whose list is followed is read again.
/// (Short in tests.)
const LABEL_INTERVAL: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(5 * 60)
};

/// What a list watcher starts from: what the store kept of the session
/// list (see [`SessionList::seed`]), or what the list showed when it is
/// started again (see [`SessionList::stored_seed`]).
pub(super) struct ListSeed {
    /// The last answer of `babysit hosts`, with the hosts it reported
    /// offline (those that are not fixed are not followed, see
    /// [`Watch::follow_only`]).
    pub(super) hosts: Option<Vec<RemoteHost>>,
    /// The stored rows by host (see [`HostSessions::with_stored`]).
    pub(super) rows: BTreeMap<String, Vec<Arc<SessionInfo>>>,
    /// Ended rows of this run by host, kept until the hosts' ended rows
    /// are read again (see [`HostSessions::with_stored`]).
    pub(super) ended: BTreeMap<String, Vec<Arc<SessionInfo>>>,
    /// When the hosts whose lists arrived in this run were last followed:
    /// each one's first stream asks for what changed since (see
    /// [`watch_host`]).
    pub(super) seen: BTreeMap<String, SystemTime>,
}

/// The session list across hosts, and what is persisted with it.
pub(super) struct SessionList {
    /// Shared with the host watchers' copy (see [`HostSessions::rows`]).
    pub(super) sessions: Vec<Arc<SessionInfo>>,
    /// What the plugins of the window say of the sessions.
    pub(super) rules: Option<Arc<ListRules>>,
    /// Changes whenever `sessions` does (see [`Engine::changes`]).
    pub(super) list_rev: u64,
    /// The rows of sessions their host's list leaves out (they ended
    /// before the list's `--recent` window), read from the host's full
    /// list to open or connect them (see `Engine::look_up_session`):
    /// [`Self::row`] falls back to them, so they open and follow as listed
    /// sessions do, without a row in the sidebar. Each goes once another
    /// session is shown and its session is not connected.
    pub(super) looked_up: HashMap<SessionRef, Arc<SessionInfo>>,
    /// The connected sessions whose rows are being looked up in their
    /// hosts' full lists (see `Engine::look_up_session`).
    pub(super) looking_up: HashSet<SessionRef>,
    /// The sessions of `sessions` (see [`super::SessionHeader::listed`]).
    pub(super) listed: Arc<BTreeSet<SessionRef>>,
    /// The transport's own hosts (see
    /// [`crate::transport::Transport::base_hosts`]); `local` without one.
    pub(super) base_hosts: Vec<String>,
    /// Hosts the user added with `add_host` (persisted).
    pub(super) configured_hosts: Vec<String>,
    /// Tells the list watcher the fixed hosts ([`Self::fixed_hosts`]) when
    /// they change.
    fixed_tx: Option<mpsc::UnboundedSender<Vec<String>>>,
    /// Tells the list watcher whose ended rows are needed (see
    /// [`Engine::want_ended_rows`]).
    want_tx: Option<mpsc::UnboundedSender<WantEnded>>,
    /// What the list watcher was told it is: every host's ended rows, or
    /// those of these hosts.
    wanted_all: bool,
    wanted: BTreeSet<String>,
    /// The hosts whose ended rows are in (see
    /// [`HostSessions::has_ended`]).
    pub(super) ended_hosts: BTreeSet<String>,
    /// Remote hosts from `babysit hosts`.
    pub(super) hosts: Vec<String>,
    /// The hosts of `hosts` that `babysit hosts` last reported offline
    /// (kept in the store, see [`super::store`]). Those that are not fixed
    /// are not followed while it says so: they fail with
    /// [`crate::watch::OFFLINE`] at once.
    pub(super) offline_hosts: BTreeSet<String>,
    /// Hosts left out while their list is not followed (Hide While
    /// Offline; persisted), in the order they were hidden (see
    /// [`Self::hides_host`]).
    pub(super) hidden_hosts: Vec<String>,
    /// Transcripts show the rows of what the agent's interface does not
    /// display (persisted; see [`crate::transcript::Item::quiet`]).
    pub(super) quiet_shown: bool,
    /// `babysit hosts` has answered once: `hosts` is the host set.
    pub(super) hosts_read: bool,
    /// This machine's tailnet host (`ts://<name>`), once babysit has told
    /// it (see [`crate::transport::Transport::self_host`]).
    pub(super) this_host: Option<String>,
    pub(super) list_error: Option<String>,
    /// Why each host's list is not followed now (its watch failed), by
    /// host: shown on the host's section header.
    pub(super) host_errors: BTreeMap<String, String>,
    pub(super) hosts_error: Option<String>,
    pub(super) list_loaded: bool,
    /// Some host's list is followed now (see
    /// [`HostSessions::any_connected`]).
    pub(super) up: bool,
    /// When some host's list was last known to be followed
    /// (`$.deck.list_stale_text`).
    pub(super) seen: Seen,
    /// When each host's list was last known to be followed, as far as the
    /// store knows (see [`super::store`]): moved on while it is.
    pub(super) host_seen: BTreeMap<String, u64>,
    /// The hosts followed now (see [`HostSessions::connected_hosts`]).
    pub(super) connected_hosts: BTreeSet<String>,
    /// Hosts the store names (their rows, or outbox entries of their
    /// sessions) whose list has not arrived in this run: their rows are
    /// those of an earlier run, which tell a session's kind but not
    /// whether it runs now (see [`Self::live_row`]). A host the app no
    /// longer follows ([`Self::host_untracked`]) leaves it: its list will
    /// not arrive.
    pub(super) unconfirmed: BTreeSet<String>,
    /// What the store kept of the list, for the first list watcher: the
    /// rows by host and the last answer of `babysit hosts`.
    pub(super) seed: Option<ListSeed>,
    /// Session list filter, persisted to `state_file`.
    pub(super) filter: Filter,
    /// `~/.config/babysit-app/state.json`; `None`: not persisted.
    state_file: Option<StateFile>,
    /// Hosts whose sidebar section is closed (persisted).
    pub(super) collapsed_hosts: Vec<String>,
    /// How the sidebar is divided: by host, by type or by parent (persisted).
    pub(super) group_by: GroupBy,
    /// How each sidebar section's rows are ordered (persisted).
    pub(super) sort_by: SortBy,
    /// Types of session whose sidebar section is closed, by
    /// [`SessionGroup::as_str`] (persisted).
    pub(super) collapsed_groups: Vec<String>,
    /// The user's sidebar sections in sidebar order, each with its
    /// sessions (persisted).
    pub(super) user_sections: Vec<UserSection>,
    /// Collapsibles toggled on sessions' pages, the latest last
    /// (persisted).
    pub(super) collapsibles: Vec<crate::filter::SavedCollapsible>,
    /// The view a process opens with (the one chosen last), persisted.
    pub(super) process_view: crate::filter::SavedView,
    /// The session opened last (persisted).
    pub(super) last_session: Option<SessionRef>,
    /// The app's settings (`$.app.settings`, persisted).
    pub(super) settings: crate::ui::data::AppSettings,
    /// The state file has no settings yet (see [`Self::migrate_settings`]).
    settings_missing: bool,
    /// Hosts whose last list report was not an error.
    pub(super) healthy_hosts: HashSet<String>,
    /// The hosts' labels as read from them (see [`crate::host_labels`]).
    pub(super) host_labels: HostLabels,
    /// When each host's label was last asked for (Unix seconds).
    pub(super) labels_read: BTreeMap<String, u64>,
    /// Counts each host's renames, when they start and when they end: a
    /// label read that started at another count is dropped, since babysit
    /// may have answered it before the rename (see
    /// [`Engine::read_host_labels`]).
    label_renames: HashMap<String, u64>,
    /// The hosts whose list arrived in this run (their snapshot; see
    /// [`HostSessions::listed_hosts`]): with their ended rows in, such a
    /// list is complete (see [`Engine::absent_from_list`]).
    pub(super) listed_hosts: BTreeSet<String>,
}

/// The row of `rows` with id `parent` that `session` was started from:
/// the one on `session`'s host, else the first on another host (as the
/// sidebar nests it); none when that is `session` itself.
pub(super) fn parent_in(
    rows: &[Arc<SessionInfo>],
    session: &SessionRef,
    parent: &str,
) -> Option<SessionRef> {
    let rows = || rows.iter().filter(|s| s.id == parent);
    rows()
        .find(|s| s.host == session.host)
        .or_else(|| rows().next())
        .filter(|s| !(s.host == session.host && s.id == session.id))
        .map(|s| SessionRef::new(s.host.clone(), s.id.clone()))
}

impl SessionList {
    /// An empty list with the state persisted in `state_file` (defaults
    /// without one), and what to tell about reading it (see
    /// [`read_state`]).
    pub(super) fn load(mut state_file: Option<StateFile>) -> (Self, Option<(NoticeLevel, String)>) {
        let (state, error) = match state_file.as_mut() {
            None => (SavedState::default(), None),
            Some(file) => read_state(file),
        };
        let list = Self {
            sessions: Vec::new(),
            rules: None,
            list_rev: 0,
            looked_up: HashMap::new(),
            looking_up: HashSet::new(),
            listed: Arc::default(),
            base_hosts: vec!["local".to_owned()],
            configured_hosts: state.hosts,
            fixed_tx: None,
            want_tx: None,
            wanted_all: false,
            wanted: BTreeSet::new(),
            ended_hosts: BTreeSet::new(),
            hosts: Vec::new(),
            offline_hosts: BTreeSet::new(),
            hidden_hosts: state.hidden_hosts,
            quiet_shown: state.show_quiet_records,
            hosts_read: false,
            this_host: None,
            list_error: None,
            host_errors: BTreeMap::new(),
            hosts_error: None,
            list_loaded: false,
            up: false,
            seen: Seen::default(),
            host_seen: BTreeMap::new(),
            connected_hosts: BTreeSet::new(),
            unconfirmed: BTreeSet::new(),
            seed: None,
            filter: state.filter,
            state_file,
            collapsed_hosts: state.collapsed_hosts,
            group_by: state.group_by,
            sort_by: state.sort_by,
            collapsed_groups: state.collapsed_groups,
            user_sections: loaded_sections(state.sections),
            collapsibles: state.collapsibles,
            process_view: state.process_view,
            last_session: state.last_session.map(|s| SessionRef::new(s.host, s.id)),
            settings_missing: state.settings.is_none(),
            settings: state.settings.unwrap_or_default(),
            healthy_hosts: HashSet::new(),
            host_labels: HostLabels::default(),
            labels_read: BTreeMap::new(),
            label_renames: HashMap::new(),
            listed_hosts: BTreeSet::new(),
        };
        (list, error)
    }

    /// The list row of `session`, or the one looked up for it (see
    /// [`Self::looked_up`]).
    pub(super) fn row(&self, session: &SessionRef) -> Option<&SessionInfo> {
        self.sessions
            .iter()
            .find(|s| s.host == session.host && s.id == session.id)
            .or_else(|| self.looked_up.get(session))
            .map(|s| &**s)
    }

    /// Whether `session` has a row: a list row, or the one looked up for
    /// it (see [`Self::looked_up`]).
    pub(super) fn is_listed(&self, session: &SessionRef) -> bool {
        self.listed.contains(session) || self.looked_up.contains_key(session)
    }

    /// Whether the ended sessions the filter shows are being read: the
    /// list is loaded (until then it is loading as a whole), the filter
    /// shows ended sessions, and a host whose list is followed has not had
    /// its ended rows read yet (`$.deck.ended_loading`).
    pub(super) fn ended_loading(&self) -> bool {
        self.list_loaded
            && !self.filter.running_only
            && self
                .connected_hosts
                .iter()
                .any(|h| !self.ended_hosts.contains(h))
    }

    /// The list row of `session` when it comes from this run's list of
    /// its host, not from the store: only such a row says whether the
    /// session runs or ended for what the engine does about it (opening
    /// it with control, failing outbox entries, dropping waiting dialogs).
    pub(super) fn live_row(&self, session: &SessionRef) -> Option<&SessionInfo> {
        if self.unconfirmed.contains(&session.host) {
            return None;
        }
        self.row(session)
    }

    /// What a list watcher started again (`reconnect`: on iOS, whenever
    /// the app comes back to the foreground) starts from, so the list
    /// shows what it showed until each host's new stream reports, as after
    /// a restart: every row shown (stored ones until their host's snapshot
    /// replaces them), the ended rows of the hosts whose list arrived in
    /// this run also kept apart (a new stream reports only the sessions
    /// that have not finished; ended ones stay ended), when those hosts
    /// were last followed (their streams ask for what changed since, so
    /// sessions that ended meanwhile come as ended), and the last
    /// `babysit hosts` answer, whose hosts are followed at once.
    fn stored_seed(&self) -> ListSeed {
        let mut rows: BTreeMap<String, Vec<Arc<SessionInfo>>> = BTreeMap::new();
        let mut ended: BTreeMap<String, Vec<Arc<SessionInfo>>> = BTreeMap::new();
        for row in &self.sessions {
            if !self.unconfirmed.contains(&row.host) && row.ended_status().is_some() {
                ended.entry(row.host.clone()).or_default().push(row.clone());
            } else {
                rows.entry(row.host.clone()).or_default().push(row.clone());
            }
        }
        let seen = self
            .host_seen
            .iter()
            .filter(|(h, _)| !self.unconfirmed.contains(*h))
            .map(|(h, at)| (h.clone(), UNIX_EPOCH + Duration::from_secs(*at)))
            .collect();
        let hosts = (!self.hosts.is_empty()).then(|| self.remote_hosts());
        ListSeed {
            hosts,
            rows,
            ended,
            seen,
        }
    }

    /// The last answer of `babysit hosts`: `hosts`, those of
    /// `offline_hosts` offline (the online state of the others does not
    /// matter).
    pub(super) fn remote_hosts(&self) -> Vec<RemoteHost> {
        self.hosts
            .iter()
            .map(|h| RemoteHost {
                host: h.clone(),
                online: self.offline_hosts.contains(h).then_some(false),
            })
            .collect()
    }

    /// Whether `session`'s row is one kept from an earlier run (see
    /// [`Self::unconfirmed`]).
    pub(super) fn row_is_stored(&self, session: &SessionRef) -> bool {
        self.unconfirmed.contains(&session.host) && self.is_listed(session)
    }

    /// Whether `session`'s row may come only with its host's ended rows:
    /// it has none, or only a stored one that says it ended (a host's
    /// stream reports only the sessions that have not finished).
    pub(super) fn needs_ended_row(&self, session: &SessionRef) -> bool {
        !self.is_listed(session)
            || (self.row_is_stored(session)
                && self
                    .row(session)
                    .is_some_and(|r| r.ended_status().is_some()))
    }

    /// Whether the app no longer follows `host`: `babysit hosts` answered
    /// in this run, and neither it nor the fixed hosts name it. Unknown
    /// (false) until it answers.
    pub(super) fn host_untracked(&self, host: &str) -> bool {
        self.hosts_read && !self.host_options().iter().any(|h| h == host)
    }

    /// `host`'s rename count (see [`Self::label_renames`]).
    fn label_generation(&self, host: &str) -> u64 {
        self.label_renames.get(host).copied().unwrap_or(0)
    }

    /// A rename of `host` starts or ends (see [`Self::label_renames`]).
    fn next_label_generation(&mut self, host: &str) {
        *self.label_renames.entry(host.to_owned()).or_default() += 1;
    }

    /// The listed session `session` was started from: the row with its
    /// `parent` id on its own host, else the first such row on another host
    /// (as the sidebar nests it).
    pub(super) fn parent_of(&self, session: &SessionRef) -> Option<SessionRef> {
        let parent = self.row(session)?.parent.as_deref()?;
        parent_in(&self.sessions, session, parent)
    }

    /// The session's title from its list row.
    pub(super) fn title_of(&self, session: &SessionRef) -> Option<&str> {
        self.row(session).and_then(|s| s.title.as_deref())
    }

    /// Whether the app reads sessions from `host` (resolved, see
    /// [`crate::link::resolve`]): a fixed host ([`Self::fixed_hosts`]), a
    /// host `babysit hosts` names, or one with listed rows.
    pub(super) fn knows_host(&self, host: &str) -> bool {
        self.fixed_hosts().iter().any(|h| h == host)
            || self.hosts.iter().any(|h| h == host)
            || self.sessions.iter().any(|s| s.host == host)
    }

    /// Whether `host` is known ([`Self::knows_host`]) or may still turn out
    /// to be: any host before `babysit hosts` has answered, and a `ts://`
    /// host, which may be this machine, before its tailnet name is known.
    pub(super) fn may_know_host(&self, host: &str) -> bool {
        self.knows_host(host)
            || !self.hosts_read
            || (self.this_host.is_none() && host.starts_with("ts://"))
    }

    /// The hosts followed whatever `babysit hosts` says: the transport's
    /// own (`local` on the Mac), then those the user added.
    pub(super) fn fixed_hosts(&self) -> Vec<String> {
        let mut out = self.base_hosts.clone();
        for h in &self.configured_hosts {
            if !out.contains(h) {
                out.push(h.clone());
            }
        }
        out
    }

    /// The fixed hosts, then the remote hosts.
    pub(super) fn host_options(&self) -> Vec<String> {
        let mut out = self.fixed_hosts();
        for h in &self.hosts {
            if !out.contains(h) {
                out.push(h.clone());
            }
        }
        out
    }

    /// The hosts of [`Self::host_options`] but those left out because
    /// they are hidden ([`Self::hides_host`]): the hosts to start a
    /// session on (`$.host_items`).
    pub(super) fn shown_host_options(&self) -> Vec<String> {
        let mut out = self.host_options();
        out.retain(|h| !self.hides_host(h));
        out
    }

    /// Hosts in sidebar order: the fixed hosts, `babysit hosts`, then hosts
    /// only seen in the list; those the filter shows (see
    /// [`Filter::shows_host`]).
    pub(super) fn sidebar_hosts(&self) -> Vec<String> {
        let mut out = self.host_options();
        for s in &self.sessions {
            if !out.contains(&s.host) {
                out.push(s.host.clone());
            }
        }
        let active = self.filter.active_hosts(&self.sessions);
        let ruled: BTreeSet<&str> = match &self.rules {
            Some(_) => self.shown().iter().map(|s| s.host.as_str()).collect(),
            None => BTreeSet::new(),
        };
        out.retain(|h| {
            ruled.contains(h.as_str()) || self.filter.shows_host(h, self.host_state(h, &active))
        });
        out
    }

    /// What the filter needs to know about `host` ([`HostState`]);
    /// `active`: the hosts [`Filter::active_hosts`] tells.
    pub(super) fn host_state(&self, host: &str, active: &BTreeSet<&str>) -> HostState {
        HostState {
            offline: self.host_offline(host),
            active: active.contains(host),
            hidden: self.hides_host(host),
        }
    }

    /// Whether `host`'s list failed: its section header shows it offline,
    /// and Online Only leaves it out.
    pub(super) fn host_offline(&self, host: &str) -> bool {
        self.host_errors.contains_key(host)
    }

    /// Whether `host` is left out because it is hidden: it is in
    /// [`Self::hidden_hosts`] and its list is not followed now (it is
    /// offline, failed, or still being connected).
    pub(super) fn hides_host(&self, host: &str) -> bool {
        self.hidden_hosts.iter().any(|h| h == host) && !self.connected_hosts.contains(host)
    }

    /// How the sidebar is divided into sections now (see
    /// [`sessions::sidebar_items`]).
    pub(super) fn sections(&self) -> sessions::Sections<'_> {
        sessions::Sections {
            group_by: self.group_by,
            sort_by: self.sort_by,
            collapsed_hosts: &self.collapsed_hosts,
            collapsed_groups: &self.collapsed_groups,
            kinds: &self.filter.kinds,
            rules: self.rules.as_deref(),
        }
    }

    /// Takes the settings an earlier app kept in its own file, when the
    /// state file has none yet, and saves them there (once: the state
    /// file has them from then on).
    pub(super) fn migrate_settings(&mut self, legacy: Option<crate::ui::data::AppSettings>) {
        if !self.settings_missing {
            return;
        }
        let Some(legacy) = legacy else { return };
        self.settings = legacy.normalized();
        self.settings_missing = false;
        if let Err(e) = self.save() {
            eprintln!("babysit-app: {e}");
        }
    }

    /// The user sections in sidebar order, each with the rows of its
    /// sessions babysit lists, whatever the filter shows.
    pub(super) fn section_rows(&self) -> Vec<SectionRows<'_>> {
        self.user_sections
            .iter()
            .map(|section| SectionRows {
                section,
                rows: self
                    .sessions
                    .iter()
                    .filter(|s| section.holds(s))
                    .map(|s| &**s)
                    .collect(),
            })
            .collect()
    }

    /// The rows the sidebar shows, in list order: those the plugins say,
    /// without them those that pass the filter. One the plugins have not
    /// judged yet waits until they have.
    pub(super) fn shown(&self) -> Vec<&SessionInfo> {
        match &self.rules {
            Some(rules) => self
                .sessions
                .iter()
                .map(|s| &**s)
                .filter(|s| rules.rule(s).is_some_and(|r| r.shown))
                .collect(),
            None => self.passing(),
        }
    }

    /// The rows that pass the filter, in list order.
    pub(super) fn passing(&self) -> Vec<&SessionInfo> {
        let active = self.filter.active_hosts(&self.sessions);
        self.filter
            .apply(&self.sessions, |h| self.host_state(h, &active))
    }

    /// Saves what is persisted, unless it is not (or only read). The error
    /// says why it could not be saved.
    fn save(&self) -> Result<(), String> {
        let Some(StateFile {
            path,
            read_only: false,
        }) = &self.state_file
        else {
            return Ok(());
        };
        let state = SavedState {
            filter: self.filter.clone(),
            collapsed_hosts: self.collapsed_hosts.clone(),
            group_by: self.group_by,
            sort_by: self.sort_by,
            collapsed_groups: self.collapsed_groups.clone(),
            sections: self
                .user_sections
                .iter()
                .map(|u| SavedSection {
                    id: u.id.clone(),
                    name: u.name.clone(),
                    collapsed: u.collapsed,
                    sessions: u
                        .sessions
                        .iter()
                        .map(|s| SavedSession {
                            host: s.host.clone(),
                            id: s.id.clone(),
                        })
                        .collect(),
                })
                .collect(),
            last_session: self.last_session.as_ref().map(|s| SavedSession {
                host: s.host.clone(),
                id: s.id.clone(),
            }),
            hosts: self.configured_hosts.clone(),
            process_view: self.process_view,
            hidden_hosts: self.hidden_hosts.clone(),
            show_quiet_records: self.quiet_shown,
            collapsibles: self.collapsibles.clone(),
            settings: Some(self.settings.clone()),
        };
        // Whole or not at all: a crash or a full disk while writing leaves
        // the old file, never a part.
        super::atomic::write_file(path, state.to_json().as_bytes())
            .map_err(|e| format!("cannot save {}: {e}", path.display()))
    }
}

/// Reads the persisted state. What this version of the app cannot read is never
/// overwritten with defaults: an invalid file is moved aside to
/// `state.json.bad`, and a copy of one that lost values (a newer version's
/// kinds, colors or fields) is kept there. When that fails, or the file
/// cannot be read, nothing is saved in this run (`file` becomes
/// read-only). Returns the state and what to tell about it.
fn read_state(file: &mut StateFile) -> (SavedState, Option<(NoticeLevel, String)>) {
    let path = file.path.clone();
    let bad = with_suffix(&path, ".bad");
    let shown = path.display();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (SavedState::default(), None);
        }
        Err(e) => {
            file.read_only = true;
            let text = format!("cannot read {shown}: {e}; default filter in use, not saved");
            return (SavedState::default(), Some((NoticeLevel::Error, text)));
        }
    };
    match SavedState::parse(&text) {
        Ok((state, dropped)) if dropped.is_empty() => (state, None),
        Ok((state, dropped)) => {
            let what = format!("{shown}: left out {}", dropped.join("; "));
            let text = if file.read_only {
                what
            } else {
                match std::fs::copy(&path, &bad) {
                    Ok(_) => format!("{what} (the file is kept as {})", bad.display()),
                    Err(e) => {
                        file.read_only = true;
                        format!("{what}; not saved (cannot keep a copy: {e})")
                    }
                }
            };
            (state, Some((NoticeLevel::Warning, text)))
        }
        Err(e) => {
            let what = format!("{shown} is invalid ({e}); default filter in use");
            let text = if file.read_only {
                what
            } else {
                match std::fs::rename(&path, &bad) {
                    Ok(()) => format!("{what}; moved to {}", bad.display()),
                    Err(e) => {
                        file.read_only = true;
                        format!("{what}, not saved (cannot move it aside: {e})")
                    }
                }
            };
            (SavedState::default(), Some((NoticeLevel::Error, text)))
        }
    }
}

/// `path` with `suffix` added to its file name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

impl Engine {
    /// Starts the session list, with a transport (see [`watch_sessions`]).
    pub(super) fn start_list(&mut self) {
        if let Some(t) = self.transport.clone() {
            let this_host = t.clone();
            self.list.base_hosts = t.base_hosts();
            let (fixed_tx, fixed_rx) = mpsc::unbounded();
            self.list.fixed_tx = Some(fixed_tx);
            // A watcher started again is told again what is needed.
            let (want_tx, want_rx) = mpsc::unbounded();
            self.list.want_tx = Some(want_tx);
            self.list.wanted_all = false;
            self.list.wanted.clear();
            self.list.ended_hosts.clear();
            let fixed = self.list.fixed_hosts();
            let wake = self.wake.clone();
            // The first watcher starts from the store; one started again
            // (`reconnect`) from what the list shows (see `stored_seed`),
            // so no row goes before its host's new stream reports.
            let seed = self
                .list
                .seed
                .take()
                .unwrap_or_else(|| self.list.stored_seed());
            let channels = Channels {
                fixed: fixed_rx,
                want: want_rx,
            };
            self.pollers = vec![
                self.spawn_task(|weak| watch_sessions(weak, t, fixed, channels, seed, wake)),
                self.spawn_task(|weak| read_this_host(weak, this_host)),
            ];
            // What is needed now, before any host's stream starts (see
            // `watch_sessions`): stored ended rows of the hosts whose ended
            // rows are wanted stay until those arrive.
            self.want_ended_rows();
        }
    }

    /// Sets this machine's tailnet host. A link waiting for a session on
    /// that host waits for it here instead (see
    /// [`crate::link::resolve`]).
    pub(super) fn set_this_host(&mut self, host: String) {
        self.list.this_host = Some(host);
        if let Some(p) = &self.pending_open
            && p.link
            && self.list.this_host.as_ref() == Some(&p.session.host)
        {
            let id = p.session.id.clone();
            self.pending_open = None;
            self.open_link(SessionRef::new("local", id), None);
        }
    }

    /// The rows of every host (see [`watch_sessions`]). `loaded`: every
    /// known host has reported (`$.deck.list_loaded`, which stays set once
    /// it is). `listed`: the hosts whose list arrived in this run, so
    /// their rows are no longer the store's (see
    /// [`SessionList::unconfirmed`]).
    pub(super) fn set_sessions(
        &mut self,
        rows: Vec<Arc<SessionInfo>>,
        loaded: bool,
        listed: &BTreeSet<String>,
    ) {
        let list = &mut self.list;
        let loaded = loaded || list.list_loaded;
        let confirmed: Vec<String> = list.unconfirmed.intersection(listed).cloned().collect();
        for h in &confirmed {
            list.unconfirmed.remove(h);
        }
        // Unchanged list (the usual case): nothing to publish. Rows shared
        // with the last list compare by pointer.
        if loaded == list.list_loaded && rows == list.sessions && confirmed.is_empty() {
            return;
        }
        if rows != list.sessions {
            list.listed = Arc::new(
                rows.iter()
                    .map(|s| SessionRef::new(s.host.clone(), s.id.clone()))
                    .collect(),
            );
            list.sessions = rows;
            list.list_rev += 1;
        }
        list.list_loaded = loaded;
        // What follows asks which lists are complete.
        list.listed_hosts = listed.clone();
        self.drop_ended_waiting();
        self.outbox_rows_changed();
        self.prune_sessions();
        // Entries kept from an earlier run go once their host's list says
        // whether their sessions still run.
        self.outbox_hosts_listed(&confirmed);
        self.outbox_held_rows_changed(None);
        // Hosts report separately: a session waiting for its row opens once
        // the row is there.
        if let Some(p) = &self.pending_open
            && self.list.is_listed(&p.session)
        {
            let p = self.pending_open.take().expect("pending");
            self.open_session(p.session);
        }
        if let Some(s) = self.pending_restore.take() {
            if self.list.is_listed(&s) {
                self.open_session(s);
            } else {
                self.pending_restore = Some(s);
            }
        }
        // Background connections waiting for their row connect.
        self.connect_listed();
        self.follow_rows(None);
        self.mark();
    }

    /// Whether the sessions that ended lately are needed: the filter shows
    /// them, or a client reads them ([`DataUses::ended_sessions`]).
    fn needs_recent(&self) -> bool {
        !self.list.filter.running_only || self.clients.values().any(|u| u.ended_sessions)
    }

    /// The ended rows something needs (the others go, see
    /// [`crate::watch::HostSessions::sweep`]): those the filter shows; the
    /// sessions shown, in a pane, connected or about to be, and those Back
    /// and Forward go to; those with work on its way, a dialog or a Stop
    /// that waits; those in a user section; and those a plugin shows
    /// although the filter does not.
    fn needed_rows(&self) -> NeededRows {
        let list = &self.list;
        let sessions = self
            .conns
            .keys()
            .chain(&self.shown)
            .chain(self.history.entries())
            .chain(self.connecting.keys())
            .chain(self.held.keys())
            .chain(self.pending_open.as_ref().map(|p| &p.session))
            .chain(&self.pending_restore)
            .chain(self.pending_stop.as_ref().map(|p| &p.session))
            .chain(self.outbox.entries.iter().map(|e| &e.session))
            .chain(self.waiting.keys())
            .chain(self.publishing.named())
            .chain(list.user_sections.iter().flat_map(|u| &u.sessions));
        let mut sessions: HashSet<SessionRef> = sessions.cloned().collect();
        if let Some(rules) = &list.rules {
            let passing: HashSet<*const SessionInfo> =
                list.passing().into_iter().map(std::ptr::from_ref).collect();
            sessions.extend(
                list.sessions
                    .iter()
                    .filter(|s| s.ended_status().is_some() && !passing.contains(&Arc::as_ptr(s)))
                    .filter(|s| rules.rule(s).is_some_and(|r| r.shown))
                    .map(|s| SessionRef::new(s.host.clone(), s.id.clone())),
            );
        }
        NeededRows {
            recent: self.needs_recent(),
            sessions,
        }
    }

    /// Asks the list watcher for the ended rows the engine needs (see
    /// [`watch_host`]): every host's while the filter shows ended
    /// sessions, and the host's of a session it has to know about (one
    /// opened from a stored row, one being opened or restored, one with
    /// outbox entries or kept dialogs) that has no row, or only a stored
    /// one that says it ended: such a session may have ended before the
    /// hosts' streams started, which report only the sessions that have
    /// not finished. Asked before a host's first snapshot, its stored
    /// ended rows stay until its ended rows arrive (see
    /// [`crate::watch::HostSessions::apply`]). Not for a session just
    /// started, whose row comes with the stream.
    pub(super) fn want_ended_rows(&mut self) {
        let recent = self.needs_recent();
        let list = &mut self.list;
        let Some(tx) = &list.want_tx else { return };
        if list.wanted_all && !recent {
            // Read again once they are needed again.
            let _ = tx.unbounded_send(WantEnded::None);
            list.wanted_all = false;
            list.wanted.clear();
        }
        let list = &self.list;
        let Some(tx) = &list.want_tx else { return };
        if list.wanted_all {
            return;
        }
        if recent {
            let _ = tx.unbounded_send(WantEnded::All);
            self.list.wanted_all = true;
            return;
        }
        let needs_ended = |s: &SessionRef| {
            !list.ended_hosts.contains(&s.host)
                && !list.wanted.contains(&s.host)
                && list.needs_ended_row(s)
                && !self.opened_live(s)
        };
        let mut hosts: BTreeSet<String> = BTreeSet::new();
        let sessions = self
            .conns
            .values()
            .filter(|o| o.unconfirmed)
            .map(|o| &o.session)
            .chain(self.connecting.keys())
            .chain(self.pending_open.as_ref().map(|p| &p.session))
            .chain(&self.pending_restore)
            .chain(self.outbox.entries.iter().map(|e| &e.session))
            .chain(self.waiting.keys());
        for s in sessions {
            if needs_ended(s) {
                hosts.insert(s.host.clone());
            }
        }
        for host in &hosts {
            let _ = tx.unbounded_send(WantEnded::Host(host.clone()));
        }
        self.list.wanted.extend(hosts);
    }

    /// Asks the list watcher for `host`'s ended rows (see
    /// [`Self::want_ended_rows`]), unless it was asked or they are in.
    pub(super) fn want_ended_of(&mut self, host: &str) {
        let list = &mut self.list;
        let Some(tx) = &list.want_tx else { return };
        if list.wanted_all || list.wanted.contains(host) || list.ended_hosts.contains(host) {
            return;
        }
        let _ = tx.unbounded_send(WantEnded::Host(host.to_owned()));
        list.wanted.insert(host.to_owned());
    }

    /// Whether this run's list of `host` may still leave out sessions
    /// that ended (before its stream started): its ended rows are wanted
    /// (or would be) and not in. A session such a list does not have may
    /// still be there: what is done about a missing row waits for them
    /// (see [`Self::ended_rows_arrived`]).
    pub(super) fn ended_rows_pending(&self, host: &str) -> bool {
        self.list.want_tx.is_some() && !self.list.ended_hosts.contains(host)
    }

    /// Hosts' ended rows arrived: a link waiting for a session of such a
    /// host whose list does not have it waits only `LINK_ROW_GRACE` more
    /// (see [`Engine::open_link`]); a connection whose row is still
    /// missing connects again read-only (see [`Engine::follow_row`]); outbox entries waiting for their
    /// sessions' rows go on.
    fn ended_rows_arrived(&mut self, hosts: &BTreeSet<String>) {
        if let Some(p) = &self.pending_open
            && p.link
            && hosts.contains(&p.session.host)
            && !self.list.is_listed(&p.session)
        {
            let p = self.pending_open.take().expect("pending");
            self.open_listed(p.session, true);
        }
        self.follow_rows(Some(hosts));
        // Background connections waiting for a row their host's ended rows
        // do not have either are looked up now.
        let waited: Vec<(SessionRef, u64)> = self
            .connecting
            .iter()
            .filter(|(s, _)| hosts.contains(&s.host))
            .map(|(s, seq)| (s.clone(), *seq))
            .collect();
        for (s, seq) in waited {
            self.connect_waited(&s, seq);
        }
        self.outbox_held_rows_changed(Some(hosts));
        // Their lists are complete now.
        self.prune_sessions();
    }

    fn set_hosts(&mut self, result: anyhow::Result<Vec<RemoteHost>>) {
        match result {
            Ok(hosts) => {
                self.list.offline_hosts = hosts
                    .iter()
                    .filter(|h| h.is_offline())
                    .map(|h| h.host.clone())
                    .collect();
                self.list.hosts = hosts.into_iter().map(|h| h.host).collect();
                self.list.hosts_read = true;
                self.list.hosts_error = None;
                self.hosts_untracked();
            }
            Err(e) => self.list.hosts_error = Some(format!("babysit hosts failed: {e:#}")),
        }
        self.mark();
    }

    /// The host set changed: what is kept of hosts the app no longer
    /// follows ([`SessionList::host_untracked`]) goes. Their outbox entries
    /// fail (see [`Engine::outbox_hosts_untracked`]), their stored rows no
    /// longer wait for a list that will not come
    /// ([`SessionList::unconfirmed`]), and when they were last followed is
    /// forgotten.
    fn hosts_untracked(&mut self) {
        let list = &self.list;
        let gone: BTreeSet<String> = list
            .unconfirmed
            .iter()
            .chain(list.host_seen.keys())
            .chain(list.labels_read.keys())
            .filter(|h| list.host_untracked(h))
            .cloned()
            .collect();
        for h in &gone {
            self.list.unconfirmed.remove(h);
            self.list.host_seen.remove(h);
            self.list.labels_read.remove(h);
        }
        self.outbox_hosts_untracked();
        self.prune_sessions();
    }

    /// Whether `session` is known not to be on its host: its host's list
    /// of this run is complete (its snapshot and its ended rows are in)
    /// and has no row of it, and either it had a row once (`had_row`: an
    /// outbox entry was queued while it had one, in this run or an earlier
    /// one) or it is not the open session opened without a stored row (one
    /// just started, whose row may still be on its way with the stream).
    /// The ended rows cover only the list's `--recent` window: a session
    /// that ended before it is not there either, and takes no input
    /// anyway.
    pub(super) fn absent_from_list(&self, session: &SessionRef, had_row: bool) -> bool {
        self.list.listed_hosts.contains(&session.host)
            && self.list.ended_hosts.contains(&session.host)
            && !self.list.is_listed(session)
            && (had_row || !self.opened_live(session))
    }

    /// Whether nothing will be sent to `session` again: its host is no
    /// longer followed, this run's row says it ended, or its host's
    /// complete list does not have it ([`Self::absent_from_list`]; the
    /// open session opened without a stored row is not gone while its row
    /// may be on its way).
    pub(super) fn session_gone(&self, session: &SessionRef) -> bool {
        self.list.host_untracked(&session.host)
            || self
                .list
                .live_row(session)
                .is_some_and(|r| r.ended_status().is_some())
            || self.absent_from_list(session, false)
    }

    /// Forgets what is kept of sessions that are gone
    /// ([`Self::session_gone`]): whether the app titled them, and (see
    /// [`Engine::outbox_prune`]) the outbox's state of them.
    pub(super) fn prune_sessions(&mut self) {
        let titled: Vec<SessionRef> = self
            .titled
            .iter()
            .filter(|s| self.session_gone(s))
            .cloned()
            .collect();
        for s in &titled {
            self.titled.remove(s);
        }
        self.outbox_prune();
    }

    /// Changes the filter and saves it when it changed.
    pub(super) fn change_filter(
        &mut self,
        f: impl FnOnce(&mut Filter) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut next = self.list.filter.clone();
        if let Err(e) = f(&mut next) {
            return self.fail(e);
        }
        if next == self.list.filter {
            return Ok(());
        }
        self.list.filter = next;
        self.save_state();
        Ok(())
    }

    /// Opens the session of the sidebar row before or after the open
    /// session's (the rows the filter shows, in the sidebar's order by
    /// host or by type, without those of closed sections). Nothing past
    /// either end; with no row of the open session, the first row going
    /// down and the last going up.
    pub(super) fn open_adjacent_session(&mut self, direction: Direction) {
        let list = &self.list;
        let shown = list.shown();
        let rows = sessions::sidebar_sessions(
            &shown,
            &list.section_rows(),
            &list.sidebar_hosts(),
            list.sections(),
        );
        if let Some(s) = sessions::adjacent(&rows, self.shown.as_ref(), direction) {
            self.open_session(s.clone());
        }
    }

    /// Opens or closes the sidebar section of `host`.
    pub(super) fn toggle_host(&mut self, host: String) {
        let collapsed = &mut self.list.collapsed_hosts;
        match collapsed.iter().position(|h| *h == host) {
            Some(i) => {
                collapsed.remove(i);
            }
            None => collapsed.push(host),
        }
        self.save_state();
    }

    /// Divides the sidebar by host, by type of session or by parent. Saved.
    pub(super) fn set_group_by(&mut self, group_by: GroupBy) {
        if self.list.group_by != group_by {
            self.list.group_by = group_by;
            self.save_state();
        }
    }

    /// Orders each sidebar section's rows newest first or by label.
    /// Saved.
    pub(super) fn set_sort_by(&mut self, sort_by: SortBy) {
        if self.list.sort_by != sort_by {
            self.list.sort_by = sort_by;
            self.save_state();
        }
    }

    /// Opens or closes the sidebar section of the type `group` (when
    /// grouped by type). Saved.
    pub(super) fn toggle_group(&mut self, group: &str) -> Result<(), String> {
        let own = self.list.rules.iter().flat_map(|r| &r.groups);
        if SessionGroup::parse(group).is_none() && !own.into_iter().any(|g| g.id == group) {
            return Err(format!(
                "toggle_group: `{group}` is not a group ({})",
                SessionGroup::NAMES
            ));
        }
        let collapsed = &mut self.list.collapsed_groups;
        match collapsed.iter().position(|g| g == group) {
            Some(i) => {
                collapsed.remove(i);
            }
            None => collapsed.push(group.to_owned()),
        }
        self.save_state();
        Ok(())
    }

    /// The index of user section `section`, or an error naming `action`.
    fn section_index(&self, action: &str, section: &str) -> Result<usize, String> {
        self.list
            .user_sections
            .iter()
            .position(|u| u.id == section)
            .ok_or_else(|| format!("{action}: no section `{section}`"))
    }

    /// Adds a user section named `name` below the others, with `session`
    /// moved into it when given (see [`Action::CreateSection`]). Saved.
    ///
    /// [`Action::CreateSection`]: super::Action::CreateSection
    pub(super) fn create_section(
        &mut self,
        name: &str,
        session: Option<SessionRef>,
    ) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return self.fail("create_section: the name is empty");
        }
        let sections = &mut self.list.user_sections;
        // One past the highest: a section deleted does not hand its id to
        // the next one while something may still name it.
        let next = sections
            .iter()
            .filter_map(|u| u.id.strip_prefix('s')?.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            + 1;
        let id = format!("s{next}");
        sections.push(UserSection {
            id: id.clone(),
            name: name.to_owned(),
            collapsed: false,
            sessions: Vec::new(),
        });
        match session {
            Some(s) => self.move_to_section(s, Some(&id)),
            None => {
                self.save_state();
                Ok(())
            }
        }
    }

    /// Renames user section `section` to `name` (see
    /// [`Action::RenameSection`]). Saved.
    ///
    /// [`Action::RenameSection`]: super::Action::RenameSection
    pub(super) fn rename_section(&mut self, section: &str, name: &str) -> Result<(), String> {
        let i = match self.section_index("rename_section", section) {
            Ok(i) => i,
            Err(e) => return self.fail(e),
        };
        let name = name.trim();
        if name.is_empty() {
            return self.fail("rename_section: the name is empty");
        }
        self.list.user_sections[i].name = name.to_owned();
        self.save_state();
        Ok(())
    }

    /// Removes user section `section`; its sessions go back to their own
    /// sections. Saved.
    pub(super) fn delete_section(&mut self, section: &str) -> Result<(), String> {
        let i = match self.section_index("delete_section", section) {
            Ok(i) => i,
            Err(e) => return self.fail(e),
        };
        self.list.user_sections.remove(i);
        // Its Rename sheet would rename nothing.
        if matches!(
            &self.app.sheet,
            Some(super::app::Sheet::Section { section: Some(s), .. }) if s == section
        ) {
            self.close_sheet(&["section"]);
        }
        self.save_state();
        Ok(())
    }

    /// Moves user section `section` to the place of section `to` (see
    /// [`Action::MoveSection`]). Saved when it moves.
    ///
    /// [`Action::MoveSection`]: super::Action::MoveSection
    pub(super) fn move_section(&mut self, section: &str, to: &str) -> Result<(), String> {
        let found = self
            .section_index("move_section", section)
            .and_then(|from| Ok((from, self.section_index("move_section", to)?)));
        let (from, to) = match found {
            Ok(f) => f,
            Err(e) => return self.fail(e),
        };
        if from != to {
            let moved = self.list.user_sections.remove(from);
            self.list.user_sections.insert(to, moved);
            self.save_state();
        }
        Ok(())
    }

    /// Opens or closes user section `section`. Saved.
    pub(super) fn toggle_section(&mut self, section: &str) -> Result<(), String> {
        let i = match self.section_index("toggle_section", section) {
            Ok(i) => i,
            Err(e) => return self.fail(e),
        };
        let u = &mut self.list.user_sections[i];
        u.collapsed = !u.collapsed;
        self.save_state();
        Ok(())
    }

    /// Moves `session` into user section `section`, out of the one it was
    /// in, or with none out of every section (see
    /// [`Action::MoveToSection`]). Saved when it changes.
    ///
    /// [`Action::MoveToSection`]: super::Action::MoveToSection
    pub(super) fn move_to_section(
        &mut self,
        session: SessionRef,
        section: Option<&str>,
    ) -> Result<(), String> {
        let to = match section.map(|s| self.section_index("move_to_section", s)) {
            None => None,
            Some(Ok(i)) => Some(i),
            Some(Err(e)) => return self.fail(e),
        };
        let sections = &mut self.list.user_sections;
        let from = sections.iter().position(|u| u.sessions.contains(&session));
        if from == to {
            return Ok(());
        }
        if let Some(i) = from {
            sections[i].sessions.retain(|s| *s != session);
        }
        if let Some(i) = to {
            sections[i].sessions.push(session);
        }
        self.save_state();
        Ok(())
    }

    /// Keeps collapsible `key` of `session`'s page open or closed (see
    /// [`Action::SetCollapsible`]).
    ///
    /// [`Action::SetCollapsible`]: super::Action::SetCollapsible
    pub(super) fn set_collapsible(&mut self, session: SessionRef, key: String, open: bool) {
        let kept = &mut self.list.collapsibles;
        kept.retain(|c| !(c.host == session.host && c.id == session.id && c.key == key));
        kept.push(crate::filter::SavedCollapsible {
            host: session.host,
            id: session.id,
            key,
            open,
        });
        let over = kept
            .len()
            .saturating_sub(crate::filter::SavedCollapsible::KEPT);
        kept.drain(..over);
        self.save_state();
    }

    /// Follows `host` besides the fixed hosts (see [`Action::AddHost`]),
    /// once it answers: its session list is read first, and a host that
    /// does not answer (a typo, Tailscale down, no babysit there) is not
    /// kept, as nothing in the app removes a host.
    ///
    /// [`Action::AddHost`]: super::Action::AddHost
    pub(super) fn add_host(&mut self, host: &str, reply: Reply) {
        let host = match normalize_host(host, &self.list.base_hosts) {
            Ok(h) => h,
            Err(e) => return self.fail_reply(reply, format!("add_host: {e}")),
        };
        if self.list.fixed_hosts().contains(&host) {
            return self.done(reply, Ok(json!({})));
        }
        let Some(transport) = self.transport.clone() else {
            return self.fail_reply(reply, "cannot add hosts here (no transport)");
        };
        if let Some(busy) = &self.busy {
            let text = format!("busy: {busy}");
            return self.fail_reply(reply, text);
        }
        self.busy = Some(format!("connecting to {host}…"));
        self.mark();
        self.spawn_task(|weak| async move {
            let r = transport.list(&host, SessionScope::ALL).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            e.busy = None;
            let result = match r {
                Ok(_) => {
                    if !e.list.fixed_hosts().contains(&host) {
                        e.list.configured_hosts.push(host);
                        e.fixed_hosts_changed();
                    }
                    Ok(json!({}))
                }
                Err(err) => e
                    .fail(format!("cannot reach {host}: {err:#}"))
                    .map(|()| json!({})),
            };
            e.mark();
            e.done(reply, result);
        })
        .detach();
    }

    /// Hides `host` (Hide While Offline): it is left out while its list is
    /// not followed (see [`SessionList::hides_host`]), until
    /// [`Self::show_host`]. Saved. `local` cannot be hidden.
    pub(super) fn hide_host(&mut self, host: String) -> Result<(), String> {
        let host = host.trim();
        if host.is_empty() {
            return self.fail("hide_host: no host");
        }
        if host == "local" {
            return self.fail("hide_host: This Mac cannot be hidden");
        }
        if !self.list.hidden_hosts.iter().any(|h| h == host) {
            self.list.hidden_hosts.push(host.to_owned());
            self.save_state();
        }
        Ok(())
    }

    /// Shows `host` again whether its list is followed or not (see
    /// [`Self::hide_host`]). Saved.
    pub(super) fn show_host(&mut self, host: &str) {
        let host = host.trim();
        let before = self.list.hidden_hosts.len();
        self.list.hidden_hosts.retain(|h| h != host);
        if self.list.hidden_hosts.len() != before {
            self.save_state();
        }
    }

    /// Shows or leaves out the rows of what the agent's interface does not
    /// display, in every transcript ([`crate::transcript::Item::quiet`]).
    /// Saved.
    pub(super) fn show_quiet_records(&mut self, shown: bool) {
        if self.list.quiet_shown != shown {
            self.list.quiet_shown = shown;
            self.save_state();
            self.mark();
        }
    }

    /// Saves the added hosts and tells the list watcher.
    fn fixed_hosts_changed(&mut self) {
        self.save_state();
        if let Some(tx) = &self.list.fixed_tx {
            let _ = tx.unbounded_send(self.list.fixed_hosts());
        }
        self.mark();
    }

    /// Sets `host`'s label on the host (`babysit host-label`); none (or an
    /// empty one) removes it. The reply comes once babysit answered, with
    /// the label shown from then on.
    pub(super) fn rename_host(&mut self, host: String, label: Option<String>, reply: Reply) {
        if host.trim().is_empty() {
            return self.fail_reply(reply, "rename_host: no host");
        }
        let Some(transport) = self.transport.clone() else {
            return self.fail_reply(reply, "cannot rename hosts here (no transport)");
        };
        let change = match label.map(|l| l.trim().to_owned()).filter(|l| !l.is_empty()) {
            Some(l) => LabelChange::Set(l),
            None => LabelChange::Clear,
        };
        // A read that is out now may be answered before the rename.
        self.list.next_label_generation(&host);
        self.spawn_task(|weak| async move {
            let r = transport.host_label(&host, change).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            // And one started while it was out, too.
            e.list.next_label_generation(&host);
            let result = match r {
                Ok(label) => {
                    e.list.host_labels.set(&host, label.as_deref());
                    e.list.labels_read.insert(host, now_secs());
                    Ok(json!({}))
                }
                Err(err) => e
                    .fail(format!(
                        "renaming {} failed (babysit 0.40.0 or newer is needed there): {err:#}",
                        sessions::host_name(&host)
                    ))
                    .map(|()| json!({})),
            };
            e.mark();
            e.done(reply, result);
        })
        .detach();
    }

    /// Asks each host whose list is followed for its label, once it is
    /// followed and again every [`LABEL_INTERVAL`] (a label set elsewhere
    /// shows within that). A host that cannot tell (an older babysit) has
    /// none; any other failure keeps what was read and is tried again then.
    pub(super) fn read_host_labels(&mut self, now: u64) {
        let Some(transport) = self.transport.clone() else {
            return;
        };
        let due: Vec<String> = self
            .list
            .connected_hosts
            .iter()
            .filter(|h| {
                self.list
                    .labels_read
                    .get(*h)
                    .is_none_or(|t| now.saturating_sub(*t) >= LABEL_INTERVAL.as_secs())
            })
            .cloned()
            .collect();
        for host in due {
            self.list.labels_read.insert(host.clone(), now);
            let generation = self.list.label_generation(&host);
            let transport = transport.clone();
            self.spawn_task(|weak| async move {
                let r = transport.host_label(&host, LabelChange::Read).await;
                let Some(e) = weak.upgrade() else { return };
                let mut e = e.borrow_mut();
                // A rename started or ended meanwhile: what this read
                // says may be older than the rename's label.
                if e.list.label_generation(&host) != generation {
                    return;
                }
                let label = match r {
                    Ok(label) => label,
                    Err(err) if crate::transport::is_usage_error(&err) => None,
                    Err(err) => {
                        eprintln!("babysit-app: reading the label of {host}: {err:#}");
                        return;
                    }
                };
                if e.list.host_labels.set(&host, label.as_deref()) {
                    e.mark();
                }
            })
            .detach();
        }
    }

    /// Saves the persisted state; a failure is shown as an error notice.
    pub(super) fn save_state(&mut self) {
        if let Err(text) = self.list.save() {
            self.notify(NoticeLevel::Error, text);
        }
    }
}

/// `host` as [`Engine::add_host`] takes it: trimmed and not empty. Where
/// the transport has no `local` host (`base`), babysit runs elsewhere
/// only: a tailnet host, `ts://<name>`, which a bare `<name>` means.
pub(super) fn normalize_host(host: &str, base: &[String]) -> Result<String, String> {
    let host = host.trim();
    if host.is_empty() {
        return Err("no host".to_owned());
    }
    if base.iter().any(|h| h == "local") {
        return Ok(host.to_owned());
    }
    let host = if host.contains("://") {
        host.to_owned()
    } else {
        format!("ts://{host}")
    };
    match host.strip_prefix("ts://") {
        Some(name)
            if !name.is_empty() && !name.contains(|c: char| c == '/' || c.is_whitespace()) =>
        {
            Ok(host)
        }
        _ => Err(format!("`{host}` is not a tailnet host (ts://<name>)")),
    }
}

/// Reads this machine's tailnet host from babysit, again every
/// [`HOSTS_INTERVAL`] until it has one: a `babysit serve` that is not on
/// the tailnet yet can join later. Once known, it is kept.
async fn read_this_host(weak: Weak<RefCell<Engine>>, transport: SharedTransport) {
    let mut told = false;
    loop {
        match transport.self_host().await {
            Ok(Some(host)) => {
                if let Some(e) = weak.upgrade() {
                    e.borrow_mut().set_this_host(host);
                }
                return;
            }
            Ok(None) => {}
            // Once: without a serve it fails every time.
            Err(e) if !std::mem::replace(&mut told, true) => {
                eprintln!("babysit-app: no tailnet host of this machine yet: {e:#}");
            }
            Err(_) => {}
        }
        if weak.strong_count() == 0 {
            return;
        }
        Timer::after(HOSTS_INTERVAL).await;
    }
}

/// Whose ended rows the engine needs (see [`Engine::want_ended_rows`]).
pub(super) enum WantEnded {
    /// Every host's, those that come later too.
    All,
    Host(String),
    /// No longer those of every host.
    None,
}

/// What [`watch_sessions`] reads besides the hosts' events: the fixed
/// hosts when they change, and whose ended rows are needed.
struct Channels {
    fixed: mpsc::UnboundedReceiver<Vec<String>>,
    want: mpsc::UnboundedReceiver<WantEnded>,
}

/// What [`watch_sessions`] waits for.
enum WatchMsg {
    /// `babysit hosts` answered, to a call made at the generation of the
    /// fixed hosts ([`Watch::generation`]) given.
    Hosts(u64, anyhow::Result<Vec<RemoteHost>>),
    /// The fixed hosts changed (see [`SessionList::fixed_hosts`]).
    Fixed(Vec<String>),
    Event(String, HostEvent),
    Want(WantEnded),
    /// Rows nothing needs may have to go (see [`Engine::needed_rows`]).
    Sweep,
}

/// The host set, its watchers and what they reported.
struct Watch {
    transport: SharedTransport,
    tx: mpsc::UnboundedSender<(String, HostEvent)>,
    /// Each host's watcher, and what tells it that its ended rows are
    /// needed.
    watchers: HashMap<String, (Task<()>, mpsc::UnboundedSender<bool>)>,
    /// Every host's ended rows are needed.
    want_all: bool,
    /// When an earlier watcher last followed each host (see
    /// [`ListSeed::seen`]): taken by the host's watcher when it starts.
    resume: BTreeMap<String, SystemTime>,
    state: HostSessions,
    /// The hosts followed whatever `babysit hosts` says.
    fixed: Vec<String>,
    /// The last answer of `babysit hosts`.
    reported: Option<Vec<String>>,
    /// The hosts its last answer reported offline.
    offline: BTreeSet<String>,
    /// The known hosts not followed because `babysit hosts` reports them
    /// offline (see [`Self::follow_only`]).
    parked: BTreeSet<String>,
    /// The fixed hosts and those of `babysit hosts`, once it has answered
    /// (only the fixed hosts while it has only failed).
    known: Option<Vec<String>>,
    /// The hosts known so far, for the next `babysit hosts` (see
    /// [`crate::transport::Transport::hosts`]).
    seeds: Rc<RefCell<Vec<String>>>,
    /// Counts changes of the fixed hosts: an answer to a call made before
    /// the last one is dropped (it may name a host just removed).
    generation: Rc<Cell<u64>>,
    /// Makes the hosts task call `babysit hosts` at once.
    kick: mpsc::UnboundedSender<()>,
    /// A `babysit hosts` result for `$.hosts` not given to the engine yet.
    hosts: Option<anyhow::Result<Vec<RemoteHost>>>,
    /// The last `babysit hosts` failed.
    hosts_failed: bool,
    /// Ends the watchers' pauses after a failure; notified when a host
    /// lists again, or `babysit hosts` answers again, after a failure.
    wake: Wake,
    changed: bool,
}

impl Watch {
    /// Follows `host`, unless it is followed already.
    fn watch(&mut self, ex: &LocalExecutor<'static>, host: &str) {
        if self.watchers.contains_key(host) {
            return;
        }
        let (t, tx, h) = (self.transport.clone(), self.tx.clone(), host.to_owned());
        let wake = self.wake.clone();
        let (want, want_rx) = mpsc::unbounded();
        if self.want_all {
            self.state.want_ended(host);
        }
        if self.state.wanted(host) {
            let _ = want.unbounded_send(true);
        }
        let last_seen = self.resume.remove(host);
        let task = ex.spawn(async move { watch_host(&t, h, tx, &wake, want_rx, last_seen).await });
        self.watchers.insert(host.to_owned(), (task, want));
    }

    /// `host`'s ended rows are needed (once it is followed, if it is not).
    fn want(&mut self, host: &str) {
        self.state.want_ended(host);
        if let Some((_, want)) = self.watchers.get(host) {
            let _ = want.unbounded_send(true);
        }
    }

    /// Applies `msg`. Returns true when it should be published at once: a
    /// host's first report, or a change of the host set (or of whether it
    /// can be read).
    fn apply(&mut self, ex: &LocalExecutor<'static>, msg: WatchMsg) -> bool {
        match msg {
            // The fixed hosts changed since; the call made since answers.
            WatchMsg::Hosts(generation, _) if generation != self.generation.get() => false,
            WatchMsg::Hosts(_, Ok(hosts)) => {
                let recovered = matches!(self.hosts, Some(Err(_)));
                // The network may work again.
                if std::mem::replace(&mut self.hosts_failed, false) {
                    self.wake.notify();
                }
                self.set_reported(&hosts);
                self.hosts = Some(Ok(hosts));
                self.set_known(ex) || recovered
            }
            WatchMsg::Hosts(_, Err(e)) => {
                // The last host set stays (at first only the fixed hosts).
                let first = self.known.is_none();
                if first {
                    self.set_known(ex);
                }
                self.hosts = Some(Err(e));
                self.hosts_failed = true;
                first
            }
            WatchMsg::Fixed(fixed) => {
                // A removed host may be in the last answer only because it
                // was asked (see `Transport::hosts`): the next call says.
                let removed = self.fixed.iter().any(|h| !fixed.contains(h));
                if let Some(r) = &mut self.reported {
                    r.retain(|h| fixed.contains(h) || !self.fixed.contains(h));
                }
                self.fixed = fixed;
                self.generation.set(self.generation.get() + 1);
                let _ = self.kick.unbounded_send(());
                if self.known.is_some() {
                    self.set_known(ex);
                } else {
                    let fixed = self.fixed.clone();
                    self.follow_only(ex, &fixed);
                }
                if removed || self.known.is_none() {
                    // Hosts found through a removed host are kept only if
                    // the remaining fixed hosts still report them.
                    self.seeds.replace(self.fixed.clone());
                }
                true
            }
            WatchMsg::Want(WantEnded::All) => {
                self.want_all = true;
                // Read for one session before, and gone since.
                for h in self.state.take_swept() {
                    if let Some((_, want)) = self.watchers.get(&h) {
                        let _ = want.unbounded_send(false);
                    }
                }
                let hosts: Vec<String> = self.watchers.keys().cloned().collect();
                for h in hosts {
                    self.want(&h);
                }
                false
            }
            WatchMsg::Want(WantEnded::None) => {
                self.want_all = false;
                self.state.unwant_ended();
                for (_, want) in self.watchers.values() {
                    let _ = want.unbounded_send(false);
                }
                false
            }
            WatchMsg::Sweep => false,
            WatchMsg::Want(WantEnded::Host(host)) => {
                self.want(&host);
                false
            }
            // Late events of a watcher that was removed.
            WatchMsg::Event(host, _) if !self.watchers.contains_key(&host) => false,
            WatchMsg::Event(host, ev) => {
                // A host's first report, and its ended rows (a session may
                // wait for them), are published at once.
                let first = !self.state.reported(&host) || matches!(ev, HostEvent::Ended(_));
                // A host lists again after its stream failed: the network
                // may work again.
                if matches!(ev, HostEvent::Snapshot { .. }) && self.state.is_down(&host) {
                    self.wake.notify();
                }
                self.changed |= self.state.apply(&host, ev);
                first
            }
        }
    }

    /// Takes an answer of `babysit hosts`: its hosts, and those it reports
    /// offline.
    fn set_reported(&mut self, hosts: &[RemoteHost]) {
        self.offline = hosts
            .iter()
            .filter(|h| h.is_offline())
            .map(|h| h.host.clone())
            .collect();
        self.reported = Some(hosts.iter().map(|h| h.host.clone()).collect());
    }

    /// Sets the known hosts: the fixed ones and those last reported.
    /// Returns whether they changed (or which of them are followed).
    fn set_known(&mut self, ex: &LocalExecutor<'static>) -> bool {
        let mut known = self.fixed.clone();
        for h in self.reported.iter().flatten() {
            if !known.contains(h) {
                known.push(h.clone());
            }
        }
        let gone = self.follow_only(ex, &known);
        let changed = self.known.as_ref() != Some(&known);
        self.seeds.replace(known.clone());
        self.known = Some(known);
        changed || gone
    }

    /// Follows exactly `hosts`, but those `babysit hosts` reports offline
    /// that are not fixed: such a host is never dialed (a node that was
    /// terminated never answers); it has no watcher, keeps its rows (as a
    /// host whose stream failed does) and fails at once with
    /// [`crate::watch::OFFLINE`]. Once it is reported online again (or
    /// not said to be offline), it is followed again: it is being
    /// connected until its new stream reports. Hosts that left the set
    /// take their watcher (and its events stream) and rows along. Returns
    /// whether any left, or which hosts are followed changed.
    fn follow_only(&mut self, ex: &LocalExecutor<'static>, hosts: &[String]) -> bool {
        let parked: BTreeSet<String> = hosts
            .iter()
            .filter(|h| self.offline.contains(*h) && !self.fixed.contains(h))
            .cloned()
            .collect();
        let gone: BTreeSet<String> = self
            .watchers
            .keys()
            .chain(&self.parked)
            .filter(|h| !hosts.contains(h))
            .cloned()
            .collect();
        for h in &gone {
            self.watchers.remove(h);
            self.changed |= self.state.remove_host(h);
        }
        for h in &parked {
            self.watchers.remove(h);
            self.state.set_offline(h);
        }
        for h in self.parked.difference(&parked) {
            if !gone.contains(h) {
                self.state.clear_offline(h);
            }
        }
        for h in hosts {
            if !parked.contains(h) {
                self.watch(ex, h);
            }
        }
        let moved = parked != self.parked;
        self.parked = parked;
        !gone.is_empty() || moved
    }

    /// Every known host has reported (its snapshot, or an error).
    fn loaded(&self) -> bool {
        self.known
            .as_ref()
            .is_some_and(|k| k.iter().all(|h| self.state.reported(h)))
    }
}

/// Keeps the session list current: the one owner of the host set. It
/// follows the fixed hosts (`fixed`, then what `fixed_rx` tells) from the
/// start, reads `babysit hosts` ([`HOSTS_INTERVAL`] after each answer,
/// [`POLL_INTERVAL`] after each failed call or sooner when `wake` is
/// notified, at once when the fixed hosts change) and keeps one watcher
/// per host ([`watch_host`], with `wake`: `babysit events`, or
/// polling where a host has none), adding and removing watchers, rows and
/// `$.hosts` as hosts come and go. A host's first report and host set
/// changes are published at once; later changes are gathered for
/// [`LIST_COALESCE`]. The list is loaded once every known host has
/// reported. It notifies `wake` when a host lists again, or `babysit
/// hosts` answers again, after a failure.
///
/// A host `babysit hosts` reports offline that is not fixed is not
/// followed while it does (see [`Watch::follow_only`]).
///
/// It starts from `seed` (what the store kept): the stored rows show until
/// each host's snapshot replaces them, and the hosts of the stored
/// `babysit hosts` answer are followed at once (those it reported offline
/// fail at once instead), until `babysit hosts` answers.
async fn watch_sessions(
    weak: Weak<RefCell<Engine>>,
    transport: SharedTransport,
    fixed: Vec<String>,
    channels: Channels,
    seed: ListSeed,
    wake: Wake,
) {
    let Channels {
        fixed: fixed_rx,
        want: mut want_rx,
    } = channels;
    let ListSeed {
        hosts: stored_hosts,
        rows: stored_rows,
        ended: seed_ended,
        seen: resume,
    } = seed;
    let (tx, rx) = mpsc::unbounded::<(String, HostEvent)>();
    let (hosts_tx, hosts_rx) = mpsc::unbounded::<(u64, anyhow::Result<Vec<RemoteHost>>)>();
    let (kick, mut kicked) = mpsc::unbounded::<()>();
    let seeds = Rc::new(RefCell::new(fixed.clone()));
    let generation = Rc::new(Cell::new(0));
    let mut w = Watch {
        transport: transport.clone(),
        tx,
        watchers: HashMap::new(),
        want_all: false,
        resume,
        state: HostSessions::with_stored(stored_rows, seed_ended),
        fixed: fixed.clone(),
        reported: None,
        offline: BTreeSet::new(),
        parked: BTreeSet::new(),
        known: None,
        seeds: seeds.clone(),
        generation: generation.clone(),
        kick,
        hosts: None,
        hosts_failed: false,
        wake: wake.clone(),
        changed: false,
    };
    let ex = match weak.upgrade() {
        Some(e) => e.borrow().ex.clone(),
        None => return,
    };
    // What the engine needed when it started the watcher, before any
    // host's stream starts.
    while let Ok(want) = want_rx.try_recv() {
        w.apply(&ex, WatchMsg::Want(want));
    }
    for h in &fixed {
        w.watch(&ex, h);
    }
    // The hosts `babysit hosts` named last time are followed at once,
    // but those it reported offline, which fail at once.
    let mut loaded = false;
    if let Some(hosts) = stored_hosts {
        w.set_reported(&hosts);
        w.set_known(&ex);
        if !w.parked.is_empty()
            && let Some(e) = weak.upgrade()
        {
            publish(&mut w, &mut e.borrow_mut(), &mut loaded);
        }
    }
    // A slow `hosts` call does not hold up the host events.
    let _hosts = ex.spawn(async move {
        loop {
            // Kicks so far are answered by this call.
            while let Some(Some(())) = kicked.next().now_or_never() {}
            let at = generation.get();
            let known = seeds.borrow().clone();
            let r = transport.hosts(&known).await;
            let ok = r.is_ok();
            if hosts_tx.unbounded_send((at, r)).is_err() {
                return;
            }
            // After a failure, the wake cuts the pause short.
            let timer = if ok {
                Either::Left(FutureExt::map(Timer::after(HOSTS_INTERVAL), drop))
            } else {
                Either::Right(FutureExt::map(wake.sleep(POLL_INTERVAL), drop))
            };
            futures::pin_mut!(timer);
            if let Either::Right((None, _)) = select(timer, kicked.next()).await {
                return;
            }
        }
    });
    drop(ex);
    let mut msgs = futures::stream::select(
        rx.map(|(host, ev)| WatchMsg::Event(host, ev)),
        futures::stream::select(
            hosts_rx.map(|(at, r)| WatchMsg::Hosts(at, r)),
            futures::stream::select(
                futures::stream::select(fixed_rx.map(WatchMsg::Fixed), want_rx.map(WatchMsg::Want)),
                futures::StreamExt::map(Timer::interval(ENDED_GRACE / 2), |_| WatchMsg::Sweep),
            ),
        ),
    );
    loop {
        let Some(msg) = msgs.next().await else { return };
        let Some(ex) = weak.upgrade().map(|e| e.borrow().ex.clone()) else {
            return;
        };
        if !w.apply(&ex, msg) {
            // Gather later changes, unless a host reports first meanwhile.
            let timer = Timer::after(LIST_COALESCE);
            futures::pin_mut!(timer);
            loop {
                match select(timer.as_mut(), msgs.next()).await {
                    Either::Left(_) => break,
                    Either::Right((None, _)) => return,
                    Either::Right((Some(msg), _)) => {
                        if w.apply(&ex, msg) {
                            break;
                        }
                    }
                }
            }
        }
        // What else has arrived.
        while let Some(Some(msg)) = msgs.next().now_or_never() {
            w.apply(&ex, msg);
        }
        drop(ex);
        let Some(e) = weak.upgrade() else { return };
        publish(&mut w, &mut e.borrow_mut(), &mut loaded);
    }
}

/// Gives the engine what the watcher has: the `babysit hosts` answer not
/// given yet, the hosts' errors and states, and the rows when they
/// changed (or the list is loaded now; `loaded`: whether it was).
fn publish(w: &mut Watch, e: &mut Engine, loaded: &mut bool) {
    w.changed |= w
        .state
        .sweep(&e.needed_rows(), Instant::now(), SystemTime::now());
    let state = &w.state;
    let error = (!state.errors.is_empty()).then(|| {
        state
            .errors
            .iter()
            .map(|(h, e)| format!("{}: {e}", sessions::host_name(h)))
            .collect::<Vec<_>>()
            .join("; ")
    });
    if let Some(r) = w.hosts.take() {
        e.set_hosts(r);
    }
    if error != e.list.list_error || state.errors != e.list.host_errors {
        e.list.list_error = error;
        e.list.host_errors = state.errors.clone();
        e.mark();
    }
    // Whether the list is followed now (`$.deck.list_stale_text`).
    let up = state.any_connected();
    let now = now_secs();
    if up {
        e.list.seen.confirmed(now);
    }
    let list = &mut e.list;
    let connected: BTreeSet<String> = state.connected_hosts().cloned().collect();
    if connected != list.connected_hosts {
        // `$.deck.ended_loading` follows them.
        list.connected_hosts = connected;
        e.mark();
    }
    let list = &mut e.list;
    for h in &list.connected_hosts {
        list.host_seen.insert(h.clone(), now);
    }
    e.read_host_labels(now);
    if up != e.list.up {
        e.list.up = up;
        e.mark();
    }
    e.list.healthy_hosts = w
        .known
        .iter()
        .flatten()
        .filter(|h| state.reported(h) && !state.is_down(h))
        .cloned()
        .collect();
    let now_loaded = w.loaded();
    let listed: BTreeSet<String> = state.listed_hosts().cloned().collect();
    if std::mem::take(&mut w.changed) || now_loaded != *loaded {
        e.set_sessions(state.rows(), now_loaded, &listed);
    }
    e.list.listed_hosts = listed;
    *loaded = now_loaded;
    let ended: BTreeSet<String> = state.ended_hosts().cloned().collect();
    if ended != e.list.ended_hosts {
        let arrived = ended.difference(&e.list.ended_hosts).cloned().collect();
        e.list.ended_hosts = ended;
        e.ended_rows_arrived(&arrived);
        e.mark();
    }
}

/// The user sections of a saved state, made sound whatever the file
/// says: one per id, each with a name, and a session in the first that
/// lists it only (a session is in one section at most).
fn loaded_sections(saved: Vec<crate::filter::SavedSection>) -> Vec<UserSection> {
    let mut seen_ids = BTreeSet::new();
    let mut seen_sessions = BTreeSet::new();
    saved
        .into_iter()
        .filter(|s| !s.name.trim().is_empty() && seen_ids.insert(s.id.clone()))
        .map(|s| UserSection {
            id: s.id,
            name: s.name.trim().to_owned(),
            collapsed: s.collapsed,
            sessions: s
                .sessions
                .into_iter()
                .map(|s| SessionRef::new(s.host, s.id))
                .filter(|r| seen_sessions.insert((r.host.clone(), r.id.clone())))
                .collect(),
        })
        .collect()
}

#[cfg(test)]
mod loaded_sections_tests {
    use super::*;
    use crate::filter::{SavedSection, SavedSession};

    #[test]
    fn saved_sections_are_made_sound() {
        let session = |id: &str| SavedSession {
            host: "local".into(),
            id: id.into(),
        };
        let section = |id: &str, name: &str, sessions: Vec<SavedSession>| SavedSection {
            id: id.into(),
            name: name.into(),
            collapsed: false,
            sessions,
        };
        let loaded = loaded_sections(vec![
            section("s1", "A", vec![session("x"), session("x"), session("y")]),
            section("s1", "Again", vec![session("z")]),
            section("s2", " ", vec![session("z")]),
            section("s3", "B", vec![session("y"), session("z")]),
        ]);
        let got: Vec<(&str, &str, Vec<&str>)> = loaded
            .iter()
            .map(|u| {
                (
                    u.id.as_str(),
                    u.name.as_str(),
                    u.sessions.iter().map(|s| s.id.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(got, [("s1", "A", vec!["x", "y"]), ("s3", "B", vec!["z"])]);
    }
}
