# 插件配置

项目里的 `.wasm` 插件由宿主装配：扫描目录、逐条声明能力、校验来源。本篇只讲使用者如何配置；插件如何编写见高级部分的[插件开发入门](./plugin-dev.md)。

## 启用与扫描

```toml
[plugins]
enabled = false                # 默认关闭：不扫描、不加载
```

`enabled = true` 后，宿主固定扫描 `<harness.root>/.ribo/plugins/` 下的全部 `*.wasm`，按文件名排序加载，ACL 全关且不注入 config；目录缺失时软跳过，不报错。

需要授予能力或注入配置时，用 `[[plugins.entries]]` 显式声明（声明后仍与扫描结果合并，同路径以显式声明为准）：

```toml
[[plugins.entries]]
path = "plugins/demo.wasm"     # 相对 harness.root
# manifest = "manifest.json"   # 权威清单（可选）
# provenance = "prov.json"     # 侧载签名块（可选）
# config = { greeting_prefix = "你好" }

[plugins.entries.acl]
log = true
storage = true
http = true
http_hosts = ["api.example.com"]

[plugins.verify]
require_signature = false      # 生产须开启；公钥白名单固定为 .ribo/trusted_keys.json
```

## 能力授予（ACL）

| 字段 | 作用 |
| :--- | :--- |
| `log` | 允许插件调用宿主的日志接口 |
| `storage` | 允许插件读写自己的键值存储 |
| `http` | 允许插件经宿主代理发起 HTTP GET |
| `http_hosts` | http 出站白名单（大小写不敏感）；`http = true` 时必须非空，否则实际不可出站 |

ACL 由宿主注入，**不信任 guest 自述**；默认全关，插件调用未授予的能力会被拒绝（`plugin.plugin_forbidden`，不计入熔断）。

`[plugins.entries.acl]` 还可声明三项资源覆写，均**只能收紧、不能放大**：

```toml
[plugins.entries.acl]
memory_limit_bytes = 16777216  # 可选：收紧 32MB 默认上限
storage_quota_bytes = 262144   # 可选：收紧 1MB 默认配额
timeout_ceiling_ms = 5000      # 可选：收紧 60s 默认上限
```

完整限额见[性能与资源限额](./plugin-performance.md)。

## 来源校验与签名

生产环境应开启签名校验，并给出权威清单：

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
- `require_signature = true` 时，缺签名块或缺白名单会启动致命。

白名单文件为 `{"keys":[{"id":"release","public_key":"<64 位 hex，Ed25519 公钥>"}]}`，详见[附录：完整配置示例](./appendix.md)。信任链的层次与威胁模型见[插件安全模型](./plugin-security.md)。

## 约束与冲突

- 插件 wasm 路径必须相对 `harness.root`，且 canonicalize 后仍在沙箱内（堵符号链接逃逸）；
- 装配期检测跨源重复的 `plugin_id`：默认**启动致命**并列出全部来源；传 `--allow-duplicate-plugin-id` 时降级 Warning + 首声明胜出。

## 代码信任闸门

`[plugins] enabled = true` 时，Project 插件仍需通过代码信任闸门才会加载：

- 未授信 → 跳过加载 + 启动横幅提示（不致命，其余功能正常）；
- 授予方式：`ribo trust add <项目路径>` 或 TUI 启动确认框。

详见[两级信任域与两档信任](./trust.md)。加载失败的具体排查见高级部分的[插件装配、签名与发布](./plugin-release.md)。
