# Web adapter (`--adapter web`)

Drives Chrome through CDP. Usable without registration.

```sh
qracer prepare --adapter web --target http://localhost:3000/              # qracer launches headless Chrome
qracer prepare --adapter web --target <url> --browser-path <absolute chrome path> [--headful]
qracer prepare --adapter web --target <url> --connect http://127.0.0.1:9222  # new tab in an already running browser
qracer prepare --adapter web --target attach=<url> --connect http://127.0.0.1:9222  # attach to an already open page (an Electron window, etc.)
```

- `--target` is one of a URL (`http`, `https`, `file`, `about:`, `data:`), `url=<URL>` or `{"url":"..."}`.
- The default (launch) starts headless Chrome with a temporary profile. No window appears and it does not mix with the user's browser. Without `--browser-path`, Chrome, Chromium or Edge is looked up in standard locations. `--headful` shows a window, so use it only when the user wants it.
- `cleanup` (or `qracer daemon stop`) removes the launched browser and the temporary profile. With connect, only the tabs qracer opened are closed and the connection is dropped. A page attached with `attach=` is neither navigated nor closed.
- Use connect only when the user has opened the remote debugging port and allowed the connection. While connected, qracer attaches to every tab of that browser, but reads and operates only its own tabs.

## Input

- Human input (launch default): `press`, `toggle` and `focus` check the element and then move, press and release with `Input.dispatchMouseEvent` from the last pointer position to the element's center. If covered, `covered`. `type-text` sends `Input.dispatchKeyEvent` per character (`\n` Enter, `\t` Tab).
- Semantic actions: `set-value`, `select`, `scroll-into-view`, plus `press`, `focus` and `toggle` with `--input semantic` or in connect mode. connect has no human path (`semantic_fallback`).
- Targeted input: `click`, `double-click`, `right-click`, `hover`, `drag`, `scroll`, `type-text`, `key`. It goes only to that tab and the real cursor does not move. The web "window" is the viewport (CSS pixels), so if the page scrolls after a screenshot, `--at` yields `stale_ref` (`window_moved`).
- `key` joins modifiers with `+`, as in `Shift+Tab`, `Ctrl+Shift+k`, `Meta+a`, `Alt+ArrowLeft` (`Ctrl`/`Control`, `Alt`/`Option`, `Shift`, `Meta`/`Cmd`/`Command`/`Super`). Invalid combinations yield `invalid_args` before focus is given. Key release failures are recorded in `error.details.key_recovery`, and if any keys remain held, the next action is blocked with `key_release_pending`.
- On macOS, web input sends caret movement, selection, deletion and `Meta+A`, `Meta+Z`, `Meta+Shift+Z` as browser editing commands attached to the key presses.
- Targeted input in connect mode may need to bring the tab forward, so without `--allow-foreground` it is `focus_required`. For a background tab, `shot` may also be `focus_required` (`tab_hidden`).

## Failures and diagnostics

- After navigation or an iframe document replacement, refs to that document are `stale_ref` (`document_replaced`, `frame_removed`, `detached`).
- Elements that cannot be operated yield `adapter_failed` (`hidden`, `zero_size`, `disabled`, `covered`, `outside_viewport`, `not_editable`, `readonly`, `not_select`, `no_such_option`). Nothing is forced.
- Console messages and page errors are kept, with a cap, in the step record's `diagnostics` (`console`, `page_errors`). Cross-origin iframes are not in the snapshot (`frames_skipped`).

## Tabs and popups

- Only a browser qracer launched follows popups. The session tab is `t1`, and pages opened by that tab or its popups become `t2`, `t3` …; numbers are never reused. With connect and `attach=`, popups are not attached; only their count is recorded in `detail.untracked_popups`.

```sh
qracer act --session <ID> --ref @3:e4 --op press   # new popups in detail.opened_tabs; detail.tab_closed if the selected tab closed
qracer tab --session <ID>                         # list: tab, opener, closed, url (query and fragment removed), title
qracer tab --session <ID> --switch t2             # later snapshot, act and shot go to t2. The generation increments
qracer snapshot --session <ID>                    # always observe again after switching
```

- The session never moves between tabs on its own. Switching increments the generation and invalidates earlier refs (`tab_switched`) and coordinates (`shot_stale`).
- If the selected tab was closed, the result is `stale_ref` (`tab_closed`, `details.open_tabs`). Go back with `tab --switch t1`.
- Even if a popup opens late and is not in the list, do not resend the same action. Check with `qracer tab` or `wait --after`.
- Only a headless browser can bring tabs forward. With `--headful` or connect, `--allow-foreground` must be given; otherwise `shot` and input on a background tab are `focus_required` (`tab_hidden`).

## Native dialogs

File pickers and print dialogs are windows of the browser process. If qracer launched the browser with `--headful`, link a macOS session to operate them.

```sh
qracer prepare --adapter web --headful --target http://127.0.0.1:4100/upload    # web session W
qracer prepare --adapter macos --link-session <W> [--target '{"window": 1}']    # native session N
qracer act --session <W> --ref @2:e5 --op press                                  # the file picker opens
qracer snapshot --session <N>                                                    # observe and operate the dialog
qracer cleanup --session <N>; qracer cleanup --session <W>
```

- A `--headful` browser may come to the front when it launches and when a file picker opens. Do not use it while the user is using the PC. Pressing dialog buttons with `--input semantic` does not move the pointer.
- connect and `attach=` browsers are `unsupported` (`no_owned_native_process`), headless browsers yield `headless_has_no_windows`, and exited browsers `process_exited`. `--target` can only take options such as `window` (`link_target_conflict`).

## Configuration

```toml
# $QRACER_HOME/config.toml
schema_version = 1

[adapters.site]
kind = "web"
headless = true
timeout_ms = 15000            # per CDP call and action
# input = "human"             # default. "semantic" uses DOM calls
# browser_path = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
# mode = "connect"; cdp_url = "http://127.0.0.1:9222"
```
