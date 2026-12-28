//! Validation and IPC for watch requests.

use crate::env::{self, EnvKey};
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

pub(crate) fn run(args: &[&str]) -> io::Result<ExitCode> {
    let request = parse(args).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected ghd wait pr OWNER/REPO#NUMBER --until merged|checks_done|closed \
             or ghd wait run OWNER/REPO#RUN_ID --until completed (optional --timeout 0..1800)",
        )
    })?;
    submit(request)
}

pub(crate) fn run_pr(args: &[&str]) -> io::Result<ExitCode> {
    let request = parse_pr(args).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected ghd pr-wait OWNER/REPO#NUMBER [--timeout 0..1800]",
        )
    })?;
    submit(request)
}

fn parse_pr(args: &[&str]) -> Option<WaitRequest> {
    match args {
        [target] => request("pr", target, "", MAX_TIMEOUT),
        [target, "--timeout", timeout] => request("pr", target, "", timeout.parse().ok()?),
        _ => None,
    }
}

fn submit(mut request: WaitRequest) -> io::Result<ExitCode> {
    request.signal_url = env::get_opt(EnvKey::GhdSignalUrl);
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

fn parse(args: &[&str]) -> Option<WaitRequest> {
    let [kind, target, options @ ..] = args else {
        return None;
    };
    let (until, timeout) = match options {
        ["--until", until] => (*until, MAX_TIMEOUT),
        ["--until", until, "--timeout", timeout] | ["--timeout", timeout, "--until", until] => {
            (*until, timeout.parse().ok()?)
        }
        _ => return None,
    };
    if until.is_empty() {
        return None;
    }
    request(kind, target, until, timeout)
}

fn request(kind: &str, target: &str, until: &str, timeout: u64) -> Option<WaitRequest> {
    let (repo, id) = target.rsplit_once('#')?;
    let (owner, repo) = repo.split_once('/')?;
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
        let request = parse(&["pr", "Owner/Repo#3", "--until", "checks_done"]).expect("valid");
        assert_eq!(request.owner, "owner");
        assert_eq!(request.timeout, 1800);
        assert!(parse(&["run", "owner/repo#3", "--until", "merged"]).is_none());
        assert!(parse(&["run", "owner/repo#0", "--until", "completed"]).is_none());
    }

    #[test]
    fn decisive_pr_wait_needs_only_a_target() {
        let request = parse_pr(&["Owner/Repo#3"]).expect("valid");
        assert!(request.until.is_empty());
        assert_eq!(request.timeout, MAX_TIMEOUT);
        assert_eq!(
            parse_pr(&["o/r#3", "--timeout", "5"])
                .expect("valid")
                .timeout,
            5
        );
        assert!(parse_pr(&["o/r#3", "--until", "merged"]).is_none());
        assert!(parse(&["pr", "o/r#3", "--until", ""]).is_none());
    }

    #[test]
    fn signal_outcomes_have_stable_exit_codes() {
        assert_eq!(
            [200, 202, 408, 409, 404, 403, 412, 503].map(exit_code),
            [0, 3, 4, 10, 11, 11, 12, 2]
        );
    }
}
