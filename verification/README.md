# Check the status-only connector

Use this checklist before exposing tools that touch files or run commands. The Python scripts are developer checks. End users do not need Python.

## Local checks

Run the test client against a disposable fixture first. Use Python 3.11 or later from the repository root.

    python -B verification/test_smoke.py -v

The fixture uses a random local port and a disposable token held in memory. It exercises successful and denied requests, rejects redirects, and checks that the client catches stale results and unexpected tools.

Next, use the local address of a running status-only server. Substitute the actual loopback port and public HTTPS origin below. Leave off the public URL's /mcp suffix.

    python -B verification/smoke.py http://127.0.0.1:8787 https://pc.example

The client sends requests only to 127.0.0.1. It uses the HTTPS origin for comparison. Missing and invalid tokens must receive a Bearer challenge with HTTP 401. Public discovery documents must advertise matching resource, issuer, registration and authorization endpoints. A failure produces a nonzero exit code.

A SKIP for authenticated calls is expected in this command. A local integration harness can import smoke.check and supply an ephemeral test grant through its token keyword argument. This exercises the JSON handshake, the read-only tool inventory and two separate calls. Never paste a real token into a command, source file or issue. These checks do not establish that a public tunnel or a Google account can connect.

## Verify with Gemini for Windows

Use a test connection with only geminilink_status enabled. Do not proceed if you see file, shell or desktop-control tools.

- [ ] Note the Windows app version, build commit and time. Keep the pairing code, tunnel hostname, callback URLs, tokens and account details out of screenshots and logs.
- [ ] Start the connector. Verify the displayed link uses HTTPS and ends in /mcp. Check that existing local services still work.
- [ ] In Gemini, open Connectors, choose Create custom app and paste the link. Deny the first request locally. Confirm Gemini cannot call the status tool.
- [ ] Pair again and approve just this request on the PC. Verify the account and destination before granting consent.
- [ ] Ask Gemini to call geminilink_status and report its exact result. Ask again. Compare each result with the local tool event or Gemini's tool log. Require two fresh, distinct results. A chat reply alone is insufficient.
- [ ] Stop the server. Confirm the localhost listener closes, the tunnel stops serving the connector and a new status request fails.
- [ ] Restart and check whether the URL changed. Reconnect or pair again if needed, then verify another fresh result. Record whether a fresh pairing was required.
- [ ] Remove the test connection and stop the server. Confirm unrelated services are unchanged.

Record pass, fail or blocked separately for each step. A successful loopback test never substitutes for the Windows desktop check.

## References

- [Google MCP integration and tool annotations](https://developers.google.com/connected-apps/mcp)
- [Google OAuth discovery requirements](https://developers.google.com/connected-apps/mcp/oauth)
- [MCP Streamable HTTP transport](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports)
