//! What a handler waits for: commands, HTTP requests, files and pauses. A
//! handler is a coroutine; it stops at each, and goes on with the result.

use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mlua::{Lua, Table, Value as LuaValue};

/// How long a command or a request may take when the plugin does not say.
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Exec {
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        env: Vec<(String, String)>,
        stdin: Vec<u8>,
        timeout: Duration,
    },
    Fetch {
        url: String,
        method: String,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
        timeout: Duration,
    },
    Read(PathBuf),
    Write {
        path: PathBuf,
        data: Vec<u8>,
        append: bool,
    },
    List(PathBuf),
    Remove(PathBuf),
    Sleep(Duration),
}

/// What a [`Request`] gave.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Done,
    Exec {
        /// `None`: a signal ended it.
        code: Option<i32>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    Fetch {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// `None`: there is no such file.
    File(Option<Vec<u8>>),
    /// Names, and whether each is a folder.
    List(Vec<(String, bool)>),
}

/// `~` and `~/x` in the user's home.
fn path(s: &str) -> PathBuf {
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    match s.strip_prefix('~') {
        Some("") => home().unwrap_or_else(|| s.into()),
        Some(rest) if rest.starts_with('/') => {
            home().map_or_else(|| s.into(), |h| h.join(&rest[1..]))
        }
        _ => s.into(),
    }
}

fn seconds(t: &Table) -> mlua::Result<Duration> {
    match t.get::<Option<f64>>("timeout")? {
        Some(s) => duration(s),
        None => Ok(TIMEOUT),
    }
}

pub(super) fn duration(s: f64) -> mlua::Result<Duration> {
    Duration::try_from_secs_f64(s)
        .map_err(|_| mlua::Error::runtime(format!("{s} is not a time in seconds")))
}

fn pairs(t: &Table, key: &str) -> mlua::Result<Vec<(String, String)>> {
    match t.get::<Option<Table>>(key)? {
        Some(t) => t.pairs().collect(),
        None => Ok(Vec::new()),
    }
}

fn bytes(t: &Table, key: &str) -> mlua::Result<Option<Vec<u8>>> {
    Ok(t.get::<Option<mlua::LuaString>>(key)?
        .map(|s| s.as_bytes().to_vec()))
}

impl Request {
    /// From what `plugins.luau` passes to `host.ask`.
    pub(super) fn parse(kind: &str, t: &Table) -> mlua::Result<Self> {
        let file = || t.get::<String>("path").map(|p| path(&p));
        Ok(match kind {
            "exec" => {
                let argv: Vec<String> = t.get("argv")?;
                if argv.is_empty() {
                    return Err(mlua::Error::runtime("app.exec needs a command"));
                }
                Self::Exec {
                    argv,
                    cwd: t.get::<Option<String>>("cwd")?.map(|p| path(&p)),
                    env: pairs(t, "env")?,
                    stdin: bytes(t, "stdin")?.unwrap_or_default(),
                    timeout: seconds(t)?,
                }
            }
            "fetch" => {
                let url: String = t.get("url")?;
                if !url.starts_with("https://") && !url.starts_with("http://") {
                    return Err(mlua::Error::runtime(format!(
                        "app.fetch: `{url}` is not an http(s) URL"
                    )));
                }
                let body = bytes(t, "body")?;
                let method = t.get::<Option<String>>("method")?;
                Self::Fetch {
                    url,
                    method: method
                        .unwrap_or_else(|| if body.is_some() { "POST" } else { "GET" }.into()),
                    headers: pairs(t, "headers")?,
                    body,
                    timeout: seconds(t)?,
                }
            }
            "read" => Self::Read(file()?),
            "write" => Self::Write {
                path: file()?,
                data: bytes(t, "data")?.unwrap_or_default(),
                append: t.get::<Option<bool>>("append")?.unwrap_or_default(),
            },
            "list" => Self::List(file()?),
            "remove" => Self::Remove(file()?),
            "sleep" => Self::Sleep(duration(t.get("seconds")?)?),
            _ => return Err(mlua::Error::runtime(format!("nothing called {kind}"))),
        })
    }

    /// Does it, on a thread that may block.
    pub fn run(self) -> Result<Reply, String> {
        let at = |p: &PathBuf, e: std::io::Error| format!("{}: {e}", p.display());
        match self {
            // The system refuses; say so instead of its error.
            Self::Exec { .. } if cfg!(target_os = "ios") => {
                Err("app.exec does not work on iOS: an app cannot start programs there".into())
            }
            Self::Exec {
                argv,
                cwd,
                env,
                stdin,
                timeout,
            } => {
                let mut c = Command::new(&argv[0]);
                c.args(&argv[1..]).envs(env);
                if let Some(dir) = cwd {
                    c.current_dir(dir);
                }
                let (code, stdout, stderr) =
                    output(c, stdin, timeout).map_err(|e| format!("{}: {e}", argv[0]))?;
                Ok(Reply::Exec {
                    code,
                    stdout,
                    stderr,
                })
            }
            Self::Fetch {
                url,
                method,
                headers,
                body,
                timeout,
            } => fetch(&url, &method, &headers, body, timeout),
            Self::Read(p) => match std::fs::read(&p) {
                Ok(b) => Ok(Reply::File(Some(b))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Reply::File(None)),
                Err(e) => Err(at(&p, e)),
            },
            Self::Write { path, data, append } => {
                let write = || {
                    if let Some(dir) = path.parent() {
                        std::fs::create_dir_all(dir)?;
                    }
                    if append {
                        let mut f = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(&path)?;
                        f.write_all(&data)
                    } else {
                        std::fs::write(&path, &data)
                    }
                };
                write().map(|()| Reply::Done).map_err(|e| at(&path, e))
            }
            Self::List(p) => {
                let mut out = Vec::new();
                for e in std::fs::read_dir(&p).map_err(|e| at(&p, e))? {
                    let e = e.map_err(|e| at(&p, e))?;
                    out.push((
                        e.file_name().to_string_lossy().into_owned(),
                        e.path().is_dir(),
                    ));
                }
                out.sort();
                Ok(Reply::List(out))
            }
            Self::Remove(p) => {
                let gone = match std::fs::symlink_metadata(&p) {
                    Ok(m) if m.is_dir() => std::fs::remove_dir(&p),
                    _ => std::fs::remove_file(&p),
                };
                match gone {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(at(&p, e)),
                    _ => Ok(Reply::Done),
                }
            }
            Self::Sleep(t) => {
                std::thread::sleep(t);
                Ok(Reply::Done)
            }
        }
    }
}

type Output = (Option<i32>, Vec<u8>, Vec<u8>);

/// The exit code, stdout and stderr of `c`; killed after `timeout`.
fn output(mut c: Command, stdin: Vec<u8>, timeout: Duration) -> Result<Output, String> {
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut to = child.stdin.take().expect("piped");
    // It may exit without reading it all.
    std::thread::spawn(move || drop(to.write_all(&stdin)));
    // What a process it left behind holds open is not waited for.
    let (send, done) = std::sync::mpsc::channel();
    let read = |mut from: Box<dyn std::io::Read + Send>, which: usize| {
        let send = send.clone();
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = from.read_to_end(&mut out);
            let _ = send.send((which, out));
        });
    };
    read(Box::new(child.stdout.take().expect("piped")), 0);
    read(Box::new(child.stderr.take().expect("piped")), 1);
    let until = Instant::now() + timeout;
    let mut parts = [Vec::new(), Vec::new()];
    for _ in 0..2 {
        match done.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok((which, out)) => parts[which] = out,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("took longer than {} s", timeout.as_secs_f64()));
            }
        }
    }
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        if Instant::now() > until {
            let _ = child.kill();
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let [stdout, stderr] = parts;
    Ok((status.code(), stdout, stderr))
}

#[cfg(target_os = "ios")]
use super::fetch_apple::fetch;

/// Through curl, which is part of macOS and uses the system's certificates
/// (the app has no HTTP client there).
#[cfg(not(target_os = "ios"))]
fn fetch(
    url: &str,
    method: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<Reply, String> {
    let mut c = Command::new("curl");
    c.args([
        "-sS",
        "-L",
        "--compressed",
        "-D",
        "/dev/stderr",
        "--max-time",
    ])
    .arg(timeout.as_secs_f64().to_string());
    match method {
        "HEAD" => drop(c.arg("--head")),
        m => drop(c.args(["-X", m])),
    }
    for (k, v) in headers {
        c.arg("-H").arg(format!("{k}: {v}"));
    }
    if body.is_some() {
        c.args(["--data-binary", "@-"]);
    }
    c.arg("--").arg(url);
    let (code, body, err) = output(
        c,
        body.unwrap_or_default(),
        timeout + Duration::from_secs(5),
    )?;
    let err = String::from_utf8_lossy(&err).into_owned();
    if code != Some(0) {
        let why = err.lines().rev().find(|l| l.starts_with("curl:"));
        return Err(why.unwrap_or("curl failed").to_owned());
    }
    // One block of headers per redirect: the last one counts.
    let blocks: Vec<&str> = err
        .split("\r\n\r\n")
        .filter(|b| b.starts_with("HTTP/"))
        .collect();
    let mut lines = blocks.last().copied().unwrap_or_default().lines();
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1)?.parse().ok())
        .ok_or("no answer")?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    Ok(Reply::Fetch {
        status,
        headers,
        body,
    })
}

impl Reply {
    pub(super) fn into_lua(self, lua: &Lua) -> mlua::Result<LuaValue> {
        let t = lua.create_table()?;
        match self {
            Self::Done => return Ok(LuaValue::Nil),
            Self::File(None) => return Ok(LuaValue::Nil),
            Self::File(Some(b)) => return Ok(LuaValue::String(lua.create_string(b)?)),
            Self::Exec {
                code,
                stdout,
                stderr,
            } => {
                t.set("ok", code == Some(0))?;
                t.set("code", code)?;
                t.set("stdout", lua.create_string(stdout)?)?;
                t.set("stderr", lua.create_string(stderr)?)?;
            }
            Self::Fetch {
                status,
                headers,
                body,
            } => {
                t.set("ok", (200..300).contains(&status))?;
                t.set("status", status)?;
                t.set("headers", lua.create_table_from(headers)?)?;
                t.set("body", lua.create_string(body)?)?;
            }
            Self::List(names) => {
                for (name, folder) in names {
                    let e = lua.create_table()?;
                    e.set("name", name)?;
                    e.set("folder", folder)?;
                    t.raw_push(e)?;
                }
            }
        }
        Ok(LuaValue::Table(t))
    }
}
