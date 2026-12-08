# 05. AI 语音识别、说话人分离与翻译抽象层

## 1. Rust Trait 抽象（云端 / 本地无感切换）

为满足“前期先用云端，后期视支出情况改 `base_url` 切本地”的目标，`vrc-speech` 将底层协议隐藏在两个异步 Trait 之后：

### 1.1 `SpeechToTextProvider`（服务于 Speak 窗口，已落地）

- **职责**：接收麦克风 16kHz PCM 流（`SttAudioInput::{PcmBytes, Finish}`）与取消信号（`watch::Receiver<bool>`），输出实时转写与计费事件（`SttProviderEvent`），不做翻译。
- **取消语义**：向 `cancel_tx` 发送 `true` 立即毫秒级硬断开 WebSocket（用于清空/手动发送/关闭/触及字数上限）；仅发送 `SttAudioInput::Finish`（不发 `true`）则走优雅 `finish-task` → `task-finished` 收尾流程。
- **事件结构（`SttProviderEvent`）**：
  - `Connected`（收到服务端 `task-started`）
  - `Transcript(SttEvent)`：`sentence_id: String`、`text: String`、`is_final: bool`
  - `TokenUsageDelta(SttTokenUsage)`：单任务去重后的增量 `input_tokens` / `output_tokens`
  - `Finished` / `Error(SpeechError)`（区分致命鉴权/余额错误与可重试瞬态网络错误）

### 1.2 `LiveTranslateProvider`（服务于 Translate 窗口，已落地）

- **职责**：接收 `VRChat.exe` 环回 16kHz PCM 流（`TranslateAudioInput::{PcmBytes, Commit, Finish}`），输出带说话人标识、原文/译文与计费增量的流式事件（`TranslateProviderEvent`）。
- **事件结构（`TranslateEvent`）**：
  - `utterance_id: String`
  - `speaker_id: String`（同传模式按会话内出现顺序映射为 `S1`、`S2`、`S3`…；级联模式统一为 `S1`）
  - `source_lang: String`（如 `ja`、`yue`、`en`、`zh`）
  - `original_text: String`
  - `translated_text: String`
  - `is_final: bool`
- **计费事件（`TranslateTokenUsage`）**：包含 `model`、`audio_input_tokens`、`text_input_tokens`、`text_output_tokens`、`audio_output_tokens`，由 `SharedUsageStore` 统一换算。

## 2. 首期云端推荐接入（阿里云百炼）

| 通道 | 推荐模型 / 服务 | 协议与 VAD 配合策略 |
| :--- | :--- | :--- |
| **Speak 通道（已落地）** | 阿里云百炼 [Qwen-Audio 3.1 ASR](https://help.aliyun.com/zh/model-studio/asr-model)：`qwen-audio-3.1-asr-flash-streaming`（默认）与 `qwen-audio-3.1-asr-flash-message`；可选并发文本翻译（`qwen-mt-flash` 默认 / `qwen-mt-lite` / `deepseek-v4.1-flash` / `qwen3.8-flash`） | 统一走 `wss://dashscope.aliyuncs.com/api-ws/v1/inference` 全双工协议。`run-task` 显式传入 `format: "pcm"`、`sample_rate: 16000` 与 `intermediate_result_enabled: true`；`streaming` 模式附带 `vad_model: "near_meeting_16k"`、`keep_dialect: false`。过滤 `heartbeat: true` 心跳帧文本但保留其 `payload.usage`；`sentence_id > 0` 优先作为句标识。本地 VAD 触发 `SpeechEnd` 后立即 flush 尾帧并发送 `finish-task`，云端数百毫秒内返回带标点的 `sentence_end: true`；若勾选了英/日/韩翻译则通过 `DashScopeTextTranslator` 并发翻译并计入共享 Token 用量，随后按语言聚合发往 Chatbox |
| **Translate 同传模式（已落地）** | `qwen3.8-livetranslate-flash-realtime`（`wss://dashscope.aliyuncs.com/api-ws/v1/realtime`） | 原生支持**实时说话人分离**（`speaker_detection`）与多语种同传；`session.update` 强制 `output_modalities: ["text"]` 省去 ¥160/M 音频输出费用。服务端 `response.done.response.usage` 返回**会话级累计用量**，客户端按会话做差值去重避免二次叠加 |
| **Translate 级联模式（已落地）** | `qwen-audio-3.1-asr-flash-streaming` + SSE 文本翻译（`qwen-mt-flash` / `qwen-mt-lite` / `deepseek-v4.1-flash` / `qwen3.8-flash`） | ASR 识别出句后立即在下方显示原文、上方占位 `"译文中…"`，随即异步调用 `/compatible-mode/v1/chat/completions` 流式补齐译文。普通话（显式排除粤语标志词 `係/唔/咁/咗/佢/啲/嘅/冇/喺/嚟` 等）直接单行展示原文、零翻译费；空闲 25 秒自动收尾省流 |

## 3. 后期本地部署平滑迁移

`vrc-speech` 通过 `SpeechToTextProvider` / `LiveTranslateProvider` Trait 与上层彻底解耦，桌面设置窗「模型设置」页的「自身语音转文字」卡片已预留「本地模型或中转站（待实现）」切换标签：

- 当后续决定自建本地服务（如本地部署 FunASR / Faster-Whisper 负责语音识别，配合本地轻量说话人分离与小参数翻译模型暴露统一本地网关）时，只需实现对应 Trait 并在本地模型卡片接入配置，无需改动任何 HUD 或业务编排代码。

## 4. 健壮性、多会话隔离与精准 Token 计费

- **按需懒连与 `SpeechEnd` 立即结句**：窗口隐藏即关闭麦克风与 WebSocket，零后台空转费用；窗口打开后仅在本地 VAD 触发 `SpeechStart` 时建连（握手与等待 `task-started` 期间在内存队列缓冲最多 10s / 320KB 音频，连上后按序冲刷，不丢句首字）；说完停顿触发 `SpeechEnd` 时立即发 `finish-task` 结句，不再干等 15 秒空闲超时。
- **双维度隔离（`generation` + `session_id`）**：
  - `generation` 隔离上下文代次：点击清空/手动发送/关闭/触及 144 字上限时递增 `generation` 并硬取消所有在途及收尾中的 WebSocket，丢弃迟到的旧文字包（但仍保留其已计费的 `TokenUsageDelta`）。
  - `session_id` 隔离连续说话重叠窗口：当上一句正处于 `finish-task` 收尾期间、用户立刻开口说下一句时，新旧会话的 partial/final/Finished 互不干扰，不串句也不误杀新会话；若服务端在 `Finished` 前未推送 `sentence_end: true`，自动兜底刷出残留文字。
- **错误分级与指数退避重连**：鉴权失败/欠费/模型未开通等致命错误直接锁存并在 HUD 提示中文状态，避免死循环重连；瞬态网络波动按 `1s → 2s → 4s → 8s`（最多 4 次）自动重连，不阻塞 VR 渲染。
- **基于服务端实返 Token 的精准计费（`SharedUsageStore` / `usage.json`）**：Speak 与 Translate 共享线程安全的 `SharedUsageStore`，按北京区官方单价实时换算精确人民币费用，原子落盘至 `%AppData%\VRCMuteHelper\usage.json`（跨日/跨月自动归零）：
  - `qwen-audio-3.1-asr-flash-streaming / message`：输入 **¥6.0 / M**，输出 **¥4.5 / M**；
  - `qwen3.8-livetranslate-flash-realtime`：语音输入 **¥40.0 / M**，文字输出 **¥100.0 / M**（内部免费提示词 `text_input_tokens` 不计费也不计入展示总数）；
  - 级联文本翻译：`qwen-mt-flash`（**¥0.70 / ¥1.95 / M**）、`qwen-mt-lite`（**¥0.60 / ¥1.60 / M**）、`deepseek-v4.1-flash`（**¥2.0 / ¥8.0 / M**）、`qwen3.8-flash`（**¥0.80 / ¥2.70 / M**）。
  - 并在桌面设置窗「模型设置」页顶部常驻展示「本次 / 今日 / 本月」用量与「清零统计」按钮。
