# 命令行参数与子命令

`ribo` 与 `ribo-tui` 共用同一套参数解析规则。

## 全局参数

| 参数 | 说明 |
| :--- | :--- |
| `-c, --config <PATH>` | 配置文件路径。未指定时自动探测当前目录的 `ribo.toml`，缺失则进入 Mock 模式（debug 构建；release 下无 provider 报错退出）。 |
| `--root <PATH>` | 覆盖配置中的工作空间根目录（`harness.root`，默认进程 cwd） |
| `--global-dir <PATH>` | 覆盖全局域目录（默认平台配置目录 + `/ribo`） |
| `--allow-duplicate-plugin-id` | 允许跨源重复的 plugin_id（首声明胜出）；默认拒绝并启动致命 |

不带任何子命令时，直接进入 REPL（行为与旧版本完全一致）。

## 长驻子命令

### HTTP 服务 `serve`

```bash
ribo serve [--bind ADDR]
```

以 HTTP 服务模式启动，按 token 隔离多用户会话，详见[HTTP 服务模式](./server.md)。`--bind` 覆盖配置里的 `[server].bind`。未配置 token 时拒绝启动。

## 无头子命令

三种模式都不进 TUI，装配 Harness 后直接驱动，stdout 是程序可消费的协议通道，日志只写文件。三种模式共用 `--session`（会话键，默认 `default`）；同名会话续用，与 REPL 一致落盘。

### 单次运行 `print` / `json`

```bash
ribo print "<prompt>" [--session KEY]   # stdout 只输出最终助手文本
ribo json "<prompt>" [--session KEY]    # stdout 输出 NDJSON 事件流
```

`print` 成功时退出码 0，失败时非 0，错误摘要以 `code: message` 单行写 stderr。`json` 每行一个事件的 JSON 对象（`type` 字段为事件类型），末行是固定字段集的摘要：

```json
{"type":"run_end","ok":true,"session":"default","code":null}
```

`ok` 为 false 时 `code` 是错误码；消费方只依赖 `type` / `ok` / `session` / `code` 四个字段，后续追加字段不破坏兼容。

两种模式都不装配交互审批通道：风险策略命中 `ask` 时按 fail-closed 拒绝（`tool.denied`），不留挂起窗口。需要人工审批的场景请用 REPL、TUI、`rpc` 或 `serve`。

### RPC 循环 `rpc`

```bash
ribo rpc [--session KEY]
```

stdin 逐行读 NDJSON 命令，stdout 逐行回 NDJSON 响应与事件。stdin 关闭后等当前运行收尾再退出（退出码 0）。请求对象：

| 字段 | 类型 | 说明 |
| :--- | :--- | :--- |
| `type` | string | `prompt` / `abort` / `list_sessions` / `status` / `set_model` / `approve` |
| `id` | string | 客户端生成的关联 ID，所有响应与事件回带 |
| `session` | string | 会话键，缺省用 `--session` |
| `text` | string | `prompt` 的用户文本，不可为空 |
| `parent_id` | string? | `prompt` 的分支父节点 ID |
| `provider` / `model` | string | `set_model` 参数：目标模型二元组，`provider` 省略时沿用装配默认 provider；未知模型回 `agent.model_not_found`，运行中回 `agent.session_busy` |
| `request_id` | string | `approve` 的目标请求 ID（来自 `approval_request` 帧），缺失或空白回 `rpc.bad_request` |
| `action` | string | `approve` 的决策：`approve` / `deny` / `edit` / `answer` |
| `args` | object | `action=edit` 时的改后完整参数；缺失回 `rpc.bad_request` |
| `note` | string? | `deny` / `edit` 的人工备注 |
| `selected` | string? | `action=answer` 时选中的预设选项（来自 `human_question` 帧的 `options`） |
| `answer` | string? | `action=answer` 时的自定义 / 自由输入回答；与 `selected` 均空回 `rpc.bad_request` |

响应对象：`{"type":"result","id":...,"ok":...,"code":...}`（`ok=true` 时省略 `code`）；`list_sessions` 额外带 `sessions` 数组，`status` 带 `provider` / `model` / `session`。运行期事件先原样流出（附加同一 `id`），再写最终 result。协议错误是 `{"type":"error","code":"rpc.unknown_command"|"rpc.bad_request","id":...}`。

### RPC 审批

风险策略命中 `ask` 时，审批请求作为独立 NDJSON 行推送（不与运行事件混流，不带关联 `id`）：

```json
{"type":"approval_request","id":"req-1799999999999-1","session":"work","tool":"fs.write","call_id":"call_1","args_display":"{\"path\": \"/etc/hosts\"}","suggested_edit":null,"reason":"系统目录写入需人工确认"}
```

客户端以 `{"type":"approve","id":"<关联ID>","request_id":"...","action":"approve|deny|edit"}` 回传决策，回合在工具链内挂起等待；`request_id` 不存在 / 已决策 / 已超时统一回 `{"ok":false,"code":"approval.not_found"}`，不泄露通道内部状态。等待超时（`[approval].timeout_secs`，默认 120s）fail-closed 拒绝，等待期间 `abort` 以 `provider.cancelled` 收敛。

模型调用 `ask_user` 时同样经审批桥挂起，并推送 `human_question` NDJSON 帧（`question`、`options` 含强制追加的 `custom_option`），客户端以 `{"type":"approve","id":"<关联ID>","request_id":"...","action":"answer","selected":"..."}` 或 `"answer": "<自定义需求>"` 回传回答；回答作为工具结果回灌模型，已有计划且 `planning = true` 时追加重新规划指令。超时或通道不可用时工具降级为自行决策。

同一时刻至多一个 prompt 在跑；运行期收到新 prompt 回 `rpc.busy`，不排队。`abort` 调用会话取消，运行中的 prompt 以 `{"ok":false,"code":"provider.cancelled"}` 收尾，进程继续接受下一命令。当前版本不复用 REPL 的 TUI 渲染，也不做多路复用并发 prompt。

## 一次性子命令

子命令在装配 REPL 之前执行，打印结果后退出（`serve` 除外，它长驻运行）。

### 凭证管理 `auth`

```bash
ribo auth login <provider> [--api-key KEY]   # 设置 API key；省略 --api-key 时交互提示输入
ribo auth status                             # 列出已配置 provider（不显示密钥）
ribo auth logout <provider>                  # 删除 provider
```

`login` 未传 `--api-key` 时会先打印提示，再从 TTY **无回显**读取密钥（输入内容不会显示在终端）：

```text
$ ribo auth login openai
请输入 provider `openai` 的 API key：
```

> 无回显输入要求 TTY；脚本 / CI 等非交互场景请用 `--api-key KEY` 传入。

> `auth` 必须带子命令；不带时 clap 打印帮助并以状态码 2 退出。查看状态请用 `ribo auth status`。

### 信任管理 `trust`

```bash
ribo trust add <path> [--note NOTE]    # 授予项目代码信任
ribo trust remove <path>               # 撤销代码信任（保留条目，置 false）
ribo trust list                        # 列出全部信任记录
```

信任记录保存在全局域目录的 `trusted_projects.toml`，使用 `toml_edit` 写入，**保留用户手写注释**。首次使用时自动创建文件。`add` / `remove` 动作写 `trust_change` 审计记录（见[审计与授权](./audit-grants.md)）。

### 工具授权 `grants`

```bash
ribo grants add <tool> [--scope oneshot|ttl|session] [--ttl-secs SECS]
                [--session KEY] [--note NOTE]     # 添加授权
ribo grants list                                  # 列出全部授权
ribo grants revoke <id>                           # 撤销指定 id
```

工具授权（默认 oneshot，命中一次即失效）。scope 与评估语义详见[审计与授权](./audit-grants.md)；`--scope session` 需要 `--session <key>`（会话键必填），会话关闭或进程重启即失效；`--session` 仅在 `--scope ttl` 下作为会话限定维度（oneshot 传入报错）。授权动作本身写 `grant_change` 审计。

### 配置诊断 `config`

```bash
ribo config --show-origin    # 显示每个配置字段的来源域
ribo config --explain        # 同上（含冲突解释）
```

输出示例：

```text
配置来源（未列出的字段为 default）：
  harness.root = cli
  retry.max_retries = global
```

来源域包括 `default` / `global` / `project` / `cli`。

### 插件概览 `plugins`

```bash
ribo plugins list
```

输出插件条目（Plugin Entries）与只读挂载点（Read-only mounts，若有）：

```text
Plugin Entries:
  - plugins/echo.wasm  [project]

Read-only mounts:
  - datasets        /mnt/datasets                     [project, data]
  - company         /opt/company/plugins              [global, plugins]
```

### 健康自检 `doctor`

```bash
ribo doctor [--live]
```

把启动前能静态判断的健康状况集中报告出来，遇到「跑了没反应」「插件没加载」「技能找不到」时先跑它定位。默认只做本地检查，不访问网络、不要求密钥，因此无凭证环境也能完整跑完。

输出分配置、凭证、工作区、审计四段，每项带 `[OK]` / `[WARN]` / `[FAIL]` / `[SKIP]` 前缀，末尾汇总「N 项通过 / M 项告警 / K 项失败」。检查覆盖配置解析与来源、模型与路由声明、凭证是否配置、fs 只读挂载、插件路径与代码信任、技能目录与 frontmatter、工作区可写性、审计目录可用性。报告只显示 provider id 与路径的工作区相对形式，不打印任何 API key 或 token。

示例：

```text
配置
  [OK] 配置解析：ribo.toml
  [OK] 配置来源：harness.root=Project
  [SKIP] 模型连通：加 --live 检查

凭证
  [WARN] 凭证：未设置任何 provider（ribo auth login <provider>）

工作区
  [OK] 插件：无显式声明
  [OK] 技能目录：0 个技能解析通过
  [OK] 工作区：.ribo/sessions 可创建

1 项通过 / 1 项告警 / 0 项失败
```

`--live` 默认关闭。开启后用 `[routing].default` 指向的模型发一次最小请求（5 秒超时、不重试），只报告可达与耗时，不输出响应正文或请求头。mock 模式下无真实 provider，连通项标 `[SKIP]`。

doctor 是给人看的报告，有 `[FAIL]` 时仍以退出码 0 结束，保证一次看全所有问题；它不能当 CI 门禁使用，也不自动修复任何问题。

### 调试回放 `replay`

```bash
ribo replay --session <KEY> [--run RUN_ID] [--leaf NODE_ID]
           [--json] [--show-compaction] [--no-pause]
```

只读回放一段历史 run：从会话 JSONL 重建循环事件序列，逐步推进并停在工具调用边界，能看原始输出与压缩前后对比。全程只读——不重放模型调用（不联网、不消耗 token）、不写盘、不物化 Session。

参数：

- `--session <KEY>`：会话键（`/sessions` 列表里的名字）；
- `--run <RUN_ID>`：指定 run。缺省时先列出该会话的全部 run（起止行 / 消息数 / 是否闭合）；只有一个 run 时自动选中；
- `--leaf <NODE_ID>`：分支会话的回放路径节点 id，缺省沿活跃叶；旧格式会话（记录无 id）按文件序线性回放并标注 `legacy linear session`；
- `--json`：输出 NDJSON 事件流（`user_input` / `message_end` / `tool_start` / `tool_end` / `landmark`），供外部工具消费，不进入交互单步；
- `--show-compaction`：末尾追加压缩前后对比视图；
- `--no-pause`：连续播放，不在工具边界暂停。

交互键位：回车推进到下一个工具边界（显示工具名、参数全文、结果与错误标注）；`t` 显示当前边界完整内容（不截断）；`q` 提前退出。

工具结果按 `tool_call_id` 与发起调用配对——并行批的结果完成序与源顺序解耦，按 id 配对才能还原正确对应。`compaction` 界标不带 run_id，按消息区间近似归属并标注 `(approximate)`；`run_end` / `partial` 自带 run_id，归属精确。

压缩对比视图：原始视图 = 该 run 结束前的全部消息；压缩视图 = 摘要文本 + 保留的近期消息。压缩记录带保留集节点 id 时精确重建；旧记录（无该字段）按「界标之后的消息」近似重建，标注 `reconstructed (approximate)`。

### 失败请求体落盘（排障）

提供方返回非 2xx 时，如需核对发出去的原始请求 JSON，可在启动前设置 `RIBO_DUMP_FAILED_REQUEST_DIR` 指向一个本地目录：

```bash
RIBO_DUMP_FAILED_REQUEST_DIR=.ribo/logs/request-dumps CUSTOM_API_KEY=... cargo run -- print "继续"
```

未设置或为空时完全关闭，不产生额外写盘。开启后仅当响应非 2xx 时，把该次请求的原始 body 以 `failed-<毫秒时间戳>-<进程号>-<状态码>-<模型>.json` 写入指定目录，日志记下文件路径；请求头（含鉴权密钥）与成功请求一律不落盘。3xx/超时等场景不落盘，落盘失败只记告警、不改原有错误语义。目录内容可能包含会话正文，排障结束请自行清理。

## 退出码

成功为 0；参数解析失败、装配失败或子命令执行失败为非 0（通常为 1 或 2），错误信息打印到 stderr。
