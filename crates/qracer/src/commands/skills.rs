//! `qracer skills list|get`: skills embedded in the binary.

use clap::{Args, Subcommand};
use qracer_core::Error;
use serde_json::json;

use crate::output::Output;

pub struct Skill {
    pub name: &'static str,
    pub content: &'static str,
    pub references: &'static [(&'static str, &'static str)],
}

macro_rules! reference {
    ($name:literal) => {
        (
            $name,
            include_str!(concat!(
                "../../../../skills/qracer/references/",
                $name,
                ".md"
            )),
        )
    };
}

/// Embedded skills with their reference documents (name, content).
pub const SKILLS: &[Skill] = &[Skill {
    name: "qracer",
    content: include_str!("../../../../skills/qracer/SKILL.md"),
    references: &[
        reference!("act"),
        reference!("errors"),
        reference!("evidence"),
        reference!("external"),
        reference!("feature-map"),
        reference!("macos"),
        reference!("privacy"),
        reference!("profiles-and-sandboxes"),
        reference!("recording"),
        reference!("vm"),
        reference!("web"),
        reference!("windows"),
    ],
}];

#[derive(Debug, Args)]
pub struct SkillsArgs {
    #[command(subcommand)]
    command: SkillsCommand,
}

#[derive(Debug, Subcommand)]
enum SkillsCommand {
    /// List the embedded skills.
    List,
    /// Print a skill's SKILL.md, or one of its reference documents.
    Get {
        #[arg(default_value = "qracer")]
        name: String,
        /// Print the reference document NAME (references/NAME.md) instead.
        #[arg(long, value_name = "NAME")]
        reference: Option<String>,
    },
}

fn names<'a>(items: impl Iterator<Item = &'a str>) -> String {
    items.collect::<Vec<_>>().join(", ")
}

pub fn run(args: SkillsArgs, out: &Output) -> i32 {
    match args.command {
        SkillsCommand::List => {
            let names: Vec<&str> = SKILLS.iter().map(|skill| skill.name).collect();
            out.success(&json!({"skills": names}), || names.join("\n"))
        }
        SkillsCommand::Get { name, reference } => {
            let Some(skill) = SKILLS.iter().find(|skill| skill.name == name) else {
                return out.failure(&Error::invalid_args(format!(
                    "no embedded skill {name:?}; available: {}",
                    names(SKILLS.iter().map(|skill| skill.name))
                )));
            };
            let content = match &reference {
                None => skill.content,
                Some(wanted) => match skill.references.iter().find(|(n, _)| n == wanted) {
                    Some((_, content)) => content,
                    None => {
                        return out.failure(&Error::invalid_args(format!(
                            "no reference {wanted:?} in skill {name:?}; available: {}",
                            names(skill.references.iter().map(|(n, _)| *n))
                        )));
                    }
                },
            };
            if out.is_json() {
                let mut data = json!({"name": skill.name, "content": content});
                if let Some(reference) = reference {
                    data["reference"] = json!(reference);
                }
                out.success(&data, String::new)
            } else {
                // Print verbatim so the output can be saved as the file it came from.
                print!("{content}");
                0
            }
        }
    }
}
