# VRCMuteHelper

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)

VRChat 用的悬浮窗小工具：说话转文字发头顶聊天框（顺带翻译成外语），也能把房里别人说的外语实时翻成中文字幕。**VR模式** 和 **桌面模式** 都能用，适合无言势和经常逛外语房的玩家。

- **不抢显卡**：单文件绿色运行，纯 CPU 按需渲染，平时几乎零占用，不拖低游戏帧数。
- **按需收音、省钱省流量**：关窗即停麦停流；本地自带人声检测，不说话不上传。
- **VR / 桌面自动切换**：开了 SteamVR 就是 VR 空间悬浮窗，没开直接进桌面透明置顶窗口。
- **自动检查更新**：启动后后台检测 GitHub Releases 新版本（自动读取 Windows 系统代理下载），点击控制台顶栏「有新版本」查看更新说明后可一键覆盖重启，不丢原有配置。

## 效果预览

**VR 模式**（SteamVR 悬浮窗 + 内置虚拟键盘与系统输入法）

<p align="center">
  <img src="doc/pic/vr.gif" alt="VR 模式实机效果演示" width="720" />
</p>

**桌面模式**（VRChat Desktop 透明置顶悬浮窗 + 语音/打字混输）

<p align="center">
  <img src="doc/pic/pc.gif" alt="桌面模式实机效果演示" width="720" />
</p>

## 功能详解

### 1. 说话转文字发头顶聊天框（Speak 悬浮窗）

<p align="center">
  <img src="doc/pic/speak_window.png" alt="Speak 语音转文字悬浮窗" width="720" />
</p>

- **语音 + 打字混输发 Chatbox**：默认关闭 **「自动发送」**，说完后可直接在框内点选光标修改、补字或继续在光标处插入语音，确认无误再点 **「发送到 Chatbox」**；想解放双手的话勾选 **「自动发送」** 即可说完直发。
- **VR 内置可折叠虚拟键盘（支持系统输入法）**：VR 模式下点击 Speak 底部 **「键盘」** 按钮即可展开内置虚拟键盘，直接桥接 Windows 原生中 / 日 / 韩输入法（TSF UILess 候选词条 + 翻页 + 符号层），手柄点按和坐姿实体键盘都能用。
- **顺带翻成外语**：勾选下面的 **英语 / 日语 / 韩语**（可以多选），可连同中文原文一起发出，也可勾选 **「仅发送译文到VRC」** 只把译文发到头顶聊天框。
- **连续说话不顶掉上一句**：10 秒内连说两句会自动保留前一句，译文放上面、中文放下面；自动处理 VRChat 144 字限制，顶栏实时显示字数（`0 / 144`）。

---

### 2. 听别人说话出实时字幕（Translate 悬浮窗）

<p align="center">
  <img src="doc/pic/translate_window.png" alt="Translate 实时字幕翻译悬浮窗" width="720" />
</p>

- **多人房分得清谁在说**：同传模式会给不同人标上彩色标签（`S1`、`S2`…），几个人同时聊也能看清哪句是谁说的。
- **双语对照，普通话不花翻译钱**：听到普通话会直接出原文不走翻译，省一笔翻译费，外语照常实时翻。
- **两种模式随便切**：默认使用 **先转文字后翻译模式**（更省钱，原文秒出、译文紧跟着补全）；多人外语房可一键切到 **同传模式**（带说话人区分）。

---

### 3. 模型设置与费用统计

<p align="center">
  <img src="doc/pic/llm_setting.png" alt="控制台 - 模型设置" width="700" />
</p>

- **一个 Key 搞定全部**：转文字和翻译共用同一个阿里云百炼 API Key，点按钮就能跳转官网，旁边 `?` 里自带 5 分钟申请教程。
- **模型按需选**：
  - **自身语音转文字**：可选识别模型（默认 `qwen-audio-3.1-asr-flash-streaming`）和翻译模型（默认 `deepseek-v4.1-flash`，可选 `qwen-mt-flash` 等）
  - **实时翻译他人语音**：可在 **「先转文字后翻译模式」**（默认）和 **「同传模式」**（`qwen3.8-livetranslate-flash-realtime`）之间直接切换。
- **改完直接生效**：点 **「保存并热生效」** 马上生效，不用重启软件或游戏。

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

- **面板怎么固定随便选**：默认 **相对 VRC 世界固定**（转头面板留在原地），也可以切成 **相对头显固定**（跟着视野走）；飞远了可以点 **「重新锚定到眼前」** 或直接重置窗口位置。
- **Speak 键盘与编辑设置**：可设置打开 Speak 窗口时是否 **默认展开虚拟键盘**（默认收起），并可与桌面模式共用选择手动编辑时的翻译时机（**停手自动重译** 或 **仅在发送时翻译** 省 Token）。
- **设置 SteamVR 绑键**：控制台会显示 4 个 SteamVR 按键的当前绑定，点 **「打开SteamVR绑定页面」** 就能在 VR 仪表盘里绑键，下面还能顺手打开 **「随 SteamVR 自动启动」**。

---

### 6. 桌面模式设置（VRChat Desktop）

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
3. **填 API Key**：在控制台 **「模型设置」** 粘贴阿里云百炼 API Key（没有的话点 `?` 看 5 分钟教程），点 **「保存并热生效」**。
4. **开始用**：
   - **VR 玩家**：先开 SteamVR，到 **「VR模式设置」** 绑一下开关按键。
   - **桌面玩家**：直接开就行，默认 `Alt + 1` 开关 Speak 窗口、`Alt + 2` 开关 Translate 窗口、`Alt + 3` 开关鼠标穿透。

---

## 架构设计、编译与开发文档

如果你对项目架构、模块划分、源码编译与测试感兴趣，请查阅设计文档：

- **[01. 总体架构、目录结构、Roadmap 与开发调试指南](doc/01-architecture.md)**
- [02. OpenVR 桥接、双独立键位与手柄交互设计](doc/02-openvr-and-input.md)
- [03. Slint UI 分离设计、离屏软渲染与桌面悬浮窗](doc/03-slint-ui-and-render.md)
- [04. 音频捕获与前置 VAD 管线设计](doc/04-audio-and-vad.md)
- [05. AI 语音识别、说话人分离与翻译抽象层](doc/05-speech-and-translation.md)
- [06. VRChat OSC 协议、持久化配置与异常边界](doc/06-osc-and-config.md)

---

## 许可证（License）

本项目自有代码与文档采用 **[MIT + NO CLAUDE License (`MITNC-1.0`)](LICENSE)**（`SPDX-License-Identifier: LicenseRef-MITNC-1.0`）发布。除明确排除的 Anthropic, PBC 及其关联方与相关自动化系统外，其他用户可按类似 MIT 的条款自由使用、修改和分发。

> 注：`MITNC-1.0` 仅适用于本项目自有内容，不影响各第三方依赖原有的开源/免版税许可证。

### 第三方组件署名

本项目的桌面/VR 界面基于 [Slint](https://slint.dev) 构建，并依据 **Slint Royalty-free Desktop, Mobile, and Web Applications License v2.0** 分发：

<p>
  <a href="https://slint.dev">
    <img src="https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png" alt="Made with Slint" width="200" />
  </a>
</p>
