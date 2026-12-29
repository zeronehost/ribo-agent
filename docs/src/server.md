# HTTP 服务模式

`ribo serve` 把 Harness 暴露成 HTTP 服务，让外部程序驱动完整会话。服务层复用既有的会话、事件与网关机制，只加鉴权、多用户隔离与 SSE 转发。

## 启动

服务需要先配置 token 才能启动，没有 token 时直接拒绝，避免裸奔在监听地址上。

```toml
[server]
bind = "127.0.0.1:8080"

[server.tokens]
"my-secret-token" = "alice"
"another-token" = "bob"
```

```bash
ribo serve                          # 用 [server].bind
ribo serve --bind 127.0.0.1:9000    # 命令行覆盖
```

`bind` 默认 `127.0.0.1:8080`。token 映射到用户标识；`Authorization: Bearer <token>` 里的 token 必须和配置里的一项完全一致。生产环境请放在反向代理后面，由反代负责 HTTPS 终结。

## 端点

| 方法与路径 | 行为 |
|---|---|
| `POST /v1/sessions/{key}/messages` | body `{ "text": "...", "parent_id": null }`，驱动一次完整回合，返回新增消息数组；`?stream=1` 切 SSE 事件流 |
| `GET /v1/sessions/{key}/events` | SSE：会话级持续订阅，跨多次运行 |
| `GET /v1/sessions/{key}/messages` | 返回该会话的完整转录 |
| `GET /v1/sessions` | 当前 token 可见的逻辑会话键列表 |
| `POST /v1/sessions/{key}/stop` | 请求取消该会话的当前运行，返回 `{ "stopped": bool }` |
| `POST /v1/sessions/{key}/model` | 会话内运行时切模型，body `{ "provider": "...", "model": "..." }`，返回 `{ "model": "provider/model", "temporary": true }`；不可达模型 400 `validation.model_not_found`，运行中 409 |
| `GET /v1/sessions/{key}/model` | 读取会话内模型覆盖：`{ "provider": "...", "model": "...", "overridden": true }`；未覆盖时 provider/model 为 `null`、`overridden=false` |
| `POST /v1/sessions/{key}/snapshot` | body `{ "name": "..." }`，给当前末尾节点打命名快照，返回 `{ "name": "..." }` |
| `GET /v1/sessions/{key}/snapshots` | 快照记录数组（无快照时为空数组），每条含 `name` / `node_id` / `line` / `ts` / `run_id` |
| `POST /v1/sessions/{key}/rollback` | body `{ "target": "..." }`，按节点 id 或快照名回滚，返回目标节点、放弃消息数与分支摘要；运行中 409，目标不存在 400 |
| `GET /v1/sessions/{key}/usage` | 会话累计用量（总量 / 模型 / 工具三维），尚无用量时返回 `null` |
| `POST /v1/sessions/{key}/steer` | body `{ "text": "..." }`，向挂起运行注入消息，返回 `{ "injected": bool }` |
| `POST /v1/sessions/{key}/approvals/{request_id}` | 回传审批决策或人类参与回答，body `{ "action": "approve" \| "deny" \| "edit" \| "answer", "note": "...", "args": {...}, "grant": {...}, "selected": "...", "answer": "..." }`（见[人工审批](#人工审批)） |

请求里的 `{key}` 是用户命名空间内的逻辑键，必须非空、不含 `/`、`..` 或反斜杠、长度不超过 128。非法键返回 400。

## 会话维护

快照、回滚、用量和模型查看对应 REPL 的 `/snapshot`、`/snapshots`、`/rollback`、`/usage` 与无参 `/model`，直接复用 Harness 的同一套能力。

回滚参数先按节点 id 精确匹配，未命中再按快照名（重名取时间序最新）。目标落在当前叶的直系祖先链上时是 no-op：只切换活跃叶，`abandoned_messages` 为 0，不生成分支摘要；只有目标在另一分支上才放弃分叉段并生成摘要。旧分支始终保留。

`steer` 对应 CLI/TUI「挂起审批期间把普通输入转成 steering」的行为。HTTP 没有「正在输入」的概念，所以单独成一个端点；没有活动运行时返回 `injected: false`，属于正常结果，不是失败。

## 多用户隔离

请求键在服务端拼接成 `{用户}/{key}` 后才落到会话存储。alice 和 bob 都用 `chat` 作为 key 时，实际是两个互不相干的会话。跨用户同名 key 一律返回 404，不泄露对方会话是否存在。

事件流同样按会话隔离：每个会话有独立的广播通道，订阅方只会收到本会话的事件，不会收到其他用户的运行事件。

## 错误响应

错误统一为 `{ "error": { "code": "...", "message": "..." } }`。稳定错误码：

| 错误码 | HTTP 状态 | 含义 |
|---|---|---|
| `auth.invalid` | 401 | 缺失或错误的 token |
| `validation.invalid_key` | 400 | 会话键非法 |
| `validation.invalid_request` | 400 | 请求体不合法（空文本、空白快照名、回滚目标不存在等） |
| `session.not_found` | 404 | 会话不存在（含跨用户探测） |
| `validation.approval_not_found` | 404 | 审批请求不存在 / 已决策 / 已超时 / 跨用户（统一 404，不泄露存在性） |
| `approval.not_found` | 404 | 宿主未装配审批通道（`ribo serve` 默认装配） |
| `session.busy` | 409 | 同会话有运行中的请求 |
| `server.rate_limited` | 429 | 触发全局请求速率限制（带 `Retry-After` 头） |
| `server.sse_limit` | 429 | 并发 SSE 连接数已达上限 |
| `server.internal` | 500 | 服务内部错误 |

## SSE 事件

事件帧的 `event` 字段是事件类型（如 `agent_start` / `tool_execution_end` / `agent_end`），`data` 是对应的 JSON 对象。慢消费者落后时收到 `event: miss` 帧（data 为丢失条数）；连续落后超过 10 次断开连接。

单次运行流（`?stream=1`）在 `agent_end` 后关闭。会话级订阅持续保持，靠 keep-alive 帧维持连接。

单次运行以错误收敛时（未见终态事件回合即失败，或运行任务自身崩溃），流关闭前补发一条 `run_error` 帧，失败路径不会静默关流：

```json
{"type":"run_error","code":"agent.max_iterations","message":"iteration limit exceeded: 150 > 150"}
```

## 断开语义

`[server] cancel_on_disconnect`（默认 `true`）控制客户端断开后进行中回合的去留：

- `true`：断开即取消。服务端在感知连接中断后调用与会话内 `/stop` 相同的取消路径，回合以 `Aborted` 收敛、已产出消息照常落盘，无人观看时不再消耗 token。适合交互式客户端——关页面即停。
- `false`：回合跑完为止，结果在会话历史里，稍后可读。适合「发起后关连接、稍后取结果」的用法。

断开检测依赖服务端向已断开的连接写帧失败（真实 LLM 的增量流几乎每帧都写，检测是即时的）；连续静默的回合最迟在 keep-alive 帧（15s）时感知。取消语义与显式 `POST /stop` 一致；断开取消不影响审批挂起（见「人工审批」）。

## 公网部署防护

默认配置面向本地单机（绑定 `127.0.0.1`、无速率限制、无连接上限）。要绑定 `0.0.0.0` 或公网地址前，建议配置 `[server]` 的两个防护项：

- `rate_limit_per_minute`：全局每分钟最大请求数。计数为固定窗口，覆盖全部路由（含鉴权失败的请求与文档路由）——计数先于鉴权，无效 token 无法绕过配额。超限返回 429 与 `server.rate_limited`，带 `Retry-After` 头（窗口重置剩余秒数）。
- `max_sse_connections`：并发 SSE 连接上限，覆盖单次运行流（`?stream=1`）与会话级订阅（`/events`）。占满后新连接返回 429 与 `server.sse_limit`；已有连接结束或断开后名额即时归还。

两项均不配置时行为同旧版（不限）。公网部署还应注意：token 用高熵随机值（鉴权为 SHA-256 摘要查表，执行路径与输入长度、token 表规模无关）；TLS 终止建议交给前置反向代理处理，本服务只做应用层鉴权与隔离。

## 人工审批

`ribo serve` 装配 HTTP 审批通道：风险策略命中 `ask` 时，工具调用挂起等待人工决策，`approval_request` 投影帧经该会话的 SSE 流广播（`event` 与 `data.type` 均为 `approval_request`）：

```json
{"type":"approval_request","request_id":"req-1799999999999-1","tool":"fs.write","call_id":"call_1","args_display":"{\"path\": \"/etc/hosts\"}","suggested_edit":null,"reason":"系统目录写入需人工确认"}
```

挂起期回合继续等待：等待超时（`[approval].timeout_secs`，默认 120s）fail-closed 拒绝；挂起期间 `POST /stop` 以取消语义收敛。断连行为随 `[server] cancel_on_disconnect`：默认断开即取消回合，挂起中的审批请求随之终结（重连后可重新订阅，但已广播的帧不会重放）；置 `false` 时断连不取消回合，审批继续等待决策。

决策走 `POST /v1/sessions/{key}/approvals/{request_id}`，body 字段：

| 字段 | 类型 | 说明 |
|---|---|---|
| `action` | string | 必填：`approve` / `deny` / `edit` / `answer` |
| `note` | string? | 人工备注（deny 的拒绝理由 / edit 的说明） |
| `args` | object? | `action=edit` 时的改后完整参数，缺失 400 |
| `grant` | object? | 批准时附即席授权：`{ "kind": "oneshot" \| "session" \| "ttl", "tool": "...", "note": "...", "secs": 3600 }`（`secs` 仅 ttl，`tool` 缺省用被审批的工具名） |
| `selected` | string? | `action=answer` 时选中的预设选项（自定义 / 自由输入留空） |
| `answer` | string? | `action=answer` 时的回答正文（自定义 / 自由输入必填；`selected` 与 `answer` 均空时 400） |

`request_id` 按 `{用户}/{key}` 命名空间校验归属：跨用户或未知 `request_id` 统一 404 `validation.approval_not_found`。`ribo serve` 之外内嵌 ra-server 的宿主可用 `ServerState::with_approval_router` 装配审批通道，未装配时该端点 404 `approval.not_found`。

### 人类参与提问

模型调用主会话级 `ask_user` 时，同一 SSE 流广播 `human_question` 帧（`event` 与 `data.type` 均为 `human_question`），`options` 已由宿主强制追加 `custom_option`（「自定义（输入你的需求）」）：

```json
{"type":"human_question","request_id":"req-1799999999999-2","tool":"ask_user","call_id":"call_2","question":"选哪种实现？","options":["方案 A","方案 B","自定义（输入你的需求）"],"custom_option":"自定义（输入你的需求）"}
```

以 `POST /v1/sessions/{key}/approvals/{request_id}` 提交 `{ "action": "answer", "selected": "方案 B" }` 选中预设项，或提交 `{ "action": "answer", "answer": "保留旧接口" }` 回传自定义 / 自由输入。回答作为工具结果回灌模型；当前会话已有计划且 `planning = true` 时主循环追加重新规划指令。挂起超时或通道不可用时工具降级为「自行决策」文本，不触发失败熔断。

## OpenAPI 规格

API 规格由 utoipa 在编译期从 handler 注解生成，两个公开路由（无需鉴权）：

| 路径 | 行为 |
|---|---|
| `GET /api-docs/openapi.json` | OpenAPI 3.1 规格 JSON，含全部端点、请求体 schema、200 成功响应体 schema 与错误码 |
| `GET /docs` | 基于 Scalar 的 API 参考页（渲染器从公共 CDN 加载），数据源即上面的规格 |

每个端点的 200 响应都声明了响应体结构：JSON 端点指向 `components.schemas` 里的专用 DTO（消息数组为 `MessageView`，另有停止、模型切换 / 查看、审批决策、快照、回滚、用量、注入等），无用量时响应为 `null`；两个 SSE 端点（`?stream=1` 的 messages 与 `/events`）声明为 `text/event-stream`。这些 DTO 在 `server/src/response.rs`，与实际返回 JSON 形状一致。

这两个端点只描述 API 形态，不含用户数据；所有会话数据端点仍全部走 Bearer 鉴权。宿主内嵌 ra-server 时可用 `ra_server::ApiDoc::openapi()` 自行导出或聚合规格。注意：`/docs` 页面引用 CDN 脚本，离线环境直接消费 openapi.json。

## 不做的事

不支持 WebSocket、HTTPS 终结、多实例共享存储、Web UI，也不在服务层做限流或配额（预算熔断在 agent 层）。这些能力要么由反代承担，要么属于后续演进。
