# 工具钩子

宿主开发者在工具执行前后插入决策逻辑的扩展点。这是 HITL 审批（规划中）、审计留痕共用的机制。

## 定位：与插件 `on_event` 的边界

插件 `on_event` 是对外隔离机制：不 await、返回值丢弃、故障隔离。工具钩子是给宿主开发者的扩展点：await 串行执行、返回值参与决策。两套机制并存，不混用、不合并。

## 注册与执行

```rust
use std::sync::Arc;
use ra_tools::hook::{ToolHook, BeforeDecision, AfterDecision};
use ra_tools::context::ToolContext;
use ra_core::message::ToolCall;
use ra_tools::types::ToolExecutionResult;

struct MyHook;

#[async_trait::async_trait]
impl ToolHook for MyHook {
    async fn before_tool_call(&self, call: &ToolCall, ctx: &ToolContext) -> BeforeDecision {
        // 高危工具拒绝执行
        if call.name == "fs.write" {
            return BeforeDecision::Deny { reason: "write disabled".into() };
        }
        BeforeDecision::Allow { args: None }
    }

    async fn after_tool_call(&self, call: &ToolCall, result: &ToolExecutionResult, ctx: &ToolContext) -> AfterDecision {
        AfterDecision::Passthrough
    }
}

// 注册：按注册顺序串行执行，注册顺序即优先级
manager.register_hook(Arc::new(MyHook));
```

## 执行时机

before 链插在 schema 校验之后、实际执行之前——钩子拿到的是校验过的参数。after 链插在执行成功之后、输出截断层之前——钩子看到完整原始结果（脱敏需要），Patch 后的内容仍会过截断兜底，钩子无法借改写绕过截断。执行失败（错误返回）不走 after 链。

## 决策语义

before 相位：

- `Allow { args: None }` 原样放行
- `Allow { args: Some }` 改参，重新过 schema 校验（失败按拒绝处理），下一个钩子看到改后参数
- `Deny { reason }` 拒绝执行，reason 以 `tool.denied` 错误回灌 LLM；策略拒绝不计入熔断
- `Ask` 转人工审批。当前阶段按 fail-closed 拒绝处理并留审计事件，后续审批交互接入后改写实现

after 相位：

- `Passthrough` 原样透传
- `Patch { content }` 改写内容块（脱敏 / 补充说明），下一个钩子看到改后内容；usage、details、终止标记保留原值
- `EarlyStop { reason }` 终止本轮剩余工具批的调度，已发射的照常完成

## fail-closed

钩子 panic 或超时（每钩子每相位默认 5s，`ToolManagerConfig::hook_timeout` 可调）不崩主循环，但语义分相位：

- before 阶段工具尚未执行，超时 / panic 按 `Deny` 处理（fail-closed，不放行未执行的工具）
- after 阶段工具已经执行、副作用已发生，超时 / panic 按 `Passthrough` 处理，保留原结果不改写

## 审计事件

每个钩子的决策（含放行）通过独立有界通道发送审计事件（工具名、调用 ID、相位、决策、理由、耗时、参数键名摘要——不含参数值），无消费者或队列满载时事件丢弃，绝不阻塞执行链：

```rust
if let Some(rx) = manager.take_audit_events() {
    // 一次性取走接收端，独占消费
}
```

## 上下文身份

`ToolContext` 携带 `session_key` / `actor` / `run_id` / `request_id` 四个可选标识（`agent_loop` 从回合归因注入），钩子可据此做按用户、按会话的差异化策略。单用户 CLI 模式下 `actor` / `request_id` 为空。
