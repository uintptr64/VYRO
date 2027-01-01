//! What the taskbar should show, and the loop that brings the shell up to date.
//!
//! The window thread and the services only write [`Wanted`] into a [`Mailbox`]; one
//! worker thread makes every shell call through [`Shell`]. A shell that never answers
//! stalls that thread and nothing else. Portable so that it is tested everywhere; the
//! Windows calls are in `windows_impl::taskbar`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::taskbar::{TaskbarProgress, ThumbarButton, icon_path, same_on_screen};

/// The least time between two moves of a progress bar that keeps its style.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);

/// The state the shell should show.
#[derive(Debug, Clone)]
pub(crate) struct Wanted {
    /// The subclassed window, `0` for none.
    pub(crate) hwnd: isize,
    /// `TaskbarButtonCreated` has arrived: no shell call is allowed before it.
    pub(crate) ready: bool,
    pub(crate) enabled: bool,
    /// Bumped when the window's taskbar button is created or lost.
    pub(crate) button: u64,
    /// Bumped to send everything again.
    pub(crate) refresh: u64,
    /// Bumped when the DPI or the theme changed, so icons are loaded again.
    pub(crate) icons: u64,
    pub(crate) buttons: Vec<ThumbarButton>,
    pub(crate) progress: TaskbarProgress,
    pub(crate) icons_dir: Option<PathBuf>,
}

/// The newest wanted state. Writers hold the lock only to store it.
pub(crate) struct Mailbox {
    wanted: Mutex<Wanted>,
    waker: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl Mailbox {
    pub(crate) const fn new() -> Self {
        Self {
            wanted: Mutex::new(Wanted {
                hwnd: 0,
                ready: false,
                enabled: false,
                button: 0,
                refresh: 0,
                icons: 0,
                buttons: Vec::new(),
                progress: TaskbarProgress::Unsupported,
                icons_dir: None,
            }),
            waker: OnceLock::new(),
        }
    }

    /// How to wake the worker. The first one set stays.
    pub(crate) fn set_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        let _ = self.waker.set(Box::new(waker));
    }

    pub(crate) fn snapshot(&self) -> Wanted {
        self.wanted.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Stores a change and wakes the worker if `change` says there was one. Never waits
    /// for the shell.
    pub(crate) fn change(&self, change: impl FnOnce(&mut Wanted) -> bool) {
        let changed = change(&mut self.wanted.lock().unwrap_or_else(PoisonError::into_inner));
        if changed && let Some(wake) = self.waker.get() {
            wake();
        }
    }
}

/// The shell, as the worker sees it. Only the worker thread calls these.
pub(crate) trait Shell {
    type Icon: Copy;
    fn load_icon(&mut self, path: &Path) -> Result<Self::Icon, String>;
    fn destroy_icon(&mut self, icon: Self::Icon);
    /// Adds the buttons (`add`) or updates them.
    fn buttons(
        &mut self,
        hwnd: isize,
        add: bool,
        hidden: bool,
        buttons: &[ThumbarButton],
        icons: &[Self::Icon],
    ) -> Result<(), String>;
    fn progress(&mut self, hwnd: isize, progress: &TaskbarProgress) -> Result<(), String>;
    /// Releases the shell object, on the thread that made it.
    fn release(&mut self);
}

/// What the worker knows the shell is showing.
pub(crate) struct Driver<S: Shell> {
    shell: S,
    hwnd: isize,
    button: u64,
    refresh: u64,
    icons_epoch: u64,
    icons_dir: PathBuf,
    icons: HashMap<&'static str, S::Icon>,
    added: bool,
    sent: Option<Vec<ThumbarButton>>,
    progress: Option<(TaskbarProgress, Instant)>,
}

impl<S: Shell> Driver<S> {
    pub(crate) fn new(shell: S) -> Self {
        Self {
            shell,
            hwnd: 0,
            button: 0,
            refresh: 0,
            icons_epoch: 0,
            icons_dir: PathBuf::new(),
            icons: HashMap::new(),
            added: false,
            sent: None,
            progress: None,
        }
    }

    fn forget(&mut self) {
        self.added = false;
        self.sent = None;
        self.progress = None;
        self.shell.release();
    }

    /// Brings the shell up to `wanted`. Returns when to run again if something is held
    /// back by the rate limit.
    pub(crate) fn step(&mut self, wanted: &Wanted, now: Instant) -> Option<Duration> {
        if wanted.hwnd != self.hwnd || wanted.button != self.button {
            self.hwnd = wanted.hwnd;
            self.button = wanted.button;
            self.forget();
        }
        if wanted.hwnd == 0 || !wanted.ready {
            return None;
        }
        if !wanted.enabled {
            // Thumbnail buttons cannot be removed from a window, only hidden.
            if self.added
                && let Some(buttons) = self.sent.take()
            {
                self.send_buttons(wanted.hwnd, true, &buttons);
            }
            if self.progress.is_some() {
                self.send_progress(wanted.hwnd, &TaskbarProgress::None);
            }
            self.forget();
            return None;
        }
        if wanted.refresh != self.refresh {
            self.refresh = wanted.refresh;
            self.sent = None;
            self.progress = None;
        }
        let wanted_dir = wanted.icons_dir.as_deref().unwrap_or(Path::new(""));
        if wanted.icons != self.icons_epoch || wanted_dir != self.icons_dir {
            self.icons_epoch = wanted.icons;
            self.icons_dir = wanted_dir.to_path_buf();
            for (_, icon) in self.icons.drain() {
                self.shell.destroy_icon(icon);
            }
            self.sent = None;
        }
        if !wanted.buttons.is_empty() && self.sent.as_ref() != Some(&wanted.buttons) {
            self.send_buttons(wanted.hwnd, false, &wanted.buttons);
            // Also after a failure: retry on the next change, not in a loop.
            self.sent = Some(wanted.buttons.clone());
        }
        if wanted.progress == TaskbarProgress::Unsupported {
            return None;
        }
        if let Some((sent, at)) = &self.progress {
            if same_on_screen(sent, &wanted.progress) {
                return None;
            }
            let only_moved = matches!(
                (sent, &wanted.progress),
                (TaskbarProgress::Bar { state: a, .. }, TaskbarProgress::Bar { state: b, .. })
                    if a == b
            );
            let wait = PROGRESS_INTERVAL.saturating_sub(now.saturating_duration_since(*at));
            if only_moved && !wait.is_zero() {
                return Some(wait);
            }
        }
        self.send_progress(wanted.hwnd, &wanted.progress);
        self.progress = Some((wanted.progress, now));
        None
    }

    fn send_buttons(&mut self, hwnd: isize, hidden: bool, buttons: &[ThumbarButton]) {
        let mut icons = Vec::with_capacity(buttons.len());
        for button in buttons {
            let icon = match self.icons.get(button.icon) {
                Some(icon) => *icon,
                None => match self.shell.load_icon(&icon_path(&self.icons_dir, button.icon)) {
                    Ok(icon) => {
                        self.icons.insert(button.icon, icon);
                        icon
                    }
                    Err(error) => {
                        ytm_log::info!("taskbar icon: {error}");
                        return;
                    }
                },
            };
            icons.push(icon);
        }
        let add = !self.added;
        let started = Instant::now();
        match self.shell.buttons(hwnd, add, hidden, buttons, &icons) {
            Ok(()) => self.added = true,
            Err(error) => ytm_log::info!("taskbar buttons: {error}"),
        }
        slow("taskbar-buttons", started);
    }

    fn send_progress(&mut self, hwnd: isize, progress: &TaskbarProgress) {
        let started = Instant::now();
        if let Err(error) = self.shell.progress(hwnd, progress) {
            ytm_log::debug!("taskbar progress: {error}");
        }
        slow("taskbar-progress", started);
    }
}

fn slow(op: &str, started: Instant) {
    if started.elapsed() > Duration::from_millis(250) {
        ytm_log::info!("slow os call op={op} ms={}", started.elapsed().as_millis());
    }
}

/// The worker loop. `wait` blocks until a wake or the given time, and says whether to
/// go on.
pub(crate) fn run<S: Shell>(
    mailbox: &Mailbox,
    shell: S,
    mut wait: impl FnMut(Option<Duration>) -> bool,
) {
    let mut driver = Driver::new(shell);
    loop {
        let retry = driver.step(&mailbox.snapshot(), Instant::now());
        if !wait(retry) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taskbar::ProgressState;
    use std::sync::Arc;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use ytm_core::{PlayerState, Track, VideoState};

    type Calls = Arc<Mutex<Vec<String>>>;

    struct Fake {
        calls: Calls,
        /// The first button call reports that it started, then blocks until released.
        block: Option<(Sender<()>, Receiver<()>)>,
    }

    impl Fake {
        fn new() -> (Self, Calls) {
            let calls = Calls::default();
            (Self { calls: calls.clone(), block: None }, calls)
        }
        fn note(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    impl Shell for Fake {
        type Icon = u32;
        fn load_icon(&mut self, _path: &Path) -> Result<u32, String> {
            self.note("load".into());
            Ok(1)
        }
        fn destroy_icon(&mut self, _icon: u32) {}
        fn buttons(
            &mut self,
            _hwnd: isize,
            add: bool,
            hidden: bool,
            buttons: &[ThumbarButton],
            _icons: &[u32],
        ) -> Result<(), String> {
            if let Some((started, release)) = self.block.take() {
                started.send(()).unwrap();
                let _ = release.recv();
            }
            let kind = if add { "add" } else { "update" };
            self.note(format!("{kind} {} hidden={hidden}", buttons[1].icon));
            Ok(())
        }
        fn progress(&mut self, _hwnd: isize, _progress: &TaskbarProgress) -> Result<(), String> {
            self.note("progress".into());
            Ok(())
        }
        fn release(&mut self) {}
    }

    fn buttons(playing: bool) -> Vec<ThumbarButton> {
        let state = PlayerState {
            track_state: if playing { VideoState::Playing } else { VideoState::Paused },
            track: Some(Track::placeholder("vid1")),
            ..PlayerState::default()
        };
        crate::taskbar::buttons(&state, Path::new("icons"))
    }

    fn bar(fraction: f64) -> TaskbarProgress {
        TaskbarProgress::Bar { fraction, state: ProgressState::Normal }
    }

    fn playing(mailbox: &Mailbox) {
        mailbox.change(|wanted| {
            wanted.hwnd = 7;
            wanted.ready = true;
            wanted.button = 1;
            wanted.enabled = true;
            wanted.buttons = buttons(true);
            wanted.progress = bar(0.0);
            true
        });
    }

    fn count(calls: &Calls, start: &str) -> usize {
        calls.lock().unwrap().iter().filter(|call| call.starts_with(start)).count()
    }

    #[test]
    fn a_minute_of_playback_makes_few_shell_calls() {
        let mailbox = Mailbox::new();
        playing(&mailbox);
        let (fake, calls) = Fake::new();
        let mut driver = Driver::new(fake);
        let start = Instant::now();
        // A state every 250 ms on a 100 second track.
        for tick in 0..240u32 {
            mailbox.change(|wanted| {
                wanted.progress = bar(f64::from(tick) / 400.0);
                true
            });
            driver.step(&mailbox.snapshot(), start + Duration::from_millis(250) * tick);
        }
        assert_eq!(count(&calls, "load"), 3);
        assert_eq!(count(&calls, "add"), 1);
        assert_eq!(count(&calls, "update"), 0);
        assert!((30..=61).contains(&count(&calls, "progress")));
    }

    #[test]
    fn nothing_is_called_before_the_taskbar_button_exists() {
        let mailbox = Mailbox::new();
        playing(&mailbox);
        mailbox.change(|wanted| {
            wanted.ready = false;
            true
        });
        let (fake, calls) = Fake::new();
        Driver::new(fake).step(&mailbox.snapshot(), Instant::now());
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_new_taskbar_button_adds_again_and_disabling_hides() {
        let mailbox = Mailbox::new();
        playing(&mailbox);
        let (fake, calls) = Fake::new();
        let mut driver = Driver::new(fake);
        driver.step(&mailbox.snapshot(), Instant::now());
        mailbox.change(|wanted| {
            wanted.button += 1;
            true
        });
        driver.step(&mailbox.snapshot(), Instant::now());
        assert_eq!(count(&calls, "add"), 2);
        assert_eq!(count(&calls, "load"), 3);
        mailbox.change(|wanted| {
            wanted.enabled = false;
            true
        });
        driver.step(&mailbox.snapshot(), Instant::now());
        assert!(calls.lock().unwrap().iter().any(|call| call.ends_with("hidden=true")));
    }

    #[test]
    fn a_blocked_shell_stalls_only_the_worker() {
        let mailbox = Arc::new(Mailbox::new());
        let (wake, woken) = channel::<()>();
        let (started, has_started) = channel();
        let (release, blocked) = channel();
        let (mut fake, calls) = Fake::new();
        fake.block = Some((started, blocked));
        let waker = Mutex::new(wake);
        mailbox.set_waker(move || {
            let _ = waker.lock().unwrap().send(());
        });
        playing(&mailbox);
        let worker_mailbox = mailbox.clone();
        let (done, finished) = channel();
        std::thread::spawn(move || {
            run(&worker_mailbox, fake, |_| woken.recv_timeout(Duration::from_secs(2)).is_ok());
            let _ = done.send(());
        });
        has_started.recv_timeout(Duration::from_secs(5)).unwrap();
        // These return although the worker is stuck in the shell, as does disabling.
        for playing in [false, true, false] {
            mailbox.change(|wanted| {
                wanted.buttons = buttons(playing);
                true
            });
        }
        assert!(calls.lock().unwrap().iter().all(|call| call == "load"));
        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(count(&calls, "add"), 1);
        // Only the newest state is sent.
        assert_eq!(count(&calls, "update play-button.png"), 1);
        assert_eq!(count(&calls, "update"), 1);
    }
}
