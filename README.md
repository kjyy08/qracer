<h1 align="center">
  <img src="docs/assets/qracer-icon.svg" alt="qracer" width="64" valign="middle" /> qracer
</h1>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-0891B2?style=flat" alt="License: Apache-2.0" /></a>
  <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/Rust-1.95%2B-6366F1?style=flat&amp;logo=rust&amp;logoColor=white" alt="Rust 1.95 or later" /></a>
  <img src="https://img.shields.io/badge/macOS%20%7C%20Windows%20%7C%20Linux%20%7C%20Web%20%7C%20VM-4493F8?style=flat-square" alt="Targets: macOS, Windows, Linux, Web and VM" />
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/version-v0.3.0-22D3EE?style=flat" alt="Version 0.3.0" /></a>
</p>

<p align="center">
  <sub><b>English</b> · <a href="README.ko.md">한국어</a></sub>
</p>

<h2 align="center">Real UI verification for AI agents.</h2>

<p align="center">
  qracer lets your agent drive web, macOS, Windows and VM apps without taking over your desktop, check every action with <code>--expect</code>,<br />
  and leave a tamper-evident evidence bundle for every session. One Rust binary, a feature map of your product, and an embedded skill that teaches your agent to use it.
</p>

<h3 align="center"><a href="#install"><ins>Install</ins></a> &nbsp;·&nbsp; <a href="#30-second-quick-start"><ins>Quick Start</ins></a> &nbsp;·&nbsp; <a href="#embedded-agent-skill"><ins>Embedded Skill →</ins></a></h3>

<p align="center">
  <img src="docs/assets/qracer-demo.gif" alt="qracer driving a demo release checklist: typing a task, checking items, filtering, and confirming a modal" width="960" />
</p>

<p align="center"><sub>A real <code>qracer record</code> session against a local demo page (web adapter, headless Chrome): <code>act</code> clicks, types, toggles, filters and confirms a modal, and each step is checked with <code>--expect</code>. The pointer and click ripples are drawn by the demo page from the mouse events qracer dispatches.</sub></p>

## Features

<table>
<tr>
<td width="50%" valign="middle">

### Background Operation, Zero Focus Stealing

qracer acts on the target window, tab or VM, not on your desktop. The focus policy is strict by default: an action that needs global input or the foreground fails with `focus_required` unless you pass `--allow-foreground`. On macOS a virtual pointer moves to each element while your own cursor stays where it is. Web tabs run over CDP, Windows apps over UI Automation patterns, and QEMU guests over QMP virtual HID.

[Focus policy](docs/adapter-contract.md#focus-policy) · [VM guide](docs/vm.md) · [Docs →](docs/adapter-contract.md)

</td>
<td width="50%">
  <a href="docs/adapter-contract.md#focus-policy"><img src="docs/assets/readme-features/background.png" alt="qracer pressing a button in a headless Chrome tab: the act result reports targeted-input, foreground not switched, verdict verified, and the expect condition met" width="100%" /></a>
</td>
</tr>
<tr>
<td width="50%" valign="middle">

### Feature Maps & Diff-Based Selection

Describe your product as Markdown features and TOML scenes. `qracer map init` drafts code-backed entries from exact source lines, `map validate` checks them, and `map affected --git-diff BASE..HEAD` tells your agent which features and scenes a change touches. `map run` and `map promote` turn drafts into verified entries.

[Docs →](docs/feature-map.md)

</td>
<td width="50%">
  <a href="docs/feature-map.md"><img src="docs/assets/readme-features/feature-map.png" alt="A feature map tree next to qracer map affected output listing the features and scenes touched by a one-file Git diff" width="100%" /></a>
</td>
</tr>
<tr>
<td width="50%" valign="middle">

### Generation-Bound Refs & Tamper-Evident Evidence

Every snapshot hands out refs such as `@1:e2` that belong to its generation. Act on an outdated one and qracer refuses with `stale_ref` instead of pressing the wrong element. `--expect` re-observes after each action, and every session writes `steps.jsonl`, snapshots, screenshots and a `manifest.json` with the SHA-256 of every file.

[Evidence bundle](docs/adapter-contract.md#evidence-bundle) · [Docs →](docs/protocol.md)

</td>
<td width="50%">
  <a href="docs/adapter-contract.md#evidence-bundle"><img src="docs/assets/readme-features/evidence.png" alt="Snapshot refs, a stale_ref refusal, the evidence bundle layout and a manifest.json entry with its SHA-256" width="100%" /></a>
</td>
</tr>
<tr>
<td width="50%" valign="middle">

### Real-Time Recordings & Review Player

`qracer record start|mark|stop` records a prepared web tab or macOS window as silent, real-time H.264 MP4 with a timed event index. `record export` builds a local review player next to the evidence, and `record recover` keeps an interrupted recording as a separate partial file.

[Docs →](skills/qracer/references/recording.md)

</td>
<td width="50%">
  <a href="skills/qracer/references/recording.md"><img src="docs/assets/readme-features/recording.png" alt="The exported review player with a recorded frame, a timeline of dispatches and marks, and a protected interval" width="100%" /></a>
</td>
</tr>
<tr>
<td width="50%" valign="middle">

### Privacy & Sensitive Data Protection

Password and other secret fields are always redacted, and values typed into them are never stored. Wrap sensitive screens in `qracer protect start|end`: PNG capture is refused and recording frames turn black. On macOS, a visible private browsing window protects the session automatically.

[Docs →](skills/qracer/references/privacy.md)

</td>
<td width="50%">
  <a href="skills/qracer/references/privacy.md"><img src="docs/assets/readme-features/privacy.png" alt="A sign-in page whose password is redacted in the snapshot and step log, a refused screenshot, and recording frames turning black while protected" width="100%" /></a>
</td>
</tr>
<tr>
<td width="50%" valign="middle">

### Embedded Agent Skill

The agent guide ships inside the binary, so it always matches the version you run. `qracer skills get qracer` prints it, and `--reference NAME` prints one of its reference documents. Drop it into your agent's skills folder to give it the commands, the focus rules and how to report evidence.

[Docs →](skills/qracer/SKILL.md)

</td>
<td width="50%">
  <a href="skills/qracer/SKILL.md"><img src="docs/assets/readme-features/embedded-skill.png" alt="qracer --version, skills list and skills get commands, with the list of embedded reference documents" width="100%" /></a>
</td>
</tr>
</table>

**Also in the box:**

- **[Preflight checks](docs/development-and-testing.md#cli-behavior-reference)**: `prepare --check-connect`, `--check-file`, `--check-observation`, `--check-expect` and `--check-target` report what is ready before the first action.
- **[No double sends](docs/development-and-testing.md#cli-behavior-reference)**: `act --request-id` never dispatches the same request twice, and scene fallbacks only repeat steps declared `idempotent = true`.
- **[Profiles & sandboxes](docs/profiles.md)**: `qracer profile` and `qracer sandbox` stand up trusted, isolated test environments with their own ports, home, caches and services.
- **[External adapters](docs/adapter-contract.md#external-adapter-protocol)**: register any executable in `$QRACER_HOME/config.toml` and drive surfaces qracer does not ship with.
- **Batched input**: `act --actions` sends several inputs as one checked action.
- **Tabs & handoff**: `qracer tab` lists and switches the popups a session opened; `qracer resume` continues after a person used the app.
- **Coverage**: `qracer map coverage --min-verified` counts verified features, elements and scenes and fails below your threshold.
- **Machine-readable everywhere**: `--json` on every command, with exit codes `0` success, `1` execution failure, `2` usage or validation error, `3` daemon unavailable.

---

## Supported Surfaces & Agents

Drives apps through built-in and external adapters:

<p>
  <a href="docs/adapter-contract.md#web-adapter"><kbd>Web · CDP</kbd></a> &nbsp;
  <a href="docs/adapter-contract.md#macos-adapter"><kbd>macOS · Accessibility</kbd></a> &nbsp;
  <a href="docs/adapter-contract.md#windows-adapter"><kbd>Windows · UI Automation</kbd></a> &nbsp;
  <a href="docs/vm.md"><kbd>QEMU VM · QMP</kbd></a> &nbsp;
  <a href="docs/adapter-contract.md#external-adapter-protocol"><kbd>External Adapter</kbd></a>
</p>

Works with **any agent that can run a shell command**. Give it the embedded skill and it is ready:

<p>
  <kbd>Claude Code</kbd> &nbsp;
  <kbd>Codex</kbd> &nbsp;
  <kbd>Antigravity</kbd> &nbsp;
  <kbd>Cursor</kbd> &nbsp;
  <kbd>+ any CLI agent</kbd>
</p>

---

## Install

Requires Rust 1.95 or later (edition 2024). Session recordings also need `ffmpeg` and `ffprobe` on `PATH`.

```sh
cargo install -j 4 --locked --path crates/qracer
```

This builds a release binary and copies it to `~/.cargo/bin/qracer`
(`$CARGO_HOME/bin` when `CARGO_HOME` is set). If that directory is not on
`PATH` (cargo warns so), run it by its full path or add the directory to
`PATH` in your shell profile, e.g. `export PATH="$HOME/.cargo/bin:$PATH"`.
`cargo build -j 4 --release -p qracer` builds the same binary at
`target/release/qracer` without installing it.

## 30-Second Quick Start

```sh
qracer --version                      # e.g. qracer 0.3.0 (ebb01ee 2026-12-17)
qracer skills get qracer              # the agent guide embedded in the binary

# Open a session on a local web page; prints the session id and evidence folder.
qracer prepare --adapter web --target http://127.0.0.1:4100
qracer snapshot --session <id>                        # refs like @1:e2
qracer act --session <id> --ref @1:e2 --op press --expect role=textbox
qracer shot --session <id> --out shot.png
qracer cleanup --session <id>                         # writes summary.json and manifest.json
```

Then map your product and let changes pick what to verify:

```sh
qracer map init --repo . --surface web               # preview a new map, including an empty repository
qracer map validate --root qracer                    # exit 0 valid, 2 with errors
qracer map affected --repo app=. --git-diff main..HEAD
```

The daemon starts with the first session command (`qracer daemon status`, `qracer daemon stop`).
`web`, `macos` (on macOS) and `windows` (on Windows) are built in; `vm` and external adapters are configured in `$QRACER_HOME/config.toml`.
See [First run in detail](docs/development-and-testing.md#first-run-in-detail) for the config file, map init and update options, and the [feature map guide](docs/feature-map.md) for first scenes.

## Embedded Agent Skill

The agent-facing guide is [skills/qracer/SKILL.md](skills/qracer/SKILL.md), embedded in the binary with its reference documents in [skills/qracer/references](skills/qracer/references).
This repository is the source for installed skill copies; generic agent evaluation prompts live in `skills/qracer/evals`.

```sh
mkdir -p ~/.agents/skills/qracer/references
qracer skills get qracer > ~/.agents/skills/qracer/SKILL.md
qracer skills get qracer --reference recording > ~/.agents/skills/qracer/references/recording.md
```

## Workspace Layout & Docs

| Path | Role |
|---|---|
| `crates/qracer-core` | Protocol, adapter contract, refs, feature map storage, evidence bundle (no UI APIs) |
| `crates/qracer-daemon` | Resident process: IPC server, session table, idle shutdown |
| `crates/qracer-adapter-web` | Web adapter: drives Chrome over the DevTools protocol (launch or connect) |
| `crates/qracer-adapter-macos` | macOS adapter: Accessibility API and ScreenCaptureKit (macOS 14+) |
| `crates/qracer-adapter-windows` | Windows adapter: UI Automation and GDI capture |
| `crates/qracer-adapter-vm` | Local QMP guest framebuffer and virtual HID input |
| `crates/qracer-adapter-external` | Adapter that runs an external executable per operation |
| `crates/qracer` | The `qracer` binary (CLI and hidden daemon mode) |

| Document | What it covers |
|---|---|
| [docs/protocol.md](docs/protocol.md) | Daemon, socket, wire format, error codes |
| [docs/feature-map.md](docs/feature-map.md) | Feature and scene files, init/update/affected, validation codes |
| [docs/adapter-contract.md](docs/adapter-contract.md) | Adapter trait, capabilities, focus policy, external adapters, evidence bundle |
| [docs/vm.md](docs/vm.md) | QEMU guest input over QMP |
| [docs/profiles.md](docs/profiles.md) | Trusted profiles and sandboxes |
| [docs/development-and-testing.md](docs/development-and-testing.md) | CLI behavior details, macOS background operation, build and live test suites |

## Contributing

Bug reports, fixes and new adapters are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for setup, conventions and the pull request checklist. Before opening a pull request:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -j 4
```

## License

qracer is free and open source under the [Apache License, Version 2.0](LICENSE).
