//! The events a window waits for, bounded. A window takes them on its main
//! thread; while that is busy, or the app is in the background, the engine
//! goes on. A window that fell behind gets one snapshot of the current
//! state in place of the patches it missed: it applies all that waits as
//! one batch anyway, so it never sees the states between.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures::Stream;
use futures::channel::mpsc;

use super::protocol::{Event, Op};

/// How many events wait for a window at most.
pub(super) const MAX_EVENTS: usize = 64;
/// No more events wait once their patches hold this many list items.
const MAX_ITEMS: usize = 5000;

#[derive(Debug, Default)]
struct Waiting {
    events: usize,
    items: usize,
    /// Patches were left out since: a snapshot has to follow.
    behind: bool,
}

/// What waits for one window: its engine's side and its own share it.
#[derive(Debug, Clone, Default)]
pub(super) struct Backlog(Arc<Mutex<Waiting>>);

fn items(event: &Event) -> usize {
    let Event::Patch { ops, .. } = event else {
        return 0;
    };
    ops.iter()
        .map(|op| match op {
            Op::Splice { insert, .. } => insert.len(),
            Op::Set { value, .. } => value.as_array().map_or(1, Vec::len),
            Op::Remove { .. } => 1,
        })
        .sum()
}

impl Backlog {
    /// Counts `patch`, about to be sent. False: too much waits, so it must
    /// not be sent, and nor must any other until [`Self::caught_up`].
    pub(super) fn admit(&self, patch: &Event) -> bool {
        let mut w = self.0.lock().unwrap();
        w.behind |= w.events >= MAX_EVENTS || w.items >= MAX_ITEMS;
        if !w.behind {
            w.events += 1;
            w.items += items(patch);
        }
        !w.behind
    }

    /// Whether a snapshot has to be sent now: patches were left out, and
    /// the window took all that waited. The snapshot is counted.
    pub(super) fn caught_up(&self) -> bool {
        let mut w = self.0.lock().unwrap();
        let now = w.behind && w.events == 0;
        if now {
            w.behind = false;
            w.events = 1;
        }
        now
    }

    /// The window took `event`. True when it took the last one and is
    /// behind.
    fn took(&self, event: &Event) -> bool {
        let mut w = self.0.lock().unwrap();
        w.events = w.events.saturating_sub(1);
        w.items = w.items.saturating_sub(items(event));
        w.behind && w.events == 0
    }
}

/// The events of a window's subscription
/// ([`super::EngineHandle::window_events`]).
pub struct WindowEvents {
    pub(super) rx: mpsc::UnboundedReceiver<Event>,
    pub(super) backlog: Backlog,
    /// Asks the engine for the snapshot.
    pub(super) ask: Box<dyn Fn() + Send>,
}

impl WindowEvents {
    /// The next event, if one waits.
    pub fn try_next(&mut self) -> Option<Event> {
        let event = self.rx.try_recv().ok()?;
        self.took(&event);
        Some(event)
    }

    fn took(&self, event: &Event) {
        if self.backlog.took(event) {
            (self.ask)();
        }
    }
}

/// Events that do not come from an engine, so nothing bounds them.
impl From<mpsc::UnboundedReceiver<Event>> for WindowEvents {
    fn from(rx: mpsc::UnboundedReceiver<Event>) -> Self {
        Self {
            rx,
            backlog: Backlog::default(),
            ask: Box::new(|| {}),
        }
    }
}

impl Stream for WindowEvents {
    type Item = Event;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Event>> {
        let event = std::task::ready!(Pin::new(&mut self.rx).poll_next(cx));
        if let Some(event) = &event {
            self.took(event);
        }
        Poll::Ready(event)
    }
}
