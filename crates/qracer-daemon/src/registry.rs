//! Adapter kinds the daemon can create, registered by the binary.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use qracer_core::adapter::Adapter;
use qracer_core::protocol::AdapterSpec;
use qracer_core::{Error, Result};
use serde_json::Value;

/// Creates an adapter for a session from its spec.
#[async_trait]
pub trait AdapterFactory: Send + Sync {
    async fn create(&self, spec: &AdapterSpec) -> Result<Arc<dyn Adapter>>;

    /// Undoes what a session of a killed daemon may have left in `pid`,
    /// which it had only attached to ([`Adapter::attached_process`]). The
    /// process itself must stay as it is otherwise. `None`: nothing to undo.
    async fn restore_attached(&self, _pid: u32) -> Option<Value> {
        None
    }
}

/// A factory that hands out one shared, stateless adapter.
struct Shared(Arc<dyn Adapter>);

#[async_trait]
impl AdapterFactory for Shared {
    async fn create(&self, _spec: &AdapterSpec) -> Result<Arc<dyn Adapter>> {
        Ok(Arc::clone(&self.0))
    }
}

#[derive(Default, Clone)]
pub struct AdapterRegistry {
    factories: BTreeMap<String, Arc<dyn AdapterFactory>>,
}

impl AdapterRegistry {
    pub fn new() -> Self {
        AdapterRegistry::default()
    }

    pub fn register(&mut self, kind: &str, factory: Arc<dyn AdapterFactory>) {
        self.factories.insert(kind.to_owned(), factory);
    }

    pub fn register_shared(&mut self, kind: &str, adapter: Arc<dyn Adapter>) {
        self.register(kind, Arc::new(Shared(adapter)));
    }

    pub fn kinds(&self) -> impl Iterator<Item = &str> {
        self.factories.keys().map(String::as_str)
    }

    pub fn contains(&self, kind: &str) -> bool {
        self.factories.contains_key(kind)
    }

    pub async fn restore_attached(&self, kind: &str, pid: u32) -> Option<Value> {
        self.factories.get(kind)?.restore_attached(pid).await
    }

    pub async fn create(&self, spec: &AdapterSpec) -> Result<Arc<dyn Adapter>> {
        let factory = self.factories.get(&spec.kind).ok_or_else(|| {
            let kinds: Vec<&str> = self.kinds().collect();
            Error::invalid_args(format!(
                "adapter {:?} has unknown kind {:?}; this build supports: {}",
                spec.name,
                spec.kind,
                kinds.join(", ")
            ))
        })?;
        factory.create(spec).await
    }
}
