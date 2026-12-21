//! Persistent component caches: `$QRACER_HOME/cache/<profile>/<id>/<fp>/`.
//!
//! The fingerprint `<fp>` (16 hex digits of a SHA-256) covers the files and
//! regex captures the profile names, its prepare command and its vars, so a
//! new component version gets a new directory. The first sandbox that
//! misses takes `<fp>.lock` (`flock` / `LockFileEx`), checks again, fills a
//! staging directory with the prepare command, verifies it, writes
//! `.ready.json` and renames it into place; everyone waiting then hits.
//! A ready entry is read only, and a hit checks `.ready.json` again (the
//! verify digests and a digest of every path, its kind and permissions,
//! and every file's content;
//! a changed entry is prepared again), so a sandbox with hard links or a
//! symlink into it cannot quietly change what the next one gets. Removing
//! a sandbox only makes its directories writable, never a file that may be
//! a hard link into an entry. Each sandbox gets its own copy: an APFS clone
//! (`clonefile`) where it can, hard links or a plain copy elsewhere. A
//! sandbox that links the entry itself (`symlink-ro`) keeps a shared lock
//! on `<fp>.lock`, so `prune` (which removes under the exclusive lock)
//! leaves the entry alone while the sandbox runs.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use qracer_core::evidence::now;
use qracer_core::profile::trust::sha256_hex;
use qracer_core::profile::{CacheSpec, MountMode, TemplateContext};
use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};

use super::service::{CommandLine, failed, run_once, working_dir};

pub const READY_FILE: &str = ".ready.json";
/// What `${cache.staging_dir}` stands for while the fingerprint is taken:
/// the staging directory does not exist yet, so nothing named in it is a
/// workspace input.
const STAGING_PLACEHOLDER: &str = "/.qracer-cache-staging-not-created";
static STAGING: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct CacheStore {
    root: PathBuf,
}

/// Where a cache entry stands.
#[derive(Debug)]
pub struct CacheEntry {
    pub fingerprint: String,
    pub dir: PathBuf,
    /// False on a hit.
    pub prepared: bool,
    pub lease: CacheLease,
}

/// A shared lock on an entry's `<fp>.lock`: while one is held, `prune`
/// leaves the entry alone and a rebuild waits. A sandbox keeps it while its
/// mount refers to the entry (`symlink-ro`).
#[derive(Debug)]
pub struct CacheLease {
    _file: File,
}

impl CacheStore {
    pub fn new(root: PathBuf) -> Self {
        CacheStore { root }
    }

    pub fn component_dir(&self, profile: &str, id: &str) -> PathBuf {
        self.root.join(profile).join(id)
    }

    /// The fingerprint of cache `spec` for the workspace and vars in `ctx`.
    pub fn fingerprint(
        spec: &CacheSpec,
        ctx: &TemplateContext,
        vars: &serde_json::Map<String, Value>,
    ) -> Result<String> {
        let workspace = PathBuf::from(ctx.get("workspace").unwrap_or_default());
        let resolve = |text: &str| -> Result<PathBuf> {
            let path = PathBuf::from(ctx.render(text)?);
            Ok(if path.is_absolute() {
                path
            } else {
                workspace.join(path)
            })
        };
        let mut input = String::from("qracer-cache-v1\n");
        input.push_str(&format!("prepare\0{}\n", json!(spec.prepare)));
        input.push_str(&format!("verify\0{}\n", json!(spec.verify_paths)));
        input.push_str(&format!("vars\0{}\n", Value::Object(vars.clone())));
        let unprepared = ctx.clone().with(
            qracer_core::profile::CACHE_STAGING_VARIABLE,
            STAGING_PLACEHOLDER,
        );
        let named = unprepared.render_all(&spec.prepare.command)?;
        let cwd =
            working_dir(&unprepared, spec.prepare.cwd.as_deref())?.unwrap_or(workspace.clone());
        for (index, arg) in named.iter().enumerate() {
            let path = Path::new(arg);
            let named_file = if path.is_absolute() {
                path.starts_with(&workspace).then(|| path.to_path_buf())
            } else {
                Some(cwd.join(path))
            };
            if let Some(path) =
                named_file.filter(|path| !path.starts_with(STAGING_PLACEHOLDER) && path.is_file())
            {
                let digest = std::fs::read(&path)
                    .map(|bytes| sha256_hex(&bytes))
                    .unwrap_or_else(|_| "unreadable".into());
                input.push_str(&format!("argument\0{index}\0{digest}\n"));
            }
        }
        for file in &spec.fingerprint.files {
            let path = resolve(file)?;
            let digest = std::fs::read(&path)
                .map(|bytes| sha256_hex(&bytes))
                .unwrap_or_else(|_| "missing".into());
            input.push_str(&format!("file\0{file}\0{digest}\n"));
        }
        for extract in &spec.fingerprint.extract {
            let path = resolve(&extract.file)?;
            let regex = regex::Regex::new(&extract.regex)
                .map_err(|e| Error::invalid_args(format!("bad regex {:?}: {e}", extract.regex)))?;
            let captures = match std::fs::read_to_string(&path) {
                Ok(text) => regex
                    .captures_iter(&text)
                    .flat_map(|found| {
                        found
                            .iter()
                            .skip(1)
                            .map(|group| group.map_or("", |g| g.as_str()).to_owned())
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
                    .join("\0"),
                Err(_) => "missing".into(),
            };
            input.push_str(&format!(
                "extract\0{}\0{}\0{captures}\n",
                extract.file, extract.regex
            ));
        }
        Ok(sha256_hex(input.as_bytes())[..16].to_owned())
    }

    pub fn entry_dir(&self, profile: &str, id: &str, fingerprint: &str) -> PathBuf {
        self.component_dir(profile, id).join(fingerprint)
    }

    pub fn is_ready(dir: &Path) -> bool {
        dir.join(READY_FILE).is_file()
    }

    /// Ready, nothing below it changed since, and every file `.ready.json`
    /// lists still has its digest.
    pub fn is_intact(dir: &Path) -> bool {
        let Ok(text) = std::fs::read(dir.join(READY_FILE)) else {
            return false;
        };
        let Ok(ready) = serde_json::from_slice::<Value>(&text) else {
            return false;
        };
        let tree = ready["tree"].as_str();
        if !tree.is_some_and(|tree| tree_digest(dir).is_ok_and(|now| now == tree)) {
            return false;
        }
        ready["verify"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|item| {
                let (Some(path), Some(digest)) = (item["path"].as_str(), item["sha256"].as_str())
                else {
                    return false;
                };
                let target = dir.join(path);
                if digest == "directory" {
                    target.is_dir()
                } else {
                    std::fs::read(&target).is_ok_and(|bytes| sha256_hex(&bytes) == digest)
                }
            })
    }

    /// The ready entry of the inputs' current fingerprint (`fingerprint`
    /// computes it), prepared first when missing (or always with `rebuild`,
    /// for `--clean-cache`), with a [`CacheLease`] on it. `prepare` builds
    /// the command line from the staging and work directories; only one
    /// caller per entry runs it at a time, across processes, and not while
    /// anyone holds a lease on it. The fingerprint is taken again once the
    /// exclusive lock is held and again before the result is moved into
    /// place: inputs that changed while waiting or preparing move on to the
    /// entry of their new fingerprint, so an entry never holds what other
    /// inputs built.
    pub async fn ensure(
        &self,
        profile: &str,
        id: &str,
        spec: &CacheSpec,
        fingerprint: impl Fn() -> Result<String>,
        rebuild: bool,
        mut prepare: impl FnMut(&Path, &Path) -> Result<CommandLine>,
    ) -> Result<CacheEntry> {
        let component = self.component_dir(profile, id);
        crate::private::create_dir_all(&component)
            .map_err(|e| cache_failed(id, format!("cannot create {}: {e}", component.display())))?;
        let wait = Duration::from_secs(spec.timeout_secs) + Duration::from_secs(5);
        let mut current = fingerprint()?;
        let mut changes = 0;
        let mut deadline = Instant::now() + wait;
        let mut rebuild = rebuild;
        let mut prepared = false;
        loop {
            let dir = self.entry_dir(profile, id, &current);
            let lock_path = component.join(format!("{current}.lock"));
            let shared = open_lock(&lock_path, id)?;
            if !rebuild && taken(shared.try_lock_shared(), &lock_path, id)? && Self::is_intact(&dir)
            {
                return Ok(CacheEntry {
                    fingerprint: current,
                    dir,
                    prepared,
                    lease: CacheLease { _file: shared },
                });
            }
            drop(shared);
            let exclusive = open_lock(&lock_path, id)?;
            if taken(exclusive.try_lock(), &lock_path, id)? {
                let mut changed = Some(fingerprint()?).filter(|now| *now != current);
                if changed.is_none() && (rebuild || !Self::is_intact(&dir)) {
                    match fill(&dir, id, spec, &mut prepare, &fingerprint).await? {
                        Filled::Published => {
                            prepared = true;
                            rebuild = false;
                        }
                        Filled::InputsChanged(now) => changed = Some(now),
                    }
                } else if changed.is_none() {
                    rebuild = false;
                }
                if let Some(now) = changed {
                    changes += 1;
                    if changes > MAX_INPUT_CHANGES {
                        return Err(cache_failed(
                            id,
                            format!(
                                "its inputs changed {changes} times while it was prepared; a prepare command must not change the files it names"
                            ),
                        ));
                    }
                    current = now;
                    deadline = Instant::now() + wait;
                }
                continue;
            }
            drop(exclusive);
            if Instant::now() >= deadline {
                return Err(Error::new(
                    ErrorCode::Timeout,
                    format!(
                        "cache {id}: a preparation or a running sandbox held {} for {} s",
                        lock_path.display(),
                        wait.as_secs()
                    ),
                )
                .with_details(json!({"reason": "cache_locked", "step": format!("cache:{id}")})));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Ready fingerprints of a component, newest first.
    pub fn ready_entries(
        &self,
        profile: &str,
        id: &str,
    ) -> Vec<(String, PathBuf, std::time::SystemTime)> {
        let mut entries: Vec<_> = std::fs::read_dir(self.component_dir(profile, id))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = entry.path();
                let ready = path.join(READY_FILE);
                (name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit()) && ready.is_file())
                    .then(|| {
                        let modified = std::fs::metadata(&ready)
                            .and_then(|m| m.modified())
                            .unwrap_or(std::time::UNIX_EPOCH);
                        (name, path, modified)
                    })
            })
            .collect();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.2));
        entries
    }

    /// Removes ready entries of a component other than `current` beyond the
    /// newest `keep`. An entry being prepared or leased is left alone: each
    /// is removed under its exclusive lock.
    pub fn prune(
        &self,
        profile: &str,
        id: &str,
        current: Option<&str>,
        keep: usize,
    ) -> Vec<PathBuf> {
        let component = self.component_dir(profile, id);
        let mut kept = 0;
        let mut removed = Vec::new();
        for (name, path, _) in self.ready_entries(profile, id) {
            if Some(name.as_str()) == current {
                continue;
            }
            if kept < keep {
                kept += 1;
                continue;
            }
            let Ok(lock) = open_lock(&component.join(format!("{name}.lock")), id) else {
                continue;
            };
            if lock.try_lock().is_ok() && remove_tree(&path).is_ok() {
                let _ = std::fs::remove_file(component.join(format!("{name}.log")));
                removed.push(path);
            }
            drop(lock);
        }
        removed
    }
}

/// How many times [`CacheStore::ensure`] follows changed inputs before it
/// gives up.
const MAX_INPUT_CHANGES: usize = 3;

/// What [`fill`] did with what it prepared.
enum Filled {
    Published,
    /// The inputs' fingerprint is this one now: the result was discarded.
    InputsChanged(String),
}

/// Prepares entry `dir` (`<component>/<fingerprint>`) in a staging
/// directory and moves it into place, unless `fingerprint` no longer gives
/// the entry's fingerprint by then. The caller holds its exclusive lock.
async fn fill(
    dir: &Path,
    id: &str,
    spec: &CacheSpec,
    prepare: &mut impl FnMut(&Path, &Path) -> Result<CommandLine>,
    fingerprint: &impl Fn() -> Result<String>,
) -> Result<Filled> {
    let (Some(component), Some(fingerprint_name)) =
        (dir.parent(), dir.file_name().and_then(|name| name.to_str()))
    else {
        return Err(cache_failed(
            id,
            format!("{} is not a cache entry", dir.display()),
        ));
    };
    let limit = Duration::from_secs(spec.timeout_secs);
    remove_leftovers(component, fingerprint_name);
    let n = STAGING.fetch_add(1, Ordering::SeqCst);
    let staging = component.join(format!(
        "{fingerprint_name}.staging-{}-{n}",
        std::process::id()
    ));
    let work = component.join(format!(
        "{fingerprint_name}.work-{}-{n}",
        std::process::id()
    ));
    for path in [
        &staging,
        work.join("home").as_path(),
        work.join("tmp").as_path(),
    ] {
        crate::private::create_dir_all(path)
            .map_err(|e| cache_failed(id, format!("cannot create {}: {e}", path.display())))?;
    }
    let log = component.join(format!("{fingerprint_name}.log"));
    let _ = std::fs::remove_file(&log);
    let outcome = async {
        let line = prepare(&staging, &work)?;
        run_once(&line, &log, limit, &format!("cache:{id}"), |_| {}).await?;
        let mut verified = Vec::new();
        for path in &spec.verify_paths {
            let target = staging.join(path);
            let digest = if target.is_file() {
                std::fs::read(&target).map(|b| sha256_hex(&b)).ok()
            } else if target.is_dir() {
                Some("directory".to_owned())
            } else {
                None
            };
            let Some(digest) = digest else {
                return Err(failed(
                    format!("cache {id}: prepare did not create {path}"),
                    json!({"reason": "verify_failed", "step": format!("cache:{id}"), "missing": path, "log": log}),
                ));
            };
            verified.push(json!({"path": path, "sha256": digest}));
        }
        let tree = tree_digest(&staging)
            .map_err(|e| cache_failed(id, format!("cannot read what prepare created: {e}")))?;
        let ready = json!({"fingerprint": fingerprint_name, "created_at": now(), "verify": verified, "tree": tree});
        std::fs::write(staging.join(READY_FILE), serde_json::to_vec_pretty(&ready).expect("json"))
            .map_err(|e| cache_failed(id, format!("cannot write {READY_FILE}: {e}")))?;
        set_tree_writable(&staging, false)
            .map_err(|e| cache_failed(id, format!("cannot make the cache read only: {e}")))?;
        let now = fingerprint()?;
        if now != fingerprint_name {
            return Ok(Filled::InputsChanged(now));
        }
        if dir.exists() {
            let _ = remove_tree(dir);
        }
        std::fs::rename(&staging, dir)
            .map_err(|e| cache_failed(id, format!("cannot move the cache into place: {e}")))?;
        Ok(Filled::Published)
    }
    .await;
    let _ = remove_tree(&work);
    if !matches!(outcome, Ok(Filled::Published)) {
        let _ = remove_tree(&staging);
    }
    outcome
}

fn cache_failed(id: &str, message: String) -> Error {
    failed(
        format!("cache {id}: {message}"),
        json!({"reason": "cache_failed", "step": format!("cache:{id}")}),
    )
}

fn open_lock(path: &Path, id: &str) -> Result<File> {
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| cache_failed(id, format!("cannot open {}: {e}", path.display())))
}

/// Whether a lock attempt succeeded.
fn taken(
    attempt: std::result::Result<(), std::fs::TryLockError>,
    path: &Path,
    id: &str,
) -> Result<bool> {
    match attempt {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(e)) => Err(cache_failed(
            id,
            format!("cannot lock {}: {e}", path.display()),
        )),
    }
}

/// Staging and work directories of earlier attempts at `fingerprint`; the
/// caller holds its lock, so nobody is using them.
fn remove_leftovers(component: &Path, fingerprint: &str) {
    for entry in std::fs::read_dir(component).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&format!("{fingerprint}.staging-"))
            || name.starts_with(&format!("{fingerprint}.work-"))
        {
            let _ = remove_tree(&entry.path());
        }
    }
}

/// A digest of every path below `root` but `.ready.json`: its kind, its
/// permission bits other than write (which `set_tree_writable` toggles), a
/// link's target and a regular file's SHA-256, so changed bytes show even
/// with the old size and modification time. Other files (a FIFO, say) are
/// never opened.
fn tree_digest(root: &Path) -> std::io::Result<String> {
    fn walk(root: &Path, dir: &Path, lines: &mut Vec<String>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            if relative == READY_FILE {
                continue;
            }
            let meta = std::fs::symlink_metadata(&path)?;
            let mode = mode_without_write(&meta);
            if meta.file_type().is_symlink() {
                lines.push(format!(
                    "l\0{relative}\0{}",
                    std::fs::read_link(&path)?.display()
                ));
            } else if meta.is_dir() {
                lines.push(format!("d\0{relative}\0{mode:o}"));
                walk(root, &path, lines)?;
            } else if meta.is_file() {
                lines.push(format!("f\0{relative}\0{mode:o}\0{}", file_sha256(&path)?));
            } else {
                lines.push(format!("o\0{relative}\0{mode:o}"));
            }
        }
        Ok(())
    }
    let mut lines = Vec::new();
    walk(root, root, &mut lines)?;
    lines.sort();
    Ok(sha256_hex(lines.join("\n").as_bytes()))
}

fn file_sha256(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(unix)]
fn mode_without_write(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7555
}

#[cfg(not(unix))]
fn mode_without_write(_meta: &std::fs::Metadata) -> u32 {
    0
}

/// Removes a tree that may hold read-only cache entries or hard links into
/// them. Unix: only directories are made writable (unlinking needs no more),
/// so a linked entry keeps its read-only files.
pub fn remove_tree(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    let _ = set_dirs_writable(path);
    #[cfg(not(unix))]
    let _ = set_tree_writable(path, true);
    std::fs::remove_dir_all(path)
}

#[cfg(unix)]
fn set_dirs_writable(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        set_writable(path, &meta, true)?;
        for entry in std::fs::read_dir(path)? {
            set_dirs_writable(&entry?.path())?;
        }
    }
    Ok(())
}

/// Clears the write permission of every file and directory below `path`
/// (symlinks are left alone), or gives it back to the owner.
pub fn set_tree_writable(path: &Path, writable: bool) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        if writable {
            set_writable(path, &meta, true)?;
        }
        for entry in std::fs::read_dir(path)? {
            set_tree_writable(&entry?.path(), writable)?;
        }
        if !writable {
            set_writable(path, &meta, false)?;
        }
        return Ok(());
    }
    set_writable(path, &meta, writable)
}

#[cfg(unix)]
fn set_writable(path: &Path, meta: &std::fs::Metadata, writable: bool) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = meta.permissions().mode();
    let mode = if writable {
        mode | 0o200
    } else {
        mode & !0o222
    };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_writable(path: &Path, meta: &std::fs::Metadata, writable: bool) -> std::io::Result<()> {
    let mut permissions = meta.permissions();
    permissions.set_readonly(!writable);
    std::fs::set_permissions(path, permissions)
}

/// Puts a copy of `src` at `dst` (which must not exist) and returns the
/// mode used: `reflink` clones on APFS and copies where cloning fails.
/// Clones and copies are writable; hard links and the symlink share the
/// read-only entry. Windows copies instead of hard links: a file's
/// read-only attribute is shared by its links, and removing one would
/// need it cleared.
pub fn materialize(src: &Path, dst: &Path, mode: MountMode) -> std::io::Result<MountMode> {
    let used = place(src, dst, mode)?;
    if matches!(used, MountMode::Reflink | MountMode::Copy) {
        set_tree_writable(dst, true)?;
    }
    Ok(used)
}

fn place(src: &Path, dst: &Path, mode: MountMode) -> std::io::Result<MountMode> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::symlink_metadata(dst).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} already exists", dst.display()),
        ));
    }
    match mode {
        MountMode::Reflink => {
            if clone(src, dst).is_ok() {
                return Ok(MountMode::Reflink);
            }
            copy_tree(src, dst, false)?;
            Ok(MountMode::Copy)
        }
        #[cfg(unix)]
        MountMode::Hardlink => {
            copy_tree(src, dst, true)?;
            Ok(MountMode::Hardlink)
        }
        #[cfg(not(unix))]
        MountMode::Hardlink => {
            copy_tree(src, dst, false)?;
            Ok(MountMode::Copy)
        }
        MountMode::Copy => {
            copy_tree(src, dst, false)?;
            Ok(MountMode::Copy)
        }
        MountMode::SymlinkRo => {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(src, dst)?;
                Ok(MountMode::SymlinkRo)
            }
            #[cfg(windows)]
            {
                match std::os::windows::fs::symlink_dir(src, dst) {
                    Ok(()) => Ok(MountMode::SymlinkRo),
                    Err(_) => {
                        copy_tree(src, dst, false)?;
                        Ok(MountMode::Copy)
                    }
                }
            }
            #[cfg(not(any(unix, windows)))]
            {
                copy_tree(src, dst, false)?;
                Ok(MountMode::Copy)
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn clone(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let src = std::ffi::CString::new(src.as_os_str().as_bytes())?;
    let dst = std::ffi::CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: two NUL-terminated paths; clonefile(2) copies the tree on write.
    if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn clone(_src: &Path, _dst: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no reflink here",
    ))
}

fn copy_tree(src: &Path, dst: &Path, link: bool) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&from, &to, link)?;
        } else if kind.is_symlink() {
            let target = std::fs::read_link(&from)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &to)?;
            #[cfg(not(unix))]
            {
                let _ = target;
                std::fs::copy(&from, &to)?;
            }
        } else if !(link && std::fs::hard_link(&from, &to).is_ok()) {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use qracer_core::profile::{CommandSpec, ExtractSpec, FingerprintSpec};

    use super::*;

    fn spec(timeout_secs: u64) -> CacheSpec {
        CacheSpec {
            mount_into: None,
            mount_mode: MountMode::Reflink,
            network: Default::default(),
            verify_paths: vec!["bin/tool".into()],
            timeout_secs,
            fingerprint: FingerprintSpec {
                files: vec!["lock.json".into()],
                extract: vec![ExtractSpec {
                    file: "versions.toml".into(),
                    regex: r#"tool\s*=\s*"([^"]+)""#.into(),
                }],
            },
            prepare: CommandSpec {
                command: vec!["/bin/sh".into()],
                cwd: None,
                env: BTreeMap::new(),
                timeout_secs: None,
                apply_isolation: true,
            },
        }
    }

    fn line(staging: &Path, counter: &Path) -> CommandLine {
        let script = format!(
            "echo run >> {}; /bin/sleep 0.3; mkdir -p {}/bin && echo tool > {}/bin/tool",
            counter.display(),
            staging.display(),
            staging.display()
        );
        CommandLine {
            argv: vec!["/bin/sh".into(), "-c".into(), script],
            cwd: None,
            env: Vec::new(),
        }
    }

    #[test]
    fn the_fingerprint_follows_the_named_files_and_captures_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lock.json"), "{}").unwrap();
        std::fs::write(
            dir.path().join("versions.toml"),
            "tool = \"1.0\"\nother = 1\n",
        )
        .unwrap();
        let ctx = TemplateContext::new().with("workspace", dir.path().display().to_string());
        let vars = serde_json::Map::new();
        let first = CacheStore::fingerprint(&spec(5), &ctx, &vars).unwrap();
        assert_eq!(first.len(), 16);
        std::fs::write(
            dir.path().join("versions.toml"),
            "tool = \"1.0\"\nother = 2\n",
        )
        .unwrap();
        assert_eq!(
            CacheStore::fingerprint(&spec(5), &ctx, &vars).unwrap(),
            first,
            "unrelated lines do not count"
        );
        std::fs::write(dir.path().join("versions.toml"), "tool = \"1.1\"\n").unwrap();
        let bumped = CacheStore::fingerprint(&spec(5), &ctx, &vars).unwrap();
        assert_ne!(bumped, first);
        std::fs::write(dir.path().join("lock.json"), "{\"a\":1}").unwrap();
        assert_ne!(
            CacheStore::fingerprint(&spec(5), &ctx, &vars).unwrap(),
            bumped
        );
        let mut scripted = spec(5);
        scripted.prepare.command = vec!["/bin/sh".into(), "${workspace}/install.sh".into()];
        std::fs::write(dir.path().join("install.sh"), "echo 1").unwrap();
        let first_script = CacheStore::fingerprint(&scripted, &ctx, &vars).unwrap();
        std::fs::write(dir.path().join("install.sh"), "echo 2").unwrap();
        assert_ne!(
            CacheStore::fingerprint(&scripted, &ctx, &vars).unwrap(),
            first_script,
            "a changed script the prepare command names is a new entry"
        );
    }

    /// Harm if it fails: `/bin/sh install.sh` keeps hitting the entry the old
    /// script prepared after the script changed.
    #[test]
    fn scripts_named_relative_to_the_prepare_directory_count() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("tools")).unwrap();
        let ctx = TemplateContext::new().with("workspace", dir.path().display().to_string());
        let vars = serde_json::Map::new();
        let mut in_workspace = spec(5);
        in_workspace.prepare.command = vec!["/bin/sh".into(), "install.sh".into()];
        let mut in_tools = spec(5);
        in_tools.prepare.command = vec!["/bin/sh".into(), "./setup.sh".into()];
        in_tools.prepare.cwd = Some("tools".into());
        for (spec, script) in [
            (&in_workspace, dir.path().join("install.sh")),
            (&in_tools, dir.path().join("tools/setup.sh")),
        ] {
            std::fs::write(&script, "echo 1").unwrap();
            let first = CacheStore::fingerprint(spec, &ctx, &vars).unwrap();
            std::fs::write(&script, "echo 2").unwrap();
            assert_ne!(
                CacheStore::fingerprint(spec, &ctx, &vars).unwrap(),
                first,
                "{}",
                script.display()
            );
        }
    }

    /// Harm if it fails: a prepare that runs in its staging directory
    /// (`cwd = "${cache.staging_dir}"`) passes `validate` but every warm and
    /// sandbox fails with `undefined_variable`.
    #[test]
    fn a_prepare_run_in_its_staging_directory_has_a_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ok"), "a workspace file").unwrap();
        let ctx = TemplateContext::new().with("workspace", dir.path().display().to_string());
        let vars = serde_json::Map::new();
        let mut in_staging = spec(5);
        in_staging.prepare.command = vec!["/usr/bin/touch".into(), "ok".into()];
        in_staging.prepare.cwd = Some("${cache.staging_dir}".into());
        let first = CacheStore::fingerprint(&in_staging, &ctx, &vars).unwrap();
        std::fs::write(dir.path().join("ok"), "changed").unwrap();
        assert_eq!(
            CacheStore::fingerprint(&in_staging, &ctx, &vars).unwrap(),
            first,
            "a relative argument names a file of the staging directory, not of the workspace"
        );
    }

    /// Harm if it fails: inputs that change while prepare runs leave the
    /// old fingerprint's entry holding what the new inputs built.
    #[tokio::test]
    async fn inputs_changed_while_preparing_move_on_to_their_own_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = CacheStore::new(dir.path().join("cache"));
        let input = dir.path().join("input");
        let counter = dir.path().join("runs.txt");
        std::fs::write(&input, "first").unwrap();
        let fingerprint = || Ok(sha256_hex(&std::fs::read(&input).unwrap())[..16].to_owned());
        let first = fingerprint().unwrap();
        let spec = spec(30);
        let (entry, ()) = tokio::join!(
            store.ensure("app", "tools", &spec, fingerprint, false, |staging, _| {
                Ok(line(staging, &counter))
            }),
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                std::fs::write(&input, "second").unwrap();
            }
        );
        let entry = entry.unwrap();
        assert_ne!(entry.fingerprint, first);
        assert_eq!(entry.fingerprint, fingerprint().unwrap());
        assert!(!store.entry_dir("app", "tools", &first).exists());
        assert_eq!(std::fs::read_to_string(&counter).unwrap(), "run\nrun\n");
    }

    /// Harm if it fails: a sandbox without write confinement changes bytes
    /// of an entry it links to, puts the modification time back, and every
    /// later sandbox runs the changed files.
    #[tokio::test]
    async fn changed_bytes_with_the_old_modification_time_are_prepared_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = CacheStore::new(dir.path().join("cache"));
        let counter = dir.path().join("runs.txt");
        let mut spec = spec(30);
        spec.verify_paths = vec!["bin".into()];
        let ensure = || {
            store.ensure(
                "app",
                "tools",
                &spec,
                || Ok("00000000000000cc".to_owned()),
                false,
                |staging, _| Ok(line(staging, &counter)),
            )
        };
        let entry = ensure().await.unwrap();
        let tool = entry.dir.join("bin/tool");
        let modified = std::fs::metadata(&tool).unwrap().modified().unwrap();
        drop(entry);
        set_tree_writable(&store.entry_dir("app", "tools", "00000000000000cc"), true).unwrap();
        std::fs::write(&tool, "TOOL\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&tool)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        set_tree_writable(&store.entry_dir("app", "tools", "00000000000000cc"), false).unwrap();
        assert!(!CacheStore::is_intact(&store.entry_dir(
            "app",
            "tools",
            "00000000000000cc"
        )));
        let again = ensure().await.unwrap();
        assert!(again.prepared);
        assert_eq!(std::fs::read_to_string(&tool).unwrap(), "tool\n");
    }

    /// Harm if it fails: two sandboxes that miss the cache together both
    /// run the installer into the same directory and corrupt it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_misses_prepare_once_and_everyone_hits_after() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(CacheStore::new(dir.path().join("cache")));
        let counter = dir.path().join("runs.txt");
        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let store = Arc::clone(&store);
                let counter = counter.clone();
                tokio::spawn(async move {
                    store
                        .ensure(
                            "app",
                            "tools",
                            &spec(30),
                            || Ok("0123456789abcdef".to_owned()),
                            false,
                            |staging, _| Ok(line(staging, &counter)),
                        )
                        .await
                        .unwrap()
                })
            })
            .collect();
        let mut prepared = 0;
        for task in tasks {
            let entry = task.await.unwrap();
            prepared += usize::from(entry.prepared);
            assert!(CacheStore::is_ready(&entry.dir));
            assert_eq!(
                std::fs::read_to_string(entry.dir.join("bin/tool")).unwrap(),
                "tool\n"
            );
        }
        assert_eq!(prepared, 1);
        assert_eq!(std::fs::read_to_string(&counter).unwrap(), "run\n");
        let names: Vec<String> = std::fs::read_dir(store.component_dir("app", "tools"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.contains("staging") && !n.contains("work")),
            "{names:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_or_unverified_prepare_leaves_no_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = CacheStore::new(dir.path().join("cache"));
        let error = store
            .ensure(
                "app",
                "tools",
                &spec(30),
                || Ok("00000000000000aa".to_owned()),
                false,
                |_, _| {
                    Ok(CommandLine {
                        argv: vec!["/bin/sh".into(), "-c".into(), "exit 0".into()],
                        cwd: None,
                        env: Vec::new(),
                    })
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.details["reason"], "verify_failed");
        assert!(!store.entry_dir("app", "tools", "00000000000000aa").exists());
        assert!(store.ready_entries("app", "tools").is_empty());
    }

    #[test]
    fn copies_are_independent_of_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        std::fs::write(src.join("bin/tool"), "v1").unwrap();
        for (mode, name) in [
            (MountMode::Reflink, "a"),
            (MountMode::Copy, "b"),
            (MountMode::Hardlink, "c"),
        ] {
            let dst = dir.path().join(name);
            let used = materialize(&src, &dst, mode).unwrap();
            assert_eq!(std::fs::read_to_string(dst.join("bin/tool")).unwrap(), "v1");
            if mode != MountMode::Hardlink {
                std::fs::write(dst.join("bin/tool"), "changed").unwrap();
                assert_eq!(
                    std::fs::read_to_string(src.join("bin/tool")).unwrap(),
                    "v1",
                    "{used:?}"
                );
            }
            if cfg!(target_os = "macos") && mode == MountMode::Reflink {
                assert_eq!(used, MountMode::Reflink);
            }
        }
        let link = dir.path().join("d");
        assert_eq!(
            materialize(&src, &link, MountMode::SymlinkRo).unwrap(),
            MountMode::SymlinkRo
        );
        assert!(
            materialize(&src, &link, MountMode::Copy).is_err(),
            "never over an existing path"
        );
    }

    /// Harm if it fails: one sandbox writes into a cache entry through a
    /// hard link and every later sandbox runs the changed files.
    #[tokio::test]
    async fn entries_are_read_only_and_a_changed_one_is_prepared_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = CacheStore::new(dir.path().join("cache"));
        let counter = dir.path().join("runs.txt");
        let spec = spec(30);
        let ensure = |rebuild| {
            store.ensure(
                "app",
                "tools",
                &spec,
                || Ok("00000000000000bb".to_owned()),
                rebuild,
                |staging, _| Ok(line(staging, &counter)),
            )
        };
        let entry = ensure(false).await.unwrap();
        let tool = entry.dir.join("bin/tool");
        assert!(std::fs::OpenOptions::new().write(true).open(&tool).is_err());
        let linked = dir.path().join("linked");
        assert_eq!(
            materialize(&entry.dir, &linked, MountMode::Hardlink).unwrap(),
            MountMode::Hardlink
        );
        assert!(std::fs::write(linked.join("bin/tool"), "poisoned").is_err());
        let copied = dir.path().join("copied");
        materialize(&entry.dir, &copied, MountMode::Reflink).unwrap();
        std::fs::write(copied.join("bin/tool"), "mine").unwrap();
        assert!(CacheStore::is_intact(&entry.dir));

        set_tree_writable(&entry.dir, true).unwrap();
        std::fs::write(&tool, "poisoned").unwrap();
        assert!(!CacheStore::is_intact(&entry.dir));
        drop(entry.lease);
        let again = ensure(false).await.unwrap();
        assert!(again.prepared);
        drop(again);
        assert_eq!(std::fs::read_to_string(&tool).unwrap(), "tool\n");
        assert_eq!(std::fs::read_to_string(&counter).unwrap(), "run\nrun\n");
        let relinked = dir.path().join("relinked");
        materialize(&entry.dir, &relinked, MountMode::Hardlink).unwrap();
        remove_tree(&relinked).unwrap();
        assert!(
            std::fs::OpenOptions::new().write(true).open(&tool).is_err(),
            "removing a hard-linked copy leaves the entry read only"
        );
        assert!(CacheStore::is_intact(&entry.dir));
        set_tree_writable(&entry.dir, true).unwrap();
        std::fs::write(entry.dir.join("extra"), "added").unwrap();
        set_tree_writable(&entry.dir, false).unwrap();
        assert!(!CacheStore::is_intact(&entry.dir), "an added file shows");
        assert!(
            !store.prune("app", "tools", None, 0).is_empty(),
            "read-only entries can still be pruned"
        );
    }
}
