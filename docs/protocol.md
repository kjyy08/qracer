# CLI ↔ daemon protocol

Protocol version: **2** (`qracer_core::protocol::PROTOCOL_VERSION`).

Optional preparation and action diagnostics retain protocol 2 compatibility.
An explicit daemon error is kept as a daemon error, including legacy errors without
delivery metadata. Only transport failure, malformed/mismatched responses and response
timeout acquire `request_response_unknown`. Parameter decoding, missing/closed
sessions and invalid request IDs explicitly report `action_dispatched: false` and
`retry: correct_request_before_dispatch`. An adapter may report false only before
any input; the macOS covered hit-test precedes activation and pointer movement.
An error after earlier wheel input remains dispatched, even if a later point is covered.

`prepare.checks` accepts `observation`, up to 16 literal loopback addresses in `connections`,
up to 16 `http` checks (`{url, expect_status?}`: an `http://` URL on a loopback host, one GET
whose status must be in `expect_status`, any 2xx by default, within 2 s),
up to 16 absolute `files`, an `expect` condition and an exact `target_identity`.
The reply's `preflight` separates `declared` support, an `identified` target,
requested check results (`passed`, `failed`, `unverified`), and unverified pixels,
business connections and file contents. Connections perform a bounded 500 ms TCP
connect only and send no application bytes. No app-specific discovery is performed.
The same report is in the prepare step's `detail.preflight`, including preparation
failures. A check does not change target configuration or grant capture permission.
Preparation and snapshot diagnostics are collected once per observation and retained
for the preparation record; checking them does not drain them out of the evidence.
The condensed preflight response does not copy diagnostic payloads or candidate values.
Failed or unverified requested checks exit 1 while the JSON envelope remains `ok: true`
because the session was created; the check status is in `data.preflight.status`.
The returned session must be cleaned up. A hard adapter prepare error remains `ok: false`
with a finalized bundle and no open session.

`act.request_id` is optional on the wire; the CLI supplies a unique ID unless the
caller passes `--request-id`. IDs are scoped to an open session. Before invoking
an adapter the session reserves the ID and pending action sequence. Another use
of that ID returns `adapter_failed` with `reason: duplicate_request`, the previous
sequence, and `retry: observe_only`; no second action is sent. This reservation
survives observation errors, task cancellation and evidence write failures in the
running session. It is not a cross-session deduplication service. Failures known
to precede adapter dispatch do not consume the ID.

`detail.delivery` records `requested_at`, `dispatch_requested_at`,
`adapter_returned_at`, `condition_observed_at` and `completed_at` when known.
`adapter_returned` means the adapter returned, not that the app consumed an event
or completed the intended operation. Missing timestamps stay absent or null.
An interrupted IPC response has `action_dispatched: null`,
`phase: request_response_unknown` and `retry: observe_only`.

Conditions return `observed_at` and `diagnostics`: candidate and satisfying counts,
uniqueness, candidate roles and independent field match counts. Diagnostic fields
never copy candidate names or values. `selector_missing`, `state_mismatch`,
`count_mismatch` and `still_present` explain failed checks. Stale, collapsed, empty
or truncated observations return `met: null` and `observation_uncertain`, without
a successful condition record. A matched predicate in an uncertain tree is not
verification. These are tree-read timestamps, not renderer frame or receiver times.
Uncertain samples cannot end an expectation wait, including an `absent` predicate
that happens to match. Sampling continues through the requested observation window;
only the current sample determines whether the predicate is confirmed. If the final
sample is still uncertain the error includes `condition_status: unverified`,
`met: null`, `generation` and `settle`. Uncertain effect observations likewise
cannot establish changed or unchanged. Older uncertain diagnostics remain in the
evidence even when a later reliable sample meets the condition.
An explicit `root.platform.accessibility_tree: false` means the returned metadata
cannot establish application absence or exact counts. Such conditions remain
unverified in preparation, expectations, waits and scene promotion. Positive
facts present in the returned metadata, target identity and non-tree checks are
preserved; adapters without this explicit marker keep their existing behavior.

`wait.after` associates a read-only check with an earlier act sequence in the same
session. Its expectation must equal the original expectation when one was supplied.
The reply's `reobservation` and evidence detail name the earlier sequence and
`action_sent: false`. Late success preserves the original act verdict and failed
condition history. Scene output keeps `passed`, `target_unique` and `promotable`
separate. An error after dispatch may be reobserved but is never automatically
resubmitted or promoted merely because a later condition holds.
When a dispatch future was cancelled before its adapter response, the interrupted
act has `action_dispatched: null`, not true. A later read records that interruption
before continuing; a response already returned before cancellation remains true.
If writing the original act failed, `wait.after` may use the open session's original
expectation with `reobservation.history_source: session`. This enables observation
without input, but does not repair missing evidence or make the run promotable.

## Processes

`qracer` is one binary. Ordinary commands live for one request: they connect
to the per-user daemon, send one request and exit. The daemon
(`qracer daemon serve`, hidden) owns adapter sessions.

| Item | Location |
|---|---|
| State root | `QRACER_HOME`, default macOS `~/Library/Application Support/qracer`, Linux `$XDG_STATE_HOME/qracer` (`~/.local/state/qracer`), Windows `%LOCALAPPDATA%\qracer` |
| Socket (Unix) | `$QRACER_HOME/run/qracer.sock` (0600, directory 0700). If that path exceeds 100 bytes (Unix socket addresses are limited to 104/108 bytes), `$XDG_RUNTIME_DIR/qracer/<hash>.sock`, or `<tmp>/qracer-<uid>/<hash>.sock`; `<hash>` is FNV-1a of `QRACER_HOME` |
| Named pipe (Windows) | `\\.\pipe\qracer-<user SID>-<hash>` (DACL: the user only) |
| Lock | `$QRACER_HOME/run/daemon.lock` (exclusive file lock, holds the daemon PID) |
| Launched processes | `$QRACER_HOME/run/owned.json` (processes adapters started for open sessions; see "Recovery after a crash") |
| Daemon lifecycle | `$QRACER_HOME/run/daemon-state.json` (0600 on Unix, private DACL on Windows) |
| Log | `$QRACER_HOME/logs/daemon.log` (`QRACER_LOG=debug` for more) |
| Evidence | `$QRACER_HOME/evidence/<session-id>/` unless `prepare --evidence-dir` |

All of these directories are created private to the user: mode 0700 on
Unix; on Windows owned by the user, with a protected DACL (nothing
inherited) that grants full control to the user and SYSTEM only. Existing
directories are left as they are; on Windows one that exists as a file, a
symbolic link or a junction is refused. Before sending anything,
a Unix client checks that the socket directory is a real directory owned by
the user with mode 0700, and that the peer of the socket runs as the same uid.

### Start, handshake, stop

1. A command connects. If nothing listens, it starts `qracer daemon serve`
   detached (`setsid`, stdin closed, stdout/stderr to the log) and retries
   with backoff for up to 10 s. The daemon's environment is cleared and
   holds only the command's variables that the allowlist names, values
   unchanged, plus `QRACER_HOME`: the platform's built-in names (Unix
   `PATH`, `HOME`, `USER`, `LOGNAME`, `TMPDIR`, `XDG_RUNTIME_DIR`, `LANG`,
   `LANGUAGE`, `LC_*`, `TZ`, `QRACER_*`; Linux also the `XDG_*` folders and
   the display variables; Windows its system and profile variables), the
   user config's `[daemon] inherit_env` and the `[isolation] inherit_env`
   of every trusted profile. A user config or profile that cannot be read
   adds nothing; the daemon still starts. `TMPDIR` and `XDG_RUNTIME_DIR`
   keep the socket path of a long home the same for both sides. Concurrent starts are resolved by the lock:
   a second daemon finds the lock taken and exits. On Windows the daemon is
   a detached process that inherits exactly its three stdio handles
   (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`), never the command's own stdout and
   stderr, so whoever reads the command's output through a pipe gets
   end-of-file when the command exits.
2. The first request is `hello`. The version compared is the build stamp
   `<version> (<commit> <commit date>)`, so another build of the same package
   version counts as different (a daemon from before the stamp reports the
   bare version). If the daemon version or protocol differs
   from the client's and the daemon has no open session and no sandbox, the client sends
   `shutdown`, waits for the lock to be released and starts a new daemon. If
   sessions are open, the command fails with `version_mismatch` before any
   request reaches that daemon, and its sessions keep running
   (`details.reason`: `build_mismatch` when only the build differs,
   otherwise `version_mismatch`). `daemon status` and `daemon stop` work with
   a daemon of any version.
   The client waits at most 10 s for the `hello` reply and at most 10 min
   (`QRACER_CLIENT_TIMEOUT_SECS`) for any other reply; past that the
   command fails with `timeout` (reason `daemon_not_answering`). Requests
   are bounded inside the daemon by the adapters' own timeouts, so the
   client limit only ends a wait on a daemon that stopped answering.
3. With no open session, no sandbox and no request for
   `QRACER_DAEMON_IDLE_SECS` (default 900) seconds, the daemon exits. A
   sandbox of `sandbox up` is torn down once its profile's
   `[teardown] ttl_secs` has passed and no session or prepare uses it.
4. Shutdown (`shutdown` request, idle timeout, SIGTERM/SIGINT, Ctrl-C):
   stop accepting connections → let in-flight requests finish (30 s limit)
   → clean up every session and finalize its evidence bundle → tear down
   every sandbox (app, then services in reverse start order) → remove the
   socket → release the lock.

### Daemon lifecycle diagnostics

After taking `daemon.lock`, the daemon inspects `run/daemon-state.json` and
atomically replaces it using a private sibling file, fsync and rename. Schema 1
contains `schema_version`, `pid`, `version` (the hello build stamp), `started_at`
(UTC RFC 3339), `parent_pid` (null when unavailable) and `state: "running"`.
Before releasing the lock after cleanup, it writes `state: "stopped"`, `ended_at`,
`exit_reason` and `open_sessions_at_exit` (sessions remaining after request drain,
before cleanup). The file remains for the next start and contains no environment,
tokens or session contents.

Reasons are `rpc_stop` (any shutdown RPC, including build replacement),
`idle_timeout`, `signal_sigterm`, `signal_sigint`, `signal_sighup`, and `error`
(listener startup failure). Windows console events use `signal_ctrl_c`,
`signal_ctrl_break`, `signal_ctrl_close`, or `signal_ctrl_shutdown`; forced process
termination cannot be caught. The first shutdown request wins. Signal handlers
are installed before listening. Signals produce `event="daemon_signal_received"`
with `signal`; shutdown requests produce `event="daemon_shutdown_requested"` with
`exit_reason`; completion produces `event="daemon_stopped"` with `pid`,
`exit_reason` and `open_sessions_at_exit` in the daemon log.

A previous `running` state whose PID is confirmed absent produces
`event="previous_daemon_unclean_exit"`, with `previous_pid`, `previous_started_at`,
`previous_version` and `previous_parent_pid`, before replacement. A stopped state
produces no warning. PID reuse or inability to establish absence suppresses this
warning; no process is signalled by this check. SIGKILL, crashes, OOM and power loss
cannot be distinguished by this record, nor does it identify the sender.
State reads accept only regular files of at most 64 KiB, with a bounded read.
Unix opens use `O_NONBLOCK | O_NOFOLLOW`; Windows opens reject reparse links.
Failed private writes remove their newly created temporary sibling.
Missing state is normal on upgrade. Invalid, unreadable or unsupported state is
ignored with `daemon_state_unreadable`; write failures log
`daemon_state_write_failed` without blocking service. Older schema-1 records may
omit optional fields or `schema_version`. Diagnostic logging follows `QRACER_LOG`.
An interrupted cleanup, panic or forced termination leaves `running`; this file
is diagnostic only and never grants ownership or replaces the lock.

### Recovery after a crash

When a prepare starts a process (the macOS adapter launching an app, the web
adapter launching Chrome), the daemon writes
its pid, its start time (macOS: `proc_pidinfo`, Linux: `/proc/<pid>/stat`,
Windows: `GetProcessTimes`), whether it leads a process group, and its
temporary directories to `run/owned.json`. A successful cleanup removes the
session's entries; a failed one keeps them. A sandbox records its
directory (an entry with `role: "sandbox_dir"` and pid 0), a setup step
while it runs (`role: "setup:<id>"`, removed when it finishes), each
service (`role: "service:<id>"`) and a managed app (`role: "app"`), all
with `sandbox` instead of `session`; `sandbox down` removes them.

A daemon that was killed (SIGKILL, a crash, a power cut) cleans nothing up.
The next daemon for the same home reads the file after taking the lock and
before it listens:

- pid running with the recorded start time: SIGTERM (to the group for a
  group), up to 2 s to exit, then SIGKILL. Windows: `TerminateProcess` on a
  handle whose creation time is checked again.
- pid not running but the recorded group still has members (Unix): the
  group is ended the same way; the leader's pid cannot have been reused
  while its group exists.
- pid running with another start time: the process is someone else's now
  and is **never** touched (`pid_reused_left_alone`).
- `attached` lists processes a session only attached to
  (`Adapter::attached_process`). They are never ended. While the pid still
  has the recorded start time, the adapter kind undoes what the session left
  in it (macOS: the synthetic activation of an app that is not in front),
  reported as `outcome: "attached_left_running"` with `restored`.
- Temporary directories are removed unless their process could not be
  ended, and only if they are named `qracer-*` directly in the temp
  directory, or are a sandbox directory (named by a sandbox id) directly in
  `$QRACER_HOME/sandboxes/`, and are not symlinks. Directories go only after
  every recorded process was dealt with; a sandbox with a process that
  could not be ended keeps its directory.

The file is then emptied, and `daemon status` lists what happened under
`recovered` (`outcome`: `ended`, `killed`, `already_gone`,
`pid_reused_left_alone`, `still_running` or `attached_left_running`). An unreadable file is renamed
`owned.json.unreadable` and reported there. A daemon killed between an
adapter starting a process and the daemon recording it leaves that process
unrecorded. External adapters cannot name processes for this: the daemon
drops `owned` from their prepare replies.

`qracer daemon status` and `qracer daemon stop` never start a daemon.

## Frames

One JSON object per line (`\n`). A frame may not exceed 16 MiB
(`MAX_FRAME_BYTES`); a longer frame fails with `output_limit` and the
connection is closed.

```json
{"id": 1, "method": "snapshot", "params": {"session": "01J..."}}
{"id": 1, "ok": true, "data": {"generation": 3, "root": {}}}
{"id": 1, "ok": false, "error": {"code": "stale_ref", "message": "...", "details": {}}}
```

The CLI prints the same envelope without `id` when `--json` is given.

## Methods

| Method | Params | Data |
|---|---|---|
| `hello` | `{client_version, protocol}` | `{daemon_version, protocol, pid, sessions, sandboxes}` |
| `status` | `{}` | `{running, pid, version, protocol, home, idle_timeout_secs, uptime_secs, sessions:[{session, adapter, generation, evidence_dir}], sandboxes:[sandbox], recovered:[{session?, sandbox?, role?, adapter, kind, pid, group, outcome, temp_dirs:[{path, status}]}]}` |
| `shutdown` | `{}` | `{pid, stopping}` |
| `prepare` | `{adapter:{name, kind, config}, target, feature_id?, scene_id?, evidence_dir?, wait_for_app_ms?, defaults?, feature_map?:{root, sha256}, link_session?, sandbox?, sandbox_up?}` | `{session, adapter:{name, version, protocol, capabilities, prepare_options}, target:{identity, version?}, target_profile?:{toolkit, evidence, capabilities?, traits}, evidence_dir, wait_for_app?:{attempts, waited_ms, limit_ms, window_ready}, sandbox?, warnings?}`; the CLI adds `prepare_defaults`. See [Sessions on a sandbox](#sessions-on-a-sandbox) |
| `snapshot` | `{session, max_nodes?, depth?, scope?: "content"\|"all", diff?: bool, scene?}` | `{session, generation, truncated, root, content_nodes, menubar_nodes, artifacts}`; every node has `ref`, `role`, `name?`, `value?`, `states?`, `bounds?:{x,y,w,h}`, `actions?`, `region?`, `platform?`, `children?`. With `diff`, `diff:{previous_generation, added, removed, changed}` replaces `root` |
| `act` | `{session, ref? \| at?, to?, op, value?, scroll?:{delta:{dx,dy}}\|{pages:n}, allow_foreground, input?:"human"\|"semantic", no_fallback?, expect?:{find:{role?, name?, name_contains?, value?}, state, count?}, within_ms?, require_effect?, scene?}` | `{session, seq, ref?, at?, to?, resolved?, op, input_class, input_path?, fallback_reason?, foreground_switched, focus_change_observed, detail, generation, verification:{verdict, basis, tree_changed?, value_after?, focus_changed?, global_input_events?, effect, effect_basis?, effect_window_ms?}, expect?:{met, matched, generation, settle} or {error, generation}, require_effect?, warnings?}` |
| `act_batch` | `{request_id?, session, actions:[{op, ref?, at?, value?, input?, scroll?, ms?}], allow_foreground, input?, no_fallback?, expect?, within_ms?, require_effect?}` | `{session, seq, count, dispatched_count, steps:[{index, op, status:"dispatched"\|"waited", started_ms, ended_ms, input_class?, input_path?, fallback_reason?, foreground_switched?}], input_class, foreground_switched, focus_change_observed, detail, generation, verification, expect?, require_effect?, warnings?}` |
| `wait` | `{session, expect, within_ms, scene?}` | `{session, seq, met, matched, generation, settle:{attempts, elapsed_ms, within_ms}}` |
| `shot` | `{session, ref?, allow_system_capture?:false, scene?}` | `{session, path, bytes, sha256, id, width, height, scale, window?, region?, capture?, taken_at, generation}` |
| `protect` | `{session, action:"start"\|"end"\|"status", label?}` | start: `{state:"protected", reasons, recording_protected}`; end: `{state:"unprotected", released, recording_protected}`; status: `{state, reasons, recording_protected, private_window:{seen, released}}` |
| `tab` | `{session, switch?, allow_foreground?}` | `{session, tabs:[{tab, url, title, opener?, closed?}], active, activated, generation, seq}` |
| `resume` | `{session}` | `{session, supported, resumed, paused, detail?, warnings?}`; refused `stale_ref` (`resume_needs_snapshot`) until a snapshot followed the person's latest input; `details.latest_snapshot.basis: "window_covered"` when the latest one did not count because the window was covered. Recorded as a step; sends nothing to the target |
| `cleanup` | `{session}` or `{all: true}` | `{sessions:[{session, evidence_dir, summary, already_closed, released?, restored?, error?, evidence_error?, sandbox?}]}`; `sandbox` is the `sandbox_down` entry of the sandbox the session owned |
| `sandbox_up` | `{profile, workspace, label?, vars?, clean_cache?, strict_template?, keep_on_failure?, ownership?:"explicit"\|"session"}` | sandbox: `{id, profile, adapter, label?, ownership, state:"ready"\|"degraded", workspace, run_dir, ports:{name: port}, caches:[{id, fingerprint, status:"hit"\|"prepared", mount_mode, actual_mount_mode, dir, source}], services:[{id, role, pid, status, exit_code?, log}], app?, target, isolation, sessions, created_at, expires_at?, warnings?}`; a failure is `sandbox_failed` with `details.{reason, step, log_tail?, rolled_back, kept?}` after everything started was stopped |
| `sandbox_down` | `{sandbox}` or `{all: true}`, `keep_logs?` | `{sandboxes:[{id, profile, stopped, kept?, problems?}]}` |
| `sandbox_list` | `{all?}` | `{sandboxes:[sandbox], kept?:[{id, path, modified}]}` (`kept`: directories left on disk, with `all`) |
| `sandbox_status` | `{sandbox}` | sandbox |
| `sandbox_logs` | `{sandbox, service?, tail?}` | `{sandbox, logs:[{name, path, text, truncated}]}` (also for a kept directory) |

Sandboxes, their profiles and caches are described in
[profiles.md](profiles.md).

`tab` lists the tabs and popups of the session's target (`t1` is its own
tab; labels are never reused) and, with `switch`, makes one the target of
later calls. A switch raises `generation`, so earlier refs fail with
`stale_ref` (`reason: tab_switched`), and drops the latest screenshot, so
earlier points fail with `shot_stale`. The step is recorded as `tab` with
the report in `detail`. Adapters with one target fail with `unsupported`
(`tabs_unsupported`). While the session records, a `switch` fails
`invalid_args` (`reason: tab_switch_while_recording`, `action_dispatched:
false`, `next: ["record stop", "tab --switch"]`) before the adapter is
asked, since the recording keeps capturing the tab it started on; the
refused step is recorded and listing stays allowed. Under privacy rules a
tab is named by its label only: `switch`, `tab`, `opener` and `active`
keep `t<number>` and any other text (a URL passed as `switch`, for one)
is `"[redacted]"`.

`link_session` names an open session whose adapter started a process with
native windows (the web adapter: a `--headful` browser it launched). The
daemon puts that pid into `target.pid` before preparing, refuses a target
that names its own `pid`, `bundle_id`, `app` or `launch`
(`link_target_conflict`), a web adapter kind (`link_needs_native_adapter`)
and a session without such a process (`unsupported`, e.g.
`no_owned_native_process`, `headless_has_no_windows`, `process_exited`)
before any bundle is created. The new `prepare` step keeps
`request.link_session:{session, pid, evidence_dir}`, and the linked bundle
gets a `link` step with `detail:{session, pid, evidence_dir}`. If the linked
session no longer runs the same pid after the new prepare, the new session
is cleaned up and the call fails with `link_lost`.

`scene` (`qracer map run`) is `{id, step, dry_run?, fallback_of?, qracer?, run?, def?, steps?}`:
the scene id, its 1-based step, whether the run is `--dry-run`, the `seq` of
the action a fallback stands in for, the CLI version, the id of the run, the
digest of the step definition and the number of steps in the scene. It changes nothing
in how the request is handled; the step record keeps it as `request.scene`
(and the `expect` / `effect` record that follows an `act` gets the same).

The `verification` of an `act` reply is the one recorded in the `act` step,
field for field, including `effect_window_ms` (how long the fingerprint was
compared) when the effect came from the fingerprint; `seq` is that record's
number. When the adapter itself returns `verified` (a value read back) the
tree is not observed again, so `effect_basis` may then be absent.

### Batches

`act_batch` (`qracer act --actions JSON` or `--actions-file PATH`) sends
several inputs as one action, in order. An entry is `{op, ref | at, value?,
input?, scroll?}` with `op` among `click`, `press`, `double-click`,
`right-click`, `hover` (a pointer move), `scroll`, `key` and `type-text`, or
`{op: "wait", ms}`. `input` overrides the batch's `input` for one entry.
The daemon checks the shape (at most 32 entries, at least one that is not a
wait, each wait 50–5000 ms and all of them at most 30000 ms), then the focus
policy and the input route of every entry, and resolves every `ref` and
point against the same generation and screenshot, all before anything is
sent; a ref the snapshot of that generation does not hold is `stale_ref`
(`element_not_in_snapshot`). A refusal is `invalid_args`, `focus_required`,
`stale_ref` or `unsupported` with `action_dispatched: false`; a refusal of
one entry has its `index`, one of the whole batch (`batch_empty`,
`batch_too_long`, `batch_without_input`, `batch_waits_too_long`) its
`count` and no `index`. Entry reasons: `batch_op_unknown`,
`batch_op_unsupported` (an action a batch cannot hold, such as
`set-value`, with its `op`), `entry_malformed` (quoted text of the parse
message withheld), `wait_with_target`, `wait_without_ms`,
`wait_out_of_range`, `ms_without_wait`, `two_targets`, `no_target`,
`point_target_unsupported`, `scroll_without_amount`,
`scroll_amount_without_scroll`, `value_missing`, `value_unexpected`; and
`batch_unsupported` for an adapter that declares `capabilities.batch:
unsupported`. The CLI refuses the same way before calling the daemon:
`actions_not_json`, `actions_not_array`, `actions_file_unreadable`,
`two_action_lists` (`--actions` and `--actions-file`) and
`actions_with_single_action_flags` (with `--ref`, `--at`, `--op`,
`--value`, `--to`, `--delta` or `--pages`, listed in `flags`), checked
before any other flag; a single `act` refuses `--ref` with `--at`
(`two_targets`) and `--delta` with `--pages` (`two_scroll_amounts`) the
same way. No refusal repeats text the agent gave: an unknown `op` or a ref
that is not an element ref is not quoted, and quoted parts of a parse
message (escaped quotes included) are `"[redacted]"`.

The fingerprint is taken once before the first entry and compared once
after the last (`effect_window_ms`), or the `expect` condition is waited for
once; between entries there is nothing but the requested waits. The step is
recorded once as `act` with `op: "batch"` in its dispatch record and
`detail.batch: {count, dispatched_count, steps}`; `steps[].started_ms` and
`ended_ms` count from the start of the batch. `request_id` works as for
`act`: a repeated id refuses with `duplicate_request`, and a lost response
is `request_response_unknown`, observe-only.

A batch that stops part way (an entry the adapter refused, or a person who
used the target app) fails with `count`, `dispatched_count` (entries that
reached the target), `failed_index` (equal to `count` when the stop came
from the check after the last entry: a person's input noticed then, or the
focus and input guard) and `steps` (facts only, no `detail`).
Once anything reached the target it is `action_dispatched: true`,
`phase: "partial_action"`, `retry: "observe_only"`: take a snapshot and
send only what is missing, never the whole batch again.

### Screenshot points

`act --at s<N>:x,y` names a pixel of screenshot `s<N>` (the `id` that `shot`
returned; `shots/000N.png` in the evidence bundle, its metadata in
`shots/000N.json`). The daemon alone turns it into a window point:
`window.x = region.x + x / scale`, `window.y = region.y + y / scale`
(`region` is the cropped part of the window, or the whole window). Before any
input it refuses with `stale_ref`:

- `shot_stale`: the point names a screenshot other than the latest one of the
  session, or there is no screenshot yet;
- `window_moved`: the adapter reports a window frame that differs from the
  screenshot's by more than one point. When macOS has an AX window ID, it
  tracks the same window across translations and checks its size.
- `window_gone`: macOS could no longer find the window ID from the screenshot.

A point needs an adapter that speaks protocol 2 and declares `point: true`
for the action; otherwise the action fails with `unsupported`
(`point_target_unsupported`). `--to` (drag) is a point of the same
screenshot. `scroll` takes `--delta dx,dy` (points; positive `dy` scrolls
down) or `--pages n`.

The window frame and its unit belong to the adapter: macOS reports the
window in screen points (scale is pixels per point), the web adapter the
layout viewport in CSS pixels with its scroll offset as `x`/`y` (scale is
the device pixel ratio; a scroll since the screenshot counts as
`window_moved`), Windows the DWM frame in physical pixels (scale 1).

### Input path

`act` takes `input`: `human` sends the action as pointer and key events to
the target only (moves along the drawn pointer's path, then press and
release; text as key presses), `semantic` as an accessibility or DOM action.
Without it the adapter's `capabilities.default_input` applies. An action
whose capability entry has neither a `human` class nor a non-semantic
`input_class` has no human route: a `human` request runs it semantically
with `fallback_reason: "no_human_path"`, or fails `unsupported`
(`reason: no_human_path`) when `no_fallback` is set. The adapter may also
fall back for one element (`no_frame`, `offscreen_target`,
`no_stepper_arrow`, `not_text_field`, `no_scroll_area`, ...) unless
`no_fallback` is set, when it fails `adapter_failed`
(`reason: human_path_unavailable`, `cause`). Every fallback adds a
`semantic_fallback` warning. The reply and the step record carry
`input_path` (`human` or `semantic`, what was actually sent) and
`fallback_reason`. A human press whose point is covered by an element of
the same app that is neither the target, inside it, nor one of its
containers fails `adapter_failed` (`reason: covered`, `covered_by`) before
anything is sent. Another app's window on top is recorded as
`detail.hit_test.other_app_on_top` and does not stop the press, because
qracer never raises the target.

### Effects and waiting

`verification.verdict` is `verified` (the adapter read the result back or
the `--expect` condition held), `not_met` (an `--expect` condition did not
hold; this wins over a changed tree or a value read back), `unchanged` (the
tree was observed and did not change) or `unknown` (the intended result was
not checked; a changed tree under `--require-effect` alone stays `unknown`
with `effect: changed`).

`verification.effect` reports what changed apart from intent: `changed`,
`no_change` or `unknown`, with `effect_basis` (`tree` when the tree was
observed again, `fingerprint:<part>` from the adapter's fingerprint,
`observation_stale` when the window was stale). Without `--expect` and
`--require-effect` the daemon compares the adapter's fingerprint before and
after the action for up to 500 ms (`--within`), without a new generation;
adapters without a fingerprint report `unknown`. `changed` is not
`verified`.

When the default fingerprint comparison first confirms a change,
`detail.effect_timing` records `dispatch_requested_at`,
`first_confirmation_at`, `latency_upper_bound_ms` and `basis`. The latency
is an upper bound to the first confirmation, not the exact rendering time
or the full command duration. Confirmed macOS text insertion separately
records `dispatch_started_at_unix_ms`, `value_observed_at_unix_ms` and
`effect_latency_ms` in detail. Non-empty text that cannot be confirmed fails
with `adapter_failed` (`reason: text_not_verified`, `action_dispatched: true`);
do not blindly repeat an input that may already have been delivered.

The adapter error `window_minimized` is not optional fingerprint evidence:
it fails the action request. Its error details identify `phase` as
`pre_action_fingerprint` or `post_action_fingerprint` and include
`action_dispatched`. A post-action refusal can follow an already delivered
action and must not be treated as permission to repeat that action.
Other unavailable optional fingerprints retain the `unknown` effect behavior.

Snapshot, act, wait, shot and prepare replies carry `warnings`
(absent when empty) provided by the adapter as typed diagnostics for that request:
`{code, reason?, message, hint, details}` with `code` `tree_collapsed`
(the accessibility tree does not match the window), `tree_shrunk` (40-50% of
the recent node count of the same scope with almost no new label: a partly
built tree, reported apart from a collapse; it also carries
`window_size_changed`, `null` when a size was not observed), `observation_stale` (a covered
window that was not proven to draw a new frame, or a tree not confirmed by the app's own semantics)
or `text_values_unverified` (text fields whose value was left out: `platform.value_reliable: false`,
or that the tree lacks: `platform.text_fields_missing`). An `act` reply adds `semantic_fallback`
when a `human` request ran as an accessibility action (`reason` is the
`fallback_reason`). The notes stay in the step's
`diagnostics` as before. The text output prints them to stderr. The CLI adds
its own to the `prepare` result: `unknown_feature` / `unknown_scene` (with
`--root`, an id the map lacks) and `project_prepare_ignored` (a `[prepare]`
value of the project file the user config does not allow); `qracer map run`
adds `requires_unchecked` and `judge_disagreement` when the recorded run differs from its immediate report.
A snapshot reply adds `private_window` once per session when a native window
tree shows a private browsing window; the session is then protected.
`sandbox_up` (and a `prepare` that starts or binds a sandbox) adds
`profile_template_drifted` when the workspace's template no longer has the
trusted bytes, `unsupported_isolation` when the platform cannot enforce
a requested isolation (Windows and Linux network restriction), and
`inherit_env_unavailable` when `[isolation] inherit_env` names variables
the daemon did not get when it started (a profile trusted while it runs;
`details.names`, `hint`: stop the daemon and run the command again); see
`docs/profiles.md`.

### Sessions on a sandbox

`prepare` with `sandbox_up` (the `sandbox_up` parameters with `ownership:
"session"`) starts a sandbox owned by the new session; with `sandbox` it
binds the session to a running sandbox of `sandbox up`. Not both. The
adapter must be the profile's (`invalid_args`, `reason: adapter_mismatch`),
and a sandbox owned by a session takes no other (`reason:
sandbox_owned_by_session`). The sandbox fills what the parameters leave
out: `target` (when null) from the rendered `target_template`,
`wait_for_app_ms` from `[app]
wait_for_app_secs`, and `checks` from `[preflight]`, appended to the given
ones. The sandbox is leased from before the checks until the session is
bound to it, so it does not expire while they run; a sandbox stopped
meanwhile (`sandbox down`) fails the prepare with `sandbox_not_found`
after closing the new session. The reply's `sandbox` is the sandbox summary (`id`, `profile`,
`ports`, `run_dir`, `caches`, `services`, `isolation`, ...). When the
session cannot be opened, a sandbox started for it is torn down and the
error's details carry `sandbox` and `sandbox_down`. `cleanup` of the
session tears its own sandbox down and leaves a bound one running.

`prepare --wait-for-app SECONDS` (`wait_for_app_ms`, at most 120000; or
`[prepare] wait_for_app` of the project file where the user config allows
it, see `feature-map.md`)
retries the adapter's prepare every 250 ms while it fails with
`app_not_running`, and then asks the adapter's `window` every 250 ms until
it answers, within the same limit. Only the last attempt is a step; a
failure that is not `app_not_running` ends the wait at once.

`qracer --version` prints `<version> (<commit> <commit date>)`, from the
git checkout at build time (`QRACER_GIT_SHA` / `QRACER_GIT_DATE` override
it; `unknown` without git). The daemon handshake compares this string.
`--require-effect` observes the tree until it changes (or `--within`
milliseconds, 1000 by default) and reports `effect` with `effect_basis:
["tree"]`; the command exits 1 unless the verdict is `verified` or the
effect is `changed`. `--expect … --within MS` and `qracer wait --expect …
--within MS` poll at 100, 200, 400, 400… ms (a reobservation window of at most
120000 ms). This is not a whole-command deadline: the first observation always
runs, including with `--within 0`, and each in-flight observation uses its adapter
timeouts and recovery budget. A single read can finish after the window; its
current result is still evaluated. Only the final sample is stored and returned.
`settle.limit_scope` is `reobservation_window`, `observation_ms` is accumulated
time in observation calls (excluding polling sleeps), and `overrun_ms` is
`max(elapsed_ms - within_ms, 0)`. New replies include all three; their absence in
older reports means unrecorded, not zero. The same report is in the expectation
evidence and, for `--require-effect`, `verification.settle`. An overrun describes
timing and does not turn a confirmed condition into an error or send more input.

`evidence_dir` must be absolute (the CLI resolves relative paths). The CLI
resolves `--adapter <name>` to `{name, kind, config}` from
`[adapters.<name>]` in the user config `$QRACER_HOME/config.toml`, or to a
built-in kind of that name. `default_adapter` in `<root>/qracer.toml` supplies
the name when `--adapter` is omitted; `[adapters.*]` in that project file is
refused with `untrusted_adapter_config`. `prepare --browser-path PATH`,
`--connect CDP_URL` and `--headful` are merged into `config` by the CLI
(`browser_path` with `mode: "launch"`, `cdp_url` with `mode: "connect"`,
`headless: false`) and are refused unless the adapter's kind is `web`.

## Error codes and exit codes

Raw `prepare` parameters reject unknown top-level fields with `invalid_args`.
Adapter-specific keys belong inside the opaque `target` or `adapter.config`
objects; this does not narrow those extension boundaries. Removed top-level
fields are not silently ignored.

| Code | Meaning | Exit |
|---|---|---|
| `invalid_args` | bad arguments, malformed ref, unknown adapter | 2 |
| `map_invalid` | `map validate` found errors | 2 |
| `session_not_found` | no open session with that id | 1 |
| `stale_ref` | ref from another generation, or the adapter reports the element gone | 1 |
| `unsupported` | the adapter does not support the operation | 1 |
| `permission_denied` | the adapter lacks an OS permission for it | 1 |
| `focus_required` | global input or foreground needed without `--allow-foreground` | 1 |
| `timeout` | an adapter call exceeded its time limit | 1 |
| `adapter_failed` | adapter error, bad adapter output or contract violation | 1 |
| `output_limit` | a frame or adapter output exceeded its limit | 1 |
| `daemon_unavailable` | the daemon cannot be reached or started | 3 |
| `version_mismatch` | a daemon of another version has open sessions | 3 |
| `untrusted_adapter_config` | adapter settings in a project file, or a user config not private to the user | 2 |
| `untrusted_profile` | `[profiles.*]`/`[services.*]` in a project file, a profile that is not trusted or not private to the user, or a refused `profile trust` | 2 |
| `profile_template_drifted` | with `--strict-template` (or `[profile_trust] strict_template`), the project template changed since it was trusted | 2 |
| `sandbox_not_found` | no running sandbox with that id | 1 |
| `sandbox_failed` | a sandbox could not be started: a cache, setup step, service or the app failed | 1 |

Errors from an adapter come back with the adapter's `details` unchanged. A
failed `prepare` also closes the session it opened: its error keeps the
adapter's details and adds `session`, `evidence_dir` and `summary` (of the
finalized evidence bundle) next to them; those three names are reserved
there, and details that are not an object are kept as `adapter_details`.

`act --expect` with an unmet condition exits 1 although the request succeeded
(`data.expect.met == false`); so do `act --require-effect` unless the
verdict is `verified` or the effect is `changed`, `map run` unless every step
passed, `map promote` unless every step of the scene passed, and
`map coverage --min-verified` below the threshold; a `cleanup` whose adapter cleanup failed exits 1
(`sessions[].error`), and so does one whose evidence bundle could not be
finalized (`sessions[].evidence_error`, `summary` is then null). Either way the
session is closed and its adapter cleanup is never called again; `--all` and
daemon shutdown go on with the remaining sessions after a failure.

Session replies are represented by shared protocol types. The daemon attaches warnings returned by the adapter and does not interpret toolkit notes. Snapshot selectors are decoded into `Node` before using the shared `Find::matches` rule.

`window_layers` warns that a window capture omitted overlapping windows of the same process.

`StepRecord.detail` optionally stores the adapter's complete act detail in `steps.jsonl`. The act reply uses that recorded value. Pointer detail includes key-window and active-app observations, keying and activation decisions, selected window, overlapping-window hit and event timestamps. Missing detail in older records remains valid.

Successful prepare records include the adapter's `identity_pattern`; promotion compares scene targets with that pattern without interpreting adapter-specific target keys. Older evidence without a pattern can only use the neutral `identity` comparison and otherwise reports `identity_unknown`.

## App-owned pixel observation

macOS observation defaults to AX metadata. Explicit shot requests prefer PID-verified loopback CDP or VM-service capture. `allow_system_capture` defaults to false, is carried from CLI to the adapter, and permits operating-system capture only when no app-owned pixel capability is available. An available internal route that fails is never replaced with a system screenshot.

PNG metadata and shot replies optionally include `capture: {source, target_id?, process_id?, coordinate_space, system_recording_indicator, notice?}`. Renderer-only images have no invented native geometry, so they cannot be used as native screenshot points. The web adapter retains its viewport geometry.

The first explicitly permitted macOS system shot lazily starts a session-owned
ScreenCaptureKit stream. Further permitted shots reuse it; window ID, pixel
size or scale changes update the filter and configuration without restarting.
No stream is created for default or internal-only observation. The recording
indicator can remain on until cleanup, target termination or capture failure.
Failures are returned without a one-shot retry or command-line fallback.
While explicit system capture is active, macOS attaches a small sharing-status
window to the target app; stream cleanup removes it.

An explicit macOS system capture returns source `operating_system`, a recording-indicator notice and warning code `screen_recording_indicator`. The CLI prints that warning in text mode; JSON includes it in `warnings`. Failed system captures retain the notice in error details. Older adapters may omit capture metadata; their platform behavior is unchanged.


The first `prepare` record keeps the serving daemon's build stamp in the
optional top-level `producer: {version}` field, outside the client request.
It is fsynced before prepare returns and is identical to the version string
used by `hello` and `--version` (without the executable name): the package
version, commit and commit date from the single CLI build stamp. It is fixed
when the session opens; restarting a daemon never relabels an existing bundle.
When a map root is used, the CLI computes `feature_map: {root, sha256}` and
sends it in the prepare request. The daemon records that client-supplied value
unchanged as `request.feature_map`; it does not recompute or attest to it.
`root` is the canonical absolute map path. The digest hashes sorted relative
file paths and raw contents of `qracer.toml`, `features/*.md` and
`scenes/*.toml`, each prefixed with its unsigned 64-bit big-endian byte length.
It identifies the map at prepare time. No map means no field. A `prepare`
attempt using a sandbox (`--profile` or `--sandbox`) records
`request.sandbox: {id, profile, ownership}`, which the daemon fills from the
sandbox selected for that attempt (including when `prepare` fails before
binding), not from the client. `request.sandbox` carries only those three
fields and omits template variables; however, rendered `request.target` and
preflight checks in the `prepare` record can still reflect `--var`
substitutions, so do not put secrets or tokens in target templates or
preflight checks. Older records without `producer`, `request.feature_map` or
`request.sandbox` remain valid; summary and manifest formats are unchanged.

If shutdown aborts an action after the adapter responds, during expect/effect
re-observation or plain fingerprint comparison, cleanup
records that dispatched action with the existing `timeout` error and
`details: {action_dispatched: true, phase: "post_action_observation"}`.
No successful verification is recorded for the interrupted observation.

## Sensitive data

A session is protected from `protect start` (or `record mark --kind
sensitive-start`), or from the snapshot that shows a private browsing window,
until `protect end` (or `sensitive-end`); `reasons` are `explicit` and
`private_window`. While it is protected `shot` fails `permission_denied` with
`details: {reason: "protected_interval", protection}`, an active recording
encodes black frames, and every stored step and snapshot keeps no text.

Nodes with the state `protected` (set by adapters for password fields), a
masked value, or an editable role whose name marks a secret are sensitive:
their `value` is `"[redacted]"` (whether empty or not) in replies, diffs and
snapshot files, with the state `redacted`. A value sent to a sensitive
element, or to one the core could not classify, is never stored, and the
`act` reply's `detail`, `verification` and error `details` keep only the
allow-listed fields, and those keep only numbers, booleans and codes
(identifiers, times, local paths; any other string becomes `"[redacted]"`).
A value of any length counts: an expectation, selector
or message that contains it at all is withheld whole.

The allow list keeps facts that hold no text: tab labels, openers and
`closed` (`tab`, `link`, `opened_tabs`, `tab_closed`), the person-input pause
(`intervention`/`interventions` `kind`, `basis`, `seq`, `events`, `unix_ms`,
`input_watch`; `resumed`, `paused`, `observed_generation`), how a
`select-text`/`replace-text` went (`selection`, `text_delivery`, `read_back`,
`verified`, `value_unchanged`, `timing_ms`, `ax_error`, `matches`) and
`hover_observation`, and of a batch its shape: each entry's `op`, `ref`,
`input`, `ms` and `scroll` in the request, and `count`, `dispatched_count`,
`failed_index` and the step facts (`index`, `op`, `status`, times, input
class and path) in `detail.batch` and errors. Every entry's `value` is
withheld while the session is protected and when any entry targets a
sensitive element or one the core could not classify. Under these rules a
`ref` (of the request or of an entry) is kept only as an element ref
(`@<generation>:e<n>`), any other text is `"[redacted]"` and nothing else
in the step may repeat it; an error message that names a value, a
`+`-separated part of it (the modifier of a key such as `SECRET+A`) or
such a ref is withheld. While the session is protected the replies of
actions that succeed are unchanged (the agent still reads the screen), but
the message of an action that fails or is refused once its request id was
accepted is withheld in the reply as in the record; its allow-listed
details (`reason`, `index`, ...) stay. A request id refused before that (a
malformed id, `duplicate_request`) keeps its message, which repeats no
input. It never keeps a tab's `url` or `title`, the range
`range_utf16`, the pointer position or window of a person's input, or the
`failure` an intervention error wraps (with its message and field values).
A recording's `dispatch` event, written before its step, keeps the `scene`
the step will store: the same rules apply to it.

Steps stored under these rules carry `privacy: {reasons, withheld}` with
`reasons` among `explicit`, `private_window`, `sensitive_target`,
`target_unverified`, and `withheld` naming the fields replaced or dropped
(never their content, length or hash). Protected snapshot files carry
`privacy: {reasons, text_withheld, sensitive_nodes}`. `summary.counts`
adds `privacy_applied` (omitted when zero). A `protect` step is stored before
a protection starts and while it still holds when it ends; an action left
unfinished is stored before either. An action keeps the reasons it was sent
under even when stored later, and a `wait --after` step takes the reasons of
the action it reobserves. Records without these fields remain valid.

## Recording RPC

`record` accepts `session` and `action` (`start`, `mark`, `status`, `stop`).
Start accepts `fps`, `max_seconds`, `max_mb`, `allow_system_capture`; mark accepts
`label` and `kind` (`mark`, `sensitive-start`, `sensitive-end`). Unknown fields
are refused. Video bytes never travel over the control channel. The optional
`cleanup.sessions[].recording` summary is backward compatible. Limits, privacy,
gap meanings and local export/recovery are documented in the embedded skill's
recording reference (`qracer skills get qracer --reference recording`).
