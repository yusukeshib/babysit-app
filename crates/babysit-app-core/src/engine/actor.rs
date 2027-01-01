//! Who takes an action ([`super::Actor`]): an agent's action that changes
//! what the human sees (another session opens, a sheet opens, a session
//! starts, stops or is renamed, a prompt is sent) shows an info notice
//! saying so once it succeeds, `"<agent>: <what it did>"`. The human's own
//! actions show none, and a failed action shows its failure as any
//! action's does (see [`super::actions`]).

use serde_json::Value;

use super::{Action, Engine};
use crate::sessions::Direction;
use crate::ui::data::{Notice, NoticeKind, ToastLevel};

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
    /// `result`, for the UI's words.
    pub(super) fn agent_facts(&self, name: &str, action: &Action, result: &Value) -> Notice {
        let mut n = Notice {
            agent: Some(name.to_owned()),
            action: Some(action.kind().name().to_owned()),
            ..Notice::new(NoticeKind::AgentAction, ToastLevel::Info)
        };
        let named = |s: &Option<String>| {
            let s = s.as_deref().map(str::trim).filter(|s| !s.is_empty());
            s.map(str::to_owned)
        };
        match action {
            Action::OpenSession { host, id }
            | Action::OpenLink { host, id, .. }
            | Action::BeginRename { host, id, .. }
            | Action::SendPrompt { host, id, .. }
            | Action::Abort { host, id } => {
                (n.host, n.id) = (Some(host.clone()), Some(id.clone()));
            }
            Action::OpenAdjacentSession { .. }
            | Action::GoBack { .. }
            | Action::GoForward { .. } => {
                if let Some(s) = &self.shown {
                    (n.host, n.id) = (Some(s.host.clone()), Some(s.id.clone()));
                }
                if let Action::OpenAdjacentSession { direction } = action {
                    n.direction = Some(
                        match direction {
                            Direction::Next => "next",
                            Direction::Previous => "previous",
                        }
                        .into(),
                    );
                }
            }
            Action::BeginNewSession { host, .. } => n.host.clone_from(host),
            Action::BeginRenameHost { host, .. } => n.host = Some(host.clone()),
            Action::BeginRenameSection { section } => n.title = Some(section.to_string()),
            Action::NewSession { host, .. } => {
                n.host = Some(host.clone());
                n.id = result["session"]["id"].as_str().map(str::to_owned);
            }
            Action::StopSession { host, id, .. } => {
                (n.host, n.id) = (Some(host.clone()), Some(id.clone()));
                n.confirm = Some(result["confirm"] == true);
            }
            Action::RenameSession { host, id, title } => {
                (n.host, n.id) = (Some(host.clone()), Some(id.clone()));
                n.title = named(title);
            }
            Action::RenameHost { host, label } => {
                n.host = Some(host.clone());
                n.title = named(label);
            }
            _ => {}
        }
        n
    }

    /// The same as the CLI says it, and the toast when the UI has no words.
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
