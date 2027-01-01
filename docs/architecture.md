# Architecture

## Pieces

```
            babysit (local, SSH, ts://host via babysit serve)
                 ▲  list / events / run / attach / log / kill
                 │  (Transport)
┌────────────────┴─────────────────┐
│ engine (babysit-app-core, no GPUI)   │  all state and behavior
└────────────────┬─────────────────┘
                 │  EngineHandle (in-process): state, action, uses; subscribe
        ┌────────┴────────┐
   window (GPUI)    control socket (JSON Lines) ◀── CLI, agents
```

babysit owns session state: every host's babysit serves its own sessions
(list and changes, output, actions), and the app connects to each host and
draws: the app is babysit's UI. Agents observe and control sessions with the
babysit CLI directly. What only the app has (which session is open, its
sheets, its outbox) agents reach through the running app's control socket
(`control`, see [control.md](control.md)), which shares the window's
engine: one selection for the human and the agents. There is no headless
mode. What
is the app's own (how sessions become transcripts and how they look) agents
check with `ui check` and `ui render`, which renders recorded data or, with
`--live`, what the app would show now on the real hosts (see
[plugins.md](plugins.md)).

- **`crates/babysit-app-core`**: everything that is not drawing.
  - `transport`: the `Transport` trait and its two implementations, which
    send the same `babysit` arguments (`transport::args`). Every remote
    operation is a `babysit` command, so local, SSH and tailnet hosts work
    the same. `CliTransport` (macOS) runs the `babysit` CLI. Each
    `babysit` process leads its own process group and is stopped with it
    (SIGTERM, then SIGKILL after 0.5 s), so the helper babysit starts for
    a tailnet host does not outlive it. Once babysit itself was reaped, its
    group is signalled only when a helper was left in it then (its id may
    be another group's once it has no members). Its errors name the
    subcommand (`babysit kill failed …`). A stream (`attach`, `log`,
    `events`) reports at its end whether it failed
    (`StreamGuard::finish`): for the CLI, whether its process failed, with
    the end of its stderr. `write_file` (`babysit put`) feeds a file to
    babysit's stdin, which takes its end for the end of the file: a file
    that fails to read stops babysit (its group, or the tailnet
    connection) before its stdin closes, so a cut file never passes for a
    whole one.
    `TailnetTransport` (for iOS, where no process can be started) speaks
    babysit's exec protocol to `babysit serve` on tailnet hosts
    (`ts://<name>`, TCP port 7447) over the operating system's Tailscale:
    a JSON header line with the arguments, then length-prefixed frames for
    stdin, stdout, stderr (zstd-compressed when asked), the exit code and
    pings (every 3 s; it gives up after 10 s of silence, not counting the
    time a stream's output waits for its reader to take it). A dial left
    unanswered gets another alongside it every 2 s (two wait at most, the
    oldest is dropped), and the waiting ones are replaced by a new one at
    once when the network path changes (`TailnetTransport::network_changed`,
    called by the iOS window); the first to connect is used, a refused one fails at
    once, and connecting gives up after 10 s (since the last change).
    Short calls and
    uploads (`write_file`, without the short calls' time limit) run on the
    caller's executor; `attach`, `log` and `events` run their
    connection on a thread of their own, streamed through pipes, and end
    when their guard is dropped. `send_keyed` (`babysit send --key
    --json`, the outbox's send) reads babysit's outcome from stdout on
    either transport, whether it exited 0 or 1 (`KeyedSend`); no JSON
    (the call failed in transport or timed out) or a usage error (a
    babysit without `--key`) is an error. It cannot list hosts by itself:
    `Transport::hosts` gets the hosts known so far, asks them all at once
    (`babysit hosts --json`) and takes the first answer, learning their
    addresses and whether Tailscale has them online (a known host the
    answer does not name is not known to be either); until then a host is dialed by its MagicDNS name
    `babysit-<name>`. Only tailnet addresses are learned (100.64.0.0/10,
    fd7a:115c:a1e0::/48). When a learned address fails or goes unanswered
    (the node may have another one now), the name is dialed too, and where
    it connects is dialed from then on. The iOS app keeps the learned
    addresses in `tailnet-addresses.json` in its configuration directory
    (`TailnetTransport::with_address_file`, written on a thread of its
    own), so a start dials them at once.
    `tests/tailnet_live.rs` checks it read-only against a real host when
    `BABYSIT_APP_TAILNET_HOST` is set.
  - `engine`: owns the session list, the open session, its transcript,
    filters, notices and the actions, and builds the data model (`$`). It
    runs on its own thread with a single-threaded executor. By concern:
    `handle` (`EngineHandle` and the thread), `list` (the session list,
    hosts and their watchers, filter, collapsed hosts, `state.json`),
    `open` (the open session: its connection, driver, transcript and the
    state of its kind: commands for a controlled deck session, the replay
    history for a read-only transcript, Log and Screen for a process),
    `actions` (Stop, New, Rename, busy, notices), `outbox` (prompts and
    dialog answers on their way to deck sessions, see The outbox below),
    `data` (`$`) and `publish` (patches) and `stale` (how old a
    disconnected transcript and list are), `store` (what is kept on
    disk between runs, see The store below) and `mirror` (the sources of
    the transcripts of the sessions opened last, in the store, see
    Mirrors below). `$` is serialized from typed structs, and the
    data model schema (`ui::data`) is made of the same types, so the two
    cannot differ. An action that fails says why in `$.deck.notices` (as
    does a command the app could not send to the open session), which the
    window shows as toasts; the open session's connection state is its
    header's (`$.session.status_text`, `$.session.connection_note`), and
    only its exit is a notice in its transcript, besides pi's own.
    `guard` decides whether each action can run now, from the engine's
    state alone (a transport, not busy, the open session's agent taking
    it, a connection that takes it, a waiting dialog, outbox entries,
    not an engine that only observes), one guard per kind of action. The
    same guard makes `$.actions.<name>` (`enabled`, `reason`) and the
    refusal of an action that cannot run, with that reason as its
    error, after the check that it names the open session; handlers
    check only their arguments. `$.actions` is the one answer to whether
    an action can run: the window disables an element or a key whose
    action it refuses whatever the component says (a component can
    narrow it, never widen it), and `view` reports the same
    (`ActionSpec::refusal`). A preview engine (`Options::preview`, `ui
    render`) says what the app's engine would allow: it leaves out what
    it refuses only for lacking a transport, a driver or the right to
    write, and still refuses all of it when asked to run;
    every engine test but a preview's checks each action's outcome against its guard.
  - `engine::protocol`: the in-process API of `EngineHandle`: requests
    (`state`, `action`, `uses`), each with one response, and the events of
    `EngineHandle::subscribe`. A subscription gets a snapshot,
    then patches, each with the typed `SessionHeader` of its revision (the
    open session, its status, whether the list has loaded, its title, how
    far earlier output moved the transcript,
    whether earlier output can be loaded, the engine's notices, and every
    session the hosts list, which `$` has only filtered): what the
    window acts on (and `ui render --live`, which waits for the list and
    the session to load), so neither reads `$` by fixed paths. A patch can
    carry only a new header (the listed sessions changed, `$` did not). Patches are
    `set` for a changed key, `splice` for the long lists
    (transcript items, sessions, log lines). Patches are coalesced (at most
    about 30 per second). They are built from what changed, not by
    rebuilding and diffing all of `$`: the session list and filter only
    when the list, filter, hosts, selection or pending Stop changed, and
    only the transcript items the reducer changed (each item has a
    revision), with
    the same result as the full diff (checked in every engine test, as is
    the header against the `$` it comes with and the list).
    `$.all_sessions` can be thousands of rows: only the rows that changed
    are classified, placed and built, and each run of them is a `splice` of
    its own (so a switch sends two rows, not those between them).
    `uses` names the large raw fields a client reads; the others are left
    out of its `$`. The window reads all of them, since a plugin may read
    any, but `all_sessions`: only while a plugin that runs names it, read
    it, or says which sessions the list shows
    (`Script::needs_all_sessions`); `Script::judge` then asks the plugins
    again only about the rows whose patches came. Each
    client (an `EngineHandle` and its clones; `EngineHandle::client` makes
    another) has its own: `$` is published once for each set of fields its
    subscribers read, each with its own cache, so the window alone costs
    what it did before there were other clients. Revisions are the
    engine's: every subscriber gets every revision (an empty patch when its
    fields did not change). Every request names its `Actor` (the human at
    the window, or an agent by the name it gave the control socket); each
    revision lists who took the actions in it, and an agent's action that
    changes what the human sees (opening a session or a sheet, starting,
    stopping or renaming a session or host, a prompt, an interrupt) shows
    an info notice `<agent>: <what it did>` once it succeeds (`engine::actor`).
  - `control`: the control socket, `~/.config/babysit-app/control.sock`
    (folder 0700, socket 0600, peers of another uid dropped; no TCP, none
    on iOS): other processes (the CLI, agents) act on and ask the running
    app's engine over JSON Lines ([control.md](control.md)). Each
    connection is an engine client of its own, served on a thread of its
    own through `EngineHandle`, so its actions take the window's path and
    guards. A second start of the app finds the first on the socket and
    hands its `--session` over (`activate`, which also brings the window
    forward), then ends.
  - `agent`: agent backends (see Agent backends below): what the engine
    and the view need to know about the coding agent a session runs,
    behind one closed enum (`AgentId`). `transcript`: the transcript every
    agent's session shows (items, their keys and revisions, notices) and
    its data model (`transcript::data`). `update`: what the drivers report
    to the engine (`Update`, made from the generic `driver::Event`s).
  - `pi`: what the app knows about `pi --mode rpc` sessions, the first
    backend: `pi::detect` (how a session is recognised as pi's), `pi::agent`
    (pi as a backend: capabilities, command encoding, what the engine
    needs to know about a line), `pi::rpc` (the tolerant pi RPC record
    types and command builders, the pi wire protocol, unrelated to
    `engine::protocol`), `pi::sync` (opening a deck session that runs),
    `pi::reducer` (turns pi RPC records into transcript items, and pi's
    extension dialogs; pure and tested against recorded sessions),
    `pi::state` (what only a pi transcript keeps: the status line's data,
    extension state, the queue) and `pi::stats` (pi's footer status line),
    and `pi::TRANSCRIPT_SKIP` (the lines a pi transcript leaves out). `tail` reads output from its end,
    loads earlier output and follows it, for every kind (it knows no
    agent's format: see Agent formats below), and replays read-only
    sessions (transcripts and process logs); `watch` keeps the session
    list current.
  - `ui`: the UI without GPUI. `default.luau` is every screen, written as
    a plugin; `plugins.luau` keeps who registered what; `script` runs them
    (mlua, sandboxed): it hands components the data as proxies that record
    each value read, keeps a component's node until one of those changes,
    stops one that takes too long, and gives way to the one it replaced
    when one fails. `model` has the nodes and their props, `check` turns a
    component's table into a node, `data` is the data model's schema (from
    the types `$` is built from), `types` writes both as Luau types for
    editors. A handler is a coroutine (`script::jobs`): it stops at what
    takes time, which runs on a thread. See [plugins.md](plugins.md).
    Words, icons and layout are Luau's: `tests/ui_text` follows what Rust
    draws, its menus, its notices and the text of `$` back to the string
    literals, and fails for one that its `allowed.rs` does not list with
    a reason (the fallback UI, the system's menus, errors).
  - `ui::action`: `ActionSpec`, one tagged enum with a variant per action
    and typed arguments, is the single definition of the actions. Their
    names, arguments (the catalog) and schema are derived from it; rules the
    types cannot express (e.g. `host` without `session`) are
    `ActionSpec::problems`. `resolve` fills in what the list item gives and
    makes an `engine::protocol::Action` (actions on the open session name
    it) or a window-only `LocalAction` (reading the composer for
    `send_prompt`, its own toasts, files to attach, the compact list's
    drawer). The sheets, Back, the settings, the update and `copy_text`
    are the engine's (see the engine's app state below).
- **`crates/babysit-app`**: the GPUI app. `main.rs` starts `desktop` (the
  command line, the window on `CliTransport`, the updater, SIGTERM, window
  bounds) or, on iOS, `ios` (one window on `TailnetTransport`, the platform
  from `gpui_platform`, embedded fonts (`style::EMBEDDED_FONTS`) because
  GPUI's iOS text system loads no installed font but the system UI font;
  no command line, updater or
  processes; `ios_pinch` adds UIKit's pinch recognizer, whose steps reach
  GPUI as `PinchEvent`s, which its iOS platform does not report). The desktop parts stay compiled on iOS, unused. On iOS the
  window sets `$.view.touch` (and `compact`, `hide_list` for narrow
  windows, whose list is a drawer, and where a session opened from within
  the one shown slides in as a push and Back slides it out as a pop: view
  state only, from the page left's data and copies of its lists), pads its content by the window's safe-area and
  keyboard insets, sends `reconnect` when the app comes back to the
  foreground (iOS drops a suspended app's connections),
  `network_changed` when Network.framework's path monitor (`ios_network`,
  its C API) reports a change to a path that can be used, but not the
  report it starts with (see Flaky networks below), and `flush` when the
  app goes to the background, where iOS may end it without notice (see
  The store below). The window holds only view state
  (scroll, expanded blocks, focus, hover, draft text, its toasts
  (`$.view.toasts`: the engine's notices from the header, its own
  notices, the app update from `$.app`; their order, the 3 shown, info
  timers paused under the pointer; the words of each come from `ToastText`,
  given what happened as a `ui::data::Notice`, with `Notice::plain` for when
  no script has words), and the compact window's drawer:
  on a touch screen `go_back` without a listed parent opens the drawer in a compact
  window, else it sends the engine's `go_back`). The app's own state is
  the engine's (`engine::app`, `$.app`, the header's `app`): the one
  open sheet of those it keeps (New Session), the actions that
  are the UI's to carry out (`$.app.requests`: the Rename sheets and
  Settings open and close with them, and `default.luau` keeps which is
  open in a `ui.state`; the engine only passes them on, so one from the
  control socket opens a sheet as a click does), where Back
  and Forward go (`engine::history` on the Mac, the parent session on a
  touch screen), the settings (text size and scale, fonts) and
  the app update offered and checked. The engine reaches what only the
  app can do through `engine::platform::Platform`, given in `Options`
  (`text_unit`, whether a host given starts a session without the
  sheet, `copy_text`, `check_for_updates`, `apply_update`,
  `restage_update`, `takes_plugins` and `store_plugins`); the app's `platform::AppPlatform` passes the
  requests that need the main thread (clipboard, installing) to the
  window, and the window and the update thread report back through
  `EngineHandle::report` (`Report`: the installed fonts, an update
  available, ready, up to date, its progress, a failed check or
  install). The window follows the header's `app`: it applies the
  settings to `style.rs`, focuses an opened sheet's field, and builds
  the app menu and the update toasts. It applies engine events to
  its copy of `$`, draws the components from it, and sends resolved
  actions (`ui::action::resolve`; it carries out the `LocalAction`s
  itself). The boundary is strict both ways: the window writes only
  `$.view` (and `$.input`, its controls' values), keys the engine never
  builds (`$.view` is serialized from `ui::data::ViewData`, the type the
  schema describes it with), and reads the engine only through the components and
  the `SessionHeader`. What the window does on its own is declared in
  Luau: keys (`shortcut`, commands, a textarea's `keys`; the
  window only keeps ⌘ arrows for the caret while a text field has text), a
  list's `on_reach_start`
  (the transcript's `load_earlier`), a sheet's `focus`. Appearance comes
  from `style.rs` (see [design.md](design.md)). The window is
  `window::WindowView`; `window.rs` follows the engine's events, composes
  `$.view` and renders, and the rest is by concern: `lists` (list states
  kept in line with `$`), `widgets` (textarea and select states and
  their actions), `actions` (running actions and handlers, and handling the
  answers), `panes` (the other sessions a `session_view` shows), `overlays` (sheets, context menu), `viewer` (the images of `image_viewer` nodes, their zoom, pan and gestures), `downloads` (images and tool files saved to ~/Downloads
  or dragged out of the window through `drag_out`, AppKit's drag with
  file promises), `keys`
  (key bindings and menus), `focus` (the composer's focus), `editing`
  (readline keys, dropped files, uploaded first through
  `babysit_app_core::upload` for a session on another host), `update_offer` (`$.view.update`) and
  `layout` (drawing `App` and queries over its tree). `interpret.rs` turns nodes into GPUI elements, and `plugins.rs` follows the plugins' files.
- **Plugins on iOS**: the Mac app writes its plugins folder as one file
  beside it, `plugins.snapshot.json` (`script::snapshot`: a format number and
  the files' texts), whenever it loads it, so a reader never gets half a
  change. On iOS the engine (`engine/plugins.rs`) follows that file on the
  host chosen in Settings (`plugin_host`): `babysit digest` every 3 s, and
  `babysit cat` when the digest is another; 15 s after a failure. The app
  puts the files in the container's `plugins` folder, which the window
  polls as the Mac's does. Plugins are code, so no host is followed until
  one is chosen, another choice first removes those there are, and a
  snapshot that is too large, of a newer format or with a path out of the
  folder is refused whole: those read last stay, and `$.app.plugins` says why.
  What a handler waits for (`script::jobs`) is done on that host:
  `babysit run` starts the app named in the snapshot as `babysit-app
  plugin-request`, which takes the request as JSON, does it with the code the
  Mac's own plugins use, and prints the reply as its last line.

No tokio: the GPUI process uses runtime-agnostic futures (`async-process`,
`async-io`).

## Sessions

- **Kinds**, decided from the list row: the backends' detection
  (`agent::detect`) gives a class (an agent's session, whether the app
  controls it or only reads it and whether it is a child, or a process),
  and the kind is its public name, also saved in `state.json`'s filter.
  A pi session's kind says only whether it has a parent; who may write to
  it is the class's access, shown as `read_only`:
  - A session's kind is its role, whichever agent it runs: `agent` (an
    agent session without a parent), `subagent` (one with a parent) or
    `process`. Which agent runs is `SessionClass::agent` (shown as
    `$.session.kind_label`). Earlier versions named the kinds after the
    agent (`deck`, `pi_rpc`, `claude`); those names are still read
    (`deck` as `agent`, `pi_rpc` as `subagent`, `claude` as both) where
    kinds are stored or accepted (`state.json`'s filter, `set_filter`,
    `toggle_filter`) and written in the new names.
  - A pi `agent`: a top-level pi agent, a `pi --mode rpc` whose row has no
    `parent` (babysit records a session's parent from the
    `BABYSIT_SESSION_ID` it inherits; `list --json` and `events` rows
    carry it, `null` when none), as the app starts it
    (`babysit run -d --no-tty --json --id ID -- pi --mode rpc`) or an
    agent starts one for the user. babysit's namespace does not matter;
    the app neither reads nor sets it.
  - A pi `subagent`: a pi agent with a `parent`, a child of another session
    (e.g. a pi-babysit subagent).
  - A pi command line runs a `pi` executable with `--mode rpc`, directly,
    as the arguments of a wrapper, or as a command of a shell's `-c`
    script (the shell possibly started through `env`, `nohup`,
    `timeout`, `nice` or `exec`; in the script, pi may follow
    assignments, wrappers and reserved words such as `then` or `!`). A
    script that only passes `pi --mode rpc` to another program is a
    process. The app controls pi run directly (the program is a `pi`
    executable itself), top-level or a child: pi takes RPC commands from
    any writer, and pi-babysit keeps a subagent's task apart from what
    others write to it (it awaits its own commands' responses by id, and
    a message after a settled task opens a new answer window). pi run by
    a wrapper or a shell is read-only, since the wrapper's stdin need not
    be pi's.
  - Known limit of the parent rule: a pi that does not run under babysit
    has no `BABYSIT_SESSION_ID`, so the sessions it starts have no
    parent, and a `pi --mode rpc` among them shows as a top-level agent
    (`agent`). The app itself is no babysit session; its babysit calls
    drop `BABYSIT_SESSION_ID` and `BABYSIT_NAMESPACE` (in case it was
    started from inside a babysit session), so what it starts is always
    top-level.
  - Claude Code in stream-json mode, an `agent` or a `subagent` by the
    same parent rule (see
    Agent backends): a `claude` executable with `--output-format
    stream-json`, found the same ways. The app controls it only when
    babysit runs `claude` itself (the session's program, not a wrapper
    or a shell) with `--input-format stream-json`; anything else is
    read-only. `read_only` (of the row and of `$.session`) tells which.
  - `process`: anything else. Read-only Log and Screen views.
- **The list** follows one `babysit events --recent 1s --cmd-max 512`
  stream per host (`hello`, a snapshot, then changes): its snapshot holds
  only the sessions that have not finished (dead ones too), and every
  `cmd` element is cut to 512 bytes (with `…`; rows otherwise carry whole
  scripts, up to 22 KB). Measured on six hosts, the six-hour list this
  replaced was 5,067 rows (4.4 MB) on every start and reconnect, of
  which 23 rows (19 KB) ran. Sessions the stream reported stay reported
  as they end, while something needs them (below). A stream that reconnects asks for the sessions changed
  since the last one (or poll) last delivered (wall-clock time, plus
  60 s for connecting and babysit's scan; `6h` once that is as long), so
  the sessions that ended meanwhile come with its snapshot; a later
  snapshot that leaves out a session the stream reported ended keeps it
  as an ended row, one it reported running was removed. The ended
  sessions of the last six hours are read per host, with `babysit list
  --json --recent 6h --cmd-max 512`, only when needed: every host's once
  the filter shows ended sessions (searching them too; wanted before any
  stream starts when the filter already shows them), and a host's when
  a session the engine has to know about has no row, or only a stored
  one that says it ended (one being opened, by a link or restored, one
  with outbox entries or kept dialogs, or the open session opened from a
  stored row; it may have ended before the stream started; not a session
  just started, whose row comes with the stream). They are read again
  after a stream that reconnects while they are wanted (sessions removed
  meanwhile go, and those that left the window), and after one whose
  snapshot took longer than that margin (less a second) to arrive; a
  failed read is tried again after a pause up to 60 s (the wake cuts it
  short), told once on stderr. They hold only sessions that ended (a
  running one is the stream's to report), and leave out the sessions the
  stream removes while they are read. They merge with the stream's
  rows, which win (newer); a session the stream reports again is the
  stream's. The list counts as loaded without them;
  `$.deck.ended_loading` says the filter shows ended sessions and some
  followed host's are still being read (the built-in UI shows
  `Loading ended sessions…` under `Loading sessions…`, a loading state of
  the list, not a toast). `$.filter.total` and `$.filter.hidden` count
  the rows loaded: with Running Only on, the ended sessions not read are
  not counted.

  Ended rows are also held only while needed (`HostSessions::sweep`), or
  they pile up for as long as the app runs (8,808 rows after an hour on
  one Mac). While the filter shows ended sessions, or a client reads them
  (`DataUses::ended_sessions`, a plugin's `ui.keep_ended`), those that
  ended in the last six hours stay; else an ended row goes a minute after
  it was first seen unneeded, so notifications and plugins see the end.
  Whatever the filter says, the rows of `Engine::needed_rows` stay (open,
  in a pane, connected, in Back and Forward, with outbox entries, a
  waiting dialog or a pending Stop, in a group of `SessionGroups`, or shown by a
  plugin's rule), and so do the ancestors of every row that stays. With
  Running Only on again the ended rows are no longer wanted, so turning
  it off reads them again. Rows of a host that reports its ended sessions
  itself (an old babysit, which is polled) are replaced by each report
  and not swept.

  A window that does not take its events (its main thread is busy, the app
  is in the background) has at most 64 waiting, and no more once their
  patches hold 5,000 list items (`engine/events.rs`). Once it took those, one
  snapshot of the state at that time replaces what it missed. Nothing is
  lost: a window applies all that waits as one batch, and its toasts and
  plugin events come from comparing states. Subscriptions of the control
  socket are not bounded; they get every revision.

  A session the rows do not have is found one way, whatever needs it (an
  open, a link, a restore, or the open session whose stored row this
  run's list does not have): first its host's ended rows are wanted (as
  above); once they are in and it is still missing from a host that
  lists fine, its host's full list is read for its row (`babysit list
  --json`, 2-5 MB; see Links below), kept as the session's row without a
  sidebar row. Until then the open session stays as it opened from its
  stored row (opened again without its row, it would lose its start and
  its mirror); not found, it opens again read-only. A link waits up to
  3 s for a row once its host's ended rows are in, then looks it up;
  outbox entries of a session missing from its host's list wait for
  that host's ended rows (an ended session's entries fail unsent, as
  its row says), then go. Because `cmd` is
  cut, a `pi_rpc` session whose shell script runs pi only after its first
  512 bytes counts as a process, and `$.session.command` and the search
  see the cut text. A babysit older than 0.32.0 rejects `--cmd-max`
  (clap's usage error) and is asked without it; one older than 0.28.0
  rejects `--recent` too and is asked for every session instead (its
  stream then holds the ended rows: no `list` for them); a stream that
  ends after `hello` (babysit ends its streams when it is upgraded) asks
  with both again. What a host takes is remembered by its watcher, for
  its stream and its ended rows' `list`. The list watcher is the one owner of the host
  set. The fixed hosts start at once: the transport's own
  (`Transport::base_hosts`: `local` for the CLI, none for the tailnet
  transport), then the hosts the user added (`add_host`,
  saved in `state.json`; without `local`, only `ts://<name>`). The other
  hosts follow once `babysit hosts` answers (re-read every 60 s, every 5 s
  while it fails or sooner on the wake, and at once when the fixed hosts change; an answer to a
  call made before that change is dropped). Hosts that
  appear get a watcher; hosts that go take their watcher and rows along;
  `$.hosts` follows. `Transport::hosts` returns each host with its
  `online` (`RemoteHost`; `true`/`false` from babysit 0.24's `online`,
  else not known): a host it reports offline (Tailscale's view: a node
  that was terminated but is still registered is offline) that is not
  fixed gets no watcher, its watcher goes if it had one, its rows stay
  (as a failed host's), and it fails at once with the error `offline`
  (`watch::OFFLINE`), so its header is red, Online Only leaves it out and
  it counts as reported for `list_loaded`, without waiting for a dial to
  time out. It stays in the host set (`$.hosts`, links, the store). Once
  `babysit hosts` reports it online (or no longer says), it is followed
  again, connecting (`item.connecting`) until its new stream reports.
  Fixed hosts are followed whatever `babysit hosts` says. babysit
  without `online` is followed as before. Each host's first snapshot is shown at once; later
  changes are applied every 0.5 s. The list counts as loaded
  (`$.deck.list_loaded`) once every known host has reported its snapshot
  or an error. A host whose babysit rejects the `events` command line
  even without `--recent` (an older babysit) has its list polled every 5 s
  instead (`list --json --recent 6h`, with `--cmd-max 512` until that is
  rejected, or every session once `--recent` is; a poll holds the ended
  rows), and `events` tried again every 60 s, with both flags again (a
  transport without events at all, `transport::Unsupported`, is asked
  for every session, then polled, keeping `--cmd-max`: only a usage
  error says a host does not take it; a stream that cannot start for
  another reason, such as a `babysit` that cannot be run, is the host's
  error). An older babysit's ended rows are not listed for every
  session before its stream (asked for every session too) has
  delivered its snapshot, which holds them; any other end of a stream
  is a disconnect, tried again after 3 s (a stream that ends before `hello`,
  or a failed poll, doubles the pause up to 10 s; see Flaky networks
  below). Such an end is routine for a host whose stream worked in this
  run (`hello`): it is not followed meanwhile, but `$.deck.list_error`
  says nothing while it reconnects, and only `<host>: reconnecting…`
  (without the raw reason, which goes to stderr) once it has been down
  15 s; once 5 reconnects in a row failed, or at a failure after 60 s
  down, it shows the reason of each failure, while it is still tried
  again. A host that never connected in this run shows its error at once.
  Each `hello` makes the transport forget the `babysit log` flags the
  host rejected (`Transport::reset_log_flags`: its babysit may have been
  upgraded); they are tried again 10 minutes after the last rejection
  anyway.
  The default layout shows no such text: the host's section header has a
  dot before the host's name, green while its list is followed
  (`item.connected`), orange and pulsing while its stream is being made
  (`item.connecting`: at start, and while it reconnects within those
  15 s) and red once it failed (`item.offline`, with the reason as
  `item.error`).
  At start, the rows and the `babysit hosts` answer the store kept
  show at once: the stored hosts are followed at once (until `babysit
  hosts` answers, so on iOS no host waits for that call), but those it
  last reported offline, which fail at once as above, and each
  host's stored rows show until its first snapshot of this run replaces
  them (its stored ended rows until its ended rows arrive, when they are
  needed then). The store keeps the rows shown: those of the streams and
  the ended rows read. Stored rows do not count as the
  host's report (`list_loaded`) or as a followed list. A watcher started
  again (`reconnect`, which iOS sends whenever the app comes back to the
  foreground) starts as after a restart, from what the list shows: every
  row stays until its host's new stream reports (rows of hosts whose
  list arrived in this run as stored rows, their ended rows apart until
  the ended rows are read again), the hosts of the last `babysit hosts`
  answer are followed at once, and each host whose list arrived in this
  run asks in its first stream for what changed since its list was last
  followed, as a stream that reconnects does, so the sessions that ended
  meanwhile come as ended. `babysit events` ends when its stdin closes,
  so the app keeps that pipe open. Rows are shared (`Arc`) between the
  host watchers and the engine, not copied. Each row's `status` from
  babysit is shown as is (`dead` when the owner died without recording an
  exit); for older babysit it is derived from `state` and `alive`.
- **Liveness** comes from the list row, never from `babysit status`, which
  says `running` for a dead session (whose `babysit log --follow` never
  ends). A row that says `starting` runs. A session whose row does not
  run is read to the end of its output and shown as exited; when the row
  of a session being followed stops running, or `status` says it stopped
  after its stream ended, its driver reads the rest of the output (`babysit
  log`, which the stream may not have delivered yet) and stops. A deck session is
  `$.session.writable` only while it runs (not exited, its row not
  ended): an ended one has no composer, `connected` is false, and the
  live commands' guards refuse them (`$.actions`). A stored row (one the store kept, whose host's list has not
  arrived in this run) tells the session's kind, which does not change,
  but not whether it runs now: it may have ended since, or (as a stored
  row that ended) started again. So until its host's list arrives, a
  stored row never decides what writes to a session or fails something:
  `open_session`, `restore_session` and links open such a session at once
  by its kind; a deck session its stored row says runs opens without a
  driver (connecting, nothing attached or written; it shows its mirror
  when it has one, see Mirrors; the composer takes prompts into the
  outbox, which hold them), and any other (a deck
  session it says ended, `pi_rpc`, a process) opens read-only, its driver
  not told that the session ended. The kept dialogs of a session, and
  its outbox entries, are not dropped or failed by a stored row. When the
  host's list arrives, the session opens again as its row now says
  (unless it opened that way already; read-only when the list does not
  have it), and its outbox entries go or fail. Showing (the sidebar, the
  composer or the ended note) follows the stored row, with the list's
  age (see How old what is shown is).
- **Opening a deck session that runs**: the transcript is built from the
  session's babysit output only, exactly as a read-only transcript is
  (below): the output is the one source of truth, and pi's RPC is spoken
  only to render that output and to send the user's input (plus
  `get_state` and `get_session_stats` for the status line). A
  conversation pi holds but never printed (one it loaded at start with
  `--continue` or `--resume`) is not shown; at the output's start there is
  simply nothing earlier, as for a read-only transcript. `status` gives
  the output size O, which can be inside a line pi is still writing:
  `attach --since O-1` streams from one byte before it and drops
  everything through the first LF (only that LF when a line ends at O),
  so its first line starts at E. Alongside, about 256 KiB of the lines
  that start before O are read (`babysit log`, read-only, leaving out
  the records a transcript omits when babysit can, `pi::TRANSCRIPT_SKIP`;
  sized by the lines kept, see below): the
  window, which starts the transcript
  (`Update::Window`). It holds the line through E once that line is
  complete; when it was not yet, the gap up to E is read once the attach
  found E. Lines the attach reads before the window was sent are held
  and applied right after it, in order: the window ends where the
  attach's first line starts, so nothing is lost or read twice, and no
  fragment of a line shows. The window and the dialog scan are read
  while the driver waits to attach again, too, and a failed attach does
  not keep the window from showing (between attaches, with E not known
  yet, the next attach starts at the window's end). Scrolling to the top loads earlier
  output, as for a read-only transcript (an `earlier` row, about 256 KiB
  of lines kept per step, the scroll position kept); the transcript is rebuilt from what it
  was built from, the lines read on the attach, notices, reported dialogs
  and the dialogs the app answered included (it keeps only what a rebuild
  needs, at most 4 MiB of lines, see below). A window that cannot be read
  starts the transcript at E with a notice (scrolling up reads it again);
  when only the gap after it cannot be read, the window shows, followed by
  a notice that the output from its end to E is missing (the dialogs
  asked in the window are in it). A window or gap read that has not
  finished after 30 s (a `babysit log` that hangs) fails the same way,
  and its `babysit log` is stopped.
  The header says connecting until the window was applied and an attach
  works (`Update::Synced`); the window shows as soon as it is read (the
  composer takes prompts into the outbox meanwhile, see The outbox). Every attach until one has worked starts
  with `get_state` and `get_session_stats`, every later one with
  `get_state` as a probe. A watchdog guards every
  attach: when none of the commands it started with is answered within
  1.5 s (input to the attach can get lost), they are written again on the
  same attach, and when they still go unanswered 6 s after that the
  driver attaches again through the reconnect path: on a network whose
  round trip takes seconds an attach still proves itself, rather than
  being replaced again and again (the transport ends a connection that
  is gone: the tailnet's keepalive gives up after 10 s of silence). An
  attach counts as working only once it read
  something after its first line's start (pi answers the probe; the byte
  before O it starts with does not count); until then the session stays
  connecting or reconnecting. After a disconnect it re-attaches from the exact byte offset it
  has read, so nothing is lost or duplicated; attaches that read nothing
  back off up to 5 s. When more than 256 KiB of output came meanwhile
  (`MAX_CATCH_UP`, checked by a `status` alongside the attach), it starts
  over with a window at the end instead, so what a reconnect transfers
  does not grow with the time away; scrolling up loads what is between.
  The answers the watchdog waits for come after the output an attach
  catches up on, so it starts over while that output still arrives (not
  for output printed later: lost input is noticed in a session that never
  stops printing). The first `status` is asked again for as long as
  the session is open (from 1 s, doubling up to 5 s), never given up on.
  When the output is shorter than the offset (the
  session restarted), the driver starts over with a window at the new
  end, keeping the transcript's notices. An outage shows in the header,
  not the transcript: `$.session.status_text` (`reconnecting…`, an
  error) and `$.session.connection_note` (the first failed
  `status` of it, commands unanswered, the transcript loaded again),
  however many attaches it takes; the attach that works clears them.
  The default layout shows only a dot by the host in the header
  (`$.session.link_live`, `link_waiting`, `link_failed`, `link_ended`:
  green, pulsing orange, red, gray).
  The session's exit is the transcript's last line. Prompts and dialog answers go
  through the outbox (below), connected or not. Every other command
  (`abort`, `clear_queue`, the UI's `send_rpc`, and a prompt too
  long for the outbox) takes the live path: written to the attachment
  only while attached and live, refused with a warning notice (a toast) while
  connecting, reconnecting or after the end, never queued, and answered
  once it is written (a refused prompt stays in the composer). A
  live-path prompt is also refused while the outbox has unsent entries
  for the session, which it would overtake. Command ids have a
  random per-client prefix, because every client of a session sees every
  response; another client's responses are not shown, and a long line
  that starts as one is skipped from its first keys without parsing it.
  A response's id may be any JSON value (another client's may be a
  number): it is read as its text, so such a response is told as one
  (not shown as a record that could not be parsed). One test tells a
  response in raw output lines everywhere (`pi::rpc::read_response`:
  from its first keys, else by parsing a line that could be one). The
  ids the outbox and the UI's commands give are the driver's
  until answered, at most 1024 of them (the oldest forgotten first);
  when the driver starts over at the end of the output they are
  forgotten (their answers may be in what it skips), and the outbox
  gives those of its prompts still on their way again. A raw command
  that is not a JSON object is refused, not sent.
- **Agent formats**: reading the end of the output, loading earlier
  output, following and attaching from an offset, skip markers and their
  filters, the `babysit log` flag levels, resuming from an offset,
  reconnecting, pausing and reading a session's rest are generic (`tail`,
  `driver`, `framing`, the transport) and know no agent: a driver reports
  generic `driver::Event`s, which `update::Update` is made from. What is
  pi's lives in `pi`: which lines a transcript leaves out
  (`pi::TRANSCRIPT_SKIP`, the records a transcript omits as duplicates
  of what it shows, which the engine gets from the backend for every pi
  transcript, and `pi::omitted` for lines read without it;
  `pi::DIALOG_SCAN_SKIP` for the dialog scan), the status commands,
  command ids, dialogs, and parsing lines (`pi::reducer`). The generic
  code is given the skip list and hands lines to its caller, and the
  engine reaches the agent's part only through its backend (see Agent
  backends below), so another agent's format plugs in the same way, as
  Claude Code's does (`claude::TRANSCRIPT_SKIP`, `claude::reducer`).
- **The outbox** (`engine::outbox`): `send_prompt` and `answer_dialog`
  queue an entry for the open deck session (or a controlled Claude
  session, prompts only; see Agent backends) (one that runs: its row has
  not ended) and answer at once, so the composer empties whether or not
  the session is connected (`$.actions.send_prompt`, `answer_dialog`; the composer and the
  dialogs' controls are enabled by them, and the note above the composer
  says that messages are sent once connected). Each entry has a key of
  this client's own (its random prefix of 64 bits and a counter), which is also the
  prompt's command id (an answer's id is pi's request id), and is sent
  with `babysit send --key` (babysit's idempotent send, see its
  `docs/concepts.md`): one short call, without an attachment, so the
  half minute a train stands in a station is enough. Every prompt says
  `streamingBehavior: "steer"`: pi 1.9.0 reads it only while a run
  streams (`AgentSession.prompt` queues a steer then and otherwise
  starts a run, ignoring it), so pi decides when the prompt arrives
  whether it steers or starts a run. A session's entries go one at a
  time, in order; delivery runs on whichever session is open. A send
  that babysit says wrote nothing (`written: "none"`), or whose answer
  was lost, is sent again with the same key, for as long as it takes
  (from 1 s, doubling up to 60 s; the wake ends the pause at once and
  starts the backoff over): babysit writes a key once, so a command is
  never written twice. Rechecked when it is sent, an entry whose
  session's row ended (or started again) fails, and so do an answer
  whose dialog is known not to wait, an entry whose session its host's
  complete list of this run (its snapshot and its ended rows) does not
  have (`not sent: session not found`; the open session just started,
  whose row may still be on its way, is not taken for absent unless an
  entry was queued while it had a row), and an entry whose host the app
  no longer follows (`babysit hosts` answered in this run, and neither
  it nor the fixed hosts name it; such a host's stored rows no longer
  wait for a list either). babysit answers a send to a session that does
  not run, or does not exist, as any other failure that wrote nothing
  (`written: "none"`, with a text for people only), so the app does not
  tell those apart by babysit's answer: the list does. Entries never
  expire and are sent however old they are. What the outbox keeps of a
  session (whether its input may be torn, whether its babysit takes
  keyed sends) and whether the app titled it are dropped once the
  session is gone (its row ended, its host's complete list does not
  have it, or its host is no longer followed), and when a host no longer
  followed was last followed with it. An entry is `queued`,
  `sending`, `sent` (written to pi's stdin) or `failed`, shown in
  `$.session.outbox` (the built-in UI lists them above the
  composer, with Cancel), and every session's in `$.outbox`
  (for the clients that read it). `send_prompt` naming a session that is
  not shown goes through that session's connection, made in the
  background (see Connections), as the shown session's does. It leaves when pi's response to its
  id accepts it (pi's own user message replaces it), when it is
  cancelled, or, written, when that can no longer be seen: an answer (pi
  does not answer one), and a prompt of a session switched away from or
  starting over from a window (`Connecting`, which may start after the
  response). pi
  refusing it (`success: false`) fails it with pi's error, except a
  refusal only for now (`CommandResponse::busy`: pi refuses a prompt
  while it compacts): then the entry takes a new key and command id
  (babysit wrote the old key, and writes a key at most once), waits,
  holding the session's later entries, and is sent again when pi says
  the compaction ended (`LineFacts::idle_again`: any `compaction_end`;
  pi clears its compaction state before it says so), when the
  session's connection starts over, or after a minute without either
  (a branch summary says nothing when it ends). The open
  session's driver takes the responses to the outbox's ids as its own
  (`SyncState::expect_response`). A send that may have been partly
  written (`written: "maybe"`) may also have been written whole: it
  fails (a response to its id still accepts it) and holds the session's
  later entries until it is cancelled. The next send to that session
  first sends a lone newline with a key of its own, so pi reads a torn
  line as one bad line; babysit is not asked to close lines, since it
  knows nothing of pi's JSONL. Cancel is the only action on an entry:
  nothing is retried by hand (what can go again goes on its own, and
  sending a cancelled text again is Return in the composer).
  `cancel_outbox` takes a queued or failed entry out at once, offline
  too, and the window puts a prompt's text back in the composer
  (editing is cancelling and writing again). An entry being sent cannot be called back: the cancel waits
  for that call and is honoured only when it wrote nothing (it is not
  sent again); written, the cancel fails with that, and the entry says
  it could not be cancelled. An entry that may have been written (a try
  whose answer was lost or that had none, before or during the cancel,
  or a partial write) is cancelled the same way, its text back in the
  composer, and a warning notice (a toast) says that it may have been
  sent: babysit has no way to ask whether a key was written without
  sending it (a send with the same key would write it if it was not).
  pi refusing an entry settles that question: no warning then. A host whose babysit rejects `--key` (a
  usage error) or a session whose worker predates it (`unsupported:
  "key"`) falls back, for that session, to the live path: its entries
  are written to the attachment only while the session is open and
  live, and fail when that write fails (they are not written again on
  their own). A command longer than 100 KiB of JSON (babysit takes the
  text as one argument, and Linux takes at most 128 KiB in one) takes the
  live path instead. The store keeps the entries not written yet across
  runs (see The store below): one that was being sent comes back queued
  and is sent again with its key once its host's list arrives, so it is
  written at most once (babysit remembers a session's last 1024 keys),
  and one whose cancel waited for that send comes back failed (sent
  again, it might be written although cancelled). Written entries are
  not kept (their responses cannot be seen after a restart), nor which
  sessions fall back to the live path (found again on the first send);
  the sessions whose input may be torn are. Keys of an earlier run keep
  their prefix, which no later run's has.
- **Extension dialogs** (`select`, `confirm`, `input`, `editor`): pi waits
  for an `extension_ui_response` with the request's id; `answer_dialog`
  sends the one the method takes (`value`, `confirmed` or `cancelled`)
  through the outbox, and is refused for a dialog that no longer waits,
  or while an answer to it is queued or being sent (a double click: pi
  takes only the first). Once written, the dialog shows how it was
  answered. A dialog
  asked inside the window is in the transcript; for those asked before
  it, the deck driver also reads the output before the window
  (`babysit log`, read-only; up to the window's first line, or up to O
  when the window could not be read) backwards in growing chunks. Only
  `extension_ui_request`, `agent_start`, `agent_settled` and
  `message_start` lines decide dialogs, so babysit leaves out every other
  heavy kind when it can (`pi::DIALOG_SCAN_SKIP`). It reads until the
  lines count 128 KiB: a line read counts whole, a line left out (or a
  command response on a host that leaves out nothing) at most 4 KiB, so
  a multi-megabyte response (older versions of the app asked for pi's
  whole conversation on every open) does not use the budget up; at most
  16 MiB of output are covered in all. What those lines, the window and the lines
  read since say about dialogs is reported once the window was applied and
  pi answered `get_state` (whether a run is active; `Update::Dialogs`). pi says nothing when a
  dialog is answered or resolved, so the transcript decides by rules: a
  dialog asked inside a run (after its `agent_start`) closes when that run
  settles (pi settles a run only once nothing of it waits; a `get_state`
  answer that says pi no longer streams settles the run too, as an
  `agent_settled` the transcript did not read would); one asked
  outside a run (an extension command's, which never settles a run) does
  not; any closes when the session ends; one with a `timeout` is `timed
  out` once pi's own message timestamps show that much time passing after
  it, or that long (less what they showed) after the app saw it, by
  the app's clock (a timer marks it; pi's timestamps are never compared
  with the app's clock, so clock skew cannot expire a dialog early). The
  engine remembers the dialogs it answered, so a session opened again
  shows them answered, and keeps the dialogs a session was left with
  pending: opened again, they join the reported ones unless what was read
  since decides them (the scan read their request, or a run settled after
  one asked in a run), so they survive a scan that misses them; they are
  dropped when they time out or the session ends (by this run's row, not
  a stored one). Both survive an app restart in the store (the last 1024
  answers, the oldest forgotten first; the kept dialogs with their
  expiry, which is the app's clock). A dialog outside a run that another client
  answered shows as pending until it times out or is answered here (pi
  ignores an answer to a dialog it no longer waits for).
  `needs_attention` (`$.session` and the sidebar rows) marks the open
  session while it is connected and a dialog waits, and a running session
  left with one waiting until it times out, the session ends or, opened
  again, its dialogs are reported: the session list does not say whether
  other sessions wait.
- **Switching back to a deck session**: the transcript of a deck session
  switched away from is kept in memory with its offset, command ids and
  what it was built from (to load earlier output), for the last 8
  sessions (least recently used dropped), or, when the engine keeps a
  store, the last 2 (its mirrors keep the rest, see Mirrors), once the
  dialogs found before its window were reported (left before, it is not
  kept, and the next open reads a window and the output before it
  again). Reopened while its
  row still runs and has the same start, it shows that transcript at once
  (reconnecting), attaches from the offset without waiting for `status`,
  and applies the lines since then; no window is read. A `status` running
  alongside checks the offset: when the output is shorter (restarted) or
  more than 256 KiB longer (`MAX_CATCH_UP`), the driver starts over with
  a window at the end, as on a first open. Its dialogs are in the kept transcript, so no
  output before the offset is read (those kept apart from it, see above,
  join them). Whenever a window replaces a transcript, its pending
  dialogs are kept apart first and restored with the reported ones. A
  deck session not kept in memory (also after a restart) resumes the same
  way from the transcript its mirror rebuilds (with what it was built
  from, so it loads earlier output as before), with new command ids (the
  answers to commands sent before it are another client's then; the
  resume asks for the state and the stats again).
- **Opening a read-only session** (`pi_rpc`, Claude sessions, controlled
  or not, and deck sessions that no longer run, which are replayed the
  same way; a deck session that runs
  starts its transcript the same way, above): a window of the lines
  before the output's end O, read with `babysit log --raw` from 256 KiB
  before O (without `--follow`), then, while the session runs, followed
  (`--follow`) from where the window's last line ends, so nothing is
  lost or read twice at the join; even multi-megabyte subagents open in
  about a second. Scrolling to the top reads the
  previous step the same way (without `--follow`, so it ends even when no line
  starts after what is shown, and stops reading at the first line that
  starts after it, or once a long line it skips runs past it; babysit
  0.30.0 stops there itself with `--until`) and keeps
  the position (`tail::read_window`). When no line starts in those 256 KiB (one longer line
  holds them), it reads from twice as far back, until a line starts or
  the output's start. When babysit leaves lines out (`--skip-json`),
  a step is sized by the lines kept, not by the output it covers: it
  reads further back, the range from its end twice as long each time
  (reading only the part not read yet), until the lines kept hold
  256 KiB, the output's start, or the range covers 64 MiB
  (`tail::MAX_WINDOW_SPAN`, which bounds what reading markers costs). An
  output whose end is mostly lines left out (older apps wrote
  multi-megabyte `get_messages` responses on every open) would otherwise
  show almost nothing, and fill a screen only after dozens of steps.
  babysit 0.34.0 does this in one read (`--last-kept 256KiB` over the
  64 MiB before the step's end, from one byte early as any such read):
  scanning backwards, it finds the latest line start S from which the
  lines kept hold 256 KiB and sends everything before S as one marker,
  then the lines from S; the step starts at S (what is before it is
  earlier output, loaded as such), or, when the lines never hold that
  much, where reading started. The growing steps above are what a host
  with an older babysit (0.31.0 to 0.33.0) gets. A
  process's Log view reads from 256 KiB before O and is never filtered.
  Every read that starts inside a line and drops it
  (the first read of a view, load earlier, the window, the dialog scan)
  asks babysit 0.31.0 for `--skip-partial`: that partial line comes as
  one marker instead of its bytes (never for a stream that resumes inside
  a line it continues). Transcripts are read with `--skip-json` (babysit
  0.30.0) for the records the reducer ignores (`agent_end`, `turn_end`
  and other clients' `get_messages` responses, about half of a pi
  session's output; a failed one adds only a notice, which a replay does
  without), and, by a dotted key (babysit 0.34.0; an older one never
  matches it and sends them), the `toolResult` messages
  (`message_start` and `message_end` whose `message.role` is
  `toolResult`, a fifth to a third of a session's output): each repeats
  its tool's `tool_execution_end` (the result with its images and links,
  `isError`; that one also has the duration), so the tool items are the
  same without them. Only their times go: a dialog's timeout is judged by
  the times of pi's other messages, so a dialog with a timeout can show
  as pending until the next assistant or user message (or its run
  settling) instead of the next tool result:
  babysit sends a marker line (`ESC _ babysit-skip:N ESC \`) in place of
  each, N the bytes of the line it stands for, so offsets stay those of
  the output (`Framer::with_markers`). A resumed stream never starts
  inside a marker: a partial line that starts with ESC is not counted
  and is read again. A babysit that does not know a flag rejects it
  (clap's usage error, before any output): the same is read again at
  once with the flags of the level below, which the host keeps from then
  on (per transport; the read itself steps down too, so a transport that
  keeps nothing still ends at a plain `babysit log`): all flags (0.34.0),
  all but `--last-kept` (0.31.0; a step is then read in growing steps,
  above), `--until` and `--skip-json` only (0.30.0), or none (older). A process's Log view is never filtered. The transcript is
  rebuilt from what it was built from: the raw lines read so far, which
  the engine keeps as bytes (not parsed), and the notices and the
  session's end. Only what a rebuild needs is kept: not the records a
  transcript omits (`pi::omitted`: `agent_end`, `turn_end`, `toolResult`
  messages, other clients' `get_messages` answers), nor the
  `message_update` lines of a message without tool calls once its
  `message_end` is kept (which replaces the item with the whole message);
  beyond 4 MiB of lines the oldest go (in batches, down to 3 MiB) and the
  transcript shown is rebuilt at once to start at the first line kept
  (its `earlier` row loads them from the output again), with
  `$.current.prepended` moved so the view stays where it was. After
  earlier output was loaded the bound allows another 4 MiB of live lines
  first, so what the user just loaded does not vanish under the view; a
  transcript kept for switching back is cut back to 4 MiB. Notices,
  connection states and reported dialogs are placed by output offset (not
  by a count of lines), so dropping or loading lines never moves them or
  changes their keys. Command responses are read with earlier output as
  any line (another client's too), so their rows and error notices come
  back when that output is loaded again; the status line those responses
  set (`get_state`, `get_session_stats`) carries over the rebuild, and
  dialogs still pending whose request went stay pending. Its
  dialogs keep the expiry they had (when the app saw them is not in the
  output). Items are keyed by the offset of the line that made
  them, so they keep their keys (and expanded blocks) across the rebuild,
  and `$.current.prepended` says exactly how far the shown items moved. A
  process's Log view is read the same way, with the same functions: the
  last 256 KiB first, the previous 256 KiB when it is scrolled to the top
  (its first row, of kind `log_earlier`; `$.log.prepended` says how far
  the lines moved, and the header's list is then `$.log.lines`), never
  filtered, at most 64 KiB of a line kept (of a longer line redrawn with
  `\r`, a progress bar, what follows its last `\r`: its last redraw),
  escapes stripped. Its lines are
  keyed by where they start in the output. It keeps at most 8 MiB
  (`tail::LOG_MAX_BYTES`, about 50,000 lines of a typical log), each line
  counted with its text and 48 bytes (`tail::LOG_LINE_OVERHEAD`), so a
  log of short lines is bounded too: lines
  read at the end push the first ones out (their row comes back), and of
  earlier output only the newest lines that fit are put in front, so what
  goes is never the end it follows; once lines were left out for the
  bound, at either end, its first row says it keeps all it can and
  scrolling up loads nothing more, even when later lines push more out. A `babysit log` that failed is an error, not the end of the
  output. After a disconnect the stream follows again from one byte before
  its offset (that byte is dropped), so a stream that works shows it at
  once, even without new output; outages are reported, and the first
  `status` asked again, as for a deck session. A transcript rebuilt from
  its mirror (see Mirrors) shows at once, and its replay reads on from the
  end of its last line when the output is at most 1 MiB longer (shown as
  it grows, without the progress); further behind, the last 256 KiB are
  replayed as on a first open, while the mirror's transcript shows (with
  how old it is) until that replay has caught up, and what it reads
  replaces the mirror. A transcript that starts inside the output tells whether a run
  was active there from its first run boundary, as the dialog scan does:
  a dialog before a first `agent_settled` was that run's. Nothing is ever
  written to a read-only session.
- **Flaky networks** (a phone on a train): connections fail often and the
  network comes back for short times, so the pauses before trying again
  after a failure stay short (the list's up to 10 s, a session's up to
  5 s; the outbox's grow to a minute, as a failure that lasts is more
  likely a host that is off than the network, but its backoff starts
  over on the wake), and they end at once when something shows the
  network works again. The engine holds one wake (`wake::Wake`), shared by the list
  watchers, the `babysit hosts` reader, the open session's driver, the
  outbox's deliveries and New Session's repeats;
  it notifies it when a host's list streams (or is polled) again after
  it failed, when `babysit hosts` answers again after it failed, when
  the open session's connection works again (`Resumed`, or `Live` after
  an outage), and on `network_changed`, an engine action (not a
  UI action) the iOS window sends when the network path
  changes. A notification ends only the pauses after a failure that wait
  then: a poll's interval while the host answers, `babysit hosts`' 60 s
  after an answer and the watchdog keep their time, and no connection is
  dropped (unlike `reconnect`: the tailnet's TCP connections can outlive
  a change of path). The tailnet transport is told of the change as well:
  its dials still waiting for an answer are replaced by a new one.
- **Diagnostics** (`diag`): lifecycle phases, network changes, connects
  that were slow, needed more than one dial or failed, failed streams
  and the open session's connection state are written as lines to
  stderr and, on iOS, to the unified log, to tell where a reconnect
  spends its time.
- **How old what is shown is**: while the open session's connection does
  not work (reconnecting, connecting again, error) after it worked,
  `$.session.stale_secs` (and, in plain words, `$.session.stale_text`)
  says how old its transcript is (`updated 3 min
  ago`, `updated 2 h ago`), and while the list has
  rows but no host's list is followed (every stream failed),
  `$.deck.list_stale_text` says how old they are (`list updated 3 min
  ago`, after a red dot in the default layout); both are empty otherwise,
  under a minute old (a reconnect at start or resume takes seconds, and
  the red dot already says the connection is down), before a connection
  ever worked, and for a session that exited. The time is when the
  connection was last known to work: when it last delivered, or the
  engine's clock last ticked while it was up. A tick more than 3 s after
  the one before (the app was suspended, the machine slept) confirms
  nothing, and later ticks confirm nothing until the connection delivers
  again, so a connection that died meanwhile counts from before the gap.
  A deck transcript kept when switched away from keeps its time. What
  the store kept is as old as it was then: the list counts from the
  latest time a host's list was known to be followed (so at start it says
  how old the stored rows are until a host's list is followed), a
  session opened from a stored row from its host's, and a transcript
  rebuilt from its mirror from when its own connection was last known to
  work (kept with the mirror when it is written, and when the session is
  left or the store is flushed). Once any host's list
  is followed the list's text goes, as for a host that disconnected while
  another is followed; a host that cannot be reached is named in the
  list's errors. The
  texts are made by the engine and change at most once a minute; `$` is
  published again only then. The built-in UI shows them after the
  session's subtitle (the Mac's header, the iPhone's navigation bar) and
  above the list's errors.
- **Status line**: the deck driver sends `get_state` and
  `get_session_stats` when an attach starts (until one has worked), `get_session_stats` after each
  assistant `message_end` and each compaction (its `compaction_end` and
  the `compactionSummary` message), and `get_state` and `get_session_stats` after
  each `agent_settled`; never on a timer. At most one of each is
  unanswered at a time: what more lines ask for meanwhile is sent once it
  is answered, so catching up on a backlog asks once, not once per
  message. The reducer keeps the last
  stats and state and what the transcript tells (`pi::stats::Observed`:
  the context tokens of the latest assistant message that counts,
  unknown after a compaction, and its model; a compaction also makes
  the context of the stats answered before it unknown, so the line shows
  `?` until pi answers again, as pi's footer does), and `pi::stats` formats
  them as pi 1.9.0's footer does, without its token totals and cache hit
  rate (`$246.322 54.6%/1.0M`, model • thinking), for every kind of
  session alike. A read-only session's replay applies every response its
  output holds (its parent asks for the stats and state after each
  assistant message), so the line shows the latest answer in what was
  read: the last 256 KiB and any earlier output loaded since (the
  transcript is rebuilt in output order). Before any answer the line has
  only the context usage and the model, from the transcript (a read-only
  transcript may hold only part of the session, so no totals or cost).
  pi's ` (sub)` after the cost needs pi's auth
  store, which RPC does not expose; the app adds it only for the
  `kimi-coding` provider, which pi marks without the store.
- **Host labels** are babysit's (`babysit host-label`, 0.40.0): each
  host keeps its own. The engine asks each host whose list is followed
  for it (`Transport::host_label`) when the list is first followed and
  again every 5 minutes, and `rename_host` sets or clears it there; a
  host whose babysit is older has none. A read whose call was out while
  a rename of its host started or ended is dropped (babysit may have
  answered it with the label from before the rename): each host counts
  its renames' starts and ends, and a read answers only at the count it
  started with. The labels are not stored: until
  a host's label is read, it shows its own name. `host_labels::HostLabels::label` is how the data model names
  a host everywhere (`$.host_items`, host rows, `host_label`s, the
  filter's host items); `sessions::host_name`, the host's own name, is
  what notices and errors use.
- **Hidden hosts** (Hide While Offline): `hide_host` adds a host to
  `hidden_hosts` in `state.json` (beside the filter, not in it: Reset
  Filter keeps it) and `show_host` takes it out; `local` cannot be
  hidden. A hidden host is left out while it is not in
  `connected_hosts` (offline, failed, or still being connected at
  start), and shows as usual while it is: `SessionList::hides_host`
  gives `HostState::hidden`, which `Filter::shows_host` checks, so the
  sidebar's sections and rows, `$.filter`'s counts and
  `open_adjacent_session` agree; `$.filter.host_items` (except a host
  the filter names) and `$.host_items` (the New Session hosts) leave it
  out too. It stays in `$.hosts` and in the host set: hiding changes
  only what shows, never what is followed. `$.hidden_hosts` lists the
  hidden hosts (for the Settings sheet) and a host row's `hidden` says
  it is one. They are the app's own state: no `writes_session` action.
- **Groups of sessions**: the engine knows groups, not folders. The UI's
  component `SessionGroups` gives them (id, title, the sessions' keys, whether
  they are closed, whether the sessions their members started come too), the
  window runs it again when what it read changed (`Script::session_groups`)
  and sends them with `set_session_groups`; `SessionList::groups` keeps them
  until the next ones and does not save them. `sessions::placed` says which
  rows each has: the sessions it names and, when it is `nested`, those whose
  nearest ancestor that any group names is in it. It is made once per
  change of the list or the groups. Their rows are `group` items, the same as
  those of the types and of a plugin's `SessionGroup`. An ended session that a
  group names is read as one the filter shows is (`want_ended_rows`).
- **Folders** are Luau alone (`default.luau`): one value of `ui.saved`,
  `folders`, with the folders in order and the ids taken over from earlier
  versions. It is in `plugins.saved/babysit-default.json` next to
  `state.json`, whichever plugins run. Earlier versions had sections in the
  engine (`sections` of `state.json`), and a plugin `folders.luau` with folders
  of its own. At each start `plugins.rs` reads both files and hands what they
  have to the built-in UI as its saved value `earlier`, and the UI adds what it
  has not taken over yet. Folders and marks are written in one file at once,
  so a start that is cut short does it again and none comes twice. The old
  files are never changed: `sections` stays in `state.json` as it was, for an
  earlier version. What cannot be read is reported and tried at the next start.
- **`state.json`** (the filter, collapsed hosts, the session opened
  last, the hosts added, the hidden hosts, the collapsibles toggled on
  sessions' pages, at most 500, the latest kept) is read value by value: a value the app cannot read (a kind or field
  of a newer version) loses only itself, and a copy of the file is kept
  as `state.json.bad` before it is saved again. The `tags` of earlier
  versions (sessions' color tags) are ignored without a word. The
  filter read is put in the form `set_filter` and `toggle_filter` leave
  it in (`Filter::normalize`): no host or kind twice, kinds sorted, and
  `all` among the hosts meaning every host. A
  file that is not JSON is moved to `state.json.bad`; when it cannot be
  read or moved aside, nothing is saved in that run. It is written
  through a file beside it, renamed over it once complete.
- **Settings** (`settings` in `state.json`, the engine's): what the
  Settings sheet changes. `text_size` (the Mac's body size in points, ⌘+ / ⌘-;
  13 by default, 10 to 20), `text_scale` (iOS: a percentage of the Dynamic Type
  sizes, 85 to 150; 100 by default), `ui_font` and `mono_font` (the
  chosen families; absent for the system's), `plugin_host` (iOS: the host
  whose plugins run; absent for none), `plugins_off` (the names of the
  plugins turned off; absent for none). Each value is read on its
  own, a missing or invalid one being its default, and saved with the
  rest of `state.json`. Earlier apps kept them in `settings.json` (and
  an older Mac app the text size in `window.json`, taken out of there by
  `window_state::take_text_size`): when `state.json` has no `settings`,
  the app reads those (`settings::legacy`) and passes them as
  `Options.legacy_settings`, which the engine takes once and saves. The text size
  scales every role through `style::TextSize`; on iOS
  `style::dynamic_type` multiplies every size it returns by the text
  scale; either way the controls' and base text size and GPUI Kit's
  theme follow, and the lists are remeasured on a change. The fonts are
  `style::ui_font()` and `style::mono_font()`: a chosen family is used
  only while it is one of `style::font_families` (listed again each time
  the sheet opens), else the system's; the choice stays in the file
  either way. On the Mac those are the installed families
  (`TextSystem::all_font_names`) and the embedded ones; on iOS, whose
  GPUI text system loads no installed font, only the embedded ones.
  `style::load_fonts` registers the embedded fonts
  (`style::EMBEDDED_FONTS`) at start: Lato (`fonts/lato`) on both
  platforms, and Noto Sans and Noto Sans Mono (`ios/fonts`) on iOS.
- **The store** (`engine::store`): what the engine keeps on disk between
  runs, so an app that iOS ended while it was in the background shows
  the session list at once on the next start and loses no prompt. babysit
  holds the state; the store is a copy that can be deleted and is read
  again from babysit, except the outbox, whose entries are nowhere else
  until babysit has them. It is the app's `store/` directory (beside
  `state.json`): `list.json` (each host's last rows with when its list was
  last known to be followed, and the last `babysit hosts` answer:
  `hosts`, an array of strings as earlier versions read it, and apart
  `offline_hosts`, those it reported offline, which are not dialed at
  the next start; a file without it knows no host to be offline),
  `outbox.json` (the entries not written yet, each with its agent as
  `agent` unless it is pi's, so entries kept before there were other
  agents read as pi's; and the sessions whose input may be torn),
  `dialogs.json` (the dialogs answered and those kept
  waiting), `mirrors.json` and `mirrors/` (the transcripts' sources, see
  Mirrors), `version` (the format: a store of another one is emptied and
  written anew, with a notice, but its `outbox.json`, whose prompts are
  nowhere else, is kept beside it as `outbox.json.v<format>.bad`, or
  `.vunknown.bad` without a version file, for the user to copy from;
  when it cannot be kept, nothing is dropped and nothing is kept in that
  run) and `lock` (one engine at a time: another
  process finds it taken, says so and keeps nothing, since two outboxes
  would overwrite each other and a prompt cancelled in one would be sent
  by the other). It is read once, when the engine starts; a file or an
  element of one (a row, an entry, a dialog) that cannot be read is left
  out, with one notice for a file or outbox entries. A change is written
  within a second (a new outbox entry at once), only the parts that
  changed; `flush`, an engine action (not a UI action) the iOS
  window sends when the app goes to the background and the Mac window
  when the app quits (GPUI waits up to 200 ms for it), writes every part
  at once, as does an engine that stops. The engine thread only
  serializes: a thread of the store's writes each file to a file beside
  it, flushed to disk and renamed over it, then flushes the directory
  (`engine::atomic`, which writes `state.json` and the mirrors' files
  too), so a write cut off, or a power loss after it, leaves the last
  complete file. A write that fails says so once and the engine goes
  on in memory, trying again with the next change. An engine that only
  observes (`ui render --live`) keeps no store, and the app gives it none.
- **Mirrors** (`engine::mirror`): the store keeps the sources of the
  transcripts of the sessions opened last, so a session opened again
  (after a restart too, and before its host's list arrives) shows its
  transcript at once, with how old it is, and reads on from where it
  stopped. Never the transcript itself: it is rebuilt through the
  reducer, so a newer app with another reducer reads an older app's
  mirrors. Like the transcript, it holds only what came from the
  session's output. A deck session's mirror holds what its transcript
  was built from: where its output starts, its window's lines and every
  line read after it that its history keeps, each as read with its
  offsets, the dialogs added
  apart from the output (found before the window, kept from an earlier
  visit), each where it was added, and the offset the transcript covers
  after them; it is written once those dialogs were added (as a
  transcript is kept in memory only then), a new window (the session
  restarted, or the transcript was too far behind) starts it anew, and a
  session that ends drops it (it opens as a replay). A read-only
  transcript's mirror holds where its output starts and every line read
  that its history keeps, with its offsets. Both are rebuilt as the
  transcript was built, into its history too, so a transcript opened
  from its mirror loads earlier output as before. A mirror is bounded as
  the history is: a line the history does not keep (`agent_end`,
  `turn_start`, `turn_end`; in a deck transcript also pi's `toolResult`
  messages, which give the same items) is not recorded; dropping the
  first lines for the history's bound (4 MiB of lines), or holding more
  than twice the history's bytes of lines (the `message_update` lines of
  messages that ended, which the history drops at their `message_end`),
  writes the mirror anew from what the history holds. Loading earlier
  output writes it anew only when it lacks some of the history's newest
  3 MiB of lines, and then with those only (from the first of them):
  scrolling up does not rewrite the whole mirror at each step, a
  transcript opened from it after a restart is not cut at its next line,
  and earlier output loaded past those is read again when needed. A
  mirror of an earlier version of the app (which held pi's
  `get_messages` snapshot) is not read, and dropped. Both keep when
  the app first saw each pending dialog (its expiry by the app's clock,
  which the output does not have), and the dialogs the app answered show
  answered (from `dialogs.json`). Notices (the connection's, the
  commands') and a process's Log are left out. A mirror belongs to its
  session's start (`started_at` of its row, kept in it): another start
  drops it. One file per session (named by a hash of its host and id,
  which its first record names) of records, each with its length and a
  checksum: the beginning of a new mirror is written as a whole file
  (through a file beside it, renamed over it), what follows is appended
  within a second, as it comes, by the store's writer thread (the engine
  thread only serializes). iOS can end the app in the middle of an
  append: a record cut off or not written whole fails its length or
  checksum and is dropped with everything after it, and a deck mirror is
  read only up to its last offset, so a line is never taken as covered
  when it is not; the next append cuts the file there first. An append
  never follows a failed write of its file (it could join a new mirror's
  records to an old one's), and a mirror whose write failed is dropped. A
  mirror is read on the engine thread when its session opens (after what
  was handed to the writer for it is on disk): one file, as large as the
  transcript, whose parsing costs what applying its lines live did,
  which the driver does on that thread too. `mirrors.json`
  lists them, least recently opened first, with when each session's
  connection was last known to work: at most 20 sessions and 200 MB in
  all, the least recently opened dropped first, never the open session's.
  Mirrors grow only while their session is open; no session is followed
  in the background, and nothing is written to a session for them. With
  a store, only the last 2 deck transcripts switched away from are kept
  in memory (switching back and forth between two sessions rebuilds
  nothing): a transcript holds every message parsed, images too, and an
  iPhone has little memory to spare, while its mirror rebuilds it at once.
  Without a store (`ui render --live`, a second app process) nothing is
  mirrored and 8 are kept in memory, as before.
- **Links** (`babysit://open?host=…&session=…`, from a session's view or
  from the system) open the session they name, with `local` meaning the
  host of the session that shows the link. Any web page or document can
  open one, so a link to a host the app does not read sessions from (not
  a fixed host, not in `babysit hosts`, without listed rows) is refused with a
  notice: babysit is never asked to connect to it. Until `babysit hosts`
  (or, for a `ts://` host, this machine's tailnet name) is known, the
  link waits for its row as any open does and is refused then.
- **Actions on the open session** (`send_prompt`, `abort`, `dequeue`,
  `send_rpc`, `answer_dialog`, `cancel_outbox`,
  `set_view`, `load_earlier`) name the session the window
  shows; the engine refuses them when another session is open by then.
  That refusal is only the action's error, without a notice: it belongs
  to a session the window no longer shows (e.g. the old transcript's
  `earlier` row drawn before the window saw the switch).
- **Interrupt** (`abort`) is pi's Esc: the engine sends `clear_queue`,
  then `abort` (also when `clear_queue` fails, since `abort` alone goes on
  with the queued messages), and answers with the texts `clear_queue`
  took (matched to its response by a command id of the engine's own;
  none after 5 s without one). `dequeue` (pi's ⌥↑) sends only
  `clear_queue`. The window puts the texts back in the composer. Both
  take the live path, never the outbox: an interrupt that arrived late
  could stop a later run.
- **New Session** runs `babysit run` with an id of the app's own
  (`--id`, 8 hex digits). A `run` whose answer was lost (it failed in
  transport or timed out; babysit may have started it) is repeated with
  the same id up to three times (from 1 s, doubling, sooner on the
  wake); babysit refusing it because the id exists counts as started
  when that id's row runs the same command (`pi --mode rpc`) without a
  parent. So a lost answer never starts two sessions.
- **Stop** runs `babysit kill` only from an explicit action. Every session,
  the app's own too, needs a second, confirming Stop; a confirming Stop less
  than 500 ms after the first is the second click of a double-click and is
  ignored. Closing the window never stops a session.
- **`ui render --live`** only observes: its engine opens every session
  read-only (deck sessions are replayed), refuses every action that
  would write to, start, stop or rename a session, and neither reads nor
  writes the store (it renders what the hosts say now).

### Connections

The engine connects to more sessions than the one the window shows
(`engine::conns`). Every connection is one `OpenSession` (driver,
transcript, body, dialogs, connection state) in `Engine::conns`, by
session, with its mirror's recorder in `Mirrors::recs`;
`Engine::shown` says which one the window shows. The others are
background connections.

- One path builds a connection, shown or not: `Engine::connect_as` (its
  row decides how; a stored row's session connects as
  `OpenSession::unconfirmed` says, and is looked up in its host's full
  list when this run's list does not have it). Opening a session
  connects it, then shows it (`Engine::show`); showing a connected
  session only sets `Engine::shown`, and the one shown before stays
  connected.
- Every guard, handler and per-session step takes the session it acts
  on: the guards (`refusal(kind, target)`, `$.actions` is
  `availability(kind, target)`), the handlers (`send`, `submit`,
  `take_queue`, `answer_dialog`, `set_model`, ...), driver updates
  (`apply_updates(session, ...)`: each driver's pump names its session),
  row following, ending, reconnecting, dialog tracking and expiry,
  `needs_attention`, outbox delivery and responses, the mirror and
  keeping the transcript. Tasks and timers capture their session and look
  it up again when they run. What only the display needs works on the
  shown session alone: the screen poller, progress redraws while a
  backlog replays, `$.current` and its scrolling (`load_earlier`), the
  session opened last.
- An action on a session (`send_prompt`, `abort`, `dequeue`, `send_rpc`,
  `set_model`, `set_thinking`, `answer_dialog`,
  `cancel_outbox`; `Action::session_target`) and a read naming one
  (`Method::State`'s and a subscription's `session`) run against that
  session's connection: it is connected in the background if need be
  (without a row it waits as an open does, then is looked up in its
  host's full list), the work waits until the connection is usable (at
  most `HOLD_TIMEOUT`), and then the same guard and handler run with it
  as their target. Any other action's target is the shown session. A
  read builds `$.session`, `$.current`, `$.actions`, `$.log` and
  `$.screen` for it; the rest of `$` is the shown session's. A
  subscription naming a session stays bound to it, shown or not.
- The display's actions (`set_view`, `load_earlier`, `go_back`, `go_forward`,
  `open_adjacent_session`, the sheets) stay the shown session's.
- Lifetime: a background connection goes after `BACKGROUND_IDLE` (60 s)
  without an action, read or subscription naming it (a subscription
  holds it), beyond `MAX_BACKGROUND` (8; the least recently used goes),
  and when its session ends while connected. Going does what leaving a
  session does: its written prompts leave the outbox, its pending
  dialogs are kept in `waiting`, its transcript goes to the cache and
  its mirror, and a row looked up for it goes. The shown connection
  never goes for these reasons.
- Nothing of it changes what the human sees: the shown session, the
  selection and `$.session` stay; connecting raises no notice.

## Agent backends

The engine and the view do not know which agent a session runs; its
backend (`agent`) does. A backend provides:

- Detection (`agent::detect`): from a list row's command line, which
  agent it runs and who may write to it (`SessionClass`: an agent with
  `Access::Control` or `Access::ReadOnly`, or a process). The command
  line parsing (the program run directly, through a wrapper, or by a
  shell's `-c` script) is shared; a backend brings the predicates of its
  program and arguments. The kinds (`agent`, `subagent`,
  `process`) are the public names of the roles; a kind tells neither the
  agent nor the access, so the engine keeps a session's class
  (`Connection::class`) and uses its kind only for names (`$`,
  `state.json`'s filter).
- Capabilities (`Capabilities`): prompts, steering, interrupts, taking
  the queue back, dialogs, raw commands (`send_rpc`), whether the agent
  answers a command by its id, a status line, changing the model and the
  thinking level (`set_model`, `set_thinking`). The `$.session.can_*`
  flags and `needs_attention` follow them, and the engine refuses a
  command the controlled session's agent does not take.
- The control path (`ControlPath`): `Attached`, the backend's own driver
  of a controlled session (`agent::run_attached`: it attaches, proves
  the attachment with commands the agent answers, and writes the live
  commands), or `KeyedSend`, input through the outbox only, with the
  output followed by the read-only driver (`Connection::keyed`, a
  replay's body and mirror). An agent that answers nothing by an id
  (`Capabilities::acks_by_id` false) has its outbox entries leave once
  written.
- Reading: the lines a read-only transcript and a controlled one leave
  out when babysit can (`AgentId::transcript_skip`,
  `AgentId::controlled_skip`).
- Parsing: each line is parsed once (`AgentLine`), with what the engine
  needs to know about it (`LineFacts`: what the history keeps for a
  rebuild, the agent's answer to a command on a controlled session, a
  run settling), and applied by the agent's reducer to the common
  transcript.
- Encoding: the engine's commands (`AgentCommand`: a prompt that may
  steer, an interrupt, taking the queue back, a dialog answer, a raw
  command, a model or thinking level option) in the agent's format, the texts an accepted queue command
  took, and what a raw command is (`RawKind`: a prompt, which must not
  overtake the outbox, or a dialog answer).
- Transcript state: the transcript (`transcript::Transcript`) holds the
  common items and run state, and the agent's own state (`AgentState`,
  pi's `pi::state::PiState`: the status line's data, extension state,
  the queue, the reducer's bookkeeping). The backend makes `$.current`'s
  agent sections from it (`AgentData`): the common ones, `stats` and
  `footer` (the status line, `agent::status`: `StatsData`, `FooterData`
  and the formatting both agents share) and `model_settings`
  (`ModelSettingsData`, see below), and one section of the agent's own,
  null for the others: `$.current.pi` (`PiData`: `state`, `extension`,
  `queue`) or `$.current.claude` (`ClaudeData`). The UI's
  agent-specific blocks are conditioned on these sections (the built-in
  UI's ids start with `pi-` or `claude-`); everything else in it
  is common.
- Model settings: the current model and thinking level, and the options
  the agent offers for them, in `$.current.model_settings`. The app holds
  no models, levels or rules of its own: the options are what the agent
  reported while the session runs, and an option's `value` is the
  backend's (the engine and the UI pass it back). `set_model` and
  `set_thinking` take the live path, as `send_rpc` does: only while
  connected on an attachment, and only to an option offered now
  (the guards of `set_model` and `set_thinking`, `$.actions`: a model to switch to,
  more than one level). pi: the options come from
  `get_available_models` (asked when an attachment is first answered:
  pi reads it) and `get_available_thinking_levels` (the current model's,
  asked after each of the app's `get_state` answers, and forgotten when
  the model changes); a value is `<provider>/<modelId>`; a change is
  `set_model` or `set_thinking_level`, whose accepted answer asks for the
  state again (`set_model`'s answer has the new model, and pi reports
  `thinking_level_changed`, which the status line shows at once). The
  answers with the options are left out of the history (and so of the
  mirrors): a rebuild keeps the options of the transcript it replaces, the
  levels only for the same model. A pi without the commands answers them
  with an error, which shows nothing: there is no choice then. pi changes
  only the session (not its settings' defaults). A change another client
  or pi itself makes (an extension, the agent's own tool) shows once the
  app asks for the state again: after a run, or a change of its own.

Dispatch is a closed enum (`AgentId`: `Pi`, and `Claude`, the example
below) matched in the functions of `agent`, which call the agent's own
code (`pi::agent`, `pi::detect`, `pi::reducer`, `pi::sync`; `claude::*`):
no trait objects and no generic parameters on the engine. A transcript
knows its agent, so a line applied to it (a rebuild, a mirror) is parsed
in its format; a mirror is read in the format of its session's agent,
from its row (the mirror format carries no agent; an outbox entry does,
as it may be sent without its session open). New Session starts pi (the
default) or Claude (`claude -p --input-format stream-json --output-format
stream-json --verbose --replay-user-messages --permission-mode
bypassPermissions --disallowedTools Bash`, controlled, as babysit's
Claude plugin starts its agents: the app answers no permission prompt,
and shell commands go through `babysit_run`).

### Claude Code

`claude` (`claude::detect`, `claude::agent`, `claude::reducer`) is the
second backend (`Claude` in New Session), verified against Claude Code 2.1.352 and 2.1.353 (recorded output in
`tests/fixtures/claude-real-*.jsonl`, see `claude-real.README.md`).
Claude's code imports nothing of pi's (`claude::independence` checks it).

- Detection: a `claude` executable (by base name) with `--output-format
  stream-json` (two words or `=`), directly, through a wrapper or in a
  shell's `-c` script, as pi's is found. Controlled only when babysit
  runs `claude` itself with `--input-format stream-json` too: then the
  session's stdin is Claude's, which takes one line per message.
  pi's detection comes first: a command line that runs pi is pi's.
- Control path: `KeyedSend`. Its output is read by the read-only driver,
  leaving out `stream_event` (partial messages, which the complete
  `assistant` lines repeat) when babysit can (the reducer ignores them
  otherwise). A prompt is a stream-json user message
  (`{"type":"user","message":{"role":"user","content":[{"type":"text",
  "text":…}]}}`) sent through the outbox with `babysit send --key`, and
  leaves the outbox once written. A babysit without `send --key` fails
  its prompts (no attachment to fall back to).
- Steering: a message written while a turn runs is taken into it when
  the running tool returns; one `result` ends the turn.
- Interrupt (`abort`, Esc, ⌘.): `{"type":"control_request","request_id":
  …,"request":{"subtype":"interrupt"}}`, written by a one-off keyed send
  while the session is live, keyed by its request id; never through the
  outbox, which keeps entries across restarts: an interrupt written late
  would end a later run. Claude answers with a success
  `control_response`, then the running tool's error `tool_result`, the
  user text `[Request interrupted by user for tool use]` and a `result`
  with `terminal_reason: aborted_tools` (the notice `interrupted`). An
  interrupt while idle gets only the `control_response`.
  Unlike pi's Esc, it does not take back messages written mid-turn:
  Claude runs them after the interrupt's `result`, so there is no
  `dequeue` and an abort returns no texts. Claude 2.1.352 advertises
  interrupt variants that cancel or requeue them, but their format is
  undocumented; the app does not use them.
- Status line: the cost of the latest `result` (`total_cost_usd`, the
  process's so far), with ` (sub)` when `system`/`init` says
  `apiKeySource: "none"` (a subscription login; API-key logins are not
  verified); the context in use from the latest main-conversation
  `assistant` usage, of the window in the result's
  `modelUsage[<model>].contextWindow`; the model and the effort in use.
  Permission prompts (`can_use_tool`, which the neutral request seam can
  carry) and raw commands are not implemented, and the engine refuses
  them; so is a prompt longer than the outbox takes (100 KiB of JSON).
- Model settings: `init` names the model but no effort (2.1.352 and
  2.1.353 never send one, with or without `--effort`), so the app asks
  Claude with control requests, each a one-off keyed send as the
  interrupt is: once the session is live, `initialize` (its `models`:
  each option's `value`, `displayName`, `resolvedModel` and
  `supportedEffortLevels`) and `get_settings` (`applied.model` and
  `applied.effort`, resolved: the model's default effort when none was
  set). A change is `set_model {model}` or `apply_flag_settings
  {settings: {effortLevel}}` (for this session only; the user's settings
  files are not written), to an option on offer; the successful answer to
  a change this process asked for (its request id says so) makes it ask
  `get_settings` again. The reducer reads every successful answer by its
  shape, any client's and on a rebuild. The current option is the first
  whose `resolvedModel` is the model in use (`default` and `opus` may
  both stand for one); the effort levels are that option's. An effort
  changed outside the app shows at the next connection or change.
- Transcript: `system`/`init` starts a run (it is printed right after a
  prompt is written, at each turn's start). `assistant` text and
  thinking blocks go into an assistant item (the lines of one
  `message.id` into one item while nothing came after it), `tool_use`
  blocks into tool items finished by the `tool_result` of their id (an
  error with `is_error`). Prompts replayed with `--replay-user-messages`
  (`isReplay`) are user items; other user text is a user message.
  `result` ends the run (an interrupt's is the info notice
  `interrupted`, another error result an error notice). Gray rows:
  `init`, successful results, hooks that succeeded, tasks, thinking token
  estimates, `allowed` rate limits and control responses. Anything else
  shows raw, `system` records labelled `system/<subtype>`.

The app's prompts show in the transcript only when the session runs with
`--replay-user-messages`: otherwise Claude does not print them (verified),
so agents the app should follow are started with it.

Requests the agent waits on the user for go through a neutral seam
(`agent::request`): the transcript item `request` (`ItemBody::Request`),
the engine's `answered`, `answering` and `waiting`, `dialogs.json`, the
mirrors' dialog records and the outbox's answers use `PendingRequest`,
`RequestScan` and `Answer`, and `AgentCommand::Answer` is encoded by the
backend; gated by `Capabilities::dialogs`. pi maps its extension dialogs
into it (`pi::reducer` makes the items and scans its output for open
ones). `dialogs.json` keeps the format earlier versions wrote; a request
whose id is not its record's `id` also has `id`. Claude's permission
prompts (`control_request` `can_use_tool`) fit the same shape as a
`confirm`; they are not read yet. Still pi's: the attached driver (`pi::sync`,
whose state the engine keeps as an `agent::Controller`), including the
status commands and the probe that proves an attachment. The common
transcript keeps pi's shapes where they are its content: tool results and
content blocks, and the `raw` records components may read.

## Decisions

- Native Mac app in Rust and GPUI rather than SwiftUI: one codebase with the
  engine, and the design goal (a standard Mac look) is reachable with GPUI
  and GPUI Kit.
- UI in Luau, the built-in one through the same API as the user's plugins:
  whatever the app draws, a plugin can change, a part at a time and without
  a rebuild. An earlier JSON format had no code, so what it did not foresee
  needed a change in Rust, and changing one thing meant copying everything.
  Rust keeps what must be fast or shared: sessions, storage, the agents'
  formats, the primitives (text input, lists, Markdown, diffs) and actions.
- Plugins run with the user's rights, as an agent's extensions do. The only
  limits are those that keep the window from freezing.
- State in babysit, drawing in the app: babysit runs on every host and is
  already what agents use, so it is the one source of truth. The app keeps
  pi knowledge (session kinds, transcripts) so babysit stays pi-agnostic.
- An engine inside the app separates the state built from babysit streams
  from the view, so the window holds only view state.
- A control socket into the running app rather than a separate headless
  engine: the human and the agents share one engine and one selection, an
  agent can show the human a session or a sheet, and what only the app
  has (the open session, the outbox) is reachable. It is a Unix socket of
  this user only, served through `EngineHandle` like the window, so an
  agent's action passes the same guards; a notice says what an agent
  changed in the human's view.
- Agent backends are a closed enum in the core, not trait objects or
  generic parameters: the engine keeps transcripts, driver state and
  mirrors in long-lived structs, and the view sees only `$`, so a new
  agent is added in the core, matched in the few functions of `agent`.
- Prompts go through an outbox with `babysit send --key` instead of the
  attachment: on a train the attachment rarely works long enough, and
  input an attachment accepted just before it broke can be lost. The key
  is a generic idempotent send in babysit; what is pi's (command ids,
  accepting by pi's response, ending a torn JSONL line) stays in the app.
- The store is a cache of babysit, not a second source of truth: no
  conflict resolution, a store that cannot be read is dropped and read
  again from babysit, and what it kept decides nothing about a session
  (whether it runs or ended) until this run's list confirms it. Only the
  outbox is the app's own, and babysit's keys make sending it again safe.
- Mirrors keep what a transcript was built from, not the transcript: the
  reducer changes with the app, and a transcript rebuilt through it
  always looks as the running app builds it. They replace most of the
  in-memory cache of transcripts, which an iPhone has little memory for.
- `babysit events` instead of polling: polling all hosts moved about 5 MB
  every 5 s. `--recent` (babysit 0.28.0) keeps the snapshot to recent
  sessions; every session of a host is 2-5 MB. Running sessions first
  (`--recent 1s`, `--cmd-max`, babysit 0.32.0): the default filter shows
  running pi sessions, and the six hours of ended ones were 99.5% of what
  every start and reconnect moved; they are read when something needs
  them.

## babysit:// links

The bundle registers the app as the handler of the `babysit` URL scheme.
`babysit://open?host=<host>&session=<id>` (both values percent-encoded; `host`
is `local`, an SSH destination or `ts://<name>` and defaults to `local`) opens
that session in the window, as a click on its row does, and brings the app to
the front. It works whether the app is running or the link starts it. The
babysit pi extension's widget rows link to these URLs, so clicking a running
session in pi opens it in the app. Such a link clicked inside the app (in the
status line or a tool block's header) opens its session in that window
directly.

`local` names the machine that made the link. A link clicked in the view of
a session on another host (a pi session on `ts://yusuke-t4` names the
sessions it starts there `local`) opens the session on that host; a link
from outside the app keeps `local` as this Mac. A link naming this Mac's own
tailnet host (`ts://<name>`, as `babysit tailnet status --json` reports its
node `babysit-<name>`) opens the local session. A link opens its session
whether or not the filter or a closed host section hides its row. The list
holds only running sessions and, when needed, those that ended in the last
6 hours (`--recent`), so a session not in the rows is found as any is (see
The list above): its host's ended rows first, then, when its host lists
fine without it, the host's full list (`babysit list --json`, once, 2-5 MB),
and it opens as that row says: a
pi session that ended long ago opens read-only, without a row in the
sidebar. When the full list has no such session either, a notice says it
was not found (or that the full list could not be read). Any other open of
a session missing from its host's list (`open_session`) is looked up the
same way before it falls back to a read-only Log.

Links with another action, without a
`session`, or with a host that is empty, starts with `-` (it would be
read as an option of `babysit` or `ssh`) or holds whitespace or control
characters are ignored with a warning on stderr. Try one with
`open 'babysit://open?host=local&session=<id>'`.
