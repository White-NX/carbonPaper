//! Test-only inputs for the production scheduling and image admission rules.
use super::{compute_dhash, is_redundant, CaptureConfig, CaptureSchedule, DHash};
use image::RgbImage;
use std::time::{Duration, Instant};

pub(crate) struct Gate {
    pub config: CaptureConfig,
    clock: Instant,
    schedule: CaptureSchedule,
    history: Vec<DHash>,
    last: Option<u8>,
    stabilizing: Option<u8>,
    pub unstable: u64,
}

impl Gate {
    pub fn new() -> Self {
        let config = CaptureConfig::default();
        Self {
            schedule: CaptureSchedule::new(Duration::from_secs(config.interval_secs)),
            config,
            clock: Instant::now(),
            history: Vec::new(),
            last: None,
            stabilizing: None,
            unstable: 0,
        }
    }

    // Called once per virtual poll. During the 500 ms focus stabilization
    // wait the workload continues moving, including further focus changes.
    pub fn scan(&mut self, ms: u64, window: u8) -> bool {
        let now = self.clock + Duration::from_millis(ms);
        let changed = self.last != Some(window);
        if let Some(candidate) = self.stabilizing.take() {
            if candidate != window {
                self.unstable += 1;
                return false;
            }
        } else {
            if !self.schedule.due(now, changed) {
                return false;
            }
            if changed {
                self.stabilizing = Some(window);
                return false;
            }
        }
        self.last = Some(window);
        self.schedule.record_scan(now, changed);
        true
    }

    pub fn admit(&mut self, image: &RgbImage) -> bool {
        let hash = compute_dhash(image, 16);
        if is_redundant(&hash, &self.history, self.config.dhash_threshold) {
            return false;
        }
        self.history.push(hash);
        if self.history.len() > self.config.dhash_history_size {
            self.history.remove(0);
        }
        true
    }

    pub fn saved(&mut self) {
        self.schedule.record_capture();
    }
}
