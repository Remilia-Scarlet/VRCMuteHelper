//! Target process-tree WASAPI loopback worker (default `VRChat.exe`) with 50 ms silence pump.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{debug, info};
use vrc_core::AudioConfig;
pub use vrc_platform::process::{
    find_process_id_by_name, find_process_ids_by_name, is_process_alive,
};
use vrc_platform::wasapi::{PollOutcome, ProcessLoopbackStream};

use super::LoopbackStatus;
use crate::output::{AudioOutput, CaptureEvent};
use crate::pipeline::CapturePipeline;
use crate::{AudioError, AudioEvent};

const PROCESS_ALIVE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const CAPTURE_SAMPLE_RATE: u32 = 48_000;
const CAPTURE_CHANNELS: u16 = 2;

trait PacketStream {
    fn poll_packets(
        &mut self,
        timeout_ms: u32,
        on_packet: impl FnMut(&[f32]),
    ) -> Result<PollOutcome, String>;

    fn discard_buffered_packets(&mut self) -> Result<usize, String>;
}

impl PacketStream for ProcessLoopbackStream {
    fn poll_packets(
        &mut self,
        timeout_ms: u32,
        on_packet: impl FnMut(&[f32]),
    ) -> Result<PollOutcome, String> {
        ProcessLoopbackStream::poll_packets(self, timeout_ms, on_packet)
    }

    fn discard_buffered_packets(&mut self) -> Result<usize, String> {
        ProcessLoopbackStream::discard_buffered_packets(self)
    }
}

/// Attach to `pid` and stream process-tree loopback audio until `stop_flag` is set, the
/// process exits, or an unrecoverable audio client error occurs.
pub fn capture_pid_until_exit(
    process_name: &str,
    pid: u32,
    audio_cfg: &AudioConfig,
    stop_flag: &AtomicBool,
    generation: Arc<AtomicUsize>,
    output: &mut AudioOutput<impl CaptureEvent>,
) -> Result<(), AudioError> {
    let mut stream = ProcessLoopbackStream::open(pid, CAPTURE_SAMPLE_RATE, CAPTURE_CHANNELS)
        .map_err(AudioError::Loopback)?;

    let pipeline = CapturePipeline::new(
        CAPTURE_SAMPLE_RATE,
        CAPTURE_CHANNELS,
        audio_cfg,
        generation.clone(),
    )?;

    stream.start().map_err(AudioError::Loopback)?;

    let loop_res = capture_stream_until_exit(
        process_name,
        pid,
        pipeline,
        stop_flag,
        generation,
        output,
        &mut stream,
        is_process_alive,
        PROCESS_ALIVE_CHECK_INTERVAL,
    );

    drop(stream);
    debug!(process = %process_name, pid, "WASAPI process loopback stopped");
    loop_res
}

fn sync_generation<S: PacketStream>(
    synced_generation: &mut usize,
    pipeline: &mut CapturePipeline,
    generation: &AtomicUsize,
    stop_flag: &AtomicBool,
    output: &mut AudioOutput<impl CaptureEvent>,
    stream: &mut S,
) -> Result<bool, AudioError> {
    // Sync `output` even when `generation` has not changed since `CapturePipeline::new`,
    // because `output` can be inherited from an earlier attached PID.
    if *synced_generation == generation.load(Ordering::Acquire) {
        pipeline.check_reset(output);
        return Ok(false);
    }
    while *synced_generation != generation.load(Ordering::Acquire) {
        if stop_flag.load(Ordering::Acquire) || output.is_closed() {
            return Ok(true);
        }
        pipeline.check_reset(output);
        stream
            .discard_buffered_packets()
            .map_err(AudioError::Loopback)?;
        *synced_generation = pipeline.applied_generation();
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
fn capture_stream_until_exit<S: PacketStream>(
    process_name: &str,
    pid: u32,
    mut pipeline: CapturePipeline,
    stop_flag: &AtomicBool,
    generation: Arc<AtomicUsize>,
    output: &mut AudioOutput<impl CaptureEvent>,
    stream: &mut S,
    mut alive_check: impl FnMut(u32) -> bool,
    alive_check_interval: Duration,
) -> Result<(), AudioError> {
    let mut synced_generation = pipeline.applied_generation();
    if sync_generation(
        &mut synced_generation,
        &mut pipeline,
        &generation,
        stop_flag,
        output,
        stream,
    )? {
        return Ok(());
    }
    output.emit(AudioEvent::SourceStatus(LoopbackStatus::ProcessAttached {
        process_name: process_name.to_string(),
        pid,
    }));
    info!(process = %process_name, pid, "WASAPI process loopback capture started");

    let mut last_alive_check = Instant::now();

    loop {
        if stop_flag.load(Ordering::Acquire) || output.is_closed() {
            return Ok(());
        }

        // Before waiting for or draining packets, if `generation` advanced since the last
        // synced epoch, reset the pipeline and discard any pre-reset audio still queued in
        // the WASAPI shared ring buffer so it cannot be stamped with the new generation.
        if sync_generation(
            &mut synced_generation,
            &mut pipeline,
            &generation,
            stop_flag,
            output,
            stream,
        )? {
            return Ok(());
        }
        output.retry_boundaries();

        if last_alive_check.elapsed() >= alive_check_interval {
            last_alive_check = Instant::now();
            if !alive_check(pid) {
                info!(process = %process_name, pid, "Target process exited; detaching loopback");
                return Ok(());
            }
        }

        // Freeze the epoch before polling so packets already buffered when a reset happens
        // during `WaitForSingleObject` or mid-drain are rejected as stale instead of being
        // stamped with the new generation inside the callback.
        let poll_generation = synced_generation;
        let outcome = stream
            .poll_packets(50, |samples| {
                pipeline.process_packet(poll_generation, samples, output);
            })
            .map_err(AudioError::Loopback)?;

        if outcome == PollOutcome::Timeout
            && generation.load(Ordering::Acquire) == poll_generation
        {
            // Timed out waiting for audio event: if VAD was mid-speech, inject silence so
            // Hangover closes cleanly when the game stops producing audio.
            pipeline.pump_silence_ms(50, output);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use tokio::sync::mpsc;

    /// 60 ms of constant stereo audio at 48 kHz (2880 stereo frames = 5760 interleaved samples),
    /// long enough to flush the 48 kHz -> 16 kHz FFT resampler past its initial filter delay.
    fn stereo_frame(value: f32) -> Vec<f32> {
        vec![value; 2880 * 2]
    }

    enum Step {
        Packets {
            /// Optional hook invoked right before delivering queued packets (simulates reset
            /// happening during `WaitForSingleObject` or mid-drain).
            on_enter: Option<Box<dyn FnOnce()>>,
            /// Packets already sitting in the WASAPI ring buffer for this poll cycle.
            packets: Vec<Vec<f32>>,
        },
        Timeout {
            on_enter: Option<Box<dyn FnOnce()>>,
        },
    }

    struct MockStream {
        buffered: VecDeque<Vec<f32>>,
        steps: VecDeque<Step>,
        discard_calls: usize,
        discarded_packets: usize,
        discard_error: Option<String>,
        stop_on_empty: Arc<AtomicBool>,
    }

    impl MockStream {
        fn new(stop_on_empty: Arc<AtomicBool>) -> Self {
            Self {
                buffered: VecDeque::new(),
                steps: VecDeque::new(),
                discard_calls: 0,
                discarded_packets: 0,
                discard_error: None,
                stop_on_empty,
            }
        }
    }

    impl PacketStream for MockStream {
        fn poll_packets(
            &mut self,
            _timeout_ms: u32,
            mut on_packet: impl FnMut(&[f32]),
        ) -> Result<PollOutcome, String> {
            // Drain any pre-existing buffered packets first if not discarded.
            if !self.buffered.is_empty() {
                while let Some(pkt) = self.buffered.pop_front() {
                    on_packet(&pkt);
                }
                if self.steps.is_empty() {
                    self.stop_on_empty.store(true, Ordering::Release);
                }
                return Ok(PollOutcome::Packets);
            }
            let Some(step) = self.steps.pop_front() else {
                self.stop_on_empty.store(true, Ordering::Release);
                return Ok(PollOutcome::Timeout);
            };
            let outcome = match step {
                Step::Packets { on_enter, packets } => {
                    if let Some(hook) = on_enter {
                        hook();
                    }
                    for pkt in packets {
                        on_packet(&pkt);
                    }
                    PollOutcome::Packets
                }
                Step::Timeout { on_enter } => {
                    if let Some(hook) = on_enter {
                        hook();
                    }
                    PollOutcome::Timeout
                }
            };
            if self.steps.is_empty() && self.buffered.is_empty() {
                self.stop_on_empty.store(true, Ordering::Release);
            }
            Ok(outcome)
        }

        fn discard_buffered_packets(&mut self) -> Result<usize, String> {
            self.discard_calls += 1;
            if let Some(err) = self.discard_error.take() {
                return Err(err);
            }
            let count = self.buffered.len();
            self.buffered.clear();
            self.discarded_packets += count;
            Ok(count)
        }
    }

    fn bypass_cfg() -> AudioConfig {
        AudioConfig {
            local_vad_enabled: false,
            ..Default::default()
        }
    }

    #[test]
    fn reset_before_poll_discards_buffered_wasapi_packets_before_emitting_new_epoch() {
        let stop = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = mpsc::channel::<(usize, AudioEvent)>(32);
        let mut output = AudioOutput::new(tx);
        let pipeline = CapturePipeline::new(
            CAPTURE_SAMPLE_RATE,
            CAPTURE_CHANNELS,
            &bypass_cfg(),
            generation.clone(),
        )
        .unwrap();

        let mut stream = MockStream::new(stop.clone());
        // Pre-reset packets sitting in WASAPI ring buffer before generation advances from 0 -> 1.
        stream.buffered.push_back(stereo_frame(0.5));
        stream.buffered.push_back(stereo_frame(0.5));
        // Fresh post-reset packet arriving after discard.
        stream.steps.push_back(Step::Packets {
            on_enter: None,
            packets: vec![stereo_frame(0.25)],
        });

        // Advance generation after pipeline construction (so synced_generation=0 != generation=1).
        generation.fetch_add(1, Ordering::AcqRel);

        capture_stream_until_exit(
            "VRChat.exe",
            100,
            pipeline,
            &stop,
            generation,
            &mut output,
            &mut stream,
            |_| true,
            Duration::from_secs(60),
        )
        .unwrap();

        assert_eq!(stream.discard_calls, 1);
        assert_eq!(stream.discarded_packets, 2);

        let mut epoch1_pcm = Vec::new();
        while let Ok((epoch, ev)) = rx.try_recv() {
            if let AudioEvent::PcmFrame(samples) = ev {
                assert_eq!(epoch, 1, "no epoch-0 PCM should have been emitted");
                epoch1_pcm.push(samples);
            }
        }
        assert!(
            !epoch1_pcm.is_empty(),
            "post-reset audio should produce at least one epoch-1 PCM frame"
        );
        let peak = epoch1_pcm
            .iter()
            .flatten()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        // 0.25 * 32768 = ~8192; stale 0.5 packets would reach ~16384.
        assert!(
            peak < 12_000 && peak > 4_000,
            "expected post-reset 0.25 packet peak (~8192), got {peak}"
        );
    }

    #[test]
    fn reset_during_poll_drain_rejects_remaining_stale_packets_with_old_epoch() {
        let stop = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = mpsc::channel::<(usize, AudioEvent)>(32);
        let mut output = AudioOutput::new(tx);
        let pipeline = CapturePipeline::new(
            CAPTURE_SAMPLE_RATE,
            CAPTURE_CHANNELS,
            &bypass_cfg(),
            generation.clone(),
        )
        .unwrap();

        let mut stream = MockStream::new(stop.clone());
        // 1) Epoch-0 speech opens the bypass gate.
        stream.steps.push_back(Step::Packets {
            on_enter: None,
            packets: vec![stereo_frame(0.75)],
        });
        // 2) Reset happens while poll_packets is waiting/draining pre-reset packets (0.5).
        let gen_for_hook = generation.clone();
        stream.steps.push_back(Step::Packets {
            on_enter: Some(Box::new(move || {
                gen_for_hook.fetch_add(1, Ordering::AcqRel);
            })),
            packets: vec![stereo_frame(0.5), stereo_frame(0.5)],
        });
        // 3) Next poll cycle delivers genuinely fresh epoch-1 audio (0.25).
        stream.steps.push_back(Step::Packets {
            on_enter: None,
            packets: vec![stereo_frame(0.25)],
        });

        capture_stream_until_exit(
            "VRChat.exe",
            100,
            pipeline,
            &stop,
            generation,
            &mut output,
            &mut stream,
            |_| true,
            Duration::from_secs(60),
        )
        .unwrap();

        let mut events = Vec::new();
        while let Ok(item) = rx.try_recv() {
            if !matches!(
                item.1,
                AudioEvent::SourceStatus(_) | AudioEvent::InputLevel(_)
            ) {
                events.push(item);
            }
        }

        // Expect: (0, Start), one or more (0, Pcm 0.75), (_, End), (1, Start), one or more (1, Pcm 0.25).
        // The two 0.5 packets drained during the reset must be rejected completely.
        let end_idx = events
            .iter()
            .position(|(_, ev)| matches!(ev, AudioEvent::SpeechEnd))
            .expect("expected SpeechEnd separating epoch 0 and epoch 1");
        assert!(matches!(events[0], (0, AudioEvent::SpeechStart)));
        assert!(
            end_idx >= 2
                && events[1..end_idx]
                    .iter()
                    .all(|(ep, ev)| *ep == 0 && matches!(ev, AudioEvent::PcmFrame(_)))
        );
        assert!(matches!(events[end_idx + 1], (1, AudioEvent::SpeechStart)));
        let epoch1_frames = &events[end_idx + 2..];
        assert!(!epoch1_frames.is_empty());
        let mut epoch1_peak = 0u16;
        for (ep, ev) in epoch1_frames {
            assert_eq!(*ep, 1);
            match ev {
                AudioEvent::PcmFrame(samples) => {
                    epoch1_peak = epoch1_peak.max(
                        samples
                            .iter()
                            .map(|s| s.unsigned_abs())
                            .max()
                            .unwrap_or(0),
                    );
                }
                other => panic!("expected epoch-1 PcmFrame, got {other:?}"),
            }
        }
        assert!(
            epoch1_peak < 12_000 && epoch1_peak > 4_000,
            "stale 0.5 packet leaked into epoch 1 (peak={epoch1_peak})"
        );
    }

    #[test]
    fn reset_during_timeout_still_discards_buffered_packets_next_iteration() {
        let stop = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = mpsc::channel::<(usize, AudioEvent)>(32);
        let mut output = AudioOutput::new(tx);
        let pipeline = CapturePipeline::new(
            CAPTURE_SAMPLE_RATE,
            CAPTURE_CHANNELS,
            &bypass_cfg(),
            generation.clone(),
        )
        .unwrap();

        let mut stream = MockStream::new(stop.clone());
        let gen_for_hook = generation.clone();
        stream.steps.push_back(Step::Timeout {
            on_enter: Some(Box::new(move || {
                gen_for_hook.fetch_add(1, Ordering::AcqRel);
            })),
        });
        stream.steps.push_back(Step::Packets {
            on_enter: None,
            packets: vec![stereo_frame(0.25)],
        });

        capture_stream_until_exit(
            "VRChat.exe",
            100,
            pipeline,
            &stop,
            generation,
            &mut output,
            &mut stream,
            |_| true,
            Duration::from_secs(60),
        )
        .unwrap();

        assert_eq!(
            stream.discard_calls, 1,
            "reset observed during Timeout must still trigger discard_buffered_packets on next loop"
        );
        let mut epoch1_frames = 0;
        while let Ok((epoch, ev)) = rx.try_recv() {
            if matches!(ev, AudioEvent::PcmFrame(_)) {
                assert_eq!(epoch, 1);
                epoch1_frames += 1;
            }
        }
        assert!(epoch1_frames >= 1);
    }

    #[test]
    fn discard_error_propagates_without_processing_stale_packets() {
        let stop = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = mpsc::channel::<(usize, AudioEvent)>(8);
        let mut output = AudioOutput::new(tx);
        let pipeline = CapturePipeline::new(
            CAPTURE_SAMPLE_RATE,
            CAPTURE_CHANNELS,
            &bypass_cfg(),
            generation.clone(),
        )
        .unwrap();

        let mut stream = MockStream::new(stop.clone());
        stream.buffered.push_back(stereo_frame(0.5));
        stream.discard_error = Some("AUDCLNT_E_DEVICE_INVALIDATED".into());
        generation.fetch_add(1, Ordering::AcqRel);

        let err = capture_stream_until_exit(
            "VRChat.exe",
            100,
            pipeline,
            &stop,
            generation,
            &mut output,
            &mut stream,
            |_| true,
            Duration::from_secs(60),
        )
        .unwrap_err();
        assert!(err.to_string().contains("AUDCLNT_E_DEVICE_INVALIDATED"));
        while let Ok((_, ev)) = rx.try_recv() {
            assert!(
                !matches!(ev, AudioEvent::PcmFrame(_) | AudioEvent::SpeechStart),
                "stale audio must not be emitted when discard fails"
            );
        }
    }
}
