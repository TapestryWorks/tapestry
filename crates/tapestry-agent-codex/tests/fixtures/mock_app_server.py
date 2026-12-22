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
  if prompt in ("first","wait","unclosed","cancel-rejected","cancel-approval","cancel-malformed"):
   event("item/started",turnId=turn,item=command)
   if prompt in ("wait","cancel-rejected"):continue
   if prompt=="unclosed":
    terminal(turn,"completed",[]);active=None;continue
   command.update(status="completed",exitCode=0,aggregatedOutput="marker")
   event("item/completed",turnId=turn,item=command)
   if prompt in ("cancel-approval","cancel-malformed"):continue
  extra=[]
  if prompt=="tools":
   extra=[
    {"id":"mcp-ok","type":"mcpToolCall","server":"fixture","tool":"lookup","arguments":{"key":"a"},"status":"completed","result":{"content":[{"type":"text","text":"mcp-result"}]},"error":None},
    {"id":"mcp-error","type":"mcpToolCall","server":"fixture","tool":"lookup","arguments":{"key":"b"},"status":"failed","result":None,"error":{"message":"lookup-error"}},
    {"id":"dynamic","type":"dynamicToolCall","tool":"dynamic","arguments":{"x":1},"status":"completed","success":True,"contentItems":[{"type":"inputText","text":"dynamic-result"}]},
    {"id":"search","type":"webSearch","query":"fixture-query","action":{"type":"search","query":"fixture-query"}},
    {"id":"search-snapshot","type":"webSearch","query":"snapshot-query"}
   ]
   for tool in extra[:-1]:
    event("item/started",turnId=turn,item=tool)
    event("item/completed",turnId=turn,item=tool)
  item={"id":"msg-1","type":"agentMessage","text":"marker"}
  event("item/agentMessage/delta",turnId="foreign-turn",itemId="other",delta="WRONG")
  event("item/agentMessage/delta",turnId=turn,itemId="msg-1",delta="mar")
  event("item/agentMessage/delta",turnId=turn,itemId="msg-1",delta="ker")
  event("item/completed",turnId=turn,item=item)
  event("item/completed",turnId=turn,item=item)
  count=len(state["turns"])+1
  event("thread/tokenUsage/updated",turnId=turn,tokenUsage={"total":{"inputTokens":10*count,"cachedInputTokens":2*count,"outputTokens":3*count}})
  terminal(turn,"completed",extra+[item]);active=None
 elif method=="turn/interrupt":
  assert active and params["turnId"]==active
  if prompt=="cancel-rejected":
   emit({"id":iid,"error":{"code":-32000,"message":"already finishing"}})
   terminal(active,"interrupted",[])
  elif prompt=="cancel-approval":
   emit({"method":"item/commandExecution/requestApproval","id":100,"params":{}})
   terminal(active,"completed",[])
  elif prompt=="cancel-malformed":
   print("not json",flush=True)
   terminal(active,"completed",[])
  else:
   reply(iid,{})
   terminal(active,"interrupted",[])
  active=None
