//! Process CPU time, shared by the worker and its measurement harness.
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

/// Shared with automatic-work admission. Recovery leaves room for the next
/// request instead of loading and shedding at the same memory boundary.
pub const MEMORY_RESERVE_BYTES: u64 = (8 * 1024 * 1024 * 1024_u64).div_ceil(10);
pub const MEMORY_RECOVERY_BYTES: u64 = MEMORY_RESERVE_BYTES + 256 * 1024 * 1024;
const MEMORY_COOLDOWN_MS: u64 = 15_000;
const MEMORY_STABLE_MS: u64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvailableMemory {
    pub physical_bytes: u64,
    pub commit_bytes: u64,
}

impl AvailableMemory {
    pub fn admits(self, additional_peak: u64) -> bool {
        memory_admits(self.physical_bytes, additional_peak)
            && memory_admits(self.commit_bytes, additional_peak)
    }

    pub fn minimum(self) -> u64 {
        self.physical_bytes.min(self.commit_bytes)
    }

    pub fn with_reclaimed(self, bytes: u64) -> Self {
        Self {
            physical_bytes: self.physical_bytes.saturating_add(bytes),
            commit_bytes: self.commit_bytes.saturating_add(bytes),
        }
    }
}

/// Both counters come from the same system-wide sample. Private working-set
/// trimming alone does not establish that a model's committed memory was freed.
pub fn available_memory() -> Option<AvailableMemory> {
    let mut info = PERFORMANCE_INFORMATION {
        cb: std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32,
        ..Default::default()
    };
    // SAFETY: the initialized output has the documented size; the API retains
    // no pointer and does not acquire a worker or database resource.
    unsafe {
        GetPerformanceInfo(
            &mut info,
            std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32,
        )
    }
    .ok()?;
    let page_size = info.PageSize as u64;
    (page_size > 0).then(|| AvailableMemory {
        physical_bytes: (info.PhysicalAvailable as u64).saturating_mul(page_size),
        commit_bytes: (info.CommitLimit.saturating_sub(info.CommitTotal) as u64)
            .saturating_mul(page_size),
    })
}

/// In-memory retreat survives worker replacement. Recovery needs a cooldown
/// followed by fresh, stable samples; a single high reading cannot reopen it.
#[derive(Debug, Default)]
#[allow(dead_code)] // Desktop recovery shares the worker's memory thresholds.
pub struct MemoryRecovery {
    cooldown_until_ms: Option<u64>,
    stable_since_ms: Option<u64>,
    sampled_at_ms: Option<u64>,
}

#[allow(dead_code)]
impl MemoryRecovery {
    pub fn defer(&mut self, now: u64) {
        self.cooldown_until_ms = Some(now.saturating_add(MEMORY_COOLDOWN_MS));
        self.stable_since_ms = None;
    }

    pub fn observe(&mut self, now: u64, memory: Option<AvailableMemory>) {
        if self
            .sampled_at_ms
            .is_none_or(|at| now.saturating_sub(at) > 2_000)
        {
            self.stable_since_ms = None;
        }
        self.sampled_at_ms = Some(now);
        let Some(memory) = memory else {
            self.stable_since_ms = None;
            return;
        };
        if memory.minimum() < MEMORY_RESERVE_BYTES {
            self.defer(now);
        } else if let Some(until) = self.cooldown_until_ms {
            if now >= until && memory.minimum() >= MEMORY_RECOVERY_BYTES {
                let since = *self.stable_since_ms.get_or_insert(now);
                if now.saturating_sub(since) >= MEMORY_STABLE_MS {
                    self.cooldown_until_ms = None;
                    self.stable_since_ms = None;
                }
            } else {
                self.stable_since_ms = None;
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.cooldown_until_ms.is_some()
    }
}

pub fn memory_admits(available: u64, additional_peak: u64) -> bool {
    let extra = (u128::from(additional_peak) * 115).div_ceil(100);
    u128::from(available) >= extra + u128::from(MEMORY_RESERVE_BYTES)
}

#[derive(Default)]
pub struct MemoryPressure {
    shedding: bool,
}

impl MemoryPressure {
    pub fn observe(&mut self, available: Option<u64>) -> bool {
        if let Some(available) = available {
            if available < MEMORY_RESERVE_BYTES {
                self.shedding = true;
            } else if available >= MEMORY_RECOVERY_BYTES {
                self.shedding = false;
            }
        }
        self.shedding
    }
}

#[allow(dead_code)] // The OCR worker shares this module for CPU timing only.
pub fn memory_pressure() -> bool {
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: the initialized struct has the required size and a writable pointer.
    unsafe { GlobalMemoryStatusEx(&mut status) }.is_ok() && should_shed_sessions(&status)
}

fn should_shed_sessions(status: &MEMORYSTATUSEX) -> bool {
    // A high percentage on a large machine can still leave ample physical RAM.
    // Keep an absolute reserve rather than repeatedly evicting recent models;
    // The supervisor and worker must agree on this reserve.
    status.ullAvailPhys < MEMORY_RESERVE_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_memory_percentage_with_available_ram_keeps_model_sessions() {
        let status = MEMORYSTATUSEX {
            dwMemoryLoad: 95,
            ullAvailPhys: 2 * 1024 * 1024 * 1024,
            ..Default::default()
        };
        assert!(!should_shed_sessions(&status));
    }

    #[test]
    fn low_available_ram_sheds_sessions_even_without_a_high_percentage() {
        let mut status = MEMORYSTATUSEX {
            dwMemoryLoad: 50,
            ullAvailPhys: 768 * 1024 * 1024,
            ..Default::default()
        };
        assert!(should_shed_sessions(&status));
        status.ullAvailPhys = 1024 * 1024 * 1024;
        assert!(!should_shed_sessions(&status));
    }

    #[test]
    fn pressure_recovers_above_the_admission_reserve_without_threshold_flapping() {
        let mut pressure = MemoryPressure::default();
        assert!(!pressure.observe(Some(MEMORY_RESERVE_BYTES)));
        assert!(pressure.observe(Some(MEMORY_RESERVE_BYTES - 1)));
        assert!(pressure.observe(Some(MEMORY_RESERVE_BYTES + 64 * 1024 * 1024)));
        assert!(pressure.observe(None));
        assert!(!pressure.observe(Some(MEMORY_RECOVERY_BYTES)));
        assert!(!pressure.observe(Some(MEMORY_RESERVE_BYTES + 1)));
    }

    #[test]
    fn cold_admission_needs_both_physical_ram_and_system_commit_headroom() {
        let plentiful = AvailableMemory {
            physical_bytes: 4 << 30,
            commit_bytes: 4 << 30,
        };
        assert!(plentiful.admits(256 << 20));
        assert!(!AvailableMemory {
            commit_bytes: MEMORY_RESERVE_BYTES,
            ..plentiful
        }
        .admits(256 << 20));
        assert!(!AvailableMemory {
            physical_bytes: MEMORY_RESERVE_BYTES,
            ..plentiful
        }
        .admits(256 << 20));
    }

    #[test]
    fn memory_recovery_needs_fresh_samples_after_its_cooldown() {
        let mut recovery = MemoryRecovery::default();
        let mut memory = AvailableMemory {
            physical_bytes: MEMORY_RESERVE_BYTES - 1,
            commit_bytes: 4 << 30,
        };
        recovery.observe(0, Some(memory));
        assert!(recovery.is_active());
        memory.physical_bytes = MEMORY_RECOVERY_BYTES;
        for second in 1..=24 {
            recovery.observe(second * 1000, Some(memory));
            assert!(recovery.is_active());
        }
        recovery.observe(25_000, Some(memory));
        assert!(!recovery.is_active());

        recovery.defer(30_000);
        for second in 45..=49 {
            recovery.observe(second * 1000, Some(memory));
        }
        recovery.observe(50_000, None);
        for second in 51..=60 {
            recovery.observe(second * 1000, Some(memory));
            assert!(recovery.is_active());
        }
        recovery.observe(61_000, Some(memory));
        assert!(!recovery.is_active());
    }
}

pub fn cpu_ms() -> f64 {
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: GetCurrentProcess is a borrowed pseudo-handle and all four
    // pointers refer to initialized writable FILETIME structures.
    if unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    }
    .is_err()
    {
        return f64::NAN;
    }
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    (ticks(kernel) + ticks(user)) as f64 / 10_000.0
}
