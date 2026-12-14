//! What a session runs, from its list row ([`detect`]), and the command
//! line parsing the backends share to recognise their program however it
//! is started: directly, as the arguments of a wrapper, or as a command of
//! a shell's `-c` script ([`runs_program`]). A backend brings only the
//! predicates of its own program and arguments (pi's:
//! [`crate::pi::detect`], Claude's: [`crate::claude::detect`]).

use super::{AgentId, SessionClass};
use crate::transport::SessionInfo;

/// A backend's detection: who may write to a row that runs its agent
/// (`None`: it does not).
type Detect = fn(&SessionInfo) -> Option<super::Access>;

/// The class of a list row: the first backend that recognises its command
/// line decides the agent and who may write to it (pi's first, so a
/// command line that runs pi is pi's whatever else it runs); anything
/// else is a process. An agent with a parent session is a child.
pub fn detect(row: &SessionInfo) -> SessionClass {
    let backends: [(AgentId, Detect); 2] = [
        (AgentId::Pi, crate::pi::detect::detect),
        (AgentId::Claude, crate::claude::detect::detect),
    ];
    let child = row.parent.is_some();
    backends
        .into_iter()
        .find_map(|(agent, detect)| {
            detect(row).map(|access| SessionClass::Agent {
                agent,
                access,
                child,
            })
        })
        .unwrap_or(SessionClass::Process)
}

/// Whether a command line runs a program `program` accepts (by its word)
/// with arguments `args` accepts (the words after it), however it is
/// wrapped:
///
/// - any word of the command line, the first one `program` accepts, with
///   `args` accepting the words after it (e.g. the program itself, or a
///   wrapper such as `sh -c '…exec "$0" "$@"' prog …`), or
/// - a shell's `-c` script (the shell itself possibly started through
///   `env`, `nohup`, `timeout`, `nice` or `exec`, see [`shell_c`]) with a
///   simple command that runs the program (see [`program_index`] for what
///   may come before it, e.g. `sh -c 'cd x && exec prog …'` or `if …;
///   then prog …; fi`).
///
/// A script that only passes the program to another one (e.g. `babysit
/// run -- prog …`) does not run it itself.
pub(crate) fn runs_program(
    cmd: &[String],
    program: impl Fn(&str) -> bool,
    args: impl Fn(&[&str]) -> bool,
) -> bool {
    let words: Vec<&str> = cmd.iter().map(String::as_str).collect();
    let runs = |words: &[&str], at: Option<usize>| at.is_some_and(|i| args(&words[i + 1..]));
    if runs(&words, words.iter().position(|w| program(w))) {
        return true;
    }
    shell_c(cmd).is_some_and(|(script, _)| {
        simple_commands(script).any(|c| {
            let words: Vec<&str> = c.iter().map(String::as_str).collect();
            runs(&words, program_index(&words).filter(|&i| program(words[i])))
        })
    })
}

/// Whether the command line's program itself (its first word, not a
/// wrapper or a shell that runs it) is one `program` accepts, with
/// arguments `args` accepts.
pub(crate) fn runs_directly(
    cmd: &[String],
    program: impl Fn(&str) -> bool,
    args: impl Fn(&[&str]) -> bool,
) -> bool {
    let words: Vec<&str> = cmd.iter().map(String::as_str).collect();
    words.first().is_some_and(|w| program(w)) && args(&words[1..])
}

/// The index of the program a simple command runs: after variable
/// assignments, the reserved words that may start a command (`if`,
/// `then`, `do`, `!`, `{`, …), and the wrappers that run the rest
/// (`exec`, `command`, `nohup`, `env`, `timeout`, `nice` and `time`, with
/// their options). `None` when there is none.
pub(crate) fn program_index(words: &[&str]) -> Option<usize> {
    let mut i = 0;
    while let Some(&w) = words.get(i) {
        if is_assignment(w) {
            i += 1;
            continue;
        }
        // Wrappers by base name (`/usr/bin/env`).
        i = match w.rsplit('/').next().unwrap_or(w) {
            "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "!" | "{" | "exec"
            | "command" | "nohup" => i + 1,
            "time" => skip_options(words, i + 1, &[]),
            "env" => skip_options(words, i + 1, &["-u", "--unset", "-C", "--chdir"]),
            "nice" => skip_options(words, i + 1, &["-n", "--adjustment"]),
            // Then the duration.
            "timeout" => skip_options(words, i + 1, &["-s", "--signal", "-k", "--kill-after"]) + 1,
            _ => return Some(i),
        };
    }
    None
}

/// The index after the options of a wrapper starting at `i` (`with_arg`:
/// the options that take the next word as their value), and after `--`.
fn skip_options(words: &[&str], mut i: usize, with_arg: &[&str]) -> usize {
    while let Some(&w) = words.get(i) {
        if w == "--" {
            return i + 1;
        }
        if !w.starts_with('-') {
            break;
        }
        i += if with_arg.contains(&w) { 2 } else { 1 };
    }
    i
}

/// `NAME=value`.
fn is_assignment(w: &str) -> bool {
    w.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// A shell's `-c` script and the arguments after it (`$0`, `$1`, …), when
/// the command line runs a shell (possibly through a wrapper, see
/// [`program_index`]) with a `-c` flag (`-c`, `-lc`, …). The one rule for
/// both finding a program in the script and showing a command line
/// ([`crate::sessions::command_text`]).
pub(crate) fn shell_c(cmd: &[String]) -> Option<(&str, &[String])> {
    let words: Vec<&str> = cmd.iter().map(String::as_str).collect();
    let start = program_index(&words)?;
    let shell = matches!(
        words[start].rsplit('/').next(),
        Some("sh" | "bash" | "zsh" | "dash" | "ksh" | "fish")
    );
    if !shell {
        return None;
    }
    let flag = (start + 1..cmd.len()).find(|&i| {
        let w = words[i];
        w.starts_with('-') && !w.starts_with("--") && w.ends_with('c')
    })?;
    let script = cmd.get(flag + 1)?;
    Some((script.as_str(), &cmd[flag + 2..]))
}

/// The simple commands of a shell script as words: split at `;`, `&`,
/// `|` and newlines, words at blanks, with quotes removed. Enough to find
/// the program a command runs; not a full shell parser.
pub(crate) fn simple_commands(script: &str) -> impl Iterator<Item = Vec<String>> {
    let mut commands = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in script.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (None, ';' | '&' | '|' | '\n' | '(' | ')') => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
                if !words.is_empty() {
                    commands.push(std::mem::take(&mut words));
                }
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            (None, c) => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    if !words.is_empty() {
        commands.push(words);
    }
    commands.into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Access;

    fn row(parent: Option<&str>, args: &[&str]) -> SessionInfo {
        SessionInfo::from_value(serde_json::json!({"id": "s", "parent": parent, "cmd": args}))
            .unwrap()
    }

    fn cmd(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_owned()).collect()
    }

    /// The backends' class of a row: pi run directly is controlled, with
    /// or without a parent; pi run any other way is read-only; a row with
    /// a parent is a child; anything else is a process.
    #[test]
    fn detect_gives_the_agent_who_may_write_and_whether_it_is_a_child() {
        let pi = |access, child| SessionClass::Agent {
            agent: AgentId::Pi,
            access,
            child,
        };
        assert_eq!(
            detect(&row(None, &["pi", "--mode", "rpc"])),
            pi(Access::Control, false)
        );
        assert_eq!(
            detect(&row(None, &["sh", "-c", "exec pi --mode rpc"])),
            pi(Access::ReadOnly, false)
        );
        assert_eq!(
            detect(&row(Some("lead"), &["pi", "--mode", "rpc"])),
            pi(Access::Control, true)
        );
        assert_eq!(
            detect(&row(Some("lead"), &["sh", "-c", "exec pi --mode rpc"])),
            pi(Access::ReadOnly, true)
        );
        assert_eq!(detect(&row(None, &["sleep", "1"])), SessionClass::Process);
    }

    /// The shared parsing finds another program the same ways, with its
    /// own predicates.
    #[test]
    fn runs_program_takes_the_program_and_its_arguments() {
        let prog = |w: &str| w.rsplit('/').next() == Some("claude");
        let args = |a: &[&str]| a.contains(&"--print");
        for yes in [
            &["claude", "--print"][..],
            &["/usr/bin/claude", "-x", "--print"],
            &["bash", "-lc", "cd /x && FOO=1 exec claude --print"],
            &[
                "env",
                "-u",
                "X",
                "sh",
                "-c",
                "if true; then claude --print; fi",
            ],
        ] {
            assert!(runs_program(&cmd(yes), prog, args), "{yes:?}");
        }
        for no in [
            &["claude"][..],
            &["sh", "-c", "babysit run -- claude --print"],
            &["sleep", "1"],
        ] {
            assert!(!runs_program(&cmd(no), prog, args), "{no:?}");
        }
        assert!(runs_directly(&cmd(&["claude", "--print"]), prog, args));
        assert!(!runs_directly(
            &cmd(&["sh", "-c", "claude --print"]),
            prog,
            args
        ));
    }
}
