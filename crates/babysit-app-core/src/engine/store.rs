//! The store: what the engine keeps on disk between runs, so that an app
//! started again (iOS ends a suspended app without notice) shows the
//! session list at once and loses no prompt on its way.
//!
//! babysit holds the state; the store keeps a copy of parts of it, which
//! can be deleted and is read again from babysit, except the outbox, whose
//! entries are nowhere else until babysit has them. It is a directory of
//! its own (the app's `store/`, see [`super::Options::store`]), one file
//! per part:
//!
//! - `list.json`: each host's last rows, with when its list was last known
//!   to be followed, and the last answer of `babysit hosts` (`hosts`, and
//!   apart those it reported offline, `offline_hosts`, which are not
//!   dialed at the next start);
//! - `outbox.json`: the outbox entries not written to their agent yet
//!   (queued, being sent, failed; an entry of an agent other than pi says
//!   which, `agent`) and the sessions whose input may end inside a line
//!   (see [`super::outbox`]);
//! - `dialogs.json`: the dialogs the app answered, and the dialogs sessions
//!   were left with waiting (with when they time out);
//! - `mirrors.json` and `mirrors/`: the sources of the transcripts of the
//!   sessions opened last, one file each, and their index (see
//!   [`super::mirror`]);
//! - `version`: the format of the files ([`FORMAT`]): a store of another
//!   format is emptied and written anew, but for its `outbox.json`, kept
//!   beside it (see [`keep_outbox`]);
//! - `lock`: held while an engine uses the store; another process finds it
//!   taken and keeps nothing (two outboxes would overwrite each other, and
//!   a prompt cancelled in one would be sent by the other).
//!
//! **Loading** happens once, when the engine starts. A file that cannot be
//! read or parsed is left out, and so is an element of one (a row, an
//! entry, a dialog) that cannot be: the rest is used, and one notice says
//! what was left out when it matters (a file, outbox entries). The next
//! write replaces the file.
//!
//! What is loaded shows at once, never as current: the list's rows carry
//! the time their host's list was last known to be followed
//! ([`Seen::stored`]: `$.deck.list_stale_text` says how old they are), and
//! they tell a session's kind but not whether it runs now. Until its
//! host's list arrives in this run, a stored row never makes the engine
//! decide that a session ended or runs for what writes to it or fails
//! something (see [`super::list::SessionList::unconfirmed`]).
//!
//! **Writing**: a change is written within [`DELAY`] (a new outbox entry at
//! once), only the parts that changed (the list: when its rows or hosts
//! did; a mirror: what was recorded since). [`super::Action::Flush`] writes
//! every part at once (the iOS app sends it when it goes to the
//! background, the Mac app when it quits), and so does an engine that
//! stops; the list then also keeps until when its hosts were followed. The
//! engine thread only serializes; a thread of the store's writes each file
//! whole or not at all ([`atomic::write_file`]), so a write cut off (the
//! app ended, the disk full, the power lost) leaves the last complete file
//! (mirrors are also appended to: see [`super::mirror`] for why a cut
//! append is never misread). Mirror files are written before the parts, so
//! the index never names a mirror that was not written. A write that fails
//! tells once, and the engine goes on with what it has in memory; later
//! changes are tried again (a mirror that failed is dropped).
//!
//! A command written to pi just before the app ended can still be stored
//! as unsent: it is sent again with its key, and babysit, which remembers
//! a session's last 1024 keys, writes it at most once.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use async_io::Timer;
use futures::channel::oneshot;
use serde_json::{Value, json};

use super::atomic;
use super::list::ListSeed;
use super::mirror;
use super::stale::Seen;
use super::{Engine, Reply};
use crate::agent::PendingRequest;
use crate::driver::NoticeLevel;
use crate::transport::{RemoteHost, SessionInfo, SessionRef};

/// The format of the store's files: a store of another one is dropped.
pub(super) const FORMAT: &str = "1";
/// How long changes are gathered before they are written. (Short in
/// tests.)
const DELAY: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_secs(1)
};

const VERSION_FILE: &str = "version";
const LOCK_FILE: &str = "lock";
const LIST_FILE: &str = "list.json";
const OUTBOX_FILE: &str = "outbox.json";
const DIALOGS_FILE: &str = "dialogs.json";

/// The engine's store (see the [module](self)).
#[derive(Default)]
pub(super) struct Store {
    /// The directory; `None`: nothing is kept.
    dir: Option<PathBuf>,
    /// The store's lock, held while the engine runs.
    _lock: Option<File>,
    /// To the writer thread, started with the first write.
    writer: Option<std_mpsc::Sender<Job>>,
    /// What the files hold (as far as the writes sent so far go).
    written: Written,
    /// A write is due ([`DELAY`] after a change).
    scheduled: bool,
    /// A write failed in this run (and said so).
    told: bool,
}

/// What was last written of each part.
#[derive(Default)]
struct Written {
    version: bool,
    /// The list's revision and `babysit hosts` answer.
    list: Option<(u64, Option<Vec<RemoteHost>>)>,
    outbox: Option<Vec<u8>>,
    dialogs: Option<Vec<u8>>,
    mirrors: Option<Vec<u8>>,
}

/// Files for the writer thread, and where to say how it went.
struct Job {
    dir: PathBuf,
    /// Done first: the index (a part) names only mirrors written.
    mirrors: Vec<mirror::Op>,
    files: Vec<(&'static str, Vec<u8>)>,
    done: oneshot::Sender<Result<(), Failed>>,
}

/// Why a job failed, and the mirror files it could not write.
struct Failed {
    why: String,
    mirrors: Vec<String>,
}

fn writer_stopped() -> Failed {
    Failed {
        why: "the store's writer stopped".to_owned(),
        mirrors: Vec::new(),
    }
}

/// A job sent to the writer: how it went, once it is done, and the mirror
/// files it writes or removes.
struct SentJob {
    done: oneshot::Receiver<Result<(), Failed>>,
    mirrors: Vec<String>,
}

/// What the store held when the engine started.
#[derive(Default)]
pub(super) struct Loaded {
    list: Option<StoredList>,
    outbox: Option<Value>,
    dialogs: Option<Value>,
    mirrors: Option<Value>,
    /// What to tell about reading it.
    problems: Vec<String>,
}

/// The stored session list.
struct StoredList {
    /// The last answer of `babysit hosts`: those of `offline_hosts`
    /// offline, the others not known to be either.
    hosts: Option<Vec<RemoteHost>>,
    /// By host: when its list was last known to be followed, and its rows.
    lists: BTreeMap<String, (Option<u64>, Vec<Arc<SessionInfo>>)>,
}

impl Store {
    /// Opens the store in `dir` (`None`: nothing is kept): takes its lock,
    /// empties one of another format and reads its parts. Without the lock
    /// (another process has it) or the directory, nothing is kept in this
    /// run, as `problems` say.
    pub(super) fn open(dir: Option<PathBuf>) -> (Self, Loaded) {
        let Some(dir) = dir else {
            return (Self::default(), Loaded::default());
        };
        let shown = dir.display().to_string();
        let lock = std::fs::create_dir_all(&dir).and_then(|()| take_lock(&dir));
        let lock = match lock {
            Ok(Some(f)) => f,
            Ok(None) => {
                let text = format!("{shown} is in use by another babysit-app: nothing is kept");
                return (Self::default(), Loaded::problem(text));
            }
            Err(e) => {
                let text = format!("cannot use {shown} ({e}): nothing is kept");
                return (Self::default(), Loaded::problem(text));
            }
        };
        let mut loaded = Loaded::default();
        match std::fs::read_to_string(dir.join(VERSION_FILE)) {
            Ok(v) if v.trim() == FORMAT => {
                loaded.list =
                    read_part(&dir, LIST_FILE, &mut loaded.problems).map(|v| parse_list(&v));
                loaded.outbox = read_part(&dir, OUTBOX_FILE, &mut loaded.problems);
                loaded.dialogs = read_part(&dir, DIALOGS_FILE, &mut loaded.problems);
                // A cache: one that cannot be read is dropped without a
                // word (its mirrors' files go with it).
                loaded.mirrors = read_part(&dir, mirror::INDEX_FILE, &mut Vec::new());
            }
            // A new store, or one written by another version of the app,
            // which this one cannot read: started anew, but for its
            // outbox, the only part babysit has no copy of, which is kept
            // beside it for the user (see `keep_outbox`).
            other => {
                let stale = match &other {
                    Ok(_) => true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => has_parts(&dir),
                    Err(_) => true,
                };
                if stale {
                    let format = other.as_deref().ok().map(str::trim);
                    // An outbox that cannot be kept is not dropped either:
                    // nothing is kept in this run instead.
                    let kept = match keep_outbox(&dir, format) {
                        Ok(kept) => kept,
                        Err(e) => {
                            let text = format!(
                                "kept by another version of the app, and its {OUTBOX_FILE} \
                                 cannot be kept beside it ({e}): nothing is kept"
                            );
                            return (Self::default(), Loaded::problem(text));
                        }
                    };
                    let mut text = match clear(&dir) {
                        Ok(()) => "kept by another version of the app: dropped".to_owned(),
                        Err(e) => format!("kept by another version of the app; cannot drop: {e}"),
                    };
                    if let Some(name) = kept {
                        text.push_str(&format!(" (its unsent messages are kept in {name})"));
                    }
                    loaded.problems.push(text);
                }
            }
        }
        let store = Self {
            dir: Some(dir),
            _lock: Some(lock),
            ..Self::default()
        };
        (store, loaded)
    }

    /// The directory, when a store is kept.
    pub(super) fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }
}

impl Loaded {
    fn problem(text: String) -> Self {
        Self {
            problems: vec![text],
            ..Self::default()
        }
    }
}

/// Takes the store's lock; `None` when another process holds it.
fn take_lock(dir: &Path) -> std::io::Result<Option<File>> {
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Whether `dir` holds anything besides the lock, outboxes kept from
/// another format (see [`keep_outbox`]) and files cut off while they were
/// written (a first run that ended before its first write completed).
fn has_parts(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name != LOCK_FILE && !name.ends_with(".tmp") && !is_kept_outbox(&name)
        })
    })
}

/// Whether `name` is an outbox kept from another format (see
/// [`keep_outbox`]).
fn is_kept_outbox(name: &str) -> bool {
    name.starts_with(&format!("{OUTBOX_FILE}.v")) && name.ends_with(".bad")
}

/// Keeps the `outbox.json` of a store of another format (`format`, the
/// `version` file's content; `None` when there is none) beside the new
/// store, as `outbox.json.v<format>.bad` (`.v<format>.<n>.bad` when that
/// is taken): this version cannot read it, but its entries are prompts
/// nowhere else, which the user can still copy from it. Returns the name
/// it is kept as, `None` when there is no outbox.
fn keep_outbox(dir: &Path, format: Option<&str>) -> std::io::Result<Option<String>> {
    let from = dir.join(OUTBOX_FILE);
    if !from.exists() {
        return Ok(None);
    }
    // A file name, whatever the version file holds.
    let format: String = format
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(32)
        .collect();
    let format = if format.is_empty() {
        "unknown".to_owned()
    } else {
        format
    };
    for n in 1..100 {
        let name = match n {
            1 => format!("{OUTBOX_FILE}.v{format}.bad"),
            n => format!("{OUTBOX_FILE}.v{format}.{n}.bad"),
        };
        let to = dir.join(&name);
        if to.exists() {
            continue;
        }
        std::fs::rename(&from, &to)?;
        return Ok(Some(name));
    }
    Err(std::io::Error::other("too many outboxes kept already"))
}

/// Removes everything in `dir` but the lock and the outboxes kept from
/// other formats (see [`keep_outbox`]).
fn clear(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == std::ffi::OsStr::new(LOCK_FILE) || is_kept_outbox(&name.to_string_lossy()) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Reads part `name` as JSON; `None` (and why in `problems`) when it cannot
/// be read, `None` alone when there is none.
fn read_part(dir: &Path, name: &str, problems: &mut Vec<String>) -> Option<Value> {
    match std::fs::read(dir.join(name)) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(v) => Some(v),
            Err(e) => {
                problems.push(format!("{name} is unreadable ({e}): left out"));
                None
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            problems.push(format!("cannot read {name} ({e}): left out"));
            None
        }
    }
}

/// The stored list; what cannot be read is left out. Without
/// `offline_hosts` (written by an earlier version), no host is known to
/// be offline.
fn parse_list(v: &Value) -> StoredList {
    let strings = |key: &str| {
        v.get(key).and_then(Value::as_array).map(|hs| {
            hs.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
    };
    let offline = strings("offline_hosts").unwrap_or_default();
    let hosts = strings("hosts").map(|hs| {
        hs.into_iter()
            .map(|host| RemoteHost {
                online: offline.contains(&host).then_some(false),
                host,
            })
            .collect()
    });
    let mut lists = BTreeMap::new();
    for (host, list) in v
        .get("lists")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let seen_at = list.get("seen_at").and_then(Value::as_u64);
        let rows = list
            .get("rows")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|raw| {
                let mut raw = raw.clone();
                raw.as_object_mut()?
                    .insert("host".to_owned(), Value::String(host.clone()));
                SessionInfo::from_value(raw).ok().map(Arc::new)
            })
            .collect();
        lists.insert(host.clone(), (seen_at, rows));
    }
    StoredList { hosts, lists }
}

/// A request as `dialogs.json` (and a mirror) keeps it: as earlier
/// versions wrote a pi dialog, whose id is its record's `id`; a request
/// whose record has its id elsewhere (another agent's) has `id` too.
pub(super) fn dialog_value(d: &PendingRequest) -> Value {
    let mut v = json!({
        "record": d.record,
        "in_run": d.in_run,
        "elapsed": d.elapsed,
        "expires_at": d.expires_at,
    });
    if d.record.get("id").and_then(Value::as_str) != Some(d.id.as_str()) {
        v["id"] = json!(d.id);
    }
    v
}

/// A dialog of `dialogs.json` (or a mirror); `None` when it cannot be
/// read.
pub(super) fn parse_dialog(v: &Value) -> Option<PendingRequest> {
    let record = v.get("record")?.clone();
    // Written by earlier versions (and for pi): the id is the record's.
    let id = match v.get("id") {
        Some(id) => id.as_str()?.to_owned(),
        None => record
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    };
    let d = PendingRequest {
        id,
        record,
        in_run: v.get("in_run")?.as_bool()?,
        elapsed: v.get("elapsed")?.as_u64()?,
        expires_at: match v.get("expires_at")? {
            Value::Null => None,
            at => Some(at.as_u64()?),
        },
    };
    (!d.id().is_empty()).then_some(d)
}

/// Writes `files` into `dir`, each whole or not at all (see
/// [`atomic::write_file`]).
fn write_files(dir: &Path, files: &[(&'static str, Vec<u8>)]) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    for (name, bytes) in files {
        let path = dir.join(name);
        atomic::write_file(&path, bytes)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    Ok(())
}

/// The writer thread: writes each job's mirror files, then its files, in
/// turn, until the store is dropped. A mirror that fails does not keep
/// the parts from being written.
fn writer(jobs: std_mpsc::Receiver<Job>) {
    // Mirror files whose last operation failed (see `mirror::write_op`).
    let mut failed = std::collections::HashSet::new();
    for job in jobs {
        let mirror_dir = job.dir.join(mirror::DIR);
        let mut errors = Vec::new();
        let mut mirrors = Vec::new();
        for op in &job.mirrors {
            if let Err(e) = mirror::write_op(&mirror_dir, op, &mut failed) {
                errors.push(e);
                mirrors.extend(op.written().map(str::to_owned));
            }
        }
        if let Err(e) = write_files(&job.dir, &job.files) {
            errors.push(e);
        }
        let r = match errors.first() {
            None => Ok(()),
            Some(why) => Err(Failed {
                why: why.clone(),
                mirrors,
            }),
        };
        let _ = job.done.send(r);
    }
}

impl Engine {
    /// Takes in what the store held when the engine started: the list's
    /// rows (shown at once, as old as they are; see the [module](self)),
    /// the outbox and the dialogs. Tells what could not be read.
    pub(super) fn restore_stored(&mut self, loaded: Loaded) {
        let Loaded {
            list,
            outbox,
            dialogs,
            mirrors,
            mut problems,
        } = loaded;
        self.restore_mirrors(mirrors.as_ref());
        if let Some(stored) = list {
            self.restore_list(stored);
        }
        if let Some(v) = outbox {
            let restored = self.outbox.restore(&v);
            for request_id in restored.answering {
                self.answering.insert(request_id);
            }
            // Their sessions' rows say whether they run only once their
            // host's list arrives.
            self.list.unconfirmed.extend(restored.hosts);
            if restored.dropped > 0 {
                problems.push(format!(
                    "{} outbox entries are unreadable: left out",
                    restored.dropped
                ));
            }
        }
        if let Some(v) = dialogs {
            self.restore_dialogs(&v);
        }
        if !problems.is_empty() {
            let problems = problems.join("; ");
            // Without a store, the problem names the directory.
            match &self.store.dir {
                Some(dir) => {
                    let text = format!("{}: {problems}", dir.display());
                    self.notify(NoticeLevel::Warning, text);
                }
                None => self.notify(NoticeLevel::Error, problems),
            }
        }
    }

    /// The stored list: its rows show until each host's list arrives, its
    /// hosts are followed at once, and it is as old as the last time a
    /// host's list was followed.
    fn restore_list(&mut self, stored: StoredList) {
        let list = &mut self.list;
        let mut rows = BTreeMap::new();
        for (host, (seen_at, host_rows)) in stored.lists {
            if let Some(at) = seen_at {
                list.host_seen.insert(host.clone(), at);
            }
            list.unconfirmed.insert(host.clone());
            rows.insert(host, host_rows);
        }
        list.seen = Seen::stored(list.host_seen.values().copied().max());
        if let Some(hosts) = &stored.hosts {
            list.hosts = hosts.iter().map(|h| h.host.clone()).collect();
            list.offline_hosts = hosts
                .iter()
                .filter(|h| h.is_offline())
                .map(|h| h.host.clone())
                .collect();
        }
        list.sessions = rows.values().flatten().cloned().collect();
        list.listed = Arc::new(
            list.sessions
                .iter()
                .map(|s| SessionRef::new(s.host.clone(), s.id.clone()))
                .collect(),
        );
        list.list_rev += 1;
        list.seed = Some(ListSeed {
            hosts: stored.hosts,
            rows,
            ended: BTreeMap::new(),
            // An earlier run's hosts: their first streams ask for the
            // sessions that have not finished.
            seen: BTreeMap::new(),
        });
    }

    /// The stored dialogs: those answered, and those sessions were left
    /// with waiting (dropped as they time out, see
    /// [`Engine::track_waiting`]).
    fn restore_dialogs(&mut self, v: &Value) {
        for pair in v
            .get("answered")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some([id, response]) = pair.as_array().map(Vec::as_slice)
                && let Some(id) = id.as_str()
            {
                self.answered.insert(id.to_owned(), response.clone());
            }
        }
        for w in v
            .get("waiting")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(host), Some(id)) = (
                w.get("host").and_then(Value::as_str),
                w.get("id").and_then(Value::as_str),
            ) else {
                continue;
            };
            let dialogs: Vec<PendingRequest> = w
                .get("dialogs")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(parse_dialog)
                .collect();
            if !dialogs.is_empty() {
                self.waiting.insert(SessionRef::new(host, id), dialogs);
            }
        }
        self.track_waiting();
    }

    /// Something changed: what the store keeps is written within
    /// [`DELAY`].
    pub(super) fn store_touched(&mut self) {
        if self.store.dir.is_none() || self.store.scheduled {
            return;
        }
        self.store.scheduled = true;
        self.spawn_task(|weak| async move {
            Timer::after(DELAY).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            e.store.scheduled = false;
            e.flush_store(false, None);
        })
        .detach();
    }

    /// The parts that changed since they were last written, with the
    /// version first in a new store; every part when `all` is set (the list
    /// then keeps when its hosts were last followed, and the answer says
    /// whether all of it is on disk, whatever earlier writes still do).
    fn store_files(&mut self, all: bool) -> Vec<(&'static str, Vec<u8>)> {
        if all {
            self.store.written = Written::default();
        }
        let mut files = Vec::new();
        if !self.store.written.version {
            self.store.written.version = true;
            files.push((VERSION_FILE, format!("{FORMAT}\n").into_bytes()));
        }
        let hosts =
            (self.list.hosts_read || !self.list.hosts.is_empty()).then(|| self.list.remote_hosts());
        let key = (self.list.list_rev, hosts);
        if self.store.written.list.as_ref() != Some(&key) {
            files.push((LIST_FILE, self.list_bytes(key.1.as_deref())));
            self.store.written.list = Some(key);
        }
        let outbox = to_bytes(&self.outbox.saved());
        if self.store.written.outbox.as_ref() != Some(&outbox) {
            files.push((OUTBOX_FILE, outbox.clone()));
            self.store.written.outbox = Some(outbox);
        }
        let dialogs = to_bytes(&self.dialogs_value());
        if self.store.written.dialogs.as_ref() != Some(&dialogs) {
            files.push((DIALOGS_FILE, dialogs.clone()));
            self.store.written.dialogs = Some(dialogs);
        }
        files
    }

    /// The mirror files to write, and the index among `files` when it
    /// changed (see [`Self::store_files`] for `all`, which came first).
    fn store_mirrors(
        &mut self,
        all: bool,
        files: &mut Vec<(&'static str, Vec<u8>)>,
    ) -> Vec<mirror::Op> {
        let written = self.store.written.mirrors.take();
        let (ops, index) = self.mirror_ops(all, written.as_deref());
        self.store.written.mirrors = written;
        if let Some(index) = index {
            files.push((mirror::INDEX_FILE, index.clone()));
            self.store.written.mirrors = Some(index);
        }
        ops
    }

    /// `list.json`: every host's rows (in their order) with when its list
    /// was last known to be followed (now, for one followed now), and the
    /// last answer of `babysit hosts`: its hosts (`hosts`, as earlier
    /// versions read it) and those it reported offline (`offline_hosts`).
    fn list_bytes(&self, hosts: Option<&[RemoteHost]>) -> Vec<u8> {
        let list = &self.list;
        let mut lists: BTreeMap<&str, (Option<u64>, Vec<&Value>)> = BTreeMap::new();
        for h in list.host_seen.keys() {
            lists.entry(h).or_default();
        }
        for row in &list.sessions {
            lists.entry(&row.host).or_default().1.push(&row.raw);
        }
        for (host, (seen_at, _)) in &mut lists {
            let stored = list.host_seen.get(*host).copied();
            *seen_at = if list.connected_hosts.contains(*host) {
                stored.max(list.seen.at())
            } else {
                stored
            };
        }
        let lists: serde_json::Map<String, Value> = lists
            .into_iter()
            .map(|(h, (seen_at, rows))| (h.to_owned(), json!({"seen_at": seen_at, "rows": rows})))
            .collect();
        let offline: Vec<&str> = hosts
            .into_iter()
            .flatten()
            .filter(|h| h.is_offline())
            .map(|h| h.host.as_str())
            .collect();
        let hosts: Option<Vec<&str>> = hosts.map(|hs| hs.iter().map(|h| h.host.as_str()).collect());
        to_bytes(&json!({ "hosts": hosts, "offline_hosts": offline, "lists": lists }))
    }

    /// `dialogs.json`: the dialogs answered (oldest first) and those left
    /// waiting, by session (sorted, so unchanged dialogs write the same
    /// bytes).
    fn dialogs_value(&self) -> Value {
        let answered: Vec<Value> = self
            .answered
            .iter()
            .map(|(id, response)| json!([id, response]))
            .collect();
        let waiting: BTreeMap<&SessionRef, &Vec<PendingRequest>> = self.waiting.iter().collect();
        let waiting: Vec<Value> = waiting
            .into_iter()
            .map(|(s, dialogs)| {
                let dialogs: Vec<Value> = dialogs.iter().map(dialog_value).collect();
                json!({"host": s.host, "id": s.id, "dialogs": dialogs})
            })
            .collect();
        json!({ "answered": answered, "waiting": waiting })
    }

    /// Writes what changed now (every part when `all`), answering `reply`
    /// once it is written (or failed). A failure tells once; what failed is
    /// written again with the next change.
    pub(super) fn flush_store(&mut self, all: bool, reply: Option<Reply>) {
        let Some(job) = self.store_job(all, false) else {
            if let Some(reply) = reply {
                self.done(reply, Ok(json!({})));
            }
            return;
        };
        self.spawn_task(|weak| async move {
            let r = job.done.await.unwrap_or_else(|_| Err(writer_stopped()));
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            e.store_job_done(&job.mirrors, &r);
            if let Some(reply) = reply {
                e.done(reply, r.map(|()| json!({})).map_err(|f| f.why));
            }
        })
        .detach();
    }

    /// A job sent to the writer is done (`r`), with its mirror files
    /// `mirrors`.
    fn store_job_done(&mut self, mirrors: &[String], r: &Result<(), Failed>) {
        self.mirrors_written(mirrors);
        if let Err(failed) = r {
            self.mirrors_failed(&failed.mirrors);
            self.store_failed(&failed.why);
        }
    }

    /// The engine stops: writes every part (the list with when its hosts
    /// were last followed) and waits until it is written.
    pub(super) fn flush_store_at_exit(&mut self) {
        if let Some(job) = self.store_job(true, false) {
            let _ = futures::executor::block_on(job.done);
        }
    }

    /// Writes what changed and waits until it and every write sent before
    /// it are on disk: before a mirror file is read that writes sent (or
    /// about to be sent) still change.
    pub(super) fn store_barrier(&mut self) {
        if let Some(job) = self.store_job(false, true) {
            let r = futures::executor::block_on(job.done).unwrap_or_else(|_| Err(writer_stopped()));
            self.store_job_done(&job.mirrors, &r);
        }
    }

    /// Sends what changed to the writer thread: `None` when nothing did
    /// (unless `always`: a job that writes nothing still tells when the
    /// writes before it are done).
    fn store_job(&mut self, all: bool, always: bool) -> Option<SentJob> {
        let dir = self.store.dir.clone()?;
        let mut files = self.store_files(all);
        let mirrors = self.store_mirrors(all, &mut files);
        if files.is_empty() && mirrors.is_empty() && !always {
            return None;
        }
        let names = self.mirrors_sent(&mirrors);
        let (done, rx) = oneshot::channel();
        let job = Job {
            dir,
            mirrors,
            files,
            done,
        };
        let writer = self.store.writer.get_or_insert_with(|| {
            let (tx, jobs) = std_mpsc::channel();
            let started = std::thread::Builder::new()
                .name("babysit-app-store".into())
                .spawn(move || writer(jobs));
            if let Err(e) = started {
                eprintln!("babysit-app: cannot start the store's writer: {e}");
            }
            tx
        });
        // Without the thread, `done` is dropped: the write failed.
        let _ = writer.send(job);
        Some(SentJob {
            done: rx,
            mirrors: names,
        })
    }

    /// The store's directory, when one is kept (tests).
    #[cfg(test)]
    pub(super) fn store_dir(&self) -> Option<&Path> {
        self.store.dir.as_deref()
    }

    /// A write failed: told once in this run, and every part is written
    /// again with the next change.
    fn store_failed(&mut self, why: &str) {
        self.store.written = Written::default();
        if !std::mem::replace(&mut self.store.told, true) {
            self.notify(
                NoticeLevel::Warning,
                format!("{why}; the app goes on without keeping its data"),
            );
            self.mark();
        }
    }
}

fn to_bytes(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).expect("serializable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dialog_round_trips_and_bad_ones_are_left_out() {
        let d = PendingRequest {
            id: "q1".into(),
            record: json!({"type": "extension_ui_request", "id": "q1", "method": "confirm"}),
            in_run: true,
            elapsed: 5,
            expires_at: Some(1_000),
        };
        assert_eq!(parse_dialog(&dialog_value(&d)), Some(d.clone()));
        // A pi dialog is written as earlier versions wrote it, and what
        // they wrote is read.
        let old = json!({"record": {"type": "extension_ui_request", "id": "q1",
            "method": "confirm"}, "in_run": true, "elapsed": 5, "expires_at": 1000});
        assert_eq!(dialog_value(&d), old);
        assert_eq!(parse_dialog(&old), Some(d.clone()));
        // A request whose id is not its record's `id` (Claude's
        // `control_request` has `request_id`) keeps it.
        let claude = PendingRequest {
            id: "r1".into(),
            record: json!({"type": "control_request", "request_id": "r1",
                "request": {"subtype": "can_use_tool"}}),
            ..d.clone()
        };
        assert_eq!(dialog_value(&claude)["id"], "r1");
        assert_eq!(parse_dialog(&dialog_value(&claude)), Some(claude));
        let none = PendingRequest {
            expires_at: None,
            ..d
        };
        assert_eq!(parse_dialog(&dialog_value(&none)), Some(none));
        assert_eq!(parse_dialog(&json!({"record": {}, "in_run": true})), None);
        assert_eq!(parse_dialog(&json!("x")), None);
    }

    #[test]
    fn rows_that_cannot_be_read_are_left_out() {
        let stored = parse_list(&json!({
            "hosts": ["ts://a", 3],
            "lists": {
                "ts://a": {"seen_at": 7, "rows": [{"id": "s1", "status": "running"}, {"no": "id"}, 4]},
                "ts://b": "nonsense",
            },
        }));
        assert_eq!(stored.hosts, Some(vec![RemoteHost::new("ts://a")]));
        let (seen, rows) = &stored.lists["ts://a"];
        assert_eq!(*seen, Some(7));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].host, "ts://a");
        assert_eq!(stored.lists["ts://b"], (None, Vec::new()));
    }

    /// The hosts `babysit hosts` last reported offline are offline; a
    /// list of an earlier version, without them, knows none to be.
    #[test]
    fn stored_offline_hosts_are_offline() {
        let stored = parse_list(&json!({
            "hosts": ["ts://a", "ts://b"],
            "offline_hosts": ["ts://b", "ts://gone", 3],
            "lists": {},
        }));
        let offline = RemoteHost {
            host: "ts://b".into(),
            online: Some(false),
        };
        assert_eq!(stored.hosts, Some(vec![RemoteHost::new("ts://a"), offline]));
        let earlier = parse_list(&json!({"hosts": ["ts://a", "ts://b"], "lists": {}}));
        assert_eq!(
            earlier.hosts,
            Some(vec![RemoteHost::new("ts://a"), RemoteHost::new("ts://b")])
        );
    }
}
