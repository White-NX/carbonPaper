use std::time::{Duration, Instant};

// An ordinary switch away and back can preempt the next periodic scan.
const EARLY_CAPTURES: u8 = 2;

/// One interval of work per saved screenshot or accepted extension request.
/// Keep only time, never a queued window, image or storage request.
pub(super) struct CaptureSchedule {
    interval: Duration,
    last_scan: Option<Instant>,
    /// Time reserved by captures, measured from the start of the last scan.
    reserved: Duration,
    early_captures: u8,
}

impl CaptureSchedule {
    pub(super) fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_scan: None,
            reserved: Duration::ZERO,
            early_captures: 0,
        }
    }

    pub(super) fn due(&self, now: Instant, focus_changed: bool) -> bool {
        let Some(last) = self.last_scan else {
            return true;
        };
        if focus_changed && self.early_captures < EARLY_CAPTURES {
            return true;
        }

        // Spread the cost of early captures over subsequent scans, including
        // continued switching. Never ask for more than 45s at a 30s cadence.
        let max_wait = self.interval.saturating_add(self.interval / 2);
        now.saturating_duration_since(last) >= self.reserved.clamp(self.interval, max_wait)
    }

    /// Even a duplicate restarts the periodic timer, without using a slot.
    pub(super) fn record_scan(&mut self, at: Instant, focus_changed: bool) {
        if let Some(last) = self.last_scan.replace(at) {
            let elapsed = at.saturating_duration_since(last);
            self.reserved = self.reserved.saturating_sub(elapsed);
            // Re-arm only after catching up on a stable window or after a
            // quiet gap. A stream of switches must not start repeated bursts.
            if self.reserved.is_zero()
                && (!focus_changed || elapsed >= self.interval.saturating_mul(2))
            {
                self.early_captures = 0;
            }
        }
    }

    pub(super) fn record_capture(&mut self) {
        if !self.reserved.is_zero() {
            self.early_captures = self.early_captures.saturating_add(1);
        }
        self.reserved = self.reserved.saturating_add(self.interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::CaptureConfig;

    fn schedule() -> CaptureSchedule {
        CaptureSchedule::new(Duration::from_secs(CaptureConfig::default().interval_secs))
    }

    #[test]
    fn two_switches_survive_a_quarter_hour_of_continuously_changing_content() {
        let start = Instant::now();
        let mut schedule = schedule();
        let mut shots = Vec::new();
        for second in 0..900 {
            let now = start + Duration::from_secs(second);
            let changed = matches!(second, 0 | 460 | 470);
            if schedule.due(now, changed) {
                schedule.record_scan(now, changed);
                schedule.record_capture();
                shots.push(second);
            }
        }
        assert_eq!(&shots[..3], &[0, 30, 60]);
        assert!(shots.contains(&460) && shots.contains(&470));
        assert!(shots.windows(2).all(|pair| pair[1] - pair[0] <= 45));
        assert_eq!(shots.len(), 30);
        assert_eq!(shots.last(), Some(&870));
        assert!(schedule.due(start + Duration::from_secs(871), true));
    }

    #[test]
    fn sustained_focus_changes_are_bounded_and_idle_time_cannot_bank_a_burst() {
        let start = Instant::now();
        let mut schedule = schedule();
        for origin in [0, 3600] {
            let mut shots = Vec::new();
            for second in 0..900 {
                let now = start + Duration::from_secs(origin + second);
                if schedule.due(now, true) {
                    schedule.record_scan(now, true);
                    schedule.record_capture();
                    shots.push(second);
                }
            }
            assert_eq!(&shots[..3], &[0, 1, 2]);
            assert_eq!(shots.len(), 30);
            assert_eq!(shots.last(), Some(&870));
            assert!(shots.windows(2).all(|pair| pair[1] - pair[0] <= 45));
        }
    }

    #[test]
    fn duplicates_do_not_poll_continuously_or_exhaust_switches() {
        let mut schedule = schedule();
        let start = Instant::now();
        for second in 0..5 {
            let now = start + Duration::from_secs(second);
            assert!(schedule.due(now, true));
            schedule.record_scan(now, true);
        }
        assert!(!schedule.due(start + Duration::from_secs(33), false));
        assert!(schedule.due(start + Duration::from_secs(34), false));
    }
}
