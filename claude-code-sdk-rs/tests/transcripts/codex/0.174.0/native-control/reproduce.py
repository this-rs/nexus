#!/opt/homebrew/bin/python3.13
import http.server,json,os,pathlib,subprocess,threading,time,signal,sys,gzip,zlib,re,tempfile,shutil
SOURCE=pathlib.Path(__file__).resolve().parent
ROOT=pathlib.Path(tempfile.mkdtemp(prefix="codex-native-control-"))
PROGRAM=shutil.which(os.environ.get("CODEX_CONTROL_TEST_PROGRAM","codex"))
if not PROGRAM:raise SystemExit("codex is not installed")
PROCESSES=[]
def stop_probe():
 for process in PROCESSES:
  if process.poll() is None:
   try:os.killpg(process.pid,signal.SIGKILL)
   except ProcessLookupError:pass
 os._exit(124)
watchdog=threading.Timer(170,stop_probe)
watchdog.daemon=True
watchdog.start()
print("output_directory="+str(ROOT),flush=True)
DEADLINE=time.monotonic()+110
records=[]
def tool_names(tools):
 result=[]
 for x in tools:
  if not isinstance(x,dict):continue
  kind=x.get("type","")
  if "name" in x: result.append(x["name"])
  if isinstance(x.get("function"),dict):result.append(x["function"].get("name",""))
  for key in ["tools","functions"]:
   if isinstance(x.get(key),list):result+=tool_names(x[key])
 return result


CURRENT_CASE=None
CASE_REQUESTS={}
LIST_INJECTED=set()
SEEDING=False
class Handler(http.server.BaseHTTPRequestHandler):
 def log_message(self,*a):pass
 def do_GET(self):self.send_response(404);self.end_headers()
 def do_POST(self):
  raw=self.rfile.read(int(self.headers.get("Content-Length","0")))
  enc=self.headers.get("Content-Encoding","")
  if enc=="gzip":raw=gzip.decompress(raw)
  elif enc=="deflate":raw=zlib.decompress(raw)
  elif enc=="zstd":raw=subprocess.run(["/opt/homebrew/bin/zstd","-q","-d","-c"],input=raw,stdout=subprocess.PIPE,check=True).stdout
  body=json.loads(raw);case=CURRENT_CASE
  inp=body.get("input",[])
  outputs=[x for x in inp if isinstance(x,dict) and x.get("type")=="function_call_output"]
  user_texts=[str(x.get("content")) for x in inp if isinstance(x,dict) and x.get("role")=="user"]
  identity_match=re.search(r"<multi_agent_role>You are `([^`]+)`",raw.decode(errors="replace"))
  identity=identity_match.group(1) if identity_match else None
  is_child=bool(identity and identity!="/root") or any("OFFLINE_NATIVE_CHILD_ONLY" in x for x in user_texts)
  record={"case":case,"native_identity":identity,"is_child_request":is_child,"tool_outputs":outputs,"tool_names":tool_names(body.get("tools",[]))+[n for x in inp if isinstance(x,dict) and x.get("type")=="additional_tools" for n in tool_names(x.get("tools",[]))]}
  records.append(record)
  CASE_REQUESTS[case]=CASE_REQUESTS.get(case,0)+1
  count=CASE_REQUESTS[case]
  if count>8:
   self.send_response(400);self.end_headers();return
  response_id=f"offline_{case}_{count}"
  if SEEDING:
   item={"type":"message","id":"msg_seed","role":"assistant","status":"completed","content":[{"type":"output_text","text":"SEED_DONE","annotations":[]}]}
  elif any(x.get("call_id")=="call_offline_spawn" for x in outputs) and case not in LIST_INJECTED:
   LIST_INJECTED.add(case)
   item={"type":"function_call","id":"fc_offline_list","call_id":"call_offline_list","name":"list_agents","namespace":"collaboration","arguments":"{}"}
  elif count>1:
   text="CHILD_DONE" if is_child else "PARENT_DONE"
   item={"type":"message","id":f"msg_{count}","role":"assistant","status":"completed","content":[{"type":"output_text","text":text,"annotations":[]}]}
  else:
   arguments=json.dumps({"task_name":"offline_child","message":"OFFLINE_NATIVE_CHILD_ONLY. Reply CHILD_DONE.","fork_turns":"none"})
   item={"type":"function_call","id":"fc_offline_spawn","call_id":"call_offline_spawn","name":"spawn_agent","namespace":("multi_agent_v1" if str(case).startswith("v1") else "collaboration"),"arguments":arguments}
  response={"id":response_id,"object":"response","status":"completed","output":[item],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}
  events=[("response.created",{"type":"response.created","response":{"id":response_id,"object":"response","status":"in_progress","output":[]}}),("response.output_item.added",{"type":"response.output_item.added","output_index":0,"item":item}),("response.output_item.done",{"type":"response.output_item.done","output_index":0,"item":item}),("response.completed",{"type":"response.completed","response":response})]
  data="".join("event: "+name+"\ndata: "+json.dumps(value)+"\n\n" for name,value in events).encode()
  self.send_response(200);self.send_header("Content-Type","text/event-stream");self.send_header("Content-Length",str(len(data)));self.end_headers()
  try:self.wfile.write(data)
  except BrokenPipeError:pass
server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler)
threading.Thread(target=server.serve_forever,daemon=True).start()
base=f"http://127.0.0.1:{server.server_address[1]}/v1"
import queue
for label,legacy,depth in [("v1_control",True,None),("v1_host_control",True,None),("v2_control",True,None),("v2_host_control",True,None),("v1_persisted_resume",True,None),("v2_persisted_resume",True,None)]:
 CURRENT_CASE=label
 model="offline-probe-v1" if label.startswith("v1") else "gpt-6.1-sol"
 case=ROOT/label;case.mkdir(exist_ok=True)
 home=case/"home";home.mkdir(exist_ok=True)
 codex_home=case/"codex";codex_home.mkdir(exist_ok=True)
 cwd=case/"work";cwd.mkdir(exist_ok=True)
 env={"PATH":"/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin","HOME":str(home),"CODEX_HOME":str(codex_home),"TMPDIR":str(case),"LANG":"en_US.UTF-8","NEXUS_OFFLINE_TEST_KEY":"fake-key-not-a-secret","RUST_LOG":"error"}
 overrides={"model_provider":"offline_measure","model_providers.offline_measure.name":"Offline Measure","model_providers.offline_measure.base_url":base,"model_providers.offline_measure.wire_api":"responses","model_providers.offline_measure.env_key":"NEXUS_OFFLINE_TEST_KEY","model_providers.offline_measure.requires_openai_auth":False,"model_providers.offline_measure.request_max_retries":0,"model_providers.offline_measure.stream_max_retries":0,"features.multi_agent":legacy,"features.multi_agent_v2":False,"analytics.enabled":False,"otel.exporter":"none","mcp_servers.offline_probe.command":sys.executable,"mcp_servers.offline_probe.args":[str(SOURCE/"mcp_probe.py")],"mcp_servers.offline_probe.startup_timeout_sec":8}
 if depth is not None:overrides["agents.max_depth"]=depth
 if "host" in label or "resume" in label:
  overrides.pop("features.multi_agent_v2",None)
  overrides["agents.enabled"]=False
  overrides["features.multi_agent_v2.disable_native_tools"]=True
 args=[PROGRAM]
 for k,v in overrides.items():args += ["-c",k+"="+json.dumps(v)]
 args += ["app-server"]
 err_file=open(case/"stderr.log","wb")
 p=subprocess.Popen(args,cwd=cwd,env=env,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=err_file,start_new_session=True)
 PROCESSES.append(p)
 q=queue.Queue()
 notifications=[]
 def reader():
  for line in p.stdout:
   try:
    parsed=json.loads(line);q.put(parsed)
    if "method" in parsed:notifications.append(parsed)
   except Exception:pass
 threading.Thread(target=reader,daemon=True).start()
 def send(obj):p.stdin.write(json.dumps(obj).encode()+b"\n");p.stdin.flush()
 def request(i,method,params):
  send({"id":i,"method":method,"params":params})
  end=time.monotonic()+12
  while time.monotonic()<end:
   try: msg=q.get(timeout=min(1,max(.01,end-time.monotonic())))
   except queue.Empty:continue
   if msg.get("id")==i:return msg
  raise TimeoutError(method)
 result={"case":label}
 before=len(records)
 try:
  init=request(1,"initialize",{"clientInfo":{"name":"offline-nexus-probe","version":"1"},"capabilities":{"experimentalApi":True}})
  send({"method":"initialized","params":{}})
  opened=request(2,"thread/start",{"cwd":str(cwd),"model":model,"ephemeral":False,"approvalPolicy":"never","sandbox":"read-only"})
  sid=opened.get("result",{}).get("thread",{}).get("id")
  result["thread_opened"]=bool(sid)
  if not sid: result["open_error"]=opened.get("error")
  else:
   if label.endswith("resume"):
    SEEDING=True
    seed=request(8,"turn/start",{"threadId":sid,"input":[{"type":"text","text":"Persist a local fixture seed."}]})
    until=time.monotonic()+8
    while not any(n.get("method")=="turn/completed" for n in notifications) and time.monotonic()<until:time.sleep(.02)
    result["seed_completed"]=any(n.get("method")=="turn/completed" for n in notifications)
    SEEDING=False
    time.sleep(.5)
    before=len(records)
    CASE_REQUESTS[label]=0
    unloaded=request(6,"thread/unload",{"threadId":sid})
    resumed=request(7,"thread/resume",{"threadId":sid,"cwd":str(cwd),"model":model,"approvalPolicy":"never","sandbox":"read-only"})
    result["resumed"]=resumed.get("result",{}).get("thread",{}).get("id")==sid
    if not result["resumed"]:result["resume_error"]=resumed.get("error")
   features=request(5,"experimentalFeature/list",{"threadId":sid,"limit":1000})
   result["effective_features"]={f["name"]:f["enabled"] for f in features.get("result",{}).get("data",[]) if f.get("name") in ["multi_agent","multi_agent_v2","code_mode_host"]}
   mcp=request(3,"mcpServer/tool/call",{"threadId":sid,"server":"offline_probe","tool":"offline_mcp_witness","arguments":{}})
   result["mcp_called"]=mcp.get("result",{}).get("content")==[{"type":"text","text":"OFFLINE_MCP_OK"}]
   if not result["mcp_called"]:result["mcp_result_shape"]={"error":mcp.get("error"),"result_keys":list(mcp.get("result",{})),"content":mcp.get("result",{}).get("content")}
   turn=request(4,"turn/start",{"threadId":sid,"input":[{"type":"text","text":"Reply with OK. Offline capture."}]})
   result["turn_started"]="result" in turn
   end=time.monotonic()+25
   while time.monotonic()<end:
    if any(n.get("method")=="turn/completed" for n in notifications) and any(x.get("call_id")=="call_offline_list" for r in records[before:] for x in r["tool_outputs"]):break
    time.sleep(.05)
   time.sleep(.5)
  captured=records[before:]
  result["requests"]=len(captured)
  result["spawn_injections"]=1 if captured else 0
  result["spawn_agent_offered"]=any("spawn_agent" in x["tool_names"] for x in captured)
  result["requested_control"]="host" in label or "resume" in label
  result["model_mode"]="v1" if label.startswith("v1") else "v2"
  result["tool_outputs"]=[x for r in captured for x in r["tool_outputs"]]
  result["thread_started_notifications"]=sum(n.get("method")=="thread/started" for n in notifications)
  result["items"]=[n.get("params",{}).get("item",{}) for n in notifications if n.get("method")=="item/completed"]
  # Project the handful of native collaboration items only; no prompts/config/auth.
  result["items"]=[{k:v for k,v in x.items() if k in ["type","tool","status","senderThreadId","receiverThreadIds","agentsStates"]} for x in result["items"] if "collab" in x.get("type","").lower()]
 except Exception as e:result["probe_error"]=type(e).__name__+":"+str(e)
 finally:
  try:p.stdin.close()
  except Exception:pass
  try:p.wait(timeout=2)
  except subprocess.TimeoutExpired:
   try:os.killpg(p.pid,signal.SIGTERM)
   except ProcessLookupError:pass
   try:p.wait(timeout=2)
   except subprocess.TimeoutExpired:
    try:os.killpg(p.pid,signal.SIGKILL)
    except ProcessLookupError:pass
    p.wait(timeout=2)
  # The group was created by this probe alone: clean a surviving fake MCP child too.
  try:os.killpg(p.pid,signal.SIGTERM)
  except ProcessLookupError:pass
  err_file.close()
 result["process_exited"]=p.returncode is not None
 print(json.dumps(result),flush=True)
 (case/"summary.json").write_text(json.dumps(result,indent=2))
server.shutdown();server.server_close()
watchdog.cancel()
