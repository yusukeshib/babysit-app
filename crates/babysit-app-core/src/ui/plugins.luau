-- The plugin registry behind `require("babysit/ui")`: components and the
-- plugins that replace them, displays per tool, and what is added at a
-- place. The built-in screens are plugins too, loaded first.
--
-- `host.failed(plugin, what, message)`: a plugin's function failed; it also
-- gives the next implementation a fresh time budget.

return function(host)
  local registry = {}

  -- name -> { { plugin, fn } }, the last one is used first.
  local components = {}
  -- tool name -> { { plugin, spec } }
  local tools = {}
  -- place -> { { plugin, id, order, view } }, in order.
  local places = {}
  -- command id -> { { plugin, spec } }, and the ids in order.
  local commands = {}
  local command_order = {}
  -- { plugin, read, run } and { plugin, seconds, run }
  local watches = {}
  -- id -> { plugin, title }
  local views = {}
  -- { plugin, light, dark }, in order.
  local themes = {}
  local timers = {}
  local ended = {}
  -- What the plugin being loaded registered. Applied when it loaded.
  local pending = nil

  local function list_of(map, key)
    local list = map[key]
    if not list then
      list = {}
      map[key] = list
    end
    return list
  end

  local function check(value, kind: string, what: string)
    if type(value) ~= kind then
      error(`{what} must be a {kind}, not {type(value)}`, 3)
    end
  end

  -- Only the built-in implementations count (see `registry.draw`).
  local builtin_only = false

  -- The plugin whose function runs now; after an error that got through
  -- everything, the one it came from.
  local running = nil

  local run

  -- No tables here: this also runs when memory ran out.
  local function finish(what: string, list, i: number, props, ctx, outer, ok, ...)
    if ok then
      running = outer
      return i, ...
    end
    host.failed(list[i].plugin, what, tostring((...)))
    return run(what, list, i - 1, props, ctx)
  end

  local function results(_, ...)
    return ...
  end

  -- Calls implementation `i` of `list`; `original` in it calls the one
  -- before. One that fails gives way to the one before it. Returns which
  -- one it was, and its results.
  function run(what: string, list, i: number, props, ctx)
    if i < 1 then
      error(`{what}: nothing is left that can draw it`, 0)
    end
    local function original(p)
      return results(run(what, list, i - 1, if p == nil then props else p, ctx))
    end
    local outer = running
    running = list[i].plugin
    return finish(what, list, i, props, ctx, outer, pcall(list[i].fn, props, ctx, original))
  end

  local function implementations(name: string)
    return components[name] or error(`no component {name}`, 0)
  end

  function registry.call(name: string, props, ctx)
    local list = implementations(name)
    return results(run(name, list, if builtin_only then 1 else #list, props, ctx))
  end

  -- Whether a plugin says which sessions the list shows, and how.
  function registry.judges(): boolean
    for _, name in { "SessionFilter", "SessionOrder", "SessionGroup" } do
      if #implementations(name) > 1 then
        return true
      end
    end
    return false
  end

  -- What they say of `session`: whether it shows, its order, and the id,
  -- title and order of its group.
  function registry.judge(session, ctx)
    if not registry.call("SessionFilter", session, ctx) then
      return false
    end
    local order = registry.call("SessionOrder", session, ctx)
    local group = registry.call("SessionGroup", session, ctx)
    if type(group) == "table" then
      local id = tostring(group.id or group.title)
      return true, order, id, tostring(group.title or id), group.order
    elseif group ~= nil then
      return true, order, tostring(group), tostring(group), nil
    end
    return true, order
  end

  function registry.running(): string?
    return running
  end

  -- Draws with implementation `level` or one before it (`nil`: the last
  -- one; 0: with nothing but the built-in ones). Returns the level that
  -- drew, its plugin and the node.
  function registry.draw(name: string, level: number?, props, ctx)
    local list = implementations(name)
    builtin_only = level == 0
    running = nil
    local at = if level == 0 then 1 else level or #list
    local ok, used, node = pcall(run, name, list, at, props, ctx)
    builtin_only = false
    if not ok then
      error(used, 0)
    end
    return used, list[used].plugin, node
  end

  -- `field` of a tool's display: a value, or a function of the item. The
  -- newest plugin that has the field wins; `nil` when none does.
  function registry.tool(tool: string, field: string, item, ctx)
    local list = tools[tool]
    for i = if list and not builtin_only then #list else 0, 1, -1 do
      local entry = list[i]
      local value = entry.spec[field]
      if type(value) == "function" then
        local ok, a, b, c = pcall(value, item, ctx)
        if ok then
          return a, b, c
        end
        host.failed(entry.plugin, `tool {tool}.{field}`, tostring(a))
      elseif value ~= nil then
        return value
      end
    end
    return nil
  end

  -- The nodes added at `place`; one that fails is left out.
  function registry.added(place: string, ctx, item)
    local out = {}
    for _, entry in if builtin_only then {} else places[place] or {} do
      local ok, node = pcall(entry.view, ctx, item)
      if not ok then
        host.failed(entry.plugin, `{place}/{entry.id}`, tostring(node))
      elseif node then
        table.insert(out, node)
      end
    end
    return out
  end

  function registry.themes()
    return themes
  end

  -- The commands: what later plugins say of one goes over what earlier
  -- ones said. `before`: as it was without the last one.
  function registry.commands()
    local out = {}
    for _, id in command_order do
      local all = nil
      for _, entry in commands[id] or {} do
        local before = all
        all = if before then table.clone(before) else {}
        for k, v in entry.spec do
          all[k] = v
        end
        all.plugin = entry.plugin
        all.before = before
      end
      if all and all.run then
        table.insert(out, all)
      end
    end
    return out
  end

  -- What a command is called: whether anything says it, and the title; nil
  -- when it is not in its menu now. `ctx` is nil before there is data.
  function registry.title(id: string, ctx)
    local list = commands[id] or {}
    for i = #list, 1, -1 do
      local entry = list[i]
      local title = entry.spec.title
      local why = nil
      if type(title) == "function" then
        if not ctx then
          return true, nil
        end
        local ok, said = pcall(title, ctx)
        if not ok then
          why = tostring(said)
        elseif said ~= nil and type(said) ~= "string" then
          why = `it must return a string or nil, not {type(said)}`
        else
          return true, said
        end
      elseif type(title) == "string" then
        return true, title
      elseif title ~= nil then
        why = `it must be a string or a function, not {type(title)}`
      end
      if why then
        host.failed(entry.plugin, `command {id}: title`, why)
      end
    end
    return false, nil
  end

  -- The menus that the commands of `plugin` are in, in order.
  function registry.menus(plugin: string)
    local out = {}
    for _, id in command_order do
      for _, entry in commands[id] or {} do
        local menu = entry.spec.menu
        if entry.plugin == plugin and menu and not table.find(out, menu) then
          table.insert(out, menu)
        end
      end
    end
    return out
  end

  -- What the last `name` that gives a text says of `about`: the text and
  -- its detail, if any; nil when none does.
  function registry.words(name: string, about, ctx)
    local list = implementations(name)
    local i = #list
    while i > 0 do
      local ok, used, text, detail = pcall(run, name, list, i, about, ctx)
      if not ok then
        return nil
      end
      if type(text) == "string" and text ~= "" and (detail == nil or type(detail) == "string") then
        return text, detail
      end
      local said = `{type(text)}, {type(detail)}`
      host.failed(list[used].plugin, name, `it must return a text and, if any, a detail, not {said}`)
      i = used - 1
    end
    return nil
  end

  -- What the last `name` that gives a boolean decides about `about`; false
  -- when none does.
  function registry.decides(name: string, about, ctx): boolean
    local list = implementations(name)
    local i = #list
    while i > 0 do
      local ok, used, said = pcall(run, name, list, i, about, ctx)
      if not ok then
        return false
      end
      if type(said) == "boolean" then
        return said
      end
      host.failed(list[used].plugin, name, `it must return a boolean, not {type(said)}`)
      i = used - 1
    end
    return false
  end

  registry.watches = watches
  registry.timers = timers

  -- Whether a plugin needs the sessions that ended lately.
  function registry.keeps_ended(ctx): boolean
    for _, entry in ended do
      local ok, needs = pcall(entry.run, ctx)
      if not ok then
        host.failed(entry.plugin, "keep_ended", tostring(needs))
      elseif needs then
        return true
      end
    end
    return false
  end

  local shown_view = host.cell("babysit/ui", "view", nil, false)
  local shown_image = host.cell("babysit/ui", "image", nil, false)

  -- Stops the handler until the app has done it.
  local function wait(kind: string, args)
    host.ask(kind, args)
    local ok, value = coroutine.yield()
    if not ok then
      error(value, 3)
    end
    return value
  end

  -- What a handler gets: `app.send_prompt { input = "..." }` runs an action,
  -- `app.input("id")` is the text in a text field of the same item or of the
  -- window. What takes time stops the handler, not the app.
  registry.app = table.freeze(setmetatable({
    input = host.input,
    data = host.data,
    view = host.view,
    actions = host.actions,
    exec = function(argv, options)
      local args = table.clone(options or {})
      args.argv = if type(argv) == "string" then { "/bin/sh", "-c", argv } else argv
      return wait("exec", args)
    end,
    fetch = function(url, options)
      local args = table.clone(options or {})
      args.url = url
      return wait("fetch", args)
    end,
    sleep = function(seconds)
      wait("sleep", { seconds = seconds })
    end,
    fs = table.freeze {
      read = function(path)
        return wait("read", { path = path })
      end,
      write = function(path, data)
        wait("write", { path = path, data = data })
      end,
      append = function(path, data)
        wait("write", { path = path, data = data, append = true })
      end,
      list = function(path)
        return wait("list", { path = path })
      end,
      remove = function(path)
        wait("remove", { path = path })
      end,
    },
    -- Shows a page of `ui.view`, and goes back.
    open_view = function(id)
      if not views[id] then
        error(`no view {id}`, 2)
      end
      shown_view.set(id)
    end,
    close_view = function()
      shown_view.set(nil)
    end,
    -- Shows an image of `images` in the component `ImagePreview`, and
    -- closes it.
    open_image = function(image)
      shown_image.set(host.image(image, shown_image.get()))
    end,
    close_image = function()
      shown_image.set(nil)
    end,
    json = table.freeze { encode = host.encode, decode = host.decode },
  }, {
    __index = function(_, name)
      return function(args)
        host.act(name, args)
      end
    end,
  }))

  -- Every session's `field`, by its key.
  local function each_session(field: string)
    return function(ctx)
      local out = {}
      for _, s in ctx.data.all_sessions or {} do
        out[s.key] = s[field] or false
      end
      return out
    end
  end

  local function session_of(app, key: string)
    for _, s in app.data.all_sessions or {} do
      if s.key == key then
        return s
      end
    end
    return nil
  end

  -- An event for each session whose `field` became `to`.
  local function became(field: string, to)
    return each_session(field), function(app, now, before, fire)
      for key, value in now do
        if value == to and before[key] ~= nil and before[key] ~= to then
          fire { session = session_of(app, key) }
        end
      end
    end
  end

  -- What `ui.on` takes: what to watch, and what to tell of a change.
  local EVENTS = {
    run_started = { became("busy", true) },
    run_finished = { became("busy", false) },
    needs_attention = { became("needs_attention", true) },
    session_ended = { became("running", false) },
    session_opened = {
      function(ctx)
        local s = ctx.data.session
        return s and s.open and `{s.host}/{s.id}`
      end,
      function(app, now, _, fire)
        if now then
          fire { session = session_of(app, now) }
        end
      end,
    },
    -- An action the app leaves to the UI ran. Several can come at once.
    action = {
      function(ctx)
        local all = ctx.data.app and ctx.data.app.requests
        return if all and #all > 0 then all[#all].n else 0
      end,
      function(app, now, before, fire)
        for _, r in if now > before then app.data.app.requests else {} do
          if r.n > before then
            fire { action = host.decode(host.encode(r.action)) }
          end
        end
      end,
    },
  }

  -- The `ui` that `plugin` gets.
  local function api(plugin: string)
    local ui = {}

    local function register(apply)
      if not pending or pending.plugin ~= plugin then
        error("register things as the plugin loads, not later", 3)
      end
      table.insert(pending, apply)
    end

    -- A new component. Others can replace it.
    function ui.define(name: string, fn)
      check(name, "string", "a component's name")
      check(fn, "function", name)
      register(function()
        if components[name] then
          error(`{name} exists already: use ui.replace`, 0)
        end
        components[name] = { { plugin = plugin, fn = fn } }
      end)
    end

    function ui.replace(name: string, fn)
      check(name, "string", "a component's name")
      check(fn, "function", name)
      register(function()
        if not components[name] then
          error(`no component {name} to replace`, 0)
        end
        table.insert(components[name], { plugin = plugin, fn = fn })
      end)
    end

    function ui.tool(name: string, spec)
      check(name, "string", "a tool's name")
      check(spec, "table", `tool {name}`)
      register(function()
        table.insert(list_of(tools, name), { plugin = plugin, spec = spec })
      end)
    end

    function ui.add(place: string, entry)
      check(place, "string", "a place")
      check(entry, "table", place)
      check(entry.id, "string", `{place}: id`)
      check(entry.view, "function", `{place}/{entry.id}: view`)
      register(function()
        local list = list_of(places, place)
        table.insert(list, {
          plugin = plugin,
          id = entry.id,
          order = entry.order or 100,
          at = #list,
          view = entry.view,
        })
        table.sort(list, function(a, b)
          if a.order ~= b.order then
            return a.order < b.order
          end
          return a.at < b.at
        end)
      end)
    end

    -- What a key, a menu or `app.run` runs. `spec`: `title` (a string, or a
    -- function of `ctx`), `shortcut` (one or a list), `menu`, `enabled(ctx)`
    -- and `run`, an action or a function.
    -- With an id that exists, it changes what it has of these; `run = false`
    -- takes the command out.
    function ui.command(spec)
      check(spec, "table", "a command")
      check(spec.id, "string", "a command's id")
      register(function()
        if not commands[spec.id] then
          if spec.run == nil then
            error(`command {spec.id}: no \`run\``, 0)
          end
          table.insert(command_order, spec.id)
        end
        table.insert(list_of(commands, spec.id), { plugin = plugin, spec = spec })
      end)
    end

    -- The commands that have a title now, for a menu of one's own.
    function ui.commands(ctx)
      local out = {}
      for _, c in registry.commands() do
        local function ask(field: string, otherwise: boolean): boolean
          if not c[field] then
            return otherwise
          end
          local ok, said = pcall(c[field], ctx)
          if not ok then
            host.failed(c.plugin, `command {c.id}: {field}`, tostring(said))
            return otherwise
          end
          return not not said
        end
        local _, title = registry.title(c.id, ctx)
        if title then
          table.insert(out, {
            id = c.id,
            title = title,
            menu = c.menu,
            builtin = c.plugin:sub(1, 8) == "babysit/",
            enabled = ask("enabled", true),
            checked = ask("checked", false),
            run = c.run,
          })
        end
      end
      return out
    end

    -- Calls `run(app, now, before)` when what `read(ctx)` returns changes.
    function ui.watch(read, run)
      check(read, "function", "what to watch")
      check(run, "function", "what a watch runs")
      register(function()
        table.insert(watches, { plugin = plugin, read = read, run = run })
      end)
    end

    -- Calls `run(app, event)` when `event` happens.
    function ui.on(event: string, run)
      check(run, "function", `{event}: what it runs`)
      local e = EVENTS[event]
      if not e then
        local names = {}
        for name in EVENTS do
          table.insert(names, name)
        end
        table.sort(names)
        error(`no event {event}: there are {table.concat(names, ", ")}`, 2)
      end
      ui.watch(e[1], function(app, now, before)
        e[2](app, now, before, function(about)
          about.name = event
          run(app, about)
        end)
      end)
    end

    -- Calls `run(app)` every `seconds`.
    function ui.every(seconds: number, run)
      check(seconds, "number", "ui.every: the seconds")
      check(run, "function", "ui.every: what it runs")
      register(function()
        table.insert(timers, { plugin = plugin, seconds = seconds, run = run })
      end)
    end

    -- While `needs(ctx)` is true, `all_sessions` has the sessions that
    -- ended lately also when the filter does not show them.
    function ui.keep_ended(needs)
      check(needs, "function", "ui.keep_ended")
      register(function()
        table.insert(ended, { plugin = plugin, run = needs })
      end)
    end

    -- A value of the plugin that components read with `get()` and handlers
    -- change with `set(v)`.
    function ui.state(name: string, first)
      check(name, "string", "a state's name")
      return table.freeze(host.cell(plugin, name, first, false))
    end

    -- One that is still there after a restart. JSON values only.
    function ui.saved(name: string, first)
      check(name, "string", "a saved value's name")
      return table.freeze(host.cell(plugin, name, first, true))
    end

    -- Raises the app's limits: `draw` and `load` in milliseconds, `memory`
    -- in megabytes.
    function ui.limits(limits)
      check(limits, "table", "ui.limits")
      host.limits(limits)
    end

    -- Colors of the app by name, `#rrggbb` or `#rrggbbaa`, for its light
    -- and its dark look: `ui.theme { dark = { accent = "#ff8800" } }`.
    function ui.theme(spec)
      check(spec, "table", "ui.theme")
      register(function()
        table.insert(themes, { plugin = plugin, light = spec.light, dark = spec.dark })
      end)
    end

    -- A page of the window that `app.open_view` shows.
    function ui.view(spec)
      check(spec, "table", "a view")
      check(spec.id, "string", "a view's id")
      check(spec.view, "function", `view {spec.id}`)
      ui.define(`view:{spec.id}`, function(_, ctx)
        return column {
          id = `view-{spec.id}`,
          grow = true,
          children = { spec.view(ctx) },
        }
      end)
      register(function()
        views[spec.id] = { plugin = plugin, title = spec.title or spec.id }
      end)
    end

    -- Whether there is something to show: not nil, false, "", 0 or an
    -- empty list.
    function ui.has(v): boolean
      if type(v) == "userdata" then
        return host.truthy(v)
      elseif type(v) == "table" then
        return next(v) ~= nil
      end
      return v ~= nil and v ~= false and v ~= "" and v ~= 0
    end

    ui.call = registry.call
    ui.tool_field = registry.tool
    ui.added = registry.added
    ui.json = registry.app.json
    -- The page shown instead of the session: its id and title.
    function ui.shown_view(): (string?, string?)
      local id = shown_view.get()
      local v = id and views[id]
      if v and not builtin_only then
        return id, v.title
      end
      return nil
    end
    -- The image `app.open_image` shows: the same value as long as it does,
    -- and another one each time an image opens.
    ui.shown_image = shown_image.get
    return ui
  end

  -- Loads `plugin` by calling `main(ui)`. Everything it registers applies,
  -- or nothing does and this gives the reason.
  function registry.load(plugin: string, main): string?
    pending = { plugin = plugin }
    local ok, err = pcall(main, api(plugin))
    local registered = pending
    pending = nil
    if ok then
      for _, apply in registered do
        if type(apply) == "function" then
          ok, err = pcall(apply)
          if not ok then
            break
          end
        end
      end
    end
    if ok then
      return nil
    end
    registry.remove(plugin)
    return tostring(err)
  end

  function registry.remove(plugin: string)
    for _, map in { components, tools, places, commands } do
      for key, list in map do
        for i = #list, 1, -1 do
          if list[i].plugin == plugin then
            table.remove(list, i)
          end
        end
        if #list == 0 then
          map[key] = nil
        end
      end
    end
    for _, list in { watches, timers, ended, themes } do
      for i = #list, 1, -1 do
        if list[i].plugin == plugin then
          table.remove(list, i)
        end
      end
    end
    for id, v in views do
      if v.plugin == plugin then
        views[id] = nil
      end
    end
    for i = #command_order, 1, -1 do
      if not commands[command_order[i]] then
        table.remove(command_order, i)
      end
    end
  end

  return registry
end
