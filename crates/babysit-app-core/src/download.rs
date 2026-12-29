//! Downloads: a file on a session's host written to this machine
//! ([`Transport::read_file`]), and the names downloads take.
//!
//! A download is written to a hidden file next to its destination and
//! renamed when it is complete, so a failed or cut download leaves nothing
//! behind under the destination's name. On the Mac that file is marked as
//! downloaded from the internet before the rename ([`quarantine`]), as a
//! browser marks what it saves, so Gatekeeper checks it when it is opened.
//!
//! What a click on a downloaded file does depends on its kind: only
//! documents and media open with their default app
//! ([`opens_with_default_app`]); the app shows anything else in the
//! Finder. A file on this machine needs no download to be opened
//! ([`local_file`]).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result, anyhow, bail};
use futures::AsyncReadExt as _;

use crate::transport::{LogStream, ProcessFailed, SessionRef, Transport};
use crate::ui::data::Transfer;

/// The babysit that `babysit cat` came with.
pub const CAT_VERSION: &str = "0.26.0";

/// Downloads the file at `path` on `session`'s host (a relative path
/// starts at the session's working directory) to `dest`, replacing a file
/// there, and keeps `progress` up to date. Returns the number of bytes
/// written.
///
/// The file's size is asked for alongside, so it never delays the
/// download; it stays unknown when the host's babysit cannot tell it
/// (before `babysit cat --size`).
pub async fn fetch(
    transport: &impl Transport,
    session: &SessionRef,
    path: &str,
    dest: &Path,
    progress: &Progress,
) -> Result<u64> {
    let stream = transport.read_file(session, path)?;
    let write = std::pin::pin!(write_stream(stream, dest, progress));
    let size = std::pin::pin!(async {
        if let Ok(size) = transport.file_size(session, path).await {
            let _ = progress.total.set(size);
        }
        // The download alone says when it is over.
        std::future::pending::<()>().await
    });
    match futures::future::select(write, size).await {
        futures::future::Either::Left((written, _)) => written,
        futures::future::Either::Right(_) => unreachable!("the size never ends the download"),
    }
    .map_err(|e| explain(e, &session.host))
}

/// How far a download is: written by [`fetch`], read by who shows it.
#[derive(Debug, Default)]
pub struct Progress {
    received: AtomicU64,
    /// The file's size, once known.
    total: OnceLock<u64>,
}

impl Progress {
    /// How far it is now.
    pub fn now(&self) -> Transfer {
        Transfer {
            received: self.received.load(Ordering::Relaxed),
            total: self.total.get().copied(),
        }
    }
}

/// The file on this machine that `path` names, with symbolic links
/// resolved: `~` starts at `home`, a relative path at `cwd` (the session's
/// working directory). `None` when that names nothing, or when `cwd` or
/// `home` is needed and unknown: `babysit cat` then decides, which also
/// tries the spellings pi's `read` accepts, or says what is wrong.
pub fn local_file(path: &str, cwd: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    let full = if path == "~" {
        home?.to_owned()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home?.join(rest)
    } else if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        cwd.filter(|c| c.is_absolute())?.join(path)
    };
    full.canonicalize().ok()
}

/// Writes `bytes` to `dest`, replacing a file there, as a download is.
pub fn write_bytes(bytes: &[u8], dest: &Path) -> Result<()> {
    let part = part_path(dest);
    let written = (|| {
        let mut file = std::fs::File::create(&part)?;
        file.write_all(bytes)?;
        quarantine(&file)?;
        file.sync_all()?;
        std::fs::rename(&part, dest)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&part);
        return Err(anyhow!(e).context(format!("writing {}", dest.display())));
    }
    Ok(())
}

/// Writes what `stream` reads to `dest` once the stream ends cleanly,
/// counting the bytes in `progress`.
pub async fn write_stream(mut stream: LogStream, dest: &Path, progress: &Progress) -> Result<u64> {
    let part = part_path(dest);
    let result = async {
        let mut file =
            std::fs::File::create(&part).with_context(|| format!("creating {}", part.display()))?;
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = stream.reader.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .with_context(|| format!("writing {}", part.display()))?;
            total += n as u64;
            progress.received.store(total, Ordering::Relaxed);
        }
        // The end of the reader is also what a lost connection looks like.
        stream.guard.finish().await?;
        quarantine(&file).with_context(|| format!("marking {} as downloaded", part.display()))?;
        file.sync_all()?;
        std::fs::rename(&part, dest).with_context(|| format!("writing {}", dest.display()))?;
        anyhow::Ok(total)
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// The value of a downloaded file's `com.apple.quarantine` attribute:
/// flags (0x0081, as other downloads that are not an app's own carry),
/// the time it was saved (seconds since 1970, in hex) and the app that
/// saved it. Without an event id: no entry in the quarantine database.
pub fn quarantine_value(at: std::time::SystemTime) -> String {
    let secs = at
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("0081;{secs:08x};Babysit;")
}

/// Marks the open `file` as downloaded from the internet
/// (`com.apple.quarantine`, see [`quarantine_value`]): Gatekeeper then
/// checks it when it is opened, and macOS asks before it opens an app or
/// a script from it, as for what a browser saved. A file that cannot be
/// marked is not downloaded. Nothing elsewhere.
#[cfg(target_os = "macos")]
fn quarantine(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    let value = quarantine_value(std::time::SystemTime::now());
    // SAFETY: the name is a NUL-terminated string, the value a buffer of
    // `value.len()` bytes, and the descriptor is open for the call.
    let status = unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            c"com.apple.quarantine".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    if status != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn quarantine(_: &std::fs::File) -> std::io::Result<()> {
    Ok(())
}

/// The extensions of the files a click opens with their default app:
/// text, documents, images, audio and video, which the apps that open
/// them only show. Anything else (an app, a script, an installer, a disk
/// image, an archive, a web page, an SVG) is shown in the Finder instead,
/// where the user decides.
const OPENED_EXTENSIONS: &[&str] = &[
    "txt", "md", "json", "yaml", "yml", "toml", "csv", "tsv", "log", "diff", "patch", "pdf", "png",
    "jpg", "jpeg", "gif", "webp", "heic", "tif", "tiff", "bmp", "mp3", "wav", "m4a", "aac", "mp4",
    "mov", "m4v",
];

/// Whether a click on the downloaded file `path` opens it with its
/// default app ([`OPENED_EXTENSIONS`], in any case); otherwise it is
/// shown in the Finder.
pub fn opens_with_default_app(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| OPENED_EXTENSIONS.iter().any(|o| e.eq_ignore_ascii_case(o)))
}

/// The hidden file a download into `dest` is written to first.
fn part_path(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    dest.with_file_name(format!(".{name}.babysit-download"))
}

/// `e` in words for the user: what the host's babysit said, or that it is
/// too old to send files.
fn explain(e: anyhow::Error, host: &str) -> anyhow::Error {
    match e.downcast_ref::<ProcessFailed>() {
        Some(p) if p.is_usage_error() => anyhow!(
            "the babysit on {host} cannot send files: it needs babysit {CAT_VERSION} or later"
        ),
        Some(p) if !p.stderr.trim().is_empty() => {
            let msg = p.stderr.trim();
            anyhow!("{}", msg.strip_prefix("Error: ").unwrap_or(msg))
        }
        _ => e,
    }
}

/// The name of the file at `path` (its last component), or `download`.
pub fn file_name(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty() && *n != "~" && *n != "." && *n != "..")
        .unwrap_or("download")
        .to_owned()
}

/// The names [`reserve`] tries for one download before it gives up.
const RESERVE_TRIES: usize = 10_000;

/// Creates an empty file in `dir` named `name` or, when something is there
/// already, `name 2`, `name 3`, ... before its extension, as the Finder
/// names copies, and returns its path: a download's place, taken before it
/// is written so two downloads never pick the same one. Each name is
/// taken with `O_CREAT | O_EXCL`, which counts whatever is there (a
/// file, a directory, a symbolic link, also one to nothing) as taken and
/// never follows a link. Fails after [`RESERVE_TRIES`] names.
pub fn reserve(dir: &Path, name: &str) -> Result<PathBuf> {
    reserve_within(dir, name, RESERVE_TRIES)
}

fn reserve_within(dir: &Path, name: &str, tries: usize) -> Result<PathBuf> {
    for path in candidates(dir, name).take(tries) {
        match std::fs::File::create_new(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(anyhow!(e).context(format!("creating {}", path.display()))),
        }
    }
    bail!(
        "{} has {tries} files named like {name} already",
        dir.display()
    )
}

/// The names a download named `name` may take in `dir`, in order: `name`,
/// then `name 2`, `name 3`, ... before its extension.
fn candidates<'a>(dir: &'a Path, name: &'a str) -> impl Iterator<Item = PathBuf> + 'a {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, Some(ext)),
        _ => (name, None),
    };
    std::iter::once(dir.join(name)).chain((2u64..).map(move |n| {
        dir.join(match ext {
            Some(ext) => format!("{stem} {n}.{ext}"),
            None => format!("{stem} {n}"),
        })
    }))
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;

    use super::*;
    use crate::transport::StreamGuard;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "babysit-app-download-{label}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct Fails(ProcessFailed);

    impl StreamGuard for Fails {
        fn finish(&mut self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
            let e = self.0.clone();
            Box::pin(async move { Err(e.into()) })
        }
    }

    fn stream(bytes: &[u8], guard: Box<dyn StreamGuard>) -> LogStream {
        LogStream {
            reader: Box::pin(futures::io::Cursor::new(bytes.to_vec())),
            guard,
        }
    }

    #[test]
    fn a_complete_stream_is_written_under_its_name() {
        let dir = temp_dir("ok");
        let dest = dir.join("a.bin");
        let bytes: Vec<u8> = (0..=255).cycle().take(200_000).collect();
        let progress = Progress::default();
        let n = futures::executor::block_on(write_stream(
            stream(&bytes, Box::new(())),
            &dest,
            &progress,
        ))
        .unwrap();
        assert_eq!(n, 200_000);
        assert_eq!(
            progress.now(),
            Transfer {
                received: 200_000,
                total: None
            }
        );
        assert_eq!(std::fs::read(&dest).unwrap(), bytes);
        // Nothing else is left in the directory.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    /// Sends a file in two pieces, the second once the reader was polled
    /// again; `size` is what `file_size` says (`None`: an older babysit).
    #[derive(Clone)]
    struct Host {
        size: Option<u64>,
    }

    impl Transport for Host {
        fn read_file(&self, _: &SessionRef, _: &str) -> Result<LogStream> {
            use futures::{StreamExt as _, TryStreamExt as _};
            let mut polled = false;
            let gap = futures::stream::poll_fn(move |cx| {
                if std::mem::replace(&mut polled, true) {
                    return std::task::Poll::Ready(None);
                }
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            });
            let piece = |b: &'static [u8]| futures::stream::iter([std::io::Result::Ok(b)]);
            let all = piece(b"first").chain(gap).chain(piece(b"second"));
            Ok(LogStream {
                reader: Box::pin(all.into_async_read()),
                guard: Box::new(()),
            })
        }
        async fn file_size(&self, _: &SessionRef, _: &str) -> Result<u64> {
            self.size.context("error: unexpected argument '--size'")
        }
        async fn status(&self, _: &SessionRef) -> Result<crate::transport::SessionStatus> {
            bail!("none")
        }
        fn attach(&self, _: &SessionRef, _: u64) -> Result<crate::transport::Attachment> {
            bail!("none")
        }
        fn log(&self, _: &SessionRef, _: u64, _: bool) -> Result<LogStream> {
            bail!("none")
        }
        async fn screenshot(&self, _: &SessionRef) -> Result<crate::screen::Screen> {
            bail!("none")
        }
        async fn list(
            &self,
            _: &str,
            _: crate::transport::SessionScope,
        ) -> Result<Vec<crate::transport::SessionInfo>> {
            bail!("none")
        }
        async fn hosts(&self, _: &[String]) -> Result<Vec<crate::transport::RemoteHost>> {
            bail!("none")
        }
        async fn run(&self, _: &crate::transport::RunSpec) -> Result<SessionRef> {
            bail!("none")
        }
        async fn kill(&self, _: &SessionRef) -> Result<()> {
            bail!("none")
        }
    }

    #[test]
    fn a_fetch_says_how_far_it_is_with_or_without_the_size() {
        let dir = temp_dir("fetch");
        let session = SessionRef::new("ts://t4", "s1");
        for size in [Some(11), None] {
            let dest = dir.join("a.txt");
            let progress = Progress::default();
            let n = futures::executor::block_on(fetch(
                &Host { size },
                &session,
                "a.txt",
                &dest,
                &progress,
            ))
            .unwrap();
            assert_eq!(n, 11);
            assert_eq!(std::fs::read(&dest).unwrap(), b"firstsecond");
            assert_eq!(
                progress.now(),
                Transfer {
                    received: 11,
                    total: size
                }
            );
        }
    }

    #[test]
    fn a_failed_stream_leaves_nothing_and_says_why() {
        let dir = temp_dir("fail");
        let dest = dir.join("a.txt");
        let failed = |stderr: &str, code| {
            Box::new(Fails(ProcessFailed {
                command: "babysit cat".into(),
                code: Some(code),
                stderr: stderr.into(),
            }))
        };
        let e = futures::executor::block_on(write_stream(
            stream(b"partial", failed("Error: /x is a directory\n", 1)),
            &dest,
            &Progress::default(),
        ))
        .unwrap_err();
        assert!(!dest.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        assert_eq!(explain(e, "ts://t4").to_string(), "/x is a directory");
        // An older babysit rejects the command line.
        let e = futures::executor::block_on(write_stream(
            stream(
                b"",
                failed("error: unrecognized subcommand 'cat'\n\nUsage: babysit", 2),
            ),
            &dest,
            &Progress::default(),
        ))
        .unwrap_err();
        assert_eq!(
            explain(e, "ts://t4").to_string(),
            "the babysit on ts://t4 cannot send files: it needs babysit 0.26.0 or later"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_local_file_is_found_where_babysit_finds_it() {
        let dir = temp_dir("local").canonicalize().unwrap();
        std::fs::create_dir(dir.join("src")).unwrap();
        let file = dir.join("src/a.txt");
        std::fs::write(&file, "a").unwrap();
        let d = Some(dir.as_path());
        let absolute = file.to_str().unwrap();
        assert_eq!(local_file(absolute, None, None).as_ref(), Some(&file));
        assert_eq!(local_file("src/a.txt", d, None).as_ref(), Some(&file));
        assert_eq!(local_file("~/src/a.txt", None, d).as_ref(), Some(&file));
        // What a link points at, so its own kind decides how it opens.
        std::os::unix::fs::symlink(&file, dir.join("link.app")).unwrap();
        assert_eq!(local_file("link.app", d, None).as_ref(), Some(&file));
        // Nothing there, or nowhere to start.
        assert_eq!(local_file("src/b.txt", d, d), None);
        assert_eq!(local_file("src/a.txt", None, d), None);
        assert_eq!(local_file("src/a.txt", Some(Path::new("rel")), d), None);
        assert_eq!(local_file("~/src/a.txt", d, None), None);
    }

    #[test]
    fn bytes_are_written_whole() {
        let dir = temp_dir("bytes");
        let dest = dir.join("i.png");
        write_bytes(b"png", &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"png");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn names_come_from_the_last_component() {
        assert_eq!(file_name("/a/b/c.txt"), "c.txt");
        assert_eq!(file_name("c.txt"), "c.txt");
        assert_eq!(file_name("src/dir/"), "dir");
        assert_eq!(file_name("~"), "download");
        assert_eq!(file_name(".."), "download");
        assert_eq!(file_name(""), "download");
    }

    #[test]
    fn reserved_places_number_copies_before_the_extension() {
        let dir = temp_dir("unique");
        assert_eq!(reserve(&dir, "a.txt").unwrap(), dir.join("a.txt"));
        assert!(dir.join("a.txt").exists(), "taken at once");
        assert_eq!(reserve(&dir, "a.txt").unwrap(), dir.join("a 2.txt"));
        assert_eq!(reserve(&dir, "a.txt").unwrap(), dir.join("a 3.txt"));
        std::fs::write(dir.join("Makefile"), "").unwrap();
        assert_eq!(reserve(&dir, "Makefile").unwrap(), dir.join("Makefile 2"));
        std::fs::write(dir.join(".env"), "").unwrap();
        assert_eq!(reserve(&dir, ".env").unwrap(), dir.join(".env 2"));
        // A directory takes the name too.
        std::fs::create_dir(dir.join("d.txt")).unwrap();
        assert_eq!(reserve(&dir, "d.txt").unwrap(), dir.join("d 2.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_to_nothing_takes_its_name_and_is_not_followed() {
        let dir = temp_dir("link");
        let target = dir.join("elsewhere");
        std::os::unix::fs::symlink(&target, dir.join("a.txt")).unwrap();
        assert_eq!(reserve(&dir, "a.txt").unwrap(), dir.join("a 2.txt"));
        assert!(!target.exists(), "nothing is created through the link");
        // A link to an existing file is taken as well.
        std::fs::write(&target, "x").unwrap();
        std::os::unix::fs::symlink(&target, dir.join("b.txt")).unwrap();
        assert_eq!(reserve(&dir, "b.txt").unwrap(), dir.join("b 2.txt"));
        assert_eq!(std::fs::read(&target).unwrap(), b"x");
    }

    #[test]
    fn reserving_gives_up_after_its_tries() {
        let dir = temp_dir("full");
        for name in ["a.txt", "a 2.txt", "a 3.txt"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        let e = reserve_within(&dir, "a.txt", 3).unwrap_err();
        assert!(e.to_string().contains("3 files named like a.txt"), "{e}");
        assert_eq!(
            reserve_within(&dir, "a.txt", 4).unwrap(),
            dir.join("a 4.txt")
        );
    }

    #[test]
    fn only_documents_and_media_open_with_their_app() {
        for name in ["a.txt", "b.MD", "c.pdf", "d.JPEG", "e.mov", "x/y.patch"] {
            assert!(opens_with_default_app(Path::new(name)), "{name}");
        }
        for name in [
            "a.app",
            "b.command",
            "c.sh",
            "d.pkg",
            "e.dmg",
            "f.zip",
            "g.html",
            "h.svg",
            "Makefile",
            ".txt",
            "i.txt.app",
        ] {
            assert!(!opens_with_default_app(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn the_quarantine_value_has_flags_time_and_app() {
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(0x5f1a_2b3c);
        assert_eq!(quarantine_value(at), "0081;5f1a2b3c;Babysit;");
    }
}
