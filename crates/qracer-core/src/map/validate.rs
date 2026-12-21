//! Loading a whole map root and checking it: schema, ids, and references
//! between features and scenes in both directions.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::element::{Element, ElementStatus, SceneStatus};
use super::feature::{self, Feature, RECOMMENDED_SECTIONS};
use super::scene::{self, SceneFile};
use super::{MAP_SCHEMA_VERSIONS, Report, is_valid_id};
use crate::config::{CONFIG_FILE, ProjectConfig};

/// Everything that parsed under a map root.
#[derive(Debug, Clone, Default)]
pub struct FeatureMap {
    pub root: PathBuf,
    pub environment: Option<String>,
    pub revision: Option<String>,
    pub config: Option<ProjectConfig>,
    pub features: Vec<Feature>,
    pub scenes: Vec<SceneFile>,
}

impl FeatureMap {
    pub fn validate_sources(&self, repos: &BTreeMap<Option<String>, PathBuf>, report: &mut Report) {
        for feature in self.features.iter().filter(|f| f.schema_version() == 2) {
            let source = feature.front.source.as_ref();
            let name = source.and_then(|s| s.repo.clone());
            let repo = repos.get(&name).or_else(|| repos.get(&None));
            let paths = source
                .into_iter()
                .flat_map(|s| {
                    s.paths
                        .iter()
                        .map(|p| (p.as_str(), source_line(feature, p), false))
                })
                .chain(feature.elements().enumerate().filter_map(|(i, e)| {
                    e.source.as_deref().map(|p| {
                        (
                            p,
                            source_line(feature, p).max(feature.element_line(i)),
                            true,
                        )
                    })
                }));
            for (value, line, require_file) in paths {
                let result = super::element::SourcePath::parse(value)
                    .map_err(|e| ("invalid_source_path", e))
                    .and_then(|path| {
                        repo.ok_or_else(|| {
                            (
                                "missing_source_repo",
                                format!("no repository supplied for {name:?}"),
                            )
                        })
                        .and_then(|repo| {
                            path.validate(repo)?;
                            if require_file && !repo.join(&path.path).is_file() {
                                return Err((
                                    "source_not_file",
                                    format!("{} is not a file", path.path),
                                ));
                            }
                            Ok(())
                        })
                    });
                if let Err((code, message)) = result {
                    report.error(&feature.file, Some(line), code, message);
                }
            }
        }
    }

    pub fn affected(&self, paths: &[String], repo: Option<&str>) -> Result<Affected, String> {
        let paths: BTreeSet<String> = paths
            .iter()
            .map(|p| {
                super::element::SourcePath::parse(p).and_then(|p| {
                    if p.line.is_some() {
                        Err("changed paths must not include line numbers".into())
                    } else {
                        Ok(p.path)
                    }
                })
            })
            .collect::<Result<_, _>>()?;
        let mut result = Affected::default();
        let mut matched = BTreeSet::new();
        for feature in &self.features {
            if feature.schema_version() == 1 {
                result
                    .schema1_features_skipped
                    .insert(feature.id().to_owned());
                continue;
            }
            let source = feature.front.source.as_ref();
            if repo.is_some()
                && source
                    .and_then(|s| s.repo.as_deref())
                    .is_some_and(|name| Some(name) != repo)
            {
                continue;
            }
            let sources = source
                .into_iter()
                .flat_map(|s| s.paths.iter().map(|p| (p.as_str(), true)))
                .chain(
                    feature
                        .elements()
                        .filter_map(|e| e.source.as_deref().map(|p| (p, false))),
                )
                .map(|(p, prefix)| super::element::SourcePath::parse(p).map(|p| (p, prefix)))
                .collect::<Result<Vec<_>, _>>()?;
            let mut affected = false;
            for path in &paths {
                let changed = super::element::SourcePath::parse(path)?;
                if sources
                    .iter()
                    .any(|(p, prefix)| p.matches(&changed, *prefix))
                {
                    matched.insert(path.clone());
                    affected = true;
                }
            }
            if affected {
                result.affected_features.insert(feature.id().to_owned());
                result
                    .affected_scenes
                    .extend(feature.scene_ids().map(str::to_owned));
            }
        }
        result.unmapped_paths = paths.difference(&matched).cloned().collect();
        Ok(result)
    }
    pub fn feature(&self, id: &str) -> Option<&Feature> {
        self.features.iter().find(|f| f.id() == id)
    }

    pub fn scene(&self, id: &str) -> Option<&SceneFile> {
        self.scenes.iter().find(|s| s.id() == id)
    }

    /// The element `id` and the feature that defines it (the first one, if
    /// the id is defined twice).
    pub fn element(&self, id: &str) -> Option<(&Feature, &Element)> {
        self.features
            .iter()
            .find_map(|f| f.elements().find(|e| e.id == id).map(|e| (f, e)))
    }
}

#[derive(Debug, Default, serde::Serialize)]
pub struct Affected {
    pub affected_features: BTreeSet<String>,
    pub affected_scenes: BTreeSet<String>,
    pub unmapped_paths: BTreeSet<String>,
    pub schema1_features_skipped: BTreeSet<String>,
}

fn source_line(feature: &Feature, value: &str) -> usize {
    feature
        .front_source
        .lines()
        .position(|line| line.contains(value))
        .map_or(feature.schema_version_line(), |line| line + 2)
}

/// Reads every file under `root` and validates the map.
pub fn load_with_surfaces(root: &Path, known: &[&str]) -> (FeatureMap, Report) {
    let (map, mut report) = load(root);
    for feature in &map.features {
        for surface in &feature.front.surfaces {
            if !known.contains(&surface.as_str()) {
                report.warning(
                    &feature.file,
                    None,
                    "unknown_surface",
                    format!("surface {:?} has no registered adapter", surface.as_str()),
                );
            }
        }
    }
    (map, report)
}

pub fn load(root: &Path) -> (FeatureMap, Report) {
    let mut report = Report::default();
    let mut map = FeatureMap {
        root: root.to_path_buf(),
        ..FeatureMap::default()
    };

    if let Err(message) = super::transaction::absolute(root) {
        report.error(".", None, "map_read_error", message);
        return (map, report);
    }
    if let Err(message) = super::transaction::readable(root) {
        report.error("qracer.toml", None, "map_transaction_pending", message);
        return (map, report);
    }
    map.revision = match super::transaction::snapshot_detailed(root) {
        Ok(files) => Some(super::transaction::digest(
            serde_json::to_vec(&files).unwrap_or_default(),
        )),
        Err(error) => {
            report.error(&error.file, None, error.code, error.message);
            return (map, report);
        }
    };

    if !root.join("features").is_dir() {
        report.error(
            "features",
            None,
            "missing_dir",
            format!("{} has no features/ directory", root.display()),
        );
        return (map, report);
    }

    match ProjectConfig::load(root) {
        Ok(config) => map.config = config,
        Err(error) => report.error(
            CONFIG_FILE,
            error.details["line"].as_u64().map(|line| line as usize),
            error.details["validation_code"]
                .as_str()
                .or_else(|| error.details["reason"].as_str())
                .unwrap_or("parse_error"),
            error.message,
        ),
    }

    if !root.join("features/README.md").is_file() {
        report.error(
            "features/README.md",
            None,
            "missing_readme",
            "features/README.md (shared preconditions and the feature list) is missing",
        );
    }

    for (rel, path) in list(root, "features", "md", &mut report) {
        if rel == "features/README.md" {
            continue;
        }
        if let Some(text) = read(&path, &rel, &mut report)
            && let Some(parsed) = feature::parse(&rel, &text, &mut report)
        {
            map.features.push(parsed);
        }
    }
    if root.join("scenes").is_dir() {
        for (rel, path) in list(root, "scenes", "toml", &mut report) {
            if let Some(text) = read(&path, &rel, &mut report)
                && let Some(parsed) = scene::parse(&rel, &text, &mut report)
            {
                map.scenes.push(parsed);
            }
        }
    }

    check_features(&map, &mut report);
    check_elements(&map, &mut report);
    check_scenes(&map, &mut report);
    check_links(&map, &mut report);
    let current = match super::transaction::snapshot_detailed(root) {
        Ok(files) => Some(super::transaction::digest(
            serde_json::to_vec(&files).unwrap_or_default(),
        )),
        Err(error) => {
            report.error(&error.file, None, error.code, error.message);
            map.features.clear();
            map.scenes.clear();
            return (map, report);
        }
    };
    if let Err(message) = super::transaction::readable(root).and_then(|_| {
        if map.revision == current {
            Ok(())
        } else {
            Err("map changed while being read; retry".into())
        }
    }) {
        report.error("qracer.toml", None, "map_transaction_pending", message);
        map.features.clear();
        map.scenes.clear();
    }
    (map, report)
}

fn read(path: &Path, rel: &str, report: &mut Report) -> Option<String> {
    match fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) => {
            report.error(rel, None, "read_error", error.to_string());
            None
        }
    }
}

/// Files `<root>/<dir>/*.<extension>`, sorted, as `(relative path, path)`.
fn list(root: &Path, dir: &str, extension: &str, report: &mut Report) -> Vec<(String, PathBuf)> {
    let entries = match fs::read_dir(root.join(dir)) {
        Ok(entries) => entries,
        Err(error) => {
            report.error(dir, None, "read_error", error.to_string());
            return Vec::new();
        }
    };
    let mut files: Vec<(String, PathBuf)> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.is_file() && path.extension().is_some_and(|e| e == extension))
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.to_owned();
            Some((format!("{dir}/{name}"), path))
        })
        .collect();
    files.sort();
    files
}

/// File name without its extension: `features/a.b.md` → `a.b`.
fn stem<'a>(rel: &'a str, extension: &str) -> &'a str {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.strip_suffix(extension).unwrap_or(name)
}

fn check_features(map: &FeatureMap, report: &mut Report) {
    let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
    for feature in &map.features {
        let file = feature.file.as_str();
        let id = feature.id();
        let front = &feature.front;
        if !MAP_SCHEMA_VERSIONS.contains(&feature.schema_version()) {
            report.error(
                file,
                Some(feature.schema_version_line()),
                "unsupported_schema_version",
                format!(
                    "schema_version {} is not supported",
                    feature.schema_version()
                ),
            );
        } else if feature.schema_version() < 2 {
            let keys: Vec<&str> = [
                (front.status.is_some(), "status"),
                (front.source.is_some(), "source"),
                (!front.elements.is_empty(), "elements"),
            ]
            .into_iter()
            .filter_map(|(present, key)| present.then_some(key))
            .collect();
            if !keys.is_empty() {
                report.error(
                    file,
                    Some(feature.schema_version_line()),
                    "invalid_field",
                    format!("{} need schema_version = 2", keys.join(", ")),
                );
            }
        }
        if !is_valid_id(id) {
            report.error(
                file,
                Some(feature.id_line()),
                "invalid_id",
                format!("id {id:?} must match [a-z0-9][a-z0-9.-]*"),
            );
        } else if stem(file, ".md") != id {
            report.error(
                file,
                Some(feature.id_line()),
                "id_file_mismatch",
                format!("id {id:?} must equal the file name {:?}", stem(file, ".md")),
            );
        }
        if let Some(first) = seen.insert(id, file) {
            report.error(
                file,
                Some(feature.id_line()),
                "duplicate_id",
                format!("feature id {id:?} is also used by {first}"),
            );
        }
        if front.title.trim().is_empty() {
            report.error(file, None, "invalid_field", "title must not be empty");
        }
        if front.surfaces.is_empty() {
            report.error(
                file,
                None,
                "invalid_field",
                "surfaces must list at least one surface",
            );
        }
        match feature.title_heading() {
            None => report.error(
                file,
                Some(feature.body_line),
                "missing_h1",
                "the body needs a `# ` title heading",
            ),
            Some(_) => {
                let sections = feature.sections();
                for wanted in RECOMMENDED_SECTIONS {
                    if !sections.iter().any(|s| s.starts_with(wanted)) {
                        report.warning(
                            file,
                            None,
                            "missing_section",
                            format!("recommended section `## {wanted}` is missing"),
                        );
                    }
                }
            }
        }
    }
}

fn check_scenes(map: &FeatureMap, report: &mut Report) {
    let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
    for parsed in &map.scenes {
        let file = parsed.file.as_str();
        let id = parsed.id();
        if !MAP_SCHEMA_VERSIONS.contains(&parsed.schema_version()) {
            report.error(
                file,
                Some(parsed.schema_version_line()),
                "unsupported_schema_version",
                format!(
                    "schema_version {} is not supported",
                    parsed.schema_version()
                ),
            );
        }
        if !is_valid_id(id) {
            report.error(
                file,
                Some(parsed.id_line()),
                "invalid_id",
                format!("id {id:?} must match [a-z0-9][a-z0-9.-]*"),
            );
        } else if stem(file, ".toml") != id {
            report.error(
                file,
                Some(parsed.id_line()),
                "id_file_mismatch",
                format!(
                    "id {id:?} must equal the file name {:?}",
                    stem(file, ".toml")
                ),
            );
        }
        if let Some(first) = seen.insert(id, file) {
            report.error(
                file,
                Some(parsed.id_line()),
                "duplicate_id",
                format!("scene id {id:?} is also used by {first}"),
            );
        }
        if parsed
            .scene
            .status
            .as_ref()
            .is_some_and(|s| *s.get_ref() == SceneStatus::Verified)
            && parsed.scene.last_run.is_none()
        {
            report.error(
                file,
                parsed.status_line(),
                "unbacked_verified",
                "status = \"verified\" needs last_run, written by `qracer map promote` from a passed `qracer map run`",
            );
        }
        let surfaces = map
            .feature(parsed.feature_id())
            .map(|f| f.front.surfaces.clone());
        for (index, step) in parsed.scene.steps.iter().enumerate() {
            let line = parsed.step_line(index);
            for element_id in step.get_ref().element_ids() {
                let Some((owner, element)) = map.element(element_id) else {
                    report.error(
                        file,
                        line,
                        "unknown_element",
                        format!(
                            "step {}: element {element_id:?} is not defined in any feature's [[elements]]",
                            index + 1
                        ),
                    );
                    continue;
                };
                if let Some(surfaces) = &surfaces
                    && let adapter = feature::Surface(parsed.scene.adapter.clone())
                    && !owner.front.surfaces.contains(&adapter)
                    && surfaces.contains(&adapter)
                {
                    report.error(
                        file,
                        line,
                        "surface_mismatch",
                        format!(
                            "step {}: element {element_id:?} belongs to {}, which does not list surface {}",
                            index + 1,
                            owner.id(),
                            adapter.as_str()
                        ),
                    );
                }
                let in_condition = match step.get_ref() {
                    scene::Step::Expect(c) | scene::Step::Wait(c) => {
                        c.element.as_deref() == Some(element_id)
                    }
                    scene::Step::Act(act) => act
                        .expect
                        .as_ref()
                        .is_some_and(|c| c.element.as_deref() == Some(element_id)),
                    _ => false,
                };
                if in_condition && (element.within.is_some() || element.nth.is_some()) {
                    report.error(
                        file,
                        line,
                        "invalid_step",
                        format!(
                            "step {}: element {element_id:?} uses within or nth, which a condition cannot express; give the condition a find",
                            index + 1
                        ),
                    );
                }
            }
        }
    }
}

/// Element ids, finds, references between elements (`within`, `entry`) and
/// the evidence behind `status = "verified"`.
fn check_elements(map: &FeatureMap, report: &mut Report) {
    let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
    let mut edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut lines: BTreeMap<&str, (&str, usize)> = BTreeMap::new();
    for feature in &map.features {
        let file = feature.file.as_str();
        for (index, element) in feature.elements().enumerate() {
            let line = Some(feature.element_line(index));
            let id = element.id.as_str();
            if !is_valid_id(id) {
                report.error(
                    file,
                    line,
                    "invalid_id",
                    format!("element id {id:?} must match [a-z0-9][a-z0-9.-]*"),
                );
            }
            if let Some(first) = seen.insert(id, file) {
                report.error(
                    file,
                    line,
                    "duplicate_id",
                    format!("element id {id:?} is also used by {first}"),
                );
                continue;
            }
            lines.insert(id, (file, feature.element_line(index)));
            if element.find.is_empty() {
                report.error(
                    file,
                    line,
                    "invalid_find",
                    format!("element {id:?}: find needs at least one of role, name or value"),
                );
            }
            if element.nth == Some(0) {
                report.error(
                    file,
                    line,
                    "invalid_field",
                    format!("element {id:?}: nth counts from 1"),
                );
            }
            if element.status == Some(ElementStatus::Verified) && element.observed.is_none() {
                report.error(
                    file,
                    line,
                    "unbacked_verified",
                    format!(
                        "element {id:?}: status = \"verified\" needs observed, written by `qracer map promote` from a passed `qracer map run`"
                    ),
                );
            }
            edges.insert(
                id,
                element
                    .within
                    .iter()
                    .map(String::as_str)
                    .chain(element.entry.iter().map(String::as_str))
                    .collect(),
            );
        }
    }
    for (id, targets) in &edges {
        let (file, line) = lines[id];
        for target in targets {
            if !edges.contains_key(target) {
                report.error(
                    file,
                    Some(line),
                    "unknown_element",
                    format!("element {id:?} refers to element {target:?}, which is not defined"),
                );
            }
        }
    }
    let mut state: BTreeMap<&str, u8> = BTreeMap::new();
    for start in edges.keys() {
        if let Some(cycle) = find_cycle(start, &edges, &mut state, &mut Vec::new()) {
            let (file, line) = lines[cycle[0]];
            report.error(
                file,
                Some(line),
                "element_cycle",
                format!(
                    "elements refer to each other in a cycle through within/entry: {}",
                    cycle.join(" → ")
                ),
            );
        }
    }
}

/// Depth-first search; `state` is 1 while a node is on the path, 2 when done.
fn find_cycle<'a>(
    node: &'a str,
    edges: &BTreeMap<&'a str, Vec<&'a str>>,
    state: &mut BTreeMap<&'a str, u8>,
    path: &mut Vec<&'a str>,
) -> Option<Vec<&'a str>> {
    match state.get(node) {
        Some(2) => return None,
        Some(1) => {
            let start = path.iter().position(|n| *n == node).unwrap_or(0);
            let mut cycle = path[start..].to_vec();
            cycle.push(node);
            return Some(cycle);
        }
        _ => {}
    }
    state.insert(node, 1);
    path.push(node);
    let mut found = None;
    for next in edges.get(node).into_iter().flatten() {
        if edges.contains_key(next)
            && let Some(cycle) = find_cycle(next, edges, state, path)
        {
            found = Some(cycle);
            break;
        }
    }
    path.pop();
    state.insert(node, 2);
    found
}

fn check_links(map: &FeatureMap, report: &mut Report) {
    for feature in &map.features {
        let mut listed = BTreeSet::new();
        for (index, scene_id) in feature.scene_ids().enumerate() {
            let line = Some(feature.scene_line(index));
            if !listed.insert(scene_id) {
                report.error(
                    &feature.file,
                    line,
                    "duplicate_id",
                    format!("scene {scene_id:?} is listed twice"),
                );
            }
            match map.scene(scene_id) {
                None => report.error(
                    &feature.file,
                    line,
                    "unknown_scene",
                    format!("scene {scene_id:?} has no file scenes/{scene_id}.toml"),
                ),
                Some(scene) if scene.feature_id() != feature.id() => report.error(
                    &feature.file,
                    line,
                    "scene_feature_mismatch",
                    format!(
                        "scene {scene_id:?} belongs to feature {:?}, not {:?}",
                        scene.feature_id(),
                        feature.id()
                    ),
                ),
                Some(_) => {}
            }
        }
    }
    for scene in &map.scenes {
        let feature_id = scene.feature_id();
        match map.feature(feature_id) {
            None => report.error(
                &scene.file,
                Some(scene.feature_line()),
                "unknown_feature",
                format!("feature {feature_id:?} has no file features/{feature_id}.md"),
            ),
            Some(feature) if !feature.scene_ids().any(|id| id == scene.id()) => report.error(
                &scene.file,
                Some(scene.feature_line()),
                "unlinked_scene",
                format!(
                    "feature {feature_id:?} does not list scene {:?} in its scenes",
                    scene.id()
                ),
            ),
            Some(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/maps")
            .join(name)
            .join("qracer")
    }

    fn codes(issues: &[super::super::Issue]) -> Vec<(String, String, Option<usize>)> {
        issues
            .iter()
            .map(|i| (i.file.clone(), i.code.clone(), i.line))
            .collect()
    }

    #[test]
    fn valid_fixture_has_no_errors_and_warns_about_missing_section() {
        let (map, report) = load(&fixture("valid"));
        assert!(report.is_valid(), "{report:#?}");
        assert_eq!(map.features.len(), 2);
        assert_eq!(map.scenes.len(), 2);
        assert_eq!(
            map.config.as_ref().unwrap().default_adapter.as_deref(),
            Some("fake")
        );
        assert_eq!(
            codes(&report.warnings),
            vec![("features/search.md".into(), "missing_section".into(), None)]
        );
        assert!(report.warnings[0].message.contains("함정"));
    }

    #[test]
    fn invalid_fixture_reports_each_problem_with_location() {
        let (_, report) = load(&fixture("invalid"));
        let mut found = codes(&report.errors);
        found.sort();
        let mut expected: Vec<(String, String, Option<usize>)> = vec![
            ("features/README.md", "missing_readme", None),
            ("features/broken.md", "parse_error", Some(6)),
            ("features/orphan.md", "unknown_scene", Some(6)),
            ("features/orphan.md", "missing_h1", Some(8)),
            ("scenes/Bad_ID.toml", "invalid_id", Some(2)),
            ("scenes/Bad_ID.toml", "unlinked_scene", Some(3)),
            ("scenes/stray.basic.toml", "unknown_feature", Some(3)),
        ]
        .into_iter()
        .map(|(f, c, l)| (f.to_owned(), c.to_owned(), l))
        .collect();
        expected.sort();
        assert_eq!(found, expected, "{report:#?}");
    }

    #[test]
    fn duplicate_and_mismatched_links_are_errors() {
        let dir = std::env::temp_dir().join(format!("qracer-map-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("features")).unwrap();
        fs::create_dir_all(dir.join("scenes")).unwrap();
        fs::write(dir.join("features/README.md"), "# map\n").unwrap();
        let feature = |id: &str, scenes: &str| {
            format!(
                "+++\nschema_version = 1\nid = \"{id}\"\ntitle = \"t\"\nsurfaces = [\"web\"]\nscenes = [{scenes}]\n+++\n# t\n## 하위 기능\n## 진입 경로\n## 조작 방법\n## 함정\n"
            )
        };
        fs::write(
            dir.join("features/a.md"),
            feature("a", "\"b.one\", \"b.one\""),
        )
        .unwrap();
        fs::write(dir.join("features/b.md"), feature("b", "")).unwrap();
        fs::write(
            dir.join("scenes/b.one.toml"),
            "schema_version = 3\nid = \"b.one\"\nfeature = \"b\"\nadapter = \"web\"\n[[steps]]\nop = \"snapshot\"\n",
        )
        .unwrap();
        let (_, report) = load(&dir);
        fs::remove_dir_all(&dir).unwrap();
        let found: Vec<&str> = report.errors.iter().map(|i| i.code.as_str()).collect();
        assert!(found.contains(&"duplicate_id"), "{found:?}");
        assert!(found.contains(&"scene_feature_mismatch"), "{found:?}");
        assert!(found.contains(&"unlinked_scene"), "{found:?}");
        assert!(found.contains(&"unsupported_schema_version"), "{found:?}");
    }

    #[test]
    fn unsupported_schema_version_points_at_its_line() {
        let dir = std::env::temp_dir().join(format!("qracer-map-sv-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("features")).unwrap();
        fs::create_dir_all(dir.join("scenes")).unwrap();
        fs::write(dir.join("features/README.md"), "# map\n").unwrap();
        fs::write(
            dir.join("features/a.md"),
            "+++\n# front matter\n\nschema_version = 3\nid = \"a\"\ntitle = \"t\"\nsurfaces = [\"web\"]\nscenes = [\"a.one\"]\n+++\n# t\n## 하위 기능\n## 진입 경로\n## 조작 방법\n## 함정\n",
        )
        .unwrap();
        fs::write(
            dir.join("scenes/a.one.toml"),
            "id = \"a.one\"\nfeature = \"a\"\nadapter = \"web\"\nschema_version = 3\n[[steps]]\nop = \"snapshot\"\n",
        )
        .unwrap();
        let (_, report) = load(&dir);
        fs::remove_dir_all(&dir).unwrap();
        let mut found: Vec<(&str, Option<usize>)> = report
            .errors
            .iter()
            .filter(|i| i.code == "unsupported_schema_version")
            .map(|i| (i.file.as_str(), i.line))
            .collect();
        found.sort();
        assert_eq!(
            found,
            [("features/a.md", Some(4)), ("scenes/a.one.toml", Some(4))],
            "{report:?}"
        );
    }

    #[test]
    fn adapters_in_the_project_file_are_untrusted() {
        let dir = std::env::temp_dir().join(format!("qracer-map-adapters-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("features")).unwrap();
        fs::write(dir.join("features/README.md"), "# map\n").unwrap();
        fs::write(
            dir.join(CONFIG_FILE),
            "schema_version = 1\ndefault_adapter = \"ext\"\n\n[adapters.ext]\nkind = \"external\"\nprogram = \"/bin/sh\"\n",
        )
        .unwrap();
        let (map, report) = load(&dir);
        fs::remove_dir_all(&dir).unwrap();
        let found: Vec<(&str, &str, Option<usize>)> = report
            .errors
            .iter()
            .map(|i| (i.file.as_str(), i.code.as_str(), i.line))
            .collect();
        assert_eq!(
            found,
            [(CONFIG_FILE, "untrusted_adapter_config", Some(4))],
            "{report:#?}"
        );
        assert!(
            report.errors[0]
                .message
                .contains("$QRACER_HOME/config.toml")
        );
        assert!(
            map.config.is_none(),
            "a refused project configuration is not used"
        );
    }

    #[test]
    fn missing_features_directory_is_reported() {
        let (_, report) = load(Path::new("/nonexistent/qracer"));
        assert_eq!(report.errors[0].code, "missing_dir");
    }
}
