//! 语言服务器协议（LSP）：**app 侧的接入层**。
//!
//! 协议与进程管理已抽成 `lsp` crate（无 gpui 依赖），这里只剩下
//! 需要 GUI 的部分：
//!
//! | 模块 | 职责 |
//! |---|---|
//! | [`manager`] | `LspManager`：把状态机挂成 gpui `Global`，`&App` 门面 |
//! | [`session`] | 单个文档的会话：didOpen/didChange、诊断投递到编辑器 |
//!
//! 其余模块（`jsonrpc` / `client` / `registry` / `project` / `features` /
//! `log` / `glob` / `status`）由 `lsp` 提供，这里原样 re-export，
//! 调用方仍可写 `crate::editor::lsp::features::...`。
//!
//! 约定：
//! - **本地与远端都服务**，但远端服务器必须跑在**文件所在的那台主机**上
//!   （经 [`ssh::lsp_channel`] 的 channel exec）：服务器读的是那台机器上的
//!   项目文件，跑在本地时看到的路径与远程文件不一致，语义上不成立。
//! - **失败一律降级**。服务器缺失、启动失败、请求出错都只记日志，
//!   编辑器退回「纯 tree-sitter」状态，绝不弹窗或阻塞输入。

pub mod manager;
pub mod session;

// 协议层整体 re-export：调用方的 `crate::editor::lsp::client::...` 一类路径保持不变。
pub use lsp::{client, features, glob, jsonrpc, log, position, project, registry, status};

// 测试整体放在 `tests/` 下，与生产代码分开。
#[cfg(test)]
mod tests;

pub use client::LspClient;
pub use features::*;
pub use lsp::project::project_root;
pub use manager::LspManager;
pub use registry::{ServerConfig, server_for_language};
pub use session::LspSession;
pub use status::{LspStatus, ProgressTracker};

use gpui::App;

/// 初始化 LSP 子系统：注册全局管理器，并把「设置从哪读」注入给协议层。
///
/// 协议层（`lsp`）不知道设置存在哪，也不该知道——它只需要一个
/// 能拿到 `LspContent` 的函数。这里用 gpui 的 `SettingsStore` 实现它。
pub fn init(cx: &mut App) {
    LspManager::init(cx);
}
