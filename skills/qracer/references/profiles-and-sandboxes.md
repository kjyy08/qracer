# Profiles and sandboxes

A **profile** is a file describing what a QA run needs (dynamic loopback ports, an isolated home, persistent caches, setup steps, a service graph, the target app, preflight checks, cleanup). A **sandbox** is one run of a profile, launched and owned by the daemon. The detailed format is in `docs/profiles.md` in the repository.

## Trust rules

- Only copies in `$QRACER_HOME/profiles/<name>.toml` are used for execution. A project's `qracer/profiles/<name>.toml` is only a template and is never executed.
- Promoting a template to a copy (`qracer profile trust <path>`) is reviewed **by a human in a terminal**, who approves it by typing a random code. Agents never trust profiles on their own. If there is no trusted profile (`untrusted_profile`, `not_trusted`), ask the user to run `qracer profile trust` and stop.
- The project `qracer.toml` only picks a name with `default_profile = "<name>"`. If it contains `[profiles.*]` or `[services.*]`, the result is `untrusted_profile` (`project_file`). Tell the user to move the tables, and do not work around it.
- If the template changed after approval, the approved copy runs and a `profile_template_drifted` warning is attached. With `--strict-template`, it is an error of the same name. Show the changed lines with `qracer profile diff <name>`; whether to trust it again is the user's decision.

## Using it with a session

```sh
qracer prepare --profile <name> [--workspace <worktree>] [--var KEY=VALUE] [--feature <id>]   # session-scoped sandbox
qracer cleanup --session <ID>                                                              # cleans up the session and the sandbox together
```

- `--profile` launches a sandbox and opens a session on top of it. An `[app]` with `launch_mode = "managed"` opens the session after passing the optional `ready` probe (`file`, `http`, `tcp`, `command`; a 300 ms wait if unspecified). The adapter comes from the profile, and if `--target` is not given, the profile's `target_template` becomes the target. The profile's `[preflight]` checks (connections, HTTP status, files, observation conditions) are added to `--check-*`.
- The result's `sandbox` has `id`, `ports`, `run_dir`, `caches` (`hit`, `prepared`), `services` and `isolation`. Ports differ on every run, so never assume fixed numbers.
- `cleanup` stops and removes a session-scoped sandbox (`sessions[].sandbox.stopped`). Other sessions cannot attach to that sandbox (`sandbox_owned_by_session`).
- The adapter is the profile's for `--profile` and `--sandbox`; if neither is given, the order is `--adapter`, `default_profile`, `default_adapter`. `default_profile` is not used when `--adapter` is given. An `--adapter` given with `--sandbox` that differs from the profile adapter is `adapter_mismatch`.
- If setup fails, the result is `sandbox_failed` with `details.step` (`cache:<id>`, `setup:<id>`, `service:<id>`, `app`), `details.reason`, `details.log_tail` (last 4 KiB of the log) and `details.rolled_back`. Whatever was already launched has been stopped in reverse order. No session was opened, so there is nothing to `cleanup`.

## Sandboxes shared by several sessions

```sh
qracer sandbox up <name> [--workspace <worktree>] [--label <name>] [--var KEY=VALUE]
qracer prepare --sandbox <sandbox ID> [--feature <id>]   # session cleanup leaves the sandbox running
qracer sandbox list [--all] · status <ID> · logs <ID> [--service <service>] [--tail N]
qracer sandbox down <ID> | --all [--keep-logs]
qracer sandbox prune [--older-than 24h]                  # clean up leftover folders
```

- A sandbox started with `sandbox up` is taken down by the daemon when no session uses it and the profile's `ttl_secs` has passed. When the daemon stops, it takes down all sandboxes. When you are done, `sandbox down` it yourself.
- If a service died, `state` is `degraded`. Read the `setup-<id>`, `service-<id>` and `app` logs with `sandbox logs` and attach them to the report.
- Even if the daemon dies, the next daemon stops the services and removes the folders according to its record (`run/owned.json`) (`recovered` in `daemon status`).

## Caches

- Caches are looked up by fingerprint (specified files, regex captures, setup commands, vars). Only the first sandbox that misses prepares an entry; the others wait and then use it. Prepared entries are read-only, and changed entries are prepared again.
- Inspect, pre-fill and remove them with `qracer profile cache status|warm|prune`. `prune` skips entries a running sandbox uses via `symlink-ro`. To force re-preparation, use `--clean-cache <id|all>`.

## Limits of isolation

- macOS: home and temporary folders are redirected into the sandbox. `network = "loopback-only"` uses Seatbelt to allow only localhost and Unix sockets inside the sandbox (no DNS: use `127.0.0.1`). Mach and XPC services are not blocked. Without `sandbox-exec`, it fails with `sandbox_failed` (`reason: sandbox_unavailable`).
- Windows and Linux: network restrictions cannot be enforced; an `unsupported_isolation` warning says so. Copy it into the report as is.
- `[isolation] inherit_env` takes values from the daemon, which gets only allowlisted variables of the command that started it (`--reference errors`, Daemon) plus the `inherit_env` names of the profiles trusted at that moment. A profile trusted while the daemon runs gets an `inherit_env_unavailable` warning for its other names; stop the daemon when no session is open and run the command again.
- `keychain = "ephemeral"` works only on macOS and does not change the user's keychain search list.
