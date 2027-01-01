//! Async rate-limited OSC delivery loop for the shared Chatbox bubble pool.

use std::collections::VecDeque;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{info, warn};
use vrc_core::{OscClient, OscConfig, SharedHistoryStore};

use super::state::{CHATBOX_RETENTION, ChatboxPoolState, ChatboxUtterance};

/// Messages routed into the shared OSC Chatbox bubble pool worker.
pub enum ChatboxPoolMsg {
    /// Queue a confirmed Speak utterance (highest priority; plays VRChat notification SFX).
    SpeakSend(QueuedSpeakText),
    /// Clear Speak merge history and drop cancelled queued Speak items without wiping the bubble.
    SpeakReset,
    /// Update VRChat `/chatbox/typing` indicator (owned exclusively by Speak).
    Typing(bool),
    /// Push a finalized Translate subtitle line (ignored when disabled or Speak is preempting).
    TranslatePush(String),
    /// Toggle Translate OSC synchronization; disabling schedules a silent bubble clear when active.
    SetTranslateSync(bool),
    /// Terminate the pool loop immediately without waiting for cooldown timers.
    Shutdown,
}

/// Non-blocking notifications emitted by the pool worker (consumed by `--preview`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatboxPoolEvent {
    /// A `/chatbox/input` packet was dispatched (`""` when explicitly clearing the bubble).
    Sent(String),
    /// A `/chatbox/typing` state update was dispatched.
    Typing(bool),
}

/// Confirmed Speak payload awaiting OSC rate-limit dispatch and cancellation check.
pub struct QueuedSpeakText {
    text: ChatboxUtterance,
    /// Original utterance retained for local history even when `translation_only` strips `text.orig`.
    history_orig: String,
    translation_only: bool,
    cancelled: watch::Receiver<bool>,
}

impl QueuedSpeakText {
    /// Construct a queued Speak utterance carrying cancellation state and local history metadata.
    pub fn new(
        text: ChatboxUtterance,
        history_orig: String,
        translation_only: bool,
        cancelled: watch::Receiver<bool>,
    ) -> Self {
        Self {
            text,
            history_orig,
            translation_only,
            cancelled,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(text: ChatboxUtterance, cancelled: watch::Receiver<bool>) -> Self {
        let history_orig = text.orig.clone();
        Self::new(text, history_orig, false, cancelled)
    }

    /// Compose against only successful writes, after cooldown. The cancellation read lock
    /// orders the synchronous UDP write against Clear/Close; never hold it across an await.
    pub(crate) fn write_to<E>(
        self,
        pool: &mut ChatboxPoolState,
        now: Instant,
        write: impl FnOnce(&str) -> Result<(), E>,
    ) -> Result<Option<String>, E> {
        let mut next = pool.clone();
        let Some(payload) = next.compose_speak_at(self.text, now) else {
            return Ok(None);
        };
        let cancelled = self.cancelled.borrow();
        if *cancelled {
            return Ok(None);
        }
        write(&payload)?;
        *pool = next;
        Ok(Some(payload))
    }
}

/// Run the rate-limited shared OSC Chatbox pool loop on the background Tokio runtime.
///
/// Control messages (`SpeakReset`, `Typing`, `SetTranslateSync`, `TranslatePush`, `Shutdown`)
/// are processed immediately even during the 1.5s VRChat cooldown so Translate arrivals coalesce
/// cleanly and cancelling sync never gets silently dropped by rate limiting.
pub async fn run_chatbox_pool(
    osc_cfg: OscConfig,
    mut rx: mpsc::UnboundedReceiver<ChatboxPoolMsg>,
    event_tx: Option<mpsc::UnboundedSender<ChatboxPoolEvent>>,
    history_store: Option<SharedHistoryStore>,
) {
    let mut state = ChatboxPoolState::new(osc_cfg.max_chars_per_message, CHATBOX_RETENTION);
    let mut client = match OscClient::new(osc_cfg) {
        Ok(c) => c,
        Err(err) => {
            warn!(%err, "Failed to create background OscClient for ChatboxPool");
            return;
        }
    };
    let mut last_typing: Option<bool> = None;
    let mut pending_speak: VecDeque<QueuedSpeakText> = VecDeque::new();
    let mut translate_dirty = false;
    let mut pending_clear_bubble = false;
    let mut rx_closed = false;

    loop {
        while pending_speak.front().is_some_and(|t| *t.cancelled.borrow()) {
            pending_speak.pop_front();
        }

        let has_pending_work =
            !pending_speak.is_empty() || pending_clear_bubble || translate_dirty;

        if has_pending_work && client.remaining_cooldown().is_zero() {
            let now = Instant::now();
            if let Some(item) = pending_speak.pop_front() {
                if dispatch_speak_item(
                    item,
                    now,
                    &mut state,
                    &mut client,
                    &mut last_typing,
                    event_tx.as_ref(),
                    history_store.as_ref(),
                ) {
                    translate_dirty = false;
                    pending_clear_bubble = false;
                }
                continue;
            }
            if pending_clear_bubble {
                pending_clear_bubble = false;
                if !state.is_speak_active(now) {
                    match client.send_chatbox_input_with_sfx("", true, false) {
                        Ok(()) => {
                            state.clear_translate_sent_marker();
                            if let Some(tx) = &event_tx {
                                let _ = tx.send(ChatboxPoolEvent::Sent(String::new()));
                            }
                            info!("Cleared VRChat OSC chatbox bubble silently");
                        }
                        Err(err) => warn!(%err, "Failed to clear OSC /chatbox/input bubble"),
                    }
                }
                continue;
            }
            if translate_dirty {
                translate_dirty = false;
                if let Some(payload) = state.render_translate_at(now) {
                    match client.send_chatbox_input_with_sfx(&payload, true, false) {
                        Ok(()) => {
                            state.mark_translate_sent(now);
                            if let Some(tx) = &event_tx {
                                let _ = tx.send(ChatboxPoolEvent::Sent(payload));
                            }
                            info!("Sent Translate text to VRChat OSC silently");
                        }
                        Err(err) => warn!(%err, "Failed to send Translate OSC /chatbox/input"),
                    }
                }
                continue;
            }
        }

        if rx_closed && !has_pending_work {
            break;
        }

        let cooldown_fut = async {
            if has_pending_work {
                let wait = client.remaining_cooldown();
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
            } else {
                std::future::pending::<()>().await;
            }
        };

        tokio::select! {
            biased;
            maybe_msg = rx.recv(), if !rx_closed => {
                match maybe_msg {
                    Some(ChatboxPoolMsg::SpeakReset) => {
                        state.reset_speak();
                        pending_speak.retain(|t| !*t.cancelled.borrow());
                    }
                    Some(ChatboxPoolMsg::Typing(typing)) => {
                        if last_typing == Some(typing) {
                            continue;
                        }
                        if let Err(err) = client.send_typing(typing) {
                            warn!(%err, "Failed to send OSC /chatbox/typing");
                        } else {
                            last_typing = Some(typing);
                            if let Some(tx) = &event_tx {
                                let _ = tx.send(ChatboxPoolEvent::Typing(typing));
                            }
                        }
                    }
                    Some(ChatboxPoolMsg::SpeakSend(item)) => {
                        if !*item.cancelled.borrow() {
                            pending_speak.push_back(item);
                        }
                    }
                    Some(ChatboxPoolMsg::TranslatePush(text)) => {
                        if state.push_translate_at(&text, Instant::now()) {
                            translate_dirty = true;
                        }
                    }
                    Some(ChatboxPoolMsg::SetTranslateSync(enabled)) => {
                        let now = Instant::now();
                        if enabled {
                            state.set_translate_sync(true, now);
                            pending_clear_bubble = false;
                            translate_dirty = false;
                        } else {
                            translate_dirty = false;
                            if state.set_translate_sync(false, now) {
                                pending_clear_bubble = true;
                            }
                        }
                    }
                    Some(ChatboxPoolMsg::Shutdown) => {
                        break;
                    }
                    None => {
                        rx_closed = true;
                    }
                }
            }
            _ = cooldown_fut => {}
        }
    }
}

fn dispatch_speak_item(
    item: QueuedSpeakText,
    now: Instant,
    state: &mut ChatboxPoolState,
    client: &mut OscClient,
    last_typing: &mut Option<bool>,
    event_tx: Option<&mpsc::UnboundedSender<ChatboxPoolEvent>>,
    history_store: Option<&SharedHistoryStore>,
) -> bool {
    if *item.cancelled.borrow() {
        return false;
    }
    let history_orig = item.history_orig.clone();
    let history_translations: Vec<(String, String)> = item
        .text
        .translations
        .iter()
        .map(|(lang, translated)| ((*lang).to_string(), translated.clone()))
        .collect();
    let translation_only = item.translation_only;
    match item.write_to(state, now, |payload| client.send_chatbox_input(payload, true)) {
        Ok(Some(payload)) => {
            info!(
                chars = payload.chars().count(),
                "Sent Speak text to VRChat OSC"
            );
            if let Some(store) = history_store {
                store.record_speak(&history_orig, &history_translations, translation_only);
            }
            if let Some(tx) = event_tx {
                let _ = tx.send(ChatboxPoolEvent::Sent(payload));
            }
            if *last_typing != Some(false) && client.send_typing(false).is_ok() {
                *last_typing = Some(false);
                if let Some(tx) = event_tx {
                    let _ = tx.send(ChatboxPoolEvent::Typing(false));
                }
            }
            true
        }
        Ok(None) => false,
        Err(err) => {
            warn!(%err, "Failed to send OSC /chatbox/input");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;
    use std::time::Duration;
    use vrc_core::HistoryKind;
    use vrc_core::osc::{encode_chatbox_input, encode_chatbox_input_with_sfx};

    async fn recv_raw_packet(socket: &tokio::net::UdpSocket) -> Vec<u8> {
        let mut buf = [0u8; 2048];
        let len = tokio::time::timeout(Duration::from_secs(2), socket.recv(&mut buf))
            .await
            .expect("timed out waiting for OSC packet")
            .expect("udp recv");
        buf[..len].to_vec()
    }

    #[tokio::test]
    async fn pool_records_speak_history_skips_cancelled_and_sends_translate_silently() {
        let listener = UdpSocket::bind("127.0.0.1:0").expect("bind loopback udp");
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let rx_sock = tokio::net::UdpSocket::from_std(listener).unwrap();

        let dir = std::env::temp_dir().join(format!(
            "vrc-pool-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = SharedHistoryStore::open(dir.clone(), true, 30);

        let osc_cfg = OscConfig {
            host: "127.0.0.1".into(),
            port,
            send_typing_indicator: false,
            auto_send: false,
            max_chars_per_message: 144,
            min_send_interval_ms: 0,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let handle = tokio::spawn(run_chatbox_pool(osc_cfg, rx, Some(ev_tx), Some(store.clone())));

        let (_c_tx, c_rx) = watch::channel(false);
        tx.send(ChatboxPoolMsg::SpeakSend(QueuedSpeakText::new(
            ChatboxUtterance::new("你好世界", &[("en", "Hello world".into())]),
            "你好世界".into(),
            false,
            c_rx.clone(),
        )))
        .unwrap();
        let pkt = recv_raw_packet(&rx_sock).await;
        assert_eq!(
            pkt,
            encode_chatbox_input("Hello world\n你好世界", true).unwrap()
        );

        // Cancelled item must not be sent or recorded.
        let (_dead_tx, dead_rx) = watch::channel(true);
        tx.send(ChatboxPoolMsg::SpeakSend(QueuedSpeakText::for_test(
            ChatboxUtterance::new("不应写入", &[]),
            dead_rx,
        )))
        .unwrap();

        // Translation-only Speak send preserves local original text.
        tx.send(ChatboxPoolMsg::SpeakSend(QueuedSpeakText::new(
            ChatboxUtterance::new("", &[("ja", "こんにちは".into())]),
            "仅本地可见原文".into(),
            true,
            c_rx,
        )))
        .unwrap();
        let pkt2 = recv_raw_packet(&rx_sock).await;
        assert_eq!(
            pkt2,
            encode_chatbox_input("Hello world\nこんにちは\n你好世界", true).unwrap()
        );

        drop(tx);
        handle.await.unwrap();

        let mut sent = Vec::new();
        while let Ok(ev) = ev_rx.try_recv() {
            if let ChatboxPoolEvent::Sent(p) = ev {
                sent.push(p);
            }
        }
        assert_eq!(sent.len(), 2);

        let dates = store.list_dates();
        assert_eq!(dates.len(), 1);
        let entries = store.read_date(&dates[0]);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, HistoryKind::Speak);
        assert_eq!(entries[0].original_text, "你好世界");
        assert!(!entries[0].translation_only);
        assert_eq!(entries[1].original_text, "仅本地可见原文");
        assert!(entries[1].translation_only);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn translate_sync_coalesces_during_cooldown_and_clears_silently_on_disable() {
        let listener = UdpSocket::bind("127.0.0.1:0").expect("bind loopback udp");
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let rx_sock = tokio::net::UdpSocket::from_std(listener).unwrap();

        let osc_cfg = OscConfig {
            host: "127.0.0.1".into(),
            port,
            send_typing_indicator: false,
            auto_send: false,
            max_chars_per_message: 144,
            min_send_interval_ms: 120,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let handle = tokio::spawn(run_chatbox_pool(osc_cfg, rx, Some(ev_tx), None));

        tx.send(ChatboxPoolMsg::SetTranslateSync(true)).unwrap();
        tx.send(ChatboxPoolMsg::TranslatePush("第一句".into())).unwrap();
        let pkt = recv_raw_packet(&rx_sock).await;
        assert_eq!(
            pkt,
            encode_chatbox_input_with_sfx("第一句", true, false).unwrap()
        );

        // Two rapid pushes during cooldown coalesce into one merged packet.
        tx.send(ChatboxPoolMsg::TranslatePush("第二句".into())).unwrap();
        tx.send(ChatboxPoolMsg::TranslatePush("第三句".into())).unwrap();
        let pkt = recv_raw_packet(&rx_sock).await;
        assert_eq!(
            pkt,
            encode_chatbox_input_with_sfx("第一句\n第二句\n第三句", true, false).unwrap()
        );

        // Disabling immediately during cooldown defers the silent empty clear until cooldown ends.
        tx.send(ChatboxPoolMsg::SetTranslateSync(false)).unwrap();
        let pkt = recv_raw_packet(&rx_sock).await;
        assert_eq!(pkt, encode_chatbox_input_with_sfx("", true, false).unwrap());

        let _ = tx.send(ChatboxPoolMsg::Shutdown);
        handle.await.unwrap();

        let mut sent = Vec::new();
        while let Ok(ev) = ev_rx.try_recv() {
            if let ChatboxPoolEvent::Sent(p) = ev {
                sent.push(p);
            }
        }
        assert_eq!(sent, vec!["第一句", "第一句\n第二句\n第三句", ""]);
    }

    #[tokio::test]
    async fn speak_arrival_during_cooldown_cancels_pending_translate_clear() {
        let listener = UdpSocket::bind("127.0.0.1:0").expect("bind loopback udp");
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let rx_sock = tokio::net::UdpSocket::from_std(listener).unwrap();

        let osc_cfg = OscConfig {
            host: "127.0.0.1".into(),
            port,
            send_typing_indicator: false,
            auto_send: false,
            max_chars_per_message: 144,
            min_send_interval_ms: 120,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        let handle = tokio::spawn(run_chatbox_pool(osc_cfg, rx, Some(ev_tx), None));

        tx.send(ChatboxPoolMsg::SetTranslateSync(true)).unwrap();
        tx.send(ChatboxPoolMsg::TranslatePush("对方说".into())).unwrap();
        let _ = recv_raw_packet(&rx_sock).await;

        // Uncheck sync during cooldown, then immediately send Speak before cooldown elapses.
        tx.send(ChatboxPoolMsg::SetTranslateSync(false)).unwrap();
        let (_c_tx, c_rx) = watch::channel(false);
        tx.send(ChatboxPoolMsg::SpeakSend(QueuedSpeakText::for_test(
            ChatboxUtterance::new("我抢占了", &[]),
            c_rx,
        )))
        .unwrap();
        let pkt = recv_raw_packet(&rx_sock).await;
        assert_eq!(pkt, encode_chatbox_input("我抢占了", true).unwrap());

        let _ = tx.send(ChatboxPoolMsg::Shutdown);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_speak_during_cooldown_preserves_pending_translate_clear() {
        let listener = UdpSocket::bind("127.0.0.1:0").expect("bind loopback udp");
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let rx_sock = tokio::net::UdpSocket::from_std(listener).unwrap();

        let osc_cfg = OscConfig {
            host: "127.0.0.1".into(),
            port,
            send_typing_indicator: false,
            auto_send: false,
            max_chars_per_message: 144,
            min_send_interval_ms: 120,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let handle = tokio::spawn(run_chatbox_pool(osc_cfg, rx, None, None));

        tx.send(ChatboxPoolMsg::SetTranslateSync(true)).unwrap();
        tx.send(ChatboxPoolMsg::TranslatePush("待清除字幕".into())).unwrap();
        let _ = recv_raw_packet(&rx_sock).await;

        // Disable sync during cooldown, enqueue a Speak message, then cancel it via SpeakReset.
        tx.send(ChatboxPoolMsg::SetTranslateSync(false)).unwrap();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        tx.send(ChatboxPoolMsg::SpeakSend(QueuedSpeakText::for_test(
            ChatboxUtterance::new("将被撤回", &[]),
            cancel_rx,
        )))
        .unwrap();
        let _ = cancel_tx.send(true);
        tx.send(ChatboxPoolMsg::SpeakReset).unwrap();

        // Deferred silent clear MUST still be dispatched once cooldown expires.
        let pkt = recv_raw_packet(&rx_sock).await;
        assert_eq!(pkt, encode_chatbox_input_with_sfx("", true, false).unwrap());

        let _ = tx.send(ChatboxPoolMsg::Shutdown);
        handle.await.unwrap();
    }
}
