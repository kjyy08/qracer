//! A daemon of an older build of the same package version.

#![cfg(unix)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{TestHome, wait_until};
use qracer_daemon::{AdapterRegistry, Client, Home, ServeOptions};
use serde_json::{Value, json};

const OLD: &str = env!("CARGO_PKG_VERSION");

fn old_daemon(home: &TestHome) -> (tokio::runtime::Runtime, Home) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let daemon_home = Home::new(home.home());
    let mut registry = AdapterRegistry::new();
    for (kind, adapter) in qracer_core::test_adapters() {
        registry.register_shared(kind, Arc::clone(&adapter));
    }
    let options = ServeOptions {
        home: daemon_home.clone(),
        idle_timeout: Duration::from_secs(60),
        version: OLD.to_owned(),
    };
    runtime.spawn(qracer_daemon::serve(options, registry));
    let ready = wait_until(Duration::from_secs(10), || {
        runtime
            .block_on(Client::connect_existing(&daemon_home, OLD))
            .ok()
            .flatten()
            .is_some()
    });
    assert!(ready, "the old daemon did not start");
    (runtime, daemon_home)
}

fn old_call(runtime: &tokio::runtime::Runtime, home: &Home, method: &str, params: Value) -> Value {
    runtime.block_on(async {
        let mut client = Client::connect_existing(home, OLD)
            .await
            .unwrap()
            .expect("old daemon runs");
        client.call(method, params).await.unwrap()
    })
}

#[test]
fn an_old_build_without_sessions_is_replaced() {
    let home = TestHome::new();
    let (runtime, daemon_home) = old_daemon(&home);
    let status = old_call(&runtime, &daemon_home, "status", json!({}));
    assert_eq!(status["version"], OLD);

    let session = home.prepare_fake("demo");
    let status = home.ok(&["daemon", "status"]);
    assert_ne!(status["version"], OLD, "the new build answers: {status:#}");
    assert_ne!(status["pid"], json!(std::process::id()));
    home.ok(&["snapshot", "--session", &session]);
    home.ok(&["cleanup", "--session", &session]);
    drop(runtime);
}

#[test]
fn an_old_build_with_sessions_is_refused_and_its_sessions_kept() {
    let home = TestHome::new();
    let (runtime, daemon_home) = old_daemon(&home);
    let prepared = old_call(
        &runtime,
        &daemon_home,
        "prepare",
        json!({"adapter": {"name": "fake", "kind": "fake", "config": {}}, "target": "demo"}),
    );
    let session = prepared["session"].as_str().unwrap().to_owned();

    let error = home.fails(&["snapshot", "--session", &session], 3, "version_mismatch");
    assert_eq!(error["details"]["reason"], "build_mismatch", "{error:#}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("qracer daemon stop"), "{message}");
    assert!(!message.contains("unknown method"), "{message}");

    let status = old_call(&runtime, &daemon_home, "status", json!({}));
    assert_eq!(status["sessions"][0]["session"], session.as_str());
    assert_eq!(status["version"], OLD);

    let cleaned = old_call(
        &runtime,
        &daemon_home,
        "cleanup",
        json!({"session": session}),
    );
    assert_eq!(cleaned["sessions"][0]["already_closed"], false);
    old_call(&runtime, &daemon_home, "shutdown", json!({}));
    let gone = wait_until(Duration::from_secs(10), || {
        !qracer_daemon::client::lock_held(&daemon_home)
    });
    assert!(gone, "the old daemon did not stop");
    drop(runtime);
    // It ran in this process: keep the home's cleanup from killing that pid.
    std::fs::remove_file(home.home().join("run/daemon.lock")).unwrap();
}
