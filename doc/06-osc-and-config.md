# 06. VRChat OSC 协议、持久化配置与异常边界

## 1. VRChat OSC Chatbox 通信规范

- **网络端点**：通过 `rosc` 向 VRChat 默认 OSC 接收端口 `127.0.0.1:9000` 发送 UDP 报文（[VRChat OSC Overview](https://docs.vrchat.com/docs/osc-overview)），支持在配置中自定义 `host` 与 `port`。
- **使用地址**：
  - `/chatbox/input`（参数 `string text, bool immediate`）：自动发送或手动点击 Speak 窗口「发送到 Chatbox」后以 `immediate = true` 直发上屏，跳过 VRChat 内置键盘（[VRChat 2022.2.2p3](https://docs.vrchat.com/docs/vrchat-202222p3)）。
  - `/chatbox/typing`（参数 `bool typing`）：可选开关，在 Speak 窗口打开且本地 VAD 检测到人声时置 `true`，停止说话、发送后或关闭窗口时置 `false`。
- **自动发送、多语种按语言聚合与 10 秒两句防覆盖（`ChatboxHistoryMerger`）**：
  - Speak HUD 底栏提供「自动发送」勾选开关（默认不勾选，`osc.auto_send = false`）以及 `翻译：英语 / 日语 / 韩语` 开关（持久化写回 `config.json`）。开启自动发送后，每当一句识别完成即排队，等待所选语种翻译完成后按顺序发送。
  - 桌面、VR 和预览共用同一个草稿编辑流程。手动发送使用确认时的文本快照，排除输入法尚未上屏的预编辑文本，后续语音识别结果不会追加到已确认的消息里。
  - **仅译文**：勾选至少一种目标语时，只发送成功的非空译文。翻译器未配置或全部翻译失败时不回退到原文。未选目标语时仍可发送原文。
  - 由于 VRChat `/chatbox/input` 没有消息队列，每次发送都会直接覆盖当前气泡（例如刚发完长句，接着一句「嗯。」就会瞬间冲掉上一句）；同时 VRChat 原生支持 `\n` 换行。因此**自动发送与手动点击发送共享同一套两句防覆盖与按语言聚合规则**：
    - 保留最近一次已发送句子的语言结构 **10 秒**；
    - 译文统一置于中文原文上方，多句合并时**按语言种类聚合**（`en → ja → ko → 中文原文`，例如 `EN1\nEN2\nZH1\nZH2`，同语种放一起而不是中英交错），最多保留两句；
    - 超过 **144 字符** 时的降级优先级严格为：① 先丢弃上一句（仅发当前句的译文 + 中文）；② 若单句仍超 144 字符，则丢弃中文原文仅保留译文（仍超长时截断至 144 字符）；
    - 若超过 10 秒，或执行过清空/关闭重开，则仅发送当前新句。
- **字符上限、硬截断与发送限流**：
  - 单条 Chatbox 消息遵循 **144 字符** 上限（[vrchat-community/osc #138](https://github.com/vrchat-community/osc/issues/138)）。Speak 窗口顶栏实时显示 `字数 / 144`；预览内容一旦触及 144 字符，立即截断至 144 字、硬取消当前识别流并切换琥珀色 `字数已满` 状态，直到发送或清空后恢复识别。
  - 客户端内置最小发送间隔保护（默认 `1500ms`）。清空草稿或关闭 Speak 窗口会取消尚未写出的消息，包括限流等待中的消息；手动发送后重置识别会话不会撤销已确认的发送。
  - 仅在本地 UDP 写入成功后更新两句历史和「已发送」预览。UDP 不提供 VRChat 收到或上屏的确认，已写出的报文也无法撤回。

## 2. 持久化配置文件（`config.json` 与 `usage.json`）

- **`config.json`**：默认存储于 `%AppData%\VRCMuteHelper\config.json`（若程序同级目录存在 `config.json` 则优先启用便携模式），写入采用 `.json.tmp` 临时文件 + 原子重命名防止损坏。`speak_provider.api_key` 与 `translate_provider.api_key` 统一由桌面设置窗「阿里百炼配置」管理（`translate_provider` 留空自动复用 `speak_provider.api_key`，若两者均为空则回退读取环境变量 `DASHSCOPE_API_KEY`）；切勿将真实密钥提交至 Git 仓库。
- 所有界面共享一个保存计时器：编辑后 500 ms 写入；写入失败 5 秒后重试。退出时尝试写入尚未保存的变更。
- **`usage.json`**：与 `config.json` 同目录存储（如 `%AppData%\VRCMuteHelper\usage.json`），记录基于百炼实返 Token 的 `today / month / total` 输入输出 Token 数与人民币精确费用，跨午夜或跨月自动归零。Speak 和 Translate 的快照按同一账本的版本号更新，迟到的快照不能覆盖新用量或保存状态。

```json
{
  "osc": {
    "host": "127.0.0.1",
    "port": 9000,
    "send_typing_indicator": true,
    "auto_send": false,
    "max_chars_per_message": 144,
    "min_send_interval_ms": 1500
  },
  "audio": {
    "microphone_device": "default",
    "translate_capture_mode": "process_loopback",
    "target_process_name": "VRChat.exe",
    "fallback_playback_device": "default",
    "local_vad_enabled": true,
    "vad_sensitivity": 0.5,
    "vad_silence_threshold_ms": 800,
    "pre_roll_ms": 300
  },
  "speak_provider": {
    "provider": "dashscope_paraformer",
    "base_url": "wss://dashscope.aliyuncs.com/api-ws/v1/inference",
    "api_key": "",
    "model": "qwen-audio-3.1-asr-flash-streaming",
    "translate_base_url": "https://dashscope.aliyuncs.com/compatible-mode/v1",
    "translate_model": "deepseek-v4.1-flash",
    "translate_en": false,
    "translate_ja": false,
    "translate_ko": false,
    "send_translation_only": false,
    "language_hints": ["zh", "en"],
    "semantic_punctuation_enabled": false,
    "max_sentence_silence_ms": 600
  },
  "translate_provider": {
    "provider": "dashscope_live_translate",
    "mode": "cascade_asr_mt",
    "base_url": "wss://dashscope.aliyuncs.com/api-ws/v1/realtime",
    "api_key": "",
    "model": "qwen3.8-livetranslate-flash-realtime",
    "cascade_asr_base_url": "wss://dashscope.aliyuncs.com/api-ws/v1/inference",
    "cascade_asr_model": "qwen-audio-3.1-asr-flash-streaming",
    "cascade_translate_base_url": "https://dashscope.aliyuncs.com/compatible-mode/v1",
    "cascade_translate_model": "deepseek-v4.1-flash",
    "target_language": "zh",
    "enable_speaker_diarization": true,
    "skip_chinese_translation": true,
    "show_original_text": true,
    "idle_timeout_secs": 25
  },
  "windows": {
    "anchor_mode": "world",
    "vr_keyboard_default_open": false,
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
    },
    "settings": {
      "offset_x": 0.0,
      "offset_y": 0.0,
      "offset_z": -0.92,
      "pitch_deg": 0.0,
      "yaw_deg": 0.0,
      "width_meters": 0.58,
      "opacity": 0.94
    }
  },
  "desktop": {
    "hotkey_toggle_speak": "Alt+1",
    "hotkey_toggle_translate": "Alt+2",
    "hotkey_toggle_click_through": "Alt+3",
    "hotkey_send_chatbox": "Enter",
    "hotkey_clear_draft": "Backspace",
    "opacity": 0.9,
    "always_on_top": true,
    "edit_translate_mode": "auto_debounce",
    "speak": {
      "x": null,
      "y": null,
      "width": 700,
      "height": 290,
      "locked": false
    },
    "translate": {
      "x": null,
      "y": null,
      "width": 760,
      "height": 360,
      "locked": false
    }
  }
}
```

## 3. 异常边界与兜底策略

| 异常场景 | 处理策略 |
| :--- | :--- |
| SteamVR 未启动或中途关闭 | 启动前先检测 `vrserver.exe` 进程，未检测到 SteamVR 时不拉起 SteamVR、直接进入 **VRChat 桌面模式**（透明置顶悬浮窗 + 全局快捷键）；VR 模式下监听 `VREvent_Quit` 优雅释放 Overlay 并退出 |
| VRChat 未开启 OSC | 桌面模式与 VR 模式均需在 VRChat 轮盘 `Options -> OSC -> Enabled` 中开启 OSC；单屏桌面模式需将 VRChat 设为无边框窗口化 / 窗口化以便悬浮窗置顶显示 |
| HUD 被意外拖出视野或过小 | VR 与桌面拖拽/缩放算法均硬钳制范围；控制台「VR模式设置」与「桌面模式设置」均提供**“一键重置窗口位置”** |
| 桌面全局快捷键冲突 | 注册失败（被其他软件占用）时在控制台底栏明确提示冲突键位，可在「桌面模式设置」中重新录制或清除 |
| API Key 缺失或鉴权失败 | HUD 顶栏直接给出中文提示（`缺少密钥` / `鉴权失败`），锁存致命错误不崩溃、不无限重连；设置页提供官网直达与 5 分钟申请教程弹窗 |
| 历史旧模型配置兼容 | 若旧版 `config.json` 仍存有已移除模型（如 `paraformer-realtime-v2`、`qwen3.5-livetranslate-flash-realtime`），加载时自动迁移回 `qwen-audio-3.1-asr-flash-streaming` / `qwen3.8-livetranslate-flash-realtime` |
| 音频设备变更或异常 | 麦克风流异常时 HUD 提示 `麦克风异常`；设置页「音频与 VAD」支持刷新设备列表并热重载切换 |
