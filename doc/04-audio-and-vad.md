# 04. 音频捕获与前置 VAD 管线设计

## 1. 双音频通道职责隔离

| 通道 | 对应窗口 | 音频源 | 生命周期 | 输出格式 |
| :--- | :--- | :--- | :--- | :--- |
| 通道 A（麦克风，已落地） | `Speak` | 默认通信麦克风或配置指定设备（`cpal` WASAPI） | 仅在 `Speak` 窗口打开时采集（关闭即释放流、熄灭系统麦克风指示灯） | 16kHz / 16-bit / Mono PCM（16ms / 256 采样帧） |
| 通道 B（游戏环回，已落地） | `Translate` | `VRChat.exe` 进程级 WASAPI 环回（支持切换播放设备环回或失败回退） | 仅在 `Translate` 窗口打开时采集 | 16kHz / 16-bit / Mono PCM（16ms / 256 采样帧） |

通道 A（`MicCaptureHandle`）与通道 B（`LoopbackCaptureHandle`）均将 `!Send` 的 WASAPI / `cpal` 流隔离到独立 OS 线程，内部经重采样与 VAD 后通过有界 `tokio::sync::mpsc::channel` 向下游推送 `AudioEvent`（`InputLevel` ~20Hz 波形电平、`SpeechStart`、`PcmFrame(256 samples / 16ms)`、`SpeechEnd`、`SourceStatus`、`DeviceError`）；网络层按 4×16ms（64ms / 2048 bytes）聚合发送 WebSocket 二进制帧。

## 2. `VRChat.exe` 进程级 WASAPI 环回（`vrc-audio/src/loopback.rs`）

为避免浏览器音乐、Discord 语音混入翻译流造成串台和多余计费：

1. **主方案：Windows 10 (Build 20348+) / Windows 11 进程环回**
   - 在 `vrc-audio` 中通过 `windows 0.62.2` 调用 `ActivateAudioInterfaceAsync`（实现 `IAgileObject` + `IActivateAudioInterfaceCompletionHandler`），传入 `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` 与 `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`，以 `48kHz 2ch Float32`（回退 `PCM16`）仅捕获目标进程树音频。
   - 内置进程监视循环：若打开 Translate 窗口时 `VRChat.exe` 尚未启动或中途重启，每 2 秒自动探测新 PID 并无缝重建捕获流。
   - **50ms 静音泵**：由于 WASAPI 环回在目标进程完全无声时会停止触发包事件，捕获循环采用 `50ms` 事件等待超时并注入零帧推进本地 `VadGate` Hangover，确保发言停顿后稳定触发 `SpeechEnd`。
2. **兜底与可选方案：播放设备环回**
   - 当系统不支持进程环回或用户在「音频与 VAD」页切换为「播放设备环回」时，自动使用 `cpal` 捕获指定播放设备的 WASAPI 环回流，并在 HUD 顶栏状态显示当前捕获源。

## 3. 重采样与本地前置 VAD（省流核心）

- **统一重采样（`vrc-audio/src/resampler.rs`）**：使用 `rubato`（`FftFixedIn`）将设备原始采样率（常见 48kHz 多声道 float32）下混为单声道并高质量重采样至 `16kHz i16 PCM`（256 采样 / 16ms 帧），同步计算归一化 dB 电平（~20Hz `InputLevel`）驱动 Speak HUD 14 柱波形条。
- **本地纯 CPU 神经网络 VAD（`vrc-audio/src/vad.rs`）**：采用纯 Rust 轻量神经网络 VAD **`earshot`**（模型仅 ~40 KiB，零 ONNX Runtime DLL、零 GPU 占用），由 `VadGate` 封装三态门控（`Silence` / `Speech` / `Hangover`）：
  - **底噪门限与起音防抖**：`DEFAULT_NOISE_FLOOR_RMS = 0.002`（约 -54 dBFS）过滤纯数字静音/微弱底噪，并要求连续 **2 帧（32ms）** 超过人声概率阈值（`1.0 - vad_sensitivity`，钳制于 `[0.15, 0.85]`）才开闸，过滤键盘敲击与短暂爆音。
  - **预缓冲（Pre-roll，默认 300ms）**：静音期间在本地环形缓冲保留最近 300ms 音频帧；检测到起音时触发 `SpeechStart` 并按序冲刷预缓冲，防止吃掉句首字。
  - **尾音挂起（Hangover，默认 800ms）**：人声结束后继续发送 `vad_silence_threshold_ms`（默认 `800ms`）尾音，随后触发 `SpeechEnd` 停止推流并由上游立即发送 `finish-task` 结句，既保证标点与尾字完整，又零静音 token 浪费。
  - **直通开关与即时重置**：桌面设置页支持切换 `local_vad_enabled`（关闭时直通推流给云端 VAD）、调节灵敏度与 Hangover 时长并热重载重建采集流；清空/发送/关闭窗口时通过 `request_vad_reset()` 立即清空内部神经网络状态与 Pre-roll 缓冲。
