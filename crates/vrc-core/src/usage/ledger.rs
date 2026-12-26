//! Usage data structures (`ModelUsageEntry`, `UsageStats`, `UsageSnapshot`) and date rollover logic.

use std::collections::BTreeMap;

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};

use super::pricing::Charge;

/// Accumulated token & CNY cost statistics for a single model.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ModelUsageEntry {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_cny: f64,
}

impl ModelUsageEntry {
    /// Combined input and output token count (saturating on overflow).
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Returns `true` when both token counters and cost are zero.
    pub fn is_zero(&self) -> bool {
        self.input_tokens == 0 && self.output_tokens == 0 && self.cost_cny <= 0.0
    }

    /// Add `input_tokens`, `output_tokens`, and `cost` (CNY) into this entry.
    pub fn accumulate(&mut self, input_tokens: u64, output_tokens: u64, cost: f64) {
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(output_tokens);
        self.cost_cny += cost;
    }
}

/// Persistent local token usage & exact CNY cost statistics (today / month / total).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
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
    // Only the per-model maps were absent in legacy ledgers. A blanket default
    // would silently turn unrelated JSON (including `{}` and `[]`) into empty history.
    #[serde(default)]
    pub today_by_model: BTreeMap<String, ModelUsageEntry>,
    #[serde(default)]
    pub month_by_model: BTreeMap<String, ModelUsageEntry>,
    #[serde(default)]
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
    /// Reset daily / monthly counters automatically when crossing midnight or month boundary.
    pub fn rollover_for_current_date(&mut self) {
        let _ = self.rollover_for_current_date_changed();
    }

    pub(super) fn rollover_for_current_date_changed(&mut self) -> bool {
        let (today, month) = current_date_keys();
        self.rollover_with_keys(&today, &month)
    }

    fn rollover_with_keys(&mut self, today: &str, month: &str) -> bool {
        let new_month = self.month_key != month;
        if new_month {
            self.month_key = month.to_string();
            self.month_input_tokens = 0;
            self.month_output_tokens = 0;
            self.month_cost_cny = 0.0;
            self.month_by_model.clear();
        }
        let new_day = new_month || self.day_key != today;
        if new_day {
            self.day_key = today.to_string();
            self.today_input_tokens = 0;
            self.today_output_tokens = 0;
            self.today_cost_cny = 0.0;
            self.today_by_model.clear();
        }
        new_day
    }

    /// Combined input and output tokens recorded for the current calendar day.
    pub fn today_total_tokens(&self) -> u64 {
        self.today_input_tokens
            .saturating_add(self.today_output_tokens)
    }

    /// Combined input and output tokens recorded for the current calendar month.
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
        self.record_charge(&Charge::tokens(input_tokens, output_tokens, model, now_utc));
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
        let charge = Charge::detailed(
            audio_input_tokens,
            text_input_tokens,
            text_output_tokens,
            audio_output_tokens,
            model,
            now_utc,
        );
        self.record_charge(&charge);
        charge.cost_cny
    }

    fn record_charge(&mut self, charge: &Charge) -> bool {
        self.rollover_for_current_date();
        let input_tokens = charge.input_tokens;
        let output_tokens = charge.output_tokens;
        let cost = charge.cost_cny;
        if input_tokens == 0 && output_tokens == 0 {
            return false;
        }
        self.today_input_tokens = self.today_input_tokens.saturating_add(input_tokens);
        self.today_output_tokens = self.today_output_tokens.saturating_add(output_tokens);
        self.today_cost_cny += cost;
        self.month_input_tokens = self.month_input_tokens.saturating_add(input_tokens);
        self.month_output_tokens = self.month_output_tokens.saturating_add(output_tokens);
        self.month_cost_cny += cost;
        self.total_input_tokens = self.total_input_tokens.saturating_add(input_tokens);
        self.total_output_tokens = self.total_output_tokens.saturating_add(output_tokens);
        self.total_cost_cny += cost;

        for map in [
            &mut self.today_by_model,
            &mut self.month_by_model,
            &mut self.total_by_model,
        ] {
            map.entry(charge.model.clone()).or_default().accumulate(
                input_tokens,
                output_tokens,
                cost,
            );
        }
        true
    }

    /// Clear all accumulated local counters.
    pub fn reset_all(&mut self) {
        *self = Self::default();
    }
}

/// Snapshot of session + persistent token usage & exact CNY cost for the desktop console bar.
#[derive(Debug, Clone, Default)]
pub struct UsageSnapshot {
    /// Monotonic within one shared store, including failed writes and explicit resets.
    /// UI consumers may receive Speak and Translate updates out of order.
    pub revision: u64,
    /// In-memory charges are newer than the last successful write. Not part of usage.json.
    pub unsaved: bool,
    pub session_tokens: u64,
    pub session_cost_cny: f64,
    pub session_by_model: BTreeMap<String, ModelUsageEntry>,
    pub stats: UsageStats,
}

impl UsageSnapshot {
    pub(super) fn record_charge(&mut self, charge: Charge) -> bool {
        if !self.stats.record_charge(&charge) {
            return false;
        }
        let tokens = charge.input_tokens.saturating_add(charge.output_tokens);
        self.session_tokens = self.session_tokens.saturating_add(tokens);
        self.session_cost_cny += charge.cost_cny;
        self.session_by_model
            .entry(charge.model)
            .or_default()
            .accumulate(charge.input_tokens, charge.output_tokens, charge.cost_cny);
        true
    }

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

#[cfg(test)]
mod tests {
    use super::super::pricing::{format_model_price_rate, is_beijing_off_peak};
    use super::*;

    #[test]
    fn rollover_with_keys() {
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
    }

    #[test]
    fn per_model_usage_tracking_and_sorting() {
        let mut stats = UsageStats::default();
        stats.record_tokens(1_000, 200, "qwen-mt-flash");
        stats.record_detailed_tokens(500, 100, 300, 0, "qwen3.8-livetranslate-flash-realtime");
        stats
            .total_by_model
            .insert("zero-model".to_string(), ModelUsageEntry::default());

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
