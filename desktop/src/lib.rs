// SPDX-License-Identifier: AGPL-3.0-only
//! Native Windows desktop UI and pure state model for geminilink.

use std::collections::VecDeque;

pub use policy::{
    ActivityDto, DuplicateSkillDto, FolderGrantDto, PendingApprovalDto, ProcessDto, RecoveryDto,
    SettingsDto, SkillsSnapshotDto, TrustedSkillDirDto, UiCommand, UiEvent,
};

#[cfg(windows)]
mod native;
#[cfg(windows)]
pub use native::run;

pub const TAB_HOME: usize = 0;
pub const TAB_SKILLS: usize = 1;
pub const TAB_ACTIVITY: usize = 2;
pub const TAB_SETTINGS: usize = 3;

pub const ACTIVITY_LOG: usize = 0;
pub const ACTIVITY_PROCESSES: usize = 1;
pub const ACTIVITY_RECOVERY: usize = 2;

pub const FOLDERS_PER_PAGE: usize = 4;
pub const SKILLS_PER_PAGE: usize = 4;
pub const LOG_PER_PAGE: usize = 5;
pub const PROCESSES_PER_PAGE: usize = 4;
pub const RECOVERY_PER_PAGE: usize = 4;
const MAX_LEGACY_LOGS: usize = 50;

pub const RETENTION_OPTIONS: [u32; 4] = [1, 7, 14, 30];
pub const MAX_MB_OPTIONS: [u64; 4] = [100, 250, 500, 1000];

pub const GEMINI_URL: &str = "https://gemini.google.com";
const TAILSCALE_SETUP_PREFIX: &str = "https://login.tailscale.com/f/funnel?node=";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActivePrompt<'a> {
    Pair(&'a str),
    Approval(&'a PendingApprovalDto),
}

#[derive(Clone, Debug)]
pub struct Model {
    pub tab: usize,
    pub manage_folders: bool,
    pub active: bool,
    pub stopping: bool,
    pub status: String,
    pub url: String,
    pub setup: String,
    pub gemini_connected: bool,
    pub pair: String,
    pub approval: Option<PendingApprovalDto>,
    pub approval_queue_count: usize,
    pub folders: Vec<FolderGrantDto>,
    pub folder_page: usize,
    pub skills: SkillsSnapshotDto,
    pub selected_skill_dir: usize,
    pub skill_page: usize,
    pub activity_tab: usize,
    pub activity: Vec<ActivityDto>,
    pub processes: Vec<ProcessDto>,
    pub recovery: Vec<RecoveryDto>,
    pub activity_page: usize,
    pub recent: VecDeque<String>,
    pub settings: SettingsDto,
    pub notice: String,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            tab: TAB_HOME,
            manage_folders: false,
            active: false,
            stopping: false,
            status: "Stopped".into(),
            url: String::new(),
            setup: String::new(),
            gemini_connected: false,
            pair: String::new(),
            approval: None,
            approval_queue_count: 0,
            folders: Vec::new(),
            folder_page: 0,
            skills: SkillsSnapshotDto::default(),
            selected_skill_dir: 0,
            skill_page: 0,
            activity_tab: ACTIVITY_LOG,
            activity: Vec::new(),
            processes: Vec::new(),
            recovery: Vec::new(),
            activity_page: 0,
            recent: VecDeque::new(),
            settings: SettingsDto::default(),
            notice: String::new(),
        }
    }
}

impl Model {
    /// Apply a backend event. Returns `true` when a newly arrived prompt should grab focus.
    pub fn receive(&mut self, event: UiEvent) -> bool {
        match event {
            UiEvent::SetupLink(value) if self.active && !self.stopping => {
                if value.is_empty() {
                    self.setup.clear();
                } else if is_valid_setup_link(&value) {
                    self.setup = value;
                }
            }
            UiEvent::Status(value) => {
                self.status = value.clone();
                if is_stopped_status(&value) {
                    self.reset_session();
                }
            }
            UiEvent::Url(value) if self.active && !self.stopping => {
                self.notice.clear();
                self.url = if is_valid_mcp_url(&value) {
                    value
                } else {
                    String::new()
                };
            }
            UiEvent::GeminiConnected(connected) => {
                self.gemini_connected = self.active && !self.stopping && connected;
            }
            UiEvent::PairPrompt(value) if self.active && !self.stopping => {
                let is_new = !value.is_empty() && value != self.pair;
                self.pair = value;
                if !self.pair.is_empty() {
                    self.tab = TAB_HOME;
                    self.manage_folders = false;
                    self.notice.clear();
                    return is_new;
                }
            }
            UiEvent::ApprovalPending(pending) if self.active && !self.stopping => {
                if let Some(req) = pending {
                    let is_new =
                        self.approval.as_ref().map(|a| a.id.as_str()) != Some(req.id.as_str());
                    self.approval = Some(req);
                    self.tab = TAB_HOME;
                    self.manage_folders = false;
                    self.notice.clear();
                    return is_new && self.pair.is_empty();
                } else {
                    self.approval = None;
                }
            }
            UiEvent::ApprovalQueueCount(count) => {
                self.approval_queue_count = if self.active && !self.stopping {
                    count
                } else {
                    0
                };
            }
            UiEvent::Folders(list) => {
                self.folders = list;
                self.clamp_folder_page();
            }
            UiEvent::Skills(snapshot) => {
                self.skills = snapshot;
                self.clamp_skill_selection();
            }
            UiEvent::Processes(list) => {
                self.processes = list;
                self.clamp_activity_page();
            }
            UiEvent::Recovery(list) => {
                self.recovery = list;
                self.clamp_activity_page();
            }
            UiEvent::Activity(list) => {
                self.activity = list;
                self.clamp_activity_page();
            }
            UiEvent::Log(line) => {
                let sanitized = sanitize_single_line(&line);
                if !sanitized.is_empty() {
                    self.recent.push_front(sanitized);
                    self.recent.truncate(MAX_LEGACY_LOGS);
                    self.clamp_activity_page();
                }
            }
            UiEvent::Settings(settings) => {
                self.settings = settings;
            }
            UiEvent::Notice(text) => {
                self.notice = sanitize_single_line(&text);
            }
            _ => {}
        }
        false
    }

    pub fn active_prompt(&self) -> Option<ActivePrompt<'_>> {
        if !self.pair.is_empty() {
            Some(ActivePrompt::Pair(&self.pair))
        } else {
            self.approval.as_ref().map(ActivePrompt::Approval)
        }
    }

    pub fn pending_count(&self) -> usize {
        self.approval_queue_count
            .max(usize::from(self.approval.is_some()))
            + usize::from(!self.pair.is_empty())
    }

    pub fn gemini_label(&self) -> &'static str {
        if self.gemini_connected {
            "Connected"
        } else if self.active && !self.stopping {
            "Waiting for Gemini"
        } else {
            "Not connected"
        }
    }

    pub fn copy_target(&self) -> Option<&str> {
        if self.active_prompt().is_some() {
            return None;
        }
        if !self.setup.is_empty() {
            Some(&self.setup)
        } else if !self.url.is_empty() {
            Some(&self.url)
        } else {
            None
        }
    }

    pub fn select_tab(&mut self, tab: usize) -> bool {
        if tab <= TAB_SETTINGS && self.active_prompt().is_none() {
            self.tab = tab;
            self.manage_folders = false;
            self.notice.clear();
            return true;
        }
        false
    }

    pub fn toggle_server(&mut self) -> Option<UiCommand> {
        if !self.active && self.active_prompt().is_none() {
            self.active = true;
            self.stopping = false;
            self.gemini_connected = false;
            self.setup.clear();
            self.url.clear();
            self.status = "Starting...".into();
            self.notice.clear();
            self.manage_folders = false;
            Some(UiCommand::Start)
        } else if self.active && !self.stopping {
            self.stopping = true;
            self.status = "Stopping...".into();
            self.reset_session_except_active();
            Some(UiCommand::Stop)
        } else {
            None
        }
    }

    pub fn decide_prompt(&mut self, allow: bool) -> Option<UiCommand> {
        if !self.pair.is_empty() {
            self.pair.clear();
            self.notice.clear();
            Some(UiCommand::PairDecision { allow })
        } else if let Some(req) = self.approval.take() {
            self.approval_queue_count = self.approval_queue_count.saturating_sub(1);
            self.notice.clear();
            Some(UiCommand::ApprovalDecision { id: req.id, allow })
        } else {
            None
        }
    }

    pub fn set_manage_folders(&mut self, open: bool) {
        if self.active_prompt().is_none() {
            self.manage_folders = open;
            self.folder_page = 0;
            self.notice.clear();
        }
    }

    pub fn revoke_folder_row(&mut self, row: usize) -> Option<UiCommand> {
        let idx = self.folder_page * FOLDERS_PER_PAGE + row;
        let folder = self.folders.get(idx)?;
        let path = folder.path.clone();
        self.folders.remove(idx);
        self.clamp_folder_page();
        self.notice = "Revoked folder access.".into();
        Some(UiCommand::RevokeFolder { path })
    }

    pub fn clear_folders(&mut self) -> UiCommand {
        self.folders.clear();
        self.folder_page = 0;
        self.notice = "Cleared all folder grants.".into();
        UiCommand::ClearFolders
    }

    pub fn page_folders(&mut self, delta: isize) {
        self.folder_page = shift_page(
            self.folder_page,
            delta,
            page_count(self.folders.len(), FOLDERS_PER_PAGE),
        );
    }

    pub fn folder_pages(&self) -> usize {
        page_count(self.folders.len(), FOLDERS_PER_PAGE)
    }

    pub fn add_skill_dir(&mut self, path: &str) -> Option<UiCommand> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(UiCommand::AddSkillDir {
            path: trimmed.to_owned(),
        })
    }

    pub fn select_skill_row(&mut self, row: usize) {
        let idx = self.skill_page * SKILLS_PER_PAGE + row;
        if idx < self.skills.dirs.len() {
            self.selected_skill_dir = idx;
        }
    }

    pub fn remove_selected_skill_dir(&mut self) -> Option<UiCommand> {
        let dir = self.skills.dirs.get(self.selected_skill_dir)?;
        let path = dir.path.clone();
        Some(UiCommand::RemoveSkillDir { path })
    }

    pub fn page_skills(&mut self, delta: isize) {
        self.skill_page = shift_page(
            self.skill_page,
            delta,
            page_count(self.skills.dirs.len(), SKILLS_PER_PAGE),
        );
    }

    pub fn skill_pages(&self) -> usize {
        page_count(self.skills.dirs.len(), SKILLS_PER_PAGE)
    }

    pub fn select_activity_tab(&mut self, sub_tab: usize) {
        self.activity_tab = sub_tab.min(ACTIVITY_RECOVERY);
        self.activity_page = 0;
    }

    pub fn activity_pages(&self) -> usize {
        match self.activity_tab {
            ACTIVITY_PROCESSES => page_count(self.processes.len(), PROCESSES_PER_PAGE),
            ACTIVITY_RECOVERY => page_count(self.recovery.len(), RECOVERY_PER_PAGE),
            _ => page_count(self.log_row_count(), LOG_PER_PAGE),
        }
    }

    pub fn log_row_count(&self) -> usize {
        if !self.activity.is_empty() {
            self.activity.len()
        } else {
            self.recent.len()
        }
    }

    pub fn page_activity(&mut self, delta: isize) {
        self.activity_page = shift_page(self.activity_page, delta, self.activity_pages());
    }

    pub fn stop_process_row(&self, row: usize) -> Option<UiCommand> {
        let idx = self.activity_page * PROCESSES_PER_PAGE + row;
        let proc_dto = self.processes.get(idx)?;
        if proc_dto.running {
            Some(UiCommand::StopProcess {
                id: proc_dto.id.clone(),
            })
        } else {
            None
        }
    }

    pub fn request_restore_row(&self, row: usize) -> Option<UiCommand> {
        let idx = self.activity_page * RECOVERY_PER_PAGE + row;
        let rec = self.recovery.get(idx)?;
        Some(UiCommand::RequestRestore {
            snapshot_id: rec.id.clone(),
        })
    }

    pub fn toggle_status_only_mode(&mut self) -> UiCommand {
        self.settings.status_only_mode = !self.settings.status_only_mode;
        UiCommand::UpdateSettings(self.settings.clone())
    }

    pub fn cycle_retention_days(&mut self) -> UiCommand {
        let next = match RETENTION_OPTIONS
            .iter()
            .position(|&d| d == self.settings.recovery_retention_days)
        {
            Some(idx) => RETENTION_OPTIONS[(idx + 1) % RETENTION_OPTIONS.len()],
            None => 7,
        };
        self.settings.recovery_retention_days = next;
        UiCommand::UpdateSettings(self.settings.clone())
    }

    pub fn cycle_max_mb(&mut self) -> UiCommand {
        let next = match MAX_MB_OPTIONS
            .iter()
            .position(|&m| m == self.settings.recovery_max_mb)
        {
            Some(idx) => MAX_MB_OPTIONS[(idx + 1) % MAX_MB_OPTIONS.len()],
            None => 500,
        };
        self.settings.recovery_max_mb = next;
        UiCommand::UpdateSettings(self.settings.clone())
    }

    fn reset_session_except_active(&mut self) {
        self.gemini_connected = false;
        self.pair.clear();
        self.approval = None;
        self.approval_queue_count = 0;
        self.url.clear();
        self.folders.clear();
        self.folder_page = 0;
        self.manage_folders = false;
        self.notice.clear();
    }

    fn reset_session(&mut self) {
        self.active = false;
        self.stopping = false;
        self.reset_session_except_active();
    }

    fn clamp_folder_page(&mut self) {
        let max_page = self.folder_pages().saturating_sub(1);
        self.folder_page = self.folder_page.min(max_page);
    }

    fn clamp_skill_selection(&mut self) {
        if self.skills.dirs.is_empty() {
            self.selected_skill_dir = 0;
            self.skill_page = 0;
        } else {
            self.selected_skill_dir = self.selected_skill_dir.min(self.skills.dirs.len() - 1);
            let max_page = self.skill_pages().saturating_sub(1);
            self.skill_page = self.skill_page.min(max_page);
        }
    }

    fn clamp_activity_page(&mut self) {
        let max_page = self.activity_pages().saturating_sub(1);
        self.activity_page = self.activity_page.min(max_page);
    }
}

pub fn is_valid_setup_link(value: &str) -> bool {
    value
        .strip_prefix(TAILSCALE_SETUP_PREFIX)
        .is_some_and(|node| !node.is_empty() && node.bytes().all(|b| b.is_ascii_alphanumeric()))
}

pub fn is_valid_mcp_url(value: &str) -> bool {
    value.starts_with("https://")
        && !value.chars().any(char::is_whitespace)
        && !value.contains('\0')
}

fn is_stopped_status(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    ["stopped", "error", "failed", "offline"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

fn page_count(len: usize, per_page: usize) -> usize {
    if len == 0 {
        1
    } else {
        len.div_ceil(per_page)
    }
}

fn shift_page(current: usize, delta: isize, total_pages: usize) -> usize {
    let max_page = total_pages.saturating_sub(1) as isize;
    (current as isize + delta).clamp(0, max_page) as usize
}

pub fn sanitize_single_line(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c == '\r' || c == '\n' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .filter(|c| !c.is_control())
        .collect()
}

/// Convert LF newlines into CRLF for Win32 multiline EDIT controls without doubling existing CRLF.
pub fn normalize_crlf(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_cr = false;
    for ch in s.chars() {
        match ch {
            '\r' => {
                out.push('\r');
                out.push('\n');
                prev_cr = true;
            }
            '\n' => {
                if !prev_cr {
                    out.push('\r');
                    out.push('\n');
                }
                prev_cr = false;
            }
            _ => {
                out.push(ch);
                prev_cr = false;
            }
        }
    }
    out
}

pub fn retention_label(days: u32) -> String {
    match days {
        1 => "1 day".into(),
        7 => "7 days (Recommended)".into(),
        _ => format!("{days} days"),
    }
}

pub fn max_mb_label(mb: u64) -> String {
    match mb {
        500 => "500 MB (Recommended)".into(),
        _ => format!("{mb} MB"),
    }
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_approval(id: &str, title: &str) -> PendingApprovalDto {
        PendingApprovalDto {
            id: id.into(),
            title: title.into(),
            summary: "Edit file in approved folder".into(),
            detail: "--- a/note.md\n+++ b/note.md\n-old\n+new".into(),
        }
    }

    #[test]
    fn navigation_across_all_four_tabs() {
        let mut m = Model::default();
        assert_eq!(m.tab, TAB_HOME);
        for tab in [TAB_SKILLS, TAB_ACTIVITY, TAB_SETTINGS, TAB_HOME] {
            assert!(m.select_tab(tab));
            assert_eq!(m.tab, tab);
        }
        assert!(!m.select_tab(4));
        assert_eq!(m.tab, TAB_HOME);
    }

    #[test]
    fn server_toggle_transitions_start_and_stop() {
        let mut m = Model::default();
        assert_eq!(m.status, "Stopped");
        assert_eq!(m.toggle_server(), Some(UiCommand::Start));
        assert!(m.active);
        assert!(!m.stopping);
        assert_eq!(m.toggle_server(), Some(UiCommand::Stop));
        assert!(m.stopping);
        // Second click while stopping is ignored until backend reports Stopped.
        assert_eq!(m.toggle_server(), None);
        m.receive(UiEvent::Status("Stopped".into()));
        assert!(!m.active);
        assert!(!m.stopping);
        assert_eq!(m.toggle_server(), Some(UiCommand::Start));
    }

    #[test]
    fn gemini_connected_requires_live_event_and_resets_on_stop() {
        let mut m = Model::default();
        assert_eq!(m.gemini_label(), "Not connected");
        // Ignored while stopped.
        m.receive(UiEvent::GeminiConnected(true));
        assert!(!m.gemini_connected);
        assert_eq!(m.gemini_label(), "Not connected");

        m.toggle_server();
        assert_eq!(m.gemini_label(), "Waiting for Gemini");
        m.receive(UiEvent::Url("https://host.ts.net/mcp".into()));
        assert_eq!(m.gemini_label(), "Waiting for Gemini");

        m.receive(UiEvent::GeminiConnected(true));
        assert!(m.gemini_connected);
        assert_eq!(m.gemini_label(), "Connected");

        m.toggle_server();
        assert!(!m.gemini_connected);
        assert_eq!(m.gemini_label(), "Not connected");
        // Stale event while stopping is ignored.
        m.receive(UiEvent::GeminiConnected(true));
        assert!(!m.gemini_connected);
    }

    #[test]
    fn setup_link_is_separate_from_mcp_and_clears_on_retry() {
        let mut m = Model::default();
        m.toggle_server();
        m.receive(UiEvent::SetupLink(
            "https://other.example/f/funnel?node=node".into(),
        ));
        assert!(m.setup.is_empty());
        m.receive(UiEvent::SetupLink(
            "https://login.tailscale.com/f/funnel?node=n123".into(),
        ));
        m.receive(UiEvent::Status("Error. Enable Funnel first.".into()));
        assert!(m.setup.ends_with("n123"));
        assert!(m.url.is_empty());
        assert_eq!(
            m.copy_target(),
            Some("https://login.tailscale.com/f/funnel?node=n123")
        );
        m.toggle_server();
        assert!(m.setup.is_empty());
        assert_eq!(m.copy_target(), None);
    }

    #[test]
    fn stale_events_cannot_reopen_prompts_after_stop() {
        let mut m = Model::default();
        m.toggle_server();
        m.toggle_server();
        for state in ["Stopping", "Stopped", "Error starting"] {
            m.receive(UiEvent::Status(state.into()));
            m.receive(UiEvent::Url("https://example.test/mcp".into()));
            m.receive(UiEvent::PairPrompt("Expired 123456".into()));
            m.receive(UiEvent::ApprovalPending(Some(sample_approval(
                "stale", "Edit?",
            ))));
            m.receive(UiEvent::ApprovalQueueCount(3));
            assert!(m.url.is_empty());
            assert!(m.active_prompt().is_none());
            assert_eq!(m.pending_count(), 0);
            assert_eq!(m.decide_prompt(true), None);
        }
        assert_eq!(m.toggle_server(), Some(UiCommand::Start));
    }

    #[test]
    fn pairing_and_tool_approvals_stay_distinct_and_ordered() {
        let mut m = Model::default();
        m.toggle_server();
        m.select_tab(TAB_SETTINGS);
        assert_eq!(m.tab, TAB_SETTINGS);

        // Approval switches to Home and locks tab navigation.
        let focus = m.receive(UiEvent::ApprovalPending(Some(sample_approval(
            "req-1",
            "Approve file edit?",
        ))));
        assert!(focus);
        assert_eq!(m.tab, TAB_HOME);
        assert!(!m.select_tab(TAB_SKILLS));
        assert_eq!(m.tab, TAB_HOME);

        // Pairing takes priority when both exist.
        let focus_pair = m.receive(UiEvent::PairPrompt("PIN 482910".into()));
        assert!(focus_pair);
        assert_eq!(m.pending_count(), 2);
        assert_eq!(m.active_prompt(), Some(ActivePrompt::Pair("PIN 482910")));
        assert_eq!(m.copy_target(), None);

        assert_eq!(
            m.decide_prompt(false),
            Some(UiCommand::PairDecision { allow: false })
        );
        // Next prompt shown is the tool approval.
        assert_eq!(
            m.active_prompt(),
            Some(ActivePrompt::Approval(&sample_approval(
                "req-1",
                "Approve file edit?"
            )))
        );
        assert_eq!(
            m.decide_prompt(true),
            Some(UiCommand::ApprovalDecision {
                id: "req-1".into(),
                allow: true
            })
        );
        assert!(m.active_prompt().is_none());
        assert!(m.select_tab(TAB_SKILLS));
    }

    #[test]
    fn folder_manage_revoke_and_clear_all() {
        let mut m = Model::default();
        m.receive(UiEvent::Folders(
            (0..6)
                .map(|i| FolderGrantDto {
                    path: format!("C:\\work\\p{i}"),
                })
                .collect(),
        ));
        m.set_manage_folders(true);
        assert!(m.manage_folders);
        assert_eq!(m.folder_pages(), 2);
        m.page_folders(1);
        assert_eq!(m.folder_page, 1);

        assert_eq!(
            m.revoke_folder_row(0),
            Some(UiCommand::RevokeFolder {
                path: "C:\\work\\p4".into()
            })
        );
        assert_eq!(m.folders.len(), 5);
        assert_eq!(m.clear_folders(), UiCommand::ClearFolders);
        assert!(m.folders.is_empty());
        assert_eq!(m.folder_page, 0);
    }

    #[test]
    fn skills_add_remove_and_duplicates_state() {
        let mut m = Model::default();
        assert_eq!(
            m.add_skill_dir("  C:\\skills\\main  "),
            Some(UiCommand::AddSkillDir {
                path: "C:\\skills\\main".into()
            })
        );
        assert_eq!(m.add_skill_dir("   "), None);

        m.receive(UiEvent::Skills(SkillsSnapshotDto {
            dirs: vec![
                TrustedSkillDirDto {
                    path: "C:\\skills\\a".into(),
                    skill_count: 3,
                },
                TrustedSkillDirDto {
                    path: "C:\\skills\\b".into(),
                    skill_count: 2,
                },
            ],
            total_skills: 5,
            duplicates: vec![DuplicateSkillDto {
                name: "obsidian".into(),
                sources: vec!["C:\\skills\\a".into(), "C:\\skills\\b".into()],
            }],
        }));
        assert_eq!(m.skills.duplicates.len(), 1);
        assert_eq!(m.skills.duplicates[0].sources.len(), 2);
        m.select_skill_row(1);
        assert_eq!(
            m.remove_selected_skill_dir(),
            Some(UiCommand::RemoveSkillDir {
                path: "C:\\skills\\b".into()
            })
        );
    }

    #[test]
    fn activity_subtabs_pagination_and_actions() {
        let mut m = Model::default();
        m.receive(UiEvent::Activity(
            (0..7)
                .map(|i| ActivityDto {
                    id: i,
                    timestamp_ms: i * 1000,
                    category: "File".into(),
                    status: "Ok".into(),
                    message: format!("event {i}"),
                })
                .collect(),
        ));
        m.receive(UiEvent::Processes(vec![
            ProcessDto {
                id: "p1".into(),
                command: "npm run dev".into(),
                cwd: "C:\\app".into(),
                pid: 4242,
                running: true,
                exit_code: None,
            },
            ProcessDto {
                id: "p2".into(),
                command: "echo done".into(),
                cwd: "C:\\app".into(),
                pid: 4243,
                running: false,
                exit_code: Some(0),
            },
        ]));
        m.receive(UiEvent::Recovery(vec![RecoveryDto {
            id: "snap-1".into(),
            original_path: "C:\\app\\README.md".into(),
            created_at_unix_secs: 1_700_000_000,
            size_bytes: 2048,
            reason: "edit".into(),
        }]));

        assert_eq!(m.activity_pages(), 2);
        m.page_activity(1);
        assert_eq!(m.activity_page, 1);

        m.select_activity_tab(ACTIVITY_PROCESSES);
        assert_eq!(m.activity_page, 0);
        assert_eq!(
            m.stop_process_row(0),
            Some(UiCommand::StopProcess { id: "p1".into() })
        );
        assert_eq!(m.stop_process_row(1), None);

        m.select_activity_tab(ACTIVITY_RECOVERY);
        assert_eq!(
            m.request_restore_row(0),
            Some(UiCommand::RequestRestore {
                snapshot_id: "snap-1".into()
            })
        );
    }

    #[test]
    fn settings_defaults_and_cycle_commands() {
        let mut m = Model::default();
        assert_eq!(m.settings.recovery_retention_days, 7);
        assert_eq!(m.settings.recovery_max_mb, 500);
        assert!(m.settings.status_only_mode);

        let cmd = m.cycle_retention_days();
        assert_eq!(m.settings.recovery_retention_days, 14);
        assert_eq!(cmd, UiCommand::UpdateSettings(m.settings.clone()));
        m.cycle_retention_days();
        assert_eq!(m.settings.recovery_retention_days, 30);
        m.cycle_retention_days();
        assert_eq!(m.settings.recovery_retention_days, 1);
        m.cycle_retention_days();
        assert_eq!(m.settings.recovery_retention_days, 7);

        let cmd = m.cycle_max_mb();
        assert_eq!(m.settings.recovery_max_mb, 1000);
        assert_eq!(cmd, UiCommand::UpdateSettings(m.settings.clone()));
        m.cycle_max_mb();
        assert_eq!(m.settings.recovery_max_mb, 100);
        m.cycle_max_mb();
        assert_eq!(m.settings.recovery_max_mb, 250);
        m.cycle_max_mb();
        assert_eq!(m.settings.recovery_max_mb, 500);

        let mode_cmd = m.toggle_status_only_mode();
        assert!(!m.settings.status_only_mode);
        assert_eq!(mode_cmd, UiCommand::UpdateSettings(m.settings.clone()));
    }

    #[test]
    fn reject_invalid_links_and_normalize_crlf() {
        let mut m = Model::default();
        m.toggle_server();
        for link in [
            "http://localhost:8080/mcp",
            "https://example.test\nmore",
            "",
            "https://example.test\0",
        ] {
            m.receive(UiEvent::Url(link.into()));
            assert!(m.url.is_empty());
        }
        assert_eq!(normalize_crlf("a\nb\r\nc\rd"), "a\r\nb\r\nc\r\nd");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(retention_label(7), "7 days (Recommended)");
        assert_eq!(max_mb_label(500), "500 MB (Recommended)");
    }
}
