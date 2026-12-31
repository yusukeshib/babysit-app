# UI definition

The UI is made of components written in Luau. Your plugins replace, wrap and
add to them, without a rebuild; what they do not name stays as it is.
`babysit-app schema` prints every node, prop, action and the data model
(`x-data-model`).

The move to Luau is under way: so far the transcript's tool rows are made of
components, and the rest comes from an internal definition in the format
below, which cannot be replaced.

## Files and commands

- `~/.config/babysit-app/plugins/` (or `--ui PATH`, a folder of plugins or
  one plugin). A plugin is a `NAME.luau`, or a folder with an `init.luau`,
  which loads its other files with `require("./name")`. They load by name.
- The files are watched on the Mac: an edit applies when it is saved. A
  plugin that does not load keeps its last good version, and the others are
  not affected. A part that fails or takes too long gives way to the one it
  replaced; a plugin that is always too slow is off until it is saved again.
  The app shows that there are errors;
  `~/.config/babysit-app/plugins.status.json` says which.
- A plugin is code that runs with your rights: only add ones you trust.

```lua
local ui = require("babysit/ui")

-- Wrap a component. `original` is the one before.
ui.replace("ToolName", function(item, ctx, original)
  return (original():gsub("^babysit_", ""))
end)

-- Say how a tool is shown: values, or functions of the item. Fields: name,
-- icon, summary, preview, preview_lines, body, row.
ui.tool("babysit_wait", { name = "wait", icon = "tool" })
```

```sh
babysit-app ui default                 # the built-in components
babysit-app ui check PATH --json       # {ok, errors}; exit 1 when one does not load
babysit-app ui render [PATH] --fixture records.jsonl [--sessions list.json] --out shot.png
babysit-app ui render [PATH] --live [--session ts://host/ID] --out shot.png
```

`ui render` renders offscreen, without a window. With `--fixture` it replays
recorded session output through the reducer (recorded sessions and session
lists are in `crates/babysit-app-core/tests/fixtures/`). With `--live` it reads
the real babysit hosts with the app's saved filter, opens `--session` and
renders once every host's list and the session have loaded: what the app
would show now. It never writes to a session: every session is opened
read-only (a deck session is replayed from its output, as an exited one
is), and actions that would write to, start, stop or rename a session are
refused.

## Format

```json
{
  "version": 1,
  "layout": { "id": "root", "type": "column", "children": [ ... ] },
  "templates": [
    { "name": "user", "match": { "kind": "user" },
      "layout": { "id": "u", "type": "column", "surface": "accent_band",
                  "children": [ { "id": "t", "type": "text", "text": "{{ item.text }}" } ] } }
  ],
  "shortcuts": [ { "key": "cmd-n", "action": "begin_new_session" } ]
}
```

- **Nodes**: containers (`row`, `column`, `scroll`, `pressable`,
  `collapsible`, `sheet`, `toast`, `toast_stack`), repetition (`for_each`), content (`text`, `spans`, `markdown`, `icon`,
  `raw_json`, `images`, `progress`, `virtual_list`) and controls (`textarea`, `select`, `button`,
  `menu_button`). Every node needs a stable `id`; any node can have
  `visible: "<condition>"`. A `select`'s options are the array at
  `options`; for options that are objects, `option_value` and
  `option_label` (interpolated with `item`, the option) give each one's
  value (`$.input.<id>`) and label. A select in a sheet starts again from
  its `default` each time the sheet is shown. `"searchable": true` puts a
  search field in its menu, for long lists (the default Settings sheet's
  fonts).
- **Repetition**: a `for_each` (`{"type": "for_each", "items":
  "item.choices", "children": [...]}`) puts its children once per element
  of the list in its parent container, in its place (a `row` with a
  `for_each` of buttons and a Cancel button after it is one row of
  buttons); alone (a template's root) they go in a column. Inside, `item`
  is the element, as in a menu entry's `for_each`, so `ui check` resolves
  `item.` paths against the element's type; elements carry what their
  actions need (a select dialog's `item.choices` each have the dialog's
  `request_id`). Element ids get the element's index. No textarea,
  select or list goes inside one.
- **Text fields in templates**: a `textarea` inside a template is one
  field per list item (created when the item appears, dropped when it
  goes; its `value` is set from the item when created, e.g. `{{
  item.prefill }}`). In that item's actions (its buttons, its `submit`)
  `$.input.<id>` is the item's own text, so a dialog's Submit and the
  field's Return send what was typed into that dialog. It keeps focus
  while the user types into it (the composer takes it back after a click
  outside text fields). It takes `placeholder`, `variant`, `submit`,
  `max_rows`, `grow`, `disabled` and `value`; `ui check` reports
  `autofocus`, `keys`, `change` and `shortcut` on it, and a textarea
  inside a `for_each`. Fields are told apart by the item's `key`, so `ui
  check` also rejects one in a template matching items without a `key`
  (every list item in `$` has one today); the window gives such an item
  no field. A reloaded definition's `submit` and `disabled` apply to the
  fields there already; their text stays.
- **Requests (dialogs)**: a `request` item is a request the agent waits
  on the user for, whichever agent asks (pi's extension dialogs today;
  earlier versions named the kind `extension_ui` and the default
  definition's template `extension-dialog`, now `dialog`): `select`,
  `confirm`, `input` or `editor`, with a flag per method
  (`is_select`, `is_confirm`, `is_input`, `is_editor`, and `is_text` for
  input or editor), `choices` (select: `{request_id, value, index}` per
  option), `pending`, and `response`: how it ended (`cancelled`,
  `confirmed: true`, `answered: <value>`, `closed` when the run it was
  asked in settled or the session ended so pi no longer waits, or `timed
  out`; an extension command's dialog, asked outside a run, is not closed
  by runs settling). `answer_dialog`
  answers one: `{"name": "answer_dialog", "value": "{{ item.value }}"}`
  (select, input, editor), `"confirmed": true` / `false` (confirm) or
  `"cancelled": true` (any); its `request_id` defaults to the item's
  (a dialog item or one of its `choices`). `ui check` reports an
  `answer_dialog` without exactly one answer; the engine refuses an answer
  the method does not take, one to a dialog that no longer waits, and a
  second one while the first is being written (a warning toast).
  Dialogs pi asked before the app attached are found in the output before
  it, and those a session was left with pending are kept, and shown too
  (see [architecture.md](architecture.md)). The default template shows the
  title and message, then, in a session the app controls and while the
  dialog is pending, one button per option (select), a text field with
  Submit (input; editor, prefilled), Confirm and Deny (confirm) and
  Cancel, disabled while the session is not `connected`; afterwards how
  it was answered. A session the app cannot answer in (read-only, or
  ended) shows the request (its options or prefilled text) and how it
  ended; a read-only one adds "The session's owner answers this
  request."
- **Needs attention**: `$.session.needs_attention` is true while the open
  session is connected and a dialog in it is pending; a session row's
  `needs_attention` is that for the open session and for each session
  connected in the background (see Connections in
  [architecture.md](architecture.md)), and stays for a running
  session left with a dialog pending until the dialog times out or the
  session, opened again, shows its dialogs (the session list does not say whether a
  session waits, so a dialog asked in a session the app has not opened
  since does not show). The default sidebar shows an orange dot. A
  client reading `$` with a `session` (see [control.md](control.md))
  gets `$.session`, `$.current`, `$.actions`, `$.log` and `$.screen` of
  that session; the window always reads the open session's.
- **Wrapping rows**: a `row` with `"wrap": true` puts children that do
  not fit on further lines, as inline blocks in text (`gap` spaces them
  both ways). The default dialog template lays out a select's options so.
- **Fonts**: a text's `style` decides its face: the `code` styles (and
  `diff`) are the monospaced font, the others the UI font, also inside a
  `mono` container. Buttons and text fields are always the UI font.
  `mono` sets the face of what has no style of its own (Markdown, raw
  JSON). The two fonts are SF Pro and SF Mono unless the user chose others
  in Settings (`set_font`); a definition names no family.
- **Resizable containers**: a `row` or `column` with a fixed `width` can
  have `"resizable": {"min": 200, "max": 480}` or
  `"resizable": {"min": 200, "leave": 400}`. The user then resizes it
  by dragging its right edge (a 6 px handle inside the edge with the
  column-resize cursor; it draws nothing, so the edge looks like its
  `separator`). The width stays at least `min` and at most `max` (when
  given) and the window's width less `leave` (when given; never under
  `min`). A narrower window narrows it while it is that narrow; the
  user's width stays saved. `width` is the default and must lie within
  `min` and `max` (`ui check` reports an error
  otherwise, as for `resizable` on a `scroll`, without a `width` or inside
  a template). The app saves the width by node `id` in
  `~/.config/babysit-app/window.json` when a drag ends and applies it at the
  next start, clamped to the node's limits.
- **Dropping files**: a `row`, `column` or `scroll` in `layout` can have
  `"drop_files": "<textarea id>"`. Files dropped onto it (e.g. from
  Finder) are inserted into that textarea at its cursor as absolute paths,
  separated by spaces and single-quoted for a shell where needed, and the
  textarea gets focus; the container is tinted while files are dragged
  over it. Nothing is inserted while the textarea is hidden or disabled.
  While the open session is on another host, the files are uploaded to
  that host first (babysit 0.27.0, `babysit put`) and their paths there
  are inserted once uploaded; progress and failures show in toasts
  (`$.view.toasts`), and folders are not uploaded. `ui check` reports an id that is not a textarea of `layout`, and
  `drop_files` inside a template. The default definition drops onto its
  `main` column, into the composer.
- **Attaching files**: the window-only action `attach_files` (`{"name":
  "attach_files", "value": "<textarea id>"}`) opens a file picker and puts
  the files chosen into that textarea as dropped files go (uploaded first
  to a session on another host, with the same toasts). On iOS a menu
  asks first: "Photo Library" (PhotosUI's picker: images as JPEG, videos
  as movie files, several at once) or "Files" (UIKit's document picker:
  what the Files app shows, any file, several at once). Either hands the
  app copies in its temporary directory, and each copy is removed once its upload ended,
  whether it worked or not (at once when it does not go in: a folder, or
  the textarea hidden or disabled). On the Mac it is an Open panel (files
  only, several at once). Cancelling puts nothing in; nothing goes in
  while the textarea is hidden or disabled. `ui check` reports a `value`
  that is not a textarea of `layout` (as for `drop_files`; a template's
  own textarea is not one). The default definition shows it on touch
  screens only: a paperclip button (`touch-attach`) before the composer's
  text field, disabled while the composer is (`$.actions.send_prompt`).
- **Touch screens and narrow windows**: `$.view.touch` is true in the
  iOS app (no hover, no right click), and `$.view.compact` when a touch
  window is narrower than 700 pt (an iPhone); `$.view.narrow` when the
  node with id `main` (the session column) is drawn narrower than
  600 pt, on any device (the Mac too; it follows the window and the
  session list's width, from the frame after it changes). A compact window shows the
  session and `$.view.hide_list` is true: the window shows the node with
  id `sidebar` in a drawer from the left over the whole window instead.
  The leading edge swipe or `show_list` opens it; `hide_list`, opening a
  session or a swipe to the left on it closes it; it stays open while no
  session is. In a window that is not compact the leading edge swipe
  goes Back. `hide_list` is false elsewhere, so the Mac shows both. A `row` or `column` with `"fill":
  "<condition>"` takes the remaining room instead of its `width` while
  the condition holds (and cannot be resized then): the default
  definition's sidebar fills a compact window. For touch, it adds a
  header "⋯" menu with what a row's context menu has, a back button in
  compact windows, and, without `local`, a field to enter the first host
  (`add_host`) while `$.hosts` is empty; the other hosts are found
  through it, and there is no other way to add or remove hosts. The window keeps
  its content clear of the status bar, the notch, the home indicator and
  the keyboard on its own.
- **Hidden and overlaid containers**: a `row` or `column` can have
  `"hidden": "<condition>"`. While it holds, the container keeps its
  place and size in the layout but is not drawn, and nothing in it takes
  clicks, keys or focus (a textarea in it is not the composer); `visible`
  instead removes a node from the layout. A `row` or `column` with
  `"overlay": true` is drawn over its parent container, filling it, and
  takes no room (or gap) of its own. Together they let one node take
  exactly the room of another: the default definition keeps the
  composer's row laid out but hidden for a session the app cannot write
  to, and shows the read-only note over it, so the rest of the window
  stays where it is whatever the text size. `ui check` reports either on
  a `scroll`.
- **The composer**: the first textarea with `autofocus` has keyboard focus
  whenever it is shown and enabled, no sheet (and no image preview) is
  open and no other textarea has focus; printable keys typed while focus
  is outside text fields go into it. Return runs its `submit`; ⇧Return and
  ⌥Return insert a line break.
- **Keys**: a `button` or `textarea` of `layout` can have `"shortcut":
  "cmd-."`: the key presses the button (runs its `action`) or focuses the
  textarea while the node is shown and enabled, and does nothing
  otherwise. Keys for actions no button shows go in the top-level
  `shortcuts`: `{"key": "cmd-n", "action": "begin_new_session", "when":
  "<condition>"}`. A sheet is modal, as on macOS: while one is shown,
  only the buttons and textareas of the topmost sheet take keys, and
  `shortcuts` and File > New Session do nothing; while a menu or the
  image preview is open, no definition key does. A textarea's `keys`
  (entries of the same form) run while it has focus and is enabled and no menu, preview or sheet is
  open; they go first, and may also be `escape` or `alt` with a named key
  (`alt-up`); the action's textarea is that one. A key is written as GPUI writes keystrokes: modifiers
  (`cmd`, `ctrl`, `alt`, `shift`) and a key joined by `-` (`cmd-shift-k`,
  `cmd-.`, `ctrl-enter`, `f5`); it needs `cmd` or `ctrl` unless it is an
  F key. `ui check` reports an invalid key, a key bound twice (in any
  spelling: `cmd-shift-k` is `shift-cmd-k`), a `shortcut` inside a
  template, and keys the window keeps: text editing (⌘A/C/V/X/Z, the
  readline ⌃ keys, selection keys), the text size (⌘+, ⌘-, ⌘0), ⌘Q, ⌘H,
  ⌘M, GPUI Kit's inspector (⌥⌘I) and ⇧F10 (`babysit_app_core::ui::shortcut`
  lists them). Esc (but in a textarea's `keys`), Return and the arrow keys
  are the window's too (sheets, menus, the composer).
  ⌘←, ⌘→, ⌘↑ and ⌘↓ move the caret in a text field (to the line's start
  and end, and the text's); a definition may bind them all the same: the
  window runs its binding while focus is not in a text field or the
  focused one is empty, and moves the caret while it has text. ⌘[ and ⌘]
  (indenting in GPUI Kit's code editors) are a definition's always, in a
  text field too.
  The default definition binds ⌘N (`begin_new_session` in `shortcuts`:
  the New Session sheet, as the `+` at the right of the sidebar's
  titlebar opens it), ⌘F (the Filter), ⌘. (`abort` in
  `shortcuts`, while a run streams, `$.current.streaming`), in the
  composer Esc (`abort`, the same) and ⌥↑ (`dequeue`), each also only
  while the engine takes the action (see Whether an action can run),
  and in `shortcuts` ⌘[ / ⌘← (`go_back`), ⌘] / ⌘→ (`go_forward`) and
  ⌘↑ / ⌘↓ (`open_adjacent_session`, `previous` / `next`); File > New
  Session runs the key bound to `begin_new_session` and shows it (the
  definition's keys are bound before the menus are set, from launch on).
- **Markdown shows all of its text**: a `markdown` node shows HTML tags and
  comments (`Vec<String>`, `<system>`) as written instead of dropping them,
  and link and footnote definitions nothing refers to. `<br>` is a line
  break. The default definition shows both the agent's replies and the
  user's messages, which other agents also send, as Markdown.
- **Selectable text**: `text`, `markdown` and `raw_json` can be selected
  and copied (⌘C), except inside a `pressable`. A collapsible's toggle
  target toggles on a click, not on a drag that selects its text. On iOS
  the system's own selection does it (see Focus, selection and drops in
  `design.md`), only on what no sheet or menu covers.
- **Toggle targets**: a `collapsible` opens and closes only on a click (a
  tap on iOS) on its chevron or on its toggle target, both with the
  pointer cursor; the rest of the header (a summary, the room beside it,
  a status) does nothing on a click, so a click there never toggles the
  block by accident, and its text is selected by a drag. The target is
  the header node named by the collapsible's `toggle` (its id, e.g.
  `"toggle": "tool-name"`; a node of the header, not inside a
  `for_each`, or the checker reports an error). Without `toggle` it is
  the header's leading element: the header itself, or for a `row` or
  `column` the leading element of its first shown child (none when that
  is a `for_each`: then the chevron alone toggles). Only the target's own
  box is the button (as wide as its content, or the remaining room with
  `grow`). The default tool template names the tool's name; the message,
  raw and running-children collapsibles and items without a template use
  the leading element (the role, the type, the summary line, the kind).
  Element ids: `{id}-toggle` is the chevron, `{id}-toggle-label` the
  target, `{id}-head` the whole header row.
- **Collapsed previews**: a `collapsible` with `"preview": N` shows its
  first N children after the header while it is closed, instead of the
  others (the body, shown while open). The default tool template uses it
  for pi-style previews (`item.preview_text`, `item.preview_hint_above`,
  `item.preview_hint_below`). An edit block (`item.has_diff`) starts open
  (`"open": "item.has_diff"`) so its diff shows as in pi; collapsed, it
  is the header alone. A call of any tool that states its purpose in a
  `description` argument (not blank) has that as `item.description`
  (trimmed; empty when none) and, made one line, as `item.summary`, and
  no preview (`item.has_preview` is false): collapsed, it is the header
  alone, and its arguments and result are in the body. The user's toggle
  is kept per item key, so it survives new output. On a touch screen a
  collapsible in a list item starts closed whatever its `open` says; one
  in the layout (the running children) follows `open` there too, and its
  toggle is kept per session. A layout collapsible with `"remember":
  true` (the running children) keeps that toggle in `state.json` (the
  engine's `set_collapsible`, sent by the window on a toggle), so the
  session's page shows it so again after other sessions and restarts;
  `$.session.collapsibles` maps its node id to the saved open state.
- **Runs and links**: a `spans` node (`{"type": "spans", "value":
  "$.current.footer.spans", "style": "numeric"}`) draws one line from a
  list of runs `{text, url, tint, quiet}`, cut at the end: a run with a
  `url` is a link in the accent color that opens on a click (a
  `babysit://open` link opens its session in this window, as a click on
  its row does, its `local` host meaning the open session's host; `http`
  and `https` links open with the system; a file path, absolute, from
  `~/` or relative to the session's working directory, percent-decoded,
  is a file on the open session's host, downloaded and opened as a file a
  tool names is on a click; links of any other scheme do not open). The
  links of a `markdown` node open the same way, so a reply's
  `[name](~/dir/a.png)` opens the file. `tint` colors a run
  and `quiet` makes it tertiary. A click on a link does nothing else: in
  a collapsible's toggle target it does not toggle the block. `separator` is
  plain text drawn between the runs in the tertiary color (e.g. `" · "`).
  It keeps a line's height without runs. `$.current.footer` is the
  status line (pi's stats, then the extensions' statuses and one-line
  below-editor widgets, with OSC 8 hyperlinks as links and other escape
  sequences dropped).
- **Linked text**: a `text` node with a `url` (`{{ path }}`
  interpolation, e.g. `"url": "{{ item.summary_url }}"`) is a link while
  the URL is not empty: in the accent color with the pointer cursor and
  the URL as its tooltip, opening as a `spans` link does on a click, which
  does nothing else (in a collapsible's toggle target it does not
  toggle). It still truncates like plain text; with `grow` it takes the
  remaining room, but only the text is the link, so a click beside it
  reaches what is under it (a toggle target toggles). An empty `url`
  leaves it plain text. A `text` node with an `action` (and no
  non-empty `url`) is the same kind of link, without a tooltip: a click
  runs the action (with the template's `item`) and does nothing else.
- **Code text**: a `text` node with a `language` (`{{ path }}`
  interpolation, a file's name, e.g. `"language": "{{ item.file }}"`)
  highlights its code in Xcode's colors when syntect knows the file's
  language (from its extension, or names such as `Makefile`); a `diff`
  text highlights the code after each line's `- ` / `+ ` / `  ` marker.
  A `diff` text (`- ` removed, `+ ` added, `  ` context lines) shows
  changed lines on a faint band of their color and, between a removed
  line and the added line paired with it, the changed words on a
  stronger one, with or without a `language`. Empty or unknown: no
  highlighting. Text over 256 KiB, or with a line over 4096 bytes, is
  shown plain: no highlighting and no changed words. A tool item's `item.preview_file` is the file its
  preview is the content of (a `write`'s), empty when the preview is a
  result.
- **File text** (Mac): a `text` node with a `file` (`{{ path }}`
  interpolation, e.g. `"file": "{{ item.file }}"`) names a file on the
  open session's host while the path is not empty. Its context menu has
  Download, which saves the file to ~/Downloads (`name 2.ext` when
  `name.ext` is there; a toast says how it went), and the text
  dragged out of the window (to the Finder, the Desktop, ...) is
  downloaded where it is dropped. A relative path starts at the session's
  working directory, `~` at the home directory there; the host needs
  babysit 0.26.0 (`babysit cat`). The text is not selectable; it is
  underlined with the pointing hand under the pointer, and a click
  downloads the file to ~/Downloads as Download does and opens it with
  its default app when it is a document or media (`txt`, `md`, `json`,
  `yaml`, `yml`, `toml`, `csv`, `tsv`, `log`, `diff`, `patch`, `pdf`,
  `png`, `jpg`, `jpeg`, `gif`, `webp`, `heic`, `tif`, `tiff`, `bmp`,
  `mp3`, `wav`, `m4a`, `aac`, `mp4`, `mov`, `m4v`; only a failure is
  told in a toast); anything else is shown in the Finder, and a toast
  says so. A file on this Mac (the `local` host) is opened, or shown in
  the Finder, where it is, without a copy (only a path that names nothing
  as written goes through `babysit cat`, which tries more spellings).
  Every downloaded file is marked as downloaded from the
  internet (`com.apple.quarantine`), as a browser marks what it saves,
  so Gatekeeper checks it when it is opened. The click is the
  file's alone (a collapsible's toggle target under it does not toggle).
  With `grow` only the text is the file. On iOS it has no context menu
  and no drag; a tap downloads the file into the app's temporary
  directory and previews it with Quick Look (any kind; its share button
  saves it to Files or sends it elsewhere), and the copy is removed when
  the preview closes. A tool item's
  `item.file` is the `path` or `file_path` argument its summary shows, in
  full (empty when the summary is something else); the default tool
  template gives it to its summary.
- **Tool links**: a tool result (partial or final) may carry links in
  `details.links`, an array of `{"text": string, "url": string}`; entries
  without a non-empty string `text` and `url` are ignored. The latest
  result that carries `details.links` gives a tool item's `item.links`
  (`[{text, url}]`, texts made one line; empty when none) and
  `item.has_links`. With exactly one link, `item.summary_url` is its
  `url` and `item.links_shown` is empty; otherwise `item.summary_url` is
  empty and `item.links_shown` is `item.links`. The default tool template
  makes its summary a linked `text` (`url` `item.summary_url`), so one
  link (e.g. the babysit session a `babysit_run` call started) is the
  summary itself, and draws `item.links_shown` with a `spans` node in the
  header, collapsed or open, after the summary and before the status,
  separated by ` · `; the summary is cut first, the links only when the
  row is still too narrow.
- **Sheets**: a `sheet` is shown while its `visible` holds. When it is
  shown, its `focus` textarea (default: its first textarea) gets keyboard
  focus, with its text set to its `value` (empty without one) and
  selected, so typing replaces it: the Rename sheet's field has `"value":
  "{{ $.app.sheets.rename.title }}"`. Esc or a
  click outside runs its `dismiss`. A sheet taller than the window
  stays inside it and its children scroll; on an iPhone a swipe down
  dismisses it only while they are scrolled to the top. A sheet without a textarea takes the
  keys from the composer while it is shown. `ui check` reports a `focus`
  that names no textarea of the sheet.
- **Stop confirmation**: the first `stop_session` of any session sets
  `$.deck.confirm_stop` (`host`, `host_label`, `id`, `label`, `kind`,
  `read_only` for a session the app only reads, and `owned_elsewhere`
  for one its owner may still need: read-only, or a child of another
  session such as a subagent); a second one kills it, and `cancel_stop` (or any other
  action but `load_earlier`) drops it. The default definition asks in a
  sheet.
- **Menu buttons**: a `menu_button` shows an `icon` or a `text` (one of
  them; `{{ path }}` interpolation, in its `style`, default `caption`,
  cut at the end, a fill on hover), e.g. the status line's model. With
  `"searchable": true` (Mac) its menu shows what is typed at its top and
  only the items whose label has it (any case), under their headers;
  Backspace takes a character away, Return chooses the highlighted item
  (the first one left). A menu taller than the window scrolls. A
  `label` entry with `for_each` can have a `group` (a path, e.g.
  `item.group`): each run of elements of one group gets a header with
  its name.
- **Drag and drop**: inside a template, a `pressable` with `"drag":
  "<type>"` can be dragged with the mouse (not on a touch screen, where
  a press scrolls the list: offer the same in its `context_menu`). A
  `pressable` with `"drop": [{"accepts": "<type>", "action": ...}]` is
  highlighted while one of a type it accepts is over it, and a drop runs
  that entry's action with its own `item`; `$.drag` is the dropped
  pressable's item. The default definition drags session rows onto a
  user section (its heading, its empty-section hint, or a session in it)
  to move them there, and onto a host or type heading or a session in no
  section to move them out; and section headings onto another to take
  its place.
- **Context menus**: a `pressable` can have a `context_menu` (a right
  click or Control-click opens it; on a touch screen, a long press, which
  then does not run the row's `action`), with the entries of a `menu_button`.
  Menu entries can have a `visible` condition.
- **Nested rows**: a `pressable`'s `indent` is extra room before its
  contents (the selection still spans the row); `level`, a path to a
  whole number (e.g. `item.depth`), adds `indent` once more for each
  level.
- **Placeholders**: a `pressable` without an `action` runs nothing on a
  click (its `context_menu`, if any, still opens).
- **Double clicks**: a `pressable` runs its `action` on the first click
  of a double click only; the further clicks run nothing (a double click
  on a session row opens it once, and on a host header toggles it once).
- **Toasts**: a `toast` is a notice floating at the top center of its
  parent, just under the title bar, over the content: it takes no room,
  so nothing moves when it appears. It is a pill on the toast material
  (translucent; dark in dark mode, light in light mode, with a hairline
  border and a shadow) with its children in a row, then, when it has a
  `dismiss` action, a small round close button (✕) that runs it. It
  shows while its `visible` holds. `gap` spaces the children (default
  10) and `max_width` caps its width (default 560; text without
  `truncate` wraps). Toasts on their own overlap. A `toast_stack` (only
  in `layout`, not inside another) stacks its toasts instead: it floats
  at the top center of its parent and puts its children one under the
  other (`gap`, default 8), typically a `for_each` over `$.view.toasts`
  with one `toast` in it (`ui check` accepts a toast there, and reports
  one inside any other template or `for_each`). A toast of a stack tells
  the window while the pointer is on it, by its element's `key`. Put
  either in the root, after the content and before any sheets (later
  siblings draw on top). The window draws the layout's `toast_stack`
  once, over the whole window (clear of the status bar and the notch),
  not inside the pages: on an iPhone its toasts show over the session
  list too and stay put while a page slides in or out. It is drawn over
  the image preview and under sheets and menus. `ui check` checks `dismiss` like a sheet's.
  `$.view.toasts` holds, newest first and at most 3 (an older one pushed
  past them is dropped), the engine's notices (`$.deck.notices`: what
  the user's actions did, and commands the app could not send), the
  window's own (an action it could not carry out, an upload or
  download, the engine stopped), the app update and the result of
  babysit > Check for Updates…. Each has a `key`, a `level` (`info`,
  `success`, `warning`, `error`, `progress`, with a boolean per level),
  a `title`, a `detail` (empty without; also as `error_detail` for an
  error and `secondary_detail` otherwise, for conditions), for progress with a bar
  `has_bar`, `fraction` (0 to 1, null when unknown) and `percent_text`,
  and `restart` when it offers Restart to Update. Info and success toasts
  go after about 4 s, not while the pointer is on them (except one that
  offers an action); warnings and errors stay until closed; progress
  stays until its result replaces it. `dismiss_toast` closes one (by
  default the item's `key`): an engine notice is dismissed in the engine,
  a window notice goes, the update toasts close as `dismiss_update`
  closes them. The default definition draws them all in one stack
  (`toasts`): an icon by level (an `i` for info, a check for success,
  the warning sign in orange for warnings and errors, a spinner for
  progress), the title, the detail in red under it for errors (in the
  secondary color otherwise; for a file's download how much of it has
  arrived, "12.3 MB / 48.0 MB"), a progress bar with its percentage while
  an update or a file downloads (indeterminate while the size is unknown), Restart to Update when offered, and ✕. Check for
  Updates… shows "Checking for Updates…" at once, then "Downloading
  babysit X.Y.Z…" with the bar, "Verifying babysit X.Y.Z…", and its
  result: "babysit X.Y.Z is ready" (the update toast), "babysit X.Y.Z
  is up to date" or "Could not check for updates" with why. An offered
  update shows "babysit X.Y.Z is ready" with Restart to Update,
  "Installing babysit X.Y.Z…" while it installs, and the error after a
  failed install, with Restart to Update to retry. The app menu's
  Restart to Update (X.Y.Z)… and Check for Updates… items are the
  window's, not the definition's.
- **Progress bars**: a `progress` node draws a bar for `value`, a path
  to the fraction done (0 to 1); a value that is not a number draws an
  indeterminate bar. `width` fixes its width, else it fills the row.
  The `spinner` symbol of an `icon` turns. The `busy` symbol shows one,
  two, then three dots, about three steps a second, each as wide (the
  default sidebar draws it at a busy session row's trailing edge, before
  the attention dot, and keeps the kind icon); a
  window redraws for it only while it draws one. An `icon` with `"pulse":
  true` fades out and back in for as long as it shows (something under
  way; the default layout's orange connection dots).
- **Tool names**: a tool item's `tool_name` is the name the agent
  calls; its `tool_display_name` is the name to show, which the default
  definition uses: `server › tool` for an MCP tool named
  `mcp__server__tool` (the convention of Claude Code and pi's MCP
  adapters, e.g. `executor › execute`), and `tool_name` for any other.
  Template `type`s match `tool_name`.
- **Symbols from data**: an `icon`'s `value` (`{{ path }}`
  interpolation) names a symbol the data chooses, drawn instead of its
  `symbol` when the text names one (`symbol` otherwise, e.g. for an
  empty text). A tool item's `tool_symbol` is such a name: for pi's
  built-in tools `terminal` for `bash`, `file_text` for `read`,
  `file_pen` for `edit`, `file_plus` for `write`, `search` for `grep`
  and `find`, `folder` for `ls`, and `tool` (a wrench) for any other
  tool; the default definition shows it instead of the tool name in a
  narrow session column (`$.view.narrow`). A message item's
  `role_symbol` is one too: `info` for `system`, `terminal` for
  `bashExecution`, `extension` for `custom`, `summary` for
  `compactionSummary` and `branchSummary`, and `message` (a speech
  bubble) for any other role; the default definition shows it instead of
  the role there likewise.
- **Back and Forward**: on the Mac, `go_back` and `go_forward` go
  through the sessions shown, as a browser does: every change of the open
  session is a visit (a click in the sidebar, `open_adjacent_session`, a
  `babysit://` link, a new session), and a visit after `go_back` drops
  the ones ahead. Sessions no longer listed are passed over. The engine
  keeps the last 100 visits, in memory. On a touch screen there is no
  `go_forward`, and `go_back` shows the open session's parent session (the
  listed session it was started from, its `parent` resolved as the
  sidebar nests it: on its own host first, else on any host); in a
  compact window the page slides out as a pop. Without a listed parent
  it shows the session list: a compact window opens the drawer, and a
  wide one, where the list is beside the session already, does nothing.
  The leading edge swipe runs it too.
  `$.actions.go_back.enabled` and `$.actions.go_forward.enabled` say
  whether the engine has a session to go to (the engine refuses
  `go_back` without one; a compact window opens its drawer itself, so
  there `go_back` is not disabled while a session is open). The
  default definition's header starts with a Back button and, on the Mac,
  a Forward button (chevrons, disabled while those are false; in a compact window while no session is
  open).
  `open_adjacent_session` opens the session of the sidebar row above
  (`"direction": "previous"`) or below (`next`) the open one's: the
  session rows of `$.sessions` (the filter's, in the sidebar's order by
  host or by type, without those of closed sections), stopping at either
  end; when no row is the open
  session's, `next` opens the first row and `previous` the last.
- **Images**: clicking an image of an `images` node opens it in the
  window's preview, where a pinch or a double click (double tap) zooms it
  (Esc or its close button closes it; on the Mac also a click outside it
  while not zoomed in, on iOS a drag away or a pinch well below its
  fitted size; see [design.md](design.md)).
  On the Mac an image, in the transcript or the preview, downloads as a
  file text does (Download in its context menu, to ~/Downloads, or
  dragged out of the window), named `image-<hash>.<ext>`.
- **Roles, not values**: appearance is chosen by role names (text `style`,
  `surface`, `tint`, button and textarea variants, `symbol`); see
  [design.md](design.md). Symbols include `list` (bulleted lines: the
  default definition's session list buttons), `settings` (a gear) and
  `minus`, and `paperclip` (attach files); `sidebar` stays for definitions that use it. There are no colors or font sizes in a definition.
- **Whether an action can run**: the engine decides it, from its state
  (`$.actions.<name>`, `{enabled, reason}`, one entry per engine action).
  A definition can narrow what it allows, never widen it: while
  `$.actions.<name>.enabled` is false for the engine action an element
  or a key comes to, the window treats it as disabled whatever its
  `disabled` and `when` say. A button or a textarea (by its `submit`) is
  drawn disabled, a menu item (a `menu_button`'s or a context menu's) is
  dimmed and runs nothing, a key (`shortcuts`, a textarea's `keys`, a
  `shortcut`) does nothing, and any other place that runs an action (a
  `pressable`, a sheet's `dismiss`, `on_reach_start`) runs nothing. The
  window-only `send_prompt { input }` of a composer is the engine's
  `send_prompt`; `show_list`, `hide_list`, `dismiss_toast` and
  `attach_files` are the window's alone; `go_back` in a compact window
  with a session open is not disabled (it opens the drawer without a
  parent). `babysit-app view` shows the same: such a node `[disabled]`,
  its action `[not now: <reason>]`. The guard does not depend on the
  action's arguments, so it holds for every row of a list alike.
  `disabled` still says when to disable more (the default definition
  writes `!$.actions.<name>.enabled` where it did before, to be read
  plainly), and `visible` what to show: the composer shows while the
  session is `writable`, its Stop button while a run streams.
  `ui check` reports a path into `$.actions` that names no engine
  action (a warning), a `disabled` that reads another action's entry
  than its node runs (a warning: likely a slip), and the fields
  `$.actions` replaced as errors naming what to use: `$.session.can_send`
  (`$.actions.send_prompt.enabled`), `can_dequeue`, `can_abort` (with
  `$.current.streaming`), `can_set_model`, `can_set_thinking`, and
  `$.app.nav.can_go_back` (`$.actions.go_back.enabled`). A definition
  with an error does not load: the app keeps the definition it shows
  (the built-in one at launch) and says why in the load status
  (`plugins.status.json`, `$.view.ui`).
  `ui render` draws what the app would: its engine is a preview, whose
  `$.actions` leaves out what it refuses only for lacking a transport,
  the session's driver or the right to write (`--live` only observes),
  so a recorded session's composer, Stop and New Session draw enabled.
  `--live` opens a deck session read-only, as it is: its composer stays
  disabled.
- **Bindings**: paths start at `$` (the data model) or `item` (inside a
  template), then `.key` / `[index]`. Conditions are `path` or `!path`;
  strings interpolate `{{ path }}`. There is no expression language.
  `ui check` resolves every path (bindings, conditions, interpolations,
  action arguments, list sources and template `when`) against the data
  model in `x-data-model`. An `item` path resolves against the items of the
  template's `match.kind` (any kind for `*`), the elements of a
  `for_each` node's or a menu entry's `for_each` list, or (in a
  `select`'s `option_value` and `option_label`) its options. A path that does not resolve evaluates to `null`
  (an empty text, a false condition), so it is a warning naming the nearest
  key (`$.session.can_stopp`: did you mean `can_stop`?). So is a template
  whose `kind` no list has, and a list source (`virtual_list` and
  `for_each` items, a menu entry's `for_each`, `select` options, `spans`
  and `images` values) that resolves to a single value or an object: it
  shows nothing.
- **Reaching a list's start**: a `virtual_list` can have
  `"on_reach_start": <action>`, run when its first item is drawn (it
  scrolled into view); again while it stays in view, but not before the
  engine answered the last one. The default transcript runs
  `load_earlier`, which reads the output before a transcript
  (shown as its first item, of kind `earlier`) and does nothing when there
  is none or while it loads; the default log list does the same for a
  process's Log view (its first row, of kind `log_earlier`).
- **Jumping to a list's end**: a `virtual_list` with `follow_tail` (the
  default) shows a round ↓ button at its bottom right while it is
  scrolled away from its end; the button scrolls it to the end, where it
  follows new items again. There is nothing to declare for it.
- **Templates** render `virtual_list` items: the first whose `match` fits
  (`kind`, optional `type` and `when`) wins. `type` is the record type of a
  `raw` item, the role of a `message` and the tool name of a `tool` (e.g.
  `{"kind": "tool", "type": "my_tool"}` before the generic tool
  template); items of other kinds have no type. `ui check` warns about a
  `type` on such a kind, and about a template that an earlier one always
  takes the items of (the same kind or `*`, no `type` or the same one,
  and no `when`). Items without a template show as
  a collapsed raw-JSON row, so new pi record types stay visible. A `raw`
  item (records shown as they are: unknown ones, and those that change
  nothing else, such as `turn_start` or a command response) has `label`
  (its type; an `entry_appended`'s entry type, e.g. `usage`), `preview`
  (one line of its fields but the type), `count`, `grouped`, `record`
  and `records`.
- **Gray rows**: `$.current.items` leaves out what the agent's interface
  does not display (`display: false` messages and the records pi's
  terminal does not show, never unknown ones) unless
  `$.current.quiet_shown`; the actions `show_quiet_records` and
  `hide_quiet_records` set it for every transcript, `toggle_quiet_records`
  flips it (saved, off by default).
- **Actions** (a name, or an object with `name` and arguments):
  `send_prompt`, `abort`, `dequeue`, `send_rpc`, `set_model` and
  `set_thinking` (an option of `$.current.model_settings`: its `value`,
  by default the item's), `answer_dialog`,
  `cancel_outbox` (an entry of `$.session.outbox`,
  by its `key`, by default the item's), `open_session`,
  `open_adjacent_session`, `new_session`,
  `stop_session`, `cancel_stop`, `rename_session`, `set_filter`, `toggle_filter`,
  `reset_filter`, `toggle_host`, `set_group_by` (`value`: `host`,
  `kind` or `parent`; divides `$.sessions` into a section per host or per type of
  session, or lists it without sections, each session under its parent, saved in `state.json`; not part of the filter, so
  `reset_filter` keeps it), `set_sort_by` (`value`: `recent` or
  `label`; orders each section's rows of `$.sessions` newest first or by
  label (title, else id, case-insensitively A to Z), saved in
  `state.json`; `reset_filter` keeps it), `toggle_group` (`value`: `agents`,
  `subagents` or `processes`, by default the item's
  `group`: opens or closes a type's section, saved apart from the
  hosts' sections); the user's sidebar sections: `create_section`
  (`value`: its name; with `session`/`host`, that session moves into
  it), `rename_section` (`value`), `delete_section` (its sessions go
  back to their own sections), `move_section` (`to`: the id of the
  section whose place it takes, e.g. a `section` item's `prev` or
  `next`), `toggle_section` (opens or closes it), each taking
  `section`, by default the item's; `move_to_section` (a session by
  `session`/`host`, the item's, or the open one; `section`: the
  section's id, empty to move it out of every section; a session is in
  one section at most), and `begin_new_section` (`session`/`host`
  optional) / `begin_rename_section` (`section`), which open the Section
  sheet (`$.app.sheets.section`: `new`, `section`, `name`, `host`, `id`;
  `cancel_rename` closes it). Sections are saved in `state.json`;
  `reset_filter` keeps them. `$.sessions` starts with each user section,
  in order, empty ones too: a `section` item (`key` `section:<id>`,
  `section`, `label`, `first`, `collapsed`, `count`, `empty`, `prev`
  and `next`: the neighbours' ids or null), then its sessions babysit
  lists, whatever the filter shows and however it is grouped; they are
  moved there, not shown in their own sections. Ended sessions stay.
  Grouped by parent, a session in a section that shown sessions nest
  under keeps its place in the tree as a `section_parent` item, so its
  children stay under it: `key` (`section_parent:<host>/<id>`),
  `depth`, `session_kind` with its flags, `host`, `host_label`, `id`,
  `label`, `section`, `section_label` and `mixed_hosts` (true); it is a
  placeholder, which `open_adjacent_session` skips, and the default
  definition draws it dimmed and without an action. Session rows have
  `section` and `section_label` (null outside a section) and
  `section_choices` (one per section: `section`, `label`, the row's
  `host` and `id`, and `current`; for a menu's `for_each`), and a
  row whose section holds more than one host's sessions has
  `mixed_hosts`),
  `add_host` (a host followed besides the transport's own, saved in
  `state.json` once it answers; one that does not is refused with an error
  toast), `rename_host` (`host`, by default the item's; `value`: the host's
  label, set on the host with `babysit host-label`, which needs babysit
  0.40.0 there; empty removes it; it closes the host's Rename sheet),
  `hide_host` / `show_host` (`host`, by default the item's: Hide While
  Offline. A hidden host is left out of `$.sessions`, `$.filter` (its
  counts and `host_items`, unless the filter names it) and
  `$.host_items` while its list is not followed, and shows while it is;
  it is listed in `$.hidden_hosts` and saved in `state.json` until
  `show_host`, also when it comes back; Reset Filter keeps it; `local`
  cannot be hidden),
  `reconnect` (connect again at once, without waiting for the retry),
  `set_view`, `load_earlier`, and the app's actions, also the engine's
  (the app carries out the clipboard and the install for it):
  `copy_text` (puts `text` on the clipboard; a session
  row's `info` is the session as another host names it), `attach_files`
  (window-only, see Attaching files), `go_back` / `go_forward` (see Back and Forward), `show_list` / `hide_list` (see Touch screens), `begin_new_session` / `cancel_new_session` (the New
  Session sheet, where the host and the agent are chosen; `$.app.sheets.new_session.host` is the `host` given, else the
  open session's, else `""`, `$.app.sheets.new_session.hosts` the hosts to
  choose from, `{host, label}`, and `$.app.sheets.new_session.agents` the
  agents, `{agent, label}` (`pi` first, the default of `new_session`'s
  `agent`; `claude` runs Claude Code in stream-json mode). On the Mac a `host` given needs no
  choice: it runs `new_session` with pi at once on that host, without the sheet), `show_settings` / `hide_settings` (the Settings sheet;
  on the Mac babysit > Settings… (⌘,) runs `show_settings`.
  `$.app.sheets.settings` while it is open, with `text_size` (`{text, smaller,
  larger, normal}`: the size as shown, `13 pt` on the Mac or `120%` on
  iOS, whether there is a smaller and a larger step, and whether it is the
  normal size), `fonts` (`{family, label}` per font to choose from, the
  system's first with an empty `family` and the label `System Font`),
  `ui_font` / `mono_font` (the
  families in use, empty for the system's), and the iOS text scale:
  `text_scale` (percent), `text_scale_text` (`120%`), `smaller` / `larger`
  (the next step, null at either end) and `matches_system` (100 %)),
  `make_text_bigger` / `make_text_smaller` / `make_text_normal_size` (one
  text size step, as ⌘+ / ⌘- / ⌘0: points on the Mac, the text scale on
  iOS; kept in `state.json`), `set_font` (`role`: `ui` for all text but
  code, or `mono` for code, diffs and raw JSON; `value`: a family of
  `fonts`, empty for the system's; kept in `state.json`; a family that
  is not one of `fonts` is the system's), `set_text_scale`
  (`value`: 85, 90, 100, 110, 120, 135 or 150, e.g.
  `{{ $.app.sheets.settings.larger }}`; the iOS app's text size as a percentage
  of the system's, kept in `state.json`; the Mac ignores it), `begin_rename` / `cancel_rename` (the Rename sheet,
  `title`: the session's title, by default the item's), `begin_rename_host`
  (the host's Rename sheet, `cancel_rename` closes it too:
  `$.app.sheets.rename_host` is `{host, name, label, custom_label}` as
  `$.host_items`; `host` by default the item's, and `label`, its label now, by default the item's `custom_label`), `apply_update`
  (install the update in `$.app.update` and restart; see Updates in
  [development.md](development.md)) and `dismiss_update` (close the result of Check for Updates…
  when `$.app.update_check` shows one, else hide the update toast for
  that version: `$.app.update.toast` turns false until a newer version is
  offered, the app restarts or Check for Updates… finds it again; the
  update stays offered) and the window-only `dismiss_toast` (see
  Toasts). (babysit > Check for Updates… sends the engine's
  `check_for_updates`, which is not a definition action.) The
  confirming action of a sheet (`new_session`, `rename_session`,
  `rename_host`) closes it as the engine receives it. A name alone works
  for actions that need no argument (`"stop_session"`); otherwise write
  `{"name": "set_view", "value": "screen"}`. The schema (`Action` and
  `ActionSpec`, and `x-actions`) lists every action, its description and
  its arguments with their types: text arguments interpolate
  `{{ path }}`; `set_filter` / `toggle_filter` take a literal `field`
  (query, hosts, kinds, running_only, online_only, active_only);
  `open_adjacent_session`'s
  `direction` is `previous` or `next`; `set_view`'s `value` is
  a view (transcript, log, screen) or a `{{ path }}` that gives one;
  `send_rpc`'s `rpc` is an object with a string `type`. `ui check`
  reports an unknown action as a warning (the node renders as a
  placeholder; a close name is suggested), and as errors an argument the
  action does not take (with the ones it does), a missing required
  argument, a value that is not one of the allowed ones (e.g. a filter
  field, a view, or a session kind in a `kinds` value;
  `set_filter` takes a comma-separated list of kinds, `toggle_filter`
  exactly one), `host` without `session`, toggling a text filter field, an argument left out
  whose default the place cannot give (`send_prompt` without `input`
  outside a textarea of the layout; an argument that defaults to a key
  of the template item, in `layout` or in a template whose items have
  no such key: `open_session`'s `session` (the item's `id`),
  `answer_dialog`'s `request_id`, `set_model` / `set_thinking`'s
  `value`, `cancel_outbox` / `dismiss_toast`'s `key`,
  `toggle_host`'s `value` (the item's `host`), `toggle_group`'s `value`
  (the item's `group`), and the `host` of
  `rename_host`, `begin_rename_host`, `hide_host` and `show_host`, and the
  `section` of `rename_section`, `delete_section`, `move_section`,
  `toggle_section` and `begin_rename_section`; the
  same table, `ActionSpec::item_default`, is what the window reads them
  with. `stop_session`, `begin_rename`, `rename_session`,
  and `move_to_section` take the open session
  without an item's `id`),
  and an `input` or `$.input.<id>` naming no textarea or select, in any
  action (menu entries and the strings of `send_rpc`'s `rpc` included).
  It warns about a `session` given without `host` in a template whose
  items have a `host`: that session is taken on `local`, not on the
  item's host (give `"host": "{{ item.host }}"` too, or neither).
  The window resolves the
  bindings in the arguments and sends the result to the engine (see
  [architecture.md](architecture.md)); an action that still does not
  parse runs nothing, and an error toast says why (an unknown action, or
  the arguments a known one rejects). An argument with a default (the
  item's or the open session's: `session`, `host`, `key`, `request_id`,
  `set_model`'s `value`, ...) that is given but interpolates to nothing
  is such a rejection: the action never falls back to the default then
  (a confirmed Stop whose pending session is gone stops nothing). `send_prompt`, `abort`, `dequeue`,
  `send_rpc`, `set_model`, `set_thinking`, `answer_dialog`, `cancel_outbox`,
  `set_view` and `load_earlier` act on the session the window
  shows open (from the engine's session header): the window adds it, and
  the engine refuses the action when another session is open by then,
  silently (no notice: the action belongs to a session no longer shown;
  the composer keeps the text of a prompt refused so).
  `send_prompt` and `answer_dialog` go through the engine's outbox (see
  [architecture.md](architecture.md)) while the session is controlled
  and runs (`$.actions.send_prompt`), connected or not: the engine answers
  once the entry is queued, and it is sent once the network lets it.
  `set_model` and `set_thinking` take the live path too, and only an
  option the agent offers now (else a warning toast; with no choice at
  all, no model or a single thinking level, `$.actions` refuses them);
  the status line follows the agent's answer.
  `abort`, `dequeue` and `send_rpc` (and a prompt longer than the outbox
  takes, 100 KiB of JSON) are refused (with a warning toast) unless
  the session is controlled and live (`$.session.connected`), and a
  prompt among them also while the outbox has unsent entries for the
  session. The live commands (`abort`, `dequeue`, `send_rpc`,
  `set_model`, `set_thinking`) are refused too while the session's row
  says it ended, although its connection may be up for a moment. A controlled Claude session takes prompts only (through the
  outbox: it has no live path, so a longer prompt is refused), and
  refuses `abort`, `dequeue`, `send_rpc`, `set_model`, `set_thinking` and `answer_dialog`
  (`$.actions` says so); its `needs_attention` stays false. Until the engine answers, `send_prompt` from the same textarea
  sends nothing (a second Return would send the text again); once the
  engine took the prompt, only its text is taken out: what was typed
  after it stays, and text edited otherwise is left as it is; a refused
  prompt's text stays. `cancel_outbox` puts a cancelled prompt's text
  back in the composer, before its text (an answer has none); one that
  came too late (the entry was sent) is shown in a toast. An entry that
  may have been sent already (a try had no answer, or part of it may
  have been written) is cancelled the same way, its text back in the
  composer, and a warning toast says that it may have been sent. `abort` interrupts
  as pi's Esc does (`clear_queue`, then `abort`) and `dequeue` only
  takes the queue (`clear_queue`); the texts taken go back to the textarea that ran the action (one of whose `keys`
  it is), else to the composer (the first `autofocus` textarea), before
  its text. The default definition runs `abort` from ⌘. (in `shortcuts`,
  while `$.current.streaming`), and from the composer's `keys` Esc (the
  same) and ⌥↑ (`dequeue`); on a touch screen, which has
  neither key, from the composer's round Stop button (`touch-stop`, shown
  while a run streams and `$.actions.abort.enabled`, before Send). A confirming
  `stop_session` less than 500 ms after the first is ignored (the second
  click of a double-click); the Stop stays pending. `stop_session` with
  `"confirmed": true` kills at once, without asking.
- **Data model**: `$.sessions` (the sidebar, divided as `$.group_by`
  says: `host` (the default; `$.group_by_host` true), a `host` item per
  host, then its filtered `session` rows by kind, each kind in
  `$.sort_by` order; or `kind`
  (`$.group_by_kind` true), a `group` item per type of session the
  filter's kinds show (`agents`: agent, `subagents`: subagent,
  `processes`: process; in that order, also while empty), then its
  filtered rows of the hosts the sidebar shows, in `$.sort_by` order
  across hosts and kinds; or `parent` (`$.group_by_parent` true), no
  heading item, the filtered rows of the hosts the sidebar shows by
  kind, each kind in `$.sort_by` order, with children under their
  `parent` if shown on any host (the one on the child's host first);
  below the user sections they follow a `space` item (`key`,
  `kind`), the gap a heading would leave. `$.sort_by` is `recent` (newest first, the
  default; `$.sort_by_label` false) or `label` (`$.sort_by_label`
  true). A `group` item has `key` (`group:<group>`), `group`,
  `label` (`Agents`, `Subagents`, `Processes`), `first`, `collapsed`,
  `count` and `empty`, as a `host` item has; it has none of a host's
  states or menu. A closed section leaves its rows out. The default
  definition indents session rows by `depth`: one more than the parent's,
  or 0 at the top level and when grouped by host or type. Parent cycles and their
  descendants appear last at depth 0. Session rows have
  `host_label` (the host's `label`, see `$.host_items`), which the
  default definition shows after the title when not grouped by host, and
  `session_kind` (`agent`, `subagent`, `process`) with a flag per kind
  (`agent`, `subagent`, `process`), and `read_only`: `agent` is an agent
  session (pi or Claude) without a `parent` session, `subagent` one with
  a `parent` (a child, e.g. a subagent); pi is controlled when it runs
  directly and read-only behind a wrapper or a shell, Claude when babysit
  runs it directly with stream-json input; see architecture.md, Sessions, for the rules and their known
  limit; `activity` (`busy`, `idle` or null) is what the session's own
  program last reported to babysit (pi-babysit sets it for pi; any
  session can have it; null when it never did, cleared it, or babysit is
  too old to say), and `busy` is true while a running session's activity
  is `busy`; rows have
  no namespace, the babysit row in `raw` still does),
  `$.session` (the open session and its state, its `kind`,
  `kind_label` (`pi`, `Claude`, `process`), `is_process` (the
  default definition's read-only note names the right owner with it and
  with `$.current.claude`, which only a Claude session has); a deck session that no longer runs
  (exited, or its row says it ended) is replayed read-only:
  `$.session.writable` and `$.session.connected` are false, so the default
  definition shows "This session has ended." instead of its composer; one
  that runs keeps `writable` while it connects or reconnects, and
  `$.actions.send_prompt` and `answer_dialog` stay enabled: its composer
  and dialogs too, their prompts and answers waiting in the outbox, while
  `connected`, `$.actions.abort` and `dequeue` (and so Interrupt and ⌥↑)
  are false; `$.session.outbox` lists the prompts and dialog
  answers on their way to it, in order, each with `key`, `kind`
  (`prompt`, `answer`), `text`, `state` (`queued`, `sending`, `sent`:
  written to pi and not accepted yet, `failed`) with a boolean per
  state, `state_text` (e.g. `waiting to send`, `sending…`, `waiting to
  send again (pi refused it: …)` for a prompt pi refused while it
  compacts, which goes again on its own, or why it failed) and
  `can_cancel`; one leaves when pi accepts it,
  and pi's own user message replaces it (a Claude session's once it is
  written: Claude answers no message by an id). The default definition lists
  them above the composer, with Cancel;
  `$.session.stale_text` says how old its transcript is while
  its connection does not work after it worked, e.g. `updated 3 min ago`,
  empty otherwise and under a minute old; `$.session.status_text` says how the connection is
  (`reconnecting…`, an error, `session exited …`) and
  `$.session.connection_note` what a reconnect is doing (`status failed,
  retrying: …`), empty once live: the connection's state is the header's,
  never the transcript's, except the session's exit, its last line;
  `$.session.link_live`, `link_waiting`, `link_failed` and `link_ended`
  say the same at a glance, one at a time (live or loading; connecting
  or reconnecting; error; exited), which the default layout draws as a
  green, a pulsing orange, a red and a gray dot before the host, the
  header's only other text),
  `$.current` (its transcript items, by `kind`; `$.current.stats` and
  `$.current.footer` are the status line, in one shape for every agent;
  `$.current.pi` is pi's own section (`state`, `extension`: statuses,
  widgets, title, and `queue`), `$.current.claude` Claude's, each null
  for the other agent; `$.current.model_settings` is the model and thinking
  level in a shape common to every agent: `model` (`{value, id, label}`,
  null while unknown), `thinking` (`{value, label}`, null while unknown
  and for a model without thinking; pi's label is `thinking off` when
  off), and the options the agent offers, in its order: `models`
  (`{value, id, label, group, checked}`; pi groups them by provider) and
  `thinking_levels` (`{value, label, checked}`, the current model's). The
  app has no options of its own: they are empty until the agent
  answered, for a pi without the commands, and for Claude (its model and
  effort show, read-only). `$.actions.set_model` and
  `set_thinking` are enabled while the session is connected on an attachment
  and there is a choice (a model; more than one level); the default
  definition then makes the status line's model and level menu buttons
  (Mac: a searchable model menu grouped by provider, and a level menu;
  touch: one menu with both). Item keys stay the same
  when earlier output is loaded, and `$.current.prepended` is how far the
  items moved), `$.children` (the running sessions started from the open
  one: babysit 0.25.0 `parent` is its id, on any host; oldest first, with
  `host` and `id` as the list keys them (what `open_session` takes; a
  `babysit://open` link would not do: in a session's view its `local`
  means that session's host), `label`, `host_label` when another host
  and a `duration` that ticks every second;
  `$.children_summary` counts them by kind, e.g. `4 agents, 1 process
  running` (agents are deck, pi RPC and Claude sessions; a kind with
  none is left out; empty without children). The default definition puts them in
  a collapsible headed by it, open by default (`remember`: the user's
  toggle is saved per session), each
  child's id a link (an `open_session` `action`) to it), `$.log` (a process's Log view: `lines`,
  first a `log_earlier` row while they do not start at the output's start
  (`loading`, `more`, `kept_all`; the default log list loads it with
  `on_reach_start`), then lines keyed by where they start; `count`;
  `prepended`, as `$.current.prepended`) and
  `$.screen` (process views), `$.filter` (`kinds`, by default `agent`
  and `subagent`, with a flag per kind: `kind_agent`, `kind_subagent`,
  `kind_process`; the kinds of earlier versions are read as the new ones:
  `deck` as `agent`, `pi_rpc` as `subagent`, `claude` as both; a namespace saved by an earlier version
  is ignored; `total` and `hidden` count the
  rows loaded: ended sessions not read yet are not counted), `$.hosts`,
  `$.host_items` (the hosts of `$.hosts`, in its order, as `{host, name,
  label, custom_label}`: `name` is the host's own (`This Mac`, the node
  name, the SSH destination), `custom_label` its label (`babysit
  host-label`, babysit 0.40.0: the host keeps it, so every app and `babysit
  hosts` show the same one; read from each host whose list is followed,
  again every 5 minutes; null without one), and `label` the one the app
  shows, `custom_label` else `name`; every `host_label` and host `label`
  of the data model is that `label`, while messages about what failed on
  a host name it by its own name; a hidden host is left out while its
  list is not followed, so the New Session sheet does not offer it),
  `$.hidden_hosts` (the hosts hidden with `hide_host`, in the order they
  were hidden, as `{key, host, name, label, custom_label, connected}`;
  `connected`: its list is followed, so it shows anyway; the default
  Settings sheet lists them with a Show button), `$.deck` (list errors,
  `list_loaded` once every host reported its running sessions,
  `ended_loading` while the filter shows ended sessions and some host's
  are still being read, `list_stale_text`: how old the rows are while no host's list is
  followed, e.g. `list updated 3 min ago` (after a red dot in the
  default layout), empty otherwise and under a minute old; host rows have `label`, `name` and
  `custom_label` (as `$.host_items`), and `connected`,
  `connecting` and `offline`, one at a time (followed; being connected;
  failed, with `error`: `offline` when `babysit hosts` reports the host
  offline, which is then not dialed), `hidden` (hidden with
  `hide_host`) and `can_hide` (`hide_host` applies: not `local`, not
  hidden);
  a host whose list stream worked in this run and ended is not an error
  while it reconnects, only after 15 s down (`<host>: reconnecting…`),
  and with the reason once 5 reconnects in a row failed or it has been
  down 60 s (it is still tried again);
  busy, `notices`: the engine's notices, newest first, at most 3, each
  with `key`, `id`, `level`, `error`, `warning` and `text`, until
  dismissed; pending Stop), `$.actions.<name>` (every engine action,
  by name, as `{enabled, reason}`: whether it can run now, and why not,
  the error it is refused with; the engine decides it from its state
  alone, so an enabled action may still be refused for its arguments,
  e.g. a model not offered; window-only actions are not there; see
  Whether an action can run),
  `$.input.<id>` (controls) and
  `$.app`, the app's own state, which the engine keeps (and so a socket
  or the command line can drive it): `sheets` (the open `new_session`,
  `rename`, `rename_host` or `settings` sheet, at most one, the others
  null), `settings` (the saved `text_size`, `text_scale`, `ui_font`,
  `mono_font`),
  `update` (a verified app update with `version`, `state` (`ready`,
  `installing`, `failed`), the booleans `ready`, `installing` and
  `failed` for conditions, `toast` (not dismissed with `dismiss_update`,
  and no `update_check` toast) and `error`, null while there is none),
  `update_check` (Check for Updates… in the app menu: `state`
  (`checking`, `downloading`, `verifying`, `up_to_date`, `failed`) with
  its booleans, `fraction` (downloading), `toast`, `version` (the running
  one when up to date, the newer one while downloading or verifying) and
  `error`, null without a check or once its toast is closed); and
  `$.view`, the window's own state: `toasts` (see Toasts), `ui` (the definition's load
  `status` and `errors`), `touch`, `compact`, `narrow` and `hide_list`. The window sets only `$.input`, `$.view` and, while a `drop` action runs, `$.drag`,
  which the engine never builds; the engine builds the rest. A test
  compares the schema with the `$` the engine builds from the recorded
  sessions, and with `$.view` in the window's states (the window builds
  it from the type the schema describes it with)
  (`crates/babysit-app-core/tests/data_model.rs`).
- **Large raw fields only when read**: a tool item's `args`, `partial` and
  `result`, an assistant item's `blocks` and a session row's `raw` are big
  copies of raw records. The engine leaves them out (they evaluate to
  `null`) unless the definition in use references them: a binding,
  condition or list source on the field, a binding that shows a whole item
  or list holding it (`{{ item }}`, `raw_json` of `$.current`), or items of
  a kind without a template (shown as raw JSON), or an `images` node on
  it. An `images` node on `item.result.content` needs only the image
  blocks: unless `result` is read otherwise, `result` is then
  `{"content": [<image blocks>]}`, and absent when there are none. The
  built-in definition reads no optional field but those images. `ui check`
  accepts such definitions; with them, the fields are there.
- An unknown node or action is a warning: it renders as a placeholder and
  the rest of the UI keeps working. So is a prop or argument that has no
  effect: `action` or `checked` on a menu's `separator` or `header`
  entry (and `for_each` on a separator), `wrap` on a `column` or
  `scroll` (only rows wrap), a collapsible's `preview` that takes every
  child after the header (opened, it would show nothing), and a `value`
  on `toggle_filter` of `running_only`, `online_only` or `active_only`
  (which are flipped).
