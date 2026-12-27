#![cfg_attr(windows, windows_subsystem = "windows")]
mod tunnel;

use std::path::Path;
use std::sync::{
    mpsc::{self, Receiver, Sender},
    Arc, Mutex,
};
use std::time::Duration;

use files::RecoveryStore;
use geminilink::{pairing_event_bridge, restore_with_approval, server, AppContext};
use policy::{
    display_path, ActivityCategory, ActivityLog, ActivityStatus, AppSettings, ApprovalBroker,
    ApprovalRequest, FolderGrants, SettingsStore, SkillsConfig, UiCommand, UiEvent,
};
use runtime::ProcessManager;
use tokio::{net::TcpListener, sync::mpsc as channel};

type Result<T> = std::result::Result<T, &'static str>;

enum SessionCmd {
    PairDecision(bool),
    Stop,
}

async fn session(
    ctx: AppContext,
    status_only: bool,
    mut session_cmds: channel::Receiver<SessionCmd>,
) -> Result<()> {
    let origin = tunnel::origin().await?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| "Local socket unavailable.")?;
    let port = listener
        .local_addr()
        .map_err(|_| "Missing local address.")?
        .port();

    let (decide, decisions) = channel::channel(1);
    let legacy_events = pairing_event_bridge(ctx.events.clone());
    let app = pairing::router(
        origin.clone(),
        legacy_events.clone(),
        decisions,
        server(&origin, ctx.clone(), status_only),
    );
    let mut http_server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut funnel = tunnel::open(port, &origin, &legacy_events).await?;

    let mode_label = if status_only {
        "status-only"
    } else {
        "full tools"
    };
    ctx.emit(UiEvent::Url(format!("{origin}/mcp")));
    ctx.emit(UiEvent::GeminiConnected(false));
    ctx.emit(UiEvent::Status("Waiting for Gemini".into()));
    ctx.emit(UiEvent::Log(format!("Started {mode_label} service")));
    ctx.record_activity(
        ActivityCategory::Connection,
        ActivityStatus::Ok,
        format!("Started {mode_label} service"),
    );

    loop {
        tokio::select! {
            _ = &mut http_server => {
                let _ = funnel.kill().await;
                return Err("Local server stopped unexpectedly.");
            }
            _ = funnel.wait() => {
                http_server.abort();
                return Err("Funnel disconnected.");
            }
            msg = session_cmds.recv() => match msg {
                Some(SessionCmd::PairDecision(allow)) => {
                    let _ = decide.try_send(allow);
                }
                Some(SessionCmd::Stop) | None => break,
            }
        }
    }

    http_server.abort();
    let _ = funnel.kill().await;
    Ok(())
}

fn spawn_local_restore(ctx: AppContext, snapshot_id: String) {
    let _ = std::thread::Builder::new()
        .name("geminilink-ui-restore".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                ctx.emit(UiEvent::Notice("Failed to start restore runtime.".into()));
                return;
            };
            let result = rt.block_on(restore_with_approval(&ctx, &snapshot_id, false));
            match result {
                Ok(msg) => ctx.emit(UiEvent::Notice(msg)),
                Err(err) => ctx.emit(UiEvent::Notice(err)),
            }
        });
}

fn handle_shared_command(cmd: UiCommand, ctx: &AppContext, server_running: bool) {
    match cmd {
        UiCommand::ApprovalDecision { id, allow } => {
            if ctx.approvals.resolve(&id, allow) {
                ctx.emit_pending_approvals();
            }
        }
        UiCommand::RevokeFolder { path } => {
            let removed = ctx.folders.revoke(Path::new(&path));
            ctx.emit_folders();
            if removed {
                ctx.record_activity(
                    ActivityCategory::Approval,
                    ActivityStatus::Ok,
                    format!("Revoked folder grant {path}"),
                );
            }
        }
        UiCommand::ClearFolders => {
            ctx.folders.clear();
            ctx.emit_folders();
            ctx.record_activity(
                ActivityCategory::Approval,
                ActivityStatus::Ok,
                "Cleared all folder grants",
            );
        }
        UiCommand::AddSkillDir { path } => {
            let res = {
                let guard = ctx.skills.lock().unwrap_or_else(|e| e.into_inner());
                guard.add_trusted_dir(Path::new(&path))
            };
            match res {
                Ok(added) => {
                    ctx.emit_skills();
                    ctx.record_activity(
                        ActivityCategory::Skill,
                        ActivityStatus::Ok,
                        format!("Trusted skill folder {}", display_path(&added)),
                    );
                }
                Err(err) => {
                    ctx.emit(UiEvent::Notice(format!(
                        "Could not add skill folder: {err}"
                    )));
                }
            }
        }
        UiCommand::RemoveSkillDir { path } => {
            let res = {
                let guard = ctx.skills.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove_trusted_dir(Path::new(&path))
            };
            match res {
                Ok(true) => {
                    ctx.emit_skills();
                    ctx.record_activity(
                        ActivityCategory::Skill,
                        ActivityStatus::Ok,
                        format!("Removed trusted skill folder {path}"),
                    );
                }
                Ok(false) => {
                    ctx.emit_skills();
                }
                Err(err) => {
                    ctx.emit(UiEvent::Notice(format!(
                        "Could not remove skill folder: {err}"
                    )));
                }
            }
        }
        UiCommand::RescanSkills => {
            ctx.emit_skills();
            ctx.record_activity(
                ActivityCategory::Skill,
                ActivityStatus::Ok,
                "Rescanned trusted skill folders",
            );
        }
        UiCommand::StopProcess { id } => match ctx.processes.stop(&id) {
            Ok(stopped) => {
                ctx.emit_processes();
                ctx.record_activity(
                    ActivityCategory::Process,
                    ActivityStatus::Ok,
                    if stopped {
                        format!("Stopped process {id}")
                    } else {
                        format!("Process {id} had already exited")
                    },
                );
            }
            Err(err) => {
                ctx.emit_processes();
                ctx.emit(UiEvent::Notice(format!(
                    "Could not stop process {id}: {err}"
                )));
            }
        },
        UiCommand::RequestRestore { snapshot_id } => {
            spawn_local_restore(ctx.clone(), snapshot_id);
        }
        UiCommand::RefreshState => {
            ctx.emit_all();
        }
        UiCommand::UpdateSettings(next) => {
            let (prev_mode, res) = {
                let guard = ctx.settings.lock().unwrap_or_else(|e| e.into_inner());
                let prev = guard.get().status_only_mode;
                let next_settings = AppSettings {
                    recovery_retention_days: next.recovery_retention_days,
                    recovery_max_mb: next.recovery_max_mb,
                    status_only_mode: next.status_only_mode,
                };
                (prev, guard.set(next_settings))
            };
            match res {
                Ok(()) => {
                    ctx.emit_settings();
                    if server_running && prev_mode != next.status_only_mode {
                        ctx.emit(UiEvent::Notice(
                            "Restart the server to apply the tool mode change.".into(),
                        ));
                    }
                    ctx.record_activity(
                        ActivityCategory::Connection,
                        ActivityStatus::Ok,
                        "Updated settings",
                    );
                }
                Err(err) => {
                    ctx.emit_settings();
                    ctx.emit(UiEvent::Notice(format!("Could not save settings: {err}")));
                }
            }
        }
        UiCommand::Start | UiCommand::Stop | UiCommand::Exit | UiCommand::PairDecision { .. } => {}
    }
}

fn cleanup_after_stop(ctx: &AppContext) {
    ctx.approvals.cancel_all();
    ctx.folders.clear();
    ctx.processes.stop_all();
    ctx.emit_pending_approvals();
    ctx.emit_folders();
    ctx.emit_processes();
    ctx.emit(UiEvent::GeminiConnected(false));
    ctx.emit(UiEvent::PairPrompt(String::new()));
    ctx.emit(UiEvent::Url(String::new()));
}

fn build_context(events: Sender<UiEvent>) -> AppContext {
    let config_path = policy::default_config_path();
    let skills = SkillsConfig::load_from(&config_path)
        .or_else(|_| SkillsConfig::load_default())
        .expect("initialize skills config");
    let settings = SettingsStore::load_from(&config_path)
        .or_else(|_| SettingsStore::load_default())
        .expect("initialize settings store");
    let recovery_root = RecoveryStore::default_root()
        .unwrap_or_else(|_| std::env::temp_dir().join("geminilink-recovery"));
    let (approval_notify_tx, approval_notify_rx) = mpsc::channel::<ApprovalRequest>();
    let approvals = Arc::new(ApprovalBroker::new(Some(approval_notify_tx)));

    let ctx = AppContext {
        approvals: Arc::clone(&approvals),
        folders: Arc::new(FolderGrants::new()),
        skills: Arc::new(Mutex::new(skills)),
        settings: Arc::new(Mutex::new(settings)),
        recovery: Arc::new(RecoveryStore::new(recovery_root)),
        processes: Arc::new(ProcessManager::new()),
        activity: Arc::new(ActivityLog::new()),
        events,
    };

    let bridge_ctx = ctx.clone();
    let _ = std::thread::Builder::new()
        .name("geminilink-approval-bridge".into())
        .spawn(move || {
            for _req in approval_notify_rx {
                bridge_ctx.emit_pending_approvals();
            }
        });

    ctx
}

// Dropping the per-run runtime destroys all in-memory OAuth grants and server state.
fn worker(commands: Receiver<UiCommand>, events: Sender<UiEvent>) {
    let ctx = build_context(events);
    ctx.emit_all();
    ctx.emit(UiEvent::GeminiConnected(false));
    ctx.emit(UiEvent::Status("Stopped".into()));

    while let Ok(msg) = commands.recv() {
        match msg {
            UiCommand::Exit => {
                cleanup_after_stop(&ctx);
                return;
            }
            UiCommand::Start => {}
            other => {
                handle_shared_command(other, &ctx, false);
                continue;
            }
        }

        let status_only = {
            let guard = ctx.settings.lock().unwrap_or_else(|e| e.into_inner());
            guard.get().status_only_mode
        };

        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            ctx.emit(UiEvent::Status("Error starting runtime".into()));
            continue;
        };

        let (session_tx, session_rx) = channel::channel(8);
        let mut task = runtime.spawn(session(ctx.clone(), status_only, session_rx));
        let mut should_exit = false;
        let mut user_stopped = false;

        let result = runtime.block_on(async {
            loop {
                tokio::select! {
                    end = &mut task => return end.unwrap_or(Err("Server failed.")),
                    _ = tokio::time::sleep(Duration::from_millis(30)) => {
                        loop {
                            match commands.try_recv() {
                                Ok(UiCommand::Stop) => {
                                    user_stopped = true;
                                    let _ = session_tx.try_send(SessionCmd::Stop);
                                    let _ = tokio::time::timeout(Duration::from_millis(500), &mut task).await;
                                    return Ok(());
                                }
                                Ok(UiCommand::Exit) => {
                                    should_exit = true;
                                    let _ = session_tx.try_send(SessionCmd::Stop);
                                    let _ = tokio::time::timeout(Duration::from_millis(500), &mut task).await;
                                    return Ok(());
                                }
                                Ok(UiCommand::PairDecision { allow }) => {
                                    let _ = session_tx.try_send(SessionCmd::PairDecision(allow));
                                }
                                Ok(UiCommand::Start) => {}
                                Ok(other) => {
                                    handle_shared_command(other, &ctx, true);
                                }
                                Err(mpsc::TryRecvError::Empty) => break,
                                Err(mpsc::TryRecvError::Disconnected) => {
                                    should_exit = true;
                                    let _ = session_tx.try_send(SessionCmd::Stop);
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
            }
        });

        task.abort();
        drop(runtime);
        cleanup_after_stop(&ctx);

        if should_exit {
            return;
        }
        match result {
            Ok(()) if user_stopped => {
                ctx.emit(UiEvent::Status("Stopped".into()));
                ctx.record_activity(
                    ActivityCategory::Connection,
                    ActivityStatus::Ok,
                    "Stopped server",
                );
            }
            Ok(()) => {
                ctx.emit(UiEvent::Status("Stopped".into()));
            }
            Err(e) => {
                ctx.emit(UiEvent::Status(format!("Error. {e}")));
                ctx.record_activity(
                    ActivityCategory::Connection,
                    ActivityStatus::Error,
                    format!("Server stopped with error: {e}"),
                );
            }
        }
    }
}

fn main() {
    let (commands, rx) = mpsc::channel::<UiCommand>();
    let (events, updates) = mpsc::channel::<UiEvent>();
    let task = std::thread::spawn(move || worker(rx, events));
    desktop::run(commands, updates);
    let _ = task.join();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "Requires explicit permission for a temporary public Tailscale Funnel"]
    async fn temporary_funnel() {
        let origin = tunnel::origin().await.expect("Tailscale preflight");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        let (_keep, decisions) = channel::channel(1);
        let app = pairing::router(
            origin.clone(),
            tx.clone(),
            decisions,
            geminilink::probe(&origin, tx.clone()),
        );
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        let status = tokio::process::Command::new("python")
            .args([
                "-B",
                "verification/smoke.py",
                &format!("http://127.0.0.1:{port}"),
                &origin,
            ])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let mut child = match tunnel::open(port, &origin, &tx).await {
            Ok(child) => child,
            Err(e) => {
                for line in rx.try_iter().filter(|v| v.starts_with("setup:")) {
                    println!("{line}");
                }
                panic!("{e}");
            }
        };
        let result = tokio::process::Command::new("curl.exe")
            .args([
                "--silent",
                "--max-time",
                "15",
                "--retry",
                "2",
                "--retry-delay",
                "2",
                "--output",
                "NUL",
                "--write-out",
                "%{http_code}",
                &format!("{origin}/mcp"),
            ])
            .output()
            .await;
        child.kill().await.unwrap();
        task.abort();
        assert_eq!(result.unwrap().stdout, b"401");
    }
}
