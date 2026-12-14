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
| `POST /v1/sessions/{key}/model` | 会话内运行时切模型（第 17 项），body `{ "provider": "...", "model": "..." }`，返回 `{ "model": "provider/model", "temporary": true }`；不可达模型 400 `validation.model_not_found`，运行中 409 |

请求里的 `{key}` 是用户命名空间内的逻辑键，必须非空、不含 `/`、`..` 或反斜杠、长度不超过 128。非法键返回 400。

## 多用户隔离

请求键在服务端拼接成 `{用户}/{key}` 后才落到会话存储。alice 和 bob 都用 `chat` 作为 key 时，实际是两个互不相干的会话。跨用户同名 key 一律返回 404，不泄露对方会话是否存在。

事件流同样按会话隔离：每个会话有独立的广播通道，订阅方只会收到本会话的事件，不会收到其他用户的运行事件。

## 错误响应

错误统一为 `{ "error": { "code": "...", "message": "..." } }`。稳定错误码：

| 错误码 | HTTP 状态 | 含义 |
|---|---|---|
| `auth.invalid` | 401 | 缺失或错误的 token |
| `validation.invalid_key` | 400 | 会话键非法 |
| `validation.invalid_request` | 400 | 请求体不合法（如空文本） |
| `session.not_found` | 404 | 会话不存在（含跨用户探测） |
| `session.busy` | 409 | 同会话有运行中的请求 |
| `server.internal` | 500 | 服务内部错误 |

## SSE 事件

事件帧的 `event` 字段是事件类型（如 `agent_start` / `tool_execution_end` / `agent_end`），`data` 是对应的 JSON 对象。慢消费者落后时收到 `event: miss` 帧（data 为丢失条数）；连续落后超过 10 次断开连接。

单次运行流（`?stream=1`）在 `agent_end` 后关闭。会话级订阅持续保持，靠 keep-alive 帧维持连接。

## OpenAPI 规格

API 规格由 utoipa 在编译期从 handler 注解生成，两个公开路由（无需鉴权）：

| 路径 | 行为 |
|---|---|
| `GET /api-docs/openapi.json` | OpenAPI 3.1 规格 JSON，含全部端点、请求体 schema 与错误码 |
| `GET /docs` | 基于 Scalar 的 API 参考页（渲染器从公共 CDN 加载），数据源即上面的规格 |

这两个端点只描述 API 形态，不含用户数据；所有会话数据端点仍全部走 Bearer 鉴权。宿主内嵌 ra-server 时可用 `ra_server::ApiDoc::openapi()` 自行导出或聚合规格。注意：`/docs` 页面引用 CDN 脚本，离线环境直接消费 openapi.json。

## 不做的事

不支持 WebSocket、HTTPS 终结、多实例共享存储、Web UI，也不在服务层做限流或配额（预算熔断在 agent 层）。这些能力要么由反代承担，要么属于后续演进。
