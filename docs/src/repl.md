# REPL 交互命令

启动 `ribo` 后进入 REPL。以 `/` 开头的行被解析为命令，其它行作为用户消息发送给模型。

## 命令清单

| 命令 | 适用端 | 说明 |
| :--- | :--- | :--- |
| `/help`（`/?`） | CLI + TUI | 显示命令清单 |
| `/skills` | CLI + TUI | 列出已加载技能及其来源 / 诊断 |
| `/sessions [name]` | CLI + TUI | 无参列出全部会话键（内存 ∪ 磁盘；TUI 浮层以 → 标记当前，CLI 逗号分隔列出）；带参切换到指定会话，不存在则新建 |
| `/stop`（`/cancel`） | CLI + TUI | 取消在途回合 |
| `/status` | **仅 CLI** | 状态摘要（会话 / 模式 / 在途 / 警告数 / 上下文三态：压缩前 / 已压缩 / 当前）；TUI 侧栏常驻展示「压缩前 / 已压缩 / 当前」，无需命令。压缩前为本次装配中压缩前的可见消息估算（不含 system prompt 与工具 schema），已压缩为被摘要替代的 prefix 占压缩前的百分比，当前为 system prompt 加压缩后请求消息的估算及占窗口比例；三者均在上下文装配时写入并随每次装配更新，TUI 侧栏每批事件后读回。输出示例：`ctx: messages=… \| compressed=…% \| current=… (…)`；未装配时为 `ctx: —` |
| `/history [n]` | **仅 CLI** | 最近 n 条历史记录（默认固定 10，不读取配置）；TUI 对话区即完整历史，PgUp/PgDn 翻页 |
| `/usage` | **仅 CLI** | 当前会话的三维用量聚合：总量（token / 费用）、按实际执行模型、按工具的调用成败计数（工具维度不记 token）。账本跨回合累计、重启清零 |
| `/snapshot <name>` | **仅 CLI** | 给当前会话末尾（活跃叶）打命名快照标签；回合进行中拒绝 |
| `/snapshots` | **仅 CLI** | 列出命名快照（重名以最新一条为准展示） |
| `/rollback <name\|node-id>` | **仅 CLI** | 回滚到目标节点；参数先按节点 id 精确匹配，未命中再按快照名（重名取最新）。分叉段非空时生成一条系统生成的分支摘要挂到目标节点，模型能看到「之前走过哪条路、为什么放弃」；旧分支记录保留，不删除。回合进行中拒绝 |
| `/model [provider/]model` | **仅 CLI** | 无参显示当前生效模型与来源（会话内切换 / `routing.default`）；带参切换会话模型，provider 省略时沿用装配默认 provider。目标不在可达模型集内报 `agent.model_not_found`，回合进行中拒绝。切换是**临时的**：落一条 `<model-switched>` 标签进转录（模型能看到），进程重启后回落 `routing.default` |
| `/approve [note]` | CLI + TUI | 批准当前待审批请求（仅挂起态有效，见[人工审批](#人工审批)） |
| `/deny [note]` | CLI + TUI | 拒绝当前待审批请求，note 作为拒绝理由回灌模型（仅挂起态有效） |
| `/approve-edit <json>` | CLI + TUI | 以改后参数批准：`<json>` 为完整参数对象（仅挂起态有效；JSON 解析失败保持挂起，可重新决策） |
| `/approve-session [note]` | CLI + TUI | 批准并为同类调用生成本会话授权（会话关闭即失效，见[审计与授权](./audit-grants.md)） |
| `/exit`（`/quit`） | CLI + TUI | 退出 |

> 注意：REPL 内的 `/status` 是**会话状态**命令，与一次性子命令 `ribo auth status`（查看凭证）无关。

TUI 输入 CLI-only 命令时会显示指引浮层（例如「对话区即完整历史，PgUp/PgDn 翻页查看」），不会静默忽略。

## 技能来源显示

`/skills` 会显示每个技能的来源域，例如：

```text
skill: code-review（来自项目）
skill: company-guide（来自全局技能）
```

被覆盖的技能与加载诊断（解析失败、缺 SKILL.md、重名等）也会逐条显示。

## 会话与历史

- 会话按 key 持久化到 `<harness.root>/.ribo/sessions/`（JSONL）；
- `/sessions <名称>` 切换到指定会话（旧 `/new` 命令已合并至此），不存在则新建空白会话；
- `/history [n]` 读取当前会话的历史记录（仅 CLI，默认固定 10 条）；
- 上下文压缩（compression 层）在达到阈值时自动触发（摘要或滑窗）。

## 快照与回滚

分支底层能力（从历史节点重新生成）由 `/sessions` 切会话之外另有一条
会话内路径：快照与回滚。

- `/snapshot <name>` 给当前会话末尾打标签；快照只是节点标签，不进转录。
- `/rollback <name|node-id>` 回滚后：
  - 目标节点的路径成为当前会话视图，重启后复现的正是回滚后的会话；
  - 被放弃的分叉段（分叉点之后、与目标不同的那部分）会压缩成一条
    系统生成的分支摘要消息（`<branch-summary>` 包裹）挂到目标节点，
    模型后续能看到之前走过哪条路、为什么放弃；摘要由压缩配置的
    `summarizer_model` 生成，失败时降级为占位文本，不阻断回滚；
  - 回滚到当前叶或其祖先延伸时不生成摘要（延伸段不是被放弃的分支）；
  - 旧分支的记录原样保留，`/rollback <node-id>` 随时可以回去；
  - 回合进行中拒绝执行（快照与回滚都要求会话空闲）。

## 人工审批

风险策略命中 `ask` / `ask_with_edit` 动作（`[approval]` 配置层，见[配置详解](./configuration.md#approval-层)）时，工具调用挂起等待人工决策。

**CLI REPL** 展示审批卡片（工具名、`request_id`、原因、参数全文、改参建议），提示符照常可输入：

```text
⛔ 待审批 fs.write（request_id: req-1799999999999-1）
   原因：系统目录写入需人工确认
   参数：{"path": "/etc/hosts"}
   /approve [note]｜/deny [note]｜/approve-edit <json>｜/approve-session｜/stop 取消
```

**TUI** 收到请求时弹出模态审批浮层（同样的卡片内容），浮层态按键接管：`y` 批准、`n` 拒绝、`s` 批准并生成本会话授权、`e` 收起浮层进入改参编辑（编辑器预填 `/approve-edit `，补全参数 JSON 后回车提交，Esc 收起编辑回浮层）；Ctrl-C 退出不受影响。四条 `/approve` 系命令在 TUI 输入框同样可用（改参编辑态下输入，支持备注）。

两种形态共同的挂起期行为：

- 四条审批命令只对当前挂起请求有效，无挂起时提示「当前没有待审批请求」；
- 普通文本转 steering 注入（人工干预入口），在审批结束后按轮间注入语义生效；
- `/stop` 取消回合，挂起请求随取消收敛（审计记 `approval_cancelled`）；
- 回合已收尾后的迟到决策静默丢弃——工具链此时已按超时 fail-closed 收敛；
- `/approve-session` 生成的授权限定本会话键，会话关闭或进程重启即失效。

## 中断与退出

- 回合在途时按 Ctrl-C 取消当前回合（`/stop` 等价）；
- TUI 中连续两次 Ctrl-C 在超时窗口内会强制退出。
