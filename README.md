# VRCMuteHelper

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)

VRChat 用的悬浮窗小工具：说话转文字发头顶聊天框（顺带翻译成外语），也能把房里别人说的外语实时翻成中文字幕。**VR模式** 和 **桌面模式** 都能用，适合无言势和经常逛外语房的玩家。

- **极度轻量**：单文件绿色运行，纯 CPU 按需渲染，平时几乎零占用，不拖低游戏帧数。
- **VR / 桌面自动切换**：开了 SteamVR 就是 VR 空间悬浮窗，没开直接进桌面透明置顶窗口。

## 功能展示

### 1. 自己的语音转文字通过 OSC 发送到 VRC 气泡

实时将你的语音转为文字（支持附带翻译为英 / 日 / 韩译文），通过 OSC 发送到 VRChat 头顶聊天框；支持说完即发，也支持语音与打字混输修改后再发。

VR 模式自带内置虚拟键盘能直接调用**系统输入法**，如微软拼音，日语输入法等。

**VR 模式**

<p align="center">
  <img src="doc/pic/vr.gif" alt="VR 模式实机效果演示" width="720" />
</p>

**桌面模式**

<p align="center">
  <img src="doc/pic/pc.gif" alt="桌面模式实机效果演示" width="720" />
</p>

### 2. 听别人说话出实时字幕

实时捕获 VRChat 房间内其他玩家的语音，输出双语对照字幕并支持多人说话人区分（VR / 桌面模式通用）：

<p align="center">
  <img src="doc/pic/translate_window.png" alt="Translate 实时字幕翻译悬浮窗" width="720" />
</p>

## 功能详解

### 1. 说话转文字发头顶聊天框（Speak 悬浮窗）

<p align="center">
  <img src="doc/pic/speak_window.png" alt="Speak 语音转文字悬浮窗" width="720" />
</p>

- **语音 + 打字混输发 Chatbox**：默认关闭 **「自动发送」**，说完后可直接在框内点选光标修改、补字或继续在光标处插入语音，确认无误再点 **「发送到 Chatbox」**；想解放双手的话勾选 **「自动发送」** 即可说完直发。
- **VR 内置可折叠虚拟键盘（支持系统输入法）**：VR 模式下点击 Speak 底部 **「键盘」** 按钮即可展开内置虚拟键盘，直接桥接 Windows 原生中 / 日 / 韩输入法（TSF UILess 候选词条 + 翻页 + 符号层），手柄点按和坐姿实体键盘都能用。
- **顺带翻成外语**：勾选下面的 **英语 / 日语 / 韩语**（可以多选），上方会实时预览译文，可连同中文原文一起发出，也可勾选 **「仅发送译文到VRC」** 只把译文发到头顶聊天框。
---

### 2. 听别人说话出实时字幕（Translate 悬浮窗）

<p align="center">
  <img src="doc/pic/translate_window_cascade.png" alt="Translate 实时字幕翻译悬浮窗（先转文字后翻译模式）" width="720" />
</p>

- **多人房分得清谁在说**：同传模式会给不同人标上彩色标签（`S1`、`S2`…），几个人同时聊也能看清哪句是谁说的。
- **两种模式随便切**：支持 **先转文字后翻译模式**（更省钱，原文秒出、译文紧跟着补全）和 **同传模式**（同时出原文和翻译，支持说话人区分）

---

### 3. 模型设置

<p align="center">
  <img src="doc/pic/llm_setting.png" alt="控制台 - 模型设置" width="700" />
</p>

<p align="center">
  <img src="doc/pic/model_manager.png" alt="控制台 - 服务商与模型管理" width="700" />
</p>

<p align="center">
  <img src="doc/pic/local_models.png" alt="控制台 - 本地离线模型管理" width="700" />
</p>

- **阿里百炼开箱即用，也支持多服务商扩展**：首次粘贴阿里云百炼 API Key 点 **「立即启用」** 即可一键开启全部推荐模型，也可点 **「管理服务商」** 接入 OpenAI 兼容中转站、DeepSeek、Groq、Deepgram 或自定义服务商，并支持一键测试连接与拉取模型列表（百炼与 DeepSeek 官方直连，其他海外/中转服务商自动走系统代理）。
- **本地离线模型（零费用 · 免 API Key）**：在 **「管理服务商」→「本地模型」** 中可按需一键下载本地推理引擎与模型权重（默认优先魔搭社区国内直连，也可切换 Hugging Face / GitHub），涵盖本地语音识别（`SenseVoice Small` / `Fun-ASR-Nano` / `Qwen3-ASR 1.7B`）与本地翻译（`Qwen3 1.7B`）；翻译引擎支持 **纯 CPU（不抢 VRChat 显存）** 或 **Vulkan GPU 加速**，且在关闭悬浮窗空闲后自动释放内存与显存。
- **模型按需自由搭配**：
  - **自身语音转文字**：可分别选择语音识别模型（默认 `qwen-audio-3.1-asr-flash-streaming`）和翻译模型（默认 `deepseek-v4.1-flash`，可选 `qwen-mt-flash` 或其他服务商模型）。
  - **实时翻译他人语音**：可在 **「同传模式」**（`qwen3.8-livetranslate-flash-realtime`）和 **「先转文字后翻译模式」**（分别选择识别与翻译模型）之间直接切换。
- **用量统计与自动热生效**：顶部实时统计本次 / 今日 / 本月 Token 用量与百炼费用（点 **「详情」** 可查看各模型明细，支持清零）；切换任意模型或翻译模式后**自动保存并热生效**，不用重启软件或游戏。

---

### 4. 音频源与本地 VAD 省流

<p align="center">
  <img src="doc/pic/audio_setting.png" alt="控制台 - 音频与 VAD" width="700" />
</p>

- **麦克风随时切**：点列表就能换麦克风，关掉 Speak 窗口后自动释放麦克风，系统录音灯会直接熄灭。
- **进程环回 & 自动重连**：Translate 推荐用 **「进程环回」**（默认抓 `VRChat.exe`），不串音乐和 Discord；游戏还没开或者重启了会自动每 2 秒重连，也能切回 **「播放设备环回」**。
- **本地人声检测（VAD）**：纯 CPU 跑轻量神经网络，默认开启，不说话就不上传音频，省钱也防杂音误识别。觉得不太合环境可以微调三个参数：
  - **VAD 灵敏度**：太容易误触发就调低，说话不容易触发就调高；
  - **停顿静音阈值**：说完停顿多久算这一句结束；
  - **句首预缓冲**：多留一点开口前的声音，防止吞掉第一个字。

---

### 5. VR 模式设置（SteamVR）

<p align="center">
  <img src="doc/pic/vr_setting.png" alt="控制台 - VR模式设置" width="700" />
</p>

- **面板怎么固定随便选**：默认 **相对 VRC 世界固定**（转头面板留在原地），也可以切成 **相对头显固定**（跟着视野走）；飞远了可以点 **「重新锚定到眼前」**，或单独点 **「重置 Speak 窗口」** / **「重置 Translate 窗口」**。
- **Speak 键盘与编辑设置**：可设置打开 Speak 窗口时是否 **默认展开虚拟键盘**，并可与桌面模式共用选择手动编辑时的翻译时机（**停手自动重译（实时预览）** 或 **仅在发送时翻译（省 Token）**）。
- **绑键与启动设置**：控制台会显示 4 个 SteamVR 按键的当前绑定，点 **「打开SteamVR绑定页面」** 就能在 VR 仪表盘里绑键；下方还能开启 **「随 SteamVR 自动启动」** 以及 **「启动时自动打开 Speak 窗口和 Translate 窗口」**。

---

### 6. 桌面模式设置

<p align="center">
  <img src="doc/pic/desktop_setting.png" alt="控制台 - 桌面模式设置" width="700" />
</p>

- **置顶半透明，不抢游戏焦点**：没开 SteamVR 时自动进桌面模式，悬浮窗浮在 VRChat 上面，操作时不会打断游戏键鼠（单屏建议 VRChat 用无边框窗口化或窗口化，双屏直接拖副屏就行）。
- **锁定就能鼠标穿透**：点悬浮窗的 **「锁定」** 或按穿透快捷键后，鼠标直接穿过去点游戏，转视角、点菜单完全不受影响。
- **全局快捷键自己录**：在游戏画面里直接生效，默认按键：
  - `Alt + 1`：开关 Speak 窗口（语音转文字）
  - `Alt + 2`：开关 Translate 窗口（实时翻译）
  - `Alt + 3`：开关鼠标穿透（锁定 / 解锁）
  - 点 **「录制按键」** 可以改成自己顺手的组合键（`F1`–`F12` 支持单键）。
- **透明度和位置独立保存**：可以开关 **「窗口始终置顶」**、调不透明度；未锁定时按住空白处或右键拖位置、拖边缘改大小，桌面位置和 VR 里的 3D 位置互不干扰。

---

## 快速上手

1. **下载运行**：去 Releases 下压缩包解压，直接双击 `VRCMuteHelper.exe`。
2. **游戏里开 OSC**：VRChat 轮盘菜单 → `Options` → `OSC` → 打开 `Enabled`（用来收 Speak 发出的头顶文字）。
3. **填 API Key**：在控制台 **「模型设置」** 粘贴阿里云百炼 API Key（没有的话点 **「教程 ?」** 看 5 分钟教程），点 **「立即启用」**；如需接入中转站或其他服务商，点 **「管理服务商」** 添加即可。
4. **开始用**：
   - **VR 玩家**：先开 SteamVR，到 **「VR模式设置」** 绑一下开关按键。
   - **桌面玩家**：直接开就行，默认 `Alt + 1` 开关 Speak 窗口、`Alt + 2` 开关 Translate 窗口、`Alt + 3` 开关鼠标穿透。

---

## 架构设计、编译与开发文档

如果你对项目架构、模块分层、源码编译与测试感兴趣，请查阅 **[架构概览与开发入口](doc/architecture.md)**（具体实现细节以各 crate 源码及 Rustdoc 为准）。

---

## 许可证（License）

本项目自有代码与文档采用 **[MIT + NO CLAUDE License (`MITNC-1.0`)](LICENSE)**（`SPDX-License-Identifier: LicenseRef-MITNC-1.0`）发布。除明确排除的 Anthropic, PBC 及其关联方与相关自动化系统外，其他用户可按类似 MIT 的条款自由使用、修改和分发。

> 注：`MITNC-1.0` 仅适用于本项目自有内容，不影响各第三方依赖原有的开源/免版税许可证。

### 第三方组件署名

#### 界面框架（Slint）

本项目的桌面/VR 界面基于 [Slint](https://slint.dev) 构建，并依据 **Slint Royalty-free Desktop, Mobile, and Web Applications License v2.0** 分发：

<p>
  <a href="https://slint.dev">
    <img src="https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png" alt="Made with Slint" width="200" />
  </a>
</p>

#### 可选本地推理引擎与模型（按需下载）

本项目的本地离线语音识别与翻译功能所调用的推理引擎与模型权重均由用户端按需从公开源下载，**不包含在本项目发行包内**；其版权与使用条款均归各自上游项目所有，不受本项目 `MITNC-1.0` 限制：

| 组件 | 归属 / 来源 | 许可证 |
| :--- | :--- | :--- |
| **[llama.cpp](https://github.com/ggml-org/llama.cpp)** | ggml-org | MIT License |
| **[sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx)** | k2-fsa | Apache License 2.0 |
| **[SenseVoiceSmall](https://github.com/FunAudioLLM/SenseVoice)** | SenseVoiceSmall by FunAudioLLM / FunASR, Alibaba Group | FunASR Model License v1.1 |
| **[Fun-ASR-Nano](https://github.com/FunAudioLLM/Fun-ASR)** | FunAudioLLM / FunASR, Alibaba Group（含 Qwen3-0.6B） | Apache License 2.0 |
| **[Qwen3-ASR-1.7B](https://github.com/QwenLM/Qwen3-ASR)** | Qwen, Alibaba Group | Apache License 2.0 |
| **[Qwen3-1.7B](https://huggingface.co/Qwen/Qwen3-1.7B)** | Qwen, Alibaba Group（GGUF 量化由 [Unsloth](https://huggingface.co/unsloth/Qwen3-1.7B-GGUF) 提供） | Apache License 2.0 |
