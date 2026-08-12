# Codex 差距跟踪台账

用途：zode 桌面端对齐 Codex 的持续差距清单。每完成一波实现更新一次。
数据源：docs/design/codex-reference.md（设计令牌，带 CSS 引用）；功能面挖掘（9,697 条 zh-CN i18n + 带译者注释英文原文，scratchpad `codex-feature-surface.md` + `codex-extract/`，可用 query.py 复查）。
更新：2026-08-13（第九波：composer「速度」面板落地（Codex Power 滑杆对齐）。第八波：computer-use 按 App 手册机制（M2）。第七波：审批体验对齐 Codex —— 多次手动审批后主动建议开启「替我审批」。第六波：三处「声明了但从未接通」的能力补齐 + 台账修正，逐项完成判据全绿）。第九波：composer 模型菜单「速度」子菜单落地四档速度（更快/标准/更强/极限，映射 effort 轴），选中态与根行回显、运行中锁定、极限档耗量提示齐备；新增 8_642–8_645 WidgetId 与 4 组命令映射，测试钉住档位↔effort 映射与选中态。
第八波：App 手册（computer-instructions）—— `computer_read app_state` 命中时附 per-app 操作手册；用户文件覆盖内置，名称消毒防穿越，32KiB 上限；内置 Finder / Safari / 系统设置 三份；工具描述同步提示 manual 段。
第七波：composer 上方「替我审批」建议横幅（APPROVAL_SUGGESTION_THRESHOLD=3）：每次审批卡手动决策计数，达到阈值且会话仍为 Request 模式时浮现；「开启」一键切 Auto（sandbox/network 不变），「关闭」本运行不再提示；切到 Auto 后横幅随运行时选项刷新自动消失；新 UI 文案已过字形清单，a11y/命中/焦点全覆盖。
第六波：SVG 路径级内联渲染（rich-content-v1 §3 一期档，简单单 path SVG 转录内联矢量绘制，其余保持占位+系统打开降级）；浏览器按站点授权贯通到桌面审批卡（_scope_options/origin 事件 → 审批卡「仅本站点允许」→ 决策回传 scope → core 既有 browser-site-auth.json(0600) 落盘）；computer-use 应用白名单配置接入 `computer_act` 实时策略门（名单内免逐次确认，anyApp 关时名单外 fail-closed，默认行为不变），并以系统规范应用名、安装包标识、generation、进程 PID 和窗口命中结果约束最终动作目标，所有合成输入均定向投递目标 PID。Computer Use、Provider 与插件设置采用跨进程事务更新；各窗口在下一次授权时从磁盘同步策略。台账同时修正两处与代码不符的记录（SVG 降级路径一直都在；子智能体 M2 独立面板已交付）。

第五波交付（全绿：121 套件 / 2052 测试 / clippy 0 警告）：浏览器加载错误细分、线程内查找、插件更新状态机、子智能体 chip + per-agent 模型披露、按站点授权模型 core。

第三波：右边栏 P1（PR 状态机 + 后台进程 + Sources 标签）、组件全量迁移、插件市场桌面 UI。整合期修复一处回归（工具卡 detail 误渲染红色，已收口到 ToolCard::shows_permission_hint）。

第一波交付（全绿：121 套件 / 2017 测试 / clippy 0 警告）：设计令牌+组件地基、子智能体端到端、computer-use 核心、插件市场核心、队列插队、会话锚点条。

图例：✅ 已对齐 · 🔧 实现中 · 📋 已立项有方案 · 🕳 未立项 · 🚫 有意不做

## 1. 视觉 / 设计系统

| 项 | 状态 | 备注 |
|---|---|---|
| 设计令牌（9 档圆角、8% 混合边框、#339cff、elevation 双层阴影） | ✅ | codex-reference.md 为准 |
| 内容列 768px | ✅ | 原 736 |
| 组件层（button/input/card/pill/menu_row…） | ✅ 地基 | Card/MenuRow 已迁移多处；Button/Input/IconButton/Pill 无精确匹配点，按需接 |
| 顶栏 46px / 侧边栏 min 240px | ✅ | 原生已一致 |
| 气泡精确圆角/内边距、控件底色、正文字体实测值 | 🕳 | 藏在压缩 JS；可选 CDP 活体检查（需用户同意重启 ChatGPT.app） |
| 深色主题对齐 | 🕳 | 令牌值已提取（#181818 等），落地待评估主题系统现状 |

## 2. 会话体验

| 项 | 状态 | 备注 |
|---|---|---|
| 气泡 hover 时间戳+复制、助手动作行（赞/踩/分享）、回到底部 | ✅ A 批 | 复制✓瞬时反馈被砍（影响面大收益小，候选跟进） |
| 富内容：图片预览/文件卡片 | ✅ 第六波 | rich-content-v1.md 已立项并交付：Image 项 + lightbox + FileArtifact 卡片 + open-with |
| 富内容：SVG 路径级内联 | ✅ 第六波 | 简单 SVG（单 `<path>` + 方形 viewBox）转录内联矢量绘制：zode-app-model/src/svg.rs 纯函数探测器（宁可漏判），TranscriptImageState::VectorPath 走 native_backend `svg_path_with_viewbox`；fill 缺省用主题前景令牌（明暗两态正确） |
| 富内容：SVG 文档级渲染 | 🚫 有意不做 | resvg 及依赖树已被 cargo-deny 否决（transcript-images.rs 有明确注释）；降级路径一直都在：图标占位 + 点击进 lightbox/系统打开，非简单 SVG 保持此行为 |
| 富内容：mermaid / 可交互卡片 | 🚫 暂缓 | 需 JS 运行时/WebView，等架构决策 |
| 语法高亮代码块 | ✅ | code-syntax.rs 无依赖 tokenizer（Rust/JS/TS/Py/JSON/Bash）；已知限制：无跨行状态 |
| 生成图片画廊（artifacts.generatedImageGallery） | 🕳 | 归入富内容二期 |
| 线程内查找（threadFindBar） | ✅ 第五波 | Cmd+F 查找条：派生匹配态 + reducer 滚动跳转；来源类型过滤留 M2（match 记录已带 kind 轴，零状态改动可加） |

## 3. 右边栏（详见 right-panel-parity.md）

| 项 | 状态 |
|---|---|
| Environment / Changes / Branch / Sources 骨架 | ✅ 原生已有 |
| 子智能体区块真实数据（头像点+计数） | ✅ | display_name/completed_at_ms/result_summary 协议已备 M2 |
| Git/PR 状态机（NoPr/NoRemote/Pr+checks/冲突内联修复/gh 认证态） | ✅ | CreatePullRequest 展示禁用（无写入契约）|
| Background processes 生产者 | ✅ | 真实 Running/Stopped；Starting/Stopping/NotFound 留缝待 tracker 支持 |
| Sources 活动标签（已创建/已提供/已读取/已更新 + 网页计数） | ✅ |
| Outputs / Plan / Side tasks | 📋 P2 |
| Scheduled（心跳自动化） | 🕳 P3 |
| Computer Use PiP / Browser 区块 | 📋 P3（依赖各自 M1） |
| Worktree provisioning 整 tab 门控态 | 🕳 |

## 4. 子智能体（详见 subagent-display.md）

| 项 | 状态 |
|---|---|
| 环境卡紧凑态（头像点+N 完成/运行中） | ✅ M1 |
| 独立子智能体面板（列表 + 状态/模型/耗时披露） | ✅ M2 已交付（台账此前漏记） | crates/zode-app-ui/src/widgets/subagents_panel.rs；SubagentSnapshot.model（serde 默认兼容）等字段由第五波协议提供 |
| 转录内联 chip（started working/made progress/finished…） | ✅ 第五波 | reducer 从 SubagentUpdate 派生；每 agent 至多 3 行（started/合并 progress/终态） |
| 详情视图（委派任务/最终答复/逐行转录） | 🕳 M3 | 需 runtime 逐行子转录捕获，量大，审计建议暂缓 |
| per-agent 模型披露（"使用 {model}"） | ✅ 第五波 | SubagentSnapshot.model（serde 默认兼容）；def 覆盖优先、会话模型兜底 |
| 父子生命周期耦合提示（closedAgentError） | 🕳 |
| subagentStart/Stop 作为 hook 事件 | 🕳 |

## 5. 插件市场（详见 plugin-marketplace.md）

| 项 | 状态 |
|---|---|
| git 安装器 + 能力扫描 + 信任层 | ✅ core |
| 桌面 UI（添加/详情/卸载 + 信任审查逐字展示） | ✅ market-ui |
| hooks 信任审查 UI | ✅ | 逐字展示可执行文本 |
| 漂移检测 + 信任复审 | ✅ | TrustStatus::Drifted → UI 复审已通 |
| 插件更新（fetch/pull + 版本比较 + 能力重扫） | ✅ 第五波 | Check/Apply 状态机 + 回滚 + 更新后能力重扫走既有信任重审门 |
| Record a skill | 📋 M3（依赖 computer-use M3） |
| 共享权限分级 / 组织策略（disabledByAdmin） | 🚫 无账号体系 |

## 6. 浏览器（详见 builtin-browser.md）

| 项 | 状态 |
|---|---|
| 帧流旁观面板 M1 | ✅ | ⌘T 副面板；URL 实时显示、tab 跟随、真机 IT 用例为已记录跟进 |
| 接管透传 M2 | 📋 |
| 完整内嵌浏览器（导航 chrome/devtools/缩放） | 🚫 v1 不做（webview 岔路决策已记录） |
| 细分加载错误分类（DNS/offline/timeout/proxy/refused） | ✅ 第五波 | NavigationOutcome 13 类，errorText 映射有测试钉住 |
| 按站点授权模型（allowForSite/anySite + 风险提示) | ✅ 第六波 | SiteScopedGate + browser-site-auth.json(0600)（core 第五波）；第六波贯通桌面审批卡：事件带 _scope_options/origin（serde 默认，旧事件仍解析）→ 审批卡摘要行显示 origin + 「仅本站点允许」按钮 → 决策回传 scope，runtime 走 core 既有 choose_scope/落盘路径，不再另起存储 |
| 页面覆盖式设计编辑器（comment overlay + CSS 面板） | 🕳 大型独立 surface；与 op-bridge 定位重叠，需产品决策 |
| 浏览器 profile 导入（Chrome/Atlas） | 🕳 我们已有独立 profile + 扩展桥接，路线不同 |

## 7. Computer Use（详见 computer-use.md）

| 项 | 状态 |
|---|---|
| computer_read/act + 门控（M1 core，真机验证 AX 读取） | ✅ core |
| 桌面设置页（权限状态/允许应用/Any App） | ✅ 第六波 | allowlist 门控已接通 `computer_act`：以最近一次 `computer_read app_state` 的 generation 绑定系统规范应用名、安装包标识和 PID，最终执行前复核进程身份及前台/窗口归属；键盘、鼠标与滚动事件定向投递到目标 PID。名单内免逐次确认；anyApp 关 = 名单外 fail-closed，默认开 = 名单外保持交互式询问。授权策略带持久化 revision，跨窗口 A→B→A 变更也会废止旧 AllowAlways；Computer Use、Provider 与插件设置采用跨进程事务更新，当前进程原地替换共享策略，其他窗口在下一次授权时同步磁盘策略。工具组开关需重启桌面端后生效；`desktop_*` 保持独立权限阶梯；PiP 未做 |
| App 手册机制 | ✅ 第八波 | computer-use.md §3 M2：`zode-core/src/computer/manuals.rs` —— `~/.zode/computer-instructions/<App>.md` 用户手册（精确名 + 大小写不敏感回退、32KiB 上限、路径穿越/控制字符拒绝）优先，内置 Finder/Safari/系统设置 三份；`computer_read app_state` 命中时附 `manual` 字段（静态指导，不走 untrusted-observation 包装）；共 9 个测试（7 个模块级 + 2 个工具级）钉住 |
| 录制 + 提示模式回放 | 📋 M3 |
| 锁屏操作（Locked use） | 🚫 有意不做（拒绝+引导手动） |
| Excel/PowerPoint 等一等公民原生应用集成 | 🕳 M4 之后 |
| Chronicle 式环境记忆 | 🚫 暂不做；若做，抄其三段式风险披露（成本/隐私-明文存储/注入） |

## 8. Composer / 输入

| 项 | 状态 |
|---|---|
| 权限四模式下拉（default/full/替我审批/custom）+ 描述与禁用原因 | ✅ | composer footer-entries `permission_entries()`；SetPermissionPreset 端到端已通（2026-08-03 审计修正，第四波已交付） |
| 多次手动审批后主动建议"替我审批"（带成本提示） | ✅ 第七波 | 手动审批满 3 次且仍处 Request 模式时，composer 上方浮出横幅（计数在 command_bridge 递增，可见性由计数/忽略标志/当前模式派生）；「开启」= SetPermissionPreset Auto（沿用当前 sandbox/network），「关闭」= 本运行不再提示；a11y/字形清单/命中测试齐备 |
| Power 滑杆（Faster↔Smarter + Ultra 耗量警告）/ Model·Effort·Speed 高级面板 | ✅ 第九波（速度面板） | composer 模型菜单的「速度」子菜单已从死缝变为真实面板：更快/标准/更强/极限 四档（Codex power-slider 产品语义，映射 runtime 既有 effort 轴 low/medium/high/xhigh），当前档位随 effort 选中并回显到根行，极限档带「使用更多 token」耗量提示，任务运行中锁定；「推理强度」技术视图仍保留 |
| 中途换模型的性能退化提示 | ✅ 第五波 | SetModel 对非空会话推 Status 提示；连续切换原地改写不堆叠；暂非可关闭（全应用无 dismissible 通知面，记为统一跟进） |
| 听写（composer 内 + 全局 orb + 自定义词典 + 历史） | 🕳 大型；需要产品决策 |
| Voice mode（区别于听写） | 🚫 暂不做 |

## 9. 有意不追的 Codex 特性

appgen 站点生成器（v0 类产品线）、Codex Micro（菜单栏形态）、Pets（桌宠）、云环境/Work 模式（需服务端）、移动端配套。

## 下一波候选（按性价比排序）

1. 右边栏 P1 三件套（PR 状态机 / 后台进程 / Sources 标签）
2. 浏览器帧流面板 M1 + 市场/computer-use 桌面 UI
3. 组件全量迁移扫荡（design-tokens 地基之上）
4. Composer 权限模式下拉（复用 ApprovalGate，产品化）
5. 富内容渲染一期（图片预览/文件卡片/SVG）——需先补立项文档
