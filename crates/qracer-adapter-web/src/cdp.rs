//! Untyped CDP calls with a time limit.
//!
//! Commands are sent as JSON and answered as JSON so that a newer Chrome with
//! new enum values does not fail to deserialize; the adapter reads only the
//! fields it needs.

use std::borrow::Cow;
use std::time::Duration;

use chromiumoxide::error::CdpError;
use chromiumoxide::types::MethodId;
use chromiumoxide::{Browser, Command, Method, Page};
use qracer_core::{Error, ErrorCode, Result};
use serde::{Serialize, Serializer};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct Raw {
    method: &'static str,
    params: Value,
}

impl Raw {
    pub fn new(method: &'static str, params: Value) -> Self {
        Raw { method, params }
    }
}

impl Serialize for Raw {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.params.serialize(serializer)
    }
}

impl Method for Raw {
    fn identifier(&self) -> MethodId {
        Cow::Borrowed(self.method)
    }
}

impl Command for Raw {
    type Response = Value;
}

/// Sends `method` to the page's session.
pub async fn call(
    page: &Page,
    limit: Duration,
    method: &'static str,
    params: Value,
) -> Result<Value> {
    match tokio::time::timeout(limit, page.execute(Raw::new(method, params))).await {
        Err(_) => Err(timeout(method, limit)),
        Ok(Err(error)) => Err(cdp_error(method, error, limit)),
        Ok(Ok(response)) => Ok(response.result),
    }
}

/// Sends `method` to the browser session.
pub async fn call_browser(
    browser: &Browser,
    limit: Duration,
    method: &'static str,
    params: Value,
) -> Result<Value> {
    match tokio::time::timeout(limit, browser.execute(Raw::new(method, params))).await {
        Err(_) => Err(timeout(method, limit)),
        Ok(Err(error)) => Err(cdp_error(method, error, limit)),
        Ok(Ok(response)) => Ok(response.result),
    }
}

pub fn timeout(what: &str, limit: Duration) -> Error {
    Error::new(
        ErrorCode::Timeout,
        format!(
            "{what} did not finish within {} ms (the page may be busy)",
            limit.as_millis()
        ),
    )
    .with_details(json!({"timeout_ms": limit.as_millis() as u64}))
}

pub fn cdp_error(method: &str, error: CdpError, limit: Duration) -> Error {
    match error {
        CdpError::Timeout => timeout(method, limit),
        CdpError::Chrome(error) => Error::adapter_failed(format!("{method}: {}", error.message))
            .with_details(json!({"cdp_method": method, "cdp_code": error.code})),
        other => Error::adapter_failed(format!("{method}: {other}"))
            .with_details(json!({"cdp_method": method})),
    }
}

/// Whether a Chrome error says the node is gone.
pub fn is_missing_node(error: &Error) -> bool {
    let message = error.message.to_ascii_lowercase();
    message.contains("no node") || message.contains("could not find node")
}
