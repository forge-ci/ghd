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

const WAIT_USAGE: &str = "\
ghd wait pr OWNER/REPO#NUMBER --until merged|checks_done|closed [--timeout 0..1800]
ghd wait run OWNER/REPO#RUN_ID --until completed [--timeout 0..1800]
";

const PR_USAGE: &str = "\
ghd pr-wait OWNER/REPO#NUMBER [--timeout 0..1800]

Returns at the first decisive outcome. A PR in the merge queue is one: exit 3.
To follow it to the merge: ghd wait pr OWNER/REPO#NUMBER --until merged
";

pub(crate) fn run(args: &[&str]) -> io::Result<ExitCode> {
    if wants_help(args) {
        return help(WAIT_USAGE);
    }
    submit(parse(args).ok_or_else(|| invalid(args, WAIT_USAGE))?)
}

fn wants_help(args: &[&str]) -> bool {
    args.iter().any(|arg| matches!(*arg, "--help" | "-h"))
}

fn help(usage: &str) -> io::Result<ExitCode> {
    io::stdout().lock().write_all(usage.as_bytes())?;
    Ok(ExitCode::SUCCESS)
}

/// Name the limit when only the timeout is wrong, else show the usage.
fn invalid(args: &[&str], usage: &str) -> io::Error {
    let seconds = args
        .iter()
        .skip_while(|arg| **arg != "--timeout")
        .nth(1)
        .and_then(|value| value.parse::<u64>().ok());
    let message = match seconds {
        Some(seconds) if seconds > MAX_TIMEOUT => format!(
            "--timeout {seconds} is over the limit of {MAX_TIMEOUT} seconds; \
             run the command again to keep waiting (exit 4 means the deadline expired)"
        ),
        _ => format!("expected {}", usage.trim_end()),
    };
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// What to run next when `pr-wait` stops at a PR still in the merge queue.
fn queued_hint(request: &WaitRequest) -> Option<String> {
    (request.kind == "pr" && request.until.is_empty()).then(|| {
        format!(
            "ghd: still in the merge queue; to wait for the merge: \
             ghd wait pr {}/{}#{} --until merged\n",
            request.owner, request.repo, request.id
        )
    })
}

pub(crate) fn run_pr(args: &[&str]) -> io::Result<ExitCode> {
    if wants_help(args) {
        return help(PR_USAGE);
    }
    submit(parse_pr(args).ok_or_else(|| invalid(args, PR_USAGE))?)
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
    if status == 202
        && let Some(hint) = queued_hint(&request)
    {
        io::stderr().lock().write_all(hint.as_bytes())?;
    }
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
    fn a_timeout_over_the_limit_names_the_limit() {
        let args = ["o/r#3", "--timeout", "3000"];
        assert!(parse_pr(&args).is_none());
        let message = invalid(&args, PR_USAGE).to_string();
        assert!(
            message.contains("3000") && message.contains("1800"),
            "{message}"
        );
        // Anything else still shows how to call it.
        let message = invalid(&["o/r"], PR_USAGE).to_string();
        assert!(message.starts_with("expected ghd pr-wait"), "{message}");
    }

    #[test]
    fn a_queued_pr_names_the_command_that_follows_the_merge() {
        let decisive = parse_pr(&["o/r#3"]).expect("valid");
        let hint = queued_hint(&decisive).expect("hint");
        assert!(hint.contains("ghd wait pr o/r#3 --until merged"), "{hint}");
        let explicit = parse(&["pr", "o/r#3", "--until", "checks_done"]).expect("valid");
        assert!(queued_hint(&explicit).is_none());
    }

    #[test]
    fn signal_outcomes_have_stable_exit_codes() {
        assert_eq!(
            [200, 202, 408, 409, 404, 403, 412, 503].map(exit_code),
            [0, 3, 4, 10, 11, 11, 12, 2]
        );
    }
}
