//! `QRACER_HOME` and the paths under it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use qracer_core::config::USER_CONFIG_FILE;
use qracer_core::profile::trust::TrustLedger;
use qracer_core::{Error, ErrorCode, Result};
use serde_json::json;

pub const HOME_ENV: &str = "QRACER_HOME";

/// Longest socket path used as is; leaves room under macOS's 104-byte limit.
const MAX_SOCKET_PATH: usize = 100;

/// Root of qracer's per-user state.
///
/// Default: macOS `~/Library/Application Support/qracer`, Linux
/// `$XDG_STATE_HOME/qracer` (`~/.local/state/qracer`), Windows
/// `%LOCALAPPDATA%\qracer`. `QRACER_HOME` overrides it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    root: PathBuf,
}

impl Home {
    /// `root` is made absolute against the current directory, and `.`
    /// components and trailing separators are dropped, so every spelling of
    /// the same directory gives the same socket, hash and evidence paths, and
    /// a daemon started in another directory finds the same home. `..` is
    /// kept, as symlinks could make removing it wrong.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let absolute = std::path::absolute(&root).unwrap_or(root);
        Home {
            root: absolute.components().collect(),
        }
    }

    pub fn from_env() -> Self {
        if let Some(root) = std::env::var_os(HOME_ENV).filter(|v| !v.is_empty()) {
            return Home::new(root);
        }
        let base = if cfg!(target_os = "macos") {
            dirs::data_dir()
        } else if cfg!(windows) {
            dirs::data_local_dir()
        } else {
            dirs::state_dir()
        };
        Home::new(base.unwrap_or_else(std::env::temp_dir).join("qracer"))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }

    /// `run/qracer.sock`, unless that path is too long for a Unix socket
    /// address (104 bytes on macOS, 108 on Linux). Then the socket goes to
    /// `$XDG_RUNTIME_DIR/qracer/<hash of QRACER_HOME>.sock`, or, without
    /// `XDG_RUNTIME_DIR`, `<temp dir>/qracer-<uid>/<hash>.sock`; either
    /// directory must be owned by the user with mode 0700.
    pub fn socket_path(&self) -> PathBuf {
        let preferred = self.run_dir().join("qracer.sock");
        if preferred.as_os_str().len() <= MAX_SOCKET_PATH {
            preferred
        } else {
            self.short_socket_dir()
                .join(format!("{:016x}.sock", self.root_hash()))
        }
    }

    fn short_socket_dir(&self) -> PathBuf {
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
            && runtime.is_absolute()
            && runtime.as_os_str().len() + 32 <= MAX_SOCKET_PATH
        {
            return runtime.join("qracer");
        }
        std::env::temp_dir().join(format!("qracer-{}", current_uid()))
    }

    /// FNV-1a hash of the home path, used to name per-home resources. On
    /// Windows, where paths ignore case, one home spelled in two cases
    /// (`C:\Users` and `c:\users`) gets one hash, hence one daemon.
    pub fn root_hash(&self) -> u64 {
        fnv1a(&root_key(&self.root.to_string_lossy(), cfg!(windows)))
    }

    pub fn lock_path(&self) -> PathBuf {
        self.run_dir().join("daemon.lock")
    }

    /// Processes the daemon's adapters started and have not been cleaned
    /// up (see `owned.rs`).
    pub fn owned_path(&self) -> PathBuf {
        self.run_dir().join("owned.json")
    }

    pub fn daemon_state_path(&self) -> PathBuf {
        self.run_dir().join("daemon-state.json")
    }

    pub fn log_path(&self) -> PathBuf {
        self.root.join("logs").join("daemon.log")
    }

    pub fn evidence_dir(&self) -> PathBuf {
        self.root.join("evidence")
    }

    /// Trusted profiles, `<name>.toml` each.
    pub fn profiles_dir(&self) -> PathBuf {
        self.root.join("profiles")
    }

    pub fn profile_path(&self, name: &str) -> PathBuf {
        self.profiles_dir().join(format!("{name}.toml"))
    }

    pub fn trust_dir(&self) -> PathBuf {
        self.root.join("trust")
    }

    /// Which template each trusted profile was installed from.
    pub fn trust_path(&self) -> PathBuf {
        self.trust_dir().join("profiles.json")
    }

    /// Persistent component caches: `<profile>/<cache>/<fingerprint>/`.
    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    /// One directory per sandbox, named by its id.
    pub fn sandboxes_dir(&self) -> PathBuf {
        self.root.join("sandboxes")
    }

    /// Creates the home, `logs/`, `evidence/`, `run/`, `profiles/`,
    /// `trust/`, `cache/`, `sandboxes/` and the socket directory, each
    /// private to the user (0700).
    pub fn ensure_dirs(&self) -> io::Result<()> {
        let mut dirs = vec![
            self.root.clone(),
            self.root.join("logs"),
            self.evidence_dir(),
            self.run_dir(),
            self.profiles_dir(),
            self.trust_dir(),
            self.cache_dir(),
            self.sandboxes_dir(),
        ];
        if let Some(socket_dir) = self.socket_path().parent()
            && !dirs.iter().any(|d| d == socket_dir)
        {
            dirs.push(socket_dir.to_path_buf());
        }
        for dir in dirs {
            create_private_dir(&dir)?;
            private_dir(&dir)?;
        }
        Ok(())
    }

    /// Refuses a socket directory that is a symlink, belongs to another user
    /// or is accessible by others, so a client never talks to a socket
    /// somebody else planted.
    pub fn check_socket_dir(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let socket = self.socket_path();
            let dir = socket.parent().unwrap_or(Path::new("/"));
            let meta = fs::symlink_metadata(dir)?;
            if !meta.is_dir() || meta.uid() != current_uid() || meta.mode() & 0o077 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{} must be a directory owned by you with mode 0700",
                        dir.display()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// `<home>/config.toml`, where the user registers adapters.
    pub fn user_config_path(&self) -> PathBuf {
        self.root.join(USER_CONFIG_FILE)
    }

    /// The text of [`Self::user_config_path`], or `None` when there is no
    /// such file.
    ///
    /// Adapter settings decide what qracer executes, so the file and the home
    /// directory must belong to the current user, must not be symlinks and
    /// must not be writable by group or others; otherwise this fails with
    /// `untrusted_adapter_config`. Windows: neither may be a reparse point
    /// (symlink or junction), the owner SID must be the current user and no
    /// ACE may let anyone but the user, SYSTEM or Administrators write (see
    /// `acl.rs`).
    pub fn read_user_config(&self) -> Result<Option<String>> {
        let path = self.user_config_path();
        self.read_trusted(&path, &[], Subject::AdapterConfig)?
            .map(|bytes| {
                String::from_utf8(bytes).map_err(|e| unreadable(&path, &io::Error::other(e)))
            })
            .transpose()
    }

    /// The bytes of the trusted profile `name`, or `None` when it is not
    /// installed. The checks of [`Self::read_user_config`] apply to the
    /// file, `profiles/` and the home; a failure is `untrusted_profile`.
    pub fn read_trusted_profile(&self, name: &str) -> Result<Option<Vec<u8>>> {
        if !qracer_core::map::is_valid_id(name) {
            return Err(Error::invalid_args(format!(
                "profile name {name:?} must match [a-z0-9][a-z0-9.-]*"
            )));
        }
        self.read_trusted(
            &self.profile_path(name),
            &[self.profiles_dir()],
            Subject::Profile,
        )
    }

    /// The Seatbelt profile `file` in `profiles/` named by a profile's
    /// `sandbox_template`, read with the checks of a trusted profile.
    pub fn read_trusted_sandbox_template(&self, file: &str) -> Result<Option<Vec<u8>>> {
        if !qracer_core::profile::is_sandbox_template_name(file) {
            return Err(Error::invalid_args(format!(
                "sandbox_template {file:?} must be the file name of a *.sb file"
            )));
        }
        self.read_trusted(
            &self.profiles_dir().join(file),
            &[self.profiles_dir()],
            Subject::Profile,
        )
    }

    /// `trust/profiles.json`, read with the same checks; empty when missing.
    pub fn read_trust_ledger(&self) -> Result<TrustLedger> {
        match self.read_trusted(&self.trust_path(), &[self.trust_dir()], Subject::Profile)? {
            None => Ok(TrustLedger::new()),
            Some(bytes) => TrustLedger::parse(&String::from_utf8_lossy(&bytes)),
        }
    }

    /// Writes `bytes` to `path` under the home at once (a private sibling,
    /// then rename), creating private parent directories. Uses a per-call
    /// monotonic sequence number alongside the PID so concurrent writes within
    /// the same process never collide on the same staging file.
    pub fn write_private(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

        let failed =
            |e: io::Error| Error::invalid_args(format!("cannot write {}: {e}", path.display()));
        let parent = path
            .parent()
            .ok_or_else(|| failed(io::Error::other("no parent directory")))?;
        create_private_dir(parent).map_err(failed)?;
        let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let staged = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&staged).map_err(failed)?;
        let result = (|| {
            let mut file = file;
            file.write_all(bytes).map_err(failed)?;
            file.sync_all().map_err(failed)?;
            drop(file);
            crate::private::restrict(&staged).map_err(failed)?;
            fs::rename(&staged, path).map_err(failed)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&staged);
        }
        result
    }

    /// Reads `path` if it and the home (and `dirs` between them) belong to
    /// the user, are not links and are writable only by the user.
    fn read_trusted(
        &self,
        path: &Path,
        dirs: &[PathBuf],
        subject: Subject,
    ) -> Result<Option<Vec<u8>>> {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unreadable(path, &error)),
            Ok(_) => {}
        }
        let mut parents = vec![self.root.clone()];
        parents.extend(dirs.iter().cloned());
        #[cfg(unix)]
        {
            use std::io::Read;
            use std::os::unix::fs::OpenOptionsExt;
            let uid = current_uid();
            for dir in &parents {
                let meta = fs::symlink_metadata(dir).map_err(|e| unreadable(dir, &e))?;
                check_trusted(dir, &meta, Kind::Dir, uid, subject)?;
            }
            // O_NOFOLLOW and fstat: the checked file is the one read.
            let mut file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
                .map_err(|e| {
                    if e.raw_os_error() == Some(libc::ELOOP) {
                        untrusted(path, "symlink", "is a symlink", subject)
                    } else {
                        unreadable(path, &e)
                    }
                })?;
            let meta = file.metadata().map_err(|e| unreadable(path, &e))?;
            check_trusted(path, &meta, Kind::File, uid, subject)?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|e| unreadable(path, &e))?;
            Ok(Some(bytes))
        }
        #[cfg(windows)]
        {
            use std::io::Read;
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            let user = crate::win::current_user_sid().map_err(|e| unreadable(&self.root, &e))?;
            for dir in &parents {
                // Open without following reparse points; the checked handle is the one read.
                let handle = fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(dir)
                    .map_err(|e| unreadable(dir, &e))?;
                check_trusted_handle(dir, &handle, Kind::Dir, &user, subject)?;
            }
            let mut file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
                .map_err(|e| unreadable(path, &e))?;
            check_trusted_handle(path, &file, Kind::File, &user, subject)?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|e| unreadable(path, &e))?;
            Ok(Some(bytes))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (parents, subject);
            fs::read(path).map(Some).map_err(|e| unreadable(path, &e))
        }
    }

    /// The PID recorded in the lock file by the daemon holding it.
    pub fn recorded_pid(&self) -> Option<u32> {
        fs::read_to_string(self.lock_path())
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

fn unreadable(path: &Path, error: &io::Error) -> Error {
    Error::invalid_args(format!("cannot read {}: {error}", path.display()))
}

/// What a trusted file decides, which names the error of a failed check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Subject {
    AdapterConfig,
    Profile,
}

fn untrusted(path: &Path, reason: &str, problem: &str, subject: Subject) -> Error {
    let fix = if cfg!(windows) {
        "icacls"
    } else {
        "chmod go-w"
    };
    let (code, what) = match subject {
        Subject::AdapterConfig => (
            ErrorCode::UntrustedAdapterConfig,
            "adapter settings decide what qracer executes, so the user config and its directory",
        ),
        Subject::Profile => (
            ErrorCode::UntrustedProfile,
            "profiles decide what qracer executes, so a profile, its trust record and their directories",
        ),
    };
    Error::new(
        code,
        format!(
            "{} {problem}; {what} must be owned by you, not symlinks, and writable only by you ({fix})",
            path.display()
        ),
    )
    .with_details(json!({"path": path, "reason": reason}))
}

#[cfg(any(unix, windows))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
}

/// Refuses symlinks (and on Windows other name-surrogate reparse points such
/// as junctions) and entries of the wrong type.
#[cfg(any(unix, windows))]
fn check_shape(path: &Path, meta: &fs::Metadata, kind: Kind, subject: Subject) -> Result<()> {
    if meta.file_type().is_symlink() {
        return Err(untrusted(path, "symlink", "is a symlink", subject));
    }
    let right_kind = match kind {
        Kind::File => meta.is_file(),
        Kind::Dir => meta.is_dir(),
    };
    if !right_kind {
        let expected = match kind {
            Kind::File => "is not a regular file",
            Kind::Dir => "is not a directory",
        };
        return Err(untrusted(path, "wrong_type", expected, subject));
    }
    Ok(())
}

/// Type, owner and DACL checks of an open file or directory (Windows).
#[cfg(windows)]
fn check_trusted_handle(
    path: &Path,
    file: &fs::File,
    kind: Kind,
    user: &str,
    subject: Subject,
) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    let meta = file.metadata().map_err(|e| unreadable(path, &e))?;
    check_shape(path, &meta, kind, subject)?;
    let (owner, dacl) =
        crate::win::file_security(file.as_raw_handle()).map_err(|e| unreadable(path, &e))?;
    crate::acl::judge(&owner, user, dacl.as_deref())
        .map_err(|(reason, problem)| untrusted(path, reason, &problem, subject))
}

/// Owner, type and write permission checks for the user config and its directory.
#[cfg(unix)]
fn check_trusted(
    path: &Path,
    meta: &fs::Metadata,
    kind: Kind,
    uid: u32,
    subject: Subject,
) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    check_shape(path, meta, kind, subject)?;
    if meta.uid() != uid {
        return Err(untrusted(
            path,
            "not_owner",
            &format!("belongs to uid {}, not to you (uid {uid})", meta.uid()),
            subject,
        ));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(untrusted(
            path,
            "writable_by_others",
            &format!(
                "is writable by group or others (mode {:o})",
                meta.mode() & 0o777
            ),
            subject,
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
pub(crate) fn current_uid() -> u32 {
    0
}

/// Creates `dir` and missing parents private to the user from the start
/// (see [`crate::private`]).
fn create_private_dir(dir: &Path) -> io::Result<()> {
    crate::private::create_dir_all(dir)
}

/// Makes `dir` accessible to the owner only; refuses symlinks and
/// directories owned by someone else.
fn private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir() || meta.uid() != current_uid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} must be a directory owned by you (not a symlink)",
                    dir.display()
                ),
            ));
        }
        if meta.mode() & 0o777 != 0o700 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// The text a home path is hashed by.
fn root_key(path: &str, case_insensitive: bool) -> String {
    if case_insensitive {
        path.to_lowercase()
    } else {
        path.to_owned()
    }
}

fn fnv1a(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_only_matters_where_paths_are_case_sensitive() {
        let (upper, lower) = (r"C:\Users\Ann\.qracer", r"c:\users\ann\.QRACER");
        assert_eq!(fnv1a(&root_key(upper, true)), fnv1a(&root_key(lower, true)));
        assert_ne!(
            fnv1a(&root_key(upper, false)),
            fnv1a(&root_key(lower, false))
        );
        // The hash itself is unchanged for a path already in lower case.
        assert_eq!(root_key("/tmp/q", true), "/tmp/q");
        let home = Home::new(std::env::current_dir().unwrap().join("Qh-Case"));
        let other = Home::new(std::env::current_dir().unwrap().join("qh-case"));
        assert_eq!(home.root_hash() == other.root_hash(), cfg!(windows));
    }

    #[test]
    fn relative_and_trailing_separator_spellings_are_normalized() {
        let cwd = std::env::current_dir().unwrap();
        let plain = Home::new(cwd.join("qh-home"));
        for spelling in ["qh-home", "qh-home/", "./qh-home", "./qh-home/."] {
            let home = Home::new(spelling);
            assert!(home.root().is_absolute(), "{spelling}");
            assert_eq!(home, plain, "{spelling}");
            assert_eq!(home.root_hash(), plain.root_hash(), "{spelling}");
            assert_eq!(home.socket_path(), plain.socket_path(), "{spelling}");
            assert!(home.evidence_dir().is_absolute(), "{spelling}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_dirs_makes_private_dirs_and_socket_dir_check_passes() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let home = Home::new(temp.path().join("home"));
        assert_eq!(
            home.check_socket_dir().unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        home.ensure_dirs().unwrap();
        for dir in [
            home.root().to_path_buf(),
            home.run_dir(),
            home.evidence_dir(),
        ] {
            let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", dir.display());
        }
        home.check_socket_dir().unwrap();
        fs::set_permissions(home.run_dir(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            home.check_socket_dir().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_dirs_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            private_dir(&link).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[cfg(unix)]
    #[test]
    fn user_config_is_read_only_when_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let home = Home::new(temp.path().join("home"));
        home.ensure_dirs().unwrap();
        assert_eq!(home.read_user_config().unwrap(), None, "no file, no config");

        let path = home.user_config_path();
        fs::write(&path, "schema_version = 1\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            home.read_user_config().unwrap().as_deref(),
            Some("schema_version = 1\n")
        );

        let refused = |home: &Home| {
            let error = home.read_user_config().unwrap_err();
            assert_eq!(error.code, ErrorCode::UntrustedAdapterConfig, "{error}");
            error.details["reason"].as_str().unwrap().to_owned()
        };
        fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
        assert_eq!(refused(&home), "writable_by_others");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o646)).unwrap();
        assert_eq!(refused(&home), "writable_by_others");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        home.read_user_config().unwrap();

        fs::set_permissions(home.root(), fs::Permissions::from_mode(0o777)).unwrap();
        let error = home.read_user_config().unwrap_err();
        assert_eq!(error.details["reason"], "writable_by_others");
        assert_eq!(error.details["path"], json!(home.root()));
        fs::set_permissions(home.root(), fs::Permissions::from_mode(0o700)).unwrap();

        // A symlink in place of the file, even to a private file.
        let real = temp.path().join("real.toml");
        fs::write(&real, "schema_version = 1\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        assert_eq!(refused(&home), "symlink");
        fs::remove_file(&path).unwrap();

        // A symlinked home.
        fs::write(&path, "schema_version = 1\n").unwrap();
        let linked = temp.path().join("linked-home");
        std::os::unix::fs::symlink(home.root(), &linked).unwrap();
        assert_eq!(refused(&Home::new(&linked)), "symlink");
    }

    #[cfg(unix)]
    #[test]
    fn user_config_of_another_user_is_refused() {
        // The check itself: a file owned by us is refused when another uid
        // is expected (chown to another user needs root).
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        fs::write(&path, "").unwrap();
        let meta = fs::symlink_metadata(&path).unwrap();
        let error = check_trusted(
            &path,
            &meta,
            Kind::File,
            current_uid() + 1,
            Subject::AdapterConfig,
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::UntrustedAdapterConfig);
        assert_eq!(error.details["reason"], "not_owner");
        check_trusted(
            &path,
            &meta,
            Kind::File,
            current_uid(),
            Subject::AdapterConfig,
        )
        .unwrap();
        let error = check_trusted(
            temp.path(),
            &meta,
            Kind::Dir,
            current_uid(),
            Subject::AdapterConfig,
        )
        .unwrap_err();
        assert_eq!(error.details["reason"], "wrong_type");
    }

    /// Harm if it fails: a profile another user (or a group member) can
    /// rewrite, or a symlink to one in a cloned repository, decides what
    /// the daemon runs.
    #[cfg(unix)]
    #[test]
    fn profiles_and_their_trust_record_are_read_only_when_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let home = Home::new(temp.path().join("home"));
        home.ensure_dirs().unwrap();
        for dir in [
            home.profiles_dir(),
            home.trust_dir(),
            home.cache_dir(),
            home.sandboxes_dir(),
        ] {
            let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", dir.display());
        }
        assert_eq!(home.read_trusted_profile("app").unwrap(), None);
        assert_eq!(home.read_trust_ledger().unwrap(), TrustLedger::new());
        home.write_private(&home.profile_path("app"), b"schema_version = 1\n")
            .unwrap();
        let mode = fs::metadata(home.profile_path("app"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(
            home.read_trusted_profile("app").unwrap().unwrap(),
            b"schema_version = 1\n"
        );

        let refused = |home: &Home| {
            let error = home.read_trusted_profile("app").unwrap_err();
            assert_eq!(error.code, ErrorCode::UntrustedProfile, "{error}");
            error.details["reason"].as_str().unwrap().to_owned()
        };
        fs::set_permissions(home.profile_path("app"), fs::Permissions::from_mode(0o660)).unwrap();
        assert_eq!(refused(&home), "writable_by_others");
        fs::set_permissions(home.profile_path("app"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(home.profiles_dir(), fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(refused(&home), "writable_by_others");
        fs::set_permissions(home.profiles_dir(), fs::Permissions::from_mode(0o700)).unwrap();

        let outside = temp.path().join("template.toml");
        fs::write(&outside, "schema_version = 1\n").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(home.profile_path("app")).unwrap();
        std::os::unix::fs::symlink(&outside, home.profile_path("app")).unwrap();
        assert_eq!(refused(&home), "symlink");
        assert!(home.read_trusted_profile("../app").is_err());
    }

    #[test]
    fn short_home_uses_run_dir_and_long_home_falls_back() {
        let short = Home::new("/tmp/q");
        // "/tmp/q" is absolute on Unix and gets the current drive on Windows.
        let root = std::path::absolute("/tmp/q").unwrap();
        assert_eq!(short.socket_path(), root.join("run").join("qracer.sock"));
        #[cfg(unix)]
        assert_eq!(short.socket_path(), PathBuf::from("/tmp/q/run/qracer.sock"));

        let long = Home::new(format!("/tmp/{}", "x".repeat(120)));
        let path = long.socket_path();
        assert!(
            path.as_os_str().len() <= MAX_SOCKET_PATH,
            "{}",
            path.display()
        );
        assert!(path.to_string_lossy().ends_with(".sock"));
        assert_ne!(
            path,
            Home::new(format!("/tmp/{}", "y".repeat(120))).socket_path()
        );
    }
}
