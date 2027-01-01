//! Shared token usage and Bailian CNY cost accounting persisted in `usage.json`.
//!
//! Submodules separate data models (`ledger`), official Bailian rate tables and Beijing
//! off-peak pricing (`pricing`), and thread-safe atomic persistence (`store`).

mod ledger;
mod pricing;
mod store;

pub use ledger::{ModelUsageEntry, UsageSnapshot, UsageStats};
pub use pricing::{
    detailed_token_cost_cny, format_cny, format_model_price_rate, format_tokens_compact,
    is_beijing_off_peak, known_model_token_prices_per_million_cny, model_price_tooltip,
    model_price_tooltip_title, model_token_prices_per_million_cny, token_cost_cny,
    token_cost_cny_at,
};
pub use store::SharedUsageStore;
