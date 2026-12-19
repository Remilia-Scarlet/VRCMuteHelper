use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, FixedOffset, Local, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::ConfigError;

const OFF_PEAK_SUFFIX: &str = " (闲时)";

/// Returns `true` during DashScope China (Beijing) off-peak hours: 22:00 - 08:00 UTC+8.
pub fn is_beijing_off_peak(now_utc: DateTime<Utc>) -> bool {
    let bj = FixedOffset::east_opt(8 * 3600).expect("valid UTC+8 offset");
    let hour = now_utc.with_timezone(&bj).hour();
    hour >= 22 || hour < 8
}

fn is_off_peak_model_key(model: &str) -> bool {
    model.trim().ends_with(OFF_PEAK_SUFFIX)
}

fn billing_model_key(model: &str, now_utc: DateTime<Utc>) -> String {
    let key = normalize_model_key(model);
    let lower = key.to_lowercase();
    if lower.contains("deepseek") && !is_off_peak_model_key(key) && is_beijing_off_peak(now_utc) {
        format!("{key}{OFF_PEAK_SUFFIX}")
    } else {
        key.to_string()
    }
}

/// Official DashScope China (Beijing) token rates `(input_cny_per_million, output_cny_per_million)`.
///
/// - `qwen-audio-3.1-asr-flash-streaming / message`: ¥6.0 / ¥4.5 per 1M tokens
/// - `qwen3.8 / 3.5-livetranslate-flash-realtime` (text-only output): ¥40.0 audio in / ¥100.0 text out
/// - `qwen-mt-flash`: ¥0.70 / ¥1.95 per 1M tokens
/// - `qwen-mt-lite`: ¥0.60 / ¥1.60 per 1M tokens
/// - `qwen-mt-plus`: ¥1.80 / ¥5.40 per 1M tokens
/// - `qwen3.8-flash` / `qwen-flash`: ¥0.80 / ¥2.70 per 1M tokens
/// - `deepseek-v4.1-flash` / `deepseek-flash` / `deepseek-v3*`: ¥2.00 / ¥8.00 per 1M tokens (peak), ¥1.00 / ¥4.00 (off-peak)
pub fn model_token_prices_per_million_cny(model: &str) -> (f64, f64) {
    let lower = model.trim().to_lowercase();
    if lower.starts_with("qwen-audio-3.1") {
        (6.0, 4.5)
    } else if lower.contains("livetranslate") {
        (40.0, 100.0)
    } else if lower.starts_with("qwen-mt-lite") {
        (0.60, 1.60)
    } else if lower.starts_with("qwen-mt-flash") {
        (0.70, 1.95)
    } else if lower.starts_with("qwen-mt-plus") {
        (1.80, 5.40)
    } else if lower.starts_with("qwen3.8-flash")
        || lower.starts_with("qwen3.5-flash")
        || lower.starts_with("qwen-flash")
    {
        (0.80, 2.70)
    } else if lower.contains("deepseek") {
        if is_off_peak_model_key(&lower) {
            (1.0, 4.0)
        } else {
            (2.0, 8.0)
        }
    } else {
        (6.0, 4.5)
    }
}

/// Compute exact CNY cost from server-reported input and output token counts at a specific UTC timestamp.
pub fn token_cost_cny_at(
    input_tokens: u64,
    output_tokens: u64,
    model: &str,
    now_utc: DateTime<Utc>,
) -> f64 {
    let key = billing_model_key(model, now_utc);
    token_cost_cny(input_tokens, output_tokens, &key)
}

/// Compute exact CNY cost from server-reported input and output token counts.
pub fn token_cost_cny(input_tokens: u64, output_tokens: u64, model: &str) -> f64 {
    let (in_per_m, out_per_m) = model_token_prices_per_million_cny(model);
    (input_tokens as f64) * (in_per_m / 1_000_000.0)
        + (output_tokens as f64) * (out_per_m / 1_000_000.0)
}

/// Compute exact CNY cost when multimodal breakdown (audio vs text tokens) is reported.
pub fn detailed_token_cost_cny(
    audio_input_tokens: u64,
    text_input_tokens: u64,
    text_output_tokens: u64,
    audio_output_tokens: u64,
    model: &str,
) -> f64 {
    let lower = model.trim().to_lowercase();
    if lower.contains("livetranslate") {
        // DashScope China (Beijing) official LiveTranslate billing rates:
        // Audio input: ¥0.04 / 1K (¥40/M), Text output: ¥0.10 / 1K (¥100/M), Audio output: ¥160/M.
        // Internal system/prompt `text_input_tokens` are not billed separately.
        (audio_input_tokens as f64) * (40.0 / 1_000_000.0)
            + (text_output_tokens as f64) * (100.0 / 1_000_000.0)
            + (audio_output_tokens as f64) * (160.0 / 1_000_000.0)
    } else {
        token_cost_cny(
            audio_input_tokens.saturating_add(text_input_tokens),
            text_output_tokens.saturating_add(audio_output_tokens),
            model,
        )
    }
}

/// Accumulated token & CNY cost statistics for a single model.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ModelUsageEntry {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_cny: f64,
}

impl ModelUsageEntry {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    pub fn is_zero(&self) -> bool {
        self.input_tokens == 0 && self.output_tokens == 0 && self.cost_cny <= 0.0
    }

    pub fn accumulate(&mut self, input_tokens: u64, output_tokens: u64, cost: f64) {
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(output_tokens);
        self.cost_cny += cost;
    }
}

fn normalize_model_key(model: &str) -> &str {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        "unknown"
    } else {
        trimmed
    }
}

/// Persistent local token usage & exact CNY cost statistics (today / month / total).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UsageStats {
    pub day_key: String,
    pub month_key: String,
    pub today_input_tokens: u64,
    pub today_output_tokens: u64,
    pub today_cost_cny: f64,
    pub month_input_tokens: u64,
    pub month_output_tokens: u64,
    pub month_cost_cny: f64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cost_cny: f64,
    pub today_by_model: BTreeMap<String, ModelUsageEntry>,
    pub month_by_model: BTreeMap<String, ModelUsageEntry>,
    pub total_by_model: BTreeMap<String, ModelUsageEntry>,
}

impl Default for UsageStats {
    fn default() -> Self {
        let (day_key, month_key) = current_date_keys();
        Self {
            day_key,
            month_key,
            today_input_tokens: 0,
            today_output_tokens: 0,
            today_cost_cny: 0.0,
            month_input_tokens: 0,
            month_output_tokens: 0,
            month_cost_cny: 0.0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cost_cny: 0.0,
            today_by_model: BTreeMap::new(),
            month_by_model: BTreeMap::new(),
            total_by_model: BTreeMap::new(),
        }
    }
}

fn current_date_keys() -> (String, String) {
    let now = Local::now();
    (
        now.format("%Y-%m-%d").to_string(),
        now.format("%Y-%m").to_string(),
    )
}

impl UsageStats {
    /// Store `usage.json` right beside `config.json` (e.g. `%AppData%\VRCMuteHelper\usage.json`).
    pub fn path_beside_config(config_path: &Path) -> PathBuf {
        config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("usage.json")
    }

    pub fn load_or_default(path: &Path) -> Self {
        let mut stats = fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .unwrap_or_default();
        stats.rollover_for_current_date();
        stats
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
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

    /// Reset daily / monthly counters automatically when crossing midnight or month boundary.
    pub fn rollover_for_current_date(&mut self) {
        let (today, month) = current_date_keys();
        self.rollover_with_keys(&today, &month);
    }

    fn rollover_with_keys(&mut self, today: &str, month: &str) {
        if self.month_key != month {
            self.month_key = month.to_string();
            self.month_input_tokens = 0;
            self.month_output_tokens = 0;
            self.month_cost_cny = 0.0;
            self.month_by_model.clear();
            self.day_key = today.to_string();
            self.today_input_tokens = 0;
            self.today_output_tokens = 0;
            self.today_cost_cny = 0.0;
            self.today_by_model.clear();
        } else if self.day_key != today {
            self.day_key = today.to_string();
            self.today_input_tokens = 0;
            self.today_output_tokens = 0;
            self.today_cost_cny = 0.0;
            self.today_by_model.clear();
        }
    }

    pub fn today_total_tokens(&self) -> u64 {
        self.today_input_tokens
            .saturating_add(self.today_output_tokens)
    }

    pub fn month_total_tokens(&self) -> u64 {
        self.month_input_tokens
            .saturating_add(self.month_output_tokens)
    }

    /// Record incremental server-reported token usage for `model` and accumulate CNY cost.
    pub fn record_tokens(&mut self, input_tokens: u64, output_tokens: u64, model: &str) {
        self.record_tokens_at(input_tokens, output_tokens, model, Utc::now());
    }

    /// Record incremental token usage using an explicit UTC timestamp for peak/off-peak pricing.
    pub fn record_tokens_at(
        &mut self,
        input_tokens: u64,
        output_tokens: u64,
        model: &str,
        now_utc: DateTime<Utc>,
    ) {
        if input_tokens == 0 && output_tokens == 0 {
            return;
        }
        self.rollover_for_current_date();
        let key = billing_model_key(model, now_utc);
        let cost = token_cost_cny(input_tokens, output_tokens, &key);
        self.accumulate(input_tokens, output_tokens, cost, &key);
    }

    /// Record detailed multimodal token breakdown (e.g. LiveTranslate audio/text tokens).
    pub fn record_detailed_tokens(
        &mut self,
        audio_input_tokens: u64,
        text_input_tokens: u64,
        text_output_tokens: u64,
        audio_output_tokens: u64,
        model: &str,
    ) -> f64 {
        self.record_detailed_tokens_at(
            audio_input_tokens,
            text_input_tokens,
            text_output_tokens,
            audio_output_tokens,
            model,
            Utc::now(),
        )
    }

    /// Record detailed multimodal token breakdown using an explicit UTC timestamp.
    pub fn record_detailed_tokens_at(
        &mut self,
        audio_input_tokens: u64,
        text_input_tokens: u64,
        text_output_tokens: u64,
        audio_output_tokens: u64,
        model: &str,
        now_utc: DateTime<Utc>,
    ) -> f64 {
        let lower = model.trim().to_lowercase();
        let billed_input_tokens = if lower.contains("livetranslate") {
            audio_input_tokens
        } else {
            audio_input_tokens.saturating_add(text_input_tokens)
        };
        let output_tokens = text_output_tokens.saturating_add(audio_output_tokens);
        if billed_input_tokens == 0 && output_tokens == 0 {
            return 0.0;
        }
        self.rollover_for_current_date();
        let key = billing_model_key(model, now_utc);
        let cost = detailed_token_cost_cny(
            audio_input_tokens,
            text_input_tokens,
            text_output_tokens,
            audio_output_tokens,
            &key,
        );
        self.accumulate(billed_input_tokens, output_tokens, cost, &key);
        cost
    }

    fn accumulate(&mut self, input_tokens: u64, output_tokens: u64, cost: f64, model: &str) {
        self.today_input_tokens = self.today_input_tokens.saturating_add(input_tokens);
        self.today_output_tokens = self.today_output_tokens.saturating_add(output_tokens);
        self.today_cost_cny += cost;
        self.month_input_tokens = self.month_input_tokens.saturating_add(input_tokens);
        self.month_output_tokens = self.month_output_tokens.saturating_add(output_tokens);
        self.month_cost_cny += cost;
        self.total_input_tokens = self.total_input_tokens.saturating_add(input_tokens);
        self.total_output_tokens = self.total_output_tokens.saturating_add(output_tokens);
        self.total_cost_cny += cost;

        let key = normalize_model_key(model);
        self.today_by_model
            .entry(key.to_string())
            .or_default()
            .accumulate(input_tokens, output_tokens, cost);
        self.month_by_model
            .entry(key.to_string())
            .or_default()
            .accumulate(input_tokens, output_tokens, cost);
        self.total_by_model
            .entry(key.to_string())
            .or_default()
            .accumulate(input_tokens, output_tokens, cost);
    }

    /// Clear all accumulated local counters.
    pub fn reset_all(&mut self) {
        let (today, month) = current_date_keys();
        self.day_key = today;
        self.month_key = month;
        self.today_input_tokens = 0;
        self.today_output_tokens = 0;
        self.today_cost_cny = 0.0;
        self.month_input_tokens = 0;
        self.month_output_tokens = 0;
        self.month_cost_cny = 0.0;
        self.total_input_tokens = 0;
        self.total_output_tokens = 0;
        self.total_cost_cny = 0.0;
        self.today_by_model.clear();
        self.month_by_model.clear();
        self.total_by_model.clear();
    }
}

/// Snapshot of session + persistent token usage & exact CNY cost for the desktop console bar.
#[derive(Debug, Clone)]
pub struct UsageSnapshot {
    pub session_tokens: u64,
    pub session_cost_cny: f64,
    pub session_by_model: BTreeMap<String, ModelUsageEntry>,
    pub stats: UsageStats,
}

impl UsageSnapshot {
    /// Return non-zero per-model usage rows for the given map, sorted by cost descending then
    /// total tokens descending then model name ascending.
    pub fn sorted_nonzero_models(
        map: &BTreeMap<String, ModelUsageEntry>,
    ) -> Vec<(String, ModelUsageEntry)> {
        let mut items: Vec<(String, ModelUsageEntry)> = map
            .iter()
            .filter(|(_, entry)| !entry.is_zero())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        items.sort_by(|(ka, a), (kb, b)| {
            b.cost_cny
                .total_cmp(&a.cost_cny)
                .then_with(|| b.total_tokens().cmp(&a.total_tokens()))
                .then_with(|| ka.cmp(kb))
        });
        items
    }
}

struct SharedUsageInner {
    path: PathBuf,
    stats: UsageStats,
    session_tokens: u64,
    session_cost_cny: f64,
    session_by_model: BTreeMap<String, ModelUsageEntry>,
}

/// Thread-safe shared usage ledger allowing Speak and Translate channels to atomically record
/// server-reported token usage into the same `usage.json` without overwriting each other.
#[derive(Clone)]
pub struct SharedUsageStore {
    inner: Arc<Mutex<SharedUsageInner>>,
}

impl SharedUsageStore {
    pub fn open(path: PathBuf) -> Self {
        let stats = UsageStats::load_or_default(&path);
        Self {
            inner: Arc::new(Mutex::new(SharedUsageInner {
                path,
                stats,
                session_tokens: 0,
                session_cost_cny: 0.0,
                session_by_model: BTreeMap::new(),
            })),
        }
    }

    pub fn snapshot(&self) -> UsageSnapshot {
        let guard = self.inner.lock().expect("usage store lock");
        UsageSnapshot {
            session_tokens: guard.session_tokens,
            session_cost_cny: guard.session_cost_cny,
            session_by_model: guard.session_by_model.clone(),
            stats: guard.stats.clone(),
        }
    }

    pub fn record_tokens(
        &self,
        input_tokens: u64,
        output_tokens: u64,
        model: &str,
    ) -> Result<UsageSnapshot, ConfigError> {
        let mut guard = self.inner.lock().expect("usage store lock");
        let delta_tokens = input_tokens.saturating_add(output_tokens);
        if delta_tokens > 0 {
            let now_utc = Utc::now();
            let key = billing_model_key(model, now_utc);
            let cost = token_cost_cny(input_tokens, output_tokens, &key);
            guard.session_tokens = guard.session_tokens.saturating_add(delta_tokens);
            guard.session_cost_cny += cost;
            guard
                .session_by_model
                .entry(key.clone())
                .or_default()
                .accumulate(input_tokens, output_tokens, cost);
            guard
                .stats
                .record_tokens_at(input_tokens, output_tokens, &key, now_utc);
            let path = guard.path.clone();
            guard.stats.save(&path)?;
        }
        Ok(UsageSnapshot {
            session_tokens: guard.session_tokens,
            session_cost_cny: guard.session_cost_cny,
            session_by_model: guard.session_by_model.clone(),
            stats: guard.stats.clone(),
        })
    }

    pub fn record_detailed_tokens(
        &self,
        audio_input_tokens: u64,
        text_input_tokens: u64,
        text_output_tokens: u64,
        audio_output_tokens: u64,
        model: &str,
    ) -> Result<UsageSnapshot, ConfigError> {
        let mut guard = self.inner.lock().expect("usage store lock");
        let lower = model.trim().to_lowercase();
        let billed_input_tokens = if lower.contains("livetranslate") {
            audio_input_tokens
        } else {
            audio_input_tokens.saturating_add(text_input_tokens)
        };
        let output_tokens = text_output_tokens.saturating_add(audio_output_tokens);
        let delta_tokens = billed_input_tokens.saturating_add(output_tokens);
        if delta_tokens > 0 {
            let now_utc = Utc::now();
            let key = billing_model_key(model, now_utc);
            let cost = guard.stats.record_detailed_tokens_at(
                audio_input_tokens,
                text_input_tokens,
                text_output_tokens,
                audio_output_tokens,
                &key,
                now_utc,
            );
            guard.session_tokens = guard.session_tokens.saturating_add(delta_tokens);
            guard.session_cost_cny += cost;
            guard
                .session_by_model
                .entry(key)
                .or_default()
                .accumulate(billed_input_tokens, output_tokens, cost);
            let path = guard.path.clone();
            guard.stats.save(&path)?;
        }
        Ok(UsageSnapshot {
            session_tokens: guard.session_tokens,
            session_cost_cny: guard.session_cost_cny,
            session_by_model: guard.session_by_model.clone(),
            stats: guard.stats.clone(),
        })
    }

    pub fn reset_all(&self) -> Result<UsageSnapshot, ConfigError> {
        let mut guard = self.inner.lock().expect("usage store lock");
        guard.session_tokens = 0;
        guard.session_cost_cny = 0.0;
        guard.session_by_model.clear();
        guard.stats.reset_all();
        let path = guard.path.clone();
        guard.stats.save(&path)?;
        Ok(UsageSnapshot {
            session_tokens: 0,
            session_cost_cny: 0.0,
            session_by_model: BTreeMap::new(),
            stats: guard.stats.clone(),
        })
    }
}

/// Format a numeric CNY/1M rate compactly without redundant trailing zeros (e.g. `6`, `4.5`, `1.95`).
fn format_rate_num(v: f64) -> String {
    let s = format!("{v:.2}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    s.to_string()
}

/// Format a model's input/output unit price per 1M tokens in CNY (e.g. `¥0.7 / ¥1.95`).
pub fn format_model_price_rate(model: &str) -> String {
    let lower = model.trim().to_lowercase();
    if lower.contains("livetranslate") {
        // Audio input ¥40/M, text output ¥100/M (text-only output mode).
        "¥40 / ¥100".to_string()
    } else {
        let (in_per_m, out_per_m) = model_token_prices_per_million_cny(model);
        format!(
            "¥{} / ¥{}",
            format_rate_num(in_per_m),
            format_rate_num(out_per_m)
        )
    }
}

/// Optional hover tooltip explaining time-of-use pricing (e.g. DeepSeek off-peak half-price).
pub fn model_price_tooltip(model: &str) -> &'static str {
    let lower = model.trim().to_lowercase();
    if lower.contains("deepseek") {
        "忙时：输入 ¥2 / 输出 ¥8（每百万 tok）\n闲时：输入 ¥1 / 输出 ¥4（每百万 tok）\n什么是闲时：每日 22:00 - 次日 08:00（北京时间），单价按忙时半价计费。系统已按北京时间自动区分忙时与闲时分别统计。"
    } else {
        ""
    }
}

/// Format token counts compactly for UI badges (e.g. `420 tok`, `12.5K tok`, `1.24M tok`).
pub fn format_tokens_compact(tokens: u64) -> String {
    if tokens < 1_000 {
        format!("{tokens} tok")
    } else if tokens < 1_000_000 {
        format!("{:.1}K tok", tokens as f64 / 1_000.0)
    } else {
        format!("{:.2}M tok", tokens as f64 / 1_000_000.0)
    }
}

/// Format CNY cost cleanly (4 decimals for tiny sub-0.1 RMB amounts so single utterances show up).
pub fn format_cny(cost: f64) -> String {
    let c = cost.max(0.0);
    if c == 0.0 {
        "¥0.000".to_string()
    } else if c < 0.1 {
        format!("¥{c:.4}")
    } else if c < 1.0 {
        format!("¥{c:.3}")
    } else {
        format!("¥{c:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pricing_and_rollover_behave_accurately() {
        let mut u = UsageStats {
            day_key: "2026-12-01".into(),
            month_key: "2026-12".into(),
            today_input_tokens: 1_000,
            today_output_tokens: 200,
            today_cost_cny: 0.0069,
            month_input_tokens: 5_000,
            month_output_tokens: 1_000,
            month_cost_cny: 0.0345,
            total_input_tokens: 10_000,
            total_output_tokens: 2_000,
            total_cost_cny: 0.069,
            today_by_model: BTreeMap::new(),
            month_by_model: BTreeMap::new(),
            total_by_model: BTreeMap::new(),
        };

        // Same month, next day -> resets today only
        u.rollover_with_keys("2026-12-02", "2026-12");
        assert_eq!(u.today_total_tokens(), 0);
        assert_eq!(u.month_total_tokens(), 6_000);
        assert_eq!(u.total_input_tokens, 10_000);

        // Next month -> resets both today and month, keeps total
        u.rollover_with_keys("2027-01-01", "2027-01");
        assert_eq!(u.today_total_tokens(), 0);
        assert_eq!(u.month_total_tokens(), 0);
        assert_eq!(u.total_input_tokens, 10_000);

        let cost = token_cost_cny(1_000_000, 1_000_000, "qwen-audio-3.1-asr-flash-streaming");
        assert!((cost - 10.5).abs() < 1e-9);
        let lt_cost = detailed_token_cost_cny(
            420,
            0,
            200,
            0,
            "qwen3.8-livetranslate-flash-realtime",
        );
        // 420 * 40e-6 + 200 * 100e-6 = 0.0168 + 0.02 = 0.0368
        assert!((lt_cost - 0.0368).abs() < 1e-9);
        let mt_cost = token_cost_cny(1_000_000, 1_000_000, "qwen-mt-flash");
        assert!((mt_cost - 2.65).abs() < 1e-9);
        let ds_cost = token_cost_cny(1_000_000, 1_000_000, "deepseek-v4.1-flash");
        assert!((ds_cost - 10.0).abs() < 1e-9);
        assert_eq!(format_tokens_compact(420), "420 tok");
        assert_eq!(format_tokens_compact(12_540), "12.5K tok");
        assert_eq!(format_tokens_compact(1_240_000), "1.24M tok");
        assert_eq!(format_cny(0.0), "¥0.000");
        assert_eq!(format_cny(0.0006), "¥0.0006");
        assert_eq!(format_cny(0.134), "¥0.134");
        assert_eq!(format_cny(2.456), "¥2.46");
    }

    #[test]
    fn usage_stats_round_trip_disk() {
        let dir = std::env::temp_dir().join("vrcmutehelper_test_usage");
        let path = dir.join("usage.json");
        let _ = fs::remove_file(&path);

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

        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn per_model_usage_tracking_and_sorting() {
        let mut stats = UsageStats::default();
        stats.record_tokens(1_000, 200, "qwen-mt-flash");
        stats.record_detailed_tokens(500, 100, 300, 0, "qwen3.8-livetranslate-flash-realtime");
        stats.total_by_model.insert(
            "zero-model".to_string(),
            ModelUsageEntry::default(),
        );

        let rows = UsageSnapshot::sorted_nonzero_models(&stats.total_by_model);
        assert_eq!(rows.len(), 2);
        // LiveTranslate costs much more than qwen-mt-flash, so it should appear first
        assert_eq!(rows[0].0, "qwen3.8-livetranslate-flash-realtime");
        assert_eq!(rows[0].1.input_tokens, 500);
        assert_eq!(rows[0].1.output_tokens, 300);
        assert_eq!(rows[1].0, "qwen-mt-flash");

        stats.reset_all();
        assert!(stats.today_by_model.is_empty());
        assert!(stats.month_by_model.is_empty());
        assert!(stats.total_by_model.is_empty());
    }

    #[test]
    fn deepseek_peak_and_off_peak_split_by_beijing_time() {
        use chrono::TimeZone;

        // 14:00 Beijing time (06:00 UTC) -> peak
        let peak_utc = Utc.with_ymd_and_hms(2026, 12, 19, 6, 0, 0).unwrap();
        // 23:00 Beijing time (15:00 UTC) -> off-peak
        let off_peak_night = Utc.with_ymd_and_hms(2026, 12, 19, 15, 0, 0).unwrap();
        // 07:59 Beijing time (23:59 UTC previous day) -> off-peak
        let off_peak_morning = Utc.with_ymd_and_hms(2026, 12, 18, 23, 59, 0).unwrap();

        assert!(!is_beijing_off_peak(peak_utc));
        assert!(is_beijing_off_peak(off_peak_night));
        assert!(is_beijing_off_peak(off_peak_morning));

        let mut stats = UsageStats::default();
        stats.record_tokens_at(1_000_000, 1_000_000, "deepseek-v4.1-flash", peak_utc);
        stats.record_tokens_at(1_000_000, 1_000_000, "deepseek-v4.1-flash", off_peak_night);

        let peak = stats
            .total_by_model
            .get("deepseek-v4.1-flash")
            .expect("peak entry");
        let off_peak = stats
            .total_by_model
            .get("deepseek-v4.1-flash (闲时)")
            .expect("off-peak entry");

        assert!((peak.cost_cny - 10.0).abs() < 1e-9);
        assert!((off_peak.cost_cny - 5.0).abs() < 1e-9);
        assert_eq!(format_model_price_rate("deepseek-v4.1-flash"), "¥2 / ¥8");
        assert_eq!(
            format_model_price_rate("deepseek-v4.1-flash (闲时)"),
            "¥1 / ¥4"
        );
    }
}
