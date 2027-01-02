# Design

babysit is a Mac app for watching and steering coding agents. It follows the
macOS Human Interface Guidelines and looks like a standard Mac app (Mail,
Finder, Xcode); it does not invent its own visual language.

## Uses

Three uses carry equal weight:

1. Look over all agents on all hosts.
2. Open one and read what it does.
3. Give it instructions when needed.

## Principles

Decide details from these.

- **Transparency above all.** Everything the agent and its tools send is
  shown: nothing is dropped or hidden because it looks redundant, for any
  tool. Presentation (font, color, collapsing) may change how it reads,
  never whether it can be seen. This principle wins over the others.
  Records that change nothing else in the transcript (pi's `turn_start`,
  command responses, `queue_update`, extension entries such as `usage`,
  and records the app does not know, such as Claude's
  `rate_limit_event`) are rows of their own, headed by their
  type in gray, grouped while consecutive and of one type. The one
  exception is a record that repeats what the transcript already shows,
  omitted explicitly in one list per agent (`pi::TRANSCRIPT_SKIP`:
  `agent_end`, `turn_end`, `toolResult` messages, other clients'
  `get_messages` answers; `claude::TRANSCRIPT_SKIP`: `stream_event`).
  The principle is about the app and its built-in UI: a user's
  [plugin](plugins.md) may hide anything, without a trace.
- **Color by visibility in the agent.** What the agent's own interface
  shows (messages, tool calls) is headed in purple; what it does not
  (`display: false` messages, the records above) in gray.
- **A known compromise: gray rows are hidden by default.** Showing them
  all made transcripts hard to read, so Settings has Records the Agent
  Does Not Display (Show / Hide), off by default and saved
  (`show_quiet_records`). It leaves out only the gray rows
  (`Item::quiet`: `display: false` messages and the records pi's terminal
  does not show); unknown records, records that could not be parsed and
  everything the agent displays always show. Nothing marks where rows
  were left out. This goes against transparency and is to be revisited.
- **Content first.** The agents' activity is the content; the window chrome
  stays quiet.
- **Places have roles.** The sidebar is where to look, the content pane is
  what you look at, and the toolbar, menus and sheets are where you act.
  An action on one sidebar item sits on that item: New Session appears on
  a host when the pointer is over it; a session's actions (Rename…, Stop)
  are in its context menu.
- **Progressive disclosure.** Frequent things are always visible. Details and
  rare actions appear on demand: on hover, in a menu, in a sheet, or when a
  block is expanded.
- **Hierarchy by weight, size and position.** Color is used only when it
  means something. Normal states stay gray.
- **Familiar and consistent.** Use standard Mac patterns and controls, and do
  the same thing the same way everywhere.

## Appearance

- Follows the system appearance (light and dark) and the user's accent color.
- System semantic colors only; no custom badges or pills.
- SF Pro at macOS sizes (body 13 pt, small 11 pt) for everything written
  to be read: the user's messages, replies, thinking, dialogs, notices
  and a tool call's summary unless it is a command or pattern; SF Mono
  (12 pt) where the exact characters matter: tool names, commands,
  patterns, arguments, results, diffs, raw JSON, logs and code in replies. These are the default text size; View > Make Text
  Bigger (⌘+ or ⌘=), Make Text Smaller (⌘-) and Make Text Normal Size (⌘0)
  scale every text role of the window together, sidebar rows and text
  fields included, in steps of a body size of 10, 11, 12, 13, 14, 15, 16,
  18 and 20 pt. Everything sized for text follows it: icons, buttons, menu
  rows, gaps, paddings and column widths, so a component keeps its
  proportions. Heights only grow, so no control is smaller than at 13 pt.
  The title bars (52 pt, the window's own buttons are in them), the width
  of the sidebar (the user's), images, hairlines, corner radii and
  scrollbars do not. Sizes named in this document are those at 13 pt. The
  size is remembered across restarts.
- SF Pro and SF Mono are the defaults, not a rule: fonts are the user's
  choice, as in Terminal or Xcode. babysit > Settings… (⌘,) opens the
  Settings sheet: Text Size (−, the size in points, +, and Reset, the
  same steps as ⌘- / ⌘+ / ⌘0), Font (every text but code) and
  Monospaced Font (where the exact characters matter, as above), each a
  searchable pop-up of System Font, the installed families and Lato
  (embedded, so it needs no installing), applied at once. A chosen family that is no longer installed shows as System Font
  and is used again once it is. Colors and sizes per role stay the
  design system's. While some host is hidden (Hide While Offline, see
  Layout), the sheet also lists the Hidden Hosts, each with its name (and
  its own name in the tertiary color when it has a label) and a Show
  button that shows it again whether it is connected or not.
- Translucent sidebar unified with the titlebar; 28 pt rows; the selection
  is a rounded accent highlight.
- Menus, context menus and a button's (the filter's) alike, look like the
  system's: menu material, 6 pt corners, a hairline border and a soft
  shadow, 13 pt items 22 pt high, a rounded accent highlight with white
  text. A button's menu opens on mouse down, against the button's edge.
- Standard keys: ⌘N new session, ⌘F filter, Esc closes a sheet, a menu or the
  layer (the image preview), and otherwise, in the composer during a run, interrupts
  it (as ⌘. does), ⌥↑ in the composer takes the queued messages back, ⌘C
  copies selected text, ⌘+ / ⌘- / ⌘0 text size, ⌘, Settings. ⌘N, ⌘F, ⌘., and the
  composer's Esc and ⌥↑ are bound by the built-in UI (see
  [plugins.md](plugins.md)); the others are the window's.

## Keys

The built-in UI binds these (see [docs/plugins.md](docs/plugins.md)):

| Key | Does |
|---|---|
| ⌘N | New Session… |
| ⌘F | Focus the sidebar's Filter |
| ⌘[ or ⌘← | Back: the session shown before, as in a browser |
| ⌘] or ⌘→ | Forward |
| ⌘↑ / ⌘↓ | The session above / below in the sidebar |
| ⌘. or Esc | Interrupt the run (Esc in the composer) |
| ⌥↑ | Put queued messages back in the composer |
| ⌘+ / ⌘- / ⌘0 | Text size |
| ⌘, | Settings (the window's, not a command) |
| ⇧⌘. | Show or hide the gray rows (records the agent does not display) |
| Return | In a sheet without a focused text field: its default button |
| Tab / ⇧Tab | Focus the next / previous control (buttons, menus, fields); Space or Return presses it |
| ⌃Tab / ⌃⇧Tab | The same, also out of a text field (where Tab indents) |
| ⌘H / ⌥⌘H | Hide Babysit / Hide Others |
| ⌘M | Minimize |
| ⌃⌘F | Full screen |

The menus list these keys, so the app shows no key hints of its own (in
Settings or elsewhere): each command's key is the item that
runs it (File > New Session, Session > Interrupt, Go > Back, Forward,
Previous Session and Next Session, View > Show Gray Rows, checked while
they show), next to the standard Edit items (Undo, Redo, Cut, Copy,
Paste, Select All), Services, Hide, and Window > Minimize and Zoom.

In a text field that has text, ⌘←, ⌘→, ⌘↑ and ⌘↓ move the caret as
usual (line start and end, start and end of the text); in an empty one,
or with focus outside text fields, they navigate. ⌘[ and ⌘] always go
back and forward. The Back and Forward buttons at the left of the
session header do the same. The history is in memory (the last 100
sessions shown); sessions no longer listed are passed over. On iOS, a
stack of pages, Back goes to the parent session instead and there is no
Forward (see iOS below).

## Layout

- **Sidebar**: 260 pt wide by default; dragging its right edge resizes it
  (at least 200 pt, and up to the window width less 400 pt for the session), and the width is remembered across restarts. One
  collapsible section per host (This Mac, then tailnet hosts). Within a
  host, agents the app started come first, then subagents, then
  processes, each group newest first or by label (no group headers). Group By in the
  filter menu switches between Host (that, the default), Type and Parent. Type: one
  collapsible section per type of session, Agents (pi and Claude
  sessions), Subagents and Processes, each of the sessions of every host
  shown, newest first or by label; a type shows when the filter shows one of its
  kinds, even with no session. Its header is the chevron, the type's
  name and, closed, the count, without the host's menu; each row then
  names its host after the title, in the tertiary style. Parent: one list
  without headers, the sessions of every host shown ordered as within a
  host, each nested one level under its parent's row if the parent is
  shown, on any host (on the session's own host first when several
  have its id). Siblings keep the same sort order. Sessions in a parent
  cycle and their descendants appear last, without nesting. Rows name
  their host as grouped by type. The choice and
  which type sections are closed are remembered across restarts (Reset
  Filter keeps them), and ⌘↑ / ⌘↓ go through the rows in the order shown
  for each choice. Above all of them are the user's folders, however the
  list is grouped. New Folder (the folder button in the title bar, or a menu)
  asks for a name; a session comes in by dragging it onto the folder, its
  text or a row in it, or with Move to Folder in its menu (the way on a touch
  screen, where nothing is dragged), and leaves with None or by dragging it
  onto another heading. A session is in one folder at most, and those it
  started come with it, nested under it, unless they are in a folder
  themselves. A folder shows its sessions whatever the filter shows,
  but of those they started only what the filter shows. Its
  heading opens and closes it, and its menu has Rename…, Move Up, Move Down,
  New Folder… and Delete Folder, which leaves its sessions where the grouping
  puts them; dragging a folder onto another gives it that one's place. An
  empty one says how to fill it, and one whose sessions babysit does not list
  now (a host that is offline) says how many they are. A row is one
  line: the kind icon (a robot for an agent, two linked nodes for a
  subagent, a terminal for a process), the session title (babysit
  `title`, e.g. a description its starter gave or the first prompt), else its
  id. While a running session's program reports it busy (babysit
  `activity`, e.g. pi during a run), three dots fill in one by one at the
  row's trailing edge, before the attention dot (`.`, `..`, `...`, about
  three steps a second, in a fixed box); the kind icon stays, so the
  session's kind shows while it works. Finished sessions are dimmed. A host header is the collapse
  chevron, the host's name and right after it the connection dot, with no
  host icon; the rows under it are indented
  so that their kind icons start where its name does. A right click (or
  Control-click) on a host header opens its context menu: Rename… opens
  the host's Rename sheet, as a session's does, where the host's label is set: babysit keeps it on the
  host (`babysit host-label`), so every app and `babysit hosts` show it;
  empty, it shows the host's own name again. Hide While Offline (every
  host but This Mac) hides the host while it is not connected: its
  section and sessions, its entry in the filter's host list and in the
  New Session sheet are left out while it is offline, failed or still
  being connected, and it shows as usual while it is connected (its
  menu then has Show While Offline instead). The app remembers it, also
  when the host comes back, until it is shown again (here, or with Show
  in the Settings sheet); Reset Filter does not change it. This is for
  hosts that are gone (a terminated machine still registered on the
  tailnet) or seldom used: the app cannot tell a terminated host from
  one that is down for a while, so it never hides one by itself. A renamed host's header shows its own name in the tertiary
  color after the connection dot, and every other place the app names
  the host (the session header, the filter's and the New Session sheet's
  host lists, a child's host, the Stop sheet) uses the new name;
  messages about what failed on a host keep its own name. While the
  pointer is over a host header, a `+` appears that starts a session on
  that host at once, in its home folder. The `+` at the right of the
  sidebar's titlebar (shown whether the sidebar is grouped by Host,
  Type or Parent), ⌘N and File > New Session open the New Session sheet, which
  (on the Mac as on iOS) chooses the host in a drop-down: the open
  session's, else none (Create is disabled until one is chosen); Cancel,
  Esc or a click outside closes it. A session
  row has no buttons: a click opens the session (a double click
  does the same, once), and a right click (or Control-click) on it opens its
  context menu: Rename… (the Rename sheet), Copy Session Info (the
  session as one line of JSON, `{"host": …, "id": …, "title": …}`, to
  paste into an agent on another host: `local` becomes this Mac's
  tailnet host `ts://<name>`, and a local session has no such item until
  babysit has told that name) and Stop (while the session runs). Stop
  always asks first in a sheet, as a Mac app
  confirms a destructive action: “Stop “title”?” with Cancel (Esc) and a
  destructive Stop button; for a session the app only reads (another
  session's child, or one it did not start), the sheet adds that its owner may still need it. When a verified update of the app is ready, it
  shows as a toast floating
  at the top center of the window, over the content (nothing moves): a
  pill on a translucent material (dark in dark mode, light in light mode)
  with a leading check icon, "babysit X.Y.Z is ready", an accent Restart
  to Update button and a small round ✕. It shows "Installing babysit
  X.Y.Z…" while it installs and the error after a failed install (with
  Restart to Update to retry), or a newer version that became ready
  meanwhile. The app never restarts on its own. ✕ hides
  the toast for that version until a newer one is ready or the app
  restarts; the update stays in the app menu as babysit > Restart to
  Update (X.Y.Z)… (Installing Update…, disabled, while it installs), which
  also retries a failed install. babysit > Check for Updates… (disabled
  while a check runs, and in builds that do not update themselves) checks
  at once: "Checking for Updates…" with a spinner shows at once, then
  "Downloading babysit X.Y.Z…" with a progress bar and its percentage,
  "Verifying babysit X.Y.Z…", and the result ("babysit X.Y.Z is ready",
  "babysit X.Y.Z is up to date", or "Could not check for updates" with
  the error in red under it) in the same toast; checks the app runs on
  its own stay silent until an update is ready. A one-shot result of
  something the user did is such a toast too, unless the window already
  shows it: a failed Stop, Rename, New Session or Add Host, a link not
  found, an upload's progress and failure (and its paths when they could
  not go in the composer), a finished download, a command the app could
  not send, an action refused. A success that shows by itself has no
  toast: a new session opens, a stopped one dims and its header says it
  ended, a renamed one shows its title, uploaded paths appear in the
  composer. Toasts belong to the window, not to a page: they float over
  whatever it shows (on an iPhone the session list too) and stay put
  while a page slides. They stack under each other,
  newest on top, three at most (an older one goes); one has an icon by
  level (an `i` for info, a check for success, the orange warning sign
  for warnings and errors, a spinner for progress), its text, the error
  in red on a second line, its buttons and ✕. Info and success toasts go
  after about 4 s (not while the pointer is on one); errors and warnings
  stay until closed. They show the same in a compact window and on iOS,
  except that a toast narrower than its text wraps it inside the window
  (16 pt from each edge) and becomes a rounded rectangle, and on iOS its
  text is `body` (Body) at the regular weight (as an iOS banner's body),
  not Headline semibold: a long error reads as text, not a bold block.
  At the bottom, a Filter
  field and a menu that opens upward (kinds, Running Only, hosts, Group
  By, Reset).
  Under Hosts, Online Only (off by default) leaves out the sections of
  hosts whose list failed (a red dot: asleep, off the tailnet, or no
  longer used) until it is read again; a host being connected still
  shows. A host that `babysit hosts` reports offline (Tailscale has the
  node offline, as a terminated machine still registered on the tailnet
  is) is not connected to at all: it shows offline (red dot, `offline`)
  at once, also at start, instead of connecting until a dial times out,
  and is connected to again once it is reported online. A host the user
  added is connected to whatever `babysit hosts` says. Active Only (off by default) leaves out the sections of hosts
  with no running session of a kind the filter shows, with their ended
  sessions; the query does not count, so a host stays while something
  runs there.
  The list shows "Loading sessions…" (tertiary) until every host has
  reported its running sessions; with Running Only off, "Loading ended
  sessions…" while the ended ones of the last six hours are still being
  read (once per host, when first shown).
- **Header**: the session title and one line of
  secondary text (host · kind · status; the id first when the session has
  a title). The status says how the connection is (reconnecting, an
  error, the session ended), then how old the transcript is and what a
  reconnect is doing; none of that goes in the transcript, except the
  session's exit, its last line. Renaming is in the session row's context menu.
- **Transcript**: the fonts above. The user's messages are on an accent-tinted band.
  Thinking is dim italic. A tool call is a one-line header (tool name,
  summary, links, status) that expands to its arguments and result on a
  click on its chevron or its tool name. The tool name stands out by a color, system purple, at the
  normal weight (`code`): not blue or the accent, which mean a link, as it
  is not one. The summary is plain text. The links a tool result carries
  (`details.links`, such as a babysit session's id) are accent text
  after the summary, separated by a quiet ` · `. They show collapsed or
  open, and a click on a link
  opens it and does not toggle the block. Only the chevron and the tool
  name are a button (the pointer cursor, a click or tap toggles the
  block); the rest of the header (the summary, the room beside it, the
  status) does nothing on a click, so reading or selecting it never
  toggles the block by accident. Other collapsibles follow the same rule
  with their header's leading label (a message's role, a raw record's
  type, the running children's summary line). The summary is cut before
  the links are.
  Collapsed, a block shows its header alone, with three exceptions: an
  `edit` its diff (always, as in pi), a `write` the first 10 lines of
  the content, a `bash` the last 5 lines of its output (also while it
  runs). Any other tool, built in (`read`, `grep`, `find`, `ls`) or not
  (`tool_search`, an extension's or an MCP server's, such as
  `get_search_content`), shows no lines of its result, unlike pi, which
  shows the first lines of most results: those are either the whole of a
  short result, leaving nothing for collapsing to hide, or the start of a
  long one (a fetched page), which says nothing without the rest. A
  failed call shows the first 10 lines of its result (why it failed),
  whatever the tool. Lines left out are named in quiet text,
  `... (N more lines)` below or, for `bash`, `... (N earlier lines)`
  above. So a running tool grows by a few lines at most, and the
  transcript does not jump. A call that states its purpose in a
  `description` argument, whatever the tool, shows that description as
  its summary and, collapsed, the header alone; its command, other
  arguments and result are in the body. Images in a
  result (e.g. `read` of a screenshot) show below the header even while it
  is collapsed, as in pi's TUI. Clicking an image opens a preview (the
  Luau component `ImagePreview`). On the
  Mac it is a sheet: the image as large as fits the window inside a
  margin (its aspect kept) over a dimmed backdrop; a trackpad's pinch
  zooms it about the pointer, up to 8x; a double click toggles 2.5x at
  that point (animated); a scroll moves it while zoomed in, never past its
  edges; a click outside the image closes it unless it is zoomed in. On
  iOS it is a viewer as in Photos: the image contained in the whole
  screen over black, with a round close button in the safe area's top
  right corner that a tap shows or hides. Two fingers zoom it about
  them and move it with them; past the fitted size or 8x, or past an
  edge, it gives way less and springs back on release, and released
  well below the fitted size (0.7x) it closes. One finger moves the
  zoomed image in any direction, coasting when thrown and stopping at
  the edges; at the fitted size it drags the image away, the backdrop
  fading as it goes: released far enough up or down, or thrown, the
  preview closes, else the image springs back. A double tap toggles
  2.5x at that point. Esc or the close button always closes it. On the Mac an image, and a file path a tool
  names, has Download in its context menu (the component `DownloadMenu`;
  to ~/Downloads, as Safari saves) and can be dragged out of the window to the Finder, where the
  file is downloaded from the session's host once it is dropped. A file
  path is underlined under the pointer (with the pointing hand), and a
  click downloads it and opens it with its default app when it is a
  document or media; anything else (an app, a script, an archive) is
  shown in the Finder, with a toast that says so. A file on this Mac is
  not copied: the click opens it, or shows it in the Finder, where it is.
  While a file downloads, its toast shows a progress bar, the percentage
  and the sizes ("12.3 MB / 48.0 MB"; only what has arrived when the
  host's babysit cannot tell the size). Downloads are marked
  as downloaded from the internet, as Safari marks them, so Gatekeeper
  checks them when they are opened. On iOS a tap on a file path
  downloads it into the app's temporary directory and previews it with
  Quick Look, whose share button saves or sends it; the copy is removed
  when the preview closes.
- **Read-only sessions look like the ones the app controls**: a pi
  session behind a wrapper or a shell has the same header (its kind reads
  `pi`), transcript, extension widgets, status line and dialog cards, each
  in the same place. Only the composer row is a note instead
  ("Read-only: the app writes only to pi sessions babysit runs directly
  (pi --mode rpc)."), drawn
  over the composer's row, which stays laid out but hidden, so nothing
  else moves whatever the text size; the queue has no `⌥↑` hint. A
  session the app started has the same note once it has ended (exited,
  killed or dead): "This session has ended.", with its transcript still
  readable. A session that runs keeps its composer and dialog controls
  working while it connects or reconnects, with a note that messages are
  sent once connected (Interrupt waits for the connection). Both are
  read from the end of the output, which is all a transcript shows (its
  earlier part loads on scrolling up, about 256 KiB of shown records at
  a time, leaving out the records it does not show when the host's
  babysit can). What differs on purpose: while a read-only transcript's
  window is replayed
  the view shows `loading history… N%` instead of a transcript scrolling
  by; a dialog's answer controls write, so a read-only session shows what
  the dialog offers and who answers instead (below).
- **Running children** of the open session (subagents and processes it
  started, by babysit's `parent`, on any host) are listed above the
  composer, all of them, oldest first, under a collapsible header
  counting them by kind ("4 agents, 1 process running") (open by default; the user's toggle is kept per session in
  `state.json`, after restarts too, the same on the Mac and iOS): kind icon, title (else the command) in the
  normal label color, the session id as a link (accent; without the `-xxxxxx` suffix pi-babysit adds to a name, as its tool links show it), the host when
  it is not the open session's, and how long it has run. Only the id is a link: clicking it opens the child on its own
  host, as the list keys it (Back returns). Ended ones leave the list.
- **Extension dialogs** sit in the transcript as pi's terminal interface
  shows them, without a card, in SF Pro (they are UI, not transcript
  text): an orange warning symbol while pi waits, the title and message,
  then the answer controls of pi's dialog: one push button per option,
  side by side and wrapping onto further lines like words (select), a
  text field with a default Submit button (input; editor, prefilled with
  the extension's text; Return submits, ⇧Return breaks the line), a
  default Confirm and a Deny button (confirm), and a Cancel push button
  on its own line below them. A click in the text field keeps the focus
  there (the composer does not take it back).
- **Extension notifications**: warnings (orange) and errors (red) are
  transcript lines; an info notification is a quiet line there that the
  next info notification replaces while nothing came after it, as pi's
  terminal interface shows its status messages (e.g. `/mcp`'s server
  list, or the sign-in URL of `/mcp login`). Once answered (or
  closed, or timed out) the controls go and a quiet line says how it
  ended. A session that cannot be answered here (read-only, or ended)
  shows the options or prefilled text instead, and how it ended; a
  read-only one adds "The session's owner answers this request." A session row
  whose session waits on a dialog has an orange dot at its end.
- **Composer**: a text field that grows with its text up to 8 lines, then
  scrolls, with no buttons: the keys send and interrupt. Its text not
  sent yet stays with its session: another session shows its own (empty
  at first), and going back gives the text back (while the app runs).
  During a run, messages sent steer it; pi queues them, and the
  composer lists them above it as pi's terminal interface does
  (`Steering: …`, `Follow-up: …`, then `↳ ⌥↑ to edit all queued
  messages`). Messages and dialog answers on their way (the outbox) are
  listed above the composer, oldest first, one row each: the text in
  secondary color, truncated to a line, its state below it in caption
  text (`waiting to send`, `sending…`, `sent`), or why it failed in red,
  and a Cancel push button at the end, the only one: nothing is retried
  by hand. What can go again goes on its own: a message pi refused
  while it compacts waits (`waiting to send again (…)`) and is sent
  again when the compaction ends. A row goes when pi takes the message,
  and pi's own user message takes its place in the transcript; Cancel
  puts a message back in the composer, before its text, where Return
  sends it again; when it may have been sent already (a try had no
  answer), a warning toast says so. Interrupting (Esc in the composer, or ⌘.) works as pi's Esc: the
  queued messages are taken back (`clear_queue`) before the run is
  aborted, so no new turn starts with them, and they return to the
  composer, before the text it holds, separated by blank lines, the
  cursor at the end. ⌥↑ takes them back the same way without
  interrupting. Return sends; ⇧Return and ⌥Return insert a line break; pasted
  text keeps its lines. Besides the standard macOS text keys it has the
  readline (Emacs) keys pi's terminal interface has: ⌃A / ⌃E line start /
  end, ⌃B / ⌃F and ⌥B / ⌥F a character / word back / forward, ⌃D delete
  forward, ⌃H delete back, ⌃K / ⌃U cut to the end / start of the line, ⌃W
  cut the word before the cursor, ⌃Y paste the text cut last. Every text
  field of the window has these keys.
- **Status line**: one line below the composer, in secondary small text
  (11 pt) with monospaced digits so it does not jitter, as pi's terminal
  interface's footer without its token totals and cache hit rate: the
  session's cost, context usage /
  window (orange over 70 %, red over 90 %, pi's thresholds), then the
  extensions' statuses (sorted by key, as pi orders them) and one-line
  widgets below the editor, after a quiet `·` (left); the model with its
  thinking level (right). The line keeps its place and height while the
  composer shows, even before pi reports anything, so updates never move
  the composer. Escape sequences in extension texts are not shown; OSC 8
  hyperlinks are links (accent color) that open on a click (a
  `babysit://open` link opens its session in the window, `local` being
  the host of the session that shows it; `http` and `https` links open
  with the system; a hyperlink of any other scheme, or whose target is
  not a URL, is plain text). A read-only session has the line in the same place, from the
  latest `get_session_stats` and `get_state` answers its output holds
  (its parent asks for them). Until pi has answered (a session just
  opened, a subagent whose output holds no answer yet), the line shows
  what the transcript tells: the context the latest assistant message
  used (as a percentage of the window once `get_state` gave it, else as
  tokens, `46k context`) and its model.

## Focus, selection and drops

- **The composer has focus** whenever an open, live pi session shows it
  and no sheet or layer (the image preview) is open: at launch, after opening a session,
  after sending, after a sheet closes and after a click outside text
  fields and controls (the transcript, its text, empty space). The Filter field, a
  sheet's field and a dialog's text field keep focus while the user is in them. A printable key
  typed while no text field has focus goes into the composer.
- **Text is selectable** as in a document: dragging over the transcript
  (messages, replies, thinking, tool headers, arguments, results, diffs,
  notices), the header's title and subtitle or a log selects it, a double
  click selects a word, and ⌘C copies it (the composer keeps focus). A
  drag on a tool header selects its text instead of expanding the block
  (also from the tool name, whose click toggles it), and a press on the
  header's text does not move the window. Sidebar rows and buttons stay controls: they are
  clicked, not selected from.
- **On iOS the selection is the system's own**: a long press selects a word
  under the loupe, a double tap a word, a triple tap the paragraph; the
  handles extend it, scrolling the page at its edge; the edit menu has
  Copy, Select All, Look Up, Translate and Share. A selection stays inside
  one message, reply or block. It shows no keyboard, holds the page still
  while a reply is written, and ends with a tap elsewhere. There is no menu
  without a selection. Under a sheet or a menu nothing can be selected.
- **Dropped files** (from Finder) onto the session pane go into the
  composer at the cursor as their absolute paths, separated by spaces and
  single-quoted for a shell when they contain spaces or shell characters,
  as pi's terminal interface receives them. Images are inserted the same
  way. The pane is tinted with the accent color while files are dragged
  over it. For a session on another host the local paths would mean
  nothing there, so the files are uploaded to that host first (`babysit
  put`, babysit 0.27.0 or later, into
  `~/.babysit/uploads/<session id>/`, numbered `name 2.ext` when the name
  is taken), one after the other in the background, with "Uploading
  NAME…" in a progress toast; then their paths on that host are
  inserted the same way, where they were dropped (at the cursor if the
  text changed meanwhile), with no toast: the paths say it worked.
  A folder is not uploaded, and a failed upload is not inserted: each
  is an error toast ("Couldn't upload NAME: …"; an older babysit:
  "the babysit on HOST cannot receive files: it needs babysit 0.27.0 or
  later"), and the other files are still inserted. Nothing is inserted
  once that session is no longer open (the toast lists the paths).

## Color

| Meaning | Color |
|---|---|
| Selection, running, links, the user's messages | Accent |
| Error, failed tool, session that ended with an error, context over 90 % | Red |
| Needs attention (pending dialog), warning, interrupted, context over 70 % | Orange |
| Edit diff | As GitHub shows one: the lines only the old text has on a faint red band with a red `-`, the lines only the new text has on green with a green `+`, the words that changed between a removed line and its added partner on a stronger band, lines both have as plain context |
| Code of a file (an edit's diff, a write's content, a read's result) and a tool call's arguments (JSON) | Xcode's default theme for the appearance: keywords, strings, comments, numbers, types and functions; in Markdown, headings as keywords, code as strings, quotes as comments and link targets in Xcode's URL color |
| Everything else | Label colors (primary, secondary, tertiary) |

## iOS (iPhone and iPad)

The iOS app has the same uses, principles and roles as the Mac app; only
the values of the roles and the shape of a few components differ, as
Apple's own apps differ between the platforms. It follows the iOS Human
Interface Guidelines and looks like Mail, Messages and Settings. Numbers
below are points at the default text size.

### Why the values differ

From the HIG (Accessibility, Typography):

| | Default control | Minimum control | Default text | Minimum text |
|---|---|---|---|---|
| iOS, iPadOS | 44 × 44 | 28 × 28 | 17 | 11 |
| macOS | 28 × 28 | 20 × 20 | 13 | 10 |

A finger needs larger targets than a pointer, there is no hover and no
right click, and the screen is read at a longer distance than its size
suggests.

### Text

Sizes come from Dynamic Type (`UIFont.preferredFont(forTextStyle:)`), so
they follow the user's text size setting; they are read again when the
app comes back to the foreground. The app's own Text Size setting (the
Settings sheet) scales them all: 85, 90, 100, 110, 120, 135 or 150 %,
100 % matching the system. The fonts are the system's SF Pro and an
embedded Noto Sans Mono unless the user chose others in the Settings
sheet (Font and Monospaced Font, as on the Mac). GPUI's iOS text system
loads no installed font, so the choices are the embedded families: Lato,
Noto Sans and Noto Sans Mono.

| Role | Used for | Mac | iOS text style (default size) |
|---|---|---|---|
| large title | (unused by the built-in UI) | 26 bold | Large Title, bold (34) |
| `title` | the header's title, a sheet's heading | 13 semibold | Body, semibold (17) |
| list row | a session's title and a host's section header in the list | 13 (`body`) | Body (17) |
| `body`, `secondary`, `error` | messages, replies, thinking, notices, dialogs | 13 | Body (17) |
| `headline` | (unused by the built-in UI) | 11 semibold, secondary | Footnote, semibold (13), secondary |
| `caption`, `tertiary`, `numeric` | subtitles, status line, quiet lines | 11 | Footnote (13) |
| `code`, `diff` | commands, results, diffs | 12 mono | Subheadline, mono (15) |
| `code_strong` | emphasized code (unused by the built-in UI) | 12 mono semibold | Subheadline, mono, bold (15) |
| raw record | a record shown as raw JSON | 11 mono | Footnote, mono (13) |

One type scale sets every text size, in the Mac's points: 26 (large
title), 13 (body), 12 (code) and 11 (caption). Each role is one of these
steps, the same on both platforms; nothing picks a size of its own. The
Mac takes the points (times its text size, ⌘+ / ⌘-); iOS takes the
Dynamic Type style of each step: Large Title, Body (17), Subheadline
(15) and Footnote (13), the steps Slack's iOS app uses (messages and
sidebar 17, code blocks 15, timestamps 13). So the content of a session (the user's messages,
replies, thinking, notices), the controls around it (buttons, the
composer, a tool call's row) and the list rows are all Body, as a chat
app such as Slack sets its messages and sidebar; secondary lines
(subtitles, the status line, timestamps) are a step below, and code
between the two. `code_strong` is bold on iOS, not semibold: the
embedded Noto Sans Mono has no semibold. The pop-up menus fall on the
same steps as the native iOS menu: items Body (17), section titles
Footnote (13). A host's
section header is set as the rows it heads (as Slack sets its sidebar
sections): the same size, weight and color, set apart by the collapse
chevron before its name, the connection dot after it, and the rows'
indent: a row's kind icon starts where the header's name does.
⌘+ / ⌘- do not exist on iOS. Instead the Settings sheet's Text Size
scales every role (the sizes above are at 100 %) on top of the system
setting, which keeps working: `−` and `+` step through 85, 90, 100, 110,
120, 135 and 150 %, each disabled at its end, and Reset (shown while not
at 100 %) matches the system again. It is the Mac's Settings sheet, the
same component, with the sizes in percent. Touch targets keep their
sizes. The value is kept in `settings.json` and applied before the first
frame.

### Color

The system's dynamic colors from UIKit, so light, dark and increased
contrast are the system's:

| Role | iOS |
|---|---|
| Content background | `systemBackground` at the elevated level (dark: #1C1C1E, a dark gray as the Mac's content, not black) |
| Sidebar (iPad), list on iPhone | the same; cards, sheets and menus one level up (dark: #2C2C2E) |
| Label, secondary, tertiary | `label`, `secondaryLabel`, `tertiaryLabel` |
| Separator | `separator` |
| Accent (tint) | `systemBlue` (iOS has no user accent color) |
| Red, orange, green, ... | `systemRed`, `systemOrange`, `systemGreen`, ... |
| Pressed row or button | `systemFill` |

The status bar's text follows the appearance (light on dark).

### Sizes

| Role | Mac | iOS |
|---|---|---|
| Tap / click target | as drawn (22 to 28) | at least 44 × 44, whatever is drawn |
| List row | 28 | at least 44 (title and, when present, a subtitle line: 60) |
| Bar (header, list title bar, bottom bar) | 52 / 40 | 44, plus the safe area |
| Side margin | 16 to 18 | 16 (iPhone), 20 (iPad) |
| Icon in a bar | 14 | 22 |
| Icon in a row | 15 | 20 |
| Corner radius: card, sheet | 10 | 12 (card), 10 (field), sheet: the system's |
| Gaps between items of a stack | 2 to 12 | the same |

Only the roles that differ get platform values; gaps inside a stack are
the same on both. The UI names the differing ones by role
(`margin`, `bar`) instead of numbers (see below).

### Components

- **Layout**: in a compact width (an iPhone, a narrow iPad window; a narrow
  window on the Mac too, see below) the session fills the screen and
  the list is a drawer: a swipe to the right from the leading edge slides
  it in from the left over the whole screen (280 ms), as in Slack.
  Opening a session or a swipe to the left on it closes it (UIKit's pan
  recognizer on the window, so the list still scrolls and its rows take
  taps). The open session's row is highlighted in the accent color, as on
  the Mac. While no session is shown, the drawer is open. iPad in
  a regular width shows both side by side, as the Mac does, with iOS
  values. On the Mac a button in the header (beside the window's buttons)
  shows the list, ⌘F shows it at the Filter, and a click on a session or Esc
  goes back to the session.
- **Stack navigation (iPhone)**: a session opened from within the one
  shown (a `babysit://open` link in the transcript, a tool's link, a
  child session's row) is a push, as in `UINavigationController`: its
  page slides in from the right with a shadow while the page left
  slides 30 % of the width to the left under it and dims. Back to the
  parent session (the button, ⌘[, the leading edge swipe) is a pop: the
  page shown slides out to the right over the parent's. 300 ms, ease-out; nothing takes
  a tap meanwhile. The page left is drawn from what it showed (its
  fields and menus as plain shapes). Opening a session from the list, and a regular width switch at once; so does
  everything when the system asks for reduced motion. Only the view
  moves: the engine is as without it.
- **List (the drawer on iPhone)**: a bar with the gear (tint) at the
  left and `+` (tint) at the right; no close button (a swipe to the left
  closes it) and no title under it. `+` opens the New Session sheet, the gear the Settings
  sheet (its bar: "Settings" centered, Done in tint; one row, Text
  Size, see Text). While there is no host, a short explanation and a
  one-line field (`ts://name`) with an Add button take the first one; the
  others are found through it. One section per host: its name as a section
  header (as the rows: Body) after the collapse chevron and
  before the connection dot; no
  button on the header. Rows: the kind icon (20, secondary), the title
  (Body) and at the trailing edge the busy dots while the session is
  busy (as on the Mac) and the attention dot. A tap opens
  the session; a pressed row turns `systemFill`. Finished sessions are
  dimmed. A row has no menu. At the bottom, the search field of iOS
  (36 high, rounded, magnifier, "Filter") and the filter menu button.
- **Navigation bar (session page, iPhone)**: 44 high. Leading, in tint:
  Back (⌘[), not the Mac's history: to the parent session, else (on iPhone) to
  the list, which slides in as the drawer. The leading edge swipe is
  Back too, on iPhone and iPad; in a regular width, where the list
  is beside the session, Back without a parent is disabled and the swipe
  does nothing. Trailing: nothing, or what plugins add (`session.header`) and
  a menu of their commands. Center, on the middle of the bar (the sides are as
  wide), cut where it meets them: the title (`title`: Body, semibold,
  one line) over the subtitle (host · status; `caption`: Footnote,
  secondary). iPad in a
  regular width keeps the Back button at the leading side. A process's views (Log, Screen) are a
  row of buttons under the bar. The view chosen last is the one every
  process opens with (one setting for all, in `state.json`), on the Mac
  too.
- **Menus** (`+`, filter): iOS pull-down menus,
  opened from their button and aligned with it (below it, or above it
  near the bottom): 250 wide, rows 44 high with Body text and an optional
  trailing icon, hairline separators between rows and an 8 high gap
  between groups, an opaque rounded panel (radius 13) with a soft
  shadow; a checked item has a checkmark in front. A tap outside closes
  the menu.
- **Composer**: as in Messages. A rounded text field on a fill (Body,
  grows to 8 lines) with a round send button (↑, white
  on tint, 30 drawn in a 44 target) at its trailing edge, shown when the
  field has text. During a run, sending steers it, as on the Mac, and a
  round stop button (■, the same look) before it interrupts the run, as
  Esc does on the Mac (there is no Esc on the on-screen keyboard); it
  shows while the run can be interrupted, with or without text in the
  field, and the send button stays last. Queued messages show above
  the field as on the Mac. The keyboard opens only when the field is
  tapped, not when a session opens.
- **Attaching**: the paperclip button before the field opens the app's
  menu (as an iOS pull-down menu, from where it was tapped) with two
  choices (the component `AttachMenu`). "Photo Library" opens PhotosUI's picker (images and videos,
  several at once; no permission prompt, since the picker runs outside
  the app): an image goes as JPEG (the system converts HEIC), a video as
  its movie file, unconverted, each copied into the app's temporary
  directory, named after the photo's suggested name (`IMG_0001.jpg`;
  `photo-1.jpg` / `video-1.mov` without one, `name 2.jpg` on a
  collision). "Files" opens UIKit's document picker (what the Files app
  shows). Both copies are uploaded as dropped files and removed once
  their upload ended. A cancelled picker attaches nothing; a photo that
  fails to load shows an error and the others still go. There is no
  camera capture (it would need a permission prompt).
- **Status line**: one line under the composer. The context usage comes
  first and is always shown, the most important number of a session:
  the percentage (`46%`, `numeric`: Footnote, as the rest of the line) and "context", gray, orange
  over 70 % and red over 90 % (pi's thresholds); the context in tokens
  while the window is not known yet. The model and thinking
  level follow on the trailing side in secondary Footnote. The cost
  (`$0.332`) follows the context usage; the token counts are left out.
- **Transcript**: as on the Mac, with the iOS text roles and the side
  margin. Every tool block starts closed, showing only its header (an
  edit's diff and the previews of results included); a tap opens it.
- **Sheets** (Hosts, New Session): a card on the grouped background
  over a dimmed page, with its own bar: Cancel or Done (tint) leading,
  the title centered (Headline), the action (Add, Start; tint) trailing.
  A select is an iOS pop-up button in a grouped row (48 high, rounded)
  with the up/down mark at its trailing edge. With a placeholder (New
  Session's Host and Agent) the placeholder is the row's label and the
  chosen option follows on the trailing side in secondary, as Calendar's
  Repeat; next to a label of its own (Settings' Font and Monospaced
  Font) the row is the field alone and the chosen option starts at its
  leading edge, as a field's text does. A tap opens the options as a
  menu, the chosen one checked.
- **Safe area**: content stays inside it; the bars' and the list's
  backgrounds extend under the status bar and the home indicator.

### Not on iOS

The iOS app is a limited edition: it watches sessions and talks to
them. Not on iOS: interrupting a run, a session's actions (Rename,
Stop), hover, right click, long press menus,
tooltips, ⌘ keys, resizing the sidebar, the app menu and the updater.

## UI vocabulary

The window is drawn by components in Luau ([plugins.md](plugins.md)). They name
roles for text styles (`title`, `body`, `secondary`, `code`, `diff`, ...),
surfaces (`card`, `band`, `accent_band`, `attention`, ...), button variants,
symbols and tints. Concrete fonts, colors and sizes live in
`crates/babysit-app/src/style.rs`, so every component stays consistent with this
design (a plugin may also give a color of its own). Gaps and paddings are numbers (points at the default text size,
which grow with the text; `px(n)` does not) where they are the same on
every platform; the ones that differ (side margins, bar heights) are named
by role (`margin`, `bar`), and `style.rs` gives each platform's value.
