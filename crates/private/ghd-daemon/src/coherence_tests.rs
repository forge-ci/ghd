//! #8: controlled loopback schedules for writes overlapping cached/in-flight reads.

use super::*;
use ghd_core::{coherence::Journal, identity::Identity};
use kernal_api::async_engine::{self, Notify};
use kernal_api::http::{self, Method};
use std::path::PathBuf;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Harness {
    state: Arc<State>,
    port: u16,
    key: String,
    directory: PathBuf,
    started: Arc<Notify>,
    release: Arc<Notify>,
    tasks: Vec<async_engine::Task<io::Result<()>>>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.tasks.clear();
        if self.directory.exists() {
            std::fs::remove_dir_all(&self.directory).expect("clean coherence fixture");
        }
    }
}

async fn mock_upstream(
    started: Arc<Notify>,
    release: Arc<Notify>,
) -> (u16, async_engine::Task<io::Result<()>>) {
    let upstream = Server::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        http_server::Limits::default(),
    )
    .await
    .expect("upstream");
    let upstream_port = upstream.local_addr().expect("port").port();
    let version = Arc::new(AtomicU64::new(0));
    let reads = Arc::new(AtomicU64::new(0));
    let handler_started = Arc::clone(&started);
    let handler_release = Arc::clone(&release);
    let upstream_task = async_engine::launch(upstream.serve(move |request| {
        let version = Arc::clone(&version);
        let reads = Arc::clone(&reads);
        let started = Arc::clone(&handler_started);
        let release = Arc::clone(&handler_release);
        async move {
            if String::from_utf8_lossy(request.body()).contains("rate_limited_fixture") {
                return Response::new(200, br#"{"data":null,"errors":[{"type":"RATE_LIMITED","message":"API rate limit exceeded"}]}"#.to_vec())
                    .and_then(|response| response.with_header("x-ratelimit-resource", "graphql"))
                    .and_then(|response| response.with_header("x-ratelimit-remaining", "0"))
                    .and_then(|response| response.with_header("x-ratelimit-reset", "4102444800"))
                    .expect("rate response");
            }
            let mutation = String::from_utf8_lossy(request.body()).contains("mutation");
            let before = version.load(Ordering::Relaxed);
            if mutation {
                version.fetch_add(1, Ordering::Relaxed);
            } else if reads.fetch_add(1, Ordering::Relaxed) == 0 {
                started.notify_one();
                release.notified().await;
            }
            text(200, &format!("{{\"data\":{{\"version\":{before}}}}}"))
        }
    }));
    (upstream_port, upstream_task)
}

impl Harness {
    async fn start(disabled: bool) -> Self {
        Self::configured(disabled, false).await
    }

    async fn configured(disabled: bool, disk: bool) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "ghd-coherence-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        assert!(!directory.exists(), "fixture owns a new directory");
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (upstream_port, upstream_task) =
            mock_upstream(Arc::clone(&started), Arc::clone(&release)).await;
        let identity =
            Identity::from_token("github.com", "fixture-coherence".into()).expect("identity");
        let mut state = new_state(&identity, "session".into()).expect("state");
        state.journal = Journal::at(directory.clone());
        state.control =
            crate::governance::Control::at(directory.join("governor"), identity.key().into(), 0);
        if disk {
            state.disk = Some(Arc::new(ghd_core::durable::Store::new(
                directory.join("cache"),
                identity.key().into(),
                4096,
                64 * 1024 * 1024,
                state.journal.clone(),
            )));
        }
        state.fresh_for = Duration::MAX;
        state.write_settle = Duration::from_secs(3);
        reconfigure_upstream_for_test(&mut state, &identity, |upstream| {
            if disabled {
                upstream.disable_network_for_test();
            } else {
                upstream.set_endpoint_for_test(&format!("http://127.0.0.1:{upstream_port}"));
            }
        })
        .expect("reconfigure upstream");
        let state = Arc::new(state);
        let daemon = Server::bind(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            http_server::Limits::default(),
        )
        .await
        .expect("daemon");
        let port = daemon.local_addr().expect("port").port();
        let handler = Arc::clone(&state);
        let daemon_task = async_engine::launch(daemon.serve(move |request| {
            let state = Arc::clone(&handler);
            async move { route(&state, request).await }
        }));
        Self {
            state,
            port,
            key: identity.key().into(),
            directory,
            started,
            release,
            tasks: vec![daemon_task, upstream_task],
        }
    }
}

async fn request(port: u16, key: &str, query: &str) -> (u16, GraphqlResponse) {
    let body = GraphqlRequest {
        query: query.into(),
        ..Default::default()
    }
    .encode_to_vec();
    let client = http::Client::new(http::Limits::default()).expect("client");
    let response = client
        .execute(http::Request {
            method: Method::Post,
            url: &format!("http://127.0.0.1:{port}/v1/graphql"),
            headers: &[("Authorization", "Bearer session"), ("X-Ghd-Identity", key)],
            body: &body,
        })
        .await
        .expect("response");
    let status = response.status();
    let bytes = response.into_bytes().await.expect("bytes");
    (
        status,
        GraphqlResponse::decode(bytes.as_slice()).expect("protobuf"),
    )
}

#[expect(
    deprecated,
    reason = "test drives bounded futures on a dedicated test runtime"
)]
#[test]
fn an_overtaken_read_is_returned_but_never_stored() {
    let runtime = RuntimeBuilder::multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.run(async {
        let harness = Harness::start(false).await;
        crate::retention::pr(&harness.state, "pr:test").await;
        crate::retention::gh(&harness.state, "gh:test").await;
        crate::retention::rest(&harness.state, "rest:test").await;
        let port = harness.port;
        let key = harness.key.clone();
        let pending = async_engine::launch(async move { request(port, &key, "{ version }").await });
        async_engine::timeout(Duration::from_secs(5), harness.started.notified())
            .await
            .expect("upstream read started");
        let (status, reply) = request(
            harness.port,
            &harness.key,
            "fragment F on User { id } mutation Write { updateUser { ...F } }",
        )
        .await;
        assert_eq!(status, 200);
        assert!(reply.error.is_empty());
        assert_eq!(
            harness.state.retained.lock().await.usage().0,
            2,
            "only entries an ETag can confirm outlive a write"
        );
        harness.release.notify_one();
        let (status, overtaken) = pending.await.expect("pending reader");
        assert_eq!(status, 200);
        assert_eq!(overtaken.json, br#"{"data":{"version":0}}"#);
        assert_eq!(overtaken.source, "fetched");
        let (status, fresh) = request(harness.port, &harness.key, "{ version }").await;
        assert_eq!(status, 200);
        assert_eq!(fresh.json, br#"{"data":{"version":1}}"#);
        assert_eq!(fresh.source, "fetched");
        let (_, cached) = request(harness.port, &harness.key, "{ version }").await;
        assert_eq!(cached.json, fresh.json);
        assert_eq!(cached.source, "fresh");
    });
}

#[expect(
    deprecated,
    reason = "test drives bounded futures on a dedicated test runtime"
)]
#[test]
fn uncertain_mutation_leaves_a_restart_visible_fence_that_ends() {
    let runtime = RuntimeBuilder::multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.run(async {
        let harness = Harness::start(true).await;
        let (status, failure) = request(
            harness.port,
            &harness.key,
            "mutation Write { updateUser { id } }",
        )
        .await;
        assert_eq!(status, 502);
        assert!(!failure.error.is_empty());
        assert!(
            Journal::at(harness.directory.clone()).epoch().is_err(),
            "restart cannot forget the uncertainty"
        );
        let (status, read) = request(harness.port, &harness.key, "{ version }").await;
        assert_eq!(status, 502, "the read asks GitHub instead of being refused");
        assert!(read.json.is_empty());
        // The fence ends by itself, without bringing the old epoch back.
        async_engine::sleep(Duration::from_secs(4)).await;
        let journal = Journal::at(harness.directory.clone());
        assert!(journal.epoch().expect("the write has settled") > 1);
        let (status, _) = request(harness.port, &harness.key, "{ version }").await;
        assert_eq!(status, 502, "the read reaches the disabled upstream again");
    });
}

#[expect(
    deprecated,
    reason = "test drives bounded futures on a dedicated test runtime"
)]
#[test]
fn reads_during_a_write_ask_github_and_store_nothing() {
    let runtime = RuntimeBuilder::multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.run(async {
        let harness = Harness::start(false).await;
        harness.release.notify_one();
        let source = async || {
            let (status, reply) = request(harness.port, &harness.key, "{ version }").await;
            assert_eq!(status, 200, "{}", reply.error);
            reply.source
        };
        assert_eq!(source().await, "fetched");
        assert_eq!(source().await, "fresh");
        let write = harness.state.journal.begin().expect("another writer");
        assert_eq!(source().await, "fetched");
        assert_eq!(source().await, "fetched", "nothing read meanwhile is kept");
        write.finish().expect("the write ends");
        assert_eq!(source().await, "fetched", "nor is the body from before it");
        assert_eq!(source().await, "fresh");
    });
}

#[expect(
    deprecated,
    reason = "test drives bounded futures on a dedicated test runtime"
)]
#[test]
fn canceled_restart_validation_leaves_no_uncharged_indexed_body() {
    let runtime = RuntimeBuilder::multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.run(async {
        let harness = Harness::configured(false, true).await;
        let key = crate::retention::key("pr", b"o/r/42");
        let entry = Entry {
            etag: Some("v1".into()),
            fields: BTreeMap::from([("title".into(), Value::String("x".repeat(1024 * 1024)))]),
            validated: None,
            ttl: Duration::MAX,
        };
        crate::persistence::save_pr(&harness.state, &key, 0, &entry)
            .await
            .expect("restart bytes");
        let state = Arc::clone(&harness.state);
        let pending = async_engine::launch(async move {
            pr_view(
                &state,
                &PrViewRequest {
                    owner: "o".into(),
                    repo: "r".into(),
                    number: 42,
                    fields: vec!["title".into()],
                    ..Default::default()
                }
                .encode_to_vec(),
            )
            .await
        });
        async_engine::timeout(Duration::from_secs(5), harness.started.notified())
            .await
            .expect("origin validation started");
        pending.cancel();
        assert!(
            pending.await.is_err(),
            "validation canceled while body is request-local"
        );
        let slot = crate::retention::pr(&harness.state, &key).await;
        assert!(
            slot.lock().await.is_none(),
            "no restored bytes survive outside charged retention"
        );
        assert!(harness.state.retained.lock().await.usage().1 < 4096);
        harness.release.notify_one();
    });
}

#[expect(
    deprecated,
    reason = "test drives bounded futures on a dedicated test runtime"
)]
#[test]
fn http_200_graphql_rate_error_blocks_other_calls_before_write_intent() {
    let runtime = RuntimeBuilder::multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.run(async {
        let harness = Harness::start(false).await;
        let (status, limited) =
            request(harness.port, &harness.key, "{ rate_limited_fixture }").await;
        assert_eq!(status, 200);
        assert!(limited.error.contains("rate limit"));
        let (status, denied) = request(harness.port, &harness.key, "mutation { write }").await;
        assert_eq!(status, 429);
        assert!(denied.error.contains("cooldown"));
        assert_eq!(
            harness
                .state
                .journal
                .epoch()
                .expect("no refused write intent"),
            0
        );
        assert_eq!(
            harness
                .state
                .upstream
                .counters
                .graphql_passthrough
                .load(Ordering::Relaxed),
            1
        );
    });
}

async fn post(port: u16, key: &str, path: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let client = http::Client::new(http::Limits::default()).expect("client");
    let response = client
        .execute(http::Request {
            method: Method::Post,
            url: &format!("http://127.0.0.1:{port}{path}"),
            headers: &[("Authorization", "Bearer session"), ("X-Ghd-Identity", key)],
            body,
        })
        .await
        .expect("response");
    let status = response.status();
    (status, response.into_bytes().await.expect("bytes"))
}

#[expect(
    deprecated,
    reason = "test drives bounded futures on a dedicated test runtime"
)]
#[test]
fn a_handover_answers_an_open_wait_before_the_daemon_exits() {
    let runtime = RuntimeBuilder::multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.run(async {
        let harness = Harness::start(false).await;
        let identity =
            Identity::from_token("github.com", "fixture-coherence".into()).expect("identity");
        let supervisor = async_engine::launch(crate::operations::supervise(
            Arc::clone(&harness.state),
            identity,
            None,
        ));
        let (port, key) = (harness.port, harness.key.clone());
        let wait = ghd_core::proto::WaitRequest {
            owner: "o".into(),
            repo: "r".into(),
            kind: "pr".into(),
            id: 42,
            until: "merged".into(),
            timeout: 3,
            signal_url: None,
        }
        .encode_to_vec();
        let pending =
            async_engine::launch(async move { post(port, &key, "/v1/wait", &wait).await });
        async_engine::timeout(Duration::from_secs(5), harness.started.notified())
            .await
            .expect("the wait reached GitHub");
        let (port, key) = (harness.port, harness.key.as_str());
        assert_eq!(post(port, key, "/v1/admin/stop", &[]).await.0, 409);
        assert_eq!(post(port, key, "/v1/admin/drain", &[]).await.0, 200);
        let (status, body) = post(port, key, "/v1/graphql", &[]).await;
        assert_eq!(status, 503, "a daemon that hands over takes nothing new");
        assert_eq!(body, ghd_core::endpoint::STOPPING.as_bytes());
        async_engine::sleep(Duration::from_secs(1)).await;
        let shutdown = harness.state.lifecycle.shutdown.token();
        assert!(!shutdown.is_cancelled(), "the open wait keeps it alive");
        harness.release.notify_one();
        let (status, answer) = pending.await.expect("pending wait");
        let answer = String::from_utf8(answer).expect("text");
        assert_eq!(status, 408, "{answer}");
        assert!(answer.contains(r#""outcome":"timeout""#), "{answer}");
        async_engine::timeout(Duration::from_secs(5), supervisor)
            .await
            .expect("the daemon ends once the wait is answered")
            .expect("supervisor");
        assert!(shutdown.is_cancelled());
    });
}
