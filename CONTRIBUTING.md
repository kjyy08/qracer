# Contributing to qracer

Thank you for your interest in contributing to `qracer`!

## Prerequisites

- **Rust 1.95+** (edition 2024)
- Optional for recording tests: `ffmpeg` and `ffprobe`

## Development Setup

```sh
cargo build -j 4
cargo test -j 4
```

Platform and integration tests are gated by environment variables:

- `QRACER_BROWSER_TESTS=1` — real Chrome/CDP fixture tests
- `QRACER_MACOS_TESTS=1` — real macOS AppKit/Accessibility fixture tests
- `QRACER_RECORDING_TESTS=1` — encoder regression tests (run with `--test-threads 1`)

Before submitting a pull request, make sure formatting, lints, and tests pass:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -j 4
```

## Branch & Commit Conventions

- Branch from `main` using descriptive names: `feat/<topic>`, `fix/<topic>`, `refactor/<topic>`, `docs/<topic>`, or `chore/<topic>`.
- Use [Conventional Commits](https://www.conventionalcommits.org/):
  - Format: `<type>(<scope>): <summary>` (e.g., `feat(macos): support virtual hover modifiers`, `fix(daemon): recover stale socket on startup`)
  - Allowed types: `feat`, `fix`, `refactor`, `docs`, `test`, `chore`
- Keep each commit focused on one logical change.
- Do not include automated vendor signature trailers (such as `Co-Authored-By:`) or internal tracker/event IDs in commit messages.
- Delete merged branches promptly after merging into `main`.

## Versioning (SemVer)

- For any feature (`minor`), bug fix (`patch`), or breaking change (`major`), update `[workspace.package] version` in the root `Cargo.toml` and sync `Cargo.lock` in the same change.
- Tag releases on `main` as `vX.Y.Z` when the version changes.

## Pull Request Checklist

- [ ] Scope is focused and matches the stated problem or feature.
- [ ] `cargo fmt --all -- --check`, `cargo clippy`, and `cargo test -j 4` pass without new warnings or failures.
- [ ] Documentation (`README.md`, `README.ko.md`, `docs/`, or embedded skills under `skills/qracer/`) is updated when user-facing behavior or CLI flags change.
- [ ] No private credentials, host-specific paths, or sensitive screenshots are committed.

## License

By contributing to `qracer`, you agree that your contributions will be licensed under the [Apache License, Version 2.0](LICENSE).
