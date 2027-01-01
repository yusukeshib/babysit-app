//! What a handler waits for: commands, HTTP requests, files and pauses. A
//! handler is a coroutine; it stops at each, and goes on with the result.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mlua::{Lua, Table, Value as LuaValue};
use serde::{Deserialize, Serialize};

use super::snapshot::{REMOTE_PATH, Snapshot};
use crate::transport::{SharedTransport, Transport as _};

/// How long a command or a request may take when the plugin does not say.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Bytes as base64, for JSON.
mod base64 {
    use ::base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde::{Deserialize as _, Deserializer, Serializer, de::Error as _};

    pub fn serialize<S: Serializer>(b: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(b))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(d)?;
        STANDARD.decode(text).map_err(D::Error::custom)
    }
}

/// [`base64`] of bytes that may not be there.
mod base64_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Bytes(#[serde(with = "super::base64")] Vec<u8>);

    pub fn serialize<S: Serializer>(b: &Option<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        b.clone().map(Bytes).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
        Ok(Option::<Bytes>::deserialize(d)?.map(|b| b.0))
    }
}

/// Paths are as the plugin wrote them: `~` is the home of where it runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Request {
    Exec {
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        env: Vec<(String, String)>,
        #[serde(with = "base64")]
        stdin: Vec<u8>,
        timeout: Duration,
    },
    Fetch {
        url: String,
        method: String,
        headers: Vec<(String, String)>,
        #[serde(with = "base64_option")]
        body: Option<Vec<u8>>,
        timeout: Duration,
    },
    Read(PathBuf),
    Write {
        path: PathBuf,
        #[serde(with = "base64")]
        data: Vec<u8>,
        append: bool,
    },
    List(PathBuf),
    Remove(PathBuf),
    Sleep(Duration),
}

/// What a [`Request`] gave.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    Done,
    Exec {
        /// `None`: a signal ended it.
        code: Option<i32>,
        #[serde(with = "base64")]
        stdout: Vec<u8>,
        #[serde(with = "base64")]
        stderr: Vec<u8>,
    },
    Fetch {
        status: u16,
        headers: Vec<(String, String)>,
        #[serde(with = "base64")]
        body: Vec<u8>,
    },
    /// `None`: there is no such file.
    File(#[serde(with = "base64_option")] Option<Vec<u8>>),
    /// Names, and whether each is a folder.
    List(Vec<(String, bool)>),
}

/// `~` and `~/x` in the user's home.
fn local(p: PathBuf) -> PathBuf {
    let Some(s) = p.to_str() else { return p };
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
        let file = || t.get::<String>("path").map(PathBuf::from);
        Ok(match kind {
            "exec" => {
                let argv: Vec<String> = t.get("argv")?;
                if argv.is_empty() {
                    return Err(mlua::Error::runtime("app.exec needs a command"));
                }
                Self::Exec {
                    argv,
                    cwd: t.get::<Option<String>>("cwd")?.map(PathBuf::from),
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
                    c.current_dir(local(dir));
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
            Self::Read(p) => {
                let p = local(p);
                match std::fs::read(&p) {
                    Ok(b) => Ok(Reply::File(Some(b))),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Reply::File(None)),
                    Err(e) => Err(at(&p, e)),
                }
            }
            Self::Write { path, data, append } => {
                let path = local(path);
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
                let p = local(p);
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
                let p = local(p);
                match std::fs::remove_file(&p) {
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

impl Request {
    /// The longest it takes.
    fn limit(&self) -> Duration {
        match self {
            Self::Exec { timeout, .. } | Self::Fetch { timeout, .. } => *timeout,
            _ => TIMEOUT,
        }
    }

    /// Does it on `host`, through the Babysit.app there whose plugins run
    /// here: a phone starts no programs, and a plugin's files are that
    /// Mac's. Asked once: what fails on the way may have been done.
    pub async fn run_on(self, transport: SharedTransport, host: String) -> Result<Reply, String> {
        // Each host's app, as its snapshot said last.
        static APPS: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
        let known = APPS.lock().expect("apps").get(&host).cloned();
        let app = match known {
            Some(app) => app,
            None => {
                let text = transport
                    .host_file(&host, REMOTE_PATH)
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                let app = Snapshot::parse(&text)?
                    .app
                    .ok_or_else(|| format!("{REMOTE_PATH} on {host} names no app"))?;
                let mut apps = APPS.lock().expect("apps");
                apps.insert(host.clone(), app.clone());
                app
            }
        };
        let stdin = serde_json::to_vec(&self).map_err(|e| e.to_string())?;
        let command = [app, "plugin-request".to_owned()];
        // The command there ends by itself when its time is up.
        let limit = self.limit() + Duration::from_secs(10);
        let said = match transport.host_run(&host, &command, stdin, limit).await {
            Ok(out) => read_reply(&out),
            Err(e) => Err(format!("{e:#}")),
        };
        match said {
            Ok(reply) => reply,
            Err(e) => {
                // The app may be elsewhere now.
                APPS.lock().expect("apps").remove(&host);
                Err(format!("{host}: {e}"))
            }
        }
    }
}

/// `babysit-app plugin-request`: does the request in `text` and returns the
/// line for [`Request::run_on`].
pub fn serve(text: &[u8]) -> String {
    let done = serde_json::from_slice::<Request>(text)
        .map_err(|e| e.to_string())
        .and_then(Request::run);
    serde_json::to_string(&done).expect("a reply serializes")
}

/// The reply is the last line: what the program's start says goes before.
fn read_reply(out: &[u8]) -> Result<Result<Reply, String>, String> {
    let line = out
        .split(|b| *b == b'\n')
        .map(<[u8]>::trim_ascii)
        .rfind(|l| !l.is_empty())
        .unwrap_or_default();
    serde_json::from_slice(line)
        .map_err(|e| format!("not a reply ({e}): {}", String::from_utf8_lossy(line)))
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

/// Through curl, which is part of macOS and uses the system's certificates
/// (the app has no HTTP client there).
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A request and its reply arrive whole, any bytes in them too.
    #[test]
    fn a_request_is_done_from_its_json() {
        let ask = |r: &Request| {
            let line = serve(&serde_json::to_vec(r).unwrap());
            read_reply(format!("dyld: a warning\n{line}\n").as_bytes()).unwrap()
        };
        let script = r"cat; printf '\377' >&2; exit 3";
        let exec = Request::Exec {
            argv: ["/bin/sh", "-c", script].map(String::from).to_vec(),
            cwd: Some("~".into()),
            env: Vec::new(),
            stdin: vec![0, 0xfe, b'\n'],
            timeout: TIMEOUT,
        };
        let done = Reply::Exec {
            code: Some(3),
            stdout: vec![0, 0xfe, b'\n'],
            stderr: vec![0xff],
        };
        assert_eq!(ask(&exec), Ok(done));
        let none = Request::Read("~/no/such/file".into());
        assert_eq!(ask(&none), Ok(Reply::File(None)));
        assert!(ask(&Request::List("/no/such/folder".into())).is_err());
        assert!(read_reply(b"zsh: no such file\n").is_err());
        assert!(read_reply(b"").is_err());
    }
}
