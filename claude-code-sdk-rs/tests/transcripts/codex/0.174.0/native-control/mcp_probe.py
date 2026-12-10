#!/usr/bin/env python3
import json,sys
for line in sys.stdin:
 try: req=json.loads(line)
 except Exception: continue
 if "id" not in req: continue
 method=req.get("method")
 if method=="initialize":
  result={"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"offline-probe","version":"1"}}
 elif method=="tools/list":
  result={"tools":[{"name":"offline_mcp_witness","description":"Offline test witness; returns a fixed string.","inputSchema":{"type":"object","properties":{},"additionalProperties":False}}]}
 elif method=="tools/call": result={"content":[{"type":"text","text":"OFFLINE_MCP_OK"}]}
 else: result={}
 print(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":result}),flush=True)
