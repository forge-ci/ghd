//! Conservative offline replay: exact request hashes, never inferred resources.
use crate::json_codec::{self, ObjectReader, ObjectWriter, ToJsonValue};
use kernal_api::json::{self, Value};
use std::{
    fs::File,
    io::{self, Read, Write},
};
fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid schema-v1 ledger input")
}
pub fn redact(args: &[String]) -> Vec<String> {
    args.iter()
        .take(128)
        .map(|arg| match arg.as_str() {
            "--json" | "--repo" | "-R" | "--limit" | "--header" | "-H" | "--field" | "-F"
            | "--raw-field" | "-f" | "--input" | "--hostname" => arg.clone(),
            _ => "[redacted]".into(),
        })
        .collect()
}

#[derive(Clone, Debug)]
pub struct ReplayReport {
    pub schema: u64,
    pub network_free: bool,
    pub input_blake3: String,
    pub ttl_ms: u64,
    pub eligible_requests: u64,
    pub excluded_requests: u64,
    pub modeled_exact_key_hits: u64,
    pub modeled_logical_origin_reads: u64,
    pub observed_known_dispatches: u64,
    pub unknown_dispatch_records: u64,
    pub observed_total_dispatches: Option<u64>,
    pub provider_points_saved: Option<u64>,
    pub assumptions: String,
}

impl ToJsonValue for ReplayReport {
    fn to_json_value(&self) -> Value {
        ObjectWriter::new()
            .field_u64("schema", self.schema)
            .field_bool("network_free", self.network_free)
            .field_str("input_blake3", &self.input_blake3)
            .field_u64("ttl_ms", self.ttl_ms)
            .field_u64("eligible_requests", self.eligible_requests)
            .field_u64("excluded_requests", self.excluded_requests)
            .field_u64("modeled_exact_key_hits", self.modeled_exact_key_hits)
            .field_u64(
                "modeled_logical_origin_reads",
                self.modeled_logical_origin_reads,
            )
            .field_u64("observed_known_dispatches", self.observed_known_dispatches)
            .field_u64("unknown_dispatch_records", self.unknown_dispatch_records)
            .field_opt_u64("observed_total_dispatches", self.observed_total_dispatches)
            .field_opt_u64("provider_points_saved", self.provider_points_saved)
            .field_str("assumptions", &self.assumptions)
            .finish()
    }
}

pub fn replay(bytes: &[u8], ttl_ms: u64) -> io::Result<Value> {
    if bytes.len() > 16 * 1024 * 1024 || ttl_ms > 86400000 {
        return Err(invalid());
    }
    let doc_map = json_codec::parse_object(bytes).map_err(|_| invalid())?;
    let doc = ObjectReader::from_map(&doc_map);
    if doc.u64("schema").ok_or_else(invalid)? != 1 {
        return Err(invalid());
    }
    let entries = doc.array("entries").ok_or_else(invalid)?;
    if entries.len() > 4096 {
        return Err(invalid());
    }
    let mut cache = crate::retention::Cache::new(4096, 1024 * 1024);
    let (mut hits, mut eligible, mut observed, mut unknown, mut last) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    for entry in entries {
        let entry = ObjectReader::from_value(entry).ok_or_else(invalid)?;
        let at = entry.u64("at_ms").ok_or_else(invalid)?;
        if at < last {
            return Err(invalid());
        }
        last = at;
        let key = entry.str("key").ok_or_else(invalid)?;
        if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let source = entry.str("source").ok_or_else(invalid)?;
        if !matches!(
            source,
            "hit" | "miss" | "coalesced" | "304" | "refused" | "stale" | "write"
        ) {
            return Err(invalid());
        }
        match entry.get("upstream_dispatches") {
            Some(Value::Null) => unknown += 1,
            _ => {
                let dispatches = entry.u64("upstream_dispatches").ok_or_else(invalid)?;
                observed = observed.checked_add(dispatches).ok_or_else(invalid)?;
            }
        }
        let kind = entry.str("operation_kind").ok_or_else(invalid)?;
        let cache_eligible = entry.bool("cache_eligible").ok_or_else(invalid)?;
        if !matches!(kind, "read" | "write" | "unknown") || (cache_eligible && kind != "read") {
            return Err(invalid());
        }
        if kind != "read" {
            cache.clear();
        }
        if !cache_eligible || matches!(source, "refused" | "stale" | "write") {
            continue;
        }
        eligible += 1;
        if cache.get(key).is_some_and(|expires| at < *expires) {
            hits += 1;
        } else {
            cache.insert(key.to_owned(), at.saturating_add(ttl_ms), 128);
        }
    }
    let report = ReplayReport {
        schema: 1,
        network_free: true,
        input_blake3: kernal_api::hash::blake3_bytes(bytes).to_hex(),
        ttl_ms,
        eligible_requests: eligible,
        excluded_requests: entries.len() as u64 - eligible,
        modeled_exact_key_hits: hits,
        modeled_logical_origin_reads: eligible - hits,
        observed_known_dispatches: observed,
        unknown_dispatch_records: unknown,
        observed_total_dispatches: (unknown == 0).then_some(observed),
        provider_points_saved: None,
        assumptions: "Model only: exact request hashes; completion-time order; supplied fixed TTL; no resource sharing, origin policy, unrecorded write epochs or provider point model; recorded writes clear modeled retention; bounded exported window may omit prior work.".into(),
    };
    Ok(report.to_json_value())
}
pub fn run(args: &[&str]) -> io::Result<()> {
    let [path, "--ttl", ttl] = args else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "replay FILE --ttl MS",
        ));
    };
    let ttl = ttl.parse().map_err(|_| invalid())?;
    if !std::fs::metadata(path)?.is_file() {
        return Err(invalid());
    }
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    let result = replay(&bytes, ttl)?;
    io::stdout()
        .lock()
        .write_all(&json::encode(&result, json::Layout::Pretty).map_err(io::Error::other)?)?;
    println!();
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capture_redacts_headers_variables_tokens_and_body_file_inputs() {
        let args = [
            "api",
            "-H",
            "Authorization: token secret",
            "-f",
            "query=private",
            "--input",
            "@private.json",
            "--token=secret",
        ]
        .map(String::from);
        let capture = redact(&args).join(" ");
        for secret in ["secret", "private", "Authorization", "query="] {
            assert!(!capture.contains(secret));
        }
    }
    #[test]
    fn replay_rejects_unknown_sources_and_oversized_policy() {
        assert!(replay(br#"{"schema":1,"entries":[]}"#, 86400001).is_err());
        assert!(replay(br#"{"schema":2,"entries":[]}"#, 10).is_err());
        assert!(replay(b"not json", 0).is_err());
    }
    #[test]
    fn opaque_different_keys_never_invent_resource_sharing() {
        let row = |key: &str| {
            format!(
                r#"{{"at_ms":0,"key":"{key}","source":"miss","operation_kind":"read","cache_eligible":true,"upstream_dispatches":null}}"#
            )
        };
        let input = format!(
            r#"{{"schema":1,"entries":[{},{}]}}"#,
            row(&"a".repeat(64)),
            row(&"b".repeat(64))
        );
        let result = replay(input.as_bytes(), 1000).expect("model");
        let Value::Object(result) = result else {
            panic!("object");
        };
        assert_eq!(
            result.get("modeled_exact_key_hits"),
            Some(&Value::Unsigned(0))
        );
        assert_eq!(result.get("observed_total_dispatches"), Some(&Value::Null));
        assert_eq!(result.get("provider_points_saved"), Some(&Value::Null));
        assert!(replay(input.replace("miss", "invented").as_bytes(), 1000).is_err());
    }
}
