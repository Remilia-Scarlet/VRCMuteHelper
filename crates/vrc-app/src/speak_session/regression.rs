use super::tests::drain_sent;
use super::*;
use crate::settings_actions::ModelChange;

struct TestProvider;

#[async_trait::async_trait]
impl SpeechToTextProvider for TestProvider {
    async fn run_session(
        &self,
        _audio_rx: mpsc::Receiver<SttAudioInput>,
        events: mpsc::Sender<SttProviderEvent>,
        _cancel: watch::Receiver<bool>,
    ) -> Result<(), vrc_speech::SpeechError> {
        let _ = events
            .send(SttProviderEvent::TokenUsageDelta(SttTokenUsage {
                input_tokens: 42,
                output_tokens: 0,
            }))
            .await;
        Ok(())
    }
}

fn manager() -> (
    SpeakSessionManager,
    mpsc::UnboundedReceiver<SpeakUiUpdate>,
    mpsc::UnboundedReceiver<OscTaskMsg>,
) {
    let (_, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, osc_rx) = mpsc::unbounded_channel();
    let mut manager = SpeakSessionManager::new(
        AudioConfig::default(),
        SpeakProviderConfig::default(),
        144,
        true,
        Recognition::new(Arc::new(TestProvider), "test-model".into()),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );
    manager.capture.simulate(None);
    manager.translations.set_test_translator(None); // Keep regression tests focused on STT/outbox behavior.
    (manager, ui_rx, osc_rx)
}

fn confirm(mgr: &mut SpeakSessionManager, text: &str) {
    mgr.preview.transcript.set_final_exact(text.into());
    mgr.handle_send_text(text.into());
}

#[test]
fn auto_toggle_sends_editor_snapshot_once_and_rejects_late_voice() {
    let (mut mgr, _, mut osc) = manager();
    mgr.policy.auto_send = false;
    mgr.handle_set_manual_edit_mode(true, DesktopEditTranslateMode::AutoDebounce);
    mgr.handle_sync_manual_draft("旧内容".into(), false, false);
    mgr.recognition.simulate_finishing(7);
    for _ in 0..2 {
        mgr.handle_command(Some(SpeakCommand::EnableAutoSend("已上屏".into())));
    }
    assert!(mgr.policy.auto_send && mgr.manual.text().is_empty());
    mgr.handle_stt_event(
        0,
        7,
        SttProviderEvent::Transcript(vrc_speech::SttEvent {
            sentence_id: "1".into(),
            text: "迟到的文本".into(),
            is_final: true,
        }),
    );
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert_eq!(drain_sent(&mut osc, &mut history), ["已上屏"]);
    mgr.handle_command(Some(SpeakCommand::DisableAutoSend));
    mgr.handle_command(Some(SpeakCommand::EnableAutoSend("   ".into())));
    assert!(mgr.policy.auto_send && drain_sent(&mut osc, &mut history).is_empty());
}

#[test]
fn auto_toggle_reuses_translation_only_cache_and_preserves_failed_manual_text() {
    let (mut mgr, mut ui, mut osc) = manager();
    mgr.policy.auto_send = false;
    mgr.handle_set_manual_edit_mode(true, DesktopEditTranslateMode::AutoDebounce);
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.send_translation_only = true;
    });
    mgr.manual.replace("原文".into());
    mgr.manual.started(JobId(100));
    assert!(mgr.manual.apply(
        JobId(100),
        &[ChatboxUtterance::new("原文", &[("en", "cached".into())])]
    ));
    mgr.handle_command(Some(SpeakCommand::EnableAutoSend("原文".into())));
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert_eq!(drain_sent(&mut osc, &mut history), ["cached"]);
    mgr.handle_command(Some(SpeakCommand::DisableAutoSend));
    mgr.handle_command(Some(SpeakCommand::EnableAutoSend("没有译文".into())));
    assert!(drain_sent(&mut osc, &mut history).is_empty());
    assert!(
        std::iter::from_fn(|| ui.try_recv().ok())
            .any(|e| matches!(e,SpeakUiUpdate::RetryManualDraft{text,..} if text=="没有译文"))
    );
}

#[test]
fn late_manual_failure_while_auto_sending_waits_for_editor() {
    let (mut mgr, mut ui, mut osc) = manager();
    let id = mgr.translations.allocate();
    mgr.outbox.reserve(id, true, watch::channel(false).0);
    mgr.preview.transcript.set_final_exact("新语音".into());
    mgr.handle_translate_outcome(SpeakTranslateOutcome {
        generation: 0,
        job_id: id,
        group: vec![ChatboxUtterance::new("旧草稿", &[])],
        usage: vec![],
        purpose: TranslationPurpose::ConfirmedSend(RetryTarget::Editor),
        last_error: Some("offline".into()),
    });
    assert!(matches!(ui.try_recv(),Ok(SpeakUiUpdate::RetryManualDraft{text,..}) if text=="旧草稿"));
    assert!(mgr.preview.utterances.is_empty());
    assert_eq!(mgr.preview.transcript.full_text(), "新语音");
    assert!(osc.try_recv().is_err());
}

#[test]
fn retired_stream_cannot_send_or_latch_an_error_in_current_generation() {
    let (mut mgr, _, mut osc) = manager();
    mgr.recognition.simulate_finishing(1);
    mgr.handle_stt_event(0, 1, SttProviderEvent::Finished);
    mgr.handle_stt_event(
        0,
        1,
        SttProviderEvent::Transcript(vrc_speech::SttEvent {
            sentence_id: "s".into(),
            text: "已结束".into(),
            is_final: true,
        }),
    );
    mgr.handle_stt_event(
        0,
        1,
        SttProviderEvent::Error(vrc_speech::SpeechError::MissingApiKey),
    );
    assert!(!mgr.recognition.retry().is_fatal());
    assert!(osc.try_recv().is_err());
}

#[test]
fn language_refresh_keeps_sticky_error_and_cancelling_last_preview_restores_idle() {
    let (mut mgr, mut ui, _) = manager();
    mgr.policy.auto_send = false;
    mgr.handle_set_manual_edit_mode(true, DesktopEditTranslateMode::AutoDebounce);
    mgr.translations.error = Some("offline".into());
    mgr.handle_set_translate_targets(SpeakTranslateTargets {
        en: true,
        ..Default::default()
    });
    assert_eq!(mgr.translations.error.as_deref(), Some("offline"));
    mgr.translations.error = None;
    mgr.manual.replace("草稿".into());
    mgr.manual.started(JobId(7));
    mgr.translations.simulate_preview(
        mgr.generation,
        JobId(7),
        TranslationPurpose::ManualPreview,
        watch::channel(false).0,
    );
    mgr.emit_status("翻译中", 1, false);
    mgr.handle_set_translate_targets(Default::default());
    let statuses = std::iter::from_fn(|| ui.try_recv().ok())
        .filter_map(|event| match event {
            SpeakUiUpdate::Status { text, .. } => Some(text),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(statuses, ["翻译中", "待命"]);
}

#[tokio::test]
async fn mic_reset_rejects_late_audio_without_dropping_new_start() {
    let (mut mgr, _ui, _osc) = manager();
    mgr.capture.config.local_vad_enabled = false;
    mgr.capture.generation = 7;
    mgr.handle_capture_event(6, AudioEvent::SpeechStart);
    assert!(!mgr.recognition.speech_open() && mgr.recognition.active().is_none());
    mgr.handle_capture_event(7, AudioEvent::SpeechStart);
    mgr.handle_capture_event(6, AudioEvent::PcmFrame(vec![1; 256]));
    mgr.handle_capture_event(6, AudioEvent::SpeechEnd);
    assert!(mgr.recognition.speech_open());
    assert_eq!(mgr.recognition.active().unwrap().audio_tx.buffered_bytes(), 0);
    mgr.handle_capture_event(7, AudioEvent::PcmFrame(vec![2; 256]));
    assert_eq!(mgr.recognition.active().unwrap().audio_tx.buffered_bytes(), 512);
    mgr.handle_capture_event(7, AudioEvent::SpeechEnd);
    mgr.handle_capture_event(8, AudioEvent::SpeechStart);
    assert!(mgr.recognition.speech_open());
}

#[test]
fn retracted_interim_is_not_auto_sent_on_finish_or_mixed_with_the_next_session() {
    let (mut mgr, _, mut osc) = manager();
    let transcript = |text: &str, is_final| {
        SttProviderEvent::Transcript(vrc_speech::SttEvent {
            sentence_id: "dg_1".into(),
            text: text.into(),
            is_final,
        })
    };
    mgr.recognition.simulate_finishing(1);
    mgr.recognition.simulate_finishing(2);
    mgr.handle_stt_event(0, 1, transcript("噪声", false));
    mgr.handle_stt_event(0, 2, transcript("下一句", false));
    mgr.handle_stt_event(0, 1, transcript("", true));
    mgr.handle_stt_event(0, 1, SttProviderEvent::Finished);

    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert!(drain_sent(&mut osc, &mut history).is_empty());
    assert_eq!(mgr.preview.transcript.full_text(), "下一句");
    mgr.handle_stt_event(0, 2, SttProviderEvent::Finished);
    assert_eq!(drain_sent(&mut osc, &mut history), ["下一句"]);
}

#[test]
fn stale_manual_click_cannot_resend_auto_final_or_consume_the_next_draft() {
    let (mut mgr, _, mut osc) = manager();
    mgr.preview.transcript.set_final_exact("同一句".into());
    mgr.auto_send_committed_if_nonempty();
    mgr.preview.transcript.set_final_exact("下一句".into());
    mgr.handle_send_text("同一句".into());
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert_eq!(drain_sent(&mut osc, &mut history), ["同一句"]);
    assert_eq!(mgr.preview.transcript.full_text(), "下一句");
    mgr.handle_send_text("下一句".into());
    mgr.handle_send_text("下一句".into());
    assert_eq!(drain_sent(&mut osc, &mut history), ["同一句\n下一句"]);
}

#[test]
fn capped_partial_preserves_translation_source_but_limits_hud() {
    let (mut mgr, mut ui, _) = manager();
    mgr.policy.auto_send = false;
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.send_translation_only = false;
    });
    mgr.recognition.simulate_finishing(1);
    let source = "长".repeat(180);
    mgr.handle_stt_event(
        0,
        1,
        SttProviderEvent::Transcript(vrc_speech::SttEvent {
            sentence_id: "1".into(),
            text: source.clone(),
            is_final: false,
        }),
    );
    assert!(mgr.limit_reached);
    assert_eq!(mgr.preview.transcript.full_text(), source);
    let mut displayed = String::new();
    while let Ok(update) = ui.try_recv() {
        if let SpeakUiUpdate::Transcript { text, .. } = update {
            displayed = text;
        }
    }
    assert_eq!(displayed, "长".repeat(144));
}

#[tokio::test]
async fn stale_click_during_auto_translation_does_not_enqueue_a_second_job() {
    let (mut mgr, _, mut osc) = manager();
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
    });
    // The current-thread runtime never yields to the network task during this test.
    mgr.translations.set_test_translator(Some(
        DashScopeTextTranslator::new("http://127.0.0.1:0", "test".into(), "mock", "en").unwrap(),
    ));
    let job_id = mgr.translations.next_job();
    mgr.preview.transcript.set_final_exact("原文".into());
    mgr.auto_send_committed_if_nonempty();
    assert!(mgr.outbox.translating());
    mgr.handle_send_text("原文".into());
    assert_eq!(mgr.translations.next_job().0, job_id.0 + 1);
    mgr.handle_translate_outcome(SpeakTranslateOutcome {
        generation: mgr.generation,
        job_id,
        group: vec![ChatboxUtterance::new("原文", &[("en", "text".into())])],
        usage: vec![],
        purpose: TranslationPurpose::ConfirmedSend(RetryTarget::Speech(UtteranceId(0))),
        last_error: None,
    });
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert_eq!(drain_sent(&mut osc, &mut history).len(), 1);
}

#[test]
fn retry_only_translates_visible_sources_and_preserves_the_newest_sentence() {
    let targets = SpeakTranslateTargets {
        en: true,
        ..Default::default()
    };
    let drafts = ["已淘汰", "已翻译", "待翻译"].map(|orig| PreviewUtterance {
        id: UtteranceId(1),
        orig: orig.into(),
        translations: if orig == "待翻译" {
            vec![]
        } else {
            vec![("en", "x".repeat(80))]
        },
    });
    let mut group = visible_draft(&drafts, "", targets, 144, true);
    assert_eq!(format_grouped_orig_only(&group), "已翻译\n待翻译");
    assert!(chatbox::completed_translations(&group, 144).is_empty());
    group[1].translations.push(("en", "y".repeat(80)));
    assert_eq!(
        chatbox::completed_translations(&group, 144),
        [("en", "y".repeat(80))]
    );

    let long = [PreviewUtterance {
        id: UtteranceId(4),
        orig: "长".repeat(180),
        translations: vec![],
    }];
    assert_eq!(
        visible_draft(&long, "", targets, 144, false)[0].orig,
        long[0].orig
    );
    assert_eq!(
        compose_manual_preview_utterance(&long, "", targets, 144, false).0,
        "长".repeat(144)
    );
}

#[test]
fn failed_translations_restore_confirmation_order() {
    let (mut mgr, _, _) = manager();
    for _ in 0..2 {
        let id = mgr.translations.allocate();
        mgr.outbox.reserve(id, true, watch::channel(false).0);
    }
    mgr.finish_send(
        Some((JobId(2), RetryTarget::Speech(UtteranceId(2)))),
        "第二句",
        &[],
    );
    mgr.finish_send(
        Some((JobId(1), RetryTarget::Speech(UtteranceId(1)))),
        "第一句",
        &[],
    );
    assert_eq!(mgr.preview.utterances[0].orig, "第一句");
    assert_eq!(mgr.preview.utterances[1].orig, "第二句");
}

#[test]
fn reset_and_out_of_order_completion_do_not_hide_pending_translation() {
    let (mut mgr, mut ui, _) = manager();
    for id in (1..=2).map(JobId) {
        mgr.outbox.reserve(id, false, watch::channel(false).0);
    }
    mgr.handle_audio_event(AudioEvent::SpeechEnd);
    assert!(ui.try_recv().is_err());
    for id in [2, 1] {
        mgr.handle_translate_outcome(SpeakTranslateOutcome {
            generation: 0,
            job_id: JobId(id),
            group: vec![ChatboxUtterance::new("原文", &[("en", "text".into())])],
            usage: vec![],
            purpose: TranslationPurpose::ConfirmedSend(RetryTarget::Speech(UtteranceId(0))),
            last_error: None,
        });
        let SpeakUiUpdate::Status { text, .. } = ui.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(text, if id == 2 { "翻译中" } else { "待命" });
    }
}

#[test]
fn translation_only_never_falls_back_and_restores_draft() {
    for case in ["auto", "manual", "preview", "failed", "blank"] {
        let (mut mgr, mut ui, mut osc) = manager();
        mgr.update_policy(|cfg| {
            cfg.translate_en = true;
            cfg.send_translation_only = true;
        });
        match case {
            "auto" => {
                mgr.preview.transcript.set_final_exact("原文".into());
                mgr.auto_send_committed_if_nonempty();
            }
            "manual" => confirm(&mut mgr, "原文"),
            "preview" => {
                mgr.preview.utterances.push(PreviewUtterance {
                    id: UtteranceId(99),
                    orig: "原文".into(),
                    translations: vec![],
                });
                mgr.handle_send_text("原文".into());
            }
            _ => {
                let job_id = mgr.translations.allocate();
                mgr.outbox.reserve(job_id, true, watch::channel(false).0);
                mgr.handle_translate_outcome(SpeakTranslateOutcome {
                    generation: mgr.generation,
                    job_id,
                    group: vec![ChatboxUtterance::new(
                        "原文",
                        &if case == "blank" {
                            vec![("en", " ".into())]
                        } else {
                            vec![]
                        },
                    )],
                    usage: vec![],
                    purpose: TranslationPurpose::ConfirmedSend(RetryTarget::Speech(UtteranceId(0))),
                    last_error: None,
                });
            }
        }
        while let Ok(msg) = osc.try_recv() {
            assert!(!matches!(msg, OscTaskMsg::SendText(_)), "{case}");
        }
        let mut status = None;
        let mut draft = None;
        while let Ok(msg) = ui.try_recv() {
            match msg {
                SpeakUiUpdate::Status { level, .. } => status = Some(level),
                SpeakUiUpdate::Transcript { original_text, .. } => draft = Some(original_text),
                SpeakUiUpdate::ChatboxSent(_) => panic!("false success: {case}"),
                _ => {}
            }
        }
        assert_eq!(status, Some(3), "{case}");
        assert_eq!(draft.as_deref(), Some("原文"), "{case}");

        // No selected language: allow an explicit retry in original-only mode.
        mgr.handle_set_translate_targets(SpeakTranslateTargets::default());
        mgr.handle_send_text("原文".into());
        let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
        assert_eq!(drain_sent(&mut osc, &mut history), ["原文"], "{case}");
    }
}

#[test]
fn untranslated_draft_is_not_lost_when_another_sentence_succeeded() {
    let (mut mgr, _, mut osc) = manager();
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.send_translation_only = true;
    });
    mgr.preview.utterances = vec![
        PreviewUtterance {
            id: UtteranceId(1),
            orig: "失败".into(),
            translations: vec![],
        },
        PreviewUtterance {
            id: UtteranceId(2),
            orig: "成功".into(),
            translations: vec![("en", "success".into())],
        },
    ];
    mgr.handle_send_text("success\n失败\n成功".into());
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert!(drain_sent(&mut osc, &mut history).is_empty());
    assert_eq!(mgr.preview.utterances[0].orig, "失败");
    assert_eq!(mgr.preview.utterances[1].translations[0].1, "success");
}

#[test]
fn entering_translation_only_revokes_queued_originals_and_history() {
    for targets_first in [true, false] {
        let (mut mgr, _, mut osc) = manager();
        let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
        mgr.update_policy(|cfg| {
            cfg.translate_en = targets_first;
            cfg.send_translation_only = !targets_first;
        });
        mgr.finish_send(None, "旧原文", &[("en", "old".into())]);
        assert_eq!(drain_sent(&mut osc, &mut history), ["old\n旧原文"]);
        mgr.finish_send(None, "尚未发送", &[]);
        mgr.update_policy(|cfg| {
            cfg.send_translation_only = true;
            cfg.translate_en = true;
        });
        mgr.finish_send(None, "新原文", &[("en", "new".into())]);
        assert_eq!(drain_sent(&mut osc, &mut history), ["new"]);
    }
}

#[test]
fn failed_write_does_not_replace_last_successful_utterance() {
    let (mut mgr, _, mut osc) = manager();
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    mgr.finish_send(None, "first", &[]);
    assert_eq!(drain_sent(&mut osc, &mut history), ["first"]);
    mgr.finish_send(None, "failed", &[]);
    let OscTaskMsg::SendText(failed) = osc.try_recv().unwrap() else {
        panic!()
    };
    assert!(failed.write_to(&mut history, |_| Err(())).is_err());
    mgr.finish_send(None, "last", &[]);
    assert_eq!(drain_sent(&mut osc, &mut history), ["first\nlast"]);
}

#[test]
fn reverse_translation_completion_preserves_confirmation_order_and_privacy() {
    let (mut mgr, _, mut osc) = manager();
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    for id in (1..=2).map(JobId) {
        mgr.outbox.reserve(id, true, watch::channel(false).0);
    }
    confirm(&mut mgr, "third");
    for id in [2, 1] {
        assert!(drain_sent(&mut osc, &mut history).is_empty());
        mgr.handle_translate_outcome(SpeakTranslateOutcome {
            generation: 0,
            job_id: JobId(id),
            group: vec![ChatboxUtterance::new("原文", &[("en", id.to_string())])],
            usage: Vec::new(),
            purpose: TranslationPurpose::ConfirmedSend(RetryTarget::Speech(UtteranceId(0))),
            last_error: None,
        });
    }
    assert_eq!(
        drain_sent(&mut osc, &mut history),
        ["1", "1\n2", "2\nthird"]
    );
}

#[test]
fn failed_auto_translation_does_not_consume_new_partial_or_join_next_auto_send() {
    let (mut mgr, _, mut osc) = manager();
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.send_translation_only = true;
    });
    mgr.preview.transcript.apply_session_event(
        2,
        vrc_speech::SttEvent {
            sentence_id: "2".into(),
            text: "第二句".into(),
            is_final: false,
        },
    );
    let job_id = mgr.translations.allocate();
    mgr.outbox.reserve(job_id, true, watch::channel(false).0);
    mgr.handle_translate_outcome(SpeakTranslateOutcome {
        generation: 0,
        job_id,
        group: vec![ChatboxUtterance::new("失败草稿", &[])],
        usage: Vec::new(),
        purpose: TranslationPurpose::ConfirmedSend(RetryTarget::Speech(UtteranceId(0))),
        last_error: None,
    });
    assert_eq!(mgr.preview.transcript.full_text(), "第二句");
    mgr.handle_set_translate_targets(SpeakTranslateTargets::default());
    mgr.recognition.simulate_finishing(2);
    mgr.handle_stt_event(0, 2, SttProviderEvent::Finished);
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert_eq!(drain_sent(&mut osc, &mut history), ["第二句"]);
    assert_eq!(mgr.preview.utterances[0].orig, "失败草稿");
}

#[test]
fn manual_confirmation_is_not_a_udp_success() {
    let (mut mgr, mut ui, _osc) = manager();
    confirm(&mut mgr, "确认");
    while let Ok(msg) = ui.try_recv() {
        assert!(!matches!(msg, SpeakUiUpdate::ChatboxSent(_)));
    }
}

#[tokio::test]
async fn clear_or_close_cancels_cooldown_and_forgets_history() {
    for close in [false, true] {
        let (mut mgr, mut ui, osc) = manager();
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let cfg = vrc_core::OscConfig {
            port: socket.local_addr().unwrap().port(),
            min_send_interval_ms: 100,
            send_typing_indicator: false,
            ..Default::default()
        };
        let sender = tokio::spawn(osc_sender::run_osc_sender(cfg, osc, mgr.ui_tx.clone(), None));
        confirm(&mut mgr, "first");
        confirm(&mut mgr, "cancel");
        confirm(&mut mgr, "also cancel");
        let mut buf = [0; 1024];
        let recv = tokio::time::timeout(Duration::from_secs(2), socket.recv(&mut buf));
        let len = recv.await.unwrap().unwrap();
        assert_eq!(
            &buf[..len],
            vrc_core::osc::encode_chatbox_input("first", true).unwrap()
        );
        if close {
            mgr.handle_stop_listening();
            confirm(&mut mgr, "while closed");
            // Simulate reopening without accessing the system microphone.
            mgr.capture.simulate(None);
        } else {
            mgr.handle_clear();
        }
        confirm(&mut mgr, "after");
        let recv = tokio::time::timeout(Duration::from_secs(2), socket.recv(&mut buf));
        let len = recv.await.unwrap().unwrap();
        assert_eq!(
            &buf[..len],
            vrc_core::osc::encode_chatbox_input("after", true).unwrap()
        );
        let mut sent = vec![];
        while let Ok(msg) = ui.try_recv() {
            if let SpeakUiUpdate::ChatboxSent(text) = msg {
                sent.push(text);
            }
        }
        assert_eq!(sent, ["first", "after"]);
        drop(mgr);
        sender.await.unwrap();
    }
}

#[tokio::test]
async fn mic_disconnect_survives_speech_end_and_late_stt_finish() {
    for delivered_error in [true, false] {
        let (mut mgr, mut ui, _) = manager();
        mgr.handle_audio_event(AudioEvent::SpeechStart);
        let id = mgr.recognition.active().unwrap().session_id;
        while ui.try_recv().is_ok() {}
        if delivered_error {
            mgr.handle_audio_event(AudioEvent::DeviceError("unplugged".into()));
            mgr.handle_audio_event(AudioEvent::SpeechEnd);
        }
        mgr.handle_mic_disconnect();
        mgr.handle_stt_event(0, id, SttProviderEvent::Finished);
        assert!(!mgr.recognition.speech_open() && mgr.recognition.active().is_none());
        assert!(mgr.recognition.retry().deadline().is_none());
        let mut saw_error = false;
        while let Ok(msg) = ui.try_recv() {
            if let SpeakUiUpdate::Status {
                text,
                level,
                vad_active,
                ..
            } = msg
            {
                assert_eq!(text, "麦克风异常");
                assert_eq!(level, 3);
                assert!(!vad_active);
                saw_error = true;
            }
        }
        assert!(saw_error);
    }
}

#[tokio::test]
async fn early_finish_in_bypass_retries_but_normal_finish_does_not() {
    let (mut mgr, _, _) = manager();
    mgr.capture.config.local_vad_enabled = false;
    mgr.handle_audio_event(AudioEvent::SpeechStart);
    let first = mgr.recognition.active().unwrap().session_id;
    mgr.handle_stt_event(0, first, SttProviderEvent::Finished);
    assert!(mgr.recognition.speech_open() && mgr.recognition.active().is_none());
    assert_eq!(mgr.recognition.retry().attempts(), 1);
    mgr.handle_audio_event(AudioEvent::PcmFrame(vec![0; 256]));
    assert!(mgr.recognition.active().is_none());
    assert!(mgr.recognition.take_retry());
    mgr.spawn_stt_session();
    let second = mgr.recognition.active().unwrap().session_id;
    mgr.handle_stt_event(0, first, SttProviderEvent::Finished);
    assert_eq!(mgr.recognition.active().unwrap().session_id, second);
    mgr.handle_audio_event(AudioEvent::SpeechEnd);
    mgr.handle_stt_event(0, second, SttProviderEvent::Finished);
    assert!(mgr.recognition.retry().deadline().is_none());
}

#[tokio::test]
async fn bypass_recovers_retry_budget_only_after_real_progress() {
    let (mut mgr, _, _) = manager();
    mgr.capture.config.local_vad_enabled = false;
    mgr.handle_audio_event(AudioEvent::SpeechStart);
    for iteration in 0..6 {
        let id = mgr.recognition.active().unwrap().session_id;
        mgr.handle_stt_event(0, id, SttProviderEvent::Connected);
        if iteration > 0 {
            assert_eq!(mgr.recognition.retry().attempts(), 1);
        }
        mgr.handle_stt_event(
            0,
            id,
            SttProviderEvent::Transcript(vrc_speech::SttEvent {
                sentence_id: "1".into(),
                text: "已恢复".into(),
                is_final: true,
            }),
        );
        mgr.handle_stt_event(
            0,
            id,
            SttProviderEvent::Error(vrc_speech::SpeechError::Connection("offline".into())),
        );
        assert!(mgr.recognition.take_retry());
        mgr.spawn_stt_session();
    }
}

#[tokio::test]
async fn bypass_silence_only_resets_backoff_after_a_stable_connection() {
    for (seconds, should_retry) in [(1, false), (31, true)] {
        let (mut mgr, _, _) = manager();
        mgr.capture.config.local_vad_enabled = false;
        mgr.handle_audio_event(AudioEvent::SpeechStart);
        for _ in 0..MAX_RECONNECT_ATTEMPTS {
            let current = mgr.recognition.active().unwrap().session_id;
            mgr.handle_stt_event(0, current, SttProviderEvent::Finished);
            assert!(mgr.recognition.take_retry());
            mgr.spawn_stt_session();
        }
        let id = mgr.recognition.active().unwrap().session_id;
        mgr.recognition
            .simulate_connected_since(Instant::now() - Duration::from_secs(seconds));
        mgr.handle_stt_event(0, id, SttProviderEvent::Finished);
        assert_eq!(mgr.recognition.retry().deadline().is_some(), should_retry);
    }
}

#[tokio::test]
async fn pcm_and_handshakes_cannot_bypass_four_retries() {
    let (mut mgr, _, _) = manager();
    mgr.handle_audio_event(AudioEvent::SpeechStart);
    for attempt in 0..=4 {
        let id = mgr.recognition.active().unwrap().session_id;
        mgr.handle_stt_event(0, id, SttProviderEvent::Connected);
        let now = Instant::now();
        mgr.handle_stt_event(
            0,
            id,
            SttProviderEvent::Error(vrc_speech::SpeechError::Connection("offline".into())),
        );
        mgr.handle_audio_event(AudioEvent::PcmFrame(vec![0; 256]));
        assert!(mgr.recognition.active().is_none());
        if attempt < 4 {
            let deadline = mgr.recognition.retry().deadline().unwrap();
            assert!(mgr.recognition.take_retry());
            assert!(deadline >= now + Duration::from_secs(1 << attempt));
            mgr.spawn_stt_session(); // Simulate firing of the reconnect timer.
        }
    }
    assert!(mgr.recognition.retry().deadline().is_none());
    mgr.handle_audio_event(AudioEvent::SpeechEnd);
    mgr.handle_audio_event(AudioEvent::SpeechStart);
    assert!(mgr.recognition.active().is_some());
    assert_eq!(mgr.recognition.retry().attempts(), 0);
}

#[test]
fn speak_emits_in_memory_totals_when_usage_cannot_be_read() {
    let (mut mgr, mut ui, _) = manager();
    // A directory is not a readable usage file. No disk writes should be attempted.
    mgr.usage.store = Some(SharedUsageStore::open(std::env::temp_dir()));
    mgr.usage.record_token_usage_for_model(
        SttTokenUsage {
            input_tokens: 3,
            output_tokens: 1,
        },
        "mock",
    );
    let SpeakUiUpdate::UsageUpdated(snap) = ui.try_recv().unwrap() else {
        panic!("missing usage update");
    };
    assert_eq!(snap.session_tokens, 4);
    assert!(snap.unsaved);
}

#[test]
fn usage_throttle_never_hides_failure_or_recovery() {
    let (mut mgr, mut ui, _) = manager();
    for (revision, unsaved) in [(1, false), (2, true), (3, false)] {
        mgr.usage.emit_usage(
            UsageSnapshot {
                revision,
                unsaved,
                ..Default::default()
            },
            false,
        );
        let SpeakUiUpdate::UsageUpdated(snap) = ui.try_recv().unwrap() else {
            panic!("missing state change");
        };
        assert_eq!((snap.revision, snap.unsaved), (revision, unsaved));
    }
}

#[test]
fn desktop_confirmation_uses_editor_snapshot_and_restores_only_failed_text() {
    let (mut mgr, mut ui, mut osc) = manager();
    mgr.policy.auto_send = false;
    mgr.handle_set_manual_edit_mode(true, DesktopEditTranslateMode::AutoDebounce);
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.send_translation_only = true;
    });
    mgr.manual.replace("旧草稿".into());
    mgr.manual.started(JobId(99));
    assert!(mgr.manual.apply(
        JobId(99),
        &[ChatboxUtterance::new("旧草稿", &[("en", "old".into())])]
    ));
    mgr.handle_send_manual_draft("最后一次编辑".into());
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert!(drain_sent(&mut osc, &mut history).is_empty());
    let mut retry = None;
    while let Ok(msg) = ui.try_recv() {
        if let SpeakUiUpdate::RetryManualDraft { text, .. } = msg {
            retry = Some(text);
        }
    }
    assert_eq!(retry.as_deref(), Some("最后一次编辑"));
    mgr.handle_set_translate_targets(SpeakTranslateTargets::default());
    mgr.handle_send_manual_draft(retry.unwrap());
    assert_eq!(drain_sent(&mut osc, &mut history), ["最后一次编辑"]);
}

#[test]
fn editing_cancels_preview_but_preserves_confirmed_translation() {
    let (mut mgr, _, mut osc) = manager();
    mgr.policy.auto_send = false;
    mgr.handle_set_manual_edit_mode(true, DesktopEditTranslateMode::AutoDebounce);
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.send_translation_only = true;
    });
    let (confirmed, confirmed_rx) = watch::channel(false);
    let (preview, preview_rx) = watch::channel(false);
    mgr.outbox.reserve(JobId(1), true, confirmed);
    mgr.translations.simulate_preview(
        mgr.generation,
        JobId(2),
        TranslationPurpose::ManualPreview,
        preview,
    );
    mgr.manual.started(JobId(2));
    mgr.handle_sync_manual_draft("新内容".into(), false, true);
    assert!(*preview_rx.borrow());
    assert!(!*confirmed_rx.borrow());
    for (job_id, confirmed) in [(JobId(2), false), (JobId(1), true)] {
        mgr.handle_translate_outcome(SpeakTranslateOutcome {
            generation: mgr.generation,
            job_id,
            group: vec![ChatboxUtterance::new("旧内容", &[("en", "old".into())])],
            usage: vec![],
            purpose: if confirmed {
                TranslationPurpose::ConfirmedSend(RetryTarget::Speech(UtteranceId(0)))
            } else {
                TranslationPurpose::ManualPreview
            },
            last_error: None,
        });
    }
    assert!(
        mgr.manual
            .confirmation(mgr.manual.text(), &mgr.policy)
            .translations
            .is_empty()
    );
    assert_eq!(mgr.manual.text(), "新内容");
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert_eq!(drain_sent(&mut osc, &mut history), ["old"]);
}

#[test]
fn failed_batch_preserves_completed_lines_for_retry() {
    let (mut mgr, _, mut osc) = manager();
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.send_translation_only = true;
    });
    mgr.outbox.reserve(JobId(1), true, watch::channel(false).0);
    mgr.handle_translate_outcome(SpeakTranslateOutcome {
        generation: mgr.generation,
        job_id: JobId(1),
        group: vec![
            ChatboxUtterance::new("第一句", &[("en", "first".into())]),
            ChatboxUtterance::new("第二句", &[]),
        ],
        usage: vec![],
        purpose: TranslationPurpose::ConfirmedSend(RetryTarget::Speech(UtteranceId(0))),
        last_error: None,
    });
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert!(drain_sent(&mut osc, &mut history).is_empty());
    assert_eq!(mgr.preview.utterances[0].translations[0].1, "first");
    mgr.preview.utterances[1]
        .translations
        .push(("en", "second".into()));
    mgr.handle_send_text("first\nsecond\n第一句\n第二句".into());
    assert_eq!(drain_sent(&mut osc, &mut history), ["first\nsecond"]);
}

#[tokio::test]
async fn asr_change_retires_old_stream_but_accepts_pending_draft_translation() {
    let (mut mgr, _, _) = manager();
    mgr.policy.auto_send = false;
    mgr.policy.manual_edit_mode = true;
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.send_translation_only = true;
    });
    mgr.handle_audio_event(AudioEvent::SpeechStart);
    let stream = mgr.recognition.active().unwrap();
    let session_id = stream.session_id;
    let cancelled = stream.cancel_tx.subscribe();
    let generation = mgr.generation;
    mgr.manual.replace("你好".into());
    let job_id = mgr.translations.allocate();
    mgr.manual.started(job_id);
    let (tx, preview_cancelled) = watch::channel(false);
    mgr.translations
        .simulate_preview(generation, job_id, TranslationPurpose::ManualPreview, tx);
    mgr.handle_command(Some(SpeakCommand::UpdateModels {
        speak: Default::default(),
        asr_change: ModelChange::Reload,
        mt_change: ModelChange::Unchanged,
        asr: None,
        translate: None,
    }));
    assert!(*cancelled.borrow() && !*preview_cancelled.borrow());
    assert!(mgr.generation > generation);
    assert!(mgr.policy.translation_only());
    mgr.handle_stt_event(
        generation,
        session_id,
        SttProviderEvent::Error(vrc_speech::SpeechError::MissingApiKey),
    );
    assert!(!mgr.recognition.retry().is_fatal());
    mgr.handle_translate_outcome(SpeakTranslateOutcome {
        generation,
        job_id,
        purpose: TranslationPurpose::ManualPreview,
        group: vec![ChatboxUtterance::new("你好", &[("en", "hello".into())])],
        usage: vec![],
        last_error: None,
    });
    assert_eq!(
        mgr.manual.confirmation("你好", &mgr.policy).translations,
        [("en", "hello".to_string())]
    );
}

#[tokio::test]
async fn late_usage_is_billed_to_session_start_model() {
    let (mut mgr, _, _) = manager();
    let path = std::env::temp_dir().join(format!("speak-late-usage-{}.json", std::process::id()));
    let store = SharedUsageStore::open(path.clone());
    mgr.usage.store = Some(store.clone());
    mgr.recognition
        .replace_provider(Arc::new(TestProvider), "old-model".into());
    mgr.spawn_stt_session();
    mgr.handle_command(Some(SpeakCommand::UpdateModels {
        asr_change: ModelChange::Reload,
        mt_change: ModelChange::Unchanged,
        speak: Default::default(),
        asr: None,
        translate: None,
    }));
    let event = mgr.recognition.events.recv().await.unwrap();
    mgr.handle_session_event(event);
    let snapshot = store.snapshot();
    let _ = std::fs::remove_file(path);
    assert_eq!(snapshot.session_by_model["old-model"].total_tokens(), 42);
}

#[test]
fn translation_failed_clears_on_config_reload_empty_draft_and_policy_change() {
    // 1. Hot-reloading provider config (e.g. updating API key/model) should clear the sticky error.
    let (mut mgr, mut ui, _) = manager();
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.send_translation_only = true;
    });
    confirm(&mut mgr, "原文");
    assert!(mgr.translations.error.is_some());
    while ui.try_recv().is_ok() {}

    mgr.handle_command(Some(SpeakCommand::UpdateModels {
        asr_change: ModelChange::Unchanged,
        mt_change: ModelChange::Reload,
        asr: None,
        translate: None,
        speak: SpeakProviderConfig {
            api_key: "sk-new".into(),
            translate_en: true,
            send_translation_only: true,
            ..Default::default()
        },
    }));
    assert!(
        mgr.translations.error.is_none(),
        "provider config reload must clear translation_failed"
    );

    // 2. Deleting the entire desktop manual draft should clear translation_failed.
    let (mut mgr, _, _) = manager();
    mgr.policy.auto_send = false;
    mgr.policy.manual_edit_mode = true;
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.send_translation_only = true;
    });
    mgr.translations.error = Some("failed".into());
    mgr.handle_sync_manual_draft(String::new(), false, false);
    assert!(
        mgr.translations.error.is_none(),
        "emptying the manual draft must clear translation_failed"
    );

    // 3. Disabling all target languages should clear translation_failed.
    let (mut mgr, _, _) = manager();
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.send_translation_only = true;
    });
    mgr.translations.error = Some("failed".into());
    mgr.handle_set_translate_targets(SpeakTranslateTargets::default());
    assert!(
        mgr.translations.error.is_none(),
        "disabling all target languages must clear translation_failed"
    );
}

#[tokio::test]
async fn confirm_group_translates_untranslated_tail_sentence_when_earlier_sentence_cached() {
    let (mut mgr, _, _) = manager();
    mgr.policy.auto_send = false;
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.send_translation_only = false;
    });
    mgr.translations.set_test_translator(Some(
        DashScopeTextTranslator::new("http://127.0.0.1:0", "test".into(), "mock", "en").unwrap(),
    ));
    mgr.preview.utterances.push(PreviewUtterance {
        id: UtteranceId(1),
        orig: "第一句".into(),
        translations: vec![("en", "first".into())],
    });
    mgr.preview.utterances.push(PreviewUtterance {
        id: UtteranceId(2),
        orig: "第二句".into(),
        translations: vec![],
    });

    mgr.handle_send_text("第一句\n第二句".into());
    assert!(
        mgr.outbox.translating(),
        "confirm_group skipped translating the second sentence because the first already had a translation"
    );
}

#[tokio::test]
async fn confirm_group_translates_newly_enabled_target_language_before_sending() {
    let (mut mgr, _, _) = manager();
    mgr.policy.auto_send = false;
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.translate_ja = true;
        cfg.send_translation_only = true;
    });
    mgr.translations.set_test_translator(Some(
        DashScopeTextTranslator::new("http://127.0.0.1:0", "test".into(), "mock", "en").unwrap(),
    ));
    mgr.preview.utterances.push(PreviewUtterance {
        id: UtteranceId(1),
        orig: "你好".into(),
        translations: vec![("en", "hello".into())],
    });

    mgr.handle_send_text("你好".into());
    assert!(
        mgr.outbox.translating(),
        "confirm_group must translate newly enabled missing language (ja) before sending"
    );
}

/// Bug #8 (a): Switching from manual mode to `auto_send = true` after hitting the
/// character cap must clear `limit_reached` so subsequent speech is recognized.
#[tokio::test]
async fn switching_to_auto_send_clears_manual_limit_reached_and_resumes_speech() {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, _osc_rx) = mpsc::unbounded_channel();
    let (audio_tx, audio_rx) = mpsc::channel(8);

    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        SpeakProviderConfig::default(),
        144,
        false,
        Recognition::new(Arc::new(TestProvider), "test-model".into()),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );
    mgr.policy.manual_edit_mode = true;
    mgr.translations.set_test_translator(None);
    mgr.capture.simulate(Some(audio_rx));

    let task = tokio::spawn(mgr.run());

    cmd_tx
        .send(SpeakCommand::SetManualLimitReached(true))
        .unwrap();
    cmd_tx
        .send(SpeakCommand::EnableAutoSend(String::new()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    // Drain prior UI updates ("字数已满" etc.) before sending a fresh SpeechStart.
    while ui_rx.try_recv().is_ok() {}

    audio_tx.send((0, AudioEvent::SpeechStart)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    cmd_tx.send(SpeakCommand::Shutdown).unwrap();
    task.await.unwrap();

    let mut resumed = false;
    while let Ok(ev) = ui_rx.try_recv() {
        if let SpeakUiUpdate::Status {
            text, vad_active, ..
        } = ev
        {
            if vad_active || text == "连接中" || text == "识别中" {
                resumed = true;
            }
        }
    }
    assert!(
        resumed,
        "EnableAutoSend must clear limit_reached so new SpeechStart resumes recognition"
    );
}

/// Bug #8 (b): Enabling `send_translation_only` after hitting the source character cap
/// must immediately clear `limit_reached` and allow new speech without requiring an edit.
#[tokio::test]
async fn enabling_send_translation_only_clears_limit_reached_immediately() {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, _osc_rx) = mpsc::unbounded_channel();
    let (audio_tx, audio_rx) = mpsc::channel(8);

    let speak_cfg = SpeakProviderConfig {
        translate_en: true,
        send_translation_only: false,
        ..Default::default()
    };
    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        speak_cfg,
        144,
        false,
        Recognition::new(Arc::new(TestProvider), "test-model".into()),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );
    mgr.policy.manual_edit_mode = true;
    mgr.translations.set_test_translator(None);
    mgr.capture.simulate(Some(audio_rx));

    let task = tokio::spawn(mgr.run());

    cmd_tx
        .send(SpeakCommand::SetManualLimitReached(true))
        .unwrap();
    cmd_tx
        .send(SpeakCommand::SetSendTranslationOnly(true))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    while ui_rx.try_recv().is_ok() {}

    audio_tx.send((0, AudioEvent::SpeechStart)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    cmd_tx.send(SpeakCommand::Shutdown).unwrap();
    task.await.unwrap();

    let mut resumed = false;
    while let Ok(ev) = ui_rx.try_recv() {
        if let SpeakUiUpdate::Status {
            text, vad_active, ..
        } = ev
        {
            if vad_active || text == "连接中" || text == "识别中" {
                resumed = true;
            }
        }
    }
    assert!(
        resumed,
        "SetSendTranslationOnly(true) must clear limit_reached so new SpeechStart resumes recognition"
    );
}

/// Bug #8 (c): In hands-free `auto_send` mode, a long non-final partial reaching `max_chars`
/// must not leave recognition permanently latched at `limit_reached` without sending.
#[test]
fn auto_send_long_partial_reaching_cap_does_not_permanently_lock_recognition() {
    let (mut mgr, _, mut osc) = manager();
    mgr.policy.auto_send = true;
    mgr.policy.max_chars = 20;

    mgr.recognition.simulate_finishing(1);
    let long_partial = "这是一段超过二十个字符上限的连续自动发送语音识别中间结果测试文本";
    mgr.handle_stt_event(
        mgr.generation,
        1,
        SttProviderEvent::Transcript(vrc_speech::SttEvent {
            sentence_id: "s1".into(),
            text: long_partial.into(),
            is_final: false,
        }),
    );

    let mut history = ChatboxHistoryMerger::new(20, CHATBOX_PREV_RETENTION);
    let sent = drain_sent(&mut osc, &mut history);
    assert!(
        !mgr.limit_reached,
        "auto_send mode must not stay permanently locked on limit_reached after a capped partial"
    );
    assert!(
        !sent.is_empty(),
        "auto_send mode should flush the capped utterance instead of stalling unsent"
    );
}

#[tokio::test]
async fn active_stt_error_clears_residual_partial_and_bypass_fatal_stops_typing() {
    let (mut mgr, _ui_rx, mut osc) = manager();
    mgr.capture.config.local_vad_enabled = false;
    mgr.handle_audio_event(AudioEvent::SpeechStart);
    let sid = mgr.recognition.active().unwrap().session_id;
    mgr.handle_stt_event(
        mgr.generation,
        sid,
        SttProviderEvent::Transcript(vrc_speech::SttEvent {
            sentence_id: "1".into(),
            text: "半截识别词".into(),
            is_final: false,
        }),
    );
    assert!(mgr.preview.transcript.full_text().contains("半截识别词"));

    // Fatal error in bypass mode must clear the stranded partial AND turn off /chatbox/typing.
    mgr.handle_stt_event(
        mgr.generation,
        sid,
        SttProviderEvent::Error(vrc_speech::SpeechError::AuthFailed {
            code: "401".into(),
            message: "bad key".into(),
        }),
    );
    assert!(
        mgr.preview.transcript.full_text().is_empty(),
        "failed active STT session must not leave stranded partial in preview"
    );
    assert!(!mgr.recognition.speech_open());
    let mut saw_typing_false = false;
    while let Ok(msg) = osc.try_recv() {
        if matches!(msg, OscTaskMsg::Typing(false)) {
            saw_typing_false = true;
        }
    }
    assert!(
        saw_typing_false,
        "fatal STT error in bypass mode must emit Typing(false) to clear VRChat indicator"
    );
}

#[test]
fn hot_swapping_translate_model_invalidates_stale_cached_translations() {
    let (mut mgr, _, _) = manager();
    let mut registry = vrc_core::ModelRegistry::default();
    registry.bailian_mut().unwrap().api_key = "test-key".into();
    let mut model = registry.active_speak_translate().unwrap();
    mgr.handle_command(Some(SpeakCommand::UpdateModels {
        asr_change: ModelChange::Reload,
        mt_change: ModelChange::Reload,
        speak: Default::default(),
        asr: registry.active_speak_asr(),
        translate: Some(model.clone()),
    }));
    mgr.policy.auto_send = false;
    mgr.handle_set_manual_edit_mode(true, DesktopEditTranslateMode::OnSendOnly);
    mgr.handle_set_translate_targets(SpeakTranslateTargets {
        en: true,
        ja: false,
        ko: false,
    });
    mgr.manual.replace("你好".into());
    mgr.manual.started(JobId(99));
    assert!(mgr.manual.apply(
        JobId(99),
        &[ChatboxUtterance::new(
            "你好",
            &[("en", "Old model hello".into())]
        )]
    ));
    mgr.preview.utterances.push(PreviewUtterance {
        id: UtteranceId(1),
        orig: "你好".into(),
        translations: vec![("en", "Old model hello".into())],
    });

    let cfg = mgr.policy.config().clone();
    let (cancel, cancelled) = watch::channel(false);
    mgr.translations.simulate_preview(
        mgr.generation,
        JobId(100),
        TranslationPurpose::ManualPreview,
        cancel,
    );
    mgr.recognition.begin_speech();
    mgr.recognition.simulate_finishing(88);
    mgr.handle_set_draft_typing(true);
    let typing = mgr.draft_typing_deadline;
    let generation = mgr.generation;
    model.endpoint_url = "https://example.invalid/v1/chat/completions".into();
    mgr.handle_command(Some(SpeakCommand::UpdateModels {
        asr_change: ModelChange::Unchanged,
        mt_change: ModelChange::Reload,
        speak: cfg,
        asr: registry.active_speak_asr(),
        translate: Some(model),
    }));
    assert!(*cancelled.borrow());
    assert_eq!(mgr.generation, generation);
    assert!(mgr.recognition.speech_open());
    assert_eq!(mgr.draft_typing_deadline, typing);
    assert_eq!(
        mgr.recognition
            .observe(88, &SttProviderEvent::Finished, false),
        recognition::SessionRole::Finishing
    );
    assert!(
        matches!(mgr.manual.render(&mgr.policy,mgr.generation,String::new()),SpeakUiUpdate::ManualTranslationPreview{translation_text,..} if translation_text.is_empty())
    );
    assert!(
        mgr.manual
            .confirmation(mgr.manual.text(), &mgr.policy)
            .translations
            .is_empty()
    );
    assert!(mgr.manual.dirty());
    assert!(mgr.preview.utterances[0].translations.is_empty());
}

#[test]
fn multiline_multilang_chatbox_truncation_preserves_language_labels() {
    let mut merger = ChatboxHistoryMerger::new(30, CHATBOX_PREV_RETENTION);
    let now = Instant::now();
    // EN translation itself has an internal newline, followed by JA translation, exceeding 30 chars total.
    let first = merger
        .compose_with_translations_at(
            "原文很长会被丢弃",
            &[
                ("en", "Line one\nLine two".to_string()),
                ("ja", "これは日本語の長い翻訳文です".to_string()),
            ],
            now,
        )
        .unwrap();
    assert!(first.chars().count() <= 30);
    // Next sentence in JA must merge under JA, not get misaligned with EN's second line.
    let second = merger
        .compose_with_translations_at("第二句", &[("ja", "次".to_string())], now)
        .unwrap();
    assert!(
        second.contains("Line one\nLine two") || second.contains("次"),
        "expected coherent merged text, got: {second:?}"
    );
    // Verify the first rendered output preserved both EN lines intact and started JA cleanly.
    assert!(
        first.starts_with("Line one\nLine two\nこれは"),
        "expected EN multiline + JA prefix, got: {first:?}"
    );
}

#[tokio::test]
async fn rapidly_enabling_multiple_languages_keeps_distinct_job_cancel_handles() {
    let (mut mgr, _, _) = manager();
    mgr.policy.auto_send = false;
    mgr.policy.manual_edit_mode = false;
    mgr.update_policy(|cfg| cfg.api_key = "test-key".into());
    mgr.translations
        .set_test_translator(DashScopeTextTranslator::from_speak_config(mgr.policy.config()).ok());
    mgr.preview.utterances.push(PreviewUtterance {
        id: UtteranceId(10),
        orig: "你好世界".into(),
        translations: Vec::new(),
    });

    // Rapidly enable EN, then JA on the same preview utterance before EN completes.
    mgr.handle_set_translate_targets(SpeakTranslateTargets {
        en: true,
        ja: false,
        ko: false,
    });
    mgr.handle_set_translate_targets(SpeakTranslateTargets {
        en: true,
        ja: true,
        ko: false,
    });

    assert_eq!(mgr.translations.pending().len(), 2);
    assert_eq!(mgr.translations.pending()[0].1, ["en"]);
    assert_eq!(mgr.translations.pending()[1].1, ["ja"]);
    let first_job = mgr.translations.pending()[0].0;
    let second_job = mgr.translations.pending()[1].0;
    assert_ne!(
        first_job, second_job,
        "each spawned translation task must have a unique job_id"
    );

    // Completing the first job must NOT delete the second in-flight job's cancel handle.
    mgr.handle_translate_outcome(SpeakTranslateOutcome {
        generation: mgr.generation,
        job_id: first_job,
        group: vec![ChatboxUtterance::new(
            "你好世界",
            &[("en", "Hello world".into())],
        )],
        usage: Vec::new(),
        purpose: TranslationPurpose::UtterancePreview(UtteranceId(10)),
        last_error: None,
    });

    assert_eq!(
        mgr.translations.pending().len(),
        1,
        "second in-flight language job's cancel handle must remain tracked"
    );
    assert_eq!(mgr.translations.pending()[0].0, second_job);
    assert_eq!(
        mgr.preview.utterances[0].translations,
        vec![("en", "Hello world".to_string())]
    );
}

#[tokio::test]
async fn osc_sender_processes_typing_immediately_during_chatbox_cooldown() {
    let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = sock.local_addr().unwrap().port();
    let osc_cfg = vrc_core::OscConfig {
        host: "127.0.0.1".into(),
        port,
        max_chars_per_message: 144,
        min_send_interval_ms: 1500,
        ..vrc_core::OscConfig::default()
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(super::osc_sender::run_osc_sender(osc_cfg, rx, ui_tx, None));

    let (_c1, rx1) = watch::channel(false);
    let (_c2, rx2) = watch::channel(false);
    tx.send(OscTaskMsg::SendText(
        super::osc_sender::QueuedText::for_test(ChatboxUtterance::new("First", &[]), rx1),
    ))
    .unwrap();
    // Wait until First is sent (starts 1500ms cooldown).
    let ev = tokio::time::timeout(Duration::from_secs(1), ui_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(ev, SpeakUiUpdate::ChatboxSent(_)));
    let _ = tokio::time::timeout(Duration::from_millis(200), ui_rx.recv()).await; // Typing(false)

    // Queue a second SendText (blocked by 1500ms cooldown) AND immediately send Typing(true).
    tx.send(OscTaskMsg::SendText(
        super::osc_sender::QueuedText::for_test(ChatboxUtterance::new("Second", &[]), rx2),
    ))
    .unwrap();
    tx.send(OscTaskMsg::Typing(true)).unwrap();

    // Typing(true) MUST be processed promptly (< 300ms), NOT blocked behind the 1500ms cooldown.
    let typing_ev = tokio::time::timeout(Duration::from_millis(300), ui_rx.recv())
        .await
        .expect("Typing(true) must not be blocked by chatbox send cooldown")
        .unwrap();
    assert!(matches!(typing_ev, SpeakUiUpdate::ChatboxTyping(true)));

    drop(tx);
    handle.abort();
}

#[test]
fn speak_fatal_and_translation_errors_emit_error_detail_and_clear_on_recovery() {
    let (mut mgr, mut ui, _) = manager();
    mgr.capture.simulate(None);
    mgr.recognition.begin_speech();

    mgr.recognition.simulate_finishing(1);
    // 1. Fatal STT error carries full code & server message in error_detail.
    mgr.handle_stt_event(
        mgr.generation,
        1,
        SttProviderEvent::Error(vrc_speech::SpeechError::TaskFailed {
            code: "Arrearage".into(),
            message: "Access denied due to overdue balance".into(),
        }),
    );
    let mut last_status = None;
    while let Ok(ev) = ui.try_recv() {
        if let SpeakUiUpdate::Status {
            text,
            level,
            error_detail,
            ..
        } = ev
        {
            last_status = Some((text, level, error_detail));
        }
    }
    let (text, level, detail) = last_status.expect("fatal STT status");
    assert_eq!(text, "权限/余额异常");
    assert_eq!(level, 3);
    assert!(detail.contains("Arrearage"));
    assert!(detail.contains("overdue balance"));

    // 2. Translation failure carries the concrete provider error detail.
    mgr.recognition.cancel_all();
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.send_translation_only = true;
    });
    let job_id = mgr.translations.allocate();
    mgr.outbox.reserve(job_id, true, watch::channel(false).0);
    mgr.handle_translate_outcome(SpeakTranslateOutcome {
        generation: mgr.generation,
        job_id,
        group: vec![ChatboxUtterance::new("测试", &[])],
        usage: vec![],
        purpose: TranslationPurpose::ConfirmedSend(RetryTarget::Speech(UtteranceId(0))),
        last_error: Some("鉴权失败（401）：Invalid API key".into()),
    });
    let mut tr_status = None;
    while let Ok(ev) = ui.try_recv() {
        if let SpeakUiUpdate::Status {
            text,
            level,
            error_detail,
            ..
        } = ev
        {
            tr_status = Some((text, level, error_detail));
        }
    }
    let (text, level, detail) = tr_status.expect("translation error status");
    assert_eq!(text, TRANSLATION_FAILED);
    assert_eq!(level, 3);
    assert!(detail.contains("401"));
    assert!(detail.contains("Invalid API key"));

    // 3. Clearing translation failure and emitting idle clears error_detail.
    mgr.translations.error = None;
    mgr.emit_status("待命", 0, false);
    let mut idle_status = None;
    while let Ok(ev) = ui.try_recv() {
        if let SpeakUiUpdate::Status {
            level,
            error_detail,
            ..
        } = ev
        {
            idle_status = Some((level, error_detail));
        }
    }
    assert_eq!(idle_status, Some((0, String::new())));
}

#[test]
fn translation_error_surfaces_in_speak_hud_when_send_translation_only_is_off() {
    // 1. Confirmed send with send_translation_only=false still degrades to sending original text,
    //    AND surfaces the concrete translation error in the HUD footer banner.
    let (mut mgr, mut ui, mut osc) = manager();
    mgr.capture.simulate(None);
    mgr.policy.auto_send = true;
    mgr.update_policy(|cfg| {
        cfg.translate_ja = true;
        cfg.send_translation_only = false;
    });

    let job_id = mgr.translations.allocate();
    mgr.outbox.reserve(job_id, false, watch::channel(false).0);
    let err_detail = vrc_speech::SpeechError::TaskFailed {
        code: "model_not_found".into(),
        message: "The model `llama-3.3-70b-versatile` does not exist".into(),
    }
    .hud_error_detail();
    mgr.handle_translate_outcome(SpeakTranslateOutcome {
        generation: mgr.generation,
        job_id,
        group: vec![ChatboxUtterance::new("你好", &[])],
        usage: vec![],
        purpose: TranslationPurpose::ConfirmedSend(RetryTarget::Speech(UtteranceId(0))),
        last_error: Some(err_detail.clone()),
    });

    // Original text still degrades gracefully to Chatbox.
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert_eq!(drain_sent(&mut osc, &mut history), vec!["你好".to_string()]);

    let mut status = None;
    while let Ok(ev) = ui.try_recv() {
        if let SpeakUiUpdate::Status {
            text,
            level,
            error_detail,
            ..
        } = ev
        {
            status = Some((text, level, error_detail));
        }
    }
    let (text, level, detail) = status.expect("translation error status when fallback sends orig");
    assert_eq!(text, TRANSLATION_FAILED_FALLBACK);
    assert_eq!(level, 3);
    assert!(detail.contains("model_not_found"));
    assert!(detail.contains("llama-3.3-70b-versatile"));

    // Subsequent idle status must keep the error detail visible until a later translation succeeds.
    mgr.emit_status("待命", 0, false);
    let mut sticky = None;
    while let Ok(ev) = ui.try_recv() {
        if let SpeakUiUpdate::Status {
            text,
            level,
            error_detail,
            ..
        } = ev
        {
            sticky = Some((text, level, error_detail));
        }
    }
    assert_eq!(
        sticky,
        Some((
            TRANSLATION_FAILED_FALLBACK.to_string(),
            3,
            err_detail.clone()
        ))
    );

    // A later successful confirmed translation clears the error banner back to idle.
    let ok_job = mgr.translations.allocate();
    mgr.outbox.reserve(ok_job, false, watch::channel(false).0);
    mgr.handle_translate_outcome(SpeakTranslateOutcome {
        generation: mgr.generation,
        job_id: ok_job,
        group: vec![ChatboxUtterance::new(
            "你好",
            &[("ja", "こんにちは".into())],
        )],
        usage: vec![],
        purpose: TranslationPurpose::ConfirmedSend(RetryTarget::Speech(UtteranceId(0))),
        last_error: None,
    });
    let mut cleared = None;
    while let Ok(ev) = ui.try_recv() {
        if let SpeakUiUpdate::Status {
            level,
            error_detail,
            ..
        } = ev
        {
            cleared = Some((level, error_detail));
        }
    }
    assert_eq!(cleared, Some((0, String::new())));

    // 2. Desktop manual edit live preview with send_translation_only=false also surfaces the error.
    let (mut mgr, mut ui, _) = manager();
    mgr.capture.simulate(None);
    mgr.policy.auto_send = false;
    mgr.policy.manual_edit_mode = true;
    mgr.update_policy(|cfg| {
        cfg.translate_ja = true;
        cfg.send_translation_only = false;
    });
    mgr.manual.replace("测试草稿".into());
    let preview_job = mgr.translations.allocate();
    mgr.manual.started(preview_job);
    mgr.translations.simulate_preview(
        mgr.generation,
        preview_job,
        TranslationPurpose::ManualPreview,
        watch::channel(false).0,
    );

    mgr.handle_translate_outcome(SpeakTranslateOutcome {
        generation: mgr.generation,
        job_id: preview_job,
        group: vec![ChatboxUtterance::new("测试草稿", &[])],
        usage: vec![],
        purpose: TranslationPurpose::ManualPreview,
        last_error: Some(err_detail.clone()),
    });

    let mut preview_hint = None;
    let mut preview_status = None;
    while let Ok(ev) = ui.try_recv() {
        match ev {
            SpeakUiUpdate::ManualTranslationPreview { hint, .. } => preview_hint = Some(hint),
            SpeakUiUpdate::Status {
                text,
                level,
                error_detail,
                ..
            } => preview_status = Some((text, level, error_detail)),
            _ => {}
        }
    }
    assert_eq!(preview_hint.as_deref(), Some(TRANSLATION_FAILED_FALLBACK));
    assert_eq!(
        preview_status,
        Some((
            TRANSLATION_FAILED_FALLBACK.to_string(),
            3,
            err_detail.clone()
        ))
    );

    // 3. VR / read-only preview with send_translation_only=false also surfaces the error.
    let (mut mgr, mut ui, _) = manager();
    mgr.capture.simulate(None);
    mgr.policy.auto_send = false;
    mgr.policy.manual_edit_mode = false;
    mgr.update_policy(|cfg| {
        cfg.translate_ja = true;
        cfg.send_translation_only = false;
    });
    let utt_id = mgr.preview.reserve(1);
    mgr.preview.utterances.push(PreviewUtterance {
        id: utt_id,
        orig: "测试".into(),
        translations: vec![],
    });
    let vr_job = mgr.translations.allocate();
    mgr.translations.simulate_preview(
        mgr.generation,
        vr_job,
        TranslationPurpose::UtterancePreview(utt_id),
        watch::channel(false).0,
    );

    mgr.handle_translate_outcome(SpeakTranslateOutcome {
        generation: mgr.generation,
        job_id: vr_job,
        group: vec![ChatboxUtterance::new("测试", &[])],
        usage: vec![],
        purpose: TranslationPurpose::UtterancePreview(utt_id),
        last_error: Some(err_detail.clone()),
    });

    let mut vr_status = None;
    while let Ok(ev) = ui.try_recv() {
        if let SpeakUiUpdate::Status {
            text,
            level,
            error_detail,
            ..
        } = ev
        {
            vr_status = Some((text, level, error_detail));
        }
    }
    assert_eq!(
        vr_status,
        Some((TRANSLATION_FAILED_FALLBACK.to_string(), 3, err_detail))
    );
}

#[test]
fn partial_translation_failure_sends_completed_languages_and_reports_error() {
    let (mut mgr, mut ui, mut osc) = manager();
    mgr.capture.simulate(None);
    mgr.policy.auto_send = true;
    mgr.update_policy(|cfg| {
        cfg.translate_en = true;
        cfg.translate_ja = true;
        cfg.send_translation_only = false;
    });

    let job_id = mgr.translations.allocate();
    mgr.outbox.reserve(job_id, false, watch::channel(false).0);
    mgr.handle_translate_outcome(SpeakTranslateOutcome {
        generation: mgr.generation,
        job_id,
        group: vec![ChatboxUtterance::new("你好", &[("en", "Hello".into())])],
        usage: vec![],
        purpose: TranslationPurpose::ConfirmedSend(RetryTarget::Speech(UtteranceId(0))),
        last_error: Some("权限/余额异常（model_not_found）：missing ja model".into()),
    });

    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert_eq!(
        drain_sent(&mut osc, &mut history),
        vec!["Hello\n你好".to_string()]
    );

    let mut status = None;
    while let Ok(ev) = ui.try_recv() {
        if let SpeakUiUpdate::Status {
            text,
            level,
            error_detail,
            ..
        } = ev
        {
            status = Some((text, level, error_detail));
        }
    }
    let (text, level, detail) = status.expect("partial translation failure status");
    assert_eq!(text, TRANSLATION_FAILED_FALLBACK);
    assert_eq!(level, 3);
    assert!(detail.contains("model_not_found"));
}
