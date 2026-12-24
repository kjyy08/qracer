# Profiles and sandboxes

A **profile** declares how to stand up what a QA run needs: dynamic loopback
ports, an isolated home, persistent component caches, setup steps, a graph of
background services, the app under test, preflight checks and teardown. A
**sandbox** is one running instance of a profile, owned by the daemon.

qracer stays project neutral: nothing in it knows a project. Every project
detail lives in a profile the user installs.

## Trust

A profile runs programs, so it is trusted like an adapter registration:

- `qracer.toml` of a project may only name a profile (`default_profile =
  "<name>"`). `[profiles.*]` or `[services.*]` there fail with
  `untrusted_profile` (`details.reason = "project_file"`, exit 2).
- Projects keep **templates** at `qracer/profiles/<name>.toml`. A template is
  never run. `qracer profile trust <path> [--as <name>]` shows what it runs
  (every program with its arguments, environment and working directory, the
  network policy, writable paths) and installs a byte copy at
  `$QRACER_HOME/profiles/<name>.toml` (0600). `$QRACER_HOME/trust/profiles.json`
  records the template's path and SHA-256 and when it was approved.
- At a terminal, the review (programs, environment, vars, network and
  isolation) and the whole template, numbered and with control and
  direction characters escaped, are shown on the controlling terminal
  (`/dev/tty`) with a random code, and a person confirms by typing it back.
  Without a
  terminal (an agent's shell, CI) `trust` is refused unless the user config
  has `[profile_trust] allow_noninteractive_sha256 = true` **and** `--sha256`
  is the template's exact SHA-256. An agent that only pipes input cannot
  trust what it cloned; one that drives a pseudo-terminal could answer the
  prompt, so where that matters keep agents from running `profile trust` and
  run it from your own terminal.
- Only the copy in `$QRACER_HOME/profiles/` is read for running, with the
  checks of the user config: owned by the user, not a symlink, not writable
  by others (Windows: owner SID and DACL), for the file, `profiles/` and the
  home. One approval serves every worktree of the project.
- When the workspace's template no longer has the approved bytes, sandboxes
  still run the approved copy and report `profile_template_drifted`
  (`--strict-template` or `[profile_trust] strict_template = true` fail with
  the error of that name instead). `qracer profile diff <name>` shows the
  change; trusting again approves it.
- A profile written directly in `$QRACER_HOME/profiles/` (no template) is a
  local profile; `profile list` shows it as `local`.

```toml
# $QRACER_HOME/config.toml
schema_version = 1

[profile_trust]
allow_noninteractive_sha256 = false   # default
strict_template = false               # default
```

## Commands

| Command | Does |
|---|---|
| `qracer profile list [--workspace DIR]` | trusted profiles, each with its template state (`current`, `drifted`, `no_template`, `local`) |
| `qracer profile show NAME [--workspace DIR]` | the parsed profile, its review, trust record and template state |
| `qracer profile validate PATH [--as NAME]` | checks a file statically (schema, variables, dependency cycles, programs); runs nothing |
| `qracer profile trust PATH [--as NAME] [--sha256 HEX]` | review and install (see above) |
| `qracer profile diff NAME [--template PATH] [--workspace DIR]` | line diff of the trusted copy against a template |
| `qracer profile revoke NAME [--purge-cache]` | removes the trusted copy and its record (and its caches) |
| `qracer profile cache status [NAME] [--workspace DIR] [--var K=V]` | each cache's fingerprint for the workspace and the entries on disk |
| `qracer profile cache warm NAME [--cache ID] [--clean] [--workspace DIR] [--var K=V]` | prepares caches now (in the CLI process), so the next sandbox hits them |
| `qracer profile cache prune [NAME] [--keep N] [--workspace DIR]` | deletes entries other than the current fingerprint beyond the newest `N` (default 1) |
| `qracer prepare --profile NAME [--workspace DIR] [--var K=V] [--clean-cache ID\|all] [--strict-template]` | starts a sandbox owned by the new session (see below) |
| `qracer prepare --sandbox ID` | opens a session on a running sandbox |
| `qracer sandbox up NAME [--workspace DIR] [--label L] [--var K=V] [--clean-cache ID\|all] [--strict-template] [--keep-on-failure]` | starts a sandbox (see below) and prints its summary |
| `qracer sandbox down ID\|--all [--keep-logs]` | stops it and removes its directory |
| `qracer sandbox list [--all]` | running sandboxes; with `--all` also directories kept on disk |
| `qracer sandbox status ID` | ports, caches, services, app, target, isolation |
| `qracer sandbox logs ID [--service S] [--tail N]` | the end of each log (`setup-<id>`, `service-<id>`, `app`) |
| `qracer sandbox prune [--older-than 24h]` | deletes kept directories older than the duration |

## Schema

Every table refuses unknown keys. Programs are argv arrays, never shell
strings. The first element is an absolute path, or starts with
`${workspace}`, `${sandbox.` or `${caches.` (and is absolute once rendered).
That leading variable is the only one the program may use, and `..` is
refused, so no `${vars.…}` that `--var` could override ever picks the
program; a bare name is looked up in `PATH` only with
`allow_path_lookup = true`. Cache fingerprints and prepare commands are
shared by every sandbox, so they cannot use `${sandbox.…}` or `${ports.…}`.

```toml
schema_version = 1
name = "sample-desktop"          # optional; must match the file name
description = "desktop app with a local API"
platforms = ["macos", "windows"] # where it may run
adapter = "macos"                # built-in adapter or [adapters.<name>] of the user config
allow_path_lookup = false

[vars]                           # --var key=value overrides
log_level = "info"

[ports]                          # a free loopback port per sandbox
api = { host = "127.0.0.1" }

[isolation]
home = "isolated"                # "isolated" (default) | "inherit"
keychain = "none"                # "ephemeral" | "env-override" | "none" (default)
network = "allow"                # "loopback-only" | "allow" (default) | "custom"
# sandbox_template = "app.sb"    # network = "custom" only: see below
writable_paths = ["${sandbox.run_dir}"]
inherit_env = ["PATH", "LANG"]

[caches.tools]
mount_into = "${sandbox.home}/tools"   # default <sandbox>/caches/<id>
mount_mode = "reflink"           # "reflink" (default) | "hardlink" | "copy" | "symlink-ro"
network = "allow"                # of the prepare command only
verify_paths = ["bin/helper"]
timeout_secs = 600

[caches.tools.fingerprint]
files = ["package-lock.json"]
extract = [{ file = "versions.toml", regex = 'helper\s*=\s*"([^"]+)"' }]

[caches.tools.prepare]
command = ["/usr/bin/env", "node", "${workspace}/scripts/install-tools.mjs", "--dest", "${cache.staging_dir}"]
cwd = "${workspace}"

[setup.seed]                     # once per sandbox, in name order, before services
command = ["/usr/bin/python3", "${workspace}/scripts/seed.py", "--out", "${sandbox.run_dir}/data.sqlite"]
timeout_secs = 60

[services.api]
command = ["${workspace}/.venv/bin/server", "--port", "${ports.api}"]
cwd = "${workspace}"
depends_on = []
env_file = "${sandbox.config_dir}/api.env"   # written, rendered, 0600
env = { DATA = "${sandbox.run_dir}/data.sqlite", LOG_LEVEL = "${vars.log_level}" }
ready = { kind = "http", url = "http://127.0.0.1:${ports.api}/health", expect_status = [200], timeout_ms = 30000, interval_ms = 250 }
graceful_shutdown = { signal = "SIGTERM", timeout_ms = 5000 }

[app]
launch_mode = "managed"          # "managed": the daemon starts it | "adapter" (default): the adapter does
command = ["${workspace}/build/SampleApp", "--api", "http://127.0.0.1:${ports.api}"]
depends_on = ["api"]
ready = { kind = "file", path = "${sandbox.run_dir}/app.ready", timeout_ms = 25000, interval_ms = 200 }
wait_for_app_secs = 20
target_template = '{"pid": ${app.pid}}'

[preflight]
observation = true
connections = ["127.0.0.1:${ports.api}"]
http = [{ url = "http://127.0.0.1:${ports.api}/status", expect_status = [200] }]
files = ["${sandbox.config_dir}/api.env"]
expect = ["role=banner", "name~=failed", "state=absent"]

[teardown]
on_cleanup = "destroy"           # "destroy" (default) | "keep-logs" | "keep-on-failure"
ttl_secs = 3600                  # sandboxes of `sandbox up`; 0: until the daemon stops
```

With `network = "custom"` (macOS), `sandbox_template` names a Seatbelt
profile file that the user puts in `$QRACER_HOME/profiles/` next to the
trusted profiles; it is read with the same owner, mode and no-symlink
checks and copied into the sandbox. A path anywhere else (such as the
workspace) is refused, since it would not be covered by the review.

### Template variables

Substitution happens per argv element, environment value or path; no shell
ever sees the result. `$${` writes a literal `${`. An unknown name is refused
by `profile validate` and when the profile is loaded.

| Variable | Value |
|---|---|
| `${workspace}` | the absolute `--workspace` (default: current directory) |
| `${profile.name}` | the profile name |
| `${sandbox.id}`, `${sandbox.run_dir}`, `${sandbox.home}`, `${sandbox.tmp_dir}`, `${sandbox.config_dir}`, `${sandbox.log_dir}` | the sandbox's directories |
| `${ports.<name>}` | the port reserved for `<name>` |
| `${caches.<id>.dir}` | the sandbox's copy of cache `<id>` (not in `mount_into`) |
| `${vars.<key>}` | `[vars]`, overridden by `--var key=value` |
| `${os}`, `${arch}` | `std::env::consts::OS` / `ARCH` |
| `${cache.staging_dir}` | only in `[caches.<id>.prepare]`: the directory to fill |

Cache fingerprints and prepare commands cannot use `${sandbox.…}` or
`${ports.…}` (a cache is shared by every sandbox), and
`[isolation] writable_paths` cannot use `${vars.…}` (`--var` must not widen
the policy). `mount_into` and `env_file` must render to paths inside the
sandbox directory.
| `${app.pid}` | only in `[app] target_template` with `launch_mode = "managed"` |

## Sandboxes

`qracer sandbox up NAME` asks the daemon to start a sandbox of the trusted
profile `NAME`:

1. The trusted copy is read and checked (platform, declared `--var` names,
   template drift).
2. `$QRACER_HOME/sandboxes/<id>/` is created (0700) with `home/`, `tmp/`,
   `config/`, `logs/`, `keychain/`, `caches/` and `policy/` (Seatbelt
   profiles and the keychain password, written by the daemon only), and
   recorded in `run/owned.json`.
3. A free loopback port is reserved per `[ports.<name>]`; two sandboxes of
   one daemon never get the same port.
4. Isolation is planned (below).
5. Each cache is looked up by fingerprint and, on a miss, prepared once
   (see Caches), then copied into the sandbox.
6. `[setup.*]` steps run in name order, each to completion.
7. `[services.*]` start in dependency order; each must pass its `ready`
   probe (`tcp`, `http` on a loopback URL, `file`, `command`) before the
   next starts. Without a probe a service must stay up 300 ms. A service
   that exits first fails the start with the last 4 KiB of its log.
8. With `[app] launch_mode = "managed"` the daemon starts the app, waits for its
   optional `ready` probe (`tcp`, `http`, `file`, `command`, same contract as
   services; 300 ms settle when omitted), and makes `${app.pid}` available;
   `target_template` is rendered (values escaped as JSON string content) into
   the target that `prepare --sandbox` hands to the adapter.

Any failure stops what was started in reverse order and removes the
directory (kept with `--keep-on-failure` or
`[teardown] on_cleanup = "keep-on-failure"`); the error is `sandbox_failed`
with `details.step`, `details.reason` and `details.rolled_back`.

Programs never run through a shell. Their environment is cleared and
rebuilt: the platform's base variables, then `[isolation] inherit_env`,
then the isolation variables (when `apply_isolation`, the default), then
the command's `env`. `inherit_env` takes values from the daemon's
environment, which holds only allowlisted variables of the command that
started the daemon: the built-in names (`PATH`, `HOME`, `LANG`, `LC_*`,
`TMPDIR` and others, see `docs/protocol.md`), `[daemon] inherit_env` of the
user config, and the `inherit_env` names of the profiles trusted when the
daemon started. A profile trusted while the daemon runs gets its other
names after `qracer daemon stop`; until then `sandbox up` and `prepare`
warn with `inherit_env_unavailable` (`details.names`). The working directory (`cwd`) is relative to the
workspace and defaults to it.
Output goes to `logs/<step>.log`; a log is opened only as a regular file
in a real `logs/` directory and never through a link (Unix
`O_NOFOLLOW`), so a link an earlier step left there fails the start
(`reason: log_unusable`) instead of writing outside the sandbox.
Each process runs in its own process group (Windows: job object) and is
stopped with its `graceful_shutdown` signal, then SIGKILL after
`timeout_ms`.

`sandbox down` stops the app, then the services in reverse start order,
removes credentials and the directory, and forgets the owned entries.
`--keep-logs` or `on_cleanup = "keep-logs"` keeps `logs/`;
`keep-on-failure` keeps everything when a service or the app had exited.
Sandboxes of `sandbox up` are torn down after `ttl_secs` when no session
or prepare uses them, and every sandbox is torn down when the daemon stops. A daemon
that was killed leaves them to the next daemon, which ends the recorded
services and a setup step that was running, and removes the directory
before it listens (see
[protocol.md](protocol.md#recovery-after-a-crash)).

### Sessions

`qracer prepare --profile NAME` starts a sandbox for the session it opens:
the session owns it, no other session can use it, and `qracer cleanup
--session ID` tears it down (`sessions[].sandbox` in the result). If the
session cannot be opened, the sandbox is torn down at once.
`qracer prepare --sandbox ID` opens a session on a sandbox of `sandbox up`
instead; cleanup leaves that sandbox running.

The sandbox supplies what the command leaves out: the adapter is the
profile's, the target is the rendered `target_template`, `[app]
wait_for_app_secs` the app wait, and `[preflight]` (`connections`, `http`,
`files`, `expect`) is added to the `--check-*` options. An `--adapter`
that differs from the profile's adapter is refused. Without
`--profile`, `--sandbox` or `--adapter`, `prepare` uses the project's
`default_profile` and then its `default_adapter`. The JSON result carries
the sandbox summary under `sandbox`; ports change from run to run. The
first `prepare` evidence record keeps `request.sandbox: {id, profile,
ownership}` from the sandbox selected for that attempt (including failed
`prepare` attempts before binding), so a bundle tells which profile and
sandbox it targeted. `request.sandbox` itself omits template variables,
but rendered `target_template` and `[preflight]` checks recorded in
`prepare` may contain `--var` substitutions, so avoid placing secrets or
tokens there.

### Isolation

| Setting | macOS | Windows | Linux |
|---|---|---|---|
| `home = "isolated"` | `HOME`, `CFFIXED_USER_HOME`, `TMPDIR`, `XDG_*` in the sandbox | `USERPROFILE`, `APPDATA`, `LOCALAPPDATA`, `TEMP`, `TMP` in the sandbox | `HOME`, `TMPDIR`, `XDG_*` |
| `keychain = "ephemeral"` | a keychain file in the sandbox (`QRACER_KEYCHAIN`, `QRACER_KEYCHAIN_PASSWORD_FILE`); the user's search list and login keychain are not touched | `unsupported` | `unsupported` |
| `keychain = "env-override"` | nothing is created; the app reads credentials from its `env` | same | same |
| `network = "loopback-only"` | Seatbelt (`sandbox-exec`): outbound only to localhost and to Unix sockets in the sandbox and `writable_paths` (no DNS: use `127.0.0.1`), writes only there, never in `policy/` or a `hardlink` cache copy; Mach and XPC services are not restricted | not enforced: `unsupported_isolation` warning | not enforced: warning |
| `network = "custom"` | Seatbelt profile `sandbox_template` from `$QRACER_HOME/profiles/`, with the same write denials appended | `unsupported` | `unsupported` |

Apple marks `sandbox-exec` deprecated; without it a loopback-only sandbox
fails to start (`sandbox_unavailable`) instead of running unrestricted. The
summary's `isolation` reports what was enforced.

### Caches

`$QRACER_HOME/cache/<profile>/<id>/<fingerprint>/` holds a prepared
component. The fingerprint is the first 16 hex digits of a SHA-256 over the
prepare command, `verify_paths`, the vars, the SHA-256 of each
`fingerprint.files` entry, of each file the prepare command names (an
absolute path in the workspace, or a path relative to its working
directory, such as `install.sh`) and the `fingerprint.extract` regex
captures (a path in `${cache.staging_dir}`, or relative to it as the
working directory, is not an input); a changed lock file,
install script or version line gives a new entry. Entries are shared by
every worktree, so a prepare command should read only files it names or
lists in `fingerprint.files`, and must not change a file it names. The
fingerprint is taken again once the entry's lock is held and before the
result is moved into place: inputs that changed meanwhile (a script
edited while `warm --clean` waited) are prepared into the entry of their
new fingerprint and the old entry keeps its content; after more than three
changes the prepare fails with `sandbox_failed` (`reason:
cache_failed`). The first sandbox that
misses takes `<fingerprint>.lock` (`flock`, Windows `LockFileEx`), fills a
staging directory with the prepare command (its own `HOME`/`TMPDIR`;
`network = "loopback-only"` applies Seatbelt on macOS), checks
`verify_paths`, writes `.ready.json` and renames it into place; sandboxes
waiting on the lock then hit. A failed prepare leaves no entry. A ready
entry is read only, and every hit checks `.ready.json` again (the
`verify_paths` digests and a digest of every path below it with its kind,
its permissions other than write, a link's target and a file's SHA-256):
an entry that changed is prepared again, even when its bytes changed with
the old size and modification time. A hit therefore reads the whole
entry.
`--clean-cache <id|all>` prepares again. A sandbox whose `symlink-ro`
mount points into an entry holds a shared lock on `<fingerprint>.lock`
until it stops: `profile cache prune` skips that entry (it removes each
entry under the exclusive lock), and a rebuild of it waits for the lock
and fails with `timeout` (`reason: cache_locked`) after the prepare's
`timeout_secs` plus 5 s.

Each sandbox gets its own copy: `reflink` clones on APFS (`clonefile`) and
falls back to a copy elsewhere (reported as `actual_mount_mode` with a
warning); `copy` copies; both are writable. `hardlink` links the files
(Windows copies instead) and `symlink-ro` links the entry itself; both
stay read only, and removing a sandbox never makes a linked file writable.
