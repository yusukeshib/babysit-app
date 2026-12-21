//! Showing a downloaded file on iOS (`open_download`): UIKit's document
//! interaction controller, which previews it with Quick Look over the
//! window (text, Markdown, PDF, images, audio, video, ...) and offers the
//! share sheet from there (Save to Files, AirDrop, another app). iOS has
//! no `open` and no Finder: the preview is how a file a tool names opens.
//!
//! The file is a copy in its own directory under the app's temporary
//! directory ([`crate::window`]'s downloads); that directory is removed
//! when the preview ends.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use gpui_kit::Window;
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass as _, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{MainThreadMarker, NSObject, NSURL};
use objc2_ui_kit::{
    UIDocumentInteractionController, UIDocumentInteractionControllerDelegate, UIView,
    UIViewController,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

type Shown = (
    Retained<UIDocumentInteractionController>,
    Retained<PreviewDelegate>,
);

struct Ivars {
    /// The view controller the preview is presented from.
    presenter: Retained<UIViewController>,
    /// The directory that holds the previewed copy: removed when the
    /// preview ends.
    dir: PathBuf,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class adds no
    // Drop and only the delegate methods below.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BabysitAppPreviewDelegate"]
    #[ivars = Ivars]
    struct PreviewDelegate;

    unsafe impl NSObjectProtocol for PreviewDelegate {}

    unsafe impl UIDocumentInteractionControllerDelegate for PreviewDelegate {
        #[unsafe(method(documentInteractionControllerViewControllerForPreview:))]
        fn presenter(
            &self,
            _controller: &UIDocumentInteractionController,
        ) -> *mut UIViewController {
            // A getter's result: autoreleased, not owned by the caller.
            Retained::autorelease_return(self.ivars().presenter.clone())
        }

        #[unsafe(method(documentInteractionControllerDidEndPreview:))]
        fn did_end(&self, _controller: &UIDocumentInteractionController) {
            // The controller and this delegate stay in `SHOWN` (the
            // controller is still calling it) until the next preview.
            let _ = std::fs::remove_dir_all(&self.ivars().dir);
        }
    }
);

impl PreviewDelegate {
    fn new(
        mtm: MainThreadMarker,
        presenter: Retained<UIViewController>,
        dir: PathBuf,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars { presenter, dir });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

thread_local! {
    /// The preview shown: a controller is not retained while it shows a
    /// preview, nor is its delegate. Replaced by the next preview.
    static SHOWN: RefCell<Option<Shown>> = const { RefCell::new(None) };
}

/// Previews the file at `path` over `window` (from the view controller on
/// top of its root view controller), removing `path`'s directory when the
/// preview ends. Fails when it cannot be shown; the caller then removes
/// the directory.
pub fn show(window: &Window, path: &Path) -> anyhow::Result<()> {
    let mtm = MainThreadMarker::new().ok_or_else(|| anyhow::anyhow!("not on the main thread"))?;
    let view = match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::UiKit(h)) => h.ui_view,
        _ => anyhow::bail!("no UIKit window"),
    };
    // SAFETY: GPUI's iOS window hands out its live UIView.
    let view: &UIView = unsafe { view.cast::<UIView>().as_ref() };
    let mut presenter: Retained<UIViewController> = view
        .window()
        .and_then(|w| w.rootViewController())
        .ok_or_else(|| anyhow::anyhow!("no view controller to show it from"))?;
    while let Some(top) = presenter.presentedViewController() {
        presenter = top;
    }
    let url = NSURL::from_file_path(path)
        .ok_or_else(|| anyhow::anyhow!("{} is not a file URL", path.display()))?;
    let controller = UIDocumentInteractionController::interactionControllerWithURL(&url, mtm);
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let delegate = PreviewDelegate::new(mtm, presenter, dir);
    controller.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    anyhow::ensure!(
        controller.presentPreviewAnimated(true),
        "iOS cannot preview this file"
    );
    SHOWN.with_borrow_mut(|s| *s = Some((controller, delegate)));
    Ok(())
}
