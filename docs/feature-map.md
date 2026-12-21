# Feature map

A feature map describes what a product does, for people and for agents. It
lives in a map root, by default `<project>/qracer/` (`--root DIR` elsewhere).

The map covers the whole product as its code describes it, not only what has
been observed. Entries not yet observed carry their code source and a status
(`code-backed`); only `qracer map promote` marks them `verified`, from the
evidence of a passed `qracer map run`. A value without a source is what the
map refuses, not a value without an observation. In schema 1 files, mark such
entries `[코드 근거·실측 전]` in the body and put `# code-backed: <file:line>`
above the scene step. Steps written from code may be wrong when followed by
hand; run them with `qracer map run` before relying on them.

```
qracer/
  qracer.toml               optional project settings (picks an adapter by name)
  features/README.md        shared preconditions, interaction rules, feature list (only its presence is checked)
  features/<feature-id>.md  one file per feature
  scenes/<scene-id>.toml    explicit steps for one feature
```

No YAML is used: front matter is TOML between `+++` lines.

## Initialize and maintain a map

`map init` works without Git history, including an empty source directory.
The default is a preview: it does not create the map or start any application.
An empty repository produces the minimal project configuration, a shared README
and an empty scenes directory, with zero features, elements and scenes.

```sh
qracer map --root /path/outside/repository/map init --repo app=. --surface web
qracer map --root /path/outside/repository/map init --repo app=. --surface web --apply PLAN_ID
```

For a first executable scene, supply a stable feature ID, a source file and
exact line, and the role and label found in that code. The label must occur
on that line. The generated feature and element start `code-backed`; the
scene checks that exactly one element exists, then takes a screenshot. It
does not invent navigation or send an unconfirmed action. Edit explicit scene
steps to describe navigation when the application's prerequisites are known.

```sh
qracer map --root /path/map init --repo app=. --surface web \
  --feature search --title Search --source web/search.html:12 \
  --role button --name Search --target '{"url":"http://127.0.0.1:4100"}'
```

Repeat the same command with `--apply PLAN_ID` from its preview. Existing
features, scenes, notes and project settings are preserved. Repeating init
after applying, promoting or manually editing that feature makes no changes.
`--select ID` can be repeated to choose feature groups or `environment.ID`;
the initial scaffold is a prerequisite of a selected new feature.

`map update` reads a two-commit Git comparison, pins both revisions, and
checks that the changed source files on disk equal the comparison's endpoint.
Uncommitted or untracked files are never silently included. Commit them or use
a separate source copy first. Both source repositories and map roots can live
outside the current working directory.

```sh
qracer map --root /path/map update --repo app=. --git-diff BASE..HEAD
qracer map --root /path/map update --repo app=. --git-diff BASE..HEAD \
  --select search --apply PLAN_ID
qracer map --root /path/map validate --repo app=.
```

An exact Git rename preserves IDs and selectors and updates code paths.
For modified files, an exactly matching unique old source line relocates the
line reference; ambiguous or replaced lines retain a file-level reference.
Changes conservatively mark affected elements and dependent scenes `stale`.
Deleted feature source paths are removed from current references and kept in
management history; a feature with no remaining source paths is `deprecated`.
Old observations and last runs remain as history. Shared parent and entry
elements, fallback targets and condition targets propagate revalidation.
Added paths are review candidates, including additions under an already
mapped directory: use init with explicit code evidence to add their features.
Copies, splits, label changes and dynamic UI are not guessed into selectors.

Cross-feature parent and entry dependencies are mandatory change groups named
`dependency.FEATURE_ID`, with `required_by` listing the selected source groups.
They appear in `changes`, the full diff and the applied file list even when only
the source feature is selected. A conflicting managed source edit in a dependent
feature blocks the entire application. Dependent feature statuses also become
stale; selectors, observations and Markdown remain intact. Features with only
element-level sources are invalidated as well. Schema 1 features appear as
explicit migration candidates with unknown source coverage, without conversion.

Only source and status fields are adopted. A pre-existing manual feature
requires explicit `--select FEATURE_ID` for its first update. Subsequent source
field edits that differ from the adopted baseline are conflicts, and selected
conflicts refuse the whole apply. Selector, expectation, Markdown, comment and
ordering edits are preserved. Unsupported TOML layouts fail without writing.
Schema 1 is still readable and is not automatically migrated. Changes to a
schema 1 dependency are reported for explicit migration.

Plan IDs cover the exact map bytes, repository revisions, source bytes and
selection. Changing the selection requires a new preview. Changing map or
source bytes invalidates the old plan; repeating an applied comparison has
no changes and does not update timestamps. There is no saved plan file.

Explicit application records version 1 management information in
`qracer.toml` under `[maintenance]`. Existing unmanaged configurations are
unchanged and remain compatible with the old strict reader. A managed map
requires this newer reader: old binaries reject the unknown table instead of
ignoring evidence invalidation. The feature and scene schemas remain 1 and 2.
Management is not adapter configuration and grants no execution permissions.

Apply, `promote --write` and recovery use the same map-wide operating system
lock on the zero-byte sibling file `.MAP_NAME.qracer-lock`. Explicit writes or
recovery create it; readers and previews do not. Its existence does not mean a
writer is active. Normal completion explicitly unlocks before closing owned
files, so a forked child's inherited descriptors do not retain a completed
transaction's locks. After abrupt termination, the operating system releases
the lock when all duplicated or inherited descriptors close. The next writer
reuses the same file. Nonempty existing files and symlinks at that path are refused
without overwriting or following them. Keep this zero-byte file for the map's
lifetime. Remove it only when permanently removing the map and all its writers
have exited; deleting it during use breaks synchronization. The fixed handle
remains locked until temporary owner handles have closed and cleanup finishes,
including on Windows.

A temporary
`.MAP_NAME.qracer-transaction` directory beside the map contains a locked
owner file, a validated candidate and a durable before/after journal. Readers
refuse an active or interrupted transaction, so they do not trust a partially
written generation. The directory is removed on success. After an interrupted
writer has exited, run `qracer map --root /path/map recover`. Recovery refuses
a live writer and does not overwrite files edited since the interruption;
resolve a reported recovery conflict explicitly. Symlink map files and paths
escaping the map or source repository are refused. The journal handles process
interruption; it is not a promise of filesystem-wide atomicity against editors
that ignore QRacer's transaction or of power-loss durability on every filesystem.

## Test environments

Keep a common scene and give each isolated target a separate environment ID.
Registration is previewed and applied through init; changing an existing ID's
target is refused, so use a new ID for a different target.

```sh
qracer map --root /path/map init --repo app=. --surface web \
  --environment qa-4100 --target '{"url":"http://127.0.0.1:4100"}'
qracer map --root /path/map run search.first --environment qa-4100 --session SESSION
qracer map --root /path/map promote search.first --environment qa-4100 \
  --from-evidence BUNDLE --write
qracer map --root /path/map coverage --environment qa-4100
```

Prepare the isolated target separately. The environment overrides the target
for identity checking, without rewriting the common scene. Evidence definitions
include that environment ID and target. Its promotion records a result only
inside that environment; it does not mark common elements or scenes verified,
or transfer verification to another environment using the same URL. Environment
coverage reports a result stale if its definition or source generation changed.
Global coverage filters and thresholds do not apply to environment coverage.

A semantic source update also changes the affected scene's evidence generation.
An old bundle, including one whose selectors still match or whose source was
later reverted, cannot re-promote that generation. A fresh run and finalized
bundle are required. This binds the reviewed source baseline to the run's map
definition; it does not prove that an arbitrary attached app was built from
that source. Supply and verify the test build through the normal isolated
test environment before running the scene.

## qracer.toml

```toml
schema_version = 1
default_adapter = "web"        # used by `prepare` without --adapter
evidence_dir = "../evidence"   # relative to the map root

[prepare]                      # applied only where the user config allows it
wait_for_app = 20              # whole seconds, 0-120
```

Unknown top-level keys are errors. `default_adapter` names a built-in adapter
or one registered in the user config `$QRACER_HOME/config.toml`. A project
file may come from anyone, so it cannot register adapters: an
`[adapters.<name>]` table here makes `map validate` fail with the top-level
`error.code` `map_invalid`, with an entry of `code` `untrusted_adapter_config`
and the table's line in `details.errors[]`; `prepare` fails with the
top-level `error.code` `untrusted_adapter_config`. Register adapters in the user config instead (see
`adapter-contract.md`).

`[prepare]` holds defaults for `qracer prepare`. They are ignored unless the
user config allows them:

```toml
# $QRACER_HOME/config.toml
[project_prepare]
allow = ["wait_for_app"]
max_wait_for_app = 30              # optional lower cap, whole seconds
```

Without that permission, `prepare` ignores the project value and reports
`project_prepare_ignored` (`reason: not_allowed`). A value above
`max_wait_for_app` is ignored with `over_user_limit`. The command-line
`--wait-for-app` overrides the project value. `--no-project-prepare` skips
the table. Unknown keys, fractional seconds and values outside 0–120 fail
validation. The result and the prepare evidence record the applied value
and its source (`cli` or `project`).

## Feature files

```markdown
+++
schema_version = 1
id = "create-note"
title = "메모 만들기"
surfaces = ["web", "macos"]
scenes = ["create-note.basic"]
tags = ["notes"]
+++

# 메모 만들기

## 하위 기능
## 진입 경로 (사용자 관점)
## 조작 방법
## 함정
```

| Field | Type | Rule |
|---|---|---|
| `schema_version` | integer | 1 or 2 |
| `id` | string | `[a-z0-9][a-z0-9.-]*`, equal to the file name without `.md`, unique |
| `title` | string | not empty |
| `surfaces` | array | at least one of `web`, `macos`, `windows`, `external` |
| `scenes` | array of scene ids | optional; each must exist and point back to this feature |
| `tags` | array of strings | optional |
| `status` | string | schema 2, optional: `code-backed`, `partial`, `verified`, `stale`, `deprecated` |
| `source` | table | schema 2, optional: `repo`, `commit`, `paths` |
| `[[elements]]` | tables | schema 2, optional: named elements (below) |

The body needs a `# ` title. The four sections above are recommended;
missing ones are warnings. Headings inside fenced code blocks are ignored.

### Elements (schema 2)

```toml
[[elements]]
id = "chat.send"                       # unique across the whole map
find = { role = "button", name = "보내기" }
within = "chat.compose"                # optional: search only inside that element
nth = 1                                # optional: 1-based pick among matches, in tree order
entry = ["chat.compose"]               # optional: elements a user goes through first
source = "lib/chat/compose.dart:88"    # optional: where the code defines it
status = "code-backed"                 # optional: code-backed, verified, mismatch, stale
observed = { session = "01J...", generation = 3, identity = "com.example.chat", snapshot = "snapshots/0003.json", qracer = "0.1.0 (...)", at = "..." }
```

`status = "verified"` needs `observed`, which `qracer map promote` writes.
Scene steps refer to an element with `element = "<id>"`.

## Scene files

Steps run by machines live only here. Nothing is extracted from prose.

```toml
schema_version = 2
id = "create-note.basic"       # equal to the file name without .toml
feature = "create-note"        # the feature must list this scene
adapter = "web"
target = { url = "http://localhost:3000" }   # optional, adapter-specific; promote compares it with the evidence
status = "code-backed"         # schema 2: code-backed, verified, failing, stale
requires = ["logged-in"]       # schema 2: preconditions; qracer does not check them
# input = "semantic"           # path of every act step; without it the adapter default (human on macOS and web)
# last_run = { session, result, identity, qracer, at, input }   written by map promote

[[steps]]
op = "snapshot"                # optional: max_nodes, depth

[[steps]]
op = "act"
find = { role = "button", name = "새 메모" }
action = "press"
# value = "..."                # required for set-value, type-text, key, select, select-text, replace-text
# allow_foreground = false     # marks the step; `map run` sends it only with --allow-foreground
# input = "human"             # this step's path, over the scene's
# expect = { find = {...}, state = "exists", count = 1, within_ms = 500 }   # schema 2

[[steps]]
op = "expect"
find = { role = "textbox", name = "제목" }
state = "exists"

[[steps]]
op = "shot"                    # optional: find or element
```

Actions: `press`, `set-value`, `focus`, `toggle`, `select`, `type-text`,
`key`, `click`, `double-click`, `right-click`, `hover`, `drag`, `scroll`,
`scroll-into-view`, `increment`, `decrement`, `show-menu`, `confirm`,
`cancel`, `raise`, `select-text`, `replace-text`. States: `exists` (default), `absent`, `enabled`,
`disabled`, `focused`, `checked`, `selected`, `expanded`.

`find` takes `role`, `name`, `value` (exact matches) and `name_contains`
(part of the name); at least one. Unknown keys anywhere are errors.

Schema 2 adds to steps (a schema 1 file using them is an `invalid_field`
error; schema 1 files read as before):

| Key | Where | Rule |
|---|---|---|
| `element` | act, expect, wait, shot, fallback | an element id instead of `find`; exactly one of the two (`invalid_find`) |
| `within`, `nth` | act, fallback | narrow `find` or `element` to one node: a `find` of the enclosing node, a 1-based pick |
| `point`, `to`, `delta` | act | `point = { x, y }`: a pixel of the screenshot `map run` takes before the step; `drag` needs `to`, `scroll` needs `delta = { dx, dy }` |
| `op = "wait"` | step | like `expect`, observing for `within_ms` (default 3000) |
| `count`, `within_ms` | expect, wait, act `expect` | exact number of matches (not with `absent`); reobservation window at most 120000 ms; in-flight reads use adapter timeouts |
| `expect` | act | condition checked after the action (`act --expect`) |
| `idempotent` | act | Only explicit `true` permits repeating a dispatched action; false or omitted means observe only |
| `settle_ms` | act with `expect` | how long to reobserve a late effect without sending input (default 1000); also precedes a permitted fallback |
| `fallback` | act with `expect` | `{ find or element, within, nth, action, value, allow_foreground }`; not `drag` or `scroll` |

A condition that names an element with `within` or `nth` is an
`invalid_step` error: conditions match by `find` only.

### Running a scene

`qracer map run <scene> --session <ID> [--allow-foreground] [--allow-fallback] [--dry-run]`
sends the steps through the ordinary requests of an open session. Every
request carries `scene = { id, step, dry_run, fallback_of, qracer, run, def, steps }`, kept as
`request.scene` in `steps.jsonl`. `run` is one id per `map run`, `def` the
SHA-256 of the step as written plus the `find`, `within` and `nth` of every
element it names (through `within` chains), and `steps` the number of steps
in the scene. A step with `find` or `element` takes a new
snapshot and resolves its target first; no match is `target_missing`, more
than one without `nth` is `target_ambiguous`, and nothing is sent. The run
stops at the first failed step; the rest are `not_run`. Exit 1 unless every
step passed. Output: `{scene, session, dry_run, passed, promotable, steps:[{step, op, result, reason?, ref?, seq?, verification?, foreground_switched?, fallback?}], warnings?}`.
`promotable` is not copied from `passed`: after the run the session port reads the
session's `steps.jsonl` and the core runner judges the run's records with the same rule as
`map promote`; a different outcome adds a `judge_disagreement` warning.

- `allow_foreground = true` in a scene is a mark, not a permission. Without
  `--allow-foreground` a scene with such a step is refused with
  `focus_required` (`details.reason: scene_requires_foreground`, `steps`)
  before any request.
- An act without `expect` passes on `verdict: verified` or `effect: changed`,
  fails on `effect: no_change` and is `unconfirmed` otherwise.
- `fallback` is tried only when the action returned, its `expect` is not met
  and `effect` is `no_change`. First the same condition is observed again for
  `settle_ms`; if it holds now the step passes without a fallback. A step with
  Only explicit `idempotent = true` permits another dispatch. False or omitted
  stops with `fallback_repeat_unsafe`, including with the legacy
  `--allow-fallback` option. The
  fallback target is resolved on a new snapshot and sent once if exactly one
  node matches, with `fallback_of` = the `seq` of the first action. There is
  no fallback of a fallback.
- Every unmet act expectation is reobserved for `settle_ms`, even if there is no
  fallback. The check is linked through `wait.after` and sends no input. Late
  success does not rewrite the original verdict. Unknown delivery is reobserved
  only; an adapter error remains a failed step and cannot silently promote.
- Observation windows do not cancel an in-flight adapter read or its recovery.
  `settle.limit_scope`, `observation_ms` and `overrun_ms` distinguish the requested
  polling window from the time actually spent observing. `within_ms = 0` still
  performs one observation. Late confirmation preserves the original condition
  history and does not repeat input.
- Migration: review older maps whose omitted `idempotent` used to allow repetition.
  Keep send, save and other non-repeatable operations false. Add true only after
  establishing repetition safety; do not infer safety from `no_change` or a timeout.
  Before-dispatch input routing and definite pre-dispatch corrections are unchanged.
- `requires` is reported as a `requires_unchecked` warning.
- `--dry-run` takes one snapshot and resolves the steps up to the first act
  (`resolved`, `missing`, `ambiguous`, `point`, `observed`); later steps are
  `not_reached`. It sends nothing else and is never `promotable`.

### Promoting evidence

`qracer map promote <scene> --from-evidence <session id | bundle dir> [--write]`
reads a bundle finalized by `cleanup` (a session id is looked up under the
project `evidence_dir`, then `$QRACER_HOME/evidence`). It refuses
(`invalid_args`, `details.reason`) a scene of schema 1 (`needs_schema_2`), a
bundle without `summary.json` (`evidence_unfinished`), one that differs from
its manifest (`evidence_changed`), another target than the scene's `target`
(`identity`, `bundle_id`, `app` or a `url` prefix; `identity_mismatch`), and
bundles with no step of the scene or only `--dry-run` steps
(`no_scene_records`, `dry_run_only`). It reads the last run in the bundle
(the records of the last `run` id, never mixed with another run). When that
run's `steps` differs from the scene, or a step's `def` differs from the
step now, the plan is `passed: false` with `reason: "scene_changed"`, those
steps are `scene_changed`, nothing is changed and the exit is 1; records
without `def` give `reason: "definition_unrecorded"` the same way. A step
passed when it returned and, for conditions, a record of the current
expectation has `met: true`: for an act with `expect`, the `expect` record of
the action, the `wait` of the late re-check (`late_effect`) or the `expect`
record of a fallback that returned, as `map run` decided. An act without
`expect` follows the same rule as in `map run` (`no_change` is `failed`
with `reason: "no_effect"`). Each step carries `result`, `reason?` and `seq?`. A record of
another expectation makes the step `expect_mismatch` (`reason:
"expect_mismatch"`). Elements
used by passed steps are looked up again in the stored snapshot of the
generation they were used in. Those found are set to `status = "verified"`
with `observed`; when every step passed the scene gets `status = "verified"`
and `last_run`; `last_run.input` is the `input_path` of the run's act steps
(`human`, `semantic`, or `mixed`). Without `--write` only the diff is printed. After writing,
the map is validated again and every file is restored if it is invalid.
Exit 1 unless every step passed.

### Coverage

`qracer map coverage [--surface S] [--min-verified PERCENT]` counts features,
elements and scenes by status (`unknown` where none is written) and the
share of verified elements. A positive `--min-verified` exits 1 with `below_min_verified: true` when the unrounded share is below the threshold, when no elements exist, or when schema 1 features are included. Zero disables the threshold. `--strict-schema2` independently exits 1 for schema 1 features. Output includes `schema1_features`, `untracked_schema1_features`, `unverified_scenes`, `verified_ratio` (0–1; null without elements), and `unverified_reason` (`schema1_features`, `no_elements`, `unverified_elements`, or null), `scene_inputs` (scenes per `last_run.input`) and `human_input_ratio` (share of `human` among scenes with a recorded input; null without one). Invalid maps fail validation.

## qracer map validate

Output: `{errors:[{file, line, code, message}], warnings:[...]}`. `file` is
relative to the map root and `line` is 1-based (null when no line applies).
Exit code 2 when there are errors.

| Code | Kind | Cause |
|---|---|---|
| `missing_dir` | error | no `features/` directory |
| `missing_readme` | error | no `features/README.md` |
| `read_error` | error | a file or directory cannot be read |
| `front_matter` | error | the file does not start with `+++` or the block is not closed |
| `parse_error` | error | TOML syntax, unknown field, wrong type, unknown `op`/`action`/`state` |
| `unsupported_schema_version` | error | feature or scene `schema_version` other than 1 or 2; `qracer.toml` other than 1 |
| `invalid_id` | error | id does not match `[a-z0-9][a-z0-9.-]*` |
| `id_file_mismatch` | error | id differs from the file name |
| `duplicate_id` | error | two features, two scenes or two elements share an id, or a feature lists a scene twice |
| `invalid_field` | error | empty title, no surface, empty adapter, no steps, schema 2 keys in a schema 1 file, element `nth = 0`, bad `[prepare]` value |
| `invalid_step` | error | an action that needs `value` has none, `to`/`delta` on the wrong action, a fallback without `expect`, `count` with `absent`, a limit over 120000 ms |
| `invalid_find` | error | `find` without role, name, value or name_contains; not exactly one of `find`, `element` (or `point`) |
| `unknown_element` | error | a step, `within` or `entry` names an element that is not defined |
| `element_cycle` | error | elements refer to each other in a cycle through `within`/`entry` |
| `unbacked_verified` | error | `status = "verified"` without `observed` (element) or `last_run` (scene) |
| `surface_mismatch` | error | a scene uses an element of a feature that lacks the scene adapter's surface |
| `unknown_scene` | error | a feature lists a scene that has no file |
| `scene_feature_mismatch` | error | a listed scene names another feature |
| `unknown_feature` | error | a scene names a feature that has no file |
| `unlinked_scene` | error | a scene's feature does not list it |
| `missing_h1` | error | the body has no `# ` heading |
| `missing_section` | warning | a recommended `## ` section is missing |

`qracer map list [--surface S]` lists `id`, `title`, `surfaces` and the scene
count; `qracer map show <id>` prints the front matter, the body and a summary
of the linked scenes.

`qracer prepare --root DIR --feature F --scene S` also looks the ids up in
that map; a missing one is a warning `unknown_feature` / `unknown_scene` and
the session opens (exit 0). Without `--root` the ids are not looked up.

The core `Runner<P: SessionPort>` owns scene execution and uses `judge_step` for each recorded step. The CLI supplies daemon access and renders its result. Surface names are open strings.

## Changed paths and repository validation

`qracer map affected --path FILE` (repeatable; `--paths` alias), or `--git-diff BASE..HEAD --repo [NAME=]DIR`, reports sorted unique feature IDs, all linked scene IDs, `unmapped_paths`, and `schema1_features_skipped` IDs. Feature `source.paths` match exactly or at a slash-delimited descendant boundary. Element `source` matches exactly after removing `:line`. Paths use repository-relative `/` syntax; glob patterns, absolute paths and parent traversal are rejected. `--fail-on-unmapped` exits 1 for unmapped paths or any skipped schema 1 feature. Named repositories select matching named and unnamed sources; without a name all sources are compared. Git runs without a shell, compares verified commit IDs and includes both sides of renames and deleted paths.

`map validate --repo DIR` checks schema 2 feature and element source existence, symlink containment, and positive line numbers within readable UTF-8 files. Repeated `--repo NAME=DIR` resolves named source repositories; an unnamed directory is the fallback. Repository validation exits 1 on errors, preserving the original exit 2 when `--repo` is absent. Codes: `invalid_source_path`, `missing_source_path`, `source_path_escape`, `missing_source_line`, `missing_source_repo`, `source_not_file`, `source_read_error`, `invalid_repo`. Findings point to map file and source declaration line.
