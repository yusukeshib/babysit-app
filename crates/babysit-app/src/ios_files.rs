//! Choosing files on iOS (`attach_files`): UIKit's document picker, which
//! browses what the Files app shows, presented over the window. GPUI's iOS
//! platform has no file prompt (its `prompt_for_paths` fails).
//!
//! The picker takes any item (`UTTypeItem`), several at once, and opens
//! them as copies: UIKit copies each chosen file into the app's temporary
//! directory and hands the copies to its delegate, so the app can read
//! them without security-scoped access. The window removes each copy once
//! its upload finished ([`crate::window`]'s `attach_files`). A cancelled
//! picker chooses nothing.

use std::cell::RefCell;
use std::path::PathBuf;

use futures::channel::oneshot;
use gpui_kit::Window;
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass as _, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{MainThreadMarker, NSArray, NSObject, NSURL};
use objc2_ui_kit::{
    UIDocumentPickerDelegate, UIDocumentPickerViewController, UIView, UIViewController,
};
use objc2_uniform_type_identifiers::UTTypeItem;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

struct Ivars {
    /// Where the chosen files go: taken by the picker's answer, the first
    /// only.
    answer: RefCell<Option<oneshot::Sender<Vec<PathBuf>>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class adds no
    // Drop and only the delegate methods below.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BabysitAppDocumentPickerDelegate"]
    #[ivars = Ivars]
    struct PickerDelegate;

    unsafe impl NSObjectProtocol for PickerDelegate {}

    unsafe impl UIDocumentPickerDelegate for PickerDelegate {
        #[unsafe(method(documentPicker:didPickDocumentsAtURLs:))]
        fn did_pick(&self, _picker: &UIDocumentPickerViewController, urls: &NSArray<NSURL>) {
            self.answer(urls.iter().filter_map(|u| u.to_file_path()).collect());
        }

        #[unsafe(method(documentPickerWasCancelled:))]
        fn was_cancelled(&self, _picker: &UIDocumentPickerViewController) {
            self.answer(Vec::new());
        }
    }
);

impl PickerDelegate {
    fn new(mtm: MainThreadMarker, answer: oneshot::Sender<Vec<PathBuf>>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars {
            answer: RefCell::new(Some(answer)),
        });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }

    /// Sends `paths` to the window (once; later answers are dropped).
    fn answer(&self, paths: Vec<PathBuf>) {
        if let Some(tx) = self.ivars().answer.borrow_mut().take() {
            let _ = tx.send(paths);
        }
    }
}

thread_local! {
    /// The delegate of the picker shown last: a picker does not retain its
    /// delegate. Replaced by the next one, which drops the sender of an
    /// earlier picker that never answered (its receiver then ends).
    static DELEGATE: RefCell<Option<Retained<PickerDelegate>>> = const { RefCell::new(None) };
}

/// Presents the document picker over `window` (from the view controller
/// on top of its root view controller). The receiver gets the copies of
/// the files chosen, on the main thread; nothing when the picker was
/// cancelled. `None` when it cannot be shown (no UIKit window or view
/// controller).
pub fn pick(window: &Window) -> Option<oneshot::Receiver<Vec<PathBuf>>> {
    let mtm = MainThreadMarker::new()?;
    let view = match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::UiKit(h)) => h.ui_view,
        _ => return None,
    };
    // SAFETY: GPUI's iOS window hands out its live UIView.
    let view: &UIView = unsafe { view.cast::<UIView>().as_ref() };
    let mut presenter: Retained<UIViewController> = view.window()?.rootViewController()?;
    while let Some(top) = presenter.presentedViewController() {
        presenter = top;
    }
    // SAFETY: UTTypeItem is a constant UniformTypeIdentifiers defines.
    let types = NSArray::from_slice(&[unsafe { UTTypeItem }]);
    let picker = UIDocumentPickerViewController::initForOpeningContentTypes_asCopy(
        UIDocumentPickerViewController::alloc(mtm),
        &types,
        true,
    );
    picker.setAllowsMultipleSelection(true);
    let (tx, rx) = oneshot::channel();
    let delegate = PickerDelegate::new(mtm, tx);
    picker.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    DELEGATE.with_borrow_mut(|d| *d = Some(delegate));
    presenter.presentViewController_animated_completion(&picker, true, None);
    Some(rx)
}
