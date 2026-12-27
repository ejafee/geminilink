// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;

use policy::{display_path, FolderError, FolderGrants};
use uuid::Uuid;

struct TempDirGuard {
    path: PathBuf,
    junctions: Vec<PathBuf>,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Self {
            path,
            junctions: Vec::new(),
        }
    }

    #[cfg(windows)]
    fn create_junction(&mut self, link: &Path, target: &Path) {
        let status = Command::new("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                &link.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .status()
            .expect("spawn cmd mklink");
        assert!(status.success(), "mklink /J failed for {}", link.display());
        self.junctions.push(link.to_path_buf());
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        for j in self.junctions.drain(..).rev() {
            let _ = fs::remove_dir(&j);
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn display_path_strips_windows_verbatim_prefixes() {
    assert_eq!(
        display_path(Path::new(r"\\?\C:\Users\test\file.txt")),
        r"C:\Users\test\file.txt"
    );
    assert_eq!(
        display_path(Path::new(r"\\?\UNC\server\share\dir")),
        r"\\server\share\dir"
    );
    assert_eq!(
        display_path(Path::new(r"C:\normal\path")),
        r"C:\normal\path"
    );
}

#[test]
fn grant_and_boundary_enforcement() {
    let tmp = TempDirGuard::new("geminilink-folders");
    let approved = tmp.path.join("approved");
    let sibling = tmp.path.join("approved2");
    let outside = tmp.path.join("outside");
    fs::create_dir_all(approved.join("sub")).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    fs::create_dir_all(&outside).unwrap();

    let existing_file = approved.join("sub").join("note.txt");
    fs::write(&existing_file, "hello").unwrap();
    let outside_file = outside.join("secret.txt");
    fs::write(&outside_file, "secret").unwrap();
    let sibling_file = sibling.join("other.txt");
    fs::write(&sibling_file, "other").unwrap();

    let grants = FolderGrants::new();

    // Granting a file or missing directory must fail.
    assert!(matches!(
        grants.grant(&existing_file),
        Err(FolderError::InvalidPath(_))
    ));
    assert!(matches!(
        grants.grant(&tmp.path.join("missing")),
        Err(FolderError::InvalidPath(_))
    ));

    let root = grants.grant(&approved).unwrap();
    assert_eq!(grants.list().len(), 1);
    assert_eq!(grants.list()[0], root);

    // Allowed: root itself, existing nested file, non-existent create target.
    assert!(grants.is_allowed(&approved).is_ok());
    assert!(grants.is_allowed(&existing_file).is_ok());
    assert!(grants
        .is_allowed(&approved.join("new_dir").join("create_me.txt"))
        .is_ok());

    // Rejected: relative path, empty, outside, sibling prefix collision.
    assert!(matches!(
        grants.is_allowed(Path::new("relative.txt")),
        Err(FolderError::InvalidPath(_))
    ));
    assert!(matches!(
        grants.is_allowed(Path::new("")),
        Err(FolderError::InvalidPath(_))
    ));
    assert!(matches!(
        grants.is_allowed(&outside_file),
        Err(FolderError::NotApproved(_))
    ));
    assert!(matches!(
        grants.is_allowed(&sibling_file),
        Err(FolderError::NotApproved(_))
    ));

    // Rejected: parent traversal escaping approved folder (existing and non-existent targets).
    let escape_existing = approved.join("..").join("outside").join("secret.txt");
    assert!(matches!(
        grants.is_allowed(&escape_existing),
        Err(FolderError::EscapeAttempt(_))
    ));
    let escape_new = approved.join("..").join("outside").join("new.txt");
    assert!(matches!(
        grants.is_allowed(&escape_new),
        Err(FolderError::EscapeAttempt(_))
    ));
    let escape_tail = approved
        .join("newdir")
        .join("..")
        .join("..")
        .join("outside.txt");
    assert!(matches!(
        grants.is_allowed(&escape_tail),
        Err(FolderError::EscapeAttempt(_))
    ));

    // Remains allowed while idle, then blocked after revoke/clear.
    assert!(grants.is_allowed(&existing_file).is_ok());
    assert!(grants.revoke(&approved));
    assert!(!grants.revoke(&approved));
    assert!(matches!(
        grants.is_allowed(&existing_file),
        Err(FolderError::NotApproved(_))
    ));

    grants.grant(&approved).unwrap();
    grants.grant(&sibling).unwrap();
    assert_eq!(grants.list().len(), 2);
    grants.clear();
    assert!(grants.list().is_empty());
    assert!(matches!(
        grants.is_allowed(&existing_file),
        Err(FolderError::NotApproved(_))
    ));
}

#[cfg(windows)]
#[test]
fn junction_escape_outside_approved_root_is_blocked() {
    let mut tmp = TempDirGuard::new("geminilink-junction");
    let approved = tmp.path.join("approved");
    let outside = tmp.path.join("outside");
    fs::create_dir_all(&approved).unwrap();
    fs::create_dir_all(&outside).unwrap();

    let secret = outside.join("secret.txt");
    fs::write(&secret, "top-secret").unwrap();

    let link = approved.join("escape_link");
    tmp.create_junction(&link, &outside);

    let grants = FolderGrants::new();
    grants.grant(&approved).unwrap();

    // Existing file through junction must be rejected as EscapeAttempt.
    assert!(matches!(
        grants.is_allowed(&link.join("secret.txt")),
        Err(FolderError::EscapeAttempt(_))
    ));
    // Non-existent create target through junction must also be rejected.
    assert!(matches!(
        grants.is_allowed(&link.join("created.txt")),
        Err(FolderError::EscapeAttempt(_))
    ));
}
