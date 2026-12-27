// SPDX-License-Identifier: AGPL-3.0-only
//! Directory listing, search, bounded reads, edit previews, and atomic file mutations.

use crate::diff::{unified_diff, DiffResult, DEFAULT_CONTEXT};
use crate::recovery::{RecoveryStore, SnapshotMeta};
use crate::{atomic_write_bytes, display_label, sha256_hex, FileError};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};

/// Maximum file size scanned for content search (2 MiB).
pub const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum output size returned by `read_file_lines` (200 KiB).
pub const MAX_READ_OUTPUT_BYTES: usize = 200 * 1024;

const MAX_SNIPPET_CHARS: usize = 240;
const SKIPPED_DIRS: &[&str] = &[".git", "target", "node_modules"];

/// Metadata for a single directory entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntryInfo {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size_bytes: u64,
}

/// A filename or line-content search match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub path: PathBuf,
    pub line: Option<usize>,
    pub snippet: Option<String>,
}

/// Non-mutating preview of a proposed file creation, edit, or replacement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditPreview {
    pub path: PathBuf,
    pub diff: DiffResult,
    pub new_content: String,
}

fn should_skip_dir(name: &str) -> bool {
    SKIPPED_DIRS.iter().any(|s| s.eq_ignore_ascii_case(name))
}

fn validate_rel_path(rel_path: &str) -> Result<PathBuf, FileError> {
    let candidate = Path::new(rel_path);
    let mut cleaned = PathBuf::new();
    for component in candidate.components() {
        match component {
            Component::Normal(part) => cleaned.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(FileError::InvalidInput(format!(
                    "Relative path must not traverse or be absolute: {rel_path}"
                )));
            }
        }
    }
    Ok(cleaned)
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let mut iter = input.chars();
    let snippet: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{snippet}...")
    } else {
        snippet
    }
}

fn read_utf8_file(path: &Path) -> Result<String, FileError> {
    if !path.exists() {
        return Err(FileError::NotFound(path.to_path_buf()));
    }
    let bytes = fs::read(path)?;
    if bytes.contains(&0) {
        return Err(FileError::InvalidUtf8(path.to_path_buf()));
    }
    String::from_utf8(bytes).map_err(|_| FileError::InvalidUtf8(path.to_path_buf()))
}

/// Lists direct children of `root` (or `root/rel_path`), sorted directories-first then by name.
pub fn list_entries(
    root: &Path,
    rel_path: Option<&str>,
    max_entries: usize,
) -> Result<Vec<DirEntryInfo>, FileError> {
    let target = match rel_path {
        Some(rel) if !rel.is_empty() => root.join(validate_rel_path(rel)?),
        _ => root.to_path_buf(),
    };

    if !target.exists() {
        return Err(FileError::NotFound(target));
    }
    if !target.is_dir() {
        return Err(FileError::InvalidInput(format!(
            "Path is not a directory: {}",
            target.display()
        )));
    }
    if max_entries == 0 {
        return Ok(Vec::new());
    }

    let mut entries = Vec::new();
    for entry_res in fs::read_dir(&target)? {
        let entry = entry_res?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let (is_dir, size_bytes) = match entry.metadata() {
            Ok(meta) => {
                let dir = meta.is_dir();
                let size = if dir { 0 } else { meta.len() };
                (dir, size)
            }
            Err(_) => (false, 0),
        };
        entries.push(DirEntryInfo {
            name,
            path,
            is_dir,
            size_bytes,
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    entries.truncate(max_entries);
    Ok(entries)
}

/// Recursively searches `root` by filename and/or line content.
///
/// Skips `.git`, `target`, `node_modules`, symlinked directories, binary files (NUL bytes),
/// and files larger than 2 MiB during content search.
pub fn search_files(
    root: &Path,
    name_query: Option<&str>,
    content_query: Option<&str>,
    max_results: usize,
) -> Result<Vec<SearchMatch>, FileError> {
    if !root.exists() {
        return Err(FileError::NotFound(root.to_path_buf()));
    }
    if !root.is_dir() {
        return Err(FileError::InvalidInput(format!(
            "Search root is not a directory: {}",
            root.display()
        )));
    }

    let name_needle = name_query
        .filter(|q| !q.is_empty())
        .map(|q| q.to_lowercase());
    let content_needle = content_query
        .filter(|q| !q.is_empty())
        .map(|q| q.to_lowercase());

    if name_needle.is_none() && content_needle.is_none() {
        return Err(FileError::InvalidInput(
            "At least one of name_query or content_query must be non-empty".to_string(),
        ));
    }
    if max_results == 0 {
        return Ok(Vec::new());
    }

    let mut matches = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };

        let mut dir_entries: Vec<_> = read_dir.filter_map(Result::ok).collect();
        dir_entries.sort_by_key(|e| e.file_name());

        let mut subdirs = Vec::new();
        for entry in dir_entries {
            if matches.len() >= max_results {
                return Ok(matches);
            }

            let path = entry.path();
            let file_name = entry.file_name().to_string_lossy().into_owned();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };

            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if !should_skip_dir(&file_name) {
                    subdirs.push(path);
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }

            let name_ok = match &name_needle {
                Some(needle) => file_name.to_lowercase().contains(needle),
                None => true,
            };
            if !name_ok {
                continue;
            }

            let Some(needle) = &content_needle else {
                matches.push(SearchMatch {
                    path,
                    line: None,
                    snippet: None,
                });
                continue;
            };

            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.len() > MAX_SEARCH_FILE_BYTES {
                continue;
            }

            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            if bytes.contains(&0) {
                continue;
            }
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };

            for (idx, line) in text.lines().enumerate() {
                if line.to_lowercase().contains(needle) {
                    matches.push(SearchMatch {
                        path: path.clone(),
                        line: Some(idx + 1),
                        snippet: Some(truncate_chars(line.trim(), MAX_SNIPPET_CHARS)),
                    });
                    if matches.len() >= max_results {
                        return Ok(matches);
                    }
                }
            }
        }

        // Push subdirectories in reverse order so DFS visits them alphabetically.
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }

    Ok(matches)
}

/// Reads UTF-8 lines from `path` with 1-based line numbers (`"1: ..."`), bounded to 200 KiB.
pub fn read_file_lines(
    path: &Path,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Result<String, FileError> {
    if !path.exists() {
        return Err(FileError::NotFound(path.to_path_buf()));
    }
    let start = start_line.unwrap_or(1);
    if start == 0 {
        return Err(FileError::InvalidInput(
            "start_line must be >= 1".to_string(),
        ));
    }
    if let Some(end) = end_line {
        if end < start {
            return Err(FileError::InvalidInput(
                "end_line must be >= start_line".to_string(),
            ));
        }
    }

    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut raw_buf = Vec::new();
    let mut out = String::new();
    let mut line_num = 0usize;

    loop {
        raw_buf.clear();
        let bytes_read = reader.read_until(b'\n', &mut raw_buf)?;
        if bytes_read == 0 {
            break;
        }
        if raw_buf.contains(&0) {
            return Err(FileError::InvalidUtf8(path.to_path_buf()));
        }
        let line_str = std::str::from_utf8(&raw_buf)
            .map_err(|_| FileError::InvalidUtf8(path.to_path_buf()))?;

        line_num += 1;
        if line_num < start {
            continue;
        }
        if let Some(end) = end_line {
            if line_num > end {
                break;
            }
        }

        let without_nl = line_str.strip_suffix('\n').unwrap_or(line_str);
        let trimmed = without_nl.strip_suffix('\r').unwrap_or(without_nl);
        let formatted = format!("{line_num}: {trimmed}\n");
        if out.len().saturating_add(formatted.len()) > MAX_READ_OUTPUT_BYTES {
            out.push_str(
                "... [output truncated at 200 KiB; specify start_line/end_line to continue]\n",
            );
            break;
        }
        out.push_str(&formatted);
    }

    Ok(out)
}

/// Builds a creation preview without modifying disk. Fails if `path` already exists.
pub fn preview_create(path: &Path, content: &str) -> Result<EditPreview, FileError> {
    if path.exists() || fs::symlink_metadata(path).is_ok() {
        return Err(FileError::AlreadyExists(path.to_path_buf()));
    }
    let diff = unified_diff(&display_label(path), "", content, DEFAULT_CONTEXT);
    Ok(EditPreview {
        path: path.to_path_buf(),
        diff,
        new_content: content.to_string(),
    })
}

/// Builds an edit preview replacing the single exact occurrence of `old_text` with `new_text`.
///
/// Leaves disk untouched. Rejects empty, missing, or ambiguous (including overlapping) matches.
pub fn preview_edit(path: &Path, old_text: &str, new_text: &str) -> Result<EditPreview, FileError> {
    if old_text.is_empty() {
        return Err(FileError::InvalidInput(
            "old_text must not be empty".to_string(),
        ));
    }
    let current = read_utf8_file(path)?;

    let mut count = 0usize;
    let mut first_match = None;
    let mut search_from = 0usize;
    while let Some(rel_idx) = current[search_from..].find(old_text) {
        let abs_idx = search_from + rel_idx;
        if first_match.is_none() {
            first_match = Some(abs_idx);
        }
        count += 1;
        // Advance by one char so overlapping matches are detected as ambiguous too.
        let step = current[abs_idx..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
        search_from = abs_idx + step;
    }

    let Some(match_idx) = first_match else {
        return Err(FileError::NoMatch {
            path: path.to_path_buf(),
        });
    };
    if count > 1 {
        return Err(FileError::AmbiguousMatch {
            path: path.to_path_buf(),
            count,
        });
    }

    let mut new_content = String::with_capacity(current.len() - old_text.len() + new_text.len());
    new_content.push_str(&current[..match_idx]);
    new_content.push_str(new_text);
    new_content.push_str(&current[match_idx + old_text.len()..]);

    let diff = unified_diff(
        &display_label(path),
        &current,
        &new_content,
        DEFAULT_CONTEXT,
    );
    Ok(EditPreview {
        path: path.to_path_buf(),
        diff,
        new_content,
    })
}

/// Builds a full-file replacement preview without modifying disk.
pub fn preview_replace(path: &Path, new_content: &str) -> Result<EditPreview, FileError> {
    if path.is_dir() {
        return Err(FileError::InvalidInput(format!(
            "Path is a directory: {}",
            path.display()
        )));
    }
    let old_content = if path.exists() {
        read_utf8_file(path)?
    } else {
        String::new()
    };
    let diff = unified_diff(
        &display_label(path),
        &old_content,
        new_content,
        DEFAULT_CONTEXT,
    );
    Ok(EditPreview {
        path: path.to_path_buf(),
        diff,
        new_content: new_content.to_string(),
    })
}

/// Writes `content` to `path` atomically, saving a recovery snapshot FIRST if `path` exists.
///
/// Records `post_write_sha256` on the saved snapshot so later restores can detect external edits.
pub fn apply_write(
    path: &Path,
    content: &str,
    recovery: &RecoveryStore,
    retention_days: u32,
    max_bytes: u64,
    reason: &str,
) -> Result<Option<SnapshotMeta>, FileError> {
    let mut snapshot = if path.exists() {
        Some(recovery.save_snapshot(path, reason, retention_days, max_bytes)?)
    } else {
        None
    };

    let bytes = content.as_bytes();
    atomic_write_bytes(path, bytes)?;

    if let Some(ref mut meta) = snapshot {
        let post_sha = sha256_hex(bytes);
        recovery.set_post_write_sha256(&meta.id, &post_sha)?;
        meta.post_write_sha256 = Some(post_sha);
    }

    Ok(snapshot)
}

/// Saves a recovery snapshot of `path` FIRST, then deletes the file.
pub fn apply_delete(
    path: &Path,
    recovery: &RecoveryStore,
    retention_days: u32,
    max_bytes: u64,
    reason: &str,
) -> Result<SnapshotMeta, FileError> {
    if !path.exists() {
        return Err(FileError::NotFound(path.to_path_buf()));
    }
    let snapshot = recovery.save_snapshot(path, reason, retention_days, max_bytes)?;
    fs::remove_file(path)?;
    Ok(snapshot)
}
