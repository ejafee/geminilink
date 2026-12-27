// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Category of a logged policy or runtime activity event.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ActivityCategory {
    Connection,
    Approval,
    File,
    Skill,
    Command,
    Process,
    Git,
}

/// Outcome status of a logged activity event.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ActivityStatus {
    Allowed,
    Denied,
    Ok,
    Error,
}

/// Single sanitized entry in the bounded activity log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActivityEntry {
    pub id: u64,
    pub timestamp_ms: u64,
    pub category: ActivityCategory,
    pub status: ActivityStatus,
    pub message: String,
}

struct ActivityState {
    max_entries: usize,
    next_id: u64,
    entries: VecDeque<ActivityEntry>,
}

/// Thread-safe bounded activity log returning entries newest-first.
#[derive(Clone)]
pub struct ActivityLog {
    state: Arc<Mutex<ActivityState>>,
}

impl Default for ActivityLog {
    fn default() -> Self {
        Self::new()
    }
}

impl ActivityLog {
    pub const DEFAULT_MAX_ENTRIES: usize = 200;

    pub fn new() -> Self {
        Self::with_max_entries(Self::DEFAULT_MAX_ENTRIES)
    }

    pub fn with_max_entries(max_entries: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(ActivityState {
                max_entries,
                next_id: 1,
                entries: VecDeque::new(),
            })),
        }
    }

    /// Appends a sanitized activity entry, evicting the oldest entry when full.
    pub fn record(
        &self,
        category: ActivityCategory,
        status: ActivityStatus,
        message: impl AsRef<str>,
    ) -> ActivityEntry {
        let entry_message = sanitize_message(message.as_ref());
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);

        let entry = ActivityEntry {
            id,
            timestamp_ms,
            category,
            status,
            message: entry_message,
        };

        if state.max_entries > 0 {
            while state.entries.len() >= state.max_entries {
                state.entries.pop_front();
            }
            state.entries.push_back(entry.clone());
        }

        entry
    }

    /// Returns recorded entries ordered newest first.
    pub fn list(&self) -> Vec<ActivityEntry> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.iter().rev().cloned().collect()
    }

    pub fn len(&self) -> usize {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.clear();
    }
}

/// Replaces newlines/tabs with spaces and strips all other control characters.
pub fn sanitize_message(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_was_cr = false;

    for ch in input.chars() {
        match ch {
            '\r' => {
                out.push(' ');
                prev_was_cr = true;
            }
            '\n' => {
                if !prev_was_cr {
                    out.push(' ');
                }
                prev_was_cr = false;
            }
            '\t' => {
                out.push(' ');
                prev_was_cr = false;
            }
            c if c.is_control() => {
                prev_was_cr = false;
            }
            c => {
                out.push(c);
                prev_was_cr = false;
            }
        }
    }

    out
}
