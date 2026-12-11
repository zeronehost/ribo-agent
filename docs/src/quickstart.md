# 快速开始

## 获取程序

从 [GitHub Releases](https://github.com/zeronehost/ribo-agent/releases) 下载对应平台的压缩包，解压后将 `ribo` / `ribo-tui` 放入 `PATH` 即可。

- Windows：x64
- macOS：arm64
- Linux：x64 / arm64。通用包为 `musl`（静态链接，无系统库依赖，适用于 Alpine 及任意 glibc 版本）；另提供 `aarch64-unknown-linux-gnu` 包，专用于树莓派 3 / 4 / 5 / Zero 2 W 及后续 64 位系统。

32 位树莓派（Zero / 1 / 2）暂无预编译包。若需从源码构建，见[项目开发指南](./development.md)的构建说明（在高级部分）。

## 准备配置

复制配置模板到工作目录：

```bash
cp ribo_example.toml ribo.toml
```

填写 `[routing].default` 二元组、`[[providers]]` 的 `base_url` 与 `[[providers.models]]` 的模型 `id`，并把 `api_key` 写成环境变量占位：

```toml
[routing]
default = { provider = "chat-primary", model = "your-model-name" }

[[providers]]
provider_id = "chat-primary"
adapter     = "openai-chat"
base_url    = "https://your-endpoint.example.com"
api_key     = "$OPENAI_API_KEY"

[[providers.models]]
id = "your-model-name"
```

密钥一律以 `$ENV_NAME` 占位，**不落盘**。设置环境变量后启动：

```bash
export OPENAI_API_KEY="sk-..."
```

> 说明：`ribo auth login` 管理的凭证存在于全局域的 `auth.toml`，用于凭证的查看与增删；provider 实际读取的密钥仍来自 `ribo.toml` 中的 `$ENV` 占位。

预编译包为 release 构建：无 provider、或配置仍停留在模板占位状态时，会直接报错退出（`config.no_providers_in_release` / `config.placeholder_in_release`），必须提供真实配置。debug 构建下才有零配置的 Mock 模式，见[项目开发指南](./development.md)。

## 启动

```bash
ribo        # 命令行 REPL
ribo-tui    # 全屏终端 TUI
```

未指定 `--config` 时自动探测当前目录的 `ribo.toml`；也可用 `-c/--config <PATH>` 显式指定。直接运行 `ribo --help` 查看全部参数，见[命令行参数与子命令](./cli.md)。

## 第一次进入一个含插件的项目

Project 域的 `.wasm` 插件默认**不加载**（代码信任默认关闭）。启动时会看到提示：

```text
WARN project `/path/to/proj` has plugins but is not code-trusted.
     Run `ribo trust add /path/to/proj` after reviewing the plugins.
     Skills and AGENTS.md are still loaded.
```

审阅插件后执行：

```bash
ribo trust add /path/to/proj
```

再次启动即可加载插件。TUI 会在启动时弹出 y/n 确认框，按 `y` 等效于执行 `trust add`，按 `n` 则跳过插件继续启动。

插件的扫描目录、ACL 与签名校验如何配置，见[插件配置](./plugins.md)；信任模型见[两级信任域与两档信任](./trust.md)。

## 跑通示例插件

仓库自带一个完整的 WASM 插件端到端示例 `examples/plugin-demo`（guest 侧 echo / greet / spin 三个工具与宿主全链路集成测试），是动手写插件前最直接的参照。前置一步：

```bash
rustup target add wasm32-unknown-unknown
```

然后两条命令分别构建插件组件与跑通宿主执行：

```bash
cargo build --manifest-path examples/plugin-demo/Cargo.toml \
  --target wasm32-unknown-unknown
cargo test --manifest-path examples/plugin-demo/Cargo.toml
```

只想要最小插件时，照 `echo` 工具的形状复制即可；`greet` 和 `spin` 分别演示 config + storage 与超时。全部示例的清单见[示例导览](./examples.md)。
