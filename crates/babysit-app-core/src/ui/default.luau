-- The built-in UI: a plugin like any other, loaded first. Each component
-- is a function of its props and `ctx`; plugins replace them one by one.

local ui = require("babysit/ui")

-- Text ---------------------------------------------------------------

-- The first line of `s` that is not blank, at most `max` characters; `…`
-- when there is more.
local function one_line(s: string, max: number): string
  local first, rest = s:match("^%s*([^\r\n]*)(.*)$")
  -- From the end: a pattern that looks for it from each place on takes the
  -- square of the length.
  first = first:match("^.*%S") or ""
  local cut = #first > max and utf8.offset(first, max + 1)
  if cut and cut <= #first then
    return first:sub(1, cut - 1) .. "…"
  end
  return if rest:find("%S") then first .. "…" else first
end

ui.define("Duration", function(ms: number): string
  if ms < 1000 then
    return `{ms} ms`
  elseif ms < 59950 then
    return string.format("%.1f s", ms / 1000)
  end
  local s = (ms + 500) // 1000
  if s < 3600 then
    return string.format("%dm %02ds", s // 60, s % 60)
  end
  return string.format("%dh %02dm", s // 3600, s % 3600 // 60)
end)

-- An age in seconds (under a minute, whole minutes, hours or days).
ui.define("Ago", function(secs: number): string
  if secs < 60 then
    return "just now"
  elseif secs < 3600 then
    return `{secs // 60} min ago`
  elseif secs < 86400 then
    return `{secs // 3600} h ago`
  end
  return `{secs // 86400} d ago`
end)

-- The line after a text that was cut: `n` more lines.
ui.define("MoreLines", function(n: number): string
  return `… ({n} more lines)`
end)

-- The line of a tool's result that stands for an image, by its MIME type.
ui.define("ImageLine", function(mime: string): string
  return `[image {mime}]`
end)

-- What plugins put at a place (`ui.add`); nothing while that is nothing.
ui.define("Place", function(p, ctx)
  local added = ui.added(p.at, ctx, p.item)
  if #added == 0 then
    return nil
  end
  local props = {
    id = "place-" .. p.at:gsub("%.", "-"),
    gap = 8,
    padding_x = p.padding_x,
    children = added,
  }
  if p.column then
    return column(props)
  end
  props.align = "center"
  return row(props)
end)

local function place(at: string, ctx, props)
  props = props or {}
  props.at = at
  return ui.call("Place", props, ctx)
end

-- What a tool row says -------------------------------------------------

ui.define("ToolName", function(item, ctx): string
  local name = ui.tool_field(item.tool_name, "name", item, ctx)
  if name then
    return name
  end
  local server, tool = item.tool_name:match("^mcp__(.-)__(.+)$")
  if server and server ~= "" then
    return `{server} › {tool}`
  end
  return item.tool_name
end)

local SYMBOLS = {
  bash = "terminal",
  read = "file_text",
  edit = "file_pen",
  write = "file_plus",
  grep = "search",
  find = "search",
  ls = "folder",
}

ui.define("ToolSymbol", function(item, ctx): string
  return ui.tool_field(item.tool_name, "icon", item, ctx) or SYMBOLS[item.tool_name] or "tool"
end)

ui.define("ToolStatus", function(item, ctx): (string, string?)
  local status = item.status
  if status == "streaming" then
    return "preparing…", "accent"
  elseif status == "pending" then
    return "waiting…", "accent"
  elseif status == "running" then
    return "running…", "accent"
  elseif status == "interrupted" then
    return "interrupted", "orange"
  end
  local ms = item.duration_ms
  local took = ms and ui.call("Duration", ms, ctx)
  if status == "error" then
    return if took then `error · {took}` else "error", "red"
  end
  return took or "done", nil
end)

-- { argument, is it code, does it name a file }
local SUMMARY = {
  { "command", true, false },
  { "path", false, true },
  { "file_path", false, true },
  { "pattern", true, false },
  { "query", false, false },
  { "url", false, false },
}

-- The text, whether it is code, and the file it names. Nil: nothing in the
-- arguments says it, use the app's own summary.
ui.define("ToolSummary", function(item, ctx): (string?, boolean, string?)
  local summary, is_code, file = ui.tool_field(item.tool_name, "summary", item, ctx)
  if summary then
    return summary, is_code == true, file
  end
  if item.description ~= "" then
    return one_line(item.description, 120), false, nil
  end
  local args = item.args
  if type(args) == "userdata" then
    for _, k in SUMMARY do
      local v = args[k[1]]
      if type(v) == "string" then
        return one_line(v, 120), k[2], if k[3] then v else nil
      end
    end
  end
  return nil, true, nil
end)

local function result_text(item): string
  local r = item.result or item.partial
  local content = r and r.content
  if type(content) == "string" then
    return content
  elseif type(content) ~= "userdata" then
    return ""
  end
  local out = {}
  for _, b in content do
    if b.type == "text" then
      table.insert(out, b.text)
    end
  end
  return table.concat(out, "\n")
end

local PREVIEW_LINES = { bash = 5, write = 10, error = 10 }

-- What a collapsed call shows below its header: { text, above, below, file }.
ui.define("ToolPreview", function(item, ctx)
  if item.description ~= "" then
    return nil
  end
  local name, failed = item.tool_name, item.status == "error"
  local preview = ui.tool_field(name, "preview", item, ctx)
  if preview ~= nil then
    return preview or nil
  end
  local most = ui.tool_field(name, "preview_lines", item, ctx)
  local source, max, tail = "", 0, false
  if name == "bash" then
    source, max, tail = result_text(item), (most or PREVIEW_LINES.bash), true
  elseif failed then
    source, max = result_text(item), (most or PREVIEW_LINES.error)
  elseif name == "write" then
    source, max = (item.args and item.args.content) or "", (most or PREVIEW_LINES.write)
  else
    return nil
  end
  local shown, total = lines(source, max, tail)
  local hidden = math.max(0, total - max)
  for i, l in shown do
    local cut = #l > 400 and utf8.offset(l, 401)
    if cut and cut <= #l then
      shown[i] = l:sub(1, cut - 1) .. "…"
    end
  end
  local text = table.concat(shown, "\n")
  if hidden == 0 and not text:find("%S") then
    return nil
  end
  local above, below
  if hidden > 0 and tail then
    above = `... ({hidden} earlier lines)`
  elseif hidden > 0 and name == "write" and not failed then
    below = `... ({hidden} more lines, {total} total)`
  elseif hidden > 0 then
    below = `... ({hidden} more lines)`
  end
  return {
    text = text,
    above = above,
    below = below,
    file = if name == "write" and not failed then item.file else nil,
  }
end)

-- How it is drawn ------------------------------------------------------

ui.define("Code", function(props)
  return column { id = props.id, surface = "code", padding_x = 10, padding_y = 8, children = props.children }
end)

local function code(id: string, children, ctx)
  return ui.call("Code", { id = id, children = children }, ctx)
end

ui.define("ToolHeader", function(item, ctx)
  local summary, is_code, file = ui.call("ToolSummary", item, ctx)
  if not summary then
    summary, is_code, file = item.summary, true, nil
  end
  local status, tint = ui.call("ToolStatus", item, ctx)
  return row {
    id = "tool-head",
    gap = 8,
    align = "center",
    children = {
      row {
        id = "tool-name",
        align = "center",
        children = {
          if ctx.view.narrow
            then icon { id = "tool-name-icon", symbol = "tool", value = ui.call("ToolSymbol", item, ctx), style = "secondary", tint = "purple" }
            else text { id = "tool-name-text", text = ui.call("ToolName", item, ctx), style = "code", tint = "purple" },
        },
      },
      text {
        id = "tool-summary",
        text = summary,
        style = if is_code then "code" else "body",
        truncate = true,
        grow = true,
        file = if is_code then nil else file,
      },
      item.has_links and spans { id = "tool-links", value = item.links, separator = " · ", style = "caption" },
      place("tool.actions", ctx, { item = item }),
      text { id = "tool-status", text = status, style = "tertiary", tint = tint },
    },
  }
end)

-- `text`, whose last line says in plain words that `more` lines are left out
-- when some are, with that line in the words of `MoreLines`.
local function capped(text: string, more: number?, ctx): string
  if not more or more == 0 then
    return text
  end
  return (text:match("^.*\n") or "") .. ui.call("MoreLines", more, ctx)
end

-- `text` with its lines that stand for an image in the words of `ImageLine`.
local function with_image_lines(text: string, images, ctx): string
  if not images then
    return text
  end
  local shown = text:split("\n")
  for _, image in images do
    shown[image.line] = ui.call("ImageLine", image.mime_type, ctx)
  end
  return table.concat(shown, "\n")
end

ui.define("ToolBody", function(item, ctx)
  local body = ui.tool_field(item.tool_name, "body", item, ctx)
  if body then
    return body
  end
  local failed = item.status == "error"
  local out = {}
  if item.has_diff then
    table.insert(out, code("tool-diff", {
      text {
        id = "tool-diff-text",
        text = capped(item.diff_text, item.diff_more_lines, ctx),
        style = "diff",
        language = item.file,
      },
    }, ctx))
  else
    table.insert(out, code("tool-args", {
      text {
        id = "tool-args-text",
        text = capped(item.args_text, item.args_more_lines, ctx),
        style = "code_secondary",
        language = "args.json",
      },
    }, ctx))
  end
  local result = capped(with_image_lines(item.result_text, item.result_image_lines, ctx), item.result_more_lines, ctx)
  if result ~= "" then
    -- edit and write say what they did; every other result is output.
    if item.tool_name ~= "edit" and item.tool_name ~= "write" then
      table.insert(out, code("tool-result", {
        text {
          id = "tool-result-text",
          text = result,
          style = if failed then "code_error" else "code",
          language = if failed then nil else item.result_file,
        },
      }, ctx))
    else
      table.insert(out, text { id = "tool-result-text", text = result, style = if failed then "error" else "secondary" })
    end
  end
  return out
end)

ui.define("ToolRow", function(item, ctx)
  local row = ui.tool_field(item.tool_name, "row", item, ctx)
  if row then
    return row
  end
  local preview = ui.call("ToolPreview", item, ctx)
  local children = { ui.call("ToolHeader", item, ctx) }
  -- Always in the list, since `preview = 1` is this child, but without a
  -- preview it is not shown and takes no room.
  table.insert(children, column {
    id = "tool-preview-slot",
    visible = preview ~= nil,
    children = {
      preview and not ctx.view.narrow and code("tool-preview", {
        preview.above and text { id = "tool-preview-hint-above", text = preview.above, style = "code_tertiary" },
        text {
          id = "tool-preview-text",
          text = preview.text,
          style = if item.status == "error" then "code_error" else "code",
          language = preview.file,
        },
        preview.below and text { id = "tool-preview-hint", text = preview.below, style = "code_tertiary" },
      }, ctx),
    },
  })
  for _, c in ui.call("ToolBody", item, ctx) do
    table.insert(children, c)
  end
  return column {
    id = "tool",
    gap = 6,
    children = {
      collapsible {
        id = "tool-block",
        gap = 6,
        open = item.has_diff and not ctx.view.narrow,
        preview = 1,
        toggle = "tool-name",
        children = children,
      },
      item.has_images and column {
        id = "tool-images",
        padding_x = 16,
        children = { images { id = "tool-images-list", value = item.result.content } },
      },
    },
  }
end)

-- Messages -------------------------------------------------------------

local has = ui.has

ui.define("UserRow", function(item, ctx)
  return column {
    id = "user",
    surface = "accent_band",
    padding_x = 12,
    padding_y = 8,
    children = {
      markdown { id = "user-text", text = item.text, breaks = true },
      place("message.actions", ctx, { item = item }),
    },
  }
end)

ui.define("AssistantRow", function(item, ctx)
  if not item.has_content then
    return nil
  end
  return column {
    id = "assistant",
    gap = 6,
    children = {
      has(item.thinking)
        and text { id = "assistant-thinking", text = item.thinking, style = "secondary", italic = true },
      has(item.text) and markdown { id = "assistant-text", text = item.text, breaks = true },
      item.streaming and text { id = "assistant-streaming", text = "…", style = "code_tertiary" },
      has(item.error)
        and text { id = "assistant-error", text = `{item.stop_reason or ""}: {item.error}`, style = "code_error" },
      place("message.actions", ctx, { item = item }),
    },
  }
end)

local ROLE_SYMBOLS = {
  system = "info",
  bashExecution = "terminal",
  custom = "extension",
  compactionSummary = "summary",
  branchSummary = "summary",
}

-- A message of another role, or one only the model sees.
ui.define("MessageRow", function(item, ctx)
  local quiet = item.model_only
  local style = if quiet then "secondary" else "body"
  local said = item.text or ""
  return collapsible {
    id = "message",
    gap = 6,
    children = {
      row {
        id = "message-head",
        gap = 8,
        children = {
          if ctx.view.narrow
            then icon {
              id = "message-role-icon",
              symbol = "message",
              value = ROLE_SYMBOLS[item.role],
              style = "secondary",
              tint = if quiet then nil else "purple",
            }
            else text {
              id = "message-role",
              text = item.role or "",
              style = if quiet then "code_secondary" else "code",
              tint = if quiet then nil else "purple",
            },
          text { id = "message-preview", text = said, style = style, truncate = true, grow = true },
        },
      },
      text { id = "message-text", text = said, style = style },
    },
  }
end)

-- What a notice of the transcript says. `about` is missing for a text that the
-- app did not make (an extension's message, an error).
ui.define("NoticeText", function(item): string
  local about = item.about
  local kind = about and about.kind
  if kind == "exited" then
    return `session {about.state}{if about.exit_code then `, exit code {about.exit_code}` else ""}`
  elseif kind == "aborted" then
    return "aborted"
  elseif kind == "interrupted" then
    return "interrupted"
  elseif kind == "run_failed" then
    return `the run failed: {about.error}`
  elseif kind == "command_failed" then
    return `{about.command or "command"} failed: {about.error or "unknown error"}`
  elseif kind == "extension_title" then
    return `extension set the title: {about.title}`
  elseif kind == "extension_editor_text" then
    return `extension set the editor text: {about.text}`
  end
  return item.text
end)

ui.define("NoticeRow", function(item, ctx)
  local id, style, tint = nil, nil, nil
  if item.is_error then
    id, style = "notice-error", "error"
  elseif item.is_warning then
    id, style, tint = "notice-warning", "body", "orange"
  elseif item.is_info then
    id, style = "notice-info", "secondary"
  end
  return row {
    id = "notice",
    children = { id and text { id = id, text = ui.call("NoticeText", item, ctx), style = style, tint = tint, grow = true } },
  }
end)

-- Records and logs -----------------------------------------------------

-- A record nothing else shows, or several alike.
ui.define("RawRow", function(item)
  return collapsible {
    id = "raw",
    gap = 4,
    children = {
      row {
        id = "raw-head",
        gap = 8,
        children = {
          text { id = "raw-type", text = item.label or "", style = "code_secondary" },
          item.grouped and text { id = "raw-count", text = `× {item.count}`, style = "code_secondary" },
          text { id = "raw-preview", text = item.preview or "", style = "secondary", truncate = true, grow = true },
        },
      },
      if item.grouped
        then raw_json { id = "raw-json-all", value = item.records, max_lines = 80 }
        else raw_json { id = "raw-json", value = item.record, max_lines = 40 },
    },
  }
end)

ui.define("LogRow", function(item)
  return text { id = "log-line", text = item.text or "", style = "code" }
end)

ui.define("TextRow", function(item)
  return text { id = "text-line", text = item.text or "", style = "code_tertiary" }
end)

-- What the first row says while there is more before it.
ui.define("EarlierRow", function(item)
  return row {
    id = "earlier",
    justify = "center",
    padding_y = 4,
    children = {
      if item.loading
        then text { id = "earlier-loading", text = "Loading earlier messages…", style = "tertiary" }
        else text { id = "earlier-more", text = "Earlier messages load as you scroll up", style = "tertiary" },
    },
  }
end)

ui.define("LogEarlierRow", function(item)
  return row {
    id = "log-earlier",
    justify = "center",
    padding_y = 4,
    children = {
      item.loading and text { id = "log-earlier-loading", text = "Loading earlier output…", style = "tertiary" },
      item.more and text { id = "log-earlier-more", text = "Earlier output loads as you scroll up", style = "tertiary" },
      item.kept_all and text {
        id = "log-earlier-kept",
        text = "Earlier output not shown (the log keeps the last 8 MiB)",
        style = "tertiary",
      },
    },
  }
end)

-- Requests -------------------------------------------------------------

-- What answers a request: an option, a text, or yes and no.
ui.define("DialogAnswer", function(item, ctx)
  local off = not ctx.actions.answer_dialog.enabled
  local function answer(id, label, args, variant)
    return button {
      id = id,
      label = label,
      variant = variant,
      disabled = off,
      on_press = function(app)
        app.answer_dialog(args)
      end,
    }
  end
  local function send(app)
    app.answer_dialog { value = app.input("ext-text") }
  end

  local choices = {}
  if item.is_select then
    for i, choice in item.choices do
      table.insert(choices, answer(`ext-choice-{i}`, choice.value, { value = choice.value }))
    end
  end
  return column {
    id = "ext-pending",
    gap = 10,
    children = {
      item.is_select
        and row { id = "ext-choices", gap = 8, wrap = true, align = "center", children = choices },
      item.is_text and textarea {
        id = "ext-text",
        placeholder = "Your answer",
        value = item.prefill or "",
        max_rows = 12,
        disabled = off,
        on_submit = send,
      },
      not item.is_select and row {
        id = "ext-buttons",
        gap = 8,
        align = "center",
        children = {
          item.is_text
            and button { id = "ext-submit", label = "Submit", variant = "default", disabled = off, on_press = send },
          item.is_confirm and answer("ext-confirm", "Confirm", { confirmed = true }, "default"),
          item.is_confirm and answer("ext-deny", "Deny", { confirmed = false }),
        },
      },
      -- On its own line, away from the others.
      row {
        id = "ext-cancel-row",
        align = "center",
        children = { answer("ext-cancel", "Cancel", { cancelled = true }) },
      },
    },
  }
end)

-- A question of an extension, and how it was answered.
-- How a request ended.
ui.define("DialogEnd", function(item): string
  local ended = item.ended
  local kind = ended and ended.kind
  if kind == "cancelled" then
    return "cancelled"
  elseif kind == "confirmed" then
    return `confirmed: {ended.yes}`
  elseif kind == "answered" then
    return if ended.value then `answered: {ended.value}` else "answered"
  elseif kind == "closed" then
    return "closed"
  elseif kind == "timed_out" then
    return "timed out"
  end
  return item.response
end)

ui.define("DialogRow", function(item, ctx)
  local session = ctx.data.session
  local writable = session and session.writable
  return column {
    id = "ext",
    gap = 6,
    children = {
      row {
        id = "ext-head",
        gap = 6,
        align = "center",
        children = {
          item.pending and icon { id = "ext-attention", symbol = "warning", tint = "orange" },
          text { id = "ext-title", text = item.title or "", style = "title", grow = true },
        },
      },
      has(item.message) and text { id = "ext-message", text = item.message, style = "body" },
      has(item.input_placeholder)
        and text { id = "ext-placeholder", text = item.input_placeholder, style = "secondary" },
      if writable
        then column {
          id = "ext-answer",
          gap = 8,
          children = { item.pending and ui.call("DialogAnswer", item, ctx) },
        }
        else column {
          id = "ext-request",
          gap = 6,
          children = {
            has(item.options_text)
              and text { id = "ext-options", text = `Options: {item.options_text}`, style = "secondary" },
            has(item.prefill) and text { id = "ext-prefill", text = item.prefill, style = "code_secondary" },
            session and session.read_only and text {
              id = "ext-read-only",
              text = "The session's owner answers this request.",
              style = "tertiary",
            },
          },
        },
      has(item.response)
        and text { id = "ext-response", text = ui.call("DialogEnd", item, ctx), style = "tertiary" },
    },
  }
end)

-- Reading the data model -----------------------------------------------

-- What is at `...` under `v`; nil when a part of it is missing.
local function at(v, ...)
  for _, key in { ... } do
    if type(v) ~= "userdata" then
      return nil
    end
    v = v[key]
  end
  return v
end

-- Whether the app takes the action now.
local function can(ctx, action: string): boolean
  return at(ctx.actions, action, "enabled") == true
end

-- Whether the app refuses the action now.
local function off(ctx, action: string): boolean
  return at(ctx.actions, action, "enabled") == false
end

local function map(list, f)
  local out = {}
  if list then
    for i, v in list do
      table.insert(out, f(v, i))
    end
  end
  return out
end

-- The sheet of these that is open, `{ name, about }`: "rename", "rename_host",
-- "folder", "settings" or "plugin", and what it is about (the props of its component). The others are the app's: `ctx.data.app.sheets` and
-- `ctx.data.deck.confirm_stop`.
local open_sheet = ui.state("sheet", nil)

local function is_open(name: string): boolean
  local s = open_sheet.get()
  return s ~= nil and s.name == name
end

-- Folders ---------------------------------------------------------------

-- The user's folders of sessions, at the top of the list. `list` has them in
-- order; `taken` the sections and folders of earlier versions that were taken
-- over, by kind and id: one the user deleted since does not come back. They
-- are one value, so that they are written together.
type Folder = { id: string, name: string, sessions: { string }, closed: boolean? }
type Folders = { list: { Folder }, taken: { [string]: boolean } }

local folders = ui.saved("folders", { list = {}, taken = {} } :: Folders)

-- Asks for the name of a new folder, which takes the session with the key
-- `session`, or for the new name of folder `id`.
local function ask_folder(about: { id: string?, session: string? })
  open_sheet.set { name = "folder", about = about }
end

-- The id of a folder's group in the list.
local FOLDER = "folder:"

local function folder_at(list: { Folder }, id: string?): number?
  for i, f in list do
    if f.id == id then
      return i
    end
  end
  return nil
end

local function folder_of_group(group: string?): string?
  return if group and group:sub(1, #FOLDER) == FOLDER then group:sub(#FOLDER + 1) else nil
end

-- Changes a copy of the folders with `f`.
local function change_folders(f: ({ Folder }, { [string]: boolean }) -> ())
  local now = folders.get()
  local list = {}
  for i, folder in now.list do
    list[i] = table.clone(folder)
    list[i].sessions = table.clone(folder.sessions)
  end
  local taken = table.clone(now.taken)
  f(list, taken)
  folders.set { list = list, taken = taken }
end

-- Moves the session with `key` to folder `id`, or out of its folder (nil).
local function move_to_folder(key: string, id: string?)
  change_folders(function(list)
    local to = folder_at(list, id)
    if id and not to then
      return
    end
    for _, f in list do
      local i = table.find(f.sessions, key)
      if i then
        table.remove(f.sessions, i)
      end
    end
    if to then
      table.insert(list[to].sessions, key)
    end
  end)
end

local function create_folder(name: string, session: string?)
  local id
  change_folders(function(list)
    local n = os.time()
    while folder_at(list, `f{n}`) do
      n += 1
    end
    id = `f{n}`
    table.insert(list, { id = id, name = name, sessions = {} })
  end)
  if session then
    move_to_folder(session, id)
  end
end

-- Moves folder `id` to the place of folder `to`.
local function reorder_folder(id: string, to: string)
  change_folders(function(list)
    local from, at = folder_at(list, id), folder_at(list, to)
    if from and at then
      table.insert(list, at, table.remove(list, from) :: Folder)
    end
  end)
end

-- Takes over what earlier versions kept and was not yet: the sidebar sections
-- of the app, then the folders of the plugin `folders.luau`. What they kept
-- stays as it is. A session in two of them stays in the first. Gives what it
-- could not read.
local function take_over_folders(earlier): { string }
  local wrong = {}
  local now = folders.get()
  local all, by_mark, held, closed = {}, {}, {}, {}
  for _, f in now.list do
    for _, key in f.sessions do
      held[key] = true
    end
  end
  local state = if type(earlier.state) == "table" then earlier.state else {}
  for _, group in if type(state.collapsed_groups) == "table" then state.collapsed_groups else {} do
    closed[group] = true
  end
  local function add(kind: string, from, is_closed: (any) -> boolean)
    if from == nil then
      return
    elseif type(from) ~= "table" then
      table.insert(wrong, `the {kind}s are no list`)
      return
    end
    for i, f in from do
      if type(f) ~= "table" or type(f.id) ~= "string" or f.id == "" then
        table.insert(wrong, `{kind} {i} has no id`)
        continue
      end
      local mark = `{kind}:{f.id}`
      if now.taken[mark] then
        continue
      end
      -- The plugin's folders can be in two files.
      local one = by_mark[mark]
      if not one then
        one = {
          mark = mark,
          folder = {
            id = f.id,
            name = if type(f.name) == "string" and f.name ~= "" then f.name else f.id,
            sessions = {},
            closed = is_closed(f) or nil,
          },
        }
        by_mark[mark] = one
        table.insert(all, one)
      end
      local ok = f.sessions == nil or type(f.sessions) == "table"
      for _, ref in if ok then f.sessions or {} else {} do
        local key = if type(ref) == "table" and type(ref.host) == "string" and type(ref.id) == "string"
          then `{ref.host}/{ref.id}`
          else ref
        if type(key) ~= "string" or not key:find("^.+/[^/]+$") then
          ok = false
        elseif not held[key] then
          held[key] = true
          table.insert(one.folder.sessions, key)
        end
      end
      if not ok then
        table.insert(wrong, `{kind} {f.id} names sessions that cannot be read`)
      end
    end
  end
  add("section", state.sections, function(s)
    return s.collapsed == true
  end)
  add("folder", earlier.folders, function(f)
    return closed[FOLDER .. f.id] == true
  end)
  if #all > 0 then
    change_folders(function(list, taken)
      for _, one in all do
        -- Another one has the id: both stay.
        local id, n = one.folder.id, 2
        while folder_at(list, one.folder.id) do
          one.folder.id = `{id}-{n}`
          n += 1
        end
        taken[one.mark] = true
        table.insert(list, one.folder)
      end
    end)
  end
  return wrong
end

do
  local ok, wrong = pcall(take_over_folders, ui.saved("earlier", {}).get())
  local message = if ok then table.concat(wrong, "; ") else tostring(wrong)
  if message ~= "" then
    -- An error here would leave no UI: it is reported as the app runs.
    ui.watch(function()
      error(`taking over the folders of earlier versions: {message}`, 0)
    end, function() end)
  end
end

-- Groups of sessions at the top of the list, in order: `{ id, title,
-- collapsed, sessions, nested }`. `sessions` are keys ("host/id"); the list
-- shows them there whatever the filter shows, and with `nested` those they
-- started under them, if the filter shows those.
ui.define("SessionGroups", function()
  local out = {}
  for i, f in folders.get().list do
    out[i] = {
      id = FOLDER .. f.id,
      title = f.name,
      collapsed = f.closed == true,
      sessions = f.sessions,
      nested = true,
    }
  end
  return out
end)

-- What a host is called that has no label: `{ host, name }`.
ui.define("HostName", function(p): string
  return if p.host == "local" then "This Mac" else p.name or ""
end)

-- What a host is called: `{ host, label }`, its label (or its name).
ui.define("HostLabel", function(p, ctx): string
  if p.host == "local" then
    for _, h in ctx.data.host_items or {} do
      if h.host == "local" and has(h.custom_label) then
        return h.custom_label
      end
    end
    return ui.call("HostName", { host = p.host, name = p.label }, ctx)
  end
  return p.label or ""
end)

local function host_label(host: string?, label: string?, ctx): string
  return ui.call("HostLabel", { host = host, label = label }, ctx)
end

-- How the connection of the session is doing.
ui.define("ConnectionText", function(session): string
  local status = session.status
  if status == "connecting" then
    return "connecting…"
  elseif status == "loading" then
    return `loading history… {session.loading_percent or 0}%`
  elseif status == "live" then
    return "live"
  elseif status == "reconnecting" then
    return "reconnecting…"
  elseif status == "exited" then
    local code = if session.exit_code then `, exit code {session.exit_code}` else ""
    return `session {session.exit_state}{code}`
  elseif status == "error" then
    return `error: {session.error}`
  end
  return ""
end)

-- Whether a window `width` points wide has no room for the session list
-- beside the session: the list is then a page under it (`ctx.view.compact`).
ui.define("Compact", function(width: number): boolean
  return width < 700
end)

-- Whether a session column `width` points wide (at the default text size) is
-- narrow (`ctx.view.narrow`): shorter forms, and less open at first.
ui.define("Narrow", function(width: number): boolean
  return width < 600
end)

-- The title of the window (in Mission Control and the Window menu).
ui.define("WindowTitle", function(_, ctx): string
  local session = ctx.data.session
  return if at(session, "open") then `Babysit — {session.id} on {session.host}` else "Babysit"
end)

-- The session list -----------------------------------------------------

-- Dropping a session here moves it to folder `id` (nil: out of its folder).
local function takes_sessions(id: string?)
  return {
    accepts = "session",
    on_drop = function(_, dragged)
      move_to_folder(`{dragged.host}/{dragged.id}`, id)
    end,
  }
end

local function ask_new_folder()
  ask_folder {}
end

local NEW_FOLDER = { label = "New Folder…", on_press = ask_new_folder }

-- The heading of a part of the list: its chevron and name, `after` it, and
-- how many sessions it has.
ui.define("ListHeading", function(p)
  local id, item = p.id, p.item
  local children = {
    if item.collapsed
      then icon { id = `{id}-closed`, symbol = "chevron_right", style = "tertiary" }
      else icon { id = `{id}-open`, symbol = "chevron_down", style = "tertiary" },
    text { id = `{id}-label`, text = p.label or item.label, truncate = true },
  }
  for _, c in p.after or {} do
    table.insert(children, c)
  end
  table.insert(children, row { id = `{id}-gap`, grow = true })
  table.insert(children, text { id = `{id}-count`, text = `{item.count}`, style = "tertiary" })
  if p.trailing then
    table.insert(children, p.trailing)
  end
  return column {
    id = id,
    padding_y = 2,
    children = {
      not item.first and row { id = `{id}-space`, padding_y = 5 },
      pressable {
        id = `{id}-row`,
        style = "plain",
        action = p.action,
        on_press = p.on_press,
        padding_x = 4,
        gap = 6,
        drag = p.drag,
        drop = p.drop,
        context_menu = p.menu,
        children = children,
      },
      p.below,
    },
  }
end)

ui.define("HostRow", function(item, ctx)
  local label = host_label(item.host, item.label, ctx)
  local state = nil
  if item.connected then
    state = icon { id = "host-connected", symbol = "dot", style = "caption", tint = "green" }
  elseif item.connecting then
    state = icon { id = "host-connecting", symbol = "dot", style = "caption", tint = "orange", pulse = true }
  elseif item.offline then
    state = icon { id = "host-offline", symbol = "dot", style = "caption", tint = "red" }
  end
  local after = {}
  if state then
    table.insert(after, state)
  end
  if has(item.custom_label) then
    table.insert(after, text {
      id = "host-name",
      text = ui.call("HostName", { host = item.host, name = item.name }, ctx),
      style = "tertiary",
      truncate = true,
    })
  end
  return ui.call("ListHeading", {
    id = "host",
    item = item,
    label = label,
    action = "toggle_host",
    after = after,
    drop = { takes_sessions(nil) },
    menu = {
      { label = "Rename…", action = "begin_rename_host" },
      NEW_FOLDER,
      item.can_hide and { label = "Hide While Offline", action = "hide_host" },
      item.hidden and { label = "Show While Offline", action = "show_host" },
    },
    trailing = not ctx.view.touch and button {
      id = "host-new",
      icon = "plus",
      variant = "borderless",
      hover_only = true,
      tooltip = `New Session on {label}`,
      action = { name = "new_session", host = item.host },
    },
  }, ctx)
end)

-- The heading of a folder.
ui.define("FolderRow", function(item, ctx)
  local id = folder_of_group(item.group)
  local list = folders.get().list
  local i = folder_at(list, id)
  if not id or not i then
    return nil
  end
  local f = list[i]
  local function move(label: string, to: Folder?)
    return to and {
      label = label,
      on_press = function()
        reorder_folder(id, to.id)
      end,
    }
  end
  return ui.call("ListHeading", {
    id = "folder",
    item = item,
    on_press = function()
      change_folders(function(copy)
        local at = folder_at(copy, id)
        if at then
          copy[at].closed = not copy[at].closed or nil
        end
      end)
    end,
    drag = "folder",
    drop = {
      takes_sessions(id),
      {
        accepts = "folder",
        on_drop = function(_, dragged)
          local from = folder_of_group(dragged.group)
          if from then
            reorder_folder(from, id)
          end
        end,
      },
    },
    menu = {
      {
        label = "Rename…",
        on_press = function()
          ask_folder { id = id }
        end,
      },
      move("Move Up", list[i - 1]),
      move("Move Down", list[i + 1]),
      { separator = true },
      NEW_FOLDER,
      {
        label = "Delete Folder",
        on_press = function()
          change_folders(function(copy)
            local at = folder_at(copy, id)
            if at then
              table.remove(copy, at)
            end
          end)
        end,
      },
    },
    below = item.empty and not item.collapsed and pressable {
      id = "folder-empty",
      style = "plain",
      direction = "column",
      padding_x = 23,
      drop = { takes_sessions(id) },
      children = {
        text {
          id = "folder-empty-text",
          text = if #f.sessions > 0
            then `{#f.sessions} not in the list now`
            elseif ctx.view.touch then "Use Move to Folder in a session's menu"
            else "Drag sessions here",
          style = "tertiary",
        },
      },
    },
  }, ctx)
end)

-- The heading of a type of session, of a folder, or of a group a plugin made.
local KIND_GROUPS = { agents = "Agents", subagents = "Subagents", processes = "Processes" }

-- What a group of sessions is called: one of the app's (by type), or a
-- plugin's, which has a label.
ui.define("GroupLabel", function(item): string
  return KIND_GROUPS[item.group] or item.label
end)

ui.define("GroupRow", function(item, ctx)
  if folder_of_group(item.group) then
    return ui.call("FolderRow", item, ctx)
  end
  return ui.call("ListHeading", {
    id = "group",
    item = item,
    label = ui.call("GroupLabel", item, ctx),
    action = "toggle_group",
    drop = { takes_sessions(nil) },
    menu = { NEW_FOLDER },
  }, ctx)
end)

ui.define("SpaceRow", function()
  return row { id = "space", padding_y = 7 }
end)

local function kind_icon(prefix: string, item, style: string)
  if item.agent then
    return icon { id = `{prefix}-agent`, symbol = "agent", style = style }
  elseif item.subagent then
    return icon { id = `{prefix}-subagent`, symbol = "subagent", style = style }
  elseif item.process then
    return icon { id = `{prefix}-process`, symbol = "terminal", style = style }
  end
  return nil
end

-- The entries of a session's context menu.
ui.define("SessionMenu", function(item)
  local menu = { { label = "Rename…", action = "begin_rename" } }
  local key, now = `{item.host}/{item.id}`, folder_of_group(item.group)
  table.insert(menu, { header = "Move to Folder" })
  local own = false
  for _, f in folders.get().list do
    own = own or table.find(f.sessions, key) ~= nil
    table.insert(menu, {
      label = f.name,
      checked = f.id == now,
      on_press = function()
        move_to_folder(key, f.id)
      end,
    })
  end
  -- One that is there with the session that started it has none to leave.
  if own then
    table.insert(menu, {
      label = "None",
      on_press = function()
        move_to_folder(key, nil)
      end,
    })
  end
  table.insert(menu, {
    label = "New Folder…",
    on_press = function()
      ask_folder { session = key }
    end,
  })
  table.insert(menu, { separator = true })
  if has(item.info) then
    table.insert(menu, { label = "Copy Session Info", action = { name = "copy_text", text = item.info } })
  end
  if item.can_stop then
    table.insert(menu, { label = "Stop", action = "stop_session" })
  end
  return menu
end)

ui.define("SessionRow", function(item, ctx)
  return pressable {
    id = "session-row",
    action = "open_session",
    selected = item.selected == true,
    dimmed = not item.running,
    padding_x = 4,
    indent = 19,
    level = item.depth or 0,
    gap = 6,
    drag = "session",
    drop = { takes_sessions(folder_of_group(item.group)) },
    context_menu = ui.call("SessionMenu", item, ctx),
    children = {
      row { id = "session-icon", align = "center", children = { kind_icon("session", item, "secondary") } },
      text { id = "session-label", text = item.label or "", truncate = true, grow = true },
      item.mixed_hosts
        and text { id = "session-host", text = host_label(item.host, item.host_label, ctx), style = "tertiary", truncate = true },
      item.busy and icon { id = "session-busy", symbol = "busy", style = "secondary" },
      item.needs_attention and icon { id = "session-attention", symbol = "dot", tint = "orange" },
      item.failed and icon { id = "session-failed", symbol = "dot", tint = "red" },
    },
  }
end)

-- The sidebar ----------------------------------------------------------

ui.define("SidebarActions", function(_, ctx)
  if not ctx.view.touch then
    return row {
      id = "sidebar-titlebar",
      height = px(52), -- the window's buttons are in it
      padding_x = 10,
      align = "center",
      justify = "end",
      drag = true,
      children = {
        button { id = "sidebar-titlebar-folder", icon = "folder", variant = "borderless", tooltip = "New Folder", on_press = ask_new_folder },
        button { id = "sidebar-titlebar-add", icon = "plus", variant = "borderless", tooltip = "New Session (⌘N)", action = "begin_new_session" },
      },
    }
  end
  return column {
    id = "sidebar-touch-bar",
    padding_x = 8,
    children = {
      row {
        id = "sidebar-touch-actions",
        height = 44,
        align = "center",
        children = {
          button { id = "sidebar-settings", icon = "settings", variant = "tinted", tooltip = "Settings", action = "show_settings" },
          row { id = "sidebar-touch-spacer", grow = true },
          button { id = "sidebar-new-folder", icon = "folder", variant = "tinted", tooltip = "New Folder", on_press = ask_new_folder },
          button { id = "sidebar-add", icon = "plus", variant = "tinted", tooltip = "New Session", action = "begin_new_session" },
        },
      },
    },
  }
end)

ui.define("NoHosts", function(_, ctx)
  if has(ctx.data.hosts) then
    return nil
  end
  local function add(app)
    app.add_host { value = app.input("no-hosts-host") or "" }
  end
  return column {
    id = "no-hosts",
    padding = 18,
    gap = 10,
    children = {
      text {
        id = "no-hosts-text",
        text = "Add a babysit host on your tailnet to see its sessions, as ts://<name> or <name>, reached through the Tailscale app. The other hosts it knows are found through it.",
        style = "secondary",
      },
      row {
        id = "no-hosts-form",
        gap = 8,
        align = "center",
        children = {
          textarea { id = "no-hosts-host", placeholder = "ts://name", max_rows = 1, grow = true, disabled = off(ctx, "add_host"), on_submit = add },
          button { id = "no-hosts-add", label = "Add", variant = "default", disabled = off(ctx, "add_host"), on_press = add },
        },
      },
    },
  }
end)

-- What the list says about itself, over it.
ui.define("ListState", function(_, ctx)
  local deck = ctx.data.deck
  local stale = at(deck, "list_stale_secs")
  return column {
    id = "list-state",
    children = {
      stale and row {
        id = "list-stale",
        padding_x = 18,
        padding_y = 4,
        gap = 4,
        align = "center",
        children = {
          icon { id = "list-stale-dot", symbol = "dot", style = "caption", tint = "red" },
          text {
            id = "list-stale-text",
            text = `list updated {ui.call("Ago", stale, ctx)}`,
            style = "caption",
            truncate = true,
            grow = true,
          },
        },
      },
      not at(deck, "list_loaded") and row {
        id = "sidebar-loading",
        padding_x = 18,
        padding_y = 6,
        children = { text { id = "sidebar-loading-text", text = "Loading sessions…", style = "tertiary" } },
      },
      at(deck, "ended_loading") and row {
        id = "sidebar-ended-loading",
        padding_x = 18,
        padding_y = 6,
        children = { text { id = "sidebar-ended-loading-text", text = "Loading ended sessions…", style = "tertiary" } },
      },
    },
  }
end)

-- What the app says while it does `busy`, which the user asked for.
ui.define("BusyText", function(busy): string
  if busy.kind == "start" then
    return `starting {busy.agent} on {busy.host}…`
  elseif busy.kind == "stop" then
    return `stopping {busy.id} on {busy.host}…`
  end
  return `connecting to {busy.host}…`
end)

-- What the app is doing, under the list.
ui.define("ListBusy", function(_, ctx)
  local busy = at(ctx.data.deck, "busy_with")
  return busy and row {
    id = "sidebar-busy",
    padding_x = 18,
    padding_y = 4,
    children = { text { id = "sidebar-busy-text", text = ui.call("BusyText", busy, ctx), style = "tertiary", truncate = true } },
  }
end)

-- The entries of the filter's menu.
ui.define("FilterMenu", function(_, ctx)
  local filter = ctx.data.filter
  local function on(key: string): boolean
    return at(filter, key) == true
  end
  local function toggle(label: string, key: string, field: string, value: string?)
    return { label = label, checked = on(key), action = { name = "toggle_filter", field = field, value = value } }
  end
  local function choice(label: string, checked: boolean, action: string, value: string)
    return { label = label, checked = checked, action = { name = action, value = value } }
  end
  local menu = {
    { header = "Show" },
    toggle("Agents", "kind_agent", "kinds", "agent"),
    toggle("Subagents", "kind_subagent", "kinds", "subagent"),
    toggle("Processes", "kind_process", "kinds", "process"),
    { separator = true },
    toggle("Running Only", "running_only", "running_only"),
    { separator = true },
    { header = "Hosts" },
    toggle("Online Only", "online_only", "online_only"),
    toggle("Active Only", "active_only", "active_only"),
    { separator = true },
    { label = "All Hosts", checked = on("all_hosts"), action = { name = "set_filter", field = "hosts", value = "all" } },
  }
  for _, h in at(filter, "host_items") or {} do
    table.insert(menu, {
      label = host_label(h.host, h.label, ctx),
      checked = h.checked,
      action = { name = "toggle_filter", field = "hosts", value = h.host },
    })
  end
  for _, entry in {
    { separator = true },
    { header = "Group By" },
    choice("Host", ctx.data.group_by_host == true, "set_group_by", "host"),
    choice("Type", ctx.data.group_by_kind == true, "set_group_by", "kind"),
    choice("Parent", ctx.data.group_by_parent == true, "set_group_by", "parent"),
    { separator = true },
    { header = "Sort By" },
    choice("Recent", not ctx.data.sort_by_label, "set_sort_by", "recent"),
    choice("Label", ctx.data.sort_by_label == true, "set_sort_by", "label"),
    { separator = true },
    { label = "Reset Filter", action = "reset_filter" },
  } do
    table.insert(menu, entry)
  end
  return menu
end)

ui.define("FilterBar", function(_, ctx)
  return row {
    id = "sidebar-bottom",
    height = 40,
    padding_x = 10,
    gap = 4,
    align = "center",
    children = {
      textarea {
        id = "filter-query",
        variant = "search",
        placeholder = "Filter",
        shortcut = "cmd-f",
        max_rows = 1,
        grow = true,
        value = at(ctx.data.filter, "query") or "",
        on_change = function(app, typed)
          app.set_filter { field = "query", value = typed or "" }
        end,
      },
      menu_button {
        id = "filter-menu",
        icon = "filter",
        tooltip = "Filter Options",
        upward = true,
        active = not at(ctx.data.filter, "is_default"),
        items = ui.call("FilterMenu", nil, ctx),
      },
    },
  }
end)

ui.define("SessionList", function(_, ctx)
  return ctx.data.sessions and virtual_list { id = "sessions", items = ctx.data.sessions, follow_tail = false, padding = 10 }
end)

ui.define("Sidebar", function(_, ctx)
  return column {
    id = "sidebar",
    drawer = true,
    width = 260,
    resizable = { min = 200, leave = 400 },
    fill = ctx.view.compact == true,
    visible = not ctx.view.hide_list,
    surface = "sidebar",
    separator = { "right" },
    children = {
      component("SidebarActions"),
      place("sidebar.top", ctx, { column = true, padding_x = 8 }),
      component("NoHosts"),
      component("ListState"),
      component("SessionList"),
      component("ListBusy"),
      component("FilterBar"),
      place("sidebar.bottom", ctx, { column = true, padding_x = 8 }),
    },
  }
end)

-- The session's header --------------------------------------------------

-- How the connection to the open session is.
local function link_icon(prefix: string, session)
  if session.link_live then
    return icon { id = `{prefix}-link-live`, symbol = "dot", style = "caption", tint = "green" }
  elseif session.link_waiting then
    return icon { id = `{prefix}-link-waiting`, symbol = "dot", style = "caption", tint = "orange", pulse = true }
  elseif session.link_failed then
    return icon { id = `{prefix}-link-failed`, symbol = "dot", style = "caption", tint = "red" }
  elseif session.link_ended then
    return icon { id = `{prefix}-link-ended`, symbol = "dot", style = "tertiary" }
  end
  return nil
end

-- The buttons that choose what a process shows.
ui.define("ViewSwitch", function(p, ctx)
  local session = ctx.data.session
  local function choose(name: string, label: string, on: boolean)
    return button {
      id = `{p.id}-{name}-{if on then "on" else "off"}`,
      label = label,
      variant = if on then "bordered" else "borderless",
      action = { name = "set_view", value = name },
    }
  end
  return row {
    id = p.row,
    gap = 2,
    padding_y = p.padding_y,
    justify = p.justify,
    separator = p.separator,
    children = {
      choose("log", "Log", session.view_log == true),
      choose("screen", "Screen", session.view_screen == true),
    },
  }
end)

-- The plugins' commands, where there is no menu bar.
ui.define("CommandMenu", function(_, ctx)
  local items = {}
  for _, c in ui.commands(ctx) do
    if not c.builtin and c.enabled then
      table.insert(items, { label = c.title, checked = c.checked, action = c.run, group = c.menu })
    end
  end
  return #items > 0 and menu_button { id = "commands", icon = "ellipsis", tooltip = "Commands", items = items } or nil
end)

-- On a touch screen: a navigation bar.
ui.define("NavBar", function(_, ctx)
  local session = ctx.data.session
  local open = at(session, "open") == true
  local compact = ctx.view.compact
  return column {
    id = "nav",
    children = {
      row {
        id = "nav-bar",
        height = 44,
        padding_x = 4,
        align = "center",
        separator = { "bottom" },
        children = {
          row {
            id = "nav-leading",
            grow = true,
            min_width = 48,
            align = "center",
            children = {
              button {
                id = if compact then "nav-go-back-compact" else "nav-go-back",
                icon = "chevron_left",
                variant = "tinted",
                tooltip = "Back",
                action = "go_back",
                disabled = if compact then not open else not can(ctx, "go_back"),
              },
            },
          },
          open and column {
            id = "nav-titles",
            min_width = 0,
            children = {
              row {
                id = "nav-title-row",
                gap = 4,
                align = "center",
                justify = "center",
                children = { text { id = "nav-title", text = session.label or "", style = "title", truncate = true } },
              },
              row {
                id = "nav-subtitle-row",
                gap = 4,
                align = "center",
                justify = "center",
                children = {
                  link_icon("nav", session),
                  text { id = "nav-subtitle", text = host_label(session.host, session.host_label, ctx), style = "caption", truncate = true },
                },
              },
            },
          },
          row {
            id = "nav-trailing",
            grow = true,
            min_width = 48,
            align = "center",
            justify = "end",
            children = {
              has(at(ctx.view.ui, "errors")) and ui.call("UiErrors", ctx.view.ui.errors, ctx),
              place("session.header", ctx),
              component("CommandMenu"),
            },
          },
        },
      },
      at(session, "is_process") and ui.call("ViewSwitch", {
        id = "touch-view",
        row = "touch-views-process",
        padding_y = 6,
        justify = "center",
        separator = { "bottom" },
      }, ctx),
    },
  }
end)

ui.define("Header", function(_, ctx)
  if ctx.view.touch then
    return ui.call("NavBar", nil, ctx)
  end
  local session = ctx.data.session
  return row {
    id = "header",
    height = px(52), -- as the sidebar's title bar
    padding_x = 16,
    gap = 8,
    align = "center",
    separator = { "bottom" },
    drag = true,
    children = {
      row {
        id = "history",
        gap = 2,
        align = "center",
        children = {
          -- Room for the window's buttons, which the list has above it.
          ctx.view.compact and row { id = "window-buttons", width = px(64) },
          ctx.view.compact
            and button { id = "show-list", icon = "sidebar", variant = "borderless", tooltip = "Sessions", action = "show_list" },
          button {
            id = "go-back",
            icon = "chevron_left",
            variant = "borderless",
            tooltip = "Back (⌘[ or ⌘←)",
            action = "go_back",
            disabled = not can(ctx, "go_back"),
          },
          button {
            id = "go-forward",
            icon = "chevron_right",
            variant = "borderless",
            tooltip = "Forward (⌘] or ⌘→)",
            action = "go_forward",
            disabled = not can(ctx, "go_forward"),
          },
        },
      },
      at(session, "open") and column {
        id = "header-titles",
        grow = true,
        children = {
          row {
            id = "header-title-row",
            gap = 4,
            align = "center",
            children = { text { id = "header-title", text = session.label or "", style = "title", truncate = true } },
          },
          row {
            id = "header-subtitle-row",
            gap = 4,
            align = "center",
            children = {
              link_icon("header", session),
              text { id = "header-subtitle", text = host_label(session.host, session.host_label, ctx), style = "caption", truncate = true },
            },
          },
        },
      },
      place("session.header", ctx),
      at(session, "is_process") and ui.call("ViewSwitch", { id = "view", row = "views" }, ctx),
      has(at(ctx.view.ui, "errors")) and ui.call("UiErrors", ctx.view.ui.errors, ctx),
    },
  }
end)

-- What is wrong with the UI, in a menu; an entry copies its error.
ui.define("UiErrors", function(errors, ctx)
  local items, own = {}, true
  for i, e in errors do
    own = own and e.plugin:sub(1, 8) == "babysit/"
    local what = if e.what then `{e.plugin}, {e.what}` else e.plugin
    items[i] = {
      label = `{what}: {one_line(e.message, 80)}`,
      action = { name = "copy_text", text = `{what}: {e.message}` },
    }
  end
  table.insert(items, 1, { header = "Choose an Error to Copy It" })
  return menu_button {
    id = "header-ui-error",
    -- A narrow header has no room for words.
    icon = if ctx.view.narrow then "warning" else nil,
    text = if ctx.view.narrow then nil elseif own then "Babysit's UI has errors" else "A plugin has errors",
    style = "error",
    items = items,
  }
end)

-- What the session shows -----------------------------------------------

ui.define("Transcript", function(_, ctx)
  local items = at(ctx.data.current, "items")
  return items and column {
    id = "transcript-area",
    grow = true,
    visible = at(ctx.data.session, "show_transcript") == true,
    children = {
      virtual_list {
        id = "transcript",
        items = items,
        gap = 12,
        padding = 16,
        follow_tail = true,
        on_reach_start = "load_earlier",
      },
    },
  }
end)

-- Drawn over each list that follows its end: `p.list` is the list's id, and
-- `p.at_end` whether it is there now.
ui.define("JumpToEnd", function(p)
  return not p.at_end and row {
    id = "jump",
    overlay = true,
    padding = 16,
    align = "end",
    justify = "end",
    children = {
      button {
        id = "jump-to-end",
        icon = "arrow_down",
        variant = "floating",
        action = { name = "scroll_to_end", list = p.list },
      },
    },
  }
end)

-- The context menu of what can be saved: `p.file`, the path of a file on the
-- session's host, or `p.image`.
ui.define("DownloadMenu", function(p)
  return { { label = "Download", action = { name = "download", file = p.file, image = p.image } } }
end)

ui.define("ProcessCommand", function(_, ctx)
  local session = ctx.data.session
  local command = at(session, "is_process") and session.command
  return has(command) and column {
    id = "process-command",
    separator = { "bottom" },
    padding_x = 16,
    padding_y = 8,
    gap = 2,
    children = {
      text { id = "process-command-text", text = command, style = "code" },
      has(session.cwd) and text { id = "process-command-cwd", text = session.cwd, style = "caption", truncate = true },
    },
  }
end)

-- With `always`, also while another view of the process is chosen.
ui.define("LogView", function(props, ctx)
  local log = at(ctx.data.log, "lines")
  return log and column {
    id = "log-area",
    grow = true,
    mono = true,
    visible = at(props, "always") == true or at(ctx.data.session, "view_log") == true,
    children = {
      virtual_list { id = "log", items = log, padding = 16, follow_tail = true, on_reach_start = "load_earlier" },
    },
  }
end)

ui.define("ScreenView", function(_, ctx)
  local screen = ctx.data.screen
  if not at(ctx.data.session, "view_screen") then
    return nil
  end
  local loaded, failed = at(screen, "loaded"), at(screen, "error")
  return scroll {
    id = "screen",
    grow = true,
    padding = 16,
    gap = 8,
    children = {
      not loaded and text { id = "screen-waiting", text = "Waiting for the first screenshot…", style = "tertiary" },
      has(failed) and text { id = "screen-error", text = failed, style = "error" },
      text { id = "screen-text", text = at(screen, "text") or "", style = "code" },
      loaded and text { id = "screen-size", text = `{screen.cols} × {screen.rows}`, style = "tertiary" },
    },
  }
end)

-- The composer ----------------------------------------------------------

-- The running sessions by kind: `4 agents, 1 process running`.
ui.define("ChildCount", function(list): string
  local agents, processes = 0, 0
  for _, c in list do
    if c.process then
      processes += 1
    else
      agents += 1
    end
  end
  local parts = {}
  if agents > 0 then
    table.insert(parts, if agents == 1 then "1 agent" else `{agents} agents`)
  end
  if processes > 0 then
    table.insert(parts, if processes == 1 then "1 process" else `{processes} processes`)
  end
  return table.concat(parts, ", ") .. " running"
end)

-- The running sessions the open one started.
ui.define("ChildSessions", function(_, ctx)
  local list = ctx.data.children
  if not has(list) then
    return nil
  end
  local children = { text { id = "children-head", text = ui.call("ChildCount", list, ctx), style = "caption" } }
  for i, c in list do
    table.insert(children, component("ChildSession", { child = c }, `child-{i - 1}`))
  end
  return collapsible { id = "children", gap = 2, open = not ctx.view.narrow, remember = true, children = children }
end)

ui.define("ChildSession", function(p, ctx)
  local c = p.child
  return row {
    id = "child-row",
    align = "center",
    padding_x = 4,
    gap = 6,
    children = {
      kind_icon("child", c, "secondary"),
      text { id = "child-label", text = c.label or "", style = "body", truncate = true, grow = true },
      text {
        id = "child-id",
        text = c.short_id or "",
        style = "caption",
        action = { name = "open_session", host = c.host, session = c.id },
      },
      has(c.host_label) and text { id = "child-host", text = host_label(c.host, c.host_label, ctx), style = "tertiary" },
      text { id = "child-duration", text = c.duration or "", style = "tertiary" },
    },
  }
end)

-- The messages the agent has not taken yet.
-- A message that waits for the agent: `{ kind, text }`.
ui.define("QueuedMessage", function(p): string
  return if p.kind == "steering" then `Steering: {p.text}` else `Follow-up: {p.text}`
end)

ui.define("Queue", function(_, ctx)
  local queue = at(ctx.data.current, "pi", "queue")
  if not at(queue, "pending") then
    return nil
  end
  local lines = {}
  for _, kind in { "steering", "follow_up" } do
    if #queue[kind] > 0 then
      for _, line in queue[kind .. "_text"]:split("\n") do
        table.insert(lines, ui.call("QueuedMessage", { kind = kind, text = line }, ctx))
      end
    end
  end
  return column {
    id = "pi-queue",
    gap = 2,
    children = {
      text { id = "queue-text", text = table.concat(lines, "\n"), style = "caption" },
      not ctx.view.touch
        and at(ctx.data.session, "writable")
        and text { id = "queue-hint", text = "↳ ⌥↑ to edit all queued messages", style = "caption" },
    },
  }
end)

-- The text of an extension's widgets, `above` or `below` the composer.
ui.define("ExtensionWidgets", function(p, ctx)
  local said = at(ctx.data.current, "pi", "extension", `widgets_{p.place}_text`)
  return has(said) and text { id = `pi-widgets-{p.place}`, text = said, style = "code_tertiary" }
end)

-- The messages on their way to the session.
ui.define("Outbox", function(_, ctx)
  local list = at(ctx.data.session, "outbox")
  if not has(list) then
    return nil
  end
  local children = {}
  for i, entry in list do
    table.insert(children, component("OutboxEntry", { entry = entry }, `outbox-entry-{i - 1}`))
  end
  return column { id = "outbox", gap = 6, children = children }
end)

-- How a message on its way to the session is doing.
ui.define("OutboxText", function(entry): string
  local detail = entry.detail
  if entry.state == "queued" then
    if detail == "needs_open" then
      return "waiting for the session to be opened (its babysit has no keyed send)"
    elseif detail == "needs_connection" then
      return "waiting for the connection"
    elseif detail == "again" then
      return `waiting to send again ({entry.error})`
    elseif detail == "retrying" then
      return `waiting to send (last try: {entry.error})`
    end
    return "waiting to send"
  elseif entry.state == "sending" then
    return if detail == "cancelling" then "sending… (cancel requested)" else "sending…"
  elseif entry.state == "sent" then
    return if detail == "not_cancelled" then "sent: it could not be cancelled" else "sent"
  end
  return entry.error or entry.state_text or ""
end)

ui.define("OutboxEntry", function(p, ctx)
  local entry = p.entry
  return row {
    id = "outbox-row",
    gap = 8,
    align = "center",
    children = {
      column {
        id = "outbox-texts",
        gap = 2,
        grow = true,
        children = {
          text { id = "outbox-text", text = entry.text or "", style = "secondary", truncate = true },
          if entry.failed
            then text { id = "outbox-error", text = ui.call("OutboxText", entry, ctx), style = "error" }
            else text { id = "outbox-state", text = ui.call("OutboxText", entry, ctx), style = "caption", truncate = true },
        },
      },
      entry.can_cancel
        and button { id = "outbox-cancel", label = "Cancel", action = { name = "cancel_outbox", key = entry.key } },
    },
  }
end)

-- Why the open session takes no messages.
ui.define("ReadOnlyNote", function(_, ctx)
  local session = ctx.data.session
  local id, why = "session-ended", "This session has ended."
  if session.read_only then
    if at(ctx.data.current, "claude") then
      id = "claude-read-only"
      why = "Read-only: the app writes only to Claude sessions babysit runs directly with stream-json input."
    elseif session.is_process then
      id, why = "read-only-process", "Read-only: the app did not start this process."
    else
      id = "pi-read-only"
      why = "Read-only: the app writes only to pi sessions babysit runs directly (pi --mode rpc)."
    end
  end
  return row {
    id = "read-only-note",
    overlay = true,
    align = "center",
    justify = "center",
    children = { text { id = id, text = why, style = "tertiary" } },
  }
end)

-- Where files attached to the text field `p.input` come from. Nil: no menu,
-- the file picker opens at once.
ui.define("AttachMenu", function(p, ctx)
  return ctx.view.touch
    and {
      { label = "Photo Library", action = { name = "attach_files", value = p.input, from = "photos" } },
      { label = "Files", action = { name = "attach_files", value = p.input, from = "files" } },
    }
end)

-- The buttons at the text field on a touch screen.
ui.define("ComposerButtons", function(_, ctx)
  return row {
    id = "touch-composer-button",
    gap = 8,
    children = {
      at(ctx.data.current, "streaming")
        and can(ctx, "abort")
        and button { id = "touch-stop", icon = "stop", variant = "round", tooltip = "Stop", action = "abort" },
      has(ctx.input.input) and button {
        id = "touch-send",
        icon = "arrow_up",
        variant = "round",
        tooltip = "Send",
        action = { name = "send_prompt", input = "input" },
        disabled = not can(ctx, "send_prompt"),
      },
    },
  }
end)

ui.define("ComposerField", function(_, ctx)
  local touch = ctx.view.touch
  local off = not can(ctx, "send_prompt")
  return row {
    id = "composer",
    gap = 8,
    align = "end",
    hidden = not at(ctx.data.session, "writable"),
    children = {
      touch and button {
        id = "touch-attach",
        icon = "paperclip",
        variant = "tinted",
        tooltip = "Attach Files",
        action = { name = "attach_files", value = "input" },
        disabled = off,
      },
      textarea {
        id = "input",
        placeholder = "Message the agent",
        submit = "send_prompt",
        max_rows = 8,
        grow = true,
        autofocus = true,
        disabled = off,
        keys = {
          { key = "escape", action = "abort", when = at(ctx.data.current, "streaming") == true },
          { key = "alt-up", action = "dequeue" },
        },
      },
      place("composer.buttons", ctx),
      touch and component("ComposerButtons"),
    },
  }
end)

ui.define("Composer", function(_, ctx)
  local session = ctx.data.session
  return column {
    id = "composer-area",
    separator = { "top" },
    padding = 12,
    gap = 8,
    visible = at(session, "open") == true,
    children = {
      place("composer.above", ctx, { column = true }),
      component("ChildSessions"),
      component("Queue"),
      ui.call("ExtensionWidgets", { place = "above" }, ctx),
      component("Outbox"),
      -- The field keeps its room and its draft while a note covers it.
      column {
        id = "composer-slot",
        children = {
          component("ComposerField"),
          session and not session.writable and component("ReadOnlyNote"),
        },
      },
      ui.call("ExtensionWidgets", { place = "below" }, ctx),
      not at(session, "is_process") and component("StatusLine"),
    },
  }
end)

-- The status line --------------------------------------------------------

local function thinking_entries(settings)
  return map(at(settings, "thinking_levels"), function(l)
    return { label = l.label, checked = l.checked, action = { name = "set_thinking", value = l.value } }
  end)
end

local function model_entries(settings)
  return map(at(settings, "models"), function(m)
    return { label = m.label, group = m.group, checked = m.checked, action = { name = "set_model", value = m.value } }
  end)
end

-- A thinking level.
ui.define("ThinkingText", function(level: string): string
  return if level == "off" then "thinking off" else level
end)

-- The model and its thinking level: `ctx.data.current.stats`.
ui.define("ModelText", function(stats, ctx): string
  local model = stats.model or "no-model"
  return if stats.thinking then `{model} • {ui.call("ThinkingText", stats.thinking, ctx)}` else model
end)

-- How much of the context is used: `ctx.data.current.stats`.
ui.define("ContextText", function(stats): string
  if not has(stats.context_text) or stats.context_window then
    return stats.context_text or ""
  end
  local tokens = if stats.context_tokens then stats.context_tokens_text else "?"
  return `{tokens} context{if stats.auto_compact then " (auto)" else ""}`
end)

local function model_text(stats, ctx): string
  return if at(stats, "available") then ui.call("ModelText", stats, ctx) else ""
end

-- The model and the thinking level, as menus where they can be changed.
ui.define("ModelStatus", function(_, ctx)
  local current = ctx.data.current
  if not can(ctx, "set_model") then
    local stats = at(current, "stats")
    return at(stats, "available")
      and text { id = "status-model", text = model_text(stats, ctx), style = "numeric", truncate = true }
  end
  local settings = at(current, "model_settings")
  local thinking = at(settings, "thinking")
  local label = if thinking then ui.call("ThinkingText", thinking.value, ctx) else ""
  return row {
    id = "status-model-settings",
    align = "center",
    children = {
      menu_button {
        id = "status-model-menu",
        text = at(settings, "model", "qualified_id") or "",
        style = "numeric",
        tooltip = "Model",
        upward = true,
        searchable = true,
        items = model_entries(settings),
      },
      thinking and text { id = "status-thinking-separator", text = "•", style = "tertiary" },
      if can(ctx, "set_thinking")
        then menu_button {
          id = "status-thinking-menu",
          text = label,
          style = "numeric",
          tooltip = "Thinking Level",
          upward = true,
          items = thinking_entries(settings),
        }
        else thinking and text { id = "status-thinking", text = label, style = "numeric" },
    },
  }
end)

-- In a narrow session column: both in one menu.
ui.define("NarrowModelStatus", function(_, ctx)
  local current = ctx.data.current
  local stats = at(current, "stats")
  local said = model_text(stats, ctx)
  if not can(ctx, "set_model") then
    return at(stats, "available")
      and text { id = "status-narrow-model", text = said, style = "numeric", truncate = true }
  end
  local settings = at(current, "model_settings")
  local menu = {}
  if can(ctx, "set_thinking") then
    table.insert(menu, { header = "Thinking" })
    for _, entry in thinking_entries(settings) do
      table.insert(menu, entry)
    end
    table.insert(menu, { separator = true })
  end
  for _, entry in model_entries(settings) do
    table.insert(menu, entry)
  end
  return menu_button { id = "status-narrow-model-menu", text = said, style = "numeric", upward = true, items = menu }
end)

-- In a narrow session column: how full the context is, and what the session
-- cost.
ui.define("ContextStatus", function(_, ctx)
  local stats = at(ctx.data.current, "stats")
  local percent, cost = at(stats, "context_percent_text"), at(stats, "cost_text")
  local id, tint = "status-narrow-percent", nil
  if at(stats, "context_error") then
    id, tint = "status-narrow-percent-error", "red"
  elseif at(stats, "context_warning") then
    id, tint = "status-narrow-percent-warning", "orange"
  end
  return row {
    id = "status-narrow-stats",
    gap = 6,
    align = "center",
    children = {
      if has(percent)
        then row {
          id = "status-narrow-context",
          gap = 4,
          align = "center",
          children = {
            text { id = id, text = percent, style = "numeric", tint = tint },
            text { id = "status-narrow-context-label", text = "context", style = "tertiary" },
          },
        }
        else text {
          id = "status-narrow-context-tokens",
          text = if stats then ui.call("ContextText", stats, ctx) else "",
          style = "numeric",
        },
      has(cost) and text { id = "status-narrow-cost", text = cost, style = "numeric" },
    },
  }
end)

-- The cost and the context, then what extensions say: the footer's spans,
-- with the context in the words of `ContextText`.
local function footer_spans(ctx)
  local current = ctx.data.current
  local spans, stats = at(current, "footer", "spans"), at(current, "stats")
  local plain = at(stats, "context_text")
  local said = if has(plain) then ui.call("ContextText", stats, ctx) else plain
  if said == plain then
    return spans or {}
  end
  local out = {}
  for i, s in spans do
    out[i] = s
    if s.text == plain then
      out[i] = { text = said, tint = s.tint, quiet = s.quiet }
      plain = nil
    end
  end
  return out
end

-- What extensions say: the footer's spans after the cost and the context,
-- which `ContextStatus` shows.
local function extension_spans(ctx)
  local current = ctx.data.current
  local stats = at(current, "stats")
  local own = { [at(stats, "cost_text") or ""] = true, [at(stats, "context_text") or ""] = true }
  local out = {}
  for _, s in at(current, "footer", "spans") or {} do
    local said = string.match(s.text, "^%s*(.-)%s*$")
    if #out > 0 or not (own[said] or said == "·") then
      table.insert(out, s)
    end
  end
  return out
end

ui.define("StatusLine", function(_, ctx)
  local narrow = ctx.view.narrow
  local children
  if narrow then
    local said = extension_spans(ctx)
    children = {
      component("ContextStatus"),
      if #said > 0
        then spans { id = "status-narrow-spans", value = said, style = "numeric", grow = true }
        else row { id = "status-narrow-gap", grow = true },
      component("NarrowModelStatus"),
    }
  else
    children = {
      spans { id = "status-spans", value = footer_spans(ctx), style = "numeric", grow = true },
      component("ModelStatus"),
    }
  end
  table.insert(children, 1, place("status.left", ctx) or false)
  table.insert(children, place("status.right", ctx) or false)
  return row {
    id = "status-line",
    gap = if narrow then 6 else 12,
    align = "center",
    children = children,
  }
end)

-- The session's column ----------------------------------------------------

ui.define("Main", function(_, ctx)
  local session = ctx.data.session
  return column {
    id = "main",
    measured = true,
    grow = true,
    surface = "content",
    drop_files = "input",
    children = {
      component("Header"),
      not at(session, "open") and column {
        id = "empty",
        grow = true,
        align = "center",
        justify = "center",
        children = { text { id = "empty-title", text = "No Session Selected", style = "secondary" } },
      },
      at(session, "loading") and column {
        id = "loading",
        grow = true,
        align = "center",
        justify = "center",
        children = { text { id = "loading-text", text = ui.call("ConnectionText", session, ctx), style = "tertiary" } },
      },
      component("Transcript"),
      component("ProcessCommand"),
      component("LogView"),
      component("ScreenView"),
      component("Composer"),
    },
  }
end)

-- Toasts --------------------------------------------------------------------

-- `bytes` in decimal units, as the Finder shows sizes.
local function size(bytes: number): string
  if bytes < 1000 then
    return `{bytes} bytes`
  elseif bytes < 999500 then
    -- Up to what still rounds below 1000 KB (and 1000.0 MB).
    return string.format("%.0f KB", bytes / 1e3)
  elseif bytes < 999950000 then
    return string.format("%.1f MB", bytes / 1e6)
  end
  return string.format("%.2f GB", bytes / 1e9)
end

-- What an agent did, by its action.
local AGENT_DID = {
  open_session = function(n, session)
    return `opened {session}`
  end,
  open_adjacent_session = function(n, session)
    return `opened the {n.direction} session ({session})`
  end,
  go_back = function(n, session)
    return `went back to {session}`
  end,
  go_forward = function(n, session)
    return `went forward to {session}`
  end,
  begin_new_session = function(n)
    return if n.host then `opened New Session on {n.host}` else "opened New Session"
  end,
  begin_rename = function(n, session)
    return `opened Rename for {session}`
  end,
  begin_rename_host = function(n)
    return `opened Rename for host {n.host}`
  end,
  show_settings = function()
    return "opened Settings"
  end,
  new_session = function(n, session)
    return if n.id then `started {session}` else `started a session on {n.host}`
  end,
  stop_session = function(n, session)
    return if n.confirm then `asks to stop {session}` else `stopped {session}`
  end,
  rename_session = function(n, session)
    return if n.title then `renamed {session} to “{n.title}”` else `removed the title of {session}`
  end,
  rename_host = function(n)
    return if n.title then `renamed host {n.host} to “{n.title}”` else `removed the name of host {n.host}`
  end,
  send_prompt = function(n, session)
    return `sent a prompt to {session}`
  end,
  abort = function(n, session)
    return `interrupted {session}`
  end,
}
AGENT_DID.open_link = AGENT_DID.open_session

local function and_more(n): string
  return if n.more then ` (and {n.more} more)` else ""
end

-- The title of each kind of notice, and its detail.
local NOTICES: { [string]: (any, any) -> (string, string?) } = {
  engine_stopped = function()
    return "The engine stopped", "Nothing here updates any more. Restart Babysit."
  end,
  nothing_to_restore = function()
    return "No queued messages to restore"
  end,
  downloading = function(n)
    local done = size(n.received)
    return `Downloading {n.name}…`, if n.total then `{done} / {size(n.total)}` else done
  end,
  downloaded = function(n)
    return `Downloaded {n.name} to Downloads`
  end,
  revealed = function(n)
    return `Showing {n.name} in the Finder`,
      "Babysit opens only documents, images, audio and video. Open it from the Finder if you trust it."
  end,
  download_failed = function(n)
    return `Couldn't download {n.name}`, n.error
  end,
  open_failed = function(n)
    return `Couldn't open {n.name}`, n.error
  end,
  uploading = function(n)
    return `Uploading {n.name}…`
  end,
  uploaded_not_inserted = function(n)
    return `Uploaded to {n.host} (not inserted): {n.paths}`
  end,
  upload_failed = function(n)
    local why = if n.folder then "it is a folder; only files can be uploaded" else n.error
    return `Couldn't upload {n.name}: {why}{and_more(n)}`
  end,
  attach_failed = function(n)
    local what = if n.name then `Couldn't attach {n.name}: {n.error}` else "a photo did not load"
    return `attach_files: {what}{and_more(n)}`
  end,
  update_ready = function(n)
    return `Babysit {n.version} is ready`
  end,
  update_installing = function(n)
    return `Installing Babysit {n.version}…`
  end,
  update_failed = function(n)
    return `Babysit {n.version} could not be installed`, n.error
  end,
  update_checking = function()
    return "Checking for Updates…"
  end,
  update_downloading = function(n)
    return `Downloading Babysit {n.version}…`
  end,
  update_verifying = function(n)
    return `Verifying Babysit {n.version}…`
  end,
  up_to_date = function(n)
    return `Babysit {n.version} is up to date`
  end,
  update_check_failed = function(n)
    return "Could not check for updates", n.error
  end,
  agent_action = function(n)
    local did = AGENT_DID[n.action]
    local session = if n.id then `{n.id} on {n.host}` else "no session"
    return `{n.agent}: {if did then did(n, session) else `ran {n.action}`}`
  end,
  maybe_sent = function(n)
    local what = if n.action == "answer_dialog" then "dialog answer" else "message"
    return `The cancelled {what} may have been sent already: a try had no clear answer`
  end,
  maybe_written = function(n)
    return `{n.action} may not have been written: {n.error}`
  end,
  link_unknown_host = function(n)
    return `unknown host {n.host}: session {n.id} not opened`
  end,
  link_not_found = function(n, ctx)
    return `session {n.id} not found on {ui.call("HostName", n, ctx)}`
  end,
  link_lookup_failed = function(n, ctx)
    return `cannot look up session {n.id} on {ui.call("HostName", n, ctx)}: {n.error}`
  end,
}

-- What the toast of a notice says: its title, and a detail below it. Nil (or
-- an error) leaves it to the `ToastText` before, so that no notice is lost.
ui.define("ToastText", function(notice, ctx): (string?, string?)
  local say = NOTICES[notice.kind]
  if say then
    return say(notice, ctx)
  end
  return notice.text
end)

ui.define("Toast", function(p, ctx)
  local t = p.toast
  local symbol, tint = "info", nil
  if t.success then
    symbol = "check_circle"
  elseif t.warning or t.error then
    symbol, tint = "warning", "orange"
  elseif t.progress then
    symbol = "spinner"
  end
  return toast {
    id = "toast",
    key = t.key,
    dismiss = { name = "dismiss_toast", key = t.key },
    children = {
      icon { id = "toast-icon", symbol = symbol, style = "title", tint = tint },
      column {
        id = "toast-text",
        grow = true,
        children = {
          text { id = "toast-title", text = t.title or "", style = if ctx.view.touch then "body" else "title" },
          has(t.error_detail) and text { id = "toast-error", text = t.error_detail, style = "caption", tint = "red" },
          has(t.secondary_detail) and text { id = "toast-detail", text = t.secondary_detail, style = "caption" },
          t.has_bar and row {
            id = "toast-bar-row",
            gap = 8,
            align = "center",
            padding_y = 4,
            children = {
              progress { id = "toast-bar", value = t.fraction, width = 220 },
              has(t.percent_text) and text { id = "toast-percent", text = t.percent_text, style = "numeric" },
            },
          },
        },
      },
      t.restart
        and button { id = "toast-restart", label = "Restart to Update", variant = "default", action = "apply_update" },
    },
  }
end)

ui.define("Toasts", function(_, ctx)
  return toast_stack {
    id = "toasts",
    children = map(ctx.view.toasts, function(t, i)
      return component("Toast", { toast = t }, `toast-each-{i - 1}`)
    end),
  }
end)

-- Sheets --------------------------------------------------------------------

-- One of the app's sheets is open. One sheet shows at a time.
local function app_sheet_open(data): boolean
  return at(data.app, "sheets", "new_session") ~= nil
end

local function close_sheet(...: string)
  for _, name in { ... } do
    if is_open(name) then
      open_sheet.set(nil)
    end
  end
end

-- Whoever asks for a sheet (a button, the menu bar, a plugin, the command
-- line), it opens and closes here.
ui.on("action", function(app, event)
  local a = event.action
  if a.kind == "cancel_rename" then
    close_sheet("rename", "rename_host")
  elseif a.kind == "hide_settings" then
    close_sheet("settings")
  elseif app_sheet_open(app.data) then
    -- The app's opened after it.
    return
  elseif a.kind == "begin_rename" then
    open_sheet.set { name = "rename", about = a }
  elseif a.kind == "begin_rename_host" then
    open_sheet.set { name = "rename_host", about = a }
  elseif a.kind == "show_settings" then
    open_sheet.set { name = "settings" }
  end
end)

ui.watch(function(ctx)
  return app_sheet_open(ctx.data)
end, function(_, now)
  if now then
    open_sheet.set(nil)
  end
end)

-- The bar over a sheet on a touch screen: `cancel` and `confirm` around its
-- title.
ui.define("SheetBar", function(p)
  return row {
    id = `{p.id}-touch-bar`,
    height = 44,
    align = "center",
    children = {
      row { id = `{p.id}-touch-leading`, width = 88, children = { p.cancel } },
      row {
        id = `{p.id}-touch-title`,
        grow = true,
        justify = "center",
        children = { text { id = `{p.id}-touch-heading`, text = p.title, style = "title", truncate = true } },
      },
      row { id = `{p.id}-touch-trailing`, width = 88, justify = "end", children = { p.confirm } },
    },
  }
end)

-- A sheet that asks something: its heading, `children`, and the buttons that
-- cancel and confirm it. `confirm`: { id, label, touch_label, variant, off,
-- run }. `cancel`: an action, or a function.
ui.define("AskSheet", function(p, ctx)
  local id, confirm = p.id, p.confirm
  local touch = ctx.view.touch
  local cancel = if type(p.cancel) == "function" then nil else p.cancel
  local on_cancel = if cancel then nil else p.cancel
  local function button_for(which: string, label: string, variant: string)
    return if which == "cancel"
      then button { id = if touch then `{id}-touch-cancel` else `{id}-cancel`, label = label, variant = variant, action = cancel, on_press = on_cancel }
      else button {
        id = if touch then `{id}-touch-confirm` else confirm.id,
        label = label,
        variant = variant,
        disabled = confirm.off == true,
        on_press = confirm.run,
      }
  end
  local children = {}
  if touch then
    table.insert(children, ui.call("SheetBar", {
      id = id,
      title = p.touch_heading or p.heading,
      cancel = button_for("cancel", "Cancel", "plain"),
      confirm = button_for("confirm", confirm.touch_label or confirm.label, "default"),
    }, ctx))
  else
    table.insert(children, text { id = p.heading_id or `{id}-heading`, text = p.heading, style = "title" })
  end
  for _, c in p.children do
    table.insert(children, c)
  end
  if not touch then
    table.insert(children, row {
      id = `{id}-buttons`,
      gap = 8,
      justify = "end",
      children = {
        button_for("cancel", "Cancel", "bordered"),
        button_for("confirm", confirm.label, "default"),
      },
    })
  end
  return sheet {
    id = `{p.sheet or id}-sheet`,
    dismiss = cancel,
    on_dismiss = on_cancel,
    focus = p.focus,
    children = children,
  }
end)

-- `s`: the session's `host`, `id`, `label` and `title`.
ui.define("RenameSheet", function(s, ctx)
  local function save(app)
    app.rename_session { host = s.host, session = s.id, value = app.input("rename-title") or "" }
  end
  return ui.call("AskSheet", {
    id = "rename",
    heading = `Rename {s.label or ""}`,
    touch_heading = "Rename",
    cancel = "cancel_rename",
    focus = "rename-title",
    confirm = { id = "rename-save", label = "Rename", touch_label = "Save", off = off(ctx, "rename_session"), run = save },
    children = {
      text {
        id = "rename-help",
        text = `The title is shown instead of the session id ({s.id}). Leave it empty to show the id again.`,
        style = "secondary",
      },
      textarea { id = "rename-title", placeholder = "Title", max_rows = 1, value = s.title or "", disabled = off(ctx, "rename_session"), on_submit = save },
    },
  }, ctx)
end)

-- `h`: the `host`, its own `name`, its `custom_label`, and the `label` that
-- shows.
ui.define("RenameHostSheet", function(h, ctx)
  local function save(app)
    app.rename_host { host = h.host, value = app.input("rename-host-label") or "" }
  end
  return ui.call("AskSheet", {
    id = "rename-host",
    heading = `Rename {h.label or ""}`,
    touch_heading = "Rename",
    cancel = "cancel_rename",
    focus = "rename-host-label",
    confirm = { id = "rename-host-save", label = "Rename", touch_label = "Save", off = off(ctx, "rename_host"), run = save },
    children = {
      text {
        id = "rename-host-help",
        text = `The label is shown instead of the host's own name ({h.name or ""}). The host keeps it (babysit host-label), so every app and babysit hosts show it. Leave it empty to show {h.name or ""} again.`,
        style = "secondary",
      },
      textarea {
        id = "rename-host-label",
        placeholder = "Label",
        max_rows = 1,
        value = h.custom_label or "",
        disabled = off(ctx, "rename_host"), on_submit = save,
      },
    },
  }, ctx)
end)

-- The name of a new folder (which takes the session with the key
-- `ask.session`), or the new name of folder `ask.id`.
ui.define("FolderSheet", function(ask, ctx)
  local list = folders.get().list
  local f = if ask.id then list[folder_at(list, ask.id) or 0] else nil
  if ask.id and not f then
    return nil
  end
  local function save(app)
    local name = (app.input("folder-name") or ""):match("^%s*(.-)%s*$")
    if name == "" then
      return
    end
    open_sheet.set(nil)
    if not f then
      create_folder(name, ask.session)
      return
    end
    change_folders(function(copy)
      local at = folder_at(copy, ask.id)
      if at then
        copy[at].name = name
      end
    end)
  end
  return ui.call("AskSheet", {
    id = "folder",
    heading = if f then `Rename {f.name}` else "New Folder",
    touch_heading = f and "Rename",
    cancel = function()
      open_sheet.set(nil)
    end,
    focus = "folder-name",
    confirm = { id = "folder-save", label = if f then "Rename" else "Create", touch_label = f and "Save", run = save },
    children = {
      not f and text {
        id = "folder-help",
        text = "Folders are at the top of the sidebar. Drag a session onto a folder, or choose Move to Folder from its menu. The sessions it started come with it.",
        style = "secondary",
      },
      textarea { id = "folder-name", placeholder = "Name", max_rows = 1, value = if f then f.name else "", on_submit = save },
    },
  }, ctx)
end)

ui.define("StopSheet", function(_, ctx)
  local s = at(ctx.data.deck, "confirm_stop")
  if not s then
    return nil
  end
  local where = `{s.id} on {host_label(s.host, s.host_label, ctx)}`
  return sheet {
    id = "stop-sheet",
    -- Settings, which lies over this one, closes first.
    dismiss = if is_open("settings") then "hide_settings" else "cancel_stop",
    children = {
      text { id = "stop-heading", text = `Stop “{s.label or ""}”?`, style = "title" },
      if s.owned_elsewhere
        then text {
          id = "stop-help",
          text = `The app did not start this {s.kind or ""} session ({where}). Stopping it kills it with babysit kill; its owner may still need it.`,
          style = "secondary",
        }
        else text {
          id = "stop-help-own",
          text = `Stopping it kills it ({where}) with babysit kill; a run in progress ends, and this cannot be undone.`,
          style = "secondary",
        },
      row {
        id = "stop-buttons",
        gap = 8,
        justify = "end",
        children = {
          button { id = "stop-cancel", label = "Cancel", variant = "bordered", action = "cancel_stop" },
          button {
            id = "stop-confirm",
            label = "Stop",
            variant = "destructive",
            action = { name = "stop_session", host = s.host, session = s.id },
          },
        },
      },
    },
  }
end)

ui.define("NewSessionSheet", function(_, ctx)
  local s = at(ctx.data.app, "sheets", "new_session")
  if not s then
    return nil
  end
  return ui.call("AskSheet", {
    id = "new",
    sheet = "new-session",
    heading = "New Session",
    heading_id = "new-title",
    cancel = "cancel_new_session",
    confirm = {
      id = "new-create",
      label = "Create",
      touch_label = "Start",
      off = off(ctx, "new_session") or not has(ctx.input["new-host"]),
      run = function(app)
        app.new_session { host = app.input("new-host"), agent = app.input("new-agent") }
      end,
    },
    children = {
      select {
        id = "new-host",
        placeholder = "Host",
        default = s.host or "",
        options = map(s.hosts, function(h)
          return { value = h.host, label = host_label(h.host, h.label, ctx) }
        end),
      },
      select {
        id = "new-agent",
        placeholder = "Agent",
        default = "pi",
        options = map(s.agents, function(a)
          return { value = a.agent, label = a.label }
        end),
      },
      text { id = "new-help", text = "Starts the agent under babysit in the host's home folder.", style = "secondary" },
    },
  }, ctx)
end)

-- Settings -----------------------------------------------------------------

ui.define("TextSizeSetting", function(_, ctx)
  local size = at(ctx.data.app, "settings_info", "text_size")
  return column {
    id = "settings-text",
    gap = 8,
    children = {
      row {
        id = "settings-text-size",
        gap = 8,
        align = "center",
        children = {
          text { id = "settings-text-size-label", text = "Text Size", grow = true, truncate = true },
          not at(size, "normal")
            and button { id = "settings-text-reset", label = "Reset", variant = "tinted", action = "make_text_normal_size" },
          button {
            id = "settings-text-smaller",
            icon = "minus",
            variant = "tinted",
            tooltip = "Smaller Text",
            disabled = not at(size, "smaller"),
            action = "make_text_smaller",
          },
          text { id = "settings-text-scale", text = at(size, "text") or "", style = "numeric" },
          button {
            id = "settings-text-larger",
            icon = "plus",
            variant = "tinted",
            tooltip = "Larger Text",
            disabled = not at(size, "larger"),
            action = "make_text_bigger",
          },
        },
      },
      ctx.view.touch and text {
        id = "settings-text-help",
        text = "Scales the system's text size (Settings > Display & Brightness > Text Size). 100% matches it.",
        style = "secondary",
      },
    },
  }
end)

ui.define("FontSetting", function(_, ctx)
  local settings = at(ctx.data.app, "settings_info")
  local fonts = map(at(settings, "fonts"), function(f)
    -- The system's own has no name.
    return { value = f.family, label = if f.family == "" then "System Font" else f.label }
  end)
  local function choose(role: string, label: string, chosen: string?)
    local id = `settings-{role}-font`
    return row {
      id = `{id}-row`,
      gap = 8,
      align = "center",
      children = {
        row {
          id = `{id}-label-box`,
          width = 130,
          children = { text { id = `{id}-label`, text = label, truncate = true } },
        },
        select {
          id = id,
          options = fonts,
          default = chosen or "",
          searchable = true,
          grow = true,
          on_change = function(app, family)
            app.set_font { role = role, value = family or "" }
          end,
        },
      },
    }
  end
  return column {
    id = "settings-fonts",
    gap = 8,
    children = {
      choose("ui", "Font", at(settings, "ui_font")),
      choose("mono", "Monospaced Font", at(settings, "mono_font")),
      text {
        id = "settings-fonts-help",
        text = "The monospaced font sets code, diffs and raw JSON; the font everything else.",
        style = "secondary",
      },
    },
  }
end)

ui.define("QuietRecordsSetting", function(_, ctx)
  return column {
    id = "settings-quiet",
    gap = 8,
    children = {
      row {
        id = "settings-quiet-row",
        gap = 8,
        align = "center",
        children = {
          text { id = "settings-quiet-label", text = "Records the Agent Does Not Display", grow = true, truncate = true },
          if at(ctx.data.current, "quiet_shown")
            then button { id = "settings-quiet-hide", label = "Hide", variant = "tinted", action = "hide_quiet_records" }
            else button { id = "settings-quiet-show", label = "Show", variant = "tinted", action = "show_quiet_records" },
        },
      },
      text {
        id = "settings-quiet-help",
        text = "Gray rows in transcripts: messages the agent keeps from its own view (display: false) and records it does not show, such as turn starts, command responses and usage entries. Unknown records always show.",
        style = "secondary",
      },
    },
  }
end)

ui.define("HiddenHostsSetting", function(_, ctx)
  local hosts = ctx.data.hidden_hosts
  if not has(hosts) then
    return nil
  end
  local children = { text { id = "settings-hidden-hosts-label", text = "Hidden Hosts", truncate = true } }
  for i, h in hosts do
    local id = `settings-hidden-host-{i - 1}-settings-hidden-host`
    table.insert(children, row {
      id = `{id}-row`,
      gap = 8,
      align = "center",
      children = {
        text { id = `{id}-label`, text = h.label or "", truncate = true },
        has(h.custom_label) and text { id = `{id}-name`, text = h.name or "", style = "tertiary", truncate = true },
        row { id = `{id}-gap`, grow = true },
        button { id = `{id}-show`, label = "Show", variant = "tinted", action = { name = "show_host", host = h.host } },
      },
    })
  end
  table.insert(children, text {
    id = "settings-hidden-hosts-help",
    text = "Hidden hosts show only while connected. Hide a host with its section's menu (Hide While Offline).",
    style = "secondary",
  })
  return column { id = "settings-hidden-hosts", gap = 8, children = children }
end)

-- The plugins of this device: its own, in its folder.
type PluginEdit = {
  -- Of each time the sheet opens: its fields start anew.
  key: number,
  -- The plugin's name, and its file shown (a path in the folder); nil while
  -- it is new.
  plugin: string?,
  file: string?,
  -- The file's text as it was read or saved last.
  text: string,
  -- What the sheet asks: "close", "delete" or "replace".
  ask: string?,
  problem: string?,
}
local plugin_edit = ui.state("plugin_edit", nil :: PluginEdit?)
local plugin_edits = ui.state("plugin_edits", 0)

local function edit_plugin(about)
  plugin_edits.set(plugin_edits.get() + 1)
  about.key = plugin_edits.get()
  plugin_edit.set(about)
  open_sheet.set { name = "plugin" }
end

local function change_edit(fields)
  local e = plugin_edit.get()
  if e then
    local copy = { key = e.key, plugin = e.plugin, file = e.file, text = e.text }
    for k, v in fields do
      copy[k] = v
    end
    plugin_edit.set(copy)
  end
end

local function open_plugin(app, name: string, file: string)
  local text = app.fs.read(`{app.view.ui.folder}/{file}`) or ""
  edit_plugin {
    plugin = name,
    file = file,
    text = text,
    problem = if utf8.len(text) then nil else `{file} is not text. It can only be deleted here.`,
  }
end

local function plugin_errors(id: string, name: string, ctx)
  local out = {}
  for n, e in at(ctx.view.ui, "errors") or {} do
    if e.plugin == name then
      table.insert(out, text {
        id = `{id}-error-{n - 1}`,
        text = if e.what then `{e.what}: {e.message}` else e.message,
        style = "error",
      })
    end
  end
  return out
end

local SYNC_PROBLEMS = {
  unavailable = "This build of the app cannot use iCloud.",
  too_large = "The plugins are too large for iCloud (1 MB at most).",
  unreadable = "A plugin cannot be read.",
  not_saved = "The plugins could not be saved on this device.",
}

ui.define("PluginsSetting", function(_, ctx)
  local plugins, folder = at(ctx.view.ui, "plugins"), at(ctx.view.ui, "folder")
  -- On an iPhone or iPad they are only turned on and off.
  local edits = folder and not ctx.view.touch
  local sync = at(ctx.view.ui, "sync")
  if ctx.view.touch and not has(plugins) and not sync then
    return nil
  end
  local children = {
    row {
      id = "settings-plugins-heading",
      gap = 8,
      align = "center",
      children = {
        text { id = "settings-plugins-label", text = "Plugins", grow = true, truncate = true },
        edits and button {
          id = "settings-plugins-new",
          label = "New",
          variant = "tinted",
          on_press = function()
            edit_plugin { text = 'local ui = require("babysit/ui")\n\n' }
          end,
        },
      },
    },
    at(ctx.view.ui, "paused") and text {
      id = "settings-plugins-paused",
      text = if edits
        then "None runs now, so that one that broke the app can be mended or deleted. They run again when Settings closes."
        else "None runs now, so that one that broke the app can be turned off. The others run again when Settings closes.",
      style = "error",
    },
  }
  for i, p in plugins or {} do
    local id = `settings-plugin-{i - 1}`
    table.insert(children, row {
      id = `{id}-row`,
      gap = 12,
      align = "center",
      children = {
        row {
          id = `{id}-name`,
          grow = true,
          children = { text { id = `{id}-label`, text = p.name, style = if p.on then "body" else "secondary", truncate = true } },
        },
        edits and p.files[1] and button {
          id = `{id}-edit`,
          label = "Edit",
          variant = "tinted",
          on_press = function(app)
            -- A folder starts at its `init.luau`.
            local first = p.files[1]
            for _, f in p.files do
              first = if f == `{p.name}/init.luau` then f else first
            end
            open_plugin(app, p.name, first)
          end,
        },
        button {
          id = `{id}-switch`,
          label = if p.on then "Turn Off" else "Turn On",
          variant = "tinted",
          action = { name = if p.on then "disable_plugin" else "enable_plugin", plugin = p.name },
        },
      },
    })
    for _, e in plugin_errors(id, p.name, ctx) do
      table.insert(children, e)
    end
  end
  table.insert(children, text {
    id = "settings-plugins-help",
    text = if ctx.view.touch
      then "Code in Luau that changes this app, copied from your Mac with iCloud. If one breaks the app, hold its icon on the Home Screen and choose Plugins."
      else `Code in Luau that changes this app{if folder then `, in {folder}` else ""}.{if sync
        then " iCloud copies it to your iPhone and iPad."
        else ""} If one breaks the app, open babysit://plugins.`,
    style = "secondary",
  })
  if sync then
    local problem = at(sync, "problem")
    local when = at(sync, "at_unix_ms")
    table.insert(children, text {
      id = "settings-plugins-sync",
      text = if problem
        then `Not synced: {SYNC_PROBLEMS[problem] or problem}`
        elseif when then `{if ctx.view.touch then "Sent from the Mac" else "Sent to iCloud"}: {os.date("%Y-%m-%d %H:%M", when // 1000)}`
        elseif ctx.view.touch then "Nothing has come from the Mac yet."
        else "Nothing has been sent to iCloud yet.",
      style = if problem then "error" else "secondary",
    })
  end
  return column { id = "settings-plugin-list", gap = 8, children = children }
end)

ui.define("PluginSheet", function(_, ctx)
  local e = plugin_edit.get()
  if not e then
    return nil
  end
  local folder = at(ctx.view.ui, "folder") or ""
  local field, name_field = `plugin-text-{e.key}-{e.file or ""}`, `plugin-name-{e.key}`
  if not e.plugin or ctx.input[`plugin-text-{e.key}-`] ~= nil then
    -- Saving a new one keeps its field.
    field = `plugin-text-{e.key}-`
  end
  local readable = utf8.len(e.text) ~= nil
  local function differs(now: string?): boolean
    return now ~= nil and now ~= e.text:gsub("\r\n", "\n")
  end
  local changed = differs(ctx.input[field])
  local files = {}
  for _, p in at(ctx.view.ui, "plugins") or {} do
    if p.name == e.plugin then
      files = p.files
    end
  end

  local function back()
    plugin_edit.set(nil)
    open_sheet.set { name = "settings" }
  end
  local function keep()
    change_edit {}
  end
  local function close(app)
    if differs(app.input(field)) then
      change_edit { ask = "close" }
    else
      back()
    end
  end

  local function save(app, replace: boolean?)
    local now = app.input(field) or ""
    local file = e.file
    if not file then
      local name = (app.input(name_field) or ""):match("^%s*(.-)%s*$"):gsub("%.luau$", "")
      if name == "" or name:find("[/\\:%c]") or name:sub(1, 1) == "." then
        change_edit { problem = "Give it a name, without / \\ : and not starting with a dot." }
        return
      end
      file = `{name}.luau`
      local there, entries = pcall(app.fs.list, folder)
      for _, f in if there then entries else {} do
        if f.name:lower() == file:lower() or f.name:lower() == name:lower() then
          change_edit { problem = `There is already {f.name}.` }
          return
        end
      end
      -- One of that name may have been turned off and deleted.
      app.enable_plugin { plugin = file }
    elseif not replace then
      local there = app.fs.read(`{folder}/{file}`)
      if there ~= e.text and there ~= now then
        change_edit { ask = "replace" }
        return
      end
    end
    -- First, as the plugins load again once it is written, and this handler
    -- may not go on.
    change_edit { plugin = e.plugin or file, file = file, text = now }
    local ok, why = pcall(app.fs.write, `{folder}/{file}`, now)
    if not ok then
      plugin_edit.set { key = e.key, plugin = e.plugin, file = e.file, text = e.text, problem = tostring(why) }
    end
  end

  local function delete(app)
    local ok, why = pcall(function()
      for _, f in files do
        app.fs.remove(`{folder}/{f}`)
      end
    end)
    if not ok then
      change_edit { problem = tostring(why) }
      return
    end
    if files[1] ~= e.plugin then
      -- Its folder, when nothing else is in it.
      pcall(app.fs.remove, `{folder}/{e.plugin}`)
    end
    back()
  end

  local asks = {
    close = { text = "Close without saving the changes?", label = "Discard", run = back },
    delete = {
      text = if files[1] == e.plugin or not e.plugin
        then `Delete {e.plugin or ""}? This cannot be undone.`
        else `Delete the {#files} Luau files of {e.plugin or ""}? This cannot be undone.`,
      label = "Delete",
      run = delete,
    },
    replace = {
      text = `{e.file or ""} changed since it was opened here. Replace it with this text?`,
      label = "Replace",
      run = function(app)
        save(app, true)
      end,
    },
  }
  local ask = e.ask and asks[e.ask]
  local title = e.plugin or "New Plugin"
  local save_button = button {
    id = "plugin-save",
    label = "Save",
    variant = "bordered",
    shortcut = "cmd-s",
    disabled = not readable or ask ~= nil or (e.plugin ~= nil and not changed),
    on_press = function(app)
      save(app)
    end,
  }
  local close_button = button {
    id = "plugin-close",
    label = "Close",
    variant = "bordered",
    on_press = close,
  }
  local delete_button = e.plugin and not ask and button {
    id = "plugin-delete",
    label = "Delete",
    variant = "destructive",
    on_press = function()
      change_edit { ask = "delete" }
    end,
  }
  local children = {
    text { id = "plugin-title", text = title, style = "title" },
    ask and column {
      id = "plugin-ask",
      gap = 8,
      children = {
        text { id = "plugin-ask-text", text = ask.text },
        row {
          id = "plugin-ask-buttons",
          gap = 8,
          justify = "end",
          children = {
            button { id = "plugin-ask-cancel", label = "Cancel", variant = "bordered", on_press = keep },
            button { id = "plugin-ask-confirm", label = ask.label, variant = "destructive", on_press = ask.run },
          },
        },
      },
    },
    e.problem and text { id = "plugin-problem", text = e.problem, style = "error" },
    not e.plugin and textarea { id = name_field, placeholder = "Name", max_rows = 1 },
    #files > 1 and (if changed
      then text { id = "plugin-file-name", text = e.file or "", style = "secondary", truncate = true }
      else select {
        id = "plugin-file",
        options = map(files, function(f)
          return { value = f, label = f }
        end),
        default = e.file,
        on_change = function(app, file)
          if file and file ~= e.file and e.plugin then
            open_plugin(app, e.plugin, file)
          end
        end,
      }),
    readable and textarea {
      id = field,
      code = true,
      rows = if ctx.view.compact then 10 else 18,
      max_rows = if ctx.view.compact then 14 else 24,
      value = e.text,
    },
  }
  for _, err in plugin_errors("plugin", e.plugin or "", ctx) do
    table.insert(children, err)
  end
  table.insert(children, row {
    id = "plugin-buttons",
    gap = 8,
    children = {
      delete_button,
      row { id = "plugin-buttons-gap", grow = true },
      close_button,
      save_button,
    },
  })
  return sheet {
    id = "plugin-sheet",
    width = 640,
    focus = if e.plugin then field else name_field,
    on_dismiss = if ask then keep else close,
    children = children,
  }
end)

ui.define("SettingsSheet", function(_, ctx)
  local touch = ctx.view.touch
  return sheet {
    id = "settings-sheet",
    dismiss = "hide_settings",
    children = {
      if touch
        then ui.call("SheetBar", {
          id = "settings",
          title = "Settings",
          confirm = button { id = "settings-done", label = "Done", variant = "tinted", action = "hide_settings" },
        }, ctx)
        else text { id = "settings-title", text = "Settings", style = "title" },
      component("TextSizeSetting"),
      component("FontSetting"),
      component("QuietRecordsSetting"),
      component("HiddenHostsSetting"),
      component("PluginsSetting"),
      place("settings.sections", ctx, { column = true }),
      not touch and row {
        id = "settings-buttons",
        gap = 8,
        justify = "end",
        children = { button { id = "settings-close", label = "Done", variant = "default", action = "hide_settings" } },
      },
    },
  }
end)

-- The window -----------------------------------------------------------------

ui.define("Sheets", function()
  local s = open_sheet.get()
  return row {
    id = "sheets",
    overlay = true,
    children = {
      is_open("rename") and component("RenameSheet", s.about),
      is_open("rename_host") and component("RenameHostSheet", s.about),
      is_open("folder") and component("FolderSheet", s.about),
      component("StopSheet"),
      component("NewSessionSheet"),
      is_open("settings") and component("SettingsSheet"),
      is_open("plugin") and component("PluginSheet"),
      component("ImagePreview"),
    },
  }
end)

-- The image `app.open_image` shows, over the window. On the Mac it is a
-- sheet in a margin over the dimmed window; on a touch screen it fills the
-- screen over black, and a tap hides or shows the close button.
ui.define("ImagePreview", function(_, ctx)
  local image = ui.shown_image()
  -- The image that is zoomed in, and the one shown without the button:
  -- the next one that opens starts over.
  local zoomed, set_zoomed = ctx.state("zoomed", nil)
  local bare, set_bare = ctx.state("bare", nil)
  if not image then
    return nil
  end
  local touch = ctx.view.touch
  local function close(app)
    app.close_image()
  end
  return layer {
    id = "image-preview",
    dim = if touch then 1 elseif zoomed == image then 0.85 else 0.55,
    dismiss_outside = not touch and zoomed ~= image,
    on_dismiss = close,
    background = image_viewer {
      id = "image-preview-image",
      image = image,
      margin = if touch then 0 else 48,
      on_zoom = function(_, now)
        set_zoomed(if now then image else nil)
      end,
      on_tap = if touch
        then function()
          set_bare(if bare == image then nil else image)
        end
        else nil,
    },
    children = {
      row {
        id = "image-preview-bar",
        -- A button's target is larger than its circle on a touch screen.
        padding_x = if touch then 5 else 16,
        padding_y = if touch then 1 else 16,
        justify = "end",
        children = {
          not (touch and bare == image) and button {
            id = "image-preview-close",
            icon = "close",
            variant = "overlay",
            on_press = close,
          },
        },
      },
    },
  }
end)

-- The page of a plugin that `app.open_view` shows, over the session.
ui.define("View", function()
  local id, title = ui.shown_view()
  if not id then
    return nil
  end
  return column {
    id = "view",
    grow = true,
    surface = "content",
    children = {
      row {
        id = "view-bar",
        gap = 8,
        padding_x = 16,
        padding_y = 12,
        separator = { "bottom" },
        children = {
          text { id = "view-title", text = title, style = "headline", grow = true },
          button {
            id = "view-close",
            label = "Close",
            on_press = function(app)
              app.close_view()
            end,
          },
        },
      },
      component(`view:{id}`),
    },
  }
end)

-- Everything in the window. Replace it for another layout.
ui.define("App", function()
  return row {
    id = "root",
    grow = true,
    children = {
      component("Sidebar"),
      if ui.shown_view() then component("View") else component("Main"),
      component("Toasts"),
      component("Sheets"),
    },
  }
end)

-- The session list --------------------------------------------------------------

-- Whether the list shows `session` (a row of `ctx.data.all_sessions`). A
-- session that `SessionGroups` names shows always.
ui.define("SessionFilter", function(session)
  return session.shown
end)

-- Its place in its section: a number, a string or a list of these, the
-- smallest first. Those with nil come after, in the order chosen.
ui.define("SessionOrder", function()
  return nil
end)

-- The section it is in: a title, or `{ id, title, order }`; nil leaves it
-- where the grouping chosen puts it. Of no effect on a session that is in a
-- group of `SessionGroups`.
ui.define("SessionGroup", function()
  return nil
end)

-- Commands -------------------------------------------------------------------

-- The menus stand in the order they are first named here. macOS has menus and
-- items of its own besides: Services, Hide, Quit, Edit and Window.
ui.command { id = "check-for-updates", title = "Check for Updates…", menu = "Babysit", run = "check_for_updates" }
ui.command {
  id = "restart-to-update",
  title = function(ctx)
    local update = at(ctx.data.app, "update")
    if not update then
      return nil
    end
    return if update.installing then "Installing Update…" else `Restart to Update ({update.version})…`
  end,
  menu = "Babysit",
  run = "apply_update",
}
ui.command { id = "settings", title = "Settings…", menu = "Babysit", line_above = true, run = "show_settings" }
ui.command { id = "new-session", title = "New Session", menu = "File", shortcut = "cmd-n", run = "begin_new_session" }
ui.command {
  id = "interrupt",
  title = "Interrupt",
  menu = "Session",
  shortcut = "cmd-.",
  enabled = function(ctx)
    return at(ctx.data.current, "streaming")
  end,
  run = "abort",
}
ui.command { id = "back", title = "Back", menu = "Go", shortcut = { "cmd-[", "cmd-left" }, run = "go_back" }
ui.command { id = "forward", title = "Forward", menu = "Go", shortcut = { "cmd-]", "cmd-right" }, run = "go_forward" }
ui.command {
  id = "previous-session",
  title = "Previous Session",
  menu = "Go",
  line_above = true,
  shortcut = "cmd-up",
  run = { name = "open_adjacent_session", direction = "previous" },
}
ui.command {
  id = "next-session",
  title = "Next Session",
  menu = "Go",
  shortcut = "cmd-down",
  run = { name = "open_adjacent_session", direction = "next" },
}
ui.command { id = "text-bigger", title = "Make Text Bigger", menu = "View", run = "make_text_bigger" }
ui.command { id = "text-smaller", title = "Make Text Smaller", menu = "View", run = "make_text_smaller" }
ui.command { id = "text-normal", title = "Make Text Normal Size", menu = "View", run = "make_text_normal_size" }
ui.command {
  id = "quiet-records",
  title = "Show Gray Rows",
  menu = "View",
  line_above = true,
  shortcut = "cmd-shift-.",
  checked = function(ctx)
    return at(ctx.data.current, "quiet_shown")
  end,
  run = "toggle_quiet_records",
}
