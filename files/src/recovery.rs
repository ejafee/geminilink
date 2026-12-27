// SPDX-License-Identifier: AGPL-3.0-only
//! Bounded recovery snapshot store with expiry/size cleanup and safe restore previews.

use crate::diff::{unified_diff, DiffResult, DEFAULT_CONTEXT};
use crate::{atomic_write_bytes, display_label, normalize_path_for_display, sha256_hex, FileError};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const SECONDS_PER_DAY: u64 = 86_400;

/// Metadata stored alongside each `<id>.bin` recovery snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub id: String,
    pub original_path: PathBuf,
    pub created_at_unix_secs: u64,
    pub size_bytes: u64,
    pub sha256: String,
    pub post_write_sha256: Option<String>,
    pub reason: String,
}

/// Summary returned by snapshot cleanup runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CleanupReport {
    pub expired_removed: usize,
    pub overflow_removed: usize,
    pub bytes_freed: u64,
}

/// Preview generated before restoring a snapshot back to its original path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestorePreview {
    pub snapshot: SnapshotMeta,
    pub current_exists: bool,
    pub changed_since_snapshot: bool,
    pub diff: Option<DiffResult>,
}

/// File-backed recovery snapshot store (`<id>.bin` + `<id>.json` under `root`).
#[derive(Debug, Clone)]
pub struct RecoveryStore {
    root: PathBuf,
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn validate_snapshot_id(id: &str) -> Result<(), FileError> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(FileError::InvalidInput(format!(
            "Invalid snapshot ID: {id}"
        )));
    }
    Ok(())
}

fn paths_match(a: &Path, b: &Path) -> bool {
    let na = normalize_path_for_display(fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf()));
    let nb = normalize_path_for_display(fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf()));
    #[cfg(windows)]
    {
        na.to_string_lossy()
            .replace('/', "\\")
            .eq_ignore_ascii_case(&nb.to_string_lossy().replace('/', "\\"))
    }
    #[cfg(not(windows))]
    {
        na == nb
    }
}

impl RecoveryStore {
    /// Creates a recovery store backed by `root`.
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Returns the store's root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the default Windows recovery directory (`%LOCALAPPDATA%\geminilink\recovery`).
    pub fn default_root() -> Result<PathBuf, FileError> {
        let local_app_data = std::env::var_os("LOCALAPPDATA").ok_or_else(|| {
            FileError::InvalidInput("LOCALAPPDATA environment variable is not set".to_string())
        })?;
        Ok(PathBuf::from(local_app_data)
            .join("geminilink")
            .join("recovery"))
    }

    fn bin_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.bin"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    fn load_meta(&self, id: &str) -> Result<SnapshotMeta, FileError> {
        validate_snapshot_id(id)?;
        let path = self.meta_path(id);
        if !path.exists() {
            return Err(FileError::SnapshotNotFound(id.to_string()));
        }
        let data = fs::read_to_string(&path)?;
        serde_json::from_str(&data).map_err(|e| FileError::Serialization(e.to_string()))
    }

    fn load_all_meta(&self) -> Vec<SnapshotMeta> {
        let Ok(read_dir) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut items = Vec::new();
        for entry in read_dir.filter_map(Result::ok) {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(data) = fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(meta) = serde_json::from_str::<SnapshotMeta>(&data) {
                items.push(meta);
            }
        }
        items
    }

    fn remove_snapshot_files(&self, meta: &SnapshotMeta) -> u64 {
        let bin = self.bin_path(&meta.id);
        let bin_len = fs::metadata(&bin)
            .map(|m| m.len())
            .unwrap_or(meta.size_bytes);
        let _ = fs::remove_file(&bin);
        let _ = fs::remove_file(self.meta_path(&meta.id));
        bin_len
    }

    fn load_verified_bytes(&self, id: &str) -> Result<(SnapshotMeta, Vec<u8>), FileError> {
        let meta = self.load_meta(id)?;
        let bin = self.bin_path(id);
        if !bin.exists() {
            return Err(FileError::SnapshotNotFound(id.to_string()));
        }
        let bytes = fs::read(&bin)?;
        let actual_sha = sha256_hex(&bytes);
        if actual_sha != meta.sha256 {
            return Err(FileError::IntegrityMismatch(format!(
                "Snapshot {id} expected sha256 {} but found {actual_sha}",
                meta.sha256
            )));
        }
        Ok((meta, bytes))
    }

    /// Saves a snapshot of `path` using the current wall-clock time and runs bounded cleanup.
    pub fn save_snapshot(
        &self,
        path: &Path,
        reason: &str,
        retention_days: u32,
        max_bytes: u64,
    ) -> Result<SnapshotMeta, FileError> {
        self.save_snapshot_at(path, reason, current_unix_secs(), retention_days, max_bytes)
    }

    /// Saves a snapshot of `path` stamped with `now_unix_secs`, then prunes expired and
    /// overflowing older snapshots (keeping the newly created snapshot intact).
    pub fn save_snapshot_at(
        &self,
        path: &Path,
        reason: &str,
        now_unix_secs: u64,
        retention_days: u32,
        max_bytes: u64,
    ) -> Result<SnapshotMeta, FileError> {
        if !path.exists() {
            return Err(FileError::NotFound(path.to_path_buf()));
        }
        if !path.is_file() {
            return Err(FileError::InvalidInput(format!(
                "Cannot snapshot non-file path: {}",
                path.display()
            )));
        }

        fs::create_dir_all(&self.root)?;
        let bytes = fs::read(path)?;
        let sha256 = sha256_hex(&bytes);
        let size_bytes = bytes.len() as u64;
        let id = format!("{now_unix_secs}-{}", Uuid::new_v4().simple());
        let original_path = normalize_path_for_display(
            fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        );

        let meta = SnapshotMeta {
            id: id.clone(),
            original_path,
            created_at_unix_secs: now_unix_secs,
            size_bytes,
            sha256,
            post_write_sha256: None,
            reason: reason.to_string(),
        };

        atomic_write_bytes(&self.bin_path(&id), &bytes)?;
        let json = serde_json::to_string_pretty(&meta)
            .map_err(|e| FileError::Serialization(e.to_string()))?;
        if let Err(err) = atomic_write_bytes(&self.meta_path(&id), json.as_bytes()) {
            let _ = fs::remove_file(self.bin_path(&id));
            return Err(err);
        }

        let _ = self.cleanup_internal(now_unix_secs, retention_days, max_bytes, Some(&id))?;
        Ok(meta)
    }

    /// Records the SHA-256 hash of the file written right after this snapshot was captured.
    pub fn set_post_write_sha256(&self, id: &str, post_sha: &str) -> Result<(), FileError> {
        let mut meta = self.load_meta(id)?;
        meta.post_write_sha256 = Some(post_sha.to_string());
        let json = serde_json::to_string_pretty(&meta)
            .map_err(|e| FileError::Serialization(e.to_string()))?;
        atomic_write_bytes(&self.meta_path(id), json.as_bytes())
    }

    fn cleanup_internal(
        &self,
        now_unix_secs: u64,
        retention_days: u32,
        max_bytes: u64,
        protected_id: Option<&str>,
    ) -> Result<CleanupReport, FileError> {
        if !self.root.exists() {
            return Ok(CleanupReport::default());
        }

        let cutoff =
            now_unix_secs.saturating_sub((retention_days as u64).saturating_mul(SECONDS_PER_DAY));
        let all = self.load_all_meta();
        let mut report = CleanupReport::default();
        let mut remaining = Vec::new();

        // Phase 1: remove snapshots strictly older than retention_days * 86400.
        for meta in all {
            if protected_id != Some(meta.id.as_str()) && meta.created_at_unix_secs < cutoff {
                report.bytes_freed = report
                    .bytes_freed
                    .saturating_add(self.remove_snapshot_files(&meta));
                report.expired_removed += 1;
            } else {
                remaining.push(meta);
            }
        }

        // Phase 2: remove oldest remaining snapshots until total stored bytes <= max_bytes.
        remaining.sort_by(|a, b| {
            a.created_at_unix_secs
                .cmp(&b.created_at_unix_secs)
                .then_with(|| a.id.cmp(&b.id))
        });

        let mut total_bytes: u64 = remaining.iter().map(|m| m.size_bytes).sum();
        for meta in remaining {
            if total_bytes <= max_bytes {
                break;
            }
            if protected_id == Some(meta.id.as_str()) {
                continue;
            }
            let freed = self.remove_snapshot_files(&meta);
            total_bytes = total_bytes.saturating_sub(meta.size_bytes);
            report.bytes_freed = report.bytes_freed.saturating_add(freed);
            report.overflow_removed += 1;
        }

        Ok(report)
    }

    /// Removes expired snapshots first, then oldest remaining snapshots until total bytes <= `max_bytes`.
    pub fn cleanup_at(
        &self,
        now_unix_secs: u64,
        retention_days: u32,
        max_bytes: u64,
    ) -> Result<CleanupReport, FileError> {
        self.cleanup_internal(now_unix_secs, retention_days, max_bytes, None)
    }

    /// Lists stored snapshots newest-first, optionally filtered to a single original file path.
    pub fn list_snapshots(&self, filter_path: Option<&Path>) -> Vec<SnapshotMeta> {
        let mut items: Vec<SnapshotMeta> = self
            .load_all_meta()
            .into_iter()
            .filter(|meta| match filter_path {
                Some(target) => paths_match(&meta.original_path, target),
                None => true,
            })
            .collect();

        items.sort_by(|a, b| {
            b.created_at_unix_secs
                .cmp(&a.created_at_unix_secs)
                .then_with(|| b.id.cmp(&a.id))
        });
        items
    }

    /// Compares the current file on disk against the snapshot and optional `post_write_sha256`.
    pub fn prepare_restore(&self, snapshot_id: &str) -> Result<RestorePreview, FileError> {
        let (snapshot, snapshot_bytes) = self.load_verified_bytes(snapshot_id)?;
        let label = display_label(&snapshot.original_path);
        let snapshot_text = if snapshot_bytes.contains(&0) {
            None
        } else {
            std::str::from_utf8(&snapshot_bytes).ok()
        };

        if !snapshot.original_path.exists() {
            let diff = snapshot_text.map(|snap| unified_diff(&label, "", snap, DEFAULT_CONTEXT));
            return Ok(RestorePreview {
                snapshot,
                current_exists: false,
                changed_since_snapshot: true,
                diff,
            });
        }

        let current_bytes = fs::read(&snapshot.original_path)?;
        let current_sha = sha256_hex(&current_bytes);

        let changed_since_snapshot = match &snapshot.post_write_sha256 {
            Some(post_sha) => current_sha != *post_sha && current_sha != snapshot.sha256,
            None => current_sha != snapshot.sha256,
        };

        let diff = if current_sha == snapshot.sha256 {
            None
        } else {
            let current_text = if current_bytes.contains(&0) {
                None
            } else {
                std::str::from_utf8(&current_bytes).ok()
            };
            match (current_text, snapshot_text) {
                (Some(cur), Some(snap)) => Some(unified_diff(&label, cur, snap, DEFAULT_CONTEXT)),
                _ => None,
            }
        };

        Ok(RestorePreview {
            snapshot,
            current_exists: true,
            changed_since_snapshot,
            diff,
        })
    }

    /// Saves a safety snapshot if the current file exists and differs, then atomically restores
    /// the exact bytes of `snapshot_id` to its original path.
    pub fn apply_restore(
        &self,
        snapshot_id: &str,
        retention_days: u32,
        max_bytes: u64,
    ) -> Result<PathBuf, FileError> {
        let (snapshot, snapshot_bytes) = self.load_verified_bytes(snapshot_id)?;
        let target = snapshot.original_path.clone();

        let mut safety_id = None;
        if target.exists() {
            let current_bytes = fs::read(&target)?;
            let current_sha = sha256_hex(&current_bytes);
            if current_sha != snapshot.sha256 {
                let safety = self.save_snapshot(
                    &target,
                    "pre-restore safety backup",
                    retention_days,
                    max_bytes,
                )?;
                safety_id = Some(safety.id);
            }
        }

        atomic_write_bytes(&target, &snapshot_bytes)?;

        if let Some(id) = safety_id {
            let _ = self.set_post_write_sha256(&id, &snapshot.sha256);
        }

        Ok(target)
    }
}
