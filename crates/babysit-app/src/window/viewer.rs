//! The states of the layout's `image_viewer` nodes: an image as large as
//! fits the room of its node, and its zoom, pan and gestures. They move
//! here alone: a component hears of a change between the fitted size and
//! zoomed in (`on_zoom`), of a tap (`on_tap`) and, through its `layer`'s
//! `dismiss`, of an image dragged away, never of a step of a gesture.
//!
//! On the Mac a trackpad's pinch or a double click zooms the image and a
//! scroll moves it while zoomed in.
//!
//! On a touch screen it is a viewer as Photos has. A pinch (see
//! `crate::ios_pinch`) zooms about the fingers and moves with them, giving
//! way past its limits and settling back; released well below the fitted
//! size it closes. One finger moves the zoomed image (in any direction,
//! coasting when thrown), or, at the fitted size, drags it away: released
//! far enough or thrown, it closes, else it springs back. A double tap
//! zooms. Closing needs a `layer` with a `dismiss` around it.

mod gesture;

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use babysit_app_core::ui::{ActionProp, Length, Node, NodeKind, Picture};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde_json::Value;

pub use gesture::Zoom;
use gesture::{Motion, Velocity};

use super::{Download, WindowView};
use crate::style;

/// A touch that moves less than this is a tap.
const TAP_SLOP: f32 = 10.;
/// A second tap within this time (and [`DOUBLE_TAP_SLOP`]) is a double tap;
/// a single tap acts once it has passed.
const DOUBLE_TAP: Duration = Duration::from_millis(300);
const DOUBLE_TAP_SLOP: f32 = 40.;

/// The state of an `image_viewer`.
pub(super) struct Viewer {
    picture: Picture,
    margin: Length,
    /// The window's text size relative to the default, which `margin`
    /// follows.
    scale: f32,
    on_zoom: Option<ActionProp>,
    on_tap: Option<ActionProp>,
    /// The `dismiss` of the layer around it.
    dismiss_action: Option<ActionProp>,
    /// Where its node was drawn last, in window coordinates.
    bounds: Bounds<Pixels>,
    zoom: Zoom,
    /// What `on_zoom` was told last.
    told_zoomed: bool,
    touch: bool,
    /// How far a dismiss drag has moved the image.
    dismiss: (f32, f32),
    motion: Motion,
    last_tick: Option<Instant>,
    /// Closing: the layer is dismissed once the image is out of sight.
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

/// A finger on the viewer.
struct Finger {
    start: (f32, f32),
    last: (f32, f32),
    /// Past [`TAP_SLOP`]: a drag, not a tap.
    moved: bool,
    /// Moving the zoomed image rather than dragging it away.
    pans: bool,
    velocity: Velocity,
}

/// What a viewer looks like in a frame.
#[derive(Clone)]
pub struct Frame {
    picture: Picture,
    margin: f32,
    zoom: Zoom,
    dismiss: (f32, f32),
    touch: bool,
    /// How far a dismiss drag has gone, from 0 to 1.
    pub progress: f32,
    /// What is left of the darkness of the layer behind it: it fades as
    /// the image is dragged away or pinched small.
    pub backdrop: f32,
}

/// The image the app draws for `picture`.
pub fn image_of(picture: &Picture) -> Option<Arc<Image>> {
    picture.data().clone().downcast::<Image>().ok()
}

impl Viewer {
    fn new(picture: Picture) -> Self {
        Self {
            picture,
            margin: Length::Text(0.),
            scale: 1.,
            on_zoom: None,
            on_tap: None,
            dismiss_action: None,
            bounds: Bounds::default(),
            zoom: Zoom::default(),
            told_zoomed: false,
            touch: false,
            dismiss: (0., 0.),
            motion: Motion::default(),
            last_tick: None,
            closing: false,
            finger: None,
            pinch_at: None,
            last_tap: None,
            taps: 0,
        }
    }

    fn view(&self) -> (f32, f32) {
        size_of(self.bounds)
    }

    /// The margin drawn. It keeps clear of the buttons beside the image,
    /// which do not shrink with smaller text, so neither does it.
    fn margin(&self) -> f32 {
        self.margin.height_at(self.scale)
    }

    /// Tests: how large the image is before any zoom.
    #[cfg(test)]
    pub(super) fn fitted_size(&self) -> (f32, f32) {
        self.fitted()
    }

    fn fitted(&self) -> (f32, f32) {
        fitted(self.picture.size(), self.view(), self.margin())
    }

    /// `p` (window coordinates) from the viewer's center.
    fn centered(&self, p: Point<Pixels>) -> (f32, f32) {
        let c = self.bounds.center();
        (f32::from(p.x - c.x), f32::from(p.y - c.y))
    }

    /// Ends a dismiss drag's look into the zoom (a pinch takes over from
    /// it), so nothing jumps.
    fn fold_dismiss(&mut self) {
        let shrink = gesture::dismiss_scale(gesture::dismiss_progress(self.dismiss, self.view()));
        self.zoom.scale *= shrink;
        self.zoom.offset.0 += self.dismiss.0;
        self.zoom.offset.1 += self.dismiss.1;
        self.dismiss = (0., 0.);
    }

    /// Whether the image is out of sight (closing).
    fn gone(&self) -> bool {
        let (view, fit) = (self.view(), self.fitted());
        let h = fit.1 * self.zoom.scale;
        self.zoom.scale <= 0.35
            || (self.zoom.offset.1 + self.dismiss.1).abs() >= (view.1 + h) / 2.
            || (self.zoom.offset.0 + self.dismiss.0).abs()
                >= (view.0 + fit.0 * self.zoom.scale) / 2.
    }

    fn frame(&self) -> Frame {
        let progress = gesture::dismiss_progress(self.dismiss, self.view());
        let pinched = if self.zoom.scale < 1. {
            ((self.zoom.scale - 0.3) / 0.7).clamp(0., 1.)
        } else {
            1.
        };
        Frame {
            picture: self.picture.clone(),
            margin: self.margin(),
            zoom: self.zoom,
            dismiss: self.dismiss,
            touch: self.touch,
            progress,
            backdrop: (1. - progress) * pinched,
        }
    }

    /// Advances the animation to `now`. Returns whether the image went out
    /// of sight, closing.
    fn tick(&mut self, now: Instant) -> bool {
        if !self.motion.active() {
            self.last_tick = None;
        } else {
            let dt = self
                .last_tick
                .map_or(1. / 60., |t| now.duration_since(t).as_secs_f32())
                .min(1. / 20.);
            self.last_tick = Some(now);
            self.motion.tick(&mut self.zoom, &mut self.dismiss, dt);
        }
        self.closing && (!self.motion.active() || self.gone())
    }

    fn pinch(&mut self, e: &PinchEvent) {
        if self.closing {
            return;
        }
        let at = self.centered(e.position);
        let (fit, view) = (self.fitted(), self.view());
        if e.phase == TouchPhase::Started || self.motion.active() {
            self.motion = Motion::default();
            self.finger = None;
            self.fold_dismiss();
        }
        let moved = self
            .pinch_at
            .map_or((0., 0.), |last| (at.0 - last.0, at.1 - last.1));
        self.zoom.pinch(1. + e.delta, at, moved, fit, view);
        self.pinch_at = Some(at);
        if matches!(e.phase, TouchPhase::Ended | TouchPhase::Cancelled) {
            self.pinch_at = None;
            let closes = self.touch && self.dismiss_action.is_some();
            if closes && self.zoom.scale < gesture::PINCH_CLOSE {
                self.closing = true;
                let to = Zoom {
                    scale: 0.2,
                    ..self.zoom
                };
                self.motion.zoom_to(self.zoom, to);
            } else {
                let to = self.zoom.settled(at, fit, view);
                self.motion.zoom_to(self.zoom, to);
            }
        }
    }

    /// Moves the zoomed image with a scroll; whether it is zoomed.
    fn scroll(&mut self, delta: (f32, f32)) -> bool {
        let (fit, view) = (self.fitted(), self.view());
        self.motion = Motion::default();
        self.zoom.pan(delta, fit, view);
        self.zoom.zoomed()
    }

    /// Animates a double click's or double tap's zoom at `at`.
    fn toggle_zoom(&mut self, at: Point<Pixels>) {
        let mut to = self.zoom;
        to.toggle_at(self.centered(at), self.fitted(), self.view());
        self.motion.zoom_to(self.zoom, to);
    }

    /// A finger on the viewer.
    fn touch(&mut self, e: &TouchDragEvent, now: Instant) -> Touched {
        if !self.touch {
            return Touched::Left;
        }
        let at = self.centered(e.position);
        let (fit, view) = (self.fitted(), self.view());
        match e.phase {
            TouchPhase::Started => {
                // At the fitted size with nothing to dismiss the finger is
                // not its: it may scroll what the viewer is in.
                if self.closing || !(self.zoom.zoomed() || self.dismiss_action.is_some()) {
                    return Touched::Left;
                }
                self.motion = Motion::default();
                let mut velocity = Velocity::default();
                velocity.add(now, at);
                self.finger = Some(Finger {
                    start: at,
                    last: at,
                    moved: false,
                    pans: self.zoom.zoomed(),
                    velocity,
                });
            }
            TouchPhase::Moved => {
                let Some(f) = self.finger.as_mut() else {
                    return Touched::Taken;
                };
                f.velocity.add(now, at);
                let from = if f.moved {
                    f.last
                } else if distance(at, f.start) > TAP_SLOP {
                    f.moved = true;
                    f.start
                } else {
                    return Touched::Taken;
                };
                f.last = at;
                let delta = (at.0 - from.0, at.1 - from.1);
                if f.pans {
                    self.zoom.drag(delta, fit, view);
                } else {
                    self.dismiss = (self.dismiss.0 + delta.0, self.dismiss.1 + delta.1);
                }
            }
            TouchPhase::Ended | TouchPhase::Cancelled => {
                let Some(f) = self.finger.take() else {
                    return Touched::Taken;
                };
                let ended = e.phase == TouchPhase::Ended;
                let velocity = if ended { f.velocity.at(now) } else { (0., 0.) };
                if !f.moved {
                    return if ended { Touched::Tap } else { Touched::Taken };
                }
                if f.pans {
                    self.motion.coast(self.zoom, velocity, fit, view);
                    // Stretched past an edge with no speed: back to it.
                    if !self.motion.active() {
                        let to = self.zoom.settled(at, fit, view);
                        self.motion.zoom_to(self.zoom, to);
                    }
                } else if ended && gesture::dismiss_commits(self.dismiss, velocity, view) {
                    self.closing = true;
                    let away = view.1 * self.dismiss.1.signum();
                    let sideways = self.dismiss.0 + velocity.0 * 0.15;
                    self.motion
                        .dismiss_to(self.dismiss, velocity, (sideways, away));
                } else {
                    self.motion.dismiss_to(self.dismiss, velocity, (0., 0.));
                }
            }
        }
        Touched::Taken
    }

    /// A tap at `at`: whether it is the second of a double tap.
    fn tapped_twice(&mut self, at: Point<Pixels>, now: Instant) -> bool {
        let here = (f32::from(at.x), f32::from(at.y));
        let double = self.last_tap.is_some_and(|(t, last)| {
            now.duration_since(t) <= DOUBLE_TAP && distance(here, last) <= DOUBLE_TAP_SLOP
        });
        self.last_tap = (!double).then_some((now, here));
        double
    }
}

/// What became of a finger's touch.
#[derive(PartialEq)]
enum Touched {
    /// Not the viewer's.
    Left,
    Taken,
    /// Taken, and it was a tap.
    Tap,
}

fn size_of(b: Bounds<Pixels>) -> (f32, f32) {
    (f32::from(b.size.width), f32::from(b.size.height))
}

/// The size `size` (pixels, when known) is shown at in a room of `view`:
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

fn distance(a: (f32, f32), b: (f32, f32)) -> f32 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

impl WindowView {
    /// Keeps a state for each viewer the layout shows: it starts again with
    /// another image, and goes with its node.
    pub(super) fn sync_viewers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let layout = self.layout.clone();
        let scale = style::TextSize::global(cx).scale();
        let mut nodes = Vec::new();
        shown_viewers(&layout, None, &mut nodes);
        self.viewers
            .retain(|id, _| nodes.iter().any(|(n, _)| n.id == *id));
        for (node, dismiss) in nodes {
            let NodeKind::ImageViewer(p) = &node.kind else {
                continue;
            };
            let v = self
                .viewers
                .entry(node.id.clone())
                .or_insert_with(|| Viewer::new(p.image.clone()));
            let mut told = false;
            if v.picture != p.image {
                told = v.told_zoomed;
                let bounds = v.bounds;
                *v = Viewer::new(p.image.clone());
                v.bounds = bounds;
                v.told_zoomed = told;
            }
            v.margin = p.margin;
            v.scale = scale;
            v.touch = self.touch;
            v.on_zoom.clone_from(&p.on_zoom);
            v.on_tap.clone_from(&p.on_tap);
            v.dismiss_action = dismiss.cloned();
            if told {
                self.tell_zoom(&node.id, window, cx);
            }
        }
    }

    /// What the viewers look like now.
    pub(super) fn viewer_frames(&self) -> Rc<std::collections::HashMap<String, Frame>> {
        let frames = self.viewers.iter().map(|(id, v)| (id.clone(), v.frame()));
        Rc::new(frames.collect())
    }

    /// Changes viewer `id`; the window is drawn again, and its component
    /// told when it went from the fitted size to zoomed in or back.
    fn change_viewer<R>(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Viewer) -> R,
    ) -> Option<R> {
        let out = f(self.viewers.get_mut(id)?);
        self.tell_zoom(id, window, cx);
        cx.notify();
        Some(out)
    }

    fn tell_zoom(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(v) = self.viewers.get_mut(id) else {
            return;
        };
        let zoomed = v.zoom.zoomed();
        if std::mem::replace(&mut v.told_zoomed, zoomed) == zoomed {
            return;
        }
        let id = id.to_owned();
        // Not while the window draws.
        cx.defer_in(window, move |v, window, cx| {
            if let Some(action) = v.viewers.get(&id).and_then(|v| v.on_zoom.clone()) {
                v.run_action_about(&action, None, (&Value::Bool(zoomed)).into(), window, cx);
            }
        });
    }

    /// Advances the viewers' animations to now (called as the window
    /// renders), asking for another frame while one moves.
    pub(super) fn tick_viewers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let scale = style::TextSize::global(cx).scale();
        let ids: Vec<String> = self.viewers.keys().cloned().collect();
        for id in ids {
            let Some(v) = self.viewers.get_mut(&id) else {
                continue;
            };
            v.scale = scale;
            if v.tick(now) {
                v.closing = false;
                v.motion = Motion::default();
                let id = id.clone();
                cx.defer_in(window, move |v, window, cx| {
                    v.dismiss_viewer(&id, window, cx)
                });
            } else if v.motion.active() {
                window.request_animation_frame();
            }
            self.tell_zoom(&id, window, cx);
        }
    }

    /// The image went out of sight: its layer's `dismiss` runs. One that
    /// stays all the same shows the image again.
    fn dismiss_viewer(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(action) = self.viewers.get(id).and_then(|v| v.dismiss_action.clone()) else {
            return;
        };
        self.run_action(&action, None, None, window, cx);
        self.refresh_layout(window, cx);
        if let Some(v) = self.viewers.get_mut(id) {
            v.motion.zoom_to(v.zoom, Zoom::default());
            v.motion.dismiss_to(v.dismiss, (0., 0.), (0., 0.));
        }
        cx.notify();
    }

    /// A tap on viewer `id`, or a click: a double tap zooms at once; a
    /// single one runs `on_tap` once no second one came.
    fn tap_viewer(
        &mut self,
        id: &str,
        at: Point<Pixels>,
        double: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(v) = self.viewers.get_mut(id) else {
            return;
        };
        v.taps += 1;
        if double {
            v.toggle_zoom(at);
            return cx.notify();
        }
        if v.on_tap.is_none() {
            return;
        }
        let (tap, id) = (v.taps, id.to_owned());
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(DOUBLE_TAP).await;
            let _ = this.update_in(cx, |v, window, cx| {
                let action = v.viewers.get(&id).filter(|v| v.taps == tap);
                if let Some(action) = action.and_then(|v| v.on_tap.clone()) {
                    v.run_action(&action, None, None, window, cx);
                }
            });
        })
        .detach();
    }

    /// The zoom, the dismiss offset of the only viewer shown.
    #[cfg(test)]
    pub fn viewer_state(&self) -> Option<(Zoom, (f32, f32))> {
        self.viewers.values().next().map(|v| (v.zoom, v.dismiss))
    }
}

/// The `image_viewer` nodes shown, each with the `dismiss` of the layer
/// around it.
fn shown_viewers<'a>(
    node: &'a Node,
    dismiss: Option<&'a ActionProp>,
    out: &mut Vec<(&'a Node, Option<&'a ActionProp>)>,
) {
    if !node.shown() {
        return;
    }
    let dismiss = match &node.kind {
        NodeKind::ImageViewer(_) => return out.push((node, dismiss)),
        NodeKind::Layer(p) => p.dismiss.as_ref(),
        _ => dismiss,
    };
    for c in &node.children {
        shown_viewers(c, dismiss, out);
    }
}

/// The element of viewer `node` (element id `id`) as in `frame`. It fills
/// the room its parent leaves; the image is laid out in the room that is.
pub fn render(
    node: &str,
    id: SharedString,
    frame: Frame,
    view: WeakEntity<WindowView>,
) -> AnyElement {
    let area = SharedString::from(format!("{id}-area"));
    let (pinched, scrolled, node) = (view.clone(), view.clone(), node.to_owned());
    let (pinch_id, scroll_id) = (node.clone(), node.clone());
    let content = canvas(
        {
            let (view, node) = (view.clone(), node.clone());
            move |bounds, window, cx| {
                let _ = view.update(cx, |v, _| {
                    if let Some(v) = v.viewers.get_mut(&node) {
                        v.bounds = bounds;
                    }
                });
                // What lies over it and takes the mouse keeps a touch too.
                let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                let mut image = picture(node, id, &frame, bounds, view);
                image.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                (hitbox, image)
            }
        },
        move |_, (hitbox, mut image), window, cx| {
            // A touch on the viewer is its own from its start (not a scroll
            // or a tap GPUI recognizes), so it moves in any direction.
            window.on_mouse_event(move |e: &TouchDragEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble
                    || (e.phase == TouchPhase::Started
                        && !hitbox.is_hovered_at(e.start_position, window))
                {
                    return;
                }
                let now = cx.background_executor().now();
                let taken = view.update(cx, |v, cx| {
                    let touched = v.change_viewer(&node, window, cx, |v| v.touch(e, now));
                    if touched == Some(Touched::Tap) {
                        let double = v
                            .viewers
                            .get_mut(&node)
                            .is_some_and(|v| v.tapped_twice(e.position, now));
                        v.tap_viewer(&node, e.position, double, window, cx);
                    }
                    touched.is_some_and(|t| t != Touched::Left)
                });
                if taken.unwrap_or(false) {
                    window.prevent_default();
                    cx.stop_propagation();
                }
            });
            image.paint(window, cx);
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full();
    div()
        .id(area)
        .relative()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .overflow_hidden()
        .on_pinch(move |e: &PinchEvent, window, cx| {
            cx.stop_propagation();
            let _ = pinched.update(cx, |v, cx| {
                v.change_viewer(&pinch_id, window, cx, |v| v.pinch(e))
            });
        })
        .on_scroll(move |e: &ScrollEvent, window, cx| {
            let d = e.delta.pixel_delta(window.line_height());
            let d = (f32::from(d.x), f32::from(d.y));
            let moved = scrolled.update(cx, |v, cx| {
                v.change_viewer(&scroll_id, window, cx, |v| v.scroll(d))
            });
            if let Ok(Some(true)) = moved {
                cx.stop_propagation();
            }
        })
        .child(content)
        .into_any_element()
}

/// The image in a room of `bounds`.
fn picture(
    node: String,
    id: SharedString,
    frame: &Frame,
    bounds: Bounds<Pixels>,
    view: WeakEntity<WindowView>,
) -> AnyElement {
    let room = size_of(bounds);
    let fit = fitted(frame.picture.size(), room, frame.margin);
    let scale = frame.zoom.scale * gesture::dismiss_scale(frame.progress);
    let (w, h) = (fit.0 * scale, fit.1 * scale);
    let left = room.0 / 2. + frame.zoom.offset.0 + frame.dismiss.0 - w / 2.;
    let top = room.1 / 2. + frame.zoom.offset.1 + frame.dismiss.1 - h / 2.;
    let Some(image) = image_of(&frame.picture) else {
        return Empty.into_any_element();
    };
    let download = frame.picture.clone();
    let mut el = img(image).size_full();
    if frame.picture.size().is_none() {
        el = el.object_fit(ObjectFit::Contain);
    }
    let (clicked, touch) = (view.clone(), frame.touch);
    let el = div()
        .id(id)
        .absolute()
        .left(px(left))
        .top(px(top))
        .w(px(w))
        .h(px(h))
        // A card in its margin.
        .when(!frame.zoom.zoomed() && frame.margin > 0., |d| {
            d.rounded(px(style::RADIUS)).shadow_lg()
        })
        .overflow_hidden()
        .on_click(move |e: &ClickEvent, window, cx| {
            cx.stop_propagation();
            let _ = clicked.update(cx, |v, cx| {
                let at = e.position();
                let double = if touch {
                    let now = cx.background_executor().now();
                    let v = v.viewers.get_mut(&node);
                    v.is_some_and(|v| v.tapped_twice(at, now))
                } else if e.click_count() > 2 {
                    return;
                } else {
                    e.click_count() == 2
                };
                v.tap_viewer(&node, at, double, window, cx);
            });
        })
        .child(el);
    // On the Mac: Download in its context menu, or dragged out.
    let el = crate::interpret::downloadable(
        el,
        view,
        Rc::new(move |_| Some(Download::Image(download.clone()))),
    );
    div()
        .relative()
        .size_full()
        .child(el.test_support())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI's `test` attribute would replace the standard one.
    use super::fitted;

    const MARGIN: f32 = 48.;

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
