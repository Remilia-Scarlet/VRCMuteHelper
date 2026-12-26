//! Main-thread [`TranslateController`] handle bridging UI commands and `TranslateHud` subtitle updates.

use std::rc::Rc;

use tokio::runtime::Handle as TokioHandle;
use tokio::sync::mpsc;
use vrc_core::{AppConfig, SharedUsageStore, UsageSnapshot};
use vrc_render::{Model, ModelRc, SubtitleItem, TranslateHudHost, VecModel};

use super::{provider::Providers, TranslateCommand, TranslateSessionManager, TranslateUiUpdate};

/// Main-thread handle driving the background `TranslateSessionManager` on the shared tokio runtime.
pub struct TranslateController {
    session: tokio::task::JoinHandle<()>,
    cmd_tx: mpsc::UnboundedSender<TranslateCommand>,
    ui_rx: mpsc::UnboundedReceiver<TranslateUiUpdate>,
    items_model: Rc<VecModel<SubtitleItem>>,
    ui_generation: u64,
    listening_requested: bool,
    pending_usage: Option<UsageSnapshot>,
}

impl TranslateController {
    pub fn spawn(
        cfg: &AppConfig,
        runtime_handle: &TokioHandle,
        usage_store: SharedUsageStore,
        items_model: Rc<VecModel<SubtitleItem>>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = mpsc::unbounded_channel();

        let audio_cfg = cfg.audio.clone();
        let tr_cfg = cfg.translate_provider.clone();
        let speak_key = cfg.speak_provider.api_key.clone();
        let max_lines = cfg.windows.translate.max_visible_lines;

        let live_model = cfg.models.active_translate_live();
        let cascade_asr_model = cfg.models.active_translate_cascade_asr();
        let cascade_mt_model = cfg.models.active_translate_cascade_translate();
        let providers = Providers::build_from_models(
            &tr_cfg,
            live_model.as_ref(),
            cascade_asr_model.as_ref(),
            cascade_mt_model.as_ref(),
        );

        let mut manager = TranslateSessionManager::new(
            audio_cfg,
            tr_cfg,
            speak_key,
            max_lines,
            usage_store,
            providers.live,
            providers.asr,
            providers.translator,
            cmd_rx,
            ui_tx,
        );
        manager.set_resolved_model_state(
            live_model.as_ref(),
            cascade_asr_model.as_ref(),
            cascade_mt_model.as_ref(),
        );
        let session = runtime_handle.spawn(manager.run());

        Self {
            session,
            cmd_tx,
            ui_rx,
            items_model,
            ui_generation: 0,
            listening_requested: false,
            pending_usage: None,
        }
    }

    pub fn command_sender(&self) -> mpsc::UnboundedSender<TranslateCommand> {
        self.cmd_tx.clone()
    }

    pub fn take_usage_update(&mut self) -> Option<UsageSnapshot> {
        self.pending_usage.take()
    }

    pub fn attach_hud(&self, translate_hud: &TranslateHudHost) {
        translate_hud
            .ui
            .set_items(ModelRc::from(Rc::clone(&self.items_model)));
        translate_hud.ui.set_status_text("待命".into());
        translate_hud.ui.set_status_level(0);
        translate_hud.ui.set_error_detail("".into());
    }

    pub fn set_listening(&mut self, enabled: bool) {
        if self.listening_requested == enabled {
            return;
        }
        self.listening_requested = enabled;
        let cmd = if enabled {
            TranslateCommand::StartListening
        } else {
            TranslateCommand::StopListening
        };
        let _ = self.cmd_tx.send(cmd);
    }

    /// Drain pending non-blocking updates and apply to `TranslateHudHost`.
    pub fn poll_ui(&mut self, translate_hud: &TranslateHudHost) -> bool {
        let mut changed = false;
        while let Ok(update) = self.ui_rx.try_recv() {
            match update {
                TranslateUiUpdate::GenerationAdvanced(generation) => {
                    if generation > self.ui_generation {
                        self.ui_generation = generation;
                    }
                }
                TranslateUiUpdate::SourceLabel(label) => {
                    translate_hud.ui.set_source_label(label.into());
                    changed = true;
                }
                TranslateUiUpdate::Status {
                    generation,
                    text,
                    level,
                    error_detail,
                } => {
                    if generation < self.ui_generation {
                        continue;
                    }
                    translate_hud.ui.set_status_text(text.into());
                    translate_hud.ui.set_status_level(level);
                    translate_hud.ui.set_error_detail(error_detail.into());
                    changed = true;
                }
                TranslateUiUpdate::Subtitles { generation, items } => {
                    if generation < self.ui_generation {
                        continue;
                    }
                    self.items_model.set_vec(
                        items
                            .into_iter()
                            .map(|e| e.to_slint_item())
                            .collect::<Vec<_>>(),
                    );
                    changed = true;
                }
                TranslateUiUpdate::UsageUpdated(snap) => {
                    self.pending_usage = Some(snap);
                }
            }
        }
        changed
    }

    /// Push a sample subtitle locally (used by `--preview` `Space` shortcut).
    pub fn push_preview_sample(&self, item: SubtitleItem, max_visible_lines: usize) {
        self.items_model.push(item);
        while self.items_model.row_count() > max_visible_lines.max(1) {
            self.items_model.remove(0);
        }
    }

    pub async fn shutdown(self) -> Result<(), tokio::task::JoinError> {
        let _ = self.cmd_tx.send(TranslateCommand::Shutdown);
        self.session.await
    }
}
