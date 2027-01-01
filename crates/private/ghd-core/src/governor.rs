//! Budget floors and provider cooldowns, evaluated against an explicit clock.

use crate::json_codec::{self, ObjectReader};
use prost::Message;
use std::{collections::BTreeMap, io, time::UNIX_EPOCH};

#[derive(Clone, PartialEq, Message)]
pub struct Budget {
    #[prost(uint64, tag = "1")]
    pub remaining: u64,
    #[prost(uint64, tag = "2")]
    pub reset: u64,
    /// Newest operation ID issued when a dispatch last settled this bucket.
    #[prost(uint64, tag = "3")]
    pub settled: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct State {
    #[prost(btree_map = "string, message", tag = "1")]
    pub buckets: BTreeMap<String, Budget>,
    #[prost(uint64, tag = "2")]
    pub blocked_until: u64,
    #[prost(uint32, tag = "3")]
    pub failures: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    Cooldown(u64),
    Budget(u64),
}
impl std::error::Error for Refusal {}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cooldown(until) => {
                write!(f, "provider cooldown until epoch {until}; retry later")
            }
            Self::Budget(until) => write!(
                f,
                "provider budget reserve until epoch {until}; retry later"
            ),
        }
    }
}

pub fn header<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then(|| value.trim()))
}

fn number(headers: &str, name: &str) -> Option<u64> {
    header(headers, name).and_then(|value| value.parse().ok())
}

pub fn rest_category(endpoint: &str) -> &'static str {
    let path = endpoint
        .trim_start_matches('/')
        .split('?')
        .next()
        .unwrap_or_default();
    if path == "search/code" {
        "code_search"
    } else if path.starts_with("search/") {
        "search"
    } else {
        "core"
    }
}

/// The bucket a porcelain read spends. A command that mixes APIs, or whose API
/// is not known here, is `unknown` and is charged to no bucket.
pub fn porcelain_category(args: &[String]) -> &'static str {
    let mut words = args.iter().map(String::as_str);
    match (
        words.next().unwrap_or_default(),
        words.next().unwrap_or_default(),
    ) {
        ("api", endpoint) => rest_category(endpoint),
        ("pr", "list" | "view" | "status" | "checks")
        | ("issue", "list" | "view" | "status")
        | ("repo", "list" | "view")
        | ("label" | "gist" | "org", "list")
        | ("project", _) => "graphql",
        ("run" | "workflow" | "cache" | "secret" | "variable", _) | ("pr", "diff") => "core",
        ("search", "code") => "code_search",
        ("search", _) => "search",
        _ => "unknown",
    }
}

/// Whether an exhausted bucket stops a category. An unknown read can only
/// spend the two general buckets, so a narrow one never stops it.
fn governs(bucket: &str, category: &str) -> bool {
    bucket == category || category == "unknown" && matches!(bucket, "core" | "graphql")
}

fn graphql_limited(body: &[u8]) -> bool {
    let Ok(top_map) = json_codec::parse_object(body) else {
        return false;
    };
    let top = ObjectReader::from_map(&top_map);
    let Some(errors) = top.array("errors") else {
        return false;
    };
    errors.iter().any(|error| {
        let Some(error) = ObjectReader::from_value(error) else {
            return false;
        };
        if error.str("type") == Some("RATE_LIMITED") {
            return true;
        }
        if error
            .object("extensions")
            .is_some_and(|extensions| extensions.str("code") == Some("RATE_LIMITED"))
        {
            return true;
        }
        let Some(message) = error.str("message") else {
            return false;
        };
        let message = message.to_ascii_lowercase();
        message.contains("api rate limit exceeded") || message.contains("secondary rate limit")
    })
}

impl State {
    pub fn validate(&self) -> io::Result<()> {
        if self.buckets.len() > 16
            || self.failures > 32
            || self.buckets.keys().any(|key| {
                key.is_empty()
                    || key.len() > 32
                    || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid governor state",
            ));
        }
        Ok(())
    }

    pub fn admit(
        &self,
        category: &str,
        essential: bool,
        reserve: u64,
        now: u64,
    ) -> Result<(), Refusal> {
        if self.blocked_until > now {
            return Err(Refusal::Cooldown(self.blocked_until));
        }
        for (name, budget) in &self.buckets {
            if governs(name, category)
                && budget.reset > now
                && (budget.remaining == 0 || !essential && budget.remaining <= reserve)
            {
                return Err(Refusal::Budget(budget.reset));
            }
        }
        Ok(())
    }

    pub fn observe_budget(&mut self, name: &str, remaining: u64, reset: u64) {
        if !name.is_empty()
            && name.len() <= 32
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && (self.buckets.contains_key(name) || self.buckets.len() < 16)
            && self.buckets.get(name).is_none_or(|old| reset >= old.reset)
        {
            let settled = self.buckets.get(name).map_or(0, |old| old.settled);
            self.buckets.insert(
                name.into(),
                Budget {
                    remaining,
                    reset,
                    settled,
                },
            );
        }
    }

    /// A whole `rate_limit` answer: what GitHub itself counted, free of charge.
    /// `outstanding` counts the dispatches it may not include yet.
    ///
    /// It replaces the local estimate, which can only drift down within a
    /// window, unless another dispatch settled the bucket after `started`.
    pub fn measure(&mut self, body: &[u8], started: u64, outstanding: impl Fn(&str) -> u64) {
        let Ok(top_map) = json_codec::parse_object(body) else {
            return;
        };
        let Some(resources) = ObjectReader::from_map(&top_map).object("resources") else {
            return;
        };
        for (name, value) in resources.raw().iter().take(16) {
            let Some(value) = ObjectReader::from_value(value) else {
                continue;
            };
            let (Some(remaining), Some(reset)) = (value.u64("remaining"), value.u64("reset"))
            else {
                continue;
            };
            let remaining = remaining.saturating_sub(outstanding(name));
            match self.buckets.get_mut(name) {
                Some(budget) if budget.settled < started => {
                    budget.remaining = remaining;
                    budget.reset = reset;
                }
                Some(budget) if budget.reset == reset => {
                    budget.remaining = budget.remaining.min(remaining);
                }
                _ => self.observe_budget(name, remaining, reset),
            }
        }
    }

    /// Records provider measurements, never an inferred per-command point cost.
    pub fn observe(&mut self, status: u16, headers: &str, body: &[u8], now: u64) -> bool {
        let remaining = number(headers, "x-ratelimit-remaining");
        let reset = number(headers, "x-ratelimit-reset");
        let retry = header(headers, "retry-after");
        if let (Some(name), Some(remaining), Some(reset)) =
            (header(headers, "x-ratelimit-resource"), remaining, reset)
        {
            self.observe_budget(name, remaining, reset);
        }
        let limited = status == 429
            || status == 200 && graphql_limited(body)
            || status == 403 && (retry.is_some() || remaining == Some(0));
        if limited {
            self.failures = self.failures.saturating_add(1).min(32);
            let delay = 60_u64
                .saturating_mul(1_u64 << (self.failures - 1).min(6))
                .min(3600);
            let hinted = retry
                .and_then(|retry| {
                    retry
                        .parse::<u64>()
                        .ok()
                        .map(|seconds| now.saturating_add(seconds.max(1)))
                        .or_else(|| {
                            httpdate::parse_http_date(retry)
                                .ok()?
                                .duration_since(UNIX_EPOCH)
                                .ok()
                                .map(|value| value.as_secs())
                        })
                })
                .filter(|until| *until > now);
            let reset = if remaining == Some(0) {
                reset.filter(|reset| *reset > now)
            } else {
                None
            };
            let until = match (hinted, reset) {
                (Some(retry), Some(reset)) => retry.max(reset),
                (Some(until), None) | (None, Some(until)) => until,
                (None, None) => now.saturating_add(delay),
            };
            self.blocked_until = self.blocked_until.max(until);
        } else if (200..400).contains(&status) {
            self.failures = 0;
        }
        limited
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn floors_reset_and_essential_calls_preserve_the_reserve() {
        let mut state = State::default();
        state.observe(
            200,
            "X-RateLimit-Resource: core\nX-RateLimit-Remaining: 100\nX-RateLimit-Reset: 200",
            b"{}",
            100,
        );
        assert_eq!(
            state.admit("core", false, 100, 100),
            Err(Refusal::Budget(200))
        );
        assert!(state.admit("core", true, 100, 100).is_ok());
        assert!(state.admit("graphql", false, 100, 100).is_ok());
        assert!(state.admit("core", false, 100, 200).is_ok());
        state.buckets.get_mut("core").expect("bucket").remaining = 0;
        assert!(state.admit("core", true, 100, 100).is_err());
    }
    #[test]
    fn an_unknown_read_is_stopped_only_by_a_bucket_it_can_spend() {
        let mut state = State::default();
        for narrow in ["search", "code_search", "integration_manifest"] {
            state.observe_budget(narrow, 0, 200);
        }
        assert!(state.admit("unknown", false, 0, 100).is_ok());
        assert!(state.admit("search", true, 0, 100).is_err());
        state.observe_budget("graphql", 0, 200);
        assert_eq!(
            state.admit("unknown", false, 0, 100),
            Err(Refusal::Budget(200))
        );
        assert!(state.admit("core", false, 0, 100).is_ok());
    }

    #[test]
    fn porcelain_reads_name_the_bucket_they_spend() {
        for (words, bucket) in [
            (["pr", "view"], "graphql"),
            (["pr", "diff"], "core"),
            (["run", "list"], "core"),
            (["search", "code"], "code_search"),
            (["search", "issues"], "search"),
            (["api", "/search/issues?q=x"], "search"),
            (["release", "view"], "unknown"),
            (["ruleset", "check"], "unknown"),
        ] {
            assert_eq!(porcelain_category(&words.map(String::from)), bucket);
        }
        assert_eq!(porcelain_category(&[]), "unknown");
    }

    #[test]
    fn throttling_differs_from_authorization_denial_and_honors_retry_dates() {
        let mut state = State::default();
        assert!(!state.observe(403, "", b"permission denied", 100));
        assert!(state.admit("core", false, 100, 100).is_ok());
        assert!(state.observe(429, "Retry-After: 120", b"{}", 100));
        assert_eq!(state.blocked_until, 220);
        assert!(state.admit("graphql", true, 0, 219).is_err());
        assert!(state.admit("graphql", true, 0, 220).is_ok());
        let mut state = State::default();
        assert!(state.observe(
            403,
            "Retry-After: Thu, 01 Jan 1970 00:05:00 GMT",
            b"{}",
            100
        ));
        assert_eq!(state.blocked_until, 300);
    }
    #[test]
    fn http_200_graphql_errors_and_depleted_403s_create_durable_cooldown_state() {
        let mut state = State::default();
        assert!(state.observe(
            200,
            "",
            br#"{"data":null,"errors":[{"type":"RATE_LIMITED","message":"no budget"}]}"#,
            100
        ));
        assert_eq!(state.blocked_until, 160);
        let restored = State::decode(state.encode_to_vec().as_slice()).expect("restart");
        restored.validate().expect("bounded");
        assert!(restored.admit("core", true, 0, 159).is_err());
        let mut state = State::default();
        assert!(state.observe(
            403,
            "X-RateLimit-Remaining: 0\nX-RateLimit-Reset: 500",
            b"{}",
            100
        ));
        assert_eq!(state.blocked_until, 500);
    }

    #[test]
    fn delayed_measurements_cannot_roll_back_a_newer_bucket_window() {
        let mut state = State::default();
        state.observe_budget("core", 100, 300);
        state.observe_budget("core", 0, 200);
        assert_eq!(state.buckets["core"].reset, 300);
        assert_eq!(state.buckets["core"].remaining, 100);
        assert_eq!(rest_category("/search/code?q=abc"), "code_search");
        assert_eq!(rest_category("search/issues?q=abc"), "search");
    }
}
