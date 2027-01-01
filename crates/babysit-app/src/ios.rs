//! The iOS app: the same window, engine and UI as the Mac app,
//! on the tailnet transport.
//!
//! iOS cannot start processes, so there is no `babysit` CLI, no updater,
//! no login-shell `PATH` and no SIGTERM handling. Sessions are read from
//! `babysit serve` on tailnet hosts through the iOS Tailscale app
//! ([`TailnetTransport`]); the hosts to start from are added in the app
//! (`add_host`). There is one full-screen window, so no window bounds are
//! kept. The UI is the built-in one with the plugins of the host
//! chosen in Settings, if any: the engine puts them in the `plugins` folder
//! of the app's configuration directory, and they load as they change. Back in the foreground the
//! app connects again at once (`reconnect`); when the network path changes
//! ([`crate::ios_network`]) it tries at once what waits to be tried again
//! (`network_changed`), and the transport dials again whatever is still
//! dialing ([`TailnetTransport::network_changed`]), dropping no connection.
//! Lifecycle phases and network changes go to the diagnostics
//! ([`babysit_app_core::diag`]). Going to the background,
//! where iOS may end it without notice, it has the engine write its store
//! (`flush`), which keeps the session list, the outbox and the dialogs'
//! state in the app's container for the next start. The app's Text Size
//! and font settings are kept in `settings.json` there
//! ([`crate::settings`]), written as they change.

use babysit_app_core::engine::{self, Engine, StateFile};
use babysit_app_core::link;
use babysit_app_core::transport::{SharedTransport, TailnetTransport};
use gpui_kit::*;

use crate::plugins::{self, PluginStore};
use crate::style;
use crate::window::{self, WindowView};

pub fn run() {
    crate::syntax::preload();
    let store = PluginStore::load(plugins::default_ui_path(), true);
    if !store.errors.is_empty() {
        eprintln!(
            "babysit-app: {} has errors; using the built-in UI",
            store.path.display()
        );
    }
    let platform = gpui_platform::current_platform(false);
    let app = gpui::Application::with_platform(platform).with_assets(gpui_kit::assets::Assets);
    // `babysit://` links (the bundle declares the scheme), held until the
    // window exists.
    let (url_tx, url_rx) = futures::channel::mpsc::unbounded::<String>();
    app.on_open_urls(move |urls| {
        for url in urls {
            let _ = url_tx.unbounded_send(url);
        }
    });
    app.run(move |cx| {
        // Before GPUI Kit's init, whose theme probes the monospace font.
        style::load_fonts(cx);
        gpui_kit::init(cx);
        // A focused input's selection handles, loupe and edit menu are
        // UIKit's (the patched gpui_platform_ios adds a UITextInteraction),
        // so GPUI Kit does not draw its own over them.
        gpui_kit::component::input::set_native_touch_selection(true, cx);
        // The transcript's texts have UIKit's selection too
        // (see `ios_text_selection`).
        gpui_kit::base::TextSelection::set_native_touch_selection(true, cx);
        window::bind_keys(cx);
        // The hosts' addresses learned in earlier runs are dialed at once.
        let tailnet = TailnetTransport::with_address_file(
            plugins::config_dir().join("tailnet-addresses.json"),
        );
        let transport = SharedTransport::new(tailnet.clone());
        let first_errors = store.errors.clone();
        let first_plugins = store.items.clone();
        let opening = gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
            cx.new(|cx| {
                let dir = plugins::config_dir();
                let (platform, requests) = crate::platform::AppPlatform::new(true);
                platform.take_plugins_into(plugins::default_ui_path());
                let engine = Engine::spawn_with(
                    transport,
                    engine::Options {
                        platform: Some(platform),
                        // An earlier app kept the settings in its own
                        // file: the engine takes them once.
                        legacy_settings: crate::settings::legacy(&crate::settings::path(), None),
                        state: Some(StateFile::read_write(dir.join("state.json"))),
                        store: Some(dir.join("store")),
                        observe_only: false,
                        preview: false,
                    },
                );
                let mut v = WindowView::new(Some(engine), window, cx);
                v.serve_platform(requests, cx);
                v.set_ui_plugins(first_plugins);
                v.set_ui_errors(first_errors, cx);
                v.restore_session(cx);
                v
            })
        });
        cx.spawn(async move |cx| {
            use futures::StreamExt as _;
            let (handle, view) = opening.await?;
            // Pinch to zoom (`image_viewer`): GPUI's iOS platform reports
            // no pinch.
            cx.update_window(handle, |_, window, cx| {
                crate::ios_pinch::install(window, cx)
            })?;
            // Close the list drawer with a swipe to the left on it: GPUI's
            // iOS drag is a scroll, so UIKit recognizes the swipe.
            {
                let view = view.clone();
                cx.update_window(handle, |_, window, cx| {
                    crate::ios_list_swipe::install(window, view, cx)
                })?;
            }
            // iOS drops a suspended app's connections: back in the
            // foreground, connect again at once instead of after the retry
            // backoff.
            {
                let view = view.clone();
                cx.update(|cx| {
                    cx.on_app_lifecycle(move |phase, cx| {
                        babysit_app_core::diag!("app {phase:?}");
                        // The app may be ended without notice from now.
                        if phase == AppLifecyclePhase::Background {
                            view.read(cx).flush_store();
                        }
                        if phase == AppLifecyclePhase::Foreground {
                            view.update(cx, |v, cx| v.reconnect(cx));
                            // The text size setting may have changed meanwhile.
                            if style::dynamic_type::refresh() {
                                cx.refresh_windows();
                            }
                        }
                    })
                    .detach();
                });
            }
            // The plugins of the host chosen in Settings, which the engine
            // puts in the plugins folder, load as they change.
            cx.spawn({
                let view = view.clone();
                let mut store = store;
                async move |cx| {
                    loop {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(500))
                            .await;
                        let off = view.read_with(cx, |v, _| v.plugins_off());
                        let turned = off.is_some_and(|off| store.set_off(off));
                        if !store.poll() && !turned {
                            continue;
                        }
                        let errors = store.errors.clone();
                        let plugins = store.items.clone();
                        let view = view.clone();
                        let shown = cx.update_window(handle, move |_, window, cx| {
                            view.update(cx, |v, cx| {
                                v.set_ui_plugins(plugins);
                                v.plugins_changed(errors, window, cx)
                            })
                        });
                        if shown.is_err() {
                            break;
                        }
                    }
                }
            })
            .detach();
            // The network path's changes, and links from outside.
            enum Incoming {
                Url(String),
                NetworkChanged,
            }
            let (network_tx, network_rx) = futures::channel::mpsc::unbounded::<()>();
            crate::ios_network::monitor(network_tx);
            let mut incoming = futures::stream::select(
                url_rx.map(Incoming::Url),
                network_rx.map(|()| Incoming::NetworkChanged),
            );
            while let Some(msg) = incoming.next().await {
                let url = match msg {
                    Incoming::Url(url) => url,
                    Incoming::NetworkChanged => {
                        babysit_app_core::diag!("network path changed");
                        tailnet.network_changed();
                        let view = view.clone();
                        let told = cx.update_window(handle, move |_, _, cx| {
                            view.update(cx, |v, cx| v.network_changed(cx));
                        });
                        if told.is_err() {
                            break;
                        }
                        continue;
                    }
                };
                // A link from outside: `local` is no host here, so it is
                // reported as not found.
                let session = match link::parse(&url) {
                    Ok(link::Link::Open(session)) => session,
                    Err(e) => {
                        eprintln!("babysit-app: ignoring URL {url}: {e}");
                        continue;
                    }
                };
                let view = view.clone();
                let opened = cx.update_window(handle, move |_, _, cx| {
                    view.update(cx, |v, cx| v.open_link(session, false, cx));
                });
                if opened.is_err() {
                    break;
                }
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
