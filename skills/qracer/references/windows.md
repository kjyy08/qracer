# Windows adapter (`--adapter windows`)

Reads and operates Windows programs through UI Automation. It exists only in the Windows build of qracer and is usable without registration. It works only on a logged-in, unlocked interactive desktop (console or Remote Desktop). Over SSH, as a service or on the lock screen, the result is `permission_denied` (`no_interactive_desktop`, `secure_desktop`).

```sh
qracer prepare --adapter windows --target pid=4242
qracer prepare --adapter windows --target 'exe=C:\Windows\System32\notepad.exe'     # attach to the single running instance
qracer prepare --adapter windows --target 'window=Untitled - Notepad'               # window title (or window=0x1A2B)
qracer prepare --adapter windows --target '{"exe": "C:\\Tools\\app.exe", "launch": true, "args": ["--flag"]}'   # launch anew (without activating)
```

- `cleanup` closes only programs qracer launched (`WM_CLOSE`, forced termination after a timeout).
- If the program exited or its pid was reused, the result is `stale_ref` (`target_exited`); if an element disappeared, `stale_ref` (`element_gone`).
- The default input path is `semantic`. Semantic actions: `press`, `toggle`, `select`, `show-menu`, `set-value`, `increment`, `decrement`, `scroll-into-view`. If the element lacks the pattern, the result is `adapter_failed` (`not_supported_by_element`, `details.pattern`) and no input is substituted. `confirm` and `cancel` are `unsupported`.
- Use `select` on the container ref with `--value <item name>`. For a collapsed combo box, expand it with `show-menu`, `snapshot` again, pick the item, and confirm the value with `snapshot`. If the list stays open, close it with `key Return` (`Escape` cancels the selection).
- Targeted input: `type-text` and `key` send messages to the element's window. Often only classic Win32 controls accept them, so confirm with `snapshot`. `Ctrl` and `Alt` combinations are `invalid_args`.
- Pressing a classic Win32 push button (window class `Button` with the `invoke` pattern) may bring the window forward, so it gets `platform.needs_foreground: ["press"]`. Without `--allow-foreground` it is `focus_required` (`activates_window`). Try other routes first (entering values, list selection), and ask the user if it really must be pressed.
- `focus`, `raise` and pointer actions (`click`, `double-click`, `right-click`, `drag`, `scroll`; global input) bring the window forward. Use them with `--allow-foreground` only when the user allows it. They are sent only when the target window is frontmost and topmost and the user has not typed for more than 0.5 seconds; otherwise the result is `adapter_failed` (`clicked: false`, `not_foreground`, `point_covered`, `user_active`). After sending, the cursor and the original foreground window are restored (`detail.guard`). `hover` is `unsupported`.
- If the target comes forward within 300 ms after an action, the strict policy yields `adapter_failed` (`foreground_switched`).
- Screenshot coordinates are physical pixels (`scale` 1). `shot` uses `PrintWindow`; if that is black, it crops from the screen, but only for uncovered windows (`diagnostics.notes`). A minimized window yields `window_minimized`.
- Programs running as administrator cannot be handled unless qracer is also an administrator (`permission_denied`, `higher_integrity`).
- If the program hangs in a UIA call, the session becomes unusable with `uia_thread_blocked`. `cleanup` and open a new session.
- Node `platform` has `automation_id`, `control_type`, `class_name` and `patterns`.
