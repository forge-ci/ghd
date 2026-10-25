//! One blocking call to the daemon over a kernal-api broker v2 connection, so
//! a warm `ghd` invocation builds no runtime and no TLS stack. When no daemon
//! is running, the client starts it (once, under a lock) and retries.

use crate::service::{self, SERVICE, VERSION};
use crate::wire;
use kernal_api::broker_v2::{self, BrokerV2Error, Connection};
use kernal_api::platform::executable;
use kernal_api::platform::process::{
    self as kprocess, DaemonStdio, DaemonStdioSource, SyncEnvironment,
};
use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const START_DEADLINE: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(120);
/// A bound broker answers Hello in microseconds; with none bound the dial
/// fails at once, so this only bounds a wedged broker.
const HELLO_DEADLINE: Duration = Duration::from_secs(2);

/// `(status, body)` from the daemon, starting it if it is not running.
pub fn call(method: &str, path: &str, body: &[u8]) -> io::Result<(u16, Vec<u8>)> {
    let mut conn = match connect() {
        Ok(conn) => conn,
        Err(e) if e.daemon_not_running() => start_daemon()?,
        Err(e) => return Err(service::to_io(e)),
    };
    conn.set_read_timeout(Some(READ_TIMEOUT))?;
    wire::exchange(&mut conn, method, path, body)
}

fn connect() -> Result<Connection, BrokerV2Error> {
    broker_v2::connect(SERVICE, SERVICE, VERSION, HELLO_DEADLINE)
}

/// The `ghd` executable that runs the daemon: `$GHD_EXE`, this process when
/// it is `ghd` itself, else `ghd` on PATH (the Python binding's case).
fn daemon_exe() -> io::Result<PathBuf> {
    if let Some(exe) = std::env::var_os("GHD_EXE").filter(|e| !e.is_empty()) {
        return Ok(PathBuf::from(exe));
    }
    let current = executable::current_image()?;
    if executable::stem_matches(current.as_os_str(), "ghd") {
        return Ok(current);
    }
    executable::find_on_path(OsStr::new(&executable::file_name("ghd"))).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "ghd executable not found; set GHD_EXE",
        )
    })
}

/// Launch `ghd daemon` detached and wait, bounded, for it to publish. An
/// exclusive lock makes concurrent cold clients start exactly one daemon:
/// the rest wait on the lock, then connect to the one that published.
fn start_daemon() -> io::Result<Connection> {
    let dir = service::runtime_dir()?;
    let lock = std::fs::File::create(dir.join("ghd-start.lock"))?;
    lock.lock()?;
    if let Ok(conn) = connect() {
        return Ok(conn);
    }
    let log_path = dir.join("ghd-daemon.log");
    let log = std::fs::File::create(&log_path)?;
    kprocess::spawn_sync_daemon(
        Command::new(daemon_exe()?).arg("daemon"),
        DaemonStdio {
            stdout: DaemonStdioSource::File(&log),
            stderr: DaemonStdioSource::File(&log),
        },
        SyncEnvironment::Inherit,
        true,
    )?;
    let deadline = Instant::now() + START_DEADLINE;
    loop {
        match connect() {
            Ok(conn) => return Ok(conn),
            Err(e) if !e.daemon_not_running() => return Err(service::to_io(e)),
            Err(_) if Instant::now() >= deadline => break,
            Err(_) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    Err(io::Error::other(format!(
        "ghd daemon did not come up within {START_DEADLINE:?}; see {}",
        log_path.display()
    )))
}
