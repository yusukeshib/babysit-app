//! The session list kept current with `babysit events` (one stream per
//! host) instead of polling `babysit list --all-hosts` (5 MB every 5 s for
//! about 5,000 sessions).
//!
//! `babysit events` prints `hello`, a `snapshot` of the host's sessions,
//! then `changed` (a whole session row) and `removed` (an id) as the
//! registry changes. [`HostSessions`] applies those lines; [`watch_host`]
//! follows one host and reconnects when its stream ends.
//!
//! A stream starts with the sessions that have not finished only (a
//! window of [`RUNNING_WINDOW`]: on the measured hosts 23 of 5,067 rows),
//! and each `cmd` cut to [`CMD_MAX`] bytes (whole scripts otherwise, up to
//! 22 KB a row). Sessions it reported stay reported as they end. A stream
//! that reconnects asks for what changed since the last one last
//! delivered, so sessions that ended meanwhile come with its snapshot. The
//! ended sessions the list shows (those of [`SessionScope::RECENT`]) are
//! read once per host with `babysit list`, only when the engine needs them
//! ([`HostEvent::Ended`]). A babysit older than 0.32.0 rejects `--cmd-max`
//! and is asked without it; one older than 0.28.0 rejects `--recent` and is
//! asked for every session instead. A host whose babysit rejects the
//! `events` command line even so (an older babysit) has its list polled
//! instead, and `events` tried again from time to time.
//!
//! The pauses before a host is tried again after a failure end early when
//! the engine's [`Wake`] says the network may work again; the polls of a
//! host that answers keep their interval. A host whose stream worked and
//! then ended reconnects quietly ([`RECONNECTING`] after
//! [`RECONNECT_GRACE`]) until its reconnects keep failing
//! ([`RECONNECT_FAILURES`], [`RECONNECT_LIMIT`]): then the list shows why.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use futures::AsyncReadExt as _;
use futures::FutureExt as _;
use futures::StreamExt as _;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender};
use serde_json::Value;

use crate::framing::Framer;
use crate::transport::{
    SessionInfo, SessionRef, SessionScope, Transport, is_unsupported, is_usage_error,
};
use crate::wake::Wake;

/// How many bytes of each `cmd` element the list asks for (`--cmd-max`,
/// babysit 0.32.0): enough for the line the sidebar shows and to tell a
/// session's kind by the program it runs.
pub const CMD_MAX: usize = 512;
/// The window of a host's first stream: the sessions that have not
/// finished, and those that changed within it.
const RUNNING_WINDOW: Duration = Duration::from_secs(1);
/// Added to the time since a host's last stream last delivered, for the
/// window of the stream that follows it: the time the new stream takes to
/// connect (a tailnet connection alone may take 10 s, ssh longer) and
/// babysit's scan interval. A stream whose snapshot takes longer than that
/// (less a second) to arrive may leave out sessions that ended meanwhile:
/// the host's ended rows are read again (see [`load_ended`]).
const RECONNECT_MARGIN: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(60)
};

/// How often a host without `babysit events` has its list polled. (Short in
/// tests.)
pub const LIST_POLL_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    crate::sessions::POLL_INTERVAL
};
/// The first pause before a host's stream (or poll) is tried again.
const RETRY: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(3)
};
/// The longest pause before a host's stream (or poll) is tried again:
/// short, so a host is tried again within the half minute a train stands
/// in a station (and at once when the [`Wake`] says the network is back).
const MAX_RETRY: Duration = Duration::from_secs(10);
/// How long a host whose stream worked in this run may stay down, while
/// it reconnects, before the list says so (a routine end: babysit
/// upgraded, `babysit serve` restarted, a network blip). (Short in tests.)
pub const RECONNECT_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(600)
} else {
    Duration::from_secs(15)
};
/// What the list says of such a host after [`RECONNECT_GRACE`].
pub const RECONNECTING: &str = "reconnecting\u{2026}";
/// How many reconnects in a row of a host whose stream worked in this run
/// may fail (end before `hello`) before the list shows why, in place of
/// [`RECONNECTING`]; it is still tried again.
const RECONNECT_FAILURES: u32 = 5;
/// How long such a host may stay down before the list shows why at its
/// next failed reconnect (whichever of this and [`RECONNECT_FAILURES`]
/// comes first). (Short in tests.)
const RECONNECT_LIMIT: Duration = if cfg!(test) {
    Duration::from_secs(3)
} else {
    Duration::from_secs(60)
};
/// What the list says of a host that is not followed because `babysit
/// hosts` reports it offline (see [`HostSessions::set_offline`]).
pub const OFFLINE: &str = "offline";
/// The longest pause before a host's ended rows are read again after a
/// failure: their list is large (it may be what times out), and the wake
/// still cuts the pause short.
const ENDED_MAX_RETRY: Duration = Duration::from_secs(60);
/// How long a host without `babysit events` is polled before `events` is
/// tried again (its babysit may have been upgraded). (Short in tests.)
const EVENTS_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(60)
};

/// How long the row of a session that ended stays when nothing needs it:
/// whoever follows the list (notifications, plugins) sees it end before it
/// goes.
pub const ENDED_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(60)
};

/// The ended rows somebody needs (see [`HostSessions::sweep`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NeededRows {
    /// Every session that ended in the list's window
    /// ([`SessionScope::RECENT_WINDOW`]): the list shows them.
    pub recent: bool,
    /// These, whenever they ended.
    pub sessions: HashSet<SessionRef>,
}

/// What a host's event stream said.
#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    /// The sessions of the host in the stream's (or poll's) scope: they
    /// replace what the stream reported. `ended`: the scope holds the
    /// ended sessions the list shows ([`SessionScope::has_ended`]);
    /// otherwise only those that have not finished or changed lately, and
    /// the others come with [`HostEvent::Ended`].
    Snapshot {
        rows: Vec<SessionInfo>,
        ended: bool,
    },
    Changed(Box<SessionInfo>),
    Removed(String),
    /// The host's sessions of [`SessionScope::RECENT`] (`babysit list`),
    /// read when the engine needs its ended ones.
    Ended(Vec<SessionInfo>),
    /// The stream ended or could not start; the last rows are kept.
    Disconnected(String),
    /// The stream of a host whose stream worked in this run ended: it
    /// reconnects. The list is not followed meanwhile, but no error shows
    /// (a [`HostEvent::Disconnected`] with [`RECONNECTING`] follows after
    /// [`RECONNECT_GRACE`] if it is still down, and one with the reason
    /// once its reconnects keep failing, see [`RECONNECT_FAILURES`]).
    Reconnecting,
    /// The stream's first line: the host has `babysit events`.
    Hello,
}

/// Parses one `babysit events` line of `host`. Lines that change nothing
/// (`synced`, unknown types) give `None`.
pub fn parse_event(host: &str, line: &[u8]) -> Option<HostEvent> {
    let mut v: Value = serde_json::from_slice(line).ok()?;
    // Indexing sets `host` on an object only: on any other value it would
    // panic.
    let row = |mut r: Value| {
        let fields = r.as_object_mut()?;
        fields.insert("host".to_owned(), Value::String(host.to_owned()));
        SessionInfo::from_value(r).ok()
    };
    // Rows are taken out of the parsed line, not copied.
    match v.get("type").and_then(Value::as_str)? {
        "snapshot" => match v.get_mut("sessions")?.take() {
            Value::Array(rows) => Some(HostEvent::Snapshot {
                rows: rows.into_iter().filter_map(row).collect(),
                ended: true,
            }),
            _ => None,
        },
        "changed" => row(v.get_mut("session")?.take()).map(|s| HostEvent::Changed(Box::new(s))),
        "removed" => Some(HostEvent::Removed(v.get("id")?.as_str()?.to_owned())),
        "hello" => Some(HostEvent::Hello),
        "error" => Some(HostEvent::Disconnected(
            v.get("message")
                .and_then(Value::as_str)
                .unwrap_or("error")
                .to_owned(),
        )),
        _ => None,
    }
}

/// Every host's sessions, by host and id. Rows are shared with the engine's
/// list ([`Self::rows`]), not copied.
///
/// A host's rows are those its stream reported and, apart, its ended rows
/// (read with `babysit list` when needed, or left out of a later snapshot
/// of the stream once ended); a row the stream reported wins over its
/// ended copy.
#[derive(Debug, Clone, Default)]
pub struct HostSessions {
    hosts: BTreeMap<String, BTreeMap<String, Arc<SessionInfo>>>,
    /// Ended rows by host that the stream does not report.
    ended: BTreeMap<String, BTreeMap<String, Arc<SessionInfo>>>,
    /// Hosts whose ended rows are in: their list arrived
    /// ([`HostEvent::Ended`]), or their stream reports them itself.
    has_ended: BTreeSet<String>,
    /// Hosts whose ended rows the engine needs (see [`Self::want_ended`]).
    wanted: BTreeSet<String>,
    /// Hosts whose stream is down, with why.
    pub errors: BTreeMap<String, String>,
    /// Hosts reconnecting after their stream worked in this run (see
    /// [`HostEvent::Reconnecting`]): not followed, no error shown.
    reconnecting: BTreeSet<String>,
    /// Hosts whose rows were kept from an earlier run (the app's store)
    /// and have not been replaced by a snapshot of this one: shown, but
    /// not reported (see [`Self::with_stored`]).
    stored: BTreeSet<String>,
    /// Hosts whose stream (or poll) reports their ended rows itself.
    reports_ended: BTreeSet<String>,
    /// When each ended row that nothing needed was first seen so, by host
    /// and id.
    unneeded: HashMap<(String, String), Instant>,
    /// Hosts whose ended rows are no longer all in, as some went.
    swept: BTreeSet<String>,
}

impl HostSessions {
    /// Starts with the rows `stored` keeps from an earlier run, by host:
    /// they show until the host's first snapshot replaces them, and do not
    /// count as the host's report ([`Self::reported`]) or as a followed
    /// list ([`Self::any_connected`]). `ended`: ended rows of this run, by
    /// host (those of a list watcher started again): kept apart as ended
    /// rows the stream does not report, until the host's ended rows arrive
    /// again (rows that have not ended are left out).
    pub fn with_stored(
        stored: BTreeMap<String, Vec<Arc<SessionInfo>>>,
        ended: BTreeMap<String, Vec<Arc<SessionInfo>>>,
    ) -> Self {
        let mut out = Self::default();
        for (host, rows) in stored {
            out.stored.insert(host.clone());
            let rows = rows.into_iter().map(|r| (r.id.clone(), r)).collect();
            out.hosts.insert(host, rows);
        }
        for (host, rows) in ended {
            let rows: BTreeMap<String, Arc<SessionInfo>> = rows
                .into_iter()
                .filter(|r| r.ended_status().is_some())
                .map(|r| (r.id.clone(), r))
                .collect();
            if !rows.is_empty() {
                out.ended.insert(host, rows);
            }
        }
        out
    }

    /// The engine needs `host`'s ended rows: stored ended rows its first
    /// snapshot leaves out stay until they arrive (see [`Self::apply`]).
    pub fn want_ended(&mut self, host: &str) {
        self.wanted.insert(host.to_owned());
    }

    /// The engine no longer needs the ended rows of every host: they are
    /// read again when it does. Those a host reports itself stay in.
    pub fn unwant_ended(&mut self) {
        self.wanted.clear();
        let reports = &self.reports_ended;
        self.has_ended.retain(|h| reports.contains(h));
    }

    /// The hosts whose ended rows went since the last call: they have to be
    /// read again to be all in.
    pub fn take_swept(&mut self) -> BTreeSet<String> {
        let swept = std::mem::take(&mut self.swept);
        self.has_ended.retain(|h| !swept.contains(h));
        swept
    }

    /// Drops the ended rows that nothing needs, as they are absent after a
    /// restart, and returns whether any went. With `needed.recent` those
    /// that ended in the list's window stay, else those seen ended for less
    /// than [`ENDED_GRACE`]; the sessions of `needed` stay, and the
    /// ancestors of every row that stays (the list nests rows in them).
    /// Stored rows are their host's first snapshot's to replace, and what a
    /// host reports itself is replaced by its next report.
    pub fn sweep(&mut self, needed: &NeededRows, now: Instant, clock: SystemTime) -> bool {
        let window = SessionScope::RECENT_WINDOW;
        let unix = |t: SystemTime| t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        let oldest = unix(clock).saturating_sub(window).as_secs();
        let mut parents: HashSet<String> = HashSet::new();
        let mut drop: Vec<Arc<SessionInfo>> = Vec::new();
        let mut unneeded = HashMap::new();
        let hosts = self.hosts.iter().chain(&self.ended);
        for (host, rows) in hosts {
            let swept = !self.stored.contains(host) && !self.reports_ended.contains(host);
            for row in rows.values() {
                let mut stays = !swept || row.ended_status().is_none();
                if !stays {
                    let changed = row.raw["last_change"].as_str().and_then(unix_secs);
                    stays = match changed {
                        Some(at) if needed.recent => at >= oldest,
                        _ => false,
                    } || needed
                        .sessions
                        .contains(&SessionRef::new(host.clone(), row.id.clone()));
                }
                if !stays {
                    let key = (host.clone(), row.id.clone());
                    let since = self.unneeded.get(&key).copied().unwrap_or(now);
                    unneeded.insert(key, since);
                    let old = match (needed.recent, row.raw["last_change"].is_string()) {
                        // It says when it ended, and that is long ago.
                        (true, true) => ENDED_GRACE,
                        (true, false) => window,
                        (false, _) => ENDED_GRACE,
                    };
                    stays = now.duration_since(since) < old;
                }
                if stays {
                    parents.extend(row.parent.clone());
                } else {
                    drop.push(row.clone());
                }
            }
        }
        self.unneeded = unneeded;
        loop {
            let before = drop.len();
            drop.retain(|row| {
                let stays = parents.contains(&row.id);
                if stays {
                    parents.extend(row.parent.clone());
                }
                !stays
            });
            if drop.len() == before {
                break;
            }
        }
        for row in &drop {
            for rows in [&mut self.hosts, &mut self.ended] {
                if let Some(rows) = rows.get_mut(&row.host) {
                    rows.remove(&row.id);
                }
            }
            self.unneeded.remove(&(row.host.clone(), row.id.clone()));
            self.swept.insert(row.host.clone());
        }
        !drop.is_empty()
    }

    /// Whether `host`'s ended rows are wanted (see [`Self::want_ended`]).
    pub fn wanted(&self, host: &str) -> bool {
        self.wanted.contains(host)
    }

    /// Whether `host`'s ended rows are in: their list arrived
    /// ([`HostEvent::Ended`]), or its stream (or poll) reports them.
    pub fn has_ended(&self, host: &str) -> bool {
        self.has_ended.contains(host)
    }

    /// The hosts whose ended rows are in.
    pub fn ended_hosts(&self) -> impl Iterator<Item = &String> {
        self.has_ended.iter()
    }

    /// Applies an event of `host`; returns whether the rows changed.
    ///
    /// A snapshot without the ended rows leaves out the sessions that
    /// ended before its window: those the stream reported ended are kept
    /// apart as ended rows (unless the host's list of them has them), and
    /// those it reported running were removed (the window of a stream that
    /// reconnects covers the time since the last one delivered). Stored
    /// rows (an earlier run's) it leaves out go, except ended ones of a
    /// host whose ended rows are wanted and not in yet: they stay until
    /// those arrive. Only ended rows stay apart: one that has not ended is
    /// the stream's to report.
    ///
    /// The ended rows of a host ([`HostEvent::Ended`]) are taken only for
    /// sessions that ended: a session that runs is the stream's to report
    /// (one its snapshot has not reported yet, or that a stream that is
    /// down did not, would otherwise show as running for good).
    pub fn apply(&mut self, host: &str, event: HostEvent) -> bool {
        match event {
            HostEvent::Snapshot { rows, ended } => {
                self.errors.remove(host);
                self.reconnecting.remove(host);
                // Stored rows become this run's: a change, even when equal.
                let was_stored = self.stored.remove(host);
                let first = was_stored || !self.hosts.contains_key(host);
                let old = self.hosts.remove(host).unwrap_or_default();
                let mut changed = first;
                // Unchanged rows keep their shared copy.
                let new: BTreeMap<String, Arc<SessionInfo>> = rows
                    .into_iter()
                    .map(|s| {
                        let row = match old.get(&s.id) {
                            Some(o) if **o == s => o.clone(),
                            _ => {
                                changed = true;
                                Arc::new(s)
                            }
                        };
                        (row.id.clone(), row)
                    })
                    .collect();
                changed |= new.len() != old.len();
                if ended {
                    self.has_ended.insert(host.to_owned());
                    self.reports_ended.insert(host.to_owned());
                    changed |= self.ended.remove(host).is_some_and(|e| !e.is_empty());
                } else {
                    self.reports_ended.remove(host);
                    let keep_stored = self.wanted.contains(host) && !self.has_ended.contains(host);
                    let aside = self.ended.entry(host.to_owned()).or_default();
                    for id in new.keys() {
                        changed |= aside.remove(id).is_some();
                    }
                    let before = aside.len();
                    aside.retain(|_, r| r.ended_status().is_some());
                    changed |= aside.len() != before;
                    for (id, row) in old {
                        if new.contains_key(&id) {
                            continue;
                        }
                        let row_ended = row.ended_status().is_some();
                        if was_stored {
                            if row_ended && keep_stored {
                                aside.entry(id).or_insert(row);
                            }
                        } else if row_ended {
                            aside.insert(id, row);
                        } else {
                            aside.remove(&id);
                        }
                    }
                }
                self.hosts.insert(host.to_owned(), new);
                changed
            }
            HostEvent::Changed(s) => {
                let aside = self
                    .ended
                    .get_mut(host)
                    .is_some_and(|e| e.remove(&s.id).is_some());
                let rows = self.hosts.entry(host.to_owned()).or_default();
                if !aside && rows.get(&s.id).is_some_and(|o| **o == *s) {
                    return false;
                }
                rows.insert(s.id.clone(), Arc::new(*s));
                true
            }
            HostEvent::Removed(id) => {
                let aside = self
                    .ended
                    .get_mut(host)
                    .is_some_and(|e| e.remove(&id).is_some());
                let reported = self
                    .hosts
                    .get_mut(host)
                    .is_some_and(|r| r.remove(&id).is_some());
                aside || reported
            }
            HostEvent::Ended(rows) => {
                self.has_ended.insert(host.to_owned());
                // The stream's rows are newer; stored ones are not.
                let stream = self.hosts.get(host).filter(|_| !self.stored.contains(host));
                let old = self.ended.remove(host).unwrap_or_default();
                let mut changed = false;
                let new: BTreeMap<String, Arc<SessionInfo>> = rows
                    .into_iter()
                    .filter(|s| s.ended_status().is_some())
                    .filter(|s| !stream.is_some_and(|r| r.contains_key(&s.id)))
                    .map(|s| {
                        let row = match old.get(&s.id) {
                            Some(o) if **o == s => o.clone(),
                            _ => {
                                changed = true;
                                Arc::new(s)
                            }
                        };
                        (row.id.clone(), row)
                    })
                    .collect();
                changed |= new.len() != old.len();
                self.ended.insert(host.to_owned(), new);
                changed
            }
            HostEvent::Disconnected(why) => {
                self.errors.insert(host.to_owned(), why);
                false
            }
            HostEvent::Reconnecting => {
                self.reconnecting.insert(host.to_owned());
                false
            }
            HostEvent::Hello => false,
        }
    }

    /// Whether `host`'s list is not followed now: its stream failed, or
    /// it reconnects.
    pub fn is_down(&self, host: &str) -> bool {
        self.errors.contains_key(host) || self.reconnecting.contains(host)
    }

    /// `host` is not followed because `babysit hosts` reports it offline:
    /// it fails at once with [`OFFLINE`] (so it counts as reported and
    /// down); its rows stay, as those of a host whose stream failed.
    pub fn set_offline(&mut self, host: &str) {
        self.reconnecting.remove(host);
        self.errors.insert(host.to_owned(), OFFLINE.to_owned());
    }

    /// `host`, offline until now (see [`Self::set_offline`]), is followed
    /// again: no longer failed, it is being connected (down, without an
    /// error) until its new stream reports.
    pub fn clear_offline(&mut self, host: &str) {
        self.errors.remove(host);
        self.reconnecting.insert(host.to_owned());
    }

    /// Forgets `host` (it left the host set); returns whether rows went.
    pub fn remove_host(&mut self, host: &str) -> bool {
        self.errors.remove(host);
        self.reconnecting.remove(host);
        self.stored.remove(host);
        self.has_ended.remove(host);
        self.reports_ended.remove(host);
        let ended = self.ended.remove(host).is_some_and(|r| !r.is_empty());
        self.hosts.remove(host).is_some_and(|r| !r.is_empty()) || ended
    }

    /// All rows (any order; the sidebar sorts them), shared: each host's
    /// reported rows, then its ended rows the stream does not report (a
    /// stored host's ended rows, which are this run's, win over its stored
    /// ones).
    pub fn rows(&self) -> Vec<Arc<SessionInfo>> {
        let none = BTreeMap::new();
        let mut out = Vec::new();
        let hosts: BTreeSet<&String> = self.hosts.keys().chain(self.ended.keys()).collect();
        for host in hosts {
            let reported = self.hosts.get(host).unwrap_or(&none);
            let ended = self.ended.get(host).unwrap_or(&none);
            let (first, then) = if self.stored.contains(host) {
                (ended, reported)
            } else {
                (reported, ended)
            };
            out.extend(first.values().cloned());
            out.extend(
                then.iter()
                    .filter(|(id, _)| !first.contains_key(*id))
                    .map(|(_, r)| r.clone()),
            );
        }
        out
    }

    /// Whether `host` has reported: its snapshot arrived, or its stream
    /// failed.
    pub fn reported(&self, host: &str) -> bool {
        (self.hosts.contains_key(host) && !self.stored.contains(host))
            || self.errors.contains_key(host)
    }

    /// The hosts whose snapshot arrived (in this run: not stored rows).
    pub fn listed_hosts(&self) -> impl Iterator<Item = &String> {
        self.hosts.keys().filter(|h| !self.stored.contains(*h))
    }

    /// The hosts whose list is followed now: its snapshot arrived, and its
    /// stream (or poll) has not failed since.
    pub fn connected_hosts(&self) -> impl Iterator<Item = &String> {
        self.listed_hosts().filter(|h| !self.is_down(h))
    }

    /// Whether any host's list is followed now (see
    /// [`Self::connected_hosts`]).
    pub fn any_connected(&self) -> bool {
        self.connected_hosts().next().is_some()
    }
}

/// The time `rfc3339` (UTC, as babysit prints it) says, in seconds since
/// the epoch.
fn unix_secs(rfc3339: &str) -> Option<u64> {
    let (date, time) = rfc3339.strip_suffix('Z')?.split_once('T')?;
    let numbers = |s: &str, by: char| -> Option<[i64; 3]> {
        let all: Vec<i64> = s.split(by).map(|n| n.parse().ok()).collect::<Option<_>>()?;
        all.try_into().ok()
    };
    let [y, m, d] = numbers(date, '-')?;
    let [hour, min, sec] = numbers(time.split('.').next()?, ':')?;
    // Days since the epoch, counting years from March.
    let (y, m) = if m > 2 { (y, m - 3) } else { (y - 1, m + 9) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + d - 1 - 719_468;
    u64::try_from(days * 86_400 + hour * 3600 + min * 60 + sec).ok()
}

/// How one `babysit events` stream of a host ended.
enum StreamEnd {
    /// The receiver went away.
    Closed,
    /// The stream ended, after `hello` or not, for `why`.
    Ended { hello: bool, why: String },
    /// The host's babysit rejected the command line (a usage error): it
    /// has no `events`, or not its arguments.
    Rejected,
    /// The transport has no events at all
    /// ([`crate::transport::Unsupported`]). A stream that could not start
    /// for another reason (babysit could not be started) is
    /// [`StreamEnd::Ended`].
    NoEvents,
}

/// What a host's babysit takes, as far as its watcher found out: shared
/// by its stream (or poll) and the list of its ended rows.
struct HostFlags {
    /// `--cmd-max` (babysit 0.32.0).
    cmd_max: Cell<bool>,
    /// The stream (or poll) reports the host's ended rows itself (an older
    /// babysit, asked for every session, or a poll).
    has_ended: Cell<bool>,
}

impl HostFlags {
    /// `scope` with `--cmd-max` when the host takes it.
    fn scope(&self, scope: SessionScope) -> SessionScope {
        scope.cmd_max(self.cmd_max.get().then_some(CMD_MAX))
    }
}

/// A snapshot of a host's stream (or poll) was sent: what [`load_ended`]
/// needs to know of it. `flags.has_ended` says whether it holds the ended
/// rows.
#[derive(Debug, Clone, Copy)]
struct Delivered {
    /// The stream followed one that delivered (its window covers the time
    /// since): rows removed meanwhile, and ended rows that left the list's
    /// window, are only found by reading the ended rows again.
    reconnect: bool,
    /// Its snapshot took so long to arrive that its window may not cover
    /// the time since the last stream delivered (see
    /// [`RECONNECT_MARGIN`]).
    slow: bool,
}

/// Why [`load_ended`] may read a host's ended rows.
enum Need {
    /// The engine needs them, or no longer does.
    Wanted(bool),
    Delivered(Delivered),
}

/// Follows `host`'s `babysit events` until the receiver goes away,
/// reconnecting after a pause whenever the stream ends (backing off while
/// it ends before `hello`). A stream that fails before `hello` is a host
/// that is down or unreachable, unless babysit there rejected the command
/// line (or the transport has no events). Such a host is asked again
/// without `--cmd-max` (a babysit older than 0.32.0), then for every
/// session (older than 0.28.0); if it rejects that too, it has no
/// `events`, and its list is polled every [`LIST_POLL_INTERVAL`], with
/// `events` tried again every [`EVENTS_RETRY`]. A transport whose stream
/// cannot start is asked for every session, then polled, the same way.
/// `wake` ends the pause after a stream that ended early.
///
/// A host whose stream worked in this run and ends shows no error while
/// it reconnects ([`HostEvent::Reconnecting`]), then [`RECONNECTING`]
/// after [`RECONNECT_GRACE`], and why it fails once [`RECONNECT_FAILURES`]
/// reconnects in a row failed or it has been down for [`RECONNECT_LIMIT`]
/// (at a failure), while it is still tried again. Each `hello` forgets the
/// `babysit log` flags the host rejected
/// ([`Transport::reset_log_flags`]): babysit there may have been upgraded.
///
/// Its first stream asks for the sessions that have not finished
/// ([`RUNNING_WINDOW`]); one that reconnects for those changed since the
/// last stream (or poll) last delivered (plus [`RECONNECT_MARGIN`]; the
/// list's window, [`SessionScope::RECENT`], once that is as long).
/// `last_seen`: the host's list was followed until then by an earlier
/// watcher of this run (the engine's list started again, see
/// `Engine::reconnect`): its first stream is one that reconnects, so
/// sessions that ended since come with its snapshot. The
/// host's ended rows (`babysit list`, [`SessionScope::RECENT`], sent as
/// [`HostEvent::Ended`]) are read each time `want_ended` starts to say the
/// engine needs them, unless its stream reports them itself, and again after each
/// stream that reconnects without them (see [`load_ended`]).
pub async fn watch_host<T: Transport>(
    transport: &T,
    host: String,
    events: UnboundedSender<(String, HostEvent)>,
    wake: &Wake,
    want_ended: UnboundedReceiver<bool>,
    last_seen: Option<SystemTime>,
) {
    let send = |e: HostEvent| events.unbounded_send((host.clone(), e)).is_ok();
    let flags = HostFlags {
        cmd_max: Cell::new(true),
        has_ended: Cell::new(false),
    };
    // The ids the stream removes while the ended rows are being read: the
    // list may still have them.
    let removed: RefCell<Option<BTreeSet<String>>> = RefCell::new(None);
    let follow_send = |e: HostEvent| {
        if let HostEvent::Removed(id) = &e
            && let Some(ids) = removed.borrow_mut().as_mut()
        {
            ids.insert(id.clone());
        }
        send(e)
    };
    let (delivered, delivered_rx) = futures::channel::mpsc::unbounded();
    let follow = follow_host(
        transport,
        &host,
        &follow_send,
        wake,
        &flags,
        &delivered,
        last_seen,
    );
    let needs = futures::stream::select(
        want_ended.map(Need::Wanted),
        delivered_rx.map(Need::Delivered),
    );
    // Reading the ended rows never ends the watcher.
    let ended = load_ended(transport, &host, &send, wake, &flags, needs, &removed)
        .then(|()| futures::future::pending::<()>());
    futures::future::select(follow.boxed_local(), ended.boxed_local()).await;
}

/// The scope of a stream of a host whose last stream (or poll) last
/// delivered at `last_seen` (`None`: none delivered its snapshot yet).
/// Wall-clock time: an [`Instant`] stops while the device sleeps, and
/// changes do not.
fn stream_scope(last_seen: Option<SystemTime>) -> SessionScope {
    let Some(at) = last_seen else {
        return SessionScope::within(RUNNING_WINDOW);
    };
    match SystemTime::now().duration_since(at) {
        Ok(gap) if gap + RECONNECT_MARGIN < SessionScope::RECENT_WINDOW => {
            SessionScope::within(gap + RECONNECT_MARGIN)
        }
        // The clock went back, or the gap is as long as the list's window.
        _ => SessionScope::RECENT,
    }
}

/// The stream (or polls) of `host`: see [`watch_host`]. Each snapshot
/// sent is told to `delivered`.
async fn follow_host<T: Transport>(
    transport: &T,
    host: &str,
    send: &impl Fn(HostEvent) -> bool,
    wake: &Wake,
    flags: &HostFlags,
    delivered: &UnboundedSender<Delivered>,
    last_seen: Option<SystemTime>,
) {
    let mut delay = RETRY;
    // When the last stream (or poll) that delivered its snapshot last
    // delivered (an earlier watcher's, at first).
    let mut last_seen = last_seen;
    // Each falls back to every session once the host rejects `--recent`.
    let mut events_all = false;
    let mut list_all = false;
    // Its stream worked in this run (`hello`): an end is a reconnect.
    let mut worked = false;
    // While a host whose stream worked is down: since when (cleared by
    // the next `hello`), and whether the list says so yet.
    let down = Cell::new(None::<Instant>);
    let told = Cell::new(false);
    // Its reconnects that failed in a row since it went down.
    let failures = Cell::new(0u32);
    let on_hello = || {
        down.set(None);
        told.set(false);
        failures.set(0);
        transport.reset_log_flags(host);
    };
    loop {
        let scope = flags.scope(if events_all {
            SessionScope::ALL
        } else {
            stream_scope(last_seen)
        });
        let stream = HostStream {
            host,
            scope,
            send,
            flags,
            delivered,
        };
        let attempt = follow_events(transport, &stream, &mut last_seen, &on_hello);
        match with_grace(attempt, &down, &told, send).await {
            StreamEnd::Closed => return,
            StreamEnd::Ended { hello, why } => {
                if hello {
                    delay = RETRY;
                    // babysit ends its streams when it is upgraded: the
                    // new one may take `--recent` and `--cmd-max`.
                    events_all = false;
                    flags.cmd_max.set(true);
                }
                worked |= hello;
                let sent = if worked {
                    // Routine: shown only if it lasts (see `with_grace`).
                    eprintln!("babysit-app: {host}: {why}; reconnecting");
                    match down.get() {
                        None => {
                            down.set(Some(Instant::now()));
                            send(HostEvent::Reconnecting)
                        }
                        Some(since) => {
                            failures.set(failures.get() + 1);
                            if failures.get() >= RECONNECT_FAILURES
                                || since.elapsed() >= RECONNECT_LIMIT
                            {
                                // Not routine any more: why, from now on
                                // (no `RECONNECTING` over it).
                                told.set(true);
                                send(HostEvent::Disconnected(why))
                            } else {
                                true
                            }
                        }
                    }
                } else {
                    send(HostEvent::Disconnected(why))
                };
                if !sent {
                    return;
                }
                with_grace(wake.sleep(delay), &down, &told, send).await;
                if !hello {
                    delay = (delay * 2).min(MAX_RETRY);
                }
            }
            StreamEnd::Rejected if scope.cmd_max.is_some() => flags.cmd_max.set(false),
            StreamEnd::Rejected | StreamEnd::NoEvents if !events_all => events_all = true,
            StreamEnd::Rejected | StreamEnd::NoEvents => {
                let polled = poll_host(transport, &stream, &mut list_all, wake, &mut last_seen);
                if !polled.await {
                    return;
                }
                // The babysit there may have been upgraded meanwhile.
                events_all = false;
                flags.cmd_max.set(true);
            }
        }
    }
}

/// Runs `fut`; when a host that is `down` (since then) stays down for
/// [`RECONNECT_GRACE`] meanwhile, the list is `told` it reconnects
/// ([`RECONNECTING`]), once per outage.
async fn with_grace<F: std::future::Future>(
    fut: F,
    down: &Cell<Option<Instant>>,
    told: &Cell<bool>,
    send: &impl Fn(HostEvent) -> bool,
) -> F::Output {
    futures::pin_mut!(fut);
    loop {
        let Some(since) = down.get().filter(|_| !told.get()) else {
            return fut.await;
        };
        let timer = async_io::Timer::at(since + RECONNECT_GRACE);
        match futures::future::select(fut.as_mut(), timer).await {
            futures::future::Either::Left((out, _)) => return out,
            futures::future::Either::Right(_) => {
                // Still down (a `hello` meanwhile clears `down`).
                if down.get() == Some(since) {
                    told.set(true);
                    send(HostEvent::Disconnected(RECONNECTING.to_owned()));
                }
            }
        }
    }
}

/// Reads `host`'s ended rows (see [`watch_host`]) when `needs` says to:
/// once the engine first wants them, and again after a stream that
/// reconnected without them while they are wanted (sessions removed
/// meanwhile go, and those that left the list's window), or one whose
/// snapshot was slow to arrive (it may have left out sessions that
/// ended). Not while the stream (or poll) reports them itself. A list
/// that fails is tried again after a pause (up to [`ENDED_MAX_RETRY`],
/// cut short by `wake`; the failure is told once), a babysit that rejects
/// `--cmd-max` is asked without it, and one that rejects `--recent` is
/// asked for every session only once its stream took `--recent` (until
/// then, the stream's snapshot is waited for: it is asked for every
/// session too, and then holds the ended rows). The rows of sessions the
/// stream removes (in `removed`) while the list is read are left out.
/// Returns once `needs` ends.
async fn load_ended<T: Transport>(
    transport: &T,
    host: &str,
    send: &impl Fn(HostEvent) -> bool,
    wake: &Wake,
    flags: &HostFlags,
    mut needs: impl futures::Stream<Item = Need> + Unpin,
    removed: &RefCell<Option<BTreeSet<String>>>,
) {
    let mut wanted = false;
    // A read is due.
    let mut due = false;
    // The list rejected `--recent`: the stream's next snapshot says how to
    // go on.
    let mut wait_stream = false;
    let mut all = false;
    let mut delay = RETRY;
    let mut failing = false;
    loop {
        while !due || wait_stream {
            let Some(need) = needs.next().await else {
                return;
            };
            match need {
                Need::Wanted(now) => {
                    due = now && (due || !wanted);
                    wanted = now;
                }
                Need::Delivered(d) => {
                    // A stream that took `--recent`: the list is asked for
                    // every session instead (one that did not holds the
                    // ended rows).
                    if std::mem::take(&mut wait_stream) {
                        all = true;
                    }
                    due |= (wanted && d.reconnect) || d.slow;
                }
            }
        }
        if flags.has_ended.get() {
            due = false;
            continue;
        }
        let scope = flags.scope(if all {
            SessionScope::ALL
        } else {
            SessionScope::RECENT
        });
        *removed.borrow_mut() = Some(BTreeSet::new());
        let result = transport.list(host, scope).await;
        let gone = removed.borrow_mut().take().unwrap_or_default();
        match result {
            Ok(mut rows) => {
                rows.retain(|r| !gone.contains(&r.id));
                if !send(HostEvent::Ended(rows)) {
                    return;
                }
                due = false;
                delay = RETRY;
                failing = false;
            }
            Err(e) if is_usage_error(&e) && scope.cmd_max.is_some() => flags.cmd_max.set(false),
            Err(e) if is_usage_error(&e) && !all => wait_stream = true,
            Err(e) => {
                if !std::mem::replace(&mut failing, true) {
                    eprintln!("babysit-app: ended sessions of {host} (trying again): {e:#}");
                }
                wake.sleep(delay).await;
                delay = (delay * 2).min(ENDED_MAX_RETRY);
            }
        }
    }
}

/// What a host's stream (or poll) needs besides the transport: see
/// [`follow_host`].
struct HostStream<'a, S> {
    host: &'a str,
    /// The stream's scope (a poll's own is [`SessionScope::RECENT`] or
    /// every session).
    scope: SessionScope,
    send: &'a S,
    flags: &'a HostFlags,
    delivered: &'a UnboundedSender<Delivered>,
}

/// Reads one `babysit events` stream (`s`) until it ends, sending what it
/// says. `last_seen` moves on whenever it delivers after its snapshot;
/// `flags.has_ended` follows the scope of its snapshot, which is told to
/// `delivered` once sent.
async fn follow_events<T: Transport, S: Fn(HostEvent) -> bool>(
    transport: &T,
    s: &HostStream<'_, S>,
    last_seen: &mut Option<SystemTime>,
    on_hello: &impl Fn(),
) -> StreamEnd {
    let HostStream {
        host,
        scope,
        send,
        flags,
        delivered,
    } = *s;
    let requested = Instant::now();
    // A stream after one that delivered: its window covers the time since.
    let reconnect = last_seen.is_some();
    // A transport without events says so here; another failure here (the
    // CLI could not be started) is the host's.
    let mut stream = match transport.events(host, scope) {
        Ok(stream) => stream,
        Err(e) if is_unsupported(&e) => return StreamEnd::NoEvents,
        Err(e) => {
            return StreamEnd::Ended {
                hello: false,
                why: format!("{e:#}"),
            };
        }
    };
    let mut hello = false;
    let mut snapshot = false;
    let mut framer = Framer::new(0);
    let mut buf = vec![0u8; 64 * 1024];
    let why = loop {
        match stream.reader.read(&mut buf).await {
            Ok(0) => break "event stream ended".to_owned(),
            Err(e) => break format!("event stream failed: {e}"),
            Ok(n) => {
                for frame in framer.push(&buf[..n]) {
                    let mut note = None;
                    let event = match parse_event(host, &frame.bytes) {
                        Some(HostEvent::Hello) => {
                            hello = true;
                            on_hello();
                            continue;
                        }
                        Some(HostEvent::Snapshot { rows, .. }) => {
                            snapshot = true;
                            flags.has_ended.set(scope.has_ended());
                            // babysit's window ends when it scans, up to
                            // its interval after the snapshot was asked
                            // for.
                            let took = requested.elapsed() + Duration::from_secs(1);
                            note = Some(Delivered {
                                reconnect,
                                slow: reconnect && !scope.has_ended() && took > RECONNECT_MARGIN,
                            });
                            HostEvent::Snapshot {
                                rows,
                                ended: scope.has_ended(),
                            }
                        }
                        Some(e) => e,
                        None => continue,
                    };
                    if !send(event) {
                        return StreamEnd::Closed;
                    }
                    if let Some(note) = note {
                        let _ = delivered.unbounded_send(note);
                    }
                }
                if snapshot {
                    *last_seen = Some(SystemTime::now());
                }
            }
        }
    };
    match stream.guard.finish().await {
        Ok(()) => StreamEnd::Ended { hello, why },
        Err(e) if !hello && is_usage_error(&e) => StreamEnd::Rejected,
        Err(e) => StreamEnd::Ended {
            hello,
            why: format!("{why}: {e:#}"),
        },
    }
}

/// Polls `babysit list` of `s.host` for the sessions of
/// [`SessionScope::RECENT`] (every session with `all`), at once and then
/// every [`LIST_POLL_INTERVAL`] (backing off while it fails, a pause `wake`
/// ends), for [`EVENTS_RETRY`]; false when the receiver went away. A host
/// that rejects `--cmd-max` is asked without it, and one that rejects
/// recent sessions for every session, from then on. Each poll that answers
/// moves `last_seen` on (the next stream's window starts there) and is
/// told to `s.delivered`.
async fn poll_host<T: Transport, S: Fn(HostEvent) -> bool>(
    transport: &T,
    s: &HostStream<'_, S>,
    all: &mut bool,
    wake: &Wake,
    last_seen: &mut Option<SystemTime>,
) -> bool {
    let HostStream {
        host,
        send,
        flags,
        delivered,
        ..
    } = *s;
    let until = Instant::now() + EVENTS_RETRY;
    let mut delay = LIST_POLL_INTERVAL;
    loop {
        let scope = flags.scope(if *all {
            SessionScope::ALL
        } else {
            SessionScope::RECENT
        });
        let (event, failed) = match transport.list(host, scope).await {
            Ok(rows) => {
                delay = LIST_POLL_INTERVAL;
                flags.has_ended.set(true);
                *last_seen = Some(SystemTime::now());
                (HostEvent::Snapshot { rows, ended: true }, false)
            }
            Err(e) if scope.cmd_max.is_some() && is_usage_error(&e) => {
                flags.cmd_max.set(false);
                continue;
            }
            Err(e) if !*all && is_usage_error(&e) => {
                *all = true;
                continue;
            }
            Err(e) => {
                delay = (delay * 2).min(MAX_RETRY);
                let why = format!("list failed: {e:#}");
                (HostEvent::Disconnected(why), true)
            }
        };
        if !send(event) {
            return false;
        }
        if !failed {
            let _ = delivered.unbounded_send(Delivered {
                reconnect: false,
                slow: false,
            });
        }
        let wait = delay.min(until.saturating_duration_since(Instant::now()));
        if failed {
            wake.sleep(wait).await;
        } else {
            async_io::Timer::after(wait).await;
        }
        if Instant::now() >= until {
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_keep_a_host_current() {
        let mut s = HostSessions::default();
        let snap = br#"{"type":"snapshot","sessions":[{"id":"a","state":"running"},{"id":"b","state":"exited"}]}"#;
        let e = parse_event("ts://h", snap).unwrap();
        assert!(s.apply("ts://h", e.clone()));
        assert!(!s.apply("ts://h", e), "same snapshot changes nothing");
        assert_eq!(s.rows().len(), 2);
        assert!(s.rows().iter().all(|r| r.host == "ts://h"));

        let changed = br#"{"type":"changed","session":{"id":"a","state":"exited"}}"#;
        assert!(s.apply("ts://h", parse_event("ts://h", changed).unwrap()));
        let a = s.rows().into_iter().find(|r| r.id == "a").unwrap();
        assert_eq!(a.state, "exited");

        let removed = br#"{"type":"removed","id":"b"}"#;
        assert!(s.apply("ts://h", parse_event("ts://h", removed).unwrap()));
        assert_eq!(s.rows().len(), 1);

        assert_eq!(
            parse_event("ts://h", br#"{"type":"hello","protocol":1}"#),
            Some(HostEvent::Hello)
        );
        assert_eq!(parse_event("ts://h", br#"{"type":"synced"}"#), None);
        assert!(!s.apply("ts://h", HostEvent::Disconnected("down".into())));
        assert_eq!(s.rows().len(), 1, "rows are kept while disconnected");
        assert_eq!(s.errors["ts://h"], "down");

        // A host that left the host set takes its rows and error along.
        assert!(s.remove_host("ts://h"));
        assert!(s.rows().is_empty());
        assert!(s.errors.is_empty());
        assert!(!s.remove_host("ts://h"));
    }

    /// Rows that are not objects are dropped, never a panic.
    #[test]
    fn rows_that_are_not_objects_are_dropped() {
        let snap =
            br#"{"type":"snapshot","sessions":["abc",42,null,{"id":"a","state":"running"}]}"#;
        let Some(HostEvent::Snapshot { rows, .. }) = parse_event("ts://h", snap) else {
            panic!("a snapshot");
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "a");
        assert_eq!(rows[0].host, "ts://h");
        for changed in [
            &br#"{"type":"changed","session":42}"#[..],
            br#"{"type":"changed","session":"abc"}"#,
            br#"{"type":"changed","session":[1]}"#,
        ] {
            assert_eq!(parse_event("ts://h", changed), None);
        }
    }

    fn row(id: &str, state: &str) -> SessionInfo {
        let mut r = SessionInfo::from_value(serde_json::json!({"id": id, "state": state})).unwrap();
        r.host = "ts://h".into();
        r
    }

    fn ids(s: &HostSessions) -> Vec<(String, String)> {
        let mut out: Vec<_> = s
            .rows()
            .iter()
            .map(|r| (r.id.clone(), r.state.clone()))
            .collect();
        out.sort();
        out
    }

    fn pairs(rows: &[(&str, &str)]) -> Vec<(String, String)> {
        rows.iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    }

    #[test]
    fn times_are_read_as_babysit_prints_them() {
        assert_eq!(unix_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix_secs("2000-02-29T12:30:45Z"), Some(951_827_445));
        assert_eq!(unix_secs("2026-03-01T00:00:00.5Z"), Some(1_772_323_200));
        for bad in ["", "2026-03-01", "2026-03-01T00:00:00", "x-y-zTa:b:cZ"] {
            assert_eq!(unix_secs(bad), None, "{bad}");
        }
    }

    /// The ended rows that nothing needs go once the grace is over; the
    /// others, and the ancestors of a row that stays, do not.
    #[test]
    fn ended_rows_go_when_nothing_needs_them() {
        let h = "ts://h";
        let row = |id: &str, state: &str, parent: &str, changed: &str| {
            let mut r = SessionInfo::from_value(serde_json::json!({
                "id": id, "state": state, "parent": parent, "last_change": changed
            }))
            .unwrap();
            r.host = h.into();
            r
        };
        let (new, old) = ("2026-03-01T10:00:00Z", "2026-03-01T01:00:00Z");
        let clock = SystemTime::UNIX_EPOCH + Duration::from_secs(1_772_323_200 + 11 * 3600);
        let filled = || {
            let mut s = HostSessions::default();
            let rows = vec![
                row("top", "exited", "none", old),
                row("middle", "exited", "top", old),
                row("runs", "running", "middle", old),
                row("new", "exited", "none", new),
                row("old", "killed", "none", old),
                row("open", "exited", "none", old),
            ];
            s.apply(h, HostEvent::Snapshot { rows, ended: false });
            s
        };
        let left =
            |s: &HostSessions| -> Vec<String> { ids(s).into_iter().map(|(id, _)| id).collect() };
        let needed = |recent| NeededRows {
            recent,
            sessions: HashSet::from([SessionRef::new(h, "open")]),
        };
        let start = Instant::now();
        for (recent, want) in [
            (false, vec!["middle", "open", "runs", "top"]),
            (true, vec!["middle", "new", "open", "runs", "top"]),
        ] {
            let mut s = filled();
            let all = left(&s);
            assert!(!s.sweep(&needed(recent), start, clock), "a grace first");
            assert_eq!(left(&s), all);
            assert!(s.sweep(&needed(recent), start + ENDED_GRACE, clock));
            assert_eq!(left(&s), want);
            assert!(!s.sweep(&needed(recent), start + ENDED_GRACE, clock));
        }

        // Needed again within the grace: it starts over.
        let mut s = filled();
        s.sweep(&needed(false), start, clock);
        let mut all = needed(false);
        all.sessions
            .extend(["new", "old"].map(|id| SessionRef::new(h, id)));
        assert!(!s.sweep(&all, start + ENDED_GRACE, clock));
        assert!(!s.sweep(&needed(false), start + ENDED_GRACE, clock));

        // A host that reports its ended rows itself keeps them.
        let mut s = HostSessions::default();
        let rows = vec![row("old", "exited", "none", old)];
        s.apply(h, HostEvent::Snapshot { rows, ended: true });
        s.sweep(&needed(false), start, clock);
        assert!(!s.sweep(&needed(false), start + ENDED_GRACE, clock));
    }

    /// A stream of running sessions and the host's ended rows (its list)
    /// merge: the stream's row wins, rows it reported ended stay when a
    /// later snapshot leaves them out, rows it reported running and a
    /// later snapshot leaves out were removed.
    #[test]
    fn ended_rows_merge_with_the_stream() {
        let h = "ts://h";
        let mut s = HostSessions::default();
        let partial = |rows: Vec<SessionInfo>| HostEvent::Snapshot { rows, ended: false };
        assert!(s.apply(h, partial(vec![row("a", "running"), row("c", "running")])));
        assert!(!s.has_ended(h));
        // The list is older than the stream for `a`.
        assert!(s.apply(
            h,
            HostEvent::Ended(vec![row("a", "exited"), row("b", "exited")])
        ));
        assert!(s.has_ended(h));
        assert_eq!(
            ids(&s),
            pairs(&[("a", "running"), ("b", "exited"), ("c", "running")])
        );
        assert!(s.apply(h, HostEvent::Changed(Box::new(row("a", "exited")))));
        // A stream that reconnects: `a` ended before its window, `c` is
        // gone.
        assert!(s.apply(h, partial(vec![row("d", "running")])));
        assert_eq!(
            ids(&s),
            pairs(&[("a", "exited"), ("b", "exited"), ("d", "running")])
        );
        // A session the stream reports again (it started again) is the
        // stream's.
        assert!(s.apply(h, HostEvent::Changed(Box::new(row("b", "running")))));
        assert_eq!(
            ids(&s),
            pairs(&[("a", "exited"), ("b", "running"), ("d", "running")])
        );
        // Removed from either.
        assert!(s.apply(h, HostEvent::Removed("a".into())));
        assert!(s.apply(h, HostEvent::Removed("b".into())));
        assert_eq!(ids(&s), pairs(&[("d", "running")]));
        // A snapshot with the ended rows replaces them all.
        s.apply(h, HostEvent::Ended(vec![row("e", "exited")]));
        assert!(s.apply(
            h,
            HostEvent::Snapshot {
                rows: vec![row("f", "exited")],
                ended: true
            }
        ));
        assert_eq!(ids(&s), pairs(&[("f", "exited")]));
        assert!(s.remove_host(h));
        assert!(!s.has_ended(h));
    }

    /// Stored rows (an earlier run's) go with the first snapshot, except
    /// the ended ones of a host whose ended rows are wanted and not in:
    /// they show until those arrive, which win over them.
    #[test]
    fn stored_ended_rows_stay_until_the_ended_rows_arrive_when_wanted() {
        let h = "ts://h";
        let stored = || {
            BTreeMap::from([(
                h.to_owned(),
                vec![
                    Arc::new(row("run", "running")),
                    Arc::new(row("old", "exited")),
                    Arc::new(row("gone", "exited")),
                ],
            )])
        };
        let first = || HostEvent::Snapshot {
            rows: vec![row("new", "running")],
            ended: false,
        };
        let mut s = HostSessions::with_stored(stored(), BTreeMap::new());
        s.apply(h, first());
        assert_eq!(ids(&s), pairs(&[("new", "running")]));

        let mut s = HostSessions::with_stored(stored(), BTreeMap::new());
        s.want_ended(h);
        // Before the snapshot, the list's rows win over the stored ones.
        s.apply(
            h,
            HostEvent::Ended(vec![row("old", "killed"), row("other", "exited")]),
        );
        assert_eq!(
            ids(&s),
            pairs(&[
                ("gone", "exited"),
                ("old", "killed"),
                ("other", "exited"),
                ("run", "running")
            ])
        );
        s.apply(h, first());
        assert_eq!(
            ids(&s),
            pairs(&[("new", "running"), ("old", "killed"), ("other", "exited")])
        );

        let mut s = HostSessions::with_stored(stored(), BTreeMap::new());
        s.want_ended(h);
        s.apply(h, first());
        assert_eq!(
            ids(&s),
            pairs(&[("gone", "exited"), ("new", "running"), ("old", "exited")])
        );
        s.apply(h, HostEvent::Ended(vec![row("old", "exited")]));
        assert_eq!(ids(&s), pairs(&[("new", "running"), ("old", "exited")]));
    }

    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::Result;
    use futures::future::{Either, select};

    use crate::transport::{
        Attachment, LogStream, ProcessFailed, RunSpec, SessionRef, SessionStatus, StreamGuard,
        Unsupported,
    };

    /// What one `babysit events` of [`Host`] does.
    #[derive(Clone)]
    enum Stream {
        /// Ends at once with this failure.
        Fails(ProcessFailed),
        /// Says `hello` and a snapshot, then stays open.
        Works,
        /// Says `hello` and a snapshot, then ends.
        Ends,
        /// Says what the test feeds it (see [`Host::feed`]), never ending.
        Fed,
    }

    /// What an older babysit says to an argument it does not take.
    fn rejects(command: &str, flag: &str) -> ProcessFailed {
        ProcessFailed {
            command: command.into(),
            code: Some(2),
            stderr: format!(
                "error: unexpected argument '{flag}' found\n\nUsage: babysit list [OPTIONS]"
            ),
        }
    }

    /// A host whose `events` streams do what `streams` says, in order (the
    /// last one again and again). Without `recent` (a babysit older than
    /// 0.28.0) it rejects `--recent`, and without `cmd_max` (older than
    /// 0.32.0) `--cmd-max`, before anything else.
    struct Host {
        recent: bool,
        cmd_max: bool,
        streams: Mutex<VecDeque<Stream>>,
        /// Calls that were not rejected for their arguments.
        events: AtomicUsize,
        lists: AtomicUsize,
        /// Calls rejected for their arguments.
        rejected: AtomicUsize,
        /// The scope of every call that was not rejected for its arguments.
        scopes: Mutex<Vec<(&'static str, SessionScope)>>,
        /// `events` cannot start (fails at once, as a transport without
        /// events does).
        no_events: bool,
        /// `events` fails at once as babysit that cannot be started does
        /// (counted in `events`).
        spawn_fails: bool,
        /// [`Transport::reset_log_flags`] calls.
        resets: AtomicUsize,
        /// What feeds the last [`Stream::Fed`] stream.
        fed: Mutex<Option<UnboundedSender<Vec<u8>>>>,
        /// `list` calls that were not rejected wait while set.
        hold_list: std::sync::atomic::AtomicBool,
        /// `list` calls not rejected, as they start (`lists` counts those
        /// that answered).
        lists_started: AtomicUsize,
    }

    impl Host {
        fn new(streams: impl IntoIterator<Item = Stream>) -> Self {
            Self {
                recent: true,
                cmd_max: true,
                streams: Mutex::new(streams.into_iter().collect()),
                events: AtomicUsize::new(0),
                lists: AtomicUsize::new(0),
                rejected: AtomicUsize::new(0),
                scopes: Mutex::new(Vec::new()),
                no_events: false,
                spawn_fails: false,
                resets: AtomicUsize::new(0),
                fed: Mutex::new(None),
                hold_list: std::sync::atomic::AtomicBool::new(false),
                lists_started: AtomicUsize::new(0),
            }
        }

        /// Feeds the last [`Stream::Fed`] stream `bytes`.
        fn feed(&self, bytes: &[u8]) {
            let fed = self.fed.lock().unwrap();
            fed.as_ref()
                .expect("a fed stream")
                .unbounded_send(bytes.to_vec())
                .unwrap();
        }

        /// A babysit older than 0.28.0 (without `--cmd-max` either).
        fn without_recent(mut self) -> Self {
            self.recent = false;
            self.cmd_max = false;
            self
        }

        /// A babysit older than 0.32.0.
        fn without_cmd_max(mut self) -> Self {
            self.cmd_max = false;
            self
        }

        /// What a call in `scope` is rejected for; records it.
        fn rejects(&self, call: &'static str, scope: SessionScope) -> Option<ProcessFailed> {
            let flag = if scope.cmd_max.is_some() && !self.cmd_max {
                "--cmd-max"
            } else if scope.recent.is_some() && !self.recent {
                "--recent"
            } else {
                self.scopes.lock().unwrap().push((call, scope));
                return None;
            };
            self.rejected.fetch_add(1, Ordering::SeqCst);
            Some(rejects(&format!("babysit {call}"), flag))
        }

        fn scopes(&self) -> Vec<(&'static str, SessionScope)> {
            self.scopes.lock().unwrap().clone()
        }
    }

    const SNAPSHOT: &[u8] =
        b"{\"type\":\"hello\",\"protocol\":1}\n{\"type\":\"snapshot\",\"sessions\":[]}\n";

    struct Fails(ProcessFailed);

    impl StreamGuard for Fails {
        fn finish(
            &mut self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + '_>> {
            let e = self.0.clone();
            Box::pin(async move { Err(e.into()) })
        }
    }

    /// Bytes once, then nothing (open, never ending).
    struct Open(Vec<u8>);

    impl futures::io::AsyncRead for Open {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.0.is_empty() {
                return std::task::Poll::Pending;
            }
            let n = self.0.len().min(buf.len());
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0.drain(..n);
            std::task::Poll::Ready(Ok(n))
        }
    }

    impl Transport for Host {
        async fn status(&self, _: &SessionRef) -> Result<SessionStatus> {
            anyhow::bail!("not here")
        }
        fn attach(&self, _: &SessionRef, _: u64) -> Result<Attachment> {
            anyhow::bail!("not here")
        }
        fn log(&self, _: &SessionRef, _: u64, _: bool) -> Result<LogStream> {
            anyhow::bail!("not here")
        }
        async fn screenshot(&self, _: &SessionRef) -> Result<crate::screen::Screen> {
            anyhow::bail!("not here")
        }
        fn events(&self, _: &str, scope: SessionScope) -> Result<LogStream> {
            if self.no_events {
                return Err(Unsupported("no session events here".into()).into());
            }
            if self.spawn_fails {
                self.events.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("spawning babysit events: No such file or directory");
            }
            if let Some(rejected) = self.rejects("events", scope) {
                return Ok(LogStream {
                    reader: Box::pin(futures::io::Cursor::new(Vec::new())),
                    guard: Box::new(Fails(rejected)),
                });
            }
            self.events.fetch_add(1, Ordering::SeqCst);
            let stream = {
                let mut s = self.streams.lock().unwrap();
                if s.len() > 1 {
                    s.pop_front().unwrap()
                } else {
                    s.front().unwrap().clone()
                }
            };
            Ok(match stream {
                Stream::Fails(f) => LogStream {
                    reader: Box::pin(futures::io::Cursor::new(Vec::new())),
                    guard: Box::new(Fails(f)),
                },
                Stream::Works => LogStream {
                    reader: Box::pin(Open(SNAPSHOT.to_vec())),
                    guard: Box::new(()),
                },
                Stream::Ends => LogStream {
                    reader: Box::pin(futures::io::Cursor::new(SNAPSHOT.to_vec())),
                    guard: Box::new(()),
                },
                Stream::Fed => {
                    use futures::TryStreamExt as _;
                    let (tx, rx) = futures::channel::mpsc::unbounded::<Vec<u8>>();
                    *self.fed.lock().unwrap() = Some(tx);
                    LogStream {
                        reader: Box::pin(rx.map(Ok::<_, std::io::Error>).into_async_read()),
                        guard: Box::new(()),
                    }
                }
            })
        }
        async fn list(&self, _: &str, scope: SessionScope) -> Result<Vec<SessionInfo>> {
            if let Some(rejected) = self.rejects("list", scope) {
                return Err(rejected.into());
            }
            self.lists_started.fetch_add(1, Ordering::SeqCst);
            while self.hold_list.load(Ordering::SeqCst) {
                async_io::Timer::after(Duration::from_millis(5)).await;
            }
            self.lists.fetch_add(1, Ordering::SeqCst);
            Ok(vec![row("ended", "exited")])
        }
        async fn hosts(&self, _known: &[String]) -> Result<Vec<crate::transport::RemoteHost>> {
            Ok(Vec::new())
        }
        async fn run(&self, _: &RunSpec) -> Result<SessionRef> {
            anyhow::bail!("not here")
        }
        async fn kill(&self, _: &SessionRef) -> Result<()> {
            Ok(())
        }
        fn reset_log_flags(&self, _: &str) {
            self.resets.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Runs `watch_host` on `host` until `done` holds (checked every 20 ms,
    /// for at most 5 s); returns the events it sent. Its ended rows are
    /// never wanted.
    fn watch_until(host: &Host, done: impl FnMut(&Host) -> bool) -> Vec<HostEvent> {
        let (_want, want_rx) = futures::channel::mpsc::unbounded();
        watch_until_with(host, &Wake::default(), want_rx, done)
    }

    /// [`watch_until`] with `wake`, and its ended rows wanted as `want`
    /// says.
    fn watch_until_with(
        host: &Host,
        wake: &Wake,
        want: UnboundedReceiver<bool>,
        done: impl FnMut(&Host) -> bool,
    ) -> Vec<HostEvent> {
        watch_until_from(host, wake, want, None, done)
    }

    /// [`watch_until_with`] for a host an earlier watcher followed until
    /// `last_seen`.
    fn watch_until_from(
        host: &Host,
        wake: &Wake,
        want: UnboundedReceiver<bool>,
        last_seen: Option<SystemTime>,
        mut done: impl FnMut(&Host) -> bool,
    ) -> Vec<HostEvent> {
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let watch = watch_host(host, "ts://h".into(), tx, wake, want, last_seen).boxed_local();
        let check = async {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(host) {
                assert!(Instant::now() < deadline, "timed out");
                async_io::Timer::after(Duration::from_millis(20)).await;
            }
        }
        .boxed_local();
        match futures::executor::block_on(select(watch, check)) {
            Either::Left(_) => panic!("the watcher ended"),
            Either::Right(_) => {}
        }
        let mut seen = Vec::new();
        while let Ok((_, e)) = rx.try_recv() {
            seen.push(e);
        }
        seen
    }

    /// The scope of a first stream of a current babysit.
    fn running() -> SessionScope {
        SessionScope::within(RUNNING_WINDOW).cmd_max(Some(CMD_MAX))
    }

    /// A stream that fails before `hello` for any reason but a rejected
    /// command line is a host that is down: `events` is tried again, the
    /// list is not polled.
    #[test]
    fn a_failing_event_stream_is_retried_not_polled() {
        let host = Host::new([Stream::Fails(ProcessFailed {
            command: "babysit events".into(),
            code: Some(255),
            stderr: "ssh: Could not resolve hostname h".into(),
        })]);
        let seen = watch_until(&host, |h| h.events.load(Ordering::SeqCst) >= 3);
        assert_eq!(host.lists.load(Ordering::SeqCst), 0);
        assert!(
            seen.iter().any(
                |e| matches!(e, HostEvent::Disconnected(why) if why.contains("Could not resolve"))
            ),
            "{seen:?}"
        );
        // None of them delivered a snapshot: each asks for running
        // sessions.
        assert!(
            host.scopes().iter().all(|(_, s)| *s == running()),
            "{:?}",
            host.scopes()
        );
    }

    /// The wake ends the pause before a failed stream is tried again: ten
    /// tries take well under the backoff's 25 s (100 ms doubling to
    /// [`MAX_RETRY`]) when the network keeps saying it is back.
    #[test]
    fn the_wake_cuts_the_pause_after_a_failure_short() {
        let host = Host::new([Stream::Fails(ProcessFailed {
            command: "babysit events".into(),
            code: Some(255),
            stderr: "connection refused".into(),
        })]);
        let wake = Wake::default();
        let started = Instant::now();
        let (_want, want_rx) = futures::channel::mpsc::unbounded();
        watch_until_with(&host, &wake, want_rx, |h| {
            wake.notify();
            h.events.load(Ordering::SeqCst) >= 10
        });
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// The wake does not shorten a stream that works, nor make it
    /// reconnect.
    #[test]
    fn the_wake_leaves_a_working_stream_alone() {
        let host = Host::new([Stream::Works]);
        let wake = Wake::default();
        let mut checks = 0;
        let (_want, want_rx) = futures::channel::mpsc::unbounded();
        watch_until_with(&host, &wake, want_rx, |_| {
            wake.notify();
            checks += 1;
            checks >= 10
        });
        assert_eq!(host.events.load(Ordering::SeqCst), 1);
    }

    /// A babysit without `events` (a usage error) has its list polled, and
    /// `events` tried again later: once it says `hello`, polling stops.
    /// Being older than 0.28.0, it is asked for every session, without
    /// `--cmd-max`.
    #[test]
    fn a_polled_host_goes_back_to_events() {
        let host = Host::without_recent(Host::new([
            Stream::Fails(ProcessFailed {
                command: "babysit events".into(),
                code: Some(2),
                stderr:
                    "error: unrecognized subcommand 'events'\n\nUsage: babysit [OPTIONS] <COMMAND>"
                        .into(),
            }),
            Stream::Works,
        ]));
        // Once `events` works again, for twice the retry interval.
        let mut back: Option<(Instant, usize)> = None;
        let seen = watch_until(&host, |h| {
            if h.events.load(Ordering::SeqCst) < 2 {
                return false;
            }
            let (at, _) =
                *back.get_or_insert_with(|| (Instant::now(), h.lists.load(Ordering::SeqCst)));
            at.elapsed() >= EVENTS_RETRY * 2
        });
        let (_, lists) = back.unwrap();
        assert!(lists >= 2, "polled: {lists}");
        assert_eq!(host.lists.load(Ordering::SeqCst), lists, "polling stopped");
        assert_eq!(host.events.load(Ordering::SeqCst), 2);
        assert!(
            host.scopes().iter().all(|(_, s)| *s == SessionScope::ALL),
            "{:?}",
            host.scopes()
        );
        // `--cmd-max` and `--recent` before the first `events`, the list's
        // `--recent` once (`--cmd-max` was known then), and both again
        // before the second `events` (the babysit there may have been
        // upgraded while it was polled).
        assert_eq!(host.rejected.load(Ordering::SeqCst), 5);
        // A poll holds the ended rows.
        assert!(
            seen.iter()
                .any(|e| matches!(e, HostEvent::Snapshot { ended: true, .. })),
            "{seen:?}"
        );
    }

    /// The events `seen` applied to a fresh [`HostSessions`].
    fn applied(seen: &[HostEvent]) -> HostSessions {
        let mut s = HostSessions::default();
        for e in seen {
            s.apply("ts://h", e.clone());
        }
        s
    }

    /// A stream that ends after `hello` and reconnects within
    /// [`RECONNECT_GRACE`] shows no error at all: only that it is not
    /// followed meanwhile.
    #[test]
    fn a_stream_that_ends_after_hello_and_reconnects_shows_no_error() {
        let host = Host::new([Stream::Ends, Stream::Works]);
        let mut back = None;
        let seen = watch_until(&host, |h| {
            if h.events.load(Ordering::SeqCst) < 2 {
                return false;
            }
            // Past the grace, to see that nothing comes late.
            back.get_or_insert_with(Instant::now).elapsed() > RECONNECT_GRACE * 2
        });
        assert!(
            !seen.iter().any(|e| matches!(e, HostEvent::Disconnected(_))),
            "{seen:?}"
        );
        let reconnecting = seen
            .iter()
            .position(|e| *e == HostEvent::Reconnecting)
            .expect("reconnecting");
        let s = applied(&seen[..=reconnecting]);
        assert!(s.errors.is_empty());
        assert!(s.is_down("ts://h") && !s.any_connected());
        let s = applied(&seen);
        assert!(s.errors.is_empty() && !s.is_down("ts://h") && s.any_connected());
    }

    /// One that stays down past [`RECONNECT_GRACE`] (its reconnects fail
    /// before `hello`) says it reconnects, once, without the raw reason
    /// (fewer than [`RECONNECT_FAILURES`] reconnects failed: 100, 200 and
    /// 400 ms apart, past the grace of 600 ms).
    #[test]
    fn a_stream_down_past_the_grace_shows_reconnecting() {
        let host = Host::new([
            Stream::Ends,
            Stream::Fails(ProcessFailed {
                command: "babysit events".into(),
                code: Some(255),
                stderr: "connection refused".into(),
            }),
        ]);
        // The stream that worked, then four failed reconnects.
        let seen = watch_until(&host, |h| h.events.load(Ordering::SeqCst) >= 5);
        let told: Vec<&HostEvent> = seen
            .iter()
            .filter(|e| matches!(e, HostEvent::Disconnected(_)))
            .collect();
        assert_eq!(
            told,
            [&HostEvent::Disconnected(RECONNECTING.into())],
            "{seen:?}"
        );
        assert_eq!(applied(&seen).errors["ts://h"], RECONNECTING);
    }

    /// One whose reconnects keep failing shows why after
    /// [`RECONNECT_FAILURES`] of them in a row (after [`RECONNECTING`]),
    /// and is still tried again.
    #[test]
    fn a_stream_that_keeps_failing_to_reconnect_shows_why() {
        let host = Host::new([
            Stream::Ends,
            Stream::Fails(ProcessFailed {
                command: "babysit events".into(),
                code: Some(255),
                stderr: "connection refused".into(),
            }),
        ]);
        // The stream that worked and five failed reconnects, then a little
        // longer: the fifth is told.
        let mut fifth = None;
        let seen = watch_until(&host, |h| {
            h.events.load(Ordering::SeqCst) > RECONNECT_FAILURES as usize
                && fifth.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(100)
        });
        let told: Vec<&HostEvent> = seen
            .iter()
            .filter(|e| matches!(e, HostEvent::Disconnected(_)))
            .collect();
        assert_eq!(told.len(), 2, "{seen:?}");
        assert_eq!(told[0], &HostEvent::Disconnected(RECONNECTING.into()));
        assert!(
            matches!(told[1], HostEvent::Disconnected(why) if why.contains("connection refused")),
            "{seen:?}"
        );
        assert!(applied(&seen).errors["ts://h"].contains("connection refused"));
    }

    /// Each `hello` forgets the `babysit log` flags the host rejected: its
    /// babysit may have been upgraded.
    #[test]
    fn each_hello_forgets_the_rejected_log_flags() {
        let host = Host::new([Stream::Ends, Stream::Works]);
        watch_until(&host, |h| h.resets.load(Ordering::SeqCst) >= 2);
        assert_eq!(host.events.load(Ordering::SeqCst), 2);
    }

    /// A stream that cannot start for another reason than a transport
    /// without events (babysit cannot be started) is the host's error,
    /// tried again; the list is not polled.
    #[test]
    fn a_stream_that_fails_to_start_is_an_error() {
        let mut host = Host::new([Stream::Works]);
        host.spawn_fails = true;
        let seen = watch_until(&host, |h| h.events.load(Ordering::SeqCst) >= 3);
        assert_eq!(host.lists.load(Ordering::SeqCst), 0);
        assert!(
            matches!(&seen[0], HostEvent::Disconnected(why) if why.contains("spawning babysit events")),
            "{seen:?}"
        );
    }

    /// A host whose stream never worked in this run shows its error at
    /// once, before any grace.
    #[test]
    fn a_host_failing_before_hello_shows_its_error_at_once() {
        let host = Host::new([Stream::Fails(ProcessFailed {
            command: "babysit events".into(),
            code: Some(255),
            stderr: "ssh: Could not resolve hostname h".into(),
        })]);
        let started = Instant::now();
        // The second try comes after the first one's error was sent.
        let seen = watch_until(&host, |h| h.events.load(Ordering::SeqCst) >= 2);
        assert!(started.elapsed() < RECONNECT_GRACE);
        assert!(
            matches!(&seen[0], HostEvent::Disconnected(why) if why.contains("Could not resolve")),
            "{seen:?}"
        );
    }

    /// A current babysit is asked for running sessions only, with cut
    /// command lines; its ended rows are not read unless wanted.
    #[test]
    fn a_host_is_asked_for_running_sessions() {
        let host = Host::new([Stream::Works]);
        let seen = watch_until(&host, |h| h.events.load(Ordering::SeqCst) >= 1);
        assert!(
            seen.iter()
                .any(|e| matches!(e, HostEvent::Snapshot { ended: false, .. })),
            "{seen:?}"
        );
        assert_eq!(host.scopes(), [("events", running())]);
        assert_eq!(running().recent, Some(Duration::from_secs(1)));
        assert_eq!(host.rejected.load(Ordering::SeqCst), 0);
        assert_eq!(host.lists.load(Ordering::SeqCst), 0);
    }

    /// A babysit older than 0.32.0 rejects `--cmd-max`: asked again without
    /// it, the list of its ended rows too.
    #[test]
    fn a_host_without_cmd_max_is_asked_without_it() {
        let host = Host::without_cmd_max(Host::new([Stream::Works]));
        let (want, want_rx) = futures::channel::mpsc::unbounded();
        let mut wanted = false;
        let seen = watch_until_with(&host, &Wake::default(), want_rx, |h| {
            if h.events.load(Ordering::SeqCst) >= 1 && !std::mem::replace(&mut wanted, true) {
                want.unbounded_send(true).unwrap();
            }
            h.lists.load(Ordering::SeqCst) >= 1
        });
        assert_eq!(
            host.scopes(),
            [
                ("events", SessionScope::within(RUNNING_WINDOW)),
                ("list", SessionScope::RECENT)
            ]
        );
        assert_eq!(host.rejected.load(Ordering::SeqCst), 1);
        assert!(seen.iter().any(|e| matches!(e, HostEvent::Ended(_))));
    }

    /// A babysit with `events` but older than 0.28.0 rejects `--recent`:
    /// it streams every session at once, without polling. Its streams are
    /// asked for recent sessions again after one ends (it may have been
    /// upgraded). Its stream holds the ended rows: they are not listed
    /// when wanted.
    #[test]
    fn an_older_host_streams_every_session() {
        let host = Host::without_recent(Host::new([Stream::Ends, Stream::Works]));
        let (want, want_rx) = futures::channel::mpsc::unbounded();
        want.unbounded_send(true).unwrap();
        let seen = watch_until_with(&host, &Wake::default(), want_rx, |h| {
            h.events.load(Ordering::SeqCst) >= 2
        });
        assert_eq!(
            seen.iter()
                .filter(|e| matches!(e, HostEvent::Snapshot { ended: true, .. }))
                .count(),
            2
        );
        assert_eq!(
            host.scopes()
                .into_iter()
                .filter(|(call, _)| *call == "events")
                .collect::<Vec<_>>(),
            [("events", SessionScope::ALL), ("events", SessionScope::ALL)]
        );
        assert_eq!(host.events.load(Ordering::SeqCst), 2);
        assert!(!seen.iter().any(|e| matches!(e, HostEvent::Ended(_))));
    }

    /// A stream that reconnects asks for the sessions changed since the
    /// last one delivered (with a margin), so those that ended meanwhile
    /// come with its snapshot.
    #[test]
    fn a_reconnecting_stream_asks_for_what_changed_since() {
        let host = Host::new([Stream::Ends, Stream::Works]);
        watch_until(&host, |h| h.events.load(Ordering::SeqCst) >= 2);
        // Its ended rows are not wanted: not read.
        assert_eq!(host.lists.load(Ordering::SeqCst), 0);
        let scopes = host.scopes();
        assert_eq!(scopes[0], ("events", running()));
        let again = scopes[1].1;
        let within = again.recent.unwrap();
        assert!(
            within >= RECONNECT_MARGIN && within <= RECONNECT_MARGIN + Duration::from_secs(2),
            "{again:?}"
        );
        assert_eq!(again.cmd_max, Some(CMD_MAX));
        // A gap as long as the list's window asks for that window.
        let long_ago = SystemTime::now() - SessionScope::RECENT_WINDOW;
        assert_eq!(stream_scope(Some(long_ago)), SessionScope::RECENT);
        assert!(SessionScope::RECENT.has_ended());
        assert!(!again.has_ended());
    }

    /// A watcher started again (the engine's `reconnect`) for a host an
    /// earlier one followed: its first stream asks for what changed since
    /// then, as a stream that reconnects does.
    #[test]
    fn a_watcher_started_again_asks_for_what_changed_since() {
        let host = Host::new([Stream::Works]);
        let (_want, want_rx) = futures::channel::mpsc::unbounded();
        let since = SystemTime::now() - Duration::from_secs(30);
        watch_until_from(&host, &Wake::default(), want_rx, Some(since), |h| {
            h.events.load(Ordering::SeqCst) >= 1
        });
        let scopes = host.scopes();
        let first = scopes.iter().find(|(c, _)| *c == "events").unwrap().1;
        let within = first.recent.unwrap();
        assert!(
            within >= Duration::from_secs(30) + RECONNECT_MARGIN
                && within <= Duration::from_secs(33) + RECONNECT_MARGIN,
            "{first:?}"
        );
        assert!(!first.has_ended());
    }

    /// The ended rows are read once, when first wanted, with the list's
    /// window and cut command lines.
    #[test]
    fn ended_rows_are_read_once_when_wanted() {
        let host = Host::new([Stream::Works]);
        let (want, want_rx) = futures::channel::mpsc::unbounded();
        let mut checks = 0;
        let seen = watch_until_with(&host, &Wake::default(), want_rx, |_| {
            checks += 1;
            if checks == 3 || checks == 6 {
                // Gone once they are read.
                let _ = want.unbounded_send(true);
            }
            checks >= 12
        });
        assert_eq!(host.lists.load(Ordering::SeqCst), 1);
        assert_eq!(
            host.scopes(),
            [
                ("events", running()),
                ("list", SessionScope::RECENT.cmd_max(Some(CMD_MAX)))
            ]
        );
        let ended: Vec<_> = seen
            .iter()
            .filter_map(|e| match e {
                HostEvent::Ended(rows) => Some(rows.len()),
                _ => None,
            })
            .collect();
        assert_eq!(ended, [1]);
    }

    /// The ended rows hold only sessions that ended: one that runs is the
    /// stream's to report (its snapshot may not be in yet, or the stream
    /// may be down), and does not show as running for good when the
    /// stream leaves it out.
    #[test]
    fn ended_rows_hold_only_sessions_that_ended() {
        let h = "ts://h";
        let mut s = HostSessions::default();
        s.apply(
            h,
            HostEvent::Ended(vec![row("run", "running"), row("old", "exited")]),
        );
        assert_eq!(ids(&s), pairs(&[("old", "exited")]));
        s.apply(
            h,
            HostEvent::Snapshot {
                rows: vec![row("new", "running")],
                ended: false,
            },
        );
        assert_eq!(ids(&s), pairs(&[("new", "running"), ("old", "exited")]));
        // A list watcher started again keeps only the ended rows it is
        // given.
        let ended = BTreeMap::from([(
            h.to_owned(),
            vec![
                Arc::new(row("run", "running")),
                Arc::new(row("old", "exited")),
            ],
        )]);
        let s = HostSessions::with_stored(BTreeMap::new(), ended);
        assert_eq!(ids(&s), pairs(&[("old", "exited")]));
        assert!(!s.has_ended(h));
    }

    /// A session the stream removes while the host's ended rows are being
    /// read does not come back with them.
    #[test]
    fn a_session_removed_while_the_ended_rows_are_read_stays_removed() {
        let host = Host::new([Stream::Fed]);
        host.hold_list.store(true, Ordering::SeqCst);
        let (want, want_rx) = futures::channel::mpsc::unbounded();
        want.unbounded_send(true).unwrap();
        let mut step = 0;
        let seen = watch_until_with(&host, &Wake::default(), want_rx, |h| {
            step += 1;
            match step {
                1 => {
                    h.feed(SNAPSHOT);
                    false
                }
                _ if h.lists_started.load(Ordering::SeqCst) == 0 => false,
                _ if h.hold_list.load(Ordering::SeqCst) => {
                    h.feed(b"{\"type\":\"removed\",\"id\":\"ended\"}\n");
                    // Once the stream has delivered it.
                    h.hold_list.store(false, Ordering::SeqCst);
                    false
                }
                _ => h.lists.load(Ordering::SeqCst) >= 1 && step > 20,
            }
        });
        assert!(
            seen.iter()
                .any(|e| matches!(e, HostEvent::Removed(id) if id == "ended")),
            "{seen:?}"
        );
        let ended: Vec<_> = seen
            .iter()
            .filter_map(|e| match e {
                HostEvent::Ended(rows) => Some(rows.len()),
                _ => None,
            })
            .collect();
        assert_eq!(ended, [0], "{seen:?}");
    }

    /// A stream that reconnects while the host's ended rows are wanted has
    /// them read again (sessions removed meanwhile go, and those that left
    /// the list's window).
    #[test]
    fn a_reconnect_reads_the_wanted_ended_rows_again() {
        let host = Host::new([Stream::Ends, Stream::Works]);
        let (want, want_rx) = futures::channel::mpsc::unbounded();
        want.unbounded_send(true).unwrap();
        let mut checks = 0;
        let seen = watch_until_with(&host, &Wake::default(), want_rx, |h| {
            if h.lists.load(Ordering::SeqCst) >= 2 {
                checks += 1;
            }
            checks >= 5
        });
        assert_eq!(host.events.load(Ordering::SeqCst), 2);
        assert_eq!(host.lists.load(Ordering::SeqCst), 2);
        assert_eq!(
            seen.iter()
                .filter(|e| matches!(e, HostEvent::Ended(_)))
                .count(),
            2
        );
    }

    /// A stream that reconnects and whose snapshot takes longer than its
    /// window's margin to arrive may leave out sessions that ended: the
    /// host's ended rows are read, though not wanted.
    #[test]
    fn a_slow_reconnect_reads_the_ended_rows() {
        let host = Host::new([Stream::Ends, Stream::Fed]);
        let mut fed_at: Option<Instant> = None;
        let mut fed = false;
        let seen = watch_until(&host, |h| {
            if h.events.load(Ordering::SeqCst) < 2 {
                return false;
            }
            let at = *fed_at.get_or_insert_with(Instant::now);
            if !fed && at.elapsed() > RECONNECT_MARGIN - Duration::from_millis(900) {
                h.feed(SNAPSHOT);
                fed = true;
            }
            h.lists.load(Ordering::SeqCst) >= 1
        });
        assert!(
            seen.iter().any(|e| matches!(e, HostEvent::Ended(_))),
            "{seen:?}"
        );
        assert_eq!(
            host.scopes().last(),
            Some(&("list", SessionScope::RECENT.cmd_max(Some(CMD_MAX))))
        );
    }

    /// A host's list polled meanwhile moves the window of its next stream
    /// on: it asks for what changed since the last poll, not only for the
    /// sessions that have not finished. It is asked with `--cmd-max` again
    /// (its babysit may have been upgraded).
    #[test]
    fn polls_move_the_next_streams_window_on() {
        let no_events = || {
            Stream::Fails(ProcessFailed {
                command: "babysit events".into(),
                code: Some(2),
                stderr:
                    "error: unrecognized subcommand 'events'\n\nUsage: babysit [OPTIONS] <COMMAND>"
                        .into(),
            })
        };
        let host = Host::new([no_events(), no_events(), no_events(), Stream::Works]);
        watch_until(&host, |h| h.events.load(Ordering::SeqCst) >= 4);
        let events: Vec<SessionScope> = host
            .scopes()
            .into_iter()
            .filter(|(call, _)| *call == "events")
            .map(|(_, s)| s)
            .collect();
        let last = *events.last().unwrap();
        let within = last.recent.unwrap();
        assert!(
            within >= RECONNECT_MARGIN && within <= RECONNECT_MARGIN + Duration::from_secs(2),
            "{events:?}"
        );
        assert_eq!(last.cmd_max, Some(CMD_MAX));
    }

    /// A transport whose stream cannot start (no events) is polled with
    /// `--cmd-max`: only a usage error says the host does not take it.
    #[test]
    fn a_stream_that_cannot_start_keeps_cmd_max() {
        let mut host = Host::new([Stream::Works]);
        host.no_events = true;
        watch_until(&host, |h| h.lists.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            host.scopes()[0],
            ("list", SessionScope::RECENT.cmd_max(Some(CMD_MAX)))
        );
        assert_eq!(host.rejected.load(Ordering::SeqCst), 0);
    }

    /// A babysit older than 0.28.0 rejects the ended rows' `--recent`:
    /// they are not listed for every session while its stream (asked for
    /// every session too) has not delivered its snapshot, which holds
    /// them.
    #[test]
    fn an_older_host_waits_for_its_stream_before_listing_every_session() {
        let host = Host::without_recent(Host::new([Stream::Fed]));
        let (want, want_rx) = futures::channel::mpsc::unbounded();
        want.unbounded_send(true).unwrap();
        let mut checks = 0;
        let seen = watch_until_with(&host, &Wake::default(), want_rx, |h| {
            checks += 1;
            if checks == 10 {
                h.feed(SNAPSHOT);
            }
            checks >= 15
        });
        assert!(
            !host.scopes().iter().any(|(call, _)| *call == "list"),
            "{:?}",
            host.scopes()
        );
        assert!(!seen.iter().any(|e| matches!(e, HostEvent::Ended(_))));
        assert!(
            seen.iter()
                .any(|e| matches!(e, HostEvent::Snapshot { ended: true, .. })),
            "{seen:?}"
        );
    }
}
