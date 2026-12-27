//! Integration tests for Git helpers using disposable temporary repositories.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use runtime::{
    create_branch, create_commit, current_branch, diff, log, preview_branch, preview_commit,
    status, RuntimeError,
};

static REPO_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempRepo(PathBuf);

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = REPO_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "geminilink-git-{prefix}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp repo dir");

        run_git_raw(&dir, &["init"]);
        run_git_raw(&dir, &["config", "user.name", "Test User"]);
        run_git_raw(&dir, &["config", "user.email", "test@example.com"]);

        Self(dir)
    }

    fn write(&self, rel: &str, contents: &str) {
        let target = self.0.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        std::fs::write(target, contents).expect("write repo file");
    }

    fn commit_initial(&self) {
        self.write("README.md", "initial line\n");
        run_git_raw(&self.0, &["add", "README.md"]);
        run_git_raw(&self.0, &["commit", "-m", "initial commit"]);
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_git_raw(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git.exe")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("spawn git.exe");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn git_status_diff_log_and_current_branch() {
    let repo = TempRepo::new("inspect");
    assert_eq!(log(&repo.0, 10).expect("empty repo log"), "");
    let initial_branch = current_branch(&repo.0).expect("unborn branch name");
    assert!(!initial_branch.is_empty());

    repo.commit_initial();
    repo.write("README.md", "initial line\nsecond line\n");

    let st = status(&repo.0).expect("status");
    assert!(st.contains("README.md"), "status: {st}");

    let unstaged = diff(&repo.0, false).expect("unstaged diff");
    assert!(unstaged.contains("+second line"), "diff: {unstaged}");

    let staged_empty = diff(&repo.0, true).expect("staged diff empty");
    assert!(staged_empty.is_empty(), "expected empty staged diff");

    run_git_raw(&repo.0, &["add", "README.md"]);
    let staged = diff(&repo.0, true).expect("staged diff");
    assert!(staged.contains("+second line"), "staged: {staged}");

    let lg = log(&repo.0, 5).expect("log");
    assert!(lg.contains("initial commit"), "log: {lg}");
}

#[test]
fn git_preview_and_create_branch_and_reject_invalid_or_existing() {
    let repo = TempRepo::new("branch");
    repo.commit_initial();
    let base_branch = current_branch(&repo.0).expect("current branch");

    let preview = preview_branch(&repo.0, "feat/test-branch", true).expect("preview branch");
    assert_eq!(preview.branch, "feat/test-branch");
    assert_eq!(preview.current_branch, base_branch);
    assert!(preview.checkout);
    // Preview must not have created or switched branch.
    assert_eq!(
        current_branch(&repo.0).expect("branch unchanged"),
        base_branch
    );

    let created = create_branch(&repo.0, "feat/test-branch", true).expect("create branch");
    assert_eq!(created, "feat/test-branch");
    assert_eq!(
        current_branch(&repo.0).expect("switched branch"),
        "feat/test-branch"
    );

    // Duplicate branch must be rejected.
    let dup = preview_branch(&repo.0, "feat/test-branch", false);
    assert!(matches!(dup, Err(RuntimeError::Git(_))));

    // Invalid branch names must be rejected.
    for bad in ["", "bad branch", "a..b", "-flag", "trailing.lock"] {
        let err = preview_branch(&repo.0, bad, false);
        assert!(
            matches!(err, Err(RuntimeError::InvalidInput(_))),
            "expected InvalidInput for '{bad}', got {err:?}"
        );
    }

    // Creating a branch without checkout keeps HEAD on the current branch.
    create_branch(&repo.0, "other-branch", false).expect("create without checkout");
    assert_eq!(
        current_branch(&repo.0).expect("still on feat"),
        "feat/test-branch"
    );
}

#[test]
fn git_preview_commit_does_not_modify_repo() {
    let repo = TempRepo::new("preview-commit");
    repo.commit_initial();
    let head_before = run_git_raw(&repo.0, &["rev-parse", "HEAD"]);
    let log_before = log(&repo.0, 10).expect("log before");

    repo.write("README.md", "updated line\n");
    repo.write("notes.txt", "new untracked file\n");

    let preview = preview_commit(
        &repo.0,
        &["README.md".into(), "notes.txt".into()],
        "update readme and add notes",
    )
    .expect("preview commit");

    assert_eq!(preview.message, "update readme and add notes");
    assert!(preview.status.contains("README.md"));
    assert!(preview.status.contains("notes.txt"));
    assert!(preview.diff_stat.contains("README.md"));
    assert!(preview.diff.contains("+updated line"));

    // Verify repo index and commit history are completely untouched.
    let head_after = run_git_raw(&repo.0, &["rev-parse", "HEAD"]);
    let log_after = log(&repo.0, 10).expect("log after");
    let staged_after = diff(&repo.0, true).expect("staged after preview");
    assert_eq!(head_before, head_after);
    assert_eq!(log_before, log_after);
    assert!(staged_after.is_empty(), "preview must not stage files");
}

#[test]
fn git_create_commit_appears_in_log() {
    let repo = TempRepo::new("commit");
    repo.commit_initial();

    repo.write("new_file.txt", "hello world\n");
    let result = create_commit(&repo.0, &["new_file.txt".into()], "add new file")
        .expect("commit explicit path");
    assert!(!result.hash.is_empty());
    assert_eq!(result.summary, "add new file");

    let lg = log(&repo.0, 5).expect("log after explicit commit");
    assert!(lg.contains(&result.hash), "log missing hash: {lg}");
    assert!(lg.contains("add new file"), "log missing summary: {lg}");

    // Empty paths stages tracked changes via `git add -u` and leaves untracked files alone.
    repo.write("README.md", "tracked change\n");
    repo.write("untracked.tmp", "ignore me\n");
    let tracked_commit =
        create_commit(&repo.0, &[], "update tracked readme").expect("commit tracked changes");
    assert_eq!(tracked_commit.summary, "update tracked readme");

    let st = status(&repo.0).expect("status after tracked commit");
    assert!(
        st.contains("untracked.tmp"),
        "untracked should remain: {st}"
    );
    assert!(!st.contains("README.md"), "README.md should be clean: {st}");
}

#[test]
fn git_rejects_path_escape_and_empty_message() {
    let repo = TempRepo::new("validation");
    repo.commit_initial();

    let err = preview_commit(&repo.0, &[], "   ");
    assert!(matches!(err, Err(RuntimeError::InvalidInput(_))));

    let err = create_commit(&repo.0, &["../outside.txt".into()], "escape attempt");
    assert!(matches!(err, Err(RuntimeError::InvalidInput(_))));

    let abs = repo.0.join("README.md").to_string_lossy().into_owned();
    let err = preview_commit(&repo.0, &[abs], "absolute path");
    assert!(matches!(err, Err(RuntimeError::InvalidInput(_))));

    let err = preview_commit(&repo.0, &[":(glob)*.md".into()], "pathspec magic");
    assert!(matches!(err, Err(RuntimeError::InvalidInput(_))));
}
