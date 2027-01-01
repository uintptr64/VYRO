//! A scriptable view without any web engine, for tests and non-Windows builds.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use crate::Bounds;
use crate::flow::{View, ViewEvent, ViewFactory};

/// What the fake was asked to do, and what it will report next.
#[derive(Default)]
pub struct FakeState {
    pub events: Vec<ViewEvent>,
    pub profiles: Vec<PathBuf>,
    pub bounds: Bounds,
    pub visible: bool,
    pub focused: u32,
    pub navigations: Vec<String>,
    pub export_requests: u32,
    pub closed: u32,
    /// Views asked to stay unseen.
    pub background: u32,
    /// Keeps the "processes" alive after close.
    pub lingering: bool,
}

/// Shared handle: the test keeps one, the [`crate::Flow`] gets another.
#[derive(Clone, Default)]
pub struct Fake(Arc<Mutex<FakeState>>);

impl Fake {
    pub fn with<R>(&self, f: impl FnOnce(&mut FakeState) -> R) -> R {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub fn emit(&self, event: ViewEvent) {
        self.with(|state| state.events.push(event));
    }
}

impl ViewFactory for Fake {
    fn create(&self, profile: PathBuf, url: &str, bounds: Bounds) -> Box<dyn View> {
        self.with(|state| {
            state.profiles.push(profile);
            state.navigations.push(url.to_owned());
            state.bounds = bounds;
        });
        Box::new(self.clone())
    }
}

impl View for Fake {
    fn background(&mut self) {
        self.with(|state| state.background += 1);
    }
    fn set_bounds(&mut self, bounds: Bounds) {
        self.with(|state| state.bounds = bounds);
    }
    fn set_visible(&mut self, visible: bool) {
        self.with(|state| state.visible = visible);
    }
    fn focus(&mut self) {
        self.with(|state| state.focused += 1);
    }
    fn navigate(&mut self, url: &str) {
        self.with(|state| state.navigations.push(url.to_owned()));
    }
    fn request_export(&mut self) {
        self.with(|state| state.export_requests += 1);
    }
    fn poll(&mut self) -> Vec<ViewEvent> {
        self.with(|state| std::mem::take(&mut state.events))
    }
    fn close(&mut self) {
        self.with(|state| state.closed += 1);
    }
    fn is_gone(&mut self) -> bool {
        self.with(|state| !state.lingering)
    }
}
