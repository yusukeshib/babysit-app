# AGENTS.md

Guidance for coding agents working on babysit-app. Build, test and release
steps are in [docs/development.md](docs/development.md); the UI definition
format is in [docs/ui-definition.md](docs/ui-definition.md).

## Seeing what the app shows

An agent cannot capture the screen (`screencapture` has no permission), so
check the UI with `babysit-app ui render`, which draws a UI definition to a
PNG without a window. Read the PNG to see the result.

```sh
B=/Applications/Babysit.app/Contents/MacOS/babysit-app   # the installed release
mkdir -p ../tmp
$B ui default > ../tmp/default.json

# Against the real hosts, as the app would show them now:
$B ui render ../tmp/default.json --live --session local/<babysit-id> \
  --out ../tmp/live.png --width 1400 --height 900

# Against recorded output, reproducibly:
babysit log --raw -s <babysit-id> > ../tmp/session.jsonl
$B ui render ../tmp/default.json --fixture ../tmp/session.jsonl \
  --out ../tmp/fixture.png
```

- `--session` takes `HOST/ID` (`local/ID`, `ts://name/ID`). The output is
  twice `--width` x `--height` in pixels.
- To check a change before it is released, render with the working tree's
  build instead: `cargo run -p babysit-app -- ui render ...`, and pass the
  edited `crates/babysit-app-core/src/ui/default.json` as the file.
- `--live` is always read-only: a deck session renders as a read-only one.
  Parts that only a session with full control shows (the model and
  thinking menus in the status line, the prompt controls) are not drawn as
  the app draws them for that session. Check those in the code and the
  data model (`crates/babysit-app-core/tests/fixtures/data-model-golden.json`),
  or ask the user for a screenshot.
- The render uses the light appearance; the user's app may be dark.
- Keep the PNGs in the workspace's `tmp/`, not in the repository.
