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
| UI 框架（HUD + 桌面） | [Slint](https://docs.rs/slint)（单进程统一 `MinimalSoftwareWindow` + `SoftwareRenderer`，桌面窗配合 `winit` + `softbuffer`） | 声明式 `.slint` 语法与 Rust 逻辑清晰解耦；统一走自定义 `Platform` 纯 CPU 软渲染，避免 Slint 全局 `Platform` 单例冲突且零 GPU 占用 |
| OpenVR 绑定 | `openvr` / `openvr_sys`（或基于 [ovr_overlay](https://github.com/TheButlah/ovr_overlay) 精简封装） | 编译需 MSVC + CMake（[openvr crates.io](https://crates.io/crates/openvr)），直接覆盖 `IVROverlay` 与 `IVRInput` |
| 音频捕获 | `windows` (`windows-rs` WASAPI 进程环回) + `cpal` / WASAPI 麦克风 | 原生调用 Windows 10/11 进程级音频环回锁定 `VRChat.exe`，精准隔离系统音乐与聊天软件 |
| 重采样与本地 VAD | `rubato`（重采样）+ `ort`（Silero VAD ONNX CPU）或 `webrtc-vad` | 纯 CPU 毫秒级人声门控，静音段不向云端发包，显著降低 API 支出 |
| 网络与 OSC | `tokio-tungstenite` + `reqwest` + `rosc` (UDP) | 轻量稳定的 WebSocket / HTTP 客户端与标准 OSC 编解码 |
| 配置与系统托盘 | `serde` + `serde_json` + `tray-icon` | 强类型配置序列化，平时常驻 Windows 托盘，按需打开 Slint 设置窗口 |

## 3. Cargo Workspace 模块依赖

依赖关系保持严格单向：

- **`vrc-core`**（底层共享，无业务依赖）：配置结构体（`AppConfig`）、原子写盘、事件枚举（`AppEvent`）、`rosc` OSC 客户端与 `tracing` 日志初始化。
- **`vrc-openvr`**（依赖 `vrc-core`）：OpenVR 生命周期封装、双 Overlay 管理、`actions.json` 注册与轮询、手柄射线求交及拖移/缩放数学计算。
- **`vrc-render`**（依赖 `vrc-core`、`ui/*.slint`）：基于 Slint [WindowAdapter / MinimalSoftwareWindow](https://docs.rs/slint/latest/slint/platform/trait.WindowAdapter.html) 构建两个离屏 HUD 宿主，负责注入 VR 指针事件、执行脏区光栅化并输出 `RGBA8` 像素缓冲给 `vrc-openvr`。
- **`vrc-audio`**（依赖 `vrc-core`）：麦克风捕获与 `VRChat.exe` 进程环回捕获、统一重采样至 16kHz / 16-bit / Mono PCM、前置 VAD 门控。
- **`vrc-speech`**（依赖 `vrc-core`）：`SpeechToTextProvider` 与 `LiveTranslateProvider` Trait 定义、阿里云百炼实时客户端、OpenAI 兼容适配器与指数退避重连。
- **`vrc-app`**（组合根，依赖以上全部 crate）：启动 `tokio` 后台任务、驱动 OpenVR 帧循环与 Slint 离屏渲染、托管系统托盘及桌面设置窗口。

## 4. 核心数据流

### Speak 通道（按需开启）

1. 用户在 VR 内按下 `ToggleSpeakWindow` 绑定键。
2. `vrc-openvr` 检测到上升沿 → 显示 Speak Overlay → `vrc-audio` 启动麦克风 + VAD → `vrc-speech` 建立流式 STT 会话。
3. 识别文本通过 `tokio::sync::mpsc` 推送至主循环 → 更新 `SpeakHud` 的 Slint 属性 → 触发离屏重绘并上传 OpenVR。
4. 用户用手柄射线点击“发送” → Slint 触发 `send-clicked` 回调 → `vrc-core` 发送 `/chatbox/input` 至 `127.0.0.1:9000`。
5. 点击“关闭”或再次按键 → 隐藏 Overlay、立即关闭麦克风并断开 STT 连接。

### Translate 通道（独立开关）

1. 用户在 VR 内按下 `ToggleTranslateWindow` 绑定键。
2. 显示 Translate Overlay → `vrc-audio` 启动 `VRChat.exe` 进程环回 + VAD → `vrc-speech` 建立实时翻译与说话人分离流。
3. 服务端返回带 `speaker_id`、`original_text`、`translated_text` 的事件 → 更新 `TranslateHud` 的 `VecModel` → 触发离屏重绘并上传 OpenVR。
4. 再次按键 → 隐藏 Overlay、暂停进程音频采集并关闭云端流。
