//! Stack navigation in a compact window (an iPhone), as a
//! `UINavigationController` shows it: a session opened from within the
//! session shown (a `babysit://open` link in its transcript, a tool link,
//! a child session's row) slides in from the right while the page it
//! leaves slides a little to the left under it (a push); Back (the button,
//! ⌘[) to the parent session slides the page shown out to the right over
//! the parent's (a pop). The swipe from the leading edge pops under the
//! finger when the window still has the parent's page from the push to
//! this one (else it pops once released). The list under the page is
//! [`super::drawer`]'s; a wide window switches at once.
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
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde_json::Value;

use super::WindowView;
use super::layout::draw_window;
use crate::interpret::{Env, ListSnapshot, render_node};
use crate::style::Palette;

/// How long a push or a pop takes.
pub(super) const SLIDE: Duration = Duration::from_millis(300);
/// How far the page underneath moves, as a share of the width (UIKit's
/// parallax).
pub(super) const UNDER_SHIFT: f32 = 0.3;
/// How dark the page underneath gets at most.
pub(super) const UNDER_DIM: f32 = 0.12;
/// How many pages left by a push the window keeps for the swipe back.
const KEPT_PAGES: usize = 8;
/// How long a committed swipe back waits for the engine to show the
/// parent before the page snaps back.
const BACK_TIMEOUT: Duration = Duration::from_millis(1500);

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
    /// Counts slides and drags, so a later one's end does not end an
    /// earlier one.
    generation: u64,
    /// The pages left by pushes, by the id of the session they showed,
    /// the latest last: what the swipe back uncovers.
    left: Vec<(String, Page)>,
    /// The swipe back to the parent session in progress.
    drag: Option<Drag>,
}

/// The page shown following the leading edge swipe, over the parent's.
struct Drag {
    /// The parent's page, as the push to the page shown left it.
    under: Page,
    phase: DragPhase,
    generation: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum DragPhase {
    /// Under the finger, `progress` of the width to the right.
    Tracking { progress: f32 },
    /// Released to go back: stays until the engine shows the parent, then
    /// slides on from there.
    Committed { progress: f32 },
    /// Released short: slides back from `from`.
    Returning {
        from: f32,
        start: std::time::Instant,
    },
}

/// A move sliding.
pub(super) struct Slide {
    pub(super) kind: Move,
    generation: u64,
    start: std::time::Instant,
    /// Where it starts, as a share of the move (a swipe back released
    /// part of the way).
    start_at: f32,
    /// The page left.
    from: Page,
}

/// What the page left showed when the session changed: enough to draw it
/// again while it slides away.
#[derive(Clone)]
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
            | Action::GoForward { .. }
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

    /// The session changed with `kind`, leaving `from` (the page of
    /// session `left`): slides, unless the system asks for reduced motion.
    /// A push keeps the page it leaves for a swipe back to it.
    pub(super) fn start_slide(
        &mut self,
        kind: Move,
        left: Option<&SessionRef>,
        from: Page,
        cx: &mut Context<Self>,
    ) {
        if let (Move::Push, Some(left)) = (kind, left) {
            self.stack.left.retain(|(id, _)| *id != left.id);
            self.stack.left.push((left.id.clone(), from.clone()));
            let excess = self.stack.left.len().saturating_sub(KEPT_PAGES);
            self.stack.left.drain(..excess);
        }
        // A swipe back released to go back slides on from where it was.
        let start_at = match self.stack.drag.take() {
            Some(Drag {
                phase: DragPhase::Committed { progress },
                ..
            }) if kind == Move::Pop => progress,
            _ => 0.,
        };
        if cx.reduce_motion() {
            return;
        }
        self.stack.generation += 1;
        let generation = self.stack.generation;
        let duration = SLIDE.mul_f32((1. - start_at).max(0.4));
        self.stack.slide = Some(Slide {
            kind,
            generation,
            start: cx.background_executor().now(),
            start_at,
            from,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            let _ = this.update(cx, |v, cx| {
                if v.stack.slide.as_ref().map(|s| s.generation) == Some(generation) {
                    v.stack.slide = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Whether the leading edge swipe would slide the page shown off its
    /// parent's under the finger: a compact window keeps the parent's page.
    pub(super) fn stack_drag_allowed(&self, cx: &App) -> bool {
        self.compact
            && self.stack.slide.is_none()
            && !self.modal_shown(cx)
            && self.parent_page().is_some()
    }

    /// Tests: the page follows a swipe back to its parent's.
    #[cfg(test)]
    pub(super) fn stack_dragging(&self) -> bool {
        self.stack.drag.is_some()
    }

    /// The kept page of the open session's parent.
    fn parent_page(&self) -> Option<&Page> {
        let parent = self.header.parent.as_ref()?;
        self.stack
            .left
            .iter()
            .rev()
            .find(|(id, _)| *id == parent.id)
            .map(|(_, page)| page)
    }

    /// The leading edge swipe moved the page `progress` of the width
    /// (see [`Self::stack_drag_allowed`]).
    pub(super) fn drag_stack(&mut self, progress: f32, cx: &mut Context<Self>) {
        if cx.reduce_motion() {
            return;
        }
        let progress = progress.clamp(0., 1.);
        match &mut self.stack.drag {
            Some(drag) if matches!(drag.phase, DragPhase::Tracking { .. }) => {
                drag.phase = DragPhase::Tracking { progress };
            }
            Some(_) => return,
            None => {
                let Some(under) = self.parent_page().cloned() else {
                    return;
                };
                self.stack.generation += 1;
                self.stack.drag = Some(Drag {
                    under,
                    phase: DragPhase::Tracking { progress },
                    generation: self.stack.generation,
                });
            }
        }
        cx.notify();
    }

    /// The leading edge swipe dragging the page was released: back to the
    /// parent (`commit`), or back into place. Whether it was dragging it.
    pub(super) fn release_stack(&mut self, commit: bool, cx: &mut Context<Self>) -> bool {
        let Some(drag) = &mut self.stack.drag else {
            return false;
        };
        let DragPhase::Tracking { progress } = drag.phase else {
            return false;
        };
        let generation = drag.generation;
        let (phase, wait) = if commit {
            (DragPhase::Committed { progress }, BACK_TIMEOUT)
        } else {
            let start = cx.background_executor().now();
            let wait = SLIDE.mul_f32(progress.max(0.4));
            (
                DragPhase::Returning {
                    from: progress,
                    start,
                },
                wait,
            )
        };
        drag.phase = phase;
        // It ends when the parent shows (`start_slide`), or here: slid
        // back, or the parent did not show.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |v, cx| {
                if v.stack.drag.as_ref().map(|d| d.generation) == Some(generation) {
                    v.stack.drag = None;
                    cx.notify();
                }
            });
        })
        .detach();
        if commit {
            self.go_back(cx);
        }
        cx.notify();
        true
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
        let width = window.viewport_size().width;
        let p = *Palette::global(cx);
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
        // Nothing takes a tap while the pages move.
        let shield = || {
            div()
                .id("stack-slide-shield")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .occlude()
        };
        if let Some(drag) = self
            .stack
            .drag
            .as_ref()
            .filter(|_| self.stack.slide.is_none())
        {
            let moved = match drag.phase {
                DragPhase::Tracking { progress } | DragPhase::Committed { progress } => progress,
                DragPhase::Returning { from, start } => {
                    window.request_animation_frame();
                    let elapsed = cx.background_executor().now().duration_since(start);
                    let total = SLIDE.mul_f32(from.max(0.4)).as_secs_f32();
                    let t = (elapsed.as_secs_f32() / total).clamp(0., 1.);
                    from * (1. - ease_out(t))
                }
            };
            let parent = self.render_kept_page(
                &drag.under,
                format!("stack-page-drag-{}", drag.generation),
                env,
                cx,
            );
            // No shield while it follows the finger: the swipe's end goes to
            // the element under it, the window's.
            let tracking = matches!(drag.phase, DragPhase::Tracking { .. });
            return frame
                .child(under(parent, 1. - moved))
                .child(current.left(width * moved).shadow_lg())
                .when(!tracking, |f| f.child(shield()))
                .bg(p.content)
                .into_any_element();
        }
        let Some(slide) = &self.stack.slide else {
            return frame.child(current).into_any_element();
        };
        let elapsed = cx.background_executor().now().duration_since(slide.start);
        let total = SLIDE.mul_f32((1. - slide.start_at).max(0.4));
        let t = (elapsed.as_secs_f32() / total.as_secs_f32()).clamp(0., 1.);
        if t < 1. {
            window.request_animation_frame();
        }
        let shown = slide.start_at + (1. - slide.start_at) * ease_out(t);
        let from = self.render_kept_page(
            &slide.from,
            format!("stack-page-left-{}", slide.generation),
            env,
            cx,
        );
        let frame = match slide.kind {
            Move::Push => frame
                .child(under(from, shown))
                .child(current.left(width * (1. - shown)).shadow_lg()),
            Move::Pop => frame
                .child(under(current, 1. - shown))
                .child(from.left(width * shown).shadow_lg()),
        };
        frame.child(shield()).bg(p.content).into_any_element()
    }

    /// A page not shown now (left by a push or a pop) drawn from what it
    /// showed, inert, with its own element ids `key`.
    fn render_kept_page(&self, page: &Page, key: String, env: &Env, cx: &mut Context<Self>) -> Div {
        let mut env = env.clone();
        env.data = page.data.clone();
        env.lists = page.lists.clone();
        env.expanded = page.expanded.clone();
        env.view = None;
        env.hovered = None;
        env.selectable = false;
        env.sheet_selectable = false;
        env.inert = true;
        // Not what the window shows now.
        env.record = None;
        let layout =
            draw_window("page", &env.data, &env.input).unwrap_or_else(|| self.layout.clone());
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
                    .id(SharedString::from(key))
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(render_node(&layout, &env, cx)),
            )
    }
}

/// UIKit's ease-out curve for navigation moves, approximated: a cubic that
/// starts fast and settles.
pub(super) fn ease_out(t: f32) -> f32 {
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
