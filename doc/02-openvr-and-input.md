# 02. OpenVR FFI 桥接、双独立键位与手柄交互设计

## 1. Rust OpenVR 封装策略

由于 OpenVR 官方在 Windows 上仅支持 MSVC ABI，且编译期链接静态库依赖 CMake/LLVM、社区高层 crate 对新版 `IVROverlay` / `IVRInput` 覆盖不全，项目采用 **`libloading` 动态加载 `openvr_api.dll` + 薄安全封装层（`vrc-openvr`）** 策略：

- 仅对本工具实际使用的接口做安全 Rust 封装：`IVRSystem`（头显与手柄位姿、退出事件）、`IVROverlay`（窗口与独立光标的创建/显隐/变换/透明度/D3D11 `SetOverlayTexture` 与光标单次 `SetOverlayRaw` 提交）、`IVRApplications`（`.vrmanifest` 应用清单注册）和 `IVRInput`（Action Manifest 加载与左右手布尔/位姿读取）。
- `ffi.rs` 定义 C ABI 结构、函数表与版本，负责 Win32 进程检测、动态库加载、符号解析和会话生命周期。`VR_InitInternal` 成功后立即由 `OpenVrSession` 持有 DLL 和关闭函数；即使后续任一接口查询失败，也会在卸载 DLL 前调用一次 `VR_ShutdownInternal`。初始化本身失败则不调用关闭函数。
- `unsafe` 不只在 `ffi.rs`：`runtime.rs` 通过函数表操作 Overlay、查询头显位姿并处理退出事件；`runtime/manifest.rs` 负责清单与自启动，`runtime/input.rs` 负责输入句柄和帧轮询，`runtime/bindings.rs` 负责绑定查询、C 字符缓冲区读取和打开绑定界面。这些调用依赖 `OpenVrApi` 保持会话有效，传入的指针和缓冲区必须满足对应接口的生命周期与大小约定。Windows 下 `d3d11.rs` 还调用 D3D11 设备、纹理和上下文接口。应用层使用安全的 Rust 接口，不直接持有函数表或 COM 指针。

## 2. 双 HUD 空间锚定（世界固定 / 头显固定）、清单注册与独立光标 Overlay

启动连接前，先通过 Win32 `CreateToolhelp32Snapshot` 前置检测系统是否已有 **`vrserver.exe`** 运行（`is_steamvr_running()`）：若未检测到 SteamVR 进程，则直接返回 `OpenVrError::NotRunning` 而不加载 `openvr_api.dll` 或调用 `VR_InitInternal`，**避免 OpenVR 在桌面模式下自动拉起 SteamVR**。检测到 `vrserver.exe` 后再以 `VRApplication_Overlay` 模式初始化 OpenVR，动态将当前 `VRCMuteHelper.exe` 的真实绝对路径、`working_directory`、`action_manifest_path` 以及 `"is_dashboard_overlay": true` 写入 `%AppData%\VRCMuteHelper\vrcmutehelper.vrmanifest`，随后调用 `IVRApplications::AddApplicationManifest`（`bTemporary = false`）与 `IdentifyApplication(pid, "vrcmutehelper.overlay")`：
- 确保 SteamVR 绑定界面与「启动时开启这些叠加界面应用」列表均正确识别为 **VRCMuteHelper**（而非临时 `VRC-App`）；
- 通过 `IVRApplications::GetApplicationAutoLaunch` / `SetApplicationAutoLaunch` 与桌面控制台的「随 SteamVR 自动启动」开关实时双向同步。

创建四个默认隐藏的 Overlay。启动时仅在确认至少一个窗口开关未绑定时才自动打开 Speak 与 Translate HUD，避免查询失败误开窗口并启动录音：

- `vrcmutehelper.speak`（Speak HUD，排序层级 `100`）
- `vrcmutehelper.translate`（Translate HUD，排序层级 `100`）
- `vrcmutehelper.settings`（VR 内置设置面板，点击 Speak / Translate 顶栏「设置」按钮唤出，与桌面控制台共用同一份 `SettingsWindowHost` 软渲染缓冲，排序层级 `105`；**每次在 VR 中打开时自动将位置与朝向重置回眼前正中 `(0, 0, -0.92)` 并刷新眼前世界锚点**，同时保留用户调整过的 `width_meters` 缩放大小）
- `vrcmutehelper.cursor`（独立射线光标，共用，排序层级 `110`）

两块 HUD 支持在 `config.json`（`windows.anchor_mode`）及桌面控制台「VR模式设置」中实时切换两种锚定方式：

- **相对 VRC 世界固定（`world`，默认）**：通过 `SetOverlayTransformAbsolute`（`TRACKING_UNIVERSE_STANDING`）固定在世界空间中，玩家转头时面板保持原地不动。每次打开窗口、切换至世界模式、重置窗口或点击「重新锚定到眼前」时，通过 `level_world_anchor` 从当前头显位姿中**剔除翻滚角（Roll）、保留位置与水平/俯仰（Yaw + Pitch）**，体验与 VRChat 官方菜单一致。
- **相对头显画面固定（`hmd`）**：通过 `SetOverlayTransformTrackedDeviceRelative` 绑定到头显（`k_unTrackedDeviceIndex_Hmd = 0`），随玩家转头同步移动。
- 使用 `glam` 数学库由配置的 `(offset_x, offset_y, offset_z)`（单位：米，正前方为 `-Z`）与 `(pitch_deg, yaw_deg)` 构造 `HmdMatrix34_t`；通过 `SetOverlayWidthInMeters` 控制物理宽度，由像素缓冲区宽高比决定高度；主 HUD 像素帧通过极简 D3D11 `ID3D11Texture2D`（`UpdateSubresource` + `Flush`）经 `SetOverlayTexture` 提交上屏（配合脏标记，画面未变时不重复提交，规避高频 `SetOverlayRaw` 的 SteamVR IPC 句柄耗尽问题）。
- **独立光标 Overlay（`vrcmutehelper.cursor`）**：程序启动时仅需通过 `SetOverlayRaw` 上传一次极小的 `32 × 32` 抗锯齿半透明圆点纹理，并通过 `SetOverlaySortOrder` 将其排序层级设高于两块 HUD。交互期间只需根据射线交点调用轻量 `SetOverlayTransformAbsolute`（48 字节矩阵）贴合到交点沿法线微偏 `1~2mm` 处，彻底避免手柄抖动触发 HUD 2MB 整帧重绘与上传。

每 2 秒通过 `IVRInput_010` 轮询 `ToggleSpeakWindow`、`ToggleTranslateWindow`、`UiClick` 和 `UiScroll`，将展示名称同步至桌面控制台。`GetActionBindingInfo` 无可读名称时回退到 `GetActionOrigins` 和 `GetOriginLocalizedName`。绑定状态与展示文字分开判断：

- 任一查询成功返回绑定条目或非零来源句柄，即为已绑定；即使名称为空、解码失败或本地化失败，也仅显示「已绑定（名称不可用）」。
- 至少一项查询成功且没有任何绑定证据才判为未绑定。两项查询都失败、动作句柄不可用或 SteamVR 未连接时状态未知。
- `SteamVrBindingSnapshot::startup_should_open_huds()` 只看两个窗口开关：任一确认未绑定时返回 `Some(true)`，两者都确认已绑定时返回 `Some(false)`，其余情况返回 `None`，等待下次轮询。用户手动切换任一窗口即结束启动检查，同帧或之后返回的绑定结果都不会再自动打开 HUD。

点击「打开SteamVR绑定页面」时调用 `OpenBindingUI`（传入 `ulDeviceHandle = 0`、`bShowOnDesktop = false`），在 VR 空间内的 SteamVR 仪表盘中打开控制器绑定界面。

## 3. SteamVR Input 双独立键位（`actions.json`）

遵循 [SteamVR Input](https://github.com/ValveSoftware/openvr/wiki/SteamVR-Input) 与 [OpenVR Action Manifest](https://github.com/ValveSoftware/openvr/wiki/Action-manifest) 规范，在 `assets/openvr/actions.json` 注册独立动作集 `/actions/main`，让用户在 SteamVR 控制器绑定界面中分别绑定两个窗口的开关与交互键：

| Action 路径 | 类型 | 用途 |
| :--- | :--- | :--- |
| `/actions/main/in/ToggleSpeakWindow` | `boolean` | 独立开关 Speak 窗口（上升沿触发） |
| `/actions/main/in/ToggleTranslateWindow` | `boolean` | 独立开关 Translate 窗口（上升沿触发） |
| `/actions/main/in/UiClick` | `boolean` | 统一 HUD 交互（默认扳机）：点按钮为点击、拉边缘为缩放、按空白处为拖动 |
| `/actions/main/in/UiScroll` | `vector2` | 射线指向可滚动面板（如 VR 设置窗）时通过手柄摇杆上下平滑滚动页面 |
| `/actions/main/in/PointerPose` | `pose` | 获取左右手柄射线起点与朝向 |

### `actions.json` 结构规范

```json
{
  "default_bindings": [
    {
      "controller_type": "oculus_touch",
      "binding_url": "default_bindings_oculus_touch.json"
    },
    {
      "controller_type": "knuckles",
      "binding_url": "default_bindings_knuckles.json"
    }
  ],
  "actions": [
    { "name": "/actions/main/in/ToggleSpeakWindow", "type": "boolean" },
    { "name": "/actions/main/in/ToggleTranslateWindow", "type": "boolean" },
    { "name": "/actions/main/in/UiClick", "type": "boolean" },
    { "name": "/actions/main/in/UiScroll", "type": "vector2" },
    { "name": "/actions/main/in/PointerPose", "type": "pose" }
  ],
  "action_sets": [
    { "name": "/actions/main", "usage": "single" }
  ],
  "localization": [
    {
      "language_tag": "zh_CN",
      "/actions/main": "VRCMuteHelper",
      "/actions/main/in/ToggleSpeakWindow": "开关 Speak 窗口",
      "/actions/main/in/ToggleTranslateWindow": "开关 Translate 窗口",
      "/actions/main/in/UiClick": "HUD 交互（点击 / 拖拽 / 缩放）",
      "/actions/main/in/UiScroll": "HUD 页面滚动",
      "/actions/main/in/PointerPose": "手柄射线位姿"
    }
  ]
}
```

### 默认手柄绑定预设

- **Valve Index (`default_bindings_knuckles.json`)**：
  - `ToggleSpeakWindow`：右手摇杆单击（`button` → `click`）
  - `ToggleTranslateWindow`：右手摇杆双击（`button` → `double`）
  - `UiClick`：左手扳机 / 右手扳机（`button` → `click`，走 SteamVR 默认行程阈值，无需按响底端微动）
  - `UiScroll`：右手摇杆滚动（`scroll` → `scroll`）
- **Oculus / Quest Touch (`default_bindings_oculus_touch.json`)**：
  - `ToggleSpeakWindow`：右手摇杆单击（`button` → `click`）
  - `ToggleTranslateWindow`：右手摇杆双击（`button` → `double`）
  - `UiClick`：左手扳机 / 右手扳机（`button` → `click`，走 SteamVR 默认行程阈值）
  - `UiScroll`：左手摇杆 / 右手摇杆（`joystick` → `position`）

## 4. 手柄射线交互与拖边缩放状态机

当任一 HUD 可见时，交互循环按 ~60–90Hz 运行（两窗口均隐藏时降频至 ~20Hz 仅轮询开关按键）：

1. **左右手解析射线求交**：初始化时获取左右手输入源句柄（`GetInputSourceHandle("/user/hand/left")` 与 `"/user/hand/right"`），每帧通过 `ulRestrictToDevice` 分别查询左右手的 `PointerPose`、`UiClick` 与 `UiScroll`，并基于当帧锚点位姿、HUD 相对矩阵与实际纹理宽高比执行解析射线-平面求交（`intersect_hud_quad`），得到精确的 `(u, v) ∈ [0, 1] × [0, 1]`、3D 交点 `world_point`、法线 `world_normal` 与距离 `d`（多窗口或双手同时命中时优先取距离更近者）。
2. **坐标映射与光标定位**：将 `(u, v)` 转换为 Slint 逻辑像素坐标 `(x = u * logical_w, y = (1.0 - v) * logical_h)`，同时判断落点是否位于边框缩放热区（左右 2.5% / 上下 3.5%）；命中任意 HUD 时用 `world_point + world_normal * 0.002` 更新 `vrcmutehelper.cursor` 的绝对位姿并显示，未命中时隐藏光标 Overlay。
3. **统一单键三态交互（仅需 `UiClick` 一键）**：
   - **`Resizing`（点边缘/四角按住缩放）**：未锁定时在边框热区按下 `UiClick` 上升沿即进入缩放态。记录按下点的 HUD 局部坐标，每帧用当前锚点将射线变换到同一局部坐标系，与无限延伸的 `z = 0` 平面求交；头显模式下平面跟随头显，世界模式下平面固定，锚点暂时丢失时暂停更新。左右边仅调宽、上下边仅调高、四角保持纵横比等比缩放（`Settings` 面板所有边/角均等比缩放）。
   - **`Hover / Click / Scroll`（点交互控件）**：未命中边框时将 `UiClick` 注入 Slint；若命中按钮、复选框、滑块、滚动条、下拉框或弹窗等交互控件，则由 Slint 完整接管点击/拖拽；同时摇杆（`UiScroll`）超出 `0.18` 死区时平滑注入 `PointerScrolled` 滚动页面。
   - **`Moving`（点空白背景按住拖动）**：每个 HUD 根部均放置最底层 `bg-drag-touch`（z-order 低于所有控件）。当 `UiClick` 按下未命中任何交互控件时，Slint 触发 `drag-surface-pressed` 回调，主循环立即调用 `InteractionController::begin_move` 转入拖移态，保持窗口到头显的距离 `R` 随手柄射线平滑移动并微调朝向头显中心。
4. **防抖持久化**：松开 `UiClick` 时发出 `committed_pose`，通知配置服务防抖写回 `config.json`。
