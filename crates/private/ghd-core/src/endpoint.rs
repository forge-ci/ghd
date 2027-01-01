//! Where the daemon listens: `<state dir>/endpoint-p<PROTOCOL>` holds
//! `port token`, written owner-private by the daemon and read by every client.
//!
//! The file name carries the wire protocol, so a client never even finds a
//! daemon built for another protocol (forge-ci/ghd#31): two builds that
//! disagree run side by side, and nobody has to kill the other's daemon.
//! Daemons from before the handshake wrote the bare `endpoint` file.

use crate::{identity::Identity, platform};
use std::io;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub port: u16,
    pub token: String,
}

pub fn state_dir() -> io::Result<PathBuf> {
    directory(&Identity::resolve(None)?)
}

/// The client/daemon wire protocol. Bump it on ANY change to a request or
/// response field or its meaning (e.g. 2: `PrViewRequest.compact`, #23;
/// 6: identity-isolated coherent caching & snapshots, #18).
pub const PROTOCOL: u32 = 7;
/// What a daemon that no longer takes requests answers, always with HTTP 503.
pub const STOPPING: &str = "daemon is stopping; retry after restart";

/// `<name>-p<PROTOCOL>`: per-protocol state files (endpoint, lock, log).
pub fn versioned(name: &str) -> String {
    format!("{name}-p{PROTOCOL}")
}

pub fn file_name() -> String {
    versioned("endpoint")
}

/// What `GET /v1/health` answers; the client's handshake checks it exactly.
pub fn health_body() -> String {
    format!("ok protocol={PROTOCOL}")
}

pub fn directory(identity: &Identity) -> io::Result<PathBuf> {
    Ok(identity.directory(&platform::fs::state_dir()?))
}

pub fn path_for(identity: &Identity) -> io::Result<PathBuf> {
    Ok(directory(identity)?.join(file_name()))
}

pub fn parse(text: &str) -> io::Result<Endpoint> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "bad endpoint file");
    let mut parts = text.split_whitespace();
    let port = parts.next().and_then(|p| p.parse().ok()).ok_or_else(bad)?;
    let token = parts
        .next()
        .filter(|t| !t.is_empty())
        .ok_or_else(bad)?
        .to_string();
    Ok(Endpoint { port, token })
}

pub fn read() -> io::Result<Endpoint> {
    read_for(&Identity::resolve(None)?)
}

pub fn read_for(identity: &Identity) -> io::Result<Endpoint> {
    let bytes = platform::fs::read_private_file(&path_for(identity)?, 4096)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    parse(text)
}

pub fn write(endpoint: &Endpoint) -> io::Result<()> {
    write_for(&Identity::resolve(None)?, endpoint)
}

pub fn write_for(identity: &Identity, endpoint: &Endpoint) -> io::Result<()> {
    let dir = directory(identity)?;
    write_in_dir(&dir, endpoint)
}

pub fn write_in_dir(dir: &std::path::Path, endpoint: &Endpoint) -> io::Result<()> {
    platform::fs::create_private_dir(dir)?;
    platform::fs::write_private(
        &dir.join(file_name()),
        format!("{} {}\n", endpoint.port, endpoint.token).as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_child() {
        if crate::env::is_set(crate::env::EnvKey::GhdIdentityTest) {
            println!(
                "GHD_TEST_PATH={}",
                state_dir().expect("state directory").display()
            );
        }
    }

    fn child_path(host: &str, token: &str) -> String {
        use crate::env::{CommandEnvExt, EnvKey};
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", "endpoint::tests::identity_child", "--nocapture"])
            .env_key(EnvKey::GhdIdentityTest, "1")
            .env_key(EnvKey::GhHost, host)
            .env_key(EnvKey::GhToken, token)
            .env_key(EnvKey::GhEnterpriseToken, token)
            .output()
            .expect("child test");
        assert!(output.status.success(), "child failed");
        String::from_utf8(output.stdout)
            .expect("utf8")
            .lines()
            .find_map(|line| line.strip_prefix("GHD_TEST_PATH="))
            .expect("directory marker")
            .to_string()
    }

    #[test]
    fn credentials_and_hosts_cannot_share_a_daemon_directory() {
        let first = child_path("github.com", "test-identity-a");
        let rotated = child_path("github.com", "test-identity-b");
        let enterprise = child_path("github.example.com", "test-identity-a");
        assert_ne!(
            first, rotated,
            "token rotation must select a different daemon"
        );
        assert_ne!(first, enterprise, "hosts must not share a daemon");
        assert!(
            !first.contains("test-identity-a"),
            "do not expose tokens in paths"
        );
    }

    #[test]
    fn parses_port_and_token() {
        assert_eq!(
            parse("4123 abcd\n").expect("test fixture"),
            Endpoint {
                port: 4123,
                token: "abcd".into()
            }
        );
    }

    #[test]
    fn endpoint_file_is_keyed_by_protocol_so_older_daemons_are_invisible() {
        let name = file_name();
        assert_ne!(
            name, "endpoint",
            "pre-handshake daemons write the bare `endpoint` file"
        );
        assert!(name.ends_with(&PROTOCOL.to_string()));
    }

    #[test]
    fn rejects_a_missing_token() {
        assert!(parse("4123").is_err());
        assert!(parse("").is_err());
    }
}
