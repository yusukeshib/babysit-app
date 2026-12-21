# Recorded Claude Code output (`claude-real-*.jsonl`)

stdout of Claude Code 2.1.352 (logged in with a subscription, so
`apiKeySource` is `none`), recorded on 2026-12-18 with

    claude -p --input-format stream-json --output-format stream-json --verbose \
      --model haiku --allowedTools Bash [--replay-user-messages]

driven by a script that wrote the user messages and `control_request`
interrupts to stdin. Sanitized: home paths replaced with `/home/user`, the
working directory with `/home/user/proj`, and `init`'s lists of the
recording machine's plugins, MCP servers, skills, agents and slash commands
emptied. Everything else (ids, usage, costs, order) is as Claude printed it.

- `claude-real-plain.jsonl`: without `--replay-user-messages` (no prompt is
  printed). Task 1 a plain answer; task 2 a Bash call (`sleep 4; ls`) with a
  message written while it ran; task 3 a Bash call (`sleep 30`) interrupted;
  task 4 a plain answer; stdin closed.
- `claude-real-replay.jsonl`: the same with `--replay-user-messages`, and an
  interrupt while idle at the end (only its `control_response` follows).
- `claude-real-queued-interrupt.jsonl`: with `--replay-user-messages`; a
  message written while a tool ran, then an interrupt: the message was not
  taken back and started the next turn by itself.

`claude-real-model-settings.jsonl` is the `control_response` lines of Claude
Code 2.1.353, recorded on 2026-12-21 with `--model sonnet
--replay-user-messages` and these control requests written to stdin:
`initialize` (`a1`), `get_settings` (`g1`), `set_model {model: "haiku"}`
(`m1`), `apply_flag_settings {settings: {effortLevel: "low"}}` (`e1`),
`get_settings` (`g2`), then a prompt and `get_settings` while its turn ran
(`g3`). Trimmed: `initialize`'s answer keeps only its `models` and of them
only `default`, `opus` and `haiku`; `get_settings`' keeps only
`applied.model` and `applied.effort`. The rest is as Claude printed it.
