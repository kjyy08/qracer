//! `act_batch`: the entries of a batch sent back to back. The process,
//! occlusion and pause checks run once before the first entry; the focus
//! guard and the look for a person's input once after the last. Between
//! entries there is nothing but the requested pauses; each posted event is
//! still gated, so a person's input stops the batch at once.

use super::*;
use qracer_core::batch::{self, ActBatchOutcome, ActBatchRequest, Deliver, Delivery};

/// How often a pause looks for a person's input.
const PAUSE_SLICE: Duration = Duration::from_millis(25);

/// Runs once after a pause looked and found nobody: where tests put a
/// person's input.
#[cfg(test)]
pub(super) static AFTER_PAUSE_LOOK: std::sync::Mutex<Option<fn()>> = std::sync::Mutex::new(None);

impl MacosAdapter {
    pub(super) async fn batch_on(
        &self,
        live: &mut Live,
        req: &ActBatchRequest,
    ) -> Result<ActBatchOutcome> {
        let stamp = live.app.stamp;
        let mut ops = Vec::new();
        for (index, item) in req.items.iter().enumerate() {
            if let Some(act) = req.act_request(item, req.state.clone()) {
                self.entry_plan(&act)
                    .map_err(|error| at_entry(error, index))?;
                ops.push(act.op);
            }
        }
        Self::check_process(stamp).map_err(Error::before_dispatch)?;
        let mut occlusion = self
            .read_occlusion(live)
            .await
            .map_err(Error::before_dispatch)?;
        let target_window = live
            .bound_window_id
            .or_else(|| live.activation.last_window().map(|w| w.number as u32));
        let before = self.reading(stamp.pid, target_window).await;
        if self.watch_person(before.frontmost).await.is_some() {
            live.changes.invalidate();
            self.release_steady_activation(live).await;
        }
        if let Some(refused) = intervention::with(self.key, |t| t.refuse_act()) {
            refused.map_err(Error::before_dispatch)?;
        }
        self.wake_covered(live, &occlusion);
        let _invalidate = InvalidateAfter(live.changes);
        let was_steady_flutter =
            live.toolkit == Toolkit::Flutter && live.activation.steady().is_some();
        let batch_started = Instant::now();
        let baseline = WindowOrderBaseline {
            reading: before.clone(),
            started: batch_started,
        };
        let mut sequence = Sequence {
            adapter: self,
            live,
            covered_flutter: occlusion.covered_flutter(),
            baseline,
        };
        let run_result = batch::run_sequence(req, &mut sequence).await;
        let count = req.items.len();
        let mut outcome = match run_result {
            Ok(outcome) => outcome,
            Err(mut error) => {
                let dispatched = error.details["dispatched_count"].as_u64().unwrap_or(0) > 0
                    || error.details["action_dispatched"] == true;
                let already_intervention = error.details["reason"]
                    .as_str()
                    .is_some_and(|r| r.starts_with("user_intervention"));
                if already_intervention {
                    self.release_steady_activation(live).await;
                } else if dispatched {
                    let already_steady_flutter = policy::is_already_steady_flutter(
                        live.toolkit,
                        was_steady_flutter,
                        live.activation.steady().is_some(),
                    );
                    let settle = policy::effective_focus_settle(
                        self.config.focus_settle_ms,
                        InputClass::TargetedInput,
                        already_steady_flutter,
                    );
                    if !settle.is_zero() {
                        tokio::time::sleep(settle).await;
                    }
                    let target_window_after = live
                        .bound_window_id
                        .or_else(|| live.activation.last_window().map(|w| w.number as u32))
                        .or(target_window);
                    let after = self.reading(stamp.pid, target_window_after).await;
                    let after_settle = json!(policy::WindowOrderSample::from_reading(
                        "after_settle",
                        None,
                        batch_started.elapsed().as_millis() as u64,
                        stamp.pid,
                        &before,
                        &after,
                    ));
                    append_batch_error_after_settle(&mut error.details, after_settle);
                    if self.watch_person(after.frontmost).await.is_some() {
                        self.release_steady_activation(live).await;
                    }
                    let paused =
                        intervention::with(self.key, |t| t.paused().map(|p| p.evidence.clone()));
                    if paused.flatten().is_none() {
                        let disturbance =
                            policy::disturbance(stamp.pid, &before, &after, guard::coverage())
                                .for_ops(&ops);
                        error.details["guard"] = disturbance.evidence.clone();
                        let mut partial_detail =
                            error.details.get("detail").cloned().unwrap_or(Value::Null);
                        if let Some(samples) = error.details.get("window_order_samples") {
                            if !partial_detail.is_object() {
                                partial_detail = json!({});
                            }
                            if partial_detail.get("window_order_samples").is_none() {
                                partial_detail["window_order_samples"] = samples.clone();
                            }
                        }
                        let batch_detail = json!({
                            "guard": disturbance.evidence,
                            "partial_detail": partial_detail,
                        });
                        if let Err(guard_error) = disturbance.check_after_batch_dispatch(
                            ops[0],
                            batch_detail,
                            Some(&error),
                        ) {
                            self.note(json!({
                                "focus_guard": disturbance.evidence,
                                "op": "batch",
                                "after_error": error.details["reason"],
                            }));
                            return Err(guard_error);
                        }
                    }
                }
                return Err(error);
            }
        };
        let max_class = outcome
            .steps
            .iter()
            .filter_map(|s| s.input_class)
            .max()
            .unwrap_or(InputClass::Semantic);
        let already_steady_flutter = policy::is_already_steady_flutter(
            live.toolkit,
            was_steady_flutter,
            live.activation.steady().is_some(),
        );
        let settle = policy::effective_focus_settle(
            self.config.focus_settle_ms,
            max_class,
            already_steady_flutter,
        );
        tokio::join!(
            tokio::time::sleep(settle),
            self.prove_drawing(live, &mut occlusion)
        );
        self.note_occlusion(&occlusion);
        let stale = occlusion.stale();
        let target_window_after = live
            .bound_window_id
            .or_else(|| live.activation.last_window().map(|w| w.number as u32))
            .or(target_window);
        let after = self.reading(stamp.pid, target_window_after).await;
        if let Some(samples) = outcome.steps.iter_mut().rev().find_map(|step| {
            step.detail
                .get_mut("window_order_samples")
                .and_then(Value::as_array_mut)
        }) {
            samples.push(json!(policy::WindowOrderSample::from_reading(
                "after_settle",
                None,
                batch_started.elapsed().as_millis() as u64,
                stamp.pid,
                &before,
                &after,
            )));
        }
        if self.watch_person(after.frontmost).await.is_some() {
            self.release_steady_activation(live).await;
        }
        let paused = intervention::with(self.key, |t| t.paused().map(|p| p.evidence.clone()));
        if let Some(evidence) = paused.flatten() {
            let error = intervention::after_action_error(&evidence);
            return Err(batch::interrupted(error, &outcome.steps, count, count));
        }
        let disturbance =
            policy::disturbance(stamp.pid, &before, &after, guard::coverage()).for_ops(&ops);
        let mut batch_detail = json!({
            "guard": disturbance.evidence,
            "steps": outcome
                .steps
                .iter()
                .map(qracer_core::batch::BatchStep::facts)
                .collect::<Vec<_>>(),
        });
        if stale {
            batch_detail["stale"] = json!(true);
        }
        if let Err(error) = disturbance.check_after_batch_dispatch(ops[0], batch_detail, None) {
            self.note(json!({"focus_guard": disturbance.evidence, "op": "batch"}));
            return Err(batch::interrupted(error, &outcome.steps, count, count));
        }
        let mut verification = Verification::unknown();
        verification.global_input_events = disturbance.global_events;
        verification.focus_changed = match (before.frontmost, after.frontmost) {
            (Some(b), Some(a)) => Some(b != a),
            _ => None,
        };
        outcome.detail = json!({"guard": disturbance.evidence});
        if stale {
            outcome.detail["stale"] = json!(true);
        }
        if let Some(frame) = &occlusion.drawn_frame {
            outcome.detail["drawn_frame"] = frame.clone();
        }
        outcome.foreground_switched |= disturbance.front_switched;
        outcome.focus_change_observed = verification.focus_changed;
        outcome.verification = Some(verification);
        Ok(outcome)
    }

    /// Waits `pause`, stopping as soon as a person uses the app and immediately
    /// releasing any held steady synthetic activation.
    async fn pause_watching(&self, live: &Live, pause: Duration) -> Result<()> {
        let end = Instant::now() + pause;
        loop {
            if self.watch_person(None).await.is_some() {
                self.release_steady_activation(live).await;
            }
            let paused = intervention::with(self.key, |t| t.paused().map(|p| p.evidence.clone()));
            if let Some(evidence) = paused.flatten() {
                self.release_steady_activation(live).await;
                let mut error = intervention::interrupted_error(&evidence);
                error.details["action_dispatched"] = json!(false);
                return Err(error);
            }
            let now = Instant::now();
            if now >= end {
                return Ok(());
            }
            #[cfg(test)]
            if let Some(look) = AFTER_PAUSE_LOOK.lock().unwrap().take() {
                look();
            }
            tokio::time::sleep((end - now).min(PAUSE_SLICE)).await;
        }
    }
}

/// A refusal of entry `index`, before anything of the batch was sent.
fn at_entry(error: Error, index: usize) -> Error {
    let mut error = error.before_dispatch();
    error.details["index"] = json!(index);
    error
}

fn append_batch_error_after_settle(details: &mut Value, sample: Value) {
    if let Some(samples) = details
        .get_mut("window_order_samples")
        .and_then(Value::as_array_mut)
    {
        samples.push(sample);
        return;
    }
    if let Some(samples) = details
        .get_mut("detail")
        .and_then(|detail| detail.get_mut("window_order_samples"))
        .and_then(Value::as_array_mut)
    {
        samples.push(sample);
        return;
    }
    if let Some(samples) = details
        .get_mut("steps")
        .and_then(Value::as_array_mut)
        .and_then(|steps| {
            steps.iter_mut().rev().find_map(|step| {
                step.get_mut("detail")
                    .and_then(|detail| detail.get_mut("window_order_samples"))
                    .and_then(Value::as_array_mut)
            })
        })
    {
        samples.push(sample);
    }
}

struct Sequence<'a> {
    adapter: &'a MacosAdapter,
    live: &'a mut Live,
    covered_flutter: bool,
    baseline: WindowOrderBaseline,
}

#[async_trait]
impl Deliver for Sequence<'_> {
    async fn deliver(&mut self, delivery: Delivery) -> Result<Option<ActOutcome>> {
        let req = match delivery {
            Delivery::Wait(pause) => {
                self.adapter.pause_watching(self.live, pause).await?;
                return Ok(None);
            }
            Delivery::Act(req) => *req,
        };
        let plan = self.adapter.entry_plan(&req)?;
        let (detail, path, fallback_reason) = self
            .adapter
            .deliver_entry(
                self.live,
                &req,
                plan,
                self.covered_flutter,
                false,
                Some(self.baseline.clone()),
            )
            .await?;
        Ok(Some(ActOutcome {
            input_class: input_class_of(path, &detail),
            foreground_switched: false,
            focus_change_observed: None,
            detail,
            state: None,
            verification: None,
            input_path: Some(path),
            fallback_reason,
        }))
    }
}
