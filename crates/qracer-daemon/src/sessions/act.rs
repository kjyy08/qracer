use super::*;
use qracer_core::privacy::{Reason as PrivacyReason, StepPrivacy};

impl SessionTable {
    pub async fn act(&self, params: ActParams) -> Result<ActReply> {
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
        let mut delivery = delivery_record(params.request_id.as_ref(), &ts_start);

        // A value is classified by its element reference before any check can
        // refuse the action; a value whose element cannot be known yet is
        // treated as a secret.
        let early_target = params
            .element_ref
            .as_deref()
            .filter(|_| params.at.is_none())
            .and_then(|text| text.parse::<qracer_core::session::ElementRef>().ok())
            .and_then(|element_ref| session.observation.resolve(&element_ref).ok())
            .map(|element| ActTarget::Element { element });
        // The protection the action is sent under stays with its record even
        // when the record is written after the interval ended (an action
        // interrupted before its result, for example).
        let interval = session.bundle.protection().clone();
        let mut fields = StepFields {
            generation: Some(generation),
            privacy: with_interval(
                match &early_target {
                    Some(target) => {
                        target_privacy(&session, generation, target, params.value.is_some())
                    }
                    None => params
                        .value
                        .as_ref()
                        .map(|_| StepPrivacy::of(PrivacyReason::TargetUnverified)),
                },
                &interval,
            ),
            ..StepFields::default()
        };
        let action_request = request.clone();
        let mut resolved = Value::Null;
        let requested_input = params.input.unwrap_or(session.capabilities.default_input);
        let result = async {
            let within = within(params.within_ms)?;
            let (input, planned_fallback) = input_route(
                &session.capabilities,
                params.op,
                requested_input,
                params.no_fallback,
            )?;
            fields.fallback_reason = planned_fallback.clone();
            let declared = check_action(&session.capabilities, params.op, policy, input)?;
            let target = resolve_target(
                &mut session,
                params.element_ref.as_deref(),
                params.at.as_ref(),
                params.op,
                &declared,
            )
            .await?;
            fields.privacy = with_interval(
                target_privacy(&session, generation, &target, params.value.is_some()),
                &interval,
            );
            let to = match (&params.to, params.op) {
                (Some(point), ActionOp::Drag) => Some(shot_point(&session, point)?),
                (None, ActionOp::Drag) => {
                    return Err(Error::invalid_args(
                        "the drag action needs --to s<shot>:<x>,<y>",
                    ));
                }
                (Some(_), op) => {
                    return Err(Error::invalid_args(format!(
                        "--to applies to drag only, not to {}",
                        op.as_str()
                    )));
                }
                (None, _) => None,
            };
            match (params.op, params.scroll.is_some()) {
                (ActionOp::Scroll, false) => {
                    return Err(Error::invalid_args(
                        "the scroll action needs --delta dx,dy or --pages N",
                    ));
                }
                (op, true) if op != ActionOp::Scroll => {
                    return Err(Error::invalid_args(format!(
                        "--delta and --pages apply to scroll only, not to {}",
                        op.as_str()
                    )));
                }
                _ => {}
            }
            if params.op.takes_value() && params.value.is_none() {
                return Err(Error::invalid_args(format!(
                    "the {} action needs --value",
                    params.op.as_str()
                )));
            }
            if let ActTarget::Point { point } = &target {
                resolved["at_window"] = json!({"x": point.x, "y": point.y});
                resolved["window"] = json!(point.window);
            }
            if let Some(to) = &to {
                resolved["to_window"] = json!({"x": to.x, "y": to.y});
            }
            let element = match &target {
                ActTarget::Element { element } => Some(*element),
                ActTarget::Point { .. } => None,
            };
            let fingerprint = if by_fingerprint {
                let fp_started = Instant::now();
                let fp = session
                    .fingerprint(generation, element)
                    .await
                    .map_err(|error| fingerprint_error(error, false))?;
                timing.pre_fingerprint_ms = fp_started.elapsed().as_millis() as u64;
                fp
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
                fields: &mut fields,
                delivery: &mut delivery,
                request_id: params.request_id.as_ref(),
                expect: params.expect.clone(),
                op: json!(params.op),
                generation,
                dispatch_requested_at: &dispatch_requested_at,
            });
            let adapter_started = Instant::now();
            let mut outcome = session
                .adapter
                .act(ActRequest {
                    session: session.context.clone(),
                    state: session.state.clone(),
                    generation,
                    target,
                    op: params.op,
                    value: params.value.clone(),
                    focus_policy: policy,
                    to: to.map(|p| WindowPoint { x: p.x, y: p.y }),
                    scroll: params.scroll,
                    input,
                    fallback: !params.no_fallback,
                    observe_effect: by_fingerprint,
                })
                .await?;
            timing.adapter_ms = adapter_started.elapsed().as_millis() as u64;
            delivery["status"] = json!("adapter_returned");
            delivery["adapter_returned_at"] = json!(now());
            delivery["adapter_returned_mono_ms"] = json!(qracer_core::adapter::monotonic_ms());
            if !outcome.detail.is_object() {
                outcome.detail = json!({"adapter_detail": outcome.detail});
            }
            outcome.detail["delivery"] = delivery.clone();
            fields.input_class = Some(outcome.input_class);
            fields.input_path = Some(outcome.input_path.unwrap_or(
                if outcome.input_class == InputClass::Semantic {
                    InputMode::Semantic
                } else {
                    InputMode::Human
                },
            ));
            if outcome.fallback_reason.is_some() {
                fields.fallback_reason = outcome.fallback_reason.clone();
            }
            fields.foreground_switched = Some(outcome.foreground_switched);
            fields.focus_change_observed = outcome.focus_change_observed;
            fields.verification = outcome.verification.as_ref().map(|v| json!(v));
            fields.detail = Some(outcome.detail.clone()).filter(|d| !d.is_null());
            if let Some(state) = &outcome.state {
                session.apply_state(state.clone());
            }
            check_outcome(&declared, policy, &outcome)?;
            if let Some(pending) = session.pending_action.as_mut() {
                pending.fields = fields.clone();
            }
            if let Some(before) = &fingerprint {
                let stale = outcome.detail["stale"] == true;
                let adapter_confirmed = outcome
                    .verification
                    .as_ref()
                    .filter(|v| !stale && v.effect == Some(Effect::Changed))
                    .map(|v| {
                        let basis = if v.effect_basis.is_empty() {
                            vec!["adapter_effect".to_owned()]
                        } else {
                            v.effect_basis.clone()
                        };
                        (Effect::Changed, basis)
                    });
                if let Some((effect, basis)) = adapter_confirmed {
                    let waited = outcome.detail["effect_latency_ms"]
                        .as_u64()
                        .unwrap_or_else(|| dispatched.elapsed().as_millis() as u64);
                    if let Some(verification) = fields.verification.as_mut() {
                        verification["effect"] = json!(effect);
                        verification["effect_basis"] = json!(basis);
                        verification["effect_window_ms"] = json!(waited);
                    } else {
                        fields.verification = Some(json!({
                            "effect": effect,
                            "effect_basis": basis,
                            "effect_window_ms": waited,
                        }));
                    }
                    outcome.detail["effect_timing"] = json!({
                        "dispatch_requested_at": dispatch_requested_at,
                        "first_confirmation_at": now(),
                        "latency_upper_bound_ms": dispatched.elapsed().as_millis(),
                        "basis": basis,
                        "deduplicated": true,
                    });
                    observed_effect = Some((effect, basis));
                } else {
                    let post_fp_started = Instant::now();
                    observed_effect = Some(
                        session
                            .compare_fingerprint(
                                Compare {
                                    before,
                                    generation,
                                    element,
                                    within,
                                    dispatch_requested_at: &dispatch_requested_at,
                                    dispatched,
                                },
                                &mut fields,
                                &mut outcome.detail,
                            )
                            .await?,
                    );
                    timing.post_fingerprint_ms = post_fp_started.elapsed().as_millis() as u64;
                }
            }
            fields.detail = Some(outcome.detail.clone()).filter(|d| !d.is_null());
            Ok((outcome, within))
        }
        .await;
        if requested_input == InputMode::Human
            && fields.input_path == Some(InputMode::Semantic)
            && result.is_ok()
        {
            let reason = fields
                .fallback_reason
                .clone()
                .unwrap_or_else(|| "adapter_semantic".to_owned());
            session.warnings.push(
                Warning::new(
                    WarningCode::SemanticFallback,
                    format!(
                        "{} ran as an accessibility action, not as mouse and keyboard input",
                        params.op.as_str()
                    ),
                )
                .with_reason(reason)
                .with_hint("pass --no-fallback to fail instead; report the step as semantic"),
            );
        }
        let input_path = fields.input_path;
        let fallback_reason = fields.fallback_reason.clone();
        let action_privacy = fields.privacy.clone();
        let act_step = session.step("act", request, ts_start, &result, fields);
        let (outcome, within) = match result {
            Ok(done) => done,
            Err(error) => {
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
                scene: params.scene.as_ref(),
                privacy: action_privacy.as_ref(),
                request: &action_request,
                step_started,
                timing,
            })
            .await;
        Ok(ActReply {
            session: params.session,
            op: params.op,
            input_class: outcome.input_class,
            foreground_switched: outcome.foreground_switched,
            focus_change_observed: outcome.focus_change_observed,
            detail: concluded.detail,
            generation: session.observation.generation(),
            element_ref: params.element_ref,
            at: params.at,
            to: params.to,
            resolved,
            expect: concluded.expect,
            verification: concluded.verification,
            seq: concluded.seq,
            require_effect: params.require_effect,
            input_path,
            fallback_reason,
            warnings: session.take_warnings(),
        })
    }
}

/// The delivery record of an action before it is sent.
pub(super) fn delivery_record(request_id: Option<&String>, ts_start: &str) -> Value {
    json!({"request_id": request_id, "dispatch_invoked": false, "status": "not_dispatched", "requested_at": ts_start, "requested_mono_ms":qracer_core::adapter::monotonic_ms(), "retry": "observe_only_after_dispatch"})
}

/// What an action is about to send, for [`Session::begin_dispatch`].
pub(super) struct Dispatch<'a> {
    pub request: &'a Value,
    pub ts_start: &'a str,
    pub fields: &'a mut StepFields,
    pub delivery: &'a mut Value,
    pub request_id: Option<&'a String>,
    pub expect: Option<Expectation>,
    pub op: Value,
    pub generation: u64,
    pub dispatch_requested_at: &'a str,
}

/// The fingerprint before an action and when the action was handed to the
/// adapter, for [`Session::compare_fingerprint`].
pub(super) struct Compare<'a> {
    pub before: &'a Value,
    pub generation: u64,
    pub element: Option<u32>,
    pub within: Option<Duration>,
    pub dispatch_requested_at: &'a str,
    pub dispatched: Instant,
}

/// Monotonic phase durations collected during one `act` or `act_batch`.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ActTiming {
    pub pre_dispatch_ms: u64,
    pub pre_fingerprint_ms: u64,
    pub adapter_ms: u64,
    pub post_fingerprint_ms: u64,
    pub expect_settle_ms: u64,
}

impl ActTiming {
    pub(super) fn to_value(self, total_ms: u64, adapter_breakdown: Option<&Value>) -> Value {
        let mut timing = json!({
            "total": total_ms,
            "pre_dispatch": self.pre_dispatch_ms,
            "pre_fingerprint": self.pre_fingerprint_ms,
            "adapter": self.adapter_ms,
            "post_fingerprint": self.post_fingerprint_ms,
            "expect_settle": self.expect_settle_ms,
        });
        if let Some(breakdown) = adapter_breakdown.filter(|v| v.is_object()) {
            timing["adapter_breakdown"] = breakdown.clone();
        }
        timing
    }
}

/// A failed action, for [`Session::fail_action`].
pub(super) struct Failed<'a> {
    pub session: &'a SessionId,
    pub request_id: Option<&'a String>,
    pub delivery: Value,
    pub dispatch_invoked: bool,
    pub privacy: Option<&'a StepPrivacy>,
    pub request: &'a Value,
    pub step_started: Instant,
    pub timing: ActTiming,
}

/// What an action that returned is judged by, for
/// [`Session::conclude_action`].
pub(super) struct Conclusion<'a> {
    pub act_step: StepRecord,
    pub expect: Option<&'a Expectation>,
    pub require_effect: bool,
    pub within: Option<Duration>,
    pub before_tree: Option<&'a Node>,
    pub adapter_verdict: Option<Verification>,
    pub stale: bool,
    pub observed_effect: Option<(Effect, Vec<String>)>,
    pub scene: Option<&'a qracer_core::protocol::SceneMark>,
    pub privacy: Option<&'a StepPrivacy>,
    pub request: &'a Value,
    pub step_started: Instant,
    pub timing: ActTiming,
}

pub(super) struct Concluded {
    pub detail: Value,
    pub verification: Value,
    pub expect: Option<ConditionReply>,
    pub seq: u64,
}

impl Session {
    /// Refuses a malformed request ID before anything is sent, and one this
    /// session already sent, so the same request never goes out twice.
    pub(super) fn check_request_id(
        &self,
        request_id: Option<&String>,
        session: &SessionId,
    ) -> Result<()> {
        let Some(request_id) = request_id else {
            return Ok(());
        };
        if request_id.is_empty()
            || request_id.len() > 128
            || !request_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        {
            return Err(Error::invalid_args(
                "request-id must contain 1 to 128 ASCII letters, digits, hyphens, underscores or dots",
            ).before_dispatch());
        }
        if let Some(previous_seq) = self.submitted_requests.get(request_id) {
            return Err(Error::adapter_failed("this request was already submitted; observe its result without resending")
                .with_details(json!({"reason": "duplicate_request", "request_id": request_id, "previous_seq": previous_seq, "action_dispatched": null, "retry": "observe_only", "session": session})));
        }
        Ok(())
    }

    /// Marks the action as handed to the adapter: its sequence, request ID
    /// and expectation are reserved, and a recording notes the dispatch.
    pub(super) fn begin_dispatch(&mut self, dispatch: Dispatch<'_>) {
        dispatch.delivery["dispatch_invoked"] = json!(true);
        dispatch.delivery["status"] = json!("unconfirmed");
        dispatch.delivery["dispatch_requested_at"] = json!(dispatch.dispatch_requested_at);
        dispatch.delivery["dispatch_requested_mono_ms"] =
            json!(qracer_core::adapter::monotonic_ms());
        dispatch.fields.detail = Some(json!({"delivery": dispatch.delivery}));
        let seq = self.bundle.next_seq();
        self.pending_action = Some(PendingAction {
            seq,
            request: dispatch.request.clone(),
            ts_start: dispatch.ts_start.to_owned(),
            fields: dispatch.fields.clone(),
        });
        if let Some(request_id) = dispatch.request_id {
            self.submitted_requests.insert(request_id.clone(), seq);
        }
        self.action_expectations.insert(seq, dispatch.expect);
        if let Some(recording) = &self.recording {
            let scene = dispatch_scene(
                dispatch.request,
                dispatch.fields.privacy.as_ref(),
                self.bundle.storage_protection(),
            );
            recording.event(json!({"kind":"dispatch", "seq":seq, "op":dispatch.op, "scene":scene, "generation":dispatch.generation}));
        }
    }

    /// Compares the fingerprint read before the action with the target now,
    /// and records the effect in `fields` and its timing in `detail`.
    pub(super) async fn compare_fingerprint(
        &self,
        compare: Compare<'_>,
        fields: &mut StepFields,
        detail: &mut Value,
    ) -> Result<(Effect, Vec<String>)> {
        let window = compare
            .within
            .unwrap_or(Duration::from_millis(FINGERPRINT_WINDOW_MS));
        let (effect, basis, waited) = self
            .fingerprint_effect(compare.before, compare.generation, compare.element, window)
            .await
            .map_err(|error| fingerprint_error(error, true))?;
        if let Some(verification) = fields.verification.as_mut() {
            verification["effect"] = json!(effect);
            verification["effect_basis"] = json!(basis);
        } else {
            fields.verification = Some(json!({"effect": effect, "effect_basis": basis}));
        }
        if let Some(verification) = fields.verification.as_mut() {
            verification["effect_window_ms"] = json!(waited);
        }
        if effect == Effect::Changed {
            if !detail.is_object() {
                *detail = json!({"adapter_detail": detail});
            }
            detail["effect_timing"] = json!({
                "dispatch_requested_at": compare.dispatch_requested_at,
                "first_confirmation_at": now(),
                "latency_upper_bound_ms": compare.dispatched.elapsed().as_millis(),
                "basis": basis,
            });
        }
        Ok((effect, basis))
    }

    /// Stores a failed action and returns its error: whether it was
    /// dispatched, whether it may be retried, and nothing of a secret value.
    pub(super) fn fail_action(
        &mut self,
        mut act_step: StepRecord,
        mut error: Error,
        failed: Failed<'_>,
    ) -> Error {
        let mut delivery = failed.delivery;
        delivery["completed_at"] = json!(now());
        delivery["completed_mono_ms"] = json!(qracer_core::adapter::monotonic_ms());
        let mut detail = act_step.detail.take().unwrap_or_else(|| json!({}));
        detail["delivery"] = delivery.clone();
        let timing = failed
            .timing
            .to_value(failed.step_started.elapsed().as_millis() as u64, None);
        detail["timing_ms"] = timing.clone();
        act_step.detail = Some(detail);
        if !error.details.is_object() {
            error.details = json!({"adapter_details": error.details});
        }
        error.details["delivery"] = delivery.clone();
        error.details["timing_ms"] = timing;
        error.details["seq"] = json!(act_step.seq);
        error.details["session"] = json!(failed.session);
        error.details["request_id"] = json!(failed.request_id);
        if error.details.get("action_dispatched").is_none() {
            error.details["action_dispatched"] = if delivery["status"] == "adapter_returned" {
                json!(true)
            } else if failed.dispatch_invoked {
                Value::Null
            } else {
                json!(false)
            };
        }
        let definitely_not_dispatched = error.details["action_dispatched"] == false;
        if definitely_not_dispatched {
            if let Some(request_id) = failed.request_id {
                self.submitted_requests.remove(request_id);
            }
            delivery["status"] = json!("not_dispatched");
            error.details["delivery"] = delivery.clone();
            act_step.detail.as_mut().unwrap()["delivery"] = delivery.clone();
        }
        error.details["retry"] = json!(if failed.dispatch_invoked && !definitely_not_dispatched {
            "observe_only"
        } else {
            "correct_request_before_dispatch"
        });
        act_step.result = StepResult::failed(error.clone());
        act_step.verification = None;
        self.pending_action = None;
        self.write(act_step);
        if let Some(privacy) = failed.privacy {
            qracer_core::privacy::withhold_from_action_error(failed.request, privacy, &mut error);
        }
        error
    }

    /// Judges an action that returned (its expectation, the tree or the
    /// fingerprint) and stores it with the check that followed it.
    pub(super) async fn conclude_action(&mut self, c: Conclusion<'_>) -> Concluded {
        let Conclusion {
            mut act_step,
            expect,
            require_effect,
            within,
            before_tree,
            adapter_verdict,
            stale,
            observed_effect,
            scene,
            privacy,
            request,
            step_started,
            mut timing,
        } = c;
        let mut condition_observed_mono_ms = None;
        let (verification, expect, follow_up) = match expect {
            Some(expectation) => {
                let expect_started = Instant::now();
                let (value, after, step) = self
                    .expect(expectation, within.unwrap_or_default(), "expect")
                    .await;
                timing.expect_settle_ms = expect_started.elapsed().as_millis() as u64;
                condition_observed_mono_ms = Some(qracer_core::adapter::monotonic_ms());
                let met = value.met;
                let changed = changed(before_tree, after.as_ref());
                let (effect, basis) = effect_of_tree(changed);
                let mut verification = Verification::combine(adapter_verdict, changed, met)
                    .with_effect(effect, basis, stale);
                if value.error.is_some() {
                    verification.verdict = Verdict::Unknown;
                    verification.basis = vec!["condition_unobserved".to_owned()];
                    verification.effect = Some(Effect::Unknown);
                }
                (verification, Some(value), Some(step))
            }
            None if require_effect
                && adapter_verdict
                    .as_ref()
                    .is_none_or(|v| v.verdict != Verdict::Verified) =>
            {
                let expect_started = Instant::now();
                let window = within.unwrap_or(Duration::from_millis(EFFECT_WINDOW_MS));
                let (after, step) = self.effect(before_tree, window).await;
                timing.expect_settle_ms = expect_started.elapsed().as_millis() as u64;
                let changed = changed(before_tree, after.as_ref());
                let (effect, basis) = effect_of_tree(changed);
                let verification = Verification::combine(adapter_verdict, changed, None)
                    .with_effect(effect, basis, stale);
                (verification, None, Some(step))
            }
            None => {
                let (effect, basis) =
                    observed_effect.unwrap_or_else(|| (Effect::Unknown, Vec::new()));
                let verification = Verification::combine(adapter_verdict, None, None)
                    .with_effect(effect, basis, stale);
                (verification, None, None)
            }
        };
        let mut recorded = with_extra_fields(json!(verification), act_step.verification.take());
        if let Some(step) = &follow_up
            && step.op == "effect"
        {
            recorded["settle"] = step.request["settle"].clone();
        }
        act_step.verification = Some(recorded.clone());
        act_step.ts_end = now();
        let mut action_detail = act_step.detail.take().unwrap_or_else(|| json!({}));
        action_detail["delivery"]["completed_at"] = json!(act_step.ts_end);
        action_detail["delivery"]["completed_mono_ms"] =
            json!(qracer_core::adapter::monotonic_ms());
        action_detail["delivery"]["condition_status"] =
            json!(match expect.as_ref().and_then(|condition| condition.met) {
                Some(true) => "met",
                Some(false) => "not_met",
                None => "unverified",
            });
        if let Some(condition) = &expect {
            action_detail["delivery"]["condition_observed_at"] = json!(condition.observed_at);
            if let Some(mono) = condition_observed_mono_ms {
                action_detail["delivery"]["condition_observed_mono_ms"] = json!(mono);
            }
        }
        let breakdown = action_detail.get("adapter_timing_ms").cloned();
        action_detail["timing_ms"] = timing.to_value(
            step_started.elapsed().as_millis() as u64,
            breakdown.as_ref(),
        );
        act_step.detail = Some(action_detail);
        let seq = act_step.seq;
        let mut detail = act_step.detail.clone().unwrap_or_default();
        if privacy.is_some_and(|p| p.secret_target()) {
            qracer_core::privacy::withhold_from_reply(request, &mut detail, &mut recorded);
        }
        self.pending_action = None;
        self.write(act_step);
        if let Some(mut step) = follow_up {
            if let Some(scene) = scene {
                step.request["scene"] = json!(scene);
            }
            if let Some(privacy) = privacy {
                qracer_core::privacy::follow_action(&mut step, request, privacy);
            }
            self.write(step);
        }
        Concluded {
            detail,
            verification: recorded,
            expect,
            seq,
        }
    }
}

/// The `scene` of an action's request for the recording's `dispatch` event,
/// written before the step: withheld by the same rules as the step will be
/// stored under (its own reasons and the session's protection), so the
/// timeline keeps nothing of a scene the evidence withholds.
pub(super) fn dispatch_scene(
    request: &Value,
    privacy: Option<&StepPrivacy>,
    protection: std::collections::BTreeSet<PrivacyReason>,
) -> Value {
    let mut privacy = privacy.cloned().unwrap_or_default();
    privacy.reasons.extend(protection);
    qracer_core::privacy::sanitize_request(request, &privacy)
        .get("scene")
        .cloned()
        .unwrap_or(Value::Null)
}

/// Privacy of an action on `target`: a secret element makes it sensitive,
/// and a value sent to an element that cannot be classified (a screenshot
/// point, or an element missing from the last tree) is treated as a secret.
/// `privacy` with the reasons of the protected interval an action is sent
/// under.
pub(super) fn with_interval(
    privacy: Option<StepPrivacy>,
    interval: &std::collections::BTreeSet<PrivacyReason>,
) -> Option<StepPrivacy> {
    if interval.is_empty() {
        return privacy;
    }
    let mut privacy = privacy.unwrap_or_default();
    privacy.reasons.extend(interval.iter().copied());
    Some(privacy)
}

pub(super) fn target_privacy(
    session: &Session,
    generation: u64,
    target: &ActTarget,
    sends_value: bool,
) -> Option<StepPrivacy> {
    let sensitive = match target {
        ActTarget::Element { element } => session
            .last_tree
            .as_ref()
            .filter(|(tree_generation, _)| *tree_generation == generation)
            .and_then(|(_, root)| root.find(*element))
            .map(qracer_core::privacy::is_sensitive),
        ActTarget::Point { .. } => None,
    };
    match sensitive {
        Some(true) => Some(StepPrivacy::of(PrivacyReason::SensitiveTarget)),
        Some(false) => None,
        None if sends_value => Some(StepPrivacy::of(PrivacyReason::TargetUnverified)),
        None => None,
    }
}

/// The path a request on `requested` takes before the adapter is called:
/// an action without any human route runs semantically (and says why), or
/// fails when fallback is off.
pub(super) fn input_route(
    capabilities: &Capabilities,
    op: ActionOp,
    requested: InputMode,
    no_fallback: bool,
) -> Result<(InputMode, Option<String>)> {
    let human_route = capabilities
        .actions
        .get(&op)
        .is_some_and(|c| c.human.is_some() || c.input_class != InputClass::Semantic);
    match requested {
        InputMode::Semantic => Ok((InputMode::Semantic, None)),
        InputMode::Human if human_route => Ok((InputMode::Human, None)),
        InputMode::Human if no_fallback => Err(Error::new(
            ErrorCode::Unsupported,
            format!(
                "the {} action has no mouse or keyboard route on this adapter, and --no-fallback is set",
                op.as_str()
            ),
        )
        .with_details(json!({"reason": "no_human_path", "op": op}))),
        InputMode::Human => Ok((InputMode::Semantic, Some("no_human_path".to_owned()))),
    }
}

pub(super) fn fingerprint_error(mut error: Error, dispatched: bool) -> Error {
    error.details["action_dispatched"] = json!(dispatched);
    error.details["phase"] = json!(if dispatched {
        "post_action_fingerprint"
    } else {
        "pre_action_fingerprint"
    });
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use qracer_core::adapter::{ActOutcome, CleanupOutcome, PrepareOutcome, Shot, Snapshot};
    use qracer_core::fake_adapter::{BUTTON_NEW, FakeAdapter, TEXTBOX_TITLE};
    use qracer_core::protocol::AdapterSpec;

    struct PostGuardFailingAdapter;

    #[async_trait::async_trait]
    impl Adapter for PostGuardFailingAdapter {
        fn describe(&self) -> AdapterInfo {
            FakeAdapter.describe()
        }
        async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome> {
            FakeAdapter.prepare(req).await
        }
        async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot> {
            FakeAdapter.snapshot(req).await
        }
        async fn act(&self, req: ActRequest) -> Result<ActOutcome> {
            if req.op == ActionOp::SetValue {
                let value = req.value.clone().unwrap_or_default();
                return Err(Error::adapter_failed(
                    "set-value: the target window rose above the owner's frontmost window",
                )
                .with_details(json!({
                    "reason": "window_raised",
                    "action_dispatched": true,
                    "phase": "post_action_guard",
                    "retry": "observe_only",
                    "guard": {
                        "frontmost": {"before": 3, "after": 3},
                        "key_focus": {"before": 3, "after": 3},
                        "pointer_moved_px": 0.0,
                        "global_input_events": 0,
                        "input_watch": "mouse_and_keyboard",
                        "input_watch_covers_op": true,
                        "window_raised": true,
                        "window_order": {
                            "overtaken_frontmost_windows": [300],
                            "raised_target_windows": [700]
                        }
                    },
                    "detail": {
                        "cleared_by": "end_then_select_to_start",
                        "value_after": {"redacted": true, "chars": value.chars().count()},
                        "set_focus_guard": {"window_raised": true}
                    }
                })));
            }
            FakeAdapter.act(req).await
        }
        async fn screenshot(&self, req: ShotRequest) -> Result<Shot> {
            FakeAdapter.screenshot(req).await
        }
        async fn cleanup(&self, req: CleanupRequest) -> Result<CleanupOutcome> {
            FakeAdapter.cleanup(req).await
        }
    }

    #[tokio::test]
    async fn post_action_guard_error_preserves_dispatch_and_withholds_secret_text() {
        let temp = tempfile::tempdir().unwrap();
        let mut registry = AdapterRegistry::new();
        registry.register_shared("fake", Arc::new(PostGuardFailingAdapter));
        let table = SessionTable::new(registry, temp.path().to_owned());

        let secret = "SUPER-SECRET-GUARD-77";
        for (secure, target) in [
            (false, json!({"app": "plain"})),
            (true, json!({"app": "secure", "secure_title": true})),
        ] {
            let prepared = table
                .prepare(PrepareParams {
                    checks: None,
                    feature_map: None,
                    adapter: AdapterSpec {
                        name: "fake".into(),
                        kind: "fake".into(),
                        config: json!({}),
                    },
                    target,
                    feature_id: None,
                    scene_id: None,
                    evidence_dir: None,
                    wait_for_app_ms: None,
                    defaults: None,
                    link_session: None,
                    sandbox: None,
                    sandbox_up: None,
                })
                .await
                .unwrap();
            let session = prepared.session;
            table
                .snapshot(SnapshotParams {
                    session: session.clone(),
                    max_nodes: None,
                    depth: None,
                    diff: false,
                    scope: None,
                    scene: None,
                })
                .await
                .unwrap();
            table
                .act(ActParams {
                    element_ref: Some(format!("@1:e{BUTTON_NEW}")),
                    op: ActionOp::Press,
                    ..act_params(session.clone())
                })
                .await
                .unwrap();
            let snap = table
                .snapshot(SnapshotParams {
                    session: session.clone(),
                    max_nodes: None,
                    depth: None,
                    diff: false,
                    scope: None,
                    scene: None,
                })
                .await
                .unwrap();
            let error = table
                .act(ActParams {
                    element_ref: Some(format!("@{}:e{TEXTBOX_TITLE}", snap.generation)),
                    op: ActionOp::SetValue,
                    value: Some(secret.into()),
                    ..act_params(session.clone())
                })
                .await
                .unwrap_err();

            assert_eq!(error.details["reason"], "window_raised");
            assert_eq!(error.details["action_dispatched"], true);
            assert_eq!(error.details["phase"], "post_action_guard");
            assert_eq!(error.details["retry"], "observe_only");
            assert_eq!(
                error.details["guard"]["window_raised"], true,
                "guard.window_raised must survive even when secure={secure}: {error:?}"
            );
            assert_eq!(
                error.details["guard"]["window_order"]["raised_target_windows"],
                json!([700]),
                "raised_target_windows must survive even when secure={secure}: {error:?}"
            );
            assert_eq!(
                error.details["detail"]["set_focus_guard"]["window_raised"], true,
                "set_focus_guard must survive even when secure={secure}: {error:?}"
            );
            let err_json = serde_json::to_string(&error).unwrap();
            assert!(
                !err_json.contains(secret),
                "error leaked secret: {err_json}"
            );

            let steps_text =
                std::fs::read_to_string(Path::new(&prepared.evidence_dir).join("steps.jsonl"))
                    .unwrap();
            if secure {
                assert!(
                    !steps_text.contains(secret),
                    "steps.jsonl leaked secret: {steps_text}"
                );
            }
            let steps =
                qracer_core::evidence::read_steps(Path::new(&prepared.evidence_dir)).unwrap();
            let last = steps.last().unwrap();
            let recorded_err = last.result.error.as_ref().unwrap();
            assert_eq!(recorded_err.details["action_dispatched"], true);
            assert_eq!(recorded_err.details["phase"], "post_action_guard");
            assert_eq!(recorded_err.details["retry"], "observe_only");
            assert_eq!(recorded_err.details["guard"]["window_raised"], true);

            table
                .cleanup(CleanupParams {
                    session: Some(session),
                    all: false,
                })
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn all_session_steps_record_identical_monotonic_timing_in_reply_and_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let mut registry = AdapterRegistry::new();
        registry.register_shared("fake", Arc::new(FakeAdapter));
        let table = SessionTable::new(registry, temp.path().to_owned());

        let prepared = table
            .prepare(PrepareParams {
                checks: None,
                feature_map: None,
                adapter: AdapterSpec {
                    name: "fake".into(),
                    kind: "fake".into(),
                    config: json!({}),
                },
                target: json!("demo"),
                feature_id: None,
                scene_id: None,
                evidence_dir: None,
                wait_for_app_ms: None,
                defaults: None,
                link_session: None,
                sandbox: None,
                sandbox_up: None,
            })
            .await
            .unwrap();
        let session = prepared.session.clone();
        assert!(
            prepared
                .timing_ms
                .as_ref()
                .and_then(|t| t["total"].as_u64())
                .is_some(),
            "prepare reply must carry timing_ms.total"
        );

        let snap = table
            .snapshot(SnapshotParams {
                session: session.clone(),
                max_nodes: None,
                depth: None,
                diff: false,
                scope: None,
                scene: None,
            })
            .await
            .unwrap();
        assert!(
            snap.timing_ms
                .as_ref()
                .and_then(|t| t["total"].as_u64())
                .is_some(),
            "snapshot reply must carry timing_ms.total"
        );

        let acted = table
            .act(ActParams {
                element_ref: Some(format!("@1:e{BUTTON_NEW}")),
                op: ActionOp::Press,
                expect: Some(Expectation::from_pairs(&["role=textbox"]).unwrap()),
                ..act_params(session.clone())
            })
            .await
            .unwrap();
        let delivery = &acted.detail["delivery"];
        let req_m = delivery["requested_mono_ms"].as_u64().unwrap();
        let disp_m = delivery["dispatch_requested_mono_ms"].as_u64().unwrap();
        let ret_m = delivery["adapter_returned_mono_ms"].as_u64().unwrap();
        let cond_m = delivery["condition_observed_mono_ms"].as_u64().unwrap();
        let comp_m = delivery["completed_mono_ms"].as_u64().unwrap();
        assert!(req_m <= disp_m && disp_m <= ret_m && ret_m <= cond_m && cond_m <= comp_m);
        assert!(acted.detail["timing_ms"]["total"].as_u64().is_some());
        assert!(acted.detail["timing_ms"]["adapter"].as_u64().is_some());
        assert!(
            acted.detail["timing_ms"]["expect_settle"]
                .as_u64()
                .is_some()
        );

        let waited = table
            .wait(WaitParams {
                session: session.clone(),
                expect: Expectation::from_pairs(&["role=textbox"]).unwrap(),
                within_ms: 100,
                after: None,
                scene: None,
            })
            .await
            .unwrap();
        assert!(
            waited
                .timing_ms
                .as_ref()
                .and_then(|t| t["total"].as_u64())
                .is_some()
        );

        let shot = table
            .shot(ShotParams {
                session: session.clone(),
                element_ref: None,
                allow_system_capture: false,
                scene: None,
            })
            .await
            .unwrap();
        assert!(
            shot.timing_ms
                .as_ref()
                .and_then(|t| t["total"].as_u64())
                .is_some()
        );

        let resumed = table
            .resume(ResumeParams {
                session: session.clone(),
            })
            .await
            .unwrap();
        assert!(
            resumed
                .timing_ms
                .as_ref()
                .and_then(|t| t["total"].as_u64())
                .is_some()
        );

        // Protected interval: timing_ms and delivery.*_mono_ms survive without leaking text.
        table
            .protect(
                serde_json::from_value(json!({"session": session, "action": "start"})).unwrap(),
            )
            .await
            .unwrap();
        let protected_snap = table
            .snapshot(SnapshotParams {
                session: session.clone(),
                max_nodes: None,
                depth: None,
                diff: false,
                scope: None,
                scene: None,
            })
            .await
            .unwrap();
        let protected_act = table
            .act(ActParams {
                element_ref: Some(format!("@{}:e{TEXTBOX_TITLE}", protected_snap.generation)),
                op: ActionOp::SetValue,
                value: Some("PROTECTED-SECRET-XYZ".into()),
                ..act_params(session.clone())
            })
            .await
            .unwrap();
        assert!(
            protected_act.detail["timing_ms"]["total"]
                .as_u64()
                .is_some()
        );

        let cleaned = table
            .cleanup(CleanupParams {
                session: Some(session),
                all: false,
            })
            .await
            .unwrap();
        assert!(
            cleaned.sessions[0]
                .timing_ms
                .as_ref()
                .and_then(|t| t["total"].as_u64())
                .is_some()
        );

        // Verify 100% reply <-> steps.jsonl parity for timing_ms across all step types.
        let steps = qracer_core::evidence::read_steps(Path::new(&prepared.evidence_dir)).unwrap();
        let find_op = |op: &str| steps.iter().find(|s| s.op == op).unwrap();
        assert_eq!(
            prepared.timing_ms.as_ref(),
            find_op("prepare")
                .detail
                .as_ref()
                .and_then(|d| d.get("timing_ms"))
        );
        assert_eq!(
            snap.timing_ms.as_ref(),
            find_op("snapshot")
                .detail
                .as_ref()
                .and_then(|d| d.get("timing_ms"))
        );
        assert_eq!(
            Some(&acted.detail["timing_ms"]),
            find_op("act")
                .detail
                .as_ref()
                .and_then(|d| d.get("timing_ms"))
        );
        assert_eq!(
            waited.timing_ms.as_ref(),
            find_op("wait")
                .detail
                .as_ref()
                .and_then(|d| d.get("timing_ms"))
        );
        assert_eq!(
            shot.timing_ms.as_ref(),
            find_op("shot")
                .detail
                .as_ref()
                .and_then(|d| d.get("timing_ms"))
        );
        assert_eq!(
            resumed.timing_ms.as_ref(),
            find_op("resume")
                .detail
                .as_ref()
                .and_then(|d| d.get("timing_ms"))
        );
        assert_eq!(
            cleaned.sessions[0].timing_ms.as_ref(),
            find_op("cleanup")
                .detail
                .as_ref()
                .and_then(|d| d.get("timing_ms"))
        );
        // Protected act step kept numeric timing and mono timestamps while hiding secret text.
        let protected_step = steps.iter().rev().find(|s| s.op == "act").unwrap();
        let protected_detail = protected_step.detail.as_ref().unwrap();
        assert!(protected_detail["timing_ms"]["total"].as_u64().is_some());
        assert!(
            protected_detail["delivery"]["dispatch_requested_mono_ms"]
                .as_u64()
                .is_some()
        );
        assert!(
            protected_detail["delivery"]["completed_mono_ms"]
                .as_u64()
                .is_some()
        );
        let raw_steps =
            std::fs::read_to_string(Path::new(&prepared.evidence_dir).join("steps.jsonl")).unwrap();
        assert!(!raw_steps.contains("PROTECTED-SECRET-XYZ"));
    }
}
