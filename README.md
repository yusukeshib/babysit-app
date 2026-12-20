# babysit-app

A Mac and iOS app for watching and steering coding agents: every
[babysit](https://github.com/yusukeshib/babysit) session on every host.

Transparency comes first: the app shows everything the agents and their
tools send, so you can see all that happens. Nothing is dropped or hidden
because it looks redundant, internal or unknown; presentation may change
how something reads, never whether it can be seen. See
[Design](docs/design.md#principles).

babysit itself is generic (it runs and records any command); all
knowledge of pi and other agents lives in this app.

## Install

- Mac: download `babysit-app-<version>-arm64.dmg` from the
  [latest release](https://github.com/yusukeshib/babysit-app/releases/latest)
  and drag Babysit.app to Applications. It updates itself.
- iOS: TestFlight (invitation only).

## Build

```sh
scripts/patch-deps.sh   # once after cloning
cargo run --release -p babysit-app
```

## Command line

The Mac app's executable (`/Applications/Babysit.app/Contents/MacOS/babysit-app`)
also acts on and reads the running app, over its
[control socket](docs/control.md). A human and agents share one window:
an agent's action shows to the human as theirs does, with a notice
naming the agent.

- `action <name> [key=value | key:=json]...` (or `--json '<action>'`):
  runs an action as the window does, with the same guards. Prints the
  app's result, `{"rev": n, ...}`.
- `actions [<name>] [--available] [--offline]`: the actions, one per
  line; with a name, its arguments and their JSON Schema; with
  `--available`, whether each can run now and why not (`$.actions`).
- `state [--path P] [--min-rev N] [--rev]`: the data model `$`, or the
  value at a path, as JSON. `--min-rev` waits until the app has published
  that revision.
- `watch [--path P]`: the state's events as JSON Lines, or with `--path`
  `{rev, actors, value}` each time the value there changes.
- `wait --path P (--equals JSON | --changed | --truthy) [--timeout 30s]`:
  waits until the value holds and prints `{rev, value}`.
- `schema [--ui | --data | --actions] [--offline]`: a JSON Schema: of UI
  definitions (the default), of `$` or of the actions.
- `view [--node ID] [--all] [--json]`: what the window shows now, one
  node a line (`button#id "Label" [disabled] -> action(arg=value)`):
  the UI definition as the window drew it, with the text shown, whether
  each node is disabled, and its actions resolved as a click would run
  them (`[window]` marks one only the window carries out). A list has
  only the rows it drew. `--all` adds the nodes whose `visible` is false.
- `screenshot [-o out.png] [--node ID] [--scale N] [--json]`: what the
  window shows now as a PNG, drawn offscreen by the app (no screen
  recording permission), and prints its path (`--json`: `{path, rev,
  width, height, scale, screen_hash}`; the same pixels give the same
  `screen_hash`).

```sh
# Act, then read the state that shows the action: no race.
rev=$(babysit-app action open_session host=local id=4f39 | jq .rev)
babysit-app state --path '$.session.status' --min-rev "$rev"

# Wait until the open session is live (exit status 4 on timeout).
babysit-app wait --path '$.session.status' --equals '"live"' --timeout 1m

# Follow which session the window shows.
babysit-app watch --path '$.session.id'
```

`key=value` passes a string, `key:=json` any JSON value. Actions are
those of `--as <name>`, else `babysit <id>` inside a babysit session
(`$BABYSIT_SESSION_ID`), else `cli`. `--launch` starts the app when it is
not running. Exit status: 0 done, 1 refused by the app (a guard, a bad
argument), 2 usage error, 3 the app is not running, 4 timed out.
`state`, `watch`, `wait` and `action` print JSON: indented on a terminal,
one line in a pipe (`--json`: always one line).

## Docs

- [Design](docs/design.md)
- [Architecture](docs/architecture.md)
- [Control socket](docs/control.md): the protocol the command line speaks
- [UI definition](docs/ui-definition.md)
- [Development](docs/development.md): tests, iOS builds, releases, updates, GPUI Kit
