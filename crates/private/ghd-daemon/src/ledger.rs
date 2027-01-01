//! Bounded payload-free request evidence; raw arguments are never retained.
use crate::{governance, server::State};
use ghd_core::refusal::Refused;
use ghd_core::{
    json_codec::{self, ObjectWriter, ToJsonValue},
    proto::GhReadRequest,
};
use kernal_api::{
    http_server::{Request, Response},
    json::{Layout, Value},
};
use prost::Message;
use std::{
    collections::{BTreeMap, VecDeque},
    io,
    sync::{Arc, Mutex},
    time::Instant,
};
const CAPACITY: usize = 256;
const LEDGER_SCOPE: &str = "Bounded daemon-managed request window; dispatches are logical managed operations, not exact provider requests/points; null means unknown.";

#[derive(Clone, Debug)]
pub(crate) struct LedgerEntry {
    at_ms: u64,
    latency_us: u64,
    response_bytes: u64,
    source: String,
    operation_kind: String,
    cache_eligible: bool,
    command: String,
    key: String,
    caller: String,
    args: Option<Vec<String>>,
    upstream_dispatches: Option<u64>,
}

impl ToJsonValue for LedgerEntry {
    fn to_json_value(&self) -> Value {
        ObjectWriter::new()
            .field_u64("at_ms", self.at_ms)
            .field_u64("latency_us", self.latency_us)
            .field_u64("response_bytes", self.response_bytes)
            .field_str("source", &self.source)
            .field_str("operation_kind", &self.operation_kind)
            .field_bool("cache_eligible", self.cache_eligible)
            .field_str("command", &self.command)
            .field_str("key", &self.key)
            .field_str("caller", &self.caller)
            .field_opt_strings("args", self.args.as_deref())
            .field_opt_u64("upstream_dispatches", self.upstream_dispatches)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CommandCounts(BTreeMap<String, u64>);

impl ToJsonValue for CommandCounts {
    fn to_json_value(&self) -> Value {
        let mut writer = ObjectWriter::new();
        for (key, value) in &self.0 {
            writer = writer.field_u64(key, *value);
        }
        writer.finish()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LedgerSummary {
    commands: BTreeMap<String, CommandCounts>,
    schema: u64,
    capacity: u64,
    dropped: u64,
    evictions: u64,
    scope: String,
}

impl ToJsonValue for LedgerSummary {
    fn to_json_value(&self) -> Value {
        ObjectWriter::new()
            .field_struct_map("commands", &self.commands)
            .field_u64("schema", self.schema)
            .field_u64("capacity", self.capacity)
            .field_u64("dropped", self.dropped)
            .field_u64("evictions", self.evictions)
            .field_str("scope", &self.scope)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LedgerDocument {
    summary: LedgerSummary,
    entries: Vec<LedgerEntry>,
}

impl ToJsonValue for LedgerDocument {
    fn to_json_value(&self) -> Value {
        ObjectWriter::new()
            .extend_from(self.summary.to_json_value())
            .field_array(
                "entries",
                self.entries
                    .iter()
                    .map(ToJsonValue::to_json_value)
                    .collect(),
            )
            .finish()
    }
}

#[derive(Default)]
struct Outcome {
    source: String,
    bytes: usize,
    waited: bool,
    unknown: bool,
    dispatches: Option<u64>,
    refusal: Option<Refused>,
}
kernal_api::task_local! { static CURRENT: Arc<Mutex<Outcome>> = LEDGER_STORAGE; }
pub(crate) struct Ledger {
    started: Instant,
    capture: bool,
    rows: Mutex<(VecDeque<LedgerEntry>, u64)>,
}
impl Ledger {
    pub(crate) fn new() -> io::Result<Self> {
        let capture = match ghd_core::config::value("GHD_LOG_ARGS")?.as_deref() {
            None | Some("0") => false,
            Some("1") => true,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "GHD_LOG_ARGS must be 0 or 1",
                ));
            }
        };
        Ok(Self {
            started: Instant::now(),
            capture,
            rows: Mutex::default(),
        })
    }
    pub(crate) fn summary(&self, evictions: u64) -> io::Result<LedgerSummary> {
        Ok(self.document(evictions)?.summary)
    }
    fn begin<'a>(&'a self, request: &Request, path: &str) -> Event<'a> {
        let backend = if path == "/v1/read/gh" {
            GhReadRequest::decode(request.body()).ok()
        } else {
            None
        };
        let args = backend.as_ref().map(|r| &r.args);
        let kind = operation_kind(path, request.body());
        let eligible = kind == "read"
            && !crate::policy::current().active()
            && match path {
                "/v2/snapshot" => ghd_core::proto::SnapshotRequest::decode(request.body())
                    .is_ok_and(|r| !r.fresh && !r.allow_stale),
                "/v1/read/gh" => backend.as_ref().is_some_and(|r| {
                    ghd_core::resource::prepare(&r.args, &r.hostname, Some(&r.default_repo))
                        .ok()
                        .flatten()
                        .is_some_and(|p| {
                            p.rest
                                .is_none_or(|rest| !rest.force_refresh && !rest.rate_limit)
                        })
                }),
                _ => true,
            };
        let command = match path {
            "/v1/pr/view" => "pr view".into(),
            "/v1/graphql" => "api graphql".into(),
            "/v2/snapshot" => "snapshot read".into(),
            _ => args
                .as_ref()
                .map_or_else(|| "unknown".into(), |args| label(args)),
        };
        Event {
            ledger: self,
            started: Instant::now(),
            outcome: Arc::default(),
            command,
            kind,
            eligible,
            key: kernal_api::hash::blake3_bytes(request.body()).to_hex(),
            caller: governance::caller(),
            args: if self.capture {
                args.map(|args| ghd_core::diagnostics::redact(args))
            } else {
                None
            },
        }
    }
    pub(crate) fn document(&self, evictions: u64) -> io::Result<LedgerDocument> {
        let rows = self
            .rows
            .lock()
            .map_err(|_| io::Error::other("ledger poisoned"))?;
        let mut commands: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
        for row in &rows.0 {
            let counts = commands.entry(row.command.clone()).or_default();
            for key in ["requests", row.source.as_str()] {
                let count = counts.entry(key.into()).or_insert(0);
                *count = count.saturating_add(1);
            }
        }
        let summary = LedgerSummary {
            commands: commands
                .into_iter()
                .map(|(k, v)| (k, CommandCounts(v)))
                .collect(),
            schema: 1,
            capacity: CAPACITY as u64,
            dropped: rows.1,
            evictions,
            scope: LEDGER_SCOPE.into(),
        };
        Ok(LedgerDocument {
            summary,
            entries: rows.0.iter().cloned().collect(),
        })
    }
}
fn operation_kind(path: &str, body: &[u8]) -> &'static str {
    if path != "/v1/graphql" {
        return "read";
    }
    let Ok(request) = ghd_core::proto::GraphqlRequest::decode(body) else {
        return "unknown";
    };
    match ghd_core::operation::classify(
        &request.query,
        (!request.operation_name.is_empty()).then_some(request.operation_name.as_str()),
    ) {
        Ok(ghd_core::operation::Operation::Read) => "read",
        Ok(ghd_core::operation::Operation::Write) => "write",
        Err(_) => "unknown",
    }
}
fn label(args: &[String]) -> String {
    match args
        .iter()
        .take(2)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [
            kind @ ("issue" | "pr" | "run"),
            action @ ("view" | "list" | "checks"),
        ] => format!("{kind} {action}"),
        ["api", "graphql"] => "api graphql".into(),
        ["api", _] => "api rest".into(),
        _ => "other read".into(),
    }
}
struct Event<'a> {
    ledger: &'a Ledger,
    started: Instant,
    outcome: Arc<Mutex<Outcome>>,
    command: String,
    kind: &'static str,
    eligible: bool,
    key: String,
    caller: String,
    args: Option<Vec<String>>,
}
impl Drop for Event<'_> {
    fn drop(&mut self) {
        let (Ok(outcome), Ok(mut rows)) = (self.outcome.lock(), self.ledger.rows.lock()) else {
            return;
        };
        let source = match outcome.source.as_str() {
            "fetched" if self.kind == "write" => "write",
            "fresh" | "shared" if outcome.waited => "coalesced",
            "fresh" | "shared" => "hit",
            "revalidated" => "304",
            "fetched" => "miss",
            "stale" => "stale",
            _ => "refused",
        };
        let dispatches = if outcome.unknown {
            None
        } else {
            outcome
                .dispatches
                .or_else(|| matches!(source, "hit" | "coalesced").then_some(0))
        };
        let to_u64 = |value: u128| u64::try_from(value).unwrap_or(u64::MAX);
        let row = LedgerEntry {
            at_ms: to_u64(self.ledger.started.elapsed().as_millis()),
            latency_us: to_u64(self.started.elapsed().as_micros()),
            response_bytes: to_u64(outcome.bytes as u128),
            source: source.into(),
            operation_kind: self.kind.into(),
            cache_eligible: self.eligible,
            command: self.command.clone(),
            key: self.key.clone(),
            caller: self.caller.clone(),
            args: self.args.clone(),
            upstream_dispatches: dispatches,
        };
        if rows.0.len() == CAPACITY {
            rows.0.pop_front();
            rows.1 = rows.1.saturating_add(1);
        }
        rows.0.push_back(row);
    }
}
pub(crate) fn answer(source: &str, bytes: usize, success: bool) {
    let _ = CURRENT.try_with(|outcome| {
        if let Ok(mut outcome) = outcome.lock() {
            outcome.source = if success { source } else { "refused" }.into();
            outcome.bytes = bytes;
        }
    });
}
pub(crate) fn waited() {
    let _ = CURRENT.try_with(|outcome| {
        if let Ok(mut outcome) = outcome.lock() {
            outcome.waited = true;
        }
    });
}
/// Note why this request could not be sent to GitHub.
pub(crate) fn refused(refusal: Refused) {
    let _ = CURRENT.try_with(|outcome| {
        if let Ok(mut outcome) = outcome.lock() {
            outcome.refusal = Some(refusal);
        }
    });
}
/// Run work that several requests share, and hand back its refusal for each.
pub(crate) async fn shared<T>(work: impl Future<Output = T>) -> (T, Option<Refused>) {
    let outcome = Arc::<Mutex<Outcome>>::default();
    let value = CURRENT.scope(Arc::clone(&outcome), work).await;
    let refusal = outcome.lock().ok().and_then(|outcome| outcome.refusal);
    (value, refusal)
}
/// Name the refusal in the reply, unless the request was answered anyway.
fn explained(response: Response, outcome: &Mutex<Outcome>) -> Response {
    let refusal = outcome.lock().ok().and_then(|outcome| {
        outcome
            .refusal
            .filter(|_| response.status() >= 400 || outcome.source == "refused")
    });
    match refusal {
        Some(refusal) => response
            .with_header(ghd_core::refusal::HEADER, &refusal.header())
            .unwrap_or_default(),
        None => response,
    }
}
pub(crate) struct Capture(Arc<Mutex<Outcome>>);
pub(crate) fn capture() -> Option<Capture> {
    CURRENT.try_with(|v| Capture(Arc::clone(v))).ok()
}
impl Capture {
    pub(crate) fn dispatched(&self) {
        if let Ok(mut value) = self.0.lock() {
            value.dispatches = Some(value.dispatches.unwrap_or(0).saturating_add(1));
        }
    }
}
pub(crate) fn unknown_dispatches() {
    let _ = CURRENT.try_with(|v| {
        if let Ok(mut v) = v.lock() {
            v.unknown = true;
        }
    });
}
pub(crate) async fn track(state: &State, request: &Request, path: &str) -> Response {
    let event = state.ledger.begin(request, path);
    let response = CURRENT
        .scope(Arc::clone(&event.outcome), async {
            match path {
                "/v1/pr/view" => crate::server::pr_view(state, request.body()).await,
                "/v1/graphql" => crate::server::graphql(state, request.body()).await,
                "/v1/read/gh" => crate::gh_reads::handle(state, request.body()).await,
                "/v2/snapshot" => crate::snapshots::handle(state, request.body()).await,
                _ => Response::default(),
            }
        })
        .await;
    explained(response, &event.outcome)
}
#[expect(
    deprecated,
    reason = "ledger report reads retained eviction count briefly under the in-memory lock"
)]
pub(crate) async fn report(state: &State, html: bool) -> Response {
    let evictions = state.retained.lock().await.evictions();
    let body = state
        .ledger
        .document(evictions)
        .and_then(|doc| json_codec::encode_struct(&doc, Layout::Pretty));
    match body {
        Ok(body) => {
            let body = if html {
                format!("<!doctype html><html><head><meta charset=utf-8><title>ghd diagnostics</title></head><body><h1>ghd request evidence</h1><p>Private read-only snapshot. Counts are managed logical dispatches; provider points and unknown work are not inferred.</p><pre>{}</pre></body></html>", escape(&String::from_utf8_lossy(&body))).into_bytes()
            } else {
                body
            };
            Response::new(200, body)
                .and_then(|r| {
                    r.with_header(
                        "content-type",
                        if html {
                            "text/html; charset=utf-8"
                        } else {
                            "application/json"
                        },
                    )
                })
                .and_then(|r| r.with_header("cache-control", "no-store"))
                .and_then(|r| {
                    r.with_header(
                        "content-security-policy",
                        "default-src 'none'; frame-ancestors 'none'",
                    )
                })
                .unwrap_or_default()
        }
        Err(_) => Response::default(),
    }
}
fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mutation_and_selected_mixed_operation_are_never_cache_eligible() {
        let mut request = ghd_core::proto::GraphqlRequest { query: "query Read { viewer { login } } mutation Write { clearLabelsFromLabelable(input:{labelableId:\"x\"}) { clientMutationId } }".into(), operation_name: "Write".into(), ..Default::default() };
        assert_eq!(
            operation_kind("/v1/graphql", &request.encode_to_vec()),
            "write"
        );
        request.operation_name = "Read".into();
        assert_eq!(
            operation_kind("/v1/graphql", &request.encode_to_vec()),
            "read"
        );
        request.operation_name.clear();
        assert_eq!(
            operation_kind("/v1/graphql", &request.encode_to_vec()),
            "unknown"
        );
    }
}
