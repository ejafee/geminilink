//! PowerShell command runner, Job Object background process manager, and Git helpers.

use std::fmt;

pub mod git;
#[cfg(windows)]
mod job;
pub mod processes;
pub mod shell;

pub use git::{
    create_branch, create_commit, current_branch, diff, log, preview_branch, preview_commit,
    status, GitBranchPreview, GitCommitPreview, GitCommitResult,
};
pub use processes::{ProcessInfo, ProcessManager};
pub use shell::{
    run_command, CommandResult, DEFAULT_COMMAND_TIMEOUT, MAX_COMMAND_TIMEOUT, MAX_OUTPUT_BYTES,
};

/// Error type returned by runtime command, process, and git operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    /// Working directory or repository path does not exist or is not a directory.
    InvalidCwd(String),
    /// Invalid user-supplied argument (for example empty command, empty commit message, or bad path).
    InvalidInput(String),
    /// Referenced background process ID was not found.
    NotFound(String),
    /// Windows Job Object creation, configuration, assignment, or termination failed.
    JobObject(String),
    /// Underlying I/O error.
    Io(String),
    /// Git command failed or rejected an operation.
    Git(String),
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCwd(msg) => write!(f, "invalid directory: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::JobObject(msg) => write!(f, "job object error: {msg}"),
            Self::Io(msg) => write!(f, "io error: {msg}"),
            Self::Git(msg) => write!(f, "git error: {msg}"),
        }
    }
}

impl std::error::Error for RuntimeError {}

impl From<std::io::Error> for RuntimeError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}
