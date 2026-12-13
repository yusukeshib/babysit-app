#!/usr/bin/env python3
"""A fake `pi --mode rpc` for integration tests.

Answers get_state / get_messages / get_session_stats / abort, and echoes each prompt as a short
streamed assistant reply ("echo: <message>"). Writes one stderr line at start
(babysit merges stderr into the session output, as with real pi).

The prompt "/ask <method>..." starts a run that asks one extension dialog per
method (select, confirm, input, editor) with ids "ask-<method>-<n>", as an
extension would: an `extension_ui_response` for one of them gets no response
(as with pi) but a `fake_answer` record with the response as received; once
all are answered the run settles.

The prompt "/big <n>" adds a user message of n bytes to the conversation
without a run (so every `get_messages` response, one line, is that large).

The prompt "/lines <n>" prints n user `message_end` records ("line <i>"),
without a run: a long output.
"""
import json
import sys
import time

messages = []
streaming = False
# Dialogs waiting for their extension_ui_response: id -> method.
pending = {}


def out(record):
    sys.stdout.write(json.dumps(record) + "\n")
    sys.stdout.flush()


def respond(cmd, data=None, success=True):
    r = {"type": "response", "command": cmd.get("type"), "success": success}
    if "id" in cmd:
        r["id"] = cmd["id"]
    if data is not None:
        r["data"] = data
    out(r)


sys.stderr.write("fake-pi: ready\n")
sys.stderr.flush()

while True:
    line = sys.stdin.readline()
    if not line:
        break
    try:
        cmd = json.loads(line)
    except ValueError:
        out({"type": "response", "command": "parse", "success": False, "error": "bad json"})
        continue
    t = cmd.get("type")
    if t == "get_state":
        respond(cmd, {"isStreaming": streaming, "sessionId": "fake", "messageCount": len(messages)})
    elif t == "get_messages":
        respond(cmd, {"messages": messages})
    elif t == "get_session_stats":
        n = len(messages)
        respond(cmd, {"sessionId": "fake", "totalMessages": n,
                      "tokens": {"input": 1000 * n, "output": 100 * n, "cacheRead": 0, "cacheWrite": 0,
                                 "total": 1100 * n},
                      "cost": 0.001 * n,
                      "contextUsage": {"tokens": 1100 * n, "contextWindow": 200000, "percent": 0.55 * n}})
    elif t == "abort":
        respond(cmd)
    elif t == "extension_ui_response":
        method = pending.pop(cmd.get("id"), None)
        if method is not None:
            out({"type": "fake_answer", "method": method, "response": cmd})
            if not pending and streaming:
                streaming = False
                out({"type": "agent_end", "messages": [], "willRetry": False})
                out({"type": "agent_settled", "aborted": False})
    elif t == "prompt" and cmd.get("message", "").startswith("/big "):
        respond(cmd, {"disposition": "handled"})
        size = int(cmd["message"].split()[1])
        messages.append({"role": "user", "content": [{"type": "text", "text": "b" * size}],
                         "timestamp": 0})
    elif t == "prompt" and cmd.get("message", "").startswith("/lines "):
        respond(cmd, {"disposition": "handled"})
        for i in range(int(cmd["message"].split()[1])):
            text = "line %05d %s" % (i, "x" * 80)
            out({"type": "message_end", "message": {"role": "user",
                 "content": [{"type": "text", "text": text}], "timestamp": 0}})
    elif t == "prompt" and cmd.get("message", "").startswith("/ask "):
        respond(cmd, {"disposition": "started"})
        streaming = True
        out({"type": "agent_start"})
        for i, method in enumerate(cmd["message"].split()[1:]):
            rid = "ask-%s-%d" % (method, i)
            request = {"type": "extension_ui_request", "id": rid, "method": method,
                       "title": method + "?"}
            if method == "select":
                request["options"] = ["Allow", "Block"]
            elif method == "input":
                request["placeholder"] = "name"
            elif method == "editor":
                request["prefill"] = "draft"
            pending[rid] = method
            out(request)
    elif t == "prompt":
        text = cmd.get("message", "")
        respond(cmd, {"disposition": "started"})
        streaming = True
        out({"type": "agent_start"})
        user = {"role": "user", "content": [{"type": "text", "text": text}], "timestamp": 0}
        out({"type": "message_start", "message": user})
        out({"type": "message_end", "message": user})
        messages.append(user)
        out({"type": "message_start", "message": {"role": "assistant", "content": [], "stopReason": "pending"}})
        out({"type": "message_update", "assistantMessageEvent": {"type": "text_start", "contentIndex": 0}})
        reply = "echo: " + text
        for i in range(0, len(reply), 3):
            time.sleep(0.05)
            out({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": reply[i:i + 3]}})
        out({"type": "message_update", "assistantMessageEvent": {"type": "text_end", "contentIndex": 0, "content": reply}})
        assistant = {"role": "assistant", "content": [{"type": "text", "text": reply}], "stopReason": "stop", "timestamp": 0}
        out({"type": "message_end", "message": assistant})
        messages.append(assistant)
        out({"type": "agent_end", "messages": [user, assistant], "willRetry": False})
        streaming = False
        out({"type": "agent_settled", "aborted": False})
    else:
        respond(cmd, success=False)
