//! Stamps `qracer --version` with the commit and its date, e.g.
//! `0.1.0 (8a779de 2026-12-08)`. `QRACER_GIT_SHA` / `QRACER_GIT_DATE` in the
//! build environment override both (builds from a source archive); without
//! git the stamp is `unknown`.

use std::path::PathBuf;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn main() {
    println!("cargo:rerun-if-env-changed=QRACER_GIT_SHA");
    println!("cargo:rerun-if-env-changed=QRACER_GIT_DATE");
    if let Some(dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        let dir = PathBuf::from(dir);
        println!("cargo:rerun-if-changed={}", dir.join("HEAD").display());
        if let Some(common) = git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]) {
            let common = PathBuf::from(common);
            println!(
                "cargo:rerun-if-changed={}",
                common.join("packed-refs").display()
            );
            if let Some(head_ref) = git(&["symbolic-ref", "-q", "HEAD"]) {
                println!("cargo:rerun-if-changed={}", common.join(head_ref).display());
            }
        }
    }
    let sha = std::env::var("QRACER_GIT_SHA")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| git(&["rev-parse", "--short=7", "HEAD"]))
        .unwrap_or_else(|| "unknown".to_owned());
    let date = std::env::var("QRACER_GIT_DATE")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            git(&[
                "log",
                "-1",
                "--format=%cd",
                "--date=format:%Y-%m-%d",
                "HEAD",
            ])
        })
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=QRACER_GIT_SHA={sha}");
    println!("cargo:rustc-env=QRACER_GIT_DATE={date}");
}
