# Sensitive data protection in detail

The core usage is in the "Sensitive data protection" section of SKILL.md. This file describes what is masked and how.

## Records during a protected interval

- Steps during protection keep only allowlisted fields in the evidence: session, request ID, ref, op, input path, scene markers, verdicts (`verdict`, `effect`, `met`) and delivery state. `value`, `expect` and its selector strings, `--at`/`--to` coordinates, the rest of the adapter detail, diagnostics and error messages are replaced with `"[redacted]"` or dropped.
- Snapshot files drop names, values and platform data, keeping only roles, states, positions and refs (`privacy.text_withheld: true`). `missing` reasons are masked too.
- Success responses are unchanged, so the screen can still be read. For actions that fail or are rejected after the request ID was accepted, the error message is masked in the response as well (allowlisted details such as `reason` and `index` remain). Request ID format errors and `duplicate_request` are rejected before that, so their messages remain, but they never contain the original input.
- The allowlist keeps only facts without text: tab labels, the opener side and `closed`; human input pauses (`kind`, `basis`, `seq`, `events`, `unix_ms`, `input_watch` of `intervention`, plus `resumed`, `paused`, `observed_generation`); `selection`, `text_delivery`, `read_back`, `verified`, `value_unchanged`, `timing_ms`, `ax_error` and `matches` of `select-text`/`replace-text`; `hover_observation`; and the shape of batched input. Tab `url` and `title`, `range_utf16`, coordinates and windows of human input, and the `failure` wrapped by intervention errors are not kept. `dispatch` events in the recording timeline mask `scene` under the same rules.
- Steps to which the rules were applied get `privacy: {reasons, withheld}`. `reasons` is `explicit`, `private_window`, `sensitive_target` or `target_unverified`; `withheld` contains only the names of masked fields.

## Sensitive fields

- Password fields are always masked, even without protection. macOS `AXSecureTextField`, web `type=password`, and inputs with `autocomplete` `current-password`, `new-password`, `one-time-code`, `cc-number`, `cc-csc` or `cc-exp` get `protected` in the node `states`. Input fields whose value consists only of mask characters (`•••`), or whose name means password, PIN, verification code, card number and the like (English and Korean labels are recognized), are also treated as sensitive. The `value` of such nodes is `"[redacted]"` in responses, diffs and snapshot files alike (empty values too; length is not kept), and `redacted` is added to the states. The name (label) is kept.
- A `--value` sent to a sensitive field, or to a target that failed before it could be verified or cannot be verified (stale ref, screen coordinates), is not stored. No string containing that value remains anywhere in that step or in the following `expect`/`effect` records. Even allowlisted fields keep only numbers, booleans and codes (identifiers, timestamps, paths); other strings are `"[redacted]"`. The same applies to values of one or two characters. Hashes, lengths and leading or trailing fragments are not kept either.

## Private windows

If a macOS window title or toolbar shows private browsing (Private Browsing, Incognito, InPrivate, or the localized equivalents), the session is protected automatically with a `private_window` warning. Release it with `protect end` only when the user has judged that the window shows nothing sensitive; after that, the same session is not protected again. The web adapter cannot detect incognito windows, so `protect start` yourself when needed.

## Protection boundaries and verdicts

- An action sent during protection keeps the protection reason from the time it was sent, even if its result is recorded after protection ends. `protect end`/`start` first records any unfinished actions. A `wait --after` after protection ends also inherits the original action's reasons.
- Verdicts are unchanged. Conditions are checked against the original tree in daemon memory, and a masked `expect` is compared against the expected value in memory by `wait --after` in the same session. `map run` verdicts treat the masked expected value bound by the scene step definition hash (`request.scene.def`) as that step's expected value. Elements are never promoted from snapshots taken during protection.
- PNGs and video frames that were already saved are not masked. Diagnostics collected before protection are attached to and masked with the `protect start` step, and those collected during protection with the `protect end` step.
- Recording frame rules (black frames during protection, no reuse of earlier frames after a protection boundary) are in `qracer skills get qracer --reference recording`.
