//! Shutdown rejects active work; one lifetime owner lock prevents competing daemons.
use crate::server::State;
use ghd_core::endpoint::{self, Endpoint};
use ghd_core::identity::Identity;
use ghd_core::json_codec::{self, ObjectWriter, ToJsonValue};
use kernal_api::{
    async_engine::{self, CancellationSource, Notify},
    http_server::Response,
    json::{Layout, Value},
};
use std::{
    fs::File,
    io,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant, SystemTime},
};

/// How often a daemon checks whether it is still needed.
const CHECK: Duration = Duration::from_secs(60);
/// How often a daemon that is handing over checks for unfinished requests.
const DRAIN_CHECK: Duration = Duration::from_millis(250);

/// This program's path, resolved once. After an upgrade replaces the file, the
/// operating system may no longer be able to name it.
pub(crate) static PROGRAM: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .ok()
});

fn program_stamp() -> Option<(u64, SystemTime)> {
    let metadata = std::fs::metadata(PROGRAM.as_ref()?).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

/// What makes this the daemon that clients find: the lock and the endpoint.
pub(crate) struct Seat {
    pub(crate) owner: File,
    pub(crate) identity: Identity,
    pub(crate) published: Endpoint,
}
impl Seat {
    fn is_current(&self) -> bool {
        match endpoint::read_for(&self.identity) {
            Ok(current) => current == self.published,
            Err(error) => error.kind() != io::ErrorKind::NotFound,
        }
    }
    /// Let a new daemon start and be found, before this one has finished.
    fn vacate(self) -> io::Result<()> {
        if endpoint::read_for(&self.identity).is_ok_and(|current| current == self.published) {
            std::fs::remove_file(endpoint::path_for(&self.identity)?)?;
        }
        drop(self.owner);
        Ok(())
    }
}

pub(crate) struct Lifecycle {
    state: Mutex<(bool, usize)>,
    last_used: Mutex<Instant>,
    seat: Mutex<Option<Seat>>,
    handing_over: Notify,
    pub(crate) shutdown: CancellationSource,
}
pub(crate) struct Active<'a>(&'a Lifecycle);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.touch();
        if let Ok(mut state) = self.0.state.lock() {
            state.1 -= 1;
        }
    }
}
impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            last_used: Mutex::new(Instant::now()),
            seat: Mutex::default(),
            handing_over: Notify::new(),
            shutdown: CancellationSource::default(),
        }
    }
}
impl Lifecycle {
    pub(crate) fn take_seat(&self, seat: Seat) {
        if let Ok(mut current) = self.seat.lock() {
            *current = Some(seat);
        }
    }
    fn displaced(&self) -> bool {
        self.seat
            .lock()
            .is_ok_and(|seat| seat.as_ref().is_some_and(|seat| !seat.is_current()))
    }
    fn touch(&self) {
        if let Ok(mut last) = self.last_used.lock() {
            *last = Instant::now();
        }
    }
    fn unused_for(&self) -> Duration {
        self.last_used
            .lock()
            .map_or(Duration::ZERO, |last| last.elapsed())
    }
    /// Accept nothing new, free the seat for a new daemon, and let running
    /// requests and waits finish. [`supervise`] then ends the process.
    fn hand_over(&self) -> io::Result<()> {
        self.state
            .lock()
            .map_err(|_| io::Error::other("lifecycle lock poisoned"))?
            .0 = true;
        let seat = self
            .seat
            .lock()
            .map_err(|_| io::Error::other("lifecycle lock poisoned"))?
            .take();
        let vacated = seat.map_or(Ok(()), Seat::vacate);
        self.handing_over.notify_one();
        vacated
    }
    pub(crate) fn enter(&self) -> io::Result<Active<'_>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("lifecycle lock poisoned"))?;
        if state.0 {
            return Err(io::Error::other(endpoint::STOPPING));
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
fn workers_idle(state: &State) -> bool {
    state.gh_permits.available_permits() == 4
        && state.read_permits.available_permits() == 32
        && state.control.idle()
}
pub(crate) fn drain(state: &State) -> Response {
    match state.lifecycle.hand_over() {
        Ok(()) => text(200, "draining"),
        Err(error) => text(500, &error.to_string()),
    }
}
/// End this daemon once it is not needed: no request for `idle`, or a handover
/// that was asked for or is due because this program's file was replaced or
/// another daemon took the endpoint. A wait is an active request, so neither
/// way ever cuts one off.
#[expect(
    deprecated,
    reason = "the handover signal is awaited for one bounded check interval"
)]
pub(crate) async fn supervise(state: Arc<State>, identity: Identity, idle: Option<Duration>) {
    let program = program_stamp();
    let step = idle.map_or(CHECK, |idle| idle.min(CHECK));
    loop {
        let own = identity.clone();
        // Best effort: an older daemon that is busy is asked again next time.
        let _ =
            async_engine::launch_blocking(move || ghd_core::operations::retire_older(&own)).await;
        let lifecycle = &state.lifecycle;
        if async_engine::timeout(step, lifecycle.handing_over.notified())
            .await
            .is_ok()
        {
            break;
        }
        if program_stamp() != program || lifecycle.displaced() {
            let _ = lifecycle.hand_over();
            break;
        }
        if idle.is_some_and(|idle| lifecycle.unused_for() >= idle) && try_stop(&state).is_ok() {
            return;
        }
    }
    while state.lifecycle.state.lock().is_ok_and(|busy| busy.1 != 0) || !workers_idle(&state) {
        async_engine::sleep(DRAIN_CHECK).await;
    }
    // Let the last reply leave the socket.
    async_engine::sleep(DRAIN_CHECK).await;
    state.lifecycle.shutdown.cancel();
}
pub(crate) fn stop(state: &State) -> Response {
    match try_stop(state) {
        Ok(()) => text(200, "stopping"),
        Err((status, reason)) => text(status, reason),
    }
}
/// Stop unless something is running; say why not as an HTTP status and text.
fn try_stop(state: &State) -> Result<(), (u16, &'static str)> {
    let Ok(mut lifecycle) = state.lifecycle.state.lock() else {
        return Err((500, "lifecycle poisoned"));
    };
    if lifecycle.0 {
        return Ok(());
    }
    if lifecycle.1 != 0 || !workers_idle(state) {
        return Err((
            409,
            "active requests or upstream workers; retry stop after they finish",
        ));
    }
    lifecycle.0 = true;
    let lifecycle = Arc::clone(&state.lifecycle);
    async_engine::launch(async move {
        async_engine::sleep(Duration::from_millis(250)).await;
        lifecycle.shutdown.cancel();
    })
    .detach();
    Ok(())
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
