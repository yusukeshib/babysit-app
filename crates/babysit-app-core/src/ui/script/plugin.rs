//! Plugin files: one `NAME.luau`, or a folder with an `init.luau`.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::SystemTime;

use mlua::{Lua, Table, Value as LuaValue};

/// How deep folders are read (links can make a loop).
const MAX_DEPTH: usize = 8;

/// A plugin's source, read at once, so that a version that works can be
/// loaded again after its files changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plugin {
    /// `names.luau`, or the folder's name.
    pub name: String,
    /// The file that runs first.
    main: String,
    /// Its files by their path in the folder.
    files: BTreeMap<String, String>,
    /// Why it could not be read.
    unreadable: Option<String>,
}

impl Plugin {
    /// Whether `word` is anywhere in its text.
    pub(super) fn names(&self, word: &str) -> bool {
        self.files.values().any(|text| text.contains(word))
    }

    /// A plugin of one file.
    pub fn new(name: &str, text: &str) -> Self {
        Self {
            name: name.into(),
            main: name.into(),
            files: [(name.to_owned(), text.to_owned())].into(),
            unreadable: None,
        }
    }

    fn read(name: String, path: &Path) -> Self {
        let mut p = Self {
            main: name.clone(),
            name,
            ..Self::default()
        };
        let mut found = Vec::new();
        if path.is_dir() {
            p.main = "init.luau".into();
            luau_files(path, 0, &mut found);
        } else {
            found.push(path.to_owned());
        }
        for file in found {
            let key = match file.strip_prefix(path) {
                Ok(rel) if !rel.as_os_str().is_empty() => rel.to_string_lossy().into_owned(),
                _ => p.main.clone(),
            };
            match std::fs::read_to_string(&file) {
                Ok(text) => drop(p.files.insert(key, text)),
                Err(e) => p.unreadable = Some(format!("cannot read {}: {e}", file.display())),
            }
        }
        p
    }

    /// Runs the plugin. `require("babysit/ui")` in it is `api`, and
    /// `require("./other")` a file of its folder.
    pub(super) fn run(&self, lua: &Lua, api: Table) -> mlua::Result<()> {
        if let Some(e) = &self.unreadable {
            return Err(mlua::Error::runtime(e));
        }
        let modules = Rc::new(Modules {
            plugin: self.clone(),
            api,
            done: RefCell::default(),
        });
        modules.run(lua, &self.main).map(drop)
    }
}

struct Modules {
    plugin: Plugin,
    api: Table,
    /// What each file returned; `None` while it runs.
    done: RefCell<HashMap<String, Option<LuaValue>>>,
}

impl Modules {
    fn run(self: &Rc<Self>, lua: &Lua, file: &str) -> mlua::Result<LuaValue> {
        match self.done.borrow().get(file) {
            Some(Some(v)) => return Ok(v.clone()),
            Some(None) => {
                return Err(mlua::Error::runtime(format!(
                    "{file} requires itself through another file"
                )));
            }
            None => {}
        }
        let Some(text) = self.plugin.files.get(file) else {
            return Err(mlua::Error::runtime(format!("no file {file}")));
        };
        self.done.borrow_mut().insert(file.into(), None);
        let env = lua.create_table()?;
        let meta = lua.create_table()?;
        meta.set("__index", lua.globals())?;
        env.set_metatable(Some(meta))?;
        let (this, from) = (self.clone(), file.to_owned());
        env.set(
            "require",
            lua.create_function(move |lua, name: String| {
                if name == "babysit/ui" {
                    return Ok(LuaValue::Table(this.api.clone()));
                }
                let file = resolve(&from, &name).ok_or_else(|| {
                    mlua::Error::runtime(format!(
                        "no module `{name}`: use \"babysit/ui\", or \"./name\" for a file of the plugin"
                    ))
                })?;
                this.run(lua, &file)
            })?,
        )?;
        let chunk = if self.plugin.files.len() == 1 && file == self.plugin.name {
            format!("={file}")
        } else {
            format!("={}/{file}", self.plugin.name)
        };
        let out: LuaValue = lua.load(text).set_name(chunk).set_environment(env).eval()?;
        self.done
            .borrow_mut()
            .insert(file.into(), Some(out.clone()));
        Ok(out)
    }
}

/// The file `name` (`./x`, `../x`) means in the file `from`.
fn resolve(from: &str, name: &str) -> Option<String> {
    if !name.starts_with("./") && !name.starts_with("../") {
        return None;
    }
    let mut parts: Vec<&str> = from.split('/').collect();
    parts.pop();
    for part in name.split('/') {
        match part {
            "." | "" => {}
            ".." => drop(parts.pop()?),
            p => parts.push(p),
        }
    }
    let path = parts.join("/");
    Some(if path.ends_with(".luau") {
        path
    } else {
        path + ".luau"
    })
}

fn hidden(path: &Path) -> bool {
    path.file_name()
        .is_none_or(|n| n.to_string_lossy().starts_with('.'))
}

fn is_luau(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "luau")
}

/// The entries of `dir` that are not hidden, by name.
fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| !hidden(p))
        .collect();
    all.sort();
    all
}

fn luau_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    for path in entries(dir) {
        if path.is_dir() {
            if depth < MAX_DEPTH {
                luau_files(&path, depth + 1, out);
            }
        } else if is_luau(&path) {
            out.push(path);
        }
    }
}

/// The plugins of `path` in the order they load: a folder of plugins, or
/// one plugin (a file, or a folder with an `init.luau`). None when there is
/// no such path.
pub fn read_plugins(path: &Path) -> Vec<Plugin> {
    let one = |path: &Path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        Plugin::read(name.into_owned(), path)
    };
    if !path.exists() {
        return Vec::new();
    }
    if !path.is_dir() || path.join("init.luau").exists() {
        return vec![one(path)];
    }
    entries(path)
        .iter()
        .filter(|p| {
            if p.is_dir() {
                p.join("init.luau").exists()
            } else {
                is_luau(p)
            }
        })
        .map(|p| one(p))
        .collect()
}

/// The `.luau` files of the plugin `name` in the folder `dir`, as paths in
/// it; also those that cannot be read.
pub fn plugin_files(dir: &Path, name: &str) -> Vec<String> {
    let mut found = Vec::new();
    let path = dir.join(name);
    if path.is_dir() {
        luau_files(&path, 0, &mut found);
    } else {
        found.push(path);
    }
    let rel = |f: &PathBuf| Some(f.strip_prefix(dir).ok()?.to_string_lossy().into_owned());
    found.iter().filter_map(rel).collect()
}

/// What changes when a file of [`read_plugins`] does.
pub type Stamp = Vec<(PathBuf, Option<SystemTime>, u64)>;

pub fn stamp(path: &Path) -> Stamp {
    let mut files = Vec::new();
    if path.is_dir() {
        luau_files(path, 0, &mut files);
    } else if path.exists() {
        files.push(path.to_owned());
    }
    files
        .into_iter()
        .map(|f| {
            let m = std::fs::metadata(&f).ok();
            let (time, len) = m.map_or((None, 0), |m| (m.modified().ok(), m.len()));
            (f, time, len)
        })
        .collect()
}
