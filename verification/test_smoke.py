"""Disposable loopback fixtures for the independent smoke client."""

import contextlib
import http.server
import io
import json
import secrets
import threading
import unittest

from smoke import CheckFailed, check

ORIGIN = "https://geminilink.example"
SECRET = secrets.token_hex(24)


class Fixture(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, code, payload=None, **headers):
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        for key, value in headers.items():
            self.send_header(key, value)
        self.end_headers()
        if payload is not None:
            self.wfile.write(json.dumps(payload).encode())

    def do_GET(self):
        if self.path == "/.well-known/oauth-protected-resource/mcp":
            self.reply(200, {"resource": ORIGIN + "/mcp", "authorization_servers": [ORIGIN]})
        elif self.path == "/.well-known/oauth-authorization-server":
            self.reply(200, {
                "issuer": ORIGIN,
                "registration_endpoint": ORIGIN + "/register",
                "token_endpoint": ORIGIN + "/token",
                "authorization_endpoint": ORIGIN + "/authorize",
                "response_types_supported": ["code"],
                "grant_types_supported": ["authorization_code"],
                "scopes_supported": ["mcp"],
                "code_challenge_methods_supported": ["S256"],
            })
        else:
            self.reply(404)

    def do_POST(self):
        if self.path != "/mcp":
            return self.reply(404)
        rpc = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.server.mode == "redirect":
            return self.reply(302, Location=ORIGIN + "/mcp")
        if self.headers.get("Authorization") != "Bearer " + SECRET:
            meta = ORIGIN + "/.well-known/oauth-protected-resource/mcp"
            return self.reply(401, **{"WWW-Authenticate": f'Bearer resource_metadata="{meta}"'})
        if rpc["method"] == "initialize":
            result = {"protocolVersion": "2025-06-18"}
        elif self.headers.get("MCP-Protocol-Version") != "2025-06-18":
            return self.reply(400)
        elif rpc["method"] == "notifications/initialized":
            return self.reply(202)
        elif rpc["method"] == "tools/list":
            tools = [{"name": "geminilink_status", "annotations": {"readOnlyHint": True}}]
            if self.server.mode == "extra":
                tools.append({"name": "unrelated_tool"})
            result = {"tools": tools}
        elif rpc["method"] == "tools/call" and rpc["params"] == {
                "name": "geminilink_status", "arguments": {}}:
            text = "same" if self.server.mode == "stale" else secrets.token_hex(12)
            result = {"content": [{"type": "text", "text": text}]}
        else:
            return self.reply(400)
        self.reply(200, {"jsonrpc": "2.0", "id": rpc["id"], "result": result})


class SmokeTests(unittest.TestCase):
    def setUp(self):
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
        server.mode = "normal"
        thread = threading.Thread(target=server.serve_forever, args=(0.02,), daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        self.server = server
        self.base = f"http://127.0.0.1:{server.server_port}"
        self.log = self.enterContext(contextlib.redirect_stdout(io.StringIO()))

    def test_authenticated(self):
        check(self.base, ORIGIN, token=SECRET)
        self.assertNotIn(SECRET, self.log.getvalue())
        self.assertNotIn("SKIP", self.log.getvalue())

    def test_unauthenticated(self):
        check(self.base, ORIGIN)
        self.assertIn("SKIP", self.log.getvalue())

    def test_wrong_origin(self):
        with self.assertRaisesRegex(CheckFailed, "challenge"):
            check(self.base, "https://other.example")

    def test_bad_server(self):
        for mode, reason in (("redirect", "302"), ("stale", "identical"), ("extra", "exactly one")):
            with self.subTest(mode=mode), self.assertRaisesRegex(CheckFailed, reason):
                self.server.mode = mode
                check(self.base, ORIGIN, token=SECRET)

    def test_refuses_other_hosts(self):
        with self.assertRaisesRegex(CheckFailed, "127"):
            check("http://foo.invalid:9090", ORIGIN, token=SECRET)


if __name__ == "__main__":
    unittest.main()
