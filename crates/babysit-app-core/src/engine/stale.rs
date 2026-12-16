//! How old what the app shows is: the open session's transcript while its
//! connection does not work (`$.session.stale_text`) and the session list
//! while no host's list is followed (`$.deck.list_stale_text`).
//!
//! Each keeps when its connection was last known to work ([`Seen`]): the
//! connection delivered something, or the engine's clock ticked while it
//! was up. A tick long after the one before ([`CLOCK_GAP`]: the app was
//! suspended or the machine slept) confirms nothing, and ticks confirm
//! nothing more until the connection delivers again: a connection that
//! died meanwhile is only noticed later, and its data is as old as the
//! last moment the app ran with it working. The texts change at most once
//! a minute (an hour, a day), and `$` is published again only then.

/// A tick of the engine's clock later than this many seconds after the one
/// before: the app did not run in between.
pub(super) const CLOCK_GAP: u64 = 3;

/// When a connection was last known to work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Seen {
    /// The second (since the epoch); `None`: it never worked.
    at: Option<u64>,
    /// Ticks move `at` on while the connection is up: not after a gap of
    /// the clock until the connection delivers again.
    ticking: bool,
}

impl Seen {
    /// Last known to work at `at` (kept from an earlier run, see
    /// [`super::store`]): ticks confirm nothing until it delivers again.
    pub(super) fn stored(at: Option<u64>) -> Self {
        Self { at, ticking: false }
    }

    /// The connection delivered something (or proved to work) at `now`.
    pub(super) fn confirmed(&mut self, now: u64) {
        self.at = Some(now);
        self.ticking = true;
    }

    /// A tick of the clock at `now` while the connection is `up` (as far as
    /// the engine knows); `gap`: the tick before was long ago.
    pub(super) fn tick(&mut self, now: u64, up: bool, gap: bool) {
        if gap {
            self.ticking = false;
        } else if up && self.ticking {
            self.at = Some(now);
        }
    }

    /// `updated 3 min ago` (from when it last worked to `now`); empty when
    /// it never worked, and under a minute ago: what it shows is current
    /// enough (a reconnect at start or resume takes seconds), and the red
    /// dot already says the connection is down.
    pub(super) fn updated_text(&self, now: u64) -> String {
        match self.at.map(|at| now.saturating_sub(at)) {
            Some(age) if age >= 60 => format!("updated {}", ago(age)),
            _ => String::new(),
        }
    }

    /// When it last worked.
    pub(super) fn at(&self) -> Option<u64> {
        self.at
    }

    /// Sets when it last worked (tests).
    #[cfg(test)]
    pub(super) fn set_at(&mut self, at: u64) {
        self.at = Some(at);
    }
}

/// `secs` as a short age: `just now` under a minute, then whole minutes,
/// hours and days (`3 min ago`, `2 h ago`, `4 d ago`).
pub(super) fn ago(secs: u64) -> String {
    const MIN: u64 = 60;
    const HOUR: u64 = 60 * MIN;
    const DAY: u64 = 24 * HOUR;
    match secs {
        s if s < MIN => "just now".to_owned(),
        s if s < HOUR => format!("{} min ago", s / MIN),
        s if s < DAY => format!("{} h ago", s / HOUR),
        s => format!("{} d ago", s / DAY),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_change_by_the_minute_hour_and_day() {
        assert_eq!(ago(0), "just now");
        assert_eq!(ago(59), "just now");
        assert_eq!(ago(60), "1 min ago");
        assert_eq!(ago(3 * 60 + 59), "3 min ago");
        assert_eq!(ago(3600 - 1), "59 min ago");
        assert_eq!(ago(2 * 3600), "2 h ago");
        assert_eq!(ago(24 * 3600 - 1), "23 h ago");
        assert_eq!(ago(4 * 24 * 3600 + 5), "4 d ago");
    }

    #[test]
    fn ticks_confirm_a_connection_until_the_clock_jumps() {
        let mut s = Seen::default();
        assert_eq!(s.updated_text(100), "");
        // Ticks confirm nothing before the connection worked once.
        s.tick(100, true, false);
        assert_eq!(s.at(), None);
        s.confirmed(100);
        s.tick(101, true, false);
        assert_eq!(s.at(), Some(101));
        // Down: the time stays.
        s.tick(102, false, false);
        assert_eq!(s.at(), Some(101));
        assert_eq!(s.updated_text(101 + 59), "", "under a minute: nothing");
        assert_eq!(s.updated_text(101 + 60), "updated 1 min ago");
        assert_eq!(s.updated_text(101 + 180), "updated 3 min ago");
        // Up again, then suspended for an hour: the tick after the gap
        // and those after it confirm nothing until it delivers again.
        s.confirmed(200);
        s.tick(3800, true, true);
        s.tick(3801, true, false);
        assert_eq!(s.at(), Some(200));
        s.confirmed(3802);
        s.tick(3803, true, false);
        assert_eq!(s.at(), Some(3803));
    }
}
