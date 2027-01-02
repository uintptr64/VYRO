//! Read-only figures about this process and its OpenGL context, for the diagnostics
//! line in the log and Settings > About. No paths, names or other personal data.

/// A line in the app's log, for crates that only know this one.
pub fn info(line: &str) {
    ytm_log::info!("{line}");
}

/// Memory of the current process in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessMemory {
    /// Private bytes: commit charge on Windows, private resident pages on Linux.
    pub private_bytes: u64,
    /// Working set (resident set).
    pub working_set: u64,
    /// Private working set, Task Manager's "Memory" column.
    pub private_working_set: u64,
}

/// The process heap, which Rust allocates from (drivers may too).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeapMemory {
    /// Bytes handed out and not yet freed.
    pub allocated: u64,
    /// Bytes the heap has committed; the rest of it is free space it keeps.
    pub committed: u64,
    /// Highest private bytes the process has had.
    pub peak_private_bytes: u64,
}

/// `None` where unsupported.
pub fn heap_memory() -> Option<HeapMemory> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::Memory::{GetProcessHeap, HEAP_SUMMARY, HeapSummary};
        use windows::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows::Win32::System::Threading::GetCurrentProcess;
        let size = std::mem::size_of::<HEAP_SUMMARY>() as u32;
        let mut summary = HEAP_SUMMARY { cb: size, ..Default::default() };
        // SAFETY: the process heap lives as long as the process and `summary`
        // is writable, with its size set as the API documents.
        unsafe {
            let heap = GetProcessHeap().ok()?;
            if !HeapSummary(heap, 0, &mut summary).as_bool() {
                return None;
            }
        }
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        // SAFETY: the pseudo handle is always valid and `counters` is writable
        // and of the size passed.
        unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) }.ok()?;
        Some(HeapMemory {
            allocated: summary.cbAllocated as u64,
            committed: summary.cbCommitted as u64,
            peak_private_bytes: counters.PeakPagefileUsage as u64,
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Gives memory the allocator keeps for later back to the system. Freed pages
/// are decommitted, so private bytes fall; this is not working-set trimming.
/// For quiet moments: it holds the heap's locks while it works.
#[allow(unsafe_code)]
pub fn release_free_memory() {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::Memory::{HeapOptimizeResources, HeapSetInformation};
        // `HEAP_OPTIMIZE_RESOURCES_INFORMATION`: version 1, no flags.
        let information: [u32; 2] = [1, 0];
        // SAFETY: no heap handle means every heap of the process; the buffer
        // has the documented layout and its size is passed. Failure changes
        // nothing.
        let _ = unsafe {
            HeapSetInformation(
                None,
                HeapOptimizeResources,
                Some(information.as_ptr().cast()),
                std::mem::size_of_val(&information),
            )
        };
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: glibc's own call, safe from any thread.
        let _ = unsafe { malloc_trim(0) };
    }
}

/// Reads this process's memory, or `None` where unsupported.
pub fn process_memory() -> Option<ProcessMemory> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        };
        use windows::Win32::System::Threading::GetCurrentProcess;
        let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        counters.cb = size;
        // SAFETY: the pseudo handle is always valid and `counters` is a writable
        // PROCESS_MEMORY_COUNTERS_EX whose size is passed, as the API documents.
        unsafe {
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
                size,
            )
        }
        .ok()?;
        Some(ProcessMemory {
            private_bytes: counters.PrivateUsage as u64,
            working_set: counters.WorkingSetSize as u64,
            private_working_set: private_working_set().unwrap_or(0),
        })
    }
    #[cfg(target_os = "linux")]
    {
        parse_smaps_rollup(&std::fs::read_to_string("/proc/self/smaps_rollup").ok()?)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_smaps_rollup(text: &str) -> Option<ProcessMemory> {
    let field = |name: &str| {
        let line = text.lines().find_map(|line| line.strip_prefix(name))?;
        line.split_whitespace().next()?.parse::<u64>().ok().map(|kib| kib * 1024)
    };
    Some(ProcessMemory {
        private_bytes: field("Private_Clean:")? + field("Private_Dirty:")?,
        working_set: field("Rss:")?,
        private_working_set: field("Private_Clean:")? + field("Private_Dirty:")?,
    })
}

/// Resident pages that are not shared, counted as Task Manager does.
#[cfg(target_os = "windows")]
fn private_working_set() -> Option<u64> {
    use windows::Win32::System::ProcessStatus::QueryWorkingSet;
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut buffer = vec![0usize; 1 << 16];
    for _ in 0..4 {
        let bytes = u32::try_from(buffer.len() * size_of::<usize>()).ok()?;
        // SAFETY: the buffer is usize-aligned and writable for `bytes` bytes;
        // its first element receives the entry count.
        let ok = unsafe { QueryWorkingSet(GetCurrentProcess(), buffer.as_mut_ptr().cast(), bytes) };
        if ok.is_ok() {
            let count = buffer[0].min(buffer.len() - 1);
            // Bit 8 of an entry is "shared"; pages are 4 KiB.
            let private = buffer[1..=count].iter().filter(|e| **e & 0x100 == 0).count();
            return Some(private as u64 * 4096);
        }
        let wanted = buffer[0].saturating_add(4096).max(buffer.len() * 2);
        buffer = vec![0usize; wanted];
    }
    None
}

/// CPU time of the calling thread in milliseconds, from a fine-grained counter
/// (`QueryThreadCycleTime`, calibrated once, on Windows).
pub fn thread_cpu_ms() -> f64 {
    #[cfg(target_os = "windows")]
    {
        use std::sync::OnceLock;
        use windows::Win32::System::Threading::GetCurrentThread;
        use windows::Win32::System::WindowsProgramming::QueryThreadCycleTime;
        fn cycles() -> u64 {
            let mut value = 0u64;
            // SAFETY: the pseudo handle is valid and `value` is writable.
            let _ = unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut value) };
            value
        }
        static PER_MS: OnceLock<f64> = OnceLock::new();
        let per_ms = *PER_MS.get_or_init(|| {
            let (start, from) = (std::time::Instant::now(), cycles());
            while start.elapsed() < std::time::Duration::from_millis(20) {
                std::hint::spin_loop();
            }
            (cycles() - from) as f64 / (start.elapsed().as_secs_f64() * 1000.0)
        });
        cycles() as f64 / per_ms.max(1.0)
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::fs::read_to_string("/proc/thread-self/schedstat")
            .ok()
            .and_then(|t| t.split_whitespace().next()?.parse::<u64>().ok())
            .map_or(0.0, |ns| ns as f64 / 1e6)
    }
}

/// CPU seconds used by the whole process so far.
pub fn process_cpu_seconds() -> f64 {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let (mut created, mut exit, mut kernel, mut user) =
            (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        // SAFETY: four writable FILETIME out-parameters.
        let _ = unsafe {
            GetProcessTimes(GetCurrentProcess(), &mut created, &mut exit, &mut kernel, &mut user)
        };
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        (ticks(kernel) + ticks(user)) as f64 / 1e7
    }
    #[cfg(not(target_os = "windows"))]
    {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
        let rest = stat.rsplit(')').next().unwrap_or_default();
        let ticks: u64 =
            rest.split_whitespace().skip(11).take(2).filter_map(|v| v.parse::<u64>().ok()).sum();
        ticks as f64 / 100.0
    }
}

/// Vendor, renderer and version strings of the OpenGL context that is current on
/// this thread. Windows only; `None` elsewhere or without a current context.
pub fn current_gl_strings() -> Option<[String; 3]> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Graphics::OpenGL::{GL_RENDERER, GL_VENDOR, GL_VERSION, glGetString};
        let read = |name: u32| {
            // SAFETY: glGetString takes an enum and returns null or a static,
            // NUL-terminated string owned by the driver.
            let ptr = unsafe { glGetString(name) };
            if ptr.is_null() {
                return None;
            }
            // SAFETY: non-null results are NUL-terminated (OpenGL specification).
            let text = unsafe { std::ffi::CStr::from_ptr(ptr.cast()) };
            Some(text.to_string_lossy().into_owned())
        };
        Some([read(GL_VENDOR)?, read(GL_RENDERER)?, read(GL_VERSION)?])
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smaps_rollup_fields_are_summed_in_bytes() {
        let text = "Rss:  100 kB\nPrivate_Clean:  10 kB\nPrivate_Dirty:  20 kB\n";
        assert_eq!(
            parse_smaps_rollup(text),
            Some(ProcessMemory {
                private_bytes: 30 * 1024,
                working_set: 100 * 1024,
                private_working_set: 30 * 1024,
            })
        );
        assert_eq!(parse_smaps_rollup(""), None);
    }
}
