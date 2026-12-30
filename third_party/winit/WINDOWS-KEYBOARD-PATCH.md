# Patched winit 0.30.13

The crates.io release of winit 0.30.13 (Apache-2.0, see `LICENSE`), used through
`[patch.crates-io]` in the workspace `Cargo.toml`. All changes are in
`src/platform_impl/windows/event_loop.rs` and marked `VYRO patch`.

Why: switching the keyboard layout on Windows could freeze the window for good.

- `WM_INPUTLANGCHANGEREQUEST` (issue #4857, open): sent by layout switching
  tools. It is now answered at once, and the layout activated from a posted
  message.
- `WM_INPUTLANGCHANGE` (issue #4584, fixed upstream by #4582): the layout cache
  is refreshed before the default handling, as upstream does.

Why not subclass our own windows: the second fix needs winit's private layout
cache.

Drop this directory when a winit release handles both messages.
