//! Which plugins run: the window loads them, the engine keeps the choice.

use super::*;

impl Engine {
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
}
