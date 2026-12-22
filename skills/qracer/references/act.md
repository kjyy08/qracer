# Actions (`act`), conditions and delivery in detail

## Input path (`--input`)

- `act --input human|semantic`. `human` sends the events that a person's mouse and keyboard would produce (pointer move to the element, press, release, keys) only to the target app or tab. `semantic` is an accessibility or DOM semantic action. The default is `human` on macOS and web, and `semantic` on Windows. Change it with the config `[adapters.<name>] input = "semantic"` or the scene setting `input = "semantic"`.
- The result and the evidence (`steps.jsonl`) record the path actually taken in `input_path`; if a semantic action was substituted, `fallback_reason` is recorded and a `semantic_fallback` warning is attached. Report according to `input_path`. Never report a step that was substituted with a semantic action as human input.
- With `--no-fallback`, nothing is substituted and the action fails with `adapter_failed` (`reason: human_path_unavailable`, `details.cause`). Actions that have no human path at all (such as macOS `show-menu`) also fail.
- If another element of the same app (a panel, another window, an overlay) covers the human input point, nothing is sent and the result is `adapter_failed` (`reason: covered`, `details.covered_by`). It means a human could not press that button, so report it as a candidate defect. A semantic action presses covered buttons too. Another app's window on top is not a failure, because qracer does not raise windows (it is recorded only in `detail.hit_test.other_app_on_top`, and the events go to the target window).
- Human input is also subject to the safety guards (`focus_disturbed`, `window_raised`, `pointer_disturbed`, `global_input_leaked`). The user's real cursor does not move.

## Screen coordinates

Where there is no ref (buttons drawn only as images, canvases), point with screenshot pixels.

```sh
qracer shot --session <ID>                                          # id: s3, 1600x1200 pixels, scale 2
qracer act --session <ID> --at s3:812,440 --op click
qracer act --session <ID> --at s3:100,300 --to s3:500,300 --op drag
qracer act --session <ID> --at s3:800,600 --op scroll --delta 0,240 # or --pages 1 (positive dy = down)
```

- Coordinates are pixels of the **most recent** screenshot. An older screenshot yields `stale_ref` (`shot_stale`), and a window that moved since yields `stale_ref` (`window_moved`); no input is sent. `shot` again.
- The daemon converts pixels to window coordinates (`scale`, window frame). The `bounds` of snapshot nodes are point coordinates relative to the window's top-left corner. Pixels are `bounds × scale`.
- Coordinate actions: `click`, `double-click`, `right-click`, `hover`, `drag`, `scroll`. Only actions with `point: true` in the capability table are accepted. For a single macOS Flutter window, coordinates are used only when the full interior capture has been matched against the content area and `scale`, `window` and `region` are present (`region.y` includes the title bar height). Coordinates are never guessed for partial widget images or multiple windows.

## Double-click

- After a `double-click`, never judge success from `effect=changed` alone. Only the selection highlight may have changed, so confirm the screen that opens or the app's processing result with `--expect`.
- A macOS double-click is two press/release pairs (click counts 1 and 2 for the foreground app, AppKit, Chromium and Electron; `clickCount = 0` for background Flutter, without Z-order raise or a priming press). Each press lasts 30 ms and the released state in between lasts 80 ms, staying within half of the OS double-click limit. The first press is sent once more only when a priming press is required, as for foreground non-key Flutter and Electron; for background AppKit and Chromium, the key-window active state is reset within the 80 ms gap (internal `appKitDefined` events are not mixed in, and `detail.events` contains only the approach `mouseMoved` of default human input plus 4 button events — 5 or more in total, or just the 4 button events when there is no approach move). Because the target window is not brought forward, controls that react only in the key window may not respond. If the element exposes an accessibility action such as open or press, use that semantic action.

## Several inputs at once (`--actions`)

Send consecutive inputs that must not have observations in between with a single `act --actions` (from a file: `--actions-file PATH`).

```sh
qracer act --session <ID> --request-id tap5 --expect 'name=Count 5' --actions '[
  {"op":"click","ref":"@3:e2"},{"op":"wait","ms":250},
  {"op":"click","ref":"@3:e2"},{"op":"wait","ms":250},
  {"op":"click","at":"s2:120,40","input":"semantic"},
  {"op":"type-text","ref":"@3:e4","value":"Hello"},
  {"op":"key","ref":"@3:e4","value":"enter"}
]'
```

- Entry `op`: `click`, `press`, `double-click`, `right-click`, `hover`, `scroll` (`"scroll":{"delta":{"dx":0,"dy":240}}` or `{"pages":1}`), `key`, `type-text`, `wait` (`ms` only). The target is exactly one of `ref` or `at`. `input` can be changed per entry. Combining with single-action options (`--ref`, `--at`, `--op`, `--value`, `--to`, `--delta`, `--pages`) yields `invalid_args` (`actions_with_single_action_flags`); combining `--actions` with `--actions-file` yields `two_action_lists`.
- Limits: 32 entries, each `wait` 50–5000 ms, 30000 ms in total, and batches containing only `wait` are rejected. Violations send nothing and yield `invalid_args` (`action_dispatched: false`). Whole-batch errors (`batch_empty`, `batch_too_long`, `batch_without_input`, `batch_waits_too_long`) carry only `count`; entry errors (`wait_out_of_range`, `value_missing`, `batch_op_unsupported`, `entry_malformed`, etc.) carry that entry's `index`. All refs, coordinates, focus policies and input paths are checked against the same generation before sending, and a ref not in that generation is `stale_ref` (`element_not_in_snapshot`).
- The fingerprint is taken once at the start, and the effect check (`effect_window_ms`, `--expect`) once at the end. There is no waiting between entries other than the requested `wait`s (the roughly 60 ms of each click and the pointer travel time are added). The response `steps[]` has per-entry `status` (`dispatched`, `waited`), `started_ms`/`ended_ms`, `input_path` and `fallback_reason`; `dispatched_count`/`count` shows how many were sent. In the evidence it is recorded as a single `act` step.
- **When to batch vs split:** Group static form fills and repetitive inputs into one `act --actions` batch and attach `--expect` at the end of the batch to verify the final state in a single observation. At dynamic re-render boundaries (search, filter, tab switch, modal open/close, route change), **split the batch**, take a fresh full `snapshot`, and continue with the new generation's refs.
- If it stops midway, the error carries `count`, `dispatched_count`, `failed_index` and `steps` (with `action_dispatched: true` and `retry: observe_only` once at least one entry was sent). **Guard/intervention priority:** if a post-action safety guard fails after partial or full dispatch, the top-level `phase` is `post_action_guard` (preserving `failed_index`); on any guard or `user_intervention` failure, stop immediately, observe, and report — never send the remaining entries. On an ordinary `partial_action` stop, do not resend the whole batch; take a **full `snapshot`** (never `snapshot --diff`) to verify actual state and send only entries confirmed not yet dispatched or applied. If `failed_index` equals `count`, everything was sent and it stopped at the final check (human input, focus or input watch).
- During a protected interval, or if any target is sensitive, the `value` of every entry is masked in evidence, errors and recordings, leaving only shapes such as `op`, `ref` and `ms`.
- Only macOS and web support it. Windows, VM and external adapters are `unsupported` (`batch_unsupported`), so send single `act`s in sequence.

## Text range selection and replacement

To change only part of a long text or a rich-text editor, use `select-text` and `replace-text` instead of `type-text`. The clipboard is not used.

```sh
qracer act --session <ID> --ref @3:e4 --op select-text --value '{"text":"old","prefix":"value=","suffix":";"}'
qracer act --session <ID> --ref @3:e4 --op replace-text --value '{"text":"old","prefix":"value=","suffix":";","with":"new value\nsecond line"}'
```

- `--value` is a JSON object containing only strings: `text` (if empty, the caret between prefix and suffix), `prefix`, `suffix`, and `with` for `replace-text` only (if empty, the text is deleted). Unknown keys or a missing `with` yield `invalid_args`.
- `prefix+text+suffix` must occur exactly once in the field. If it is absent the result is `no_match`; if it occurs several times, `ambiguous_match` (`details.matches`). Do not guess; add more context and request again.
- Rejections before input (`action_dispatched: false`): `secure_field`, `selection_unsupported`, `newline_in_single_line`, `tab_moves_focus`, `not_focused`, `splits_character`, `text_changed` (web), `selection_not_applied`, and `ax_selection_not_app_state` for macOS Flutter.
- After replacement, the result is `verified` (`value_read_back`) only if the whole field text equals the expected value (waiting up to 10 seconds). Otherwise it is `text_not_verified` (`action_dispatched: true`, `retry: observe_only`) and must not be resent.
- Selection is always a semantic action. `replace-text` with `--input human` types only the characters as keys and is recorded as `input_path: semantic`, `fallback_reason: selection_by_accessibility` (web: `selection_by_dom`).
- Results and errors never contain the field text or the requested text. The requested `--value` may remain in the evidence, so never put real secrets in it.
- Supported: macOS (except Flutter), web (`input` of type text, search, url and tel, `textarea`, `contenteditable`). Windows is `unsupported`.

## Condition checks

```sh
qracer act --session <ID> --ref @3:e2 --op press --expect role=textbox --expect "name=Title" --expect state=exists
qracer wait --session <ID> --expect "name=Done" --within 3000
```

- `state`: `exists` (default), `absent`, `enabled`, `disabled`, `focused`, `checked`, `selected`, `expanded`. `name~=partial` is a substring match, `count=N` means exactly N (cannot be combined with `state=absent`).
- `--within MS`: observes again at 100, 200 and 400 ms intervals and stops the moment the condition matches. It is a re-observation window, not a deadline for the whole command. Even with 0, it observes once. Read `settle.observation_ms` and `overrun_ms` along with it. An overrun only describes timing; it never turns a confirmed condition into a failure or resends input.
- `--expect` & `value_read_back`: without `--expect`, whether an op yields `verified` via `value_read_back` depends on the adapter and op (`set-value`, `type-text --input semantic`, `select-text`, and `replace-text` can return `value_read_back` where supported by the adapter — for example, web `select-text`/`replace-text` return `value_read_back` whereas plain `type-text` has no adapter verification, and macOS `select-text` returns `value_read_back` when selection read-back is `matched`). Otherwise, omitting `--expect` yields `verdict: unknown` (or `unchanged` under `--require-effect`).
- `--require-effect`: without `--expect`, re-observes the tree unless the adapter already returned `verified` via `value_read_back` (in which case effect re-observation is skipped). If the tree changed, `verdict: unknown`, `effect: changed` (exit 0); if it did not change, `verdict: unchanged` (exit 1). Effect change alone never produces `verified`; evidence of success requires `--expect` (or adapter `value_read_back`).
- `snapshot --diff` shows only the changed parts (use strictly for small incremental changes on a healthy screen); `snapshot --scope all` includes the menu bar. Immediately after `stale_ref`, `element_gone`, `document_replaced`, or `partial_action`, **do not use `snapshot --diff`** — recover with a full `snapshot`.
- Samples with an empty tree, a truncated tree, a stale observation or a collapsed state do not end the wait even if `absent` matches, and neither does a condition on the value of a text field whose value could not be confirmed or that the tree lacks altogether (`text_values_unverified`). When observation stays uncertain (`reason: observation_uncertain`, `retry: observe_only`), the error shape depends on the path: `wait` returns an `adapter_failed` error (`details.reason: "observation_uncertain"`, `condition_status: "unverified"`, `met: null`, `retry: "observe_only"`); `act --expect` returns a normal JSON envelope with `data.expect.error` (`reason: "observation_uncertain"`, `condition_status: "unverified"`, `met: null`), `verdict: "unknown"`, and exit 1; `act --require-effect` records the error (`reason`, `retry`, `settle`, `generation` — without `condition_status`/`met`) on the internal `effect` evidence step and does not expose it directly in the `act` reply. In all paths, never resend the input, stop repeating identical `wait` loops and report `unverified (observation_uncertain)` honestly. Do not ask the requester to uncover the window as a routine step: covered Flutter windows are made to draw in place (`--reference macos`).
- The condition response `diagnostics` shows the candidate count, roles, uniqueness and the number of candidates satisfying the state, and distinguishes `selector_missing`, `state_mismatch`, `count_mismatch` and `still_present`. Candidate names and values are not copied. `observed_at` is the time the tree was read, not the time the app received anything.
- If the root has `platform.accessibility_tree: false`, the observation is screen-only. The absence of invisible elements or exact counts cannot be verified from the tree (unverified).

## Effect (`effect`) details

- Even without `--expect`, every action compares before and after fingerprints (window tree hash and node count, target element state, keyboard focus, window count) to fill `effect`. Fingerprints do not increment the generation. Position and size are not included. Currently only the macOS adapter compares fingerprints; web, Windows and external adapters report `effect: unknown` without `--expect` or `--require-effect`.
- When a change is first confirmed, `detail.effect_timing` records `dispatch_requested_at`, `first_confirmation_at`, `latency_upper_bound_ms` and `basis`. It is only an upper bound up to the first observation, not the time the screen updated.
- The response `verification` equals that `act` record in the evidence `steps.jsonl`, and the response `seq` is that record's number.

## Delivery and late effects

```sh
qracer act --session <ID> --request-id send-once --ref @1:e2 --op press --expect name=Done
qracer wait --session <ID> --after <seq of the act> --expect name=Done --within 2000
```

- `detail.delivery` records the request, the dispatch call, the adapter return, the condition observation and the completion time separately. `status: adapter_returned` means the adapter returned; it is not the time the app received the input or finished its work.
- Resending the same `--request-id` in the same session is blocked with `duplicate_request`. If it is certain that the failure happened before dispatch, the arguments and refs can be fixed under the same ID. If the same request might be submitted again, give it a fixed ID from the start.
- `action_dispatched: true` means the input already reached the app. `null` means delivery is unknown. With `retry: observe_only`, do not resend. If the error is `timeout` with `details.phase: post_action_observation`, the re-observation after the action was cut off and there is no success verdict.
- `wait --after` only re-checks the same condition of the existing action and records `reobservation.action_sent: false`. Even if it is confirmed late, the original failure record remains.
- Explicit errors (no session, invalid request ID, parse errors, definite rejection before input) are `action_dispatched: false` and `correct_request_before_dispatch`. Only an actual broken response, an unparseable response or a timeout is `request_response_unknown`.

## When a human uses the target app (macOS)

- When a human clicks, scrolls or types in the target app, the session pauses, and subsequent `act`s fail with `adapter_failed` (`user_intervention_paused`, `user_intervention`). Operating other apps does not pause it.
- `action_dispatched: false` means nothing was sent. `true` (`phase: partial_action`, `after_action`) means some or all of it was sent, and whatever was sent was completed through release. Either way, do not resend the same input.
- Wait for the human to finish, then continue with `snapshot` → check the state → `qracer resume --session <ID>`. Calling `resume` before the snapshot, or the human typing again after it, yields `stale_ref` (`resume_needs_snapshot`). A snapshot of a covered window is grounds for resuming only when a frame drawn since was proven (Flutter, `drawn_frame`), so if a `resume` rejection has `details.latest_snapshot.basis: "window_covered"`, do not repeat `snapshot`: attach again with the app's `capture_endpoint` if it was missing, otherwise report `unverified`. Do not ask the user to uncover the window. Screenshot coordinates from before the pause or resume are `shot_stale`.
- The watch scope is `detail.input_watch` in the `resume` response. Key watching happens only with the Input Monitoring permission, so with `"mouse"`, typing alone does not pause the session. With `null`, automatic pausing does not work; in that case re-check results with a snapshot.
- Copy `details.intervention` (`kind`, `basis`) and the delivery state into the report as is.
