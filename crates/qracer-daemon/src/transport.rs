//! Local IPC transport: a Unix domain socket at `$QRACER_HOME/run/qracer.sock`
//! (directory 0700, socket 0600), or on Windows a named pipe
//! `\\.\pipe\qracer-<user SID>-<hash of QRACER_HOME>`.
//!
//! On Unix the client checks the socket directory (owner, 0700, no symlink)
//! and the peer uid before sending anything. On Windows every pipe instance
//! has a protected DACL that grants access to the current user's SID only,
//! the first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`, remote
//! clients are rejected, and the client checks that the server process
//! (`GetNamedPipeServerProcessId`) runs as the same user.

use std::io;

use tokio::io::{AsyncRead, AsyncWrite};

use crate::home::Home;

/// A connected byte stream.
pub trait Connection: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Connection for T {}

pub type Stream = Box<dyn Connection>;

pub use imp::{Listener, connect};

#[cfg(unix)]
mod imp {
    use std::fs;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use tokio::net::{UnixListener, UnixStream};

    use super::Stream;
    use crate::home::Home;

    pub struct Listener {
        inner: UnixListener,
        path: PathBuf,
    }

    impl Listener {
        /// Binds the socket. The caller must hold the daemon lock, which makes
        /// removing a leftover socket file safe.
        pub fn bind(home: &Home) -> io::Result<Self> {
            let path = home.socket_path();
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let inner = UnixListener::bind(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            Ok(Listener { inner, path })
        }

        pub async fn accept(&mut self) -> io::Result<Stream> {
            let (stream, _) = self.inner.accept().await?;
            Ok(Box::new(stream))
        }

        /// Stops accepting connections; the socket file stays until [`Self::close`].
        pub fn stop_accepting(self) -> ClosedListener {
            ClosedListener { path: self.path }
        }
    }

    /// A listener that no longer accepts; dropping it leaves the file.
    pub struct ClosedListener {
        path: PathBuf,
    }

    impl ClosedListener {
        pub fn remove(self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    /// Connects after checking the socket directory, and accepts the peer
    /// only if it runs as the same user.
    pub async fn connect(home: &Home) -> io::Result<Stream> {
        home.check_socket_dir()?;
        let stream = UnixStream::connect(home.socket_path()).await?;
        let peer = stream.peer_cred()?.uid();
        if peer != crate::home::current_uid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "the socket at {} belongs to uid {peer}",
                    home.socket_path().display()
                ),
            ));
        }
        Ok(Box::new(stream))
    }
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::time::Duration;

    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};

    use super::{Stream, pipe_name};
    use crate::home::Home;
    use crate::win;

    const ERROR_PIPE_BUSY: i32 = 231;

    pub struct Listener {
        name: String,
        security: win::PrivateSecurity,
        next: NamedPipeServer,
    }

    /// One pipe instance whose DACL admits the current user only.
    fn create(
        name: &str,
        security: &win::PrivateSecurity,
        first: bool,
    ) -> io::Result<NamedPipeServer> {
        let mut attributes = security.attributes();
        // SAFETY: `attributes` points at a security descriptor that `security`
        // keeps alive for the duration of the call.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(name, (&raw mut attributes).cast())
        }
    }

    impl Listener {
        /// Creates the first instance of the pipe: `first_pipe_instance`
        /// fails if anyone (also another user) already created the name.
        pub fn bind(home: &Home) -> io::Result<Self> {
            let user = win::current_user_sid()?;
            let name = pipe_name(&user, home);
            let security = win::PrivateSecurity::for_sid(&user)?;
            let next = create(&name, &security, true)?;
            Ok(Listener {
                name,
                security,
                next,
            })
        }

        pub async fn accept(&mut self) -> io::Result<Stream> {
            if let Err(error) = self.next.connect().await {
                // An instance whose client went away before the connection
                // completed cannot be connected again: replace it, so the
                // next accept waits on a usable instance instead of failing
                // the same way forever.
                self.next = create(&self.name, &self.security, false)?;
                return Err(error);
            }
            let fresh = create(&self.name, &self.security, false)?;
            let connected = std::mem::replace(&mut self.next, fresh);
            Ok(Box::new(connected))
        }

        pub fn stop_accepting(self) -> ClosedListener {
            ClosedListener
        }
    }

    pub struct ClosedListener;

    impl ClosedListener {
        pub fn remove(self) {}
    }

    /// Connects and accepts the server only if its process runs as the
    /// current user (the counterpart of the Unix peer uid check).
    pub async fn connect(home: &Home) -> io::Result<Stream> {
        let user = win::current_user_sid()?;
        let name = pipe_name(&user, home);
        for _ in 0..50 {
            match ClientOptions::new().open(&name) {
                Ok(client) => {
                    let server = win::pipe_server_pid(&client)?;
                    let owner = win::process_user_sid(server)?;
                    if owner != user {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!(
                                "the pipe {name} is served by process {server} of {owner}, not by you ({user})"
                            ),
                        ));
                    }
                    return Ok(Box::new(client));
                }
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "named pipe stayed busy",
        ))
    }
}

/// Windows pipe name for this home: per user (by SID, which is ASCII
/// whatever the user name is) and per `QRACER_HOME`.
#[cfg_attr(not(windows), allow(dead_code))]
fn pipe_name(user_sid: &str, home: &Home) -> String {
    format!(r"\\.\pipe\qracer-{user_sid}-{:016x}", home.root_hash())
}

/// Whether a connection attempt failed because nothing is listening.
pub fn is_not_running(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

/// Connects if a daemon is listening.
pub async fn try_connect(home: &Home) -> io::Result<Option<Stream>> {
    match connect(home).await {
        Ok(stream) => Ok(Some(stream)),
        Err(error) if is_not_running(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_name_is_ascii_and_per_user_and_home() {
        // Built from the SID, never from USERNAME (which may be non-ASCII).
        let home = Home::new("/tmp/qh-pipe");
        let name = pipe_name("S-1-5-21-1-2-3-1001", &home);
        assert!(name.is_ascii(), "{name}");
        assert!(
            name.starts_with(r"\\.\pipe\qracer-S-1-5-21-1-2-3-1001-"),
            "{name}"
        );
        assert_ne!(name, pipe_name("S-1-5-21-1-2-3-1002", &home));
        assert_ne!(
            name,
            pipe_name("S-1-5-21-1-2-3-1001", &Home::new("/tmp/qh-other"))
        );
    }
}
