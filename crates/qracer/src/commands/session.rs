//! Session commands: prepare, snapshot, act, shot, resume, cleanup. Each sends one
//! request to the daemon (started on demand).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use clap::{ArgGroup, Args};
use qracer_core::adapter::{ActionOp, InputMode, Scope, ScrollBy};
use qracer_core::condition::Expectation;
use qracer_core::config::{
    PrepareInputs, ProjectConfig, ProjectPreparePolicy, UserConfig, WaitForApp,
    resolve_prepare_defaults,
};
use qracer_core::map::is_valid_id;
use qracer_core::protocol::{
    ActParams, ActReply, CleanupParams, CleanupReply, PrepareParams, PrepareReply, ResumeParams,
    ResumeReply, SandboxUpParams, ShotParams, ShotReply, SnapshotParams, SnapshotReply, TabParams,
    TabReply, WaitParams, WaitReply, Warning, WarningCode,
};
use qracer_core::sandbox::{SandboxId, SandboxOwnership, SandboxSummary};
use qracer_core::session::{ElementRef, SessionId, ShotPoint};
use qracer_core::{Error, Result};
use qracer_daemon::{Client, Home};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::adapters;
use crate::output::Output;

pub const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("QRACER_GIT_SHA"),
    " ",
    env!("QRACER_GIT_DATE"),
    ")"
);

#[derive(Debug, Args)]
pub struct PrepareArgs {
    #[arg(
        long,
        help = "Read the target accessibility tree as a preparation check; does not capture pixels"
    )]
    check_observation: bool,
    #[arg(
        long,
        value_name = "LOOPBACK_IP:PORT",
        help = "Test one explicitly allowed local TCP address without sending application data"
    )]
    check_connect: Option<std::net::SocketAddr>,
    #[arg(
        long,
        value_name = "ABSOLUTE_PATH",
        help = "Check that an explicit test file exists and can be opened for reading; contents are not validated"
    )]
    check_file: Vec<PathBuf>,
    #[arg(
        long,
        value_name = "KEY=VALUE",
        help = "Check a condition in the preparation snapshot; repeat for each selector field"
    )]
    check_expect: Vec<String>,
    #[arg(
        long,
        value_name = "IDENTITY",
        help = "Compare the prepared target identity exactly with this value"
    )]
    check_target: Option<String>,
    /// Adapter name: `[adapters.<name>]` in $QRACER_HOME/config.toml, or a
    /// built-in adapter. Defaults to the profile's adapter with --profile or
    /// --sandbox, then `default_profile`, then `default_adapter` of
    /// <root>/qracer.toml.
    #[arg(long)]
    adapter: Option<String>,
    /// Start a sandbox of this trusted profile for the session; its cleanup
    /// stops it. The sandbox supplies the target and preflight checks.
    #[arg(long, value_name = "NAME", conflicts_with = "sandbox")]
    profile: Option<String>,
    /// Open the session on a running sandbox of `qracer sandbox up`.
    #[arg(long, value_name = "ID")]
    sandbox: Option<String>,
    /// With a profile: the project working tree, ${workspace} (default: the current directory).
    #[arg(long, value_name = "DIR")]
    workspace: Option<PathBuf>,
    /// With a profile: override a var it declares (repeatable).
    #[arg(long = "var", value_name = "NAME=VALUE")]
    vars: Vec<String>,
    /// With a profile: prepare this cache again (repeatable; `all` for every cache).
    #[arg(long = "clean-cache", value_name = "ID|all")]
    clean_cache: Vec<String>,
    /// With a profile: fail when its project template changed since it was trusted.
    #[arg(long)]
    strict_template: bool,
    /// Target spec for the adapter: a JSON object, or a plain string (URL, app id, ...).
    #[arg(long)]
    target: Option<String>,
    /// Feature id recorded in the evidence.
    #[arg(long)]
    feature: Option<String>,
    /// Scene id recorded in the evidence.
    #[arg(long)]
    scene: Option<String>,
    /// Evidence root; the bundle goes to <DIR>/<session-id>/.
    #[arg(long)]
    evidence_dir: Option<PathBuf>,
    /// Map root holding qracer.toml (default: qracer). When given, --feature
    /// and --scene are looked up in its map and a missing one is a warning.
    #[arg(long)]
    root: Option<PathBuf>,
    /// Web adapter: browser executable to launch (instead of the standard locations).
    #[arg(long)]
    browser_path: Option<PathBuf>,
    /// Web adapter: attach to a running browser at this DevTools endpoint
    /// (http://host:port or ws://...) instead of launching one.
    #[arg(long, value_name = "CDP_URL", conflicts_with = "browser_path")]
    connect: Option<String>,
    /// Web adapter: launch the browser with a window instead of headless.
    #[arg(long, conflicts_with = "connect")]
    headful: bool,
    /// Wait up to SECONDS for the app to be running (it is attached to, not
    /// launched) and for its window to appear; 0 (default) does not wait.
    #[arg(long, value_name = "SECONDS")]
    wait_for_app: Option<f64>,
    /// Ignore [prepare] of the project's qracer.toml.
    #[arg(long)]
    no_project_prepare: bool,
    /// Drive the native windows (file chooser, print dialog) of the browser
    /// an open `web --headful` session launched. Both bundles record the link.
    #[arg(long, value_name = "SESSION")]
    link_session: Option<String>,
}

#[derive(Debug, Args)]
pub struct SnapshotArgs {
    #[arg(long)]
    session: String,
    /// Keep at most N nodes (pre-order).
    #[arg(long)]
    max_nodes: Option<u32>,
    /// Keep at most N levels below the root.
    #[arg(long)]
    depth: Option<u32>,
    /// Print only what changed since the previous snapshot (the bundle keeps the whole tree).
    #[arg(long)]
    diff: bool,
    /// content: the target window's content (default); all: also the menu bar.
    #[arg(long, value_parser = parse_scope)]
    scope: Option<Scope>,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("target").required(true).multiple(true).args(["element_ref", "at", "actions", "actions_file"])))]
pub struct ActArgs {
    #[arg(
        long,
        value_name = "ID",
        help = "Stable action request ID; submitting the same ID again never dispatches it twice"
    )]
    request_id: Option<String>,
    #[arg(long)]
    session: String,
    /// Element ref from the latest snapshot, e.g. @3:e12.
    #[arg(long = "ref")]
    element_ref: Option<String>,
    /// Pixel point of the latest screenshot, e.g. s2:412,88.
    #[arg(long, value_parser = parse_point)]
    at: Option<ShotPoint>,
    /// Where a drag ends, as a pixel point of the same screenshot.
    #[arg(long, value_parser = parse_point)]
    to: Option<ShotPoint>,
    /// Scroll by dx,dy points (negative dy scrolls content up).
    #[arg(long, value_name = "DX,DY", value_parser = parse_delta, allow_hyphen_values = true)]
    delta: Option<(f64, f64)>,
    /// Scroll by N pages (negative scrolls back).
    #[arg(long, allow_hyphen_values = true)]
    pages: Option<f64>,
    /// press, set-value, focus, toggle, select, type-text, key, click,
    /// double-click, right-click, hover, drag, scroll, scroll-into-view,
    /// increment, decrement, show-menu, confirm, cancel, raise, select-text
    /// or replace-text.
    #[arg(long, value_parser = parse_op, required_unless_present_any = ["actions", "actions_file"])]
    op: Option<ActionOp>,
    /// Several inputs sent as one action, as a JSON array of
    /// {op, ref|at, value?, input?, scroll?} and {op: "wait", ms}; checked
    /// before anything is sent and compared once after the last one.
    #[arg(long, value_name = "JSON")]
    actions: Option<String>,
    /// Like --actions, read from a file.
    #[arg(long, value_name = "PATH")]
    actions_file: Option<PathBuf>,
    /// Value for set-value, type-text, key and select; for select-text and
    /// replace-text a JSON object (text, prefix, suffix, with); macOS pointer
    /// options as JSON (modifiers, duration_ms).
    #[arg(long)]
    value: Option<String>,
    /// Permit actions that use global input or need the target in the foreground.
    #[arg(long)]
    allow_foreground: bool,
    /// Condition checked on a new snapshot after the action, as repeated
    /// key=value pairs: role=, name=, name~=, value=, count=,
    /// state=exists|absent|enabled|disabled|focused|checked|selected|expanded.
    #[arg(long = "expect", value_name = "KEY=VALUE")]
    expect: Vec<String>,
    #[arg(
        long,
        value_name = "MS",
        help = "Reobservation window in milliseconds; one observation always runs and may exceed this window under its adapter timeout"
    )]
    within: Option<u64>,
    /// Exit 1 unless the verdict is verified or the effect is changed.
    #[arg(long)]
    require_effect: bool,
    /// human: move, press and release like a person's mouse and keyboard,
    /// delivered to the target only. semantic: the accessibility action.
    /// Default: the adapter's `input` setting.
    #[arg(long, value_parser = parse_input)]
    input: Option<InputMode>,
    /// With --input human, fail instead of running an action without a
    /// mouse or keyboard route as an accessibility action.
    #[arg(long)]
    no_fallback: bool,
}

fn parse_input(text: &str) -> std::result::Result<InputMode, String> {
    InputMode::parse(text).map_err(|e| e.message)
}

#[derive(Debug, Args)]
pub struct WaitArgs {
    #[arg(
        long,
        value_name = "ACT_SEQ",
        help = "Reobserve a prior action with the same expectation, without sending input"
    )]
    after: Option<u64>,
    #[arg(long)]
    session: String,
    /// Condition, as repeated key=value pairs (see act --expect).
    #[arg(long = "expect", value_name = "KEY=VALUE", required = true)]
    expect: Vec<String>,
    #[arg(
        long,
        value_name = "MS",
        default_value_t = 3000,
        help = "Reobservation window, not a command deadline; one observation always runs using adapter timeouts"
    )]
    within: u64,
}

#[derive(Debug, Args)]
pub struct ShotArgs {
    /// Permit macOS system capture if no app-internal pixels are available; keeps a recording stream until session cleanup.
    #[arg(long)]
    allow_system_capture: bool,
    #[arg(long)]
    session: String,
    /// Element to capture (adapter permitting); whole target otherwise.
    #[arg(long = "ref")]
    element_ref: Option<String>,
    /// Also copy the screenshot to this file.
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct TabArgs {
    #[arg(long)]
    session: String,
    /// Work on this tab from now on, e.g. t2; t1 is the session's own tab.
    /// Without it the tabs are only listed.
    #[arg(long, value_name = "TAB")]
    switch: Option<String>,
    /// Let the browser show the tab; in a window of the user or a headful
    /// browser that brings it to the front.
    #[arg(long, requires = "switch")]
    allow_foreground: bool,
}

#[derive(Debug, Args)]
pub struct ResumeArgs {
    #[arg(long)]
    session: String,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("which").required(true).args(["session", "all"])))]
pub struct CleanupArgs {
    #[arg(long)]
    session: Option<String>,
    /// Clean up every open session.
    #[arg(long)]
    all: bool,
}

fn parse_op(text: &str) -> std::result::Result<ActionOp, String> {
    ActionOp::parse(text).map_err(|e| e.message)
}

fn parse_point(text: &str) -> std::result::Result<ShotPoint, String> {
    text.parse::<ShotPoint>().map_err(|e| e.message)
}

fn parse_scope(text: &str) -> std::result::Result<Scope, String> {
    match text {
        "content" => Ok(Scope::Content),
        "all" => Ok(Scope::All),
        other => Err(format!("unknown scope {other:?}; use content or all")),
    }
}

fn parse_delta(text: &str) -> std::result::Result<(f64, f64), String> {
    let invalid = || format!("--delta {text:?} must be dx,dy such as 0,-480");
    let (dx, dy) = text.split_once(',').ok_or_else(invalid)?;
    let number = |part: &str| {
        part.trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or_else(invalid)
    };
    Ok((number(dx)?, number(dy)?))
}

pub(crate) async fn call<T: DeserializeOwned>(method: &str, params: Value) -> Result<T> {
    let mut client = Client::connect(&Home::from_env(), VERSION).await?;
    let data = client.call(method, params).await?;
    serde_json::from_value(data).map_err(|e| {
        Error::adapter_failed(format!("the daemon's {method} reply cannot be read: {e}"))
    })
}

pub(crate) fn to_params<T: serde::Serialize>(params: &T) -> Value {
    serde_json::to_value(params).expect("parameters serialize")
}

fn absolute(path: &Path) -> Result<PathBuf> {
    std::path::absolute(path)
        .map_err(|e| Error::invalid_args(format!("bad path {}: {e}", path.display())))
}

fn parse_target(target: Option<&str>) -> Result<Value> {
    match target {
        None => Ok(Value::Null),
        Some(text) if text.trim_start().starts_with(['{', '[']) => serde_json::from_str(text)
            .map_err(|e| Error::invalid_args(format!("--target is not valid JSON: {e}"))),
        Some(text) => Ok(Value::String(text.to_owned())),
    }
}

/// `[project_prepare]` of the user config, if any.
fn project_policy(home: &Home) -> Result<Option<ProjectPreparePolicy>> {
    Ok(match home.read_user_config()? {
        Some(text) => UserConfig::parse(&text, &home.user_config_path())?.project_prepare,
        None => None,
    })
}

/// `unknown_feature` / `unknown_scene` when `--root` names a map that does
/// not have them.
fn map_warnings(root: &Path, feature: Option<&str>, scene: Option<&str>) -> Vec<Warning> {
    let (map, _) = qracer_core::map::load(root);
    let mut warnings = Vec::new();
    if let Some(id) = feature
        && map.feature(id).is_none()
    {
        warnings.push(
            Warning::new(
                WarningCode::UnknownFeature,
                format!("feature {id:?} is not in the map at {}", root.display()),
            )
            .with_hint(format!(
                "add features/{id}.md, or check the id with `qracer map list --root {}`",
                root.display()
            ))
            .with_details(json!({"feature": id, "root": root})),
        );
    }
    if let Some(id) = scene
        && map.scene(id).is_none()
    {
        warnings.push(
            Warning::new(
                WarningCode::UnknownScene,
                format!("scene {id:?} is not in the map at {}", root.display()),
            )
            .with_hint(format!(
                "add scenes/{id}.toml, or check the id with `qracer map validate --root {}`",
                root.display()
            ))
            .with_details(json!({"scene": id, "root": root})),
        );
    }
    warnings
}

fn check_id(kind: &str, id: &Option<String>) -> Result<()> {
    match id {
        Some(id) if !is_valid_id(id) => Err(Error::invalid_args(format!(
            "{kind} id {id:?} must match [a-z0-9][a-z0-9.-]*"
        ))),
        _ => Ok(()),
    }
}

pub async fn prepare(args: PrepareArgs, out: &Output) -> i32 {
    let result = async {
        check_id("feature", &args.feature)?;
        check_id("scene", &args.scene)?;
        let root = args.root.clone().unwrap_or_else(|| PathBuf::from("qracer"));
        let project = ProjectConfig::load(&root)?;
        let project_prepare = project.as_ref().and_then(|p| p.prepare.clone());
        let default_evidence = project.as_ref().and_then(|p| p.evidence_root(&root));
        let default_adapter = project.as_ref().and_then(|p| p.default_adapter.clone());
        let default_profile = project.as_ref().and_then(|p| p.default_profile.clone());
        let home = Home::from_env();
        let profile = args
            .profile
            .clone()
            .or_else(|| default_profile.filter(|_| args.adapter.is_none() && args.sandbox.is_none()));
        let (name, sandbox, sandbox_up) = if let Some(id) = &args.sandbox {
            let id = SandboxId::parse(id)?;
            let summary: SandboxSummary =
                call("sandbox_status", json!({"sandbox": id})).await?;
            (args.adapter.clone().unwrap_or(summary.adapter), Some(id), None)
        } else if let Some(profile) = profile {
            let (config, _) = qracer_daemon::sandboxes::load_profile(&home, &profile)?;
            let up = SandboxUpParams {
                profile,
                workspace: crate::commands::profile::workspace_dir(args.workspace.clone())?,
                label: None,
                vars: crate::commands::sandbox::parse_vars(&args.vars)?,
                clean_cache: args.clean_cache.clone(),
                strict_template: args.strict_template,
                keep_on_failure: false,
                ownership: SandboxOwnership::Session,
            };
            (args.adapter.clone().unwrap_or(config.adapter), None, Some(up))
        } else {
            if args.workspace.is_some()
                || !args.vars.is_empty()
                || !args.clean_cache.is_empty()
                || args.strict_template
            {
                return Err(Error::invalid_args(
                    "--workspace, --var, --clean-cache and --strict-template need --profile (or default_profile)",
                ));
            }
            let name = args.adapter.clone().or(default_adapter).ok_or_else(|| {
                Error::invalid_args(
                    "--adapter is required (no default_profile or default_adapter in qracer.toml)",
                )
            })?;
            (name, None, None)
        };
        let mut adapter = adapters::resolve(&name, &home)?;
        qracer_adapter_web::config::apply_cli(
            &mut adapter,
            args.browser_path.as_deref(),
            args.connect.as_deref(),
            args.headful,
        )?;
        let target = parse_target(args.target.as_deref())?;
        let policy = if project_prepare.is_some() && !args.no_project_prepare {
            project_policy(&home)?
        } else {
            None
        };
        let defaults = resolve_prepare_defaults(PrepareInputs {
            cli_wait_for_app: args
                .wait_for_app
                .map(WaitForApp::from_seconds)
                .transpose()?,
            no_project_prepare: args.no_project_prepare,
            project: project_prepare.as_ref(),
            policy: policy.as_ref(),
        })?;
        let evidence_dir = match args.evidence_dir.or(default_evidence) {
            Some(dir) => Some(absolute(&dir)?),
            None => None,
        };
        let wait_for_app_ms = defaults
            .wait_for_app
            .map(|(wait, _)| wait.millis())
            .filter(|ms| *ms > 0);
        let mut warnings = defaults.warnings.clone();
        if let Some(root) = &args.root {
            warnings.extend(map_warnings(
                root,
                args.feature.as_deref(),
                args.scene.as_deref(),
            ));
        }
        let recorded = defaults.to_value();
        let params = PrepareParams {
            checks: (args.check_observation
                || args.check_connect.is_some()
                || !args.check_file.is_empty()
                || !args.check_expect.is_empty()
                || args.check_target.is_some())
            .then(|| {
                Ok::<_, Error>(qracer_core::protocol::PrepareChecks {
                    observation: args.check_observation,
                    connections: args.check_connect.into_iter().collect(),
                    files: args.check_file,
                    http: Vec::new(),
                    expect: if args.check_expect.is_empty() {
                        None
                    } else {
                        Some(Expectation::from_pairs(&args.check_expect)?)
                    },
                    target_identity: args.check_target,
                })
            })
            .transpose()?,
            feature_map: if args.root.is_some() || project.is_some() {
                Some(
                    qracer_core::map::definition::map_identity(&root)
                        .map_err(|e| Error::invalid_args(format!("cannot identify map: {e}")))?,
                )
            } else {
                None
            },
            adapter,
            target,
            feature_id: args.feature,
            scene_id: args.scene,
            evidence_dir,
            wait_for_app_ms,
            defaults: recorded
                .as_object()
                .is_some_and(|m| !m.is_empty())
                .then(|| recorded.clone()),
            link_session: args.link_session.as_deref().map(session_id).transpose()?,
            sandbox,
            sandbox_up,
        };
        let mut data: PrepareReply = call("prepare", to_params(&params)).await?;
        data.prepare_defaults = Some(recorded);
        data.warnings.extend(warnings);
        Ok(data)
    }
    .await;
    match result {
        Ok(data) => {
            let code = out.success(&data, || {
            let mut text = format!(
                "session {}\nadapter {} {} (protocol {})\ntarget {}\nevidence {}\ncapabilities:\n",
                data.session,
                data.adapter.name,
                data.adapter.version,
                data.adapter.protocol,
                data.target.identity,
                data.evidence_dir,
            );
            if let Some(profile) = &data.target_profile {
                let _ = writeln!(text, "toolkit {}", profile.toolkit);
            }
            if let Some(sandbox) = &data.sandbox {
                let ports: Vec<String> = sandbox
                    .ports
                    .iter()
                    .map(|(name, port)| format!("{name}={port}"))
                    .collect();
                let _ = writeln!(
                    text,
                    "sandbox {} ({}, {}) {}\nrun_dir {}",
                    sandbox.id,
                    sandbox.profile,
                    json!(sandbox.ownership).as_str().unwrap_or("-"),
                    ports.join(" "),
                    sandbox.run_dir.display()
                );
            }
            if let Some(preflight) = &data.preflight {
                let _ = writeln!(text, "preflight: {}\n{}", str_of(&preflight["status"]), preflight);
            }
            let caps = json!(data.adapter.capabilities);
            let _ = writeln!(text, "  snapshot: {}", str_of(&caps["snapshot"]));
            let _ = writeln!(text, "  screenshot: {}", str_of(&caps["screenshot"]));
            if let Some(actions) = caps["actions"].as_object() {
                for (op, cap) in actions {
                    let _ = writeln!(
                        text,
                        "  {op}: {} {}{}",
                        str_of(&cap["support"]),
                        str_of(&cap["input_class"]),
                        if cap["needs_foreground"] == true {
                            ", needs foreground"
                        } else {
                            ""
                        }
                    );
                }
            }
            text
            });
            if data
                .preflight
                .as_ref()
                .is_some_and(|p| p["checks_requested"] == true && p["status"] != "passed")
            {
                1
            } else {
                code
            }
        }
        Err(error) => out.failure(&error),
    }
}

pub(crate) fn str_of(value: &Value) -> &str {
    value.as_str().unwrap_or("-")
}

pub(crate) fn session_id(text: &str) -> Result<SessionId> {
    SessionId::parse(text)
}

fn render_tree(node: &Value, depth: usize, text: &mut String) {
    let _ = write!(
        text,
        "{}{} {}",
        "  ".repeat(depth),
        str_of(&node["ref"]),
        str_of(&node["role"])
    );
    if let Some(name) = node["name"].as_str() {
        let _ = write!(text, " {name:?}");
    }
    if let Some(value) = node["value"].as_str() {
        let _ = write!(text, " = {value:?}");
    }
    if let Some(states) = node["states"].as_array() {
        let states: Vec<&str> = states.iter().filter_map(Value::as_str).collect();
        let _ = write!(text, " [{}]", states.join(", "));
    }
    text.push('\n');
    if let Some(children) = node["children"].as_array() {
        for child in children {
            render_tree(child, depth + 1, text);
        }
    }
}

pub async fn snapshot(args: SnapshotArgs, out: &Output) -> i32 {
    let result = async {
        let params = SnapshotParams {
            session: session_id(&args.session)?,
            max_nodes: args.max_nodes,
            depth: args.depth,
            diff: args.diff,
            scope: args.scope,
            scene: None,
        };
        call::<SnapshotReply>("snapshot", to_params(&params)).await
    }
    .await;
    match result {
        Ok(data) => out.success(&data, || {
            let mut text = format!(
                "generation {}{} (content nodes {}, menu bar nodes {})\n",
                data.generation,
                if data.truncated { " (truncated)" } else { "" },
                data.content_nodes,
                data.menubar_nodes,
            );
            match (&data.root, &data.diff) {
                (Some(root), _) => render_tree(root, 0, &mut text),
                (None, Some(diff)) => render_diff(diff, &mut text),
                (None, None) => {}
            }
            text
        }),
        Err(error) => out.failure(&error),
    }
}

/// Flags of `act` that name the single action, set alongside a batch.
fn single_action_flags(args: &ActArgs) -> Vec<&'static str> {
    [
        ("--ref", args.element_ref.is_some()),
        ("--at", args.at.is_some()),
        ("--op", args.op.is_some()),
        ("--value", args.value.is_some()),
        ("--to", args.to.is_some()),
        ("--delta", args.delta.is_some()),
        ("--pages", args.pages.is_some()),
    ]
    .into_iter()
    .filter_map(|(flag, set)| set.then_some(flag))
    .collect()
}

/// Flags that cannot go together, refused before anything is sent.
fn check_act_flags(args: &ActArgs) -> Result<()> {
    let refuse = |reason: &str, message: String, details: Value| {
        let mut error = Error::invalid_args(message).with_details(details);
        error.details["reason"] = json!(reason);
        Err(error.before_dispatch())
    };
    let batch = args.actions.is_some() || args.actions_file.is_some();
    if args.actions.is_some() && args.actions_file.is_some() {
        return refuse(
            "two_action_lists",
            "give either --actions or --actions-file, not both".into(),
            json!({}),
        );
    }
    let single = single_action_flags(args);
    if batch && !single.is_empty() {
        return refuse(
            "actions_with_single_action_flags",
            format!(
                "--actions takes its targets and values from its entries; drop {}",
                single.join(", ")
            ),
            json!({"flags": single}),
        );
    }
    if args.element_ref.is_some() && args.at.is_some() {
        return refuse(
            "two_targets",
            "give either --ref or --at, not both".into(),
            json!({}),
        );
    }
    if args.delta.is_some() && args.pages.is_some() {
        return refuse(
            "two_scroll_amounts",
            "give either --delta or --pages, not both".into(),
            json!({}),
        );
    }
    Ok(())
}

pub async fn act(args: ActArgs, out: &Output) -> i32 {
    if let Err(error) = check_act_flags(&args) {
        return out.failure(&error);
    }
    if args.actions.is_some() || args.actions_file.is_some() {
        return super::batch::act_batch(
            super::batch::BatchArgs {
                request_id: args.request_id,
                session: args.session,
                actions: args.actions,
                actions_file: args.actions_file,
                allow_foreground: args.allow_foreground,
                expect: args.expect,
                within: args.within,
                require_effect: args.require_effect,
                input: args.input,
                no_fallback: args.no_fallback,
            },
            out,
        )
        .await;
    }
    let Some(op) = args.op else {
        return out.failure(&Error::invalid_args("act needs --op, or --actions"));
    };
    let result = async {
        let session = session_id(&args.session)?;
        if let Some(text) = &args.element_ref {
            text.parse::<ElementRef>()?;
        }
        let expect = if args.expect.is_empty() {
            None
        } else {
            Some(Expectation::from_pairs(&args.expect)?)
        };
        let scroll = match (args.delta, args.pages) {
            (Some((dx, dy)), _) => Some(ScrollBy::Delta { dx, dy }),
            (None, Some(pages)) if pages.is_finite() => Some(ScrollBy::Pages(pages)),
            (None, Some(_)) => return Err(Error::invalid_args("--pages must be a number")),
            (None, None) => None,
        };
        let params = ActParams {
            request_id: Some(
                args.request_id
                    .unwrap_or_else(|| SessionId::generate().to_string()),
            ),
            session,
            element_ref: args.element_ref,
            at: args.at,
            to: args.to,
            op,
            value: args.value,
            allow_foreground: args.allow_foreground,
            expect,
            within_ms: args.within,
            require_effect: args.require_effect,
            scroll,
            input: args.input,
            no_fallback: args.no_fallback,
            scene: None,
        };
        call::<ActReply>("act", to_params(&params)).await
    }
    .await;
    let data = match result {
        Ok(data) => data,
        Err(error) => return out.failure(&error),
    };
    let code = out.success(&data, || {
        let target = match (&data.element_ref, &data.at) {
            (Some(r), _) => r.clone(),
            (None, Some(at)) => at.to_string(),
            (None, None) => "-".to_owned(),
        };
        let path = match (&data.input_path, &data.fallback_reason) {
            (Some(path), Some(reason)) => format!("{} path ({reason})", path.as_str()),
            (Some(path), None) => format!("{} path", path.as_str()),
            (None, _) => "path -".to_owned(),
        };
        let mut text = format!(
            "{} {target}: {path}, {} input, foreground {}, verdict {}, effect {}\n",
            data.op.as_str(),
            json!(data.input_class).as_str().unwrap_or("-"),
            if data.foreground_switched {
                "switched"
            } else {
                "not switched"
            },
            data.verdict().unwrap_or("-"),
            data.effect().unwrap_or("-"),
        );
        if let Some(expect) = &data.expect {
            if let Some(error) = &expect.error {
                let _ = writeln!(text, "expect: not checked ({})", error.message);
            } else {
                let _ = writeln!(
                    text,
                    "expect: {} (generation {}, matched {})",
                    if expect.is_met() { "met" } else { "unmet" },
                    expect.generation,
                    json!(expect.matched)
                );
            }
            if let Some(diagnostics) = &expect.diagnostics {
                let _ = writeln!(text, "condition: {}, candidates {}, satisfying {}, unique {}", diagnostics.reason, diagnostics.candidate_count, diagnostics.satisfying_count, diagnostics.unique);
            }
            render_settle(&expect.settle, &mut text);
        }
        if data.expect.is_none() && let Some(timing) = data.verification.get("settle") && let Ok(settle) = serde_json::from_value::<qracer_core::protocol::SettleReport>(timing.clone()) {
            render_settle(&settle, &mut text);
        }
        let _ = writeln!(text, "delivery: {}", data.detail["delivery"]);
        if data.expect.as_ref().is_some_and(|condition| !condition.is_met()) {
            let _ = writeln!(text, "observe only: qracer wait --session {} --after {} --expect <same condition> --within 2000; do not resend", data.session, data.seq);
        }
        text
    });
    let unmet = data.expect.as_ref().is_some_and(|e| !e.is_met());
    if unmet || data.effect_missing() {
        1
    } else {
        code
    }
}

pub async fn wait(args: WaitArgs, out: &Output) -> i32 {
    let result = async {
        let params = WaitParams {
            after: args.after,
            session: session_id(&args.session)?,
            expect: Expectation::from_pairs(&args.expect)?,
            within_ms: args.within,
            scene: None,
        };
        call::<WaitReply>("wait", to_params(&params)).await
    }
    .await;
    let data = match result {
        Ok(data) => data,
        Err(error) => return out.failure(&error),
    };
    let condition = &data.condition;
    let code = out.success(&data, || {
        let mut text = format!(
            "{} (generation {}, matched {}, {} observations in {} ms)\n",
            if condition.is_met() { "met" } else { "unmet" },
            condition.generation,
            json!(condition.matched),
            condition.settle.attempts,
            condition.settle.elapsed_ms,
        );
        if let Some(diagnostics) = &condition.diagnostics {
            let _ = writeln!(
                text,
                "condition: {}, candidates {}, satisfying {}, unique {}, observed_at {}",
                diagnostics.reason,
                diagnostics.candidate_count,
                diagnostics.satisfying_count,
                diagnostics.unique,
                condition.observed_at.as_deref().unwrap_or("unverified")
            );
        }
        if let Some(observation) = &data.reobservation {
            let _ = writeln!(text, "reobservation: {observation}");
        }
        render_settle(&condition.settle, &mut text);
        text
    });
    if condition.is_met() { code } else { 1 }
}

pub(crate) fn render_settle(settle: &qracer_core::protocol::SettleReport, text: &mut String) {
    if let Some(scope) = settle.limit_scope {
        let _ = writeln!(
            text,
            "observation limit: {} (not a command deadline); window {} ms, elapsed {} ms, observing {} ms, overrun {} ms",
            str_of(&json!(scope)),
            settle.within_ms,
            settle.elapsed_ms,
            settle
                .observation_ms
                .map(|ms| ms.to_string())
                .unwrap_or_else(|| "unverified".into()),
            settle
                .overrun_ms
                .map(|ms| ms.to_string())
                .unwrap_or_else(|| "unverified".into())
        );
    }
}

fn render_diff(diff: &Value, text: &mut String) {
    if diff["previous_generation"].is_null() {
        let _ = writeln!(text, "no earlier snapshot to compare with");
        return;
    }
    let _ = writeln!(text, "since generation {}:", diff["previous_generation"]);
    for (key, sign) in [("added", "+"), ("removed", "-"), ("changed", "~")] {
        for entry in diff[key].as_array().into_iter().flatten() {
            let _ = write!(
                text,
                "{sign} {} {}",
                str_of(&entry["ref"]),
                str_of(&entry["role"])
            );
            if let Some(name) = entry["name"].as_str() {
                let _ = write!(text, " {name:?}");
            }
            text.push('\n');
        }
    }
}

pub async fn shot(args: ShotArgs, out: &Output) -> i32 {
    let result = async {
        let session = session_id(&args.session)?;
        if let Some(text) = &args.element_ref {
            text.parse::<ElementRef>()?;
        }
        let params = ShotParams {
            allow_system_capture: args.allow_system_capture,
            session,
            element_ref: args.element_ref,
            scene: None,
        };
        let mut data: ShotReply = call("shot", to_params(&params)).await?;
        if let Some(out_path) = &args.out {
            let from = PathBuf::from(&data.path);
            std::fs::copy(&from, out_path).map_err(|e| {
                Error::invalid_args(format!(
                    "screenshot saved to {} but copying to {} failed: {e}",
                    from.display(),
                    out_path.display()
                ))
            })?;
            data.copied_to = Some(absolute(out_path)?.display().to_string());
        }
        Ok(data)
    }
    .await;
    match result {
        Ok(data) => out.success(&data, || {
            let meta = &data.meta;
            let mut text = format!("{}\n", data.path);
            let _ = writeln!(
                text,
                "{}: {}x{} pixels, scale {}, window {}",
                meta.id,
                meta.width,
                meta.height,
                json!(meta.scale),
                json!(meta.window)
            );
            if let Some(copy) = &data.copied_to {
                let _ = writeln!(text, "copied to {copy}");
            }
            if let Some(capture) = &meta.capture {
                let _ = writeln!(
                    text,
                    "pixels: {}, coordinates: {}, system recording indicator: {}",
                    capture.source, capture.coordinate_space, capture.system_recording_indicator
                );
            }
            text
        }),
        Err(error) => out.failure(&error),
    }
}

pub async fn tab(args: TabArgs, out: &Output) -> i32 {
    let result = async {
        let params = TabParams {
            session: session_id(&args.session)?,
            switch: args.switch,
            allow_foreground: args.allow_foreground,
        };
        call::<TabReply>("tab", to_params(&params)).await
    }
    .await;
    match result {
        Ok(data) => out.success(&data, || {
            let mut text = String::new();
            for tab in &data.tabs {
                let _ = writeln!(
                    text,
                    "{} {}{} {:?} {}{}",
                    if tab.tab == data.active { "*" } else { " " },
                    tab.tab,
                    tab.opener
                        .as_deref()
                        .map(|opener| format!(" (from {opener})"))
                        .unwrap_or_default(),
                    tab.title,
                    tab.url,
                    if tab.closed { " [closed]" } else { "" },
                );
            }
            let _ = writeln!(
                text,
                "active {}{}, generation {}",
                data.active,
                if data.activated { " (shown)" } else { "" },
                data.generation
            );
            text
        }),
        Err(error) => out.failure(&error),
    }
}

pub async fn resume(args: ResumeArgs, out: &Output) -> i32 {
    let result = async {
        let params = ResumeParams {
            session: session_id(&args.session)?,
        };
        call::<ResumeReply>("resume", to_params(&params)).await
    }
    .await;
    match result {
        Ok(data) => out.success(&data, || {
            if !data.supported {
                "this adapter does not pause for a person's input\n".to_owned()
            } else if data.resumed {
                format!(
                    "resumed (observed in snapshot {})\n",
                    str_of(&data.detail["observed_generation"])
                )
            } else {
                "not paused\n".to_owned()
            }
        }),
        Err(error) => out.failure(&error),
    }
}

pub async fn cleanup(args: CleanupArgs, out: &Output) -> i32 {
    let result = async {
        let params = CleanupParams {
            session: args.session.as_deref().map(session_id).transpose()?,
            all: args.all,
        };
        call::<CleanupReply>("cleanup", to_params(&params)).await
    }
    .await;
    let data = match result {
        Ok(data) => data,
        Err(error) => return out.failure(&error),
    };
    let code = out.success(&data, || {
        let mut text = String::new();
        for s in &data.sessions {
            let summary = json!(s.summary);
            let _ = writeln!(
                text,
                "session {}{}: returned={} conditions={} evidence={}\nevidence {}",
                s.session,
                if s.already_closed {
                    " (already closed)"
                } else {
                    ""
                },
                str_of(&summary["returned"]),
                str_of(&summary["conditions"]),
                str_of(&summary["evidence"]),
                s.evidence_dir.as_deref().unwrap_or("-"),
            );
            for restored in &s.restored {
                let _ = writeln!(text, "restored {restored}");
            }
            if let Some(sandbox) = &s.sandbox {
                let _ = writeln!(
                    text,
                    "stopped sandbox {}: {}",
                    sandbox.id,
                    sandbox.stopped.join(", ")
                );
            }
            if let Some(error) = &s.error {
                let _ = writeln!(text, "cleanup error: {}", error.message);
            }
            if let Some(error) = &s.evidence_error {
                let _ = writeln!(text, "evidence error: {}", error.message);
            }
        }
        if data.sessions.is_empty() {
            text.push_str("no open sessions\n");
        }
        text
    });
    if data
        .sessions
        .iter()
        .any(|s| s.has_error() || s.sandbox.as_ref().is_some_and(|d| !d.problems.is_empty()))
    {
        1
    } else {
        code
    }
}
