//! Shutdown rejects active work; one lifetime owner lock prevents competing daemons.
use crate::server::State;
use ghd_core::json_codec::{self, ObjectWriter, ToJsonValue};
use kernal_api::{
    async_engine::{self, CancellationSource},
    http_server::Response,
    json::{Layout, Value},
};
use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
pub(crate) struct Lifecycle {
    state: Mutex<(bool, usize)>,
    pub(crate) shutdown: CancellationSource,
}
pub(crate) struct Active<'a>(&'a Lifecycle);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.state.lock() {
            state.1 -= 1;
        }
    }
}
impl Lifecycle {
    pub(crate) fn enter(&self) -> io::Result<Active<'_>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("lifecycle lock poisoned"))?;
        if state.0 {
            return Err(io::Error::other("daemon is stopping; retry after restart"));
        }
        state.1 += 1;
        Ok(Active(self))
    }
}
fn text(status: u16, body: &str) -> Response {
    Response::new(status, body.as_bytes().to_vec()).unwrap_or_default()
}
struct CacheKeysReport {
    keys: Vec<String>,
    entries: u64,
    retained_bytes: u64,
}

impl ToJsonValue for CacheKeysReport {
    fn to_json_value(&self) -> Value {
        ObjectWriter::new()
            .field_strings("keys", &self.keys)
            .field_u64("entries", self.entries)
            .field_u64("retained_bytes", self.retained_bytes)
            .finish()
    }
}

fn encoded(report: &impl ToJsonValue) -> Response {
    match json_codec::encode_struct(report, Layout::Compact) {
        Ok(body) => Response::new(200, body).unwrap_or_default(),
        Err(e) => text(500, &e.to_string()),
    }
}
pub(crate) async fn stop(state: &State) -> Response {
    let Ok(mut lifecycle) = state.lifecycle.state.lock() else {
        return text(500, "lifecycle poisoned");
    };
    if lifecycle.0 {
        return text(200, "stopping");
    }
    if lifecycle.1 != 0
        || state.gh_permits.available_permits() != 4
        || state.read_permits.available_permits() != 32
        || !state.control.idle()
    {
        return text(
            409,
            "active requests or upstream workers; retry stop after they finish",
        );
    }
    lifecycle.0 = true;
    let lifecycle = Arc::clone(&state.lifecycle);
    async_engine::launch(async move {
        async_engine::sleep(Duration::from_millis(250)).await;
        lifecycle.shutdown.cancel();
    })
    .detach();
    text(200, "stopping")
}
#[expect(
    deprecated,
    reason = "admin keys reads the in-memory retention index briefly under lock"
)]
pub(crate) async fn keys(state: &State) -> Response {
    let cache = state.retained.lock().await;
    let (entries, bytes) = cache.usage();
    encoded(&CacheKeysReport {
        keys: cache.ordered().map(|(key, _)| key.into()).collect(),
        entries: entries as u64,
        retained_bytes: bytes as u64,
    })
}
#[expect(
    deprecated,
    reason = "admin flush clears the in-memory retention index briefly under lock"
)]
pub(crate) async fn flush(state: &State) -> Response {
    // Advancing the shared epoch invalidates in-flight publishers and restart bodies.
    let journal = state.journal.clone();
    match async_engine::launch_blocking(move || journal.begin()?.finish()).await {
        Ok(Ok(())) => {
            state.retained.lock().await.clear();
            text(200, "{\"flushed\":true}")
        }
        result => text(500, &format!("flush failed: {result:?}")),
    }
}
