//! Connecting to the running app's control socket: who the client is
//! (`--as`), and starting the app (`--launch`).

use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use babysit_app_core::control::protocol::{Call, PROTOCOL};
use babysit_app_core::control::{self, Client};
use serde_json::Value;

use super::{Failure, Global, NO_APP, REFUSED};

/// How long `--launch` waits for a started app to answer.
const LAUNCH_WAIT: Duration = Duration::from_secs(15);

/// How long the app may take to answer `hello` (a hung app must not hang
/// the command with it).
const HELLO_WAIT: Duration = Duration::from_secs(10);

/// The socket: `--socket`, else the app's (`control.sock` in its
/// settings folder).
fn socket_path(conn: &Global) -> PathBuf {
    conn.socket
        .clone()
        .unwrap_or_else(|| crate::definition::config_dir().join(control::SOCKET_NAME))
}

/// Who the client's actions are: `--as`, else `babysit <id>` inside a
/// babysit session, else `cli`.
pub fn actor(conn: &Global) -> String {
    actor_of(
        conn.actor.as_deref(),
        std::env::var("BABYSIT_SESSION_ID").ok().as_deref(),
    )
}

fn actor_of(given: Option<&str>, babysit_session: Option<&str>) -> String {
    if let Some(name) = given {
        return name.to_owned();
    }
    match babysit_session.map(str::trim) {
        Some(id) if !id.is_empty() => format!("babysit {id}"),
        _ => "cli".to_owned(),
    }
}

/// A connection to the running app (started first with `--launch`), that
/// said who it is.
pub fn connect(conn: &Global) -> Result<Client, Failure> {
    let path = socket_path(conn);
    let client = match Client::connect(&path) {
        Ok(c) => c,
        Err(_) if conn.launch => launch(&path)?,
        Err(e) => {
            return Err(Failure::new(
                NO_APP,
                format!(
                    "the app is not running (nothing answers on {}: {e}); start it, or pass --launch",
                    path.display()
                ),
            ));
        }
    };
    hello(client, actor(conn))
}

fn hello(mut client: Client, actor: String) -> Result<Client, Failure> {
    let _ = client.set_read_timeout(Some(HELLO_WAIT));
    match client.call(Call::Hello {
        actor: Some(actor),
        protocol: PROTOCOL,
    }) {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return Err(Failure::new(REFUSED, format!("the app: {e}"))),
        Err(e) => return Err(lost(e)),
    }
    let _ = client.set_read_timeout(None);
    Ok(client)
}

/// The failure of a connection that broke.
pub fn lost(e: io::Error) -> Failure {
    Failure::new(NO_APP, format!("the app did not answer: {e}"))
}

/// Sends `call` and waits for its result: the app's refusal is
/// [`REFUSED`], a broken connection [`NO_APP`].
pub fn request(client: &mut Client, call: Call) -> Result<Value, Failure> {
    match client.call(call) {
        Ok(r) => r.map_err(|e| Failure::new(REFUSED, e)),
        Err(e) => Err(lost(e)),
    }
}

/// [`request`] of a request given as JSON (see [`Client::call_json`]).
pub fn request_json(
    client: &mut Client,
    request: serde_json::Map<String, Value>,
) -> Result<Value, Failure> {
    match client.call_json(request) {
        Ok(r) => r.map_err(|e| Failure::new(REFUSED, e)),
        Err(e) => Err(lost(e)),
    }
}

/// Starts the app and waits until it answers on `path`.
fn launch(path: &std::path::Path) -> Result<Client, Failure> {
    start_app()?;
    let deadline = Instant::now() + LAUNCH_WAIT;
    loop {
        match Client::connect(path) {
            Ok(c) => return Ok(c),
            Err(e) if Instant::now() >= deadline => {
                return Err(Failure::new(
                    NO_APP,
                    format!(
                        "the app started, but nothing answered on {} within {} s: {e}",
                        path.display(),
                        LAUNCH_WAIT.as_secs()
                    ),
                ));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// Opens the app's bundle, the one `babysit-app update` updates.
#[cfg(target_os = "macos")]
fn start_app() -> Result<(), Failure> {
    let cannot = |e: String| Failure::new(NO_APP, format!("cannot start the app: {e}"));
    let bundle = crate::update::app_bundle(None).map_err(|e| cannot(format!("{e:#}")))?;
    let status = std::process::Command::new("open")
        .arg(&bundle)
        .status()
        .map_err(|e| cannot(format!("open {}: {e}", bundle.display())))?;
    if !status.success() {
        return Err(cannot(format!("open {}: {status}", bundle.display())));
    }
    Ok(())
}

/// Starts this executable's window, apart from this process (Linux
/// development builds have no bundle).
#[cfg(not(target_os = "macos"))]
fn start_app() -> Result<(), Failure> {
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;
    let cannot = |e: String| Failure::new(NO_APP, format!("cannot start the app: {e}"));
    let exe = std::env::current_exe().map_err(|e| cannot(e.to_string()))?;
    std::process::Command::new(&exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| cannot(format!("{}: {e}", exe.display())))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_actor_is_given_else_the_babysit_session_else_cli() {
        assert_eq!(actor_of(Some("me"), Some("0151")), "me");
        assert_eq!(actor_of(None, Some("0151")), "babysit 0151");
        assert_eq!(actor_of(None, Some(" ")), "cli");
        assert_eq!(actor_of(None, None), "cli");
    }
}
