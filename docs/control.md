# Control socket

The running Mac app (and the Linux development build) serves its engine on a
Unix socket, so other processes, the `babysit-app` CLI and agents, can act on
and ask the app the human is looking at. The window and every client share one
engine: one open session, one set of sheets. The iOS app has no socket.

The `babysit-app` command line (`action`, `actions`, `schema`, `state`,
`watch`, `wait`, `view`, `screenshot`, and shortcuts such as `open`,
`prompt` and `stop` that send the same actions; see
[the README](../README.md#command-line)) is a client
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
- `view {node?: string, all?: bool}`: what the window shows now. The
  window draws one frame for the request and records each node of the UI
  definition as it draws it (the same evaluation as the pixels; nothing
  is recorded between requests). The result:

  ```json
  {"rev": 12, "window": {"width": 1200, "height": 820, "scale": 2},
   "root": {"id": "root", "type": "row", "visible": true, "disabled": false,
            "bounds": [0, 0, 1200, 820], "children": [...]},
   "shortcuts": [...], "context_menu": {"actions": [...]}}
  ```

  A node has `id`, `type`, `element_id` (its id made unique in a list
  row or `for_each`, when it differs), `visible`, `disabled`, what it
  shows (`text`, `label`, `tooltip`, `value` of a text field or select,
  `placeholder`, `symbol`, `open` of a collapsible, `selected`, ...),
  `bounds` (`[x, y, width, height]` in points, in the window;
  `shown_bounds`: its part not clipped, when it differs), `actions` and
  `children`. Each action is `{on, kind, action, enabled?, reason?,
  label?, when?, error?}`: `on` says what runs it (`click`, `submit`,
  `change`, `dismiss`, `reach_start`, `menu`, `context_menu`, `key
  <key>`), `action` is resolved as running it now would resolve it
  (`{"name": ..., ...}`), and `kind` is `engine` (an action the socket's
  `action` runs too), `local` (only the window carries it out: `send_prompt` from a text
  field, `dismiss_toast`, `attach_files`, `show_list`, `hide_list`, a
  menu's `download` or `select`), `none` (it does nothing now), `error`
  or `invalid`. `enabled` and `reason` are the `$.actions` entry of the
  engine action it comes to (a text field's `send_prompt` is the
  engine's), as the window applies it: while it is not enabled the
  window runs nothing for it, and draws its node disabled (`disabled`)
  whatever the definition says (see Whether an action can run in
  [ui-definition.md](ui-definition.md)). A `virtual_list` has the rows drawn on screen only, each
  with its `index`, and `rows: {first, last, count}`. `shortcuts` are the
  definition's keys, `context_menu` an open context menu. With `node`
  (an id, else an element id), the result's `root` is that node's
  subtree (an error when no such node is drawn); with `all`, the nodes
  whose `visible` is false come too (`"visible": false`, no bounds).
- `screenshot {node?: string, scale?: number}`: what the window shows
  now as a PNG, `{rev, width, height, scale, screen_hash, png_base64}`.
  The window draws one frame for the request and its renderer renders
  the frame's scene into an offscreen texture (as `ui render` does; not
  a capture of the screen): sheets, toasts, text fields, scroll
  positions and the window's size as shown. `scale` is pixels per point
  (default: the window's); `node` cuts the image to that node's part of
  the window. `screen_hash` is a hash of the pixels: the same image, the
  same hash.

  Only the window answers `view` and `screenshot`: an app served without
  one answers `no window`.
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
