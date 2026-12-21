# Feature map

Put it in the project's `qracer/` folder (`--root DIR` if it lives elsewhere). The full rules are in `docs/feature-map.md` in the repository.

```
qracer/
  qracer.toml               # schema_version, default_adapter (only picks a name), evidence_dir, [prepare]
  features/README.md        # shared preconditions, operating rules, feature list (for humans)
  features/<feature-id>.md  # TOML front matter (+++) + Markdown body
  scenes/<scene-id>.toml    # steps to execute (only here)
```

**The map covers the whole codebase.** Features and elements that have not been observed yet are added too, with code evidence, and distinguished by status. What is forbidden is not "values before observation" but "values without evidence".

- schema 2: write `status = "code-backed"` and `source` (code location). Only `qracer map promote` writes `verified`. A `verified` without `observed` or `last_run` is a `map validate` error (`unbacked_verified`).
- schema 1: mark the body with `[code-backed, not yet observed]` and put a `# code-backed: <file:line>` comment above scene steps.
- A `find` written before observation may be wrong. Run it with `qracer map run` and promote only what passes.

## Commands

```sh
qracer map validate [--repo DIR | --repo NAME=DIR]   # schema, ids, references, elements. Errors as file:line
qracer map list [--surface web]
qracer map show <feature-id>
qracer map coverage [--surface S] [--min-verified PERCENT] [--strict-schema2]
qracer map affected --path src/file.rs [--path other/file.rs] [--fail-on-unmapped]
qracer map affected --git-diff BASE..HEAD --repo [NAME=]DIR [--fail-on-unmapped]
qracer map run <scene-id> --session <ID> [--allow-foreground] [--allow-fallback] [--dry-run]
qracer map promote <scene-id> --from-evidence <session ID|bundle folder> [--write]
```

## Initialization and applying changes

`map init` and `map update` only preview by default. They write only when given the same selection options plus `--apply PLAN_ID`. The repository and the map can live in different places. Even an empty repository or a folder without Git history gets a minimal config, a shared README and an empty scenes folder with `init --repo DIR --surface web`.

```sh
qracer map --root /path/map init --repo app=. --surface web
qracer map --root /path/map init --repo app=. --surface web --feature search \
  --source web/search.html:12 --role button --name Search \
  --target '{"url":"http://127.0.0.1:4100"}'
qracer map --root /path/map update --repo app=. --git-diff BASE..HEAD
qracer map --root /path/map update --repo app=. --git-diff BASE..HEAD --select search --apply PLAN_ID
```

- The first scene checks one element by the name and role on the given code line, then takes a shot. It does not launch the app or send guessed navigation actions. Running it again never overwrites manual edits of existing features. Uncommitted files that differ from the Git endpoint are rejected.
- Moving a file with identical content keeps its IDs and find conditions. Code changes downgrade elements and dependent scenes to `stale`, and removed evidence is kept in the maintenance history. Adopting a manual map for the first time needs `--select FEATURE_ID`, and applying is refused when managed evidence conflicts with manual edits. When a dependent feature is invalidated, the preview shows `dependency.FEATURE_ID` and `required_by`.
- `[maintenance]` is written to `qracer.toml` only on apply. Old maps are not converted automatically, and older binaries refuse managed maps. Apply and promote use a lock and a recovery journal. If an apply was interrupted, read commands are refused; once the worker has finished, run `map --root DIR recover`. Do not delete the zero-byte `.<map-name>.qracer-lock` file next to the map while the map is being written.
- Register test targets separately with `init --environment qa-4100 --target JSON`, and pass the same `--environment` to run, promote and coverage. Promotion in a test environment does not change `verified` in the shared map. Evidence from another environment or from a code generation before the change cannot be used for promotion.

## Feature file (schema 2)

```markdown
+++
schema_version = 2
id = "chat"                   # [a-z0-9][a-z0-9.-]*, same as the file name
title = "Chat"
surfaces = ["macos"]          # web, macos, windows, external, vm
scenes = ["chat.send"]
status = "code-backed"        # code-backed, partial, verified, stale, deprecated
source = { repo = "app", paths = ["lib/chat/"] }

[[elements]]
id = "chat.compose"
find = { role = "group", name = "Compose" }
status = "code-backed"        # code-backed, verified, mismatch, stale

[[elements]]
id = "chat.send"
find = { role = "button", name = "Send" }
within = "chat.compose"       # search only inside another element. nth = N is the Nth match, counting from 1
entry = ["chat.compose"]      # elements the user passes through to get here
source = "lib/chat/compose.dart:88"
+++

# Chat
## Sub-features
## Entry paths (user's view)
## How to operate
## Pitfalls
```

The body should have four recommended sections: sub-features, entry paths, how to operate, and pitfalls. `map validate` reports a `missing_section` warning (not an error) for each one it cannot find; the validator matches the section names defined in `RECOMMENDED_SECTIONS` of the qracer source, so use the exact heading quoted in the warning message.

Element ids are unique across the whole map (`duplicate_id`). Pointing at a missing element is `unknown_element`, and a cycle through `within` or `entry` is `element_cycle`. Using schema 2 keys requires `schema_version = 2`.

## Scene file

Step `op`s are `snapshot`, `act`, `expect`, `wait` and `shot`. An element is referenced by **exactly one** of `find = { role, name, value, name_contains }` or `element = "<element id>"` (both is `invalid_find`). Commands are never extracted from prose in the body and executed.

```toml
schema_version = 2
id = "chat.send"
feature = "chat"
adapter = "macos"
target = { bundle_id = "com.example.chat" }   # map promote checks this against the evidence target
requires = ["logged-in"]                      # qracer does not check this (requires_unchecked)
# input = "semantic"                          # path for every act step. Adapter default if absent

[[steps]]
op = "act"
element = "chat.send"         # or find = {...}, within, nth, point = { x = 812, y = 440 } (pixels of the previous shot)
action = "press"              # value (set-value, type-text, key, select); drag uses point+to, scroll uses point+delta
expect = { find = { role = "text", name_contains = "Sent" }, within_ms = 1000 }
idempotent = false            # an action that must not happen twice
settle_ms = 2000              # time to re-check for a late effect before the fallback (default 1000)
fallback = { find = { role = "button", name = "Submit" }, action = "press" }

[[steps]]
op = "wait"                   # same condition as expect; waits for within_ms (default 3000)
find = { role = "text", name = "Sent message" }
count = 1
```

## Running and promotion

- `map run` sends the steps to an open session in order and **stops at the first failure** (later steps are `not_run`). `element` and `find` steps take a fresh `snapshot` right before to find the target again, and send nothing if it is missing (`target_missing`) or there are several (`target_ambiguous`). `point` steps take a `shot` first.
- A scene's `allow_foreground = true` is **only a marker, not a permission.** Without `--allow-foreground`, nothing is sent and the result is `focus_required` (`scene_requires_foreground`). Add it only with the user's permission.
- `fallback` is used only when `met: false` and `effect: no_change`. It first re-checks for `settle_ms` (a late effect passes as `late_effect`), and sends **once** only if there is exactly one alternative target. A fallback after delivery is allowed only for steps with `idempotent = true`; otherwise it stops with `fallback_repeat_unsafe` (`--allow-fallback` does not allow it either). Keep send and save at `idempotent = false`.
- `--dry-run` uses one snapshot to look up targets up to the first `act` (`resolved`, `missing`, `ambiguous`). It cannot serve as grounds for promotion.
- The evidence `request.scene` records `id`, `step`, `run`, `def` (SHA-256 of the step and element definitions) and `steps`. `map promote` looks only at the last `run`; if the step count or `def` differs from the current scene, it reports `scene_changed` (`definition_unrecorded` for old records), and records with different conditions report `expect_mismatch`; in these cases nothing changes and it exits 1.
- `map promote` reads only bundles sealed by `cleanup`. Only when the manifest hashes, the target identity, not being a dry run, and step success (`met: true`) all hold does it write `verified` and `observed` to the elements, and when all steps pass, `verified` and `last_run` to the scene. `last_run.input` is `human`, `semantic` or `mixed`. Without `--write` it only shows a diff. schema 1 scenes are refused with `needs_schema_2`.

## Source matching and coverage

- `map affected` (`--paths` is the same as repeating `--path`) matches paths against the `source` paths of schema 2 features and element `source`s (excluding `:line`). Feature paths match down to sub-paths on `/` boundaries; element paths match only when exactly equal. Paths are relative to the repository; globs, absolute paths and `..` are refused. The result has `affected_features`, `affected_scenes`, `unmapped_paths` and `schema1_features_skipped`. `--fail-on-unmapped` exits 1 if there are unmatched paths or schema 1 features. Git comparisons include both old and new paths of renamed files and deleted files.
- `map validate --repo` checks schema 2 paths, whether they pass through symbolic links, and that source lines exist (`invalid_source_path`, `missing_source_path`, `source_path_escape`, `missing_source_line`, `missing_source_repo`, `source_not_file`, `source_read_error`). Repository check failures exit 1; syntax errors without `--repo` exit 2.
- `map coverage` reports counts per status, `verified_ratio` (0–1, null if there are no elements), `schema1_features`, `unverified_scenes`, `scene_inputs` and `human_input_ratio`. A positive `--min-verified` yields `below_min_verified: true` and exit 1 if there are no elements, there are schema 1 features, or the ratio is too low. `--strict-schema2` exits 1 if there are schema 1 features. A broken map ends in a validation failure instead of coverage.
