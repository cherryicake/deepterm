pub mod colors;
pub mod keys;
pub mod mouse;

/// 标准终端环境变量由 `vt` 提供：本地 PTY 与 SSH PTY 共用同一份，
/// 避免两处实现漂移（`TERM` 探测、kitty 图形标记等）。
pub use vt::mappings::default_terminal_env;
