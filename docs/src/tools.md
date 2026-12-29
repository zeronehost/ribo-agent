# 内置工具与文件系统沙箱

## 内置工具

`[tools] builtin_enabled = true`（默认）时注册以下 13 个工具。其中 `echo` 仅在开发环境（`#[cfg(debug_assertions)]`，即 debug 构建）注册，用于工具调用链路自检；发布构建（release）中不存在该工具，模型无法调用。

内置工具按域拆为 `builtin.core`、`builtin.fs`、`builtin.skills` 三个原生插件（实现见 `ra-builtin-plugins`），由 `ra-cli` 装配层构造 `NativePluginContext` 后经 `register_host_extensions` 与外置原生插件统一注册。内置插件排在宿主列表首位先占名；外部插件与内置工具同名时装配失败并报 `sdk.extension_failed`，原始 `tool.already_registered` 保留在 source 链。工具名、参数 schema、错误码与沙箱语义不变。可用 `[tools].enabled_plugins` 或 `[tools].profile` 按插件 id 启停这些原生插件，详见[配置详解](./configuration.md#toolsenabled_plugins)。

| 工具 | 用途 |
| :--- | :--- |
| `calculator` | 表达式计算 |
| `echo` | 回显输入；**仅限开发环境**（debug 构建），发布构建不注册 |
| `current_time` | 获取当前时间 |
| `read` | 按行窗口读取 UTF-8 文本文件（支持 offset / limit 分页；单次最多 400 行 / 32 KiB，先到者生效，未及文末时附续读 offset） |
| `write` | 写入文件（覆盖语义，`create_dirs` 控制是否创建父目录） |
| `edit` | 精确文本替换（`old` 唯一匹配或 `replace_all=true`） |
| `ls` | 列出目录 |
| `glob` | 模式匹配文件 |
| `grep` | 内容搜索 |
| `mkdir` | 创建目录（含缺失父目录，幂等） |
| `rm` | 删除文件 / 目录（目录须显式 `recursive=true`） |
| `move` | 移动 / 重命名（同沙箱内，目标存在须 `overwrite=true`） |
| `copy` | 复制文件 / 目录树（同沙箱内，不跟随符号链接） |
| `skill_read` | 按名读取技能正文（技能描述懒加载） |

### 主会话级工具（plan / ask_user）

装配层另外向主会话注册两个模型按需调用的工具，不在内置插件清单内、不受 `[tools].enabled_plugins` / `profile` 影响，也不出现在子代理工具白名单中：

| 工具 | 注册条件 | 用途 |
| :--- | :--- | :--- |
| `plan` | `[session] planning = true` | 提交目标与带状态步骤（`pending` / `in_progress` / `done` / `error`），可重复调用更新计划；详见[配置详解](./configuration.md#sessionplanning) |
| `ask_user` | 固定注册 | 向用户提问或给出选项（宿主强制追加自定义项），回答回灌模型；已有计划时提示重新规划；详见[人类参与提问](./hooks.md#人类参与提问) |

### 文件生命周期工具（mkdir / rm / move / copy）

四个新工具补齐 fs 工具族的生命周期管理缺口（此前只能写 / 改，不能建目录 / 删除 / 移动 / 复制）。共同约束：

- **同沙箱域**：源与目标都做只读域、词法与物理归属校验——只读挂载域一律拒绝，路径越界与 `.ribo` 内部子树照旧拦截；跨域移动 / 复制不支持。`copy` 的源额外不跟随末段符号链接，其余路径仍走 `resolve_for_write`。
- **根保护**：工作区根与具名挂载根不可作为操作目标（`rm "."`、`move "x" "."` 等一律拒绝），防止一次调用抹掉整个沙箱。
- **自嵌套保护**：`move` / `copy` 的目标不得是源本身或其子目录（`path.invalid`），杜绝目录无限递归。
- **显式确认**：`rm` 删目录必须 `recursive=true`；`move` / `copy` 目标已存在须 `overwrite=true`（且不允许用文件覆盖目录）。
- **符号链接**：`copy` 不跟随符号链接（源是链接或递归遇链接均报 `tool.exec_failed`）；`rm` / `move` 用 `symlink_metadata` 按链接自身操作，不跟随。
- **上限**：`copy` 递归深度 ≤ 10、单次条目 ≤ 500，超限报 `tool.exec_failed`（防超大目录拖垮回合）。
- **覆盖备份**：`copy` 覆盖已存在文件前，先把原内容备份到系统临时目录的工具私有子目录（目录名 `ribo-copy-backup-{pid}-{nanos}`；Unix 下目录 `0700`、备份文件 `0600`，仅属主可读）。覆盖失败自动恢复原内容并清理备份；进程被强杀时备份残留系统临时目录，不污染工作区。备份安全依赖操作系统按用户隔离临时目录：`TEMP` 被重定向到共享目录或多用户共用同一临时目录的环境不适用（Windows 下未设置 ACL，仅依赖用户隔离）。

参数速查：

| 工具 | 必填字段 | 可选字段 |
| :--- | :--- | :--- |
| `mkdir` | `path` | — |
| `rm` | `path` | `recursive`（默认 false） |
| `move` | `source` / `destination` | `overwrite`（默认 false） |
| `copy` | `source` / `destination` | `overwrite`（默认 false，仅文件源） |

### skill_read

技能描述懒加载的读取侧：系统提示的 `<available-skills>` 只携带
清单（name / description / origin），技能正文由模型按需获取。

参数 schema：

```json
{
  "type": "object",
  "properties": {
    "name": { "type": "string", "description": "Skill name as listed in available-skills" }
  },
  "required": ["name"],
  "additionalProperties": false
}
```

- 正文来自装配期构造的内存索引快照，不做盘上读取，无路径权限面；
- 未知名返回 `tool.skill_not_found`，错误信息列出可用技能名；
- 输出走统一截断层（超长技能正文同样受限）；
- 索引在启动时构造，技能正文更新不热加载，重启生效。

## 文件系统沙箱

fs 工具族（read / write / edit / ls / glob / grep / mkdir / rm / move / copy）共用一个沙箱根：

- 主沙箱根 = `harness.root` 本身（`tools.fs_root` 配置已移除，无独立子目录设置）；
- 项目外数据通过全局 `settings.toml` 的 `[fs.mounts]` 只读挂载点暴露（见下文），项目配置无权声明挂载。

### 路径校验（双层）

所有 fs 工具路径经过两层校验：

1. **词法层**：拒绝绝对路径、`..` 逃逸组件、非法前缀；
2. **物理层**：从最近已存在祖先 canonicalize，确认符号链接 / Windows 目录联接不能把路径导向沙箱外。`copy` 的源只校验父目录归属，不跟随末段符号链接，由工具自身拒绝。

任何越界都返回错误，杜绝通过符号链接逃逸沙箱。

## 只读挂载点与 `scheme://` 前缀

全局 `settings.toml` 的 `[fs.mounts]` 声明只读路径别名，模型用
`scheme://相对路径` 访问项目外数据：

```text
read("datasets://train/img001.jpg")
  → 查名为 "datasets" 的挂载根（用户全局声明）
  → 相对部分在主沙箱相同的双层校验下解析
```

规则：

- `scheme` 为挂载名（须匹配 `^[a-z][a-z0-9_]{0,31}$`，保留字禁用）；未知 scheme → `path.invalid`；
- 路径必须绝对、存在、是目录，且**不在当前工作目录内**，违反即 `config.mount_invalid`；
- 挂载恒为只读：`write` / `edit` 返回 `plugin.plugin_forbidden`；
- 无前缀路径仍走主沙箱根，**不能访问 `.ribo/` 内部目录**（返回 `path.internal_forbidden`）；

```toml
[fs.mounts]
datasets = "/mnt/company-data"
```

## 输出截断（统一防线）

所有工具（内置与插件）的文本输出在回灌模型前经过一道统一截断层，防止单条超长结果撑爆上下文窗口。fs 工具内部已有的预览上限（grep / ls / read 等各自的行数与字节上限）与本层是两件事：前者服务本地预览体验，后者是所有工具结果的兜底，两者叠加生效。

配置位于 `[tools.output]`：

- `max_lines`：单个文本块最多保留的行数，默认 `1000`，`0` = 不按行限制；
- `max_bytes`：单个文本块最多保留的字节数，默认 `262144`（256 KiB），`0` = 不按字节限制；
- `strategy`：`head`（默认，保留开头）或 `tail`（保留结尾，适合错误栈这类结论在后的输出）；
- 两个上限都为 `0` 时该工具跳过截断，保持原行为。

用 `[tools.output.per_tool.<工具名>]` 可对单个工具精确覆盖，未命中的工具用上面的默认值（无通配、无前缀匹配）：

```toml
[tools.output]
max_lines = 1000
max_bytes = 262144
strategy = "head"

[tools.output.per_tool.verbose_plugin]
max_lines = 200
max_bytes = 65536
strategy = "tail"
```

截断发生时，文本末尾追加一行对模型可见的提示，例如：

```text
[... truncated: lines=1000, bytes=262144, tool=verbose_plugin]
```

模型据此知道结果不完整，可换更窄的查询重试。截断按 UTF-8 字符边界切分，中文与 emoji 不会被切坏。错误结果（回灌的 `is_error` 文本）走同一截断层，但错误码与上下文键值保留、原始错误全文仍在日志中。图片输出块不参与截断。

`max_bytes` 是字节数，与上下文 token 数没有精确换算；它只负责挡住失控输出，不做按 token 的精细预算。默认阈值刻意与内置 fs 工具上限对齐，常规行为不变。
