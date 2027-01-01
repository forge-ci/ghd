//! Daemon-owned wait flights with optional Signal acceleration.

use crate::decisive;
use crate::upstream::Upstream;
use crate::watch_fallback::{FRESH_FOR, Fallback, Pause, SNAPSHOT_LIMIT, SnapshotError};
use ghd_core::env::{self, EnvKey};
use ghd_core::json_codec;
use ghd_core::proto::WaitRequest;
use kernal_api::async_engine::{self, BiasedRace2, BroadcastSender, Mutex};
use kernal_api::http::{self, Client, Request};
use kernal_api::http_server::Response;
use kernal_api::json::{Layout, Value};
use prost::Message;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const READINESS: Duration = Duration::from_secs(3);
const SIGNAL_CYCLE: Duration = Duration::from_secs(5);
const POLL_START: Duration = Duration::from_secs(15);
const POLL_MAX: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Key {
    pub repo: String,
    pub kind: String,
    pub id: u64,
    pub until: String,
}

impl Key {
    pub fn snapshot(&self) -> Snapshot {
        let mut doc = BTreeMap::from([
            ("repo".into(), Value::String(self.repo.clone())),
            (self.kind.clone(), Value::Unsigned(self.id)),
            ("until".into(), Value::String(self.until.clone())),
            ("outcome".into(), Value::String("timeout".into())),
            ("state".into(), Value::String("unknown".into())),
            ("checks_state".into(), Value::String("unknown".into())),
            ("head_sha".into(), Value::Null),
            ("mergeable".into(), Value::Null),
            ("conclusion".into(), Value::Null),
            ("failing_checks".into(), Value::Array(Vec::new())),
        ]);
        if self.until.is_empty() {
            decisive::normalize(self, &mut doc, "timeout");
        }
        doc
    }
}

pub(crate) type Snapshot = BTreeMap<String, Value>;

struct Signal {
    http: Client,
    token_file: Option<PathBuf>,
}

impl Signal {
    fn new(token_file: Option<PathBuf>) -> io::Result<Self> {
        Ok(Self {
            http: Client::new(http::Limits {
                connect_timeout: READINESS,
                total_timeout: SIGNAL_CYCLE,
                read_timeout: SIGNAL_CYCLE,
                max_redirects: 0,
                ..http::Limits::default()
            })?,
            token_file,
        })
    }

    async fn wait(&self, key: &Key, origin: &str, deadline: Instant) -> Option<Snapshot> {
        let raw = std::fs::read_to_string(self.token_file.as_ref()?).ok()?;
        let token = raw.trim();
        if token.is_empty() || token.len() > 256 || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        let readiness = READINESS.min(deadline.saturating_duration_since(Instant::now()));
        let health = format!("{origin}/v1/wait/healthz");
        let response = async_engine::timeout(
            readiness,
            Box::pin(self.http.execute(Request::get(&health))),
        )
        .await
        .ok()?
        .ok()?;
        if response.status() != 200 {
            return None;
        }
        loop {
            let cycle_start = Instant::now();
            let cycle = SIGNAL_CYCLE.min(deadline.saturating_duration_since(cycle_start));
            let seconds = cycle.as_secs().min(SIGNAL_CYCLE.as_secs() - 1);
            if seconds == 0 {
                return None;
            }
            let mut url = format!(
                "{origin}/v1/wait?repo={}&{}={}&timeout={seconds}",
                key.repo, key.kind, key.id
            );
            if !key.until.is_empty() {
                url.push_str("&until=");
                url.push_str(&key.until);
            }
            let doc = async_engine::timeout(cycle, Box::pin(self.poll(key, &url, token)))
                .await
                .ok()
                .flatten()?;
            if string(doc.get("outcome")) != Some("timeout") {
                return Some(doc);
            }
            // A known pending state can continue accelerating. Pace a server
            // that sends its pending response before the long poll completes.
            let next = cycle_start + Duration::from_secs(seconds);
            async_engine::sleep(next.saturating_duration_since(Instant::now())).await;
        }
    }

    async fn poll(&self, key: &Key, url: &str, token: &str) -> Option<Snapshot> {
        let (status, mut doc) = self.fetch(url, token).await?;
        if key.until.is_empty() && status == 400 {
            let (status, legacy) = self
                .fetch(&format!("{url}&until=checks_done"), token)
                .await?;
            if status != 200 {
                return None;
            }
            doc = legacy;
        } else if status != 200 {
            return None;
        }
        let outcome = string(doc.get("outcome"))?;
        if key.until.is_empty() {
            if decisive::status(Some(outcome)).is_some()
                && (outcome != "timeout" || doc.contains_key("terminal"))
            {
                let known = outcome.to_owned();
                decisive::normalize(key, &mut doc, &known);
            } else if matches!(outcome, "matched" | "failure" | "timeout") {
                decisive::from_snapshot(key, &mut doc);
            } else {
                return None;
            }
        } else {
            prioritize_failure(key, &mut doc);
            if !matches!(
                string(doc.get("outcome")),
                Some("matched" | "failure" | "timeout")
            ) {
                return None;
            }
        }
        if string(doc.get("outcome")) == Some("timeout") {
            let state = string(doc.get("state"))?;
            let known = if key.kind == "pr" {
                matches!(state, "open" | "closed" | "merged")
            } else {
                matches!(
                    state,
                    "queued" | "in_progress" | "completed" | "requested" | "waiting" | "pending"
                )
            };
            if !known {
                return None;
            }
        }
        Some(doc)
    }

    async fn fetch(&self, url: &str, token: &str) -> Option<(u16, Snapshot)> {
        let auth = format!("Bearer {token}");
        let response = self
            .http
            .execute(Request {
                headers: &[("Authorization", &auth)],
                ..Request::get(url)
            })
            .await
            .ok()?;
        let status = response.status();
        if status != 200 {
            return Some((status, Snapshot::new()));
        }
        let bytes = response.into_bytes().await.ok()?;
        let doc = json_codec::parse_object(&bytes).ok()?;
        Some((status, doc))
    }
}

// Only send the reader to an HTTPS origin or a local HTTP test server.
fn signal_origin(value: &str) -> Option<String> {
    let origin = value.trim().trim_end_matches('/');
    let (scheme, authority) = origin.split_once("://")?;
    let loopback = authority == "127.0.0.1"
        || authority.starts_with("127.0.0.1:")
        || authority == "[::1]"
        || authority.starts_with("[::1]:");
    if (scheme == "https" || (scheme == "http" && loopback))
        && !authority.is_empty()
        && authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
    {
        Some(origin.into())
    } else {
        None
    }
}

fn prioritize_failure(key: &Key, doc: &mut Snapshot) {
    let failing =
        matches!(doc.get("failing_checks"), Some(Value::Array(checks)) if !checks.is_empty());
    let unmerged = key.until == "merged" && string(doc.get("state")) == Some("closed");
    if failing || unmerged {
        doc.insert("outcome".into(), Value::String("failure".into()));
    }
}

pub(crate) fn string(value: Option<&Value>) -> Option<&str> {
    match value {
        Some(Value::String(s)) => Some(s),
        _ => None,
    }
}

type Sender = BroadcastSender<Arc<Snapshot>>;

#[derive(Clone, Eq, Hash, PartialEq)]
struct FlightKey {
    target: Key,
    origin: Option<String>,
    snapshot_only: bool,
}

pub(crate) struct Watches {
    signal: Signal,
    fallback: Fallback,
    flights: Mutex<HashMap<FlightKey, Sender>>,
    config_url: Option<String>,
    poll_start: Duration,
    slots: async_engine::Semaphore,
}

impl Watches {
    pub fn new(upstream: Arc<Upstream>) -> io::Result<Self> {
        let config = env::get_os_non_empty(EnvKey::XdgConfigHome)
            .map(PathBuf::from)
            .or_else(|| kernal_api::platform::host::home_dir().map(|home| home.join(".config")))
            .map(|path| path.join("ghd"));
        let token_file = env::get_os(EnvKey::GhdSignalTokenFile)
            .map(PathBuf::from)
            .or_else(|| config.as_ref().map(|path| path.join("signal-reader.token")));
        let config_url =
            config.and_then(|path| std::fs::read_to_string(path.join("signal-url")).ok());
        let mut watches = Self::with_signal(Signal::new(token_file)?, Fallback::new(upstream));
        watches.config_url = config_url;
        Ok(watches)
    }

    fn with_signal(signal: Signal, fallback: Fallback) -> Self {
        Self {
            signal,
            fallback,
            flights: Mutex::new(HashMap::new()),
            config_url: None,
            poll_start: POLL_START,
            // Reserve connections for short IPC calls.
            slots: async_engine::Semaphore::new(96),
        }
    }

    pub fn degraded(&self) -> u64 {
        self.fallback.degraded()
    }

    pub async fn route(self: &Arc<Self>, body: &[u8]) -> Response {
        let Ok(req) = WaitRequest::decode(body) else {
            return error(400, br#"{"error":"invalid_wait"}"#);
        };
        if !ghd_core::wait::valid(&req) {
            return error(400, br#"{"error":"invalid_wait"}"#);
        }
        let Some(_permit) = self.slots.try_acquire() else {
            return error(503, br#"{"error":"too_many_waits"}"#);
        };
        let key = Key {
            repo: format!("{}/{}", req.owner, req.repo).to_ascii_lowercase(),
            kind: req.kind,
            id: req.id,
            until: req.until,
        };
        let origin = req
            .signal_url
            .as_deref()
            .or(self.config_url.as_deref())
            .and_then(signal_origin);
        let doc = self.wait(key, req.timeout, origin).await;
        let outcome = string(doc.get("outcome"));
        let status = match outcome {
            Some("matched") => 200,
            Some("failure") => 409,
            Some("target_unavailable") => match doc.get("github_status") {
                Some(Value::Unsigned(403)) => 403,
                _ => 404,
            },
            Some("no_auth") => 412,
            _ => decisive::status(outcome).unwrap_or(408),
        };
        match json_codec::encode_map(doc.as_ref().clone(), Layout::Compact) {
            Ok(body) => Response::new(status, body).unwrap_or_default(),
            Err(_) => error(503, br#"{"error":"invalid_wait_response"}"#),
        }
    }

    #[expect(
        deprecated,
        reason = "the shared watch already uses the caller's deadline"
    )]
    async fn wait(
        self: &Arc<Self>,
        key: Key,
        timeout: u64,
        origin: Option<String>,
    ) -> Arc<Snapshot> {
        let snapshot_only = timeout == 0;
        let budget = if snapshot_only {
            SNAPSHOT_LIMIT
        } else {
            Duration::from_secs(timeout)
        };
        let deadline = Instant::now() + budget;
        let flight_key = FlightKey {
            target: key,
            origin,
            snapshot_only,
        };
        loop {
            let (mut receiver, owns_flight) = {
                let mut flights = self.flights.lock().await;
                if let Some(active) = flights.get(&flight_key) {
                    (active.subscribe(), false)
                } else {
                    let Ok((sender, receiver)) = async_engine::broadcast_channel(1) else {
                        return Arc::new(flight_key.target.snapshot());
                    };
                    flights.insert(flight_key.clone(), sender.clone());
                    let watches = Arc::clone(self);
                    let flight_key = flight_key.clone();
                    async_engine::launch(async move {
                        let doc = Box::pin(watches.resolve(
                            &flight_key.target,
                            deadline,
                            flight_key.origin.as_deref(),
                            flight_key.snapshot_only,
                        ))
                        .await;
                        let mut flights = watches.flights.lock().await;
                        flights.remove(&flight_key);
                        let _ = sender.send(Arc::new(doc));
                    })
                    .detach();
                    (receiver, true)
                }
            };
            let doc = if owns_flight {
                receiver.recv().await.ok()
            } else {
                let left = deadline.saturating_duration_since(Instant::now());
                async_engine::timeout(left, receiver.recv())
                    .await
                    .ok()
                    .and_then(Result::ok)
            };
            let Some(doc) = doc else {
                return Arc::new(flight_key.target.snapshot());
            };
            if owns_flight
                || snapshot_only
                || string(doc.get("outcome")) != Some("timeout")
                || Instant::now() >= deadline
            {
                return doc;
            }
        }
    }

    async fn resolve(
        &self,
        key: &Key,
        deadline: Instant,
        origin: Option<&str>,
        snapshot_only: bool,
    ) -> Snapshot {
        let initial = self.snapshot(key, deadline, true).await;
        let authorized = initial
            .as_ref()
            .is_ok_and(|doc| string(doc.get("outcome")) == Some("timeout"));
        let (latest, pause) = match initial {
            Ok(doc) => (doc, None),
            Err(pause) => (key.snapshot(), pause),
        };
        if snapshot_only || string(latest.get("outcome")) != Some("timeout") {
            return noted(latest, pause);
        }
        let sampled_at = Instant::now();
        if let Some(origin) = origin.filter(|_| authorized)
            && !self.fallback.reported_queue(key).await
        {
            let mut rest =
                Box::pin(self.poll_rest(key, deadline, (latest.clone(), pause), self.poll_start));
            let mut signal = Box::pin(self.signal.wait(key, origin, deadline));
            match kernal_api::biased_race!((rest.as_mut()), (signal.as_mut())).await {
                BiasedRace2::First(doc) | BiasedRace2::Second(Some(doc)) => return doc,
                BiasedRace2::Second(None) => self.fallback.signal_fallback(),
            }
            let delay = FRESH_FOR.saturating_sub(sampled_at.elapsed());
            return self.poll_rest(key, deadline, (latest, pause), delay).await;
        }
        self.poll_rest(key, deadline, (latest, pause), self.poll_start)
            .await
    }

    /// One snapshot, or why there is none when ghd held the read back.
    async fn snapshot(
        &self,
        key: &Key,
        deadline: Instant,
        initial: bool,
    ) -> Result<Snapshot, Option<Pause>> {
        let limit = deadline
            .saturating_duration_since(Instant::now())
            .min(SNAPSHOT_LIMIT);
        match async_engine::timeout(limit, Box::pin(self.fallback.snapshot(key, initial))).await {
            Ok(Ok(doc)) => Ok(doc),
            Ok(Err(SnapshotError::Paused(pause))) => Err(Some(pause)),
            Ok(Err(err)) => err.response(key).ok_or(None),
            Err(_) => Err(None),
        }
    }

    async fn poll_rest(
        &self,
        key: &Key,
        deadline: Instant,
        (mut latest, mut pause): (Snapshot, Option<Pause>),
        first_delay: Duration,
    ) -> Snapshot {
        let mut next = Instant::now() + first_delay;
        let mut interval = if first_delay == self.poll_start {
            (self.poll_start * 2).min(POLL_MAX)
        } else {
            self.poll_start
        };
        while next < deadline {
            async_engine::sleep(next.saturating_duration_since(Instant::now())).await;
            if Instant::now() >= deadline {
                break;
            }
            match self.snapshot(key, deadline, false).await {
                Ok(doc) if string(doc.get("outcome")) != Some("timeout") => return doc,
                Ok(doc) => (latest, pause) = (doc, None),
                Err(why) => pause = why,
            }
            next = Instant::now() + interval;
            interval = (interval * 2).min(POLL_MAX);
        }
        async_engine::sleep(deadline.saturating_duration_since(Instant::now())).await;
        noted(latest, pause)
    }
}

fn noted(mut doc: Snapshot, pause: Option<Pause>) -> Snapshot {
    if let Some(pause) = pause {
        pause.note(&mut doc);
    }
    doc
}

fn error(status: u16, body: &[u8]) -> Response {
    Response::new(status, body.to_vec()).unwrap_or_default()
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
