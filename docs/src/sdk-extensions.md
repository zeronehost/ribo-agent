# 原生插件（ra-sdk）

外部 crate 为宿主提供原生工具与钩子的声明式注册入口。区别于 [wasm 插件](./plugin-dev.md)：原生插件编译进宿主进程，只依赖 `ra-sdk` 与 `ra-tools` 的公开 trait；wasm 插件面向 guest 侧组件 ABI，隔离运行。两套体系并存，不混用、不合并。

## 定位与边界

- **原生插件（本页）**：工具与钩子以普通 Rust trait 实现，随宿主一起编译；分宿主内置（如 `builtin.core` / `builtin.fs` / `builtin.skills`）与外部两类，共用同一注册链。
- **wasm 插件**：独立构建 `.wasm` 组件，经组件 ABI 调用，适合第三方分发与故障隔离。
- 消息内容扩展不需要本机制：仅 UI 可见的消息用 `MessageVisibility::UiOnly`，可见性过滤见[项目开发指南](./development.md)。

宿主注入内置插件的受控能力经 `NativePluginContext` 传递：字段可选（`Option<Arc<FsRoot>>` / `Option<Arc<SkillIndex>>`），由 `ra-cli` 构造并只传给三个内置插件。`NativePlugin::register(&self, registry)` 不接收上下文，外部原生插件拿不到宿主的 `FsRoot` 与 `SkillIndex` 实例；即使自行构造上下文也只是自建能力。原生插件是构建期选定的可信代码，`#[non_exhaustive]` + 私有字段保证新增宿主能力时只扩上下文、不改 `register` 签名，不是安全隔离。集成测试或宿主装配需要构造上下文时，`FsRoot` 与 `SkillIndex` 可从 `ra-sdk` 重导出获取，不必额外依赖 `ra-tools`。

## 插件接口

实现 [`ra_sdk::NativePlugin`](https://docs.rs)（crate 文档以 `cargo doc -p ra-sdk` 为准）并在 `register` 中登记工具与钩子：

```rust
use std::sync::Arc;
use ra_core::error::RiboResult;
use ra_sdk::{NativePlugin, NativePluginRegistry};

struct MyPlugin;

impl NativePlugin for MyPlugin {
    fn id(&self) -> &'static str {
        "my-plugin"
    }

    fn register(&self, registry: &mut NativePluginRegistry) -> RiboResult<()> {
        registry.add_tool(Arc::new(MyTool))?;
        registry.add_hook(Arc::new(MyHook))?;
        Ok(())
    }
}
```

约束语义：

- **工具 id 即 `schema().name`**：同名工具重复登记返回 `sdk.duplicate_tool`，不做覆盖；跨插件同名在装配层由 `ToolManager` 拦截，统一包成 `sdk.extension_failed`。命名建议带插件前缀（如 `demo.echo`），避免与内置工具冲突。
- **钩子不去重**：`ToolHook` 没有 id，同一实例注册多次就执行多次，这是语义而非缺陷。
- **顺序稳定**：内置插件排在宿主列表首位、外部插件随后，工具与钩子都按注册顺序解析与执行，同批插件多次装配结果一致。钩子链为 `GrantHook` → 内置插件 → 外部插件 → wasm，第一版内置插件不注册钩子。
- **错误归因**：插件 `register` 返回错误或登记的工具与既有工具同名时，装配失败并启动致命，错误码 `sdk.extension_failed`，错误文本含插件 id 与失败步骤，原始错误保留在 source 链。外部插件与内置工具同名时，归因是内置先占名、外部随后撞名。

## 接线方式

注册发生在宿主装配层，不经手内部模块：

```rust
use ra_cli::config::assemble::assemble_with_extensions;

let session = assemble_with_extensions(
    &outcome,
    Vec::new(),
    Default::default(),
    Vec::new(),                       // 自定义 API provider（可选）
    vec![Arc::new(MyPlugin)],         // 宿主外部原生插件
)?;
```

内置与外部插件一律经同一 `register_host_extensions` 路径接进 `ToolManager`（同一检索、审批、熔断链），钩子追加到决策钩子链；wasm 插件加载仍在最后。注册接口只在外围装配层，`Agent` 不直接持有 provider 或插件。

## 完整示例

[sdk-demo](https://gitee.com/zeronehost/ribo-agent/tree/main/examples/sdk-demo) 是外部 crate 视角的完整示例：回显工具 + 记录钩子 + 插件本体，测试覆盖注册、去重与经 `ToolManager` 的全链路执行。

```bash
cargo test -p sdk-demo
```
