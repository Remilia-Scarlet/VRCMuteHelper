//! Thread-safe, atomically persisted shared usage store (`SharedUsageStore`) backed by `usage.json`.
//!
//! Guards against overwriting corrupted or unreadable history files: if startup load fails,
//! counters continue accumulating in memory while writes return errors until repaired and reopened.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use tracing::warn;

use super::ledger::{UsageSnapshot, UsageStats};
use super::pricing::Charge;
use crate::ConfigError;

impl UsageStats {
    /// Store `usage.json` right beside `config.json` (e.g. `%AppData%\VRCMuteHelper\usage.json`).
    pub fn path_beside_config(config_path: &Path) -> PathBuf {
        config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("usage.json")
    }

    /// Only a missing file is a new ledger. Other failures must not authorize a write.
    pub fn try_load(path: &Path) -> Result<Self, ConfigError> {
        let raw = match fs::read(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.into(),
                    source,
                })
            }
        };
        let mut stats: Self =
            serde_json::from_slice(&raw).map_err(|source| ConfigError::Parse {
                path: path.into(),
                source,
            })?;
        stats.rollover_for_current_date();
        Ok(stats)
    }

    /// Best-effort display only. Use `try_load` or `SharedUsageStore` before changing usage.
    pub fn load_or_default(path: &Path) -> Self {
        Self::try_load(path).unwrap_or_else(|err| {
            warn!(%err, "Cannot load usage history; displaying empty usage without changing the file");
            Self::default()
        })
    }

    /// Atomically persist `self` to `path`, refusing to overwrite if an existing file is unreadable or corrupt.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        // Direct users may have received the display fallback from `load_or_default`.
        Self::try_load(path)?;
        self.write_atomic(path)
    }

    fn write_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let json = serde_json::to_string_pretty(self)?;
        let tmp_path = path.with_extension("json.tmp");
        fs::write(&tmp_path, json).map_err(|source| ConfigError::Write {
            path: tmp_path.clone(),
            source,
        })?;
        fs::rename(&tmp_path, path).map_err(|source| ConfigError::Write {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(())
    }
}

struct SharedUsageInner {
    path: PathBuf,
    // Never retry with an empty baseline, even if the original file becomes readable again.
    load_error: Option<ConfigError>,
    usage: UsageSnapshot,
}

impl SharedUsageInner {
    fn persist(&self, stats: &UsageStats) -> Result<(), ConfigError> {
        if let Some(err) = &self.load_error {
            return Err(ConfigError::Write {
                path: self.path.clone(),
                source: io::Error::other(format!(
                    "usage persistence disabled until the store is reopened: {err}"
                )),
            });
        }
        stats.write_atomic(&self.path)
    }
}

/// Thread-safe shared usage ledger allowing Speak and Translate channels to atomically record
/// server-reported token usage into the same `usage.json` without overwriting each other.
#[derive(Clone)]
pub struct SharedUsageStore {
    inner: Arc<Mutex<SharedUsageInner>>,
}

impl SharedUsageStore {
    /// On load failure, keep counting in memory but return errors for writes until reopened.
    pub fn open(path: PathBuf) -> Self {
        let (stats, load_error) = match UsageStats::try_load(&path) {
            Ok(stats) => (stats, None),
            Err(err) => {
                warn!(%err, "Usage history unavailable; preserving the original file and counting in memory only. Repair the file and reopen the store to resume saving");
                (UsageStats::default(), Some(err))
            }
        };
        Self {
            inner: Arc::new(Mutex::new(SharedUsageInner {
                path,
                load_error,
                usage: UsageSnapshot {
                    stats,
                    ..Default::default()
                },
            })),
        }
    }

    /// Return a monotonic-revision snapshot of current session and persisted usage, rolling over dates if needed.
    pub fn snapshot(&self) -> UsageSnapshot {
        let mut guard = self.inner.lock().expect("usage store lock");
        if guard.usage.stats.rollover_for_current_date_changed() {
            guard.usage.revision += 1;
        }
        guard.usage.clone()
    }

    /// Record text/ASR token usage for `model` at the current UTC time and atomically flush `usage.json`.
    pub fn record_tokens(
        &self,
        input_tokens: u64,
        output_tokens: u64,
        model: &str,
    ) -> Result<UsageSnapshot, ConfigError> {
        self.record(Charge::tokens(
            input_tokens,
            output_tokens,
            model,
            Utc::now(),
        ))
    }

    /// Record multimodal (audio/text) token usage for `model` and atomically flush `usage.json`.
    pub fn record_detailed_tokens(
        &self,
        audio_input_tokens: u64,
        text_input_tokens: u64,
        text_output_tokens: u64,
        audio_output_tokens: u64,
        model: &str,
    ) -> Result<UsageSnapshot, ConfigError> {
        self.record(Charge::detailed(
            audio_input_tokens,
            text_input_tokens,
            text_output_tokens,
            audio_output_tokens,
            model,
            Utc::now(),
        ))
    }

    fn record(&self, charge: Charge) -> Result<UsageSnapshot, ConfigError> {
        let mut guard = self.inner.lock().expect("usage store lock");
        let rolled_over = guard.usage.stats.rollover_for_current_date_changed();
        if guard.usage.record_charge(charge) {
            let saved = guard.persist(&guard.usage.stats);
            guard.usage.unsaved = saved.is_err();
            guard.usage.revision += 1;
            saved?;
        } else if rolled_over {
            guard.usage.revision += 1;
        }
        Ok(guard.usage.clone())
    }

    /// Clear all session, daily, monthly, and total counters and atomically persist the empty ledger.
    pub fn reset_all(&self) -> Result<UsageSnapshot, ConfigError> {
        let mut guard = self.inner.lock().expect("usage store lock");
        let cleared = UsageSnapshot {
            revision: guard.usage.revision + 1,
            ..Default::default()
        };
        if let Err(err) = guard.persist(&cleared.stats) {
            guard.usage.unsaved = true;
            guard.usage.revision += 1;
            return Err(err);
        }
        guard.usage = cleared;
        Ok(guard.usage.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TestDir;

    #[test]
    fn channel_snapshots_stay_ordered_across_failures_and_reset() {
        let dir = TestDir::new();
        let path = dir.join("usage.json");
        let speak = SharedUsageStore::open(path.clone());
        let translate = speak.clone();
        let saved = translate.record_tokens(1, 2, "mt").unwrap();
        let tmp = path.with_extension("json.tmp");
        fs::create_dir(&tmp).unwrap();
        assert!(speak.record_tokens(1, 2, "asr").is_err());
        let unsaved = speak.snapshot();
        assert!(unsaved.unsaved && unsaved.revision > saved.revision);
        fs::remove_dir(&tmp).unwrap();
        let reset = translate.reset_all().unwrap();
        assert!(!reset.unsaved && reset.revision > unsaved.revision);
        assert_eq!(speak.snapshot().revision, reset.revision);
    }

    #[test]
    fn usage_stats_round_trip_disk() {
        let dir = TestDir::new();
        let path = dir.join("usage.json");

        let mut stats = UsageStats::default();
        stats.record_tokens(1_000, 200, "qwen-audio-3.1-asr-flash-streaming");
        stats.save(&path).expect("save usage.json");

        let loaded = UsageStats::load_or_default(&path);
        assert_eq!(loaded.today_input_tokens, 1_000);
        assert_eq!(loaded.today_output_tokens, 200);
        assert_eq!(loaded.today_total_tokens(), 1_200);
        // 1000 * 6e-6 + 200 * 4.5e-6 = 0.006 + 0.0009 = 0.0069
        assert!((loaded.today_cost_cny - 0.0069).abs() < 1e-9);
        assert_eq!(
            loaded
                .today_by_model
                .get("qwen-audio-3.1-asr-flash-streaming")
                .map(|m| m.total_tokens()),
            Some(1_200)
        );
    }

    #[test]
    fn missing_ledger_is_created_on_first_charge_and_shared_across_channels() {
        let dir = TestDir::new();
        let path = dir.join("usage.json");
        let speak = SharedUsageStore::open(path.clone());
        let translate = speak.clone();
        let model = "qwen3.8-livetranslate-flash-realtime";
        translate
            .record_detailed_tokens(0, 999, 0, 0, model)
            .unwrap();
        assert!(!path.exists());
        speak.record_tokens(12, 8, "qwen-mt-flash").unwrap();
        let snap = translate
            .record_detailed_tokens(50, 999, 20, 5, model)
            .unwrap();
        assert_eq!(snap.session_tokens, 95);
        assert_eq!(snap.session_by_model[model].input_tokens, 50);
        assert_eq!(snap.session_by_model[model].output_tokens, 25);
        assert!((snap.session_by_model[model].cost_cny - 0.0048).abs() < 1e-12);
        assert_eq!(snap.session_by_model, snap.stats.total_by_model);
        assert_eq!(snap.session_cost_cny, snap.stats.total_cost_cny);
        let reloaded = SharedUsageStore::open(path.clone()).snapshot();
        assert_eq!(reloaded.session_tokens, 0);
        assert_eq!(reloaded.stats.total_input_tokens, 62);
        assert_eq!(reloaded.stats.total_output_tokens, 33);
        translate.reset_all().unwrap();
        assert_eq!(speak.snapshot().session_tokens, 0);
        assert_eq!(UsageStats::try_load(&path).unwrap(), UsageStats::default());
    }

    #[test]
    fn legacy_json_without_model_maps_keeps_total_across_months() {
        let dir = TestDir::new();
        let path = dir.join("usage.json");
        let raw = r#"{
            "day_key":"2000-12-31", "month_key":"2000-12",
            "today_input_tokens":10, "today_output_tokens":5, "today_cost_cny":0.1,
            "month_input_tokens":20, "month_output_tokens":10, "month_cost_cny":0.2,
            "total_input_tokens":100, "total_output_tokens":50, "total_cost_cny":1.5
        }"#;
        fs::write(&path, raw).unwrap();
        let store = SharedUsageStore::open(path.clone());
        let stats = store.snapshot().stats;
        assert_eq!(stats.today_total_tokens(), 0);
        assert_eq!(stats.month_total_tokens(), 0);
        assert_eq!(stats.total_cost_cny, 1.5);
        assert!(stats.total_by_model.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);
        store.record_tokens(2, 3, "custom").unwrap();
        let saved = UsageStats::try_load(&path).unwrap();
        assert_eq!(saved.month_total_tokens(), 5);
        assert_eq!(saved.total_input_tokens, 102);
        assert_eq!(saved.total_output_tokens, 53);
    }

    #[test]
    fn malformed_history_is_not_overwritten_by_record_reset_or_direct_save() {
        let dir = TestDir::new();
        let path = dir.join("usage.json");
        for raw in [
            r#"{"total_input_tokens":123"#,
            "{}",
            "[]",
            r#"{"unrelated":123}"#,
        ] {
            fs::write(&path, raw).unwrap();
            assert!(matches!(
                UsageStats::try_load(&path),
                Err(ConfigError::Parse { .. })
            ));
            let fallback = UsageStats::load_or_default(&path);
            assert!(fallback.save(&path).is_err());
            let store = SharedUsageStore::open(path.clone());
            assert!(store.record_tokens(3, 1, "custom").is_err());
            assert!(store.record_detailed_tokens(4, 0, 1, 0, "custom").is_err());
            assert!(store.reset_all().is_err());
            assert_eq!(store.snapshot().session_tokens, 9);
            assert!(store.snapshot().unsaved);
            assert_eq!(fs::read_to_string(&path).unwrap(), raw);
            assert!(!path.with_extension("json.tmp").exists());
        }
    }

    #[test]
    fn successful_retry_persists_in_memory_charges_and_clears_warning() {
        let dir = TestDir::new();
        let path = dir.join("usage.json");
        let store = SharedUsageStore::open(path.clone());
        let tmp = path.with_extension("json.tmp");
        fs::create_dir(&tmp).unwrap();
        assert!(store.record_tokens(5, 2, "model").is_err());
        assert!(store.snapshot().unsaved);
        fs::remove_dir(tmp).unwrap();
        let saved = store.record_tokens(3, 1, "model").unwrap();
        assert!(!saved.unsaved);
        assert_eq!(saved.session_tokens, 11);
        assert_eq!(UsageStats::try_load(&path).unwrap().total_input_tokens, 8);
    }

    #[test]
    fn read_error_disables_writes_until_reopened_even_after_repair() {
        let dir = TestDir::new();
        let path = dir.join("usage.json");
        // A directory is a reproducible read error even when running as administrator.
        fs::create_dir(&path).unwrap();
        assert!(matches!(
            UsageStats::try_load(&path),
            Err(ConfigError::Read { .. })
        ));
        let store = SharedUsageStore::open(path.clone());
        fs::remove_dir(&path).unwrap();
        let mut restored = UsageStats::default();
        restored.record_tokens(100, 50, "restored");
        restored.save(&path).unwrap();
        let original = fs::read(&path).unwrap();
        assert!(store.record_tokens(1, 2, "custom").is_err());
        assert!(store.reset_all().is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        let reopened = SharedUsageStore::open(path);
        let snap = reopened.record_tokens(5, 0, "custom").unwrap();
        assert_eq!(snap.stats.total_input_tokens, 105);
        assert_eq!(snap.session_tokens, 5);
    }

    #[test]
    fn idle_snapshot_rolls_over_day_and_month_without_writing_or_resetting_session() {
        let dir = TestDir::new();
        let path = dir.join("usage.json");
        let store = SharedUsageStore::open(path.clone());
        let first = store.record_tokens(7, 3, "custom").unwrap();
        let original = fs::read(&path).unwrap();
        store.inner.lock().unwrap().usage.stats.day_key = "2000-12-30".into();
        let next_day = store.snapshot();
        assert_eq!(next_day.stats.day_key, UsageStats::default().day_key);
        assert_eq!(next_day.stats.today_total_tokens(), 0);
        assert_eq!(next_day.stats.today_cost_cny, 0.0);
        assert!(next_day.stats.today_by_model.is_empty());
        assert_eq!(next_day.stats.month_by_model, first.stats.month_by_model);
        assert_eq!(next_day.stats.month_total_tokens(), 10);
        assert_eq!(fs::read(&path).unwrap(), original);

        let last_day = store.record_tokens(2, 1, "custom").unwrap();
        let original = fs::read(&path).unwrap();
        {
            let mut guard = store.inner.lock().unwrap();
            guard.usage.stats.day_key = "2000-12-31".into();
            guard.usage.stats.month_key = "2000-12".into();
        }
        let next_month = store.snapshot();
        assert_eq!(next_month.stats.month_key, UsageStats::default().month_key);
        assert_eq!(next_month.stats.today_total_tokens(), 0);
        assert_eq!(next_month.stats.month_total_tokens(), 0);
        assert_eq!(next_month.stats.month_cost_cny, 0.0);
        assert!(next_month.stats.today_by_model.is_empty());
        assert!(next_month.stats.month_by_model.is_empty());
        assert_eq!(
            next_month.stats.total_by_model,
            last_day.stats.total_by_model
        );
        assert_eq!(next_month.session_tokens, 13);
        assert_eq!(next_month.session_by_model, last_day.session_by_model);
        assert_eq!(next_month.session_cost_cny, last_day.session_cost_cny);
        assert_eq!(fs::read(&path).unwrap(), original);
        let next = store.record_tokens(4, 0, "custom").unwrap();
        assert_eq!(next.stats.month_total_tokens(), 4);
        assert_eq!(next.stats.total_input_tokens, 13);
    }

    #[test]
    fn open_load_failure_and_failed_reset_report_unsaved_with_new_revision() {
        // Case A: corrupted usage.json on open, then user clicks "Reset usage" before any charge.
        let dir = TestDir::new();
        let bad_path = dir.join("bad_usage.json");
        fs::write(&bad_path, "{").unwrap();
        let bad_store = SharedUsageStore::open(bad_path);
        let initial = bad_store.snapshot();
        assert!(bad_store.reset_all().is_err());
        let after_bad_reset = bad_store.snapshot();
        assert!(
            after_bad_reset.unsaved,
            "failed reset_all on unreadable store must set unsaved=true so UI surfaces the error"
        );
        assert!(
            after_bad_reset.revision > initial.revision || initial.unsaved,
            "failed reset_all must advance revision or start with unsaved=true"
        );

        // Case B: healthy store whose disk write fails transiently during reset_all.
        let ok_path = dir.join("ok_usage.json");
        let ok_store = SharedUsageStore::open(ok_path.clone());
        let before = ok_store.record_tokens(5, 2, "custom").unwrap();
        assert!(!before.unsaved);
        let tmp = ok_path.with_extension("json.tmp");
        fs::create_dir(&tmp).unwrap();
        assert!(ok_store.reset_all().is_err());
        let after_fail = ok_store.snapshot();
        fs::remove_dir(&tmp).unwrap();
        assert!(
            after_fail.unsaved,
            "failed reset_all must set unsaved=true so UI shows persistence failure banner"
        );
        assert!(
            after_fail.revision > before.revision,
            "failed reset_all must advance revision so UI does not ignore the snapshot"
        );
    }

    #[test]
    fn snapshot_date_rollover_advances_revision_for_multi_channel_ordering() {
        let dir = TestDir::new();
        let path = dir.join("usage.json");
        let store = SharedUsageStore::open(path);
        let before = store.record_tokens(7, 3, "custom").unwrap();

        store.inner.lock().unwrap().usage.stats.day_key = "2000-12-30".into();
        let next_day = store.snapshot();
        assert_eq!(next_day.stats.today_total_tokens(), 0);
        assert!(
            next_day.revision > before.revision,
            "day rollover in snapshot() must advance revision so older same-revision snapshots cannot overwrite it"
        );

        {
            let mut guard = store.inner.lock().unwrap();
            guard.usage.stats.day_key = "2000-12-31".into();
            guard.usage.stats.month_key = "2000-12".into();
        }
        let next_month = store.snapshot();
        assert_eq!(next_month.stats.month_total_tokens(), 0);
        assert!(
            next_month.revision > next_day.revision,
            "month rollover in snapshot() must advance revision"
        );
    }
}
