use tokio::sync::mpsc::UnboundedSender;
use vrc_core::{
    AudioConfig, DesktopEditTranslateMode, SpeakProviderConfig, TranslateProviderConfig,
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
        speak: SpeakProviderConfig,
        translate: TranslateProviderConfig,
    },
    AudioSaved {
        audio: AudioConfig,
    },
    ResetUsage,
    SaveConfigNow,
}

struct Effect {
    save_message: Option<&'static str>,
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
            save_message: None,
            show_original: None,
            delivered: true,
        };
        match self {
            Self::ModelsSaved { speak, translate } => {
                effect.show_original = Some(translate.show_original_text);
                let fallback_speak_api_key = speak.api_key.clone();
                let stt = speak_tx.send(SpeakCommand::UpdateProviderConfig(speak));
                let tr = translate_tx.send(TranslateCommand::UpdateProviderConfig {
                    translate,
                    fallback_speak_api_key,
                });
                effect.delivered = stt.is_ok() && tr.is_ok();
                effect.save_message = Some("模型与翻译配置已保存并下发");
            }
            Self::AudioSaved { audio } => {
                let stt = speak_tx.send(SpeakCommand::UpdateAudioConfig(audio.clone()));
                let tr = translate_tx.send(TranslateCommand::UpdateAudioConfig(audio));
                effect.delivered = stt.is_ok() && tr.is_ok();
                effect.save_message = Some("音频与 VAD 设置已保存并下发");
            }
            Self::ResetUsage => {
                effect.delivered = speak_tx.send(SpeakCommand::ResetUsage).is_ok();
            }
            Self::SaveConfigNow => effect.save_message = Some("配置已保存到 config.json"),
        }
        effect
    }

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
        if let Some(message) = effect.save_message {
            if !settings.persist_and_report(message) {
                return;
            }
        } else if effect.delivered {
            settings.set_banner("已发送本地语音消耗统计清零请求", 1);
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
        let effect = SettingsChange::ModelsSaved {
            speak: SpeakProviderConfig {
                api_key: "test".into(),
                ..Default::default()
            },
            translate: TranslateProviderConfig {
                show_original_text: false,
                ..Default::default()
            },
        }
        .dispatch(&s, &t);
        assert!(effect.delivered && effect.save_message.is_some());
        assert_eq!(effect.show_original, Some(false));
        assert!(matches!(
            sr.try_recv(),
            Ok(SpeakCommand::UpdateProviderConfig(_))
        ));
        assert!(
            matches!(tr.try_recv(), Ok(TranslateCommand::UpdateProviderConfig {
            fallback_speak_api_key, ..
        }) if fallback_speak_api_key == "test")
        );
        assert!(sr.is_empty() && tr.is_empty());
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
        assert!(save.delivered && save.save_message.is_some());
        assert!(sr.is_empty() && tr.is_empty());
        let reset = SettingsChange::ResetUsage.dispatch(&s, &t);
        assert!(reset.delivered && reset.save_message.is_none());
        assert!(matches!(sr.try_recv(), Ok(SpeakCommand::ResetUsage)));
        assert!(sr.is_empty() && tr.is_empty());
    }
}
