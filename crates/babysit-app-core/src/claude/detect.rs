//! How a session is recognised as Claude Code's in stream-json mode
//! (`claude -p --output-format stream-json`), and who may write to it:
//! the Claude predicates over the shared command line parsing of
//! [`crate::agent::detect`].

use crate::agent::Access;
use crate::agent::detect::{runs_directly, runs_program};
use crate::transport::SessionInfo;

/// The command New Session runs for Claude Code: stream-json input and
/// output (`--verbose`, which `-p` needs for stream-json output), the
/// app's prompts replayed so the transcript shows them
/// (`--replay-user-messages`), every tool allowed without a prompt
/// (`--permission-mode bypassPermissions`: the app answers no permission
/// prompt, and babysit's Claude plugin starts its agents so too), no
/// direct Bash (`--disallowedTools Bash`: shell commands go through
/// babysit's `babysit_run`, as pi's babysit extension makes them), run
/// directly, so [`detect`] gives the app control of it.
pub fn claude_command() -> Vec<String> {
    [
        "claude",
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--replay-user-messages",
        "--permission-mode",
        "bypassPermissions",
        "--disallowedTools",
        "Bash",
    ]
    .map(String::from)
    .to_vec()
}

/// Whether a command line runs `claude` with `--output-format
/// stream-json`, however it is wrapped (see [`runs_program`]): directly,
/// as the arguments of a wrapper, or as a command of a shell's `-c`
/// script.
pub fn is_claude_stream_json(cmd: &[String]) -> bool {
    runs_program(cmd, is_claude, writes_stream_json)
}

/// A `claude` executable, by base name.
fn is_claude(word: &str) -> bool {
    word.rsplit('/').next() == Some("claude")
}

/// `--output-format stream-json` (two words or `--output-format=stream-json`).
fn writes_stream_json(words: &[&str]) -> bool {
    has_option(words, "--output-format", "stream-json")
}

/// `--input-format stream-json` (two words or `--input-format=stream-json`).
fn reads_stream_json(words: &[&str]) -> bool {
    has_option(words, "--input-format", "stream-json")
}

/// Option `name` with `value` in `words`: as two words, or as one
/// `name=value`.
fn has_option(words: &[&str], name: &str, value: &str) -> bool {
    words.windows(2).any(|w| w[0] == name && w[1] == value)
        || words
            .iter()
            .any(|w| w.strip_prefix(name).and_then(|r| r.strip_prefix('=')) == Some(value))
}

/// A row's access when it runs Claude Code with stream-json output (`None`
/// otherwise). The app controls it only when babysit runs `claude` itself
/// (the session's program, not a wrapper or a shell that runs it) and it
/// reads stream-json input: then the session's stdin is Claude's, and
/// takes the user messages the app writes. Any other Claude Code session
/// (a wrapper's or a shell's, or one that reads its prompt from its
/// arguments) is read-only.
pub fn detect(row: &SessionInfo) -> Option<Access> {
    if !is_claude_stream_json(&row.cmd) {
        return None;
    }
    let direct = runs_directly(&row.cmd, is_claude, |a| {
        writes_stream_json(a) && reads_stream_json(a)
    });
    Some(if direct {
        Access::Control
    } else {
        Access::ReadOnly
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentId, SessionClass};

    fn class(args: &[&str]) -> SessionClass {
        crate::agent::detect(
            &SessionInfo::from_value(serde_json::json!({"id": "s", "cmd": args})).unwrap(),
        )
    }

    fn claude(access: Access) -> SessionClass {
        SessionClass::Agent {
            agent: AgentId::Claude,
            access,
            child: false,
        }
    }

    /// `claude` run directly with stream-json input and output is
    /// controlled, with either form of the options.
    #[test]
    fn claude_run_directly_with_stream_json_input_is_controlled() {
        for args in [
            &[
                "claude",
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
            ][..],
            &[
                "/usr/local/bin/claude",
                "--print",
                "--input-format=stream-json",
                "--output-format=stream-json",
                "--verbose",
                "--replay-user-messages",
            ],
            &[
                "claude",
                "--output-format",
                "stream-json",
                "--input-format=stream-json",
            ],
        ] {
            assert_eq!(class(args), claude(Access::Control), "{args:?}");
        }
    }

    /// Claude run by a wrapper or a shell's script, or without stream-json
    /// input, is only read.
    #[test]
    fn other_claude_stream_json_sessions_are_read_only() {
        for args in [
            // No stream-json input: the prompt is an argument.
            &["claude", "-p", "hi", "--output-format", "stream-json"][..],
            &[
                "claude",
                "-p",
                "--output-format=stream-json",
                "--input-format",
                "text",
            ],
            // A wrapper: its stdin need not be Claude's.
            &[
                "env",
                "FOO=1",
                "claude",
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ],
            &[
                "sh",
                "-c",
                "exec \"$0\" \"$@\"",
                "claude",
                "-p",
                "--input-format=stream-json",
                "--output-format=stream-json",
            ],
            // A shell's `-c` script.
            &[
                "bash",
                "-lc",
                "cd /x && claude -p --input-format stream-json --output-format stream-json",
            ],
        ] {
            assert_eq!(class(args), claude(Access::ReadOnly), "{args:?}");
        }
    }

    /// Without stream-json output, or another program, it is no Claude
    /// session; a script that only passes `claude` to another program does
    /// not run it.
    #[test]
    fn without_stream_json_output_it_is_a_process() {
        for args in [
            &["claude"][..],
            &["claude", "-p", "hi"],
            &["claude", "-p", "--output-format", "json"],
            &["claude", "--input-format", "stream-json"],
            &["claude-code", "--output-format", "stream-json"],
            &[
                "sh",
                "-c",
                "babysit run -- claude --output-format stream-json",
            ],
            &["sleep", "1"],
        ] {
            assert_eq!(class(args), SessionClass::Process, "{args:?}");
        }
    }

    /// pi's detection comes first: a command line is never both, and one
    /// that runs both is pi's.
    #[test]
    fn pi_detection_wins() {
        let pi = |access| SessionClass::Agent {
            agent: AgentId::Pi,
            access,
            child: false,
        };
        assert_eq!(class(&["pi", "--mode", "rpc"]), pi(Access::Control));
        assert_eq!(
            class(&[
                "sh",
                "-c",
                "pi --mode rpc; claude -p --input-format stream-json --output-format stream-json",
            ]),
            pi(Access::ReadOnly)
        );
        // `pi` is not `claude`'s argument, nor the other way round.
        assert_eq!(
            class(&["pi", "--mode", "rpc", "--output-format", "stream-json"]),
            pi(Access::Control)
        );
    }
}
