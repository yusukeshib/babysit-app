//! How a session is recognised as pi's (`pi --mode rpc`), and who may
//! write to it: the pi predicates over the shared command line parsing of
//! [`crate::agent::detect`].

use crate::agent::Access;
use crate::agent::detect::{runs_directly, runs_program};
use crate::transport::SessionInfo;

/// babysit namespace of the pi RPC sessions the app starts (and controls).
pub const NAMESPACE: &str = "pi-rpc";

/// The command a new session runs.
pub fn pi_command() -> Vec<String> {
    vec!["pi".into(), "--mode".into(), "rpc".into()]
}

/// Whether a command line runs `pi --mode rpc`, however it is wrapped
/// (see [`runs_program`]):
///
/// - an argument whose base name is `pi`, followed later by `--mode rpc`
///   (two arguments) or `--mode=rpc` (e.g. `pi --mode rpc`, or a wrapper
///   such as `sh -c '…exec "$0" "$@"' pi --mode rpc …`), or
/// - a shell's `-c` script with a simple command that runs `pi` with
///   `--mode rpc` (e.g. `sh -c 'cd x && exec pi --mode rpc'` or `if …;
///   then pi --mode rpc; fi`).
///
/// A script that only passes `pi --mode rpc` to another program (e.g.
/// `babysit run -- pi --mode rpc`) does not run pi itself, so it is not a
/// pi RPC session.
pub fn is_pi_rpc_command(cmd: &[String]) -> bool {
    runs_program(cmd, is_pi, has_rpc_mode)
}

/// A `pi` executable, by base name.
fn is_pi(word: &str) -> bool {
    word.rsplit('/').next() == Some("pi")
}

/// `--mode rpc` (two words) or `--mode=rpc` in `words`.
fn has_rpc_mode(words: &[&str]) -> bool {
    words.contains(&"--mode=rpc") || words.windows(2).any(|w| w[0] == "--mode" && w[1] == "rpc")
}

/// A row's access when it runs pi in RPC mode (`None` otherwise): the app
/// controls it only in the `pi-rpc` namespace with pi itself as the
/// program (`pi --mode rpc`, as the app starts it, [`pi_command`]), so it
/// never writes RPC commands to something else that runs in that
/// namespace, nor to a wrapper whose stdin is not pi's (`xargs pi …`, a
/// pipeline in a shell script). Any other pi in RPC mode is read-only:
/// its stdin belongs to whoever started it.
pub fn detect(row: &SessionInfo) -> Option<Access> {
    if !is_pi_rpc_command(&row.cmd) {
        return None;
    }
    let direct = runs_directly(&row.cmd, is_pi, has_rpc_mode);
    Some(if row.namespace.as_deref() == Some(NAMESPACE) && direct {
        Access::Control
    } else {
        Access::ReadOnly
    })
}
