# 审计与授权

审计日志与临时 / 限时授权是两条配套的安全基座：审计回答「发生过什么」，授权回答「哪些操作被预先放行」。

## 审计日志

审计记录落在 `<全局域根>/audit/audit-YYYYMMDD.jsonl`，append-only、按天分文件，单行 JSON。**审计写入不走 tracing**——任何日志级别或过滤配置都关不掉，也没有关闭开关。审计目录不可用（权限 / 磁盘满）不中断主流程，失败累计计数可在长驻进程经 `AuditLogger::write_failures` 自检；`ribo doctor` 会报告审计目录可用性（写失败计数是进程内状态，doctor 独立进程看不到，只报静态可用性）。

审计文件应位于**本地文件系统**：行间不交错依赖 OS 的 append 原子性，NFS 等网络文件系统不保证这一点，不做跨文件系统补偿。

### 记录结构

```json
{"ts": "2026-12-14T03:00:00Z", "kind": "tool_call", "actor": null, "session": null,
 "run_id": null, "subject": "fs.write", "decision": "start",
 "reason": null, "args_digest": {"path": "<hash:bdb93d1f>", "content": "<redacted>"},
 "request_id": null}
```

`kind` 枚举一次列全：

| kind | 来源 | subject | decision |
|---|---|---|---|
| `tool_call` | 观察事件（高危工具兜底） | 工具名 | `start` |
| `hook_decision` | 钩子审计事件通道 | 工具名 | `allow` / `deny` / `ask` / `patch` / `early_stop` / `grant_allow` / `risk_policy_deny` / `approval_*` 等 |
| `trust_change` | `ribo trust add/remove` | 项目路径 | `add` / `revoke` |
| `plugin_load` | 装配期插件注册 | 插件 id | `loaded` / `failed` |
| `grant_change` | `ribo grants add/revoke` | 工具名 | `add` / `revoke` |

高危名单为 `fs.write` / `fs.edit`；钩子审计通道覆盖每次工具调用的决策（宿主注册钩子后生效），观察事件兜底保证高危工具在无钩子场景也有留痕。

### 脱敏

`args_digest` 是参数键名 → 脱敏标签的映射，不含任何原始值：

- 键名含 `password` / `token` / `secret` / `api_key` / `credential`（大小写不敏感、连字符归一为下划线）→ `<redacted>`，**不做哈希**——低熵值（如弱口令）哈希可被字典暴力还原；
- 非敏感字符串值 → `<hash:8位>`（sha256 前 8 位十六进制，确定性哈希，供「两次调用是否同参」比对而不泄露内容）；
- 其余类型 → `<num>` / `<bool>` / `<null>` / `<obj>` 类型标签；
- 嵌套对象递归一层，口径相同。

敏感键判定实现在 `ra-core::redact`（`is_sensitive_key`），审计摘要与输入侧防护（见[配置详解](./configuration.md#input_guard-层)）共用同一份——新增敏感词只需改一处，两侧同步生效。

单行长度上限 4 KB（常量，不开放配置）：超长时先逐键把值替换为 `<truncated>`（键名保留），仍超则整段 `args_digest` 降级、最后截断 `reason` / `subject`；ts / kind / decision 等固定字段始终完整。

## 临时 / 限时授权

授权记录落在 `<全局域根>/grants.toml`（独立文件，不污染项目代码信任语义），沿用了 trust 的读写范式：toml_edit 保留手写注释、原子保存。

```toml
version = 1

[[grants]]
id = "g-1797219133612513000"
tool = "fs.write"              # 精确工具名（不做参数谓词模式授权）
scope = "ttl"                  # oneshot | ttl
expires_at = 1765300000        # 仅 ttl；Unix 秒
session_key = "work"           # 仅 ttl；可选会话限定
created_at = 1765200000
note = "approved by alice"
```

### scope

| scope | 语义 |
|---|---|
| `oneshot` | 命中一次即从记录中删除，第二次调用重新走审批 |
| `ttl` | 每次评估比对当前时间与 `expires_at`，过期惰性失效（记录保留至 `grants list/revoke` 清理）；`session_key` 可选限定只在指定会话键生效 |
| `session` | 随会话失效：`session_key` 必填且与调用会话键精确一致，无过期判定。进程启动时清理全部残留记录，会话关闭时按键清理——落盘可见于 `grants.toml`，但重启即失效 |

审批批准携带的即席授权（REPL `/approve-session`、RPC / HTTP 审批的 `grant` 指令）由进程内写入，session scope 的键为 Harness 规范化键（HTTP 为 `{actor}/{key}`、CLI 单用户为裸 key）。

### 评估语义

授权评估是钩子链的第一个内置钩子（`GrantHook`），装配层保证它注册在**链首**。顺序与语义契约：

1. 命中（工具精确匹配 + 会话过滤 + 未过期）→ 消费（oneshot）→ 写 `grant_allow` 审计 → 改判 `Allow`；
2. 改判后**按链继续传递，不短路后续 before 钩子**——用户钩子的显式 `Deny` / `Ask` 与风险策略仍然优先（命中 grant 后用户钩子返回 Deny 则拒绝，命中 grant 后仍会过风险策略）；
3. 未命中则原链语义不变。

`GrantHook` 每次评估重读 `grants.toml`：跨进程的添加与撤销即时可见。oneshot 的读-判-删在**进程内**互斥（并发同工具调用至多一个命中）；跨进程不做文件锁——REPL 与 server 并存时同一 oneshot grant 存在双命中窗口；单进程运行的常规场景不受影响，该窗口可接受。

## CLI 用法

```bash
ribo grants add fs.write                                  # oneshot（默认）
ribo grants add fs.write --scope ttl --ttl-secs 3600 --session work --note "approved"
ribo grants add fs.write --scope session --session work   # 会话级授权
ribo grants list
ribo grants revoke g-1797219133612513000
```

`ribo grants add` / `revoke` 动作本身写 `grant_change` 审计；`ribo trust add` / `remove` 写 `trust_change` 审计。

## 审批决策留痕

人工审批的完整生命周期经钩子审计通道落 `hook_decision` 记录，一次挂起以同一 `request_id` 串联（`args_digest` 记录决策时的参数摘要）：

| decision | 时机 |
|---|---|
| `approval_request` | 挂起请求发出（每次改参重试复用同一 `request_id`） |
| `approval_approve` | 批准放行 |
| `approval_edit` | 改参批准（改后参数重过 schema 校验通过；校验失败不写审计、保持挂起） |
| `approval_deny` | 拒绝 / fail-closed 兜底（未装配通道、通道故障、超时、改参失败超限都归入此值，reason 区分具体原因） |
| `approval_timeout` | 等待超时 fail-closed |
| `approval_cancelled` | 等待期间回合被取消 |
| `risk_policy_deny` | 风险策略规则直接拒绝（不经审批交互） |

非交互形态（`print` / `json`）未装配审批通道，`ask` 只留单条 `approval_deny` 记录。

## 不做的事

- 不做审计查询 UI / 导出（只写 + `grants list`）。
- 不做远程审计后端（OTel 链路在观察池）。
- 不做审计文件轮转压缩（按天分文件即天然分割）。
- 不做参数谓词模式授权（当前按工具名精确匹配）。
- 不做跨进程 oneshot 互斥（无文件锁，见上文边界）。
- 不提供审计关闭开关（审计即不可关闭）。
