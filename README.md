# Ribo Agent

> 一个模块化的 Rust 工作空间，用于构建支持**工具调用**、**多模型**和**事件驱动工作流**的 AI 代理（agent）。

> 当前版本仍在积极开发，改动频繁，不保证版本之间的兼容性，请勿在生产环境中使用。

Ribo Agent 以 `ribo` / `ribo-tui` 两个二进制提供命令行与全屏终端两种交互界面，底层由一组职责单一的 crate 组成：模型提供方抽象、工具系统、事件驱动的 agent 循环、会话容器与配置装配。

![ribo-tui 界面截图](screenshots/tui-chat.png)

- 许可证：[木兰宽松许可证，第 2 版（MulanPSL-2.0）](LICENSE)
- 语言要求：Rust **1.100.0**（由 `rust-toolchain.toml` 固定），`edition = 2024`

---

## 特性

- **双交互界面**：`ribo` 是流式渲染的 REPL 命令行，`ribo-tui` 是全屏 TUI（左侧状态侧栏 + 右侧对话 / 加载 / 输入三区 + 帮助浮层）；工具调用内联在对话流，终端宽度 < 60 时隐藏侧栏。
- **多模型与多提供方**：内置 `openai-chat`、`openai-responses`、`anthropic` 三种适配器与 `mock` 模拟器，支持跨提供方降级链；可在会话内临时切换模型（重启回落默认），并注册自定义 API provider。
- **工具调用**：内置 13 个工具（计算器、当前时间、文件系统 10 件套：read / write / edit / ls / glob / grep / mkdir / rm / move / copy，另有一个仅开发环境注册的 `echo` 回显工具用于联调），文件系统工具带沙箱根限制；配置技能索引时附加 `skill_read`。工具执行前后可挂决策钩子，支持高危操作的人工审批（批准 / 拒绝 / 改参放行）。
- **网关韧性**：请求重试（指数退避 + 抖动）、首 token 超时、跨提供方降级、熔断与准入控制。
- **会话与上下文**：会话持久化、可配置的上下文压缩（摘要 / 滑窗）、系统提示与环境注入；支持命名快照、回滚到历史节点并保留旧分支，以及按会话 / 模型 / 工具聚合用量与预算熔断。
- **技能系统**：从扫描根加载 `SKILL.md` 技能，技能清单进系统提示、正文按需读取，加载诊断不致命。
- **分层配置**：provider（通道 + 多模型）/ routing（默认二元组 + 降级规则）/ retry / compression / session / tools / harness / global / budget / approval / server 等层相互独立，未配置时按层降级或回退 Mock；另有 Project / Global 两级信任域与两档信任（文档默认信任、代码须显式授权），项目外数据经全局 `[fs.mounts]` 只读挂载。
- **程序化接入**：`ribo serve` 把会话暴露为 HTTP 服务（Bearer 鉴权、多用户隔离、SSE 事件流、OpenAPI 文档）；另有 `print` / `json` / `rpc` 三种无头模式，供外部程序通过 stdout / stdin 驱动。
- **安全与留痕**：独立的 append-only 审计日志（不受日志配置关闭），一次性 / 限时 / 会话级工具授权，以及插件 WASM 沙箱与 Ed25519 签名校验。

---

## 架构

| Crate | 职责 |
| :--- | :--- |
| `ra-core` | 统一错误类型、对话消息模型与跨层共享默认值。 |
| `ra-provider` | Provider 抽象、模型目录、网关（降级 / 熔断 / 准入）与 OpenAI 兼容适配器。 |
| `ra-tools` | `AgentTool` 声明、注册表、Schema 校验、熔断编排与受控能力（`FsRoot` / `SkillIndex`）。 |
| `ra-sdk` | 外部原生插件 API：`NativePlugin` / `NativePluginRegistry` / `NativePluginContext`。 |
| `ra-builtin-plugins` | 内置工具原生插件：`builtin.core` / `builtin.fs` / `builtin.skills`（目录 `crates/builtin`）。 |
| `ra-config` | 统一配置层：配置模型、分层加载与合并、字段级来源追踪、`auth.toml` 凭据与项目代码信任。 |
| `ra-agent` | 事件驱动的 agent loop、会话、abort / queue。 |
| `ra-harness` | 会话容器：持久化、上下文压缩、系统提示与技能加载。 |
| `ra-plugins` | WASM 插件宿主与组件运行时（ACL 沙箱、签名校验、事件门禁）。 |
| `ra-plug-pdk` / `ra-plug-pdk-macro` | 插件作者用的组件 PDK 与过程宏。 |
| `ra-cli` | 命令行交互层与运行时装配：REPL、一次性子命令、授权与审计（二进制 `ribo`）。 |
| `ra-tui` | 终端 TUI：五区全屏交互（二进制 `ribo-tui`）。 |
| `ra-server` | HTTP 服务层：会话维护端点、SSE 事件流、审批路由与 OpenAPI 规格。 |

工作空间在 `Cargo.toml` 以 `resolver = "3"` 组织，`crates/*`、`examples/*` 与 `internals/git-hook` 为成员。

---

## 环境要求

- Rust 工具链 **1.100.0**（由仓库根目录 `rust-toolchain.toml` 固定，`edition = 2024`）。
- 应用形态为可执行程序，建议提交 `Cargo.lock`。

---

## 下载安装包

无需自行编译：[GitHub Releases](https://github.com/zeronehost/ribo-agent/releases) 提供编译好的二进制，覆盖 Windows（x64）、macOS（arm64）与 Linux（x64 / arm64）。Linux 通用包为 `musl`（静态链接，无系统库依赖，适用于 Alpine 及任意 glibc 版本）；另提供 `aarch64-unknown-linux-gnu` 包，专用于树莓派 3 / 4 / 5 / Zero 2 W 及后续 64 位系统（Raspberry Pi OS）。32 位树莓派（Zero / 1 / 2）暂无预编译包。下载对应平台的压缩包，解压后将 `ribo` / `ribo-tui` 放入 `PATH` 即可使用。

---

## 快速开始

```bash
# 1. 克隆
git clone https://gitee.com/zeronehost/ribo-agent.git
cd ribo-agent

# 2. 构建全部 crate（生成 ribo 与 ribo-tui 两个二进制）
cargo build --workspace

# 3. 直接以 Mock 模式运行（无需任何密钥）
cargo run -p ra-cli        # 命令行 REPL
cargo run -p ra-tui        # 全屏终端 TUI
```

> **Mock 模式**：未指定 `--config` 且当前目录不存在 `ribo.toml` 时，整个请求链路回退为本地模拟器（`mock-model`），可零配置体验交互与工具流程（`cargo run` 为 debug 构建）。release 构建下此降级被禁止：无 provider 或存在占位配置会直接报错退出（`config.no_providers_in_release` / `config.placeholder_in_release`）。

---

## 命令行参数

两个二进制共用同一套参数（`clap` 解析）：

| 参数 | 说明 |
| :--- | :--- |
| `-c, --config <PATH>` | 配置文件路径。未指定时自动探测当前目录的 `ribo.toml`，缺失则进入 Mock 模式（debug 构建；release 下无 provider 报错退出）。 |
| `--root <PATH>` | 覆盖配置中的工作空间根目录（`harness` 层 `root`，默认进程 cwd）。 |
| `--global-dir <PATH>` | 覆盖全局域目录（默认平台配置目录 + `/ribo`）。 |
| `--allow-duplicate-plugin-id` | 允许跨源重复的 plugin_id（首声明胜出）；默认拒绝并启动致命。 |

`ribo` 另有服务模式（`serve`）、无头模式（`print` / `json` / `rpc`）与多条一次性子命令，见下方「服务与无头模式」及「一次性子命令」小节。

---

## 交互命令

进入 REPL / TUI 后，以 `/` 开头的行被视为命令，其余整行作为用户消息发送给模型。

| 命令 | 别名 | 适用端 | 说明 |
| :--- | :--- | :--- | :--- |
| `/help` | `/?` | CLI + TUI | 显示命令清单。 |
| `/stop` | `/cancel` | CLI + TUI | 取消在途回合。 |
| `/skills` | — | CLI + TUI | 列出已加载技能与诊断信息。 |
| `/sessions [name]` | — | CLI + TUI | 无参列出会话键（→ 标记当前）；带参切换或新建会话。 |
| `/status` | — | 仅 CLI | 状态摘要（会话 / 模式 / 在途 / token / 上下文三态 / 告警数）；TUI 侧栏常驻。 |
| `/history [n]` | — | 仅 CLI | 显示最近 `n` 条历史记录，默认固定 10；TUI 对话区即完整历史。 |
| `/snapshot <name>` | — | 仅 CLI | 给当前会话末尾打命名快照。 |
| `/snapshots` | — | 仅 CLI | 列出命名快照。 |
| `/rollback <name\|node-id>` | — | 仅 CLI | 回滚到快照或节点，旧分支保留。 |
| `/model [provider/]model` | — | 仅 CLI | 无参查看当前生效模型；带参临时切换，重启回落默认。 |
| `/usage` | — | 仅 CLI | 会话用量聚合（总量 / 模型 / 工具）。 |
| `/approve [note]` | — | CLI + TUI | 批准待审批请求。 |
| `/deny [note]` | — | CLI + TUI | 拒绝待审批请求。 |
| `/approve-edit <json>` | — | CLI + TUI | 以改后参数批准（完整参数 JSON）。 |
| `/approve-session [note]` | — | CLI + TUI | 批准并生成本会话范围内的授权。 |
| `/exit` | `/quit` | CLI + TUI | 退出。 |

---

## 配置

配置采用**多层 schema**，各层相互独立、层间零交叉；`[routing].default` 为网关查询入口的显式 `(provider, model)` 二元组，一个 provider 可经 `models` 数组声明多个模型，失败时按隐式链与 `[[routing.fallback]]` 规则自动降级。

配置模型、分层加载、来源追踪、凭据与项目代码信任由 `ra-config` 提供；`ra-cli::config` 重导出其 API 作为兼容门面，运行时装配与授权钩子留在 `ra-cli`。

| 层 | 关键字段 | 默认值 |
| :--- | :--- | :--- |
| `provider` / `routing` | `[[providers]]`（adapter / base_url / api_key / `[[providers.models]]`）、`[routing].default`、`[[routing.fallback]]` | default = mock/mock-model、无 provider、无规则 |
| `retry` | `max_retries`、`initial_backoff_ms`、`jitter_ratio` | 3 / 500ms / 0.25 |
| `compression` | `enabled`、`trigger_ratio`、`keep_recent_turns`、`summarizer_model`、`max_summary_chars`、`hysteresis_ratio`、`cooldown_turns`、`enable_incremental`、`incremental_rebuild_every`、`max_summary_input_tokens` | 关闭 / 0.75 / 4 / None / 2048 / 1.10 / 2 / true / 8 / 0 |
| `session` | `default_key` | `"default"` |
| `memory` | `enabled`、`max_items`、`max_chars`、`min_score`、`extractor` | 关闭 / 5 / 1024 / 0.3 / `rule` |
| `budget` | `session_max_tokens`、`session_max_cost`、`model_max_tokens` | 0 / 0.0 / 0（均不限） |
| `tools` | `builtin_enabled` | true / 沙箱恒 = harness.root（无 fs_root 配置） |
| `harness` | `root`、`include_environment` | `"."` / true（技能固定 `.ribo/skills/`） |

- **密钥不落盘**：`api_key` 一律写 `"$ENV_NAME"` 占位，运行时读取环境变量；未设置则该 provider 跳过注册。
- **降级语义**：
  - 模板保持占位状态（`your-*` / `example.com`）→ 整体回退 Mock；
  - 某 `$ENV` 密钥未设置 → 局部降级，引用它的降级目标一并剔除，若 `default` 因此悬空则整体回退 Mock；
  - 单个配置层解析失败（未知字段忽略除外）→ 该层保留默认并打印 warning。
- **配置文件选择**：显式 `--config` 优先；未指定时仅当 `ribo.toml` 存在才加载，否则走全默认 Mock。

完整可复制的模板见 [`ribo_example.toml`](ribo_example.toml)：复制为 `ribo.toml` 并填入真实端点与密钥即可。

```toml
# ribo.toml 示例（节选）
[routing]
default = { provider = "chat-primary", model = "your-model-name" }

[[providers]]
provider_id = "chat-primary"
adapter     = "openai-chat"
base_url    = "https://your-endpoint.example.com"
api_key     = "$OPENAI_API_KEY"

[[providers.models]]
id             = "your-model-name"
context_window = 131072       # 务必按模型文档填写；默认 8192 偏小

[[providers.models]]          # 同通道备选模型（隐式降级链）
id             = "your-model-lite"

[[routing.fallback]]            # 规则按声明顺序匹配
match = { provider = "chat-primary" }
targets = [{ provider = "anthropic-backup" }]
```

---

## 两级信任域与两档信任

Ribo 把配置与资源划分为两个**信任域**（Project / Global）与只读挂载点，并区分两档信任：

| 域 | 位置 | 内容 |
| :--- | :--- | :--- |
| **Project（项目域）** | `harness.root` | 项目自身的 `ribo.toml`、`skills/`、`AGENTS.md`、`.wasm` 插件 |
| **Global（全局域）** | 平台配置目录 + `/ribo`（可用 `--global-dir` 覆盖） | `settings.toml`、`auth.toml`、`trusted_projects.toml`、跨项目共享资源 |
| **只读挂载点** | 全局 `[fs.mounts]` 声明的绝对路径 | 模型读项目外共享数据（只读） |

**两档信任**（设计上刻意区分）：

- **配置信任**（默认开启，无需记录）：`ribo.toml` / `AGENTS.md` / `skills/` 等**文档级**资源。加载它们只让模型看到更多上下文，不执行代码，默认信任是安全的。
- **代码信任**（默认关闭，须显式授予）：`plugins/` 里的 `.wasm` 等**可执行**资源。Project 插件首次遇到时不会被加载，并在启动横幅提示：

  ```text
  WARN project `/path/to/proj` has plugins but is not code-trusted.
       Run `ribo trust add /path/to/proj` after reviewing the plugins.
       Skills and AGENTS.md are still loaded.
  ```

  审阅插件后运行 `ribo trust add <项目路径>` 授予信任；`ribo trust list` 查看、`ribo trust remove <项目路径>` 撤销。信任记录保存在全局域的 `trusted_projects.toml`（保留手写注释）。TUI 启动时若检测到未信任项目含插件，会弹出 y/n 确认框。

### 只读挂载点与外部资源

全局 `settings.toml` 的 `[fs.mounts]` 声明只读路径别名，模型用
`read("datasets://x.jpg")` 读项目外数据：

```toml
[fs.mounts]
datasets = "/mnt/company-data"
```

仅全局可声明，路径必须绝对、在工作目录外，写入被拒绝。详见[配置说明](docs/src/configuration.md)。

### 一次性子命令

在装配 REPL 之前执行、打印后退出；无子命令时行为完全不变（直接进入 REPL）：

```bash
ribo auth login <provider> [--api-key KEY]   # 设置凭证（KEY 省略时 TTY 无回显输入）
ribo auth status                             # 列出已配置 provider（不显示密钥）
ribo auth logout <provider>                  # 删除凭证
ribo trust add <path> [--note NOTE]          # 授予项目代码信任
ribo trust remove <path>                     # 撤销代码信任
ribo trust list                              # 列出信任记录
ribo grants add <tool> [--scope oneshot|ttl] [--ttl-secs N] [--session KEY] [--note NOTE]
                                             # 添加工具授权（默认 oneshot，命中一次失效）
ribo grants list                             # 列出授权
ribo grants revoke <id>                      # 撤销授权
ribo config --show-origin                    # 显示每个配置字段的来源域
ribo config --explain                        # 同上（含冲突解释）
ribo plugins list                            # 列出插件条目（含只读挂载点）
ribo doctor [--live]                         # 健康自检；--live 加一次真实连通探测
ribo replay --session <KEY> [--run RUN_ID] [--leaf NODE_ID] [--json] [--show-compaction] [--no-pause]
                                             # 只读回放历史 run，不写盘、不调用模型
```

凭证与信任文件在首次使用时自动创建，无需手动迁移。审计记录写在全局域 `audit/audit-YYYYMMDD.jsonl`，不受日志配置影响；授权记录写在独立的 `grants.toml`。

---

## 服务与无头模式

除 REPL / TUI 外，`ribo` 可作为长驻服务或被外部程序按进程调用：

```bash
ribo serve [--bind ADDR]                     # HTTP 服务，地址默认取 [server].bind
ribo print "<prompt>" [--session KEY]        # 单次运行，stdout 只输出最终助手文本
ribo json "<prompt>" [--session KEY]         # 单次运行，stdout 输出 NDJSON 事件流
ribo rpc [--session KEY]                     # 从 stdin 逐行读 NDJSON 命令，逐行回响应与事件
```

`serve` 用 `Authorization: Bearer <token>` 鉴权（token 在 `[server].tokens` 映射到用户标识，未配置则拒绝启动），每个用户按 `{用户}/{key}` 隔离会话，跨用户访问返回 404。端点覆盖会话列表、消息收发与转录、事件订阅（SSE）、停止、切模型、快照 / 回滚、用量、steer 与审批决策；`GET /api-docs/openapi.json` 给出 OpenAPI 3.1 规格，`GET /docs` 是 API 参考页。详见[HTTP 服务模式](docs/src/server.md)。

无头模式的 stdout 是程序可消费的协议通道，日志只写文件。`rpc` 支持 `prompt` / `abort` / `list_sessions` / `status` / `set_model` 与审批决策命令，请求与响应靠客户端 `id` 配对。审批在 `print` / `json` 下按 fail-closed 处理（无人工通道即拒绝）。详见[命令行参数与子命令](docs/src/cli.md)。

---

## Provider 适配器

| 适配器 | 协议形态 | 备注 |
| :--- | :--- | :--- |
| `openai-chat` | OpenAI Chat Completions | 经典 `/chat/completions` 流式 SSE。 |
| `openai-responses` | OpenAI Responses API | 新形态 responses 端点。 |
| `anthropic` | Anthropic Messages | 含 SSE 解析。 |
| `mock` | 本地模拟 | 默认无配置时启用，用于开发与演示。 |

网关层提供重试、首 token 超时、跨提供方降级、熔断与准入；模型目录（`ra-provider::model`）统一管理可路由模型。

---

## 内置工具

内置工具由 `ra-builtin-plugins` 以 `builtin.core` / `builtin.fs` / `builtin.skills` 三个原生插件提供，共 **13** 个（另有配置技能索引时附加的 `skill_read`）。`ra-cli` 装配层构造 `NativePluginContext` 注入受控能力后，经 `register_host_extensions` 与外置原生插件统一注册。其中 `echo` 仅在开发环境（debug 构建）注册，发布构建中不存在。

| 工具 | 说明 | 沙箱 |
| :--- | :--- | :--- |
| `echo` | 回显输入；**仅开发环境**（debug 构建），发布构建不注册。 | — |
| `calculator` | 表达式求值（`evalexpr`）。 | — |
| `current_time` | 当前时间（`jiff`）。 | — |
| `read` | 读取文件内容。 | 沙箱内 / 只读挂载 |
| `write` | 写入文件。 | 沙箱内 |
| `edit` | 就地编辑文件。 | 沙箱内 |
| `ls` | 列出目录。 | 沙箱内 / 只读挂载 |
| `glob` | 通配符匹配路径。 | 沙箱内 / 只读挂载 |
| `grep` | 内容检索。 | 沙箱内 / 只读挂载 |
| `mkdir` | 创建目录（含父目录，幂等）。 | 沙箱内 |
| `rm` | 删除文件 / 目录（目录须 `recursive=true`）。 | 沙箱内 |
| `move` | 移动 / 重命名（同沙箱内）。 | 沙箱内 |
| `copy` | 复制文件 / 目录树（不跟随符号链接）。 | 沙箱内 |

文件系统工具（read / write / edit / ls / glob / grep / mkdir / rm / move / copy）共享同一沙箱根 `harness.root`，所有路径在沙箱内解析，越界即拒绝；项目外数据经全局 `[fs.mounts]` 只读挂载点访问。

---

## 技能系统

技能为带 frontmatter 的 `SKILL.md` 文件（手写解析，不依赖 `serde_yaml`）：

```markdown
---
name: example
description: 一个示例技能
---
技能正文……
```

- 从固定目录 `<harness.root>/.ribo/skills/`（项目）与全局域 `skills/`（全局）扫描，项目优先；`harness.skills_roots` 配置已移除。
- 加载诊断（缺 `SKILL.md`、读取失败、frontmatter 解析失败等）**不致命**：返回可用集合 + 诊断，调用方写日志后继续装配。
- 可用 `/skills` 命令在运行时查看已加载技能与诊断。

---

## 开发与质量门禁

开发约定见 [`AGENTS.md`](AGENTS.md)。提交前必须通过的门禁：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo check --workspace
cargo test --workspace
```

- Clippy 以 `-D warnings` 运行，警告视为错误。
- 涉及外部服务的测试标记为 `#[ignore]`；`real_api.rs` 需手动带密钥运行。
- 日志使用 `tracing`，且必须用完全限定路径（`tracing::info!(...)`）、**只用英文**、不记录敏感信息。
- 详细设计文档位于 `internals/docs`。

---

## 参考项目

Ribo Agent 并非从零设计，下列项目是架构与实现过程中的主要**蓝本**。

### 架构参考蓝本

- **`pi-rust`**（pi-ai / pi-agent / pi-harness / pi-tools / pi-cli / pi-tui / rpi-extensions 等）：**项目前期参考**。设计起步阶段参照其 crate 分层思路（core / provider / tools / agent / harness / cli / tui）与核心模式——事件驱动的 agent loop、会话容器、网关降级 / 熔断 / 准入——完成了 core、provider、agent、tool、harness 等核心部分的初期设计。

> 使用原则：同一能力在设计取舍时优先对照 `pi-rust` 蓝本形态作为参照；项目在此基础上的后续演进（如 WIT 组件模型插件体系、回合状态拆分、会话持久化可靠性等）由本仓库自主设计。

---

## 许可证

本项目基于 [木兰宽松许可证，第 2 版（MulanPSL-2.0）](LICENSE) 发布。
