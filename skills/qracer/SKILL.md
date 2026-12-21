---
name: qracer
description: Drive real apps with the qracer CLI to verify that features work, and leave an evidence bundle (step log, snapshots, screenshots, recordings, SHA-256 manifest). Use it when writing or checking a feature map (features/*.md, scenes/*.toml), when observing a screen and pressing elements to confirm the result, and when reporting verification results with evidence.
---

# qracer

qracer is a CLI that observes and operates a target app through an adapter (web, macos, windows, vm, or an external program). Each command is a short-lived CLI process that sends one request to a per-user daemon; the daemon owns the sessions. The daemon starts on its own with the first command and shuts down after 15 minutes without sessions.

## Installation and build identity

- Binary: put `qracer` on PATH (from the repository: `cargo build --release -p qracer`).
- Skill: this file and its references are embedded in the binary. Save `qracer skills get qracer` as `<skills>/qracer/SKILL.md`. The binary and the skill must come from the same build for commands and descriptions to match.
- `qracer --version` prints `qracer <SemVer> (<7-char commit> <commit date>)`. New features bump minor, bug fixes bump patch, breaking changes bump major; the same version with a different commit is a different build. Copy this line verbatim into reports.

## References

Open details only when needed. They can always be printed with `qracer skills get qracer --reference <name>` (identical to `references/<name>.md` in the installed skill folder).

| Name | Contents |
|---|---|
| `--reference act` | Input paths, screen coordinates, double-click, `--actions` batches, text selection and replacement, condition checks, delivery and late effects, human intervention |
| `--reference evidence` | Evidence bundle layout, `summary.json`, screenshot metadata |
| `--reference privacy` | What is masked and how during protected intervals, sensitive fields, private windows |
| `--reference recording` | Session recording: supported scope, frame fill (`fill`), timeline, protection and recording, recovery and export |
| `--reference feature-map` | Feature map files, scenes, `map` commands, promotion, coverage |
| `--reference web` | Web adapter: launch modes, input, tabs and popups, native dialogs |
| `--reference macos` | macOS adapter: input, Flutter and Electron, safety guards, screenshots, virtual cursor |
| `--reference windows` | Windows adapter |
| `--reference vm` | VM guest adapter |
| `--reference external` | External adapter registration and trust rules |
| `--reference profiles-and-sandboxes` | Profiles (trusted launch environment definitions) and sandboxes: `prepare --profile` and `--sandbox`, `qracer sandbox`, cache, limits of isolation |
| `--reference errors` | Warning code table, handling per error code, daemon |

## Basic flow

```sh
qracer prepare --adapter <name> --target <spec> [--feature <id>] [--scene <id>]   # session ID, capability table, evidence folder
qracer snapshot --session <ID>                    # new observation generation, each element gets an @<generation>:e<n> ref
qracer act --session <ID> --ref @1:e2 --op press --expect "name=Saved"  # act + check the intended result
qracer snapshot --session <ID>                    # observe again after an action
qracer shot --session <ID>                        # screenshot (in the bundle): id (s1), pixel size, scale, window frame
qracer cleanup --session <ID>                     # release resources, seal the bundle (safe to call repeatedly)
```

- Always use `--json` when reading output programmatically. Output is a single line: `{"ok":true,"data":{...}}` or `{"ok":false,"error":{"code","message","details"}}`.
- Exit codes: 0 success, 1 execution failure (adapter error, unmet condition), 2 usage or validation error, 3 daemon connection failure or version mismatch.
- Always `cleanup` when done. The daemon does not shut down while a session is open. Apps that qracer only attached to are not terminated; only apps qracer launched are closed.
- Read the top-level `warnings` of a result first (`code`, `message`, `hint`, `details`). Handling per code is in `--reference errors`.
- If the app is not running yet, `prepare` fails with `adapter_failed` (`app_not_running`). To wait, use `--wait-for-app <seconds>` (max 120). To launch the app, use `launch=true`.
- Apps that need services, ports or an isolated home are launched with a trusted profile: `qracer prepare --profile <name>` starts a session-scoped sandbox and `cleanup` tears it down too. Trusting a profile (`qracer profile trust`) is done by a human (`--reference profiles-and-sandboxes`).
- The `preflight` of `prepare` reports environment, supported features, target and observation separately; conditions that were not checked are `unverified`. Check only what you need with `--check-connect IP:PORT` (TCP connect only), `--check-file ABSOLUTE_PATH` (existence and readability only), `--check-observation`, `--check-expect`. Any failure or unverified result exits 1 and leaves the session open, so `cleanup` it.

## Ref rules

- `snapshot` increments the observation generation by 1. Refs look like `@<generation>:e<n>` and **only refs of the current generation** are accepted. Refs from an earlier generation are `stale_ref`. A failed snapshot also increments the generation.
- `act --expect` observes again, so it also increments the generation. Afterwards use refs from a new `snapshot`.
- Even with the right generation, a ref whose element has disappeared is `stale_ref`. Observe again and find the element anew.
- Short forms like `@e12` are not accepted.
- Where there is no ref, point at pixels of the most recent `shot`, like `--at s3:812,440`. An older screenshot yields `shot_stale`, and a window that moved since yields `window_moved`; in both cases no input is sent (`--reference act`).

## No-focus rules

The `prepare` capability table lists, per action, `support` (`supported`, `partial`, `unsupported`, `permission_denied`), `input_class`, `needs_foreground`, and the human path (`human`). For `partial`, the reason is in `partial_details`.

| `input_class` | Meaning |
|---|---|
| `semantic` | Accessibility or DOM semantic action. Never mixes with user input |
| `targeted-input` | Synthetic input sent only to the target process, window or tab |
| `global-input` | Input injected into the system input stream. Mixes with the user's keyboard and mouse |

- Strict mode is the default. An action that is `global-input` or `needs_foreground` fails with `focus_required` without calling the adapter unless `--allow-foreground` is given. **Do not allow it while the user is using the PC.** A scene's `allow_foreground = true` is a marker, not a permission.
- Do not retry a failed semantic action with global or foreground input. qracer does not do that either, and rejects as `adapter_failed` any adapter result that reports more invasive input than it declared.
- Choose the path with `act --input human|semantic` (default `human` on macOS and web, `semantic` on Windows). The actual path is in `input_path`; if another path was substituted, `fallback_reason` and a `semantic_fallback` warning are recorded. Report according to `input_path`. If only human input may pass, use `--no-fallback`.
- If another element of the same app covers the human input point, the result is `adapter_failed` (`covered`). It means a human could not press it, so report it as a candidate defect.
- Copy `foreground_switched`, `focus_change_observed`, `verification` and `detail.guard` from the `act` result into the report as is.

## Judging action results

`verification` has two layers. Do not mix them when reporting.

| Layer | Field | Value | Meaning |
|---|---|---|---|
| Intent check | `verdict` | `verified` | `--expect` matched (`expect_met`) or the adapter read the value back to confirm it (`value_read_back`) |
| | | `not_met` | `--expect` did not match. Exit 1 |
| | | `unchanged` | Checked with `--require-effect`, but the tree did not change. Exit 1 |
| | | `unknown` | The intent was not checked. This is not success |
| Change observation | `effect` | `changed` | Something changed between before and after the action (`effect_basis`) |
| | | `no_change` | Compared, and nothing changed |
| | | `unknown` | Could not compare |

- **`changed` is not `verified`.** To use a result as evidence of success, describe it with `--expect` and get `verified`. Actions that change state (send, save, log in, close a modal) get `--expect` by default. Example: `--expect "name=New task" --expect state=absent`.
- Pass `--expect key=value` multiple times. `state` is `exists` (default), `absent`, `enabled`, `disabled`, `focused`, `checked`, `selected` or `expanded`; also `name~=partial` and `count=N`. For late changes use `--within MS`. To wait without acting: `qracer wait --session <ID> --expect ... --within 3000`.
- `no_change` signals that the press may not have taken effect. Try another path and record the attempts in the report.
- A `double-click` is never judged successful from `effect=changed` alone (only the selection highlight may have changed).

## Actions that must not happen twice

- Give a fixed `--request-id` to actions that are dangerous to repeat, such as send, save or delete. The same ID in the same session is blocked with `duplicate_request`.
- If an error's `details.action_dispatched` is `true`, the input already reached the app. `null` means unknown. With `retry: observe_only`, do not send it again.
- Check late effects only with `qracer wait --session <ID> --after <seq of the act> --expect ... --within 2000`, without resending the input. Report the initial result and the re-observed result together.
- To send several inputs without observing in between, use `act --actions '[...]'` (macOS and web, at most 32 items). If it stops midway, do not resend the whole batch; `snapshot` and send only the rest (`--reference act`).
- On macOS, the session pauses when a human operates the target app (`user_intervention`). Do not resend the same input; when the human is done, continue with `snapshot` → check the state → `qracer resume --session <ID>`.

## Reading evidence

Evidence stays in `<evidence_root>/<session ID>/` (default `$QRACER_HOME/evidence`) and `cleanup` does not delete it. It contains `steps.jsonl`, `snapshots/`, `shots/`, `recordings/` if recorded, `summary.json` and `manifest.json` (`--reference evidence`).

Read the three states in `summary.json` separately; never merge them into a single "success" in a report.

| Field | Values | Meaning |
|---|---|---|
| `returned` | `all` · `partial` · `none` | Did the steps return normally? |
| `conditions` | `met` · `unmet` · `not_checked` | Did the checked conditions hold? `not_checked` if nothing was checked |
| `evidence` | `complete` · `partial` · `missing` | Were all intended artifacts kept? |

- `counts` tallies `returned`, `unsupported` (unsupported or no permission), `skipped` (not run because of the no-focus rules) and `failed` separately. Skipped and unsupported steps are not counted as success.
- The hashes in `manifest.json` only show that files did not change after sealing. They do not prove that the screen content is true.
- The build that produced a bundle is `producer.version` in the first `prepare` line.
- For profile or sandbox sessions, copy `request.sandbox.{id, profile, ownership}` from the first `prepare` line into the report.

## Sensitive data protection

Use this when values such as passwords, verification codes or card numbers appear on screen or are being typed. It works per session, whether or not recording is on.

```sh
qracer protect start --session <ID> [--label login]   # before showing a sensitive screen
qracer protect status --session <ID>                  # whether protection is on, and why (explicit · private_window)
qracer protect end --session <ID>                     # after the sensitive content has left the screen
```

- While protected, `shot` is refused with `permission_denied` (`protected_interval`) and recording inserts fully black frames. Protection continues after recording stops, until `protect end` or `cleanup`. `record mark --kind sensitive-start`/`sensitive-end` turns the same protection on and off.
- Steps during protection keep only allowlisted fields in the evidence (verdict, delivery state, shapes such as ref and op); values, expected conditions, coordinates and messages are masked. Success responses are unchanged, so the screen can still be read.
- Password fields are always masked, even without protection (`states` contains `protected` and `redacted`, `value` is `"[redacted]"`). A `--value` sent to a sensitive field is never stored anywhere.
- When a private browsing window is visible (macOS), the session is protected automatically (`private_window`). The web adapter cannot detect this, so `protect start` yourself when needed.
- PNGs and video frames that were already saved are not masked. Run `protect start` **before showing** a sensitive screen. Never put real secrets into `--value` or `--expect`.
- Detailed rules are in `--reference privacy`.

## Session recording

Use it only when a review video is needed. Details are in `--reference recording`.

```sh
qracer record start --session <ID> [--allow-system-capture]   # right before the actual interaction
qracer record mark --session <ID> --label <ascii-id>
qracer record stop --session <ID>                             # as soon as the interaction ends
qracer record export --bundle <sealed bundle> --out <new folder>     # review.html
```

- macOS needs `--allow-system-capture` and the Screen Recording permission, and the OS recording indicator appears. web records only the browser tab that qracer launched. VM, Windows and external adapters are `unsupported`. `ffmpeg` (libx264) and `ffprobe` must be on PATH.
- **Only the inside of one window is captured.** Interaction that moves outside the window (another app or window, the desktop, popups outside the window) is not in the video. During web recording, `tab --switch` is refused.
- `record start` right before the actual interaction and `record stop` as soon as it ends. Do not record idle periods such as launch waits, preparation or waiting for a human. Video is real time, so idle time makes it longer and consumes the size limit.
- Each frame records `status`, `synthetic_gap` and `fill` in `recordings/timeline.jsonl`. `fill: source` is a frame the source delivered for that tick, `held` fills an ordinary capture gap (`scheduler_gap`, `frame_timeout`, `timeout`, `no_new_frame`) with the previous good frame, and `black` is a black frame. Of the summary's `gap_frames`, `held_gap_frames` counts the filled ones.
- **Protected intervals are always `black`.** The previous frame is discarded when protection starts and ends, so frames from before protection are never reused after `sensitive-end`. Before the first good frame, when the window is off screen or minimized, for black or empty sources, lost permission, and unknown sources, frames are also `black`.
- A `held` image or a received frame is not evidence that the app redrew. Judge by the step log (`verification`), not by the video.

## Feature map

Put `qracer.toml`, `features/<id>.md` (TOML front matter + body) and `scenes/<id>.toml` (execution steps) in the project's `qracer/` folder (`--root DIR`). Details are in `--reference feature-map`.

- **The map covers the whole codebase.** Features and elements not yet observed are also added, with code evidence (`source`) and `status = "code-backed"`. What is forbidden is values without evidence. Only `qracer map promote` writes `verified`.
- `qracer map validate` (errors as file:line), `map list`, `map show`, `map coverage`, `map affected`, `map run <scene> --session <ID>`, `map promote <scene> --from-evidence <session|bundle> [--write]`.
- `map init` and `map update` only preview; they write only when given the same options plus `--apply PLAN_ID`.
- `map run` stops at the first failure. It never extracts and runs commands from the prose of a scene body. `promote` promotes only steps that actually passed in a bundle that was sealed by `cleanup` and whose hashes match.
- If the project `qracer.toml` contains `[adapters.*]`, `prepare` fails with `untrusted_adapter_config` and `map validate` with `map_invalid` (`details.errors[].code: untrusted_adapter_config`). Tell the user to move the table to the user config. Do not work around it.
- The user config `$QRACER_HOME/config.toml` and `QRACER_HOME` are read only if they are owned by the user, are not symbolic links, and are not writable by group or others. Otherwise the result is `untrusted_adapter_config`; leave changing permissions to the user.

## Adapter summary

| Adapter | How to attach | Things to know |
|---|---|---|
| `web` | `--target <url>` (launches headless Chrome), `--connect`, `attach=<url>` | Input goes only to the tab; the real cursor stays put. Popups via `qracer tab` and `tab --switch`. connect uses the user's browser, so only with permission |
| `macos` | `--target bundle_id=…`, `pid=…`, `app=…` (+ `launch=true`, `window=`, `capture_endpoint=`/`capture_endpoint_file=`) | Needs the Accessibility permission. Default human input goes only to that app's windows and preserves the foreground app, focus and cursor. `shot` captures without an indicator when app-owned CDP/VM pixels exist; otherwise it needs `--allow-system-capture` |
| `windows` | `--target pid=…`, `exe=…`, `window=…` | UI Automation semantic actions by default. Pointer actions are global input and need `--allow-foreground` |
| `vm` | Register the QMP socket in the user config, `--target vm=<UUID>` | Guest screen coordinate input only, no accessibility tree, verdict is `unknown` |
| External | Register only in the user config `$QRACER_HOME/config.toml` | Run by absolute path with an argument array; registering in project files is forbidden |

- macOS Flutter and Electron: virtual activation is used only when the app is not in the foreground. Flutter background left-click actions use `clickCount = 0` (right-click `1`) to prevent window Z-order raises and double presses; virtual activation is kept for the session so it does not flicker on every click, and is deactivated on user intervention (non-foreground) or `cleanup`. If the app is already in the foreground, it is not sent (`detail.synthetic_activation: false`). Typed characters keep a 40 ms interval between keys regardless of foreground state. `detail.activation_acknowledged` is present only when that action actually sent a new virtual activation.
- If after pressing a macOS Flutter send button the condition does not match or observation drops, check only with `wait --after` and never repeat the send.
- On macOS, every action measures the foreground app, focus, window Z-order, cursor and global input in `detail.guard`, and fails with `focus_disturbed`, `window_raised`, `pointer_disturbed` or `global_input_leaked` if any of them drift. Report such errors as is, with evidence.
- Without a permission the result is `permission_denied` (`details.permission`). qracer does not open permission dialogs. After the user grants it, restart the daemon with `qracer daemon stop`.

## Error handling

| Code | What to do |
|---|---|
| `stale_ref` | `snapshot` again (`shot` again for coordinates). If the app exited (`app_exited`, `target_exited`), start a new session |
| `focus_required` | Switch to a semantic action, or use `--allow-foreground` only with the user's permission |
| `session_not_found` | The session was cleaned up or the daemon restarted. Start from `prepare` |
| `timeout` · `adapter_failed` | Read `details.reason` and `action_dispatched`. If the input already went through, do not resend; observe |
| `version_mismatch` | A daemon of a different build has open sessions. `cleanup` with the qracer that opened them, or `qracer daemon stop` and retry |
| `untrusted_adapter_config` · `untrusted_profile` | Tell the user and stop |
| `sandbox_failed` | Report `details.step` and `log_tail`. Whatever was launched has already been cleaned up |

Other codes and the warning table are in `--reference errors`.
