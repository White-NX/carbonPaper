//! Simulated admission and model output. Real stage, leases, commits,
//! receipts, scheduler rows and broker acknowledgements.
use super::{fixture::Archive, meter, workload::mix, StorageState};
use crate::{
    clip_contract, minilm_contract,
    ml_protocol::MlSemanticModel,
    processing_stage::{recap::CaptureEvidence, ClipInput, ProcessingInput, StagedWork},
    storage::{DerivedEmbeddingWrite, OcrResultInput, SaveScreenshotRequest},
};
use carbonpaper_app_bound::protocol::Consumer;
use serde::Serialize;

pub struct Pending {
    pub id: i64,
    pub due: u64,
    pub at: u64,
    pub request: SaveScreenshotRequest,
    pub rows: Vec<OcrResultInput>,
    pub pixels: image::RgbImage,
}

impl Pending {
    pub fn commit(self, archive: &Archive, ms: u64) -> (u64, u64) {
        let db = &archive.db;
        let req = &self.request;
        let id = self.id;
        meter::at("ocr", ms);
        let commit = db
            .commit_screenshot(id, Some(&self.rows), None, None)
            .unwrap();
        assert_eq!(commit.added as usize, self.rows.len());
        let image = db.resolve_image_path(&commit.image_path.unwrap());
        let bytes = image.metadata().unwrap().len();
        let thumb = StorageState::thumbnail_path_for(&image)
            .metadata()
            .unwrap()
            .len();
        db.set_ocr_status(
            id,
            "completed",
            Some("rust"),
            Some("synthetic"),
            Some("cpu"),
            None,
            Some((self.due - self.at) as f64),
        )
        .unwrap();
        let process = req.process_name.as_deref().unwrap();
        let title = req.window_title.as_deref().unwrap();
        let text = self
            .rows
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        meter::at("enqueue", ms);
        crate::minilm_index::enqueue_captured_input(db, id, process, title, &text).unwrap();
        let mut evidence = CaptureEvidence::from_blocks(&self.rows);
        evidence.page_url = req.page_url.clone().unwrap_or_default();
        evidence.date = "2026-01-01".into();
        let clip = ClipInput {
            width: 224,
            height: 224,
            rgb: crate::clip_preprocess::pillow_bicubic_resize_rgb(&self.pixels, 224, 224)
                .into_raw(),
            model_revision: crate::semantic_models::descriptor(MlSemanticModel::ChineseClip)
                .revision
                .into(),
        };
        let input = ProcessingInput {
            image_hash: req.image_hash.clone(),
            window_title: title.into(),
            process_name: process.into(),
            timestamp_ms: super::START + self.at as i64,
            ocr_text: text,
            source_revision: db.staged_source_revision(id).unwrap(),
            clip: Some(clip),
            recap: Some(evidence),
        };
        assert!(db
            .processing_stage
            .stage(id, input, Consumer::ALL_MASK)
            .unwrap());
        crate::clip_index::enqueue_captured_screenshot(db, &req.image_hash, true).unwrap();
        for (name, _) in TASKS {
            db.enqueue_background_task(name, false, super::START + ms as i64)
                .unwrap();
        }
        meter::at("classification", ms);
        let work = db
            .processing_stage
            .claim_screenshot(db, Consumer::Classification, id)
            .unwrap()
            .unwrap();
        db.commit_staged_category(&work.receipt, Some("Productivity"), Some(0.9))
            .unwrap();
        db.processing_stage.finish(db, &work.receipt).unwrap();
        meter::at("agent_sync", ms);
        archive.sync();
        (bytes, thumb)
    }
}

const TASKS: [(&str, Consumer); 4] = [
    ("semantic_index", Consumer::MiniLm),
    ("clip_index", Consumer::Clip),
    ("smart_cluster", Consumer::SmartCluster),
    ("recap_index", Consumer::Recap),
];

#[derive(Default, Serialize)]
pub struct Tasks {
    pub completed: std::collections::BTreeMap<&'static str, u64>,
    pub batches: std::collections::BTreeMap<&'static str, u64>,
    pub maintenance: u64,
    sequence: u64,
}
impl Tasks {
    pub fn tick(&mut self, archive: &Archive, ms: u64, drain: bool) {
        let db = &archive.db;
        for (name, consumer) in TASKS {
            // Typical capture-following jobs complete around 10–14 s.
            // Recap waits for a four-subject slice. The tail may be partial.
            let (period, offset, limit) = match consumer {
                Consumer::Recap => (120_000, 0, 4),
                Consumer::SmartCluster => (30_000, 14_000, 1),
                Consumer::Clip => (30_000, 13_000, 1),
                _ => (30_000, 12_000, 1),
            };
            if !drain && ms % period != offset {
                continue;
            }
            while db.processing_stage.has_ready(consumer) {
                // A focus-triggered capture can finish OCR between the
                // semantic and cluster ticks. Only score the indexed subject
                // selected by the same eligibility query as the live worker.
                let cluster_id = if consumer == Consumer::SmartCluster {
                    let Some(id) = db.staged_smart_cluster_pending_ids(1).unwrap().pop() else {
                        break;
                    };
                    Some(id)
                } else {
                    None
                };
                meter::at(name, ms - u64::from(!drain));
                self.sequence += 1;
                assert!(db
                    .mark_background_task_started(
                        name,
                        self.sequence,
                        false,
                        super::START + ms as i64
                    )
                    .unwrap());
                *self.batches.entry(name).or_default() += 1;
                let mut done = 0;
                for _ in 0..limit {
                    let claim = match cluster_id {
                        Some(id) => db.processing_stage.claim_screenshot(db, consumer, id),
                        None => db.processing_stage.claim(db, consumer),
                    };
                    let Some(work) = claim.unwrap() else {
                        break;
                    };
                    finish(db, &work);
                    db.processing_stage.finish(db, &work.receipt).unwrap();
                    done += 1;
                }
                assert!(done > 0, "ready task made no progress: {name}");
                *self.completed.entry(name).or_default() += done;
                let more = db.processing_stage.has_ready(consumer);
                db.mark_background_task_succeeded(name, more, super::START + ms as i64)
                    .unwrap();
                meter::at("agent_sync", ms - u64::from(!drain));
                archive.sync();
                if !drain {
                    break;
                }
            }
        }
        if !drain && ms.is_multiple_of(30_000) {
            meter::at("maintenance", ms - 1);
            archive.maintain();
            self.maintenance += 1;
        }
    }
    pub fn assert_complete(&self, shots: u64) {
        for (name, _) in TASKS {
            assert_eq!(
                self.completed.get(name).copied().unwrap_or(0),
                shots,
                "unfinished {name}"
            );
        }
    }
}

fn finish(db: &StorageState, work: &StagedWork) {
    let input = &work.input;
    let receipt = &work.receipt;
    let id = receipt.screenshot_id;
    match receipt.consumer {
        Consumer::MiniLm | Consumer::Clip => {
            let (job, n) = if receipt.consumer == Consumer::Clip {
                (
                    clip_contract::clip_job_spec(&input.image_hash),
                    clip_contract::CLIP_DIMENSIONS,
                )
            } else {
                let text = minilm_contract::build_minilm_task_text(
                    &input.process_name,
                    &input.window_title,
                    &input.ocr_text,
                );
                (
                    minilm_contract::minilm_job_spec(id, &text),
                    minilm_contract::MINILM_DIMENSIONS,
                )
            };
            let lease_token = db.mark_derived_index_job_processing(&job).unwrap();
            let mut vector: Vec<f32> = (0..n)
                .map(|i| (mix((id as u64) << 16 | i as u64) as i32) as f32 / i32::MAX as f32)
                .collect();
            let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut vector {
                *x /= norm;
            }
            db.commit_staged_embedding(
                &DerivedEmbeddingWrite {
                    job,
                    lease_token,
                    vector,
                },
                receipt,
            )
            .unwrap();
        }
        Consumer::SmartCluster => {
            // Model an enabled scorer with no matching clusters.
            db.commit_staged_smart_cluster(receipt, &[], &[], false)
                .unwrap();
        }
        Consumer::Recap => {
            let evidence = input.recap.as_ref().unwrap();
            db.processing_stage
                .put_recap(
                    db,
                    &format!("day:{}:evidence:{id}", evidence.date),
                    evidence,
                    &[id],
                )
                .unwrap();
            db.recap_record_input_receipt(receipt).unwrap();
        }
        Consumer::Classification => unreachable!(),
    }
}
