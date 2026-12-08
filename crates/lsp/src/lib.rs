//! 语言服务器协议（LSP）客户端：进程、JSON-RPC 传输、能力协商与协议转换。
//!
//! **不依赖 GUI**。这一层只认识「字节流」和「结构化数据」：怎么起进程、
//! 怎么把 JSON 写进 stdin、怎么把响应落成编辑器能用的区间与诊断。所有
//! gpui 相关的东西（全局管理器 `LspManager`、会话与编辑器的绑定、诊断
//! 提交）都在 app 侧的 `crate::lsp`。
//!
//! | 模块 | 职责 |
//! |---|---|
//! | [`jsonrpc`] | JSON-RPC 帧编解码 + 子进程 stdio 传输，不含 LSP 语义 |
//! | [`registry`] | 语言 → 服务器命令的内置默认表 + 用户覆盖 |
//! | [`client`] | `initialize` 握手、文档同步、各类 `textDocument/*` 请求 |
//! | [`project`] | 项目根探测 + 服务器实例的状态机（纯逻辑，无 gpui） |
//! | [`position`] | LSP `Position`（UTF-16）与字节偏移互转 |
//! | [`features`] | LSP 响应 → 编辑器数据结构的转换 |
//! | [`diagnostic`] | 诊断的纯数据形态（app 侧再转成带 UI 方法的类型） |
//! | [`log`] | 服务器 stderr / 消息流的方向性日志 |
//! | [`glob`] | 文件监听的 glob 匹配与构建产物过滤 |
//! | [`settings`] | 设置来源的注入点（见下） |
//!
//! 约定：
//! - **本地与远端都服务**，但远端服务器必须跑在**文件所在的那台主机**上
//!   （经 `ssh::lsp_channel` 的 channel exec）：服务器读的是那台机器上的
//!   项目文件，跑在本地时看到的路径与远程文件不一致，语义上不成立。
//! - **失败一律降级**。服务器缺失、启动失败、请求出错都只记日志，
//!   编辑器退回「纯 tree-sitter」状态，绝不弹窗或阻塞输入。
//! - **设置从外部注入**：本 crate 不知道设置存在哪，app 在启动时通过
//!   [`settings::install_settings_provider`] 提供一个读取函数。未注入时
//!   按「全局关闭」处理，与「没有 `SettingsStore`」同口径。

pub mod client;
pub mod diagnostic;
pub mod features;
pub mod glob;
pub mod jsonrpc;
pub mod log;
pub mod position;
pub mod project;
pub mod registry;
pub mod settings;
pub mod status;

// 协议层用例用一个 `python3` 脚本当替身服务器，存活探测走 `libc::kill`。
// 两者都是 POSIX 专有，故整模块按 unix 裁剪。
#[cfg(all(test, unix))]
mod protocol_tests;

pub use client::{
    CompletionItemDefaults, CompletionResponseWithDefaults, CompletionTrigger, LspClient,
};
pub use diagnostic::{Diagnostic, DiagnosticSeverity};
pub use jsonrpc::{Connection, Message, ResponseError};
pub use position::{offset_to_position, position_to_offset, range_to_bytes};
pub use project::{ServerKey, ServerSnapshot, ServerState, ServerTable, host_identity};
pub use registry::{
    LspContent, ServerConfig, builtin_candidates, server_for_language, server_for_language_cached,
    server_for_language_on, server_for_language_strict,
};
pub use settings::{lsp_content, set_lsp_content};
pub use status::{LspStatus, ProgressTracker};
