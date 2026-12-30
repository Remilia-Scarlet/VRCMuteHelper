//! Shared Settings action dispatch applied uniformly across VR, Desktop, and Preview loops.

use tokio::sync::mpsc::UnboundedSender;
use vrc_core::{
    AppConfig, AudioConfig, DesktopEditTranslateMode, ModelProtocol, ModelRegistry, ProviderPreset,
    ResolvedModel, SpeakProviderConfig, TranslateCaptureMode, TranslateMode, TranslateProviderConfig,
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

/// Ordered by impact so a cascade applies the stronger of its ASR and MT changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ModelChange {
    Unchanged,
    /// Only future requests need the new third-party billing label.
    Billing,
    Reload,
}

/// Compare invocation parameters, ignoring catalog labels, descriptions and legacy mirrors.
fn model_change(old: Option<ResolvedModel>, new: Option<ResolvedModel>) -> ModelChange {
    use ModelChange::*;
    match (old, new) {
        (None, None) => Unchanged,
        (Some(a), Some(b))
            if a.ref_id == b.ref_id
                && a.provider_preset == b.provider_preset
                && a.protocol == b.protocol
                && a.model_name == b.model_name
                && a.endpoint_url == b.endpoint_url
                && a.api_key == b.api_key
                && a.provider_enabled == b.provider_enabled
                && a.is_ready == b.is_ready
                && (a.protocol != ModelProtocol::OpenAiChat
                    || a.disable_thinking == b.disable_thinking) =>
        {
            if a.billing_key() == b.billing_key() {
                Unchanged
            } else {
                Billing
            }
        }
        _ => Reload,
    }
}

/// Snapshot only the selected models before a registry transaction. Mode switches always
/// resolve the entire destination pipeline, including edits made while it was inactive.
pub(crate) struct ActiveModels {
    asr: Option<ResolvedModel>,
    mt: Option<ResolvedModel>,
    incoming: (Option<ResolvedModel>, Option<ResolvedModel>),
    mode: TranslateMode,
    local_asr_pseudo_streaming: bool,
}

impl ActiveModels {
    /// Resolve the two outgoing slots and only the current incoming pipeline.
    pub(crate) fn capture(cfg: &AppConfig) -> Self {
        let models = &cfg.models;
        let mode = cfg.translate_provider.mode;
        Self {
            asr: models.active_speak_asr(),
            mt: models.active_speak_translate(),
            incoming: match mode {
                TranslateMode::LiveTranslate => (models.active_translate_live(), None),
                TranslateMode::CascadeAsrMt => (
                    models.active_translate_cascade_asr(),
                    models.active_translate_cascade_translate(),
                ),
            },
            mode,
            local_asr_pseudo_streaming: cfg.local_models.asr_pseudo_streaming,
        }
    }

    /// Compute the delta at commit time, before another queued UI edit can change the config.
    pub(crate) fn saved(
        self,
        cfg: &AppConfig,
        banner_message: Option<&'static str>,
    ) -> SettingsChange {
        let next = Self::capture(cfg);
        let ps_changed = self.local_asr_pseudo_streaming != next.local_asr_pseudo_streaming;
        let speak_asr_local = next
            .asr
            .as_ref()
            .is_some_and(|m| m.provider_preset == ProviderPreset::Local);
        let translate_asr_local = next.mode == TranslateMode::CascadeAsrMt
            && next
                .incoming
                .0
                .as_ref()
                .is_some_and(|m| m.provider_preset == ProviderPreset::Local);

        let mut asr_change = model_change(self.asr, next.asr);
        if ps_changed && speak_asr_local {
            asr_change = ModelChange::Reload;
        }
        let mut incoming = if self.mode != next.mode {
            ModelChange::Reload
        } else {
            model_change(self.incoming.0, next.incoming.0)
                .max(model_change(self.incoming.1, next.incoming.1))
        };
        if ps_changed && translate_asr_local {
            incoming = ModelChange::Reload;
        }
        SettingsChange::ModelsSaved {
            models: cfg.models.clone(),
            speak: cfg.speak_provider.clone(),
            translate: cfg.translate_provider.clone(),
            asr_change,
            mt_change: model_change(self.mt, next.mt),
            incoming,
            local_asr_pseudo_streaming: next.local_asr_pseudo_streaming,
            banner_message,
        }
    }
}

/// Actions with identical semantics in VR, desktop and preview.
#[derive(Debug, Clone)]
pub(crate) enum SettingsChange {
    ModelsSaved {
        models: ModelRegistry,
        speak: SpeakProviderConfig,
        translate: TranslateProviderConfig,
        asr_change: ModelChange,
        mt_change: ModelChange,
        incoming: ModelChange,
        local_asr_pseudo_streaming: bool,
        /// Optional main-window bottom status banner text shown after persistence succeeds.
        /// Modal edits pass `None` so they persist & hot-reload without overwriting unsaved
        /// main-page draft reminders.
        banner_message: Option<&'static str>,
    },
    AudioSaved {
        audio: AudioConfig,
        microphone: bool,
        loopback: bool,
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
    /// VAD is shared. An inactive loopback source is persisted now and used on mode switch.
    pub(crate) fn audio_saved(old: &AudioConfig, audio: AudioConfig) -> Self {
        let vad = old.vad_sensitivity != audio.vad_sensitivity
            || old.vad_silence_threshold_ms != audio.vad_silence_threshold_ms
            || old.pre_roll_ms != audio.pre_roll_ms;
        let microphone = vad || old.microphone_device != audio.microphone_device;
        let loopback = vad
            || old.translate_capture_mode != audio.translate_capture_mode
            || match audio.translate_capture_mode {
                TranslateCaptureMode::ProcessLoopback => {
                    old.target_process_name != audio.target_process_name
                }
                TranslateCaptureMode::PlaybackDevice => {
                    old.fallback_playback_device != audio.fallback_playback_device
                }
            };
        Self::AudioSaved {
            audio,
            microphone,
            loopback,
        }
    }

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
                asr_change,
                mt_change,
                incoming,
                local_asr_pseudo_streaming,
                banner_message,
            } => {
                effect.show_original = Some(translate.show_original_text);
                if asr_change != ModelChange::Unchanged || mt_change != ModelChange::Unchanged {
                    effect.delivered = speak_tx
                        .send(SpeakCommand::UpdateModels {
                            speak,
                            asr_change,
                            mt_change,
                            asr: models.active_speak_asr(),
                            translate: models.active_speak_translate(),
                            local_asr_pseudo_streaming,
                        })
                        .is_ok();
                }
                if incoming != ModelChange::Unchanged {
                    effect.delivered &= translate_tx
                        .send(TranslateCommand::UpdateModels {
                            translate,
                            billing_only: incoming == ModelChange::Billing,
                            live: models.active_translate_live(),
                            cascade_asr: models.active_translate_cascade_asr(),
                            cascade_translate: models.active_translate_cascade_translate(),
                            local_asr_pseudo_streaming,
                        })
                        .is_ok();
                }
                effect.persist = true;
                effect.banner_message = banner_message;
            }
            Self::AudioSaved {
                audio,
                microphone,
                loopback,
            } => {
                if microphone {
                    effect.delivered = speak_tx
                        .send(SpeakCommand::UpdateAudioConfig(audio.clone()))
                        .is_ok();
                }
                if loopback {
                    effect.delivered &= translate_tx
                        .send(TranslateCommand::UpdateAudioConfig(audio))
                        .is_ok();
                }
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
        let mut cfg = AppConfig::default();
        let before = ActiveModels::capture(&cfg);
        cfg.models.bailian_mut().unwrap().api_key = "test".into();
        cfg.translate_provider.show_original_text = false;
        let effect = before
            .saved(&cfg, Some("模型与翻译配置已保存并下发"))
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
        let before = ActiveModels::capture(&cfg);
        cfg.models.bailian_mut().unwrap().models[0].display_name = "alias".into();
        let modal_effect = before.saved(&cfg, None).dispatch(&s, &t);
        assert!(modal_effect.delivered && modal_effect.persist);
        assert!(modal_effect.banner_message.is_none());
        assert!(sr.is_empty() && tr.is_empty());
    }

    #[test]
    fn catalog_edits_and_inactive_modes_wait_until_selected() {
        let (s, sr) = unbounded_channel();
        let (t, mut tr) = unbounded_channel();
        let mut cfg = AppConfig::default();
        let before = ActiveModels::capture(&cfg);
        let id = cfg
            .models
            .add_provider(vrc_core::ProviderPreset::DeepSeek)
            .unwrap();
        cfg.models.translate_live_ref = None;
        let effect = before.saved(&cfg, None).dispatch(&s, &t);
        assert!(effect.persist && effect.delivered && sr.is_empty() && tr.is_empty());

        let before = ActiveModels::capture(&cfg);
        cfg.translate_provider.mode = TranslateMode::LiveTranslate;
        before.saved(&cfg, None).dispatch(&s, &t);
        assert!(matches!(
            tr.try_recv(),
            Ok(TranslateCommand::UpdateModels {
                live: None,
                billing_only: false,
                ..
            })
        ));
        assert!(sr.is_empty());

        let before = ActiveModels::capture(&cfg);
        cfg.models.translate_cascade_translate_ref = None;
        cfg.models.remove_provider(&id).unwrap();
        before.saved(&cfg, None).dispatch(&s, &t);
        assert!(sr.is_empty() && tr.is_empty());
    }

    #[test]
    fn selected_provider_key_rotation_rename_and_deletion_have_distinct_effects() {
        use ModelChange::*;
        let (s, mut sr) = unbounded_channel();
        let (t, tr) = unbounded_channel();
        let mut cfg = AppConfig::default();
        let id = cfg
            .models
            .add_provider(vrc_core::ProviderPreset::DeepSeek)
            .unwrap();
        cfg.models.provider_mut(&id).unwrap().api_key = "first".into();
        cfg.models.speak_translate_ref = Some(format!("{id}::deepseek-flash"));
        let before = ActiveModels::capture(&cfg);
        cfg.models.provider_mut(&id).unwrap().api_key = "second".into();
        let rotated = before.saved(&cfg, None);
        let before = ActiveModels::capture(&cfg);
        cfg.models.provider_mut(&id).unwrap().name = "renamed".into();
        let renamed = before.saved(&cfg, None);
        let before = ActiveModels::capture(&cfg);
        cfg.models.remove_provider(&id).unwrap();
        let deleted = before.saved(&cfg, None);
        for (change, expected, key) in [
            (rotated, Reload, Some("second")),
            (renamed, Billing, Some("second")),
            (deleted, Reload, None),
        ] {
            change.dispatch(&s, &t);
            let SpeakCommand::UpdateModels {
                asr_change: Unchanged,
                mt_change,
                translate,
                ..
            } = sr.try_recv().unwrap()
            else {
                panic!("only Speak MT should change")
            };
            assert_eq!(mt_change, expected);
            assert_eq!(translate.as_ref().map(|m| m.api_key.as_str()), key);
            assert!(sr.is_empty() && tr.is_empty());
        }
    }

    #[test]
    fn pseudo_streaming_toggle_reloads_only_local_asr_slots() {
        let (s, mut sr) = unbounded_channel();
        let (t, mut tr) = unbounded_channel();

        // Cloud ASR slots should NOT reload when toggling local pseudo-streaming.
        let mut cfg = AppConfig::default();
        let before = ActiveModels::capture(&cfg);
        cfg.local_models.asr_pseudo_streaming = false;
        before.saved(&cfg, None).dispatch(&s, &t);
        assert!(sr.is_empty() && tr.is_empty());

        // Local ASR slots MUST reload and propagate the updated boolean.
        let local_spec = vrc_core::find_local_model_spec("sherpa-sensevoice-small-int8").unwrap();
        let local_provider = cfg.models.provider_mut(vrc_core::LOCAL_PROVIDER_ID).unwrap();
        local_provider.models.push(local_spec.to_model_config());
        let local_ref = format!("{}::{}", vrc_core::LOCAL_PROVIDER_ID, local_spec.id);
        cfg.models.speak_asr_ref = Some(local_ref.clone());
        cfg.models.translate_cascade_asr_ref = Some(local_ref);
        cfg.translate_provider.mode = TranslateMode::CascadeAsrMt;

        let before = ActiveModels::capture(&cfg);
        cfg.local_models.asr_pseudo_streaming = true;
        before.saved(&cfg, None).dispatch(&s, &t);

        assert!(matches!(
            sr.try_recv(),
            Ok(SpeakCommand::UpdateModels {
                asr_change: ModelChange::Reload,
                mt_change: ModelChange::Unchanged,
                local_asr_pseudo_streaming: true,
                ..
            })
        ));
        assert!(matches!(
            tr.try_recv(),
            Ok(TranslateCommand::UpdateModels {
                billing_only: false,
                local_asr_pseudo_streaming: true,
                ..
            })
        ));
    }

    #[test]
    fn audio_routes_shared_vad_and_only_the_selected_source() {
        let (s, mut sr) = unbounded_channel();
        let (t, mut tr) = unbounded_channel();
        let mut old = AudioConfig::default();
        let mut check = |next: &AudioConfig, mic, loopback| {
            let effect = SettingsChange::audio_saved(&old, next.clone()).dispatch(&s, &t);
            assert!(effect.delivered && effect.persist);
            assert_eq!(sr.try_recv().is_ok(), mic);
            assert_eq!(tr.try_recv().is_ok(), loopback);
            old = next.clone();
        };
        let mut next = AudioConfig::default();
        check(&next, false, false);
        next.microphone_device = "USB".into();
        check(&next, true, false);
        next.fallback_playback_device = "headset".into();
        check(&next, false, false);
        next.target_process_name = "player.exe".into();
        check(&next, false, true);
        next.translate_capture_mode = TranslateCaptureMode::PlaybackDevice;
        check(&next, false, true);
        next.target_process_name = "game.exe".into();
        check(&next, false, false);
        next.fallback_playback_device = "speakers".into();
        check(&next, false, true);
        next.vad_sensitivity = 0.75;
        check(&next, true, true);
    }

    #[test]
    fn one_closed_channel_does_not_suppress_the_other() {
        let (s, sr) = unbounded_channel();
        let (t, mut tr) = unbounded_channel();
        drop(sr);
        let old = AudioConfig::default();
        let mut audio = old.clone();
        audio.pre_roll_ms += 25;
        let effect = SettingsChange::audio_saved(&old, audio).dispatch(&s, &t);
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
