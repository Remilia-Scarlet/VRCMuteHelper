# 03. Slint UI 分离设计与离屏软渲染管线

## 1. UI 与逻辑彻底解耦

所有界面文件统一存放在根目录 `ui/` 下，由 `vrc-render/build.rs` 通过 `slint-build` 在编译期生成强类型 Rust 组件代码：

- `ui/theme.slint`：全局暗色半透明主题变量（背景色、边框色、说话人色板、状态灯色板、字号与圆角）。
- `ui/speak_hud.slint`：Speak 预览发送窗口：
  - 顶栏：4 态状态灯（`0` 灰待命 / `1` 绿识别中 / `2` 琥珀字数已满 / `3` 红连接中或异常）、`状态 · 麦克风名`（过长省略）、14 柱实时音频波形（窗口宽 ≥ 540px 时显示）、`字数 / 144` 计数（触及上限变红）、「锁定」与「设置」按钮（VR 模式下在眼前弹出/收起 VR 设置面板，且锁定仅固定位姿不阻塞输入编辑；桌面模式下锁定切换鼠标穿透，点击设置将控制台唤至前台）；
  - 中部：流式识别预览 / 可编辑草稿区（手动模式下开启译文预览与原文编辑双分区，支持光标处实时语音插入、行内 IME 预编辑高亮与「仅发送译文到VRC」开关）；
  - 底栏：「发送到 Chatbox」（`horizontal-stretch: 1.4`）、「自动发送」勾选开关（默认不勾选）、`翻译：英语 / 日语 / 韩语` 多语种开关、VR 模式专属 **「键盘 / 收起键盘」** 抽屉按钮、「清空」与「关闭」；
  - VR 可折叠虚拟键盘抽屉（`vr-mode && vr-keyboard-open`，`332px` 高 + `10px` 间距 = `342px`）：包含「切语」「中/英」输入法切换、5 项 TSF 候选词条与 `< / >` 翻页、QWERTY 字母与中文/半角符号双层键位，以及退格 / 换行 / 左右光标微调 / 确认发送键。
- `ui/chatbox_preview.slint`：`--preview` 桌面预览模式右下角的 VRChat Chatbox 实时模拟气泡（`ChatboxPreviewHost`），用于无头显时直接观察发往 OSC 的多语种聚合结果、字数计数与 `/chatbox/typing` 态。
- `ui/translate_hud.slint`：Translate 实时翻译窗口：
  - 顶栏：状态灯 + `Translate · 状态 · 捕获源`、「原文」显隐开关、「清空」、「锁定」、「设置」与「关闭」按钮；
  - 字幕列表：底部锚定展示最近 5 条，左侧说话人彩色徽章 + 语种标签，右侧上方显示译文（级联模式待译时先在上方显示 `"译文中…"` 占位，流式到达后原地填充不跳动）与下方次级原文；纯普通话识别结果仅单行显示原文。
- `ui/settings_window.slint`：四标签桌面控制设置窗口（`模型设置` / `音频与 VAD` / `VR模式设置` / `桌面模式设置`）：
  - `模型设置` 页：顶部展示实时 Token 用量统计条（`本次 / 今日 / 本月` + 「清零统计」），下方包含三张卡片：
    - **阿里百炼配置**：统一 API Key 密文框与显示切换、「打开阿里云百炼官网」及 `?` 5 分钟申请教程弹窗；
    - **自身语音转文字**：切换「阿里百炼 / 本地模型或中转站（待实现）」，百炼下提供 ASR 模型（`qwen-audio-3.1-asr-flash-streaming` / `qwen-audio-3.1-asr-flash-message`）与出站文本翻译模型（`qwen-mt-flash` / `qwen-mt-lite` / `deepseek-v4.1-flash` / `qwen3.8-flash`）下拉选择及 `?` 对比卡片；
    - **实时翻译他人语音**：切换「同传模式（`qwen3.8-livetranslate-flash-realtime`）」与「先转文字后翻译模式（`qwen-audio-3.1-asr-flash-streaming` + `qwen-mt-flash` / `qwen-mt-lite` / `deepseek-v4.1-flash` / `qwen3.8-flash`）」，并附 `?` 模式区别说明弹窗。
  - `音频与 VAD` 页：麦克风设备枚举与刷新、Translate 音频捕获源（「进程环回(推荐)」自定义目标进程名 vs 「播放设备环回」）、本地 VAD 开关、灵敏度与尾音停顿时长（Hangover）滑块；
  - `VR模式设置` 页：包含四张卡片——**「窗口设置」**（窗口固定方式下拉框：`相对VRC世界固定`（默认）/ `相对头显画面固定`、世界固定下的「重新锚定到眼前」按钮、以及「重置语音转文字窗口」「重置翻译窗口」）、**「Speak 键盘与编辑设置」**（「打开 Speak 窗口时默认展开虚拟键盘」开关，以及与桌面模式共用的手动编辑翻译时机切换：`停手自动重译（实时预览）` / `仅在发送时翻译（省 Token）`）、**「绑定设置」**（实时展示当前 SteamVR 4 项动作绑定：`开关语音转文字窗口` / `开关翻译窗口` / `HUD 交互（点击 / 拖拽 / 缩放）` / `HUD 页面滚动（摇杆）`、「打开SteamVR绑定页面」按钮与 `?` 摇杆单双击绑定教程弹窗）与 **「随 SteamVR 自动启动」** 开关（未连接 SteamVR 时显示「未连接」，连接后与 SteamVR 自启列表实时同步）；
  - `桌面模式设置` 页：包含三张卡片——**「桌面悬浮窗控制」**（当前运行模式徽章、Speak / Translate 一键开关与鼠标穿透锁定状态切换）、**「快捷按键设置（全局生效）」**（支持在线录制/清除/恢复默认全局热键，默认 `Alt+1` 开关 Speak、`Alt+2` 开关 Translate、`Alt+3` 切换鼠标穿透）与 **「悬浮窗显示与布局」**（「窗口始终置顶」开关、不透明度滑条 `30%~100%`、以及重置桌面 Speak / Translate 窗口位置）；
  - 底部固定操作栏与加宽可拖拽滚动条（`12px` 宽，固定槽位避免 Slint `word-wrap` 绑定循环，同时支持鼠标滚轮与 VR 手柄摇杆平滑滚动）；在 VR 空间打开时顶栏自动显示独立的「关闭」按钮（仅隐藏 VR 面板，不退出程序）。

Rust 侧不接触任何像素排版细节，只负责：
- 写入 `in property`（文本、状态灯、麦克风名、14 柱波形 `ModelRc<VecModel<f32>>`、字数、`auto-send`、透明度、字幕 `ModelRc<VecModel<SubtitleItem>>`、用量统计字段等）；
- 响应 `callback`（`send-clicked`、`toggle-auto-send`、`clear-clicked`、`close-clicked`、`toggle-lock`、设置页保存/重置/切换等）。

## 2. 单进程统一软渲染管线（零 GPU 占用）

由于 Slint 的 `slint::platform::set_platform(...)` 是进程级全局单例，项目采用**单进程统一软渲染**方案：在自定义 `VrcSlintPlatform` 中同时托管两个离屏 VR HUD 与桌面设置窗（`SettingsWindowHost`），全部使用 [`MinimalSoftwareWindow`](https://docs.rs/slint/latest/slint/platform/trait.WindowAdapter.html) + [`SoftwareRenderer`](https://docs.rs/i-slint-renderer-software)（`RepaintBufferType::NewBuffer`），彻底避免后端冲突并保持零 GPU 占用；同时在 `VrcSlintPlatform` 内实现了 Windows 原生剪贴板读写（`CF_UNICODETEXT`），使设置页输入框原生支持 `Ctrl+C / V / X`：

1. **按恒定像素密度动态分配缓冲**：为 Speak 与 Translate 按近似恒定物理像素密度（`2000 px/m`，最小 `440×240`、最大宽 `1024px`、总像素上限 `520,000 px`）分配常驻 `Vec<PremultipliedRgbaColor>` 预乘 Alpha 缓冲；`OffscreenSurface::resize` 时先清零缓冲避免拉伸残影；`.slint` 窗口使用 `preferred-width` / `preferred-height`（不锁死固定宽高），确保调窄时文字自动换行且物理字号保持稳定。
2. **按需脏区重绘 + D3D11 轻量纹理上传**：每帧仅当 `window.draw_if_needed(...)` 判定存在脏区（或上传失败重试标记）时，才调用 `SoftwareRenderer::render` 将变化区域光栅化到内存缓冲，再通过 `vrc-openvr` 维护的极简 D3D11 `ID3D11Texture2D`（`UpdateSubresource` + `Flush` 纯内存拷贝，无着色器与 3D 渲染开销）经 OpenVR `SetOverlayTexture` 提交上屏（规避 SteamVR `SetOverlayRaw` 高频提交 ~200 次后永久报 `EVROverlayError(23)` 的 IPC 资源上限问题；仅 `32×32` 静态准星在启动时单次使用 `SetOverlayRaw`）。
3. **拖动节流实时重绘**：拉边缩放过程中按 `80ms` / `≥16px` 节流调用 `OffscreenSurface::resize`（内部显式 `request_redraw()`）实时重排并上传，松手时再精确对齐最终尺寸并防抖落盘。

## 3. VR 手柄射线事件注入

`vrc-openvr` 算出手柄射线落点逻辑像素 `(x, y)` 后，一方面移动独立的 `vrcmutehelper.cursor` 光标 Overlay，另一方面向对应 HUD 的 `MinimalSoftwareWindow` 分发合成窗口事件：

- 射线进入/移动：`WindowEvent::PointerMoved { position }`，用于触发按钮悬停高亮态（未命中交互控件时不产生脏区重绘）。
- `UiClick` 按下/抬起：`WindowEvent::PointerPressed` / `WindowEvent::PointerReleased`（`PointerEventButton::Left`），Slint 自动完成按钮/滑块/滚动条命中、按压态动效与 `callback` 触发；若未命中任何交互控件，则最底层 `bg-drag-touch` 触发 `drag-surface-pressed` 回调，通知主循环无缝转入窗口拖移态。
- `UiScroll` 摇杆滚动：`WindowEvent::PointerScrolled { position, delta_x, delta_y }`，当射线悬停在可滚动面板（如 VR 设置窗或其内部说明弹窗）上时驱动 `Flickable` 平滑上下翻页。
- 射线移出窗口：`WindowEvent::PointerExited`，自动清除按钮悬停高亮（同时隐藏独立光标 Overlay）。

## 4. 中/日/粤多语种字体与桌面设置窗宿主

- **设置页结构**：`ui/settings_window.slint` 管理页面切换、共享属性和回调。各页及弹窗位于 `ui/settings/`，通用控件位于 `ui/components/settings_controls.slint`。VR 和桌面页绑定同一个编辑翻译时机，修改任一处都会同步更新。
- **半透明暗色卡片风格**：背景使用低饱和深灰蓝（默认 Alpha `0.72 ~ 0.78`）+ `1px` 微亮半透明描边与圆角，兼顾 VRChat 明亮户外世界与暗黑夜店世界的可读性。
- **CJK 字体保障**：在 `assets/fonts/` 预留字体配置，优先绑定支持简中、繁中/粤语常用字与日文假名汉字的开源字体（如 Noto Sans CJK / 思源黑体子集）或加载 Windows 系统字体，避免日/粤混排出现豆腐块缺字。
- **原生 Win32 桌面控制窗宿主（`crates/vrc-app/src/settings_desktop.rs`）**：放弃额外的 `winit`/`softbuffer` 依赖，直接使用原生 Win32 窗口（默认 `840×720`）+ GDI `SetDIBitsToDevice` 呈现 `SettingsWindowHost` 软渲染帧，完整桥接鼠标移动/点击/拖拽/滚轮与键盘输入（含 `Ctrl+A/C/V/X`、方向键、焦点切换以及 `WM_SYSKEYDOWN` 全局热键录制捕获），非阻塞嵌入主循环（VR 模式、桌面悬浮窗模式与 `--preview` 模式下均同步可用），配置变更实时热重载到 `SpeakSessionManager`、`TranslateSessionManager` 与 HUD，并与 HUD 共享 `ui/theme.slint`。

## 5. 无头显桌面 3D 预览模式（`--preview` / `--desktop`）

`preview.rs` 编排预览帧循环。`preview/win32_host.rs` 接收窗口消息，`input.rs` 按顺序记录指针事件和各自的坐标，`pointer.rs` 处理命中、拖动与缩放，`compositor.rs` 负责 CPU 透视合成。在展开键盘时使用完整面板进行命中测试，只持久化折叠后的基础位姿。

- **共用核心管线**：直接渲染 `SpeakHudHost` / `TranslateHudHost` 的离屏预乘 `RGBA8` 缓冲，按真实 `WindowPose`（含 `pitch_deg`/`yaw_deg`/透明度与虚拟键盘展开布局）做双线性透视合成，并在视口右下角叠加 `ChatboxPreviewHost` 模拟展示本机已写入 UDP 的消息与打字状态（不是 VRChat 回执）；共用 `intersect_hud_quad`、`InteractionController`、`SpeakController`（真实本机麦克风 + 百炼语音识别/翻译）、`SpeakInput` + `VrKeyboard`（虚拟键盘与 TSF 候选词输入）与 `config.json` 防抖落盘，同时拉起桌面控制窗方便实时调参。
- **键鼠映射**：鼠标左键统一对应 VR `UiClick`（点按钮为点击、拉边缘为缩放、按空白处为拖移），滚轮调节悬停窗口前后距离（`offset_z`）；快捷键 `1`/`2` 开关窗口、`Space` 追加示例多语种字幕、`O` 切换原文显示、`R` 重置位姿、`Esc` 退出。

## 6. VRChat 桌面模式透明悬浮窗与全局热键（`crates/vrc-app/src/desktop_overlay.rs`）

当未检测到 SteamVR（或使用 `--desktop-overlay` 参数启动）时，程序直接进入 **VRChat 桌面模式**，复用同一套 `SpeakHudHost` / `TranslateHudHost` 软渲染管线与音频/OSC/翻译会话：

- **透明置顶分层窗（`LayeredHudWindow`）**：基于 `WS_POPUP` + `WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`，通过 32 位 top-down `CreateDIBSection` 将 Slint 预乘 `RGBA8` 转为预乘 `BGRA8`，配合 `UpdateLayeredWindow`（`ULW_ALPHA` + `AC_SRC_ALPHA` + `SourceConstantAlpha`）呈现无锯齿圆角半透明悬浮窗；采用 `SW_SHOWNOACTIVATE` 与 `WM_MOUSEACTIVATE -> MA_NOACTIVATE` 确保唤出和点击按钮不抢 VRChat 游戏焦点。
- **拖拽、缩放与鼠标穿透**：未锁定时与 VR 模式完全一致——左键按住四边/四角（`10px` 热区，50ms 节流实时重排）调整尺寸、按住按钮/控件正常点击、按住任意空白背景区域（由 Slint `bg-drag-touch` 精准判定）即可拖移位置（同时保留右键任意处拖移）；点击 HUD 顶栏「锁定」按钮或触发穿透快捷键后叠加 `WS_EX_TRANSPARENT` 实现完全鼠标穿透，不影响桌面玩 VRChat 转视角。桌面布局独立持久化于 `config.json` 的 `desktop` 节。
- **全局热键宿主（`GlobalHotkeyHost`）**：在主线程消息窗口（`HWND_MESSAGE`）上通过 `RegisterHotKey`（`MOD_NOREPEAT`）注册系统级快捷键（默认 `Alt+1` / `Alt+2` / `Alt+3`），焦点在 VRChat 画面内同样生效；用户在「桌面模式设置」点击「录制按键」时自动暂挂全局热键并捕获组合键，录制完成或取消后自动重新注册并上报冲突提醒。

## 7. VR 虚拟键盘与 Windows TSF UILess 输入法桥接（`crates/vrc-app/src/vr_ime_bridge.rs`）

为让 VR 玩家在不离开头显、不弹出桌面系统候选框的前提下使用原生 Windows 中 / 日 / 韩输入法（微软拼音、微软日语 / 韩语 IME 等），VR 模式（及 `--preview` 预览）引入了 `VrImeBridge` + `SpeakDraftEditor` 协作管线：

- **TSF UILess 候选词捕获 + 桌面焦点隔离**：在主 STA 线程托管一个位于屏幕外（`-32000, -32000`）的轻量 Win32 宿主窗口，并注册 `ITfThreadMgrEx::ActivateEx(TF_TMAE_UIELEMENTENABLEDONLY)` + `ITfUIElementSink` 接收只读候选列表与读音串（不支持 TSF 时回退 `ImmGetCandidateListW`）。Sink 同时校验 `suppress_desktop_ui && host_focused`，仅在 VR 键盘激活且宿主窗口持有焦点时隐藏系统桌面候选弹窗，切回桌面控制窗打字不受影响。
- **硬件扫描码按键注入与前台焦点保护**：虚拟键盘点按与候选选词（`1..9` 数字键）通过 `SendInput` 发送真实硬件扫描码，使手柄点按与坐姿实体键盘走完全同一条 IME 管线；获取焦点时避免会与 Windows 11 TSF 死锁的 `AttachThreadInput`，仅在被 Foreground Lock 阻挡时用原子 `Alt` 轻击重试，且在 `SendInput` 前严格校验 `GetForegroundWindow() == self.hwnd`，防止按键泄漏到 `VRChat.exe`。关闭键盘或切回自动发送来语音时立即取消组合并归还前台焦点。
- **3D 顶边锚定展开与比例保护**：展开 `342px` 虚拟键盘抽屉时，`speak_display_layout` 保持 `width_meters` 不变并沿 HUD 本地 `-Y` 轴下移 `ΔH / 2`，使上方 Speak 面板在 3D 空间中纹丝不动；`InteractionController` 在纯拖移时不钳制展开态 `aspect_ratio`（允许 `< 1.0`），拖拽结束后通过 `recover_speak_base_pose` 无损还原并保存折叠态 `WindowPose`。
