#![cfg(unix)]

#[path = "../crates/qracer/tests/common/mod.rs"]
mod common;
#[path = "../crates/qracer-adapter-vm/tests/qmp.rs"]
mod qmp;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use qracer_adapter_vm::VmAdapter;
use qracer_core::ErrorCode;
use qracer_core::adapter::*;
use qracer_core::session::SessionId;
use serde_json::{Value, json};

fn context() -> SessionContext {
    SessionContext {
        id: SessionId::generate(),
        feature_id: None,
        scene_id: None,
    }
}

async fn prepared(fixture: &qmp::Fixture) -> (Arc<VmAdapter>, SessionContext) {
    let adapter = Arc::new(VmAdapter::new("guest", fixture.config()).unwrap());
    let session = context();
    adapter
        .prepare(PrepareRequest {
            session: session.clone(),
            target: json!(format!("vm={}", fixture.uuid)),
        })
        .await
        .unwrap();
    adapter
        .snapshot(SnapshotRequest {
            session: session.clone(),
            state: Value::Null,
            generation: 1,
            max_nodes: None,
            depth: None,
            scope: None,
        })
        .await
        .unwrap();
    (adapter, session)
}

fn action(session: &SessionContext, op: ActionOp) -> ActRequest {
    ActRequest {
        session: session.clone(),
        state: Value::Null,
        generation: 1,
        target: ActTarget::Element { element: 1 },
        op,
        value: Some("Ctrl+Shift+Left".to_owned()),
        focus_policy: FocusPolicy::Strict,
        to: None,
        scroll: None,
        input: InputMode::Human,
        fallback: false,
        observe_effect: true,
    }
}

fn point_action(session: &SessionContext, op: ActionOp) -> ActRequest {
    ActRequest {
        target: ActTarget::Point {
            point: ShotPointTarget {
                x: 10.0,
                y: 20.0,
                window: Bounds {
                    x: 0.0,
                    y: 0.0,
                    w: 100.0,
                    h: 80.0,
                },
                window_id: None,
            },
        },
        value: None,
        ..action(session, op)
    }
}

async fn cleanup(adapter: &VmAdapter, session: &SessionContext) {
    adapter
        .cleanup(CleanupRequest {
            session: session.clone(),
            state: Value::Null,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn rejects_wrong_target_identity_paused_vm_and_missing_absolute_pointer_without_input() {
    for (fault, reason) in [
        (qmp::WRONG_UUID, "vm_identity_mismatch"),
        (qmp::PAUSED, "vm_not_running"),
        (qmp::NO_ABSOLUTE, "vm_absolute_pointer_required"),
        (qmp::BAD_ID, "vm_protocol"),
        (qmp::LARGE_FRAME, "vm_protocol"),
        (qmp::GREETING_TIMEOUT, "vm_greeting_timeout"),
    ] {
        let fixture = qmp::Fixture::new(fault);
        let adapter = VmAdapter::new("guest", fixture.config()).unwrap();
        let session = context();
        let error = adapter
            .prepare(PrepareRequest {
                session,
                target: json!(format!("vm={}", fixture.uuid)),
            })
            .await
            .unwrap_err();
        assert_eq!(error.details["reason"], reason, "{error:?}");
        if fault == qmp::GREETING_TIMEOUT {
            assert_eq!(error.code, ErrorCode::Timeout);
        }
        assert_eq!(fixture.input_count(), 0);
    }
    let fixture = qmp::Fixture::new(qmp::NORMAL);
    let adapter = VmAdapter::new("guest", fixture.config()).unwrap();
    let error = adapter
        .prepare(PrepareRequest {
            session: context(),
            target: json!("vm=unknown"),
        })
        .await
        .unwrap_err();
    assert_eq!(error.details["reason"], "vm_target_mismatch");
    assert!(fixture.seen.lock().unwrap().commands.is_empty());
}

#[tokio::test]
async fn guest_hid_moves_hovers_drags_across_desktop_and_releases_modifiers() {
    let fixture = qmp::Fixture::new(qmp::NORMAL);
    let (adapter, session) = prepared(&fixture).await;
    let cap = adapter.describe().capabilities;
    assert_eq!(cap.default_input, InputMode::Human);
    assert_eq!(cap.snapshot, Support::Partial);
    assert!(!cap.actions.contains_key(&ActionOp::Raise));
    let hover = adapter
        .act(point_action(&session, ActionOp::Hover))
        .await
        .unwrap();
    assert_eq!(hover.verification.unwrap().verdict, Verdict::Unknown);
    assert_eq!(hover.detail["input_scope"], "vm_guest");
    assert!(!hover.foreground_switched);
    assert!(fixture.seen.lock().unwrap().held.is_empty());
    let mut drag = point_action(&session, ActionOp::Drag);
    drag.to = Some(WindowPoint { x: 90.0, y: 60.0 });
    adapter.act(drag).await.unwrap();
    {
        let seen = fixture.seen.lock().unwrap();
        assert!(seen.drag_positions.len() >= 16);
        assert_eq!(
            seen.pointer,
            (
                (90.0_f64 * 32767.0 / 99.0).round() as u64,
                (60.0_f64 * 32767.0 / 79.0).round() as u64
            )
        );
        assert!(seen.held.is_empty());
    }
    adapter.act(action(&session, ActionOp::Key)).await.unwrap();
    let mut switch = action(&session, ActionOp::Key);
    switch.value = Some("Alt+Tab".to_owned());
    adapter.act(switch).await.unwrap();
    for op in [ActionOp::Click, ActionOp::DoubleClick, ActionOp::RightClick] {
        adapter.act(point_action(&session, op)).await.unwrap();
    }
    let mut scroll = point_action(&session, ActionOp::Scroll);
    scroll.scroll = Some(ScrollBy::Delta {
        dx: 120.0,
        dy: -240.0,
    });
    adapter.act(scroll).await.unwrap();
    let mut text = action(&session, ActionOp::TypeText);
    text.value = Some("Ab!?\n".to_owned());
    adapter.act(text).await.unwrap();
    assert!(fixture.seen.lock().unwrap().held.is_empty());
    cleanup(&adapter, &session).await;
    assert!(adapter.act(action(&session, ActionOp::Key)).await.is_err());
}

#[tokio::test]
async fn rejects_bad_points_unicode_semantic_input_and_changed_vm_before_dispatch() {
    let fixture = qmp::Fixture::new(qmp::NORMAL);
    let (adapter, session) = prepared(&fixture).await;
    let mut cases = Vec::new();
    let mut resized = point_action(&session, ActionOp::Click);
    if let ActTarget::Point { ref mut point } = resized.target {
        point.window.w = 99.0;
    }
    let error = adapter.act(resized).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRef);
    assert_eq!(error.details["reason"], "window_moved");
    let mut bad = point_action(&session, ActionOp::Click);
    bad.target = ActTarget::Point {
        point: ShotPointTarget {
            x: 100.0,
            y: 0.0,
            window: Bounds {
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 80.0,
            },
            window_id: None,
        },
    };
    cases.push(bad);
    let mut bad = point_action(&session, ActionOp::Drag);
    bad.to = Some(WindowPoint { x: -1.0, y: 10.0 });
    cases.push(bad);
    let mut bad = action(&session, ActionOp::TypeText);
    bad.value = Some("ok한".to_owned());
    cases.push(bad);
    let mut bad = action(&session, ActionOp::Key);
    bad.input = InputMode::Semantic;
    cases.push(bad);
    let mut bad = action(&session, ActionOp::Key);
    bad.generation = 9;
    cases.push(bad);
    for request in cases {
        assert!(adapter.act(request).await.is_err());
    }
    assert_eq!(fixture.input_count(), 0);
    fixture.fault.store(qmp::WRONG_UUID, Ordering::SeqCst);
    let error = adapter
        .act(action(&session, ActionOp::Key))
        .await
        .unwrap_err();
    assert_eq!(error.details["reason"], "vm_identity_mismatch");
    assert_eq!(fixture.input_count(), 0);
    cleanup(&adapter, &session).await;
}

#[tokio::test]
async fn rejected_drag_and_caller_cancellation_release_guest_buttons_and_keys() {
    let fixture = qmp::Fixture::new(qmp::REJECT_DRAG);
    let (adapter, session) = prepared(&fixture).await;
    let mut drag = point_action(&session, ActionOp::Drag);
    drag.to = Some(WindowPoint { x: 90.0, y: 60.0 });
    let error = adapter.act(drag).await.unwrap_err();
    assert_eq!(error.details["release_confirmed"], true);
    assert!(fixture.seen.lock().unwrap().held.is_empty());
    assert!(adapter.act(action(&session, ActionOp::Key)).await.is_err());
    cleanup(&adapter, &session).await;

    let fixture = qmp::Fixture::new(qmp::NORMAL);
    let (adapter, session) = prepared(&fixture).await;
    let cloned = adapter.clone();
    let request = action(&session, ActionOp::Key);
    let task = tokio::spawn(async move { cloned.act(request).await });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !fixture.seen.lock().unwrap().held.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if fixture.seen.lock().unwrap().held.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    cleanup(&adapter, &session).await;
}

#[tokio::test]
async fn disconnected_or_timed_out_input_never_claims_confirmed_release_or_reconnects() {
    for fault in [qmp::DISCONNECT_KEY, qmp::TIMEOUT_KEY] {
        let fixture = qmp::Fixture::new(fault);
        let (adapter, session) = prepared(&fixture).await;
        let error = adapter
            .act(action(&session, ActionOp::Key))
            .await
            .unwrap_err();
        if fault == qmp::TIMEOUT_KEY {
            assert_eq!(error.code, ErrorCode::Timeout);
        }
        assert_eq!(error.details["action_dispatched"], true);
        assert_eq!(error.details["release_confirmed"], false);
        assert_eq!(error.details["guest_input_may_be_held"], true);
        let count = fixture.input_count();
        assert!(adapter.act(action(&session, ActionOp::Key)).await.is_err());
        assert_eq!(count, fixture.input_count());
        cleanup(&adapter, &session).await;
    }
}

#[tokio::test]
async fn refuses_duplicate_sessions_and_untrusted_socket_paths() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let fixture = qmp::Fixture::new(qmp::NORMAL);
    let (adapter, session) = prepared(&fixture).await;
    let second = VmAdapter::new("other", fixture.config()).unwrap();
    let error = second
        .prepare(PrepareRequest {
            session: context(),
            target: json!(format!("vm={}", fixture.uuid)),
        })
        .await
        .unwrap_err();
    assert_eq!(error.details["reason"], "vm_in_use");
    cleanup(&adapter, &session).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("alias.sock");
    symlink(&fixture.socket, &path).unwrap();
    let mut config = fixture.config();
    config["socket"] = json!(path);
    let alias = VmAdapter::new("alias", config).unwrap();
    let error = alias
        .prepare(PrepareRequest {
            session: context(),
            target: json!(format!("vm={}", fixture.uuid)),
        })
        .await
        .unwrap_err();
    assert_eq!(error.details["reason"], "vm_socket_untrusted");
    std::fs::set_permissions(
        fixture.socket.parent().unwrap(),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let error = second
        .prepare(PrepareRequest {
            session: context(),
            target: json!(format!("vm={}", fixture.uuid)),
        })
        .await
        .unwrap_err();
    assert_eq!(error.details["reason"], "vm_socket_untrusted");
}

#[tokio::test]
async fn rejects_symlinked_parent_and_ancestor_before_connecting() {
    use std::os::unix::fs::symlink;
    let fixture = qmp::Fixture::new(qmp::NORMAL);
    let aliases_dir = tempfile::tempdir().unwrap();
    let aliases = aliases_dir.path().canonicalize().unwrap();
    let parent = fixture.socket.parent().unwrap();
    let immediate = aliases.join("parent");
    symlink(parent, &immediate).unwrap();
    let ancestor = aliases.join("ancestor");
    symlink(parent.parent().unwrap(), &ancestor).unwrap();
    for socket in [
        immediate.join("qmp.sock"),
        ancestor.join(parent.file_name().unwrap()).join("qmp.sock"),
    ] {
        let mut config = fixture.config();
        config["socket"] = json!(socket);
        let adapter = VmAdapter::new("alias", config).unwrap();
        let error = adapter
            .prepare(PrepareRequest {
                session: context(),
                target: json!(format!("vm={}", fixture.uuid)),
            })
            .await
            .unwrap_err();
        assert_eq!(error.details["reason"], "vm_socket_untrusted");
        assert!(fixture.seen.lock().unwrap().commands.is_empty());
    }
    let (adapter, session) = prepared(&fixture).await;
    cleanup(&adapter, &session).await;
}

#[tokio::test]
async fn full_text_has_response_headroom_and_deadline_failure_releases_guest_keys() {
    for fault in [qmp::SLOW_INPUT, qmp::ACTION_TIMEOUT] {
        let fixture = qmp::Fixture::new(fault);
        let (adapter, session) = prepared(&fixture).await;
        let mut request = action(&session, ActionOp::TypeText);
        request.value = Some(format!("{}Z", "A".repeat(255)));
        let started = std::time::Instant::now();
        let result = adapter.act(request).await;
        if fault == qmp::SLOW_INPUT {
            let outcome = result.unwrap();
            assert_eq!(outcome.input_path, Some(InputMode::Human));
            assert_eq!(outcome.detail["release_confirmed"], true);
            assert!(started.elapsed() > Duration::from_secs(15));
            let seen = fixture.seen.lock().unwrap();
            assert!(seen.held.is_empty());
            let presses = seen
                .commands
                .iter()
                .filter(|r| r["execute"] == "input-send-event")
                .flat_map(|r| r["arguments"]["events"].as_array().unwrap())
                .filter(|e| {
                    e["type"] == "key"
                        && matches!(e["data"]["key"]["data"].as_str(), Some("a" | "z"))
                        && e["data"]["down"] == true
                })
                .count();
            assert_eq!(presses, 256);
            eprintln!(
                "synthetic 256-byte input succeeded after {} ms; exact key count 256; held keys 0",
                started.elapsed().as_millis()
            );
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code, ErrorCode::Timeout);
            assert_eq!(error.details["reason"], "vm_action_timeout");
            assert_eq!(error.details["limit_ms"], 26_520);
            assert_eq!(error.details["action_dispatched"], true);
            assert_eq!(error.details["release_confirmed"], false);
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let released = {
                        let seen = fixture.seen.lock().unwrap();
                        seen.held.is_empty()
                            && seen.commands.iter().any(|r| {
                                r["execute"] == "input-send-event"
                                    && r["arguments"]["events"].as_array().is_some_and(|events| {
                                        events.len() == 3
                                            && events.iter().all(|e| e["data"]["down"] == false)
                                    })
                            })
                    };
                    if released {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            let count = fixture.input_count();
            assert!(adapter.act(action(&session, ActionOp::Key)).await.is_err());
            assert_eq!(fixture.input_count(), count);
            eprintln!(
                "synthetic total deadline returned timeout after {} ms; release unconfirmed to caller; receiver held keys 0",
                started.elapsed().as_millis()
            );
        }
        cleanup(&adapter, &session).await;
    }
}

#[test]
fn cli_vm_session_records_guest_coordinates_human_path_unknown_effect_and_manifest() {
    let fixture = qmp::Fixture::new(qmp::NORMAL);
    let home = common::TestHome::new();
    home.fails(&["prepare", "--adapter", "vm"], 2, "invalid_args");
    home.user_config(&format!("schema_version = 1\n[adapters.guest]\nkind = \"vm\"\nsocket = {:?}\nuuid = {:?}\nguest_os = \"windows\"\n",fixture.socket.to_str().unwrap(),fixture.uuid));
    let prepared = home.ok(&[
        "prepare",
        "--adapter",
        "guest",
        "--target",
        &format!("vm={}", fixture.uuid),
    ]);
    let session = prepared["session"].as_str().unwrap();
    let evidence = std::path::PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    let snap = home.ok(&["snapshot", "--session", session]);
    assert_eq!(snap["root"]["ref"], "@1:e1");
    let shot = home.ok(&["shot", "--session", session]);
    assert_eq!(shot["capture"]["coordinate_space"], "vm_guest_pixels");
    assert_eq!(shot["width"], 100);
    for args in [
        vec!["--at", "s1:10,20", "--op", "hover"],
        vec!["--at", "s1:10,20", "--to", "s1:90,60", "--op", "drag"],
        vec!["--at", "s1:90,10", "--op", "click"],
        vec!["--ref", "@1:e1", "--op", "key", "--value", "Alt+Tab"],
    ] {
        let mut command = vec!["act", "--session", session];
        command.extend(args);
        let result = home.ok(&command);
        assert_eq!(result["input_path"], "human");
        assert_eq!(result["verification"]["verdict"], "unknown");
    }
    home.ok(&["cleanup", "--session", session]);
    assert!(fixture.seen.lock().unwrap().held.is_empty());
    common::assert_manifest_matches(&evidence);
    let steps = common::steps(&evidence);
    assert_eq!(steps.iter().filter(|step| step["op"] == "act").count(), 4);
    assert!(
        steps
            .iter()
            .filter(|step| step["op"] == "act")
            .all(|step| step["input_path"] == "human")
    );
}

#[test]
fn cli_vm_pixels_only_tree_keeps_application_absence_unverified() {
    let fixture = qmp::Fixture::new(qmp::NORMAL);
    let home = common::TestHome::new();
    home.user_config(&format!("schema_version = 1\n[adapters.guest]\nkind = \"vm\"\nsocket = {:?}\nuuid = {:?}\nguest_os = \"windows\"\n", fixture.socket.to_str().unwrap(), fixture.uuid));
    let target = format!("vm={}", fixture.uuid);
    let (code, prepared) = home.json(&[
        "prepare",
        "--adapter",
        "guest",
        "--target",
        &target,
        "--check-target",
        &target,
        "--check-expect",
        "name=Absent application",
        "--check-expect",
        "state=absent",
    ]);
    assert_eq!(code, 1, "{prepared:#}");
    let prepared = &prepared["data"];
    assert_eq!(prepared["preflight"]["status"], "unverified");
    assert_eq!(prepared["preflight"]["target"]["match"], "passed");
    let session = prepared["session"].as_str().unwrap();
    let root = home.ok(&[
        "wait",
        "--session",
        session,
        "--expect",
        "role=desktop",
        "--within",
        "0",
    ]);
    assert_eq!(root["met"], true);
    let (code, absent) = home.json(&[
        "wait",
        "--session",
        session,
        "--expect",
        "name=Absent application",
        "--expect",
        "state=absent",
        "--within",
        "0",
    ]);
    assert_eq!(code, 1);
    assert_eq!(absent["error"]["details"]["condition_status"], "unverified");
    let snapshot = home.ok(&["snapshot", "--session", session]);
    let element = snapshot["root"]["ref"].as_str().unwrap();
    let args = [
        "act",
        "--session",
        session,
        "--request-id",
        "vm-once",
        "--ref",
        element,
        "--op",
        "key",
        "--value",
        "Alt+Tab",
        "--expect",
        "name=Absent application",
        "--expect",
        "state=absent",
        "--within",
        "0",
    ];
    let (code, acted) = home.json(&args);
    assert_eq!(code, 1, "{acted:#}");
    assert_eq!(acted["data"]["verification"]["verdict"], "unknown");
    let sent = fixture.input_count();
    let refused = home.fails(&args, 1, "adapter_failed");
    assert_eq!(refused["details"]["reason"], "duplicate_request");
    assert_eq!(fixture.input_count(), sent);
    home.ok(&["cleanup", "--session", session]);
    common::assert_manifest_matches(&std::path::PathBuf::from(
        prepared["evidence_dir"].as_str().unwrap(),
    ));
}
