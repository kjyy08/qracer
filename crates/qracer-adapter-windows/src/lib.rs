//! Windows adapter: reads and operates program UIs through UI Automation
//! and captures windows with GDI (`PrintWindow`, or a screen crop).
//!
//! The platform-independent parts (target spec, process identity, UIA
//! property conversion, key parsing, capability table, error mapping, PNG
//! encoding) build everywhere so that their tests run on any OS; the
//! adapter itself is Windows only.

pub mod blocked;
pub mod cmdline;
pub mod config;
pub mod guard;
pub mod identity;
pub mod keys;
pub mod png;
pub mod policy;
pub mod tree;

#[cfg(windows)]
mod adapter;
#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod uia;
#[cfg(windows)]
mod win;

#[cfg(windows)]
pub use adapter::WindowsAdapter;

/// The adapter kind (`--adapter windows`).
pub const KIND: &str = "windows";
