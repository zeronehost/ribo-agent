# 插件开发入门

Ribo 插件是编译到 `wasm32-unknown-unknown` 的 **WASM 组件**（world `ribo:plugin@1.0.0`，契约定义见 `wit/plugin.wit`），通过 guest 侧 SDK `ra-plug-pdk`（PDK）暴露工具。宿主以 WIT 类型化接口与其交互，所有能力由宿主通过 ACL 注入，**不信任 guest 自述**。目前仅提供 Rust PDK；组件 ABI 本身与语言无关，后续可按需接入其他语言的 guest。

本篇讲如何写出第一个插件。宿主 API 与组件封装见[宿主 API 与组件契约](./plugin-api.md)，装配与发布见[插件装配、签名与发布](./plugin-release.md)。

## 开发环境准备

安装 wasm 编译目标：

```bash
rustup target add wasm32-unknown-unknown
```

插件项目通常独立于 ribo-agent 仓库，不属于它的 workspace，因此依赖要写具体来源，不能用 `{ workspace = true }`。

插件 crate 的关键配置（`Cargo.toml`）：

```toml
[lib]
crate-type = ["cdylib"]        # 必须：cdylib 才产出 .wasm（rlib 不会）

[dependencies]
serde_json = "1"

[target.'cfg(target_arch = "wasm32")'.dependencies]
ra-plug-pdk = { git = "https://github.com/zeronehost/ribo-agent.git", branch = "main" }
wit-bindgen = "0.57.1"         # export! 在插件 crate 展开，版本须与 PDK 一致
```

PDK 未发布到 crates.io，示例从仓库的 `main` 分支引入。若要固定到某个发布版本，可把 `branch = "main"` 换成 `tag = "v0.0.5"` 这类与宿主匹配的 tag。

若在本机连着仓库源码开发，也可临时改用本地路径：

```toml
ra-plug-pdk = { path = "/path/to/ribo-agent/crates/pdk" }
```

> `wit-bindgen` 与 PDK 内部的版本须一致（当前 0.57.1，与宿主 wasmtime 50 配套）；两个来源只选其一，勿同时声明。
>
> guest 代码应整体用 `#[cfg(target_arch = "wasm32")]` 门控：PDK 的组件绑定与 IO 封装只在 wasm 目标可用；纯逻辑（信封解析、错误截断）在宿主目标也可用，便于单测。

## 第一个插件

完整示例（可对照 `examples/plugin-demo/src/lib.rs`，构建与测试命令见[示例导览](./examples.md)）：

```rust
use ra_plug_pdk::{Value, json, ribo, ribo_plugin, ribo_tool};

#[ribo_plugin(id = "demo")]
mod plugin {
    use super::*;

    /// echo：纯 CPU 工具，原样返回参数。
    #[ribo_tool(
        name = "echo",
        description = "Echoes the arguments back",
        parameters = r#"{ "type": "object", "properties": {} }"#,
        idempotent = true
    )]
    pub fn echo(args: Value) -> Result<Value, String> {
        ribo::log("echo called");
        Ok(args)
    }

    /// greet：读取宿主注入的 config，并用 storage 计数。
    #[ribo_tool(
        name = "greet",
        description = "Greets a name with a configurable prefix",
        parameters = r#"{
            "type": "object",
            "properties": { "name": { "type": "string" } },
            "required": ["name"]
        }"#,
        idempotent = true
    )]
    pub fn greet(args: Value) -> Result<Value, String> {
        let prefix = ribo::config()
            .as_ref()
            .and_then(|c| c["greeting_prefix"].as_str())
            .unwrap_or("Hello");
        let name = args["name"].as_str().ok_or("missing name")?;

        let key = format!("count:{name}");
        let seen: u64 = ribo::storage::get(&key)?
            .map(|b| String::from_utf8_lossy(&b).parse().unwrap_or(0))
            .unwrap_or(0);
        ribo::storage::put(&key, (seen + 1).to_string().as_bytes())?;

        Ok(json!({ "message": format!("{prefix}, {name}! seen={seen}") }))
    }
}
```

### 两个宏

| 宏 | 作用 |
| :--- | :--- |
| `#[ribo_plugin(id = "...")]` | 标记插件模块，`id` 为插件唯一标识；生成组件导出 `plugin-id` / `list-tools` / `execute`（`impl Guest` + `export!`，由 PDK 的 `bindings` 提供类型） |
| `#[ribo_tool(...)]` | 标记工具函数，声明 `name` / `description` / `parameters`（JSON Schema 字符串）/ `idempotent`，可选 `timeout_hint_ms` / `memory_limit_bytes` |

工具函数签名为 `fn(Value) -> Result<Value, String>`：参数为业务参数对象，返回值成为工具输出；`Err(String)` 会生成 WIT `tool-outcome::error(guest-error(...))` 类型化结果回灌宿主（错误文本 4KB 截断）。插件源码由 `#[ribo_plugin]` 实现 `Guest`，组件绑定经 PDK 的 `wit-bindgen generate!` 生成，插件 crate 需显式依赖 `wit-bindgen`（`export!` 在其中展开）。

> 工具短名在宿主侧自动加 `{plugin_id}__` 前缀暴露给模型，例如 `demo__echo`。

## 宿主注册自定义 provider

插件解决「工具面」扩展；当扩展点在「模型面」（企业内网协议、私有网关、测试桩）时，宿主实现
`ra_provider::traits::Provider` trait，并通过装配入口注册进 Gateway。

注册纪律（D2）：注册只发生在装配层，Gateway 是唯一持有者，Agent 只见 Gateway。注册实例与内置
适配器同批受网关校验约束——模型列表不能为空、模型归属须与 provider id 一致、自带重试的实现会被
拒绝（`provider.retry_provider_refused`），重复 ID 报 `provider.duplicate_provider`，任一失败
启动即终止。

```rust
use ra_provider::custom_provider::LineProtocolProvider; // 行式 mock 协议示例，实现可对照

// SDK 入口（自己的 Rust main / 服务装配处）：
let session = ra_cli::config::assemble::assemble_with_extensions(
    &outcome,
    Vec::new(),
    Default::default(),
    vec![std::sync::Arc::new(LineProtocolProvider::new(
        provider_id,
        models,
        replies,
    ))],
)?;
```

注册实例的 `(provider, model)` 二元组自动进入可达模型集快照，因此 REPL `/model`、HTTP
`POST /v1/sessions/{key}/model`、RPC `set_model` 都可以切到自定义 provider 的模型。协议实现
要点（契约见 `Provider` trait 文档）：

1. 建流阶段失败（连接、认证、限流）返回 `Err`，且错误 stage 为 PreStream；
2. 流内失败经 `ProviderEventStreamProducer::error` 终结，不让 `stream` 返回 `Err`；
3. 实现内部不得自行重试（重试归属网关）；
4. 必须实现 `Send + Sync`。

HTTP / RPC 入口的自定义 provider 会话同样受各入口既有的鉴权与串行化约束，无需额外配置。

## 下一步

- 了解工具函数可调用的宿主能力、错误约束与组件封装：[宿主 API 与组件契约](./plugin-api.md)
- 了解如何装配、签名、授信与测试：[插件装配、签名与发布](./plugin-release.md)
