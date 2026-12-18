//! Process CPU time, shared by the worker and its measurement harness.
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

/// Shared with automatic-work admission. Recovery leaves room for the next
/// request instead of loading and shedding at the same memory boundary.
pub const MEMORY_RESERVE_BYTES: u64 = (8 * 1024 * 1024 * 1024_u64).div_ceil(10);
const MEMORY_RECOVERY_BYTES: u64 = MEMORY_RESERVE_BYTES + 256 * 1024 * 1024;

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

pub fn available_memory_bytes() -> Option<u64> {
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: the initialized struct has the required size and a writable pointer.
    unsafe { GlobalMemoryStatusEx(&mut status) }
        .is_ok()
        .then_some(status.ullAvailPhys)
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
