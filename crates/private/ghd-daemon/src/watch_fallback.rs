//! Low-priority, conditional GitHub reads for degraded watches.

use crate::decisive;
use crate::upstream::Upstream;
use crate::watch::{Key, string};
use kernal_api::async_engine::{self, Mutex};
use kernal_api::json::{self, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const POLL_INTERVAL: Duration = Duration::from_secs(300);
const CORE_FLOOR: i64 = 300;
type Object = BTreeMap<String, Value>;

#[derive(Default)]
struct Entry {
    attempted: Option<Instant>,
    etag: Option<String>,
    last: Option<Arc<Object>>,
    valid: bool,
}

type Slot = Arc<Mutex<Entry>>;

pub(crate) struct Fallback {
    upstream: Arc<Upstream>,
    cache: Mutex<HashMap<String, (Instant, Slot)>>,
    degraded: AtomicU64,
    reads: async_engine::Semaphore,
}

impl Fallback {
    pub fn new(upstream: Arc<Upstream>) -> Self {
        Self {
            upstream,
            cache: Mutex::default(),
            degraded: AtomicU64::new(0),
            reads: async_engine::Semaphore::new(4),
        }
    }

    pub fn degraded(&self) -> u64 {
        self.degraded.load(Ordering::Relaxed)
    }

    pub async fn wait(&self, key: &Key, deadline: Instant) -> Object {
        self.degraded.fetch_add(1, Ordering::Relaxed);
        eprintln!("ghd wait degraded=signal_unreachable");
        let mut latest = key.snapshot();
        loop {
            // Permit one bounded immediate snapshot even for --timeout 0.
            if let Ok(Some(doc)) =
                async_engine::timeout(Duration::from_secs(8), Box::pin(self.snapshot(key))).await
            {
                let terminal = string(doc.get("outcome")) != Some("timeout");
                latest = doc;
                if terminal {
                    return latest;
                }
            }
            let next = (Instant::now() + POLL_INTERVAL).min(deadline);
            async_engine::sleep(next.saturating_duration_since(Instant::now())).await;
            if next == deadline {
                return latest;
            }
        }
    }

    fn budget_available(&self) -> bool {
        let counters = &self.upstream.counters;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let reset = counters.core_reset.load(Ordering::Relaxed);
        reset <= now as i64 || counters.core_remaining.load(Ordering::Relaxed) >= CORE_FLOOR
    }

    async fn get(&self, path: String) -> Option<Arc<Object>> {
        let slot = {
            let mut cache = self.cache.lock().await;
            let now = Instant::now();
            if cache.len() >= 1024 {
                cache.retain(|_, (used, slot)| {
                    used.elapsed() < POLL_INTERVAL || Arc::strong_count(slot) > 1
                });
                if cache.len() >= 1024 && !cache.contains_key(&path) {
                    return None;
                }
            }
            let (used, slot) = cache
                .entry(path.clone())
                .or_insert_with(|| (now, Slot::default()));
            *used = now;
            Arc::clone(slot)
        };
        let mut entry = slot.lock().await;
        if entry
            .attempted
            .is_some_and(|at| at.elapsed() < POLL_INTERVAL)
        {
            return entry.valid.then(|| entry.last.clone()).flatten();
        }
        let _permit = self.reads.acquire().await;
        if !self.budget_available() {
            return None;
        }
        entry.attempted = Some(Instant::now());
        entry.valid = false;
        let (status, etag, body) = self
            .upstream
            .conditional_get(&path, entry.etag.as_deref())
            .await
            .ok()?;
        if status == 200 {
            let Value::Object(doc) = json::parse(&body).ok()? else {
                return None;
            };
            entry.last = Some(Arc::new(doc));
            entry.etag = etag;
        } else if status != 304 {
            return None;
        }
        entry.valid = true;
        entry.last.clone()
    }

    async fn snapshot(&self, key: &Key) -> Option<Object> {
        let mut doc = key.snapshot();
        let api = format!("/repos/{}", key.repo);
        let (state, outcome) = if key.kind == "run" {
            let run = self.get(format!("{api}/actions/runs/{}", key.id)).await?;
            copy(&mut doc, "head_sha", run.get("head_sha"));
            copy(&mut doc, "conclusion", run.get("conclusion"));
            let state = string(run.get("status"))?;
            let outcome = match (state, string(run.get("conclusion"))) {
                ("completed", Some("success" | "neutral" | "skipped")) => "matched",
                ("completed", _) => "failure",
                _ => "timeout",
            };
            (state.to_owned(), outcome)
        } else {
            let pr = self.get(format!("{api}/pulls/{}", key.id)).await?;
            let head = object(pr.get("head")).and_then(|head| head.get("sha"));
            copy(&mut doc, "head_sha", head);
            copy(&mut doc, "mergeable", pr.get("mergeable"));
            let state = if matches!(pr.get("merged"), Some(Value::Bool(true))) {
                "merged"
            } else {
                string(pr.get("state"))?
            };
            let outcome = match (key.until.as_str(), state) {
                ("merged", "closed") => "failure",
                ("merged" | "closed", "merged") | ("closed", "closed") => "matched",
                ("checks_done", _) | ("", "open") => {
                    self.checks(&api, head, state, &mut doc, key.until.is_empty())
                        .await
                }
                _ => "timeout",
            };
            (state.to_owned(), outcome)
        };
        doc.insert("state".into(), Value::String(state));
        doc.insert("outcome".into(), Value::String(outcome.into()));
        if key.until.is_empty() {
            decisive::from_snapshot(key, &mut doc);
        }
        Some(doc)
    }

    async fn checks(
        &self,
        api: &str,
        head: Option<&Value>,
        state: &str,
        doc: &mut Object,
        decisive: bool,
    ) -> &'static str {
        let unresolved = if state == "closed" {
            "failure"
        } else {
            "timeout"
        };
        let Some(sha) =
            string(head).filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            return unresolved;
        };
        let (checks, statuses) = async_engine::join(
            Box::pin(self.inventory(format!("{api}/commits/{sha}/check-runs"), "check_runs")),
            Box::pin(self.inventory(format!("{api}/commits/{sha}/status"), "statuses")),
        )
        .await;
        let (Some(checks), Some(statuses)) = (checks, statuses) else {
            return unresolved;
        };
        let mut failed = Vec::new();
        let check_pending = checks
            .iter()
            .any(|c| string(c.get("status")) != Some("completed"));
        let status_pending = statuses
            .iter()
            .any(|s| string(s.get("state")) == Some("pending"));
        failed.extend(checks.iter().filter_map(|c| failed_check(c, decisive)));
        failed.extend(statuses.iter().filter_map(|s| failed_status(s, decisive)));
        let pending = check_pending
            || status_pending
            || (decisive && checks.is_empty() && statuses.is_empty());
        let outcome = match (failed.is_empty(), pending) {
            (false, _) => "failure",
            (true, false) => "matched",
            (true, true) => unresolved,
        };
        doc.insert("failing_checks".into(), Value::Array(failed));
        let checks_state = if pending { "pending" } else { "completed" };
        doc.insert("checks_state".into(), Value::String(checks_state.into()));
        if !pending {
            let conclusion = if outcome == "matched" {
                "success"
            } else {
                "failure"
            };
            doc.insert("conclusion".into(), Value::String(conclusion.into()));
        }
        outcome
    }

    async fn inventory(&self, path: String, member: &str) -> Option<Vec<Object>> {
        let mut inventory = Vec::new();
        for page in 1.. {
            let doc = self.get(format!("{path}?per_page=100&page={page}")).await?;
            let Some(Value::Array(items)) = doc.get(member) else {
                return None;
            };
            inventory.extend(items.iter().filter_map(|v| object(Some(v)).cloned()));
            if items.len() < 100 || number(doc.get("total_count")) == Some(inventory.len() as u64) {
                return Some(inventory);
            }
        }
        None
    }
}

fn object(value: Option<&Value>) -> Option<&Object> {
    match value {
        Some(Value::Object(doc)) => Some(doc),
        _ => None,
    }
}

fn number(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Unsigned(n) => Some(*n),
        Value::Signed(n) => (*n).try_into().ok(),
        _ => None,
    }
}

fn copy(doc: &mut Object, name: &str, value: Option<&Value>) {
    if let Some(value) = value {
        doc.insert(name.into(), value.clone());
    }
}

fn failed_check(check: &Object, decisive: bool) -> Option<Value> {
    let failed = string(check.get("status")) == Some("completed")
        && !matches!(
            string(check.get("conclusion"))?,
            "success" | "neutral" | "skipped"
        );
    failed.then(|| {
        check_failure(
            check.get("name"),
            check.get("id"),
            decisive
                .then(|| string(check.get("details_url")).or_else(|| string(check.get("html_url"))))
                .flatten(),
        )
    })
}

fn failed_status(status: &Object, decisive: bool) -> Option<Value> {
    matches!(string(status.get("state")), Some("error" | "failure")).then(|| {
        check_failure(
            status.get("context"),
            None,
            decisive.then(|| string(status.get("target_url"))).flatten(),
        )
    })
}

fn check_failure(name: Option<&Value>, check: Option<&Value>, url: Option<&str>) -> Value {
    let mut doc = Object::from([
        ("name".into(), name.cloned().unwrap_or(Value::Null)),
        ("job_id".into(), Value::Null),
        ("check_id".into(), check.cloned().unwrap_or(Value::Null)),
    ]);
    if let Some(url) = url {
        doc.insert("url".into(), Value::String(url.into()));
    }
    Value::Object(doc)
}
