#!/usr/bin/env python3
"""A fake `claude -p --input-format stream-json --output-format stream-json`
for integration tests.

Written from Claude Code's documented headless stream-json format, not from
a capture (no `claude` was available): it reads user messages from stdin,
one JSON object per line, and answers each as one turn:

- `system` / `init` (with `model`, `session_id`, `tools`, `cwd`,
  `permissionMode`, `claude_code_version`), as at the start of every turn;
- the user message again (`isReplay: true`) when started with
  `--replay-user-messages`;
- an assistant message "echo: <text>" in two lines sharing a `message.id`
  (a thinking block, then a text block);
- for a text starting with "/tool ", first a `tool_use` of `Bash` with the
  rest as its command, and a `user` line with its `tool_result`;
- a `rate_limit_event` (the app leaves it out);
- `result` (`success`, the running `total_cost_usd`).

A line that is not JSON, or not a user message, gets an error `result`.
"""
import json
import sys
import uuid

session_id = str(uuid.uuid4())
replay = "--replay-user-messages" in sys.argv
cost = 0.0
turn = 0


def out(record):
    record.setdefault("session_id", session_id)
    record.setdefault("uuid", str(uuid.uuid4()))
    sys.stdout.write(json.dumps(record) + "\n")
    sys.stdout.flush()


def assistant(msg_id, block):
    out({"type": "assistant", "parent_tool_use_id": None,
         "message": {"id": msg_id, "type": "message", "role": "assistant",
                     "model": "fake-claude-model", "content": [block],
                     "stop_reason": None, "stop_sequence": None,
                     "usage": {"input_tokens": 1, "output_tokens": 1}}})


def text_of(message):
    content = message.get("content")
    if isinstance(content, str):
        return content
    return "\n\n".join(b.get("text", "") for b in content or [] if b.get("type") == "text")


while True:
    line = sys.stdin.readline()
    if not line:
        break
    if not line.strip():
        continue
    turn += 1
    out({"type": "system", "subtype": "init", "cwd": "/", "tools": ["Bash"],
         "mcp_servers": [], "model": "fake-claude-model", "permissionMode": "default",
         "apiKeySource": "none", "claude_code_version": "0.0.0-fake"})
    try:
        msg = json.loads(line)
        if msg.get("type") != "user":
            raise ValueError("not a user message")
    except ValueError as e:
        out({"type": "result", "subtype": "error_during_execution", "is_error": True,
             "duration_ms": 1, "num_turns": 0, "total_cost_usd": cost,
             "errors": ["bad input: %s" % e]})
        continue
    if replay:
        echoed = dict(msg)
        echoed["isReplay"] = True
        echoed["parent_tool_use_id"] = None
        out(echoed)
    text = text_of(msg["message"])
    if text.startswith("/tool "):
        tool_id = "toolu_%d" % turn
        assistant("msg_%d_tool" % turn, {"type": "tool_use", "id": tool_id, "name": "Bash",
                                         "input": {"command": text[6:]}})
        out({"type": "user", "parent_tool_use_id": None,
             "message": {"role": "user", "content": [
                 {"type": "tool_result", "tool_use_id": tool_id,
                  "content": "ran: " + text[6:], "is_error": False}]}})
    msg_id = "msg_%d" % turn
    assistant(msg_id, {"type": "thinking", "thinking": "thinking about " + text, "signature": "x"})
    assistant(msg_id, {"type": "text", "text": "echo: " + text})
    out({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed"}})
    cost += 0.01
    out({"type": "result", "subtype": "success", "is_error": False, "duration_ms": 5,
         "duration_api_ms": 4, "num_turns": 1, "result": "echo: " + text,
         "total_cost_usd": cost, "usage": {"input_tokens": 1, "output_tokens": 1},
         "permission_denials": []})
