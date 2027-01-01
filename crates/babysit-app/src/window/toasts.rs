//! The window's toasts (`$.view.toasts`): one stack for the engine's
//! notices (`$.deck.notices`, through the typed header), the window's own
//! notices, the app update and Check for Updates….
//!
//! Each toast has a key. The newest shows on top: a toast is as new as the
//! first time its key was seen, or the last time its stage changed (an
//! update installing, then failed; a check downloading, then up to date).
//! At most [`MAX_TOASTS`] show; an older one pushed past them is dropped
//! (an engine notice is dismissed, a window notice goes, an update toast is
//! closed). Info and success toasts go after [`TOAST_TIME`] (the time does
//! not run while the pointer is on one); the others stay until closed or,
//! for progress, until replaced.
//!
//! [`Toasts`] is the pure part (no GPUI): the window feeds it the toasts
//! there are and the time, and carries out what it says to drop.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use babysit_app_core::driver::NoticeLevel;
use babysit_app_core::engine::EngineNotice;
use babysit_app_core::ui::data::{Notice, ToastData, ToastLevel, ViewNotice};

/// How many toasts show at once.
pub(super) const MAX_TOASTS: usize = 3;

/// How long an info or success toast shows (the pointer on it pauses it).
pub(super) const TOAST_TIME: Duration = Duration::from_secs(4);

/// The key of the update toast.
pub(super) const UPDATE_KEY: &str = "update";
/// The key of Check for Updates…'s toast.
pub(super) const UPDATE_CHECK_KEY: &str = "update-check";

/// Where a toast comes from: what closing it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Source {
    /// An engine notice: [`babysit_app_core::engine::Action::DismissNotice`].
    Engine(u64),
    /// A window notice: it goes.
    Local(u64),
    /// The update toast: closed as `dismiss_update` closes it.
    Update,
    /// Check for Updates…'s toast: the check's result goes.
    UpdateCheck,
}

impl Source {
    /// The source of the toast with `key`.
    pub(super) fn of(key: &str) -> Option<Source> {
        if let Some(id) = key.strip_prefix("notice-") {
            return id.parse().ok().map(Source::Engine);
        }
        if let Some(id) = key.strip_prefix("window-") {
            return id.parse().ok().map(Source::Local);
        }
        match key {
            UPDATE_KEY => Some(Source::Update),
            UPDATE_CHECK_KEY => Some(Source::UpdateCheck),
            _ => None,
        }
    }
}

/// An engine notice's toast.
pub(super) fn engine_toast(n: &EngineNotice) -> ToastData {
    let level = match n.level {
        NoticeLevel::Info => ToastLevel::Info,
        NoticeLevel::Warning => ToastLevel::Warning,
        NoticeLevel::Error => ToastLevel::Error,
    };
    let about = match &n.about {
        Some(about) => (**about).clone(),
        None => Notice::message(level, &n.text),
    };
    ToastData::new(format!("notice-{}", n.id), about)
}

/// The time an info or success toast has left.
#[derive(Debug, Clone, Copy)]
struct Clock {
    left: Duration,
    /// Running since then (`None`: paused, the pointer is on it).
    since: Option<Instant>,
}

impl Clock {
    fn left_at(&self, now: Instant) -> Duration {
        match self.since {
            Some(at) => self.left.saturating_sub(now.saturating_duration_since(at)),
            None => self.left,
        }
    }
}

/// What [`Toasts::arrange`] decided.
#[derive(Debug, Default)]
pub(super) struct Arranged {
    /// The toasts to show, newest first.
    pub(super) shown: Vec<ToastData>,
    /// Toasts pushed past [`MAX_TOASTS`] that the window must close
    /// (window notices are dropped already).
    pub(super) dropped: Vec<Source>,
}

/// The window's toast state: its own notices, when each toast was first
/// seen, the info timers and the toast under the pointer.
#[derive(Debug, Default)]
pub(super) struct Toasts {
    /// The window's notices, oldest first, by id.
    local: Vec<(u64, ViewNotice)>,
    next_local: u64,
    /// By key: its order (larger is newer) and the stage it had then.
    order: HashMap<String, (u64, String)>,
    next_order: u64,
    /// Engine notices dropped past [`MAX_TOASTS`] whose dismissal the
    /// engine has not shown yet: not shown again meanwhile.
    dropping: HashSet<String>,
    clocks: HashMap<String, Clock>,
    /// The toast under the pointer: its clock is paused.
    hovered: Option<String>,
}

impl Toasts {
    /// Adds a window notice; returns its id (to replace it later, e.g. an
    /// upload's progress by its result).
    pub(super) fn push(&mut self, notice: ViewNotice) -> u64 {
        self.next_local += 1;
        self.local.push((self.next_local, notice));
        self.next_local
    }

    /// Replaces window notice `id` by `notice` (a new toast: a new key, on
    /// top); adds it when `id` is gone (closed meanwhile).
    pub(super) fn replace(&mut self, id: u64, notice: ViewNotice) -> u64 {
        self.remove_local(id);
        self.push(notice)
    }

    /// Changes what window notice `id` says, in the same toast (a
    /// download's progress); whether it is still there (not closed).
    pub(super) fn update(&mut self, id: u64, notice: ViewNotice) -> bool {
        let Some((_, n)) = self.local.iter_mut().find(|(i, _)| *i == id) else {
            return false;
        };
        *n = notice;
        true
    }

    /// Removes window notice `id`; whether it was there.
    pub(super) fn remove_local(&mut self, id: u64) -> bool {
        let before = self.local.len();
        self.local.retain(|(i, _)| *i != id);
        self.local.len() != before
    }

    /// Whether a window notice says `text` (e.g. the same error again).
    pub(super) fn has_local(&self, notice: &ViewNotice) -> bool {
        self.local.iter().any(|(_, n)| n == notice)
    }

    /// The newest window notice.
    #[cfg(test)]
    pub(super) fn newest_local(&self) -> Option<&ViewNotice> {
        self.local.last().map(|(_, n)| n)
    }

    /// The window notices' toasts.
    fn local_toasts(&self) -> impl Iterator<Item = ToastData> + '_ {
        self.local
            .iter()
            .map(|(id, n)| n.toast(format!("window-{id}")))
    }

    /// Orders the toasts there are now (the engine's `notices`, the
    /// window's own, and `extra`: the update toasts), newest first, keeps
    /// [`MAX_TOASTS`] and starts or forgets their timers.
    pub(super) fn arrange(
        &mut self,
        notices: &[EngineNotice],
        extra: Vec<ToastData>,
        now: Instant,
    ) -> Arranged {
        let present: HashSet<String> = notices.iter().map(|n| format!("notice-{}", n.id)).collect();
        self.dropping.retain(|k| present.contains(k));
        // Oldest first within each source (engine notices come newest
        // first), so toasts first seen together keep their order.
        let mut all: Vec<ToastData> = notices
            .iter()
            .rev()
            .map(engine_toast)
            .filter(|t| !self.dropping.contains(&t.key))
            .chain(self.local_toasts())
            .chain(extra)
            .collect();
        // First seen (or a new stage): newer than every toast before.
        for t in &all {
            let stage = format!("{:?}", t.level);
            match self.order.get(&t.key) {
                Some((_, s)) if *s == stage => {}
                _ => {
                    self.next_order += 1;
                    self.order.insert(t.key.clone(), (self.next_order, stage));
                }
            }
        }
        let keys: HashSet<String> = all.iter().map(|t| t.key.clone()).collect();
        self.order.retain(|k, _| keys.contains(k));
        all.sort_by_key(|t| std::cmp::Reverse(self.order[&t.key].0));
        let mut out = Arranged::default();
        for t in all.split_off(all.len().min(MAX_TOASTS)) {
            self.order.remove(&t.key);
            match Source::of(&t.key) {
                Some(Source::Local(id)) => {
                    self.remove_local(id);
                }
                Some(Source::Engine(id)) => {
                    self.dropping.insert(t.key.clone());
                    out.dropped.push(Source::Engine(id));
                }
                Some(s) => out.dropped.push(s),
                None => {}
            }
        }
        // Timers for the info and success toasts shown.
        let hovered = self.hovered.clone();
        self.clocks
            .retain(|k, _| all.iter().any(|t| t.key == *k && t.hides_itself()));
        for t in all.iter().filter(|t| t.hides_itself()) {
            self.clocks.entry(t.key.clone()).or_insert(Clock {
                left: TOAST_TIME,
                since: (hovered.as_deref() != Some(t.key.as_str())).then_some(now),
            });
        }
        out.shown = all;
        out
    }

    /// The pointer entered (`true`) or left the toast `key`: its timer
    /// pauses or runs on.
    pub(super) fn hover(&mut self, key: &str, hovered: bool, now: Instant) {
        if hovered {
            if let Some(old) = self.hovered.replace(key.to_owned())
                && old != key
            {
                self.resume(&old, now);
            }
            if let Some(c) = self.clocks.get_mut(key) {
                c.left = c.left_at(now);
                c.since = None;
            }
        } else if self.hovered.as_deref() == Some(key) {
            self.hovered = None;
            self.resume(key, now);
        }
    }

    fn resume(&mut self, key: &str, now: Instant) {
        if let Some(c) = self.clocks.get_mut(key)
            && c.since.is_none()
        {
            c.since = Some(now);
        }
    }

    /// The toasts whose time ran out at `now` (their timers go).
    pub(super) fn expired(&mut self, now: Instant) -> Vec<String> {
        let gone: Vec<String> = self
            .clocks
            .iter()
            .filter(|(_, c)| c.since.is_some() && c.left_at(now).is_zero())
            .map(|(k, _)| k.clone())
            .collect();
        for k in &gone {
            self.clocks.remove(k);
        }
        gone
    }

    /// When the next running timer runs out.
    pub(super) fn next_expiry(&self, now: Instant) -> Option<Instant> {
        self.clocks
            .values()
            .filter(|c| c.since.is_some())
            .map(|c| now + c.left_at(now))
            .min()
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI Kit's `test` attribute would replace `#[test]`.
    use std::time::{Duration, Instant};

    use babysit_app_core::driver::NoticeLevel;
    use babysit_app_core::engine::EngineNotice;
    use babysit_app_core::ui::data::{Notice, NoticeKind, ToastData, ToastLevel, ViewNotice};

    use super::{MAX_TOASTS, Source, TOAST_TIME, Toasts};

    fn notice(id: u64, level: NoticeLevel) -> EngineNotice {
        EngineNotice {
            id,
            level,
            text: format!("notice {id}"),
            about: None,
        }
    }

    fn toast(key: &str, level: ToastLevel, text: &str) -> ToastData {
        ToastData::new(key, Notice::message(level, text))
    }

    fn progress(text: &str) -> ViewNotice {
        Notice::message(ToastLevel::Progress, text).into()
    }

    fn keys(shown: &[ToastData]) -> Vec<&str> {
        shown.iter().map(|t| t.key.as_str()).collect()
    }

    /// Toasts stack newest first, three at most: the oldest goes (a
    /// window notice is dropped, an engine notice is to be dismissed).
    #[test]
    fn toasts_stack_newest_first_three_at_most() {
        let mut t = Toasts::default();
        let now = Instant::now();
        let w1 = t.push(ViewNotice::error("first"));
        let a = t.arrange(&[], Vec::new(), now);
        assert_eq!(keys(&a.shown), [format!("window-{w1}")]);
        // The engine's notices come newest first.
        let engine = [notice(2, NoticeLevel::Error), notice(1, NoticeLevel::Info)];
        let a = t.arrange(&engine, Vec::new(), now);
        assert_eq!(keys(&a.shown), ["notice-2", "notice-1", "window-1"]);
        assert!(a.dropped.is_empty());
        // A fourth: the oldest (the window's notice) is dropped.
        let check = toast("update-check", ToastLevel::Progress, "Checking…");
        let a = t.arrange(&engine, vec![check.clone()], now);
        assert_eq!(a.shown.len(), MAX_TOASTS);
        assert_eq!(keys(&a.shown), ["update-check", "notice-2", "notice-1"]);
        assert!(a.dropped.is_empty(), "a window notice is just removed");
        assert!(!t.has_local(&ViewNotice::error("first")));
        // A fifth: an engine notice is to be dismissed, and not shown
        // again while the engine still lists it.
        let w2 = t.push(ViewNotice::error("second"));
        let a = t.arrange(&engine, vec![check.clone()], now);
        assert_eq!(
            keys(&a.shown),
            [format!("window-{w2}").as_str(), "update-check", "notice-2"]
        );
        assert_eq!(a.dropped, [Source::Engine(1)]);
        let a = t.arrange(&engine, vec![check], now);
        assert_eq!(keys(&a.shown).len(), 3);
        assert!(a.dropped.is_empty());
        assert!(!keys(&a.shown).contains(&"notice-1"));
    }

    /// A toast whose stage changes comes on top again (a check's result
    /// replaces its progress in the same toast).
    #[test]
    fn a_new_stage_comes_on_top() {
        let mut t = Toasts::default();
        let now = Instant::now();
        let checking = toast("update-check", ToastLevel::Progress, "Checking…");
        t.arrange(&[], vec![checking], now);
        let engine = [notice(1, NoticeLevel::Error)];
        let downloading =
            toast("update-check", ToastLevel::Progress, "Downloading…").with_bar(Some(0.5));
        let a = t.arrange(&engine, vec![downloading], now);
        assert_eq!(keys(&a.shown), ["notice-1", "update-check"], "same stage");
        let done = toast("update-check", ToastLevel::Success, "up to date");
        let a = t.arrange(&engine, vec![done], now);
        assert_eq!(keys(&a.shown), ["update-check", "notice-1"]);
    }

    /// Info and success toasts go after [`TOAST_TIME`], not while the
    /// pointer is on them; errors stay until closed.
    #[test]
    fn info_toasts_hide_after_their_time_paused_while_hovered() {
        let mut t = Toasts::default();
        let start = Instant::now();
        let engine = [notice(1, NoticeLevel::Info), notice(2, NoticeLevel::Error)];
        let ok = t.push(ViewNotice::file(
            NoticeKind::Downloaded,
            ToastLevel::Success,
            "a.png",
        ));
        t.arrange(&engine, Vec::new(), start);
        assert_eq!(t.next_expiry(start), Some(start + TOAST_TIME));
        let half = start + TOAST_TIME / 2;
        assert!(t.expired(half).is_empty());
        // The pointer rests on the success toast for 10 s.
        let key = format!("window-{ok}");
        t.hover(&key, true, half);
        let later = half + Duration::from_secs(10);
        assert_eq!(t.expired(later), ["notice-1"]);
        t.hover(&key, false, later);
        assert!(t.expired(later + TOAST_TIME / 4).is_empty());
        assert_eq!(t.expired(later + TOAST_TIME / 2), [key]);
        // The error stays, with no timer at all.
        assert_eq!(t.next_expiry(later + TOAST_TIME), None);
        // The window closes what expired (here: the engine dismissed
        // notice 1, the window drops its own).
        assert!(t.remove_local(ok));
        let a = t.arrange(&engine[1..], Vec::new(), later + TOAST_TIME * 10);
        assert_eq!(keys(&a.shown), ["notice-2"]);
        assert!(t.expired(later + TOAST_TIME * 100).is_empty());
    }

    /// The ready toast offers Restart to Update: it stays.
    #[test]
    fn a_toast_with_an_action_stays() {
        let mut t = Toasts::default();
        let now = Instant::now();
        let ready = toast("update", ToastLevel::Success, "ready").with_restart();
        t.arrange(&[], vec![ready], now);
        assert_eq!(t.next_expiry(now), None);
    }

    /// A download's progress changes its toast in place; closed, it does
    /// not come back.
    #[test]
    fn progress_keeps_its_toast() {
        let mut t = Toasts::default();
        let now = Instant::now();
        let id = t.push(progress("a"));
        t.push(ViewNotice::error("b"));
        assert!(t.update(id, progress("a 50%")));
        let shown = t.arrange(&[], Vec::new(), now).shown;
        assert_eq!(keys(&shown), ["window-2", "window-1"]);
        assert_eq!(shown[1].title, "a 50%");
        assert!(t.remove_local(id));
        assert!(!t.update(id, progress("a 60%")));
        assert_eq!(keys(&t.arrange(&[], Vec::new(), now).shown), ["window-2"]);
    }

    #[test]
    fn keys_name_their_source() {
        assert_eq!(Source::of("notice-12"), Some(Source::Engine(12)));
        assert_eq!(Source::of("window-3"), Some(Source::Local(3)));
        assert_eq!(Source::of("update"), Some(Source::Update));
        assert_eq!(Source::of("update-check"), Some(Source::UpdateCheck));
        assert_eq!(Source::of("nope"), None);
    }
}
