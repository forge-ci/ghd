//! The daemon: loopback HTTP routes over a per-PR cache.
//!
//! A read is answered, cheapest first, from:
//! 1. `fresh`: validated within the fresh window (2 s, `GHD_FRESH_MS`), no upstream call at all;
//! 2. `revalidated`: the PR's REST ETag returned 304, which costs no budget;
//! 3. `fetched`: the batched GraphQL reader.
//!
//! Each PR has its own async lock, so concurrent identical reads make one
//! upstream round trip and the rest are served `fresh` behind it.

use crate::graphql as gql;
use crate::upstream::{Fields, Upstream};
use crate::watch::Watches;
use ghd_core::endpoint::{self, Endpoint};
use ghd_core::fields;
use ghd_core::json_codec::{self, ObjectWriter, ToJsonValue};
use ghd_core::proto::{GraphqlRequest, GraphqlResponse, PrViewRequest, PrViewResponse};
use kernal_api::async_engine::{Mutex, RuntimeBuilder};
use kernal_api::http_server::{self, Request, Response, Server};
use kernal_api::json::{Layout, Value};
use kernal_api::random::SecureRandom;
use prost::Message;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

const DEFAULT_FRESH_FOR: Duration = Duration::from_secs(2);

/// How long a validated entry is served without asking GitHub at all:
/// `GHD_FRESH_MS` when set (read once at startup), else 2 s.
fn fresh_for() -> io::Result<Duration> {
    match ghd_core::config::value("GHD_FRESH_MS")? {
        Some(value) => value
            .parse::<u64>()
            .map(Duration::from_millis)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "GHD_FRESH_MS must be a nonnegative integer",
                )
            }),
        None => Ok(DEFAULT_FRESH_FOR),
    }
}
const BATCH_WINDOW: Duration = Duration::from_millis(50);
/// Longer than the 60 s limit on one upstream request.
const WRITE_LEASE: Duration = Duration::from_secs(90);
/// GitHub ends a request after 10 s, so an unanswered write is over by then.
const WRITE_SETTLE: Duration = Duration::from_secs(15);

pub(crate) struct Entry {
    pub(crate) etag: Option<String>,
    pub(crate) fields: Fields,
    pub(crate) validated: Option<Instant>,
    pub(crate) ttl: Duration,
}

pub(crate) type Slot = Arc<Mutex<Option<Entry>>>;

/// A cached `api graphql` answer: the response body and when it was fetched.
pub(crate) type GraphqlSlot = Arc<Mutex<Option<(Vec<u8>, Instant)>>>;

pub(crate) struct State {
    token: String,
    pub(crate) ledger: crate::ledger::Ledger,
    pub(crate) lifecycle: Arc<crate::operations::Lifecycle>,
    identity_key: String,
    pub(crate) host: String,
    upstream: Arc<Upstream>,
    watches: Arc<Watches>,
    pub(crate) control: Arc<crate::governance::Control>,
    pub(crate) policy: ghd_core::cache_policy::Policy,
    pub(crate) disk: Option<Arc<ghd_core::durable::Store>>,
    pub(crate) retained: crate::retention::Cache,
    pub(crate) read_permits: kernal_api::async_engine::Semaphore,
    graphql_fresh: AtomicU64,
    reads: AtomicU64,
    fresh: AtomicU64,
    started: Instant,
    pub(crate) fresh_for: Duration,
    pub(crate) journal: ghd_core::coherence::Journal,
    cache_epoch: Mutex<u64>,
    pub(crate) write_settle: Duration,
    pub(crate) github_token: String,
    pub(crate) rest_counters: crate::rest_reads::Counters,
    pub(crate) gh_permits: kernal_api::async_engine::Semaphore,
    pub(crate) render_root: std::path::PathBuf,
}

pub(crate) fn new_state(
    identity: &ghd_core::identity::Identity,
    token: String,
) -> io::Result<State> {
    let journal = ghd_core::coherence::Journal::global()?;
    let policy = ghd_core::cache_policy::Policy::from_environment()?;
    let control = crate::governance::Control::new(identity)?;
    let disk = crate::persistence::open(identity, journal.clone())?;
    let upstream = Arc::new(Upstream::new(identity, BATCH_WINDOW, Arc::clone(&control))?);
    let watches = Arc::new(Watches::new(Arc::clone(&upstream))?);
    Ok(State {
        disk,
        ledger: crate::ledger::Ledger::new()?,
        lifecycle: Arc::default(),
        policy,
        token,
        identity_key: identity.key().to_string(),
        host: identity.host().to_string(),
        upstream,
        watches,
        control,
        retained: crate::retention::new()?,
        read_permits: kernal_api::async_engine::Semaphore::new(32),
        graphql_fresh: AtomicU64::new(0),
        reads: AtomicU64::new(0),
        fresh: AtomicU64::new(0),
        started: Instant::now(),
        fresh_for: fresh_for()?,
        journal,
        cache_epoch: Mutex::new(0),
        write_settle: WRITE_SETTLE,
        github_token: identity.token().to_string(),
        rest_counters: crate::rest_reads::Counters::default(),
        gh_permits: kernal_api::async_engine::Semaphore::new(4),
        render_root: endpoint::directory(identity)?.join("renders"),
    })
}

#[cfg(test)]
pub(crate) fn reconfigure_upstream_for_test(
    state: &mut State,
    identity: &ghd_core::identity::Identity,
    configure: impl FnOnce(&mut Upstream),
) -> io::Result<()> {
    let mut upstream = Upstream::new(identity, BATCH_WINDOW, Arc::clone(&state.control))?;
    configure(&mut upstream);
    let upstream = Arc::new(upstream);
    state.watches = Arc::new(Watches::new(Arc::clone(&upstream))?);
    state.upstream = upstream;
    Ok(())
}

#[expect(
    deprecated,
    reason = "epoch synchronization holds the cache epoch lock briefly to clear stale entries"
)]
async fn sync_epoch(state: &State, epoch: u64) -> bool {
    let mut current = state.cache_epoch.lock().await;
    if *current < epoch {
        state
            .retained
            .lock()
            .await
            .retain(crate::retention::CachedSlot::revalidates);
        *current = epoch;
    }
    *current == epoch
}

/// The cache generation a read works in. `None` while a write is active or the
/// journal cannot be trusted: then nothing cached is known to be current.
async fn read_epoch(state: &State) -> Option<u64> {
    let epoch = state.journal.epoch().ok()?;
    sync_epoch(state, epoch).await.then_some(epoch)
}

/// Whether this read may still use or fill the shared cache. A read that a
/// write overtook is a true answer for when it was asked, so it is returned,
/// but it is not stored for anyone else.
pub(crate) fn current(state: &State, epoch: Option<u64>) -> bool {
    epoch.is_some_and(|epoch| state.journal.confirm(epoch).is_ok())
}

/// Run one read. Without an epoch it goes straight to this daemon's own host,
/// exactly as `--no-cache` does, and shares nothing.
pub(crate) async fn reading<T, F: Future<Output = T>>(
    state: &State,
    read: impl FnOnce(Option<u64>) -> F,
) -> T {
    let epoch = read_epoch(state).await;
    let mut policy = crate::policy::current();
    policy.bypass |= epoch.is_none();
    crate::policy::CURRENT.scope(policy, read(epoch)).await
}

#[expect(
    deprecated,
    reason = "the daemon runtime serves for the lifetime of the process"
)]
pub fn run() -> io::Result<()> {
    let identity = ghd_core::identity::Identity::resolve(None)?;
    let owner = ghd_core::operations::custody(&identity, "owner")?;
    LazyLock::force(&crate::operations::PROGRAM);
    let idle = match crate::retention::limit("GHD_IDLE_EXIT_MS", 30 * 60 * 1000)? {
        0 => None,
        millis => Some(Duration::from_millis(millis as u64)),
    };
    let runtime = RuntimeBuilder::multi_thread().enable_all().build()?;
    runtime.run(async move {
        let server = Server::bind(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            http_server::Limits {
                max_connections: 128,
                handler_timeout: Duration::from_secs(1820),
                ..http_server::Limits::default()
            },
        )
        .await?;
        let port = server.local_addr()?.port();
        let token = new_token().await?;
        let state = Arc::new(new_state(&identity, token.clone())?);
        endpoint::write_for(&identity, &Endpoint { port, token })?;
        eprintln!("ghd daemon listening on 127.0.0.1:{port}");
        let lifecycle = Arc::clone(&state.lifecycle);
        let published = endpoint::read_for(&identity)?;
        lifecycle.take_seat(crate::operations::Seat {
            owner,
            identity: identity.clone(),
            published: published.clone(),
        });
        kernal_api::async_engine::launch(crate::operations::supervise(
            Arc::clone(&state),
            identity.clone(),
            idle,
        ))
        .detach();
        let result = kernal_api::async_engine::cancellable(
            &lifecycle.shutdown.token(),
            server.serve(move |request| {
                let state = Arc::clone(&state);
                async move { route(&state, request).await }
            }),
        )
        .await;
        if endpoint::read_for(&identity).is_ok_and(|ep| ep == published) {
            std::fs::remove_file(endpoint::path_for(&identity)?)?;
        }
        match result {
            Ok(result) => result,
            Err(_) => Ok(()),
        }
    })
}

pub(crate) async fn new_token() -> io::Result<String> {
    let random = SecureRandom::new(1, Duration::from_secs(10))
        .map_err(|e| io::Error::other(e.to_string()))?;
    let bytes = random
        .bytes(16)
        .await
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

async fn route(state: &State, request: Request) -> Response {
    let authorized = request
        .header("authorization")
        .is_some_and(|v| v == format!("Bearer {}", state.token).as_bytes());
    let same_identity = request
        .header("x-ghd-identity")
        .is_some_and(|value| value == state.identity_key.as_bytes());
    if !authorized || !same_identity {
        return text(401, "unauthorized");
    }
    if request.method() != "GET" && request.header("origin").is_some() {
        return text(403, "cross-origin writes are forbidden");
    }
    if request.path() == "/v1/admin/stop" && request.method() == "POST" {
        return crate::operations::stop(state);
    }
    if request.path() == "/v1/admin/drain" && request.method() == "POST" {
        return crate::operations::drain(state);
    }
    let _active = match state.lifecycle.enter() {
        Ok(active) => active,
        Err(e) => return text(503, &e.to_string()),
    };
    let controlled = (request.path().starts_with("/v2/") && request.path() != "/v2/snapshot")
        || request.path() == "/v3/snapshot";
    let policy = match request.header("x-ghd-cache-policy") {
        Some(value) if controlled => {
            match std::str::from_utf8(value)
                .ok()
                .and_then(|v| ghd_core::request_policy::Policy::parse(v).ok())
            {
                Some(policy) => policy,
                None => return text(400, "invalid request cache policy"),
            }
        }
        None if !controlled => ghd_core::request_policy::Policy::default(),
        _ => return text(400, "controlled protocol required"),
    };
    let path = if controlled {
        if request.path() == "/v3/snapshot" {
            "/v2/snapshot".into()
        } else {
            request.path().replacen("/v2/", "/v1/", 1)
        }
    } else {
        request.path().into()
    };
    let caller = match request.header("x-ghd-caller") {
        Some(value) if value.len() <= 256 => kernal_api::hash::blake3_bytes(value).to_hex(),
        Some(_) => return text(400, "caller metadata exceeds limit"),
        None => "anonymous".into(),
    };
    crate::policy::CURRENT
        .scope(
            policy,
            crate::governance::CALLER.scope(caller, async {
                if request.method() == "POST" {
                    state.control.event(
                        &crate::governance::caller(),
                        crate::governance::Event::Request,
                    );
                }
                match (request.method(), path.as_str()) {
                    ("GET", "/v1/health") => text(200, &endpoint::health_body()),
                    ("GET", "/v1/stats") => stats(state).await,
                    ("GET", "/v1/admin/keys") => crate::operations::keys(state).await,
                    ("POST", "/v1/admin/flush") => crate::operations::flush(state).await,
                    ("GET", "/v1/ledger") => crate::ledger::report(state, false).await,
                    ("GET", "/v1/dashboard") => crate::ledger::report(state, true).await,
                    ("POST", "/v1/wait") => state.watches.route(request.body()).await,
                    (
                        "POST",
                        route @ ("/v1/pr/view" | "/v1/graphql" | "/v1/read/gh" | "/v2/snapshot"),
                    ) => crate::ledger::track(state, &request, route).await,
                    _ => text(404, "no such route"),
                }
            }),
        )
        .await
}

fn text(status: u16, body: &str) -> Response {
    Response::new(status, body.as_bytes().to_vec()).unwrap_or_default()
}

fn reply(status: u16, message: &PrViewResponse) -> Response {
    crate::ledger::answer(
        &message.source,
        message.json.len(),
        status == 200 && message.error.is_empty(),
    );
    Response::new(status, message.encode_to_vec())
        .and_then(|r| r.with_header("content-type", "application/x-protobuf"))
        .unwrap_or_default()
}

fn failure(status: u16, error: String) -> Response {
    reply(
        status,
        &PrViewResponse {
            error,
            ..Default::default()
        },
    )
}

pub(crate) async fn pr_view(state: &State, body: &[u8]) -> Response {
    reading(state, |epoch| pr_view_at(state, body, epoch)).await
}

#[expect(
    deprecated,
    reason = "concurrent reads share one in-flight cache refresh"
)]
async fn pr_view_at(state: &State, body: &[u8], epoch: Option<u64>) -> Response {
    let Ok(req) = PrViewRequest::decode(body) else {
        return failure(400, "malformed request".into());
    };
    if !req.hostname.is_empty()
        && !ghd_core::identity::hostname(&req.hostname).is_ok_and(|host| host == state.host)
    {
        return failure(400, "request host does not match daemon identity".into());
    }
    if !fields::valid_name(&req.owner) || !fields::valid_name(&req.repo) {
        return failure(400, "invalid owner/repo".into());
    }
    let mut wanted = BTreeSet::new();
    for field in &req.fields {
        if !fields::PR_FIELDS.contains(&field.as_str()) {
            return failure(
                400,
                format!(
                    "unsupported field {field:?}; supported: {}",
                    fields::PR_FIELDS.join(",")
                ),
            );
        }
        wanted.insert(field.clone());
    }
    if wanted.is_empty() {
        return failure(400, "at least one JSON field is required".into());
    }
    state.reads.fetch_add(1, Ordering::Relaxed);
    let _admission = match crate::retention::admit(state).await {
        Ok(permit) => permit,
        Err(error) => return failure(429, error.to_string()),
    };
    let key = crate::retention::key(
        "pr",
        &format!("{}/{}/{}", req.owner, req.repo, req.number).into_bytes(),
    );
    let slot = crate::retention::pr(state, &key).await;
    if slot.try_lock().is_err() {
        crate::ledger::waited();
    }
    let mut retained = slot.lock().await;
    let mut entry = retained.take();
    if entry.is_none() {
        match crate::persistence::restore_pr(state, &key, epoch).await {
            Ok(restored) => entry = restored,
            Err(error) => return failure(409, error.to_string()),
        }
    }
    let mut result = read(state, &req, &wanted, &mut entry).await;
    // Cached fields, even under a 304, may predate the write that came between.
    if matches!(result, Ok((_, "fresh" | "revalidated"))) && !current(state, epoch) {
        entry = None;
        result = read(state, &req, &wanted, &mut entry).await;
    }
    if let Some(at) = epoch.filter(|_| current(state, epoch)) {
        if let Err(error) = retain_pr(
            state,
            &key,
            &slot,
            &mut entry,
            at,
            result.as_ref().is_ok_and(|(_, source)| *source != "fresh"),
        )
        .await
        {
            return failure(409, error.to_string());
        }
        if current(state, epoch) {
            *retained = entry;
        }
    }
    match result {
        Ok((fields, source)) => {
            state.control.answer(source);
            let doc: BTreeMap<String, Value> = wanted
                .iter()
                .filter_map(|f| fields.get(f).map(|v| (f.clone(), v.clone())))
                .collect();
            let layout = if req.compact {
                Layout::Compact
            } else {
                Layout::Pretty
            };
            match json_codec::encode_map(doc, layout) {
                Ok(json) => reply(
                    200,
                    &PrViewResponse {
                        json,
                        source: source.into(),
                        error: String::new(),
                    },
                ),
                Err(e) => failure(500, e.to_string()),
            }
        }
        Err(e) => failure(502, e),
    }
}

async fn retain_pr(
    state: &State,
    key: &str,
    slot: &Slot,
    entry: &mut Option<Entry>,
    epoch: u64,
    persist: bool,
) -> io::Result<()> {
    let weight = entry.as_ref().map_or(0, |entry| {
        json_codec::encode_map(entry.fields.clone(), Layout::Compact)
            .map_or(usize::MAX, |bytes| bytes.len().saturating_mul(64))
            .saturating_add(entry.etag.as_ref().map_or(0, String::len))
    });
    if !crate::retention::reserve(
        state,
        key,
        crate::retention::CachedSlot::Pr(Arc::clone(slot)),
        weight,
    )
    .await
    {
        *entry = None;
    }
    if persist {
        if let Some(entry) = entry {
            crate::persistence::save_pr(state, key, epoch, entry).await?;
        } else {
            crate::persistence::forget(state, key, epoch).await?;
        }
    }
    Ok(())
}

async fn read(
    state: &State,
    req: &PrViewRequest,
    wanted: &BTreeSet<String>,
    entry: &mut Option<Entry>,
) -> Result<(Fields, &'static str), String> {
    let covers = |e: &Entry| wanted.iter().all(|f| e.fields.contains_key(f));
    if let Some(e) = entry.as_ref().filter(|e| {
        covers(e)
            && !crate::policy::current().bypass
            && e.validated.is_some_and(|at| {
                at.elapsed()
                    < crate::policy::ttl(state.policy.command("pr", "view", state.fresh_for))
                        .min(e.ttl)
            })
    }) {
        state.fresh.fetch_add(1, Ordering::Relaxed);
        return Ok((e.fields.clone(), "fresh"));
    }
    // Sentinel first, then GraphQL: the fetched data is then never older than
    // the ETag it is stored under, so a later 304 cannot hide a change.
    let path = format!("/repos/{}/{}/pulls/{}", req.owner, req.repo, req.number);
    let cached_etag = entry
        .as_ref()
        .filter(|e| covers(e))
        .and_then(|e| e.etag.clone());
    let (status, etag, policy) = state
        .upstream
        .sentinel(&path, cached_etag.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    if status == 304
        && let Some(e) = entry.as_mut()
    {
        e.validated = Some(Instant::now());
        if policy.specified {
            e.ttl = policy.ttl;
        }
        let fields = e.fields.clone();
        if !policy.store {
            *entry = None;
        }
        return Ok((fields, "revalidated"));
    }
    if status != 200 && status != 304 {
        return Err(format!("GitHub returned HTTP {status} for {path}"));
    }
    // Ask for everything already cached too, so the entry only ever grows.
    let mut select = wanted.clone();
    if let Some(e) = entry.as_ref() {
        select.extend(e.fields.keys().cloned());
    }
    let fields = state
        .upstream
        .pull_request(&req.owner, &req.repo, req.number, &select)
        .await?;
    *entry = policy.store.then_some(Entry {
        etag,
        fields: fields.clone(),
        validated: Some(Instant::now()),
        ttl: policy.ttl,
    });
    Ok((fields, "fetched"))
}

fn graphql_reply(status: u16, message: &GraphqlResponse) -> Response {
    crate::ledger::answer(
        &message.source,
        message.json.len(),
        status == 200 && message.error.is_empty(),
    );
    Response::new(status, message.encode_to_vec())
        .and_then(|r| r.with_header("content-type", "application/x-protobuf"))
        .unwrap_or_default()
}

fn graphql_answer(state: &State, json: Vec<u8>, source: &str) -> Response {
    state.control.answer(source);
    let error = gql::errors(&json).unwrap_or_default();
    graphql_reply(
        200,
        &GraphqlResponse {
            json,
            source: source.into(),
            error,
        },
    )
}

fn graphql_http_answer(state: &State, status: u16, json: Vec<u8>, source: &str) -> Response {
    if status >= 400 {
        return graphql_reply(
            200,
            &GraphqlResponse {
                json,
                source: source.into(),
                error: format!("GitHub returned HTTP {status}"),
            },
        );
    }
    graphql_answer(state, json, source)
}

fn graphql_failed(status: u16, error: String) -> Response {
    graphql_reply(
        status,
        &GraphqlResponse {
            error,
            ..Default::default()
        },
    )
}

#[expect(
    deprecated,
    reason = "GraphQL mutations drop unverifiable entries before upstream dispatch"
)]
async fn graphql_write(state: &State, upstream_body: &[u8]) -> Response {
    let dispatch = match state
        .control
        .enter("graphql", true, false, crate::governance::Event::Http)
        .await
    {
        Ok(dispatch) => dispatch,
        Err(error) => return graphql_failed(429, error.to_string()),
    };
    let intent = match state.journal.begin_leased(WRITE_LEASE) {
        Ok(intent) => intent,
        Err(error) => {
            if let Err(cleanup) = crate::governance::cancel(dispatch).await {
                return graphql_failed(409, format!("{error}; governor cleanup: {cleanup}"));
            }
            return graphql_failed(409, error.to_string());
        }
    };
    state
        .retained
        .lock()
        .await
        .retain(crate::retention::CachedSlot::revalidates);
    match state
        .upstream
        .graphql_dispatched(crate::transport::Effect::Write, upstream_body, dispatch)
        .await
    {
        Ok((status, json)) => {
            // A 5xx does not prove that GitHub stopped working on the write.
            let resolved = if status < 500 {
                intent.finish()
            } else {
                intent.uncertain(state.write_settle)
            };
            match resolved {
                Ok(()) => graphql_http_answer(state, status, json, "fetched"),
                Err(error) => graphql_failed(500, error.to_string()),
            }
        }
        Err(error) => match intent.uncertain(state.write_settle) {
            Ok(()) => graphql_failed(502, error),
            Err(journal) => graphql_failed(502, format!("{error}; write journal: {journal}")),
        },
    }
}

pub(crate) async fn graphql(state: &State, body: &[u8]) -> Response {
    reading(state, |epoch| graphql_at(state, body, epoch)).await
}

#[expect(
    deprecated,
    reason = "concurrent GraphQL calls share one in-flight cache refresh"
)]
async fn graphql_at(state: &State, body: &[u8], epoch: Option<u64>) -> Response {
    let Ok(req) = GraphqlRequest::decode(body) else {
        return graphql_failed(400, "malformed request".into());
    };
    if !req.hostname.is_empty()
        && !ghd_core::identity::hostname(&req.hostname).is_ok_and(|host| host == state.host)
    {
        return graphql_failed(400, "request host does not match daemon identity".into());
    }
    let upstream_body = match gql::body_operation(&req.query, &req.variables, &req.operation_name) {
        Ok(b) => b,
        Err(e) => return graphql_failed(400, e),
    };
    let operation = match gql::classify(
        &req.query,
        (!req.operation_name.is_empty()).then_some(req.operation_name.as_str()),
    ) {
        Ok(operation) => operation,
        Err(error) => return graphql_failed(400, error.to_string()),
    };
    if operation == gql::Operation::Write {
        return graphql_write(state, &upstream_body).await;
    }
    let _admission = match crate::retention::admit(state).await {
        Ok(permit) => permit,
        Err(error) => return graphql_failed(429, error.to_string()),
    };
    let key = crate::retention::key("graphql", &upstream_body);
    let slot = crate::retention::graphql(state, &key).await;
    // One lock per query: concurrent identical calls wait for the first.
    if slot.try_lock().is_err() {
        crate::ledger::waited();
    }
    let mut entry = slot.lock().await;
    if let Some((json, at)) = entry.as_ref()
        && at.elapsed()
            < crate::policy::ttl(state.policy.command("api", "graphql", state.fresh_for))
        && current(state, epoch)
    {
        state.graphql_fresh.fetch_add(1, Ordering::Relaxed);
        return graphql_answer(state, json.clone(), "fresh");
    }
    match state.upstream.graphql_raw(&upstream_body).await {
        Ok((status, json)) => {
            // Only a clean answer is reused; errors (rate limits) are not.
            if status == 200
                && gql::errors(&json).is_none()
                && current(state, epoch)
                && crate::retention::reserve(
                    state,
                    &key,
                    crate::retention::CachedSlot::Graphql(Arc::clone(&slot)),
                    json.len(),
                )
                .await
            {
                *entry = Some((json.clone(), Instant::now()));
            }
            graphql_http_answer(state, status, json, "fetched")
        }
        Err(e) => graphql_failed(502, e),
    }
}

struct DaemonStats {
    uptime_secs: u64,
    waits_degraded: u64,
    cache_entries: u64,
    cache_charged_bytes: u64,
    ledger: crate::ledger::LedgerSummary,
    reads: u64,
    served_fresh: u64,
    sentinel_304_free: u64,
    sentinel_200: u64,
    graphql_queries: u64,
    graphql_prs_fetched: u64,
    graphql_points_spent: u64,
    api_graphql_upstream: u64,
    api_graphql_served_fresh: u64,
    upstream_timeouts: u64,
    upstream_timeouts_recovered: u64,
    graphql_remaining: i64,
    core_remaining: i64,
    governor: crate::governance::GovernorStats,
    rest: crate::rest_reads::RestStats,
}

impl ToJsonValue for DaemonStats {
    fn to_json_value(&self) -> Value {
        let writer = ObjectWriter::new()
            .field_u64("uptime_secs", self.uptime_secs)
            .field_u64("waits_degraded", self.waits_degraded)
            .field_u64("cache_entries", self.cache_entries)
            .field_u64("cache_charged_bytes", self.cache_charged_bytes)
            .field_struct("ledger", &self.ledger)
            .field_u64("reads", self.reads)
            .field_u64("served_fresh", self.served_fresh)
            .field_u64("sentinel_304_free", self.sentinel_304_free)
            .field_u64("sentinel_200", self.sentinel_200)
            .field_u64("graphql_queries", self.graphql_queries)
            .field_u64("graphql_prs_fetched", self.graphql_prs_fetched)
            .field_u64("graphql_points_spent", self.graphql_points_spent)
            .field_u64("api_graphql_upstream", self.api_graphql_upstream)
            .field_u64("api_graphql_served_fresh", self.api_graphql_served_fresh)
            .field_u64("upstream_timeouts", self.upstream_timeouts)
            .field_u64(
                "upstream_timeouts_recovered",
                self.upstream_timeouts_recovered,
            )
            .field_i64("graphql_remaining", self.graphql_remaining)
            .field_i64("core_remaining", self.core_remaining)
            .field_struct("governor", &self.governor);
        self.rest.write_fields(writer).finish()
    }
}

#[expect(
    deprecated,
    reason = "stats reads retained cache counters briefly under the in-memory lock"
)]
async fn stats(state: &State) -> Response {
    let c = &state.upstream.counters;
    let load = |v: &AtomicU64| v.load(Ordering::Relaxed);
    let (entries, bytes) = state.retained.lock().await.usage();
    let evictions = state.retained.lock().await.evictions();
    let ledger = match state.ledger.summary(evictions) {
        Ok(summary) => summary,
        Err(error) => return text(500, &error.to_string()),
    };
    let governor = match state.control.stats() {
        Ok(value) => value,
        Err(error) => return text(500, &error.to_string()),
    };
    let rest = match state.rest_counters.snapshot() {
        Ok(value) => value,
        Err(error) => return text(500, &error.to_string()),
    };
    let doc = DaemonStats {
        uptime_secs: state.started.elapsed().as_secs(),
        waits_degraded: state.watches.degraded(),
        cache_entries: entries as u64,
        cache_charged_bytes: bytes as u64,
        ledger,
        reads: load(&state.reads),
        served_fresh: load(&state.fresh),
        sentinel_304_free: load(&c.sentinel_304),
        sentinel_200: load(&c.sentinel_200),
        graphql_queries: load(&c.graphql_queries),
        graphql_prs_fetched: load(&c.graphql_prs),
        graphql_points_spent: load(&c.graphql_cost),
        api_graphql_upstream: load(&c.graphql_passthrough),
        api_graphql_served_fresh: load(&state.graphql_fresh),
        upstream_timeouts: state.upstream.http.timeouts(),
        upstream_timeouts_recovered: state.upstream.http.recovered(),
        graphql_remaining: c.graphql_remaining.load(Ordering::Relaxed),
        core_remaining: c.core_remaining.load(Ordering::Relaxed),
        governor,
        rest,
    };
    match json_codec::encode_struct(&doc, Layout::Pretty) {
        Ok(body) => Response::new(200, body)
            .and_then(|r| r.with_header("content-type", "application/json"))
            .unwrap_or_default(),
        Err(e) => text(500, &e.to_string()),
    }
}

#[cfg(test)]
#[path = "identity_tests.rs"]
mod identity_tests;

#[cfg(test)]
#[path = "coherence_tests.rs"]
mod coherence_tests;
