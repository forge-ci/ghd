//! Authorized, conditional GitHub snapshots for waits.

use crate::decisive;
use crate::upstream::Upstream;
use crate::watch::{Key, string};
use ghd_core::governor::Refusal;
use kernal_api::async_engine::{self, Mutex};
use kernal_api::json::{self, Value};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const SNAPSHOT_LIMIT: Duration = Duration::from_secs(8);
pub(crate) const FRESH_FOR: Duration = Duration::from_secs(2);
const CACHE_RETENTION: Duration = Duration::from_secs(300);
const CORE_FLOOR: i64 = 300;
type Object = BTreeMap<String, Value>;

#[derive(Default)]
struct Entry {
    requested: Option<Instant>,
    attempted: Option<Instant>,
    etag: Option<String>,
    last: Option<Arc<Object>>,
    error: Option<SnapshotError>,
}

struct Read {
    doc: Arc<Object>,
    at: Instant,
}

impl Entry {
    fn read(&self, at: Instant) -> Result<Read, SnapshotError> {
        match (self.error, &self.last) {
            (Some(error), _) => Err(error),
            (None, Some(doc)) => Ok(Read {
                doc: Arc::clone(doc),
                at,
            }),
            (None, None) => Err(SnapshotError::Unavailable),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SnapshotError {
    Missing,
    Forbidden,
    NoAuth,
    /// ghd stopped asking on purpose, to keep or respect a GitHub limit.
    Paused(Pause),
    Unavailable,
}

#[derive(Clone, Copy)]
pub(crate) struct Pause {
    reason: &'static str,
    until: u64,
}

impl Pause {
    /// Say in the wait's answer that it stopped polling, and when to retry.
    pub fn note(self, doc: &mut Object) {
        doc.insert("reason".into(), Value::String(self.reason.into()));
        let left = self.until.saturating_sub(now()).max(1);
        doc.insert("retry_after_seconds".into(), Value::Unsigned(left));
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

impl SnapshotError {
    /// The governor's refusals say when reads resume; other errors do not.
    fn from_dispatch(error: &io::Error) -> Self {
        let refusal = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<Refusal>());
        match refusal {
            Some(Refusal::Cooldown(until)) => Self::Paused(Pause {
                reason: "github_cooldown",
                until: *until,
            }),
            Some(Refusal::Budget(until)) => Self::Paused(Pause {
                reason: "github_budget_low",
                until: *until,
            }),
            None => Self::Unavailable,
        }
    }

    pub fn response(self, key: &Key) -> Option<Object> {
        let (outcome, reason, status) = match self {
            Self::Missing => ("target_unavailable", "github_not_found", 404),
            Self::Forbidden => ("target_unavailable", "github_forbidden", 403),
            Self::NoAuth => ("no_auth", "github_auth_required", 401),
            Self::Paused(_) | Self::Unavailable => return None,
        };
        let mut doc = key.snapshot();
        doc.insert("outcome".into(), Value::String(outcome.into()));
        doc.insert("reason".into(), Value::String(reason.into()));
        doc.insert("terminal".into(), Value::Bool(true));
        doc.insert("github_status".into(), Value::Unsigned(status));
        Some(doc)
    }
}

type Slot = Arc<Mutex<Entry>>;

pub(crate) struct Fallback {
    upstream: Arc<Upstream>,
    cache: Mutex<HashMap<String, (Instant, Slot)>>,
    reported_queues: Mutex<HashMap<(String, u64), (u64, Instant)>>,
    degraded: AtomicU64,
    reads: async_engine::Semaphore,
}

impl Fallback {
    pub fn new(upstream: Arc<Upstream>) -> Self {
        Self {
            upstream,
            cache: Mutex::default(),
            reported_queues: Mutex::default(),
            degraded: AtomicU64::new(0),
            reads: async_engine::Semaphore::new(4),
        }
    }

    #[cfg(test)]
    pub(crate) fn revalidations(&self) -> u64 {
        self.upstream.counters.sentinel_304.load(Ordering::Relaxed)
    }

    pub fn degraded(&self) -> u64 {
        self.degraded.load(Ordering::Relaxed)
    }

    pub fn signal_fallback(&self) {
        self.degraded.fetch_add(1, Ordering::Relaxed);
    }

    /// Polling leaves the last units of the REST budget to other commands.
    fn budget_pause(&self) -> Option<Pause> {
        let counters = &self.upstream.counters;
        let until = u64::try_from(counters.core_reset.load(Ordering::Relaxed)).unwrap_or(0);
        let low = counters.core_remaining.load(Ordering::Relaxed) < CORE_FLOOR;
        (low && until > now()).then_some(Pause {
            reason: "github_budget_low",
            until,
        })
    }

    /// Whether the answer GitHub just gave was a rate limit.
    async fn throttled(&self) -> Option<SnapshotError> {
        let error = SnapshotError::from_dispatch(&self.upstream.held_back().await?);
        matches!(error, SnapshotError::Paused(_)).then_some(error)
    }

    #[expect(
        deprecated,
        reason = "the outer watch deadline bounds cache and request waits"
    )]
    async fn read(
        &self,
        path: String,
        initial_target: bool,
        since: Option<Instant>,
    ) -> Result<Read, SnapshotError> {
        use SnapshotError::Unavailable;
        let slot = {
            let mut cache = self.cache.lock().await;
            let now = Instant::now();
            if cache.len() >= 1024 {
                cache.retain(|_, (used, slot)| {
                    used.elapsed() < CACHE_RETENTION || Arc::strong_count(slot) > 1
                });
                if cache.len() >= 1024 && !cache.contains_key(&path) {
                    return Err(Unavailable);
                }
            }
            let (used, slot) = cache
                .entry(path.clone())
                .or_insert_with(|| (now, Slot::default()));
            *used = now;
            Arc::clone(slot)
        };
        let mut entry = slot.lock().await;
        let recent = entry.attempted.filter(|at| at.elapsed() < FRESH_FOR);
        if let Some(at) = recent
            && since.is_none_or(|since| entry.requested.is_some_and(|sent| sent >= since))
        {
            return entry.read(at);
        }
        let _permit = self.reads.acquire().await;
        // The first target read always checks the caller's access.
        if !initial_target && let Some(pause) = self.budget_pause() {
            return Err(SnapshotError::Paused(pause));
        }
        entry.attempted = None;
        entry.requested = Some(Instant::now());
        let response = self
            .upstream
            .conditional_get(&path, entry.etag.as_deref())
            .await;
        let at = Instant::now();
        entry.attempted = Some(at);
        entry.error = Some(Unavailable);
        let (status, etag, body) = match response {
            Ok(answer) => answer,
            Err(error) => {
                let error = SnapshotError::from_dispatch(&error);
                entry.error = Some(error);
                return Err(error);
            }
        };
        entry.error = match status {
            200 => {
                let Ok(value) = json::parse(&body) else {
                    return Err(Unavailable);
                };
                let doc = match value {
                    Value::Object(doc) => doc,
                    Value::Array(items) => Object::from([("items".into(), Value::Array(items))]),
                    _ => return Err(Unavailable),
                };
                entry.last = Some(Arc::new(doc));
                entry.etag = etag;
                None
            }
            304 => None,
            401 => Some(SnapshotError::NoAuth),
            // GitHub also answers 403 when it throttles, which is not a refusal.
            403 => self.throttled().await.or(Some(SnapshotError::Forbidden)),
            429 => self.throttled().await.or(Some(Unavailable)),
            404 => Some(SnapshotError::Missing),
            _ => Some(Unavailable),
        };
        entry.read(at)
    }

    async fn get(&self, path: String, initial_target: bool) -> Result<Arc<Object>, SnapshotError> {
        let read = self.read(path, initial_target, None).await?;
        Ok(read.doc)
    }

    pub async fn snapshot(&self, key: &Key, initial: bool) -> Result<Object, SnapshotError> {
        let mut doc = key.snapshot();
        let api = format!("/repos/{}", key.repo);
        let (state, outcome) = if key.kind == "run" {
            let run = self
                .get(format!("{api}/actions/runs/{}", key.id), initial)
                .await?;
            copy(&mut doc, "head_sha", run.get("head_sha"));
            copy(&mut doc, "conclusion", run.get("conclusion"));
            let state = string(run.get("status")).ok_or(SnapshotError::Unavailable)?;
            let outcome = match (state, string(run.get("conclusion"))) {
                ("completed", Some("success" | "neutral" | "skipped")) => "matched",
                ("completed", _) => "failure",
                _ => "timeout",
            };
            (state.to_owned(), outcome)
        } else {
            let pr = self.get(format!("{api}/pulls/{}", key.id), initial).await?;
            let head = object(pr.get("head")).and_then(|head| head.get("sha"));
            copy(&mut doc, "head_sha", head);
            copy(&mut doc, "mergeable", pr.get("mergeable"));
            let state = if matches!(pr.get("merged"), Some(Value::Bool(true))) {
                "merged"
            } else {
                string(pr.get("state")).ok_or(SnapshotError::Unavailable)?
            };
            let outcome = match (key.until.as_str(), state) {
                ("", "merged") => "merged",
                ("", "closed") => "closed",
                ("merged", "closed") => "failure",
                ("merged" | "closed", "merged") | ("closed", "closed") => "matched",
                ("checks_done", _) => self.checks(&api, head, state, None, &mut doc).await?,
                ("", "open") => self.decisive_pr(key, &api, head, &pr, &mut doc).await?,
                _ => "timeout",
            };
            (state.to_owned(), outcome)
        };
        doc.insert("state".into(), Value::String(state));
        if key.until.is_empty() {
            decisive::normalize(key, &mut doc, outcome);
        } else {
            doc.insert("outcome".into(), Value::String(outcome.into()));
        }
        Ok(doc)
    }

    async fn decisive_pr(
        &self,
        key: &Key,
        api: &str,
        head: Option<&Value>,
        pr: &Object,
        doc: &mut Object,
    ) -> Result<&'static str, SnapshotError> {
        let (timeline, checks) = async_engine::join(
            Box::pin(self.inventory(format!("{api}/issues/{}/timeline", key.id), "items")),
            Box::pin(self.checks(api, head, "open", Some(pr), doc)),
        )
        .await;
        let timeline = timeline?;
        let queue = queue_outcome(&timeline);
        if matches!(queue, Some(QueueEvent::Removed)) {
            doc.insert(
                "reason".into(),
                Value::String("removed_from_merge_queue".into()),
            );
            return Ok("dequeued");
        }
        let checks = checks?;
        Ok(match checks {
            "failure" => "check_failed",
            _ => match queue {
                Some(QueueEvent::Added(id)) if self.report_queue(key, id).await => "queued",
                Some(_) => "timeout",
                None if checks == "matched" => "checks_passed",
                None => "timeout",
            },
        })
    }

    #[expect(deprecated, reason = "queue admission is recorded atomically")]
    async fn report_queue(&self, key: &Key, id: Option<u64>) -> bool {
        let Some(id) = id else {
            return true;
        };
        let mut reported = self.reported_queues.lock().await;
        if reported.len() >= 1024 {
            reported.retain(|_, (_, seen)| seen.elapsed() < CACHE_RETENTION);
        }
        let target = (key.repo.clone(), key.id);
        if reported.len() >= 1024 && !reported.contains_key(&target) {
            return true;
        }
        reported
            .insert(target, (id, Instant::now()))
            .is_none_or(|(previous, _)| previous != id)
    }

    #[expect(
        deprecated,
        reason = "queue admission uses the same lock as report_queue"
    )]
    pub async fn reported_queue(&self, key: &Key) -> bool {
        key.until.is_empty()
            && self
                .reported_queues
                .lock()
                .await
                .get(&(key.repo.clone(), key.id))
                .is_some_and(|(_, seen)| seen.elapsed() < CACHE_RETENTION)
    }

    async fn checks(
        &self,
        api: &str,
        head: Option<&Value>,
        state: &str,
        pr: Option<&Object>,
        doc: &mut Object,
    ) -> Result<&'static str, SnapshotError> {
        let unresolved = if state == "closed" {
            "failure"
        } else {
            "timeout"
        };
        let Some(sha) =
            string(head).filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            return Ok(unresolved);
        };
        // GitHub registers a job only once its `needs` finished, so the check
        // list is complete only when it was read after every run had finished.
        // Check suites cannot tell: an installed app that never reports leaves
        // its suite queued forever.
        let runs = format!("{api}/actions/runs?head_sha={sha}");
        let (runs, runs_read) = self.inventory_since(runs, "workflow_runs", None).await?;
        let running = runs
            .iter()
            .any(|run| string(run.get("status")) != Some("completed"));
        let since = Some(runs_read);
        let checks = format!("{api}/commits/{sha}/check-runs");
        let statuses = format!("{api}/commits/{sha}/status");
        let (checks, statuses) = async_engine::join(
            Box::pin(self.inventory_since(checks, "check_runs", since)),
            Box::pin(self.inventory_since(statuses, "statuses", since)),
        )
        .await;
        let ((checks, _), (statuses, _)) = (checks?, statuses?);
        let mut failed = Vec::new();
        let check_pending = checks
            .iter()
            .any(|c| string(c.get("status")) != Some("completed"));
        let status_pending = statuses
            .iter()
            .any(|s| string(s.get("state")) == Some("pending"));
        failed.extend(
            checks
                .iter()
                .filter_map(|check| failed_check(check, pr.is_some())),
        );
        failed.extend(
            statuses
                .iter()
                .filter_map(|status| failed_status(status, pr.is_some())),
        );
        let unregistered = checks.is_empty() && statuses.is_empty();
        let pending = running || unregistered || check_pending || status_pending;
        let outcome = if !failed.is_empty() {
            "failure"
        } else if pending {
            unresolved
        } else if let Some(pr) = pr {
            if self.required_passed(api, pr, &checks, &statuses).await? {
                "matched"
            } else {
                unresolved
            }
        } else {
            "matched"
        };
        doc.insert("failing_checks".into(), Value::Array(failed));
        let checks_state = if pending { "pending" } else { "completed" };
        doc.insert("checks_state".into(), Value::String(checks_state.into()));
        if matches!(outcome, "matched" | "failure") {
            let conclusion = if outcome == "matched" {
                "success"
            } else {
                "failure"
            };
            doc.insert("conclusion".into(), Value::String(conclusion.into()));
        }
        Ok(outcome)
    }

    async fn required_passed(
        &self,
        api: &str,
        pr: &Object,
        checks: &[Object],
        statuses: &[Object],
    ) -> Result<bool, SnapshotError> {
        if matches!(pr.get("draft"), Some(Value::Bool(true))) {
            return Ok(false);
        }
        if matches!(
            string(pr.get("mergeable_state")),
            Some("clean" | "unstable")
        ) {
            return Ok(true);
        }
        let Some(base) = object(pr.get("base")).and_then(|base| string(base.get("ref"))) else {
            return Ok(false);
        };
        let branch = encode_segment(base);
        let (classic, rules) = async_engine::join(
            Box::pin(self.get(format!("{api}/branches/{branch}"), false)),
            Box::pin(self.inventory(format!("{api}/rules/branches/{branch}"), "items")),
        )
        .await;
        let (classic, rules) = match (classic, rules) {
            (Ok(classic), Ok(rules)) => (classic, rules),
            (Err(paused @ SnapshotError::Paused(_)), _)
            | (_, Err(paused @ SnapshotError::Paused(_))) => return Err(paused),
            _ => return Ok(false),
        };
        let classic = object(classic.get("protection"))
            .and_then(|protection| object(protection.get("required_status_checks")));
        let contexts = classic.map_or(&[][..], |policy| array(policy.get("contexts")));
        let classic_checks = classic.map_or(&[][..], |policy| array(policy.get("checks")));
        let rule_checks = rules
            .iter()
            .filter(|rule| string(rule.get("type")) == Some("required_status_checks"))
            .filter_map(|rule| object(rule.get("parameters")))
            .flat_map(|parameters| array(parameters.get("required_status_checks")));
        let requirements: Vec<_> = classic_checks.iter().chain(rule_checks).collect();
        if requirements.is_empty() && contexts.is_empty() {
            return Ok(!rules
                .iter()
                .any(|rule| string(rule.get("type")) == Some("workflows")));
        }
        Ok(requirements.iter().all(|requirement| {
            let Some(requirement) = object(Some(requirement)) else {
                return false;
            };
            let Some(context) = string(requirement.get("context")) else {
                return false;
            };
            let app = number(
                requirement
                    .get("app_id")
                    .or_else(|| requirement.get("integration_id")),
            )
            .filter(|id| *id != 0);
            context_passed(context, app, checks, statuses)
        }) && contexts.iter().all(|context| {
            string(Some(context))
                .is_some_and(|context| context_passed(context, None, checks, statuses))
        }))
    }

    async fn inventory(&self, path: String, member: &str) -> Result<Vec<Object>, SnapshotError> {
        let (items, _) = self.inventory_since(path, member, None).await?;
        Ok(items)
    }

    /// Every item, and when the last page was read. Pages requested before
    /// `since` are read again even when they are still fresh.
    async fn inventory_since(
        &self,
        path: String,
        member: &str,
        since: Option<Instant>,
    ) -> Result<(Vec<Object>, Instant), SnapshotError> {
        let separator = if path.contains('?') { '&' } else { '?' };
        let mut inventory = Vec::new();
        for page in 1.. {
            let Read { doc, at } = self
                .read(
                    format!("{path}{separator}per_page=100&page={page}"),
                    false,
                    since,
                )
                .await?;
            let Some(Value::Array(items)) = doc.get(member) else {
                return Err(SnapshotError::Unavailable);
            };
            inventory.extend(items.iter().filter_map(|v| object(Some(v)).cloned()));
            if items.len() < 100 || number(doc.get("total_count")) == Some(inventory.len() as u64) {
                return Ok((inventory, at));
            }
        }
        Err(SnapshotError::Unavailable)
    }
}

enum QueueEvent {
    Added(Option<u64>),
    Removed,
}

// GitHub emits both removal after a merge and removal without merging.
// The caller checks the PR state before interpreting the timeline.
fn queue_outcome(events: &[Object]) -> Option<QueueEvent> {
    for event in events.iter().rev() {
        match string(event.get("event")) {
            Some("added_to_merge_queue") => {
                return Some(QueueEvent::Added(number(event.get("id"))));
            }
            Some("removed_from_merge_queue") => return Some(QueueEvent::Removed),
            Some("reopened" | "head_ref_force_pushed" | "base_ref_changed" | "committed") => break,
            _ => {}
        }
    }
    None
}

fn encode_segment(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn array(value: Option<&Value>) -> &[Value] {
    match value {
        Some(Value::Array(items)) => items,
        _ => &[],
    }
}

fn context_passed(context: &str, app: Option<u64>, checks: &[Object], statuses: &[Object]) -> bool {
    let observed_checks = checks.iter().filter(|check| {
        string(check.get("name")) == Some(context)
            && app.is_none_or(|id| {
                object(check.get("app")).and_then(|app| number(app.get("id"))) == Some(id)
            })
    });
    let observed_statuses = statuses
        .iter()
        .filter(|status| app.is_none() && string(status.get("context")) == Some(context));
    let mut observed = observed_checks
        .map(|check| {
            string(check.get("status")) == Some("completed")
                && matches!(
                    string(check.get("conclusion")),
                    Some("success" | "neutral" | "skipped")
                )
        })
        .chain(observed_statuses.map(|status| string(status.get("state")) == Some("success")));
    observed.next() == Some(true) && observed.all(|passed| passed)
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
                .then(|| check.get("details_url").or_else(|| check.get("html_url")))
                .flatten(),
        )
    })
}

fn failed_status(status: &Object, decisive: bool) -> Option<Value> {
    matches!(string(status.get("state")), Some("error" | "failure")).then(|| {
        check_failure(
            status.get("context"),
            None,
            status.get("target_url").filter(|_| decisive),
        )
    })
}

fn check_failure(name: Option<&Value>, check: Option<&Value>, url: Option<&Value>) -> Value {
    let mut failure = Object::from([
        ("name".into(), name.cloned().unwrap_or(Value::Null)),
        ("job_id".into(), Value::Null),
        ("check_id".into(), check.cloned().unwrap_or(Value::Null)),
    ]);
    copy(&mut failure, "url", url);
    Value::Object(failure)
}
