//! Loopback capture supervisor handling mode dispatch, target-process polling, and reconnect backoff.

use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Arc;
use std::thread;
#[cfg(any(windows, test))]
use std::{sync::atomic::Ordering, time::Duration};

use tokio::sync::mpsc;
use tracing::warn;
use vrc_core::{AudioConfig, TranslateCaptureMode};

use super::{playback, LoopbackCaptureHandle};
#[cfg(any(windows, test))]
use crate::{output::AudioOutput, LoopbackStatus};
use crate::{output::CaptureEvent, AudioError, AudioEvent};

/// Start Translate capture. Only explicit `PlaybackDevice` mode may open a system mix.
/// In `ProcessLoopback` mode a failed attachment never changes the capture scope.
pub fn start_loopback_capture(
    audio_cfg: &AudioConfig,
    event_tx: mpsc::Sender<AudioEvent>,
) -> Result<LoopbackCaptureHandle, AudioError> {
    start_capture(audio_cfg, event_tx)
}

/// As `start_loopback_capture`, with an epoch on each event so a receiver can
/// reject in-flight speech predating `LoopbackCaptureHandle::reset_generation`.
pub fn start_tagged_loopback_capture(
    audio_cfg: &AudioConfig,
    event_tx: mpsc::Sender<(usize, AudioEvent)>,
) -> Result<LoopbackCaptureHandle, AudioError> {
    start_capture(audio_cfg, event_tx)
}

fn start_capture<T: CaptureEvent>(
    audio_cfg: &AudioConfig,
    event_tx: mpsc::Sender<T>,
) -> Result<LoopbackCaptureHandle, AudioError> {
    let cfg = audio_cfg.clone();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let generation = Arc::new(AtomicUsize::new(0));
    let stop = Arc::clone(&stop_flag);
    let worker_generation = Arc::clone(&generation);

    let worker = thread::Builder::new()
        .name("vrc-loopback-capture".to_string())
        .spawn(move || match cfg.translate_capture_mode {
            TranslateCaptureMode::PlaybackDevice => {
                if let Err(err) =
                    playback::capture(&cfg, &stop, worker_generation, event_tx.clone())
                {
                    warn!(%err, "Playback loopback capture failed");
                    let _ = event_tx.try_send(T::wrap(0, AudioEvent::DeviceError(err.to_string())));
                }
            }
            TranslateCaptureMode::ProcessLoopback => {
                #[cfg(windows)]
                supervise_process(
                    &cfg.target_process_name,
                    &stop,
                    event_tx,
                    super::find_process_ids_by_name,
                    |name, pid, output| {
                        super::process_wasapi::capture_pid_until_exit(
                            name,
                            pid,
                            &cfg,
                            &stop,
                            Arc::clone(&worker_generation),
                            output,
                        )
                    },
                    thread::sleep,
                );
                #[cfg(not(windows))]
                let _ = event_tx.try_send(T::wrap(
                    0,
                    AudioEvent::DeviceError("进程环回仅支持 Windows，未采集播放设备音频".into()),
                ));
            }
        })
        .map_err(|e| AudioError::Loopback(format!("failed to spawn loopback thread: {e}")))?;

    Ok(LoopbackCaptureHandle {
        stop_flag,
        generation,
        worker: Some(worker),
    })
}

#[cfg(any(windows, test))]
fn supervise_process<T: CaptureEvent>(
    target: &str,
    stop: &AtomicBool,
    tx: mpsc::Sender<T>,
    mut lookup: impl FnMut(&str) -> Vec<u32>,
    mut capture: impl FnMut(&str, u32, &mut AudioOutput<T>) -> Result<(), AudioError>,
    mut sleep: impl FnMut(Duration),
) {
    let name = match target.trim() {
        "" => "VRChat.exe",
        name => name,
    };
    // Delivery state survives PID changes: never start a new stream ahead of a pending end.
    let mut output = AudioOutput::new(tx);
    let mut waiting = false;
    let mut last_exited_pid: Option<u32> = None;
    while !stop.load(Ordering::Acquire) && !output.is_closed() {
        let candidates = lookup(name);
        // Prefer any candidate PID other than the one that just exited (so a lingering
        // zombie handle at the front of the snapshot never shadows a fresh replacement PID).
        let chosen = candidates
            .iter()
            .copied()
            .find(|&pid| Some(pid) != last_exited_pid)
            .or_else(|| candidates.first().copied());
        if let Some(pid) = chosen {
            if last_exited_pid == Some(pid) {
                // Only the exited PID is still lingering in the process snapshot (e.g. an open
                // handle kept a zombie entry alive). Back off before trying this PID again.
                last_exited_pid = None;
            } else {
                waiting = false;
                last_exited_pid = None;
                let result = capture(name, pid, &mut output);
                output.end();
                if stop.load(Ordering::Acquire) {
                    break;
                }
                if let Err(err) = result {
                    warn!(%err, process = name, pid, "Process loopback failed; retrying process only");
                    output.emit(AudioEvent::DeviceError(format!(
                        "{name} 进程环回失败，2 秒后重试；未采集播放设备音频：{err}"
                    )));
                    // If multiple matching PIDs exist, rotate past the failed PID on the next try.
                    if candidates.len() > 1 {
                        last_exited_pid = Some(pid);
                    }
                } else {
                    // Target exited normally. Look for a different replacement PID immediately.
                    last_exited_pid = Some(pid);
                    continue;
                }
            }
        } else {
            last_exited_pid = None;
            if !waiting {
                output.emit(AudioEvent::SourceStatus(LoopbackStatus::WaitingForProcess(
                    name.into(),
                )));
                waiting = true;
            }
        }

        // Two seconds between attempts, interruptible even when the receiver is saturated.
        for _ in 0..40 {
            if stop.load(Ordering::Acquire) || output.is_closed() {
                return;
            }
            sleep(Duration::from_millis(50));
            output.retry_boundaries();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_failures_retry_only_requested_process_and_rediscover_pid() {
        let stop = AtomicBool::new(false);
        let (tx, mut rx) = mpsc::channel(8);
        let mut pids = [vec![10], vec![10], vec![10], vec![], vec![22]].into_iter();
        let mut attempts = Vec::new();
        supervise_process(
            "  Custom.exe ",
            &stop,
            tx,
            |name| {
                assert_eq!(name, "Custom.exe");
                pids.next().unwrap()
            },
            |name, pid, _| {
                assert_eq!(name, "Custom.exe");
                attempts.push(pid);
                if pid == 22 {
                    stop.store(true, Ordering::Release);
                    return Ok(());
                }
                Err(AudioError::Loopback("unsupported".into()))
            },
            |_| {},
        );
        assert_eq!(attempts, [10, 10, 10, 22]);
        for _ in 0..3 {
            assert!(matches!(rx.try_recv(), Ok(AudioEvent::DeviceError(msg))
                if msg.contains("Custom.exe") && msg.contains("重试")));
        }
        assert!(matches!(rx.try_recv(), Ok(AudioEvent::SourceStatus(
            LoopbackStatus::WaitingForProcess(name))) if name == "Custom.exe"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn pending_end_is_sent_before_speech_from_a_replacement_pid() {
        use AudioEvent::*;

        let stop = AtomicBool::new(false);
        let (tx, mut rx) = mpsc::channel(2);
        let mut pids = [vec![10], vec![22]].into_iter();
        supervise_process(
            "VRChat.exe",
            &stop,
            tx,
            |_| pids.next().unwrap_or_default(),
            |_, pid, output| {
                if pid == 10 {
                    output.emit(SpeechStart);
                    output.emit(PcmFrame(vec![10]));
                    // Exit with a full queue while the gate is still open.
                    return Ok(());
                }
                output.emit(SourceStatus(LoopbackStatus::ProcessAttached {
                    process_name: "VRChat.exe".into(),
                    pid,
                }));
                assert!(matches!(rx.try_recv(), Ok(SpeechStart)));
                assert!(matches!(rx.try_recv(), Ok(PcmFrame(v)) if v == [10]));
                output.emit(SpeechStart);
                assert!(matches!(rx.try_recv(), Ok(SpeechEnd)));
                assert!(matches!(
                    rx.try_recv(),
                    Ok(SourceStatus(LoopbackStatus::ProcessAttached {
                        pid: 22,
                        ..
                    }))
                ));
                assert!(rx.try_recv().is_err());
                output.emit(PcmFrame(vec![22]));
                assert!(matches!(rx.try_recv(), Ok(SpeechStart)));
                stop.store(true, Ordering::Release);
                Ok(())
            },
            |_| panic!("replacement PID is available immediately"),
        );
        assert!(matches!(rx.try_recv(), Ok(PcmFrame(v)) if v == [22]));
        assert!(matches!(rx.try_recv(), Ok(SpeechEnd)));
    }

    #[test]
    fn waiting_for_default_target_is_interruptible() {
        let stop = AtomicBool::new(false);
        let (tx, mut rx) = mpsc::channel(1);
        let mut ticks = 0;
        supervise_process(
            " ",
            &stop,
            tx,
            |_| Vec::new(),
            |_, _, _| panic!("no target to attach"),
            |_| {
                ticks += 1;
                stop.store(true, Ordering::Release);
            },
        );
        assert_eq!(ticks, 1);
        assert!(matches!(rx.try_recv(), Ok(AudioEvent::SourceStatus(
            LoopbackStatus::WaitingForProcess(name))) if name == "VRChat.exe"));
    }

    #[test]
    fn exited_zombie_pid_does_not_hot_loop_without_backoff() {
        let stop = AtomicBool::new(false);
        let (tx, _rx) = mpsc::channel::<AudioEvent>(8);
        let mut attempts = 0usize;
        let mut sleeps = 0usize;
        supervise_process(
            "VRChat.exe",
            &stop,
            tx,
            // A zombie process whose handle is still held stays in the snapshot with the same PID.
            |_| vec![42],
            |_, pid, _| {
                assert_eq!(pid, 42);
                attempts += 1;
                if attempts >= 3 {
                    stop.store(true, Ordering::Release);
                }
                Ok(())
            },
            |_| sleeps += 1,
        );
        assert!(
            sleeps > 0,
            "re-attaching the exact same exited PID {attempts} times must back off instead of hot-looping"
        );
    }

    #[test]
    fn zombie_pid_ahead_of_live_replacement_does_not_block_attachment() {
        let stop = AtomicBool::new(false);
        let (tx, _rx) = mpsc::channel::<AudioEvent>(8);
        let mut attempts = Vec::new();
        supervise_process(
            "VRChat.exe",
            &stop,
            tx,
            // Zombie PID 42 stays ahead of live replacement PID 99 in the snapshot.
            |_| vec![42, 99],
            |_, pid, _| {
                attempts.push(pid);
                if pid == 99 {
                    stop.store(true, Ordering::Release);
                }
                Ok(())
            },
            |_| panic!("should immediately switch to live replacement PID 99 without sleeping"),
        );
        assert_eq!(attempts, vec![42, 99]);
    }
}
