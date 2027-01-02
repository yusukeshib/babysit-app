# Plugins

The whole UI is written in Luau: every screen is a component in
[`default.luau`](../crates/babysit-app-core/src/ui/default.luau), a plugin
like any other that loads first. Your plugins replace, wrap and add to these
components with the same API, without a rebuild. What a plugin does not name
stays as it is, also when the app changes it later.

```lua
local ui = require("babysit/ui")

-- Show `babysit_run` as `run`, for every babysit tool.
ui.replace("ToolName", function(item, ctx, original)
  return (original():gsub("^babysit_", ""))
end)
```

## Files and commands

- `~/.config/babysit-app/plugins/` holds the plugins (`--ui PATH` names
  another folder, or one plugin). A plugin is a `NAME.luau`, or a folder
  with an `init.luau`, which loads its other files with `require("./name")`.
  They load in the order of their names; a later one goes over an earlier
  one.
- An edit applies when it is saved. A plugin that does not load keeps its
  last good version, and the others are not affected. A part that fails or
  takes too long gives way to the one it replaced, up to the built-in one; a
  plugin that is too slow three times in a row is off until it is saved
  again. The app shows that there are errors, and
  `~/.config/babysit-app/plugins.status.json` says which.
- **A plugin is code that runs with your rights**: it can read files, run
  commands and send messages. Only add ones you trust.

### In the app

Settings > Plugins lists the plugins of this device and turns them off and on.
On the Mac it also makes, edits and deletes them. Save (⌘S) applies the text at once
and shows what is wrong with it. A file that changed elsewhere meanwhile is
replaced only after a question. New makes a plugin of one file; of a folder,
the files there are can be edited. Turn Off stops one on this device.

### On your other devices

The Mac app copies `~/.config/babysit-app/plugins/` to your iPhone and iPad
with iCloud, while it runs and all use the same Apple Account. It is one way:
what the Mac sent last replaces what is there, deleted plugins included. With
several Macs, the one whose plugins changed last wins. Only the `.luau` files
are copied, up to about 900 KB, and not the plugins of `--ui PATH`. Which are
turned off, and the values of `ui.saved`, stay with each device. Settings >
Plugins shows when they were sent, or why not.

What an iPhone or iPad had before the first copy is kept beside the folder, in
`plugins.before-sync`.

When a plugin breaks the window so that Settings cannot be reached, open
`babysit://plugins` (`open babysit://plugins` on the Mac; on an iPhone or iPad
hold the app's icon on the Home Screen and choose Plugins). Settings opens with
no plugin running, and they run again when it closes.

### On an iPhone or iPad

- `ctx.view.touch` is true there. Use it for what a finger needs (no hover, no
  right click, larger targets); what depends on room goes by `ctx.view.compact`
  and `ctx.view.narrow`, which narrow windows on the Mac have too.
- The header is `NavBar`; it has the place `session.header` too, with room for
  a button or two. The commands of plugins are in a menu in it
  (`CommandMenu`), and their keys work with a keyboard.
- `app.exec` fails: an iOS app cannot start programs. `app.fetch` works, and
  `app.fs` reads and writes in the app's own container, where `~` is.
- The plugins come from the Mac. Settings turns them off and on there; it does
  not make, edit or delete them.

```sh
babysit-app ui default                 # the built-in components: read, copy
babysit-app ui types > babysit.d.luau  # the types of everything below
babysit-app ui check PATH --json       # {ok, errors}; exit 1 when one does not load
babysit-app ui render [PATH] --fixture records.jsonl [--sessions list.json] --out shot.png
babysit-app ui render [PATH] --live [--session ts://host/ID] --out shot.png
                                       # --text-size N: as after ⌘+ / ⌘- (10 to 20)
```

`ui types` is the full reference: every node with its props, every action
with its arguments, and the data model, each with its description. Give it
to [`luau-lsp`](https://github.com/JohnnyMorganz/luau-lsp) as a definitions
file for completion and checks in your editor, and name the type of `ui`:

```lua
local ui: Ui = require("babysit/ui")
```

```sh
luau-lsp analyze --platform standard --definitions=@babysit=babysit.d.luau my-plugin.luau
```

`ui render` draws offscreen, without a window. With `--fixture` it replays
recorded session output (examples are in
`crates/babysit-app-core/tests/fixtures/`). With `--live` it reads the real
hosts with the app's saved filter, opens `--session` and draws once
everything has loaded. It never writes to a session: actions that would
write to, start, stop or rename one are refused.

## Components

A component is a function `(props, ctx)` that returns a node, or nil for
nothing. For a list row, `props` is the item.

```lua
ui.define("Hello", function(props, ctx)
  return text { id = "hello", text = `Hello from {ctx.data.session.host_label}` }
end)
```

- `ui.define(name, draw)` makes a new one. A name that exists is an error.
- `ui.replace(name, draw)` puts yours in the place of the one before, which
  is `original` in `draw(props, ctx, original)`. `original()` gives its node
  with the same props, `original(props)` with others. A node is a plain
  table: change it, wrap it, or leave it out.
- `component(name, props, key)` puts a component in a tree. It is drawn on
  its own: it runs again only when a value it read, or its props, changed.
  The ids of its nodes are its own. Two of one name under one parent need a
  `key`.
- `ui.call(name, props, ctx)` runs one in place, as part of yours. Some
  components give values and not a node (`ToolName` a string, `ToolStatus`
  a string and a tint): call them so.

Returning nil hides a thing. Nothing is put in its place: what a plugin
hides, the window does not show, transcript records included.

The components (`babysit-app ui default` shows what each does):

| Part | Components |
|---|---|
| Window | `App`, `Sidebar`, `Main`, `View`, `Toasts`, `Toast`, `ToastText`, `Sheets` |
| Tool row | `ToolRow`, `ToolHeader`, `ToolBody`, `ToolName`, `ToolSymbol`, `ToolStatus`, `ToolSummary`, `ToolPreview`, `Code`, `Duration` |
| Transcript | `Transcript`, `UserRow`, `AssistantRow`, `MessageRow`, `NoticeRow`, `RawRow`, `TextRow`, `DialogRow`, `DialogAnswer`, `EarlierRow`, `JumpToEnd` |
| Session list | `SessionList`, `SessionRow`, `SessionMenu`, `HostRow`, `GroupRow`, `FolderRow`, `SpaceRow`, `ListHeading`, `SidebarActions`, `FilterBar`, `FilterMenu`, `NoHosts`, `ListState`, `ListBusy` |
| Which sessions show | `SessionGroups`, `SessionFilter`, `SessionOrder`, `SessionGroup` |
| Header | `Header`, `UiErrors`, `NavBar`, `CommandMenu`, `ViewSwitch` |
| Process views | `ProcessCommand`, `LogView`, `LogRow`, `LogEarlierRow`, `ScreenView` |
| Composer | `Composer`, `ComposerField`, `ComposerButtons`, `Queue`, `Outbox`, `OutboxEntry`, `ExtensionWidgets`, `ChildSessions`, `ChildSession`, `ChildCount`, `ReadOnlyNote` |
| Menus | `DownloadMenu`, `AttachMenu` |
| Status line | `StatusLine`, `ModelStatus`, `NarrowModelStatus`, `ContextStatus` |
| Sheets | `RenameSheet`, `RenameHostSheet`, `FolderSheet`, `StopSheet`, `NewSessionSheet`, `SettingsSheet`, `TextSizeSetting`, `FontSetting`, `QuietRecordsSetting`, `HiddenHostsSetting`, `PluginsSetting`, `PluginSheet`, `AskSheet`, `SheetBar`, `ImagePreview` |
| Words | `ConnectionText`, `Ago`, `BusyText`, `HostName`, `HostLabel`, `GroupLabel`, `MoreLines`, `ImageLine`, `WindowTitle`, `NoticeText`, `DialogEnd`, `OutboxText`, `QueuedMessage`, `ContextText`, `ModelText`, `ThinkingText` |
| Room | `Compact`, `Narrow` |
| Added parts | `Place` |

`Compact` and `Narrow` get a width and return a boolean. `Compact` decides
`ctx.view.compact` from the window's width (built in: under 700 points): the
list is then a page under the session, which the action `show_list` uncovers.
`Narrow` decides `ctx.view.narrow` from the width of the session's column (under
600 points at the default text size). Other limits:

```lua
ui.replace("Compact", function(width)
  return width < 900
end)
```

Each component of the row "Words" returns a string:

| Component | What it says | It gets |
|---|---|---|
| `ConnectionText` | how the session's connection is doing | `ctx.data.session`: `status`, `loading_percent`, `exit_state`, `exit_code`, `error` |
| `Ago` | an age | seconds. Ages in the data are whole minutes, hours or days, so they change only when these words do |
| `BusyText` | what the app is doing | `ctx.data.deck.busy_with`: `kind` (`start`, `stop`, `connect`), `host`, `agent` or `id` |
| `HostName` | a host without a label | `host`, `name` |
| `HostLabel` | a host: its label, else its `HostName` | `host`, `label` |
| `GroupLabel` | a group of the list | its item: `group` is `agents`, `subagents`, `processes` or a plugin's, `label` |
| `MoreLines` | the end of a tool's text that was cut | how many lines are left out |
| `ImageLine` | the line of a tool's result that stands for an image (`result_image_lines` of its item) | the image's MIME type |
| `WindowTitle` | the window's title | nil; see `ctx.data` |
| `NoticeText` | a notice of the transcript | its item: `about` (the type `NoticeAbout`), or only `text` when the words came from elsewhere, such as an extension |
| `DialogEnd` | how a request ended | its item: `ended` (the type `Ended`) |
| `OutboxText` | a message on its way to the session | its entry: `state`, `detail`, `error` |
| `QueuedMessage` | a message that waits for the agent | `kind` (`steering`, `follow_up`), `text` |
| `ContextText` | how much of the context is used | `ctx.data.current.stats`: `context_percent`, `context_tokens`, `context_window`, `auto_compact` |
| `ModelText` | the model and the thinking level | `ctx.data.current.stats`: `model`, `thinking` |
| `ThinkingText` | the thinking level | the level (`off`: none) |

Numbers the app formats have the plain number beside them: `cost` at
`cost_text`, `context_tokens` at `context_tokens_text`, `duration_secs` at a
child session's `duration`, `duration_ms` at a tool's, `size` and `unit` at
the `text` of the text size.

`session.status_text`, `session.stale_text`, `deck.list_stale_text`,
`deck.busy`, a notice's `text`, a request's `response`, `state_text` of an
outbox entry, `text` of the queue, `model_text`, the last line of a cut `args_text`, `result_text` or
`diff_text` and the lines of `result_text` for images say the same in the app's plain words, whatever these return.

A list row's component goes by its item's `kind`; an item of a kind the app
does not know shows as raw JSON.

## `ctx`

- `ctx.data`: everything the app knows (`Data` in `ui types`): `session`
  (the open one), `current` (its transcript: `items`, `streaming`, `footer`,
  `model_settings`, the agent's own section `pi` or `claude`), `children`,
  `log`, `screen`, `sessions` (the rows of the list), `all_sessions` (every
  session, whatever the filter; just after the first plugin that reads it
  is loaded it can be nil for a moment), `filter`, `hosts`, `host_items`, `deck`
  (list errors, notices, a Stop that waits for its answer), `app` (open
  sheets, settings, updates).
- `ctx.view`: the window: `narrow`, `compact`, `touch`, `width`, `toasts`.
  `ctx.view.at_least(600)` says whether the session's column is that wide
  (in points at the default text size, see [Lengths](#lengths)),
  and draws again only when that answer changes (`width` at every change).
- `ctx.actions.NAME`: `{ enabled, reason }`: whether the app takes an action
  now, and why not.
- `ctx.input.ID`: the text of a text field, or the value of a select.
- `local n, set_n = ctx.state("n", 0)`: a value of this component, kept
  while it shows. Call `set_n` in a handler.

The data is read-only and read lazily; what a component reads decides when
it runs again. `ui.has(v)` is false for nil, false, `""`, 0 and an empty
list. Lists are iterated with `for i, v in list do`, and `#list` is their
length.

## Nodes

A node is made by calling its function with a table: `row`, `column`,
`scroll`, `pressable`, `collapsible`, `sheet`, `toast`, `toast_stack`,
`text`, `spans`, `markdown`, `icon`, `raw_json`, `images`, `progress`,
`virtual_list`, `textarea`, `select`, `button`, `menu_button` and
`session_view`, `image_viewer`, `layer`. `ui types` lists the props of each.

```lua
row {
  id = "bar",
  gap = 8,
  children = {
    text { id = "name", text = "Name", grow = true },
    ctx.view.narrow and icon { id = "more", symbol = "ellipsis" },
    button { id = "go", label = "Go", on_press = function(app) app.reconnect() end },
  },
}
```

- Every node needs an `id` that is unique in its component: focus, typed
  text, scroll positions and open blocks are kept by it.
- `false` and nil in a list of children are left out, so `condition and
  node` works. `visible = false` leaves a node out too, but keeps what
  counts children right (`collapsible.preview`).
- Text is shown as it is.
- `style`, `surface` and `tint` are names of the app's look (`style =
  "secondary"`, `tint = "accent"`). A `tint` can also be `"#rrggbb"` or
  `"#rrggbbaa"`, and an icon's name an `<svg ...>` text, drawn in its tint.
- `text { marks = { { from = 1, to = 4, tint = "red", bold = true } } }`
  gives ranges of a text their own look (`tint`, `background`, `bold`,
  `italic`). The positions are those `string.find` returns.
- `virtual_list.items` takes a list of the data (`ctx.data.current.items`),
  not one made by the plugin.
- `lines(text, max, tail)` gives the first (or last) `max` lines and how
  many there are, without reading a long text line by line.

A node that is wrong (an unknown prop, a missing id) fails its component,
with the reason in the status.

### Lengths

A length (`width`, `height`, `gap`, `padding`, `indent`, ...) is in points at
the default text size (13 pt on the Mac) and grows with the text (⌘+ ⌘-), so
what fits at one size fits at each. `px(n)` is the exception, for what the
text does not decide:

```lua
row {
  id = "titlebar",
  height = px(52), -- the window's own buttons are in it, and never grow
  children = {
    row { id = "window-buttons", width = px(64) },
    row { id = "name", width = 150, children = { ... } }, -- for its text
  },
}
```

- Widths, gaps and paddings also shrink with smaller text. Heights, and the
  `margin` of an `image_viewer`, only grow: a control is never smaller than
  at the default size.
- Plain numbers that do not grow: `width`, `min`, `max` and `leave` of a
  `resizable` container, which divide the window as the user drags them, and
  the `max_height` of `images`.
- `ctx.view.width` and `at_least(n)` count the same points, so they ask how
  much fits: with larger text the same column is less wide.
- On iOS lengths do not grow with the text yet.
- See a page at other sizes with `ui render --text-size 20` (10 to 20).

## Handlers

`on_press`, `on_submit`, `on_change`, `on_dismiss`, `on_drop` and a
command's `run` take a function of `app`, an action's name (`"abort"`), or a
table (`{ name = "set_view", value = "log" }`).

```lua
on_press = function(app)
  app.send_prompt { input = "composer" }
end
```

- `app.ACTION { ... }` runs an action. In a list row, what is left out comes
  from the item (its `host` and `id`, for example). One the app refuses now
  does nothing, and says why.
- `app.data`, `app.view`, `app.actions`: as in `ctx`, as they are now.
- `app.input(id)`: the text in a field of the same item, or of the window.
- `app.exec(command, options)`: runs a program, `{ "git", "status" }`, or a
  line of `/bin/sh`. Options: `cwd`, `env`, `stdin`, `timeout` (60 s).
  Gives `{ ok, code, stdout, stderr }`.
- `app.fetch(url, options)`: an HTTP request. Options: `method`, `headers`,
  `body`, `timeout`. Gives `{ ok, status, headers, body }`.
- `app.fs`: `read` (nil when there is no such file), `write`, `append`,
  `list` (`{ name, folder }` each), `remove` (a file, or an empty folder). `~`
  is the home directory. The plugins are in `app.view.ui.folder`.
- `app.sleep(seconds)`, `app.json.encode` / `decode`.
- `app.open_view(id)` / `app.close_view()`: a page of `ui.view`.
- `app.open_image(image)` / `app.close_image()`: an image in the component
  `ImagePreview` (see [Images](#images)).

What takes time stops the handler and never the window. What fails is an
error, which `pcall` catches; otherwise the status shows it. When the
plugins load again, a handler that waits does not go on.

A button, menu entry or key that names an action is disabled while the app
refuses that action. With a function the app cannot know: set `disabled`
(`disabled = not ctx.actions.abort.enabled`).

A drop handler gets `(app, dragged)`: the `drag_item` of what was dropped,
or else the list item it is in. Both work in a list and outside of one:

```lua
pressable {
  id = "source",
  drag = "session",
  drag_item = { host = "local", id = "s1", label = "s1" }, -- a row's own item in a list
}
pressable {
  id = "target",
  drop = { { accepts = "session", on_drop = function(app, dragged) ... end } },
}
```

## Tools

`ui.tool(name, display)` says how one tool shows. Each field is a value or a
function `(item, ctx)`; what you leave out stays as it is.

```lua
ui.tool("babysit_wait", {
  name = "wait",
  icon = "terminal",
  summary = function(item) return item.args.id, true end,
})
```

| Field | What it is |
|---|---|
| `name`, `icon` | The name, and the symbol that stands for it in a narrow window |
| `summary` | The line after the name; then whether it is code, and the file it names |
| `preview` | What shows while the row is closed: `{ text, above, below, file }`, or `false` |
| `preview_lines` | How many lines of output that is |
| `body` | A list of nodes that shows while it is open |
| `row` | The whole row |

An item has what the agent sent: `tool_name`, `args`, `partial`, `result`,
`status`, `duration_ms`.

## Adding to places

`ui.add(place, { id, order, view })` adds a node without replacing a
component, next to what other plugins add. `view(ctx, item)` returns a node
or nil; `order` (100) sorts them.

```lua
ui.add("status.right", {
  id = "clock",
  view = function(ctx)
    return text { id = "clock", text = now.get(), style = "tertiary" }
  end,
})
```

Places: `sidebar.top`, `sidebar.bottom`, `session.header`, `tool.actions` and
`message.actions` (with the `item`), `composer.above`, `composer.buttons`,
`status.left`, `status.right`, `settings.sections`.

## Commands and keys

```lua
ui.command {
  id = "deploy",
  title = "Deploy",
  menu = "Session",
  shortcut = "cmd-shift-d",
  enabled = function(ctx) return ctx.data.session.writable end,
  run = function(app) app.exec("cd ~/app && ./deploy") end,
}
```

- `menu` is one of the app's menus (`Babysit`, `File`, `Session`, `Go`,
  `Edit`, `View`, `Window`) or a new one; without it a command with a `title`
  is in `Commands`, and one without has only its key. `title` can be a
  function of `ctx`; while it returns nil, the command is not in its menu. One
  that fails gives way to the title before it. `shortcut` takes one key or a list. `checked(ctx)` gives it a
  checkmark, `line_above` a line before it.
- With an `id` that exists, only the fields given change: `ui.command { id =
  "interrupt", shortcut = "cmd-k" }`. `run = false` takes a command out. The
  built-in ones, which are the app's own menu items: `check-for-updates`,
  `restart-to-update`, `settings`, `new-session`, `interrupt`, `back`,
  `forward`, `previous-session`, `next-session`, `text-bigger`,
  `text-smaller`, `text-normal`, `quiet-records`. What macOS puts in every
  app (Services, Hide, Quit, and the items of Edit and Window) stays.
- `ui.commands(ctx)` lists the commands that have a title now (`id`, `title`,
  `menu`, `builtin`, `enabled`, `checked`, `run`), for a menu of your own.
- A key is written `cmd-shift-k`, `cmd-.`, `ctrl-enter`, `f5`. It needs `cmd`
  or `ctrl` unless it is an F key. Of two commands with the same key, the
  later one that is enabled runs. The window keeps the keys that edit text,
  the text size (⌘+ ⌘- ⌘0), ⌘Q, ⌘H, ⌘M, Esc, Return and the arrows. ⌘ with an
  arrow can be bound: it moves the caret while a field has text.
- A button or textarea can have a `shortcut` of its own; a textarea's `keys`
  work while it has focus, and may be `escape` or `alt-up`.
- While a sheet shows, only its own buttons and fields take keys.

## State, events and timers

```lua
local count = ui.state("count", 0)         -- until the app quits
local notes = ui.saved("notes", {})        -- kept in plugins.saved/NAME.json

ui.on("run_finished", function(app, event)
  count.set(count.get() + 1)
  app.exec { "say", `{event.session.label} is done` }
end)

ui.watch(
  function(ctx) return ctx.data.session.id end,
  function(app, now, before) ... end
)

ui.every(60, function(app) ... end)
```

- A component that reads `count.get()` is drawn again after `count.set`.
  Set values in handlers, not while drawing. A saved value is what JSON can
  hold, at most 1 MB. State stays when the plugins load again.
- Events: `run_started`, `run_finished`, `needs_attention`, `session_ended`
  (of any session), `session_opened` and `action` (see [Sheets](#sheets)).
- `ui.every` runs at least 0.1 s apart.
- `all_sessions` has a session that ended for about a minute, and longer
  while something needs it: it is open, in a section, or shown by the Filter
  or by your `SessionFilter`. A plugin that shows ended sessions itself says
  when with `ui.keep_ended`; those of the last six hours are then read and
  kept:

  ```lua
  ui.keep_ended(function(ctx) return with_ended.get() end)
  ```

## Pages

```lua
ui.view {
  id = "notes",
  title = "Notes",
  view = function(ctx) return column { id = "notes", children = { ... } } end,
}
ui.command { id = "notes", title = "Notes", menu = "View", run = function(app)
  app.open_view("notes")
end }
```

A page shows in the place of the session, with a Close button.

## Sheets

The built-in UI keeps which of the Rename sheets (of a session, of a host)
and Settings is open. The actions that open and close them reach it as the
event `action`, whoever runs them: a button, the menu bar, a plugin or
`babysit-app action`.

```lua
ui.on("action", function(app, event)
  if event.action.kind == "show_settings" then ... end
end)
```

- `event.action` has a `kind`: `begin_rename` (with `host`, `id`, `label`,
  `title`), `begin_rename_host` (`host`, `name`, `label`, `custom_label`),
  `cancel_rename` (also once a rename is sent), `show_settings` and
  `hide_settings`.
- A plugin can replace `RenameSheet` and `RenameHostSheet`, whose props are
  these fields, and `SettingsSheet`. They are drawn only while open. Give the
  `sheet` a `dismiss` (`"cancel_rename"`, `"hide_settings"`): Esc runs it.
- What Settings shows is `ctx.data.app.settings_info`. `ctx.data.app.sheets`
  has only the sheets the app keeps, `new_session` and `section`; it no
  longer has `rename`, `rename_host` and `settings`.
- One sheet shows at a time: opening one closes the others, but for the
  question before a Stop (`ctx.data.deck.confirm_stop`), which is the app's.

## Images

`images` draws the image blocks of a tool result. A click runs its
`on_press(app, image)`; without one, `app.open_image(image)`. The component
`ImagePreview` draws the image `ui.shown_image()` gives (nil: none), and a
plugin can replace it:

```lua
ui.replace("ImagePreview", function()
  local image = ui.shown_image()
  return image and layer {
    id = "viewer",
    dim = 0.8,
    on_dismiss = function(app) app.close_image() end,
    background = image_viewer { id = "image", image = image, margin = 24 },
    children = { text { id = "size", text = `{image.width} x {image.height}` } },
  }
end)
```

- An `image` has `width` and `height` in pixels (nil when they cannot be
  read) and its `type` (`"image/png"`). It can be kept in a `ui.state`, not
  in a `ui.saved`; its data is not in Luau. `app.download { image = image }`
  saves it, and `DownloadMenu` gets it as `props.image`.
- `image_viewer` zooms and moves an image in the room its parent leaves, in
  a `layer` or any container (not in a list row): a pinch, a double click or
  double tap, a scroll or a finger while it is zoomed in. Its component hears
  only of `on_zoom(app, zoomed)`, when that changes, and of `on_tap(app)`.
- `layer` covers the window from anywhere in the tree (not from a list row),
  over the sheets and under menus. What is beneath gets no keys, clicks or
  scrolls, and the focus back when the layer goes. `on_dismiss` runs on Esc,
  on a click beside what it shows (unless `dismiss_outside = false`) and, on
  a touch screen, when an `image_viewer` in it is dragged or pinched away.
  The `background` fills the window; the children are a column over it,
  clear of the notch and the home indicator.
- A button over an image: `variant = "overlay"`, a round one with an `icon`.

## Which sessions show

`SessionGroups(nil, ctx)` names sessions and puts them in groups at the top
of the list. The user's folders are such groups:

```lua
ui.replace("SessionGroups", function(_, ctx, original)
  local groups = original()
  table.insert(groups, 1, {
    id = "release",
    title = "Release",
    sessions = { "local/s1", "ts://box/s2" }, -- "host/id", a row's key
    nested = true,
  })
  return groups
end)
```

- The list shows the sessions whatever the filter shows, ended ones too. A
  group without sessions shows as well (its item has `empty`).
- `nested = true` brings the sessions they started, under them, as far as the
  filter shows those. One that a
  group names itself is in that group; of two that name it, the first has it.
- `collapsed = true` or `false`: the plugin opens and closes the group, in
  its `GroupRow`. Left out, `toggle_group` does and the app remembers it.
- The id of a folder's group starts with `folder:`.

Three more say it of each of `ctx.data.all_sessions`:

- `SessionFilter(session, ctx)`: whether the list shows it. The built-in one
  returns `session.shown`, what the Filter says.
- `SessionOrder`: a number, a string or a list of them, the smallest first;
  nil leaves the order chosen in the Filter.
- `SessionGroup`: a section's title, or `{ id, title, order }`; nil leaves
  the grouping chosen.

`SessionGroups` or `SessionGroup`? The first is asked once and names its
sessions, also those that are not listed now; it costs nothing per session.
The second is a rule: it is asked about every session, and a group is there
while a session is in it. `SessionGroups` goes first: a session it names is in
that group whatever the rules say. A rule that gives the id of one of its
groups puts the session there too. `session.group` in the rows of
`ctx.data.sessions` and `ctx.data.all_sessions` is the id of the group a
session is in, by either.

```lua
ui.replace("SessionFilter", function(session, ctx, original)
  return original() and not session.label:find("^tmp")
end)
```

## Layout

`App` is the root. Put its parts where you like, or leave them out:

```lua
-- The session list on the right.
ui.replace("App", function()
  return row { id = "root", grow = true, children = {
    component("Main"), component("Sidebar"), component("Toasts"), component("Sheets"),
  } }
end)
```

- `session_view { id, session, view, props }` draws a component (`"Main"`
  when none is named) for another session, a row of `all_sessions` or
  `"host/id"`. It is a whole conversation of its own: two next to each other
  work. `component("LogView")` next to `component("Main")` keeps the log in
  view.
- `resizable = { min = 200, max = 480 }` (or `leave`, the room left for the
  rest) lets the user drag a container's edge; `edge = "left"` the left one.
  The app keeps the width by the node's id.
- `drawer = true` marks the container that a compact window shows in a
  drawer, and `measured = true` the one whose width `ctx.view.narrow`,
  `width` and `at_least` are about.
- Put `Toasts` and `Sheets` last: later nodes are drawn on top.

## Colors

```lua
ui.theme {
  light = { accent = "#0a7d4f" },
  dark = { accent = "#35c98b", content = "#101214" },
}
```

The names: `label`, `secondary`, `tertiary`, `quaternary`, `separator`,
`accent`, `on_accent`, `red`, `orange`, `green`, `blue`, `purple`, `menu`,
`menu_border`, `menu_separator`, `window`, `content`, `sidebar`, `band`,
`card`, `sheet`, `sheet_row`, `code`, `hover`, `inactive_selection`,
`control`, `control_border`, `backdrop`, `toast`, `toast_border`, and for
code `syntax_keyword`, `syntax_string`, `syntax_comment`, `syntax_number`,
`syntax_type`, `syntax_function`, `syntax_link`. The two fonts are chosen in
Settings.

## Limits

They only keep the window from freezing. A plugin can raise them.

```lua
ui.limits { draw = 50, load = 2000, memory = 256 }  -- ms, ms, MB
```

Without it a component may take 20 ms, loading 500 ms, and all plugins
together 64 MB. A component that a list shows a thousand times should take
far less: read only what it shows, and leave long work to a handler.

## How nodes behave

What the props in `ui types` do not say:

- **Focus.** The first textarea with `autofocus` is the composer: it has
  focus whenever it is shown and enabled, no sheet is open and no other field
  has it; keys typed elsewhere go into it. Return runs its `submit`; ⇧Return
  and ⌥Return break the line.
- **Code.** `textarea { code = true }` is monospaced and Return breaks the line;
  `rows` is its least height.
- **Text fields in list rows** are one per item, made when the item is
  first drawn. They take no `autofocus`, `keys`, `change` or `shortcut`.
- **Collapsibles** open and close on the chevron and on the `toggle` node (by
  default the header's first), so text in the rest of the header can be
  selected. What the user opened stays open. On a touch screen those in a
  list start closed. `remember` keeps the choice per session in `state.json`.
- **Containers.** `hidden` keeps the room of a container and draws nothing;
  `visible = false` takes no room. `overlay` draws it over its parent. `wrap`
  puts what does not fit in a row on further lines. `fill` takes the
  remaining room instead of `width`.
- **Files.** A `text` with a `file` names a file on the session's host: a
  click downloads and opens it, and it can be dragged out of the window. A
  container's `drop_files` names the textarea that takes the paths of files
  dropped on it; for a session on another host they are uploaded first.
- **Links.** `text.url` and the runs of `spans` open on a click:
  `babysit://open` in this window, `http(s)` in the browser, a file path as a
  `file` does.
- **Code.** A `language` is a file's name; it decides how code is
  highlighted. Text over 256 KB, or with a line over 4096 bytes, is plain.
- **Lists.** A `virtual_list` with `follow_tail` stays at its end, and
  `JumpToEnd` is drawn over it, with the list's id as `list` and whether it
  is at its end as `at_end`. It should return a container with `overlay`.
  `scroll_to_end { list = id }` goes to the end of any list. `on_reach_start`
  runs when the first item comes into view.
- **Menus of the app.** `DownloadMenu` and `AttachMenu` return a list of
  menu entries, as `menu_button.items` takes, and not a node.
  `DownloadMenu` is the context menu of a file's name (`props.file`, its
  path) or of an image (`props.image`, see [Images](#images)) on the Mac; nil
  opens none. `AttachMenu` is what `attach_files` asks without a `from`
  (`props.input`, the text field's id); nil opens the file picker at once.
- **Scrolls.** A `scroll` shows a scrollbar, as a `virtual_list` does, when
  its children are taller than it. Its background and separators stay in
  place.
- **Drag and context menus** work with the mouse; on a touch screen a long
  press opens the `context_menu`.
- **Toasts.** `ctx.view.toasts` has at most three, newest first. Info and
  success go after about 4 s, warnings and errors stay until closed.
  `ToastText` finds the words of one: it gets what happened (the type
  `Notice`) and returns a title and, if any, a detail. `kind` says what it is
  about, and which other fields it has:

  | `kind` | Fields |
  |---|---|
  | `message` (why an action failed, and all that has no kind of its own) | `text` |
  | `agent_action` (a program used the CLI) | `agent`, `action`, and of `host`, `id`, `title`, `direction`, `confirm` what the action has |
  | `downloading` | `name`, `received` and `total` in bytes (`total` when known) |
  | `downloaded`, `revealed` (shown in the Finder), `uploading` | `name` |
  | `download_failed`, `open_failed` | `name`, `error` |
  | `upload_failed` | `name`, `error` or `folder`, `more` |
  | `attach_failed` (a photo did not load) | `name` and `error` when known, `more` |
  | `uploaded_not_inserted` | `host`, `paths` |
  | `update_ready`, `update_installing`, `update_downloading`, `update_verifying`, `up_to_date` | `version` |
  | `update_failed` | `version`, `error` |
  | `update_check_failed` | `error` |
  | `link_unknown_host`, `link_not_found` | `id`, `host`, `name` (the host's) |
  | `link_lookup_failed` | `id`, `host`, `name`, `error` |
  | `maybe_sent` | `action` |
  | `maybe_written` | `action`, `error` |
  | `engine_stopped`, `nothing_to_restore`, `update_checking` | |

  ```lua
  ui.replace("ToastText", function(notice, ctx, original)
    if notice.kind == "downloaded" then
      return `Saved {notice.name}`
    end
    return original()
  end)
  ```

  No notice is lost: when it fails or returns no title, the one before it
  says it. To hide a toast, return nil from `Toast`. `babysit-app notices`
  prints the app's own words.
- **Sheets** are modal. The `focus` field (else the first) has focus when one
  opens, with its `value` selected; Esc or a click outside runs `dismiss`.

## Sending and stopping

- `send_prompt` and `answer_dialog` go through an outbox: they are taken
  while the session runs, connected or not, and sent when the network lets
  them (`ctx.data.session.outbox`; `cancel_outbox` takes one back). The other
  live actions (`abort`, `dequeue`, `send_rpc`, `set_model`, `set_thinking`)
  need a connected session.
- `stop_session` asks first: it sets `ctx.data.deck.confirm_stop`, and a
  second one stops the session. `stop_session { confirmed = true }` stops it
  at once.
- `load_earlier` reads the output before the transcript's start.
- `show_quiet_records` shows the records the agent's own interface hides, in
  gray.
