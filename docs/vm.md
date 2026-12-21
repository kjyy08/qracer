# VM guest input

The `vm` adapter connects to an **already running, dedicated test VM** through a local QEMU QMP Unix socket. It sends virtual mouse and keyboard hardware events to the guest. Windows and macOS guests can therefore handle hover, drag between applications and window activation through their ordinary input path. These guest effects require real guest verification; a successful QMP reply only confirms delivery to QEMU.

The adapter never creates a VM, installs an OS, connects over TCP/SSH, starts or resumes a guest, invokes a host input API, or captures the host desktop. Host support is Unix (macOS/Linux); Windows-host QMP transport is currently unavailable. QEMU 7.1 or later with PNG `screendump` support and an active absolute pointer is required. The first display with default input routing is used; multiple displays/seats are not supported.

## Explicit connection

Register the existing VM in the trusted user configuration, `$QRACER_HOME/config.toml`:

```toml
schema_version = 1

[adapters.test_guest]
kind = "vm"
socket = "/absolute/private/vm/qmp.sock"
uuid = "550e8400-e29b-41d4-a716-446655440000"
guest_os = "windows" # or "macos"; records the operator's declaration
timeout_ms = 2000
```

Use the VM's actual nonzero lowercase UUID. QMP must already be exposed by that local VM; this adapter does not change its configuration. The socket and its peer must belong to the current user. The immediate parent directory must be private (0700). The socket and every ancestor must not be symlinks; use the canonical absolute path, including on macOS where `/tmp` and `/var` are aliases. The socket must not be writable by other users. A failed check does not change permissions.

Project configuration may select the registered adapter name but cannot contain adapter settings. `--adapter vm` without user configuration fails. `prepare` also requires an explicit matching target:

```sh
qracer prepare --adapter test_guest --target vm=550e8400-e29b-41d4-a716-446655440000
qracer snapshot --session <ID>
qracer shot --session <ID>
qracer act --session <ID> --at s1:120,160 --op hover
qracer act --session <ID> --at s1:120,160 --to s1:700,400 --op drag
qracer act --session <ID> --at s1:700,40 --op click
qracer act --session <ID> --ref @1:e1 --op key --value Alt+Tab
qracer shot --session <ID>
qracer cleanup --session <ID>
```

`query-uuid`, the running state and the active absolute pointer are checked before observations and input. A connection is never silently reopened. One session per VM UUID is allowed within the daemon. This does not arbitrate other QMP clients or guest users: use a dedicated guest with no other controller, no host/guest clipboard synchronization, no shared personal files and no desktop integration that can forward guest shortcuts into the host.

## Observation and input limits

- `shot` captures the guest framebuffer through QMP, with `source: vm-qmp`, `coordinate_space: vm_guest_pixels`, and scale 1. It does not require host screen recording permission. Temporary images are deleted after each request.
- `snapshot` is `partial`: it exposes only a desktop root, `@<generation>:e1`, for keyboard actions. It does not invent an accessibility tree, window names, application states or success conditions. Do not treat a root-name expectation as proof of a guest application result.
- Pointer actions use the latest screenshot's pixels. Hover leaves the **guest** cursor in place. Drag holds the guest left button over the complete path, so the source and destination can belong to different guest apps. A changed display size rejects the old coordinates before sending input.
- Click the guest window's title or use `key Alt+Tab` to activate a window through guest input. `focus` and `raise` are unsupported because QMP does not identify application windows. Guest foreground changes are permitted inside this explicitly selected VM; the strict policy still forbids changing the host foreground.
- Supported operations: `hover`, `click`, `double-click`, `right-click`, `drag`, `scroll`, `key`, `type-text`. There is no semantic fallback. `--input semantic` fails.
- Keyboard input uses physical QEMU key codes. Set the dedicated guest to a US keyboard layout. Named keys and Ctrl/Alt/Shift/Win (Command on macOS) combinations are supported. Text is limited to 256 ASCII bytes per action; unsupported Unicode/IME text fails before any text event is sent. Scroll is delivered as wheel detents (120-pixel units, rounded away from zero), up to 4800 pixels per axis.
- Results record `input_path: human`, `detail.input_scope: vm_guest`, and `guest_effect_observed: false`. `verification.verdict` remains `unknown` without independent application evidence. Host focus/input counts are not claimed as measured.

## Interruptions and cleanup

Input is serialized and bounded by its planned pacing plus 15 seconds of response allowance, followed by bounded key/button release. For 256 ASCII bytes the planned pacing is 11.52 seconds and the total input deadline is 26.52 seconds. Per-command timeouts remain separate; connection, greeting, command and total input timeouts return error code `timeout`. Caller cancellation stops at the next input boundary and runs releases in a bounded task. A command rejection, timeout or disconnection makes the input session unusable. If the connection cannot acknowledge release, the error reports `release_confirmed: false`, `guest_input_may_be_held: true`, and `action_dispatched`. A total input timeout also reports `limit_ms`. Inspect the dedicated guest before preparing again; do not repeat a non-idempotent action based on that error alone.

`cleanup` waits for an in-flight input task, drops only this QMP connection and releases the daemon's VM reservation. It does not stop the VM, terminate guest applications, restore the guest cursor, or reset guest state. A host process crash or broken socket cannot guarantee guest key release. No automatic reconnect is attempted.

## Verification

`cargo test -p qracer-adapter-vm --lib` covers configuration and keyboard parsing. `cargo test -p qracer --test cli_vm -- --test-threads=1` runs a bounded local synthetic QMP server, the adapter failure paths, and a complete CLI prepare/snapshot/shot/act/cleanup/evidence flow. The fixture accepts only an explicit command allowlist and records guest input state. It never sends OS input or starts a VM. This isolated protocol harness uses its own temporary daemon state to avoid contacting installed daemons; it is not application UI QA.

Real macOS and Windows guest hover, native drag-and-drop, application activation and text handling remain unmeasured until an existing authorized test VM is available.

QMP command formats and bounds follow the [QEMU QMP reference](https://www.qemu.org/docs/master/interop/qemu-qmp-ref.html#input) and [protocol specification](https://www.qemu.org/docs/master/interop/qmp-spec.html). No guest installation or external service is needed for the transport.
