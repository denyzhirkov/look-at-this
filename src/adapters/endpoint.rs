//! Where the one shared server and the per-client proxies meet: a Unix
//! socket beside the config.
//!
//! Two server processes started from the same executable make
//! ScreenCaptureKit drop answers in both, so every MCP client talks to the
//! same server through a proxy that never touches ScreenCaptureKit.

use std::fs::{self, File, TryLockError};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

/// The server's first bytes on every connection it has taken. A connection
/// that closes without them was never served (the server was on its way
/// out), so the proxy can safely try again.
pub const HELLO: &[u8] = b"look-at-this\n";

pub struct Endpoint {
    pub socket: PathBuf,
    /// What the server writes to stderr: nobody's terminal outlives it.
    pub log: PathBuf,
    lock: PathBuf,
}

/// Being the server. Dropping `lock` gives the role up.
pub struct Claim {
    pub listener: UnixListener,
    /// The user this server belongs to: nobody else may connect.
    pub owner: u32,
    pub lock: File,
}

impl Endpoint {
    pub fn beside(config_path: &Path) -> Self {
        Self {
            socket: config_path.with_file_name("server.sock"),
            log: config_path.with_file_name("server.log"),
            lock: config_path.with_file_name("server.lock"),
        }
    }

    pub fn create_dir(&self) -> io::Result<()> {
        fs::create_dir_all(self.socket.parent().unwrap_or(Path::new(".")))
    }

    /// Makes this process the server, or returns `None` if another process
    /// already is. The lock, not the socket file, decides: a server that
    /// died leaves its socket behind, but the system drops its lock.
    pub fn claim(&self) -> io::Result<Option<Claim>> {
        self.create_dir()?;
        let lock = File::options().create(true).truncate(false).write(true).open(&self.lock)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        match fs::remove_file(&self.socket) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let listener = UnixListener::bind(&self.socket)?;
        let owner = fs::metadata(&self.socket)?.uid();
        Ok(Some(Claim { listener, owner, lock }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn only_one_process_is_the_server_and_a_dead_ones_socket_is_replaced() {
        // Short: a socket path holds about a hundred bytes.
        let dir = PathBuf::from(format!("/tmp/lat-{}", std::process::id()));
        let endpoint = Endpoint::beside(&dir.join("config.toml"));

        let first = endpoint.claim().unwrap().expect("nobody else is the server");
        assert!(endpoint.claim().unwrap().is_none(), "the role is taken");
        assert!(UnixStream::connect(&endpoint.socket).is_ok());

        // The socket file outlives its server; the lock does not.
        drop(first);
        assert!(UnixStream::connect(&endpoint.socket).is_err());
        let second = endpoint.claim().unwrap().expect("the role is free again");
        assert!(UnixStream::connect(&endpoint.socket).is_ok());

        drop(second);
        fs::remove_dir_all(dir).unwrap();
    }
}
