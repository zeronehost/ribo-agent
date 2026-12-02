# 插件装配、签名与发布

本篇讲把插件产物交给宿主运行所需的配置：能力授予、权威清单与签名、代码信任，以及如何测试。插件的编写见[插件开发入门](./plugin-dev.md)，宿主 API 与组件封装见[宿主 API 与组件契约](./plugin-api.md)。

## 宿主装配与能力授予

把组件文件放到项目内 `<harness.root>/.ribo/plugins/`（或用 `entries.path` 显式声明其他项目内路径），在 `ribo.toml` 声明：

```toml
[plugins]
enabled = true

[[plugins.entries]]
path = "plugins/demo.wasm"

[plugins.entries.acl]
log = true
storage = true
http = true
http_hosts = ["api.example.com"]   # http 出站白名单（大小写不敏感）
# memory_limit_bytes = 16777216    # 可选：只能收紧 32MB 默认上限
# storage_quota_bytes = 262144     # 可选：只能收紧 1MB 默认配额
# timeout_ceiling_ms = 5000        # 可选：只能收紧 60s 上限

[plugins.entries.config]
greeting_prefix = "你好"
```

要点：

- ACL 默认全关：guest 调用了未授予的 host function 会被宿主拒绝；
- `http = true` 时须提供非空 `http_hosts`，否则实际不可出站；
- 覆写类字段（内存 / 配额 / 超时）**只能收紧**，不能放大。

目录扫描固定为 `<harness.root>/.ribo/plugins/` 下全部 `*.wasm`（最小权限，无 config/ACL）；需要精细控制时用 `[[plugins.entries]]` 清单。更多配置细节见[插件配置](./plugins.md)。

## 权威清单与签名（生产）

除 guest 自述外，可侧载权威清单与签名，形成完整信任链：

```toml
[[plugins.entries]]
path = "plugins/demo.wasm"
manifest = "manifest.json"           # 权威清单，相对 harness.root
provenance = "provenance.json"       # 侧载签名块

[plugins.verify]
require_signature = true             # 公钥白名单固定为 .ribo/trusted_keys.json
```

- `manifest.json`：`{"plugin_id":"demo","tools":[...]}`，宿主逐项比对 id / 工具名 / schema / 超时 / 幂等 / 内存覆写，不符即拒绝加载；
- `provenance.json`：`{"signer_id":"release","signature":"<128 hex>","wasm_digest":"<64 hex>"}`，签名者须在 `.ribo/trusted_keys.json` 白名单内，wasm 摘要为 blake3；
- 生产策略下 `require_signature = true`，缺签名块或缺白名单即启动致命。

白名单内容为 `{"keys":[{"id":"release","public_key":"<64 位 hex，Ed25519 公钥>"}]}`。信任链的层次与威胁模型见[插件安全模型](./plugin-security.md)。

## 代码信任闸门

即使配置了 `[plugins] enabled = true`，Project 插件仍需显式代码信任才会加载（见[两级信任域与两档信任](./trust.md)）：

```bash
ribo trust add /path/to/project
```

未授信时插件被跳过并打印提示，其余功能（技能、AGENTS.md）照常。TUI 会在启动时弹 y/n 确认框。

## 测试插件

guest 侧纯逻辑（信封解包、config、dispatch）可在宿主 target 上单测；组件绑定与 host function 相关逻辑需 wasm 目标。端到端测试可参照 `examples/plugin-demo/tests/e2e.rs`：它自动完成 core module 构建 → 组件封装 → 加载 → 注册 → 调用的完整链路。

```bash
cargo test --manifest-path examples/plugin-demo/Cargo.toml
```

## 加载期常见问题

| 现象 | 原因与处理 |
| :--- | :--- |
| 加载失败提示 id 不符 | 权威清单的 `plugin_id` 与 guest 自述不一致 |
| 加载失败提示重复 id | 多个插件声明了相同 `plugin_id`；改名或用 `--allow-duplicate-plugin-id` |
| 插件未加载但无报错 | 项目未授予代码信任，检查启动横幅的 `not code-trusted` 提示 |
| 启动提示 trusted_keys 缺失 | `require_signature = true` 但 `.ribo/trusted_keys.json` 不存在或为空 |
| 签署后仍校验失败 | `provenance.json` 的 `wasm_digest` 与实际组件字节不符，或 `signer_id` 不在白名单；重新签名 |
