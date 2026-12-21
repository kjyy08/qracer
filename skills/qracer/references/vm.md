# VM guest adapter (`kind = "vm"`)

Connects only to the local Unix QMP socket of a dedicated test QEMU VM that is already running (macOS and Linux hosts). The full configuration and limits are in `docs/vm.md` in the repository.

- Register `socket` (a real absolute path without symbolic links), `uuid` (a real, non-nil, lowercase UUID) and `guest_os = "windows"|"macos"` in the user config, and connect with `prepare --adapter <registered name> --target vm=<same UUID>`. It never creates, starts or resumes a VM.
- The parent folder must be 0700, and the socket and the peer process must be owned by the current user. Symbolic links in the path are refused. There is no TCP, SSH or host input path. PNG capture from QEMU 7.1 or later and an active absolute-coordinate pointer are required.
- `shot` is the full guest screen (`source: vm-qmp`, `coordinate_space: vm_guest_pixels`, scale 1). Use `hover`, `click`, `double-click`, `right-click`, `drag` and `scroll` with `--at`. Drags can span guest apps.
- `snapshot` has only one guest desktop ref, `@<generation>:e1`, and is `partial`. The accessibility tree, window names and app state are not observed. Use this ref for `key --value Alt+Tab` or `type-text`. `focus` and `raise` are unsupported.
- The guest keyboard layout is US. Text is limited to 256 ASCII bytes per action; Unicode and input methods are refused. There is only human input, never substituted with semantic actions.
- `input_path: human` with `detail.input_scope: vm_guest` is the guest hardware path. The QMP response alone cannot confirm the app's reaction, so the verdict is `unknown`. Confirm with a new guest image and app logs.
- One session per VM. Use a test VM with no other operator, and do not share clipboard, files or input integration with the host. It does not reconnect after a disconnect or timeout. If `release_confirmed: false` and `guest_input_may_be_held: true`, guest keys or buttons may still be held down, so check that first.
- The input time limit is the scheduled key and pointer intervals plus a 15-second response margin. A timeout is `timeout` (`limit_ms`). `cleanup` only closes the connection and does not shut down the VM or guest apps.
- Recording (`record`) is `unsupported`.
