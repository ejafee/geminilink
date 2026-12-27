// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::path_util::normalize_path_key;

/// Action category requiring explicit user approval before execution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ApprovalKind {
    FolderRead {
        path: String,
    },
    FileCreate {
        path: String,
        preview: String,
    },
    FileEdit {
        path: String,
        diff: String,
    },
    FileDelete {
        path: String,
    },
    FileRestore {
        path: String,
        snapshot_id: String,
        diff: Option<String>,
    },
    RunCommand {
        command: String,
        cwd: String,
    },
    StartProcess {
        command: String,
        cwd: String,
    },
    GitCreateBranch {
        repo: String,
        branch: String,
    },
    GitCommit {
        repo: String,
        message: String,
        preview: String,
    },
}

impl ApprovalKind {
    fn dedup_key(&self) -> DedupKey {
        match self {
            ApprovalKind::FolderRead { path } => DedupKey::FolderRead(normalize_path_key(path)),
            ApprovalKind::FileCreate { path, preview } => {
                DedupKey::FileCreate(normalize_path_key(path), normalize_text(preview))
            }
            ApprovalKind::FileEdit { path, diff } => {
                DedupKey::FileEdit(normalize_path_key(path), normalize_text(diff))
            }
            ApprovalKind::FileDelete { path } => DedupKey::FileDelete(normalize_path_key(path)),
            ApprovalKind::FileRestore {
                path,
                snapshot_id,
                diff,
            } => DedupKey::FileRestore(
                normalize_path_key(path),
                normalize_text(snapshot_id),
                diff.as_deref().map(normalize_text),
            ),
            ApprovalKind::RunCommand { command, cwd } => {
                DedupKey::RunCommand(normalize_text(command), normalize_path_key(cwd))
            }
            ApprovalKind::StartProcess { command, cwd } => {
                DedupKey::StartProcess(normalize_text(command), normalize_path_key(cwd))
            }
            ApprovalKind::GitCreateBranch { repo, branch } => {
                DedupKey::GitCreateBranch(normalize_path_key(repo), normalize_text(branch))
            }
            ApprovalKind::GitCommit {
                repo,
                message,
                preview,
            } => DedupKey::GitCommit(
                normalize_path_key(repo),
                normalize_text(message),
                normalize_text(preview),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum DedupKey {
    FolderRead(String),
    FileCreate(String, String),
    FileEdit(String, String),
    FileDelete(String),
    FileRestore(String, String, Option<String>),
    RunCommand(String, String),
    StartProcess(String, String),
    GitCreateBranch(String, String),
    GitCommit(String, String, String),
}

fn normalize_text(s: &str) -> String {
    s.replace("\r\n", "\n").trim().to_owned()
}

/// Pending approval request presented to the user.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub id: String,
    pub kind: ApprovalKind,
    pub summary: String,
    pub detail: String,
    pub created_at_ms: u64,
}

/// Failure modes for approval requests (all fail closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalError {
    Timeout,
    Cancelled,
    DuplicatePending,
    ChannelClosed,
}

impl fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApprovalError::Timeout => write!(f, "approval request timed out"),
            ApprovalError::Cancelled => write!(f, "approval request cancelled"),
            ApprovalError::DuplicatePending => {
                write!(f, "identical approval request is already pending")
            }
            ApprovalError::ChannelClosed => write!(f, "approval notification channel closed"),
        }
    }
}

impl Error for ApprovalError {}

struct PendingEntry {
    request: ApprovalRequest,
    key: DedupKey,
    tx: oneshot::Sender<Result<bool, ApprovalError>>,
}

struct BrokerState {
    notify: Option<mpsc::Sender<ApprovalRequest>>,
    pending: VecDeque<PendingEntry>,
}

struct PendingGuard {
    state: Arc<Mutex<BrokerState>>,
    id: String,
    active: bool,
}

impl PendingGuard {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = state.pending.iter().position(|e| e.request.id == self.id) {
                state.pending.remove(pos);
            }
        }
    }
}

/// Thread-safe FIFO approval broker with deduplication, fail-closed timeout, and global cancel.
#[derive(Clone)]
pub struct ApprovalBroker {
    state: Arc<Mutex<BrokerState>>,
}

impl ApprovalBroker {
    /// Default wait duration before a pending approval fails closed.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

    pub fn new(notify: Option<mpsc::Sender<ApprovalRequest>>) -> Self {
        Self {
            state: Arc::new(Mutex::new(BrokerState {
                notify,
                pending: VecDeque::new(),
            })),
        }
    }

    /// Returns all currently pending requests in FIFO order.
    pub fn pending_list(&self) -> Vec<ApprovalRequest> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pending.iter().map(|e| e.request.clone()).collect()
    }

    /// Enqueues an approval request and waits up to `wait` for a decision.
    ///
    /// Returns `Ok(true)` if allowed once, `Ok(false)` if denied, or an `ApprovalError`
    /// (failing closed) on duplicate pending requests, channel closure, cancellation, or timeout.
    pub async fn request(
        &self,
        kind: ApprovalKind,
        summary: String,
        detail: String,
        wait: Duration,
    ) -> Result<bool, ApprovalError> {
        let key = kind.dedup_key();
        let id = Uuid::new_v4().to_string();
        let req = ApprovalRequest {
            id: id.clone(),
            kind,
            summary,
            detail,
            created_at_ms: now_ms(),
        };

        let (tx, rx) = oneshot::channel();
        let notify_tx = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.pending.iter().any(|entry| entry.key == key) {
                return Err(ApprovalError::DuplicatePending);
            }
            state.pending.push_back(PendingEntry {
                request: req.clone(),
                key,
                tx,
            });
            state.notify.clone()
        };

        let mut guard = PendingGuard {
            state: Arc::clone(&self.state),
            id: id.clone(),
            active: true,
        };

        if let Some(sender) = notify_tx {
            if sender.send(req).is_err() {
                return Err(ApprovalError::ChannelClosed);
            }
        }

        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(decision)) => {
                guard.disarm();
                decision
            }
            Ok(Err(_)) => Err(ApprovalError::ChannelClosed),
            Err(_) => Err(ApprovalError::Timeout),
        }
    }

    /// Resolves a pending request by ID. Returns `false` for unknown or stale IDs.
    pub fn resolve(&self, id: &str, allow: bool) -> bool {
        let entry = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(pos) = state.pending.iter().position(|e| e.request.id == id) else {
                return false;
            };
            state.pending.remove(pos)
        };

        match entry {
            Some(pending) => pending.tx.send(Ok(allow)).is_ok(),
            None => false,
        }
    }

    /// Cancels every pending approval request with `ApprovalError::Cancelled`.
    pub fn cancel_all(&self) {
        let drained: Vec<PendingEntry> = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.pending.drain(..).collect()
        };

        for entry in drained {
            let _ = entry.tx.send(Err(ApprovalError::Cancelled));
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
