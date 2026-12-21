use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub type Files = BTreeMap<String, String>;

pub fn digest(bytes: impl AsRef<[u8]>) -> String {
    Sha256::digest(bytes.as_ref())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn absolute(root: &Path) -> Result<PathBuf, String> {
    let input = std::path::absolute(root).map_err(|e| e.to_string())?;
    let mut root = PathBuf::new();
    for component in input.components() {
        match component {
            Component::ParentDir => {
                root.pop();
            }
            Component::CurDir => (),
            component => root.push(component),
        }
    }
    if fs::symlink_metadata(&root).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!(
            "symlink is not allowed in map path {}",
            root.display()
        ));
    }
    let mut parent = root.parent().ok_or("map root needs a parent")?;
    let mut missing = Vec::new();
    while !parent.exists() {
        missing.push(parent.file_name().ok_or("missing parent name")?.to_owned());
        parent = parent.parent().ok_or("missing ancestor")?;
    }
    let mut path = parent.canonicalize().map_err(|e| e.to_string())?;
    for part in missing.into_iter().rev() {
        path.push(part);
    }
    path.push(root.file_name().ok_or("map root needs a name")?);
    Ok(path)
}

pub fn workspace(root: &Path) -> Result<PathBuf, String> {
    let root = absolute(root)?;
    let name = root.file_name().ok_or("map root needs a directory name")?;
    Ok(root.with_file_name(format!(".{}.qracer-transaction", name.to_string_lossy())))
}

pub fn lock_path(root: &Path) -> Result<PathBuf, String> {
    let root = absolute(root)?;
    let name = root.file_name().ok_or("map root needs a directory name")?;
    Ok(root.with_file_name(format!(".{}.qracer-lock", name.to_string_lossy())))
}

fn open_lock(path: &Path, create_new: bool) -> Result<fs::File, String> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create_new(create_new);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("map_lock_error: {}: {e}", path.display()))?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file()
        || metadata.len() != 0
        || fs::symlink_metadata(path)
            .map_err(|e| e.to_string())?
            .file_type()
            .is_symlink()
    {
        return Err(format!(
            "map_lock_error: {} must be an empty regular file",
            path.display()
        ));
    }
    Ok(file)
}

#[derive(Debug)]
struct LockedFile {
    file: fs::File,
    owner: u32,
    locked: bool,
}

impl LockedFile {
    fn acquire(file: fs::File) -> Result<Self, String> {
        file.try_lock().map_err(|e| format!("map_locked: {e}"))?;
        Ok(Self {
            file,
            owner: std::process::id(),
            locked: true,
        })
    }

    fn unlock(&mut self) -> Result<(), String> {
        if !self.locked {
            return Ok(());
        }
        self.locked = false;
        if self.owner != std::process::id() {
            return Err("map_unlock_error: lock belongs to another process".into());
        }
        self.file
            .unlock()
            .map_err(|e| format!("map_unlock_error: {e}"))
    }

    fn release(mut self) -> Result<(), String> {
        self.unlock()
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        if self.locked && self.owner == std::process::id() {
            let _ = self.file.unlock();
        }
    }
}

fn combined(result: Result<(), String>, released: Result<(), String>) -> Result<(), String> {
    match (result, released) {
        (Err(error), Err(unlock)) => Err(format!("{error}; {unlock}")),
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn finish(result: Result<(), String>, guard: LockedFile) -> Result<(), String> {
    combined(result, guard.release())
}

fn acquire(root: &Path) -> Result<LockedFile, String> {
    let path = lock_path(root)?;
    fs::create_dir_all(path.parent().ok_or("missing parent")?)
        .map_err(|e| format!("map_lock_error: {e}"))?;
    let file = if fs::symlink_metadata(&path).is_ok() {
        open_lock(&path, false)?
    } else {
        match open_lock(&path, true) {
            Ok(file) => file,
            Err(_) if fs::symlink_metadata(&path).is_ok() => open_lock(&path, false)?,
            Err(e) => return Err(e),
        }
    };
    LockedFile::acquire(file)
}

pub fn readable(root: &Path) -> Result<(), String> {
    if workspace(root)?.exists() {
        return Err(
            "map transaction is active or interrupted; use map recover after its writer exits"
                .into(),
        );
    }
    Ok(())
}

fn checked_file(root: &Path, name: &str) -> Result<PathBuf, String> {
    let valid = name == "qracer.toml"
        || name
            .strip_prefix("features/")
            .is_some_and(|s| !s.contains('/') && s.ends_with(".md"))
        || name
            .strip_prefix("scenes/")
            .is_some_and(|s| !s.contains('/') && s.ends_with(".toml"));
    if !valid
        || Path::new(name)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(format!("invalid map file {name:?}"));
    }
    let path = absolute(&root.join(name))?;
    if !path.starts_with(absolute(root)?) {
        return Err("map file escapes its root".into());
    }
    Ok(path)
}

#[derive(Debug)]
pub struct ReadError {
    pub file: String,
    pub code: &'static str,
    pub message: String,
}

fn at(file: &str, code: &'static str, message: impl ToString) -> ReadError {
    ReadError {
        file: file.into(),
        code,
        message: message.to_string(),
    }
}

pub fn snapshot(root: &Path) -> Result<Files, String> {
    snapshot_detailed(root).map_err(|error| format!("{}: {}", error.file, error.message))
}

pub fn snapshot_detailed(root: &Path) -> Result<Files, ReadError> {
    absolute(root).map_err(|e| at(".", "map_read_error", e))?;
    let mut files = Files::new();
    let config =
        checked_file(root, "qracer.toml").map_err(|e| at("qracer.toml", "map_read_error", e))?;
    if config.exists() {
        files.insert(
            "qracer.toml".into(),
            fs::read_to_string(config).map_err(|e| at("qracer.toml", "read_error", e))?,
        );
    }
    for (dir, extension) in [("features", "md"), ("scenes", "toml")] {
        let path = absolute(&root.join(dir)).map_err(|e| at(dir, "map_read_error", e))?;
        if !path.exists() {
            continue;
        }
        for entry in fs::read_dir(path).map_err(|e| at(dir, "read_error", e))? {
            let path = entry.map_err(|e| at(dir, "read_error", e))?.path();
            if path.extension().is_none_or(|e| e != extension) {
                continue;
            }
            let name = format!(
                "{dir}/{}",
                path.file_name()
                    .ok_or_else(|| at(dir, "read_error", "missing filename"))?
                    .to_str()
                    .ok_or_else(|| at(dir, "read_error", "map filenames must be UTF-8"))?
            );
            let path = checked_file(root, &name).map_err(|e| at(&name, "map_read_error", e))?;
            let text = fs::read_to_string(path).map_err(|e| at(&name, "read_error", e))?;
            files.insert(name, text);
        }
    }
    Ok(files)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    before: Files,
    after: Files,
    root_existed: bool,
}

fn durable(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = fs::File::create(path).map_err(|e| e.to_string())?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| e.to_string())
}

fn replace(root: &Path, file: &str, value: Option<&String>, work: &Path) -> Result<(), String> {
    let path = checked_file(root, file)?;
    if let Some(value) = value {
        fs::create_dir_all(path.parent().ok_or("missing parent")?).map_err(|e| e.to_string())?;
        let pending = work.join("replacement");
        durable(&pending, value.as_bytes())?;
        fs::rename(pending, &path).map_err(|e| e.to_string())?;
    } else if path.exists() {
        fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn apply(root: &Path, before: &Files, after: &Files) -> Result<(), String> {
    apply_checked(root, before, after, |_| Ok(()))
}

pub fn apply_checked(
    root: &Path,
    before: &Files,
    after: &Files,
    validate: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let root = absolute(root)?;
    let work = workspace(&root)?;
    if before == after {
        return Ok(());
    }
    let guard = acquire(&root)?;
    fs::create_dir_all(work.parent().ok_or("missing parent")?).map_err(|e| e.to_string())?;
    fs::create_dir(&work).map_err(|e| {
        format!(
            "{}: {}: {e}",
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                "map_locked"
            } else {
                "map_write_error"
            },
            work.display()
        )
    })?;
    let owner = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(work.join("owner"));
    let owner = match owner {
        Ok(file) => file,
        Err(e) => return Err(e.to_string()),
    };
    let owner = LockedFile::acquire(owner)?;
    let staged = work.join("candidate");
    let prepare = (|| {
        if snapshot(&root)? != *before {
            return Err("map_changed: preview is no longer current".into());
        }
        fs::create_dir_all(staged.join("features")).map_err(|e| e.to_string())?;
        fs::create_dir_all(staged.join("scenes")).map_err(|e| e.to_string())?;
        for (file, text) in after {
            let path = checked_file(&staged, file)?;
            durable(&path, text.as_bytes())?;
        }
        let (_, report) = super::load(&staged);
        if !report.is_valid() {
            return Err(format!("candidate_map_invalid: {:?}", report.errors));
        }
        validate(&staged)?;
        let journal = Journal {
            version: 1,
            before: before.clone(),
            after: after.clone(),
            root_existed: root.exists(),
        };
        durable(
            &work.join("journal.pending"),
            &serde_json::to_vec(&journal).map_err(|e| e.to_string())?,
        )?;
        fs::rename(work.join("journal.pending"), work.join("journal.json"))
            .map_err(|e| e.to_string())?;
        if snapshot(&root)? != *before {
            return Err("map_changed: map changed during validation".into());
        }
        fs::create_dir_all(root.join("features")).map_err(|e| e.to_string())?;
        fs::create_dir_all(root.join("scenes")).map_err(|e| e.to_string())?;
        let mut files = before
            .keys()
            .chain(after.keys())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        files.sort_by_key(|file| file.as_str() != "qracer.toml");
        for file in files {
            if before.get(file) == after.get(file) {
                continue;
            }
            let current = snapshot(&root)?;
            if current.get(file) != before.get(file) {
                return Err(format!("map_changed: {file}"));
            }
            replace(&root, file, after.get(file), &work)?;
        }
        if snapshot(&root)? != *after {
            return Err("map_changed: external edits detected during commit".into());
        }
        durable(&work.join("committed"), b"1")?;
        Ok(())
    })();
    if let Err(error) = prepare {
        let recovery = rollback(&root, &work);
        let released = owner.release();
        let recovery = combined(recovery, released)
            .and_then(|_| fs::remove_dir_all(&work).map_err(|e| e.to_string()));
        return finish(
            Err(match recovery {
                Ok(()) => error,
                Err(e) => format!("{error}; recovery_required: {e}"),
            }),
            guard,
        );
    }
    let result = owner.release().and_then(|_| {
        fs::remove_dir_all(&work)
            .map_err(|e| format!("commit completed; remove transaction with map recover: {e}"))
    });
    finish(result, guard)
}

fn rollback(root: &Path, work: &Path) -> Result<(), String> {
    if !work.join("journal.json").exists() {
        return Ok(());
    }
    let journal: Journal =
        serde_json::from_slice(&fs::read(work.join("journal.json")).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    if journal.version != 1 {
        return Err("unsupported recovery version".into());
    }
    let current = snapshot(root)?;
    let committed = work.join("committed").is_file();
    for file in journal
        .before
        .keys()
        .chain(journal.after.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        checked_file(root, file)?;
        if current.get(file) != journal.before.get(file)
            && current.get(file) != journal.after.get(file)
        {
            return Err(format!(
                "recovery_conflict: {file} has external edits; nothing restored"
            ));
        }
    }
    if !committed {
        let mut files = journal
            .before
            .keys()
            .chain(journal.after.keys())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        files.sort_by_key(|file| file.as_str() == "qracer.toml");
        for file in files {
            if journal.before.get(file) != journal.after.get(file) {
                replace(root, file, journal.before.get(file), work)?;
            }
        }
        if !journal.root_existed {
            let _ = fs::remove_dir(root.join("features"));
            let _ = fs::remove_dir(root.join("scenes"));
            let _ = fs::remove_dir(root);
        }
    }
    Ok(())
}

pub fn recover(root: &Path) -> Result<bool, String> {
    let root = absolute(root)?;
    let guard = acquire(&root)?;
    let work = absolute(&workspace(&root)?)?;
    if !work.exists() {
        return finish(Ok(()), guard).map(|_| false);
    }
    let owner = open_lock(&work.join("owner"), !work.join("owner").exists())?;
    let owner = LockedFile::acquire(owner)?;
    let restored = rollback(&root, &work);
    let released = owner.release();
    let result = combined(restored, released)
        .and_then(|_| fs::remove_dir_all(&work).map_err(|e| e.to_string()));
    finish(result, guard).map(|_| true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    struct InheritedDescriptors {
        pid: libc::pid_t,
        release: fs::File,
    }

    #[cfg(unix)]
    impl InheritedDescriptors {
        fn fork() -> std::io::Result<Self> {
            use std::io::Read;
            use std::os::fd::{AsRawFd, FromRawFd};
            fn pipe() -> std::io::Result<(fs::File, fs::File)> {
                let mut descriptors = [-1; 2];
                if unsafe { libc::pipe(descriptors.as_mut_ptr()) } != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(unsafe {
                    (
                        fs::File::from_raw_fd(descriptors[0]),
                        fs::File::from_raw_fd(descriptors[1]),
                    )
                })
            }
            let (mut ready_read, ready_write) = pipe()?;
            let (release_read, release_write) = pipe()?;
            let ready_read_fd = ready_read.as_raw_fd();
            let ready_write_fd = ready_write.as_raw_fd();
            let release_read_fd = release_read.as_raw_fd();
            let release_write_fd = release_write.as_raw_fd();
            let pid = unsafe { libc::fork() };
            if pid == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if pid == 0 {
                unsafe {
                    libc::close(ready_read_fd);
                    libc::close(release_write_fd);
                    let byte = [1u8];
                    if libc::write(ready_write_fd, byte.as_ptr().cast(), 1) != 1 {
                        libc::_exit(120);
                    }
                    libc::close(ready_write_fd);
                    let mut poll = libc::pollfd {
                        fd: release_read_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    if libc::poll(&mut poll, 1, 10000) != 1 {
                        libc::_exit(121);
                    }
                    let mut signal = [0u8];
                    let read = libc::read(release_read_fd, signal.as_mut_ptr().cast(), 1);
                    libc::close(release_read_fd);
                    libc::_exit(if read == 1 { 0 } else { 122 });
                }
            }
            drop(ready_write);
            drop(release_read);
            let child = Self {
                pid,
                release: release_write,
            };
            let mut poll = libc::pollfd {
                fd: ready_read_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut poll, 1, 5000) } != 1 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "child did not acknowledge descriptor inheritance",
                ));
            }
            let mut signal = [0u8];
            ready_read.read_exact(&mut signal)?;
            Ok(child)
        }

        fn finish(&mut self) -> std::io::Result<()> {
            if self.pid == 0 {
                return Ok(());
            }
            let sent = self.release.write_all(&[1]);
            let mut status = 0;
            let waited = loop {
                let result = unsafe { libc::waitpid(self.pid, &mut status, 0) };
                if result != -1
                    || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    break result;
                }
            };
            self.pid = 0;
            if waited == -1 {
                return Err(std::io::Error::last_os_error());
            }
            sent?;
            if !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != 0 {
                return Err(std::io::Error::other(format!(
                    "child exited abnormally: {status}"
                )));
            }
            Ok(())
        }
    }

    #[cfg(unix)]
    impl Drop for InheritedDescriptors {
        fn drop(&mut self) {
            let _ = self.finish();
        }
    }

    #[cfg(unix)]
    fn finished_transaction_with_inherited_descriptors(reject: bool) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        let after = Files::from([("features/README.md".into(), "# Map\n".into())]);
        let mut child = None;
        let applied = apply_checked(&root, &Files::new(), &after, |_| {
            child = Some(InheritedDescriptors::fork().map_err(|e| e.to_string())?);
            assert!(recover(&root).unwrap_err().contains("map_locked"));
            if reject {
                Err("reject candidate".into())
            } else {
                Ok(())
            }
        });
        let recovered_while_child_alive = recover(&root);
        child.as_mut().unwrap().finish().unwrap();
        assert!(!recover(&root).unwrap());
        if reject {
            assert!(applied.unwrap_err().contains("reject candidate"));
        } else {
            applied.unwrap();
        }
        assert!(
            matches!(recovered_while_child_alive, Ok(false)),
            "finished transaction retained its lock while a forked child held inherited descriptors: {recovered_while_child_alive:?}; root={}",
            root.display()
        );
    }

    #[cfg(unix)]
    #[test]
    fn successful_apply_releases_lock_before_forked_child_exits() {
        finished_transaction_with_inherited_descriptors(false);
    }

    #[cfg(unix)]
    #[test]
    fn failed_apply_releases_lock_before_forked_child_exits() {
        finished_transaction_with_inherited_descriptors(true);
    }

    #[cfg(unix)]
    #[test]
    fn unwinding_releases_both_locks_before_forked_child_exits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        let after = Files::from([("features/README.md".into(), "# Map\n".into())]);
        let mut child = None;
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = apply_checked(&root, &Files::new(), &after, |_| {
                child = Some(InheritedDescriptors::fork().map_err(|e| e.to_string())?);
                panic!("validation unwound");
            });
        }));
        let recovered_while_child_alive = recover(&root);
        child.as_mut().unwrap().finish().unwrap();
        assert!(unwound.is_err());
        assert!(
            matches!(recovered_while_child_alive, Ok(true)),
            "{recovered_while_child_alive:?}"
        );
        assert!(!workspace(&root).unwrap().exists());
        assert!(!root.exists());
    }

    #[cfg(unix)]
    #[test]
    fn explicit_unlock_releases_a_fork_shared_lock_with_close_on_exec_set() {
        use std::os::fd::AsRawFd;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        let file = open_lock(&lock_path(&root).unwrap(), true).unwrap();
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
        file.try_lock().unwrap();
        let mut child = InheritedDescriptors::fork().unwrap();
        assert!(acquire(&root).unwrap_err().contains("map_locked"));
        file.unlock().unwrap();
        let acquired_while_child_alive = acquire(&root);
        child.finish().unwrap();
        assert!(
            acquired_while_child_alive.is_ok(),
            "{acquired_while_child_alive:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn predecessor_cleanup_does_not_release_the_successors_lock() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        let mut predecessor = acquire(&root).unwrap();
        let mut child = InheritedDescriptors::fork().unwrap();
        assert!(acquire(&root).unwrap_err().contains("map_locked"));
        predecessor.unlock().unwrap();
        let successor = acquire(&root).unwrap();
        predecessor.release().unwrap();
        child.finish().unwrap();
        assert!(recover(&root).unwrap_err().contains("map_locked"));
        assert!(acquire(&root).unwrap_err().contains("map_locked"));
        successor.release().unwrap();
        assert!(!recover(&root).unwrap());
    }

    #[test]
    fn stable_lock_serializes_apply_and_recover_and_can_be_reused() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        let after = Files::from([("features/README.md".into(), "# Map\n".into())]);
        assert!(!lock_path(&root).unwrap().exists());
        assert!(readable(&root).is_ok());
        assert!(!lock_path(&root).unwrap().exists());
        apply_checked(&root, &Files::new(), &after, |_| {
            assert!(recover(&root).unwrap_err().contains("map_locked"));
            assert!(
                apply(&root, &Files::new(), &after)
                    .unwrap_err()
                    .contains("map_locked")
            );
            Ok(())
        })
        .unwrap();
        assert!(!workspace(&root).unwrap().exists());
        assert_eq!(fs::metadata(lock_path(&root).unwrap()).unwrap().len(), 0);
        assert!(!recover(&root).unwrap());
        let guard = acquire(&root).unwrap();
        let relative = root.strip_prefix(temp.path()).unwrap();
        let same_root = temp.path().join(relative);
        assert!(acquire(&same_root).unwrap_err().contains("map_locked"));
        drop(guard);
        assert!(acquire(&root).is_ok());
    }

    #[test]
    fn cleanup_after_validation_failure_closes_owner_and_releases_the_stable_lock() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        let after = Files::from([("features/README.md".into(), "# Map\n".into())]);
        assert!(
            apply_checked(&root, &Files::new(), &after, |_| Err(
                "reject candidate".into()
            ))
            .unwrap_err()
            .contains("reject candidate")
        );
        assert!(!root.exists());
        assert!(!workspace(&root).unwrap().exists());
        assert!(acquire(&root).is_ok());
        apply(&root, &Files::new(), &after).unwrap();
    }

    #[test]
    fn nonempty_lock_files_are_preserved_and_parent_file_errors_do_not_write() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        let lock = lock_path(&root).unwrap();
        fs::write(&lock, "existing data").unwrap();
        assert!(recover(&root).unwrap_err().contains("empty regular file"));
        assert_eq!(fs::read_to_string(&lock).unwrap(), "existing data");
        let parent = temp.path().join("not-a-directory");
        fs::write(&parent, "parent data").unwrap();
        assert!(recover(&parent.join("map")).is_err());
        assert_eq!(fs::read_to_string(parent).unwrap(), "parent data");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_lock_files_are_never_followed_or_modified() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        let outside = temp.path().join("outside");
        fs::write(&outside, "personal data").unwrap();
        std::os::unix::fs::symlink(&outside, lock_path(&root).unwrap()).unwrap();
        assert!(recover(&root).is_err());
        assert_eq!(fs::read_to_string(outside).unwrap(), "personal data");
        assert!(lock_path(&root).unwrap().is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_map_file_is_refused_by_readers_and_writers() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        fs::create_dir_all(root.join("features")).unwrap();
        fs::write(root.join("features/README.md"), "# Map\n").unwrap();
        let outside = temp.path().join("a.md");
        fs::write(
            &outside,
            "+++\nschema_version = 1\nid = 'a'\ntitle = 'A'\nsurfaces = ['web']\n+++\n# A\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, root.join("features/a.md")).unwrap();
        assert!(snapshot(&root).is_err());
        let (_, report) = super::super::load(&root);
        assert!(report.errors.iter().any(|e| e.code == "map_read_error"));
    }

    #[test]
    fn interrupted_commit_is_blocked_and_recovers_without_overwriting_edits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("map");
        fs::create_dir_all(root.join("features")).unwrap();
        let before = Files::from([("features/README.md".into(), "before".into())]);
        let after = Files::from([("features/README.md".into(), "after".into())]);
        fs::write(root.join("features/README.md"), "after").unwrap();
        let work = workspace(&root).unwrap();
        fs::create_dir(&work).unwrap();
        durable(
            &work.join("journal.json"),
            &serde_json::to_vec(&Journal {
                version: 1,
                before,
                after,
                root_existed: true,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(readable(&root).is_err());
        fs::write(root.join("features/README.md"), "manual").unwrap();
        assert!(recover(&root).unwrap_err().contains("recovery_conflict"));
        assert_eq!(
            fs::read_to_string(root.join("features/README.md")).unwrap(),
            "manual"
        );
        fs::write(root.join("features/README.md"), "after").unwrap();
        assert!(recover(&root).unwrap());
        assert_eq!(
            fs::read_to_string(root.join("features/README.md")).unwrap(),
            "before"
        );
    }
}
