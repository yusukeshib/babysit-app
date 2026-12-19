# Control socket

The running Mac app (and the Linux development build) serves its engine on a
Unix socket, so other processes, the `babysit-app` CLI and agents, can act on
and ask the app the human is looking at. The window and every client share one
engine: one open session, one set of sheets. The iOS app has no socket.

The `babysit-app` command line (`action`, `actions`, `schema`, `state`,
`watch`, `wait`; see [the README](../README.md#command-line)) is a client
of this socket: each command connects, says `hello` with its actor and
sends its requests. Its `--socket <path>` (hidden) connects to another
socket, as its tests do.

## Where, and who may connect

- `~/.config/babysit-app/control.sock`, next to `ui.json`.
- The folder is made 0700 and the socket 0600; a peer whose uid is not the
  app's (`getpeereid` on macOS, `SO_PEERCRED` on Linux) is disconnected at
  once. There is no TCP.
- The app binds it as it starts. When another app answers on it, the new
  start hands over (see `activate`) and ends; a socket nobody answers on
  (left by an app that ended) is removed and bound again. The app removes it
  when it quits.

## Protocol

JSON Lines: one request per line, one response line for each request, in
order.

```json
{"id": 1, "method": "hello", "actor": "pi 01512bb8", "protocol": 1}
{"id": 1, "result": {"app_version": "0.2.4", "protocol": 1}}
```

A response is `{"id": n, "result": ...}` or `{"id": n, "error": "..."}`.
A line that is not a request gets `{"id": n or null, "error": ...}`.

### Methods

- `hello {actor?: string, protocol: 1}`: says who the client is. Its later
  actions are that agent's (the default, without a hello, is `cli`). The
  result is `{app_version, protocol}`; another protocol is an error.
- `action {action: <action>}`: runs an engine action, an object tagged by
  `name` (see `schema` `actions`), exactly as the window's: the same guards
  (`$.actions`), and actions on the open session name it with `host` and
  `id` and are refused for another one. The result is the engine's,
  `{"rev": n, ...}`: revision `n` shows the action's effect.
- `state {path?: string, min_rev?: n}`: the data model `$` with every field,
  or the value at `path` (`$`, then `.key` and `[index]` segments, as in UI
  definitions; a missing value is `null`). With `min_rev`, the answer waits
  until revision `min_rev` is published. The result is `{rev, value}`: the
  state now, which shows revision `rev`.
- `schema {which: "data" | "actions" | "ui"}`: the data model's JSON Schema,
  the actions (`{"schema": <JSON Schema of an action>, "actions": [{name,
  description, args: [{name, required, description, kind}]}]}`, built from
  the engine's actions as `x-actions` is from the definition's), or the UI
  definition schema (`babysit-app schema`).
- `subscribe {uses?: {...}}`: makes the connection a subscription. After its
  response (`{}`), each line is an event: a snapshot, then patches, as the
  window gets them (`engine::protocol::Event`):

  ```json
  {"event": "snapshot", "rev": 7, "data": {...}, "header": {...}, "actors": []}
  {"event": "patch", "rev": 8, "ops": [...], "header": {...}, "actors": [{"agent": "pi 01512bb8"}]}
  ```

  `actors` names who took the actions of the revision (`"human"`, or
  `{"agent": name}`); patches are coalesced, so it can name several, and it
  is empty when only the hosts changed it. Every revision comes, with empty
  `ops` when nothing the subscription reads changed. `uses` leaves out the
  large raw fields it does not read (the definition's `DataUses`; each one
  missing is `true`); by default it gets every field. A subscribed
  connection takes no other request (each gets an error); open another
  connection for them.
- `activate {session?: {host, id}}`: internal, for a second start of the
  app: brings the window forward and, with `session`, opens it as a
  `babysit://` link from outside would (the human's action).

### Notices

An agent's action that changes what the human sees (`open_session`,
`open_link`, `open_adjacent_session`, `go_back`, `begin_new_session`,
`begin_rename`, `begin_rename_host`, `show_settings`, `new_session`,
`stop_session`, `rename_session`, `rename_host`, `send_prompt`, `abort`)
shows an info notice in `$.deck.notices` once it succeeds, for example
`pi 01512bb8: opened 4f39 on local`. A failed action shows its failure as
the window's actions do.
