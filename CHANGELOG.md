# 变更日志

> 本项目所有值得注意的变更都会记录在本文件中。
> 格式遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循[语义化版本](https://semver.org/lang/zh-CN/)。

## \[0.0.18] — 2026-12-30

### 新增（Added）

- **系统提示按场景注入规划与委派指引（按需使用 `plan` / `subagent`）**：`ra-harness` 新增 `PLANNING_INSTRUCTION` 与 `SUBAGENT_INSTRUCTION` 两个静态指引段及 `SystemPromptBuilder::with_planning(bool)` / `with_subagent_guidance()`。主会话在 `[session] planning = true` 时注入 `<planning-guidance>`（按任务复杂度自主决定调用 `plan`：复杂、多步骤任务先提交目标与有序步骤并随进展更新状态，简单请求直接完成）；主会话恒注入 `<subagent-guidance>`（按任务复杂度自主决定是否委派：边界清晰、自包含、需要较多独立探索或多步骤执行的子任务适合委派并给出完整背景、目标与产出要求，简单或强依赖当前对话上下文的任务直接完成；子代理看不到当前对话也不能再派生），无需新增配置项。两段均为固定常量，保证同一会话内每轮 system prompt 逐字节稳定、不破坏 prompt caching；`SubagentTool` 的 schema description 同步写明按复杂度委派。子代理不注入这两段、不暴露 `plan`；`[session] planning = false` 时主会话不注入规划指引且不注册 `plan`。同步更新 `docs/src/subagent.md`。
- **TUI Collapse 折叠面板覆盖全部工具调用、推理与子代理轨迹**：所有 `ToolResult` 与 `Thinking` 气泡统一接入默认折叠的 Collapse 面板，折叠态仅显示工具名与状态（`✓ 已完成` / `✗ 失败` / `… 运行中`），展开态显示调用结果；`read` / `write` / `edit` 展开后仅展示行数摘要（「读取 N 行」「写入 N 行」「修改 N 行（M 处）」）与路径，不显示文件内容，失败时仍展示错误描述。`Thinking` 开始时展开跟随、完成时自动折叠。`subagent` 卡片主动实时展示子会话增量轨迹、结束自动折叠，展开顺序为 `task ›` → 子agent会话内容 → `result ›` → `outcome`，不展示 session 行、轨迹不二次折叠；轨迹内写入 / 替换类工具参数与文件工具结果同步做路径 / 行数脱敏，避免文件正文重复进入对话区。渲染、行数缓存与滚动 / 点击命中共用同一份视觉行真值。新增单测覆盖行数摘要、实时与历史两路提取、空白推理过滤与面板展开 / 折叠契约。

### 修复（Fixed）

- **累计快照下不再重复插入 think 面板，空白 assistant 不再显示空卡片**：provider `MessageUpdate` 携带累计快照，此前推理完成即清空 `streaming_thinking_id`，导致同一轮助手响应的后续快照反复为同一段推理插入 `think › 已完成` 折叠面板。现将该 id 绑定到当前助手消息全生命周期，推理完成只标记 `running = false` 并自动折叠，解绑仅发生在 `MessageStart` / `MessageEnd` / `on_lagged` / `chat.clear()`，后续累计快照回写同一气泡；历史回放保留 `assistant.error_message` 以维持错误可见性。同时新增 `is_empty_assistant` 判定，对空白正文且无错误的助手消息返回 0 行，不再渲染空 `assistant › ` 卡片，渲染与行数缓存 / 滚动条 / 点击命中共用同一判定。新增多轮累计快照回归测试与历史回放空消息测试。
- **子代理轨迹内重复推理去重与空白 assistant 过滤**：`format_transcript_message` 仅输出非空白 `Text`（带 `error_message` 时保留 `error ›`）；新增按 `think ›` 段全文（含多行续行）为键的去重与空白推理占位跳过，放在 `truncate_transcript_lines` 中，使实时增量块、广播滞后重同步、历史回放与终态校准共用同一口径，字节截断也基于过滤后的文本计算。新增 `duplicate_thinking_and_blank_assistant_are_skipped_in_transcript` 与 `live_incremental_blocks_dedupe_thinking_like_full_transcript` 测试，断言实时增量与全量转录输出一致。
- **修复 musl / wasm32 发布与 CI 构建缺 std（工具链口径统一为 stable）**：`rust-toolchain.toml` 已使用 `channel = "stable"`，但 `ci.yml` / `plugin-demo.yml` / `release.yml` / `security-audit.yml` 仍安装 `1.100.0`。`dtolnay/rust-toolchain` 只设置默认工具链、不设置 `RUSTUP_TOOLCHAIN`，仓库内 `cargo` 会按 `rust-toolchain.toml` 改选 `stable`，导致装在 `1.100.0` 上的 `x86_64-unknown-linux-musl` / `aarch64-unknown-linux-musl` / `wasm32-unknown-unknown` target 在构建时找不到 std（`error[E0463]: can't find crate for 'core'` / `'std'`）。现将全部工作流 `toolchain` 统一为 `"stable"`，与 `rust-toolchain.toml` 一致，并同步更新 `AGENTS.md`、`README.md`、`README.en.md` 与 `docs/src/development.md` 的工具链口径。

## \[0.0.17] — 2026-12-25

### 变更（Changed）

- **修复：配置显式相对 `harness.root` 以配置文件所在目录为基准解析**：`ribo.toml` 显式写 `root = "."`（或任何相对路径）时，此前按**进程 cwd** 解析——配置文件本身支持从子目录向上探测命中，导致从项目子目录启动 `ribo` / `ribo-tui` 时 `.ribo/sessions` / 技能 / 插件目录指向错误位置：会话回放**静默返回空**（`load_leaf` 对缺失目录返回 `Ok(空)`，无错误无日志），表现为对话区空白、上下文统计为 `-`。现相对 root 以 `--config` 父目录 / 向上探测命中目录为基准 join；从项目根启动时基准与 cwd 一致，行为不变；`--root` 显式参数语义不变。新增回归测试 `t1c_explicit_relative_root_resolves_against_config_dir`。`ra-tui` 另在启动摘要后落盘 `resolved harness root`（config / harness_root / cwd）与回放结果 `session history loaded`（key / 条数）诊断日志，便于远程定位此类环境错位。
- **TUI 增加 TTY 预检与初始化分步探针**：`ra-tui` 启动时在进入 raw mode 前检查 stdin/stdout 是否为终端（`IsTerminal`），伪终端宿主（内嵌代理终端、管道重定向）直接报错退出并提示在真实终端运行——此前此类环境下 `ratatui` 终端初始化可能**静默阻塞**（日志止步于装配完成、无 UI 无输入、Ctrl-C 无响应）；raw mode / 备用屏 / `EventStream` 构造三步以幂等预执行加 `tui init: stepN` INFO 探针落盘，冻结时全局日志停在最后一条探针，精确定位卡点。
- **破坏性变更：TUI 运行时迁移到 ratatui-kit**：`ra-tui` 渲染与事件循环从手写 `tokio::select!` 四源循环（键盘 `spawn_blocking` task + `RawModeGuard` + 集中式 `AppState`）迁移到 `ratatui-kit 0.12.0` 声明式组件树：入口 `element!` 全屏运行 `RiboApp` 根组件，raw mode / 备用屏 / 键盘事件读取 / 帧循环由框架接管（`RestoreGuard` 恢复终端）；经 `SystemContext::set_auto_quit_on_ctrl_c(false)` 保留二段式 Ctrl-C 优雅退出（在途 stop → 等待落盘 / 2s 超时 → 二次 Ctrl-C 强退）；事件订阅、审批请求、loading 动画时钟迁入 `use_future` 常驻任务，写入响应式 `State<AppState>` 唤醒重绘（`write()` 仅在真实可变借用后通知，空闲 tick 零唤醒）。业务逻辑抽出为纯模块供门面单测与新运行时共用：`event_reducer`（`AgentEvent` → 状态映射、usage 汇总、滚动）、`command_dispatch`（`/` 命令与 Tab 补全）、`input_dispatch`（键盘三态模态分派）、`approval`（审批决策 / 授权登记）、`session_history`（历史回放 / 统计刷新 / 批处理）。`AppState.editor` 由 `RefCell<TextArea>` 改为 `Mutex<TextArea>`（满足 `State<T>: Send + Sync`）；`RootView` 手写 `Component` 桥复用 `RootLayout` 几何与 `hard_wrap` 折行真值，`dialog_width` 宽度等式不变。删除 `spawn_keyboard` / `keyboard` task / `RawModeGuard` / `App::run`（`App` 门面保留为 `#[cfg(test)]` 测试载体）；新增 `ratatui-kit` `test-util` 离屏渲染契约测试（布局等式、折行尾部可见性、侧栏阈值显隐、浮层叠加、极小尺寸）。用户可见行为不变。
- **TUI 审批弹框改用 `Modal` 基础弹层**：`ra-tui` 审批弹框从 `RootLayout` 手绘的 `Clear + Block` 浮层改为组件树中的 `ApprovalModal`（基于 `ratatui-kit` 的 `Modal`），由 `ModalTheme` 提供遮罩变暗、居中定位与弹窗区域清理，`Border` 绘制「待审批」标题边框，卡片几何与滚动窗口统一由 `view::approval_card_layout` 计算，保持原有宽度封顶 72 列、高度封顶终端、↑↓ / PgUp / PgDn / 滚轮滚动与 `overlay_scroll` 口径。`use_input_layer(open, true)` 与 `Modal(layer: Some(layer))` 配对建立独占输入层并截断背景层（含对话滚动条），根组件事件处理器改注册在 `EventScope::Current`，审批事件经 `input_tx` 交事件泵串行处理，退出等待期第二次 Ctrl-C 直走强退通知通道；决策键 y / n / s / e、改参编辑态收起与 fail-closed 语义不变。
- **`plan` 工具步骤升级为带状态的 JSON 定义，TUI 以彩色列表展示**：`plan` 入参 `steps` 由纯字符串数组升级为对象数组 `[{"title": "...", "status": "pending|in_progress|done|error"}]`（`status` 缺省 `pending`，兼容旧字符串数组），模型可随任务进展再次调用 `plan` 提交全量最新状态动态调整计划；渲染结果保持 `## 目标` / `## 步骤` 标记并追加 `[status]` 步骤标记，A1 进度注入与 A2 反思目标提取口径不变。`ra-tui` 新增 `plan.rs` 解析计划快照，`collapse.rs` 为 `plan` 工具展开态渲染 `goal ›` + 逐行着色的编号列表（未开始默认色、已完成绿色、错误红色、进行中蓝色），每次调用各自保留一份独立折叠气泡供历次计划对照；窄屏折行继承各行状态色，渲染与行数缓存同源。同步更新 `docs/src/configuration.md` 与 `ribo.toml`。
- **日志根与全局域/信任闸门解耦**：`[global]` 新增独立开关 `logs_to_global`（默认 `false`，仅从项目 `ribo.toml` 读取）。`global.enabled` 继续控制全局域发现、配置层合并与代码信任闸门（默认 `true` 不变），不再决定日志落点；默认日志写 `<harness.root>/.ribo/logs/cli.log.<日期>`，仅显式 `logs_to_global = true` 才写 `<global-dir>/logs/`，全局目录不可用时回退项目 `.ribo/logs` 并记告警。此前零配置 / 临时工作区运行只要用户全局目录存在就会自动把日志写进全局目录，现由独立开关收敛；两开关四种组合均可独立生效。四个生产入口的日志兜底参数同步从 `harness.root` 修正为 `harness.root/.ribo`（`LoadOutcome::log_fallback_root`），同步更新 `docs/src/configuration.md`、`docs/src/appendix.md`、`docs/src/global.md` 与 `ribo.toml`。
- **破坏性变更：长期记忆目录硬切到 `.ribo/memory/`**：`ra-cli` 装配层改用 `memory_dir(harness.root)`（`.ribo/memory`）初始化 `FileMemoryStore`，与 `sessions_dir`（`.ribo/sessions`）、日志目录统一收敛到内部产物目录，同时受 fs 工具 `path.internal_forbidden` 黑名单保护，避免模型读写记忆文件污染后续注入。旧布局 `<harness.root>/memory/` 不再读取、不提供迁移、不兼容；同步校准 `HarnessConfig::memory_dir` 的 CLI 语义注释，并更新 `docs/src/appendix.md` 目录树与产物表、`docs/src/configuration.md` 的 `[memory]` 落盘位置说明。
- **破坏性变更：上下文压缩切分与降级链改造**：`[compression]` 配置删除 `keep_recent_turns`、新增 `keep_recent_ratio`（f64，默认 0.25，范围 0.05–0.90，按 token 预算从尾部选择安全切点，替代按轮数保留）；`cooldown_turns` 改名 `cooldown_checks`（压缩判定频率从每回合一次改为每次请求装配一次，冷却单位随之改为判定次数）；新增 `summary_timeout_secs`（默认 120，范围 5–600，摘要候选链共享的总截止时间）。`summarizer_model` 缺省语义变更：`None` 不再退化为纯滑窗，而是使用当前主模型生成摘要（默认同模型）；显式指定的模型必须在 providers 中已注册，否则拒绝启动，运行期摘要请求失败回退主模型。旧键 `keep_recent_turns` / `cooldown_turns` 加载时输出废弃警告并被忽略。切分逻辑重写：安全切点集合为 user 边界 ∪ 工具结果到助手的边界 ∪ 序列末尾，保证 recent 部分不截断未闭合的工具调用对，滑窗回退恒从最后一个 user 边界起保留，任务目标不再被滑窗丢弃；摘要失败引入降级链——同 id 去重后依次尝试各候选模型，连续两轮内失败且窗口预判允许时延迟压缩（`Compaction` 事件新增 `SummaryDeferred` 原因），否则回退滑窗并在下一请求由 Gateway 硬预算门禁拦截超窗请求（返回 `INVALID_REQUEST`，不发出流式请求）；回合内每次迭代请求装配前都会尝试重建上下文，压缩动作在回合中间也能触发，当前回合消息不丢失。`CompactionState` 字段随改名同步（`cooldown_checks_left` / `summary_age_checks`），新增 `consecutive_summary_failures` 失败计数。摘要输入默认预算改为 `min(摘要模型窗口 70%, 可用输入预算)`，手动指定超过该上限启动即报错。同步更新 `docs/src/configuration.md`、`docs/src/appendix.md` 与 `ribo_example.toml`。
- **破坏性变更：宿主原生扩展 API 改名为原生插件，内置工具迁出 `ra-tools`**：`ra-sdk` 的 `Extension` / `ExtensionRegistry` / `RegistryParts` 改名为 `NativePlugin` / `NativePluginRegistry` / `NativePluginParts`（`Send + Sync`、`id()` / `register()` 与注册表方法签名不变，错误码仍为 `sdk.duplicate_tool` / `sdk.extension_failed`）；`examples/sdk-demo` 的 `DemoExtension` 同步改名为 `DemoPlugin`。`ra-tools` 删除 `builtin` 模块与 `register_builtin*` / `builtin_tools*` 入口，受控能力上提为 `ra_tools::fs::FsRoot`（含 `resolve_source_no_follow`、`detect_image_mime`、`check_cancel` 公开）与 `ra_tools::skill::{SkillIndex, SkillEntry}`；内置工具按 `builtin.core` / `builtin.fs` / `builtin.skills` 拆到新 crate `ra-builtin-plugins`（目录 `crates/builtin`）；`ra-agent` 的示例与单测同步把工具工厂引用从 `ra_tools::builtin` 改为 `ra_builtin_plugins::core`，并新增对应 dev-dependency。装配层改为先由内置插件占名、再与外置插件统一经 `register_host_extensions` 注册，钩子链为 `GrantHook` → 内置 → 外部 → wasm；外部插件与内置工具同名时的错误从 `tool.already_registered` 变为 `sdk.extension_failed`（原错误在 source 链）。`[tools].builtin_enabled` 默认值与语义、内置工具名称、schema、错误码、沙箱与备份边界均不变。同步更新 `docs/src/sdk-extensions.md`、`docs/src/tools.md`、`docs/src/hooks.md`、`docs/src/examples.md`。
- **开发构建提速与推送后清理**：根 `Cargo.toml` 新增 `[profile.dev.package."*"] debug = 0`，dev 构建不再为第三方依赖生成 debuginfo，缩短增量编译与链接耗时、降低 `target` 占用，工作区 crate 与 release 构建不受影响；`monk.yaml` 新增 `post-push` 钩子执行 `cargo clean`，推送后自动清理本地构建产物以释放磁盘空间，下次构建需重新编译依赖。
- **脱敏下沉与循环配置公开字段扩展**：R1 / R2 / R3 窄值级凭据脱敏 `redact_text` 从 `ra-harness::input_check` 下沉到 `ra_core::redact`（签名 `pub fn redact_text(text: &mut String) -> bool`、`MAX_TEXT_SCAN_BYTES = 64 KiB` 与规则阈值不变，仅修正重复脱敏时的返回值以准确反映是否发生替换）；`ra-core` 新增已在 workspace 的 `regex` 依赖，`ra-harness` 同步移除 `regex`（注入检测仍为短语表子串匹配）。`ra_agent::types::LoopConfig` 新增 `reflection` / `tool_notes` 两个公开布尔字段与 `with_reflection` / `with_tool_notes` builder（均默认 `false`），`LoopReport` 新增公开字段 `reflections: usize`；`BaseAgent` 抽出公共 `LoopConfig` 装配函数供 `prompt_messages` / `continue_run` 共用，对 `SessionKind::Subagent` 强制关闭 `planning` / `reflection` / `tool_notes`，覆盖装配层注入值。
- **上下文统计口径与 TUI 刷新时机**：`CompactionStats.current_tokens` 改为在每次实际 LLM 请求发出前按该次请求最终的消息与 system prompt 更新，覆盖工具循环各轮、规划与反思的临时指令以及排队注入消息；`total_tokens` / `compressed_tokens` 继续在 `HarnessContext::build` 压缩装配时写入。system prompt 估算函数 `estimate_prompt_tokens` 从 `ra-harness` 下沉到 `ra_core::message`，两处共用同一口径。`ra-tui` 每批事件处理后读回会话统计，侧栏在回合进行中随轮次更新，不再等到终态才跳变；估算口径与压缩触发、预算判定均不变。
- **上下文三态展示措辞校准**：TUI 侧栏将原「总量」标签改为「压缩前」，CLI `/status` 输出改 `ctx: messages=… | compressed=…% | current=… (…)`，并同步校正相关字段注释与 `docs/src/repl.md`。原「总量」容易被误解为会话累计用量或含 system prompt 的上下文总占用；实际 `total_tokens` 是本次装配中压缩前可见消息序列的估算（会话转录 + 本轮输入，不含 system prompt 与工具 schema），`compressed` 是被摘要替代的 prefix 占压缩前的比例，`current` 则是 system prompt（含摘要注入）加压缩后请求消息的估算及窗口占比。统计数值、估算口径与压缩触发条件均不变。
- **收紧 `read` 工具单次输出上限**：内置 `read` 的行数上限由 1000 降到 400、字节上限由 256 KiB 降到 32 KiB（先到者生效），并在工具描述中写明上限与 `offset` 分页续读。此前单次数十 KiB 的大文件读取会把消息估算顶高、频繁触发上下文压缩，且超过凭据脱敏的 64 KiB 扫描阈值会跳过脱敏；收紧后单次结果低于脱敏阈值，长文件由模型按分页读取。续读提示与 `details.showing_lines` 保持一致，同步更新 `docs/src/tools.md`。
- **规划改为按需 `plan` 工具**：`[session] planning` 不再触发每回合强制前置规划，改为控制是否向模型注册 `plan` 工具，由模型按任务自行决定是否规划；简单请求不再多一次 LLM 调用，也不再产生规划期额外的消耗、修复重试与取消分支。工具入参沿用 `goal` + 非空 `steps` 的固定 schema（由工具管理器统一校验），结果渲染为目标与步骤的 Markdown 作为普通工具结果进转录。删除回合前规划阶段 `plan_phase` / `PlanOutcome` / `PLAN_INSTRUCTION`，`ra_agent::planning` 模块公开并提供 `PlanTool` 与 `plan_markdown_text`，A1 进度注入与 A2 失败重规划因此同时识别 `plan` 工具成功结果与旧转录中的纯文本助手计划；子代理工具白名单不含 `plan`。同步更新 `docs/src/configuration.md` 与 `ribo_example.toml`。

### 新增（Added）

- **模型输出上限显性化与连续截断收敛**：`[[providers.models]]` 新增可选 `max_tokens`，经 `LoopConfig` / `BaseAgent` 注入 `StreamOptions.max_tokens` 下发到请求体（字段名受 `compat.max_tokens_field` 控制），并作为发送前硬预算门禁的输出预留；缺省沿用提供方默认，原有请求行为不变。聚合器在工具参数 JSON 被输出上限截断时保留 `StopReason::Length` 而非静默兜底空对象，循环回灌「分块写入」引导并在连续三轮截断后以 `agent.repeated_truncation` 收敛，避免空参数反复触发 schema 校验失败、空耗输出额度。同步更新 `docs/src/configuration.md` 与 `docs/src/appendix.md`。
- **轮次中的人类参与（`ask_user` 工具）**：主会话固定注册 `ask_user`（子代理不可用），模型对方案或需求边界不确定时可提交 `question` 与可选 1–9 条 `options` 向用户提问；选项模式由宿主强制追加「自定义（输入你的需求）」项（与模型自带同名项去重），用户可键入自己的需求，无选项时直接自由输入。复用现有审批挂起机制与 `ApprovalChannel::ask`：TUI 以 `Modal` 基础弹层渲染提问卡片（`1`–`9` / `0` 选预设项，`c` / `e` 或自定义项序号进入弹框内输入，`Enter` 提交、`Esc` 退回选项，自由输入直达编辑态）、CLI REPL 支持序号与自定义文本、RPC 与 HTTP 分别新增 `answer` 动作与 `human_question` 帧。回答作为工具结果回灌模型；当前上下文已有计划且 `planning = true` 时主循环追加重新规划指令，提示模型据此再次调用 `plan` 提交完整步骤与最新状态。非交互形态无通道 / 超时 / 通道故障 / 空回答均降级为「自行决策」文本不触发失败熔断，取消返回 `tool.cancelled`；同一工具批内串行执行避免并发抢占模态输入层。同步更新 `docs/src/hooks.md`、`repl.md`、`cli.md`、`server.md`、`configuration.md` 与 `ribo.toml`。
- **TUI 对话区滚动条**：对话区右侧新增独立 1 列竖向滚动条，滑块按可视行数占折行总行数的比例定位，与 ↑↓ / PgUp / PgDn 及粘底滚动同步；内容不足一屏时该列留白。文本有效宽度相应减 1 列，`RootLayout::dialog_width`、行数缓存与滚动上限按同一口径调整，保证折行估算与实际渲染一致。
- **TUI 鼠标捕获、滚轮、滚动条拖拽与文本选区**：进入 raw mode 后显式发送 `EnableMouseCapture`，正常退出、超时强退与 panic hook 共用的终端恢复入口同步发送 `DisableMouseCapture`，避免退出后终端残留捕获状态。键鼠读取 task 将滚轮映射为对话区逐行滚动，将左键按下 / 拖动 / 松开映射为右侧滚动条的点击定位与滑块拖拽（点击滑块保留抓取点、点击轨道使滑块中心吸附指针，水平移出轨道列仍保持拖拽，触底恢复粘底跟随），并将普通鼠标移动用于滑块 / 轨道悬停高亮（仅悬停档位变化时重绘）。滚动条几何与命中检测共用同一套以「行」为单位的公式，与渲染严格对齐。对话区与输入框支持按住左键拖选文本（按显示列切分 Span 并反色高亮，输入框坐标逆映射回 TextArea 选区），`Alt+C` 通过 OSC 52 把选中文本写入终端剪贴板；对话区选区在滚动或内容行数变化后自动失效。滚轮与拖拽与 ↑↓ / PgUp/PgDn 共用同一偏移状态，审批浮层挂起时不操作对话区。同时修正粘底态首次上滚的起点与滚动上限的视口高度口径，同步更新 `docs/src/repl.md` 的鼠标与翻页说明。
- **编码场景配置与按插件 id 启停原生插件**：`[tools]` 新增 `enabled_plugins`（原生插件 id 完整白名单，缺省为全部注册、`[]` 为全部不注册）与 `profile`（预置 `coding` = `builtin.core` / `builtin.fs` / `builtin.skills`），两者同时配置时以 `enabled_plugins` 为准并记告警，未知 profile 与未知 id 只记告警不拒绝启动。白名单作用于内置与外部全部原生插件，wasm 插件不在范围内，且只决定工具注册、不是权限或信任域边界；`builtin_enabled = false` 时内置 id 不进候选，外部插件仍可按 id 注册。`FsRoot`、`SkillIndex` 与 fs 挂载校验按入选插件解耦构造，关闭 `builtin.fs` / `builtin.skills` 时不再要求挂载或技能目录有效。新增可跟踪模板 `config/coding.toml`，含按需 `plan` 工具、编码 profile、输出截断、输入侧防护与六个文件修改工具的人工审批规则；同步更新 `ribo_example.toml`、`docs/src/configuration.md`、`docs/src/appendix.md`、`docs/src/tools.md` 与 `docs/src/introduction.md`。
- **失败请求体落盘排障开关**：`ra-provider` 的 HTTP 建流骨架支持环境变量 `RIBO_DUMP_FAILED_REQUEST_DIR`，默认关闭；设置后仅在提供方返回非 2xx 时把该次请求的原始 body 写到指定目录（文件名含时间戳、进程号、状态码与模型名），日志只记路径。请求头（含鉴权密钥）与成功请求不落盘，落盘失败只记告警、不改变原有建流错误语义。同步更新 `docs/src/cli.md`。
- **TUI 事件批次统计刷新契约测试**：`process_event_batch` 从 `run` 主循环事件分支抽取为可测方法（行为不变：批内已排队事件一次应用、统计每批只读回一次）。新增两个契约测试：事件写入统计后下一批刷新可见——真实 mock 回合结束后侧栏三态与 harness 读数一致、冷启动零值不再残留；一个批次含回合全程多类事件——气泡齐全、`AgentEnd` 复位 Idle、统计单次刷新即为最新请求视图。`ra-tui` 新增 `ra-provider` dev-dependency（`MockStep` 脚本驱动真实请求路径）。
- **`NativePluginContext` 与 `ra-builtin-plugins`**：`ra-sdk` 新增带 `#[non_exhaustive]` 与私有字段的 `NativePluginContext`（`Option<Arc<FsRoot>>` / `Option<Arc<SkillIndex>>`，`pub fn new` 与两个 `Option<&Arc<...>>` getter），并重导出 `FsRoot` / `SkillIndex`；上下文只由 `ra-cli` 构造并注入三个内置插件，`NativePlugin::register` 不接收上下文，外部插件拿不到宿主受控能力实例。新 crate `ra-builtin-plugins` 提供 `BuiltinCorePlugin` / `BuiltinFsPlugin` / `BuiltinSkillsPlugin` 及其单测（含 `None` 上下文的 panic 语义与 Arc 共享断言）。
- **新增 `ra-config` 统一配置层**：配置模型、分层加载与合并、字段级来源追踪、配置文件与全局域目录发现、`auth.toml` 凭据与项目代码信任数据从 `ra-cli` 拆到新 crate `ra-config`，使配置读写不再牵入 REPL 与运行时装配。`ra-cli::config` 保留为兼容门面并重导出全部配置 API，现有 `ra_cli::config::*` 路径继续有效，`ra-tui` 的纯配置引用已直接切到 `ra_config`（仅装配入口仍走 `ra_cli::config::assemble`）；运行时装配（`assemble.rs`）与授权钩子、审计日志（`grants.rs`、`audit.rs`）仍留在 `ra-cli`，保证配置层不反向依赖运行时 crate。跨层共享的重试、会话轮次与 checkpoint 默认值下沉到 `ra_core::defaults`，由 `ra-config`、`ra-provider`、`ra-agent` 共用同一真值，消除常量漂移。配置字段、加载优先级、错误码与密钥不落日志、文件权限、原子保存、信任边界等安全语义均不变。同步更新 `README.md`、`README.en.md` 与 `docs/src/configuration.md`、`docs/src/development.md`、`docs/src/SUMMARY.md`。
- **C2 推理能力增强（A1 进度注入 / A2 失败重规划 / B 反思阶段 / C 工具失败经验）**：`[session]` 新增 `reflection` 与 `tool_notes` 两个布尔开关（均默认 `false`），与既有 `planning` 独立可组合。A1 在历史转录存在已落库计划且其后已有消息时追加临时进度判断指令；B 在连续 3 个失败工具批次或剩余轮数 < 10 且本回合已有失败批次时插入一次结构化反思，复用 1000 token 预算预留阈值、单回合最多 2 次、失败降级直通、取消透传；A2 在 `planning && reflection` 且 `plan_ok = false` 并带 `revised_steps` 时按计划既定格式追加修订计划并保留旧计划；C 在会话内存中按 (工具名, 脱敏摘要 ≤ 120 字符) 去重计数记录失败经验（容量 20），成功按工具名清除本工具历史条目。所有反思与笔记文本落库 / 注入前经 `ra_core::redact::redact_text` 脱敏；A1 / C 临时段在 `HarnessContext::build` 返回前追加（顺序「进度指令 → 失败经验」），不进转录、不改 system prompt、不参与压缩，子会话跳过这两段但保留输入侧防护与压缩。`Session` 新增公开方法 `record_tool_failure` / `clear_tool_notes` / `tool_notes_summary`（私有 `Mutex` 内存表，不序列化、不落盘、不跨会话），`HarnessContext` 新增 `with_reasoning(planning, tool_notes)`，均由装配层从同一份 `[session]` 配置接线；不新增错误码、不改 provider thinking 透传、不改子会话落盘与结果提取规则。同步更新 `docs/src/configuration.md` 与 `ribo_example.toml`。

### 修复（Fixed）

- **工具参数校验与运行诊断修复**：JSON Schema 校验在根节点不再输出多余冒号；`ToolManager` 在校验前拦截混入 `<tool_call>` / `<arg_key>` / `<arg_value>` 模板标记的上游污染参数，避免被误报为沙箱越界；`FsRoot` 越界错误细分出词法 `..` 逃逸、越界绝对路径与规范化祖先越界原因，保留稳定主句以便兼容既有匹配；`SkillsLoader` 区分扫描根不存在（`RootMissing`）与读取失败（`ListFailed`），装配日志按级别分诊并打印原因、扫描根绝对化；回合结束日志标明 `tokens_processed` 为逐轮累计口径，避免与压缩窗口占用混淆。
- **无实质推理内容时不再显示 think 折叠行**：部分提供方在工具调用轮会产出纯换行的 `Content::Thinking` 占位块（如 `"\n"`），此前 TUI 仅判 `is_empty()` 会为其建立空白 `Thinking` 气泡并显示 `think › 已完成` / 「无推理内容」。现实时流、终态补建与历史回放统一经 `thinking_text` 过滤纯空白推理块，无内容时不建气泡；`finish_thinking_bubble` 对终态空推理直接移除气泡，子代理轨迹同步跳过空白 `Thinking` 块。
- **修复 Linux 下 `copy` 备份目录创建编译失败**：`create_backup` 的 `#[cfg(unix)]` 分支调用 `std::fs::DirBuilder::mode(0o700)` 时误导入 `PermissionsExt`、漏掉提供该方法的 `DirBuilderExt`，导致 Linux CI 报 `E0599`，而 Windows 本地因不编译该分支未暴露；现改为导入 `DirBuilderExt`。Unix 创建时即带 0700 权限与备份文件 0600 收紧语义均不变。
- **`rm` 与 `move` 的源路径不再跟随符号链接**：两者此前用写入类解析，末段 `canonicalize` 会把符号链接解到目标，删除 / 移动实际作用在目标文件上，链接本身残留为断链。现改用 `FsRoot::resolve_source_no_follow` 解析源路径，与 `copy` 的处理一致：操作对象是链接自身，目标文件与其内容不受影响。只读域拒绝、词法越界与父目录物理归属校验均不变。
- **REPL 集成测试在 CPU 争抢下误报「回合未收敛」**：`wait_until` 原以固定 10_000 次协程让出为预算，而协程让出不消耗真实时间，高负载时预算在毫秒级内空转完，`tokio::fs` 的阻塞池线程尚未拿到时间片，三个依赖 REPL 收敛的用例会一起超时。现改为真实时间预算（10 秒）并在每轮额外让出一次 OS 线程；轮询方式保持不变，暂停的虚拟时钟仍不会被推进，断言语义不变。
- **TUI 全局键盘事件日志降噪**：TUI 全局键盘事件处理器与事件循环的按键接收处都在每次按键时输出 info 级日志，正常使用会把日志文件刷满；现均降为 debug，仅在开启 debug 级日志时输出。按键转投递、消费与分派语义不变。
- **TUI 移除重复的终端初始化**：入口在进入 kit `fullscreen()` 前手动执行了 `enable_raw_mode`、`EnterAlternateScreen` 与 `cursor::Hide`，而 `fullscreen()` 内部的 `ratatui::init` 已启用 raw mode 并进入备用屏；其中手动隐藏光标没有任何对应的恢复动作（`RestoreGuard` 只关闭 raw mode 与退出备用屏），退出后可能残留隐藏光标与不匹配的终端状态。现删除这几步手动初始化，终端生命周期完全交由框架，仅保留进入前的日志探针。

## \[0.0.16] — 2026-12-23

### 变更（Changed）

- **注释与文档文风清理**：全仓源码注释与 `docs/src` 文档清理汇报腔句式——删除注释与文档中对设计任务编号、评审编号、验收标记的出处引用（如「设计决策 N」「ai_00XX」「（验收红线）」「v3 起」），去掉正文中的状态装饰符号，改写破折号加括号层层嵌套的长解释句，精简明显冗余的重复说明。全部为注释与文档文字调整，不改代码逻辑、配置字段与错误码；权限、重试、边界等技术语义逐条保留。

### 新增（Added）

- **输入侧脱敏覆盖工具结果正文**：此前 `[input_guard].redaction` 只对工具结果 `details` 做敏感键名匹配，`read` / `grep` 返回的敏感内容多数落在 `content` 正文里，按键名脱敏抓不到，可能随上下文送入模型。现对 `ToolResult.content` 的文本块增加窄值级凭据脱敏：按 R1（`sk-` / `pk-` 前缀 20–128 字符）、R2（`Bearer` 后 16–256 字符）、R3（`x-token` / `api_key` / `password` / `token` 独立键名显式赋值 8–256 字符）将凭据值替换为 `[REDACTED]`，只替换值不替换键；单块扫描上限 64 KiB（UTF-8 字节数），超限跳过扫描并记 warn（只记块长度），超限块不脱敏为已知性能边界。用户消息正文与不满足阈值的短串仍保持原样；`result.redacted` 改为 `details` 或 `content` 任一发生替换即为真，注入命中标记与规则列表仍只由注入检测产生。脱敏只作用于送入模型的上下文副本，会话转录、工具参数真值与 system prompt 都不改变（后者保证 prompt caching 命中）。同步更新配置示例与配置文档。

### 修复（Fixed）

- **安全修复：`copy` 不跟随源文件符号链接，同时修复 Linux CI 回归测试**：Unix 覆盖失败回归测试此前以断链符号链接作为源，期望复制阶段读源失败后从备份恢复并返回 `tool.exec_failed`。但沙箱路径校验会对末段符号链接做 `canonicalize`，Linux 下链接目标不存在即报错并被统一映射成 `tool.invalid_arguments`，请求在备份建立前就被拦掉；Windows 分支改用共享锁构造，本地因此测不出。现 `FsRoot` 提供不跟随末段符号链接的源路径解析（只读域、词法归一化与父目录物理归属校验均保留），`copy` 据此解析源路径并在发现符号链接源时返回 `tool.exec_failed`，与工具声明的「不跟随符号链接」一致，也堵住了跟随符号链接读到沙箱外内容的口子。回归测试改为 Unix 用 000 权限、Windows 用共享锁两套构造，均在备份建立后触发复制失败并验证原目标恢复；另补符号链接源拒绝与外指父目录越界用例。
- **安全修复：Webhook 网络错误日志不再携带完整 URL，SSRF 判定补齐 IPv4-mapped IPv6**：网络错误此前直接以 `err.to_string()` 记 debug 日志，reqwest 的错误描述附带完整请求 URL，query 中的鉴权值存在外泄风险；现剥离 URL 后只记不含地址的错误描述与目标 host。`is_restricted_addr` 的 IPv6 分支原先只判 `::1` / `::` / ULA / link-local，双栈内核下 `::ffff:127.0.0.1`、`::ffff:169.254.169.254` 等 IPv4-mapped 形式可绕过私网判定直连内网与元数据服务；现先经 `to_ipv4_mapped()` 归一化再复用 IPv4 规则，装配期校验与投递前复验同时生效。补错误文本去 URL、mapped 私网与 CGNAT 判定、公网 mapped 放行以及 `allow_private_hosts = true` 跳过复验的行为测试；示例配置补 `[input_guard]` 注释段，域内指令来源注释收敛为 `global` / `project`。
- **安全修复：`copy` 覆盖备份迁移到系统临时目录并收紧权限**：备份文件此前与目标同目录（`{name}.ribo-copy-backup-{nanos}`），进程在「已备份、未提交」窗口被强杀时备份残留用户工作区，且备份权限完全继承目标文件，目录内其他用户可读。现备份写到系统临时目录的工具私有子目录（`ribo-copy-backup-{pid}-{nanos}`，`create_dir` 创建防碰撞与符号链接抢注），Unix 下创建即 `0700`、备份文件显式收紧为 `0600`（`tokio::fs::copy` 保留源权限，不能只依赖目录位），恢复目标时回写原权限位避免连带改写；覆盖成功与恢复成功后清理临时备份，清理失败保留残留并记 warn（只记临时路径与错误）。强杀残留落在系统临时目录、不再污染工作区；Windows 依赖当前用户临时目录隔离（不设只读属性，避免清理失败），`TEMP` 被重定向到共享目录或多用户共用同一临时目录的环境不适用，边界已写入工具文档。测试补目标目录无备份残留、临时备份成功后清理、Unix 目录 / 文件权限与恢复权限回写、Windows 备份不带只读属性等断言。
- **规划期取消补发 `AgentEnd` 终态事件**：规划阶段被取消（`plan_phase` 的取消透传路径）时回合在 `AgentStart` 之后直接返回错误，不发射 `AgentEnd`——TUI 的 turn 永久停留在 InFlight（复位依赖 `AgentEnd`），Webhook 计时表中的会话条目滞留。现该路径补发 `AgentEnd`（`Aborted`、空消息列表），与循环内六处终态发射点共同保证一次运行恰好一次终态收敛；扩展规划取消测试断言事件序列以 `AgentEnd` 收尾。

## \[0.0.15] — 2026-12-22

### 修复（Fixed）

- **升级 wasmtime 50.0.4 → 50.0.5（安全修复）**：RustSec 披露三个漏洞——`table.copy` / `table.fill` / `table.init` 反同步原生栈指针可让 guest 破坏宿主内存（RUSTSEC-2026-0692，高危）、嵌套 Wasm 入口在异步 fiber 上取得新栈上限可中止宿主（RUSTSEC-2026-0691）、跨线程 GC 漏掉 Wasm 栈根导致宿主 panic（RUSTSEC-2026-0693）。wasm 插件运行环境随依赖升级修复，同时把 serde 系与 `pin-project-lite` 从被 yank 的版本移到相邻补丁版。锁文件内 50.x 补丁升级，`wit-bindgen` 绑定与插件 ABI 不变。

## \[0.0.14] — 2026-12-21

### 新增（Added）

- **子代理派生（subagent 工具）**：父 agent 现在可以把自包含子任务派生给子代理——模型调用 `subagent` 工具后，子代理在独立会话里跑完整回合（含工具循环），把最后一条有文本的助手回复折叠成工具结果回灌父会话，`details` 携带子会话 key 与 `outcome`（completed / aborted / failed）。「子任务没干成」以 `outcome = failed` 的成功结果回灌供父模型自我修正，只有派生前提不满足（父会话缺失、子会话创建失败等结构性失败）才报 `agent.subagent_error` 错误结果。隔离边界：子会话 key 形如 `{父key}/sub/{run_id}/{调用id}`（run_id 缺失用进程内序号 `norun-{n}` 兜底），按 `kind = subagent` 过滤不进用户会话列表（按 kind 而非子串匹配，用户自定义含 `/sub/` 的键不受影响）；预算与父会话共享同一份用量账本，子任务消耗计入父熔断；工具集是父 `ToolManager` 的白名单过滤视图（`FilteringToolProvider`），钩子、风险策略、审批、熔断与截断全部继承且不绕过；`subagent` 不在白名单内，嵌套派生入口层不可达（深度固定 1）；父取消经 `ctx.signal()` 联动中止子会话取消根，子取消不影响父；子回合事件进子会话频道（父全局广播看不到），审批通道与父共用同一实例。落点：`ra-agent` 新增 `SubagentRunner` trait / `SubagentTool` / `SubagentRuntime`（runner 强引用挂应用顶层状态、工具持 `Weak`，无强引用环）/ `FilteringToolProvider` / `BaseAgent::with_session_event_hub` builder；`ra-harness` 新增 `Harness::prompt_messages_with_attribution`（与 `prompt_messages_from` 共用同一落盘实现）、`JsonlSessionStore::ensure_meta` / `session_meta`；`ra-cli` 装配期按晚注册顺序接进父 `ToolManager`（`register` 为 `&self`，Arc 共享后注册），`Session` 加 kind / parent 字段并由两个生产实现覆盖 `get_or_create_with_usage` / `list_with_meta` 读真实类别（子会话首行 meta 写 `kind=subagent`，冷启动回放恢复，不被落盘路径覆盖成 User）。子回合产出与父会话同套 JSONL 存储、可回放。第一版只在 CLI 装配（服务模式不启用），UI 只展示 subagent 工具调用事件，不订阅子频道。新增文档「子代理」页。

### 变更（Changed）

- **会话文件改用 hash 分片命名（破坏性变更）**：此前会话文件以编码后的会话键命名（`{sessions_root}/{encoded_key}.jsonl`），键含 `/` 或超长时要转义与截断，路径与键强耦合。现改为 `{sessions_root}/{hash前2}/{hash}.jsonl`，hash 取会话键的 blake3 值（64 位小写十六进制），原始键写入首行 `type=meta` 记录（新增 `kind` / `parent_session_key` 字段，第一版固定为 `user` / `null`）。消息记录格式与回放语义不变，写锁键从编码名改为 hash。公开类型 `SessionKeyCodec` 随之删除。**升级影响**：旧布局文件不再被读取、列举或迁移，新程序不会覆盖或删除它们，只是不再可见；升级前需用旧版本导出转录或自行备份。
- **`SessionProvider` 新增两个方法（破坏性 trait 变更）**：新增 `get_or_create_with_usage(key, usage, kind, parent_session_key)` 与 `list_with_meta()`，前者用于子会话共享预算并标记会话类别，后者返回会话键及元数据。两个方法都带默认实现（回退到 `get_or_create` / 合成 `user(key, 0)`），现有实现无需立即改动，但生产实现应覆盖以启用对应能力。`ra-agent` 新增 `SessionKind` / `SessionMeta` 导出类型与错误码 `agent.session_hash_collision`。

### 修复（Fixed）

- **超长回合逐轮落盘，中途崩溃不再丢失全部产出**：回合产出此前在回合结束后一次性追加落盘（软阈值 checkpoint 默认 10 MB / 50 轮，实际长回合几乎从不触发），22 分钟的回合中途进程崩溃即丢全部转录。现 `CheckpointPolicy` 默认改为每轮落盘（`DEFAULT_MAX_TURNS = 1`、`DEFAULT_MAX_BYTES = 0` 关闭字节触发），轮次边界经 `RunPersister` 把截至当前的产出增量写入转录：`JsonlSessionStore` 新增运行链状态（按 `(key, run_id)` 记录落盘进度）与 `append_run_progress` / `begin_run_chain` / `end_run_chain`，重复传入已落盘前缀自动跳过、跨批次续接 parent 链，不产生重复记录；回合收尾只补剩余增量与 `run_end` 闭合标记，错误补写同走增量口径。崩溃最多丢当前一轮产出；显式配置 `checkpoint_max_bytes` / `checkpoint_max_turns` 可节流（`0` 语义不变），两个都为 `0` 时回到回合级批量落盘。
- **会话 `meta.created_at` 改为会话创建时刻**：用户会话首行 meta 此前随首次消息落盘写入，`created_at` 实际取首次 append 时刻而非会话创建时刻——与子会话 `ensure_meta` 的派生时刻口径漂移，同字段两种语义（实测差约 20 分钟）。现 `get_or_create` 物化会话即写首行 meta，`created_at` 取会话创建时刻；已有 meta 的会话（冷启动回放、子代理标记）幂等跳过不被覆盖，meta 写入失败只告警（转录落盘路径仍有建文件兜底）。
- **消息记录 `ts` 逐条取消息产生时刻**：批量落盘的 `type=message` 记录此前统一取 append 时刻，一次收尾落盘几十条消息 `ts` 全同，回放时间线无法还原真实节奏。现每条记录 `ts` 取消息自身 `timestamp`；`ra-core` 新增 `Message::timestamp()` 统一取值（三类消息字段位置不同）。
- **`cleanup_expired` 不再误删并发新建的会话**：清理按内存快照差集删文件时，另一个线程可能刚通过 `get_or_create` 重建同名会话。现删除前在冷启动锁内复查内存，会话已重建则跳过删除。

## \[0.0.13] — 2026-12-17

### 新增（Added）

- **宿主侧原生扩展 SDK（第 31 项）**：此前外部 crate 要给宿主添加工具或钩子，只能改宿主内部模块或经 `ToolManager` 的内部路径，公开 API 没有统一注册入口。新增 `ra-sdk` crate（`crates/sdk`）：`Extension` trait（`id()` / `register()`）+ `ExtensionRegistry`（`add_tool` / `add_hook` / `len` / `is_empty` / `into_parts`），工具 id 即 `schema().name`，同名重复注册报 `sdk.duplicate_tool`；钩子无 id、不去重、按注册顺序执行；`into_parts` 一次性消费，注册表只依赖 `ra-core` / `ra-tools`，不引入第三方依赖。装配接线在 `ra-cli`（`assemble_with_extensions` 新增宿主扩展参数）：逐扩展构建注册表并接进 `ToolManager`，注册顺序即扩展列表顺序，错误码 `sdk.extension_failed` 带扩展 id 与失败步骤归因、原始错误经 source 链保留；`Agent` 不直接持有 provider 或扩展（D2 约束）。与 wasm 插件（`ra-plug-pdk`）边界写明：原生扩展编译进宿主进程走普通 trait，wasm 插件面向 guest 侧组件 ABI，两套体系不合并。示例 `examples/sdk-demo` 为真正的外部 crate 视角（仅依赖公开 API），随 `cargo test --workspace` 覆盖；文档新增「原生扩展」页并同步示例导览与工具钩子页。不做运行时动态加载 / 卸载，第一版只在装配期静态注册。

- **请求侧 prompt caching（第 24 项）**：此前只解析响应里的缓存用量，不主动下发缓存控制。现 `[providers.compat].prompt_cache`（默认 `false`）开启后，Anthropic adapter 在 system prompt 的 content block text block 上附 `cache_control: {"type": "ephemeral"}`（5 分钟档）——标记必须落在 block 上，放消息顶层或字符串形态会被服务端静默忽略；同一会话 system prompt 未变化时第二轮命中缓存，降低重复输入的 token 成本。OpenAI 系 adapter 无对应能力，开关开启时静默跳过（debug 日志）。Anthropic 用量解析补 `cache_read_input_tokens` / `cache_creation_input_tokens`：`input` 保持 `input_tokens` 原值（Anthropic 语义不含缓存，不从 input 扣减），`total_tokens` 保持 0（API 不上报总量），`context_tokens()` 走分量求和兜底。请求级 `StreamOptions.cache_control` 为可选覆盖位，未设置时由 compat 开关决定。配置默认关闭，未配置的 provider 请求体逐字段不变。
- **`[memory].extractor = "llm"` 模型记忆提取器**：此前该字段虽接受 `llm` 字符串，但只有 `rule` 真正生效，填 `llm` 时只打一条告警就静默退回规则提取，用户以为启用了模型提取而实际没有。现新增 `LlmExtractor`，在回合闭合后复用结构化输出通道调用主模型，一次性从本回合用户消息中提取稳定偏好、身份与事实，能覆盖规则句式识别不到的隐含表达；输出按来源消息序号映射回原始下标生成确定性 id 与时间戳占位，与规则提取器共用同一 Store 和水位。模型调用失败、输出不合规或序号越界都不阻断用户回合：失败保留投影水位、下次启动重试，越界条目跳过，非法取值由配置解析层降级为 `rule` 并告警。默认仍为 `rule`，不产生额外模型调用。配置模板与文档同步说明。
- **Webhook 终态事件投递（第 29 项）**：此前事件只在进程内 fan-out 与 SSE，没有主动 HTTP 外发，CI / 告警系统拿不到回合结束信号。新增 `[webhooks]` 配置段（CLI 单次运行与 serve 均生效），`AgentEnd` 经与插件订阅平级的独立 egress 通道、由后台任务按端点并发投递到外部 HTTP 端点。payload 固定白名单五个字段（`event` / `session_key` / `timestamp` / `status` / `stats` 纯统计），不携带消息正文、工具参数与模型名，杜绝数据外泄口。投递失败不阻塞主流程：网络错误与 5xx 按端点配置重试（指数退避 + 抖动，封顶 30s），4xx 不重试，重试耗尽记 warn（session key、host、错误类型，不落完整 URL 与 token），不做离线补发。安全边界：URL 装配期只接受 `http` / `https` 并解析复验地址（`allow_private_hosts` 默认 `false` 拒绝私网 / 回环 / 链路本地，防 SSRF），且每次投递前重新解析复验 IP（防 DNS rebinding，失败即丢弃）；HTTP 客户端关闭重定向（跟随重定向可绕过 IP 复验）；鉴权只做静态 bearer（`auth_token` 支持 `$ENV` 展开，不落日志），**不做 HMAC 签名与防重放**，跨信任域投递另行评估。有界队列满载丢最旧并记 warn；多会话投递互不串话（payload 按 `session_key` 区分）；端点配置进程级，serve 多租户共享同一组端点。URL / 地址 / `$ENV` 非法装配期报 `config.invalid_webhook` fail-fast。配置文档与模板同步。
- **输入侧注入检测与内容脱敏（第 30 项）**：消息进入模型上下文之前做一次敏感字段脱敏与注入模式检测，避免敏感值直接送进 LLM，并让常见提示注入样本有确定处置路径。脱敏纯函数从 `ra-cli` 审计下沉为 `ra-core::redact`（`is_sensitive_key` / `redact_sensitive`，审计摘要与输入侧共用同一敏感键口径，新增敏感词单点生效）；`ra-harness` 新增 `input_check` 模块，`ContextProvider::build` 在 UI-only 过滤后、压缩前对上下文副本执行检测——脱敏只对结构化 JSON 展示值（工具结果 `details`）按敏感键名替换为 `<redacted>`，不改变对象结构、不写回会话转录、不触碰工具参数执行真值（schema 校验不受影响）；注入检测第一版纯规则（指令覆盖 / 伪装系统角色 / 密钥外传三类最小短语集，覆盖 user 文本与工具结果文本——工具回显是间接注入向量），命中只记 warn 日志（记规则 ID 不记正文），不拒绝输入。检测结果只做运行时标记与日志，不改消息结构、不向系统提示追加任何文本（追加会随命中结果逐轮变化，破坏 system 段 prompt caching；集成测试断言命中与否 system prompt 逐字节相等）。助手消息不做处理。新增 `[input_guard]` 配置段（`redaction` / `injection`，默认全开）。边界写明：按键名脱敏不扫描正文，值里裸写的敏感内容抓不到；误报漏判存在，处置为标记 + 日志、误判代价可控。

### 变更（Changed）

- **全仓公开项中文文档注释补齐（第 32 项）**：以 `missing_docs` lint 逐 crate 严格扫描定位缺口，补齐约 110 处手写公开项的文档注释——覆盖 `ra-provider`（OpenAI 子模块声明、降级目标变体字段）、`ra-tools`（钩子决策变体字段）、`ra-agent`（checkpoint 默认常量）、`ra-harness`（记忆记录与查询、回放事件与界标视图、投影载荷，最大缺口来源）、`ra-cli`（子命令枚举、装配输入字段、按工具截断配置）、`ra-server`（稳定错误码、错误 envelope、查询参数）。均为注释补充，不改任何函数签名与运行逻辑。`wasmtime::component::bindgen!` 生成的绑定模块属生成代码无法逐项注释，以带说明的模块级 `allow(missing_docs)` 豁免（仅影响临时严格扫描，默认编译不受影响）；修复一处公开文档链接私有类型产生的 rustdoc 告警，并把一处「契约见 trait 文档」的模糊指引改为指向代码符号的标准链接。注释中不再有设计文档编号类出处说明。

- **`AgentEnd` 事件新增 `outcome` 字段**：此前 `AgentEvent::AgentEnd` 只携带新增消息，失败语义只存在于 `LoopReport.outcome` 且不随事件投递，headless JSON 与 webhook 消费者无法区分成功与失败。现 `AgentEnd` 携带 `outcome`（`completed` / `aborted` / `failed`，与 `LoopReport.outcome` 同源），全部发射点（含轮次超限与预算熔断的补发路径）统一填写；`events_json` 的 `agent_end` 输出随之多一个 `outcome` 字段。新增字段的兼容性变更：旧消费者忽略未知字段即可；变体集合与顺序不变，失败不是独立事件。

- **`[memory].extractor` 从 `string` 改为 `rule` / `llm` 枚举**：字段不再是任意字符串，装配期不再做字符串合法性校验，改由 schema 的 lowercase 枚举解析；这是本次支持 `llm` 取值的配套调整，不保留对旧写法的兼容（非法值按配置层既有行为降级为默认值并告警）。

### 修复（Fixed）

- **`[budget]` 负值与 NaN 静默当作不限额**：三个限额字段此前没有非负校验，而熔断判断用 `> 0`，填负值会静默变成「不限额」，用户以为设了限额实际没生效。现装配期校验三个字段非负、费用限额非 NaN，非法值报 `config.invalid_budget` 拒绝启动；0 仍为不限额的合法语义，不误伤现有配置。
- **`copy` 中途失败不再留半成品**：目录复制无事务，条目数超限、遇到符号链接等中途失败会把已复制条目留在目标目录（复现确认：501 条目超限后目标残留 500 个），取消同样如此。现复制阶段走统一回滚出口——目录源与新建文件源失败（含取消）整体删除本次目标；文件覆盖失败从同目录临时备份恢复原文件内容，成功提交后清理备份（失败 / 清理失败只记 warn，不改变主错误），备份带随机后缀避免冲突。回滚不跟随符号链接，不会波及源侧内容；目录源 + 覆盖的组合维持现有前置拒绝不变。回归测试覆盖超限、预取消、覆盖失败恢复（Unix 断链 / Windows 共享冲突两套构造）与备份清理。
- **移除未接线的 `[session].history_lines` 配置**：该字段自加入起从未被读取（`/history` 缺省条数固定为 10），却出现在配置模板与文档中，改了值没有任何效果。现从 schema、`CliSession` 与模板文档中移除。serde 默认忽略未知字段，旧配置里残留该项会被静默忽略，行为不变。
- **`compression.trigger_ratio` 校验文案与实际不符**：实际接受 0–1（含 0），错误文案却写 `(0, 1]`，按提示排查的用户会被带偏。文案改为 `[0, 1]`，校验逻辑不变。
- **配置模板与文档补齐生效条件**：标注 `[compression]` 的 `enabled = false` 时其余参数不生效、`summarizer_model` 缺省时退化为滑窗、`incremental_rebuild_every` 仅在增量开启时生效；补充长期以来缺失的 `[memory]` 与 `[budget]` 配置段说明，并强调 `context_window` 默认 8192 对现代模型偏小、应按模型文档显式填写。

## \[0.0.12] — 2026-12-15

### 新增（Added）

- **文件系统生命周期工具（mkdir / rm / move / copy）**：此前内置 fs 工具只能读 / 写 / 改，模型无法建目录、删除、移动或复制——重构目录结构、清理临时文件、按模板复制都要绕路。现补齐四个工具：均走 `resolve_for_write`（只读挂载域拒绝、越界与 `.ribo` 内部子树照旧拦截）；工作区根与具名挂载根不可作为目标（防 `rm "."` 抹掉沙箱）；`move` / `copy` 拒绝目标落入源子树（`path.invalid`）；`rm` 删目录须显式 `recursive=true`，`move` / `copy` 覆盖已存在目标须 `overwrite=true`（不允许覆盖目录）；`copy` 递归不跟随符号链接、深度 ≤ 10、单次条目 ≤ 500；长操作逐项检查取消令牌。`ribo.toml` 审批规则同步为六个文件修改工具（write / edit / mkdir / rm / move / copy）逐条 `ask`；内置工具总数 9 → 13。文档 `tools.md` 新增生命周期工具节（共同约束与参数速查），`configuration.md` / `introduction.md` / 双 README 工具清单同步。
- **消息可见性过滤（第 23 项）**：`ra-core` 的三类消息新增可选 `visibility` 字段（`MessageVisibility::UiOnly`），标记为仅 UI 可见的消息仍持久化、可在转录与回放中查看，但在上下文装配阶段被过滤，不进入发给模型的请求。字段缺省为 `None`（对模型可见）且不参与序列化，旧会话记录与旧请求体无需迁移。`Message` 提供 `visibility()` / `visible_to_model()` 统一判定，宿主无需匹配具体变体。`ra-harness` 在合并历史与本轮输入后、压缩与记忆检索前过滤，使 UI-only 消息既不占用 token 预算、也不参与摘要；冷启动统计同步该口径。配套单测覆盖三类消息缺省行为、`UiOnly` 往返与旧记录兼容，以及过滤前后对比；公开 API 补中文文档与可编译示例。
- **SSE 断开取消语义与失败终结帧**：`?stream=1` 的单次运行此前在客户端断开后继续在后台消耗 token 与工具调用，且运行失败时 SSE 静默关流（非流式路径却返回错误状态），排障无法还原。现新增 `[server] cancel_on_disconnect`（默认 `true`）：断开即走与会话内 `/stop` 相同的取消路径，回合以 `Aborted` 收敛、已产出消息照常落盘，断开早于回合注册取消根的竞态由限次重试覆盖；置 `false` 保持回合跑完为止，适合「发起后关连接、稍后读历史」的用法。断开检测依赖向已断连接写帧失败，连续静默的回合最迟在 keep-alive 帧（15s）感知。运行失败且未见终态事件时，流关闭前补发 `run_error` 帧（含稳定错误码与短消息，不含模型正文），运行任务崩溃归入 `server.internal`。集成测试覆盖断开取消与断开放行两条路径，SSE 单测覆盖失败补帧、崩溃补帧与正常关流；`docs/src/server.md` 新增「断开语义」节，配置文档同步。
- **公网防护上限与鉴权查表化**：`ribo serve` 此前无请求速率限制、无并发 SSE 连接上限，公网部署时慢速连接可长期占用；鉴权每请求线性扫描 token 表，表规模大时 O(n)。新增 `[server] rate_limit_per_minute`（全局每分钟最大请求数，固定窗口，计数覆盖全部路由含鉴权失败请求，超限返回 429 与稳定错误码 `server.rate_limited` 并带 `Retry-After` 头）与 `[server] max_sse_connections`（并发 SSE 连接上限，覆盖单次运行流与会话级订阅，占满返回 429 与 `server.sse_limit`，连接结束或断开后名额即时归还）；两项均默认不限，本地单机行为不变。鉴权改为启动时预计算 token SHA-256 摘要表、请求时求摘要后 O(1) 查表，比较对象是固定 32 字节摘要，执行路径与输入长度无关（原常量时间比较的长度旁路语义一并消除）。`docs/src/server.md` 新增「公网部署防护」节并补错误码表，配置文档同步；集成测试覆盖限流超限、无效 token 计数与 SSE 占满 / 释放三场景。
- **回合前显式规划层（第 27 项）**：新增可选的回合前规划能力，`[session] planning = true` 时每个回合在进入工具循环前先让模型按内置 schema（`goal` + `steps`，单字段上限 200 字符）输出一份结构化计划。计划复用 `AssistantMessage` 落库为普通助手消息（正文还原为 Markdown 目标 + 编号步骤，工具调用块显式清空），与普通助手消息走同一 `MessageStart` / `MessageEnd` 事件对，UI 无需新增处理；结构化校验与修复重试复用第 5 项的 `structured_call`。规划失败、输出不合规或预算任一 token 维度剩余低于预留阈值（1000 token，固定常量）时自动降级为直接工具循环，会话不中断；取消（令牌触发或 `provider.cancelled` 错误码）经 `Err` 透传终止整个回合，与循环内取消同一出口。规划消耗经 `record_assistant` 计入预算，规划把预算烧穿时循环轮首立即熔断（计划消息保留在转录，属预算语义的预期行为）。开关默认关闭，关闭时行为与现状等价；15 个测试覆盖规划成功、渲染、工具调用块清空、循环上下文包含计划、失败降级、三维度预算跳过、不限额不跳过、规划后熔断、记账与两条取消路径。

### 修复（Fixed）

- **TUI 审批浮层长内容无法滚动**：审批卡片（含参数 JSON 与改参建议）超出终端高度时直接截断，且模态分支吞掉全部滚动键——用户看不到卡片尾部、也无法翻页。现浮层改为按实际内宽预折行后按偏移取可视窗口（渲染与高度估算共用同一折行结果，不再启用 Paragraph 的 `Wrap`），`↑` / `↓` / `PgUp` / `PgDn` 在审批模态下滚动卡片，偏移按行数 clamp；新浮层 / 新审批请求到达时归零，键位提示同步显示滚动说明。回归测试覆盖长卡片首屏 / 滚到底部可见、上滚回顶、翻页步长与偏移复位。
- **`[approval]` 风险策略此前未接线**：配置段可正常解析，但装配层从未把规则注入 `ToolManager`——`[[approval.rules]]` 的 `allow` / `deny` / `ask` / `ask_with_edit` 全部不生效，`timeout_secs` / `max_edit_retries` 也只停在默认值（审批超时恒为 120s）。现装配期把规则编译为链尾风险策略注入 manager（空规则保持不注入，老配置零行为变化；动作值非法报新错误码 `config.approval_invalid` 装配期拦截），审批超时与改参重试上限同路接线。`LoadOutcome` 新增 `approval` 层；装配测试覆盖规则编译求值（deny 理由 / ask_with_edit 建议 / 谓词未命中）、参数接线与 fail-fast。

## \[0.0.11] — 2026-12-14

### 新增（Added）

- **HTTP 服务模式与多用户隔离**（第 14 项）：新增 `ribo serve` 子命令与 `ra-server` crate，把 Harness 暴露为 HTTP 服务，外部程序可经请求驱动完整会话。端点覆盖 `POST /v1/sessions/{key}/messages`（含 `?stream=1` SSE 单次运行流）、`GET /v1/sessions/{key}/events`（会话级持续订阅）、`GET /v1/sessions/{key}/messages`（转录）、`GET /v1/sessions`（可见会话列表）与 `POST /v1/sessions/{key}/stop`。鉴权用 `Authorization: Bearer <token>` 常量时间比较，`[server].tokens` 映射 token 到用户标识；未配置 token 时拒绝启动（防裸奔）。请求键在服务端拼接 `{用户}/{key}` 命名空间，跨用户同名键返回 404 不泄露存在性；键校验拒绝空串、含斜杠、含双点、含反斜杠与超长（128）值。新增 `[server]` 配置段（`bind` / `tokens`），`--bind` 可覆盖。事件流隔离走新建的 `SessionEventHub`：每个会话独立广播通道，Harness 新增 `subscribe_session(key)`，服务层拿到的是已过滤流，全局 `subscribe()` 行为不变，CLI/TUI 不受影响；慢消费者连续 lag 超 10 次断开并发送 `miss` 帧。错误统一 envelope 与稳定错误码（`auth.invalid` / `validation.invalid_key` / `session.not_found` / `session.busy` 等）。`ToolContext` 补 `session_key` / `actor` / `run_id` / `request_id` 四个可选字段（服务模式注入，单用户留空）。`ra-agent` 新增 `events_json::event_to_json`，为 SSE 与无头模式共用的事件 JSON 映射（覆盖 12 个变体，不改动观察型事件定义）。`docs/src/server.md` 新增服务模式页，CLI 与配置文档同步。
- **无头模式 print / json / rpc**（第 15 项）：新增三个不进 TUI 的驱动方式。所有输出经单一 writer 任务串行写出，stdout 是程序可消费的协议通道，日志只写文件。`ribo print "<prompt>" [--session KEY]` 跑一次完整回合，stdout 只输出末条助手消息的文本块（多块换行拼接），退出码区分成败，错误摘要以 `code: message` 单行写 stderr。`ribo json` 输出 NDJSON 事件流（复用 `event_to_json`），末行附固定字段集的 `run_end` 摘要（`type` / `ok` / `session` / `code`）。`ribo rpc` 从 stdin 逐行读 NDJSON 命令，支持 `prompt` / `abort` / `list_sessions` / `status` / `set_model`；所有请求带客户端关联 `id`，该次运行的全部事件与最终 result 回带同一 `id`，stdout 多命令交错时靠它配对。运行期用 `select!` 同时监听 stdin 与运行收尾信号（独立 supervisor 任务排空事件后写 result），保证 abort 能被读到：触发会话取消后以 `provider.cancelled` 收尾，进程继续接受下一命令；运行期新 prompt 回 `rpc.busy` 不排队，坏 JSON 回 `rpc.bad_request` 不退出，未知命令回 `rpc.unknown_command`，stdin EOF 等运行收尾后优雅退出。`set_model` 已解析并回带 id，语义依赖第 17 项、当前回 `rpc.unsupported`。跨进程集成测试覆盖退出码、NDJSON 格式、关联 ID 与 bad/unknown/busy 回执，协议解析与文本提取由单测覆盖。`docs/src/cli.md` 新增无头子命令章节。
- **运行时切模型 + 自定义 API provider 注册**（第 17 项）：会话内可切换模型（成本路由），历史保留、新消息走新模型；切换为内存态（重启回落 `routing.default`），落一条 `<model-switched>` 标签消息（含临时语义说明，与分支摘要同一套做法）。入口三个：REPL `/model [provider/]model`（无参显示当前生效模型与来源）、HTTP `POST /v1/sessions/{key}/model`（新增 `validation.model_not_found` 稳定错误码，`agent.session_busy` 映射 409）、RPC `set_model` 命令（此前回 `rpc.unsupported` 的占位已替换为真实现，provider 省略时沿用装配默认）。`Session` 新增 `model_override` 字段，`BaseAgent` 每回合按 override 克隆修补 `LoopDeps.model`（50 号设计先决问题的确认结论：deps 运行期一次性构建，走每回合解析路径）。`Harness::set_session_model` 以装配期可达模型集快照（`with_reachable_models`，CLI 装配自动注入注册表全量二元组）校验目标，运行中拒绝（`agent.session_busy` 同款语义），未知模型报新错误码 `agent.model_not_found`。落盘的助手消息自带实际执行模型（`AssistantMessage.model`，mock/fallback 场景由实际建流候选改写），fallback 归因无需新增字段。SDK 扩展：`assemble_with_extensions` 入口注册自定义 `Provider` 实例——注册发生在装配层、Gateway 是唯一持有者、Agent 只见 Gateway（D2），注册实例的模型同步进入可达集；`ra-provider` 新增 `custom_provider.rs` 行式 mock 协议示例（Start → TextDelta × N → Done + usage 上报，含注册路由与流式解析测试）。`docs/src/plugin-dev.md` 新增宿主注册自定义 provider 章节。
- **工具调用钩子 before/after**（第 16 项）：`ToolManager` 新增决策型扩展点 `ToolHook`——before 可放行 / 拒绝 / 改参（`Allow` / `Deny` / `Ask`），after 可透传 / 改写内容 / 提前终止（`Passthrough` / `Patch` / `EarlyStop`），这是 HITL 审批与审计留痕共用的机制（与插件 `on_event` 是两套，不混用）。钩子插在 schema 校验之后、实际执行之前（after 在截断层之前，Patch 后仍过截断兜底）；按注册顺序串行，`Allow` 改参重新过 schema 校验（校验失败按拒绝），链上下一钩子看到改后参数 / 改后结果。fail-closed 分相位冻结：before 超时 / panic / `Ask` 按 `Deny` 收敛（拒绝码 `tool.denied`，默认不计熔断、归还探测资格，reason 回灌 LLM）；after 超时 / panic 保留已执行的原结果并留审计事件。`EarlyStop` 置位 `ToolContext` 的共享批量终止标志，顺序批发射下一调用前检查（已发射的照常完成，剩余调用回灌 `is_error` 占位保证协议配对）。每个钩子的决策经独立有界通道发审计事件（工具名、调用 ID、相位、决策、理由、耗时、参数键名摘要不含值），`ToolManager::take_audit_events` 一次性取走接收端供第 19 项审计日志消费。`RunAttribution` 扩 `session_key` / `actor` / `request_id` 三个可选字段，`agent_loop` 构造 `ToolContext` 时注入（`session_key` 由门面入口自动填充）。`ToolManagerConfig` 新增 `hook_timeout`（默认 5s）。`docs/src/hooks.md` 新增钩子页。
- **审计日志 + 临时 / 限时授权**（第 19 项）：两条线一起交付，是 HITL 第二段（H4 临时授权 / H5 审计留痕）的基座。审计线：新增 `crates/cli/src/audit.rs`——审计记录落 `<global 根>/audit/audit-YYYYMMDD.jsonl`（append-only、按天分文件），写入收敛到单个后台写线程、每行一次 `write_all`（配合 4 KB 单行上限，超长先逐键替换值再整段降级），**不走 tracing**（任何日志配置关不掉，验收红线，无关闭开关）；写失败不中断主流程，失败计数经 `AuditLogger::write_failures` 供长驻进程自检。事件源四路：第 16 项钩子审计通道（`take_audit_events` 排空任务落 `hook_decision`）、观察事件高危兜底（`fs.write` / `fs.edit` 的 `tool_call` 记录，53 号冻结不再追加）、`trust add/remove`（`trust_change`）、插件注册成败（`plugin_load`，失败先留痕再中止装配）。脱敏：键名含 `password` / `token` / `secret` / `api_key` / `credential`（归一后）→ `<redacted>` 不做哈希（低熵值防字典还原）；非敏感字符串 → `<hash:8位>`（sha256 前 8 位，确定性、供同参比对）；其余类型标签；嵌套递归一层。授权线：新增 `crates/cli/src/config/grants.rs`——`grants.toml`（独立文件，toml_edit 范式保留注释、原子保存），scope 枚举冻结为 `oneshot` / `ttl`（`session` 推迟 H4：目标进程无进程内授权添加入口，真实使用路径不存在）；`GrantHook` 注册在钩子链**最前**（装配层保证，53 号顺序契约），命中（工具精确匹配 + 会话过滤 + 未过期）消费 oneshot 后写 `grant_allow` 审计并改判 `Allow`，**按链继续传递不短路**——用户钩子的显式 `Deny` / `Ask` 仍然优先；每次评估重读文件（跨进程添加 / 撤销即时可见）；oneshot 读-判-删进程内互斥（跨进程无文件锁，双命中窗口边界写进文档）。CLI：`ribo grants add <tool> [--scope ...] [--ttl-secs N] [--session KEY] [--note ...]` / `list` / `revoke`（scope 校验含 session 冻结提示与 ttl 参数约束），授权动作写 `grant_change` 审计。审计与授权随 Global 域生效（目录来源与日志根目录一致），`ribo doctor` 新增审计节（目录可用性、既有文件数、授权条数；写失败计数是进程内状态，doctor 只报静态可用性）。测试 23 个新增：审计红线（无 tracing 订阅仍落盘）、脱敏 / 哈希可区分、4 KB 截断、oneshot 二次拒绝与并发至多一命中、ttl 过期 / 会话过滤、revoke 生效、grant 不短路用户 Deny（manager 链集成）、grants add/list/revoke 全链路与审计互留痕、scope 校验。`docs/src/audit-grants.md` 新增审计与授权页（记录结构、脱敏表、边界标注：审计不可关、本地文件系统、跨进程 oneshot 双命中窗口）。
- **ra-server OpenAPI 集成与模块拆分**：`ra-server` 集成 utoipa（编译期从 handler 注解生成 OpenAPI 3.1 规格），新增两个公开路由：`GET /api-docs/openapi.json` 输出全量规格（端点、请求体 schema、错误码），`GET /docs` 提供基于 Scalar 的 API 参考页（渲染器走公共 CDN，离线环境直接消费 JSON）。规格端点只描述 API 形态不含用户数据，会话数据端点鉴权不变；宿主内嵌可用 `ra_server::ApiDoc::openapi()` 自行导出。`server/src/lib.rs`（657 行单文件）按职责拆为 `config` / `auth` / `validation` / `error` / `payload` / `handlers` / `sse` / `routes` / `openapi` 九个模块，`lib.rs` 只留模块声明与出口，行为不变（对外 API `ServerConfig` / `ServerState` / `server_state` / `router` / `serve` 原样保留）。`docs/src/server.md` 新增「OpenAPI 规格」章节并补齐 `/model` 端点行。
- **完整人工审批（HITL）能力**：工具调用钩子的 `Ask` 决策从 fail-closed 占位升级为真实审批闭环——风险策略命中 `ask` 时回合在工具链内挂起，经审批通道等待人工决策，批准按原参（或改后参数）继续执行、拒绝以 `tool.denied` 回灌、等待超时与通道故障 fail-closed 兜底、等待期间取消以取消语义收敛。新增 `[approval]` 配置层：`timeout_secs`（默认 120）/ `max_edit_retries`（默认 3）与 `[[approval.rules]]` 风险策略规则（工具精确匹配 + 参数谓词，动作 `allow` / `deny` / `ask` / `ask_with_edit`，链尾评估、首条命中生效，授权命中后仍会过策略）。`ra-tools` 新增审批通道抽象（`ApprovalChannel` / `ApprovalRequest` / `ApprovalOutcome` / `GrantSpec`，挂载 `ToolContext`），改参批准重过 schema 校验、失败保持挂起直至超限。交互形态三路接入：REPL 新增 `/approve` / `/deny` / `/approve-edit` / `/approve-session` 四条命令（挂起期输入分流，普通 prompt 转 steering 注入、迟到决策静默丢弃）；TUI 新增模态审批浮层（`y` / `n` / `s` / `e` 键盘决策，`e` 收起浮层进改参编辑，四条命令在输入框同样可用）；RPC 模式审批请求以独立 `approval_request` NDJSON 行推送、决策经 `{"type":"approve"}` 命令回传；服务模式新增 `POST /v1/sessions/{key}/approvals/{request_id}` 端点与 SSE `approval_request` 投影帧（`HttpApprovalRouter` 挂到 `SessionEventHub`，`request_id` 按会话命名空间双重校验，跨用户与未知请求统一 404 不泄露存在性）。授权扩展 session scope：`ribo grants add --scope session`（`--session` 必填）与审批内 `/approve-session` / `grant` 指令落盘即席授权，随会话失效（启动清理残留、会话关闭按键清理）。审计扩展审批决策留痕：`hook_decision` 新增 `approval_request` / `approval_approve` / `approval_edit` / `approval_deny` / `approval_timeout` / `approval_cancelled` / `risk_policy_deny` 决策值，同一挂起以 `request_id` 串联；`print` / `json` 未装配审批通道维持 fail-closed（单条 `approval_deny` 留痕）。`docs/src/` 同步 hooks / configuration / cli / server / repl / audit-grants 六页。
- **serve 端点补齐会话维护能力**：HTTP 服务此前只能驱动回合、读历史、订阅事件、停止与切模型，REPL 已有的快照、回滚、用量查询与模型查看在 server 侧没有入口。新增 `POST /v1/sessions/{key}/snapshot`、`GET /v1/sessions/{key}/snapshots`、`POST /v1/sessions/{key}/rollback`、`GET /v1/sessions/{key}/usage`、`GET /v1/sessions/{key}/model` 与 `POST /v1/sessions/{key}/steer` 六个端点，底层复用 Harness 既有能力。`GET /model` 补上无参查看（只返回是否覆盖，不返回装配默认名——服务状态不持有该元数据）；`steer` 把 CLI「挂起审批期普通输入转 steering」的行为显式化，无活动运行时返回 `injected: false`。这些领域类型未派生 serde，响应在 server 层映射为专用 JSON 形状，不把内部类型直接当 wire format。所有端点沿用 Bearer 鉴权与 `{用户}/{key}` 命名空间隔离，快照与回滚复用 Harness 的 `run_lock` 门禁。`agent.context_build_error` 现映射为 400（原 500），让「回滚目标不存在」「快照无消息」这类可修正的请求不再报成服务内部故障。`docs/src/server.md` 端点表同步。
- **OpenAPI 补齐 200 成功响应体 schema**：此前规格里各端点的 200 响应只有文字描述、没有 body 结构（仅会话列表用了 `Vec<String>`），SDK 生成与文档阅读都拿不到返回形态。新增 `server/src/response.rs`，为停止、模型切换 / 查看、审批决策、快照创建与列表、回滚、用量、注入等响应定义专用 DTO（用量镜像 core 的 `Usage` / `UsageCost` 形状并含按模型、按工具两个维度，消息数组用按 `role` 标签区分三态的 `MessageView`），各 handler 的 `utoipa::path` 200 响应用 `body` 指向对应 DTO 并注册进 `components.schemas`；用量无数据时声明为 `null`，两个 SSE 端点声明 `text/event-stream`。DTO 形状与实际返回 JSON 对齐：`MessageView` 的 assistant / toolResult 字段显式 rename 为 camelCase（枚举级 `rename_all` 只作用于 role 变体名，不作用于 struct variant 的字段），经真实请求逐字段对账确认与服务端返回一致。`docs/src/server.md` 规格段同步。

### 变更（Changed）

- **serve 模式关键路径补全日志**：HTTP 服务此前在鉴权失败、Harness 调用失败、停止运行与切换模型等位置静默，排障时无法从日志还原请求轨迹。现补齐：鉴权失败按原因记 warn（`missing_header` / `invalid_header` / `not_bearer` / `token_mismatch`，不记 token 值）；prompt、SSE 运行、历史读取、模型切换的失败记 warn（含错误码）；事件订阅、停止会话、模型切换成功与审批通道装配记 info；serve 装配失败与服务异常退出记 error。日志均为英文、结构化字段，不含 token 与用户输入正文。服务绑定成功后另在终端打印实际监听地址（`http://ip:port`），取自 `local_addr()`，`--bind` 传 `:0` 由系统分配端口时也能看到真实地址，tracing 日志同步改用该地址。

### 修复（Fixed）

- **SSRF 防线补 IPv4-mapped IPv6 盲区（安全修复）**：插件 ACL 的 IPv6 保留段判定现对 `::ffff:0:0/96` 形式先归一化为 IPv4 再复检，堵住「白名单域名 AAAA 记录解析到 mapped 私网地址（如 `::ffff:169.254.169.254` 云元数据端点）直连内网」的旁路；URL 字面 host 与 DNS 解析复检两条路径同时生效。
- **SSE 流式解析增加尺寸硬上限（安全修复）**：行缓冲 1 MiB / 单帧 data 4 MiB，恶意或故障 provider 持续发送无换行字节不再无界占用客户端内存，超限以 `INVALID_RESPONSE` 终结流；行扫描改为游标增量 + 均摊压缩，长流下由 O(n²) 降为 O(n)。
- **Bearer token 比较不再泄露长度（安全修复）**：服务模式 token 比较轮数固定为期望 token 长度、长度差异并入比较结果，执行路径与请求携带的输入长度无关。
- **配置模型 ID 启动期校验**：`routing.default`、`[[providers]].models.id`、降级规则与压缩摘要模型中的空 / 纯空白模型名在装配期即报 `config.invalid_model_id`（消息含字段路径），不再以进程 panic 暴露；模型名按提供方语义不收窄字符集。
- **慢消费者断开语义修正**：SSE 会话流连续 lag 计数在正常消费事件时复位，长会话偶发慢消费不再被历史累计误杀断开。
- **插件签名校验关闭时输出显著警告**：`[plugins]` 启用但 `require_signature = false` 时装配期输出警告日志提示 wasm 与 manifest 未受来源校验保护（默认值保持不变，兼容既有配置）。

## \[0.0.10] — 2026-12-11

### 新增（Added）

- **结构化压缩摘要 + 增量摘要 + 文件变更跟踪**（第 9 项，进行中）：摘要请求改走 `structured_call`（JSON Schema 约束六字段：goal / constraints / progress / key_decisions / next_steps / critical_context），校验失败复用修复重试，额度耗尽回退滑窗；摘要结构经 `CompactionState.last_summary_json` 内存缓存与 compaction 记录可选 `summary_json` 字段落盘回填，跨重启增量摘要成立（兼容性已核实：记录反序列化未启用 `deny_unknown_fields`，旧程序读新记录忽略新字段，新程序读旧记录取 `None`）；增量指令改为「更新上次摘要结构」，`last_summary_json` 缺失时退化为既有文本块行为；`tracked_files` 从被移出 prefix 的工具调用与结果配对中采集文件路径（write/edit 记 modified，read/glob/ls 记 seen，失败结果不升级），容量 512 按 `last_seen_seq` 淘汰，文件清单进摘要输入的 Critical Context 提示段。
- **技能描述懒加载**（第 10 项）：系统提示的技能段只携带清单（name / description / origin），不再注入技能正文，技能多、正文长时上下文开销不再线性增长；正文由模型按需经新增内置工具 `skill_read`（参数 `{"name": ...}`）从装配期构造的内存索引快照读取，未知名返回新错误码 `tool.skill_not_found`，输出走统一截断层；清单段尾附使用指令说明参数与读取时机。正文更新不热加载（快照构建于启动期），`/skills` 显示不变。属性值 XML 转义已有覆盖，新增 description 破坏性字符的结构回归测试。`docs/src/skills.md` 新增「懒加载」小节、`docs/src/tools.md` 补 `skill_read` 条目。
- **Provider 兼容开关**（第 11 项）：`[[providers]]` 新增可选 `[providers.compat]` 段，给「号称 OpenAI 兼容」的内网网关按通道关闭小差异，不改代码。三项开关：`supports_usage_in_streaming = false` 不下发 `stream_options.include_usage`（内网网关最常见的 400 来源，usage 缺失按 0 记不判错）；`max_tokens_field` 选输出上限字段名（`auto` / `max_tokens` / `max_completion_tokens` / `max_output_tokens` / `none`，responses 侧统一映射为 `max_output_tokens`）；`supports_strict_mode = false` 时结构化输出仍下发 schema 但省略 `strict` 键，靠本地校验兜底。per-adapter 合法性在装配期校验，anthropic 配 `none` 等非法组合启动即报新错误码 `config.invalid_compat`（`max_tokens` 是必填字段，不允许静默忽略）。缺省段 = 现行为，旧配置零变化。`ribo doctor` 对未显式声明 compat 的 openai 系 provider 给 `[WARN]` 提示（提示非故障）；不做网关能力自动探测。`configuration.md` / `appendix.md` 同步。
- **会话快照 / 回滚与分支摘要**（第 13 项）：把已有的分支读写底层能力做成用户入口。会话 JSONL 新增 `type=snapshot` 记录（节点标签，不进转录，旧程序按未知类型诊断跳过不中断回放），REPL 新增三条命令（仅 CLI）：`/snapshot <name>` 给当前活跃叶打标、`/snapshots` 列出（重名取最新）、`/rollback <name|node-id>` 回滚（参数先按节点 id 精确匹配，未命中按快照名，重名取时间序最新并提示）。回滚到另一分支时，分叉段（分叉点之后的消息）复用第 9 项结构化模板生成一条系统生成的分支摘要 user 消息（`<branch-summary>` 包裹 + 英文标注防模型误当新指令），挂到目标节点并成为新活跃叶——冷启动回放复现的正是回滚后的视图；摘要只取分叉点之后的部分，压缩器或摘要模型未装配、摘要失败时降级为「N 条消息被放弃」占位文本，不阻断回滚。回滚到当前叶或其祖先延伸时不生成摘要（延伸段不是被放弃的分支）。旧分支记录原样保留不删除，随时可再回滚。运行中拒绝快照与回滚（`Harness::rollback` 持 `run_lock` 全程串行，HTTP / RPC 入口复用即继承该约定）；摘要落盘不写回合闭合标记、不触发长期记忆投影。分支拓扑辅助（祖先链 / LCA）抽为 harness 私有模块，与分支重跑共用。`repl.md` 新增「快照与回滚」小节。
- **混沌测试与性能基准基建**（第 22 项）：新增 `crates/harness/tests/chaos.rs` 与 `tests/bin/chaos_helper.rs`——子进程按 JSON 脚本写会话、每步打进度行后在 stdin 暂停，父进程据此对齐 kill 时机（不靠 sleep）。覆盖运行中强杀（有完整 message / 仅 partial）、撕裂行自愈、三轮反复中断恢复链与 Unix 下 OOM 骤死（Windows 跳过，按平台 cfg）；断言恢复点、两次 load 逐条一致、续跑可追加、TornTail 物理截断。强杀用 `Child::kill`（Unix=SIGKILL、Windows=TerminateProcess，等价手段），helper 不 spawn 子进程故无孤儿。新增 `benches/session_bench.rs`（criterion，手动 `cargo bench` 不进门禁）四组基线：append 延迟（store 含 fsync 对比裸文件写无 fsync）、checkpoint 文件大小增长、10k 行冷启动回放、1k 节点 / 50 叶分支加载；数值留档 `todo/v1/48a_首次基准数据.md`。设计原文的 fsync 开关假设已过时（现为硬编码 `sync_all`），基准改用对照法量出同代价，不改产品 API。
- **按维度用量聚合与预算熔断**（第 18 项）：新增 `[budget]` 配置段（`session_max_tokens` / `session_max_cost` / `model_max_tokens`，默认全 0 = 不限额）。`UsageLedger` 挂会话内存账本，每次助手消息产生时即并入总量与实际执行模型维度（优先 `response_model` 归因 fallback 后的模型，不依赖第 17 项），工具结果消息并入调用数 / 成败维度（工具维度不记 token——并行批与缓存命中让归因失真）；账本跨回合累计、重启清零，不做账单级持久化。`Usage::add` 按设计不改 `total_tokens`，账本独立累加每条 `context_tokens()` 修正口径，避免多轮累计只算首轮。轮首检查三档限额（与 `max_iterations` 同语义：已产出消息保留可续跑、发终态事件），超限返回 `agent.budget_exceeded`，错误消息写明维度与数值（如 `session tokens 512000/500000`）；只查当前模型的单模型维度，费用未上报（累计 0）与 0 限额语义一致、不熔断，费用按纳美元整数化比较避免浮点临界误判。新增 `/usage` 命令（仅 CLI，三维展示），`ribo doctor` 对未配置预算给 Skip 提示（非故障）。compat 关 usage 的 provider 如实记 0、不推断补值。`docs/src/configuration.md` 新增 budget 层、`docs/src/repl.md` 补 `/usage`。
- **调试回放 / 单步**（第 21 项）：新增一次性子命令 `ribo replay --session <KEY>`，只读回放历史 run——从会话 JSONL 重建循环事件序列（消息确定性推导，不依赖真实事件流），逐步推进并停在工具调用边界（工具名 / 参数全文 / 结果与错误标注），`t` 看全文、`q` 退出、`--no-pause` 连续播放；`--json` 输出 NDJSON 事件流供外部工具消费。工具结果按 `tool_call_id` 与发起调用配对（并行批完成序与源顺序解耦）；`compaction` 界标不带 run_id，按消息区间近似归属并标注 approximate，`run_end` / `partial` 精确归属。`--leaf` 指定分支路径（缺省活跃叶），旧格式会话线性回放并标注 legacy。`--show-compaction` 追加压缩前后对比：原始视图 = 该 run 结束前全部消息，压缩视图 = 摘要 + 保留的近期消息；compaction 记录新增可选 `kept_message_ids` 字段（仅新会话写入，兼容性同 `summary_json`），有值时按记录精确重建，旧记录按「界标之后的消息」近似重建并标注。回放全程不写盘、不触发模型调用、不物化 Session。`docs/src/cli.md` 新增 `replay` 小节。

### 修复（Fixed）

- **审批决策会话键校验的并发竞态**：`HttpApprovalRouter::decide` 原先在会话键不匹配时先移除未决条目、释放锁后再重新加锁插回，两次加锁之间留出窗口——期间合法会话的决策会读到空表，被当作「请求不存在」丢弃，跨会话探测可借此干扰正常审批。改为持锁期间用 `entry` 完成归属判断与取出，不匹配时条目始终留在原位，消除该窗口。
- **`/docs` API 参考页卡在骨架屏**：页面用 `window.API_REFERENCE` 全局变量传规格地址，而 Scalar 渲染器根本不读该变量，导致 `/docs` 只渲染外壳、内容一直停在加载骨架。改为 Scalar 实际支持的 `<script id="api-reference" data-url="/api-docs/openapi.json">` 声明式配置，页面正常渲染端点文档；同时经 `data-configuration` 设 `showDeveloperTools: "never"`，本地访问不再显示 Developers 调试面板。

## \[0.0.9] — 2026-12-10

### 新增（Added）

- **checkpoint 阈值配置入口**：`[session]` 新增 `checkpoint_max_bytes` / `checkpoint_max_turns`，把已有的软阈值兜底写盘开放给用户调节，可按工作负载控制快照频率。默认值直接引用 `CheckpointPolicy` 常量，缺省行为与接线前一致；阈值 `0` 表示禁用该维度（装配层映射为 `usize::MAX`），两个都为 `0` 即关闭兜底但保留回合结束的全量落盘。旧配置文件无需修改，缺字段自动取默认。`docs/src/configuration.md` 与 `docs/src/appendix.md` 同步说明。
- **工具输出统一截断层**：所有工具（内置与插件）的文本输出在回灌模型前经一道「行 + 字节」双限截断，防止单条超长结果撑爆上下文。默认 1000 行 / 256 KiB 与内置 fs 工具上限对齐，常规行为不变；`[tools.output]` 可配 `max_lines` / `max_bytes` / `strategy`（head/tail）及按工具名精确覆盖的 `per_tool`，两个上限都为 0 即逃生舱口。截断按 UTF-8 字符边界切分，中文 / emoji 不切坏，末尾追加对模型可见的截断提示；错误结果同样截断但保留错误码与 context，原始全文仍在日志。图片块不参与。`docs/src/tools.md` 新增说明，`configuration.md` / `appendix.md` 同步字段。

- **结构化输出强校验与修复重试**：请求选项新增 `ResponseFormat`（JSON Schema 约束，仅对显式声明的请求生效，普通对话零行为变化）。`ra_provider::structured::structured_call` 在流聚合后剥代码围栏、解析 JSON 并按 schema 校验；失败时把只含字段路径与约束类型的错误摘要作为临时 user 消息追加到本次请求上下文重试（默认额度 2 次，`max_format_repair_attempts` 可配且与网络重试独立计数），额度耗尽返回 `provider.invalid_response`。OpenAI chat 下发原生 `response_format`，Responses API 下发 `text.format`，Anthropic 以系统提示软约束 + 本地校验兜底。日志不记模型原文与字段值。
- **入门示例与示例导览**：新增零密钥示例 `hello_skill`（`cargo run -p ra-harness --example hello_skill`，静态 SKILL.md 样例 + mock 对话，新用户最短入门路径）与 `structured_output`（演示结构化输出校验失败后自动修复重试）。新建文档「示例导览」页，按零密钥 / 需要真实密钥 / 需要编译 wasm 三组索引全部示例；快速开始补「跑通示例插件」条目，技能与插件开发文档各加示例指引。

### 修复（Fixed）

- **消除未使用依赖的清单告警**：`ra-plug-pdk` 的 `wit-bindgen` 仅被 `cfg(target_arch = "wasm32")` 的 bindings 模块使用，改为在 `[target.'cfg(target_arch = "wasm32")'.dependencies]` 按 target 声明；`plugin-demo` 的 `serde_json`（仅 e2e 测试与 guest 宏展开使用）同样按 target 声明并移入 dev-dependencies。宿主目标构建不再产生 `unused dependency` 告警，wasm32 目标编译与插件端到端测试不受影响。

## \[0.0.8] — 2026-12-10

### 新增（Added）

- **`ribo doctor` 健康自检子命令**：新增一次性子命令，把启动前能静态判断的状况集中成一份报告，覆盖配置解析与来源、模型与 `[routing].default` 声明、凭证是否配置、fs 只读挂载、插件路径与代码信任、技能目录及 frontmatter、工作区可写性。报告分配置 / 凭证 / 工作区三段，逐项标 `[OK]` / `[WARN]` / `[FAIL]` / `[SKIP]` 并汇总计数；凭证只显示 provider 数量，路径收敛为工作区相对形式，不输出密钥。有 FAIL 仍以退出码 0 结束，保证一次看全问题，不作为 CI 门禁。装配层抽出 `doctor_skill_roots` 供 doctor 与正常装配共用同一套技能根解析，避免命令侧另写路径拼接造成诊断偏差。
- **`--live` 最小连通探测**：显式开启后用默认模型发一次最小请求（5 秒超时、关闭重试），只报告可达性与耗时，不输出响应正文或请求头；mock 模式下无真实 provider 时标 `[SKIP]`，不伪造网络调用。探测复用装配期 gateway 构造路径，不另起 HTTP 客户端。
- **CLI 使用文档补充**：`docs/src/cli.md` 增加 doctor 章节，说明命令形态、四种状态含义、`--live` 的代价与退出码取舍。

### 安全修复（Security）

- **升级 `serde_json` 至 1.0.157**：修复 RUSTSEC-2026-0649（`RawValue` 反序列化跳过 JSON 校验）、RUSTSEC-2026-0650（解析不可信输入可能栈溢出）、RUSTSEC-2026-0659（map 键中 `bool` 反序列化产生非 UTF-8 错误信息）。仅推进 lockfile 版本，workspace 版本约束 `"1"` 不变。
- **升级 `wasmtime` 至 50.0.4**：修复 14 条安全公告，含 2 条 critical（RUSTSEC-2026-0634 / 0637，Cranelift 栈帧与跳转偏移溢出）、2 条 high（fuel 放大、批量内存操作缺 Spectre 防护）及其余 medium / low。维持 50.x minor 不变（51.x 仍为 rc 且要求更高 rust 版本），配套 cranelift 系列传递依赖同步至 0.137.4。
- `cargo audit` 由 18 个漏洞降为 0；剩余 5 条为无法修复的提示（unsafe-libyaml 无维护版本、serde 系列与 pin-project-lite 被 yank），不计入漏洞数。

## \[0.0.7] — 2026-12-02

### 新增（Added）

- **回合阶段状态跟踪**（`ra-agent::turn_state`）：新增 `TurnPhase` / `TurnProgress` / `TurnSnapshot` / `TurnTracker` / `TurnFinish`，把回合级 `LoopOutcome` 之外的「正在做什么」拆成 8 个过程阶段（构建请求、流式响应、处理助手消息、收集工具调用、执行工具、处理工具结果、检查取消、收尾）。`TurnTracker` 为 `run_loop` 局部状态，内置合法转换表（debug 断言、release 忽略并告警），`BuildingRequest` 时轮级进度归零；`finish()` 在 `Ok` / `Err` 出口统一回传 `last_phase` 与工具计数，失败可定位到「哪个阶段、做到哪」，`max_iterations` 超限等错误路径不再丢失诊断信息。
- **回合转换历史与运行级指标**（二期）：`TurnTracker` 记录全部合法转换为 `TurnTransition`（from / to / at / 停留时长）；`TurnFinish` 扩展 `history` / `metrics` / `totals` 三个字段——`metrics` 含 LLM 与工具阶段累计耗时、运行总耗时与 token 用量（`total_tokens` 缺省回退 `input + output`），`totals` 为运行级总计（每轮归零前求和派生），修复长运行末轮无工具时诊断日志误显 `tool_calls_total=0` 的问题。诊断经 `LoopReport` 新增的可选字段 `turn` 返回（错误路径为 `None`）；`events_processed` 接入流式消费循环，统计每轮已消费的流事件数。
- **`AgentEvent::TurnStateChanged` 事件，Breaking**：事件流新增回合阶段快照变体，仅在 phase 变化时低频发射（计数更新不发射），`type_tag` 为 `turn_state_changed`。对 `AgentEvent` 做穷尽匹配的下游（如插件事件投影 `project_event`）需同步处理；该事件属显示层语义，投影为 `None` 不外发给插件。
- **TUI 阶段状态显示**：loading 行由固定的「处理中…」改为显示当前阶段文案与工具进度（「已处理 n/m」，含失败计数，仅在 `total > 0` 时绘制进度条）；`TurnStart` 重置轮级进度，`AgentEnd` 清空在途态。实时进度仍以 `ToolExecutionStart` / `ToolExecutionEnd` 事件为准，阶段快照不作为 TUI 实时进度的输入。
- **会话持久化可靠性 Phase 1（止血与自愈）**：`JsonlSessionStore::append` 写入后 `sync_all` 强同步（与 `append_compaction` 对齐），进程崩溃 / 断电时已落盘的回合产出不丢；`load` 遇 `TornTail`（末行半 JSON）时物理截断到最后合法换行处（持逐键写锁、锁内核对长度），坏行不再永久残留、后续回放与追加从合法末尾继续；`Harness` 错误路径对 `agent.session_busy` 直接短路不落盘——被重入门禁拒绝的调用零产出，此前差量补写会把并发运行方的产出误归属并重复写入。消息记录新增 `id`（进程内唯一）与 `parent_id`（Phase 1 时恒为 `null`，V3 E 已激活）预留字段，为分支拓扑铺路，回放行为不变。
- **会话持久化可靠性 Phase 2：`run_id` 全链路精确归属**（28 号 §4.2）。回合入口（`Harness::prompt_messages` / `continue_run`）生成归因上下文 `RunAttribution`（`run_id = r{时间戳十六进制}-{进程内序号}`，不引入 uuid 依赖），经 `BaseAgent::prompt_messages` / `continue_run`（`Breaking`：新增 `attribution` 参数）与 `LoopConfig::with_attribution` 透传给主循环：
  - **失败兜底弃用快照长度切片**：`run_agent_loop` 的 `Err` 出口把全部产出 `mem::take` 移入产出归集器（成功路径保持为空，调用方直接消费返回值，无常态复制），`Harness::append_error_path` 改读归集器按 `run_id` 精确补写——「调用前后快照差量会把并发运行方产出误归属本调用」的窄窗口竞态由结构性保证消除，不再依赖「非 `session_busy` 错误路径必持运行权」的隐式不变式。
  - **JSONL 消息记录携带 `run_id`**：`JsonlSessionStore::append`（`Breaking`：新增 `run_id` 参数）写入的每条 `type=message` 记录新增 `run_id` 字段，同一回合的成功落盘与失败补写共用同一 ID，日志与落盘记录可互相关联；旧文件无此字段，回放行为不变。
  - **Err 出口 tracing 合并字段清单**（28/29 交叉评审约定）：`agent run failed` 补 `run_id`，`agent run start` 补 `run_id`，`log_turn_finish` 补 `run_id`——与 29 号的 `turn` / `last_phase` / 工具计数互补，单条日志即可完整定位「哪次回合、哪个阶段、多少产出、什么错误」。
  - 回放侧按 `run_id` 的去重与闭合校验推迟到 Phase 3 与 `partial` / `run_end` 协同时激活（28 号 §4.6 约束 4）。
- **会话持久化可靠性 Phase 3：软阈值 checkpoint + `RunEnd` 闭合标记**（28 号 §4.3 / §4.5）。超长回合（OOM / SIGKILL / 断电）不再丢快照点前的全部产出：
  - **循环侧兜底触发**：`ra-agent` 新增 `RunPersister` trait（存储形态无关）与 `CheckpointPolicy`（默认 10 MB 未落盘差量 / 50 轮，二选一满足）+ `CheckpointSink`，经 `LoopConfig::with_checkpoint` / `BaseAgent::with_checkpoint`（默认关闭）注入；`run_loop` 在轮次边界（上一轮 `CheckingCancellation` 判定续跑之后、本轮 `BuildingRequest` 之前，与回合阶段显示语义一致）触发 `persist_partial`，快照写「截至当时的全部回合产出」，字节按新增消息 JSON 序列化长度增量累计；写盘失败仅告警并放弃本次兜底，不中断回合。
  - **存储层新记录**：`JsonlSessionStore` 新增 `append_partial` / `append_run_end`（逐键写锁 + `sync_all`，文件不存在时自动补 meta 首行），分别写 `type=partial` 与 `type=run_end` 记录。
  - **门面接线**：`Harness::new` 默认启用兜底（`new_with_checkpoint_policy` 可自定义阈值）；回合收尾（成功全量落盘或错误路径补写完成）写 `run_end` 闭合标记，`session_busy` 短路与零产出路径不写。
  - **冷启动中断恢复**：回放状态机升级为「message 记录优先」——闭合回合与已含 message 记录的未闭合回合忽略 partial（结构性消除「快照与补写重叠」的重复），仅中断回合（无任何 message 记录）以 partial 恢复，恢复项按快照行号排序合并，并记 `InterruptedRunRecovered` 诊断（`ReplayDiagnosticCode` 新变体）。旧文件（无 `partial` / `run_end`）回放行为不变。
- **会话分支读取路径（28 号 V3 E，§5.2）**：`parent_id` 从预留字段升级为可用拓扑。`JsonlSessionStore::append_with_parent` 支持从任意历史节点分支写入（批内消息链式衔接），`append` 保持线性尾部语义；`list_nodes` / `list_leaves` / `load_leaf` 暴露节点索引、叶列表与任意节点（叶或中间节点）的祖先路径回溯，`load` 默认沿最后一条消息（活跃叶）构建转录，旧记录无 `id` 时按行号合成、无 `parent_id` 时按文件序串成线性链，回放行为不变；悬空 `parent_id` 记 `DanglingParent` 诊断并按根处理。`ra-agent::Session` 新增 `replace_messages`（分支切换前短暂持 `run_lock` 重置转录），`Harness` 新增 `prompt_messages_from` / `session_nodes` / `session_leaves` / `session_messages_at`，分支回合的成功落盘与错误补写沿用同一 `run_id` 与 `parent_id`。`load_leaf` 不追加 partial 恢复（快照属当前活跃回合，不混入历史视图）。旧分支不删除，冷启动默认跟随新活跃叶。
- **长期记忆 Store F1 骨架（33 号 V3 F）**：`ra-harness` 新增 `memory` 模块，提供 `MemoryStore` / `MemoryExtractor` trait 与 `MemoryRecord` / `MemoryQuery` / `MemoryCursor` / `MemoryConfig` 等类型；`FileMemoryStore` 以 `data_dir/memory/records.jsonl` + `cursor.json` 落地——`upsert` 整批序列化一次 `write_all + sync_all`（失败整批不落盘、内存索引保持调用前状态），按 `blake3(session_key \0 run_id \0 ordinal)` 前 8 字节确定性 id 覆盖；`MemoryCursor { run_id, line }` 由全局 `cursor_write_lock` 保护读-修改-写（旧 `{run_id}` 格式缺省 `line = 0` 从头扫）。检索支持关键词 / 标签 / 类型 / 会话作用域过滤、时间衰减打分与稳定排序（同分按 `created_at` 降序、再按 `id`）；`memory_ordinal` 对单条消息产出 ≥ 1000 条记录返回 `ordinal_overflow`。`MemoryConfig.enabled` 默认关闭；新增 10 个单测覆盖覆盖写、失败回滚、损坏行跳过、游标往返与并发、打分排序和空 query 短路。
- **长期记忆日志投影 F2（33 号 V3 F）**：`RuleExtractor` 按显式句式（喜欢 / 不喜欢 / 记住 / 身份）从用户消息提取记忆，宁缺毋滥，按消息切片顺序派生 `ordinal`（`created_at` 填 0 占位）。新增 `JsonlSessionStore::load_projection` 只读扫描会话 JSONL，复用 `load` 的半行 / 损坏行容错口径。`project_run` 按 `MemoryCursor.line + 1` 的物理行号续投（唯一排序键，不用 `run_id` 字典序 / `created_at`），按 `run_id` 聚合 `message` / `partial` / `run_end`，只投影已闭合回合；回填 `created_at`（`ordinal / 1000` 反查消息 `ts` 转 Unix 秒）、统一生成确定性 id，`upsert` 成功后才推进水位；`ordinal` 越界返回 `Err` 且不推进。`Harness::with_memory_projection` 装配后，`write_run_end` 成功时按 `enabled` 开关 `tokio::spawn` 后台投影（每会话串行化，失败仅告警不改变回合结果）；`write_run_end` 本身无条件调用，关闭期间仍积累可补投的闭合标记。集成测试覆盖闭合回合投影 + 时间戳回填、重启重投影幂等、会话 JSONL 半行补齐后只产一条、越界 / 提取失败水位不动、仅 partial 回合投影、后台投影命中与默认关闭不投影。
- **长期记忆系统提示注入 F3（33 号 V3 F）**：`HarnessContext` 新增 `with_memory(store, config)`，`build` 时若启用则取最近一条 user 消息文本检索长期记忆（截断到 `MAX_QUERY_CHARS = 200` 防长文本稀释，截断后空白短路不调 `search`；`search` 失败仅告警降级），命中项格式化为 `<long-term-memory>` custom 段（每行 `[kind] content`，`content` 经 `escape_xml` 转义、按 `max_chars` 字符边界截断）注入系统提示——只进提示、不进 `ctx.messages`，注入字符计入既有 system prompt token 估算口径。`HarnessConfig` 新增 `memory: MemoryConfig`（默认关闭）与 `memory_dir()`；CLI 配置新增 `[memory]` 段（`enabled` / `max_items` / `max_chars` / `min_score` / `extractor`，缺省与 `MemoryConfig::default()` 对齐），装配层在启用时创建 `FileMemoryStore`（`harness.root/memory`，初始化失败降级禁用不阻断启动），投影（`Harness`）与注入（`HarnessContext`）共享同一 Store；`extractor` 仅接受规则版，`llm` 值保留为扩展点（配置告警降级）。单测覆盖段格式化 / 转义 / 截断、启用注入、默认关闭与空白 query 短路。

### 修复（Fixed）

- **长期记忆检索评分可能为负**：`FileMemoryStore` 检索打分公式的时间衰减项可独立超过关键词 / 标签 / 重要度三项之和——`importance` 低于 0.5 且无任何命中的记录，存续超过 30 天后评分为负（最低约 -0.1），违反评分非负的隐含约束，也会干扰 `min_score` 过滤语义。评分结果现钳制到 `0.0` 及以上；正常命中场景的评分与排序不受影响。

## \[0.0.6] — 2026-12-01

### 变更（Changed）

- **文档部署拆为独立工作流并改用 main 分支**：mdBook 的构建部署从 `release.yml` 拆到 `docs.yml`，由推送 main 分支触发，与版本 tag 解耦；deploy job 使用标准 `github-pages` environment，部署记录可在环境页查看。原先随 tag 部署会因环境保护规则拒绝 tag ref 而失败。

### 修复（Fixed）

- **依赖安全升级**：wasmtime 升至 50.0.3、url 2.5.9、lru 0.18.5、rustls-webpki 0.103.17、webpki-root-certs 1.0.12，清除安全审计报出的 10 项漏洞。`unsafe-libyaml` 无修复版本，审计工作流中显式忽略并注明原因。

## \[0.0.5] — 2026-11-30

### 新增（Added）

- **插件事件订阅门禁**：Manifest 通过 `event_subscribe` 声明订阅，宿主只向插件转发 `PluginEventTag` 白名单投影，消息流与工具结果等载荷不进入插件；独立分发 task 承担 panic 隔离与即时取消，未授权订阅在装配期拒绝。
- **WIT 组件契约 `ribo:plugin@1.0.0`**：`wit/plugin.wit` 定义 world 与五个命名接口 `log` / `storage` / `http` / `events` / `tool`，导出 `plugin-id` / `list-tools` / `execute`。宿主用 `bindgen!` 生成绑定，guest 用 `wit-bindgen` 生成导出；版本内嵌于组件二进制，加载期校验。
- **组件宿主实现层**：新增 `component` 模块下的 bindings、convert、host、plugin 四个文件，实现 Host trait 与 WIT 到宿主类型的双向转换。ACL、配额与 URL 策略拒绝改为 WIT `result` 类型化返回；宿主记录拒绝事实，在执行收口时还原 `plugin.plugin_forbidden` 与响应超限语义。
- **PDK 组件化**：`#[ribo_plugin]` 改为生成 `impl Guest` 与 `export!`，`#[ribo_tool]` 标注的工具函数签名保持不变，作者侧 API 零变更；`io` 模块四个 host import 改为类型化函数。
- **编译缓存与资源限额**：`ModuleCache` 升级为 `CompiledCache`，按 blake3 内容哈希缓存 `Arc<Component>`，全局只编译一次；组件实例配额设为 4，覆盖 component wrapper、guest core module 与 canonical ABI 适配层。

### 变更（Changed）

- **发布工作流改为纯 tag 触发**：独立的 `docs.yml` 合并进 `release.yml`（新增 `docs-build` / `docs-deploy` 两个 job），mdBook 文档随推送 `v*` tag 自动部署到 GitHub Pages，不再有手动部署或随 main 分支部署；同时移除 `release.yml` 的 `workflow_dispatch` 手动入口与「仅构建不发布 / 仅同步到 Gitee」两种手动模式，全部 job 统一由 tag 推送触发，Gitee 同步的 tag 直接取 `github.ref_name`。
- **插件 ABI 升级为 WIT 组件模型，Breaking**：宿主只接受组件二进制，旧的 core module 产物无法加载，须用当前 PDK 重新构建。工具作者 API 不变，信任链、权威 manifest、签名校验、ACL 与资源配额维持原有语义。
- **测试 guest 统一为真实组件**：e2e、CLI 签名与 fuel 测试改用 `ComponentEncoder` 把 PDK 产出的 core module 封装为组件，fuel 预算按组件加载期的 canonical ABI 开销调整。
- **storage get 增加错误通道**：WIT `storage::get` 由 `option<string>` 改为 `result<option<string>, storage-error>`，ACL 拒绝、非法 key 与内部错误不再折叠成 `None`；插件可区分「key 不存在」与各类失败。PDK 的 `storage::get` 签名不变，host 错误映射为 `Err(String)`。
- **storage value 仅接受 UTF-8，Breaking**：组件 ABI 以字符串承载 value，PDK 的 `storage::put` 虽仍接收 `&[u8]`，写入前会校验 UTF-8 并对非法字节返回带 key 与偏移量的错误。原先直接存二进制的插件需先做 base64 / hex 编码。
- **文档口径同步**：插件开发文档与 README 相关表述改为 WASM 组件，并注明当前仅提供 Rust PDK。

### 移除（Removed）

- **v0 core ABI 全部代码**：删除 `wasm/abi.rs` 的线性内存打包指针与帧化返回、`pdk/src/runtime.rs` 的 guest 分配器、文本前缀错误协议，以及加载期的 v0 拒载头检查。非组件字节交给 `Component::new` 原生报错。
- **PDK 的 `build_manifest`**：v0 JSON manifest 构造函数及其单测，组件模型下 manifest 由 WIT record 生成。

## \[v0.0.4] — 2026-11-27

### 新增（Added）

- **[session] `max_iterations` 配置项**：迭代轮次上限从硬编码的 25 改为可配置，默认 150。`BaseAgent` 新增 `with_max_iterations()` 构造器，CLI 装配层透传配置值；配置文档同步补全。
- **`agent_mock_loop` 示例**（`crates/agent/examples/agent_mock_loop.rs`）：演示 MockProvider + 内置工具 + 多轮工具调用 + steering 注入 + abort 三个场景，零密钥、零新增依赖（补齐 M1 里程碑最后一个验收缺口）。
- **失败路径产出落盘**：`Harness::prompt_messages` / `continue_run` 在错误路径通过快照差量补写会话转录，避免轮次耗尽等失败时整轮产出丢失；落盘失败只告警不覆盖原业务错误。
- **每轮轮次日志**：`agent loop turn start session_key=… turn=N turns_limit=M`，失败日志补 `error = %err`；解决「轮次耗尽时日志看不到轮次推进」的可观测性缺口。
- **上下文压缩测试补全**：新增超时回退滑窗、取消令牌提前回退、空摘要流报告、冷却期结束后重新摘要共 4 个测试（`crates/harness/src/compaction.rs`）。
- **插件 start 段 trap 专测**：新增 `unreachable` trap 与死循环两类 guest，验证 start 段 trap 映射为执行失败、死循环被 epoch 中断（`crates/plugins/src/wasm/tests.rs`）。
- **失败产出保留与续跑集成测试**：验证超限产出落盘、重启后保留、续跑成功（`crates/harness/tests/integration.rs`）。

### 变更（Changed）

- **轮次超限补发 `AgentEnd`**：`max_iterations` 超限返回前补发终止事件，修复 TUI 侧 turn 卡死。
- **工具链版本口径统一**：`README.md` / `README.en.md` / `docs/src/quickstart.md` 中过时的 1.85.0 / stable 统一为 `rust-toolchain.toml` 锁定的 1.100.0；全仓无旧版本残留。
- **英文 README 配置层数修正**：`six independent layers` 改为 `eight`，与中文 README 及 `docs/src/configuration.md` 的 8 层（provider / routing / retry / compression / session / tools / harness / global）一致。
- **CI 工作流调整**：添加锁文件漂移检查、优化缓存策略、删除 Gitee 同步工作流（见 `b9486d9` / `461b5d6`）。
- **会话长度读取去掉全量拷贝**：`Session` 新增 `message_count()`（只读锁取长度、不克隆消息体），`Harness` 错误路径差量起点改用它，避免超长会话每回合两次深拷贝整个转录。

### 修复（Fixed）

- **上下文 token 估算低估**：`estimate_context_tokens` 此前忽略 toolCall 的参数内容，导致压缩永不触发、真实请求越限（HTTP 400 / code 1261）。现按字符权重计入 `call.name` / `call.id` / `call.arguments`，图片按 0 处理。三处共用估算口径（压缩触发 / 降级窗口 / TUI 占比）自动受益，会话估算占比由 66% 修正为 81%。
- **轮次耗尽产出丢失**：失败路径差量补写落盘，重启后可恢复（原实现用 `?` 提前返回，直接跳过落盘）。

### 移除（Removed）

- **TUI 未使用依赖**：移除 `once_cell` / `tracing-appender` / `ra-harness` 声明，同步清理 workspace 根中孤立的 `once_cell`。

## \[0.0.3] — 2026-11-26

### 新增（Added）

- **用户可见错误文案映射层**（`crates/core/src/error/user_facing.rs`）：provider / config / agent / tool / plugin / io 各域错误统一映射为中文结论 + 可操作建议，原始错误只进日志；CLI 与 TUI 启动、装配及流内错误路径均已接入（TUI 实测渲染红色 `error ›` 气泡）。
- **文档构建部署工作流**：mdBook 文档自动构建并部署至 Pages。
- **Gitee-GitHub 双向同步工作流**（该工作流在后续未发布版本中移除）。

### 变更（Changed）

- 文档补充 TUI 界面截图、预编译下载说明与配置示例格式调整。
- 过时的「配置探测缺失时回退 Mock 模式」说明从文档中移除，与 release 构建行为对齐。

## \[0.0.2] — 2026-11-25

### 变更（Changed）

- **Rust 工具链升级至 1.100.0**：新增 `rust-toolchain.toml` 锁定版本，CI 各工作流同步对齐。
- **依赖版本锁定**：更新依赖版本并统一注释与文档中的冗余标记。

## \[0.0.1] — 2026-11-24

首个发布版本，完成 v3 架构核心链路。

### 新增（Added）

- **`ra-core`**：通用错误处理与对话消息模型（支持文本 / 工具调用 / 图片内容块）。
- **`ra-provider`**：多模型提供方接入基础设施——OpenAI 兼容、Anthropic、OpenAI Responses 适配器，通用 SSE 解析骨架，脚本化 Mock 适配器；网关含并发准入、熔断、重试与降级路由。
- **`ra-tools`**：工具调用框架与内置工具（calculator / echo / current\_time / glob / grep / ls / read / write / edit）。
- **`ra-agent`**：核心 Agent 运行时——主循环、会话管理、事件系统、steering / follow-up 队列、取消树。
- **`ra-harness`**：会话容器与门面层（JSONL 持久化、上下文压缩、技能加载、系统提示组装）。
- **`ra-cli` / `ra-tui`**：命令行交互层与终端界面；修复 agent 取消根永久闩锁缺陷；配置路径解析 API 与 `/?` 命令别名。
- **`ra-plugins` / PDK**：插件系统完整实现，插件来源校验与权威清单信任链，Rust PDK 与宏；三层信任域模型与代码信任闸门。
- **上下文压缩与降级路由**：摘要生成、cooldown 抑制、失败回退滑窗。
- **发布工作流**：多平台预编译包与 release 体积优化。
