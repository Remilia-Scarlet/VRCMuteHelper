# 05. AI 语音识别、说话人分离与翻译抽象层

## 1. 接口与职责

`vrc-speech` 负责连接、协议解析和用量增量；`vrc-app` 负责采集、会话生命周期、重连和字幕。Translate 的 `provider` 模块在启动和配置热更时使用同一套 DashScope 构造逻辑。`live`、`cascade` 分别处理两条链路，`subtitle` 管理字幕缓冲与显示策略，`controller` 在主线程应用 UI 更新。

### 1.1 `SpeechToTextProvider`（Speak 和 Translate 级联识别）

- **职责**：接收麦克风或环回的 16 kHz 单声道 PCM16 流（`SttAudioInput::{PcmBytes, Finish}`）与取消信号（`watch::Receiver<bool>`），输出实时转写与用量事件，不做翻译。
- **取消语义**：向 `cancel_tx` 发送 `true` 请求中止；仅发送 `SttAudioInput::Finish` 则走 `finish-task` → `task-finished` 收尾流程。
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
- **计量事件（`TranslateTokenUsage`）**：只有 `audio_input_tokens`、`text_input_tokens`、`text_output_tokens`、`audio_output_tokens` 四个字段。模型名不在事件里，由会话启动时记录。

### 1.3 `TextTranslationProvider`（Translate 级联文本翻译）

接收原文、近期上下文和取消信号。回调传递当前完整译文，最终结果包含译文及输入/输出用量。DashScope 实现复用 `DashScopeTextTranslator`，通过 `/compatible-mode/v1/chat/completions` 的 SSE 流更新同一条字幕。

这些接口隔离了协议与会话处理，但不代表任意服务都能只改 `base_url` 接入。地址替换要求协议、认证和事件语义兼容；否则还要实现适配器、接入配置和 Provider 构造，核对模型计价。Speak 仍使用具体的文本客户端接口，尚不存在通用本地模型切换器。

## 2. 默认模型与断句

- **Speak**：默认使用 [Qwen-Audio 3.1 ASR](https://help.aliyun.com/zh/model-studio/asr-model) 的 `qwen-audio-3.1-asr-flash-streaming`，也可选 `qwen-audio-3.1-asr-flash-message`。英、日、韩翻译默认关闭；开启后默认用 `deepseek-v4.1-flash`。`SpeechEnd` 即发送尾帧和 `finish-task`，不保活空闲连接。
- **Translate 同传**：`qwen3.8-livetranslate-flash-realtime`，连接 `wss://dashscope.aliyuncs.com/api-ws/v1/realtime`。只请求文字输出。默认开启 `speaker_detection`，`SpeechEnd` 后补约 512 ms 静音；关闭分离时显式 `Commit`。随后保留连接，若继续说话则复用；否则按 `translate_provider.idle_timeout_secs`（默认 25 秒，最短 5 秒）发送 `session.finish`。这是空闲窗口，不是等待最终结果的时限。
- **Translate 级联（默认模式）**：默认 `qwen-audio-3.1-asr-flash-streaming` → `deepseek-v4.1-flash`。先显示 ASR 原文，等最终句再翻译。与 Speak 一样，`SpeechEnd` 即发送 `finish-task`，不使用同传的 25 秒计时器。默认目标语言为 `zh` 且开启跳过普通话翻译；命中普通话启发式规则时单行显示原文，不发文本翻译请求，但 ASR 仍计量。粤语标志词用于避免误跳过。同传的单行显示仅改变展示，不免除同传费用。

两条 ASR 链路使用 `wss://dashscope.aliyuncs.com/api-ws/v1/inference`，过滤心跳文本但保留附带用量。ASR 和同传的握手缓冲各有 320,000 字节上限（约 10 秒 PCM），积压时可能丢帧。发出结束请求后，ASR 和同传等待收尾的上限分别约为 2.5 秒和 3 秒。

## 3. 会话边界与重连

- Speak 对连续瞬断按 1、2、4、8 秒退避。开启本地 VAD 时新语段重置重试次数；关闭本地 VAD 时，当前连接收到非空转写或稳定连接满 30 秒也可重置。单次握手成功不重置次数。

- `generation` 隔离清空、暂停、模型热更和采集重启。旧连接（包括收尾中）和文本请求收到取消通知，迟到的旧字幕和状态不再生效。清空或切换模型时也会清理积压音频并重置本地 VAD；关闭本地 VAD 时，新的 PCM 帧可以恢复上传，不依赖再次检测到开口。
- 每次建连分配独立的 `session_id`。同代同传连接收尾时，只能补全自己的未完成字幕，不能覆盖新连接的字幕或重置其空闲计时器。级联识别收尾期间仍接收该句的更新；若到 `Finished` 仍只有 partial，则按最终句处理一次。已收到 final 的句子不再补译。
- DashScope ASR 失败时既发送 `Error`（兼容只消费事件的 Speak），也返回 `Err`；同传失败可仅返回 `Err`。Translate 统一转发终态，已有终态时不再根据返回值重复报错。鉴权、余额等致命错误锁存；活动语音流的瞬态错误按 1、2、4、8 秒退避，连接成功重置次数。

## 4. 用量与费用估算

Speak 和 Translate 共用 `SharedUsageStore`，统计本次、今日和本月用量，持久化文件是配置旁的 `usage.json`。ASR 按任务处理累计用量，同传将 `response.done.response.usage` 作为会话累计值做差，文本翻译使用返回的最终用量。Translate 在启动 WebSocket 或文本请求时记录模型，迟到的用量仍按该模型入账，即使字幕已被清空或模型已切换。

写入失败时，设置页继续显示内存统计并提示未保存。临时写入错误恢复后，下次成功保存会一并写入此前的增量。若启动时原文件无法读取或解析，则不会覆盖它；需修复后重启程序才能恢复保存，重启前未保存的增量不会自动合并。

以下是 `vrc-core` 内置估算单价，单位为元 / 百万 Token，双数值依次为输入 / 输出：

- Qwen-Audio 3.1 ASR：6 / 4.5。
- LiveTranslate：音频输入 40，文字输出 100，音频输出 160；文字输入不计费，也不计入展示总数。
- DeepSeek：按**入账时的北京时间**区分，08:00 至 22:00 为 2 / 8，22:00 至次日 08:00 为 1 / 4。闲时单列为带 ` (闲时)` 后缀的模型。
- `qwen-mt-flash`：0.70 / 1.95；`qwen-mt-lite`：0.60 / 1.60；`qwen3.8-flash`：0.80 / 2.70。

统计只覆盖已收到的用量。取消或断线可能使最终用量缺失，免费额度和实际折扣也未纳入估算；结算以服务商账单为准。
