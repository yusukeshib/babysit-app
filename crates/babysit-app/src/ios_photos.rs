//! Choosing photos and videos on iOS (`attach_files`' "Photo Library"):
//! PhotosUI's picker (`PHPickerViewController`), presented over the
//! window. It runs out of the app's process, so it needs no photo library
//! permission (no prompt, no usage string in Info.plist).
//!
//! The picker takes images and videos, several at once. Each one chosen
//! is loaded from its item provider as a file and copied into the app's
//! temporary directory: an image as JPEG (`public.jpeg`; the system
//! converts HEIC), a video as its movie file (`public.movie`), unchanged.
//! The copies go to the window, which removes each once its upload
//! finished, as the document picker's ([`crate::ios_files`]). A cancelled
//! picker chooses nothing; an item that fails to load gives an error and
//! the others still go.
//!
//! objc2-photos-ui 0.3 binds `PHPickerViewController` and its delegate
//! method for the Mac only (an AppKit view controller), so the iOS class
//! and the two methods the app calls are declared here; the
//! configuration, filter and result types and the PhotosUI link come
//! from the crate.
//!
//! The naming of the copies ([`file_name`]) builds on every target, for
//! the tests.

#[cfg(target_os = "ios")]
pub use picker::{Item, pick};

/// What a chosen item is sent as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
pub enum Kind {
    /// An image, as JPEG.
    Photo,
    /// A video, as its movie file.
    Video,
}

/// The name of the copy of the `n`th item chosen (from 1): the provider's
/// `suggested` name (a path separator in it replaced), its extension
/// replaced by `ext`, else `photo-<n>` / `video-<n>`. Names that collide
/// within a batch are told apart where the copy is made
/// (`download::reserve`: `name 2.jpg`).
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
pub fn file_name(suggested: Option<&str>, kind: Kind, n: usize, ext: &str) -> String {
    let stem = suggested
        .map(|s| s.trim().replace(['/', ':', '\0'], "-"))
        .map(|s| strip_extension(&s).trim().to_owned())
        .filter(|s| !s.is_empty() && s != "." && s != "..");
    let stem = stem.unwrap_or_else(|| match kind {
        Kind::Photo => format!("photo-{n}"),
        Kind::Video => format!("video-{n}"),
    });
    format!("{stem}.{ext}")
}

/// `name` without an extension (a dot and 1 to 5 letters or digits after
/// a stem): `IMG_0001.HEIC` -> `IMG_0001`; `v1.2 notes` stays.
fn strip_extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty()
                && (1..=5).contains(&ext.len())
                && ext.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            stem
        }
        _ => name,
    }
}

#[cfg(target_os = "ios")]
mod picker {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use babysit_app_core::download;
    use block2::RcBlock;
    use futures::channel::oneshot;
    use gpui_kit::Window;
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{NSObjectProtocol, ProtocolObject};
    use objc2::{
        DefinedClass as _, MainThreadOnly, define_class, extern_class, extern_methods, msg_send,
    };
    use objc2_foundation::{
        MainThreadMarker, NSArray, NSError, NSItemProvider, NSObject, NSString, NSURL,
    };
    use objc2_photos_ui::{
        PHPickerConfiguration, PHPickerFilter, PHPickerResult, PHPickerViewControllerDelegate,
    };
    use objc2_ui_kit::{UIResponder, UIView, UIViewController};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    use super::{Kind, file_name};

    /// A chosen item: the path of its copy, or its name and why it could not
    /// be made.
    pub type Item = oneshot::Receiver<Result<PathBuf, (String, String)>>;

    extern_class!(
        // SAFETY: mirrors PhotosUI's iOS declaration
        // `@interface PHPickerViewController : UIViewController`
        // (UIViewController : UIResponder : NSObject), a main-thread
        // UIKit class.
        #[unsafe(super(UIViewController, UIResponder, NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "PHPickerViewController"]
        struct PickerViewController;
    );

    impl PickerViewController {
        extern_methods!(
            // SAFETY: mirrors `- (instancetype)initWithConfiguration:
            // (PHPickerConfiguration *)configuration` (the designated
            // initializer; the picker copies the configuration).
            #[unsafe(method(initWithConfiguration:))]
            #[unsafe(method_family = init)]
            fn init_with_configuration(
                this: Allocated<Self>,
                configuration: &PHPickerConfiguration,
            ) -> Retained<Self>;

            // SAFETY: mirrors `@property (nonatomic, weak) id
            // <PHPickerViewControllerDelegate> delegate` (its setter; weak:
            // the caller keeps the delegate alive).
            #[unsafe(method(setDelegate:))]
            #[unsafe(method_family = none)]
            fn set_delegate(
                &self,
                delegate: Option<&ProtocolObject<dyn PHPickerViewControllerDelegate>>,
            );
        );
    }

    struct Ivars {
        /// Where the chosen items go: taken by the picker's answer, the
        /// first only.
        answer: RefCell<Option<oneshot::Sender<Vec<Item>>>>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; the class adds
        // no Drop and only the delegate method below.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "BabysitAppPhotoPickerDelegate"]
        #[ivars = Ivars]
        struct PickerDelegate;

        unsafe impl NSObjectProtocol for PickerDelegate {}

        unsafe impl PHPickerViewControllerDelegate for PickerDelegate {}

        impl PickerDelegate {
            // SAFETY: mirrors the delegate's required `- (void)picker:
            // (PHPickerViewController *)picker didFinishPicking:
            // (NSArray<PHPickerResult *> *)results`, called on the main
            // thread when the user chose (or cancelled: no results).
            #[unsafe(method(picker:didFinishPicking:))]
            fn did_finish(&self, picker: &PickerViewController, results: &NSArray<PHPickerResult>) {
                // The picker does not dismiss itself.
                picker.dismissViewControllerAnimated_completion(true, None);
                let items = results
                    .iter()
                    .enumerate()
                    .map(|(i, r)| {
                        // SAFETY: `itemProvider` is a plain getter.
                        let provider = unsafe { r.itemProvider() };
                        load(&provider, i + 1)
                    })
                    .collect();
                if let Some(tx) = self.ivars().answer.borrow_mut().take() {
                    let _ = tx.send(items);
                }
            }
        }
    );

    impl PickerDelegate {
        fn new(mtm: MainThreadMarker, answer: oneshot::Sender<Vec<Item>>) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(Ivars {
                answer: RefCell::new(Some(answer)),
            });
            // SAFETY: NSObject's designated initializer.
            unsafe { msg_send![super(this), init] }
        }
    }

    thread_local! {
        /// The delegate of the picker shown last: a picker does not retain
        /// its delegate. Replaced by the next one, which drops the sender
        /// of an earlier picker that never answered (its receiver then
        /// ends).
        static DELEGATE: RefCell<Option<Retained<PickerDelegate>>> = const { RefCell::new(None) };
    }

    /// Presents the photo picker over `window` (from the view controller
    /// on top of its root view controller). The receiver gets one [`Item`]
    /// for each photo or video chosen, on the main thread; none when the
    /// picker was cancelled. `None` when it cannot be shown (no UIKit
    /// window or view controller).
    pub fn pick(window: &Window) -> Option<oneshot::Receiver<Vec<Item>>> {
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
        // SAFETY: PhotosUI's constructors and setters, with a selection
        // limit of 0 (no limit) and filters PhotosUI made.
        let configuration = unsafe {
            let configuration = PHPickerConfiguration::new();
            configuration.setSelectionLimit(0);
            let filters = NSArray::from_retained_slice(&[
                PHPickerFilter::imagesFilter(),
                PHPickerFilter::videosFilter(),
            ]);
            let filter = PHPickerFilter::anyFilterMatchingSubfilters(&filters);
            configuration.setFilter(Some(&filter));
            configuration
        };
        let picker = PickerViewController::init_with_configuration(
            PickerViewController::alloc(mtm),
            &configuration,
        );
        let (tx, rx) = oneshot::channel();
        let delegate = PickerDelegate::new(mtm, tx);
        picker.set_delegate(Some(ProtocolObject::from_ref(&*delegate)));
        DELEGATE.with_borrow_mut(|d| *d = Some(delegate));
        presenter.presentViewController_animated_completion(&picker, true, None);
        Some(rx)
    }

    /// Starts copying the `n`th chosen item (from 1) out of `provider`
    /// into the temporary directory: a video's movie file, else the image
    /// as JPEG.
    fn load(provider: &NSItemProvider, n: usize) -> Item {
        let (tx, rx) = oneshot::channel();
        let video = provider.hasItemConformingToTypeIdentifier(&NSString::from_str("public.movie"));
        let (kind, type_id) = if video {
            (Kind::Video, "public.movie")
        } else {
            (Kind::Photo, "public.jpeg")
        };
        let suggested = provider.suggestedName().map(|s| s.to_string());
        // Called once, on a queue of the provider's: the file is removed
        // when it returns, so it is copied here.
        let tx = Mutex::new(Some(tx));
        let done = RcBlock::new(move |url: *mut NSURL, error: *mut NSError| {
            // SAFETY: the handler's arguments are valid (or nil) for the
            // call.
            let (url, error) = unsafe { (url.as_ref(), error.as_ref()) };
            let result = match (url.and_then(|u| u.to_file_path()), error) {
                (Some(from), _) => copy(&from, suggested.as_deref(), kind, n),
                (None, Some(e)) => Err(e.localizedDescription().to_string()),
                (None, None) => Err("no file".to_owned()),
            };
            let result = result.map_err(|e| {
                let what = match kind {
                    Kind::Photo => "photo",
                    Kind::Video => "video",
                };
                let name = suggested.clone().unwrap_or_else(|| format!("{what} {n}"));
                (name, e)
            });
            if let Some(tx) = tx.lock().ok().and_then(|mut t| t.take()) {
                let _ = tx.send(result);
            }
        });
        // SAFETY: the handler is sendable: it owns only sendable data (a
        // String, a Mutex around a oneshot sender).
        let _progress = unsafe {
            provider.loadFileRepresentationForTypeIdentifier_completionHandler(
                &NSString::from_str(type_id),
                &done,
            )
        };
        rx
    }

    /// Copies the loaded file `from` into the temporary directory, named
    /// after [`file_name`] (a video keeps its file's extension, `mov`
    /// without one).
    fn copy(from: &Path, suggested: Option<&str>, kind: Kind, n: usize) -> Result<PathBuf, String> {
        let ext = match kind {
            Kind::Photo => "jpg".to_owned(),
            Kind::Video => from
                .extension()
                .map(|e| e.to_string_lossy().into_owned())
                .filter(|e| !e.is_empty())
                .unwrap_or_else(|| "mov".to_owned()),
        };
        let name = file_name(suggested, kind, n, &ext);
        let dest = download::reserve(&std::env::temp_dir(), &name).map_err(|e| format!("{e:#}"))?;
        if let Err(e) = std::fs::copy(from, &dest) {
            let _ = std::fs::remove_file(&dest);
            return Err(e.to_string());
        }
        Ok(dest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_are_named_after_the_suggested_name() {
        assert_eq!(
            file_name(Some("IMG_0001"), Kind::Photo, 1, "jpg"),
            "IMG_0001.jpg"
        );
        assert_eq!(
            file_name(Some("IMG_0001.HEIC"), Kind::Photo, 1, "jpg"),
            "IMG_0001.jpg"
        );
        assert_eq!(
            file_name(Some("IMG_0002.MOV"), Kind::Video, 2, "mov"),
            "IMG_0002.mov"
        );
        assert_eq!(
            file_name(Some("v1.2 notes"), Kind::Photo, 1, "jpg"),
            "v1.2 notes.jpg"
        );
        assert_eq!(file_name(Some("a/b"), Kind::Photo, 1, "jpg"), "a-b.jpg");
    }

    #[test]
    fn copies_without_a_suggested_name_are_numbered() {
        assert_eq!(file_name(None, Kind::Photo, 3, "jpg"), "photo-3.jpg");
        assert_eq!(file_name(None, Kind::Video, 4, "mov"), "video-4.mov");
        assert_eq!(file_name(Some("  "), Kind::Photo, 5, "jpg"), "photo-5.jpg");
        assert_eq!(file_name(Some(".."), Kind::Video, 6, "mp4"), "video-6.mp4");
    }
}
