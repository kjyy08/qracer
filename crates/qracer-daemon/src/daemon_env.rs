//! The environment the daemon starts with: only the variables an allowlist
//! names, with the values of the command that starts it. The allowlist is
//! the platform's built-in names, the user config's `[daemon] inherit_env`
//! and the `[isolation] inherit_env` of every trusted profile.

use std::ffi::{OsStr, OsString};

use qracer_core::config::UserConfig;
use qracer_core::profile::Platform;

use crate::home::Home;

const UNIX: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "XDG_RUNTIME_DIR",
    "LANG",
    "LANGUAGE",
    "LC_*",
    "TZ",
    "QRACER_*",
];

const MACOS: &[&str] = &["__CF_USER_TEXT_ENCODING"];

const LINUX: &[&str] = &[
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "DBUS_SESSION_BUS_ADDRESS",
];

const WINDOWS: &[&str] = &[
    "PATH",
    "PATHEXT",
    "ComSpec",
    "SystemRoot",
    "SystemDrive",
    "windir",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "USERNAME",
    "USERDOMAIN",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ALLUSERSPROFILE",
    "PUBLIC",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "CommonProgramW6432",
    "COMPUTERNAME",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "OS",
    "LANG",
    "LC_*",
    "TZ",
    "QRACER_*",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    Name(String),
    Prefix(String),
}

/// The variable names the daemon may get; Windows compares them without case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvAllowlist {
    entries: Vec<Entry>,
    ignore_case: bool,
    /// Why the user config or a trusted profile added nothing.
    pub problems: Vec<String>,
}

impl EnvAllowlist {
    /// The built-in names of `platform`; `None` (another Unix) gets the Unix ones.
    pub fn builtin(platform: Option<Platform>) -> Self {
        let lists: &[&[&str]] = match platform {
            Some(Platform::Windows) => &[WINDOWS],
            Some(Platform::Macos) => &[UNIX, MACOS],
            Some(Platform::Linux) => &[UNIX, LINUX],
            None => &[UNIX],
        };
        EnvAllowlist {
            entries: Vec::new(),
            ignore_case: platform == Some(Platform::Windows),
            problems: Vec::new(),
        }
        .with_patterns(lists.iter().flat_map(|list| list.iter().copied()))
    }

    /// Adds names, and prefixes written with a trailing `*`.
    pub fn with_patterns<S: AsRef<str>>(mut self, patterns: impl IntoIterator<Item = S>) -> Self {
        for pattern in patterns {
            let pattern = pattern.as_ref();
            self.entries.push(match pattern.strip_suffix('*') {
                Some(prefix) => Entry::Prefix(prefix.to_owned()),
                None => Entry::Name(pattern.to_owned()),
            });
        }
        self
    }

    /// Adds exact names (a `*` in them is part of the name).
    pub fn with_names<S: AsRef<str>>(mut self, names: impl IntoIterator<Item = S>) -> Self {
        self.entries.extend(
            names
                .into_iter()
                .map(|name| Entry::Name(name.as_ref().to_owned())),
        );
        self
    }

    pub fn allows(&self, name: &OsStr) -> bool {
        let Some(name) = name.to_str() else {
            return false;
        };
        let fold = |text: &str| {
            if self.ignore_case {
                text.to_ascii_uppercase()
            } else {
                text.to_owned()
            }
        };
        let name = fold(name);
        self.entries.iter().any(|entry| match entry {
            Entry::Name(allowed) => fold(allowed) == name,
            Entry::Prefix(prefix) => name.starts_with(&fold(prefix)),
        })
    }

    /// The variables of `vars` this list allows, names and values unchanged.
    pub fn filter(
        &self,
        vars: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Vec<(OsString, OsString)> {
        vars.into_iter()
            .filter(|(name, _)| self.allows(name))
            .collect()
    }
}

/// The allowlist of the daemon of `home`: the built-in names of this
/// platform, `[daemon] inherit_env` of the user config and `[isolation]
/// inherit_env` of every trusted profile. A user config or profile that
/// cannot be read adds nothing and is reported in `problems`, so the daemon
/// still starts (and `daemon status` and `daemon stop` still work).
pub fn allowed_names(home: &Home) -> EnvAllowlist {
    let mut allowed = EnvAllowlist::builtin(Platform::current());
    let config = home.read_user_config().and_then(|text| {
        text.map(|text| UserConfig::parse(&text, &home.user_config_path()))
            .transpose()
    });
    match config {
        Ok(Some(config)) => allowed = allowed.with_patterns(&config.daemon.inherit_env),
        Ok(None) => {}
        Err(error) => allowed.problems.push(error.message),
    }
    for name in profile_names(home) {
        match crate::sandboxes::load_profile(home, &name) {
            Ok((profile, _)) => allowed = allowed.with_names(&profile.isolation.inherit_env),
            Err(error) => allowed.problems.push(error.message),
        }
    }
    allowed
}

/// The names of the profiles installed in `profiles/`.
fn profile_names(home: &Home) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(home.profiles_dir()) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".toml")
                .filter(|stem| qracer_core::map::is_valid_id(stem))
                .map(str::to_owned)
        })
        .collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).into(), (*value).into()))
            .collect()
    }

    #[test]
    fn only_allowed_caller_variables_pass_with_their_values() {
        let caller = vars(&[
            ("PATH", "/opt/bin:/usr/bin"),
            ("HOME", "/Users/me"),
            ("LANG", "ko_KR.UTF-8"),
            ("LC_CTYPE", "UTF-8"),
            ("TMPDIR", "/var/folders/x/T/"),
            ("XDG_RUNTIME_DIR", "/run/user/501"),
            ("QRACER_LOG", "debug"),
            ("UNLISTED_CALLER_MARKER", "1515"),
            ("SOME_TOKEN", "secret"),
            ("path", "/lowercase"),
        ]);
        let kept = EnvAllowlist::builtin(Some(Platform::Macos)).filter(caller.clone());
        assert_eq!(kept, caller[..7].to_vec());
    }

    #[test]
    fn windows_names_ignore_case_and_keep_their_spelling() {
        let caller = vars(&[
            ("Path", "C:\\Windows"),
            ("SYSTEMROOT", "C:\\Windows"),
            ("LocalAppData", "C:\\Users\\me\\AppData\\Local"),
            ("ProgramFiles(x86)", "C:\\Program Files (x86)"),
            ("qracer_log", "debug"),
            ("Foo", "bar"),
        ]);
        let kept = EnvAllowlist::builtin(Some(Platform::Windows)).filter(caller.clone());
        assert_eq!(kept, caller[..5].to_vec());
        let unix = EnvAllowlist::builtin(Some(Platform::Linux));
        assert!(!unix.allows(OsStr::new("Path")));
        assert!(unix.allows(OsStr::new("DISPLAY")));
        assert!(!EnvAllowlist::builtin(None).allows(OsStr::new("DISPLAY")));
    }

    #[test]
    fn patterns_and_names_extend_the_list() {
        let allowed = EnvAllowlist::builtin(Some(Platform::Macos))
            .with_patterns(["SSH_AUTH_SOCK", "MY_TOOL_*"])
            .with_names(["PROFILE_DECLARED_VAR", "ODD*"]);
        for name in [
            "LC_ALL",
            "QRACER_DAEMON_IDLE_SECS",
            "SSH_AUTH_SOCK",
            "MY_TOOL_SOCKET",
            "PROFILE_DECLARED_VAR",
            "ODD*",
        ] {
            assert!(allowed.allows(OsStr::new(name)), "{name}");
        }
        for name in ["SSH_AUTH_SOCKET", "MY_TOOL", "ODDITY", "DISPLAY"] {
            assert!(!allowed.allows(OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn the_user_config_and_trusted_profiles_extend_the_list() {
        let dir = tempfile::tempdir().unwrap();
        crate::private::restrict(dir.path()).unwrap();
        let home = Home::new(dir.path());
        home.ensure_dirs().unwrap();
        home.write_private(
            &home.user_config_path(),
            b"schema_version = 1\n[daemon]\ninherit_env = [\"MY_TOOL_*\"]\n",
        )
        .unwrap();
        home.write_private(
            &home.profile_path("app"),
            b"schema_version = 1\nplatforms = [\"macos\", \"linux\"]\nadapter = \"fake\"\n[isolation]\ninherit_env = [\"PROFILE_DECLARED_VAR\"]\n",
        )
        .unwrap();
        let allowed = allowed_names(&home);
        assert!(allowed.problems.is_empty(), "{:?}", allowed.problems);
        assert!(allowed.allows(OsStr::new("MY_TOOL_SOCKET")));
        assert!(allowed.allows(OsStr::new("PROFILE_DECLARED_VAR")));
        assert!(!allowed.allows(OsStr::new("UNLISTED_CALLER_MARKER")));

        home.write_private(
            &home.user_config_path(),
            b"schema_version = 1\n[daemon]\ninherit_env = [\"*\"]\n",
        )
        .unwrap();
        let broken = allowed_names(&home);
        assert_eq!(broken.problems.len(), 1, "{:?}", broken.problems);
        assert!(!broken.allows(OsStr::new("MY_TOOL_SOCKET")));
        assert!(broken.allows(OsStr::new("PROFILE_DECLARED_VAR")));
        assert!(broken.allows(OsStr::new("PATH")));
    }
}
