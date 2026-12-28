# 附录：完整配置示例

以下是与 schema 逐字段对应的完整配置模板，与仓库根目录的
`ribo_example.toml` 同源（该文件始终是权威版本，
本页为其快照，可能存在不一致的，以 `ribo_example.toml` 为准）。复制为 `ribo.toml` 并填入真实端点与密钥即可使用；
密钥一律走 `$ENV_NAME` 占位，不落盘。

示例中的值与代码 `Default` 一致。

```toml
# ── provider 层 ─────────────────────────────────────────────
# adapter 白名单：openai-chat | openai-responses | anthropic
# api_key 支持 "$ENV_NAME" 占位（运行时读环境变量，未设置则跳过该 provider）。
# 一个 provider 可挂多个模型（models 数组）；窗口随模型走。
[[providers]]
provider_id = "chat-primary"
adapter = "openai-chat"
base_url = "https://your-endpoint.example.com"
api_key = "$OPENAI_API_KEY"

# 兼容开关（可选）：内网网关不认 stream_options / strict /
# 非标准输出上限字段名时逐项关闭；缺省 = 现行为，旧配置不用改。
# [providers.compat]
# supports_usage_in_streaming = false   # 网关不认 stream_options 时关闭
# max_tokens_field = "none"             # auto | max_tokens | max_completion_tokens | max_output_tokens | none
# supports_strict_mode = false          # 网关不支持 strict 时关闭
# 注意：anthropic 通道的 max_tokens_field 只能是 auto / max_tokens（必填字段）。

[[providers.models]]
id = "your-model-name"
context_window = 131072       # 可选，默认 8192；按模型供应商文档填写
                                # 用途：状态行 ctx 占比分母 + 压缩触发预算
# max_tokens = 16384          # 可选，单次生成输出上限；缺省沿用提供方默认

[[providers]]
provider_id = "anthropic-backup"
adapter = "anthropic"
base_url = "https://your-anthropic-endpoint.example.com"
api_key = "$ANTHROPIC_API_KEY"

[[providers.models]]
id = "your-model-name"

# ── routing 层（默认入口 + 降级规则）─────────────────────────
# default 为显式二元组：引用上面某通道 models 中的模型。
[routing]
default = { provider = "chat-primary", model = "your-model-name" }

# 降级规则：按声明顺序，首条 match 命中的规则生效。
# match 两形态：{ provider, model } 精确 / { provider } 通配；
# targets 两形态：{ provider, model } 显式 / { provider } 同名→目标默认。
[[routing.fallback]]
match = { provider = "chat-primary" }
targets = [
  { provider = "anthropic-backup" },
]

# ── retry 层 ────────────────────────────────────────────────
# 未配置字段显式取 RetryPolicy::default()（max_backoff 30s、multiplier 2.0）。
[retry]
max_retries = 3                # 默认 3（不含首次请求）
initial_backoff_ms = 500       # 默认 500，首次重试基础退避
jitter_ratio = 0.25            # 默认 0.25，延迟 ±25% 随机抖动

# ── compression 层 ──────────────────────────────────────────
# enabled = false 时本段其余参数全部不生效；summarizer_model 缺省时使用
# 主模型生成摘要（默认同模型），显式指定的模型必须已在 providers 注册。
[compression]
enabled = false                # 默认 false：未显式开启绝不丢弃历史
trigger_ratio = 0.75           # 默认 0.75，估算 token 超过 context_window × 比例触发
keep_recent_ratio = 0.25       # 默认 0.25，recent 保留预算占可用输入预算比例（范围 0.05–0.90）
# summarizer_model = "..."     # Option 字段：注释掉即 None（默认），使用主模型生成摘要；
#                              # 填写则用该模型生成摘要，未注册拒绝启动
max_summary_chars = 2048       # 默认 2048，摘要按字符截断
hysteresis_ratio = 1.10        # 默认 1.10，估算需达到上次触发的该倍数才重摘要（范围 1–10）
cooldown_checks = 2            # 默认 2，最小判定次数间隔（冷却期复用摘要、不调 LLM，≤100）
enable_incremental = true      # 默认 true，增量压缩（false = 每次全量摘要）
incremental_rebuild_every = 8  # 默认 8，每 N 次增量强制全量重建（范围 1–32；
                                # 仅增量开启时生效；1 = 每次全量，与 false 等价）
# max_summary_input_tokens = 0 # 默认 0 = 自动取 min(摘要模型窗口 70%, 可用输入预算)；
#                              # >0 手动指定摘要输入上限，超过自动上限启动即报错
summary_timeout_secs = 120     # 默认 120，摘要链路总截止秒数（范围 5–600），超时走降级链

# ── session 层 ──────────────────────────────────────────────
[session]
default_key = "default"        # 默认 "default"，REPL 启动会话键（/sessions <名称> 切换）
max_iterations = 150           # 默认 150；单回合最大迭代轮数，超限返回 agent.max_iterations
checkpoint_max_bytes = 0       # 默认 0（关闭）；逐轮落盘的未落盘字节阈值，0 禁用该维度
checkpoint_max_turns = 1       # 默认 1（每轮落盘）；自上次落盘以来的轮次阈值，0 禁用该维度

# ── tools 层 ────────────────────────────────────────────────
# fs 沙箱 = harness.root（v3：无独立 fs_root 配置；项目外数据走挂载点）。
[tools]
builtin_enabled = true         # 默认 true，注册全部内置原生插件
# enabled_plugins = [...]      # 可选：按插件 id 启停全部原生插件
# profile = "coding"           # 可选：命名工具集 profile，与 enabled_plugins 二选一

# 输出统一截断（进入模型上下文前；默认与内置 fs 工具上限对齐）
[tools.output]
max_lines = 1000               # 默认 1000；0 = 不按行限制
max_bytes = 262144             # 默认 256 KiB；0 = 不按字节限制
strategy = "head"              # 默认 head；tail = 保留结尾

# [tools.output.per_tool.<工具名>] 可对单个工具精确覆盖 max_lines/max_bytes/strategy

# ── memory 层（长期记忆，默认关闭）──────────────────────────
# [memory]
# enabled = false               # 默认 false；开启后投影 + 系统提示注入，改变模型输入
# max_items = 5                 # 默认 5，每次注入的最大条数
# max_chars = 1024              # 默认 1024，注入段最大字符数
# min_score = 0.3               # 默认 0.3，命中分数下限
# extractor = "rule"            # 默认 rule，可选 llm；rule 只认显式句式、无模型调用，
#                               # llm 调用主模型做结构化提取，每次投影产生 token 成本
#
# ── harness 层 ──────────────────────────────────────────────
[harness]
root = "."                     # 默认 "."（进程 cwd），内部产物集中 .ribo/：
                               # .ribo/skills/、.ribo/plugins/、.ribo/sessions/、
                               # .ribo/trusted_keys.json；可被 --root 覆盖
include_environment = true     # 默认 true，系统提示注入 <environment> 段

# ── global 层（全局域，跨项目共享；默认启用）─────────────────
# [global]
# enabled = true                 # 默认 true；全局域/信任闸门开关，目录不存在时自动禁用（非致命）
# logs_to_global = false         # 默认 false；独立控制日志根：true 才写 <global-dir>/logs，
#                                # false 写 <harness.root>/.ribo/logs（与 enabled 正交）
# dir = "/home/you/.config/ribo" # 可选；须绝对路径（~ 不展开）；--global-dir 优先；
#                                # 未设置时用平台默认配置目录 + /ribo。
#                                # 全局配置 settings.toml、auth.toml 与信任记录
#                                # trusted_projects.toml 位于该目录。
#
# ── plugins 层（WASM 插件装配，默认关闭）─────────────────────
# enabled = true 时启动期加载插件：固定扫描 .ribo/plugins/ 下全部 *.wasm
#（缺失 = 软跳过；最小权限：无注入 config、ACL 全关）+ 逐条加载 entries
# 显式清单（可声明 ACL 与注入 config）。任一插件加载 / 注册失败 →
# 启动致命错误（禁止半装配）。
# [plugins]
# enabled = false
#
# [plugins.verify]               # 来源校验（默认 require_signature = false）
# require_signature = true       # 生产须开启：每条插件都要有有效 Ed25519 签名；
#                                # 公钥白名单固定为 .ribo/trusted_keys.json
#                                #（缺失 → plugin_trusted_keys_missing 启动致命）
#
# [[plugins.entries]]            # 显式清单：可逐插件声明 ACL 与 config
# path = "plugins/demo.wasm"     # 相对 harness.root；绝对路径 / ".." 逃逸 → 启动致命
# manifest = "manifest.json"     # 权威清单（guest 自述降级为交叉校验）
# provenance = "provenance.json" # 侧载签名块（require_signature = true 时必需）
#                                #   {"signer_id":"release","signature":"<128 hex>","wasm_digest":"<64 hex>"}
#
# [plugins.entries.acl]          # 能力由宿主注入，不信任 guest 自述（默认全关）
# log = true
# storage = true
# http = true
# http_hosts = ["api.example.com"]  # http 出站白名单（空 = 实际不可出站）
# memory_limit_bytes = 16777216     # 可选：线性内存覆写（只能收紧 32MB）
# storage_quota_bytes = 262144      # 可选：storage 配额覆写（只能收紧 1MB）
# timeout_ceiling_ms = 5000         # 可选：单工具超时上限覆写（只能收紧 60s）
#
# [plugins.entries.config]       # 注入插件的 config（args 信封）
# greeting_prefix = "你好"
#
# ── 只读挂载点（[fs.mounts]，仅全局 settings.toml）────────
# 模型默认只能读工作目录内文件。项目外共享数据在全局配置声明挂载点；
# 项目 ribo.toml 无权声明（写了会被 warning + 忽略）：
# [fs.mounts]
# datasets = "/mnt/company-data"   # 绝对路径、必须存在、不能在工作目录内
# read("datasets://a/b.jpg") 只读访问；write 返回 plugin.plugin_forbidden
# 保留字：ribo / resources / fs / http / https 不可用作挂载名
```

## 全局域目录布局

全局域（默认平台配置目录 + `/ribo`，`--global-dir` 可覆盖）下的文件：

```text
<global-dir>/ribo/
├── settings.toml          # 全局默认配置；[fs.mounts] 只读挂载点仅在此声明
├── auth.toml              # api_key 凭证（0600，优先级低于配置文件显式值）
└── trusted_projects.toml  # 项目代码信任记录（ribo trust add/remove 维护）
```

项目域（`harness.root`）下的内部产物集中在 `.ribo/`：

```text
<harness.root>/
└── .ribo/
    ├── skills/            # 项目技能（固定扫描根）
    ├── plugins/           # 插件 wasm（固定扫描目录；缺失 = 软跳过）
    ├── sessions/          # 会话存储
    ├── memory/            # 长期记忆（records.jsonl / cursor.json，[memory] 启用时）
    ├── logs/              # 日志（默认落点；仅 [global] logs_to_global = true 时改写全局目录）
    └── trusted_keys.json  # 插件签名公钥白名单（require_signature=true 时必须存在）
```

## TOML 配置文件清单与维护方式

TOML 配置文件分三类维护：**手动维护**（可直接编辑）、**命令维护**（走对应子命令；直接手改会保留注释但不做校验）、**自动生成**（由程序写入，勿手动维护）。

### ① `ribo.toml`（项目配置）— 手动维护

项目根目录；探测规则与逐层字段见上文完整示例与[配置详解](./configuration.md)。

### ② `<全局域>/settings.toml`（全局默认配置）— 手动维护

字段与 `ribo.toml` 完全一致（project 同名字段覆盖 global）；
**`[fs.mounts]` 仅在此文件声明有效**。

```toml
[routing]
default = { provider = "chat-primary", model = "your-model-name" }

[[providers]]
provider_id = "chat-primary"
adapter = "openai-chat"
base_url = "https://your-endpoint.example.com"
api_key = "$OPENAI_API_KEY"      # 留空时从 auth.toml 补充（Global 来源）

[[providers.models]]
id             = "your-model-name"
context_window = 131072        # 可选，默认 8192；ctx 占比与压缩预算共用
# max_tokens    = 16384        # 可选，单次生成输出上限

[retry]
max_retries = 3

[fs.mounts]                      # 只读挂载点：项目配置无权声明
datasets = "/mnt/company-data"
```

### ③ `<全局域>/auth.toml`（凭证）— 命令维护

由 `ribo auth login <provider_id>` / `ribo auth logout <provider_id>` 维护；
文件不存在时首次使用自动创建（权限 0600）。仅对 **Global 来源且 api_key
为空** 的 provider 生效（项目配置显式填写的 key 优先）。

```toml
[providers.chat-primary]
api_key = "sk-..."               # ribo auth login 写入
# created_at = 2026-11-20T10:00:00Z
# oauth_access_token = "..."
# oauth_refresh_token = "..."
# expires_at = 2026-12-01T00:00:00Z
# scopes = ["read", "write"]
```

### ④ `<全局域>/trusted_projects.toml`（项目代码信任）— 命令维护

由 `ribo trust add/remove/list <project-path>` 维护；`trust remove`
只把 `code_trust` 置 `false`，条目保留。

```toml
version = 1

[projects."/home/user/proj-a"]
code_trust = true
trusted_at = "2026-11-17T10:00:00Z"
trusted_by = "user"
note = "reviewed by reading plugins/*.wasm"
```

### ⑤ `<项目域>/.ribo/trusted_keys.json`（插件签名公钥白名单）— 手动维护

`[plugins.verify].require_signature = true` 时**必须存在且非空**，
缺失 → `plugin_trusted_keys_missing` 启动致命。内容为 JSON 格式
（provenance 通道 JSON-only，扩展名与内容一致）：

```json
{"keys":[{"id":"release","public_key":"<64 位 hex，Ed25519 公钥>"}]}
```

### 自动生成产物（勿手动维护）

| 产物 | 位置 | 说明 |
| :--- | :--- | :--- |
| 会话存储 | `<root>/.ribo/sessions/{hash前2}/{hash}.jsonl` | JSONL 会话流，程序自动读写；文件名取会话键的 blake3 哈希，原始键在首行 meta |
| 长期记忆 | `<root>/.ribo/memory/records.jsonl`、`cursor.json` | `[memory] enabled = true` 时由投影器写入；旧 `<root>/memory/` 不读取、不迁移 |
| 日志 | `<root>/.ribo/logs/cli.log.<日期>`（仅 `[global] logs_to_global = true` 时为 `<global-dir>/logs/`） | 按日滚动，非阻塞写入线程持有；全局目录不可写时回退项目 `.ribo/logs` |

## 相关章节

- 配置文件选择与降级语义：[配置详解](./configuration.md)
- 信任模型：[两级信任域与两档信任](./trust.md)
- 插件与签名：[插件配置](./plugins.md)、[插件装配、签名与发布](./plugin-release.md)
