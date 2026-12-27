// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

pub use crate::path_util::display_path;
use crate::path_util::{path_starts_with, paths_eq};

/// Errors produced when granting or validating access to a filesystem path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderError {
    NotApproved(PathBuf),
    InvalidPath(String),
    EscapeAttempt(PathBuf),
}

impl fmt::Display for FolderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FolderError::NotApproved(p) => {
                write!(f, "path is outside approved folders: {}", display_path(p))
            }
            FolderError::InvalidPath(msg) => write!(f, "invalid path: {msg}"),
            FolderError::EscapeAttempt(p) => {
                write!(f, "path escapes approved folder: {}", display_path(p))
            }
        }
    }
}

impl Error for FolderError {}

/// Strictly in-memory set of approved directory roots. Never persisted to disk.
#[derive(Clone, Default)]
pub struct FolderGrants {
    roots: Arc<Mutex<Vec<PathBuf>>>,
}

impl FolderGrants {
    pub fn new() -> Self {
        Self::default()
    }

    /// Canonicalizes and grants an existing directory root for the current session.
    pub fn grant(&self, path: &Path) -> Result<PathBuf, FolderError> {
        validate_basic_path(path)?;
        let canonical = fs::canonicalize(path).map_err(|e| {
            FolderError::InvalidPath(format!("cannot resolve '{}': {e}", display_path(path)))
        })?;
        let meta = fs::metadata(&canonical).map_err(|e| {
            FolderError::InvalidPath(format!("cannot stat '{}': {e}", display_path(&canonical)))
        })?;
        if !meta.is_dir() {
            return Err(FolderError::InvalidPath(format!(
                "path is not a directory: {}",
                display_path(&canonical)
            )));
        }

        let mut roots = self.roots.lock().unwrap_or_else(|e| e.into_inner());
        if !roots.iter().any(|existing| paths_eq(existing, &canonical)) {
            roots.push(canonical.clone());
        }
        Ok(canonical)
    }

    /// Verifies that `target` resolves strictly within a currently granted directory root.
    ///
    /// Existing paths (including symlinks and NTFS junctions) are canonicalized directly.
    /// Non-existent create targets walk up to the nearest existing ancestor, reject any `..`
    /// traversal in the non-existent tail, and canonicalize the ancestor before checking
    /// containment against granted roots.
    pub fn is_allowed(&self, target: &Path) -> Result<PathBuf, FolderError> {
        validate_basic_path(target)?;
        if !target.is_absolute() {
            return Err(FolderError::InvalidPath(format!(
                "target path must be absolute: {}",
                display_path(target)
            )));
        }

        let roots = self.list();
        let lexically_in_grant = lexically_matches_any(target, &roots);

        let resolved = match fs::symlink_metadata(target) {
            Ok(_) => fs::canonicalize(target)
                .map_err(|_| FolderError::EscapeAttempt(target.to_path_buf()))?,
            Err(_) => resolve_nonexistent(target, lexically_in_grant)?,
        };

        if roots.iter().any(|root| path_starts_with(&resolved, root)) {
            Ok(resolved)
        } else if lexically_in_grant {
            Err(FolderError::EscapeAttempt(target.to_path_buf()))
        } else {
            Err(FolderError::NotApproved(target.to_path_buf()))
        }
    }

    /// Revokes a previously granted directory root. Returns `true` if a grant was removed.
    pub fn revoke(&self, path: &Path) -> bool {
        let canonical = fs::canonicalize(path).ok();
        let mut roots = self.roots.lock().unwrap_or_else(|e| e.into_inner());
        let before = roots.len();
        roots.retain(|existing| {
            if let Some(ref canon) = canonical {
                if paths_eq(existing, canon) {
                    return false;
                }
            }
            !paths_eq(existing, path)
        });
        roots.len() < before
    }

    /// Clears all in-memory directory grants.
    pub fn clear(&self) {
        let mut roots = self.roots.lock().unwrap_or_else(|e| e.into_inner());
        roots.clear();
    }

    /// Returns a snapshot of currently granted directory roots.
    pub fn list(&self) -> Vec<PathBuf> {
        let roots = self.roots.lock().unwrap_or_else(|e| e.into_inner());
        roots.clone()
    }
}

fn validate_basic_path(path: &Path) -> Result<(), FolderError> {
    let raw = path.to_string_lossy();
    if raw.is_empty() {
        return Err(FolderError::InvalidPath("path is empty".to_owned()));
    }
    if raw.contains('\0') {
        return Err(FolderError::InvalidPath(
            "path contains null byte".to_owned(),
        ));
    }
    Ok(())
}

fn lexically_matches_any(target: &Path, roots: &[PathBuf]) -> bool {
    if roots.iter().any(|root| path_starts_with(target, root)) {
        return true;
    }
    // Check if stripping `..` prefixes reveals an attempt starting from a granted folder.
    let mut prefix = PathBuf::new();
    for comp in target.components() {
        match comp {
            Component::ParentDir => {
                if roots.iter().any(|root| path_starts_with(&prefix, root)) {
                    return true;
                }
                prefix.pop();
            }
            other => prefix.push(other.as_os_str()),
        }
    }
    false
}

fn resolve_nonexistent(target: &Path, lexically_in_grant: bool) -> Result<PathBuf, FolderError> {
    let mut current = target;
    let mut tail: Vec<OsString> = Vec::new();

    loop {
        if fs::symlink_metadata(current).is_ok() {
            let mut resolved = fs::canonicalize(current)
                .map_err(|_| FolderError::EscapeAttempt(target.to_path_buf()))?;
            for part in tail.into_iter().rev() {
                resolved.push(part);
            }
            return Ok(resolved);
        }

        let Some(comp) = current.components().next_back() else {
            return Err(FolderError::InvalidPath(format!(
                "no existing ancestor for '{}'",
                display_path(target)
            )));
        };

        match comp {
            Component::Normal(name) => tail.push(name.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                return if lexically_in_grant {
                    Err(FolderError::EscapeAttempt(target.to_path_buf()))
                } else {
                    Err(FolderError::InvalidPath(format!(
                        "parent traversal in non-existent path: {}",
                        display_path(target)
                    )))
                };
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(FolderError::InvalidPath(format!(
                    "no existing root for '{}'",
                    display_path(target)
                )));
            }
        }

        let Some(parent) = current.parent() else {
            return Err(FolderError::InvalidPath(format!(
                "no existing ancestor for '{}'",
                display_path(target)
            )));
        };
        current = parent;
    }
}
