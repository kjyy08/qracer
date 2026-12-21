//! Aggregates latency, throughput, verdict/effect distribution, safety, and
//! bundle integrity metrics from one or more `steps.jsonl` evidence bundles.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::evidence::{STEPS_FILE, SUMMARY_FILE, StepRecord, Summary, manifest};
use crate::protocol::{Error, Result};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatencyStats {
    pub count: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub p99_ms: u64,
    pub min_ms: u64,
    pub max_ms: u64,
    pub mean_ms: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerdictDistribution {
    pub verified: u64,
    pub not_met: u64,
    pub unchanged: u64,
    pub unknown: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectDistribution {
    pub changed: u64,
    pub no_change: u64,
    pub unknown: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ObservationUncertainStats {
    pub count: u64,
    pub total_condition_checks: u64,
    pub rate: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TpsStats {
    pub act_count: u64,
    pub measured_act_count: u64,
    pub sum_act_ms: u64,
    pub effective_act_tps: f64,
    pub wall_span_ms: u64,
    pub wall_span_tps: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleIntegrityStats {
    pub checked_bundles: u64,
    pub manifest_present_bundles: u64,
    pub manifest_verified_bundles: u64,
    pub manifest_failed_bundles: u64,
    pub missing_artifacts_total: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SafetyStats {
    pub guard_checked_acts: u64,
    pub disturbed_acts: u64,
    pub non_interference_rate: Option<f64>,
    pub partially_observed_acts: u64,
    pub partial_observation_rate: Option<f64>,
    pub focus_disturbed: u64,
    pub window_raised: u64,
    pub pointer_disturbed: u64,
    pub global_input_leaked: u64,
    pub system_capture_indicator_count: u64,
    pub bundle_integrity: BundleIntegrityStats,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvidenceStats {
    pub bundles: u64,
    pub steps_total: u64,
    pub unmeasured_steps: u64,
    pub parse_error_lines: u64,
    pub skipped_bundles: u64,
    pub by_surface: BTreeMap<String, LatencyStats>,
    pub by_op: BTreeMap<String, LatencyStats>,
    pub by_act_op: BTreeMap<String, LatencyStats>,
    pub tps: TpsStats,
    pub verdict_distribution: VerdictDistribution,
    pub effect_distribution: EffectDistribution,
    pub observation_uncertain: ObservationUncertainStats,
    pub safety: SafetyStats,
}

fn discover_bundles(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    if paths.is_empty() {
        return Err(Error::invalid_args(
            "evidence stats needs at least one bundle directory, evidence root, or steps.jsonl path",
        ));
    }
    let mut found = Vec::new();
    for path in paths {
        if !path.exists() {
            return Err(Error::invalid_args(format!(
                "path does not exist: {}",
                path.display()
            )));
        }
        if path.is_file() {
            if path.file_name().and_then(|n| n.to_str()) == Some(STEPS_FILE) {
                if let Some(parent) = path.parent() {
                    found.push(parent.to_path_buf());
                }
            } else {
                return Err(Error::invalid_args(format!(
                    "expected a directory or {STEPS_FILE}, got {}",
                    path.display()
                )));
            }
            continue;
        }
        if path.join(STEPS_FILE).is_file() {
            found.push(path.clone());
            continue;
        }
        collect_child_bundles(path, 0, &mut found);
    }
    found.sort();
    found.dedup();
    if found.is_empty() {
        return Err(Error::invalid_args(
            "no steps.jsonl files found under the provided path(s)",
        ));
    }
    Ok(found)
}

fn collect_child_bundles(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 2 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if path.join(STEPS_FILE).is_file() {
            out.push(path);
        } else {
            collect_child_bundles(&path, depth + 1, out);
        }
    }
}

fn step_duration_ms(step: &StepRecord) -> Option<u64> {
    if let Some(ms) = step
        .detail
        .as_ref()
        .and_then(|d| d.get("timing_ms"))
        .and_then(|t| t.get("total"))
        .and_then(Value::as_u64)
    {
        return Some(ms);
    }
    let start: jiff::Timestamp = step.ts_start.parse().ok()?;
    let end: jiff::Timestamp = step.ts_end.parse().ok()?;
    let diff = end.duration_since(start);
    let ms = diff.as_millis();
    (ms >= 0).then_some(ms as u64)
}

fn percentile(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((pct / 100.0) * (sorted.len() as f64)).ceil() as usize;
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[index]
}

fn summarize_latencies(mut samples: Vec<u64>) -> LatencyStats {
    samples.sort_unstable();
    let count = samples.len() as u64;
    let min_ms = samples.first().copied().unwrap_or(0);
    let max_ms = samples.last().copied().unwrap_or(0);
    let sum: u128 = samples.iter().map(|&v| u128::from(v)).sum();
    let mean_ms = if count > 0 {
        (sum as f64 / count as f64 * 100.0).round() / 100.0
    } else {
        0.0
    };
    LatencyStats {
        count,
        p50_ms: percentile(&samples, 50.0),
        p95_ms: percentile(&samples, 95.0),
        p99_ms: percentile(&samples, 99.0),
        min_ms,
        max_ms,
        mean_ms,
    }
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

/// Reads `steps.jsonl` line by line so one malformed row does not discard
/// valid steps in the same bundle. Returns `Err` only if the file itself
/// cannot be opened or read.
fn read_steps_tolerant(bundle_dir: &Path) -> std::io::Result<(Vec<StepRecord>, u64)> {
    let file = std::fs::File::open(bundle_dir.join(STEPS_FILE))?;
    let reader = std::io::BufReader::new(file);
    let mut steps = Vec::new();
    let mut bad_lines = 0u64;
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<StepRecord>(&line) {
            Ok(step) => steps.push(step),
            Err(_) => bad_lines += 1,
        }
    }
    Ok((steps, bad_lines))
}

/// Scans `paths` for `steps.jsonl` bundles and computes aggregate latency,
/// throughput, verdict/effect, uncertainty, and safety statistics.
pub fn collect_stats(paths: &[PathBuf]) -> Result<EvidenceStats> {
    let bundles = discover_bundles(paths)?;
    let mut by_surface: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut by_op: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut by_act_op: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut steps_total = 0u64;
    let mut unmeasured_steps = 0u64;
    let mut parse_error_lines = 0u64;
    let mut skipped_bundles = 0u64;
    let mut verdicts = VerdictDistribution::default();
    let mut effects = EffectDistribution::default();
    let mut uncertain_count = 0u64;
    let mut total_condition_checks = 0u64;
    let mut safety = SafetyStats::default();
    let mut act_count = 0u64;
    let mut measured_act_count = 0u64;
    let mut wall_act_count = 0u64;
    let mut sum_act_ms = 0u64;
    let mut wall_span_ms = 0u64;

    for bundle_dir in &bundles {
        safety.bundle_integrity.checked_bundles += 1;
        if bundle_dir.join(manifest::MANIFEST_FILE).is_file() {
            safety.bundle_integrity.manifest_present_bundles += 1;
            match manifest::verify(bundle_dir) {
                Ok(problems) if problems.is_empty() => {
                    safety.bundle_integrity.manifest_verified_bundles += 1;
                }
                _ => {
                    safety.bundle_integrity.manifest_failed_bundles += 1;
                }
            }
        }
        if let Ok(text) = std::fs::read_to_string(bundle_dir.join(SUMMARY_FILE))
            && let Ok(summary) = serde_json::from_str::<Summary>(&text)
        {
            safety.bundle_integrity.missing_artifacts_total += summary.missing.len() as u64;
        }

        let (steps, bad_lines) = match read_steps_tolerant(bundle_dir) {
            Ok(parsed) => parsed,
            Err(_) => {
                skipped_bundles += 1;
                continue;
            }
        };
        parse_error_lines += bad_lines;

        let mut bundle_act_start: Option<jiff::Timestamp> = None;
        let mut bundle_act_end: Option<jiff::Timestamp> = None;
        let mut bundle_wall_acts = 0u64;

        for step in &steps {
            steps_total += 1;
            let measured = step_duration_ms(step);
            let surface = if step.target.adapter.is_empty() {
                "unknown".to_owned()
            } else {
                step.target.adapter.clone()
            };
            if let Some(duration) = measured {
                by_surface.entry(surface).or_default().push(duration);
                by_op.entry(step.op.clone()).or_default().push(duration);
            } else {
                unmeasured_steps += 1;
            }

            if step.op == "act" {
                act_count += 1;
                if let Some(duration) = measured {
                    measured_act_count += 1;
                    sum_act_ms = sum_act_ms.saturating_add(duration);
                }
                if let (Ok(start), Ok(end)) = (
                    step.ts_start.parse::<jiff::Timestamp>(),
                    step.ts_end.parse::<jiff::Timestamp>(),
                ) {
                    bundle_wall_acts += 1;
                    bundle_act_start = Some(match bundle_act_start {
                        Some(prev) => prev.min(start),
                        None => start,
                    });
                    bundle_act_end = Some(match bundle_act_end {
                        Some(prev) => prev.max(end),
                        None => end,
                    });
                }
                let act_op = step
                    .request
                    .get("op")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        if step.request.get("actions").is_some() {
                            "batch".to_owned()
                        } else {
                            "unknown".to_owned()
                        }
                    });
                if let Some(duration) = measured {
                    by_act_op.entry(act_op).or_default().push(duration);
                }

                if let Some(verification) = &step.verification {
                    match verification.get("verdict").and_then(Value::as_str) {
                        Some("verified") => verdicts.verified += 1,
                        Some("not_met") => verdicts.not_met += 1,
                        Some("unchanged") => verdicts.unchanged += 1,
                        Some("unknown") => verdicts.unknown += 1,
                        _ => {}
                    }
                    match verification.get("effect").and_then(Value::as_str) {
                        Some("changed") => effects.changed += 1,
                        Some("no_change") => effects.no_change += 1,
                        Some("unknown") => effects.unknown += 1,
                        _ => {}
                    }
                }

                let err_reason = step
                    .result
                    .error
                    .as_ref()
                    .and_then(|e| e.details.get("reason"))
                    .and_then(Value::as_str);
                let guard = step
                    .detail
                    .as_ref()
                    .and_then(|d| d.get("guard"))
                    .or_else(|| {
                        step.result
                            .error
                            .as_ref()
                            .and_then(|e| e.details.get("guard"))
                    });
                let has_guard = guard.is_some()
                    || matches!(
                        err_reason,
                        Some(
                            "focus_disturbed"
                                | "window_raised"
                                | "pointer_disturbed"
                                | "global_input_leaked"
                        )
                    );
                if has_guard {
                    let partial_watch = guard.is_some_and(|g| {
                        g.get("input_watch_covers_op") == Some(&Value::Bool(false))
                    });
                    let mut disturbed = false;
                    let focus = err_reason == Some("focus_disturbed")
                        || step.foreground_switched == Some(true);
                    let raised = err_reason == Some("window_raised")
                        || guard.is_some_and(|g| g["window_raised"] == true);
                    let pointer = err_reason == Some("pointer_disturbed");
                    let leaked = err_reason == Some("global_input_leaked")
                        || guard.is_some_and(|g| {
                            g["global_input_events"]
                                .as_u64()
                                .is_some_and(|count| count > 0)
                        });
                    if focus {
                        safety.focus_disturbed += 1;
                        disturbed = true;
                    }
                    if raised {
                        safety.window_raised += 1;
                        disturbed = true;
                    }
                    if pointer {
                        safety.pointer_disturbed += 1;
                        disturbed = true;
                    }
                    if leaked {
                        safety.global_input_leaked += 1;
                        disturbed = true;
                    }
                    if partial_watch {
                        safety.partially_observed_acts += 1;
                    } else {
                        safety.guard_checked_acts += 1;
                        if disturbed {
                            safety.disturbed_acts += 1;
                        }
                    }
                }
            }

            if matches!(step.op.as_str(), "expect" | "wait" | "effect") {
                total_condition_checks += 1;
                if step
                    .result
                    .error
                    .as_ref()
                    .is_some_and(|e| e.details["reason"] == "observation_uncertain")
                {
                    uncertain_count += 1;
                }
            }

            if step.op == "shot"
                && step.shot.as_ref().is_some_and(|s| {
                    s["capture"]["system_recording_indicator"] == true
                        || s["capture"]["source"] == "operating_system"
                })
            {
                safety.system_capture_indicator_count += 1;
            }
        }

        if let (Some(start), Some(end)) = (bundle_act_start, bundle_act_end) {
            let span = end.duration_since(start).as_millis();
            if span > 0 {
                wall_span_ms = wall_span_ms.saturating_add(span as u64);
                wall_act_count += bundle_wall_acts;
            }
        }
    }

    safety.non_interference_rate = (safety.guard_checked_acts > 0).then(|| {
        round4(
            (safety.guard_checked_acts - safety.disturbed_acts) as f64
                / safety.guard_checked_acts as f64,
        )
    });
    let total_guard_acts = safety.guard_checked_acts + safety.partially_observed_acts;
    safety.partial_observation_rate = (total_guard_acts > 0)
        .then(|| round4(safety.partially_observed_acts as f64 / total_guard_acts as f64));

    let effective_act_tps = if sum_act_ms > 0 {
        round4((measured_act_count as f64) * 1000.0 / (sum_act_ms as f64))
    } else {
        0.0
    };
    let wall_span_tps = if wall_span_ms > 0 {
        round4((wall_act_count as f64) * 1000.0 / (wall_span_ms as f64))
    } else {
        0.0
    };
    let uncertain_rate = if total_condition_checks > 0 {
        round4(uncertain_count as f64 / total_condition_checks as f64)
    } else {
        0.0
    };

    Ok(EvidenceStats {
        bundles: bundles.len() as u64,
        steps_total,
        unmeasured_steps,
        parse_error_lines,
        skipped_bundles,
        by_surface: by_surface
            .into_iter()
            .map(|(k, v)| (k, summarize_latencies(v)))
            .collect(),
        by_op: by_op
            .into_iter()
            .map(|(k, v)| (k, summarize_latencies(v)))
            .collect(),
        by_act_op: by_act_op
            .into_iter()
            .map(|(k, v)| (k, summarize_latencies(v)))
            .collect(),
        tps: TpsStats {
            act_count,
            measured_act_count,
            sum_act_ms,
            effective_act_tps,
            wall_span_ms,
            wall_span_tps,
        },
        verdict_distribution: verdicts,
        effect_distribution: effects,
        observation_uncertain: ObservationUncertainStats {
            count: uncertain_count,
            total_condition_checks,
            rate: uncertain_rate,
        },
        safety,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_handle_small_and_sorted_samples() {
        let stats = summarize_latencies(vec![500, 100, 200, 300, 400]);
        assert_eq!(stats.count, 5);
        assert_eq!(stats.min_ms, 100);
        assert_eq!(stats.p50_ms, 300);
        assert_eq!(stats.p95_ms, 500);
        assert_eq!(stats.p99_ms, 500);
        assert_eq!(stats.max_ms, 500);
        assert_eq!(stats.mean_ms, 300.0);
    }
}
