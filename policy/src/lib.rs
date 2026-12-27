// SPDX-License-Identifier: AGPL-3.0-only
//! Approval broker, in-memory folder grants, persistent skills trust, settings, and activity log.

pub mod activity;
pub mod approvals;
mod config;
pub mod folders;
pub mod ipc;
mod path_util;
pub mod settings;
pub mod skills;

pub use activity::{
    sanitize_message, ActivityCategory, ActivityEntry, ActivityLog, ActivityStatus,
};
pub use approvals::{ApprovalBroker, ApprovalError, ApprovalKind, ApprovalRequest};
pub use config::default_config_path;
pub use folders::{display_path, FolderError, FolderGrants};
pub use ipc::{
    ActivityDto, DuplicateSkillDto, FolderGrantDto, PendingApprovalDto, ProcessDto, RecoveryDto,
    SettingsDto, SkillsSnapshotDto, TrustedSkillDirDto, UiCommand, UiEvent,
};
pub use settings::{AppSettings, SettingsError, SettingsStore};
pub use skills::{DuplicateSkill, SkillEntry, SkillError, SkillInventory, SkillsConfig};
