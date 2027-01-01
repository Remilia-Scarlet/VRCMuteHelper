//! Settings token usage summary bar and per-model breakdown dialog state synchronization.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use vrc_core::{
    format_cny, format_model_price_rate, format_tokens_compact,
    known_model_token_prices_per_million_cny, model_price_tooltip, model_price_tooltip_title,
    UsageSnapshot, UsageStats,
};
use vrc_render::{ComponentHandle, ModelRc, ModelUsageRow, SettingsWindow, VecModel};

use super::{ActionQueue, SettingsAction, SettingsChange};

fn populate_usage_details_ui(ui: &SettingsWindow, snap: &UsageSnapshot, scope: i32) {
    let map = match scope {
        0 => &snap.session_by_model,
        1 => &snap.stats.today_by_model,
        2 => &snap.stats.month_by_model,
        _ => &snap.stats.total_by_model,
    };
    let entries = UsageSnapshot::sorted_nonzero_models(map);
    let mut sum_tokens: u64 = 0;
    let mut sum_cost: f64 = 0.0;
    let rows: Vec<ModelUsageRow> = entries
        .into_iter()
        .map(|(model, entry)| {
            let total = entry.total_tokens();
            sum_tokens = sum_tokens.saturating_add(total);
            sum_cost += entry.cost_cny;
            let cost_text = if entry.cost_cny == 0.0
                && known_model_token_prices_per_million_cny(&model).is_none()
            {
                "--".to_string()
            } else {
                format_cny(entry.cost_cny)
            };
            ModelUsageRow {
                price_text: format_model_price_rate(&model).into(),
                price_tip_title: model_price_tooltip_title(&model).into(),
                price_tip: model_price_tooltip(&model).into(),
                model: model.into(),
                input_text: format_tokens_compact(entry.input_tokens).into(),
                output_text: format_tokens_compact(entry.output_tokens).into(),
                total_text: format_tokens_compact(total).into(),
                cost_text: cost_text.into(),
            }
        })
        .collect();
    let count = rows.len();
    ui.set_usage_detail_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
    ui.set_usage_detail_summary(
        format!(
            "共 {} 个模型 · {} · {}",
            count,
            format_tokens_compact(sum_tokens),
            format_cny(sum_cost)
        )
        .into(),
    );
}

fn populate_usage_ui(ui: &SettingsWindow, snap: &UsageSnapshot) {
    let stats = &snap.stats;
    ui.set_usage_session_text(
        format!(
            "{} ({})",
            format_tokens_compact(snap.session_tokens),
            format_cny(snap.session_cost_cny)
        )
        .into(),
    );
    ui.set_usage_today_text(
        format!(
            "{} ({})",
            format_tokens_compact(stats.today_total_tokens()),
            format_cny(stats.today_cost_cny)
        )
        .into(),
    );
    ui.set_usage_month_text(
        format!(
            "{} ({})",
            format_tokens_compact(stats.month_total_tokens()),
            format_cny(stats.month_cost_cny)
        )
        .into(),
    );
    let scope = ui.get_usage_details_scope();
    populate_usage_details_ui(ui, snap, scope);
}

pub(super) fn update(
    ui: &SettingsWindow,
    last_usage: &RefCell<UsageSnapshot>,
    snap: &UsageSnapshot,
) {
    // Speak and Translate can deliver snapshots from the same store out of order.
    let was_unsaved = {
        let mut last = last_usage.borrow_mut();
        if snap.revision < last.revision {
            return;
        }
        let was_unsaved = last.unsaved;
        last.clone_from(snap);
        was_unsaved
    };
    if snap.unsaved != was_unsaved {
        let (message, level) = if snap.unsaved {
            ("用量仅在内存中更新，无法保存，请检查 usage.json", 3)
        } else {
            ("用量统计已恢复保存", 1)
        };
        ui.set_status_banner(message.into());
        ui.set_status_banner_level(level);
    }
    populate_usage_ui(ui, snap);
}

pub(super) fn bind(
    ui: &SettingsWindow,
    config_path: &Path,
    actions: &ActionQueue,
) -> Rc<RefCell<UsageSnapshot>> {
    let last_usage = Rc::new(RefCell::new(UsageSnapshot {
        stats: UsageStats::load_or_default(&UsageStats::path_beside_config(config_path)),
        ..Default::default()
    }));
    populate_usage_ui(ui, &last_usage.borrow());

    // Callback: Reset local usage stats
    {
        let acts = Rc::clone(actions);
        ui.on_reset_usage_clicked(move || {
            acts.borrow_mut()
                .push(SettingsAction::Change(SettingsChange::ResetUsage));
        });
    }

    // Callback: Switch scope tab or open token usage details modal
    {
        let ui_weak = ui.as_weak();
        let usage_rc = Rc::clone(&last_usage);
        ui.on_usage_details_scope_changed(move |scope| {
            if let Some(ui) = ui_weak.upgrade() {
                populate_usage_details_ui(&ui, &usage_rc.borrow(), scope);
            }
        });
    }

    last_usage
}
