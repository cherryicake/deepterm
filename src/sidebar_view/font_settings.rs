pub use crate::settings::FontState;
/// 字体设置的兼容别名；设置真源是 [`crate::settings::FontContent`]。
pub use crate::settings::{
    FontContent as FontSettings, default_editor_font_family, default_editor_font_size,
    default_terminal_font_family, default_terminal_font_size, default_terminal_font_weight,
    default_terminal_line_height, platform_default_fallbacks, platform_default_font_family,
};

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
