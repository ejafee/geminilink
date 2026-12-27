// SPDX-License-Identifier: AGPL-3.0-only
//! End-to-end tests covering status-only mode, full MCP tools, OAuth pairing, approvals,
//! skills, folder escapes, recovery restores, processes, Git, and Stop cleanup semantics.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    body::{to_bytes, Body},
    http::Request,
    response::Response,
    Router,
};
use files::RecoveryStore;
use geminilink::{approval_to_dto, pairing_event_bridge, server, AppContext};
use policy::{
    ActivityLog, ApprovalBroker, ApprovalKind, ApprovalRequest, FolderGrants, SettingsStore,
    SkillsConfig, UiEvent,
};
use runtime::ProcessManager;
use serde_json::{json, Value};
use tokio::sync::mpsc as async_mpsc;
use tower::ServiceExt;

const ORIGIN: &str = "https://pc.example";
const CALLBACK: &str = "https://oauth-redirect.googleusercontent.com/r/full-workflow";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("geminilink-mcp-{label}-{pid}-{nanos}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct TestEnv {
    _root: TempDir,
    config_path: PathBuf,
    ctx: AppContext,
    events: mpsc::Receiver<UiEvent>,
    approvals_rx: mpsc::Receiver<ApprovalRequest>,
}

impl TestEnv {
    fn new(label: &str) -> Self {
        let root = TempDir::new(label);
        let config_path = root.path().join("config.json");
        let recovery_dir = root.path().join("recovery");
        let (events_tx, events_rx) = mpsc::channel();
        let (approval_tx, approval_rx) = mpsc::channel();

        let ctx = AppContext {
            approvals: Arc::new(ApprovalBroker::new(Some(approval_tx))),
            folders: Arc::new(FolderGrants::new()),
            skills: Arc::new(Mutex::new(
                SkillsConfig::load_from(&config_path).expect("load skills config"),
            )),
            settings: Arc::new(Mutex::new(
                SettingsStore::load_from(&config_path).expect("load settings store"),
            )),
            recovery: Arc::new(RecoveryStore::new(recovery_dir)),
            processes: Arc::new(ProcessManager::new()),
            activity: Arc::new(ActivityLog::new()),
            events: events_tx,
        };

        Self {
            _root: root,
            config_path,
            ctx,
            events: events_rx,
            approvals_rx: approval_rx,
        }
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let p = self._root.path().join(rel);
        fs::create_dir_all(&p).expect("create subdir");
        p
    }
}

struct DeciderHandle {
    stop: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<Vec<ApprovalRequest>>,
}

impl DeciderHandle {
    fn finish(self) -> Vec<ApprovalRequest> {
        self.stop.store(true, Ordering::SeqCst);
        self.handle.join().unwrap()
    }
}

fn spawn_auto_decide(
    broker: Arc<ApprovalBroker>,
    rx: mpsc::Receiver<ApprovalRequest>,
    allow: bool,
) -> DeciderHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let weak = Arc::downgrade(&broker);
    drop(broker);
    let handle = std::thread::spawn(move || {
        let mut seen = Vec::new();
        while !stop_flag.load(Ordering::SeqCst) {
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(req) => {
                    let Some(broker) = weak.upgrade() else {
                        break;
                    };
                    let id = req.id.clone();
                    seen.push(req);
                    assert!(broker.resolve(&id, allow), "resolve failed for {id}");
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        seen
    });
    DeciderHandle { stop, handle }
}

async fn rpc_raw(app: &Router, token: &str, data: Value) -> Value {
    let mut req = Request::post("/mcp")
        .header("host", "pc.example")
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .header("mcp-protocol-version", "2025-11-25");
    if !token.is_empty() {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::from(data.to_string())).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1_048_576).await.unwrap();
    assert_eq!(status, 200, "unexpected HTTP {status}: {bytes:?}");
    serde_json::from_slice(&bytes).unwrap()
}

async fn call_tool(app: &Router, token: &str, id: u64, name: &str, args: Value) -> (bool, String) {
    let reply = rpc_raw(
        app,
        token,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }),
    )
    .await;
    if let Some(err) = reply.get("error") {
        return (true, err.to_string());
    }
    let is_error = reply["result"]["isError"].as_bool().unwrap_or(false);
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    (is_error, text)
}

async fn body_text(r: Response) -> String {
    String::from_utf8(to_bytes(r.into_body(), 32_768).await.unwrap().to_vec()).unwrap()
}

fn norm(p: &Path) -> String {
    policy::display_path(p)
}

fn run_git(repo: &Path, args: &[&str]) {
    let status = Command::new("git.exe")
        .arg("-C")
        .arg(repo)
        .args(args)
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

#[cfg(windows)]
fn create_junction(link: &Path, target: &Path) -> bool {
    Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &link.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn approval_to_dto_maps_all_variants() {
    let cases = [
        (
            ApprovalKind::FolderRead {
                path: "C:\\work".into(),
            },
            "Allow folder read?",
        ),
        (
            ApprovalKind::FileCreate {
                path: "C:\\work\\a.txt".into(),
                preview: "+hi".into(),
            },
            "Approve file create?",
        ),
        (
            ApprovalKind::FileEdit {
                path: "C:\\work\\a.txt".into(),
                diff: "-a\n+b".into(),
            },
            "Approve file edit?",
        ),
        (
            ApprovalKind::FileDelete {
                path: "C:\\work\\a.txt".into(),
            },
            "Approve file delete?",
        ),
        (
            ApprovalKind::FileRestore {
                path: "C:\\work\\a.txt".into(),
                snapshot_id: "snap-1".into(),
                diff: None,
            },
            "Restore file copy?",
        ),
        (
            ApprovalKind::RunCommand {
                command: "Write-Output hi".into(),
                cwd: "C:\\work".into(),
            },
            "Run PowerShell command?",
        ),
        (
            ApprovalKind::StartProcess {
                command: "Start-Sleep 5".into(),
                cwd: "C:\\work".into(),
            },
            "Start background process?",
        ),
        (
            ApprovalKind::GitCreateBranch {
                repo: "C:\\work".into(),
                branch: "feat".into(),
            },
            "Create Git branch?",
        ),
        (
            ApprovalKind::GitCommit {
                repo: "C:\\work".into(),
                message: "msg".into(),
                preview: "diff".into(),
            },
            "Create Git commit?",
        ),
    ];

    for (idx, (kind, expected_title)) in cases.into_iter().enumerate() {
        let dto = approval_to_dto(&ApprovalRequest {
            id: format!("id-{idx}"),
            kind,
            summary: "summary".into(),
            detail: "detail".into(),
            created_at_ms: 0,
        });
        assert_eq!(dto.title, expected_title);
    }
}

#[tokio::test]
async fn status_only_mode_exposes_only_status_and_rejects_other_tools() {
    let env = TestEnv::new("status-only");
    let app = server(ORIGIN, env.ctx.clone(), true);

    let list = rpc_raw(
        &app,
        "",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .await;
    let tools = list["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "geminilink_status");
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);

    let (err_read, _) = call_tool(
        &app,
        "",
        2,
        "read_file",
        json!({"path":"C:\\Windows\\win.ini"}),
    )
    .await;
    assert!(err_read, "read_file must be rejected in status-only mode");

    let (err_cmd, _) = call_tool(
        &app,
        "",
        3,
        "run_command",
        json!({"command":"Write-Output hi","cwd":"C:\\"}),
    )
    .await;
    assert!(err_cmd, "run_command must be rejected in status-only mode");

    let (err_status, text) = call_tool(&app, "", 4, "geminilink_status", json!({})).await;
    assert!(!err_status);
    assert!(text.contains("Verification number"));

    let drained: Vec<_> = env.events.try_iter().collect();
    assert!(drained.contains(&UiEvent::GeminiConnected(true)));
    assert!(!env.ctx.activity.is_empty());
}

#[tokio::test]
async fn full_mode_oauth_pairing_and_status_emits_connected() {
    let env = TestEnv::new("oauth-full");
    let bridge = pairing_event_bridge(env.ctx.events.clone());
    let (decide_tx, decide_rx) = async_mpsc::channel(4);
    let app = pairing::router(
        ORIGIN.to_owned(),
        bridge,
        decide_rx,
        server(ORIGIN, env.ctx.clone(), false),
    );

    let reg = app
        .clone()
        .oneshot(
            Request::post("/register")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"redirect_uris":[CALLBACK],"token_endpoint_auth_method":"none"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reg.status(), 201);
    let reg_json: Value = serde_json::from_str(&body_text(reg).await).unwrap();
    let client_id = reg_json["client_id"].as_str().unwrap();

    let auth = app
        .clone()
        .oneshot(
            Request::get(format!(
                "/authorize?response_type=code&client_id={client_id}&redirect_uri={CALLBACK}&state=abc&code_challenge={CHALLENGE}&code_challenge_method=S256"
            ))
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(auth.status(), 200);
    let html = body_text(auth).await;
    let nonce = html
        .split("name=\"nonce\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();

    let pair_prompt = loop {
        match env.events.recv_timeout(Duration::from_secs(2)).unwrap() {
            UiEvent::PairPrompt(p) if !p.is_empty() => break p,
            _ => continue,
        }
    };
    let pin = pair_prompt
        .split_whitespace()
        .find(|tok| tok.len() == 6 && tok.bytes().all(|b| b.is_ascii_digit()))
        .expect("6-digit pin");

    decide_tx.send(true).await.unwrap();
    let confirm = app
        .clone()
        .oneshot(
            Request::post("/authorize")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("nonce={nonce}&pin={pin}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(confirm.status(), 303);
    let loc = confirm.headers()["location"].to_str().unwrap();
    let code = loc
        .split("code=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();

    let token_res = app
        .clone()
        .oneshot(
            Request::post("/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "grant_type=authorization_code&client_id={client_id}&code={code}&code_verifier={VERIFIER}&redirect_uri={CALLBACK}"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(token_res.status(), 200);
    let token_json: Value = serde_json::from_str(&body_text(token_res).await).unwrap();
    let access = token_json["access_token"].as_str().unwrap();

    let (is_err, text) = call_tool(&app, access, 1, "geminilink_status", json!({})).await;
    assert!(!is_err);
    assert!(text.contains("Verification number"));

    let mut saw_connected = false;
    while let Ok(ev) = env.events.try_recv() {
        if ev == UiEvent::GeminiConnected(true) {
            saw_connected = true;
        }
    }
    assert!(saw_connected, "expected UiEvent::GeminiConnected(true)");
}

#[tokio::test]
async fn skills_discovery_duplicates_and_boundary_rejection() {
    let env = TestEnv::new("skills");
    let src_a = env.dir("skills-a");
    let src_b = env.dir("skills-b");
    let outside = env.dir("outside");
    fs::write(outside.join("secret.txt"), "top secret").unwrap();

    let dup_a = src_a.join("obsidian");
    let dup_b = src_b.join("obsidian");
    fs::create_dir_all(&dup_a).unwrap();
    fs::create_dir_all(&dup_b).unwrap();
    fs::write(
        dup_a.join("SKILL.md"),
        "---\nname: obsidian\ndescription: First copy\n---\n# Obsidian A\n",
    )
    .unwrap();
    fs::write(
        dup_b.join("SKILL.md"),
        "---\nname: obsidian\ndescription: Second copy\n---\n# Obsidian B\n",
    )
    .unwrap();

    {
        let guard = env.ctx.skills.lock().unwrap();
        guard.add_trusted_dir(&src_a).unwrap();
        guard.add_trusted_dir(&src_b).unwrap();
    }

    let app = server(ORIGIN, env.ctx.clone(), false);
    let (is_err, raw) = call_tool(&app, "", 1, "list_skills", json!({})).await;
    assert!(!is_err, "{raw}");
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed["entries"].as_array().unwrap().len(), 2);
    let dups = parsed["duplicates"].as_array().unwrap();
    assert_eq!(dups.len(), 1);
    assert_eq!(dups[0]["name"], "obsidian");
    assert_eq!(dups[0]["sources"].as_array().unwrap().len(), 2);

    let (ok_err, content) = call_tool(
        &app,
        "",
        2,
        "read_skill",
        json!({"skill_dir": norm(&dup_a), "rel_path": "SKILL.md"}),
    )
    .await;
    assert!(!ok_err, "{content}");
    assert!(content.contains("Obsidian A"));

    let (trav_err, _) = call_tool(
        &app,
        "",
        3,
        "read_skill",
        json!({"skill_dir": norm(&dup_a), "rel_path": "..\\..\\outside\\secret.txt"}),
    )
    .await;
    assert!(trav_err, "parent traversal must be blocked");

    let (untrusted_err, _) = call_tool(
        &app,
        "",
        4,
        "read_skill",
        json!({"skill_dir": norm(&outside), "rel_path": "secret.txt"}),
    )
    .await;
    assert!(untrusted_err, "untrusted directory must be blocked");
}

#[tokio::test]
async fn folder_grant_read_search_and_escape_rejection() {
    let env = TestEnv::new("folders");
    let allowed = env.dir("workspace");
    let outside = env.dir("outside");
    fs::write(allowed.join("hello.txt"), "alpha\nbeta needle\ngamma\n").unwrap();
    fs::write(outside.join("private.txt"), "do not read").unwrap();

    let app = server(ORIGIN, env.ctx.clone(), false);

    // Denied before grant.
    let (pre_err, _) = call_tool(
        &app,
        "",
        1,
        "read_file",
        json!({"path": norm(&allowed.join("hello.txt"))}),
    )
    .await;
    assert!(pre_err);

    // Approve folder access.
    let TestEnv {
        approvals_rx, ctx, ..
    } = env;
    let decider = spawn_auto_decide(Arc::clone(&ctx.approvals), approvals_rx, true);
    let (grant_err, grant_msg) = call_tool(
        &app,
        "",
        2,
        "request_folder_access",
        json!({"path": norm(&allowed)}),
    )
    .await;
    assert!(!grant_err, "{grant_msg}");

    let (list_err, list_out) =
        call_tool(&app, "", 3, "list_files", json!({"path": norm(&allowed)})).await;
    assert!(!list_err, "{list_out}");
    assert!(list_out.contains("hello.txt"));

    let (search_err, search_out) = call_tool(
        &app,
        "",
        4,
        "search_files",
        json!({"path": norm(&allowed), "content_query": "needle"}),
    )
    .await;
    assert!(!search_err, "{search_out}");
    assert!(search_out.contains("beta needle"));

    let (read_err, read_out) = call_tool(
        &app,
        "",
        5,
        "read_file",
        json!({"path": norm(&allowed.join("hello.txt")), "start_line": 2, "end_line": 2}),
    )
    .await;
    assert!(!read_err, "{read_out}");
    assert_eq!(read_out.trim(), "2: beta needle");

    #[cfg(windows)]
    {
        let junction = allowed.join("escape_link");
        if create_junction(&junction, &outside) {
            let (esc_err, _) = call_tool(
                &app,
                "",
                6,
                "read_file",
                json!({"path": norm(&junction.join("private.txt"))}),
            )
            .await;
            let _ = fs::remove_dir(&junction);
            assert!(esc_err, "junction escape must be rejected");
        }
    }

    drop(app);
    drop(ctx);
    let seen = decider.finish();
    assert_eq!(seen.len(), 1);
    assert!(matches!(seen[0].kind, ApprovalKind::FolderRead { .. }));
}

#[tokio::test]
async fn file_create_edit_deny_allow_and_restore_with_external_diff() {
    let env = TestEnv::new("files-restore");
    let workspace = env.dir("work");
    let file_path = workspace.join("note.txt");
    env.ctx.folders.grant(&workspace).unwrap();

    // First test denial path leaves disk untouched.
    let app = server(ORIGIN, env.ctx.clone(), false);
    let broker_for_deny = Arc::clone(&env.ctx.approvals);
    let rx = env.approvals_rx;

    let (create_deny_task, create_allow_req) = {
        let app_clone = app.clone();
        let target = norm(&file_path);
        let h = tokio::spawn(async move {
            call_tool(
                &app_clone,
                "",
                1,
                "create_file",
                json!({"path": target, "content": "line 1\nline 2\n"}),
            )
            .await
        });
        let req =
            tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(5)).unwrap())
                .await
                .unwrap();
        assert!(matches!(req.kind, ApprovalKind::FileCreate { .. }));
        assert!(broker_for_deny.resolve(&req.id, false));
        (h.await.unwrap(), req)
    };
    assert!(create_deny_task.0, "denied create_file must fail");
    assert!(
        !file_path.exists(),
        "denied create_file must not write disk"
    );
    assert!(create_allow_req.detail.contains("+line 1"));

    // Now test approve create -> approve edit -> external modify -> preview & approve restore.
    let (new_tx, new_rx) = mpsc::channel();
    let mut ctx2 = env.ctx.clone();
    ctx2.approvals = Arc::new(ApprovalBroker::new(Some(new_tx)));
    let app2 = server(ORIGIN, ctx2.clone(), false);
    let decider = spawn_auto_decide(Arc::clone(&ctx2.approvals), new_rx, true);

    let (ce, cm) = call_tool(
        &app2,
        "",
        2,
        "create_file",
        json!({"path": norm(&file_path), "content": "line 1\nline 2\n"}),
    )
    .await;
    assert!(!ce, "{cm}");
    assert_eq!(fs::read_to_string(&file_path).unwrap(), "line 1\nline 2\n");

    let (ee, em) = call_tool(
        &app2,
        "",
        3,
        "edit_file",
        json!({"path": norm(&file_path), "old_text": "line 2", "new_text": "line two"}),
    )
    .await;
    assert!(!ee, "{em}");
    assert_eq!(
        fs::read_to_string(&file_path).unwrap(),
        "line 1\nline two\n"
    );

    let (le, list_raw) = call_tool(
        &app2,
        "",
        4,
        "list_recovery_copies",
        json!({"path": norm(&file_path)}),
    )
    .await;
    assert!(!le, "{list_raw}");
    let copies: Value = serde_json::from_str(&list_raw).unwrap();
    let snap_id = copies[0]["id"].as_str().unwrap().to_owned();

    // External modification triggers diff warning in restore approval preview.
    fs::write(&file_path, "line 1\nexternal edit\n").unwrap();
    let (re, rm) = call_tool(
        &app2,
        "",
        5,
        "restore_file",
        json!({"snapshot_id": snap_id}),
    )
    .await;
    assert!(!re, "{rm}");
    assert_eq!(fs::read_to_string(&file_path).unwrap(), "line 1\nline 2\n");

    drop(app2);
    drop(ctx2);
    let seen = decider.finish();
    assert_eq!(seen.len(), 3);
    assert!(matches!(seen[0].kind, ApprovalKind::FileCreate { .. }));
    assert!(matches!(seen[1].kind, ApprovalKind::FileEdit { .. }));
    match &seen[2].kind {
        ApprovalKind::FileRestore { diff, .. } => {
            let d = diff.as_deref().unwrap_or("");
            assert!(d.contains("-external edit"), "expected external diff: {d}");
            assert!(d.contains("+line 2"), "expected restore diff: {d}");
        }
        other => panic!("expected FileRestore, got {other:?}"),
    }
}

#[tokio::test]
async fn command_deny_allow_and_process_lifecycle_kills_child() {
    let env = TestEnv::new("runtime-tools");
    let work = env.dir("work");
    let marker = work.join("side_effect.txt");

    // Denial prevents side effect.
    let app_deny = server(ORIGIN, env.ctx.clone(), false);
    let rx = env.approvals_rx;
    let decider_deny = spawn_auto_decide(Arc::clone(&env.ctx.approvals), rx, false);
    let (de, _) = call_tool(
        &app_deny,
        "",
        1,
        "run_command",
        json!({
            "command": format!("Set-Content -Path '{}' -Value 'bad'", marker.display()),
            "cwd": norm(&work)
        }),
    )
    .await;
    assert!(de);
    assert!(!marker.exists(), "denied command must not run");
    drop(app_deny);

    // Approval runs command and manages background process + child cleanup.
    let (tx, rx2) = mpsc::channel();
    let mut ctx = env.ctx.clone();
    ctx.approvals = Arc::new(ApprovalBroker::new(Some(tx)));
    drop(env.ctx.approvals);
    let _ = decider_deny.finish();
    let app = server(ORIGIN, ctx.clone(), false);
    let decider = spawn_auto_decide(Arc::clone(&ctx.approvals), rx2, true);

    let (re, out_json) = call_tool(
        &app,
        "",
        2,
        "run_command",
        json!({"command": "Write-Output 'hello-from-ps'", "cwd": norm(&work), "timeout_secs": 15}),
    )
    .await;
    assert!(!re, "{out_json}");
    let out: Value = serde_json::from_str(&out_json).unwrap();
    assert_eq!(out["exit_code"], 0);
    assert!(out["stdout"].as_str().unwrap().contains("hello-from-ps"));

    let (se, start_json) = call_tool(
        &app,
        "",
        3,
        "start_process",
        json!({
            "command": "$c = Start-Process powershell.exe -ArgumentList '-NoProfile','-Command','Start-Sleep 60' -WindowStyle Hidden -PassThru; Write-Output $c.Id; [Console]::Out.Flush(); Start-Sleep 60",
            "cwd": norm(&work)
        }),
    )
    .await;
    assert!(!se, "{start_json}");
    let proc_info: Value = serde_json::from_str(&start_json).unwrap();
    let proc_id = proc_info["id"].as_str().unwrap().to_owned();

    // Wait briefly for child PID line to appear.
    let mut child_pid: Option<u32> = None;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let (oe, text) = call_tool(
            &app,
            "",
            4,
            "read_process_output",
            json!({"id": proc_id, "tail_lines": 10}),
        )
        .await;
        if !oe {
            child_pid = text.lines().find_map(|l| l.trim().parse::<u32>().ok());
            if child_pid.is_some() {
                break;
            }
        }
    }
    let child_pid = child_pid.expect("child pid printed");

    let (ke, km) = call_tool(&app, "", 5, "stop_process", json!({"id": proc_id})).await;
    assert!(!ke, "{km}");

    // Verify child PID is gone after Job Object stop.
    let alive = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("if (Get-Process -Id {child_pid} -ErrorAction SilentlyContinue) {{ exit 0 }} else {{ exit 1 }}"),
        ])
        .status()
        .unwrap()
        .success();
    assert!(!alive, "child process {child_pid} should be terminated");

    drop(app);
    drop(ctx);
    let _ = decider.finish();
}

#[tokio::test]
async fn git_inspect_branch_and_commit_in_temp_repo() {
    let env = TestEnv::new("git-tools");
    let repo = env.dir("repo");
    env.ctx.folders.grant(&repo).unwrap();

    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["config", "user.name", "Test User"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    run_git(&repo, &["add", "README.md"]);
    run_git(&repo, &["commit", "-m", "initial"]);

    fs::write(repo.join("README.md"), "hello\nupdated\n").unwrap();

    let TestEnv {
        approvals_rx, ctx, ..
    } = env;
    let app = server(ORIGIN, ctx.clone(), false);
    let decider = spawn_auto_decide(Arc::clone(&ctx.approvals), approvals_rx, true);

    let (se, status) = call_tool(&app, "", 1, "git_status", json!({"repo": norm(&repo)})).await;
    assert!(!se, "{status}");
    assert!(status.contains("README.md"));

    let (de, diff) = call_tool(&app, "", 2, "git_diff", json!({"repo": norm(&repo)})).await;
    assert!(!de, "{diff}");
    assert!(diff.contains("+updated"));

    let (le, log) = call_tool(
        &app,
        "",
        3,
        "git_log",
        json!({"repo": norm(&repo), "limit": 5}),
    )
    .await;
    assert!(!le, "{log}");
    assert!(log.contains("initial"));

    let (be, bmsg) = call_tool(
        &app,
        "",
        4,
        "git_create_branch",
        json!({"repo": norm(&repo), "branch": "feat/test", "checkout": true}),
    )
    .await;
    assert!(!be, "{bmsg}");
    assert!(bmsg.contains("feat/test"));

    let (ce, cmsg) = call_tool(
        &app,
        "",
        5,
        "git_commit",
        json!({"repo": norm(&repo), "message": "update readme", "paths": ["README.md"]}),
    )
    .await;
    assert!(!ce, "{cmsg}");
    assert!(cmsg.contains("update readme"));

    let (le2, log2) = call_tool(
        &app,
        "",
        6,
        "git_log",
        json!({"repo": norm(&repo), "limit": 5}),
    )
    .await;
    assert!(!le2, "{log2}");
    assert!(log2.contains("update readme"));

    drop(app);
    drop(ctx);
    let seen = decider.finish();
    assert_eq!(seen.len(), 2);
    assert!(matches!(seen[0].kind, ApprovalKind::GitCreateBranch { .. }));
    assert!(matches!(seen[1].kind, ApprovalKind::GitCommit { .. }));
}

#[tokio::test]
async fn stop_semantics_cancel_approvals_clear_folders_and_preserve_skills() {
    let env = TestEnv::new("stop-semantics");
    let work = env.dir("work");
    let skills_dir = env.dir("trusted-skills");

    env.ctx.folders.grant(&work).unwrap();
    {
        let guard = env.ctx.skills.lock().unwrap();
        guard.add_trusted_dir(&skills_dir).unwrap();
    }

    let broker = Arc::clone(&env.ctx.approvals);
    let pending_task = tokio::spawn(async move {
        broker
            .request(
                ApprovalKind::FolderRead { path: norm(&work) },
                "pending".into(),
                "detail".into(),
                Duration::from_secs(30),
            )
            .await
    });

    // Wait until request is queued.
    let _req = tokio::task::spawn_blocking(move || {
        env.approvals_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
    })
    .await
    .unwrap();

    // Simulate Stop cleanup.
    env.ctx.approvals.cancel_all();
    env.ctx.folders.clear();
    env.ctx.processes.stop_all();

    let res = pending_task.await.unwrap();
    assert_eq!(res, Err(policy::ApprovalError::Cancelled));
    assert!(env.ctx.folders.list().is_empty());

    // Simulate restart: fresh FolderGrants is empty, reloaded SkillsConfig retains trusted dir.
    let reloaded_skills = SkillsConfig::load_from(&env.config_path).unwrap();
    let trusted = reloaded_skills.trusted_dirs();
    assert_eq!(trusted.len(), 1);
    assert_eq!(
        norm(&trusted[0]),
        norm(&fs::canonicalize(&skills_dir).unwrap())
    );
}
