//! The top-level help with the commands under headings (clap has one
//! heading for all subcommands).

use std::fmt::Write as _;

/// The headings of the top-level help, and their commands in order. Every
/// command is under one (see the test).
pub const GROUPS: &[(&str, &[&str])] = &[
    (
        "Generic",
        &["action", "actions", "schema", "state", "watch", "wait"],
    ),
    ("Screen", &["view", "screenshot"]),
    (
        "Navigation",
        &[
            "open",
            "next",
            "prev",
            "back",
            "forward",
            "current",
            "sessions",
            "transcript",
        ],
    ),
    (
        "Session",
        &[
            "new", "rename", "stop", "prompt", "abort", "dequeue", "model", "thinking", "dialog",
            "outbox",
        ],
    ),
    (
        "Sidebar",
        &[
            "filter", "group-by", "sort-by", "section", "sections", "host",
        ],
    ),
    ("Settings", &["settings", "notices"]),
    ("App", &["update", "ui", "help"]),
];

/// `cmd` with a help that lists its subcommands under [`GROUPS`]'
/// headings, each with the first line of its description.
pub fn with_grouped_help(mut cmd: clap::Command) -> clap::Command {
    // Adds `help`.
    cmd.build();
    let header = cmd.get_styles().get_header();
    let literal = cmd.get_styles().get_literal();
    let width = GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|n| n.len())
        .max()
        .unwrap_or(0);
    let mut list = String::new();
    for (heading, names) in GROUPS {
        let _ = writeln!(list, "{header}{heading} commands:{header:#}");
        for name in *names {
            let about = cmd
                .find_subcommand(name)
                .and_then(|c| c.get_about())
                .map(|a| {
                    // Without its full stop, as clap shows a one-sentence one.
                    let s = super::doc::first_sentence(&a.to_string());
                    s.strip_suffix('.').map(str::to_owned).unwrap_or(s)
                })
                .unwrap_or_default();
            let pad = width - name.len();
            let _ = writeln!(list, "  {literal}{name}{literal:#}{:pad$}  {about}", "");
        }
        list.push('\n');
    }
    // A description's braces stay as they are as long as they pair and do
    // not hold one of the template's tags (see the test).
    let template = format!(
        "{{before-help}}{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{list}{header}Options:{header:#}\n{{options}}{{after-help}}"
    );
    cmd.help_template(template)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command of the app's command line: the commands in
    /// [`crate::cli::Control`] and the app's own.
    fn names() -> Vec<String> {
        use clap::Subcommand as _;
        let cmd = crate::cli::Control::augment_subcommands(clap::Command::new("x"));
        let mut names: Vec<String> = cmd
            .get_subcommands()
            .filter(|c| !c.is_hide_set())
            .map(|c| c.get_name().to_owned())
            .collect();
        names.extend(["update", "ui", "help"].map(String::from));
        names
    }

    #[test]
    fn every_command_is_under_one_heading() {
        let mut grouped: Vec<&str> = GROUPS.iter().flat_map(|(_, n)| n.iter().copied()).collect();
        grouped.sort_unstable();
        let before = grouped.len();
        grouped.dedup();
        assert_eq!(grouped.len(), before, "a command under two headings");
        let mut all = names();
        all.sort();
        assert_eq!(grouped, all);
    }

    #[test]
    fn the_help_lists_every_command_with_its_description() {
        use clap::Subcommand as _;
        let cmd = crate::cli::Control::augment_subcommands(clap::Command::new("x"));
        let mut cmd = with_grouped_help(cmd);
        let help = cmd.render_help().to_string();
        assert!(help.contains("Navigation commands:\n"), "{help}");
        for c in cmd.get_subcommands().filter(|c| !c.is_hide_set()) {
            let about = super::super::doc::first_sentence(
                &c.get_about().map(|a| a.to_string()).unwrap_or_default(),
            );
            let about = about.trim_end_matches('.');
            let line = help
                .lines()
                .find(|l| l.trim_start().starts_with(&format!("{} ", c.get_name())))
                .unwrap_or_else(|| panic!("{}: {help}", c.get_name()));
            assert!(line.ends_with(about), "{line:?} {about:?}");
        }
    }
}
