use std::sync::Arc;

use alacritty_terminal::vte::ansi::NamedColor;
use gpui::{App, Global, Hsla, Pixels, SharedString, WindowAppearance, px, rgb};

pub const CLIENT_SIDE_DECORATION_ROUNDING: Pixels = px(10.0);
pub const CLIENT_SIDE_DECORATION_SHADOW: Pixels = px(10.0);

// island 布局（IDEA / Winc 式悬浮卡片）的统一度量。
/// 卡片到窗口边缘的留白（逻辑像素值，供间距运算）。
pub const ISLAND_MARGIN_PX: f32 = 8.0;
/// 卡片到窗口边缘的留白。
pub const ISLAND_MARGIN: Pixels = px(ISLAND_MARGIN_PX);
/// 相邻两张卡片之间的间距（分屏分隔条画在其中）。
pub const ISLAND_GAP: Pixels = px(8.0);
/// 卡片圆角半径，终端面板与编辑器面板共用。
pub const ISLAND_RADIUS: Pixels = px(12.0);
/// 卡片内边距：终端内容不贴卡片边缘，圆角弧区只有卡片底色——
/// GPUI 的 overflow 裁剪只认矩形，终端的直角背景 quad 若贴边会把圆角啃出缺口。
pub const ISLAND_CARD_PADDING: Pixels = px(4.0);
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub mod syntax_theme;

use syntax_theme::{HighlightTheme, HighlightThemeStyle, StatusColors, SyntaxColors, ThemeStyle};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ThemeAppearance {
    Light,
    #[default]
    Dark,
}

impl ThemeAppearance {
    pub fn is_dark(self) -> bool {
        matches!(self, Self::Dark)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct UiTheme {
    pub app_background: Hsla,
    pub panel_background: Hsla,
    pub elevated_background: Hsla,
    pub overlay_background: Hsla,
    pub title_bar_background: Hsla,
    pub title_bar_hover: Hsla,
    pub tab_bar_background: Hsla,
    pub tab_active_background: Hsla,
    pub tab_inactive_background: Hsla,
    pub tab_hover_background: Hsla,
    /// 激活标签的描边色。历史行为是白色半透明（暗色主题 10%、亮色主题 60%），
    /// 现作为主题字段保留该默认值，可被主题文件覆盖。
    pub tab_active_border: Hsla,
    pub border: Hsla,
    pub border_strong: Hsla,
    pub text: Hsla,
    pub text_muted: Hsla,
    pub text_subtle: Hsla,
    pub icon: Hsla,
    pub icon_muted: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_foreground: Hsla,
    pub selection: Hsla,
    pub drop_target: Hsla,
    pub drop_target_border: Hsla,
    pub success: Hsla,
    pub success_background: Hsla,
    pub success_foreground: Hsla,
    pub warning: Hsla,
    pub warning_background: Hsla,
    pub error: Hsla,
    pub error_background: Hsla,
    pub error_foreground: Hsla,
    pub notification_background: Hsla,
    /// 弹出菜单（PopupMenu / MacosSelect 下拉）的浮层背景色。
    pub menu_background: Hsla,
    /// 弹出菜单浮层的描边色。
    pub menu_border: Hsla,
    /// 弹出菜单内部分隔线的颜色。
    pub menu_separator: Hsla,
    pub shadow: Hsla,
    // Git status colors
    pub status_modified: Hsla,
    pub status_added: Hsla,
    pub status_deleted: Hsla,
    pub status_conflict: Hsla,
    /// Git「修改」的强调蓝：文件树变更文件名与编辑器行首色条用。
    /// 独立于 `status_modified`（VSCode 金黄徽标色）与 `accent`（主题强调色，
    /// ayu 系主题为橙黄），保证“修改 = 蓝色”在所有主题下成立。
    pub git_modified: Hsla,
}

impl UiTheme {
    pub fn transparent(&self) -> Hsla {
        gpui::transparent_black()
    }

    /// 浮层 hairline 描边：取 `text` 的低透明度。
    ///
    /// 暗色主题下 text 接近白，形成玻璃边缘的亮边反光；亮色主题下 text
    /// 接近黑，即自然的深色细线。侧边栏、island 卡片等浮层共用同一套
    /// 明暗取值，避免各自硬编码。
    pub fn hairline_color(&self, is_dark: bool) -> Hsla {
        self.text.opacity(if is_dark { 0.13 } else { 0.16 })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TerminalTheme {
    pub background: Hsla,
    pub foreground: Hsla,
    pub bright_foreground: Hsla,
    pub dim_foreground: Hsla,
    pub cursor: Hsla,
    pub selection_background: Hsla,
    pub ime_background: Hsla,
    pub ime_underline: Hsla,
    normal: [Hsla; 8],
    bright: [Hsla; 8],
    dim: [Hsla; 8],
    /// Pre-resolved 256-entry ANSI palette. Entries 0..=15 mirror the named
    /// colors (normal/bright); 16..=255 follow the standard xterm 6×6×6 cube
    /// and grayscale ramp. Built once at theme construction so that per-cell
    /// color conversion in the render path is an O(1) array lookup instead of
    /// recomputing the `Rgb -> Hsla` conversion for every indexed cell.
    indexed_palette: [Hsla; 256],
}

impl TerminalTheme {
    /// 返回与背景色相同的命名色列表。
    ///
    /// 这些颜色作为前景时会完全不可见（例如 ANSI 黑色文字落在同色背景上）。
    /// 少数上游官方主题本身即如此设计（见测试中的例外表），
    /// 加载时仅记录警告；其余情况应视为主题数据回归。
    pub fn visibility_issues(&self) -> Vec<&'static str> {
        let checks: [(&'static str, Hsla); 6] = [
            ("foreground", self.foreground),
            ("normal.black", self.normal[0]),
            ("normal.white", self.normal[7]),
            ("bright.black", self.bright[0]),
            ("cursor", self.cursor),
            ("selection_background", self.selection_background),
        ];
        checks
            .into_iter()
            .filter(|(_, color)| *color == self.background)
            .map(|(name, _)| name)
            .collect()
    }

    pub fn named_color(&self, named: NamedColor) -> Hsla {
        match named {
            NamedColor::Black => self.normal[0],
            NamedColor::Red => self.normal[1],
            NamedColor::Green => self.normal[2],
            NamedColor::Yellow => self.normal[3],
            NamedColor::Blue => self.normal[4],
            NamedColor::Magenta => self.normal[5],
            NamedColor::Cyan => self.normal[6],
            NamedColor::White => self.normal[7],
            NamedColor::BrightBlack => self.bright[0],
            NamedColor::BrightRed => self.bright[1],
            NamedColor::BrightGreen => self.bright[2],
            NamedColor::BrightYellow => self.bright[3],
            NamedColor::BrightBlue => self.bright[4],
            NamedColor::BrightMagenta => self.bright[5],
            NamedColor::BrightCyan => self.bright[6],
            NamedColor::BrightWhite => self.bright[7],
            NamedColor::Foreground => self.foreground,
            NamedColor::Background => self.background,
            NamedColor::Cursor => self.cursor,
            NamedColor::DimBlack => self.dim[0],
            NamedColor::DimRed => self.dim[1],
            NamedColor::DimGreen => self.dim[2],
            NamedColor::DimYellow => self.dim[3],
            NamedColor::DimBlue => self.dim[4],
            NamedColor::DimMagenta => self.dim[5],
            NamedColor::DimCyan => self.dim[6],
            NamedColor::DimWhite => self.dim[7],
            NamedColor::BrightForeground => self.bright_foreground,
            NamedColor::DimForeground => self.dim_foreground,
        }
    }

    /// Look up a pre-resolved entry of the 256-color ANSI palette.
    /// Used by the render path for `Indexed` colors, avoiding per-cell
    /// `Rgb -> Hsla` recomputation.
    pub fn indexed_color(&self, idx: u8) -> Hsla {
        self.indexed_palette[idx as usize]
    }

    /// Build the 256-entry palette from the theme's named colors and the
    /// standard xterm 6×6×6 color cube + grayscale ramp formulas.
    fn build_indexed_palette(normal: [Hsla; 8], bright: [Hsla; 8]) -> [Hsla; 256] {
        let mut palette = [gpui::transparent_black(); 256];
        // 0..=15: standard ANSI colors mirror the named normal/bright colors.
        palette[0..8].copy_from_slice(&normal);
        palette[8..16].copy_from_slice(&bright);
        // 16..=231: 6×6×6 color cube.
        for idx in 16..=231u16 {
            let i = idx - 16;
            let r = (i / 36) as u8;
            let g = ((i % 36) / 6) as u8;
            let b = (i % 6) as u8;
            let r = if r == 0 { 0 } else { r * 40 + 55 };
            let g = if g == 0 { 0 } else { g * 40 + 55 };
            let b = if b == 0 { 0 } else { b * 40 + 55 };
            let packed = (r as u32) << 16 | (g as u32) << 8 | b as u32;
            palette[idx as usize] = rgb(packed).into();
        }
        // 232..=255: grayscale ramp.
        for idx in 232..=255u16 {
            let gray = 8 + (idx - 232) as u8 * 10;
            let packed = (gray as u32) << 16 | (gray as u32) << 8 | gray as u32;
            palette[idx as usize] = rgb(packed).into();
        }
        palette
    }

    pub fn preview_colors(&self) -> [Hsla; 16] {
        [
            self.normal[0],
            self.normal[1],
            self.normal[2],
            self.normal[3],
            self.normal[4],
            self.normal[5],
            self.normal[6],
            self.normal[7],
            self.bright[0],
            self.bright[1],
            self.bright[2],
            self.bright[3],
            self.bright[4],
            self.bright[5],
            self.bright[6],
            self.bright[7],
        ]
    }

    /// Generate a highlight theme from terminal ANSI colors.
    pub fn to_highlight_theme(
        &self,
        name: &str,
        appearance: ThemeAppearance,
    ) -> Arc<HighlightTheme> {
        let palette = if appearance.is_dark() {
            SyntaxPalette::DARK
        } else {
            SyntaxPalette::LIGHT
        };

        let editor_bg = self.background;
        let editor_fg = self.foreground;
        let active_line = gpui::Hsla::from(gpui::Rgba::from(self.background).blend(
            if appearance.is_dark() {
                gpui::rgba(0xFFFFFF10)
            } else {
                gpui::rgba(0x0000000C)
            },
        ));

        Arc::new(HighlightTheme {
            name: name.to_string(),
            appearance,
            style: HighlightThemeStyle {
                editor_background: Some(editor_bg),
                editor_foreground: Some(editor_fg),
                editor_active_line: Some(active_line),
                editor_line_number: Some(self.dim_foreground),
                editor_active_line_number: Some(self.foreground),
                editor_invisible: Some(self.dim_foreground),
                status: StatusColors::default(),
                syntax: palette.to_syntax_colors(editor_fg),
            },
        })
    }
}

/// 一版语法配色所需的独立语义色（0xRRGGBB）。
///
/// 多个 tree-sitter capture 共用同一个语义色（例如 `keyword` / `preproc` /
/// `tag_doctype` 同色），所以这里只列独立色值，再由
/// [`SyntaxPalette::to_syntax_colors`] 展开成完整的 `SyntaxColors` ——
/// 避免 dark / light 两版各写一遍几十个字段。
struct SyntaxPalette {
    attribute: u32,
    boolean: u32,
    comment: u32,
    comment_doc: u32,
    constant: u32,
    constructor: u32,
    function: u32,
    hint: u32,
    keyword: u32,
    number: u32,
    /// Light 版的 `string_regex` / `string_special` 比 `number` 大 1
    /// （0xad6e26 vs 0xad6e25），疑似历史笔误；此处原样保留，以免引入视觉回归。
    regex: u32,
    operator: u32,
    predictive: u32,
    property: u32,
    bracket: u32,
    punctuation_special: u32,
    string: u32,
    text_code_span: u32,
}

impl SyntaxPalette {
    /// 近似 One Dark / gpui-component Default Dark。
    const DARK: Self = Self {
        attribute: 0x74ade8,
        boolean: 0xbf956a,
        comment: 0x5d636f,
        comment_doc: 0x878e98,
        constant: 0xdfc184,
        constructor: 0x73ade9,
        function: 0x73ade9,
        hint: 0x788ca6,
        keyword: 0xb477cf,
        number: 0xbf956a,
        regex: 0xbf956a,
        operator: 0x6eb4bf,
        predictive: 0x5a6a87,
        property: 0xd07277,
        bracket: 0xb2b9c6,
        punctuation_special: 0xb1574b,
        string: 0xa1c181,
        text_code_span: 0xe1d797,
    };

    /// 近似 One Light / gpui-component Default Light。
    const LIGHT: Self = Self {
        attribute: 0x5c78e2,
        boolean: 0xad6e25,
        comment: 0xa2a3a7,
        comment_doc: 0x7c7e86,
        constant: 0xc18401,
        constructor: 0x5c78e2,
        function: 0x5b79e3,
        hint: 0x7274a7,
        keyword: 0xa449ab,
        number: 0xad6e25,
        regex: 0xad6e26,
        operator: 0x3882b7,
        predictive: 0x9b9ec6,
        property: 0xd3604f,
        bracket: 0x4d4f52,
        punctuation_special: 0xb92b46,
        string: 0x649f57,
        text_code_span: 0x6f42c1,
    };

    /// 展开成完整的 `SyntaxColors`；`fg` 用于那几个「沿用前景色」的 capture。
    fn to_syntax_colors(&self, fg: Hsla) -> SyntaxColors {
        let c = |hex: u32| Some(ThemeStyle::color(rgb(hex).into()));
        let fg = || Some(ThemeStyle::color(fg));

        SyntaxColors {
            attribute: c(self.attribute),
            boolean: c(self.boolean),
            comment: c(self.comment),
            comment_doc: c(self.comment_doc),
            constant: c(self.constant),
            constructor: c(self.constructor),
            embedded: fg(),
            // VSCode renders markdown emphasis as italic / strong as bold
            // with the normal foreground color — not a separate hue.
            emphasis: Some(ThemeStyle::italic()),
            emphasis_strong: Some(ThemeStyle::bold()),
            enum_: c(self.operator),
            function: c(self.function),
            hint: c(self.hint),
            keyword: c(self.keyword),
            label: c(self.attribute),
            link_text: c(self.function),
            link_uri: c(self.operator),
            number: c(self.number),
            operator: c(self.operator),
            predictive: c(self.predictive),
            preproc: c(self.keyword),
            primary: fg(),
            property: c(self.property),
            punctuation: fg(),
            punctuation_bracket: c(self.bracket),
            punctuation_delimiter: c(self.bracket),
            punctuation_list_marker: c(self.property),
            punctuation_special: c(self.punctuation_special),
            string: c(self.string),
            string_escape: c(self.comment_doc),
            string_regex: c(self.regex),
            string_special: c(self.regex),
            string_special_symbol: c(self.regex),
            tag: c(self.attribute),
            tag_doctype: c(self.keyword),
            text_code_span: c(self.text_code_span),
            text_literal: c(self.string),
            title: c(self.property),
            type_: c(self.operator),
            variable: fg(),
            variable_special: c(self.boolean),
            variant: c(self.function),
        }
    }
}

#[derive(Clone, Debug)]
pub struct AppTheme {
    pub id: String,
    pub name: String,
    pub description: String,
    pub appearance: ThemeAppearance,
    pub ui: UiTheme,
    pub terminal: TerminalTheme,
    pub highlight_theme: Arc<HighlightTheme>,
}

impl std::ops::Deref for AppTheme {
    type Target = UiTheme;

    fn deref(&self) -> &Self::Target {
        &self.ui
    }
}

/// island 布局里窗口底色与卡片底色的最小对比度（浅色主题）。
///
/// 取 1.14 而不是「刚好能分辨」的 1.04：后者在浅色主题上只得到 `#FAFAFA`
/// 对 `#FFFFFF`（ΔL* ≈ 1.2），圆角和阴影都看不出来。Winc 自家浅色主题的
/// 帧 / 卡片差也是 1.14。
const ISLAND_FRAME_MIN_CONTRAST_LIGHT: f32 = 1.14;
/// 同上（深色主题）。压暗比浅色难——深色主题的底色本来就接近黑色，1.14
/// 会把不少主题的 frame 压成纯黑、丢掉色相（tokyo-night 要混 54% 黑）。
/// 1.08 时大多只需混 10~30%，frame 保留主题色相；Winc 深色主题也只取
/// 1.053。极黑主题（ayu-dark 等）压到纯黑也达不到时由边框与阴影补足。
const ISLAND_FRAME_MIN_CONTRAST_DARK: f32 = 1.08;

impl AppTheme {
    pub fn editor_background(&self) -> Hsla {
        self.highlight_theme
            .style
            .editor_background
            .unwrap_or(self.ui.panel_background)
    }

    /// 编辑器内部表面色（卡片 / 侧栏 / 浮层）：从 `editor_background` 派生，
    /// 不混用 `panel_background`——在 7 个内置主题里两者不同，直接取
    /// `panel_background` 会在编辑区里切出异色块。
    ///
    /// `contrast` 是相对 `editor_background` 的目标对比度（>1.0）：
    /// 暗色主题略提亮、亮色主题略压暗，保持同一色相。
    pub fn editor_surface(&self, contrast: f32) -> Hsla {
        let base = self.editor_background();
        let direction = if self.appearance.is_dark() {
            1.0
        } else {
            -1.0
        };
        step_surface_lightness(base, base, contrast.max(1.001), 0.004, direction)
    }

    /// 未选中终端面板的轻遮罩色。
    ///
    /// 用二分求出「把当前终端底色压暗到目标对比度」所需的黑色 alpha，
    /// 再夹在很窄的区间内：近黑主题需要更高透明度才能看得出遮罩，但
    /// 上限避免把终端文字一起压得太暗；亮色主题则只要很轻的一层。
    pub fn unselected_panel_mask(&self, base: Hsla) -> Hsla {
        let is_dark = self.appearance.is_dark();
        let target = if is_dark { 1.06 } else { 1.055 };
        let (min_alpha, max_alpha) = if is_dark { (0.10, 0.16) } else { (0.028, 0.05) };
        let black = gpui::black();
        let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
        for _ in 0..12 {
            let mid = (lo + hi) / 2.0;
            if contrast_ratio(base.blend(black.opacity(mid)), base) >= target {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        black.opacity(hi.clamp(min_alpha, max_alpha))
    }

    /// island 布局的窗口底色：终端、编辑器卡片四周与之间的留白，以及标题栏。
    /// 卡片本身的颜色一律不动。
    ///
    /// 从卡片色**往纯黑混合**派生——深色、浅色主题同向，frame 始终比卡片暗
    /// （Winc 的 `frame_bg` 与 IDEA island 均如此）。不能反向提亮卡片：终端
    /// 背景是终端配色的一部分，nvim 等 TUI 程序的颜色正确性依赖它保持主题原色。
    ///
    /// 基准取 `app_background`、`terminal.background`、`editor_background` 中
    /// **最暗**的那个：7 个内置主题的编辑区底色比窗口底色更暗（如
    /// catppuccin-mocha 的 `#181825` 对 `#1e1e2e`），以最暗卡片为基准求解，
    /// 与其余更亮的卡片的对比度自然只会更大。
    ///
    /// 混合比例用二分求解到目标对比度（深色 1.08 / 浅色 1.14）：29/31 内置
    /// 主题的终端背景与窗口背景相同，不派生出这层色差，圆角和间距加上去也
    /// 看不见卡片。极黑主题（如 flexoki-dark）压到纯黑也够不到目标时，由卡片
    /// 边框与阴影补足轮廓。
    pub fn island_frame_background(&self) -> Hsla {
        let base = [
            self.ui.app_background,
            self.terminal.background,
            self.editor_background(),
        ]
        .into_iter()
        .min_by(|a, b| {
            relative_luminance(*a)
                .partial_cmp(&relative_luminance(*b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(self.ui.app_background);
        let target = if self.appearance.is_dark() {
            ISLAND_FRAME_MIN_CONTRAST_DARK
        } else {
            ISLAND_FRAME_MIN_CONTRAST_LIGHT
        };
        mix_until_contrast(base, gpui::black(), target)
    }
}

/// 把 `color` 朝 `ink` 混合，直到它与自身原色的对比度达到 `target`。
///
/// 二分 12 次即可收敛到 1/4096，肉眼与 8 位色深都看不出差别。
/// 压到纯 `ink` 也达不到目标时返回纯 `ink`（对比度取可达的最大值）。
fn mix_until_contrast(color: Hsla, ink: Hsla, target: f32) -> Hsla {
    let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
    for _ in 0..12 {
        let mid = (lo + hi) / 2.0;
        if contrast_ratio(color.blend(ink.opacity(mid)), color) >= target {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    color.blend(ink.opacity(hi))
}

fn relative_luminance(color: Hsla) -> f32 {
    let rgba = gpui::Rgba::from(color);
    let linear = |c: f32| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(rgba.r) + 0.7152 * linear(rgba.g) + 0.0722 * linear(rgba.b)
}

fn contrast_ratio(a: Hsla, b: Hsla) -> f32 {
    let (x, y) = (relative_luminance(a), relative_luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// 按目标对比度调整明度，用于生成各主题一致的 Liquid Glass 受光梯度。
fn step_surface_lightness(
    color: Hsla,
    against: Hsla,
    min_ratio: f32,
    start: f32,
    direction: f32,
) -> Hsla {
    let mut delta = start;
    for _ in 0..40 {
        let candidate = Hsla {
            l: (color.l + direction * delta).clamp(0.0, 1.0),
            ..color
        };
        if contrast_ratio(candidate, against) >= min_ratio {
            return candidate;
        }
        delta += 0.004;
    }
    Hsla {
        l: (color.l + direction * delta).clamp(0.0, 1.0),
        ..color
    }
}

impl UiTheme {
    /// 面板级 Liquid Glass 表面：基于卡片底色做轻微竖向受光渐变。
    ///
    /// 与标签栏的小胶囊不同，面板面积很大；顶部只提亮一档、底部略沉，
    /// 避免大面积渐变产生色带或抢走编辑器 / 终端内容的注意力。
    pub fn liquid_glass_surface(&self, base: Hsla, is_dark: bool) -> gpui::Background {
        let (top_target, bottom_target) = if is_dark {
            (1.045, 1.035)
        } else {
            (1.020, 1.018)
        };
        let top = step_surface_lightness(base, base, top_target, 0.004, 1.0);
        let bottom = step_surface_lightness(base, base, bottom_target, 0.004, -1.0);
        gpui::linear_gradient(
            180.0,
            gpui::linear_color_stop(top, 0.0),
            gpui::linear_color_stop(bottom, 1.0),
        )
    }

    /// 面板级 Liquid Glass 的投影 + 顶部内侧受光 + 底部内侧暗边。
    ///
    /// `selected` 为真时投影更沉一档，让当前面板从分屏卡片里浮出来；
    /// 描边由调用方按需要单独设置（避免和内容区边框宽度耦合）。
    pub fn liquid_glass_shadows(&self, is_dark: bool, selected: bool) -> Vec<gpui::BoxShadow> {
        let white: Hsla = gpui::rgb(0xffffff).into();
        let black: Hsla = gpui::rgb(0x000000).into();
        let shadow = self.shadow;
        let near_alpha = match (is_dark, selected) {
            (true, true) => 0.42,
            (true, false) => 0.24,
            (false, true) => 0.20,
            (false, false) => 0.10,
        };
        let far_alpha = match (is_dark, selected) {
            (true, true) => 0.26,
            (true, false) => 0.14,
            (false, true) => 0.11,
            (false, false) => 0.055,
        };
        vec![
            // 近影收紧卡片轮廓
            gpui::BoxShadow {
                color: shadow.opacity(near_alpha),
                offset: gpui::point(px(0.0), px(2.0)),
                blur_radius: px(10.0),
                spread_radius: px(-2.0),
                inset: false,
            },
            // 远影柔和悬空
            gpui::BoxShadow {
                color: shadow.opacity(far_alpha),
                offset: gpui::point(px(0.0), px(12.0)),
                blur_radius: px(30.0),
                spread_radius: px(-8.0),
                inset: false,
            },
            // 顶部极轻受光边：亮色主题不能压成白亮描边，否则又变成
            // 「高亮边框」。只保留几乎不可察的玻璃边缘反光。
            gpui::BoxShadow {
                color: white.opacity(if is_dark { 0.05 } else { 0.14 }),
                offset: gpui::point(px(0.0), px(1.0)),
                blur_radius: px(0.0),
                spread_radius: px(0.0),
                inset: true,
            },
            // 顶部柔化薄雾
            gpui::BoxShadow {
                color: white.opacity(if is_dark { 0.02 } else { 0.06 }),
                offset: gpui::point(px(0.0), px(2.0)),
                blur_radius: px(2.0),
                spread_radius: px(0.0),
                inset: true,
            },
            // 底部内侧暗边：制造玻璃厚度
            gpui::BoxShadow {
                color: black.opacity(if is_dark { 0.20 } else { 0.055 }),
                offset: gpui::point(px(0.0), px(-1.5)),
                blur_radius: px(1.5),
                spread_radius: px(0.0),
                inset: true,
            },
        ]
    }
}

#[derive(Debug, Deserialize)]
struct ThemeBundleFile {
    themes: Vec<AppThemeFile>,
}

#[derive(Debug, Deserialize)]
struct AppThemeFile {
    id: String,
    name: String,
    description: String,
    appearance: ThemeAppearance,
    ui: UiThemeFile,
    terminal: TerminalThemeFile,
    #[serde(default, rename = "highlight")]
    highlight: Option<HighlightThemeStyle>,
}

#[derive(Debug, Deserialize)]
struct UiThemeFile {
    app_background: String,
    panel_background: String,
    elevated_background: String,
    overlay_background: String,
    title_bar_background: String,
    title_bar_hover: String,
    tab_bar_background: String,
    tab_active_background: String,
    tab_inactive_background: String,
    tab_hover_background: String,
    #[serde(default = "default_tab_active_border")]
    tab_active_border: String,
    border: String,
    border_strong: String,
    text: String,
    text_muted: String,
    text_subtle: String,
    icon: String,
    icon_muted: String,
    accent: String,
    accent_hover: String,
    accent_foreground: String,
    selection: String,
    drop_target: String,
    drop_target_border: String,
    success: String,
    success_background: String,
    success_foreground: String,
    warning: String,
    warning_background: String,
    error: String,
    error_background: String,
    error_foreground: String,
    notification_background: String,
    #[serde(default)]
    menu_background: Option<String>,
    #[serde(default)]
    menu_border: Option<String>,
    #[serde(default)]
    menu_separator: Option<String>,
    shadow: String,
    // Git status colors
    #[serde(default = "default_status_modified")]
    status_modified: String,
    #[serde(default = "default_status_added")]
    status_added: String,
    #[serde(default = "default_status_deleted")]
    status_deleted: String,
    #[serde(default = "default_status_conflict")]
    status_conflict: String,
    #[serde(default = "default_git_modified")]
    git_modified: String,
}

#[derive(Debug, Deserialize)]
struct TerminalThemeFile {
    background: String,
    foreground: String,
    bright_foreground: String,
    dim_foreground: String,
    cursor: String,
    selection_background: String,
    ime_background: String,
    ime_underline: String,
    normal: [String; 8],
    bright: [String; 8],
    dim: [String; 8],
}

#[derive(Clone)]
pub struct ThemeState {
    themes: Vec<AppTheme>,
    active_theme_id: SharedString,
    /// 当前主题的共享句柄。渲染路径用它替代 `cx.theme().clone()`，
    /// 避免每帧深拷贝 `id`/`name`/`description` 三个 String。
    active_theme: Arc<AppTheme>,
}

impl Global for ThemeState {}

pub trait ActiveTheme {
    fn theme(&self) -> &AppTheme;
    /// 共享句柄；需要把主题带过 `&mut cx` 边界时用它，克隆是 O(1)。
    fn theme_shared(&self) -> Arc<AppTheme>;
}

impl ActiveTheme for App {
    fn theme(&self) -> &AppTheme {
        ThemeState::global(self).active_theme()
    }

    fn theme_shared(&self) -> Arc<AppTheme> {
        ThemeState::global(self).active_theme_shared()
    }
}

pub fn init(cx: &mut App) {
    let themes = load_builtin_themes().expect("failed to load embedded builtin themes");
    let default_theme_id = default_theme_id(cx.window_appearance());
    // 主题 id 存在 settings.json 的 `theme.id`；空串表示跟随系统外观。
    // store 缺席时退回系统外观：测试与独立渲染组件会只初始化本类型。
    let preferred_theme_id = cx
        .try_global::<crate::settings::SettingsStore>()
        .and_then(|store| store.get::<crate::settings::ThemeContent>())
        .map(|theme| theme.id.clone())
        .filter(|theme_id| !theme_id.is_empty())
        .filter(|theme_id| themes.iter().any(|theme| theme.id == *theme_id));
    let active_theme_id = preferred_theme_id.unwrap_or_else(|| default_theme_id.to_string());
    let active_theme = Arc::new(
        themes
            .iter()
            .find(|theme| theme.id == active_theme_id)
            .unwrap_or_else(|| {
                themes
                    .first()
                    .expect("builtin themes should never be empty")
            })
            .clone(),
    );

    cx.set_global(ThemeState {
        themes,
        active_theme_id: active_theme_id.into(),
        active_theme,
    });
}

impl ThemeState {
    pub fn global(cx: &App) -> &Self {
        cx.global::<ThemeState>()
    }

    pub fn themes(cx: &App) -> &[AppTheme] {
        &Self::global(cx).themes
    }

    pub fn active_theme(&self) -> &AppTheme {
        self.active_theme.as_ref()
    }

    pub fn active_theme_shared(&self) -> Arc<AppTheme> {
        self.active_theme.clone()
    }

    pub fn active_theme_id(&self) -> &str {
        self.active_theme_id.as_ref()
    }

    pub fn set_active(theme_id: &str, cx: &mut App) -> bool {
        let Some(next_theme) = Self::themes(cx)
            .iter()
            .find(|theme| theme.id == theme_id)
            .cloned()
        else {
            return false;
        };
        let next_theme_id = next_theme.id.clone();

        let mut changed = false;
        {
            let state = cx.global_mut::<ThemeState>();
            if state.active_theme_id.as_ref() != next_theme_id {
                state.active_theme_id = next_theme_id.clone().into();
                state.active_theme = Arc::new(next_theme);
                changed = true;
            }
        }

        if changed {
            // 主题 id 与其它设置同源，写回 settings.json。
            if cx.try_global::<crate::settings::SettingsStore>().is_some() {
                crate::settings::SettingsStore::update_user(cx, |content| {
                    content.theme.id = next_theme_id.clone();
                });
            }
            cx.refresh_windows();
        }

        changed
    }

    /// 从设置 store 重新应用主题（热重载路径）。
    pub fn sync_from_settings(cx: &mut App) {
        let Some(preferred) = cx
            .try_global::<crate::settings::SettingsStore>()
            .and_then(|store| store.get::<crate::settings::ThemeContent>())
            .map(|theme| theme.id.clone())
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        let Some(next_theme) = Self::themes(cx)
            .iter()
            .find(|theme| theme.id == preferred)
            .cloned()
        else {
            return;
        };
        let next = next_theme.id.clone();
        // 先比较再取可变引用：`global_mut` 会无条件通知观察者。
        if cx.global::<ThemeState>().active_theme_id.as_ref() == next {
            return;
        }
        {
            let state = cx.global_mut::<ThemeState>();
            state.active_theme_id = next.into();
            state.active_theme = Arc::new(next_theme);
        }
        cx.refresh_windows();
    }
}

fn default_theme_id(appearance: WindowAppearance) -> &'static str {
    match appearance {
        WindowAppearance::Light | WindowAppearance::VibrantLight => "macos26-light",
        WindowAppearance::Dark | WindowAppearance::VibrantDark => "macos26-dark",
    }
}

/// 上游官方主题本身即如此的已知例外。
///
/// 新增主题若触发警告，应优先核对上游是否确有此设计；
/// 若是数据回归，请修复主题数据而不是加入本表。
const OFFICIAL_VISIBILITY_EXCEPTIONS: &[(&str, &str)] = &[
    // 官方 monokai 移植（alacritty/kitty）的 color0 即背景色
    ("monokai", "normal.black"),
    // 官方 kitty flexoki_light 的 color7 即纸色背景
    ("flexoki-light", "normal.white"),
    // 官方 Solarized Dark 的 bright black（base02）即背景色
    ("solarized-dark", "bright.black"),
    // 官方 night-owl 的 alacritty 移植 color0 即背景色
    ("night-owl", "normal.black"),
    // 官方 kitty flexoki_dark 的 color0 即墨黑背景
    ("flexoki-dark", "normal.black"),
    // 官方 alacritty gruvbox_light 的 color0 即纸色背景
    ("gruvbox-light", "normal.black"),
];

/// 测试用：把全部内置主题交给其它模块的配色断言遍历。
///
/// 不直接 `pub` 出去：运行时只该按 id 取单个主题，整表遍历是断言专用。
#[doc(hidden)]
pub fn load_builtin_themes_for_tests() -> Vec<AppTheme> {
    load_builtin_themes().expect("builtin themes must parse")
}

fn load_builtin_themes() -> anyhow::Result<Vec<AppTheme>> {
    let bundle: ThemeBundleFile =
        serde_json::from_str(include_str!("../../assets/themes/builtin.json"))?;
    bundle
        .themes
        .into_iter()
        .map(|theme_file| {
            let theme = AppTheme::try_from(theme_file)?;
            for name in theme.terminal.visibility_issues() {
                if OFFICIAL_VISIBILITY_EXCEPTIONS.contains(&(theme.id.as_str(), name)) {
                    // 上游官方主题本就如此设计，降级为 debug，避免每次启动都刷 WARN。
                    log::debug!(
                        "theme '{}' (official upstream design): {name} \
                         equals the background color",
                        theme.id
                    );
                } else {
                    log::warn!(
                        "theme '{}': {name} equals the background color \
                         and will be invisible when used as a foreground",
                        theme.id
                    );
                }
            }
            Ok(theme)
        })
        .collect()
}

fn parse_color(value: &str) -> anyhow::Result<Hsla> {
    let value = value.trim();
    let hex = value
        .strip_prefix('#')
        .or_else(|| value.strip_prefix("0x"))
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    if hex.len() != 6 && hex.len() != 8 {
        anyhow::bail!("invalid color literal '{value}': expected #RRGGBB or #RRGGBBAA");
    }
    let parsed = u32::from_str_radix(hex, 16)?;

    // Support both #RRGGBB and #RRGGBBAA.
    if hex.len() == 8 {
        let rgb_value = parsed >> 8;
        let alpha = (parsed & 0xFF) as f32 / 255.0;
        let mut color: Hsla = rgb(rgb_value).into();
        color.a = alpha;
        Ok(color)
    } else {
        Ok(rgb(parsed).into())
    }
}

fn default_status_modified() -> String {
    "#e2b93d".to_string()
}

fn default_status_added() -> String {
    "#4caf50".to_string()
}

fn default_status_deleted() -> String {
    "#f44336".to_string()
}

fn default_git_modified() -> String {
    "#4a9eda".to_string()
}

fn default_status_conflict() -> String {
    "#ff9800".to_string()
}

fn default_tab_active_border() -> String {
    "#FFFFFF1A".to_string()
}

impl UiThemeFile {
    /// 转换为 [`UiTheme`]，未在主题文件中声明的菜单颜色按外观回退到默认值
    /// （与历史硬编码行为一致，避免视觉变化）。
    fn into_ui_theme(self, appearance: ThemeAppearance) -> anyhow::Result<UiTheme> {
        let parse_opt = |value: Option<String>, default: Hsla| -> anyhow::Result<Hsla> {
            match value {
                Some(v) => parse_color(&v),
                None => Ok(default),
            }
        };
        Ok(UiTheme {
            app_background: parse_color(&self.app_background)?,
            panel_background: parse_color(&self.panel_background)?,
            elevated_background: parse_color(&self.elevated_background)?,
            overlay_background: parse_color(&self.overlay_background)?,
            title_bar_background: parse_color(&self.title_bar_background)?,
            title_bar_hover: parse_color(&self.title_bar_hover)?,
            tab_bar_background: parse_color(&self.tab_bar_background)?,
            tab_active_background: parse_color(&self.tab_active_background)?,
            tab_inactive_background: parse_color(&self.tab_inactive_background)?,
            tab_hover_background: parse_color(&self.tab_hover_background)?,
            tab_active_border: parse_color(&self.tab_active_border)?,
            border: parse_color(&self.border)?,
            border_strong: parse_color(&self.border_strong)?,
            text: parse_color(&self.text)?,
            text_muted: parse_color(&self.text_muted)?,
            text_subtle: parse_color(&self.text_subtle)?,
            icon: parse_color(&self.icon)?,
            icon_muted: parse_color(&self.icon_muted)?,
            accent: parse_color(&self.accent)?,
            accent_hover: parse_color(&self.accent_hover)?,
            accent_foreground: parse_color(&self.accent_foreground)?,
            selection: parse_color(&self.selection)?,
            drop_target: parse_color(&self.drop_target)?,
            drop_target_border: parse_color(&self.drop_target_border)?,
            success: parse_color(&self.success)?,
            success_background: parse_color(&self.success_background)?,
            success_foreground: parse_color(&self.success_foreground)?,
            warning: parse_color(&self.warning)?,
            warning_background: parse_color(&self.warning_background)?,
            error: parse_color(&self.error)?,
            error_background: parse_color(&self.error_background)?,
            error_foreground: parse_color(&self.error_foreground)?,
            notification_background: parse_color(&self.notification_background)?,
            menu_background: parse_opt(self.menu_background, default_menu_background(appearance))?,
            menu_border: parse_opt(self.menu_border, default_menu_border(appearance))?,
            menu_separator: parse_opt(self.menu_separator, default_menu_separator(appearance))?,
            shadow: parse_color(&self.shadow)?,
            status_modified: parse_color(&self.status_modified)?,
            status_added: parse_color(&self.status_added)?,
            status_deleted: parse_color(&self.status_deleted)?,
            status_conflict: parse_color(&self.status_conflict)?,
            git_modified: parse_color(&self.git_modified)?,
        })
    }
}

/// 菜单浮层背景色的默认值：深色取 macOS 系统菜单灰，浅色取纯白。
fn default_menu_background(appearance: ThemeAppearance) -> Hsla {
    if appearance.is_dark() {
        rgb(0x2C2C2E).into()
    } else {
        rgb(0xFFFFFF).into()
    }
}

/// 菜单浮层描边色的默认值：白色低透明度（深色 10% / 浅色 60%），
/// 与历史硬编码行为一致。
fn default_menu_border(appearance: ThemeAppearance) -> Hsla {
    let white: Hsla = rgb(0xFFFFFF).into();
    white.opacity(if appearance.is_dark() { 0.1 } else { 0.6 })
}

/// 菜单分隔线颜色的默认值。
fn default_menu_separator(appearance: ThemeAppearance) -> Hsla {
    if appearance.is_dark() {
        rgb(0x48484A).into()
    } else {
        rgb(0xE5E5EA).into()
    }
}

impl TryFrom<TerminalThemeFile> for TerminalTheme {
    type Error = anyhow::Error;

    fn try_from(value: TerminalThemeFile) -> anyhow::Result<Self> {
        let parse_array = |items: [String; 8]| -> anyhow::Result<[Hsla; 8]> {
            let [a, b, c, d, e, f, g, h] = items;
            Ok([
                parse_color(&a)?,
                parse_color(&b)?,
                parse_color(&c)?,
                parse_color(&d)?,
                parse_color(&e)?,
                parse_color(&f)?,
                parse_color(&g)?,
                parse_color(&h)?,
            ])
        };

        let normal = parse_array(value.normal)?;
        let bright = parse_array(value.bright)?;
        let dim = parse_array(value.dim)?;
        let indexed_palette = Self::build_indexed_palette(normal, bright);
        Ok(Self {
            background: parse_color(&value.background)?,
            foreground: parse_color(&value.foreground)?,
            bright_foreground: parse_color(&value.bright_foreground)?,
            dim_foreground: parse_color(&value.dim_foreground)?,
            cursor: parse_color(&value.cursor)?,
            selection_background: parse_color(&value.selection_background)?,
            ime_background: parse_color(&value.ime_background)?,
            ime_underline: parse_color(&value.ime_underline)?,
            normal,
            bright,
            dim,
            indexed_palette,
        })
    }
}

impl TryFrom<AppThemeFile> for AppTheme {
    type Error = anyhow::Error;

    fn try_from(value: AppThemeFile) -> anyhow::Result<Self> {
        let terminal: TerminalTheme = value.terminal.try_into()?;
        let appearance = value.appearance;
        let highlight_theme = match value.highlight {
            Some(style) => Arc::new(HighlightTheme {
                name: value.name.clone(),
                appearance,
                style,
            }),
            None => terminal.to_highlight_theme(&value.name, appearance),
        };
        Ok(Self {
            id: value.id,
            name: value.name,
            description: value.description,
            appearance,
            ui: value.ui.into_ui_theme(appearance)?,
            terminal,
            highlight_theme,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_themes_have_no_unexpected_visibility_issues() {
        let themes = load_builtin_themes().expect("builtin themes must parse");
        assert!(!themes.is_empty());
        let mut failures = Vec::new();
        for theme in &themes {
            for name in theme.terminal.visibility_issues() {
                if !OFFICIAL_VISIBILITY_EXCEPTIONS.contains(&(theme.id.as_str(), name)) {
                    failures.push(format!("{}: {name}", theme.id));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "unexpected visibility issues: {failures:?}"
        );
    }

    #[test]
    fn island_frame_contrasts_with_cards_in_all_builtin_themes() {
        let themes = load_builtin_themes().expect("builtin themes must parse");
        assert!(!themes.is_empty());
        for theme in &themes {
            let frame = theme.island_frame_background();
            // frame 必须比窗口原底色暗（或已到纯黑），不能反向提亮。
            assert!(
                relative_luminance(frame) <= relative_luminance(theme.ui.app_background),
                "{}: frame 不能比 app_background 亮",
                theme.id
            );
            // 可达对比度上限：最暗卡片色压到纯黑时的对比度。
            let base_lum = [
                theme.ui.app_background,
                theme.terminal.background,
                theme.editor_background(),
            ]
            .into_iter()
            .map(relative_luminance)
            .fold(f32::INFINITY, f32::min);
            let max = (base_lum + 0.05) / 0.05;
            let target = if theme.appearance.is_dark() {
                ISLAND_FRAME_MIN_CONTRAST_DARK
            } else {
                ISLAND_FRAME_MIN_CONTRAST_LIGHT
            };
            let expected = target.min(max);
            // 可达对比度有富余时不许压成纯黑：frame 要保留主题色相。
            if max > target + 0.02 {
                assert!(
                    relative_luminance(frame) > 0.0,
                    "{}: 对比度有富余（max {max:.3} > 目标 {target}），frame 不应压成纯黑",
                    theme.id
                );
            }
            for (name, card) in [
                ("app_background", theme.ui.app_background),
                ("terminal.background", theme.terminal.background),
                ("editor_background", theme.editor_background()),
            ] {
                let actual = contrast_ratio(frame, card);
                assert!(
                    actual >= expected - 0.03,
                    "{}: frame 与 {name} 对比度 {actual:.3} 不足（期望 ≥ {:.3}）",
                    theme.id,
                    expected
                );
            }
        }
    }

    #[test]
    fn island_frame_is_reachable_extremes() {
        // 纯白底：frame 应被压暗到达标对比度；纯黑底：压无可压，返回纯黑。
        let white = gpui::white();
        let frame = mix_until_contrast(white, gpui::black(), ISLAND_FRAME_MIN_CONTRAST_LIGHT);
        assert!(contrast_ratio(frame, white) >= ISLAND_FRAME_MIN_CONTRAST_LIGHT - 1e-3);
        let black = gpui::black();
        let frame = mix_until_contrast(black, gpui::black(), ISLAND_FRAME_MIN_CONTRAST_DARK);
        assert_eq!(contrast_ratio(frame, black), 1.0);
    }

    #[test]
    fn editor_surfaces_and_panel_mask_adapt_to_all_builtin_themes() {
        let themes = load_builtin_themes_for_tests();
        assert!(themes.len() >= 30);
        for theme in &themes {
            let base = theme.editor_background();
            for contrast in [1.04, 1.06, 1.08, 1.10] {
                let surface = theme.editor_surface(contrast);
                let actual = contrast_ratio(surface, base);
                // 亮色/暗色极端底色上允许接近纯黑/纯白后略欠一点。
                assert!(
                    actual >= contrast - 0.02,
                    "{}: editor_surface({contrast}) 实际对比度 {actual:.3}",
                    theme.id
                );
            }
            // 终端遮罩必须始终是半透明黑色且透明度受限，不能盖住文字。
            let term_bg = theme.terminal.background;
            let mask = theme.unselected_panel_mask(term_bg);
            assert!(
                mask.a >= 0.028 && mask.a <= 0.16,
                "{}: 未选中遮罩 alpha 超出范围 {:.3}",
                theme.id,
                mask.a
            );
            let masked = term_bg.blend(mask);
            assert!(
                contrast_ratio(masked, term_bg) > 1.01,
                "{}: 未选中遮罩对终端底色不可见",
                theme.id
            );
        }
    }

    #[test]
    fn builtin_themes_keep_muted_text_readable() {
        let themes = load_builtin_themes_for_tests();
        for app in &themes {
            let surfaces = [
                app.ui.app_background,
                app.ui.panel_background,
                app.editor_background(),
                app.editor_surface(1.06),
            ];
            for surface in surfaces {
                let ratio = contrast_ratio(app.ui.text_muted, surface);
                assert!(
                    ratio >= 4.45,
                    "{}: text_muted 对底色的对比度仅 {ratio:.2}（期望 ≥ 4.5）",
                    app.id
                );
            }
        }
    }

    #[test]
    fn liquid_glass_surface_and_shadows_adapt_to_all_themes() {
        let themes = load_builtin_themes_for_tests();
        assert!(themes.len() >= 30);
        for app in &themes {
            let is_dark = app.appearance.is_dark();
            let white = gpui::white();
            let black = gpui::black();
            for base in [
                app.ui.app_background,
                app.ui.panel_background,
                app.terminal.background,
            ] {
                let (top_target, bottom_target) = if is_dark {
                    (1.045, 1.035)
                } else {
                    (1.020, 1.018)
                };
                let top = step_surface_lightness(base, base, top_target, 0.004, 1.0);
                let bottom = step_surface_lightness(base, base, bottom_target, 0.004, -1.0);
                assert!(
                    top.l > bottom.l,
                    "{}: Liquid Glass 表面应顶部比底部亮",
                    app.id
                );
                // 亮色主题顶部可能撞到纯白；剩余情况必须达到目标对比度。
                if top != white || contrast_ratio(white, base) >= top_target {
                    assert!(
                        contrast_ratio(top, base) >= top_target - 1e-3,
                        "{}: 顶部受光不足",
                        app.id
                    );
                }
                if bottom != black || contrast_ratio(black, base) >= bottom_target {
                    assert!(
                        contrast_ratio(bottom, base) >= bottom_target - 1e-3,
                        "{}: 底部暗边不足",
                        app.id
                    );
                }
            }
            let selected = app.ui.liquid_glass_shadows(is_dark, true);
            let normal = app.ui.liquid_glass_shadows(is_dark, false);
            assert!(selected.iter().any(|s| s.inset));
            assert!(selected.iter().any(|s| !s.inset));
            assert!(
                selected[0].color.a > normal[0].color.a,
                "{}: 选中面板投影应略重于未选中",
                app.id
            );
        }
    }

    #[test]
    fn parse_color_rejects_invalid_hex() {
        // 长度错误必须显式报错，而不是被静默补零（#FFF 曾被解析为 #000FFF）
        assert!(parse_color("#FFF").is_err());
        assert!(parse_color("#FFFF").is_err());
        assert!(parse_color("#12345").is_err());
        assert!(parse_color("#1234567").is_err());
        assert!(parse_color("").is_err());
        assert!(parse_color("ZZZZZZ").is_err());
        assert!(parse_color("#000000").is_ok());
        assert!(parse_color("#00000000").is_ok());
        assert!(parse_color("  #ffaa00  ").is_ok());
    }

    #[test]
    fn parse_color_accepts_prefix_variants() {
        let a = parse_color("#10f0d0").unwrap();
        let b = parse_color("0x10F0D0").unwrap();
        let c = parse_color("10f0d0").unwrap();
        assert_eq!(a, b);
        assert_eq!(b, c);
        let alpha = parse_color("#10f0d080").unwrap();
        assert!((alpha.a - 0x80 as f32 / 255.0).abs() < f32::EPSILON);
    }
}
