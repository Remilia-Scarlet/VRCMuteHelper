//! Both cpal sources hand packets to the thread owning the stream. The playback
//! silence timer and the real-time callback never contend for a pipeline mutex.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig, SupportedStreamConfig};
use tokio::sync::mpsc;
use tracing::warn;
use vrc_core::AudioConfig;

use crate::output::{AudioOutput, CaptureEvent};
use crate::pipeline::CapturePipeline;
use crate::{AudioError, AudioEvent, RawPcmTap};

const PACKET_CAPACITY: usize = 8;
const TICK: Duration = Duration::from_millis(50);
const SILENCE_IDLE_THRESHOLD: Duration = Duration::from_millis(80);
const SILENCE_PUMP_STEP_MS: u32 = 50;
/// Cap a single tick's catch-up silence so OS sleep/resume cannot flood the pipeline.
const MAX_SILENCE_PUMP_PER_TICK_MS: u32 = 250;

/// Tracks idle silence injection after playback callbacks stop arriving.
///
/// Once audio has been quiet for `SILENCE_IDLE_THRESHOLD`, advances in real-time
/// `SILENCE_PUMP_STEP_MS` steps (1.0x wall-clock rate) instead of re-arming the 80ms
/// idle delay after every 50ms pump.
struct SilencePumpTimer {
    last_audio: Instant,
    last_pump: Option<Instant>,
}

impl SilencePumpTimer {
    fn new(now: Instant) -> Self {
        Self {
            last_audio: now,
            last_pump: None,
        }
    }

    fn on_audio(&mut self, now: Instant) {
        self.last_audio = now;
        self.last_pump = None;
    }

    fn due_silence_ms(&mut self, now: Instant) -> u32 {
        match self.last_pump {
            None => {
                if now.saturating_duration_since(self.last_audio) >= SILENCE_IDLE_THRESHOLD {
                    self.last_pump = Some(now);
                    SILENCE_PUMP_STEP_MS
                } else {
                    0
                }
            }
            Some(prev) => {
                let elapsed_ms = now.saturating_duration_since(prev).as_millis();
                let steps = (elapsed_ms / u128::from(SILENCE_PUMP_STEP_MS)) as u32;
                if steps == 0 {
                    return 0;
                }
                let advance_ms = steps.saturating_mul(SILENCE_PUMP_STEP_MS);
                self.last_pump = Some(prev + Duration::from_millis(u64::from(advance_ms)));
                advance_ms.min(MAX_SILENCE_PUMP_PER_TICK_MS)
            }
        }
    }
}

#[inline]
fn i16_to_f32(sample: i16) -> f32 {
    sample as f32 / 32_768.0
}

#[inline]
fn u16_to_f32(sample: u16) -> f32 {
    (sample as f32 - 32_768.0) / 32_768.0
}

#[inline]
fn i32_to_f32(sample: i32) -> f32 {
    sample as f32 / 2_147_483_648.0
}

#[inline]
fn i64_to_f32(sample: i64) -> f32 {
    (sample as f64 / 9_223_372_036_854_775_808.0) as f32
}

#[inline]
fn u8_to_f32(sample: u8) -> f32 {
    (sample as f32 - 128.0) / 128.0
}

/// The settings catalog and both capture paths must resolve the same device.
/// Keep partial names working for hand-edited configurations.
pub fn matching_device_index<'a>(
    names: impl IntoIterator<Item = &'a str>,
    requested: &str,
) -> Option<usize> {
    let requested = requested.trim();
    if requested.is_empty() || requested.eq_ignore_ascii_case("default") {
        return None;
    }
    let lower = requested.to_lowercase();
    let mut exact = None;
    let mut partial = None;
    for (index, name) in names.into_iter().enumerate() {
        if name == requested {
            return Some(index);
        }
        let name = name.to_lowercase();
        if name == lower {
            exact.get_or_insert(index);
        } else if name.contains(&lower) {
            partial.get_or_insert(index);
        }
    }
    exact.or(partial)
}

pub(crate) fn select_device(
    devices: impl Iterator<Item = Device>,
    requested: &str,
) -> Option<(Device, String)> {
    let mut named: Vec<_> = devices
        .filter_map(|dev| dev.name().ok().map(|name| (dev, name)))
        .collect();
    let index = matching_device_index(named.iter().map(|(_, name)| name.as_str()), requested)?;
    Some(named.swap_remove(index))
}

struct Packet {
    generation: usize,
    data: Vec<f32>,
}

struct PacketWriter {
    tx: SyncSender<Packet>,
    generation: Arc<AtomicUsize>,
    overrun: Arc<AtomicBool>,
}

impl PacketWriter {
    fn push(&self, samples: impl Iterator<Item = f32>) {
        // Stamp before copying/converting, not when the worker dequeues the packet.
        let packet = Packet {
            generation: self.generation.load(Ordering::Acquire),
            data: samples.collect(),
        };
        if let Err(TrySendError::Full(_)) = self.tx.try_send(packet) {
            // Invalidate only pre-gap packets. Draining on the consumer would also
            // discard fresh audio that arrived after the gap or a user reset.
            self.generation.fetch_add(1, Ordering::AcqRel);
            self.overrun.store(true, Ordering::Release);
        }
    }
}

pub(crate) struct Input<T = AudioEvent> {
    _stream: Stream,
    packets: Receiver<Packet>,
    errors: Receiver<String>,
    overrun: Arc<AtomicBool>,
    pipeline: CapturePipeline,
    pub(crate) output: AudioOutput<T>,
}

pub(crate) fn open<T: CaptureEvent>(
    device: Device,
    supported: SupportedStreamConfig,
    cfg: &AudioConfig,
    generation: Arc<AtomicUsize>,
    tx: mpsc::Sender<T>,
    raw_tap: Option<RawPcmTap>,
) -> Result<Input<T>, AudioError> {
    let format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let pipeline = CapturePipeline::new(
        config.sample_rate.0,
        config.channels,
        cfg,
        generation.clone(),
    )?
    .with_raw_tap(raw_tap);
    let (packet_tx, packets) = sync_channel(PACKET_CAPACITY);
    let overrun = Arc::new(AtomicBool::new(false));
    let writer = PacketWriter {
        tx: packet_tx,
        generation,
        overrun: overrun.clone(),
    };
    // The worker is the sole event publisher. A callback must not send an
    // error past queued PCM and let that old PCM restart the next session.
    let (err_tx, errors) = sync_channel(1);
    let on_error = move |err: cpal::StreamError| {
        let _ = err_tx.try_send(err.to_string());
    };
    let stream = match format {
        SampleFormat::F32 => device.build_input_stream(
            &config,
            move |data: &[f32], _| writer.push(data.iter().copied()),
            on_error,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            &config,
            move |data: &[i16], _| writer.push(data.iter().copied().map(i16_to_f32)),
            on_error,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            &config,
            move |data: &[u16], _| writer.push(data.iter().copied().map(u16_to_f32)),
            on_error,
            None,
        ),
        SampleFormat::I32 => device.build_input_stream(
            &config,
            move |data: &[i32], _| writer.push(data.iter().copied().map(i32_to_f32)),
            on_error,
            None,
        ),
        SampleFormat::I64 => device.build_input_stream(
            &config,
            move |data: &[i64], _| writer.push(data.iter().copied().map(i64_to_f32)),
            on_error,
            None,
        ),
        SampleFormat::U8 => device.build_input_stream(
            &config,
            move |data: &[u8], _| writer.push(data.iter().copied().map(u8_to_f32)),
            on_error,
            None,
        ),
        other => {
            return Err(AudioError::InvalidFormat(format!(
                "unsupported input sample format: {other:?}"
            )));
        }
    }
    .map_err(|e| AudioError::StreamBuild(e.to_string()))?;
    stream
        .play()
        .map_err(|e| AudioError::StreamPlay(e.to_string()))?;
    Ok(Input {
        _stream: stream,
        packets,
        errors,
        overrun,
        pipeline,
        output: AudioOutput::new(tx),
    })
}

impl<T: CaptureEvent> Input<T> {
    pub(crate) fn run(mut self, stop: &AtomicBool, pump_silence: bool) {
        let now = Instant::now();
        let mut silence_timer = SilencePumpTimer::new(now);
        let mut next_tick = now + TICK;
        while !stop.load(Ordering::Acquire) && !self.output.is_closed() {
            let packet = self
                .packets
                .recv_timeout(next_tick.saturating_duration_since(Instant::now()));
            if self.overrun.swap(false, Ordering::AcqRel) {
                warn!("Capture packet queue full; discarding stale audio and resetting VAD");
            }
            if let Ok(message) = self.errors.try_recv() {
                self.pipeline.device_error(message, &mut self.output);
            }
            self.pipeline.check_reset(&mut self.output);
            self.output.retry_boundaries();
            match packet {
                Ok(packet) => {
                    if self.pipeline.process_packet(
                        packet.generation,
                        &packet.data,
                        &mut self.output,
                    ) {
                        silence_timer.on_audio(Instant::now());
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            let tick_now = Instant::now();
            if tick_now >= next_tick {
                next_tick = tick_now + TICK;
                if pump_silence {
                    let due_ms = silence_timer.due_silence_ms(tick_now);
                    if due_ms > 0 {
                        self.pipeline.pump_silence_ms(due_ms, &mut self.output);
                    }
                }
            }
        }
        self.output.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_device_name_wins_over_earlier_partial_matches() {
        let names = ["Mic Pro", "Mic", "Mic Mini"];
        assert_eq!(matching_device_index(names, "Mic"), Some(1));
        assert_eq!(matching_device_index(names, " MIC "), Some(1));
        assert_eq!(matching_device_index(names, "mi"), Some(0));
        assert_eq!(matching_device_index(names, "missing"), None);
        assert_eq!(matching_device_index(names, ""), None);
    }

    #[test]
    fn reset_between_dequeue_and_processing_preserves_only_fresh_packets() {
        use crate::{TARGET_SAMPLE_RATE_HZ, VAD_FRAME_SAMPLES};
        let (tx, packets) = sync_channel(3);
        let writer = PacketWriter {
            tx,
            generation: Arc::default(),
            overrun: Arc::default(),
        };
        let mut pipeline = CapturePipeline::new_passthrough_for_test(
            TARGET_SAMPLE_RATE_HZ,
            1,
            &AudioConfig::default(),
            writer.generation.clone(),
        )
        .unwrap();
        let (tx, mut events) = mpsc::channel(8);
        let mut output = AudioOutput::new(tx);
        writer.push([0.5; VAD_FRAME_SAMPLES].into_iter());
        writer.push([0.5; VAD_FRAME_SAMPLES].into_iter());
        let first = packets.try_recv().unwrap();
        pipeline.check_reset(&mut output);
        writer.generation.fetch_add(1, Ordering::AcqRel);
        writer.push([0.0; VAD_FRAME_SAMPLES].into_iter());
        for packet in [first, packets.try_recv().unwrap()] {
            assert!(!pipeline.process_packet(packet.generation, &packet.data, &mut output));
        }
        assert!(events.is_empty());
        let fresh = packets.try_recv().unwrap();
        assert!(pipeline.process_packet(fresh.generation, &fresh.data, &mut output));
        assert!(matches!(events.try_recv(), Ok(AudioEvent::SpeechStart)));
        assert!(
            matches!(events.try_recv(), Ok(AudioEvent::PcmFrame(samples)) if samples == [0; VAD_FRAME_SAMPLES])
        );
        assert!(events.is_empty());
    }

    #[test]
    fn callback_signals_a_gap_instead_of_waiting_for_capacity() {
        let (tx, rx) = sync_channel(1);
        let writer = PacketWriter {
            tx,
            generation: Arc::default(),
            overrun: Arc::new(AtomicBool::new(false)),
        };
        writer.push([1.0].into_iter());
        writer.push([2.0].into_iter());
        assert!(writer.overrun.load(Ordering::Acquire));
        let old = rx.try_recv().unwrap();
        assert_eq!(old.data, [1.0]);
        assert_ne!(writer.generation.load(Ordering::Acquire), old.generation);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn silence_pump_timer_injects_at_realtime_1x_rate_after_idle_threshold() {
        let t0 = Instant::now();
        let mut timer = SilencePumpTimer::new(t0);

        // Before the 80ms idle threshold, no silence should be injected.
        assert_eq!(timer.due_silence_ms(t0 + Duration::from_millis(50)), 0);
        assert_eq!(timer.due_silence_ms(t0 + Duration::from_millis(79)), 0);

        // Once 80ms idle elapses, inject 50ms immediately, then 50ms on every subsequent 50ms tick.
        let mut total_ms = 0u32;
        for step in 2..=20 {
            // ticks at 100ms, 150ms, 200ms, ..., 1000ms (19 ticks = 950ms of wall time from 50ms)
            let now = t0 + Duration::from_millis(step * 50);
            total_ms += timer.due_silence_ms(now);
        }
        assert_eq!(
            total_ms, 950,
            "expected 1.0x real-time silence injection (950ms across 19 ticks), not 0.5x"
        );

        // Receiving real audio resets the idle threshold cleanly.
        let t_audio = t0 + Duration::from_millis(1020);
        timer.on_audio(t_audio);
        assert_eq!(timer.due_silence_ms(t_audio + Duration::from_millis(50)), 0);
        assert_eq!(timer.due_silence_ms(t_audio + Duration::from_millis(80)), 50);
    }

    #[test]
    fn integer_sample_converters_map_full_scale_bounds_cleanly() {
        assert!((i16_to_f32(i16::MIN) + 1.0).abs() < 1e-6);
        assert_eq!(i16_to_f32(0), 0.0);
        assert!(i16_to_f32(i16::MAX) > 0.9999 && i16_to_f32(i16::MAX) < 1.0);

        assert!((u16_to_f32(0) + 1.0).abs() < 1e-6);
        assert_eq!(u16_to_f32(32_768), 0.0);
        assert!(u16_to_f32(u16::MAX) > 0.9999 && u16_to_f32(u16::MAX) < 1.0);

        assert!((i32_to_f32(i32::MIN) + 1.0).abs() < 1e-6);
        assert_eq!(i32_to_f32(0), 0.0);
        assert!((i32_to_f32(i32::MAX) - 1.0).abs() < 1e-6);

        assert!((i64_to_f32(i64::MIN) + 1.0).abs() < 1e-6);
        assert_eq!(i64_to_f32(0), 0.0);
        assert!((i64_to_f32(i64::MAX) - 1.0).abs() < 1e-6);

        assert!((u8_to_f32(0) + 1.0).abs() < 1e-6);
        assert_eq!(u8_to_f32(128), 0.0);
        assert!((u8_to_f32(u8::MAX) - (127.0 / 128.0)).abs() < 1e-6);
    }
}
