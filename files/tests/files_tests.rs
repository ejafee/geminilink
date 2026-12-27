// SPDX-License-Identifier: AGPL-3.0-only

use files::{
    apply_delete, apply_write, list_entries, preview_create, preview_edit, preview_replace,
    read_file_lines, search_files, unified_diff, FileError, RecoveryStore, DEFAULT_CONTEXT,
    MAX_DIFF_BYTES, MAX_READ_OUTPUT_BYTES, MAX_SEARCH_FILE_BYTES,
};
use std::fs;
use std::path::PathBuf;
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("geminilink-files-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn diff_empty_and_identical_and_crlf_normalization() {
    let empty = unified_diff("empty.txt", "", "", DEFAULT_CONTEXT);
    assert_eq!(empty.unified, "");
    assert_eq!(empty.added, 0);
    assert_eq!(empty.removed, 0);
    assert!(!empty.truncated);

    let same_crlf = unified_diff(
        "crlf.txt",
        "alpha\r\nbeta\r\n",
        "alpha\nbeta\n",
        DEFAULT_CONTEXT,
    );
    assert_eq!(same_crlf.unified, "");
    assert_eq!(same_crlf.added, 0);
    assert_eq!(same_crlf.removed, 0);
    assert!(!same_crlf.truncated);

    let changed_crlf = unified_diff(
        "crlf.txt",
        "line1\r\nold\r\nline3\r\n",
        "line1\nnew\nline3\n",
        DEFAULT_CONTEXT,
    );
    assert!(changed_crlf
        .unified
        .contains("--- a/crlf.txt\n+++ b/crlf.txt\n"));
    assert!(changed_crlf.unified.contains("@@ -1,3 +1,3 @@"));
    assert!(changed_crlf.unified.contains("-old\n+new\n"));
    assert!(!changed_crlf.unified.contains('\r'));
    assert_eq!(changed_crlf.added, 1);
    assert_eq!(changed_crlf.removed, 1);
}

#[test]
fn diff_create_and_delete_headers_and_counts() {
    let created = unified_diff("dir\\new.txt", "", "one\ntwo\n", DEFAULT_CONTEXT);
    assert!(created
        .unified
        .starts_with("--- a/dir/new.txt\n+++ b/dir/new.txt\n"));
    assert!(created.unified.contains("@@ -0,0 +1,2 @@\n+one\n+two\n"));
    assert_eq!(created.added, 2);
    assert_eq!(created.removed, 0);
    assert!(!created.truncated);

    let deleted = unified_diff("old.txt", "one\ntwo\nthree\n", "", DEFAULT_CONTEXT);
    assert!(deleted
        .unified
        .starts_with("--- a/old.txt\n+++ b/old.txt\n"));
    assert!(deleted
        .unified
        .contains("@@ -1,3 +0,0 @@\n-one\n-two\n-three\n"));
    assert_eq!(deleted.added, 0);
    assert_eq!(deleted.removed, 3);
    assert!(!deleted.truncated);
}

#[test]
fn diff_multiple_hunks_with_context() {
    let mut old_lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
    let mut new_lines = old_lines.clone();
    old_lines[1] = "old two".to_string();
    new_lines[1] = "new two".to_string();
    old_lines[17] = "old eighteen".to_string();
    new_lines[17] = "new eighteen".to_string();

    let res = unified_diff("multi.txt", &old_lines.join("\n"), &new_lines.join("\n"), 2);
    assert_eq!(res.added, 2);
    assert_eq!(res.removed, 2);
    assert!(!res.truncated);
    assert_eq!(res.unified.matches("@@ ").count(), 2);
    assert!(res.unified.contains("-old two\n+new two\n"));
    assert!(res.unified.contains("-old eighteen\n+new eighteen\n"));
}

#[test]
fn diff_truncates_large_output() {
    let old: String = (0..5_000)
        .map(|i| format!("old-line-{i:05}-padding-to-exceed-byte-cap\n"))
        .collect();
    let new: String = (0..5_000)
        .map(|i| format!("new-line-{i:05}-padding-to-exceed-byte-cap\n"))
        .collect();

    let res = unified_diff("huge.txt", &old, &new, DEFAULT_CONTEXT);
    assert!(res.truncated);
    assert_eq!(res.added, 5_000);
    assert_eq!(res.removed, 5_000);
    assert!(res.unified.len() <= MAX_DIFF_BYTES + 64);
    assert!(res.unified.contains("truncated"));
}

#[test]
fn list_entries_sorts_and_rejects_traversal() {
    let tmp = TempDir::new("list");
    fs::create_dir_all(tmp.path().join("z_dir")).unwrap();
    fs::create_dir_all(tmp.path().join("a_dir")).unwrap();
    fs::write(tmp.path().join("b.txt"), "hello").unwrap();
    fs::write(tmp.path().join("a.txt"), "hi").unwrap();

    let entries = list_entries(tmp.path(), None, 10).unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["a_dir", "z_dir", "a.txt", "b.txt"]);
    assert!(entries[0].is_dir);
    assert_eq!(entries[2].size_bytes, 2);

    let limited = list_entries(tmp.path(), None, 2).unwrap();
    assert_eq!(limited.len(), 2);

    assert!(matches!(
        list_entries(tmp.path(), Some("../outside"), 10),
        Err(FileError::InvalidInput(_))
    ));
}

#[test]
fn search_files_matches_name_and_content_and_skips_ignored_binary_and_large() {
    let tmp = TempDir::new("search");
    fs::create_dir_all(tmp.path().join("src")).unwrap();
    fs::create_dir_all(tmp.path().join(".git")).unwrap();
    fs::create_dir_all(tmp.path().join("target")).unwrap();
    fs::create_dir_all(tmp.path().join("node_modules/pkg")).unwrap();

    fs::write(
        tmp.path().join("src/needle_file.rs"),
        "fn main() {\n    // NEEDLE_TOKEN\n}\n",
    )
    .unwrap();
    fs::write(tmp.path().join("src/other.txt"), "nothing here\n").unwrap();
    fs::write(tmp.path().join(".git/needle_git.txt"), "NEEDLE_TOKEN").unwrap();
    fs::write(tmp.path().join("target/needle_target.txt"), "NEEDLE_TOKEN").unwrap();
    fs::write(
        tmp.path().join("node_modules/pkg/needle_nm.js"),
        "NEEDLE_TOKEN",
    )
    .unwrap();
    fs::write(
        tmp.path().join("src/needle_bin.dat"),
        b"NEEDLE_TOKEN\0binary",
    )
    .unwrap();

    let mut huge = vec![b'a'; (MAX_SEARCH_FILE_BYTES + 1) as usize];
    huge[..12].copy_from_slice(b"NEEDLE_TOKEN");
    fs::write(tmp.path().join("src/needle_huge.txt"), huge).unwrap();

    let name_hits = search_files(tmp.path(), Some("needle"), None, 50).unwrap();
    let name_files: Vec<String> = name_hits
        .iter()
        .map(|m| m.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(name_files.contains(&"needle_file.rs".to_string()));
    assert!(!name_files.iter().any(|n| n.contains("git")));
    assert!(!name_files.iter().any(|n| n.contains("target")));
    assert!(!name_files.iter().any(|n| n.contains("nm")));

    let content_hits = search_files(tmp.path(), None, Some("needle_token"), 50).unwrap();
    assert_eq!(content_hits.len(), 1);
    assert_eq!(
        content_hits[0].path.file_name().unwrap().to_string_lossy(),
        "needle_file.rs"
    );
    assert_eq!(content_hits[0].line, Some(2));
    assert!(content_hits[0]
        .snippet
        .as_deref()
        .unwrap()
        .contains("NEEDLE_TOKEN"));
}

#[test]
fn read_file_lines_numbers_ranges_and_truncates() {
    let tmp = TempDir::new("read");
    let file = tmp.path().join("sample.txt");
    fs::write(&file, "first\r\nsecond\nthird\nfourth\n").unwrap();

    let slice = read_file_lines(&file, Some(2), Some(3)).unwrap();
    assert_eq!(slice, "2: second\n3: third\n");

    let big = tmp.path().join("big.txt");
    let line = format!("{}\n", "x".repeat(500));
    fs::write(&big, line.repeat(600)).unwrap();
    let read_big = read_file_lines(&big, None, None).unwrap();
    assert!(read_big.len() <= MAX_READ_OUTPUT_BYTES + 128);
    assert!(read_big.contains("truncated"));
}

#[test]
fn previews_leave_disk_untouched_and_reject_invalid_edits() {
    let tmp = TempDir::new("preview");
    let new_file = tmp.path().join("brand_new.txt");
    let create_prev = preview_create(&new_file, "hello\n").unwrap();
    assert!(!new_file.exists());
    assert_eq!(create_prev.diff.added, 1);

    let existing = tmp.path().join("existing.txt");
    let original = "alpha\nbeta\ngamma\n";
    fs::write(&existing, original).unwrap();

    assert!(matches!(
        preview_create(&existing, "nope"),
        Err(FileError::AlreadyExists(_))
    ));

    let edit_prev = preview_edit(&existing, "beta", "BETA").unwrap();
    assert_eq!(edit_prev.new_content, "alpha\nBETA\ngamma\n");
    assert!(edit_prev.diff.unified.contains("-beta\n+BETA\n"));
    assert_eq!(fs::read_to_string(&existing).unwrap(), original);

    assert!(matches!(
        preview_edit(&existing, "missing", "x"),
        Err(FileError::NoMatch { .. })
    ));

    let dup = tmp.path().join("dup.txt");
    fs::write(&dup, "aaa\n").unwrap();
    assert!(matches!(
        preview_edit(&dup, "aa", "b"),
        Err(FileError::AmbiguousMatch { count: 2, .. })
    ));

    let repl_prev = preview_replace(&existing, "replaced\n").unwrap();
    assert_eq!(repl_prev.new_content, "replaced\n");
    assert_eq!(fs::read_to_string(&existing).unwrap(), original);
}

#[test]
fn apply_write_and_apply_delete_save_recovery_first() {
    let tmp = TempDir::new("apply");
    let store = RecoveryStore::new(tmp.path().join("recovery"));
    let target = tmp.path().join("doc.txt");

    let first_snap = apply_write(&target, "v1\n", &store, 7, 1024 * 1024, "create").unwrap();
    assert!(first_snap.is_none());
    assert_eq!(fs::read_to_string(&target).unwrap(), "v1\n");

    let update_snap = apply_write(&target, "v2\n", &store, 7, 1024 * 1024, "update")
        .unwrap()
        .expect("update should capture previous version");
    assert!(update_snap.post_write_sha256.is_some());
    assert_eq!(fs::read_to_string(&target).unwrap(), "v2\n");

    let unchanged_preview = store.prepare_restore(&update_snap.id).unwrap();
    assert!(unchanged_preview.current_exists);
    assert!(!unchanged_preview.changed_since_snapshot);
    assert!(unchanged_preview
        .diff
        .as_ref()
        .unwrap()
        .unified
        .contains("-v2\n+v1\n"));

    let delete_snap = apply_delete(&target, &store, 7, 1024 * 1024, "delete").unwrap();
    assert!(!target.exists());
    let deleted_preview = store.prepare_restore(&delete_snap.id).unwrap();
    assert!(!deleted_preview.current_exists);
    assert!(deleted_preview.changed_since_snapshot);
    assert!(deleted_preview
        .diff
        .as_ref()
        .unwrap()
        .unified
        .contains("+v2\n"));
}

#[test]
fn prepare_and_apply_restore_handles_external_edits_and_exact_bytes() {
    let tmp = TempDir::new("restore");
    let store = RecoveryStore::new(tmp.path().join("recovery"));
    let target = tmp.path().join("note.txt");
    let v1_bytes = "line1\r\nline2\r\n";
    fs::write(&target, v1_bytes).unwrap();

    let snap = apply_write(&target, "v2\n", &store, 7, 1024 * 1024, "edit")
        .unwrap()
        .unwrap();

    // Externally modify file after apply_write.
    fs::write(&target, "external edit\n").unwrap();
    let preview = store.prepare_restore(&snap.id).unwrap();
    assert!(preview.current_exists);
    assert!(preview.changed_since_snapshot);
    assert!(preview
        .diff
        .as_ref()
        .unwrap()
        .unified
        .contains("-external edit\n"));

    let restored_path = store.apply_restore(&snap.id, 7, 1024 * 1024).unwrap();
    assert_eq!(fs::read(&restored_path).unwrap(), v1_bytes.as_bytes());

    let snaps = store.list_snapshots(Some(&target));
    assert_eq!(snaps.len(), 2);
    assert!(snaps
        .iter()
        .any(|s| s.reason == "pre-restore safety backup"));
    let safety = snaps
        .iter()
        .find(|s| s.reason == "pre-restore safety backup")
        .unwrap();
    let safety_bin = fs::read(store.root().join(format!("{}.bin", safety.id))).unwrap();
    assert_eq!(safety_bin, b"external edit\n");

    // Restoring back to exact snapshot content now reports unchanged and no diff.
    let post_restore_preview = store.prepare_restore(&snap.id).unwrap();
    assert!(!post_restore_preview.changed_since_snapshot);
    assert!(post_restore_preview.diff.is_none());
}

#[test]
fn cleanup_at_removes_expired_first_then_oldest_until_under_limit() {
    let tmp = TempDir::new("cleanup");
    let store = RecoveryStore::new(tmp.path().join("recovery"));
    let file = tmp.path().join("data.bin");
    let now = 1_700_000_000u64;
    let day = 86_400u64;

    fs::write(&file, vec![b'1'; 100]).unwrap();
    let expired = store
        .save_snapshot_at(&file, "expired", now - 10 * day, 365, u64::MAX)
        .unwrap();

    fs::write(&file, vec![b'2'; 100]).unwrap();
    let oldest_fresh = store
        .save_snapshot_at(&file, "oldest-fresh", now - 2 * day, 365, u64::MAX)
        .unwrap();

    fs::write(&file, vec![b'3'; 100]).unwrap();
    let mid_fresh = store
        .save_snapshot_at(&file, "mid-fresh", now - day, 365, u64::MAX)
        .unwrap();

    fs::write(&file, vec![b'4'; 100]).unwrap();
    let newest_fresh = store
        .save_snapshot_at(&file, "newest-fresh", now, 365, u64::MAX)
        .unwrap();

    let report = store.cleanup_at(now, 7, 200).unwrap();
    assert_eq!(report.expired_removed, 1);
    assert_eq!(report.overflow_removed, 1);
    assert_eq!(report.bytes_freed, 200);

    let remaining: Vec<String> = store
        .list_snapshots(None)
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(remaining, vec![newest_fresh.id, mid_fresh.id]);
    assert!(!remaining.contains(&expired.id));
    assert!(!remaining.contains(&oldest_fresh.id));
}

#[test]
fn recovery_rejects_traversal_id_and_detects_corrupt_snapshot() {
    let tmp = TempDir::new("safety");
    let store = RecoveryStore::new(tmp.path().join("recovery"));
    assert!(matches!(
        store.prepare_restore("../escape"),
        Err(FileError::InvalidInput(_))
    ));

    let file = tmp.path().join("ok.txt");
    fs::write(&file, "good content").unwrap();
    let snap = store.save_snapshot(&file, "test", 7, 1024).unwrap();
    fs::write(store.root().join(format!("{}.bin", snap.id)), "tampered").unwrap();

    assert!(matches!(
        store.prepare_restore(&snap.id),
        Err(FileError::IntegrityMismatch(_))
    ));
    assert!(matches!(
        store.apply_restore(&snap.id, 7, 1024),
        Err(FileError::IntegrityMismatch(_))
    ));
}
