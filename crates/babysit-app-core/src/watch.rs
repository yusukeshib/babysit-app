//! The session list kept current with `babysit events` (one stream per
//! host) instead of polling `babysit list --all-hosts` (5 MB every 5 s for
//! about 5,000 sessions).
//!
//! `babysit events` prints `hello`, a `snapshot` of the host's sessions,
//! then `changed` (a whole session row) and `removed` (an id) as the
//! registry changes. [`HostSessions`] applies those lines; [`watch_host`]
//! follows one host and reconnects when its stream ends.
//!
//! Only recent sessions are asked for ([`SessionScope::Recent`]: unfinished
//! ones and those changed within a day), not a host's whole history. A
//! babysit older than 0.28.0 rejects that command line and is asked for
//! every session instead. A host whose babysit rejects the `events`
//! command line even so (an older babysit) has its list polled instead,
//! and `events` tried again from time to time.
//!
//! The pauses before a host is tried again after a failure end early when
//! the engine's [`Wake`] says the network may work again; the polls of a
//! host that answers keep their interval.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::AsyncReadExt as _;
use futures::channel::mpsc::UnboundedSender;
use serde_json::Value;

use crate::framing::Framer;
use crate::transport::{ProcessFailed, SessionInfo, SessionScope, Transport};
use crate::wake::Wake;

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
/// How long a host without `babysit events` is polled before `events` is
/// tried again (its babysit may have been upgraded). (Short in tests.)
const EVENTS_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(60)
};

/// What a host's event stream said.
#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    /// Every session of the host (replaces what was known).
    Snapshot(Vec<SessionInfo>),
    Changed(Box<SessionInfo>),
    Removed(String),
    /// The stream ended or could not start; the last rows are kept.
    Disconnected(String),
    /// The stream of a host whose stream worked in this run ended: it
    /// reconnects. The list is not followed meanwhile, but no error shows
    /// (a [`HostEvent::Disconnected`] with [`RECONNECTING`] follows after
    /// [`RECONNECT_GRACE`] if it is still down).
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
            Value::Array(rows) => Some(HostEvent::Snapshot(
                rows.into_iter().filter_map(row).collect(),
            )),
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
#[derive(Debug, Clone, Default)]
pub struct HostSessions {
    hosts: BTreeMap<String, BTreeMap<String, Arc<SessionInfo>>>,
    /// Hosts whose stream is down, with why.
    pub errors: BTreeMap<String, String>,
    /// Hosts reconnecting after their stream worked in this run (see
    /// [`HostEvent::Reconnecting`]): not followed, no error shown.
    reconnecting: BTreeSet<String>,
    /// Hosts whose rows were kept from an earlier run (the app's store)
    /// and have not been replaced by a snapshot of this one: shown, but
    /// not reported (see [`Self::with_stored`]).
    stored: BTreeSet<String>,
}

impl HostSessions {
    /// Starts with the rows `stored` keeps from an earlier run, by host:
    /// they show until the host's first snapshot replaces them, and do not
    /// count as the host's report ([`Self::reported`]) or as a followed
    /// list ([`Self::any_connected`]).
    pub fn with_stored(stored: BTreeMap<String, Vec<Arc<SessionInfo>>>) -> Self {
        let mut out = Self::default();
        for (host, rows) in stored {
            out.stored.insert(host.clone());
            let rows = rows.into_iter().map(|r| (r.id.clone(), r)).collect();
            out.hosts.insert(host, rows);
        }
        out
    }

    /// Applies an event of `host`; returns whether the rows changed.
    pub fn apply(&mut self, host: &str, event: HostEvent) -> bool {
        match event {
            HostEvent::Snapshot(rows) => {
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
                self.hosts.insert(host.to_owned(), new);
                changed
            }
            HostEvent::Changed(s) => {
                let rows = self.hosts.entry(host.to_owned()).or_default();
                if rows.get(&s.id).is_some_and(|o| **o == *s) {
                    return false;
                }
                rows.insert(s.id.clone(), Arc::new(*s));
                true
            }
            HostEvent::Removed(id) => self
                .hosts
                .get_mut(host)
                .is_some_and(|r| r.remove(&id).is_some()),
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

    /// Forgets `host` (it left the host set); returns whether rows went.
    pub fn remove_host(&mut self, host: &str) -> bool {
        self.errors.remove(host);
        self.reconnecting.remove(host);
        self.stored.remove(host);
        self.hosts.remove(host).is_some_and(|r| !r.is_empty())
    }

    /// All rows (any order; the sidebar sorts them), shared.
    pub fn rows(&self) -> Vec<Arc<SessionInfo>> {
        self.hosts
            .values()
            .flat_map(|r| r.values().cloned())
            .collect()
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

/// Whether `e` is babysit rejecting the command line ([`ProcessFailed`]).
fn is_usage_error(e: &anyhow::Error) -> bool {
    e.downcast_ref::<ProcessFailed>()
        .is_some_and(ProcessFailed::is_usage_error)
}

/// How one `babysit events` stream of a host ended.
enum StreamEnd {
    /// The receiver went away.
    Closed,
    /// The stream ended, after `hello` or not, for `why`.
    Ended { hello: bool, why: String },
    /// The host's babysit rejected the command line: it has no `events`
    /// (or not its arguments). Or the transport has no events.
    Unsupported,
}

/// Follows `host`'s `babysit events` until the receiver goes away,
/// reconnecting after a pause whenever the stream ends (backing off while
/// it ends before `hello`). A stream that fails before `hello` is a host
/// that is down or unreachable, unless babysit there rejected the command
/// line (or the transport has no events). Such a host is asked for every
/// session at once if it was asked for recent ones (a babysit older than
/// 0.28.0); if it rejects that too, it has no `events`, and its list is
/// polled every [`LIST_POLL_INTERVAL`], with `events` tried again every
/// [`EVENTS_RETRY`]. `wake` ends the pause after a stream that ended early.
pub async fn watch_host<T: Transport>(
    transport: &T,
    host: String,
    events: UnboundedSender<(String, HostEvent)>,
    wake: &Wake,
) {
    let send = |e: HostEvent| events.unbounded_send((host.clone(), e)).is_ok();
    let mut delay = RETRY;
    // Each falls back to every session once the host rejects `--recent`.
    let mut events_scope = SessionScope::Recent;
    let mut list_scope = SessionScope::Recent;
    // Its stream worked in this run (`hello`): an end is a reconnect.
    let mut worked = false;
    // While a host whose stream worked is down: since when (cleared by
    // the next `hello`), and whether the list says so yet.
    let down = Cell::new(None::<Instant>);
    let told = Cell::new(false);
    let hello = || {
        down.set(None);
        told.set(false);
    };
    loop {
        let attempt = follow_events(transport, &host, events_scope, &send, &hello);
        match with_grace(attempt, &down, &told, &send).await {
            StreamEnd::Closed => return,
            StreamEnd::Ended { hello, why } => {
                if hello {
                    delay = RETRY;
                    // babysit ends its streams when it is upgraded: the
                    // new one may take `--recent`.
                    events_scope = SessionScope::Recent;
                }
                worked |= hello;
                let sent = if worked {
                    // Routine: shown only if it lasts (see `with_grace`).
                    eprintln!("babysit-app: {host}: {why}; reconnecting");
                    if down.get().is_none() {
                        down.set(Some(Instant::now()));
                        send(HostEvent::Reconnecting)
                    } else {
                        true
                    }
                } else {
                    send(HostEvent::Disconnected(why))
                };
                if !sent {
                    return;
                }
                with_grace(wake.sleep(delay), &down, &told, &send).await;
                if !hello {
                    delay = (delay * 2).min(MAX_RETRY);
                }
            }
            StreamEnd::Unsupported if events_scope == SessionScope::Recent => {
                events_scope = SessionScope::All;
            }
            StreamEnd::Unsupported => {
                if !poll_host(transport, &host, &mut list_scope, &send, wake).await {
                    return;
                }
                // The babysit there may have been upgraded meanwhile.
                events_scope = SessionScope::Recent;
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

/// Reads one `babysit events` stream of `host` until it ends, sending what
/// it says.
async fn follow_events<T: Transport>(
    transport: &T,
    host: &str,
    scope: SessionScope,
    send: &impl Fn(HostEvent) -> bool,
    on_hello: &impl Fn(),
) -> StreamEnd {
    // A transport without events says so here.
    let mut stream = match transport.events(host, scope) {
        Ok(stream) => stream,
        Err(_) => return StreamEnd::Unsupported,
    };
    let mut hello = false;
    let mut framer = Framer::new(0);
    let mut buf = vec![0u8; 64 * 1024];
    let why = loop {
        match stream.reader.read(&mut buf).await {
            Ok(0) => break "event stream ended".to_owned(),
            Err(e) => break format!("event stream failed: {e}"),
            Ok(n) => {
                for frame in framer.push(&buf[..n]) {
                    match parse_event(host, &frame.bytes) {
                        Some(HostEvent::Hello) => {
                            hello = true;
                            on_hello();
                        }
                        Some(e) => {
                            if !send(e) {
                                return StreamEnd::Closed;
                            }
                        }
                        None => {}
                    }
                }
            }
        }
    };
    match stream.guard.finish().await {
        Ok(()) => StreamEnd::Ended { hello, why },
        Err(e) if !hello && is_usage_error(&e) => StreamEnd::Unsupported,
        Err(e) => StreamEnd::Ended {
            hello,
            why: format!("{why}: {e:#}"),
        },
    }
}

/// Polls `babysit list` of `host` for the sessions in `scope`, at once and
/// then every [`LIST_POLL_INTERVAL`] (backing off while it fails, a pause
/// `wake` ends), for [`EVENTS_RETRY`]; false when the receiver went away.
/// A host that rejects recent sessions is asked for every session from
/// then on.
async fn poll_host<T: Transport>(
    transport: &T,
    host: &str,
    scope: &mut SessionScope,
    send: &impl Fn(HostEvent) -> bool,
    wake: &Wake,
) -> bool {
    let until = Instant::now() + EVENTS_RETRY;
    let mut delay = LIST_POLL_INTERVAL;
    loop {
        let (event, failed) = match transport.list(host, *scope).await {
            Ok(rows) => {
                delay = LIST_POLL_INTERVAL;
                (HostEvent::Snapshot(rows), false)
            }
            Err(e) if *scope == SessionScope::Recent && is_usage_error(&e) => {
                *scope = SessionScope::All;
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
        let Some(HostEvent::Snapshot(rows)) = parse_event("ts://h", snap) else {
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

    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::Result;
    use futures::future::{Either, FutureExt as _, select};

    use crate::transport::{
        Attachment, LogStream, RunSpec, SessionRef, SessionStatus, StreamGuard,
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
    }

    /// What an older babysit says to `--recent`.
    fn rejects_recent(command: &str) -> ProcessFailed {
        ProcessFailed {
            command: command.into(),
            code: Some(2),
            stderr: "error: unexpected argument '--recent' found\n\nUsage: babysit list [OPTIONS]"
                .into(),
        }
    }

    /// A host whose `events` streams do what `streams` says, in order (the
    /// last one again and again). Without `recent` (a babysit older than
    /// 0.28.0) it rejects [`SessionScope::Recent`] before anything else.
    struct Host {
        recent: bool,
        streams: Mutex<VecDeque<Stream>>,
        /// Calls that were not rejected for `--recent`.
        events: AtomicUsize,
        lists: AtomicUsize,
        /// Calls rejected for `--recent`.
        rejected: AtomicUsize,
        /// The scope of every call that was not rejected for `--recent`.
        scopes: Mutex<Vec<(&'static str, SessionScope)>>,
    }

    impl Host {
        fn new(streams: impl IntoIterator<Item = Stream>) -> Self {
            Self {
                recent: true,
                streams: Mutex::new(streams.into_iter().collect()),
                events: AtomicUsize::new(0),
                lists: AtomicUsize::new(0),
                rejected: AtomicUsize::new(0),
                scopes: Mutex::new(Vec::new()),
            }
        }

        /// A babysit older than 0.28.0.
        fn without_recent(mut self) -> Self {
            self.recent = false;
            self
        }

        /// Whether a call in `scope` is rejected for `--recent`; records it.
        fn rejects(&self, call: &'static str, scope: SessionScope) -> bool {
            if scope == SessionScope::Recent && !self.recent {
                self.rejected.fetch_add(1, Ordering::SeqCst);
                return true;
            }
            self.scopes.lock().unwrap().push((call, scope));
            false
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
            if self.rejects("events", scope) {
                return Ok(LogStream {
                    reader: Box::pin(futures::io::Cursor::new(Vec::new())),
                    guard: Box::new(Fails(rejects_recent("babysit events"))),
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
            })
        }
        async fn list(&self, _: &str, scope: SessionScope) -> Result<Vec<SessionInfo>> {
            if self.rejects("list", scope) {
                return Err(rejects_recent("babysit").into());
            }
            self.lists.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
        async fn hosts(&self, _known: &[String]) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
        async fn run(&self, _: &RunSpec) -> Result<SessionRef> {
            anyhow::bail!("not here")
        }
        async fn kill(&self, _: &SessionRef) -> Result<()> {
            Ok(())
        }
    }

    /// Runs `watch_host` on `host` until `done` holds (checked every 20 ms,
    /// for at most 5 s); returns the events it sent.
    fn watch_until(host: &Host, done: impl FnMut(&Host) -> bool) -> Vec<HostEvent> {
        watch_until_with(host, &Wake::default(), done)
    }

    /// [`watch_until`] with `wake`.
    fn watch_until_with(
        host: &Host,
        wake: &Wake,
        mut done: impl FnMut(&Host) -> bool,
    ) -> Vec<HostEvent> {
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let watch = watch_host(host, "ts://h".into(), tx, wake).boxed_local();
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
        watch_until_with(&host, &wake, |h| {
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
        watch_until_with(&host, &wake, |_| {
            wake.notify();
            checks += 1;
            checks >= 10
        });
        assert_eq!(host.events.load(Ordering::SeqCst), 1);
    }

    /// A babysit without `events` (a usage error) has its list polled, and
    /// `events` tried again later: once it says `hello`, polling stops.
    /// Being older than 0.28.0, it is asked for every session.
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
        watch_until(&host, |h| {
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
            host.scopes().iter().all(|(_, s)| *s == SessionScope::All),
            "{:?}",
            host.scopes()
        );
        // `events --recent` before each `events`, and `list --recent` once:
        // the list falls back for good.
        assert_eq!(host.rejected.load(Ordering::SeqCst), 3);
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
    /// before `hello`) says it reconnects, once, without the raw reason.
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
        let started = Instant::now();
        let seen = watch_until(&host, |_| started.elapsed() > RECONNECT_GRACE * 3);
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

    /// A current babysit is asked for recent sessions only.
    #[test]
    fn a_host_is_asked_for_recent_sessions() {
        let host = Host::new([Stream::Works]);
        let seen = watch_until(&host, |h| h.events.load(Ordering::SeqCst) >= 1);
        assert!(seen.iter().any(|e| matches!(e, HostEvent::Snapshot(_))));
        assert_eq!(host.scopes(), [("events", SessionScope::Recent)]);
        assert_eq!(host.rejected.load(Ordering::SeqCst), 0);
    }

    /// A babysit with `events` but older than 0.28.0 rejects `--recent`:
    /// it streams every session at once, without polling. Its streams are
    /// asked for recent sessions again after one ends (it may have been
    /// upgraded).
    #[test]
    fn an_older_host_streams_every_session() {
        let host = Host::without_recent(Host::new([Stream::Ends, Stream::Works]));
        let seen = watch_until(&host, |h| h.events.load(Ordering::SeqCst) >= 2);
        assert_eq!(
            seen.iter()
                .filter(|e| matches!(e, HostEvent::Snapshot(_)))
                .count(),
            2
        );
        assert_eq!(
            host.scopes(),
            [("events", SessionScope::All), ("events", SessionScope::All)]
        );
        assert_eq!(host.rejected.load(Ordering::SeqCst), 2);
        assert_eq!(host.lists.load(Ordering::SeqCst), 0);
    }
}
