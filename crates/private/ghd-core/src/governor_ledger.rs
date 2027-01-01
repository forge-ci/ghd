//! Private cross-process governor reservations and durable cooldown.

use crate::{
    durable::lock_directory,
    governor::State,
    owner::{Liveness, Process},
    platform,
};
use prost::Message;
use std::{io, path::PathBuf};

const MAX_RECORD: usize = 16 * 1024;
/// Longer than any dispatch; frees a slot nobody can vouch for.
const LEASE_SECONDS: u64 = 180;

#[derive(Clone, PartialEq, Message)]
struct Charge {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(uint64, tag = "2")]
    reset: u64,
}

#[derive(Clone, PartialEq, Message)]
struct Pending {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(uint64, tag = "2")]
    deadline: u64,
    #[prost(bool, tag = "3")]
    essential: bool,
    #[prost(message, repeated, tag = "4")]
    charged: Vec<Charge>,
    #[prost(string, tag = "5")]
    category: String,
    #[prost(bool, tag = "6")]
    measurement: bool,
    #[prost(message, optional, tag = "7")]
    owner: Option<Process>,
}

impl Pending {
    fn orphaned(&self) -> bool {
        self.owner
            .as_ref()
            .is_some_and(|owner| owner.liveness() == Liveness::Exited)
    }
}

#[derive(Clone, PartialEq, Message)]
struct Record {
    #[prost(uint32, tag = "1")]
    version: u32,
    #[prost(string, tag = "2")]
    identity: String,
    #[prost(message, required, tag = "3")]
    state: State,
    #[prost(message, repeated, tag = "4")]
    pending: Vec<Pending>,
    #[prost(uint64, tag = "5")]
    next: u64,
}

impl Record {
    /// Free a reservation's slot and return what it had charged.
    fn release(&mut self, reservation: &Reservation) -> Vec<Charge> {
        let index = self
            .pending
            .iter()
            .position(|pending| pending.id == reservation.id);
        index.map_or_else(Vec::new, |index| self.pending.remove(index).charged)
    }
}

#[derive(Clone, PartialEq, Message)]
struct Envelope {
    #[prost(bytes = "vec", tag = "1")]
    body: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    checksum: Vec<u8>,
}

#[derive(Clone)]
pub struct Ledger {
    directory: PathBuf,
    identity: String,
    reserve: u64,
}

pub struct Reservation {
    id: u64,
    category: String,
    measurement: bool,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn busy(message: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, message.to_string())
}

fn checksum(body: &[u8]) -> Vec<u8> {
    let mut material = b"ghd/governor-state/v1\0".to_vec();
    material.extend_from_slice(body);
    kernal_api::hash::blake3_bytes(&material)
        .as_bytes()
        .to_vec()
}

fn refund(state: &mut State, charges: &[Charge]) {
    for charge in charges {
        if let Some(budget) = state.buckets.get_mut(&charge.name)
            && budget.reset == charge.reset
        {
            budget.remaining = budget.remaining.saturating_add(1);
        }
    }
}

impl Ledger {
    pub fn at(directory: PathBuf, identity: String, reserve: u64) -> Self {
        Self {
            directory,
            identity,
            reserve,
        }
    }

    fn load(&self) -> io::Result<Record> {
        let bytes = platform::fs::read_private_file(&self.directory.join("state"), MAX_RECORD)?;
        let envelope =
            Envelope::decode(bytes.as_slice()).map_err(|_| invalid("corrupt governor envelope"))?;
        if checksum(&envelope.body) != envelope.checksum {
            return Err(invalid("governor checksum mismatch"));
        }
        let record = Record::decode(envelope.body.as_slice())
            .map_err(|_| invalid("corrupt governor state"))?;
        if record.version != 1 || record.identity != self.identity || record.pending.len() > 4 {
            return Err(invalid(
                "incompatible governor schema, identity or capacity",
            ));
        }
        record.state.validate()?;
        let ids: std::collections::BTreeSet<_> =
            record.pending.iter().map(|pending| pending.id).collect();
        if ids.len() != record.pending.len()
            || record.pending.iter().any(|pending| {
                pending.id == 0
                    || pending.id > record.next
                    || pending.charged.len() > 16
                    || pending.category.is_empty()
                    || pending.category.len() > 32
                    || !pending
                        .category
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    || pending
                        .charged
                        .iter()
                        .any(|charge| !record.state.buckets.contains_key(&charge.name))
            })
        {
            return Err(invalid("invalid governor reservation state"));
        }
        Ok(record)
    }

    fn record(&self, created: bool) -> io::Result<Record> {
        match self.load() {
            Ok(_) if created => Err(invalid("governor lost its custody lock")),
            Ok(record) => Ok(record),
            Err(error) if created && error.kind() == io::ErrorKind::NotFound => Ok(Record {
                version: 1,
                identity: self.identity.clone(),
                state: State::default(),
                pending: Vec::new(),
                next: 0,
            }),
            Err(error) => Err(error),
        }
    }

    fn save(&self, record: &Record) -> io::Result<()> {
        let body = record.encode_to_vec();
        let checksum = checksum(&body);
        let bytes = Envelope { body, checksum }.encode_to_vec();
        if bytes.len() > MAX_RECORD {
            return Err(invalid("governor state exceeds capacity"));
        }
        platform::fs::write_private(&self.directory.join("state"), &bytes)
    }

    pub fn reserve(
        &self,
        category: &str,
        essential: bool,
        measurement: bool,
        now: u64,
    ) -> io::Result<Reservation> {
        if category.is_empty()
            || category.len() > 32
            || !category
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid governor category",
            ));
        }
        let (_lock, created) = lock_directory(&self.directory)?;
        let mut record = self.record(created)?;
        // A lost dispatch says nothing about GitHub's limits. Its charge stays,
        // and a real throttle shows in the next answer, so nobody else waits.
        record
            .pending
            .retain(|pending| pending.deadline > now && !pending.orphaned());
        if !measurement {
            record
                .state
                .admit(category, essential, self.reserve, now)
                .map_err(|error| io::Error::new(io::ErrorKind::WouldBlock, error))?;
        }
        if record.pending.len() >= 4
            || !essential
                && record
                    .pending
                    .iter()
                    .filter(|pending| !pending.essential)
                    .count()
                    >= 3
        {
            return Err(busy("shared upstream capacity is busy; retry"));
        }
        let mut charged = Vec::new();
        if !measurement {
            for (name, budget) in &mut record.state.buckets {
                if name == category && budget.reset > now {
                    if budget.remaining > 0 {
                        charged.push(Charge {
                            name: name.clone(),
                            reset: budget.reset,
                        });
                    }
                    budget.remaining = budget.remaining.saturating_sub(1);
                }
            }
        }
        record.next = record
            .next
            .checked_add(1)
            .ok_or_else(|| invalid("governor operation IDs exhausted"))?;
        record.pending.push(Pending {
            id: record.next,
            deadline: now.saturating_add(LEASE_SECONDS),
            essential,
            charged,
            category: category.into(),
            measurement,
            owner: Some(Process::capture(std::process::id())),
        });
        self.save(&record)?;
        Ok(Reservation {
            id: record.next,
            category: category.into(),
            measurement,
        })
    }

    pub fn finish(
        &self,
        reservation: Reservation,
        status: u16,
        headers: &str,
        body: &[u8],
        now: u64,
    ) -> io::Result<bool> {
        let (_lock, created) = lock_directory(&self.directory)?;
        let mut record = self.record(created)?;
        // A lease that ended early does not make this answer less true.
        let charged = record.release(&reservation);
        if status == 304 {
            refund(&mut record.state, &charged);
        }
        let previous = record.state.buckets.clone();
        let observed_body = if reservation.category == "graphql" {
            body
        } else {
            &[]
        };
        let headers = if crate::governor::header(headers, "x-ratelimit-resource").is_none() {
            format!("{headers}\nx-ratelimit-resource: {}", reservation.category)
        } else {
            headers.to_owned()
        };
        let failures = record.state.failures;
        let limited = record.state.observe(status, &headers, observed_body, now);
        // Same-window measurements can arrive out of order. Keep a conservative
        // estimate with minimum reservations; this is not measured point usage.
        for (name, budget) in &mut record.state.buckets {
            if let Some(old) = previous.get(name)
                && old.reset == budget.reset
            {
                budget.remaining = budget.remaining.min(old.remaining);
            }
        }
        if reservation.measurement && status == 200 {
            let Record { state, pending, .. } = &mut record;
            state.measure(body, reservation.id, |name| {
                pending
                    .iter()
                    .flat_map(|pending| &pending.charged)
                    .filter(|charge| charge.name == name)
                    .count() as u64
            });
            if !limited {
                state.failures = failures;
            }
        }
        for (name, budget) in &mut record.state.buckets {
            if *name == reservation.category
                || previous.get(name) != Some(budget)
                || charged.iter().any(|charge| charge.name == *name)
            {
                budget.settled = record.next;
            }
        }
        self.save(&record)?;
        Ok(limited)
    }

    pub fn cancel_before_dispatch(&self, reservation: Reservation, _now: u64) -> io::Result<()> {
        let (_lock, created) = lock_directory(&self.directory)?;
        let mut record = self.record(created)?;
        let charged = record.release(&reservation);
        refund(&mut record.state, &charged);
        self.save(&record)
    }

    /// The dispatch ended without an answer. GitHub may have counted it, so the
    /// charge stays; the slot does not.
    pub fn abandon(&self, reservation: Reservation) -> io::Result<()> {
        let (_lock, created) = lock_directory(&self.directory)?;
        let mut record = self.record(created)?;
        record.release(&reservation);
        self.save(&record)
    }

    pub fn snapshot(&self) -> io::Result<State> {
        match self.load() {
            Ok(record) => Ok(record.state),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && !self.directory.join("lock").try_exists()? =>
            {
                Ok(State::default())
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Fixture {
        root: PathBuf,
        ledger: Ledger,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "ghd-governor-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            assert!(!root.exists(), "owned fixture");
            Self {
                ledger: Ledger::at(root.clone(), "fixture-identity".into(), 100),
                root,
            }
        }
    }
    impl Fixture {
        fn remaining(&self, name: &str) -> u64 {
            self.ledger.snapshot().expect("state").buckets[name].remaining
        }

        fn observe(&self, name: &str, remaining: u64, reset: u64) {
            let dispatch = self
                .ledger
                .reserve(name, true, false, 100)
                .expect("dispatch");
            let headers = format!(
                "X-RateLimit-Resource: {name}\nX-RateLimit-Remaining: {remaining}\nX-RateLimit-Reset: {reset}"
            );
            self.ledger
                .finish(dispatch, 200, &headers, b"{}", 100)
                .expect("observed");
        }

        fn measure(&self, remaining: u64, reset: u64, meanwhile: impl FnOnce()) {
            let measurement = self
                .ledger
                .reserve("core", true, true, 100)
                .expect("measurements are always admitted");
            meanwhile();
            let body = format!(
                r#"{{"resources":{{"core":{{"remaining":{remaining},"reset":{reset}}}}}}}"#
            );
            self.ledger
                .finish(measurement, 200, "", body.as_bytes(), 100)
                .expect("measured");
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            if self.root.exists() {
                std::fs::remove_dir_all(&self.root).expect("fixture cleanup");
            }
        }
    }
    #[test]
    fn cooldown_survives_restart_and_essential_calls_do_not_bypass_it() {
        let fixture = Fixture::new();
        let reservation = fixture
            .ledger
            .reserve("core", false, false, 100)
            .expect("first dispatch");
        fixture
            .ledger
            .finish(reservation, 429, "Retry-After: 120", b"{}", 100)
            .expect("throttle saved");
        let restarted = Ledger::at(fixture.root.clone(), "fixture-identity".into(), 100);
        assert!(restarted.reserve("graphql", true, false, 219).is_err());
        let measurement = restarted
            .reserve("core", true, true, 219)
            .expect("free introspection");
        restarted
            .finish(measurement, 200, "", b"{}", 219)
            .expect("measurement cannot cancel cooldown");
        assert!(restarted.reserve("graphql", true, false, 219).is_err());
        let allowed = restarted
            .reserve("graphql", true, false, 220)
            .expect("deadline reached");
        restarted
            .cancel_before_dispatch(allowed, 220)
            .expect("not dispatched");
    }
    #[test]
    fn reserve_floors_leave_capacity_for_essential_work_and_expire_at_reset() {
        let fixture = Fixture::new();
        let first = fixture
            .ledger
            .reserve("core", false, false, 100)
            .expect("unknown budget");
        fixture
            .ledger
            .finish(
                first,
                200,
                "X-RateLimit-Resource: core\nX-RateLimit-Remaining: 99\nX-RateLimit-Reset: 200",
                b"{}",
                100,
            )
            .expect("observed floor");
        assert!(fixture.ledger.reserve("core", false, false, 101).is_err());
        let essential = fixture
            .ledger
            .reserve("core", true, false, 101)
            .expect("protected reserve");
        fixture
            .ledger
            .cancel_before_dispatch(essential, 101)
            .expect("complete");
        let reset = fixture
            .ledger
            .reserve("core", false, false, 200)
            .expect("reset");
        fixture
            .ledger
            .cancel_before_dispatch(reset, 200)
            .expect("complete");
    }
    #[test]
    fn global_slots_survive_cancellation_and_preserve_one_essential_slot() {
        let fixture = Fixture::new();
        let mut pending = Vec::new();
        for _ in 0..3 {
            pending.push(
                fixture
                    .ledger
                    .reserve("core", false, false, 100)
                    .expect("routine slot"),
            );
        }
        assert!(fixture.ledger.reserve("core", false, false, 100).is_err());
        pending.push(
            fixture
                .ledger
                .reserve("graphql", true, false, 100)
                .expect("essential slot"),
        );
        assert!(fixture.ledger.reserve("graphql", true, false, 100).is_err());
        drop(pending); // This process still runs, so the work may be live.
        assert!(fixture.ledger.reserve("core", true, false, 279).is_err());
        let fresh = fixture
            .ledger
            .reserve("core", true, false, 280)
            .expect("an ended lease frees its slot and pauses nobody");
        fixture
            .ledger
            .cancel_before_dispatch(fresh, 280)
            .expect("complete");
    }
    #[test]
    fn a_lost_request_frees_its_slot_at_once_and_keeps_its_charge() {
        let fixture = Fixture::new();
        fixture.observe("core", 200, 1000);
        for _ in 0..8 {
            let lost = fixture
                .ledger
                .reserve("core", true, false, 100)
                .expect("no slot is held and no cooldown starts");
            fixture.ledger.abandon(lost).expect("lost reply");
        }
        let state = fixture.ledger.snapshot().expect("state");
        assert_eq!(state.blocked_until, 0);
        assert_eq!(state.buckets["core"].remaining, 192);
    }

    #[test]
    fn slots_of_a_dead_process_are_free_without_a_cooldown() {
        let fixture = Fixture::new();
        for category in ["core", "graphql", "search"] {
            drop(fixture.ledger.reserve(category, false, false, 100));
        }
        assert!(fixture.ledger.reserve("core", false, false, 100).is_err());
        let mut record = fixture.ledger.load().expect("record");
        for pending in &mut record.pending {
            pending
                .owner
                .as_mut()
                .expect("owner recorded")
                .replaced_for_test();
        }
        fixture.ledger.save(&record).expect("dead owners");
        assert!(fixture.ledger.reserve("core", false, false, 100).is_ok());
        assert_eq!(fixture.ledger.snapshot().expect("state").blocked_until, 0);
    }

    #[test]
    fn an_answer_after_its_lease_still_counts() {
        let fixture = Fixture::new();
        let slow = fixture
            .ledger
            .reserve("core", false, false, 100)
            .expect("dispatch");
        let next = fixture
            .ledger
            .reserve("core", false, false, 400)
            .expect("lease ended");
        fixture.ledger.abandon(next).expect("release");
        assert!(
            fixture
                .ledger
                .finish(slow, 429, "Retry-After: 120", b"{}", 401)
                .expect("late answer"),
            "a real throttle is honoured however late it arrives"
        );
        assert!(fixture.ledger.reserve("core", true, false, 402).is_err());
    }

    #[test]
    fn unknown_reads_charge_no_bucket() {
        let fixture = Fixture::new();
        fixture.observe("core", 200, 1000);
        fixture.observe("code_search", 0, 1000);
        for _ in 0..5 {
            let opaque = fixture
                .ledger
                .reserve("unknown", false, false, 100)
                .expect("code search cannot stop it");
            fixture
                .ledger
                .finish(opaque, 0, "", &[], 100)
                .expect("no provider headers");
        }
        let state = fixture.ledger.snapshot().expect("state");
        assert_eq!(state.buckets["core"].remaining, 200);
    }

    #[test]
    fn a_measurement_corrects_a_false_exhaustion_but_not_a_real_one() {
        let fixture = Fixture::new();
        fixture.observe("core", 0, 1000);
        assert!(fixture.ledger.reserve("core", true, false, 100).is_err());
        fixture.measure(4457, 1000, || ());
        assert_eq!(fixture.remaining("core"), 4457);
        // GitHub's own zero stays a zero.
        fixture.measure(0, 1000, || ());
        assert!(fixture.ledger.reserve("core", true, false, 100).is_err());
        // Nor does a measurement end a cooldown that GitHub asked for.
        let throttled = fixture
            .ledger
            .reserve("graphql", true, false, 100)
            .expect("other bucket");
        fixture
            .ledger
            .finish(throttled, 429, "Retry-After: 120", b"{}", 100)
            .expect("throttled");
        fixture.measure(5000, 1000, || ());
        assert!(fixture.ledger.reserve("core", true, false, 219).is_err());
        assert!(fixture.ledger.reserve("core", true, false, 220).is_ok());
    }

    #[test]
    fn a_measurement_overtaken_by_newer_usage_cannot_raise_the_estimate() {
        let fixture = Fixture::new();
        fixture.observe("core", 500, 1000);
        fixture.measure(500, 1000, || fixture.observe("core", 300, 1000));
        assert_eq!(fixture.remaining("core"), 300);
        // Work still in flight may be missing from GitHub's count.
        let live = fixture
            .ledger
            .reserve("core", false, false, 100)
            .expect("in flight");
        fixture.measure(400, 1000, || ());
        assert_eq!(fixture.remaining("core"), 399);
        fixture.ledger.abandon(live).expect("release");
    }

    #[test]
    fn corrupt_missing_or_wrong_identity_state_never_resets_policy_silently() {
        let fixture = Fixture::new();
        let initial = fixture
            .ledger
            .reserve("core", false, false, 100)
            .expect("initial");
        fixture
            .ledger
            .cancel_before_dispatch(initial, 100)
            .expect("complete");
        let other = Ledger::at(fixture.root.clone(), "other".into(), 0);
        assert!(other.reserve("core", true, false, 100).is_err());
        let path = fixture.root.join("state");
        std::fs::rename(&path, fixture.root.join("owned-backup")).expect("missing state");
        assert!(fixture.ledger.reserve("core", true, false, 100).is_err());
        platform::fs::write_private(&path, b"corrupt").expect("corrupt fixture");
        assert!(fixture.ledger.reserve("core", true, false, 100).is_err());
    }

    #[test]
    fn a_free_304_refunds_its_own_reservation_without_draining_the_floor() {
        let fixture = Fixture::new();
        let first = fixture
            .ledger
            .reserve("core", false, false, 100)
            .expect("first");
        let headers =
            "X-RateLimit-Resource: core\nX-RateLimit-Remaining: 101\nX-RateLimit-Reset: 200";
        fixture
            .ledger
            .finish(first, 200, headers, b"{}", 100)
            .expect("observed");
        for _ in 0..3 {
            let conditional = fixture
                .ledger
                .reserve("core", false, false, 100)
                .expect("room above floor");
            fixture
                .ledger
                .finish(conditional, 304, headers, &[], 100)
                .expect("free conditional");
        }
        assert_eq!(
            fixture.ledger.snapshot().expect("state").buckets["core"].remaining,
            101
        );
    }

    #[test]
    fn introspection_updates_other_categories_and_rest_content_cannot_spoof_graphql_errors() {
        let fixture = Fixture::new();
        let first = fixture
            .ledger
            .reserve("core", false, false, 100)
            .expect("first");
        assert!(
            !fixture
                .ledger
                .finish(
                    first,
                    200,
                    "",
                    br#"{"errors":[{"type":"RATE_LIMITED"}]}"#,
                    100
                )
                .expect("REST content")
        );
        let measurement = fixture
            .ledger
            .reserve("core", true, true, 100)
            .expect("measurement");
        fixture
            .ledger
            .finish(
                measurement,
                200,
                "",
                br#"{"resources":{"graphql":{"remaining":0,"reset":200}}}"#,
                100,
            )
            .expect("all provider resources");
        assert!(fixture.ledger.reserve("graphql", true, false, 100).is_err());
    }

    #[test]
    fn valid_cache_envelopes_cannot_reset_governor_policy() {
        #[derive(Clone, PartialEq, Message)]
        struct EmptyCacheSnapshot {
            #[prost(uint32, tag = "1")]
            version: u32,
            #[prost(string, tag = "2")]
            identity: String,
        }
        let fixture = Fixture::new();
        let first = fixture
            .ledger
            .reserve("core", false, false, 100)
            .expect("initial");
        fixture
            .ledger
            .finish(first, 429, "Retry-After: 120", b"{}", 100)
            .expect("cooldown");
        let body = EmptyCacheSnapshot {
            version: 1,
            identity: "fixture-identity".into(),
        }
        .encode_to_vec();
        let wrong = Envelope {
            checksum: kernal_api::hash::blake3_bytes(&body).as_bytes().to_vec(),
            body,
        }
        .encode_to_vec();
        platform::fs::write_private(&fixture.root.join("state"), &wrong)
            .expect("wrong record fixture");
        assert!(
            fixture.ledger.snapshot().is_err(),
            "cache records cannot restore default governor policy"
        );
        assert!(fixture.ledger.reserve("core", true, false, 101).is_err());
    }
}
