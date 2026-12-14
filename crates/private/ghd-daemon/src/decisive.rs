//! Signal's decisive PR outcomes and their compatibility with older snapshots.

use crate::watch::{Key, Snapshot, string};
use kernal_api::json::Value;

pub(crate) fn status(outcome: Option<&str>) -> Option<u16> {
    match outcome? {
        "merged" | "checks_passed" => Some(200),
        "queued" => Some(202),
        "check_failed" | "dequeued" | "closed" => Some(409),
        "timeout" => Some(408),
        _ => None,
    }
}

pub(crate) fn normalize(key: &Key, doc: &mut Snapshot, outcome: &str) {
    doc.insert("outcome".into(), Value::String(outcome.into()));
    doc.insert(
        "terminal".into(),
        Value::Bool(!matches!(outcome, "queued" | "timeout")),
    );
    for field in ["until", "checks_state", "mergeable"] {
        doc.remove(field);
    }
    if let Some(Value::Array(checks)) = doc.get_mut("failing_checks") {
        for check in checks {
            if let Value::Object(fields) = check
                && string(fields.get("url")).is_none_or(str::is_empty)
            {
                fields.insert(
                    "url".into(),
                    Value::String(format!(
                        "https://github.com/{}/pull/{}/checks",
                        key.repo, key.id
                    )),
                );
            }
        }
    }
}

/// Translate the observable states in a legacy checks_done snapshot. The old
/// endpoint has no queue events or required-check policy in its response.
pub(crate) fn from_snapshot(key: &Key, doc: &mut Snapshot) {
    let failing =
        matches!(doc.get("failing_checks"), Some(Value::Array(checks)) if !checks.is_empty());
    let checks_passed = string(doc.get("checks_state")) == Some("completed")
        && string(doc.get("conclusion")) == Some("success")
        && string(doc.get("outcome")) == Some("matched");
    let outcome = match string(doc.get("state")) {
        Some("merged") => "merged",
        Some("closed") => "closed",
        Some("open") if failing => "check_failed",
        Some("open") if checks_passed => "checks_passed",
        _ => "timeout",
    };
    normalize(key, doc, outcome);
}
