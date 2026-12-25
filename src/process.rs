//! Starting an engine so that it can't outlive the server, even when the server is killed; and how much
//! memory there is for one.

use std::io;
use std::process::Stdio;

use serde::Serialize;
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

/// The machine's memory, in bytes.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Memory {
    /// What programs can still have.
    pub free: u64,
    pub total: u64,
}

/// Memory that programs can still have, in bytes, where the system tells.
pub fn free_memory() -> Option<u64> {
    memory().map(|m| m.free)
}

/// A line like `MemAvailable:    123 kB` from a file in /proc, in bytes.
#[cfg(target_os = "linux")]
fn kilobytes(text: &str, name: &str) -> Option<u64> {
    let line = text.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))?;
    Some(line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()? * 1024)
}

pub fn memory() -> Option<Memory> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        Some(Memory { free: kilobytes(&text, "MemAvailable")?, total: kilobytes(&text, "MemTotal")? })
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        let told = unsafe { GlobalMemoryStatusEx(&raw mut status) } != 0;
        told.then_some(Memory { free: status.ullAvailPhys, total: status.ullTotalPhys })
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    None
}

/// How busy the processor is, measured between one look and the next.
#[derive(Default)]
pub struct Processor(std::sync::Mutex<Option<Look>>);

struct Look {
    at: std::time::Instant,
    times: [u64; 2],
    busy: Option<f64>,
}

impl Processor {
    /// From 0 to 1. Not known at the first look.
    pub fn busy(&self) -> Option<f64> {
        let mut last = self.0.lock().unwrap();
        if let Some(look) = &*last
            && look.at.elapsed().as_millis() < 900
        {
            return look.busy; // two people are looking, and so soon it would say little
        }
        let times = processor_time()?;
        let busy = last.as_ref().and_then(|then| {
            let all = times[1].checked_sub(then.times[1]).filter(|a| *a > 0)?;
            Some(times[0].saturating_sub(then.times[0]) as f64 / all as f64)
        });
        *last = Some(Look { at: std::time::Instant::now(), times, busy });
        busy
    }
}

/// What the processor is called, where that is easy to find.
pub fn processor_name() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/cpuinfo").ok()?;
        let line = text.lines().find(|l| l.starts_with("model name"))?;
        Some(line.split_once(':')?.1.trim().to_owned())
    }
    #[cfg(not(target_os = "linux"))]
    None
}

/// How long all the cores together have worked, and how long there has been, in some unit.
fn processor_time() -> Option<[u64; 2]> {
    #[cfg(target_os = "linux")]
    {
        read_stat(&std::fs::read_to_string("/proc/stat").ok()?)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::GetSystemTimes;
        let [mut idle, mut kernel, mut user]: [FILETIME; 3] = unsafe { std::mem::zeroed() };
        if unsafe { GetSystemTimes(&raw mut idle, &raw mut kernel, &raw mut user) } == 0 {
            return None;
        }
        let number = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        let all = number(kernel) + number(user); // the kernel's has the idle time in it
        Some([all.saturating_sub(number(idle)), all])
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    None
}

/// The first line of /proc/stat: user, nice, system, idle, iowait, irq, softirq, steal, and two that
/// are in user and nice already.
#[cfg(any(target_os = "linux", test))]
fn read_stat(text: &str) -> Option<[u64; 2]> {
    let line = text.lines().next()?.strip_prefix("cpu ")?;
    let times: Vec<u64> = line.split_whitespace().take(8).map_while(|t| t.parse().ok()).collect();
    let all: u64 = times.iter().sum();
    let idle = times.get(3)? + times.get(4)?;
    Some([all - idle, all])
}

#[cfg(test)]
mod tests {
    #[test]
    fn proc_stat_is_read() {
        let text = "cpu  10 1 5 80 4 0 0 0 7 0\ncpu0 1 1 1 1\n";
        assert_eq!(super::read_stat(text), Some([16, 100]));
        assert_eq!(super::read_stat("intr 5"), None);
    }
}

/// The main memory a process has in use, in bytes. A model file that is mapped into it counts.
pub fn memory_of(process: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        kilobytes(&std::fs::read_to_string(format!("/proc/{process}/status")).ok()?, "VmRSS")
    }
    #[cfg(windows)]
    {
        windows::memory_of(process)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = process;
        None
    }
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
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    pub fn memory_of(process: u32) -> Option<u64> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process);
            if handle.is_null() {
                return None;
            }
            let mut memory: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            let told = K32GetProcessMemoryInfo(handle, &raw mut memory, size) != 0;
            CloseHandle(handle);
            told.then_some(memory.WorkingSetSize as u64)
        }
    }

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
