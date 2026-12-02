# 插件安全模型

插件是被宿主加载并调用的外部代码。Ribo 的安全模型围绕一条原则：**插件自述只用于交叉校验，一切能力与身份由宿主侧独立认定**。本篇介绍这条原则如何落到信任链、能力注入、路径与出站约束、错误分级和事件门禁上。

## 信任链的四层

| 层 | 机制 | 失败后果 |
| :--- | :--- | :--- |
| 代码信任 | 项目须显式 `ribo trust add`；未授信则插件不加载 | 跳过加载 + 启动提示，其余功能正常 |
| 来源校验 | 权威清单 `manifest.json` + Ed25519 签名块 `provenance.json` + 公钥白名单 | `require_signature = true` 时缺签名或白名单即启动致命 |
| 装配校验 | 宿主逐项比对 id / 工具名 / schema / 超时 / 幂等 / 内存覆写；跨源重复 id 检测 | 拒绝加载（重复 id 默认启动致命） |
| 运行时约束 | ACL 能力注入、WASM 沙箱、路径与出站守卫、资源限额 | 单次调用被拒或中断，不影响宿主 |

guest 自述的 manifest 在组件内声明，但**不能自授权**：`event_subscribe` 只存在于宿主侧的权威清单中，guest 无法写入；ACL 也只由 `ribo.toml` 的 `[plugins.entries.acl]` 授予，guest 调用未授予的能力会被宿主拒绝。

## 能力注入（ACL）

所有 host function 都经宿主转发，能力默认全关：

| 能力 | 对应 API | 额外约束 |
| :--- | :--- | :--- |
| `log` | `ribo::log` | 窗口 200 条、每秒 50 条的限流，超限静默丢弃 |
| `storage` | `ribo::storage::get/put` | key ≤ 256B、value ≤ 256KB、单插件总配额 1MB；value 须 UTF-8 |
| `http` | `ribo::http_get` | 必须配非空 `http_hosts`；响应体有上限 |
| `config` | `ribo::config` | 无需能力，只能读宿主注入的配置 |

宿主记录每次拒绝的事实，在工具执行收口时还原为 `plugin.plugin_forbidden`，这是**配置类错误**，不计入熔断。

## 路径与出站约束

- **路径沙箱**：插件 wasm 路径必须相对 `harness.root`，且 canonicalize 后仍在沙箱内，符号链接逃逸会被拒绝。插件自身没有文件系统 host function，无法读写宿主文件。
- **HTTP 出站**：`http_hosts` 是大小写不敏感的域名白名单。宿主先做 URL 字符串校验，再经 `DnsGuardResolver` 检查解析出的 IP，挡住「白名单域名解析到内网地址」的绕过；HTTP 客户端设为 `no_proxy()`，不跟随系统代理；禁止重定向，响应体超限即拒绝。

## 执行隔离

- 插件运行在 WASM 组件沙箱内，宿主只通过 WIT 类型化接口与其交互；旧的文本前缀错误协议已移除，错误以 `result` / `variant` 表达。
- 每次工具调用在新 `Store` 中执行，宿主状态（含拒绝事实）不跨调用泄漏。
- epoch 中断负责超时，内存上限限制线性内存增长；两者都归类为 `plugin.plugin_timeout`，不计入熔断（白名单）。
- 编译缓存按 blake3 内容哈希缓存已编译组件，容量有上限并按 LRU 淘汰，防止反复换字节导致内存无界增长。

## 错误分级与熔断

| 错误码 | 语义 | 熔断记账 |
| :--- | :--- | :--- |
| `plugin.plugin_exec_failed` | 业务级：guest 返回错误 / ABI 违约 | 计入（可回灌 LLM 自我修正） |
| `plugin.plugin_timeout` | 系统级：epoch 到期 / 内存超限 | 不计（白名单） |
| `plugin.plugin_forbidden` | 越权：未声明的能力调用 | 不计（白名单，配置类错误） |
| `plugin.plugin_internal` | 宿主内部：Engine / Linker / 线程失败 | 计入 |
| `plugin.plugin_*`（注册期） | ID 重复 / 命名非法 / Schema 非法 / 批量失败 | 注册期拒绝，不进工具管理器 |

区分的意义：配置与资源问题不该触发熔断，只有业务失败和宿主内部故障才计入。

## 事件门禁

插件可经宿主权威清单的 `event_subscribe` 订阅事件，但收到的是 `PluginEventTag`——一种**类型层面不含载荷**的投影：工具调用只传工具名，工具结果只传名字与错误标志，消息体、参数与结果内容都不进入插件。`project_event()` 用穷尽匹配把 `AgentEvent` 投影为标签，当前 6 个不可投影变体显式返回 `None`；新增事件类型时若不决定其可见性会直接编译失败。

事件分发在独立后台 task 中进行，插件回调里的 panic 会被隔离，不影响其他插件与 agent 主循环。WASM 组件插件目前不接收事件；`events::emit-event` 只是契约预留，宿主仅记录调试日志。
