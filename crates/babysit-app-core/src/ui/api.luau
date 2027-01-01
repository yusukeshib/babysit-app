-- A table of nodes; `cond and node` leaves out a node, `nil` too.
export type Children = { Node | false | nil }

-- What a component returns: made by `row { ... }`, `text { ... }`, ...
export type Node = { type: string }

-- What a button, a menu entry or a key runs: a function, an action by its
-- name, or a table with `name` and its arguments. A drop handler also gets
-- what was dropped.
export type Action = ((app: App, value: any) -> ()) | string | { name: string, [string]: any }

-- What a component draws with.
export type Ctx = {
  data: Data,
  -- `data.view`: the window. `at_least` asks for a width of the session's
  -- column (as `width`, at the default text size) without drawing again at
  -- every change of it.
  view: ViewData & { at_least: (width: number) -> boolean },
  -- `data.actions`: whether each action can run now, and why not.
  actions: { [string]: { enabled: boolean, reason: string? } },
  -- What the text fields and selects hold, by id.
  input: { [string]: string },
  -- A value the component keeps, by name, with its first value.
  state: <T>(name: string, first: T) -> (T, (T) -> ()),
}

export type AppApi = {
  data: Data,
  view: ViewData & { at_least: (width: number) -> boolean },
  actions: { [string]: { enabled: boolean, reason: string? } },
  -- The text in a text field of the same item, or of the window.
  input: (id: string) -> string,
  -- Runs a program with its arguments, or a line of /bin/sh.
  exec: (command: string | { string }, options: {
    cwd: string?,
    env: { [string]: string }?,
    stdin: string?,
    timeout: number?,
  }?) -> { ok: boolean, code: number?, stdout: string, stderr: string },
  fetch: (url: string, options: {
    method: string?,
    headers: { [string]: string }?,
    body: string?,
    timeout: number?,
  }?) -> { ok: boolean, status: number, headers: { [string]: string }, body: string },
  sleep: (seconds: number) -> (),
  fs: {
    read: (path: string) -> string?,
    write: (path: string, data: string) -> (),
    append: (path: string, data: string) -> (),
    list: (path: string) -> { { name: string, folder: boolean } },
    remove: (path: string) -> (),
  },
  json: Json,
  open_view: (id: string) -> (),
  close_view: () -> (),
  -- Shows an image that `images` gave in the component `ImagePreview`.
  open_image: (image: Image) -> (),
  close_image: () -> (),
}

export type Json = { encode: (value: any) -> string, decode: (text: string) -> any }

export type Cell<T> = { get: () -> T, set: (value: T) -> () }

-- A node, or other values for components that say something (as `ToolName`).
export type Component = (props: any, ctx: Ctx) -> ...any

-- What a closed tool row shows: its lines, a note above and below them, and
-- the name of the file they are of.
export type Preview = { text: string, above: string?, below: string?, file: string? }

-- How a tool shows: each a value, or a function of the item.
export type ToolDisplay = {
  name: (string | (item: any, ctx: Ctx) -> string?)?,
  icon: (string | (item: any, ctx: Ctx) -> string?)?,
  -- The text, whether it is code, and the file it names.
  summary: (string | (item: any, ctx: Ctx) -> (string?, boolean?, string?))?,
  -- What shows below the header while it is closed; `false`: nothing.
  preview: (Preview | false | (item: any, ctx: Ctx) -> (Preview | false)?)?,
  -- How many lines of its output that is (`bash`, `write` and errors).
  preview_lines: (number | (item: any, ctx: Ctx) -> number?)?,
  -- What shows open, below the header.
  body: ((item: any, ctx: Ctx) -> Children?)?,
  -- The whole row.
  row: ((item: any, ctx: Ctx) -> Node?)?,
}

-- What `require("babysit/ui")` gives.
export type Ui = {
  define: (name: string, draw: Component) -> (),
  replace: (name: string, draw: (props: any, ctx: Ctx, original: (props: any?) -> ...any) -> ...any) -> (),
  tool: (name: string, display: ToolDisplay) -> (),
  add: (place: string, entry: {
    id: string,
    order: number?,
    view: (ctx: Ctx, item: any) -> Node?,
  }) -> (),
  command: (command: {
    id: string,
    -- As a function: nil leaves the command out of its menu.
    title: (string | (ctx: Ctx) -> string?)?,
    menu: string?,
    shortcut: (string | { string })?,
    line_above: boolean?,
    enabled: ((ctx: Ctx) -> boolean)?,
    checked: ((ctx: Ctx) -> boolean)?,
    run: (Action | false)?,
  }) -> (),
  -- The commands that have a title now, in order, for a menu of your own.
  commands: (ctx: Ctx) -> { {
    id: string,
    title: string,
    menu: string?,
    -- The app's own, and not a plugin's.
    builtin: boolean,
    enabled: boolean,
    checked: boolean,
    run: Action,
  } },
  view: (view: { id: string, title: string?, view: (ctx: Ctx) -> Node? }) -> (),
  watch: (read: (ctx: Ctx) -> any, run: (app: App, now: any, before: any) -> ()) -> (),
  on: ((
    event: "run_started" | "run_finished" | "needs_attention" | "session_ended" | "session_opened",
    run: (app: App, event: { name: string, session: any }) -> ()
  ) -> ())
    -- An action the UI carries out, by its `kind`: `begin_rename` (with `host`, `id`,
    -- `label`, `title`), `begin_rename_host` (`host`, `name`, `label`,
    -- `custom_label`), `cancel_rename`, `show_settings`, `hide_settings`.
    & ((
      event: "action",
      run: (app: App, event: { name: string, action: any }) -> ()
    ) -> ()),
  every: (seconds: number, run: (app: App) -> ()) -> (),
  keep_ended: (needs: (ctx: Ctx) -> boolean) -> (),
  state: <T>(name: string, first: T) -> Cell<T>,
  saved: <T>(name: string, first: T) -> Cell<T>,
  limits: (limits: { draw: number?, load: number?, memory: number? }) -> (),
  theme: (colors: { light: { [string]: string }?, dark: { [string]: string }? }) -> (),
  has: (value: any) -> boolean,
  call: (name: string, props: any, ctx: Ctx) -> ...any,
  added: (place: string, ctx: Ctx, item: any) -> { Node },
  tool_field: (tool: string, field: string, item: any, ctx: Ctx) -> any,
  shown_view: () -> (string?, string?),
  -- The image `app.open_image` shows; another value each time one opens.
  shown_image: () -> Image?,
  json: Json,
}

-- A component drawn on its own: it runs again only when what it reads, or
-- its props, change. Two of one name under one parent need keys.
declare component: (name: string, props: any?, key: string?) -> Node

-- The first `max` lines of `text` (`tail`: the last ones), and how many it has.
declare lines: (text: string, max: number, tail: boolean?) -> ({ string }, number)

-- A length that does not follow the text size: `n` points at any size, for
-- what the text does not decide (`height = px(52)`, the window's title bar).
declare px: (n: number) -> Length
