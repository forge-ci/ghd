//! Authenticated lifecycle and redacted cache operations; never signal a PID.
use crate::{
    client,
    coherence::{Journal, WriterStatus},
    endpoint, governor,
    governor_ledger::Ledger,
    identity::Identity,
    json_codec::ObjectWriter,
    refusal::{Reason, Refused},
};
use kernal_api::json::{Layout, Value};
use std::{
    fs::File,
    io,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub fn custody(identity: &Identity, role: &str) -> io::Result<File> {
    if !matches!(role, "owner" | "maintenance") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid custody role",
        ));
    }
    // A daemon of another protocol may still be serving a wait. It owns its own
    // endpoint file, so it must not keep this one from starting.
    let role = match role {
        "owner" => endpoint::versioned(role),
        _ => role.into(),
    };
    crate::durable::lock_directory(&endpoint::directory(identity)?.join(role)).map(|(file, _)| file)
}
fn existing(identity: &Identity, method: &str, path: &str) -> io::Result<(u16, Vec<u8>)> {
    let ep = endpoint::read_for(identity)?;
    client::send_existing(identity, &ep, method, path, &[])
}
pub fn run(args: &[&str]) -> io::Result<()> {
    let identity = Identity::resolve(None)?;
    match args {
        ["status"] => {
            let status = match endpoint::read_for(&identity) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => "missing",
                Err(e) => return Err(e),
                Ok(ep) => {
                    if client::compatible(&identity, &ep) {
                        "healthy"
                    } else {
                        "stale"
                    }
                }
            };
            print_json(&status_report(&identity, status)?)?;
            if status != "healthy" {
                return Err(crate::compat::exit_error(3));
            }
        }
        [command @ ("start" | "restart" | "stop")] => {
            crate::config::validate()?;
            let _maintenance = maintenance(&identity)?;
            match *command {
                "stop" => stop(&identity)?,
                "restart" => hand_over(&identity)?,
                _ => {}
            }
            if *command != "stop" {
                client::start_daemon(&identity)?;
            }
            println!(
                "{{\"status\":\"{}\"}}",
                if *command == "stop" {
                    "stopped"
                } else {
                    "healthy"
                }
            );
        }
        [command @ ("ledger" | "dashboard")] => {
            let path = if *command == "ledger" {
                "/v1/ledger"
            } else {
                "/v1/dashboard"
            };
            let (status, body) = existing(&identity, "GET", path)?;
            if status != 200 {
                return Err(io::Error::other(
                    "diagnostics unsupported; restart after upgrading",
                ));
            }
            io::stdout().lock().write_all(&body)?;
            println!();
        }
        ["cache", command @ ("keys" | "flush" | "stats")] => {
            let (method, path) = match *command {
                "flush" => ("POST", "/v1/admin/flush"),
                "keys" => ("GET", "/v1/admin/keys"),
                _ => ("GET", "/v1/stats"),
            };
            let (status, body) = existing(&identity, method, path)?;
            if status != 200 {
                return Err(io::Error::other(
                    String::from_utf8_lossy(&body).into_owned(),
                ));
            }
            io::stdout().lock().write_all(&body)?;
            println!();
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected daemon start|stop|restart|status or cache stats|keys|flush",
            ));
        }
    }
    Ok(())
}
fn print_json(value: &Value) -> io::Result<()> {
    let mut text = kernal_api::json::encode(value, Layout::Compact).map_err(io::Error::other)?;
    text.push(b'\n');
    io::stdout().lock().write_all(&text)
}

fn writer_rows(writers: &[WriterStatus]) -> Vec<Value> {
    writers
        .iter()
        .map(|writer| {
            let pids = writer.pids.iter().map(|pid| Value::Unsigned((*pid).into()));
            ObjectWriter::new()
                .field_u64("id", writer.id)
                .field_str("state", writer.state)
                .field_u64("age_seconds", writer.age_seconds)
                .field_array("pids", pids.collect())
                .finish()
        })
        .collect()
}

/// `ghd writers [clear]`: the writes that hold back the cache on this machine.
pub fn writers(clear: bool) -> io::Result<()> {
    let journal = Journal::global()?;
    let mut report = ObjectWriter::new();
    if clear {
        let cleared = journal.clear_dead()?;
        report = report
            .field_u64("cleared", cleared.writers)
            .field_bool("repaired", cleared.repaired);
    }
    let writers = journal.writers()?;
    print_json(
        &report
            .field_array("writers", writer_rows(&writers))
            .finish(),
    )
}

/// Health plus everything that can hold a call back. Nothing here starts a
/// daemon or changes state, so it also works while GitHub is unreachable.
fn status_report(identity: &Identity, status: &str) -> io::Result<Value> {
    let mut report = ObjectWriter::new().field_str("status", status);
    report = match Journal::global()?.writers() {
        Ok(writers) => report.field_array("writers", writer_rows(&writers)),
        Err(error) => report.field_str("writers_error", error.to_string()),
    };
    let governor = Ledger::at(
        endpoint::directory(identity)?.join("governor-v1"),
        identity.key().into(),
        0,
    );
    report = match governor.snapshot() {
        Ok(state) => report.field_array("blocks", blocks(&state)),
        Err(error) => report.field_str("blocks_error", error.to_string()),
    };
    Ok(report
        .field_array("other_daemons", other_daemons(identity)?)
        .finish())
}

/// Why calls are refused at this moment, one row for each reason.
fn blocks(state: &governor::State) -> Vec<Value> {
    let row = |refused: Refused, bucket: Option<&str>| {
        let row = ObjectWriter::new()
            .field_str("reason", refused.reason.name())
            .field_u64("retry_after_seconds", refused.retry_after_seconds());
        match bucket {
            Some(bucket) => row.field_str("bucket", bucket),
            None => row,
        }
        .finish()
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let cooldown = (state.blocked_until > now).then(|| {
        let refused = Refused {
            reason: Reason::Cooldown,
            until: state.blocked_until,
        };
        row(refused, None)
    });
    let empty = state
        .buckets
        .iter()
        .filter(|(_, budget)| budget.remaining == 0 && budget.reset > now)
        .map(|(name, budget)| {
            let refused = Refused {
                reason: Reason::Budget,
                until: budget.reset,
            };
            row(refused, Some(name))
        });
    cooldown.into_iter().chain(empty).collect()
}

/// Every other daemon of this user that answers: other credentials, and older
/// protocols that an upgrade left running.
fn other_daemons(identity: &Identity) -> io::Result<Vec<Value>> {
    let own = endpoint::path_for(identity)?;
    let root = endpoint::state_dir()?.join("identities-v1");
    let mut found = Vec::new();
    for directory in entries(&root)? {
        let key = directory
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        for path in entries(&directory)? {
            let Some(protocol) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix("endpoint-p"))
                .and_then(|protocol| protocol.parse::<u64>().ok())
            else {
                continue;
            };
            if path == own {
                continue;
            }
            let answers = std::fs::read_to_string(&path)
                .and_then(|text| endpoint::parse(&text))
                .is_ok_and(|ep| client::answers(&key, &ep));
            if answers {
                found.push(
                    ObjectWriter::new()
                        .field_str("identity", key.chars().take(12).collect::<String>())
                        .field_bool("same_identity", key == identity.key())
                        .field_u64("protocol", protocol)
                        .finish(),
                );
            }
        }
    }
    Ok(found)
}

/// Ask daemons of older protocols for this credential to stop. They refuse
/// while they serve a request or a wait, so the caller asks again later.
pub fn retire_older(identity: &Identity) -> io::Result<()> {
    for path in entries(&endpoint::directory(identity)?)? {
        let older = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("endpoint-p"))
            .and_then(|protocol| protocol.parse::<u32>().ok())
            .is_some_and(|protocol| protocol < endpoint::PROTOCOL);
        if older
            && let Ok(ep) = std::fs::read_to_string(&path).and_then(|text| endpoint::parse(&text))
        {
            let _ = client::send_existing(identity, &ep, "POST", "/v1/admin/stop", &[]);
        }
    }
    Ok(())
}

fn entries(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = match std::fs::read_dir(directory) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()?,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Vec::new()
        }
        Err(error) => return Err(error),
    };
    paths.sort();
    Ok(paths)
}

/// Free the daemon's place at once; it finishes its requests and waits on its
/// own. One that cannot do that is asked to stop, and refuses while it is busy.
fn hand_over(identity: &Identity) -> io::Result<()> {
    match existing(identity, "POST", "/v1/admin/drain") {
        Ok((200, _)) => released(identity),
        _ => stop(identity),
    }
}

fn stop(identity: &Identity) -> io::Result<()> {
    match existing(identity, "POST", "/v1/admin/stop") {
        Ok((200, _)) => {}
        Ok((status, body)) => {
            return Err(io::Error::other(format!(
                "stop refused (HTTP {status}): {}",
                String::from_utf8_lossy(&body)
            )));
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) => {}
        Err(e) => return Err(e),
    }
    released(identity)
}

fn released(identity: &Identity) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match custody(identity, "owner") {
            Ok(_released) => return Ok(()),
            Err(e) if Instant::now() >= deadline => {
                return Err(io::Error::other(format!(
                    "daemon ownership not released: {e}"
                )));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}

fn maintenance(identity: &Identity) -> io::Result<File> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match custody(identity, "maintenance") {
            Ok(lock) => return Ok(lock),
            Err(error) if Instant::now() >= deadline => return Err(error),
            Err(_) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}
