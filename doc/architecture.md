# VRCMuteHelper 架构概览

> 本文档仅记录高层架构、模块边界、核心数据流与开发入口。具体实现细节、配置字段、协议规范、状态机与参数默认值均以各 crate 源码及 Rustdoc（`cargo doc --workspace --no-deps --open`）为唯一事实来源。

---

## 1. 设计目标与核心约束

- **双运行模式无缝适配**：面向 Windows 平台，同时支持 **SteamVR Overlay（VR 模式）** 与 **桌面透明置顶悬浮窗（Desktop 模式）**；未运行 SteamVR 时直接进入桌面模式，不误拉起 SteamVR。
- **UI 与逻辑彻底解耦**：声明式界面集中在 `ui/*.slint`，Rust 侧仅通过强类型属性与回调交互；全部窗口统一走单进程纯 CPU Slint 软渲染与按需脏区重绘，空闲时近零开销、不与游戏争抢 GPU 显存。
- **`unsafe` 单点隔离**：全仓所有 Win32 / COM / WASAPI / D3D11 / TSF / IMM32 / OpenVR FFI 边界严格收敛于 `vrc-platform`，其余业务 crate 禁用手写 `unsafe`。
- **双通道隔离与后端解耦**：Speak（我方语音发 Chatbox）与 Translate（他人语音出字幕）拥有独立的采集生命周期、会话控制与窗口位姿；语音识别与翻译能力抽象在 Trait 之后，支持多服务商扩展。

---

## 2. Workspace 分层与单向依赖

```text
                         ┌────────────┐
                         │  vrc-app   │  组合根：模式分派、会话编排、桌面宿主、更新器
                         └─────┬──────┘
        ┌──────────┬───────────┼──────────┬──────────┐
        ▼          ▼           ▼          ▼          │
   vrc-openvr  vrc-render  vrc-audio  vrc-speech     │
        └──────────┴─────┬─────┴──────────┴──────────┘
                         ├──────────────────────────┐
                         ▼                          ▼
               ┌───────────────────┐      ┌────────────────────┐
               │     vrc-core      │      │    vrc-platform    │
               │ 纯安全共享领域核心  │      │ 唯一 unsafe/FFI 边界│
               └───────────────────┘      └────────────────────┘
```

| Crate / 目录 | 职责边界 | 主要内部依赖 |
| :--- | :--- | :--- |
| `crates/vrc-platform` | 全仓唯一 `unsafe` 边界，按 feature 提供进程查询、剪贴板、系统代理、WASAPI、OpenVR/D3D11、Win32 UI/IME 安全封装 | 无 |
| `crates/vrc-core` | 无平台 FFI / UI 依赖的纯安全共享核心：配置持久化、服务商与模型注册表、Token 用量账本、全局热键模型、Markdown 解析、VRChat OSC 客户端与日志 | 无 |
| `crates/vrc-openvr` | SteamVR 接入与 VR 交互：前置进程探测、Overlay/动作清单管理、手柄射线求交与拖拽/缩放状态机 | `vrc-core`、`vrc-platform` (`openvr`) |
| `crates/vrc-render` | Slint 单进程统一软渲染平台，编译期绑定 `ui/*.slint`，托管 HUD 与设置窗离屏缓冲并提供离线 UI 预览工具 | `vrc-core`、`vrc-platform` (`clipboard`) |
| `crates/vrc-audio` | 音频采集与前端管线：麦克风与进程/设备环回采集、单声道重采样、电平计量与本地轻量神经网络 VAD 门控 | `vrc-core`、`vrc-platform` (`process`, `wasapi`) |
| `crates/vrc-speech` | 语音识别与翻译抽象层：STT / 同传 / 文本翻译 Trait、多协议适配器、代理路由、服务商连通性探测，以及本地离线推理网关与本地引擎/模型管理 | `vrc-core`、`vrc-platform` (`process`, `proxy`) |
| `crates/vrc-app` | 可执行程序入口与编排层：VR / 桌面悬浮窗 / 3D 预览三宿主、Speak 与 Translate 会话控制器、草稿与 VR 输入法桥接、原生控制窗与更新器 | 全部上述 crate |
| `ui/` · `assets/` · `scripts/` | 声明式 `.slint` 界面、OpenVR 清单/默认绑定/应用图标、以及 Windows Release 打包与开源许可生成脚本 | — |

---

## 3. 核心数据流（概念级）

### 启动与宿主分派

1. 读取配置、初始化日志、全局 Slint 软渲染平台、共享 Tokio 运行时与 Token 用量账本。
2. 依据启动参数与 SteamVR 运行状态，将同一套 HUD 宿主、桌面控制台与音视频控制器交给 **VR 模式**、**桌面悬浮窗模式** 或 **无头显 3D 预览模式** 驱动；退出时统一刷盘并并行关闭双会话。

### Speak 通道（我方语音 → VRChat Chatbox）

1. 打开 Speak 窗口后按需启动独立麦克风采集线程，经重采样与本地 VAD 门控（静音不上传）产生语音段事件与波形电平。
2. 检测到人声时懒建立语音识别连接，实时流式更新草稿区；支持手动编辑/光标处插入语音（桌面直用系统输入法，VR 经虚拟键盘桥接系统输入法）或自动发送。
3. 发送前按所选目标语种并发补齐译文，经共享头顶气泡池（Speak 优先抢占并按语种聚块）限流后，通过 UDP OSC 发往 VRChat Chatbox；清空或关闭窗口时以代次隔离立即取消旧流并释放麦克风。

### Translate 通道（他人语音 → 实时字幕）

1. 打开 Translate 窗口后按需启动独立环回采集线程（默认仅捕获目标进程树音频，显式切换时才采集播放设备混音），经重采样与本地 VAD 门控输出语音段。
2. 会话按配置运行于 **同传流式模式** 或 **先识别后翻译级联模式**，结合代次/会话隔离防止迟到事件污染新字幕，实时更新双语字幕列表并记录用量；开启同步时，定稿译文静默送入共享头顶气泡池（在 Speak 未抢占期间逐条显示）。
3. 关闭窗口时立即停止环回采集并收尾连接。

### 渲染与交互闭环

- 状态变更仅标记脏区并由 Slint 软渲染器按需光栅化为预乘 RGBA 缓冲。
- **VR 模式**：经轻量 D3D11 纹理提交至 OpenVR Overlay；手柄射线求交驱动独立光标 Overlay 与 Slint 指针/滚轮事件，并统一协调点击、拖拽与缩放。
- **桌面模式**：通过 Win32 分层窗口合成透明置顶不抢焦点的悬浮窗，结合全局热键与鼠标穿透切换，布局与 VR 3D 位姿独立持久化。

---

## 4. 关键架构决策

- **单进程纯 CPU 软渲染**：规避 Slint 全局平台单例冲突，同时彻底避免与 VRChat 争抢 GPU 与显存。
- **集中式 `vrc-platform` 边界**：强制业务 crate 禁止手写 `unsafe`，将系统 ABI 与内存安全审计范围收敛到单一 crate。
- **OpenVR 动态加载 + 前置进程探测**：通过动态加载 `openvr_api.dll` 免除 CMake/LLVM 构建依赖；先检查 `vrserver.exe` 再决定是否初始化 OpenVR，避免桌面玩家误启动 SteamVR。
- **严格不扩权的进程环回**：进程环回失败时持续重试目标进程而不自动降级为整机混音，避免误将音乐或语音软件送入翻译并产生额外费用。
- **本地前置 VAD 与按需连接**：使用纯 Rust 轻量神经网络在本地完成人声门控与预缓冲，关闭窗口即释放设备、静音期不维持无效云端推流。

---

## 5. 构建、调试与验证入口

```powershell
# 正常启动（检测到 SteamVR 进 VR 模式，否则进桌面模式）
cargo run --bin VRCMuteHelper

# 无头显 3D 预览模式 / 强制桌面悬浮窗模式 / 开启调试日志
cargo run --bin VRCMuteHelper -- --preview
cargo run --bin VRCMuteHelper -- --desktop-overlay
cargo run --bin VRCMuteHelper -- --preview --debug

# 离线全量测试、编译检查与源码文档生成
cargo test --workspace
cargo check --workspace --all-targets --all-features
cargo doc --workspace --no-deps

# 离线渲染 UI 截图预览（输出至 target/ui-preview/）
cargo run -p vrc-render --example ui_preview -- --list

# 打包 Windows Release 发布包
powershell -ExecutionPolicy Bypass -File scripts\package-release.ps1
```
