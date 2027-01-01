//! Execute real gh with inherited streams and conservative write fencing.

use crate::env::{self, CommandEnvExt, EnvKey};
use crate::{coherence::Journal, platform};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Read,
    Write,
    Local,
}

/// Unknown commands may be aliases/extensions that mutate GitHub. Fence them
/// rather than assuming that a previously unseen action is a safe read.
pub fn classify(args: &[&str]) -> Kind {
    if args
        .first()
        .is_some_and(|a| matches!(*a, "auth" | "config" | "help"))
    {
        return Kind::Local;
    }
    match args {
        ["api", ..] if crate::rest::is_read_only(args) => Kind::Read,
        ["pr", "list" | "view" | "status" | "checks" | "diff", ..]
        | ["issue", "list" | "view" | "status", ..]
        | ["run", "list" | "view" | "watch", ..]
        | ["repo", "list" | "view", ..]
        | ["workflow", "list" | "view", ..]
        | ["release", "list" | "view", ..]
        | [
            "search",
            "repos" | "issues" | "prs" | "commits" | "code",
            ..,
        ]
        | [
            "label" | "gist" | "cache" | "org" | "secret" | "variable",
            "list",
            ..,
        ]
        | ["gist" | "project" | "ruleset", "view", ..]
        | ["project", "list" | "field-list" | "item-list", ..]
        | ["ruleset", "list" | "check", ..]
        | ["variable", "get", ..] => Kind::Read,
        ["--version" | "--help" | "-h"] | [] => Kind::Local,
        _ => Kind::Write,
    }
}

/// Shared real-gh lookup for passthrough and host-bound auth fallback.
pub fn command() -> io::Result<Command> {
    if env::is_set(EnvKey::GhdPassthrough) || env::is_set(EnvKey::GhdRelaying) {
        return Err(io::Error::other(
            "gh shim recursion detected; set GHD_GH_PATH to the real GitHub CLI",
        ));
    }
    let name = format!("gh{}", platform::host::exe_suffix());
    let path = match env::get_os_non_empty(EnvKey::GhdGhPath) {
        Some(path) => PathBuf::from(path),
        None if env::is_set(EnvKey::GhdManagedGhDir) => {
            crate::managed::selected_gh()?.ok_or_else(|| io::Error::other("managed gh missing"))?
        }
        None => match env::get_os_non_empty(EnvKey::GhdRealGh) {
            Some(path) => PathBuf::from(path),
            None => {
                let candidates: Vec<_> = env::get_os(EnvKey::Path)
                    .into_iter()
                    .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
                    .map(|dir| dir.join(&name))
                    .collect();
                let mut selected = None;
                for candidate in candidates {
                    if candidate.is_file() && !crate::managed::is_shim(&candidate)? {
                        selected = Some(candidate);
                        break;
                    }
                }
                selected.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "real gh not found; install GitHub CLI, select managed gh, or set GHD_GH_PATH",
                    )
                })?
            }
        },
    };
    if crate::managed::is_shim(&path)? {
        return Err(io::Error::other(
            "real gh resolves to an agent shim; select the system executable",
        ));
    }
    if path.canonicalize()? == std::env::current_exe()?.canonicalize()? {
        return Err(io::Error::other(
            "gh resolves to ghd; set GHD_GH_PATH to the real GitHub CLI",
        ));
    }
    let mut command = Command::new(path);
    command.env_key(EnvKey::GhdPassthrough, "1");
    Ok(command)
}

#[derive(Debug)]
struct CommandExit(i32);

impl fmt::Display for CommandExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "gh exited with status {}", self.0)
    }
}
impl std::error::Error for CommandExit {}

pub fn exit_code(error: &io::Error) -> Option<i32> {
    error
        .get_ref()?
        .downcast_ref::<CommandExit>()
        .map(|exit| exit.0)
}

pub fn exit_error(code: i32) -> io::Error {
    io::Error::other(CommandExit(code))
}

pub fn run(args: &[&str]) -> io::Result<()> {
    let mut command = command()?;
    command
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let intent = if classify(args) == Kind::Write {
        Some(Journal::global()?.begin()?)
    } else {
        None
    };
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            // spawn failed before dispatch; there is no possibly-live writer.
            if let Some(intent) = intent {
                intent.finish()?;
            }
            return Err(error);
        }
    };
    if let Some(intent) = &intent {
        // Names the child so its exit resolves the intent if we are killed.
        // Without it, readers wait a bounded time for a possible child.
        let _ = intent.started(child.id());
    }
    // A failed wait leaves the write fenced: the child may still be alive.
    let status = child.wait()?;
    // A failed write may have partly succeeded, so resolving it invalidates
    // the cache exactly as success does.
    if let Some(intent) = intent {
        intent.finish()?;
    }
    if status.success() {
        Ok(())
    } else {
        Err(exit_error(platform::process::exit_status_code(status)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_read_and_local_shapes_avoid_write_fencing() {
        assert_eq!(
            classify(&["pr", "view", "12", "--jq", ".title"]),
            Kind::Read
        );
        assert_eq!(classify(&["auth", "login"]), Kind::Local);
        assert_eq!(classify(&["pr", "merge", "12"]), Kind::Write);
        assert_eq!(classify(&["my-alias"]), Kind::Write);
        assert_eq!(classify(&["api", "graphql", "--input", "-"]), Kind::Write);
        assert_eq!(
            classify(&["api", "graphql", "-f", "query={ viewer { login } }"]),
            Kind::Read
        );
        assert_eq!(
            classify(&["api", "graphql", "-f", "query=mutation { x }"]),
            Kind::Write
        );
    }
}
