//! Windows Job Object wrapper ensuring entire process trees terminate together.

use std::io;
use std::os::windows::io::RawHandle;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

use crate::RuntimeError;

/// Owning wrapper around a Windows Job Object handle configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
pub(crate) struct JobObject {
    handle: HANDLE,
}

// Kernel job handles are safe to transfer and share across threads; this struct
// owns the handle exclusively and closes it once in `Drop`.
unsafe impl Send for JobObject {}
unsafe impl Sync for JobObject {}

impl JobObject {
    /// Creates a new anonymous Job Object that kills all assigned processes when closed.
    pub(crate) fn new() -> Result<Self, RuntimeError> {
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(RuntimeError::JobObject(format!(
                "CreateJobObjectW failed: {}",
                io::Error::last_os_error()
            )));
        }

        let job = Self { handle };

        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        let ok = unsafe {
            SetInformationJobObject(
                job.handle,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(RuntimeError::JobObject(format!(
                "SetInformationJobObject failed: {}",
                io::Error::last_os_error()
            )));
        }

        Ok(job)
    }

    /// Assigns an existing process handle to this Job Object.
    pub(crate) fn assign_process(&self, process_handle: RawHandle) -> Result<(), RuntimeError> {
        let ok = unsafe { AssignProcessToJobObject(self.handle, process_handle as HANDLE) };
        if ok == 0 {
            return Err(RuntimeError::JobObject(format!(
                "AssignProcessToJobObject failed: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    /// Immediately terminates every process currently in this Job Object.
    pub(crate) fn terminate(&self, exit_code: u32) -> Result<(), RuntimeError> {
        let ok = unsafe { TerminateJobObject(self.handle, exit_code) };
        if ok == 0 {
            return Err(RuntimeError::JobObject(format!(
                "TerminateJobObject failed: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(())
    }
}

impl Drop for JobObject {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}
