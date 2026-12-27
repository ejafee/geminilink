// SPDX-License-Identifier: AGPL-3.0-only
//! MCP tool routers, approval DTO conversion, and UI event bridges for geminilink.

use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use files::{
    apply_delete, apply_write, list_entries, preview_create, preview_edit, read_file_lines,
    search_files, RecoveryStore, SnapshotMeta,
};
use policy::{
    display_path, ActivityCategory, ActivityDto, ActivityEntry, ActivityLog, ActivityStatus,
    ApprovalBroker, ApprovalError, ApprovalKind, ApprovalRequest, DuplicateSkillDto,
    FolderGrantDto, FolderGrants, PendingApprovalDto, ProcessDto, RecoveryDto, SettingsDto,
    SettingsStore, SkillInventory, SkillsConfig, SkillsSnapshotDto, TrustedSkillDirDto, UiEvent,
};
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{ServerCapabilities, ServerConfig},
    tool, tool_router,
    transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    },
    ServerHandler,
};
use runtime::{
    create_branch, create_commit, diff as git_diff_repo, log as git_log_repo, preview_branch,
    preview_commit, run_command as exec_powershell, status as git_status_repo, ProcessInfo,
    ProcessManager, DEFAULT_COMMAND_TIMEOUT, MAX_COMMAND_TIMEOUT,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const STATUS_MAX_BODY_BYTES: usize = 65_536;
const FULL_MAX_BODY_BYTES: usize = 1_048_576;
const DEFAULT_LIST_ENTRIES: usize = 200;
const MAX_LIST_ENTRIES: usize = 500;
const DEFAULT_SEARCH_RESULTS: usize = 50;
const MAX_SEARCH_RESULTS: usize = 200;
const DEFAULT_TAIL_LINES: usize = 100;
const MAX_TAIL_LINES: usize = 500;
const DEFAULT_GIT_LOG_LIMIT: usize = 20;
const MAX_GIT_LOG_LIMIT: usize = 200;
const MAX_ACTIVITY_SUMMARY_CHARS: usize = 180;

/// Shared backend state passed into MCP tool handlers and the desktop worker loop.
#[derive(Clone)]
pub struct AppContext {
    pub approvals: Arc<ApprovalBroker>,
    pub folders: Arc<FolderGrants>,
    pub skills: Arc<Mutex<SkillsConfig>>,
    pub settings: Arc<Mutex<SettingsStore>>,
    pub recovery: Arc<RecoveryStore>,
    pub processes: Arc<ProcessManager>,
    pub activity: Arc<ActivityLog>,
    pub events: mpsc::Sender<UiEvent>,
}

impl AppContext {
    pub fn emit(&self, event: UiEvent) {
        let _ = self.events.send(event);
    }

    pub fn record_activity(
        &self,
        category: ActivityCategory,
        status: ActivityStatus,
        message: impl AsRef<str>,
    ) {
        self.activity.record(category, status, message);
        self.emit_activity();
    }

    pub fn emit_pending_approvals(&self) {
        let pending = self.approvals.pending_list();
        let count = pending.len();
        let head = pending.first().map(approval_to_dto);
        self.emit(UiEvent::ApprovalPending(head));
        self.emit(UiEvent::ApprovalQueueCount(count));
    }

    pub fn emit_folders(&self) {
        let items = self
            .folders
            .list()
            .into_iter()
            .map(|p| FolderGrantDto {
                path: display_path(&p),
            })
            .collect();
        self.emit(UiEvent::Folders(items));
    }

    pub fn skills_inventory(&self) -> (Vec<std::path::PathBuf>, SkillInventory) {
        let guard = self.skills.lock().unwrap_or_else(|e| e.into_inner());
        (guard.trusted_dirs(), guard.discover())
    }

    pub fn emit_skills(&self) {
        let (trusted, inventory) = self.skills_inventory();
        let dirs = trusted
            .into_iter()
            .map(|dir| {
                let canon = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
                let count = inventory
                    .entries
                    .iter()
                    .filter(|entry| entry.source_dir == canon || entry.source_dir == dir)
                    .count();
                TrustedSkillDirDto {
                    path: display_path(&canon),
                    skill_count: count,
                }
            })
            .collect();
        let duplicates = inventory
            .duplicates
            .into_iter()
            .map(|dup| DuplicateSkillDto {
                name: dup.name,
                sources: dup
                    .entries
                    .into_iter()
                    .map(|e| display_path(&e.skill_dir))
                    .collect(),
            })
            .collect();
        self.emit(UiEvent::Skills(SkillsSnapshotDto {
            dirs,
            total_skills: inventory.entries.len(),
            duplicates,
        }));
    }

    pub fn emit_processes(&self) {
        let items = self
            .processes
            .list()
            .into_iter()
            .map(process_to_dto)
            .collect();
        self.emit(UiEvent::Processes(items));
    }

    pub fn emit_recovery(&self) {
        let items = self
            .recovery
            .list_snapshots(None)
            .into_iter()
            .map(recovery_to_dto)
            .collect();
        self.emit(UiEvent::Recovery(items));
    }

    pub fn emit_activity(&self) {
        let items = self
            .activity
            .list()
            .into_iter()
            .map(activity_to_dto)
            .collect();
        self.emit(UiEvent::Activity(items));
    }

    pub fn emit_settings(&self) {
        let current = {
            let guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            guard.get()
        };
        self.emit(UiEvent::Settings(SettingsDto {
            recovery_retention_days: current.recovery_retention_days,
            recovery_max_mb: current.recovery_max_mb,
            status_only_mode: current.status_only_mode,
        }));
    }

    pub fn emit_all(&self) {
        self.emit_settings();
        self.emit_skills();
        self.emit_folders();
        self.emit_processes();
        self.emit_recovery();
        self.emit_activity();
        self.emit_pending_approvals();
    }

    pub fn retention_and_max_bytes(&self) -> (u32, u64) {
        let current = {
            let guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            guard.get()
        };
        (
            current.recovery_retention_days,
            current.recovery_max_mb.saturating_mul(1024 * 1024),
        )
    }

    async fn await_approval(
        &self,
        kind: ApprovalKind,
        summary: String,
        detail: String,
        category: ActivityCategory,
        action_label: &str,
    ) -> Result<(), String> {
        let result = self
            .approvals
            .request(kind, summary, detail, ApprovalBroker::DEFAULT_TIMEOUT)
            .await;
        self.emit_pending_approvals();
        match result {
            Ok(true) => {
                self.record_activity(
                    category,
                    ActivityStatus::Allowed,
                    format!("Approved: {action_label}"),
                );
                Ok(())
            }
            Ok(false) => {
                self.record_activity(
                    category,
                    ActivityStatus::Denied,
                    format!("Denied: {action_label}"),
                );
                Err(format!("User denied {action_label}"))
            }
            Err(ApprovalError::Timeout) => {
                self.record_activity(
                    category,
                    ActivityStatus::Denied,
                    format!("Timed out: {action_label}"),
                );
                Err(format!("Approval timed out for {action_label}"))
            }
            Err(ApprovalError::Cancelled) => {
                self.record_activity(
                    category,
                    ActivityStatus::Denied,
                    format!("Cancelled: {action_label}"),
                );
                Err(format!("Approval cancelled for {action_label}"))
            }
            Err(ApprovalError::DuplicatePending) => {
                Err("An identical approval request is already pending.".to_owned())
            }
            Err(ApprovalError::ChannelClosed) => Err("Approval channel is unavailable.".to_owned()),
        }
    }
}

/// Maps a policy `ApprovalRequest` into the desktop IPC DTO with a clear human title.
pub fn approval_to_dto(req: &ApprovalRequest) -> PendingApprovalDto {
    let title = match &req.kind {
        ApprovalKind::FolderRead { .. } => "Allow folder read?",
        ApprovalKind::FileCreate { .. } => "Approve file create?",
        ApprovalKind::FileEdit { .. } => "Approve file edit?",
        ApprovalKind::FileDelete { .. } => "Approve file delete?",
        ApprovalKind::FileRestore { .. } => "Restore file copy?",
        ApprovalKind::RunCommand { .. } => "Run PowerShell command?",
        ApprovalKind::StartProcess { .. } => "Start background process?",
        ApprovalKind::GitCreateBranch { .. } => "Create Git branch?",
        ApprovalKind::GitCommit { .. } => "Create Git commit?",
    };
    PendingApprovalDto {
        id: req.id.clone(),
        title: title.to_owned(),
        summary: req.summary.clone(),
        detail: req.detail.clone(),
    }
}

/// Bridges legacy string events from `pairing::router` and `tunnel::open` into `UiEvent`.
pub fn pairing_event_bridge(events: mpsc::Sender<UiEvent>) -> mpsc::Sender<String> {
    let (tx, rx) = mpsc::channel::<String>();
    let _ = std::thread::Builder::new()
        .name("geminilink-pairing-bridge".into())
        .spawn(move || {
            for msg in rx {
                let ui_event = if let Some(v) = msg.strip_prefix("pair:") {
                    UiEvent::PairPrompt(v.to_owned())
                } else if let Some(v) = msg.strip_prefix("setup:") {
                    UiEvent::SetupLink(v.to_owned())
                } else if let Some(v) = msg.strip_prefix("url:") {
                    UiEvent::Url(v.to_owned())
                } else if let Some(v) = msg.strip_prefix("status:") {
                    UiEvent::Status(v.to_owned())
                } else if let Some(v) = msg.strip_prefix("log:") {
                    UiEvent::Log(v.to_owned())
                } else {
                    UiEvent::Log(msg)
                };
                if events.send(ui_event).is_err() {
                    break;
                }
            }
        });
    tx
}

fn process_to_dto(info: ProcessInfo) -> ProcessDto {
    ProcessDto {
        id: info.id,
        command: info.command,
        cwd: display_path(&info.cwd),
        pid: info.pid,
        running: info.running,
        exit_code: info.exit_code,
    }
}

fn recovery_to_dto(meta: SnapshotMeta) -> RecoveryDto {
    RecoveryDto {
        id: meta.id,
        original_path: display_path(&meta.original_path),
        created_at_unix_secs: meta.created_at_unix_secs,
        size_bytes: meta.size_bytes,
        reason: meta.reason,
    }
}

fn activity_to_dto(entry: ActivityEntry) -> ActivityDto {
    ActivityDto {
        id: entry.id,
        timestamp_ms: entry.timestamp_ms,
        category: format!("{:?}", entry.category),
        status: format!("{:?}", entry.status),
        message: entry.message,
    }
}

fn shorten(text: &str, max_chars: usize) -> String {
    let mut iter = text.chars();
    let head: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

fn status_check(ctx: &AppContext) -> String {
    let id = format!("{:08X}", rand::random::<u32>());
    ctx.emit(UiEvent::GeminiConnected(true));
    ctx.emit(UiEvent::Status(format!("Status check {id}")));
    ctx.emit(UiEvent::Log(format!("Gemini requested status {id}")));
    ctx.record_activity(
        ActivityCategory::Connection,
        ActivityStatus::Ok,
        format!("Status check {id}"),
    );
    format!("geminilink is online. Verification number {id}")
}

fn ensure_allowed_path(ctx: &AppContext, raw: &str) -> Result<std::path::PathBuf, String> {
    ctx.folders
        .is_allowed(Path::new(raw))
        .map_err(|e| e.to_string())
}

fn ensure_existing_dir(raw: &str) -> Result<std::path::PathBuf, String> {
    let path = Path::new(raw);
    if path.as_os_str().is_empty() {
        return Err("Directory path is empty.".to_owned());
    }
    let canon = std::fs::canonicalize(path)
        .map_err(|e| format!("Cannot resolve directory '{raw}': {e}"))?;
    let meta =
        std::fs::metadata(&canon).map_err(|e| format!("Cannot inspect directory '{raw}': {e}"))?;
    if !meta.is_dir() {
        return Err(format!("Path is not a directory: {}", display_path(&canon)));
    }
    Ok(canon)
}

/// Restores a recovery snapshot after showing a preview diff and receiving local approval.
///
/// When `require_folder_grant` is `true` (MCP tool calls), the snapshot's original path must
/// currently be inside an approved folder. Local UI requests set `require_folder_grant` to `false`.
pub async fn restore_with_approval(
    ctx: &AppContext,
    snapshot_id: &str,
    require_folder_grant: bool,
) -> Result<String, String> {
    let preview = ctx
        .recovery
        .prepare_restore(snapshot_id)
        .map_err(|e| e.to_string())?;
    let target_display = display_path(&preview.snapshot.original_path);
    if require_folder_grant {
        ctx.folders
            .is_allowed(&preview.snapshot.original_path)
            .map_err(|e| e.to_string())?;
    }

    let diff_text = preview.diff.as_ref().map(|d| d.unified.clone());
    let summary = format!("Restore {target_display} from snapshot {snapshot_id}");
    let mut detail = format!("Target: {target_display}\nSnapshot: {snapshot_id}");
    if !preview.current_exists {
        detail.push_str("\nNote: current file does not exist and will be recreated.");
    } else if preview.changed_since_snapshot {
        detail.push_str("\nWarning: file changed externally since this snapshot.");
    }
    if let Some(ref d) = diff_text {
        if !d.is_empty() {
            detail.push_str("\n\n");
            detail.push_str(d);
        }
    }

    ctx.await_approval(
        ApprovalKind::FileRestore {
            path: target_display.clone(),
            snapshot_id: snapshot_id.to_owned(),
            diff: diff_text,
        },
        summary,
        detail,
        ActivityCategory::File,
        &format!("restore {target_display}"),
    )
    .await?;

    if require_folder_grant {
        ctx.folders
            .is_allowed(&preview.snapshot.original_path)
            .map_err(|e| e.to_string())?;
    }

    let (retention_days, max_bytes) = ctx.retention_and_max_bytes();
    let restored_path = ctx
        .recovery
        .apply_restore(snapshot_id, retention_days, max_bytes)
        .map_err(|e| {
            ctx.record_activity(
                ActivityCategory::File,
                ActivityStatus::Error,
                format!("Restore failed for {target_display}: {e}"),
            );
            e.to_string()
        })?;
    ctx.emit_recovery();
    let restored_display = display_path(&restored_path);
    ctx.record_activity(
        ActivityCategory::File,
        ActivityStatus::Ok,
        format!("Restored {restored_display} from {snapshot_id}"),
    );
    Ok(format!(
        "Restored {restored_display} from snapshot {snapshot_id}"
    ))
}

#[derive(Clone)]
struct StatusService {
    ctx: AppContext,
}

#[tool_router]
impl StatusService {
    #[tool(
        description = "Check the geminilink connection and return a fresh verification number. No PC data is read.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn geminilink_status(&self) -> String {
        status_check(&self.ctx)
    }
}

#[rmcp::tool_handler]
impl ServerHandler for StatusService {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadSkillParams {
    /// Absolute path to the skill directory returned by `list_skills`.
    skill_dir: String,
    /// Relative path inside `skill_dir` to read (defaults to `SKILL.md`).
    rel_path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PathParam {
    /// Absolute local filesystem path.
    path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListFilesParams {
    /// Absolute directory path inside an approved folder.
    path: String,
    /// Optional relative subdirectory inside `path`.
    rel_path: Option<String>,
    /// Maximum number of entries to return (1..=500, default 200).
    max_entries: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchFilesParams {
    /// Absolute directory path inside an approved folder.
    path: String,
    /// Optional case-insensitive filename substring.
    name_query: Option<String>,
    /// Optional case-insensitive line-content substring.
    content_query: Option<String>,
    /// Maximum number of matches to return (1..=200, default 50).
    max_results: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadFileParams {
    /// Absolute file path inside an approved folder.
    path: String,
    /// Optional 1-based starting line number.
    start_line: Option<usize>,
    /// Optional 1-based ending line number (inclusive).
    end_line: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateFileParams {
    /// Absolute path of the new file inside an approved folder.
    path: String,
    /// UTF-8 content to write to the new file.
    content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EditFileParams {
    /// Absolute path of an existing file inside an approved folder.
    path: String,
    /// Exact unique text snippet to replace.
    old_text: String,
    /// Replacement text.
    new_text: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListRecoveryParams {
    /// Optional absolute file path to filter recovery copies.
    path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RestoreFileParams {
    /// Snapshot ID returned by `list_recovery_copies`.
    snapshot_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RunCommandParams {
    /// Exact PowerShell command to execute after local user approval.
    command: String,
    /// Working directory where the command will run.
    cwd: String,
    /// Optional timeout in seconds (1..=300, default 60).
    timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct StartProcessParams {
    /// Exact PowerShell command to run as a background process after local approval.
    command: String,
    /// Working directory where the process will run.
    cwd: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ProcessOutputParams {
    /// Process ID returned by `start_process` or `list_processes`.
    id: String,
    /// Number of trailing output lines to return (1..=500, default 100).
    tail_lines: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct StopProcessParams {
    /// Process ID returned by `start_process` or `list_processes`.
    id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GitRepoParams {
    /// Absolute path to a Git repository inside an approved folder.
    repo: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GitDiffParams {
    /// Absolute path to a Git repository inside an approved folder.
    repo: String,
    /// Show staged changes when true, unstaged changes otherwise.
    staged: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GitLogParams {
    /// Absolute path to a Git repository inside an approved folder.
    repo: String,
    /// Maximum number of commits to return (1..=200, default 20).
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GitCreateBranchParams {
    /// Absolute path to a Git repository inside an approved folder.
    repo: String,
    /// Name of the new branch to create.
    branch: String,
    /// Check out the new branch after creating it (default false).
    checkout: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GitCommitParams {
    /// Absolute path to a Git repository inside an approved folder.
    repo: String,
    /// Commit message.
    message: String,
    /// Optional repo-relative file paths to stage. If omitted or empty, stages tracked changes.
    paths: Option<Vec<String>>,
}

#[derive(Serialize)]
struct SkillEntryOut {
    name: String,
    folder_name: String,
    description: Option<String>,
    source_dir: String,
    skill_dir: String,
}

#[derive(Serialize)]
struct DuplicateSkillOut {
    name: String,
    sources: Vec<String>,
}

#[derive(Serialize)]
struct SkillsListOut {
    entries: Vec<SkillEntryOut>,
    duplicates: Vec<DuplicateSkillOut>,
}

#[derive(Serialize)]
struct DirEntryOut {
    name: String,
    path: String,
    is_dir: bool,
    size_bytes: u64,
}

#[derive(Serialize)]
struct SearchMatchOut {
    path: String,
    line: Option<usize>,
    snippet: Option<String>,
}

#[derive(Clone)]
struct FullService {
    ctx: AppContext,
}

#[tool_router]
impl FullService {
    #[tool(
        description = "Check the geminilink connection and return a fresh verification number. No PC data is read.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn geminilink_status(&self) -> String {
        status_check(&self.ctx)
    }

    #[tool(
        description = "List all discovered skills from trusted skill directories, including duplicates showing all sources.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn list_skills(&self) -> Result<String, String> {
        let (_, inventory) = self.ctx.skills_inventory();
        let out = SkillsListOut {
            entries: inventory
                .entries
                .into_iter()
                .map(|e| SkillEntryOut {
                    name: e.name,
                    folder_name: e.folder_name,
                    description: e.description,
                    source_dir: display_path(&e.source_dir),
                    skill_dir: display_path(&e.skill_dir),
                })
                .collect(),
            duplicates: inventory
                .duplicates
                .into_iter()
                .map(|d| DuplicateSkillOut {
                    name: d.name,
                    sources: d
                        .entries
                        .into_iter()
                        .map(|e| display_path(&e.skill_dir))
                        .collect(),
                })
                .collect(),
        };
        self.ctx.record_activity(
            ActivityCategory::Skill,
            ActivityStatus::Ok,
            format!("Listed {} skills", out.entries.len()),
        );
        serde_json::to_string_pretty(&out).map_err(|e| e.to_string())
    }

    #[tool(
        description = "Read a file inside a trusted skill directory (defaults to SKILL.md). Read-only and bounded to trusted directories.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn read_skill(&self, Parameters(p): Parameters<ReadSkillParams>) -> Result<String, String> {
        let rel = p.rel_path.as_deref().unwrap_or("SKILL.md");
        let content = {
            let guard = self.ctx.skills.lock().unwrap_or_else(|e| e.into_inner());
            guard.read_skill_file(Path::new(&p.skill_dir), rel)
        };
        match content {
            Ok(text) => {
                self.ctx.record_activity(
                    ActivityCategory::Skill,
                    ActivityStatus::Ok,
                    format!("Read skill file {rel}"),
                );
                Ok(text)
            }
            Err(err) => {
                self.ctx.record_activity(
                    ActivityCategory::Skill,
                    ActivityStatus::Denied,
                    format!("Blocked skill read: {err}"),
                );
                Err(err.to_string())
            }
        }
    }

    #[tool(
        description = "Request temporary read access to a local folder for the current session. Requires local approval.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn request_folder_access(
        &self,
        Parameters(p): Parameters<PathParam>,
    ) -> Result<String, String> {
        let canonical = ensure_existing_dir(&p.path)?;
        let display = display_path(&canonical);
        if self.ctx.folders.is_allowed(&canonical).is_ok() {
            return Ok(format!("Folder access already approved: {display}"));
        }

        self.ctx
            .await_approval(
                ApprovalKind::FolderRead {
                    path: display.clone(),
                },
                format!("Allow Gemini to read files in {display}"),
                format!("Folder: {display}\nAccess: Read access for this session only (cleared on Stop)."),
                ActivityCategory::Approval,
                &format!("folder access {display}"),
            )
            .await?;

        let granted = self
            .ctx
            .folders
            .grant(&canonical)
            .map_err(|e| e.to_string())?;
        self.ctx.emit_folders();
        let granted_display = display_path(&granted);
        Ok(format!("Folder access approved: {granted_display}"))
    }

    #[tool(
        description = "List entries inside an approved folder.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn list_files(&self, Parameters(p): Parameters<ListFilesParams>) -> Result<String, String> {
        let root = ensure_allowed_path(&self.ctx, &p.path)?;
        if let Some(rel) = p.rel_path.as_deref().filter(|s| !s.is_empty()) {
            let joined = root.join(rel);
            self.ctx
                .folders
                .is_allowed(&joined)
                .map_err(|e| e.to_string())?;
        }
        let max_entries = p
            .max_entries
            .unwrap_or(DEFAULT_LIST_ENTRIES)
            .clamp(1, MAX_LIST_ENTRIES);
        let entries =
            list_entries(&root, p.rel_path.as_deref(), max_entries).map_err(|e| e.to_string())?;
        let out: Vec<DirEntryOut> = entries
            .into_iter()
            .map(|e| DirEntryOut {
                name: e.name,
                path: display_path(&e.path),
                is_dir: e.is_dir,
                size_bytes: e.size_bytes,
            })
            .collect();
        self.ctx.record_activity(
            ActivityCategory::File,
            ActivityStatus::Ok,
            format!("Listed {} entries in {}", out.len(), display_path(&root)),
        );
        serde_json::to_string_pretty(&out).map_err(|e| e.to_string())
    }

    #[tool(
        description = "Search files by filename and/or text content inside an approved folder.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn search_files(&self, Parameters(p): Parameters<SearchFilesParams>) -> Result<String, String> {
        let root = ensure_allowed_path(&self.ctx, &p.path)?;
        let max_results = p
            .max_results
            .unwrap_or(DEFAULT_SEARCH_RESULTS)
            .clamp(1, MAX_SEARCH_RESULTS);
        let matches = search_files(
            &root,
            p.name_query.as_deref(),
            p.content_query.as_deref(),
            max_results,
        )
        .map_err(|e| e.to_string())?;
        let out: Vec<SearchMatchOut> = matches
            .into_iter()
            .map(|m| SearchMatchOut {
                path: display_path(&m.path),
                line: m.line,
                snippet: m.snippet,
            })
            .collect();
        self.ctx.record_activity(
            ActivityCategory::File,
            ActivityStatus::Ok,
            format!("Searched {} ({} matches)", display_path(&root), out.len()),
        );
        serde_json::to_string_pretty(&out).map_err(|e| e.to_string())
    }

    #[tool(
        description = "Read a UTF-8 file inside an approved folder with line numbers (capped at 200 KiB).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn read_file(&self, Parameters(p): Parameters<ReadFileParams>) -> Result<String, String> {
        let resolved = ensure_allowed_path(&self.ctx, &p.path)?;
        let text = read_file_lines(&resolved, p.start_line, p.end_line).map_err(|e| {
            self.ctx.record_activity(
                ActivityCategory::File,
                ActivityStatus::Error,
                format!("Read failed for {}: {e}", display_path(&resolved)),
            );
            e.to_string()
        })?;
        self.ctx.record_activity(
            ActivityCategory::File,
            ActivityStatus::Ok,
            format!("Read {}", display_path(&resolved)),
        );
        Ok(text)
    }

    #[tool(
        description = "Preview and create a new file inside an approved folder after local approval.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn create_file(
        &self,
        Parameters(p): Parameters<CreateFileParams>,
    ) -> Result<String, String> {
        let resolved = ensure_allowed_path(&self.ctx, &p.path)?;
        let display = display_path(&resolved);
        let preview = preview_create(&resolved, &p.content).map_err(|e| e.to_string())?;
        let diff_text = preview.diff.unified.clone();

        self.ctx
            .await_approval(
                ApprovalKind::FileCreate {
                    path: display.clone(),
                    preview: diff_text.clone(),
                },
                format!("Create file {display}"),
                format!("File: {display}\n\n{diff_text}"),
                ActivityCategory::File,
                &format!("create {display}"),
            )
            .await?;

        let resolved = ensure_allowed_path(&self.ctx, &p.path)?;
        let (retention_days, max_bytes) = self.ctx.retention_and_max_bytes();
        apply_write(
            &resolved,
            &p.content,
            &self.ctx.recovery,
            retention_days,
            max_bytes,
            "create_file",
        )
        .map_err(|e| e.to_string())?;
        self.ctx.emit_recovery();
        Ok(format!("Created {display}"))
    }

    #[tool(
        description = "Preview a unified diff and apply an exact single-match edit to a file inside an approved folder after local approval.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn edit_file(&self, Parameters(p): Parameters<EditFileParams>) -> Result<String, String> {
        let resolved = ensure_allowed_path(&self.ctx, &p.path)?;
        let display = display_path(&resolved);
        let preview =
            preview_edit(&resolved, &p.old_text, &p.new_text).map_err(|e| e.to_string())?;
        let diff_text = preview.diff.unified.clone();

        self.ctx
            .await_approval(
                ApprovalKind::FileEdit {
                    path: display.clone(),
                    diff: diff_text.clone(),
                },
                format!("Edit file {display}"),
                format!("File: {display}\n\n{diff_text}"),
                ActivityCategory::File,
                &format!("edit {display}"),
            )
            .await?;

        let resolved = ensure_allowed_path(&self.ctx, &p.path)?;
        let (retention_days, max_bytes) = self.ctx.retention_and_max_bytes();
        let snapshot = apply_write(
            &resolved,
            &preview.new_content,
            &self.ctx.recovery,
            retention_days,
            max_bytes,
            "edit_file",
        )
        .map_err(|e| e.to_string())?;
        self.ctx.emit_recovery();
        match snapshot {
            Some(meta) => Ok(format!("Updated {display} (recovery snapshot {})", meta.id)),
            None => Ok(format!("Updated {display}")),
        }
    }

    #[tool(
        description = "Save a recovery copy and delete a file inside an approved folder after local approval.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn delete_file(&self, Parameters(p): Parameters<PathParam>) -> Result<String, String> {
        let resolved = ensure_allowed_path(&self.ctx, &p.path)?;
        let display = display_path(&resolved);
        let meta =
            std::fs::metadata(&resolved).map_err(|e| format!("Cannot inspect '{display}': {e}"))?;
        if !meta.is_file() {
            return Err(format!("Path is not a file: {display}"));
        }

        self.ctx
            .await_approval(
                ApprovalKind::FileDelete {
                    path: display.clone(),
                },
                format!("Delete file {display}"),
                format!("File: {display}\nSize: {} bytes\nA recovery copy will be saved before deletion.", meta.len()),
                ActivityCategory::File,
                &format!("delete {display}"),
            )
            .await?;

        let resolved = ensure_allowed_path(&self.ctx, &p.path)?;
        let (retention_days, max_bytes) = self.ctx.retention_and_max_bytes();
        let snapshot = apply_delete(
            &resolved,
            &self.ctx.recovery,
            retention_days,
            max_bytes,
            "delete_file",
        )
        .map_err(|e| e.to_string())?;
        self.ctx.emit_recovery();
        Ok(format!(
            "Deleted {display} (recovery snapshot {})",
            snapshot.id
        ))
    }

    #[tool(
        description = "List saved file recovery snapshots, optionally filtered by original file path.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn list_recovery_copies(
        &self,
        Parameters(p): Parameters<ListRecoveryParams>,
    ) -> Result<String, String> {
        let filter = p.path.as_deref().map(Path::new);
        let items: Vec<RecoveryDto> = self
            .ctx
            .recovery
            .list_snapshots(filter)
            .into_iter()
            .map(recovery_to_dto)
            .collect();
        serde_json::to_string_pretty(&items).map_err(|e| e.to_string())
    }

    #[tool(
        description = "Preview and restore a file from a recovery snapshot after local approval.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn restore_file(
        &self,
        Parameters(p): Parameters<RestoreFileParams>,
    ) -> Result<String, String> {
        restore_with_approval(&self.ctx, &p.snapshot_id, true).await
    }

    #[tool(
        description = "Run a PowerShell command after local approval showing the exact command and working directory.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn run_command(
        &self,
        Parameters(p): Parameters<RunCommandParams>,
    ) -> Result<String, String> {
        if p.command.trim().is_empty() {
            return Err("Command must not be empty.".to_owned());
        }
        let cwd = ensure_existing_dir(&p.cwd)?;
        let cwd_display = display_path(&cwd);
        let timeout_dur = p
            .timeout_secs
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_COMMAND_TIMEOUT)
            .clamp(Duration::from_secs(1), MAX_COMMAND_TIMEOUT);

        self.ctx
            .await_approval(
                ApprovalKind::RunCommand {
                    command: p.command.clone(),
                    cwd: cwd_display.clone(),
                },
                format!("Run command in {cwd_display}"),
                format!(
                    "Working directory: {cwd_display}\nTimeout: {}s\n\n{}",
                    timeout_dur.as_secs(),
                    p.command
                ),
                ActivityCategory::Command,
                &format!(
                    "command '{}'",
                    shorten(&p.command, MAX_ACTIVITY_SUMMARY_CHARS)
                ),
            )
            .await?;

        let result = exec_powershell(&p.command, &cwd, timeout_dur)
            .await
            .map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&result).map_err(|e| e.to_string())
    }

    #[tool(
        description = "Start a managed background PowerShell process after local approval.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn start_process(
        &self,
        Parameters(p): Parameters<StartProcessParams>,
    ) -> Result<String, String> {
        if p.command.trim().is_empty() {
            return Err("Command must not be empty.".to_owned());
        }
        let cwd = ensure_existing_dir(&p.cwd)?;
        let cwd_display = display_path(&cwd);

        self.ctx
            .await_approval(
                ApprovalKind::StartProcess {
                    command: p.command.clone(),
                    cwd: cwd_display.clone(),
                },
                format!("Start background process in {cwd_display}"),
                format!("Working directory: {cwd_display}\n\n{}", p.command),
                ActivityCategory::Process,
                &format!(
                    "start process '{}'",
                    shorten(&p.command, MAX_ACTIVITY_SUMMARY_CHARS)
                ),
            )
            .await?;

        let info = self
            .ctx
            .processes
            .start(&p.command, &cwd)
            .map_err(|e| e.to_string())?;
        self.ctx.emit_processes();
        serde_json::to_string_pretty(&process_to_dto(info)).map_err(|e| e.to_string())
    }

    #[tool(
        description = "List tracked background processes and their current running state.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn list_processes(&self) -> Result<String, String> {
        let items: Vec<ProcessDto> = self
            .ctx
            .processes
            .list()
            .into_iter()
            .map(process_to_dto)
            .collect();
        self.ctx.emit(UiEvent::Processes(items.clone()));
        serde_json::to_string_pretty(&items).map_err(|e| e.to_string())
    }

    #[tool(
        description = "Read recent output lines from a tracked background process.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn read_process_output(
        &self,
        Parameters(p): Parameters<ProcessOutputParams>,
    ) -> Result<String, String> {
        let tail = p
            .tail_lines
            .unwrap_or(DEFAULT_TAIL_LINES)
            .clamp(1, MAX_TAIL_LINES);
        let lines = self
            .ctx
            .processes
            .read_output(&p.id, tail)
            .map_err(|e| e.to_string())?;
        Ok(lines.join("\n"))
    }

    #[tool(
        description = "Stop a tracked background process and all of its child processes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    fn stop_process(&self, Parameters(p): Parameters<StopProcessParams>) -> Result<String, String> {
        let stopped = self.ctx.processes.stop(&p.id).map_err(|e| e.to_string())?;
        self.ctx.emit_processes();
        self.ctx.record_activity(
            ActivityCategory::Process,
            ActivityStatus::Ok,
            format!("Stopped process {}", p.id),
        );
        if stopped {
            Ok(format!("Stopped process {}", p.id))
        } else {
            Ok(format!("Process {} had already exited", p.id))
        }
    }

    #[tool(
        description = "Show short Git branch and working tree status for a repository inside an approved folder.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn git_status(&self, Parameters(p): Parameters<GitRepoParams>) -> Result<String, String> {
        let repo = ensure_allowed_path(&self.ctx, &p.repo)?;
        let out = git_status_repo(&repo).map_err(|e| e.to_string())?;
        self.ctx.record_activity(
            ActivityCategory::Git,
            ActivityStatus::Ok,
            format!("git status in {}", display_path(&repo)),
        );
        Ok(out)
    }

    #[tool(
        description = "Show Git diff (staged or unstaged) for a repository inside an approved folder.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn git_diff(&self, Parameters(p): Parameters<GitDiffParams>) -> Result<String, String> {
        let repo = ensure_allowed_path(&self.ctx, &p.repo)?;
        let staged = p.staged.unwrap_or(false);
        let out = git_diff_repo(&repo, staged).map_err(|e| e.to_string())?;
        self.ctx.record_activity(
            ActivityCategory::Git,
            ActivityStatus::Ok,
            format!(
                "git diff{} in {}",
                if staged { " --cached" } else { "" },
                display_path(&repo)
            ),
        );
        Ok(out)
    }

    #[tool(
        description = "Show recent Git commit log entries for a repository inside an approved folder.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn git_log(&self, Parameters(p): Parameters<GitLogParams>) -> Result<String, String> {
        let repo = ensure_allowed_path(&self.ctx, &p.repo)?;
        let limit = p
            .limit
            .unwrap_or(DEFAULT_GIT_LOG_LIMIT)
            .clamp(1, MAX_GIT_LOG_LIMIT);
        let out = git_log_repo(&repo, limit).map_err(|e| e.to_string())?;
        self.ctx.record_activity(
            ActivityCategory::Git,
            ActivityStatus::Ok,
            format!("git log ({limit}) in {}", display_path(&repo)),
        );
        Ok(out)
    }

    #[tool(
        description = "Preview and create a new Git branch in a repository inside an approved folder after local approval.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn git_create_branch(
        &self,
        Parameters(p): Parameters<GitCreateBranchParams>,
    ) -> Result<String, String> {
        let repo = ensure_allowed_path(&self.ctx, &p.repo)?;
        let repo_display = display_path(&repo);
        let checkout = p.checkout.unwrap_or(false);
        let preview = preview_branch(&repo, &p.branch, checkout).map_err(|e| e.to_string())?;

        self.ctx
            .await_approval(
                ApprovalKind::GitCreateBranch {
                    repo: repo_display.clone(),
                    branch: preview.branch.clone(),
                },
                format!("Create Git branch {} in {}", preview.branch, repo_display),
                format!(
                    "Repository: {repo_display}\nCurrent branch: {}\nNew branch: {}\nCheckout: {checkout}",
                    preview.current_branch, preview.branch
                ),
                ActivityCategory::Git,
                &format!("create branch {}", preview.branch),
            )
            .await?;

        let repo = ensure_allowed_path(&self.ctx, &p.repo)?;
        let created = create_branch(&repo, &preview.branch, checkout).map_err(|e| e.to_string())?;
        Ok(if checkout {
            format!("Created and checked out branch {created}")
        } else {
            format!("Created branch {created}")
        })
    }

    #[tool(
        description = "Preview diff and create a Git commit in a repository inside an approved folder after local approval.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn git_commit(
        &self,
        Parameters(p): Parameters<GitCommitParams>,
    ) -> Result<String, String> {
        let repo = ensure_allowed_path(&self.ctx, &p.repo)?;
        let repo_display = display_path(&repo);
        let paths = p.paths.unwrap_or_default();
        let preview = preview_commit(&repo, &paths, &p.message).map_err(|e| e.to_string())?;

        let detail = format!(
            "Repository: {repo_display}\nBranch: {}\nMessage: {}\n\nStatus:\n{}\nDiff stat:\n{}\nDiff:\n{}",
            preview.branch, preview.message, preview.status, preview.diff_stat, preview.diff
        );

        self.ctx
            .await_approval(
                ApprovalKind::GitCommit {
                    repo: repo_display.clone(),
                    message: preview.message.clone(),
                    preview: detail.clone(),
                },
                format!("Commit to {} in {}", preview.branch, repo_display),
                detail,
                ActivityCategory::Git,
                &format!("git commit '{}'", shorten(&preview.message, 80)),
            )
            .await?;

        let repo = ensure_allowed_path(&self.ctx, &p.repo)?;
        let committed =
            create_commit(&repo, &paths, &preview.message).map_err(|e| e.to_string())?;
        serde_json::to_string_pretty(&committed).map_err(|e| e.to_string())
    }
}

#[rmcp::tool_handler]
impl ServerHandler for FullService {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

/// Builds the authenticated MCP router in either status-only or full-tools mode.
///
/// Caller must wrap this router with `pairing::router` before exposing it to the network.
pub fn server(origin: &str, ctx: AppContext, status_only: bool) -> axum::Router {
    let host = origin.trim_start_matches("https://");
    let max_body = if status_only {
        STATUS_MAX_BODY_BYTES
    } else {
        FULL_MAX_BODY_BYTES
    };
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_stateless_protocol_metadata_required(false)
        .with_json_response(true)
        .with_max_request_body_bytes(max_body)
        .with_allowed_hosts([host, "127.0.0.1", "localhost"])
        .with_allowed_origins([origin, "https://gemini.google.com"]);

    if status_only {
        let service: StreamableHttpService<StatusService, LocalSessionManager> =
            StreamableHttpService::new(
                move || Ok(StatusService { ctx: ctx.clone() }),
                Default::default(),
                config,
            );
        axum::Router::new().route_service("/mcp", service)
    } else {
        let service: StreamableHttpService<FullService, LocalSessionManager> =
            StreamableHttpService::new(
                move || Ok(FullService { ctx: ctx.clone() }),
                Default::default(),
                config,
            );
        axum::Router::new().route_service("/mcp", service)
    }
}
