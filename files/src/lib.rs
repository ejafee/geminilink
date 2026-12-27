// SPDX-License-Identifier: AGPL-3.0-only
//! File listing, search, unified diffs, atomic edits, and bounded recovery snapshots.

pub mod diff;
pub mod ops;
pub mod recovery;

pub use diff::{unified_diff, DiffResult, DEFAULT_CONTEXT, MAX_DIFF_BYTES, MAX_LCS_CELLS};
pub use ops::{
    apply_delete, apply_write, list_entries, preview_create, preview_edit, preview_replace,
    read_file_lines, search_files, DirEntryInfo, EditPreview, SearchMatch, MAX_READ_OUTPUT_BYTES,
    MAX_SEARCH_FILE_BYTES,
};
pub use recovery::{CleanupReport, RecoveryStore, RestorePreview, SnapshotMeta};

use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Errors produced by file operations and recovery snapshot management.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileError {
    Io(String),
    NotFound(PathBuf),
    AlreadyExists(PathBuf),
    InvalidInput(String),
    InvalidUtf8(PathBuf),
    NoMatch { path: PathBuf },
    AmbiguousMatch { path: PathBuf, count: usize },
    SnapshotNotFound(String),
    Serialization(String),
    IntegrityMismatch(String),
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileError::Io(msg) => write!(f, "I/O error: {msg}"),
            FileError::NotFound(path) => write!(f, "File not found: {}", path.display()),
            FileError::AlreadyExists(path) => {
                write!(f, "File already exists: {}", path.display())
            }
            FileError::InvalidInput(msg) => write!(f, "Invalid input: {msg}"),
            FileError::InvalidUtf8(path) => {
                write!(f, "File is not valid UTF-8: {}", path.display())
            }
            FileError::NoMatch { path } => {
                write!(f, "Target text not found in {}", path.display())
            }
            FileError::AmbiguousMatch { path, count } => {
                write!(
                    f,
                    "Target text matched {count} times in {} (expected exactly 1)",
                    path.display()
                )
            }
            FileError::SnapshotNotFound(id) => write!(f, "Recovery snapshot not found: {id}"),
            FileError::Serialization(msg) => write!(f, "Serialization error: {msg}"),
            FileError::IntegrityMismatch(msg) => {
                write!(f, "Snapshot integrity mismatch: {msg}")
            }
        }
    }
}

impl std::error::Error for FileError {}

impl From<std::io::Error> for FileError {
    fn from(err: std::io::Error) -> Self {
        FileError::Io(err.to_string())
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub(crate) fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), FileError> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if !parent.exists() {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let tmp_name = format!(".{file_name}.geminilink-{}.tmp", Uuid::new_v4().simple());
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> Result<(), FileError> {
        let mut tmp_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        tmp_file.write_all(bytes)?;
        tmp_file.sync_all()?;
        drop(tmp_file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

pub(crate) fn display_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().replace('\\', "/"))
}

pub(crate) fn normalize_path_for_display(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path
}
