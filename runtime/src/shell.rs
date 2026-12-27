//! Bounded PowerShell command runner with Job Object tree termination.

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::RuntimeError;

/// Default timeout for one-shot commands.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// Hard upper bound for one-shot command timeouts.
pub const MAX_COMMAND_TIMEOUT: Duration = Duration::from_secs(300);

/// Maximum bytes retained per output stream (stdout and stderr).
pub const MAX_OUTPUT_BYTES: usize = 256 * 1024;

const READ_CHUNK_BYTES: usize = 8 * 1024;
const TERMINATE_REAP_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

/// Result of running a one-shot PowerShell command.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub truncated: bool,
}

#[derive(Default)]
struct BoundedBuffer {
    bytes: Vec<u8>,
    truncated: bool,
}

impl BoundedBuffer {
    fn push(&mut self, chunk: &[u8], cap: usize) {
        if self.bytes.len() >= cap {
            if !chunk.is_empty() {
                self.truncated = true;
            }
            return;
        }
        let remaining = cap - self.bytes.len();
        if chunk.len() > remaining {
            self.bytes.extend_from_slice(&chunk[..remaining]);
            self.truncated = true;
        } else {
            self.bytes.extend_from_slice(chunk);
        }
    }

    fn into_string_and_flag(self) -> (String, bool) {
        (
            String::from_utf8_lossy(&self.bytes).into_owned(),
            self.truncated,
        )
    }
}

/// Ensures the Job Object is terminated and closed if `run_command` is cancelled/dropped early.
#[cfg(windows)]
struct KillOnDropJob(Option<crate::job::JobObject>);

#[cfg(windows)]
impl KillOnDropJob {
    fn terminate_and_close(&mut self) {
        if let Some(job) = self.0.take() {
            let _ = job.terminate(1);
            drop(job);
        }
    }

    /// Closes the job handle after normal completion (which also reaps any remaining
    /// children via `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) without calling `TerminateJobObject`.
    fn disarm(&mut self) {
        self.0 = None;
    }
}

#[cfg(windows)]
impl Drop for KillOnDropJob {
    fn drop(&mut self) {
        self.terminate_and_close();
    }
}

async fn drain_into_buffer<R: AsyncRead + Unpin>(
    mut reader: R,
    buf: Arc<Mutex<BoundedBuffer>>,
    cap: usize,
) -> std::io::Result<()> {
    let mut chunk = vec![0u8; READ_CHUNK_BYTES];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if let Ok(mut guard) = buf.lock() {
            guard.push(&chunk[..n], cap);
        }
    }
    Ok(())
}

/// Runs a PowerShell command in `cwd` as the current user without elevating or creating a window.
///
/// On Windows, the spawned process is immediately placed into a Job Object configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so timeouts or future cancellation terminate the entire
/// process tree.
pub async fn run_command(
    command: &str,
    cwd: &Path,
    timeout_dur: Duration,
) -> Result<CommandResult, RuntimeError> {
    if command.trim().is_empty() {
        return Err(RuntimeError::InvalidInput(
            "command must not be empty".into(),
        ));
    }
    if !cwd.exists() {
        return Err(RuntimeError::InvalidCwd(format!(
            "directory does not exist: {}",
            cwd.display()
        )));
    }
    if !cwd.is_dir() {
        return Err(RuntimeError::InvalidCwd(format!(
            "path is not a directory: {}",
            cwd.display()
        )));
    }

    let effective_timeout = timeout_dur.min(MAX_COMMAND_TIMEOUT);
    let started = Instant::now();

    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        command,
    ])
    .current_dir(cwd)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn()?;

    #[cfg(windows)]
    let mut job_guard = {
        let job = crate::job::JobObject::new()?;
        if let Some(raw_handle) = child.raw_handle() {
            if let Err(err) = job.assign_process(raw_handle) {
                let _ = child.start_kill();
                return Err(err);
            }
        }
        KillOnDropJob(Some(job))
    };

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| RuntimeError::Io("failed to capture stdout pipe".into()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| RuntimeError::Io("failed to capture stderr pipe".into()))?;

    let stdout_buf = Arc::new(Mutex::new(BoundedBuffer::default()));
    let stderr_buf = Arc::new(Mutex::new(BoundedBuffer::default()));

    let stdout_task = tokio::spawn(drain_into_buffer(
        stdout_pipe,
        Arc::clone(&stdout_buf),
        MAX_OUTPUT_BYTES,
    ));
    let stderr_task = tokio::spawn(drain_into_buffer(
        stderr_pipe,
        Arc::clone(&stderr_buf),
        MAX_OUTPUT_BYTES,
    ));

    let wait_result = tokio::time::timeout(effective_timeout, child.wait()).await;

    let (exit_code, timed_out) = match wait_result {
        Ok(Ok(status)) => {
            #[cfg(windows)]
            job_guard.disarm();
            (status.code(), false)
        }
        Ok(Err(err)) => {
            #[cfg(windows)]
            job_guard.terminate_and_close();
            stdout_task.abort();
            stderr_task.abort();
            return Err(RuntimeError::Io(err.to_string()));
        }
        Err(_) => {
            #[cfg(windows)]
            job_guard.terminate_and_close();
            #[cfg(not(windows))]
            let _ = child.start_kill();
            let _ = tokio::time::timeout(TERMINATE_REAP_TIMEOUT, child.wait()).await;
            (None, true)
        }
    };

    let drain_deadline = Duration::from_secs(2);
    let _ = tokio::time::timeout(drain_deadline, async {
        let _ = stdout_task.await;
        let _ = stderr_task.await;
    })
    .await;

    let (stdout, stdout_trunc) =
        std::mem::take(&mut *stdout_buf.lock().unwrap_or_else(|e| e.into_inner()))
            .into_string_and_flag();
    let (stderr, stderr_trunc) =
        std::mem::take(&mut *stderr_buf.lock().unwrap_or_else(|e| e.into_inner()))
            .into_string_and_flag();

    Ok(CommandResult {
        exit_code,
        stdout,
        stderr,
        duration_ms: started.elapsed().as_millis() as u64,
        timed_out,
        truncated: stdout_trunc || stderr_trunc,
    })
}
