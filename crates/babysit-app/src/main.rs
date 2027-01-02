//! babysit-app: a native client for `pi --mode rpc` sessions under babysit.

// The iOS app starts none of the desktop parts (the updater, SIGTERM
// handling, window bounds, menus); they stay compiled, unused, so the
// window code needs no platform split of its own.
#![cfg_attr(target_os = "ios", allow(dead_code, unused_imports))]

// GPUI macros (e.g. `#[gpui_kit::test]`) expand to `gpui::` paths.
extern crate gpui_kit as gpui;

mod busy;
#[cfg(not(target_os = "ios"))]
mod cli;
#[cfg(not(target_os = "ios"))]
mod desktop;
#[cfg(target_os = "macos")]
mod drag_out;
#[cfg(any(target_os = "macos", target_os = "ios", test))]
// Linux has no iCloud; its tests cover the rules.
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
mod plugin_sync;
mod plugins;
// The control socket's `view` and `screenshot` (no socket on iOS).
#[cfg_attr(target_os = "ios", allow(dead_code))]
mod inspect;
mod interpret;
#[cfg(target_os = "ios")]
mod ios;
#[cfg(target_os = "ios")]
mod ios_files;
#[cfg(target_os = "ios")]
mod ios_list_swipe;
#[cfg(target_os = "ios")]
mod ios_network;
// The naming of the copies is tested on every target.
#[cfg(any(target_os = "ios", test))]
mod ios_photos;
#[cfg(target_os = "ios")]
mod ios_pinch;
#[cfg(target_os = "ios")]
mod ios_preview;
#[cfg(target_os = "ios")]
mod ios_text_selection;
mod menu;
mod platform;
// Read and written by the iOS app (and tests) only.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
mod settings;
mod sigterm;
mod style;
mod syntax;
#[cfg(any(target_os = "ios", test))]
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
mod text_document;
mod update;
mod window;
mod window_state;

#[cfg(not(target_os = "ios"))]
fn main() -> std::process::ExitCode {
    desktop::main()
}

/// The iOS app takes no command line: it opens its window.
#[cfg(target_os = "ios")]
fn main() {
    ios::run();
}
