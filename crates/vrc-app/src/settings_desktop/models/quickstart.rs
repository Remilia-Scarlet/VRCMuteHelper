//! Bailian onboarding and the external API key console.
use super::{Context, manager, overview};
use tracing::{info, warn};
use vrc_core::BAILIAN_PROVIDER_ID;
use vrc_render::SettingsWindow;

const BAILIAN_API_KEY_URL: &str = "https://bailian.console.aliyun.com/cn-beijing/?tab=app#/api-key";

pub(super) fn bind(ui: &SettingsWindow, ctx: &Context) {
    ui.on_apply_quickstart_bailian_key(ctx.on(|ctx, ui| {
        let key = ui.get_quickstart_bailian_key();
        let message = "已启用阿里百炼推荐模型并保存生效";
        match ctx.commit(Some(message), |models| {
            models.enable_bailian_quickstart(key.as_str())
        }) {
            Err(err) => return Context::show_banner_error(ui, &err),
            Ok((_, false)) => return,
            Ok((_, true)) => {}
        }
        ctx.drafts.borrow_mut().remove_provider(BAILIAN_PROVIDER_ID);
        let cfg = ctx.save.config();
        overview::populate_models_ui(ui, &cfg);
        manager::populate_manager_ui(
            ui,
            &cfg,
            Some(BAILIAN_PROVIDER_ID),
            -1,
            &ctx.drafts.borrow(),
            false,
        );
        ui.set_status_banner(message.into());
        ui.set_status_banner_level(1);
    }));
    ui.on_open_bailian_console(ctx.on(|_, ui| {
        match std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", BAILIAN_API_KEY_URL])
            .spawn()
        {
            Ok(_) => {
                info!(
                    url = BAILIAN_API_KEY_URL,
                    "Opened Aliyun Bailian API Key page in browser"
                );
                ui.set_status_banner("已在默认浏览器打开阿里云百炼 API-KEY 页面".into());
                ui.set_status_banner_level(1);
            }
            Err(err) => {
                warn!(%err, "Failed to open Aliyun Bailian URL in browser");
                ui.set_status_banner(format!("打开浏览器失败: {err}").into());
                ui.set_status_banner_level(3);
            }
        }
    }));
}
