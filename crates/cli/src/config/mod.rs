//! 配置门面：重导出 `ra-config` 的配置模型与加载入口，保留 CLI 专属的装配与授权模块。
//!
//! 新代码可直接依赖 `ra-config`；本模块让 TUI、示例与测试按原有路径渐进迁移。

pub use ra_config::*;

pub mod assemble;
pub mod grants;
