//! The control socket's server: binding it (or finding the app that has
//! it), and serving its connections on threads of their own.

use std::io::{self, BufRead as _, BufReader, Write as _};
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::StreamExt as _;
use futures::channel::{mpsc, oneshot};
use serde_json::{Value, json};

use super::protocol::{
    Call, HelloResult, NO_WINDOW, Outcome, PROTOCOL, Request, Response, StateResult, WindowQuery,
};
use super::{APP_VERSION, Client};
use crate::engine::{Action, Actor, EngineHandle, Event, Method};
use crate::ui::DataUses;

/// What [`bind_or_connect`] found.
pub enum Bound {
    /// The socket is this process's: serve it ([`Listener::serve`]).
    Listening(Listener),
    /// Another app answers on it.
    Running(Client),
}

/// Binds the socket at `path`, unless an app answers on it already: its
/// folder is made 0700, a socket left by an app that ended is removed, and
/// the new one is 0600.
pub fn bind_or_connect(path: &Path) -> io::Result<Bound> {
    match UnixStream::connect(path) {
        Ok(stream) => return Ok(Bound::Running(Client::new(stream)?)),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) => {}
        Err(e) => return Err(e),
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    match std::fs::symlink_metadata(path) {
        // No one answers on it: left by an app that ended.
        Ok(m) if m.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} is not a socket", path.display()),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(Bound::Listening(Listener {
        listener,
        path: path.to_owned(),
        // SAFETY: `geteuid` cannot fail.
        uid: unsafe { libc::geteuid() },
    }))
}

/// What the server needs of the app beyond its engine.
pub struct Hooks {
    /// Brings the app's window forward ([`Call::Activate`]).
    pub activate: Box<dyn Fn() + Send + Sync>,
    /// Asks the window ([`Call::View`], [`Call::Screenshot`]): it answers
    /// on its own thread through the sender (dropping it unanswered is
    /// [`NO_WINDOW`]). `None`: there is no window.
    pub window: Option<Box<dyn Fn(WindowQuery, WindowReply) + Send + Sync>>,
}

/// Where the window sends its answer to a [`WindowQuery`].
pub type WindowReply = std::sync::mpsc::Sender<Result<Value, String>>;

/// How long a request waits for the window's answer (a window that hangs
/// must not hang its clients with it).
const WINDOW_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

impl Hooks {
    /// Nothing to bring forward, no window (tests).
    pub fn none() -> Self {
        Self {
            activate: Box::new(|| {}),
            window: None,
        }
    }

    /// The window's answer to `query`.
    fn ask_window(&self, query: WindowQuery) -> Result<Value, String> {
        let Some(ask) = &self.window else {
            return Err(NO_WINDOW.to_owned());
        };
        let (tx, rx) = std::sync::mpsc::channel();
        ask(query, tx);
        match rx.recv_timeout(WINDOW_WAIT) {
            Ok(answer) => answer,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(NO_WINDOW.to_owned()),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                Err(format!("the window did not answer in {WINDOW_WAIT:?}"))
            }
        }
    }
}

/// The bound socket, not served yet.
pub struct Listener {
    listener: UnixListener,
    path: PathBuf,
    /// The only uid whose processes may connect (this process's).
    uid: u32,
}

impl Listener {
    /// Where the socket is.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Takes connections of processes of `uid` only (tests: another uid
    /// than this process's refuses every connection).
    #[doc(hidden)]
    pub fn only_uid(mut self, uid: u32) -> Self {
        self.uid = uid;
        self
    }

    /// Serves the socket on its own thread: each connection, on a thread
    /// of its own, is a client of `engine`'s of its own
    /// ([`EngineHandle::client`]).
    pub fn serve(self, engine: EngineHandle, hooks: Hooks) {
        let hooks = Arc::new(hooks);
        std::thread::Builder::new()
            .name("babysit-app-control".into())
            .spawn(move || {
                for stream in self.listener.incoming() {
                    let stream = match stream {
                        Ok(s) => s,
                        Err(e) => {
                            eprintln!("babysit-app: control socket: {e}");
                            continue;
                        }
                    };
                    match peer_uid(&stream) {
                        Ok(uid) if uid == self.uid => {}
                        Ok(uid) => {
                            eprintln!("babysit-app: control socket: refused uid {uid}");
                            continue;
                        }
                        Err(e) => {
                            eprintln!("babysit-app: control socket: peer unknown: {e}");
                            continue;
                        }
                    }
                    let engine = engine.client();
                    let hooks = hooks.clone();
                    let spawned = std::thread::Builder::new()
                        .name("babysit-app-control-client".into())
                        .spawn(move || {
                            if let Err(e) =
                                Connection::new(stream, engine, hooks).and_then(Connection::serve)
                            {
                                eprintln!("babysit-app: control connection: {e}");
                            }
                        });
                    if let Err(e) = spawned {
                        eprintln!("babysit-app: control socket: {e}");
                    }
                }
            })
            .expect("spawning the control socket's thread");
    }
}

/// The uid of the process at the other end of `stream`.
#[cfg(not(target_os = "linux"))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd as _;
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: a connected socket, and pointers to two locals.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

/// The uid of the process at the other end of `stream`.
#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd as _;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a connected socket, and a `ucred` with its length.
    let r = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

/// One connection: its requests in order, each answered before the next
/// is read.
struct Connection {
    reader: BufReader<UnixStream>,
    writer: Arc<Mutex<UnixStream>>,
    engine: EngineHandle,
    hooks: Arc<Hooks>,
    /// Who its actions are (see [`Call::Hello`]).
    actor: Actor,
}

impl Connection {
    fn new(stream: UnixStream, engine: EngineHandle, hooks: Arc<Hooks>) -> io::Result<Self> {
        Ok(Self {
            reader: BufReader::new(stream.try_clone()?),
            writer: Arc::new(Mutex::new(stream)),
            engine,
            hooks,
            actor: Actor::Agent("cli".to_owned()),
        })
    }

    fn serve(mut self) -> io::Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            if self.reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            if line.trim().is_empty() {
                continue;
            }
            let request = match parse(&line) {
                Ok(r) => r,
                Err(response) => {
                    write_line(&self.writer, &response)?;
                    continue;
                }
            };
            let id = request.id;
            if let Call::Subscribe { uses, session } = request.call {
                if let Some(uses) = uses {
                    self.engine.set_uses(uses);
                }
                // A session named is connected first (or the request fails).
                if let Some(s) = &session
                    && let Err(e) = futures::executor::block_on(self.engine.call_as(
                        self.actor.clone(),
                        Method::State {
                            uses: Some(DataUses::NONE),
                            min_rev: None,
                            session: Some(s.clone()),
                        },
                    ))
                {
                    let response = Response {
                        id: Some(id),
                        outcome: Outcome::Error(e),
                    };
                    write_line(&self.writer, &response)?;
                    continue;
                }
                let events = self.engine.subscribe_to(session);
                let response = Response {
                    id: Some(id),
                    outcome: Outcome::Result(json!({})),
                };
                write_line(&self.writer, &response)?;
                return self.subscribed(events);
            }
            let outcome = self.answer(request.call).into();
            write_line(
                &self.writer,
                &Response {
                    id: Some(id),
                    outcome,
                },
            )?;
        }
    }

    fn answer(&mut self, call: Call) -> Result<Value, String> {
        use futures::executor::block_on as block;
        match call {
            Call::Hello { actor, protocol } => {
                if protocol != PROTOCOL {
                    return Err(format!(
                        "protocol {protocol} is not supported (this app speaks {PROTOCOL})"
                    ));
                }
                if let Some(actor) = actor {
                    let actor = actor.trim();
                    if actor.is_empty() {
                        return Err("the actor's name is empty".to_owned());
                    }
                    self.actor = Actor::Agent(actor.to_owned());
                }
                Ok(serde_json::to_value(HelloResult {
                    app_version: APP_VERSION.to_owned(),
                    protocol: PROTOCOL,
                })
                .expect("a hello result"))
            }
            Call::Action { action } => block(
                self.engine
                    .call_as(self.actor.clone(), Method::Action(action)),
            ),
            Call::State {
                path,
                min_rev,
                session,
            } => {
                // A bad path fails before waiting for anything.
                if let Some(path) = &path {
                    super::select(&Value::Null, path)?;
                }
                let state = block(self.engine.call_as(
                    self.actor.clone(),
                    Method::State {
                        uses: None,
                        min_rev,
                        session,
                    },
                ))?;
                let rev = state["rev"].as_u64().unwrap_or_default();
                let value = match path {
                    Some(path) => super::select(&state["value"], &path)?,
                    None => state["value"].clone(),
                };
                Ok(serde_json::to_value(StateResult { rev, value }).expect("a state result"))
            }
            Call::Schema { which } => Ok(super::schema(which)),
            Call::View { node, all } => self.hooks.ask_window(WindowQuery::View { node, all }),
            Call::Screenshot { node, scale } => {
                if scale.is_some_and(|s| !(s.is_finite() && s > 0. && s <= 8.)) {
                    return Err("scale: a number of pixels per point, above 0 and up to 8".into());
                }
                self.hooks
                    .ask_window(WindowQuery::Screenshot { node, scale })
            }
            Call::Subscribe { .. } => unreachable!("served by `serve`"),
            Call::Activate { session } => {
                // The human's: the app was started again.
                let result = match session {
                    Some(s) => block(self.engine.action(Action::OpenLink {
                        host: s.host,
                        id: s.id,
                        from: None,
                    })),
                    None => Ok(json!({})),
                };
                (self.hooks.activate)();
                result
            }
        }
    }

    /// Sends the subscription's events until the client goes away (or
    /// the engine stops). A request on the connection now is refused.
    fn subscribed(self, mut events: mpsc::UnboundedReceiver<Event>) -> io::Result<()> {
        let (gone_tx, mut gone) = oneshot::channel::<()>();
        let writer = self.writer.clone();
        let mut reader = self.reader;
        std::thread::Builder::new()
            .name("babysit-app-control-subscribed".into())
            .spawn(move || {
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if line.trim().is_empty() => {}
                        Ok(_) => {
                            let id = match parse(&line) {
                                Ok(r) => Some(r.id),
                                Err(r) => r.id,
                            };
                            let refused = Response {
                                id,
                                outcome: Outcome::Error(
                                    "this connection is subscribed: send requests on another one"
                                        .to_owned(),
                                ),
                            };
                            if write_line(&writer, &refused).is_err() {
                                break;
                            }
                        }
                    }
                }
                drop(gone_tx);
            })?;
        loop {
            let next =
                futures::executor::block_on(futures::future::select(events.next(), &mut gone));
            match next {
                futures::future::Either::Left((Some(event), _)) => {
                    if write_line(&self.writer, &event).is_err() {
                        break;
                    }
                }
                // The engine stopped, or the client went away.
                _ => break,
            }
        }
        let stream = self.writer.lock().expect("the writer");
        let _ = stream.shutdown(std::net::Shutdown::Both);
        Ok(())
    }
}

/// A request line, or the response that says why it is none.
fn parse(line: &str) -> Result<Request, Response> {
    serde_json::from_str::<Request>(line).map_err(|e| {
        // The id, when the line has one.
        let id = serde_json::from_str::<Value>(line)
            .ok()
            .and_then(|v| v.get("id").and_then(Value::as_u64));
        Response {
            id,
            outcome: Outcome::Error(format!("not a request: {e}")),
        }
    })
}

/// Writes `value` as one line.
fn write_line(writer: &Mutex<UnixStream>, value: &impl serde::Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(value).map_err(io::Error::other)?;
    line.push(b'\n');
    let mut stream = writer.lock().expect("the writer");
    stream.write_all(&line)?;
    stream.flush()
}
