//! #81: a connection on which GitHub never answers.

use super::*;
use kernal_api::async_engine::{self, Notify};
use kernal_api::http_server::{self, Server};
use std::net::SocketAddr;
use std::sync::Arc;

const ATTEMPT: Duration = Duration::from_millis(300);

struct Github {
    url: String,
    requests: Arc<AtomicU64>,
    _task: async_engine::Task<io::Result<()>>,
}

/// Leaves the first `silent` requests unanswered, then answers.
async fn github(silent: u64) -> Github {
    let server = Server::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        http_server::Limits::default(),
    )
    .await
    .expect("server");
    let port = server.local_addr().expect("address").port();
    let requests = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&requests);
    let task = async_engine::launch(server.serve(move |_request| {
        let seen = Arc::clone(&seen);
        async move {
            if seen.fetch_add(1, Ordering::Relaxed) < silent {
                Notify::new().notified().await;
            }
            http_server::Response::new(200, b"ok".to_vec()).unwrap_or_default()
        }
    }));
    Github {
        url: format!("http://127.0.0.1:{port}/graphql"),
        requests,
        _task: task,
    }
}

fn limits() -> Limits {
    Limits {
        read_timeout: ATTEMPT,
        ..Limits::default()
    }
}

fn run(test: impl Future<Output = ()>) {
    async_engine::RuntimeBuilder::multi_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .run_within(test, Duration::from_secs(60))
        .expect("test finished");
}

#[test]
fn a_hung_read_is_sent_once_more_and_counted() {
    run(async {
        let github = github(1).await;
        let transport = Transport::with_read_attempt(limits(), ATTEMPT).expect("transport");
        let response = transport
            .send(Effect::Read, Method::Post, &github.url, &[], b"{}")
            .await
            .expect("the second connection answers");
        assert_eq!(response.status(), 200);
        assert_eq!(github.requests.load(Ordering::Relaxed), 2);
        assert_eq!((transport.timeouts(), transport.recovered()), (1, 1));
    });
}

#[test]
fn a_hung_write_is_never_repeated() {
    run(async {
        let github = github(1).await;
        let transport = Transport::with_read_attempt(limits(), ATTEMPT).expect("transport");
        let result = transport
            .send(Effect::Write, Method::Post, &github.url, &[], b"{}")
            .await;
        assert!(result.is_err_and(|error| timed_out(&error)));
        assert_eq!(github.requests.load(Ordering::Relaxed), 1);
        assert_eq!((transport.timeouts(), transport.recovered()), (1, 0));
    });
}

#[test]
fn a_read_gives_up_after_two_attempts() {
    run(async {
        let github = github(u64::MAX).await;
        let transport = Transport::with_read_attempt(limits(), ATTEMPT).expect("transport");
        let result = transport
            .send(Effect::Read, Method::Get, &github.url, &[], &[])
            .await;
        assert!(result.is_err_and(|error| timed_out(&error)));
        assert_eq!(github.requests.load(Ordering::Relaxed), 2);
        assert_eq!((transport.timeouts(), transport.recovered()), (2, 0));
    });
}

#[test]
fn a_caller_that_gives_up_on_a_stalled_read_replaces_the_connection() {
    run(async {
        let github = github(2).await;
        let transport = Transport::with_read_attempt(limits(), ATTEMPT).expect("transport");
        let read = || transport.send(Effect::Read, Method::Get, &github.url, &[], &[]);
        // A prompt cancellation says nothing about the connection.
        assert!(
            async_engine::timeout(Duration::from_millis(20), read())
                .await
                .is_err()
        );
        assert_eq!(transport.timeouts(), 0);
        assert!(
            async_engine::timeout(ATTEMPT * 2 / 3, read())
                .await
                .is_err()
        );
        assert_eq!(transport.timeouts(), 1);
        assert!(read().await.is_ok());
    });
}

#[test]
fn two_read_attempts_fit_inside_a_callers_thirty_seconds() {
    assert!(READ_ATTEMPT * 2 < Duration::from_secs(30));
}
