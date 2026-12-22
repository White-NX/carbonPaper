//! A short, database-only calibration in the worker. No ETL, persisted paths,
//! global kernel logger, elevation prompt or stopping someone else's session.
use super::meter;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    mem,
    path::Path,
    ptr,
    sync::{LazyLock, Mutex},
    thread,
};
use windows_sys::{core::GUID, Win32::System::Diagnostics::Etw::*};

const FILE: GUID = GUID::from_u128(0xedd08927_9cc4_4e65_b970_c2560fb5c289);
static TRACE: LazyLock<Mutex<Trace>> = LazyLock::new(Default::default);

#[derive(Default)]
struct Trace {
    objects: BTreeMap<u64, &'static str>,
    files: BTreeMap<&'static str, u64>,
    flags: BTreeMap<String, (u64, u64)>,
    unknown: u64,
    other: u64,
    paging: u64,
    // Only the tiny calibration retains request order. Never emit pointers.
    requests: Vec<(String, u64, u64)>,
    previous_unflagged: Option<(u64, u64, u64)>,
    repeated_bytes: u64,
    repeats: u64,
}

fn number(bytes: &[u8], at: usize, len: usize) -> Option<u64> {
    let part = bytes.get(at..at + len)?;
    let mut value = [0; 8];
    value[..len].copy_from_slice(part);
    Some(u64::from_le_bytes(value))
}

impl Trace {
    // Microsoft-Windows-Kernel-File manifest Create (12), Write (16).
    // v0 has pointer-sized thread IDs. v1 moves a DWORD issuing TID
    // after the pointers. FileObject is valid until the next Create reuses it.
    fn observe(&mut self, id: u16, version: u8, w: usize, bytes: &[u8]) -> Option<()> {
        let v1 = match version {
            0 => false,
            1 => true,
            _ => return None,
        };
        let object_at = if v1 { w } else { 2 * w };
        if id == 12 {
            self.previous_unflagged = None;
            let key = number(bytes, object_at, w)?;
            self.objects.remove(&key);
            let name_at = if v1 { 2 * w + 16 } else { 3 * w + 12 };
            let wide: Vec<u16> = bytes
                .get(name_at..)?
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .take_while(|v| *v != 0)
                .collect();
            let path = String::from_utf16_lossy(&wide);
            let leaf = path.rsplit('\\').next()?;
            for name in [
                "calibration.db",
                "calibration.db-wal",
                "calibration.db-journal",
            ] {
                if leaf.eq_ignore_ascii_case(name) {
                    self.objects.insert(key, name);
                }
            }
        } else {
            let key = number(bytes, 8 + object_at, w)?;
            let size_at = if v1 { 12 + 3 * w } else { 8 + 4 * w };
            let size = number(bytes, size_at, 4)?;
            let flags = number(bytes, size_at + 4, 4)?;
            let Some(name) = self.objects.get(&key) else {
                self.other += size;
                return Some(());
            };
            let bin = self.flags.entry(format!("0x{flags:x}")).or_default();
            bin.0 += 1;
            bin.1 += size;
            if flags & 2 != 0 {
                // IRP_PAGING_IO
                self.paging += size;
            } else {
                let offset = number(bytes, 0, 8)?;
                // Local probe traces show an unflagged event immediately
                // followed by 0x60a00 for the same object and byte range.
                // Count these pairs separately. Require the entire remaining
                // event sequence to agree with xWrite, including WAL reuse.
                let range = (key, offset, size);
                if self.previous_unflagged.take() == Some(range) && flags == 0x60a00 {
                    self.repeated_bytes += size;
                    self.repeats += 1;
                    return Some(());
                }
                if flags == 0 {
                    self.previous_unflagged = Some(range);
                }
                *self.files.entry(*name).or_default() += size;
                self.requests.push((name.to_string(), offset, size));
            }
        }
        Some(())
    }
}

unsafe extern "system" fn event(record: *mut EVENT_RECORD) {
    // SAFETY: ProcessTrace holds the event and its documented payload live
    // until this callback returns. Retain no addresses or event buffers.
    let r = unsafe { &*record };
    let h = &r.EventHeader;
    let g = h.ProviderId;
    let id = h.EventDescriptor.Id;
    if h.ProcessId != std::process::id()
        || !matches!(id, 12 | 16)
        || (g.data1, g.data2, g.data3, g.data4) != (FILE.data1, FILE.data2, FILE.data3, FILE.data4)
    {
        return;
    }
    let width = if h.Flags as u32 & EVENT_HEADER_FLAG_32_BIT_HEADER != 0 {
        4
    } else {
        8
    };
    let mut trace = TRACE.lock().unwrap_or_else(|e| e.into_inner());
    if r.UserData.is_null() {
        trace.unknown += 1;
        return;
    }
    // SAFETY: non-null, length-delimited callback data with byte alignment.
    let bytes =
        unsafe { std::slice::from_raw_parts(r.UserData.cast::<u8>(), r.UserDataLength as usize) };
    if trace
        .observe(id, h.EventDescriptor.Version, width, bytes)
        .is_none()
    {
        trace.unknown += 1;
    }
}

#[repr(C)]
struct Properties {
    data: EVENT_TRACE_PROPERTIES,
    name: [u16; 256],
}
struct Session {
    properties: Box<Properties>,
    logger: CONTROLTRACE_HANDLE,
    reader: Option<(PROCESSTRACE_HANDLE, thread::JoinHandle<u32>)>,
}

impl Session {
    fn start() -> Result<Self, String> {
        let mut name: Vec<u16> = format!(
            "CarbonPaper-IO-{}-{:x}\0",
            std::process::id(),
            rand::random::<u64>()
        )
        .encode_utf16()
        .collect();
        // SAFETY: zero initializes the Windows input/output structures and
        // unused pointers. Name space follows the header in the same allocation.
        let mut properties: Box<Properties> = Box::new(unsafe { mem::zeroed() });
        let data = &mut properties.data;
        data.Wnode.BufferSize = mem::size_of::<Properties>() as u32;
        data.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        data.Wnode.ClientContext = 1;
        data.LoggerNameOffset = mem::size_of::<EVENT_TRACE_PROPERTIES>() as u32;
        data.LogFileMode = EVENT_TRACE_REAL_TIME_MODE | EVENT_TRACE_NO_PER_PROCESSOR_BUFFERING;
        data.BufferSize = 64;
        data.MinimumBuffers = 4;
        data.MaximumBuffers = 16;
        let mut logger = CONTROLTRACE_HANDLE { Value: 0 };
        // SAFETY: buffers above remain valid for each synchronous Win32 call.
        let status = unsafe { StartTraceW(&mut logger, name.as_ptr(), data) };
        if status != 0 {
            return Err(format!("StartTraceW: {status}"));
        }
        let mut session = Self {
            properties,
            logger,
            reader: None,
        };
        let pid = std::process::id();
        let mut descriptor = EVENT_FILTER_DESCRIPTOR {
            Ptr: ptr::from_ref(&pid) as u64,
            Size: 4,
            Type: EVENT_FILTER_TYPE_PID,
        };
        // SAFETY: zero is the documented default for unused properties.
        let mut params: ENABLE_TRACE_PARAMETERS = unsafe { mem::zeroed() };
        params.Version = ENABLE_TRACE_PARAMETERS_VERSION_2;
        params.EnableFilterDesc = &mut descriptor;
        params.FilterDescCount = 1;
        // SAFETY: PID and filter remain live until synchronous enable returns.
        let status = unsafe {
            EnableTraceEx2(
                logger,
                &FILE,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER,
                4,
                0x280, // Create + Write only
                0,
                3000,
                &params,
            )
        };
        if status != 0 {
            return Err(format!("EnableTraceEx2: {status}"));
        }
        // SAFETY: OpenTrace consumes the logger name and copies the static
        // callback. It borrows no Rust context across thread boundaries.
        let reader = unsafe {
            let mut input: EVENT_TRACE_LOGFILEW = mem::zeroed();
            input.LoggerName = name.as_mut_ptr();
            input.Anonymous1.ProcessTraceMode =
                PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
            input.Anonymous2.EventRecordCallback = Some(event);
            OpenTraceW(&mut input)
        };
        if reader.Value == u64::MAX {
            return Err(format!("OpenTraceW: {}", std::io::Error::last_os_error()));
        }
        let task = thread::spawn(move || {
            // SAFETY: owned reader stays open until the processing thread joins.
            unsafe { ProcessTrace(&reader, 1, ptr::null(), ptr::null()) }
        });
        session.reader = Some((reader, task));
        Ok(session)
    }

    fn stop(&mut self) -> Result<(), String> {
        if self.logger.Value == 0 {
            return Ok(());
        }
        // SAFETY: only stop the unique session we created. Stopping flushes
        // the final buffer and lets ProcessTrace return after its callbacks.
        let code = unsafe {
            ControlTraceW(
                self.logger,
                ptr::null(),
                &mut self.properties.data,
                EVENT_TRACE_CONTROL_STOP,
            )
        };
        if code == 0 {
            self.logger.Value = 0;
        }
        if let Some((reader, task)) = self.reader.take() {
            // SAFETY: on stop failure, interrupt a blocked real-time consumer.
            if code != 0 {
                unsafe { CloseTrace(reader) };
            }
            let result = task.join();
            // SAFETY: on success the thread has returned and still owns a valid reader.
            if code == 0 {
                unsafe { CloseTrace(reader) };
            }
            if code != 0 {
                return Err(format!("ControlTraceW: {code}"));
            }
            if result.ok() != Some(0) {
                return Err("ProcessTrace failed".into());
            }
        }
        Ok(())
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub fn calibrate(path: &Path, mode: &str) -> Value {
    if mode == "off" {
        return json!({"status":"disabled"});
    }
    let mut session = match Session::start() {
        Ok(s) => s,
        Err(reason) => return json!({"status":"unavailable","reason":reason}),
    };
    meter::at("calibration", 0);
    // The worker makes no other file writes in this window. Reuse WAL slots
    // and checkpoint repeatedly so net growth cannot pass as a write counter.
    {
        let db = Connection::open(path.join("calibration.db")).unwrap();
        super::super::connection::configure_sqlcipher_connection(&db, &rand::random::<[u8; 32]>())
            .unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE probe(v BLOB); INSERT INTO probe VALUES(randomblob(8192));").unwrap();
        for _ in 0..8 {
            db.execute_batch(
                "UPDATE probe SET v=randomblob(8192); PRAGMA wal_checkpoint(RESTART);",
            )
            .unwrap();
        }
    }
    let result = session.stop();
    let sample = meter::take();
    let expected = sample.bytes();
    assert!(expected > 0 && sample.files["calibration.db-wal"].writes > 8);
    let stats = &session.properties.data;
    let trace = TRACE.lock().unwrap();
    let bytes = trace.files.values().sum::<u64>();
    let writes = trace.requests.len();
    let ranges_match = trace.requests == sample.probe_writes;
    let unknown = trace.unknown;
    let file_match = sample
        .files
        .iter()
        .all(|(name, counts)| trace.files.get(name.as_str()).copied().unwrap_or(0) == counts.bytes);
    let status = if result.is_err()
        || stats.EventsLost != 0
        || stats.RealTimeBuffersLost != 0
        || unknown != 0
    {
        "incomplete"
    } else if writes == 0 {
        "unavailable"
    } else if bytes == expected && file_match && ranges_match {
        "matched"
    } else {
        "mismatch"
    };
    json!({"status":status,"reason":result.err().or_else(||(writes==0).then(||"No kernel file writes received".to_string())),
        "vfs_bytes":expected,"etw_bytes":bytes,"etw_writes":writes,
        "raw_nonpaging_bytes":bytes+trace.repeated_bytes, "paired_bytes":trace.repeated_bytes, "pairs":trace.repeats, "ranges_match":ranges_match,
        "raw_nonpaging_writes":writes as u64+trace.repeats,
        "vfs_files":sample.files,"etw_files":trace.files,"paging_bytes":trace.paging,"other_or_unresolved_bytes":trace.other,"flags_count_bytes":trace.flags,
        "events_lost":stats.EventsLost,"buffers_lost":stats.RealTimeBuffersLost,
        "unsupported":unknown,"difference_bytes":bytes as i64-expected as i64,"scope":"worker PID, probe files, non-paging writes"})
}

#[test]
fn calibration_preserves_rewrites_and_separates_paging_and_repeated_events() {
    let mut trace = Trace::default();
    let mut create = vec![0; 32];
    create[8] = 7;
    create.extend(
        r"C:\fixture\calibration.db-wal"
            .encode_utf16()
            .flat_map(u16::to_le_bytes),
    );
    trace.observe(12, 1, 8, &create).unwrap();
    let mut write = [0u8; 48];
    write[16] = 7;
    write[36..40].copy_from_slice(&4096u32.to_le_bytes());
    for flags in [0u32, 0x60a00, 0, 0, 0x60043] {
        write[40..44].copy_from_slice(&flags.to_le_bytes());
        trace.observe(16, 1, 8, &write).unwrap();
    }
    assert_eq!(trace.files["calibration.db-wal"], 3 * 4096);
    assert_eq!((trace.repeats, trace.paging), (1, 4096));
    assert!(trace.observe(16, 1, 8, &write[..22]).is_none());
    assert!(trace.observe(16, 2, 8, &write).is_none());
    trace.observe(12, 1, 8, &create[..32]).unwrap();
    trace.observe(16, 1, 8, &write).unwrap();
    assert_eq!(trace.other, 4096);
}
