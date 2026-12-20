//! Covers the shown session list (an iPhone) again with a swipe toward the
//! leading edge on it: the page follows the finger back over the list.
//! GPUI's iOS platform turns a drag into scrolling and does not deliver
//! the mouse up an element-level swipe would need, so the app puts UIKit's
//! pan recognizer on the window's view. It does not cancel or delay the
//! view's touches: the list still scrolls and its rows still take taps; a
//! pan that goes mostly horizontal, toward the leading edge, moves the
//! page, and one released far or fast enough covers the list (nothing
//! happens while it is not shown).
//!
//! It recognizes alongside every other recognizer on the view (its
//! delegate allows it): UIKit otherwise lets only one recognizer have a
//! touch, and this pan, which begins on any drag, took every touch from
//! GPUI's leading-edge recognizer, the swipe that opens the drawer.

use std::cell::RefCell;

use gpui_kit::*;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass as _, MainThreadOnly, define_class, msg_send, sel};
use objc2_foundation::{MainThreadMarker, NSObject};
use objc2_ui_kit::{
    UIGestureRecognizer, UIGestureRecognizerDelegate, UIGestureRecognizerState,
    UIPanGestureRecognizer, UIUserInterfaceLayoutDirection, UIView,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::window::{ListSwipe as Swipe, WindowView};

/// A swipe that ends faster than this (points per second, toward the
/// leading edge) closes the drawer.
const COMMIT_VELOCITY: f64 = 300.;
/// Or one that went this far across the view.
const COMMIT_PROGRESS: f64 = 0.3;
/// A swipe is horizontal when it went this many times farther across than
/// up or down (a scroll of the list is not a swipe).
const HORIZONTAL: f64 = 2.;

/// Takes the swipe's steps.
type Sink = Box<dyn Fn(Swipe)>;

struct Ivars {
    sink: Sink,
    /// The pan went horizontal toward the leading edge: it is a swipe.
    swiping: std::cell::Cell<bool>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class adds
    // no Drop and only the action and delegate methods below.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BabysitAppListSwipeTarget"]
    #[ivars = Ivars]
    struct ListSwipeTarget;

    impl ListSwipeTarget {
        #[unsafe(method(handleSwipe:))]
        fn handle_swipe(&self, recognizer: &UIPanGestureRecognizer) {
            let ivars = self.ivars();
            match recognizer.state() {
                UIGestureRecognizerState::Began | UIGestureRecognizerState::Changed => {
                    let Some((progress, horizontal)) = measure(recognizer) else {
                        return;
                    };
                    // A vertical start is a scroll of the list, to its end.
                    if !ivars.swiping.get() {
                        if !horizontal || progress <= 0. {
                            return;
                        }
                        ivars.swiping.set(true);
                    }
                    (ivars.sink)(Swipe::Moved(progress.max(0.) as f32));
                }
                UIGestureRecognizerState::Ended if ivars.swiping.replace(false) => {
                    (ivars.sink)(Swipe::Ended(commits(recognizer)));
                }
                UIGestureRecognizerState::Cancelled | UIGestureRecognizerState::Failed
                    if ivars.swiping.replace(false) =>
                {
                    (ivars.sink)(Swipe::Ended(false));
                }
                _ => {}
            }
        }
    }

    unsafe impl NSObjectProtocol for ListSwipeTarget {}

    // The delegate of this module's recognizer only.
    unsafe impl UIGestureRecognizerDelegate for ListSwipeTarget {
        #[unsafe(method(gestureRecognizer:shouldRecognizeSimultaneouslyWithGestureRecognizer:))]
        fn should_recognize_simultaneously(
            &self,
            _recognizer: &UIGestureRecognizer,
            _other: &UIGestureRecognizer,
        ) -> bool {
            true
        }
    }
);

impl ListSwipeTarget {
    fn new(mtm: MainThreadMarker, sink: Sink) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars {
            sink,
            swiping: std::cell::Cell::new(false),
        });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

thread_local! {
    /// The targets: a recognizer does not retain its target.
    static TARGETS: RefCell<Vec<Retained<ListSwipeTarget>>> = const { RefCell::new(Vec::new()) };
}

/// How far the pan went toward the leading edge, as a share of the width,
/// and whether it went mostly across.
fn measure(recognizer: &UIPanGestureRecognizer) -> Option<(f64, bool)> {
    let view = recognizer.view()?;
    let direction = leading(&view);
    let translation = recognizer.translationInView(Some(&view));
    let width = view.bounds().size.width.max(1.);
    Some((
        translation.x * direction / width,
        translation.x.abs() >= translation.y.abs() * HORIZONTAL,
    ))
}

/// The direction toward the leading edge: left (-1), or right in a
/// right-to-left layout.
fn leading(view: &UIView) -> f64 {
    if view.effectiveUserInterfaceLayoutDirection() == UIUserInterfaceLayoutDirection::RightToLeft {
        1.
    } else {
        -1.
    }
}

/// Whether the pan ended far or fast enough toward the leading edge.
fn commits(recognizer: &UIPanGestureRecognizer) -> bool {
    let Some(view) = recognizer.view() else {
        return false;
    };
    let direction = leading(&view);
    let translation = recognizer.translationInView(Some(&view));
    let width = view.bounds().size.width.max(1.);
    let progress = translation.x * direction / width;
    let velocity = recognizer.velocityInView(Some(&view)).x * direction;
    progress > 0.
        && (velocity > COMMIT_VELOCITY
            || (progress > COMMIT_PROGRESS && velocity > -COMMIT_VELOCITY))
}

/// Puts the pan recognizer on `window`'s view: a swipe toward the leading
/// edge covers `view`'s shown list with the page.
pub fn install(window: &mut Window, view: Entity<WindowView>, cx: &mut App) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let ui_view = match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::UiKit(h)) => h.ui_view,
        _ => return,
    };
    // SAFETY: GPUI's iOS window hands out its live UIView.
    let ui_view: &UIView = unsafe { ui_view.cast::<UIView>().as_ref() };
    let async_cx = cx.to_async();
    let weak = view.downgrade();
    let target = ListSwipeTarget::new(
        mtm,
        Box::new(move |swipe| {
            async_cx.update(|cx| {
                let _ = weak.update(cx, |v, cx| v.list_swipe(swipe, cx));
            });
        }),
    );
    let target_obj: &AnyObject = &target;
    // SAFETY: `ListSwipeTarget` implements `handleSwipe:`, and TARGETS
    // keeps it alive as long as the recognizer (the app's).
    let recognizer = unsafe {
        UIPanGestureRecognizer::initWithTarget_action(
            UIPanGestureRecognizer::alloc(mtm),
            Some(target_obj),
            Some(sel!(handleSwipe:)),
        )
    };
    // The view keeps its touches: the list scrolls and its rows are tapped
    // as without the recognizer.
    recognizer.setCancelsTouchesInView(false);
    recognizer.setDelaysTouchesEnded(false);
    // Never in the way of another recognizer (see the module doc). The
    // delegate is weak; TARGETS keeps it alive.
    recognizer.setDelegate(Some(ProtocolObject::from_ref(&*target)));
    ui_view.addGestureRecognizer(&recognizer);
    TARGETS.with_borrow_mut(|t| t.push(target));
}
