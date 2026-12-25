//! Starting an engine so that it can't outlive the server, even when the server is killed.

use std::io;
use std::process::Stdio;

use tokio::process::{Child, Command};

/// Keeps the engine tied to this process. Must live as long as the engine.
pub struct Tie {
    #[cfg(windows)]
    _job: windows::Job,
}

pub fn spawn(mut command: Command) -> io::Result<(Child, Tie)> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);

    #[cfg(target_os = "linux")]
    unsafe {
        // Runs in the new process before the engine does; prctl and getppid are allowed there.
        let parent = std::process::id();
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(io::Error::other("the server has already stopped"));
            }
            Ok(())
        });
    }
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);

    let child = command.spawn()?;
    #[cfg(windows)]
    let tie = Tie { _job: windows::Job::holding(&child)? };
    #[cfg(not(windows))]
    let tie = Tie {};
    Ok((child, tie))
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::ptr;

    use tokio::process::Child;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    };

    /// Windows ends the processes in the job when its last handle closes, however this process ends.
    pub struct Job(HANDLE);

    // A handle can be used from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn holding(child: &Child) -> io::Result<Job> {
            let process = child.raw_handle().ok_or_else(|| io::Error::other("the engine stopped at once"))?;
            unsafe {
                let handle = CreateJobObjectW(ptr::null(), ptr::null());
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let job = Job(handle);
                let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let set = SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of_val(&limits) as u32,
                );
                if set == 0 || AssignProcessToJobObject(handle, process as HANDLE) == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(job)
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }
}
