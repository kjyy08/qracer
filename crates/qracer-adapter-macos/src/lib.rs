//! macOS adapter: reads and operates app UIs through the Accessibility API
//! (AXUIElement) and captures windows with ScreenCaptureKit.
//!
//! The platform-independent parts (target spec, process identity, AX value
//! conversion, capability table, error mapping) build everywhere so that
//! their tests run on any OS; the adapter itself is macOS only.

pub mod config;
pub mod diagnostics;
pub mod identity;
pub mod intervention;
pub mod keys;
#[cfg(target_os = "macos")]
pub mod observation;
#[path = "pointer/plan.rs"]
pub mod pointer_plan;
pub mod policy;
pub mod toolkit;
pub mod tree;
pub mod visibility;

#[cfg(target_os = "macos")]
mod activation;
#[cfg(target_os = "macos")]
mod adapter;
#[cfg(target_os = "macos")]
mod apps;
#[cfg(target_os = "macos")]
mod ax;
#[cfg(target_os = "macos")]
mod capture;
#[cfg(target_os = "macos")]
mod frames;
#[cfg(target_os = "macos")]
pub mod guard;
#[cfg(target_os = "macos")]
mod input;
#[cfg(target_os = "macos")]
pub mod overlay;
#[cfg(target_os = "macos")]
mod semantics;
#[cfg(target_os = "macos")]
mod semantics_geometry;

#[cfg(target_os = "macos")]
pub use activation::restore_attached;
#[cfg(target_os = "macos")]
pub use adapter::MacosAdapter;

/// The adapter kind (`--adapter macos`).
pub const KIND: &str = "macos";
