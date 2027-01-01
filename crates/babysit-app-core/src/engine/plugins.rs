//! The plugins of another host's app (`set_plugin_host`): where the app
//! cannot be given files (iOS), the engine follows the [`Snapshot`] the Mac
//! app keeps next to its plugins folder, and hands each new one to the
//! platform, which puts it in the app's own folder.
//!
//! Plugins are code. Nothing is asked of a host the user did not choose,
//! and without one there are none.

use std::cell::RefCell;
use std::rc::Weak;
use std::time::Duration;

use async_executor::Task;

use super::Engine;
use crate::transport::{SharedTransport, Transport as _};
use crate::ui::data::{PluginsData, PluginsState};
use crate::ui::script::snapshot::{MAX_BYTES, REMOTE_PATH, Snapshot};

/// How often the host is asked whether its plugins changed: an edit on the
/// Mac shows within about this long.
const INTERVAL: Duration = Duration::from_secs(3);

/// The same after a failure: a host that is off is not dialed all the time.
const RETRY: Duration = Duration::from_secs(15);

/// What the engine knows of the plugins it follows.
#[derive(Debug, Default)]
pub(super) struct PluginSync {
    state: PluginsState,
    /// Follows the host; dropped, it stops.
    task: Option<Task<()>>,
}

impl Engine {
    /// `$.app.plugins`: null where the app reads its own folder (the Mac).
    pub(super) fn plugins_data(&self) -> Option<PluginsData> {
        self.platform.takes_plugins().then(|| PluginsData {
            host: self.list.settings.plugin_host.clone(),
            state: self.app.plugins.state.clone(),
        })
    }

    /// `set_plugin_host`: follow the plugins of `host` (`None` or empty:
    /// none, and those there were are gone).
    pub(super) fn set_plugin_host(&mut self, host: Option<String>) -> Result<(), String> {
        if !self.platform.takes_plugins() {
            return Err("this app reads its own plugins folder".into());
        }
        let host = host.map(|h| h.trim().to_owned()).filter(|h| !h.is_empty());
        if host == self.list.settings.plugin_host {
            return Ok(());
        }
        // Another host's plugins do not run on while the new one is asked.
        // When they cannot be removed, that host is still followed.
        self.platform.store_plugins(None)?;
        self.app.plugins = PluginSync::default();
        self.list.settings.plugin_host = host;
        self.settings_changed();
        self.follow_plugins();
        self.mark();
        Ok(())
    }

    /// `enable_plugin` and `disable_plugin`: the window loads the plugins
    /// that are on.
    pub(super) fn enable_plugin(&mut self, plugin: String, on: bool) {
        let off = &mut self.list.settings.plugins_off;
        let was = off.len();
        off.retain(|p| *p != plugin);
        if !on {
            off.push(plugin);
        }
        if off.len() != was {
            self.settings_changed();
        }
    }

    /// Follows the chosen host's plugins, from the start or after the
    /// choice. The ones stored before run meanwhile.
    pub(super) fn follow_plugins(&mut self) {
        let (Some(transport), Some(host)) = (
            self.transport.clone(),
            self.list.settings.plugin_host.clone(),
        ) else {
            return;
        };
        if !self.platform.takes_plugins() || self.observe_only {
            return;
        }
        self.app.plugins.task = Some(self.spawn_task(|weak| follow(weak, transport, host)));
    }
}

async fn follow(weak: Weak<RefCell<Engine>>, transport: SharedTransport, host: String) {
    let mut have: Option<String> = None;
    loop {
        let read = changed(&transport, &host, have.as_deref()).await;
        let Some(e) = weak.upgrade() else { return };
        let wait = {
            let mut e = e.borrow_mut();
            let stored = read.and_then(|new| match new {
                None => Ok(None),
                Some((digest, snapshot)) => {
                    e.platform.store_plugins(Some(&snapshot))?;
                    Ok(Some((digest, snapshot.files.len())))
                }
            });
            let (state, wait) = match stored {
                // As it was; after a failure, what it was before.
                Ok(None) => (None, INTERVAL),
                Ok(Some((digest, files))) => {
                    have = Some(digest);
                    (Some(PluginsState::Followed { files }), INTERVAL)
                }
                Err(error) => {
                    // Read again in full, so the state is right afterwards.
                    have = None;
                    (Some(PluginsState::Failed { error }), RETRY)
                }
            };
            if let Some(state) = state
                && state != e.app.plugins.state
            {
                e.app.plugins.state = state;
                e.mark();
            }
            wait
        };
        drop(e);
        async_io::Timer::after(wait).await;
    }
}

/// The host's snapshot and its digest, unless it is still `have`.
async fn changed(
    transport: &SharedTransport,
    host: &str,
    have: Option<&str>,
) -> Result<Option<(String, Snapshot)>, String> {
    let (digest, size) = transport
        .host_digest(host, REMOTE_PATH)
        .await
        .map_err(|e| format!("{e:#}"))?;
    if have == Some(digest.as_str()) {
        return Ok(None);
    }
    if size > MAX_BYTES {
        return Err(format!("{REMOTE_PATH}: {size} bytes, over {MAX_BYTES}"));
    }
    let text = transport
        .host_file(host, REMOTE_PATH)
        .await
        .map_err(|e| format!("{e:#}"))?;
    let snapshot = Snapshot::parse(&text).map_err(|e| format!("{REMOTE_PATH}: {e}"))?;
    Ok(Some((digest, snapshot)))
}
