//! Test-process-only shim over the real SQLite Win32 VFS. Leave sqlcipher,
//! file handles, locking, shared memory and the native file layout intact.
use rusqlite::ffi::*;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    ffi::{c_char, c_void, CStr},
    path::{Path, PathBuf},
    ptr,
    sync::{LazyLock, Mutex, OnceLock},
};

#[derive(Default, Serialize)]
pub struct Counts {
    pub bytes: u64,
    pub writes: u64,
    pub syncs: u64,
    pub truncates: u64,
    pub errors: u64,
}

#[derive(Default, Serialize)]
pub struct Sample {
    pub files: BTreeMap<String, Counts>,
    pub by_operation: BTreeMap<&'static str, u64>,
    pub by_second: BTreeMap<u64, u64>,
    #[serde(skip)]
    pub probe_writes: Vec<(String, u64, u64)>,
}

impl Sample {
    pub fn bytes(&self) -> u64 {
        self.files.values().map(|v| v.bytes).sum()
    }
}

#[derive(Default)]
struct Meter {
    operation: &'static str,
    second: u64,
    sample: Sample,
}

static METER: LazyLock<Mutex<Meter>> = LazyLock::new(Default::default);
static ROOT: OnceLock<PathBuf> = OnceLock::new();
static BASE_OPEN: OnceLock<
    unsafe extern "C" fn(*mut sqlite3_vfs, *const c_char, *mut sqlite3_file, i32, *mut i32) -> i32,
> = OnceLock::new();

pub fn at(operation: &'static str, ms: u64) {
    let mut meter = METER.lock().unwrap();
    meter.operation = operation;
    meter.second = ms / 1000;
}

pub fn take() -> Sample {
    let sample = std::mem::take(&mut METER.lock().unwrap().sample);
    assert!(
        sample.files.values().all(|v| v.errors == 0),
        "SQLite I/O failed"
    );
    assert_eq!(sample.bytes(), sample.by_operation.values().sum::<u64>());
    assert_eq!(sample.bytes(), sample.by_second.values().sum::<u64>());
    sample
}

#[repr(C)]
struct Methods {
    // First field: sqlite3_file.pMethods points here until close().
    wrapped: sqlite3_io_methods,
    original: *const sqlite3_io_methods,
    name: String,
}

unsafe extern "C" fn open(
    vfs: *mut sqlite3_vfs,
    path: *const c_char,
    file: *mut sqlite3_file,
    flags: i32,
    out: *mut i32,
) -> i32 {
    // SAFETY: SQLite supplies a NUL-terminated UTF-8 filename or NULL for
    // anonymous temp files. This worker directs TEMP/TMP into its run root.
    let name = if path.is_null() {
        "anonymous".to_owned()
    } else {
        let Ok(s) = (unsafe { CStr::from_ptr(path) }).to_str() else {
            return SQLITE_CANTOPEN;
        };
        let p = Path::new(s.strip_prefix(r"\\?\").unwrap_or(s));
        if !ROOT.get().is_some_and(|root| p.starts_with(root))
            || p.components().any(|c| c == std::path::Component::ParentDir)
        {
            return SQLITE_CANTOPEN;
        }
        p.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    // SAFETY: registered VFS is a copy of Win32's, including its native
    // szOsFile and pAppData. All arguments are forwarded unchanged.
    unsafe {
        let rc = BASE_OPEN.get().unwrap()(vfs, path, file, flags, out);
        if rc != SQLITE_OK {
            return rc;
        }
        let original = (*file).pMethods;
        let methods = Box::new(Methods {
            wrapped: sqlite3_io_methods {
                xClose: Some(close),
                xWrite: Some(write),
                xSync: Some(sync),
                xTruncate: Some(truncate),
                ..*original
            },
            original,
            name,
        });
        (*file).pMethods = Box::into_raw(methods).cast();
        SQLITE_OK
    }
}

unsafe extern "C" fn close(file: *mut sqlite3_file) -> i32 {
    // SAFETY: the sole successful open installed this allocation. SQLite
    // closes once, after all calls on this file, even on transaction failure.
    unsafe {
        let methods = Box::from_raw((*file).pMethods.cast_mut().cast::<Methods>());
        (*file).pMethods = methods.original;
        ((*methods.original).xClose.unwrap())(file)
    }
}

enum Event {
    Write(u64, u64),
    Sync,
    Truncate,
}
impl Methods {
    fn count(&self, event: Event, rc: i32) -> i32 {
        let mut m = METER.lock().unwrap_or_else(|e| e.into_inner());
        let Meter {
            sample,
            operation,
            second,
        } = &mut *m;
        let counts = sample.files.entry(self.name.clone()).or_default();
        if rc != SQLITE_OK {
            counts.errors += 1;
            return rc;
        }
        match event {
            Event::Write(offset, bytes) => {
                if *operation == "calibration" {
                    sample.probe_writes.push((self.name.clone(), offset, bytes));
                }
                counts.bytes += bytes;
                counts.writes += 1;
                *sample.by_operation.entry(*operation).or_default() += bytes;
                *sample.by_second.entry(*second).or_default() += bytes;
            }
            Event::Sync => counts.syncs += 1,
            Event::Truncate => counts.truncates += 1,
        }
        rc
    }
}

unsafe extern "C" fn write(f: *mut sqlite3_file, buf: *const c_void, n: i32, off: i64) -> i32 {
    // SAFETY: f and its Methods allocation are live until xClose. xWrite,
    // xSync and xTruncate are mandatory methods of the native Win32 VFS.
    unsafe {
        let m = &*(*f).pMethods.cast::<Methods>();
        m.count(
            Event::Write(off as u64, n as u64),
            ((*m.original).xWrite.unwrap())(f, buf, n, off),
        )
    }
}
unsafe extern "C" fn sync(f: *mut sqlite3_file, flags: i32) -> i32 {
    // SAFETY: same live file contract as write, preserving native flags.
    unsafe {
        let m = &*(*f).pMethods.cast::<Methods>();
        m.count(Event::Sync, ((*m.original).xSync.unwrap())(f, flags))
    }
}
unsafe extern "C" fn truncate(f: *mut sqlite3_file, size: i64) -> i32 {
    // SAFETY: same live file contract as write, preserving the target length.
    unsafe {
        let m = &*(*f).pMethods.cast::<Methods>();
        m.count(Event::Truncate, ((*m.original).xTruncate.unwrap())(f, size))
    }
}

pub fn install(root: &Path) {
    ROOT.set(root.to_owned()).unwrap();
    // SAFETY: called once, before any connections in the dedicated --exact
    // benchmark process. SQLite owns the original table. Its copy and the
    // name must survive all connections for the remainder of this process.
    unsafe {
        let base = sqlite3_vfs_find(ptr::null());
        assert!(!base.is_null());
        let mut shim = Box::new(*base);
        assert_eq!(CStr::from_ptr(shim.zName).to_bytes(), b"win32");
        BASE_OPEN.set(shim.xOpen.unwrap()).unwrap();
        shim.xOpen = Some(open);
        shim.pNext = ptr::null_mut();
        shim.zName = c"carbonpaper-benchmark".as_ptr();
        assert_eq!(sqlite3_vfs_register(Box::leak(shim), 1), SQLITE_OK);
    }
}
