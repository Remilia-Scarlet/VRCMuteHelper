# 05. AI 语音识别、说话人分离与翻译抽象层

## 1. Rust Trait 抽象（云端 / 本地无感切换）

为满足“前期先用云端，后期视支出情况改 `base_url` 切本地”的目标，`vrc-speech` 将底层协议隐藏在两个异步 Trait 之后：

### 1.1 `SpeechToTextProvider`（服务于 Speak 窗口）

- **职责**：接收麦克风 16kHz PCM 流，输出中/英文实时转写事件（不做翻译）。
- **事件结构（`SttEvent`）**：
  - `sentence_id: String`（用于原地刷新当前句草稿）
  - `text: String`
  - `is_final: bool`

### 1.2 `LiveTranslateProvider`（服务于 Translate 窗口）

- **职责**：接收 `VRChat.exe` 环回 PCM 流，输出带说话人标识与中文译文的流式事件。
- **事件结构（`TranslateEvent`）**：
  - `utterance_id: String`
  - `speaker_id: String`（如 `S1`、`S2`，若底层服务未返回则回退 `S0`）
  - `source_lang: String`（如 `ja`、`yue`、`en`、`zh`）
  - `original_text: String`
  - `translated_text: String`（若源语言已是中文，按配置直接显示原文或跳过翻译）
  - `is_final: bool`

## 2. 首期云端推荐接入（阿里云百炼）

| 通道 | 推荐模型 / 服务 | 协议与 VAD 配合策略 |
| :--- | :--- | :--- |
| **Translate 通道** | 阿里云百炼 [实时语音/音视频翻译-千问](https://help.aliyun.com/zh/model-studio/qwen3-5-livetranslate-flash-realtime) | 原生支持**实时说话人分离**与多语种实时翻译。开启 Manual 模式（`turn_detection: null`）与本地前置 VAD 配合：检测到人声时推流 `input_audio_buffer.append`，Hangover 结束后立即发送 `input_audio_buffer.commit` 冲刷译文并停止推流省流 |
| **Speak 通道** | 阿里云百炼 [百炼语音识别](https://help.aliyun.com/zh/model-studio/asr-model)（`paraformer-realtime-v2`） | 通过 `language_hints: ["zh", "en"]` 提升准确率（[Paraformer SDK 文档](https://help.aliyun.com/zh/model-studio/realtime-websocket-python-sdk-paraformer)），`max_sentence_silence` 设为 `500~600ms`；点击发送或关闭窗口时发送 `finish-task` 并等待 `task-finished` 收齐尾句 |

## 3. 后期本地部署平滑迁移

`vrc-speech` 同步预留 **OpenAI 兼容 HTTP/WebSocket 适配器**：

- 当后续决定自建本地服务（如本地部署 FunASR / Faster-Whisper 负责语音识别，配合本地轻量说话人分离与小参数翻译模型暴露统一本地网关）时，只需在 `config.json` 或桌面设置中修改 `provider` 与 `base_url`（例如 `http://127.0.0.1:8000/v1` 或本地 `ws://` 地址），无需改动任何业务代码。

## 4. 健壮性、防超时断连与费用可见性

- **按需建连与空闲优雅休眠**：窗口隐藏即主动关闭 WebSocket，不产生后台空转费用；若窗口打开期间持续静音超时（Speak 通道如 >15s、Translate 通道如 >30s，避免触碰服务端约 60s 空闲超时），本地主动优雅结束会话（`finish-task` / 关闭连接），待本地 VAD 再次检测到人声时携带 300ms Pre-roll 缓冲秒连补推，不丢句首字。
- **指数退避重连**：网络波动时按 `1s → 2s → 4s → 8s` 自动重连，并在 HUD 顶栏以状态灯（绿/黄/红）温和提示，不阻塞 VR 渲染。
- **本地有效推流统计**：统计当日/本月通过 VAD 实际发往云端的音频时长（秒），在桌面设置页直观展示，方便随时评估云端支出。
