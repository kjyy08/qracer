//! Platform-independent core of qracer: protocol types, the adapter contract,
//! session references, the feature map model and the evidence bundle writer.

pub mod adapter;
pub mod batch;
pub mod condition;
pub mod config;
pub mod diff;
pub mod evidence;
pub mod map;
pub mod privacy;
pub mod profile;
pub mod protocol;
pub mod sandbox;
pub mod session;
pub mod text_edit;

#[cfg(feature = "fake")]
pub mod fake_adapter;

pub use protocol::{Error, ErrorCode, Result};

/// Adapters built into test builds, by kind. Empty unless the `fake` feature is on.
pub fn test_adapters() -> Vec<(&'static str, std::sync::Arc<dyn adapter::Adapter>)> {
    #[cfg(feature = "fake")]
    {
        vec![("fake", std::sync::Arc::new(fake_adapter::FakeAdapter))]
    }
    #[cfg(not(feature = "fake"))]
    {
        Vec::new()
    }
}
