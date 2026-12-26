//! Shared Settings action dispatch applied uniformly across VR, Desktop, and Preview loops.

use tokio::sync::mpsc::UnboundedSender;
use vrc_core::{
    AudioConfig, DesktopEditTranslateMode, ModelRegistry, SpeakProviderConfig,
    TranslateProviderConfig,
};
use vrc_render::TranslateHudHost;

use crate::settings_desktop::DesktopSettingsHost;
use crate::speak_session::{SpeakCommand, SpeakController};
use crate::translate_session::{TranslateCommand, TranslateController};

pub(crate) fn apply_edit_mode(
    mode: DesktopEditTranslateMode,
    speak: &SpeakController,
    settings: &DesktopSettingsHost,
) {
    let command = SpeakCommand::SetManualEditMode {
        enabled: true,
        translate_mode: mode,
    };
    if speak.command_sender().send(command).is_err() {
        settings.set_banner("后台语音任务不可用，请重启应用", 3);
        return;
    }
    let message = match mode {
        DesktopEditTranslateMode::AutoDebounce => {
            "Speak 手动编辑已切换为「停手自动重译（实时预览）」"
        }
        DesktopEditTranslateMode::OnSendOnly => {
            "Speak 手动编辑已切换为「仅在发送时翻译（省 Token）」"
        }
    };
    settings.set_banner(message, 1);
}

/// Actions with identical semantics in VR, desktop and preview.
#[derive(Debug, Clone)]
pub(crate) enum SettingsChange {
    ModelsSaved {
        models: ModelRegistry,
        speak: SpeakProviderConfig,
        translate: TranslateProviderConfig,
        /// Optional main-window bottom status banner text shown after persistence succeeds.
        /// Modal edits pass `None` so they persist & hot-reload without overwriting unsaved
        /// main-page draft reminders.
        banner_message: Option<&'static str>,
    },
    AudioSaved {
        audio: AudioConfig,
    },
    ResetUsage,
    SaveConfigNow,
}

struct Effect {
    persist: bool,
    banner_message: Option<&'static str>,
    show_original: Option<bool>,
    delivered: bool,
}

impl SettingsChange {
    fn dispatch(
        self,
        speak_tx: &UnboundedSender<SpeakCommand>,
        translate_tx: &UnboundedSender<TranslateCommand>,
    ) -> Effect {
        let mut effect = Effect {
            persist: false,
            banner_message: None,
            show_original: None,
            delivered: true,
        };
        match self {
            Self::ModelsSaved {
                models,
                speak,
                translate,
                banner_message,
            } => {
                effect.show_original = Some(translate.show_original_text);
                let stt = speak_tx.send(SpeakCommand::UpdateModels {
                    speak,
                    asr: models.active_speak_asr(),
                    translate: models.active_speak_translate(),
                });
                let tr = translate_tx.send(TranslateCommand::UpdateModels {
                    translate,
                    live: models.active_translate_live(),
                    cascade_asr: models.active_translate_cascade_asr(),
                    cascade_translate: models.active_translate_cascade_translate(),
                });
                effect.delivered = stt.is_ok() && tr.is_ok();
                effect.persist = true;
                effect.banner_message = banner_message;
            }
            Self::AudioSaved { audio } => {
                let stt = speak_tx.send(SpeakCommand::UpdateAudioConfig(audio.clone()));
                let tr = translate_tx.send(TranslateCommand::UpdateAudioConfig(audio));
                effect.delivered = stt.is_ok() && tr.is_ok();
                effect.persist = true;
                effect.banner_message = Some("音频设置已保存");
            }
            Self::ResetUsage => {
                effect.delivered = speak_tx.send(SpeakCommand::ResetUsage).is_ok();
                effect.banner_message = Some("已发送本地语音消耗统计清零请求");
            }
            Self::SaveConfigNow => {
                effect.persist = true;
                effect.banner_message = Some("配置已保存到 config.json");
            }
        }
        effect
    }

    /// Dispatch this change to Speak/Translate controllers, update HUD visibility flags, and persist config.
    pub fn apply(
        self,
        speak: &SpeakController,
        translate: &TranslateController,
        hud: &TranslateHudHost,
        settings: &DesktopSettingsHost,
    ) {
        let effect = self.dispatch(&speak.command_sender(), &translate.command_sender());
        if let Some(show) = effect.show_original {
            hud.ui.set_show_original(show);
        }
        if effect.persist {
            if !settings.persist_and_maybe_report(effect.banner_message) {
                return;
            }
        } else if effect.delivered {
            if let Some(message) = effect.banner_message {
                settings.set_banner(message, 1);
            }
        }
        if !effect.delivered {
            settings.set_banner("后台语音任务不可用，操作未完全生效，请重启应用", 3);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn model_change_preserves_hud_preference_and_sends_one_command_per_session() {
        let (s, mut sr) = unbounded_channel();
        let (t, mut tr) = unbounded_channel();
        let mut models = ModelRegistry::default();
        if let Some(b) = models.bailian_mut() {
            b.api_key = "test".into();
        }
        let effect = SettingsChange::ModelsSaved {
            models,
            speak: SpeakProviderConfig {
                api_key: "test".into(),
                ..Default::default()
            },
            translate: TranslateProviderConfig {
                show_original_text: false,
                ..Default::default()
            },
            banner_message: Some("模型与翻译配置已保存并下发"),
        }
        .dispatch(&s, &t);
        assert!(effect.delivered && effect.persist && effect.banner_message.is_some());
        assert_eq!(effect.show_original, Some(false));
        assert!(matches!(
            sr.try_recv(),
            Ok(SpeakCommand::UpdateModels { asr: Some(asr), .. }) if asr.api_key == "test"
        ));
        assert!(matches!(
            tr.try_recv(),
            Ok(TranslateCommand::UpdateModels { cascade_asr: Some(asr), .. }) if asr.api_key == "test"
        ));
        assert!(sr.is_empty() && tr.is_empty());

        // Modal edits persist and hot-reload without overwriting the main-page bottom banner.
        let modal_effect = SettingsChange::ModelsSaved {
            models: ModelRegistry::default(),
            speak: SpeakProviderConfig::default(),
            translate: TranslateProviderConfig::default(),
            banner_message: None,
        }
        .dispatch(&s, &t);
        assert!(modal_effect.delivered && modal_effect.persist);
        assert!(modal_effect.banner_message.is_none());
    }

    #[test]
    fn one_closed_channel_does_not_suppress_the_other() {
        let (s, sr) = unbounded_channel();
        let (t, mut tr) = unbounded_channel();
        drop(sr);
        let effect = SettingsChange::AudioSaved {
            audio: AudioConfig::default(),
        }
        .dispatch(&s, &t);
        assert!(!effect.delivered);
        assert!(matches!(
            tr.try_recv(),
            Ok(TranslateCommand::UpdateAudioConfig(_))
        ));
    }

    #[test]
    fn save_and_reset_have_distinct_side_effects() {
        let (s, mut sr) = unbounded_channel();
        let (t, tr) = unbounded_channel();
        let save = SettingsChange::SaveConfigNow.dispatch(&s, &t);
        assert!(save.delivered && save.persist && save.banner_message.is_some());
        assert!(sr.is_empty() && tr.is_empty());
        let reset = SettingsChange::ResetUsage.dispatch(&s, &t);
        assert!(reset.delivered && !reset.persist && reset.banner_message.is_some());
        assert!(matches!(sr.try_recv(), Ok(SpeakCommand::ResetUsage)));
        assert!(sr.is_empty() && tr.is_empty());
    }
}
