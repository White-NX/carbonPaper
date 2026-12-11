use std::collections::BTreeMap;

pub use crate::calendar::CalendarDay;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ai::config::{screening_endpoint, trim_endpoint_input, ApiKeyBinding};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct RecapSettings {
    pub enabled: bool,
    pub enabled_since: Option<String>,
    pub provider_id: Option<String>,
    pub language: String,
    pub include_key_details: bool,
    /// Enables the local MiniLM index used by semantic recap search. Keyword
    /// search remains available when this is disabled.
    #[serde(default = "default_semantic_search_enabled")]
    pub semantic_search_enabled: bool,
    pub batch_input_tokens: u64,
    pub batch_output_tokens: u64,
    pub request_output_tokens: u32,
    pub answer_tokens: u32,
    pub evidence_rounds: u32,
    pub mainline_reserve_percent: u32,
    #[serde(default)]
    pub budget_version: u32,
    pub daily_input_tokens: u64,
    pub daily_output_tokens: u64,
    pub screening_input_tokens: u64,
    pub screening: ScreeningSettings,
}

impl Default for RecapSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            enabled_since: None,
            provider_id: None,
            language: "zh-CN".into(),
            include_key_details: true,
            semantic_search_enabled: true,
            batch_input_tokens: 128_000,
            batch_output_tokens: 64_000,
            request_output_tokens: 32_000,
            answer_tokens: 4_000,
            evidence_rounds: 12,
            mainline_reserve_percent: 10,
            budget_version: 2,
            daily_input_tokens: 432_000,
            daily_output_tokens: 384_000,
            screening_input_tokens: 2_000_000,
            screening: ScreeningSettings::default(),
        }
    }
}

fn default_semantic_search_enabled() -> bool {
    true
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreeningSettings {
    pub enabled: bool,
    pub base_url: String,
    pub model: String,
    /// Only the encrypted settings payload contains this field. Views clear it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_key_binding: Option<ApiKeyBinding>,
    pub has_api_key: bool,
}

impl std::fmt::Debug for ScreeningSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreeningSettings")
            .field("enabled", &self.enabled)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("has_api_key", &self.api_key.is_some())
            .finish()
    }
}

impl Default for ScreeningSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: "https://api.typesafe.ai/v1".into(),
            model: "jev-1.13.0".into(),
            api_key: None,
            api_key_binding: None,
            has_api_key: false,
        }
    }
}

impl ScreeningSettings {
    fn saved_binding(&self) -> Option<ApiKeyBinding> {
        let binding = ApiKeyBinding::screening(&screening_endpoint(&self.base_url).ok()?);
        self.api_key_binding
            .as_ref()
            .is_none_or(|saved| saved == &binding)
            .then_some(binding)
    }

    pub(crate) fn bind_key_from(&mut self, previous: &Self) -> Result<(), String> {
        self.base_url = trim_endpoint_input(&self.base_url);
        let binding = screening_endpoint(&self.base_url).map(|url| ApiKeyBinding::screening(&url));
        let key = match self.api_key.take() {
            Some(key) => Some(key),
            None if binding
                .as_ref()
                .ok()
                .is_some_and(|value| previous.saved_binding().as_ref() == Some(value)) =>
            {
                previous.api_key.clone()
            }
            None => None,
        }
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty());
        self.api_key_binding = key.as_ref().map(|_| binding).transpose()?;
        self.api_key = key;
        Ok(())
    }

    pub(super) fn checked_api_key(&self, endpoint: &reqwest::Url) -> Result<Option<&str>, String> {
        let key = self.api_key.as_deref().filter(|key| !key.is_empty());
        if key.is_some()
            && self.api_key_binding.as_ref() != Some(&ApiKeyBinding::screening(endpoint))
        {
            return Err("RECAP_SCREENING_KEY_UNREADABLE".into());
        }
        Ok(key)
    }
}

impl RecapSettings {
    pub(crate) fn request_limit(&self) -> u64 {
        u64::from(
            self.evidence_rounds
                .clamp(1, super::budget::MAX_EVIDENCE_ROUNDS),
        ) + 4
    }

    pub(crate) fn tool_call_limit(&self) -> usize {
        self.evidence_rounds
            .clamp(1, super::budget::MAX_EVIDENCE_ROUNDS) as usize
            * 4
    }

    /// The stored recap language is legacy data; the application preference is authoritative.
    pub(crate) fn with_app_language(mut self) -> Self {
        let language = crate::registry_config::get_string("language").unwrap_or_default();
        self.language = crate::i18n::supported_locale(&language);
        self
    }

    /// Upgrade only the complete, untouched legacy budget tuple. Explicitly
    /// customized limits remain authoritative, including small output budgets.
    pub fn current_defaults(mut self) -> Self {
        if self.screening.api_key.is_some() && self.screening.api_key_binding.is_none() {
            self.screening.api_key_binding = self.screening.saved_binding();
        }
        // Key details are part of the searchable recap contract now. Older
        // payloads may contain false, but reads and saves always normalize it.
        self.include_key_details = true;
        if self.budget_version < 2 {
            let tuple = (
                self.batch_input_tokens,
                self.batch_output_tokens,
                self.daily_input_tokens,
                self.daily_output_tokens,
            );
            if self.budget_version == 0 && tuple == (36_000, 6_000, 216_000, 36_000) {
                let defaults = Self::default();
                self.batch_input_tokens = defaults.batch_input_tokens;
                self.batch_output_tokens = defaults.batch_output_tokens;
                self.daily_input_tokens = defaults.daily_input_tokens;
                self.daily_output_tokens = defaults.daily_output_tokens;
            } else if tuple == (36_000, 64_000, 432_000, 384_000) {
                self.batch_input_tokens = Self::default().batch_input_tokens;
            }
            self.budget_version = 2;
        }
        self
    }

    pub fn view(mut self) -> Self {
        self = self.current_defaults();
        self.screening.has_api_key = self
            .screening
            .api_key
            .as_ref()
            .is_some_and(|s| !s.is_empty());
        self.screening.api_key = None;
        self.screening.api_key_binding = None;
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(4_000..=1_000_000).contains(&self.batch_input_tokens)
            || !(1_000..=64_000).contains(&self.batch_output_tokens)
            || !(1_000..=64_000).contains(&self.request_output_tokens)
            || !(512..=16_000).contains(&self.answer_tokens)
            || !(1..=super::budget::MAX_EVIDENCE_ROUNDS).contains(&self.evidence_rounds)
            || self.mainline_reserve_percent > 50
            || self.daily_input_tokens < self.batch_input_tokens
            || self.daily_output_tokens < self.batch_output_tokens
            || self.daily_input_tokens > 10_000_000
            || self.daily_output_tokens > 1_000_000
            || !(1_000..=20_000_000).contains(&self.screening_input_tokens)
            || self.language.len() > 32
        {
            return Err("RECAP_INVALID_SETTINGS".into());
        }
        let s = &self.screening;
        if s.enabled
            && (s.model.trim().is_empty()
                || s.model.len() > 200
                || s.base_url.len() > 512
                || screening_endpoint(&s.base_url).is_err()
                || s.api_key.as_ref().is_some_and(|k| k.len() > 2048))
        {
            return Err("RECAP_INVALID_SETTINGS".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Evidence {
    pub id: i64,
    pub timestamp_ms: i64,
    pub process_name: String,
    pub window_title: String,
    pub page_url: String,
    pub text: String,
    pub segment: String,
    /// Original filtered OCR character positions supplied in this run only.
    /// Do not enlarge encrypted evidence payloads or carry visibility across runs.
    #[serde(skip)]
    pub supplied_ranges: Vec<(usize, usize)>,
    pub context: String,
    pub novelty: f64,
    pub span_ms: i64,
    #[serde(default)]
    pub screening: ScreeningSignal,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ScreeningSignal {
    pub category: String,
    pub confidence: f64,
    pub result: bool,
    #[serde(default)]
    pub related_previous: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceRef {
    pub id: i64,
    pub timestamp_ms: i64,
    pub process_name: String,
    pub window_title: String,
}
impl From<&Evidence> for SourceRef {
    fn from(e: &Evidence) -> Self {
        Self {
            id: e.id,
            timestamp_ms: e.timestamp_ms,
            process_name: e.process_name.clone(),
            window_title: e.window_title.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecapDetail {
    pub text: String,
    pub evidence_ids: Vec<i64>,
}

/// Unresolved model references are retained as warnings, never as source grants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecapWarning {
    pub field: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference_ids: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RecapActivity {
    pub id: String,
    pub task_id: String,
    pub task_title: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<RecapDetail>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub segments: Vec<String>,
    pub sources: Vec<SourceRef>,
    #[serde(default)]
    pub member_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<RecapWarning>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RecapBatch {
    pub start_ms: i64,
    pub end_ms: i64,
    pub updated_at_ms: i64,
    pub status: String,
    pub activities: Vec<RecapActivity>,
    /// Local directory also retains material that did not fit the model request.
    pub records: Vec<SourceRef>,
    pub coverage: usize,
    pub error: Option<String>,
    #[serde(default)]
    pub attempts: Vec<RecapAttempt>,
    /// Derived from corrected activities, loaded from its own encrypted cache.
    #[serde(default)]
    pub summary: Option<RecapSummary>,
    #[serde(default)]
    pub summary_error: Option<String>,
    #[serde(default)]
    pub validation_version: u32,
    #[serde(default)]
    pub budget_hash: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RecapSummary {
    pub overview: String,
    pub overview_activity_ids: Vec<String>,
    pub topics: Vec<RecapTopic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<RecapWarning>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RecapTopic {
    pub task_id: String,
    /// Resolved locally from the corrected task, never invented by the model.
    #[serde(default)]
    pub title: String,
    pub text: String,
    pub activity_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<RecapWarning>,
}

/// A derived relationship between concrete tasks, without changing their IDs,
/// occurrences or user corrections. An empty list is a valid scattered day.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RecapMainlines {
    pub items: Vec<RecapMainline>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RecapMainline {
    #[serde(default)]
    pub id: String,
    pub title: String,
    pub text: String,
    pub task_ids: Vec<String>,
    pub activity_ids: Vec<String>,
    pub evidence_ids: Vec<i64>,
    /// Resolved locally; models cannot supply source metadata.
    #[serde(default)]
    pub sources: Vec<SourceRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<RecapWarning>,
}

/// Bounded previews are private recap data and are persisted only inside the
/// encrypted batch payload. Progress notifications never carry this content.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RecapAttempt {
    pub id: String,
    pub batch_start_ms: i64,
    pub kind: String,
    pub model: String,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub status: String,
    pub reasoning: String,
    pub text: String,
    pub reasoning_chars: usize,
    pub text_chars: usize,
    pub max_output_tokens: u32,
    pub input_estimate: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub truncated: bool,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_calls: Vec<RecapEvidenceCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecapEvidenceCall {
    pub tool: String,
    pub arguments: String,
    pub source_ids: Vec<i64>,
    pub activity_ids: Vec<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct RecapProgress {
    pub run_id: String,
    pub date: String,
    pub started_at_ms: i64,
    pub updated_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub version: u64,
    pub stage: String,
    pub total_batches: usize,
    pub completed_batches: usize,
    pub batch_start_ms: Option<i64>,
    pub attempts: Vec<RecapAttempt>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TaskThread {
    pub id: String,
    pub title: String,
    pub activity_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Corrections {
    pub names: BTreeMap<String, String>,
    /// Corrections follow evidence IDs across regenerated activity boundaries.
    pub assignments: BTreeMap<i64, String>,
    pub merges: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CorrectionHistory {
    pub current: Corrections,
    pub undo: Vec<Corrections>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Correction {
    Rename {
        task_id: String,
        title: String,
    },
    Merge {
        from: String,
        into: String,
    },
    Move {
        activity_id: String,
        task_id: Option<String>,
        title: Option<String>,
    },
    Undo,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RecapUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub screening_input_tokens: u64,
    pub requests: u64,
    #[serde(default)]
    pub unconfirmed_input_tokens: u64,
    #[serde(default)]
    pub unconfirmed_output_tokens: u64,
    #[serde(default)]
    pub unconfirmed_requests: u64,
    #[serde(default)]
    pub unconfirmed_screening_input_tokens: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct RecapDay {
    pub date: String,
    pub calendar: CalendarDay,
    pub batches: Vec<RecapBatch>,
    pub threads: Vec<TaskThread>,
    pub mainlines: Option<RecapMainlines>,
    pub mainlines_error: Option<String>,
    pub mainlines_updated_at_ms: i64,
    pub mainlines_pending: bool,
    pub mainlines_attempts: Vec<RecapAttempt>,
    pub usage: RecapUsage,
    pub can_undo: bool,
    pub running: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DraftActivity {
    pub task_id: Option<String>,
    pub task_title: String,
    pub text: String,
    pub evidence_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<RecapDetail>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Gap {
    pub question: String,
    pub evidence_ids: Vec<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Draft {
    pub activities: Vec<DraftActivity>,
    #[serde(default)]
    pub gaps: Vec<Gap>,
}

pub fn digest(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}
pub fn limited(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

pub fn day_bounds(date: &str) -> Result<(i64, i64), String> {
    let calendar = CalendarDay::local(date)?;
    Ok((calendar.start_ms, calendar.end_ms))
}

pub fn apply_corrections(batches: &mut [RecapBatch], corrections: &Corrections) -> Vec<TaskThread> {
    let resolve = |id: &str| {
        let mut current = id.to_string();
        for _ in 0..corrections.merges.len() {
            match corrections.merges.get(&current) {
                Some(next) => current = next.clone(),
                None => break,
            }
        }
        current
    };
    let mut threads: BTreeMap<String, TaskThread> = BTreeMap::new();
    for batch in batches {
        let original = std::mem::take(&mut batch.activities);
        for activity in original {
            let mut groups = BTreeMap::<String, Vec<SourceRef>>::new();
            // Unverified activities have no source identities to assign. Keep
            // their text and warning without manufacturing screenshot membership.
            if activity.sources.is_empty() && !activity.warnings.is_empty() {
                groups.entry(resolve(&activity.task_id)).or_default();
            }
            for source in &activity.sources {
                let task = resolve(
                    corrections
                        .assignments
                        .get(&source.id)
                        .map(String::as_str)
                        .unwrap_or(&activity.task_id),
                );
                groups.entry(task).or_default().push(source.clone());
            }
            let split = groups.len() > 1;
            for (task, sources) in groups {
                let mut a = activity.clone();
                a.task_id = task;
                if split {
                    a.id = format!("{}-{}", a.id, &digest(&a.task_id)[..8]);
                }
                if let Some(title) = corrections.names.get(&a.task_id) {
                    a.task_title = title.clone();
                }
                a.start_ms = sources
                    .iter()
                    .map(|s| s.timestamp_ms)
                    .min()
                    .unwrap_or(a.start_ms);
                a.end_ms = sources
                    .iter()
                    .map(|s| s.timestamp_ms)
                    .max()
                    .unwrap_or(a.end_ms);
                a.sources = sources;
                // A fact requiring evidence from both corrected tasks cannot
                // be attributed to either task on its own.
                a.details.retain(|detail| {
                    !detail.evidence_ids.is_empty()
                        && detail.evidence_ids.iter().all(|id| {
                            a.sources.iter().any(|s| s.id == *id)
                                || (!split
                                    && a.warnings.iter().any(|warning| {
                                        warning.reference_ids.contains(&serde_json::json!(id))
                                    }))
                        })
                });
                if split {
                    a.member_ids.retain(|id| {
                        resolve(
                            corrections
                                .assignments
                                .get(id)
                                .map(String::as_str)
                                .unwrap_or(&activity.task_id),
                        ) == a.task_id
                    });
                }
                let t = threads
                    .entry(a.task_id.clone())
                    .or_insert_with(|| TaskThread {
                        id: a.task_id.clone(),
                        title: a.task_title.clone(),
                        activity_ids: vec![],
                    });
                t.activity_ids.push(a.id.clone());
                batch.activities.push(a);
            }
        }
        batch.activities.sort_by_key(|a| a.start_ms);
    }
    threads.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screening_keys_require_the_original_service_endpoint() {
        let legacy: RecapSettings = serde_json::from_value(serde_json::json!({
            "screening": {"base_url": "https://EXAMPLE.com:443/v1/", "api_key": "old-key"}
        }))
        .unwrap();
        let saved = legacy.current_defaults().screening;
        let mut edit = ScreeningSettings {
            base_url: "https://example.com/v1".into(),
            ..Default::default()
        };
        edit.bind_key_from(&saved).unwrap();
        let original = screening_endpoint(&edit.base_url).unwrap();
        assert_eq!(edit.checked_api_key(&original).unwrap(), Some("old-key"));
        let changed = screening_endpoint("https://example.com/other").unwrap();
        assert!(edit.checked_api_key(&changed).is_err());
        assert!(!serde_json::to_string(
            &RecapSettings {
                screening: edit.clone(),
                ..Default::default()
            }
            .view()
        )
        .unwrap()
        .contains("api_key_binding"));

        let mut moved = ScreeningSettings {
            base_url: "https://new.example.com/v1".into(),
            ..Default::default()
        };
        moved.bind_key_from(&edit).unwrap();
        let new_endpoint = screening_endpoint(&moved.base_url).unwrap();
        assert_eq!(moved.checked_api_key(&new_endpoint).unwrap(), None);
        moved.api_key = Some("new-key".into());
        moved.bind_key_from(&edit).unwrap();
        assert_eq!(
            moved.checked_api_key(&new_endpoint).unwrap(),
            Some("new-key")
        );
    }
    #[test]
    fn corrections_keep_source_less_warning_entries_without_assigning_screenshots() {
        let mut batch = batch();
        batch.activities[0].sources.clear();
        batch.activities[0].member_ids.clear();
        batch.activities[0].warnings.push(RecapWarning {
            field: "evidence_ids".into(),
            reason: "unknown_reference".into(),
            reference_ids: vec![serde_json::json!(99)],
        });
        let mut corrections = Corrections::default();
        corrections
            .names
            .insert("new-model-id".into(), "Corrected name".into());
        let mut batches = vec![batch];
        let threads = apply_corrections(&mut batches, &corrections);
        assert_eq!(batches[0].activities.len(), 1);
        assert_eq!(threads[0].title, "Corrected name");
        assert!(batches[0].activities[0].sources.is_empty());
        assert!(batches[0].activities[0].member_ids.is_empty());
        assert_eq!(batches[0].activities[0].warnings.len(), 1);
    }
    fn batch() -> RecapBatch {
        RecapBatch {
            start_ms: 0,
            end_ms: 100,
            updated_at_ms: 0,
            status: "ready".into(),
            records: vec![],
            coverage: 2,
            error: None,
            attempts: vec![],
            summary: None,
            summary_error: None,
            activities: vec![RecapActivity {
                details: vec![],
                id: "regenerated".into(),
                task_id: "new-model-id".into(),
                task_title: "Generated name".into(),
                text: "Observed activity".into(),
                start_ms: 10,
                end_ms: 20,
                segments: vec!["s".into()],
                member_ids: vec![1, 2, 3],
                sources: vec![
                    SourceRef {
                        id: 1,
                        timestamp_ms: 10,
                        process_name: String::new(),
                        window_title: String::new(),
                    },
                    SourceRef {
                        id: 2,
                        timestamp_ms: 20,
                        process_name: String::new(),
                        window_title: String::new(),
                    },
                ],
                warnings: vec![],
            }],
            validation_version: 0,
            budget_hash: String::new(),
        }
    }
    #[test]
    fn regenerated_groups_preserve_conflicting_user_assignments_without_majority_overwrite() {
        let mut correction = Corrections::default();
        correction.assignments.insert(1, "task-a".into());
        correction.assignments.insert(2, "task-b".into());
        correction.names.insert("task-a".into(), "My title".into());
        let mut batches = vec![batch()];
        let threads = apply_corrections(&mut batches, &correction);
        assert_eq!(threads.len(), 2);
        assert_eq!(batches[0].activities.len(), 2);
        assert_eq!(batches[0].activities[0].task_title, "My title");
        assert_eq!(batches[0].activities[1].sources[0].id, 2);
        assert_eq!(batches[0].activities[0].member_ids, vec![1]);
    }
    #[test]
    fn defaults_are_opt_in_and_views_and_debug_omit_secrets() {
        let mut s = RecapSettings::default();
        assert!(!s.enabled);
        assert!(!s.screening.enabled);
        s.validate().unwrap();
        s.screening.api_key = Some("private-test-key".into());
        assert!(!format!("{s:?}").contains("private-test-key"));
        let view = s.view();
        assert!(view.screening.has_api_key);
        assert!(!serde_json::to_string(&view)
            .unwrap()
            .contains("private-test-key"));
    }
    #[test]
    fn legacy_detail_opt_out_is_normalized_and_semantic_search_defaults_on() {
        let settings: RecapSettings =
            serde_json::from_str(r#"{"include_key_details":false}"#).unwrap();
        assert!(settings.semantic_search_enabled);
        assert!(settings.clone().current_defaults().include_key_details);
        assert!(settings.view().include_key_details);
        let disabled: RecapSettings =
            serde_json::from_str(r#"{"semantic_search_enabled":false}"#).unwrap();
        assert!(!disabled.current_defaults().semantic_search_enabled);
    }

    #[test]
    fn corrected_splits_only_keep_facts_with_all_their_sources() {
        let mut batch = batch();
        batch.activities[0].details = vec![
            RecapDetail {
                text: "First source fact".into(),
                evidence_ids: vec![1],
            },
            RecapDetail {
                text: "Combined conclusion".into(),
                evidence_ids: vec![1, 2],
            },
        ];
        let mut corrections = Corrections::default();
        corrections.assignments.insert(1, "first".into());
        corrections.assignments.insert(2, "second".into());
        let mut batches = vec![batch];
        apply_corrections(&mut batches, &corrections);
        assert_eq!(batches[0].activities[0].details.len(), 1);
        assert_eq!(
            batches[0].activities[0].details[0].text,
            "First source fact"
        );
        assert!(batches[0].activities[1].details.is_empty());
    }

    #[test]
    fn old_activities_and_settings_load_without_rewriting_history() {
        let mut value = serde_json::to_value(&batch().activities[0]).unwrap();
        value.as_object_mut().unwrap().remove("details");
        let old: RecapActivity = serde_json::from_value(value).unwrap();
        assert!(old.details.is_empty());
        let settings: RecapSettings = serde_json::from_str("{\"enabled\":true}").unwrap();
        assert!(settings.include_key_details);
        assert_eq!(old.text, "Observed activity");
    }
    #[test]
    fn app_language_overrides_legacy_recap_language_without_changing_other_settings() {
        let app_language = crate::i18n::supported_locale(
            &crate::registry_config::get_string("language").unwrap_or_default(),
        );
        let settings: RecapSettings = serde_json::from_value(serde_json::json!({
            "language": if app_language == "en" { "zh-CN" } else { "en" },
            "enabled": true,
            "answer_tokens": 2048,
            "screening": { "api_key": "private-test-key" }
        }))
        .unwrap();
        let effective = settings.with_app_language();
        assert_eq!(effective.language, app_language);
        assert!(effective.enabled);
        assert_eq!(effective.answer_tokens, 2048);
        assert_eq!(
            effective.screening.api_key.as_deref(),
            Some("private-test-key")
        );
    }
    #[test]
    fn legacy_default_budgets_upgrade_but_custom_and_current_budgets_survive() {
        let old = serde_json::json!({
            "enabled": true, "batch_input_tokens": 36000, "batch_output_tokens": 6000,
            "daily_input_tokens": 216000, "daily_output_tokens": 36000
        });
        let settings: RecapSettings = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(settings.budget_version, 0);
        let upgraded = settings.current_defaults();
        assert!(upgraded.enabled);
        assert_eq!(upgraded.batch_input_tokens, 128_000);
        assert_eq!(upgraded.batch_output_tokens, 64000);
        assert_eq!(upgraded.request_output_tokens, 32000);
        assert_eq!(
            upgraded.daily_input_tokens + upgraded.daily_output_tokens,
            816000
        );
        upgraded.validate().unwrap();
        let mut custom = old.clone();
        custom["daily_output_tokens"] = serde_json::json!(42000);
        let custom: RecapSettings = serde_json::from_value(custom).unwrap();
        let custom = custom.current_defaults();
        assert_eq!(custom.daily_output_tokens, 42000);
        assert_eq!(custom.batch_output_tokens, 6000);
        let mut intentional = old;
        intentional["budget_version"] = serde_json::json!(1);
        let intentional: RecapSettings = serde_json::from_value(intentional).unwrap();
        assert_eq!(intentional.current_defaults().batch_output_tokens, 6000);
        let previous = RecapSettings {
            batch_input_tokens: 36_000,
            budget_version: 1,
            ..Default::default()
        };
        assert_eq!(previous.current_defaults().batch_input_tokens, 128_000);
        let custom = RecapSettings {
            batch_input_tokens: 60_000,
            budget_version: 1,
            ..Default::default()
        };
        assert_eq!(custom.current_defaults().batch_input_tokens, 60_000);
    }
    #[test]
    fn four_hour_windows_are_half_open_and_only_closed_windows_are_returned() {
        let calendar = CalendarDay::in_zone("2026-01-01", chrono_tz::Asia::Shanghai).unwrap();
        let (start, end) = (calendar.start_ms, calendar.end_ms);
        let windows = calendar.closed_periods(end);
        assert_eq!(windows.len(), 6);
        assert_eq!(windows[0].0, start);
        assert_eq!(windows.last().unwrap().1, end);
        assert!(windows.windows(2).all(|w| w[0].1 == w[1].0));
        assert_eq!(calendar.closed_periods(windows[0].1 - 1).len(), 0);
        assert_eq!(calendar.closed_periods(windows[0].1).len(), 1);
        assert!(day_bounds("2026-02-30").is_err());
    }
}
