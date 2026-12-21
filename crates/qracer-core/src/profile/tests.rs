use super::*;

pub(crate) const SAMPLE: &str = r#"
schema_version = 1
name = "sample-desktop"
description = "desktop app with a local API"
platforms = ["macos", "windows", "linux"]
adapter = "macos"

[vars]
log_level = "info"

[ports]
api = { host = "127.0.0.1" }

[isolation]
home = "isolated"
keychain = "env-override"
network = "allow"
writable_paths = ["${sandbox.run_dir}"]
inherit_env = ["PATH", "LANG"]

[caches.tools]
mount_into = "${sandbox.home}/tools"
mount_mode = "reflink"
verify_paths = ["bin/helper"]

[caches.tools.fingerprint]
files = ["package-lock.json"]
extract = [{ file = "versions.toml", regex = 'helper\s*=\s*"([^"]+)"' }]

[caches.tools.prepare]
command = ["/usr/bin/env", "node", "${workspace}/install.mjs", "--dest", "${cache.staging_dir}"]
cwd = "${workspace}"

[setup.seed]
command = ["/usr/bin/python3", "${workspace}/seed.py", "--out", "${sandbox.run_dir}/data.sqlite"]

[services.db]
command = ["/usr/bin/true"]

[services.api]
command = ["${workspace}/.venv/bin/server", "--port", "${ports.api}", "--tools", "${caches.tools.dir}"]
depends_on = ["db"]
env_file = "${sandbox.config_dir}/api.env"
env = { LOG_LEVEL = "${vars.log_level}" }
ready = { kind = "http", url = "http://127.0.0.1:${ports.api}/health", expect_status = [200] }
graceful_shutdown = { signal = "SIGINT", timeout_ms = 1000 }

[app]
launch_mode = "managed"
command = ["${workspace}/build/App", "--api", "http://127.0.0.1:${ports.api}"]
depends_on = ["api"]
target_template = '{"pid": ${app.pid}}'

[preflight]
connections = ["127.0.0.1:${ports.api}"]
http = [{ url = "http://127.0.0.1:${ports.api}/status", expect_status = [200, 401] }]
files = ["${sandbox.config_dir}/api.env"]
expect = ["role=button", "state=absent"]

[teardown]
on_cleanup = "keep-on-failure"
ttl_secs = 600
"#;

fn parse(text: &str) -> Result<ProfileConfig> {
    ProfileConfig::parse(text, "sample-desktop", Path::new("/p/sample-desktop.toml"))
}

fn problems(text: &str) -> Vec<String> {
    let error = parse(text).unwrap_err();
    assert_eq!(error.details["reason"], "invalid_profile", "{error}");
    error.details["problems"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|p| p.as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_else(|| vec![error.message.clone()])
}

#[test]
fn the_documented_sample_parses_with_dependencies_first() {
    let profile = parse(SAMPLE).unwrap();
    assert_eq!(profile.service_order().unwrap(), vec!["db", "api"]);
    assert_eq!(
        profile.app.as_ref().unwrap().launch_mode,
        LaunchMode::Managed
    );
    assert_eq!(profile.caches["tools"].mount_mode, MountMode::Reflink);
    assert_eq!(profile.teardown.on_cleanup, OnCleanup::KeepOnFailure);
    let review = profile.review();
    assert_eq!(
        review["commands"].as_array().unwrap().len(),
        5,
        "{review:#}"
    );
}

/// Harm if it fails: a typo in a key (say `depend_on`) is silently ignored
/// and services start in the wrong order.
#[test]
fn unknown_keys_and_schema_versions_are_refused() {
    let error =
        parse(&SAMPLE.replace("depends_on = [\"db\"]", "depend_on = [\"db\"]")).unwrap_err();
    assert!(error.message.contains("depend_on"), "{error}");
    let versions = problems(&SAMPLE.replace("schema_version = 1", "schema_version = 7"));
    assert!(versions[0].contains("schema_version 7"), "{versions:?}");
}

/// Harm if it fails: services that wait on each other never start, or the
/// daemon loops forever ordering them.
#[test]
fn a_dependency_cycle_is_refused_statically() {
    let cyclic = SAMPLE.replace(
        "[services.db]\ncommand = [\"/usr/bin/true\"]",
        "[services.db]\ncommand = [\"/usr/bin/true\"]\ndepends_on = [\"api\"]",
    );
    let found = problems(&cyclic);
    assert!(
        found.iter().any(|p| p.contains("cycle among api, db")),
        "{found:?}"
    );
    let missing = problems(&SAMPLE.replace("depends_on = [\"db\"]", "depends_on = [\"cache\"]"));
    assert!(
        missing.iter().any(|p| p.contains("no service \"cache\"")),
        "{missing:?}"
    );
}

/// Harm if it fails: a run starts with an empty argument where a port or
/// path belongs, or the staging directory leaks into the app.
#[test]
fn variables_are_checked_where_they_are_used() {
    let undefined = problems(&SAMPLE.replace("${vars.log_level}", "${vars.level}"));
    assert!(
        undefined
            .iter()
            .any(|p| p.contains("${vars.level} is not defined")),
        "{undefined:?}"
    );
    let staging = problems(&SAMPLE.replace(
        "\"--out\", \"${sandbox.run_dir}/data.sqlite\"",
        "\"--out\", \"${cache.staging_dir}\"",
    ));
    assert!(
        staging
            .iter()
            .any(|p| p.contains("[setup.seed] ${cache.staging_dir}")),
        "{staging:?}"
    );
    let pid = problems(&SAMPLE.replace("launch_mode = \"managed\"", "launch_mode = \"adapter\""));
    assert!(
        pid.iter().any(|p| p.contains("${app.pid} is not defined")),
        "{pid:?}"
    );
    let mount = problems(&SAMPLE.replace("${sandbox.home}/tools", "${caches.tools.dir}/x"));
    assert!(mount.iter().any(|p| p.contains("mount_into")), "{mount:?}");
}

/// Harm if it fails: one sandbox's port or directory ends up inside a cache
/// every other sandbox shares.
#[test]
fn shared_caches_cannot_use_sandbox_values() {
    for value in ["${sandbox.home}", "${ports.api}"] {
        let found = problems(&SAMPLE.replace(
            "\"--dest\", \"${cache.staging_dir}\"",
            &format!("\"--dest\", \"${{cache.staging_dir}}\", \"{value}\""),
        ));
        assert!(
            found
                .iter()
                .any(|p| p.contains("[caches.tools.prepare]") && p.contains(value)),
            "{found:?}"
        );
    }
}

/// Harm if it fails: a profile runs whatever `server` the PATH of the
/// moment names instead of the program the person approved.
#[test]
fn programs_are_absolute_unless_path_lookup_is_allowed() {
    let relative = SAMPLE.replace("[\"/usr/bin/true\"]", "[\"true\"]");
    let found = problems(&relative);
    assert!(
        found.iter().any(|p| p.contains("must be an absolute path")),
        "{found:?}"
    );
    let from_var = SAMPLE.replace("[\"/usr/bin/true\"]", "[\"${vars.log_level}\"]");
    let found = problems(&from_var);
    assert!(
        found
            .iter()
            .any(|p| p.contains("may use one variable only")),
        "{found:?}"
    );
    let allowed = relative.replace(
        "adapter = \"macos\"",
        "adapter = \"macos\"\nallow_path_lookup = true",
    );
    parse(&allowed).unwrap();
    for program in [
        "/usr/bin/${vars.log_level}",
        "${workspace}/${vars.log_level}",
        "${workspace}/../bin/tool",
        "${workspace}/${sandbox.home}",
    ] {
        let found = problems(&SAMPLE.replace("[\"/usr/bin/true\"]", &format!("[\"{program}\"]")));
        assert!(
            found
                .iter()
                .any(|p| p.contains("may use one variable only")),
            "{program}: {found:?}"
        );
    }
}

#[test]
fn names_ports_and_probes_are_bounded() {
    assert!(
        problems(&SAMPLE.replace("name = \"sample-desktop\"", "name = \"other\""))
            .iter()
            .any(|p| p.contains("does not match"))
    );
    assert!(
        problems(&SAMPLE.replace("{ host = \"127.0.0.1\" }", "{ host = \"10.0.0.1\" }"))
            .iter()
            .any(|p| p.contains("loopback"))
    );
    assert!(
        problems(&SAMPLE.replace("kind = \"http\", url", "kind = \"tcp\", url"))
            .iter()
            .any(|p| p.contains("needs address"))
    );
    assert!(
        problems(&SAMPLE.replace("expect_status = [200, 401]", "expect_status = [99]"))
            .iter()
            .any(|p| p.contains("not an HTTP status"))
    );
    assert!(
        problems(&SAMPLE.replace("signal = \"SIGINT\"", "signal = \"SIGKILL\""))
            .iter()
            .any(|p| p.contains("SIGKILL"))
    );
    assert!(
        problems(
            &SAMPLE
                .replace("[services.db]", "[services.app]")
                .replace("\"db\"", "\"app\"")
        )
        .iter()
        .any(|p| p.contains("reserved"))
    );
}

/// Harm if it fails: a Seatbelt policy from a file anyone can edit (the
/// workspace) decides what the sandbox may reach.
#[test]
fn custom_network_policies_come_from_the_trusted_profiles_directory() {
    let custom = SAMPLE.replace(
        "network = \"allow\"",
        "network = \"custom\"\nsandbox_template = \"desk.sb\"",
    );
    parse(&custom).unwrap();
    for bad in ["/abs/desk.sb", "../desk.sb", "desk.txt", ".sb", "a/b.sb"] {
        let found = problems(&custom.replace("\"desk.sb\"", &format!("{bad:?}")));
        assert!(
            found.iter().any(|p| p.contains("sandbox_template")),
            "{bad}: {found:?}"
        );
    }
}

/// Harm if it fails: `--var` widens where a loopback-only sandbox may write.
#[test]
fn writable_paths_cannot_be_overridden_by_vars() {
    for path in ["${vars.log_level}", "${sandbox.run_dir}/../x"] {
        let found = problems(&SAMPLE.replace(
            "writable_paths = [\"${sandbox.run_dir}\"]",
            &format!("writable_paths = [\"{path}\"]"),
        ));
        assert!(
            found.iter().any(|p| p.contains("writable_paths")),
            "{path}: {found:?}"
        );
    }
}

/// Harm if it fails: `[app].ready` is silently rejected, misses `profile trust`
/// command review, or is accepted on `launch_mode = "adapter"` where it never runs.
#[test]
fn app_ready_probe_parses_for_managed_apps_and_is_refused_for_adapter_mode() {
    let with_file = SAMPLE.replace(
        "target_template = '{\"pid\": ${app.pid}}'",
        "ready = { kind = \"file\", path = \"${sandbox.run_dir}/app.ready\", timeout_ms = 25000, interval_ms = 200 }\ntarget_template = '{\"pid\": ${app.pid}}'",
    );
    let parsed = parse(&with_file).unwrap();
    assert_eq!(
        parsed.app.as_ref().unwrap().launch_mode,
        LaunchMode::Managed
    );

    let with_cmd = SAMPLE.replace(
        "target_template = '{\"pid\": ${app.pid}}'",
        "ready = { kind = \"command\", command = [\"/usr/bin/true\"] }\ntarget_template = '{\"pid\": ${app.pid}}'",
    );
    let parsed_cmd = parse(&with_cmd).unwrap();
    let review = parsed_cmd.review();
    assert!(
        review["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["at"] == "app.ready"),
        "{review:#}"
    );

    let missing_path = SAMPLE.replace(
        "target_template = '{\"pid\": ${app.pid}}'",
        "ready = { kind = \"file\" }\ntarget_template = '{\"pid\": ${app.pid}}'",
    );
    assert!(
        problems(&missing_path)
            .iter()
            .any(|p| p.contains("[app.ready]") && p.contains("needs path")),
    );

    let adapter_mode = SAMPLE
        .replace("launch_mode = \"managed\"", "launch_mode = \"adapter\"")
        .replace(
            "command = [\"${workspace}/build/App\", \"--api\", \"http://127.0.0.1:${ports.api}\"]\n",
            "",
        )
        .replace(
            "target_template = '{\"pid\": ${app.pid}}'",
            "ready = { kind = \"file\", path = \"${sandbox.run_dir}/app.ready\" }\ntarget_template = '{\"url\": \"http://127.0.0.1:${ports.api}\"}'",
        );
    assert!(
        problems(&adapter_mode)
            .iter()
            .any(|p| p.contains("[app] ready is only used with launch_mode = \"managed\"")),
    );
}
