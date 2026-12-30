# 项目开发指南

本篇面向开发者，介绍如何从源码构建、运行本项目，以及提交前的质量门禁。插件开发请见[插件开发入门](./plugin-dev.md)，基于 `ra-core` 做宿主侧二次开发时的消息扩展见下方「消息可见性」。

## 构建与运行

```bash
cargo build --workspace        # 构建全部 crate
cargo run -p ra-cli            # 运行 REPL
cargo run -p ra-tui            # 运行 TUI
```

工具链由仓库根目录的 `rust-toolchain.toml` 指定为 **stable**（edition 2024）；CI 各工作流使用同一 `channel`，交叉编译 target 与组件必须装在该工具链上。

## 代码分层与 crate 归属

- **基础层**：`ra-core`（错误、对话消息、脱敏判定与跨层共享默认值 `defaults`）、`ra-tools`（`AgentTool`、注册表、Schema 校验与受控能力 `FsRoot` / `SkillIndex`）、`ra-provider`（provider 抽象与网关）、`ra-sdk`（原生插件 API：`NativePlugin` / `NativePluginRegistry` / `NativePluginContext`）。
- **配置与内置能力**：`ra-config`（仅依赖 `ra-core` 与基础库，负责配置模型、分层加载、来源追踪、`auth.toml` 凭据与项目代码信任）；`ra-builtin-plugins`（目录 `crates/builtin`，以 `builtin.core` / `builtin.fs` / `builtin.skills` 三个原生插件提供内置工具）。
- **运行层**：`ra-agent`（agent loop 与会话）、`ra-harness`（会话容器、压缩、系统提示与技能）、`ra-plugins`（WASM 插件宿主与组件运行时）。
- **应用层**：`ra-cli`（运行时装配 `config/assemble.rs`、授权钩子 `config/grants.rs`、审计 `audit.rs`，并以 `ra-cli::config` 重导出 `ra-config` 作为兼容门面）、`ra-tui`（纯配置引用直接用 `ra_config`，装配入口仍走 `ra_cli::config::assemble`）、`ra-server`（HTTP 服务）。

新增跨层共享默认值时放进 `ra_core::defaults`，避免配置层反向依赖 `ra-provider` 或 `ra-agent`。

## Mock 模式（仅 debug 构建）

未指定 `--config` 且当前目录不存在 `ribo.toml` 时，debug 构建会把整个请求链路回退为本地模拟器（`mock-model`），无需密钥即可体验交互、工具调用与会话流程；启动横幅会打印当前模式（real / mock）与降级原因。发布包为 release 构建，此降级被禁止：无 provider 或配置仍为模板占位会直接报错退出（`config.no_providers_in_release` / `config.placeholder_in_release`）。

密钥一律以 `$ENV_NAME` 占位写入配置，不落盘；某 provider 的环境变量未设置时该 provider 被跳过，若因此导致 `routing.default` 悬空，debug 下整体回退 Mock，release 下报错退出。

## 四道质量门禁

提交前依次执行：

```bash
cargo fmt --all -- --check                              # 格式
cargo clippy --workspace --all-targets -- -D warnings   # lint（零警告）
cargo check --workspace                                 # 类型检查
cargo test --workspace                                  # 全量测试
```

全部通过才算完成。测试覆盖单元测试、集成测试与各 crate 的文档测试（doctest）。

## 测试约定

- 错误码断言：`RiboError::code()` 返回**裸 code**（如 `plugin_file_missing`），不含域前缀（不是 `config.plugin_file_missing`）；
  注意部分 domain 的**常量本身**带前缀（如 `tool.not_found`、`plugin.plugin_forbidden`、`provider.rate_limited`），
  这类 code 断言时保留其常量前缀；文档与终端展示中看到的 `config.xxx` 是「domain + 裸 code」的
  展示写法（`Display` 格式为 `[domain] code: message`），与断言值不同；
- `CliSession` 未实现 `Debug`，断言错误时用 `match` 提取而非 `expect_err`；
- 给公共 struct 加字段后，立即全仓搜索所有字面量初始化并补齐（避免 E0063 留到全量测试才暴露）。

## 文档构建

本指南使用 mdbook：

```bash
cargo install mdbook            # 若尚未安装
mdbook build docs               # 生成 docs/book/
mdbook serve docs               # 本地预览（默认 http://localhost:3000）
```

文档源码在 `docs/src/`，目录结构由 `docs/src/SUMMARY.md` 定义；构建产物在 `docs/book/`（已 gitignore）。

## 网络环境提示

在有 HTTP 代理的环境中运行 provider 集成测试时，需设置：

```bash
export NO_PROXY=127.0.0.1,localhost
```

否则 transport 错误分类用例会被代理返回的 502 干扰而失败。

## 消息可见性（宿主二次开发）

`ra-core` 的 `UserMessage` / `AssistantMessage` / `ToolResultMessage` 各有一个可选的 `visibility: Option<MessageVisibility>` 字段。标记为 `MessageVisibility::UiOnly` 的消息仍写入会话转录、可在历史与回放里查看，但 `ra-harness` 构建模型请求时会将其过滤：不进入发给模型的上下文，也不占用 token 预算、不参与压缩摘要。

```rust
use ra_core::message::{Message, MessageVisibility, UserContent, UserMessage};

// UI 提示：留在转录里给界面显示，但不发给模型
let hint = Message::User(UserMessage {
  content: UserContent::Text("正在重新连接…".into()),
  timestamp: 0,
  visibility: Some(MessageVisibility::UiOnly),
});
assert!(!hint.visible_to_model());
```

缺省 `visibility: None` 表示对模型可见，序列化时省略该字段，旧会话记录无需迁移。`Message::visible_to_model()` 是统一判定入口，宿主代码不必匹配具体消息变体。该字段不影响消息的持久化与 UI 呈现，只控制是否进入模型上下文。
