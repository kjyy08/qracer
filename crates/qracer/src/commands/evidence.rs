//! Evidence inspection commands (`qracer evidence stats`).

use std::fmt::Write as _;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use qracer_core::evidence::stats::{EvidenceStats, collect_stats};

use crate::output::Output;

#[derive(Debug, Args)]
pub struct EvidenceArgs {
    #[command(subcommand)]
    command: EvidenceCommand,
}

#[derive(Debug, Subcommand)]
enum EvidenceCommand {
    /// Aggregate latency (p50/p95/p99 ms), TPS, verdict/effect distribution,
    /// observation uncertainty, and safety metrics from steps.jsonl bundles.
    Stats(StatsArgs),
}

#[derive(Debug, Args)]
struct StatsArgs {
    /// One or more session bundle directories, evidence root directories, or
    /// steps.jsonl files.
    #[arg(required = true)]
    paths: Vec<PathBuf>,
}

pub fn run(args: EvidenceArgs, out: &Output) -> i32 {
    match args.command {
        EvidenceCommand::Stats(args) => match collect_stats(&args.paths) {
            Ok(stats) => out.success(&stats, || render(&stats)),
            Err(error) => out.failure(&error),
        },
    }
}

fn render(stats: &EvidenceStats) -> String {
    let mut text = String::new();
    let _ = writeln!(
        text,
        "bundles: {}  steps: {}  unmeasured_steps: {}  parse_error_lines: {}  skipped_bundles: {}",
        stats.bundles,
        stats.steps_total,
        stats.unmeasured_steps,
        stats.parse_error_lines,
        stats.skipped_bundles,
    );
    let _ = writeln!(
        text,
        "acts: {} (measured: {})  effective_act_tps: {:.2}  wall_span_tps: {:.2}",
        stats.tps.act_count,
        stats.tps.measured_act_count,
        stats.tps.effective_act_tps,
        stats.tps.wall_span_tps,
    );
    if !stats.by_surface.is_empty() {
        text.push_str("\nby_surface:\n");
        for (surface, lat) in &stats.by_surface {
            let _ = writeln!(
                text,
                "  {surface:<12} n={:<4} p50={}ms p95={}ms p99={}ms mean={:.1}ms",
                lat.count, lat.p50_ms, lat.p95_ms, lat.p99_ms, lat.mean_ms
            );
        }
    }
    if !stats.by_op.is_empty() {
        text.push_str("\nby_op:\n");
        for (op, lat) in &stats.by_op {
            let _ = writeln!(
                text,
                "  {op:<12} n={:<4} p50={}ms p95={}ms p99={}ms mean={:.1}ms",
                lat.count, lat.p50_ms, lat.p95_ms, lat.p99_ms, lat.mean_ms
            );
        }
    }
    let _ = writeln!(
        text,
        "\nverdicts: verified={} not_met={} unchanged={} unknown={}",
        stats.verdict_distribution.verified,
        stats.verdict_distribution.not_met,
        stats.verdict_distribution.unchanged,
        stats.verdict_distribution.unknown,
    );
    let _ = writeln!(
        text,
        "effects: changed={} no_change={} unknown={}",
        stats.effect_distribution.changed,
        stats.effect_distribution.no_change,
        stats.effect_distribution.unknown,
    );
    let _ = writeln!(
        text,
        "observation_uncertain: {}/{} ({:.2}%)",
        stats.observation_uncertain.count,
        stats.observation_uncertain.total_condition_checks,
        stats.observation_uncertain.rate * 100.0,
    );
    let non_int = stats
        .safety
        .non_interference_rate
        .map_or_else(|| "n/a".to_owned(), |r| format!("{:.2}%", r * 100.0));
    let partial_obs = stats
        .safety
        .partial_observation_rate
        .map_or_else(|| "n/a".to_owned(), |r| format!("{:.2}%", r * 100.0));
    let _ = writeln!(
        text,
        "safety: non_interference={} (checked={}, partially_observed={} [{}], focus_disturbed={}, window_raised={}, pointer_disturbed={}, global_input_leaked={}) system_capture_indicators={} bundle_integrity={}/{} (failed={}, missing_artifacts={})",
        non_int,
        stats.safety.guard_checked_acts,
        stats.safety.partially_observed_acts,
        partial_obs,
        stats.safety.focus_disturbed,
        stats.safety.window_raised,
        stats.safety.pointer_disturbed,
        stats.safety.global_input_leaked,
        stats.safety.system_capture_indicator_count,
        stats.safety.bundle_integrity.manifest_verified_bundles,
        stats.safety.bundle_integrity.manifest_present_bundles,
        stats.safety.bundle_integrity.manifest_failed_bundles,
        stats.safety.bundle_integrity.missing_artifacts_total,
    );
    text
}
