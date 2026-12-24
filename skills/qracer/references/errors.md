# Warnings, error codes and the daemon

## Warnings (`warnings`)

If a result has a top-level `warnings` array, read it first. Each entry has `code`, `message`, `hint` and `details` (the original adapter note). In text mode they appear on standard error as `warning[<code>]: ... (hint: ...)`. The same notes are also kept in `diagnostics.notes` in the evidence.

| `code` | Meaning | What to do |
|---|---|---|
| `text_values_unverified` | The values of `text_values_unverified` Flutter text fields could not be confirmed to be the app's and were left out (`platform.value_reliable: false`), or the tree lacks the fields altogether (`platform.text_fields_missing`) | Conditions on those values or fields end in `observation_uncertain`. Judge the field by `qracer shot` (`--reference macos`) |
| `observation_stale` | The window is fully covered and qracer could not prove that the app drew a new frame, or the accessibility tree differs from what the app holds (`details.unproven`) | Do not trust the observation. Give qracer the app's frame source (`capture_endpoint`, `--reference macos`) instead of asking for the window; otherwise report it as unverified |
| `tree_collapsed` | The accessibility tree does not match the window (empty window, a single element covering the whole window, a sharp drop in node count). `reason`, `details.nodes` and `details.baseline` | Do not trust refs; confirm with `shot` and press with `--at s<N>:x,y`. Report it as a collapse |
| `tree_shrunk` | The node count dropped to 40–50% of the recent baseline with almost no new labels (`node_count_halved`). Comes with `window_size_changed` | `snapshot` again after a moment. If unchanged, cross-check with `shot`. Do not conclude it is a collapse; report it as a candidate |
| `unknown_feature` · `unknown_scene` | The `--feature` or `--scene` of `prepare --root <map>` is not in the map (exit 0) | Check the ids with `qracer map list` and `map validate` |
| `project_prepare_ignored` | The `[prepare]` section of the project `qracer.toml` was not applied (`not_allowed`, `adapter_kind`, `over_user_limit`) | Tell the user. To apply it, the user writes an allowance into `$QRACER_HOME/config.toml` |
| `semantic_fallback` | Human input was requested but a semantic action was used (`details.reason`: `no_human_path`, `no_frame`, `not_text_field`, `not_focused`, `no_stepper_arrow`, `no_scroll_area`, etc.) | Report it as a semantic action. If only human input may pass, use `--no-fallback` |
| `requires_unchecked` | The `requires` (preconditions such as being logged in) of a `map run` scene were not checked | Check the preconditions yourself and note them in the report |
| `private_window` | A private browsing window is visible, so the session was protected automatically | `protect end` only when the user has judged that the window shows nothing sensitive |
| `screen_recording_indicator` | OS capture turned on the recording indicator | Note in the report that the indicator was visible to the user |
| `inherit_env_unavailable` | `[isolation] inherit_env` of the profile names variables the daemon did not get when it started (`details.names`), usually because the profile was trusted while the daemon ran; its programs run without them | `qracer daemon stop` when no session is open, then run the command again |

## Error codes

Exit codes: 0 success, 1 execution failure (adapter error, unmet condition), 2 usage or validation error, 3 daemon connection failure or version mismatch.

| `error.code` | What to do |
|---|---|
| `invalid_args` | Fix the arguments. Read `details.reason` |
| `map_invalid` | Fix the file:line entries in `details.errors[]` |
| `session_not_found` | The session was cleaned up or the daemon restarted. Start from `prepare`. `details.previous_daemon` (`pid`, `version`, `started_at`, `exit: "unclean"`) means the daemon that held it ended without recording a stop: the session and its unsealed bundle are lost, so report that instead of retrying |
| `stale_ref` | Take a full `snapshot` (`shot` again for coordinates); do **not** use `snapshot --diff` right after `stale_ref`, `element_gone`, `document_replaced`, or `partial_action`. **Loop-break exception:** if `details.reason` is `resume_needs_snapshot` with `details.latest_snapshot.basis: "window_covered"`, stop repeating `snapshot`; no new frame of the covered window was proven: attach again with the app's `capture_endpoint` if it was missing, otherwise report `unverified`; do not ask the user to uncover the window. If `details.reason` is `app_exited`, `pid_reused` or `target_exited`, start a new session |
| `unsupported` | The action is not available for that adapter or target. Use another path and report it as unsupported |
| `permission_denied` | A permission (`details.permission`, `details.executable`) or a protected interval (`protected_interval`). qracer does not open permission dialogs. After the user grants it in System Settings, restart the daemon with `qracer daemon stop` |
| `focus_required` | Switch to a semantic action, or use `--allow-foreground` only with the user's permission |
| `timeout` | Check `details.action_dispatched`. If `true`, do not resend; observe |
| `adapter_failed` | Read `details.reason`, `details.action_dispatched`, and `details.retry`. For `observation_uncertain` (`retry: observe_only`), the shape depends on the path: `wait` returns `adapter_failed` (`details.reason: "observation_uncertain"`, `condition_status: "unverified"`, `met: null`, `retry: "observe_only"`); `act --expect` returns a normal JSON envelope carrying `data.expect.error` (`reason: "observation_uncertain"`, `condition_status: "unverified"`, `met: null`) with `verdict: "unknown"` and exit 1; `act --require-effect` records the error (`reason`, `retry`, `settle`, `generation` — without `condition_status`/`met`) on the internal `effect` evidence step rather than directly in the `act` reply. In all paths, never resend input, stop repeating identical `wait` calls and report `unverified (observation_uncertain)` with `details.unproven` or the warning's reason; do not ask the user to uncover the window as a routine step (`--reference macos`). `record start` fails with the same reason when no new frame of a fully covered window can be proven. For post-action safety guards (`focus_disturbed`, `window_raised`, `pointer_disturbed`, `global_input_leaked`): all record `action_dispatched: true`, `phase: "post_action_guard"`, `retry: "observe_only"` — never resend; observe and report as-is with evidence. Also handles `covered`, `user_intervention` / `user_intervention_paused` (do not resend; `snapshot` → `resume`), and `app_not_running` |
| `output_limit` | The external adapter exceeded its output limit |
| `daemon_unavailable` | Could not connect to the daemon. `qracer daemon status` |
| `version_mismatch` | A daemon of a different version or build (`build_mismatch`) has open sessions. `cleanup` with the qracer that opened them, or `qracer daemon stop` (cleans up all sessions) and retry. With no open sessions, it switches to the new build's daemon automatically |
| `untrusted_adapter_config` | Adapter configuration is in a project file, or the owner or permissions of the user config are wrong. Tell the user and stop |

## Daemon

```sh
qracer daemon status   # whether it is running, PID, open sessions
qracer daemon stop     # clean up sessions, seal bundles, then exit
```

- The daemon starts on its own with the first command and shuts down after 15 minutes without sessions (change with `QRACER_DAEMON_IDLE_SECS`). It does not shut down while sessions are open.
- `QRACER_HOME` changes the state folder (defaults: macOS `~/Library/Application Support/qracer`, Windows `%LOCALAPPDATA%\qracer`, Linux `$XDG_STATE_HOME/qracer`).
- The daemon gets only allowlisted variables from the command that starts it, with their values: `PATH`, `HOME`, `USER`, `LOGNAME`, `TMPDIR`, `XDG_RUNTIME_DIR`, `LANG`, `LANGUAGE`, `LC_*`, `TZ` and `QRACER_*` (Linux adds the `XDG_*` folders, `DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY` and `DBUS_SESSION_BUS_ADDRESS`; Windows has its own list of system and profile variables). Every other variable, such as a terminal's or a host tool's, stays out of the daemon and of what it starts (browsers, apps). Name more with `[daemon] inherit_env` in `$QRACER_HOME/config.toml` (names, or prefixes ending in `*`); the `[isolation] inherit_env` names of trusted profiles are added too. A changed list takes effect when the daemon starts again (`qracer daemon stop`).

```toml
# $QRACER_HOME/config.toml
schema_version = 1

[daemon]
inherit_env = ["SSH_AUTH_SOCK", "HTTPS_PROXY", "NO_PROXY"]
```
