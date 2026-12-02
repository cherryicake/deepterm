// `terminal/terminal.rs` 是本仓库既定的模块布局（外层 `mod.rs` 汇总、实现放同名子文件）。
// 改名会波及全仓 `use crate::terminal::terminal::...` 路径，收益不足，因此显式允许该 lint。
#![allow(clippy::module_inception)]

pub mod kitty;
pub mod local_pty;
pub mod mappings;
pub mod terminal;

pub(crate) mod grid_hint;

/// 以下六项的实现都在 `vt` crate 里，这里只把模块名挂到本命名空间，
/// 让全仓既有的 `crate::terminal::escape_scan::xxx` 这类路径继续成立。
///
/// 写法是 `pub use <crate>::<mod> as <name>;` 而不是各自占一个 `src/terminal/<name>.rs`
/// 再写 `pub use vt::<name>::*;`：后者一个文件只有一行，却是**真正被编译的模块**，
/// 增删都要过一遍格式化与评审。
///
/// `row_text` / `vt_shared` 目前没有调用方，但它们是 `vt` 的公开 API 面的一部分，
/// 且历史上从这里被引用过——保留名字比将来再补更安全（补的时候路径已经变了）。
pub use vt::{
    escape_scan, file_link_detector, foreground_argv, link_detector, row_text, vt_shared,
};

/// 内存占用测量测试（footprint / 分配抖动证据链，见 docs/PERF_*.md）。
#[cfg(test)]
mod terminal_memory_tests;

/// ASCII 控制字符 Ctrl+V（SYN - Synchronous Idle）。
///
/// 粘贴图像时转发该字节让终端应用自行处理（见 `Terminal::paste`）。
/// 定义在模块根：`terminal_view` 曾反持此常量导致 `terminal → terminal_view`
/// 的模块环（terminal 域常量属于 terminal 域）。
pub const CTRL_V: u8 = 0x16;

pub use terminal::{
    AGENT_STREAM_WINDOW, DriverEvent, Event, IndexedCell, SelectionPhase, Terminal, TerminalBounds,
    TerminalContent, TerminalType,
};
