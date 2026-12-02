# 宿主 API 与组件契约

本篇介绍插件可调用的宿主能力、参数与错误的边界，以及把编译产物封装为 WASM 组件的必要步骤。插件的基本写法见[插件开发入门](./plugin-dev.md)。

## 宿主侧 API

PDK 通过 `ribo::` 命名空间提供 host function 封装（仅 wasm 目标可用）：

| API | 用途 | 需要的 ACL 能力 |
| :--- | :--- | :--- |
| `ribo::config()` | 读取宿主注入的插件配置 | 无 |
| `ribo::storage::get(key)` / `put(key, value)` | 插件级键值存储（进程内，不持久化） | `storage` |
| `ribo::http_get(url)` | 经宿主代理发起 GET | `http` |
| `ribo::log(msg)` | 写宿主日志 | `log` |

`storage::get` 返回 `Result<Option<Vec<u8>>, String>`：`None` 表示 key 不存在，`Err` 表示 ACL 拒绝、非法 key 或宿主内部错误，插件可据此区分「没有值」与「读取失败」。

### 配置注入（args 信封）

宿主在声明 `config` 时，以 `{"config": cfg, "args": args}` 信封传给 guest。PDK 透明解包：工具函数收到的 `args` 仍是业务参数，配置通过 `ribo::config()` 读取。未配置时返回 `None`。

宿主侧配置示例：

```toml
[[plugins.entries]]
path = "plugins/demo.wasm"

[plugins.entries.config]
greeting_prefix = "你好"
```

### storage value 的 UTF-8 约束（破坏性变更）

组件契约中 `storage::set(key: string, value: string)` 以字符串承载 value。PDK 的 `storage::put(key, value)` 签名仍是 `&[u8]`，但写入前会校验 UTF-8；非 UTF-8 字节直接返回 `Err`，不会写入宿主。

- **变更内容**：迁移前的 PDK 把 `&[u8]` 原样传给宿主，允许存储任意二进制；组件化后 value 经 WIT `string` 传输，只接受合法 UTF-8。
- **影响范围**：把序列化结构体、压缩数据、图片缩略图或随机字节等二进制直接写入 storage 的插件。作者 API 签名未变，但这类调用会从成功变为失败；原本存文本（含 JSON、数字）的插件不受影响。
- **适配方式**：写入前把二进制编码为 UTF-8 文本（推荐 base64 或 hex），读取后用相同算法解码。编码后仍受 256 KB value 上限约束，需留出编码膨胀空间。

```rust
use base64::Engine;

let raw: Vec<u8> = load_blob();
let encoded = base64::engine::general_purpose::STANDARD.encode(&raw);
ribo::storage::put("blob", encoded.as_bytes())?;

let stored = ribo::storage::get("blob")?.unwrap_or_default();
let raw = base64::engine::general_purpose::STANDARD.decode(stored)?;
```

示例中的 `base64` 需在插件 crate 自行声明依赖。错误信息包含 key 与首个非法字节的偏移量，便于定位具体写入点。

### 长度上限

PDK 在发起请求**前**检查以下上限（宿主侧另有兜底拒绝）：

| 项 | 上限 |
| :--- | :--- |
| storage key | 256 字节 |
| storage value | 256 KB |
| http 请求 JSON | 64 KB |
| 日志文本 | 16 KB |
| 错误文本 | 4 KB（截断） |

超限时 PDK 直接返回 `Err`，不会向宿主发起调用。宿主侧的容量与配额约束见[性能与资源限额](./plugin-performance.md)。

## 构建与组件封装

```bash
cargo build --manifest-path examples/plugin-demo/Cargo.toml \
  --target wasm32-unknown-unknown
```

产物位于 `target/wasm32-unknown-unknown/debug/plugin_demo.wasm`。发布构建加 `--release` 可减小体积。

> **组件封装（必需）**：wit-bindgen 直接产出的是 core module（带 component-type custom section），**宿主只接受 WASM 组件二进制**。在把 `.wasm` 交给 `[[plugins.entries]]` 之前，必须用 `wit-component` 封装（等价于 `wasm-tools component new`）：
>
> ```rust
> let core = std::fs::read("plugin_demo.wasm")?;
> let component = wit_component::ComponentEncoder::default()
>   .module(&core)?
>   .encode()?;
> std::fs::write("demo.component.wasm", component)?;
> ```
>
> 组件头为 `00 61 73 6d 0d 00 01 00`（core module 是 `01 00 00 00`）。未封装的 core module 无法作为组件加载，`Component::new` 会报错。`examples/plugin-demo/tests/e2e.rs` 的 `build_guest_wasm` 给出完整可运行范例。

## 常见问题

| 现象 | 原因与处理 |
| :--- | :--- |
| 编译产物没有 `.wasm` | 忘记 `crate-type = ["cdylib"]`，或未指定 wasm target |
| 加载失败提示组件编译错误 | 把 wit-bindgen 直接产出的 core module 交给了宿主；须先用 `ComponentEncoder` 封装为组件（见上） |
| 写入 storage 报 `not valid UTF-8` | value 含非 UTF-8 字节；组件 ABI 以字符串承载 storage value。写入前用 base64 / hex 编码，读取后解码 |
| 读取 storage 返回错误而非 `None` | ACL 未授予 `storage`、key 非法或宿主内部错误；`None` 只表示 key 不存在 |
| 工具调用被拒 `plugin_forbidden` | 对应 host function 能力未在 ACL 授予，或 http 域名不在白名单 |

装配、签名与加载阶段的排查见[插件装配、签名与发布](./plugin-release.md)。
