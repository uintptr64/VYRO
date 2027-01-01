//! `ytm-app` — the main-process controller and binary wiring for the native rewrite.
//!
//! The binary is assembled from small, testable seams so the real engine, API
//! client, pages and windows can be plugged in without changing the controller:
//!
//! * [`controller`] owns navigation generations, API requests, cancellation, the
//!   in-memory session, optimistic writes and player command dispatch.
//! * [`services`] owns the fixed-order integrations (companion, Discord,
//!   OS layer), the companion authorizer broker, lyrics binding and updater.
//! * [`lifecycle`] owns window visibility, close-to-tray, tray recreation, deep links,
//!   crash state and bounded shutdown.
//! * [`startup`] implements the exact startup order (arguments, single instance,
//!   settings/state, then the window) with optional phase tracing.
//! * [`shell`] is the native egui shell host (main viewport plus separate windows).
//! * [`driver`] translates every shell/window action into store, service, controller
//!   and lifecycle calls so it can be tested without a display.
//!
//! Only `crates/ytm-app/**` is owned by this module; the other crates are used strictly
//! through their published contracts.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

pub mod account_context;
pub mod build_info;
pub mod cache;
pub mod channel;
pub mod controller;
pub mod crash;
pub mod diag;
pub mod diagnose;
pub mod discover;
pub mod driver;
pub mod engine;
pub mod focus;
pub mod graphics;
pub mod history;
pub mod lifecycle;
pub mod migrate;
#[cfg(target_os = "windows")]
pub mod native_window;
pub mod pages;
pub mod player;
pub mod quit_backstop;
pub mod resume;
pub mod runner;
pub mod runtime;
pub mod secret_status;
pub mod services;
pub mod session;
pub mod session_lifecycle;
pub mod shell;
pub mod sidebar;
pub mod sign_in;
pub mod sign_in_screen;
pub mod sign_in_start;
pub mod signals;
pub mod splash;
pub mod startup;
pub mod ui_slots;
pub mod vault;
pub mod watchdog;
pub mod watcher;

pub use channel::UiChannel;
pub use controller::{Controller, ControllerConfig, DemoHostControl, HostControl, RestartPolicy};
pub use engine::Player;
pub use lifecycle::{
    CloseDecision, Lifecycle, LifecycleConfig, LifecycleSnapshot, RecordingWindowBackend,
    WindowBackend, WindowCommand,
};
pub use runner::{TaskRunner, ThreadTaskRunner};
pub use runtime::{Runtime, RuntimeConfig, ShutdownReport};
pub use session::{NullSessionSink, SessionSink};
