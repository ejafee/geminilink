// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

pub use crate::config::default_config_path;
use crate::config::{load_config_file, save_config_file};
use crate::path_util::{display_path, path_starts_with, paths_eq};

/// Discovered skill metadata parsed from a `SKILL.md` file inside a trusted directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    pub name: String,
    pub folder_name: String,
    pub description: Option<String>,
    pub source_dir: PathBuf,
    pub skill_dir: PathBuf,
    pub skill_md: PathBuf,
}

/// Group of discovered skills sharing the same name across sources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateSkill {
    pub name: String,
    pub entries: Vec<SkillEntry>,
}

/// Inventory returned by scanning all trusted skill directories.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillInventory {
    pub entries: Vec<SkillEntry>,
    pub duplicates: Vec<DuplicateSkill>,
}

/// Errors produced when managing trusted skill directories or reading skill files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillError {
    NotTrusted(PathBuf),
    EscapeAttempt(PathBuf),
    Io(String),
    InvalidPath(String),
}

impl fmt::Display for SkillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SkillError::NotTrusted(p) => {
                write!(
                    f,
                    "directory is not trusted for skills: {}",
                    display_path(p)
                )
            }
            SkillError::EscapeAttempt(p) => {
                write!(
                    f,
                    "skill path escapes trusted directory: {}",
                    display_path(p)
                )
            }
            SkillError::Io(msg) => write!(f, "skill I/O error: {msg}"),
            SkillError::InvalidPath(msg) => write!(f, "invalid skill path: {msg}"),
        }
    }
}

impl Error for SkillError {}

struct SkillsState {
    config_path: PathBuf,
    trusted_dirs: Vec<PathBuf>,
}

/// Persistent configuration of trusted read-only skill directories.
#[derive(Clone)]
pub struct SkillsConfig {
    state: Arc<Mutex<SkillsState>>,
}

impl SkillsConfig {
    /// Loads trusted skill directories from the default configuration file path.
    pub fn load_default() -> Result<Self, SkillError> {
        Self::load_from(default_config_path())
    }

    /// Loads trusted skill directories from the given JSON configuration file path.
    pub fn load_from(path: impl AsRef<Path>) -> Result<Self, SkillError> {
        let config_path = path.as_ref().to_path_buf();
        let cfg = load_config_file(&config_path).map_err(SkillError::Io)?;
        Ok(Self {
            state: Arc::new(Mutex::new(SkillsState {
                config_path,
                trusted_dirs: cfg.trusted_skill_dirs,
            })),
        })
    }

    /// Returns the path of the backing JSON configuration file.
    pub fn config_path(&self) -> PathBuf {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.config_path.clone()
    }

    /// Persists trusted skill directories while preserving settings and unknown fields.
    pub fn save(&self) -> Result<(), SkillError> {
        let (config_path, dirs) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (state.config_path.clone(), state.trusted_dirs.clone())
        };
        persist_trusted_dirs(&config_path, &dirs)
    }

    /// Canonicalizes, trusts, and persists a skill directory.
    pub fn add_trusted_dir(&self, path: &Path) -> Result<PathBuf, SkillError> {
        if path.as_os_str().is_empty() || path.to_string_lossy().contains('\0') {
            return Err(SkillError::InvalidPath("invalid directory path".to_owned()));
        }
        let canonical = fs::canonicalize(path).map_err(|e| {
            SkillError::InvalidPath(format!("cannot resolve '{}': {e}", display_path(path)))
        })?;
        let meta = fs::metadata(&canonical).map_err(|e| {
            SkillError::InvalidPath(format!("cannot stat '{}': {e}", display_path(&canonical)))
        })?;
        if !meta.is_dir() {
            return Err(SkillError::InvalidPath(format!(
                "path is not a directory: {}",
                display_path(&canonical)
            )));
        }

        let (config_path, dirs, inserted) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let exists = state
                .trusted_dirs
                .iter()
                .any(|existing| paths_eq(existing, &canonical));
            if !exists {
                state.trusted_dirs.push(canonical.clone());
            }
            (
                state.config_path.clone(),
                state.trusted_dirs.clone(),
                !exists,
            )
        };

        if let Err(err) = persist_trusted_dirs(&config_path, &dirs) {
            if inserted {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state
                    .trusted_dirs
                    .retain(|existing| !paths_eq(existing, &canonical));
            }
            return Err(err);
        }

        Ok(canonical)
    }

    /// Removes a trusted skill directory and persists the change.
    pub fn remove_trusted_dir(&self, path: &Path) -> Result<bool, SkillError> {
        let canonical = fs::canonicalize(path).ok();
        let (config_path, removed, snapshot, prev) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let prev = state.trusted_dirs.clone();
            state.trusted_dirs.retain(|existing| {
                if let Some(ref canon) = canonical {
                    if paths_eq(existing, canon) {
                        return false;
                    }
                }
                !paths_eq(existing, path)
            });
            let removed = state.trusted_dirs.len() < prev.len();
            (
                state.config_path.clone(),
                removed,
                state.trusted_dirs.clone(),
                prev,
            )
        };

        if removed {
            if let Err(err) = persist_trusted_dirs(&config_path, &snapshot) {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.trusted_dirs = prev;
                return Err(err);
            }
        }

        Ok(removed)
    }

    /// Returns a snapshot of currently trusted directories.
    pub fn trusted_dirs(&self) -> Vec<PathBuf> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.trusted_dirs.clone()
    }

    /// Scans all currently trusted directories (up to depth 2) for `SKILL.md` files.
    pub fn discover(&self) -> SkillInventory {
        let trusted = self.trusted_dirs();
        let mut entries = Vec::new();
        let mut visited_dirs: HashSet<String> = HashSet::new();

        for dir in trusted {
            let Ok(canonical_root) = fs::canonicalize(&dir) else {
                continue;
            };
            let Ok(meta) = fs::metadata(&canonical_root) else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            scan_dir(
                &canonical_root,
                &canonical_root,
                0,
                2,
                &mut visited_dirs,
                &mut entries,
            );
        }

        entries.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.source_dir.cmp(&b.source_dir))
                .then_with(|| a.skill_dir.cmp(&b.skill_dir))
        });

        let mut grouped: BTreeMap<String, Vec<SkillEntry>> = BTreeMap::new();
        for entry in &entries {
            grouped
                .entry(entry.name.to_ascii_lowercase())
                .or_default()
                .push(entry.clone());
        }

        let duplicates = grouped
            .into_values()
            .filter(|group| group.len() > 1)
            .map(|group| DuplicateSkill {
                name: group[0].name.clone(),
                entries: group,
            })
            .collect();

        SkillInventory {
            entries,
            duplicates,
        }
    }

    /// Reads a UTF-8 file strictly inside a trusted skill directory (read-only).
    pub fn read_skill_file(&self, skill_dir: &Path, rel_path: &str) -> Result<String, SkillError> {
        validate_rel_path(rel_path)?;

        let trusted_roots: Vec<PathBuf> = self
            .trusted_dirs()
            .into_iter()
            .filter_map(|p| fs::canonicalize(p).ok())
            .collect();

        let lexically_in_trusted = trusted_roots
            .iter()
            .any(|root| path_starts_with(skill_dir, root));

        let canonical_skill_dir = match fs::canonicalize(skill_dir) {
            Ok(p) => p,
            Err(_) if lexically_in_trusted => {
                return Err(SkillError::EscapeAttempt(skill_dir.to_path_buf()));
            }
            Err(_) => {
                return Err(SkillError::NotTrusted(skill_dir.to_path_buf()));
            }
        };

        let Some(matched_root) = trusted_roots
            .iter()
            .find(|root| path_starts_with(&canonical_skill_dir, root))
        else {
            return if lexically_in_trusted {
                Err(SkillError::EscapeAttempt(skill_dir.to_path_buf()))
            } else {
                Err(SkillError::NotTrusted(skill_dir.to_path_buf()))
            };
        };

        let joined = canonical_skill_dir.join(rel_path);
        let canonical_target = match fs::canonicalize(&joined) {
            Ok(p) => p,
            Err(err) => {
                if fs::symlink_metadata(&joined).is_ok() {
                    return Err(SkillError::EscapeAttempt(joined));
                }
                // Walk up to ensure no intermediate symlink/junction escapes before reporting missing file.
                let mut ancestor = joined.parent();
                while let Some(dir) = ancestor {
                    if fs::symlink_metadata(dir).is_ok() {
                        let canon_anc = fs::canonicalize(dir)
                            .map_err(|_| SkillError::EscapeAttempt(joined.clone()))?;
                        if !path_starts_with(&canon_anc, &canonical_skill_dir)
                            || !path_starts_with(&canon_anc, matched_root)
                        {
                            return Err(SkillError::EscapeAttempt(joined));
                        }
                        break;
                    }
                    ancestor = dir.parent();
                }
                return Err(SkillError::Io(format!(
                    "cannot resolve '{}': {err}",
                    display_path(&joined)
                )));
            }
        };

        if !path_starts_with(&canonical_target, &canonical_skill_dir)
            || !path_starts_with(&canonical_target, matched_root)
        {
            return Err(SkillError::EscapeAttempt(joined));
        }

        let meta = fs::metadata(&canonical_target).map_err(|e| {
            SkillError::Io(format!(
                "cannot stat '{}': {e}",
                display_path(&canonical_target)
            ))
        })?;
        if !meta.is_file() {
            return Err(SkillError::InvalidPath(format!(
                "target is not a file: {}",
                display_path(&joined)
            )));
        }

        fs::read_to_string(&canonical_target).map_err(|e| {
            SkillError::Io(format!(
                "cannot read '{}': {e}",
                display_path(&canonical_target)
            ))
        })
    }
}

fn persist_trusted_dirs(config_path: &Path, dirs: &[PathBuf]) -> Result<(), SkillError> {
    let mut cfg = load_config_file(config_path).map_err(SkillError::Io)?;
    cfg.trusted_skill_dirs = dirs.to_vec();
    save_config_file(config_path, &cfg).map_err(SkillError::Io)
}

fn validate_rel_path(rel_path: &str) -> Result<(), SkillError> {
    if rel_path.is_empty() || rel_path.contains('\0') {
        return Err(SkillError::InvalidPath(
            "relative path is empty or invalid".to_owned(),
        ));
    }
    let rel = Path::new(rel_path);
    if rel.is_absolute() {
        return Err(SkillError::EscapeAttempt(rel.to_path_buf()));
    }
    for comp in rel.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => {
                return Err(SkillError::EscapeAttempt(rel.to_path_buf()));
            }
            Component::Normal(_) | Component::CurDir => {}
        }
    }
    Ok(())
}

fn scan_dir(
    root: &Path,
    current: &Path,
    depth: usize,
    max_depth: usize,
    visited: &mut HashSet<String>,
    out: &mut Vec<SkillEntry>,
) {
    let visit_key = crate::path_util::normalize_path_key(&current.to_string_lossy());
    if !visited.insert(visit_key) {
        return;
    }

    let skill_md_candidate = current.join("SKILL.md");
    if let Ok(canonical_md) = fs::canonicalize(&skill_md_candidate) {
        if path_starts_with(&canonical_md, root)
            && fs::metadata(&canonical_md)
                .map(|m| m.is_file())
                .unwrap_or(false)
        {
            if let Ok(content) = fs::read_to_string(&canonical_md) {
                let folder_name = current
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let (fm_name, fm_desc) = parse_frontmatter(&content);
                let name = fm_name
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| folder_name.clone());
                out.push(SkillEntry {
                    name,
                    folder_name,
                    description: fm_desc.filter(|s| !s.is_empty()),
                    source_dir: root.to_path_buf(),
                    skill_dir: current.to_path_buf(),
                    skill_md: canonical_md,
                });
            }
        }
    }

    if depth >= max_depth {
        return;
    }

    let Ok(read_dir) = fs::read_dir(current) else {
        return;
    };

    for child_res in read_dir {
        let Ok(child) = child_res else {
            continue;
        };
        let child_path = child.path();
        let Ok(canonical_child) = fs::canonicalize(&child_path) else {
            continue;
        };
        if !path_starts_with(&canonical_child, root) {
            continue;
        }
        if fs::metadata(&canonical_child)
            .map(|m| m.is_dir())
            .unwrap_or(false)
        {
            scan_dir(root, &canonical_child, depth + 1, max_depth, visited, out);
        }
    }
}

fn parse_frontmatter(content: &str) -> (Option<String>, Option<String>) {
    let text = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return (None, None);
    };
    if first.trim() != "---" {
        return (None, None);
    }

    let mut fm_lines = Vec::new();
    let mut closed = false;
    for line in lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        fm_lines.push(line);
    }
    if !closed {
        return (None, None);
    }

    let mut name = None;
    let mut description = None;
    let mut i = 0;
    while i < fm_lines.len() {
        let line = fm_lines[i];
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if indent == 0 {
            if let Some((key, raw_val)) = trimmed.split_once(':') {
                let key = key.trim();
                let val_trimmed = raw_val.trim();
                if key == "name" || key == "description" {
                    let parsed = if matches!(val_trimmed, "|" | "|-" | "|+" | ">" | ">-" | ">+") {
                        let fold = val_trimmed.starts_with('>');
                        let mut block = Vec::new();
                        let mut j = i + 1;
                        while j < fm_lines.len() {
                            let bline = fm_lines[j];
                            if bline.trim().is_empty() {
                                block.push("");
                                j += 1;
                                continue;
                            }
                            let bindent = bline.len() - bline.trim_start().len();
                            if bindent == 0 {
                                break;
                            }
                            block.push(bline.trim());
                            j += 1;
                        }
                        i = j;
                        let joined = if fold {
                            block.join(" ").trim().to_owned()
                        } else {
                            block.join("\n").trim().to_owned()
                        };
                        if joined.is_empty() {
                            None
                        } else {
                            Some(joined)
                        }
                    } else {
                        i += 1;
                        let unquoted = unquote_yaml_scalar(val_trimmed);
                        if unquoted.is_empty() {
                            None
                        } else {
                            Some(unquoted)
                        }
                    };

                    if key == "name" {
                        name = parsed;
                    } else {
                        description = parsed;
                    }
                    continue;
                }
            }
        }
        i += 1;
    }

    (name, description)
}

fn unquote_yaml_scalar(s: &str) -> String {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        inner
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
            .replace("\\n", "\n")
    } else if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        s[1..s.len() - 1].replace("''", "'")
    } else {
        s.to_owned()
    }
}
