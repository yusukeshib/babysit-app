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
  -- column without drawing again at every change of it.
  view: any,
  -- `data.actions`: whether each action can run now, and why not.
  actions: any,
  -- What the text fields and selects hold, by id.
  input: { [string]: string },
  -- A value the component keeps, by name, with its first value.
  state: <T>(name: string, first: T) -> (T, (T) -> ()),
}

export type AppApi = {
  data: Data,
  view: any,
  actions: any,
  -- The text in a text field of the same item, or of the window.
  input: (id: string) -> string,
  -- Runs a program with its arguments, or a line of /bin/sh.
  exec: (command: string | { string }, options: {
    cwd: string?,
    env: { [string]: string }?,
    stdin: string?,
    timeout: number?,
  }?) -> { code: number?, stdout: string, stderr: string },
  fetch: (url: string, options: {
    method: string?,
    headers: { [string]: string }?,
    body: string?,
    timeout: number?,
  }?) -> { status: number, headers: { [string]: string }, body: string },
  sleep: (seconds: number) -> (),
  fs: {
    read: (path: string) -> string?,
    write: (path: string, data: string) -> (),
    append: (path: string, data: string) -> (),
    list: (path: string) -> { { name: string, dir: boolean } },
    remove: (path: string) -> (),
  },
  json: Json,
  open_view: (id: string) -> (),
  close_view: () -> (),
}

export type Json = { encode: (value: any) -> string, decode: (text: string) -> any }

export type Cell<T> = { get: () -> T, set: (value: T) -> () }

type Component = (props: any, ctx: Ctx) -> Node?

-- What `require("babysit/ui")` gives.
export type Ui = {
  define: (name: string, draw: Component) -> (),
  replace: (name: string, draw: (props: any, ctx: Ctx, original: Component) -> Node?) -> (),
  tool: (name: string, display: { [string]: any }) -> (),
  add: (place: string, entry: {
    id: string,
    order: number?,
    view: (ctx: Ctx, item: any) -> Node?,
  }) -> (),
  command: (command: {
    id: string,
    title: string?,
    menu: string?,
    shortcut: (string | { string })?,
    line_above: boolean?,
    enabled: ((ctx: Ctx) -> boolean)?,
    checked: ((ctx: Ctx) -> boolean)?,
    run: (Action | false)?,
  }) -> (),
  view: (view: { id: string, title: string?, view: (ctx: Ctx) -> Node? }) -> (),
  watch: (read: (ctx: Ctx) -> any, run: (app: App, now: any, before: any) -> ()) -> (),
  on: (
    event: "run_started" | "run_finished" | "needs_attention" | "session_ended" | "session_opened",
    run: (app: App, event: { name: string, session: any }) -> ()
  ) -> (),
  every: (seconds: number, run: (app: App) -> ()) -> (),
  state: <T>(name: string, first: T) -> Cell<T>,
  saved: <T>(name: string, first: T) -> Cell<T>,
  limits: (limits: { draw: number?, load: number?, memory: number? }) -> (),
  theme: (colors: { light: { [string]: string }?, dark: { [string]: string }? }) -> (),
  has: (value: any) -> boolean,
  call: (name: string, props: any, ctx: Ctx) -> Node?,
  added: (place: string, ctx: Ctx, item: any) -> { Node },
  tool_field: (tool: string, field: string, item: any, ctx: Ctx) -> any,
  shown_view: () -> (string?, string?),
  json: Json,
}

-- A component drawn on its own: it runs again only when what it reads, or
-- its props, change. Two of one name under one parent need keys.
declare component: (name: string, props: any, key: string?) -> Node
