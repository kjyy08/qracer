# macOS adapter (`--adapter macos`)

Reads and operates macOS apps through the Accessibility API. macOS 14 or later; usable without registration.

```sh
qracer prepare --adapter macos --target bundle_id=com.apple.TextEdit        # attach to a running app
qracer prepare --adapter macos --target pid=4242,window=2                    # attach by pid and look at the second window
qracer prepare --adapter macos --target bundle_id=<id>,launch=true           # launch anew (not brought to the foreground)
qracer prepare --adapter macos --target 'app=/Applications/Example.app'      # an .app path always launches anew
qracer prepare --adapter macos --target bundle_id=<id> --wait-for-app 20     # wait until the app is up
```

- `--target` is one of `bundle_id=`, `pid=` or `app=<absolute .app path>`, optionally followed by `launch=true`, `window=<title or 1-based number>`, and `capture_endpoint=<loopback URL>` or `capture_endpoint_file=<absolute path>` (comma-joined `key=value` pairs or JSON).
- `cleanup` terminates only apps that qracer launched. Apps are launched with `open -g` and do not come to the foreground. If launched hidden with `hidden = true` (`open -j`), `shot` yields `window_not_on_screen`.
- `--wait-for-app <seconds>` re-attaches every 250 ms until the app process is up, waits for a window within the remaining time (max 120, default 0), then settles the toolkit and accessibility ladder. Copy the result `wait_for_app` (`attempts`, `waited_ms`, `window_ready`) into the report. It does not launch the app.
- If the app exited or its pid was reused, the result is `stale_ref` (`app_exited`, `pid_reused`); if an element disappeared, `stale_ref` (`element_gone`).
- Permissions: the Accessibility permission is needed for snapshots and actions. The Screen Recording permission is needed only for explicitly requested OS capture. Without them: `permission_denied` (`details.permission`, `details.executable`). Permission dialogs are never opened. After the user grants it, restart the daemon with `qracer daemon stop`.

## Input

- Human input is the default. An element action first asks which element a human would hit at that point (`detail.hit_test`), and stops with `covered` if a panel, window or overlay of the same app covers it. Another app's window on top is only recorded as `other_app_on_top`. It then sends the pointer move to the window as `mouseMoved` (`detail.events[]`), presses and releases.
- Per action: `press`, `focus` and `toggle` click; `select` clicks the item; `increment` and `decrement` use the stepper arrows; `confirm` and `cancel` are Return and Escape; `set-value` clicks the field → selects all (`cmd+a`, or `cmd+↓` then Delete if that fails) → types → reads back to confirm (`value_rejected` if different; the clearing method is in `detail.cleared_by`); `scroll-into-view` uses the wheel (at most 12 times, `scroll_did_not_reach`); `type-text` clicks the field and then types. `show-menu` has no human path. Actions substituted with a semantic action show an orange `AX` marker at the pointer position.
- Semantic actions (`--input semantic`): `press`, `confirm`, `cancel`, `show-menu`, `increment`, `decrement`, `scroll-into-view`, `focus`, `set-value`, `toggle`, `select`. They press covered buttons too, so they do not prove a human could press them.
- Targeted input (`targeted-input`, no foreground switch): `type-text`, `key` (`Return`, `Tab`, `Cmd+N`), `click`, `double-click`, `right-click`, `drag`, `scroll`, and element actions on the human path. It goes only to that app's windows; the owner's foreground app, keyboard focus and cursor stay as they are. `--allow-foreground` is not needed.
- `type-text` with `--input semantic` inserts the characters directly at the caret when possible and reads back to confirm. If it cannot confirm, the result is `text_not_verified` (`action_dispatched: true`) and it is not repeated automatically.
- `key` accepts left/right modifiers such as `ShiftLeft+Down`, `CtrlRight+a`, `CmdLeft+a` (left if omitted). Pointer actions take modifiers and drag duration (16–5000 ms, default 150) via `--value '{"modifiers":["CmdRight"],"duration_ms":1200}'`. The event log of long interactions keeps the first 223 and last 32 events plus `eventsTruncated`.
- For key input, `detail.input_source` records the input source at that time. Even when a non-Latin input method (such as a Korean IME) is active, `type-text` enters the characters as is.
- `hover` is `partial`. The real cursor does not move; it sends `mouseMoved` (including `mouseEntered` when there are no modifiers), and `detail.hover_observation` records the dispatch and the actual reaction separately. Tracking areas and tooltips that follow the real cursor may not react, so never raise it to `verified` on dispatch alone.
- `raise` is unsupported; if the element cannot perform the action, the result is `not_supported_by_element`.

## Flutter and Electron

- `target_profile.toolkit` in the `prepare` result is one of `appkit`, `flutter`, `electron`, `chromium`. For Flutter, Chromium and Electron, the attributes that enable the accessibility tree (`AXEnhancedUserInterface`, `AXManualAccessibility`) are turned on with a wait of up to 3 seconds, and `cleanup` reverts them (`restored`).
- For Flutter and Electron, which ignore input to inactive apps, virtual activation is used **only when the app is not in the foreground**. The foreground app and keyboard focus stay with the owner. Flutter uses `clickCount = 0` for background left-click actions (`click`, `double-click`, `drag`; right-click uses `clickCount = 1`) so that the window is not raised, keeps virtual activation during consecutive actions so it does not flicker on every click, and deactivates on user intervention (non-foreground) or `cleanup`. Background AppKit and Chromium left-click actions also use an immediate virtual activate/deactivate bracket to prevent window Z-order raises (`detail.synthetic_activation: true`; internal `appKitDefined` events are not put in `detail.events`). If the app is already in the foreground, no virtual activation is sent (`detail.synthetic_activation: false`), because a deactivation event would hide the foreground app's cursor and make the next click serve only to activate the window. `cleanup` also sends no deactivation event to a foreground app (`state: "frontmost"`).
- When deactivation is sent per action (non-foreground Electron), an unconfirmed activation waits 300 ms (Flutter with session-held activation does not deactivate per action and skips the 300 ms wait in `--actions` batches too). When character delivery is confirmed, `detail.activation_acknowledged: true` is recorded **only if that action actually sent a new virtual activation** (the field is absent when the app is in the foreground or a held Flutter activation was reused). Characters typed as keys into these two toolkits keep a 40 ms interval between keys regardless of foreground state, so gaps between entries of an `--actions` batch may widen.
- Flutter does not hit-test its own elements, so it yields `target_container` and `unresolved`, and cannot detect what is covered inside the window.
- The Flutter semantic action `set-value` is `unsupported` (`ax_value_not_app_state`). `set-value` with human input (the default) works.
- **If after pressing a Flutter send button the condition does not match or observation drops**, only check for a late effect with `qracer wait --after <seq> --expect … --within 2000`. Never repeat the send by pressing Return or the button again.
- Flutter's `AXExpanded` may differ from reality. The body omits `expanded`/`collapsed` and records `platform.ax_expanded` and `expanded_state_reliable: false`. Confirm expansion through children or the screen.
- Flutter modifier drags and hovers wait up to 80 ms after the last pointer event before releasing the keys (`modifier_release_wait_ms`). It is not a receipt acknowledgment.

## Safety guards and observation

- Before and after every action, the foreground app (resolved in-process via `AXFocusedApplication` and `CGWindowListCopyWindowInfo`, falling back to `lsappinfo` only on disagreement or missing AX focus), keyboard focus, target window Z-order, cursor and global input count are measured (`detail.guard`). If the target takes the foreground or focus, the result is `focus_disturbed`; if a background target window rises above the owner's foreground window, `window_raised`; if global input leaks, `global_input_leaked`; if the cursor moves more than 1 pt, `pointer_disturbed`. All post-action guard failures record `action_dispatched: true`, `phase: "post_action_guard"`, `retry: "observe_only"`, and field-redacted `detail` — never resend the action. If `input_watch` is only `mouse`, the global input count for key input is `null` (it is not written as 0).
- Post-action focus/Z-order settle wait (`focus_settle_ms`) is adaptive across 3 default tiers: **50 ms** for pure `semantic` AX actions, **75 ms** for steady background Flutter actions (`clickCount = 0`, already active), and **150 ms** for initial Flutter activation and all other targeted-input actions. You can override it with `focus_settle_ms` (`0..=1000`) in `$QRACER_HOME/config.toml` only (`[adapters.<name>]`, not a CLI flag); lowering it too aggressively risks missing delayed focus or Z-order disturbances.
- An empty snapshot or a collapsed Flutter tree is read once more after toggling the accessibility attributes off and on. If it is still collapsed, the result is `tree_collapsed`; a 40–50% drop is `tree_shrunk` (warning table in `--reference errors`).
- A fully covered Flutter window may give stale frames and accessibility values (`observation_stale`). When observation stays uncertain (`observation_uncertain`, `retry: observe_only`), `wait` returns an `adapter_failed` error (`condition_status: "unverified"`, `met: null`), `act --expect` returns a normal JSON envelope with `data.expect.error` (`condition_status: "unverified"`, `met: null`, `verdict: "unknown"`, exit 1), and `act --require-effect` records the error (`reason`, `retry`, `settle`, `generation` — without `condition_status`/`met`) on the internal `effect` evidence step rather than directly in the `act` reply; in all paths, never resend the input, stop repeating identical `wait` calls, ask the user to expose/uncover the window, and if still unresolved report `unverified (observation_uncertain)` honestly. A minimized window yields `window_minimized`. A window-scoped session looks only at that window; a whole-app session without a window selector fails if any window is minimized. Actions already sent are not resent.
- A window-scoped (`window=`) session pins the window by its initial `CGWindowID` and also sees only that window's sheets, menus and popovers.

## Screenshots

- Observation is accessibility-first and pixels are never captured automatically. `shot` first uses app-owned CDP/VM pixels verified by PID (`capture_endpoint`, `capture_endpoint_file`, or `--vm-service-out-file`/`--write-service-info` from the process arguments) to capture without the OS recording indicator; if there are none, the result is `pixels_unavailable`. Only an explicit `shot --allow-system-capture` performs OS capture through a session-owned stream, and the menu bar recording indicator appears (`screen_recording_indicator`). Internal errors and timeouts never fall back to OS capture.
- While OS capture is on, macOS attaches a small sharing status window to the target app, which disappears when the stream is cleaned up.

## Virtual cursor

- The virtual pointer and click ripple are on by default. They stay over the target window from preparation to cleanup and move to the target before actions such as clicks and value changes using distance-scaled travel (**90–280 ms** by default; no movement between the two presses of a double-click). Key input stays in place.
- Travel duration can be capped via `cursor_travel_ms` (`0..=1000`, set in `$QRACER_HOME/config.toml` only, not a CLI flag); setting `cursor_travel_ms = 0` skips the travel wait while still sending the final `mouseMoved` event.
- It follows the window and hides when the app hides, the window is minimized or another window covers it. If the pointer process exits, it is not restarted for that session.
- `shot` captures without the pointer. To include it in recordings, set `cursor_overlay_in_recordings = true` (this does not guarantee it is excluded from other recording programs).

```toml
# $QRACER_HOME/config.toml
schema_version = 1

[adapters.mac]
kind = "macos"
hidden = false                # true launches hidden (no capture possible)
timeout_ms = 15000
# input = "human"             # default. "semantic" uses accessibility semantic actions
# ax_timeout_ms = 2000; max_nodes = 5000; max_depth = 64; quit_timeout_ms = 5000
# cursor_overlay = true
# cursor_overlay_in_recordings = false
# annotate_shots = true       # writes a separate image with the target marked
# cursor_travel_ms = 0        # optional travel cap (0..=1000 ms; 0 skips delay, keeps final mouseMoved)
# focus_settle_ms = 75        # optional post-action guard settle override (0..=1000 ms; default adaptive 50/75/150 ms)
```
