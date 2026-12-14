use super::*;
use kernal_api::async_engine::{RuntimeBuilder, join};
use kernal_api::http_server::{self, Request, Server};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};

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

#[test]
fn signal_outcomes_and_coalescing() {
    run_test(async {
        let calls = Arc::new(AtomicUsize::new(0));
        let call_counter = Arc::clone(&calls);
        let token_file =
            std::env::temp_dir().join(format!("ghd-watch-test-{}", std::process::id()));
        std::fs::write(&token_file, "mock-reader\n").expect("mock token file");
        let (url, _server) =
            serve(move |request: Request| {
                assert_eq!(request.path(), "/v1/wait");
                assert_eq!(
                    request.header("authorization"),
                    Some(&b"Bearer mock-reader"[..])
                );
                let index = call_counter.fetch_add(1, Ordering::Relaxed);
                async move {
                    // Give both local callers time to subscribe to the same flight.
                    async_engine::sleep(Duration::from_millis(30)).await;
                    let body: &[u8] = match index {
                0 => br#"{"outcome":"matched","state":"merged","failing_checks":[]}"#,
                1 => br#"{"outcome":"timeout","state":"open","failing_checks":[]}"#,
                2 => br#"{"outcome":"timeout","state":"open","failing_checks":[{"name":"ci"}]}"#,
                _ => br#"{"outcome":"matched","state":"closed","failing_checks":[]}"#,
            };
                    error(200, body)
                }
            })
            .await;
        let upstream = Upstream::new("mock".into(), Duration::ZERO).expect("mock upstream");
        let signal =
            Signal::new(format!("{url}/v1/wait"), Some(token_file.clone())).expect("signal");
        let watches = Arc::new(Watches::with_signal(
            signal,
            Fallback::new(Arc::new(upstream)),
        ));
        let (a, b) = join(watches.wait(key(), 30), watches.wait(key(), 31)).await;
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(string(a.get("outcome")), Some("matched"));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        for expected in ["timeout", "failure", "failure"] {
            let doc = watches.wait(key(), 0).await;
            assert_eq!(string(doc.get("outcome")), Some(expected));
        }
        assert_eq!(watches.degraded(), 0);
        std::fs::remove_file(token_file).expect("remove mock token");
    });
}

#[test]
fn unreachable_signal_falls_back_and_short_waits_share_the_rest_cache() {
    run_test(async {
        let reads = Arc::new(AtomicUsize::new(0));
        let read_counter = Arc::clone(&reads);
        let (url, _server) = serve(move |request: Request| {
            if request.path() == "/v1/wait" {
                return std::future::ready(error(503, br#"{"error":"unavailable"}"#));
            }
            assert_eq!(request.path(), "/repos/owner/repo/pulls/7");
            read_counter.fetch_add(1, Ordering::Relaxed);
            std::future::ready(
                error(
                    200,
                    br#"{"state":"closed","merged":true,"head":{"sha":"123"}}"#,
                )
                .with_header("etag", "\"pr-7\"")
                .expect("mock ETag"),
            )
        })
        .await;
        let mut upstream = Upstream::new("mock".into(), Duration::ZERO).expect("mock upstream");
        upstream.api.clone_from(&url);
        let token_file =
            std::env::temp_dir().join(format!("ghd-watch-fallback-{}", std::process::id()));
        std::fs::write(&token_file, "mock-reader\n").expect("mock token");
        let signal =
            Signal::new(format!("{url}/v1/wait"), Some(token_file.clone())).expect("signal");
        let watches = Arc::new(Watches::with_signal(
            signal,
            Fallback::new(Arc::new(upstream)),
        ));
        for _ in 0..2 {
            let doc = watches.wait(key(), 0).await;
            assert_eq!(string(doc.get("outcome")), Some("matched"));
        }
        assert_eq!(watches.degraded(), 2);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        std::fs::remove_file(token_file).expect("remove mock token");
    });
}
