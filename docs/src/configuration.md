# 配置详解

## 配置层次

配置采用多层 schema，各层相互独立、层间零交叉。完整可复制模板见仓库根目录的 `ribo_example.toml`，各字段细节见下方逐层说明。

各层均可在**用户级** `settings.toml` 声明（加载顺序：全局 ← 项目 ← CLI，后者覆盖前者），用户级的凭证、代码信任与只读挂载点见[用户级配置（全局域）](./global.md)。本文档聚焦项目级 `ribo.toml`。

- **provider 层**：模型通道与多模型声明（`providers` / `providers.models`）
- **routing 层**：查询入口与降级（`routing.default` / `routing.fallback`）
- **retry 层**：请求重试
- **compression 层**：上下文压缩
- **session 层**：REPL 会话状态
- **tools 层**：内置工具开关
- **approval 层**：人工审批（HITL）风险策略
- **input_guard 层**：输入侧脱敏与注入检测
- **harness 层**：运行环境（工作空间根）
- **global 层**：全局域（跨项目目录）

此外，`[plugins]`（插件加载条目）见[插件配置](./plugins.md)；`[fs.mounts]`（只读挂载点）仅用户级可声明，见[用户级配置（全局域）](./global.md)。

## 配置文件选择

- 显式 `--config <PATH>`：指向不存在的文件 → 启动报错 `config.config_file_missing`；
- 未指定时向上探测 `ribo.toml`（至 `.git` 边界），找到即加载；
- 否则全默认。

## 降级语义

启动横幅会打印当前模式与全部降级原因：

- debug 构建：无 provider / 占位配置 / `default` 悬空 → 整体回退 Mock + warning；
- **release 构建**：上述三类一律启动致命（`*_in_release` 错误码），不再静默降级；
- 某 `$ENV` 密钥未设置 → 局部降级：该 provider 跳过注册，引用它的降级目标一并剔除；
- 单个配置层解析失败 → 该层保留默认并打印 warning。

## provider 层

一个 provider 是**通道声明**（adapter / base_url / api_key），可挂多个模型；`context_window` 随模型走，状态行 ctx 占比与压缩预算共用此值。

### providers

- 类型：`[[providers]]` 数组
- 默认值：无（debug 构建降级 Mock；release 构建报错 `config.no_providers_in_release`）

通道数组，每个条目声明一条通道。可在项目 `ribo.toml` 与用户级 `settings.toml` 两处声明：数组按 `provider_id` 跨域合并——同名冲突时**项目整条胜出**，全局只追加项目未占用的通道，详见[用户级配置](./global.md)。

### providers.provider_id

- 类型：`string`

通道唯一标识，`routing` 与降级规则通过它引用通道。

### providers.adapter

- 类型：`string`

适配器名，白名单固定三种：`openai-chat` / `openai-responses` / `anthropic`。

### providers.base_url

- 类型：`string`

API 端点。

### providers.api_key

- 类型：`string`

密钥支持 `$ENV_NAME` 占位（推荐，不落盘）；也接受直接写值（不推荐，会落盘）。对应环境变量未设置时该通道被跳过（见[降级语义](#降级语义)）。

### providers.models

- 类型：`[[providers.models]]` 数组
- 默认值：空

该通道的模型列表。**声明序即隐式降级序**：`default` 模型失败后按序尝试同通道其他模型。

### providers.models.id

- 类型：`string`

模型标识，`routing.default` 通过它选择模型。

### providers.models.context_window

- 类型：`u32`
- 默认值：`8192`

模型上下文窗口（token）。状态行 ctx 占比的分母与压缩触发预算共用此值。

默认值 8192 对多数现代模型偏小，会让占比虚高、压缩过早触发。每个模型都应显式填写供应商公布的窗口值；配置模板用的是 131072。缺省该字段不会报错，但行为通常不是你想要的。

### providers.models.max_tokens

- 类型：`u64`
- 默认值：缺省（沿用提供方默认）

单次生成的最大输出 token 数。配置后会下发到请求体（字段名受 `providers.compat.max_tokens_field` 控制），并作为发送前硬预算门禁的输出预留；未配置时请求体不含上限字段，由提供方决定输出上限，硬预算门禁回退到内部基线 1024。

长文档写入等大输出场景建议显式填写，使上限可观测且与预算估算一致。输出撞上限时工具参数 JSON 可能被截断，循环会回灌「分块写入」提示并在连续三轮截断后终止，避免空参数反复重试。

### providers.compat

- 类型：`[providers.compat]` 表（可选）
- 默认值：缺省（全部字段等于现行为）

per-provider 兼容开关，给「号称 OpenAI 兼容」的内网网关关掉
小差异用，不改代码。不写此段配置零行为变化。

```toml
[[providers]]
provider_id = "intranet-gw"
adapter     = "openai-chat"
base_url    = "https://gw.internal/v1"
api_key     = "$GW_KEY"

[providers.compat]
supports_usage_in_streaming = false   # 默认 true；网关不认 stream_options 直接 400 时关闭
max_tokens_field = "none"             # auto | max_tokens | max_completion_tokens | max_output_tokens | none
supports_strict_mode = false          # 默认 true；网关不支持 strict 时关闭（schema 约束仍下发，靠本地校验兜底）
# prompt_cache = true                  # 默认 false；请求侧 prompt caching（见下）

[[providers.models]]
id = "your-model-name"
```

字段说明（per-adapter）：

- `supports_usage_in_streaming`：`false` 时流式请求不下发
  `stream_options.include_usage`；usage 缺失按 0 记，不判错。
  只对 `openai-chat` 有意义。
- `max_tokens_field`：输出上限字段名。`auto`（默认）维持各 adapter
  现状；显式值覆盖字段名；`none` 不下发输出上限。
  `openai-responses` 无 `max_tokens` 字段——任何显式值都映射为
  `max_output_tokens`。**anthropic 的 `max_tokens` 是必填字段**：
  `none` 与其他变体会在启动时报 `config.invalid_compat`（不是
  静默忽略）。
- `supports_strict_mode`：`false` 时 `response_format`（chat）与
  `text.format`（responses）仍下发 schema 约束，但省略 `strict`
  键，强校验靠本地修复重试兜底。anthropic 本就是软约束，无操作。
- `prompt_cache`：`true` 时请求侧 prompt caching 开启（当前仅
  `anthropic` adapter 消费）：system prompt 的 content block 上附
  `cache_control`（ephemeral，5 分钟档），同一会话 system prompt
  未变化时第二轮命中缓存，降低重复输入成本。命中效果看
  `Usage.cache_read` 非零，不能只看请求成功。`openai-chat` /
  `openai-responses` 无对应能力，开启时静默跳过（debug 日志）。
  长跑会话成本敏感时建议对 anthropic 通道开启；缓存失效语义由
  服务端管理（system prompt 内容变化即前缀失效），无需本地维护。

排查建议：网关返回 400 且报文提到 `stream_options` / `strict` /
`max_completion_tokens` 等不认识的字段时，按上面三项逐个关闭。
`ribo doctor` 会对未显式声明 compat 的 openai 系 provider 给一条
`[WARN]` 提示——这是提示不是故障，不影响判定。不做网关能力自动
探测（内网探测请求本身可能被拒），显式声明更可靠。

## routing 层

### routing.default

- 类型：`{ provider, model }` 二元组表
- 默认值：`{ provider = "mock", model = "mock-model" }`

网关查询入口：每次请求先走这个 (provider, model)。

### routing.fallback

- 类型：`[[routing.fallback]]` 数组
- 默认值：无

降级规则数组。规则按声明顺序，首条 `match` 命中生效：

- `match`：精确二元组 `{ provider, model }` 或 provider 级通配 `{ provider }`；
- `targets`：候选目标数组，支持显式二元组 `{ provider, model }` 与 `{ provider }`（同名 → 目标默认）。

**降级顺序**：`default` 模型失败 → 同通道内其他模型（`models` 声明序，即隐式链）→ 首条命中规则的 `targets`（按序尝试）。规则声明顺序即优先级：精确规则应写在通配规则之前（通配遮蔽会产生 warning）。窗口不足的候选会被过滤（估算 token × 1.1 作为下限），防止降级到装不下当前对话的小模型。

provider 与 routing 的完整声明示例：

```toml
[routing]
default = { provider = "chat-primary", model = "your-model-name" }

[[providers]]
provider_id = "chat-primary"
adapter     = "openai-chat"          # openai-chat | openai-responses | anthropic
base_url    = "https://your-endpoint.example.com"
api_key     = "$OPENAI_API_KEY"      # 环境变量占位，不落盘

[[providers.models]]
id             = "your-model-name"
context_window = 131072

[[providers.models]]               # 同通道备选（models 声明序即隐式降级序）
id             = "your-model-lite"

[[routing.fallback]]                 # 规则按声明顺序，首条 match 命中生效
match = { provider = "chat-primary" }
targets = [{ provider = "anthropic-backup" }]
```

## retry 层

### retry.max_retries

- 类型：`u32`
- 默认值：`3`

单次请求的最大重试次数。

### retry.initial_backoff_ms

- 类型：`u64`
- 默认值：`500`

首次重试的退避基数（毫秒）。

### retry.jitter_ratio

- 类型：`f64`
- 默认值：`0.25`

退避随机抖动比例，避免重试请求同时扎堆。

## compression 层

`enabled = false` 时，本层其余参数全部不生效——它们只在压缩开启后才被读取。`summarizer_model` 缺省时压缩退化为纯滑窗，不调用 LLM，`max_summary_input_tokens` 也不参与计算。

### compression.enabled

- 类型：`bool`
- 默认值：`false`

压缩总开关：未显式开启绝不丢弃历史。

### compression.trigger_ratio

- 类型：`f64`
- 默认值：`0.75`

估算 token 超过 `context_window × trigger_ratio` 时触发压缩。允许取值 0–1；填 0 表示任何非空上下文都触发，通常不实用。

### compression.keep_recent_ratio

- 类型：`f64`
- 默认值：`0.25`（范围 0.05–0.90）

压缩时保留给最近消息的预算占可用输入预算的比例。切分按 token 预算从尾部选择安全边界（user 消息边界或工具调用结果完整边界），保证 recent 部分尽量大且不会截断未闭合的工具调用对。

### compression.summarizer_model

- 类型：`Option<String>`
- 默认值：`None`

摘要模型（如 `"gpt-4o-mini"`）。缺省时使用当前主模型生成摘要（默认同模型）；显式指定的模型必须在 providers 中已注册，否则拒绝启动。运行期摘要请求失败会回退主模型重试，仍失败则走降级链（见下文 summary_timeout_secs 与失败门控）。

### compression.max_summary_chars

- 类型：`usize`
- 默认值：`2048`

摘要按字符截断的上限。

### compression.hysteresis_ratio

- 类型：`f64`
- 默认值：`1.10`（范围 1–10）

滞回比例：估算需达到上次触发值的该倍数才重新摘要，防止边界来回抖动。

### compression.cooldown_checks

- 类型：`u32`
- 默认值：`2`（上限 100）

两次有效压缩动作之间的最小判定次数间隔：冷却期内复用上次摘要、不调 LLM。压缩判定在每次请求装配时进行（而不是每回合一次），因此该值按判定次数计。

### compression.enable_incremental

- 类型：`bool`
- 默认值：`true`

增量压缩：只摘要上次检查点之后的新增内容。`false` = 每次全量摘要。

### compression.incremental_rebuild_every

- 类型：`u32`
- 默认值：`8`（范围 1–32）

每 N 次增量压缩强制一次全量重建（`1` = 每次全量）。仅在 `enable_incremental = true` 时生效；如果想每次全量，把 `enable_incremental` 设为 `false` 即可，不必再动这个字段。

### compression.max_summary_input_tokens

- 类型：`usize`
- 默认值：`0`（自动取 min(摘要模型窗口的 70%, 可用输入预算)）

摘要输入的 token 上限。超限时丢弃最早的增量部分，保留摘要块与最近增量。手动指定的值超过自动上限时启动即报错（fail-fast），不会静默放大。

### compression.summary_timeout_secs

- 类型：`u64`
- 默认值：`120`（范围 5–600）

摘要链路的总截止时间（秒）。同一压缩动作内按候选顺序依次尝试各摘要模型（含回退主模型），共享这一个总截止；超时后按摘要失败处理，走降级链（近两轮内连续失败且窗口允许时延迟压缩，否则回退滑窗）。

### 废弃配置键迁移

`keep_recent_turns` 与 `cooldown_turns` 已废弃：加载配置时仍可解析，但会被忽略并输出警告日志，请改用 `keep_recent_ratio` 与 `cooldown_checks`。

### 摘要格式与文件跟踪（0.0.10 起）

摘要请求带 JSON Schema 约束，产出固定六个字段（`goal` / `constraints` / `progress`（含 `done` / `in_progress` / `blocked`）/ `key_decisions` / `next_steps` / `critical_context`），渲染为对应标题的英文文本注入系统提示。程序化解析摘要文本的消费方需要按新格式适配（仓库内当前无此类消费方）。

- 摘要校验失败自动修复重试（默认 2 次，与网络重试独立计数），额度耗尽回退滑窗，回合不失败。
- 结构化摘要以可选 `summary_json` 字段随 `compaction` 旁路记录落盘，重启后回填——增量摘要跨重启仍成立；旧版本程序读取含该字段的新记录不受影响（serde 忽略未知字段），本程序读取旧记录（无该字段）退化为全量重建路径。
- 增量摘要时上次摘要以结构化 JSON 随输入下发，模型输出完整更新后的结构；旧记录无 JSON 时退化为文本块行为。
- 文件变更跟踪：被移出上下文的消息中，成功的 `write` / `edit` 记 `modified`，`read` / `glob` / `ls` 记 `seen`（`grep` 等其他工具不采集），失败结果不升级状态。清单进摘要输入的 Critical Context 提示段，容量 512 条按最近访问淘汰；该清单不落盘，重启后从零累积。

## session 层

### session.default_key

- 类型：`string`
- 默认值：`"default"`

REPL 启动时的会话键；`/sessions <名称>` 可切换或新建会话。

### session.max_iterations

- 类型：`usize`
- 默认值：`150`

单回合最大迭代轮数（一轮 = 一次助手响应 + 其工具批）。超过该值返回 `agent.max_iterations`，已产出的助手消息与工具结果保留在转录中，可直接续跑而不必重做。读取十几个文件再总结的中等任务通常需要 20–30 轮，默认 150 留有充足余量；若模型陷入反复工具调用，可调低此值以尽早熔断。

### session.checkpoint_max_bytes

- 类型：`usize`
- 默认值：`0`（关闭字节触发）

逐轮落盘的字节阈值，按本回合**累计未落盘的消息序列化字节数**计，不是全局历史总量。达到阈值时在轮次边界提前把截至当前的产出落盘。设为 `0` 表示禁用该维度的触发，仅按 `checkpoint_max_turns` 触发。

### session.checkpoint_max_turns

- 类型：`usize`
- 默认值：`1`（每轮落盘）

逐轮落盘的轮次阈值，按本回合自上次落盘以来经过的轮数计。与 `checkpoint_max_bytes` 任一命中即在轮次边界落盘一次；`0` 表示禁用该维度。两个阈值都设为 `0` 即关闭逐轮落盘，产出只在回合结束（或错误补写）时一次性落盘。默认每轮落盘：超长回合中途进程崩溃最多丢当前一轮产出。该值是用户自担的调优参数，设大可减少写盘次数、但拉长崩溃丢失窗口。

### session.planning

- 类型：`bool`
- 默认值：`false`

按需规划开关。开启后向模型注册 `plan` 工具，入参按固定 schema（`goal` + 非空 `steps`，单字段上限 200 字符）由工具管理器校验：`steps` 为对象数组 `[{"title": "...", "status": "pending|in_progress|done|error"}]`（`status` 缺省 `pending`），兼容旧字符串数组。执行结果渲染为带状态标记的 Markdown（目标 + 编号步骤）作为普通工具结果进会话转录；模型可随任务进展再次调用 `plan` 提交全量最新状态动态调整计划，每次调用在转录与 TUI 折叠面板中各保留一份独立彩色步骤列表（未开始默认色、已完成绿色、错误红色、进行中蓝色）。模型按任务自行决定是否调用：复杂多步骤任务可先规划，简单问答无需多一轮调用；工具本身不发起额外 LLM 请求，取消、预算、事件与工具审计走既有工具链路。子代理的工具白名单不含 `plan`。

主会话另外固定注册 `ask_user`（不受本开关控制，子代理不可用）：模型不确定决策时可弹框提问或给出选项（宿主强制追加自定义项），用户回答作为工具结果回灌；当上下文已有计划且本开关开启时，主循环在结果末尾追加重新规划指令，提示模型据此再次调用 `plan` 调整计划。非交互形态无审批通道时 `ask_user` 返回「自行决策」文本，不触发失败熔断，详见[人类参与提问](./hooks.md#人类参与提问)。

规划结果由以下两项跟随本开关的能力识别（`plan` 工具的成功结果，以及旧转录中以纯文本助手消息落库的历史计划）：

- **A1 进度注入**：历史转录中存在已落库的计划，且其后已有其他消息时，在请求上下文末尾追加一条临时 user 进度判断指令；计划恰为末条、或已被压缩摘要替代时不注入。
- **A2 失败重规划**：仅在 `reflection = true` 时生效（见下节），反思判定计划失效时追加修订计划，旧计划保留形成对照。

### session.reflection

- 类型：`bool`
- 默认值：`false`

失败触发的反思阶段。工具批次中**任一**结果 `is_error` 即算失败批次（批次全部成功、无失败结果才清零）；**连续 3 个失败批次**，或**剩余轮数 < 10 且本回合已有失败批次**时，在下一轮 LLM 调用前插入一次 `structured_call`（`diagnosis` ≤ 300 字符、`plan_ok`、`revised_steps` 每条 ≤ 200 字符）。

- 诊断渲染为纯文本助手消息落库并计入 `LoopReport.reflections`；`plan_ok = false` 且 `revised_steps` 非空、同时 `planning = true` 时，按计划既定格式追加一条修订计划消息（旧计划保留）。
- **预算与上限**：复用规划的 1000 token 预留阈值，预算不足跳过反思；单回合最多反思 2 次；`structured_call` 失败降级直通循环，取消经 `Err` 透传并走取消终态；反思消耗计入 `[budget]` 账本。
- 所有模型产出的落库文本字段一律经 `ra_core::redact::redact_text` 窄值级脱敏，且不修改 system prompt（保持 prompt caching 命中）。

### session.tool_notes

- 类型：`bool`
- 默认值：`false`

本会话工具失败经验注入。工具批次落定后只记录失败结果：每条为「工具名 + 脱敏错误摘要（≤ 120 字符）+ 去重计数」，容量 20 条、超限淘汰最旧；成功调用按工具名清除该工具的所有历史失败条目（固定顺序：先清本批次成功工具的历史条目，再记本批次失败结果，因此同批次同一工具一成功一失败时保留本批次失败）。

- 内容由上下文装配器每轮按当前笔记表生成，追加到请求上下文末尾（与 A1 同时开启时按「进度指令 → 失败经验」顺序），标注「本会话工具失败经验」。
- 临时段**不进转录、不落盘、不跨会话、不改 system prompt、不参与压缩**；摘要经窄值级脱敏防正文泄漏。

三个开关相互独立可组合，全关时循环行为与未引入前完全一致；装配层把同一份 `[session]` 值分别传给 `HarnessContext::with_reasoning(planning, tool_notes)` 与 `BaseAgent`。子代理会话强制关闭 `planning` / `reflection` / `tool_notes`，并跳过 A1 / C 临时段，但输入侧防护、压缩与 system prompt 组装照常执行，保证 `extract_reply` 取到的仍是任务最终答案。

### 会话文件布局

会话转录落在 `{sessions_root}` 下，文件名取会话键的 blake3 哈希（64 位小写十六进制），前两位做子目录：

```text
{sessions_root}/ab/ab12cd34...ef.jsonl
```

首行是 `type=meta` 记录，携带未编码的原始 `key`、`kind`、`parent_session_key`（第一版固定为 `user` / `null`）与 `created_at`（毫秒时间戳，取会话创建时刻——会话物化即写首行 meta，而非首次消息落盘时刻）。文件名不编码会话键，含 `/` 的键（服务模式的 `{用户}/{请求键}`）也只生成单个文件。

这是破坏性变更：旧布局 `{sessions_root}/{encoded_key}.jsonl` 的文件不再被读取或列举，也不提供迁移命令。旧文件不会被新程序覆盖或删除，只是不再可见；升级前请用旧版本导出转录或自行备份。

## memory 层

长期记忆：从会话历史中提取记忆条目，注入系统提示。默认关闭——注入会改变模型输入，属于高影响行为，需要显式开启。启用后记忆文件落 `<harness.root>/.ribo/memory/`（`records.jsonl` 与 `cursor.json`）；旧布局 `<harness.root>/memory/` 不读取、不迁移、不兼容。

### memory.enabled

- 类型：`bool`
- 默认值：`false`

是否启用长期记忆（投影 + 系统提示注入）。

### memory.max_items

- 类型：`usize`
- 默认值：`5`

每次注入的最大记忆条数。

### memory.max_chars

- 类型：`usize`
- 默认值：`1024`

注入段的最大字符数。

### memory.min_score

- 类型：`f32`
- 默认值：`0.3`

命中分数下限，低于该值的记忆不注入。

### memory.extractor

- 类型：`"rule"` | `"llm"`
- 默认值：`"rule"`

提取器类型。`rule` 只从用户消息中提取显式偏好 / 身份句式，不产生模型调用；`llm` 用主模型对回合闭合时的用户消息做一次结构化提取，能覆盖未落入显式句式的偏好与事实，代价是每次投影多一次模型调用和额外 token 成本。两种提取器共用同一 Store 和水位，投影失败（含模型调用失败）都保留水位、下次启动重试，不影响用户回合。非法取值由配置解析层降级为 `rule` 并告警。存储初始化失败时记忆功能关闭并记告警，不影响主流程。

## budget 层

按会话累计用量设置限额，触限即在下一轮开始前熔断，避免长跑任务无限消耗。账本是内存态：同一会话跨回合累计，进程重启后清零；不做账单级持久化。这里统计累计消费量（含每轮重复上报的缓存读取 token），不是单次请求的上下文占用；上下文压缩按窗口估算独立触发，两者互不影响。

三个限额取 `0` 表示不限。负值没有对应语义，费用限额填 `nan` 也一样——这两种写法会在装配期报 `config.invalid_budget` 并拒绝启动，不会静默当作不限额。

### budget.session_max_tokens

- 类型：`i64`
- 默认值：`0`（不限额）

会话累计 token 上限。累计量按每次助手消息上报的 `totalTokens` 求和（未上报时回落各分量之和），在一个回合内的多轮工具调用与跨回合之间都累计。达到上限时返回 `agent.budget_exceeded`，错误消息写明维度和数值（例如 `session tokens 512000/500000`）。已产出的消息保留在转录，可直接续跑；续跑会再次检查，账本未清零前不会放行。

### budget.session_max_cost

- 类型：`f64`
- 默认值：`0.0`（不限额）

会话累计费用上限，单位为提供方上报的费用单位（通常为美元）。比较按纳美元整数化后进行，避免浮点累加误差导致临界误判。提供方未上报费用（累计为 0）时该维度不熔断，与「0 = 不限额」语义一致。

### budget.model_max_tokens

- 类型：`i64`
- 默认值：`0`（不限额）

单个模型维度的累计 token 上限。只检查本轮请求实际使用的模型（路由 fallback 后按实际执行模型归因），切到另一个模型后不受前者累计影响。未命中任何模型维度时限额不生效。

> 与 compat 开关的衔接：若 provider 配了 `supports_usage_in_streaming = false`，其用量上报为 0，账本如实累计为 0，不会误判为超限，也不会推断补值——此时预算额度实际不起作用，需要换用上报 usage 的通道。

## approval 层

人工审批（HITL）风险策略：按规则把工具调用改判为放行 / 拒绝 / 人工确认，审批交互形态见[工具钩子](./hooks.md#人工审批)。整段缺省时无规则、不干预（未装配风险策略，工具调用维持既有钩子语义），旧配置零行为变化。

### approval.timeout_secs

- 类型：`u64`
- 默认值：`120`

审批等待超时秒数，到期 fail-closed 拒绝（`tool.denied`，理由标注超时）。

### approval.max_edit_retries

- 类型：`usize`
- 默认值：`3`

同一请求改参校验失败上限：`edit` 决策的新参数重过 schema 校验，失败保持挂起等待再次决策，累计失败达上限后拒绝（防死循环）。

### approval.rules

- 类型：`[[approval.rules]]` 数组
- 默认值：空

风险策略规则，按声明顺序求值、首条命中生效。装配期编译为钩子链尾策略注入 manager（在授权钩子与用户钩子之后评估）：命中 `allow` 直接放行、`deny` 拒绝执行、`ask` 转人工审批、`ask_with_edit` 转审批并附改参建议。授权（grants）命中后仍会过本策略——授权只降默认审批要求，不越过显式规则。`action` 值不在四类之内时启动报错 `config.approval_invalid`。

单条规则字段：

| 字段 | 类型 | 说明 |
|---|---|---|
| `tool` | string | 必填，工具名精确匹配 |
| `params` | map<string, string> | 参数谓词：顶层键 → 值模式，`*` 全段 / `前缀*` 前缀 / 精确；缺省不比对参数 |
| `action` | string | 必填：`allow` / `deny` / `ask` / `ask_with_edit` |
| `edit_suggestion` | map<string, string>? | 改参预填建议（仅 `ask` 系动作有意义；缺省时无建议，审批卡片不预填） |
| `note` | string? | 策略说明（deny 理由与审批卡片展示） |

```toml
[approval]
timeout_secs = 60

[[approval.rules]]
tool = "write"
params = { path = "/etc/*" }
action = "ask_with_edit"
edit_suggestion = { path = "/tmp/out" }
note = "系统目录写入需人工确认"

[[approval.rules]]
tool = "edit"
action = "deny"
note = "编辑操作一律拒绝"
```

> `tool` 为工具注册名的精确匹配。内置工具注册为裸名（`write` / `edit` / `mkdir` / `rm` / `move` / `copy` / `ls` / `glob` / `grep` / `read` / `echo` / `calculator` / `current_time` / `skill_read`；其中 `echo` 仅在开发构建注册，发布构建没有该工具，对其配规则不会命中），没有 `fs.` 前缀；`tool` 写成不存在的名字不会报错，规则只是永不命中（调用静默放行）。内置工具中会修改文件系统的是 `write`（新建/覆盖写入）、`edit`（编辑）、`mkdir`（建目录）、`rm`（删除）、`move`（移动/重命名）与 `copy`（复制）——若要对全部文件修改强制人工确认，这六个名字都要配规则。

## input_guard 层

输入侧防护：消息进入模型上下文之前做敏感字段脱敏与注入模式检测。两项都默认开启，关闭即回到无防护的旧行为。

边界约定（第一版写死）：

- **脱敏只改上下文展示副本**：会话转录、工具参数的实际入参不受影响——`ra-tools` 的 schema 校验针对未脱敏的原对象，因此脱敏不会破坏参数校验；
- **两路脱敏，只作用于工具结果**：结构化 JSON 展示值（工具结果的 `details` 字段）按敏感键名替换为 `<redacted>`；`content` 文本块用窄值级正则替换高置信度凭据值（`sk-` / `pk-` 前缀长串、`Bearer` token、四个独立键名 `x-token` / `api_key` / `password` / `token` 的显式赋值）为 `[REDACTED]`，只替换值不替换键。单个文本块扫描上限 64 KiB（UTF-8 字节数），超限跳过扫描并记 warn（只记块长度），被跳过的块不脱敏；用户消息正文不脱敏，不满足阈值的短串与非高置信度凭据形态不替换；
- **注入检测只做标记与记录**：纯规则（指令覆盖 / 伪装系统角色 / 密钥外传三类最小短语集），命中只记 warn 日志（记规则 ID 不记正文），不拒绝输入、不向系统提示追加任何文本——追加会随命中结果逐轮变化，破坏 system 段 prompt caching；
- **助手消息不处理**：模型自己生成的内容不做脱敏与检测。

### input_guard.redaction

- 类型：`bool`
- 默认值：`true`

是否对工具结果做脱敏，覆盖 `details` 的敏感键名与 `content` 文本块的高置信度凭据值两路。键名判定与审计摘要（见[审计与授权](./audit-grants.md#脱敏)）使用相同规则：键名含 `password` / `token` / `secret` / `api_key` / `credential`（大小写不敏感、连字符归一为下划线）即命中；正文值正则只匹配 `sk-` / `pk-` 前缀 20–128 字符、`Bearer` 后 16–256 字符，以及 `x-token` / `api_key` / `password` / `token` 独立键名后 8–256 字符的赋值，单块扫描上限 64 KiB。

### input_guard.injection

- 类型：`bool`
- 默认值：`true`

是否做注入模式检测。覆盖 user 输入文本与工具结果文本（工具回显的外部内容是间接注入的经典向量）；误报（合法文本含短语）与漏判都存在，处置是标记 + 日志、不拒绝，误判代价可控。

```toml
[input_guard]
redaction = true
injection = true
```

## server 层

HTTP 服务模式的绑定地址与 token 映射。只在 `ribo serve` 下生效，REPL 与其他子命令不读取这一段。

### server.bind

- 类型：`String`
- 默认值：`127.0.0.1:8080`

监听地址。`--bind` 命令行参数优先。生产环境应放在反向代理后面，由反代负责 HTTPS 终结。

### server.tokens

- 类型：`map<string, string>`（token → 用户标识）
- 默认值：空表

```toml
[server.tokens]
"my-secret-token" = "alice"
"another-token" = "bob"
```

每个 token 映射一个用户标识。请求必须在 `Authorization: Bearer <token>` 里带一个完全匹配的 token；token 为空表时服务拒绝启动。token 映射决定会话命名空间：`{用户}/{请求键}`，不同用户的同名键互不可见。详见[HTTP 服务模式](./server.md)。

### server.cancel_on_disconnect

- 类型：`bool`
- 默认值：`true`

SSE 客户端断开时是否取消进行中的回合（仅 `?stream=1` 的单次运行）。默认断开即取消，已产出消息照常落盘；置 `false` 后回合跑完为止，适合「发起后关连接、稍后读历史」的用法。语义细节见[HTTP 服务模式](./server.md)的「断开语义」。

### server.rate_limit_per_minute

- 类型：`u32`（可选；不配置 = 不限）
- 默认值：不限

全局每分钟最大请求数（固定窗口，覆盖全部路由，含鉴权失败的请求）。超限返回 429 与 `server.rate_limited`，带 `Retry-After` 头。公网部署建议设置；本地单机可保持默认。见[HTTP 服务模式](./server.md)的「公网部署防护」。

### server.max_sse_connections

- 类型：`usize`（可选；不配置 = 不限）
- 默认值：不限

并发 SSE 连接上限（覆盖 `?stream=1` 单次运行流与 `/events` 会话级订阅）。占满后新连接返回 429 与 `server.sse_limit`；连接结束或断开后名额即时归还。公网部署建议设置。见[HTTP 服务模式](./server.md)的「公网部署防护」。

## webhooks 层

终态事件 Webhook 投递：把回合结束事件（`agent_end`）推给外部 CI / 告警端点。CLI 单次运行与 serve 模式都生效；不配置端点时零开销。

投递语义（第一版边界）：

- **只投递终态**：仅 `agent_end` 一个标签；`events` 里填其他标签会被忽略（记 debug 日志，不报错）。细粒度事件流请走 serve 模式的 SSE。
- **payload 固定白名单**：`event`（固定 `agent_end`）、`session_key`、`timestamp`、`status`（`completed` / `aborted` / `failed`）、`stats`（`message_count` / `tool_call_count` / `duration_ms`）。不携带消息正文、工具参数、模型名与 URL。
- **失败不阻塞主流程**：投递走后台任务，端点挂掉不影响回合。网络错误与 5xx 按配置重试（指数退避 + 抖动，封顶 30s），4xx 不重试；重试耗尽记 warn 日志（session key、host、错误类型），不做离线补发。
- **鉴权只做静态 bearer**：`auth_token` 展开后作为 `Authorization: Bearer <token>` 发出。**不做 HMAC 签名与防重放**，不放行跨信任域投递，只支持同信任域端点；多租户或跨信任域投递需求需另立鉴权方案。
- **多租户边界**：端点配置是进程级的，serve 模式下所有会话都往同一组端点投递（payload 里以 `session_key` 区分）。

### webhooks.endpoints

- 类型：`[[webhooks.endpoints]]` 数组
- 默认值：空数组（不投递）

每个条目为一个投递端点：

```toml
[webhooks]
allow_private_hosts = false      # 公网部署保持 false
max_concurrency = 4              # 投递并发上限（进程级）

[[webhooks.endpoints]]
url = "$CI_WEBHOOK_URL"          # 支持 $ENV 展开；未设置即启动报错
events = ["agent_end"]           # 第一版只支持 agent_end
auth_token = "$CI_WEBHOOK_TOKEN" # 支持 $ENV 展开；不落日志
timeout_secs = 10                # 单次请求超时
max_retries = 3                  # 重试次数（不含首次），仅网络错误与 5xx
retry_backoff_ms = 500           # 退避基数（指数退避，封顶 30s）
```

URL 装配期校验：只接受 `http` / `https`；scheme 缺失、主机名空、解析失败一律启动报错（`config.invalid_webhook`）。

### webhooks.allow_private_hosts

- 类型：`bool`
- 默认值：`false`

是否允许内网 / 回环 / 链路本地目标地址。`false` 时装配期校验 host 解析结果，且**每次投递前重新解析并复验 IP**，命中私网地址即拒绝启动或丢弃投递；这是缓解措施，**不承诺防 DNS rebinding 竞态**（复验通过的 IP 未钉住，reqwest 连接时仍会再解析，存在 TOCTOU 窗口），公网多用户部署前需重新评估。本地与内网 CI 需显式置 `true`，该开关等价于用户显式信任目标地址；与静态 bearer 组合时意味着 token 会发往显式放行的任意地址，两者不互相抵消。公网部署保持 `false`。

### webhooks.max_concurrency

- 类型：`usize`
- 默认值：`4`

投递并发上限（进程级，所有端点共享），防止端点较多时打满连接。

## tools 层

### tools.builtin_enabled

- 类型：`bool`
- 默认值：`true`

是否注册内置原生插件（`builtin.core` / `builtin.fs` / `builtin.skills`）提供的工具（calculator、current_time、文件系统 10 件套与 `skill_read`；`echo` 仅开发构建注册），见[内置工具与文件系统沙箱](./tools.md)。

### tools.enabled_plugins

- 类型：`string[]`（可选）
- 默认值：不配置（全部候选原生插件注册）

按原生插件 id 启停工具。作用域是全部原生插件：内置三个插件与外部通过宿主 API 注册的原生插件一视同仁；wasm 插件不在此配置范围内。`[]`（空数组）表示不注册任何原生插件，与不配置（`None`）含义不同。`builtin_enabled = false` 时内置插件根本不进候选，写在 `enabled_plugins` 里的内置 id 不会触发额外告警；外部插件仍按白名单过滤。未知插件 id 只记告警、不拒绝启动。与 `profile` 同时配置时以 `enabled_plugins` 为准并记告警。

这只是注册白名单，不是权限或信任域边界：关闭某插件仅仅是不注册它的工具，审批、风险策略、审计与沙箱仍按原有链路执行。

### tools.profile

- 类型：`string`（可选）
- 默认值：不配置

命名工具集 profile，展开为一组插件 id。预置 `coding` = `["builtin.core", "builtin.fs", "builtin.skills"]`，保留编码所需的全部内置能力。profile 与 `enabled_plugins` 都是完整白名单：`profile = "coding"` 会排除不在列表里的外部原生插件，若构建中接入了外部原生插件，需把它的 id 加进 `enabled_plugins` 或改用自定义 profile。未知 profile 名只记告警并按未配置处理（注册全部候选插件），不创建空 profile。

编码场景的现成配置见仓库根目录的 `config/coding.toml`，复制为 `ribo.toml` 后填入自己的端点、模型名与 `$ENV` 密钥即可使用。原生插件由构建者决定、wasm 插件按信任域加载。

### tools.output.max_lines

- 类型：`usize`
- 默认值：`1000`

工具输出进入模型上下文前，单个文本块最多保留的行数。`0` = 不按行限制。

### tools.output.max_bytes

- 类型：`usize`
- 默认值：`262144`（256 KiB）

单个文本块最多保留的字节数，按 UTF-8 字符边界切分。`0` = 不按字节限制。两个上限都为 `0` 时该工具跳过截断。默认与内置 fs 工具上限对齐，常规输出行为不变。

### tools.output.strategy

- 类型：`string`（`head` 或 `tail`）
- 默认值：`"head"`

截断方向：`head` 保留开头，`tail` 保留结尾。非法值告警并回退 `head`，不阻断启动。

### tools.output.per_tool

- 类型：子表，键为工具名，值为含 `max_lines` / `max_bytes` / `strategy` 的表
- 默认值：空

对单个工具精确覆盖上限（无通配、无前缀匹配），未命中的工具用上面的默认值。详见[输出截断](./tools.md#输出截断统一防线)。

## harness 层

### harness.root

- 类型：`PathBuf`
- 默认值：`"."`（进程当前目录）

工作空间根：模型文件访问的沙箱根。优先级四档：`--root` > `[harness].root` > 配置文件所在目录 > 当前目录。

### harness.include_environment

- 类型：`bool`
- 默认值：`true`

是否在系统提示中注入环境信息。

## global 层

`[global]` 控制全局域本身（用户级配置的存放位置）。全局域目录内的
`settings.toml` / `auth.toml` / `trusted_projects.toml` / `grants.toml` /
只读挂载点，见[用户级配置（全局域）](./global.md)。`audit/` 目录是
审计日志落点（见[审计与授权](./audit-grants.md)）：审计默认开启、
**无关闭开关**（只能定位目录），随 Global 域生效。

### global.enabled

- 类型：`bool`
- 默认值：`true`

全局域开关（含代码信任闸门与全局配置层合并）。`false` 时禁用；目录不存在时自动禁用（非致命，不会主动创建）。**不控制日志落点**，日志根由 `global.logs_to_global` 独立决定。

### global.logs_to_global

- 类型：`bool`
- 默认值：`false`

日志根独立开关，只在项目 `ribo.toml` 中读取（与 `global.enabled` 一样不从全局 `settings.toml` 读取）：
- `false`（默认）：日志写 `<harness.root>/.ribo/logs/cli.log.<日期>`；
- `true`：日志写 `<global-dir>/logs/cli.log.<日期>`（目录由 `--global-dir` / `[global].dir` / 平台默认配置目录 + `/ribo` 解析；不可用时回退项目 `.ribo/logs` 并记告警）。

与 `global.enabled` 完全正交：关闭全局域仍可单独开启全局日志；启用全局域（信任闸门生效）默认也不会把日志写进全局目录，避免无项目配置的临时运行污染用户级目录。

### global.dir

- 类型：`Option<PathBuf>`
- 默认值：平台默认配置目录（Linux `~/.config/ribo` 等）

全局域目录，须绝对路径（代码不展开 `~`）；`--global-dir` 命令行参数优先级最高。

## 只读挂载点（项目外资源）

只读挂载点（`[fs.mounts]`）**仅可在用户级 `settings.toml` 声明**：项目内路径本就可读，项目外路径的暴露决定权只属用户。声明格式、命名与路径校验规则见[用户级配置（全局域）](./global.md)。

## 查看配置来源

使用一次性子命令查看每个字段来自哪一层：

```bash
ribo config --show-origin
ribo config --explain
```

来源标记同时用于技能清单的 `origin` 属性与 `/skills` 输出，两处保持一致。

## 代码归属

配置模型（`schema`）、分层加载与合并、字段级来源追踪（`origin`）、`auth.toml` 凭据（`credentials`）与项目代码信任读写（`trust`、`code_trust`）位于 `ra-config`，只依赖 `ra-core` 与序列化 / TOML 等基础库；重试、会话轮次与 checkpoint 的共享默认值定义在 `ra_core::defaults`，由 `ra-config`、`ra-provider`、`ra-agent` 共用同一真值。

`ra-cli::config` 重导出 `ra-config` 的全部配置 API 作为兼容门面；运行时装配（`assemble.rs`）、授权钩子（`grants.rs`）与审计日志（`audit.rs`）仍留在 `ra-cli`，配置层不反向依赖运行时 crate。`ra-tui` 的纯配置引用直接使用 `ra_config`，装配入口仍经 `ra_cli::config::assemble`。
