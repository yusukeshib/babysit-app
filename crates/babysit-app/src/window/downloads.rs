//! Downloads on the Mac: an image of the transcript, or a file a tool
//! names (a `text` node's `file`), saved to ~/Downloads from the item's
//! context menu, or dragged out of the window (see `crate::drag_out`).

use std::path::PathBuf;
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

/// Opens `path` with its default app (`open`, as a double click in the
/// Finder does).
fn open_file(path: &std::path::Path) -> anyhow::Result<()> {
    if cfg!(not(target_os = "macos")) {
        anyhow::bail!("opening files is not supported here");
    }
    let status = std::process::Command::new("/usr/bin/open")
        .arg(path)
        .status()?;
    anyhow::ensure!(status.success(), "open exited with {status}");
    Ok(())
}

/// ~/Downloads.
fn downloads_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Downloads"))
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
    /// with its default app (a click on a file a tool names). The app
    /// opening says it worked; only a failure is told.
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
        let dest = match downloads_dir()
            .ok_or_else(|| anyhow::anyhow!("HOME is not set"))
            .and_then(|dir| download::reserve(&dir, &name))
        {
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
        // What tells how it went once saved: opened, the app says it.
        let finish = move |dest: &std::path::Path| -> Option<ViewNotice> {
            if !open {
                return Some(ViewNotice::success(format!(
                    "Downloaded {saved} to Downloads"
                )));
            }
            match open_file(dest) {
                Ok(()) => None,
                Err(e) => Some(ViewNotice::error_with(
                    format!("Couldn't open {saved}"),
                    format!("{e:#}"),
                )),
            }
        };
        match d {
            Download::Image(image) => {
                let done = match download::write_bytes(&image.bytes, &dest) {
                    Ok(()) => finish(&dest),
                    Err(e) => {
                        let _ = std::fs::remove_file(&dest);
                        Some(ViewNotice::error_with(
                            format!("Couldn't download {name}"),
                            format!("{e:#}"),
                        ))
                    }
                };
                if let Some(done) = done {
                    self.show_local_notice(done, cx);
                }
            }
            Download::File { session, path } => {
                let Some(engine) = &self.engine else {
                    let _ = std::fs::remove_file(&dest);
                    return self.set_local_notice("no engine: nothing downloads here", cx);
                };
                let transport = engine.transport().clone();
                let shown = self
                    .show_local_notice(ViewNotice::progress(format!("Downloading {name}…")), cx);
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn({
                            let dest = dest.clone();
                            async move { download::fetch(&transport, &session, &path, &dest).await }
                        })
                        .await;
                    let _ = this.update(cx, |v, cx| {
                        let done = match result {
                            Ok(_) => finish(&dest),
                            Err(e) => {
                                let _ = std::fs::remove_file(&dest);
                                Some(ViewNotice::error_with(
                                    format!("Couldn't download {name}"),
                                    format!("{e:#}"),
                                ))
                            }
                        };
                        match done {
                            Some(done) => {
                                v.replace_local_notice(shown, done, cx);
                            }
                            None => {
                                v.toasts.remove_local(shown);
                                v.compose();
                                cx.notify();
                            }
                        }
                    });
                })
                .detach();
            }
        }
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
                // A file to drag: written once per image.
                let path = std::env::temp_dir().join("babysit-app-drag").join(&name);
                let written = path.exists()
                    || std::fs::create_dir_all(path.parent().expect("a parent"))
                        .and_then(|()| std::fs::write(&path, &image.bytes))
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
    use super::{Download, extension};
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
}
