//! `qracer map validate|list|show|coverage|run|promote`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use std::collections::BTreeMap;

use qracer_core::map::scene::SceneFile;
use qracer_core::map::{self, Feature, FeatureMap, Issue, Report, Surface, promote};
use qracer_core::session::SessionId;
use qracer_core::{Error, ErrorCode};
use serde_json::{Value, json};

use super::scene_run;
use crate::output::Output;

#[derive(Debug, Args)]
pub struct MapArgs {
    /// Map root (the directory holding features/ and scenes/).
    #[arg(long, global = true, default_value = "qracer")]
    root: PathBuf,
    #[command(subcommand)]
    command: MapCommand,
}

#[derive(Debug, Subcommand)]
enum MapCommand {
    Init(InitArgs),
    Update {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        git_diff: String,
        #[arg(long)]
        apply: Option<String>,
        #[arg(long)]
        select: Vec<String>,
    },
    Recover,
    /// Check schema, ids and feature/scene references.
    Validate {
        #[arg(long)]
        repo: Vec<String>,
    },
    Affected {
        #[arg(
            long = "path",
            alias = "paths",
            required_unless_present = "git_diff",
            conflicts_with = "git_diff"
        )]
        paths: Vec<String>,
        #[arg(long, requires = "repo")]
        git_diff: Option<String>,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        fail_on_unmapped: bool,
    },
    /// List features.
    List {
        #[arg(long)]
        surface: Option<String>,
    },
    /// Show one feature with its front matter, body and scenes.
    Show {
        feature_id: String,
    },
    /// Count features, elements and scenes by status (exit 1 below --min-verified).
    Coverage {
        #[arg(long)]
        environment: Option<String>,
        #[arg(long)]
        surface: Option<String>,
        /// Least share of verified elements, in percent.
        #[arg(long, value_name = "PERCENT")]
        min_verified: Option<f64>,
        #[arg(long)]
        strict_schema2: bool,
    },
    /// Run a scene's steps in an open session, stopping at the first failure.
    Run {
        scene_id: String,
        #[arg(long)]
        session: String,
        /// Send steps the scene marks with allow_foreground = true; without
        /// it such a scene is refused with focus_required before anything is sent.
        #[arg(long)]
        allow_foreground: bool,
        #[arg(
            long,
            help = "Legacy option; dispatched actions still require explicit idempotent=true before a fallback"
        )]
        allow_fallback: bool,
        /// Resolve the steps up to the first act in one snapshot and send
        /// nothing else; never evidence that the scene passed.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        environment: Option<String>,
    },
    /// Mark elements and the scene verified from the evidence of a passed `map run`.
    Promote {
        scene_id: String,
        /// Session id (its bundle under the evidence root) or bundle directory.
        #[arg(long, value_name = "SESSION|DIR")]
        from_evidence: String,
        /// Write the changes; without it only the diff is printed.
        #[arg(long)]
        write: bool,
        #[arg(long)]
        environment: Option<String>,
    },
}

#[derive(Debug, Args)]
struct InitArgs {
    #[arg(long)]
    repo: String,
    #[arg(long)]
    surface: String,
    #[arg(long)]
    feature: Option<String>,
    #[arg(long)]
    title: Option<String>,
    #[arg(long)]
    source: Option<String>,
    #[arg(long)]
    role: Option<String>,
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    target: Option<String>,
    #[arg(long)]
    environment: Option<String>,
    #[arg(long)]
    apply: Option<String>,
    #[arg(long)]
    select: Vec<String>,
}

fn maintenance_error(message: String) -> Error {
    let reason = message
        .split_once(':')
        .map(|(reason, _)| reason)
        .filter(|reason| {
            !reason.is_empty() && reason.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        })
        .unwrap_or("map_maintenance_error")
        .to_owned();
    Error::invalid_args(message).with_details(json!({"reason": reason}))
}

fn maintenance(args: &MapArgs, out: &Output) -> Option<i32> {
    let result = match &args.command {
        MapCommand::Init(init) => {
            let (name, repo) = repository(&init.repo);
            let target = match init
                .target
                .as_deref()
                .map(serde_json::from_str::<toml::Table>)
                .transpose()
            {
                Ok(target) => target,
                Err(e) => {
                    return Some(out.failure(&Error::invalid_args(format!(
                        "--target requires a JSON object: {e}"
                    ))));
                }
            };
            map::maintenance::init(
                &args.root,
                &repo,
                name.as_deref(),
                &map::maintenance::Init {
                    surface: init.surface.clone(),
                    feature: init.feature.clone(),
                    title: init.title.clone(),
                    source: init.source.clone(),
                    role: init.role.clone(),
                    name: init.name.clone(),
                    target,
                    environment: init.environment.clone(),
                },
                &init.select,
            )
            .map(|plan| (plan, init.apply.as_deref()))
        }
        MapCommand::Update {
            repo,
            git_diff,
            apply,
            select,
        } => {
            let (name, repo) = repository(repo);
            map::maintenance::update(&args.root, &repo, name.as_deref(), git_diff, select)
                .map(|plan| (plan, apply.as_deref()))
        }
        MapCommand::Recover => {
            return Some(match map::transaction::recover(&args.root) {
                Ok(recovered) => out.success(&json!({"recovered": recovered}), || {
                    if recovered {
                        "map recovered".into()
                    } else {
                        "no recovery needed".into()
                    }
                }),
                Err(e) => out.failure(&maintenance_error(e)),
            });
        }
        _ => return None,
    };
    Some(match result {
        Err(e) => out.failure(&maintenance_error(e)),
        Ok((plan, apply)) => {
            if let Some(id) = apply
                && let Err(e) = plan.apply(id)
            {
                return Some(out.failure(&maintenance_error(e)));
            }
            let mut data = serde_json::to_value(&plan).expect("plan serializes");
            data["written"] = json!(apply.is_some() && plan.before != plan.after);
            data["changed_files"] = json!(
                plan.after
                    .iter()
                    .filter(|(k, v)| plan.before.get(*k) != Some(*v))
                    .map(|(k, _)| k)
                    .collect::<Vec<_>>()
            );
            out.success(&data, || {
                let mut text = format!(
                    "plan {}: {} change group(s){}\n",
                    plan.plan_id,
                    plan.changes.len(),
                    if apply.is_some() {
                        " (applied)"
                    } else {
                        " (preview)"
                    }
                );
                for change in &plan.changes {
                    let _ = writeln!(
                        text,
                        "{}: {}{}",
                        change.id,
                        change.reason,
                        if change.selected { " [selected]" } else { "" }
                    );
                    for conflict in &change.conflicts {
                        let _ = writeln!(text, "conflict: {conflict}");
                    }
                    if !change.required_by.is_empty() {
                        let _ = writeln!(text, "required by: {}", change.required_by.join(", "));
                    }
                }
                for candidate in &plan.candidates {
                    let _ = writeln!(text, "review: {candidate}");
                }
                text.push_str(&plan.diff);
                if apply.is_none() {
                    let _ = writeln!(
                        text,
                        "repeat with the same --select options and --apply {} to write",
                        plan.plan_id
                    );
                }
                text
            })
        }
    })
}

pub fn run(args: MapArgs, out: &Output) -> i32 {
    if let Some(code) = maintenance(&args, out) {
        return code;
    }
    let surfaces = crate::adapters::known_surfaces();
    let kinds: Vec<_> = surfaces.iter().map(String::as_str).collect();
    let (map, mut report) = map::validate::load_with_surfaces(&args.root, &kinds);
    if report.errors.iter().any(|e| {
        matches!(
            e.code.as_str(),
            "map_transaction_pending" | "map_read_error" | "read_error"
        )
    }) {
        return validate(&args.root, &report, out);
    }
    match args.command {
        MapCommand::Init(_) | MapCommand::Update { .. } | MapCommand::Recover => unreachable!(),
        MapCommand::Validate { repo } => {
            if repo.is_empty() {
                return validate(&args.root, &report, out);
            }
            let mut repos = BTreeMap::new();
            for value in repo {
                let (name, path) = repository(&value);
                if path.as_os_str().is_empty()
                    || !path.is_dir()
                    || repos.insert(name, path).is_some()
                {
                    return out.failure(&Error::invalid_args(
                        "repositories must be existing directories with unique names",
                    ));
                }
            }
            map.validate_sources(&repos, &mut report);
            let code = validate(&args.root, &report, out);
            if report.is_valid() { code } else { 1 }
        }
        MapCommand::Affected {
            paths,
            git_diff,
            repo,
            fail_on_unmapped,
        } => {
            if !report.is_valid() {
                return validate(&args.root, &report, out);
            }
            affected(&map, paths, git_diff, repo, fail_on_unmapped, out)
        }
        MapCommand::List { surface } => {
            warn_if_invalid(&report, out);
            list(&map, surface.map(Surface), out)
        }
        MapCommand::Show { feature_id } => {
            warn_if_invalid(&report, out);
            show(&map, &feature_id, out)
        }
        MapCommand::Coverage {
            environment,
            surface,
            min_verified,
            strict_schema2,
        } => {
            warn_if_invalid(&report, out);
            if !report.is_valid() {
                return validate(&args.root, &report, out);
            }
            if let Some(environment) = environment {
                if min_verified.is_some() || strict_schema2 || surface.is_some() {
                    return out.failure(&Error::invalid_args("environment coverage does not accept global coverage filters or thresholds"));
                }
                let map = match map::maintenance::environment(&map, Some(&environment)) {
                    Ok(map) => map,
                    Err(e) => return out.failure(&Error::invalid_args(e)),
                };
                let data = map::maintenance::environment_results(&map);
                return out.success(&data, || {
                    serde_json::to_string_pretty(&data).unwrap_or_default()
                });
            }
            coverage(
                &map,
                surface.map(Surface),
                min_verified,
                strict_schema2,
                out,
            )
        }
        MapCommand::Run {
            scene_id,
            session,
            allow_foreground,
            allow_fallback,
            dry_run,
            environment,
        } => {
            let map = match map::maintenance::environment(&map, environment.as_deref()) {
                Ok(map) => map,
                Err(e) => return out.failure(&Error::invalid_args(e)),
            };
            let scene = match runnable(&args.root, &map, &report, &scene_id) {
                Ok(scene) => scene,
                Err(error) => return out.failure(&error),
            };
            if let Err(error) = scene_run::preflight(scene, allow_foreground) {
                return out.failure(&error);
            }
            let session = match SessionId::parse(&session) {
                Ok(session) => session,
                Err(error) => return out.failure(&error),
            };
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    return out.failure(&Error::invalid_args(format!(
                        "cannot start the async runtime: {error}"
                    )));
                }
            };
            let options = scene_run::RunOptions {
                session,
                allow_foreground,
                allow_fallback,
                dry_run,
            };
            runtime.block_on(scene_run::run(&map, scene, options, out))
        }
        MapCommand::Promote {
            scene_id,
            from_evidence,
            write,
            environment,
        } => {
            let map = match map::maintenance::environment(&map, environment.as_deref()) {
                Ok(map) => map,
                Err(e) => return out.failure(&Error::invalid_args(e)),
            };
            match runnable(&args.root, &map, &report, &scene_id) {
                Ok(_) => promote(&map, &scene_id, &from_evidence, write, out),
                Err(error) => out.failure(&error),
            }
        }
    }
}

/// The scene `id` of a valid map.
fn runnable<'a>(
    root: &Path,
    map: &'a FeatureMap,
    report: &Report,
    id: &str,
) -> Result<&'a SceneFile, Error> {
    if !report.is_valid() {
        return Err(Error::new(
            ErrorCode::MapInvalid,
            format!(
                "{} has {} error(s); run qracer map validate",
                root.display(),
                report.errors.len()
            ),
        )
        .with_details(serde_json::to_value(report).expect("report serializes")));
    }
    map.scene(id).ok_or_else(|| {
        Error::invalid_args(format!("no scene with id {id:?} under {}", root.display()))
            .with_details(json!({"reason": "unknown_scene", "scene": id}))
    })
}

fn count<'a>(statuses: impl Iterator<Item = &'a str>) -> BTreeMap<&'a str, usize> {
    let mut counts = BTreeMap::new();
    for status in statuses {
        *counts.entry(status).or_default() += 1;
    }
    counts
}

fn feature_status(feature: &Feature) -> &'static str {
    use qracer_core::map::element::FeatureStatus;
    match feature.front.status {
        None => "unknown",
        Some(FeatureStatus::CodeBacked) => "code-backed",
        Some(FeatureStatus::Partial) => "partial",
        Some(FeatureStatus::Verified) => "verified",
        Some(FeatureStatus::Stale) => "stale",
        Some(FeatureStatus::Deprecated) => "deprecated",
    }
}

fn scene_status(scene: &SceneFile) -> &'static str {
    scene
        .scene
        .status
        .as_ref()
        .map_or("unknown", |s| s.get_ref().as_str())
}

fn coverage(
    map: &FeatureMap,
    surface: Option<Surface>,
    min_verified: Option<f64>,
    strict_schema2: bool,
    out: &Output,
) -> i32 {
    if let Some(min) = min_verified
        && !(min.is_finite() && (0.0..=100.0).contains(&min))
    {
        return out.failure(&Error::invalid_args(format!(
            "--min-verified {min} must be a percentage from 0 to 100"
        )));
    }
    let features: Vec<&Feature> = map
        .features
        .iter()
        .filter(|f| {
            surface
                .as_ref()
                .is_none_or(|s| f.front.surfaces.contains(s))
        })
        .collect();
    let ids: Vec<&str> = features.iter().map(|f| f.id()).collect();
    let scenes: Vec<&SceneFile> = map
        .scenes
        .iter()
        .filter(|s| ids.contains(&s.feature_id()))
        .collect();
    let elements: Vec<&str> = features
        .iter()
        .flat_map(|f| f.elements().map(|e| e.status_name()))
        .collect();
    let verified = elements.iter().filter(|s| **s == "verified").count();
    let percent = if elements.is_empty() {
        None
    } else {
        Some((verified as f64 * 1000.0 / elements.len() as f64).round() / 10.0)
    };
    let rows: Vec<Value> = features
        .iter()
        .map(|f| {
            json!({
                "id": f.id(),
                "status": feature_status(f),
                "schema_version": f.schema_version(),
                "elements": f.elements().count(),
                "verified_elements": f.elements().filter(|e| e.status_name() == "verified").count(),
                "scenes": f.scene_ids().map(|id| json!({
                    "id": id,
                    "status": map.scene(id).map_or("missing", scene_status),
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let schema1_features = features.iter().filter(|f| f.schema_version() == 1).count();
    let ratio = (!elements.is_empty()).then(|| verified as f64 / elements.len() as f64);
    let unverified_reason = if schema1_features > 0 {
        Some("schema1_features")
    } else if elements.is_empty() {
        Some("no_elements")
    } else if verified < elements.len() {
        Some("unverified_elements")
    } else {
        None
    };
    let below = min_verified.is_some_and(|min| {
        min > 0.0
            && (schema1_features > 0 || elements.is_empty() || ratio.unwrap_or(0.0) * 100.0 < min)
    });
    let strict_failed = strict_schema2 && schema1_features > 0;
    let inputs: Vec<&str> = scenes
        .iter()
        .filter_map(|s| s.scene.last_run.as_ref()?.input.as_deref())
        .collect();
    let human = inputs.iter().filter(|i| **i == "human").count();
    let human_ratio = (!inputs.is_empty()).then(|| human as f64 / inputs.len() as f64);
    let data = json!({
        "surface": surface.as_ref().map(Surface::as_str),
        "features": count(features.iter().map(|f| feature_status(f))),
        "elements": count(elements.iter().copied()),
        "scenes": count(scenes.iter().map(|s| scene_status(s))),
        "totals": {"features": features.len(), "elements": elements.len(), "scenes": scenes.len()},
        "verified_elements_percent": percent,
        "schema1_features": schema1_features,
        "untracked_schema1_features": schema1_features,
        "unverified_scenes": scenes.iter().filter(|s| scene_status(s) != "verified").count(),
        "verified_ratio": ratio,
        "unverified_reason": unverified_reason,
        "strict_schema2_failed": strict_failed,
        "min_verified": min_verified,
        "below_min_verified": below,
        "scene_inputs": count(inputs.iter().copied()),
        "human_input_ratio": human_ratio,
        "by_feature": rows,
    });
    let code = out.success(&data, || {
        let mut text = String::new();
        let line = |text: &mut String, what: &str, counts: &Value| {
            let parts: Vec<String> = counts
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| format!("{k} {v}"))
                .collect();
            let _ = writeln!(text, "{what}: {}", parts.join(", "));
        };
        line(&mut text, "features", &data["features"]);
        line(&mut text, "elements", &data["elements"]);
        line(&mut text, "scenes", &data["scenes"]);
        let _ = writeln!(
            text,
            "verified elements: {}",
            percent.map_or("- (no elements)".to_owned(), |p| format!("{p}%"))
        );
        for row in &rows {
            let _ = writeln!(
                text,
                "  {}\t{}\t{}/{} element(s) verified",
                row["id"].as_str().unwrap_or(""),
                row["status"].as_str().unwrap_or(""),
                row["verified_elements"],
                row["elements"]
            );
        }
        let _ = writeln!(
            text,
            "human input: {human} of {} scene run(s) with a recorded input",
            inputs.len()
        );
        let _ = writeln!(text, "schema1 features: {schema1_features}; unverified reason: {}; strict schema2 failed: {strict_failed}", unverified_reason.unwrap_or("none"));
        if below {
            let _ = writeln!(
                text,
                "below --min-verified {}%",
                min_verified.unwrap_or_default()
            );
        }
        text
    });
    if below || strict_failed { 1 } else { code }
}

/// The bundle directory of `from`: a directory, or a session id under the
/// project's evidence_dir or $QRACER_HOME/evidence.
fn bundle_dir(map: &FeatureMap, from: &str) -> Result<PathBuf, Error> {
    let path = PathBuf::from(from);
    if path.is_dir() {
        return Ok(path);
    }
    let session = SessionId::parse(from)?;
    let mut roots = Vec::new();
    if let Some(dir) = map.config.as_ref().and_then(|c| c.evidence_dir.as_ref()) {
        roots.push(map.root.join(dir));
    }
    roots.push(qracer_daemon::Home::from_env().evidence_dir());
    roots
        .iter()
        .map(|root| root.join(session.to_string()))
        .find(|dir| dir.is_dir())
        .ok_or_else(|| {
            Error::invalid_args(format!(
                "no evidence bundle of session {session} under {}",
                roots
                    .iter()
                    .map(|r| r.display().to_string())
                    .collect::<Vec<_>>()
                    .join(" or ")
            ))
            .with_details(json!({"reason": "evidence_not_found", "searched": roots}))
        })
}

fn promote(map: &FeatureMap, scene_id: &str, from: &str, write: bool, out: &Output) -> i32 {
    let bundle = match bundle_dir(map, from) {
        Ok(dir) => dir,
        Err(error) => return out.failure(&error),
    };
    let before = match map::transaction::snapshot(&map.root) {
        Ok(before) => before,
        Err(e) => return out.failure(&Error::invalid_args(e)),
    };
    if map.revision.as_ref().is_some_and(|revision| {
        *revision != map::transaction::digest(serde_json::to_vec(&before).unwrap_or_default())
    }) {
        return out.failure(&Error::invalid_args(
            "map_changed: reload the map before promoting",
        ));
    }
    let mut plan = match promote::plan(map, scene_id, &bundle, super::session::VERSION) {
        Ok(plan) => plan,
        Err(refusal) => {
            return out.failure(
                &Error::invalid_args(refusal.message.clone())
                    .with_details(json!({"reason": refusal.code, "bundle": bundle})),
            );
        }
    };
    if let Some(environment) = &map.environment {
        plan.edits.clear();
        if plan.passed {
            let mut state = map::maintenance::state(map);
            let epoch = state.epochs.get(scene_id).cloned().unwrap_or_default();
            let definition =
                map::maintenance::scene_signature(map, map.scene(scene_id).expect("scene exists"));
            let result = json!({"passed": true, "session": plan.session, "identity": plan.identity, "epoch": epoch, "definition": definition, "qracer": super::session::VERSION});
            state
                .environments
                .get_mut(environment)
                .expect("selected environment exists")
                .results
                .insert(scene_id.into(), result);
            let old = before.get("qracer.toml").cloned().unwrap_or_default();
            let after = match map::maintenance::state_text(&old, &state) {
                Ok(after) => after,
                Err(e) => return out.failure(&Error::invalid_args(e)),
            };
            if old != after {
                plan.edits.push(promote::Edit {
                    file: "qracer.toml".into(),
                    diff: promote::line_diff("qracer.toml", &old, &after),
                    before: old,
                    after,
                });
            }
        }
    }
    if write && !plan.edits.is_empty() {
        let mut after = before.clone();
        for edit in &plan.edits {
            if before
                .get(&edit.file)
                .is_some_and(|text| *text != edit.before)
            {
                return out.failure(&Error::invalid_args(
                    "map_changed: promotion preview is stale",
                ));
            }
            after.insert(edit.file.clone(), edit.after.clone());
        }
        if let Err(e) = map::transaction::apply(&map.root, &before, &after) {
            return out.failure(&maintenance_error(e));
        }
    }
    let mut data = serde_json::to_value(&plan).expect("plan serializes");
    data["bundle"] = json!(bundle);
    data["written"] = json!(write && !plan.edits.is_empty());
    data["environment"] = json!(map.environment);
    let code = out.success(&data, || {
        let mut text = format!(
            "scene {} from session {} ({}): {}\n",
            plan.scene,
            plan.session,
            plan.identity,
            match (plan.passed, plan.reason) {
                (true, _) => "passed".to_owned(),
                (false, Some(reason)) => format!("not passed ({reason})"),
                (false, None) => "not passed".to_owned(),
            }
        );
        for step in &plan.steps {
            let _ = writeln!(text, "  step {} {}: {}", step.step, step.op, step.result);
        }
        for element in &plan.elements {
            let _ = writeln!(text, "  element {}: {}", element.id, element.result);
        }
        for edit in &plan.edits {
            text.push_str(&edit.diff);
        }
        let _ = writeln!(
            text,
            "{}",
            match (plan.edits.is_empty(), write) {
                (true, _) => "nothing to change",
                (false, true) => "written",
                (false, false) => "not written; add --write to apply",
            }
        );
        text
    });
    if plan.passed { code } else { 1 }
}

fn validate(root: &Path, report: &Report, out: &Output) -> i32 {
    let data = serde_json::to_value(report).expect("report serializes");
    if !report.is_valid() {
        let error = Error::new(
            ErrorCode::MapInvalid,
            format!(
                "{} has {} error(s) and {} warning(s)",
                root.display(),
                report.errors.len(),
                report.warnings.len()
            ),
        );
        if out.is_json() {
            return out.failure(&error.with_details(data));
        }
        eprint!("{}", issues_text(report));
        return out.failure(&error);
    }
    out.success(&data, || {
        format!(
            "{}{}: valid ({} warning(s))",
            issues_text(report),
            root.display(),
            report.warnings.len()
        )
    })
}

fn issues_text(report: &Report) -> String {
    let mut text = String::new();
    let mut push = |kind: &str, issue: &Issue| {
        let location = match issue.line {
            Some(line) => format!("{}:{line}", issue.file),
            None => issue.file.clone(),
        };
        let _ = writeln!(
            text,
            "{location}: {kind}[{}]: {}",
            issue.code, issue.message
        );
    };
    report.errors.iter().for_each(|i| push("error", i));
    report.warnings.iter().for_each(|i| push("warning", i));
    text
}

fn warn_if_invalid(report: &Report, out: &Output) {
    if !report.is_valid() && !out.is_json() {
        eprintln!(
            "warning: the map has {} error(s); run `qracer map validate`",
            report.errors.len()
        );
    }
}

fn feature_summary(feature: &Feature) -> Value {
    json!({
        "id": feature.id(),
        "title": feature.front.title,
        "surfaces": feature.front.surfaces,
        "scenes": feature.scene_ids().count(),
        "tags": feature.front.tags,
        "file": feature.file,
    })
}

fn list(map: &FeatureMap, surface: Option<Surface>, out: &Output) -> i32 {
    let features: Vec<&Feature> = map
        .features
        .iter()
        .filter(|f| {
            surface
                .as_ref()
                .is_none_or(|s| f.front.surfaces.contains(s))
        })
        .collect();
    let data = json!({"features": features.iter().map(|f| feature_summary(f)).collect::<Vec<_>>()});
    out.success(&data, || {
        let mut text = String::new();
        for feature in &features {
            let surfaces: Vec<&str> = feature.front.surfaces.iter().map(|s| s.as_str()).collect();
            let _ = writeln!(
                text,
                "{}\t{}\t[{}]\t{} scene(s)",
                feature.id(),
                feature.front.title,
                surfaces.join(","),
                feature.scene_ids().count()
            );
        }
        text
    })
}

fn show(map: &FeatureMap, feature_id: &str, out: &Output) -> i32 {
    let Some(feature) = map.feature(feature_id) else {
        return out.failure(&Error::invalid_args(format!(
            "no feature with id {feature_id:?} under {}",
            map.root.display()
        )));
    };
    let scenes: Vec<Value> = feature
        .scene_ids()
        .map(|id| match map.scene(id) {
            Some(scene) => json!({
                "id": id,
                "file": scene.file,
                "adapter": scene.scene.adapter,
                "steps": scene.scene.steps.iter().map(|s| s.get_ref().op_name()).collect::<Vec<_>>(),
            }),
            None => json!({"id": id, "missing": true}),
        })
        .collect();
    let mut data = feature_summary(feature);
    data["body"] = json!(feature.body);
    data["scenes"] = json!(scenes);
    out.success(&data, || {
        let mut text = String::new();
        let _ = writeln!(text, "+++\n{}+++", feature.front_source);
        text.push_str(&feature.body);
        let _ = writeln!(text, "\n---\nscenes:");
        for scene in &scenes {
            let _ = writeln!(
                text,
                "  {} adapter={} steps={}",
                scene["id"].as_str().unwrap_or(""),
                scene["adapter"].as_str().unwrap_or("(missing)"),
                scene["steps"]
            );
        }
        text
    })
}

fn repository(value: &str) -> (Option<String>, PathBuf) {
    match value.split_once('=') {
        Some((name, path)) => (Some(name.to_owned()), PathBuf::from(path)),
        None => (None, PathBuf::from(value)),
    }
}

fn affected(
    map: &FeatureMap,
    mut paths: Vec<String>,
    diff: Option<String>,
    repo: Option<String>,
    fail: bool,
    out: &Output,
) -> i32 {
    let selection = repo.as_deref().map(repository);
    if let Some(range) = diff {
        let Some((base, head)) = range.split_once("..") else {
            return out.failure(&Error::invalid_args("--git-diff requires BASE..HEAD"));
        };
        if base.is_empty()
            || head.is_empty()
            || head.starts_with('.')
            || base.starts_with('-')
            || head.starts_with('-')
        {
            return out.failure(&Error::invalid_args(
                "--git-diff requires two revisions, BASE..HEAD",
            ));
        }
        let path = &selection.as_ref().expect("clap requires repo").1;
        let resolve = |rev: &str| -> Result<String, String> {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(path)
                .args([
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{rev}^{{commit}}"),
                ])
                .output()
                .map_err(|e| e.to_string())?;
            if !output.status.success() {
                return Err(String::from_utf8_lossy(&output.stderr).into_owned());
            }
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        };
        let revisions = match resolve(base).and_then(|base| resolve(head).map(|head| (base, head)))
        {
            Ok(revs) => revs,
            Err(e) => return out.failure(&Error::invalid_args(e)),
        };
        let output = match std::process::Command::new("git")
            .arg("-C")
            .arg(path)
            .args([
                "diff",
                "--name-only",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                &revisions.0,
                &revisions.1,
                "--",
            ])
            .output()
        {
            Ok(output) => output,
            Err(e) => return out.failure(&Error::invalid_args(e.to_string())),
        };
        if !output.status.success() {
            return out.failure(&Error::invalid_args(String::from_utf8_lossy(
                &output.stderr,
            )));
        }
        for path in output.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            match std::str::from_utf8(path) {
                Ok(path) => paths.push(path.to_owned()),
                Err(_) => return out.failure(&Error::invalid_args("changed paths must be UTF-8")),
            }
        }
    }
    let result = match map.affected(
        &paths,
        selection.as_ref().and_then(|(name, _)| name.as_deref()),
    ) {
        Ok(result) => result,
        Err(e) => return out.failure(&Error::invalid_args(e)),
    };
    let failed =
        fail && (!result.unmapped_paths.is_empty() || !result.schema1_features_skipped.is_empty());
    let code = out.success(&result, || format!("affected features: {}\naffected scenes: {}\nunmapped paths: {}\nschema1 features skipped: {}",
        result.affected_features.iter().cloned().collect::<Vec<_>>().join(", "),
        result.affected_scenes.iter().cloned().collect::<Vec<_>>().join(", "),
        result.unmapped_paths.iter().cloned().collect::<Vec<_>>().join(", "),
        result.schema1_features_skipped.iter().cloned().collect::<Vec<_>>().join(", ")));
    if failed { 1 } else { code }
}
