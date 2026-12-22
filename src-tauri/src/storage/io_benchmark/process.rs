//! Auxiliary worker counters. Disk bytes and all-device transfer bytes have
//! different boundaries and must never be added to successful SQLite writes.
use serde_json::{json, Value};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessIoCounters, IO_COUNTERS};

pub struct Counters {
    io: IO_COUNTERS,
    disk: Option<[u64; 3]>,
}
impl Counters {
    pub fn read() -> Self {
        let mut io = IO_COUNTERS::default();
        // SAFETY: current process pseudo-handle and writable stack output.
        unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut io) }.unwrap();
        Self { io, disk: disk() }
    }
    pub fn delta(&self, before: &Self) -> Value {
        let disk = self.disk.zip(before.disk).and_then(|(end, start)| {
            let [bytes, writes, flushes] = [
                end[0].checked_sub(start[0])?,
                end[1].checked_sub(start[1])?,
                end[2].checked_sub(start[2])?,
            ];
            Some(json!({"bytes":bytes,"writes":writes,"flushes":flushes}))
        });
        json!({"disk":disk,"all_io_write_bytes":self.io.WriteTransferCount-before.io.WriteTransferCount,
            "all_io_writes":self.io.WriteOperationCount-before.io.WriteOperationCount})
    }
}

// Optional Windows 11 24H2+ x64 SystemProcessInformation trailer used by
// the local disk studies. Reject unsupported or unexpected layouts.
fn disk() -> Option<[u64; 3]> {
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(class: u32, data: *mut u64, size: u32, used: *mut u32) -> i32;
        fn RtlGetVersion(data: *mut u32) -> i32;
    }
    let mut version = [0u32; 71];
    version[0] = 284;
    // SAFETY: OSVERSIONINFOW has size 284 and alignment 4.
    if !cfg!(target_arch = "x86_64")
        || unsafe { RtlGetVersion(version.as_mut_ptr()) } != 0
        || version[1] != 10
        || version[3] < 26100
    {
        return None;
    }
    let mut data = vec![0u64; 128 * 1024];
    let mut used = 0;
    loop {
        // SAFETY: buffer is 8-aligned, capacity in bytes is the supplied size.
        let status = unsafe {
            NtQuerySystemInformation(5, data.as_mut_ptr(), (data.len() * 8) as u32, &mut used)
        };
        if status as u32 == 0xc0000004 && data.len() < 2 * 1024 * 1024 {
            data.resize(2 * data.len(), 0);
            continue;
        }
        if status < 0 || used == 0 || used % 8 != 0 {
            return None;
        }
        break;
    }
    let mut rows = data.get(..used as usize / 8)?;
    loop {
        let next = (*rows.first()? as u32) as usize;
        if next % 8 != 0 {
            return None;
        }
        let row = if next == 0 {
            rows
        } else {
            rows.get(..next / 8)?
        };
        if *row.get(10)? == u64::from(std::process::id()) {
            let offset = 32 + 10 * (row[0] >> 32) as usize;
            let name = (row[8] as usize).checked_sub(row.as_ptr() as usize)?;
            let len = (row[7] >> 16) as u16;
            if name < (offset + 5) * 8 || name.checked_add(len as usize)? > row.len() * 8 {
                return None;
            }
            let d = row.get(offset..offset + 5)?;
            return Some([d[1], d[3], d[4]]);
        }
        if next == 0 {
            return None;
        }
        rows = rows.get(next / 8..)?;
    }
}
