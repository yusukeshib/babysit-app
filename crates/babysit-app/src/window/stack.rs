//! Stack navigation in a compact window (an iPhone), as a
//! `UINavigationController` shows it: a session opened from within the
//! session shown (a `babysit://open` link in its transcript, a tool link,
//! a child session's row) slides in from the right while the page it
//! leaves slides a little to the left under it (a push); Back (the button,
//! ⌘[) to the parent session slides the page shown out to the right over
//! the parent's (a pop). Opening a session from the list (the drawer) and
//! a wide window switch at once, as before.
//!
//! Only the view animates: the engine opens the session as always. A move is expected when the
//! window asks the engine to open a session, and slides once the engine
//! shows that session. The page left is drawn from what it showed then (the
//! data model, its lists at their scroll positions, its collapsibles) and
//! takes no input: its text fields and selects are stand-ins, since their
//! live states belong to the page shown now.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use babysit_app_core::engine::Action;
use babysit_app_core::transport::SessionRef;
use gpui_kit::*;
use serde_json::Value;

use super::WindowView;
use crate::interpret::{Env, ListSnapshot, render_node};
use crate::style::Palette;

/// How long a push or a pop takes.
pub(super) const SLIDE: Duration = Duration::from_millis(300);
/// How far the page underneath moves, as a share of the width (UIKit's
/// parallax).
const UNDER_SHIFT: f32 = 0.3;
/// How dark the page underneath gets at most.
const UNDER_DIM: f32 = 0.12;

/// A stack navigation move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Move {
    /// A session opened from within the one shown slides in.
    Push,
    /// Back: the session shown slides out.
    Pop,
}

/// The window's stack navigation state.
#[derive(Default)]
pub(super) struct Stack {
    /// The move the caller of the next open action asked for (see
    /// [`WindowView::arm_move`]); taken by that action.
    armed: Option<Move>,
    /// The move expected once the engine shows the session with this id,
    /// set when the window asked for it. Any session shown next takes it.
    expected: Option<(Move, String)>,
    /// The move sliding now.
    pub(super) slide: Option<Slide>,
    /// Counts slides, so a later one's end does not end an earlier one.
    generation: u64,
}

/// A move sliding.
pub(super) struct Slide {
    pub(super) kind: Move,
    generation: u64,
    start: std::time::Instant,
    /// The page left.
    from: Page,
}

/// What the page left showed when the session changed: enough to draw it
/// again while it slides away.
pub(super) struct Page {
    pub(super) data: Rc<Value>,
    pub(super) lists: Rc<HashMap<String, ListSnapshot>>,
    pub(super) expanded: Rc<HashMap<SharedString, bool>>,
}

impl WindowView {
    /// The next action that opens a session moves as `kind` when it shows
    /// the session (in a compact window only).
    pub(super) fn arm_move(&mut self, kind: Move) {
        if self.compact {
            self.stack.armed = Some(kind);
        }
    }

    /// `action` is sent to the engine: one that opens a session expects
    /// the move armed for it, if any; any other open (the list, the next
    /// or previous row, a new session) expects none, so a move expected
    /// for an open that did not happen (a link to a session not found)
    /// cannot slide a later one.
    pub(super) fn expect_move(&mut self, action: &Action) {
        let parent = self.header.parent.as_ref().map(|p| p.id.clone());
        let target = match action {
            Action::OpenSession { id, .. } | Action::OpenLink { id, .. } => Some(id),
            // Back: to the open session's parent.
            Action::GoBack { .. } => parent.as_ref(),
            Action::OpenAdjacentSession { .. }
            | Action::NewSession { .. }
            | Action::RestoreSession => None,
            _ => return,
        };
        let armed = self.stack.armed.take();
        self.stack.expected = armed.zip(target.cloned());
    }

    /// Before events that show `next`: the move to slide, when the
    /// session changes to the one a move was expected for. Takes the
    /// expected move on any change of session.
    pub(super) fn coming_move(&mut self, next: Option<&SessionRef>) -> Option<Move> {
        let before = self.current_session();
        if next == before.as_ref() {
            return None;
        }
        let (kind, id) = self.stack.expected.take()?;
        (self.compact && before.is_some() && next.is_some_and(|s| s.id == id)).then_some(kind)
    }

    /// The session changed with `kind`, leaving `from`: slides, unless the
    /// system asks for reduced motion.
    pub(super) fn start_slide(&mut self, kind: Move, from: Page, cx: &mut Context<Self>) {
        if cx.reduce_motion() {
            return;
        }
        self.stack.generation += 1;
        let generation = self.stack.generation;
        self.stack.slide = Some(Slide {
            kind,
            generation,
            start: cx.background_executor().now(),
            from,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SLIDE).await;
            let _ = this.update(cx, |v, cx| {
                if v.stack.slide.as_ref().map(|s| s.generation) == Some(generation) {
                    v.stack.slide = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The definition's layout drawn as `page`, in a compact window in a
    /// frame where a push or a pop slides it (a wide window draws `page`
    /// as it is).
    pub(super) fn render_page(
        &self,
        page: AnyElement,
        env: &Env,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.compact {
            return page;
        }
        // The page fills the frame, also while nothing slides, so its
        // elements keep their ids (and state) when a slide starts or ends.
        let current = div()
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .w_full()
            .flex()
            .flex_col()
            .child(page);
        let frame = div().relative().flex_1().min_h_0().w_full();
        let Some(slide) = &self.stack.slide else {
            return frame.child(current).into_any_element();
        };
        let elapsed = cx.background_executor().now().duration_since(slide.start);
        let t = (elapsed.as_secs_f32() / SLIDE.as_secs_f32()).clamp(0., 1.);
        if t < 1. {
            window.request_animation_frame();
        }
        let shown = ease_out(t);
        let width = window.viewport_size().width;
        let p = *Palette::global(cx);
        let from = self.render_page_left(slide, env, cx);
        // The page on top casts a shadow on the one under it, which dims
        // as it goes under.
        let under = |page: Div, covered: f32| {
            page.left(-width * UNDER_SHIFT * covered).child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .bg(black().opacity(UNDER_DIM * covered)),
            )
        };
        let frame = match slide.kind {
            Move::Push => frame
                .child(under(from, shown))
                .child(current.left(width * (1. - shown)).shadow_lg()),
            Move::Pop => frame
                .child(under(current, 1. - shown))
                .child(from.left(width * shown).shadow_lg()),
        };
        // Nothing takes a tap while the pages move.
        frame
            .child(
                div()
                    .id("stack-slide-shield")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .occlude(),
            )
            .bg(p.content)
            .into_any_element()
    }

    /// The page `slide` left, drawn from what it showed, inert.
    fn render_page_left(&self, slide: &Slide, env: &Env, cx: &mut Context<Self>) -> Div {
        let mut env = env.clone();
        env.data = slide.from.data.clone();
        env.lists = slide.from.lists.clone();
        env.expanded = slide.from.expanded.clone();
        env.view = None;
        env.hovered = None;
        env.selectable = false;
        env.inert = true;
        // Not what the window shows now.
        env.record = None;
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .w_full()
            .flex()
            .flex_col()
            .child(
                div()
                    // Its own ids: its elements' state is not the page
                    // shown's.
                    .id(SharedString::from(format!(
                        "stack-page-left-{}",
                        slide.generation
                    )))
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(render_node(&self.definition.layout, &env, cx)),
            )
    }
}

/// UIKit's ease-out curve for navigation moves, approximated: a cubic that
/// starts fast and settles.
fn ease_out(t: f32) -> f32 {
    1. - (1. - t).powi(3)
}

#[cfg(test)]
mod tests {
    use super::ease_out;

    #[test]
    fn the_curve_starts_fast_and_settles() {
        assert_eq!(ease_out(0.), 0.);
        assert_eq!(ease_out(1.), 1.);
        assert!(ease_out(0.5) > 0.8);
        assert!(ease_out(0.9) < 1.);
    }
}
