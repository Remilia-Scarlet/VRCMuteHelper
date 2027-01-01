use super::chatbox::compose_manual_preview;
use super::*;
use vrc_speech::SttEvent;

// Simulate successful UDP writes. Unsent messages must not participate in merging.
pub(super) fn drain_sent(
    rx: &mut mpsc::UnboundedReceiver<ChatboxPoolMsg>,
    history: &mut ChatboxHistoryMerger,
) -> Vec<String> {
    let mut sent = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        match msg {
            ChatboxPoolMsg::SpeakSend(text) => {
                sent.extend(
                    text.write_to(history.pool_mut(), Instant::now(), |_| Ok::<_, ()>(()))
                        .unwrap(),
                );
            }
            ChatboxPoolMsg::SpeakReset => history.clear(),
            ChatboxPoolMsg::Typing(_)
            | ChatboxPoolMsg::TranslatePush(_)
            | ChatboxPoolMsg::SetTranslateSync(_)
            | ChatboxPoolMsg::Shutdown => {}
        }
    }
    sent
}

#[test]
fn transcript_buffer_merges_cjk_and_english_cleanly() {
    let mut buf = SpeakTranscriptBuffer::default();
    buf.apply_event(SttEvent {
        sentence_id: "1".into(),
        text: "你好".into(),
        is_final: false,
    });
    assert_eq!(buf.full_text(), "你好");

    buf.apply_event(SttEvent {
        sentence_id: "1".into(),
        text: "你好，世界。".into(),
        is_final: true,
    });
    buf.apply_event(SttEvent {
        sentence_id: "2".into(),
        text: "Hello".into(),
        is_final: true,
    });
    buf.apply_event(SttEvent {
        sentence_id: "3".into(),
        text: "VRChat".into(),
        is_final: false,
    });
    assert_eq!(buf.full_text(), "你好，世界。Hello VRChat");

    buf.clear();
    assert_eq!(buf.full_text(), "");
}

#[test]
fn waveform_ring_suppresses_redundant_silence_updates() {
    let mut ring = WaveformRing::default();
    assert!(ring.push_level(0.0).is_none());
    let first = ring.push_level(0.5).expect("non-zero emits");
    assert_eq!(first[WAVEFORM_BAR_COUNT - 1], 0.5);

    // Drain 14 silence frames -> last one transitions back to all zeros, subsequent ones return None
    let mut emitted = 0;
    for _ in 0..WAVEFORM_BAR_COUNT {
        if ring.push_level(0.0).is_some() {
            emitted += 1;
        }
    }
    assert_eq!(emitted, WAVEFORM_BAR_COUNT);
    assert!(ring.push_level(0.0).is_none());
}

#[tokio::test]
async fn stale_generation_transcript_is_silently_dropped() {
    struct DummyProvider;
    #[async_trait::async_trait]
    impl SpeechToTextProvider for DummyProvider {
        async fn run_session(
            &self,
            _audio_rx: mpsc::Receiver<SttAudioInput>,
            _event_tx: mpsc::Sender<SttProviderEvent>,
            _cancel: watch::Receiver<bool>,
        ) -> Result<(), vrc_speech::SpeechError> {
            Ok(())
        }
    }

    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, _osc_rx) = mpsc::unbounded_channel();

    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        SpeakProviderConfig::default(),
        144,
        false,
        Recognition::new(Arc::new(DummyProvider), "test-model".into()),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );

    mgr.recognition.simulate_finishing(1);
    // Generation 0 receives a valid transcript
    mgr.handle_stt_event(
        0,
        1,
        SttProviderEvent::Transcript(SttEvent {
            sentence_id: "s1".into(),
            text: "旧句子".into(),
            is_final: false,
        }),
    );
    assert_eq!(mgr.preview.transcript.full_text(), "旧句子");

    // User clicks Clear -> generation increments to 1 and transcript clears
    mgr.handle_clear();
    assert_eq!(mgr.generation, 1);
    assert_eq!(mgr.preview.transcript.full_text(), "");

    // Late in-flight packet from generation 0 arrives -> MUST be ignored!
    mgr.handle_stt_event(
        0,
        1,
        SttProviderEvent::Transcript(SttEvent {
            sentence_id: "s1".into(),
            text: "迟到的旧句子".into(),
            is_final: true,
        }),
    );
    assert_eq!(mgr.preview.transcript.full_text(), "");

    // Drain UI updates and ensure no stale transcript was emitted after Clear
    let mut last_transcript = None;
    while let Ok(u) = ui_rx.try_recv() {
        if let SpeakUiUpdate::Transcript { text, .. } = u {
            last_transcript = Some(text);
        }
    }
    assert_eq!(last_transcript.as_deref(), Some(""));
}

#[tokio::test]
async fn reopening_speak_clears_residual_transcript() {
    struct DummyProvider;
    #[async_trait::async_trait]
    impl SpeechToTextProvider for DummyProvider {
        async fn run_session(
            &self,
            _audio_rx: mpsc::Receiver<SttAudioInput>,
            _event_tx: mpsc::Sender<SttProviderEvent>,
            _cancel: watch::Receiver<bool>,
        ) -> Result<(), vrc_speech::SpeechError> {
            Ok(())
        }
    }

    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, _osc_rx) = mpsc::unbounded_channel();

    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        SpeakProviderConfig::default(),
        144,
        false,
        Recognition::new(Arc::new(DummyProvider), "test-model".into()),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );

    mgr.recognition.simulate_finishing(1);
    // Residual transcript from previous open session
    mgr.handle_stt_event(
        0,
        1,
        SttProviderEvent::Transcript(SttEvent {
            sentence_id: "s1".into(),
            text: "上次未发送的残留文字".into(),
            is_final: true,
        }),
    );
    assert_eq!(mgr.preview.transcript.full_text(), "上次未发送的残留文字");

    // Close and reopen Speak HUD
    mgr.handle_stop_listening();
    mgr.handle_start_listening();

    assert_eq!(mgr.preview.transcript.full_text(), "");
    let mut last_transcript = None;
    while let Ok(u) = ui_rx.try_recv() {
        if let SpeakUiUpdate::Transcript { text, .. } = u {
            last_transcript = Some(text);
        }
    }
    assert_eq!(last_transcript.as_deref(), Some(""));
}

#[tokio::test]
async fn exceeding_max_chars_truncates_and_stops_recognition() {
    struct DummyProvider;
    #[async_trait::async_trait]
    impl SpeechToTextProvider for DummyProvider {
        async fn run_session(
            &self,
            _audio_rx: mpsc::Receiver<SttAudioInput>,
            _event_tx: mpsc::Sender<SttProviderEvent>,
            _cancel: watch::Receiver<bool>,
        ) -> Result<(), vrc_speech::SpeechError> {
            Ok(())
        }
    }

    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, _osc_rx) = mpsc::unbounded_channel();

    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        SpeakProviderConfig::default(),
        6,
        false,
        Recognition::new(Arc::new(DummyProvider), "test-model".into()),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );
    mgr.capture.simulate(None);
    let (audio_tx, _audio_rx) = mpsc::channel(4);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    mgr.recognition.attach(ActiveSttSession {
        generation: 0,
        session_id: 1,
        audio_tx: ProviderAudioTx::new(audio_tx, "Speak", 1),
        cancel_tx,
        connected_since: Some(Instant::now()),
    });

    mgr.handle_stt_event(
        0,
        1,
        SttProviderEvent::Transcript(SttEvent {
            sentence_id: "s1".into(),
            text: "一二三四五六七八九".into(),
            is_final: false,
        }),
    );

    assert_eq!(mgr.preview.transcript.full_text(), "一二三四五六");
    assert!(mgr.limit_reached);
    assert!(mgr.recognition.active().is_none());
    assert!(
        *cancel_rx.borrow(),
        "active STT session must be hard-cancelled"
    );

    // Subsequent SpeechStart while limit_reached must NOT spawn a new STT session
    mgr.handle_audio_event(AudioEvent::SpeechStart);
    assert!(mgr.recognition.active().is_none());

    // Clear lifts the limit so recognition can resume
    mgr.handle_clear();
    assert!(!mgr.limit_reached);
    assert_eq!(mgr.preview.transcript.full_text(), "");
}

#[test]
fn chatbox_merger_packs_sentences_within_10s_and_respects_char_limit() {
    let mut merger = ChatboxHistoryMerger::new(20, CHATBOX_PREV_RETENTION);
    let t0 = Instant::now();

    // 1st utterance sent alone
    assert_eq!(
        merger.compose_at("第一句很长的话。", t0).as_deref(),
        Some("第一句很长的话。")
    );

    // 2nd utterance within 10s -> merged with newline (8 + 1 + 2 = 11 <= 20)
    let t1 = t0 + Duration::from_secs(4);
    assert_eq!(
        merger.compose_at("嗯。", t1).as_deref(),
        Some("第一句很长的话。\n嗯。")
    );

    // 3rd utterance within 10s -> keeps all 3 lines while within 20 chars (8 + 1 + 2 + 1 + 3 = 15 <= 20)
    let t2 = t1 + Duration::from_secs(3);
    assert_eq!(
        merger.compose_at("走吧。", t2).as_deref(),
        Some("第一句很长的话。\n嗯。\n走吧。")
    );

    // Exceeding 20 chars when merged (3 + 1 + 17 = 21 > 20) -> sends new utterance alone!
    let t3 = t2 + Duration::from_secs(2);
    let long_new = "一二三四五六七八九十一二三四五六七";
    assert_eq!(long_new.chars().count(), 17);
    assert_eq!(merger.compose_at(long_new, t3).as_deref(), Some(long_new));

    // After > 10s -> retention expired, sends new utterance alone
    let t4 = t3 + Duration::from_secs(11);
    assert_eq!(merger.compose_at("对了。", t4).as_deref(), Some("对了。"));

    // Clear resets history immediately
    merger.clear();
    assert_eq!(
        merger
            .compose_at("重新开始。", t4 + Duration::from_secs(1))
            .as_deref(),
        Some("重新开始。")
    );
}

#[tokio::test]
async fn auto_send_and_manual_send_share_pool_merge_rule() {
    struct DummyProvider;
    #[async_trait::async_trait]
    impl SpeechToTextProvider for DummyProvider {
        async fn run_session(
            &self,
            _audio_rx: mpsc::Receiver<SttAudioInput>,
            _event_tx: mpsc::Sender<SttProviderEvent>,
            _cancel: watch::Receiver<bool>,
        ) -> Result<(), vrc_speech::SpeechError> {
            Ok(())
        }
    }

    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, mut osc_rx) = mpsc::unbounded_channel();

    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        SpeakProviderConfig::default(),
        144,
        true,
        Recognition::new(Arc::new(DummyProvider), "test-model".into()),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );

    mgr.recognition.simulate_finishing(1);
    // Partial does not auto-send yet
    mgr.handle_stt_event(
        0,
        1,
        SttProviderEvent::Transcript(SttEvent {
            sentence_id: "sid:1".into(),
            text: "今天天气".into(),
            is_final: false,
        }),
    );
    assert_eq!(mgr.preview.transcript.full_text(), "今天天气");
    assert!(osc_rx.try_recv().is_err());

    // Final sentence 1 -> auto-sends and clears preview
    mgr.handle_stt_event(
        0,
        1,
        SttProviderEvent::Transcript(SttEvent {
            sentence_id: "sid:1".into(),
            text: "今天天气真不错。".into(),
            is_final: true,
        }),
    );
    assert_eq!(mgr.preview.transcript.full_text(), "");
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert_eq!(drain_sent(&mut osc_rx, &mut history), ["今天天气真不错。"]);

    mgr.recognition.simulate_finishing(2);
    // Final sentence 2 within 10s -> auto-sends merged 2 lines
    mgr.handle_stt_event(
        0,
        2,
        SttProviderEvent::Transcript(SttEvent {
            sentence_id: "sid:2".into(),
            text: "嗯。".into(),
            is_final: true,
        }),
    );
    assert_eq!(mgr.preview.transcript.full_text(), "");
    assert_eq!(
        drain_sent(&mut osc_rx, &mut history),
        ["今天天气真不错。\n嗯。"]
    );

    // Manual send right after -> shares the exact same pool packing rule (keeps all 3 lines within 144 chars)
    mgr.capture.simulate(None);
    mgr.preview.transcript.set_final_exact("去拍照吧。".into());
    mgr.handle_send_text("去拍照吧。".into());
    let sent_texts = drain_sent(&mut osc_rx, &mut history);
    assert_eq!(
        sent_texts,
        vec!["今天天气真不错。\n嗯。\n去拍照吧。".to_string()]
    );
}

#[tokio::test]
async fn speech_end_immediately_sends_finish_without_hard_cancel() {
    struct DummyProvider;
    #[async_trait::async_trait]
    impl SpeechToTextProvider for DummyProvider {
        async fn run_session(
            &self,
            _audio_rx: mpsc::Receiver<SttAudioInput>,
            _event_tx: mpsc::Sender<SttProviderEvent>,
            _cancel: watch::Receiver<bool>,
        ) -> Result<(), vrc_speech::SpeechError> {
            Ok(())
        }
    }

    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, mut osc_rx) = mpsc::unbounded_channel();

    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        SpeakProviderConfig::default(),
        144,
        true,
        Recognition::new(Arc::new(DummyProvider), "test-model".into()),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );
    mgr.capture.simulate(None);
    mgr.recognition.begin_speech();

    let (audio_tx, mut audio_rx) = mpsc::channel(8);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    mgr.recognition.attach(ActiveSttSession {
        generation: 0,
        session_id: 1,
        audio_tx: ProviderAudioTx::new(audio_tx, "Speak", 1),
        cancel_tx,
        connected_since: Some(Instant::now()),
    });
    mgr.recognition.push_pcm(&[0x0201, 0x0403]);

    mgr.handle_audio_event(AudioEvent::SpeechEnd);

    // Active STT moved to finishing; tail bytes flushed followed immediately by Finish
    assert!(mgr.recognition.active().is_none());
    assert!(
        !*cancel_rx.borrow(),
        "SpeechEnd must NOT hard-cancel the finishing session"
    );

    match audio_rx.try_recv().expect("tail pcm") {
        SttAudioInput::PcmBytes(b) => assert_eq!(b, vec![1, 2, 3, 4]),
        other => panic!("expected PcmBytes tail, got {other:?}"),
    }
    assert!(matches!(audio_rx.try_recv(), Ok(SttAudioInput::Finish)));

    // Final arrives from finishing session -> immediately auto-sends
    mgr.handle_stt_event(
        0,
        1,
        SttProviderEvent::Transcript(SttEvent {
            sentence_id: "sid:1".into(),
            text: "最后一句立刻发出去。".into(),
            is_final: true,
        }),
    );
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    let sent = drain_sent(&mut osc_rx, &mut history);
    assert_eq!(sent, vec!["最后一句立刻发出去。".to_string()]);
    assert_eq!(mgr.preview.transcript.full_text(), "");
}

#[tokio::test]
async fn overlapping_finishing_and_new_session_stay_isolated() {
    struct DummyProvider;
    #[async_trait::async_trait]
    impl SpeechToTextProvider for DummyProvider {
        async fn run_session(
            &self,
            _audio_rx: mpsc::Receiver<SttAudioInput>,
            _event_tx: mpsc::Sender<SttProviderEvent>,
            _cancel: watch::Receiver<bool>,
        ) -> Result<(), vrc_speech::SpeechError> {
            Ok(())
        }
    }

    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, mut osc_rx) = mpsc::unbounded_channel();

    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        SpeakProviderConfig::default(),
        144,
        true,
        Recognition::new(Arc::new(DummyProvider), "test-model".into()),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );
    mgr.capture.simulate(None);

    mgr.recognition.begin_speech();
    // Session 1 has partial text, then SpeechEnd sends Finish
    let (a1_tx, _a1_rx) = mpsc::channel(4);
    let (c1_tx, _c1_rx) = watch::channel(false);
    mgr.recognition.attach(ActiveSttSession {
        generation: 0,
        session_id: 1,
        audio_tx: ProviderAudioTx::new(a1_tx, "Speak", 1),
        cancel_tx: c1_tx,
        connected_since: Some(Instant::now()),
    });
    mgr.handle_stt_event(
        0,
        1,
        SttProviderEvent::Transcript(SttEvent {
            sentence_id: "sid:1".into(),
            text: "第一句".into(),
            is_final: false,
        }),
    );
    mgr.handle_audio_event(AudioEvent::SpeechEnd);

    // User immediately starts speaking sentence 2 -> session 2 becomes active and emits partial first
    let (a2_tx, _a2_rx) = mpsc::channel(4);
    let (c2_tx, _c2_rx) = watch::channel(false);
    mgr.recognition.begin_speech();
    mgr.recognition.attach(ActiveSttSession {
        generation: 0,
        session_id: 2,
        audio_tx: ProviderAudioTx::new(a2_tx, "Speak", 2),
        cancel_tx: c2_tx,
        connected_since: Some(Instant::now()),
    });
    mgr.handle_stt_event(
        0,
        2,
        SttProviderEvent::Transcript(SttEvent {
            sentence_id: "sid:1".into(),
            text: "第二句开头".into(),
            is_final: false,
        }),
    );

    // Now session 1 finishes and sends its final + Finished
    mgr.handle_stt_event(
        0,
        1,
        SttProviderEvent::Transcript(SttEvent {
            sentence_id: "sid:1".into(),
            text: "第一句。".into(),
            is_final: true,
        }),
    );
    mgr.handle_stt_event(0, 1, SttProviderEvent::Finished);

    // Only sentence 1 was sent; sentence 2's partial and active session MUST survive intact
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    let sent = drain_sent(&mut osc_rx, &mut history);
    assert_eq!(sent, vec!["第一句。".to_string()]);
    assert_eq!(mgr.preview.transcript.full_text(), "第二句开头");
    assert_eq!(mgr.recognition.active().map(|s| s.session_id), Some(2));
}

#[tokio::test]
async fn finished_without_final_flushes_residual_partial_on_auto_send() {
    struct DummyProvider;
    #[async_trait::async_trait]
    impl SpeechToTextProvider for DummyProvider {
        async fn run_session(
            &self,
            _audio_rx: mpsc::Receiver<SttAudioInput>,
            _event_tx: mpsc::Sender<SttProviderEvent>,
            _cancel: watch::Receiver<bool>,
        ) -> Result<(), vrc_speech::SpeechError> {
            Ok(())
        }
    }

    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, mut osc_rx) = mpsc::unbounded_channel();

    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        SpeakProviderConfig::default(),
        144,
        true,
        Recognition::new(Arc::new(DummyProvider), "test-model".into()),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );

    mgr.recognition.simulate_finishing(1);
    mgr.handle_stt_event(
        0,
        1,
        SttProviderEvent::Transcript(SttEvent {
            sentence_id: "sid:1".into(),
            text: "收到".into(),
            is_final: false,
        }),
    );
    mgr.handle_stt_event(0, 1, SttProviderEvent::Finished);

    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    let sent = drain_sent(&mut osc_rx, &mut history);
    assert_eq!(sent, vec!["收到".to_string()]);
    assert_eq!(mgr.preview.transcript.full_text(), "");
}

#[test]
fn chatbox_merger_groups_by_language_and_prioritizes_dropping_prev_then_chinese() {
    // Limit = 30 chars
    let mut merger = ChatboxHistoryMerger::new(30, CHATBOX_PREV_RETENTION);
    let t0 = Instant::now();

    // 1) First sentence: translation ABOVE Chinese ("Hi!\n你好。" = 7 chars <= 30)
    assert_eq!(
        merger
            .compose_with_translations_at("你好。", &[("en", "Hi!".to_string())], t0)
            .as_deref(),
        Some("Hi!\n你好。")
    );

    // 2) Second short sentence within 10s: aggregated by language (EN together, ZH together)
    //    "Hi!\nGood morning!\n你好。\n早安！" = 25 chars <= 30
    let t1 = t0 + Duration::from_secs(2);
    assert_eq!(
        merger
            .compose_with_translations_at("早安！", &[("en", "Good morning!".to_string())], t1)
            .as_deref(),
        Some("Hi!\nGood morning!\n你好。\n早安！")
    );

    // 3) Third sentence: prev + curr > 30, so DROP previous sentence first ("优先移除上一句话")
    // curr = "Let's go play.\n我们一起去玩吧。" (14 + 1 + 8 = 23 <= 30)
    let t2 = t1 + Duration::from_secs(2);
    assert_eq!(
        merger
            .compose_with_translations_at(
                "我们一起去玩吧。",
                &[("en", "Let's go play.".to_string())],
                t2
            )
            .as_deref(),
        Some("Let's go play.\n我们一起去玩吧。")
    );

    // 4) Fourth sentence: even single utterance (translation + Chinese) > 30,
    //    so DROP Chinese ("如果还超过长度，优先移除中文") and keep translation only!
    //    EN = "The weather is really nice!" (27 chars <= 30)
    //    ZH = "今天天气真是太好了！" (10 chars; 27 + 1 + 10 = 38 > 30)
    let t3 = t2 + Duration::from_secs(2);
    assert_eq!(
        merger
            .compose_with_translations_at(
                "今天天气真是太好了！",
                &[("en", "The weather is really nice!".to_string())],
                t3
            )
            .as_deref(),
        Some("The weather is really nice!")
    );

    // 5) Multiple languages (EN + JA) across two utterances: grouped EN -> JA -> ZH
    let mut wide = ChatboxHistoryMerger::new(100, CHATBOX_PREV_RETENTION);
    assert_eq!(
        wide.compose_with_translations_at(
            "晚上好。",
            &[
                ("en", "Good evening.".to_string()),
                ("ja", "こんばんは。".to_string()),
            ],
            t0
        )
        .as_deref(),
        Some("Good evening.\nこんばんは。\n晚上好。")
    );
    assert_eq!(
        wide.compose_with_translations_at(
            "吃饭了吗？",
            &[
                ("en", "Have you eaten?".to_string()),
                ("ja", "ご飯食べた？".to_string()),
            ],
            t0 + Duration::from_secs(3)
        )
        .as_deref(),
        Some("Good evening.\nHave you eaten?\nこんばんは。\nご飯食べた？\n晚上好。\n吃饭了吗？")
    );
}

#[test]
fn manual_preview_groups_by_language_and_applies_drop_prev_then_drop_chinese_priority() {
    let targets = SpeakTranslateTargets {
        en: true,
        ja: false,
        ko: false,
    };
    let u1 = PreviewUtterance {
        id: UtteranceId(1),
        orig: "你好。".into(),
        translations: vec![("en", "Hi!".into())],
    };
    let u2 = PreviewUtterance {
        id: UtteranceId(2),
        orig: "我们去拍照吧。".into(),
        translations: vec![("en", "Let's take photos.".into())],
    };

    // Both fit in 40 chars -> grouped by language (EN together, ZH together)
    assert_eq!(
        compose_manual_preview(&[u1.clone(), u2.clone()], "", targets, 40),
        "Hi!\nLet's take photos.\n你好。\n我们去拍照吧。"
    );

    // 28 chars: drops previous sentence u1 first, keeps u2 with EN + ZH (18 + 1 + 7 = 26 <= 28)
    assert_eq!(
        compose_manual_preview(&[u1.clone(), u2.clone()], "", targets, 28),
        "Let's take photos.\n我们去拍照吧。"
    );

    // 20 chars: even u2 alone is 26 > 20, so drops Chinese and keeps EN (18 <= 20)
    assert_eq!(
        compose_manual_preview(&[u1, u2], "", targets, 20),
        "Let's take photos."
    );
}

#[test]
fn translation_only_mode_budgets_chars_by_translation_and_strips_chinese_on_send() {
    let targets = SpeakTranslateTargets {
        en: true,
        ja: false,
        ko: false,
    };
    let u1 = PreviewUtterance {
        id: UtteranceId(1),
        orig: "今天晚上我们一起去拍照吧。".into(),
        translations: vec![("en", "Let's take photos.".into())],
    };

    // Combined is 18 + 1 + 13 = 32 chars (> 20), but translation alone is 18 <= 20.
    // In translation_only mode, u1 fits and keeps orig for dimmed preview display.
    let (_, agg) = compose_manual_preview_utterance(&[u1], "", targets, 20, true);
    assert_eq!(
        format_grouped_translations_only(std::slice::from_ref(&agg)),
        "Let's take photos."
    );
    assert_eq!(
        format_grouped_orig_only(std::slice::from_ref(&agg)),
        "今天晚上我们一起去拍照吧。"
    );

    // Sending in send_translation_only mode emits ONLY the translation to OSC.
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, mut osc_rx) = mpsc::unbounded_channel();
    let mut speak_cfg = SpeakProviderConfig::default();
    speak_cfg.translate_en = true;
    speak_cfg.send_translation_only = true;
    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        speak_cfg,
        144,
        true,
        Recognition::new(
            Arc::new(DashScopeParaformerProvider::new(
                SpeakProviderConfig::default(),
            )),
            "test-model".into(),
        ),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );
    let _ = cmd_tx;

    mgr.finish_send(None, "你好。", &[("en", "Hello!".to_string())]);
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    assert_eq!(drain_sent(&mut osc_rx, &mut history), ["Hello!"]);
}

#[tokio::test]
async fn desktop_manual_mode_emits_speech_chunks_and_flushes_residual_on_finish() {
    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, _osc_rx) = mpsc::unbounded_channel();
    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        SpeakProviderConfig::default(),
        144,
        false,
        Recognition::new(
            Arc::new(DashScopeParaformerProvider::new(
                SpeakProviderConfig::default(),
            )),
            "test-model".into(),
        ),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );
    mgr.handle_set_manual_edit_mode(true, DesktopEditTranslateMode::AutoDebounce);

    mgr.recognition.simulate_finishing(7);
    mgr.handle_stt_event(
        0,
        7,
        SttProviderEvent::Transcript(SttEvent {
            sentence_id: "s1".into(),
            text: "测试语音插入".into(),
            is_final: false,
        }),
    );
    mgr.handle_stt_event(0, 7, SttProviderEvent::Finished);

    let mut chunks = Vec::new();
    while let Ok(ev) = ui_rx.try_recv() {
        if let SpeakUiUpdate::SpeechChunk {
            session_id,
            text,
            is_final,
            ..
        } = ev
        {
            chunks.push((session_id, text, is_final));
        }
    }
    assert_eq!(
        chunks,
        vec![
            (7, "测试语音插入".to_string(), false),
            (7, "测试语音插入".to_string(), true),
        ]
    );
}

#[tokio::test]
async fn desktop_manual_mode_on_send_only_skips_debounce_and_emits_hint() {
    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, _osc_rx) = mpsc::unbounded_channel();
    let mut speak_cfg = SpeakProviderConfig::default();
    speak_cfg.api_key = "sk-dummy".to_string();
    speak_cfg.translate_en = true;
    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        speak_cfg,
        144,
        false,
        Recognition::new(
            Arc::new(DashScopeParaformerProvider::new(
                SpeakProviderConfig::default(),
            )),
            "test-model".into(),
        ),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );
    mgr.handle_set_manual_edit_mode(true, DesktopEditTranslateMode::OnSendOnly);
    mgr.handle_sync_manual_draft("你好世界".to_string(), false, true);

    assert!(
        mgr.manual.deadline().is_none(),
        "OnSendOnly mode must not schedule debounced preview translation"
    );
    let mut hints = Vec::new();
    while let Ok(ev) = ui_rx.try_recv() {
        if let SpeakUiUpdate::ManualTranslationPreview { hint, .. } = ev {
            hints.push(hint);
        }
    }
    assert!(
        hints.iter().any(|h| h.contains("仅在发送时翻译")),
        "expected OnSendOnly hint, got {:?}",
        hints
    );
}

#[tokio::test]
async fn desktop_manual_mode_auto_debounce_and_cached_send_reuse_translations() {
    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, mut osc_rx) = mpsc::unbounded_channel();
    let mut speak_cfg = SpeakProviderConfig::default();
    speak_cfg.api_key = "sk-dummy".to_string();
    speak_cfg.translate_en = true;
    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        speak_cfg,
        144,
        false,
        Recognition::new(
            Arc::new(DashScopeParaformerProvider::new(
                SpeakProviderConfig::default(),
            )),
            "test-model".into(),
        ),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );
    mgr.handle_set_manual_edit_mode(true, DesktopEditTranslateMode::AutoDebounce);

    // User edits text -> schedules debounce deadline
    mgr.handle_sync_manual_draft("今晚一起玩吗".to_string(), false, true);
    assert!(mgr.manual.deadline().is_some());

    // Simulate translation outcome completing for latest job
    mgr.manual.started(JobId(42));
    mgr.translations.simulate_preview(
        mgr.generation,
        JobId(42),
        TranslationPurpose::ManualPreview,
        watch::channel(false).0,
    );
    mgr.handle_translate_outcome(SpeakTranslateOutcome {
        generation: mgr.generation,
        job_id: JobId(42),
        group: vec![ChatboxUtterance::new(
            "今晚一起玩吗",
            &[("en", "Want to play together tonight?".to_string())],
        )],
        usage: Vec::new(),
        purpose: TranslationPurpose::ManualPreview,
        last_error: None,
    });
    assert!(!mgr.manual.dirty());

    // Drain preview event and verify translation text arrived
    let mut saw_preview = false;
    while let Ok(ev) = ui_rx.try_recv() {
        if let SpeakUiUpdate::ManualTranslationPreview {
            translation_text, ..
        } = ev
        {
            if translation_text == "Want to play together tonight?" {
                saw_preview = true;
            }
        }
    }
    assert!(saw_preview);

    // Sending matching draft reuses cached translation immediately without spawning a new job
    mgr.handle_send_manual_draft("今晚一起玩吗".to_string());
    let mut history = ChatboxHistoryMerger::new(144, CHATBOX_PREV_RETENTION);
    let sent = drain_sent(&mut osc_rx, &mut history);
    assert_eq!(sent, vec!["Want to play together tonight?\n今晚一起玩吗"]);

    // Limit reached can be toggled on & cleared when user deletes text below cap
    mgr.handle_set_manual_limit_reached(true);
    assert!(mgr.limit_reached);
    mgr.handle_set_manual_limit_reached(false);
    assert!(!mgr.limit_reached);
}

#[tokio::test(start_paused = true)]
async fn draft_typing_aggregates_with_speech_and_expires_after_idle() {
    fn drain_typing(rx: &mut mpsc::UnboundedReceiver<ChatboxPoolMsg>) -> Vec<bool> {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let ChatboxPoolMsg::Typing(v) = msg {
                out.push(v);
            }
        }
        out
    }

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
    let (osc_tx, mut osc_rx) = mpsc::unbounded_channel();
    let mut mgr = SpeakSessionManager::new(
        AudioConfig::default(),
        SpeakProviderConfig::default(),
        144,
        false,
        Recognition::new(
            Arc::new(DashScopeParaformerProvider::new(
                SpeakProviderConfig::default(),
            )),
            "test-model".into(),
        ),
        None,
        cmd_rx,
        ui_tx,
        osc_tx,
    );
    // Ignored when not listening or when already inactive.
    mgr.handle_set_draft_typing(true);
    mgr.handle_set_draft_typing(false);
    assert!(drain_typing(&mut osc_rx).is_empty());

    // While listening, redundant false is a no-op; draft typing and speech combine via logical OR.
    mgr.capture.simulate(None);
    mgr.handle_set_draft_typing(false);
    assert!(drain_typing(&mut osc_rx).is_empty());
    mgr.handle_set_draft_typing(true);
    assert_eq!(drain_typing(&mut osc_rx), vec![true]);

    // Speech starts and ends while draft typing is still active -> stays true.
    mgr.handle_audio_event(AudioEvent::SpeechStart);
    assert_eq!(drain_typing(&mut osc_rx), vec![true]);
    mgr.handle_audio_event(AudioEvent::SpeechEnd);
    assert_eq!(drain_typing(&mut osc_rx), vec![true]);

    // Explicit draft typing false while not speaking -> turns off immediately.
    mgr.handle_set_draft_typing(false);
    assert_eq!(drain_typing(&mut osc_rx), vec![false]);

    // While speaking, draft typing turning off does not turn off speech typing.
    mgr.handle_audio_event(AudioEvent::SpeechStart);
    mgr.handle_set_draft_typing(true);
    let _ = drain_typing(&mut osc_rx);
    mgr.handle_set_draft_typing(false);
    assert_eq!(drain_typing(&mut osc_rx), vec![true]);
    mgr.handle_audio_event(AudioEvent::SpeechEnd);
    assert_eq!(drain_typing(&mut osc_rx), vec![false]);

    // Run event loop with paused simulated time to verify idle timeout & deadline refresh deterministically.
    let handle = tokio::spawn(mgr.run());
    let _ = cmd_tx.send(SpeakCommand::SetDraftTyping(true));
    tokio::task::yield_now().await;
    assert_eq!(drain_typing(&mut osc_rx), vec![true]);

    // Advance 4s (still before the 5s deadline) and refresh.
    tokio::time::advance(Duration::from_secs(4)).await;
    tokio::task::yield_now().await;
    assert!(drain_typing(&mut osc_rx).is_empty());

    let _ = cmd_tx.send(SpeakCommand::SetDraftTyping(true));
    tokio::task::yield_now().await;
    assert_eq!(drain_typing(&mut osc_rx), vec![true]);

    // Advance another 2s (past the original 5s window, still before the refreshed 9s deadline).
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::task::yield_now().await;
    assert!(drain_typing(&mut osc_rx).is_empty());

    // Advance the remaining 3s to reach the refreshed deadline -> automatically turns off.
    tokio::time::advance(Duration::from_secs(3)).await;
    tokio::task::yield_now().await;
    assert_eq!(drain_typing(&mut osc_rx), vec![false]);

    // Clearing also cancels active typing immediately.
    let _ = cmd_tx.send(SpeakCommand::SetDraftTyping(true));
    tokio::task::yield_now().await;
    assert_eq!(drain_typing(&mut osc_rx), vec![true]);
    let _ = cmd_tx.send(SpeakCommand::Clear);
    tokio::task::yield_now().await;
    assert_eq!(drain_typing(&mut osc_rx), vec![false]);

    let _ = cmd_tx.send(SpeakCommand::Shutdown);
    let _ = handle.await;
}
