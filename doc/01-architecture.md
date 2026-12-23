# 01. 总体架构与 Rust + Slint 技术选型

## 1. 设计目标与约束

VRCMuteHelper 运行于 Windows 环境，同时支持 **PCVR（SteamVR）模式** 与 **VRChat Desktop 桌面模式**，架构遵循以下原则：

- **UI 归 UI，逻辑归逻辑**：所有视觉布局、样式、动画与组件结构集中在 `ui/*.slint` 声明式文件中；Rust 侧仅通过强类型属性与回调交互，不混写排版代码。
- **零显存争抢、低常驻开销**：两个 HUD 窗口采用 Slint 纯 CPU [SoftwareRenderer](https://docs.rs/i-slint-renderer-software) 离屏光栅化，配合脏区检测（仅在内容或光标变化时重绘上传），空闲时 CPU 与 GPU 开销均趋近于 0；VR 模式通过 D3D11 轻量纹理提交至 SteamVR，桌面模式通过 Win32 `UpdateLayeredWindow` 直接合成透明置顶悬浮窗。
- **双通道严格隔离**：`Speak` 与 `Translate` 拥有各自独立的开关（VR 手柄绑定键 / 桌面全局快捷键）、音频采集线程、AI WebSocket 会话以及独立保存的 VR 3D 坐标与桌面悬浮窗几何布局。
- **后端协议彻底解耦**：识别与翻译服务收敛在 Rust Trait 之后，前期连云端，后期改 `base_url` 即可平滑切至本地推理服务。

## 2. 技术栈选型

| 层次 | 选型 Crate / 技术 | 选型理由 |
| :--- | :--- | :--- |
| 语言与异步运行时 | Rust (MSVC 工具链) + `tokio` | 单二进制轻量无 GC 抖动，`tokio` 异步流与多通道并发天然适配音频与 WebSocket |
| UI 框架（HUD + 桌面） | [Slint](https://docs.rs/slint)（单进程统一 `MinimalSoftwareWindow` + `SoftwareRenderer`，控制窗走 Win32 GDI `SetDIBitsToDevice`，桌面悬浮窗走 Win32 `UpdateLayeredWindow`） | 声明式 `.slint` 语法与 Rust 逻辑清晰解耦；统一走自定义 `VrcSlintPlatform` 纯 CPU 软渲染，避免全局 `Platform` 单例冲突且零 GPU 占用、零额外窗口框架依赖 |
| OpenVR 绑定 | `libloading` 动态加载 `openvr_api.dll` + 薄安全 FFI 封装 | 零 CMake/LLVM 编译依赖，直接覆盖 `IVRSystem` / `IVROverlay` / `IVRApplications` / `IVRInput` |
| 音频捕获 | `cpal`（WASAPI 麦克风）+ `windows`（WASAPI `VRChat.exe` 进程环回 + 播放设备兜底） | 麦克风与环回均隔离在独立 OS 线程；Translate 侧锁定 `VRChat.exe` 进程树，避免串台 |
| 重采样与本地 VAD | `rubato`（重采样）+ `earshot`（纯 Rust 轻量神经网络 VAD） | ~40 KiB 纯 Rust 模型，零 ONNX Runtime DLL、零 GPU 占用，毫秒级人声门控省流 |
| 网络与 OSC | `tokio-tungstenite` + `reqwest`（`native-tls` SSE）+ `rosc` (UDP) | 轻量稳定的全双工 WebSocket、流式文本翻译 SSE 客户端与标准 VRChat OSC 编解码 |
| 配置与用量统计 | `serde` + `serde_json` + `directories` + `chrono` | 强类型配置原子写盘（`config.json`）与跨日/跨月共享 Token 计费落盘（`usage.json`）；系统托盘常驻计划在后续补齐 |

## 3. Cargo Workspace 模块依赖

依赖关系保持严格单向：

- **`vrc-core`**（底层共享，无业务依赖）：配置结构体（`AppConfig` / `DesktopModeConfig`）、原子写盘、桌面全局快捷键解析与校验（`hotkey.rs`）、线程安全共享 Token 计费统计（`SharedUsageStore` / `usage.json`）、事件枚举（`AppEvent`）、`rosc` OSC 客户端与 `tracing` 日志初始化。
- **`vrc-openvr`**（依赖 `vrc-core`）：`vrserver.exe` 前置进程检测（避免桌面模式下自动拉起 SteamVR）、OpenVR 动态加载与生命周期封装、双 Overlay + 独立光标管理、D3D11 轻量纹理提交、`actions.json` 注册与轮询、手柄射线求交及拖移/缩放数学计算。
- **`vrc-render`**（依赖 `vrc-core`、`ui/*.slint`）：基于 Slint [WindowAdapter / MinimalSoftwareWindow](https://docs.rs/slint/latest/slint/platform/trait.WindowAdapter.html) 构建双离屏 HUD 宿主与桌面设置宿主，内置 Windows 剪贴板桥接（`CF_UNICODETEXT`），负责注入指针/键盘事件、执行脏区光栅化并输出预乘 `RGBA8` 像素缓冲。
- **`vrc-audio`**（依赖 `vrc-core`）：`cpal` 麦克风捕获、统一 `rubato` 16kHz / 16-bit / Mono PCM 重采样、`earshot` 前置神经网 VAD 门控（Pre-roll + Hangover + 电平表）与 `VRChat.exe` 进程/播放设备环回捕获（`loopback.rs`）。
- **`vrc-speech`**（依赖 `vrc-core`）：`SpeechToTextProvider` 与 `LiveTranslateProvider` Trait 定义、阿里云百炼 Qwen-Audio 3.1 / Qwen3.8 LiveTranslate / 兼容模式 SSE 文本翻译客户端、累计 Token 差值去重统计与致命/瞬态错误分类。
- **`vrc-app`**（组合根，依赖以上全部 crate）：`main.rs` 创建两个会话共用的 Tokio 运行时和用量账本，根据启动参数及 SteamVR 连接结果将 `UiSession` 交给 `vr_mode.rs`、`desktop_mode.rs` 或 `preview.rs`。宿主退出或返回错误时，先尝试保存待写配置，再并行关闭 Speak 与 Translate。
  - `hud_callbacks.rs` 绑定通用按钮，`hud_layout.rs` 负责位姿和尺寸；`speak_input.rs` 将三种宿主的输入交给 `speak_editor.rs` 处理草稿、IME 预编辑和光标处语音插入。VR 与预览通过 `vr_keyboard.rs` 共用虚拟键盘与 `vr_ime_bridge/` 的 Windows TSF UILess、IMM32 桥接。
  - `speak_session/` 负责识别、草稿翻译、Chatbox 合并和 OSC 发送；`translate_session/` 分离级联、同传、字幕及会话事件。两者通过各自的 `controller.rs` 与 UI 通信。
  - `settings_desktop/` 管理原生控制窗与 Slint 绑定，`settings_actions.rs` 下发共用设置，`config_save.rs` 统一保存。`desktop_overlay/` 管理透明悬浮窗、全局热键和鼠标穿透。`updater/` 负责 GitHub Releases 查询、代理、下载及确认后重启；`build.rs` / `app.rc` 注入版本号与图标。

## 4. 核心数据流

### Speak 通道（按需开启）

1. 用户在 VR 内按下 `ToggleSpeakWindow` 绑定键，或在桌面模式按下全局快捷键（默认 `Alt+1`）/ 控制台按钮（或在 `--preview` 下按 `1`）。
2. 显示 Speak HUD（VR Overlay 或桌面透明悬浮窗）并清空上次残留字幕 → `vrc-audio` 启动独立 OS 线程麦克风采集 + `earshot` 本地 VAD，20Hz 电平推送至顶栏 14 柱波形图。
3. 本地 VAD 检测到人声（`SpeechStart`）才懒建立阿里云百炼 WebSocket，附带 300ms Pre-roll 音频帧并置 `/chatbox/typing = true`；识别文本实时更新 `SpeakHud` 并触发脏区离屏重绘。在默认手动编辑模式下（`osc.auto_send = false`），用户可点击草稿区落光标实现**光标处实时语音插入**，并在桌面模式直接用系统输入法、或在 VR 模式下展开底部虚拟键盘抽屉（`vr_ime_bridge.rs` 桥接 Windows TSF UILess 候选词）混合打字编辑。
4. 说完停顿超过 Hangover（默认 800ms）触发 `SpeechEnd` → 立即冲刷尾字节并发送 `finish-task`，云端数百毫秒内返回带标点的 `sentence_end: true`（同时以 `session_id` 隔离，若此时立刻开口说下一句不串句、不误杀新连接）。
5. **自动发送（默认关闭）** 在收到 `sentence_end: true` 时（或用户手动射线点击「发送到 Chatbox」时）：若勾选了 `翻译：英语 / 日语 / 韩语`，先并发调用文本翻译模型补齐各语种译文，再走同一套 `ChatboxHistoryMerger` 规则——距上一句 ≤ 10 秒且总字数 ≤ 144 字时**按语言种类聚合**（`en → ja → ko → 中文原文`，同语种两句放一起而非交错）；超长时优先丢弃上一句，单句仍超长则优先丢弃中文仅保留译文，经 `vrc-core` 限流发往 `127.0.0.1:9000`。若未启用翻译且手动预览字数触及 144 字上限，则立刻截断、硬取消识别并提示 `字数已满`。
6. 点击「清空」「关闭」或再次按键 → 递增 `generation` 毫秒级硬取消所有活跃/收尾中的 STT 会话、重置 VAD 缓冲、落盘 Token 用量并关闭麦克风。

### Translate 通道（独立开关）

1. 用户在 VR 内按下 `ToggleTranslateWindow` 绑定键，或在桌面模式按下全局快捷键（默认 `Alt+2`）/ 控制台按钮（或在 `--preview` 下按 `2`）。
2. 显示 Translate HUD（VR Overlay 或桌面透明悬浮窗）→ `vrc-audio` 启动 `VRChat.exe` 进程环回（或播放设备环回）+ 50ms 静音泵 + 本地 `earshot` VAD → `TranslateController` 按设置启动**同传模式**（`qwen3.8-livetranslate-flash-realtime`）或**先转文字后翻译模式**（`qwen-audio-3.1-asr-flash-streaming` + 流式文本翻译）。
3. 普通话发言单行直显原文不走多余翻译；粤语与外语将 `speaker_id`（`S1/S2/S3`）、`original_text`（下方）与 `translated_text`（上方，级联模式流式补齐）实时写入 `TranslateHud` 的 `VecModel` → 触发离屏重绘并提交至 OpenVR 或桌面分层窗口，同时写入 `SharedUsageStore`。
4. 再次按键或点击「关闭」→ 隐藏 Overlay、停止环回音频采集、发送收尾并关闭云端流。

## 5. 项目目录结构

```text
VRCMuteHelper/
├── README.md                         # 项目首页与用户功能介绍
├── doc/                              # 分模块架构与设计文档
│   ├── 01-architecture.md            # 总体架构、技术选型、目录结构、Roadmap 与开发调试指南
│   ├── 02-openvr-and-input.md        # OpenVR FFI 桥接、actions.json 双键位与手柄拖拽缩放算法
│   ├── 03-slint-ui-and-render.md     # Slint UI/逻辑分离、离屏软渲染、VR 射线注入与桌面透明悬浮窗
│   ├── 04-audio-and-vad.md           # 麦克风采集、WASAPI VRChat.exe 进程环回与前置 VAD
│   ├── 05-speech-and-translation.md  # Provider Trait 抽象、百炼实时接口与本地 BaseUrl 迁移
│   └── 06-osc-and-config.md          # VRChat OSC 协议、config.json 规范与异常边界
├── ui/                               # 纯 Slint 声明式界面目录（speak_hud / translate_hud / settings）
├── crates/                           # Rust Cargo Workspace 各业务模块（逻辑归逻辑）
│   ├── vrc-app/                      # 程序入口、tokio 运行时、Speak / Translate 会话编排、草稿编辑（speak_editor.rs）、VR 输入法桥接（vr_ime_bridge.rs）、桌面透明悬浮窗（desktop_overlay.rs）、后台更新器（updater.rs）、构建脚本（build.rs / app.rc）、3D 预览与桌面控制窗
│   ├── vrc-core/                     # 配置模型（含桌面模式）、全局热键解析（hotkey.rs）、共享 Token 计费统计（usage.json）、事件通道、OSC 客户端与日志
│   ├── vrc-openvr/                   # vrserver.exe 检测、OpenVR 动态加载、Overlay/Input 封装、射线求交与拖拽缩放状态机
│   ├── vrc-render/                   # Slint MinimalSoftwareWindow 离屏渲染器、Win32 剪贴板与纹理缓冲
│   ├── vrc-audio/                    # 麦克风采集（cpal）、WASAPI 进程/播放设备环回（loopback）、重采样与本地神经网 VAD
│   └── vrc-speech/                   # STT / 翻译 Trait、百炼 Qwen-Audio 3.1 / LiveTranslate 3.8 / 文本 SSE 翻译客户端
├── assets/
│   ├── icon/                         # 多尺寸应用图标（app.ico，编译期嵌入 exe 与控制窗）
│   ├── openvr/                       # SteamVR vrcmutehelper.vrmanifest、actions.json 与默认手柄绑定
│   └── fonts/                        # 中/日/英回退字体
└── scripts/
    └── package-release.ps1           # Windows --release 编译与绿色 zip 打包脚本
```

## 6. 分模块设计文档导航

| 文档 | 内容范围 |
| :--- | :--- |
| [01-architecture.md](01-architecture.md) | 总体架构分层、Rust + Slint 选型依据、Cargo Workspace 依赖、核心数据流与开发指南 |
| [02-openvr-and-input.md](02-openvr-and-input.md) | `vrserver.exe` 前置检测、OpenVR 初始化、空间锚定、`actions.json` 双键位与手柄射线拖移/缩放状态机 |
| [03-slint-ui-and-render.md](03-slint-ui-and-render.md) | `.slint` 声明式界面规范、`MinimalSoftwareWindow` + `SoftwareRenderer` 离屏渲染、VR 射线注入与桌面透明悬浮窗 |
| [04-audio-and-vad.md](04-audio-and-vad.md) | 麦克风与 `VRChat.exe` WASAPI 进程级环回捕获、16kHz PCM 重采样与本地 VAD 省流策略 |
| [05-speech-and-translation.md](05-speech-and-translation.md) | `SpeechToTextProvider` / `LiveTranslateProvider` Trait 抽象、阿里云百炼接入与本地 `base_url` 迁移 |
| [06-osc-and-config.md](06-osc-and-config.md) | VRChat Chatbox OSC 协议规范、发送限流、`config.json` Schema 与异常兜底 |

## 7. 实施路线（Roadmap）与后续待办

1. **Phase 1 — Rust Workspace 与双 HUD 骨架** ✅：搭建 Cargo Workspace、Slint 离屏 `SoftwareRenderer`（系统字体支持中日粤动态渲染）、OpenVR 双窗口显隐、SteamVR `.vrmanifest` + 双独立按键与 `config.json` 原子读写。
2. **Phase 2 — 手柄射线交互与 OSC 联调** ✅：打通解析射线-平面求交（`intersect_hud_quad`）→ 独立 `32×32` 准星 Overlay → Slint 虚拟指针注入、Speak/Translate 按钮点击、双窗口拖移与四边单向调宽/调高 + 四角等比实时缩放、D3D11 `ID3D11Texture2D` + `SetOverlayTexture` 稳定上传、VRChat OSC 发送及 `--debug` 文件日志（`logs/debug.log`）。
3. **Phase 3 — Speak 语音识别闭环与桌面控制窗** ✅：
   - 接入 Windows 麦克风（`cpal` WASAPI）、`rubato` 16kHz 重采样、纯 Rust 神经网本地 VAD（`earshot` + 300ms Pre-roll / 800ms Hangover + 静音门限）与阿里云百炼 `qwen-audio-3.1-asr-flash-streaming / message` 全双工流式识别。
   - 实现 `SpeechEnd` 立即 `finish-task` 零停顿结句 + 多会话 `session_id` 隔离、`generation` 代次 0 延迟打断取消、默认开启「自动发送」与 10 秒 2 句按语言聚合防覆盖、144 字硬截断停识、Speak 顶栏实时状态灯 / 麦克风名 / 14 柱波形图。
   - 落地原生 Win32 + Slint 软渲染桌面控制窗（`模型设置` / `音频与 VAD` / `VR模式设置` / `桌面模式设置` 四标签、统一「阿里百炼配置」与引导申请 API Key 弹窗），以及基于百炼服务端实返 Token 的精准费用统计（`usage.json`，跨日/跨月自动归零），VR、桌面悬浮窗与 `--preview` 模式共享闭环。
4. **Phase 4 — Translate 监听翻译双模式闭环与 VRChat 桌面模式** ✅：
   - 接入 `VRChat.exe` WASAPI 进程级环回捕获（`ActivateAudioInterfaceAsync`，每 2 秒探测重连，失败可切换播放设备环回）与 50ms 静音泵驱动本地 VAD 结句。
   - 落地双模式热切换：**同传模式**（`qwen3.8-livetranslate-flash-realtime` 强制纯文本输出、原生 `S1/S2/S3` 多人分离、会话累计 Token 差值精准计费）与**先转文字后翻译模式**（`qwen-audio-3.1-asr-flash-streaming` 原文下方秒出 + `"译文中…"` 上方占位流式补齐，支持 `qwen-mt-flash` / `qwen-mt-lite` / `deepseek-v4.1-flash` / `qwen3.8-flash`）。
   - 支持普通话单行直显原文（排除粤语）、字幕窗顶栏「原文 / 清空 / 锁定 / 关闭」控制，以及 Speak + Translate 共享 `SharedUsageStore` 统计。
   - 补齐 **VRChat Desktop 桌面模式**（`vrserver.exe` 前置检测避免误拉起 SteamVR、Win32 分层透明置顶不抢焦点悬浮窗、锁定鼠标穿透、`RegisterHotKey` 全局快捷键与在线录制、以及 VR 空间仪表盘打开 SteamVR 绑定页）。
   - 补齐 **Speak 可编辑草稿与 VR 内置虚拟键盘**（桌面与 VR 共享 `SpeakDraftEditor` 光标处语音插入 + 行内 IME 组合 + 手动编辑翻译时机切换；VR 侧内置可折叠虚拟键盘抽屉与 Windows TSF UILess + IMM32 系统输入法候选词桥接，默认关闭自动发送并默认采用级联先转文字后翻译模式）。
5. **Phase 5 — 系统托盘与体验打磨** 🔜：补齐 Windows 系统托盘最小化常驻与右键菜单，并将字号配置接入 `config.json`。

### 后续 UI / 体验待办

- **字号配置联动**：[ui/translate_hud.slint](../ui/translate_hud.slint) 已改为说话人左置分栏并放大译文（`30px`）/ 原文（`22px`）字号；后续结合真实语音/字幕测试微调 [ui/speak_hud.slint](../ui/speak_hud.slint) 并将两窗口字号接入 `config.json` 中的 `font_size`。
- **本地模型或中转站接入**：在「自身语音转文字」卡片的预留标签页接入本地 FunASR / Faster-Whisper 或自定义兼容中转站配置。

## 8. 源码构建、调试运行与测试

```powershell
# 桌面 3D 预览模式（无需 SteamVR / 头显，同时打开桌面设置窗；Speak 窗默认开启本机首选麦克风 + 波形 + 百炼识别；快捷键 1/2/Space/O/R/Esc）
# 也可直接在桌面设置窗的「模型设置」页粘贴保存 API Key（写入 %AppData%\VRCMuteHelper\config.json）
$env:DASHSCOPE_API_KEY="sk-你的百炼Key"
cargo run --bin VRCMuteHelper -- --preview

# 正常启动（自动识别：SteamVR 已运行时进入 VR 模式；未运行 SteamVR 时不拉起 SteamVR，直接进入 VRChat 桌面模式）
cargo run --bin VRCMuteHelper

# 已运行 SteamVR 时强制以桌面模式启动（独立透明置顶悬浮窗 + 全局热键）
cargo run --bin VRCMuteHelper -- --desktop-overlay

# 开启详细调试日志（终端仅输出 INFO/WARN/ERROR，全量 DEBUG 写入 logs/debug.log）
cargo run --bin VRCMuteHelper -- --preview --debug

# 打包 Windows Release 绿色发布包（读取 Cargo.toml 版本号输出 dist/VRCMuteHelper-v<version>-win64.zip，Release 下自动隐藏命令行黑窗）
powershell -ExecutionPolicy Bypass -File scripts\package-release.ps1

# 日常离线全量测试（100% 离线 Mock，不调用百炼 API，零费用）
cargo test --workspace

# 仅在怀疑语音或翻译模块异常时手动触发的百炼真机诊断单测
cargo test -p vrc-speech -- --ignored --nocapture live_paraformer_smoke
cargo test -p vrc-speech -- --ignored --nocapture live_translate_smoke
cargo test -p vrc-speech -- --ignored --nocapture cascade_translate_smoke
```
