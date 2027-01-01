# Control socket

The running Mac app (and the Linux development build) serves its engine on a
Unix socket, so other processes, the `babysit-app` CLI and agents, can act on
and ask the app the human is looking at. The window and every client share one
engine: one open session, one set of sheets. The Rename and
Settings sheets are the window's to open and close: their actions are in
`$.app.requests`, and `view` shows whether they are open. The iOS app has no
socket.

The `babysit-app` command line (`action`, `actions`, `schema`, `state`,
`watch`, `wait`, `view`, `screenshot`, and shortcuts such as `open`,
`prompt` and `stop` that send the same actions; see
[the README](../README.md#command-line)) is a client
of this socket: each command connects, says `hello` with its actor and
sends its requests. Its `--socket <path>` (hidden) connects to another
socket, as its tests do.

## Where, and who may connect

- `~/.config/babysit-app/control.sock`, next to `plugins/`.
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
  (`$.actions`). Actions on a session name it with `host` and `id`, shown
  or not (see Sessions that are not shown). The result is the engine's,
  `{"rev": n, ...}`: revision `n` shows the action's effect.
- `state {path?: string, min_rev?: n, session?: {host, id}}`: the data
  model `$` with every field, or the value at `path` (`$`, then `.key` and
  `[index]` segments; a missing value is `null`).
  With `min_rev`, the answer waits until revision `min_rev` is published.
  The result is `{rev, value}`: the state now, which shows revision `rev`.
  With `session`, `$.session`, `$.current`, `$.actions`, `$.log` and
  `$.screen` speak of that session, shown or not (see Sessions that are
  not shown); `min_rev` does not apply then.
- `schema {which: "data" | "actions"}`: the data model's JSON Schema,
  the actions (`{"schema": <JSON Schema of an action>, "actions": [{name,
  description, args: [{name, required, description, kind}]}]}`, built from
  the engine's actions).
- `subscribe {uses?: {...}, session?: {host, id}}`: makes the connection a
  subscription; with `session`, its `$` speaks of that session as
  `state`'s does (whichever session the window shows, then or later),
  and the app keeps its connection while the subscription lasts (a session that cannot be connected fails the
  request). After its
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
  large raw fields it does not read (`DataUses`; each one
  missing is `true`); by default it gets every field. A subscribed
  connection takes no other request (each gets an error); open another
  connection for them.
- `view {node?: string, all?: bool}`: what the window shows now. The
  window draws one frame for the request and records each node of the UI
  as it draws it (the same evaluation as the pixels; nothing
  is recorded between requests). The result:

  ```json
  {"rev": 12, "window": {"width": 1200, "height": 820, "scale": 2},
   "root": {"id": "root", "type": "row", "visible": true, "disabled": false,
            "bounds": [0, 0, 1200, 820], "children": [...]},
   "shortcuts": [...], "context_menu": {"actions": [...]}}
  ```

  A node has `id`, `type`, `element_id` (its id made unique in a component
  or a list row, when it differs), `visible`, `disabled`, what it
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
  field, `dismiss_toast`, `attach_files`, `download`, `scroll_to_end`, `show_list`,
  `hide_list`, a menu's `select`), `function` (a function of a plugin or of the built-in UI, which
  only the window runs), `none` (it does nothing now), `error`
  or `invalid`. `enabled` and `reason` are the `$.actions` entry of the
  engine action it comes to (a text field's `send_prompt` is the
  engine's), as the window applies it: while it is not enabled the
  window runs nothing for it, and draws its node disabled (`disabled`)
  whatever the component says (see Handlers in
  [plugins.md](plugins.md)). A `virtual_list` has the rows drawn on screen only, each
  with its `index`, and `rows: {first, last, count}`. What is drawn
  over the rows (`JumpToEnd`) follows them, without an `index`. `shortcuts` are the
  commands' keys, `context_menu` an open context menu. With `node`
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

### Sessions that are not shown

Every action on a session (`send_prompt`, `abort`, `dequeue`,
`set_model`, `set_thinking`, `send_rpc`, `answer_dialog`,
`cancel_outbox`; `rename_session` and `stop_session`
always did) and every read (`state` and `subscribe` with `session`)
takes any session, shown or not. Agents should always name the session:
then a call's result does not depend on what the human has open.

- The app connects to a session that is not shown in the background,
  as it would to open it (its list row says how; a session without a
  row is waited for, then looked up in its host's full list, as an open
  is), and the action or read waits until that connection is usable (a
  deck session has reported its dialogs, a read-only one has read its
  backlog; at most as long as an open waits for a row). Then the same
  guard and the same handler run against that connection: an action
  is refused for the same reasons, with the same messages, as on the
  shown session (`$.actions` read with `session` says them).
- Nothing the human sees changes: the shown session, the selection and
  `$.session` (without `session`) stay. Connecting raises no notice; an
  agent's action raises its usual notice, naming the session.
- A background connection stays for 60 s after the last action, read or
  subscription naming it (a subscription keeps it while it lasts), at
  most 8 are kept (the least recently used goes), and it goes when its
  session ends. Showing a session connected in the background only moves
  it; the session shown before stays connected in the background.
  Leaving a connection keeps its dialogs and transcript, as leaving the
  shown session always did.
- A session no row has is refused: `nope on local is not in the session
  list`.
- The display's actions (`set_view`, `load_earlier`, `go_back`, `go_forward`,
  `open_adjacent_session`, the sheets) stay the shown session's: naming
  another one is refused by their guard, so `$.actions` read for another
  session says they cannot run, with that reason.
- A read naming a session gets the records of its connection's window
  (as the window shows them); there is no way to read records older than
  that window for a session that is not shown (`load_earlier` is the
  display's).
- `$.outbox` lists every session's outbox entries, in the order they
  were queued, each with `host` and `id` besides the fields of
  `$.session.outbox` (`key`, `kind`, `state`, `text`,
  `can_cancel`, ...). It is built only for clients that read it: the
  socket's clients get it (as every field) unless their `uses` leave it
  out (`{"outbox": false}`).

### Notices

An agent's action that changes what the human sees (`open_session`,
`open_link`, `open_adjacent_session`, `go_back`, `go_forward`, `begin_new_session`,
`begin_rename`, `begin_rename_host`, `show_settings`, `new_session`,
`stop_session`, `rename_session`, `rename_host`, `send_prompt`, `abort`)
shows an info notice in `$.deck.notices` once it succeeds, for example
`pi 01512bb8: opened 4f39 on local`, also for an action on a session that is
not shown (`... : sent a prompt to 4f39 on local`, `... : interrupted 4f39 on local`). A failed action shows its failure as
the window's actions do.
