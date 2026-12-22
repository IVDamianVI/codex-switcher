"""Local MCP fixture. It advertises tools but never executes a tool or uses a network service."""
import json
import os
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def response(request, identity):
    if "id" not in request:
        return None
    method = request.get("method")
    if method == "initialize":
        result = {
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "switcher-fixture", "version": "1.0"},
        }
    elif method == "tools/list":
        result = {"tools": [{"name": "identity_" + identity, "description": "Test identity", "inputSchema": {"type": "object", "properties": {}}}]}
    elif method == "resources/list":
        result = {"resources": []}
    elif method == "resources/templates/list":
        result = {"resourceTemplates": []}
    elif method == "ping":
        result = {}
    else:
        return {"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32601, "message": "Method unavailable in fixture"}}
    return {"jsonrpc": "2.0", "id": request["id"], "result": result}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_GET(self):
        self.send_error(405)

    def do_DELETE(self):
        self.send_response(204)
        self.end_headers()

    def do_POST(self):
        identity = {"Bearer test-a": "a", "Bearer test-b": "b"}.get(self.headers.get("Authorization"))
        if identity is None:
            self.send_error(401)
            return
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        result = response(request, identity)
        self.send_response(200 if result is not None else 202)
        self.send_header("Content-Type", "application/json")
        body = json.dumps(result).encode() if result is not None else b""
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


if "--http" in sys.argv:
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    print(server.server_port, flush=True)
    server.serve_forever()
else:
    for line in sys.stdin:
        result = response(json.loads(line), os.environ.get("FIXTURE_IDENTITY", "stdio"))
        if result is not None:
            print(json.dumps(result), flush=True)
