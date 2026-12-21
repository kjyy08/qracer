//! Sensitive data stays out of the evidence: secret fields, explicit
//! protection without a recording, and private browsing windows. Every case
//! uses a synthetic marker and checks every file of the bundle, next to a
//! control session that shows the same input is stored when nothing is
//! sensitive.

use super::*;
use qracer_core::evidence::manifest;
use qracer_core::fake_adapter::{BUTTON_NEW, FakeAdapter, TEXTBOX_TITLE};
use qracer_core::privacy::REDACTED;

/// Stands for a secret. Synthetic, never a real credential.
const MARK: &str = "SYNTH-SECRET-91KD";

fn table(evidence: &Path) -> SessionTable {
    let mut registry = AdapterRegistry::new();
    registry.register_shared("fake", Arc::new(FakeAdapter));
    SessionTable::new(registry, evidence.to_owned())
}

async fn prepare(table: &SessionTable, target: Value) -> (SessionId, PathBuf) {
    let params: PrepareParams = serde_json::from_value(json!({
        "adapter": {"name": "fake", "kind": "fake"},
        "target": target,
    }))
    .unwrap();
    let prepared = table.prepare(params).await.unwrap();
    (prepared.session, PathBuf::from(prepared.evidence_dir))
}

async fn snapshot(table: &SessionTable, session: &SessionId) -> SnapshotReply {
    table
        .snapshot(serde_json::from_value(json!({"session": session})).unwrap())
        .await
        .unwrap()
}

async fn act(table: &SessionTable, params: Value) -> Result<ActReply> {
    table.act(serde_json::from_value(params).unwrap()).await
}

async fn protect(table: &SessionTable, session: &SessionId, action: &str) -> Value {
    table
        .protect(serde_json::from_value(json!({"session": session, "action": action})).unwrap())
        .await
        .unwrap()
}

async fn shot(table: &SessionTable, session: &SessionId) -> Result<ShotReply> {
    table
        .shot(serde_json::from_value(json!({"session": session})).unwrap())
        .await
}

async fn cleanup(table: &SessionTable, session: &SessionId) {
    table
        .cleanup(CleanupParams {
            session: Some(session.clone()),
            all: false,
        })
        .await
        .unwrap();
}

/// Text of every file in the bundle, with its relative path.
fn bundle_text(dir: &Path) -> Vec<(String, String)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                let rel = path.strip_prefix(base).unwrap().display().to_string();
                let bytes = std::fs::read(&path).unwrap();
                out.push((rel, String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out
}

fn files_containing(dir: &Path, needle: &str) -> Vec<String> {
    bundle_text(dir)
        .into_iter()
        .filter(|(_, text)| text.contains(needle))
        .map(|(rel, _)| rel)
        .collect()
}

fn find_value<'a>(tree: &'a Value, element_ref: &str) -> Option<&'a Value> {
    if tree["ref"] == element_ref {
        return Some(tree);
    }
    tree["children"]
        .as_array()?
        .iter()
        .find_map(|child| find_value(child, element_ref))
}

/// Opens a note so the title box exists, then types `MARK` into it.
async fn type_into_title(table: &SessionTable, session: &SessionId) -> (ActReply, String) {
    snapshot(table, session).await;
    act(
        table,
        json!({"session": session, "ref": format!("@1:e{BUTTON_NEW}"), "op": "press"}),
    )
    .await
    .unwrap();
    let observed = snapshot(table, session).await;
    let title = format!("@{}:e{TEXTBOX_TITLE}", observed.generation);
    let typed = act(
        table,
        json!({"session": session, "ref": title, "op": "set-value", "value": MARK}),
    )
    .await
    .unwrap();
    (typed, title)
}

#[tokio::test]
async fn a_value_typed_into_a_secret_field_reaches_no_record_or_reply() {
    let temp = tempfile::tempdir().unwrap();
    let table = table(temp.path());

    let (control, control_dir) = prepare(&table, json!({"app": "control"})).await;
    type_into_title(&table, &control).await;
    let shown = snapshot(&table, &control).await;
    cleanup(&table, &control).await;
    assert!(
        !files_containing(&control_dir, MARK).is_empty(),
        "the control session must store the ordinary value"
    );
    assert!(shown.root.unwrap().to_string().contains(MARK));

    let (session, dir) = prepare(&table, json!({"app": "secure", "secure_title": true})).await;
    let (typed, _) = type_into_title(&table, &session).await;
    assert_eq!(
        typed.verification["verdict"], "verified",
        "verification is kept"
    );
    assert!(
        !serde_json::to_string(&typed).unwrap().contains(MARK),
        "the act reply repeats nothing"
    );
    let shown = snapshot(&table, &session).await;
    let root = shown.root.unwrap();
    let current = format!("@{}:e{TEXTBOX_TITLE}", shown.generation);
    let field = find_value(&root, &current).expect("title box in the reply");
    assert_eq!(field["value"], REDACTED, "the reply withholds the value");
    assert_eq!(field["name"], "제목", "the label stays");
    assert!(!root.to_string().contains(MARK));
    cleanup(&table, &session).await;

    assert_eq!(files_containing(&dir, MARK), Vec::<String>::new());
    assert!(
        manifest::verify(&dir).unwrap().is_empty(),
        "manifest still verifies"
    );
    let steps = qracer_core::evidence::read_steps(&dir).unwrap();
    let typed_step = steps
        .iter()
        .find(|s| s.op == "act" && s.request["op"] == "set-value")
        .unwrap();
    assert_eq!(typed_step.request["value"], REDACTED);
    let privacy = typed_step.privacy.as_ref().unwrap();
    assert!(
        privacy
            .reasons
            .contains(&qracer_core::privacy::Reason::SensitiveTarget)
    );
    assert_eq!(
        typed_step.verification.as_ref().unwrap()["verdict"],
        "verified"
    );
    let summary: Value =
        serde_json::from_slice(&std::fs::read(dir.join("summary.json")).unwrap()).unwrap();
    assert!(summary["counts"]["privacy_applied"].as_u64().unwrap() >= 1);
}

#[tokio::test]
async fn a_value_sent_before_its_target_is_known_is_withheld() {
    let temp = tempfile::tempdir().unwrap();
    let table = table(temp.path());
    let (session, dir) = prepare(&table, json!("demo")).await;
    snapshot(&table, &session).await;
    let error = act(
        &table,
        json!({"session": session, "ref": "@9:e4", "op": "set-value", "value": MARK}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRef);
    cleanup(&table, &session).await;
    assert_eq!(files_containing(&dir, MARK), Vec::<String>::new());
}

#[tokio::test]
async fn explicit_protection_without_a_recording_withholds_text_and_refuses_png_until_it_ends() {
    let temp = tempfile::tempdir().unwrap();
    let table = table(temp.path());
    let (session, dir) = prepare(&table, json!("demo")).await;
    snapshot(&table, &session).await;
    assert!(
        shot(&table, &session).await.is_ok(),
        "PNG before protection"
    );

    let started = protect(&table, &session, "start").await;
    assert_eq!(started["state"], "protected");
    let observed = snapshot(&table, &session).await;
    assert!(
        observed.root.unwrap().to_string().contains("Fake Notes"),
        "the agent still reads the screen"
    );
    let refused = shot(&table, &session).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::PermissionDenied);
    assert_eq!(refused.details["reason"], "protected_interval");
    let pressed = act(
        &table,
        json!({"session": session, "ref": format!("@{}:e{BUTTON_NEW}", observed.generation),
               "op": "press", "expect": {"find": {"name": "메모 1"}, "state": "exists"}}),
    )
    .await
    .unwrap();
    assert_eq!(pressed.verification["verdict"], "verified");
    let reobserved = table
        .wait(
            serde_json::from_value(json!({"session": session, "after": pressed.seq,
                "expect": {"find": {"name": "메모 1"}, "state": "exists"}, "within_ms": 500}))
            .unwrap(),
        )
        .await
        .expect("reobservation compares the expectation this session holds");
    assert_eq!(reobserved.condition.met, Some(true));

    let ended = protect(&table, &session, "end").await;
    assert_eq!(ended["released"], json!(["explicit"]));
    assert!(
        shot(&table, &session).await.is_ok(),
        "PNG after the explicit end"
    );
    snapshot(&table, &session).await;
    cleanup(&table, &session).await;

    let steps = qracer_core::evidence::read_steps(&dir).unwrap();
    let protect_steps: Vec<&StepRecord> = steps.iter().filter(|s| s.op == "protect").collect();
    assert_eq!(protect_steps.len(), 2);
    assert!(
        protect_steps[0].privacy.is_none(),
        "the start is stored before it protects"
    );
    assert!(protect_steps[1].privacy.as_ref().unwrap().protected());
    let start = protect_steps[0].seq;
    let end = protect_steps[1].seq;
    let pressed_step = steps.iter().find(|s| s.seq == pressed.seq).unwrap();
    assert_eq!(
        pressed_step.detail.as_ref().unwrap()["delivery"]["condition_status"],
        "met",
        "the verdict of a protected act stays in its record"
    );
    for step in steps.iter().filter(|s| s.seq > start && s.seq <= end) {
        let line = serde_json::to_string(step).unwrap();
        for text in ["메모 1", "Fake Notes", "새 메모"] {
            assert!(!line.contains(text), "{text} in protected step {line}");
        }
        assert!(step.privacy.as_ref().unwrap().protected(), "{line}");
    }
    let protected_snapshot = steps
        .iter()
        .find(|s| s.op == "snapshot" && s.seq > start && s.seq < end)
        .unwrap();
    let stored = std::fs::read_to_string(dir.join(&protected_snapshot.artifacts[0])).unwrap();
    assert!(
        !stored.contains("Fake Notes") && !stored.contains("새 메모"),
        "{stored}"
    );
    assert!(stored.contains("text_withheld"));
    let last = steps.iter().rev().find(|s| s.op == "snapshot").unwrap();
    assert!(last.privacy.is_none(), "steps after the end are ordinary");
    let ordinary = std::fs::read_to_string(dir.join(&last.artifacts[0])).unwrap();
    assert!(
        ordinary.contains("Fake Notes"),
        "control: text is stored again"
    );
    assert!(manifest::verify(&dir).unwrap().is_empty());
}

#[tokio::test]
async fn a_private_window_protects_once_and_an_explicit_end_is_kept() {
    let temp = tempfile::tempdir().unwrap();
    let table = table(temp.path());
    let (session, dir) = prepare(&table, json!({"app": "browser", "private_window": true})).await;
    let first = snapshot(&table, &session).await;
    assert!(
        first
            .warnings
            .iter()
            .any(|w| w.code == WarningCode::PrivateWindow)
    );
    let status = protect(&table, &session, "status").await;
    assert_eq!(status["reasons"], json!(["private_window"]));
    assert_eq!(
        shot(&table, &session).await.unwrap_err().code,
        ErrorCode::PermissionDenied
    );

    protect(&table, &session, "end").await;
    let again = snapshot(&table, &session).await;
    assert!(again.warnings.is_empty(), "the warning is given once");
    assert_eq!(
        protect(&table, &session, "status").await["state"],
        "unprotected"
    );
    assert!(shot(&table, &session).await.is_ok());
    cleanup(&table, &session).await;

    let steps = qracer_core::evidence::read_steps(&dir).unwrap();
    let detected = steps.iter().find(|s| s.op == "snapshot").unwrap();
    assert!(
        detected
            .privacy
            .as_ref()
            .unwrap()
            .reasons
            .contains(&qracer_core::privacy::Reason::PrivateWindow)
    );
    let stored = std::fs::read_to_string(dir.join(&detected.artifacts[0])).unwrap();
    assert!(!stored.contains("Private Browsing"), "{stored}");
}

/// Text files of the bundle (PNG bytes are left out, since a short marker
/// can occur in them by chance).
fn text_files_containing(dir: &Path, needle: &str) -> Vec<String> {
    bundle_text(dir)
        .into_iter()
        .filter(|(rel, text)| !rel.ends_with(".png") && text.contains(needle))
        .map(|(rel, _)| rel)
        .collect()
}

/// Sends an action under protection whose result is never awaited (the
/// client went away), so it stays pending in the session.
async fn interrupted_press(table: &SessionTable, session: &SessionId, generation: u64) {
    let pending = tokio::time::timeout(
        Duration::from_millis(100),
        act(
            table,
            json!({"session": session, "ref": format!("@{generation}:e{BUTTON_NEW}"),
                   "op": "focus", "expect": {"find": {"name": MARK}, "state": "exists"},
                   "within_ms": 120_000}),
        ),
    )
    .await;
    assert!(pending.is_err(), "the action is left unfinished");
}

#[tokio::test]
async fn an_action_interrupted_inside_an_interval_keeps_its_protection_after_the_end() {
    let temp = tempfile::tempdir().unwrap();
    let table = table(temp.path());

    // Through `protect end`: the pending action is recorded before release.
    let (session, dir) = prepare(&table, json!("demo")).await;
    protect(&table, &session, "start").await;
    let generation = snapshot(&table, &session).await.generation;
    interrupted_press(&table, &session, generation).await;
    protect(&table, &session, "end").await;
    snapshot(&table, &session).await;
    cleanup(&table, &session).await;
    assert_eq!(files_containing(&dir, MARK), Vec::<String>::new());
    let steps = qracer_core::evidence::read_steps(&dir).unwrap();
    let interrupted = steps.iter().find(|s| s.op == "act").unwrap();
    assert_eq!(
        interrupted.result.error.as_ref().unwrap().code,
        ErrorCode::Timeout
    );
    assert!(interrupted.privacy.as_ref().unwrap().protected());
    let end = steps
        .iter()
        .find(|s| s.op == "protect" && s.request["action"] == "end")
        .unwrap();
    assert!(
        interrupted.seq < end.seq,
        "recorded before the interval ended"
    );

    // Released by other means: the protection it was sent under stays.
    let (session, dir) = prepare(&table, json!("demo")).await;
    protect(&table, &session, "start").await;
    let generation = snapshot(&table, &session).await.generation;
    interrupted_press(&table, &session, generation).await;
    {
        let handle = table.get(&session).unwrap();
        let mut held = handle.lock().await;
        held.bundle.release();
        held.finish_interrupted_action();
    }
    cleanup(&table, &session).await;
    assert_eq!(files_containing(&dir, MARK), Vec::<String>::new());
    let steps = qracer_core::evidence::read_steps(&dir).unwrap();
    let interrupted = steps.iter().find(|s| s.op == "act").unwrap();
    assert!(interrupted.privacy.as_ref().unwrap().protected());

    // Control: the same interrupted action without protection is stored.
    let (session, dir) = prepare(&table, json!("demo")).await;
    let generation = snapshot(&table, &session).await.generation;
    interrupted_press(&table, &session, generation).await;
    cleanup(&table, &session).await;
    assert!(!files_containing(&dir, MARK).is_empty());
}

#[tokio::test]
async fn a_reobservation_after_the_interval_keeps_the_protection_of_its_action() {
    let temp = tempfile::tempdir().unwrap();
    let table = table(temp.path());
    for protected in [true, false] {
        let (session, dir) = prepare(&table, json!("demo")).await;
        if protected {
            protect(&table, &session, "start").await;
        }
        let generation = snapshot(&table, &session).await.generation;
        let expect = json!({"find": {"name": MARK}, "state": "exists"});
        let acted = act(
            &table,
            json!({"session": session, "ref": format!("@{generation}:e{BUTTON_NEW}"),
                   "op": "press", "expect": expect, "within_ms": 100}),
        )
        .await
        .unwrap();
        if protected {
            protect(&table, &session, "end").await;
        }
        let waited = table
            .wait(
                serde_json::from_value(json!({"session": session, "after": acted.seq,
                    "expect": expect, "within_ms": 100}))
                .unwrap(),
            )
            .await;
        if let Ok(reply) = &waited {
            assert_ne!(
                reply.condition.met,
                Some(true),
                "the marker never appears on screen"
            );
        }
        cleanup(&table, &session).await;
        let steps = qracer_core::evidence::read_steps(&dir).unwrap();
        let wait = steps.iter().find(|s| s.op == "wait").unwrap();
        let observed: Vec<String> = wait
            .artifacts
            .iter()
            .map(|rel| std::fs::read_to_string(dir.join(rel)).unwrap())
            .collect();
        assert!(
            !observed.is_empty(),
            "the reobservation stores its snapshot"
        );
        if protected {
            assert_eq!(files_containing(&dir, MARK), Vec::<String>::new());
            assert!(wait.privacy.as_ref().unwrap().protected());
            assert_eq!(wait.request["after"], acted.seq);
            for stored in &observed {
                assert!(stored.contains("text_withheld"), "{stored}");
                assert!(!stored.contains("Fake Notes"), "{stored}");
            }
        } else {
            assert!(!files_containing(&dir, MARK).is_empty(), "control");
            assert!(wait.privacy.is_none());
            assert!(
                observed.iter().any(|stored| stored.contains("Fake Notes")),
                "control"
            );
        }
    }
}

#[tokio::test]
async fn one_and_two_character_secrets_are_withheld_with_their_conditions() {
    let temp = tempfile::tempdir().unwrap();
    let table = table(temp.path());
    for short in ["Ж", "Ж7"] {
        let (session, dir) = prepare(&table, json!({"app": "secure", "secure_title": true})).await;
        snapshot(&table, &session).await;
        act(
            &table,
            json!({"session": session, "ref": format!("@1:e{BUTTON_NEW}"), "op": "press"}),
        )
        .await
        .unwrap();
        let observed = snapshot(&table, &session).await;
        let title = format!("@{}:e{TEXTBOX_TITLE}", observed.generation);
        let expect = json!({"find": {"value": short}, "state": "exists"});
        let typed = act(
            &table,
            json!({"session": session, "ref": title, "op": "set-value", "value": short,
                   "expect": expect, "within_ms": 200}),
        )
        .await
        .unwrap();
        assert!(
            !serde_json::to_string(&typed.verification)
                .unwrap()
                .contains(short)
        );
        // The steps file cannot be read during the reobservation: the session
        // still knows the expectation was withheld.
        #[cfg(unix)]
        let steps_file = {
            use std::os::unix::fs::PermissionsExt;
            let file = dir.join("steps.jsonl");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o200)).unwrap();
            file
        };
        let waited = table
            .wait(
                serde_json::from_value(json!({"session": session, "after": typed.seq,
                    "expect": expect, "within_ms": 500}))
                .unwrap(),
            )
            .await;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&steps_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let waited = waited.expect("the reobservation compares the expectation held in memory");
        assert_eq!(
            waited.condition.met,
            Some(true),
            "{short}: the reobservation succeeds"
        );
        cleanup(&table, &session).await;
        assert_eq!(
            text_files_containing(&dir, short),
            Vec::<String>::new(),
            "{short}"
        );
        assert!(manifest::verify(&dir).unwrap().is_empty());
        let steps = qracer_core::evidence::read_steps(&dir).unwrap();
        let typed_step = steps.iter().find(|s| s.seq == typed.seq).unwrap();
        assert_eq!(typed_step.request["value"], REDACTED);
        assert_eq!(typed_step.request["expect"], REDACTED);
        let wait = steps.iter().find(|s| s.op == "wait").unwrap();
        assert_eq!(wait.request["expect"], REDACTED, "{short}");
        let condition = wait.condition.as_ref().unwrap();
        assert!(condition.met && qracer_core::privacy::is_redacted(&condition.expectation));
        assert_eq!(
            wait.detail.as_ref().unwrap()["reobservation"]["history_source"],
            "session"
        );
    }
}

/// Starts a recording without an encoder on `session`; returns where its
/// timeline goes.
async fn record_timeline(table: &SessionTable, session: &SessionId, dir: &Path) -> PathBuf {
    let timeline = dir.join(format!("timeline-{session}.jsonl"));
    let handle = table.get(session).unwrap();
    handle.lock().await.recording = Some(recording::Recording::for_test(&timeline));
    timeline
}

fn timeline_events(timeline: &Path, kind: &str) -> Vec<Value> {
    std::fs::read_to_string(timeline)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["kind"] == kind)
        .collect()
}

/// Harm if it fails: the recording's `dispatch` event, written before the
/// step, keeps a scene the evidence withholds: the typed secret named in a
/// scene of a secret field, or the free text of a scene while protected.
#[tokio::test]
async fn the_recording_timeline_withholds_a_scene_like_the_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let table = table(temp.path());

    // A secret field: the scene repeats the value typed into it.
    let (session, dir) = prepare(&table, json!({"app": "secure", "secure_title": true})).await;
    let timeline = record_timeline(&table, &session, temp.path()).await;
    snapshot(&table, &session).await;
    act(
        &table,
        json!({"session": session, "ref": format!("@1:e{BUTTON_NEW}"), "op": "press"}),
    )
    .await
    .unwrap();
    let observed = snapshot(&table, &session).await;
    act(
        &table,
        json!({"session": session, "ref": format!("@{}:e{TEXTBOX_TITLE}", observed.generation),
               "op": "set-value", "value": MARK,
               "scene": {"id": format!("login.{MARK}"), "step": 3}}),
    )
    .await
    .unwrap();
    let dispatched = timeline_events(&timeline, "dispatch");
    assert_eq!(dispatched.len(), 2, "{dispatched:?}");
    assert_eq!(dispatched[1]["scene"]["id"], REDACTED, "{dispatched:?}");
    assert_eq!(dispatched[1]["scene"]["step"], 3);
    let text = std::fs::read_to_string(&timeline).unwrap();
    assert!(!text.contains(MARK), "{text}");
    cleanup(&table, &session).await;
    assert!(files_containing(&dir, MARK).is_empty());

    // Protected: free text of the scene is withheld, its codes are kept,
    // as in steps.jsonl; before the protection the scene is kept as given.
    let (session, dir) = prepare(&table, json!("demo")).await;
    let timeline = record_timeline(&table, &session, temp.path()).await;
    let observed = snapshot(&table, &session).await;
    let press = |scene: Value| {
        json!({"session": session, "ref": format!("@{}:e{BUTTON_NEW}", observed.generation),
               "op": "press", "scene": scene})
    };
    let open = json!({"id": "pay flow for SYNTH holder", "step": 1});
    act(&table, press(open.clone())).await.unwrap();
    protect(&table, &session, "start").await;
    act(
        &table,
        press(json!({"id": "pay flow for SYNTH holder", "step": 2, "def": "card 4111 1111"})),
    )
    .await
    .unwrap();
    let dispatched = timeline_events(&timeline, "dispatch");
    assert_eq!(dispatched[0]["scene"], open, "unprotected: as given");
    assert_eq!(dispatched[1]["scene"]["id"], REDACTED, "{dispatched:?}");
    assert_eq!(dispatched[1]["scene"]["def"], REDACTED, "{dispatched:?}");
    assert_eq!(dispatched[1]["scene"]["step"], 2);
    let stored: Vec<_> = qracer_core::evidence::read_steps(&dir)
        .unwrap()
        .into_iter()
        .filter(|s| s.op == "act")
        .collect();
    assert_eq!(
        stored.last().unwrap().request["scene"],
        dispatched[1]["scene"],
        "the timeline withholds what the evidence withholds"
    );
    let text = std::fs::read_to_string(&timeline).unwrap();
    assert_eq!(text.matches("card 4111").count(), 0, "{text}");
    cleanup(&table, &session).await;
}

/// Harm if it fails: a URL or other text passed as `tab --switch` while the
/// session is protected is stored, because it has no spaces and looks
/// like a code.
#[tokio::test]
async fn a_protected_tab_switch_keeps_only_a_tab_label() {
    let temp = tempfile::tempdir().unwrap();
    let table = table(temp.path());
    let (session, dir) = prepare(&table, json!("demo")).await;
    protect(&table, &session, "start").await;
    for switch in ["https://example.org/private", "t2"] {
        let refused = table
            .tab(qracer_core::protocol::TabParams {
                session: session.clone(),
                switch: Some(switch.into()),
                allow_foreground: false,
            })
            .await
            .unwrap_err();
        assert_eq!(refused.details["reason"], "tabs_unsupported");
    }
    let tabs: Vec<_> = qracer_core::evidence::read_steps(&dir)
        .unwrap()
        .into_iter()
        .filter(|s| s.op == "tab")
        .collect();
    assert_eq!(tabs[0].request["switch"], REDACTED);
    assert!(
        tabs[0]
            .privacy
            .as_ref()
            .unwrap()
            .withheld
            .contains("request.switch")
    );
    assert_eq!(tabs[1].request["switch"], "t2", "a label is kept");
    assert!(files_containing(&dir, "example.org").is_empty());
    cleanup(&table, &session).await;
}

/// Harm if it fails: outside a protected interval, an address given as the
/// ref of an action that sends a value comes back in the error or is stored
/// in `steps.jsonl`, though that value's target could not be classified.
#[tokio::test]
async fn an_address_given_as_a_ref_is_neither_returned_nor_stored() {
    const ADDRESS: &str = "https://bank.example/SYNTH-REF-ADDR-8Q";
    let temp = tempfile::tempdir().unwrap();
    let table = table(temp.path());
    let (session, dir) = prepare(&table, json!("demo")).await;
    snapshot(&table, &session).await;
    for value in ["x", "q"] {
        let error = act(
            &table,
            json!({"session": session, "ref": ADDRESS, "op": "key", "value": value,
                   "allow_foreground": true}),
        )
        .await
        .unwrap_err();
        assert_eq!(error.details["action_dispatched"], false, "{error:?}");
        let shown = format!("{} {}", error.message, error.details);
        assert!(!shown.contains("SYNTH-REF-ADDR"), "{value}: {shown}");
    }
    assert!(files_containing(&dir, "SYNTH-REF-ADDR").is_empty());
    let error = act(
        &table,
        json!({"session": session, "ref": ADDRESS, "op": "press"}),
    )
    .await
    .unwrap_err();
    assert!(
        !error.message.contains("SYNTH-REF-ADDR"),
        "{}",
        error.message
    );
}
