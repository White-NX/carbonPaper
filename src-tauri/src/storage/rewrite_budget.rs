//! Shared pacing for online rewrites. A permit is acquired before database or
//! maintenance locks; its next delay is paid only after those locks are released.
use super::connection::{ActivityGate, ForegroundReads};
use rusqlite::{ffi, types::ValueRef, Connection};
use std::cell::Cell;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;
const FOREGROUND_WINDOW: Duration = Duration::from_secs(2);

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct RewriteIo {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub active_time: Duration,
    incomplete: bool,
}

thread_local! {
    // A synchronous rewrite permit cannot leave its owning thread. Database
    // guards on other threads never add foreground/capture I/O to this batch.
    static REWRITE_IO: Cell<Option<RewriteIo>> = const { Cell::new(None) };
}

fn update_io(update: impl FnOnce(&mut RewriteIo)) {
    REWRITE_IO.with(|slot| {
        if let Some(mut accounting) = slot.get() {
            update(&mut accounting);
            slot.set(Some(accounting));
        }
    });
}

/// Wall time within file/SQLite operations that did I/O. This includes cached
/// transfers and SQLCipher page processing, and excludes waits for the DB mutex.
pub(super) fn charge_io(read_bytes: u64, write_bytes: u64, active_time: Duration) {
    update_io(|io| {
        io.read_bytes = io.read_bytes.saturating_add(read_bytes);
        io.write_bytes = io.write_bytes.saturating_add(write_bytes);
        io.active_time += active_time;
    });
}

/// Sample only while the named guard exclusively owns its SQLite connection.
/// Leaving the mutex for CNG preparation ends the sample, so other users of the
/// same connection are not charged to maintenance when it reacquires the mutex.
pub(super) struct ConnectionIoSample {
    connection: usize,
    before: [u32; 2],
    page_bytes: u64,
}

impl ConnectionIoSample {
    pub(super) fn begin(conn: Option<&Connection>) -> Option<Self> {
        if !REWRITE_IO.with(|slot| slot.get().is_some()) {
            return None;
        }
        let sample = conn.and_then(|conn| {
            let before = page_counters(conn)?;
            // SQLCipher maps page_size to cipher_page_size and returns decimal
            // TEXT; ordinary SQLite returns INTEGER. Accept both engine forms.
            let page_bytes = conn
                .pragma_query_value(None, "page_size", |row| {
                    Ok(match row.get_ref(0)? {
                        ValueRef::Integer(bytes) => u64::try_from(bytes).ok(),
                        ValueRef::Text(bytes) => std::str::from_utf8(bytes)
                            .ok()
                            .and_then(|value| value.parse::<u64>().ok()),
                        _ => None,
                    })
                })
                .ok()??;
            if !(512..=65_536).contains(&page_bytes) || !page_bytes.is_power_of_two() {
                return None;
            }
            // SAFETY: the named guard owns and retains this live connection.
            let connection = unsafe { conn.handle() } as usize;
            Some(Self {
                connection,
                before,
                page_bytes,
            })
        });
        if sample.is_none() {
            update_io(|io| io.incomplete = true);
        }
        sample
    }

    pub(super) fn finish(self, conn: Option<&Connection>, held: Duration) {
        let after = conn.and_then(|conn| {
            // A database replacement must never mix counters from two files.
            // SAFETY: the guard still owns the currently live connection.
            if unsafe { conn.handle() } as usize != self.connection {
                return None;
            }
            page_counters(conn)
        });
        if let Some(after) = after {
            let reads = u64::from(after[0].wrapping_sub(self.before[0]));
            let writes = u64::from(after[1].wrapping_sub(self.before[1]));
            // Cache misses are logical page reads, including OS cache hits.
            // Reserve three transfers per write for journal/WAL and later
            // checkpoint traffic. This is a conservative page-I/O estimate,
            // not a physical-disk counter or a filesystem throughput cap.
            if reads != 0 || writes != 0 {
                charge_io(reads * self.page_bytes, writes * 3 * self.page_bytes, held);
            }
        } else {
            update_io(|io| io.incomplete = true);
        }
    }
}

fn page_counters(conn: &Connection) -> Option<[u32; 2]> {
    let mut values = [0; 2];
    for (value, operation) in values.iter_mut().zip([
        ffi::SQLITE_DBSTATUS_CACHE_MISS,
        ffi::SQLITE_DBSTATUS_CACHE_WRITE,
    ]) {
        let (mut current, mut highwater) = (0, 0);
        // SAFETY: the caller exclusively owns this connection, and both output
        // pointers remain live. Do not reset counters used by other diagnostics.
        if unsafe {
            ffi::sqlite3_db_status(conn.handle(), operation, &mut current, &mut highwater, 0)
        } != ffi::SQLITE_OK
        {
            return None;
        }
        *value = current as u32;
    }
    Some(values)
}

#[derive(Default)]
struct BudgetState {
    finished: Option<Instant>,
    idle_rest: Duration,
    recent_rest: Duration,
    active_rest: Duration,
}

impl BudgetState {
    fn charge(&mut self, now: Instant, elapsed: Duration, usage: RewriteUsage) {
        self.finished = Some(now);
        self.idle_rest = batch_delay(elapsed, usage, ForegroundReads::Idle);
        self.recent_rest = batch_delay(elapsed, usage, ForegroundReads::Recent);
        self.active_rest = batch_delay(elapsed, usage, ForegroundReads::Active);
    }

    fn remaining(&self, now: Instant, reads: ForegroundReads) -> Duration {
        let rest = match reads {
            ForegroundReads::Active => self.active_rest,
            ForegroundReads::Recent => self.recent_rest,
            ForegroundReads::Idle => self.idle_rest,
        };
        self.finished.map_or(Duration::ZERO, |finished| {
            rest.saturating_sub(now.saturating_duration_since(finished))
        })
    }
}

#[derive(Default)]
pub(super) struct RewriteBudget {
    state: Mutex<BudgetState>,
}

impl RewriteBudget {
    pub(super) fn acquire(&self, activity: &ActivityGate) -> Option<RewritePermit<'_>> {
        let queued = Instant::now();
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let queue_wait = queued.elapsed();
        loop {
            if crate::IS_QUITTING.load(Ordering::Relaxed)
                || crate::IS_UPDATING.load(Ordering::Relaxed)
            {
                return None;
            }
            let delay =
                state.remaining(Instant::now(), activity.foreground_reads(FOREGROUND_WINDOW));
            if delay.is_zero() {
                break;
            }
            std::thread::sleep(delay.min(Duration::from_millis(100)));
        }
        REWRITE_IO.with(|slot| {
            debug_assert!(slot.get().is_none(), "rewrite permits cannot be nested");
            slot.set(Some(RewriteIo::default()));
        });
        Some(RewritePermit {
            state,
            queue_wait,
            started: Instant::now(),
            cpu_before: thread_cpu_time(),
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct RewriteUsage {
    pub(super) io: RewriteIo,
    pub(super) cpu_time: Option<Duration>,
}

/// Serializes both rewrite workers, including cooldown, without holding any
/// database or maintenance lock. MutexGuard also keeps accounting on one thread.
pub(super) struct RewritePermit<'a> {
    state: MutexGuard<'a, BudgetState>,
    pub(super) queue_wait: Duration,
    started: Instant,
    cpu_before: Option<Duration>,
}

impl RewritePermit<'_> {
    pub(super) fn usage(&self) -> RewriteUsage {
        RewriteUsage {
            io: REWRITE_IO
                .with(Cell::get)
                .expect("live rewrite permit owns I/O accounting"),
            cpu_time: self
                .cpu_before
                .zip(thread_cpu_time())
                .map(|(before, after)| after.saturating_sub(before)),
        }
    }
}

impl Drop for RewritePermit<'_> {
    fn drop(&mut self) {
        let usage = self.usage();
        REWRITE_IO.with(|slot| slot.set(None));
        self.state
            .charge(Instant::now(), self.started.elapsed(), usage);
    }
}

fn batch_delay(elapsed: Duration, usage: RewriteUsage, reads: ForegroundReads) -> Duration {
    // Share one core and measured I/O service time in quarters. A completed
    // query leaves headroom for the next one without reserving the active
    // reader's entire share. Writes also reserve journal/checkpoint bandwidth.
    let (duty_quarters, read_rate, write_rate, minimum_rest_ms) = match reads {
        ForegroundReads::Active => (1, 16 * MIB, 4 * MIB, 10),
        ForegroundReads::Recent => (2, 32 * MIB, 8 * MIB, 5),
        ForegroundReads::Idle => (3, 64 * MIB, 16 * MIB, 2),
    };
    let duty_interval = |active: Duration| active.saturating_mul(4) / duty_quarters;
    let cpu = duty_interval(usage.cpu_time.unwrap_or(elapsed));
    let io = duty_interval(if usage.io.incomplete {
        elapsed
    } else {
        usage.io.active_time
    });
    // Fast OS-cache hits still transfer bytes and churn the file/page working
    // set. A byte budget keeps them bounded even when service time is tiny.
    let reads = Duration::from_secs_f64(usage.io.read_bytes as f64 / read_rate as f64);
    let writes = Duration::from_secs_f64(usage.io.write_bytes as f64 / write_rate as f64);
    cpu.max(io)
        .max(reads)
        .max(writes)
        .saturating_sub(elapsed)
        .max(Duration::from_millis(minimum_rest_ms))
}

fn thread_cpu_time() -> Option<Duration> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
        let (mut creation, mut exit, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: the borrowed thread pseudo-handle stays valid on this thread
        // and all output values have the documented FILETIME layout and size.
        unsafe {
            GetThreadTimes(
                GetCurrentThread(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        }
        .ok()?;
        let ticks =
            |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        Some(Duration::from_nanos(
            ticks(kernel)
                .saturating_add(ticks(user))
                .saturating_mul(100),
        ))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_samples_exclude_other_threads_between_rewrite_locks() {
        use crate::{credential_manager::CredentialManagerState, storage::StorageState};
        use std::sync::Arc;

        let directory = tempfile::tempdir().unwrap();
        let storage = Arc::new(StorageState::new(
            directory.path().to_path_buf(),
            Arc::new(CredentialManagerState::new(directory.path().to_path_buf())),
        ));
        let conn = Connection::open(directory.path().join("budget.db")).unwrap();
        super::super::connection::configure_sqlcipher_connection(&conn, &[7; 32]).unwrap();
        conn.execute_batch(
            "PRAGMA cache_size=-16;
            CREATE TABLE budget_payload(id INTEGER PRIMARY KEY,body BLOB);
            WITH RECURSIVE items(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM items WHERE n<64)
            INSERT INTO budget_payload SELECT n,randomblob(4096) FROM items;",
        )
        .unwrap();
        *storage.db.lock().unwrap() = Some(conn);
        let permit = storage
            .rewrite_budget
            .acquire(&storage.foreground_db_activity)
            .unwrap();
        let noisy_storage = storage.clone();
        std::thread::spawn(move || {
            let guard = noisy_storage
                .get_connection_named("unrelated_reader")
                .unwrap();
            let bytes: i64 = guard
                .as_ref()
                .unwrap()
                .query_row(
                    "SELECT SUM(length(hex(body))/2) FROM budget_payload",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(bytes, 64 * 4096);
        })
        .join()
        .unwrap();
        let io_bytes = || {
            let io = permit.usage().io;
            io.read_bytes + io.write_bytes
        };
        assert_eq!(io_bytes(), 0);
        {
            let guard = storage.get_connection_named("rewrite_reader").unwrap();
            // Blob length can be answered from cached record headers. Force a
            // cold payload read rather than assuming an advisory cache limit
            // evicted those headers under every parallel test workload.
            guard.as_ref().unwrap().release_memory().unwrap();
            let bytes: i64 = guard
                .as_ref()
                .unwrap()
                .query_row(
                    "SELECT SUM(length(hex(body))/2) FROM budget_payload",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(bytes, 64 * 4096);
        }
        let owned_bytes = io_bytes();
        assert!(permit.usage().io.active_time > Duration::ZERO);
        assert!(
            owned_bytes > 0,
            "bounded SQLite cache must report owned page reads"
        );
        let noisy_storage = storage.clone();
        std::thread::spawn(move || {
            let guard = noisy_storage
                .get_connection_named("unrelated_writer")
                .unwrap();
            guard
                .as_ref()
                .unwrap()
                .execute(
                    "UPDATE budget_payload SET body=randomblob(4096) WHERE id=1",
                    [],
                )
                .unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(io_bytes(), owned_bytes);
        {
            let guard = storage.get_connection_named("rewrite_writer").unwrap();
            guard
                .as_ref()
                .unwrap()
                .execute(
                    "UPDATE budget_payload SET body=randomblob(4096) WHERE id=2",
                    [],
                )
                .unwrap();
        }
        assert!(io_bytes() > owned_bytes);
    }

    #[test]
    fn waiting_for_locks_or_cng_does_not_generate_more_cpu_debt() {
        let busy = RewriteUsage {
            cpu_time: Some(Duration::from_millis(90)),
            io: RewriteIo::default(),
        };
        assert_eq!(
            batch_delay(Duration::from_millis(100), busy, ForegroundReads::Idle),
            Duration::from_millis(20)
        );
        assert_eq!(
            batch_delay(Duration::from_millis(100), busy, ForegroundReads::Active),
            Duration::from_millis(260)
        );
        assert_eq!(
            batch_delay(Duration::from_secs(1), busy, ForegroundReads::Idle),
            Duration::from_millis(2)
        );
        assert_eq!(
            batch_delay(Duration::from_secs(1), busy, ForegroundReads::Active),
            Duration::from_millis(10)
        );

        let unavailable = RewriteUsage {
            cpu_time: None,
            io: RewriteIo {
                incomplete: true,
                ..Default::default()
            },
        };
        assert_eq!(
            batch_delay(
                Duration::from_millis(210),
                unavailable,
                ForegroundReads::Idle
            ),
            Duration::from_millis(70)
        );
        assert_eq!(
            batch_delay(
                Duration::from_millis(200),
                unavailable,
                ForegroundReads::Active
            ),
            Duration::from_millis(600)
        );
    }

    #[test]
    fn shared_budget_has_no_idle_credit_and_foreground_work_still_has_a_deadline() {
        let now = Instant::now();
        let elapsed = Duration::from_millis(100);
        let usage = RewriteUsage {
            io: RewriteIo {
                write_bytes: 16 * 1024 * 1024,
                ..Default::default()
            },
            cpu_time: Some(Duration::ZERO),
        };
        let mut state = BudgetState::default();
        state.charge(now, elapsed, usage);
        assert_eq!(
            state.remaining(now, ForegroundReads::Idle),
            Duration::from_millis(900)
        );
        assert_eq!(
            state.remaining(now, ForegroundReads::Active),
            Duration::from_millis(3900)
        );
        let later = now + Duration::from_secs(1);
        assert_eq!(
            state.remaining(later, ForegroundReads::Recent),
            Duration::from_millis(900)
        );
        assert_eq!(
            state.remaining(later, ForegroundReads::Idle),
            Duration::ZERO
        );
        assert_eq!(
            state.remaining(later, ForegroundReads::Active),
            Duration::from_millis(2900)
        );
        let after_idle = now + Duration::from_secs(3600);
        assert_eq!(
            state.remaining(after_idle, ForegroundReads::Active),
            Duration::ZERO
        );
        state.charge(after_idle, elapsed, usage);
        assert_eq!(
            state.remaining(after_idle, ForegroundReads::Idle),
            Duration::from_millis(900)
        );
    }

    #[test]
    fn large_cached_reads_pay_a_byte_budget_and_slow_storage_still_pays_service_time() {
        let delay = |service_ms, elapsed_ms, foreground| {
            batch_delay(
                Duration::from_millis(elapsed_ms),
                RewriteUsage {
                    io: RewriteIo {
                        read_bytes: 176 * 1024 * 1024,
                        active_time: Duration::from_millis(service_ms),
                        ..Default::default()
                    },
                    cpu_time: Some(Duration::ZERO),
                },
                foreground,
            )
        };
        assert_eq!(
            delay(6, 20, ForegroundReads::Idle),
            Duration::from_millis(2730)
        );
        assert_eq!(
            delay(6, 20, ForegroundReads::Active),
            Duration::from_millis(10980)
        );
        assert_eq!(
            delay(300, 300, ForegroundReads::Idle),
            Duration::from_millis(2450)
        );
        assert_eq!(
            delay(300, 300, ForegroundReads::Recent),
            Duration::from_millis(5200)
        );
        assert_eq!(
            delay(300, 300, ForegroundReads::Active),
            Duration::from_millis(10700)
        );
        assert_eq!(
            delay(6000, 6000, ForegroundReads::Idle),
            Duration::from_secs(2)
        );
        assert_eq!(
            delay(6000, 6000, ForegroundReads::Active),
            Duration::from_secs(18)
        );
    }
}
