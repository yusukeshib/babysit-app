//! Writing a file whole or not at all: what the engine keeps on disk
//! (`state.json`, the store's parts, the mirrors) is written through
//! [`write_file`], so a write cut off (the app ended, the disk full, the
//! machine lost power) leaves the last complete file, never a part of one.

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Writes `bytes` to `path`, creating its directory when needed: into a
/// file beside it (`<name>.tmp`), flushed to disk, renamed over `path`,
/// and the directory flushed too, so the rename itself survives a power
/// loss (without that, a file system may forget the rename, and with it
/// the new file). The file beside it is removed when a step fails; `path`
/// then holds what it held before.
pub(super) fn write_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = tmp_path(path);
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
    let write = || -> std::io::Result<()> {
        if let Some(dir) = dir {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    sync_dir(dir.unwrap_or(Path::new(".")))
}

/// The file [`write_file`] writes `path` through.
fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".tmp");
    PathBuf::from(name)
}

/// Flushes `dir`'s entries to disk (an `fsync` of the directory).
#[cfg(unix)]
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Elsewhere a directory cannot be opened as a file: the rename is as
/// durable as the system makes it.
#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("babysit-app-atomic-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// The file is written whole, its directory made, and nothing is left
    /// beside it.
    #[test]
    fn writes_the_file_whole() {
        let dir = scratch("whole");
        let path = dir.join("sub").join("f.json");
        write_file(&path, b"one").unwrap();
        write_file(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert!(!tmp_path(&path).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A write that fails leaves the file as it was and no file beside it.
    #[test]
    fn a_failed_write_keeps_the_old_file() {
        let dir = scratch("failed");
        let path = dir.join("f.json");
        write_file(&path, b"old").unwrap();
        // The file beside it cannot be made: a directory has its name.
        std::fs::create_dir_all(tmp_path(&path).join("x")).unwrap();
        assert!(write_file(&path, b"new").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
