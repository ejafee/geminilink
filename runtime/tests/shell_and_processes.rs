//! Integration tests for PowerShell command runner and Job Object process manager.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use runtime::{run_command, ProcessManager, RuntimeError, MAX_OUTPUT_BYTES};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "geminilink-runtime-{prefix}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn is_pid_alive(pid: u32) -> bool {
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &format!("Get-Process -Id {pid} -ErrorAction Stop | Out-Null"),
        ])
        .output()
        .expect("run Get-Process check");
    output.status.success()
}

fn wait_until_pid_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !is_pid_alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[tokio::test]
async fn run_command_captures_stdout_stderr_and_exit_code() {
    let tmp = TempDir::new("shell-basic");
    let res = run_command(
        "Write-Output 'hello-out'; [Console]::Error.WriteLine('hello-err'); exit 7",
        &tmp.0,
        Duration::from_secs(15),
    )
    .await
    .expect("run_command succeeds");

    assert!(!res.timed_out);
    assert!(!res.truncated);
    assert_eq!(res.exit_code, Some(7));
    assert!(res.stdout.contains("hello-out"), "stdout: {:?}", res.stdout);
    assert!(res.stderr.contains("hello-err"), "stderr: {:?}", res.stderr);
}

#[tokio::test]
async fn run_command_rejects_invalid_cwd_and_empty_command() {
    let tmp = TempDir::new("shell-invalid");
    let missing = tmp.0.join("does-not-exist");

    let err = run_command("Write-Output ok", &missing, Duration::from_secs(5))
        .await
        .expect_err("missing cwd rejected");
    assert!(matches!(err, RuntimeError::InvalidCwd(_)));

    let file_path = tmp.0.join("not-a-dir.txt");
    std::fs::write(&file_path, "x").expect("write file");
    let err = run_command("Write-Output ok", &file_path, Duration::from_secs(5))
        .await
        .expect_err("file cwd rejected");
    assert!(matches!(err, RuntimeError::InvalidCwd(_)));

    let err = run_command("   ", &tmp.0, Duration::from_secs(5))
        .await
        .expect_err("empty command rejected");
    assert!(matches!(err, RuntimeError::InvalidInput(_)));
}

#[tokio::test]
async fn run_command_timeout_kills_stuck_process() {
    let tmp = TempDir::new("shell-timeout");
    let started = Instant::now();
    let res = run_command("Start-Sleep -Seconds 30", &tmp.0, Duration::from_secs(1))
        .await
        .expect("timeout returns Ok(CommandResult)");

    assert!(res.timed_out, "expected timed_out == true");
    assert!(res.exit_code.is_none());
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "timed-out command took too long: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn run_command_truncates_large_output() {
    let tmp = TempDir::new("shell-truncate");
    let res = run_command(
        "[Console]::Out.Write('A' * 300000)",
        &tmp.0,
        Duration::from_secs(20),
    )
    .await
    .expect("large output command succeeds");

    assert!(!res.timed_out);
    assert!(res.truncated, "expected truncated == true");
    assert_eq!(res.stdout.len(), MAX_OUTPUT_BYTES);
    assert_eq!(res.exit_code, Some(0));
}

#[test]
fn process_manager_stop_kills_parent_and_child_tree() {
    let tmp = TempDir::new("proc-tree");
    let manager = ProcessManager::new();

    let cmd = "$c = Start-Process powershell -ArgumentList '-NoProfile -Command Start-Sleep 60' -PassThru; Write-Output $c.Id; [Console]::Out.Flush(); Start-Sleep 60";
    let info = manager.start(cmd, &tmp.0).expect("start parent process");
    let parent_pid = info.pid;

    let deadline = Instant::now() + Duration::from_secs(15);
    let child_pid: u32 = loop {
        let lines = manager.read_output(&info.id, 20).expect("read output");
        if let Some(pid) = lines.iter().find_map(|l| l.trim().parse::<u32>().ok()) {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "child PID never printed; output={lines:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };

    assert!(
        is_pid_alive(parent_pid),
        "parent pid {parent_pid} should be alive before stop"
    );
    assert!(
        is_pid_alive(child_pid),
        "child pid {child_pid} should be alive before stop"
    );

    let stopped = manager.stop(&info.id).expect("stop process");
    assert!(stopped, "first stop should return true");

    assert!(
        wait_until_pid_gone(parent_pid, Duration::from_secs(5)),
        "parent pid {parent_pid} was still alive after stop"
    );
    assert!(
        wait_until_pid_gone(child_pid, Duration::from_secs(5)),
        "child pid {child_pid} was still alive after stop"
    );

    let stopped_again = manager.stop(&info.id).expect("second stop succeeds");
    assert!(!stopped_again, "second stop should return false");

    let missing = manager.stop("proc-does-not-exist");
    assert!(matches!(missing, Err(RuntimeError::NotFound(_))));
}

#[test]
fn process_manager_stop_all_cleans_up_multiple_processes() {
    let tmp = TempDir::new("proc-stop-all");
    let manager = ProcessManager::new();

    let p1 = manager
        .start("Start-Sleep -Seconds 60", &tmp.0)
        .expect("start p1");
    let p2 = manager
        .start("Start-Sleep -Seconds 60", &tmp.0)
        .expect("start p2");

    let list_before = manager.list();
    assert_eq!(list_before.len(), 2);
    assert!(list_before.iter().all(|p| p.running));

    manager.stop_all();

    let list_after = manager.list();
    assert_eq!(list_after.len(), 2);
    assert!(list_after.iter().all(|p| !p.running));
    assert!(
        wait_until_pid_gone(p1.pid, Duration::from_secs(5)),
        "p1 pid {} still alive after stop_all",
        p1.pid
    );
    assert!(
        wait_until_pid_gone(p2.pid, Duration::from_secs(5)),
        "p2 pid {} still alive after stop_all",
        p2.pid
    );
}

#[test]
fn process_manager_output_ring_buffer_and_sanitization() {
    let tmp = TempDir::new("proc-ring");
    let manager = ProcessManager::new();

    let cmd = "1..550 | ForEach-Object { Write-Output (\"line-\" + $_ + \"`t\" + [char]0x07) }";
    let info = manager.start(cmd, &tmp.0).expect("start emitter");

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let list = manager.list();
        if list.iter().any(|p| p.id == info.id && !p.running) {
            break;
        }
        assert!(Instant::now() < deadline, "emitter did not finish in time");
        std::thread::sleep(Duration::from_millis(100));
    }

    // Give reader thread a moment to drain trailing buffered bytes.
    std::thread::sleep(Duration::from_millis(150));

    let all = manager.read_output(&info.id, 1000).expect("read all");
    assert_eq!(all.len(), 500, "ring buffer must cap at 500 lines");
    assert!(all.last().unwrap().contains("line-550"));
    assert!(all
        .iter()
        .all(|line| !line.contains('\r') && !line.contains('\n')));
    assert!(all.iter().all(|line| !line.contains('\x07')));

    let tail = manager.read_output(&info.id, 5).expect("read tail");
    assert_eq!(tail.len(), 5);
    assert!(tail[4].contains("line-550"));
}
