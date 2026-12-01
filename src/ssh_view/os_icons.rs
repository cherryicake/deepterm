//! 远程操作系统 → 界面图标。
//!
//! 这类映射**只属于界面**：`RemoteOS` 本身是纯数据（`ssh/platform.rs`，无 GPUI），
//! 而 `Icon` 来自 `assets`（依赖 `gpui::AssetSource`）。把 `icon()` 挂在
//! `RemoteOS` 上会让 `ssh` 模块反向依赖 GUI——拆分 `deepterm-core` 时
//! 那一整个模块都得跟着进 GUI。
//!
//! 改成扩展 trait 之后，`ssh` 保持纯数据，界面侧按需扩展，调用点仍是
//! `os.icon()`（trait 在作用域内即可）。
//!
//! # 为什么所有系统都是同一个图标
//!
//! 发行版 logo 已整体移除：终端标签应当显示「正在跑什么程序」（与 herdr
//! 一致），而主机列表只需要一个「这是一台远程机器」的提示，发行版差异
//! 用文字（`display_name`）更准确。

use crate::assets::Icon;
use crate::ssh::platform::RemoteOS;

/// 远程系统的展示图标。
pub trait RemoteOsIcon {
    /// 主机在列表 / 标签里的通用图标。
    fn icon(self) -> Icon;
}

impl RemoteOsIcon for RemoteOS {
    fn icon(self) -> Icon {
        Icon::Server
    }
}

/// WSL 发行版的展示图标。
///
/// 与 [`RemoteOsIcon::icon`] 同一个理由：发行版差异用文字表达，图标统一。
pub fn distro_icon(_distro: &str) -> Icon {
    Icon::Server
}
