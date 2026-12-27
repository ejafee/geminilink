// SPDX-License-Identifier: AGPL-3.0-only
//! Pure-Rust unified diff generator with CRLF/LF normalization and memory bounds.

use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

/// Default number of unchanged context lines around each hunk.
pub const DEFAULT_CONTEXT: usize = 3;

/// Maximum LCS DP cell count (`old_mid.len() * new_mid.len()`) before falling back
/// to a bounded full-middle replacement marked as truncated.
pub const MAX_LCS_CELLS: usize = 2_000_000;

/// Maximum size in bytes for the emitted unified diff string.
pub const MAX_DIFF_BYTES: usize = 128 * 1024;

/// Output of a unified diff computation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffResult {
    pub unified: String,
    pub added: usize,
    pub removed: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditOp<'a> {
    Equal(&'a str),
    Remove(&'a str),
    Add(&'a str),
}

fn normalize_newlines(input: &str) -> String {
    if !input.contains('\r') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

fn split_lines(normalized: &str) -> Vec<&str> {
    if normalized.is_empty() {
        return Vec::new();
    }
    let trimmed = normalized.strip_suffix('\n').unwrap_or(normalized);
    trimmed.split('\n').collect()
}

fn build_lcs_ops<'a>(old_mid: &[&'a str], new_mid: &[&'a str]) -> (Vec<EditOp<'a>>, bool) {
    let n = old_mid.len();
    let m = new_mid.len();

    if n == 0 && m == 0 {
        return (Vec::new(), false);
    }
    if n == 0 {
        return (new_mid.iter().copied().map(EditOp::Add).collect(), false);
    }
    if m == 0 {
        return (old_mid.iter().copied().map(EditOp::Remove).collect(), false);
    }

    // Guard against excessive memory allocation on huge, heavily changed inputs.
    if n.saturating_mul(m) > MAX_LCS_CELLS {
        let mut ops = Vec::with_capacity(n + m);
        ops.extend(old_mid.iter().copied().map(EditOp::Remove));
        ops.extend(new_mid.iter().copied().map(EditOp::Add));
        return (ops, true);
    }

    let stride = m + 1;
    let mut dp = vec![0u32; (n + 1) * stride];

    for i in (0..n).rev() {
        let row = i * stride;
        let next_row = (i + 1) * stride;
        for j in (0..m).rev() {
            dp[row + j] = if old_mid[i] == new_mid[j] {
                dp[next_row + j + 1] + 1
            } else {
                dp[next_row + j].max(dp[row + j + 1])
            };
        }
    }

    let mut ops = Vec::with_capacity(n + m);
    let mut i = 0;
    let mut j = 0;
    while i < n && j < m {
        if old_mid[i] == new_mid[j] {
            ops.push(EditOp::Equal(old_mid[i]));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * stride + j] >= dp[i * stride + j + 1] {
            ops.push(EditOp::Remove(old_mid[i]));
            i += 1;
        } else {
            ops.push(EditOp::Add(new_mid[j]));
            j += 1;
        }
    }
    while i < n {
        ops.push(EditOp::Remove(old_mid[i]));
        i += 1;
    }
    while j < m {
        ops.push(EditOp::Add(new_mid[j]));
        j += 1;
    }
    (ops, false)
}

fn push_line_bounded(out: &mut String, line: &str, output_truncated: &mut bool) -> bool {
    const NOTICE: &str = "... (diff truncated)\n";
    if out.len().saturating_add(line.len()) > MAX_DIFF_BYTES {
        if !*output_truncated {
            *output_truncated = true;
            if !out.ends_with('\n') && !out.is_empty() {
                out.push('\n');
            }
            out.push_str(NOTICE);
        }
        return false;
    }
    out.push_str(line);
    true
}

/// Computes a standard unified diff between `old` and `new` with `context` lines around hunks.
///
/// CRLF and lone CR line endings are normalized to LF before diffing. Returns an empty
/// `unified` string when normalized inputs are identical.
pub fn unified_diff(label: &str, old: &str, new: &str, context: usize) -> DiffResult {
    let old_norm = normalize_newlines(old);
    let new_norm = normalize_newlines(new);

    if old_norm == new_norm {
        return DiffResult {
            unified: String::new(),
            added: 0,
            removed: 0,
            truncated: false,
        };
    }

    let clean_label = label.replace('\\', "/");
    let old_lines = split_lines(&old_norm);
    let new_lines = split_lines(&new_norm);
    let old_has_nl = old_norm.ends_with('\n');
    let new_has_nl = new_norm.ends_with('\n');

    // Trailing-newline-only difference on non-empty identical lines.
    if old_lines == new_lines && !old_lines.is_empty() && old_has_nl != new_has_nl {
        let last_idx = old_lines.len();
        let last_line = old_lines[last_idx - 1];
        let mut unified = format!("--- a/{clean_label}\n+++ b/{clean_label}\n");
        let _ = writeln!(unified, "@@ -{last_idx},1 +{last_idx},1 @@");
        let _ = writeln!(unified, "-{last_line}");
        if !old_has_nl {
            unified.push_str("\\ No newline at end of file\n");
        }
        let _ = writeln!(unified, "+{last_line}");
        if !new_has_nl {
            unified.push_str("\\ No newline at end of file\n");
        }
        return DiffResult {
            unified,
            added: 0,
            removed: 0,
            truncated: false,
        };
    }

    // Trim common prefix and suffix in O(N) before running LCS on the changed middle slice.
    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut old_end = old_lines.len();
    let mut new_end = new_lines.len();
    while old_end > prefix && new_end > prefix && old_lines[old_end - 1] == new_lines[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }

    let (mid_ops, mut truncated) =
        build_lcs_ops(&old_lines[prefix..old_end], &new_lines[prefix..new_end]);

    let mut ops = Vec::with_capacity(prefix + mid_ops.len() + (old_lines.len() - old_end));
    ops.extend(old_lines[..prefix].iter().copied().map(EditOp::Equal));
    ops.extend(mid_ops);
    ops.extend(old_lines[old_end..].iter().copied().map(EditOp::Equal));

    let mut added = 0usize;
    let mut removed = 0usize;
    let mut change_indices = Vec::new();
    for (idx, op) in ops.iter().enumerate() {
        match op {
            EditOp::Equal(_) => {}
            EditOp::Remove(_) => {
                removed += 1;
                change_indices.push(idx);
            }
            EditOp::Add(_) => {
                added += 1;
                change_indices.push(idx);
            }
        }
    }

    if change_indices.is_empty() {
        return DiffResult {
            unified: String::new(),
            added: 0,
            removed: 0,
            truncated,
        };
    }

    // Group changed indices into merged hunk ranges expanded by `context` lines.
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(context);
        let end = (idx + context + 1).min(ops.len());
        if let Some(last) = hunks.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        hunks.push((start, end));
    }

    // Precompute cumulative old/new line counts before each op index.
    let mut old_pos_at = Vec::with_capacity(ops.len() + 1);
    let mut new_pos_at = Vec::with_capacity(ops.len() + 1);
    let mut cur_old = 0usize;
    let mut cur_new = 0usize;
    old_pos_at.push(0);
    new_pos_at.push(0);
    for op in &ops {
        match op {
            EditOp::Equal(_) => {
                cur_old += 1;
                cur_new += 1;
            }
            EditOp::Remove(_) => cur_old += 1,
            EditOp::Add(_) => cur_new += 1,
        }
        old_pos_at.push(cur_old);
        new_pos_at.push(cur_new);
    }

    let mut out = format!("--- a/{clean_label}\n+++ b/{clean_label}\n");
    let mut line_buf = String::new();
    let mut output_truncated = false;

    'hunks: for (start, end) in hunks {
        let old_count = old_pos_at[end] - old_pos_at[start];
        let new_count = new_pos_at[end] - new_pos_at[start];
        let old_start = if old_count == 0 {
            old_pos_at[start]
        } else {
            old_pos_at[start] + 1
        };
        let new_start = if new_count == 0 {
            new_pos_at[start]
        } else {
            new_pos_at[start] + 1
        };

        line_buf.clear();
        let _ = writeln!(
            line_buf,
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        );
        if !push_line_bounded(&mut out, &line_buf, &mut output_truncated) {
            break 'hunks;
        }

        for op in &ops[start..end] {
            line_buf.clear();
            match op {
                EditOp::Equal(line) => {
                    line_buf.push(' ');
                    line_buf.push_str(line);
                    line_buf.push('\n');
                }
                EditOp::Remove(line) => {
                    line_buf.push('-');
                    line_buf.push_str(line);
                    line_buf.push('\n');
                }
                EditOp::Add(line) => {
                    line_buf.push('+');
                    line_buf.push_str(line);
                    line_buf.push('\n');
                }
            }
            if !push_line_bounded(&mut out, &line_buf, &mut output_truncated) {
                break 'hunks;
            }
        }
    }

    truncated |= output_truncated;

    DiffResult {
        unified: out,
        added,
        removed,
        truncated,
    }
}
