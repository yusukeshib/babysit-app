//! Pinch to zoom on iOS. GPUI's iOS platform recognizes taps, pans and
//! long presses but reports no pinch, so the app puts UIKit's pinch
//! recognizer on the window's view and passes each step of the gesture to
//! GPUI as a [`PinchEvent`], the event a Mac trackpad's pinch gives: the
//! elements that zoom (`image_viewer`) take both alike.
//!
//! The recognizer begins only with two fingers that pinch; it then cancels
//! the touches GPUI was tracking, so a scroll or a tap does not run as well.

use std::cell::RefCell;

use gpui_kit::*;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass as _, MainThreadOnly, define_class, msg_send, sel};
use objc2_foundation::{MainThreadMarker, NSObject};
use objc2_ui_kit::{UIGestureRecognizerState, UIPinchGestureRecognizer, UIView};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Delivers a pinch step to the window.
type Sink = Box<dyn Fn(PinchEvent)>;

struct Ivars {
    sink: Sink,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class adds
    // no Drop and only the action method below.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BabysitAppPinchTarget"]
    #[ivars = Ivars]
    struct PinchTarget;

    impl PinchTarget {
        #[unsafe(method(handlePinch:))]
        fn handle_pinch(&self, recognizer: &UIPinchGestureRecognizer) {
            if let Some(event) = pinch_event(recognizer) {
                (self.ivars().sink)(event);
            }
        }
    }
);

impl PinchTarget {
    fn new(mtm: MainThreadMarker, sink: Sink) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars { sink });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

thread_local! {
    /// The targets: a recognizer does not retain its target.
    static TARGETS: RefCell<Vec<Retained<PinchTarget>>> = const { RefCell::new(Vec::new()) };
}

/// One step of the gesture as GPUI's event: the zoom since the last step
/// (the recognizer's scale is set back to 1 after each) at the center of
/// the fingers.
fn pinch_event(recognizer: &UIPinchGestureRecognizer) -> Option<PinchEvent> {
    let phase = match recognizer.state() {
        UIGestureRecognizerState::Began => TouchPhase::Started,
        UIGestureRecognizerState::Changed => TouchPhase::Moved,
        UIGestureRecognizerState::Ended
        | UIGestureRecognizerState::Cancelled
        | UIGestureRecognizerState::Failed => TouchPhase::Ended,
        _ => return None,
    };
    let delta = recognizer.scale() as f32 - 1.;
    recognizer.setScale(1.);
    let view = recognizer.view();
    let at = recognizer.locationInView(view.as_deref());
    Some(PinchEvent {
        // GPUI's pixels on iOS are points, as UIKit's coordinates are.
        position: point(px(at.x as f32), px(at.y as f32)),
        delta,
        modifiers: Modifiers::default(),
        phase,
    })
}

/// Puts a pinch recognizer on `window`'s view; its steps are dispatched to
/// the window as [`PinchEvent`]s.
pub fn install(window: &mut Window, cx: &mut App) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let view = match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::UiKit(h)) => h.ui_view,
        _ => return,
    };
    // SAFETY: GPUI's iOS window hands out its live UIView.
    let view: &UIView = unsafe { view.cast::<UIView>().as_ref() };
    // GPUI's own handle (the method, not raw-window-handle's).
    let handle = Window::window_handle(window);
    let async_cx = cx.to_async();
    let target = PinchTarget::new(
        mtm,
        Box::new(move |event| {
            let mut async_cx = async_cx.clone();
            let _ = async_cx.update_window(handle, |_, window, cx| {
                window.dispatch_event(PlatformInput::Pinch(event), cx);
            });
        }),
    );
    let target_obj: &AnyObject = &target;
    // SAFETY: `PinchTarget` implements `handlePinch:`, and TARGETS keeps
    // it alive as long as the recognizer (the app's).
    let recognizer = unsafe {
        UIPinchGestureRecognizer::initWithTarget_action(
            UIPinchGestureRecognizer::alloc(mtm),
            Some(target_obj),
            Some(sel!(handlePinch:)),
        )
    };
    view.addGestureRecognizer(&recognizer);
    TARGETS.with_borrow_mut(|t| t.push(target));
}
