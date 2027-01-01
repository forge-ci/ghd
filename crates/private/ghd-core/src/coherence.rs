//! A shared write journal fences every daemon's cached responses.
//!
//! A write intent is recorded before dispatch and resolved only after the
//! writer has stopped. Dropping an intent deliberately leaves it unresolved.
//! The next reader resolves it once its processes are gone or its lease ends.
//!
//! Resolving never restores the old cache: it starts a new epoch, so nothing
//! read before or during the write is served again, whatever the write did.

use crate::owner::{Liveness, Process};
use crate::platform;
use prost::Message;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const VERSION: u32 = 1;
const MAX_RECORD: u64 = 16 * 1024;
const MAX_WRITERS: usize = 128;
/// How long an intent stays when nothing proves that its writer has stopped:
/// it came from an older ghd, or the host will not identify the process.
const UNPROVEN_SECONDS: u64 = 15 * 60;
/// A launcher that died before recording its child may still have started it.
const UNRECORDED_CHILD_SECONDS: u64 = 60;

#[derive(Clone)]
pub struct Journal {
    directory: PathBuf,
}

#[derive(Clone, PartialEq, Message)]
struct Record {
    #[prost(uint32, tag = "1")]
    version: u32,
    #[prost(uint64, tag = "2")]
    epoch: u64,
    #[prost(uint64, repeated, tag = "3")]
    active: Vec<u64>,
    /// Who holds each active ID. An older ghd drops this field on rewrite.
    #[prost(message, repeated, tag = "4")]
    writers: Vec<Writer>,
}

#[derive(Clone, PartialEq, Message)]
struct Writer {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(uint64, tag = "2")]
    since: u64,
    /// Epoch second at which a leased intent ends; zero follows the processes.
    #[prost(uint64, tag = "3")]
    deadline: u64,
    /// The launcher first, then the command it started.
    #[prost(message, repeated, tag = "4")]
    processes: Vec<Process>,
}

impl Writer {
    fn resolved(&self, now: u64) -> bool {
        let after = |seconds| now >= self.since.saturating_add(seconds);
        if self.deadline != 0 {
            return now >= self.deadline;
        }
        let states: Vec<_> = self.processes.iter().map(Process::liveness).collect();
        if states.contains(&Liveness::Running) {
            return false;
        }
        if states.contains(&Liveness::Unknown) {
            return after(UNPROVEN_SECONDS);
        }
        states.len() > 1 || after(UNRECORDED_CHILD_SECONDS)
    }
}

impl Record {
    /// A journal to replace one that is gone. Its epoch is the clock, which is
    /// past any epoch counted from zero, so older cached data cannot match.
    /// A write may still be running unseen, so one unproven intent stands in.
    fn unknown_history(now: u64) -> Self {
        Self {
            version: VERSION,
            epoch: now,
            active: vec![now],
            writers: Vec::new(),
        }
    }

    fn advance(&mut self) -> io::Result<()> {
        self.epoch = self
            .epoch
            .checked_add(1)
            .ok_or_else(|| invalid("write journal exhausted"))?;
        Ok(())
    }

    /// Resolve intents whose writers are gone. Returns whether anything changed.
    fn recover(&mut self, now: u64) -> io::Result<bool> {
        let before = self.clone();
        self.writers
            .retain(|writer| self.active.contains(&writer.id));
        for id in &self.active {
            if !self.writers.iter().any(|writer| writer.id == *id) {
                self.writers.push(Writer {
                    id: *id,
                    since: now,
                    deadline: now.saturating_add(UNPROVEN_SECONDS),
                    processes: Vec::new(),
                });
            }
        }
        self.writers.retain(|writer| !writer.resolved(now));
        let Self {
            active, writers, ..
        } = self;
        active.retain(|id| writers.iter().any(|writer| writer.id == *id));
        if self.active.len() != before.active.len() {
            self.advance()?;
        }
        Ok(*self != before)
    }
}

fn now() -> io::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .map_err(io::Error::other)
}

/// One unresolved write, as shown to people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriterStatus {
    pub id: u64,
    pub age_seconds: u64,
    /// `running`, `leased` (ends by itself) or `unproven` (nobody can tell).
    pub state: &'static str,
    pub pids: Vec<u32>,
}

/// What [`Journal::clear_dead`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cleared {
    pub writers: u64,
    /// The journal or its lock was missing or unreadable, and was made anew.
    pub repaired: bool,
}

pub struct WriteIntent {
    journal: Journal,
    id: u64,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Journal {
    pub fn global() -> io::Result<Self> {
        Ok(Self::at(platform::fs::state_dir()?.join("coherence-v1")))
    }

    pub fn at(directory: PathBuf) -> Self {
        Self { directory }
    }

    fn record(&self) -> io::Result<Record> {
        let bytes =
            platform::fs::read_private_file(&self.directory.join("journal"), MAX_RECORD as usize)?;
        let record =
            Record::decode(bytes.as_slice()).map_err(|_| invalid("corrupt write journal"))?;
        if record.version != VERSION || record.active.len() > MAX_WRITERS {
            return Err(invalid("unsupported write journal"));
        }
        Ok(record)
    }

    fn save(&self, record: &Record) -> io::Result<()> {
        platform::fs::write_private(&self.directory.join("journal"), &record.encode_to_vec())
    }

    fn lock_writer(&self) -> io::Result<(File, Record)> {
        platform::fs::create_private_dir(&self.directory)?;
        let path = self.directory.join("lock");
        let (lock, created) = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(lock) => (lock, true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (
                OpenOptions::new().read(true).write(true).open(&path)?,
                false,
            ),
            Err(error) => return Err(error),
        };
        lock.lock()?;
        let record = if created {
            if self.directory.join("journal").try_exists()? {
                return Err(invalid(
                    "write journal lost its lock; run `ghd writers clear`",
                ));
            }
            Record {
                version: VERSION,
                epoch: 0,
                active: Vec::new(),
                writers: Vec::new(),
            }
        } else {
            self.record().map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("write journal is damaged ({error}); run `ghd writers clear`"),
                )
            })?
        };
        Ok((lock, record))
    }

    /// No writes have ever happened when both journal and lock are absent.
    /// Once a lock exists, a missing/corrupt record fails closed.
    pub fn epoch(&self) -> io::Result<u64> {
        self.epoch_at(now()?)
    }

    fn epoch_at(&self, now: u64) -> io::Result<u64> {
        let lock = match File::open(self.directory.join("lock")) {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if self.directory.join("journal").try_exists()? {
                    return Err(invalid("write journal lock is missing"));
                }
                return Ok(0);
            }
            Err(error) => return Err(error),
        };
        lock.lock_shared()?;
        let mut record = self.record()?;
        if !record.active.is_empty() && record.clone().recover(now)? {
            drop(lock);
            let (_lock, current) = self.lock_writer()?;
            record = current;
            if record.recover(now)? {
                self.save(&record)?;
            }
        }
        if !record.active.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "a GitHub write is active; `ghd writers` lists it",
            ));
        }
        Ok(record.epoch)
    }

    /// The writes that hold back the cache, oldest first.
    pub fn writers(&self) -> io::Result<Vec<WriterStatus>> {
        let now = now()?;
        match self.epoch_at(now) {
            Ok(_) => return Ok(Vec::new()),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        let describe = |writer: Writer| {
            let running = writer
                .processes
                .iter()
                .any(|process| process.liveness() == Liveness::Running);
            WriterStatus {
                id: writer.id,
                age_seconds: now.saturating_sub(writer.since),
                state: match (writer.deadline, running) {
                    (0, true) => "running",
                    (0, false) => "unproven",
                    _ => "leased",
                },
                pids: writer.processes.iter().map(Process::pid).collect(),
            }
        };
        Ok(self.record()?.writers.into_iter().map(describe).collect())
    }

    /// Resolve writers that are proven gone, never a live one, and rebuild a
    /// journal whose files were partly deleted or damaged.
    pub fn clear_dead(&self) -> io::Result<Cleared> {
        let now = now()?;
        platform::fs::create_private_dir(&self.directory)?;
        let path = self.directory.join("lock");
        let had_lock = path.try_exists()?;
        let had_journal = self.directory.join("journal").try_exists()?;
        if !had_lock && !had_journal {
            return Ok(Cleared {
                writers: 0,
                repaired: false,
            });
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        lock.lock()?;
        let (mut record, lost) = match self.record() {
            Ok(record) => (record, false),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) =>
            {
                (Record::unknown_history(now), true)
            }
            Err(error) => return Err(error),
        };
        let before = record.active.len();
        record.recover(now)?;
        self.save(&record)?;
        Ok(Cleared {
            writers: before.saturating_sub(record.active.len()) as u64,
            repaired: lost || !had_lock,
        })
    }

    /// How many active writers have named the command they started.
    pub fn named_commands(&self) -> io::Result<usize> {
        let (_lock, record) = self.lock_writer()?;
        Ok(record
            .writers
            .iter()
            .filter(|writer| writer.processes.len() > 1)
            .count())
    }

    pub fn confirm(&self, epoch: u64) -> io::Result<()> {
        if self.epoch()? != epoch {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "GitHub changed while reading; retry the read",
            ));
        }
        Ok(())
    }

    /// Record a write that lasts as long as this process and the command it
    /// names with [`WriteIntent::started`].
    pub fn begin(&self) -> io::Result<WriteIntent> {
        self.begin_at(now()?, 0)
    }

    /// Record a write whose request cannot outlive `lease`, for a long-lived
    /// process whose own exit says nothing about one request.
    pub fn begin_leased(&self, lease: Duration) -> io::Result<WriteIntent> {
        let now = now()?;
        self.begin_at(now, now.saturating_add(lease.as_secs().max(1)))
    }

    fn begin_at(&self, now: u64, deadline: u64) -> io::Result<WriteIntent> {
        let (_lock, mut record) = self.lock_writer()?;
        record.recover(now)?;
        if record.active.len() >= MAX_WRITERS {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "too many outstanding GitHub writes",
            ));
        }
        record.advance()?;
        let id = record.epoch;
        record.active.push(id);
        record.writers.push(Writer {
            id,
            since: now,
            deadline,
            processes: vec![Process::capture(std::process::id())],
        });
        self.save(&record)?;
        Ok(WriteIntent {
            journal: self.clone(),
            id,
        })
    }
}

impl WriteIntent {
    /// The command doing the write is running as `pid`, and may outlive us.
    pub fn started(&self, pid: u32) -> io::Result<()> {
        self.update(|writer| writer.processes.push(Process::capture(pid)))
    }

    /// The outcome is unknown: GitHub may still be applying this write. Keep
    /// the intent for `settle` longer, then let the next reader resolve it.
    pub fn uncertain(self, settle: Duration) -> io::Result<()> {
        let deadline = now()?.saturating_add(settle.as_secs().max(1));
        self.update(|writer| writer.deadline = deadline)
    }

    fn update(&self, change: impl FnOnce(&mut Writer)) -> io::Result<()> {
        let (_lock, mut record) = self.journal.lock_writer()?;
        let Some(writer) = record
            .writers
            .iter_mut()
            .find(|writer| writer.id == self.id)
        else {
            // An older ghd rewrote the journal; the unproven lease covers it.
            return Ok(());
        };
        change(writer);
        self.journal.save(&record)
    }

    /// Call only after the writer stopped or an upstream response proved
    /// completion. The epoch advances even when a reader already resolved
    /// this intent, because reads since then may predate the write.
    pub fn finish(self) -> io::Result<()> {
        let (_lock, mut record) = self.journal.lock_writer()?;
        record.active.retain(|id| *id != self.id);
        record.writers.retain(|writer| writer.id != self.id);
        record.advance()?;
        self.journal.save(&record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_leaves_live_writers_and_removes_dead_ones() {
        let fixture = Fixture::new();
        let live = fixture.0.begin().expect("live writer");
        let mut record = fixture.0.record().expect("journal");
        record.active.push(9);
        record.writers.push(Writer {
            id: 9,
            since: 1,
            deadline: 2,
            processes: Vec::new(),
        });
        fixture.0.save(&record).expect("a lease that ended");
        let cleared = fixture.0.clear_dead().expect("clear");
        assert_eq!(
            cleared,
            Cleared {
                writers: 1,
                repaired: false
            }
        );
        let writers = fixture.0.writers().expect("list");
        assert_eq!(writers.len(), 1);
        assert_eq!(writers[0].state, "running");
        assert_eq!(writers[0].pids, [std::process::id()]);
        live.finish().expect("the live writer can still finish");
        assert_eq!(fixture.0.writers().expect("list"), []);
    }

    #[test]
    fn a_partly_deleted_journal_recovers_without_trusting_old_epochs() {
        for lost in ["lock", "journal"] {
            let fixture = Fixture::new();
            fixture.0.begin().expect("begin").finish().expect("finish");
            let old = fixture.0.epoch().expect("settled");
            std::fs::remove_file(fixture.0.directory.join(lost)).expect("lose a file");
            assert!(fixture.0.epoch().is_err(), "{lost}: fails closed");
            if lost == "journal" {
                assert!(fixture.0.begin().is_err(), "writes are refused");
            }
            assert!(fixture.0.clear_dead().expect("repair").repaired, "{lost}");
            if lost == "journal" {
                assert!(
                    fixture.0.epoch().is_err(),
                    "a write may be running that the journal no longer names"
                );
                let later = now().expect("clock") + UNPROVEN_SECONDS + 1;
                assert!(fixture.0.epoch_at(later).expect("settled") > old);
            }
            let write = fixture.0.begin().expect("writes work again");
            write.finish().expect("finish");
        }
    }
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture(Journal);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "ghd-journal-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            assert!(!path.exists(), "fixture must own a new directory");
            Self(Journal::at(path))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            if self.0.directory.exists() {
                std::fs::remove_dir_all(&self.0.directory).expect("clean journal fixture");
            }
        }
    }

    #[test]
    fn writes_fence_old_reads_across_overlap_and_restart() {
        let fixture = Fixture::new();
        let journal = &fixture.0;
        assert_eq!(journal.epoch().expect("initial"), 0);
        let first = journal.begin().expect("first intent");
        assert!(journal.epoch().is_err());
        let second = journal.begin().expect("overlapping intent");
        first.finish().expect("first complete");
        let restarted = Journal::at(journal.directory.clone());
        assert!(
            restarted.epoch().is_err(),
            "second write still fences reads after restart"
        );
        second.finish().expect("second complete");
        let current = restarted.epoch().expect("idle");
        assert!(current > 0);
        assert!(
            journal.confirm(0).is_err(),
            "pre-write data cannot become authoritative"
        );
        journal.confirm(current).expect("unchanged");
    }

    #[test]
    fn a_lease_ends_an_unresolved_write_without_restoring_old_data() {
        let fixture = Fixture::new();
        let journal = &fixture.0;
        let start = now().expect("clock");
        drop(journal.begin_at(start, start + 90).expect("leased"));
        assert!(journal.epoch_at(start + 89).is_err());
        let after = journal.epoch_at(start + 90).expect("lease ended");
        assert!(after > 1, "reads from before and during the write are old");
        assert!(journal.confirm(0).is_err());
        assert!(journal.confirm(1).is_err());
    }

    #[test]
    fn a_late_finish_still_invalidates_reads_made_after_its_lease() {
        let fixture = Fixture::new();
        let journal = &fixture.0;
        let start = now().expect("clock");
        let intent = journal.begin_at(start, start + 90).expect("leased");
        let between = journal.epoch_at(start + 90).expect("lease ended");
        intent.finish().expect("late completion");
        assert!(journal.confirm(between).is_err());
    }

    #[test]
    fn an_intent_without_an_owner_ends_after_the_unproven_lease() {
        let fixture = Fixture::new();
        let journal = &fixture.0;
        drop(journal.begin().expect("intent"));
        let mut record = journal.record().expect("record");
        record.writers.clear(); // As ghd 0.3.1 and earlier wrote it.
        journal.save(&record).expect("old journal");
        let start = now().expect("clock");
        assert!(journal.epoch_at(start).is_err());
        assert!(journal.epoch_at(start + UNPROVEN_SECONDS / 2).is_err());
        assert!(journal.epoch_at(start + UNPROVEN_SECONDS).is_ok());
    }

    /// The record of ghd 0.3.1, which shares the journal until it is replaced.
    #[derive(Clone, PartialEq, Message)]
    struct OldRecord {
        #[prost(uint32, tag = "1")]
        version: u32,
        #[prost(uint64, tag = "2")]
        epoch: u64,
        #[prost(uint64, repeated, tag = "3")]
        active: Vec<u64>,
    }

    fn rewrite_as_old_ghd(journal: &Journal, change: impl FnOnce(&mut OldRecord)) {
        let path = journal.directory.join("journal");
        let bytes = platform::fs::read_private_file(&path, MAX_RECORD as usize).expect("bytes");
        let mut old = OldRecord::decode(bytes.as_slice()).expect("old ghd reads new records");
        assert_eq!(old.version, 1);
        change(&mut old);
        platform::fs::write_private(&path, &old.encode_to_vec()).expect("old rewrite");
    }

    #[test]
    fn old_and_new_ghd_share_one_journal() {
        let fixture = Fixture::new();
        let journal = &fixture.0;
        let ours = journal.begin().expect("new writer");
        // An old ghd starts its own write, which drops our owner details.
        let mut theirs = 0;
        rewrite_as_old_ghd(journal, |old| {
            assert_eq!(old.active, [1], "old ghd sees and honours our fence");
            old.epoch += 1;
            theirs = old.epoch;
            old.active.push(theirs);
        });
        assert!(journal.epoch().is_err());
        ours.started(std::process::id()).expect("still ours");
        ours.finish().expect("finishes without its owner details");
        assert!(journal.epoch().is_err(), "the old writer still runs");
        // The old ghd finishes: it removes its ID and advances the epoch.
        rewrite_as_old_ghd(journal, |old| {
            assert_eq!(old.active, [theirs]);
            old.active.clear();
            old.epoch += 1;
        });
        assert_eq!(journal.epoch().expect("idle"), 4);
    }

    #[test]
    fn a_reused_pid_does_not_keep_an_intent_alive() {
        let fixture = Fixture::new();
        let journal = &fixture.0;
        let intent = journal.begin().expect("intent");
        intent.started(std::process::id()).expect("command");
        assert!(journal.epoch().is_err(), "both processes run");
        let mut record = journal.record().expect("record");
        for process in &mut record.writers[0].processes {
            process.replaced_for_test();
        }
        journal.save(&record).expect("stale owner");
        assert!(journal.epoch().is_ok());
    }

    #[test]
    fn a_launcher_lost_before_naming_its_child_waits_for_a_possible_child() {
        let fixture = Fixture::new();
        let journal = &fixture.0;
        drop(journal.begin().expect("intent"));
        let mut record = journal.record().expect("record");
        record.writers[0].processes[0].replaced_for_test();
        let since = record.writers[0].since;
        journal.save(&record).expect("dead launcher");
        assert!(journal.epoch_at(since + 1).is_err());
        assert!(journal.epoch_at(since + UNRECORDED_CHILD_SECONDS).is_ok());
    }

    #[test]
    fn a_full_journal_still_fits_its_record_limit() {
        let fixture = Fixture::new();
        let journal = &fixture.0;
        for _ in 0..MAX_WRITERS {
            let intent = journal.begin().expect("intent");
            intent.started(std::process::id()).expect("command");
        }
        assert_eq!(
            journal.begin().err().map(|error| error.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        assert_eq!(
            journal.epoch().err().map(|error| error.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
    }

    #[test]
    fn abandoned_intents_and_corruption_never_restore_cache_authority() {
        let fixture = Fixture::new();
        let journal = &fixture.0;
        let intent = journal.begin().expect("intent recorded before dispatch");
        drop(intent);
        assert!(Journal::at(journal.directory.clone()).epoch().is_err());
        platform::fs::write_private(&journal.directory.join("journal"), b"corrupt")
            .expect("corrupt fixture");
        assert!(journal.epoch().is_err());
        assert!(
            journal.begin().is_err(),
            "do not overwrite corrupt write custody"
        );
    }
}
