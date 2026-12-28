//! Repository snapshots share one documented GraphQL selection and schema.

use crate::env::{self, EnvKey};
use crate::json_codec::{self, ObjectReader, ObjectWriter, ToJsonValue};
use crate::{
    client, compat, identity,
    proto::{SnapshotRequest, SnapshotResponse},
    reads,
};
use kernal_api::json::{self, Layout, Value};
use prost::Message;
use std::io::{self, Write};

const QUERY: &str = r"query GhdSnapshotV1($owner:String!,$name:String!,$limit:Int!) {
 repository(owner:$owner,name:$name) {
  nameWithOwner isPrivate
  defaultBranchRef { name target { oid ... on Commit { ...GhdSnapshotCommit } } }
  pullRequests(first:$limit,states:OPEN,orderBy:{field:UPDATED_AT,direction:DESC}) {
   totalCount pageInfo { hasNextPage hasPreviousPage startCursor endCursor }
   nodes {
    number title state isDraft createdAt updatedAt mergeable mergeStateStatus reviewDecision
    headRefName headRefOid baseRefName baseRefOid additions deletions changedFiles
    files(first:100) { totalCount pageInfo { hasNextPage hasPreviousPage startCursor endCursor } nodes { path additions deletions } }
    reviews(last:100) { totalCount pageInfo { hasNextPage hasPreviousPage startCursor endCursor } nodes { state submittedAt author { login } commit { oid } } }
    commits(last:1) { totalCount pageInfo { hasNextPage hasPreviousPage startCursor endCursor } nodes { commit { ...GhdSnapshotCommit } } }
   }
  }
 }
}
fragment GhdSnapshotCommit on Commit {
 oid committedDate statusCheckRollup {
  state contexts(first:100) {
   pageInfo { hasNextPage hasPreviousPage startCursor endCursor }
   nodes {
    __typename
    ... on CheckRun { databaseId name status conclusion detailsUrl startedAt completedAt checkSuite { app { slug databaseId } workflowRun { databaseId event } } }
    ... on StatusContext { context state targetUrl }
   }
  }
 }
}";

#[derive(Clone, Debug)]
pub struct Spec {
    pub hostname: String,
    pub owner: String,
    pub repo: String,
    pub limit: u32,
    pub fresh: bool,
    pub allow_stale: bool,
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
fn malformed(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub fn parse(args: &[String], default_repo: Option<&str>, default_host: &str) -> io::Result<Spec> {
    let mut repo = None;
    let mut host = None;
    let mut limit = 100;
    let mut fresh = false;
    let mut allow_stale = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(a, b)| (a, Some(b)));
        match name {
            "--fresh" if inline.is_none() && !fresh => fresh = true,
            "--allow-stale" if inline.is_none() && !allow_stale => allow_stale = true,
            "-R" | "--repo" | "--hostname" | "--limit" => {
                let value = inline
                    .or_else(|| it.next().map(String::as_str))
                    .ok_or_else(|| invalid("snapshot option needs a value"))?;
                match name {
                    "--limit" => {
                        limit = value
                            .parse()
                            .map_err(|_| invalid("snapshot limit must be 1..100"))?
                    }
                    "--hostname" => {
                        if host.replace(value.to_owned()).is_some() {
                            return Err(invalid("repeated snapshot hostname"));
                        }
                    }
                    _ => {
                        if repo.replace(value.to_owned()).is_some() {
                            return Err(invalid("repeated snapshot repository"));
                        }
                    }
                }
            }
            _ => return Err(invalid("unsupported or repeated snapshot option")),
        }
    }
    let selector = repo
        .as_deref()
        .or(default_repo)
        .ok_or_else(|| invalid("snapshot needs -R owner/repo or GH_REPO"))?;
    let (bound, owner, repo) = identity::bound_repository(selector, host.as_deref())?;
    let hostname = bound.map_or_else(|| identity::hostname(default_host), Ok)?;
    let spec = Spec {
        hostname,
        owner: owner.to_ascii_lowercase(),
        repo: repo.to_ascii_lowercase(),
        limit,
        fresh,
        allow_stale,
    };
    spec.validate()?;
    Ok(spec)
}

impl Spec {
    pub fn validate(&self) -> io::Result<()> {
        let (host, owner, repo) = identity::repository(&format!("{}/{}", self.owner, self.repo))?;
        if host.is_some()
            || owner != self.owner
            || repo != self.repo
            || !(1..=100).contains(&self.limit)
        {
            return Err(invalid("invalid snapshot repository or limit"));
        }
        if self.fresh && self.allow_stale {
            return Err(invalid("--fresh and --allow-stale are mutually exclusive"));
        }
        identity::hostname(&self.hostname)?;
        Ok(())
    }
    pub fn args(&self) -> Vec<String> {
        vec![
            "api".into(),
            "graphql".into(),
            "--hostname".into(),
            self.hostname.clone(),
            "--method".into(),
            "POST".into(),
            "--include".into(),
            "--header".into(),
            "Cache-Control: no-cache".into(),
            "--header".into(),
            "Pragma: no-cache".into(),
            "-f".into(),
            format!(
                "query={}",
                QUERY.split_whitespace().collect::<Vec<_>>().join(" ")
            ),
            "-f".into(),
            format!("owner={}", self.owner),
            "-f".into(),
            format!("name={}", self.repo),
            "-F".into(),
            format!("limit={}", self.limit),
        ]
    }
}

pub fn request(spec: &Spec) -> io::Result<SnapshotResponse> {
    spec.validate()?;
    if reads::uncached_context() {
        return Err(invalid(
            "debug/terminal context cannot be used for structured snapshots",
        ));
    }
    let backend = reads::backend_request(
        &[],
        spec.hostname.clone(),
        format!("{}/{}", spec.owner, spec.repo),
        false,
    )?;
    let request = SnapshotRequest {
        backend: Some(backend),
        owner: spec.owner.clone(),
        repo: spec.repo.clone(),
        limit: spec.limit,
        fresh: spec.fresh,
        allow_stale: spec.allow_stale,
        version: 1,
    };
    let (status, body) = client::call_host(
        Some(&spec.hostname),
        "POST",
        "/v2/snapshot",
        &request.encode_to_vec(),
    )?;
    if status != 200 {
        return Err(io::Error::other(format!(
            "daemon HTTP {status}: snapshots unsupported or refused; restart after upgrading"
        )));
    }
    SnapshotResponse::decode(body.as_slice()).map_err(|_| malformed("invalid snapshot reply"))
}

pub fn run(args: &[String]) -> io::Result<()> {
    let spec = parse(
        args,
        env::get_opt(EnvKey::GhRepo).as_deref(),
        &env::get_opt(EnvKey::GhHost).unwrap_or_else(|| "github.com".into()),
    )?;
    let response = request(&spec)?;
    if !response.json.is_empty() {
        io::stdout().lock().write_all(&response.json)?;
    }
    if !response.error.is_empty() {
        writeln!(io::stderr().lock(), "ghd snapshot: {}", response.error)?;
    }
    if response.exit_code == 0 {
        Ok(())
    } else {
        Err(compat::exit_error(response.exit_code))
    }
}

fn object(value: &Value) -> io::Result<ObjectReader<'_>> {
    ObjectReader::from_value(value)
        .ok_or_else(|| malformed("snapshot object is missing or invalid"))
}
fn field<'a>(value: ObjectReader<'a>, name: &str) -> io::Result<&'a Value> {
    value
        .get(name)
        .ok_or_else(|| malformed("snapshot selection is incomplete"))
}
fn connection<'a>(
    value: ObjectReader<'a>,
    name: &str,
    truncated: &mut bool,
) -> io::Result<&'a [Value]> {
    let value = object(field(value, name)?)?;
    let nodes = value
        .array("nodes")
        .ok_or_else(|| malformed("invalid snapshot nodes"))?;
    let page = object(field(value, "pageInfo")?)?;
    for (flag, cursor) in [
        ("hasNextPage", "endCursor"),
        ("hasPreviousPage", "startCursor"),
    ] {
        let more = page
            .bool(flag)
            .ok_or_else(|| malformed("invalid snapshot pagination"))?;
        if more {
            *truncated = true;
            if !page.str(cursor).is_some_and(|v| !v.is_empty()) {
                return Err(malformed("truncated snapshot has no cursor"));
            }
        }
    }
    if value.get("totalCount").is_some() {
        let total = value
            .u64("totalCount")
            .ok_or_else(|| malformed("invalid snapshot totalCount"))?;
        if total > u64::try_from(nodes.len()).map_err(io::Error::other)? {
            *truncated = true;
        }
    }
    Ok(nodes)
}
fn commit(value: ObjectReader<'_>, truncated: &mut bool) -> io::Result<()> {
    if !value.str("oid").is_some_and(|v| !v.is_empty()) {
        return Err(malformed("snapshot commit has no oid"));
    }
    let rollup = field(value, "statusCheckRollup")?;
    if !matches!(rollup, Value::Null) {
        connection(object(rollup)?, "contexts", truncated)?;
    }
    Ok(())
}

/// Preserve raw GitHub fields and require pagination evidence before claiming completeness.
pub fn repository(body: &[u8], expected: &str) -> io::Result<(Value, bool)> {
    if let Some(error) = crate::graphql::response_error(body) {
        return Err(io::Error::other(error));
    }
    let top = json::parse(body).map_err(io::Error::other)?;
    let top = object(&top)?;
    if top
        .get("errors")
        .is_some_and(|errors| !matches!(errors, Value::Array(_)))
    {
        return Err(malformed("invalid GraphQL errors"));
    }
    let repo = field(object(field(top, "data")?)?, "repository")?.clone();
    let fields = object(&repo)?;
    if !fields
        .str("nameWithOwner")
        .is_some_and(|name| name.eq_ignore_ascii_case(expected))
    {
        return Err(malformed("snapshot repository does not match request"));
    }
    if fields.bool("isPrivate").is_none() {
        return Err(malformed("snapshot privacy field is missing"));
    }
    let mut truncated = false;
    let branch = field(fields, "defaultBranchRef")?;
    if !matches!(branch, Value::Null) {
        let branch = object(branch)?;
        if !branch.str("name").is_some_and(|name| !name.is_empty()) {
            return Err(malformed("default branch name is missing"));
        }
        commit(object(field(branch, "target")?)?, &mut truncated)?;
    }
    for pr in connection(fields, "pullRequests", &mut truncated)? {
        let pr = object(pr)?;
        if !pr.str("headRefOid").is_some_and(|value| !value.is_empty()) {
            return Err(malformed("snapshot PR head is missing"));
        }
        connection(pr, "reviews", &mut truncated)?;
        connection(pr, "files", &mut truncated)?;
        for node in connection(pr, "commits", &mut truncated)? {
            let head = object(field(object(node)?, "commit")?)?;
            commit(head, &mut truncated)?;
            if field(head, "oid")? != field(pr, "headRefOid")? {
                return Err(malformed("snapshot head and check commit disagree"));
            }
        }
    }
    Ok((repo, truncated))
}

#[derive(Clone, Debug)]
pub struct SnapshotFreshness {
    pub source: String,
    pub stale: bool,
    pub age_ms: Option<u64>,
    pub captured_at_ms: u64,
    pub reason: String,
}

impl ToJsonValue for SnapshotFreshness {
    fn to_json_value(&self) -> Value {
        ObjectWriter::new()
            .field_str("source", &self.source)
            .field_bool("stale", self.stale)
            .field_opt_u64("age_ms", self.age_ms)
            .field_u64("captured_at_ms", self.captured_at_ms)
            .field_str("reason", &self.reason)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct SnapshotEnvelope {
    pub schema: u64,
    pub repository: Value,
    pub freshness: SnapshotFreshness,
    pub truncated: bool,
}

impl ToJsonValue for SnapshotEnvelope {
    fn to_json_value(&self) -> Value {
        ObjectWriter::new()
            .field_u64("schema", self.schema)
            .field_value("repository", self.repository.clone())
            .field_struct("freshness", &self.freshness)
            .field_bool("truncated", self.truncated)
            .finish()
    }
}

pub fn envelope(
    repo: Value,
    source: &str,
    age_ms: Option<u64>,
    stale: bool,
    truncated: bool,
    captured_at_ms: u64,
    reason: &str,
) -> io::Result<Vec<u8>> {
    let doc = SnapshotEnvelope {
        schema: 1,
        repository: repo,
        freshness: SnapshotFreshness {
            source: source.into(),
            stale,
            age_ms,
            captured_at_ms,
            reason: reason.into(),
        },
        truncated,
    };
    let mut bytes = json_codec::encode_struct(&doc, Layout::Compact)?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn query_stays_read_only_compact_and_explicitly_revalidating() {
        let spec = parse(
            &["-R".into(), "github.com/O/R".into(), "--fresh".into()],
            None,
            "github.com",
        )
        .expect("spec");
        let args = spec.args();
        let query = args
            .iter()
            .find_map(|arg| arg.strip_prefix("query="))
            .expect("query");
        assert_eq!(
            crate::operation::classify(query, None).expect("query parses"),
            crate::operation::Operation::Read
        );
        assert!(
            !query.contains('\n'),
            "batch wrapper arguments remain a single line"
        );
        assert!(args.iter().any(|arg| arg == "Cache-Control: no-cache"));
        assert_eq!(spec.owner, "o");
        assert_eq!(spec.repo, "r");
        assert!(
            parse(
                &[
                    "-R".into(),
                    "o/r".into(),
                    "--fresh".into(),
                    "--allow-stale".into()
                ],
                None,
                "github.com"
            )
            .is_err()
        );
    }
    #[test]
    fn repository_binding_and_limits_fail_at_the_boundary() {
        for limit in ["0", "101", "invalid"] {
            assert!(
                parse(
                    &["-R".into(), "o/r".into(), "--limit".into(), limit.into()],
                    None,
                    "github.com"
                )
                .is_err()
            );
        }
        assert!(
            parse(
                &[
                    "-R".into(),
                    "enterprise.example/o/r".into(),
                    "--hostname".into(),
                    "github.com".into()
                ],
                None,
                "github.com"
            )
            .is_err()
        );
        assert!(parse(&[], None, "github.com").is_err());
    }
}
