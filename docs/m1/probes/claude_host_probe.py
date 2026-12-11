#!/usr/bin/env python3
"""Claude Code SDK-host probe over stream-json. Args: cwd prompt. Env: DECISION allow|deny, DELAY, LOG, ANSWER."""
import json, os, subprocess, sys, time, threading
cwd, prompt = sys.argv[1], sys.argv[2]
DEC=os.environ.get("DECISION","allow"); DELAY=float(os.environ.get("DELAY","0")); ANSWER=os.environ.get("ANSWER","Semicolon ;")
LOG=open(os.environ["LOG"],"w"); t0=time.time()
cmd=["claude","-p","--input-format","stream-json","--output-format","stream-json","--verbose","--strict-mcp-config",
     "--permission-prompt-tool","stdio","--max-turns","8","--permission-mode",os.environ.get("PMODE","acceptEdits"),"--setting-sources","project,local"]+(["--settings",os.environ["XSET"]] if os.environ.get("XSET") else [])
p=subprocess.Popen(cmd,cwd=cwd,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=open(os.environ["LOG"]+".err","w"),text=True)
lock=threading.Lock()
def log(d,o): LOG.write(json.dumps({"t":round(time.time()-t0,1),"dir":d,"msg":o},ensure_ascii=False)+"\n"); LOG.flush()
def send(o):
    with lock: log(">",o); p.stdin.write(json.dumps(o)+"\n"); p.stdin.flush()
send({"type":"control_request","request_id":"init-1","request":{"subtype":"initialize"}})
send({"type":"user","message":{"role":"user","content":prompt}})
done=threading.Event()
def handle(m):
    r=m["request"]
    if r.get("subtype")!="can_use_tool":
        send({"type":"control_response","response":{"subtype":"error","request_id":m["request_id"],"error":"unsupported"}}); return
    time.sleep(DELAY)
    inp=r.get("input",{})
    if r.get("tool_name")=="AskUserQuestion":
        ans={q["question"]:ANSWER for q in inp.get("questions",[])}
        res={"behavior":"allow","updatedInput":{**inp,"answers":ans}}
    elif DEC=="allow": res={"behavior":"allow","updatedInput":inp}
    else: res={"behavior":"deny","message":"herd probe: user denied"}
    send({"type":"control_response","response":{"subtype":"success","request_id":m["request_id"],"response":res}})
for line in p.stdout:
    try: m=json.loads(line)
    except: log("<raw",line); continue
    log("<",m)
    if m.get("type")=="control_request": threading.Thread(target=handle,args=(m,),daemon=True).start()
    if m.get("type")=="result":
        print("RESULT", json.dumps({k:m.get(k) for k in ("subtype","is_error","result","permission_denials","duration_ms")},ensure_ascii=False)[:500]); break
p.stdin.close(); p.wait(timeout=30)
print("elapsed", round(time.time()-t0), "s; exit", p.returncode)
