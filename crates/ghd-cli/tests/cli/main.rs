//! Integration test for the `ghd-cli` binary.
//!
//! Runs the actual compiled executable via
//! `CARGO_BIN_EXE_ghd` rather than calling library code
//! in-process, so this proves the *shipped* binary's behavior — the same
//! contract `tests/test_cli.py` checks against the installed wheel. This
//! is `crates/ghd-cli`'s one integration-test link target
//! (`ghd-cli:test:cli` in `ci.toml`'s `[rust.tests].binaries`).
//!
//! `std::env::var` at RUNTIME, not the compile-time `env!`/`option_env!`
//! macros: Cargo only populates `CARGO_BIN_EXE_*` for an actual `cargo
//! test`/`cargo build` run, never for `cargo check` (no binary is
//! linked -- Cargo's own E0463 help text on this crate says exactly
//! this: "Cargo sets build script variables at run time. Use
//! `std::env::var(...)` instead"). The Dylint lane's pre-expansion /
//! type-check passes run `cargo check --workspace --all-targets`
//! (zackees/ci.yml#6 round 2 §5b) specifically so it can lint every
//! test target too; `env!` would make that check-only pass a hard
//! compile error here even though nothing ever tries to spawn the
//! binary. `option_env!` avoids that compile error but trips
//! `clippy::option_env_unwrap` (deny by default) for the same reason
//! clippy bans it: unwrapping a compile-time-resolved `Option` reads as
//! "should have been `env!`". A genuine runtime `std::env::var` lookup
//! satisfies both: no compile-time macro for `cargo check` to fail on,
//! and clippy has no rule against it. The runtime panic still fires
//! exactly like `env!`'s compile error would, for anyone who actually
//! runs this test outside `cargo test`/`cargo nextest run`.

use ghd::env::{self, CommandEnvExt, EnvKey};
use std::process::Command;

// `allow-expect-in-tests` (clippy.toml) only covers `#[test]`-annotated
// functions / `#[cfg(test)]` modules; this helper is called BY tests but
// isn't itself one, so `expect_used` (Cargo.toml workspace lint,
// ci.yml#6 round M2-4 / ghd#13) still fires under
// the clippy gate's `-D warnings`. Both `.expect()`s below document a
// genuine test-only invariant (see the module doc comment above), so a
// scoped allow is correct here rather than restructuring to `?`.
#[allow(clippy::expect_used)]
fn run(args: &[&str]) -> std::process::Output {
    let bin = env::get(EnvKey::CargoBinExeGhd)
        .expect("CARGO_BIN_EXE_ghd not set -- run via `cargo test`, not `cargo check`");
    Command::new(bin)
        .args(args)
        .output()
        .expect("failed to spawn ghd")
}

#[test]
fn prints_a_nonempty_banner_by_default() {
    let output = run(&[]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.trim().is_empty());
}

#[test]
fn version_flag_succeeds_with_nonempty_output() {
    let output = run(&["--version"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.trim().is_empty());
}

#[test]
fn help_lists_the_subcommands() {
    let output = run(&["--help"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    for sub in [
        "gh <args...>",
        "pr view",
        "pr-wait",
        "wait pr",
        "wait run",
        "stats",
        "daemon",
    ] {
        assert!(stdout.contains(sub), "--help is missing {sub:?}: {stdout}");
    }
}

#[test]
fn pr_view_without_a_number_fails_before_any_network_call() {
    let output = run(&["pr", "view", "-R", "o/r", "--json", "state"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing PR number"));
}

#[test]
fn wait_prints_one_json_line_and_returns_the_outcome_exit_code() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    let bin = env::get(EnvKey::CargoBinExeGhd).expect("installed test binary");
    let root = std::env::temp_dir().join(format!("ghd-cli-wait-test-{}", std::process::id()));
    std::fs::create_dir(&root).expect("test state root");
    let identity = ghd::identity::Identity::from_token("github.com", "mock-wait-token".into())
        .expect("mock identity");
    let dir = identity.directory(&root);
    for (status, exit, outcome, terminal) in [
        (200, 0, "matched", None),
        (408, 4, "timeout", None),
        (409, 10, "failure", None),
        (200, 0, "merged", Some(true)),
        (200, 0, "checks_passed", Some(true)),
        (202, 3, "queued", Some(false)),
        (409, 10, "check_failed", Some(true)),
        (409, 10, "dequeued", Some(true)),
        (409, 10, "closed", Some(true)),
        (408, 4, "timeout", Some(false)),
        (403, 11, "target_unavailable", Some(true)),
        (404, 11, "target_unavailable", Some(true)),
        (412, 12, "no_auth", Some(true)),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("mock daemon listener");
        let port = listener.local_addr().expect("listener address").port();
        ghd::endpoint::write_in_dir(
            &dir,
            &ghd::endpoint::Endpoint {
                port,
                token: "mock-ipc".into(),
            },
        )
        .expect("mock endpoint");
        let (args, json) = if let Some(terminal) = terminal {
            (
                vec!["pr-wait", "owner/repo#7"],
                format!(r#"{{"outcome":"{outcome}","terminal":{terminal}}}"#),
            )
        } else {
            (
                vec![
                    "wait",
                    "pr",
                    "owner/repo#7",
                    "--until",
                    "merged",
                    "--timeout",
                    "0",
                ],
                format!(r#"{{"outcome":"{outcome}"}}"#),
            )
        };
        let body = json.clone();
        let daemon = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("CLI connection");
            let mut request = BufReader::new(&mut stream);
            let mut line = String::new();
            request.read_line(&mut line).expect("request line");
            assert!(line.starts_with("POST /v1/wait "));
            let mut length = 0;
            loop {
                line.clear();
                let read = request.read_line(&mut line).expect("request header");
                assert_ne!(read, 0, "truncated request headers");
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse().expect("content length");
                }
            }
            request
                .read_exact(&mut vec![0; length])
                .expect("request body");
            write!(
                stream,
                "HTTP/1.1 {status} Mock\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .expect("mock response");
        });
        let output = Command::new(&bin)
            .env_key(EnvKey::GhdStateDir, &root)
            .env_key(EnvKey::GhHost, "github.com")
            .env_key(EnvKey::GhToken, "mock-wait-token")
            .args(args)
            .output()
            .expect("run wait");
        assert_eq!(output.status.code(), Some(exit));
        assert_eq!(output.stdout, format!("{json}\n").as_bytes());
        daemon.join().expect("served the wait");
    }
    std::fs::remove_dir_all(root).expect("remove mock state");
}

#[test]
fn a_cold_wait_without_github_credentials_exits_with_a_json_reason() {
    let bin = env::get(EnvKey::CargoBinExeGhd).expect("test binary");
    let root = std::env::temp_dir().join(format!("ghd-cli-no-auth-{}", std::process::id()));
    std::fs::create_dir(&root).expect("isolated state");
    let output = Command::new(bin)
        .env_key(EnvKey::GhdStateDir, &root)
        .env_key(EnvKey::Path, &root)
        .env_remove_key(EnvKey::GhdGhPath)
        .env_remove_key(EnvKey::GhdRealGh)
        .env_remove_key(EnvKey::GhdManagedGhDir)
        .env_remove_key(EnvKey::GhHost)
        .env_remove_key(EnvKey::GhToken)
        .env_remove_key(EnvKey::GithubToken)
        .args(["pr-wait", "owner/repo#7", "--timeout", "30"])
        .output()
        .expect("run wait");
    assert_eq!(output.status.code(), Some(12));
    assert_eq!(
        output.stdout,
        b"{\"outcome\":\"no_auth\",\"reason\":\"github_auth_required\",\"terminal\":true}\n"
    );
    std::fs::remove_dir_all(root).expect("remove isolated state");
}

#[cfg(test)]
mod passthrough_tests {
    use super::*;

    struct FixtureState(std::path::PathBuf);

    impl Drop for FixtureState {
        fn drop(&mut self) {
            if self.0.exists() {
                std::fs::remove_dir_all(&self.0).expect("clean fixture state");
            }
        }
    }

    #[test]
    fn passthrough_fixture() {
        if !env::is_set(EnvKey::GhdFixture) {
            return;
        }
        use std::io::Read;
        println!("FIXTURE_STARTED");
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input).expect("stdin");
        println!("FIXTURE_STDIN={input}");
        println!(
            "FIXTURE_ARGS={:?}",
            std::env::args().skip(1).collect::<Vec<_>>()
        );
        eprintln!("fixture-stderr");
        std::process::exit(7);
    }

    #[test]
    fn unbrokered_commands_do_not_resolve_credentials() {
        let root =
            std::env::temp_dir().join(format!("ghd-local-command-test-{}", std::process::id()));
        assert!(!root.exists());
        let _cleanup = FixtureState(root.clone());
        let bin = env::get(EnvKey::CargoBinExeGhd).expect("binary");
        let fixture = std::env::current_exe().expect("fixture executable");
        for args in [["auth", "status"], ["config", "list"]] {
            let output = Command::new(&bin)
                .arg("gh")
                .args(args)
                .env_key(EnvKey::GhdGhPath, &fixture)
                .env_key(EnvKey::GhdStateDir, &root)
                .env_remove_key(EnvKey::GhToken)
                .env_remove_key(EnvKey::GithubToken)
                .env_remove_key(EnvKey::GhEnterpriseToken)
                .env_remove_key(EnvKey::GithubEnterpriseToken)
                .output()
                .expect("local passthrough");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            // The real-gh fixture is this executable's test harness. Its
            // output proves execution reached it without daemon discovery.
            assert!(String::from_utf8_lossy(&output.stdout).contains("test result: ok"));
            assert!(
                !root.exists(),
                "local commands cannot create a daemon or write journal"
            );
        }
    }

    #[test]
    fn a_graphql_read_leaves_the_epoch_alone_and_a_mutation_advances_it() {
        let root = std::env::temp_dir().join(format!("ghd-graphql-epoch-{}", std::process::id()));
        assert!(!root.exists(), "test owns a fresh directory");
        let _cleanup = FixtureState(root.clone());
        let bin = env::get(EnvKey::CargoBinExeGhd).expect("binary");
        let fixture = std::env::current_exe().expect("fixture executable");
        let journal = ghd::coherence::Journal::at(root.join("coherence-v1"));
        for (query, epoch) in [
            ("query=query { viewer { login } }", 0),
            ("query=mutation { x }", 2),
            ("query={ viewer { login } }", 2),
            ("query=query {", 4),
        ] {
            // `--jq` keeps this off the daemon. The fixture rejects these
            // arguments, which is an ordinary nonzero gh exit.
            Command::new(&bin)
                .args(["api", "graphql", "-f", query, "--jq", ".data"])
                .env_key(EnvKey::GhdGhPath, &fixture)
                .env_key(EnvKey::GhdStateDir, &root)
                .output()
                .expect("run ghd");
            assert_eq!(journal.epoch().expect("no writer left"), epoch, "{query}");
        }
    }

    #[test]
    fn killing_the_wrapper_fences_reads_only_until_its_gh_exits() {
        use std::io::{BufRead, BufReader};
        use std::time::{Duration, Instant};
        let root = std::env::temp_dir().join(format!("ghd-killed-writer-{}", std::process::id()));
        assert!(!root.exists(), "test owns a fresh directory");
        let _cleanup = FixtureState(root.clone());
        let bin = env::get(EnvKey::CargoBinExeGhd).expect("binary");
        let fixture = std::env::current_exe().expect("fixture executable");
        let mut wrapper = Command::new(bin)
            .args([
                "gh",
                "--exact",
                "passthrough_tests::passthrough_fixture",
                "--nocapture",
            ])
            .env_key(EnvKey::GhdGhPath, fixture)
            .env_key(EnvKey::GhdFixture, "1")
            .env_key(EnvKey::GhdStateDir, &root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn ghd");
        let stdin = wrapper.stdin.take().expect("stdin pipe");
        let stdout = wrapper.stdout.take().expect("stdout pipe");
        let started = BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            .any(|line| line.contains("FIXTURE_STARTED"));
        assert!(started, "gh runs");
        let journal = ghd::coherence::Journal::at(root.join("coherence-v1"));
        let deadline = Instant::now() + Duration::from_secs(20);
        // begin() is epoch 1; wait until the wrapper has also named its child.
        while journal.named_commands().expect("journal") == 0 {
            assert!(Instant::now() < deadline, "wrapper names its child");
            std::thread::sleep(Duration::from_millis(10));
        }
        wrapper.kill().expect("SIGKILL the wrapper");
        wrapper.wait().expect("reap the wrapper");
        assert!(journal.epoch().is_err(), "gh is still writing");
        drop(stdin); // The orphaned gh reads EOF and exits 7.
        let epoch = loop {
            match journal.epoch() {
                Ok(epoch) => break epoch,
                Err(error) => assert!(Instant::now() < deadline, "{error}"),
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(epoch, 2, "the killed write still invalidates old data");
    }

    #[test]
    fn passthrough_preserves_stdin_literal_args_stderr_and_exit_code() {
        use std::io::Write;
        let root =
            std::env::temp_dir().join(format!("ghd-passthrough-test-{}", std::process::id()));
        assert!(!root.exists(), "test owns a fresh directory");
        let _cleanup = FixtureState(root.clone());
        let bin = env::get(EnvKey::CargoBinExeGhd).expect("binary");
        let fixture = std::env::current_exe().expect("fixture executable");
        let mut child = Command::new(bin)
            .args([
                "gh",
                "--exact",
                "passthrough_tests::passthrough_fixture",
                "--nocapture",
                "--",
                "--jq",
                ".title",
                "--template",
                "{{ .title }}",
                "@-",
            ])
            .env_key(EnvKey::GhdGhPath, fixture)
            .env_key(EnvKey::GhdFixture, "1")
            .env_key(EnvKey::GhdStateDir, &root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn ghd");
        child
            .stdin
            .take()
            .expect("stdin pipe")
            .write_all(b"piped-body")
            .expect("write stdin");
        let output = child.wait_with_output().expect("output");
        assert_eq!(output.status.code(), Some(7));
        // A nonzero writer may have partially succeeded. Once it has exited,
        // reads work again but nothing cached before or during it is current.
        let journal = ghd::coherence::Journal::at(root.join("coherence-v1"));
        assert_eq!(journal.epoch().expect("the writer has exited"), 2);
        assert!(journal.confirm(0).is_err() && journal.confirm(1).is_err());
        let stdout = String::from_utf8(output.stdout).expect("UTF8");
        assert!(stdout.contains("FIXTURE_STDIN=piped-body"));
        assert!(stdout.contains("--jq") && stdout.contains(".title"));
        assert!(stdout.contains("{{ .title }}") && stdout.contains("@-"));
        assert_eq!(
            String::from_utf8(output.stderr).expect("stderr"),
            "fixture-stderr\n"
        );
    }
}
