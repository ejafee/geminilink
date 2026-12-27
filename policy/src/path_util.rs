// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Returns a display string for `path`, stripping Windows verbatim prefixes (`\\?\` and `\\?\UNC\`).
pub fn display_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    strip_verbatim_str(&raw).into_owned()
}

pub(crate) fn strip_verbatim_str(s: &str) -> Cow<'_, str> {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        Cow::Owned(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        Cow::Borrowed(rest)
    } else {
        Cow::Borrowed(s)
    }
}

/// Checks whether `child` is the same path as, or a descendant of, `root` using component boundaries.
/// On Windows, comparisons are ASCII case-insensitive and ignore verbatim `\\?\` prefixes.
pub(crate) fn path_starts_with(child: &Path, root: &Path) -> bool {
    let child_str = strip_verbatim_str(&child.to_string_lossy()).into_owned();
    let root_str = strip_verbatim_str(&root.to_string_lossy()).into_owned();

    let mut child_comps = Path::new(&child_str).components();
    for root_comp in Path::new(&root_str).components() {
        let Some(child_comp) = child_comps.next() else {
            return false;
        };
        if !components_eq(child_comp, root_comp) {
            return false;
        }
    }
    true
}

/// Checks whether two paths represent the same path (ignoring verbatim prefixes, case-insensitive on Windows).
pub(crate) fn paths_eq(a: &Path, b: &Path) -> bool {
    path_starts_with(a, b) && path_starts_with(b, a)
}

fn components_eq(a: Component<'_>, b: Component<'_>) -> bool {
    if cfg!(windows) {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    } else {
        a == b
    }
}

/// Normalizes a path string for deduplication and lexical comparison.
pub(crate) fn normalize_path_key(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = strip_verbatim_str(trimmed);
    if cfg!(windows) {
        let replaced = stripped.replace('/', "\\");
        let trimmed_sep = trim_trailing_seps(&replaced, '\\');
        trimmed_sep.to_ascii_lowercase()
    } else {
        let trimmed_sep = trim_trailing_seps(&stripped, '/');
        trimmed_sep.to_owned()
    }
}

/// Checks whether `target` enters any canonical `root` lexically or after resolving existing
/// prefixes (so Windows 8.3 short paths like `RUNNER~1` still match `runneradmin`).
pub(crate) fn path_enters_any_root(target: &Path, roots: &[PathBuf]) -> bool {
    if roots.is_empty() {
        return false;
    }
    if roots.iter().any(|root| path_starts_with(target, root)) {
        return true;
    }
    let mut prefix = PathBuf::new();
    for comp in target.components() {
        match comp {
            Component::ParentDir => {
                if prefix_matches_any(&prefix, roots) {
                    return true;
                }
                prefix.pop();
            }
            Component::CurDir => {}
            other => {
                prefix.push(other.as_os_str());
                if prefix_matches_any(&prefix, roots) {
                    return true;
                }
            }
        }
    }
    false
}

fn prefix_matches_any(prefix: &Path, roots: &[PathBuf]) -> bool {
    if roots.iter().any(|root| path_starts_with(prefix, root)) {
        return true;
    }
    if fs::symlink_metadata(prefix).is_ok() {
        if let Ok(canon) = fs::canonicalize(prefix) {
            return roots.iter().any(|root| path_starts_with(&canon, root));
        }
    }
    false
}

fn trim_trailing_seps(s: &str, sep: char) -> &str {
    let mut end = s.len();
    while end > 1 && s[..end].ends_with(sep) {
        // Keep Windows drive root like `C:\`.
        if cfg!(windows) && end == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        end -= 1;
    }
    &s[..end]
}
