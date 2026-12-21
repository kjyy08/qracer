use super::act::{
    ActTiming, Compare, Conclusion, Dispatch, Failed, delivery_record, fingerprint_error,
    input_route, target_privacy, with_interval,
};
use super::*;
use qracer_core::adapter::ActOutcome;
use qracer_core::batch::{self, ActBatchRequest, BatchAction, BatchItem, BatchOp, BatchStep};
use qracer_core::privacy::{Reason as PrivacyReason, StepPrivacy};
use qracer_core::protocol::{ActBatchParams, ActBatchReply};

/// What the core decided for one action entry before the batch is sent.
struct Planned {
    index: usize,
    declared: qracer_core::adapter::ActionCapability,
    requested: InputMode,
    fallback_reason: Option<String>,
}

impl SessionTable {
    /// Several inputs sent as one action: every entry is checked and its
    /// target resolved first, the adapter sends them without observing in
    /// between, and the effect or expectation is judged once at the end.
    /// The batch is one `act` step.
    pub async fn act_batch(&self, params: ActBatchParams) -> Result<ActBatchReply> {
        let handle = self.get(&params.session).map_err(Error::before_dispatch)?;
        let mut session = handle.lock().await;
        ensure_open(&session, &params.session).map_err(Error::before_dispatch)?;
        session.finish_interrupted_action();
        session.check_request_id(params.request_id.as_ref(), &params.session)?;
        let request = serde_json::to_value(&params).unwrap_or_default();
        let policy = FocusPolicy::from_allow_foreground(params.allow_foreground);
        let ts_start = now();
        let step_started = Instant::now();
        let mut timing = ActTiming::default();
        let generation = session.observation.generation();
        let before_tree = session.previous_tree();
        let by_fingerprint = params.expect.is_none() && !params.require_effect;
        let mut observed_effect = None;
        let mut dispatch_invoked = false;
        let mut returned = None;
        let mut delivery = delivery_record(params.request_id.as_ref(), &ts_start);
        let interval = session.bundle.protection().clone();
        let mut fields = StepFields {
            generation: Some(generation),
            privacy: with_interval(
                early_privacy(&session, generation, &params.actions),
                &interval,
            ),
            ..StepFields::default()
        };
        let action_request = request.clone();
        let count = params.actions.len();
        let result = async {
            let within = within(params.within_ms)?;
            batch::validate(&params.actions)?;
            match session.capabilities.batch {
                Support::Supported | Support::Partial => {}
                Support::Unsupported | Support::PermissionDenied => {
                    return Err(Error::new(
                        ErrorCode::Unsupported,
                        "this adapter cannot send several inputs as one action; send them one act at a time",
                    )
                    .with_details(json!({"reason": "batch_unsupported"})));
                }
            }
            let (items, planned) = plan(&mut session, &params, policy).await?;
            fields.privacy = with_interval(resolved_privacy(&session, generation, &items), &interval);
            let fingerprint = if by_fingerprint {
                let fp_started = Instant::now();
                let fp_result = session.fingerprint(generation, None).await;
                timing.pre_fingerprint_ms = fp_started.elapsed().as_millis() as u64;
                fp_result.map_err(|error| fingerprint_error(error, false))?
            } else {
                None
            };
            timing.pre_dispatch_ms = step_started.elapsed().as_millis() as u64;
            let dispatch_requested_at = now();
            let dispatched = Instant::now();
            dispatch_invoked = true;
            session.begin_dispatch(Dispatch {
                request: &request,
                ts_start: &ts_start,
                step_started,
                timing,
                fields: &mut fields,
                delivery: &mut delivery,
                request_id: params.request_id.as_ref(),
                expect: params.expect.clone(),
                op: json!("batch"),
                generation,
                dispatch_requested_at: &dispatch_requested_at,
            });
            let adapter_started = Instant::now();
            let outcome_result = session
                .adapter
                .act_batch(ActBatchRequest {
                    session: session.context.clone(),
                    state: session.state.clone(),
                    generation,
                    items,
                    focus_policy: policy,
                    fallback: !params.no_fallback,
                })
                .await;
            timing.adapter_ms = adapter_started.elapsed().as_millis() as u64;
            let adapter_returned_at = now();
            let adapter_returned_mono_ms = qracer_core::adapter::monotonic_ms();
            let outcome = match outcome_result {
                Ok(outcome) => outcome,
                Err(error) => {
                    delivery["adapter_returned_at"] = json!(adapter_returned_at);
                    delivery["adapter_returned_mono_ms"] = json!(adapter_returned_mono_ms);
                    return Err(error);
                }
            };
            delivery["status"] = json!("adapter_returned");
            delivery["adapter_returned_at"] = json!(adapter_returned_at);
            delivery["adapter_returned_mono_ms"] = json!(adapter_returned_mono_ms);
            returned = Some(batch::dispatched_count(&outcome.steps));
            if let Some(state) = &outcome.state {
                session.apply_state(state.clone());
            }
            let mut detail = if outcome.detail.is_object() {
                outcome.detail.clone()
            } else {
                json!({"adapter_detail": outcome.detail})
            };
            detail["delivery"] = delivery.clone();
            detail["batch"] = json!({
                "count": count,
                "dispatched_count": batch::dispatched_count(&outcome.steps),
                "steps": outcome.steps,
            });
            fields.input_class = outcome.steps.iter().filter_map(|s| s.input_class).max();
            fields.input_path = batch_input_path(&outcome.steps);
            fields.foreground_switched = Some(outcome.foreground_switched);
            fields.focus_change_observed = outcome.focus_change_observed;
            fields.verification = outcome.verification.as_ref().map(|v| json!(v));
            fields.detail = Some(detail.clone());
            check_steps(&planned, &outcome.steps, policy, outcome.foreground_switched)?;
            if let Some(pending) = session.pending_action.as_mut() {
                pending.fields = fields.clone();
                pending.timing = timing;
            }
            if let Some(before) = &fingerprint {
                let post_fp_started = Instant::now();
                let compared = session
                    .compare_fingerprint(
                        Compare {
                            before,
                            generation,
                            element: None,
                            within,
                            dispatch_requested_at: &dispatch_requested_at,
                            dispatched,
                        },
                        &mut fields,
                        &mut detail,
                    )
                    .await;
                timing.post_fingerprint_ms = post_fp_started.elapsed().as_millis() as u64;
                observed_effect = Some(compared?);
            }
            fields.detail = Some(detail);
            Ok((outcome, planned, within))
        }
        .await;
        if let Ok((outcome, planned, _)) = &result {
            for plan in planned {
                if plan.requested == InputMode::Human
                    && let Some(step) = outcome.steps.iter().find(|s| s.index == plan.index)
                    && step.input_path == Some(InputMode::Semantic)
                {
                    let reason = step
                        .fallback_reason
                        .clone()
                        .or_else(|| plan.fallback_reason.clone())
                        .unwrap_or_else(|| "adapter_semantic".to_owned());
                    session.warnings.push(
                        Warning::new(
                            WarningCode::SemanticFallback,
                            format!(
                                "actions[{}] {} ran as an accessibility action, not as mouse and keyboard input",
                                step.index,
                                step.op
                            ),
                        )
                        .with_reason(reason)
                        .with_hint("pass --no-fallback to fail instead; report the step as semantic"),
                    );
                }
            }
        }
        let action_privacy = fields.privacy.clone();
        let act_step = session.step("act", request, ts_start, &result, fields);
        let (outcome, within) = match result {
            Ok((outcome, _, within)) => (outcome, within),
            Err(mut error) => {
                if dispatch_invoked && error.details.get("dispatched_count").is_none() {
                    if !error.details.is_object() {
                        error.details = json!({"adapter_details": error.details});
                    }
                    let known = match returned {
                        Some(dispatched) => Some(dispatched),
                        None if error.details["action_dispatched"] == false => Some(0),
                        None => None,
                    };
                    if let Some(dispatched) = known {
                        error.details["count"] = json!(count);
                        error.details["dispatched_count"] = json!(dispatched);
                    }
                }
                return Err(session.fail_action(
                    act_step,
                    error,
                    Failed {
                        session: &params.session,
                        request_id: params.request_id.as_ref(),
                        delivery,
                        dispatch_invoked,
                        privacy: action_privacy.as_ref(),
                        request: &action_request,
                        step_started,
                        timing,
                    },
                ));
            }
        };
        let concluded = session
            .conclude_action(Conclusion {
                act_step,
                expect: params.expect.as_ref(),
                require_effect: params.require_effect,
                within,
                before_tree: before_tree.as_ref(),
                adapter_verdict: outcome.verification.clone(),
                stale: outcome.detail["stale"] == true,
                observed_effect,
                scene: None,
                privacy: action_privacy.as_ref(),
                request: &action_request,
                step_started,
                timing,
            })
            .await;
        let steps = concluded.detail["batch"]["steps"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        Ok(ActBatchReply {
            session: params.session,
            seq: concluded.seq,
            count,
            dispatched_count: batch::dispatched_count(&outcome.steps),
            steps,
            input_class: outcome
                .steps
                .iter()
                .filter_map(|s| s.input_class)
                .max()
                .unwrap_or(InputClass::Semantic),
            foreground_switched: outcome.foreground_switched,
            focus_change_observed: outcome.focus_change_observed,
            detail: concluded.detail,
            generation: session.observation.generation(),
            expect: concluded.expect,
            verification: concluded.verification,
            require_effect: params.require_effect,
            warnings: session.take_warnings(),
        })
    }
}

/// An error about entry `index`, refused before anything was sent.
fn at_entry(mut error: Error, index: usize) -> Error {
    if !error.details.is_object() {
        error.details = json!({"adapter_details": error.details});
    }
    error.details["index"] = json!(index);
    error.before_dispatch()
}

/// Checks every action entry against the focus policy and the capability
/// table and resolves its target, all before anything is sent.
async fn plan(
    session: &mut Session,
    params: &ActBatchParams,
    policy: FocusPolicy,
) -> Result<(Vec<BatchItem>, Vec<Planned>)> {
    let mut items = Vec::with_capacity(params.actions.len());
    let mut planned = Vec::new();
    for (index, action) in params.actions.iter().enumerate() {
        let op = match action.op {
            BatchOp::Wait => {
                items.push(BatchItem::Wait {
                    ms: action.ms.unwrap_or_default(),
                });
                continue;
            }
            BatchOp::Act(op) => op,
        };
        let requested = action
            .input
            .or(params.input)
            .unwrap_or(session.capabilities.default_input);
        let (input, fallback_reason) =
            input_route(&session.capabilities, op, requested, params.no_fallback)
                .map_err(|e| at_entry(e, index))?;
        let declared = check_action(&session.capabilities, op, policy, input)
            .map_err(|e| at_entry(e, index))?;
        let target = resolve_target(
            session,
            action.element_ref.as_deref(),
            action.at.as_ref(),
            op,
            &declared,
        )
        .await
        .map_err(|e| at_entry(e, index))?;
        check_in_snapshot(session, &target).map_err(|e| at_entry(e, index))?;
        items.push(BatchItem::Act {
            target,
            op,
            value: action.value.clone(),
            scroll: action.scroll,
            input,
        });
        planned.push(Planned {
            index,
            declared,
            requested,
            fallback_reason,
        });
    }
    Ok((items, planned))
}

/// An element target is in the snapshot of the current generation, when
/// the session kept it: a ref the snapshot never handed out is refused
/// before anything of the batch is sent.
fn check_in_snapshot(session: &Session, target: &ActTarget) -> Result<()> {
    let ActTarget::Element { element } = *target else {
        return Ok(());
    };
    let generation = session.observation.generation();
    match &session.last_tree {
        Some((tree_generation, root))
            if *tree_generation == generation && root.find(element).is_none() =>
        {
            Err(Error::new(
                ErrorCode::StaleRef,
                format!(
                    "@{generation}:e{element} is not in the snapshot of generation {generation}; take a new snapshot"
                ),
            )
            .with_details(json!({
                "reason": "element_not_in_snapshot",
                "ref": format!("@{generation}:e{element}"),
                "current_generation": generation,
            })))
        }
        _ => Ok(()),
    }
}

/// Every delivered entry kept the contract its capability declared, and
/// nothing switched the foreground under the strict policy.
fn check_steps(
    planned: &[Planned],
    steps: &[BatchStep],
    policy: FocusPolicy,
    foreground_switched: bool,
) -> Result<()> {
    for step in steps {
        let Some(plan) = planned.iter().find(|p| p.index == step.index) else {
            continue;
        };
        check_outcome(
            &plan.declared,
            policy,
            &ActOutcome {
                input_class: step.input_class.unwrap_or(InputClass::Semantic),
                foreground_switched: step.foreground_switched,
                focus_change_observed: None,
                detail: json!({"index": step.index}),
                state: None,
                verification: None,
                input_path: step.input_path,
                fallback_reason: None,
            },
        )
        .map_err(|mut error| {
            error.details["index"] = json!(step.index);
            error
        })?;
    }
    if foreground_switched && policy == FocusPolicy::Strict {
        return Err(Error::adapter_failed(
            "adapter switched the foreground although the strict focus policy was in effect",
        )
        .with_details(json!({"reason": "foreground_switched"})));
    }
    Ok(())
}

/// The path of the whole batch: one path when every action took it,
/// otherwise none (each entry says its own).
fn batch_input_path(steps: &[BatchStep]) -> Option<InputMode> {
    let mut paths = steps.iter().filter_map(|s| s.input_path);
    let first = paths.next()?;
    paths.all(|p| p == first).then_some(first)
}

fn union(a: Option<StepPrivacy>, b: Option<StepPrivacy>) -> Option<StepPrivacy> {
    match (a, b) {
        (Some(mut a), Some(b)) => {
            a.reasons.extend(b.reasons);
            Some(a)
        }
        (a, b) => a.or(b),
    }
}

/// The privacy of a batch before its targets are checked: a value sent to
/// an element that is not yet known is treated as a secret.
fn early_privacy(
    session: &Session,
    generation: u64,
    actions: &[BatchAction],
) -> Option<StepPrivacy> {
    actions.iter().fold(None, |privacy, action| {
        let sends_value = action.value.is_some();
        let target = action
            .element_ref
            .as_deref()
            .filter(|_| action.at.is_none())
            .and_then(|text| text.parse::<ElementRef>().ok())
            .and_then(|element_ref| session.observation.resolve(&element_ref).ok())
            .map(|element| ActTarget::Element { element });
        let entry = match target {
            Some(target) => target_privacy(session, generation, &target, sends_value),
            None => sends_value.then(|| StepPrivacy::of(PrivacyReason::TargetUnverified)),
        };
        union(privacy, entry)
    })
}

/// The privacy of a batch once every target is resolved.
fn resolved_privacy(
    session: &Session,
    generation: u64,
    items: &[BatchItem],
) -> Option<StepPrivacy> {
    items.iter().fold(None, |privacy, item| match item {
        BatchItem::Act { target, value, .. } => union(
            privacy,
            target_privacy(session, generation, target, value.is_some()),
        ),
        BatchItem::Wait { .. } => privacy,
    })
}
