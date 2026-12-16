//! Q3V#1D launcher — Rust rewrite of the Python/PyQt6 launcher.
//!
//! Layers (mirroring the Python architecture, see ARCHITECTURE.md):
//! * [`config`] — `branch.txt` config, `furl`, path resolution,
//!   cancellation/progress/log callback conventions, bounded
//!   parallel runner.
//! * [`bmod`] — installed-mod state (`.bmod`/`.tree`), manifest-size
//!   priorities, ownership map. Thread-safe, atomic writes.
//! * [`download_cache`] — deduplicating HTTP cache (single-flight,
//!   HEAD revalidation, `.part` resume, TTL text fetch).
//! * [`download_tools`] — `.dconf` parsing/install, streaming zip
//!   extraction, progress aggregation.
//! * [`upd`] — service layer: modlist, versions, update checks,
//!   prefetch-then-apply autoupdate, ownership-based removal.
//! * [`launch_game`] — engine.txt launch, Vulkan probe, URL check.
//! * [`task`] — background thread pool + event channel for the GUI.
//! * [`gui`] — egui frontend (feature `gui`).
//! * [`demowrite`] — demo conversion config generator.

pub mod bmod;
pub mod config;
pub mod demowrite;
pub mod download_cache;
pub mod download_tools;
pub mod error;
pub mod launch_game;
pub mod task;
pub mod upd;

#[cfg(feature = "gui")]
pub mod gui;
