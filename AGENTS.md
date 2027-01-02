# AGENTS.md

Guidance for coding agents working on babysit-app. Build, test and release
steps are in [docs/development.md](docs/development.md). The UI is written
in Luau (`crates/babysit-app-core/src/ui/default.luau`) with the API users'
plugins have: [docs/plugins.md](docs/plugins.md). What it lacks goes in
that API, never in a way only the built-in UI can use, and wording,
symbols and layout go in Luau, not in Rust. The test `ui_text`
(`crates/babysit-app-core/tests/ui_text`) fails when Rust shows text or an
icon of its own, or decides by the device or a width; an exception goes in its
`allowed.rs` with the reason. In Luau, what depends on room goes by
`ctx.view.narrow` or `compact`; `touch` is for what a finger needs.

## Transparency above all

The app's first principle ([docs/design.md](docs/design.md#principles)):
the user must be able to see everything that happens. Every message,
event and record the agents and their tools send is shown, including
messages sent for the model only (`display: false`), extension entries
(`entry_appended`) and events the app does not know.

- Never drop, filter or hide something because it looks redundant,
  internal, noisy or unknown. Do not propose it either.
- Presentation (font, color, collapsing, grouping) may change how
  something reads, never whether it can be seen.
- When this conflicts with another principle or a request for a cleaner
  view, transparency wins; ask the user before going against it.
- The one exception the user chose, as a compromise to revisit: the gray
  rows (`Item::quiet`) are hidden by default behind a Settings choice
  ([docs/design.md](docs/design.md#principles)). Do not widen it: unknown
  records and anything the agent displays always show.
- This is about the app and its built-in UI. A user's plugin may show and
  hide what it wants: it is their choice, and nothing marks what is gone.

## babysit is not pi's

babysit runs and records any command, not only pi or coding agents; its
features (`--skip-json`, `send --key`, ...) are generic. Everything that
knows pi or another agent (what its records mean, which are duplicates,
how to show them) belongs in this app
([docs/architecture.md](docs/architecture.md#decisions)). Never solve an
app problem by teaching babysit an agent's format; ask the user before
proposing any babysit change for the app.

## Seeing what the app shows

An agent cannot capture the screen (`screencapture` has no permission), so
check the UI with `babysit-app ui render`, which draws the UI to a
PNG without a window. Read the PNG to see the result.

```sh
B=/Applications/Babysit.app/Contents/MacOS/babysit-app   # the installed release
mkdir -p ../tmp

# Against the real hosts, as the app would show them now:
$B ui render --live --session local/<babysit-id> \
  --out ../tmp/live.png --width 1400 --height 900

# Against recorded output, reproducibly:
babysit log --raw -s <babysit-id> > ../tmp/session.jsonl
$B ui render --fixture ../tmp/session.jsonl \
  --out ../tmp/fixture.png
```

- `--session` takes `HOST/ID` (`local/ID`, `ts://name/ID`). The output is
  twice `--width` x `--height` in pixels.
- To check a change before it is released, render with the working tree's
  build instead: `cargo run -p babysit-app -- ui render ...`.
- `--live` is always read-only: a deck session renders as a read-only one.
  Parts that only a session with full control shows (the model and
  thinking menus in the status line, the prompt controls) are not drawn as
  the app draws them for that session. Check those in the code and the
  data model (`crates/babysit-app-core/tests/fixtures/data-model-golden.json`),
  or ask the user for a screenshot.
- The render uses the light appearance; the user's app may be dark.
- Keep the PNGs in the workspace's `tmp/`, not in the repository.
