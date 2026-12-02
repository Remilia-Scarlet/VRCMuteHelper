# 04. 音频捕获与前置 VAD 管线设计

## 1. 双音频通道职责隔离

| 通道 | 对应窗口 | 音频源 | 生命周期 | 输出格式 |
| :--- | :--- | :--- | :--- | :--- |
| 通道 A（麦克风） | `Speak` | 默认通信麦克风或配置指定设备 | 仅在 `Speak` 窗口打开时采集 | 16kHz / 16-bit / Mono PCM |
| 通道 B（游戏环回） | `Translate` | `VRChat.exe` 进程级 WASAPI 环回（失败时回退指定播放设备） | 仅在 `Translate` 窗口打开时采集 | 16kHz / 16-bit / Mono PCM |

两通道均运行在独立的高优先级音频采集线程中，通过有界 `tokio::sync::mpsc::channel` 向下游推送固定帧长（`20ms` 或 `32ms`）的 16kHz Mono PCM 数据块，互不干扰。

## 2. `VRChat.exe` 进程级 WASAPI 环回（`windows-rs`）

为避免浏览器音乐、Discord 语音混入翻译流造成串台和多余计费：

1. **主方案：Windows 10 (Build 20348+) / Windows 11 进程环回**
   - 在 `vrc-audio` 中通过 `windows-rs` 调用 `ActivateAudioInterfaceAsync`，传入 `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` 与 `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`，仅捕获 `VRChat.exe` 进程树音频。
   - 内置进程监视任务：若打开 Translate 窗口时 `VRChat.exe` 尚未启动或中途重启，自动轮询新 PID 并无缝重建捕获流。
2. **兜底方案：指定播放设备环回**
   - 当系统版本不支持进程环回或权限受限时，自动降级为捕获用户在设置中指定的播放设备（如头显音频输出或虚拟声卡），并在 HUD 状态栏提示当前处于设备环回模式。

## 3. 重采样与本地前置 VAD（省流核心）

- **统一重采样**：使用 `rubato` 将设备原始采样率（常见 48kHz 立体声 float32）下混为单声道并高质量重采样至 `16kHz i16 PCM`。
- **本地纯 CPU VAD**：接入 Silero VAD（通过 `ort` ONNX Runtime CPU 推理）或 `webrtc-vad`，不占显卡显存：
  - **预缓冲（Pre-roll，300ms）**：静音期间在本地环形缓冲保留最近 300ms 音频；检测到人声起音时连同预缓冲一起发送，防止吃掉句首字。
  - **尾音挂起（Hangover，默认 600ms）**：人声结束后继续发送约 600ms 尾音确保云端正常断句，随后暂停推流以节省费用。
  - **可调门限**：桌面设置提供音量门限（RMS）与 VAD 灵敏度滑块，尽量过滤世界背景音乐和低底噪。
