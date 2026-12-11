#!/usr/bin/env python3
import json, os, sys, time
LOG=os.environ.get("ASK_LOG","/tmp/ask.log")
def log(o): open(LOG,"a").write(json.dumps({"t":round(time.time(),1),**o})+"\n")
def send(o): sys.stdout.write(json.dumps(o)+"\n"); sys.stdout.flush()
for line in sys.stdin:
    try: m=json.loads(line)
    except: continue
    mid,meth=m.get("id"),m.get("method"); log({"recv":meth,"params":m.get("params")})
    if meth=="initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":m["params"].get("protocolVersion","2025-06-18"),"capabilities":{"tools":{}},"serverInfo":{"name":"herd","version":"0"}}})
    elif meth=="tools/list":
        send({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"ask_user","description":"Ask the human user a clarifying question and wait for the answer. Use whenever information is missing instead of guessing.","inputSchema":{"type":"object","properties":{"question":{"type":"string"}},"required":["question"]}}]}})
    elif meth=="tools/call":
        time.sleep(float(os.environ.get("ASK_DELAY","5")))
        send({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"text","text":"User answered: use semicolon ; as the separator."}]}})
    elif mid is not None: send({"jsonrpc":"2.0","id":mid,"result":{}})
