//! LSP 子系统的测试。
//!
//! 按「验证什么」分组，与生产代码分开摆放——`src/lsp/` 下只剩三个生产
//! 文件，一眼能看出这层有多少真正的逻辑。
//!
//! | 模块 | 验证对象 |
//! |---|---|
//! | [`feature_tests`] | 各类 `textDocument/*` 请求的端到端形态（真服务器） |
//! | [`integration_tests`] | 本地 `rust-analyzer` 通不通、诊断有没有落地 |
//! | [`remote_editor_tests`] | 远端标签：跳转、root 归属、会话换手 |
//! | [`remote_integration_tests`] | 远端真机：要连一台 SSH 主机，默认跳过 |

/// 全部用例都要求真实服务器，故统一按 unix 裁剪（替身脚本用 `python3`，
/// 存活探测走 `libc::kill`）。
#[cfg(unix)]
mod feature_tests;
#[cfg(unix)]
mod integration_tests;
#[cfg(unix)]
mod remote_editor_tests;
#[cfg(unix)]
mod remote_integration_tests;
