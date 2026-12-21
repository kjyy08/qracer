//! The `qracer` command line.

mod adapters;
mod commands;
mod output;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::output::Output;

#[derive(Debug, Parser)]
#[command(
    name = "qracer",
    version = commands::session::VERSION,
    about = "Verification CLI for AI agents"
)]
struct Cli {
    /// Print machine-readable JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Read and validate the feature map.
    Map(commands::map::MapArgs),
    /// Trusted QA profiles: list, show, validate, trust, diff, revoke, cache.
    Profile(commands::profile::ProfileArgs),
    /// Sandboxes of trusted profiles: up, down, list, status, logs, prune.
    Sandbox(commands::sandbox::SandboxArgs),
    /// Open a session: start or attach to the target and open an evidence bundle.
    Prepare(commands::session::PrepareArgs),
    /// Observe the target; returns refs of the form @<generation>:e<n>.
    Snapshot(commands::session::SnapshotArgs),
    /// Perform an action on an element of the latest snapshot or a point of the latest screenshot.
    Act(commands::session::ActArgs),
    /// Observe until a condition holds or the time is up.
    Wait(commands::session::WaitArgs),
    /// Save a screenshot into the evidence bundle.
    Shot(commands::session::ShotArgs),
    Record(commands::record::RecordArgs),
    /// Protect sensitive data on screen: no new PNG, black recording frames, no text in the evidence.
    Protect(commands::protect::ProtectArgs),
    /// List the tabs and popups the session's own tab opened, or switch to one.
    Tab(commands::session::TabArgs),
    /// Resume input after a person used the target app (needs a snapshot taken after their input).
    Resume(commands::session::ResumeArgs),
    /// Release a session's resources and finalize its evidence bundle.
    Cleanup(commands::session::CleanupArgs),
    /// Print the skills embedded in this binary.
    Skills(commands::skills::SkillsArgs),
    /// Inspect and aggregate evidence bundles.
    Evidence(commands::evidence::EvidenceArgs),
    /// Show or stop the background daemon.
    Daemon(commands::daemon::DaemonArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let out = Output::new(cli.json);
    let code = match cli.command {
        Command::Map(args) => commands::map::run(args, &out),
        Command::Profile(args) => commands::profile::run(args, &out),
        Command::Daemon(args) => commands::daemon::run(args, &out),
        Command::Skills(args) => commands::skills::run(args, &out),
        Command::Evidence(args) => commands::evidence::run(args, &out),
        command => {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("cannot start the async runtime: {error}");
                    return ExitCode::from(1);
                }
            };
            runtime.block_on(async {
                match command {
                    Command::Prepare(args) => commands::session::prepare(args, &out).await,
                    Command::Snapshot(args) => commands::session::snapshot(args, &out).await,
                    Command::Act(args) => commands::session::act(args, &out).await,
                    Command::Wait(args) => commands::session::wait(args, &out).await,
                    Command::Shot(args) => commands::session::shot(args, &out).await,
                    Command::Record(args) => commands::record::run(args, &out).await,
                    Command::Protect(args) => commands::protect::run(args, &out).await,
                    Command::Tab(args) => commands::session::tab(args, &out).await,
                    Command::Resume(args) => commands::session::resume(args, &out).await,
                    Command::Cleanup(args) => commands::session::cleanup(args, &out).await,
                    Command::Sandbox(args) => commands::sandbox::run(args, &out).await,
                    Command::Map(_)
                    | Command::Profile(_)
                    | Command::Daemon(_)
                    | Command::Skills(_)
                    | Command::Evidence(_) => {
                        unreachable!("handled above")
                    }
                }
            })
        }
    };
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
