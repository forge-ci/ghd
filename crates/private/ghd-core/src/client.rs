//! One std-only HTTP/1.1 call to the loopback daemon, so a warm `ghd`
//! invocation builds no runtime and no TLS stack. When nothing answers, the
//! client starts the daemon once under a lock. A dispatched call is never
//! replayed when its reply is lost.
//!
//! Version skew (#31): the endpoint file is keyed by protocol, and the start
//! path's `/v1/health` handshake requires the exact
//! protocol, so an incompatible daemon is never used — and never killed: the
//! client starts its own on the protocol's own endpoint instead (#31).

use crate::endpoint::{self, Endpoint};
use crate::env::{self, EnvKey};
use crate::refusal::Refused;
use crate::{identity::Identity, platform};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const START_DEADLINE: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(120);

/// `(status, body)` from the daemon, starting it if it is not running.
pub fn call(method: &str, path: &str, body: &[u8]) -> io::Result<(u16, Vec<u8>)> {
    call_host(None, method, path, body)
}

pub(crate) fn call_with_timeout(
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> io::Result<(u16, Vec<u8>)> {
    call_host_with_timeout(None, method, path, body, timeout)
}

pub fn call_host(
    host: Option<&str>,
    method: &str,
    path: &str,
    body: &[u8],
) -> io::Result<(u16, Vec<u8>)> {
    call_host_with_timeout(host, method, path, body, READ_TIMEOUT)
}

static WAIT_UNTIL: OnceLock<Instant> = OnceLock::new();

/// Let this process wait, `limit` in total, for refused calls to be accepted.
pub fn wait_out_refusals(limit: Duration) {
    let _ = WAIT_UNTIL.set(Instant::now() + limit);
}

/// Repeat a refused call while the caller's own limit allows it. A refusal
/// means the call was never sent, so this cannot run anything twice.
fn call_host_with_timeout(
    host: Option<&str>,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> io::Result<(u16, Vec<u8>)> {
    loop {
        let error = match call_once(host, method, path, body, timeout) {
            Ok(reply) => return Ok(reply),
            Err(error) => error,
        };
        let pause = crate::cli::refused(&error)
            .map(|refused| Duration::from_secs(refused.retry_after_seconds()));
        match (pause, WAIT_UNTIL.get()) {
            (Some(pause), Some(until)) if Instant::now() + pause <= *until => {
                std::thread::sleep(pause);
            }
            _ => return Err(error),
        }
    }
}

fn call_once(
    host: Option<&str>,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> io::Result<(u16, Vec<u8>)> {
    let identity = match Identity::resolve(host) {
        Ok(identity) => identity,
        Err(err) if path == "/v1/wait" && is_missing_auth(&err) => {
            return Ok((
                412,
                br#"{"outcome":"no_auth","reason":"github_auth_required","terminal":true}"#
                    .to_vec(),
            ));
        }
        Err(err) => return Err(err),
    };
    if let Ok(endpoint) = endpoint::read_for(&identity)
        && let Ok(stream) = TcpStream::connect(("127.0.0.1", endpoint.port))
    {
        // Once connected, any failure may follow dispatch. Never replay it.
        let reply = send_connected(
            stream,
            identity.key(),
            &endpoint,
            method,
            path,
            body,
            timeout,
        )?;
        let stopping = reply.0 == 503 && reply.1 == endpoint::STOPPING.as_bytes();
        if reply.0 != 401 && !stopping {
            return Ok(reply);
        }
        // Both are rejected before routing and therefore safe to rediscover.
    }
    send_existing_with_timeout(
        &identity,
        &start_daemon(&identity)?,
        method,
        path,
        body,
        timeout,
    )
}

fn is_missing_auth(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
    ) || err
        .get_ref()
        .is_some_and(|cause| cause.is::<NoGitHubAuth>())
        || err
            .to_string()
            .contains("missing or invalid GitHub credential")
}

pub(crate) fn send_existing(
    identity: &Identity,
    ep: &Endpoint,
    method: &str,
    path: &str,
    body: &[u8],
) -> io::Result<(u16, Vec<u8>)> {
    send_existing_with_timeout(identity, ep, method, path, body, READ_TIMEOUT)
}

fn send_existing_with_timeout(
    identity: &Identity,
    ep: &Endpoint,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> io::Result<(u16, Vec<u8>)> {
    let stream = TcpStream::connect(("127.0.0.1", ep.port))?;
    send_connected(stream, identity.key(), ep, method, path, body, timeout)
}

/// Whether a daemon still answers at an endpoint recorded for `identity_key`,
/// whatever its protocol.
pub(crate) fn answers(identity_key: &str, ep: &Endpoint) -> bool {
    TcpStream::connect(("127.0.0.1", ep.port))
        .and_then(|stream| {
            let health = ("GET", "/v1/health");
            send_connected(
                stream,
                identity_key,
                ep,
                health.0,
                health.1,
                &[],
                READ_TIMEOUT,
            )
        })
        .is_ok_and(|(status, _)| status == 200)
}

pub fn caller_key() -> io::Result<String> {
    let value = match env::get(EnvKey::GhdCallerId) {
        Ok(value) if value.len() <= 256 => value.into_bytes(),
        Err(std::env::VarError::NotPresent) => std::env::current_dir()?
            .as_os_str()
            .as_encoded_bytes()
            .to_vec(),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "GHD_CALLER_ID must contain at most 256 UTF-8 bytes",
            ));
        }
    };
    Ok(kernal_api::hash::blake3_bytes(&value).to_hex())
}

fn send_connected(
    mut stream: TcpStream,
    identity_key: &str,
    ep: &Endpoint,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> io::Result<(u16, Vec<u8>)> {
    stream.set_read_timeout(Some(
        if path.starts_with("/v1/admin/") || path == "/v1/health" {
            Duration::from_secs(5)
        } else {
            timeout
        },
    ))?;
    stream.set_write_timeout(Some(READ_TIMEOUT))?;
    let policy = crate::request_policy::current();
    let controlled = policy.active() && method == "POST";
    let path = if controlled {
        if path == "/v2/snapshot" {
            "/v3/snapshot".into()
        } else {
            path.replacen("/v1/", "/v2/", 1)
        }
    } else {
        path.into()
    };
    let policy_header = if controlled {
        format!("X-Ghd-Cache-Policy: {}\r\n", policy.header())
    } else {
        String::new()
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nX-Ghd-Identity: {}\r\nX-Ghd-Caller: {}\r\n{policy_header}\
         Content-Type: application/x-protobuf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        ep.token,
        identity_key,
        caller_key()?,
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let reply = parse_response(&raw).map_err(|error| io::Error::new(error.kind(),
        format!("daemon reply lost or invalid; request may have executed and was not replayed: {error}")))?;
    match refusal(&raw) {
        Some(refused) => Err(io::Error::other(refused)),
        None => Ok(reply),
    }
}

fn refusal(raw: &[u8]) -> Option<Refused> {
    let end = raw.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..end]).ok()?;
    crate::governor::header(head, crate::refusal::HEADER).and_then(Refused::parse)
}

/// Split a complete HTTP/1.1 response into status and (de-chunked) body.
pub fn parse_response(raw: &[u8]) -> io::Result<(u16, Vec<u8>)> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "malformed daemon response");
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(bad)?;
    let head = std::str::from_utf8(&raw[..split]).map_err(|_| bad())?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(bad)?;
    let body = &raw[split + 4..];
    let chunked = head.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.starts_with("transfer-encoding:") && line.contains("chunked")
    });
    let body = if chunked {
        dechunk(body).ok_or_else(bad)?
    } else {
        body.to_vec()
    };
    Ok((status, body))
}

fn dechunk(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = data.windows(2).position(|w| w == b"\r\n")?;
        let size =
            usize::from_str_radix(std::str::from_utf8(&data[..line_end]).ok()?.trim(), 16).ok()?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(data.get(..size)?);
        data = data.get(size + 2..)?;
    }
}

/// The handshake: the daemon answers health with this build's exact protocol.
pub(crate) fn compatible(identity: &Identity, ep: &Endpoint) -> bool {
    matches!(
        send_existing(identity, ep, "GET", "/v1/health", &[]),
        Ok((200, body)) if body == endpoint::health_body().as_bytes()
    )
}

fn healthy(identity: &Identity) -> Option<Endpoint> {
    let ep = endpoint::read_for(identity).ok()?;
    compatible(identity, &ep).then_some(ep)
}

/// The `ghd` executable that runs the daemon: `$GHD_EXE`, this process when
/// it is `ghd` itself, else `ghd` on PATH (the Python binding's case).
fn daemon_exe() -> io::Result<PathBuf> {
    if let Some(exe) = env::get_os_non_empty(EnvKey::GhdExe) {
        return Ok(PathBuf::from(exe));
    }
    let current = std::env::current_exe()?;
    if current.file_stem().is_some_and(|s| s == "ghd") {
        return Ok(current);
    }
    let name = format!("ghd{}", platform::host::exe_suffix());
    env::get_os(EnvKey::Path)
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .map(|dir| dir.join(&name))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "ghd executable not found; set GHD_EXE",
            )
        })
}

/// Launch `ghd daemon` detached and wait, bounded, for it to answer. An
/// exclusive lock makes concurrent cold clients start exactly one daemon:
/// the rest wait on the lock, then find it healthy.
pub(crate) fn start_daemon(identity: &Identity) -> io::Result<Endpoint> {
    let dir = endpoint::directory(identity)?;
    platform::fs::create_private_dir(&dir)?;
    let lock = std::fs::File::create(dir.join(endpoint::versioned("start.lock")))?;
    lock.lock()?;
    if let Some(ep) = healthy(identity) {
        return Ok(ep);
    }
    let log_path = dir.join(endpoint::versioned("daemon.log"));
    let log = std::fs::File::create(&log_path)?;
    let mut command = Command::new(daemon_exe()?);
    identity.configure_child(&mut command);
    command.arg("daemon");
    platform::process::spawn_detached(&mut command, &log)?;
    let deadline = Instant::now() + START_DEADLINE;
    while Instant::now() < deadline {
        if let Some(ep) = healthy(identity) {
            return Ok(ep);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err(io::Error::other(format!(
        "ghd daemon did not come up within {START_DEADLINE:?}; see {}",
        log_path.display()
    )))
}

#[derive(Debug)]
struct NoGitHubAuth;

impl std::fmt::Display for NoGitHubAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no GitHub token: set GH_TOKEN or run `gh auth login`")
    }
}

impl std::error::Error for NoGitHubAuth {}

pub fn github_token() -> io::Result<String> {
    for key in [EnvKey::GhToken, EnvKey::GithubToken] {
        if let Some(token) = env::get_non_empty(key) {
            return Ok(token);
        }
    }
    let output = std::process::Command::new("gh")
        .args(["auth", "token"])
        .output()
        .map_err(|_| io::Error::other(NoGitHubAuth))?;
    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || token.is_empty() {
        return Err(io::Error::other(NoGitHubAuth));
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixtureDir(PathBuf);

    impl Drop for FixtureDir {
        fn drop(&mut self) {
            if self.0.exists() {
                std::fs::remove_dir_all(&self.0).expect("clean client fixture");
            }
        }
    }

    #[test]
    fn dispatched_reply_child() {
        if !env::is_set(EnvKey::GhdReplyTest) {
            return;
        }
        let error = call_host(None, "POST", "/v1/graphql", b"fixture-dispatch-body")
            .expect_err("lost reply");
        assert!(error.to_string().contains("not replayed"), "{error}");
    }

    #[test]
    fn a_lost_reply_does_not_start_a_second_dispatch() {
        let root = std::env::temp_dir().join(format!("ghd-lost-reply-test-{}", std::process::id()));
        assert!(!root.exists(), "fresh fixture directory");
        let _cleanup = FixtureDir(root.clone());
        let identity =
            Identity::from_token("github.com", "fixture-reply-token".into()).expect("identity");
        let directory = identity.directory(&root);
        platform::fs::create_private_dir(&directory).expect("fixture directory");
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = listener.local_addr().expect("port").port();
        platform::fs::write_private(
            &directory.join(endpoint::file_name()),
            format!("{port} session").as_bytes(),
        )
        .expect("endpoint");
        listener.set_nonblocking(true).expect("bounded accept");
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("fixture client did not connect before deadline: {error}"),
                }
            };
            stream
                .set_nonblocking(false)
                .expect("blocking request reader");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("bounded request read");
            let mut received = Vec::new();
            let mut buffer = [0; 512];
            while !received.ends_with(b"fixture-dispatch-body") {
                let length = stream.read(&mut buffer).expect("read request");
                assert_ne!(length, 0);
                received.extend_from_slice(&buffer[..length]);
                assert!(received.len() < 4096);
            }
            assert!(received.starts_with(b"POST /v1/graphql"));
            // The operation was dispatched, but its reply is lost.
        });
        use crate::env::CommandEnvExt;
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "client::tests::dispatched_reply_child",
                "--nocapture",
            ])
            .env_key(EnvKey::GhdReplyTest, "1")
            .env_key(EnvKey::GhdStateDir, &root)
            .env_key(EnvKey::GhHost, "github.com")
            .env_key(EnvKey::GhToken, "fixture-reply-token")
            .env_key(EnvKey::GhdExe, root.join("must-not-be-started"))
            .output()
            .expect("child");
        let server_result = server.join();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        server_result.expect("server");
        assert!(
            !directory.join(endpoint::versioned("daemon.log")).exists(),
            "no fallback daemon was started"
        );
    }

    #[test]
    fn parses_a_content_length_response() {
        let (status, body) = parse_response(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
            .expect("test fixture");
        assert_eq!((status, body.as_slice()), (200, b"ok".as_slice()));
    }

    #[test]
    fn parses_a_chunked_response() {
        let raw = b"HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
        let (status, body) = parse_response(raw).expect("test fixture");
        assert_eq!((status, body.as_slice()), (404, b"abcde".as_slice()));
    }

    /// A one-shot loopback server answering `GET /v1/health` with `body`.
    fn fake_daemon(body: &'static str) -> Endpoint {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(reply.as_bytes());
            }
        });
        Endpoint {
            port,
            token: "t".into(),
        }
    }

    #[test]
    fn a_stale_daemon_without_a_protocol_is_not_compatible() {
        let identity =
            Identity::from_token("github.com", "fixture-protocol-token".into()).expect("identity");
        assert!(!compatible(&identity, &fake_daemon("ok")));
    }

    #[test]
    fn a_daemon_on_another_protocol_is_not_compatible() {
        let identity =
            Identity::from_token("github.com", "fixture-protocol-token".into()).expect("identity");
        assert!(!compatible(&identity, &fake_daemon("ok protocol=1")));
    }

    #[test]
    fn a_daemon_on_this_protocol_is_compatible() {
        let identity =
            Identity::from_token("github.com", "fixture-protocol-token".into()).expect("identity");
        let body: &'static str = Box::leak(endpoint::health_body().into_boxed_str());
        assert!(compatible(&identity, &fake_daemon(body)));
    }

    #[test]
    fn rejects_a_response_without_a_header_terminator() {
        assert!(parse_response(b"HTTP/1.1 200 OK\r\n").is_err());
    }
}
