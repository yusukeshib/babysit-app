//! The desktop app (macOS, and Linux for development): the command line,
//! the window on the babysit CLI, and the updater.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use babysit_app_core::agent::AgentId;
use babysit_app_core::control;
use babysit_app_core::driver::ConnState;
use babysit_app_core::framing::Framer;
use babysit_app_core::link;
use babysit_app_core::transcript::Transcript;
use babysit_app_core::transport::{CliTransport, SessionRef, SharedTransport, parse_list};
use babysit_app_core::ui;
use babysit_app_core::ui::script::Script;
use clap::{Parser, Subcommand};
use gpui_kit::*;

use crate::plugins::{self, PluginStore};
use crate::window::{self, WindowView};
use crate::{sigterm, update, window_state};
use babysit_app_core::engine::{self, Connection, Engine, StateFile};

#[derive(Parser)]
#[command(
    name = "babysit-app",
    version,
    about = "Native client for pi RPC sessions under babysit",
    after_help = crate::cli::HELP
)]
struct Cli {
    /// babysit host of `--session`: `local`, an SSH destination or `ts://<name>`.
    #[arg(long, default_value = "local", requires = "session")]
    host: String,
    /// Open this babysit session once the first session list arrives, with
    /// the kind of its row (deck sessions get full control, others are
    /// read-only; a session not in the list opens as a read-only process).
    /// Without it the deck opens with the session list only.
    #[arg(long)]
    session: Option<String>,
    /// Luau file with the UI components to replace (default:
    /// ~/.config/babysit-app/plugins; it need not exist).
    #[arg(long)]
    ui: Option<PathBuf>,
    #[command(flatten)]
    global: crate::cli::Global,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Control(crate::cli::Control),
    /// Update Babysit.app from the latest GitHub release: download, verify
    /// (Developer ID team, notarization, version), replace the bundle and
    /// reopen it when it runs. Exit status with --check: 0 up to date, 1 an
    /// update is available; 2 on errors.
    Update {
        /// Only compare the installed and the latest version.
        #[arg(long)]
        check: bool,
        /// The bundle to update (default: the bundle this executable is in,
        /// else /Applications/Babysit.app, else ~/Applications/Babysit.app).
        #[arg(long)]
        app: Option<PathBuf>,
        /// Do not quit and reopen a running app; it uses the update
        /// from its next start.
        #[arg(long)]
        no_restart: bool,
    },
    /// What a plugin asks for on an iPhone or iPad that runs this Mac's
    /// plugins (`app.exec`, `app.fetch`, `app.fs`): reads the request from
    /// stdin as JSON, does it, and prints the reply.
    PluginRequest,
    /// Tools for UI plugins.
    Ui {
        #[command(subcommand)]
        command: UiCommand,
    },
}

#[derive(Subcommand)]
enum UiCommand {
    /// Load plugins (a folder of them, or one) and report what fails. Exit
    /// status 1 when one does.
    Check { file: PathBuf },
    /// Print the built-in components (Luau).
    Default,
    /// Print the plugin API's types, a plugins file for editors
    /// (`luau-lsp`).
    Types,
    /// Render the UI to a PNG without a window: against a recorded
    /// session's output (`--fixture`, pi's or Claude's, see `--agent`), or against the real babysit hosts as the
    /// app would show them now (`--live`).
    Render {
        /// The plugins, a folder of them or one (default: the built-in UI
        /// alone).
        file: Option<PathBuf>,
        /// Raw session output (`babysit log --raw`), JSONL.
        #[arg(long, required_unless_present = "live", conflicts_with = "live")]
        fixture: Option<PathBuf>,
        /// Session list for `$.sessions` (`babysit list --all-hosts --json`).
        #[arg(long, conflicts_with = "live")]
        sessions: Option<PathBuf>,
        /// The agent whose output `--fixture` is: `pi` (RPC records) or
        /// `claude` (Claude Code's stream-json).
        #[arg(long, default_value = "pi", value_parser = ["pi", "claude"], conflicts_with = "live")]
        agent: String,
        /// Read the session list (and `--session`) from babysit, with the
        /// app's saved filter, and render once it has loaded.
        #[arg(long)]
        live: bool,
        /// With `--live`: open this session first, as `HOST/ID` (`local/ID`,
        /// `ts://name/ID`). Always read-only: `--live` never writes to a
        /// session (deck sessions are replayed from their output).
        #[arg(long, requires = "live")]
        session: Option<String>,
        /// With `--live`: give up waiting for the data after this many seconds.
        #[arg(long, default_value_t = 30)]
        wait: u64,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 900.)]
        width: f32,
        #[arg(long, default_value_t = 800.)]
        height: f32,
        /// The text size in points, as View > Make Text Bigger sets it (10
        /// to 20); not the app's saved one.
        #[arg(long, default_value_t = 13, value_parser = clap::value_parser!(u16).range(10..=20))]
        text_size: u16,
    },
}

pub fn main() -> ExitCode {
    let matches =
        crate::cli::with_grouped_help(<Cli as clap::CommandFactory>::command()).get_matches();
    let cli =
        <Cli as clap::FromArgMatches>::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let json = cli.global.json;
    let result = match cli.command {
        Some(Command::Control(command)) => Ok(crate::cli::run(command, &cli.global)),
        Some(Command::Update {
            check,
            app,
            no_restart,
        }) => Ok(ExitCode::from(update::cli(
            check,
            app.as_deref(),
            no_restart,
            json,
        ))),
        Some(Command::PluginRequest) => {
            // `babysit serve` may have launchd's `PATH`.
            adopt_login_shell_path();
            let mut text = Vec::new();
            std::io::Read::read_to_end(&mut std::io::stdin(), &mut text)
                .map(|_| {
                    println!("{}", ui::script::serve_request(&text));
                    ExitCode::SUCCESS
                })
                .map_err(Into::into)
        }
        Some(Command::Ui {
            command: UiCommand::Check { file },
        }) => ui_check(&file, json),
        Some(Command::Ui {
            command: UiCommand::Default,
        }) => {
            print!("{}", ui::script::DEFAULT_SCRIPT);
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Ui {
            command: UiCommand::Types,
        }) => {
            print!("{}", ui::luau_types());
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Ui {
            command:
                UiCommand::Render {
                    file,
                    fixture,
                    sessions,
                    agent,
                    live,
                    session,
                    wait,
                    out,
                    width,
                    height,
                    text_size,
                },
        }) => install_plugins(file.as_deref(), live)
            .and_then(|()| {
                let uses = ui::DataUses::ALL;
                let (data, header) = if live {
                    live_data(session.as_deref(), Duration::from_secs(wait), uses)?
                } else {
                    let fixture = fixture.expect("clap requires --fixture without --live");
                    let data = fixture_data(&fixture, sessions.as_deref(), &agent, uses)?;
                    (data, engine::SessionHeader::default())
                };
                ui_render(data, header, &out, (width, height), text_size)
            })
            .map(|()| ExitCode::SUCCESS),
        None => {
            let preselect = cli.session.map(|id| SessionRef::new(cli.host, id));
            // One app at a time: a second start hands over to the first.
            let path = plugins::config_dir().join(control::SOCKET_NAME);
            let listener = match control::bind_or_connect(&path) {
                Ok(control::Bound::Running(mut app)) => {
                    // A running app that does not answer (hung) must not
                    // hang this start with it.
                    if let Err(e) = app.set_read_timeout(Some(Duration::from_secs(5))) {
                        eprintln!("babysit-app: control socket: {e}");
                    }
                    return match app.call(control::protocol::Call::Activate { session: preselect })
                    {
                        Ok(Ok(_)) => ExitCode::SUCCESS,
                        Ok(Err(e)) => {
                            eprintln!("babysit-app: the running app: {e}");
                            ExitCode::FAILURE
                        }
                        Err(e) => {
                            eprintln!("babysit-app: the running app did not answer: {e}");
                            ExitCode::FAILURE
                        }
                    };
                }
                Ok(control::Bound::Listening(listener)) => Some(listener),
                Err(e) => {
                    eprintln!("babysit-app: no control socket at {}: {e}", path.display());
                    None
                }
            };
            run_window(preselect, cli.ui, listener);
            Ok(ExitCode::SUCCESS)
        }
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("babysit-app: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn ui_check(path: &Path, as_json: bool) -> Result<ExitCode> {
    let errors: Vec<String> = load_plugins(Some(path), false)?
        .problems()
        .iter()
        .map(ToString::to_string)
        .collect();
    if as_json {
        let out = serde_json::json!({ "ok": errors.is_empty(), "errors": errors });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else if errors.is_empty() {
        println!("ok");
    } else {
        println!("{}", errors.join("\n"));
    }
    Ok(if errors.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn run_window(
    preselect: Option<SessionRef>,
    ui_path: Option<PathBuf>,
    control: Option<control::Listener>,
) {
    crate::syntax::preload();
    adopt_login_shell_path();
    let store = PluginStore::load(ui_path.unwrap_or_else(plugins::default_ui_path), true);
    if !store.errors.is_empty() {
        eprintln!(
            "babysit-app: {} has plugins with errors (see {})",
            store.path.display(),
            store.status_path().display()
        );
    }
    // SIGTERM (`babysit-app update`, `kill`) quits as Quit does, so the quit
    // handlers below run. Installed before the app runs: a SIGTERM that
    // comes earlier waits for it.
    let (sigterm_tx, sigterm_rx) = futures::channel::oneshot::channel::<()>();
    if let Err(e) = sigterm::on_sigterm(move || {
        let _ = sigterm_tx.send(());
    }) {
        eprintln!("babysit-app: SIGTERM will not quit cleanly: {e}");
    }
    let app = gpui_kit::application().with_assets(gpui_kit::assets::Assets);
    // `babysit://` links (the bundle declares the scheme). Registered before
    // `run`: a URL that launches the app can arrive before it finishes
    // launching. The channel holds URLs until the window exists.
    let (url_tx, mut url_rx) = futures::channel::mpsc::unbounded::<String>();
    app.on_open_urls(move |urls| {
        for url in urls {
            let _ = url_tx.unbounded_send(url);
        }
    });
    // A second start of the app brings the window forward (see
    // `control`).
    let (activate_tx, mut activate_rx) = futures::channel::mpsc::unbounded::<()>();
    // The control socket's questions for the window (`view`,
    // `screenshot`).
    let (query_tx, mut query_rx) = futures::channel::mpsc::unbounded::<(
        control::protocol::WindowQuery,
        control::WindowReply,
    )>();
    let control_path = control.as_ref().map(|l| l.path().to_owned());
    app.run(move |cx| {
        gpui_kit::init(cx);
        window::bind_keys(cx);
        cx.on_action(|_: &window::Quit, cx| cx.quit());
        // The menus, with the New Session key (bound here, so
        // macOS shows it); the window sets them again on a reload.
        window::set_menus(&window::empty_window(), cx);
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        let cli = CliTransport::new();
        // Attach processes do not end with the app on their own.
        let on_quit = cli.clone();
        cx.on_app_quit(move |_| {
            on_quit.kill_attached();
            // The next start binds it again.
            if let Some(path) = &control_path {
                let _ = std::fs::remove_file(path);
            }
            async {}
        })
        .detach();
        cx.spawn(async move |cx| {
            if sigterm_rx.await.is_ok() {
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        let transport = SharedTransport::new(cli);

        let first_errors = store.errors.clone();
        let window_path = window_state::path();
        let saved = window_state::load(&window_path, cx);
        let window_bounds = saved.bounds.unwrap_or_else(|| {
            WindowBounds::Windowed(Bounds::centered(None, size(px(1200.), px(820.)), cx))
        });
        let saved_widths = saved.widths;
        // An older app kept the settings in `settings.json`, and the text
        // size in `window.json` before that: the engine takes them once.
        let legacy_text_size = window_state::take_text_size(&window_path);
        let legacy_settings = crate::settings::legacy(&crate::settings::path(), legacy_text_size);
        let (platform, platform_requests) = crate::platform::AppPlatform::new(false);
        let engine_platform: engine::SharedPlatform = platform.clone();
        let opening = gpui_kit::open_window(
            WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("Babysit".into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(18.), px(18.))),
                }),
                window_background: WindowBackgroundAppearance::Blurred,
                window_min_size: Some(size(px(640.), px(400.))),
                window_bounds: Some(window_bounds),
                ..Default::default()
            },
            cx,
            move |window, cx| {
                cx.new(|cx| {
                    let dir = plugins::config_dir();
                    let engine = Engine::spawn_with(
                        transport,
                        engine::Options {
                            platform: Some(engine_platform),
                            legacy_settings,
                            state: Some(StateFile::read_write(dir.join("state.json"))),
                            store: Some(dir.join("store")),
                            observe_only: false,
                            preview: false,
                        },
                    );
                    if let Some(listener) = control {
                        let query_tx = query_tx.clone();
                        listener.serve(
                            engine.clone(),
                            control::Hooks {
                                activate: Box::new(move || {
                                    let _ = activate_tx.unbounded_send(());
                                }),
                                // Answered on the window's thread (or,
                                // the window gone, the sender dropped:
                                // `no window`).
                                window: Some(Box::new(move |query, reply| {
                                    let _ = query_tx.unbounded_send((query, reply));
                                })),
                            },
                        );
                    }
                    let mut v = WindowView::new(Some(engine), window, cx);
                    v.serve_platform(platform_requests, cx);
                    if !first_errors.is_empty() {
                        v.set_ui_errors(first_errors, cx);
                    }
                    match preselect {
                        Some(session) => v.open_session(session, cx),
                        None => v.restore_session(cx),
                    }
                    // Remember where the window is and the widths of
                    // resizable containers for the next start.
                    v.keep_window_state(window_path, saved_widths);
                    cx.observe_window_bounds(window, |v: &mut WindowView, window, cx| {
                        v.window_bounds_changed(window, cx);
                    })
                    .detach();
                    v
                })
            },
        );
        cx.spawn(async move |cx| {
            let (handle, view) = opening.await?;
            // Each `babysit://open` link opens its session, like a click
            // on its row, and brings the window forward. It comes from
            // outside any session's view: `local` is this machine.
            {
                let view = view.clone();
                cx.spawn(async move |cx| {
                    use futures::StreamExt as _;
                    while let Some(url) = url_rx.next().await {
                        let session = match link::parse(&url) {
                            Ok(link::Link::Open(session)) => session,
                            Err(e) => {
                                eprintln!("babysit-app: ignoring URL {url}: {e}");
                                continue;
                            }
                        };
                        let view = view.clone();
                        let opened = cx.update_window(handle, move |_, window, cx| {
                            view.update(cx, |v, cx| v.open_link(session, false, cx));
                            cx.activate(true);
                            window.activate_window();
                        });
                        if opened.is_err() {
                            break; // window closed
                        }
                    }
                })
                .detach();
            }
            {
                let view = view.clone();
                cx.spawn(async move |cx| {
                    use futures::StreamExt as _;
                    while let Some((query, reply)) = query_rx.next().await {
                        let view = view.clone();
                        let answered = cx.update_window(handle, move |_, window, cx| {
                            let _ = reply.send(crate::inspect::answer(&view, query, window, cx));
                        });
                        if answered.is_err() {
                            break; // window closed
                        }
                    }
                })
                .detach();
            }
            cx.spawn(async move |cx| {
                use futures::StreamExt as _;
                while activate_rx.next().await.is_some() {
                    let shown = cx.update_window(handle, |_, window, cx| {
                        cx.activate(true);
                        window.activate_window();
                    });
                    if shown.is_err() {
                        break; // window closed
                    }
                }
            })
            .detach();
            // Updates, only when running from a release app bundle
            // (elsewhere Check for Updates… stays disabled).
            let (tx, mut rx) = futures::channel::mpsc::unbounded::<update::Report>();
            #[cfg_attr(not(feature = "driver"), allow(unused_mut))]
            let mut updates = update::Bundle::running().map(|bundle| {
                let path = bundle.path.clone();
                let tx = tx.clone();
                let checker = update::spawn(bundle, move |report| {
                    let _ = tx.unbounded_send(report);
                });
                (path, checker)
            });
            // Scripted checks of the update toast and menu items
            // (`--features driver` only): `BABYSIT_APP_DRIVER_UPDATE=<X.Y.Z>`
            // offers a fake version X.Y.Z whose staged app and bundle do not
            // exist, so Restart to Update fails without installing or
            // restarting anything; Check for Updates… then reports, after a
            // second, what `BABYSIT_APP_DRIVER_UPDATE_CHECK` says: `up_to_date`
            // (the default), `failed`, or a version to offer. With a value
            // that is no version (`0`) nothing is offered at launch.
            #[cfg(feature = "driver")]
            if let Ok(offer) = std::env::var("BABYSIT_APP_DRIVER_UPDATE") {
                let dir = std::env::temp_dir()
                    .join(format!("babysit-app-driver-update-{}", std::process::id()))
                    .join("missing");
                let fake = |version: update::Version| update::Staged {
                    version,
                    app: dir.join("staged/Babysit.app"),
                };
                let (checker, requests) = update::Checker::channel();
                let answer = std::env::var("BABYSIT_APP_DRIVER_UPDATE_CHECK").unwrap_or_default();
                let report = match answer.as_str() {
                    "failed" => update::Report::Failed("driver: the check failed".into()),
                    v => match update::Version::parse(v) {
                        Some(v) => update::Report::Ready(fake(v)),
                        None => update::Report::UpToDate {
                            version: env!("CARGO_PKG_VERSION").into(),
                        },
                    },
                };
                let answers = tx.clone();
                std::thread::spawn(move || {
                    while let Ok(r) = requests.recv() {
                        if r == update::Request::CheckNow {
                            std::thread::sleep(Duration::from_secs(1));
                            let _ = answers.unbounded_send(report.clone());
                        }
                    }
                });
                if let Some(version) = update::Version::parse(&offer) {
                    let _ = tx.unbounded_send(update::Report::Ready(fake(version)));
                }
                updates = Some((dir.join("Babysit.app"), checker));
            }
            drop(tx);
            if let Some((path, checker)) = updates {
                platform.set_checker(checker.clone());
                // Activating the window checks again after a long gap. A
                // closed window is noticed below.
                let _ = cx.update_window(handle, {
                    let view = view.clone();
                    move |_, _, cx| view.update(cx, |v, cx| v.watch_updates(path, checker, cx))
                });
                // Driver only: `BABYSIT_APP_DRIVER_CHECK_NOW=1` runs Check for
                // Updates… two seconds after launch, as the menu item does
                // (the driver cannot open native menus).
                #[cfg(feature = "driver")]
                if std::env::var("BABYSIT_APP_DRIVER_CHECK_NOW").is_ok_and(|v| v == "1") {
                    cx.spawn(async move |cx| {
                        cx.background_executor().timer(Duration::from_secs(2)).await;
                        let _ = cx.update_window(handle, |_, window, cx| {
                            window.dispatch_action(Box::new(window::CheckForUpdates), cx)
                        });
                    })
                    .detach();
                }
                let view = view.clone();
                cx.spawn(async move |cx| {
                    use futures::StreamExt as _;
                    while let Some(report) = rx.next().await {
                        let view = view.clone();
                        let shown = cx.update_window(handle, move |_, _, cx| {
                            view.update(cx, |v, _| v.update_reported(report))
                        });
                        if shown.is_err() {
                            break;
                        }
                    }
                })
                .detach();
            }
            // Hot reload of the UI file.
            let mut store = store;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let off = view.read_with(cx, |v, _| v.plugins_off());
                let turned = off.is_some_and(|off| store.set_off(off));
                if !store.poll() && !turned {
                    continue;
                }
                let errors = store.errors.clone();
                let plugins = store.items.clone();
                let view = view.clone();
                let result = cx.update_window(handle, move |_, window, cx| {
                    // The plugins that run, with what is wrong now.
                    view.update(cx, |v, cx| {
                        v.set_ui_plugins(plugins);
                        v.plugins_changed(errors, window, cx)
                    })
                });
                if result.is_err() {
                    break; // window closed
                }
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    });
}

/// Started from Finder or the Dock (Babysit.app), the app gets launchd's
/// minimal `PATH`, so `babysit` (Homebrew) and the `pi` it starts are not
/// found. When `babysit` is not on `PATH` and `BABYSIT_APP_BABYSIT` is unset, take
/// `PATH` from the user's login shell, as a terminal would have it.
fn adopt_login_shell_path() {
    if std::env::var_os(CliTransport::ENV_OVERRIDE).is_some() || on_path("babysit") {
        return;
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_owned());
    match login_shell_path(&shell) {
        // SAFETY: called at startup, before the engine thread or any other
        // thread that reads the environment is started.
        Some(path) => unsafe { std::env::set_var("PATH", path) },
        None => eprintln!("babysit-app: babysit is not on PATH and {shell} did not report one"),
    }
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// `PATH` as `shell` sets it for an interactive login (rc files included),
/// read between markers so output printed by rc files is ignored. Gives up
/// after five seconds.
fn login_shell_path(shell: &str) -> Option<String> {
    use std::io::Read as _;
    const START: &str = "__BABYSIT_APP_PATH_START__";
    const END: &str = "__BABYSIT_APP_PATH_END__";
    let mut child = std::process::Command::new(shell)
        .args([
            "-l",
            "-i",
            "-c",
            &format!("printf '{START}%s{END}' \"$PATH\""),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    // Read on another thread so rc output larger than the pipe buffer cannot
    // stall the shell; the marker is all that is needed, so stop reading at it
    // (a background job started by an rc file may hold the pipe open).
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
            if out.windows(END.len()).any(|w| w == END.as_bytes()) {
                break;
            }
        }
        let _ = tx.send(String::from_utf8_lossy(&out).into_owned());
    });
    let out = rx.recv_timeout(Duration::from_secs(5));
    // The shell has printed PATH (or failed, or timed out); it is not needed
    // any more either way.
    let _ = child.kill();
    let _ = child.wait();
    let out = out.ok()?;
    let start = out.find(START)? + START.len();
    let end = out[start..].find(END)? + start;
    Some(out[start..end].to_owned()).filter(|p| !p.is_empty())
}

/// Polls a task the executor already ran to completion.
fn ready<T: 'static>(task: Task<T>) -> Result<T> {
    use std::future::Future as _;
    let mut task = std::pin::pin!(task);
    match task
        .as_mut()
        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    {
        std::task::Poll::Ready(v) => Ok(v),
        std::task::Poll::Pending => bail!("window did not open"),
    }
}

/// The data model for a recorded session (`ui render --fixture`), with the
/// optional fields in `uses`.
fn fixture_data(
    fixture: &Path,
    sessions: Option<&Path>,
    agent: &str,
    uses: ui::DataUses,
) -> Result<serde_json::Value> {
    let bytes = std::fs::read(fixture).with_context(|| format!("reading {}", fixture.display()))?;
    // A recorded session, shown as a controlled top-level agent's.
    let agent = if agent == "claude" {
        AgentId::Claude
    } else {
        AgentId::Pi
    };
    let class = babysit_app_core::agent::SessionClass::Agent {
        agent,
        access: babysit_app_core::agent::Access::Control,
        child: false,
    };
    let mut transcript = Transcript::for_agent(agent);
    let mut framer = Framer::new(0);
    for frame in framer.push(&bytes) {
        transcript.apply_line(&frame.bytes);
    }
    let connection = Connection {
        host: "fixture".into(),
        id: fixture
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        class,
        // pi's controlled sessions are attached; Claude's take keyed sends.
        control: agent == AgentId::Pi,
        keyed: agent == AgentId::Claude,
        state: ConnState::Live,
        offset: framer.offset(),
        catch_up: None,
        note: None,
    };
    let session_rows = match sessions {
        Some(p) => Some(parse_list(
            &std::fs::read(p).with_context(|| format!("reading {}", p.display()))?,
        )?),
        None => None,
    };
    Ok(engine::render_data(
        connection,
        transcript,
        session_rows,
        uses,
    ))
}

/// The data model the app would show now (`ui render --live`): an engine on
/// the real babysit hosts with the saved filter, `session` opened, once
/// every host's list and the session have loaded; with the optional fields
/// in `uses`. The engine only observes: it never writes to, starts, stops
/// or renames a session (a deck session is replayed from its output
/// instead of attached).
fn live_data(
    session: Option<&str>,
    wait: Duration,
    uses: ui::DataUses,
) -> Result<(serde_json::Value, engine::SessionHeader)> {
    use babysit_app_core::engine::protocol::{Action, Event, Method};
    let session = session
        .map(|s| {
            s.rsplit_once('/')
                .map(|(host, id)| SessionRef::new(host, id))
                .with_context(|| format!("--session {s}: expected HOST/ID"))
        })
        .transpose()?;
    let cli = CliTransport::new();
    let state = plugins::state_path();
    // Read-only: rendering must not change the app's saved state (e.g. the
    // last session when `--session` is given). No store: what it renders
    // is what the hosts say now, not what the app kept, and it must not
    // write the app's store.
    let engine = Engine::spawn_with(
        SharedTransport::new(cli.clone()),
        engine::Options {
            state: Some(StateFile::read_only(state)),
            store: None,
            observe_only: true,
            // `$.actions` as the app would have them: what only observing
            // refuses draws enabled (Stop, New Session, Rename).
            preview: true,
            ..Default::default()
        },
    );
    engine.set_uses(uses);
    // Readiness comes from the typed header of the events, never from `$`.
    let mut events = engine.subscribe();
    let result = (|| {
        let block = |m: Method| futures::executor::block_on(engine.call(m));
        if let Some(s) = &session {
            block(Method::Action(Action::OpenSession {
                host: s.host.clone(),
                id: s.id.clone(),
            }))
            .map_err(anyhow::Error::msg)?;
        }
        let script = ui::script::current();
        let mut groups = Vec::new();
        let deadline = std::time::Instant::now() + wait;
        let mut header = engine::SessionHeader::default();
        loop {
            while let Ok(event) = events.try_recv() {
                header = match event {
                    Event::Snapshot { header, .. } | Event::Patch { header, .. } => header,
                };
            }
            let opened =
                session.is_none() || (header.session == session && header.status.settled());
            if header.list_loaded && opened {
                // Let a live stream deliver what is already buffered.
                std::thread::sleep(Duration::from_millis(500));
                let data = block(Method::State {
                    uses: Some(uses),
                    min_rev: None,
                    session: None,
                })
                .map(|mut r| r["value"].take())
                .map_err(anyhow::Error::msg)?;
                // As the window does: what the plugins name can depend on it.
                let data = std::rc::Rc::new(data);
                let named = script.session_groups(&data);
                script.release_data();
                if *named != groups {
                    groups = (*named).clone();
                    block(Method::Action(Action::SetSessionGroups {
                        groups: groups.clone(),
                    }))
                    .map_err(anyhow::Error::msg)?;
                    continue;
                }
                let data = std::rc::Rc::unwrap_or_clone(data);
                // The header of that state (its notices show as toasts).
                while let Ok(event) = events.try_recv() {
                    header = match event {
                        Event::Snapshot { header, .. } | Event::Patch { header, .. } => header,
                    };
                }
                // The ended sessions the filter shows are read after the
                // list (see `$.deck.ended_loading`).
                if data["deck"]["ended_loading"] != true {
                    return Ok((data, header));
                }
            }
            if std::time::Instant::now() >= deadline {
                bail!(
                    "data not loaded after {wait:?} (list loaded: {}, session: {})",
                    header.list_loaded,
                    header.status.as_str()
                );
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    })();
    cli.kill_attached();
    result
}

/// The UI with the plugins at `path` (`None`: the built-in one).
fn install_plugins(path: Option<&Path>, live: bool) -> Result<()> {
    let script = load_plugins(path, live)?;
    if let Some(p) = script.problems().first() {
        bail!("{p}");
    }
    ui::script::install(std::rc::Rc::new(script));
    Ok(())
}

/// Loads them; with the values they saved (`live`), which stay as they are.
fn load_plugins(path: Option<&Path>, live: bool) -> Result<Script> {
    let plugins = match path {
        Some(p) if !p.exists() => bail!("no plugin at {}", p.display()),
        Some(p) => ui::script::read_plugins(p),
        None => Vec::new(),
    };
    Ok(if live {
        plugins::read_only_script(&plugins, path)
    } else {
        Script::load(&plugins, None)
    })
}

/// Renders `data` (with the engine's `header` of it)
/// offscreen to `out`, with text of `text_size` points.
fn ui_render(
    data: serde_json::Value,
    mut header: engine::SessionHeader,
    out: &Path,
    (width, height): (f32, f32),
    text_size: u16,
) -> Result<()> {
    // The window's width in `$.view` goes by the header's size.
    header.app.settings.text_size = text_size;
    let mut cx = HeadlessAppContext::with_platform(
        gpui_kit::platform::current_platform(true).text_system(),
        Arc::new(gpui_kit::assets::Assets),
        gpui_kit::platform::current_headless_renderer,
    );
    cx.update(gpui_kit::init);
    cx.update(|cx| crate::style::set_text_size(crate::style::TextSize(text_size.into()), cx));
    let opening = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Default::default(),
                    size: size(px(width), px(height)),
                })),
                focus: false,
                show: false,
                ..Default::default()
            },
            cx,
            move |window, cx| {
                cx.new(|cx| {
                    let mut v = WindowView::new(None, window, cx);
                    v.show_data(data, header, window, cx);
                    v
                })
            },
        )
    });
    cx.run_until_parked();
    let (handle, _) = ready(opening)??;
    use gpui_kit::test::TestWindowExt as _;
    // A few frames let the list measure its items and settle at the tail.
    for _ in 0..4 {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))?;
        cx.run_until_parked();
    }
    let image = cx
        .capture_screenshot(handle)
        .context("offscreen rendering")?;
    image
        .save(out)
        .with_context(|| format!("writing {}", out.display()))?;
    eprintln!(
        "wrote {} ({}x{} px)",
        out.display(),
        image.width(),
        image.height()
    );
    Ok(())
}
