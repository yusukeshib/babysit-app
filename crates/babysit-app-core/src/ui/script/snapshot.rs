//! A plugins folder as one file, for the app on another device to follow.
//!
//! The Mac app writes it next to its plugins whenever they change; an
//! iPhone or iPad, whose sandbox nobody can put files in, reads it from the
//! host chosen there. One file, replaced at once, so a reader never sees
//! half of a change, and needs no list of the folder.

use std::collections::BTreeMap;
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use super::plugin::luau_files;

/// The layout of the file. A reader refuses a newer one.
pub const FORMAT: u32 = 1;

/// The largest snapshot written or taken, in bytes of JSON.
pub const MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Where the Mac app keeps the snapshot of its own plugins folder, as
/// `babysit cat` takes it on any host.
pub const REMOTE_PATH: &str = "~/.config/babysit-app/plugins.snapshot.json";

/// The `.luau` files of a plugins folder, by their path in it (with `/`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub format: u32,
    /// The program of the app that wrote it: it does there what the
    /// plugins ask for on the other device (`plugin-request`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    pub files: BTreeMap<String, String>,
}

impl Snapshot {
    /// The folder at `path`; empty when there is none. A file that cannot
    /// be read, or is not UTF-8, is an error: a reader would otherwise run
    /// without it and nobody would know.
    pub fn read(path: &Path) -> Result<Self, String> {
        let mut found = Vec::new();
        if path.is_dir() {
            luau_files(path, 0, &mut found);
        }
        let mut files = BTreeMap::new();
        for file in found {
            let name = file
                .strip_prefix(path)
                .map_err(|e| format!("{}: {e}", file.display()))?
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let text =
                std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
            files.insert(name, text);
        }
        Ok(Self {
            format: FORMAT,
            app: None,
            files,
        })
    }

    pub fn to_json(&self) -> Result<String, String> {
        let text = serde_json::to_string(self).map_err(|e| e.to_string())?;
        if text.len() as u64 > MAX_BYTES {
            return Err(format!(
                "the plugins are {} bytes, over the {MAX_BYTES} another device takes",
                text.len()
            ));
        }
        Ok(text)
    }

    /// What `text` holds, when every path in it stays in the folder.
    pub fn parse(text: &[u8]) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Head {
            format: u32,
        }
        // The format first: a newer one may have other fields.
        let head: Head = serde_json::from_slice(text).map_err(|e| e.to_string())?;
        if head.format != FORMAT {
            return Err(format!(
                "format {} (this app reads {FORMAT}): update the app",
                head.format
            ));
        }
        let snapshot: Self = serde_json::from_slice(text).map_err(|e| e.to_string())?;
        for name in snapshot.files.keys() {
            check_name(name)?;
        }
        Ok(snapshot)
    }

    /// Makes `dir` hold these files and no others. Written beside it first
    /// and then renamed, so a failure leaves the old folder.
    pub fn write_to(&self, dir: &Path) -> Result<(), String> {
        for name in self.files.keys() {
            check_name(name)?;
        }
        let at = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
        let (new, old) = (dir.with_extension("new"), dir.with_extension("old"));
        remove_dir(&new)?;
        std::fs::create_dir_all(&new).map_err(|e| at(&new, e))?;
        for (name, text) in &self.files {
            let file = new.join(name);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent).map_err(|e| at(parent, e))?;
            }
            std::fs::write(&file, text).map_err(|e| at(&file, e))?;
        }
        // An interrupted swap left only the old folder: it is `dir` again.
        if !dir.exists() && old.exists() {
            std::fs::rename(&old, dir).map_err(|e| at(&old, e))?;
        }
        remove_dir(&old)?;
        if dir.exists() {
            std::fs::rename(dir, &old).map_err(|e| at(dir, e))?;
        }
        if let Err(e) = std::fs::rename(&new, dir) {
            let _ = std::fs::rename(&old, dir);
            return Err(at(dir, e));
        }
        remove_dir(&old)
    }
}

fn remove_dir(dir: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{}: {e}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// `name` is a `.luau` file below the folder: the host chose it, and it
/// must not reach another file of the app.
fn check_name(name: &str) -> Result<(), String> {
    let path = Path::new(name);
    let inside = !name.is_empty()
        && !name.contains(['\\', '\0'])
        && path.components().all(|c| matches!(c, Component::Normal(_)));
    if inside && path.extension().is_some_and(|e| e == "luau") {
        Ok(())
    } else {
        Err(format!("{name:?} is not the path of a plugin's file"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("babysit-app-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_folder_comes_out_as_it_went_in() {
        let dir = temp("snapshot");
        let (from, to) = (dir.join("from"), dir.join("plugins"));
        std::fs::create_dir_all(from.join("big")).unwrap();
        std::fs::write(from.join("a.luau"), "-- a").unwrap();
        std::fs::write(from.join("big/init.luau"), "require('./part')").unwrap();
        std::fs::write(from.join("big/part.luau"), "return 1").unwrap();
        std::fs::write(from.join("notes.txt"), "not a plugin").unwrap();

        let snapshot = Snapshot::read(&from).unwrap();
        let names: Vec<&str> = snapshot.files.keys().map(String::as_str).collect();
        assert_eq!(names, ["a.luau", "big/init.luau", "big/part.luau"]);
        let json = snapshot.to_json().unwrap();
        assert_eq!(Snapshot::parse(json.as_bytes()).unwrap(), snapshot);

        // What was there goes, and nothing is left beside it.
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(to.join("gone.luau"), "").unwrap();
        snapshot.write_to(&to).unwrap();
        assert_eq!(Snapshot::read(&to).unwrap(), snapshot);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);

        assert!(Snapshot::read(&dir.join("none")).unwrap().files.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_path_out_of_the_folder_is_refused() {
        for name in [
            "../state.luau",
            "/etc/x.luau",
            "a/../../x.luau",
            "./a.luau",
            "..\\x.luau",
            "state.json",
            "",
        ] {
            let text = serde_json::json!({"format": FORMAT, "files": {name: ""}}).to_string();
            assert!(Snapshot::parse(text.as_bytes()).is_err(), "{name}");
        }
    }

    #[test]
    fn a_newer_format_is_refused_by_its_number() {
        let e = Snapshot::parse(br#"{"format": 2, "other": []}"#).unwrap_err();
        assert!(e.contains("format 2"), "{e}");
        assert!(Snapshot::parse(b"{").is_err());
    }
}
