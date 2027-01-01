//! Official Aliyun Bailian (Beijing) token pricing tables, off-peak rules, and UI formatters.

use chrono::{DateTime, FixedOffset, Timelike, Utc};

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

fn is_third_party_model_key(model: &str) -> bool {
    model.trim().starts_with('[')
}

fn is_local_model_key(model: &str) -> bool {
    model.trim().starts_with("[本地模型]")
}

fn billing_model_key(model: &str, now_utc: DateTime<Utc>) -> String {
    let key = normalize_model_key(model);
    let lower = key.to_lowercase();
    // Apply Bailian Beijing off-peak half-price only to official Bailian DeepSeek models,
    // never to third-party `[Provider] deepseek-*` relays.
    if !is_third_party_model_key(key)
        && lower.contains("deepseek")
        && !is_off_peak_model_key(key)
        && is_beijing_off_peak(now_utc)
    {
        format!("{key}{OFF_PEAK_SUFFIX}")
    } else {
        key.to_string()
    }
}

/// Official DashScope China (Beijing) token rates `(input_cny_per_million, output_cny_per_million)`.
///
/// Returns `None` for third-party or unrecognized models so usage tracking records exact tokens
/// without fabricating Bailian CNY charges.
pub fn known_model_token_prices_per_million_cny(model: &str) -> Option<(f64, f64)> {
    let trimmed = model.trim();
    if is_third_party_model_key(trimmed) {
        return None;
    }
    let lower = trimmed.to_lowercase();
    if lower.starts_with("qwen-audio-3.1") {
        Some((6.0, 4.5))
    } else if lower.contains("livetranslate") {
        Some((40.0, 100.0))
    } else if lower.starts_with("qwen-mt-lite") {
        Some((0.60, 1.60))
    } else if lower.starts_with("qwen-mt-flash") {
        Some((0.70, 1.95))
    } else if lower.starts_with("qwen-mt-plus") {
        Some((1.80, 5.40))
    } else if lower.starts_with("qwen3.8-flash")
        || lower.starts_with("qwen3.5-flash")
        || lower.starts_with("qwen-flash")
    {
        Some((0.80, 2.70))
    } else if lower.contains("deepseek") {
        if is_off_peak_model_key(&lower) {
            Some((1.0, 4.0))
        } else {
            Some((2.0, 8.0))
        }
    } else {
        None
    }
}

/// Official DashScope China (Beijing) token rates `(input_cny_per_million, output_cny_per_million)`.
///
/// Returns `(0.0, 0.0)` for third-party or unknown models without built-in official pricing.
pub fn model_token_prices_per_million_cny(model: &str) -> (f64, f64) {
    known_model_token_prices_per_million_cny(model).unwrap_or((0.0, 0.0))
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
    let trimmed = model.trim();
    if is_third_party_model_key(trimmed) {
        return 0.0;
    }
    let lower = trimmed.to_lowercase();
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

fn normalize_model_key(model: &str) -> &str {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        "unknown"
    } else {
        trimmed
    }
}

/// One billable delta, shared by the session and the persistent ledger.
pub(super) struct Charge {
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_cny: f64,
}

impl Charge {
    pub fn tokens(input_tokens: u64, output_tokens: u64, model: &str, now: DateTime<Utc>) -> Self {
        let model = billing_model_key(model, now);
        Self {
            input_tokens,
            output_tokens,
            cost_cny: token_cost_cny(input_tokens, output_tokens, &model),
            model,
        }
    }

    pub fn detailed(
        audio_input: u64,
        text_input: u64,
        text_output: u64,
        audio_output: u64,
        model: &str,
        now: DateTime<Utc>,
    ) -> Self {
        let model = billing_model_key(model, now);
        let input_tokens = if model.to_lowercase().contains("livetranslate") {
            audio_input
        } else {
            audio_input.saturating_add(text_input)
        };
        Self {
            input_tokens,
            output_tokens: text_output.saturating_add(audio_output),
            cost_cny: detailed_token_cost_cny(
                audio_input,
                text_input,
                text_output,
                audio_output,
                &model,
            ),
            model,
        }
    }
}

/// Format a numeric CNY/1M rate compactly without redundant trailing zeros (e.g. `6`, `4.5`, `1.95`).
fn format_rate_num(v: f64) -> String {
    let s = format!("{v:.2}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    s.to_string()
}

/// Format a model's input/output unit price per 1M tokens in CNY (e.g. `¥0.7 / ¥1.95`),
/// or `"未计价"` for non-Bailian models without built-in pricing.
pub fn format_model_price_rate(model: &str) -> String {
    let trimmed = model.trim();
    if is_third_party_model_key(trimmed) {
        return "未计价".to_string();
    }
    let lower = trimmed.to_lowercase();
    if lower.contains("livetranslate") {
        // Audio input ¥40/M, text output ¥100/M (text-only output mode).
        "¥40 / ¥100".to_string()
    } else if let Some((in_per_m, out_per_m)) = known_model_token_prices_per_million_cny(trimmed) {
        format!(
            "¥{} / ¥{}",
            format_rate_num(in_per_m),
            format_rate_num(out_per_m)
        )
    } else {
        "未计价".to_string()
    }
}

/// Return `(title, body)` for a model's hover pricing tooltip, or `("", "")` if none applies.
fn model_price_tooltip_parts(model: &str) -> (&'static str, &'static str) {
    let trimmed = model.trim();
    if is_local_model_key(trimmed) {
        (
            "本地模型计费说明",
            "本地离线模型在您的设备上运行，不产生云端 API 费用，此处仅统计 Token 用量。",
        )
    } else if is_third_party_model_key(trimmed) {
        (
            "未计价说明",
            "其他服务商 / 中转站模型不套用阿里百炼官方单价，此处仅统计 Token 用量，实际费用请以对应服务商账单为准。",
        )
    } else if trimmed.to_lowercase().contains("deepseek") {
        (
            "DeepSeek 忙时 / 闲时计费说明",
            "忙时：输入 ¥2 / 输出 ¥8（每百万 tok）\n闲时：输入 ¥1 / 输出 ¥4（每百万 tok）\n什么是闲时：每日 22:00 - 次日 08:00（北京时间），单价按忙时半价计费。系统已按北京时间自动区分忙时与闲时分别统计。",
        )
    } else {
        ("", "")
    }
}

/// Optional hover tooltip heading matching [`model_price_tooltip`].
///
/// Returns an empty string when the model has no pricing tooltip note.
pub fn model_price_tooltip_title(model: &str) -> &'static str {
    model_price_tooltip_parts(model).0
}

/// Optional hover tooltip body explaining time-of-use pricing (e.g. DeepSeek off-peak half-price),
/// local offline execution, or external-provider billing note.
///
/// Returns an empty string when the model has no pricing tooltip note.
pub fn model_price_tooltip(model: &str) -> &'static str {
    model_price_tooltip_parts(model).1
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
    fn pricing_and_formatting() {
        let cost = token_cost_cny(1_000_000, 1_000_000, "qwen-audio-3.1-asr-flash-streaming");
        assert!((cost - 10.5).abs() < 1e-9);
        let lt_cost =
            detailed_token_cost_cny(420, 0, 200, 0, "qwen3.8-livetranslate-flash-realtime");
        // 420 * 40e-6 + 200 * 100e-6 = 0.0168 + 0.02 = 0.0368
        assert!((lt_cost - 0.0368).abs() < 1e-9);
        let mt_cost = token_cost_cny(1_000_000, 1_000_000, "qwen-mt-flash");
        assert!((mt_cost - 2.65).abs() < 1e-9);
        let ds_cost = token_cost_cny(1_000_000, 1_000_000, "deepseek-v4.1-flash");
        assert!((ds_cost - 10.0).abs() < 1e-9);
        assert_eq!(token_cost_cny(1_000_000, 1_000_000, "[中转站] deepseek-chat"), 0.0);
        assert_eq!(
            detailed_token_cost_cny(420, 0, 200, 0, "[中转站] qwen3.8-livetranslate-flash-realtime"),
            0.0
        );
        assert_eq!(format_model_price_rate("[中转站] gpt-4o-mini"), "未计价");
        assert!(model_price_tooltip("[中转站] gpt-4o-mini").contains("其他服务商"));
        assert_eq!(model_price_tooltip_title("[中转站] gpt-4o-mini"), "未计价说明");
        assert!(!model_price_tooltip_title("[中转站] gpt-4o-mini").contains("DeepSeek"));
        assert_eq!(format_tokens_compact(420), "420 tok");
        assert_eq!(format_tokens_compact(12_540), "12.5K tok");
        assert_eq!(format_tokens_compact(1_240_000), "1.24M tok");
        assert_eq!(format_cny(0.0), "¥0.000");
        assert_eq!(format_cny(0.0006), "¥0.0006");
        assert_eq!(format_cny(0.134), "¥0.134");
        assert_eq!(format_cny(2.456), "¥2.46");
    }

    #[test]
    fn price_tooltip_title_and_body_match_model_category() {
        for ds_model in ["deepseek-v4.1-flash", "deepseek-v4.1-flash (闲时)"] {
            assert_eq!(
                model_price_tooltip_title(ds_model),
                "DeepSeek 忙时 / 闲时计费说明"
            );
            let body = model_price_tooltip(ds_model);
            assert!(body.contains("忙时") && body.contains("闲时"));
        }

        for third_party in ["[DeepSeek官方] deepseek-flash", "[中转站] gpt-4o-mini"] {
            let title = model_price_tooltip_title(third_party);
            let body = model_price_tooltip(third_party);
            assert_eq!(title, "未计价说明");
            assert!(!title.contains("DeepSeek"));
            assert!(body.contains("其他服务商"));
            assert!(!body.contains("忙时") && !body.contains("DeepSeek"));
        }

        let local = "[本地模型] qwen3-1.7b-q4";
        let local_title = model_price_tooltip_title(local);
        let local_body = model_price_tooltip(local);
        assert_eq!(local_title, "本地模型计费说明");
        assert!(!local_title.contains("DeepSeek"));
        assert!(local_body.contains("本地离线模型"));

        for plain in [
            "qwen-mt-flash",
            "qwen-audio-3.1-asr-flash-streaming",
            "custom-unknown",
        ] {
            assert_eq!(model_price_tooltip_title(plain), "");
            assert_eq!(model_price_tooltip(plain), "");
        }
    }
}
