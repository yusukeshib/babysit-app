//! The session list in a compact window (an iPhone, a narrow window on the
//! Mac), as Slack shows its
//! channel list: the list is the bottom layer and the session's page lies
//! over it, filling the window. Opening a session from the list slides its
//! page in from the right over the list, which moves a little to the left
//! and dims under it (a push). Back without a parent session (the button,
//! ⌘[, `show_list`) slides the page out to the right and uncovers the list
//! (a pop); the swipe from the leading edge does the same under the finger,
//! and slides on to either end when released. A swipe toward the leading
//! edge on the list (or `hide_list`, Esc) slides the page back over it. While no
//! session is shown, the list is the page.
//!
//! Resting, the shown list is drawn over the page (as the "drawer" layer);
//! while the page moves it is drawn under it, with the same element ids so
//! its state (its scroll position) carries over.

use std::time::{Duration, Instant};

use babysit_app_core::ui::{Node, NodeKind};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::WindowView;
use super::stack::{UNDER_DIM, UNDER_SHIFT, ease_out};
use crate::interpret::{Env, render_node};
use crate::style::Palette;

/// How long a slide across the whole width takes.
const SLIDE: Duration = Duration::from_millis(300);
/// A slide over a shorter distance (the rest of a released swipe) takes
/// at least this share of [`SLIDE`].
const MIN_SLIDE_SHARE: f32 = 0.4;
/// How long a session opened from the list may take to show before the
/// page slides in anyway.
const OPEN_TIMEOUT: Duration = Duration::from_millis(800);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Phase {
    /// The page covers the list.
    #[default]
    Closed,
    /// The list is shown, the page is off to the right.
    Open,
    /// A session was opened from the list: the page slides in once it
    /// shows (or after [`OPEN_TIMEOUT`]).
    Opening,
    /// The page follows the leading edge swipe, `progress` of the width to
    /// the right.
    Dragging { progress: f32 },
    /// The page slides from `from` to `to` (shares of the width to the
    /// right; 1 is the list shown).
    Moving { from: f32, to: f32, start: Instant },
}

/// A step of the swipe toward the leading edge on the shown list.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
pub(crate) enum ListSwipe {
    /// The finger went this share of the width toward the leading edge.
    Moved(f32),
    /// Released: covers the list (`true`) or uncovers it again.
    Ended(bool),
}

/// The list's state; `generation` counts moves, so a later one's end does
/// not end an earlier one.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Drawer {
    phase: Phase,
    generation: u64,
}

impl WindowView {
    /// The page under the session in a compact window: shown there also
    /// where the layout hides it (`$.view.hide_list`).
    pub(super) fn drawer_page(&self) -> Option<Node> {
        let mut page = drawer_node(&self.layout)?.clone();
        page.visible = true;
        Some(page)
    }

    /// The list is on screen, or sliding in (open, or open because no
    /// session shows).
    pub(super) fn drawer_shown(&self) -> bool {
        self.compact
            && (self.current_session().is_none()
                || match self.drawer.phase {
                    Phase::Open | Phase::Opening => true,
                    Phase::Moving { to, .. } => to >= 1.,
                    Phase::Closed | Phase::Dragging { .. } => false,
                })
    }

    /// Uncovers the list (a pop).
    pub(super) fn open_drawer(&mut self, cx: &mut Context<Self>) {
        if !self.compact {
            return;
        }
        let from = match self.drawer.phase {
            Phase::Open | Phase::Opening => return,
            Phase::Closed => 0.,
            Phase::Dragging { progress } => progress,
            Phase::Moving { .. } => self.drawer_position(cx).unwrap_or(0.),
        };
        // Without a session the list rests as the page: nothing to slide.
        let from = if self.current_session().is_none() {
            1.
        } else {
            from
        };
        self.move_drawer(from, 1., cx);
    }

    /// A swipe toward the leading edge, released at once: covers the shown
    /// list again, unless a sheet or menu is over it.
    #[cfg(test)]
    pub(crate) fn swipe_on_drawer(&mut self, cx: &mut Context<Self>) {
        if self.drawer.phase == Phase::Open && !self.modal_shown(cx) {
            self.close_drawer(cx);
        }
    }

    /// A step of the swipe toward the leading edge on the shown list (iOS,
    /// see `ios_list_swipe.rs`): the page follows the finger back over the
    /// list, unless a sheet or menu is over it, and on release slides on
    /// over it or back off it.
    #[cfg_attr(not(target_os = "ios"), allow(dead_code))]
    pub(crate) fn list_swipe(&mut self, swipe: ListSwipe, cx: &mut Context<Self>) {
        match swipe {
            ListSwipe::Moved(progress) => {
                let allowed = match self.drawer.phase {
                    Phase::Open => {
                        self.compact && self.current_session().is_some() && !self.modal_shown(cx)
                    }
                    Phase::Dragging { .. } => true,
                    _ => false,
                };
                if !allowed {
                    return;
                }
                if cx.reduce_motion() {
                    // Covers it once released.
                    self.drawer.phase = Phase::Dragging { progress: 1. };
                    return;
                }
                self.drag_drawer(1. - progress, cx);
            }
            ListSwipe::Ended(cover) => {
                self.release_drawer(!cover, cx);
            }
        }
    }

    /// Covers the list with the page (a push).
    pub(super) fn close_drawer(&mut self, cx: &mut Context<Self>) {
        let from = match self.drawer.phase {
            Phase::Closed => return,
            Phase::Open | Phase::Opening => 1.,
            Phase::Dragging { progress } => progress,
            Phase::Moving { .. } => self.drawer_position(cx).unwrap_or(1.),
        };
        self.move_drawer(from, 0., cx);
    }

    /// A session is opened from the shown list: its page slides in once
    /// the engine shows it ([`Self::session_shown`]), or after
    /// [`OPEN_TIMEOUT`] (the open failed, or is slow).
    pub(super) fn open_from_drawer(&mut self, cx: &mut Context<Self>) {
        // The page is shown: nothing to slide.
        if !self.drawer_shown() {
            return;
        }
        self.drawer.generation += 1;
        let generation = self.drawer.generation;
        self.drawer.phase = Phase::Opening;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(OPEN_TIMEOUT).await;
            let _ = this.update(cx, |v, cx| {
                if v.drawer.phase == Phase::Opening && v.drawer.generation == generation {
                    v.close_drawer(cx);
                }
            });
        })
        .detach();
    }

    /// The engine shows another session: the page of one opened from the
    /// list slides in.
    pub(super) fn session_shown(&mut self, cx: &mut Context<Self>) {
        if self.drawer.phase == Phase::Opening {
            self.close_drawer(cx);
        }
    }

    /// Whether the leading edge swipe would uncover the list: a compact
    /// window showing a session without a parent, with the list covered
    /// and nothing over the page.
    pub(super) fn drawer_drag_allowed(&self, cx: &App) -> bool {
        self.compact
            && self.current_session().is_some()
            && self.header.parent.is_none()
            && matches!(self.drawer.phase, Phase::Closed | Phase::Dragging { .. })
            && !self.modal_shown(cx)
    }

    /// The leading edge swipe moved the page `progress` of the width.
    pub(super) fn drag_drawer(&mut self, progress: f32, cx: &mut Context<Self>) {
        if cx.reduce_motion() {
            return;
        }
        self.drawer.phase = Phase::Dragging {
            progress: progress.clamp(0., 1.),
        };
        cx.notify();
    }

    /// The swipe moving the page was released: on to the list
    /// (`commit`), or over it. Whether it was dragging the page.
    pub(super) fn release_drawer(&mut self, commit: bool, cx: &mut Context<Self>) -> bool {
        let Phase::Dragging { progress } = self.drawer.phase else {
            return false;
        };
        self.move_drawer(progress, if commit { 1. } else { 0. }, cx);
        if commit {
            self.compose();
        }
        true
    }

    /// Slides the page from `from` to `to`, at once when the system asks
    /// for reduced motion.
    fn move_drawer(&mut self, from: f32, to: f32, cx: &mut Context<Self>) {
        self.drawer.generation += 1;
        let generation = self.drawer.generation;
        let rest = if to >= 1. { Phase::Open } else { Phase::Closed };
        let duration = slide_time(from, to);
        if cx.reduce_motion() || duration.is_zero() {
            self.drawer.phase = rest;
            cx.notify();
            return;
        }
        self.drawer.phase = Phase::Moving {
            from,
            to,
            start: cx.background_executor().now(),
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            let _ = this.update(cx, |v, cx| {
                if v.drawer.generation == generation
                    && matches!(v.drawer.phase, Phase::Moving { .. })
                {
                    v.drawer.phase = rest;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// While the page moves over the list: how far it is to the right, as
    /// a share of the width.
    pub(super) fn drawer_position(&self, cx: &App) -> Option<f32> {
        match self.drawer.phase {
            Phase::Dragging { progress } => Some(progress),
            Phase::Moving { from, to, start } => {
                let elapsed = cx.background_executor().now().duration_since(start);
                let total = slide_time(from, to).as_secs_f32().max(f32::EPSILON);
                let t = (elapsed.as_secs_f32() / total).clamp(0., 1.);
                Some(from + (to - from) * ease_out(t))
            }
            _ => None,
        }
    }

    /// The page's layer: `page` drawn clear of the insets (`insets`, with
    /// `bottom` for the home indicator and the keyboard) on `band`, moved
    /// to the right while it slides over the list.
    pub(super) fn render_page_layer(
        &self,
        page: AnyElement,
        band: Option<Hsla>,
        bottom: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let insets = window.insets();
        let layer = div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .when_some(band, |d, c| d.bg(c))
            .pt(insets.safe_area.top)
            .pl(insets.safe_area.left)
            .pr(insets.safe_area.right)
            .pb(bottom);
        let moved = self.compact.then(|| self.drawer_position(cx)).flatten();
        let Some(position) = moved else {
            return layer.child(page).into_any_element();
        };
        if matches!(self.drawer.phase, Phase::Moving { .. }) {
            window.request_animation_frame();
        }
        let width = window.viewport_size().width;
        layer
            .left(width * position)
            .shadow_lg()
            .child(page)
            .into_any_element()
    }

    /// The list: over the page while it rests shown, under it while the
    /// page moves; `bottom` is the inset at the bottom (home indicator,
    /// keyboard). `None` while the page covers it.
    pub(super) fn render_drawer(
        &self,
        env: &Env,
        bottom: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.compact {
            return None;
        }
        // No session: the list is the page.
        let resting = self.current_session().is_none()
            || matches!(self.drawer.phase, Phase::Open | Phase::Opening);
        let position = self.drawer_position(cx);
        if !resting && position.is_none() {
            return None;
        }
        let sidebar = self.drawer_page()?;

        let p = *Palette::global(cx);
        let insets = window.insets();
        let width = window.viewport_size().width;
        let panel = div()
            .id("drawer-panel")
            .absolute()
            .top_0()
            .bottom_0()
            .w(width)
            .flex()
            .flex_col()
            // Opaque: the Mac's sidebar lets the window show through, where
            // the page is now.
            .bg(p.window.blend(p.sidebar))
            .pt(insets.safe_area.top)
            .pl(insets.safe_area.left)
            .pr(insets.safe_area.right)
            .pb(bottom)
            // A swipe to the left covers it again: `swipe_on_drawer`, from
            // UIKit's recognizer (GPUI's iOS drag is a scroll).
            .child(render_node(&sidebar, env, cx));
        let layer = div().id("drawer").absolute().top_0().left_0().size_full();
        // The pointer does not reach the page behind it. On a touch screen
        // the window under the finger takes the end of a swipe.
        let layer = layer.when(!self.touch, |d| d.occlude());
        if resting {
            // Over the layout, under its sheets, layers and menus (see
            // `interpret::priority`).
            return Some(deferred(layer.child(panel)).into_any_element());
        }
        // Under the page, which covers `covered` of it: it moves a little
        // to the left and dims, and takes no tap.
        let covered = 1. - position.unwrap_or(1.);
        Some(
            layer
                .child(
                    panel.left(-width * UNDER_SHIFT * covered).child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .bg(black().opacity(UNDER_DIM * covered)),
                    ),
                )
                .into_any_element(),
        )
    }

    /// Nothing takes a tap while the page slides over the list. Not while
    /// it follows the swipe: the swipe's end goes to the element under the
    /// finger, the window's, which the shield would hide.
    pub(super) fn render_drawer_shield(&self) -> Option<AnyElement> {
        (self.compact && matches!(self.drawer.phase, Phase::Moving { .. })).then(|| {
            div()
                .id("drawer-slide-shield")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .occlude()
                .into_any_element()
        })
    }
}

/// How long a slide from `from` to `to` takes.
fn slide_time(from: f32, to: f32) -> Duration {
    let distance = (to - from).abs();
    if distance <= f32::EPSILON {
        return Duration::ZERO;
    }
    SLIDE.mul_f32(distance.max(MIN_SLIDE_SHARE))
}

/// The container that is the page under the session in a compact window.
fn drawer_node(node: &Node) -> Option<&Node> {
    match &node.kind {
        NodeKind::Column(p) | NodeKind::Row(p) if p.drawer => Some(node),
        _ => node.children.iter().find_map(drawer_node),
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, MIN_SLIDE_SHARE, SLIDE, slide_time};

    #[test]
    fn a_shorter_slide_is_quicker_but_not_instant() {
        assert_eq!(slide_time(0., 1.), SLIDE);
        assert_eq!(slide_time(1., 0.), SLIDE);
        assert_eq!(slide_time(0.5, 0.5), Duration::ZERO);
        assert!(slide_time(0.8, 1.) < SLIDE);
        assert!(slide_time(0.99, 1.) >= SLIDE.mul_f32(MIN_SLIDE_SHARE));
    }
}
