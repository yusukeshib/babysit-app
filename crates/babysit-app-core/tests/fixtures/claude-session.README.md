# claude-session.jsonl

Hand-written, not captured: `claude` was not available when it was made.
It follows Claude Code's documented headless stream-json output
(`claude -p --input-format stream-json --output-format stream-json
--verbose --replay-user-messages`): `system`/`init` at the start of each
turn, the replayed prompt (`user`, `isReplay: true`), `assistant` lines of
one content block each (several sharing a `message.id`), `user` lines with
`tool_result` blocks, and one `result` per turn. It also has a
`rate_limit_event`, a `stream_event` (partial messages), a `system` line of
another subtype, and a turn that ends with an error result
(`error_max_turns`) while a tool still runs.

Field values (ids, usage, costs) are made up. Replace it with a capture
from a real CLI when one is available; the reducer tests in
`src/claude/reducer/tests.rs` name what they rely on.
