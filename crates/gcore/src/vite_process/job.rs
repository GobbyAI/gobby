//! The Windows job object that holds a started child with everything below it.

use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;

use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};

/// A job whose processes end when its last handle is closed, also by this process's end.
pub(super) fn new() -> io::Result<OwnedHandle> {
    // SAFETY: both pointers may be null: no security attributes and no name.
    let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so the handle is open and nothing else owns it.
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the job is open, and this class reads a JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    // which `limits` is.
    succeeded(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast::<c_void>(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    })?;
    Ok(job)
}

/// Put `child` in `job`, with every process it starts from here on.
pub(super) fn assign(job: &OwnedHandle, child: &tokio::process::Child) -> io::Result<()> {
    let process = child.raw_handle().ok_or(io::ErrorKind::NotFound)?;
    // SAFETY: `job` is open, and `child` keeps its own handle open for the whole call.
    succeeded(unsafe { AssignProcessToJobObject(job.as_raw_handle(), process) })
}

/// End every process in `job`.
pub(super) fn end(job: &OwnedHandle) -> io::Result<()> {
    // SAFETY: the job is open.
    succeeded(unsafe { TerminateJobObject(job.as_raw_handle(), 1) })
}

/// How many processes in `job` have not ended.
pub(super) fn active_processes(job: &OwnedHandle) -> io::Result<u32> {
    let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    // SAFETY: the job is open, this class writes a JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    // which `accounting` is, and the pointer to the written length may be null.
    succeeded(unsafe {
        QueryInformationJobObject(
            job.as_raw_handle(),
            JobObjectBasicAccountingInformation,
            (&raw mut accounting).cast::<c_void>(),
            size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            ptr::null_mut(),
        )
    })?;
    Ok(accounting.ActiveProcesses)
}

fn succeeded(result: windows_sys::core::BOOL) -> io::Result<()> {
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
