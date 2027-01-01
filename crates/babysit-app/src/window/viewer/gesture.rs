//! The gesture model of an `image_viewer`, apart from GPUI: zoom and pan with
//! rubber bands past their limits, the drag that dismisses the preview,
//! the velocity of a released finger, and the animation that settles all
//! of it (springs, and momentum that decelerates).
//!
//! Positions are in points from the window's center.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use gpui_kit::{SpringConfig, SpringState};

/// The most an image is zoomed in, relative to its fitted size.
pub const MAX_ZOOM: f32 = 8.;
/// The zoom a double click or a double tap goes to.
pub const DOUBLE_TAP_ZOOM: f32 = 2.5;
/// A pinch released below this (on a touch screen) closes the preview.
pub const PINCH_CLOSE: f32 = 0.7;
/// The least a pinch shrinks the image to, past its fitted size.
const MIN_PINCH: f32 = 0.3;
/// The most a pinch enlarges it to, past [`MAX_ZOOM`].
const MAX_PINCH: f32 = MAX_ZOOM * 1.5;
/// How much of a movement past a limit shows (a rubber band).
const RESIST: f32 = 0.35;

/// The springs that settle the preview: critically damped, about 0.3 s.
const SPRING: SpringConfig = SpringConfig::new(300., 34.64, 1.);
/// How fast momentum decays, per second (as UIScrollView's normal rate).
const DECAY: f32 = 2.;
/// Momentum slower than this (points per second) stops.
const MIN_SPEED: f32 = 10.;

/// How a preview is zoomed and moved: `scale` times its fitted size, its
/// center `offset` from the window's center (in points).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Zoom {
    pub scale: f32,
    pub offset: (f32, f32),
}

impl Default for Zoom {
    fn default() -> Self {
        Self {
            scale: 1.,
            offset: (0., 0.),
        }
    }
}

/// How far the image's center may be from the window's on each axis at
/// `scale`: none on an axis where it is not larger than the window.
fn room(scale: f32, fit: (f32, f32), view: (f32, f32)) -> (f32, f32) {
    (
        ((fit.0 * scale - view.0) / 2.).max(0.),
        ((fit.1 * scale - view.1) / 2.).max(0.),
    )
}

/// `offset` moved by `delta`, with what goes past `±room` resisted.
fn elastic(offset: f32, delta: f32, room: f32) -> f32 {
    let outward = (offset > room && delta > 0.) || (offset < -room && delta < 0.);
    if outward {
        return offset + delta * RESIST;
    }
    let moved = offset + delta;
    if moved.abs() > room && offset.abs() <= room {
        let edge = room * moved.signum();
        edge + (moved - edge) * RESIST
    } else {
        moved
    }
}

impl Zoom {
    pub fn zoomed(&self) -> bool {
        self.scale > 1.001
    }

    /// Zooms by `factor` keeping the point at `anchor` where it is, within
    /// the fitted size and [`MAX_ZOOM`]. `fit` is the image's fitted size
    /// and `view` the window's.
    pub fn zoom_at(&mut self, factor: f32, anchor: (f32, f32), fit: (f32, f32), view: (f32, f32)) {
        if !factor.is_finite() || factor <= 0. {
            return;
        }
        self.scale_about((self.scale * factor).clamp(1., MAX_ZOOM), anchor);
        self.clamp(fit, view);
    }

    /// Moves the zoomed image by `delta` (a scroll); at the fitted size it
    /// stays, and it never goes past the edges.
    pub fn pan(&mut self, delta: (f32, f32), fit: (f32, f32), view: (f32, f32)) {
        if !self.zoomed() {
            return;
        }
        self.offset = (self.offset.0 + delta.0, self.offset.1 + delta.1);
        self.clamp(fit, view);
    }

    /// A double click: back to the fitted size when zoomed in, else in to
    /// [`DOUBLE_TAP_ZOOM`] at `anchor`.
    pub fn toggle_at(&mut self, anchor: (f32, f32), fit: (f32, f32), view: (f32, f32)) {
        if self.zoomed() {
            *self = Self::default();
        } else {
            self.zoom_at(DOUBLE_TAP_ZOOM, anchor, fit, view);
        }
    }

    /// One step of a pinch: zooms by `factor` about `anchor` (the fingers'
    /// center) and moves by `moved` (how far that center moved). Past the
    /// fitted size, [`MAX_ZOOM`] or the edges it gives way less, as a
    /// rubber band; [`Self::settled`] says where it goes back to.
    pub fn pinch(
        &mut self,
        factor: f32,
        anchor: (f32, f32),
        moved: (f32, f32),
        fit: (f32, f32),
        view: (f32, f32),
    ) {
        if !factor.is_finite() || factor <= 0. {
            return;
        }
        let raw = self.scale * factor;
        let outward = (factor < 1. && raw < 1.) || (factor > 1. && raw > MAX_ZOOM);
        let factor = if outward { factor.powf(RESIST) } else { factor };
        self.scale_about((self.scale * factor).clamp(MIN_PINCH, MAX_PINCH), anchor);
        self.drag(moved, fit, view);
    }

    /// Moves the image by `delta` (a finger), resisted past the edges.
    pub fn drag(&mut self, delta: (f32, f32), fit: (f32, f32), view: (f32, f32)) {
        let room = room(self.scale, fit, view);
        self.offset = (
            elastic(self.offset.0, delta.0, room.0),
            elastic(self.offset.1, delta.1, room.1),
        );
    }

    /// Where a stretched zoom goes back to: the scale within the fitted
    /// size and [`MAX_ZOOM`] (about `anchor`), the image over the window.
    pub fn settled(&self, anchor: (f32, f32), fit: (f32, f32), view: (f32, f32)) -> Self {
        let mut z = *self;
        z.scale_about(z.scale.clamp(1., MAX_ZOOM), anchor);
        z.clamp(fit, view);
        z
    }

    fn scale_about(&mut self, scale: f32, anchor: (f32, f32)) {
        let k = scale / self.scale;
        self.offset = (
            anchor.0 - (anchor.0 - self.offset.0) * k,
            anchor.1 - (anchor.1 - self.offset.1) * k,
        );
        self.scale = scale;
    }

    /// Keeps the image over the window: on an axis where it is larger than
    /// the window its edges do not come inside the window's, and where it
    /// is not it stays centered.
    fn clamp(&mut self, fit: (f32, f32), view: (f32, f32)) {
        let room = room(self.scale, fit, view);
        self.offset = (
            self.offset.0.clamp(-room.0, room.0),
            self.offset.1.clamp(-room.1, room.1),
        );
    }
}

/// How far a dismiss drag of `offset` has gone, from 0 to 1: the image
/// shrinks a little and the backdrop fades with it.
pub fn dismiss_progress(offset: (f32, f32), view: (f32, f32)) -> f32 {
    (offset.1.abs() / (view.1 * 0.4).max(1.)).min(1.)
}

/// The image's size during a dismiss drag, relative to its own.
pub fn dismiss_scale(progress: f32) -> f32 {
    1. - 0.15 * progress
}

/// Whether a dismiss drag released at `offset` moving at `velocity`
/// closes the preview: far enough up or down and not thrown back, or
/// thrown up or down fast enough.
pub fn dismiss_commits(offset: (f32, f32), velocity: (f32, f32), view: (f32, f32)) -> bool {
    let (dy, vy) = (offset.1, velocity.1);
    let far = dy.abs() > view.1 / 6. && vy * dy.signum() > -300.;
    let thrown = vy.abs() > 800. && vy.signum() == dy.signum() && dy.abs() > 10.;
    far || thrown
}

/// The velocity of a finger from its latest positions.
#[derive(Debug, Default)]
pub struct Velocity {
    samples: VecDeque<(Instant, (f32, f32))>,
}

/// The positions [`Velocity`] looks at: the latest this long.
const VELOCITY_WINDOW: Duration = Duration::from_millis(100);
/// A finger that stood still this long before it lifted had no velocity.
const VELOCITY_STOPPED: Duration = Duration::from_millis(40);

impl Velocity {
    pub fn add(&mut self, at: Instant, position: (f32, f32)) {
        self.samples.push_back((at, position));
        while let Some(&(t, _)) = self.samples.front() {
            if at.duration_since(t) <= VELOCITY_WINDOW {
                break;
            }
            self.samples.pop_front();
        }
    }

    /// Points per second, as the finger lifts at `now`.
    pub fn at(&self, now: Instant) -> (f32, f32) {
        let (Some(&(t0, p0)), Some(&(t1, p1))) = (self.samples.front(), self.samples.back()) else {
            return (0., 0.);
        };
        let dt = t1.duration_since(t0).as_secs_f32();
        if now.duration_since(t1) > VELOCITY_STOPPED || dt < 0.005 {
            return (0., 0.);
        }
        ((p1.0 - p0.0) / dt, (p1.1 - p0.1) / dt)
    }
}

/// One animated value.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
enum Channel {
    #[default]
    Still,
    /// Goes to `target` on [`SPRING`].
    Spring {
        state: SpringState,
        target: f32,
        epsilon: f32,
    },
    /// Coasts and decelerates; past `±room` it springs back to the edge.
    Momentum { state: SpringState, room: f32 },
}

impl Channel {
    fn spring(from: f32, velocity: f32, to: f32, epsilon: f32) -> Self {
        let state = SpringState {
            position: from,
            velocity,
        };
        if SPRING.is_settled(state, to, epsilon) {
            return Self::Still;
        }
        Self::Spring {
            state,
            target: to,
            epsilon,
        }
    }

    /// Advances `value` by `dt` seconds.
    fn tick(&mut self, value: &mut f32, dt: f32) {
        match *self {
            Self::Still => {}
            Self::Spring {
                state,
                target,
                epsilon,
            } => {
                let state = SPRING.step(state, target, dt);
                if SPRING.is_settled(state, target, epsilon) {
                    *value = target;
                    *self = Self::Still;
                } else {
                    *value = state.position;
                    *self = Self::Spring {
                        state,
                        target,
                        epsilon,
                    };
                }
            }
            Self::Momentum { state, room } => {
                if state.position.abs() > room {
                    let edge = room * state.position.signum();
                    *self = Self::spring(state.position, state.velocity, edge, 0.5);
                    return self.tick(value, dt);
                }
                let decay = (-DECAY * dt).exp();
                let position = state.position + state.velocity / DECAY * (1. - decay);
                let velocity = state.velocity * decay;
                *value = position;
                *self = if velocity.abs() < MIN_SPEED && position.abs() <= room {
                    Self::Still
                } else {
                    Self::Momentum {
                        state: SpringState { position, velocity },
                        room,
                    }
                };
            }
        }
    }
}

/// What is animating in the preview: its zoom and its dismiss offset.
#[derive(Debug, Default)]
pub struct Motion {
    scale: Channel,
    x: Channel,
    y: Channel,
    dx: Channel,
    dy: Channel,
}

impl Motion {
    pub fn active(&self) -> bool {
        [self.scale, self.x, self.y, self.dx, self.dy]
            .iter()
            .any(|c| *c != Channel::Still)
    }

    /// Animates the zoom from `from` to `to`.
    pub fn zoom_to(&mut self, from: Zoom, to: Zoom) {
        self.scale = Channel::spring(from.scale, 0., to.scale, 0.001);
        self.x = Channel::spring(from.offset.0, 0., to.offset.0, 0.5);
        self.y = Channel::spring(from.offset.1, 0., to.offset.1, 0.5);
    }

    /// Animates the dismiss offset from `from` (moving at `velocity`) to `to`.
    pub fn dismiss_to(&mut self, from: (f32, f32), velocity: (f32, f32), to: (f32, f32)) {
        self.dx = Channel::spring(from.0, velocity.0, to.0, 0.5);
        self.dy = Channel::spring(from.1, velocity.1, to.1, 0.5);
    }

    /// Lets the zoomed image coast at `velocity`, ending inside its room.
    pub fn coast(&mut self, from: Zoom, velocity: (f32, f32), fit: (f32, f32), view: (f32, f32)) {
        let room = room(from.scale, fit, view);
        let axis = |position: f32, velocity: f32, room: f32| {
            if position.abs() <= room && velocity.abs() < MIN_SPEED {
                return Channel::Still;
            }
            Channel::Momentum {
                state: SpringState { position, velocity },
                room,
            }
        };
        self.x = axis(from.offset.0, velocity.0, room.0);
        self.y = axis(from.offset.1, velocity.1, room.1);
    }

    /// Advances everything by `dt` seconds.
    pub fn tick(&mut self, zoom: &mut Zoom, dismiss: &mut (f32, f32), dt: f32) {
        self.scale.tick(&mut zoom.scale, dt);
        self.x.tick(&mut zoom.offset.0, dt);
        self.y.tick(&mut zoom.offset.1, dt);
        self.dx.tick(&mut dismiss.0, dt);
        self.dy.tick(&mut dismiss.1, dt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIT: (f32, f32) = (400., 300.);
    const VIEW: (f32, f32) = (800., 600.);

    fn run(motion: &mut Motion, zoom: &mut Zoom, dismiss: &mut (f32, f32)) {
        for _ in 0..600 {
            if !motion.active() {
                return;
            }
            motion.tick(zoom, dismiss, 1. / 60.);
        }
        panic!("still moving after 10 s");
    }

    #[test]
    fn zoom_keeps_the_anchor_still_and_stays_in_range() {
        let mut z = Zoom::default();
        z.zoom_at(2., (0., 0.), FIT, VIEW);
        assert_eq!(
            z,
            Zoom {
                scale: 2.,
                offset: (0., 0.)
            }
        );
        let mut z = Zoom::default();
        z.zoom_at(3., (100., 0.), FIT, VIEW);
        assert_eq!(z.offset, (-200., 0.));
        z.zoom_at(0.1, (0., 0.), FIT, VIEW);
        assert_eq!(z, Zoom::default());
        z.zoom_at(100., (0., 0.), FIT, VIEW);
        assert_eq!(z.scale, MAX_ZOOM);
        let before = z;
        z.zoom_at(f32::NAN, (0., 0.), FIT, VIEW);
        z.zoom_at(-1., (0., 0.), FIT, VIEW);
        assert_eq!(z, before);
    }

    #[test]
    fn pan_only_while_zoomed_and_never_past_the_edges() {
        let mut z = Zoom::default();
        z.pan((50., 50.), FIT, VIEW);
        assert_eq!(z, Zoom::default());
        z.zoom_at(3., (0., 0.), FIT, VIEW);
        z.pan((50., -20.), FIT, VIEW);
        assert_eq!(z.offset, (50., -20.));
        z.pan((1000., -1000.), FIT, VIEW);
        assert_eq!(z.offset, (200., -150.));
        let mut z = Zoom::default();
        z.zoom_at(1.5, (300., 200.), FIT, VIEW);
        assert_eq!(z.offset, (0., 0.));
    }

    #[test]
    fn double_click_zooms_in_at_the_point_and_back_out() {
        let mut z = Zoom::default();
        z.toggle_at((40., 0.), FIT, VIEW);
        assert_eq!(z.scale, DOUBLE_TAP_ZOOM);
        assert_eq!(z.offset, (-60., 0.));
        z.toggle_at((0., 0.), FIT, VIEW);
        assert_eq!(z, Zoom::default());
    }

    #[test]
    fn a_pinch_follows_the_fingers_center() {
        let mut z = Zoom::default();
        z.pinch(3., (0., 0.), (0., 0.), FIT, VIEW);
        assert_eq!(z.scale, 3.);
        // At 3x there are 200 x 150 points of room: the fingers moving
        // move the image as much.
        z.pinch(1., (30., -20.), (30., -20.), FIT, VIEW);
        assert_eq!(z.offset, (30., -20.));
    }

    #[test]
    fn a_pinch_past_its_limits_gives_way_less_and_settles_back() {
        let mut z = Zoom::default();
        z.pinch(0.5, (0., 0.), (0., 0.), FIT, VIEW);
        assert!(z.scale > 0.5 && z.scale < 1., "{z:?}");
        assert_eq!(z.settled((0., 0.), FIT, VIEW), Zoom::default());
        let mut z = Zoom::default();
        z.pinch(MAX_ZOOM, (0., 0.), (0., 0.), FIT, VIEW);
        z.pinch(2., (0., 0.), (0., 0.), FIT, VIEW);
        assert!(z.scale > MAX_ZOOM && z.scale < 2. * MAX_ZOOM, "{z:?}");
        assert_eq!(z.settled((0., 0.), FIT, VIEW).scale, MAX_ZOOM);
        // Moved past an edge, a quarter-ish of it shows, and it settles
        // at the edge.
        let mut z = Zoom::default();
        z.pinch(3., (0., 0.), (0., 0.), FIT, VIEW);
        z.drag((300., 0.), FIT, VIEW);
        assert_eq!(z.offset.0, 200. + 100. * RESIST);
        assert_eq!(z.settled((0., 0.), FIT, VIEW).offset, (200., 0.));
    }

    #[test]
    fn a_dismiss_drag_commits_when_far_or_thrown() {
        assert!(!dismiss_commits((0., 50.), (0., 0.), VIEW));
        assert!(dismiss_commits((0., 150.), (0., 0.), VIEW));
        assert!(dismiss_commits((0., -150.), (0., 0.), VIEW));
        // Far but thrown back: stays.
        assert!(!dismiss_commits((0., 150.), (0., -900.), VIEW));
        // Short but thrown: goes.
        assert!(dismiss_commits((0., 40.), (0., 1200.), VIEW));
        assert!(!dismiss_commits((0., 40.), (0., -1200.), VIEW));
        assert_eq!(dismiss_progress((0., 480.), VIEW), 1.);
    }

    #[test]
    fn velocity_is_the_latest_motion_and_none_after_a_pause() {
        let t = Instant::now();
        let mut v = Velocity::default();
        v.add(t, (0., 0.));
        v.add(t + Duration::from_millis(50), (0., 10.));
        v.add(t + Duration::from_millis(100), (0., 50.));
        let (_, vy) = v.at(t + Duration::from_millis(100));
        assert!((vy - 500.).abs() < 1., "{vy}");
        assert_eq!(v.at(t + Duration::from_millis(200)), (0., 0.));
    }

    #[test]
    fn springs_and_momentum_settle_where_they_should() {
        let mut zoom = Zoom::default();
        let mut dismiss = (0., 120.);
        let mut m = Motion::default();
        m.dismiss_to(dismiss, (0., 0.), (0., 0.));
        run(&mut m, &mut zoom, &mut dismiss);
        assert_eq!(dismiss, (0., 0.));

        let from = Zoom {
            scale: 3.,
            offset: (0., 0.),
        };
        zoom = from;
        m.coast(from, (5000., -10.), FIT, VIEW);
        run(&mut m, &mut zoom, &mut dismiss);
        // Thrown hard to the right, it ends at the edge, not past it.
        assert_eq!(zoom.offset.0, 200.);
        assert!(zoom.offset.1.abs() <= 150.);

        let to = Zoom {
            scale: DOUBLE_TAP_ZOOM,
            offset: (-60., 0.),
        };
        m.zoom_to(Zoom::default(), to);
        zoom = Zoom::default();
        run(&mut m, &mut zoom, &mut dismiss);
        assert_eq!(zoom, to);
    }
}
