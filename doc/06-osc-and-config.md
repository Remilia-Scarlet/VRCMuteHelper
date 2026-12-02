# 06. VRChat OSC 协议、持久化配置与异常边界

## 1. VRChat OSC Chatbox 通信规范

- **网络端点**：通过 `rosc` 向 VRChat 默认 OSC 接收端口 `127.0.0.1:9000` 发送 UDP 报文（[VRChat OSC Overview](https://docs.vrchat.com/docs/osc-overview)），支持在配置中自定义 `host` 与 `port`。
- **使用地址**：
  - `/chatbox/input`（参数 `string text, bool immediate`）：点击 Speak 窗口“发送”后以 `immediate = true` 直发上屏，跳过 VRChat 内置键盘（[VRChat 2022.2.2p3](https://docs.vrchat.com/docs/vrchat-202222p3)）。
  - `/chatbox/typing`（参数 `bool typing`）：可选开关，在 Speak 窗口打开且检测到人声时置 `true`，发送后或关闭窗口时置 `false`。
- **字符上限与发送限流**：
  - 单条 Chatbox 消息遵循 **144 字符** 上限（[vrchat-community/osc #138](https://github.com/vrchat-community/osc/issues/138)）。Speak 窗口实时显示当前字数，超长时按配置自动分段排队发送或高亮提示。
  - 客户端内置最小发送间隔保护（默认 `1500ms`），防止连点触发 VRChat 限流丢包。

## 2. 持久化配置文件（`config.json`）

默认存储于 `%AppData%\VRCMuteHelper\config.json`（若程序同级目录存在 `config.json` 则优先启用便携模式），写入采用临时文件 + 原子重命名防止损坏。

```json
{
  "osc": {
    "host": "127.0.0.1",
    "port": 9000,
    "send_typing_indicator": true,
    "max_chars_per_message": 144,
    "min_send_interval_ms": 1500
  },
  "audio": {
    "microphone_device": "default",
    "translate_capture_mode": "process_loopback",
    "target_process_name": "VRChat.exe",
    "fallback_playback_device": "default",
    "vad_sensitivity": 0.5,
    "vad_silence_threshold_ms": 600,
    "pre_roll_ms": 300
  },
  "speak_provider": {
    "provider": "dashscope_paraformer",
    "base_url": "wss://dashscope.aliyuncs.com/api-ws/v1/inference",
    "api_key": "",
    "model": "paraformer-realtime-v2",
    "language_hints": ["zh", "en"]
  },
  "translate_provider": {
    "provider": "dashscope_live_translate",
    "base_url": "wss://dashscope.aliyuncs.com/api-ws/v1/realtime",
    "api_key": "",
    "model": "qwen3.5-livetranslate-flash-realtime",
    "target_language": "zh",
    "enable_speaker_diarization": true,
    "skip_chinese_translation": true,
    "show_original_text": true
  },
  "windows": {
    "speak": {
      "offset_x": 0.0,
      "offset_y": -0.18,
      "offset_z": -0.85,
      "pitch_deg": 8.0,
      "yaw_deg": 0.0,
      "width_meters": 0.42,
      "aspect_ratio": 2.4,
      "opacity": 0.78,
      "font_size": 22.0,
      "locked": false
    },
    "translate": {
      "offset_x": -0.22,
      "offset_y": 0.14,
      "offset_z": -0.95,
      "pitch_deg": -4.0,
      "yaw_deg": 12.0,
      "width_meters": 0.48,
      "aspect_ratio": 1.8,
      "opacity": 0.72,
      "font_size": 20.0,
      "max_visible_lines": 5,
      "locked": false
    }
  }
}
```

## 3. 异常边界与兜底策略

| 异常场景 | 处理策略 |
| :--- | :--- |
| SteamVR 未启动或中途关闭 | 监听 `VREvent_Quit` 优雅释放 Overlay；启动时未检测到 SteamVR 则驻留托盘并定时重试连接 |
| VRChat 未开启 OSC | 桌面设置页首次启动提示用户在 VRChat 轮盘 `Options -> OSC -> Enabled` 中开启 |
| HUD 被意外拖出视野或过小 | 拖拽与缩放算法硬钳制范围；桌面设置页与托盘右键菜单均提供**“一键重置窗口位置”** |
| API Key 缺失或鉴权失败 | HUD 内部直接给出中文提示，不崩溃、不无限重连 |
| 音频设备热插拔 | 监听 Windows CoreAudio 设备变更通知，自动重建采集流 |
