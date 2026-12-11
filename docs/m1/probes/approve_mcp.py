#!/usr/bin/env python3
"""Minimal stdio MCP server: tool `approve` for claude --permission-prompt-tool.
Env: PROBE_LOG (file), PROBE_DELAY (seconds), PROBE_DECISION (allow|deny)."""
import json, os, sys, time
LOG = os.environ.get("PROBE_LOG", "/dev/stderr")
def log(o):
    with open(LOG, "a") as f: f.write(json.dumps({"t": round(time.time(),1), **o}) + "\n")
def send(o): sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
for line in sys.stdin:
    try: m = json.loads(line)
    except Exception: continue
    mid, meth = m.get("id"), m.get("method")
    log({"recv": meth, "params": m.get("params")})
    if meth == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion": m["params"].get("protocolVersion","2025-06-18"),
              "capabilities":{"tools":{}},"serverInfo":{"name":"herdprobe","version":"0"}}})
    elif meth == "tools/list":
        send({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"approve","description":"Permission prompt",
              "inputSchema":{"type":"object","properties":{"tool_name":{"type":"string"},"input":{"type":"object"},"tool_use_id":{"type":"string"}}}}]}})
    elif meth == "tools/call":
        delay = float(os.environ.get("PROBE_DELAY","0")); time.sleep(delay)
        dec = os.environ.get("PROBE_DECISION","allow")
        body = {"behavior":"allow"} if dec=="allow" else {"behavior":"deny","message":"herd probe: user denied"}
        log({"reply_after_s": delay, "decision": body})
        send({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"text","text":json.dumps(body)}]}})
    elif mid is not None:
        send({"jsonrpc":"2.0","id":mid,"result":{}})
