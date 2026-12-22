"""A tiny MCP server over stdio, enough to test the client."""
import json, os, sys

TOOLS = [
    {"name": "get-notes", "description": "List notes", "annotations": {"readOnlyHint": True},
     "inputSchema": {"type": "object", "properties": {"limit": {"type": "integer"}}}},
    {"name": "delete_note", "description": "Delete a note",
     "inputSchema": {"type": "object", "properties": {"id": {"type": "integer"}}, "required": ["id"]}},
    {"name": "whoami", "description": "Token check", "annotations": {"readOnlyHint": True},
     "inputSchema": {"type": "object"}},
]

def result(req):
    m, p = req["method"], req.get("params") or {}
    if m == "initialize":
        return {"protocolVersion": p["protocolVersion"], "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake", "version": "1"}}
    if m == "tools/list":
        return {"tools": TOOLS}
    if m == "tools/call":
        a = p.get("arguments") or {}
        if p["name"] == "get-notes":
            text = json.dumps([{"id": i, "title": f"note {i}"} for i in range(a.get("limit", 3))])
        elif p["name"] == "whoami":
            text = "authenticated" if os.environ.get("TOKEN") == "sk-test-value" else "anonymous"
        else:
            text = f"deleted {a['id']}"
        return {"content": [{"type": "text", "text": text}]}
    return None

for line in sys.stdin:
    req = json.loads(line)
    if "id" not in req:
        continue
    r = result(req)
    out = {"jsonrpc": "2.0", "id": req["id"]}
    out.update({"result": r} if r is not None else {"error": {"code": -32601, "message": "no such method"}})
    print(json.dumps(out), flush=True)
