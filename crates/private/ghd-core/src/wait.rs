//! Validation and IPC for watch requests.

use crate::{client, fields, proto::WaitRequest};
use prost::Message;
use std::io::{self, Write};
use std::process::ExitCode;
use std::time::Duration;

pub const MAX_TIMEOUT: u64 = 1800;

pub fn valid(request: &WaitRequest) -> bool {
    let valid_name = |name: &str| fields::valid_name(name) && !matches!(name, "." | "..");
    valid_name(&request.owner)
        && valid_name(&request.repo)
        && (1..=i64::MAX as u64).contains(&request.id)
        && request.timeout <= MAX_TIMEOUT
        && matches!(
            (request.kind.as_str(), request.until.as_str()),
            ("pr", "" | "merged" | "checks_done" | "closed") | ("run", "completed")
        )
}

pub(crate) fn run(kind: &str, args: &[&str]) -> io::Result<ExitCode> {
    let mut request = parse(kind, args).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected ghd pr-wait OWNER/REPO#NUMBER [--until merged|checks_done|closed] \
             or ghd wait run OWNER/REPO#RUN_ID --until completed (optional --timeout 0..1800)",
        )
    })?;
    request.signal_url = std::env::var("GHD_SIGNAL_URL").ok();
    let (status, mut json) = client::call_with_timeout(
        "POST",
        "/v1/wait",
        &request.encode_to_vec(),
        Duration::from_secs(request.timeout + 30),
    )?;
    // The IPC status carries the outcome so the core CLI can print Signal's
    // JSON without introducing a JSON dependency or reparsing the document.
    let code = exit_code(status);
    if code == 2 && !matches!(status, 400 | 503) {
        return Err(io::Error::other(format!("daemon HTTP {status}")));
    }
    json.push(b'\n');
    io::stdout().lock().write_all(&json)?;
    Ok(ExitCode::from(code))
}

fn exit_code(status: u16) -> u8 {
    match status {
        200 => 0,
        202 => 3,
        408 => 4,
        409 => 10,
        404 | 403 => 11,
        412 => 12,
        _ => 2,
    }
}

fn parse(kind: &str, args: &[&str]) -> Option<WaitRequest> {
    let [target, options @ ..] = args else {
        return None;
    };
    let (repo, id) = target.rsplit_once('#')?;
    let (owner, repo) = repo.split_once('/')?;
    let default = if kind == "run" { "completed" } else { "" };
    let (until, timeout) = match options {
        [] => (default, MAX_TIMEOUT),
        ["--timeout", timeout] => (default, timeout.parse().ok()?),
        ["--until", until] => (*until, MAX_TIMEOUT),
        ["--until", until, "--timeout", timeout] | ["--timeout", timeout, "--until", until] => {
            (*until, timeout.parse().ok()?)
        }
        _ => return None,
    };
    let request = WaitRequest {
        owner: owner.to_ascii_lowercase(),
        repo: repo.to_ascii_lowercase(),
        id: id.parse().ok()?,
        kind: kind.into(),
        until: until.into(),
        timeout,
        signal_url: None,
    };
    valid(&request).then_some(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_conditions_for_the_target_kind() {
        let request = parse("pr", &["Owner/Repo#3", "--until", "checks_done"]).expect("valid");
        assert_eq!(request.owner, "owner");
        assert_eq!(request.timeout, 1800);
        assert!(parse("run", &["owner/repo#3", "--until", "merged"]).is_none());
        assert!(parse("run", &["owner/repo#0", "--until", "completed"]).is_none());
    }

    #[test]
    fn signal_outcomes_have_stable_exit_codes() {
        assert_eq!(
            [200, 202, 408, 409, 404, 403, 412, 503].map(exit_code),
            [0, 3, 4, 10, 11, 11, 12, 2]
        );
    }
}
