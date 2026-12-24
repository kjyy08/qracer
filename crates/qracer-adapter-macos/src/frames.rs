//! What a Flutter app's own Dart VM service tells: whether the app draws (a
//! frame started after it was asked for) and what its semantics hold. Nothing
//! here captures pixels.
use crate::observation::{self, Rpc};
use crate::semantics::Semantics;
use crate::semantics_geometry::SemanticsGeometry;
use qracer_core::{Error, Result};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const CANCEL_LIMIT: Duration = Duration::from_millis(300);
const SEMANTICS_EXTENSION: &str = "ext.flutter.debugDumpSemanticsTreeInTraversalOrder";
const HIT_TEST_SEMANTICS_EXTENSION: &str =
    "ext.flutter.debugDumpSemanticsTreeInInverseHitTestOrder";
const SCHEDULER_LIBRARY: &str = "package:flutter/src/scheduler/binding.dart";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawnFrame {
    pub number: u64,
    pub requested_us: i64,
    pub started_us: i64,
    pub waited_ms: u64,
}

impl DrawnFrame {
    pub fn evidence(self, woken: bool) -> Value {
        json!({
            "basis": "flutter_frame_event",
            "number": self.number,
            "requested_us": self.requested_us,
            "started_us": self.started_us,
            "waited_ms": self.waited_ms,
            "woken": woken,
        })
    }

    fn from_event(message: &Value, isolate: &str, requested_us: i64) -> Option<(u64, i64)> {
        let event = &message["params"]["event"];
        if event["extensionKind"] != "Flutter.Frame" || event["isolate"]["id"] != isolate {
            return None;
        }
        let started = event["extensionData"]["startTime"].as_i64()?;
        let number = event["extensionData"]["number"].as_u64()?;
        (started >= requested_us).then_some((number, started))
    }
}

fn unexpected(what: &str) -> Error {
    Error::adapter_failed(format!("the Dart VM service did not report {what}"))
        .with_details(json!({"reason": "frame_source_unavailable"}))
}

fn id_of(items: &Value, key: &str, name: &str) -> Option<String> {
    items
        .as_array()?
        .iter()
        .find(|item| item[key] == name)
        .and_then(|item| item["id"].as_str())
        .map(str::to_owned)
}

/// The isolate that draws every view of the app. Views of several isolates
/// leave open which of them draws the target window.
fn sole_isolate(views: &Value) -> Result<String> {
    let mut isolates = views
        .as_array()
        .into_iter()
        .flatten()
        .map(|view| view["isolate"]["id"].as_str());
    let Some(Some(first)) = isolates.next() else {
        return Err(unexpected("a Flutter isolate"));
    };
    if isolates.any(|other| other != Some(first)) {
        return Err(
            Error::adapter_failed("the app shows views of more than one Flutter isolate")
                .with_details(json!({"reason": "frame_source_ambiguous"})),
        );
    }
    Ok(first.to_owned())
}

struct Connection {
    rpc: Rpc,
    isolate: String,
    /// The static field that holds the app's `SchedulerBinding`.
    binding: String,
}

impl Connection {
    async fn open(pid: i32, address: &str) -> Result<Self> {
        let mut rpc = observation::connect_vm(pid, observation::endpoint(address)?).await?;
        let views = rpc.call("_flutter.listViews", json!({}), None).await?;
        let isolate = sole_isolate(&views["views"])?;
        let state = rpc
            .call("getIsolate", json!({"isolateId": isolate}), None)
            .await?;
        let library = id_of(&state["libraries"], "uri", SCHEDULER_LIBRARY)
            .ok_or_else(|| unexpected("the Flutter scheduler library"))?;
        let library = object(&mut rpc, &isolate, &library).await?;
        let class = id_of(&library["classes"], "name", "SchedulerBinding")
            .ok_or_else(|| unexpected("the Flutter scheduler class"))?;
        let class = object(&mut rpc, &isolate, &class).await?;
        let binding = id_of(&class["fields"], "name", "_instance")
            .ok_or_else(|| unexpected("the Flutter scheduler instance"))?;
        Ok(Self {
            rpc,
            isolate,
            binding,
        })
    }

    /// The app queues events for every listener, so the stream is on only
    /// while a frame is awaited.
    async fn listen(&mut self, on: bool) -> Result<()> {
        let method = if on { "streamListen" } else { "streamCancel" };
        self.rpc
            .call(method, json!({"streamId": "Extension"}), None)
            .await
            .map(|_| ())
    }

    async fn next_frame(&mut self) -> Result<DrawnFrame> {
        let asked = Instant::now();
        let holder = object(&mut self.rpc, &self.isolate, &self.binding).await?;
        let binding = holder["staticValue"]["id"]
            .as_str()
            .ok_or_else(|| unexpected("the running Flutter scheduler"))?
            .to_owned();
        let requested_us = self
            .rpc
            .call("getVMTimelineMicros", json!({}), None)
            .await?["timestamp"]
            .as_i64()
            .ok_or_else(|| unexpected("its clock"))?;
        self.rpc
            .call(
                "invoke",
                json!({
                    "isolateId": self.isolate,
                    "targetId": binding,
                    "selector": "scheduleFrame",
                    "argumentIds": [],
                }),
                None,
            )
            .await?;
        loop {
            let message = self.rpc.next_message().await?;
            if let Some((number, started_us)) =
                DrawnFrame::from_event(&message, &self.isolate, requested_us)
            {
                return Ok(DrawnFrame {
                    number,
                    requested_us,
                    started_us,
                    waited_ms: asked.elapsed().as_millis() as u64,
                });
            }
        }
    }
}

async fn object(rpc: &mut Rpc, isolate: &str, id: &str) -> Result<Value> {
    rpc.call(
        "getObject",
        json!({"isolateId": isolate, "objectId": id}),
        None,
    )
    .await
}

/// Asks one app for frames over a connection kept between requests.
#[derive(Default)]
pub struct FrameSource(Option<Connection>);

impl FrameSource {
    /// Connects unless connected already.
    pub async fn connect(&mut self, pid: i32, address: &str, limit: Duration) -> Result<()> {
        if self.0.is_none() {
            let connection = tokio::time::timeout(limit, Connection::open(pid, address))
                .await
                .map_err(|_| unexpected("its state in time"))??;
            self.0 = Some(connection);
        }
        Ok(())
    }

    /// What the app put into its accessibility semantics last; `None` when
    /// it has none to show or does not say.
    pub async fn semantics(&mut self, limit: Duration) -> Option<Semantics> {
        Semantics::parse(&self.dump(SEMANTICS_EXTENSION, limit).await?)
    }

    /// Where the app places its semantics nodes; `None` when it does not say
    /// or its tree changed between the two dumps.
    pub async fn semantics_geometry(&mut self, limit: Duration) -> Option<SemanticsGeometry> {
        let traversal = self.dump(SEMANTICS_EXTENSION, limit).await?;
        let hit_test = self.dump(HIT_TEST_SEMANTICS_EXTENSION, limit).await?;
        SemanticsGeometry::parse(&traversal, &hit_test)
    }

    async fn dump(&mut self, extension: &str, limit: Duration) -> Option<String> {
        let mut connection = self.0.take()?;
        let request = json!({"isolateId": connection.isolate});
        let answer = tokio::time::timeout(limit, connection.rpc.call(extension, request, None))
            .await
            .ok()?;
        self.0 = Some(connection);
        Some(answer.ok()?["data"].as_str()?.to_owned())
    }

    /// The first frame started after this call, or `None` when the app drew
    /// none within `limit`. A broken connection is dropped, so that the next
    /// request connects again.
    pub async fn next_frame(&mut self, limit: Duration) -> Result<Option<DrawnFrame>> {
        let mut connection = self.0.take().ok_or_else(|| unexpected("a connection"))?;
        let frame = tokio::time::timeout(limit, async {
            connection.listen(true).await?;
            connection.next_frame().await
        })
        .await;
        let frame = match frame {
            Err(_) => None,
            Ok(frame) => Some(frame?),
        };
        if let Ok(Ok(())) = tokio::time::timeout(CANCEL_LIMIT, connection.listen(false)).await {
            self.0 = Some(connection);
        }
        Ok(frame)
    }
}
