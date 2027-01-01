//! Scheduling priority of the sound device's callback thread.

/// Puts the calling thread in the multimedia class scheduler's "Audio" task, or
/// makes it time critical when that is refused. For the device callback only:
/// no other thread is raised. The registration ends with the thread.
pub fn raise() {
    use windows::Win32::System::Threading::{
        AvSetMmThreadCharacteristicsW, GetCurrentThread, SetThreadPriority,
        THREAD_PRIORITY_TIME_CRITICAL,
    };
    use windows::core::w;

    let mut index = 0;
    // SAFETY: a static terminated name and a live out-value; both calls act on
    // the calling thread only.
    unsafe {
        if AvSetMmThreadCharacteristicsW(w!("Audio"), &mut index).is_err() {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        }
    }
}
