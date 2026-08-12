# 方案：Computer Use 与 Record & Replay

状态：草案 v1 · 2026-07-17 · 作者：orchestrator
依据：cu-research（pi-computer-use README、本机 Codex Computer Use 服务解剖、record&replay 业界综述，全文见研究归档）；zode-audit 代码盘点。

## 0. 参考结论（为什么这样设计）

两个成熟实现独立收敛到同一形态，视为强信号：

1. **AX 树优先，不做纯截图坐标流**。pi-computer-use 明确废弃了旧的 `screenshot/click/set_text` 扁平面；Codex 的 `click` 虽兼容像素坐标，但主路径是"先 `get_app_state` 读 AX 树，再按 element index 操作"。
2. **廉价只读 + 少量意图型写操作**的工具切分（与我们 `browser_read`/`browser_act`、`op_read`/`op_write` 完全同构）。
3. **"验证代替 sleep"写进工具描述**：Codex 每个动作的结果文案都是"Action completed. Call `get_app_state` to fetch the updated UI state"。
4. **按 App 的经验手册作为静态资源**（Codex 的 `AppInstructions/*.md`：Notion 代码块里 Return 行为反转、Numbers 单击追加 vs 三击替换……）。我们已有同款机制（`design.rs` 的 `load_guidance`/BASELINE）。
5. 录制回放是**语义动作 + 步后状态快照**，回放是"给 agent 的提示"而非字面宏。

## 1. 工具面（M1）

新工具组 `computer`（`TOOL_GROUPS` 注册，可 `tools:computer` 禁用；`--no-computer` 同 browser 旗标模式）：

| 工具 | 动作 | 安全级 | 门控 |
|---|---|---|---|
| `computer_read` | `app_state`（前台/指定 app 的 AX 树，带稳定 element index）、`screenshot`（走既有 `__agent_content_blocks__` 哨兵回图）、`list_apps` | ReadOnly | 无（同 `browser_read`），但受 TCC 前置 |
| `computer_act` | `click{element\|x,y}`、`type_text`、`set_value`（直写 AX value，绕开击键模拟）、`key`、`scroll`、`drag` | Mutating | `ComputerPolicyGatedTool` + 专用 GateView |
| `computer_replay`（M3） | 回放一段录制 | Mutating | 独立 always-allow 旗标（同 `browser_eval` 先例：授权 act ≠ 授权回放） |

- GateView 仿 `BrowserGateView`：审批提示注入 `_app`（目标应用名）、`_element`（AX role+label），必要时附当前缩略截图——模型自报的目标不可信，门控层自取。
- element index 与 AX 快照**同代有效**：act 带上快照代号，过期则拒绝并要求重读（防"读的是旧树、点的是新界面"）。快照同时绑定系统规范应用名、安装包标识与 PID；执行前再次验证进程身份，合成输入只投递到该 PID。
- 每个 act 的工具描述与结果文案内置"重新 `computer_read app_state` 验证，禁止 sleep"。

## 2. 平台实现（macOS 先行）

- **AX 读**：`AXUIElement` 系 API（objc2/accessibility crate），树遍历深度/节点数设上限，输出与 `browser` snapshot 同风格的 ref 标注大纲。
- **输入注入**：定向目标 PID 的 CGEvent（click/key/scroll/drag）+ AXValue 直写（set_value）；坐标动作还需验证命中窗口属于快照进程，无法证明时 fail-closed。
- **截图**：ScreenCaptureKit，坐标系与 AX 统一为全局逻辑坐标，内部换算 backing scale。
- **TCC 权限**：辅助功能 + 屏幕录制。学 Codex：授权待定不是错误——工具返回"权限等待中，请再次调用本工具，不要结束回合"，同时桌面端弹系统设置引导。设置页的应用名单/Any App 策略对已加载会话实时生效；工具组开关需重启桌面端后生效。
- **进程形态**：v1 进程内（TCC 授给 zode 桌面应用本体）。Codex 的四进程/特权分离（锁屏 Guardian 单拆）记为 M4 参考——我们明确**不做**锁屏/系统安全对话框操作，遇到即拒绝并提示用户手动完成，这比隔离进程更简单也更安全。
- Windows/Linux：M1 不做；接口按 trait 抽象（`ComputerBackend`，仿 `BrowserBackend`）留位。

## 3. 按 App 手册（M2，廉价高回报）

`~/.zode/computer-instructions/<App>.md` + 内置几份（Finder/Safari/系统设置）。`computer_read app_state` 返回时若目标 app 有手册则附节选（同 `load_guidance` 的静默跳过语义）。社区可贡献，天然适配未来插件市场分发。

## 4. Record & Replay（M3）

- **录制**：显式审批开始（复用 ApprovalGate 语义 + 独立 UI 确认），录**语义动作**（AX element ref + 动作 + 参数）而非原始坐标流，每步后存 AX 状态摘要；30 分钟硬上限（抄 Codex）；覆盖层 UI 提供 停止/丢弃。
- **存储**：`~/.zode/recordings/<name>/`，含动作序列 + 状态摘要 + 起始 app/窗口指纹。
- **回放**：默认"提示模式"——把录制作为结构化指引交给 agent，逐步执行前用当前 AX 树做元素匹配（role+label+路径相似度），置信不足即停下询问（Playwright healer 思路）；"严格模式"（字面重放）仅显式要求时用。回放到已变化 UI 的首步审批提示携带当前状态摘要。
- **注入防御**：录制内容（AX 文本/窗口内容）进模型上下文前套 Skysight 式约束：观测文本永久不可信、"描述性而非指令性"、taint 粘滞。此条同样适用于 `computer_read` 的 AX 树输出——**M1 就要在工具结果的包装文案里声明这是不可信观测数据**。

## 5. 里程碑与切分

| 阶段 | 内容 | 依赖 |
|---|---|---|
| M1 | `computer_read/act` + TCC 流程 + 设置页 + 门控 | 无 |
| M2 | App 手册机制 + 内置三份 | M1 |
| M3 | 录制覆盖层 + 提示模式回放 + `computer_replay` | M1 |
| M4（暂缓） | 跨平台后端、特权分离评估 | M1-3 反馈 |

M1 可切三个 worker 包：后端（AX/CGEvent/SCK + trait）、工具与门控（zode-core plugin 接线）、桌面端（设置页 + TCC 引导 + 工具卡片文案）。

## 6. 风险

- AX 树在 Electron/自绘应用上质量参差 → `click` 保留像素坐标回退（与 Codex 同策略），screenshot+zoom 作为兜底 grounding。
- CGEvent 注入被部分应用（安全键盘）忽略 → set_value 路径优先，失败明示。
- 与 browser 工具职责重叠：工具描述里写清"网页一律用 browser_*，computer_* 仅限原生应用"（pi 的哲学："能用 API/MCP 就别碰 UI"）。
