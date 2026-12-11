#!/usr/bin/env python3
"""JSON-RPC client probe for `codex app-server` (modelled on docs/m1/probes/acp_probe.py).

Args: cwd prompt. Env:
  LOG       file every message is written to (one JSON object per line); required
  DECISION  answer to approval requests: decline (default) | accept | cancel
  ANSWER    text answered to item/tool/requestUserInput (default: no answers)
  DELAY     seconds to wait before answering an approval (default 0)
  MODEL     optional model for thread/start
  CODEX_HOME  passed through to codex as usual (use a throwaway profile home)

Run it yourself, then replace the fixtures in docs/m3/fixtures/codex/ with the real
messages from LOG (set "_verified": true).

Safety: approvals are DECLINED unless DECISION=accept; the thread always uses
approvalPolicy "untrusted" and sandbox "workspace-write". This script never passes
--yolo, --dangerously-bypass-approvals-and-sandbox, approvalPolicy "never" or
sandbox "danger-full-access". account/* requests (token refresh) get error -32601
and their params are not logged.
"""
import json, os, subprocess, sys, time, threading

cwd, prompt = sys.argv[1], sys.argv[2]
DELAY = float(os.environ.get("DELAY", "0"))
DECISION = os.environ.get("DECISION", "decline")
if DECISION not in ("accept", "decline", "cancel"):
    sys.exit("DECISION must be accept, decline or cancel")
ANSWER = os.environ.get("ANSWER")
MODEL = os.environ.get("MODEL")
LOG = open(os.environ["LOG"], "w")
p = subprocess.Popen(["codex", "app-server"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                     stderr=open(os.environ["LOG"] + ".err", "w"), text=True, cwd=cwd)
t0 = time.time()
lock = threading.Lock()


def redact(o):
    m = o.get("method", "") if isinstance(o, dict) else ""
    return {"method": m, "params": "<redacted>"} if m.startswith("account/") else o


def log(d, o):
    with lock:
        LOG.write(json.dumps({"t": round(time.time() - t0, 1), "dir": d, "msg": redact(o)}) + "\n")
        LOG.flush()


def send(o):
    log(">", o)
    with lock:
        p.stdin.write(json.dumps(o) + "\n")
        p.stdin.flush()


pending = {}
nid = [0]
turn_done = threading.Event()


def req(method, params):
    nid[0] += 1
    ev = threading.Event()
    pending[nid[0]] = [ev, None]
    send({"id": nid[0], "method": method, "params": params})
    return ev, nid[0]


def reply(m):
    method, params = m["method"], m.get("params") or {}
    if method in ("item/commandExecution/requestApproval", "item/fileChange/requestApproval"):
        time.sleep(DELAY)
        send({"id": m["id"], "result": {"decision": DECISION}})
    elif method == "item/tool/requestUserInput":
        qs = params.get("questions") or []
        answers = {q["id"]: {"answers": [ANSWER]} for q in qs if ANSWER is not None and "id" in q}
        send({"id": m["id"], "result": {"answers": answers}})
    else:  # account/* and anything else: refused, never a token
        send({"id": m["id"], "error": {"code": -32601, "message": "not supported by probe"}})


def reader():
    for line in p.stdout:
        try:
            m = json.loads(line)
        except Exception:
            log("<raw", line if not '"account/' in line else "<redacted>")
            continue
        log("<", m)
        if "method" in m and "id" in m:  # request from the server
            threading.Thread(target=reply, args=(m,), daemon=True).start()
        elif "id" in m and m["id"] in pending:
            pending[m["id"]][1] = m
            pending[m["id"]][0].set()
        elif m.get("method") == "turn/completed":
            turn_done.set()


threading.Thread(target=reader, daemon=True).start()
TIMEOUT = float(os.environ.get("CALL_TIMEOUT", "7200"))


def call(method, params):
    ev, i = req(method, params)
    ev.wait(TIMEOUT)
    return pending[i][1]


r = call("initialize", {"clientInfo": {"name": "herd-probe", "title": "herd probe", "version": "0"}})
print("initialize:", json.dumps(r)[:600])
send({"method": "initialized", "params": {}})
params = {"cwd": cwd, "approvalPolicy": "untrusted", "sandbox": "workspace-write"}
if MODEL:
    params["model"] = MODEL
r = call("thread/start", params)
print("thread/start:", json.dumps(r)[:600])
tid = ((r or {}).get("result") or {}).get("thread", {}).get("id")
r = call("turn/start", {"threadId": tid, "input": [{"type": "text", "text": prompt}]})
print("turn/start:", json.dumps(r)[:400])
turn_done.wait(TIMEOUT)
print(f"turn completed={turn_done.is_set()} elapsed={time.time() - t0:.0f}s")
p.terminate()
