//! Playback check 4, a double-click test of the native engine: one complete
//! public song, then part of a second one with a seek, signed out, with a report
//! next to the program.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ytm_native_audio::check::{CheckOptions, LongCheck, run_long_check};

const REPORT: &str = "ytm-playback-check-4-report.txt";

fn main() -> ExitCode {
    println!(
        "Vyro playback check 4. Signed out. Plays one whole song and half a minute of a\nsecond one: about 5 minutes. Press any key to stop early.\n"
    );
    let folder = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    let video = std::env::args().nth(1);
    let early_stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let keys = watch_keys(Arc::clone(&early_stop), Arc::clone(&done));
    let run = |folder: PathBuf| {
        let mut options = CheckOptions::long(video.as_deref(), folder.clone());
        options.report_name = Some(REPORT.to_owned());
        options.stop_file = Some(folder.join("ytm-playback-check-STOP"));
        options.other_stop_file =
            ytm_core::identity::config_dir().map(|dir| dir.join("native-audio-STOP"));
        options.echo = true;
        options.early_stop = Arc::clone(&early_stop);
        options.peak_memory = Some(system::peak_memory);
        run_long_check(options, LongCheck::default())
    };
    // A read-only folder (for example inside a zip view) falls back to temp.
    let result = run(folder).or_else(|_| run(std::env::temp_dir()));
    done.store(true, Ordering::Relaxed);
    if let Some(keys) = keys {
        let _ = keys.join();
    }
    let code = match result {
        Ok(report) => {
            println!("\n==================================================");
            println!("{}", report.verdict);
            println!("==================================================");
            println!("Report: {}", report.path.display());
            if report.ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        Err(error) => {
            println!("\nSTOPPED AT report: could not write the report ({})", error.kind());
            ExitCode::FAILURE
        }
    };
    system::wait_for_key();
    code
}

/// Sets `stop` at the first key press, until `done`. Only with a console.
fn watch_keys(stop: Arc<AtomicBool>, done: Arc<AtomicBool>) -> Option<std::thread::JoinHandle<()>> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return None;
    }
    std::thread::Builder::new()
        .spawn(move || {
            while !done.load(Ordering::Relaxed) {
                if system::key_pressed() {
                    stop.store(true, Ordering::Relaxed);
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        })
        .ok()
}

#[cfg(windows)]
mod system {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    unsafe extern "C" {
        fn _kbhit() -> i32;
        fn _getch() -> i32;
    }

    /// Peak working set of this process in bytes.
    pub fn peak_memory() -> Option<u64> {
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        // SAFETY: the structure is plain data that the call fills, its size is
        // passed, and the pseudo handle of the own process needs no closing.
        unsafe {
            let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            (GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) != 0)
                .then_some(counters.PeakWorkingSetSize as u64)
        }
    }

    pub fn key_pressed() -> bool {
        // SAFETY: C runtime console functions without arguments.
        unsafe {
            if _kbhit() == 0 {
                return false;
            }
            _getch();
        }
        true
    }

    pub fn wait_for_key() {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            return;
        }
        println!("Press any key to close.");
        // SAFETY: as above.
        unsafe {
            while _kbhit() != 0 {
                _getch();
            }
            _getch();
        }
    }
}

#[cfg(not(windows))]
mod system {
    pub fn peak_memory() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:"))?;
        line.split_whitespace().next()?.parse::<u64>().ok().map(|kb| kb * 1024)
    }

    pub fn key_pressed() -> bool {
        false
    }

    pub fn wait_for_key() {}
}
