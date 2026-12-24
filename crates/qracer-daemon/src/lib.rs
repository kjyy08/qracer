//! Resident side of qracer: IPC server, session table and adapter ownership,
//! plus the client the CLI uses to reach it (with auto-start).

#[cfg(any(windows, test))]
mod acl;
pub mod client;
mod daemon_env;
pub mod frame;
pub mod home;
mod lifecycle;
mod lock;
mod owned;
pub mod private;
pub mod registry;
pub mod sandboxes;
pub mod server;
mod sessions;
mod spawn;
pub mod transport;
#[cfg(windows)]
mod win;

pub use client::Client;
pub use home::Home;
pub use registry::{AdapterFactory, AdapterRegistry};
pub use server::{ServeOptions, serve};
pub use sessions::{inspect_recording_video, remux_recording_video};
pub use spawn::spawn_detached;
