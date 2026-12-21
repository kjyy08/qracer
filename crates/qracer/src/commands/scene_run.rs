use super::daemon_port::DaemonPort;
use super::session::{VERSION, str_of};
use crate::output::Output;
use qracer_core::map::run::Runner;
pub use qracer_core::map::run::{RunOptions, preflight};
use qracer_core::map::{FeatureMap, scene::SceneFile};
use std::fmt::Write as _;

pub async fn run(map: &FeatureMap, scene: &SceneFile, options: RunOptions, out: &Output) -> i32 {
    let runner = Runner::new(map, scene, &options, DaemonPort, VERSION);
    let data = match runner.run().await {
        Ok(data) => data,
        Err(error) => return out.failure(&error),
    };
    let code = out.success(&data, || {
        let mut text = format!(
            "scene {}{}: {}\n",
            str_of(&data["scene"]),
            if options.dry_run { " (dry run)" } else { "" },
            if options.dry_run {
                "not run; nothing here can be promoted"
            } else if data["passed"] == true {
                "passed"
            } else {
                "failed"
            }
        );
        let _ = writeln!(text, "promotable: {}", data["promotable"]);
        for step in data["steps"].as_array().into_iter().flatten() {
            let _ = write!(
                text,
                "  {} {}: {}",
                step["step"],
                str_of(&step["op"]),
                str_of(&step["result"])
            );
            if let Some(reason) = step["reason"].as_str() {
                let _ = write!(text, " ({reason})");
            }
            if let Some(r) = step["ref"].as_str() {
                let _ = write!(text, " {r}");
            }
            if let Some(v) = step.get("verification") {
                let _ = write!(
                    text,
                    ", verdict {}, effect {}",
                    str_of(&v["verdict"]),
                    str_of(&v["effect"])
                );
            }
            if let Some(unique) = step.get("target_unique") {
                let _ = write!(text, ", target unique {unique}");
            }
            if let Some(observation) = step.get("reobservation") {
                let _ = write!(text, ", reobservation {observation}");
            }
            if let Some(f) = step.get("fallback") {
                let _ = write!(text, ", fallback {f}");
            }
            text.push('\n');
        }
        text
    });
    if options.dry_run || data["passed"] == true {
        code
    } else {
        1
    }
}
