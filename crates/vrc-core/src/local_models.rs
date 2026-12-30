//! Built-in local model catalog, storage layout, hardware profiles, and download source routing.
//!
//! Local models run completely offline via on-demand downloaded runtimes (e.g. `llama-server.exe`)
//! and public GGUF weights hosted on ModelScope (direct high-speed in mainland China) and
//! Hugging Face (global mirror), requiring zero self-hosted download servers and zero API keys.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::models::{ModelCapability, ModelConfig, ModelProtocol};

/// Built-in local provider ID used when registering downloaded local models into [`crate::ModelRegistry`].
pub const LOCAL_PROVIDER_ID: &str = "local";

/// Default loopback OpenAI-compatible base URL served by VRCMuteHelper's local gateway.
pub const DEFAULT_LOCAL_BASE_URL: &str = "http://127.0.0.1:18432/v1";

/// Pinned `ggml-org/llama.cpp` release tag matched to the built-in local model catalog.
pub const LLAMA_CPP_PINNED_TAG: &str = "b13729";

/// Pinned Windows x64 Vulkan prebuilt archive filename (supports both Vulkan GPU and `-ngl 0` CPU).
pub const LLAMA_CPP_PINNED_ASSET_NAME: &str = "llama-b13729-bin-win-vulkan-x64.zip";

/// Direct download URL for the pinned `llama.cpp` Windows x64 runtime archive (bypasses GitHub API rate limits).
pub const LLAMA_CPP_PINNED_DOWNLOAD_URL: &str =
    "https://github.com/ggml-org/llama.cpp/releases/download/b13729/llama-b13729-bin-win-vulkan-x64.zip";

/// Official `llama.cpp` GitHub Release page for the pinned build (used for manual download fallback).
pub const LLAMA_CPP_RELEASES_PAGE_URL: &str =
    "https://github.com/ggml-org/llama.cpp/releases/tag/b13729";

/// Pinned `k2-fsa/sherpa-onnx` release tag supporting SenseVoice, Fun-ASR-Nano, and Qwen3-ASR.
pub const SHERPA_ONNX_PINNED_TAG: &str = "v1.13.8";

/// Pinned Windows x64 shared-MT prebuilt archive filename for `sherpa-onnx` (self-contained CRT).
pub const SHERPA_ONNX_PINNED_ASSET_NAME: &str =
    "sherpa-onnx-v1.13.8-win-x64-shared-MT-Release.tar.bz2";

/// Direct download URL for the pinned `sherpa-onnx` Windows x64 runtime archive.
pub const SHERPA_ONNX_PINNED_DOWNLOAD_URL: &str =
    "https://github.com/k2-fsa/sherpa-onnx/releases/download/v1.13.8/sherpa-onnx-v1.13.8-win-x64-shared-MT-Release.tar.bz2";

/// Official `sherpa-onnx` GitHub Release page for the pinned build (used for manual download fallback).
pub const SHERPA_ONNX_RELEASES_PAGE_URL: &str =
    "https://github.com/k2-fsa/sherpa-onnx/releases/tag/v1.13.8";

/// Validation state of a managed local runtime executable (`llama-server` or `sherpa-onnx`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalRuntimeCheck {
    /// Executable is present and passes header validation.
    Ready,
    /// Executable does not exist at the expected path.
    Missing,
    /// File exists at the expected path but failed validity checks (empty or invalid PE header).
    Invalid(String),
}

/// Default idle unload timeout (seconds) after closing both Speak and Translate HUDs before
/// stopping the local inference processes to return RAM/VRAM to VRChat.
pub const DEFAULT_IDLE_UNLOAD_SECS: u64 = 50;

/// Minimum allowed idle unload timeout (seconds).
pub const MIN_IDLE_UNLOAD_SECS: u64 = 15;

/// Maximum allowed idle unload timeout (seconds).
pub const MAX_IDLE_UNLOAD_SECS: u64 = 600;

/// Preferred mirror source for downloading local model weights.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum LocalDownloadSource {
    /// Try ModelScope first (fast direct download in China), then fall back to Hugging Face.
    #[default]
    Auto,
    /// Download exclusively from ModelScope (`modelscope.cn`).
    ModelScope,
    /// Download exclusively from Hugging Face (`huggingface.co`).
    HuggingFace,
}

impl LocalDownloadSource {
    /// Human-readable Chinese label for settings UI.
    pub fn display_label(self) -> &'static str {
        match self {
            Self::Auto => "自动（优先魔搭直连）",
            Self::ModelScope => "魔搭社区（国内直连）",
            Self::HuggingFace => "Hugging Face（海外/代理）",
        }
    }

    /// Integer index used by Slint UI controls (`0=Auto, 1=ModelScope, 2=HuggingFace`).
    pub fn as_ui_index(self) -> i32 {
        match self {
            Self::Auto => 0,
            Self::ModelScope => 1,
            Self::HuggingFace => 2,
        }
    }

    /// Convert a Slint UI integer index back to [`LocalDownloadSource`].
    pub fn from_ui_index(idx: i32) -> Self {
        match idx {
            1 => Self::ModelScope,
            2 => Self::HuggingFace,
            _ => Self::Auto,
        }
    }
}

/// Hardware offload profile balancing translation speed against VRChat VRAM/CPU headroom.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum LocalHardwareProfile {
    /// Pure CPU inference (`-ngl 0`) with conservative thread cap; never competes with VRChat VRAM.
    #[default]
    CpuSafe,
    /// Moderate GPU offload (`-ngl 16`) via Vulkan for balanced speed and low VRAM footprint.
    Balanced,
    /// Full GPU offload (`-ngl 99`) via Vulkan for maximum speed when VRAM headroom is ample.
    GpuVulkan,
}

impl LocalHardwareProfile {
    /// Number of transformer layers offloaded to GPU (`--n-gpu-layers` / `-ngl`).
    pub fn gpu_layers(self) -> u32 {
        match self {
            Self::CpuSafe => 0,
            Self::Balanced => 16,
            Self::GpuVulkan => 99,
        }
    }

    /// Conservative CPU thread count for `llama-server` derived from `logical_cpus` so local
    /// inference never starves VRChat or SteamVR frame pacing.
    pub fn recommended_threads(self, logical_cpus: usize) -> usize {
        let cores = logical_cpus.max(2);
        match self {
            Self::CpuSafe => (cores / 2).clamp(2, 8),
            Self::Balanced => (cores / 3).clamp(2, 6),
            Self::GpuVulkan => 2,
        }
    }

    /// CPU thread count for pure-CPU `sherpa-onnx` local ASR.
    ///
    /// Unlike `llama-server`, `sherpa-onnx` always executes on CPU regardless of Vulkan GPU
    /// offload selection, so it must not be throttled down to 2 threads under [`Self::GpuVulkan`].
    pub fn recommended_asr_threads(self, logical_cpus: usize) -> usize {
        let cores = logical_cpus.max(2);
        (cores / 2).clamp(2, 8)
    }

    /// Human-readable Chinese label for settings UI.
    pub fn display_label(self) -> &'static str {
        match self {
            Self::CpuSafe => "纯 CPU（不抢显存，推荐 VR）",
            Self::Balanced => "均衡（轻度 Vulkan 加速）",
            Self::GpuVulkan => "全速 GPU（Vulkan 独显）",
        }
    }

    /// Integer index used by Slint UI controls (`0=CpuSafe, 1=Balanced, 2=GpuVulkan`).
    pub fn as_ui_index(self) -> i32 {
        match self {
            Self::CpuSafe => 0,
            Self::Balanced => 1,
            Self::GpuVulkan => 2,
        }
    }

    /// Convert a Slint UI integer index back to [`LocalHardwareProfile`].
    pub fn from_ui_index(idx: i32) -> Self {
        match idx {
            1 => Self::Balanced,
            2 => Self::GpuVulkan,
            _ => Self::CpuSafe,
        }
    }
}

/// Local inference runtime required by a [`LocalModelSpec`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum LocalRuntimeKind {
    /// Managed `llama-server.exe` process from `ggml-org/llama.cpp` (Vulkan build with CPU fallback).
    LlamaServer,
    /// Managed `sherpa-onnx-offline-websocket-server.exe` process from `k2-fsa/sherpa-onnx`.
    SherpaOnnxAsr,
}

/// ONNX directory layout for [`LocalRuntimeKind::SherpaOnnxAsr`] models extracted from `.tar.bz2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SherpaAsrLayout {
    /// SenseVoice Small (`model.int8.onnx` + `tokens.txt`).
    SenseVoice,
    /// Fun-ASR-Nano (`encoder_adaptor.int8.onnx` + `llm.int8.onnx` + `embedding.int8.onnx` + `Qwen3-0.6B/`).
    FunAsrNano,
    /// Qwen3-ASR (`conv_frontend.onnx` + `encoder.int8.onnx` + `decoder.int8.onnx` + `tokenizer/`).
    Qwen3Asr,
}

impl SherpaAsrLayout {
    /// Relative filename inside `<storage_dir>/models/<id>/` used to locate the extracted directory
    /// inside `.tar.bz2` archives.
    pub fn marker_file(self) -> &'static str {
        match self {
            Self::SenseVoice => "model.int8.onnx",
            Self::FunAsrNano => "encoder_adaptor.int8.onnx",
            Self::Qwen3Asr => "conv_frontend.onnx",
        }
    }

    /// Relative file paths (using `/` separators) that must all exist and be non-empty inside
    /// `<storage_dir>/models/<id>/` before the model is considered installed.
    pub fn required_files(self) -> &'static [&'static str] {
        match self {
            Self::SenseVoice => &["model.int8.onnx", "tokens.txt"],
            Self::FunAsrNano => &[
                "encoder_adaptor.int8.onnx",
                "llm.int8.onnx",
                "embedding.int8.onnx",
                "Qwen3-0.6B/vocab.json",
                "Qwen3-0.6B/merges.txt",
                "Qwen3-0.6B/tokenizer.json",
            ],
            Self::Qwen3Asr => &[
                "conv_frontend.onnx",
                "encoder.int8.onnx",
                "decoder.int8.onnx",
                "tokenizer/merges.txt",
                "tokenizer/tokenizer_config.json",
                "tokenizer/vocab.json",
            ],
        }
    }
}

/// Single file entry within a multi-file ModelScope mirror (used when a ModelScope repo hosts
/// unpacked ONNX weights and tokenizer assets instead of a single `.tar.bz2` archive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalModelMirrorFile {
    /// Local relative destination path inside `<storage_dir>/models/<id>/` using `/` separators.
    pub rel_path: &'static str,
    /// Remote relative path under [`LocalModelSpec::modelscope_url`] using `/` separators.
    pub remote_path: &'static str,
    /// Expected byte size on ModelScope (used for aggregate progress reporting and resume checks).
    pub approx_bytes: u64,
}

impl LocalModelMirrorFile {
    /// Construct a mirror entry whose remote path matches its local installation path.
    pub const fn same_path(rel_path: &'static str, approx_bytes: u64) -> Self {
        Self {
            rel_path,
            remote_path: rel_path,
            approx_bytes,
        }
    }
}

/// Required files for `SenseVoice Small (INT8)` on ModelScope (`pengzhendong/sherpa-onnx-sense-voice-zh-en-ja-ko-yue`).
const SENSEVOICE_MODELSCOPE_FILES: &[LocalModelMirrorFile] = &[
    LocalModelMirrorFile::same_path("model.int8.onnx", 239_233_841),
    LocalModelMirrorFile::same_path("tokens.txt", 315_894),
];

/// Required files for `Qwen3-ASR 1.7B (INT8)` on ModelScope (`zengshuishui/Qwen3-ASR-onnx`).
const QWEN3_ASR_MODELSCOPE_FILES: &[LocalModelMirrorFile] = &[
    LocalModelMirrorFile {
        rel_path: "conv_frontend.onnx",
        remote_path: "model_1.7B/conv_frontend.onnx",
        approx_bytes: 48_080_441,
    },
    LocalModelMirrorFile {
        rel_path: "encoder.int8.onnx",
        remote_path: "model_1.7B/encoder.int8.onnx",
        approx_bytes: 314_222_162,
    },
    LocalModelMirrorFile {
        rel_path: "decoder.int8.onnx",
        remote_path: "model_1.7B/decoder.int8.onnx",
        approx_bytes: 2_037_458_645,
    },
    LocalModelMirrorFile::same_path("tokenizer/merges.txt", 1_671_853),
    LocalModelMirrorFile::same_path("tokenizer/tokenizer_config.json", 12_487),
    LocalModelMirrorFile::same_path("tokenizer/vocab.json", 2_776_833),
];

/// Static specification of a built-in downloadable local model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalModelSpec {
    /// Stable model ID (also used as directory name and `ModelConfig::id` under `"local"`).
    pub id: &'static str,
    /// Friendly display name shown in UI pickers and cards.
    pub display_name: &'static str,
    /// Capability slot served by this model.
    pub capability: ModelCapability,
    /// Wire/runtime protocol used to invoke this model.
    pub protocol: ModelProtocol,
    /// Managed runtime required to execute this model.
    pub runtime: LocalRuntimeKind,
    /// ONNX directory layout for `.tar.bz2` ASR packages; `None` for single-file GGUF weights.
    pub asr_layout: Option<SherpaAsrLayout>,
    /// Target filename (GGUF weight filename or `.tar.bz2` archive filename).
    pub filename: &'static str,
    /// Approximate download size in MiB (used for UI hints and free-space prechecks).
    pub approx_size_mb: u64,
    /// Whether chain-of-thought reasoning should be disabled for low-latency translation.
    pub disable_thinking: bool,
    /// Short hardware recommendation badge.
    pub recommended_hardware: &'static str,
    /// Short Chinese description shown in cards and selectors.
    pub description: &'static str,
    /// Direct download URL on ModelScope (single file/archive URL, or base repo `resolve/master`
    /// URL without trailing slash when [`Self::modelscope_files`] is non-empty).
    pub modelscope_url: &'static str,
    /// Non-empty when the ModelScope mirror hosts unpacked model files instead of a single archive.
    pub modelscope_files: &'static [LocalModelMirrorFile],
    /// Direct download URL on global mirror (Hugging Face or GitHub Releases).
    pub huggingface_url: &'static str,
}

/// Single-file or multi-file download payload resolved for a mirror candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalDownloadPayload {
    /// Download a single GGUF weight file or `.tar.bz2` archive from `url`.
    SingleFile {
        /// Direct HTTP(S) download URL for the file or archive.
        url: &'static str,
    },
    /// Download multiple unpacked files rooted at `base_url` (e.g. unpacked ONNX ModelScope repos).
    MultiFile {
        /// Base repository `resolve/master` URL without a trailing slash.
        base_url: &'static str,
        /// Ordered manifest of files to fetch relative to `base_url`.
        files: &'static [LocalModelMirrorFile],
    },
}

/// Resolved mirror candidate ordered by [`LocalDownloadSource`] preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDownloadCandidate {
    /// Human-readable mirror label shown in UI progress and error messages.
    pub mirror_label: &'static str,
    /// Structured download strategy for this mirror.
    pub payload: LocalDownloadPayload,
}

/// Join a mirror repository base URL with a remote relative file path.
pub fn join_mirror_file_url(base_url: &str, remote_path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let rel = remote_path.trim_start_matches('/');
    format!("{base}/{rel}")
}

impl LocalModelSpec {
    /// Returns `true` when the ModelScope mirror requires downloading multiple unpacked files
    /// under [`Self::modelscope_url`] instead of a single archive or GGUF weight file.
    pub fn has_modelscope_multi_file_mirror(&self) -> bool {
        !self.modelscope_files.is_empty()
    }

    /// Join [`Self::modelscope_url`] with a remote relative path (`LocalModelMirrorFile::remote_path`).
    pub fn modelscope_file_url(&self, remote_path: &str) -> String {
        join_mirror_file_url(self.modelscope_url, remote_path)
    }

    /// Build the corresponding [`ModelConfig`] entry registered under the built-in `"local"` provider.
    pub fn to_model_config(&self) -> ModelConfig {
        ModelConfig {
            id: self.id.to_string(),
            capability: self.capability,
            model_name: self.id.to_string(),
            display_name: self.display_name.to_string(),
            protocol: self.protocol,
            endpoint_override: String::new(),
            disable_thinking: self.disable_thinking,
            description: format!("本地离线 · ~{}MB · {}", self.approx_size_mb, self.description),
            builtin: true,
        }
    }
}

/// Built-in curated catalog of lightweight local models verified for VRCMuteHelper.
pub const BUILTIN_LOCAL_MODELS: &[LocalModelSpec] = &[
    // ── Local ASR (sherpa-onnx) ─────────────────────────────────────────────
    LocalModelSpec {
        id: "sherpa-sensevoice-small-int8",
        display_name: "SenseVoice Small 极速版 (INT8)",
        capability: ModelCapability::Asr,
        protocol: ModelProtocol::OpenAiAudioHttp,
        runtime: LocalRuntimeKind::SherpaOnnxAsr,
        asr_layout: Some(SherpaAsrLayout::SenseVoice),
        filename: "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2",
        approx_size_mb: 228,
        disable_thinking: false,
        recommended_hardware: "纯 CPU 秒出",
        description: "中英日韩粤 5 语种极速识别，低配机首选",
        modelscope_url: "https://modelscope.cn/models/pengzhendong/sherpa-onnx-sense-voice-zh-en-ja-ko-yue/resolve/master",
        modelscope_files: SENSEVOICE_MODELSCOPE_FILES,
        huggingface_url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2",
    },
    LocalModelSpec {
        id: "sherpa-funasr-nano-int8",
        display_name: "Fun-ASR-Nano (INT8)",
        capability: ModelCapability::Asr,
        protocol: ModelProtocol::OpenAiAudioHttp,
        runtime: LocalRuntimeKind::SherpaOnnxAsr,
        asr_layout: Some(SherpaAsrLayout::FunAsrNano),
        filename: "sherpa-onnx-funasr-nano-int8-2025-12-30.tar.bz2",
        approx_size_mb: 820,
        disable_thinking: false,
        recommended_hardware: "纯 CPU 运行 · 中高配流畅",
        description: "次推荐 · 31 语种 + 中文方言口音，有一定抗背景噪音能力",
        modelscope_url: "https://modelscope.cn/models/csukuangfj/asr-models/resolve/master/sherpa-onnx-funasr-nano-int8-2025-12-30.tar.bz2",
        modelscope_files: &[],
        huggingface_url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-funasr-nano-int8-2025-12-30.tar.bz2",
    },
    LocalModelSpec {
        id: "sherpa-qwen3-asr-1.7b-int8",
        display_name: "Qwen3-ASR 1.7B (INT8)",
        capability: ModelCapability::Asr,
        protocol: ModelProtocol::OpenAiAudioHttp,
        runtime: LocalRuntimeKind::SherpaOnnxAsr,
        asr_layout: Some(SherpaAsrLayout::Qwen3Asr),
        filename: "sherpa-onnx-qwen3-asr-1.7B-int8.tar.bz2",
        approx_size_mb: 2293,
        disable_thinking: false,
        recommended_hardware: "纯 CPU 运行",
        description: "推荐 · 多语种旗舰高精度识别，抗背景噪音能力强，高配电脑建议尽量使用此模型",
        modelscope_url: "https://modelscope.cn/models/zengshuishui/Qwen3-ASR-onnx/resolve/master",
        modelscope_files: QWEN3_ASR_MODELSCOPE_FILES,
        huggingface_url: "",
    },
    // ── Local Translation (llama-server) ────────────────────────────────────
    LocalModelSpec {
        id: "qwen3-1.7b-q4",
        display_name: "Qwen3 1.7B (Q4)",
        capability: ModelCapability::Translate,
        protocol: ModelProtocol::OpenAiChat,
        runtime: LocalRuntimeKind::LlamaServer,
        asr_layout: None,
        filename: "Qwen3-1.7B-Q4_K_M.gguf",
        approx_size_mb: 1110,
        disable_thinking: true,
        recommended_hardware: "CPU可跑，GPU秒出，但准确率比起在线大模型有一定差距",
        description: "中英日韩通用意译，自动关闭思考模式",
        modelscope_url: "https://modelscope.cn/models/unsloth/Qwen3-1.7B-GGUF/resolve/master/Qwen3-1.7B-Q4_K_M.gguf",
        modelscope_files: &[],
        huggingface_url: "https://huggingface.co/unsloth/Qwen3-1.7B-GGUF/resolve/main/Qwen3-1.7B-Q4_K_M.gguf",
    },
];

/// Return the full curated list of built-in downloadable local models.
pub fn builtin_local_models() -> &'static [LocalModelSpec] {
    BUILTIN_LOCAL_MODELS
}

/// Look up a built-in local model specification by its stable `id`.
pub fn find_local_model_spec(id: &str) -> Option<&'static LocalModelSpec> {
    let key = id.trim();
    BUILTIN_LOCAL_MODELS.iter().find(|m| m.id == key)
}

/// Persistent settings for on-demand local model storage, mirror preference, and runtime lifecycle.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LocalModelsConfig {
    /// Internal in-memory root directory override used by unit tests.
    ///
    /// User customization of the storage directory is disabled; persisted configs never read or
    /// write this field, so runtime storage always resolves to [`default_local_models_dir`]
    /// (`<exe_dir>\local-models`).
    #[serde(skip)]
    pub storage_dir: String,
    /// Preferred mirror source for model downloads.
    pub download_source: LocalDownloadSource,
    /// Hardware offload profile for local inference runtimes.
    pub hardware_profile: LocalHardwareProfile,
    /// Enable pseudo-streaming interim previews for local offline ASR models (single-flight +
    /// duty-cycle adaptive throttling). Defaults to `true`.
    #[serde(default = "default_true")]
    pub asr_pseudo_streaming: bool,
    /// Seconds of inactivity before automatically stopping the managed local server to free RAM/VRAM.
    pub idle_unload_secs: u64,
}

fn default_true() -> bool {
    true
}

impl Default for LocalModelsConfig {
    fn default() -> Self {
        Self {
            storage_dir: String::new(),
            download_source: LocalDownloadSource::Auto,
            hardware_profile: LocalHardwareProfile::CpuSafe,
            asr_pseudo_streaming: true,
            idle_unload_secs: DEFAULT_IDLE_UNLOAD_SECS,
        }
    }
}

impl LocalModelsConfig {
    /// Clamp `idle_unload_secs` into `[MIN_IDLE_UNLOAD_SECS, MAX_IDLE_UNLOAD_SECS]`.
    pub fn effective_idle_unload_secs(&self) -> u64 {
        self.idle_unload_secs
            .clamp(MIN_IDLE_UNLOAD_SECS, MAX_IDLE_UNLOAD_SECS)
    }

    /// Resolve the active root directory for local runtimes and models.
    pub fn resolve_storage_dir(&self) -> PathBuf {
        let trimmed = self.storage_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
        default_local_models_dir()
    }

    /// Directory containing downloaded inference runtimes (`<root>/runtimes`).
    pub fn runtimes_dir(&self) -> PathBuf {
        self.resolve_storage_dir().join("runtimes")
    }

    /// Directory containing the managed `llama-server.exe` binary and its companion DLLs.
    pub fn llama_runtime_dir(&self) -> PathBuf {
        self.runtimes_dir().join("llama-server")
    }

    /// Expected path to the managed `llama-server` executable.
    pub fn llama_server_exe_path(&self) -> PathBuf {
        let exe = if cfg!(windows) {
            "llama-server.exe"
        } else {
            "llama-server"
        };
        self.llama_runtime_dir().join(exe)
    }

    /// Directory containing the managed `sherpa-onnx` ASR server binary and its companion DLLs.
    pub fn sherpa_runtime_dir(&self) -> PathBuf {
        self.runtimes_dir().join("sherpa-onnx")
    }

    /// Expected path to the managed `sherpa-onnx-offline-websocket-server` executable.
    pub fn sherpa_server_exe_path(&self) -> PathBuf {
        let exe = if cfg!(windows) {
            "sherpa-onnx-offline-websocket-server.exe"
        } else {
            "sherpa-onnx-offline-websocket-server"
        };
        self.sherpa_runtime_dir().join(exe)
    }

    /// Directory containing downloaded model weights (`<root>/models`).
    pub fn models_dir(&self) -> PathBuf {
        self.resolve_storage_dir().join("models")
    }

    /// Directory containing in-progress `.part` downloads (`<root>/downloads`).
    pub fn downloads_dir(&self) -> PathBuf {
        self.resolve_storage_dir().join("downloads")
    }

    /// Directory dedicated to a specific local model ID (`<root>/models/<model_id>`).
    pub fn model_dir(&self, model_id: &str) -> PathBuf {
        self.models_dir().join(model_id.trim())
    }

    /// Expected weight file path for `spec`.
    pub fn model_file_path(&self, spec: &LocalModelSpec) -> PathBuf {
        self.model_dir(spec.id).join(spec.filename)
    }

    /// Inspect `<storage_dir>/runtimes/llama-server/llama-server.exe` for existence and valid
    /// executable header (`MZ` PE signature on Windows).
    pub fn inspect_llama_runtime(&self) -> LocalRuntimeCheck {
        inspect_pe_executable(&self.llama_server_exe_path(), "llama-server.exe")
    }

    /// Returns `true` when the managed `llama-server` executable exists and passes validation.
    pub fn is_llama_runtime_installed(&self) -> bool {
        self.inspect_llama_runtime() == LocalRuntimeCheck::Ready
    }

    /// Inspect `<storage_dir>/runtimes/sherpa-onnx/sherpa-onnx-offline-websocket-server.exe` for
    /// existence and valid executable header (`MZ` PE signature on Windows).
    pub fn inspect_sherpa_runtime(&self) -> LocalRuntimeCheck {
        inspect_pe_executable(
            &self.sherpa_server_exe_path(),
            "sherpa-onnx-offline-websocket-server.exe",
        )
    }

    /// Returns `true` when the managed `sherpa-onnx` server executable exists and passes validation.
    pub fn is_sherpa_runtime_installed(&self) -> bool {
        self.inspect_sherpa_runtime() == LocalRuntimeCheck::Ready
    }

    /// Returns `true` when the weight file (GGUF) or all required extracted files (ONNX ASR)
    /// for `spec` exist on disk and pass basic non-empty verification.
    pub fn is_model_installed(&self, spec: &LocalModelSpec) -> bool {
        match spec.asr_layout {
            Some(layout) => {
                let dir = self.model_dir(spec.id);
                layout
                    .required_files()
                    .iter()
                    .all(|rel| is_non_empty_file(&dir.join(rel)))
            }
            None => is_non_empty_file(&self.model_file_path(spec)),
        }
    }

    /// Resolve ordered download candidates for `spec` according to [`Self::download_source`].
    ///
    /// Each candidate pairs its display label with a structured [`LocalDownloadPayload`] so
    /// downloaders never dispatch on human-readable mirror names. When `spec.huggingface_url` is
    /// empty (ModelScope-only mirror), all download source modes fall back cleanly to ModelScope.
    pub fn resolve_download_candidates(
        &self,
        spec: &LocalModelSpec,
    ) -> Vec<LocalDownloadCandidate> {
        let modelscope_candidate = LocalDownloadCandidate {
            mirror_label: "魔搭社区",
            payload: if spec.has_modelscope_multi_file_mirror() {
                LocalDownloadPayload::MultiFile {
                    base_url: spec.modelscope_url,
                    files: spec.modelscope_files,
                }
            } else {
                LocalDownloadPayload::SingleFile {
                    url: spec.modelscope_url,
                }
            },
        };
        let global_candidate = (!spec.huggingface_url.is_empty()).then(|| {
            let mirror_label = if spec.huggingface_url.contains("github.com") {
                "GitHub"
            } else {
                "Hugging Face"
            };
            LocalDownloadCandidate {
                mirror_label,
                payload: LocalDownloadPayload::SingleFile {
                    url: spec.huggingface_url,
                },
            }
        });

        match self.download_source {
            LocalDownloadSource::Auto => {
                let mut candidates = vec![modelscope_candidate];
                if let Some(global) = global_candidate {
                    candidates.push(global);
                }
                candidates
            }
            LocalDownloadSource::ModelScope => vec![modelscope_candidate],
            LocalDownloadSource::HuggingFace => {
                if let Some(global) = global_candidate {
                    vec![global]
                } else {
                    vec![modelscope_candidate]
                }
            }
        }
    }
}

fn inspect_pe_executable(path: &Path, display_name: &str) -> LocalRuntimeCheck {
    let Ok(meta) = std::fs::metadata(path) else {
        return LocalRuntimeCheck::Missing;
    };
    if !meta.is_file() {
        return LocalRuntimeCheck::Invalid("目标路径不是有效文件".to_string());
    }
    if meta.len() < 64 {
        return LocalRuntimeCheck::Invalid("文件过小或为空（非合法可执行文件）".to_string());
    }
    #[cfg(windows)]
    {
        use std::io::Read;
        let Ok(mut f) = std::fs::File::open(path) else {
            return LocalRuntimeCheck::Invalid(format!("无法读取 {display_name}"));
        };
        let mut magic = [0u8; 2];
        if f.read_exact(&mut magic).is_err() || &magic != b"MZ" {
            return LocalRuntimeCheck::Invalid(
                "文件头校验失败（不是合法的 Windows PE 可执行文件）".to_string(),
            );
        }
    }
    #[cfg(not(windows))]
    let _ = display_name;
    LocalRuntimeCheck::Ready
}

/// Default root directory for local models (`<exe_dir>\local-models`, avoiding the system C: drive
/// when installed on another volume).
pub fn default_local_models_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("local-models");
        }
    }
    PathBuf::from("local-models")
}

fn is_non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_contains_unique_ids_and_valid_urls() {
        let mut ids = std::collections::HashSet::new();
        for spec in builtin_local_models() {
            assert!(ids.insert(spec.id), "duplicate local model id: {}", spec.id);
            assert!(spec.modelscope_url.starts_with("https://modelscope.cn/"));
            assert!(
                spec.huggingface_url.is_empty()
                    || spec.huggingface_url.starts_with("https://huggingface.co/")
                    || spec.huggingface_url.starts_with("https://github.com/")
            );
            if spec.huggingface_url.is_empty() {
                assert!(spec.has_modelscope_multi_file_mirror());
            }
            match spec.runtime {
                LocalRuntimeKind::LlamaServer => {
                    assert!(spec.filename.ends_with(".gguf"));
                    assert!(spec.asr_layout.is_none());
                }
                LocalRuntimeKind::SherpaOnnxAsr => {
                    assert!(spec.filename.ends_with(".tar.bz2"));
                    assert!(spec.asr_layout.is_some());
                }
            }
            assert!(spec.approx_size_mb > 0);
        }
        assert!(find_local_model_spec("hy-mt1.5-1.8b-q4").is_none());
        assert!(find_local_model_spec("qwen3-0.6b-q4").is_none());
        assert!(find_local_model_spec("sherpa-qwen3-asr-0.6b-int8").is_none());
        assert!(find_local_model_spec("qwen3-1.7b-q4").is_some());
        assert!(find_local_model_spec("sherpa-sensevoice-small-int8").is_some());
        assert!(find_local_model_spec("sherpa-funasr-nano-int8").is_some());
        assert!(find_local_model_spec("sherpa-qwen3-asr-1.7b-int8").is_some());
        assert!(find_local_model_spec("nonexistent").is_none());
    }

    #[test]
    fn modelscope_multi_file_mirrors_cover_required_files() {
        for id in ["sherpa-sensevoice-small-int8", "sherpa-qwen3-asr-1.7b-int8"] {
            let spec = find_local_model_spec(id).unwrap();
            assert!(spec.has_modelscope_multi_file_mirror(), "{id} should use multi-file mirror");
            assert!(!spec.modelscope_url.ends_with('/'));

            let mirror_paths: std::collections::HashSet<&str> = spec
                .modelscope_files
                .iter()
                .map(|f| {
                    assert!(!f.rel_path.is_empty());
                    assert!(!f.rel_path.starts_with('/'));
                    assert!(!f.rel_path.contains(".."));
                    assert!(!f.remote_path.is_empty());
                    assert!(!f.remote_path.starts_with('/'));
                    assert!(!f.remote_path.contains(".."));
                    assert!(f.approx_bytes > 0);
                    f.rel_path
                })
                .collect();
            for required in spec.asr_layout.unwrap().required_files() {
                assert!(
                    mirror_paths.contains(required),
                    "missing required file {required} from ModelScope mirror list for {id}"
                );
            }
        }
        let qwen = find_local_model_spec("sherpa-qwen3-asr-1.7b-int8").unwrap();
        assert_eq!(
            qwen.modelscope_file_url("model_1.7B/conv_frontend.onnx"),
            "https://modelscope.cn/models/zengshuishui/Qwen3-ASR-onnx/resolve/master/model_1.7B/conv_frontend.onnx"
        );
        assert_eq!(
            qwen.modelscope_file_url("tokenizer/vocab.json"),
            "https://modelscope.cn/models/zengshuishui/Qwen3-ASR-onnx/resolve/master/tokenizer/vocab.json"
        );
        let sv = find_local_model_spec("sherpa-sensevoice-small-int8").unwrap();
        assert_eq!(
            sv.modelscope_file_url("model.int8.onnx"),
            "https://modelscope.cn/models/pengzhendong/sherpa-onnx-sense-voice-zh-en-ja-ko-yue/resolve/master/model.int8.onnx"
        );
    }

    #[test]
    fn is_model_installed_requires_all_qwen3_asr_files() {
        let root = std::env::temp_dir().join(format!(
            "vrc-qwen3-asr-check-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let cfg = LocalModelsConfig {
            storage_dir: root.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let spec = find_local_model_spec("sherpa-qwen3-asr-1.7b-int8").unwrap();
        let dir = cfg.model_dir(spec.id);

        assert!(!cfg.is_model_installed(spec));

        // Only creating the marker file is not enough when other files are missing.
        std::fs::create_dir_all(dir.join("tokenizer")).unwrap();
        std::fs::write(dir.join("conv_frontend.onnx"), b"stub").unwrap();
        assert!(!cfg.is_model_installed(spec));

        for rel in spec.asr_layout.unwrap().required_files() {
            std::fs::write(dir.join(rel), b"stub").unwrap();
        }
        assert!(cfg.is_model_installed(spec));

        // Empty required file must fail installation check.
        std::fs::write(dir.join("decoder.int8.onnx"), b"").unwrap();
        assert!(!cfg.is_model_installed(spec));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn is_model_installed_requires_all_funasr_nano_files() {
        let root = std::env::temp_dir().join(format!(
            "vrc-funasr-nano-check-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let cfg = LocalModelsConfig {
            storage_dir: root.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let spec = find_local_model_spec("sherpa-funasr-nano-int8").unwrap();
        let dir = cfg.model_dir(spec.id);

        assert!(!cfg.is_model_installed(spec));

        // Only having encoder_adaptor and embedding must fail installation check.
        std::fs::create_dir_all(dir.join("Qwen3-0.6B")).unwrap();
        std::fs::write(dir.join("encoder_adaptor.int8.onnx"), b"stub").unwrap();
        std::fs::write(dir.join("embedding.int8.onnx"), b"stub").unwrap();
        assert!(!cfg.is_model_installed(spec));

        // Adding tokenizer files without llm.int8.onnx must still fail.
        std::fs::write(dir.join("Qwen3-0.6B/vocab.json"), b"stub").unwrap();
        std::fs::write(dir.join("Qwen3-0.6B/merges.txt"), b"stub").unwrap();
        std::fs::write(dir.join("Qwen3-0.6B/tokenizer.json"), b"stub").unwrap();
        assert!(!cfg.is_model_installed(spec));

        // Adding llm.int8.onnx completes all 6 required files.
        std::fs::write(dir.join("llm.int8.onnx"), b"stub").unwrap();
        assert!(cfg.is_model_installed(spec));

        // Removing tokenizer.json must fail.
        std::fs::remove_file(dir.join("Qwen3-0.6B/tokenizer.json")).unwrap();
        assert!(!cfg.is_model_installed(spec));

        // Restoring tokenizer.json but leaving llm.int8.onnx empty must fail.
        std::fs::write(dir.join("Qwen3-0.6B/tokenizer.json"), b"stub").unwrap();
        std::fs::write(dir.join("llm.int8.onnx"), b"").unwrap();
        assert!(!cfg.is_model_installed(spec));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn download_source_orders_candidates_properly() {
        // Single-file model (qwen3-1.7b-q4) yields SingleFile candidates across all modes.
        let spec = find_local_model_spec("qwen3-1.7b-q4").unwrap();
        let mut cfg = LocalModelsConfig::default();

        assert_eq!(
            cfg.resolve_download_candidates(spec),
            vec![
                LocalDownloadCandidate {
                    mirror_label: "魔搭社区",
                    payload: LocalDownloadPayload::SingleFile {
                        url: spec.modelscope_url,
                    },
                },
                LocalDownloadCandidate {
                    mirror_label: "Hugging Face",
                    payload: LocalDownloadPayload::SingleFile {
                        url: spec.huggingface_url,
                    },
                },
            ]
        );

        cfg.download_source = LocalDownloadSource::ModelScope;
        assert_eq!(
            cfg.resolve_download_candidates(spec),
            vec![LocalDownloadCandidate {
                mirror_label: "魔搭社区",
                payload: LocalDownloadPayload::SingleFile {
                    url: spec.modelscope_url,
                },
            }]
        );

        cfg.download_source = LocalDownloadSource::HuggingFace;
        assert_eq!(
            cfg.resolve_download_candidates(spec),
            vec![LocalDownloadCandidate {
                mirror_label: "Hugging Face",
                payload: LocalDownloadPayload::SingleFile {
                    url: spec.huggingface_url,
                },
            }]
        );

        // Hybrid model (SenseVoice) uses MultiFile for ModelScope and SingleFile for GitHub.
        let sv = find_local_model_spec("sherpa-sensevoice-small-int8").unwrap();
        let sv_ms = LocalDownloadCandidate {
            mirror_label: "魔搭社区",
            payload: LocalDownloadPayload::MultiFile {
                base_url: sv.modelscope_url,
                files: sv.modelscope_files,
            },
        };
        let sv_gh = LocalDownloadCandidate {
            mirror_label: "GitHub",
            payload: LocalDownloadPayload::SingleFile {
                url: sv.huggingface_url,
            },
        };
        cfg.download_source = LocalDownloadSource::Auto;
        assert_eq!(cfg.resolve_download_candidates(sv), vec![sv_ms, sv_gh]);
        cfg.download_source = LocalDownloadSource::ModelScope;
        assert_eq!(cfg.resolve_download_candidates(sv), vec![sv_ms]);
        cfg.download_source = LocalDownloadSource::HuggingFace;
        assert_eq!(cfg.resolve_download_candidates(sv), vec![sv_gh]);

        // ModelScope-only multi-file mirror falls back to MultiFile ModelScope in every mode.
        let ms_only = find_local_model_spec("sherpa-qwen3-asr-1.7b-int8").unwrap();
        let ms_only_candidate = LocalDownloadCandidate {
            mirror_label: "魔搭社区",
            payload: LocalDownloadPayload::MultiFile {
                base_url: ms_only.modelscope_url,
                files: ms_only.modelscope_files,
            },
        };
        cfg.download_source = LocalDownloadSource::Auto;
        assert_eq!(
            cfg.resolve_download_candidates(ms_only),
            vec![ms_only_candidate]
        );
        cfg.download_source = LocalDownloadSource::HuggingFace;
        assert_eq!(
            cfg.resolve_download_candidates(ms_only),
            vec![ms_only_candidate]
        );
    }

    #[test]
    fn hardware_profile_clamps_threads_and_layers() {
        assert_eq!(LocalHardwareProfile::CpuSafe.gpu_layers(), 0);
        assert_eq!(LocalHardwareProfile::Balanced.gpu_layers(), 16);
        assert_eq!(LocalHardwareProfile::GpuVulkan.gpu_layers(), 99);

        assert_eq!(LocalHardwareProfile::CpuSafe.recommended_threads(1), 2);
        assert_eq!(LocalHardwareProfile::CpuSafe.recommended_threads(8), 4);
        assert_eq!(LocalHardwareProfile::CpuSafe.recommended_threads(32), 8);
        assert_eq!(LocalHardwareProfile::GpuVulkan.recommended_threads(16), 2);

        // Pure-CPU sherpa-onnx ASR must keep full CPU budget even when Vulkan is selected for LLM.
        for profile in [
            LocalHardwareProfile::CpuSafe,
            LocalHardwareProfile::Balanced,
            LocalHardwareProfile::GpuVulkan,
        ] {
            assert_eq!(profile.recommended_asr_threads(1), 2);
            assert_eq!(profile.recommended_asr_threads(8), 4);
            assert_eq!(profile.recommended_asr_threads(16), 8);
            assert_eq!(profile.recommended_asr_threads(32), 8);
        }
    }

    #[test]
    fn idle_unload_clamps_and_storage_dir_resolves() {
        let mut cfg = LocalModelsConfig {
            storage_dir: "D:\\AI\\Models".into(),
            idle_unload_secs: 5,
            ..Default::default()
        };
        assert_eq!(cfg.effective_idle_unload_secs(), MIN_IDLE_UNLOAD_SECS);
        assert_eq!(cfg.resolve_storage_dir(), PathBuf::from("D:\\AI\\Models"));

        cfg.idle_unload_secs = 9999;
        assert_eq!(cfg.effective_idle_unload_secs(), MAX_IDLE_UNLOAD_SECS);

        // Blank storage_dir defaults to `local-models` beside the executable.
        let default_cfg = LocalModelsConfig::default();
        let default_dir = default_cfg.resolve_storage_dir();
        assert_eq!(
            default_dir.file_name().and_then(|n| n.to_str()),
            Some("local-models")
        );
        if let Ok(exe) = std::env::current_exe() {
            if let Some(exe_dir) = exe.parent() {
                assert_eq!(default_dir, exe_dir.join("local-models"));
            }
        }
    }

    #[test]
    fn inspect_llama_runtime_distinguishes_missing_invalid_and_valid_pe() {
        let root = std::env::temp_dir().join(format!(
            "vrc-llama-check-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let cfg = LocalModelsConfig {
            storage_dir: root.to_string_lossy().into_owned(),
            ..Default::default()
        };

        assert_eq!(cfg.inspect_llama_runtime(), LocalRuntimeCheck::Missing);
        assert!(!cfg.is_llama_runtime_installed());

        std::fs::create_dir_all(cfg.llama_runtime_dir()).unwrap();
        let exe = cfg.llama_server_exe_path();
        std::fs::write(&exe, b"not-an-exe-at-all-just-html-or-text-padding-12345678901234567890").unwrap();
        #[cfg(windows)]
        assert!(matches!(
            cfg.inspect_llama_runtime(),
            LocalRuntimeCheck::Invalid(_)
        ));

        let mut pe = vec![0u8; 128];
        pe[0] = b'M';
        pe[1] = b'Z';
        std::fs::write(&exe, &pe).unwrap();
        assert_eq!(cfg.inspect_llama_runtime(), LocalRuntimeCheck::Ready);
        assert!(cfg.is_llama_runtime_installed());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn storage_dir_is_not_configurable_via_serde() {
        let parsed: LocalModelsConfig =
            serde_json::from_str(r#"{"storage_dir":"D:\\Custom\\Models"}"#).unwrap();
        assert!(parsed.storage_dir.is_empty());
        assert_eq!(parsed.resolve_storage_dir(), default_local_models_dir());

        let cfg = LocalModelsConfig {
            storage_dir: "D:\\Custom\\Models".into(),
            ..Default::default()
        };
        let serialized = serde_json::to_string(&cfg).unwrap();
        assert!(!serialized.contains("storage_dir"));
    }

    #[test]
    fn asr_pseudo_streaming_defaults_true_and_round_trips_false() {
        assert!(LocalModelsConfig::default().asr_pseudo_streaming);

        let legacy: LocalModelsConfig = serde_json::from_str("{}").unwrap();
        assert!(legacy.asr_pseudo_streaming);

        let disabled = LocalModelsConfig {
            asr_pseudo_streaming: false,
            ..Default::default()
        };
        let json = serde_json::to_string(&disabled).unwrap();
        let decoded: LocalModelsConfig = serde_json::from_str(&json).unwrap();
        assert!(!decoded.asr_pseudo_streaming);
    }
}
