//! 跨层共享的运行时默认值。
//!
//! 配置层（`ra-config`）与运行时组件（`ra-provider`、`ra-agent`）统一从本模块
//! 取值，既避免配置层反向依赖运行时 crate，也防止两处常量漂移。

/// 首次重试的基础退避时长（毫秒），对应 `RetryPolicy::default()`。
pub const RETRY_INITIAL_BACKOFF_MS: u64 = 500;
/// 最大重试次数（不含首次请求），对应 `RetryPolicy::default()`。
pub const RETRY_MAX_RETRIES: u32 = 3;
/// 退避抖动比例，对应 `RetryPolicy::default()`。
pub const RETRY_JITTER_RATIO: f64 = 0.25;

/// 单回合最大迭代轮数，对应 `LoopConfig::DEFAULT_MAX_ITERATIONS`。
pub const MAX_ITERATIONS: usize = 150;
/// 逐轮落盘的未落盘字节阈值（`0` = 关闭字节触发），对应
/// `CheckpointPolicy::DEFAULT_MAX_BYTES`。
pub const CHECKPOINT_MAX_BYTES: usize = 0;
/// 逐轮落盘的轮次阈值，对应 `CheckpointPolicy::DEFAULT_MAX_TURNS`。
pub const CHECKPOINT_MAX_TURNS: usize = 1;
