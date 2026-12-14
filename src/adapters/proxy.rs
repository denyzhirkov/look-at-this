//! What an MCP client launches: a pipe between its stdio and the shared
//! server, which is started here if it is not running. Nothing in this
//! module may touch AppKit or ScreenCaptureKit (see `endpoint`).

use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::endpoint::{Endpoint, HELLO};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// How long the server may take to answer before the client is told it did not start.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// A started server listens within milliseconds; one that is still not
/// there after this long has exited, so another is started.
const RESTART_AFTER: Duration = Duration::from_secs(1);
const RETRY_EVERY: Duration = Duration::from_millis(50);
const HELLO_TIMEOUT: Duration = Duration::from_secs(2);

/// Runs until the client closes stdin or the server goes away.
pub fn run(endpoint: &Endpoint) -> Result<()> {
    let from_server = connect(endpoint, start_server)?;
    let mut to_server = from_server.try_clone()?;
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut to_server);
        // The server ends the session and closes its side, which ends the copy below.
        let _ = to_server.shutdown(Shutdown::Write);
    });
    // Every MCP message ends with a newline, at which stdout flushes.
    io::copy(&mut &from_server, &mut io::stdout().lock())?;
    Ok(())
}

/// A connection the server has greeted, starting a server whenever none answers.
fn connect(endpoint: &Endpoint, start: impl Fn(&Endpoint) -> io::Result<()>) -> Result<UnixStream> {
    let deadline = Instant::now() + START_TIMEOUT;
    let mut started: Option<Instant> = None;
    loop {
        if let Some(stream) = UnixStream::connect(&endpoint.socket).ok().filter(greeted) {
            return Ok(stream);
        }
        if Instant::now() >= deadline {
            return Err(not_started(endpoint).into());
        }
        // One too many does no harm: only one can claim the endpoint.
        if started.is_none_or(|at| at.elapsed() >= RESTART_AFTER) {
            start(endpoint).map_err(|e| format!("cannot start the look-at-this server: {e}"))?;
            started = Some(Instant::now());
        }
        thread::sleep(RETRY_EVERY);
    }
}

/// Whether the server took this connection (see [`HELLO`]).
fn greeted(stream: &UnixStream) -> bool {
    let mut hello = [0; HELLO.len()];
    let read = stream.set_read_timeout(Some(HELLO_TIMEOUT)).and_then(|()| (&mut &*stream).read_exact(&mut hello));
    // macOS refuses this once the server has closed its side; reads then end at once anyway.
    let _ = stream.set_read_timeout(None);
    read.is_ok() && hello == HELLO
}

/// Detached: the server outlives this client to serve the others.
fn start_server(endpoint: &Endpoint) -> io::Result<()> {
    endpoint.create_dir()?;
    let log = File::options().create(true).append(true).open(&endpoint.log)?;
    let mut server = Command::new(std::env::current_exe()?)
        .arg("serve")
        // Not this client's directory, which the server would keep in use.
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        // Its own group, so that signals meant for this client miss it.
        .process_group(0)
        .spawn()?;
    // Reaped whenever it exits, which may be after this process.
    thread::spawn(move || server.wait());
    Ok(())
}

fn not_started(endpoint: &Endpoint) -> String {
    let log = fs::read_to_string(&endpoint.log).unwrap_or_default();
    let last = log.lines().last().map(|line| format!(": {line}")).unwrap_or_default();
    format!(
        "the look-at-this server did not start within {} s{last} (log: {})",
        START_TIMEOUT.as_secs(),
        endpoint.log.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn a_connection_closed_without_a_greeting_is_tried_again_after_starting_a_server() {
        let dir = PathBuf::from(format!("/tmp/lat-proxy-{}", std::process::id()));
        let endpoint = Endpoint::beside(&dir.join("config.toml"));
        let claim = endpoint.claim().unwrap().unwrap();
        let server = thread::spawn(move || {
            // A server on its way out: the connection closes unserved.
            drop(claim.listener.accept().unwrap());
            let (mut stream, _) = claim.listener.accept().unwrap();
            stream.write_all(HELLO).unwrap();
            stream.write_all(b"served").unwrap();
        });

        let starts = AtomicUsize::new(0);
        let mut stream = connect(&endpoint, |_| {
            starts.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
        .unwrap();

        let mut rest = String::new();
        stream.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "served", "the greeting is not passed on to the client");
        assert_eq!(starts.load(Ordering::Relaxed), 1, "a server was asked for once the first try failed");
        server.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }
}
