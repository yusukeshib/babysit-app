//! The `busy` symbol of an `icon`: one, two, then three dots (`.`, `..`,
//! `...`), again and again, each step [`STEP`] long.
//!
//! Every frame is drawn in the same square box (the dots of a step that
//! has fewer stay empty), so the row does not move as the dots change.
//! The busy icons of a window step together, on the window's clock (the
//! executor's: simulated in tests). Drawing one asks the window's
//! [`Ticker`] for a redraw at the next step, so a window redraws about
//! three times a second while it draws a busy icon, and has no timer while
//! it draws none (a row a virtual list does not show is not drawn).

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::{App, WeakEntity, Window};

use crate::window::WindowView;

/// How long each step shows: about three steps a second.
pub const STEP: Duration = Duration::from_millis(333);

/// The frames, by the number of dots less one: three dot places across
/// the box, filled from the left.
pub const FRAMES: [&[u8]; 3] = [
    br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="currentColor"><circle cx="5" cy="12" r="2"/></svg>"#,
    br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="currentColor"><circle cx="5" cy="12" r="2"/><circle cx="12" cy="12" r="2"/></svg>"#,
    br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="currentColor"><circle cx="5" cy="12" r="2"/><circle cx="12" cy="12" r="2"/><circle cx="19" cy="12" r="2"/></svg>"#,
];

/// The number of dots (1 to 3) `elapsed` after the clock's start, and how
/// long until the next step.
pub fn step(elapsed: Duration) -> (usize, Duration) {
    let step = STEP.as_nanos();
    let at = elapsed.as_nanos();
    let dots = (at / step % 3) as usize + 1;
    let left = step - at % step;
    (dots, Duration::from_nanos(left as u64))
}

/// A window's clock for its busy icons, and the redraw it has asked for.
pub struct Ticker {
    view: WeakEntity<WindowView>,
    /// When the first step began.
    start: Instant,
    /// When the redraw asked for comes, while it waits.
    due: Cell<Option<Instant>>,
}

impl Ticker {
    pub fn new(view: WeakEntity<WindowView>, start: Instant) -> Self {
        Self {
            view,
            start,
            due: Cell::new(None),
        }
    }

    /// The number of dots to draw at `now`.
    pub fn dots(&self, now: Instant) -> usize {
        step(now.saturating_duration_since(self.start)).0
    }

    /// Asks for a redraw of the window at the next step, unless it has
    /// already: called as a busy icon is drawn.
    pub fn redraw_at_next_step(self: &Rc<Self>, window: &mut Window, cx: &mut App) {
        if self.due.get().is_some() {
            return;
        }
        let clock = cx.background_executor().clone();
        let now = clock.now();
        let (_, left) = step(now.saturating_duration_since(self.start));
        self.due.set(Some(now + left));
        let this = self.clone();
        window
            .spawn(cx, async move |cx| {
                clock.timer(left).await;
                this.due.set(None);
                let _ = this.view.update(cx, |_, cx| cx.notify());
            })
            .detach();
    }

    /// A redraw is asked for.
    #[cfg(test)]
    pub fn waiting(&self) -> bool {
        self.due.get().is_some()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{FRAMES, STEP, step};

    #[test]
    fn the_dots_step_from_one_to_three_three_times_a_second() {
        let ms = Duration::from_millis;
        assert_eq!(step(ms(0)), (1, STEP));
        assert_eq!(step(ms(100)), (1, STEP - ms(100)));
        assert_eq!(step(STEP), (2, STEP));
        assert_eq!(step(STEP * 2 + ms(1)), (3, STEP - ms(1)));
        assert_eq!(step(STEP * 3), (1, STEP), "again from one");
        assert_eq!(step(STEP * 3001 + ms(5)).0, 2);
        // About three steps a second.
        let per_second = 1000. / STEP.as_millis() as f64;
        assert!((2.5..=3.5).contains(&per_second), "{per_second}");
    }

    /// Every frame has the same box, so the row does not move as the
    /// dots change; frame n has n dots.
    #[test]
    fn every_frame_is_as_wide() {
        for (i, frame) in FRAMES.iter().enumerate() {
            let svg = std::str::from_utf8(frame).unwrap();
            assert!(svg.contains(r#"viewBox="0 0 24 24""#), "{svg}");
            assert_eq!(svg.matches("<circle").count(), i + 1, "{svg}");
        }
    }
}
