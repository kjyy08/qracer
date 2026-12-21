# Development and testing

This page keeps the detailed behavior notes, platform specifics and test
instructions that used to live in the top-level README. Start with the
[README](../README.md) for an overview; the protocol, feature map and
adapter details are in [protocol.md](protocol.md),
[feature-map.md](feature-map.md) and [adapter-contract.md](adapter-contract.md).

## Contents

- [Overview](#overview)
- [First run in detail](#first-run-in-detail)
- [CLI behavior reference](#cli-behavior-reference)
- [macOS background operation](#macos-background-operation)
- [Build and tests](#build-and-tests)
- [Session recordings](#session-recordings)
- [Sensitive data](#sensitive-data)


## Overview

qracer is a verification CLI for AI agents. It drives a target application
through an adapter (an external executable, web pages over CDP, macOS apps
over the Accessibility API, Windows programs over UI Automation), returns
observations with generation-bound element references, and writes an
evidence bundle (step log, snapshots, screenshots, SHA-256 manifest)
for every session. Features of the target are described in a feature map:
Markdown files with TOML front matter plus explicit TOML scene files.

The [VM guest adapter](vm.md) sends virtual HID input through an explicitly selected local QEMU VM's QMP socket. It supports guest hover, cross-app drag, window activation through clicks or shortcuts, and Windows/macOS guest keyboard input without host pointer APIs. Guest application effects still require real VM verification.

## First run in detail

```sh
qracer --version                      # e.g. qracer 0.3.0 (ebb01ee 2026-12-17)
qracer skills get qracer              # the agent guide embedded in the binary
qracer map init --repo . --surface web # preview a new map, including an empty repository
qracer map validate --root qracer     # exit 0 valid, 2 with errors
qracer daemon status                  # the daemon starts with the first session command
```

Apply an init preview by repeating its command with `--apply PLAN_ID`.
Use `map update --repo NAME=DIR --git-diff BASE..HEAD` to preview code moves
and verification invalidation. Maps outside the repository use `--root DIR`.
The [feature map guide](feature-map.md) covers first scenes, selection,
manual edits, recovery and isolated test environment targets.

A session needs an adapter. `web`, `macos` (on macOS) and `windows` (on
Windows) are built in; an external adapter is registered in the user
config, `$QRACER_HOME/config.toml` (default home: macOS
`~/Library/Application Support/qracer`, Windows `%LOCALAPPDATA%\qracer`,
Linux `$XDG_STATE_HOME/qracer`). The file and the home must belong to you
and not be writable by others:

```toml
schema_version = 1

[adapters.ext]
kind = "external"
program = "/absolute/path/to/adapter"
args = []
```

```sh
qracer prepare --adapter ext --target demo   # prints the session id and evidence folder
qracer snapshot --session <id>
qracer act --session <id> --ref @1:e2 --op press
qracer cleanup --session <id>                # writes summary.json and manifest.json
qracer daemon stop
```

## CLI behavior reference

```sh
qracer map validate                                   # check ./qracer (feature map)
qracer prepare --adapter <name> --target <spec>       # open a session; prints its id
qracer snapshot --session <id>                        # refs like @1:e2
qracer act --session <id> --ref @1:e2 --op press --expect role=textbox
qracer snapshot --session <id>
qracer shot --session <id> --out shot.png
qracer cleanup --session <id>                         # finalizes the evidence bundle
qracer skills get qracer > ~/.agents/skills/qracer/SKILL.md
qracer skills get qracer --reference recording > ~/.agents/skills/qracer/references/recording.md
```

Add `--json` for machine-readable output. Exit codes: 0 success, 1 execution
failure, 2 usage or validation error, 3 daemon unavailable.

The first `prepare` evidence record identifies the serving build in top-level
`producer.version`; older bundles omit it. Use that field rather than installation
time when reporting a bundle's version. Sessions opened with a feature map also
record `request.feature_map` with its canonical `root` and `sha256` at prepare time.
The CLI computes this value and the daemon records it without verification;
later map edits do not update it.

If an action's recorded error is `timeout` with `details.action_dispatched: true`,
the action already reached the app. `details.phase: post_action_observation`
means daemon shutdown interrupted the subsequent observation, without a successful
verification. Reobserve with `wait --after <act seq> --expect ...`; do not resend
actions such as send or delete. `action_dispatched: null` means delivery is unknown,
including a lost daemon response.

`act --request-id <stable-id>` rejects another submission of the same ID in that
open session, even after an interrupted response. The CLI generates an ID when
one is omitted; keep an explicit ID when the caller may submit the same request
again. This protects a request identity, not semantically equivalent commands
with different IDs. A failure known to precede dispatch can be corrected with the
same ID. Delivery, adapter completion, condition observation and response completion
times are separate in `detail.delivery`; none is a measured receiver-side event time.
Explicit daemon refusals retain their error and definite pre-dispatch metadata;
only response transport failures are classified as unknown delivery. Uncertain
observations cannot end `wait`, even when an absent condition matches; the timeout
reports an unverified condition instead. If the original step could not be written,
`wait --after` can use the live session's expectation and reports that source without
repairing the evidence or permitting a second submission.
`--within` is a reobservation window, not a command deadline. Even zero performs
one observation; an in-flight adapter read and its recovery can outlast that
window. Read `settle.limit_scope`, `observation_ms`, `overrun_ms` and `elapsed_ms`
to distinguish the requested window from actual observation time.

`prepare` returns a `preflight` report separating declared support, target identity,
observation and unverified application state. Optional checks read only explicitly
named local resources:

```sh
qracer prepare --adapter web --target http://127.0.0.1:4100 \
  --check-connect 127.0.0.1:4100 --check-file /absolute/test-data.json \
  --check-observation --check-expect role=button
```

Only one literal loopback address is accepted; TCP acceptance does not prove HTTP,
WebSocket, authentication, CORS or database readiness. Files are checked for existence
and readability, without validating contents. `--check-target` compares the returned
identity exactly. Unknown or failed requested checks exit 1 and leave the session
available for inspection and cleanup. No check captures pixels implicitly.

Scene actions reobserve unmet expectations once even without a fallback. After
dispatch, only an explicitly repeat-safe `idempotent = true` step may use its
existing fallback under the usual no-change and unique-target conditions. Omitted
or false declarations never resend, including with the legacy `--allow-fallback`.
Review existing maps: keep send/save/payment steps false, and declare true only
after establishing that repeating the operation is safe. Input-path selection
before dispatch is unchanged.

The agent-facing guide is [skills/qracer/SKILL.md](../skills/qracer/SKILL.md),
embedded in the binary with its reference documents in
[skills/qracer/references](../skills/qracer/references) (`qracer skills get qracer
--reference NAME` prints one). This repository is the source for installed skill
copies; generic agent evaluation prompts live in `skills/qracer/evals`. Reference:

- [docs/protocol.md](protocol.md): daemon, socket, wire format, error codes
- [docs/feature-map.md](feature-map.md): feature and scene files, validation codes
- [docs/adapter-contract.md](adapter-contract.md): adapter trait, capabilities, focus policy, external adapters, evidence bundle

## macOS background operation

Element actions default to human input: the drawn pointer moves to the
element with `mouseMoved` events on each frame, then presses and releases,
all posted to the target window only; the owner's cursor never moves. An
element covered by another element of the same app fails with `covered`;
another app's window on top is only recorded. `--input semantic` (or `input =
"semantic"` in the adapter config or a scene) uses accessibility actions
instead; see [docs/adapter-contract.md](adapter-contract.md#input-path).
The adapter keeps target windows in place and never raises them. Removed
window-relocation command options are rejected with exit 2. Minimized
windows are refused with `window_minimized` without restoring them.
The virtual pointer and separate annotated target images are enabled by
default. Non-empty text input must be confirmed by reading a changed field
value or fails with `text_not_verified`; delivery may already have occurred.
Action detail records the first observed effect separately from completion.
Observation uses Accessibility metadata and app-owned pixels by default;
only `shot --allow-system-capture` permits OS capture and its menu-bar
recording indicator. The first permitted OS shot lazily starts one window stream;
subsequent permitted shots reuse it until cleanup or stream failure. The
indicator can remain on throughout that interval. Internal capture failures
never trigger OS fallback.
For a single Flutter window, a full-view internal image can carry native
window geometry after the adapter checks the content frame before and
after capture. Its `scale`, `region` and `window` enable `--at` clicks and
hover, including the title-bar offset. Subtree captures and ambiguous
windows keep renderer coordinates and cannot be used for native points.
Flutter's content `AXExpanded` can disagree with its displayed state.
Snapshots preserve that raw value as `platform.ax_expanded`, mark it
unreliable and omit `expanded`/`collapsed` within the Flutter content area.
Native window controls and menu-bar states are preserved.

Key chords accept explicit sides, such as `ShiftRight+Down` and
`CtrlLeft+a`; unspecified modifiers use the left side. Pointer actions
accept optional JSON in `--value`:

```sh
qracer act --session "$S" --at s1:400,180 --op click --value '{"modifiers":["CmdRight"]}'
qracer act --session "$S" --at s1:250,230 --to s1:550,230 --op drag --value '{"duration_ms":1200}'
```

Drag duration is 16–5000 ms (default 150 ms), with intermediate events
spaced about one pointer frame apart. Only successfully posted modifiers
are tracked for release. Release failures remain errors, and prior thread
modifier state is restored before the next operation. These are process-directed events; no global input or
foreground permission is introduced. Hover remains partial and must be
checked against the target's actual response.
Modified Flutter drags and hovers keep their modifiers for a bounded
80 ms after the final pointer event before release. This does not alter
drag movement deadlines and is not a receiver acknowledgement. Failure
cleanup still releases modifiers; an abandoned caller does not stop the
bounded AX job from finishing cleanup. Hover moves now occur while the
requested modifiers are down, without a duplicate destination event.
The event list keeps the first 223 and latest 32 events when it exceeds
its limit, with an `eventsTruncated` entry giving the omitted count.
Final button and modifier releases remain visible in that tail.
While explicit OS capture is active, macOS attaches a small sharing-status
window to the target app; it disappears when the stream is cleaned up.

## Build and tests

```sh
cargo build -j 4
cargo test -j 4
```

Tests use an in-process `fake` adapter, enabled for test builds through a
dev-dependency; a regular build does not contain it
(`--features test-adapters` adds it to the binary).

Rust 1.95 (edition 2024) is required.

The macOS live suite also accepts `QRACER_FLUTTER_TEST_PID` for an already
running, isolated Flutter app using `tests/fixtures/macos/flutter-app.dart`.
Use `tests/fixtures/macos/flutter-window.swift` as its
`macos/Runner/MainFlutterWindow.swift` in a generated macOS project. This
keeps the standard native event path without an input-intercepting probe.
Run `cargo test -j 4 -p qracer-adapter-macos --test live
flutter_field_confirms_real_unicode_input -- --nocapture` with that variable
set. The test clicks the real field, sends Unicode text, reads its value,
and requires confirmation within one second. Start a fresh app for each
run; the caller owns its launch, covering window, placement, and shutdown.

The same fixture has an `InkWell` with both `onTap` and `onDoubleTap`.
`flutter_double_click_reaches_the_double_tap_callback` checks three double
clicks against its callback counter and requires the single-tap counter to
stay at zero. Run it separately on a fresh app with the same PID variable.
The fixture logs native event timestamps and modifier flags, and Dart pointer
timestamps, positions and button states to stdout. Set
`QRACER_FLUTTER_TEST_VISIBLE=1` when launching the fixture to order its own
window above ordinary windows without activating it; otherwise it orders
its window to the back. Check the reported visibility for each run.

The fixture also exposes the received down-to-down interval; the live test
requires at least 40 ms. For an isolated real Flutter file panel with a
pass-through pointer observer, set `QRACER_FLUTTER_TEST_PID`,
`QRACER_FLUTTER_ROW_NAME`, and `QRACER_FLUTTER_POINTER_LOG`, then run
`flutter_file_row_preserves_received_double_click_interval` in the live suite.
The observer must append `QA_POINTER wall=<epoch microseconds>` and
`type=PointerDownEvent`. This checks reception and preview opening; the
sender's timing alone cannot establish either.

`double_click_executes_a_standard_button_twice` in the macOS live suite
checks two consecutive double-clicks on the standard AppKit fixture button:
its counter must reach 2 and then 4. Enable it with `QRACER_MACOS_TESTS=1`.

`flutter_left_and_right_modifiers_reach_hardware_keyboard` uses the same
Flutter fixture to check both sides of Shift, Control and Command in the
receiver, followed by an unmodified key to check release. Its popup menu,
expandable row and pointer pad also expose state and receiver logs for
CLI checks of selection, coordinates, hover and timed drag.
The receiver checks logical and physical sides separately. Set
`QRACER_FLUTTER_INPUT_LOG` to its stdout log to run
`flutter_pointer_modifiers_preserve_sides_and_record_long_drag_release`,
which also checks modified pointer input and truncation of a five-second
drag. Right Control uses the device flag `0x2000` from the macOS SDK's
`IOLLEvent.h`.
For identified Flutter targets only, delivery also includes the legacy
`0x200` right-Control alias read by Flutter's key decoder, while retaining
the SDK bit. AppKit delivery remains SDK-only. Metadata declares the
encoding and records the actual posted flags.
When a menu ref is refused as covered, no point retry occurs. The caller
can take a new internal shot, confirm the same window, region and covering
state, then explicitly request a visible point.

When adding native event diagnostics, read `NSEvent.subtype` only for
AppKit-defined, system-defined, application-defined, or mouse events.
Reading it on a key-down or key-up event raises
`NSInternalInconsistencyException` inside a local event monitor and prevents
that event from reaching Flutter. A key observed at a process event tap
therefore does not prove that Flutter received it. Keep diagnostics out of
the fixture when checking real Unicode delivery.

## Session recordings

`qracer record start|mark|status|stop --session ID` records a prepared macOS window
(explicit `--allow-system-capture`) or web tab as silent real-time H.264 MP4.
Cleanup finalizes the video with PNG evidence and a timed event index.
`record export --bundle DIR --out NEW_DIR` creates a local review player;
`record recover` preserves an interrupted recording as a separate partial file.
VM, Windows, external adapters, connected-browser clocks without verification and
macOS app-internal recording are unsupported.
See the [recording reference](../skills/qracer/references/recording.md) for encoder
requirements, protection marks, limits and gap states: a collection gap repeats
the last source frame (`fill: held`), while protection and gaps a repeated frame
would misrepresent stay black.

`QRACER_RECORDING_TESTS=1` enables the encoder regression tests (they need
`ffmpeg` and `ffprobe`, and share one recording slot, so run them with
`--test-threads 1`); `QRACER_BROWSER_TESTS=1` and `QRACER_MACOS_TESTS=1` enable
real fixture tests, with `QRACER_RECORDING_FOREGROUND=1` additionally required
for the native foreground fixture. An optional `QRACER_RECORDING_REPORT_DIR`
retains their evidence.

## Sensitive data

Password and other secret fields, private windows and explicit
`qracer protect start|end|status --session ID` intervals are withheld from every
stored record with or without a recording; PNG capture is refused while an
interval is open. See the [embedded skill](../skills/qracer/SKILL.md#sensitive-data-protection)
and its [privacy reference](../skills/qracer/references/privacy.md).
