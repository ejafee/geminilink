//! Git inspection, branch creation, and commit helpers with explicit argv execution.

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use serde::{Deserialize, Serialize};

use crate::RuntimeError;

const MAX_GIT_OUTPUT_BYTES: usize = 512 * 1024;
const MAX_LOG_LIMIT: usize = 200;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

/// Read-only preview of a pending Git commit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitCommitPreview {
    pub repo: PathBuf,
    pub branch: String,
    pub message: String,
    pub status: String,
    pub diff_stat: String,
    pub diff: String,
}

/// Summary returned after creating a Git commit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitCommitResult {
    pub hash: String,
    pub summary: String,
}

/// Read-only preview of a pending Git branch creation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitBranchPreview {
    pub repo: PathBuf,
    pub branch: String,
    pub current_branch: String,
    pub checkout: bool,
}

struct GitOutput {
    status_code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn ensure_repo_dir(repo: &Path) -> Result<PathBuf, RuntimeError> {
    if !repo.exists() {
        return Err(RuntimeError::InvalidCwd(format!(
            "repository does not exist: {}",
            repo.display()
        )));
    }
    if !repo.is_dir() {
        return Err(RuntimeError::InvalidCwd(format!(
            "repository path is not a directory: {}",
            repo.display()
        )));
    }
    repo.canonicalize()
        .map_err(|err| RuntimeError::InvalidCwd(format!("cannot resolve repository path: {err}")))
}

fn read_pipe_bounded<R: Read>(mut reader: R, cap: usize) -> (String, bool) {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < cap {
                    let take = n.min(cap - out.len());
                    out.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&out).into_owned(), truncated)
}

fn exec_git(repo: &Path, args: &[&str]) -> Result<GitOutput, RuntimeError> {
    let mut cmd = Command::new("git.exe");
    cmd.arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn()?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| RuntimeError::Io("failed to capture git stdout".into()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| RuntimeError::Io("failed to capture git stderr".into()))?;

    let stdout_thread = thread::spawn(move || read_pipe_bounded(stdout_pipe, MAX_GIT_OUTPUT_BYTES));
    let stderr_thread = thread::spawn(move || read_pipe_bounded(stderr_pipe, MAX_GIT_OUTPUT_BYTES));

    let status = child.wait()?;
    let (mut stdout, stdout_trunc) = stdout_thread
        .join()
        .unwrap_or_else(|_| (String::new(), false));
    let (stderr, _) = stderr_thread
        .join()
        .unwrap_or_else(|_| (String::new(), false));

    if stdout_trunc {
        stdout.push_str("\n... (output truncated)\n");
    }

    Ok(GitOutput {
        status_code: status.code(),
        stdout,
        stderr,
    })
}

fn run_git(repo: &Path, args: &[&str]) -> Result<String, RuntimeError> {
    let out = exec_git(repo, args)?;
    if out.status_code == Some(0) {
        Ok(out.stdout)
    } else {
        let detail = if out.stderr.trim().is_empty() {
            out.stdout.trim()
        } else {
            out.stderr.trim()
        };
        Err(RuntimeError::Git(if detail.is_empty() {
            format!("git exited with status {:?}", out.status_code)
        } else {
            detail.to_string()
        }))
    }
}

fn has_head(repo: &Path) -> bool {
    exec_git(repo, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .is_ok_and(|out| out.status_code == Some(0))
}

/// Returns the short branch status output for `repo`.
pub fn status(repo: &Path) -> Result<String, RuntimeError> {
    ensure_repo_dir(repo)?;
    run_git(repo, &["status", "--short", "--branch"])
}

/// Returns the unified diff for `repo` (staged when `staged == true`, working tree otherwise).
pub fn diff(repo: &Path, staged: bool) -> Result<String, RuntimeError> {
    ensure_repo_dir(repo)?;
    if staged {
        run_git(repo, &["diff", "--cached"])
    } else {
        run_git(repo, &["diff"])
    }
}

/// Returns up to `limit` (clamped to `1..=200`) recent commits in compact oneline format.
pub fn log(repo: &Path, limit: usize) -> Result<String, RuntimeError> {
    ensure_repo_dir(repo)?;
    let n = limit.clamp(1, MAX_LOG_LIMIT).to_string();
    let out = exec_git(repo, &["log", "-n", &n, "--oneline", "--decorate"])?;
    if out.status_code == Some(0) {
        Ok(out.stdout)
    } else if out.stderr.contains("does not have any commits yet") {
        Ok(String::new())
    } else {
        let detail = if out.stderr.trim().is_empty() {
            out.stdout.trim()
        } else {
            out.stderr.trim()
        };
        Err(RuntimeError::Git(detail.to_string()))
    }
}

/// Returns the current branch name (works for unborn branches and detached HEAD).
pub fn current_branch(repo: &Path) -> Result<String, RuntimeError> {
    ensure_repo_dir(repo)?;
    let sym = exec_git(repo, &["symbolic-ref", "--short", "HEAD"])?;
    if sym.status_code == Some(0) {
        let name = sym.stdout.trim();
        if !name.is_empty() {
            return Ok(name.to_string());
        }
    }
    let rev = exec_git(repo, &["rev-parse", "--short", "HEAD"])?;
    if rev.status_code == Some(0) {
        let hash = rev.stdout.trim();
        if !hash.is_empty() {
            return Ok(format!("HEAD@{hash}"));
        }
    }
    Err(RuntimeError::Git(sym.stderr.trim().to_string()))
}

fn validate_branch_name(repo: &Path, branch: &str) -> Result<(), RuntimeError> {
    if branch.is_empty() || branch.trim() != branch {
        return Err(RuntimeError::InvalidInput(
            "branch name must be non-empty without surrounding whitespace".into(),
        ));
    }
    if branch.starts_with('-') || branch.contains('\0') {
        return Err(RuntimeError::InvalidInput(format!(
            "invalid branch name: '{branch}'"
        )));
    }
    let check = exec_git(repo, &["check-ref-format", "--branch", branch])?;
    if check.status_code != Some(0) {
        return Err(RuntimeError::InvalidInput(format!(
            "invalid branch name: '{branch}'"
        )));
    }
    Ok(())
}

/// Validates and previews creating a new branch without modifying the repository.
pub fn preview_branch(
    repo: &Path,
    branch: &str,
    checkout: bool,
) -> Result<GitBranchPreview, RuntimeError> {
    ensure_repo_dir(repo)?;
    validate_branch_name(repo, branch)?;

    let full_ref = format!("refs/heads/{branch}");
    let exists = exec_git(repo, &["show-ref", "--verify", "--quiet", &full_ref])?;
    if exists.status_code == Some(0) {
        return Err(RuntimeError::Git(format!(
            "branch '{branch}' already exists"
        )));
    }

    let current = current_branch(repo)?;
    Ok(GitBranchPreview {
        repo: repo.to_path_buf(),
        branch: branch.to_string(),
        current_branch: current,
        checkout,
    })
}

/// Creates a new branch, optionally checking it out immediately.
pub fn create_branch(repo: &Path, branch: &str, checkout: bool) -> Result<String, RuntimeError> {
    preview_branch(repo, branch, checkout)?;
    if checkout {
        run_git(repo, &["checkout", "-b", branch])?;
    } else {
        run_git(repo, &["branch", "--", branch])?;
    }
    Ok(branch.to_string())
}

fn validate_message(message: &str) -> Result<(), RuntimeError> {
    if message.trim().is_empty() {
        return Err(RuntimeError::InvalidInput(
            "commit message must not be empty".into(),
        ));
    }
    if message.contains('\0') {
        return Err(RuntimeError::InvalidInput(
            "commit message must not contain NUL bytes".into(),
        ));
    }
    Ok(())
}

fn validate_repo_paths(repo_canonical: &Path, paths: &[String]) -> Result<(), RuntimeError> {
    for raw in paths {
        if raw.trim().is_empty() || raw.contains('\0') || raw.starts_with(':') {
            return Err(RuntimeError::InvalidInput(format!(
                "invalid pathspec: '{raw}'"
            )));
        }
        let path = Path::new(raw);
        if path.is_absolute() {
            return Err(RuntimeError::InvalidInput(format!(
                "path must be relative to repository: '{raw}'"
            )));
        }
        for component in path.components() {
            if matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ) {
                return Err(RuntimeError::InvalidInput(format!(
                    "path escapes repository: '{raw}'"
                )));
            }
        }

        // Canonicalize the target or nearest existing ancestor to reject symlink/junction escapes.
        let joined = repo_canonical.join(path);
        let mut probe = joined.as_path();
        let canonical_ancestor = loop {
            if probe.exists() {
                break probe.canonicalize().map_err(|err| {
                    RuntimeError::InvalidInput(format!("cannot resolve path '{raw}': {err}"))
                })?;
            }
            match probe.parent() {
                Some(parent) => probe = parent,
                None => break repo_canonical.to_path_buf(),
            }
        };
        if !canonical_ancestor.starts_with(repo_canonical) {
            return Err(RuntimeError::InvalidInput(format!(
                "path escapes repository via link: '{raw}'"
            )));
        }
    }
    Ok(())
}

fn run_diff_with_paths(
    repo: &Path,
    head_exists: bool,
    stat_only: bool,
    paths: &[String],
) -> Result<String, RuntimeError> {
    let build_args = |base: &[&str]| -> Vec<String> {
        let mut args: Vec<String> = base.iter().map(|s| (*s).to_string()).collect();
        if stat_only {
            args.push("--stat".to_string());
        }
        if !paths.is_empty() {
            args.push("--".to_string());
            args.extend(paths.iter().cloned());
        }
        args
    };

    if head_exists {
        let args = build_args(&["diff", "HEAD"]);
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        return run_git(repo, &arg_refs);
    }

    let cached_args = build_args(&["diff", "--cached"]);
    let cached_refs: Vec<&str> = cached_args.iter().map(String::as_str).collect();
    let cached = run_git(repo, &cached_refs)?;

    let unstaged_args = build_args(&["diff"]);
    let unstaged_refs: Vec<&str> = unstaged_args.iter().map(String::as_str).collect();
    let unstaged = run_git(repo, &unstaged_refs)?;

    if cached.is_empty() {
        Ok(unstaged)
    } else if unstaged.is_empty() {
        Ok(cached)
    } else {
        Ok(format!("{cached}\n{unstaged}"))
    }
}

/// Builds a read-only preview of a commit without modifying the index or working tree.
pub fn preview_commit(
    repo: &Path,
    paths: &[String],
    message: &str,
) -> Result<GitCommitPreview, RuntimeError> {
    let repo_canonical = ensure_repo_dir(repo)?;
    validate_message(message)?;
    validate_repo_paths(&repo_canonical, paths)?;

    let branch = current_branch(repo)?;
    let head_exists = has_head(repo);

    let status_out = if paths.is_empty() {
        run_git(repo, &["status", "--short", "--branch"])?
    } else {
        let mut args = vec!["status", "--short", "--"];
        args.extend(paths.iter().map(String::as_str));
        run_git(repo, &args)?
    };

    let diff_stat = run_diff_with_paths(repo, head_exists, true, paths)?;
    let diff_text = run_diff_with_paths(repo, head_exists, false, paths)?;

    Ok(GitCommitPreview {
        repo: repo.to_path_buf(),
        branch,
        message: message.to_string(),
        status: status_out,
        diff_stat,
        diff: diff_text,
    })
}

/// Stages specified paths (or tracked changes when `paths` is empty) and creates a commit.
pub fn create_commit(
    repo: &Path,
    paths: &[String],
    message: &str,
) -> Result<GitCommitResult, RuntimeError> {
    let repo_canonical = ensure_repo_dir(repo)?;
    validate_message(message)?;
    validate_repo_paths(&repo_canonical, paths)?;

    if paths.is_empty() {
        run_git(repo, &["add", "-u"])?;
    } else {
        let mut args = vec!["add", "--"];
        args.extend(paths.iter().map(String::as_str));
        run_git(repo, &args)?;
    }

    run_git(repo, &["commit", "-m", message])?;

    let info = run_git(repo, &["log", "-1", "--format=%h%n%s"])?;
    let mut lines = info.lines();
    let hash = lines.next().unwrap_or_default().trim().to_string();
    let summary = lines.next().unwrap_or_default().trim().to_string();

    Ok(GitCommitResult { hash, summary })
}
