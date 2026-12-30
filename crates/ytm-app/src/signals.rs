//! Clean shutdown on OS termination signals (F019).
//!
//! SIGTERM/SIGINT (and Ctrl+C on other platforms) ask the runtime to quit through
//! the normal window-close path, so `main` runs the bounded `Runtime::shutdown`
//! flush of state, settings and logs instead of dying mid-write. The signal
//! thread only flips the flag and wakes the UI; it never performs teardown itself.

use std::sync::Arc;

use crate::runtime::Runtime;

/// Installs the termination-signal listener for the running app.
pub fn install(runtime: Arc<Runtime>) {
    let _ = std::thread::Builder::new()
        .name("ytm-signals".to_string())
        .stack_size(512 * 1024)
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                return;
            };
            rt.block_on(async move {
                wait_for_signal().await;
                runtime.request_quit();
            });
        });
}

#[cfg(unix)]
async fn wait_for_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).ok();
    let mut int = signal(SignalKind::interrupt()).ok();
    match (term.as_mut(), int.as_mut()) {
        (Some(term), Some(int)) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        }
        (Some(term), None) => {
            let _ = term.recv().await;
        }
        (None, Some(int)) => {
            let _ = int.recv().await;
        }
        (None, None) => {}
    }
}

#[cfg(windows)]
async fn wait_for_signal() {
    use tokio::signal::windows::{ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown};
    let mut shutdown = ctrl_shutdown().ok();
    let mut close = ctrl_close().ok();
    let mut logoff = ctrl_logoff().ok();
    let mut interrupt = ctrl_c().ok();
    if shutdown.is_none() && close.is_none() && logoff.is_none() && interrupt.is_none() {
        std::future::pending::<()>().await;
    }
    tokio::select! {
        _ = async {
            if let Some(signal) = shutdown.as_mut() {
                let _ = signal.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {}
        _ = async {
            if let Some(signal) = close.as_mut() {
                let _ = signal.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {}
        _ = async {
            if let Some(signal) = logoff.as_mut() {
                let _ = signal.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {}
        _ = async {
            if let Some(signal) = interrupt.as_mut() {
                let _ = signal.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {}
    }
}

#[cfg(not(any(unix, windows)))]
async fn wait_for_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
