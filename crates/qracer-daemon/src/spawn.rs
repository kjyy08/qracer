//! Starting the daemon in the background.

use std::fs::OpenOptions;
use std::io;
#[cfg(not(windows))]
use std::process::{Command, Stdio};

#[cfg(not(windows))]
use crate::daemon_env::allowed_names;
#[cfg(not(windows))]
use crate::home::HOME_ENV;
use crate::home::Home;

/// Starts `<current exe> daemon serve` detached from the caller: its own
/// session (Unix `setsid`) or a detached process (Windows), stdin closed,
/// stdout/stderr appended to `$QRACER_HOME/logs/daemon.log`, and only the
/// caller's variables the allowlist (`daemon_env::allowed_names`) names,
/// plus `QRACER_HOME`.
pub fn spawn_detached(home: &Home) -> io::Result<u32> {
    home.ensure_dirs()?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.log_path())?;
    #[cfg(windows)]
    {
        windows::spawn(home, log)
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["daemon", "serve"])
            .env_clear()
            .envs(allowed_names(home).filter(std::env::vars_os()))
            .env(HOME_ENV, home.root())
            .current_dir(home.root())
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: setsid is async-signal-safe and touches no memory of the parent.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let child = command.spawn()?;
        Ok(child.id())
    }
}

/// `std::process::Command` on Windows creates the child with
/// `bInheritHandles = TRUE` and no handle list, so the child inherits every
/// inheritable handle of the caller, not only its stdio: among them the
/// caller's own stdout and stderr when those were inherited from its parent
/// (a test harness or a shell pipeline reading the CLI's output). A daemon
/// holding them keeps that pipe open after the CLI exits, and the reader
/// waits for end-of-file until the daemon exits. So the daemon is created
/// here with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` naming exactly its three
/// stdio handles.
#[cfg(windows)]
mod windows {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
    };

    use crate::daemon_env::allowed_names;
    use crate::home::{HOME_ENV, Home};

    fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain(Some(0)).collect()
    }

    fn check(ok: i32) -> io::Result<()> {
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// The caller's variables the allowlist names, with `QRACER_HOME` set,
    /// as a Unicode environment block sorted by name without case.
    fn environment(home: &Home) -> Vec<u16> {
        let mut vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = allowed_names(home)
            .filter(std::env::vars_os())
            .into_iter()
            .filter(|(name, _)| !name.eq_ignore_ascii_case(HOME_ENV))
            .collect();
        vars.push((HOME_ENV.into(), home.root().as_os_str().to_owned()));
        vars.sort_by_key(|(name, _)| name.to_string_lossy().to_uppercase());
        let mut block = Vec::new();
        for (name, value) in vars {
            block.extend(name.encode_wide());
            block.push(u16::from(b'='));
            block.extend(value.encode_wide());
            block.push(0);
        }
        block.push(0);
        block
    }

    /// The attribute list that limits inheritance to `handles`.
    struct HandleList {
        buffer: Vec<usize>,
        handles: Vec<HANDLE>,
    }

    impl HandleList {
        fn new(handles: Vec<HANDLE>) -> io::Result<Box<HandleList>> {
            let mut size = 0usize;
            // SAFETY: a size query with a null list (fails with
            // ERROR_INSUFFICIENT_BUFFER and sets `size`).
            unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
            let mut list = Box::new(HandleList {
                buffer: vec![0usize; size.div_ceil(size_of::<usize>())],
                handles,
            });
            // SAFETY: the buffer is at least `size` bytes and pointer
            // aligned; `handles` lives in the same box as the list, so it
            // outlives every use of the list.
            unsafe {
                check(InitializeProcThreadAttributeList(
                    list.buffer.as_mut_ptr().cast(),
                    1,
                    0,
                    &mut size,
                ))?;
                let attribute = list.buffer.as_mut_ptr().cast();
                if let Err(error) = check(UpdateProcThreadAttribute(
                    attribute,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    list.handles.as_ptr().cast(),
                    list.handles.len() * size_of::<HANDLE>(),
                    null_mut(),
                    null(),
                )) {
                    DeleteProcThreadAttributeList(attribute);
                    return Err(error);
                }
            }
            Ok(list)
        }
    }

    impl Drop for HandleList {
        fn drop(&mut self) {
            // SAFETY: initialized in `new`, deleted once.
            unsafe { DeleteProcThreadAttributeList(self.buffer.as_mut_ptr().cast()) };
        }
    }

    /// Makes a handle inheritable (it is still passed only through the list).
    fn inheritable(file: &File) -> io::Result<HANDLE> {
        let handle = file.as_raw_handle() as HANDLE;
        // SAFETY: a valid handle owned by `file`.
        check(unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) })?;
        Ok(handle)
    }

    pub fn spawn(home: &Home, log: File) -> io::Result<u32> {
        let stdin = File::open("NUL")?;
        let stderr = log.try_clone()?;
        let handles = vec![
            inheritable(&stdin)?,
            inheritable(&log)?,
            inheritable(&stderr)?,
        ];
        let list = HandleList::new(handles.clone())?;
        let exe = std::env::current_exe()?;
        let mut command_line = wide(OsStr::new(&format!("\"{}\" daemon serve", exe.display())));
        let application = wide(exe.as_os_str());
        let directory = wide(home.root().as_os_str());
        let environment = environment(home);
        // SAFETY: zeroed plain structs filled below.
        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = handles[0];
        startup.StartupInfo.hStdOutput = handles[1];
        startup.StartupInfo.hStdError = handles[2];
        startup.lpAttributeList = list.buffer.as_ptr().cast_mut().cast();
        // SAFETY: as above.
        let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: every pointer refers to a live, NUL-terminated buffer of
        // this function; the attribute list and its handles outlive the call.
        check(unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                null(),
                null(),
                1,
                DETACHED_PROCESS
                    | CREATE_NEW_PROCESS_GROUP
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT,
                environment.as_ptr().cast(),
                directory.as_ptr(),
                &startup.StartupInfo,
                &mut info,
            )
        })?;
        // SAFETY: handles returned by CreateProcessW, closed once.
        unsafe {
            CloseHandle(info.hThread);
            CloseHandle(info.hProcess);
        }
        drop(list);
        Ok(info.dwProcessId)
    }
}
