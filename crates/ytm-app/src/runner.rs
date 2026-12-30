//! Off-UI-thread task spawning.
//!
//! API calls, player commands and integration work run on background threads. The
//! trait is the seam a real client's own runtime can plug into later; the default
//! implementation is a plain named OS thread per task, which is enough for
//! `DemoApi` and a fake player and keeps the binary free of an async runtime
//! dependency.

/// Spawns one background task.
pub trait TaskRunner: Send + Sync {
    /// Runs `task` on a worker thread. Must return promptly; the task may block.
    fn spawn(&self, name: &str, task: Box<dyn FnOnce() + Send + 'static>);
}

/// Default runner: one named OS thread per task.
#[derive(Debug, Default, Clone, Copy)]
pub struct ThreadTaskRunner;

impl TaskRunner for ThreadTaskRunner {
    fn spawn(&self, name: &str, task: Box<dyn FnOnce() + Send + 'static>) {
        let name = name.to_owned();
        if let Err(error) =
            std::thread::Builder::new().name(name).stack_size(512 * 1024).spawn(task)
        {
            ytm_log::warn!("could not spawn background task: {error}");
        }
    }
}
