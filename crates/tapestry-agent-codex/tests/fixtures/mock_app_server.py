#!/usr/bin/env python3
"""Offline deterministic NDJSON fixture. It never invokes a model or shell."""
import json, sys
from pathlib import Path
statefile=Path("fixture-state.json")
state=json.loads(statefile.read_text()) if statefile.exists() else {"turns":[]}
def emit(v): print(json.dumps(v),flush=True)
def reply(i,v): emit({"id":i,"result":v})
def event(method, **data): emit({"method":method,"params":{"threadId":"thread-1",**data}})
def terminal(i,status,items):
 t={"id":i,"status":status,"items":items}
 state["turns"].append(t); statefile.write_text(json.dumps(state))
 event("turn/completed",turn=t)
active=None
for line in sys.stdin:
 x=json.loads(line); method=x.get("method"); params=x.get("params",{}); iid=x.get("id")
 if method=="initialize": reply(iid,{"userAgent":"fixture"})
 elif method=="thread/start":
  assert params["sandbox"]=="read-only" and params["approvalPolicy"]=="never"
  reply(iid,{"thread":{"id":"thread-1"},"cwd":params["cwd"],"approvalPolicy":"never","sandbox":{"type":"dangerFullAccess" if Path("unsafe-policy").exists() else "readOnly","networkAccess":False}})
 elif method in ("thread/resume","thread/read"):
  assert params["threadId"]=="thread-1"
  reply(iid,{"thread":{"id":"thread-1","turns":state["turns"]},"cwd":params.get("cwd"),"approvalPolicy":"never","sandbox":{"type":"readOnly","networkAccess":False}})
 elif method=="turn/start":
  prompt=params["input"][0]["text"]; turn=f"turn-{len(state['turns'])+1}"; active=turn
  assert params["approvalPolicy"]=="never"
  assert params["sandboxPolicy"]=={"type":"readOnly","networkAccess":False}
  # Deliberately before the response to exercise notification routing.
  event("turn/started",turn={"id":turn,"status":"inProgress"})
  reply(iid,{"turn":{"id":turn,"status":"inProgress"}})
  if prompt=="eof": sys.exit(0)
  if prompt=="approval":
   emit({"method":"item/commandExecution/requestApproval","id":100,"params":{}})
   continue
  command={"id":"command-1","type":"commandExecution","command":"cat marker","cwd":".","status":"inProgress"}
  if prompt in ("first","wait","unclosed"):
   event("item/started",turnId=turn,item=command)
   if prompt=="wait":continue
   if prompt=="unclosed":
    terminal(turn,"completed",[]);active=None;continue
   command.update(status="completed",exitCode=0,aggregatedOutput="marker")
   event("item/completed",turnId=turn,item=command)
  item={"id":"msg-1","type":"agentMessage","text":"marker"}
  event("item/agentMessage/delta",turnId="foreign-turn",itemId="other",delta="WRONG")
  event("item/agentMessage/delta",turnId=turn,itemId="msg-1",delta="mar")
  event("item/agentMessage/delta",turnId=turn,itemId="msg-1",delta="ker")
  event("item/completed",turnId=turn,item=item)
  event("item/completed",turnId=turn,item=item)
  count=len(state["turns"])+1
  event("thread/tokenUsage/updated",turnId=turn,tokenUsage={"total":{"inputTokens":10*count,"cachedInputTokens":2*count,"outputTokens":3*count}})
  terminal(turn,"completed",[item]);active=None
 elif method=="turn/interrupt":
  assert active and params["turnId"]==active
  reply(iid,{})
  terminal(active,"interrupted",[]);active=None
