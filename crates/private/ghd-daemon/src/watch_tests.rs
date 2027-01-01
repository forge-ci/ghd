use super::*;
use kernal_api::async_engine::{RuntimeBuilder, join};
use kernal_api::http_server::{self, Request, Server};
use kernal_api::json;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};

#[expect(
    deprecated,
    reason = "tests drive their own deadlines and server shutdown"
)]
fn run_test(test: impl std::future::Future<Output = ()>) {
    RuntimeBuilder::current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .run(test);
}

async fn serve<F>(
    handler: impl Fn(Request) -> F + Send + Sync + 'static,
) -> (String, async_engine::Task<io::Result<()>>)
where
    F: std::future::Future<Output = Response> + Send + 'static,
{
    let server = Server::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        http_server::Limits::default(),
    )
    .await
    .expect("mock server");
    let url = format!("http://{}", server.local_addr().expect("mock address"));
    let handler = Arc::new(handler);
    let task = async_engine::launch(async move {
        server
            .serve(move |request| {
                let handler = Arc::clone(&handler);
                async move { handler(request).await }
            })
            .await
    });
    (url, task)
}

fn key() -> Key {
    Key {
        repo: "owner/repo".into(),
        kind: "pr".into(),
        id: 7,
        until: "merged".into(),
    }
}

const OPEN: &[u8] = br#"{"state":"open","merged":false}"#;
const MERGED: &[u8] = br#"{"state":"closed","merged":true,"head":{"sha":"123"}}"#;

fn watches(api: String, token_file: Option<PathBuf>) -> Watches {
    static NEXT_WATCH: AtomicUsize = AtomicUsize::new(0);
    let seq = NEXT_WATCH.fetch_add(1, Ordering::Relaxed);
    let identity =
        ghd_core::identity::Identity::from_token("github.com", "mock".into()).expect("identity");
    let dir = std::env::temp_dir().join(format!("ghd-watch-gov-{}-{seq}", std::process::id()));
    let control = crate::governance::Control::at(dir, identity.key().into(), 0);
    let mut upstream = Upstream::new(&identity, Duration::ZERO, control).expect("mock upstream");
    upstream.api = api;
    Watches::with_signal(
        Signal::new(token_file).expect("signal client"),
        Fallback::new(Arc::new(upstream)),
    )
}

fn token_file(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("ghd-watch-{label}-{}", std::process::id()));
    std::fs::write(&path, "mock-reader\n").expect("mock reader");
    path
}

/// The verdict of the first snapshot that reads GitHub completely.
///
/// On a loaded host the governor can refuse a read after its bounded one-second
/// wait for the ledger lock. That attempt leaves `state` unknown, and only it is
/// retried: a complete snapshot with the wrong outcome still fails at once.
async fn first_complete_snapshot(watches: &Arc<Watches>, target: &Key) -> Arc<Snapshot> {
    let give_up = Instant::now() + Duration::from_secs(120);
    loop {
        let doc = watches.wait(target.clone(), 0, None).await;
        if string(doc.get("state")) != Some("unknown") {
            return doc;
        }
        assert!(Instant::now() < give_up, "no complete snapshot: {doc:?}");
        // A refused read is cached for this long.
        async_engine::sleep(FRESH_FOR).await;
    }
}

#[test]
fn rest_only_coalesces_identical_waits_and_returns_a_decisive_snapshot() {
    run_test(async {
        let reads = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&reads);
        let (url, _server) = serve(move |request: Request| {
            assert_eq!(request.path(), "/repos/owner/repo/pulls/7");
            assert_eq!(request.header("authorization"), Some(&b"Bearer mock"[..]));
            count.fetch_add(1, Ordering::Relaxed);
            async {
                async_engine::sleep(Duration::from_millis(30)).await;
                error(200, MERGED)
            }
        })
        .await;
        let watches = Arc::new(watches(url, None));
        let mut target = key();
        target.until.clear();
        let (a, b) = join(
            watches.wait(target.clone(), 10, None),
            watches.wait(target, 1, None),
        )
        .await;
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(string(a.get("outcome")), Some("merged"));
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        assert_eq!(watches.degraded(), 0);
    });
}

#[test]
fn github_access_errors_return_immediately_before_signal() {
    run_test(async {
        for (status, outcome, reason) in [
            (401, "no_auth", "github_auth_required"),
            (403, "target_unavailable", "github_forbidden"),
            (404, "target_unavailable", "github_not_found"),
        ] {
            let (url, _server) = serve(move |req| {
                assert_eq!(req.path(), "/repos/owner/repo/pulls/7");
                std::future::ready(error(status, b"{}"))
            })
            .await;
            let watches = Arc::new(watches(url.clone(), None));
            let start = Instant::now();
            let doc = watches.wait(key(), 30, Some(url)).await;
            assert_eq!(string(doc.get("outcome")), Some(outcome));
            assert_eq!(string(doc.get("reason")), Some(reason));
            assert!(start.elapsed() < Duration::from_secs(5));
            assert_eq!(watches.degraded(), 0);
        }
    });
}

#[test]
fn rest_reuses_the_etag_after_304_and_observes_a_changed_pr() {
    run_test(async {
        let reads = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&reads);
        let (url, _server) = serve(move |request| {
            let n = count.fetch_add(1, Ordering::Relaxed);
            let response = if n == 0 {
                assert!(request.header("if-none-match").is_none());
                error(200, OPEN)
                    .with_header("etag", "\"pr-7\"")
                    .expect("etag")
            } else {
                assert_eq!(request.header("if-none-match"), Some(&b"\"pr-7\""[..]));
                if n == 1 {
                    error(304, b"")
                } else {
                    error(200, MERGED)
                }
            };
            std::future::ready(response)
        })
        .await;
        let mut watches = watches(url, None);
        watches.poll_start = Duration::from_millis(2100);
        let watches = Arc::new(watches);
        let doc = watches.wait(key(), 10, None).await;
        assert_eq!(string(doc.get("outcome")), Some("matched"));
        assert_eq!(reads.load(Ordering::Relaxed), 3);
        assert_eq!(watches.fallback.revalidations(), 1);
    });
}

#[test]
fn signal_returns_an_event_after_the_github_snapshot() {
    run_test(async {
        let initial = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&initial);
        let signal_requests = Arc::new(AtomicUsize::new(0));
        let signal_count = Arc::clone(&signal_requests);
        let (url, _server) = serve(move |req| {
            std::future::ready(match req.path() {
                "/repos/owner/repo/pulls/7" => {
                    count.fetch_add(1, Ordering::Relaxed);
                    error(200, OPEN)
                }
                "/v1/wait/healthz" => {
                    assert_eq!(count.load(Ordering::Relaxed), 1);
                    error(200, b"{}")
                }
                "/v1/wait" => {
                    assert_eq!(
                        req.header("authorization"),
                        Some(&b"Bearer mock-reader"[..])
                    );
                    if signal_count.fetch_add(1, Ordering::Relaxed) == 0 {
                        error(200, br#"{"state":"open","outcome":"timeout"}"#)
                    } else {
                        error(200, br#"{"state":"merged","outcome":"matched"}"#)
                    }
                }
                _ => error(404, b"{}"),
            })
        })
        .await;
        let path = token_file("event");
        let watches = Arc::new(watches(url.clone(), Some(path.clone())));
        let doc = watches.wait(key(), 15, Some(url)).await;
        assert_eq!(string(doc.get("outcome")), Some("matched"));
        assert_eq!(watches.degraded(), 0);
        assert_eq!(signal_requests.load(Ordering::Relaxed), 2);
        std::fs::remove_file(path).expect("remove fake credential");
    });
}

#[test]
fn unreachable_silent_and_unknown_signal_fall_back() {
    run_test(async {
        for (label, limit) in [
            ("unreachable", 5),
            ("readiness", 5),
            ("silent", 9),
            ("unknown", 5),
        ] {
            let reads = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&reads);
            let (url, _server) = serve(move |req| {
                let count = Arc::clone(&count);
                async move {
                    match req.path() {
                        "/v1/wait/healthz" if label == "readiness" => {
                            async_engine::sleep(Duration::from_secs(12)).await;
                            error(200, b"{}")
                        }
                        "/v1/wait/healthz" => error(200, b"{}"),
                        "/v1/wait" if label == "silent" => {
                            async_engine::sleep(Duration::from_secs(12)).await;
                            error(200, b"{}")
                        }
                        "/v1/wait" => error(200, br#"{"state":"unknown","outcome":"timeout"}"#),
                        _ => error(
                            200,
                            if count.fetch_add(1, Ordering::Relaxed) == 0 {
                                OPEN
                            } else {
                                MERGED
                            },
                        ),
                    }
                }
            })
            .await;
            let dead_address = std::net::TcpListener::bind("127.0.0.1:0").expect("dead address");
            let dead_url = format!("http://{}", dead_address.local_addr().expect("address"));
            drop(dead_address);
            let origin = if label == "unreachable" {
                dead_url
            } else {
                url.clone()
            };
            let path = token_file(label);
            let watches = Arc::new(watches(url, Some(path.clone())));
            let started = Instant::now();
            let doc = watches.wait(key(), 25, Some(origin)).await;
            assert_eq!(string(doc.get("outcome")), Some("matched"), "{label}");
            assert_eq!(watches.degraded(), 1);
            assert_eq!(reads.load(Ordering::Relaxed), 2);
            assert!(started.elapsed() < Duration::from_secs(limit), "{label}");
            std::fs::remove_file(path).expect("remove fake credential");
        }
    });
}

#[test]
fn the_deadline_includes_a_slow_initial_snapshot_and_shared_waits() {
    run_test(async {
        let (url, _server) = serve(|_| async {
            async_engine::sleep(Duration::from_secs(6)).await;
            error(200, MERGED)
        })
        .await;
        let watches = Arc::new(watches(url, None));
        let started = Instant::now();
        let (a, b) = join(watches.wait(key(), 2, None), watches.wait(key(), 1, None)).await;
        assert_eq!(string(a.get("outcome")), Some("timeout"));
        assert_eq!(string(b.get("outcome")), Some("timeout"));
        assert!(started.elapsed() < Duration::from_secs(3));
    });
}

#[test]
fn rest_reports_decisive_check_and_queue_outcomes() {
    run_test(async {
        for (timeline, conclusion, expected) in [
            ("[]", "success", "checks_passed"),
            ("[]", "failure", "check_failed"),
            (r#"[{"event":"added_to_merge_queue"}]"#, "success", "queued"),
            (
                r#"[{"event":"removed_from_merge_queue"}]"#,
                "success",
                "dequeued",
            ),
        ] {
            let (url, _server) = serve(move |req| {
                let response = if req.path().ends_with("/timeline") {
                    error(200, timeline.as_bytes())
                } else if req.path().ends_with("/check-runs") {
                    let data = format!(r#"{{"check_runs":[{{"status":"completed","conclusion":"{conclusion}"}}]}}"#);
                    error(200, data.as_bytes())
                } else if req.path().ends_with("/status") {
                    error(200, br#"{"statuses":[]}"#)
                } else if req.path().ends_with("/actions/runs") {
                    error(200, NO_RUNS)
                } else {
                    error(200, br#"{"state":"open","mergeable_state":"clean","head":{"sha":"1234567890123456789012345678901234567890"}}"#)
                };
                std::future::ready(response)
            }).await;
            let watches = Arc::new(watches(url, None));
            let mut target = key();
            target.until.clear();
            let doc = first_complete_snapshot(&watches, &target).await;
            assert_eq!(string(doc.get("outcome")), Some(expected));
        }
    });
}

#[test]
fn a_missing_required_check_cannot_make_the_rest_snapshot_green() {
    run_test(async {
        for (required, expected) in [("missing", "timeout"), ("visible", "checks_passed")] {
            let (url, _server) = serve(move |req| {
                let response = match req.path() {
                    "/repos/owner/repo/pulls/7" => error(200, br#"{"state":"open","mergeable_state":"blocked","base":{"ref":"main"},"head":{"sha":"1234567890123456789012345678901234567890"}}"#),
                    "/repos/owner/repo/issues/7/timeline" => error(200, b"[]"),
                    "/repos/owner/repo/branches/main" => error(200, b"{}"),
                    "/repos/owner/repo/rules/branches/main" => {
                        let rules = format!(r#"[{{"type":"required_status_checks","parameters":{{"required_status_checks":[{{"context":"{required}","integration_id":7}}]}}}}]"#);
                        error(200, rules.as_bytes())
                    }
                    path if path.ends_with("/check-runs") => error(200, br#"{"check_runs":[{"name":"visible","status":"completed","conclusion":"success","app":{"id":7}}]}"#),
                    path if path.ends_with("/status") => error(200, br#"{"statuses":[]}"#),
                    path if path.ends_with("/actions/runs") => error(200, NO_RUNS),
                    _ => error(404, b"{}"),
                };
                std::future::ready(response)
            }).await;
            let watches = Arc::new(watches(url, None));
            let mut target = key();
            target.until.clear();
            let doc = first_complete_snapshot(&watches, &target).await;
            assert_eq!(string(doc.get("outcome")), Some(expected));
        }
    });
}

#[test]
fn old_signal_and_decisive_signal_keep_the_existing_json_contract() {
    run_test(async {
        let (url, _server) = serve(|request: Request| {
            let reply = if request.path() == "/v1/wait/healthz" {
                error(200, b"{}")
            } else if request.target().contains("pr=7") {
                assert!(!request.target().contains("until="));
                error(200, br#"{"outcome":"queued","terminal":false,"queue_position":2}"#)
            } else if request.target().contains("until=checks_done") {
                error(200, br#"{"outcome":"timeout","state":"open","checks_state":"pending","failing_checks":[{"name":"lint"}]}"#)
            } else {
                error(400, br#"{"error":"invalid_wait"}"#)
            };
            std::future::ready(reply)
        }).await;
        let path = token_file("compatibility");
        let signal = Signal::new(Some(path.clone())).expect("signal");
        let mut target = key();
        target.until.clear();
        let deadline = Instant::now() + Duration::from_secs(10);
        let queued = signal
            .wait(&target, &url, deadline)
            .await
            .expect("queue result");
        assert_eq!(queued.get("terminal"), Some(&Value::Bool(false)));
        assert_eq!(queued.get("queue_position"), Some(&Value::Signed(2)));
        target.id = 8;
        let failed = signal
            .wait(&target, &url, deadline)
            .await
            .expect("legacy result");
        assert_eq!(string(failed.get("outcome")), Some("check_failed"));
        assert!(!failed.contains_key("until"));
        let raw = json::encode(&Value::Object(failed), Layout::Compact).expect("encode");
        assert!(
            String::from_utf8_lossy(&raw).contains("https://github.com/owner/repo/pull/8/checks")
        );
        std::fs::remove_file(path).expect("remove fake credential");
    });
}

#[test]
fn rest_reports_the_same_queue_admission_only_once() {
    run_test(async {
        let (url, _server) = serve(|request| {
            let response = if request.path().ends_with("/timeline") {
                error(200, br#"[{"id":42,"event":"added_to_merge_queue"}]"#)
            } else {
                error(200, OPEN)
            };
            std::future::ready(response)
        })
        .await;
        let watches = Arc::new(watches(url, None));
        let mut target = key();
        target.until.clear();
        let first = first_complete_snapshot(&watches, &target).await;
        let second = first_complete_snapshot(&watches, &target).await;
        assert_eq!(string(first.get("outcome")), Some("queued"));
        assert_eq!(string(second.get("outcome")), Some("timeout"));
    });
}

const READY: &[u8] = br#"{"state":"open","mergeable_state":"clean","head":{"sha":"1234567890123456789012345678901234567890"}}"#;
const NO_RUNS: &[u8] = br#"{"total_count":0,"workflow_runs":[]}"#;
const RUN_ACTIVE: &[u8] = br#"{"workflow_runs":[{"status":"completed"},{"status":"in_progress"}]}"#;
const RUNS_DONE: &[u8] = br#"{"workflow_runs":[{"status":"completed"},{"status":"completed"}]}"#;
const ONE_PASSED: &[u8] =
    br#"{"check_runs":[{"name":"first","status":"completed","conclusion":"success"}]}"#;

/// A PR whose workflow runs and check runs are scripted by the test.
fn ready_pr(path: &str, runs: &[u8], checks: &[u8]) -> Response {
    if path.ends_with("/actions/runs") {
        error(200, runs)
    } else if path.ends_with("/check-runs") {
        error(200, checks)
    } else if path.ends_with("/status") {
        error(200, br#"{"statuses":[]}"#)
    } else if path.ends_with("/timeline") {
        error(200, b"[]")
    } else {
        error(200, READY)
    }
}

#[test]
fn checks_are_done_only_after_every_registered_run_finished() {
    const QUEUED: &[u8] = br#"{"workflow_runs":[{"status":"queued"}]}"#;
    const NO_CHECKS: &[u8] = br#"{"total_count":0,"check_runs":[]}"#;
    const ONE_FAILED: &[u8] =
        br#"{"check_runs":[{"name":"first","status":"completed","conclusion":"failure"}]}"#;
    run_test(async {
        for (label, runs, checks, done, decisive) in [
            (
                "nothing registered",
                NO_RUNS,
                NO_CHECKS,
                "timeout",
                "timeout",
            ),
            ("run without jobs", QUEUED, NO_CHECKS, "timeout", "timeout"),
            ("run queued", QUEUED, ONE_PASSED, "timeout", "timeout"),
            ("run active", RUN_ACTIVE, ONE_PASSED, "timeout", "timeout"),
            (
                "all finished",
                RUNS_DONE,
                ONE_PASSED,
                "matched",
                "checks_passed",
            ),
            (
                "no Actions runs",
                NO_RUNS,
                ONE_PASSED,
                "matched",
                "checks_passed",
            ),
            (
                "failed early",
                RUN_ACTIVE,
                ONE_FAILED,
                "failure",
                "check_failed",
            ),
        ] {
            let (url, _server) =
                serve(move |req| std::future::ready(ready_pr(req.path(), runs, checks))).await;
            let watches = Arc::new(watches(url, None));
            for (until, expected) in [("checks_done", done), ("", decisive)] {
                let mut target = key();
                target.until = until.into();
                let doc = first_complete_snapshot(&watches, &target).await;
                assert_eq!(string(doc.get("state")), Some("open"), "{label}");
                assert_eq!(
                    string(doc.get("outcome")),
                    Some(expected),
                    "{label} {until}"
                );
            }
        }
    });
}

#[test]
fn a_run_that_finishes_during_the_snapshot_cannot_hide_its_later_jobs() {
    run_test(async {
        let check_reads = Arc::new(AtomicUsize::new(0));
        let (url, _server) = serve(move |req| {
            // The run finishes as soon as the first check list was sent.
            let finished = check_reads.load(Ordering::Relaxed) > 0;
            if req.path().ends_with("/check-runs") {
                check_reads.fetch_add(1, Ordering::Relaxed);
            }
            let runs = if finished { RUNS_DONE } else { RUN_ACTIVE };
            std::future::ready(ready_pr(req.path(), runs, ONE_PASSED))
        })
        .await;
        let watches = Arc::new(watches(url, None));
        // One attempt only: on a second one the run really has finished.
        let mut target = key();
        target.until = "checks_done".into();
        let doc = watches.wait(target, 0, None).await;
        assert_eq!(string(doc.get("outcome")), Some("timeout"));
    });
}

#[test]
fn finished_runs_are_never_paired_with_an_older_cached_check_list() {
    const LATER_FAILED: &[u8] = br#"{"check_runs":[{"name":"first","status":"completed","conclusion":"success"},{"name":"second","status":"completed","conclusion":"failure"}]}"#;
    run_test(async {
        let check_reads = Arc::new(AtomicUsize::new(0));
        let (url, _server) = serve(move |req| {
            let listing = req.path().ends_with("/check-runs");
            let seen = if listing {
                check_reads.fetch_add(1, Ordering::Relaxed)
            } else {
                check_reads.load(Ordering::Relaxed)
            };
            let (runs, checks) = if seen == 0 {
                (RUN_ACTIVE, ONE_PASSED)
            } else {
                (RUNS_DONE, LATER_FAILED)
            };
            let response = ready_pr(req.path(), runs, checks);
            async move {
                if listing {
                    // Leaves the check list cached after the run list expired.
                    async_engine::sleep(Duration::from_secs(1)).await;
                }
                response
            }
        })
        .await;
        let watches = Arc::new(watches(url, None));
        let mut target = key();
        target.until = "checks_done".into();
        let first = watches.wait(target.clone(), 0, None).await;
        assert_eq!(string(first.get("outcome")), Some("timeout"));
        async_engine::sleep(Duration::from_millis(1100)).await;
        let second = first_complete_snapshot(&watches, &target).await;
        assert_eq!(string(second.get("outcome")), Some("failure"));
    });
}

fn with_headers(status: u16, body: &[u8], headers: &[(&str, &str)]) -> Response {
    headers
        .iter()
        .fold(error(status, body), |response, (name, value)| {
            response.with_header(name, value).expect("fixture header")
        })
}

/// The seconds a wait tells its caller to hold off, if it paused for `reason`.
fn paused_for(doc: &Snapshot, reason: &str) -> u64 {
    assert_eq!(string(doc.get("outcome")), Some("timeout"), "{doc:?}");
    assert_eq!(string(doc.get("reason")), Some(reason), "{doc:?}");
    let Some(Value::Unsigned(seconds)) = doc.get("retry_after_seconds") else {
        panic!("no retry_after_seconds: {doc:?}");
    };
    *seconds
}

#[test]
fn a_wait_held_back_by_the_budget_says_so() {
    run_test(async {
        let (url, _server) = serve(|request: Request| {
            assert_eq!(request.path(), "/repos/owner/repo/pulls/7");
            std::future::ready(with_headers(
                200,
                br#"{"state":"open","merged":false,"head":{"sha":"0123456789abcdef0123456789abcdef01234567"}}"#,
                &[
                    ("x-ratelimit-resource", "core"),
                    ("x-ratelimit-remaining", "200"),
                    ("x-ratelimit-reset", "4102444800"),
                ],
            ))
        })
        .await;
        let watches = Arc::new(watches(url, None));
        let mut target = key();
        target.until = "checks_done".into();
        let doc = watches.wait(target, 0, None).await;
        assert!(paused_for(&doc, "github_budget_low") > 3600);
    });
}

#[test]
fn a_throttled_wait_is_paused_rather_than_forbidden() {
    run_test(async {
        for status in [403, 429] {
            let (url, _server) = serve(move |_| {
                std::future::ready(with_headers(status, b"{}", &[("retry-after", "120")]))
            })
            .await;
            let watches = Arc::new(watches(url, None));
            let doc = watches.wait(key(), 0, None).await;
            let first = paused_for(&doc, "github_cooldown");
            assert!((60..=121).contains(&first), "HTTP {status}: {first}");
            // A later poll is refused before it reaches GitHub and still says why.
            let doc = watches.wait(key(), 1, None).await;
            paused_for(&doc, "github_cooldown");
        }
    });
}
