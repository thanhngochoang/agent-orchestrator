#!/usr/bin/env python3
"""ACP client probe for `agy acp`. Args: cwd prompt. Env: DELAY, DECISION(allow|deny), LOG."""
import json, os, subprocess, sys, time, threading
cwd, prompt = sys.argv[1], sys.argv[2]
DELAY=float(os.environ.get("DELAY","0")); DECISION=os.environ.get("DECISION","allow"); LOG=open(os.environ["LOG"],"w")
p = subprocess.Popen(["agy","acp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(os.environ["LOG"]+".err","w"), text=True, cwd=cwd)
t0=time.time()
def log(d,o): LOG.write(json.dumps({"t":round(time.time()-t0,1),"dir":d,"msg":o})+"\n"); LOG.flush()
def send(o): log(">",o); p.stdin.write(json.dumps(o)+"\n"); p.stdin.flush()
pending={}; nid=[0]
def req(method, params):
    nid[0]+=1; ev=threading.Event(); pending[nid[0]]=[ev,None]; send({"jsonrpc":"2.0","id":nid[0],"method":method,"params":params}); return ev, nid[0]
def reader():
    for line in p.stdout:
        try: m=json.loads(line)
        except: log("<raw",line); continue
        log("<",m)
        if "method" in m and "id" in m:   # request from agent
            if m["method"]=="session/request_permission":
                opts=m["params"].get("options",[])
                kind = "allow_once" if DECISION=="allow" else "reject_once"
                opt = next((o for o in opts if o.get("kind")==kind), None)
                def answer(m=m,opt=opt):
                    time.sleep(DELAY)
                    res = {"outcome":{"outcome":"selected","optionId":opt["optionId"]}} if opt else {"outcome":{"outcome":"cancelled"}}
                    send({"jsonrpc":"2.0","id":m["id"],"result":res})
                threading.Thread(target=answer,daemon=True).start()
            else:
                send({"jsonrpc":"2.0","id":m["id"],"error":{"code":-32601,"message":"not supported by probe"}})
        elif "id" in m and m["id"] in pending:
            pending[m["id"]][1]=m; pending[m["id"]][0].set()
threading.Thread(target=reader,daemon=True).start()
def call(method, params, timeout=float(os.environ.get("CALL_TIMEOUT","7200"))):
    ev,i=req(method,params); ev.wait(timeout); return pending[i][1]
r=call("initialize",{"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":False,"writeTextFile":False},"terminal":False}})
print("initialize:", json.dumps(r)[:600])
mcp=json.loads(os.environ.get("MCP","[]")); r=call("session/new",{"cwd":cwd,"mcpServers":mcp})
print("session/new:", json.dumps(r)[:600])
sid=(r or {}).get("result",{}).get("sessionId")
r=call("session/prompt",{"sessionId":sid,"prompt":[{"type":"text","text":prompt}]})
print("session/prompt:", json.dumps(r)[:400], f"elapsed={time.time()-t0:.0f}s")
p.terminate()
