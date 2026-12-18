//! What the session drivers share, whatever the session runs: the attached
//! driver ([`crate::agent::run_attached`]) and the read-only one ([`crate::tail`])
//! differ in what they read with and how they apply what they read; how a
//! stream's end is reported, how they pause before the next one and how a
//! session's end is read to its last byte is the same.
//!
//! Nothing here knows an agent's format: a driver reports [`Event`]s, which
//! the caller's update type is made from (`From<Event>`).

use std::future::Future;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use anyhow::{Context as _, Result};
use futures::channel::mpsc::UnboundedReceiver;
use futures::channel::oneshot;
use futures::future::{FutureExt as _, LocalBoxFuture};
use futures::{AsyncReadExt as _, StreamExt as _};
use schemars::JsonSchema;
use serde::Serialize;

use crate::tail::{finish_log, open_log};
use crate::transport::{LogFilter, SessionRef, SessionState, SessionStatus, Transport};
use crate::wake::Wake;

/// How serious a notice is: of a transcript (`notice` items) or of an
/// action (`$.deck.notice`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

/// The connection to the open session, as reported by the driver.
#[derive(Debug, Clone, PartialEq)]
pub enum ConnState {
    /// Checking the session and attaching, before the transcript is live.
    Connecting,
    /// Attached again after a reconnect, and the attachment works (the
    /// first time is reported by the driver's own update).
    Live,
    /// The attachment ended while the session runs; attaching again from
    /// `offset`.
    Reconnecting { offset: u64 },
    /// The session is no longer running.
    Exited(SessionStatus),
    /// The driver gave up (an attach or a log could not start). A failing
    /// `status` is asked again, never given up on.
    Error(String),
}

/// `exited, exit code 0`-style description of a stopped session.
pub fn exit_text(s: &SessionStatus) -> String {
    let state = match &s.state {
        SessionState::Running => "running".to_owned(),
        SessionState::Stopped(s) => s.clone(),
    };
    let code = s
        .exit_code
        .map(|c| format!(", exit code {c}"))
        .unwrap_or_default();
    format!("{state}{code}")
}

/// What a driver reports, in any session format.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The connection state changed.
    State(ConnState),
    Notice {
        level: NoticeLevel,
        text: String,
    },
    /// How the connection is doing while it does not work yet (a retry,
    /// a step of a reconnect): shown in the session's header, not its
    /// transcript, until it is live again.
    Status(String),
    /// A read-only view started reading at byte `start` of `output_bytes`.
    /// The connection is live from here on.
    Tail {
        start: u64,
        output_bytes: u64,
    },
    /// A line as read (without its LF), from offset `start` of the output
    /// to `end` (after its LF), for the caller's format to parse.
    Line {
        bytes: Vec<u8>,
        start: u64,
        end: u64,
    },
    /// A plain-text line of a process's Log view (escapes stripped),
    /// starting at offset `start` of the output.
    LogLine {
        text: String,
        start: u64,
    },
    /// Stream offset after the bytes behind the preceding events.
    Offset(u64),
}

/// How long the commands an attachment starts with may go unanswered
/// before they are written again on it (the deck driver's watchdog).
/// (Long in unit tests, whose fake attachments never answer; the watchdog's
/// own tests set their timing.)
pub(crate) const SYNC_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(3600)
} else {
    APP_SYNC_TIMEOUT
};
/// [`SYNC_TIMEOUT`] in the app.
pub(crate) const APP_SYNC_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long the commands written again may go unanswered before the deck
/// driver attaches again: longer than [`SYNC_TIMEOUT`], so a network whose
/// round trip takes a few seconds still proves its attachment instead of
/// replacing it again and again (a connection that is gone the transport's
/// keepalive ends).
pub(crate) const REATTACH_TIMEOUT: Duration = Duration::from_secs(6);

/// A driver's timers: real ones, or a test's.
#[derive(Clone)]
pub(crate) struct Timing {
    sleep: Rc<dyn Fn(Duration) -> LocalBoxFuture<'static, ()>>,
    /// See [`SYNC_TIMEOUT`].
    pub(crate) sync_timeout: Duration,
    /// See [`REATTACH_TIMEOUT`].
    pub(crate) reattach_timeout: Duration,
    /// Ends the pauses before trying again after a failure ([`Self::retry`]).
    wake: Wake,
}

impl Timing {
    pub(crate) fn real(wake: Wake) -> Self {
        Self {
            sleep: Rc::new(|d| {
                async move {
                    async_io::Timer::after(d).await;
                }
                .boxed_local()
            }),
            sync_timeout: SYNC_TIMEOUT,
            reattach_timeout: REATTACH_TIMEOUT,
            wake,
        }
    }

    pub(crate) fn sleep(&self, d: Duration) -> LocalBoxFuture<'static, ()> {
        (self.sleep)(d)
    }

    /// The pause before trying again after a failure: `d`, or less when
    /// the wake says the network may work again meanwhile (after this
    /// call).
    pub(crate) fn retry(&self, d: Duration) -> LocalBoxFuture<'static, ()> {
        let woken = self.wake.listen();
        let timer = self.sleep(d);
        async move {
            futures::future::select(timer, woken).await;
        }
        .boxed_local()
    }
}

/// Told by the engine that the session's list row no longer runs (e.g. it
/// is `dead`: its owner died, while `babysit status` still says running).
/// The driver then stops waiting for output and reports
/// [`ConnState::Exited`] with this status. A dropped sender means nothing.
pub type EndSignal = oneshot::Receiver<SessionStatus>;

/// The status an [`EndSignal`] delivers; pending forever when its sender is
/// dropped without sending.
pub(crate) async fn ended(end: EndSignal) -> SessionStatus {
    match end.await {
        Ok(s) => s,
        Err(_) => futures::future::pending().await,
    }
}

/// The first pause before the first `status` is asked again, doubling to
/// [`RETRY_MAX`].
const STATUS_RETRY: Duration = Duration::from_secs(1);

/// The first pause before attaching again, after an attach that read
/// something.
pub(crate) const RETRY_MIN: Duration = Duration::from_millis(300);
/// The longest pause between attaches that read nothing (and between
/// tries of the first `status`): short, so the session connects again
/// within the half minute a train stands in a station.
pub(crate) const RETRY_MAX: Duration = Duration::from_secs(5);

/// The next pause before reconnecting: short after progress, doubling (up
/// to [`RETRY_MAX`]) while connections end without output.
pub(crate) fn next_delay(previous: Duration, progressed: bool) -> Duration {
    if progressed {
        RETRY_MIN
    } else {
        (previous * 2).clamp(RETRY_MIN, RETRY_MAX)
    }
}

/// The first `status` of a session, asked again for as long as the driver
/// runs (the session is open): from [`STATUS_RETRY`], doubling to
/// [`RETRY_MAX`], sooner when the wake says the network may work again.
/// The first failure is reported as a notice, not every one.
pub(crate) async fn status_with_retries<T: Transport>(
    transport: &T,
    session: &SessionRef,
    send: &impl Fn(Event),
    timing: &Timing,
) -> SessionStatus {
    let mut delay = STATUS_RETRY;
    let mut told = false;
    loop {
        match transport.status(session).await {
            Ok(s) => return s,
            Err(e) => {
                if !std::mem::replace(&mut told, true) {
                    send(Event::Status(format!("status failed, retrying: {e:#}")));
                }
                timing.retry(delay).await;
                delay = (delay * 2).min(RETRY_MAX);
            }
        }
    }
}

/// What the engine was last told about a driver's connection, and the
/// pause before the next stream.
pub(crate) struct Link {
    /// The engine shows the connection as live (after the driver said so),
    /// and no outage was reported since.
    live: bool,
    /// The engine shows [`ConnState::Reconnecting`] (reported, or a kept
    /// transcript shown before its driver resumed it), and no stream has
    /// worked since.
    reconnecting: bool,
    /// A failed `status` was reported in this outage.
    status_failed: bool,
    delay: Duration,
}

impl Link {
    /// A connection the engine shows as connecting, or as reconnecting.
    pub(crate) fn new(reconnecting: bool) -> Self {
        Self {
            live: false,
            reconnecting,
            status_failed: false,
            delay: RETRY_MIN,
        }
    }

    /// The current stream proved to work: it read something. True when the
    /// engine shows an outage, which the caller ends with the update that
    /// fits (and [`Link::set_live`] when that says live).
    pub(crate) fn proved(&mut self) -> bool {
        self.status_failed = false;
        std::mem::take(&mut self.reconnecting)
    }

    /// The engine was told that the connection is live.
    pub(crate) fn set_live(&mut self) {
        self.live = true;
        self.reconnecting = false;
    }

    /// The engine was told that the driver starts over
    /// ([`ConnState::Connecting`]).
    pub(crate) fn set_connecting(&mut self) {
        self.live = false;
        self.reconnecting = false;
    }

    /// A stream ended while the session runs (its `status` said so, or
    /// failed with `status_error`): reports the outage once, when the
    /// engine showed the connection as live, and the first failed `status`
    /// of the outage. Returns the pause before the next stream:
    /// [`RETRY_MIN`] after progress, backing off to [`RETRY_MAX`] while
    /// streams end without output, at least 2 s after a failed `status`.
    pub(crate) fn lost(
        &mut self,
        offset: u64,
        progressed: bool,
        status_error: Option<&anyhow::Error>,
        send: impl Fn(Event),
    ) -> Duration {
        self.delay = next_delay(self.delay, progressed);
        if self.live {
            self.live = false;
            self.reconnecting = true;
            send(Event::State(ConnState::Reconnecting { offset }));
        }
        let Some(e) = status_error else {
            return self.delay;
        };
        if !self.status_failed {
            self.status_failed = true;
            send(Event::Status(format!("status failed, retrying: {e:#}")));
        }
        self.delay.max(Duration::from_secs(2))
    }
}

/// A command that arrives while a driver cannot write it: refused, never
/// queued.
pub(crate) trait Refuse {
    fn refuse(self);
}

/// How a pause between streams ended.
pub(crate) enum Pause {
    Elapsed,
    Closed,
    Ended(SessionStatus),
}

/// Waits `delay` (less when the wake says the network may work again, see
/// [`Timing::retry`]) or until `end` fires, refusing `commands` meanwhile
/// (and ending when they close).
pub(crate) async fn pause<C: Refuse>(
    delay: Duration,
    timing: &Timing,
    mut commands: Option<&mut UnboundedReceiver<C>>,
    end: &mut (impl Future<Output = SessionStatus> + Unpin),
) -> Pause {
    let mut timer = timing.retry(delay);
    futures::future::poll_fn(|cx| {
        if let Poll::Ready(s) = end.poll_unpin(cx) {
            return Poll::Ready(Pause::Ended(s));
        }
        if timer.poll_unpin(cx).is_ready() {
            return Poll::Ready(Pause::Elapsed);
        }
        if let Some(commands) = commands.as_deref_mut() {
            while let Poll::Ready(c) = commands.poll_next_unpin(cx) {
                match c {
                    Some(c) => c.refuse(),
                    None => return Poll::Ready(Pause::Closed),
                }
            }
        }
        Poll::Pending
    })
    .await
}

/// No commands: a read-only driver's [`pause`].
pub(crate) enum NoCommand {}

impl Refuse for NoCommand {
    fn refuse(self) {
        match self {}
    }
}

/// Reads the session's output from `since` to its current end without
/// following (`babysit log`, read-only, leaving out what `filter` says
/// when the host's babysit can: see [`crate::tail::open_log`]), handing
/// each chunk to `each`; false from `each` stops reading (the view went
/// away) and is returned. Fails when the output could not be read whole.
///
/// A session that ended may have output that its stream had not delivered
/// yet: the news of the end (the list row, or `status`) comes on another
/// stream. The drivers read it with this before they report the end.
pub(crate) async fn read_rest<T: Transport>(
    transport: &T,
    session: &SessionRef,
    since: u64,
    filter: &LogFilter,
    mut each: impl FnMut(&[u8]) -> bool,
) -> Result<bool> {
    let mut filter = *filter;
    let mut log = open_log(transport, session, since, false, &filter)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut delivered = false;
    loop {
        match log.stream.reader.read(&mut buf).await {
            Ok(0) => {
                if finish_log(transport, session, &mut log, delivered).await? {
                    return Ok(true);
                }
                // Rejected before any output: the same with fewer flags.
                filter = log.fewer(&filter);
                log = open_log(transport, session, since, false, &filter)?;
            }
            Ok(n) => {
                delivered = true;
                if !each(&buf[..n]) {
                    return Ok(false);
                }
            }
            Err(e) => return Err(e).context("reading the output"),
        }
    }
}

/// The session ended with status `s`, after `offset` bytes of its output
/// were read.
pub(crate) fn exited(s: SessionStatus, offset: u64) -> Event {
    Event::State(ConnState::Exited(SessionStatus {
        output_bytes: offset,
        ..s
    }))
}

/// The notice for output after the end that could not be read.
pub(crate) fn rest_unread(e: &anyhow::Error) -> Event {
    Event::Notice {
        level: NoticeLevel::Warning,
        text: format!("the rest of the output could not be read: {e:#}"),
    }
}

/// Test timers shared by the drivers' tests.
#[cfg(test)]
pub(crate) mod testing {
    use std::cell::RefCell;

    use super::*;

    /// Timers that fire when the test advances the time.
    #[derive(Clone, Default)]
    pub(crate) struct Clock(Rc<RefCell<ClockState>>);

    #[derive(Default)]
    struct ClockState {
        now: Duration,
        timers: Vec<(Duration, oneshot::Sender<()>)>,
    }

    impl Clock {
        /// The driver timing of this clock, with `sync_timeout` for the
        /// watchdog's first step (its second is the app's) and `wake`.
        pub(crate) fn timing(&self, sync_timeout: Duration, wake: Wake) -> Timing {
            let clock = self.clone();
            Timing {
                sleep: Rc::new(move |d| {
                    let (tx, rx) = oneshot::channel();
                    let mut s = clock.0.borrow_mut();
                    let at = s.now + d;
                    s.timers.push((at, tx));
                    async move {
                        let _ = rx.await;
                    }
                    .boxed_local()
                }),
                sync_timeout,
                reattach_timeout: REATTACH_TIMEOUT,
                wake,
            }
        }

        /// Moves the time on by `d`, firing the timers due.
        pub(crate) fn advance(&self, d: Duration) {
            let due: Vec<_> = {
                let mut s = self.0.borrow_mut();
                s.now += d;
                let now = s.now;
                let (due, rest) = std::mem::take(&mut s.timers)
                    .into_iter()
                    .partition(|(at, _)| *at <= now);
                s.timers = rest;
                due
            };
            for (_, tx) in due {
                let _ = tx.send(());
            }
        }
    }

    #[test]
    fn reconnect_delay_backs_off_without_progress() {
        let mut d = RETRY_MIN;
        let mut seen = Vec::new();
        for _ in 0..10 {
            d = next_delay(d, false);
            seen.push(d);
        }
        assert_eq!(seen[0], RETRY_MIN * 2);
        assert!(seen.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(*seen.last().unwrap(), RETRY_MAX);
        assert_eq!(next_delay(RETRY_MAX, true), RETRY_MIN);
    }
}
