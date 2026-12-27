//! Background process manager backed by Windows Job Objects.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::RuntimeError;

const MAX_OUTPUT_LINES: usize = 500;
const MAX_LINE_BYTES: usize = 4096;
const STOP_REAP_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

/// Public snapshot of a managed background process.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessInfo {
    pub id: String,
    pub command: String,
    pub cwd: PathBuf,
    pub pid: u32,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub started_at_unix_secs: u64,
}

struct ManagedProcess {
    info: ProcessInfo,
    child: Child,
    #[cfg(windows)]
    job: Option<crate::job::JobObject>,
    output: Arc<Mutex<VecDeque<String>>>,
}

impl ManagedProcess {
    fn poll_exit(&mut self) {
        if !self.info.running {
            return;
        }
        if let Ok(Some(status)) = self.child.try_wait() {
            self.info.running = false;
            self.info.exit_code = status.code();
            #[cfg(windows)]
            {
                self.job = None;
            }
        }
    }

    fn terminate_and_wait(&mut self) -> bool {
        self.poll_exit();
        if !self.info.running {
            return false;
        }

        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            let _ = job.terminate(1);
            drop(job);
        } else {
            let _ = self.child.kill();
        }

        #[cfg(not(windows))]
        let _ = self.child.kill();

        let deadline = std::time::Instant::now() + STOP_REAP_TIMEOUT;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.info.running = false;
                    self.info.exit_code = status.code();
                    break;
                }
                Ok(None) if std::time::Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    self.info.running = false;
                    break;
                }
            }
        }

        true
    }
}

struct ProcessManagerInner {
    next_id: AtomicU64,
    processes: Mutex<HashMap<String, Arc<Mutex<ManagedProcess>>>>,
}

impl Drop for ProcessManagerInner {
    fn drop(&mut self) {
        let entries: Vec<Arc<Mutex<ManagedProcess>>> = {
            let map = self.processes.lock().unwrap_or_else(|e| e.into_inner());
            map.values().cloned().collect()
        };
        for entry in entries {
            let mut proc = entry.lock().unwrap_or_else(|e| e.into_inner());
            let _ = proc.terminate_and_wait();
        }
    }
}

/// Thread-safe manager for background PowerShell processes.
///
/// Every spawned process is owned by a Windows Job Object configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so stopping a process or dropping the last manager clone
/// terminates the parent and all descendant processes.
#[derive(Clone)]
pub struct ProcessManager {
    inner: Arc<ProcessManagerInner>,
}

impl Default for ProcessManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(ProcessManagerInner {
                next_id: AtomicU64::new(1),
                processes: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Spawns a background PowerShell command inside a Job Object in `cwd`.
    pub fn start(&self, command: &str, cwd: &Path) -> Result<ProcessInfo, RuntimeError> {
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

        #[cfg(windows)]
        let job = crate::job::JobObject::new()?;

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
        .stderr(Stdio::piped());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn()?;

        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            if let Err(err) = job.assign_process(child.as_raw_handle()) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        }

        let pid = child.id();
        let output = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_OUTPUT_LINES)));

        if let Some(stdout) = child.stdout.take() {
            spawn_reader_thread(stdout, Arc::clone(&output));
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_reader_thread(stderr, Arc::clone(&output));
        }

        let seq = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("proc-{seq}");
        let started_at_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let info = ProcessInfo {
            id: id.clone(),
            command: command.to_string(),
            cwd: cwd.to_path_buf(),
            pid,
            running: true,
            exit_code: None,
            started_at_unix_secs,
        };

        let managed = Arc::new(Mutex::new(ManagedProcess {
            info: info.clone(),
            child,
            #[cfg(windows)]
            job: Some(job),
            output,
        }));

        let mut map = self
            .inner
            .processes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.insert(id, managed);

        Ok(info)
    }

    /// Returns snapshots for all tracked processes, polling current exit status.
    pub fn list(&self) -> Vec<ProcessInfo> {
        let entries: Vec<Arc<Mutex<ManagedProcess>>> = {
            let map = self
                .inner
                .processes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.values().cloned().collect()
        };

        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let mut proc = entry.lock().unwrap_or_else(|e| e.into_inner());
            proc.poll_exit();
            out.push(proc.info.clone());
        }
        out.sort_by_key(|info| info.started_at_unix_secs);
        out
    }

    /// Returns up to the last `tail_lines` sanitized output lines for process `id`.
    pub fn read_output(&self, id: &str, tail_lines: usize) -> Result<Vec<String>, RuntimeError> {
        let output = {
            let map = self
                .inner
                .processes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let entry = map
                .get(id)
                .ok_or_else(|| RuntimeError::NotFound(format!("process '{id}'")))?;
            let proc = entry.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(&proc.output)
        };

        let lines = output.lock().unwrap_or_else(|e| e.into_inner());
        if tail_lines == 0 {
            return Ok(Vec::new());
        }
        let skip = lines.len().saturating_sub(tail_lines);
        Ok(lines.iter().skip(skip).cloned().collect())
    }

    /// Stops process `id` and all of its descendants immediately via its Job Object.
    ///
    /// Returns `Ok(true)` if the process was running and terminated, `Ok(false)` if it had already
    /// exited, or `Err(RuntimeError::NotFound(_))` if `id` is unknown.
    pub fn stop(&self, id: &str) -> Result<bool, RuntimeError> {
        let entry = {
            let map = self
                .inner
                .processes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.get(id)
                .cloned()
                .ok_or_else(|| RuntimeError::NotFound(format!("process '{id}'")))?
        };

        let mut proc = entry.lock().unwrap_or_else(|e| e.into_inner());
        Ok(proc.terminate_and_wait())
    }

    /// Terminates every running process managed by this instance.
    pub fn stop_all(&self) {
        let entries: Vec<Arc<Mutex<ManagedProcess>>> = {
            let map = self
                .inner
                .processes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.values().cloned().collect()
        };

        for entry in entries {
            let mut proc = entry.lock().unwrap_or_else(|e| e.into_inner());
            let _ = proc.terminate_and_wait();
        }
    }
}

fn spawn_reader_thread<R: Read + Send + 'static>(reader: R, output: Arc<Mutex<VecDeque<String>>>) {
    let _ = thread::Builder::new()
        .name("geminilink-proc-reader".into())
        .spawn(move || {
            let mut buf_reader = BufReader::new(reader);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                match read_bounded_line(&mut buf_reader, &mut raw, MAX_LINE_BYTES) {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = sanitize_line(&String::from_utf8_lossy(&raw));
                        let mut ring = output.lock().unwrap_or_else(|e| e.into_inner());
                        if ring.len() >= MAX_OUTPUT_LINES {
                            ring.pop_front();
                        }
                        ring.push_back(line);
                    }
                    Err(_) => break,
                }
            }
        });
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        let newline_pos = available.iter().position(|&b| b == b'\n');
        let consume = match newline_pos {
            Some(pos) => pos + 1,
            None => available.len(),
        };
        if out.len() < max_bytes {
            let take = consume.min(max_bytes - out.len());
            out.extend_from_slice(&available[..take]);
        }
        reader.consume(consume);
        total += consume;
        if newline_pos.is_some() {
            return Ok(total);
        }
    }
}

fn sanitize_line(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch == '\r' || ch == '\n' {
            continue;
        }
        if ch.is_control() && ch != '\t' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}
