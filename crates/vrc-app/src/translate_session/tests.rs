use super::*;
use async_trait::async_trait;
use tokio::time::timeout;
use vrc_speech::{
    SttProviderEvent, SttTokenUsage, TextTranslateResult, TranslateEvent, TranslateProviderEvent,
    TranslateTokenUsage,
};

/// Simulate a charge already on the wire when the manager cancels. No network or audio devices.
struct Mock;

#[async_trait]
impl LiveTranslateProvider for Mock {
    async fn run_session(
        &self,
        _audio: mpsc::Receiver<TranslateAudioInput>,
        events: mpsc::Sender<TranslateProviderEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(), SpeechError> {
        let _ = cancel.changed().await;
        let _ = events
            .send(TranslateProviderEvent::TokenUsageDelta(
                TranslateTokenUsage {
                    audio_input_tokens: 5,
                    text_input_tokens: 30,
                    text_output_tokens: 2,
                    audio_output_tokens: 0,
                },
            ))
            .await;
        Err(SpeechError::Cancelled)
    }
}

#[async_trait]
impl SpeechToTextProvider for Mock {
    async fn run_session(
        &self,
        _audio: mpsc::Receiver<SttAudioInput>,
        events: mpsc::Sender<SttProviderEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(), SpeechError> {
        let _ = cancel.changed().await;
        let _ = events
            .send(SttProviderEvent::TokenUsageDelta(SttTokenUsage {
                input_tokens: 3,
                output_tokens: 1,
            }))
            .await;
        Ok(())
    }
}

#[async_trait]
impl TextTranslationProvider for Mock {
    fn model(&self) -> &str {
        "mock-mt"
    }

    async fn translate_streaming(
        &self,
        source: &str,
        _context: &[String],
        _cancel: watch::Receiver<bool>,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> Result<TextTranslateResult, SpeechError> {
        on_delta("译");
        Ok(TextTranslateResult {
            translated_text: format!("译:{source}"),
            usage: SttTokenUsage::default(),
        })
    }
}

fn manager(mode: TranslateMode) -> TranslateSessionManager {
    let config = TranslateProviderConfig {
        mode,
        api_key: "test-only".into(),
        ..Default::default()
    };
    let mut m = TranslateSessionManager::new(
        AudioConfig::default(),
        config,
        String::new(),
        4,
        SharedUsageStore::open(std::env::temp_dir().join(format!(
            "vrc-translate-test-{}-{:?}.json",
            std::process::id(),
            std::thread::current().id()
        ))),
        Arc::new(Mock),
        Arc::new(Mock),
        None,
        mpsc::unbounded_channel().1,
        mpsc::unbounded_channel().0,
    );
    m.listening = true;
    m.cascade_translator = Some(Arc::new(Mock));
    m
}

fn send(m: &mut TranslateSessionManager, session_id: u64, event: Event) {
    m.handle_provider_event(Envelope {
        generation: m.generation,
        session_id,
        model: "mock".into(),
        event,
    });
}

#[test]
fn billing_rename_preserves_stream_but_key_rotation_resets_it() {
    let mut m = manager(TranslateMode::CascadeAsrMt);
    let mut cfg = vrc_core::AppConfig::default();
    let id = cfg.models.add_provider(vrc_core::ProviderPreset::Groq).unwrap();
    cfg.models.provider_mut(&id).unwrap().api_key = "old".into();
    cfg.models.translate_cascade_asr_ref = Some(format!("{id}::whisper-large-v3-turbo"));
    let (cancel, rx) = watch::channel(false);
    m.finishing.insert(7, cancel);
    let generation = m.generation;
    for billing_only in [true, false] {
        let provider = cfg.models.provider_mut(&id).unwrap();
        if billing_only {
            provider.name = "renamed".into();
        } else {
            provider.api_key = "new".into();
        }
        m.handle_command(TranslateCommand::UpdateModels {
            translate: cfg.translate_provider.clone(),
            billing_only,
            live: cfg.models.active_translate_live(),
            cascade_asr: cfg.models.active_translate_cascade_asr(),
            cascade_translate: cfg.models.active_translate_cascade_translate(),
        });
        assert!(m.cascade_asr_billing_model.starts_with("[renamed]"));
        assert_eq!(*rx.borrow(), !billing_only);
        assert_eq!(m.generation == generation, billing_only);
    }
}

#[test]
fn loopback_errors_clear_old_labels_but_keep_a_queued_reattachment() {
    let mut m = manager(TranslateMode::LiveTranslate);
    let (tx, mut ui) = mpsc::unbounded_channel();
    m.ui_tx = tx;
    let playback = LoopbackStatus::PlaybackAttached {
        device_name: "耳机".into(),
        fallback: false,
    };
    let process = LoopbackStatus::ProcessAttached {
        process_name: "VRChat.exe".into(),
        pid: 22,
    };
    m.handle_audio_event(AudioEvent::SourceStatus(playback));
    m.detach_loopback();
    assert!(m.last_source_status.is_none());
    m.handle_audio_event(AudioEvent::DeviceError("activation failed".into()));
    let (tx, rx) = mpsc::channel(1);
    tx.try_send((0, AudioEvent::SourceStatus(process.clone())))
        .unwrap();
    m.audio_rx = Some(rx);
    m.handle_audio_event(AudioEvent::DeviceError("old stream failed".into()));
    let (generation, ev) = m.audio_rx.as_mut().unwrap().try_recv().unwrap();
    m.handle_capture_event(generation, ev);
    assert_eq!(m.last_source_status, Some(process));
    let mut labels = vec![];
    while let Ok(update) = ui.try_recv() {
        if let TranslateUiUpdate::SourceLabel(label) = update {
            labels.push(label);
        }
    }
    assert_eq!(labels.first().unwrap(), "设备环回 · 耳机");
    assert!(labels[1].is_empty());
    assert_eq!(labels.last().unwrap(), "VRChat.exe");
}

#[test]
fn invalid_usage_file_still_updates_asr_and_mt_totals() {
    let mut m = manager(TranslateMode::CascadeAsrMt);
    let path = std::env::temp_dir().join(format!("vrc-usage-bad-{}.json", std::process::id()));
    std::fs::write(&path, "{").unwrap();
    m.usage_store = SharedUsageStore::open(path.clone());
    let (tx, mut ui) = mpsc::unbounded_channel();
    m.ui_tx = tx;
    let usage = SttTokenUsage {
        input_tokens: 5,
        output_tokens: 2,
    };
    send(&mut m, 1, Event::AsrUsage(usage));
    m.handle_cascade_mt_msg(CascadeTranslationMsg::Done {
        generation: m.generation,
        utterance_id: "1".into(),
        translated_text: "译文".into(),
        usage,
        model: "mock-mt".into(),
    });
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{");
    std::fs::remove_file(path).unwrap();
    for expected in [7, 14] {
        let TranslateUiUpdate::UsageUpdated(snap) = ui.try_recv().unwrap() else {
            panic!("expected usage update");
        };
        assert!(snap.unsaved);
        assert_eq!(snap.session_tokens, expected);
    }
}

fn transcript(text: &str, is_final: bool) -> Event {
    Event::Transcript(SttEvent {
        sentence_id: "1".into(),
        text: text.into(),
        is_final,
    })
}

fn live_update(text: &str) -> Event {
    live_item("1", text, true)
}

fn live_item(id: &str, text: &str, is_final: bool) -> Event {
    Event::Update(TranslateEvent {
        utterance_id: id.into(),
        speaker_id: "S1".into(),
        source_lang: "en".into(),
        original_text: text.into(),
        translated_text: String::new(),
        is_final,
    })
}

#[tokio::test]
async fn finishing_live_can_only_finalize_its_own_visible_partial_once() {
    let mut m = manager(TranslateMode::LiveTranslate);
    m.handle_audio_event(AudioEvent::SpeechStart);
    send(&mut m, 1, live_item("1", "partial", false));
    m.handle_audio_event(AudioEvent::SpeechEnd);
    m.finish_idle_live();
    send(&mut m, 1, live_item("unknown", "late", true));
    m.handle_audio_event(AudioEvent::SpeechStart);
    send(&mut m, 2, live_item("1", "new", false));
    m.handle_audio_event(AudioEvent::SpeechEnd);
    let timer = m.idle_sleep_deadline.unwrap();
    let current = m.subtitles.entries()[1].clone();
    send(&mut m, 1, live_item("1", "late partial", false));
    assert_eq!(m.subtitles.entries()[0].original_text, "partial");
    send(&mut m, 1, live_update("final"));
    send(&mut m, 1, live_update("duplicate"));
    send(&mut m, 1, Event::Finished);
    assert_eq!(m.subtitles.entries().len(), 2);
    assert!(m.subtitles.entries()[0].is_final);
    assert_eq!(m.subtitles.entries()[0].original_text, "final");
    assert_eq!(m.subtitles.entries()[1], current);
    assert_eq!(m.idle_sleep_deadline, Some(timer));
    assert_eq!(m.active_live.as_ref().unwrap().session_id, 2);
}

#[tokio::test]
async fn finishing_auth_failure_latches_until_a_newer_session_proves_success() {
    for mode in [TranslateMode::LiveTranslate, TranslateMode::CascadeAsrMt] {
        for newer in [None, Some(false), Some(true)] {
            let mut m = manager(mode);
            m.handle_audio_event(AudioEvent::SpeechStart);
            m.handle_audio_event(AudioEvent::SpeechEnd);
            if mode == TranslateMode::LiveTranslate {
                m.finish_idle_live();
            }
            if let Some(connected) = newer {
                m.handle_audio_event(AudioEvent::SpeechStart);
                if connected {
                    send(&mut m, 2, Event::Connected);
                }
            }
            send(
                &mut m,
                1,
                Event::Error(SpeechError::AuthFailed {
                    code: "401".into(),
                    message: "denied".into(),
                }),
            );
            assert_eq!(m.fatal_error_latched, newer != Some(true));
            assert!(m.finishing.is_empty());
            assert!(m.reconnect_deadline.is_none());
            if newer == Some(false) {
                send(&mut m, 2, Event::Connected);
                assert!(!m.fatal_error_latched);
            }
            if newer.is_some() {
                assert!(m.speech_open);
                assert_eq!(
                    m.active_live.is_some(),
                    mode == TranslateMode::LiveTranslate
                );
                assert_eq!(
                    m.active_cascade_asr.is_some(),
                    mode == TranslateMode::CascadeAsrMt
                );
            }
        }
    }
}

#[tokio::test]
async fn live_old_terminal_cannot_touch_new_stream_or_timer() {
    for terminal in [Event::Finished, Event::Error(SpeechError::MissingApiKey)] {
        let mut m = manager(TranslateMode::LiveTranslate);
        m.handle_audio_event(AudioEvent::SpeechStart);
        send(&mut m, 1, live_update("previous"));
        m.handle_audio_event(AudioEvent::SpeechEnd);
        m.finish_idle_live();
        assert!(m.finishing.contains_key(&1));
        m.handle_audio_event(AudioEvent::SpeechStart);
        send(&mut m, 2, live_update("current"));
        m.handle_audio_event(AudioEvent::SpeechEnd);
        let deadline = m.idle_sleep_deadline.unwrap();
        m.reconnect_attempts = 2;
        send(&mut m, 1, Event::Connected);
        send(&mut m, 1, live_update("stale"));
        send(&mut m, 1, terminal);
        let active = m.active_live.as_ref().unwrap();
        assert_eq!(active.session_id, 2);
        assert!(!active.connected);
        assert_eq!(m.reconnect_attempts, 2);
        assert_eq!(m.idle_sleep_deadline, Some(deadline));
        assert!(m.finishing.is_empty());
        assert!(!m.fatal_error_latched);
        assert_eq!(m.subtitles.entries()[0].original_text, "previous");
        assert_eq!(m.subtitles.entries()[1].original_text, "current");
    }
}

#[tokio::test]
async fn clear_cancels_active_and_finishing_and_discards_queued_audio() {
    let mut m = manager(TranslateMode::LiveTranslate);
    m.handle_audio_event(AudioEvent::SpeechStart);
    let old = m.active_live.as_ref().unwrap().cancel_tx.subscribe();
    m.handle_audio_event(AudioEvent::SpeechEnd);
    m.finish_idle_live();
    assert!(!*old.borrow());
    m.handle_audio_event(AudioEvent::SpeechStart);
    let active = m.active_live.as_ref().unwrap().cancel_tx.subscribe();
    let (tx, rx) = mpsc::channel(2);
    tx.try_send((0, AudioEvent::SpeechStart)).unwrap();
    tx.try_send((0, AudioEvent::PcmFrame(vec![1; 256])))
        .unwrap();
    m.audio_rx = Some(rx);
    m.handle_command(TranslateCommand::Clear);
    assert!(*old.borrow() && *active.borrow());
    assert!(m.audio_rx.as_ref().unwrap().is_empty());
    assert!(m.finishing.is_empty() && !m.speech_open);
    m.handle_audio_event(AudioEvent::PcmFrame(vec![1; 256]));
    assert!(m.active_live.is_none());
}

#[tokio::test]
async fn capture_detach_invalidates_asr_and_mt_before_a_new_source() {
    let mut m = manager(TranslateMode::CascadeAsrMt);
    let generation = m.generation;
    let (old_source, rx) = mpsc::channel(1);
    m.audio_rx = Some(rx);
    m.handle_audio_event(AudioEvent::SpeechStart);
    send(&mut m, 1, transcript("old", true));
    let mt = m.in_flight_mt_cancels[0].subscribe();
    m.handle_audio_event(AudioEvent::SpeechEnd);
    let finishing = m.finishing[&1].subscribe();
    m.handle_audio_event(AudioEvent::SpeechStart);
    send(&mut m, 2, transcript("partial", false));
    let active = m.active_cascade_asr.as_ref().unwrap().cancel_tx.subscribe();
    m.detach_loopback();
    assert!(old_source.is_closed());
    assert!(*active.borrow() && *finishing.borrow() && *mt.borrow());
    assert!(m.partials.is_empty() && m.recent_source_context.is_empty());
    assert!(m.subtitles.entries().iter().all(|entry| entry.is_final));
    m.handle_audio_event(AudioEvent::SpeechStart);
    m.handle_cascade_mt_msg(CascadeTranslationMsg::Error {
        generation,
        utterance_id: "cas_1_1".into(),
        err: SpeechError::MissingApiKey,
    });
    m.handle_provider_event(Envelope {
        generation,
        session_id: 2,
        model: "old".into(),
        event: transcript("late", true),
    });
    assert!(!m.fatal_error_latched);
    assert_eq!(m.active_cascade_asr.as_ref().unwrap().session_id, 3);
    assert_eq!(m.subtitles.entries()[1].original_text, "partial");
    assert!(m.in_flight_mt_cancels.is_empty());
}

#[tokio::test]
async fn cascade_partial_survives_speech_end_and_overlapping_session() {
    let mut m = manager(TranslateMode::CascadeAsrMt);
    m.handle_audio_event(AudioEvent::SpeechStart);
    send(&mut m, 1, transcript("old", false));
    m.handle_audio_event(AudioEvent::SpeechEnd);
    m.handle_audio_event(AudioEvent::SpeechStart);
    send(&mut m, 2, transcript("你好", false));
    send(&mut m, 1, transcript("old tail", false));
    assert_eq!(m.subtitles.entries()[0].original_text, "old");
    send(
        &mut m,
        1,
        Event::Transcript(SttEvent {
            sentence_id: "unknown".into(),
            text: "ignore".into(),
            is_final: true,
        }),
    );
    assert_eq!(m.subtitles.entries().len(), 2);
    send(&mut m, 1, Event::Connected);
    send(&mut m, 1, Event::Finished);
    send(&mut m, 1, Event::Finished);
    send(&mut m, 1, Event::Error(SpeechError::MissingApiKey));
    assert!(!m.fatal_error_latched);
    assert!(!m.active_cascade_asr.as_ref().unwrap().connected);
    assert_eq!(m.active_cascade_asr.as_ref().unwrap().session_id, 2);
    assert_eq!(m.in_flight_mt_cancels.len(), 1);
    for _ in 0..2 {
        let msg = timeout(Duration::from_secs(2), m.mt_event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        m.handle_cascade_mt_msg(msg);
    }
    assert_eq!(m.subtitles.entries()[0].translated_text, "译:old tail");
    m.handle_audio_event(AudioEvent::SpeechEnd);
    send(&mut m, 2, Event::Finished);
    assert!(m.subtitles.entries().iter().all(|e| e.is_final));
    assert!(m.subtitles.entries()[1].single_line_original);
    assert!(m.partials.is_empty() && m.finishing.is_empty());
    assert_eq!(m.recent_source_context, ["old tail", "你好"]);
}

#[tokio::test]
async fn cascade_real_final_suppresses_partial_fallback() {
    let mut m = manager(TranslateMode::CascadeAsrMt);
    m.handle_audio_event(AudioEvent::SpeechStart);
    send(&mut m, 1, transcript("hello", false));
    m.handle_audio_event(AudioEvent::SpeechEnd);
    send(&mut m, 1, transcript("hello!", true));
    send(&mut m, 1, Event::Finished);
    assert_eq!(m.in_flight_mt_cancels.len(), 1);
    assert_eq!(m.recent_source_context, ["hello!"]);
}

#[tokio::test]
async fn bypass_resumes_on_fresh_onset_after_reload_and_uses_original_model_for_late_usage() {
    for mode in [TranslateMode::LiveTranslate, TranslateMode::CascadeAsrMt] {
        let mut m = manager(mode);
        let path = std::env::temp_dir().join(format!(
            "vrc-translate-{}-{mode:?}.json",
            std::process::id()
        ));
        m.usage_store = SharedUsageStore::open(path.clone());
        m.audio_cfg.local_vad_enabled = false;
        m.translate_cfg.cascade_asr_model.clear();
        let original = match mode {
            TranslateMode::LiveTranslate => m.translate_cfg.model.clone(),
            TranslateMode::CascadeAsrMt => vrc_core::SpeakProviderConfig::default().model,
        };
        m.handle_audio_event(AudioEvent::SpeechStart);
        let old_gen = m.generation;
        m.handle_command(TranslateCommand::UpdateProviderConfig {
            translate: TranslateProviderConfig {
                model: "replacement".into(),
                cascade_asr_model: "replacement".into(),
                ..m.translate_cfg.clone()
            },
            fallback_speak_api_key: String::new(),
        });
        m.live_provider = Arc::new(Mock);
        m.cascade_asr_provider = Arc::new(Mock);
        // Simulate an in-flight old pair arriving after the reset drain.
        m.audio_generation = 1;
        m.handle_capture_event(0, AudioEvent::SpeechStart);
        m.handle_capture_event(0, AudioEvent::PcmFrame(vec![1; 256]));
        assert!(!m.speech_open);
        assert_eq!(m.next_session_id, 1);
        m.handle_capture_event(1, AudioEvent::SpeechStart);
        assert!(m.speech_open);
        m.handle_capture_event(1, AudioEvent::PcmFrame(vec![3; 256]));
        assert!(m.speech_open);
        assert_eq!(m.next_session_id, 2);
        let usage = timeout(Duration::from_secs(2), m.event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(usage.generation, old_gen);
        m.handle_provider_event(usage);
        let snapshot = m.usage_store.snapshot();
        std::fs::remove_file(path).unwrap();
        assert_eq!(snapshot.session_by_model.len(), 1);
        assert_eq!(
            snapshot.session_by_model[&original].total_tokens(),
            if mode == TranslateMode::LiveTranslate {
                7
            } else {
                4
            }
        );
        m.handle_provider_event(Envelope {
            generation: old_gen,
            session_id: 2,
            model: original.into(),
            event: Event::Error(SpeechError::MissingApiKey),
        });
        assert!(!m.fatal_error_latched);
    }
}

#[tokio::test]
async fn provider_error_event_and_result_have_one_terminal() {
    for send_error in [false, true] {
        let mut m = manager(TranslateMode::CascadeAsrMt);
        let stream =
            Stream::<SttAudioInput>::spawn(&mut m, "test".into(), move |_, tx, _| async move {
                let err = SpeechError::Connection("offline".into());
                if send_error {
                    tx.send(SttProviderEvent::Error(err.clone())).await.unwrap();
                }
                Err(err)
            });
        m.active_cascade_asr = Some(stream);
        m.speech_open = true;
        let (replacement, _) = mpsc::channel(1);
        m.event_tx = replacement;
        let mut count = 0;
        while let Some(msg) = timeout(Duration::from_secs(2), m.event_rx.recv())
            .await
            .unwrap()
        {
            assert!(matches!(msg.event, Event::Error(_)));
            count += 1;
            m.handle_provider_event(msg);
        }
        assert_eq!(count, 1);
        assert_eq!(m.reconnect_attempts, 1);
    }
}

#[tokio::test]
async fn cascade_superseded_finishing_session_keeps_final_without_prior_partial() {
    let mut m = manager(TranslateMode::CascadeAsrMt);
    m.begin_speech();
    let first_id = m.next_session_id;
    m.handle_audio_event(AudioEvent::SpeechEnd);
    assert!(m.finishing.contains_key(&first_id));

    // A second utterance starts before the first short utterance emits any partial.
    m.begin_speech();
    assert_eq!(m.next_session_id, first_id + 1);

    send(
        &mut m,
        first_id,
        Event::Transcript(vrc_speech::SttEvent {
            sentence_id: "1".into(),
            text: "Hello there".into(),
            is_final: true,
        }),
    );

    assert!(
        m.subtitles
            .entries()
            .iter()
            .any(|e| e.original_text == "Hello there"),
        "superseded finishing session dropped its final short utterance without a prior partial"
    );
    assert!(
        !m.in_flight_mt_cancels.is_empty(),
        "final utterance from finishing session should trigger cascade MT"
    );
}

#[tokio::test]
async fn bypass_early_finished_uses_reconnect_backoff_and_budget() {
    let mut m = manager(TranslateMode::LiveTranslate);
    m.audio_cfg.local_vad_enabled = false;
    m.handle_audio_event(AudioEvent::SpeechStart);
    assert_eq!(m.next_session_id, 1);

    for _ in 0..6 {
        let active_id = m.next_session_id;
        send(&mut m, active_id, Event::Finished);
        m.handle_audio_event(AudioEvent::PcmFrame(vec![100; 256]));
    }

    assert!(
        m.reconnect_deadline.is_some() || m.next_session_id <= MAX_RECONNECT_ATTEMPTS as u64 + 1,
        "bypass early Finished must apply reconnect backoff/budget instead of spawning {} sessions immediately",
        m.next_session_id
    );
}

#[tokio::test]
async fn cascade_retraction_updates_hud_without_removing_the_next_sessions_sentence() {
    let mut m = manager(TranslateMode::CascadeAsrMt);
    m.begin_speech();
    let first = m.next_session_id;
    send(&mut m, first, transcript("noise", false));
    m.handle_audio_event(AudioEvent::SpeechEnd);
    m.begin_speech();
    let second = m.next_session_id;
    send(&mut m, second, transcript("hello", false));
    assert_eq!(m.subtitles.entries().len(), 2);

    // Both streams use sentence ID "1". Retract only the older hypothesis.
    let (tx, mut ui) = mpsc::unbounded_channel();
    m.ui_tx = tx;
    send(&mut m, first, transcript("", true));
    let TranslateUiUpdate::Subtitles { items, .. } = ui.try_recv().unwrap() else {
        panic!("expected updated subtitles after retraction");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].original_text, "hello");
    send(&mut m, first, Event::Finished);
    assert_eq!(m.subtitles.entries(), items);
    assert!(m.in_flight_mt_cancels.is_empty());

    // A final source can still look pending while MT runs; a late empty final must spare it.
    send(&mut m, second, transcript("hello", true));
    send(&mut m, second, transcript("", true));
    assert!(m.subtitles.is_pending(&format!("cas_{second}_1")));
    assert_eq!(m.in_flight_mt_cancels.len(), 1);
}

#[tokio::test]
async fn cascade_error_does_not_leave_visible_partial_stuck_unfinalized() {
    let mut m = manager(TranslateMode::CascadeAsrMt);
    m.begin_speech();
    let sid = m.next_session_id;
    send(
        &mut m,
        sid,
        Event::Transcript(vrc_speech::SttEvent {
            sentence_id: "1".into(),
            text: "Hello world".into(),
            is_final: false,
        }),
    );
    assert!(m.subtitles.is_pending(&format!("cas_{sid}_1")));

    send(
        &mut m,
        sid,
        Event::Error(SpeechError::Connection("dropped".into())),
    );

    assert!(
        !m.subtitles.is_pending(&format!("cas_{sid}_1")),
        "visible cascade partial remained stuck in pending/unfinalized state after ASR error"
    );
}

#[tokio::test]
async fn new_speech_segment_resets_reconnect_budget_after_prior_exhaustion() {
    let mut m = manager(TranslateMode::LiveTranslate);
    m.begin_speech();
    for _ in 0..MAX_RECONNECT_ATTEMPTS {
        let sid = m.next_session_id;
        send(
            &mut m,
            sid,
            Event::Error(SpeechError::Connection("transient".into())),
        );
        m.reconnect_deadline = None;
        m.ensure_session();
    }
    assert_eq!(m.reconnect_attempts, MAX_RECONNECT_ATTEMPTS);

    m.handle_audio_event(AudioEvent::SpeechEnd);
    m.handle_audio_event(AudioEvent::SpeechStart);
    let fresh_sid = m.next_session_id;
    send(
        &mut m,
        fresh_sid,
        Event::Error(SpeechError::Connection("transient".into())),
    );

    assert!(
        m.reconnect_deadline.is_some(),
        "a brand-new speech segment should get a fresh reconnect budget instead of inheriting exhausted attempts"
    );
}

/// Bug #6: Multiple sentences inside a single cascade ASR session (e.g. bypass mode or
/// long continuous speech auto-segmentation) must keep independent pending partials so
/// finalizing sentence 1 does not erase sentence 2's fallback partial.
#[tokio::test]
async fn cascade_same_session_multiple_sentences_keep_independent_partials() {
    let mut m = manager(TranslateMode::CascadeAsrMt);
    m.handle_audio_event(AudioEvent::SpeechStart);

    // Sentence 1 and Sentence 2 both emit partials within session 1.
    send(
        &mut m,
        1,
        Event::Transcript(SttEvent {
            sentence_id: "1".into(),
            text: "Hello".into(),
            is_final: false,
        }),
    );
    send(
        &mut m,
        1,
        Event::Transcript(SttEvent {
            sentence_id: "2".into(),
            text: "World".into(),
            is_final: false,
        }),
    );

    // Sentence 1 finishes while sentence 2 is still pending.
    send(
        &mut m,
        1,
        Event::Transcript(SttEvent {
            sentence_id: "1".into(),
            text: "Hello!".into(),
            is_final: true,
        }),
    );

    // Session finishes without emitting an explicit final for sentence 2.
    send(&mut m, 1, Event::Finished);

    assert_eq!(
        m.in_flight_mt_cancels.len(),
        2,
        "sentence 2's partial should still be promoted and translated when session 1 finishes"
    );
    assert!(
        m.recent_source_context.iter().any(|s| s == "World"),
        "expected promoted sentence 2 in recent_source_context, got {:?}",
        m.recent_source_context
    );
}

#[tokio::test]
async fn live_disconnect_finalizes_pending_subtitles_for_that_session() {
    let mut m = manager(TranslateMode::LiveTranslate);
    m.handle_audio_event(AudioEvent::SpeechStart);
    send(
        &mut m,
        1,
        Event::Update(TranslateEvent {
            utterance_id: "u1".into(),
            speaker_id: "S1".into(),
            source_lang: "en".into(),
            original_text: "Hello".into(),
            translated_text: "你".into(),
            is_final: false,
        }),
    );
    assert!(!m.subtitles.entries()[0].is_final);

    // Unexpected connection drop must finalize the partial instead of leaving it stuck pending.
    send(&mut m, 1, Event::Error(SpeechError::Connection("reset".into())));
    assert!(
        m.subtitles.entries()[0].is_final,
        "live subtitle should be finalized after session disconnect"
    );
}

#[tokio::test]
async fn cascade_fatal_mt_error_stops_active_asr_immediately() {
    let mut m = manager(TranslateMode::CascadeAsrMt);
    m.handle_audio_event(AudioEvent::SpeechStart);
    send(
        &mut m,
        1,
        Event::Transcript(SttEvent {
            sentence_id: "1".into(),
            text: "Hello".into(),
            is_final: true,
        }),
    );
    assert!(m.active_cascade_asr.is_some());

    m.handle_cascade_mt_msg(CascadeTranslationMsg::Error {
        generation: m.generation,
        utterance_id: "cas_1_1".into(),
        err: SpeechError::AuthFailed {
            code: "401".into(),
            message: "invalid api key".into(),
        },
    });

    assert!(m.fatal_error_latched);
    assert!(
        m.active_cascade_asr.is_none(),
        "fatal MT error must cancel and stop active cascade ASR"
    );
    assert!(m.finishing.is_empty());
    assert!(m.in_flight_mt_cancels.is_empty());
}

#[tokio::test]
async fn cascade_finishing_session_keeps_second_short_final_after_prior_final() {
    let mut m = manager(TranslateMode::CascadeAsrMt);
    m.begin_speech();
    let first_id = m.next_session_id;
    // Sentence 1 finalized before SpeechEnd.
    send(
        &mut m,
        first_id,
        Event::Transcript(SttEvent {
            sentence_id: "1".into(),
            text: "First sentence".into(),
            is_final: true,
        }),
    );
    m.handle_audio_event(AudioEvent::SpeechEnd);
    // A second session starts while session 1 is still finishing.
    m.begin_speech();
    assert_eq!(m.next_session_id, first_id + 1);

    // Session 1 flushes a trailing short 2nd sentence with no prior partial.
    send(
        &mut m,
        first_id,
        Event::Transcript(SttEvent {
            sentence_id: "2".into(),
            text: "Thanks".into(),
            is_final: true,
        }),
    );

    assert!(
        m.subtitles
            .entries()
            .iter()
            .any(|e| e.original_text == "Thanks"),
        "trailing short 2nd sentence from finishing session must not be dropped"
    );
}

#[tokio::test]
async fn cascade_unavailable_mt_surfaces_status_while_unset_mt_stays_allowed() {
    let mut m = manager(TranslateMode::CascadeAsrMt);

    let mut reg = vrc_core::ModelRegistry::default();
    reg.bailian_mut().unwrap().api_key = "sk-bailian".into();
    let ready_asr = reg.active_translate_cascade_asr().unwrap();

    // Explicitly opting out of cascade translation (`None`) is allowed (ASR-only subtitles).
    m.set_resolved_model_state(None, Some(&ready_asr), None);
    assert_eq!(m.active_mode_unavailable_status(), None);

    // Selecting a translation model whose provider lacks an API key surfaces an explicit status.
    let mut relay = vrc_core::ProviderConfig::new_from_preset(
        "relay-1".into(),
        vrc_core::ProviderPreset::OpenAiCompatible,
        Some("中转".into()),
    );
    relay.models.push(vrc_core::ModelConfig {
        id: "gpt-4o-mini".into(),
        capability: vrc_core::ModelCapability::Translate,
        model_name: "gpt-4o-mini".into(),
        display_name: String::new(),
        protocol: vrc_core::ModelProtocol::OpenAiChat,
        endpoint_override: String::new(),
        disable_thinking: false,
        description: String::new(),
        builtin: false,
    });
    reg.providers.push(relay.clone());
    let missing_key_mt = reg.resolve("relay-1::gpt-4o-mini").unwrap();
    m.set_resolved_model_state(None, Some(&ready_asr), Some(&missing_key_mt));
    let (status, detail) = m
        .active_mode_unavailable_status()
        .expect("missing key status");
    assert_eq!(status, "未配翻译 Key");
    assert!(detail.contains("API Key"));

    // Selecting a translation model whose provider is disabled surfaces a disabled-provider status.
    relay.api_key = "sk-relay".into();
    relay.enabled = false;
    *reg.provider_mut("relay-1").unwrap() = relay;
    let disabled_mt = reg.resolve("relay-1::gpt-4o-mini").unwrap();
    m.set_resolved_model_state(None, Some(&ready_asr), Some(&disabled_mt));
    let (status, detail) = m
        .active_mode_unavailable_status()
        .expect("disabled provider status");
    assert_eq!(status, "翻译服务商已禁用");
    assert!(detail.contains("已禁用"));
}

#[test]
fn provider_error_emits_detailed_footer_and_recovery_clears_it() {
    let mut m = manager(TranslateMode::LiveTranslate);
    let (tx, mut ui_rx) = mpsc::unbounded_channel();
    m.ui_tx = tx;
    m.speech_open = true;
    m.handle_provider_error(
        1,
        true,
        SpeechError::TaskFailed {
            code: "Arrearage".into(),
            message: "Account balance insufficient".into(),
        },
    );

    let mut last_status = None;
    while let Ok(ev) = ui_rx.try_recv() {
        if let TranslateUiUpdate::Status {
            text,
            level,
            error_detail,
            ..
        } = ev
        {
            last_status = Some((text, level, error_detail));
        }
    }
    let (text, level, detail) = last_status.expect("fatal error status");
    assert_eq!(text, "权限/余额异常");
    assert_eq!(level, 3);
    assert!(detail.contains("Arrearage"));
    assert!(detail.contains("Account balance insufficient"));

    // Returning to idle clears error_detail so the footer reverts to normal hints.
    m.fatal_error_latched = false;
    m.emit_idle_status();
    let mut cleared = None;
    while let Ok(ev) = ui_rx.try_recv() {
        if let TranslateUiUpdate::Status {
            level,
            error_detail,
            ..
        } = ev
        {
            cleared = Some((level, error_detail));
        }
    }
    assert_eq!(cleared, Some((0, String::new())));
}
