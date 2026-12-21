use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use toml::Spanned;

use super::element::SourcePath;
use super::transaction::{self, Files, digest};
use super::{FeatureMap, Report};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Environment {
    pub target: toml::Table,
    #[serde(default)]
    pub results: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub version: u32,
    #[serde(default)]
    pub repositories: BTreeMap<String, String>,
    #[serde(default)]
    pub applied: BTreeSet<String>,
    #[serde(default)]
    pub sources: BTreeMap<String, String>,
    #[serde(default)]
    pub epochs: BTreeMap<String, String>,
    #[serde(default)]
    pub history: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub environments: BTreeMap<String, Environment>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: 1,
            repositories: BTreeMap::new(),
            applied: BTreeSet::new(),
            sources: BTreeMap::new(),
            epochs: BTreeMap::new(),
            history: BTreeMap::new(),
            environments: BTreeMap::new(),
        }
    }
}

impl State {
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err("unsupported map maintenance version".into());
        }
        for name in self.environments.keys() {
            if !super::is_valid_id(name) {
                return Err(format!("invalid environment ID {name:?}"));
            }
        }
        Ok(())
    }
}

pub fn state(map: &FeatureMap) -> State {
    map.config
        .as_ref()
        .and_then(|c| c.maintenance.clone())
        .unwrap_or_default()
}

pub fn state_text(config: &str, state: &State) -> Result<String, String> {
    let mut text = String::new();
    let mut managed = false;
    for line in config.split_inclusive('\n') {
        let trim = line.trim();
        if trim.starts_with('[') {
            let header = trim
                .trim_start_matches('[')
                .split(']')
                .next()
                .unwrap_or_default();
            managed = header == "maintenance" || header.starts_with("maintenance.");
        }
        if !managed {
            text.push_str(line);
        }
    }
    if text.is_empty() {
        text.push_str("schema_version = 1\n");
    }
    if !text.ends_with('\n') {
        text.push('\n');
    }
    #[derive(Serialize)]
    struct Wrapper<'a> {
        maintenance: &'a State,
    }
    text.push_str(&toml::to_string(&Wrapper { maintenance: state }).map_err(|e| e.to_string())?);
    Ok(text)
}

pub fn environment(map: &FeatureMap, name: Option<&str>) -> Result<FeatureMap, String> {
    let mut map = map.clone();
    if let Some(name) = name {
        let state = state(&map);
        let env = state
            .environments
            .get(name)
            .ok_or_else(|| format!("unknown environment {name:?}"))?;
        for scene in &mut map.scenes {
            scene.scene.target = Some(env.target.clone());
        }
        map.environment = Some(name.to_owned());
    }
    Ok(map)
}

pub fn epoch(map: &FeatureMap, scene: &super::scene::SceneFile) -> Option<Value> {
    let state = state(map);
    let epoch = state.epochs.get(scene.id());
    if epoch.is_none()
        && map.environment.is_none()
        && !state.sources.contains_key(scene.scene.feature.get_ref())
    {
        return None;
    }
    Some(
        json!({"epoch": epoch, "environment": map.environment, "target": scene.scene.target, "adapter": scene.scene.adapter, "input": scene.scene.input}),
    )
}

pub fn source_signature(feature: &super::Feature) -> String {
    digest(serde_json::to_vec(&json!({"source": feature.front.source, "elements": feature.elements().map(|e| (&e.id, &e.source)).collect::<Vec<_>>()})).unwrap_or_default())
}

#[derive(Debug, Clone, Default)]
pub struct Init {
    pub surface: String,
    pub feature: Option<String>,
    pub title: Option<String>,
    pub source: Option<String>,
    pub role: Option<String>,
    pub name: Option<String>,
    pub target: Option<toml::Table>,
    pub environment: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Change {
    pub id: String,
    pub reason: String,
    pub files: Vec<String>,
    pub conflicts: Vec<String>,
    pub selected: bool,
    pub required_by: Vec<String>,
    pub diff: String,
}

#[derive(Debug, Serialize)]
pub struct Plan {
    pub plan_id: String,
    pub root: PathBuf,
    pub repository: PathBuf,
    pub base: Option<String>,
    pub head: Option<String>,
    pub changes: Vec<Change>,
    pub candidates: Vec<Value>,
    pub revalidation: BTreeSet<String>,
    #[serde(skip)]
    pub before: Files,
    #[serde(skip)]
    pub after: Files,
    pub source_checks: BTreeMap<String, String>,
    pub diff: String,
}

impl Plan {
    fn new(root: &Path, repo: &Path) -> Result<Self, String> {
        transaction::readable(root)?;
        Ok(Self {
            plan_id: String::new(),
            root: transaction::absolute(root)?,
            repository: repo.canonicalize().map_err(|e| e.to_string())?,
            base: None,
            head: None,
            changes: Vec::new(),
            candidates: Vec::new(),
            revalidation: BTreeSet::new(),
            before: transaction::snapshot(root)?,
            after: transaction::snapshot(root)?,
            source_checks: BTreeMap::new(),
            diff: String::new(),
        })
    }

    fn change(
        &mut self,
        id: &str,
        reason: &str,
        proposals: Files,
        selected: bool,
        conflicts: Vec<String>,
    ) {
        let proposals: Files = proposals
            .into_iter()
            .filter(|(file, value)| self.before.get(file) != Some(value))
            .collect();
        if proposals.is_empty() && conflicts.is_empty() {
            return;
        }
        let diff = proposals
            .iter()
            .map(|(file, text)| {
                super::promote::line_diff(
                    file,
                    self.before
                        .get(file)
                        .map(String::as_str)
                        .unwrap_or_default(),
                    text,
                )
            })
            .collect();
        self.changes.push(Change {
            id: id.into(),
            reason: reason.into(),
            files: proposals.keys().cloned().collect(),
            conflicts,
            selected,
            required_by: Vec::new(),
            diff,
        });
        if selected {
            self.after.extend(proposals);
        }
    }

    fn finish(mut self, state: State) -> Result<Self, String> {
        let previous = self
            .before
            .get("qracer.toml")
            .and_then(|t| crate::config::ProjectConfig::parse(t).ok())
            .and_then(|c| c.maintenance)
            .unwrap_or_default();
        if self.after != self.before || state != previous {
            let config = self
                .after
                .get("qracer.toml")
                .map(String::as_str)
                .unwrap_or_default();
            self.after
                .insert("qracer.toml".into(), state_text(config, &state)?);
        }
        if self.after.get("qracer.toml") != self.before.get("qracer.toml") {
            self.changes.push(Change {
                id: "maintenance".into(),
                reason: "record the selected source baseline and evidence generations".into(),
                files: vec!["qracer.toml".into()],
                conflicts: Vec::new(),
                selected: true,
                required_by: Vec::new(),
                diff: super::promote::line_diff(
                    "qracer.toml",
                    self.before
                        .get("qracer.toml")
                        .map(String::as_str)
                        .unwrap_or_default(),
                    self.after
                        .get("qracer.toml")
                        .map(String::as_str)
                        .unwrap_or_default(),
                ),
            });
        }
        self.diff = self
            .after
            .iter()
            .filter(|(file, after)| self.before.get(*file) != Some(*after))
            .map(|(file, after)| {
                super::promote::line_diff(
                    file,
                    self.before
                        .get(file)
                        .map(String::as_str)
                        .unwrap_or_default(),
                    after,
                )
            })
            .collect();
        self.plan_id = digest(
            serde_json::to_vec(&(
                &self.root,
                &self.repository,
                &self.base,
                &self.head,
                &self.changes,
                &self.before,
                &self.after,
                &self.source_checks,
            ))
            .map_err(|e| e.to_string())?,
        );
        Ok(self)
    }

    pub fn apply(&self, expected: &str) -> Result<(), String> {
        if expected != self.plan_id {
            return Err("plan_changed: re-run the preview with the same selection".into());
        }
        if self
            .changes
            .iter()
            .any(|c| c.selected && !c.conflicts.is_empty())
        {
            return Err("plan_conflict: selected changes contain conflicts".into());
        }
        for (path, expected) in &self.source_checks {
            if file_digest(&self.repository, path)? != *expected {
                return Err(format!("source_changed: {path}"));
            }
        }
        transaction::apply_checked(&self.root, &self.before, &self.after, |_| {
            for (path, expected) in &self.source_checks {
                if file_digest(&self.repository, path)? != *expected {
                    return Err(format!("source_changed: {path}"));
                }
            }
            Ok(())
        })
    }
}

pub fn scene_signature(map: &FeatureMap, scene: &super::scene::SceneFile) -> String {
    digest(serde_json::to_vec(&json!({"target": scene.scene.target, "adapter": scene.scene.adapter, "input": scene.scene.input, "steps": scene.scene.steps.iter().map(|s| super::definition::scene_step_digest(map, scene, s.get_ref())).collect::<Vec<_>>()})).unwrap_or_default())
}

pub fn environment_results(map: &FeatureMap) -> Value {
    let state = state(map);
    let results = map
        .environment
        .as_ref()
        .and_then(|n| state.environments.get(n));
    json!({"environment": map.environment, "scenes": map.scenes.iter().map(|scene| {
        let result = results.and_then(|e| e.results.get(scene.id()));
        let signature = scene_signature(map, scene);
        let verified = result.is_some_and(|r| r["definition"].as_str() == Some(signature.as_str()));
        json!({"id": scene.id(), "status": if verified { "verified" } else if result.is_some() { "stale" } else { "code-backed" }, "last_run": result})
    }).collect::<Vec<_>>()})
}

fn file_digest(repo: &Path, path: &str) -> Result<String, String> {
    let source = SourcePath::parse(path)?;
    let candidate = repo.join(&source.path);
    if fs::symlink_metadata(&candidate).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok("absent".into());
    }
    source.validate(repo).map_err(|(_, e)| e)?;
    Ok(digest(fs::read(candidate).map_err(|e| e.to_string())?))
}

fn selected(selection: &[String], id: &str) -> bool {
    selection.is_empty() || selection.iter().any(|s| s == id)
}

fn quoted(value: &str) -> String {
    toml::Value::String(value.into()).to_string()
}

pub fn init(
    root: &Path,
    repo: &Path,
    repo_name: Option<&str>,
    args: &Init,
    selection: &[String],
) -> Result<Plan, String> {
    if args.feature.is_none()
        && (args.source.is_some()
            || args.role.is_some()
            || args.name.is_some()
            || args.title.is_some())
    {
        return Err("feature fields require --feature ID".into());
    }
    if args.target.is_some() && args.feature.is_none() && args.environment.is_none() {
        return Err("--target requires --feature or --environment".into());
    }
    for id in selection {
        if id != "scaffold"
            && args.feature.as_ref() != Some(id)
            && args
                .environment
                .as_ref()
                .map(|e| format!("environment.{e}"))
                .as_ref()
                != Some(id)
        {
            return Err(format!("unknown selection {id:?}"));
        }
    }
    if !["web", "macos", "windows", "external", "vm"].contains(&args.surface.as_str()) {
        return Err("--surface must be web, macos, windows, external or vm".into());
    }
    let mut plan = Plan::new(root, repo)?;
    let map = if root.join("features").exists() {
        let (map, report) = super::load(root);
        if report
            .errors
            .iter()
            .any(|e| e.code != "missing_readme" && e.code != "missing_dir")
        {
            return Err(format!("existing_map_invalid: {:?}", report.errors));
        }
        map
    } else {
        FeatureMap {
            root: root.to_path_buf(),
            config: crate::config::ProjectConfig::load(root).map_err(|e| e.message)?,
            ..FeatureMap::default()
        }
    };
    if map.revision.as_ref().is_some_and(|revision| {
        *revision != digest(serde_json::to_vec(&plan.before).unwrap_or_default())
    }) {
        return Err("map_changed: map changed during planning".into());
    }
    let mut state = state(&map);
    let mut scaffold = Files::new();
    for (file, text) in [("qracer.toml", format!("schema_version = 1\ndefault_adapter = {}\n", quoted(&args.surface))), ("features/README.md", "# Feature map\n\nCode-backed drafts require validation against a separately prepared test target.\nNo applications are started by map init or map update.\n".into())] {
        if !plan.before.contains_key(file) { scaffold.insert(file.into(), text); }
    }
    plan.change(
        "scaffold",
        "initialize missing map files",
        scaffold,
        selected(selection, "scaffold")
            || args
                .feature
                .as_deref()
                .is_some_and(|id| selected(selection, id))
            || args
                .environment
                .as_ref()
                .is_some_and(|id| selected(selection, &format!("environment.{id}"))),
        Vec::new(),
    );
    if let Some(name) = &args.environment {
        if !super::is_valid_id(name) {
            return Err("invalid environment ID".into());
        }
        let target = args
            .target
            .clone()
            .ok_or("--environment requires --target JSON")?;
        if state
            .environments
            .get(name)
            .is_some_and(|e| e.target != target)
        {
            return Err("environment_target_changed: use a new environment ID".into());
        }
        if !state.environments.contains_key(name)
            && selected(selection, &format!("environment.{name}"))
        {
            state.environments.insert(
                name.clone(),
                Environment {
                    target,
                    results: BTreeMap::new(),
                },
            );
            let config = plan
                .after
                .get("qracer.toml")
                .map(String::as_str)
                .unwrap_or_default();
            let proposals = Files::from([("qracer.toml".into(), state_text(config, &state)?)]);
            plan.change(
                &format!("environment.{name}"),
                "register isolated test target",
                proposals,
                true,
                Vec::new(),
            );
        }
    }
    if let Some(id) = &args.feature {
        if !super::is_valid_id(id) {
            return Err("invalid feature ID".into());
        }
        if map.feature(id).is_some() && map.scene(&format!("{id}.first")).is_some() {
            plan.candidates
                .push(json!({"feature": id, "reason": "existing_feature_preserved"}));
            return plan.finish(state);
        }
        let source = SourcePath::parse(
            args.source
                .as_deref()
                .ok_or("--feature requires --source path:line")?,
        )?;
        source.validate(repo).map_err(|(_, e)| e)?;
        let line = source.line.ok_or("--source needs an exact line")?;
        let name = args.name.as_deref().ok_or("--feature requires --name")?;
        let role = args.role.as_deref().ok_or("--feature requires --role")?;
        if name.trim().is_empty() || role.trim().is_empty() {
            return Err("name and role must not be empty".into());
        }
        let text = fs::read_to_string(repo.join(&source.path)).map_err(|e| e.to_string())?;
        if !text.lines().nth(line - 1).is_some_and(|l| l.contains(name)) {
            return Err("source_label_unconfirmed: --name must appear on the source line".into());
        }
        plan.source_checks
            .insert(source.path.clone(), file_digest(repo, &source.path)?);
        let title = args.title.as_deref().unwrap_or(name);
        let source_table = format!(
            "{{ {}paths = [{}] }}",
            repo_name
                .map(|n| format!("repo = {}, ", quoted(n)))
                .unwrap_or_default(),
            quoted(&source.path)
        );
        let feature = format!(
            "+++\nschema_version = 2\nid = {}\ntitle = {}\nsurfaces = [{}]\nscenes = [{}]\nstatus = \"code-backed\"\nsource = {source_table}\n\n[[elements]]\nid = {}\nfind = {{ role = {}, name = {} }}\nsource = {}\nstatus = \"code-backed\"\n+++\n\n# {title}\n\n## 하위 기능\n\n## 진입 경로 (사용자 관점)\n\nPrepare the test target separately before running this scene.\n\n## 조작 방법\n\nThe first scene checks one unique element and captures the current screen.\n\n## 함정\n\nThe code label is a draft selector until observed.\n",
            quoted(id),
            quoted(title),
            quoted(&args.surface),
            quoted(&format!("{id}.first")),
            quoted(&format!("{id}.entry")),
            quoted(role),
            quoted(name),
            quoted(&format!("{}:{line}", source.path))
        );
        let target = if args.environment.is_none() {
            args.target
                .as_ref()
                .map(|t| format!("target = {}\n", toml::Value::Table(t.clone())))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let scene = format!(
            "schema_version = 2\nid = {}\nfeature = {}\nadapter = {}\n{target}status = \"code-backed\"\n\n[[steps]]\nop = \"expect\"\nelement = {}\ncount = 1\n\n[[steps]]\nop = \"shot\"\n",
            quoted(&format!("{id}.first")),
            quoted(id),
            quoted(&args.surface),
            quoted(&format!("{id}.entry"))
        );
        let files = Files::from([
            (format!("features/{id}.md"), feature),
            (format!("scenes/{id}.first.toml"), scene),
        ]);
        let mut conflicts = Vec::new();
        for (file, text) in &files {
            if plan.before.get(file).is_some_and(|old| old != text) {
                conflicts.push(format!("{file}: existing file is preserved"));
            }
        }
        let mut report = Report::default();
        let parsed = super::feature::parse(
            &format!("features/{id}.md"),
            &files[&format!("features/{id}.md")],
            &mut report,
        )
        .ok_or("generated feature parse failed")?;
        if selected(selection, id) && conflicts.is_empty() {
            state.sources.insert(id.clone(), source_signature(&parsed));
        }
        plan.change(
            id,
            "code-backed first scene; no actions are sent",
            files,
            selected(selection, id),
            conflicts,
        );
    } else {
        plan.candidates.push(json!({"reason": "explicit_source_required", "hint": "use --feature ID --source path:line --role ROLE --name LABEL for a code-backed element and executable first scene"}));
    }
    plan.finish(state)
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    Ok(output.stdout)
}

fn revision(repo: &Path, rev: &str) -> Result<String, String> {
    if rev.is_empty() || rev.starts_with(['-', '.']) {
        return Err("invalid Git revision".into());
    }
    String::from_utf8(git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{rev}^{{commit}}"),
        ],
    )?)
    .map(|s| s.trim().to_owned())
    .map_err(|e| e.to_string())
}

#[derive(Debug)]
struct SourceChange {
    old: Option<String>,
    new: Option<String>,
    pure_move: bool,
}

fn changes(repo: &Path, base: &str, head: &str) -> Result<Vec<SourceChange>, String> {
    let bytes = git(
        repo,
        &[
            "diff",
            "--name-status",
            "-z",
            "--find-renames=100%",
            "--no-ext-diff",
            "--no-textconv",
            base,
            head,
            "--",
        ],
    )?;
    let fields = bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|b| {
            std::str::from_utf8(b)
                .map(str::to_owned)
                .map_err(|e| e.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut result = Vec::new();
    let mut index = 0;
    while index < fields.len() {
        let status = fields.get(index).ok_or("bad Git diff")?;
        let first = fields.get(index + 1).ok_or("bad Git diff path")?.clone();
        SourcePath::parse(&first)?;
        index += 2;
        let entry = match status.as_bytes()[0] {
            b'R' => {
                let second = fields.get(index).ok_or("bad rename")?.clone();
                SourcePath::parse(&second)?;
                index += 1;
                SourceChange {
                    old: Some(first),
                    new: Some(second),
                    pure_move: status == "R100",
                }
            }
            b'A' => SourceChange {
                old: None,
                new: Some(first),
                pure_move: false,
            },
            b'D' => SourceChange {
                old: Some(first),
                new: None,
                pure_move: false,
            },
            _ => SourceChange {
                old: Some(first.clone()),
                new: Some(first),
                pure_move: false,
            },
        };
        result.push(entry);
    }
    Ok(result)
}

type Fields = BTreeMap<String, Spanned<toml::Value>>;

pub fn field(
    text: &str,
    element: Option<&str>,
    key: &str,
    value: Option<&str>,
) -> Result<String, String> {
    let feature = text.starts_with("+++\n") || text.starts_with("+++\r\n");
    let start = if feature {
        text.find('\n').ok_or("bad front matter")? + 1
    } else {
        0
    };
    let end = if feature {
        text[start..]
            .find("\n+++")
            .map(|i| start + i)
            .ok_or("bad front matter")?
    } else {
        text.len()
    };
    let front = &text[start..end];
    let (block_start, block_end) = if let Some(id) = element {
        let mut starts = front
            .match_indices("[[elements]]")
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        starts.push(front.len());
        let mut found = None;
        for pair in starts.windows(2) {
            let from = pair[0] + "[[elements]]".len();
            let block = &front[from..pair[1]];
            let fields: Fields = toml::from_str(block)
                .map_err(|_| "unsupported_layout: use inline element fields")?;
            if fields.get("id").and_then(|v| v.get_ref().as_str()) == Some(id) {
                found = Some((from, pair[1]));
                break;
            }
        }
        found.ok_or_else(|| format!("unsupported_layout: element {id}"))?
    } else {
        (0, front.find("\n[").map(|i| i + 1).unwrap_or(front.len()))
    };
    let block = &front[block_start..block_end];
    let fields: Fields = toml::from_str(block).map_err(|e| format!("unsupported_layout: {e}"))?;
    let mut result = text.to_owned();
    if let Some(old) = fields.get(key) {
        let span = old.span();
        let from = start + block_start + span.start;
        let to = start + block_start + span.end;
        if let Some(value) = value {
            result.replace_range(from..to, value);
        } else {
            let line_start = text[..from].rfind('\n').map_or(0, |i| i + 1);
            let line_end = text[to..].find('\n').map_or(text.len(), |i| to + i + 1);
            let suffix = &text[to..line_end];
            let comment = suffix
                .find('#')
                .map(|i| format!("{}\n", suffix[i..].trim_end()))
                .unwrap_or_default();
            result.replace_range(line_start..line_end, &comment);
        }
    } else if let Some(value) = value {
        let at = start + block_end;
        result.insert_str(
            at,
            &format!(
                "{}{} = {value}\n",
                if at > 0 && text.as_bytes()[at - 1] != b'\n' {
                    "\n"
                } else {
                    ""
                },
                key
            ),
        );
    }
    Ok(result)
}

fn git_text(repo: &Path, rev: &str, path: &str) -> Result<String, String> {
    String::from_utf8(git(repo, &["show", &format!("{rev}:{path}")])?).map_err(|e| e.to_string())
}

fn relocated(
    repo: &Path,
    base: &str,
    head: &str,
    old: &SourcePath,
    change: &SourceChange,
) -> Result<Option<String>, String> {
    let Some(new) = &change.new else {
        return Ok(None);
    };
    if change.pure_move || old.line.is_none() {
        return Ok(Some(format!(
            "{new}{}",
            old.line.map(|l| format!(":{l}")).unwrap_or_default()
        )));
    }
    let before = git_text(repo, base, change.old.as_deref().ok_or("no old source")?)?;
    let after = git_text(repo, head, new)?;
    let Some(line) = before.lines().nth(old.line.unwrap() - 1) else {
        return Ok(Some(new.clone()));
    };
    let matches = after
        .lines()
        .enumerate()
        .filter(|(_, l)| *l == line)
        .map(|(i, _)| i + 1)
        .collect::<Vec<_>>();
    if matches.len() == 1 {
        Ok(Some(format!("{new}:{}", matches[0])))
    } else {
        Ok(Some(new.clone()))
    }
}

pub fn update(
    root: &Path,
    repo: &Path,
    repo_name: Option<&str>,
    range: &str,
    selection: &[String],
) -> Result<Plan, String> {
    let mut plan = Plan::new(root, repo)?;
    let (map, report) = super::load(root);
    if !report.is_valid() {
        return Err(format!("existing_map_invalid: {:?}", report.errors));
    }
    if map.revision.as_ref().is_some_and(|revision| {
        *revision != digest(serde_json::to_vec(&plan.before).unwrap_or_default())
    }) {
        return Err("map_changed: map changed during planning".into());
    }
    for id in selection {
        if map.feature(id).is_none() {
            return Err(format!("unknown feature selection {id:?}"));
        }
    }
    let (base, head) = range
        .split_once("..")
        .ok_or("--git-diff requires BASE..HEAD")?;
    let base = revision(repo, base)?;
    let head = revision(repo, head)?;
    plan.base = Some(base.clone());
    plan.head = Some(head.clone());
    let changes = changes(repo, &base, &head)?;
    let paths = changes
        .iter()
        .flat_map(|c| c.old.iter().chain(c.new.iter()))
        .cloned()
        .collect::<Vec<_>>();
    let affected = map.affected(&paths, repo_name)?;
    let mut state = state(&map);
    let managed_sources = state.sources.clone();
    let mut invalidated_features = BTreeSet::new();
    let mut stale_elements = BTreeSet::new();
    let mut scene_epochs = BTreeMap::new();
    for id in &affected.schema1_features_skipped {
        plan.candidates.push(json!({"feature": id, "reason": "schema1_feature_requires_explicit_migration", "source_coverage": "unknown"}));
    }
    for change in &changes {
        for path in change.old.iter().chain(change.new.iter()) {
            plan.source_checks
                .insert(path.clone(), file_digest(repo, path)?);
        }
        if let Some(path) = &change.new {
            let disk = fs::read(repo.join(path)).map_err(|e| e.to_string())?;
            if disk != git(repo, &["show", &format!("{head}:{path}")])? {
                return Err(format!(
                    "dirty_source: {path}; commit or separate working-tree changes first"
                ));
            }
        } else if change.old.as_ref().is_some_and(|p| repo.join(p).exists()) {
            return Err("dirty_source: deleted source still exists in working tree".into());
        }
        if change.old.is_none() {
            plan.candidates.push(json!({"path": change.new, "reason": "added_source_requires_feature_review", "mapped": !affected.unmapped_paths.contains(change.new.as_ref().unwrap())}));
        }
    }
    for id in &affected.affected_features {
        let feature = map.feature(id).ok_or("missing feature")?;
        let token = digest(format!(
            "{}:{base}:{head}:{id}",
            repo_name.unwrap_or_default()
        ));
        if state.applied.contains(&token) {
            continue;
        }
        let signature = source_signature(feature);
        let mut conflicts = Vec::new();
        match state.sources.get(id) {
            Some(old) if old != &signature => conflicts.push(
                "manual source edits conflict with the previous managed source fields".into(),
            ),
            None if !selection.iter().any(|s| s == id) => conflicts.push(
                "unmanaged feature: select its ID explicitly to adopt source and status fields"
                    .into(),
            ),
            _ => (),
        }
        let mut text = plan.before[&feature.file].clone();
        let mut history = Vec::new();
        let relevant = changes
            .iter()
            .filter(|c| {
                let paths = c
                    .old
                    .iter()
                    .chain(c.new.iter())
                    .cloned()
                    .collect::<Vec<_>>();
                map.affected(&paths, repo_name)
                    .is_ok_and(|a| a.affected_features.contains(id))
            })
            .collect::<Vec<_>>();
        let semantic = relevant.iter().any(|c| !c.pure_move);
        if let Some(source) = &feature.front.source {
            let mut source = source.clone();
            for path in &mut source.paths {
                let parsed = SourcePath::parse(path)?;
                if let Some(change) = relevant
                    .iter()
                    .find(|c| c.old.as_deref() == Some(parsed.path.as_str()))
                {
                    let old = path.clone();
                    *path = relocated(repo, &base, &head, &parsed, change)?.unwrap_or_default();
                    if *path != old {
                        history.push(old);
                    }
                } else if !repo.join(&parsed.path).exists()
                    && relevant.iter().any(|c| {
                        c.old
                            .as_deref()
                            .and_then(|p| SourcePath::parse(p).ok())
                            .is_some_and(|p| parsed.matches(&p, true))
                    })
                {
                    history.push(path.clone());
                    path.clear();
                }
            }
            source.paths.retain(|p| !p.is_empty());
            source.commit = Some(head.clone());
            text = field(
                &text,
                None,
                "source",
                Some(
                    &toml::Value::try_from(&source)
                        .map_err(|e| e.to_string())?
                        .to_string(),
                ),
            )?;
        }
        for element in feature.elements() {
            if let Some(source) = &element.source {
                let parsed = SourcePath::parse(source)?;
                if let Some(change) = relevant
                    .iter()
                    .find(|c| c.old.as_deref() == Some(parsed.path.as_str()))
                {
                    let new = relocated(repo, &base, &head, &parsed, change)?;
                    text = field(
                        &text,
                        Some(&element.id),
                        "source",
                        new.as_deref().map(quoted).as_deref(),
                    )?;
                    if new.as_deref() != Some(source) {
                        history.push(source.clone());
                    }
                }
            }
            if semantic {
                text = field(&text, Some(&element.id), "status", Some("\"stale\""))?;
            }
        }
        if semantic {
            let mut report = Report::default();
            let updated = super::feature::parse(&feature.file, &text, &mut report)
                .ok_or("updated feature parse failed")?;
            let remaining_sources = updated
                .front
                .source
                .as_ref()
                .is_some_and(|s| !s.paths.is_empty())
                || updated.elements().any(|e| e.source.is_some());
            let had_sources = feature
                .front
                .source
                .as_ref()
                .is_some_and(|s| !s.paths.is_empty())
                || feature.elements().any(|e| e.source.is_some());
            let status = if had_sources && !remaining_sources {
                "deprecated"
            } else {
                "stale"
            };
            text = field(&text, None, "status", Some(&quoted(status)))?;
        }
        let is_selected = selected(selection, id);
        if is_selected && conflicts.is_empty() {
            state.applied.insert(token.clone());
            state.history.entry(id.clone()).or_default().extend(history);
            let mut report = Report::default();
            let parsed = super::feature::parse(&feature.file, &text, &mut report)
                .ok_or("updated feature parse failed")?;
            state.sources.insert(id.clone(), source_signature(&parsed));
            if semantic {
                invalidated_features.insert(id.clone());
                stale_elements.extend(feature.elements().map(|e| e.id.clone()));
                for scene in feature.scene_ids() {
                    scene_epochs.insert(scene.to_owned(), token.clone());
                }
            }
        }
        plan.change(
            id,
            if semantic {
                "source changed; preserve selectors and invalidate prior verification"
            } else {
                "exact file move; preserve IDs and verification"
            },
            Files::from([(feature.file.clone(), text)]),
            is_selected,
            conflicts,
        );
    }
    loop {
        let mut added = false;
        for feature in &map.features {
            for element in feature.elements() {
                if !stale_elements.contains(&element.id)
                    && element
                        .within
                        .iter()
                        .chain(element.entry.iter())
                        .any(|e| stale_elements.contains(e))
                {
                    stale_elements.insert(element.id.clone());
                    added = true;
                }
            }
        }
        if !added {
            break;
        }
    }
    for feature in &map.features {
        let current = plan.after.get(&feature.file).cloned().unwrap_or_default();
        let mut text = current.clone();
        for element in feature
            .elements()
            .filter(|e| stale_elements.contains(&e.id))
        {
            text = field(&text, Some(&element.id), "status", Some("\"stale\""))?;
        }
        if text != current {
            text = field(&text, None, "status", Some("\"stale\""))?;
            let conflicts = if managed_sources
                .get(feature.id())
                .is_some_and(|old| old != &source_signature(feature))
            {
                vec!["dependent feature has conflicting manual source edits".into()]
            } else {
                Vec::new()
            };
            let id = format!("dependency.{}", feature.id());
            plan.change(
                &id,
                "required dependency: changed parent or entry elements invalidate this feature",
                Files::from([(feature.file.clone(), text)]),
                true,
                conflicts,
            );
            if let Some(change) = plan.changes.iter_mut().find(|c| c.id == id) {
                change.required_by = invalidated_features.iter().cloned().collect();
            }
        }
    }
    for scene in &map.scenes {
        let used = scene
            .scene
            .steps
            .iter()
            .map(|s| super::definition::step_definition(&map, s.get_ref()).to_string())
            .any(|s| {
                stale_elements
                    .iter()
                    .any(|id| s.contains(&format!("\"{id}\"")))
            });
        if used {
            scene_epochs
                .entry(scene.id().into())
                .or_insert_with(|| digest(format!("{base}:{head}:{}", scene.id())));
        }
    }
    for (scene_id, epoch) in scene_epochs {
        let scene = map.scene(&scene_id).ok_or("missing scene")?;
        if scene.schema_version() != 2 {
            plan.candidates
                .push(json!({"scene": scene_id, "reason": "schema1_requires_explicit_migration"}));
            continue;
        }
        let text = field(&plan.before[&scene.file], None, "status", Some("\"stale\""))?;
        plan.change(
            &format!("scene.{scene_id}"),
            "dependent scene requires revalidation; historical last_run is retained",
            Files::from([(scene.file.clone(), text)]),
            true,
            Vec::new(),
        );
        state.epochs.insert(scene_id.clone(), epoch);
        plan.revalidation.insert(scene_id);
    }
    if plan.after != plan.before {
        state
            .repositories
            .insert(repo_name.unwrap_or_default().into(), head);
    }
    plan.finish(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments() -> Init {
        Init {
            surface: "web".into(),
            feature: Some("search".into()),
            source: Some("screen.html:1".into()),
            role: Some("button".into()),
            name: Some("Search".into()),
            target: Some(toml::from_str("url = 'http://127.0.0.1:4100'").unwrap()),
            ..Init::default()
        }
    }

    fn commit(repo: &Path, message: &str) -> String {
        git(repo, &["add", "."]).unwrap();
        git(
            repo,
            &[
                "-c",
                "user.name=Map Test",
                "-c",
                "user.email=map@example.invalid",
                "commit",
                "-m",
                message,
            ],
        )
        .unwrap();
        revision(repo, "HEAD").unwrap()
    }

    #[test]
    fn element_sources_invalidate_the_feature_without_a_top_level_source() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let root = temp.path().join("map");
        fs::create_dir(&repo).unwrap();
        fs::create_dir_all(root.join("features")).unwrap();
        fs::write(root.join("features/README.md"), "# Map\n").unwrap();
        fs::write(root.join("features/search.md"), "+++\nschema_version = 2\nid = 'search'\ntitle = 'Search'\nsurfaces = ['web']\nstatus = 'verified'\n[[elements]]\nid = 'search.entry'\nfind = { name = 'Search' }\nsource = 'screen.html:1'\nstatus = 'verified'\nobserved = { session = 'old', generation = 1, identity = 'test' }\n+++\n# Search\nManual body stays.\n").unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        fs::write(repo.join("screen.html"), "Search\n").unwrap();
        let base = commit(&repo, "first");
        fs::write(repo.join("screen.html"), "Changed\n").unwrap();
        let head = commit(&repo, "second");
        let plan = update(
            &root,
            &repo,
            None,
            &format!("{base}..{head}"),
            &["search".into()],
        )
        .unwrap();
        let mut report = Report::default();
        let updated = super::super::feature::parse(
            "features/search.md",
            &plan.after["features/search.md"],
            &mut report,
        )
        .unwrap();
        assert_eq!(
            updated.front.status,
            Some(super::super::element::FeatureStatus::Stale)
        );
        assert!(updated.front.source.is_none());
        plan.apply(&plan.plan_id).unwrap();
        assert!(
            fs::read_to_string(root.join("features/search.md"))
                .unwrap()
                .ends_with("Manual body stays.\n")
        );
    }

    #[test]
    fn source_only_features_and_cross_feature_dependencies_are_visible_and_atomic() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let root = temp.path().join("map");
        fs::create_dir(&repo).unwrap();
        fs::create_dir_all(root.join("features")).unwrap();
        fs::create_dir(root.join("scenes")).unwrap();
        fs::write(root.join("features/README.md"), "# Map\n").unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        fs::write(repo.join("a.html"), "Parent\n").unwrap();
        fs::write(repo.join("b.html"), "Child\nChild\n").unwrap();
        let base = commit(&repo, "first");
        fs::write(root.join("features/a.md"), "+++\nschema_version = 2\nid = 'a'\ntitle = 'A'\nsurfaces = ['web']\nstatus = 'verified'\n\n[[elements]]\nid = 'a.parent'\nfind = { name = 'Parent' }\nsource = 'a.html:1'\nstatus = 'verified'\nobserved = { session = 'old', generation = 1, identity = 'test' }\n+++\n# A\nManual A body.\n").unwrap();
        let b = "+++\nschema_version = 2\nid = 'b'\ntitle = 'B'\nsurfaces = ['web']\nscenes = ['b.check']\nstatus = 'verified'\nsource = { paths = ['b.html'] }\n\n[[elements]]\nid = 'b.child'\nfind = { name = 'Child' } # keep selector\nwithin = 'a.parent'\nsource = 'b.html:1'\nstatus = 'verified'\nobserved = { session = 'old', generation = 1, identity = 'test' }\n\n[[elements]]\nid = 'b.entry'\nfind = { name = 'Entry' }\nentry = ['a.parent']\nsource = 'b.html:1'\nstatus = 'verified'\nobserved = { session = 'old', generation = 1, identity = 'test' }\n+++\n# B\nManual B body stays.\n";
        fs::write(root.join("features/b.md"), b).unwrap();
        fs::write(root.join("scenes/b.check.toml"), "schema_version = 2\nid = 'b.check'\nfeature = 'b'\nadapter = 'web'\n[[steps]]\nop = 'expect'\nelement = 'b.entry'\n").unwrap();
        let (map, report) = super::super::load(&root);
        assert!(report.is_valid(), "{report:?}");
        let mut initial = State::default();
        initial
            .sources
            .insert("b".into(), source_signature(map.feature("b").unwrap()));
        fs::write(
            root.join("qracer.toml"),
            state_text("schema_version = 1\n", &initial).unwrap(),
        )
        .unwrap();
        fs::write(repo.join("a.html"), "Changed\n").unwrap();
        let head = commit(&repo, "change parent");
        let range = format!("{base}..{head}");
        let plan = update(&root, &repo, None, &range, &["a".into()]).unwrap();
        let dependency = plan
            .changes
            .iter()
            .find(|c| c.id == "dependency.b")
            .unwrap();
        assert!(dependency.selected && dependency.conflicts.is_empty());
        assert_eq!(
            serde_json::to_value(dependency).unwrap()["required_by"],
            json!(["a"])
        );
        assert!(plan.revalidation.contains("b.check"));
        for (file, text) in &plan.after {
            if plan.before.get(file) != Some(text) {
                assert!(
                    plan.changes
                        .iter()
                        .any(|c| c.selected && c.files.contains(file)),
                    "{file}"
                );
                assert!(plan.diff.contains(&format!("+++ {file}")));
            }
        }
        assert!(plan.after["features/a.md"].contains("status = \"stale\""));
        fs::write(
            root.join("features/b.md"),
            b.replace("b.html:1", "b.html:2"),
        )
        .unwrap();
        let conflict = update(&root, &repo, None, &range, &["a".into()]).unwrap();
        assert!(
            conflict
                .changes
                .iter()
                .any(|c| c.id == "dependency.b" && !c.conflicts.is_empty())
        );
        let snapshot = transaction::snapshot(&root).unwrap();
        assert!(
            conflict
                .apply(&conflict.plan_id)
                .unwrap_err()
                .contains("plan_conflict")
        );
        assert_eq!(transaction::snapshot(&root).unwrap(), snapshot);
        fs::write(root.join("features/b.md"), b).unwrap();
        plan.apply(&plan.plan_id).unwrap();
        assert_eq!(transaction::snapshot(&root).unwrap(), plan.after);
        let updated = fs::read_to_string(root.join("features/b.md")).unwrap();
        assert!(updated.contains("# keep selector"));
        assert_eq!(updated.split("+++").nth(2), b.split("+++").nth(2));
        let (updated_map, _) = super::super::load(&root);
        assert!(
            updated_map
                .feature("b")
                .unwrap()
                .elements()
                .all(|e| e.status_name() == "stale")
        );
        fs::remove_file(repo.join("a.html")).unwrap();
        let deleted = commit(&repo, "delete parent");
        let plan = update(
            &root,
            &repo,
            None,
            &format!("{head}..{deleted}"),
            &["a".into()],
        )
        .unwrap();
        assert!(plan.after["features/a.md"].contains("status = \"deprecated\""));
    }

    #[test]
    fn schema1_features_are_explicit_migration_candidates_without_automatic_edits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        let repo = temp.path().join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        fs::write(repo.join("a.html"), "first\n").unwrap();
        let base = commit(&repo, "first");
        let scaffold = init(
            &root,
            &repo,
            None,
            &Init {
                surface: "web".into(),
                ..Init::default()
            },
            &[],
        )
        .unwrap();
        scaffold.apply(&scaffold.plan_id).unwrap();
        let old = "+++\nschema_version = 1\nid = 'legacy'\ntitle = 'Legacy'\nsurfaces = ['web']\n+++\n# Legacy\nManual legacy body.\n";
        fs::write(root.join("features/legacy.md"), old).unwrap();
        fs::write(repo.join("a.html"), "second\n").unwrap();
        let head = commit(&repo, "second");
        let plan = update(&root, &repo, None, &format!("{base}..{head}"), &[]).unwrap();
        assert!(plan.candidates.iter().any(|c| c["feature"] == "legacy"
            && c["reason"] == "schema1_feature_requires_explicit_migration"));
        assert_eq!(plan.before, plan.after);
        assert_eq!(plan.after["features/legacy.md"], old);
    }

    #[test]
    fn environment_only_selection_adds_scaffold_and_preserves_config_only_state() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        fs::create_dir(&root).unwrap();
        let mut prior = State::default();
        prior
            .epochs
            .insert("prior.scene".into(), "prior generation".into());
        fs::write(
            root.join("qracer.toml"),
            state_text("schema_version = 1\n# preserve project note\n", &prior).unwrap(),
        )
        .unwrap();
        let args = Init {
            surface: "web".into(),
            environment: Some("qa".into()),
            target: Some(toml::from_str("url = 'http://127.0.0.1:4100'").unwrap()),
            ..Init::default()
        };
        let plan = init(&root, temp.path(), None, &args, &["environment.qa".into()]).unwrap();
        assert!(
            plan.changes
                .iter()
                .any(|c| c.id == "scaffold" && c.selected)
        );
        plan.apply(&plan.plan_id).unwrap();
        let (map, report) = super::super::load(&root);
        assert!(report.is_valid(), "{report:?}");
        assert_eq!(state(&map).epochs, prior.epochs);
        assert!(state(&map).environments.contains_key("qa"));
        assert!(
            fs::read_to_string(root.join("qracer.toml"))
                .unwrap()
                .contains("# preserve project note")
        );
    }

    #[test]
    fn empty_init_is_previewed_applied_and_repeatable_without_history() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let root = temp.path().join("external-map");
        fs::create_dir(&repo).unwrap();
        let args = Init {
            surface: "web".into(),
            ..Init::default()
        };
        let plan = init(&root, &repo, None, &args, &[]).unwrap();
        assert!(!root.exists());
        assert!(
            plan.apply("other plan")
                .unwrap_err()
                .contains("plan_changed")
        );
        plan.apply(&plan.plan_id).unwrap();
        let (map, report) = super::super::load(&root);
        assert!(report.is_valid(), "{report:?}");
        assert!(map.features.is_empty());
        assert!(root.join("scenes").is_dir());
        let repeat = init(&root, &repo, None, &args, &[]).unwrap();
        assert!(repeat.changes.is_empty());
        assert_eq!(repeat.before, repeat.after);
        let skeleton = temp.path().join("skeleton");
        fs::create_dir_all(skeleton.join("features")).unwrap();
        let skeleton_plan = init(&skeleton, &repo, None, &args, &[]).unwrap();
        skeleton_plan.apply(&skeleton_plan.plan_id).unwrap();
        assert!(super::super::load(&skeleton).1.is_valid());
        let vm_root = temp.path().join("vm-map");
        let vm_args = Init {
            surface: "vm".into(),
            ..Init::default()
        };
        let vm_plan = init(&vm_root, &repo, None, &vm_args, &[]).unwrap();
        assert!(!vm_root.exists());
        vm_plan.apply(&vm_plan.plan_id).unwrap();
        let (vm_map, vm_report) = super::super::load(&vm_root);
        assert!(vm_report.is_valid(), "{vm_report:?}");
        assert_eq!(
            vm_map.config.unwrap().default_adapter.as_deref(),
            Some("vm")
        );
        assert!(vm_map.features.is_empty());
    }

    #[test]
    fn init_preserves_existing_edited_feature_and_detects_source_drift() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        fs::write(temp.path().join("screen.html"), "<button>Search</button>\n").unwrap();
        let plan = init(&root, temp.path(), Some("app"), &arguments(), &[]).unwrap();
        fs::write(temp.path().join("screen.html"), "<button>Remove</button>\n").unwrap();
        assert!(
            plan.apply(&plan.plan_id)
                .unwrap_err()
                .contains("source_changed")
        );
        assert!(!root.exists());
        fs::write(temp.path().join("screen.html"), "<button>Search</button>\n").unwrap();
        plan.apply(&plan.plan_id).unwrap();
        let file = root.join("features/search.md");
        let text = fs::read_to_string(&file).unwrap().replace(
            "status = \"code-backed\"",
            "status = 'stale' # manual status",
        );
        fs::write(&file, format!("{text}\nManual notes.\n")).unwrap();
        let repeat = init(&root, temp.path(), Some("app"), &arguments(), &[]).unwrap();
        assert!(repeat.changes.is_empty());
        assert_eq!(repeat.before, repeat.after);
    }

    #[test]
    fn update_handles_moves_edits_deletions_and_rejects_manual_source_conflicts() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let root = temp.path().join("map");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        fs::write(repo.join("screen.html"), "<button>Search</button>\n").unwrap();
        let first = commit(&repo, "first");
        let plan = init(&root, &repo, Some("app"), &arguments(), &[]).unwrap();
        plan.apply(&plan.plan_id).unwrap();
        let file = root.join("features/search.md");
        let original = fs::read_to_string(&file).unwrap().replace(
            "source = \"screen.html:1\"",
            "source = 'screen.html:1' # keep this comment",
        );
        fs::write(&file, format!("{original}\nManual body stays.\n")).unwrap();
        fs::rename(repo.join("screen.html"), repo.join("moved.html")).unwrap();
        let second = commit(&repo, "move");
        let range = format!("{first}..{second}");
        let plan = update(&root, &repo, Some("app"), &range, &[]).unwrap();
        assert!(plan.revalidation.is_empty());
        plan.apply(&plan.plan_id).unwrap();
        let moved = fs::read_to_string(&file).unwrap();
        assert!(moved.contains("moved.html:1"));
        assert!(moved.contains("# keep this comment"));
        assert!(moved.ends_with("Manual body stays.\n"));
        let repeat = update(&root, &repo, Some("app"), &range, &[]).unwrap();
        assert_eq!(repeat.before, repeat.after);
        fs::write(repo.join("moved.html"), "\n<button>Search</button>\n").unwrap();
        let third = commit(&repo, "line movement");
        let range = format!("{second}..{third}");
        let (before_map, _) = super::super::load(&root);
        let before_digest = super::super::definition::scene_step_digest(
            &before_map,
            &before_map.scenes[0],
            before_map.scenes[0].scene.steps[0].get_ref(),
        );
        let plan = update(&root, &repo, Some("app"), &range, &[]).unwrap();
        assert!(plan.revalidation.contains("search.first"));
        plan.apply(&plan.plan_id).unwrap();
        let edited = fs::read_to_string(&file).unwrap();
        assert!(edited.contains("moved.html:2"));
        assert!(edited.contains("status = \"stale\""));
        let (after_map, _) = super::super::load(&root);
        let after_digest = super::super::definition::scene_step_digest(
            &after_map,
            &after_map.scenes[0],
            after_map.scenes[0].scene.steps[0].get_ref(),
        );
        assert_ne!(before_digest, after_digest);
        fs::write(&file, edited.replace("moved.html:2", "moved.html:1")).unwrap();
        fs::write(repo.join("moved.html"), "\n<button>Different</button>\n").unwrap();
        let fourth = commit(&repo, "label");
        let plan = update(
            &root,
            &repo,
            Some("app"),
            &format!("{third}..{fourth}"),
            &[],
        )
        .unwrap();
        assert!(plan.changes.iter().any(|c| !c.conflicts.is_empty()));
        assert!(
            plan.apply(&plan.plan_id)
                .unwrap_err()
                .contains("plan_conflict")
        );
        fs::write(&file, edited).unwrap();
        fs::remove_file(repo.join("moved.html")).unwrap();
        let fifth = commit(&repo, "delete");
        let plan = update(&root, &repo, Some("app"), &format!("{third}..{fifth}"), &[]).unwrap();
        plan.apply(&plan.plan_id).unwrap();
        let text = fs::read_to_string(file).unwrap();
        assert!(text.contains("deprecated"));
        let (map, mut report) = super::super::load(&root);
        map.validate_sources(&BTreeMap::from([(Some("app".into()), repo)]), &mut report);
        assert!(report.is_valid(), "{report:?}");
        assert!(state(&map).history["search"].contains(&"moved.html:2".to_string()));
    }

    #[test]
    fn source_and_map_edits_invalidate_an_approved_plan() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        fs::write(temp.path().join("screen.html"), "Search\n").unwrap();
        let plan = init(&root, temp.path(), None, &arguments(), &[]).unwrap();
        fs::create_dir_all(root.join("features")).unwrap();
        fs::write(root.join("features/README.md"), "manual").unwrap();
        assert!(
            plan.apply(&plan.plan_id)
                .unwrap_err()
                .contains("map_changed")
        );
        assert_eq!(
            fs::read_to_string(root.join("features/README.md")).unwrap(),
            "manual"
        );
    }

    #[test]
    fn environment_targets_and_old_configuration_are_kept_separate() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        fs::write(temp.path().join("screen.html"), "Search\n").unwrap();
        let args = Init {
            environment: Some("qa".into()),
            ..arguments()
        };
        let plan = init(&root, temp.path(), None, &args, &[]).unwrap();
        plan.apply(&plan.plan_id).unwrap();
        let (map, report) = super::super::load(&root);
        assert!(report.is_valid(), "{report:?}");
        assert!(map.scenes[0].scene.target.is_none());
        let qa = environment(&map, Some("qa")).unwrap();
        assert!(qa.scenes[0].scene.target.is_some());
        assert_ne!(
            super::super::definition::scene_step_digest(
                &map,
                &map.scenes[0],
                map.scenes[0].scene.steps[0].get_ref()
            ),
            super::super::definition::scene_step_digest(
                &qa,
                &qa.scenes[0],
                qa.scenes[0].scene.steps[0].get_ref()
            )
        );
        let changed = Init {
            target: Some(toml::from_str("url = 'http://127.0.0.1:4200'").unwrap()),
            ..args
        };
        assert!(
            init(&root, temp.path(), None, &changed, &[])
                .unwrap_err()
                .contains("new environment ID")
        );
        let old = "schema_version = 1\n# manual\n[prepare]\nwait_for_app = 3\n";
        let text = state_text(old, &State::default()).unwrap();
        assert!(text.starts_with(old));
        assert_eq!(
            crate::config::ProjectConfig::parse(old)
                .unwrap()
                .maintenance,
            None
        );
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct OldConfig {
            schema_version: u32,
            prepare: Option<crate::config::ProjectPrepare>,
        }
        let legacy: OldConfig = toml::from_str(old).unwrap();
        assert_eq!(legacy.schema_version, 1);
        assert!(legacy.prepare.is_some());
        assert!(toml::from_str::<OldConfig>(&text).is_err());
    }
}
