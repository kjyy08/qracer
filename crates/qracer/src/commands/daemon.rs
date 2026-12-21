//! `qracer daemon status|stop` and the hidden `daemon serve`.

use std::time::Duration;

use clap::{Args, Subcommand};
use qracer_core::Error;
use qracer_daemon::{Client, Home, ServeOptions};
use serde_json::{Value, json};

use crate::adapters;
use crate::commands::session::VERSION;
use crate::output::Output;

#[derive(Debug, Args)]
pub struct DaemonArgs {
    #[command(subcommand)]
    command: DaemonCommand,
}

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    /// Show whether the daemon runs, its PID and open sessions.
    Status,
    /// Stop the daemon after cleaning up its sessions.
    Stop,
    /// Run the daemon (started automatically by other commands).
    #[command(hide = true)]
    Serve {
        /// Start in the background and return.
        #[arg(long)]
        detach: bool,
        /// Exit after this many idle seconds without sessions.
        #[arg(long)]
        idle_timeout_secs: Option<u64>,
    },
    #[command(hide = true)]
    CursorOverlay,
}

#[cfg(target_os = "macos")]
fn cursor_overlay() -> i32 {
    qracer_adapter_macos::overlay::run()
}

#[cfg(not(target_os = "macos"))]
fn cursor_overlay() -> i32 {
    2
}

fn runtime(threads: usize) -> std::io::Result<tokio::runtime::Runtime> {
    if threads <= 1 {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    } else {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .build()
    }
}

pub fn run(args: DaemonArgs, out: &Output) -> i32 {
    let home = Home::from_env();
    match args.command {
        DaemonCommand::Serve {
            detach,
            idle_timeout_secs,
        } => serve(home, detach, idle_timeout_secs),
        DaemonCommand::CursorOverlay => cursor_overlay(),
        DaemonCommand::Status => {
            let result = runtime(1).map_err(io_error).and_then(|rt| {
                rt.block_on(async {
                    match Client::connect_existing(&home, VERSION).await? {
                        Some(mut client) => client.call("status", json!({})).await,
                        None => Ok(json!({"running": false, "home": home.root()})),
                    }
                })
            });
            match result {
                Ok(data) => out.success(&data, || status_text(&data)),
                Err(error) => out.failure(&error),
            }
        }
        DaemonCommand::Stop => {
            let result = runtime(1).map_err(io_error).and_then(|rt| {
                rt.block_on(async { qracer_daemon::client::stop(&home, VERSION).await })
            });
            match result {
                Ok(pid) => {
                    let data = json!({"stopped": pid.is_some(), "pid": pid});
                    out.success(&data, || match pid {
                        Some(pid) => format!("daemon {pid} stopped"),
                        None => "daemon was not running".into(),
                    })
                }
                Err(error) => out.failure(&error),
            }
        }
    }
}

fn io_error(error: std::io::Error) -> Error {
    Error::adapter_failed(format!("cannot start the async runtime: {error}"))
}

fn status_text(data: &Value) -> String {
    if data["running"] != true {
        return format!(
            "daemon not running (home {})",
            data["home"].as_str().unwrap_or("-")
        );
    }
    let mut text = format!(
        "daemon {} running (version {}, protocol {}, idle timeout {}s, up {}s)\nhome {}\n",
        data["pid"],
        data["version"].as_str().unwrap_or("-"),
        data["protocol"],
        data["idle_timeout_secs"],
        data["uptime_secs"],
        data["home"].as_str().unwrap_or("-"),
    );
    let sessions = data["sessions"].as_array().cloned().unwrap_or_default();
    text.push_str(&format!("{} open session(s)\n", sessions.len()));
    for s in sessions {
        text.push_str(&format!(
            "  {} adapter={} generation={} evidence={}\n",
            s["session"].as_str().unwrap_or("-"),
            s["adapter"].as_str().unwrap_or("-"),
            s["generation"],
            s["evidence_dir"].as_str().unwrap_or("-"),
        ));
    }
    text
}

fn serve(home: Home, detach: bool, idle_timeout_secs: Option<u64>) -> i32 {
    if detach {
        return match qracer_daemon::spawn_detached(&home) {
            Ok(pid) => {
                println!("{pid}");
                0
            }
            Err(error) => {
                eprintln!("cannot start the daemon: {error}");
                3
            }
        };
    }
    init_logging();
    let mut options = ServeOptions::from_env();
    options.home = home;
    options.version = VERSION.to_owned();
    if let Some(secs) = idle_timeout_secs {
        options.idle_timeout = Duration::from_secs(secs);
    }
    let result =
        runtime(4).and_then(|rt| rt.block_on(qracer_daemon::serve(options, adapters::registry())));
    match result {
        Ok(_) => 0,
        Err(error) => {
            tracing::error!(%error, "daemon failed");
            3
        }
    }
}

fn init_logging() {
    let level = match std::env::var("QRACER_LOG").as_deref() {
        Ok("trace") => tracing::Level::TRACE,
        Ok("debug") => tracing::Level::DEBUG,
        Ok("warn") => tracing::Level::WARN,
        Ok("error") => tracing::Level::ERROR,
        _ => tracing::Level::INFO,
    };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
}
