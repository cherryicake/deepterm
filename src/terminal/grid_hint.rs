//! 最近一次布局算出的网格尺寸（打包成 `cols << 16 | rows`，0 表示未知）。
//!
//! 恢复会话时拿不到 `window`（`Workspace::from_session_state` →
//! `SplitContainer` → `Panel` 一路把它丢了），只能靠渲染时留下的这个提示
//! 让 `Terminal::attach` 报出正确尺寸。
//!
//! 放在 `terminal` 域而不是 `terminal_view`：`Terminal` 是写入方，
//! `TerminalView` 只是布局的观察者。反过来让模型层引用 UI 层会形成
//! `terminal ↔ terminal_view` 的模块环。

use std::sync::atomic::{AtomicU32, Ordering};

static GRID_SIZE_HINT: AtomicU32 = AtomicU32::new(0);

/// 记录布局算出的网格尺寸；任一维为 0 时忽略（布局尚未完成）。
pub(crate) fn remember(cols: u16, rows: u16) {
    if cols > 0 && rows > 0 {
        GRID_SIZE_HINT.store(u32::from(cols) << 16 | u32::from(rows), Ordering::Relaxed);
    }
}

/// 读回最近一次记录的网格尺寸；尚未渲染过时返回 `None`。
pub(crate) fn get() -> Option<(u16, u16)> {
    let packed = GRID_SIZE_HINT.load(Ordering::Relaxed);
    if packed == 0 {
        return None;
    }
    Some(((packed >> 16) as u16, (packed & 0xffff) as u16))
}
