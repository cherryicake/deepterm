use std::sync::LazyLock;

use gpui::{App, FontFallbacks, Global, SharedString};

use super::content::{FontContent, default_terminal_font_family};
use super::store::SettingsStore;

/// 字体设置的只读快照。
///
/// 数据的唯一真源是 [`SettingsStore`]；本类型不再自己读写磁盘，只作为
/// 「渲染路径便捷取用」的门面。这样字体的读写与其它设置走同一条路径
/// （热重载、差异写回、未知键保留都自动生效）。
#[derive(Clone, Debug)]
pub struct FontState {
    pub settings: FontContent,
}

impl Global for FontState {}

impl FontState {
    /// 安装字体快照。
    ///
    /// 设置 store 缺席时退回内置默认值，而不是 panic：测试与独立渲染
    /// 组件会只初始化本类型。
    pub fn init(cx: &mut App) {
        let settings = cx
            .try_global::<SettingsStore>()
            .map(|store| store.content().font.clone())
            .unwrap_or_default();
        cx.set_global(FontState { settings });
    }

    /// 从设置 store 刷新快照。`SettingsStore` 变化后由订阅方调用。
    pub fn sync_from_settings(cx: &mut App) {
        let settings = cx.global::<SettingsStore>().content().font.clone();
        // 先比较再取可变引用：`global_mut` 会无条件通知观察者，
        // 设置里改的是别的段落时不该惊动字体的订阅方。
        if cx.global::<FontState>().settings == settings {
            return;
        }
        cx.global_mut::<FontState>().settings = settings;
    }

    pub fn global(cx: &App) -> &Self {
        cx.global::<Self>()
    }

    /// 修改字体设置：写回 `settings.json`，并同步本快照。
    pub fn update<F>(cx: &mut App, f: F)
    where
        F: FnOnce(&mut FontContent),
    {
        if cx.try_global::<SettingsStore>().is_none() {
            // 无 store 时只改快照，不落盘（测试路径）。
            let state = cx.global_mut::<FontState>();
            f(&mut state.settings);
            cx.refresh_windows();
            return;
        }

        SettingsStore::update_user(cx, |content| f(&mut content.font));
        Self::sync_from_settings(cx);
    }
}

/// 平台默认终端字体族，用于回退。
pub fn platform_default_font_family() -> SharedString {
    default_terminal_font_family().into()
}

/// 平台默认字体回退列表。
///
/// 结果缓存在 `LazyLock` 里：`FontFallbacks` 本体就是 `Arc<Vec<String>>`
/// 的包装（`Clone` 只做引用计数自增），而调用方里有**每帧都调**的渲染
/// 路径（`TerminalElement::prepaint`）。此前每次调用都重新构造一遍
/// `Vec<String>`（macOS 7 个、Linux 8 个 `String` + 一次 `Vec` + 一次
/// `Arc` 分配），在每帧的 prepaint 里是纯浪费。
pub fn platform_default_fallbacks() -> FontFallbacks {
    static FALLBACKS: LazyLock<FontFallbacks> = LazyLock::new(build_platform_default_fallbacks);
    FALLBACKS.clone()
}

fn build_platform_default_fallbacks() -> FontFallbacks {
    #[cfg(target_os = "macos")]
    {
        FontFallbacks::from_fonts(vec![
            "Monaco".to_string(),
            "Courier New".to_string(),
            "Sarasa Mono SC".to_string(),
            "Maple Mono CN".to_string(),
            "Noto Sans Mono CJK SC".to_string(),
            "Source Han Mono SC".to_string(),
            "JetBrainsMono Nerd Font".to_string(),
        ])
    }
    #[cfg(target_os = "windows")]
    {
        FontFallbacks::from_fonts(vec![
            "Courier New".to_string(),
            "Sarasa Mono SC".to_string(),
            "Maple Mono CN".to_string(),
            "Noto Sans Mono CJK SC".to_string(),
            "Source Han Mono SC".to_string(),
            "JetBrainsMono Nerd Font".to_string(),
        ])
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        FontFallbacks::from_fonts(vec![
            "Noto Sans Mono".to_string(),
            "Source Code Pro".to_string(),
            "DejaVu Sans Mono".to_string(),
            "Sarasa Mono SC".to_string(),
            "Maple Mono CN".to_string(),
            "Noto Sans Mono CJK SC".to_string(),
            "Source Han Mono SC".to_string(),
            "JetBrainsMono Nerd Font".to_string(),
        ])
    }
}

pub const DEFAULT_FONT_SUFFIX: &str = " (default)";

pub fn format_font_choice(family: &str, is_default: bool) -> String {
    if is_default {
        format!("{}{}", family, DEFAULT_FONT_SUFFIX)
    } else {
        family.to_string()
    }
}

pub fn clean_font_choice(label: &str) -> &str {
    label.trim_end_matches(DEFAULT_FONT_SUFFIX)
}
