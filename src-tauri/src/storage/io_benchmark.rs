//! Opt-in worker. Run with npm run benchmark:io. A dedicated process keeps
//! the process-global SQLite VFS out of other tests and the desktop app.
mod background;
mod etw;
mod fixture;
mod meter;
mod process;
mod workload;

use super::{StorageState, UsageWriter};
use crate::{
    capture::{self, replay::Gate},
    usage::ReplayRecorder,
};
use background::{Pending, Tasks};
use fixture::Baseline;
use process::Counters;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::PathBuf, time::Instant};
use workload::Scenario;

const START: i64 = 1_767_225_600_000; // 2026-01-01 UTC

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    seconds: u64,
    history: u32,
    seed: u64,
    scenarios: Vec<Scenario>,
    etw: String,
}

fn root(run: &str) -> PathBuf {
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let mut dir = workspace.clone();
    assert!(run.len() == 32 && run.bytes().all(|b| b.is_ascii_hexdigit()));
    for child in [".io-benchmark.local", "runs", run] {
        dir.push(child);
        use std::os::windows::fs::MetadataExt;
        let meta = dir.symlink_metadata().unwrap();
        assert!(meta.is_dir() && meta.file_attributes() & 0x400 == 0);
    }
    assert_eq!(std::fs::read_to_string(dir.join(".owner")).unwrap(), run);
    dir
}

#[test]
#[ignore = "standalone SQLCipher ETW calibration only"]
fn calibrate_etw() {
    use std::io::Write;
    assert_eq!(
        std::env::args().skip(1).collect::<Vec<_>>(),
        [
            "--ignored",
            "--exact",
            "storage::io_benchmark::calibrate_etw",
            "--nocapture",
            "--test-threads=1"
        ]
    );
    let cwd = std::env::current_dir().unwrap();
    let root = root(cwd.file_name().unwrap().to_str().unwrap());
    assert_eq!(cwd.canonicalize().unwrap(), root.canonicalize().unwrap());
    let probe = root.join(format!("probe-{:032x}", rand::random::<u128>()));
    std::fs::create_dir(&probe).unwrap();
    meter::install(&probe);
    let result = etw::calibrate(&probe, "required");
    let mut out = std::fs::File::create_new(root.join("calibration.json")).unwrap();
    out.write_all(result.to_string().as_bytes()).unwrap();
}

#[test]
#[ignore = "isolated workload, run with npm run benchmark:io"]
fn replay() {
    assert_eq!(
        std::env::args().skip(1).collect::<Vec<_>>(),
        [
            "--ignored",
            "--exact",
            "storage::io_benchmark::replay",
            "--nocapture",
            "--test-threads=1"
        ]
    );
    let root = root(&std::env::var("CP_IO_RUN").unwrap());
    assert_eq!(
        std::env::temp_dir().canonicalize().unwrap(),
        root.canonicalize().unwrap()
    );
    let plan: Plan = serde_json::from_str(&std::env::var("CP_IO_PLAN").unwrap()).unwrap();
    assert!(
        (2..=86400).contains(&plan.seconds) && plan.history <= 500_000 && plan.scenarios.len() <= 7
    );
    assert!(matches!(plan.etw.as_str(), "off" | "auto" | "required"));
    assert_eq!(std::env::var("CARBONPAPER_WAL_EXPERIMENT").unwrap(), "1");
    meter::install(&root);
    let calibration = etw::calibrate(&root, &plan.etw);
    println!("IO_ETW {calibration}");
    if plan.etw == "required" {
        assert_eq!(calibration["status"], "matched", "ETW calibration required");
    }
    use windows::Win32::System::Threading::{
        GetCurrentProcess, SetPriorityClass, PROCESS_MODE_BACKGROUND_BEGIN,
    };
    // SAFETY: only change scheduling priority of this disposable worker.
    unsafe { SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_BEGIN) }.unwrap();
    // Always validate counters even without permission to start ETW.
    meter::at("probe", 0);
    let probe = root.join("probe.db");
    {
        let db = rusqlite::Connection::open(&probe).unwrap();
        super::connection::configure_sqlcipher_connection(&db, &rand::random::<[u8; 32]>())
            .unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(v); INSERT INTO t VALUES(0);")
            .unwrap();
        for _ in 0..5 {
            db.execute_batch("UPDATE t SET v=v+1; PRAGMA wal_checkpoint(RESTART);")
                .unwrap();
        }
    }
    let probe_sample = meter::take();
    assert!(probe_sample.files["probe.db-wal"].syncs >= 5);
    assert!(probe_sample.files["probe.db"].bytes > probe.metadata().unwrap().len());
    assert!(!plan.scenarios.is_empty());
    meter::at("initialize", 0);
    let base = Baseline::create(&root, plan.history);
    let setup = meter::take();
    println!(
        "IO_SETUP {}",
        json!({"engine":base.engine,"vfs_bytes":setup.bytes(),"template_bytes":base.copy_bytes,"probe_bytes":probe_sample.bytes()})
    );
    for (i, &scenario) in plan.scenarios.iter().enumerate() {
        println!("IO_START {}", serde_json::to_string(&scenario).unwrap());
        let result = run(&base, &plan, scenario, i + 1 == plan.scenarios.len());
        println!("IO_RESULT {result}");
    }
}

fn run(base: &Baseline, plan: &Plan, scenario: Scenario, last_scenario: bool) -> Value {
    meter::at("restore", 0);
    let archive = base.restore(last_scenario);
    let db = &archive.db;
    let mut gate = Gate::new();
    let mut recorder = ReplayRecorder::new();
    let mut writer = UsageWriter::new(db.db_generation(), chrono_tz::UTC);
    let mut tasks = Tasks::default();
    let mut pending: Option<Pending> = None;
    let mut shots = Vec::new();
    let (mut rows, mut scans, mut duplicate, mut switches) = (0, 0, 0, 0);
    let (mut image_bytes, mut thumb_bytes) = (0u64, 0u64);
    let mut last = scenario.scene(0, plan.seed).window;
    let duration = plan.seconds * 1000;
    let poll = gate.config.polling_rate_ms;
    assert_eq!(
        poll, 500,
        "review virtual timing when capture polling changes"
    );
    let restore = meter::take();
    let start = Instant::now();
    let before = Counters::read();
    for ms in (0..=duration).step_by(poll as usize) {
        archive.advance(ms);
        let scene = scenario.scene(ms, plan.seed);
        if scene.window != last {
            switches += 1;
            last = scene.window;
        }
        recorder.sample(START + ms as i64, scene.identity());
        if ms > 0 && (ms % 30_000 == 0 || ms == duration) {
            meter::at("usage", ms - 1);
            recorder.checkpoint(&mut writer, db);
        }
        if ms == 0 {
            continue;
        }
        if pending.as_ref().is_some_and(|p| p.due <= ms) {
            let (a, b) = pending.take().unwrap().commit(&archive, ms - 1);
            image_bytes += a;
            thumb_bytes += b;
        }
        tasks.tick(&archive, ms, false);
        if ms == duration || pending.is_some() || !gate.scan(ms, scene.window) {
            continue;
        }
        scans += 1;
        let blocks = scene.rows();
        let pixels = scene.frame(&blocks);
        if !gate.admit(&pixels) {
            duplicate += 1;
            continue;
        }
        let bytes = capture::encode_rgb_jpeg(&pixels, gate.config.jpeg_quality).unwrap();
        let req = scene.request(capture::md5_hash(&bytes), ms);
        meter::at("capture", ms);
        let saved = db.save_screenshot_temp_bytes(&req, &bytes).unwrap();
        if saved.status == "duplicate" {
            duplicate += 1;
            continue;
        }
        let id = saved.screenshot_id.unwrap();
        gate.saved();
        db.set_ocr_status(id, "running", Some("rust"), None, Some("cpu"), None, None)
            .unwrap();
        meter::at("agent_sync", ms);
        archive.sync();
        shots.push((id, blocks.len()));
        rows += blocks.len();
        // A single in-flight OCR slot remains occupied for a virtual
        // 4–10 seconds. Busy time never depends on the host's foreground load.
        let due = ms + 4000 + ((blocks.len() as u64) / 12).min(12) * 500;
        pending = Some(Pending {
            id,
            at: ms,
            due,
            request: req,
            rows: blocks,
            pixels,
        });
    }
    let active_end = Counters::read();
    let active = meter::take();
    let debt = json!({"ocr":pending.is_some(),"completed":tasks.completed,"batches":tasks.batches});
    if let Some(p) = pending {
        let (a, b) = p.commit(&archive, duration);
        image_bytes += a;
        thumb_bytes += b;
    }
    tasks.tick(&archive, duration, true);
    tasks.assert_complete(shots.len() as u64);
    let drained = Counters::read();
    let drain = meter::take();
    meter::at("verification", duration);
    archive.verify(plan.history, &shots, rows, plan.seconds);
    let verification = meter::take();
    assert_eq!(verification.bytes(), 0, "verification dirtied the archive");
    meter::at("close", duration);
    archive.close();
    let end = Counters::read();
    let close = meter::take();
    json!({
        "scenario":scenario,"wall_ms":start.elapsed().as_millis(),"shots":shots.len(),"ocr_rows":rows,
        "scans":scans,"duplicates":duplicate,"unstable":gate.unstable,"switches":switches,
        "image_bytes":image_bytes,"thumbnail_bytes":thumb_bytes,"window_end":debt,
        "tasks":tasks,"restore_vfs_bytes":restore.bytes(),
        "active":active,"drain":drain,"close":close,
        "process":{"active":active_end.delta(&before),"drain":drained.delta(&active_end),"total":end.delta(&before)}
    })
}
