# 03. Slint UI 分离设计与离屏软渲染管线

## 1. UI 与逻辑彻底解耦

所有界面文件统一存放在根目录 `ui/` 下，由 `vrc-render/build.rs` 通过 `slint-build` 在编译期生成强类型 Rust 组件代码：

- `ui/theme.slint`：全局暗色半透明主题变量（背景色、边框色、说话人色板、字号与圆角）。
- `ui/speak_hud.slint`：Speak 预览发送窗口（状态栏、字数统计、流式预览区、底部大按钮与边框缩放提示层）。
- `ui/translate_hud.slint`：Translate 实时翻译窗口（极简顶栏、底部锚定字幕列表、左侧紧凑说话人徽章/语种列 + 右侧放大译文/原文排版与缩放提示层）。
- `ui/settings_window.slint`：桌面托盘设置窗口（API Key、`base_url`、音频设备选择、VAD 灵敏度、两窗口坐标与大小滑块及“一键重置位置”）。

Rust 侧不接触任何像素排版细节，只负责：
- 写入 `in property`（文本、状态灯、字数、透明度、字幕 `ModelRc<VecModel<SubtitleItem>>`）；
- 响应 `callback`（`send-clicked`、`clear-clicked`、`close-clicked`、`toggle-lock`、`reset-window-pose`）。

## 2. 单进程统一软渲染管线（零 GPU 占用）

由于 Slint 的 `slint::platform::set_platform(...)` 是进程级全局单例，项目采用**单进程统一软渲染**方案：在自定义 `Platform` 中同时托管两个离屏 VR HUD 与一个按需显示的桌面设置窗，全部使用 [`MinimalSoftwareWindow`](https://docs.rs/slint/latest/slint/platform/trait.WindowAdapter.html) + [`SoftwareRenderer`](https://docs.rs/i-slint-renderer-software)，彻底避免后端冲突并保持零 GPU 占用：

1. **按恒定像素密度动态分配缓冲**：为 Speak 与 Translate 按近似恒定物理像素密度（`2000 px/m`，最小 `440×240`、最大宽 `1024px`、总像素上限 `520,000 px`）分配常驻 `Vec<PremultipliedRgbaColor>` 预乘 Alpha 缓冲；`.slint` 窗口使用 `preferred-width` / `preferred-height`（不锁死固定宽高），确保调窄时文字自动换行且物理字号保持稳定。
2. **按需脏区重绘 + D3D11 轻量纹理上传**：每帧仅当 `window.draw_if_needed(...)` 判定存在脏区（或上传失败重试标记）时，才调用 `SoftwareRenderer::render` 将变化区域光栅化到内存缓冲，再通过 `vrc-openvr` 维护的极简 D3D11 `ID3D11Texture2D`（`UpdateSubresource` + `Flush` 纯内存拷贝，无着色器与 3D 渲染开销）经 OpenVR `SetOverlayTexture` 提交上屏（规避 SteamVR `SetOverlayRaw` 高频提交 ~200 次后永久报 `EVROverlayError(23)` 的 IPC 资源上限问题；仅 `32×32` 静态准星在启动时单次使用 `SetOverlayRaw`）。
3. **拖动节流实时重绘**：拉边缩放过程中按 `80ms` / `≥16px` 节流调用 `OffscreenSurface::resize`（内部显式 `request_redraw()`）实时重排并上传，松手时再精确对齐最终尺寸并防抖落盘。

## 3. VR 手柄射线事件注入

`vrc-openvr` 算出手柄射线落点逻辑像素 `(x, y)` 后，一方面移动独立的 `vrcmutehelper.cursor` 光标 Overlay，另一方面向对应 HUD 的 `MinimalSoftwareWindow` 分发合成窗口事件：

- 射线进入/移动：`WindowEvent::PointerMoved { position }`，用于触发按钮悬停高亮态（未命中交互控件时不产生脏区重绘）。
- `UiClick` 按下/抬起：`WindowEvent::PointerPressed` / `WindowEvent::PointerReleased`（`PointerEventButton::Left`），Slint 自动完成按钮命中、按压态动效与 `callback` 触发。
- 射线移出窗口：`WindowEvent::PointerExited`，自动清除按钮悬停高亮（同时隐藏独立光标 Overlay）。

## 4. 中/日/粤多语种字体与桌面设置窗宿主

- **半透明暗色卡片风格**：背景使用低饱和深灰蓝（默认 Alpha `0.72 ~ 0.78`）+ `1px` 微亮半透明描边与圆角，兼顾 VRChat 明亮户外世界与暗黑夜店世界的可读性。
- **CJK 字体保障**：在 `assets/fonts/` 预留字体配置，优先绑定支持简中、繁中/粤语常用字与日文假名汉字的开源字体（如 Noto Sans CJK / 思源黑体子集）或加载 Windows 系统字体，避免日/粤混排出现豆腐块缺字。
- **桌面设置窗宿主（`winit` + `softbuffer`）**：桌面设置窗与 `tray-icon` 系统托盘共用主线程的 Windows 消息循环（OpenVR 60–90Hz 渲染/交互循环运行在独立线程，互不阻塞）。平时仅驻留托盘、不创建窗口；点击托盘菜单“打开设置”时按需创建 `winit` 窗口并通过 `softbuffer` 呈现 `SoftwareRenderer` 渲染的 `settings_window.slint`，与 VR HUD 共享 `ui/theme.slint` 与配置状态。

## 5. 无头显桌面 3D 预览模式（`--preview` / `--desktop`）

为避免在日常调整 HUD 排版与交互时反复佩戴头显或依赖第三方 VR 模拟器，`crates/vrc-app/src/preview.rs` 内置纯 Win32 窗口 + CPU 透视软合成器（`DesktopCompositor`），无需新增外部依赖：

- **完全复用核心管线**：直接渲染 `SpeakHudHost` / `TranslateHudHost` 的离屏预乘 `RGBA8` 缓冲，按真实 `WindowPose`（含 `pitch_deg`/`yaw_deg`/透明度）做双线性透视合成，并共用 `intersect_hud_quad`、`InteractionController` 与 `config.json` 防抖落盘。
- **键鼠映射**：鼠标左键对应 VR `UiClick`（悬停与点击按钮），右键拖动对应 VR `UiDrag`（四边单向调形、四角等比缩放、主体拖移），滚轮调节悬停窗口前后距离（`offset_z`）；快捷键 `1`/`2` 开关窗口、`Space` 追加示例多语种字幕、`O` 切换原文显示、`R` 重置位姿、`Esc` 退出。
