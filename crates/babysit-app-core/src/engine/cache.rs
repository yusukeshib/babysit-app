//! The transcripts of deck sessions switched away from, to show them again
//! at once when they are reopened and resume them from where they stopped
//! (see [`crate::agent::run_attached`]) instead of reading their end
//! again.
//!
//! Only synced transcripts of deck sessions that run, whose dialogs were
//! reported (a resumed transcript never reads the output before its
//! offset), are kept, the last [`CAPACITY`] switched away from, or only
//! the last [`CAPACITY_OVER_MIRRORS`] when the engine keeps a store: its
//! mirrors ([`super::mirror`]) keep the sources of the last 20 sessions on
//! disk, from which a transcript is rebuilt at once, so this is only a
//! small layer in memory over them (switching back and forth between two
//! sessions rebuilds nothing). A transcript holds every message parsed
//! (images too) and an iPhone has little memory to spare; without a store
//! (`ui render --live`, a second app process) it is the only copy. An
//! entry is taken out when its session opens again: the open session is
//! never in the cache.

use super::open::History;
use super::stale::Seen;
use crate::agent::Kept;
use crate::transcript::Transcript;
use crate::transport::SessionRef;

/// How many sessions are kept without a store.
pub(super) const CAPACITY: usize = 8;
/// How many sessions are kept over the store's mirrors.
pub(super) const CAPACITY_OVER_MIRRORS: usize = 2;

/// What a deck session needs to show its transcript again and resume it.
#[derive(Debug, Clone)]
pub(super) struct Cached {
    /// Items, run state, stats, extension state and queue, as shown.
    pub(super) transcript: Transcript,
    /// What `transcript` was built from, to load earlier output into it.
    pub(super) history: History,
    /// Where its output starts, when not at byte 0.
    pub(super) from: Option<u64>,
    /// Every line before this offset (the start of a line) is applied to
    /// `transcript`, and none after.
    pub(super) offset: u64,
    /// The attached driver's state: command ids (responses to the ones
    /// sent before are still applied).
    pub(super) controller: Kept,
    /// The session's start (its list row) when it was kept: another start
    /// means another output, which the offset does not belong to.
    pub(super) started_at: Option<String>,
    /// When its connection was last known to work: how old the transcript
    /// is when it shows again (`$.session.stale_text`).
    pub(super) seen: Seen,
}

/// The kept sessions, least recently switched away from first.
#[derive(Debug)]
pub(super) struct SessionCache {
    entries: Vec<(SessionRef, Cached)>,
    capacity: usize,
}

impl Default for SessionCache {
    fn default() -> Self {
        Self::new(CAPACITY)
    }
}

impl SessionCache {
    /// A cache of at most `capacity` sessions.
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            entries: Vec::new(),
            capacity,
        }
    }

    /// Keeps `session`'s transcript as the most recent one, dropping the
    /// least recent ones beyond its capacity.
    pub(super) fn put(&mut self, session: SessionRef, cached: Cached) {
        self.entries.retain(|(s, _)| *s != session);
        self.entries.push((session, cached));
        while self.entries.len() > self.capacity {
            self.entries.remove(0);
        }
    }

    /// Takes `session`'s entry out.
    pub(super) fn take(&mut self, session: &SessionRef) -> Option<Cached> {
        let i = self.entries.iter().position(|(s, _)| s == session)?;
        Some(self.entries.remove(i).1)
    }

    #[cfg(test)]
    pub(super) fn sessions(&self) -> Vec<SessionRef> {
        self.entries.iter().map(|(s, _)| s.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cached(offset: u64) -> Cached {
        Cached {
            transcript: Transcript::new(),
            history: History::default(),
            from: None,
            offset,
            controller: crate::agent::Controller::new(crate::agent::AgentId::Pi).keep(),
            started_at: None,
            seen: Seen::default(),
        }
    }

    fn s(i: usize) -> SessionRef {
        SessionRef::new("local", format!("s{i}"))
    }

    #[test]
    fn keeps_the_last_sessions_switched_away_from() {
        let mut cache = SessionCache::default();
        for i in 0..CAPACITY {
            cache.put(s(i), cached(i as u64));
        }
        assert_eq!(cache.sessions().len(), CAPACITY);
        // s0 comes back (reopened, then switched away from): the most
        // recent now, so s1 is the one dropped by the next new session.
        let c0 = cache.take(&s(0)).unwrap();
        assert_eq!(c0.offset, 0);
        assert!(cache.take(&s(0)).is_none(), "taken out while open");
        cache.put(s(0), c0);
        cache.put(s(CAPACITY), cached(99));
        let kept = cache.sessions();
        assert_eq!(kept.len(), CAPACITY);
        assert!(!kept.contains(&s(1)), "the least recent one is evicted");
        assert_eq!(kept.first(), Some(&s(2)));
        assert_eq!(kept.last(), Some(&s(CAPACITY)));
        assert!(kept.contains(&s(0)));
        // Putting a session again replaces its entry.
        cache.put(s(3), cached(33));
        assert_eq!(cache.sessions().len(), CAPACITY);
        assert_eq!(cache.take(&s(3)).unwrap().offset, 33);
    }
}
