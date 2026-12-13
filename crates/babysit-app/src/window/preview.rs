//! The image preview: an image of the transcript as large as fits the
//! window.
//!
//! On the Mac it is a sheet over a dimmed backdrop, inside a margin; a
//! trackpad's pinch or a double click zooms it, a scroll moves it while
//! zoomed in, and a click beside it closes it.
//!
//! On a touch screen it is a viewer as Photos has: the image contained in
//! the whole screen over black. A pinch (see `crate::ios_pinch`) zooms
//! about the fingers and moves with them, giving way past its limits and
//! settling back; released well below the fitted size it closes. One
//! finger moves the zoomed image (in any direction, coasting when thrown),
//! or, at the fitted size, drags it away: released far enough or thrown,
//! the preview closes, else the image springs back. A double tap zooms; a
//! tap shows or hides the close button.

mod gesture;

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

pub use gesture::Zoom;
use gesture::{Motion, Velocity};

use super::{Download, WindowView};
use crate::style::{self, Palette};

/// Space kept around the image at its fitted size (the Mac's sheet).
const MARGIN: f32 = 48.;
/// A touch that moves less than this is a tap.
const TAP_SLOP: f32 = 10.;
/// A second tap within this time (and [`DOUBLE_TAP_SLOP`]) is a double tap;
/// a single tap acts once it has passed.
const DOUBLE_TAP: Duration = Duration::from_millis(300);
const DOUBLE_TAP_SLOP: f32 = 40.;
/// The close button on a touch screen: its circle and the room a finger
/// hits, from the safe area's top right corner.
const CLOSE_SIZE: f32 = 30.;
const CLOSE_HIT: f32 = 44.;
const CLOSE_INSET: (f32, f32) = (8., 12.);

/// An image shown in the preview.
pub struct Preview {
    pub(super) image: Arc<Image>,
    /// Its size in pixels, when its header could be read.
    pub(super) size: Option<(f32, f32)>,
    pub(super) zoom: Zoom,
    /// The touch viewer rather than the Mac's sheet.
    touch: bool,
    /// How far a dismiss drag has moved the image.
    dismiss: (f32, f32),
    /// Whether the close button shows (a tap toggles it on touch).
    chrome: bool,
    motion: Motion,
    last_tick: Option<Instant>,
    /// Closing: the preview goes once the image is out of sight.
    closing: bool,
    /// The finger on the image, while one is.
    finger: Option<Finger>,
    /// Where the fingers of a pinch were at its last step.
    pinch_at: Option<(f32, f32)>,
    last_tap: Option<(Instant, (f32, f32))>,
    /// Counts taps, so a single tap waiting for [`DOUBLE_TAP`] knows
    /// whether another came.
    taps: u64,
}

/// A finger on the touch viewer.
struct Finger {
    start: (f32, f32),
    last: (f32, f32),
    /// Past [`TAP_SLOP`]: a drag, not a tap.
    moved: bool,
    /// Moving the zoomed image rather than dragging it away.
    pans: bool,
    velocity: Velocity,
}

impl Preview {
    fn new(image: Arc<Image>, size: Option<(f32, f32)>, touch: bool) -> Self {
        Self {
            image,
            size,
            zoom: Zoom::default(),
            touch,
            dismiss: (0., 0.),
            chrome: true,
            motion: Motion::default(),
            last_tick: None,
            closing: false,
            finger: None,
            pinch_at: None,
            last_tap: None,
            taps: 0,
        }
    }

    fn fitted(&self, view: (f32, f32)) -> (f32, f32) {
        fitted(self.size, view, if self.touch { 0. } else { MARGIN })
    }

    /// Ends a dismiss drag's look into the zoom (a pinch takes over from
    /// it), so nothing jumps.
    fn fold_dismiss(&mut self, view: (f32, f32)) {
        let shrink = gesture::dismiss_scale(gesture::dismiss_progress(self.dismiss, view));
        self.zoom.scale *= shrink;
        self.zoom.offset.0 += self.dismiss.0;
        self.zoom.offset.1 += self.dismiss.1;
        self.dismiss = (0., 0.);
    }

    /// Whether the image is out of sight (closing).
    fn gone(&self, view: (f32, f32)) -> bool {
        let fit = self.fitted(view);
        let h = fit.1 * self.zoom.scale;
        self.zoom.scale <= 0.35
            || (self.zoom.offset.1 + self.dismiss.1).abs() >= (view.1 + h) / 2.
            || (self.zoom.offset.0 + self.dismiss.0).abs()
                >= (view.0 + fit.0 * self.zoom.scale) / 2.
    }

    /// The backdrop's opacity: it fades as the image is dragged away or
    /// pinched small.
    fn backdrop(&self, view: (f32, f32)) -> f32 {
        let base = if self.touch {
            1.
        } else if self.zoom.zoomed() {
            0.85
        } else {
            0.55
        };
        let dragged = 1. - gesture::dismiss_progress(self.dismiss, view);
        let pinched = if self.zoom.scale < 1. {
            ((self.zoom.scale - 0.3) / 0.7).clamp(0., 1.)
        } else {
            1.
        };
        base * dragged * pinched
    }
}

/// The size `size` (pixels, when known) is shown at in a window of `view`:
/// as large as fits inside `margin`, its aspect kept; without a size, the
/// whole room (the image is contained in it).
fn fitted(size: Option<(f32, f32)>, view: (f32, f32), margin: f32) -> (f32, f32) {
    let room = (
        (view.0 - 2. * margin).max(40.),
        (view.1 - 2. * margin).max(40.),
    );
    match size {
        Some((w, h)) if w > 0. && h > 0. => {
            let scale = (room.0 / w).min(room.1 / h);
            (w * scale, h * scale)
        }
        _ => room,
    }
}

fn viewport(window: &Window) -> (f32, f32) {
    let v = window.viewport_size();
    (f32::from(v.width), f32::from(v.height))
}

/// `p` (window coordinates) from the window's center.
fn from_center(p: Point<Pixels>, view: (f32, f32)) -> (f32, f32) {
    (f32::from(p.x) - view.0 / 2., f32::from(p.y) - view.1 / 2.)
}

fn distance(a: (f32, f32), b: (f32, f32)) -> f32 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// The touch viewer's close button's hit area, in window coordinates.
fn close_hit_area(window: &Window) -> Bounds<Pixels> {
    let safe = window.insets().safe_area;
    let view = viewport(window);
    let center = (
        view.0 - f32::from(safe.right) - CLOSE_INSET.1 - CLOSE_SIZE / 2.,
        f32::from(safe.top) + CLOSE_INSET.0 + CLOSE_SIZE / 2.,
    );
    Bounds::new(
        point(px(center.0 - CLOSE_HIT / 2.), px(center.1 - CLOSE_HIT / 2.)),
        size(px(CLOSE_HIT), px(CLOSE_HIT)),
    )
}

impl WindowView {
    /// Opens the preview on `image` (`size` in pixels, when known).
    pub fn open_preview(
        &mut self,
        image: Arc<Image>,
        size: Option<(f32, f32)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preview = Some(Preview::new(image, size, cfg!(target_os = "ios")));
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// Closes the preview; the composer gets focus again.
    pub fn close_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preview.take().is_some() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn preview_open(&self) -> bool {
        self.preview.is_some()
    }

    #[cfg(test)]
    pub fn preview_zoom(&self) -> Option<Zoom> {
        self.preview.as_ref().map(|p| p.zoom)
    }

    /// The open preview's dismiss offset and whether its close button shows.
    #[cfg(test)]
    pub fn preview_touch_state(&self) -> Option<((f32, f32), bool)> {
        self.preview.as_ref().map(|p| (p.dismiss, p.chrome))
    }

    /// Makes the open preview the touch viewer (as on iOS).
    #[cfg(test)]
    pub fn set_preview_touch(&mut self) {
        if let Some(p) = self.preview.as_mut() {
            p.touch = true;
        }
    }

    /// Changes the preview's zoom at once with `f(zoom, fitted size, window
    /// size)`.
    pub(super) fn update_preview_zoom(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Zoom, (f32, f32), (f32, f32)),
    ) {
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        let view = viewport(window);
        let before = p.zoom;
        p.motion = Motion::default();
        let fit = p.fitted(view);
        f(&mut p.zoom, fit, view);
        if p.zoom != before {
            cx.notify();
        }
    }

    /// Animates a double click's or double tap's zoom at `at`.
    fn toggle_preview_zoom(&mut self, at: Point<Pixels>, window: &Window, cx: &mut Context<Self>) {
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        let view = viewport(window);
        let mut to = p.zoom;
        to.toggle_at(from_center(at, view), p.fitted(view), view);
        p.motion.zoom_to(p.zoom, to);
        cx.notify();
    }

    /// Advances the preview's animation to now (called as the window
    /// renders), asking for another frame while it moves.
    pub(super) fn tick_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let view = viewport(window);
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        if !p.motion.active() {
            p.last_tick = None;
        } else {
            let dt = p
                .last_tick
                .map_or(1. / 60., |t| now.duration_since(t).as_secs_f32())
                .min(1. / 20.);
            p.last_tick = Some(now);
            p.motion.tick(&mut p.zoom, &mut p.dismiss, dt);
        }
        if p.closing && (!p.motion.active() || p.gone(view)) {
            cx.defer_in(window, |v, window, cx| v.close_preview(window, cx));
        } else if p.motion.active() {
            window.request_animation_frame();
        }
    }

    /// A pinch's step (a trackpad's, or two fingers on a touch screen).
    fn preview_pinch(&mut self, e: &PinchEvent, window: &Window, cx: &mut Context<Self>) {
        let view = viewport(window);
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        if p.closing {
            return;
        }
        let at = from_center(e.position, view);
        let fit = p.fitted(view);
        if e.phase == TouchPhase::Started || p.motion.active() {
            p.motion = Motion::default();
            p.finger = None;
            p.fold_dismiss(view);
        }
        let moved = p
            .pinch_at
            .map_or((0., 0.), |last| (at.0 - last.0, at.1 - last.1));
        p.zoom.pinch(1. + e.delta, at, moved, fit, view);
        p.pinch_at = Some(at);
        if matches!(e.phase, TouchPhase::Ended | TouchPhase::Cancelled) {
            p.pinch_at = None;
            if p.touch && p.zoom.scale < gesture::PINCH_CLOSE {
                p.closing = true;
                let to = Zoom {
                    scale: 0.2,
                    ..p.zoom
                };
                p.motion.zoom_to(p.zoom, to);
            } else {
                p.motion.zoom_to(p.zoom, p.zoom.settled(at, fit, view));
            }
        }
        cx.notify();
    }

    /// A finger on the touch viewer (a touch GPUI offers to drag): returns
    /// whether the preview takes it. It takes every touch but one on the
    /// close button, which stays a tap.
    fn preview_touch(
        &mut self,
        e: &TouchDragEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let now = cx.background_executor().now();
        let view = viewport(window);
        let close = close_hit_area(window);
        let Some(p) = self.preview.as_mut() else {
            return false;
        };
        if !p.touch {
            return false;
        }
        let at = from_center(e.position, view);
        let fit = p.fitted(view);
        match e.phase {
            TouchPhase::Started => {
                if p.closing || (p.chrome && close.contains(&e.start_position)) {
                    return false;
                }
                p.motion = Motion::default();
                let mut velocity = Velocity::default();
                velocity.add(now, at);
                p.finger = Some(Finger {
                    start: at,
                    last: at,
                    moved: false,
                    pans: p.zoom.zoomed(),
                    velocity,
                });
            }
            TouchPhase::Moved => {
                let Some(f) = p.finger.as_mut() else {
                    return true;
                };
                f.velocity.add(now, at);
                let from = if f.moved {
                    f.last
                } else if distance(at, f.start) > TAP_SLOP {
                    f.moved = true;
                    f.start
                } else {
                    return true;
                };
                f.last = at;
                let delta = (at.0 - from.0, at.1 - from.1);
                if f.pans {
                    p.zoom.drag(delta, fit, view);
                } else {
                    p.dismiss = (p.dismiss.0 + delta.0, p.dismiss.1 + delta.1);
                }
                cx.notify();
            }
            TouchPhase::Ended | TouchPhase::Cancelled => {
                let Some(f) = p.finger.take() else {
                    return true;
                };
                let velocity = if e.phase == TouchPhase::Ended {
                    f.velocity.at(now)
                } else {
                    (0., 0.)
                };
                if !f.moved {
                    if e.phase == TouchPhase::Ended {
                        self.preview_tap(e.position, now, window, cx);
                    }
                    return true;
                }
                if f.pans {
                    p.motion.coast(p.zoom, velocity, fit, view);
                    // Stretched past an edge with no speed: back to it.
                    if !p.motion.active() {
                        p.motion.zoom_to(p.zoom, p.zoom.settled(at, fit, view));
                    }
                } else if e.phase == TouchPhase::Ended
                    && gesture::dismiss_commits(p.dismiss, velocity, view)
                {
                    p.closing = true;
                    let away = view.1 * p.dismiss.1.signum();
                    let sideways = p.dismiss.0 + velocity.0 * 0.15;
                    p.motion.dismiss_to(p.dismiss, velocity, (sideways, away));
                } else {
                    p.motion.dismiss_to(p.dismiss, velocity, (0., 0.));
                }
                cx.notify();
            }
        }
        true
    }

    /// A tap on the touch viewer: a double tap zooms at once; a single one
    /// shows or hides the close button once no second tap came.
    fn preview_tap(
        &mut self,
        at: Point<Pixels>,
        now: Instant,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        let here = (f32::from(at.x), f32::from(at.y));
        p.taps += 1;
        let double = p.last_tap.is_some_and(|(t, last)| {
            now.duration_since(t) <= DOUBLE_TAP && distance(here, last) <= DOUBLE_TAP_SLOP
        });
        if double {
            p.last_tap = None;
            self.toggle_preview_zoom(at, window, cx);
            return;
        }
        p.last_tap = Some((now, here));
        let tap = p.taps;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DOUBLE_TAP).await;
            let _ = this.update(cx, |v, cx| {
                if let Some(p) = v.preview.as_mut()
                    && p.taps == tap
                {
                    p.chrome = !p.chrome;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The preview over its backdrop. On the Mac a click on the backdrop
    /// closes it unless the image is zoomed in; the close button and Esc
    /// always do.
    pub(super) fn render_preview(
        &self,
        p: &Preview,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pal = *Palette::global(cx);
        let view = viewport(window);
        let fit = p.fitted(view);
        let progress = gesture::dismiss_progress(p.dismiss, view);
        let scale = p.zoom.scale * gesture::dismiss_scale(progress);
        let (w, h) = (fit.0 * scale, fit.1 * scale);
        let left = view.0 / 2. + p.zoom.offset.0 + p.dismiss.0 - w / 2.;
        let top = view.1 / 2. + p.zoom.offset.1 + p.dismiss.1 - h / 2.;
        let mut image = img(p.image.clone()).size_full();
        if p.size.is_none() {
            image = image.object_fit(ObjectFit::Contain);
        }
        let zoomed = p.zoom.zoomed();
        let touch = p.touch;
        let close_button = if touch {
            let hit = close_hit_area(window);
            div()
                .id("image-preview-close")
                .absolute()
                .left(hit.origin.x)
                .top(hit.origin.y)
                .size(hit.size.width)
                .flex()
                .items_center()
                .justify_center()
                .opacity(if p.chrome { 1. - progress } else { 0. })
                .child(
                    div()
                        .size(px(CLOSE_SIZE))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(hsla(0., 0., 0.2, 0.75))
                        .child(
                            Icon::new(IconName::Close)
                                .with_size(px(14.))
                                .text_color(white()),
                        ),
                )
        } else {
            div()
                .id("image-preview-close")
                .absolute()
                .top(px(16.))
                .right(px(16.))
                .size(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(pal.window)
                .border_1()
                .border_color(pal.separator)
                .shadow_sm()
                .cursor_pointer()
                .child(
                    Icon::new(IconName::Close)
                        .with_size(px(14.))
                        .text_color(pal.secondary),
                )
        };
        let shown = !touch || p.chrome;
        let close_button = close_button
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |v, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if shown {
                    v.close_preview(window, cx)
                }
            }))
            .test_support();
        let download = p.image.clone();
        let image = div()
            .id("image-preview-image")
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(w))
            .h(px(h))
            .when(!zoomed && !touch, |d| {
                d.rounded(px(style::RADIUS)).shadow_lg()
            })
            .overflow_hidden()
            .on_click(cx.listener(|v, e: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if e.click_count() == 2 {
                    v.toggle_preview_zoom(e.position(), window, cx);
                }
            }))
            .child(image);
        // On the Mac: Download in its context menu, or dragged out.
        let image = crate::interpret::downloadable(
            image,
            cx.entity().downgrade(),
            Rc::new(move |_| Some(Download::Image(download.clone()))),
        );
        // A touch on the viewer is the preview's from its start (not a
        // scroll or a tap GPUI recognizes), so it moves in any direction.
        let this = cx.entity().downgrade();
        let touches = canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let this = this.clone();
                window.on_mouse_event(move |e: &TouchDragEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let Some(this) = this.upgrade() else {
                        return;
                    };
                    let taken = this.update(cx, |v, cx| v.preview_touch(e, window, cx));
                    if taken {
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                });
            },
        )
        .absolute()
        .size_full();
        div()
            .id("image-preview")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .overflow_hidden()
            .bg(hsla(0., 0., 0., p.backdrop(view)))
            // Not a window move or a text selection under the sheet.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |v, _: &ClickEvent, window, cx| {
                if !zoomed && !touch {
                    v.close_preview(window, cx)
                }
            }))
            .on_pinch(cx.listener(|v, e: &PinchEvent, window, cx| {
                cx.stop_propagation();
                v.preview_pinch(e, window, cx);
            }))
            // The transcript under the sheet does not scroll.
            .on_scroll(cx.listener(|v, e: &ScrollEvent, window, cx| {
                cx.stop_propagation();
                let d = e.delta.pixel_delta(window.line_height());
                v.update_preview_zoom(window, cx, |z, fit, view| {
                    z.pan((f32::from(d.x), f32::from(d.y)), fit, view)
                });
            }))
            .child(touches)
            .child(image)
            .child(close_button)
            .test_support()
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI's `test` attribute would replace the standard one.
    use super::{MARGIN, fitted};

    const VIEW: (f32, f32) = (800., 600.);

    #[test]
    fn fitted_keeps_the_aspect_inside_the_margins() {
        assert_eq!(fitted(Some((1000., 500.)), VIEW, MARGIN), (704., 352.));
        let (w, h) = fitted(Some((100., 1000.)), VIEW, MARGIN);
        assert!((w - 50.4).abs() < 1e-3 && (h - 504.).abs() < 1e-3);
        assert_eq!(fitted(None, VIEW, MARGIN), (704., 504.));
        // The touch viewer: contained in the whole window.
        assert_eq!(fitted(Some((1000., 500.)), VIEW, 0.), (800., 400.));
    }
}
