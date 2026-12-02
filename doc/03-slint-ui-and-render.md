# 03. Slint UI 分离设计与离屏软渲染管线

## 1. UI 与逻辑彻底解耦

所有界面文件统一存放在根目录 `ui/` 下，由 `vrc-render/build.rs` 通过 `slint-build` 在编译期生成强类型 Rust 组件代码：

- `ui/theme.slint`：全局暗色半透明主题变量（背景色、边框色、说话人色板、字号与圆角）。
- `ui/speak_hud.slint`：Speak 预览发送窗口（状态栏、字数统计、流式预览区、底部大按钮与边框缩放提示层）。
- `ui/translate_hud.slint`：Translate 实时翻译窗口（极简顶栏、滚动字幕列表、说话人颜色徽章、原文/译文双行排版与缩放提示层）。
- `ui/settings_window.slint`：桌面托盘设置窗口（API Key、`base_url`、音频设备选择、VAD 灵敏度、两窗口坐标与大小滑块及“一键重置位置”）。

Rust 侧不接触任何像素排版细节，只负责：
- 写入 `in property`（文本、状态灯、字数、透明度、字幕 `ModelRc<VecModel<SubtitleItem>>`）；
- 响应 `callback`（`send-clicked`、`clear-clicked`、`close-clicked`、`toggle-lock`、`reset-window-pose`）。

## 2. 单进程统一软渲染管线（零 GPU 占用）

由于 Slint 的 `slint::platform::set_platform(...)` 是进程级全局单例，项目采用**单进程统一软渲染**方案：在自定义 `Platform` 中同时托管两个离屏 VR HUD 与一个按需显示的桌面设置窗，全部使用 [`MinimalSoftwareWindow`](https://docs.rs/slint/latest/slint/platform/trait.WindowAdapter.html) + [`SoftwareRenderer`](https://docs.rs/i-slint-renderer-software)，彻底避免后端冲突并保持零 GPU 占用：

1. **像素缓冲分配**：为 Speak（默认如 `960 × 400`）与 Translate（默认如 `960 × 540`）各自维护一块常驻 `Vec<slint::platform::software_renderer::PremultipliedRgbaColor>` 内存缓冲（开启预乘 Alpha，确保半透明边缘在 VR 中无黑边杂色）。
2. **按需脏区重绘**：每帧调用 `slint::platform::update_timers_and_animations()` 后，仅当 `window.draw_if_needed(...)` 判定存在脏区时，才调用 `SoftwareRenderer::render` 将变化区域光栅化到像素缓冲，并将字节切片通过 OpenVR `SetOverlayRaw` 提交上屏。由于射线光标已拆分为独立 OpenVR Overlay，手柄晃动时只要未触发按钮悬停态切换，HUD 保持零光栅化、零上传。
3. **缩放防抖重分配**：用户拉边缩放调整宽高比时，拖动过程中优先实时更新 OpenVR 物理宽度，松手后若逻辑宽高比变化超过阈值再重建对应分辨率的离屏缓冲，避免拖拽掉帧。

## 3. VR 手柄射线事件注入

`vrc-openvr` 算出手柄射线落点逻辑像素 `(x, y)` 后，一方面移动独立的 `vrcmutehelper.cursor` 光标 Overlay，另一方面向对应 HUD 的 `MinimalSoftwareWindow` 分发合成窗口事件：

- 射线进入/移动：`WindowEvent::PointerMoved { position }`，用于触发按钮悬停高亮态（未命中交互控件时不产生脏区重绘）。
- `UiClick` 按下/抬起：`WindowEvent::PointerPressed` / `WindowEvent::PointerReleased`（`PointerEventButton::Left`），Slint 自动完成按钮命中、按压态动效与 `callback` 触发。
- 射线移出窗口：`WindowEvent::PointerExited`，自动清除按钮悬停高亮（同时隐藏独立光标 Overlay）。

## 4. 中/日/粤多语种字体与桌面设置窗宿主

- **半透明暗色卡片风格**：背景使用低饱和深灰蓝（默认 Alpha `0.72 ~ 0.78`）+ `1px` 微亮半透明描边与圆角，兼顾 VRChat 明亮户外世界与暗黑夜店世界的可读性。
- **CJK 字体保障**：在 `assets/fonts/` 预留字体配置，优先绑定支持简中、繁中/粤语常用字与日文假名汉字的开源字体（如 Noto Sans CJK / 思源黑体子集）或加载 Windows 系统字体，避免日/粤混排出现豆腐块缺字。
- **桌面设置窗宿主（`winit` + `softbuffer`）**：桌面设置窗与 `tray-icon` 系统托盘共用主线程的 Windows 消息循环（OpenVR 60–90Hz 渲染/交互循环运行在独立线程，互不阻塞）。平时仅驻留托盘、不创建窗口；点击托盘菜单“打开设置”时按需创建 `winit` 窗口并通过 `softbuffer` 呈现 `SoftwareRenderer` 渲染的 `settings_window.slint`，与 VR HUD 共享 `ui/theme.slint` 与配置状态。
