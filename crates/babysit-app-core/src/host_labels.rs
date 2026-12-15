//! Host labels: the human-readable name a host keeps for itself (`babysit
//! host-label`, babysit 0.40.0), shown instead of the host's own name.
//!
//! babysit holds them, on each host, so every app and `babysit hosts` show
//! the same one; the app reads each host's label while its list is followed
//! (see `Engine::read_host_labels`) and sets it with `rename_host`. This is
//! the app's copy of what it read.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::sessions::host_name;

/// The labels read from hosts, by host. A host without an entry has no
/// label as far as the app knows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostLabels(BTreeMap<String, String>);

impl HostLabels {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The label of `host`, if it has one.
    pub fn get(&self, host: &str) -> Option<&str> {
        self.0.get(host).map(String::as_str)
    }

    /// How the app names `host`: its label, else its own name
    /// ([`host_name`]).
    pub fn label(&self, host: &str) -> String {
        self.get(host)
            .map_or_else(|| host_name(host), str::to_owned)
    }

    /// Notes that `host` has the label `label` (`None` or blank: none), on
    /// one line with its white space collapsed. Returns whether anything
    /// changed.
    pub fn set(&mut self, host: &str, label: Option<&str>) -> bool {
        match label.and_then(clean) {
            Some(label) => self.0.insert(host.to_owned(), label.clone()) != Some(label),
            None => self.0.remove(host).is_some(),
        }
    }

    /// `host` as the data model shows it ([`HostItem`]).
    pub fn item(&self, host: &str) -> HostItem {
        HostItem {
            host: host.to_owned(),
            name: host_name(host),
            label: self.label(host),
            custom_label: self.get(host).map(str::to_owned),
        }
    }
}

/// `label` on one line, its runs of white space made one space; `None`
/// when nothing is left.
fn clean(label: &str) -> Option<String> {
    let label = label.split_whitespace().collect::<Vec<_>>().join(" ");
    (!label.is_empty()).then_some(label)
}

/// A host with its names: an element of `$.host_items`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HostItem {
    /// The host as babysit names it (`local`, `ts://<name>`, ...).
    pub host: String,
    /// The host's own name: `This Mac` for `local`, the node name for
    /// `ts://<name>`, else the SSH destination.
    pub name: String,
    /// How the app names it: `custom_label`, else `name`.
    pub label: String,
    /// The host's label (`babysit host-label`, set with `rename_host`),
    /// null without one or until the app has read it.
    pub custom_label: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_label_replaces_the_hosts_own_name_until_cleared() {
        let mut l = HostLabels::default();
        assert_eq!(l.label("ts://jerboa-mac-mini-m5"), "jerboa-mac-mini-m5");
        assert_eq!(l.label("local"), "This Mac");
        assert!(l.set("ts://jerboa-mac-mini-m5", Some("  Work\n  Mac ")));
        assert_eq!(l.label("ts://jerboa-mac-mini-m5"), "Work Mac");
        assert!(
            !l.set("ts://jerboa-mac-mini-m5", Some("Work Mac")),
            "unchanged"
        );
        assert_eq!(
            serde_json::to_value(l.item("ts://jerboa-mac-mini-m5")).unwrap(),
            json!({"host": "ts://jerboa-mac-mini-m5", "name": "jerboa-mac-mini-m5",
                   "label": "Work Mac", "custom_label": "Work Mac"})
        );
        for clear in [None, Some(""), Some("  ")] {
            l.set("ts://jerboa-mac-mini-m5", Some("Work Mac"));
            assert!(l.set("ts://jerboa-mac-mini-m5", clear), "{clear:?}");
            assert_eq!(l.label("ts://jerboa-mac-mini-m5"), "jerboa-mac-mini-m5");
            assert!(l.is_empty());
        }
        assert!(!l.set("local", None), "nothing to clear");
        assert_eq!(l.item("local").custom_label, None);
    }
}
