# External adapters (`kind = "external"`)

Register them only in the user config `$QRACER_HOME/config.toml`. They are run only by absolute path with an argument array, never through a shell. The contract is `docs/adapter-contract.md` in the repository.

```toml
# $QRACER_HOME/config.toml
schema_version = 1

[adapters.peekaboo]
kind = "external"
program = "/opt/homebrew/bin/some-adapter"
args = ["--json"]
timeout_ms = 30000
max_stdout_bytes = 8388608
max_stderr_bytes = 65536
env = { }                     # only the environment variables to pass (empty by default)
```

- The project `qracer.toml` only picks a registered name with `default_adapter`. If it contains `[adapters.*]`, `prepare` fails with `untrusted_adapter_config` (`details.reason: project_file`), and `map validate` reports a top-level `map_invalid` with a `code: untrusted_adapter_config` entry in `details.errors[]` (with the `qracer.toml` line number). Move the table to the user config. Do not edit the project file on the user's behalf or work around it.
- The user config and `QRACER_HOME` are read only if they are owned by the user, are not symbolic links, and are not writable by group or others. Otherwise the result is `untrusted_adapter_config` (`symlink`, `wrong_type`, `not_owner`, `writable_by_others`). Leave changing permissions to the user.
- An unregistered name is `invalid_args` (`unknown_adapter`, `details.registered`).
- The program runs once per action, and on timeout (`timeout`) or output limit (`output_limit`) its child and grandchild processes are cleaned up too.
- Project `[prepare]` values (for example `wait_for_app`) apply only when the user config allows them. Otherwise a `project_prepare_ignored` warning is issued.
