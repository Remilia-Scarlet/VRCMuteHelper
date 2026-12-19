# 02. OpenVR FFI 桥接、双独立键位与手柄交互设计

## 1. Rust OpenVR 封装策略

由于 OpenVR 官方在 Windows 上仅支持 MSVC ABI，且编译期链接静态库依赖 CMake/LLVM、社区高层 crate 对新版 `IVROverlay` / `IVRInput` 覆盖不全，项目采用 **`libloading` 动态加载 `openvr_api.dll` + 薄安全封装层（`vrc-openvr`）** 策略：

- 仅对本工具实际使用的接口做安全 Rust 封装：`IVRSystem`（头显与手柄位姿、退出事件）、`IVROverlay`（窗口与独立光标的创建/显隐/变换/透明度/D3D11 `SetOverlayTexture` 与光标单次 `SetOverlayRaw` 提交）、`IVRApplications`（`.vrmanifest` 应用清单注册）和 `IVRInput`（Action Manifest 加载与左右手布尔/位姿读取）。
- 所有 `unsafe` FFI 调用严格收敛在 `vrc-openvr::ffi` 内部模块，对外仅暴露安全结构体与 `Result<T, OpenVrError>`。

## 2. 双 HUD 空间锚定（世界固定 / 头显固定）、清单注册与独立光标 Overlay

启动连接前，先通过 Win32 `CreateToolhelp32Snapshot` 前置检测系统是否已有 **`vrserver.exe`** 运行（`is_steamvr_running()`）：若未检测到 SteamVR 进程，则直接返回 `OpenVrError::NotRunning` 而不加载 `openvr_api.dll` 或调用 `VR_InitInternal`，**避免 OpenVR 在桌面模式下自动拉起 SteamVR**。检测到 `vrserver.exe` 后再以 `VRApplication_Overlay` 模式初始化 OpenVR，动态将当前 `VRCMuteHelper.exe` 的真实绝对路径、`working_directory`、`action_manifest_path` 以及 `"is_dashboard_overlay": true` 写入 `%AppData%\VRCMuteHelper\vrcmutehelper.vrmanifest`，随后调用 `IVRApplications::AddApplicationManifest`（`bTemporary = false`）与 `IdentifyApplication(pid, "vrcmutehelper.overlay")`：
- 确保 SteamVR 绑定界面与「启动时开启这些叠加界面应用」列表均正确识别为 **VRCMuteHelper**（而非临时 `VRC-App`）；
- 通过 `IVRApplications::GetApplicationAutoLaunch` / `SetApplicationAutoLaunch` 与桌面控制台的「随 SteamVR 自动启动」开关实时双向同步。

创建四个默认隐藏的 Overlay（若首次读取 SteamVR 绑定发现「开关语音转文字窗口」或「开关翻译窗口」任一未绑定，则在启动后自动默认打开 Speak 与 Translate HUD）：

- `vrcmutehelper.speak`（Speak HUD，排序层级 `100`）
- `vrcmutehelper.translate`（Translate HUD，排序层级 `100`）
- `vrcmutehelper.settings`（VR 内置设置面板，点击 Speak / Translate 顶栏「设置」按钮唤出，与桌面控制台共用同一份 `SettingsWindowHost` 软渲染缓冲，排序层级 `105`）
- `vrcmutehelper.cursor`（独立射线光标，共用，排序层级 `110`）

两块 HUD 支持在 `config.json`（`windows.anchor_mode`）及桌面控制台「VR模式设置」中实时切换两种锚定方式：

- **相对 VRC 世界固定（`world`，默认）**：通过 `SetOverlayTransformAbsolute`（`TRACKING_UNIVERSE_STANDING`）固定在世界空间中，玩家转头时面板保持原地不动。每次打开窗口、切换至世界模式、重置窗口或点击「重新锚定到眼前」时，通过 `level_world_anchor` 从当前头显位姿中**剔除翻滚角（Roll）、保留位置与水平/俯仰（Yaw + Pitch）**，体验与 VRChat 官方菜单一致。
- **相对头显画面固定（`hmd`）**：通过 `SetOverlayTransformTrackedDeviceRelative` 绑定到头显（`k_unTrackedDeviceIndex_Hmd = 0`），随玩家转头同步移动。
- 使用 `glam` 数学库由配置的 `(offset_x, offset_y, offset_z)`（单位：米，正前方为 `-Z`）与 `(pitch_deg, yaw_deg)` 构造 `HmdMatrix34_t`；通过 `SetOverlayWidthInMeters` 控制物理宽度，由像素缓冲区宽高比决定高度；主 HUD 像素帧通过极简 D3D11 `ID3D11Texture2D`（`UpdateSubresource` + `Flush`）经 `SetOverlayTexture` 提交上屏（配合脏标记，画面未变时不重复提交，规避高频 `SetOverlayRaw` 的 SteamVR IPC 句柄耗尽问题）。
- **独立光标 Overlay（`vrcmutehelper.cursor`）**：程序启动时仅需通过 `SetOverlayRaw` 上传一次极小的 `32 × 32` 抗锯齿半透明圆点纹理，并通过 `SetOverlaySortOrder` 将其排序层级设高于两块 HUD。交互期间只需根据射线交点调用轻量 `SetOverlayTransformAbsolute`（48 字节矩阵）贴合到交点沿法线微偏 `1~2mm` 处，彻底避免手柄抖动触发 HUD 2MB 整帧重绘与上传。

此外，通过 `IVRInput_010` 的 `GetActionBindingInfo`（回退 `GetActionOrigins` + `GetOriginLocalizedName`）每 2 秒轮询当前 4 项动作的实际按键绑定并同步至桌面控制台；点击「打开SteamVR绑定页面」时调用 `OpenBindingUI`（传入 `ulDeviceHandle = 0`、`bShowOnDesktop = false`）直接在 **VR 空间内的 SteamVR 仪表盘（Dashboard）** 中打开控制器绑定界面（规避 SteamVR 2.x 桌面弹窗绑定失效问题）。

## 3. SteamVR Input 双独立键位（`actions.json`）

遵循 [SteamVR Input](https://github.com/ValveSoftware/openvr/wiki/SteamVR-Input) 与 [OpenVR Action Manifest](https://github.com/ValveSoftware/openvr/wiki/Action-manifest) 规范，在 `assets/openvr/actions.json` 注册独立动作集 `/actions/main`，让用户在 SteamVR 控制器绑定界面中分别绑定两个窗口的开关与交互键：

| Action 路径 | 类型 | 用途 |
| :--- | :--- | :--- |
| `/actions/main/in/ToggleSpeakWindow` | `boolean` | 独立开关 Speak 窗口（上升沿触发） |
| `/actions/main/in/ToggleTranslateWindow` | `boolean` | 独立开关 Translate 窗口（上升沿触发） |
| `/actions/main/in/UiClick` | `boolean` | 射线悬停按钮时触发点击 |
| `/actions/main/in/UiDrag` | `boolean` | 射线命中拖拽区/边框时按住移动或拉边缩放 |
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
    { "name": "/actions/main/in/UiDrag", "type": "boolean" },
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
      "/actions/main/in/UiClick": "HUD 点击按钮",
      "/actions/main/in/UiDrag": "HUD 拖拽移动/缩放",
      "/actions/main/in/PointerPose": "手柄射线位姿"
    }
  ]
}
```

## 4. 手柄射线交互与拖边缩放状态机

当任一 HUD 可见时，交互循环按 ~60–90Hz 运行（两窗口均隐藏时降频至 ~20Hz 仅轮询开关按键）：

1. **左右手解析射线求交**：初始化时获取左右手输入源句柄（`GetInputSourceHandle("/user/hand/left")` 与 `"/user/hand/right"`），每帧通过 `ulRestrictToDevice` 分别查询左右手的 `PointerPose`、`UiClick` 与 `UiDrag`，并基于当帧 HMD 世界位姿、HUD 相对矩阵与实际纹理宽高比执行解析射线-平面求交（`intersect_hud_quad`），得到精确的 `(u, v) ∈ [0, 1] × [0, 1]`、3D 交点 `world_point`、法线 `world_normal` 与距离 `d`（双窗口或双手同时命中时优先取距离更近者）。
2. **坐标映射与光标定位**：将 `(u, v)` 转换为 Slint 逻辑像素坐标 `(x = u * logical_w, y = (1.0 - v) * logical_h)`，同时判断落点是否位于边框缩放热区（左右 2.5% / 上下 3.5%）或顶部拖拽条；命中任意 HUD 时用 `world_point + world_normal * 0.002` 更新 `vrcmutehelper.cursor` 的绝对位姿并显示，未命中时隐藏光标 Overlay。
3. **三态交互**：
   - **`Hover / Click / Scroll`（交由 Slint 控件处理）**：当不在拖拽中时，把 `(x, y)` 与对应手柄的 `UiClick` 边沿事件注入 Slint 的 `MinimalSoftwareWindow`，驱动按钮悬停高亮与点击回调；当手柄摇杆（`UiScroll`）超出 `0.18` 死区时，按二次曲线换算为平滑的 `PointerScrolled` 注入悬停面板（支持 VR 设置面板及内部弹窗直接用摇杆上下翻页）。
   - **`Moving`（拖移窗口）**：命中拖拽区并按住 `UiDrag` 时，保持窗口到头显的距离 `R`，将手柄射线在距离 `R` 处的世界坐标乘以头显位姿逆矩阵 `Hmd^-1`，实时更新 `(offset_x, offset_y, offset_z)` 并微调朝向头显中心。
   - **`Resizing`（四边单向调形 + 四角等比缩放）**：命中左右边时保持物理高度不变、仅调宽并同步更新 `aspect_ratio`；命中上下边时保持物理宽度不变、仅调高并同步更新 `aspect_ratio`；命中四角时按原纵横比做等比整体缩放（受 `width ∈ [0.15m, 0.90m]`、`aspect ∈ [1.0, 3.5]` 保护）。
4. **防抖持久化**：松开 `UiDrag` 时发出 `TransformCommitted` 事件，通知配置服务防抖写回 `config.json`。
