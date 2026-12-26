//! Safe Windows 10 2004+ WASAPI Process-Tree Loopback capture stream.

use std::marker::PhantomData;
use std::mem::{size_of, ManuallyDrop};
use std::rc::Rc;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use tracing::debug;
use windows::core::{implement, Interface, Ref, HRESULT};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, IAgileObject, IAgileObject_Impl, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;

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
            // SAFETY: `op` is a valid COM interface passed by Windows upon completion.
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

struct ComGuard {
    should_uninit: bool,
    // Keep `!Send` / `!Sync` so `CoUninitialize` always runs on the initializing thread.
    _not_send: PhantomData<Rc<()>>,
}

impl ComGuard {
    fn init_mta() -> Self {
        // SAFETY: Initializing MTA on the current capture thread; paired with `CoUninitialize`.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: hr.is_ok(),
            _not_send: PhantomData,
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Paired with `CoInitializeEx` on the same thread (enforced by `!Send`).
            unsafe { CoUninitialize() };
        }
    }
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned event handle from `CreateEventW`.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Ensures `ReleaseBuffer` runs even if the caller's sample callback panics.
struct BufferReleaseGuard<'a> {
    client: &'a IAudioCaptureClient,
    num_frames: u32,
    released: bool,
}

impl<'a> BufferReleaseGuard<'a> {
    fn new(client: &'a IAudioCaptureClient, num_frames: u32) -> Self {
        Self {
            client,
            num_frames,
            released: false,
        }
    }

    fn release(mut self) -> Result<(), String> {
        self.released = true;
        // SAFETY: Matches the preceding successful `GetBuffer` with `self.num_frames`.
        unsafe { self.client.ReleaseBuffer(self.num_frames) }
            .map_err(|e| format!("ReleaseBuffer: {e}"))
    }
}

impl Drop for BufferReleaseGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            // SAFETY: Best-effort cleanup on unwind after a successful `GetBuffer`.
            unsafe {
                let _ = self.client.ReleaseBuffer(self.num_frames);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum CaptureFormat {
    Float32,
    Pcm16,
}

/// Outcome of waiting for one WASAPI event notification cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollOutcome {
    /// Zero or more packets were drained after the event signaled.
    Packets,
    /// Timed out waiting for audio packets.
    Timeout,
}

/// Owns an active WASAPI process-tree loopback client, event handle, and MTA guard.
///
/// Field drop order is significant: stop & release COM audio clients before closing
/// the event handle and uninitializing COM.
pub struct ProcessLoopbackStream {
    capture_client: IAudioCaptureClient,
    audio_client: IAudioClient,
    event_handle: HandleGuard,
    _com: ComGuard,
    format: CaptureFormat,
    channels: u16,
    started: bool,
    f32_scratch: Vec<f32>,
}

impl ProcessLoopbackStream {
    /// Attach to `pid` (including child processes) and initialize the WASAPI loopback client.
    pub fn open(pid: u32, sample_rate: u32, channels: u16) -> Result<Self, String> {
        let com = ComGuard::init_mta();
        let audio_client = activate_process_loopback_client(pid)?;
        let format = init_client_format(&audio_client, sample_rate, channels)?;

        // SAFETY: Creates an unnamed auto-reset Win32 event handle.
        let raw_event = unsafe { CreateEventW(None, false, false, None) }
            .map_err(|e| format!("CreateEventW failed: {e}"))?;
        let event_handle = HandleGuard(raw_event);

        // SAFETY: `raw_event` stays valid for the lifetime of `audio_client` (dropped after it).
        unsafe { audio_client.SetEventHandle(raw_event) }
            .map_err(|e| format!("SetEventHandle failed: {e}"))?;

        // SAFETY: `audio_client` is initialized and supports `IAudioCaptureClient`.
        let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService() }
            .map_err(|e| format!("GetService<IAudioCaptureClient>: {e}"))?;

        Ok(Self {
            capture_client,
            audio_client,
            event_handle,
            _com: com,
            format,
            channels,
            started: false,
            f32_scratch: Vec::with_capacity(4096),
        })
    }

    /// Start the underlying WASAPI capture stream (`IAudioClient::Start`).
    pub fn start(&mut self) -> Result<(), String> {
        // SAFETY: `audio_client` is initialized with an event handle attached.
        unsafe { self.audio_client.Start() }
            .map_err(|e| format!("IAudioClient::Start failed: {e}"))?;
        self.started = true;
        Ok(())
    }

    /// Drain and discard all packets currently queued in the WASAPI capture buffer without
    /// waiting for new events.
    ///
    /// Returns the number of discarded packets. Callers invoke this after a pipeline generation
    /// reset so audio captured before the reset cannot be stamped with the new generation.
    pub fn discard_buffered_packets(&mut self) -> Result<usize, String> {
        let mut discarded = 0usize;
        loop {
            // SAFETY: `self.capture_client` is valid on this COM apartment while `self` is alive.
            let packet_frames = unsafe { self.capture_client.GetNextPacketSize() }
                .map_err(|e| format!("GetNextPacketSize: {e}"))?;
            if packet_frames == 0 {
                return Ok(discarded);
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            // SAFETY: All out-pointers are valid and writable on the current stack frame.
            unsafe {
                self.capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut flags,
                    None,
                    None,
                )
            }
            .map_err(|e| format!("GetBuffer: {e}"))?;

            let release_guard = BufferReleaseGuard::new(&self.capture_client, num_frames);
            release_guard.release()?;
            if num_frames == 0 {
                return Ok(discarded);
            }
            discarded += 1;
        }
    }

    /// Wait up to `timeout_ms` for audio packets and pass interleaved `f32` slices to `on_packet`.
    pub fn poll_packets(
        &mut self,
        timeout_ms: u32,
        mut on_packet: impl FnMut(&[f32]),
    ) -> Result<PollOutcome, String> {
        // SAFETY: `self.event_handle.0` is a valid event handle owned by `self`.
        let wait = unsafe { WaitForSingleObject(self.event_handle.0, timeout_ms) };
        if wait == WAIT_TIMEOUT {
            return Ok(PollOutcome::Timeout);
        }
        if wait != WAIT_OBJECT_0 {
            return Err(format!("WaitForSingleObject: {wait:?}"));
        }

        loop {
            // SAFETY: `capture_client` is valid on this COM apartment.
            let packet_frames = unsafe { self.capture_client.GetNextPacketSize() }
                .map_err(|e| format!("GetNextPacketSize: {e}"))?;
            if packet_frames == 0 {
                return Ok(PollOutcome::Packets);
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            // SAFETY: All out-pointers are valid and writable.
            unsafe {
                self.capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut flags,
                    None,
                    None,
                )
            }
            .map_err(|e| format!("GetBuffer: {e}"))?;

            let release_guard = BufferReleaseGuard::new(&self.capture_client, num_frames);
            let total_samples = (num_frames as usize)
                .checked_mul(self.channels as usize)
                .ok_or_else(|| "WASAPI packet sample count overflow".to_string())?;

            if total_samples > 0 {
                if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                    self.f32_scratch.clear();
                    self.f32_scratch.resize(total_samples, 0.0);
                    on_packet(&self.f32_scratch);
                } else {
                    match self.format {
                        CaptureFormat::Float32 => {
                            let total_bytes = total_samples
                                .checked_mul(size_of::<f32>())
                                .ok_or_else(|| "WASAPI Float32 byte count overflow".to_string())?;
                            if data_ptr.cast::<f32>().is_aligned() {
                                // SAFETY: `data_ptr` is non-null, 4-byte aligned, and valid until `ReleaseBuffer`.
                                let slice = unsafe {
                                    std::slice::from_raw_parts(
                                        data_ptr.cast::<f32>(),
                                        total_samples,
                                    )
                                };
                                on_packet(slice);
                            } else {
                                // SAFETY: `data_ptr` is non-null and valid for `total_bytes` bytes (align 1).
                                let bytes =
                                    unsafe { std::slice::from_raw_parts(data_ptr, total_bytes) };
                                self.f32_scratch.clear();
                                self.f32_scratch.extend(bytes.chunks_exact(4).map(|b| {
                                    f32::from_ne_bytes([b[0], b[1], b[2], b[3]])
                                }));
                                on_packet(&self.f32_scratch);
                            }
                        }
                        CaptureFormat::Pcm16 => {
                            let total_bytes = total_samples
                                .checked_mul(size_of::<i16>())
                                .ok_or_else(|| "WASAPI Pcm16 byte count overflow".to_string())?;
                            // SAFETY: `data_ptr` is non-null and valid for `total_bytes` bytes (align 1).
                            let bytes =
                                unsafe { std::slice::from_raw_parts(data_ptr, total_bytes) };
                            self.f32_scratch.clear();
                            self.f32_scratch.extend(bytes.chunks_exact(2).map(|b| {
                                i16::from_ne_bytes([b[0], b[1]]) as f32 / 32768.0
                            }));
                            on_packet(&self.f32_scratch);
                        }
                    }
                }
            }

            release_guard.release()?;
        }
    }
}

impl Drop for ProcessLoopbackStream {
    fn drop(&mut self) {
        if self.started {
            // SAFETY: Stopping a started audio client before releasing interfaces.
            unsafe {
                let _ = self.audio_client.Stop();
            }
        }
    }
}

fn activate_process_loopback_client(pid: u32) -> Result<IAudioClient, String> {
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
    // `ActivateAudioInterfaceAsync` copies the blob synchronously before returning, and
    // `ManuallyDrop` prevents `PropVariantClear` from calling `CoTaskMemFree` on stack memory.
    let mut prop_var = ManuallyDrop::new(PROPVARIANT::default());
    // SAFETY: Initializing union fields of a newly default-constructed `PROPVARIANT` as `VT_BLOB`
    // pointing to `activation_params` which outlives the `ActivateAudioInterfaceAsync` call.
    unsafe {
        (*prop_var.Anonymous.Anonymous).vt = VT_BLOB;
        (*prop_var.Anonymous.Anonymous).Anonymous.blob.cbSize =
            size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32;
        (*prop_var.Anonymous.Anonymous).Anonymous.blob.pBlobData =
            (&mut activation_params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast::<u8>();
    }

    let (tx, rx) = std_mpsc::sync_channel(1);
    let handler: IActivateAudioInterfaceCompletionHandler = ActivationHandler { tx }.into();

    // SAFETY: `prop_var` points to valid `VT_BLOB` params and `handler` is a valid agile COM sink.
    let _operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*prop_var as *const PROPVARIANT),
            &handler,
        )
    }
    .map_err(|e| format!("ActivateAudioInterfaceAsync: {e}"))?;

    rx.recv_timeout(Duration::from_secs(5))
        .map_err(|_| "timed out waiting for WASAPI process loopback activation".to_string())?
        .map_err(|e| format!("process loopback activation failed: {e}"))
}

fn init_client_format(
    audio_client: &IAudioClient,
    sample_rate: u32,
    channels: u16,
) -> Result<CaptureFormat, String> {
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    let duration_hns: i64 = 200_000; // 20 ms

    let wfx_f32 = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * channels as u32 * 4,
        nBlockAlign: channels * 4,
        wBitsPerSample: 32,
        cbSize: 0,
    };

    // SAFETY: `wfx_f32` is a valid `WAVEFORMATEX` matching the requested shared loopback stream.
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
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * channels as u32 * 2,
        nBlockAlign: channels * 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    // SAFETY: `wfx_i16` is a valid `WAVEFORMATEX` fallback.
    unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            duration_hns,
            0,
            &wfx_i16,
            None,
        )
    }
    .map_err(|e| format!("IAudioClient::Initialize failed: {e}"))?;
    Ok(CaptureFormat::Pcm16)
}
