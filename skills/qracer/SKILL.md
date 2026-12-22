---
name: qracer
description: Drive real apps with the qracer CLI to verify that features work, and leave an evidence bundle (step log, snapshots, screenshots, recordings, SHA-256 manifest). Use it when writing or checking a feature map (features/*.md, scenes/*.toml), when observing a screen and pressing elements to confirm the result, and when reporting verification results with evidence.
---

# qracer

qracer is a CLI that observes and operates a target app through an adapter (`web`, `macos`, `windows`, `vm`, or an external program). Each command sends one request to a per-user daemon that owns sessions; the daemon starts automatically on the first command and exits after 15 minutes without open sessions.

## Core Do / Don't rules

- **No-focus safety:** Never pass `--allow-foreground` while the user is using the PC, and never automatically retry a failed semantic action with global, foreground, or targeted input.
- **Never resend dispatched input:** When an error reports `action_dispatched: true` or `retry: observe_only` — including post-action safety guards (`focus_disturbed`, `window_raised`, `pointer_disturbed`, `global_input_leaked`), `user_intervention`, `partial_action`, or `observation_uncertain` — do **not** resend; observe only and report as-is with evidence.
- **Break observation loops:**
  - `observation_uncertain`: never resend (`observe_only`), stop repeating identical `wait` calls and report `unverified (observation_uncertain)`. A fully covered window is no reason to ask the user to uncover it: qracer makes a covered Flutter app draw where it is and reports uncertainty only when a frame, the tree or a text value could not be proven current (`details.unproven`, `text_values_unverified`, `--reference macos`) (`wait` returns `adapter_failed`; `act --expect` populates `data.expect.error` with exit 1; `act --require-effect` logs only on the internal `effect` step — `--reference errors`).
  - `stale_ref` (`resume_needs_snapshot` with `details.latest_snapshot.basis: "window_covered"`): stop repeating `snapshot`; no new frame could be proven. Attach again with the app's `capture_endpoint` if it was missing, else report `unverified`; never ask the user to uncover the window.
- **Verify intent with `--expect`:** Attach `--expect` by default to state-changing actions and the end of `--actions` batches. Without `--expect`, `value_read_back` depends on the adapter and op (`set-value`, `type-text --input semantic`, `select-text`, and `replace-text` can return `verified` where supported — e.g. web `select-text`/`replace-text` do while plain `type-text` does not, and macOS `select-text` verifies when read-back is `matched`); other ops yield `verdict: unknown`. With `--require-effect` alone, an unchanged tree yields `unchanged` (exit 1), effect re-observation is skipped if already `verified` via `value_read_back`, and effect change alone never produces `verified`.
- **Batch static, split dynamic:** Group static form/repetitive inputs with `act --actions`, but **split the batch** and take a fresh `snapshot` at dynamic re-render boundaries (search, filter, tab switch, modal open/close, route change).
- **Full `snapshot` for recovery, `--diff` only when healthy:** Never run `snapshot --diff` right after `stale_ref`, `element_gone`, `document_replaced`, or `partial_action` — take a full `snapshot`. Reserve `--diff` for small incremental changes on a healthy screen.
- **`snapshot` vs `shot`:** Judge text, form values, labels, counts, and element states from `snapshot`; even if you save an evidence `shot`, don't open it for these. Open images only for visual checks (colors, layout, overlap, charts, icons, badges, canvas). Take `shot` promptly, never during `protected_interval`; on macOS prefer app-owned pixels (`--allow-system-capture` only if permitted).
- **Fast models & subagents:** Keep batches short on static forms; on dynamic screens use single actions or short units + fresh `snapshot`. After **2 consecutive identical errors** or **any safety guard / intervention error**, stop ad-hoc retries and return/escalate to the coordinator or a stronger model.

## Installation and build identity

- Binary: put `qracer` on PATH (`cargo build --release -p qracer`).
- Skill & embedded references: save `qracer skills get qracer` as `<skills>/qracer/SKILL.md` and read any embedded reference via `qracer skills get qracer --reference <name>`. Binary and skill must come from the same build.
- `qracer --version` prints `qracer <SemVer> (<7-char commit> <commit date>)` (minor = feature, patch = fix, major = breaking; same version + different commit = different build). Copy it verbatim into reports.

## References

Open details only when needed via `qracer skills get qracer --reference <name>` (identical to `references/<name>.md`).

| Name | Contents & keywords |
|---|---|
| `--reference act` | `--input`, `--at` coordinates, double-click, `--actions` batches & split boundaries, `select-text`/`replace-text`, `--expect`/`--require-effect`, `--diff` recovery, `observation_uncertain`, delivery, `wait --after`, `user_intervention`/`window_covered` |
| `--reference evidence` | Bundle layout, `summary.json`, `manifest.json`, `detail.timing_ms` & `unmeasured_steps`, `qracer evidence stats` (`by_act_op`, TPS, safety), screenshot staleness |
| `--reference privacy` | `protect` masking allowlist, sensitive/password fields, `private_window`, protection boundaries |
| `--reference recording` | `qracer record`, scope, `fill` (`source`/`held`/`black`), timeline, protected black frames, `recover`/`export` |
| `--reference feature-map` | `qracer.toml`, `features/*.md`, `scenes/*.toml`, `map validate`/`run`/`promote`/`coverage`/`affected`/`init`/`update` |
| `--reference web` | Web adapter: headless/connect/`attach=`, tabs/popups, native dialogs |
| `--reference macos` | macOS adapter: human/semantic input, Flutter/Electron activation, guards, `observation_uncertain`, `focus_settle_ms`, `cursor_travel_ms`, OS capture |
| `--reference windows` | Windows UI Automation adapter |
| `--reference vm` | VM guest adapter (QMP coordinates) |
| `--reference external` | External adapter registration & `untrusted_adapter_config` rules |
| `--reference profiles-and-sandboxes` | `prepare --profile`/`--sandbox`, `qracer profile trust`, `qracer sandbox`, isolation limits |
| `--reference errors` | Warning table (`observation_stale`, `tree_collapsed`, `semantic_fallback`), error codes (`stale_ref`/`window_covered`, `observation_uncertain`, post-action guards, `untrusted_adapter_config`), daemon |

## Basic flow

```sh
qracer prepare --adapter <name> --target <spec> [--feature <id>] [--scene <id>]   # session ID, capabilities, evidence dir
qracer snapshot --session <ID>                    # new generation, each element gets @<generation>:e<n>
qracer act --session <ID> --ref @1:e2 --op press --expect "name=Saved"  # act + verify intended result
qracer snapshot --session <ID>                    # observe again after an action
qracer shot --session <ID>                        # screenshot: id (s1), pixel size, scale, window frame
qracer cleanup --session <ID>                     # release resources, seal bundle (idempotent)
```

- Always pass `--json` programmatically: single-line `{"ok":true,"data":{...}}` or `{"ok":false,"error":{"code","message","details"}}`.
- Exit codes: 0 success, 1 execution failure (adapter error, unmet condition), 2 usage/validation error, 3 daemon connection failure or version mismatch.
- Always `cleanup` when done; attached apps are not terminated, only apps qracer launched are closed.
- Read top-level `warnings` first (`code`, `message`, `hint`, `details`; see `--reference errors`).
- If the app is not running (`app_not_running`), wait with `--wait-for-app <seconds>` (max 120) or launch with `launch=true`. For trusted session-scoped sandboxes use `prepare --profile <name>` (`cleanup` tears them down; trusting a profile via `qracer profile trust` is approved only by a human, `--reference profiles-and-sandboxes`).
- `prepare` `preflight` reports environment, capabilities, target, and observation separately (unchecked items are `unverified`). Opt in with `--check-connect IP:PORT`, `--check-file ABSOLUTE_PATH`, `--check-observation`, `--check-expect`; any failure or `unverified` exits 1 with the session open, so `cleanup` it.

## Ref rules

- `snapshot` increments the observation generation by 1 (even on failure). Refs use `@<generation>:e<n>` and **only current-generation refs** are accepted; earlier refs and disappeared elements fail with `stale_ref`. Short forms like `@e12` are rejected.
- `act --expect` observes again internally and increments the generation; take a new `snapshot` for subsequent refs.
- Where no ref exists, target pixels of the latest `shot` (`--at s3:812,440`). Older shots yield `shot_stale` and moved windows yield `window_moved`; no input is sent (`--reference act`).

## No-focus rules

The `prepare` capability table lists per-action `support` (`supported`, `partial`, `unsupported`, `permission_denied`), `input_class`, `needs_foreground`, `human`, and `partial_details`.

| `input_class` | Meaning |
|---|---|
| `semantic` | Accessibility or DOM semantic action; never mixes with user input |
| `targeted-input` | Synthetic input sent only to the target process, window, or tab |
| `global-input` | Injected into the system input stream; mixes with user keyboard/mouse |

- Strict mode is default: `global-input` or `needs_foreground` fails with `focus_required` unless `--allow-foreground` is given. **Never allow it while the user is using the PC.** A scene's `allow_foreground = true` is a marker, not permission.
- macOS `raise` is unsupported; qracer rejects as `adapter_failed` any adapter result more invasive than declared.
- Choose path via `act --input human|semantic` (default `human` on macOS/web, `semantic` on Windows). Report according to `input_path` (`fallback_reason` + `semantic_fallback` warning when substituted); `--no-fallback` forbids substitution.
- Same-app overlap on human input yields `adapter_failed` (`covered`) — report as a candidate defect.
- Copy `foreground_switched`, `focus_change_observed`, `verification`, and `detail.guard` verbatim into reports.

## Judging results and no-repeat actions

`verification` has two layers; never merge them in reports.

| Layer | Field | Value | Meaning |
|---|---|---|---|
| Intent check | `verdict` | `verified` | `--expect` matched (`expect_met`) or adapter read back value (`value_read_back`) |
| | | `not_met` | `--expect` did not match (exit 1) |
| | | `unchanged` | Checked with `--require-effect`, tree did not change (exit 1) |
| | | `unknown` | Intent not checked — **not** success |
| Change observation | `effect` | `changed` | Before/after fingerprint changed (`effect_basis`) |
| | | `no_change` | Compared, nothing changed |
| | | `unknown` | Could not compare |

- **`changed` is not `verified`.** `--expect` supports `state` (`exists`, `absent`, `enabled`, `disabled`, `focused`, `checked`, `selected`, `expanded`), `name~=partial`, `count=N`, and `--within MS` (e.g., `--expect "name=New task" --expect state=absent`). Wait without acting via `qracer wait --session <ID> --expect ... --within 3000`.
- `no_change` signals a press may not have worked; never judge `double-click` successful from `effect=changed` alone.
- Pass a fixed `--request-id` for non-idempotent actions (send, save, delete); repeats fail with `duplicate_request`. Check late effects only with `qracer wait --session <ID> --after <seq> --expect ... --within 2000` and report both initial and re-observed results.
- Batches (`act --actions '[...]'`, macOS/web, max 32): if a post-action guard fails after partial dispatch, top-level `phase` is `post_action_guard` (preserving `failed_index`); guard or `user_intervention` failures take top priority — stop immediately, observe, and report (never send remaining entries). On an ordinary `partial_action` stop, never resend the whole batch; take a full `snapshot` (no `--diff`) and send only entries confirmed not yet dispatched or applied (`--reference act`).
- On macOS `user_intervention`, the session pauses: wait for the human to finish, then `snapshot` → check state → `qracer resume --session <ID>`.

## Reading evidence

Evidence stays in `<evidence_root>/<session ID>/` (default `$QRACER_HOME/evidence`; `cleanup` keeps it): `steps.jsonl`, `snapshots/`, `shots/`, `recordings/`, `summary.json`, `manifest.json` (`--reference evidence`).

Report the three states in `summary.json` separately; never merge them into a single "success".

| Field | Values | Meaning |
|---|---|---|
| `returned` | `all` · `partial` · `none` | Did steps return normally? |
| `conditions` | `met` · `unmet` · `not_checked` | Did checked conditions hold? (`not_checked` if none checked) |
| `evidence` | `complete` · `partial` · `missing` | Were all intended artifacts kept? |

- `counts` tallies `returned`, `unsupported`, `skipped` (blocked by no-focus rules), and `failed` separately; never count `unsupported` or `skipped` as success.
- `manifest.json` SHA-256 hashes prove only post-seal file integrity (not tampered with), never that screen content is true.
- Report `producer.version` and (for profile/sandbox runs) `request.sandbox.{id, profile, ownership}` from the first `prepare` line.
- Aggregate latency, TPS, verdicts, `observation_uncertain`, and guard metrics across bundles or `steps.jsonl` with `qracer evidence stats <bundle-or-root-or-steps.jsonl...> --json` (`--reference evidence`).

## Sensitive data protection and recording

- **Protect (`--reference privacy`):** Run `qracer protect start --session <ID> [--label login]` **before** showing sensitive screens, and `protect end` **only after** sensitive content has left the screen (`protect status` checks state). While protected, `shot` fails (`protected_interval`), recordings write black frames, and evidence keeps only allowlisted non-text fields; protection **continues after recording stops** until `protect end` or `cleanup`. Password/sensitive fields are always masked (`protected`, `redacted`, `value: "[redacted]"`). macOS auto-protects visible private windows (`private_window`); web needs manual `protect start`. Earlier PNGs/frames are not retroactively masked; never pass real secrets in `--value`/`--expect`.
- **Record (`--reference recording`):** Only when a review video is needed: `qracer record start --session <ID> [--allow-system-capture]` right before interaction, `record mark --label <ascii-id>`, `record stop` right after (no idle waits), `record export --bundle <sealed> --out <new dir>`. Captures one window interior only: macOS requires `--allow-system-capture` and the Screen Recording permission (OS indicator appears); web records only launched tabs and refuses `tab --switch`; `ffmpeg`/`ffprobe` required. Protected intervals are always `black`; judge outcomes by `verification`, not video.

## Feature map

Store `qracer.toml` (`schema_version`, `default_adapter` for adapter name selection only — never `[adapters.*]`, `evidence_dir`, `[prepare]`), `features/<id>.md` (TOML front matter `+++` with `schema_version`, `id`, `surfaces`, `scenes` + Markdown body), and `scenes/<id>.toml` in `qracer/` (`--root DIR`, `--reference feature-map`).

- **Whole-codebase coverage:** Include unobserved features/elements with code evidence (`source`, `status = "code-backed"`). Never invent unbacked values; only `qracer map promote` writes `verified`, promoting only steps that actually passed in a bundle sealed by `cleanup` whose manifest hashes match.
- Execution steps live **only** in `scenes/<id>.toml`; `map run` stops at the first failure and never extracts or runs commands from Markdown prose.
- Commands: `qracer map validate`, `map list`, `map show`, `map coverage`, `map affected`, `map run <scene> --session <ID>`, `map promote <scene> --from-evidence <session|bundle> [--write]`. `map init` and `map update` preview only; they write only when given the same options plus `--apply PLAN_ID`.
- **Trust & permissions:** `[adapters.*]` in project `qracer.toml` fails `prepare` (`untrusted_adapter_config`) and `map validate` (`map_invalid`, `details.errors[].code: untrusted_adapter_config`). Tell the user to move adapter config to `$QRACER_HOME/config.toml` and stop without working around it. `$QRACER_HOME` and `$QRACER_HOME/config.toml` must be owned by the user, not symlinks, and not writable by group or others (otherwise `untrusted_adapter_config`; leave permission fixes to the user).

## Adapter summary

| Adapter | Attach target | Key rules |
|---|---|---|
| `web` | `<url>` (headless Chrome), `--connect`, `attach=<url>` | Tab-scoped input; cursor stays put. Popups via `qracer tab` / `tab --switch`. `--connect` needs user permission |
| `macos` | `bundle_id=…`, `pid=…`, `app=…` (+ `launch=true`, `window=`, `capture_endpoint=`) | Needs Accessibility. Default human input preserves foreground, focus, cursor. `shot` prefers app-owned CDP/VM pixels; OS capture needs `--allow-system-capture` |
| `windows` | `pid=…`, `exe=…`, `window=…` | UI Automation semantic default; pointer actions are global input (`--allow-foreground`) |
| `vm` | Register QMP in user config, `vm=<UUID>` | Guest coordinates only; no accessibility tree (`verdict: unknown`) |
| External | User config `$QRACER_HOME/config.toml` only | Absolute path + arg array; forbidden in project files |

- **macOS notes:** Every action records `detail.guard` (post-action guard failures carry `action_dispatched: true`, `retry: observe_only`; report as-is). Never repeat a macOS Flutter send button (use `wait --after`). Virtual activation, adaptive `focus_settle_ms`, and `cursor_travel_ms` live in `--reference macos`.
- Missing permissions yield `permission_denied` (`details.permission`); qracer never opens dialogs. After the user grants permission, run `qracer daemon stop`.

## Error handling

| Code | What to do |
|---|---|
| `stale_ref` | Full `snapshot` (`shot` for coordinates; no `--diff`). **Stop looping** if `resume_needs_snapshot` reports `window_covered`: add `capture_endpoint` or report `unverified`. On `app_exited`/`target_exited`, start a new session |
| `focus_required` | Use a semantic action, or `--allow-foreground` only with user permission |
| `session_not_found` | Session closed or daemon restarted; start from `prepare` |
| `timeout` · `adapter_failed` | Read `details.reason`, `action_dispatched`, `retry`. Follow Core Do/Don't rules for `observation_uncertain` and post-action guards (`observe_only`, never resend) |
| `version_mismatch` | Another build's daemon has open sessions; `cleanup` with that build or `qracer daemon stop` and retry |
| `untrusted_adapter_config` · `untrusted_profile` | Tell the user and stop |
| `sandbox_failed` | Report `details.step` and `log_tail` (already cleaned up) |

Other error codes and warning definitions are in `--reference errors`.
