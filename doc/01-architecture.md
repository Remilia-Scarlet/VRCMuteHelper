# 01. 总体架构与 Rust + Slint 技术选型

## 1. 设计目标与约束

VRCMuteHelper 运行于 Windows PCVR（SteamVR + VRChat 同机运行）环境，架构遵循以下原则：

- **UI 归 UI，逻辑归逻辑**：所有视觉布局、样式、动画与组件结构集中在 `ui/*.slint` 声明式文件中；Rust 侧仅通过强类型属性与回调交互，不混写排版代码。
- **零显存争抢、低常驻开销**：VR 内的两个 HUD 窗口采用 Slint 纯 CPU [SoftwareRenderer](https://docs.rs/i-slint-renderer-software) 离屏光栅化，配合脏区检测（仅在内容或光标变化时重绘上传），空闲时 CPU 与 GPU 开销均趋近于 0。
- **双通道严格隔离**：`Speak` 与 `Translate` 拥有各自独立的 SteamVR 开关、音频采集线程、AI WebSocket 会话以及头显相对坐标。
- **后端协议彻底解耦**：识别与翻译服务收敛在 Rust Trait 之后，前期连云端，后期改 `base_url` 即可平滑切至本地推理服务。

## 2. 技术栈选型

| 层次 | 选型 Crate / 技术 | 选型理由 |
| :--- | :--- | :--- |
| 语言与异步运行时 | Rust (MSVC 工具链) + `tokio` | 单二进制轻量无 GC 抖动，`tokio` 异步流与多通道并发天然适配音频与 WebSocket |
| UI 框架（HUD + 桌面） | [Slint](https://docs.rs/slint)（单进程统一 `MinimalSoftwareWindow` + `SoftwareRenderer`，桌面窗由原生 Win32 + GDI `SetDIBitsToDevice` 托管） | 声明式 `.slint` 语法与 Rust 逻辑清晰解耦；统一走自定义 `VrcSlintPlatform` 纯 CPU 软渲染，避免全局 `Platform` 单例冲突且零 GPU 占用、零额外窗口框架依赖 |
| OpenVR 绑定 | `libloading` 动态加载 `openvr_api.dll` + 薄安全 FFI 封装 | 零 CMake/LLVM 编译依赖，直接覆盖 `IVRSystem` / `IVROverlay` / `IVRApplications` / `IVRInput` |
| 音频捕获 | `cpal`（WASAPI 麦克风）+ `windows`（WASAPI `VRChat.exe` 进程环回 + 播放设备兜底） | 麦克风与环回均隔离在独立 OS 线程；Translate 侧锁定 `VRChat.exe` 进程树，避免串台 |
| 重采样与本地 VAD | `rubato`（重采样）+ `earshot`（纯 Rust 轻量神经网络 VAD） | ~40 KiB 纯 Rust 模型，零 ONNX Runtime DLL、零 GPU 占用，毫秒级人声门控省流 |
| 网络与 OSC | `tokio-tungstenite` + `reqwest`（`native-tls` SSE）+ `rosc` (UDP) | 轻量稳定的全双工 WebSocket、流式文本翻译 SSE 客户端与标准 VRChat OSC 编解码 |
| 配置与用量统计 | `serde` + `serde_json` + `directories` + `chrono` | 强类型配置原子写盘（`config.json`）与跨日/跨月共享 Token 计费落盘（`usage.json`）；系统托盘常驻计划在后续补齐 |

## 3. Cargo Workspace 模块依赖

依赖关系保持严格单向：

- **`vrc-core`**（底层共享，无业务依赖）：配置结构体（`AppConfig`）、原子写盘、线程安全共享 Token 计费统计（`SharedUsageStore` / `usage.json`）、事件枚举（`AppEvent`）、`rosc` OSC 客户端与 `tracing` 日志初始化。
- **`vrc-openvr`**（依赖 `vrc-core`）：OpenVR 动态加载与生命周期封装、双 Overlay + 独立光标管理、D3D11 轻量纹理提交、`actions.json` 注册与轮询、手柄射线求交及拖移/缩放数学计算。
- **`vrc-render`**（依赖 `vrc-core`、`ui/*.slint`）：基于 Slint [WindowAdapter / MinimalSoftwareWindow](https://docs.rs/slint/latest/slint/platform/trait.WindowAdapter.html) 构建双离屏 HUD 宿主与桌面设置宿主，内置 Windows 剪贴板桥接（`CF_UNICODETEXT`），负责注入指针/键盘事件、执行脏区光栅化并输出预乘 `RGBA8` 像素缓冲。
- **`vrc-audio`**（依赖 `vrc-core`）：`cpal` 麦克风捕获、统一 `rubato` 16kHz / 16-bit / Mono PCM 重采样、`earshot` 前置神经网 VAD 门控（Pre-roll + Hangover + 电平表）与 `VRChat.exe` 进程/播放设备环回捕获（`loopback.rs`）。
- **`vrc-speech`**（依赖 `vrc-core`）：`SpeechToTextProvider` 与 `LiveTranslateProvider` Trait 定义、阿里云百炼 Qwen-Audio 3.1 / Qwen3.8 LiveTranslate / 兼容模式 SSE 文本翻译客户端、累计 Token 差值去重统计与致命/瞬态错误分类。
- **`vrc-app`**（组合根，依赖以上全部 crate）：启动 `tokio` 后台任务与 `SpeakSessionManager` / `TranslateSessionManager`、驱动 OpenVR 帧循环或 `--preview` 3D 软合成预览，并托管原生 Win32 桌面控制窗（`settings_desktop.rs`）。

## 4. 核心数据流

### Speak 通道（按需开启）

1. 用户在 VR 内按下 `ToggleSpeakWindow` 绑定键（或在 `--preview` 下打开 Speak 窗口）。
2. `vrc-openvr` 检测到上升沿 → 显示 Speak Overlay 并清空上次残留字幕 → `vrc-audio` 启动独立 OS 线程麦克风采集 + `earshot` 本地 VAD，20Hz 电平推送至顶栏 14 柱波形图。
3. 本地 VAD 检测到人声（`SpeechStart`）才懒建立阿里云百炼 WebSocket，附带 300ms Pre-roll 音频帧并置 `/chatbox/typing = true`；识别文本实时更新 `SpeakHud` 并触发脏区离屏重绘。
4. 说完停顿超过 Hangover（默认 800ms）触发 `SpeechEnd` → 立即冲刷尾字节并发送 `finish-task`，云端数百毫秒内返回带标点的 `sentence_end: true`（同时以 `session_id` 隔离，若此时立刻开口说下一句不串句、不误杀新连接）。
5. **自动发送（默认开启）** 在收到 `sentence_end: true` 时（或用户手动射线点击「发送到 Chatbox」时）：若勾选了 `翻译：英语 / 日语 / 韩语`，先并发调用文本翻译模型补齐各语种译文，再走同一套 `ChatboxHistoryMerger` 规则——距上一句 ≤ 10 秒且总字数 ≤ 144 字时**按语言种类聚合**（`en → ja → ko → 中文原文`，同语种两句放一起而非交错）；超长时优先丢弃上一句，单句仍超长则优先丢弃中文仅保留译文，经 `vrc-core` 限流发往 `127.0.0.1:9000`。若未启用翻译且手动预览字数触及 144 字上限，则立刻截断、硬取消识别并提示 `字数已满`。
6. 点击「清空」「关闭」或再次按键 → 递增 `generation` 毫秒级硬取消所有活跃/收尾中的 STT 会话、重置 VAD 缓冲、落盘 Token 用量并关闭麦克风。

### Translate 通道（独立开关）

1. 用户在 VR 内按下 `ToggleTranslateWindow` 绑定键（或在 `--preview` 下按 `2`）。
2. 显示 Translate Overlay → `vrc-audio` 启动 `VRChat.exe` 进程环回（或播放设备环回）+ 50ms 静音泵 + 本地 `earshot` VAD → `TranslateController` 按设置启动**同传模式**（`qwen3.8-livetranslate-flash-realtime`）或**先转文字后翻译模式**（`qwen-audio-3.1-asr-flash-streaming` + 流式文本翻译）。
3. 普通话发言单行直显原文不走多余翻译；粤语与外语将 `speaker_id`（`S1/S2/S3`）、`original_text`（下方）与 `translated_text`（上方，级联模式流式补齐）实时写入 `TranslateHud` 的 `VecModel` → 触发离屏重绘并上传 OpenVR，同时写入 `SharedUsageStore`。
4. 再次按键或点击「关闭」→ 隐藏 Overlay、停止环回音频采集、发送收尾并关闭云端流。
