//! `POST /v1/graphql`: `gh api graphql` through the daemon.
//!
//! Identical concurrent queries make one upstream call (one lock per
//! query+variables), and an answer is served `fresh` for the fresh window
//! (`GHD_FRESH_MS`, 2 s), which is what agents' re-check loops hit. A
//! mutation always goes upstream and empties the query cache, so no read
//! issued after a write sees a pre-write answer.

use ghd_core::json_codec::{self, ObjectWriter, ToJsonValue};
pub use ghd_core::operation::{Operation, classify};
use ghd_core::proto::GraphqlVariable;
use kernal_api::json::{Layout, Value};
use std::collections::BTreeMap;

struct GraphqlPayload<'a> {
    query: &'a str,
    operation_name: &'a str,
    variables: BTreeMap<String, Value>,
}

impl ToJsonValue for GraphqlPayload<'_> {
    fn to_json_value(&self) -> Value {
        let mut writer = ObjectWriter::new().field_str("query", self.query);
        if !self.operation_name.is_empty() {
            writer = writer.field_str("operationName", self.operation_name);
        }
        if !self.variables.is_empty() {
            writer = writer.field_value_map("variables", self.variables.clone());
        }
        writer.finish()
    }
}

/// The JSON request body GitHub's `/graphql` takes. Also the cache key:
/// the same query with the same variables encodes to the same bytes.
pub fn body(query: &str, variables: &[GraphqlVariable]) -> Result<Vec<u8>, String> {
    body_operation(query, variables, "")
}

pub fn body_operation(
    query: &str,
    variables: &[GraphqlVariable],
    operation_name: &str,
) -> Result<Vec<u8>, String> {
    let vars = variables
        .iter()
        .map(|v| (v.name.clone(), value(v)))
        .collect();
    let payload = GraphqlPayload {
        query,
        operation_name,
        variables: vars,
    };
    json_codec::encode_struct(&payload, Layout::Compact).map_err(|e| e.to_string())
}

/// gh's `-F` typing: `true`, `false`, `null` and integers are JSON
/// scalars; anything else (and every `-f`) is a string.
fn value(v: &GraphqlVariable) -> Value {
    if !v.typed {
        return Value::String(v.value.clone());
    }
    match v.value.as_str() {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "null" => Value::Null,
        other => other
            .parse::<i64>()
            .map_or_else(|_| Value::String(other.to_string()), Value::Signed),
    }
}

#[cfg(test)]
fn is_mutation(query: &str) -> bool {
    !matches!(classify(query, None), Ok(Operation::Read))
}

pub use ghd_core::graphql::response_error as errors;

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::json;

    fn var(name: &str, value: &str, typed: bool) -> GraphqlVariable {
        GraphqlVariable {
            name: name.into(),
            value: value.into(),
            typed,
        }
    }

    #[test]
    fn typed_fields_become_json_scalars_like_gh() {
        let b = body(
            "q",
            &[
                var("n", "3", true),
                var("s", "3", false),
                var("t", "true", true),
                var("z", "null", true),
                var("w", "word", true),
            ],
        )
        .expect("encodes");
        let v = json::parse(&b).expect("json");
        let Value::Object(top) = v else {
            panic!("object")
        };
        assert_eq!(top["query"], Value::String("q".into()));
        let Value::Object(vars) = &top["variables"] else {
            panic!("variables")
        };
        assert!(matches!(vars["n"], Value::Signed(3) | Value::Unsigned(3)));
        assert_eq!(vars["s"], Value::String("3".into()));
        assert_eq!(vars["t"], Value::Bool(true));
        assert_eq!(vars["z"], Value::Null);
        assert_eq!(vars["w"], Value::String("word".into()));
    }

    #[test]
    fn operation_name_is_part_of_the_cache_key_and_request_envelope() {
        let doc = "query A { x } mutation B { y }";
        let read = body_operation(doc, &[], "A").expect("read body");
        let write = body_operation(doc, &[], "B").expect("write body");
        assert_ne!(read, write);
        let Value::Object(read) = json::parse(&read).expect("JSON") else {
            panic!("object")
        };
        assert_eq!(read["operationName"], Value::String("A".into()));
        assert!(!read.contains_key("variables"));
    }

    #[test]
    fn no_variables_sends_no_variables_member() {
        let b = body("{viewer{login}}", &[]).expect("encodes");
        assert!(!String::from_utf8_lossy(&b).contains("variables"));
    }

    #[test]
    fn mutations_are_recognized_past_comments_and_whitespace() {
        assert!(is_mutation("mutation { x }"));
        assert!(is_mutation("  # note\n mutation M($id:ID!){ x }"));
        assert!(!is_mutation("query { mutationQueue }"));
        assert!(!is_mutation("{ repository { id } }"));
    }

    #[test]
    fn fragment_and_other_operations_cannot_hide_a_mutation() {
        // #8: GraphQL documents need parsing; a leading fragment is legal.
        assert!(is_mutation(
            "fragment UserFields on User { id } mutation Write { updateUser { ...UserFields } }"
        ));
        assert!(is_mutation(
            "query Read { viewer { login } } mutation Write { updateUser { id } }"
        ));
    }

    #[test]
    fn errors_are_reported_and_clean_bodies_are_not() {
        let msg = errors(br#"{"errors":[{"message":"API rate limit exceeded"}]}"#);
        assert_eq!(msg.as_deref(), Some("API rate limit exceeded"));
        assert_eq!(errors(br#"{"data":{"x":1}}"#), None);
    }
}
