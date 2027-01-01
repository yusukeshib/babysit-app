//! The text and icons that Rust may show, each with its reason.

/// Text or icons allowed in a function.
pub struct Allowed {
    /// Under `crates/`.
    pub file: &'static str,
    /// As the test names it (`Type::name`, or `name`); [`ANY`] for the file.
    pub function: &'static str,
    /// What it shows, as in the source (`{name} not sent`), or [`ANY`]:
    /// for errors, whose words change with what failed.
    pub shows: &'static [&'static str],
    pub why: &'static str,
}

pub const ANY: &str = "*";

const FALLBACK: &str = "shown when Luau fails, so it cannot come from there";
const OS_MENU: &str = "a standard item or name of macOS";
const SYMBOLS: &str = "the drawings of the symbols that components name";
const ACTION_ERROR: &str = "why an action failed or cannot run; the CLI prints the same";
const PLUGIN_MISTAKE: &str = "an internal error, or a mistake of a plugin";
const UNSENT: &str = "why a prompt or an answer was not sent, an error";
const APP_FILES: &str = "what is wrong with the app's own files";
const READ_ERROR: &str = "what is wrong with a connection, or output that could not be read";
const PLUGIN_ERROR: &str = "reports a plugin that fails";
const CLI: &str = "output of the command line";
/// The `*_text` fields of `$` and the like: a component says it on the
/// screen, from the facts beside it.
const PLAIN: &str = "plain words for older plugins and the CLI; a component says it on the screen";
const DEFAULT: &str = "the default of a prop, which a component can set";
const NUMBER: &str = "how a number is written, which stays in Rust";
/// Luau's; remove these entries with the text.
const TO_MOVE: &str = "should move to Luau: no pull request does yet";

const fn allow(
    file: &'static str,
    function: &'static str,
    shows: &'static [&'static str],
    why: &'static str,
) -> Allowed {
    Allowed {
        file,
        function,
        shows,
        why,
    }
}

#[rustfmt::skip]
pub const ALLOWED: &[Allowed] = &[
    // The fallback UI.
    allow("babysit-app/src/interpret.rs", "unsupported", &["unsupported: {type_name} ({reason})"], FALLBACK),
    allow("babysit-app/src/interpret.rs", "unknown_item", &["item", "{kind} (unknown kind)"], FALLBACK),
    allow("babysit-app/src/window.rs", "WindowView::compose", &["Babysit", "Babysit — {} on {}"], FALLBACK),

    // The system's menus.
    allow("babysit-app/src/window/keys.rs", "set_menus", &["Babysit", "Window"], OS_MENU),
    allow("babysit-app/src/window/keys.rs", "app_items", &["Services", "Hide Babysit", "Hide Others", "Show All", "Quit Babysit"], OS_MENU),
    allow("babysit-app/src/window/keys.rs", "system_items", &["Undo", "Redo", "Cut", "Copy", "Paste", "Select All", "Minimize", "Zoom"], OS_MENU),

    // Primitives.
    allow("babysit-app/src/interpret.rs", "symbol_icon", &[ANY], SYMBOLS),
    allow("babysit-app/src/interpret.rs", "render_shown", &["Symbol::Spinner", "data(crate::busy::FRAMES[at])"], "the animated symbols `spinner` and `busy`, which a component names"),
    allow("babysit-app/src/interpret.rs", "text_with", &["{first} …"], "the sign that `truncate` cut a text"),

    // Errors.
    allow("babysit-app/src/window/actions.rs", "WindowView::send_action", &[ANY], PLUGIN_MISTAKE),
    allow("babysit-app/src/window/actions.rs", "WindowView::run_local", &[ANY], PLUGIN_MISTAKE),
    allow("babysit-app/src/window/actions.rs", "WindowView::open_target", &[ANY], PLUGIN_MISTAKE),
    allow("babysit-app/src/window/actions.rs", "WindowView::send_prompt", &[ANY], PLUGIN_MISTAKE),
    allow("babysit-app/src/window/downloads.rs", "WindowView::save_download", &[ANY], PLUGIN_MISTAKE),
    allow("babysit-app/src/window/editing.rs", "WindowView::attach_from", &[ANY], PLUGIN_MISTAKE),
    allow("babysit-app/src/window/editing.rs", "WindowView::upload_dropped", &[ANY], PLUGIN_MISTAKE),
    allow("babysit-app/src/window/lists.rs", "WindowView::scroll_to_end", &[ANY], PLUGIN_MISTAKE),
    allow("babysit-app-core/src/engine/guard.rs", "Engine::overtakes_outbox_now", &[ANY], ACTION_ERROR),
    allow("babysit-app-core/src/engine/guard.rs", "Engine::live_refusal_as", &[ANY], ACTION_ERROR),
    allow("babysit-app-core/src/engine/open.rs", "Engine::connect_as", &[ANY], ACTION_ERROR),
    allow("babysit-app-core/src/engine/open.rs", "Engine::load_earlier", &[ANY], ACTION_ERROR),
    allow("babysit-app-core/src/engine/open.rs", "Engine::load_earlier_log", &[ANY], ACTION_ERROR),
    allow("babysit-app-core/src/engine/open.rs", "Engine::set_model", &[ANY], ACTION_ERROR),
    allow("babysit-app-core/src/engine/open.rs", "Engine::set_thinking", &[ANY], ACTION_ERROR),
    allow("babysit-app-core/src/engine/open.rs", "Engine::answer_dialog", &[ANY], ACTION_ERROR),
    allow("babysit-app-core/src/engine/open.rs", "Engine::submit", &[ANY], ACTION_ERROR),
    allow("babysit-app-core/src/engine/open.rs", "Engine::take_queue", &[ANY], ACTION_ERROR),
    allow("babysit-app-core/src/engine/open.rs", "Engine::sending", &[ANY], ACTION_ERROR),
    allow("babysit-app-core/src/engine/outbox.rs", "Engine::send_prompt", &[ANY], ACTION_ERROR),
    allow("babysit-app-core/src/agent/request.rs", "Answer::expected", &[ANY], ACTION_ERROR),
    allow("babysit-app-core/src/ui/action.rs", "ActionProp::invalid_reason", &[ANY], PLUGIN_MISTAKE),
    allow("babysit-app-core/src/engine/list.rs", "read_state", &[ANY], APP_FILES),
    allow("babysit-app-core/src/filter.rs", "unknown_keys", &[ANY], APP_FILES),
    allow("babysit-app-core/src/engine/store.rs", "Store::open", &[ANY], APP_FILES),
    allow("babysit-app-core/src/engine/store.rs", "Engine::restore_stored", &[ANY], APP_FILES),
    allow("babysit-app-core/src/engine/store.rs", "Engine::store_failed", &[ANY], APP_FILES),
    allow("babysit-app-core/src/engine/store.rs", "writer_stopped", &[ANY], APP_FILES),
    allow("babysit-app-core/src/driver.rs", "rest_unread", &[ANY], READ_ERROR),
    allow("babysit-app-core/src/pi/sync.rs", "Lines::send_window", &[ANY], READ_ERROR),
    allow("babysit-app-core/src/pi/sync.rs", "Opening::on_event", &[ANY], READ_ERROR),
    allow("babysit-app-core/src/pi/sync.rs", "resume_refused", &[ANY], READ_ERROR),
    allow("babysit-app-core/src/pi/sync.rs", "drive", &[ANY], READ_ERROR),
    allow("babysit-app-core/src/ui/script.rs", ANY, &[ANY], PLUGIN_ERROR),
    allow("babysit-app-core/src/ui/script/saved.rs", "Saved::write", &[ANY], PLUGIN_ERROR),
    allow("babysit-app-core/src/engine/outbox.rs", "restore_entry", &[ANY], UNSENT),
    allow("babysit-app-core/src/engine/outbox.rs", "Engine::next_job", &[ANY], UNSENT),
    allow("babysit-app-core/src/engine/outbox.rs", "Engine::outbox_rows_changed", &[ANY], UNSENT),
    allow("babysit-app-core/src/engine/outbox.rs", "untracked", &[ANY], UNSENT),
    allow("babysit-app-core/src/engine/outbox.rs", "row_gone", &[ANY], UNSENT),
    allow("babysit-app-core/src/engine/outbox.rs", "Engine::outbox_exited", &[ANY], UNSENT),
    allow("babysit-app-core/src/engine/outbox.rs", "Engine::answer_refused", &[ANY], UNSENT),
    allow("babysit-app-core/src/engine/outbox.rs", "Engine::settle", &[ANY], UNSENT),
    allow("babysit-app-core/src/engine/outbox.rs", "Engine::wait_until_idle", &[ANY], UNSENT),
    allow("babysit-app-core/src/engine/outbox.rs", "Engine::outbox_response", &[ANY], UNSENT),
    allow("babysit-app-core/src/engine/outbox.rs", "Engine::pump_live", &[ANY], UNSENT),

    // The command line.
    allow("babysit-app/src/cli/connect.rs", "actor_of", &[ANY], CLI),

    // Words and symbols that a component can replace.
    allow("babysit-app/src/interpret.rs", "collapsible", &["Symbol::ChevronDown", "Symbol::ChevronRight"], DEFAULT),
    allow("babysit-app/src/interpret.rs", "popup_row", &["data(CHEVRONS_UP_DOWN_SVG)"], DEFAULT),
    allow("babysit-app/src/interpret.rs", "render_shown", &["Symbol::Search"], DEFAULT),
    allow("babysit-app/src/interpret.rs", "toast", &["Close", "data(CLOSE_SVG)"], DEFAULT),
    allow("babysit-app/src/menu.rs", "Search::default", &["Symbol::Search"], DEFAULT),
    allow("babysit-app/src/menu.rs", "ContextMenuState::all_rows", &["Symbol::Check"], DEFAULT),
    allow("babysit-app/src/desktop.rs", "run_window", &["Babysit"], "the window's title until `WindowTitle` says it"),
    allow("babysit-app-core/src/engine/data.rs", "Started::text", &["a session", "starting {} on {host}…", "stopping {} on {host}…", "connecting to {host}…"], PLAIN),
    allow("babysit-app-core/src/engine/data.rs", "Engine::deck_value", &["list {}"], PLAIN),
    allow("babysit-app-core/src/engine/stale.rs", "updated_text", &["updated {}"], PLAIN),
    allow("babysit-app-core/src/engine/stale.rs", "ago", &["just now", "{} min ago", "{} h ago", "{} d ago"], PLAIN),
    allow("babysit-app-core/src/engine/data.rs", "stop_label", &["Stop", "Confirm Stop"], PLAIN),
    allow("babysit-app-core/src/engine/outbox.rs", "Engine::outbox_item", &["waiting for the session to be opened (its babysit has no keyed send)", "waiting for the connection", "waiting to send again ({why})", "waiting to send (last try: {why})", "waiting to send", "sending… (cancel requested)", "sending…", "sent: it could not be cancelled"], PLAIN),
    allow("babysit-app-core/src/sessions.rs", "host_name", &["This Mac"], PLAIN),
    allow("babysit-app-core/src/driver.rs", "exit_text", &[", exit code {c}"], PLAIN),
    allow("babysit-app-core/src/transcript/data.rs", "cap_lines", &["…", "\n… ({} more lines)"], PLAIN),
    allow("babysit-app-core/src/transcript/request.rs", "Ended::plain", &["confirmed: {yes}", "answered: {v}", "timed out"], PLAIN),
    allow("babysit-app-core/src/agent/status.rs", "StatsData::compose", &["{} context{suffix}"], PLAIN),
    allow("babysit-app-core/src/claude/reducer.rs", "ClaudeState::stats_data", &["{model_text} • {e}"], PLAIN),
    allow("babysit-app-core/src/pi/state.rs", "PiState::model_settings", &["thinking off"], PLAIN),
    allow("babysit-app-core/src/pi/state.rs", "Queue::data", &["Steering: {}", "Follow-up: {}"], PLAIN),
    allow("babysit-app-core/src/pi/stats.rs", "data", &["{id} • thinking off", "{id} • {level}"], PLAIN),
    allow("babysit-app-core/src/filter.rs", "Filter::data", &["{} hosts"], PLAIN),
    allow("babysit-app-core/src/agent/status.rs", "format_tokens", &["{}M"], NUMBER),
    allow("babysit-app-core/src/sessions.rs", "duration_text", &["{h}h {m:02}m", "{m}m {s:02}s"], NUMBER),
    allow("babysit-app-core/src/transcript/data.rs", "format_duration", &["{ms} ms", "{:.1} s"], NUMBER),
    allow("babysit-app-core/src/ui/data.rs", "text_size_data", &["{size} pt"], NUMBER),

    // No pull request moves this yet.
    allow("babysit-app-core/src/transcript/data.rs", "result_content_text", &["[image {mime_type}]"], TO_MOVE),
    allow("babysit-app-core/src/ui/data.rs", "SettingsData::new", &["System Font"], PLAIN),
];
