//! Files and directories private to the current user: what qracer creates
//! for itself (`QRACER_HOME` and its directories) and what tests create in
//! its place.
//!
//! Unix: mode 0700 for directories and 0600 for files. Windows: the owner is
//! the current user and the DACL is protected (nothing inherited) and grants
//! full control to the user and SYSTEM only, with directories passing it on
//! to what is created in them. Without that, a home made by an elevated
//! administrator belongs to BUILTIN\Administrators and one made under a
//! folder with extra inheritable ACEs (a temp folder another program
//! opened up) inherits them, and the user config check refuses either.

use std::io;
use std::path::Path;

/// The security descriptor (SDDL) given to a private directory (`dir`) or
/// file of the user `user` (a SID string) on Windows.
pub fn sddl(user: &str, dir: bool) -> String {
    let inherit = if dir { "OICI" } else { "" };
    format!("O:{user}D:P(A;{inherit};FA;;;{user})(A;{inherit};FA;;;SY)")
}

/// Creates `dir` and its missing parents private from the start, so no
/// other process ever sees them otherwise. Directories that already exist
/// are left as they are.
pub fn create_dir_all(dir: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::win::create_private_dir_all(dir)
    }
    #[cfg(not(windows))]
    {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)
    }
}

/// Whether a path that already exists, read without following links
/// (`symlink_metadata`), can stand for a directory to be created: only a
/// real directory. A file, a symbolic link or a junction (a broken one
/// included) is refused, so nothing is created or used through a link.
pub fn existing_dir(metadata: &std::fs::Metadata, path: &Path) -> io::Result<()> {
    if metadata.file_type().is_dir() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} exists and is not a directory (a file, a symbolic link or a junction)",
                path.display()
            ),
        ))
    }
}

/// Makes `path`, a file or directory this process has just created by other
/// means (a temp directory, a written file), private to the user.
pub fn restrict(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::win::make_private(path, std::fs::symlink_metadata(path)?.is_dir())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if std::fs::symlink_metadata(path)?.is_dir() {
            0o700
        } else {
            0o600
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "S-1-5-21-1-2-3-1001";

    #[test]
    fn private_descriptors_name_the_user_as_owner_and_only_writer() {
        assert_eq!(
            sddl(USER, true),
            "O:S-1-5-21-1-2-3-1001D:P(A;OICI;FA;;;S-1-5-21-1-2-3-1001)(A;OICI;FA;;;SY)"
        );
        assert_eq!(
            sddl(USER, false),
            "O:S-1-5-21-1-2-3-1001D:P(A;;FA;;;S-1-5-21-1-2-3-1001)(A;;FA;;;SY)"
        );
        // What the descriptor grants passes the user config check.
        let full = 0x001F_01FF;
        let dacl = [USER, "S-1-5-18"].map(|sid| crate::acl::Ace {
            allow: true,
            inherit_only: false,
            mask: full,
            sid: sid.to_owned(),
        });
        crate::acl::judge(USER, USER, Some(&dacl)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn only_a_real_directory_stands_for_an_existing_one() {
        let temp = tempfile::tempdir().unwrap();
        let judge = |path: &Path| existing_dir(&std::fs::symlink_metadata(path).unwrap(), path);
        let dir = temp.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        judge(&dir).unwrap();
        let file = temp.path().join("file");
        std::fs::write(&file, "x").unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        let broken = temp.path().join("broken");
        std::os::unix::fs::symlink(temp.path().join("gone"), &broken).unwrap();
        for path in [&file, &link, &broken] {
            let error = judge(path).unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::AlreadyExists,
                "{}",
                path.display()
            );
            assert!(error.to_string().contains("not a directory"), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn private_paths_are_for_the_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("a/b");
        create_dir_all(&dir).unwrap();
        for path in [temp.path().join("a"), dir.clone()] {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", path.display());
        }
        let file = dir.join("config.toml");
        std::fs::write(&file, "x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();
        restrict(&file).unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// On Windows the result passes the user config check even for an
    /// elevated administrator (whose new files belong to Administrators)
    /// and under a parent with extra inheritable ACEs.
    #[cfg(windows)]
    #[test]
    fn private_paths_pass_the_trust_check() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let user = crate::win::current_user_sid().unwrap();
        let check = |path: &Path| {
            let handle = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
                .unwrap();
            let (owner, dacl) = crate::win::file_security(handle.as_raw_handle()).unwrap();
            crate::acl::judge(&owner, &user, dacl.as_deref())
                .unwrap_or_else(|refusal| panic!("{}: {refusal:?}", path.display()));
        };
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("a").join("b");
        create_dir_all(&dir).unwrap();
        check(&temp.path().join("a"));
        check(&dir);
        create_dir_all(&dir).unwrap(); // existing: no error
        // A file in its place is refused, not taken for the directory.
        let file = temp.path().join("not-a-dir");
        std::fs::write(&file, "x").unwrap();
        let error = create_dir_all(&file).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
        restrict(temp.path()).unwrap();
        check(temp.path());
        let file = dir.join("config.toml");
        std::fs::write(&file, "x").unwrap();
        restrict(&file).unwrap();
        check(&file);
    }
}
