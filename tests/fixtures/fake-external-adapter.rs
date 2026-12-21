//! Fake external adapter used by tests. It speaks the external adapter
//! protocol on stdin/stdout and misbehaves on demand.
//!
//! Arguments:
//!   --mode normal|hang|flood|grandchild|orphan|garbage|fail|stderr-flood|bad-protocol
//!       How `snapshot` behaves (other ops stay normal; bad-protocol affects describe).
//!   --pid-file PATH   Where grandchild/orphan modes write the grandchild PID.
//!   --shot-file PATH  Write screenshots here instead of the requested destination.
//!   --sleep SECS      Internal: sleep and exit (used as the grandchild).

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0b, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0x0f, 0x04, 0x00,
    0x09, 0xfb, 0x03, 0xfd, 0xfb, 0x5e, 0x6b, 0x2b, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44,
    0xae, 0x42, 0x60, 0x82,
];

fn arg(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn respond(value: Value) {
    let mut stdout = std::io::stdout();
    let _ = writeln!(stdout, "{value}");
    let _ = stdout.flush();
}

fn ok(data: Value) {
    respond(json!({"ok": true, "data": data}));
}

// The grandchild is meant to outlive this process: the tests check that the
// adapter runner kills it.
#[allow(clippy::zombie_processes)]
fn spawn_grandchild(args: &[String]) {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--sleep", "60"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    if let Some(path) = arg(args, "--pid-file") {
        std::fs::write(path, child.id().to_string()).unwrap();
    }
}

fn describe(protocol: u32) {
    let mut actions = json!({
        "press": {"support": "supported", "input_class": "semantic", "needs_foreground": false}
    });
    if protocol == 2 {
        actions["click"] = json!({"support": "supported", "input_class": "targeted-input", "needs_foreground": false, "point": true});
    }
    ok(json!({
        "name": "fake-external",
        "version": "0.1.0",
        "protocol": protocol,
        "capabilities": {
            "snapshot": "supported",
            "screenshot": "supported",
            "actions": actions
        }
    }));
}

fn tree(state: &Value) -> Value {
    let presses = state["presses"].as_u64().unwrap_or(0);
    json!({
        "element": 1, "role": "window", "name": "Fake External",
        "children": [
            {"element": 2, "role": "button", "name": "OK"},
            {"element": 3, "role": "text", "name": "count", "value": presses.to_string()}
        ]
    })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(secs) = arg(&args, "--sleep") {
        std::thread::sleep(Duration::from_secs(secs.parse().unwrap_or(60)));
        return;
    }
    let mode = arg(&args, "--mode").unwrap_or_else(|| "normal".into());

    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    let request: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    let op = request["op"].as_str().unwrap_or("").to_owned();
    let state = &request["state"];
    let params = &request["params"];
    eprintln!("fake-external-adapter: {op}");

    let speaks: u64 = if mode == "v2" { 2 } else { 1 };
    let sent = request["qracer_adapter_protocol"].as_u64();
    let expected = if op == "describe" { 1 } else { speaks };
    if sent != Some(expected) {
        respond(
            json!({"ok": false, "error": {"code": "adapter_failed", "message": format!("{op} came with protocol {sent:?}, expected {expected}")}}),
        );
        return;
    }
    if op == "describe" {
        if request["qracer_adapter_protocol_max"] != 2 {
            respond(
                json!({"ok": false, "error": {"code": "adapter_failed", "message": "describe without qracer_adapter_protocol_max"}}),
            );
            return;
        }
        describe(if mode == "bad-protocol" {
            99
        } else {
            speaks as u32
        });
        return;
    }
    if op == "snapshot" {
        match mode.as_str() {
            "hang" => std::thread::sleep(Duration::from_secs(60)),
            "flood" => {
                let chunk = vec![b'x'; 1 << 20];
                let mut stdout = std::io::stdout();
                for _ in 0..10 {
                    if stdout.write_all(&chunk).is_err() {
                        return;
                    }
                }
                return;
            }
            "grandchild" => {
                spawn_grandchild(&args);
                std::thread::sleep(Duration::from_secs(60));
            }
            "orphan" => spawn_grandchild(&args),
            "garbage" => {
                println!("not json");
                return;
            }
            "fail" => {
                respond(
                    json!({"ok": false, "error": {"code": "permission_denied", "message": "accessibility permission missing"}}),
                );
                std::process::exit(3);
            }
            "stderr-flood" => {
                let mut stderr = std::io::stderr();
                for _ in 0..200 {
                    let _ = stderr.write_all(&[b'e'; 1024]);
                }
            }
            _ => {}
        }
    }

    match op.as_str() {
        "prepare" => {
            let identity = std::env::var("QRACER_FIXTURE_TAG")
                .ok()
                .or_else(|| params["target"].as_str().map(str::to_owned))
                .unwrap_or_else(|| "fake-external".into());
            let home_set = std::env::var_os("HOME").is_some();
            ok(json!({
                "target": {"identity": identity},
                "state": {"presses": 0, "home_set": home_set},
                // Claims a process it did not start; qracer must drop this.
                "owned": [{"pid": 1, "group": true}]
            }));
        }
        "snapshot" => ok(json!({"root": tree(state)})),
        "window" => ok(json!({"window": {"x": 10.0, "y": 20.0, "w": 300.0, "h": 200.0}})),
        "act" if params.get("point").is_some() => ok(json!({
            "input_class": "targeted-input",
            "foreground_switched": false,
            "focus_change_observed": false,
            "detail": {"point": params["point"]},
            "state": state
        })),
        "act" => {
            if params["element"] != 2 {
                respond(
                    json!({"ok": false, "error": {"code": "stale_ref", "message": "element is gone"}}),
                );
                return;
            }
            let presses = state["presses"].as_u64().unwrap_or(0) + 1;
            ok(json!({
                "input_class": "semantic",
                "foreground_switched": false,
                "focus_change_observed": null,
                "detail": {"presses": presses},
                "state": {"presses": presses}
            }));
        }
        "screenshot" => {
            let path = arg(&args, "--shot-file")
                .unwrap_or_else(|| params["dest"].as_str().unwrap().to_owned());
            std::fs::write(&path, PNG_1X1).unwrap();
            ok(json!({"path": path}));
        }
        "cleanup" => ok(json!({"released": ["fake external target"]})),
        other => respond(
            json!({"ok": false, "error": {"code": "unsupported", "message": format!("unknown op {other}")}}),
        ),
    }
}
