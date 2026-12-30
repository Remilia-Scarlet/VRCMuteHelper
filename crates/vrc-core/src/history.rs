//! Daily-partitioned JSONL chat & translation history store (`SharedHistoryStore`).
//!
//! Stores finalized Speak utterances and Translate subtitles as UTF-8 JSON Lines under
//! `<config_dir>/history/YYYY-MM-DD.jsonl` so users can browse them in the Settings console
//! or search the plain-text files directly with external tools.
//!
//! Design invariants:
//! - Appending a single record is O(1) and never rewrites previous lines.
//! - Corrupted or truncated lines are skipped on read without failing the entire day's log.
//! - Only files strictly matching `YYYY-MM-DD.jsonl` are listed, read, pruned, or cleared,
//!   preventing path traversal and leaving unrelated user files untouched.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Local, NaiveDate};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::ConfigError;

/// Category of a persisted history entry.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistoryKind {
    /// Outbound speech/text confirmed and dispatched to VRChat Chatbox.
    Speak,
    /// Inbound translated subtitle finalized in the Translate pipeline.
    Translate,
}

/// Single target-language translation attached to a Speak history entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryTranslation {
    /// Short language code (e.g., `"en"`, `"ja"`, `"ko"`).
    pub lang: String,
    /// Translated text sent alongside or instead of the original text.
    pub text: String,
}

/// One persisted Speak or Translate record stored as a single JSON line.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryEntry {
    /// Local RFC 3339 timestamp (e.g. `2026-12-30T15:20:08+08:00`).
    pub timestamp: String,
    /// Channel that produced this record.
    pub kind: HistoryKind,
    /// Speaker label (`S1`, `S2`, ...) for Translate entries; empty for Speak.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub speaker_id: String,
    /// Detected source language tag for Translate entries (optional).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_lang: String,
    /// Original utterance text (Speak source text or Translate foreign-language text).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub original_text: String,
    /// Primary translated text for Translate entries.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub translated_text: String,
    /// Target-language translations dispatched by Speak.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub translations: Vec<HistoryTranslation>,
    /// Whether Speak sent only translations (`send_translation_only`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub translation_only: bool,
    /// Whether Translate displayed raw Mandarin Chinese as a single original line.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub single_line_original: bool,
}

impl HistoryEntry {
    /// Extract local `HH:MM:SS` for compact UI display, falling back to an empty string on malformed input.
    pub fn display_time(&self) -> String {
        if let Ok(dt) = DateTime::parse_from_rfc3339(&self.timestamp) {
            return dt.format("%H:%M:%S").to_string();
        }
        // Fallback: slice HH:MM:SS after `T` if present.
        if let Some((_, rest)) = self.timestamp.split_once('T') {
            if rest.len() >= 8 {
                return rest[..8].to_string();
            }
        }
        String::new()
    }

    /// Format the primary display line shown prominently in the history list.
    pub fn primary_text(&self) -> String {
        match self.kind {
            HistoryKind::Speak => {
                if !self.original_text.trim().is_empty() {
                    self.original_text.trim().to_string()
                } else {
                    self.formatted_speak_translations()
                }
            }
            HistoryKind::Translate => {
                if self.single_line_original {
                    self.original_text.trim().to_string()
                } else if !self.translated_text.trim().is_empty() {
                    self.translated_text.trim().to_string()
                } else {
                    self.original_text.trim().to_string()
                }
            }
        }
    }

    /// Format the secondary display line (translations for Speak, or original text for Translate).
    pub fn secondary_text(&self) -> String {
        match self.kind {
            HistoryKind::Speak => {
                if self.original_text.trim().is_empty() {
                    String::new()
                } else {
                    self.formatted_speak_translations()
                }
            }
            HistoryKind::Translate => {
                if self.single_line_original || self.translated_text.trim().is_empty() {
                    String::new()
                } else {
                    self.original_text.trim().to_string()
                }
            }
        }
    }

    /// Format clean plain text for copying a single record to the clipboard.
    pub fn copy_text(&self) -> String {
        let primary = self.primary_text();
        let secondary = self.secondary_text();
        match (primary.is_empty(), secondary.is_empty()) {
            (true, true) => String::new(),
            (false, true) => primary,
            (true, false) => secondary,
            (false, false) => format!("{primary}\n{secondary}"),
        }
    }

    fn formatted_speak_translations(&self) -> String {
        let non_empty: Vec<&HistoryTranslation> = self
            .translations
            .iter()
            .filter(|t| !t.text.trim().is_empty())
            .collect();
        if non_empty.is_empty() {
            return String::new();
        }
        if non_empty.len() == 1 {
            return non_empty[0].text.trim().to_string();
        }
        non_empty
            .iter()
            .map(|t| {
                if t.lang.trim().is_empty() {
                    t.text.trim().to_string()
                } else {
                    format!("[{}] {}", t.lang.trim().to_uppercase(), t.text.trim())
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Resolve the default `history/` directory right beside `config.json`.
pub fn history_dir_beside_config(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("history")
}

/// Parse a filename of exact form `YYYY-MM-DD.jsonl` into a [`NaiveDate`].
fn parse_daily_filename(file_name: &str) -> Option<NaiveDate> {
    let stem = file_name.strip_suffix(".jsonl")?;
    parse_date_key(stem)
}

/// Strictly validate a `YYYY-MM-DD` date key to reject path traversal or malformed stems.
pub fn parse_date_key(date: &str) -> Option<NaiveDate> {
    if date.len() != 10 {
        return None;
    }
    let bytes = date.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()
}

fn format_date_key(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

#[derive(Debug)]
struct HistoryStoreInner {
    dir: PathBuf,
    enabled: bool,
    /// `0` means keep forever; `N > 0` keeps today and the preceding `N - 1` days.
    retention_days: u32,
    revision: Arc<AtomicU64>,
}

impl HistoryStoreInner {
    fn date_file_path(&self, date: NaiveDate) -> PathBuf {
        self.dir.join(format!("{}.jsonl", format_date_key(date)))
    }

    fn bump_revision(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }

    /// Enumerate strictly matching `YYYY-MM-DD.jsonl` regular files under `self.dir`.
    fn list_daily_files(&self) -> io::Result<Vec<(NaiveDate, PathBuf)>> {
        let entries = fs::read_dir(&self.dir)?;
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(date) = parse_daily_filename(name) {
                out.push((date, path));
            }
        }
        Ok(out)
    }

    fn append_entry(&mut self, date: NaiveDate, entry: &HistoryEntry) -> Result<(), ConfigError> {
        if !self.enabled {
            return Ok(());
        }
        fs::create_dir_all(&self.dir).map_err(|source| ConfigError::Write {
            path: self.dir.clone(),
            source,
        })?;
        let path = self.date_file_path(date);
        let mut line = serde_json::to_string(entry)?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|source| ConfigError::Write {
                path: path.clone(),
                source,
            })?;
        file.write_all(line.as_bytes())
            .map_err(|source| ConfigError::Write {
                path: path.clone(),
                source,
            })?;
        self.bump_revision();
        Ok(())
    }

    fn prune_expired_at(&mut self, today: NaiveDate) -> usize {
        if self.retention_days == 0 {
            return 0;
        }
        // Keep `retention_days` inclusive of today (e.g. retention=1 keeps only today).
        let cutoff = today - Duration::days(i64::from(self.retention_days.saturating_sub(1)));
        let files = match self.list_daily_files() {
            Ok(files) => files,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return 0,
            Err(err) => {
                warn!(path = %self.dir.display(), %err, "Failed to read history directory for pruning");
                return 0;
            }
        };
        let mut removed = 0usize;
        for (file_date, path) in files {
            if file_date < cutoff {
                match fs::remove_file(&path) {
                    Ok(()) => removed += 1,
                    Err(err) => {
                        warn!(path = %path.display(), %err, "Failed to remove expired history file");
                    }
                }
            }
        }
        if removed > 0 {
            self.bump_revision();
        }
        removed
    }

    fn list_dates(&self) -> Vec<String> {
        let Ok(files) = self.list_daily_files() else {
            return Vec::new();
        };
        let mut dates: Vec<NaiveDate> = files.into_iter().map(|(date, _)| date).collect();
        dates.sort_unstable_by(|a, b| b.cmp(a));
        dates.into_iter().map(format_date_key).collect()
    }

    fn read_date(&self, date: &str) -> Vec<HistoryEntry> {
        let Some(parsed) = parse_date_key(date) else {
            return Vec::new();
        };
        let path = self.date_file_path(parsed);
        let file = match fs::File::open(&path) {
            Ok(f) => f,
            Err(_) => return Vec::new(),
        };
        let reader = BufReader::new(file);
        let mut out = Vec::new();
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<HistoryEntry>(trimmed) {
                Ok(entry) => out.push(entry),
                Err(err) => {
                    warn!(path = %path.display(), %err, "Skipping malformed history JSONL line");
                }
            }
        }
        out
    }

    fn clear_date(&mut self, date: &str) -> Result<bool, ConfigError> {
        let Some(parsed) = parse_date_key(date) else {
            return Ok(false);
        };
        let path = self.date_file_path(parsed);
        match fs::remove_file(&path) {
            Ok(()) => {
                self.bump_revision();
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(source) => Err(ConfigError::Write { path, source }),
        }
    }

    fn clear_all(&mut self) -> Result<usize, ConfigError> {
        let files = match self.list_daily_files() {
            Ok(files) => files,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(source) => {
                return Err(ConfigError::Read {
                    path: self.dir.clone(),
                    source,
                });
            }
        };
        let mut removed = 0usize;
        for (_, path) in files {
            if let Err(source) = fs::remove_file(&path) {
                if removed > 0 {
                    self.bump_revision();
                }
                return Err(ConfigError::Write { path, source });
            }
            removed += 1;
        }
        if removed > 0 {
            self.bump_revision();
        }
        Ok(removed)
    }
}

/// Thread-safe shared handle to the daily-partitioned JSONL history store.
#[derive(Debug, Clone)]
pub struct SharedHistoryStore {
    inner: Arc<Mutex<HistoryStoreInner>>,
    /// Lock-free revision counter so UI polling never contends with disk I/O.
    revision: Arc<AtomicU64>,
}

impl SharedHistoryStore {
    /// Open (or prepare) a history store under `dir` and prune any daily files older than `retention_days`.
    pub fn open(dir: PathBuf, enabled: bool, retention_days: u32) -> Self {
        let revision = Arc::new(AtomicU64::new(0));
        let mut inner = HistoryStoreInner {
            dir,
            enabled,
            retention_days,
            revision: Arc::clone(&revision),
        };
        inner.prune_expired_at(Local::now().date_naive());
        Self {
            inner: Arc::new(Mutex::new(inner)),
            revision,
        }
    }

    /// Return the directory containing daily `YYYY-MM-DD.jsonl` files.
    pub fn dir(&self) -> PathBuf {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dir
            .clone()
    }

    /// Monotonically increasing revision bumped on every successful append, prune, or clear.
    ///
    /// Lock-free (`AtomicU64`) so per-frame UI polling never blocks on background file I/O.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Update recording toggle and retention policy live, pruning immediately if retention shrank.
    pub fn set_policy(&self, enabled: bool, retention_days: u32) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.enabled = enabled;
        guard.retention_days = retention_days;
        guard.prune_expired_at(Local::now().date_naive());
    }

    /// Record a finalized Speak utterance dispatched to VRChat Chatbox.
    pub fn record_speak(
        &self,
        orig: &str,
        translations: &[(String, String)],
        translation_only: bool,
    ) {
        let orig_trimmed = orig.trim();
        let cleaned_translations: Vec<HistoryTranslation> = translations
            .iter()
            .filter_map(|(lang, text)| {
                let t = text.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(HistoryTranslation {
                        lang: lang.trim().to_string(),
                        text: t.to_string(),
                    })
                }
            })
            .collect();
        if orig_trimmed.is_empty() && cleaned_translations.is_empty() {
            return;
        }
        let now = Local::now();
        let entry = HistoryEntry {
            timestamp: now.to_rfc3339(),
            kind: HistoryKind::Speak,
            speaker_id: String::new(),
            source_lang: String::new(),
            original_text: orig_trimmed.to_string(),
            translated_text: String::new(),
            translations: cleaned_translations,
            translation_only,
            single_line_original: false,
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(err) = guard.append_entry(now.date_naive(), &entry) {
            warn!(%err, "Failed to append Speak history entry");
        }
    }

    /// Record a finalized Translate subtitle entry.
    pub fn record_translate(
        &self,
        speaker_id: &str,
        source_lang: &str,
        original_text: &str,
        translated_text: &str,
        single_line_original: bool,
    ) {
        let orig = original_text.trim();
        let trans = translated_text.trim();
        if orig.is_empty() && trans.is_empty() {
            return;
        }
        let now = Local::now();
        let entry = HistoryEntry {
            timestamp: now.to_rfc3339(),
            kind: HistoryKind::Translate,
            speaker_id: speaker_id.trim().to_string(),
            source_lang: source_lang.trim().to_string(),
            original_text: orig.to_string(),
            translated_text: trans.to_string(),
            translations: Vec::new(),
            translation_only: false,
            single_line_original,
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(err) = guard.append_entry(now.date_naive(), &entry) {
            warn!(%err, "Failed to append Translate history entry");
        }
    }

    /// List all available `YYYY-MM-DD` dates in descending order (newest first).
    pub fn list_dates(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .list_dates()
    }

    /// Read all valid entries for the given `YYYY-MM-DD` date in chronological order.
    pub fn read_date(&self, date: &str) -> Vec<HistoryEntry> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .read_date(date)
    }

    /// Delete the history file for a single `YYYY-MM-DD` date. Returns `true` if a file existed.
    pub fn clear_date(&self, date: &str) -> Result<bool, ConfigError> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_date(date)
    }

    /// Delete all `YYYY-MM-DD.jsonl` history files. Returns the number of removed files.
    pub fn clear_all(&self) -> Result<usize, ConfigError> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TestDir;

    fn sample_entry(kind: HistoryKind, ts: &str) -> HistoryEntry {
        HistoryEntry {
            timestamp: ts.to_string(),
            kind,
            speaker_id: if kind == HistoryKind::Translate {
                "S1".into()
            } else {
                String::new()
            },
            source_lang: if kind == HistoryKind::Translate {
                "ja".into()
            } else {
                String::new()
            },
            original_text: "こんにちは".into(),
            translated_text: if kind == HistoryKind::Translate {
                "你好".into()
            } else {
                String::new()
            },
            translations: if kind == HistoryKind::Speak {
                vec![HistoryTranslation {
                    lang: "en".into(),
                    text: "Hello".into(),
                }]
            } else {
                Vec::new()
            },
            translation_only: false,
            single_line_original: false,
        }
    }

    #[test]
    fn record_and_read_roundtrip_skips_empty_and_respects_enabled_flag() {
        let dir = TestDir::new();
        let store = SharedHistoryStore::open(dir.join("history"), true, 30);

        // Blank entries are ignored.
        store.record_speak("   ", &[], false);
        store.record_translate("S1", "ja", "  ", "", false);
        assert_eq!(store.revision(), 0);
        assert!(store.list_dates().is_empty());

        store.record_speak(
            "今晚一起去喝酒世界吧",
            &[("en".into(), "Let's go to a drinking world tonight".into())],
            false,
        );
        store.record_translate("S2", "ja", "いいですね！", "好主意！", false);
        assert_eq!(store.revision(), 2);

        let dates = store.list_dates();
        assert_eq!(dates.len(), 1);
        let entries = store.read_date(&dates[0]);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, HistoryKind::Speak);
        assert_eq!(entries[0].original_text, "今晚一起去喝酒世界吧");
        assert_eq!(entries[0].translations.len(), 1);
        assert_eq!(entries[1].kind, HistoryKind::Translate);
        assert_eq!(entries[1].speaker_id, "S2");
        assert_eq!(entries[1].translated_text, "好主意！");

        // Disabling stops new writes without deleting existing entries.
        store.set_policy(false, 30);
        store.record_speak("不会被记录", &[], false);
        assert_eq!(store.read_date(&dates[0]).len(), 2);
    }

    #[test]
    fn corrupt_lines_are_skipped_and_path_traversal_is_rejected() {
        let dir = TestDir::new();
        let hist_dir = dir.join("history");
        fs::create_dir_all(&hist_dir).unwrap();
        let valid_line = serde_json::to_string(&sample_entry(
            HistoryKind::Translate,
            "2026-12-30T14:05:09+08:00",
        ))
        .unwrap();
        let file_path = hist_dir.join("2026-12-30.jsonl");
        fs::write(&file_path, format!("{valid_line}\n{{broken json\n\n")).unwrap();
        // Unrelated file should never appear in list_dates or be deleted by clear_all.
        let note_path = hist_dir.join("notes.txt");
        fs::write(&note_path, "keep me").unwrap();

        let store = SharedHistoryStore::open(hist_dir, true, 0);
        assert_eq!(store.list_dates(), vec!["2026-12-30".to_string()]);
        let items = store.read_date("2026-12-30");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].display_time(), "14:05:09");

        // Path traversal keys are rejected cleanly.
        assert!(store.read_date("../config").is_empty());
        assert!(!store.clear_date("../notes.txt").unwrap());
        assert!(note_path.exists());

        assert_eq!(store.clear_all().unwrap(), 1);
        assert!(store.list_dates().is_empty());
        assert!(note_path.exists());
    }

    #[test]
    fn prune_expired_keeps_inclusive_window_and_zero_keeps_forever() {
        let dir = TestDir::new();
        let mut inner = HistoryStoreInner {
            dir: dir.join("history"),
            enabled: true,
            retention_days: 7,
            revision: Arc::new(AtomicU64::new(0)),
        };
        let today = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        let entry = sample_entry(HistoryKind::Speak, "2026-12-30T12:00:00+08:00");
        // Within 7 days inclusive: Dec 24 .. Dec 30
        inner
            .append_entry(NaiveDate::from_ymd_opt(2026, 12, 30).unwrap(), &entry)
            .unwrap();
        inner
            .append_entry(NaiveDate::from_ymd_opt(2026, 12, 24).unwrap(), &entry)
            .unwrap();
        // Expired: Dec 23
        inner
            .append_entry(NaiveDate::from_ymd_opt(2026, 12, 23).unwrap(), &entry)
            .unwrap();

        let removed = inner.prune_expired_at(today);
        assert_eq!(removed, 1);
        assert_eq!(
            inner.list_dates(),
            vec!["2026-12-30".to_string(), "2026-12-24".to_string()]
        );

        // retention_days = 0 disables pruning completely.
        inner.retention_days = 0;
        let far_future = NaiveDate::from_ymd_opt(2028, 1, 1).unwrap();
        assert_eq!(inner.prune_expired_at(far_future), 0);
        assert_eq!(inner.list_dates().len(), 2);
    }

    #[test]
    fn formatting_and_copy_text_cover_speak_and_translate_variants() {
        let speak_multi = HistoryEntry {
            timestamp: "2026-12-30T15:01:02+08:00".into(),
            kind: HistoryKind::Speak,
            speaker_id: String::new(),
            source_lang: String::new(),
            original_text: "大家好".into(),
            translated_text: String::new(),
            translations: vec![
                HistoryTranslation {
                    lang: "en".into(),
                    text: "Hello everyone".into(),
                },
                HistoryTranslation {
                    lang: "ja".into(),
                    text: "みなさんこんにちは".into(),
                },
            ],
            translation_only: false,
            single_line_original: false,
        };
        assert_eq!(speak_multi.primary_text(), "大家好");
        assert_eq!(
            speak_multi.secondary_text(),
            "[EN] Hello everyone\n[JA] みなさんこんにちは"
        );
        assert_eq!(
            speak_multi.copy_text(),
            "大家好\n[EN] Hello everyone\n[JA] みなさんこんにちは"
        );

        let speak_trans_only = HistoryEntry {
            original_text: String::new(),
            translations: vec![HistoryTranslation {
                lang: "en".into(),
                text: "Hello".into(),
            }],
            translation_only: true,
            ..speak_multi.clone()
        };
        assert_eq!(speak_trans_only.primary_text(), "Hello");
        assert_eq!(speak_trans_only.secondary_text(), "");
        assert_eq!(speak_trans_only.copy_text(), "Hello");

        let tr_mandarin = HistoryEntry {
            timestamp: "2026-12-30T15:02:03+08:00".into(),
            kind: HistoryKind::Translate,
            speaker_id: "S1".into(),
            source_lang: "zh".into(),
            original_text: "你今天来得挺早啊".into(),
            translated_text: "你今天来得很早".into(),
            translations: Vec::new(),
            translation_only: false,
            single_line_original: true,
        };
        assert_eq!(tr_mandarin.primary_text(), "你今天来得挺早啊");
        assert_eq!(tr_mandarin.secondary_text(), "");
        assert_eq!(tr_mandarin.copy_text(), "你今天来得挺早啊");
    }

    #[cfg(windows)]
    #[test]
    fn clear_all_bumps_revision_when_partial_delete_fails_midway() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = TestDir::new();
        let hist_dir = dir.join("history");
        fs::create_dir_all(&hist_dir).unwrap();
        let line = format!(
            "{}\n",
            serde_json::to_string(&sample_entry(
                HistoryKind::Speak,
                "2026-12-30T12:00:00+08:00"
            ))
            .unwrap()
        );
        for name in ["2026-12-28.jsonl", "2026-12-29.jsonl", "2026-12-30.jsonl"] {
            fs::write(hist_dir.join(name), &line).unwrap();
        }

        let store = SharedHistoryStore::open(hist_dir.clone(), true, 0);
        let rev_before = store.revision();

        // Hold an exclusive handle (share_mode = 0) on the last file so remove_file fails midway.
        let locked = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(hist_dir.join("2026-12-30.jsonl"))
            .unwrap();

        let err = store.clear_all().unwrap_err();
        assert!(matches!(err, ConfigError::Write { .. }));
        let remaining = store.list_dates().len();
        assert!(remaining >= 1);
        assert_eq!(store.revision() > rev_before, remaining < 3);

        drop(locked);
    }
}
