//! Who takes an action ([`super::Actor`]): an agent's action that changes
//! what the human sees (another session opens, a sheet opens, a session
//! starts, stops or is renamed, a prompt is sent) shows an info notice
//! saying so once it succeeds, `"<agent>: <what it did>"`. The human's own
//! actions show none, and a failed action shows its failure as any
//! action's does (see [`super::actions`]).

use serde_json::Value;

use super::{Action, Engine};
use crate::sessions::Direction;

/// The agent's `action` changes what the human sees: it gets a notice.
pub(super) fn changes_what_the_human_sees(action: &Action) -> bool {
    matches!(
        action,
        Action::OpenSession { .. }
            | Action::OpenLink { .. }
            | Action::OpenAdjacentSession { .. }
            | Action::GoBack { .. }
            | Action::GoForward { .. }
            | Action::BeginNewSession { .. }
            | Action::BeginRename { .. }
            | Action::BeginRenameHost { .. }
            | Action::BeginNewSection { .. }
            | Action::BeginRenameSection { .. }
            | Action::ShowSettings
            | Action::NewSession { .. }
            | Action::StopSession { .. }
            | Action::RenameSession { .. }
            | Action::RenameHost { .. }
            | Action::SendPrompt { .. }
            | Action::Abort { .. }
    )
}

impl Engine {
    /// What the agent `name` did with `action`, which succeeded with
    /// `result`, as its notice says it.
    pub(super) fn agent_notice(&self, name: &str, action: &Action, result: &Value) -> String {
        let session = |host: &str, id: &str| format!("{id} on {host}");
        let open = || {
            self.shown
                .clone()
                .map(|s| session(&s.host, &s.id))
                .unwrap_or_else(|| "no session".to_owned())
        };
        let what = match action {
            Action::OpenSession { host, id } | Action::OpenLink { host, id, .. } => {
                format!("opened {}", session(host, id))
            }
            Action::OpenAdjacentSession { direction } => {
                let which = match direction {
                    Direction::Next => "next",
                    Direction::Previous => "previous",
                };
                format!("opened the {which} session ({})", open())
            }
            Action::GoBack { .. } => format!("went back to {}", open()),
            Action::GoForward { .. } => format!("went forward to {}", open()),
            Action::BeginNewSession { host, .. } => match host {
                Some(host) => format!("opened New Session on {host}"),
                None => "opened New Session".to_owned(),
            },
            Action::BeginRename { host, id, .. } => {
                format!("opened Rename for {}", session(host, id))
            }
            Action::BeginRenameHost { host, .. } => format!("opened Rename for host {host}"),
            Action::BeginNewSection { .. } => "opened New Section".to_owned(),
            Action::BeginRenameSection { section } => {
                format!("opened Rename for section {section}")
            }
            Action::ShowSettings => "opened Settings".to_owned(),
            Action::NewSession { host, .. } => match result["session"]["id"].as_str() {
                Some(id) => format!("started {}", session(host, id)),
                None => format!("started a session on {host}"),
            },
            Action::StopSession { host, id, .. } => {
                if result["confirm"] == true {
                    format!("asks to stop {}", session(host, id))
                } else {
                    format!("stopped {}", session(host, id))
                }
            }
            Action::RenameSession { host, id, title } => {
                match title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                    Some(title) => {
                        format!("renamed {} to \u{201c}{title}\u{201d}", session(host, id))
                    }
                    None => format!("removed the title of {}", session(host, id)),
                }
            }
            Action::RenameHost { host, label } => {
                match label.as_deref().map(str::trim).filter(|l| !l.is_empty()) {
                    Some(label) => format!("renamed host {host} to \u{201c}{label}\u{201d}"),
                    None => format!("removed the name of host {host}"),
                }
            }
            Action::SendPrompt { host, id, .. } => {
                format!("sent a prompt to {}", session(host, id))
            }
            Action::Abort { host, id } => format!("interrupted {}", session(host, id)),
            other => format!("ran {}", other.kind().name()),
        };
        format!("{name}: {what}")
    }
}
