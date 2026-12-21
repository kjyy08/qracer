pub mod config;
#[cfg(unix)]
mod input;
#[cfg(unix)]
mod qmp;

pub const KIND: &str = "vm";

#[cfg(unix)]
pub use local::VmAdapter;

#[cfg(unix)]
mod local {
    use std::collections::{BTreeMap, HashSet};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    use async_trait::async_trait;
    use qracer_core::adapter::*;
    use qracer_core::protocol::ADAPTER_PROTOCOL_VERSION;
    use qracer_core::{Error, ErrorCode, Result};
    use serde_json::{Value, json};

    use crate::config::VmConfig;
    use crate::input::Plan;
    use crate::qmp::{Qmp, failure, timed_out};

    static ACTIVE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

    struct Reservation(String);

    impl Reservation {
        fn acquire(uuid: &str) -> Result<Self> {
            if !ACTIVE
                .get_or_init(Mutex::default)
                .lock()
                .unwrap()
                .insert(uuid.to_owned())
            {
                return Err(failure(
                    "vm_in_use",
                    "another session in this daemon already controls this VM",
                ));
            }
            Ok(Self(uuid.to_owned()))
        }
    }

    impl Drop for Reservation {
        fn drop(&mut self) {
            ACTIVE.get().unwrap().lock().unwrap().remove(&self.0);
        }
    }

    struct Live {
        qmp: Qmp,
        session: SessionContext,
        bounds: Bounds,
        pointer: Option<WindowPoint>,
        generation: u64,
        unusable: bool,
        _reservation: Reservation,
    }

    impl Live {
        fn session(&self, session: &SessionContext) -> Result<()> {
            if self.session.id != session.id || self.unusable {
                return Err(failure(
                    "vm_session_unusable",
                    "VM session does not match or failed; cleanup and prepare again",
                ));
            }
            Ok(())
        }

        async fn capture(&mut self) -> Result<Vec<u8>> {
            let (bytes, w, h) = self.qmp.capture().await?;
            let bounds = Bounds {
                x: 0.0,
                y: 0.0,
                w: f64::from(w),
                h: f64::from(h),
            };
            if self.bounds != bounds {
                self.pointer = None;
            }
            self.bounds = bounds;
            Ok(bytes)
        }

        async fn execute(
            &mut self,
            req: &ActRequest,
            cancel: Arc<AtomicBool>,
        ) -> Result<ActOutcome> {
            if matches!(req.target, ActTarget::Element { .. }) && req.generation != self.generation
            {
                return Err(Error::new(
                    ErrorCode::StaleRef,
                    "VM desktop ref is from another snapshot generation",
                ));
            }
            let plan = Plan::new(req, self.bounds, self.pointer)?;
            let limit = plan.timeout();
            let mut dispatched = false;
            let operation = async {
                for step in &plan.steps {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(failure("vm_action_cancelled", "caller cancelled VM input"));
                    }
                    dispatched = true;
                    self.qmp
                        .call("input-send-event", json!({"events":step.events}))
                        .await?;
                    tokio::time::sleep(Duration::from_millis(step.delay_ms)).await;
                }
                Ok(())
            };
            let result = match tokio::time::timeout(limit, operation).await {
                Ok(result) => result,
                Err(_) => {
                    self.qmp.invalidate();
                    let mut error = timed_out(
                        "vm_action_timeout",
                        "VM input exceeded its planned pacing plus response budget",
                    );
                    error.details["limit_ms"] = json!(limit.as_millis());
                    Err(error)
                }
            };
            let released = self.qmp.release(plan.releases).await;
            if let Err(mut error) = result {
                self.unusable = true;
                error.details["action_dispatched"] = json!(dispatched);
                error.details["release_confirmed"] = json!(released);
                error.details["guest_input_may_be_held"] = json!(!released);
                error.details["input_scope"] = json!("vm_guest");
                return Err(error);
            }
            if !released {
                self.unusable = true;
                return Err(failure("vm_release_unconfirmed", "VM input returned but key/button release could not be confirmed")
                    .with_details(json!({"reason":"vm_release_unconfirmed", "action_dispatched":dispatched, "release_confirmed":false, "guest_input_may_be_held":true, "input_scope":"vm_guest"})));
            }
            if let ActTarget::Point { point } = req.target {
                self.pointer = Some(req.to.unwrap_or(WindowPoint {
                    x: point.x,
                    y: point.y,
                }));
            }
            Ok(ActOutcome {
                input_class: InputClass::TargetedInput,
                foreground_switched: false,
                focus_change_observed: None,
                detail: json!({"method":"QMP input-send-event", "input_scope":"vm_guest", "host_input_api":false,
                    "guest_foreground_may_change":true, "guest_effect_observed":false, "release_confirmed":true,
                    "batches":plan.steps.len()}),
                state: None,
                verification: Some(Verification::unknown()),
                input_path: Some(InputMode::Human),
                fallback_reason: None,
            })
        }
    }

    struct CancelOnDrop(Arc<AtomicBool>);

    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    pub struct VmAdapter {
        name: String,
        config: VmConfig,
        live: Arc<tokio::sync::Mutex<Option<Live>>>,
        closing: AtomicBool,
    }

    impl VmAdapter {
        pub fn new(name: &str, config: Value) -> Result<Self> {
            Ok(Self {
                name: name.to_owned(),
                config: VmConfig::parse(config)?,
                live: Arc::new(tokio::sync::Mutex::new(None)),
                closing: AtomicBool::new(false),
            })
        }

        fn open(&self) -> Result<()> {
            if self.closing.load(Ordering::SeqCst) {
                return Err(Error::new(
                    ErrorCode::SessionNotFound,
                    "VM adapter was cleaned up",
                ));
            }
            Ok(())
        }
    }

    fn no_target() -> Error {
        Error::new(
            ErrorCode::SessionNotFound,
            "VM adapter has not prepared a guest",
        )
    }

    #[async_trait]
    impl Adapter for VmAdapter {
        fn describe(&self) -> AdapterInfo {
            let actions = [
                ActionOp::Hover,
                ActionOp::Click,
                ActionOp::DoubleClick,
                ActionOp::RightClick,
                ActionOp::Drag,
                ActionOp::Scroll,
                ActionOp::Key,
                ActionOp::TypeText,
            ]
            .into_iter()
            .map(|op| {
                (
                    op,
                    ActionCapability {
                        support: Support::Supported,
                        input_class: InputClass::TargetedInput,
                        needs_foreground: false,
                        point: op.takes_point(),
                        human: Some(InputClass::TargetedInput),
                    },
                )
            })
            .collect();
            let partial_details = BTreeMap::from([("snapshot".to_owned(), PermissionDetail {
                message:"QMP exposes the guest desktop root only; no accessibility tree, window names or application state".to_owned(),
                details:json!({"reason":"vm_pixels_only"}),
            })]);
            AdapterInfo {
                name: self.name.clone(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                protocol: ADAPTER_PROTOCOL_VERSION,
                prepare_options: Default::default(),
                capabilities: Capabilities {
                    snapshot: Support::Partial,
                    screenshot: Support::Supported,
                    actions,
                    permission_details: Default::default(),
                    unsupported_details: Default::default(),
                    partial_details,
                    default_input: InputMode::Human,
                    batch: Support::Unsupported,
                },
            }
        }

        async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome> {
            self.open()?;
            self.config.check_target(&req.target)?;
            let mut slot = self.live.lock().await;
            if slot.is_some() {
                return Err(failure(
                    "vm_already_prepared",
                    "VM adapter is already prepared",
                ));
            }
            let reservation = Reservation::acquire(&self.config.uuid)?;
            let qmp = Qmp::connect(&self.config).await?;
            let mut live = Live {
                qmp,
                session: req.session,
                bounds: Bounds::default(),
                pointer: None,
                generation: 0,
                unusable: false,
                _reservation: reservation,
            };
            live.capture().await?;
            self.open()?;
            *slot = Some(live);
            Ok(PrepareOutcome {
                target: TargetIdentity {
                    identity: format!("vm={}", self.config.uuid),
                    version: None,
                },
                state: json!({"vm_uuid":self.config.uuid, "input_scope":"vm_guest"}),
                owned: Vec::new(),
                profile: Some(TargetProfile {
                    toolkit: "vm".to_owned(),
                    evidence: vec!["QMP query-uuid".to_owned()],
                    capabilities: None,
                    traits: json!({"transport":"local_unix_qmp", "guest_os":self.config.guest_os.as_str(),
                        "guest_os_source":"user_config", "keyboard_layout":"us", "observation":"pixels_only"}),
                }),
            })
        }

        async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot> {
            self.open()?;
            let mut slot = self.live.lock().await;
            let live = slot.as_mut().ok_or_else(no_target)?;
            live.session(&req.session)?;
            live.qmp.check(&self.config).await?;
            live.generation = req.generation;
            Ok(Snapshot {
                root: Node {
                    element: 1,
                    role: "desktop".to_owned(),
                    name: Some("VM guest desktop (pixels only)".to_owned()),
                    bounds: Some(live.bounds),
                    actions: vec!["key".to_owned(), "type-text".to_owned()],
                    platform: Some(json!({"vm_uuid":self.config.uuid, "accessibility_tree":false})),
                    ..Node::default()
                },
                truncated: false,
                state: None,
            })
        }

        async fn act(&self, req: ActRequest) -> Result<ActOutcome> {
            self.open()?;
            let slot = self.live.clone();
            let config = self.config.clone();
            let cancelled = Arc::new(AtomicBool::new(false));
            let _cancel = CancelOnDrop(cancelled.clone());
            tokio::spawn(async move {
                let mut slot = slot.lock().await;
                let live = slot.as_mut().ok_or_else(no_target)?;
                live.session(&req.session)?;
                live.qmp.check(&config).await?;
                live.capture().await?;
                live.execute(&req, cancelled).await
            })
            .await
            .map_err(|e| failure("vm_task_failed", format!("VM input task failed: {e}")))?
        }

        async fn screenshot(&self, req: ShotRequest) -> Result<Shot> {
            self.open()?;
            if req.element.is_some() {
                return Err(Error::new(
                    ErrorCode::Unsupported,
                    "VM screenshots cannot crop accessibility elements",
                ));
            }
            let mut slot = self.live.lock().await;
            let live = slot.as_mut().ok_or_else(no_target)?;
            live.session(&req.session)?;
            live.qmp.check(&self.config).await?;
            let bytes = live.capture().await?;
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&req.dest)
                .map_err(|e| {
                    failure("vm_capture", format!("cannot create guest screenshot: {e}"))
                })?;
            file.write_all(&bytes).map_err(|e| {
                failure("vm_capture", format!("cannot write guest screenshot: {e}"))
            })?;
            Ok(Shot {
                path: req.dest,
                scale: Some(1.0),
                window: Some(live.bounds),
                window_id: None,
                region: None,
                annotated: None,
                capture: Some(CaptureInfo {
                    target_id: Some(self.config.uuid.clone()),
                    process_id: None,
                    source: "vm-qmp".to_owned(),
                    system_recording_indicator: false,
                    coordinate_space: "vm_guest_pixels".to_owned(),
                    notice: Some("QEMU guest framebuffer; host desktop is not captured".to_owned()),
                }),
            })
        }

        async fn window(&self, req: WindowRequest) -> Result<Option<Bounds>> {
            self.open()?;
            let mut slot = self.live.lock().await;
            let live = slot.as_mut().ok_or_else(no_target)?;
            live.session(&req.session)?;
            live.qmp.check(&self.config).await?;
            live.capture().await?;
            Ok(Some(live.bounds))
        }

        async fn cleanup(&self, _req: CleanupRequest) -> Result<CleanupOutcome> {
            self.closing.store(true, Ordering::SeqCst);
            let live = self.live.lock().await.take();
            drop(live);
            Ok(CleanupOutcome {
                released: vec!["VM QMP connection".to_owned()],
                restored: Vec::new(),
            })
        }
    }
}
