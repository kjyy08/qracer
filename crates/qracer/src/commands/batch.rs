//! `qracer act --actions`: several inputs sent as one action.

use std::fmt::Write as _;
use std::path::PathBuf;

use qracer_core::adapter::InputMode;
use qracer_core::batch::{self, BatchAction};
use qracer_core::condition::Expectation;
use qracer_core::protocol::{ActBatchParams, ActBatchReply};
use qracer_core::session::SessionId;
use qracer_core::{Error, Result};
use serde_json::{Value, json};

use super::session::{call, render_settle, session_id, to_params};
use crate::output::Output;

pub struct BatchArgs {
    pub request_id: Option<String>,
    pub session: String,
    pub actions: Option<String>,
    pub actions_file: Option<PathBuf>,
    pub allow_foreground: bool,
    pub expect: Vec<String>,
    pub within: Option<u64>,
    pub require_effect: bool,
    pub input: Option<InputMode>,
    pub no_fallback: bool,
}

fn read_actions(args: &BatchArgs) -> Result<Vec<BatchAction>> {
    let refuse = |reason: &str, message: String| {
        Error::invalid_args(message)
            .with_details(json!({"reason": reason}))
            .before_dispatch()
    };
    let text = match (&args.actions, &args.actions_file) {
        (Some(text), _) => text.clone(),
        (None, Some(path)) => std::fs::read_to_string(path).map_err(|e| {
            refuse(
                "actions_file_unreadable",
                format!("cannot read --actions-file {}: {e}", path.display()),
            )
        })?,
        (None, None) => return Err(refuse("actions_missing", "act needs --actions".into())),
    };
    let actions: Value = serde_json::from_str(&text).map_err(|e| {
        refuse(
            "actions_not_json",
            format!(
                "--actions needs a JSON array of actions such as [{{\"op\":\"click\",\"ref\":\"@3:e2\"}},{{\"op\":\"wait\",\"ms\":250}}]: {e}"
            ),
        )
    })?;
    batch::parse_actions(&actions)
}

pub async fn act_batch(args: BatchArgs, out: &Output) -> i32 {
    let result = async {
        let session = session_id(&args.session)?;
        let actions = read_actions(&args)?;
        let expect = if args.expect.is_empty() {
            None
        } else {
            Some(Expectation::from_pairs(&args.expect)?)
        };
        let params = ActBatchParams {
            request_id: Some(
                args.request_id
                    .clone()
                    .unwrap_or_else(|| SessionId::generate().to_string()),
            ),
            session,
            actions,
            allow_foreground: args.allow_foreground,
            input: args.input,
            no_fallback: args.no_fallback,
            expect,
            within_ms: args.within,
            require_effect: args.require_effect,
        };
        call::<ActBatchReply>("act_batch", to_params(&params)).await
    }
    .await;
    let data = match result {
        Ok(data) => data,
        Err(error) => return out.failure(&error),
    };
    let code = out.success(&data, || {
        let mut text = format!(
            "batch: {} of {} entries dispatched, {} input, foreground {}, verdict {}, effect {}\n",
            data.dispatched_count,
            data.count,
            json!(data.input_class).as_str().unwrap_or("-"),
            if data.foreground_switched {
                "switched"
            } else {
                "not switched"
            },
            data.verdict().unwrap_or("-"),
            data.effect().unwrap_or("-"),
        );
        for step in &data.steps {
            let _ = writeln!(
                text,
                "  [{}] {} {} {}..{} ms{}",
                step["index"],
                step["op"].as_str().unwrap_or("-"),
                step["status"].as_str().unwrap_or("-"),
                step["started_ms"],
                step["ended_ms"],
                step["input_path"]
                    .as_str()
                    .map(|path| format!(", {path} path"))
                    .unwrap_or_default(),
            );
        }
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
            render_settle(&expect.settle, &mut text);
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
