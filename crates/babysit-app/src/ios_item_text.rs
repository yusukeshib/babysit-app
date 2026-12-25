//! A transcript item's text on iOS, with the system's own controls: the
//! edit menu a long press opens (a container's `long_press_menu`), the
//! sheet Select Text opens (a read-only `UITextView`: its selection,
//! handles, loupe and edit menu are UIKit's) and the share sheet.
//!
//! GPUI recognizes the long press; the menu's items run the definition's
//! actions in the window, which hands the texts back here.

use std::cell::{Cell, RefCell};
use std::ptr::NonNull;

use block2::RcBlock;
use gpui_kit::{Pixels, Point, Window};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread as _, DefinedClass as _, MainThreadOnly, define_class, msg_send};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{MainThreadMarker, NSArray, NSObject, NSString};
use objc2_ui_kit::{
    UIAction, UIActivityViewController, UIBarButtonItem, UIBarButtonSystemItem, UIColor,
    UIEditMenuConfiguration, UIEditMenuInteraction, UIEditMenuInteractionDelegate, UIFont,
    UIFontWeightRegular, UIMenu, UIMenuElement, UIMenuElementAttributes, UINavigationController,
    UITextView, UIView, UIViewController,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::style::text_metrics;
use babysit_app_core::ui::TextStyle;

/// An item of the edit menu.
pub struct Entry {
    pub label: String,
    /// The engine refuses its action now: dimmed.
    pub disabled: bool,
    pub run: Box<dyn Fn()>,
}

struct Ivars {
    menu: RefCell<Option<Retained<UIMenu>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class adds no
    // Drop and only the delegate method below.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BabysitAppItemMenuDelegate"]
    #[ivars = Ivars]
    struct MenuDelegate;

    unsafe impl NSObjectProtocol for MenuDelegate {}

    unsafe impl UIEditMenuInteractionDelegate for MenuDelegate {
        /// The definition's items alone, without the ones UIKit suggests
        /// for the first responder (the composer's Paste, say).
        #[unsafe(method(editMenuInteraction:menuForConfiguration:suggestedActions:))]
        fn menu(
            &self,
            _interaction: &UIEditMenuInteraction,
            _configuration: &UIEditMenuConfiguration,
            _suggested: &NSArray<UIMenuElement>,
        ) -> *mut UIMenu {
            // A getter's result: autoreleased, not owned by the caller.
            let menu = self.ivars().menu.borrow().clone();
            menu.map_or(std::ptr::null_mut(), Retained::autorelease_return)
        }
    }
);

impl MenuDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars {
            menu: RefCell::new(None),
        });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

type Interaction = (Retained<UIEditMenuInteraction>, Retained<MenuDelegate>);

thread_local! {
    /// The interaction on the window's view, added by the first menu (the
    /// app has one window), and its delegate, which it does not retain.
    static INTERACTION: RefCell<Option<Interaction>> = const { RefCell::new(None) };
    /// Where the last menu was opened: an iPad's share sheet is a popover
    /// from there.
    static OPENED_AT: Cell<CGPoint> = const { Cell::new(CGPoint { x: 0., y: 0. }) };
}

/// The window's view.
fn view_of(window: &Window) -> anyhow::Result<Retained<UIView>> {
    let view = match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::UiKit(h)) => h.ui_view,
        _ => anyhow::bail!("no UIKit window"),
    };
    // SAFETY: GPUI's iOS window hands out its live UIView.
    unsafe { Retained::retain(view.as_ptr().cast::<UIView>()) }
        .ok_or_else(|| anyhow::anyhow!("no UIKit view"))
}

/// The view controller on top of the root one of `view`'s window.
fn presenter(view: &UIView) -> anyhow::Result<Retained<UIViewController>> {
    let mut presenter = view
        .window()
        .and_then(|w| w.rootViewController())
        .ok_or_else(|| anyhow::anyhow!("no view controller to show it from"))?;
    while let Some(top) = presenter.presentedViewController() {
        presenter = top;
    }
    Ok(presenter)
}

/// Opens the system's edit menu of `entries` at `at` (window coordinates).
pub fn open_menu(window: &Window, at: Point<Pixels>, entries: Vec<Entry>) -> anyhow::Result<()> {
    let mtm = MainThreadMarker::new().ok_or_else(|| anyhow::anyhow!("not on the main thread"))?;
    let view = view_of(window)?;
    let at = CGPoint {
        x: f64::from(f32::from(at.x)),
        y: f64::from(f32::from(at.y)),
    };
    let actions: Vec<Retained<UIMenuElement>> = entries
        .into_iter()
        .map(|e| {
            let run = e.run;
            let handler = RcBlock::new(move |_: NonNull<UIAction>| run());
            // SAFETY: the handler is a valid block, which the action
            // copies; it runs on the main thread, where it was made.
            let action = unsafe {
                UIAction::actionWithTitle_image_identifier_handler(
                    &NSString::from_str(&e.label),
                    None,
                    None,
                    RcBlock::as_ptr(&handler),
                    mtm,
                )
            };
            if e.disabled {
                action.setAttributes(UIMenuElementAttributes::Disabled);
            }
            Retained::into_super(action)
        })
        .collect();
    let menu = UIMenu::menuWithChildren(&NSArray::from_retained_slice(&actions), mtm);
    INTERACTION.with_borrow_mut(|i| {
        let (interaction, delegate) = i.get_or_insert_with(|| {
            let delegate = MenuDelegate::new(mtm);
            let interaction = UIEditMenuInteraction::initWithDelegate(
                UIEditMenuInteraction::alloc(mtm),
                Some(ProtocolObject::from_ref(&*delegate)),
            );
            view.addInteraction(ProtocolObject::from_ref(&*interaction));
            (interaction, delegate)
        });
        *delegate.ivars().menu.borrow_mut() = Some(menu);
        OPENED_AT.set(at);
        // SAFETY: no identifier: every menu is a new one.
        let configuration = unsafe {
            UIEditMenuConfiguration::configurationWithIdentifier_sourcePoint(None, at, mtm)
        };
        interaction.presentEditMenuWithConfiguration(&configuration);
    });
    Ok(())
}

/// Shows `text` in a sheet with a read-only text view, where UIKit's own
/// selection works, and Done. `code`: monospaced.
pub fn select(window: &Window, text: &str, code: bool) -> anyhow::Result<()> {
    let mtm = MainThreadMarker::new().ok_or_else(|| anyhow::anyhow!("not on the main thread"))?;
    let presenter = presenter(&*view_of(window)?)?;
    let view = UITextView::new(mtm);
    view.setEditable(false);
    view.setSelectable(true);
    view.setAlwaysBounceVertical(true);
    // The transcript's sizes (Dynamic Type and the app's Text Size), in
    // the system's fonts.
    let style = if code {
        TextStyle::Code
    } else {
        TextStyle::Body
    };
    let size = f64::from(text_metrics(style).0);
    let font = if code {
        // SAFETY: UIKit's font weight constant.
        UIFont::monospacedSystemFontOfSize_weight(size, unsafe { UIFontWeightRegular })
    } else {
        UIFont::systemFontOfSize(size)
    };
    view.setFont(Some(&font));
    // Dynamic colors, which follow light and dark.
    view.setTextColor(Some(&UIColor::labelColor()));
    view.setBackgroundColor(Some(&UIColor::systemBackgroundColor()));
    let mut inset = view.textContainerInset();
    inset.left = 12.;
    inset.right = 12.;
    inset.top = 12.;
    inset.bottom = 12.;
    view.setTextContainerInset(inset);
    view.setText(Some(&NSString::from_str(text)));

    let controller = UIViewController::new(mtm);
    controller.setView(Some(&view));
    controller.setTitle(Some(&NSString::from_str("Select Text")));
    let sheet = UINavigationController::initWithRootViewController(
        UINavigationController::alloc(mtm),
        &controller,
    );
    // Weak: the sheet owns its bar, which owns the action.
    let weak = objc2::rc::Weak::from_retained(&sheet);
    let done = RcBlock::new(move |_: NonNull<UIAction>| {
        if let Some(sheet) = weak.load() {
            sheet.dismissViewControllerAnimated_completion(true, None);
        }
    });
    // SAFETY: a valid block, which the action copies; run on the main
    // thread.
    let done = unsafe {
        UIAction::actionWithTitle_image_identifier_handler(
            &NSString::from_str("Done"),
            None,
            None,
            RcBlock::as_ptr(&done),
            mtm,
        )
    };
    let done = UIBarButtonItem::initWithBarButtonSystemItem_primaryAction(
        UIBarButtonItem::alloc(mtm),
        UIBarButtonSystemItem::Done,
        Some(&done),
    );
    controller
        .navigationItem()
        .setRightBarButtonItem(Some(&done));
    presenter.presentViewController_animated_completion(&sheet, true, None);
    Ok(())
}

/// Offers `text` in the system's share sheet.
pub fn share(window: &Window, text: &str) -> anyhow::Result<()> {
    let mtm = MainThreadMarker::new().ok_or_else(|| anyhow::anyhow!("not on the main thread"))?;
    let view = view_of(window)?;
    let presenter = presenter(&view)?;
    let text: Retained<AnyObject> = NSString::from_str(text).into();
    // SAFETY: a string is an activity item.
    let sheet = unsafe {
        UIActivityViewController::initWithActivityItems_applicationActivities(
            UIActivityViewController::alloc(mtm),
            &NSArray::from_retained_slice(&[text]),
            None,
        )
    };
    // On an iPad it is a popover, which needs a place.
    if let Some(popover) = sheet.popoverPresentationController() {
        popover.setSourceView(Some(&view));
        popover.setSourceRect(CGRect {
            origin: OPENED_AT.get(),
            size: CGSize {
                width: 1.,
                height: 1.,
            },
        });
    }
    presenter.presentViewController_animated_completion(&sheet, true, None);
    Ok(())
}
