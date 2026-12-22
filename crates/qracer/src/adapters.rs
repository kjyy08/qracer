//! Adapter kinds built into this binary and resolution of `--adapter <name>`.

use std::sync::Arc;

use async_trait::async_trait;
use qracer_adapter_external::ExternalAdapter;
use qracer_adapter_web::WebAdapter;
use qracer_core::adapter::Adapter;
use qracer_core::config::UserConfig;
use qracer_core::protocol::AdapterSpec;
use qracer_core::{Error, Result};
use qracer_daemon::{AdapterFactory, AdapterRegistry, Home};

/// Starts one external adapter per session.
struct ExternalFactory;

#[async_trait]
impl AdapterFactory for ExternalFactory {
    async fn create(&self, spec: &AdapterSpec) -> Result<Arc<dyn Adapter>> {
        let adapter = ExternalAdapter::start(&spec.name, spec.config.clone()).await?;
        Ok(Arc::new(adapter))
    }
}

/// One web adapter (one browser or tab) per session. The browser is started
/// or connected in `prepare`.
struct WebFactory;

#[cfg(unix)]
struct VmFactory;

#[cfg(unix)]
#[async_trait]
impl AdapterFactory for VmFactory {
    async fn create(&self, spec: &AdapterSpec) -> Result<Arc<dyn Adapter>> {
        Ok(Arc::new(qracer_adapter_vm::VmAdapter::new(
            &spec.name,
            spec.config.clone(),
        )?))
    }
}

#[async_trait]
impl AdapterFactory for WebFactory {
    async fn create(&self, spec: &AdapterSpec) -> Result<Arc<dyn Adapter>> {
        Ok(Arc::new(WebAdapter::new(&spec.name, spec.config.clone())?))
    }
}

/// One macOS adapter (one target app) per session. The app is attached to
/// or launched in `prepare`.
#[cfg(target_os = "macos")]
struct MacosFactory;

#[cfg(target_os = "macos")]
#[async_trait]
impl AdapterFactory for MacosFactory {
    async fn create(&self, spec: &AdapterSpec) -> Result<Arc<dyn Adapter>> {
        Ok(Arc::new(qracer_adapter_macos::MacosAdapter::new(
            &spec.name,
            spec.config.clone(),
        )?))
    }

    async fn restore_attached(&self, pid: u32) -> Option<serde_json::Value> {
        qracer_adapter_macos::restore_attached(pid).await
    }
}

/// One Windows adapter (one target program) per session. The program is
/// attached to or launched in `prepare`.
#[cfg(windows)]
struct WindowsFactory;

#[cfg(windows)]
#[async_trait]
impl AdapterFactory for WindowsFactory {
    async fn create(&self, spec: &AdapterSpec) -> Result<Arc<dyn Adapter>> {
        Ok(Arc::new(qracer_adapter_windows::WindowsAdapter::new(
            &spec.name,
            spec.config.clone(),
        )?))
    }
}

/// Every adapter kind this binary can run.
pub fn registry() -> AdapterRegistry {
    let mut registry = AdapterRegistry::new();
    registry.register(qracer_adapter_external::KIND, Arc::new(ExternalFactory));
    registry.register(qracer_adapter_web::KIND, Arc::new(WebFactory));
    #[cfg(unix)]
    registry.register(qracer_adapter_vm::KIND, Arc::new(VmFactory));
    #[cfg(target_os = "macos")]
    registry.register(qracer_adapter_macos::KIND, Arc::new(MacosFactory));
    #[cfg(windows)]
    registry.register(qracer_adapter_windows::KIND, Arc::new(WindowsFactory));
    for (kind, adapter) in qracer_core::test_adapters() {
        registry.register_shared(kind, adapter);
    }
    registry
}

pub fn known_surfaces() -> Vec<String> {
    let mut surfaces: std::collections::BTreeSet<String> =
        ["web", "macos", "windows", "external", "vm"]
            .into_iter()
            .map(str::to_owned)
            .collect();
    surfaces.extend(registry().kinds().map(str::to_owned));
    surfaces.into_iter().collect()
}

/// Resolves `name` to an adapter spec: first `[adapters.<name>]` in the
/// user config `$QRACER_HOME/config.toml` (the only file trusted with
/// adapter settings), then a built-in kind of the same name that needs no
/// configuration.
pub fn resolve(name: &str, home: &Home) -> Result<AdapterSpec> {
    let path = home.user_config_path();
    let registered = match home.read_user_config()? {
        Some(text) => {
            let config = UserConfig::parse(&text, &path)?;
            if let Some(spec) = config.spec(name)? {
                return Ok(spec);
            }
            config.adapters.keys().cloned().collect::<Vec<_>>()
        }
        None => Vec::new(),
    };
    let registry = registry();
    if registry.contains(name) && !matches!(name, "external" | "vm") {
        return Ok(AdapterSpec {
            name: name.to_owned(),
            kind: name.to_owned(),
            config: serde_json::json!({}),
        });
    }
    let built_in: Vec<&str> = registry
        .kinds()
        .filter(|k| !matches!(*k, "external" | "vm"))
        .collect();
    let list = |names: Vec<&str>| {
        if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        }
    };
    Err(Error::invalid_args(format!(
        "unknown adapter {name:?}: register it as [adapters.{name}] in {} (registered: {}; built-in: {})",
        path.display(),
        list(registered.iter().map(String::as_str).collect()),
        list(built_in),
    ))
    .with_details(serde_json::json!({
        "reason": "unknown_adapter",
        "user_config": path,
        "registered": registered,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_surfaces_include_cross_platform_and_registered_kinds() {
        let surfaces = known_surfaces();
        for kind in ["web", "macos", "windows", "external"] {
            assert!(surfaces.iter().any(|surface| surface == kind));
        }
        for kind in registry().kinds() {
            assert!(surfaces.iter().any(|surface| surface == kind));
        }
        assert!(surfaces.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn validation_surfaces_do_not_enable_unavailable_runtime_adapters() {
        assert!(known_surfaces().iter().any(|surface| surface == "windows"));
        assert!(known_surfaces().iter().any(|surface| surface == "macos"));
        #[cfg(not(windows))]
        assert!(!registry().contains("windows"));
        #[cfg(not(target_os = "macos"))]
        assert!(!registry().contains("macos"));
    }
}
