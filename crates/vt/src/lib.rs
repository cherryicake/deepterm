//! VT 引擎：转义序列切分、Kitty 图形协议、屏幕状态与鼠标/键盘编码。
//!
//! 无 IO、无线程、**无 GUI**。守护进程（`deepcore`）与 GUI 共用同一份实现，
//! 因此本 crate 不得依赖 `gpui`——它一旦依赖，`deepcore` 在 musl 上就再也
//! 构建不出来（`gpui` 会拉进 fontconfig / x11 / wayland 这些 C 库）。
//!
//! # 这里放什么
//!
//! - [`escape_scan`]：按 OSC / APC / CSI 切分字节流，并就地应答探测序列；
//! - [`kitty`]：Kitty 图形协议的命令解析、图像存储、扫描器与重放；
//! - [`mappings`]：终端环境变量、鼠标报告编码（SGR / UTF-8 / 像素坐标）；
//! - [`vt_shared`]：两侧共用的常量、搜索快照、驱动事件与 shell integration；
//! - [`foreground_argv`] / [`row_text`] / [`link_detector`]：进程名、行文本与链接识别。
//!
//! # 这里不放什么
//!
//! GUI 才需要的部分留在主 crate：`Terminal` 实体（`gpui::Context`）、
//! `local_pty`（事件循环）、`kitty/render`（`gpui::RenderImage`、GPU 图集）、
//! 以及 `mappings` 里的按键/颜色/鼠标事件（`gpui::Keystroke` 等）。

#![allow(clippy::module_inception)]

pub mod escape_scan;
pub mod file_link_detector;
pub mod foreground_argv;
pub mod kitty;
pub mod link_detector;
pub mod mappings;
pub mod row_text;
pub mod shell_integration;
pub mod vt_shared;

pub use vt_shared::{
    DriverEvent, DriverListener, KITTY_IMAGE_BUDGET, LineSnapshot, MAX_SYNC_HOLD, SearchSnapshot,
    ZedListener, configure_local_shell_integration, grid_search_snapshot,
};
