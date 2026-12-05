# VRCMuteHelper

基于 **Rust + [Slint](https://docs.rs/slint) + OpenVR** 的 VRChat 轻量级语音辅助 Overlay 工具。采用“UI 归 UI（`.slint` 声明式界面）、逻辑归逻辑（Rust Cargo Workspace）”的分层架构，并通过 Slint 的纯 CPU 离屏渲染（[SoftwareRenderer](https://docs.rs/i-slint-renderer-software)）向 SteamVR 提交纹理，最大程度避免与 VRChat 争抢显卡资源。

## 核心功能

- **Speak 窗口（我说 → 字幕发往 VRC）**：平时常关、零采集；通过独立 SteamVR 按键唤出后才启动麦克风采集与中/英文语音转文字，识别结果先进入预览窗，经手柄射线点击“发送”后通过 [VRChat OSC](https://docs.vrchat.com/docs/osc-overview) 发往 Chatbox，不做翻译。
- **Translate 窗口（别人说 → 说话人分离 + 实时翻译）**：通过另一套独立 SteamVR 按键开关；捕获 `VRChat.exe` 进程音频并前置本地静音检测（VAD），针对日语、粤语等非中文语言进行实时说话人分离与中文翻译展示。
- **双 HUD 自由布局与记忆**：两窗口均绑定于头显相对坐标系（HUD 模式），支持手柄射线点击按钮、直接拖拽移动与拉边缩放，同时在桌面托盘设置窗提供滑块兜底微调，调整后自动持久化保存。
- **云端优先、本地可无缝切换**：AI 语音与翻译后端以 Rust Trait 彻底解耦；前期接入云端 API（如阿里云百炼），后期自建本地推理服务时仅改 `base_url` 与 Provider 配置即可切换。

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
│   ├── vrc-app/                      # 程序入口、tokio 运行时、系统托盘与桌面设置宿主
│   ├── vrc-core/                     # 配置模型、事件通道、OSC 客户端与日志
│   ├── vrc-openvr/                   # OpenVR Overlay/Input 封装、射线求交与拖拽缩放状态机
│   ├── vrc-render/                   # Slint MinimalSoftwareWindow 离屏渲染器与纹理上传
│   ├── vrc-audio/                    # 麦克风采集、WASAPI 进程环回、重采样与本地 VAD
│   └── vrc-speech/                   # STT / 翻译 Trait、百炼实时流与 OpenAI 兼容适配器
└── assets/
    ├── openvr/                       # SteamVR vrcmutehelper.vrmanifest、actions.json 与默认手柄绑定
    └── fonts/                        # 中/日/英回退字体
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
3. **Phase 3 — Speak 语音识别闭环** 🔜：接入麦克风、本地 VAD 与云端流式 STT（`paraformer-realtime-v2`），实现唤起即听、确认发送、关闭即停。
4. **Phase 4 — Translate 监听翻译与设置窗**：接入 `VRChat.exe` 进程环回捕获、百炼实时说话人分离与翻译（`qwen3.5-livetranslate-flash-realtime`），并补全 Slint 桌面托盘设置界面。

## 调试运行方式

```powershell
# 桌面 3D 预览模式（无需 SteamVR / 头显，支持左键点击、右键拖移与拉边缩放、滚轮调远近；快捷键 1/2/Space/O/R/Esc）
cargo run --bin vrc-app -- --preview

# VR 演示模式（双窗口默认显示示例内容，便于在 SteamVR 中测试交互）
cargo run --bin vrc-app -- --demo

# 开启详细调试日志（终端仅输出 INFO/WARN/ERROR，全量 DEBUG 写入 logs/debug.log）
cargo run --bin vrc-app -- --demo --debug
```

## 后续打磨待办（UI / 体验）

- **字号配置联动**：[ui/translate_hud.slint](ui/translate_hud.slint) 已改为说话人左置分栏并放大译文（`30px`）/ 原文（`22px`）字号；后续结合真实语音/字幕测试微调 [ui/speak_hud.slint](ui/speak_hud.slint) 并将两窗口字号接入 `config.json` 中的 `font_size`。
