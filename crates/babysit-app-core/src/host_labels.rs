//! Names the user gives hosts, shown instead of the host's own name.
//!
//! The app keeps them itself (babysit knows nothing of them): in
//! [`crate::filter::SavedState`] (`~/.config/babysit-app/state.json`), keyed
//! by the host as babysit names it (`local`, `ts://<name>`, an SSH
//! destination), which never changes. A host keeps its name while it is
//! unreachable or gone; renaming it to nothing (or to its own name) gives
//! it its own name back.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sessions::host_name;

/// The names given to hosts, by host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HostLabels(BTreeMap<String, String>);

impl HostLabels {
    /// Reads a state file's `host_labels` entry by entry: an entry that is
    /// not a name (a string with text) loses only itself; why is added to
    /// `dropped`.
    pub fn from_value_lenient(value: &Value, dropped: &mut Vec<String>) -> Self {
        let Some(entries) = value.as_object() else {
            dropped.push("host_labels: not an object".to_owned());
            return Self::default();
        };
        let mut labels = BTreeMap::new();
        for (host, v) in entries {
            match v.as_str().and_then(clean) {
                Some(label) => {
                    labels.insert(host.clone(), label);
                }
                None => dropped.push(format!("the name of host {host}: not a name")),
            }
        }
        Self(labels)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The name given to `host`, if it has one.
    pub fn get(&self, host: &str) -> Option<&str> {
        self.0.get(host).map(String::as_str)
    }

    /// How the app names `host`: the name given to it, else its own name
    /// ([`host_name`]).
    pub fn label(&self, host: &str) -> String {
        self.get(host)
            .map_or_else(|| host_name(host), str::to_owned)
    }

    /// Names `host` `label`, on one line with its spaces collapsed. None, an
    /// empty name or the host's own name removes the name given. Returns
    /// whether anything changed.
    pub fn set(&mut self, host: &str, label: Option<&str>) -> bool {
        match label.and_then(clean).filter(|l| *l != host_name(host)) {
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
    /// The name the user gave it (`rename_host`), null without one.
    pub custom_label: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_name_replaces_the_hosts_own_until_cleared() {
        let mut l = HostLabels::default();
        assert_eq!(l.label("ts://jerboa-mac-mini-m5"), "jerboa-mac-mini-m5");
        assert_eq!(l.label("local"), "This Mac");
        assert!(l.set("ts://jerboa-mac-mini-m5", Some("  Work\n  Mac ")));
        assert_eq!(l.label("ts://jerboa-mac-mini-m5"), "Work Mac");
        assert_eq!(l.get("ts://jerboa-mac-mini-m5"), Some("Work Mac"));
        // The same name again changes nothing.
        assert!(!l.set("ts://jerboa-mac-mini-m5", Some("Work Mac")));
        let item = l.item("ts://jerboa-mac-mini-m5");
        assert_eq!(
            serde_json::to_value(&item).unwrap(),
            json!({"host": "ts://jerboa-mac-mini-m5", "name": "jerboa-mac-mini-m5",
                   "label": "Work Mac", "custom_label": "Work Mac"})
        );
        // Nothing, blanks or the host's own name clear it.
        for clear in [None, Some(""), Some("  "), Some("jerboa-mac-mini-m5")] {
            l.set("ts://jerboa-mac-mini-m5", Some("Work Mac"));
            assert!(l.set("ts://jerboa-mac-mini-m5", clear), "{clear:?}");
            assert_eq!(l.label("ts://jerboa-mac-mini-m5"), "jerboa-mac-mini-m5");
            assert!(l.is_empty());
        }
        assert!(!l.set("local", None), "nothing to clear");
        assert_eq!(l.item("local").custom_label, None);
    }

    #[test]
    fn a_bad_entry_loses_only_itself() {
        let mut dropped = Vec::new();
        let l = HostLabels::from_value_lenient(
            &json!({"local": "Studio", "ts://a": 3, "ts://b": "  ", "ts://c": " Build  box "}),
            &mut dropped,
        );
        assert_eq!(l.get("local"), Some("Studio"));
        assert_eq!(l.get("ts://c"), Some("Build box"));
        assert_eq!(l.get("ts://a"), None);
        assert_eq!(l.get("ts://b"), None);
        assert_eq!(dropped.len(), 2, "{dropped:?}");
        let mut dropped = Vec::new();
        assert!(HostLabels::from_value_lenient(&json!([]), &mut dropped).is_empty());
        assert_eq!(dropped, ["host_labels: not an object"]);
    }
}
