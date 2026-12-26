# VRCMuteHelper Agent 开发规范

本仓库为 Windows 平台的 Rust（2024 edition）Workspace，包含以下 crate：

- `crates/vrc-platform`：**全仓唯一的 `unsafe` 与原生 FFI/Win32/COM/WASAPI/D3D11/OpenVR 隔离边界**（按需提供 `process`、`clipboard`、`proxy`、`wasapi`、`openvr`、`win32-ui` features）。
- `crates/vrc-core`、`crates/vrc-speech`、`crates/vrc-audio`、`crates/vrc-openvr`、`crates/vrc-render`、`crates/vrc-app`：纯安全业务与表现层 crate，**禁止直接引入 `windows`/`windows-core`/`libloading` 或手写 `unsafe`**。

---

## 1. `unsafe` 使用原则

1. **默认不用 `unsafe`**
   - 优先使用安全 Rust 与已有安全抽象；凡是能用安全代码表达的逻辑（缓冲解析、切片索引、字符串转换、状态机、资源管理等），一律不得使用 `unsafe`。
2. **仅在确有必要时集中放入 `crates/vrc-platform`**
   - 仅当存在无法绕过的底层 FFI / OS API 边界（Win32、GDI、IMM32、TSF/COM、WASAPI、D3D11、OpenVR C-ABI）时，才允许使用 `unsafe`。
   - 所有此类代码**必须集中放在 `crates/vrc-platform`**，并向上层暴露彻底安全（Sound）的 Rust API（不得对外暴露裸指针、未封装的 OS 句柄或要求调用方自行维护内存安全不变量的接口）。
   - 其他业务 crate 强制启用 `unsafe_code = "forbid"`（`vrc-render` 因 Slint 生成的 `ItemTreeVTable_static!` 宏内置 `#[allow(unsafe_code)]` 而使用 `unsafe_code = "deny"`，但同样**禁止任何手写 `unsafe` 或 `#[allow(unsafe_code)]`**）。
3. **`unsafe` 范围必须尽可能短**
   - `vrc-platform` 启用 `unsafe_op_in_unsafe_fn = "deny"`。
   - 每个 `unsafe { ... }` 块只包裹最小必需的危险操作（通常是单条 FFI 调用或指针解引用），把参数校验、边界检查、错误转换、状态更新等全部放在 `unsafe` 块之外。
   - 禁止把整段函数或大块业务逻辑包在单个 `unsafe { ... }` 中。
4. **注释必须详细、具体**
   - 每处 `unsafe { ... }` 上方必须紧跟详细的 `// SAFETY:` 注释，逐项写明为何满足所有安全前提：指针非空且有效、对齐与长度上界、生命周期/所有权归属、无可变别名与同步重入、线程/COM 套间约束，以及失败路径如何释放资源。
   - 每个内部 `unsafe fn` 必须写明 `# Safety` 文档段，清楚列出调用方必须保证的前置条件；禁止写空泛的“由调用方保证”。
   - 所有 OS 句柄、COM/GDI 对象、锁定的全局内存或缓冲区都应通过 RAII Guard 自动释放；Win32 `WndProc` 回调统一复用 `vrc-platform::win32::common` 的 `Rc<RefCell<T>>` + `catch_unwind` 机制，避免 `Box` 移动、`&mut` 别名和重入 UB；变长 C 结构体访问优先使用 `std::mem::offset_of!` 与安全切片索引。

---

## 2. 注释与文档规范

1. **文档分层与单一事实来源**
   - **源码文档注释（Rustdoc `//!` / `///`、`.slint` 注释）**：承载全部实现细节（模块内部拆法、状态机转移、协议/ABI 细节、配置字段与默认值、常量/阈值/计价/超时、边界条件与错误语义），修改代码时**必须同步更新**。
   - **架构文档（`doc/architecture.md`，全仓唯一架构文档）**：只记录高层、低频变化的框架信息——设计目标与约束、Workspace 分层与单向依赖、概念级核心数据流、关键架构决策以及构建/调试入口；篇幅必须精简。
   - **用户文档（`README.md`）**：面向最终用户的功能介绍与快速上手，仅在用户可见大特性变化时更新。
2. **`doc/architecture.md` 反腐化红线**
   - **禁止写入具体实现细节**：不得罗列内部子模块/文件树清单、函数名、结构体字段列表或完整 `config.json` 样例（如需引导，只指向对应 crate 或高层概念）。
   - **禁止写入易变数值与枚举**：不得写入像素尺寸、超时/缓冲大小、具体模型名列表、计价单价表、UI 逐个控件或弹窗文案。
   - **禁止维护流水账**：不得记录历史 Phase 进度或逐项功能完成清单。
   - **更新触发条件**：普通功能迭代、参数微调、内部重构或 UI 细节修改**只更新源码注释，不改 `doc/architecture.md`**；仅当增删 crate、改变跨 crate 依赖或主链路、调整核心架构决策或构建入口时，才必须同步更新 `doc/architecture.md`。
3. **公开接口与模块根注释要详细**
   - 每个 crate 根（`lib.rs`）及重要模块根（`mod.rs`）应使用 `//!` 说明本模块职责、边界与关键子模块分工，取代外置文档对源码结构的重复描述。
   - 所有模块级与公开项（`pub mod`、`pub struct`、`pub enum`、`pub trait`、`pub fn`、公开方法、关键 `pub` 字段与常量）必须编写清晰的 Rustdoc（`///` / `//!`）。
   - 文档应说明：职责与语义、关键参数单位与取值范围、返回值含义、状态/副作用、失败或错误条件，以及必要的线程或调用顺序约定；修改接口行为、签名或约束时同步更新，避免注释过时误导。
4. **大块逻辑要写简短注释说明**
   - 函数内部遇到较长的逻辑分段、状态机转移、协议/ABI 细节、复杂条件分支、防御性回退或非显而易见的设计取舍时，在代码块前添加简短注释，概括**该段的目的与原因（Why）**。
   - 注释应言简意赅，不要逐行复述显而易见的代码字面意思。

---

## 3. 测试规范

1. **独立功能必须编写单元测试**
   - 新增或重构独立功能、核心状态机、解析器、几何/布局计算、协议编解码、错误分类与资源生命周期逻辑时，必须在对应模块编写单元测试（`#[cfg(test)]`）。
   - 优先将核心逻辑与 OS/网络 I/O 解耦，使业务逻辑可离线、快速、确定性地测试；涉及外部网络或真实硬件的测试才标记 `#[ignore]`。
2. **尽可能覆盖各种边界条件**
   - 数值与几何：0 / 负数 / 最小值 / 最大值 / 夹紧边界 / 算术溢出与除零。
   - 集合与文本：空输入、单元素、恰好达到上限与超过上限截断、Unicode / CJK / 多字节字符边界、非法格式与缺字段输入。
   - 状态与时序：重复调用与幂等性、乱序完成事件、过期 `generation` / `session_id` 丢弃、并发竞争或重入、通道关闭与取消路径。
   - 错误恢复：失败后不污染已有有效状态、局部失败保留可重试数据、资源释放不泄漏、降级/兜底逻辑可正常回退。

---

## 4. UI 变更可视化预览规范

本仓库通过 `crates/vrc-render` 的纯 CPU Slint 软件渲染器实现了离线截图工具 `crates/vrc-render/examples/ui_preview.rs`，无需 GPU、图形桌面、SteamVR 或 API Key 即可直接输出各界面 PNG。

1. **何时必须执行**
   - 凡是修改了 `ui/**/*.slint`、`crates/vrc-render` 中的布局/主题/绘制逻辑，或新增/调整设置页、弹窗与 HUD 控件，交付前**必须**生成受影响界面的离线预览图，并用图像查看工具（如 `read_file`）逐张核查。
2. **标准工作流**
   ```powershell
   # 1) 查看全部可用场景与分组
   cargo run -p vrc-render --example ui_preview -- --list

   # 2) 按本次改动范围渲染（默认输出到 target/ui-preview/，已被 .gitignore 忽略）
   cargo run -p vrc-render --example ui_preview -- --only settings
   cargo run -p vrc-render --example ui_preview -- --only speak,translate
   cargo run -p vrc-render --example ui_preview -- --only settings_models --size 720x520

   # 3) 或一键渲染全部界面
   cargo run -p vrc-render --example ui_preview
   ```
   - 生成后直接查看 `target/ui-preview/*.png`，不要把生成的预览图提交到仓库。
3. **视觉核查清单**
   - **文本与截断**：窄按钮、统计栏、长中文文案是否出现异常省略号（`...`）或溢出裁切。
   - **字体与图标**：Windows `Microsoft YaHei UI` 在 Slint 软件渲染器下缺少部分生僻 Unicode 符号（如小箭头、勾选符）；若发现字符空白，应改用 Slint `Path` 矢量图形绘制。
   - **布局与边界**：分组边框缺口（`GroupBox`）、侧边栏与底栏留白、滚动条、弹窗居中及窄窗口（如 `--size 720x520` / `speak_narrow`）表现是否正常。
   - **同步维护**：新增页面、弹窗或重要 UI 状态时，应同步在 `crates/vrc-render/examples/ui_preview.rs` 补充对应场景。

---

## 5. 变更验证清单

提交或交付改动前，按需运行并确保零警告、全部通过：

```powershell
# 全仓单元测试
cargo test --workspace

# 全特性编译检查
cargo check --workspace --all-targets --all-features

# 若修改了 ui/ 或 crates/vrc-render，生成并肉眼核查受影响界面的预览图
cargo run -p vrc-render --example ui_preview -- --only settings,speak,translate,chatbox

# 若修改了 crates/vrc-platform，额外执行严格 clippy 与无默认特性检查
cargo check -p vrc-platform --no-default-features
cargo clippy -p vrc-platform --all-targets --all-features -- -D warnings

# 若增删 crate、变更跨 crate 边界/主链路或大幅修改 Rustdoc，同步核对 doc/architecture.md 并检查文档注释
cargo doc --workspace --no-deps
```
