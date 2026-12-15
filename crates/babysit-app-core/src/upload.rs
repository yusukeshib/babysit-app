//! Uploads: a file on this machine written for a session on its host
//! ([`Transport::write_file`]), as files dropped onto the composer of a
//! session on another host are.

use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail};

use crate::transport::{ProcessFailed, SessionRef, Transport};

/// The babysit that `babysit put` came with.
pub const PUT_VERSION: &str = "0.27.0";

/// Uploads the file at `local` to `session`'s host, under its own name, and
/// returns the absolute path it was written to there (the name numbered
/// when taken). Only regular files are uploaded: a folder is an error.
pub async fn send(
    transport: &impl Transport,
    session: &SessionRef,
    local: &Path,
) -> Result<String> {
    let name = file_name(local)?;
    let file =
        std::fs::File::open(local).with_context(|| format!("opening {}", local.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("reading {}", local.display()))?;
    if meta.is_dir() {
        bail!("it is a folder; only files can be uploaded");
    }
    if !meta.is_file() {
        bail!("it is not a regular file");
    }
    // A blocking read of a local file, on the caller's (background) task.
    let data = Box::pin(futures::io::AllowStdIo::new(file));
    transport
        .write_file(session, &name, data)
        .await
        .map_err(|e| explain(e, &session.host))
}

/// The name an upload of `local` takes: its last component.
pub fn file_name(local: &Path) -> Result<String> {
    local
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| anyhow!("{} has no file name", local.display()))
}

/// `e` in words for the user: what the host's babysit said, or that it is
/// too old to receive files.
fn explain(e: anyhow::Error, host: &str) -> anyhow::Error {
    match e.downcast_ref::<ProcessFailed>() {
        Some(p) if p.is_usage_error() => anyhow!(
            "the babysit on {host} cannot receive files: it needs babysit {PUT_VERSION} or later"
        ),
        Some(p) if !p.stderr.trim().is_empty() => {
            let msg = p.stderr.trim();
            anyhow!("{}", msg.strip_prefix("Error: ").unwrap_or(msg))
        }
        _ => e,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use futures::AsyncReadExt as _;

    use super::*;
    use crate::screen::Screen;
    use crate::transport::{Attachment, BoxReader, LogStream, RunSpec, SessionInfo, SessionStatus};

    /// A `write_file` call: the session, the name and the bytes.
    type Sent = (SessionRef, String, Vec<u8>);

    /// Records what `write_file` got and answers with a path, or fails
    /// with `fail`.
    #[derive(Clone, Default)]
    struct Fake {
        got: Arc<Mutex<Vec<Sent>>>,
        fail: Option<ProcessFailed>,
    }

    impl Transport for Fake {
        async fn status(&self, _: &SessionRef) -> Result<SessionStatus> {
            bail!("none")
        }
        fn attach(&self, _: &SessionRef, _: u64) -> Result<Attachment> {
            bail!("none")
        }
        fn log(&self, _: &SessionRef, _: u64, _: bool) -> Result<LogStream> {
            bail!("none")
        }
        async fn screenshot(&self, _: &SessionRef) -> Result<Screen> {
            bail!("none")
        }
        async fn write_file(
            &self,
            session: &SessionRef,
            name: &str,
            mut data: BoxReader,
        ) -> Result<String> {
            let mut bytes = Vec::new();
            data.read_to_end(&mut bytes).await?;
            if let Some(f) = &self.fail {
                return Err(f.clone().into());
            }
            self.got
                .lock()
                .unwrap()
                .push((session.clone(), name.to_owned(), bytes));
            Ok(format!("/home/u/.babysit/uploads/{}/{name}", session.id))
        }
        async fn list(
            &self,
            _: &str,
            _: crate::transport::SessionScope,
        ) -> Result<Vec<SessionInfo>> {
            bail!("none")
        }
        async fn hosts(&self, _: &[String]) -> Result<Vec<crate::transport::RemoteHost>> {
            bail!("none")
        }
        async fn run(&self, _: &RunSpec) -> Result<SessionRef> {
            bail!("none")
        }
        async fn kill(&self, _: &SessionRef) -> Result<()> {
            bail!("none")
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "babysit-app-upload-{label}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_file_is_sent_under_its_name() {
        let dir = temp_dir("ok");
        let bytes: Vec<u8> = (0..=255).cycle().take(200_000).collect();
        std::fs::write(dir.join("shot 1.png"), &bytes).unwrap();
        let fake = Fake::default();
        let session = SessionRef::new("ts://t4", "s1");
        let path =
            futures::executor::block_on(send(&fake, &session, &dir.join("shot 1.png"))).unwrap();
        assert_eq!(path, "/home/u/.babysit/uploads/s1/shot 1.png");
        let got = fake.got.lock().unwrap();
        assert_eq!(*got, [(session, "shot 1.png".to_owned(), bytes)]);
    }

    #[test]
    fn folders_and_missing_files_are_not_sent() {
        let dir = temp_dir("folder");
        let fake = Fake::default();
        let session = SessionRef::new("ts://t4", "s1");
        let e = futures::executor::block_on(send(&fake, &session, &dir)).unwrap_err();
        assert!(e.to_string().contains("folder"), "{e:#}");
        let e = futures::executor::block_on(send(&fake, &session, &dir.join("nope"))).unwrap_err();
        assert!(format!("{e:#}").contains("opening"), "{e:#}");
        assert!(fake.got.lock().unwrap().is_empty());
    }

    #[test]
    fn failures_say_why_and_an_older_babysit_is_named() {
        let dir = temp_dir("fail");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let session = SessionRef::new("ts://t4", "s1");
        let failing = |stderr: &str, code| Fake {
            fail: Some(ProcessFailed {
                command: "babysit put".into(),
                code: Some(code),
                stderr: stderr.into(),
            }),
            ..Fake::default()
        };
        let e = futures::executor::block_on(send(
            &failing("Error: no session matching `s1`", 1),
            &session,
            &dir.join("a.txt"),
        ))
        .unwrap_err();
        assert_eq!(e.to_string(), "no session matching `s1`");
        let e = futures::executor::block_on(send(
            &failing("error: unrecognized subcommand 'put'\n\nUsage: babysit", 2),
            &session,
            &dir.join("a.txt"),
        ))
        .unwrap_err();
        assert_eq!(
            e.to_string(),
            "the babysit on ts://t4 cannot receive files: it needs babysit 0.27.0 or later"
        );
    }

    #[test]
    fn names_are_the_last_component() {
        assert_eq!(file_name(Path::new("/tmp/a b.txt")).unwrap(), "a b.txt");
        assert!(file_name(Path::new("/")).is_err());
    }
}
