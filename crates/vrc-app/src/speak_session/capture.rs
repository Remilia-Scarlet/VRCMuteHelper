//! The microphone handle, tagged receiver and reset boundary live and retire together.

use tokio::sync::mpsc;
use tracing::warn;
use vrc_audio::{AudioEvent, MicCaptureHandle, start_tagged_mic_capture_with_tap};
use vrc_core::AudioConfig;
use vrc_speech::format_hud_error_detail;

type Receiver = mpsc::Receiver<(usize, AudioEvent)>;
enum State {
    Stopped,
    Running {
        handle: MicCaptureHandle,
        rx: Receiver,
        error: Option<String>,
    },
    Failed(String),
    #[cfg(test)]
    Simulated(Option<Receiver>, Option<String>),
}

pub(super) struct MicCapture {
    pub(super) config: AudioConfig,
    state: State,
    pub(super) generation: usize,
}

impl MicCapture {
    pub(super) fn new(config: AudioConfig) -> Self {
        Self {
            config,
            state: State::Stopped,
            generation: 0,
        }
    }

    pub(super) fn listening(&self) -> bool {
        !matches!(self.state, State::Stopped)
    }

    pub(super) fn running(&self) -> bool {
        matches!(self.state, State::Running { .. })
    }

    pub(super) fn error(&self) -> Option<&str> {
        match &self.state {
            State::Stopped => None,
            State::Failed(msg) => Some(msg),
            State::Running { error, .. } => error.as_deref(),
            #[cfg(test)]
            State::Simulated(_, error) => error.as_deref(),
        }
    }

    pub(super) fn stream_error(&mut self, detail: Option<String>) {
        match &mut self.state {
            State::Running { error, .. } => *error = detail,
            #[cfg(test)]
            State::Simulated(_, error) => *error = detail,
            _ => {}
        }
    }

    #[cfg(test)]
    pub(super) fn simulate(&mut self, rx: Option<Receiver>) {
        self.state = State::Simulated(rx, None);
    }

    pub(super) fn stop(&mut self) {
        self.state = State::Stopped;
        crate::debug_audio::clear_speak_origin_ring();
    }

    pub(super) fn disconnect(&mut self) {
        self.state =
            State::Failed("麦克风音频流已断开，请检查设备连接或在设置中重新选择麦克风".into());
    }

    pub(super) fn open(&mut self) -> Option<String> {
        self.stop();
        let (tx, rx) = mpsc::channel(128);
        let raw_tap = crate::debug_audio::speak_raw_tap();
        match start_tagged_mic_capture_with_tap(&self.config, tx, raw_tap) {
            Ok(handle) => {
                self.generation = 0;
                let name = handle.device_name().to_string();
                self.state = State::Running {
                    handle,
                    rx,
                    error: None,
                };
                Some(name)
            }
            Err(err) => {
                warn!(%err, "Failed to open microphone capture");
                self.state =
                    State::Failed(format_hud_error_detail(&format!("麦克风打开失败：{err}")));
                None
            }
        }
    }

    pub(super) fn reset_generation(&mut self) {
        // A one-time drain could discard the next onset or miss late packets.
        if let State::Running { handle, .. } = &self.state {
            self.generation = handle.reset_generation();
        }
    }

    pub(super) fn accepts(&self, generation: usize, event: &AudioEvent) -> bool {
        generation >= self.generation || matches!(event, AudioEvent::DeviceError(_))
    }

    pub(super) async fn recv(&mut self) -> Option<(usize, AudioEvent)> {
        match &mut self.state {
            State::Running { rx, .. } => rx.recv().await,
            #[cfg(test)]
            State::Simulated(Some(rx), _) => rx.recv().await,
            _ => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn device_errors_survive_epoch_changes_and_disconnect_retires_receiver() {
        let mut mic = MicCapture::new(Default::default());
        let (tx, rx) = mpsc::channel(1);
        mic.simulate(Some(rx));
        mic.generation = 4;
        assert!(mic.accepts(3, &AudioEvent::DeviceError("lost".into())));
        assert!(!mic.accepts(3, &AudioEvent::SpeechEnd));
        mic.disconnect();
        assert!(tx.is_closed() && mic.listening() && mic.error().is_some());
        mic.stop();
        assert!(!mic.listening() && mic.error().is_none());
    }
}
