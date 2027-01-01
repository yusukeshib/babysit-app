//! The sessions shown, as a browser's history: where Back and Forward go
//! on a platform that navigates so (the Mac, see
//! [`super::Platform::navigates_by_history`]). In memory only.

use crate::transport::SessionRef;

/// How many visits it keeps.
const CAP: usize = 100;

/// Which way through the history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Back,
    Forward,
}

/// The visits, oldest first, and which one is shown.
#[derive(Debug, Clone, Default)]
pub(super) struct History {
    entries: Vec<SessionRef>,
    /// The entry shown (0 without any).
    index: usize,
}

impl History {
    /// The sessions visited.
    pub(super) fn entries(&self) -> &[SessionRef] {
        &self.entries
    }

    /// `session` is shown now: a visit, which drops the entries ahead,
    /// unless it is the current entry (shown again, or stepped to).
    pub(super) fn visit(&mut self, session: &SessionRef) {
        if self.entries.get(self.index) == Some(session) {
            return;
        }
        self.entries.truncate(self.index + 1);
        self.entries.push(session.clone());
        let over = self.entries.len().saturating_sub(CAP);
        self.entries.drain(..over);
        self.index = self.entries.len() - 1;
    }

    /// The session `step` goes to: the nearest entry that way that is
    /// another session than the current one and is `listed`. The others
    /// are passed over but kept, since a session can be listed again.
    pub(super) fn target(
        &self,
        step: Step,
        listed: impl Fn(&SessionRef) -> bool,
    ) -> Option<&SessionRef> {
        self.find(step, listed).map(|i| &self.entries[i])
    }

    /// Makes the entry of [`Self::target`] the current one and returns its
    /// session, for the caller to show.
    pub(super) fn go(
        &mut self,
        step: Step,
        listed: impl Fn(&SessionRef) -> bool,
    ) -> Option<SessionRef> {
        self.index = self.find(step, listed)?;
        Some(self.entries[self.index].clone())
    }

    fn find(&self, step: Step, listed: impl Fn(&SessionRef) -> bool) -> Option<usize> {
        let current = self.entries.get(self.index)?;
        let fits = |i: &usize| self.entries[*i] != *current && listed(&self.entries[*i]);
        match step {
            Step::Back => (0..self.index).rev().find(fits),
            Step::Forward => (self.index + 1..self.entries.len()).find(fits),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(_: &SessionRef) -> bool {
        true
    }

    fn visited(ids: &[&str]) -> History {
        let mut h = History::default();
        for id in ids {
            h.visit(&SessionRef::new("local", *id));
        }
        h
    }

    /// Steps and shows the session, as the engine does.
    fn go(h: &mut History, step: Step, listed: impl Fn(&SessionRef) -> bool) -> Option<String> {
        let to = h.go(step, listed)?;
        h.visit(&to);
        Some(to.id)
    }

    #[test]
    fn back_and_forward_add_no_visits() {
        let mut h = visited(&["a", "b", "b", "c"]);
        assert_eq!(h.target(Step::Forward, all), None);
        assert_eq!(go(&mut h, Step::Back, all).as_deref(), Some("b"));
        assert_eq!(go(&mut h, Step::Back, all).as_deref(), Some("a"));
        assert_eq!(go(&mut h, Step::Back, all), None);
        assert_eq!(go(&mut h, Step::Forward, all).as_deref(), Some("b"));
        assert_eq!(go(&mut h, Step::Forward, all).as_deref(), Some("c"));
        assert_eq!(go(&mut h, Step::Forward, all), None);
    }

    #[test]
    fn a_visit_after_back_drops_the_entries_ahead() {
        let mut h = visited(&["a", "b", "c"]);
        go(&mut h, Step::Back, all);
        go(&mut h, Step::Back, all);
        h.visit(&SessionRef::new("local", "d"));
        assert_eq!(h.target(Step::Forward, all), None);
        assert_eq!(go(&mut h, Step::Back, all).as_deref(), Some("a"));
        assert_eq!(go(&mut h, Step::Forward, all).as_deref(), Some("d"));
    }

    #[test]
    fn unlisted_sessions_are_passed_over_and_kept() {
        let no_b = |s: &SessionRef| s.id != "b";
        let mut h = visited(&["a", "b", "c"]);
        assert_eq!(go(&mut h, Step::Back, no_b).as_deref(), Some("a"));
        // Listed again.
        assert_eq!(go(&mut h, Step::Forward, all).as_deref(), Some("b"));

        // Never to the session shown already.
        let h = visited(&["a", "b", "a"]);
        assert_eq!(h.target(Step::Back, no_b), None);
    }

    #[test]
    fn it_keeps_the_last_visits() {
        let ids: Vec<String> = (0..CAP + 5).map(|i| i.to_string()).collect();
        let mut h = visited(&ids.iter().map(String::as_str).collect::<Vec<_>>());
        let mut last = None;
        while let Some(id) = go(&mut h, Step::Back, all) {
            last = Some(id);
        }
        assert_eq!(last.as_deref(), Some("5"));
    }
}
