use super::*;

impl SessionTable {
    pub async fn prepare(&self, params: PrepareParams) -> Result<PrepareReply> {
        self.prepare_with(params, None).await
    }

    pub async fn prepare_with(
        &self,
        mut params: PrepareParams,
        sandbox: Option<Value>,
    ) -> Result<PrepareReply> {
        if let Some(checks) = &params.checks {
            if checks.connections.len() > 16
                || checks
                    .connections
                    .iter()
                    .any(|address| !address.ip().is_loopback() || address.port() == 0)
            {
                return Err(Error::invalid_args(
                    "prepare checks accept up to 16 explicit loopback IP:port addresses",
                ));
            }
            if checks.http.len() > 16
                || checks
                    .http
                    .iter()
                    .any(|check| !check.url.starts_with("http://"))
            {
                return Err(Error::invalid_args(
                    "prepare checks accept up to 16 http:// URLs on loopback hosts",
                ));
            }
            if checks.files.len() > 16 || checks.files.iter().any(|path| !path.is_absolute()) {
                return Err(Error::invalid_args(
                    "prepare checks accept up to 16 absolute file paths",
                ));
            }
        }
        let wait_for_app = WaitForApp::from_millis(params.wait_for_app_ms.unwrap_or(0))?.duration();
        // Before anything is created: a refused link leaves no bundle.
        let link = match params.link_session.clone() {
            Some(linked) => Some(self.link_target(&linked, &mut params).await?),
            None => None,
        };
        let evidence_root = match &params.evidence_dir {
            Some(dir) if !dir.is_absolute() => {
                return Err(Error::invalid_args(format!(
                    "evidence directory {} must be absolute",
                    dir.display()
                )));
            }
            Some(dir) => dir.clone(),
            None => self.default_evidence_root.clone(),
        };
        let adapter = self.registry.create(&params.adapter).await?;
        let info = adapter.describe();
        if !adapter_protocol_supported(info.protocol) {
            return Err(Error::adapter_failed(format!(
                "adapter {} speaks protocol {}, expected 1 or 2",
                info.name, info.protocol
            ))
            .with_details(json!({"expected": [1, 2], "actual": info.protocol})));
        }
        let id = SessionId::generate();
        let context = SessionContext {
            id: id.clone(),
            feature_id: params.feature_id.clone(),
            scene_id: params.scene_id.clone(),
        };
        let bundle = EvidenceBundle::create(
            &evidence_root,
            BundleMeta {
                session: id.clone(),
                feature_id: params.feature_id.clone(),
                scene_id: params.scene_id.clone(),
                target: TargetRecord {
                    adapter: params.adapter.name.clone(),
                    identity: None,
                    version: None,
                },
            },
        )
        .map_err(|e| {
            Error::invalid_args(format!(
                "cannot create evidence directory under {}: {e}",
                evidence_root.display()
            ))
        })?;
        let mut session = Session {
            adapter: Arc::clone(&adapter),
            capabilities: info.capabilities.clone(),
            info,
            profile: None,
            context: context.clone(),
            state: Value::Null,
            observation: Observation::default(),
            last_tree: None,
            latest_shot: None,
            bundle,
            pending_action: None,
            recording: None,
            recording_summary: None,
            private_window: Default::default(),
            action_privacy: HashMap::new(),
            submitted_requests: HashMap::new(),
            action_expectations: HashMap::new(),
            pending_diagnostics: None,
            closed: false,
            warnings: Vec::new(),
        };
        let mut request = json!({
            "adapter": {"name": params.adapter.name, "kind": params.adapter.kind},
            "target": params.target,
        });
        if let Some(ms) = params.wait_for_app_ms {
            request["wait_for_app_ms"] = json!(ms);
        }
        if let Some(defaults) = &params.defaults {
            request["defaults"] = defaults.clone();
        }
        if let Some(feature_map) = &params.feature_map {
            request["feature_map"] = feature_map.clone();
        }
        if let Some(link) = &link {
            request["link_session"] = json!(link);
        }
        if let Some(sandbox) = sandbox {
            request["sandbox"] = sandbox;
        }
        let ts_start = now();
        let started = Instant::now();
        let mut attempts = 0u32;
        let mut result = loop {
            attempts += 1;
            let result = adapter
                .prepare(PrepareRequest {
                    session: context.clone(),
                    target: params.target.clone(),
                })
                .await;
            let not_running = matches!(&result, Err(e) if e.details["reason"] == "app_not_running");
            let pause = Duration::from_millis(APP_POLL_MS);
            if !not_running || started.elapsed() + pause > wait_for_app {
                break result;
            }
            tokio::time::sleep(pause).await;
        };
        let mut window_ready = None;
        if result.is_ok() && !wait_for_app.is_zero() {
            let state = result.as_ref().map(|o| o.state.clone()).unwrap_or_default();
            loop {
                let window = adapter
                    .window(WindowRequest {
                        session: context.clone(),
                        state: state.clone(),
                    })
                    .await;
                let ready = matches!(window, Ok(Some(_)) | Ok(None));
                let pause = Duration::from_millis(APP_POLL_MS);
                if ready || started.elapsed() + pause > wait_for_app {
                    window_ready = Some(ready);
                    break;
                }
                tokio::time::sleep(pause).await;
            }
            if window_ready == Some(true) {
                match adapter
                    .finish_prepare(WindowRequest {
                        session: context.clone(),
                        state: state.clone(),
                    })
                    .await
                {
                    Ok(Some(updated)) => result = Ok(updated),
                    Ok(None) => {}
                    Err(error) => {
                        let _ = adapter
                            .cleanup(CleanupRequest {
                                session: context.clone(),
                                state,
                            })
                            .await;
                        result = Err(error);
                    }
                }
            }
        }
        let waited = (!wait_for_app.is_zero()).then(|| WaitForAppReport {
            attempts,
            waited_ms: started.elapsed().as_millis() as u64,
            limit_ms: wait_for_app.as_millis() as u64,
            window_ready,
        });
        if let Ok(outcome) = &result {
            session.bundle.set_target(TargetRecord {
                adapter: params.adapter.name.clone(),
                identity: Some(outcome.target.identity.clone()),
                version: outcome.target.version.clone(),
            });
        }
        let profile_record = result
            .as_ref()
            .ok()
            .and_then(|o| o.profile.as_ref())
            .map(|p| json!(p));
        request["identity_pattern"] = json!(adapter.identity_pattern(&params.target));
        if let Some(waited) = &waited {
            request["wait_for_app"] = json!(waited);
        }
        if let Some(checks) = &params.checks {
            request["checks"] = json!(checks);
        }
        let _ = session.collect_diagnostics();
        let adapter_ms = started.elapsed().as_millis() as u64;
        let preflight_started = Instant::now();
        let preflight = if let Ok(outcome) = &result {
            session.apply_state(outcome.state.clone());
            if let Some(capabilities) = outcome
                .profile
                .as_ref()
                .and_then(|p| p.capabilities.clone())
            {
                session.capabilities = capabilities;
            }
            session
                .preflight(params.checks.as_ref(), &outcome.target.identity)
                .await
        } else {
            json!({"status": "unverified", "reason": "prepare_failed", "checked_at": now()})
        };
        let preflight_ms = preflight_started.elapsed().as_millis() as u64;
        let timing_ms = json!({
            "total": started.elapsed().as_millis() as u64,
            "adapter": adapter_ms,
            "preflight": preflight_ms,
        });
        let result = result.map_err(|error| attach_error_timing(error, &timing_ms));
        session.record(
            "prepare",
            request,
            ts_start,
            &result,
            StepFields {
                detail: Some(json!({"preflight": preflight, "timing_ms": timing_ms})),
                target_profile: profile_record,
                producer: self
                    .version
                    .as_ref()
                    .map(|version| json!({"version": version})),
                ..StepFields::default()
            },
        );
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                // The adapter's details stay where they are, as for every
                // other operation; the closed session's evidence is added.
                let summary = session.bundle.finalize().ok();
                let mut details = match error.details.clone() {
                    Value::Object(map) => map,
                    Value::Null => serde_json::Map::new(),
                    other => {
                        let mut map = serde_json::Map::new();
                        map.insert("adapter_details".into(), other);
                        map
                    }
                };
                if let Some(waited) = waited {
                    details.insert("wait_for_app".into(), json!(waited));
                }
                details.insert("session".into(), json!(id));
                details.insert("evidence_dir".into(), json!(session.evidence_dir()));
                details.insert("summary".into(), json!(summary));
                details.insert("preflight".into(), preflight);
                return Err(error.with_details(Value::Object(details)));
            }
        };
        session.profile = outcome.profile;
        if let Some(link) = &link
            && let Err(error) = self.record_link(link, &id, &session.evidence_dir()).await
        {
            // The linked session ended meanwhile: its process id may already
            // name another program, so this session is given back.
            let ts_start = now();
            let cleaned = session
                .adapter
                .cleanup(CleanupRequest {
                    session: session.context.clone(),
                    state: session.state.clone(),
                })
                .await;
            session.record(
                "cleanup",
                json!({"session": id, "reason": "link_lost"}),
                ts_start,
                &cleaned,
                StepFields::default(),
            );
            let summary = session.bundle.finalize().ok();
            session.close();
            return Err(error.with_details(json!({
                "reason": "link_lost",
                "link_session": link,
                "session": id,
                "evidence_dir": session.evidence_dir(),
                "summary": summary,
            })));
        }
        if let Some(ledger) = &self.owned
            && let Err(error) = ledger.add(
                id.as_str(),
                &params.adapter.name,
                &params.adapter.kind,
                &outcome.owned,
            )
        {
            tracing::warn!(%error, session = %id, "cannot record the processes this session started");
        }
        if let (Some(ledger), Some(pid)) = (&self.owned, session.adapter.attached_process().await)
            && let Err(error) = ledger.add_attached(id.as_str(), &params.adapter.kind, pid)
        {
            tracing::warn!(%error, session = %id, "cannot record the process this session attached to");
        }
        let reply = PrepareReply {
            preflight: Some(preflight),
            session: id.clone(),
            adapter: AdapterInfo {
                capabilities: session.capabilities.clone(),
                ..session.info.clone()
            },
            target: outcome.target,
            evidence_dir: session.evidence_dir(),
            target_profile: session.profile.clone(),
            wait_for_app: waited,
            prepare_defaults: None,
            sandbox: None,
            warnings: session.take_warnings(),
            timing_ms: Some(timing_ms),
        };
        self.open
            .lock()
            .expect("session table lock")
            .insert(id, Arc::new(AsyncMutex::new(session)));
        Ok(reply)
    }
}

impl Session {
    async fn preflight(
        &mut self,
        checks: Option<&qracer_core::protocol::PrepareChecks>,
        identity: &str,
    ) -> Value {
        let mut report = json!({
            "checked_at": now(),
            "environment": {"os": std::env::consts::OS, "arch": std::env::consts::ARCH, "status": "unverified", "reason": "application_dependencies_not_checked"},
            "capabilities": {"status": "declared", "snapshot": self.capabilities.snapshot, "screenshot": self.capabilities.screenshot, "actions": self.capabilities.actions},
            "target": {"status": "identified", "identity": identity, "match": "unverified"},
            "observation": {"status": "unverified", "reason": "not_requested"},
            "pixels": {"status": "unverified", "reason": "not_captured"},
            "application_connection": {"status": "unverified", "reason": "protocol_authentication_and_business_state_not_checked"},
            "connections": [], "http": [], "files": [], "status": "unverified",
            "checks_requested": checks.is_some(),
        });
        let Some(checks) = checks else {
            return report;
        };
        let mut statuses = Vec::new();
        if let Some(expected) = &checks.target_identity {
            let matched = expected == identity;
            report["target"]["match"] = json!(if matched { "passed" } else { "failed" });
            statuses.push(if matched { "passed" } else { "failed" });
        }
        for address in &checks.connections {
            let started = Instant::now();
            let status = match tokio::time::timeout(
                Duration::from_millis(500),
                tokio::net::TcpStream::connect(address),
            )
            .await
            {
                Ok(Ok(stream)) => {
                    drop(stream);
                    "passed"
                }
                Ok(Err(_)) => "failed",
                Err(_) => "unverified",
            };
            report["connections"].as_array_mut().unwrap().push(json!({"address": address, "status": status, "basis": "tcp_connect_only", "elapsed_ms": started.elapsed().as_millis(), "checked_at": now()}));
            statuses.push(status);
        }
        for check in &checks.http {
            let started = Instant::now();
            let (status, code, error) =
                match crate::sandboxes::service::http_status(&check.url, Duration::from_secs(2))
                    .await
                {
                    Ok(code)
                        if crate::sandboxes::service::status_matches(
                            code,
                            &check.expect_status,
                        ) =>
                    {
                        ("passed", Some(code), None)
                    }
                    Ok(code) => ("failed", Some(code), None),
                    Err(error) => ("failed", None, Some(error)),
                };
            report["http"].as_array_mut().unwrap().push(json!({"url": check.url, "status": status, "http_status": code, "expect_status": check.expect_status, "error": error, "basis": "http_get_status_only", "elapsed_ms": started.elapsed().as_millis(), "checked_at": now()}));
            statuses.push(status);
        }
        for path in &checks.files {
            let metadata = std::fs::metadata(path);
            let exists = metadata
                .as_ref()
                .map(|_| true)
                .unwrap_or_else(|e| e.kind() != std::io::ErrorKind::NotFound);
            let readable =
                metadata.as_ref().is_ok_and(|m| m.is_file()) && std::fs::File::open(path).is_ok();
            let status = if readable {
                "passed"
            } else if !exists || metadata.as_ref().is_ok_and(|m| !m.is_file()) {
                "failed"
            } else {
                "unverified"
            };
            report["files"].as_array_mut().unwrap().push(json!({"path": path, "exists": if metadata.is_ok() || !exists { Some(exists) } else { None }, "readable": readable, "status": status, "contents": "unverified", "checked_at": now()}));
            statuses.push(status);
        }
        if checks.observation || checks.expect.is_some() {
            let (generation, observed) = self.observe(None, None, None, false).await;
            let status = match observed {
                Ok(observed) => {
                    let uncertain = !observed.usable
                        || checks
                            .expect
                            .as_ref()
                            .is_some_and(|expectation| !observed.condition_readable(expectation));
                    let mut condition = checks
                        .expect
                        .as_ref()
                        .map(|expect| expect.diagnose(&observed.root));
                    if uncertain && let Some(condition) = condition.as_mut() {
                        condition.reason = "observation_uncertain".into();
                    }
                    let status = if uncertain {
                        "unverified"
                    } else if checks
                        .expect
                        .as_ref()
                        .is_some_and(|expect| !expect.evaluate(&observed.root).met)
                    {
                        "failed"
                    } else {
                        "passed"
                    };
                    report["observation"] = json!({"status": status, "generation": generation, "content_nodes": observed.root.region_counts().content_nodes, "truncated": observed.truncated, "condition_diagnostics": condition, "checked_at": now(), "basis": "accessibility_tree", "freshness": "unverified"});
                    status
                }
                Err(error) => {
                    report["observation"] = json!({"status": "unverified", "error_code": error.code, "reason": error.details["reason"], "checked_at": now()});
                    "unverified"
                }
            };
            statuses.push(status);
        }
        report["status"] = json!(if statuses.contains(&"failed") {
            "failed"
        } else if statuses.is_empty() || statuses.contains(&"unverified") {
            "unverified"
        } else {
            "passed"
        });
        report["completed_at"] = json!(now());
        report
    }
}

/// The open session whose process a new session drives, as both bundles
/// record it.
#[derive(Debug, Clone, serde::Serialize)]
pub(super) struct Link {
    session: SessionId,
    pid: u32,
    evidence_dir: String,
}

impl SessionTable {
    /// Puts the process of `linked` into the target of `params`. Only one
    /// session is locked at a time, so two prepares that link to each other
    /// cannot wait on each other.
    async fn link_target(&self, linked: &SessionId, params: &mut PrepareParams) -> Result<Link> {
        if params.adapter.kind == "web" {
            return Err(Error::invalid_args(
                "--link-session drives the native windows of another session's process; use a native adapter such as macos",
            )
            .with_details(json!({"reason": "link_needs_native_adapter"})));
        }
        params.target = linked_target(&params.target)?;
        let handle = self.get(linked)?;
        let session = handle.lock().await;
        ensure_open(&session, linked)?;
        let pid = session.adapter.native_process().await?;
        params.target["pid"] = json!(pid);
        Ok(Link {
            session: linked.clone(),
            pid,
            evidence_dir: session.evidence_dir(),
        })
    }

    /// Checks that the linked session still runs the same process and
    /// writes the new session into its bundle.
    async fn record_link(&self, link: &Link, id: &SessionId, evidence_dir: &str) -> Result<()> {
        let handle = self.get(&link.session)?;
        let mut session = handle.lock().await;
        ensure_open(&session, &link.session)?;
        let ts_start = now();
        let result = session.adapter.native_process().await.and_then(|pid| {
            if pid == link.pid {
                Ok(())
            } else {
                Err(Error::adapter_failed(format!(
                    "session {} now runs process {pid}, not {}",
                    link.session, link.pid
                )))
            }
        });
        session.record(
            "link",
            json!({"linked_by": id}),
            ts_start,
            &result,
            StepFields {
                detail: Some(json!({"session": id, "pid": link.pid, "evidence_dir": evidence_dir})),
                ..StepFields::default()
            },
        );
        result
    }
}

/// The target of a linked session: options such as `window` stay, but it
/// names no app of its own and never launches one.
fn linked_target(target: &Value) -> Result<Value> {
    let target = match target {
        Value::Null => serde_json::Map::new(),
        Value::Object(map) => map.clone(),
        _ => {
            return Err(Error::invalid_args(
                "with --link-session, --target may only add options as a JSON object, such as {\"window\": 1}",
            )
            .with_details(json!({"reason": "link_target_conflict"})));
        }
    };
    for key in ["pid", "bundle_id", "app", "launch"] {
        if target.contains_key(key) {
            return Err(Error::invalid_args(format!(
                "with --link-session the process comes from the linked session; remove {key:?} from --target"
            ))
            .with_details(json!({"reason": "link_target_conflict", "field": key})));
        }
    }
    Ok(Value::Object(target))
}

#[cfg(test)]
mod link_tests {
    use super::*;

    /// Harm if it fails: a linked session launches or attaches to an app
    /// other than the process of the session it names.
    #[test]
    fn a_linked_target_keeps_options_but_names_no_app_of_its_own() {
        assert_eq!(linked_target(&Value::Null).unwrap(), json!({}));
        assert_eq!(
            linked_target(&json!({"window": 2})).unwrap(),
            json!({"window": 2})
        );
        for target in [
            json!({"pid": 1}),
            json!({"bundle_id": "com.example"}),
            json!({"app": "/Applications/X.app"}),
            json!({"launch": true}),
            json!("bundle_id=com.example"),
        ] {
            let error = linked_target(&target).unwrap_err();
            assert_eq!(error.details["reason"], "link_target_conflict", "{target}");
        }
    }
}

#[cfg(test)]
mod finish_prepare_tests {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use async_trait::async_trait;
    use qracer_core::adapter::{
        ActOutcome, ActRequest, Adapter, AdapterInfo, Bounds, Capabilities, CleanupOutcome,
        CleanupRequest, InputMode, Node, PrepareOutcome, PrepareRequest, Shot, ShotRequest,
        Snapshot, SnapshotRequest, Support, TargetIdentity, TargetProfile, WindowRequest,
    };
    use qracer_core::protocol::ADAPTER_PROTOCOL_VERSION;

    use super::*;
    use crate::registry::AdapterRegistry;

    struct LateToolkitAdapter {
        window_polls: AtomicU32,
        window_ready: AtomicBool,
        fail_finish: bool,
        cleaned_up: AtomicBool,
    }

    #[async_trait]
    impl Adapter for LateToolkitAdapter {
        fn describe(&self) -> AdapterInfo {
            AdapterInfo {
                prepare_options: Default::default(),
                name: "late-toolkit".into(),
                version: "0.0.0".into(),
                protocol: ADAPTER_PROTOCOL_VERSION,
                capabilities: Capabilities {
                    snapshot: Support::Supported,
                    screenshot: Support::Supported,
                    actions: Default::default(),
                    permission_details: Default::default(),
                    unsupported_details: Default::default(),
                    partial_details: Default::default(),
                    default_input: InputMode::Human,
                    batch: Support::Unsupported,
                },
            }
        }

        async fn prepare(&self, _req: PrepareRequest) -> Result<PrepareOutcome> {
            Ok(PrepareOutcome {
                target: TargetIdentity {
                    identity: "pid:4242".into(),
                    version: None,
                },
                state: json!({"pid": 4242, "toolkit": "appkit"}),
                owned: Vec::new(),
                profile: Some(TargetProfile {
                    toolkit: "appkit".into(),
                    evidence: vec!["no app bundle".into()],
                    capabilities: None,
                    traits: json!({"synthetic_activation": false}),
                }),
            })
        }

        async fn window(&self, _req: WindowRequest) -> Result<Option<Bounds>> {
            let poll = self.window_polls.fetch_add(1, Ordering::SeqCst);
            if poll == 0 {
                return Err(Error::adapter_failed("app has no window yet")
                    .with_details(json!({"reason": "no_window"})));
            }
            self.window_ready.store(true, Ordering::SeqCst);
            Ok(Some(Bounds {
                x: 10.0,
                y: 20.0,
                w: 800.0,
                h: 600.0,
            }))
        }

        async fn finish_prepare(&self, _req: WindowRequest) -> Result<Option<PrepareOutcome>> {
            assert!(
                self.window_ready.load(Ordering::SeqCst),
                "finish_prepare called before window was ready"
            );
            if self.fail_finish {
                return Err(Error::adapter_failed("window minimized during ladder")
                    .with_details(json!({"reason": "window_minimized"})));
            }
            Ok(Some(PrepareOutcome {
                target: TargetIdentity {
                    identity: "com.example.flutter".into(),
                    version: Some("1.0".into()),
                },
                state: json!({"pid": 4242, "toolkit": "flutter"}),
                owned: Vec::new(),
                profile: Some(TargetProfile {
                    toolkit: "flutter".into(),
                    evidence: vec!["Contents/Frameworks/FlutterMacOS.framework".into()],
                    capabilities: None,
                    traits: json!({
                        "synthetic_activation": true,
                        "accessibility_ladder_result": {"content_opened": true}
                    }),
                }),
            }))
        }

        async fn snapshot(&self, _req: SnapshotRequest) -> Result<Snapshot> {
            Ok(Snapshot {
                root: Node {
                    element: 1,
                    role: "application".into(),
                    ..Node::default()
                },
                truncated: false,
                state: None,
            })
        }

        async fn act(&self, _req: ActRequest) -> Result<ActOutcome> {
            unreachable!()
        }

        async fn screenshot(&self, _req: ShotRequest) -> Result<Shot> {
            unreachable!()
        }

        async fn cleanup(&self, _req: CleanupRequest) -> Result<CleanupOutcome> {
            self.cleaned_up.store(true, Ordering::SeqCst);
            Ok(CleanupOutcome::default())
        }
    }

    fn prepare_params(adapter: &str, wait_for_app_ms: Option<u64>) -> PrepareParams {
        PrepareParams {
            adapter: qracer_core::protocol::AdapterSpec {
                name: adapter.into(),
                kind: adapter.into(),
                config: Value::Null,
            },
            target: json!({"pid": 4242}),
            feature_id: None,
            scene_id: None,
            evidence_dir: None,
            wait_for_app_ms,
            checks: None,
            defaults: None,
            feature_map: None,
            link_session: None,
            sandbox: None,
            sandbox_up: None,
        }
    }

    /// Harm if it fails: a managed app whose toolkit was initially misdetected as
    /// `appkit` before its window appeared keeps `toolkit: "appkit"` forever,
    /// losing Flutter AX ladder and steady background activation.
    #[tokio::test]
    async fn prepare_finalizes_toolkit_profile_after_window_ready() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = Arc::new(LateToolkitAdapter {
            window_polls: AtomicU32::new(0),
            window_ready: AtomicBool::new(false),
            fail_finish: false,
            cleaned_up: AtomicBool::new(false),
        });
        let mut registry = AdapterRegistry::new();
        registry.register_shared("late-toolkit", adapter.clone());
        let table = SessionTable::new(registry, dir.path().to_path_buf());

        let reply = table
            .prepare(prepare_params("late-toolkit", Some(3_000)))
            .await
            .unwrap();
        let profile = reply.target_profile.as_ref().unwrap();
        assert_eq!(profile.toolkit, "flutter");
        assert_eq!(profile.traits["synthetic_activation"], true);
        assert_eq!(
            profile.traits["accessibility_ladder_result"]["content_opened"],
            true
        );
        assert_eq!(reply.target.identity, "com.example.flutter");
        let steps = std::fs::read_to_string(PathBuf::from(&reply.evidence_dir).join("steps.jsonl"))
            .unwrap();
        assert!(steps.contains("\"toolkit\":\"flutter\""), "{steps}");

        let failing = Arc::new(LateToolkitAdapter {
            window_polls: AtomicU32::new(0),
            window_ready: AtomicBool::new(false),
            fail_finish: true,
            cleaned_up: AtomicBool::new(false),
        });
        let mut registry = AdapterRegistry::new();
        registry.register_shared("late-toolkit-fail", failing.clone());
        let table = SessionTable::new(registry, dir.path().to_path_buf());
        let error = table
            .prepare(prepare_params("late-toolkit-fail", Some(3_000)))
            .await
            .unwrap_err();
        assert_eq!(error.details["reason"], "window_minimized");
        assert!(
            failing.cleaned_up.load(Ordering::SeqCst),
            "adapter resources must be cleaned up when finish_prepare fails"
        );
    }
}
