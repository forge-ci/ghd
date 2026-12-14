//! Daemon-owned flights against Signal's webhook-backed wait endpoint.

use crate::decisive;
use crate::upstream::Upstream;
use crate::watch_fallback::Fallback;
use ghd_core::proto::WaitRequest;
use kernal_api::async_engine::{self, BroadcastSender, Mutex};
use kernal_api::http::{self, Client, Request};
use kernal_api::http_server::Response;
use kernal_api::json::{self, Layout, Value};
use prost::Message;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const LEGACY_INTERVAL: Duration = Duration::from_secs(5);
const SIGNAL_URL: &str = "https://signal.forge-ci.com/v1/wait";

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Key {
    pub repo: String,
    pub kind: String,
    pub id: u64,
    pub until: String,
}

impl Key {
    pub fn snapshot(&self) -> BTreeMap<String, Value> {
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
    url: String,
    token_file: Option<PathBuf>,
}

impl Signal {
    fn new(url: String, token_file: Option<PathBuf>) -> io::Result<Self> {
        Ok(Self {
            http: Client::new(http::Limits {
                connect_timeout: Duration::from_secs(4),
                total_timeout: Duration::from_secs(1820),
                read_timeout: Duration::from_secs(1820),
                ..http::Limits::default()
            })?,
            url,
            token_file,
        })
    }

    async fn wait(&self, key: &Key, timeout: u64) -> Option<Snapshot> {
        let deadline = Instant::now() + Duration::from_secs(timeout);
        // Keep the HTTP state machine out of the daemon worker's stack frame.
        let (status, mut doc) = Box::pin(self.fetch(key, &key.until, timeout)).await?;
        if key.until.is_empty() && status == 400 {
            return Box::pin(self.legacy_wait(key, deadline)).await;
        }
        if status != 200 {
            return None;
        }
        let outcome = string(doc.get("outcome"))?;
        if key.until.is_empty() && matches!(doc.get("terminal"), Some(Value::Bool(_))) {
            decisive::status(Some(outcome))?;
            let outcome = outcome.to_owned();
            decisive::normalize(key, &mut doc, &outcome);
        } else if matches!(outcome, "matched" | "timeout" | "failure") {
            if key.until.is_empty() {
                decisive::from_snapshot(key, &mut doc);
                if string(doc.get("outcome")) == Some("timeout") && Instant::now() < deadline {
                    return Box::pin(self.legacy_wait(key, deadline)).await;
                }
            } else {
                prioritize_failure(key, &mut doc);
            }
        } else {
            return None;
        }
        Some(doc)
    }

    async fn legacy_wait(&self, key: &Key, deadline: Instant) -> Option<Snapshot> {
        loop {
            let (status, mut doc) = Box::pin(self.fetch(key, "checks_done", 0)).await?;
            if status != 200
                || !matches!(
                    string(doc.get("outcome")),
                    Some("matched" | "failure" | "timeout")
                )
            {
                return None;
            }
            decisive::from_snapshot(key, &mut doc);
            if string(doc.get("outcome")) != Some("timeout") || Instant::now() >= deadline {
                return Some(doc);
            }
            async_engine::sleep(
                LEGACY_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
            )
            .await;
            if Instant::now() >= deadline {
                return Some(doc);
            }
        }
    }

    async fn fetch(&self, key: &Key, until: &str, timeout: u64) -> Option<(u16, Snapshot)> {
        let raw = std::fs::read_to_string(self.token_file.as_ref()?).ok()?;
        let token = raw.trim();
        if token.is_empty() || token.len() > 256 || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        let mut url = format!(
            "{}?repo={}&{}={}&timeout={timeout}",
            self.url, key.repo, key.kind, key.id
        );
        if !until.is_empty() {
            url.push_str("&until=");
            url.push_str(until);
        }
        let auth = format!("Bearer {token}");
        let response = async_engine::timeout(
            Duration::from_secs(timeout + 8),
            Box::pin(self.http.execute(Request {
                headers: &[("Authorization", &auth)],
                ..Request::get(&url)
            })),
        )
        .await
        .ok()?
        .ok()?;
        let status = response.status();
        if status != 200 {
            return Some((status, Snapshot::new()));
        }
        let bytes = async_engine::timeout(Duration::from_secs(2), Box::pin(response.into_bytes()))
            .await
            .ok()?
            .ok()?;
        let Value::Object(doc) = json::parse(&bytes).ok()? else {
            return None;
        };
        Some((status, doc))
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

struct Flight {
    sender: Sender,
    deadline: Instant,
}

pub(crate) struct Watches {
    signal: Signal,
    fallback: Fallback,
    flights: Mutex<HashMap<Key, Flight>>,
    slots: async_engine::Semaphore,
}

impl Watches {
    pub fn new(upstream: Arc<Upstream>) -> io::Result<Self> {
        let token_file = std::env::var_os("GHD_SIGNAL_TOKEN_FILE")
            .map(PathBuf::from)
            .or_else(|| {
                kernal_api::platform::host::home_dir()
                    .map(|home| home.join(".config/ghd/signal-reader.token"))
            });
        Ok(Self::with_signal(
            Signal::new(SIGNAL_URL.into(), token_file)?,
            Fallback::new(upstream),
        ))
    }

    fn with_signal(signal: Signal, fallback: Fallback) -> Self {
        Self {
            signal,
            fallback,
            flights: Mutex::new(HashMap::new()),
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
        let decisive = key.until.is_empty();
        let doc = self.wait(key, req.timeout).await;
        let outcome = string(doc.get("outcome"));
        let status = if decisive {
            decisive::status(outcome).unwrap_or(408)
        } else {
            match outcome {
                Some("matched") => 200,
                Some("failure") => 409,
                _ => 408,
            }
        };
        match json::encode(&Value::Object(doc.as_ref().clone()), Layout::Compact) {
            Ok(body) => Response::new(status, body).unwrap_or_default(),
            Err(_) => error(503, br#"{"error":"invalid_wait_response"}"#),
        }
    }

    async fn wait(self: &Arc<Self>, key: Key, timeout: u64) -> Arc<Snapshot> {
        let deadline = Instant::now() + Duration::from_secs(timeout);
        let mut remaining = timeout;
        loop {
            let (mut receiver, delivery_grace) = {
                let mut flights = self.flights.lock().await;
                if let Some(active) = flights.get(&key) {
                    (active.sender.subscribe(), active.deadline <= deadline)
                } else {
                    let Ok((sender, receiver)) = async_engine::broadcast_channel(1) else {
                        return Arc::new(key.snapshot());
                    };
                    flights.insert(
                        key.clone(),
                        Flight {
                            sender: sender.clone(),
                            deadline,
                        },
                    );
                    let watches = Arc::clone(self);
                    let key = key.clone();
                    async_engine::launch(
                        async move { watches.resolve(key, remaining, sender).await },
                    )
                    .detach();
                    (receiver, true)
                }
            };
            // A shorter caller sharing a longer flight keeps its own deadline.
            // The caller who starts the flight allows time for Signal's first
            // snapshot and for the final response to travel back.
            let mut limit = deadline.saturating_duration_since(Instant::now());
            if delivery_grace {
                limit += Duration::from_secs(12);
            }
            let Ok(Ok(doc)) = async_engine::timeout(limit, receiver.recv()).await else {
                return Arc::new(key.snapshot());
            };
            remaining = deadline.saturating_duration_since(Instant::now()).as_secs();
            if string(doc.get("outcome")) != Some("timeout") || remaining == 0 {
                return doc;
            }
        }
    }

    async fn resolve(&self, key: Key, timeout: u64, done: Sender) {
        let deadline = Instant::now() + Duration::from_secs(timeout);
        let doc = match Box::pin(self.signal.wait(&key, timeout)).await {
            Some(doc) => doc,
            // Keep the HTTP and fallback state machines out of the spawned flight's stack frame.
            None => Box::pin(self.fallback.wait(&key, deadline)).await,
        };
        let mut flights = self.flights.lock().await;
        flights.remove(&key);
        let _ = done.send(Arc::new(doc));
    }
}

fn error(status: u16, body: &[u8]) -> Response {
    Response::new(status, body.to_vec()).unwrap_or_default()
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
