//! `--debug` recognition audio WAV dumper (`_vad.wav` + paired `_origin.wav`).
//!
//! When `--debug` is active, every recognition session (`Speak` STT, `Translate` Cascade ASR /
//! LiveTranslate) lazily streams the exact 16 kHz mono 16-bit LE PCM bytes enqueued for the model
//! into `<channel>_s<id>_<timestamp>_vad.wav` under `<log_dir>/debug-audio/<YYYYMMDD-HHMMSS>/`.
//!
//! For `Speak`, a paired `<channel>_s<id>_<timestamp>_origin.wav` is recorded alongside `_vad.wav`
//! from the raw pre-VAD 16 kHz mono stream (including a 2.0-second pre-roll ring buffer before
//! VAD onset), allowing direct A/B comparison in media players like PotPlayer.
//!
//! When `--debug` is not active, [`DebugAudioRecorder::for_session`] and [`speak_raw_tap`] return
//! `None` and no directory, file, or extra audio copy is ever created.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::Local;
use tracing::{info, warn};
use vrc_audio::{RawPcmTap, TARGET_SAMPLE_RATE_HZ, VAD_FRAME_MS};

/// Mono 16-bit PCM channel count matching `vrc_audio`'s resampler output.
const WAV_CHANNELS: u16 = 1;
/// 16-bit signed Little-Endian PCM sample width.
const WAV_BITS_PER_SAMPLE: u16 = 16;
/// Standard RIFF/WAVE header size for uncompressed PCM.
const WAV_HEADER_BYTES: usize = 44;
/// Raw pre-VAD history retained before `SpeechStart` so `_origin.wav` reveals late VAD onset
/// (2000 ms / 16 ms = 125 frames = 64 KiB).
const ORIGIN_PRE_ROLL_FRAMES: usize = (2_000 / VAD_FRAME_MS) as usize;

struct DebugAudioGlobal {
    dir: PathBuf,
    speak_origin: Arc<OriginAudioHub>,
}

static DEBUG_AUDIO: OnceLock<DebugAudioGlobal> = OnceLock::new();

/// Enable per-session recognition audio WAV dumping under `<log_dir>/debug-audio/<run-timestamp>/`.
///
/// Called once at startup when `--debug` is passed. Returns the resolved per-run output directory
/// (created lazily on the first non-empty PCM write).
pub(crate) fn enable_debug_audio(log_dir: &Path) -> PathBuf {
    let run_stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    let dir = log_dir.join("debug-audio").join(run_stamp);
    let _ = DEBUG_AUDIO.set(DebugAudioGlobal {
        dir: dir.clone(),
        speak_origin: Arc::new(OriginAudioHub::new(ORIGIN_PRE_ROLL_FRAMES)),
    });
    dir
}

/// Return the pre-VAD raw PCM tap for the Speak microphone when `--debug` is enabled.
pub(crate) fn speak_raw_tap() -> Option<RawPcmTap> {
    let hub = Arc::clone(&DEBUG_AUDIO.get()?.speak_origin);
    Some(Arc::new(move |samples: &[i16]| hub.push_frame(samples)))
}

/// Discard stale pre-VAD ring frames when the Speak microphone stops or reopens.
pub(crate) fn clear_speak_origin_ring() {
    if let Some(global) = DEBUG_AUDIO.get() {
        global.speak_origin.clear_ring();
    }
}

struct OriginHubState {
    ring: VecDeque<Vec<u8>>,
    next_token: u64,
    active: HashMap<u64, DebugAudioRecorder>,
}

/// Thread-safe pre-VAD ring buffer and fan-out hub for paired `*_origin.wav` recordings.
pub(crate) struct OriginAudioHub {
    max_ring_frames: usize,
    state: Mutex<OriginHubState>,
}

impl OriginAudioHub {
    pub(crate) fn new(max_ring_frames: usize) -> Self {
        let cap = max_ring_frames.max(1);
        Self {
            max_ring_frames: cap,
            state: Mutex::new(OriginHubState {
                ring: VecDeque::with_capacity(cap + 1),
                next_token: 1,
                active: HashMap::new(),
            }),
        }
    }

    /// Record a raw 16 kHz mono PCM16 frame into the rolling pre-buffer and any active `_origin`
    /// session recorders.
    pub(crate) fn push_frame(&self, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        bytes.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        for rec in guard.active.values_mut() {
            rec.write_pcm(&bytes);
        }
        guard.ring.push_back(bytes);
        while guard.ring.len() > self.max_ring_frames {
            guard.ring.pop_front();
        }
    }

    /// Clear buffered pre-VAD frames without disturbing already-active recorders.
    pub(crate) fn clear_ring(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.ring.clear();
        }
    }

    /// Start a paired `<stem>_origin.wav` recording seeded with the rolling pre-VAD ring buffer.
    pub(crate) fn start_recording(
        &self,
        dir: PathBuf,
        channel: &'static str,
        session_id: u64,
        stem: &str,
    ) -> u64 {
        let mut recorder = DebugAudioRecorder::with_fixed_stem(
            dir,
            channel,
            session_id,
            format!("{stem}_origin"),
        );
        let Ok(mut guard) = self.state.lock() else {
            return 0;
        };
        for frame in &guard.ring {
            recorder.write_pcm(frame);
        }
        let token = guard.next_token;
        guard.next_token = guard.next_token.wrapping_add(1).max(1);
        guard.active.insert(token, recorder);
        token
    }

    /// Detach and finalize the paired `_origin.wav` recorder (flushing disk I/O outside the lock).
    pub(crate) fn finish_recording(&self, token: u64) {
        let recorder = self
            .state
            .lock()
            .ok()
            .and_then(|mut guard| guard.active.remove(&token));
        if let Some(mut rec) = recorder {
            rec.finish();
        }
    }
}

/// Build a standard 44-byte RIFF/WAVE header for 16 kHz mono 16-bit signed LE PCM.
fn build_wav_header(data_bytes: u64, sample_rate: u32, channels: u16) -> [u8; WAV_HEADER_BYTES] {
    let byte_rate = sample_rate
        .saturating_mul(u32::from(channels))
        .saturating_mul(u32::from(WAV_BITS_PER_SAMPLE / 8));
    let block_align = channels.saturating_mul(WAV_BITS_PER_SAMPLE / 8);
    let data_len = u32::try_from(data_bytes).unwrap_or(u32::MAX);
    let riff_size = data_len.saturating_add(36);

    let mut header = [0u8; WAV_HEADER_BYTES];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&riff_size.to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // AudioFormat = 1 (PCM)
    header[22..24].copy_from_slice(&channels.to_le_bytes());
    header[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&block_align.to_le_bytes());
    header[34..36].copy_from_slice(&WAV_BITS_PER_SAMPLE.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_len.to_le_bytes());
    header
}

fn sanitize_channel_slug(channel: &str) -> String {
    let slug: String = channel
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('_');
    if trimmed.is_empty() {
        "audio".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Create a unique `.wav` file inside `dir`, appending `_1`, `_2`, ... if the same millisecond
/// filename already exists.
fn create_unique_wav_file(dir: &Path, stem: &str) -> io::Result<(PathBuf, File)> {
    fs::create_dir_all(dir)?;
    for suffix in 0u32..1000 {
        let filename = if suffix == 0 {
            format!("{stem}.wav")
        } else {
            format!("{stem}_{suffix}.wav")
        };
        let path = dir.join(filename);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("exhausted unique debug WAV filenames for stem '{stem}'"),
    ))
}

struct OpenWav {
    path: PathBuf,
    writer: BufWriter<File>,
    data_bytes: u64,
}

/// Streaming per-session debug WAV recorder.
///
/// Opens its output file lazily on the first non-empty PCM chunk and patches the 44-byte RIFF/WAVE
/// header on [`Self::finish`] or [`Drop`], ensuring even cancelled sessions remain playable.
/// When paired with an [`OriginAudioHub`], automatically starts and finalizes a sibling
/// `<stem>_origin.wav` sharing the exact same session stem as `<stem>_vad.wav`.
pub(crate) struct DebugAudioRecorder {
    dir: PathBuf,
    channel: &'static str,
    session_id: u64,
    sample_rate: u32,
    fixed_stem: Option<String>,
    origin_hub: Option<Arc<OriginAudioHub>>,
    origin_token: Option<u64>,
    open: Option<OpenWav>,
    failed: bool,
    finished: bool,
}

impl DebugAudioRecorder {
    /// Construct a recorder for this session if `--debug` audio dumping is enabled.
    pub(crate) fn for_session(channel: &'static str, session_id: u64) -> Option<Self> {
        let global = DEBUG_AUDIO.get()?;
        let origin_hub = channel
            .eq_ignore_ascii_case("speak")
            .then(|| Arc::clone(&global.speak_origin));
        Some(Self {
            dir: global.dir.clone(),
            channel,
            session_id,
            sample_rate: TARGET_SAMPLE_RATE_HZ,
            fixed_stem: None,
            origin_hub,
            origin_token: None,
            open: None,
            failed: false,
            finished: false,
        })
    }

    /// Construct a standalone `_vad.wav` recorder targeting an explicit directory (for tests).
    #[cfg(test)]
    pub(crate) fn new(dir: PathBuf, channel: &'static str, session_id: u64) -> Self {
        Self {
            dir,
            channel,
            session_id,
            sample_rate: TARGET_SAMPLE_RATE_HZ,
            fixed_stem: None,
            origin_hub: None,
            origin_token: None,
            open: None,
            failed: false,
            finished: false,
        }
    }

    /// Construct a `_vad.wav` recorder paired with an explicit [`OriginAudioHub`] (for tests).
    #[cfg(test)]
    pub(crate) fn with_origin_hub(
        dir: PathBuf,
        channel: &'static str,
        session_id: u64,
        hub: Arc<OriginAudioHub>,
    ) -> Self {
        Self {
            dir,
            channel,
            session_id,
            sample_rate: TARGET_SAMPLE_RATE_HZ,
            fixed_stem: None,
            origin_hub: Some(hub),
            origin_token: None,
            open: None,
            failed: false,
            finished: false,
        }
    }

    fn with_fixed_stem(dir: PathBuf, channel: &'static str, session_id: u64, stem: String) -> Self {
        Self {
            dir,
            channel,
            session_id,
            sample_rate: TARGET_SAMPLE_RATE_HZ,
            fixed_stem: Some(stem),
            origin_hub: None,
            origin_token: None,
            open: None,
            failed: false,
            finished: false,
        }
    }

    /// Append raw 16 kHz mono 16-bit LE PCM bytes to this session's debug WAV file.
    pub(crate) fn write_pcm(&mut self, bytes: &[u8]) {
        if bytes.is_empty() || self.failed || self.finished {
            return;
        }
        if self.open.is_none() {
            let (base_stem, file_stem) = match &self.fixed_stem {
                Some(stem) => (None, stem.clone()),
                None => {
                    let slug = sanitize_channel_slug(self.channel);
                    let stamp = Local::now().format("%Y%m%d_%H%M%S_%3f");
                    let base = format!("{slug}_s{:04}_{stamp}", self.session_id);
                    let vad = format!("{base}_vad");
                    (Some(base), vad)
                }
            };
            match create_unique_wav_file(&self.dir, &file_stem).and_then(|(path, file)| {
                let mut writer = BufWriter::new(file);
                let placeholder = build_wav_header(0, self.sample_rate, WAV_CHANNELS);
                writer.write_all(&placeholder)?;
                Ok(OpenWav {
                    path,
                    writer,
                    data_bytes: 0,
                })
            }) {
                Ok(open) => {
                    self.open = Some(open);
                    // Start the paired `_origin.wav` with the exact same base stem so media
                    // players sort `..._origin.wav` and `..._vad.wav` adjacent to each other.
                    if let (Some(hub), Some(base)) = (&self.origin_hub, base_stem.as_deref()) {
                        let token = hub.start_recording(
                            self.dir.clone(),
                            self.channel,
                            self.session_id,
                            base,
                        );
                        if token != 0 {
                            self.origin_token = Some(token);
                        }
                    }
                }
                Err(err) => {
                    self.failed = true;
                    warn!(
                        channel = self.channel,
                        session_id = self.session_id,
                        %err,
                        "Failed to open debug audio WAV file"
                    );
                    return;
                }
            }
        }

        if let Some(open) = self.open.as_mut() {
            if let Err(err) = open.writer.write_all(bytes) {
                self.failed = true;
                warn!(
                    channel = self.channel,
                    session_id = self.session_id,
                    path = %open.path.display(),
                    %err,
                    "Failed to write debug audio WAV chunk"
                );
                return;
            }
            open.data_bytes = open.data_bytes.saturating_add(bytes.len() as u64);
        }
    }

    /// Flush buffered PCM, patch the RIFF/WAVE header sizes, and close the file. Idempotent.
    pub(crate) fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let (Some(hub), Some(token)) = (self.origin_hub.as_ref(), self.origin_token.take()) {
            hub.finish_recording(token);
        }
        let Some(mut open) = self.open.take() else {
            return;
        };
        if self.failed {
            return;
        }

        let finalize = (|| -> io::Result<()> {
            open.writer.flush()?;
            let mut file = open.writer.into_inner().map_err(|e| e.into_error())?;
            file.seek(SeekFrom::Start(0))?;
            let header = build_wav_header(open.data_bytes, self.sample_rate, WAV_CHANNELS);
            file.write_all(&header)?;
            file.flush()?;
            Ok(())
        })();

        match finalize {
            Ok(()) => {
                let bytes_per_sec = f64::from(self.sample_rate)
                    * f64::from(WAV_CHANNELS)
                    * f64::from(WAV_BITS_PER_SAMPLE / 8);
                let duration_secs = open.data_bytes as f64 / bytes_per_sec;
                info!(
                    channel = self.channel,
                    session_id = self.session_id,
                    bytes = open.data_bytes,
                    duration_secs = format_args!("{duration_secs:.2}"),
                    path = %open.path.display(),
                    "Saved debug recognition audio WAV"
                );
            }
            Err(err) => {
                warn!(
                    channel = self.channel,
                    session_id = self.session_id,
                    path = %open.path.display(),
                    %err,
                    "Failed to finalize debug audio WAV header"
                );
            }
        }
    }
}

impl Drop for DebugAudioRecorder {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "vrc-debug-audio-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn empty_session_creates_no_directory_or_wav_file() {
        let root = TempTestDir::new("empty");
        let out_dir = root.join("debug-audio-empty");
        {
            let mut rec = DebugAudioRecorder::new(out_dir.clone(), "Speak", 1);
            rec.write_pcm(&[]);
            rec.finish();
        }
        assert!(!out_dir.exists());
    }

    #[test]
    fn writes_valid_wav_header_and_exact_pcm_payload_on_drop_and_finish() {
        let root = TempTestDir::new("ok");
        let out_dir = root.join("debug-audio-ok");
        let chunk1 = [0x01u8, 0x00, 0xFE, 0xFF];
        let chunk2 = [0x10u8, 0x20, 0x30, 0x40, 0x50, 0x60];

        {
            let mut rec = DebugAudioRecorder::new(out_dir.clone(), "Speak", 7);
            rec.write_pcm(&chunk1);
            rec.write_pcm(&chunk2);
            // Explicitly finalize twice to verify idempotence, then Drop also runs.
            rec.finish();
            rec.finish();
            // Post-finish writes must be ignored.
            rec.write_pcm(&[0xAA, 0xBB]);
        }

        let entries: Vec<PathBuf> = fs::read_dir(&out_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1);
        let name = entries[0].file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("speak_s0007_"), "unexpected name: {name}");
        assert!(name.ends_with("_vad.wav"), "unexpected suffix: {name}");

        let data = fs::read(&entries[0]).unwrap();
        let expected_pcm_len = (chunk1.len() + chunk2.len()) as u32;
        assert_eq!(data.len(), WAV_HEADER_BYTES + expected_pcm_len as usize);
        assert_eq!(&data[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(data[4..8].try_into().unwrap()),
            expected_pcm_len + 36
        );
        assert_eq!(&data[8..12], b"WAVE");
        assert_eq!(&data[12..16], b"fmt ");
        assert_eq!(u16::from_le_bytes(data[20..22].try_into().unwrap()), 1); // PCM
        assert_eq!(u16::from_le_bytes(data[22..24].try_into().unwrap()), 1); // mono
        assert_eq!(
            u32::from_le_bytes(data[24..28].try_into().unwrap()),
            TARGET_SAMPLE_RATE_HZ
        );
        assert_eq!(
            u32::from_le_bytes(data[28..32].try_into().unwrap()),
            TARGET_SAMPLE_RATE_HZ * 2
        );
        assert_eq!(u16::from_le_bytes(data[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(data[34..36].try_into().unwrap()), 16);
        assert_eq!(&data[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(data[40..44].try_into().unwrap()),
            expected_pcm_len
        );
        assert_eq!(&data[44..48], &chunk1);
        assert_eq!(&data[48..54], &chunk2);
    }

    #[test]
    fn paired_origin_and_vad_share_stem_and_preserve_preroll_plus_live_frames() {
        let root = TempTestDir::new("paired");
        let out_dir = root.join("paired");
        // Keep last 2 pre-roll frames; push 3 before onset so frame 1 is evicted.
        let hub = Arc::new(OriginAudioHub::new(2));
        hub.push_frame(&[10i16, 11]);
        hub.push_frame(&[20i16, 21]);
        hub.push_frame(&[30i16, 31]);

        {
            let mut rec = DebugAudioRecorder::with_origin_hub(
                out_dir.clone(),
                "Speak",
                11,
                Arc::clone(&hub),
            );
            // VAD audio starts with frame 3 (plus a live frame 4).
            rec.write_pcm(&[30i16, 31].iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<_>>());
            // Raw stream receives frame 4 while session is active.
            hub.push_frame(&[40i16, 41]);
            rec.finish();
            // Frame 5 arrives after finish and must not enter the closed `_origin.wav`.
            hub.push_frame(&[50i16, 51]);
        }

        let mut names: Vec<String> = fs::read_dir(&out_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names.len(), 2, "expected paired origin + vad: {names:?}");
        let origin_stem = names[0].strip_suffix("_origin.wav").unwrap();
        let vad_stem = names[1].strip_suffix("_vad.wav").unwrap();
        assert_eq!(origin_stem, vad_stem);
        assert!(origin_stem.starts_with("speak_s0011_"));

        let origin_bytes = fs::read(out_dir.join(&names[0])).unwrap();
        let vad_bytes = fs::read(out_dir.join(&names[1])).unwrap();
        // Origin has pre-roll frames [20, 21], [30, 31] + live frame [40, 41] = 6 samples = 12 bytes.
        let expected_origin: Vec<u8> = [20i16, 21, 30, 31, 40, 41]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        assert_eq!(&origin_bytes[WAV_HEADER_BYTES..], &expected_origin[..]);
        // VAD has only what was written to `rec`: [30, 31] = 4 bytes.
        let expected_vad: Vec<u8> = [30i16, 31].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(&vad_bytes[WAV_HEADER_BYTES..], &expected_vad[..]);
    }

    #[test]
    fn drop_without_finish_still_patches_wav_header() {
        let root = TempTestDir::new("drop");
        let out_dir = root.join("debug-audio-drop");
        {
            let mut rec = DebugAudioRecorder::new(out_dir.clone(), "Translate", 2);
            rec.write_pcm(&[1, 2, 3, 4, 5, 6, 7, 8]);
        }
        let wav_path = fs::read_dir(&out_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let data = fs::read(wav_path).unwrap();
        assert_eq!(data.len(), WAV_HEADER_BYTES + 8);
        assert_eq!(u32::from_le_bytes(data[4..8].try_into().unwrap()), 44);
        assert_eq!(u32::from_le_bytes(data[40..44].try_into().unwrap()), 8);
    }

    #[test]
    fn create_unique_wav_file_avoids_overwriting_existing_stem() {
        let root = TempTestDir::new("unique");
        let out_dir = root.join("unique");
        let (p1, _f1) = create_unique_wav_file(&out_dir, "speak_s0001_test_vad").unwrap();
        let (p2, _f2) = create_unique_wav_file(&out_dir, "speak_s0001_test_vad").unwrap();
        assert_ne!(p1, p2);
        assert!(p1.ends_with("speak_s0001_test_vad.wav"));
        assert!(p2.ends_with("speak_s0001_test_vad_1.wav"));
    }

    #[test]
    fn sanitize_channel_slug_handles_non_alnum_and_empty() {
        assert_eq!(sanitize_channel_slug("Speak"), "speak");
        assert_eq!(sanitize_channel_slug("Translate ASR"), "translate_asr");
        assert_eq!(sanitize_channel_slug("!!!"), "audio");
    }
}
