// SPDX-License-Identifier: AGPL-3.0-only
//! Shared UI <-> Backend IPC protocol for geminilink.

use serde::{Deserialize, Serialize};

/// Snapshot of a pending approval request shown in the desktop UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApprovalDto {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub detail: String,
}

/// Summary of an approved folder read grant (in-memory only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderGrantDto {
    pub path: String,
}

/// Summary of a trusted skill directory (persisted across restarts).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedSkillDirDto {
    pub path: String,
    pub skill_count: usize,
}

/// Duplicate skill name reported across multiple trusted directories.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateSkillDto {
    pub name: String,
    pub sources: Vec<String>,
}

/// Full Skills tab snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsSnapshotDto {
    pub dirs: Vec<TrustedSkillDirDto>,
    pub total_skills: usize,
    pub duplicates: Vec<DuplicateSkillDto>,
}

/// Summary of a running or recently exited background process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessDto {
    pub id: String,
    pub command: String,
    pub cwd: String,
    pub pid: u32,
    pub running: bool,
    pub exit_code: Option<i32>,
}

/// Summary of a saved file recovery copy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryDto {
    pub id: String,
    pub original_path: String,
    pub created_at_unix_secs: u64,
    pub size_bytes: u64,
    pub reason: String,
}

/// Recent activity row displayed in the Activity tab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityDto {
    pub id: u64,
    pub timestamp_ms: u64,
    pub category: String,
    pub status: String,
    pub message: String,
}

/// Persisted user settings reflected in the Settings tab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsDto {
    pub recovery_retention_days: u32,
    pub recovery_max_mb: u64,
    pub status_only_mode: bool,
}

impl Default for SettingsDto {
    fn default() -> Self {
        Self {
            recovery_retention_days: 7,
            recovery_max_mb: 500,
            status_only_mode: true,
        }
    }
}

/// Messages sent from the backend worker to the native Windows UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiEvent {
    Status(String),
    Url(String),
    SetupLink(String),
    GeminiConnected(bool),
    PairPrompt(String),
    ApprovalPending(Option<PendingApprovalDto>),
    ApprovalQueueCount(usize),
    Folders(Vec<FolderGrantDto>),
    Skills(SkillsSnapshotDto),
    Processes(Vec<ProcessDto>),
    Recovery(Vec<RecoveryDto>),
    Activity(Vec<ActivityDto>),
    Log(String),
    Settings(SettingsDto),
    Notice(String),
}

/// Commands sent from the native Windows UI to the backend worker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiCommand {
    Start,
    Stop,
    Exit,
    PairDecision { allow: bool },
    ApprovalDecision { id: String, allow: bool },
    RevokeFolder { path: String },
    ClearFolders,
    AddSkillDir { path: String },
    RemoveSkillDir { path: String },
    RescanSkills,
    StopProcess { id: String },
    RequestRestore { snapshot_id: String },
    RefreshState,
    UpdateSettings(SettingsDto),
}
