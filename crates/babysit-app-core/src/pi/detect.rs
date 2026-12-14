//! How a session is recognised as pi's (`pi --mode rpc`), and who may
//! write to it: the pi predicates over the shared command line parsing of
//! [`crate::agent::detect`].

use crate::agent::Access;
use crate::agent::detect::{runs_directly, runs_program};
use crate::transport::SessionInfo;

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

/// A row's access when it runs pi in RPC mode (`None` otherwise). The app
/// controls a top-level agent: pi itself as the program (`pi --mode rpc`,
/// as the app starts it, [`pi_command`]), so it never writes RPC commands
/// to a wrapper whose stdin is not pi's (`xargs pi …`, a pipeline in a
/// shell script), and no `parent` (it was not started from another babysit
/// session, so it is the user's). Any other pi in RPC mode is read-only:
/// a child's stdin belongs to the session that started it (e.g. a
/// pi-babysit subagent), a wrapper's to whoever started that. babysit's
/// namespace does not matter.
///
/// A pi that does not run under babysit has no `BABYSIT_SESSION_ID`, so
/// what it starts has no parent: such a `pi --mode rpc` counts as
/// top-level here.
pub fn detect(row: &SessionInfo) -> Option<Access> {
    if !is_pi_rpc_command(&row.cmd) {
        return None;
    }
    let direct = runs_directly(&row.cmd, is_pi, has_rpc_mode);
    Some(if direct && row.parent.is_none() {
        Access::Control
    } else {
        Access::ReadOnly
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn access(row: Value) -> Option<Access> {
        detect(&SessionInfo::from_value(row).unwrap())
    }

    const PI: [&str; 3] = ["pi", "--mode", "rpc"];

    /// `pi --mode rpc` run directly without a parent is controlled, in any
    /// namespace (the app's old `pi-rpc` one too) or none.
    #[test]
    fn a_top_level_pi_is_controlled() {
        for row in [
            json!({"id": "s", "cmd": PI}),
            json!({"id": "s", "cmd": PI, "parent": null}),
            json!({"id": "s", "cmd": PI, "parent": ""}),
            json!({"id": "s", "cmd": PI, "namespace": "pi-rpc"}),
            json!({"id": "s", "cmd": PI, "namespace": "pi/0001"}),
            json!({"id": "s", "cmd": PI, "namespace": "default", "parent": null}),
            json!({"id": "s", "cmd": ["/opt/bin/pi", "--mode=rpc", "--model", "m"]}),
        ] {
            assert_eq!(access(row.clone()), Some(Access::Control), "{row}");
        }
    }

    /// A child (a parent on any host, in any namespace, the app's old
    /// `pi-rpc` one too) is only read, and so is pi behind a wrapper or a
    /// shell, parent or not.
    #[test]
    fn a_child_or_a_wrapped_pi_is_read_only() {
        let wrap = "stty -icanon -echo 2>/dev/null; exec \"$0\" \"$@\"";
        for row in [
            json!({"id": "s", "cmd": PI, "parent": "lead"}),
            json!({"id": "s", "cmd": PI, "parent": "lead", "namespace": "pi-rpc"}),
            json!({"id": "s", "cmd": PI, "parent": "lead", "host": "ts://h"}),
            json!({"id": "s", "cmd": ["sh", "-c", wrap, "pi", "--mode", "rpc"]}),
            json!({"id": "s", "cmd": ["sh", "-c", "exec pi --mode rpc"], "namespace": "pi-rpc"}),
            json!({"id": "s", "cmd": ["env", "pi", "--mode", "rpc"], "parent": "lead"}),
        ] {
            assert_eq!(access(row.clone()), Some(Access::ReadOnly), "{row}");
        }
    }

    /// No pi RPC command line, no pi session, parent or not.
    #[test]
    fn other_commands_are_not_pi() {
        for row in [
            json!({"id": "s", "cmd": ["sleep", "1"], "namespace": "pi-rpc"}),
            json!({"id": "s", "cmd": ["pi", "--mode", "json"]}),
            json!({"id": "s", "cmd": ["pi"], "parent": "lead"}),
        ] {
            assert_eq!(access(row.clone()), None, "{row}");
        }
    }
}
