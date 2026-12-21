use std::collections::BTreeMap;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::resolve;
use super::scene::{Condition, Step, TargetSpec};
use super::validate::FeatureMap;
use crate::condition::{Expectation, Find};

pub fn run_id() -> String {
    ulid::Ulid::generate().to_string()
}

fn step_elements(step: &Step) -> Vec<&str> {
    fn condition(c: &Condition) -> Option<&str> {
        c.element.as_deref()
    }
    match step {
        Step::Act(act) => [
            act.element.as_deref(),
            act.fallback.as_ref().and_then(|f| f.element.as_deref()),
            act.expect.as_ref().and_then(condition),
        ]
        .into_iter()
        .flatten()
        .collect(),
        Step::Expect(c) | Step::Wait(c) => condition(c).into_iter().collect(),
        Step::Shot(shot) => shot.element.as_deref().into_iter().collect(),
        Step::Snapshot(_) => Vec::new(),
    }
}

pub fn step_definition(map: &FeatureMap, step: &Step) -> Value {
    let mut elements = BTreeMap::new();
    let mut pending: Vec<String> = step_elements(step).into_iter().map(str::to_owned).collect();
    while let Some(id) = pending.pop() {
        if elements.contains_key(&id) || elements.len() > 64 {
            continue;
        }
        let definition = match map.element(&id) {
            Some((_, element)) => {
                if let Some(parent) = &element.within {
                    pending.push(parent.clone());
                }
                json!({"find": element.find, "within": element.within, "nth": element.nth})
            }
            None => Value::Null,
        };
        elements.insert(id, definition);
    }
    json!({"step": step, "elements": elements})
}

pub fn step_digest(map: &FeatureMap, step: &Step) -> String {
    let bytes = serde_json::to_vec(&step_definition(map, step)).unwrap_or_default();
    Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn scene_step_digest(map: &FeatureMap, scene: &super::scene::SceneFile, step: &Step) -> String {
    match super::maintenance::epoch(map, scene) {
        None => step_digest(map, step),
        Some(epoch) => super::transaction::digest(
            serde_json::to_vec(
                &json!({"definition": step_definition(map, step), "context": epoch}),
            )
            .unwrap_or_default(),
        ),
    }
}

pub fn condition_expectation(
    map: &FeatureMap,
    condition: &Condition,
) -> Result<Expectation, String> {
    let find = match (&condition.find, &condition.element) {
        (Some(find), _) => find.clone(),
        (None, Some(id)) => {
            resolve::selector(
                map,
                TargetSpec {
                    find: None,
                    element: Some(id),
                    within: None,
                    nth: None,
                },
            )?
            .find
        }
        (None, None) => Find::default(),
    };
    Ok(Expectation {
        find,
        state: condition.state,
        count: condition.count,
    })
}

pub fn map_identity(root: &std::path::Path) -> std::io::Result<Value> {
    let root = root.canonicalize()?;
    let mut files = BTreeMap::new();
    if root.join("qracer.toml").is_file() {
        files.insert(
            "qracer.toml".to_owned(),
            std::fs::read(root.join("qracer.toml"))?,
        );
    }
    for (dir, extension) in [("features", "md"), ("scenes", "toml")] {
        if !root.join(dir).is_dir() {
            continue;
        }
        for entry in std::fs::read_dir(root.join(dir))? {
            let path = entry?.path();
            if path.is_file() && path.extension().is_some_and(|ext| ext == extension) {
                files.insert(
                    format!("{dir}/{}", path.file_name().unwrap().to_string_lossy()),
                    std::fs::read(path)?,
                );
            }
        }
    }
    let mut hash = Sha256::new();
    for (path, bytes) in files {
        hash.update((path.len() as u64).to_be_bytes());
        hash.update(path.as_bytes());
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }
    Ok(
        json!({"root": root, "sha256": hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>()}),
    )
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn map_identity_tracks_bytes_and_ignores_evidence() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("features")).unwrap();
        let file = dir.path().join("features/a.md");
        std::fs::write(&file, "first").unwrap();
        let first = map_identity(dir.path()).unwrap();
        std::fs::write(dir.path().join("steps.jsonl"), "evidence").unwrap();
        assert_eq!(first, map_identity(dir.path()).unwrap());
        std::fs::write(&file, "other").unwrap();
        assert_ne!(first["sha256"], map_identity(dir.path()).unwrap()["sha256"]);
    }
}
