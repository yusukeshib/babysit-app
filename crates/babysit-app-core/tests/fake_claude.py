#!/usr/bin/env python3
"""A fake `claude -p --input-format stream-json --output-format stream-json`
for integration tests.

Shaped after Claude Code 2.1.352's real output (the recordings in
`tests/fixtures/claude-real-*.jsonl`): it reads user messages and control
requests from stdin, one JSON object per line, and answers each message as
one turn:

- at start, a `SessionStart` hook: `system` / `hook_started` and a
  successful `hook_response`;
- `system` / `init` (with `model`, `session_id`, `tools`, `cwd`,
  `permissionMode`, `apiKeySource: "none"`, `claude_code_version`), at
  the start of every turn;
- the user message again (`isReplay: true`) when started with
  `--replay-user-messages`;
- for a text starting with "/tool ", first a `tool_use` of `Bash` with the
  rest as its command, and a `user` line with its `tool_result`; for
  "/slow N", a `tool_use` that runs N seconds;
- an assistant message "echo: <text>" in two lines sharing a `message.id`
  (a thinking block, then a text block), each with `usage`;
- a `rate_limit_event` with status `allowed` (a gray row in the app);
- `result` (`success`, the running `total_cost_usd`, `modelUsage` with
  the model's `contextWindow`).

A `control_request` `interrupt` answers at once with a success
`control_response`; while a slow tool runs it also ends the turn as the
real CLI does: the tool's `tool_result` with `is_error`, the user text
`[Request interrupted by user for tool use]` and an
`error_during_execution` result with `terminal_reason: aborted_tools`.
A message written while a tool runs waits for the next turn.

A line that is not JSON, or not a user message, gets an error `result`.
"""
import json
import queue
import sys
import threading
import uuid

session_id = str(uuid.uuid4())
replay = "--replay-user-messages" in sys.argv
cost = 0.0
turn = 0
MODEL = "fake-claude-model"
lines = queue.Queue()
waiting = []


def out(record):
    record.setdefault("session_id", session_id)
    record.setdefault("uuid", str(uuid.uuid4()))
    sys.stdout.write(json.dumps(record) + "\n")
    sys.stdout.flush()


def read():
    for line in sys.stdin:
        lines.put(line)
    lines.put(None)


def control(msg):
    """Answers a control request; True for an interrupt."""
    out({"type": "control_response", "response": {
        "subtype": "success", "request_id": msg.get("request_id"),
        "response": {"still_queued": []}}})
    return msg.get("request", {}).get("subtype") == "interrupt"


def parse(line):
    try:
        return json.loads(line)
    except ValueError:
        return None


def assistant(msg_id, block):
    out({"type": "assistant", "parent_tool_use_id": None,
         "message": {"id": msg_id, "type": "message", "role": "assistant",
                     "model": MODEL, "content": [block],
                     "stop_reason": None, "stop_sequence": None,
                     "usage": {"input_tokens": 1, "cache_creation_input_tokens": 0,
                               "cache_read_input_tokens": 1000, "output_tokens": 1}}})


def result(**fields):
    record = {"type": "result", "duration_ms": 5, "duration_api_ms": 4, "num_turns": 1,
              "total_cost_usd": cost, "usage": {"input_tokens": 1, "output_tokens": 1},
              "modelUsage": {MODEL: {"inputTokens": 1, "outputTokens": 1,
                                     "contextWindow": 200000, "costUSD": cost}},
              "permission_denials": []}
    record.update(fields)
    out(record)


def text_of(message):
    content = message.get("content")
    if isinstance(content, str):
        return content
    return "\n\n".join(b.get("text", "") for b in content or [] if b.get("type") == "text")


def slow(seconds, tool_id):
    """Waits `seconds` for an interrupt; True when interrupted."""
    import time
    end = time.time() + seconds
    while True:
        left = end - time.time()
        if left <= 0:
            return False
        try:
            line = lines.get(timeout=left)
        except queue.Empty:
            return False
        if line is None:
            lines.put(None)
            return False
        msg = parse(line)
        if isinstance(msg, dict) and msg.get("type") == "control_request":
            if control(msg):
                return True
        elif line.strip():
            waiting.append(line)


threading.Thread(target=read, daemon=True).start()
hook = str(uuid.uuid4())
out({"type": "system", "subtype": "hook_started", "hook_id": hook,
     "hook_name": "SessionStart:startup", "hook_event": "SessionStart"})
out({"type": "system", "subtype": "hook_response", "hook_id": hook,
     "hook_name": "SessionStart:startup", "hook_event": "SessionStart", "output": "",
     "stdout": "", "stderr": "", "exit_code": 0, "outcome": "success"})

while True:
    line = waiting.pop(0) if waiting else lines.get()
    if line is None:
        break
    if not line.strip():
        continue
    msg = parse(line)
    if isinstance(msg, dict) and msg.get("type") == "control_request":
        control(msg)
        continue
    turn += 1
    out({"type": "system", "subtype": "init", "cwd": "/", "tools": ["Bash"],
         "mcp_servers": [], "model": MODEL, "permissionMode": "default",
         "apiKeySource": "none", "claude_code_version": "0.0.0-fake"})
    if not isinstance(msg, dict) or msg.get("type") != "user":
        result(subtype="error_during_execution", is_error=True, num_turns=0,
               errors=["bad input: not a user message"])
        continue
    if replay:
        echoed = dict(msg)
        echoed["isReplay"] = True
        echoed["parent_tool_use_id"] = None
        out(echoed)
    text = text_of(msg["message"])
    if text.startswith("/tool ") or text.startswith("/slow "):
        tool_id = "toolu_%d" % turn
        command = text[6:] if text.startswith("/tool ") else "sleep " + text[6:]
        assistant("msg_%d_tool" % turn, {"type": "tool_use", "id": tool_id, "name": "Bash",
                                         "input": {"command": command}})
        if text.startswith("/slow ") and slow(float(text[6:]), tool_id):
            out({"type": "user", "parent_tool_use_id": None,
                 "message": {"role": "user", "content": [
                     {"type": "tool_result", "tool_use_id": tool_id,
                      "content": "Interrupted by user", "is_error": True}]}})
            out({"type": "user", "parent_tool_use_id": None,
                 "message": {"role": "user", "content": [
                     {"type": "text", "text": "[Request interrupted by user for tool use]"}]}})
            cost += 0.01
            result(subtype="error_during_execution", is_error=True,
                   terminal_reason="aborted_tools",
                   errors=["[ede_diagnostic] result_type=user last_content_type=n/a "
                           "stop_reason=tool_use"])
            continue
        out({"type": "user", "parent_tool_use_id": None,
             "message": {"role": "user", "content": [
                 {"type": "tool_result", "tool_use_id": tool_id,
                  "content": "ran: " + command, "is_error": False}]}})
    msg_id = "msg_%d" % turn
    assistant(msg_id, {"type": "thinking", "thinking": "thinking about " + text, "signature": "x"})
    assistant(msg_id, {"type": "text", "text": "echo: " + text})
    out({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed"}})
    cost += 0.01
    result(subtype="success", is_error=False, result="echo: " + text)
