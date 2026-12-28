//! Real gh's jq/template engine over an authenticated private loopback body.

use super::server::{State, new_token};
use ghd_core::{
    env::{EnvKey, SpawnSpecEnvExt},
    proto::{GhReadRequest, GhReadResponse},
    resource::ReadPlan,
};
use kernal_api::{
    SpawnSpec, StreamMode, async_engine,
    http_server::{self, Response, Server},
};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

#[expect(
    deprecated,
    reason = "renderer subprocess concurrency is bounded by gh_permits and handler timeout"
)]
pub async fn render(
    state: &State,
    request: &GhReadRequest,
    plan: &ReadPlan,
    body: Vec<u8>,
) -> io::Result<GhReadResponse> {
    let nonce = new_token().await?;
    crate::platform::fs::create_private_dir(&state.render_root)?;
    // An owned short staging name is independent of the authentication nonce
    // and avoids nesting a second 64-character digest in Windows state paths.
    let directory =
        kernal_api::platform::fs::TemporaryDirectory::in_directory(&state.render_root, ".render-")?;
    crate::platform::fs::create_private_dir(directory.path())?;
    let server = Server::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        http_server::Limits::default(),
    )
    .await?;
    let port = server.local_addr()?.port();
    let expected_token = format!("token {nonce}");
    let expected_bearer = format!("Bearer {nonce}");
    let body = Arc::new(body);
    let task = async_engine::launch(server.serve(move |request| {
        let body = Arc::clone(&body);
        let authorized = request.header("authorization").is_some_and(|header| {
            header == expected_token.as_bytes() || header == expected_bearer.as_bytes()
        });
        async move {
            let (status, bytes) = if !authorized {
                (401, b"unauthorized".to_vec())
            } else if request.method() != "GET" || request.path() != "/ghd/cache/render" {
                (404, b"local rendering only".to_vec())
            } else {
                (200, body.as_ref().clone())
            };
            Response::new(status, bytes)
                .and_then(|r| r.with_header("content-type", "application/json"))
                .unwrap_or_default()
        }
    }));
    let mut args = vec![
        "api".into(),
        format!("http://127.0.0.1:{port}/ghd/cache/render"),
        "--hostname".into(),
        "127.0.0.1".into(),
    ];
    if let Some(jq) = &plan.jq {
        args.extend(["--jq".into(), jq.clone()]);
    }
    if let Some(template) = &plan.template {
        args.extend(["--template".into(), template.clone()]);
    }
    let spec = render_spec(request, directory.path(), &nonce, args);
    let permit = state.gh_permits.acquire().await;
    // The blocking owner retains the directory until its child is reaped, even
    // if an HTTP caller disconnects while rendering is in progress.
    let result = async_engine::launch_blocking(move || {
        let _directory = directory;
        let _permit = permit;
        kernal_api::run_bounded_command(spec, Duration::from_secs(60), 32 * 1024 * 1024)
    })
    .await
    .map_err(io::Error::other)?
    .map_err(io::Error::other);
    task.cancel();
    let _ = task.await;
    let output = result?;
    let exit_code = crate::platform::process::bounded_exit_code(output.exit.raw_code())?;
    Ok(GhReadResponse {
        stdout: output.stdout,
        stderr: output.stderr,
        exit_code,
        source: "rendered-locally".into(),
        ..Default::default()
    })
}

const INHERITED_RENDER_KEYS: &[EnvKey] = &[
    EnvKey::Path,
    EnvKey::Pathext,
    EnvKey::Systemroot,
    EnvKey::Windir,
    EnvKey::Comspec,
    EnvKey::Tmp,
    EnvKey::Temp,
    EnvKey::Tmpdir,
    EnvKey::LdLibraryPath,
    EnvKey::DyldLibraryPath,
];

const FORWARDED_LOCALE_KEYS: &[EnvKey] = &[
    EnvKey::Lang,
    EnvKey::LcAll,
    EnvKey::LcCtype,
    EnvKey::LcTime,
    EnvKey::Tz,
];

fn render_spec(
    request: &GhReadRequest,
    directory: &std::path::Path,
    nonce: &str,
    args: Vec<String>,
) -> SpawnSpec {
    let mut spec = SpawnSpec::new(&request.program)
        .args(args)
        .clear_env(true)
        .current_dir(directory)
        .stdin(StreamMode::Null)
        .kill_when_owner_dies(true)
        .with_inherited_env_keys(INHERITED_RENDER_KEYS);
    for variable in &request.environment {
        if let Some(key) = EnvKey::from_name(&variable.name)
            && FORWARDED_LOCALE_KEYS.contains(&key)
        {
            spec = spec.with_env_key(key, &variable.value);
        }
    }
    spec.with_env_key(EnvKey::GhConfigDir, directory)
        .with_env_key(EnvKey::GhHost, "127.0.0.1")
        .with_env_key(EnvKey::GhToken, nonce)
        .with_env_key(EnvKey::GithubToken, nonce)
        .with_env_key(EnvKey::GhEnterpriseToken, nonce)
        .with_env_key(EnvKey::GithubEnterpriseToken, nonce)
        .with_env_key(EnvKey::GhPromptDisabled, "1")
        .with_env_key(EnvKey::GhNoUpdateNotifier, "1")
        .with_env_key(EnvKey::GhNoExtensionUpdateNotifier, "1")
        .with_env_key(EnvKey::GhdPassthrough, "1")
        .with_env_key(EnvKey::HttpProxy, "http://127.0.0.1:0")
        .with_env_key(EnvKey::HttpsProxy, "http://127.0.0.1:0")
        .with_env_key(EnvKey::AllProxy, "http://127.0.0.1:0")
        .with_env_key(EnvKey::NoProxy, "127.0.0.1,localhost")
}
