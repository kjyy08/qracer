use super::*;

impl SessionTable {
    pub async fn snapshot(&self, params: SnapshotParams) -> Result<SnapshotReply> {
        let handle = self.get(&params.session)?;
        let mut session = handle.lock().await;
        ensure_open(&session, &params.session)?;
        session.finish_interrupted_action();
        let request = serde_json::to_value(&params).unwrap_or_default();
        let ts_start = now();
        let step_started = Instant::now();
        let previous = session
            .previous_tree()
            .map(|root| (session.observation.generation(), root));
        let adapter_started = Instant::now();
        let (generation, result) = session
            .observe(params.max_nodes, params.depth, params.scope, true)
            .await;
        let adapter_ms = adapter_started.elapsed().as_millis() as u64;
        let artifacts: Vec<String> = match &result {
            Ok(observed) => observed.artifact.iter().cloned().collect(),
            Err(_) => vec![],
        };
        let timing_ms = json!({
            "total": step_started.elapsed().as_millis() as u64,
            "adapter": adapter_ms,
        });
        let result = result.map_err(|error| attach_error_timing(error, &timing_ms));
        session.record(
            "snapshot",
            request,
            ts_start,
            &result,
            StepFields {
                generation: Some(generation),
                artifacts: artifacts.clone(),
                detail: Some(json!({"timing_ms": timing_ms})),
                ..StepFields::default()
            },
        );
        let observed = result?;
        let counts = observed.root.region_counts();
        let (root, diff) = if params.diff {
            let diff = match previous {
                Some((old, root)) => {
                    let (mut before, mut after) = (root, observed.root.clone());
                    qracer_core::privacy::redact_sensitive(&mut before);
                    qracer_core::privacy::redact_sensitive(&mut after);
                    diff_value(&diff(&before, &after), old, generation)
                }
                None => {
                    json!({"previous_generation": null, "note": "no earlier snapshot in this session; the whole tree is in the bundle"})
                }
            };
            (None, Some(diff))
        } else {
            (Some(observed.tree), None)
        };
        Ok(SnapshotReply {
            session: params.session,
            generation,
            truncated: observed.truncated,
            content_nodes: counts.content_nodes,
            menubar_nodes: counts.menubar_nodes,
            artifacts: absolute(&session.bundle, &artifacts),
            root,
            diff,
            warnings: session.take_warnings(),
            timing_ms: Some(timing_ms),
        })
    }

    pub async fn wait(&self, params: WaitParams) -> Result<WaitReply> {
        let handle = self.get(&params.session)?;
        let mut session = handle.lock().await;
        ensure_open(&session, &params.session)?;
        session.finish_interrupted_action();
        let within = within(Some(params.within_ms))?.unwrap_or_default();
        let mut history_source = "evidence";
        // The reobservation of an action keeps that action's privacy reasons
        // and, when its record withheld the expectation, withholds it too.
        let mut inherited: Option<(qracer_core::privacy::StepPrivacy, bool)> = None;
        if let Some(after) = params.after {
            let records = qracer_core::evidence::read_steps(session.bundle.dir());
            let recorded = records.as_ref().ok().and_then(|records| {
                records
                    .iter()
                    .find(|record| record.seq == after && record.op == "act")
            });
            // An expectation the privacy rules withheld from the record is
            // compared with the one this session still holds in memory. The
            // session also remembers that it was withheld, so the steps file
            // need not be readable for the reobservation to withhold it.
            let withheld = session.action_privacy.get(&after).is_some_and(|privacy| {
                privacy.withheld.contains("request.expect")
                    || privacy.withheld.contains("condition.expectation")
            }) || recorded
                .is_some_and(|action| qracer_core::privacy::is_redacted(&action.request["expect"]));
            let expected = if let Some(action) = recorded.filter(|_| !withheld) {
                action.request.get("expect").cloned()
            } else if let Some(expected) = session.action_expectations.get(&after) {
                history_source = "session";
                expected.as_ref().map(|expectation| json!(expectation))
            } else if withheld {
                return Err(Error::invalid_args(
                    "the expectation of that act was withheld from the evidence while sensitive data was protected, and this session no longer holds it",
                ));
            } else {
                return Err(Error::invalid_args(
                    "--after must name an act sequence in this session",
                ));
            };
            if expected
                .as_ref()
                .is_some_and(|expect| *expect != json!(params.expect))
            {
                return Err(Error::invalid_args(
                    "--after must reobserve the original expectation",
                ));
            }
            let mut privacy = session
                .action_privacy
                .get(&after)
                .cloned()
                .unwrap_or_default();
            if let Some(recorded) = recorded.and_then(|action| action.privacy.as_ref()) {
                privacy.reasons.extend(recorded.reasons.iter().copied());
            }
            inherited = Some((privacy, withheld));
        }
        // What the reobservation stores (its snapshot included) is stored
        // under the protection of the action it follows.
        if let Some((privacy, _)) = &inherited {
            session.bundle.hold(privacy.reasons.iter().copied());
        }
        let step_started = Instant::now();
        let (mut condition, _, mut step) = session.expect(&params.expect, within, "wait").await;
        let timing_ms = json!({
            "total": step_started.elapsed().as_millis() as u64,
            "observation": condition.settle.observation_ms.unwrap_or(condition.settle.elapsed_ms),
            "settle": condition.settle.elapsed_ms,
        });
        step.detail = Some(attach_detail_timing(step.detail.take(), &timing_ms));
        if let Some(after) = params.after {
            step.request["after"] = json!(after);
            step.detail.get_or_insert_with(|| json!({}))["reobservation"] = json!({"after": after, "action_sent": false, "history_source": history_source, "status": if condition.is_met() { "late_condition_met" } else if condition.met == Some(false) { "condition_not_met" } else { "unverified" }});
        }
        if let Some(scene) = &params.scene {
            step.request["scene"] = json!(scene);
        }
        let error = condition.error.take().map(|mut error| {
            error = attach_error_timing(error, &timing_ms);
            error.details["retry"] = json!("observe_only");
            error.details["after"] = json!(params.after);
            step.result = StepResult::failed(error.clone());
            error
        });
        if let Some((privacy, withheld)) = &inherited {
            qracer_core::privacy::inherit(&mut step, privacy, *withheld);
        }
        let reobservation = step
            .detail
            .as_ref()
            .and_then(|detail| detail.get("reobservation"))
            .cloned();
        session.write(step);
        session.bundle.unhold();
        if let Some(error) = error {
            return Err(error);
        }
        Ok(WaitReply {
            reobservation,
            session: params.session,
            condition,
            warnings: session.take_warnings(),
            timing_ms: Some(timing_ms),
        })
    }
}
