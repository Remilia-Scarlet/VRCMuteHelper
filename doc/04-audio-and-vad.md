# 04. 音频捕获与前置 VAD 管线设计

## 1. 双音频通道职责隔离

| 通道 | 对应窗口 | 音频源 | 生命周期 | 输出格式 |
| :--- | :--- | :--- | :--- | :--- |
| 通道 A（麦克风，已落地） | `Speak` | 默认通信麦克风或配置指定设备（`cpal` WASAPI） | 仅在 `Speak` 窗口打开时采集（关闭即释放流、熄灭系统麦克风指示灯） | 16kHz / 16-bit / Mono PCM（16ms / 256 采样帧） |
| 通道 B（游戏环回，已落地） | `Translate` | 默认仅捕获 `VRChat.exe` 进程树；仅用户显式选择播放设备环回时采集该设备的系统混音 | 仅在 `Translate` 窗口打开时采集 | 16kHz / 16-bit / Mono PCM（16ms / 256 采样帧） |

通道 A（`MicCaptureHandle`）与通道 B（`LoopbackCaptureHandle`）均将 `!Send` 的 WASAPI / `cpal` 流隔离到独立 OS 线程，内部经重采样与 VAD 后通过有界 `tokio::sync::mpsc::channel` 向下游推送 `AudioEvent`（`InputLevel` ~20Hz 波形电平、`SpeechStart`、`PcmFrame(256 samples / 16ms)`、`SpeechEnd`、`SourceStatus`、`DeviceError`）；网络层按 4×16ms（64ms / 2048 bytes）聚合发送 WebSocket 二进制帧。

设置页与采集端使用相同的设备匹配规则：优先完整名称，再尝试忽略大小写的完整匹配，最后按枚举顺序进行忽略大小写的子串匹配。指定设备不可用时保留配置，采集端临时使用系统默认设备。

## 2. 环回捕获范围与重试（`vrc-audio/src/loopback/`）

`loopback.rs` 保留原有公开入口、句柄与 HUD 状态。`supervisor.rs` 根据 `translate_capture_mode` 选择后端。**进程环回失败不会扩大捕获范围**，不论失败多少次都不会自动切换到整机混音。

1. **默认 `ProcessLoopback`：Windows Build 20348+ 进程环回（`process_wasapi.rs`）**
   - 在 `vrc-audio` 中通过 `windows 0.62.2` 调用 `ActivateAudioInterfaceAsync`（实现 `IAgileObject` + `IActivateAudioInterfaceCompletionHandler`），传入 `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` 与 `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`，以 `48kHz 2ch Float32`（回退 `PCM16`）仅捕获目标进程树音频。
   - 目标进程名为空时使用 `VRChat.exe`。找不到目标时发送 `WaitingForProcess`，每 2 秒重新查找；已附加时每秒检查进程是否存活，退出后结束旧语段并重新查找 PID。
   - 激活、初始化或运行中出错时记录日志并发送 `DeviceError`，等待 2 秒后重新查找同名进程。切换音源或捕获异常时，HUD 清除旧音源标签，收到新状态后再更新。等待期间可停止采集。非 Windows 平台报告不支持进程环回，不启动设备环回。
   - **50ms 静音泵**：由于 WASAPI 环回在目标进程完全无声时会停止触发包事件，捕获循环采用 `50ms` 事件等待超时并注入零帧推进本地 `VadGate` Hangover，确保发言停顿后稳定触发 `SpeechEnd`。
2. **显式 `PlaybackDevice`：播放设备环回（`playback.rs`）**
   - 在「音频与 VAD」页选择「播放设备环回」后，`cpal` 才会捕获播放设备的系统混音，可能包含浏览器、Discord 等其他应用的声音。沿用配置字段 `fallback_playback_device`；留空、`default` 或匹配不到时使用默认播放设备。`PlaybackAttached` 保留兼容字段 `fallback`，新发出的值为 `false`。
   - 每 50ms 检查一次，活跃语段超过 80ms 没有收到播放包时补入 50ms 静音。麦克风不注入合成静音。

## 3. 重采样与本地前置 VAD（省流核心）

- **统一帧处理（`pipeline.rs`）**：麦克风、设备环回和进程环回复用同一实现。每条流独立持有重采样器、VAD、预缓冲、帧事件暂存区与电平峰值，每 3 帧（48ms）上报一次峰值。重置只影响对应流。
- **统一重采样（`vrc-audio/src/resampler.rs`）**：使用 `rubato`（`FftFixedIn`）将设备原始采样率（常见 48kHz 多声道 float32）下混为单声道并高质量重采样至 `16kHz i16 PCM`（256 采样 / 16ms 帧），同步计算归一化 dB 电平（~20Hz `InputLevel`）驱动 Speak HUD 14 柱波形条。
- **本地纯 CPU 神经网络 VAD（`vrc-audio/src/vad.rs`）**：采用纯 Rust 轻量神经网络 VAD **`earshot`**（模型仅 ~40 KiB，零 ONNX Runtime DLL、零 GPU 占用），由 `VadGate` 封装三态门控（`Silence` / `Speech` / `Hangover`）：
  - **底噪门限与起音防抖**：`DEFAULT_NOISE_FLOOR_RMS = 0.002`（约 -54 dBFS）过滤纯数字静音/微弱底噪，并要求连续 **2 帧（32ms）** 超过人声概率阈值（`1.0 - vad_sensitivity`，钳制于 `[0.15, 0.85]`）才开闸，过滤键盘敲击与短暂爆音。
  - **预缓冲（Pre-roll，默认 300ms）**：静音期间在本地环形缓冲保留最近 300ms 音频帧；检测到起音时触发 `SpeechStart` 并按序冲刷预缓冲，防止吃掉句首字。
  - **尾音挂起（Hangover，默认 800ms）**：人声结束后继续发送 `vad_silence_threshold_ms`（默认 `800ms`）尾音，随后触发 `SpeechEnd` 停止推流并由上游立即发送 `finish-task` 结句，既保证标点与尾字完整，又零静音 token 浪费。
  - **直通开关与重置**：桌面设置页支持切换 `local_vad_enabled`（关闭时直通推流给云端 VAD）、调节灵敏度与 Hangover 时长并热重载重建采集流。采集线程处理 `request_vad_reset()` 时关闭已发出的语段，清除重采样残帧、神经网络状态、Pre-roll 与电平峰值。

## 4. 有界队列与语段重同步

- `cpal_input.rs`：麦克风和播放设备回调在转换采样前记录当前代次，使用非阻塞 `try_send` 写入容量为 8 包的队列。请求重置或队列溢出时递增代次。采集线程重置管线并跳过旧代次的包，包括已出队但还未处理的包，保留新代次的首包。
- Speak 和 Translate 均使用携带采集代次的事件流。用户清空时，`reset_generation()` 返回允许接收的最低代次；即使旧语段的起点或 PCM 在清空后才到达，也不能重新触发推流。设备错误和音源状态独立处理。
- `output.rs`：每路独立跟踪本地 VAD 意图和下游已收到的语段边界。队列紧张时先放弃 `InputLevel`；语音事件遇满记录告警，不无限积压 PCM。`SpeechStart` 未入队前不发 PCM；如果整段都来不及开始，结束时取消该起点，不补发空语段。
- 已经发送过 PCM 的语段出现丢帧时，先补 `SpeechEnd`。空闲时也会重试结束事件，进程重新附加时保留待发结束状态。只有拿到新 PCM 后才重新开始语段，正常队列为 `SpeechStart` 和首帧一起预留两个位置，避免只发送开始和结束。关闭采集或接收端断开时不等待队列腾出空间。
