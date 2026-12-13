//! Forward with a swipe from the trailing edge on iOS, as in Safari (the
//! leading edge goes back: GPUI's back gesture). GPUI's iOS platform
//! recognizes only the leading edge, so the app puts UIKit's edge pan
//! recognizer for the trailing edge on the window's view, and goes forward
//! in the window's history when a swipe ends far or fast enough.

use std::cell::RefCell;

use gpui_kit::*;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass as _, MainThreadOnly, define_class, msg_send, sel};
use objc2_foundation::{MainThreadMarker, NSObject};
use objc2_ui_kit::{
    UIGestureRecognizerState, UIRectEdge, UIScreenEdgePanGestureRecognizer,
    UIUserInterfaceLayoutDirection, UIView,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::window::WindowView;

/// A swipe that ends faster than this (points per second, toward the
/// leading edge) goes forward, as GPUI's back gesture commits.
const COMMIT_VELOCITY: f64 = 300.;
/// Or one that went this far across the view.
const COMMIT_PROGRESS: f64 = 0.5;

/// Goes forward in the window.
type Sink = Box<dyn Fn()>;

struct Ivars {
    sink: Sink,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class adds
    // no Drop and only the action method below.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BabysitAppForwardTarget"]
    #[ivars = Ivars]
    struct ForwardTarget;

    impl ForwardTarget {
        #[unsafe(method(handleSwipe:))]
        fn handle_swipe(&self, recognizer: &UIScreenEdgePanGestureRecognizer) {
            if commits(recognizer) {
                (self.ivars().sink)();
            }
        }
    }
);

impl ForwardTarget {
    fn new(mtm: MainThreadMarker, sink: Sink) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars { sink });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

thread_local! {
    /// The targets: a recognizer does not retain its target.
    static TARGETS: RefCell<Vec<Retained<ForwardTarget>>> = const { RefCell::new(Vec::new()) };
}

/// Whether the swipe just ended far or fast enough toward the leading edge.
fn commits(recognizer: &UIScreenEdgePanGestureRecognizer) -> bool {
    if recognizer.state() != UIGestureRecognizerState::Ended {
        return false;
    }
    let Some(view) = recognizer.view() else {
        return false;
    };
    // Toward the leading edge: left, or right in a right-to-left layout.
    let direction = if view.effectiveUserInterfaceLayoutDirection()
        == UIUserInterfaceLayoutDirection::RightToLeft
    {
        1.
    } else {
        -1.
    };
    let width = view.bounds().size.width.max(1.);
    let progress = recognizer.translationInView(Some(&view)).x * direction / width;
    let velocity = recognizer.velocityInView(Some(&view)).x * direction;
    velocity > COMMIT_VELOCITY || (progress > COMMIT_PROGRESS && velocity > -COMMIT_VELOCITY)
}

/// Puts the trailing edge's pan recognizer on `window`'s view: a swipe
/// from it goes forward in `view`'s history.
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
    let target = ForwardTarget::new(
        mtm,
        Box::new(move || {
            async_cx.update(|cx| {
                let _ = weak.update(cx, |v, cx| v.swipe_forward(cx));
            });
        }),
    );
    let target_obj: &AnyObject = &target;
    // SAFETY: `ForwardTarget` implements `handleSwipe:`, and TARGETS keeps
    // it alive as long as the recognizer (the app's).
    let recognizer = unsafe {
        UIScreenEdgePanGestureRecognizer::initWithTarget_action(
            UIScreenEdgePanGestureRecognizer::alloc(mtm),
            Some(target_obj),
            Some(sel!(handleSwipe:)),
        )
    };
    recognizer.setEdges(
        if ui_view.effectiveUserInterfaceLayoutDirection()
            == UIUserInterfaceLayoutDirection::RightToLeft
        {
            UIRectEdge::Left
        } else {
            UIRectEdge::Right
        },
    );
    ui_view.addGestureRecognizer(&recognizer);
    TARGETS.with_borrow_mut(|t| t.push(target));
}
