pub mod ax;
mod browser;
mod cdp;
pub mod config;
mod logs;
pub mod png;
pub mod pointer;
pub mod refs;
pub mod script;
mod sensitive;
mod tabs;
mod text;

mod adapter;
pub use adapter::{KIND, Mode, WebAdapter, WebAdapterConfig, WebTarget, find_browser};
