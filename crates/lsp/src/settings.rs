//! 运行期注入的外部依赖：当前的 LSP 设置。
//!
//! 本 crate 刻意不依赖 gpui / app 的 settings 模块，但确实需要知道
//! 「用户有没有开启 LSP」。设置存在 app 的 `SettingsStore`（一个 gpui
//! `Global`）里，而 `App` 无法安全地静态持有（内部是 `RefCell`），所以
//! 不能在这里回头去读。
//!
//! 改为**由 app 主动推送**：`SettingsStore::recompute` 每次合并完设置都调
//! 一次 [`set_lsp_content`]。这样热重载立刻生效，不需要重启应用。
//!
//! 未推送时取 [`LspContent::default_disabled`]（默认关闭），与 app 侧
//! 「没有 `SettingsStore`」的口径一致。
//!
//! 用 `Arc` 而不是返回值本身：`lsp_content` 出现在**渲染路径**上
//! （`LspManager::server_for_key_with_override` 每帧都会问一次），
//! 而 `LspContent` 含一张 `HashMap`，每次读都克隆一遍是纯浪费。

use std::sync::{Arc, RwLock};

use crate::registry::LspContent;

static CONTENT: RwLock<Option<Arc<LspContent>>> = RwLock::new(None);

/// 推送最新的 `lsp` 段设置。由 app 的设置合并流程调用。
pub fn set_lsp_content(content: LspContent) {
    *CONTENT.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(content));
}

/// 当前 LSP 设置。
///
/// 返回共享句柄，调用方不需要（也不应该）持有它。
pub fn lsp_content() -> Arc<LspContent> {
    CONTENT
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        // 尚未推送（例如纯协议单测）：与 app 侧「没有 SettingsStore」同口径。
        .unwrap_or_else(|| Arc::new(LspContent::default_disabled()))
}
