# 04. 音频捕获与前置 VAD 管线设计

## 1. 双音频通道职责隔离

| 通道 | 对应窗口 | 音频源 | 生命周期 | 输出格式 |
| :--- | :--- | :--- | :--- | :--- |
| 通道 A（麦克风，已落地） | `Speak` | 默认通信麦克风或配置指定设备（`cpal` WASAPI） | 仅在 `Speak` 窗口打开时采集（关闭即释放流、熄灭系统麦克风指示灯） | 16kHz / 16-bit / Mono PCM（16ms / 256 采样帧） |
| 通道 B（游戏环回，Phase 4） | `Translate` | `VRChat.exe` 进程级 WASAPI 环回（失败时回退指定播放设备） | 仅在 `Translate` 窗口打开时采集 | 16kHz / 16-bit / Mono PCM |

通道 A 通过 `MicCaptureHandle`（`Send + Sync`）将 `!Send` 的 `cpal::Stream` 隔离到独立 OS 线程，内部经重采样与 VAD 后通过有界 `tokio::sync::mpsc::channel` 向下游推送 `AudioEvent`（`InputLevel` ~20Hz 波形电平、`SpeechStart`、`PcmFrame(256 samples / 16ms)`、`SpeechEnd`、`DeviceError`）；网络层按 4×16ms（64ms / 2048 bytes）聚合发送 WebSocket 二进制帧。通道 B 将沿用同样的线程隔离与固定帧长通道规范。

## 2. `VRChat.exe` 进程级 WASAPI 环回（`windows-rs`）

为避免浏览器音乐、Discord 语音混入翻译流造成串台和多余计费：

1. **主方案：Windows 10 (Build 20348+) / Windows 11 进程环回**
   - 在 `vrc-audio` 中通过 `windows-rs` 调用 `ActivateAudioInterfaceAsync`，传入 `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` 与 `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`，仅捕获 `VRChat.exe` 进程树音频。
   - 内置进程监视任务：若打开 Translate 窗口时 `VRChat.exe` 尚未启动或中途重启，自动轮询新 PID 并无缝重建捕获流。
2. **兜底方案：指定播放设备环回**
   - 当系统版本不支持进程环回或权限受限时，自动降级为捕获用户在设置中指定的播放设备（如头显音频输出或虚拟声卡），并在 HUD 状态栏提示当前处于设备环回模式。

## 3. 重采样与本地前置 VAD（省流核心）

- **统一重采样（`vrc-audio/src/resampler.rs`）**：使用 `rubato`（`FftFixedIn`）将设备原始采样率（常见 48kHz 多声道 float32）下混为单声道并高质量重采样至 `16kHz i16 PCM`（256 采样 / 16ms 帧），同步计算归一化 dB 电平（~20Hz `InputLevel`）驱动 Speak HUD 14 柱波形条。
- **本地纯 CPU 神经网络 VAD（`vrc-audio/src/vad.rs`）**：采用纯 Rust 轻量神经网络 VAD **`earshot`**（模型仅 ~40 KiB，零 ONNX Runtime DLL、零 GPU 占用），由 `VadGate` 封装三态门控（`Silence` / `Speech` / `Hangover`）：
  - **底噪门限与起音防抖**：`DEFAULT_NOISE_FLOOR_RMS = 0.002`（约 -54 dBFS）过滤纯数字静音/微弱底噪，并要求连续 **2 帧（32ms）** 超过人声概率阈值（`1.0 - vad_sensitivity`，钳制于 `[0.15, 0.85]`）才开闸，过滤键盘敲击与短暂爆音。
  - **预缓冲（Pre-roll，默认 300ms）**：静音期间在本地环形缓冲保留最近 300ms 音频帧；检测到起音时触发 `SpeechStart` 并按序冲刷预缓冲，防止吃掉句首字。
  - **尾音挂起（Hangover，默认 800ms）**：人声结束后继续发送 `vad_silence_threshold_ms`（默认 `800ms`）尾音，随后触发 `SpeechEnd` 停止推流并由上游立即发送 `finish-task` 结句，既保证标点与尾字完整，又零静音 token 浪费。
  - **直通开关与即时重置**：桌面设置页支持切换 `local_vad_enabled`（关闭时直通推流给云端 VAD）、调节灵敏度与 Hangover 时长并热重载重建采集流；清空/发送/关闭窗口时通过 `request_vad_reset()` 立即清空内部神经网络状态与 Pre-roll 缓冲。
