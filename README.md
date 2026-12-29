<p align="center">
  <img src="assets/geminilink.png" alt="geminilink" width="84" />
</p>

<h1 align="center">geminilink</h1>

<p align="center">
  Lightweight Windows desktop app that connects Gemini Chat to local files, agent skills, PowerShell commands, background processes, and Git over an authenticated HTTPS MCP server.
</p>

<p align="center">
  <a href="https://github.com/ejafee/geminilink/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/ejafee/geminilink/ci.yml?branch=main&logo=github&label=CI" alt="CI" /></a>
  <a href="https://github.com/ejafee/geminilink/releases/latest"><img src="https://img.shields.io/github/v/release/ejafee/geminilink?label=release&color=7c6ff6" alt="release" /></a>
  <a href="https://github.com/ejafee/geminilink/releases"><img src="https://img.shields.io/github/downloads/ejafee/geminilink/total?label=downloads&color=2ea043" alt="downloads" /></a>
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-5b4fe9" alt="Windows 10 | 11" />
  <img src="https://img.shields.io/badge/MCP-Streamable%20HTTP-0f766e" alt="MCP Streamable HTTP" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-7c6ff6" alt="license AGPL-3.0" /></a>
</p>

## Prerequisites

You need Windows 10 or Windows 11, Tailscale for Windows, and Gemini for Windows installed and signed in.

## Install

Download `geminilink-setup.exe` from GitHub Releases and run it. It bundles `geminilink.exe`, `LICENSE`, and `NOTICE.txt` inside a single file, so you do not need to download any other files alongside it. It installs per user under `%LOCALAPPDATA%\Programs\geminilink`, creates a Start Menu shortcut, adds an entry under Windows Settings, Apps, and does not ask for administrator permissions.

To run it without dialogs or install to a different folder, pass flags on the command line:

```powershell
.\geminilink-setup.exe --install --dir "C:\path\to\geminilink" --quiet
```

Supported flags are `--install`, `--uninstall`, `--dir <path>`, `--source-dir <path>` (overrides the bundled files), `--no-shell`, `--purge-data` (only with `--uninstall`), `--quiet`, and `--help`.

## Build from source

Source builds require the Rust toolchain with the MSVC target (`x86_64-pc-windows-msvc`), Visual Studio 2022 Build Tools or Community with the C++ desktop workload, and the Windows SDK (`um` and `ucrt` x64 libraries).

From the repository root in PowerShell, run `packaging\build-release.ps1` to build the single-file installer, stage the release folder, and verify SHA-256 checksums.

To run the two-step build manually instead:

```powershell
cargo build --release --offline -p geminilink --bin geminilink
$env:GEMINILINK_EMBED_APP_EXE = (Resolve-Path 'target\release\geminilink.exe').Path
cargo build --release --offline -p installer --bin geminilink-setup
Remove-Item Env:GEMINILINK_EMBED_APP_EXE -ErrorAction SilentlyContinue
```

If your dependencies are not cached locally yet, omit `--offline` on the first build. To record binary sizes and idle memory usage for your build, run `packaging\measure.ps1`.

## Resource use

Measured with `packaging\measure.ps1` on the v0.1.1 release build:

| Metric | Value |
| --- | --- |
| geminilink.exe size | 4928000 bytes (4.70 MB) |
| geminilink-setup.exe size (single-file) | 5310976 bytes (5.06 MB) |
| geminilink.exe idle working set (3s) | 16.99 MB |
| geminilink.exe idle CPU time (3s) | 0.109 s (0.29% across 12 logical CPUs) |
| Tailscale memory on test machine | 26.32 MB (tailscaled) |

## First run and pairing with Gemini

1. Open `geminilink` from the Start Menu and click Start.
2. If Tailscale shows a Funnel network permission prompt, open the setup link shown by the app, approve Funnel in Tailscale, and click Start again.
3. Copy the HTTPS MCP link shown after the server starts.
4. Open Gemini, go to Connectors, choose Create custom app, and paste the copied MCP link.
5. When Gemini attempts to connect, geminilink displays a 6-digit pairing code locally. Check that the code matches what Gemini shows and approve it in geminilink.
6. Send a first status check request in Gemini to confirm the connection works.

## What Gemini can access

geminilink starts in status-only mode by default so you can verify pairing and HTTPS reachability before turning on local tools. You can switch to full tools in Settings once the initial check works.

Approved project folders stay in memory only and clear as soon as you click Stop or close the window. Trusted skill directories are remembered across restarts so you do not have to re-approve them every session. If the same skill name appears in more than one trusted directory, geminilink lists all matching source folders instead of silently hiding duplicates.

Before any file creation, file edit, file deletion, PowerShell command, background process start, Git branch creation, Git commit, or file restore runs, geminilink asks for a separate local approval.

## Stopping access and device scope

Click Stop or close the geminilink window to stop the local MCP server, close the foreground Tailscale Funnel process, terminate background processes started by the session, and clear all in-memory folder grants and OAuth tokens.

Google shares custom app connections across Gemini on web and mobile without exposing device identity to the local server. If you link geminilink to your Gemini account, stop the server when you do not want Gemini reaching this machine.

## File recovery and limits

Recommended defaults for local recovery copies are 7 days of retention and 500 MB of disk space under `%LOCALAPPDATA%\geminilink\recovery`. Oldest copies go first when space runs out.

Before restoring a file that changed externally after a snapshot was taken, geminilink shows a comparison diff so you can inspect the difference before confirming the restore.

PowerShell commands, background processes, and Git operations can modify or delete files outside geminilink's recovery copies. Keep regular backups or use Git for work you cannot afford to lose.

## Troubleshooting

If Tailscale reports that it is disconnected, open Tailscale for Windows, sign in, and wait until it shows as connected before clicking Start in geminilink.

If Funnel needs policy approval, Tailscale prints a `https://login.tailscale.com/` setup link. Open that link in your browser, allow Funnel for your tailnet, and retry.

If geminilink reports an existing Serve or Funnel configuration, it refuses to overwrite another app's route. Run `tailscale funnel status` and `tailscale serve status` to review what is configured, then clear or adjust that route yourself if you no longer need it.

If pairing times out or the 6-digit code does not match, deny the request in geminilink and start a new connection from Gemini. Pairing approvals fail closed after the timeout.

If Gemini reports a stale session after you clicked Stop or restarted geminilink, reconnect the custom app in Gemini so it pairs with the new in-memory session.

## Uninstall

Uninstall geminilink from Windows Settings under Apps, or run:

```powershell
"$env:LOCALAPPDATA\Programs\geminilink\geminilink-setup.exe" --uninstall
```

Uninstall removes the installed executables, license files, Start Menu shortcut, and Windows Apps registration. It keeps saved settings in `%APPDATA%\geminilink` and recovery copies in `%LOCALAPPDATA%\geminilink\recovery`. Pass `--purge-data` with `--uninstall` if you want to remove those directories as well.

## License and source

geminilink is licensed under GNU AGPL v3.0 (`AGPL-3.0-only`). See [LICENSE](LICENSE) and [NOTICE.txt](NOTICE.txt) for license details and dependency notices.

Source code and build scripts: https://github.com/ejafee/geminilink
