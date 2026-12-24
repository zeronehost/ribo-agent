# 示例

仓库里的示例按「前置条件」分三组。全部示例都在 workspace 构建范围内，`cargo check --workspace --all-targets` 会编译它们；示例的 `main` 不做自动化断言，靠 CI 编译防腐化，`plugin-demo` 另有端到端测试。

## 零密钥可跑

不需要任何 API 密钥，也不拨出网络。

- **hello_skill**（入门首选）：写一个 SKILL.md 技能文件，模型就能用到它。演示技能加载、系统提示注入与一次对话。

  ```bash
  cargo run -p ra-harness --example hello_skill
  ```

- **harness_session**：技能加载 + 两轮对话 + 模拟重启回放无重复。会话产物写在 workspace 的 `tmp/harness_session/` 下。

  ```bash
  cargo run -p ra-harness --example harness_session
  ```

- **agent_mock_loop**：mock 会话循环，演示 agent 层最小装配。

  ```bash
  cargo run -p ra-agent --example agent_mock_loop
  ```

- **compaction_probe**：上下文压缩探针。加载项目根目录的 `ribo_compaction_mock.toml`，用脚本化 mock 连续跑多轮长对话，在文件日志中观察 Compactor 的触发时机（零 API 成本）。

  ```bash
  cargo run -p ra-cli --example compaction_probe
  ```

- **structured_output**：结构化输出强校验。mock 第一轮返回类型违规的 JSON，第二轮自动修复后拿到合规结果。

  ```bash
  cargo run -p ra-provider --example structured_output
  ```

- **mock_basic / mock_scripting**：MockProvider 基础用法与五种脚本化步骤（回放、建流失败、流内失败、静默超时、动态完成）。

  ```bash
  cargo run -p ra-provider --example mock_basic
  cargo run -p ra-provider --example mock_scripting
  ```

- **gateway_basic**：多提供方网关的路由、熔断与并发准入，全部用 mock provider。

  ```bash
  cargo run -p ra-provider --example gateway_basic
  ```

- **gateway_fallback / harness_fallback**：多候选降级链。配置文件缺失或不完整时自动进入离线桩模式（本地 HTTP 桩依次返回 429 / 402 / 401 驱动降级），填入真实密钥后切到真实 API 模式。

  ```bash
  cargo run -p ra-provider --example gateway_fallback
  cargo run -p ra-harness --example harness_fallback
  ```

- **sdk-demo**：原生插件示例（外部 crate 视角）：实现 `ra_sdk::NativePlugin` 注册回显工具与记录钩子，测试覆盖注册表语义与经 `ToolManager` 的全链路执行。详见[原生插件](./sdk-extensions.md)。

  ```bash
  cargo test -p sdk-demo
  ```

## 需要真实密钥

- **gateway_openai**：配置 `base_url` / `api_key` / `model` 后经网关请求真实 OpenAI 兼容端点，演示 SSE 流消费与用量统计。

  ```bash
  cargo run -p ra-provider --example gateway_openai
  ```

## 需要编译 wasm

- **plugin-demo**：完整的 WASM 插件端到端示例（guest 侧 echo / greet / spin 三个工具 + 宿主全链路集成测试）。前置：`rustup target add wasm32-unknown-unknown`。

  ```bash
  # 构建 wasm 组件
  cargo build --manifest-path examples/plugin-demo/Cargo.toml \
    --target wasm32-unknown-unknown
  # 端到端集成测试（tests/e2e.rs 自动完成上述构建）
  cargo test --manifest-path examples/plugin-demo/Cargo.toml
  ```

  只想要最小插件时，照 `echo` 工具的形状复制即可；`greet` 和 `spin` 分别演示 config + storage 与超时。详见[插件开发入门](./plugin-dev.md)。
