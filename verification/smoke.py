"""Check a running batch-one server over loopback. Never follow redirects."""

import argparse
import http.client
import json
import re
from urllib.parse import urlsplit

RESOURCE_PATH = "/.well-known/oauth-protected-resource/mcp"
AUTH_PATH = "/.well-known/oauth-authorization-server"
VERSION = "2025-11-25"
TOOL = "geminilink_status"


class CheckFailed(Exception):
    """Only use fixed messages here. Response bodies can include credentials."""


def require(condition, message):
    if not condition:
        raise CheckFailed(message)


def initialize():
    return {
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": VERSION, "capabilities": {},
            "clientInfo": {"name": "geminilink-smoke", "version": "0.1"},
        },
    }


def check(base, origin, *, token=None):
    """Use token only from a local fixture, in memory. Return no server data."""
    match = re.fullmatch(r"http://127\.0\.0\.1:([0-9]{1,5})/?", base)
    require(match and 0 < int(match[1]) <= 65535, "Expected http://127.0.0.1:PORT")
    public = urlsplit(origin)
    require(public.scheme == "https" and public.hostname and not public.username
            and origin == f"https://{public.netloc}" and "@" not in public.netloc,
            "Expected an HTTPS origin without credentials or a path")
    port = int(match[1])

    def request(path, data=None, *, bearer=None, version=None, expected=200):
        headers = {"Accept": "application/json, text/event-stream"}
        if bearer:
            headers["Authorization"] = "Bearer " + bearer
        if version:
            headers["MCP-Protocol-Version"] = version
        if data is not None:
            headers["Content-Type"] = "application/json"
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        try:
            conn.request("GET" if data is None else "POST", path,
                         None if data is None else json.dumps(data), headers)
            response = conn.getresponse()
            require(response.status == expected,
                    f"{path} expected HTTP {expected}, got {response.status}")
            if expected == 401:
                return response.getheader("WWW-Authenticate", "")
            if expected == 202:
                require(not response.read(1), "Notification returned a body")
                return
            require(response.headers.get_content_type() == "application/json",
                    f"{path} must return JSON")
            raw = response.read(65537)
            require(len(raw) <= 65536, "Unexpectedly large response")
            doc = json.loads(raw)
            require(isinstance(doc, dict), "Expected a JSON object")
            return doc
        finally:
            conn.close()

    for bearer in (None, "invalid-smoke-token"):
        challenge = request("/mcp", initialize(), bearer=bearer, expected=401)
        require(challenge.lower().startswith("bearer ") and
                f'resource_metadata="{origin}{RESOURCE_PATH}"' in challenge,
                "Expected a Bearer challenge with public resource metadata")
    resource = request(RESOURCE_PATH)
    require(resource.get("resource") == origin + "/mcp" and
            resource.get("authorization_servers") == [origin], "Wrong OAuth resource or issuer")
    auth = request(AUTH_PATH)
    require(auth.get("issuer") == origin, "Wrong authorization server issuer")
    for name, path in (("authorization", "/authorize"), ("token", "/token"),
                       ("registration", "/register")):
        require(auth.get(name + "_endpoint") == origin + path, f"Wrong {name} endpoint")
    for key, value in (("response_types_supported", "code"),
                       ("grant_types_supported", "authorization_code"),
                       ("code_challenge_methods_supported", "S256"),
                       ("scopes_supported", "mcp")):
        require(isinstance(auth.get(key), list) and value in auth[key], f"Missing {key}")
    print("PASS  OAuth discovery and rejection of missing and invalid tokens")
    if token is None:
        print("SKIP  Authenticated MCP calls require an in-memory test fixture")
        return

    def rpc(data, version=None):
        doc = request("/mcp", data, bearer=token, version=version)
        require(doc.get("jsonrpc") == "2.0" and doc.get("id") == data["id"]
                and "error" not in doc and isinstance(doc.get("result"), dict),
                "Invalid MCP response for " + data["method"])
        return doc["result"]

    version = rpc(initialize()).get("protocolVersion")
    require(version in (VERSION, "2025-06-18", "2025-03-26"), "Unsupported MCP version")
    request("/mcp", {"jsonrpc": "2.0", "method": "notifications/initialized"},
            bearer=token, version=version, expected=202)
    listing = rpc({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}, version)
    tools = listing.get("tools")
    require(isinstance(tools, list) and len(tools) == 1 and tools[0]["name"] == TOOL
            and not listing.get("nextCursor"), "Expected exactly one status tool")
    require(tools[0].get("annotations", {}).get("readOnlyHint") is True,
            "Missing read-only status annotation")
    results = []
    for number in (3, 4):
        result = rpc({"jsonrpc": "2.0", "id": number, "method": "tools/call",
                      "params": {"name": TOOL, "arguments": {}}}, version)
        require(not result.get("isError"), "Status call failed")
        value = "".join(item["text"] for item in result["content"] if item["type"] == "text")
        require(value.strip(), "Status did not return text")
        results.append(value)
    require(results[0] != results[1], "Both status results were identical")
    print("PASS  Authenticated handshake, read-only tool inventory and fresh status calls")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", help="http://127.0.0.1:PORT")
    parser.add_argument("origin", help="Advertised HTTPS origin, without /mcp")
    args = parser.parse_args()
    try:
        check(args.base, args.origin)
    except CheckFailed as exc:
        raise SystemExit(f"FAIL  {exc}") from None
    except (OSError, ValueError, http.client.HTTPException) as exc:
        raise SystemExit(f"FAIL  {type(exc).__name__} while checking local server") from None
