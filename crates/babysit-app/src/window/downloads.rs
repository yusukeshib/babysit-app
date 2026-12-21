//! Downloads on the Mac: an image of the transcript, or a file a tool
//! names (a `text` node's `file`), saved to ~/Downloads from the item's
//! context menu, or dragged out of the window (see `crate::drag_out`).
//! Every downloaded file is marked as downloaded from the internet (see
//! `babysit_app_core::download`); a click on a file a tool names opens
//! it only when it is a document or media, and shows anything else in
//! the Finder.
//!
//! On iOS (no ~/Downloads, no `open`, no Finder) a click on a file a tool
//! names downloads it into its own directory under the app's temporary
//! directory and previews it with Quick Look (`crate::ios_preview`),
//! which removes the directory when the preview ends.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use babysit_app_core::download;
use babysit_app_core::transport::SessionRef;
use babysit_app_core::ui::data::ViewNotice;
use gpui_kit::*;

use super::WindowView;
use crate::menu::MenuCommand;

/// How far the pointer moves with the button down before a press on a
/// downloadable item drags it.
const DRAG_SLOP: f32 = 4.;

/// Something to download.
#[derive(Clone)]
pub enum Download {
    /// An image of the transcript: its bytes are here.
    Image(Arc<Image>),
    /// The file at `path` on `session`'s host (relative: in the session's
    /// working directory).
    File { session: SessionRef, path: String },
}

impl Download {
    /// The name the download takes.
    pub fn name(&self) -> String {
        match self {
            // The image's id is a hash of its bytes: the same image, the
            // same name.
            Download::Image(image) => {
                format!("image-{:08x}.{}", image.id as u32, extension(image.format))
            }
            Download::File { path, .. } => download::file_name(path),
        }
    }
}

fn extension(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpg",
        ImageFormat::Webp => "webp",
        ImageFormat::Gif => "gif",
        ImageFormat::Svg => "svg",
        ImageFormat::Bmp => "bmp",
        ImageFormat::Tiff => "tiff",
        #[allow(unreachable_patterns)]
        _ => "img",
    }
}

/// A press on a downloadable item: dragged far enough, it drags the item
/// out of the window.
pub struct PendingDrag {
    at: Point<Pixels>,
    download: Download,
}

/// How a download ended up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Done {
    /// Saved, not to be opened.
    Saved,
    /// Opened with its default app.
    Opened,
    /// Shown in the Finder: not a kind of file a click opens.
    Revealed,
    /// To be previewed on the main thread (iOS).
    #[cfg_attr(not(target_os = "ios"), allow(dead_code))]
    Preview,
}

/// Opens the downloaded file `path` with its default app (`open`, as a
/// double click in the Finder does) when it is a document or media
/// ([`download::opens_with_default_app`]), else shows it selected in a
/// Finder window (`open -R`). Waits for `open`: not on the main thread.
fn open_file(path: &Path) -> anyhow::Result<Done> {
    if cfg!(target_os = "ios") {
        return Ok(Done::Preview);
    }
    if cfg!(not(target_os = "macos")) {
        anyhow::bail!("opening files is not supported here");
    }
    let (args, done): (&[&str], _) = if download::opens_with_default_app(path) {
        (&[], Done::Opened)
    } else {
        (&["-R"], Done::Revealed)
    };
    let status = std::process::Command::new("/usr/bin/open")
        .args(args)
        .arg(path)
        .status()?;
    anyhow::ensure!(status.success(), "open exited with {status}");
    Ok(done)
}

/// What a toast says about download `saved` that ended as `done`; `None`
/// when the app that opened it says enough.
fn done_notice(saved: &str, done: Done) -> Option<ViewNotice> {
    match done {
        Done::Saved => Some(ViewNotice::success(format!(
            "Downloaded {saved} to Downloads"
        ))),
        Done::Opened | Done::Preview => None,
        Done::Revealed => Some(ViewNotice {
            detail: "Babysit opens only documents, images, audio and video. \
                     Open it from the Finder if you trust it."
                .into(),
            ..ViewNotice::info(format!("Showing {saved} in the Finder"))
        }),
    }
}

/// How the background part of a download ended: with a notice to show,
/// or downloaded (as the name given) and to be previewed on the main
/// thread (iOS).
enum Ended {
    Notice(ViewNotice),
    Preview(String),
}

/// Previews the downloaded file `path` (named `saved`) over window
/// `handle` (iOS), removing its directory when it cannot be; the notice
/// that says so, `None` when the preview shows.
fn preview_on(
    handle: AnyWindowHandle,
    path: &Path,
    saved: &str,
    cx: &mut AsyncApp,
) -> Option<ViewNotice> {
    #[cfg(target_os = "ios")]
    let e = {
        let shown = cx
            .update_window(handle, |_, window, _| {
                crate::ios_preview::show(window, path)
            })
            .and_then(|r| r);
        let e = shown.err()?;
        // The download's own directory (see `open_dir`).
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
        e
    };
    // Never reached: only iOS previews (`Done::Preview`).
    #[cfg(not(target_os = "ios"))]
    let e = {
        let _ = (handle, path, cx);
        anyhow::anyhow!("previews are shown on iOS only")
    };
    Some(ViewNotice::error_with(
        format!("Couldn't open {saved}"),
        format!("{e:#}"),
    ))
}

/// ~/Downloads.
fn downloads_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Downloads"))
}

/// Where a download that is opened goes: ~/Downloads, except on iOS,
/// where it goes to a new directory of its own under the app's temporary
/// directory, removed once its preview ends (`crate::ios_preview`).
fn open_dir() -> anyhow::Result<PathBuf> {
    if cfg!(not(target_os = "ios")) {
        return downloads_dir().ok_or_else(|| anyhow::anyhow!("HOME is not set"));
    }
    let base = std::env::temp_dir().join("babysit-open");
    std::fs::create_dir_all(&base)
        .map_err(|e| anyhow::anyhow!(e).context(format!("creating {}", base.display())))?;
    let mut n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    loop {
        let dir = base.join(n.to_string());
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => {
                return Err(anyhow::anyhow!(e).context(format!("creating {}", dir.display())));
            }
        }
    }
}

impl WindowView {
    /// The file at `path` on the open session's host, or `None` without an
    /// open session or a path.
    pub fn session_file(&self, path: &str) -> Option<Download> {
        let session = self.current_session()?;
        let path = path.trim();
        (!path.is_empty()).then(|| Download::File {
            session,
            path: path.to_owned(),
        })
    }

    /// Opens the context menu of a downloadable item at `at`.
    pub fn open_download_menu(&mut self, at: Point<Pixels>, d: Download, cx: &mut Context<Self>) {
        self.open_command_menu(at, vec![("Download".into(), MenuCommand::Download(d))], cx);
    }

    /// Saves `d` to ~/Downloads (as `name 2.ext` when `name.ext` is
    /// there), saying in a toast how it went.
    pub fn download(&mut self, d: Download, cx: &mut Context<Self>) {
        self.save_download(d, false, cx);
    }

    /// Saves `d` to ~/Downloads as [`Self::download`] does, then opens it
    /// with its default app when it is a document or media, else shows it
    /// in the Finder and says so in a toast (a click on a file a tool
    /// names). The app opening says it worked; only a failure is told.
    /// On iOS it previews the file with Quick Look instead (see the
    /// module's documentation).
    pub fn open_download(&mut self, d: Download, cx: &mut Context<Self>) {
        // Tests neither write to ~/Downloads nor open apps.
        #[cfg(test)]
        {
            let _ = cx;
            self.opened.push(d);
        }
        #[cfg(not(test))]
        self.save_download(d, true, cx);
    }

    fn save_download(&mut self, d: Download, open: bool, cx: &mut Context<Self>) {
        let name = d.name();
        let dir = if open {
            open_dir()
        } else {
            downloads_dir().ok_or_else(|| anyhow::anyhow!("HOME is not set"))
        };
        let dest = match dir.and_then(|dir| download::reserve(&dir, &name)) {
            Ok(dest) => dest,
            Err(e) => {
                let failed =
                    ViewNotice::error_with(format!("Couldn't download {name}"), format!("{e:#}"));
                self.show_local_notice(failed, cx);
                return;
            }
        };
        let saved = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or(name.clone());
        // Writing (and fetching) the file and `open` run off the main
        // thread; a file from a host shows its progress meanwhile.
        let (write, shown): (futures::future::BoxFuture<'static, anyhow::Result<()>>, _) = match d {
            Download::Image(image) => {
                let dest = dest.clone();
                (
                    Box::pin(async move { download::write_bytes(&image.bytes, &dest) }),
                    None,
                )
            }
            Download::File { session, path } => {
                let Some(engine) = &self.engine else {
                    let _ = std::fs::remove_file(&dest);
                    if cfg!(target_os = "ios") && open {
                        let _ = std::fs::remove_dir(dest.parent().expect("a parent"));
                    }
                    return self.set_local_notice("no engine: nothing downloads here", cx);
                };
                let transport = engine.transport().clone();
                let dest = dest.clone();
                let shown = self
                    .show_local_notice(ViewNotice::progress(format!("Downloading {name}…")), cx);
                (
                    Box::pin(async move {
                        download::fetch(&transport, &session, &path, &dest)
                            .await
                            .map(|_| ())
                    }),
                    Some(shown),
                )
            }
        };
        let handle = self.window_handle;
        let preview = dest.clone();
        cx.spawn(async move |this, cx| {
            let notice = cx
                .background_spawn(async move {
                    if let Err(e) = write.await {
                        let _ = std::fs::remove_file(&dest);
                        if cfg!(target_os = "ios") && open {
                            let _ = std::fs::remove_dir(dest.parent().expect("a parent"));
                        }
                        return Some(Ended::Notice(ViewNotice::error_with(
                            format!("Couldn't download {name}"),
                            format!("{e:#}"),
                        )));
                    }
                    let done = if open {
                        open_file(&dest)
                    } else {
                        Ok(Done::Saved)
                    };
                    match done {
                        Ok(Done::Preview) => Some(Ended::Preview(saved)),
                        Ok(done) => done_notice(&saved, done).map(Ended::Notice),
                        Err(e) => Some(Ended::Notice(ViewNotice::error_with(
                            format!("Couldn't open {saved}"),
                            format!("{e:#}"),
                        ))),
                    }
                })
                .await;
            let notice = match notice {
                Some(Ended::Preview(saved)) => preview_on(handle, &preview, &saved, cx),
                Some(Ended::Notice(notice)) => Some(notice),
                None => None,
            };
            let _ = this.update(cx, |v, cx| match (shown, notice) {
                (Some(shown), Some(notice)) => {
                    v.replace_local_notice(shown, notice, cx);
                }
                (Some(shown), None) => {
                    v.toasts.remove_local(shown);
                    v.compose();
                    cx.notify();
                }
                (None, Some(notice)) => {
                    v.show_local_notice(notice, cx);
                }
                (None, None) => {}
            });
        })
        .detach();
    }

    /// The left button went down on downloadable `d` at `at`.
    pub fn press_download(&mut self, at: Point<Pixels>, d: Download) {
        self.pending_drag = Some(PendingDrag { at, download: d });
    }

    /// The pointer moved to `at` with the left button down: past
    /// [`DRAG_SLOP`] from a press on a downloadable item, it drags the item
    /// out of the window.
    pub(super) fn drag_download(&mut self, at: Point<Pixels>, window: &mut Window) {
        let Some(p) = &self.pending_drag else {
            return;
        };
        let d = at - p.at;
        if f32::from(d.x).abs() <= DRAG_SLOP && f32::from(d.y).abs() <= DRAG_SLOP {
            return;
        }
        let Some(p) = self.pending_drag.take() else {
            return;
        };
        self.drag_out(p.download, window);
    }

    /// The left button went up: no drag.
    pub(super) fn release_download(&mut self) {
        self.pending_drag = None;
    }

    #[cfg(target_os = "macos")]
    fn drag_out(&mut self, d: Download, window: &mut Window) {
        use crate::drag_out::{self, DragItem};
        let name = d.name();
        let item = match d {
            Download::Image(image) => {
                // A file to drag, written as a download is (marked as
                // downloaded from the internet).
                let path = std::env::temp_dir().join("babysit-app-drag").join(&name);
                let written = std::fs::create_dir_all(path.parent().expect("a parent"))
                    .map_err(anyhow::Error::from)
                    .and_then(|()| download::write_bytes(&image.bytes, &path))
                    .is_ok();
                if !written {
                    return;
                }
                DragItem::File {
                    path,
                    icon: Some(image.bytes.clone()),
                }
            }
            Download::File { session, path } => {
                let Some(engine) = &self.engine else {
                    return;
                };
                let transport = engine.transport().clone();
                DragItem::Promise {
                    name,
                    fetch: Box::new(move |dest| {
                        futures::executor::block_on(download::fetch(
                            &transport, &session, &path, dest,
                        ))
                        .map(|_| ())
                    }),
                }
            }
        };
        drag_out::begin(window, item);
    }

    /// No drags out of the window here.
    #[cfg(not(target_os = "macos"))]
    fn drag_out(&mut self, _: Download, _: &mut Window) {}
}

#[cfg(test)]
mod tests {
    use super::{Done, Download, done_notice, extension};
    use babysit_app_core::transport::SessionRef;
    use gpui_kit::{Image, ImageFormat};
    use std::sync::Arc;

    #[test]
    fn downloads_are_named_after_the_file_or_the_image() {
        let file = Download::File {
            session: SessionRef::new("local", "s1"),
            path: "src/main.rs".into(),
        };
        assert_eq!(file.name(), "main.rs");
        let image = Arc::new(Image::from_bytes(ImageFormat::Jpeg, vec![1, 2, 3]));
        let name = Download::Image(image.clone()).name();
        assert!(
            name.starts_with("image-") && name.ends_with(".jpg"),
            "{name}"
        );
        // The same bytes, the same name.
        let again = Arc::new(Image::from_bytes(ImageFormat::Jpeg, vec![1, 2, 3]));
        assert_eq!(Download::Image(again).name(), name);
        assert_eq!(extension(ImageFormat::Png), "png");
    }

    #[test]
    fn a_file_shown_in_the_finder_says_why() {
        assert_eq!(done_notice("a.txt", Done::Opened), None);
        let saved = done_notice("a.txt", Done::Saved).unwrap();
        assert_eq!(saved.text(), "Downloaded a.txt to Downloads");
        let shown = done_notice("run.sh", Done::Revealed).unwrap();
        assert_eq!(shown.text(), "Showing run.sh in the Finder");
        assert!(!shown.is_error());
        assert!(shown.detail.contains("only documents"), "{}", shown.detail);
    }
}
