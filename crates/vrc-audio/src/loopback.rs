use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, StreamConfig};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use vrc_core::{AudioConfig, TranslateCaptureMode};

use crate::resampler::{frame_level_normalized, MonoResampler};
use crate::vad::{EarshotVad, VadGate};
use crate::{AudioError, AudioEvent};

/// Emit a normalized level sample every 3 frames (48 ms ≈ 20.8 Hz).
const LEVEL_EMIT_INTERVAL_FRAMES: u32 = 3;
/// Poll interval when waiting for target process (e.g. `VRChat.exe`) to launch.
const PROCESS_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Interval for checking whether an attached process is still alive.
const PROCESS_ALIVE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Current attachment state of the Translate loopback audio source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopbackStatus {
    /// Searching for target process (e.g. `VRChat.exe`) to start.
    WaitingForProcess(String),
    /// Actively capturing process tree audio for `(process_name, pid)`.
    ProcessAttached { process_name: String, pid: u32 },
    /// Actively capturing system playback device loopback.
    PlaybackAttached { device_name: String, fallback: bool },
}

impl LoopbackStatus {
    /// Concise Chinese label for the Translate HUD header.
    pub fn hud_label(&self) -> String {
        match self {
            LoopbackStatus::WaitingForProcess(name) => format!("等待 {name}"),
            LoopbackStatus::ProcessAttached { process_name, .. } => process_name.clone(),
            LoopbackStatus::PlaybackAttached {
                device_name,
                fallback,
            } => {
                let short = shorten_device_name(device_name);
                if *fallback {
                    format!("回退设备 · {short}")
                } else {
                    format!("设备环回 · {short}")
                }
            }
        }
    }
}

fn shorten_device_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.chars().count() <= 18 {
        return trimmed.to_string();
    }
    let prefix: String = trimmed.chars().take(17).collect();
    format!("{prefix}…")
}

/// Active loopback capture handle (`Send + Sync`).
///
/// Dropping this handle immediately stops the background capture thread and releases WASAPI/cpal
/// resources.
pub struct LoopbackCaptureHandle {
    stop_flag: Arc<AtomicBool>,
    reset_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl LoopbackCaptureHandle {
    /// Ask the loopback pipeline to reset its local VAD state and Pre-roll buffer immediately.
    pub fn request_vad_reset(&self) {
        self.reset_flag.store(true, Ordering::Release);
    }
}

impl Drop for LoopbackCaptureHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Enumerate available playback (output) device names on the current host for loopback fallback.
pub fn list_output_devices() -> Vec<String> {
    let host = cpal::default_host();
    let Ok(devices) = host.output_devices() else {
        return Vec::new();
    };
    devices.filter_map(|d| d.name().ok()).collect()
}

struct LoopbackPipeline {
    resampler: MonoResampler,
    vad_gate: VadGate<EarshotVad>,
    reset_flag: Arc<AtomicBool>,
    tx: mpsc::Sender<AudioEvent>,
    frame_events_scratch: Vec<AudioEvent>,
    level_accum_frames: u32,
    level_peak: f32,
    sample_rate: u32,
    channels: u16,
    last_audio_at: Instant,
}

impl LoopbackPipeline {
    fn new(
        sample_rate: u32,
        channels: u16,
        audio_cfg: &AudioConfig,
        reset_flag: Arc<AtomicBool>,
        tx: mpsc::Sender<AudioEvent>,
    ) -> Result<Self, AudioError> {
        Ok(Self {
            resampler: MonoResampler::new(sample_rate, channels)?,
            vad_gate: VadGate::new(EarshotVad::new(), audio_cfg),
            reset_flag,
            tx,
            frame_events_scratch: Vec::with_capacity(32),
            level_accum_frames: 0,
            level_peak: 0.0,
            sample_rate,
            channels,
            last_audio_at: Instant::now(),
        })
    }

    fn is_speech_active(&self) -> bool {
        self.vad_gate.is_speech_active()
    }

    fn check_reset(&mut self) {
        if self.reset_flag.swap(false, Ordering::AcqRel) {
            self.resampler.reset();
            self.vad_gate.reset();
            self.level_accum_frames = 0;
            self.level_peak = 0.0;
        }
    }

    fn process_f32(&mut self, data: &[f32]) {
        self.last_audio_at = Instant::now();
        self.check_reset();

        let vad_gate = &mut self.vad_gate;
        let scratch = &mut self.frame_events_scratch;
        let tx = &self.tx;
        let level_accum_frames = &mut self.level_accum_frames;
        let level_peak = &mut self.level_peak;

        self.resampler.push_interleaved_f32(data, |frame_256| {
            let level = frame_level_normalized(&frame_256);
            if level > *level_peak {
                *level_peak = level;
            }
            *level_accum_frames += 1;
            if *level_accum_frames >= LEVEL_EMIT_INTERVAL_FRAMES {
                let _ = tx.try_send(AudioEvent::InputLevel(*level_peak));
                *level_accum_frames = 0;
                *level_peak = 0.0;
            }

            scratch.clear();
            vad_gate.process_frame(frame_256, scratch);
            for ev in scratch.drain(..) {
                let _ = tx.try_send(ev);
            }
        });
    }

    /// Inject synthetic silence so VAD Hangover still finishes promptly when WASAPI pauses
    /// delivering packets during silent playback intervals.
    fn pump_silence_ms(&mut self, duration_ms: u32) {
        self.check_reset();
        if !self.vad_gate.is_speech_active() {
            return;
        }
        let frames = ((self.sample_rate as u64 * duration_ms as u64) / 1000).max(1) as usize;
        let silence = vec![0.0f32; frames * self.channels as usize];
        self.process_f32(&silence);
    }
}

fn select_output_device(requested: &str) -> Result<(Device, String), AudioError> {
    let host = cpal::default_host();
    let trimmed = requested.trim();

    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("default") {
        let lower = trimmed.to_lowercase();
        if let Ok(devices) = host.output_devices() {
            for dev in devices {
                if let Ok(name) = dev.name() {
                    if name.to_lowercase().contains(&lower) {
                        info!(
                            device = %name,
                            requested = %trimmed,
                            "Matched configured playback device for loopback"
                        );
                        return Ok((dev, name));
                    }
                }
            }
        }
        warn!(
            requested = %trimmed,
            "Configured playback device not found; falling back to default output device"
        );
    }

    let device = host
        .default_output_device()
        .ok_or(AudioError::NoOutputDevice)?;
    let name = device
        .name()
        .unwrap_or_else(|_| "默认播放设备".to_string());
    Ok((device, name))
}

/// Run a cpal WASAPI playback-device loopback capture loop until `stop_flag` is set.
fn run_playback_loopback_until_stop(
    audio_cfg: &AudioConfig,
    fallback: bool,
    stop_flag: &AtomicBool,
    reset_flag: Arc<AtomicBool>,
    event_tx: &mpsc::Sender<AudioEvent>,
) -> Result<(), AudioError> {
    let (device, device_name) = select_output_device(&audio_cfg.fallback_playback_device)?;
    let supported = device
        .default_output_config()
        .map_err(|e| AudioError::StreamBuild(e.to_string()))?;

    let sample_format = supported.sample_format();
    let stream_cfg: StreamConfig = supported.into();
    let sample_rate = stream_cfg.sample_rate.0;
    let channels = stream_cfg.channels;

    debug!(
        device = %device_name,
        sample_rate,
        channels,
        ?sample_format,
        fallback,
        "Opening playback device loopback stream"
    );

    let pipeline = Arc::new(Mutex::new(LoopbackPipeline::new(
        sample_rate,
        channels,
        audio_cfg,
        reset_flag,
        event_tx.clone(),
    )?));

    let cb_pipeline = Arc::clone(&pipeline);
    let err_tx = event_tx.clone();
    let err_fn = move |err: cpal::StreamError| {
        warn!(%err, "Playback loopback stream error");
        let _ = err_tx.try_send(AudioEvent::DeviceError(err.to_string()));
    };

    // On Windows WASAPI, building an input stream on an output device automatically enables
    // `AUDCLNT_STREAMFLAGS_LOOPBACK` inside cpal.
    let stream = match sample_format {
        SampleFormat::F32 => device.build_input_stream(
            &stream_cfg,
            move |data: &[f32], _| {
                if let Ok(mut p) = cb_pipeline.lock() {
                    p.process_f32(data);
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => {
            let mut scratch = Vec::new();
            device.build_input_stream(
                &stream_cfg,
                move |data: &[i16], _| {
                    scratch.clear();
                    scratch.extend(data.iter().map(|&s| s as f32 / 32768.0));
                    if let Ok(mut p) = cb_pipeline.lock() {
                        p.process_f32(&scratch);
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut scratch = Vec::new();
            device.build_input_stream(
                &stream_cfg,
                move |data: &[u16], _| {
                    scratch.clear();
                    scratch.extend(data.iter().map(|&s| (s as f32 - 32768.0) / 32768.0));
                    if let Ok(mut p) = cb_pipeline.lock() {
                        p.process_f32(&scratch);
                    }
                },
                err_fn,
                None,
            )
        }
        other => {
            return Err(AudioError::InvalidFormat(format!(
                "unsupported loopback sample format: {other:?}"
            )));
        }
    }
    .map_err(|e| AudioError::StreamBuild(e.to_string()))?;

    stream
        .play()
        .map_err(|e| AudioError::StreamPlay(e.to_string()))?;

    let _ = event_tx.try_send(AudioEvent::SourceStatus(LoopbackStatus::PlaybackAttached {
        device_name: device_name.clone(),
        fallback,
    }));
    info!(device = %device_name, sample_rate, channels, fallback, "Playback loopback capture started");

    while !stop_flag.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(50));
        if let Ok(mut p) = pipeline.lock() {
            if p.is_speech_active() && p.last_audio_at.elapsed() >= Duration::from_millis(80) {
                p.pump_silence_ms(50);
            }
        }
    }

    drop(stream);
    debug!("Playback loopback capture stopped");
    Ok(())
}

#[cfg(windows)]
mod win_process_loopback {
    use std::ffi::c_void;
    use std::mem::{size_of, ManuallyDrop};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc as std_mpsc;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use tokio::sync::mpsc;
    use tracing::{debug, info, warn};
    use vrc_core::AudioConfig;
    use windows::core::{implement, Interface, Ref, HRESULT};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::{
        ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
        IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
        IAudioCaptureClient, IAudioClient, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
        AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
        PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        WAVEFORMATEX, WAVE_FORMAT_PCM,
    };
    use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
    use windows::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, IAgileObject, IAgileObject_Impl, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, GetExitCodeProcess, OpenProcess, WaitForSingleObject,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::System::Variant::VT_BLOB;

    use super::{LoopbackPipeline, LoopbackStatus, PROCESS_ALIVE_CHECK_INTERVAL};
    use crate::{AudioError, AudioEvent};

    const CAPTURE_SAMPLE_RATE: u32 = 48_000;
    const CAPTURE_CHANNELS: u16 = 2;

    #[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
    struct ActivationHandler {
        tx: std_mpsc::SyncSender<windows::core::Result<IAudioClient>>,
    }

    impl IAgileObject_Impl for ActivationHandler_Impl {}

    #[allow(non_snake_case)]
    impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
        fn ActivateCompleted(
            &self,
            activationoperation: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let res = (|| -> windows::core::Result<IAudioClient> {
                let op = activationoperation.ok()?;
                let mut activate_hr = HRESULT(0);
                let mut unknown = None;
                unsafe {
                    op.GetActivateResult(&mut activate_hr, &mut unknown)?;
                }
                activate_hr.ok()?;
                let unk = unknown.ok_or_else(|| {
                    windows::core::Error::new(
                        HRESULT(-1),
                        "ActivateAudioInterfaceAsync returned null interface",
                    )
                })?;
                unk.cast::<IAudioClient>()
            })();
            let _ = self.tx.send(res);
            Ok(())
        }
    }

    /// Find the first running Windows process PID whose executable filename matches `exe_name`
    /// (case-insensitive, e.g. `"VRChat.exe"`).
    pub fn find_process_id_by_name(exe_name: &str) -> Option<u32> {
        let target = exe_name.trim().to_lowercase();
        if target.is_empty() {
            return None;
        }
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
            let mut entry = PROCESSENTRY32W {
                dwSize: size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut found = None;
            if Process32FirstW(snapshot, &mut entry).is_ok() {
                loop {
                    let len = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
                    if name == target {
                        found = Some(entry.th32ProcessID);
                        break;
                    }
                    if Process32NextW(snapshot, &mut entry).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snapshot);
            found
        }
    }

    pub fn is_process_alive(pid: u32) -> bool {
        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return false;
            };
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut exit_code).is_ok();
            let _ = CloseHandle(handle);
            ok && exit_code == STILL_ACTIVE.0 as u32
        }
    }

    struct ComGuard {
        should_uninit: bool,
    }

    impl ComGuard {
        fn init_mta() -> Self {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            Self {
                should_uninit: hr.is_ok(),
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn activate_process_loopback_client(pid: u32) -> Result<IAudioClient, AudioError> {
        let mut activation_params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };

        // Wrap stack `activation_params` into a `ManuallyDrop<PROPVARIANT>` with `VT_BLOB`.
        // `ActivateAudioInterfaceAsync` copies the parameter blob synchronously before returning,
        // and `ManuallyDrop` ensures `PropVariantClear` will never attempt to `CoTaskMemFree`
        // stack memory.
        let mut prop_var = ManuallyDrop::new(PROPVARIANT::default());
        unsafe {
            (*prop_var.Anonymous.Anonymous).vt = VT_BLOB;
            (*prop_var.Anonymous.Anonymous).Anonymous.blob.cbSize =
                size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32;
            (*prop_var.Anonymous.Anonymous).Anonymous.blob.pBlobData =
                (&mut activation_params as *mut AUDIOCLIENT_ACTIVATION_PARAMS) as *mut u8;
        }

        let (tx, rx) = std_mpsc::sync_channel(1);
        let handler: IActivateAudioInterfaceCompletionHandler = ActivationHandler { tx }.into();

        let _operation = unsafe {
            ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&*prop_var as *const PROPVARIANT),
                &handler,
            )
            .map_err(|e| AudioError::Loopback(format!("ActivateAudioInterfaceAsync: {e}")))?
        };

        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| {
                AudioError::Loopback("timed out waiting for WASAPI process loopback activation".into())
            })?
            .map_err(|e| AudioError::Loopback(format!("process loopback activation failed: {e}")))
    }

    #[derive(Clone, Copy)]
    enum CaptureFormat {
        Float32,
        Pcm16,
    }

    fn init_client_format(audio_client: &IAudioClient) -> Result<CaptureFormat, AudioError> {
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        let duration_hns: i64 = 200_000; // 20 ms

        let wfx_f32 = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
            nChannels: CAPTURE_CHANNELS,
            nSamplesPerSec: CAPTURE_SAMPLE_RATE,
            nAvgBytesPerSec: CAPTURE_SAMPLE_RATE * CAPTURE_CHANNELS as u32 * 4,
            nBlockAlign: CAPTURE_CHANNELS * 4,
            wBitsPerSample: 32,
            cbSize: 0,
        };

        let hr_f32 = unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                duration_hns,
                0,
                &wfx_f32,
                None,
            )
        };
        if hr_f32.is_ok() {
            return Ok(CaptureFormat::Float32);
        }

        debug!(err = ?hr_f32, "Process loopback Float32 init failed; retrying 16-bit PCM");
        let wfx_i16 = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CAPTURE_CHANNELS,
            nSamplesPerSec: CAPTURE_SAMPLE_RATE,
            nAvgBytesPerSec: CAPTURE_SAMPLE_RATE * CAPTURE_CHANNELS as u32 * 2,
            nBlockAlign: CAPTURE_CHANNELS * 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        unsafe {
            audio_client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    duration_hns,
                    0,
                    &wfx_i16,
                    None,
                )
                .map_err(|e| AudioError::Loopback(format!("IAudioClient::Initialize failed: {e}")))?;
        }
        Ok(CaptureFormat::Pcm16)
    }

    /// Attach to `pid` and stream process-tree loopback audio until `stop_flag` is set, the
    /// process exits, or an unrecoverable audio client error occurs.
    pub fn capture_pid_until_exit(
        process_name: &str,
        pid: u32,
        audio_cfg: &AudioConfig,
        stop_flag: &AtomicBool,
        reset_flag: Arc<AtomicBool>,
        event_tx: &mpsc::Sender<AudioEvent>,
    ) -> Result<(), AudioError> {
        let _com = ComGuard::init_mta();
        let audio_client = activate_process_loopback_client(pid)?;
        let fmt = init_client_format(&audio_client)?;

        let event_handle = unsafe {
            CreateEventW(None, false, false, None)
                .map_err(|e| AudioError::Loopback(format!("CreateEventW failed: {e}")))?
        };
        let _event_guard = HandleGuard(event_handle);

        unsafe {
            audio_client
                .SetEventHandle(event_handle)
                .map_err(|e| AudioError::Loopback(format!("SetEventHandle failed: {e}")))?;
        }
        let capture_client: IAudioCaptureClient = unsafe {
            audio_client
                .GetService()
                .map_err(|e| AudioError::Loopback(format!("GetService<IAudioCaptureClient>: {e}")))?
        };

        let mut pipeline = LoopbackPipeline::new(
            CAPTURE_SAMPLE_RATE,
            CAPTURE_CHANNELS,
            audio_cfg,
            reset_flag,
            event_tx.clone(),
        )?;

        unsafe {
            audio_client
                .Start()
                .map_err(|e| AudioError::Loopback(format!("IAudioClient::Start failed: {e}")))?;
        }

        let _ = event_tx.try_send(AudioEvent::SourceStatus(LoopbackStatus::ProcessAttached {
            process_name: process_name.to_string(),
            pid,
        }));
        info!(process = %process_name, pid, "WASAPI process loopback capture started");

        let mut f32_scratch: Vec<f32> = Vec::with_capacity(4096);
        let mut last_alive_check = Instant::now();

        let loop_res: Result<(), AudioError> = 'capture: loop {
            if stop_flag.load(Ordering::Acquire) {
                break Ok(());
            }

            if last_alive_check.elapsed() >= PROCESS_ALIVE_CHECK_INTERVAL {
                last_alive_check = Instant::now();
                if !is_process_alive(pid) {
                    info!(process = %process_name, pid, "Target process exited; detaching loopback");
                    break Ok(());
                }
            }

            let wait = unsafe { WaitForSingleObject(event_handle, 50) };
            if wait == WAIT_OBJECT_0 {
                loop {
                    let packet_frames = match unsafe { capture_client.GetNextPacketSize() } {
                        Ok(n) => n,
                        Err(e) => {
                            break 'capture Err(AudioError::Loopback(format!(
                                "GetNextPacketSize: {e}"
                            )));
                        }
                    };
                    if packet_frames == 0 {
                        break;
                    }

                    let mut data_ptr: *mut u8 = std::ptr::null_mut();
                    let mut num_frames: u32 = 0;
                    let mut flags: u32 = 0;
                    if let Err(e) = unsafe {
                        capture_client.GetBuffer(
                            &mut data_ptr,
                            &mut num_frames,
                            &mut flags,
                            None,
                            None,
                        )
                    } {
                        break 'capture Err(AudioError::Loopback(format!("GetBuffer: {e}")));
                    }

                    let total_samples = (num_frames as usize) * (CAPTURE_CHANNELS as usize);
                    if total_samples > 0 {
                        if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                            || data_ptr.is_null()
                        {
                            f32_scratch.clear();
                            f32_scratch.resize(total_samples, 0.0);
                            pipeline.process_f32(&f32_scratch);
                        } else {
                            match fmt {
                                CaptureFormat::Float32 => {
                                    let slice = unsafe {
                                        std::slice::from_raw_parts(
                                            data_ptr as *const c_void as *const f32,
                                            total_samples,
                                        )
                                    };
                                    pipeline.process_f32(slice);
                                }
                                CaptureFormat::Pcm16 => {
                                    let slice = unsafe {
                                        std::slice::from_raw_parts(
                                            data_ptr as *const c_void as *const i16,
                                            total_samples,
                                        )
                                    };
                                    f32_scratch.clear();
                                    f32_scratch.extend(slice.iter().map(|&s| s as f32 / 32768.0));
                                    pipeline.process_f32(&f32_scratch);
                                }
                            }
                        }
                    }

                    if let Err(e) = unsafe { capture_client.ReleaseBuffer(num_frames) } {
                        break 'capture Err(AudioError::Loopback(format!("ReleaseBuffer: {e}")));
                    }
                }
            } else {
                // Timed out waiting for audio event: if VAD was mid-speech, inject silence so
                // Hangover closes cleanly when the game stops producing audio.
                pipeline.pump_silence_ms(50);
            }
        };

        let _ = unsafe { audio_client.Stop() };
        debug!(process = %process_name, pid, "WASAPI process loopback stopped");
        if let Err(ref err) = loop_res {
            warn!(%err, process = %process_name, pid, "Process loopback stream terminated with error");
        }
        loop_res
    }
}

/// Find the first running process ID matching `exe_name` (case-insensitive, e.g. `"VRChat.exe"`).
pub fn find_process_id_by_name(exe_name: &str) -> Option<u32> {
    #[cfg(windows)]
    {
        win_process_loopback::find_process_id_by_name(exe_name)
    }
    #[cfg(not(windows))]
    {
        let _ = exe_name;
        None
    }
}

/// Start capturing Translate audio according to `audio_cfg.translate_capture_mode`:
/// - `ProcessLoopback`: watches for `audio_cfg.target_process_name` (default `VRChat.exe`) and
///   captures only its process tree audio; automatically reconnects if the game restarts. Falls
///   back to playback device loopback if OS process loopback activation is unsupported.
/// - `PlaybackDevice`: captures `audio_cfg.fallback_playback_device` (or system default output).
pub fn start_loopback_capture(
    audio_cfg: &AudioConfig,
    event_tx: mpsc::Sender<AudioEvent>,
) -> Result<LoopbackCaptureHandle, AudioError> {
    let audio_cfg = audio_cfg.clone();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let reset_flag = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop_flag);
    let worker_reset = Arc::clone(&reset_flag);

    let worker = thread::Builder::new()
        .name("vrc-loopback-capture".to_string())
        .spawn(move || match audio_cfg.translate_capture_mode {
            TranslateCaptureMode::PlaybackDevice => {
                if let Err(err) = run_playback_loopback_until_stop(
                    &audio_cfg,
                    false,
                    &worker_stop,
                    worker_reset,
                    &event_tx,
                ) {
                    warn!(%err, "Playback loopback capture failed");
                    let _ = event_tx.try_send(AudioEvent::DeviceError(err.to_string()));
                }
            }
            TranslateCaptureMode::ProcessLoopback => {
                #[cfg(windows)]
                {
                    let target_name = if audio_cfg.target_process_name.trim().is_empty() {
                        "VRChat.exe".to_string()
                    } else {
                        audio_cfg.target_process_name.trim().to_string()
                    };
                    let mut reported_waiting = false;
                    let mut consecutive_activation_errors = 0u32;

                    while !worker_stop.load(Ordering::Acquire) {
                        if let Some(pid) =
                            win_process_loopback::find_process_id_by_name(&target_name)
                        {
                            reported_waiting = false;
                            match win_process_loopback::capture_pid_until_exit(
                                &target_name,
                                pid,
                                &audio_cfg,
                                &worker_stop,
                                Arc::clone(&worker_reset),
                                &event_tx,
                            ) {
                                Ok(()) => {
                                    consecutive_activation_errors = 0;
                                }
                                Err(err) => {
                                    consecutive_activation_errors += 1;
                                    warn!(
                                        %err,
                                        attempts = consecutive_activation_errors,
                                        "Process loopback failed"
                                    );
                                    if consecutive_activation_errors >= 2 {
                                        warn!("Falling back to playback device loopback");
                                        if let Err(fb_err) = run_playback_loopback_until_stop(
                                            &audio_cfg,
                                            true,
                                            &worker_stop,
                                            Arc::clone(&worker_reset),
                                            &event_tx,
                                        ) {
                                            let _ = event_tx.try_send(AudioEvent::DeviceError(
                                                fb_err.to_string(),
                                            ));
                                        }
                                        break;
                                    }
                                    // Brief pause before retrying process loopback
                                    sleep_interruptible(Duration::from_secs(1), &worker_stop);
                                }
                            }
                        } else {
                            if !reported_waiting {
                                reported_waiting = true;
                                info!(process = %target_name, "Waiting for target process to start");
                                let _ = event_tx.try_send(AudioEvent::SourceStatus(
                                    LoopbackStatus::WaitingForProcess(target_name.clone()),
                                ));
                            }
                            sleep_interruptible(PROCESS_POLL_INTERVAL, &worker_stop);
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = event_tx.try_send(AudioEvent::DeviceError(
                        "Process loopback is only supported on Windows".to_string(),
                    ));
                }
            }
        })
        .map_err(|e| AudioError::Loopback(format!("failed to spawn loopback thread: {e}")))?;

    Ok(LoopbackCaptureHandle {
        stop_flag,
        reset_flag,
        worker: Some(worker),
    })
}

fn sleep_interruptible(total: Duration, stop_flag: &AtomicBool) {
    let start = Instant::now();
    while start.elapsed() < total && !stop_flag.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_lookup_finds_self_or_missing_cleanly() {
        assert!(find_process_id_by_name("__nonexistent_vrcmutehelper_proc__.exe").is_none());
        #[cfg(windows)]
        {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(name) = exe.file_name().and_then(|n| n.to_str()) {
                    assert!(
                        find_process_id_by_name(name).is_some(),
                        "expected to find current test process {name}"
                    );
                }
            }
        }
    }

    #[test]
    fn loopback_status_labels_are_concise() {
        assert_eq!(
            LoopbackStatus::WaitingForProcess("VRChat.exe".into()).hud_label(),
            "等待 VRChat.exe"
        );
        assert_eq!(
            LoopbackStatus::ProcessAttached {
                process_name: "VRChat.exe".into(),
                pid: 42
            }
            .hud_label(),
            "VRChat.exe"
        );
        assert!(
            LoopbackStatus::PlaybackAttached {
                device_name: "Headphones (Oculus Virtual Audio Device)".into(),
                fallback: true
            }
            .hud_label()
            .starts_with("回退设备 · ")
        );
    }
}
