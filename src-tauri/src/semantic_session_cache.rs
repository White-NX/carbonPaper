//! Bounded ONNX residency shared by foreground search and background inference.
use crate::ml_protocol::MlSemanticSession;
use crate::semantic_metrics::{AvailableMemory, MemoryPressure};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Conservative session estimates include the parsed tokenizer and weights.
/// Complete CLIP + MiniLM + the small classifier fit together. Their background
/// passes alternate, so budgeting only for CLIP text causes repeated weight I/O.
/// The large reranker remains exclusive and memory pressure still sheds sessions.
const RESIDENT_BUDGET_MIB: usize = 704;
const LARGE_MODEL_IDLE_TTL: Duration = Duration::from_secs(300);
const RECENT_REUSE_WINDOW: Duration = Duration::from_secs(60);

struct Entry<T> {
    kind: MlSemanticSession,
    used: Instant,
    value: T,
}

pub struct SessionCache<T> {
    entries: VecDeque<Entry<T>>,
    active: Option<MlSemanticSession>,
    pressure: MemoryPressure,
}

impl<T> Default for SessionCache<T> {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            active: None,
            pressure: MemoryPressure::default(),
        }
    }
}

impl<T> SessionCache<T> {
    pub fn contains(&self, kind: MlSemanticSession) -> bool {
        self.entries.iter().any(|entry| entry.kind == kind)
    }

    pub fn make_room_for_load(
        &mut self,
        now: Instant,
        additional_peak: u64,
        allow_recent_eviction: bool,
        mut available: impl FnMut() -> Option<AvailableMemory>,
    ) -> bool {
        // A failed cold admission must not first throw away usable sessions.
        // Check even the best possible result of the allowed LRU replacements
        // before dropping any value. Then use real counters after each drop.
        let Some(mut memory) = available() else {
            return false;
        };
        let reclaimable = |entry: &Entry<T>| {
            allow_recent_eviction || now.duration_since(entry.used) >= RECENT_REUSE_WINDOW
        };
        let estimated_reclaimable = self
            .entries
            .iter()
            .filter(|entry| reclaimable(entry))
            .fold(0_u64, |bytes, entry| {
                bytes.saturating_add(entry.kind.estimated_resident_bytes())
            });
        if !memory
            .with_reclaimed(estimated_reclaimable)
            .admits(additional_peak)
        {
            return false;
        }
        loop {
            if memory.admits(additional_peak) {
                return true;
            }
            let Some(index) = self.entries.iter().position(reclaimable) else {
                return false;
            };
            let removed = self.entries.remove(index).expect("LRU entry exists");
            if self.active == Some(removed.kind) {
                self.active = None;
            }
            drop(removed);
            let Some(updated) = available() else {
                return false;
            };
            memory = updated;
            let remaining = self
                .entries
                .iter()
                .filter(|entry| reclaimable(entry))
                .fold(0_u64, |bytes, entry| {
                    bytes.saturating_add(entry.kind.estimated_resident_bytes())
                });
            if !memory.with_reclaimed(remaining).admits(additional_peak) {
                return false;
            }
        }
    }
    pub fn active(&self) -> Option<&T> {
        let kind = self.active?;
        self.entries
            .iter()
            .find(|entry| entry.kind == kind)
            .map(|entry| &entry.value)
    }

    pub fn resident_sessions(&self) -> Vec<MlSemanticSession> {
        self.entries.iter().map(|entry| entry.kind).collect()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.active = None;
    }

    /// Common search/classification sessions stay warm within the fixed cache
    /// budget. Only the exclusive large reranker expires during quiet periods.
    pub fn reclaim(
        &mut self,
        now: Instant,
        keep: Option<MlSemanticSession>,
        mut available: impl FnMut() -> Option<AvailableMemory>,
    ) {
        self.entries.retain(|entry| {
            Some(entry.kind) == keep
                || entry.kind != MlSemanticSession::BgeRerankerV2M3
                || now.duration_since(entry.used) < LARGE_MODEL_IDLE_TTL
        });
        while self
            .pressure
            .observe(available().map(AvailableMemory::minimum))
        {
            let Some(index) = self
                .entries
                .iter()
                .position(|entry| Some(entry.kind) != keep)
            else {
                break;
            };
            // Release one least-recently-used session, then re-read actual
            // available RAM. An estimate alone cannot tell how much ORT freed.
            self.entries.remove(index);
        }
        if self
            .active
            .is_some_and(|kind| !self.entries.iter().any(|entry| entry.kind == kind))
        {
            self.active = None;
        }
    }

    /// Evict before allocating a new session. A requested resident survives
    /// pressure, so the supervisor's warm deadline remains valid.
    pub fn prepare(
        &mut self,
        kind: MlSemanticSession,
        now: Instant,
        memory_pressure: bool,
    ) -> bool {
        self.entries
            .retain(|entry| entry.kind == kind || !memory_pressure);
        if let Some(index) = self.entries.iter().position(|entry| entry.kind == kind) {
            let mut entry = self.entries.remove(index).expect("resident index exists");
            entry.used = now;
            self.entries.push_back(entry);
            self.active = Some(kind);
            return true;
        }
        self.active = None;
        // Reuse both CLIP branches when they fit. Under budget pressure, drop
        // the sibling's duplicated text weights before another useful model.
        if self
            .entries
            .iter()
            .map(|entry| estimate_mib(entry.kind))
            .sum::<usize>()
            + estimate_mib(kind)
            > RESIDENT_BUDGET_MIB
        {
            self.entries
                .retain(|entry| !clip_siblings(entry.kind, kind));
        }
        if kind == MlSemanticSession::BgeRerankerV2M3 {
            self.entries.clear();
        } else {
            self.entries
                .retain(|entry| entry.kind != MlSemanticSession::BgeRerankerV2M3);
            while self
                .entries
                .iter()
                .map(|entry| estimate_mib(entry.kind))
                .sum::<usize>()
                + estimate_mib(kind)
                > RESIDENT_BUDGET_MIB
            {
                if self.entries.pop_front().is_none() {
                    break;
                }
            }
        }
        false
    }

    pub fn insert(&mut self, kind: MlSemanticSession, value: T, now: Instant) {
        self.entries.push_back(Entry {
            kind,
            value,
            used: now,
        });
        self.active = Some(kind);
    }

    pub fn active_mut(&mut self) -> Option<&mut T> {
        let kind = self.active?;
        self.entries
            .iter_mut()
            .find(|entry| entry.kind == kind)
            .map(|entry| &mut entry.value)
    }
}

fn clip_siblings(a: MlSemanticSession, b: MlSemanticSession) -> bool {
    use MlSemanticSession::*;
    matches!(
        (a, b),
        (ChineseClipText, ChineseClipImage) | (ChineseClipImage, ChineseClipText)
    )
}

fn estimate_mib(kind: MlSemanticSession) -> usize {
    (kind.estimated_resident_bytes() / 1024 / 1024) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use MlSemanticSession::*;

    fn load(cache: &mut SessionCache<usize>, kind: MlSemanticSession, now: Instant) {
        assert!(!cache.prepare(kind, now, false));
        cache.insert(kind, estimate_mib(kind), now);
    }

    fn memory(bytes: u64) -> AvailableMemory {
        AvailableMemory {
            physical_bytes: bytes,
            commit_bytes: u64::MAX,
        }
    }

    #[test]
    fn alternating_searches_and_classification_keep_search_sessions_resident() {
        let mut cache = SessionCache::default();
        let now = Instant::now();
        for kind in [ChineseClipText, MinilmL12, BgeSmallZh] {
            load(&mut cache, kind, now);
        }
        for kind in [
            ChineseClipText,
            MinilmL12,
            BgeSmallZh,
            MinilmL12,
            ChineseClipText,
        ] {
            assert!(cache.prepare(kind, now, false));
            assert_eq!(cache.active(), Some(&estimate_mib(kind)));
        }
        assert_eq!(cache.resident_sessions().len(), 3);
    }

    #[test]
    fn image_session_replaces_text_branch_without_evicting_recent_minilm() {
        let mut cache = SessionCache::default();
        let now = Instant::now();
        load(&mut cache, ChineseClipText, now);
        load(&mut cache, BgeSmallZh, now);
        load(&mut cache, MinilmL12, now);
        load(&mut cache, ChineseClipImage, now);
        assert_eq!(
            cache.resident_sessions(),
            vec![BgeSmallZh, MinilmL12, ChineseClipImage]
        );
        assert!(cache.prepare(MinilmL12, now, false));
        load(&mut cache, ChineseClipText, now);
        assert_eq!(
            cache.resident_sessions(),
            vec![BgeSmallZh, MinilmL12, ChineseClipText]
        );
    }

    #[test]
    fn clip_text_and_image_reuse_both_branches_when_the_working_set_fits() {
        let mut cache = SessionCache::default();
        let now = Instant::now();
        for kind in [ChineseClipText, BgeSmallZh, ChineseClipImage] {
            load(&mut cache, kind, now);
        }
        for kind in [
            ChineseClipText,
            ChineseClipImage,
            BgeSmallZh,
            ChineseClipText,
            ChineseClipImage,
        ] {
            assert!(cache.prepare(kind, now, false));
        }
        assert_eq!(cache.resident_sessions().len(), 3);
    }

    #[test]
    fn alternating_background_models_do_not_reload_weights_after_warmup() {
        let mut cache = SessionCache::default();
        let now = Instant::now();
        for kind in [MinilmL12, ChineseClipImage, BgeSmallZh] {
            load(&mut cache, kind, now);
        }
        for second in 1..60 {
            for kind in [MinilmL12, ChineseClipImage, BgeSmallZh] {
                assert!(
                    cache.prepare(kind, now + Duration::from_secs(second), false),
                    "background model {kind:?} would reread its weights"
                );
            }
        }
        assert_eq!(cache.resident_sessions().len(), 3);
    }

    #[test]
    fn reranker_and_memory_pressure_release_other_sessions_before_loading() {
        let mut cache = SessionCache::default();
        let now = Instant::now();
        load(&mut cache, MinilmL12, now);
        load(&mut cache, ChineseClipText, now);
        assert!(cache.prepare(MinilmL12, now, true));
        assert_eq!(cache.resident_sessions(), vec![MinilmL12]);
        load(&mut cache, BgeRerankerV2M3, now);
        assert_eq!(cache.resident_sessions(), vec![BgeRerankerV2M3]);
        load(&mut cache, MinilmL12, now);
        assert_eq!(cache.resident_sessions(), vec![MinilmL12]);
    }

    #[test]
    fn quiet_common_sessions_survive_and_failed_loads_do_not_advertise_an_active_model() {
        let mut cache = SessionCache::default();
        let now = Instant::now();
        load(&mut cache, ChineseClipText, now);
        load(&mut cache, MinilmL12, now);
        assert!(cache.prepare(MinilmL12, now + Duration::from_secs(3600), false));
        assert_eq!(cache.resident_sessions().len(), 2);
        assert!(!cache.prepare(BgeSmallZh, now + Duration::from_secs(3600), false));
        assert!(cache.active().is_none());
        assert_eq!(cache.resident_sessions().len(), 2);
        cache.clear();
        assert!(cache.resident_sessions().is_empty());
    }

    #[test]
    fn pressure_reclaims_one_cold_session_and_keeps_the_requested_warm_session() {
        use crate::semantic_metrics::MEMORY_RESERVE_BYTES;
        let mut cache = SessionCache::default();
        let now = Instant::now();
        for kind in [MinilmL12, ChineseClipImage, BgeSmallZh] {
            load(&mut cache, kind, now);
        }
        let mut readings = [
            MEMORY_RESERVE_BYTES - 1,
            MEMORY_RESERVE_BYTES + 512 * 1024 * 1024,
        ]
        .into_iter();
        cache.reclaim(now, Some(BgeSmallZh), || readings.next().map(memory));
        assert_eq!(
            cache.resident_sessions(),
            vec![ChineseClipImage, BgeSmallZh]
        );
        assert!(cache.prepare(BgeSmallZh, now, false));
        cache.reclaim(now, None, || Some(memory(MEMORY_RESERVE_BYTES - 1)));
        assert!(cache.resident_sessions().is_empty());
        assert!(cache.active().is_none());
    }

    #[test]
    fn idle_reclamation_expires_the_large_reranker_without_expiring_common_models() {
        let now = Instant::now();
        let mut cache = SessionCache::default();
        load(&mut cache, BgeRerankerV2M3, now);
        cache.reclaim(now + LARGE_MODEL_IDLE_TTL, None, || Some(memory(u64::MAX)));
        assert!(cache.resident_sessions().is_empty());
        load(&mut cache, MinilmL12, now);
        cache.reclaim(now + Duration::from_secs(3600), None, || {
            Some(memory(u64::MAX))
        });
        assert_eq!(cache.resident_sessions(), vec![MinilmL12]);
    }

    #[test]
    fn automatic_cold_loads_preserve_recent_models_and_reclaim_only_enough_old_models() {
        use crate::semantic_metrics::MEMORY_RESERVE_BYTES;
        let now = Instant::now();
        let mut cache = SessionCache::default();
        load(&mut cache, MinilmL12, now);
        load(&mut cache, BgeSmallZh, now);
        let peak = 100 * 1024 * 1024;
        assert!(!cache.make_room_for_load(now, peak, false, || Some(memory(MEMORY_RESERVE_BYTES))));
        assert_eq!(cache.resident_sessions(), vec![MinilmL12, BgeSmallZh]);
        let mut readings = [
            MEMORY_RESERVE_BYTES,
            MEMORY_RESERVE_BYTES + 200 * 1024 * 1024,
        ]
        .into_iter();
        assert!(
            cache.make_room_for_load(now + RECENT_REUSE_WINDOW, peak, false, || readings
                .next()
                .map(memory))
        );
        assert_eq!(cache.resident_sessions(), vec![BgeSmallZh]);
        assert!(!cache.make_room_for_load(now, peak, false, || None));
        assert_eq!(cache.resident_sessions(), vec![BgeSmallZh]);
        assert!(!cache.make_room_for_load(now, peak, true, || None));
        assert_eq!(cache.resident_sessions(), vec![BgeSmallZh]);
    }

    #[test]
    fn impossible_old_model_admissions_do_not_evict_or_reload_common_sessions() {
        let now = Instant::now();
        let mut cache = SessionCache::default();
        load(&mut cache, MinilmL12, now);
        load(&mut cache, ChineseClipImage, now);
        let peak = crate::semantic_models::estimated_cold_peak(BgeRerankerV2M3);
        // Even releasing all 640 MiB cannot fit this cold load in 2 GiB.
        let available = memory((2048 - 640) * 1024 * 1024);
        for turn in 1..=4 {
            let at = now + Duration::from_secs(turn * 90);
            assert!(!cache.make_room_for_load(at, peak, false, || Some(available)));
            assert_eq!(cache.active(), Some(&estimate_mib(ChineseClipImage)));
            for kind in [MinilmL12, ChineseClipImage] {
                assert!(
                    cache.prepare(kind, at, false),
                    "{kind:?} would reread its weights"
                );
            }
            assert_eq!(cache.resident_sessions(), vec![MinilmL12, ChineseClipImage]);
        }
        // The same preflight also protects a manual request whose budget is
        // impossible even when recent eviction is permitted.
        assert!(!cache.make_room_for_load(now, peak, true, || Some(available)));
        assert_eq!(cache.resident_sessions().len(), 2);
    }

    #[test]
    fn insufficient_commit_preserves_sessions_even_when_physical_ram_is_plentiful() {
        let now = Instant::now();
        let mut cache = SessionCache::default();
        load(&mut cache, MinilmL12, now);
        let available = AvailableMemory {
            physical_bytes: 8 << 30,
            commit_bytes: crate::semantic_metrics::MEMORY_RESERVE_BYTES,
        };
        assert!(!cache.make_room_for_load(
            now + RECENT_REUSE_WINDOW,
            crate::semantic_models::estimated_cold_peak(BgeRerankerV2M3),
            true,
            || Some(available),
        ));
        assert_eq!(cache.resident_sessions(), vec![MinilmL12]);
    }

    #[test]
    fn an_allocator_that_keeps_freed_memory_does_not_trigger_the_remaining_evictions() {
        let now = Instant::now();
        let mut cache = SessionCache::default();
        load(&mut cache, MinilmL12, now);
        load(&mut cache, ChineseClipImage, now);
        let available = memory(crate::semantic_metrics::MEMORY_RESERVE_BYTES + 10 * 1024 * 1024);
        let peak = 300 * 1024 * 1024;
        assert!(
            !cache.make_room_for_load(now + RECENT_REUSE_WINDOW, peak, false, || Some(available))
        );
        assert_eq!(cache.resident_sessions(), vec![ChineseClipImage]);
        assert_eq!(cache.active(), Some(&estimate_mib(ChineseClipImage)));
        // A new probe cannot repeat the destructive attempt against the last
        // useful session when even its estimated release is now insufficient.
        assert!(
            !cache.make_room_for_load(now + RECENT_REUSE_WINDOW, peak, false, || Some(available))
        );
        assert_eq!(cache.resident_sessions(), vec![ChineseClipImage]);
    }
}
