use crate::output::Output;
use clap::{Args, Subcommand};
use serde_json::{Value, json};

/// Protect sensitive data on screen, with or without a recording: while a
/// session is protected new PNGs are refused, a recording shows black
/// frames, and the evidence keeps no text of the steps and snapshots.
#[derive(Debug, Args)]
pub struct ProtectArgs {
    #[command(subcommand)]
    command: ProtectCommand,
}

#[derive(Debug, Subcommand)]
enum ProtectCommand {
    /// Start protecting the session before sensitive data appears.
    Start {
        #[arg(long)]
        session: String,
        /// Opaque id for the interval (ASCII letters, digits, -, _, .).
        #[arg(long)]
        label: Option<String>,
    },
    /// End every protection of the session, including one a private
    /// browsing window started.
    End {
        #[arg(long)]
        session: String,
        #[arg(long)]
        label: Option<String>,
    },
    /// Show whether the session is protected and why.
    Status {
        #[arg(long)]
        session: String,
    },
}

pub async fn run(args: ProtectArgs, out: &Output) -> i32 {
    let params = match args.command {
        ProtectCommand::Start { session, label } => {
            json!({"action":"start", "session":session, "label":label})
        }
        ProtectCommand::End { session, label } => {
            json!({"action":"end", "session":session, "label":label})
        }
        ProtectCommand::Status { session } => json!({"action":"status", "session":session}),
    };
    match super::session::call::<Value>("protect", params).await {
        Ok(data) => out.success(&data, || serde_json::to_string_pretty(&data).unwrap()),
        Err(error) => out.failure(&error),
    }
}
