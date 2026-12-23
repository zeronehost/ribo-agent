# 原生扩展（ra-sdk）

外部 crate 为宿主提供原生工具与钩子的声明式注册入口。区别于 [wasm 插件](./plugin-dev.md)：原生扩展编译进宿主进程，只依赖 `ra-sdk` 与 `ra-tools` 的公开 trait；wasm 插件面向 guest 侧组件 ABI，隔离运行。两套体系并存，不混用、不合并。

## 定位与边界

- **原生扩展（本页）**：工具与钩子以普通 Rust trait 实现，随宿主一起编译，适合自有代码、闭源内部扩展。
- **wasm 插件**：独立构建 `.wasm` 组件，经组件 ABI 调用，适合第三方分发与故障隔离。
- 消息内容扩展不需要本机制：仅 UI 可见的消息用 `MessageVisibility::UiOnly`，可见性过滤见[项目开发指南](./development.md)。

## 扩展接口

实现 [`ra_sdk::Extension`](https://docs.rs)（crate 文档以 `cargo doc -p ra-sdk` 为准）并在 `register` 中登记工具与钩子：

```rust
use std::sync::Arc;
use ra_core::error::RiboResult;
use ra_sdk::{Extension, ExtensionRegistry};

struct MyExtension;

impl Extension for MyExtension {
    fn id(&self) -> &'static str {
        "my-extension"
    }

    fn register(&self, registry: &mut ExtensionRegistry) -> RiboResult<()> {
        registry.add_tool(Arc::new(MyTool))?;
        registry.add_hook(Arc::new(MyHook))?;
        Ok(())
    }
}
```

约束语义：

- **工具 id 即 `schema().name`**：同名工具重复注册返回错误（`sdk.duplicate_tool`），不做覆盖。命名建议带扩展前缀（如 `demo.echo`），避免与内置工具冲突。
- **钩子不去重**：`ToolHook` 没有 id，同一实例注册多次就执行多次，这是语义而非缺陷。
- **顺序稳定**：工具与钩子都按注册顺序解析与执行，同批扩展多次装配结果一致。
- **错误归因**：扩展 `register` 返回错误或登记的工具与既有工具同名时，装配失败并启动致命，错误码 `sdk.extension_failed`，错误文本含扩展 id 与失败步骤。

## 接线方式

注册发生在宿主装配层，不经手内部模块：

```rust
use ra_cli::config::assemble::assemble_with_extensions;

let session = assemble_with_extensions(
    &outcome,
    Vec::new(),
    Default::default(),
    Vec::new(),                          // 自定义 API provider（可选）
    vec![Arc::new(MyExtension)],         // 宿主原生扩展
)?;
```

扩展登记的工具进入 `ToolManager`（与内置工具同一检索、审批、熔断路径），钩子追加到决策钩子链尾。注册接口只在外围装配层，`Agent` 不直接持有 provider 或扩展。

## 完整示例

[sdk-demo](https://gitee.com/zeronehost/ribo-agent/tree/main/examples/sdk-demo) 是外部 crate 视角的完整示例：回显工具 + 记录钩子 + 扩展本体，测试覆盖注册、去重与经 `ToolManager` 的全链路执行。

```bash
cargo test -p sdk-demo
```
