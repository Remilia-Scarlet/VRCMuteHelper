# VRCMuteHelper

基于 **Rust + [Slint](https://docs.rs/slint) + OpenVR** 的 VRChat 轻量级语音辅助 Overlay 工具。采用“UI 归 UI（`.slint` 声明式界面）、逻辑归逻辑（Rust Cargo Workspace）”的分层架构，并通过 Slint 的纯 CPU 离屏渲染（[SoftwareRenderer](https://docs.rs/i-slint-renderer-software)）向 SteamVR 提交纹理，最大程度避免与 VRChat 争抢显卡资源。

## 核心功能

- **Speak 窗口（我说 → 字幕发往 VRC）**：平时常关、零采集；通过独立 SteamVR 按键唤出后才启动麦克风采集与中/英文语音转文字。默认开启**自动发送**（本地 VAD 静音结束立即触发云端 `finish-task` 结句并上屏），也可取消勾选改为手动点击「发送到 Chatbox」；自动与手动发送共享 **10 秒两句防覆盖拼接**（`prev\ncurr`，超 144 字则单发新句）及 144 字硬截断保护，通过 [VRChat OSC](https://docs.vrchat.com/docs/osc-overview) 直发上屏，不做翻译。
- **Translate 窗口（别人说 → 说话人分离 + 实时翻译）**：通过另一套独立 SteamVR 按键开关；捕获 `VRChat.exe` 进程音频（支持回退播放设备环回）并前置本地静音检测（VAD），支持**同传模式**（`qwen3.8-livetranslate-flash-realtime`，原生 `S1/S2/S3` 说话人分离）与**先转文字后翻译模式**（`qwen-audio-3.1-asr-flash-streaming` 原文秒出 + `qwen-mt-flash` / `deepseek-v4.1-flash` 等流式补齐译文），普通话自动单行直显原文、粤语及外语实时翻译。
- **双 HUD 自由布局与桌面控制台**：支持 **相对 VRC 世界固定（默认）** 与 **相对头显画面固定** 两种锚定方式（世界模式下剔除头显翻滚角 Roll、保留水平与俯仰，每次打开或重置自动锚定到眼前），支持手柄射线点击按钮、直接拖拽移动与拉边缩放；配套原生 Win32 + Slint 软渲染桌面控制窗（`模型设置` / `音频与 VAD` / `通用设置` 三标签），统一「阿里百炼配置」API Key、实时 Token 费用统计、实时读取 SteamVR 按键绑定/一键打开绑定页与教程，以及「随 SteamVR 自动启动」开关。
- **云端优先、本地可无缝切换**：AI 语音与翻译后端以 Rust Trait 彻底解耦；当前 Speak 通道内置阿里云百炼 `qwen-audio-3.1-asr-flash-streaming / message`，并在「自身语音转文字」卡片预留「本地模型或中转站（待实现）」切换入口。

## 项目目录结构

```text
VRCMuteHelper/
├── README.md                         # 项目总览与文档导航
├── doc/                              # 分模块设计文档
│   ├── 01-architecture.md            # 总体架构、Rust + Slint 技术选型与 Workspace 分层
│   ├── 02-openvr-and-input.md        # OpenVR FFI 桥接、actions.json 双键位与手柄拖拽缩放算法
│   ├── 03-slint-ui-and-render.md     # Slint UI/逻辑分离、离屏软渲染管线与 VR 射线事件注入
│   ├── 04-audio-and-vad.md           # 麦克风采集、WASAPI VRChat.exe 进程环回与前置 VAD
│   ├── 05-speech-and-translation.md  # Provider Trait 抽象、百炼实时接口与本地 BaseUrl 迁移
│   └── 06-osc-and-config.md          # VRChat OSC 协议、config.json 规范与异常边界
├── ui/                               # 纯 Slint 声明式界面目录（speak_hud / translate_hud / settings）
├── crates/                           # Rust Cargo Workspace 各业务模块（逻辑归逻辑）
│   ├── vrc-app/                      # 程序入口、tokio 运行时、Speak / Translate 会话编排、3D 预览与原生 Win32 桌面设置宿主
│   ├── vrc-core/                     # 配置模型、共享 Token 计费统计（usage.json）、事件通道、OSC 客户端与日志
│   ├── vrc-openvr/                   # OpenVR 动态加载、Overlay/Input 封装、射线求交与拖拽缩放状态机
│   ├── vrc-render/                   # Slint MinimalSoftwareWindow 离屏渲染器、Win32 剪贴板与纹理缓冲
│   ├── vrc-audio/                    # 麦克风采集（cpal）、WASAPI 进程/播放设备环回（loopback）、重采样与本地神经网 VAD
│   └── vrc-speech/                   # STT / 翻译 Trait、百炼 Qwen-Audio 3.1 / LiveTranslate 3.8 / 文本 SSE 翻译客户端
├── assets/
│   ├── openvr/                       # SteamVR vrcmutehelper.vrmanifest、actions.json 与默认手柄绑定
│   └── fonts/                        # 中/日/英回退字体
└── scripts/
    └── package-release.ps1           # Windows --release 编译与绿色 zip 打包脚本
```

## 分模块设计文档导航

| 文档 | 内容范围 |
| :--- | :--- |
| [01-architecture.md](doc/01-architecture.md) | 总体架构分层、Rust + Slint 选型依据、Cargo Workspace 依赖与核心数据流 |
| [02-openvr-and-input.md](doc/02-openvr-and-input.md) | OpenVR 初始化、HMD 相对变换、`actions.json` 双键位与手柄射线拖移/缩放状态机 |
| [03-slint-ui-and-render.md](doc/03-slint-ui-and-render.md) | `.slint` 声明式界面规范、`MinimalSoftwareWindow` + `SoftwareRenderer` 离屏渲染与射线事件注入 |
| [04-audio-and-vad.md](doc/04-audio-and-vad.md) | 麦克风与 `VRChat.exe` WASAPI 进程级环回捕获、16kHz PCM 重采样与本地 VAD 省流策略 |
| [05-speech-and-translation.md](doc/05-speech-and-translation.md) | `SpeechToTextProvider` / `LiveTranslateProvider` Trait 抽象、阿里云百炼接入与本地 `base_url` 迁移 |
| [06-osc-and-config.md](doc/06-osc-and-config.md) | VRChat Chatbox OSC 协议规范、发送限流、`config.json` Schema 与异常兜底 |

## 实施路线（Roadmap）

1. **Phase 1 — Rust Workspace 与双 HUD 骨架** ✅：搭建 Cargo Workspace、Slint 离屏 `SoftwareRenderer`（系统字体支持中日粤动态渲染）、OpenVR 双窗口显隐、SteamVR `.vrmanifest` + 双独立按键与 `config.json` 原子读写。
2. **Phase 2 — 手柄射线交互与 OSC 联调** ✅：打通解析射线-平面求交（`intersect_hud_quad`）→ 独立 `32×32` 准星 Overlay → Slint 虚拟指针注入、Speak/Translate 按钮点击、双窗口拖移与四边单向调宽/调高 + 四角等比实时缩放、D3D11 `ID3D11Texture2D` + `SetOverlayTexture` 稳定上传、VRChat OSC 发送及 `--debug` 文件日志（`logs/debug.log`）。
3. **Phase 3 — Speak 语音识别闭环与桌面控制窗** ✅：
   - 接入 Windows 麦克风（`cpal` WASAPI）、`rubato` 16kHz 重采样、纯 Rust 神经网本地 VAD（`earshot` + 300ms Pre-roll / 800ms Hangover + 静音门限）与阿里云百炼 `qwen-audio-3.1-asr-flash-streaming / message` 全双工流式识别。
   - 实现 `SpeechEnd` 立即 `finish-task` 零停顿结句 + 多会话 `session_id` 隔离、`generation` 代次 0 延迟打断取消、默认开启「自动发送」与 10 秒 2 句防覆盖拼接（`prev\ncurr`）、144 字硬截断停识、Speak 顶栏实时状态灯 / 麦克风名 / 14 柱波形图。
   - 落地原生 Win32 + Slint 软渲染桌面控制窗（`模型设置` / `音频与 VAD` / `通用设置` 三标签、统一「阿里百炼配置」与引导申请 API Key 弹窗），以及基于百炼服务端实返 Token 的精准费用统计（`usage.json`，跨日/跨月自动归零），VR 与 `--preview` 双模式共享闭环。
4. **Phase 4 — Translate 监听翻译双模式闭环** ✅：
   - 接入 `VRChat.exe` WASAPI 进程级环回捕获（`ActivateAudioInterfaceAsync`，每 2 秒探测重连，失败可切换播放设备环回）与 50ms 静音泵驱动本地 VAD 结句。
   - 落地双模式热切换：**同传模式**（`qwen3.8-livetranslate-flash-realtime` 强制纯文本输出、原生 `S1/S2/S3` 多人分离、会话累计 Token 差值精准计费）与**先转文字后翻译模式**（`qwen-audio-3.1-asr-flash-streaming` 原文下方秒出 + `"译文中…"` 上方占位流式补齐，支持 `qwen-mt-flash` / `qwen-mt-lite` / `deepseek-v4.1-flash` / `qwen3.8-flash`）。
   - 支持普通话单行直显原文（排除粤语）、VR 字幕窗顶栏「原文 / 清空 / 锁定 / 关闭」控制，以及 Speak + Translate 共享 `SharedUsageStore` 统计。
5. **Phase 5 — 系统托盘与体验打磨** 🔜：补齐 Windows 系统托盘最小化常驻与右键菜单，并将字号配置接入 `config.json`。

## 调试运行方式

```powershell
# 桌面 3D 预览模式（无需 SteamVR / 头显，同时打开桌面设置窗；Speak 窗默认开启本机首选麦克风 + 波形 + 百炼识别；快捷键 1/2/Space/O/R/Esc）
# 也可直接在桌面设置窗的「模型设置」页粘贴保存 API Key（写入 %AppData%\VRCMuteHelper\config.json）
$env:DASHSCOPE_API_KEY="sk-你的百炼Key"
cargo run --bin VRCMuteHelper -- --preview

# 正常 VR 模式（连接 SteamVR + 同步打开桌面设置窗，按手柄绑定键唤出 HUD 后启动麦克风采集）
cargo run --bin VRCMuteHelper

# 开启详细调试日志（终端仅输出 INFO/WARN/ERROR，全量 DEBUG 写入 logs/debug.log）
cargo run --bin VRCMuteHelper -- --preview --debug

# 打包 Windows Release 绿色发布包（输出 dist/VRCMuteHelper-v0.1.0-win64.zip，Release 下自动隐藏命令行黑窗）
powershell -ExecutionPolicy Bypass -File scripts\package-release.ps1

# 日常离线全量测试（100% 离线 Mock，不调用百炼 API，零费用）
cargo test --workspace

# 仅在怀疑语音或翻译模块异常时手动触发的百炼真机诊断单测
cargo test -p vrc-speech -- --ignored --nocapture live_paraformer_smoke
cargo test -p vrc-speech -- --ignored --nocapture live_translate_smoke
cargo test -p vrc-speech -- --ignored --nocapture cascade_translate_smoke
```

## 后续打磨待办（UI / 体验）

- **字号配置联动**：[ui/translate_hud.slint](ui/translate_hud.slint) 已改为说话人左置分栏并放大译文（`30px`）/ 原文（`22px`）字号；后续结合真实语音/字幕测试微调 [ui/speak_hud.slint](ui/speak_hud.slint) 并将两窗口字号接入 `config.json` 中的 `font_size`。
