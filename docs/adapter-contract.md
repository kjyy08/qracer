# Adapter contract

Adapters connect qracer to a surface: an external executable (M1), a web
browser over CDP (M2), macOS accessibility and Windows UI Automation (M3).
The core (`qracer_core::adapter`) defines the contract; the daemon enforces
it.

## Trait

```rust
#[async_trait]
pub trait Adapter: Send + Sync {
    fn describe(&self) -> AdapterInfo;   // name, version, protocol, capabilities
    async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome>;
    async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot>;
    async fn act(&self, req: ActRequest) -> Result<ActOutcome>;
    async fn act_batch(&self, req: ActBatchRequest) -> Result<ActBatchOutcome> { /* unsupported */ }
    async fn screenshot(&self, req: ShotRequest) -> Result<Shot>;
    async fn cleanup(&self, req: CleanupRequest) -> Result<CleanupOutcome>;
    async fn window(&self, req: WindowRequest) -> Result<Option<Bounds>> { Ok(None) }
    async fn fingerprint(&self, req: FingerprintRequest) -> Result<Option<Value>> { Ok(None) }
    async fn tabs(&self, req: TabRequest) -> Result<TabReport> { /* unsupported */ }
    async fn native_process(&self) -> Result<u32> { /* unsupported */ }
    async fn resume(&self, req: ResumeRequest) -> Result<Option<Value>> { Ok(None) }
    fn take_diagnostics(&self) -> Option<Value> { None }
}
```

- `prepare` returns the target identity and an opaque `state` that the core
  hands back on every later call of the session (and replaces when a call
  returns a new `state`). It also lists in `owned` the processes it started
  (`{pid, group, temp_dirs}`), never ones it attached to; the daemon records
  them so the next daemon can end them after a crash (docs/protocol.md,
  "Recovery after a crash"). It may return a `profile`
  (`{toolkit, evidence, capabilities?, traits}`): the toolkit it found from
  public framework fingerprints, the evidence, a capability table adjusted
  for that target (the core uses it instead of `describe`'s for the
  session) and free-form traits. The daemon returns it as `target_profile`.
- `snapshot` gets `scope` (`content`, the default: the target's windows;
  `all`: also the menu bar) and returns a tree of nodes `{element, role,
  name?, value?, states?, children?, platform?, bounds?, actions?, region?}`.
  `bounds` is `{x, y, w, h}` in points relative to the top-left corner of
  the window that holds the node (title bar included); `actions` lists the
  qracer actions the element itself offers (`press`, `show-menu`, ...);
  `region` (`content`, `menubar`, `system`) applies to the node and its
  descendants, `content` when absent. `platform` is an optional object of platform
  identifiers that the core passes to agents unchanged (the Windows adapter
  puts `control_type`, `automation_id`, `class_name` and the supported
  `patterns` there); conditions never look at it. `element` numbers must be unique within one snapshot; the core
  turns them into refs `@<generation>:e<element>` and rejects duplicates.
  `states` uses words such as `disabled`, `focused`, `checked`. A node
  that holds a secret (a password, one-time code or card number field) gets
  `protected`; the core then withholds its value everywhere. When the
  adapter cannot tell, it marks the node rather than leave it out. An adapter
  that leaves nodes out by its own limits sets `truncated: true`.
- `act` gets either `element`, the element number of a ref the core has
  already checked against the current generation, or `point: {x, y,
  window, window_id?}`, a window point the core computed from a screenshot
  pixel, with the screenshot's frame and optional native window ID.
  Drags add `to` (a window point) and
  scrolls `scroll` (`{delta: {dx, dy}}` or `{pages: n}`). If the element no
  longer exists the adapter returns `stale_ref`. See the screenshot point
  rules in `protocol.md` for changes to its frame or native ID. The outcome may
  carry `verification` (`{verdict, basis, value_after?, focus_changed?,
  global_input_events?}`); a `verified` verdict needs no further observation.
  The core adds `effect` and `effect_basis` (see `fingerprint`) and turns the
  verdict into `not_met` when an `--expect` condition did not hold.
- `screenshot` gets `dest`, the PNG path inside the evidence bundle. It may
  write there or return another absolute path; the core copies the file. It
  may also return `scale` (pixels per point), `window` (the window frame in
  global points) and `region` (the captured part, in window points); the
  core records them with the screenshot and uses them for `--at`.
- `window` returns the current frame of the target window (global points),
  or `None` when the adapter cannot tell. The core compares it with the
  latest screenshot's before a point action.
- `fingerprint` (optional) reads, cheaply and without taking a snapshot
  generation, moving or activating anything, what the act target and its
  window show: a JSON object whose top-level keys are independent parts
  (the macOS adapter: `window` `{nodes, digest, comparable}` over roles,
  names, values and states of the window's tree without positions,
  `element` (the act target's attributes), `focus` (the focused element),
  `windows` (the number of windows)). A part with `"comparable": false`
  (for example a walk cut by time) is skipped. The core reads it before an
  action without `--expect` / `--require-effect` and again after it every
  100–250 ms for up to 500 ms (`--within` overrides) until a part differs,
  and reports `verification.effect`: `changed` (`effect_basis`:
  `fingerprint:<part>`), `no_change` or `unknown` (no fingerprint, or
  `detail.stale: true`, which adds `observation_stale`). `changed` never
  makes the verdict `verified`.
- `cleanup` must be safe to call once per session even after failures; the
  core never calls it twice for the same session. Besides `released` it
  returns `restored`: what it put back in the target (attributes it set,
  a window it moved, activation state), one object per item.
- `tabs` (optional) lists the tabs and popups of the session's own target
  (`t1` is the one `prepare` opened or attached to; later ones are numbered
  in the order found and never renumbered) and, with `switch`, makes one the
  target of later calls. It never switches on its own and shows the tab only
  where nobody sees it or with `FocusPolicy::AllowForeground`
  (`activated`). After a switch the core raises the generation and drops the
  latest screenshot and diff baseline (`qracer tab`, step `tab`). Default:
  `unsupported` (`tabs_unsupported`). While the session records, the core
  refuses a `switch` before calling `tabs` (`invalid_args`, `reason:
  tab_switch_while_recording`, `action_dispatched: false`): a recording
  source keeps capturing the page it started on. Listing is not refused.
  `record start` from a protected session holds no frame of it once the
  source is checked. The web source, told `set_protected(true)`, drops the
  frame it kept and keeps none it captures while protected (the flag and
  the frame share one lock). Other sources may still hold their last image
  in memory; the core never encodes or stores a frame of the protected
  interval (the macOS capture, for one, keeps its image but blocks saving).
- `native_process` (optional) names a process this session started whose
  native windows another session may drive (`prepare --link-session`). It
  must still run and belong to the session; an attached or connected target
  is the user's and is refused. The core puts the pid into the new session's
  target, records the link in both bundles (`request.link_session` in the new
  `prepare`, a `link` step in the linked bundle), checks the pid again after
  the new `prepare`, and gives the new session back (`link_lost`) if it
  changed. Default: `unsupported` (`no_owned_native_process`).
- `resume` (optional) ends a pause the adapter took because a person used
  the target (see the macOS adapter). It sends nothing to the target. It
  fails `stale_ref` (`resume_needs_snapshot`) until a snapshot that started
  after the person's latest input finished, returns `{resumed: false,
  paused: false}` when nothing is paused, and `None` from an adapter that
  never pauses.
- `take_diagnostics` returns details of the latest call (the external adapter
  reports exit code, duration and truncated stderr); the core stores them in
  the step record.

When a fingerprint first changes after an action, `detail.effect_timing`
records the adapter dispatch request time, the first confirmation time, and
`latency_upper_bound_ms`. This is an upper bound measured from the adapter
call, including its input setup and post-action checks, rather than only
the fingerprint polling interval.

## Capability table

```json
{
  "snapshot": "supported",
  "screenshot": "supported",
  "actions": {
    "press": {"support": "supported", "input_class": "semantic", "needs_foreground": false, "human": "targeted-input"},
    "key":   {"support": "supported", "input_class": "global-input", "needs_foreground": false},
    "select": {"support": "permission_denied", "input_class": "semantic", "needs_foreground": false},
    "click": {"support": "supported", "input_class": "targeted-input", "needs_foreground": false, "point": true},
    "hover": {"support": "partial", "input_class": "targeted-input", "needs_foreground": false, "point": true}
  },
  "partial_details": {"hover": {"message": "...", "details": {"reason": "tracking_areas_need_real_pointer"}}},
  "default_input": "human"
}
```

`support` is `supported`, `partial`, `unsupported` or `permission_denied`;
an action missing from the table is unsupported. `partial` runs, but does
not do everything the action means for a person; `partial_details` (same
shape as `permission_details`) says what is left out. A table may add
`permission_details`, keyed by `snapshot`, `screenshot` or an action name,
with `{"message": "...", "details": {...}}` for its `permission_denied`
entries: when the core refuses such a request it returns that message and
those details (for example which permission, the executable and where to
grant it) instead of a generic error. `unsupported_details` does the same
for `unsupported` entries (for example `hover` with reason `cursor_restored`
on Windows).
`point: true` says the action accepts a screenshot point (protocol 2 only).
Actions: `press`, `set-value`, `focus`, `toggle`, `select`, `type-text`,
`key`, `click`, `double-click`, `right-click`, `hover`, `drag`, `scroll`,
`scroll-into-view`, `increment`, `decrement`, `show-menu`, `confirm`,
`cancel`, `raise`, `select-text`, `replace-text`.

| `input_class` | Meaning |
|---|---|
| `semantic` | accessibility/DOM action on the element (AX action, UIA pattern, CDP call) |
| `targeted-input` | synthetic input delivered only to the target process or window |
| `global-input` | input injected into the system input stream, shared with the user |

### Input path

An `act` takes one of two paths. `human` sends the events a person's mouse
and keyboard produce, to the target only: pointer moves to the element,
press, release, keys. `semantic` calls the element's accessibility or DOM
action. `human` on an action entry gives the input class of its human path;
an entry without it has no human path and always runs as declared.
`default_input` is the path of a request without `input` (an adapter that
does not report it is `semantic`).

A human request on an action without a human path runs semantically and
gets the warning `semantic_fallback` (`reason: no_human_path`). An adapter
that cannot take the human path for one element (no frame, outside the
window, a field that does not take text) may run the action semantically
too: it reports `input_path: "semantic"` and `fallback_reason`, and the
core adds `semantic_fallback`. With `fallback: false` (`--no-fallback`) the
adapter fails with `adapter_failed`, `reason: human_path_unavailable`
instead, and the core does not run an action without a human path. A
target covered by another window at the element's point fails with
`adapter_failed`, `reason: covered` on the human path: a person could not
click it either. On macOS this means another element of the same app;
another app's window on top is only recorded (`other_app_on_top`).

### Batches

`act_batch` receives the entries of an `act_batch` request in order, as
`items`: `{kind: "act", target, op, value?, scroll?, input}` with every
target already resolved against `generation`, or `{kind: "wait", ms}`. The
core has checked the shape, the focus policy and the input route of every
entry. An adapter that supports batches declares `"batch": "supported"` in
its capability table and usually runs
`qracer_core::batch::run_sequence` with a `Deliver` that sends one entry
(an `ActRequest`, the state of the previous entry threaded through) or
pauses; it returns `ActBatchOutcome {steps, foreground_switched,
focus_change_observed, detail, state?, verification?}`, one step per
delivered entry with its times in milliseconds from the start. The default
fails `unsupported` (`reason: batch_unsupported`) before anything is sent;
the Windows, external and VM adapters keep it.

An adapter checks every entry it can before the first input and refuses
the whole batch with `action_dispatched: false` and the entry's `index`;
a check of the target before the first entry (the process, the window, a
pause) that fails is `action_dispatched: false` too.
Between entries it waits only for the requested pauses: the pre-action
checks run once before the first entry and the post-action checks once
after the last, and the core takes the fingerprint once. A failure part
way goes through `qracer_core::batch::interrupted`: `count`,
`dispatched_count`, `failed_index`, the steps without detail, and
`phase: "partial_action"`, `retry: "observe_only"` once any input reached
the target (an earlier entry or part of the failed one). Nothing is sent
again by the adapter or the core.

## Focus policy

The default policy is strict. Before calling the adapter the core fails with
`focus_required` if the action is `global-input` or `needs_foreground` and
`--allow-foreground` was not given; with `unsupported` or
`permission_denied` according to the table (the latter with the table's
`permission_details` for that entry, if any).

After the call the core checks the outcome:

- `input_class` may not be more invasive than declared (semantic <
  targeted-input < global-input). An adapter must not fall back from a
  failed semantic action to global input; such outcomes fail with
  `adapter_failed`.
- `foreground_switched: true` under the strict policy fails with
  `adapter_failed`.

`ActOutcome` reports `input_class`, `foreground_switched` and
`focus_change_observed` (`null` when the adapter cannot observe focus). All
three go into the step record. "The tool did not call a foreground API",
"focus did not change" and "the user's input was not disturbed" are different
claims; report what was observed.

## References and generations

Each `snapshot` increments the session's generation *before* the adapter is
called, so a failed snapshot also invalidates older refs. `act --expect`
re-observes and therefore increments it too. Only refs of the current
generation are accepted; the short form `@e12` is rejected.

## External adapter protocol

Configured as `[adapters.<name>]` with `kind = "external"`:

| Key | Default | Meaning |
|---|---|---|
| `program` | required | absolute path; no PATH search, no shell |
| `args` | `[]` | fixed arguments |
| `timeout_ms` | 30000 | per call |
| `max_stdout_bytes` | 8388608 | larger output fails with `output_limit` |
| `max_stderr_bytes` | 65536 | stderr beyond this is dropped (`stderr_truncated`) |
| `env` | `{}` | the only environment variables the program gets |

Each operation runs the program once. Request on stdin (then stdin is
closed):

```json
{"qracer_adapter_protocol": 2, "op": "snapshot",
 "session": {"id": "01J...", "feature_id": "create-note"},
 "state": {"opaque": "value from prepare"},
 "params": {"generation": 3, "max_nodes": 500}}
```

| `op` | `params` | `data` in the response |
|---|---|---|
| `describe` | `{}` (session and state are null) | `{name, version, protocol, capabilities}` |
| `prepare` | `{target}` | `{target:{identity, version?}, state}` (an `owned` list is ignored) |
| `snapshot` | `{generation, max_nodes?, depth?, scope?}` | `{root, truncated?, state?}` |
| `act` | `{generation, element \| point, op, value?, focus_policy, to?, scroll?, input?, fallback?}` | `{input_class, foreground_switched, focus_change_observed, detail, state?, verification?, input_path?, fallback_reason?}` |
| `screenshot` | `{element?, dest}` | `{path, scale?, window?, region?}` (absolute path) |
| `window` (protocol 2) | `{}` | `{window}` or the error `unsupported` |
| `cleanup` | `{}` | `{released:[...], restored?:[...]}` |

Response on stdout, then exit: `{"ok": true, "data": {...}}` or
`{"ok": false, "error": {"code": "stale_ref", "message": "...", "details": {}}}`.
Error codes are passed through. Output that is not such an object fails with
`adapter_failed`. The core reads stdout to end of stream, so the program and
anything it starts must close stdout.

`describe` runs when a session is prepared. It is sent as
`"qracer_adapter_protocol": 1` with `"qracer_adapter_protocol_max": 2`, so a
version 1 program reads it unchanged; the program answers with the
`protocol` it speaks, 1 or 2, and every later request of the session carries
that version. Any other `protocol` fails with `adapter_failed` and
`details: {expected: [1, 2], actual}`. A version 1 program never gets a `point`,
`to`, `scroll` or `window` request: the core refuses point actions for it
with `unsupported`, and new actions are absent from its table.

Process cleanup: on Unix the program starts in its own process group. When
the call ends (normally, by timeout or by output limit) the group receives
SIGTERM, then SIGKILL after 2 s, and the program is reaped, so grandchildren
in the group do not survive. On Windows the program is assigned to a job
object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` that is terminated and
closed (this path is compiled only on Windows and has not been verified yet).

Trust: adapters are registered only in the user config
`$QRACER_HOME/config.toml`, so `program`, `args`, `env` and the limits come
from the user, never from a project. A project's `qracer.toml` may only pick
a registered adapter by name (`default_adapter`); an `[adapters.*]` table
there fails `prepare` with the top-level `error.code`
`untrusted_adapter_config` (`details.reason`: `project_file`), and fails
`map validate` with the top-level `error.code` `map_invalid`, whose
`details.errors[]` holds an entry with `code` `untrusted_adapter_config` and
the table's line in `qracer.toml`.
Before reading the user config, the CLI checks that the file and
`QRACER_HOME` are owned by the current user, are not symlinks and are not
writable by group or others, and fails with `untrusted_adapter_config`
(`details.reason`: `symlink`, `wrong_type`, `not_owner`,
`writable_by_others`) otherwise. On Windows, a reparse point counts as a
symlink, the owner SID must be the current user, and no ACE may let anyone
but the user, SYSTEM or Administrators write. A home qracer creates passes
(see protocol.md); a home made by an elevated administrator by other means
belongs to Administrators, and one under a folder with extra inheritable
ACEs inherits them, and both are refused. One such folder is a temp
folder other software opened up: on a Windows 11 test machine an
installed Codex sandbox had put a Modify ACE for its own group
(CodexSandboxUsers) on `%TEMP%` itself, while `%LOCALAPPDATA%`, where the
default home is, kept only the user, SYSTEM and Administrators. The
default home is therefore unaffected there, and a home qracer creates
under `%TEMP%` inherits nothing either.

```toml
# $QRACER_HOME/config.toml
schema_version = 1

[adapters.peekaboo]
kind = "external"
program = "/opt/homebrew/bin/some-adapter"
args = ["--json"]
```

## Web adapter

Kind `web` (crate `qracer-adapter-web`, chromiumoxide 0.9 over CDP). It is
built in, so `--adapter web` works without registration; a user config entry
`[adapters.<name>] kind = "web"` gives it other settings under another name.

```sh
qracer prepare --adapter web --target http://localhost:3000/ [--browser-path PATH] [--headful]
qracer prepare --adapter web --target http://localhost:3000/ --connect http://127.0.0.1:9222
```

`--target` is a URL (`http`, `https`, `file`, `about:`, `data:`), `url=<URL>`
or `{"url": "..."}`. `--browser-path`, `--connect` and `--headful` override
the configuration and are refused for other adapter kinds.

Tabs and popups: only in a browser the session launched does it take in
popups. There a page belongs to the session when the browser names the
session's tab, or one of its popups, as its `openerId` and the page was not
open when the session took its tab. In a browser the session did not launch
(connect, `attach=`) the browser does not say which client opened a page,
and another client on the same tab opens popups with the same opener, so no
popup is taken in: the session keeps `t1`, `tab --switch` names only it,
pages opened from it are counted in `detail.untracked_popups` of the action
that preceded the look (they may still have come from someone else), and
cleanup closes none of them. After each successful action the adapter adds
`detail.opened_tabs` (whose `url` and `title` are empty while the page has
not loaded yet); after a failed one it takes no popup in (a later look in a
launched browser still does, by opener). It adds `detail.tab_closed` when
the selected tab is gone and stays on that tab. A selected tab known to be
closed refuses snapshot, act, shot and the page size read before a point
action with `stale_ref` (`tab_closed`) before anything is sent. The pages
are looked at before each call in a shared browser and, in a launched one,
once the session has popups. A launched session with its one tab learns of
the closure from the look after an action or from `qracer tab`; a closure
neither has seen makes the next call fail on the closed page instead. In a
launched browser `qracer tab` also takes in popups that opened after the
action's look. Listed URLs, and URLs in the console and error
logs of popups, drop the query, fragment and user info. In its own headless
browser the adapter brings the selected tab to the front (Chrome renders one
tab per window). In a headful or connected browser `shot` of a hidden or
minimized tab, and pointer or key input to one in a headful browser, are
refused with `focus_required` (`tab_hidden`, with a `hint`), whatever the
number of tabs, before anything is sent; `tab --switch --allow-foreground`
shows the tab. Connect targeted input never gets that far without
`--allow-foreground`: the core refuses it first with `focus_required`
because the action needs the foreground, and with the flag the action
brings the tab forward itself. `native_process` is the pid of a launched
`--headful` browser; headless (`headless_has_no_windows`), connected
(`no_owned_native_process`) and exited (`process_exited`) browsers are
refused.

| Key | Default | Meaning |
|---|---|---|
| `mode` | `"launch"` | `launch` starts a browser; `connect` uses a running one |
| `browser_path` | search | absolute path of Chrome/Chromium/Edge (launch) |
| `headless` | `true` | launch headless (`--headless=new`) |
| `args` | `[]` | extra browser arguments (launch) |
| `window_width`, `window_height` | 1280, 800 | window size (launch) |
| `cdp_url` | — | `http://host:port` or `ws://...` DevTools endpoint (connect, required) |
| `timeout_ms` | 30000 | limit for each CDP call and for each act/screenshot |
| `launch_timeout_ms` | 30000 | limit for starting/connecting and for the first page load |
| `max_nodes` | 10000 | nodes kept per snapshot before `truncated` |
| `max_log_entries`, `max_log_chars` | 100, 2000 | bounds of the console/error log per step |

Launch: without `browser_path` the adapter looks in the standard install
locations (macOS `/Applications` and `~/Applications`: Google Chrome,
Chromium, Chrome Canary, Microsoft Edge; Linux: `google-chrome`,
`chromium`, ... on `PATH`; Windows: Program Files and LOCALAPPDATA). The
browser runs in its own process group with a temporary profile
`qracer-chrome-*` and `--remote-debugging-port=0`. `cleanup` (also run by
`daemon stop`) sends `Browser.close`, ends the process group (SIGTERM, SIGKILL
after 2 s) and deletes the profile. A failed `prepare` does the same.

Connect: the adapter opens its own background tab (`Target.createTarget`) and
`cleanup` closes only that tab and disconnects; popups opened from it are
left open (see "Tabs and popups") and the browser keeps running.
`--target attach=URL` (or `{"attach": URL}`) uses a page that is already
open instead: the page target whose URL equals URL, else the one whose URL
starts with it (none fails `adapter_failed` with `reason:
no_matching_page`, several with `ambiguous_page`, both listing the pages).
An attached page is not navigated, and `cleanup` leaves it and every page
opened from it open and only disconnects (`released`: `page <id> (attached;
left open)`). When the
browser refuses `Target.createTarget` (Electron answers `-32000 Not
supported`), a plain URL target falls back to the open page with exactly
that URL, attached the same way. `state.attached` tells which it was.
While connected, chromiumoxide attaches to every page target of that browser
and enables the Page, Runtime, Network and Log domains in them; qracer reads
and acts only on its own tab, and lists the pages of the browser
(`Target.getTargets`) to see whether that tab is still open and to count
pages opened from it.

Snapshot: `Accessibility.getFullAXTree` for each frame, with each child
frame's tree placed under its iframe element. Inline text boxes, ignored
nodes and anonymous generic containers are flattened. Element numbers are
bound to the frame document (frame id and loader id) and the backend DOM
node, and stay the same for the same node across snapshots. A ref whose
document was replaced (navigation, iframe `src` change) fails with
`stale_ref` and `details.reason` `document_replaced`, `frame_removed` or
`detached`. More than `max_nodes` nodes or a depth over 256 set `truncated`.
Out-of-process (cross-origin) iframes are not included; their ids appear in
the step diagnostics under `notes[].frames_skipped`.

| Action | Input class | How |
|---|---|---|
| `press`, `focus`, `toggle` | `semantic`; human path `targeted-input` in launch mode | human: after the element checks, mouse moves from the last pointer position to the centre of the element (or of the label that toggles it), press and release (`Input.dispatchMouseEvent`); a point covered by another element fails `covered`. semantic: `click()`, `focus()` |
| `set-value`, `select`, `scroll-into-view` | `semantic` | DOM calls on the element (value setter plus `input`/`change` events, ...) |
| `click`, `double-click`, `right-click`, `hover`, `drag`, `scroll` | `targeted-input`, `point: true` | `Input.dispatchMouseEvent` to the tab (on the human path first moves from the last pointer position; presses with rising `clickCount`, 8 drag steps with the button held, `mouseWheel`) |
| `type-text`, `key` | `targeted-input` | human: one `Input.dispatchKeyEvent` down/up per character (`\n` Enter, `\t` Tab); semantic: `Input.insertText`; `key`: `Input.dispatchKeyEvent` |
| `select-text` | `semantic` | the element checks, then the range found by context (see "Text ranges") is selected with `setSelectionRange` (`input`, `textarea`) or a DOM `Range` (`contenteditable`) and read back |
| `replace-text` | `targeted-input`; needs foreground in connect mode | `select-text`, then human: one key press per character (empty `with`: Backspace); semantic: `Input.insertText` (empty `with`: `execCommand('delete')`); then the field's whole text is read back |

`key` accepts a character or a named key (`Enter`/`Return`, `Tab`, `Escape`,
arrows, navigation keys, `Space`), optionally prefixed with `Ctrl`/`Control`,
`Alt`/`Option`, `Shift`, or `Meta`/`Cmd`/`Command`/`Super`, separated by `+`.
Names are case insensitive. Examples: `Shift+Tab`, `Ctrl+Shift+k`,
`Meta+a`, `Shift+ArrowLeft`, `Ctrl++` (the plus key). Duplicate or unknown
modifiers and incomplete chords fail `invalid_args` before focusing the element.
Shortcut chords with Ctrl, Alt or Meta do not insert their key as text.
On macOS, cursor movement, selection, deletion and Meta+A/Meta+Z editing
commands accompany the key-down event so native text fields handle these keys.
Modifier presses precede the key press, and all keys are released in reverse
order on the same page session. A failed or timed out dispatch is never
replayed; pending key releases are attempted separately and recorded under
`error.details.key_recovery` (`released`, `pending`, `error`). Releases still
pending must succeed before a subsequent action can touch the page; otherwise
it fails with `reason: key_release_pending`, `action_dispatched: false`.
Cleanup also attempts remaining releases before disconnecting or closing the tab.

In launch mode no action needs the foreground. In connect mode the
`targeted-input` actions declare `needs_foreground` (the tab may be in the
background of the user's window): without `--allow-foreground` they fail with
`focus_required`; with it the adapter calls `Page.bringToFront` and reports
`foreground_switched: true`. `focus_change_observed` is always `null`.

Pointer actions take an element (its box centre, after the element checks
below) or a screenshot point. The OS pointer never moves and nothing enters
the OS input stream, so `hover` works in the background too. The "window"
of a web session is the layout viewport in CSS pixels: `x`/`y` are its
scroll offset in the document, `w`/`h` its size (`Page.getLayoutMetrics`).
`Adapter::window()` returns it, so a scroll or a viewport resize since the
screenshot fails a point with `stale_ref`, `reason: window_moved`. A point
or `--to` outside the viewport fails `adapter_failed`, `reason:
point_outside_window`. `scroll` sends `--delta dx,dy` CSS pixels (positive
`dy` scrolls down) or `--pages n` of 0.9 viewport heights. `detail` holds
`at`, `viewport`, `events`, `delivery`, and `to`/`scroll` when given.

Before an action the element is checked and scrolled into view. Failures are
`adapter_failed` with `details.reason`: `hidden`, `zero_size`, `disabled`
(also `aria-disabled` and `inert`), `covered` (`details.covered_by`),
`outside_viewport`, `not_element`, `not_toggleable`, `not_focusable`,
`not_editable`, `readonly`, `value_rejected`, `not_select`,
`no_such_option` (`details.options`). Starting fails with
`browser_not_found`, `browser_start_failed`, `connect_failed` or
`navigation_failed`.

Screenshot: `Page.captureScreenshot` of the viewport, or of the element's box
with `--ref`. The shot carries `window` (the viewport, as above), `scale`
(image pixels per CSS pixel: `window.devicePixelRatio`; the image may be wider than `window.w` by the scrollbar, which is outside the viewport) and, for an element,
`region` (its box in viewport CSS pixels). An empty image, a non-PNG answer or a zero size fails
(`empty_image`, `not_png`, `zero_size`). In connect mode a hidden tab cannot
be captured and fails with `focus_required` (`reason: tab_hidden`).

Diagnostics of each step: `{console:[{source, level, text, url?}],
page_errors:[...], dropped, notes}` (empty parts left out) with console
messages, browser log entries and uncaught exceptions since the previous
step, bounded by `max_log_entries` and `max_log_chars`.

Not verified yet: Linux and Windows, headful mode, out-of-process iframes,
pointer actions and element screenshots on elements inside iframes, and
HTML5 drag and drop (`dragstart`/`drop`; pointer drags with
`mousedown`/`mousemove`/`mouseup` are tested).

Tests: the browser tests (`crates/qracer-adapter-web/tests/browser.rs`,
`crates/qracer/tests/web.rs`) start a real browser and serve
`tests/fixtures/web` from a local HTTP server. They run only with
`QRACER_BROWSER_TESTS=1`; otherwise each prints `SKIPPED <test>: ...` to
stderr and passes, so a plain `cargo test` never needs a browser. With the
variable set, a missing browser fails the test. `QRACER_TEST_BROWSER=PATH`
picks the browser. On macOS the pointer test also reads the owner's
frontmost app, pointer and the session event stream (the macOS adapter's
input watch) before and after, and fails on a foreground change, on any
input event this process posted, or on a pointer move nobody made. The tests take a lock so that only one browser runs at a
time within a test binary.

```sh
QRACER_BROWSER_TESTS=1 cargo test -j 4 -p qracer-adapter-web --test browser
QRACER_BROWSER_TESTS=1 cargo test -j 4 -p qracer --test web
```

A web batch first checks the key and modifiers of every `key` entry and
refuses a key the browser cannot press (`invalid_args`, its `index`,
`action_dispatched: false`). It then sends each entry through `act` (a
ready tab, released keys, the action, tab changes) and sleeps for each
`wait`; the browser takes the input at once, so there is no settle between
entries.

## macOS adapter

Kind `macos` (crate `qracer-adapter-macos`, macOS 14 or later; on older
versions `prepare` fails `unsupported` with `reason: macos_too_old`). It is
built into the macOS binary only, so `--adapter macos` works without
registration; `[adapters.<name>] kind = "macos"` gives it other settings.

```sh
qracer prepare --adapter macos --target bundle_id=com.apple.TextEdit      # attach to the running app
qracer prepare --adapter macos --target pid=4242,window=2                  # attach by pid; second window
qracer prepare --adapter macos --target bundle_id=com.example.App,launch=true
qracer prepare --adapter macos --target 'app=/Applications/Example.app'    # always launches
```

`--target` takes `bundle_id=`, `pid=` or `app=<absolute .app path>`, with
optional `launch=true`, `window=<title or 1-based index>`,
`capture_endpoint=<loopback http/ws URL>` and `capture_target=<renderer ID>`, as
comma-separated pairs or a JSON object. Attaching to a bundle id needs
exactly one running instance (else `invalid_args` listing the pids).

| Key | Default | Meaning |
|---|---|---|
| `timeout_ms` | 15000 | limit for each act, screenshot and cleanup step |
| `ax_timeout_ms` | 2000 | AX messaging timeout (process-wide: one AX call waits at most this long for the app) |
| `snapshot_timeout_ms` | 10000 | time budget of one snapshot walk; past it the snapshot is `truncated` |
| `max_nodes`, `max_depth` | 5000, 64 | nodes and levels kept per snapshot before `truncated` |
| `launch_timeout_ms` | 20000 | time a launched app gets to appear and answer AX |
| `quit_timeout_ms` | 5000 | time a launched app gets to quit on cleanup before it is force-quit |
| `hidden` | `false` | launch with `open -j` (hidden) instead of `open -g`; hidden windows cannot be captured |
| `args` | `[]` | arguments for a launched app (`open --args`) |
| `cursor_overlay` | `true` | show a virtual cursor where qracer points and clicks |
| `cursor_overlay_in_recordings` | `false` | legacy panel sharing hint; does not control third-party recording filters |
| `annotate_shots` | `true` | also write each shot with the last pointer position marked (below) |
| `cursor_travel_ms` | `null` (90–280 ms) | optional cap in ms for virtual cursor travel (`0` skips travel delay while still sending the final `mouseMoved`; max 1000) |
| `focus_settle_ms` | `null` (adaptive) | optional override in ms for post-action focus/Z-order settle wait (default: 50 ms semantic, 75 ms steady background Flutter, 150 ms other targeted input; max 1000) |

Launch: only `/usr/bin/open -g -n [-j] (-b <id> | <path>) [--args ...]`, so
the app never comes to the foreground; the new process is found by its
bundle id. `cleanup` (also `daemon stop`) quits only apps qracer launched:
a quit request, then force quit after `quit_timeout_ms`, then SIGKILL, each
only while the pid still has the recorded start time. Attached apps keep
running. If the daemon itself dies, apps it launched keep running.

Process identity: a session records pid and process start time. When the
process is gone or the pid now belongs to another process, every request
fails `stale_ref` with `details.reason` `app_exited` or `pid_reused`. An
element the app removed fails `stale_ref` with `element_gone`; a ref of an
older snapshot fails with `old_generation`.

AX runs on one dedicated thread of the daemon (`qracer-ax`), fed by a
queue; each job runs in its own autorelease pool, and the elements of a
session's latest snapshot are kept there until the next snapshot or
cleanup.

Cached reads (`appkit` targets only): `prepare` registers one `AXObserver`
on the application element (`target_profile.traits.ax_reads` lists what the
app accepted) and schedules it on a separate `qracer-ax-watch` thread, which
only records which element changed. Notifications never advance the
generation; they only decide which of the session's earlier reads a later
walk may reuse. A walk reuses a read only when nothing announced a change to
that element or above it, the app sent no notification for 150 ms, the read
is younger than 5 s, and no action ran in the last 1.5 s (every `act` drops
the cache).
Creation, destruction, layout, move, resize, focus, selection, menu, sheet and
window notifications drop all reads. The root of every walk is read again,
and each walk reads up to 8 reused elements again, spread over the tree. A
difference no notification announced drops every read and the walk is read
again from the app, so nothing copied from the cache earlier in it is
returned (AppKit fills some elements in only after they were first read); the third such difference turns reuse off for the session
(`off: change_without_notification`). A window's close, minimize, zoom and
full screen buttons and everything under them are always read from the app:
AppKit rebuilds the zoom button's group every few seconds without a
notification. Reuse is also off when the app refuses
one of `AXValueChanged`, `AXTitleChanged`, `AXCreated`,
`AXUIElementDestroyed`, `AXLayoutChanged` or `AXFocusedUIElementChanged`, for
fully covered windows of any toolkit (the snapshot notes `window_occluded:
covered`, or `flutter_frames_may_pause` with `stale: true` for a Flutter
window without a proven new frame), while
a person's input pauses the session, and for a recovery walk; such walks
read everything into the cache again. The fingerprints an action compares
follow the same rule (the paused state is read there, not polled).
Snapshots and fingerprints report
`ax_reads: {mode, read, reused, rechecked, mismatched, off}` in their notes;
a fingerprint's note carries `read_by: fingerprint` and is not part of the
compared fingerprint. Only a watched session keeps a change feed, and it is
removed when the session is cleaned up or dropped.
Code that rebinds or loses the session's window calls
`Live.changes.invalidate()`.

A person's input: the listen-only input watch also logs presses, scrolls,
keys and modifiers that did not come from qracer, read after the window
server chose the window and the process each event goes to. One that
reaches the target app (a press or scroll over a window of the target's
process, or routed to it when the window it names is gone or it names
none; a key routed to it or sent while it is frontmost; an unknown owner,
such as a window that closed since, counts as the target and never goes to
the app now below the point) pauses the session. A press or scroll over
another app's open window never pauses it, whichever process it was routed
to. A key that does not say its app is judged by the app frontmost when the
next event is sent. Keys are watched only with Input Monitoring; without it
the watch is `mouse` and keys alone never pause. When the event taps cannot
be created at all the watch is `null` and nothing pauses the session
automatically.
`resume` reports the watch: the daemon's reply carries it as
`detail.input_watch` (`mouse_and_keyboard`, `mouse` or `null`). Input to other apps never pauses it, and moves,
releases and drag steps alone do not count. While paused, every event that
starts or continues input to the app is refused at the point where it would
be posted: before anything was sent the action fails `adapter_failed`
(`user_intervention_paused` or `user_intervention`, `action_dispatched:
false`); after part of it went out the sender stops, releases what it holds
(button up where the drag stopped, key up, modifiers, deactivation) and fails
`user_intervention` with `action_dispatched: true`, `phase: partial_action`;
input noticed right after a complete action fails `user_intervention` with
`phase: after_action`, and the field values its `detail.detail` read back
keep only their length (`{redacted: true, chars}`). An action that failed
its own read-back check (`value_rejected`, `text_not_verified`) while a
person used the app fails the same way, with the original failure in
`details.failure` and its values reduced to their length; one refused
before anything was sent keeps its reason with the values reduced. Accessibility writes an
action makes (focus, value, selection, AX actions) pass the same gate and
count as sent, so a stop after a focus change reports `action_dispatched:
true`. A double click primed for Flutter or Electron releases the button
when stopped after its priming press. A snapshot that started after the latest such input
and whose window was not covered, or was proven to draw (`drawn_frame`),
counts as the new observation
(`notes[].user_intervention.counts_for_resume`); `resume` then ends the
pause; it fails like any request when the app quit or its pid was reused.
When the only snapshot after that input had its window covered without such
proof, the
`resume_needs_snapshot` refusal and `user_intervention_paused` say so in
`details.latest_snapshot: {generation, counts_for_resume: false, basis:
"window_covered"}`.
The daemon refuses screenshot points (`sN:x,y`) taken before a person's
input or a resume with `shot_stale`. The pause never advances the generation. A session owns a ScreenCaptureKit stream
only after an explicitly permitted system shot. Cleanup blocks new requests,
waits for one in flight, stops that stream and removes its output, puts back
what the session changed in the app (`restored`, below), releases the element
cache and quits the launched app.

Target profile: `prepare` looks for public framework fingerprints in the
app bundle's `Contents/Frameworks` (`FlutterMacOS.framework` → `flutter`,
`Electron Framework.framework` → `electron`, `Chromium Embedded
Framework.framework` or a framework with Chromium's resource pack →
`chromium`, otherwise `appkit`) and returns them as `target_profile`
(`toolkit`, `evidence`, the capability table, and `traits`). It never
branches on app names or bundle ids.

Accessibility ladder: for `flutter` and `chromium` the adapter sets
`AXEnhancedUserInterface` on the application element, for `electron` also
`AXManualAccessibility`; an error such as -25208 is ignored and the value
read back. It then polls every 100 ms, for up to 3 s, until the window
shows content (an operable element or a text leaf; title-bar buttons, the
window's own title label and a container with only a name do not count).
The original values are kept and set back on cleanup. Any other app whose
window shows no content on its first snapshot gets `AXManualAccessibility`
the same way, with a note.

The ladder is not once per session. Whenever a snapshot finds the window
empty, or, for `flutter`, collapsed (`window_wide_press_group`: one
operable element covering the window is all there is; `bounds_exceed_window`:
an element more than 1.5 times the window in both directions;
`node_count_dropped`: 40% or less of the baseline, the largest node count
of the last five healthy, complete snapshots with the same scope, when that
baseline is 30 or more), the adapter switches the toolkit's ladder
attributes off and on again (`accessibility_ladder.toggled: true`) so the
app rebuilds its accessibility bridge, and walks again. This runs once per
episode: it can run again after a healthy snapshot. A tree that stays
collapsed is reported with `notes[].tree_collapsed` (the reason, with
`nodes`, `baseline` and `recovery_tried`); an empty window counts once the
rebuild did not fill it. After a failed rebuild a dropped count becomes the
new baseline. Its refs may not match the window, so check with a
screenshot. A complete snapshot with more than 40% and at most 50% of the
baseline is not a collapse: no rebuild runs and the count is kept, but the
adapter adds `notes[].tree_shrunk` (`node_count_halved`, with `nodes` and
`baseline`) because it may be a partly built tree (field flows 132 → 133 →
58 and 175 → 203 → 139 → 140 → 93). It is left out when more than 20% of the
labels (title, description, placeholder, text value) of the new tree were
not on the previous complete snapshot: a move between two real screens
brings its own labels. The note also has `window_size_changed` (the window
size of the previous complete snapshot against this one, 1 point tolerance;
`null` when either was not observed), `window_size: {before, after}`,
`labels` and `new_labels`. The daemon lifts
these notes (and `stale: true`) into the reply's top-level `warnings`
(docs/protocol.md).

The baseline is the recent maximum, not the previous count, because field
collapses of Flutter apps were missed by the former rule (a quarter of the
previous count): 201 → 141 → 36, 207 → 59 and 199 → 119 → 137 → 62 → 48
(the last one falls in steps, each above a quarter of the one before).

Snapshot: the application element (or the `window=` window, pinned by its
`CGWindowID` in `bound_window_id` so sibling window creation or reordering never
retargets another window, plus strictly same-window `AXSheets`,
`AXShownMenuUIElement` and parent-matched transient windows) and its
`AXChildren`, numbered in walk order; one `AXUIElementCopyMultipleAttributeValues`
call per element, plus its action names for leaves and controls. With the
default `--scope content` the application's menu bar is left out; `--scope
all` keeps it, marked `region: menubar`. Nodes carry `bounds` (from
`AXPosition`/`AXSize`, relative to their window), `actions` (from the AX
action names) and, in `platform`, `role_description`, `help` and `dom_id`
when the app sets them. Roles are mapped to qracer roles (`AXButton` → `button`,
`AXTextField` → `textbox`, `AXStaticText` → `text`, unknown roles lose their
`AX` prefix). Name is `AXTitle`, else `AXDescription`; value is `AXValue`
(check states for checkboxes, radio buttons and switches). Limits set
`truncated` and `notes[].truncated_by` (`max_nodes`, `max_depth`,
`snapshot_timeout`). After the ladder of an app without content, a second
walk runs within what is left of `snapshot_timeout`; a tree that stays
empty is reported with `notes[].empty_tree`, which is not the same as an
app without UI.

Human is the default path (`[adapters.macos] input = "semantic"` or `--input
semantic` goes back to the AX actions). On the human path an element action
first asks the target app which of its elements a person would hit at the
element's point once its window is in front (`AXUIElementCopyElementAtPosition`
on the application element). Another element of the app there (a panel,
another window, an overlay) that is neither the target, inside it, nor one
of its containers fails `adapter_failed`, `reason: covered`, with
`covered_by` (pid, role, title), and nothing is sent. Another app's window
on top is not a failure, because qracer never raises the target: it is
recorded as `detail.hit_test.other_app_on_top` (pid and role, never its text) and the
events still go to the target window. Flutter does not hit-test its own
elements: the app answers with its window (`target_container`) or with its
menu bar, which is recorded as `result: unresolved`; covering inside a
Flutter window is not detected. Then the drawn
pointer travels to the point and a `mouseMoved` event goes to the window on
each frame it is drawn (`detail.events[]`: `type`, `t_ms`, `x`, `y`,
`overlay_frame`), followed by the press and release. `detail.hit_test` and
`detail.moves` record both steps.

| Action | Human path (`targeted-input`) |
|---|---|
| `press`, `focus`, `toggle` | click the element |
| `select` | click the item labelled `--value` |
| `increment`, `decrement` | click the stepper's up or down arrow (fallback `no_stepper_arrow`) |
| `confirm`, `cancel` | click a text field that is not focused, then `return` / `escape` (fallback `not_focused` for other elements) |
| `set-value` | on a text field: click unless focused, `cmd+a` (when the selection does not then cover the whole text: `cmd+down` and one `delete` per character; on `flutter`, where a posted `cmd+a` does not select, `cmd+down` then `cmd+shift+up`), type the value, read it back (`value_rejected` when it differs); `detail.cleared_by` says which; other elements fall back (`not_text_field`) |
| `scroll-into-view` | wheel events over the enclosing scroll area until the element is inside it, at most 12 times (`scroll_did_not_reach`) |
| `type-text` | click the field unless focused, then key events; `AXSelectedText` is not used |
| `replace-text` | the range is selected through accessibility (no human path for that), then key events; reported as `input_path: semantic` with `fallback_reason: selection_by_accessibility`; with `--no-fallback` it fails `human_path_unavailable` (`cause: selection_is_semantic`) before anything is sent |
| `hover` | `partial`: sends targeted `mouseMoved` (and public `mouseEntered` on unmodified hover) without moving the real pointer, and records `detail.hover_observation` (`dispatched_moves`, `mouse_entered_sent`, `ax_changed`, `tooltip_or_help_observed`, `real_pointer_moved`); on macOS inactive Flutter windows, `NSTrackingArea`/tooltips still follow the real pointer (`reason: tracking_areas_need_real_pointer`) |
| `show-menu` | no human path: semantic, with `semantic_fallback` |

An action that falls back draws an orange `AX` ring at the element.
`detail.input_source` records the keyboard input source while keys were
sent (`id`, `kind`); events go out as key codes and Unicode text, so an
input method does not compose them.

The semantic path:

| Action | Input class | How |
|---|---|---|
| `press`, `confirm`, `cancel`, `show-menu`, `increment`, `decrement`, `scroll-into-view` | `semantic` | the AX action (`AXPress`, ..., `AXScrollToVisible`) when the element lists it |
| `focus`, `set-value` | `semantic` | setting `AXFocused` / `AXValue` (then read back: `verification.verdict: verified`); `set-value` on `flutter` fails `unsupported` (`reason: ax_value_not_app_state`), because Flutter shows the value in AX without passing it to the app: use the human path |
| `toggle` | `semantic` | `AXPress` on a checkbox, radio button or switch |
| `select` | `semantic` | the descendant labelled `--value` gets `AXSelected` (rows, outline items) or `AXPress` (tabs, radio buttons) |
| `raise` | unsupported | background operation keeps the target window in place |
| `type-text` | `targeted-input` | `AXFocused` unless already focused; then the text inserted at the cursor (`AXSelectedText`, read back) when the element allows it and the toolkit passes AX text to the app (not `flutter`), else keyboard events, 40 ms apart; `verified` only when the element's value changed and now contains the text |
| `key` | `targeted-input` | keyboard events (US key codes for ASCII, Unicode text for the rest) from a private event source, posted to the app's process only (`CGEventPostToPid`) |
| `select-text` | `semantic` | the range found by context (see "Text ranges") set as `AXSelectedTextRange` after `AXFocused`, then read back (`AXSelectedTextRange` and `AXSelectedText`) |
| `replace-text` | `targeted-input` | `select-text`, then the replacement written to `AXSelectedText` (semantic) or typed as keyboard events (human); then `AXValue` must equal the expected text. Not on `flutter` (`ax_selection_not_app_state`) |
| `click`, `double-click`, `right-click`, `drag`, `scroll` | `targeted-input`, point | AppKit pointer events addressed to the target window (`NSEvent` with the window number, converted to a CGEvent) and posted to the app's process only; at the element's centre or at a screenshot point |
| `hover` | `partial`, point | pointer moves to the window (see above) |

Input is posted to the target process. Pointer events give AppKit a location of (x from the window's
left edge, main display height − y from the window's top edge); this
encoding is not documented by Apple, so an OS update can break it. A scroll
is a pointer event turned into a continuous scroll-wheel event (`dy > 0`
scrolls down), split into chunks of at most 120 points. A drag is a press,
intermediate drag events about one pointer frame (16 ms) apart, as the drawn
pointer moves, and a release. The default duration is 150 ms. macOS pointer
actions accept a JSON `value` with `modifiers` (an array of modifier names)
and `duration_ms` (16–5000 ms). Unknown fields, unknown modifiers and values
outside that range fail before input. The overlay uses the same duration.
`key` chords and pointer modifiers accept `ShiftLeft`/`ShiftRight`,
`CtrlLeft`/`CtrlRight`, `CmdLeft`/`CmdRight` and `OptionLeft`/`OptionRight`.
An unspecified side uses the left key. Modifier `flagsChanged` events
include both general and side bits, bracket the input, and are released
on failure. Event detail records sender flags; this is not receiver proof.
For modified Flutter `drag` and `hover`, normal completion retains the
modifiers for 80 ms after the final pointer event, then releases them.
`modifier_release_wait_ms` and `modifier_release_wait_basis` disclose this
bounded settle, which is not an application receipt. Drag movement
deadlines and counts are unchanged. Errors use immediate guard cleanup;
an abandoned async caller leaves the bounded AX job responsible for release.
Hover approaches and the single destination move occur after modifier
presses, so a zero-distance hover still sends exactly one held-modifier move.
Inactive tracking areas remain partial; no real cursor, focus or covering
window change is introduced.

Toolkits that ignore input while their app is inactive (`flutter`,
`electron`) get synthetic activation while their app is not frontmost: an
`appKitDefined` application-activated event addressed to the window so the app
believes it is active while the frontmost app and keyboard focus stay with the
owner. For `flutter`, background left-mouse pointer actions (`click`,
`double-click`, `drag`) use `clickCount = 0` (bypassing AppKit's window-ordering
and first-mouse-swallowing branches without a priming press or Z-order
elevation), while `right-click` sends `clickCount = 1` (which does not raise the
window). Synthetic activation is sent once and held steady across consecutive
background `flutter` actions instead of toggling active and inactive on every
click, then deactivated once immediately on user intervention (including
during a batch pause, if not frontmost) or synchronously at `cleanup` (if still
pending and not frontmost, never duplicated after an earlier deactivation). `electron` still brackets each background
action with activation and deactivation. An app that is frontmost when the
action starts is already active and gets neither event
(`detail.synthetic_activation: false`): a synthetic deactivation would leave it
believing it is inactive while in front, so its text cursor goes out and its
next click only keys the window.
For background `appkit` and `chromium` left-mouse actions (`click`,
`double-click`, `drag`) that require `clickCount >= 1`, the adapter brackets
delivery with an immediate process-local activation/deactivation pair (and
resets key-window state inside the double-click gap; `appKitDefined` events are
never mixed into `detail.events`, while `detail.synthetic_activation` is `true`
and `deactivation_wait_limit_ms` is `0`) so AppKit does not order the
background window above the owner's frontmost window.
Unconfirmed per-action activation waits 300 ms before deactivation; steady
`flutter` sessions do not deactivate between actions. When `act` is called
with `--expect` or `--require-effect`, the daemon sets `observe_effect: false`
on `ActRequest` so the adapter skips redundant internal window-digest polling;
**exception (`synthetic && !steady`)**: non-steady synthetic activation (such
as background `electron`) still runs the bounded window-digest wait even when
`observe_effect` is `false`, because it must wait until the target processes
the input before sending synthetic deactivation. Confirmed text delivery
when the action sent a new synthetic activation is reported as
`detail.activation_acknowledged: true`; when no new synthetic activation was
sent (already frontmost, or reusing an already-held steady `flutter`
activation), the field is absent. Text typed as keys into `flutter` and
`electron` keeps its 40 ms pause between keys whether or not the app is
frontmost.
A click on a window that does not take the first mouse click (a frontmost
non-key `flutter` window, or an `electron` app that is not frontmost) only makes
it key: the adapter sends that click first and reports `detail.keying_click`.

A macOS batch (`act_batch`) checks every entry (the action table, values,
pointer options and key chords) before the first input, then checks the
process, occlusion and pause once (an app that quit or a pid reused since
is refused with `action_dispatched: false`), sends each entry through the same paths
as `act` with every event still gated, so a person's input stops the batch
at once and releases what it holds, and watches for a person during each
`wait` (every 25 ms). A pointer entry does not wait up to 300 ms for the
window's accessibility tree to change the way a single `act` does, unless
the entry uses per-action synthetic activation (`electron` while not
frontmost): then it keeps that wait and the batch runs slower. Steady
background `flutter` entries do not deactivate between entries and skip that
300 ms wait in a batch. After the last entry (and after a mid-batch error if
any input already dispatched and no person intervened) it waits `FOCUS_SETTLE`
once, looks for a person's input once (an `after_action` stop is reported as
`partial_action` with every entry counted) and runs the focus, Z-order and
input guard once over all entries; global input events count only when the
watch covers every action in the batch.
The batch's `detail` holds that `guard`; the entries' details hold no
guard and no effect timing. A pause takes as long as asked; an entry takes
its own time on top (a click about 60 ms, plus the drawn pointer's travel
when it moves to another point).

macOS double-click sends two down/up pairs, creating each event immediately
before posting it: click counts 1 and 2 for frontmost apps, `appkit`,
`chromium` and `electron`, and `clickCount = 0` with no priming extra down for
background `flutter` (so AppKit neither swallows the first mouse down nor
orders the background window forward). Each press lasts 30 ms; the
release-to-next-press pause is 80 ms, capped at half of
`NSEvent.doubleClickInterval`. Background `appkit` and `chromium` double-clicks
reset key-window activation inside that 80 ms gap without recording internal
`appKitDefined` events in `detail.events` (default human input records the
approach `mouseMoved` event(s) plus the 4 button events — 5+ pointer events
total, or the 4 button events when there is no approach). This leaves processing time between
clicks for gesture recognizers with a minimum-time timer. Single-click and text
input timing are unchanged. Event delivery alone does not prove that an
application ran its double-click callback; verify the resulting app state.
For frontmost non-key `flutter` and `electron`, the `first_click_keys_window`
target trait selects first-mouse priming (posting the first down twice without
an intervening wait or release). Background `flutter` (using `clickCount = 0`)
and targets without that requirement, including AppKit, receive exactly two
down/up pairs: a standard button must execute twice. Unconditional priming can
consume one of its executions.
Primed targets can otherwise delay the first pair and repost it with the
second down, collapsing the receiver's interval. Their native observers see
the extra down; verify the resulting app state as well as event delivery.
Flutter may expose `AXExpanded: false` for both collapsed and expanded
widgets, including controls with no expansion state. The Flutter content area omits
`expanded` and `collapsed`, preserving the raw bit in `platform.ax_expanded`
and setting `platform.expanded_state_reliable: false`. AppKit states are
unchanged, including native controls and menu-bar states in Flutter apps.
Verify expansion through child visibility or app-owned pixels.

Flutter's hit test can return an unnamed, whole-view `AXStaticText` over
a popup item. Only a blank AXValue on that full-view result within the same native window is
treated as `unresolved` with reason `flutter_full_view_hit`. Named covers,
text-valued covers, modal covers, smaller covers and covers in another native
window remain `covered`. The target must still occur in a bounded fresh walk
of that window; missing targets or an uncertain walk cannot use the exception.
An unresolved hit is not proof of the intended target; check the result
with `--expect` or receiver evidence.

Modifier tracking adds a key only after its event is created and posted.
Failures release only keys posted by this operation and restore the prior
thread modifier state even if release creation fails. A partial send or
release failure remains `action_dispatched: true`, `phase: partial_action`.
Right Control uses `NX_DEVICERCTLKEYMASK` (`0x2000`) from `IOLLEvent.h`;
receiver tests distinguish physical and logical sides.
Flutter's macOS decoder in the checked [3.35.7 source](https://github.com/flutter/flutter/blob/3.35.7/engine/src/flutter/shell/platform/darwin/macos/framework/Source/KeyCodeMap_Internal.h)
and [3.47.2 source](https://github.com/flutter/flutter/blob/3.47.2/engine/src/flutter/shell/platform/darwin/macos/framework/Source/KeyCodeMap_Internal.h)
reads a separate `0x200` right-Control bit. Only an identified Flutter
target receives this alias alongside the unchanged SDK `0x2000` bit.
AppKit and other toolkits receive SDK flags alone. A scoped encoder restores
the previous toolkit policy on success and error; metadata declares this
policy, and event flags record its result. In the checked macOS SDK,
`0x200` does not overlap the device, device-independent or reserved event
flags; the noncoalesced bit is `0x100`. This does not establish behavior of
unexamined custom engine decoders or future SDK flag assignments.

A nonempty or unavailable AXValue may conservatively refuse a visible
Flutter menu ref. The adapter never retries it as a point. An explicit
point requires a new internal shot and caller confirmation of the same
window, content region and covering state. A hidden modal target is never
used as a point fallback.

An event record has at most 256 entries. When necessary it preserves the
first 223 and latest 32 events plus an `eventsTruncated` marker with the
omitted count and the first omitted event time. The tail includes final
button and modifier releases; omitted events are not reported as zero.

Double-click does not prepend a keying click, which could otherwise become
part of the double-click and leave an extra single-click gesture.
Double-click is sent without bringing the target window forward. Controls
that accept double-click only in a key window may not handle it; use
`--expect` to verify the intended effect. If an element exposes an
accessibility action for opening or pressing, use that semantic action.
Adding an activation event to native double-click delivery can order a
window forward even while the foreground application remains unchanged,
so it is not a background-safe fallback.

### Text ranges

`select-text` and `replace-text` take `--value` as a JSON object of
strings: `text` (what to select; empty puts the caret between the
context), `prefix` and `suffix` (what stands right before and after it),
and for `replace-text` only, `with` (the replacement, line breaks `\n`;
`\r\n` and `\r` become `\n`). Unknown keys, a missing `with`, or nothing to
find fail `invalid_args`. The field's text must contain
`prefix + text + suffix` exactly once (overlapping places count), or the
action fails `adapter_failed` before the field is selected, with
`reason: no_match` or `ambiguous_match` (`details.matches`). Ranges are
UTF-16 code units (`detail.range_utf16`), the unit of AX and DOM ranges.

Further refusals, all before any text goes in (`action_dispatched: false`):
`secure_field` (a password field is not read), `selection_unsupported`,
`newline_in_single_line` (Return or Enter would submit a single-line
field), `tab_moves_focus` (a Tab key on the human path), `not_focused`,
`splits_character` (a range end inside an emoji sequence or a composed
character), `text_changed` (web: the text changed between reading and
selecting), and `selection_not_applied` (the app did not report exactly
that text as selected). An old reference fails `stale_ref`.

After `replace-text` the field's whole text must equal the text with the
range replaced; the action is then `verified` (`value_read_back`). While the
text keeps changing the check waits up to 10 seconds. Otherwise it fails
`adapter_failed` with `reason: text_not_verified`, `action_dispatched: true`,
`retry: observe_only` and `value_unchanged`; the text is never sent a second
time. The clipboard is not used. Results and errors never carry the field's
text or the requested text, and key events (whose codes spell the text) are
left out of `detail`. `detail` has `selection` (`accessibility_range`,
`input_selection` or `dom_range`), `range_utf16` (`start`, `length`),
`verified`, `read_back: matched`, `timing_ms` (`select`, and for a
replacement `input` and `verify`) and, for a replacement, `text_delivery`
(`AXSelectedText`, `keyboard`, `Input.insertText` or `execCommand_delete`).
On macOS every action also adds `guard`, a covered window adds `stale`,
keyboard delivery adds `input_source` and `synthetic_activation`, and an
`AXSelectedText` write that returned an AX error code adds `ax_error` (the
write may still have been applied in part, so the field is verified anyway;
a `text_not_verified` error carries the same `details.ax_error`). Setting the
range and writing `AXSelectedText` are admitted like posted keys: a person's
input stops them (`user_intervention`), and after the focus or selection
changed the error says `action_dispatched: true`.

The web text of a `contenteditable` editor is its text nodes, with `\n` for
a `<br>` and between blocks; a `<br>` that only holds open an otherwise
filled line adds nothing.

A non-empty `type-text` whose changed field value cannot be confirmed returns
`adapter_failed` with `reason: text_not_verified` and `action_dispatched: true`.
A confirmed keyboard insertion includes `dispatch_started_at_unix_ms`,
`value_observed_at_unix_ms`, and `effect_latency_ms` in its detail.

A minimized window returns `adapter_failed` with reason `window_minimized`.
Before any element action, the shared gate checks the element's own
`AXWindow` (or the element itself for `AXWindow`), not just the session's
representative window. Descendant selection checks the resolved item too.
If `AXWindow` is absent, ownership follows up to 16 `AXParent` links. An
application-owned unwindowed element, such as a menu item, checks every
application window. Unresolved ownership fails with `not_in_window` before
dispatch. Accessibility setup, recovery and restoration use the selected
window as their minimization scope when the session has a window selector,
even though `AXEnhancedUserInterface` and `AXManualAccessibility` are written
on the application object. A minimized sibling alone does not block these
operations. Without a selector the session covers all application windows,
so any minimized member blocks application-wide setup/recovery/observation.

Snapshot without a `window` selector is atomic with respect to this policy:
if any window in `AXWindows` is minimized, the whole snapshot fails before
walking content, even when a node/depth budget would have skipped that
window. No partial tree is returned with minimized windows silently omitted.
An explicitly selected normal window remains readable independently of a
minimized sibling. `window` checks the selected/representative window;
`fingerprint` checks each window or element it actually reads, including
the focused element and an explicitly requested element. Window-scoped
fingerprints omit a focused element belonging to another window. A minimization
refusal propagates as an error, never as a successful unreadable digest.
Preparation failures quit only the instance started by that prepare;
attached processes remain running.

The accessibility mode attributes enable the toolkit's semantic tree; they
are not `AXMinimized` writes, window ordering or activation requests. Their
names/behavior are not a documented Apple window-preservation guarantee.
No restore/raise side effect was found in the inspected Flutter, Chromium
and Electron handlers. Native application behavior still needs separate
validation; a confirmed toolkit-specific side effect must be refused at
that boundary rather than treating all minimized siblings as unsafe.

macOS reports a fully covered app as hidden
(`NSApplicationDidChangeOcclusionStateNotification`), and a Flutter app then
stops scheduling frames, which also freezes its AX tree. When the computed
visible area is zero, the adapter asks the app for a frame
(`SchedulerBinding.scheduleFrame` over the Dart VM service) and accepts only a
`Flutter.Frame` event of the target's isolate whose `startTime` is not before
the request; views of several isolates leave the target's unknown. If none
comes within 300 ms, it posts the synthetic activation, on which the engine
resumes a window that is ordered in, and asks once more. The activation is
held like the one of an action and withdrawn at cleanup; the window is not
moved or ordered. Without a VM service, snapshots switch the AX attributes off
and on and accept a tree only if the attributes read back as off, the tree was
then empty and it filled after they read back as on. The result is
`drawn_frame` in the notes and in `detail`; without it the adapter records
`observation_stale` with `unproven`. Actions are proven after the input was
sent. A visible window is neither asked for frames nor activated.
With a VM service every Flutter snapshot is compared with
`ext.flutter.debugDumpSemanticsTreeInTraversalOrder`, read before and after the
tree: a lasting label missing from the tree, or a text the app does not hold,
makes the observation stale (`accessibility_tree_differs`), and a text field
keeps its value only if it equals the app's to the character (otherwise
`platform.value_reliable: false`, `platform.ax_value`). Lasting text fields that
the tree lacks are counted in `platform.text_fields_missing` on the group around
the content; a condition that such a field could meet stays unverified. After the adapter set
`AXFocused` on a field of a background Flutter window, it withdraws the held
activation until the app's `AXFrontmost` is false and posts it again: the
resignation drops the AutoFill offer that AppKit would show about 300 ms later
in a child window, which orders the target window to the front. Targeted actions send their sequence once under the toolkit's existing
activation policy. Background Flutter double-clicks send two `clickCount = 0`
down/up pairs without a priming extra down or a prepended keying click.
A static AX result or repeated capture does not establish a successful action.

The window number for pointer events, the covering-window check and the
screenshot comes from the AX window element itself
(`_AXUIElementGetWindow`); matching the AX frame against the window list
(within 2 points) is only the fallback, which can miss a window while it
moves. Screenshot points with an AX window ID follow the same window
across display moves. A resize or a missing window invalidates the point.

Each action is guarded: before and after it the adapter reads the frontmost
app (`lsappinfo front`), the app with the keyboard focus (system-wide
`AXFocusedApplication`), the target window's layer-0 Z-order relative to the
owner's frontmost app windows (`CGWindowListCopyWindowInfo`), the pointer
position, and the number of input events this process put into the session
event stream (a listen-only event tap). They are reported in `detail.guard`
and `verification.global_input_events`. If the frontmost app or the keyboard
focus moved to the target, the action fails `adapter_failed` with
`reason: focus_disturbed`; if any layer-0 window of the target app present both
before and after the action rose above any frontmost-app window that was above
it before while `frontmost` stayed unchanged (including secondary windows in
sessions without a window selector and multi-monitor windows), with
`reason: window_raised` (`details.guard.window_order`,
`details.guard.window_raised: true`); if any input event reached the global
stream, with `reason: global_input_leaked`; if the pointer moved more than 1
point while the tap saw no pointer event from anyone else
(`owner_pointer_events: 0`), with `reason: pointer_disturbed` (the evidence
is in `details.guard`). Without the event tap (it needs Accessibility; keyboard
events also need Input Monitoring) `global_input_events` is null.
`detail.guard.input_watch` says what the tap watches (`mouse_and_keyboard`
or `mouse`) and `input_watch_covers_op` whether that covers the action: a
mouse-only tap does not cover `type-text` and `key`, and for them
`global_input_events` is null rather than 0.

A semantic action the element does not offer fails `adapter_failed` with
`reason: not_supported_by_element` and `details.actions`; it never falls
back to input events. A point
outside the window fails with `point_outside_window`, a minimized window
with `window_minimized`, a window the window server does not list with
`window_not_found`, and a point whose screenshot window changed size with
`stale_ref` (`window_moved`). A pointer point is the window-relative point
in points; the event carries it with the window number, and AppKit gives
the target window that point as `locationInWindow` wherever the window is
(measured on displays at negative x, at x ≥ the main width and off every
display). When the point, as `window origin + point`, lies on no display
and the toolkit pauses when occluded (Flutter), nothing is sent: `adapter_failed` with `reason:
"offscreen_target"` and `at`, `global`, `window`, `displays`,
`hint`. Other toolkits are sent the event and `detail.on_display` is
`false`.

Cleanup `restored` lists `{kind: "ax_attribute", name, value,
original_known, ok, now}` for each ladder attribute (`ok` compares the value
read back when it can be read; `original_known: false` means the original
value could not be read and `false` was written) and, whenever a synthetic
activation is still pending restore (not already deactivated on user
intervention or per-action drop), `{kind: "synthetic_activation", activations,
state, ok}`: synthetic deactivation runs synchronously without queueing behind
the AX thread so it completes before `cleanup` returns even under short
timeouts (`state` is `"inactive"` after deactivation is sent, or `"frontmost"`
when the app is frontmost at cleanup and none is sent). When the AX thread does
not answer in time while restoring AX attributes, an entry
`{kind: "ax_attribute", ok: false, error}` stands for that group.

Other failures: `not_editable`, `value_rejected`,
`not_toggleable`, `no_such_option` (`details.options`), `not_in_window`,
`no_frame`; AX timeouts are `timeout` with `reason: app_not_responding`.

Observation is accessibility-first: `snapshot`, `window` and `fingerprint`
never request screen pixels. A macOS `shot` first discovers an app-owned
capture capability from a trusted target hint (`capture_endpoint`, optional
`capture_target`) or advertised process arguments/debug service-info files.
The loopback protocol handshake verifies the target PID. No app or runtime
name chooses the route.

CDP uses an exact page target and `Page.captureScreenshot` from the renderer
surface. VM service first requests `_flutter.screenshot` for a unique engine
view. If that surface is unavailable or the method is missing, an advertised
inspector screenshot extension can paint a render subtree using disposable
object references. The result identifies and discloses this internal path.
Missing/ambiguous targets, a PID mismatch, an internal error or a timeout
fail without trying system capture.
No arbitrary Dart/JavaScript evaluation, window activation or frame-resumption
mutation is part of capture discovery.

App-owned PNGs carry `capture` metadata: source, target/process identity,
`system_recording_indicator: false`, and `coordinate_space: renderer`.
For a single Flutter window, a complete engine view or a screenshot of the
inspector's root widget can be mapped to the window's unique direct content
group. Native window ID and content geometry must agree before and after
capture, and both image dimensions must share one scale. Such images use
`coordinate_space: window` and carry the window frame, content `region`
(including the title-bar offset) and `scale`, enabling `--at`. Inspector
subtrees, CDP images, mismatched aspect ratios and ambiguous native windows
keep renderer coordinates with no mapping. Element cropping remains
unavailable. The web adapter keeps its own CDP viewport coordinates.
A native session with several windows must name an explicit renderer ID;
otherwise renderer/window association is refused. A shot of a covered Flutter
window is taken after a proven frame; without one it carries
`observation_stale`.

Without an available advertised internal pixel capability, the default shot
fails `unsupported` / `pixels_unavailable`; AX observation remains available.
An endpoint that exists but fails is not the same as an absent capability.
`shot --allow-system-capture` explicitly permits ScreenCaptureKit pixels
only when no app-owned pixels are available. The result and PNG metadata
identify `operating_system`, window coordinates, and a menu-bar recording
indicator notice; `screen_recording_indicator` is also a top-level warning.
The OS permission is checked only for that route. Permission prompts are
never opened by qracer. A system capture error includes the indicator notice
and `system_capture_attempted: true`.

The first permitted system shot starts a session-owned window stream lazily.
Later permitted shots reuse that stream; window ID, pixel size or scale changes
update its filter and configuration without stopping it. No default or internal
capture starts a stream. Cleanup and adapter drop stop it and remove its output;
target termination removes the output on the stop notification. Capture failures
release the stream and return the original error. A later explicit request may
start a new stream. The indicator can stay on while the stream exists.
macOS also attaches a small sharing-status window (`NSLocalWindowSharingWindow`)
to the target app while sharing is active; stream cleanup removes that window.
Only complete sample buffers replace the cached frame. If no new frame arrives
within the short refresh wait, the last frame carries `stale: true`,
`reason: stream_frame_unchanged` and `age_ms`; a fully black image carries
`reason: black_frame`. These are diagnostics, not proof of a stalled app.
`capture_stream` notes report starts, received frame count and age.


There is no `screencapture` fallback or automatic system retry. AX-less system
capture is limited to exactly one on-screen window of the target PID, with
no ambiguous selector substitution. Hidden/minimized or ambiguous windows
are refused. System pixels retain the original crop/scale/window-ID and
separate annotation behavior. Every shot reports `unchanged_since` when its
PNG digest matches the previous shot; equal pixels do not prove freshness.

Virtual cursor (enabled by default): `prepare` starts a helper process
(`qracer daemon cursor-overlay`). Each mark names the target process,
window ID and window-local point. The nonactivating, click-through panels
are placed directly above that window at normal window level, beneath
covering windows. They follow its current bounds and hide when the target
is missing or offscreen. Drawing is clipped to that window's bounds.
The embedded purple rounded arrow stays visible from preparation until cleanup.
Its 32×31 pt frame has a tip at (7.5, 6.0) pt; that tip is placed at the action
point even when the image frame is clipped at a window edge. Transparent
panels enclose fractional image bounds on integer coordinates; image and
ripple offsets retain the fractional part so window rounding cannot move
the tip or ripple center.
Spatial element actions and coordinate actions share one position resolver.
Travel eases along a straight line in 90–280 ms depending on distance, with
up to 16 ms of scheduling allowance before dispatch; key-only actions leave
the pointer in place. Drag display follows the existing 150 ms gesture.
The purple (#7466DA) ripple is centered on the action point, grows from
14 to 32 pt in diameter with a 1.25 pt outline, and expires after 380 ms.
Idle display has no frame timer. AX
notifications track window movement, resizing and minimization; workspace
notifications and application state track hiding, showing and termination.
Geometry comes from the watched AX window, because its move notification can
precede the window server's bounds update. Native run-loop activity also
revalidates on-screen visibility before sleeping; unchanged display state
is not repainted. No polling or idle frame timer is used. Automatic AppKit
ordering animations are disabled for both panels.
Relative ordering across processes is not trusted as the sole cover check.
At native events and before spatial actions, on-screen window metadata above
the target is checked against the clipped arrow and active ripple bounds.
If any real window overlaps either region, both panels are hidden rather
than risk drawing above it. Other qracer cursor helpers are excluded.
Key-only actions refresh this check without moving or adding a click.
The check uses conservative window bounds, including transparent regions,
at application window levels 0–25; system cursor surfaces are excluded.
A window moved without activation or a target AX notification may not be
noticed until another native event or the next supported action; no idle
polling timer is used.
Display commands use atomic, nonblocking pipe writes. A full or broken pipe
disables the helper and kills it immediately; a separate waiting thread
reaps it so neither pipe capacity nor helper exit delays action dispatch.
`cursor_overlay_in_recordings` selects the panels sharing request; support
for excluding windows from capture depends on macOS and must be verified
in the capture path used. Target-only screenshots do not include separate
pointer panels. `annotate_shots` writes a separate annotated target PNG.
Apple documents `NSWindowSharingNone` as a legacy constant that is no
longer used, so this hint cannot guarantee exclusion from external screen
recordings. A recorder must select or exclude the separate pointer windows
in its own content filter.

Permissions: the adapter needs Accessibility for snapshots and actions.
Only explicitly permitted OS screenshots need Screen Recording; app-owned
pixels do not. Grant permissions in System Settings > Privacy & Security
to the app that runs qracer (the terminal or the app that started it).
qracer never opens the prompt or System Settings. Missing Accessibility
is reflected in the capability table. A missing permission fails
`permission_denied` with `details.permission` (`accessibility` or
`screen_recording`), `details.executable` and `details.settings`;
`permission_details` retains the same diagnostic for an explicitly
requested OS capture. After granting, restart the daemon
(`qracer daemon stop`).

Not verified yet: Chromium Embedded Framework apps and macOS 14/15.
Electron and Flutter were checked with small probe apps only.

Tests: the live tests (`crates/qracer-adapter-macos/tests/live.rs`,
`crates/qracer/tests/macos.rs`) launch a small AppKit app
(`tests/fixtures/macos/fixture-app.rs`, built as a cargo example and
wrapped into an agent `.app` that never activates and stays behind other
windows), drive it with background clicks, double and right clicks, a
drag, a scroll, keyboard and Korean text input and AX actions, check after
each one that no input event reached the global stream and the pointer did
not move, check that the frontmost app does not change, and quit it. They
run only with `QRACER_MACOS_TESTS=1`; otherwise each prints `SKIPPED`. The
resource observation (snapshot and shot many times on one daemon, printing
resident memory, Mach ports and threads) also needs `QRACER_MACOS_SOAK=1`
(`QRACER_MACOS_SOAK_ROUNDS`, default 200). `cargo test --test <name>` does
not build examples: run a plain `cargo test -p <package>` once, or
`cargo build -p <package> --example <name>`.

```sh
QRACER_MACOS_TESTS=1 cargo test -j 4 -p qracer-adapter-macos
QRACER_MACOS_TESTS=1 cargo test -j 4 -p qracer --test macos
QRACER_MACOS_TESTS=1 QRACER_MACOS_SOAK=1 cargo test -j 4 -p qracer --test macos repeated -- --nocapture
```

## Windows adapter

Kind `windows` (crate `qracer-adapter-windows`). It is built into the
Windows binary only, so `--adapter windows` works without registration;
`[adapters.<name>] kind = "windows"` gives it other settings. It needs an
interactive desktop: a signed-in, unlocked session at the console or over
Remote Desktop. From a service, an SSH session or with the secure desktop
or lock screen in front, `prepare` fails `permission_denied` with `reason`
`no_interactive_desktop` or `secure_desktop`.

```sh
qracer prepare --adapter windows --target pid=4242                                   # attach by pid
qracer prepare --adapter windows --target 'exe=C:\Windows\System32\notepad.exe'      # attach to the one running copy
qracer prepare --adapter windows --target 'window=Untitled - Notepad'                # attach by window title (or window=0x1A2B handle)
qracer prepare --adapter windows --target '{"exe": "C:\\Tools\\app.exe", "launch": true, "args": ["--profile", "test"]}'
```

`--target` takes `pid=` or `exe=<absolute .exe path>`, with optional
`launch=true` (only with `exe=`), `window=<title or 0x handle>` and, in a
JSON object, `args` (an array, passed only to a launched program and
quoted for `CommandLineToArgvW`, no shell). `window=` alone selects the
process of that window. Attaching by `exe=` needs one running copy (the
one with a visible window if several run; else `invalid_args`, `reason:
ambiguous_target`, `details.pids`).

| Key | Default | Meaning |
|---|---|---|
| `timeout_ms` | 15000 | limit for each act, screenshot and probe on the UIA thread |
| `uia_connection_timeout_ms` | 2000 | `IUIAutomation2` connection timeout |
| `uia_transaction_timeout_ms` | 5000 | `IUIAutomation2` transaction timeout (one UIA call); must be below `timeout_ms` |
| `snapshot_timeout_ms` | 10000 | time budget of one snapshot walk; past it the snapshot is `truncated` |
| `max_nodes`, `max_depth` | 5000, 64 | nodes and levels kept per snapshot before `truncated` |
| `launch_timeout_ms` | 20000 | time a launched program gets to show a window |
| `quit_timeout_ms` | 5000 | time a launched program gets to exit after `WM_CLOSE` on cleanup |

Launch: `CreateProcessW` with the window shown without activation
(`SW_SHOWNOACTIVATE`) and no inherited handles; the program is not put in
a job. `cleanup` (also `daemon stop`) closes only programs qracer launched:
`WM_CLOSE` to their windows, then `TerminateProcess` after
`quit_timeout_ms`, each only while the pid still has the recorded creation
time. Attached programs keep running. A launched program is recorded in
`run/owned.json` (`group: false`) so the next daemon ends it if this one
dies. The daemon has no console, so a console program it launches gets a
console window of its own, which Windows may bring to the front (the
`SW_SHOWNOACTIVATE` request is not always honoured for it); launch GUI
programs, or attach to a console program started otherwise.

Process identity: pid and creation time (`GetProcessTimes`). When the
process exited or the pid now belongs to another process, requests fail
`stale_ref` with `reason: target_exited`; a closed `window=` window fails
with `window_gone`. An element that left the UI fails `stale_ref` with
`element_gone`, a ref of an older snapshot with `old_generation`.

UIA thread: each session has its own thread (`qracer-uia`) in the
multithreaded apartment (`CoInitializeEx(COINIT_MULTITHREADED)`,
per-monitor DPI aware), fed by a queue. It owns the `CUIAutomation8` (else
`CUIAutomation`) object, the control-view condition, the cache request and
the elements of the latest snapshot, and owns no window. Cleanup closes
the queue; the thread releases its objects and calls `CoUninitialize`.
Every job has a limit on the async side; a job past its limit (a program
that hangs inside a UIA call) marks the session abnormal: further requests
fail `adapter_failed` with `reason: uia_thread_blocked`, and the thread is
left to return on its own. While four such threads are still blocked, new
windows sessions are refused (`too_many_blocked_threads`); no thread is
started beyond that.

Integrity: a target at a higher integrity level than qracer (an elevated
program while qracer is not) is refused with `permission_denied`, `reason:
higher_integrity`, since UIPI blocks UIA and input to it; a process that
cannot be opened gives `process_not_accessible`.

Snapshot: the selected window, or the program's visible top-level windows
that have an area (a pseudo console window is 0x0 and skipped; one: that
window is the root; several: under a node `application`),
walked with the control-view walker and one cache request per level
(`FindAllBuildCache`). Control types map to qracer roles (`Button` →
`button`, `Edit` → `textbox`, `Text` → `text`, `CheckBox` → `checkbox`,
`ComboBox` → `combobox`, `ListItem` → `listitem`, `Slider` → `slider`, ...).
Name is the UIA name, else the AutomationId; value is the Value or
RangeValue pattern's value; states come from enabled, focus, selection,
toggle and expand state, offscreen and read-only. Each node's `platform`
holds `control_type`, `automation_id`, `class_name` and the supported
`patterns`, and `needs_foreground` (`["press"]`) on a classic Win32 push
button (below). Limits set `truncated` and `notes[].truncated`.

| Action | Input class | How |
|---|---|---|
| `press` | `semantic`; needs foreground on a classic Win32 button | Invoke pattern |
| `toggle` | `semantic` | Toggle pattern |
| `select` | `semantic` | the descendant named `--value` that has SelectionItem gets `Select` |
| `show-menu` | `semantic` | ExpandCollapse pattern, `Expand` |
| `set-value` | `semantic` | Value pattern, else RangeValue (a number) |
| `increment`, `decrement` | `semantic` | RangeValue pattern, by its small change |
| `scroll-into-view` | `semantic` | ScrollItem pattern |
| `focus` | `semantic`, needs foreground | `SetFocus` (it activates the window) |
| `raise` | `semantic`, needs foreground | `SetForegroundWindow` on the element's window; refused by Windows → `foreground_refused` |
| `type-text`, `key` | `targeted-input` | `PostMessage` of `WM_CHAR` (and `WM_KEYDOWN`/`WM_KEYUP` for keys) to the element's own window |
| `click`, `double-click`, `right-click`, `drag`, `scroll` | `global-input`, needs foreground, `point: true` | brings the window forward, checks, then `SendInput` at the element's clickable point (else its centre) or a screenshot point; the cursor is put back |
| `hover` | — | `unsupported` (`unsupported_details.hover.reason: cursor_restored`) |
| `confirm`, `cancel` | — | `unsupported` (no UIA pattern) |
| `select-text`, `replace-text` | — | `unsupported` |

A pattern the element lacks fails `adapter_failed` with `reason:
not_supported_by_element` and `details.pattern`; it never falls back to
input. `select` takes the container (a list, combo
box or tab control) and `--value`, as on macOS and the web; no selectable
item of that name fails `no_such_option` with `details.options`. A
collapsed combo box's items are not in the tree (its list is a hidden
window), and then `details.hint` says to expand it: `show-menu` on the combo
box, a new snapshot, then `select --value` on the combo box or on the list
that holds the items; an empty or blank `--value` picks nothing. A list left open closes with `key Return` on the
combo box (`Escape` cancels the choice). Posted messages reach classic Win32 controls; WPF, UWP, WinUI and
browser windows mostly ignore them (the outcome's `detail.note` says so),
and an element without its own window (`NativeWindowHandle` 0) fails
`not_supported_by_element` with `pattern: window_handle`. `key` takes a
name (`Return`, `Tab`, `Space`, `Backspace`, `Escape`, `Home`, `End`,
arrows, `PageUp`, ...), one character, or `Shift+<key>`; `Ctrl`/`Alt`
chords are refused (`invalid_args`), since programs read modifiers from the
real keyboard. `focus_change_observed` compares the process of the
foreground window before and after each action; `foreground_switched` is
true only when the target became the foreground.

The foreground is measured when the UIA call returns and, while the target
is not in front, watched for 300 ms more: UIA Invoke is asynchronous (a
provider returns before the click is handled), so a window activated by
the click comes forward after the call. A switch seen then counts too (the
core's strict check fails it as `foreground_switched`); one later than that
is not seen. When the foreground changed, the outcome's `detail.foreground`
holds the step, the process and executable before and after, `on_return`,
`seen_after_return_ms`, the target, the input idle time,
ForegroundLockTimeout and `uia_auto_set_focus` (the adapter turns
`IUIAutomation2::AutoSetFocus` off; this is what was read back). Every
action whose foreground is watched takes up to 300 ms longer.

`press` on a classic Win32 push button (an element with a window of its
own, window class `Button` and the Invoke pattern; WPF and other windowless
buttons are not affected) activates the button's window. A Win32 checkbox,
radio button or group box is a `Button` window too but has no Invoke
pattern, so it carries no marker and `press` on it fails
`not_supported_by_element`. Two live runs saw the program come to the front after
`press` on its push button, though the program calls nothing that
activates or brings forward a window, so the same is expected of any
program with classic buttons. How is not confirmed: most likely the Win32
proxy's Invoke clicks the button (`BM_CLICK`) and the button takes the
focus as on a real click, which activates its top-level window, and
Windows lets that window come forward once the session has had no input
for longer than ForegroundLockTimeout. So under the strict policy it is
refused before anything is sent: `focus_required`, `reason:
activates_window`, `details.class_name` and `details.window`. With
`--allow-foreground` it runs and reports a switch. The node says so
beforehand (`platform.needs_foreground: ["press"]`). The capability table
cannot say it per element and keeps `press` as not needing the foreground.
Other actions on classic controls (`toggle` on a checkbox, which is a
`Button` too, `show-menu` on a combo box, ...) have not been shown to
switch the foreground: in the runs so far they came after a press. The
watch above reports them if they do.

Pointer actions are sent only when they can land on the target: before the
window is brought forward it must not be minimized, the point must be inside
it, and the owner must have left mouse and keyboard alone for 500 ms
(`GetLastInputInfo`); after `SetForegroundWindow` and a settle time (on the
async side), the target's window must be the foreground window and the
topmost one at every point where a button is pressed or released or the
wheel turns (for `drag` both ends, which must also lie inside the window). Otherwise `adapter_failed`, `details.clicked:
false`, `reason` `window_minimized`, `point_outside_window`, `user_active`
(`details.input_idle_ms`), `not_foreground` or `point_covered`. `SendInput`
that inserts fewer events than asked (UIPI, secure desktop) fails
`input_blocked`. The owner's idle time is checked again after the settle
time. Afterwards, also when a check after the settle refused the action,
the previous foreground window is asked to come back, and the cursor is put
back where it was when input was sent; a refusal carries `details.guard`
too; `detail.guard` reports
`cursor`, `cursor_restored`, `foreground_window`, `foreground_restored` and
`input_idle_ms_before`.

Window points: the window is the DWM frame in physical screen pixels (the
UIA thread is per-monitor DPI aware), so screenshots carry `scale: 1`,
`window` (the frame) and, with `--ref`, `region` (the element's rectangle
relative to the frame). `Adapter::window()` returns the session window's
frame; a point whose screenshot frame differs by more than one pixel fails
`stale_ref`, `reason: window_moved`. `drag` steps the cursor 8 times with the
left button held. `scroll` sends `--delta` points as wheel units (120 per 48
points, positive `dy` scrolls down) or `--pages n` of 0.9 window heights.

UIA failures: `element_gone` (`stale_ref`), `app_not_responding`
(`timeout`), `access_denied` (`permission_denied`), `element_disabled`,
`value_rejected`, `no_clickable_point` (`adapter_failed`), with
`details.hresult`.

Screenshot: the session's window (the `window=` window, else the first
visible window), or the element's window cropped to the element with
`--ref`, from a GDI DIB whose DCs and bitmaps are released by guards.

| Method | Covered window | Minimized | DirectX / composition content | Used |
|---|---|---|---|---|
| `PrintWindow(PW_RENDERFULLCONTENT)` | yes | no | usually; some windows give black | first |
| Screen crop (`BitBlt` from the screen) | no: shows what is on top | no | yes | when PrintWindow fails or is all black and no window of another process above it in z-order overlaps it |
| Windows Graphics Capture | yes | no | yes | not implemented |

`notes[].screenshot` records `method` (`print_window` or `screen_crop`),
the size, `dpi`, `scale` and why a method was passed over. A minimized
window fails `window_minimized`, a zero-size one `zero_size` (with
`details.remote_session`; the size is the DWM frame, else the window
rectangle when DWM reports an empty one), a black image
that cannot be replaced `black_image`, a DPI change during the capture
`dpi_changed`, an element outside its window `element_outside_window`.

Not verified yet: the pointer actions, the cursor and foreground
restore, `user_active`, window points and screenshot metadata were written
on macOS without a Windows toolchain: their platform-independent parts
(`policy.rs`) are unit-tested, the Windows-only code has not been compiled
for `x86_64-pc-windows-msvc` yet and needs a Windows host. Everything else
above was compiled for that target and unit-tested on macOS; the live tests
run on a Windows machine. Pointer actions, `raise`, `focus` and `press` on a
Win32 button are not run live with `--allow-foreground` (the tests never switch the
foreground or send global input; the click checks are unit-tested), nor are
WPF, UWP and browser windows.

Tests: the live tests (`crates/qracer-adapter-windows/tests/live.rs`,
`crates/qracer/tests/windows.rs`) launch a small Win32 program
(`tests/fixtures/windows/fixture-app.rs`, a cargo example shown without
activation behind other windows), check that the foreground window's
process does not change, and close it. They run only with
`QRACER_WINDOWS_TESTS=1` from an interactive desktop; otherwise each prints
`SKIPPED`. The resource observation (snapshot and shot many times, then
many short sessions, printing handles, GDI and USER objects, working set
and threads) also needs `QRACER_WINDOWS_SOAK=1`
(`QRACER_WINDOWS_SOAK_ROUNDS`, default 200).

```powershell
$env:QRACER_WINDOWS_TESTS = "1"
cargo test -j 4 -p qracer-adapter-windows
cargo test -j 4 -p qracer --test windows
$env:QRACER_WINDOWS_SOAK = "1"
cargo test -j 4 -p qracer-adapter-windows --test live repeated -- --nocapture
cargo test -j 4 -p qracer --test windows repeated -- --nocapture
```

## Evidence bundle

```
<evidence_root>/<session-id>/
  steps.jsonl         one fsynced line per step
  snapshots/0001.json {generation, truncated, taken_at, root}
  shots/0001.png
  shots/0001.annotated.png  (macOS with annotate_shots) the same shot with the pointer marked
  shots/0001.json     {id, width, height, scale, window?, region?, taken_at, generation, unchanged_since?, annotated?}
  summary.json        written when the session is cleaned up
  manifest.json       [{path, bytes, sha256}] of every other file
```

Step record: `seq, ts_start, ts_end, session, feature_id?, scene_id?,
target{adapter, identity?, version?}, op, request, producer?{version}, generation?,
result{returned, error?}, input_class?, foreground_switched?,
focus_change_observed?, condition?{expectation, met, generation},
verification?, shot?, target_profile?, restored?, detail?, artifacts[],
diagnostics?`. Ops: `prepare`, `snapshot`, `act`, `expect`
(re-observation of `act --expect`), `effect` (re-observation of
`act --require-effect`), `wait`, `shot`, `cleanup`. The `verification`
of an `act` step is the one the reply carries, the whole object
(`verdict`, `basis`, `effect`, `effect_basis`, `effect_window_ms`, ...), and
the reply's `seq` is the step's; its `expect` or `effect` step follows it.
The `detail` of an `act` step is the adapter's `detail` the reply
carries (how the input was delivered, for example). A
request sent by `qracer map run` keeps its scene step as `request.scene`
(`{id, step, dry_run?, fallback_of?, qracer?, run?, def?, steps?}`);
`qracer map promote` reads those records. The `prepare` step's `request.defaults` holds the settings the
CLI took from the command line or an allowed project `[prepare]`, with their
source.

`summary.json` keeps three statuses apart:

| Field | Values | Rule |
|---|---|---|
| `returned` | `all`, `partial`, `none` | all steps returned / some / none |
| `conditions` | `met`, `unmet`, `not_checked` | any unmet → unmet; some met → met; none checked → not_checked |
| `evidence` | `complete`, `partial`, `missing` | nothing missing / some artifacts missing / missing and none written |

`counts` has `steps, returned, unsupported (unsupported + permission_denied),
skipped (focus_required), failed (other errors), conditions_met,
conditions_unmet, artifacts`; `errors` counts failures per code; `missing`
lists `{item, reason}`. A failed snapshot or screenshot is listed as missing.

The SHA-256 manifest shows that files are unchanged since the bundle was
finalized. It does not prove that the content is true or that a verdict is
correct.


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

## Target-only recording source

In-process adapters may implement `Adapter::recording_source` returning an owned
`RecordingSource` with bounded `frame` and `close` operations. Frames carry PNG
bytes, source sequence, receipt age, status and optional window geometry/scale.
It does not call session `shot` or consume refs; the daemon owns encoding and
finalization. Original capture time and callback receipt time are separate;
protected intervals never admit frames captured before their end boundary.
The default is `unsupported`: VM, Windows and external executables
do not negotiate recording, and their request-per-process protocol is unchanged.
macOS uses an explicitly permitted single-window stream and web uses CDP
screencast. Capturing the desktop as a fallback is never supported.
