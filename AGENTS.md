# qracer Repository Guidelines

## Commit & Branch Conventions

- Follow Conventional Commits (`feat|fix|refactor|docs|test|chore(<scope>): <summary>`), with one logical change per commit.
- Never include automated vendor signature trailers (such as `Co-Authored-By:`) or internal tracker/event IDs in commit messages.
- Work on feature/fix branches created from `main` (`feat/...`, `fix/...`, `refactor/...`, `docs/...`), verify before merging into `main`, and delete merged local and remote branches promptly.
- Create a `vX.Y.Z` tag on `main` only when the version changes.

## Versioning (SemVer)

- Whenever a feature (`minor`), bug fix (`patch`), or breaking change (`major`) is merged, bump `[workspace.package] version` in the root `Cargo.toml` according to SemVer and sync `Cargo.lock` in the same change.
- `qracer --version` outputs `<SemVer> (<7-char commit> <commit date>)`.

## Build & Local Deployment

- After verification passes, rebuild the release binary with `cargo build -j 4 --release -p qracer` and update both the local binary (`~/.local/bin/qracer`) and the installed skill (`qracer skills get qracer`).
- Only replace the binary atomically after running `qracer daemon stop` when no `qracer` sessions are active.
