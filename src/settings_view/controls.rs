//! macOS System Settings / Tahoe 风格原生基础控件。
//!
//! 遵循 Apple macOS Tahoe (HIG) 视觉规范并全面适配当前主题色：
//! - 区块层级：分组卡片不使用外边框，仅通过柔和的背景色差与 12px 同心圆角区分层次；
//!   相邻行之间仅保留极细的 1px 内缩分隔线
//! - 输入框：全圆角胶囊造型（`rounded_full()`），常态无描边、靠内凹底色区分；
//!   聚焦时呈现当前主题强调色（`theme.accent`）细边与柔和外发光焦点环
//! - 开关（Toggle）：34×19 胶囊轨道（开启态跟随 `theme.accent`）+ 15×15 圆形白色滑块
//! - 分段控制器（Segmented）：无边框柔和胶囊底槽 + 无边框浮起选中胶囊
//! - 弹窗按钮：macOS Tahoe 胶囊风格（危险操作跟随 `theme.error`，次级/主按钮跟随 `theme.accent`）

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, BoxShadow, Div, ElementId, Entity, Hsla, MouseButton, Point, SharedString,
    Window, div, px, rgb,
};

use crate::components::input::{EditorInput, InputState};
use crate::theme::UiTheme;

/// 设置页分组卡片背景色：不依赖外边框，仅以柔和底色差与窗口/弹窗底面拉开层次。
pub(crate) fn card_background(theme: UiTheme, is_dark: bool) -> Hsla {
    if is_dark {
        theme.text.opacity(0.055)
    } else {
        gpui::white().opacity(0.92)
    }
}

/// 仅用于侧边栏/标题栏结构分隔的极淡 hairline。
pub(crate) fn card_border(theme: UiTheme, is_dark: bool) -> Hsla {
    theme.text.opacity(if is_dark { 0.065 } else { 0.075 })
}

/// 卡片内相邻行分隔线。
pub(crate) fn row_divider(theme: UiTheme, is_dark: bool) -> Hsla {
    theme.text.opacity(if is_dark { 0.055 } else { 0.065 })
}

/// macOS 风格全圆角胶囊输入框（26px 高、无常态描边、内凹底色、聚焦蓝环）。
pub(crate) fn macos_input(
    state: &Entity<InputState>,
    window: &Window,
    cx: &App,
    theme: UiTheme,
    is_dark: bool,
) -> Div {
    macos_input_styled(state, window, cx, theme, is_dark, 26.0, 12.0, false)
}

/// macOS 风格全圆角胶囊密码输入框（带明文显隐切换）。
pub(crate) fn macos_input_password(
    state: &Entity<InputState>,
    window: &Window,
    cx: &App,
    theme: UiTheme,
    is_dark: bool,
) -> Div {
    macos_input_styled(state, window, cx, theme, is_dark, 26.0, 12.0, true)
}

/// macOS 风格行内超紧凑全圆角胶囊输入框（24px 高）。
pub(crate) fn macos_input_compact(
    state: &Entity<InputState>,
    window: &Window,
    cx: &App,
    theme: UiTheme,
    is_dark: bool,
) -> Div {
    macos_input_styled(state, window, cx, theme, is_dark, 24.0, 10.0, false)
}

#[allow(clippy::too_many_arguments)]
fn macos_input_styled(
    state: &Entity<InputState>,
    window: &Window,
    cx: &App,
    theme: UiTheme,
    is_dark: bool,
    height: f32,
    pad_x: f32,
    mask_toggle: bool,
) -> Div {
    let focused = state.read(cx).focus_handle.is_focused(window);
    let focus_accent = theme.accent;
    // 暗色用柔和黑半透明形成内凹槽，亮色用极淡灰底，不依赖边框即可清晰辨识输入区。
    let bg = if is_dark {
        gpui::black().opacity(0.28)
    } else {
        gpui::black().opacity(0.055)
    };

    let mut editor = EditorInput::new(state).small().transparent();
    if mask_toggle {
        editor = editor.mask_toggle();
    }

    div()
        .w_full()
        .h(px(height))
        .pl(px(pad_x))
        .pr(px(if mask_toggle { 6.0 } else { pad_x }))
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(if focused {
            focus_accent
        } else {
            gpui::transparent_black()
        })
        .when(focused, |this| {
            this.shadow(vec![BoxShadow {
                color: focus_accent.opacity(0.25),
                offset: Point::default(),
                blur_radius: px(0.0),
                spread_radius: px(2.0),
                inset: false,
            }])
        })
        .flex()
        .items_center()
        .child(div().flex_1().min_w_0().child(editor))
}

/// 带标题的设置分组：`标题` + `无边框圆角分组卡片`。
pub(crate) fn settings_section(
    title: impl Into<SharedString>,
    card: impl IntoElement,
    theme: UiTheme,
) -> Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .pl(px(4.0))
                .text_size(px(12.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(title.into()),
        )
        .child(card)
}

/// macOS 风格无边框圆角分组卡片：仅以背景色区分区块，相邻行之间插入极细内缩分隔线。
pub(crate) fn settings_card(rows: Vec<AnyElement>, theme: UiTheme, is_dark: bool) -> Div {
    let mut card = div()
        .w_full()
        .rounded(px(12.0))
        .bg(card_background(theme, is_dark))
        .flex()
        .flex_col();

    let total = rows.len();
    for (index, row) in rows.into_iter().enumerate() {
        card = card.child(row);
        if index + 1 < total {
            card = card.child(
                div()
                    .mx(px(12.0))
                    .h(px(1.0))
                    .bg(row_divider(theme, is_dark)),
            );
        }
    }
    card
}

/// 卡片内标准单行设置项：左侧标题（+ 可选副标题），右侧控件。
pub(crate) fn settings_row(
    title: impl Into<SharedString>,
    subtitle: Option<&str>,
    control: impl IntoElement,
    theme: UiTheme,
) -> AnyElement {
    let mut left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(1.5))
        .child(
            div()
                .text_size(px(12.5))
                .text_color(theme.text)
                .child(title.into()),
        );
    if let Some(sub) = subtitle {
        left = left.child(
            div()
                .text_size(px(11.0))
                .text_color(theme.text_muted)
                .child(sub.to_string()),
        );
    }

    div()
        .w_full()
        .min_h(px(38.0))
        .px(px(12.0))
        .py(px(6.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(left)
        .child(div().flex_shrink_0().child(control))
        .into_any_element()
}

/// 表单单行（macOS 紧凑横排）：左侧定宽标签 + 右侧自适应占满剩余宽度的输入区。
pub(crate) fn settings_form_row(
    label: impl Into<SharedString>,
    control: impl IntoElement,
    theme: UiTheme,
) -> AnyElement {
    div()
        .w_full()
        .min_h(px(38.0))
        .px(px(12.0))
        .py(px(5.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .child(
            div()
                .w(px(76.0))
                .flex_shrink_0()
                .text_size(px(12.5))
                .text_color(theme.text)
                .child(label.into()),
        )
        .child(div().flex_1().min_w_0().child(control))
        .into_any_element()
}

/// macOS 原生风格紧凑开关（34×19 胶囊 + 15×15 圆形白色滑块）。
pub(crate) fn macos_toggle(
    id: impl Into<ElementId>,
    checked: bool,
    theme: UiTheme,
    is_dark: bool,
    on_toggle: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let track_bg = if checked {
        theme.accent
    } else if is_dark {
        theme.text.opacity(0.18)
    } else {
        theme.text.opacity(0.16)
    };

    div()
        .id(id)
        .w(px(34.0))
        .h(px(19.0))
        .p(px(2.0))
        .rounded_full()
        .bg(track_bg)
        .cursor_pointer()
        .flex()
        .items_center()
        .when(checked, |this| this.justify_end())
        .when(!checked, |this| this.justify_start())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_toggle(window, cx);
        })
        .child(
            div()
                .size(px(15.0))
                .rounded_full()
                .bg(gpui::white())
                .shadow_sm(),
        )
        .into_any_element()
}

/// macOS Tahoe 风格无边框分段胶囊控制器。
pub(crate) fn macos_segmented<F>(
    id_prefix: &'static str,
    options: &[(&'static str, &'static str)],
    active_value: &str,
    theme: UiTheme,
    is_dark: bool,
    on_select: F,
) -> AnyElement
where
    F: Fn(&'static str, &mut Window, &mut App) + 'static,
{
    let on_select = Rc::new(on_select);
    let container_bg = if is_dark {
        gpui::black().opacity(0.24)
    } else {
        gpui::black().opacity(0.055)
    };
    let active_bg = if is_dark {
        theme.text.opacity(0.16)
    } else {
        gpui::white()
    };

    let mut container = div()
        .p(px(2.0))
        .rounded_full()
        .bg(container_bg)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.0));

    for (idx, (value, label)) in options.iter().enumerate() {
        let is_active = *value == active_value;
        let value = *value;
        let on_select = on_select.clone();
        container = container.child(
            div()
                .id((id_prefix, idx))
                .h(px(22.0))
                .px(px(10.0))
                .rounded_full()
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .font_weight(if is_active {
                    gpui::FontWeight::MEDIUM
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(if is_active {
                    theme.text
                } else {
                    theme.text_muted
                })
                .when(is_active, |this| {
                    this.bg(active_bg).when(!is_dark, |d| d.shadow_xs())
                })
                .when(!is_active, |this| {
                    this.hover(|style| style.text_color(theme.text))
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_select(value, window, cx);
                })
                .child(*label),
        );
    }

    container.into_any_element()
}

/// 外观模式（全部 / 浅色 / 深色）的迷你窗口视觉预览卡片。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppearancePreviewKind {
    Auto,
    Light,
    Dark,
}

pub(crate) fn appearance_preview_card(
    id: impl Into<ElementId>,
    kind: AppearancePreviewKind,
    label: &'static str,
    selected: bool,
    theme: UiTheme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let ring_color = theme.accent;
    let wallpaper_bg = gpui::linear_gradient(
        135.0,
        gpui::linear_color_stop(Hsla::from(rgb(0x134E9B)), 0.0),
        gpui::linear_color_stop(Hsla::from(rgb(0x0A2A5E)), 1.0),
    );

    let mini_window: AnyElement = match kind {
        AppearancePreviewKind::Light => render_mini_window_single(false),
        AppearancePreviewKind::Dark => render_mini_window_single(true),
        AppearancePreviewKind::Auto => render_mini_window_split(),
    };

    div()
        .id(id)
        .flex()
        .flex_col()
        .items_center()
        .gap(px(5.0))
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |ev, window, cx| {
            cx.stop_propagation();
            on_click(ev, window, cx);
        })
        .child(
            div()
                .p(px(2.0))
                .rounded(px(13.0))
                .border_2()
                .border_color(if selected {
                    ring_color
                } else {
                    gpui::transparent_black()
                })
                .child(
                    div()
                        .w(px(70.0))
                        .h(px(48.0))
                        .rounded(px(10.0))
                        .bg(wallpaper_bg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(mini_window),
                ),
        )
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(if selected {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(if selected {
                    theme.text
                } else {
                    theme.text_muted
                })
                .child(label),
        )
        .into_any_element()
}

fn render_mini_window_single(dark: bool) -> AnyElement {
    let win_bg = if dark {
        Hsla::from(rgb(0x1E2028))
    } else {
        Hsla::from(rgb(0xF2F3F7))
    };
    let pane_bg = if dark {
        Hsla::from(rgb(0x2C303B))
    } else {
        Hsla::from(rgb(0xFFFFFF))
    };

    div()
        .w(px(46.0))
        .h(px(32.0))
        .rounded(px(6.0))
        .bg(win_bg)
        .p(px(3.5))
        .flex()
        .flex_col()
        .gap(px(2.5))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.5))
                .child(div().size(px(3.5)).rounded_full().bg(rgb(0xFF5F57)))
                .child(div().size(px(3.5)).rounded_full().bg(rgb(0xFEBC2E)))
                .child(div().size(px(3.5)).rounded_full().bg(rgb(0x28C840))),
        )
        .child(div().w_full().h(px(9.0)).rounded(px(2.0)).bg(pane_bg))
        .child(
            div()
                .w_full()
                .flex_1()
                .flex()
                .flex_row()
                .gap(px(2.5))
                .child(div().flex_1().h_full().rounded(px(2.0)).bg(pane_bg))
                .child(div().flex_1().h_full().rounded(px(2.0)).bg(pane_bg)),
        )
        .into_any_element()
}

fn render_mini_window_split() -> AnyElement {
    div()
        .w(px(46.0))
        .h(px(32.0))
        .rounded(px(6.0))
        .overflow_hidden()
        .flex()
        .flex_row()
        .child(
            div()
                .w(px(23.0))
                .h_full()
                .bg(rgb(0xF2F3F7))
                .p(px(3.5))
                .flex()
                .flex_col()
                .gap(px(2.5))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(2.0))
                        .child(div().size(px(3.5)).rounded_full().bg(rgb(0xFF5F57)))
                        .child(div().size(px(3.5)).rounded_full().bg(rgb(0xFEBC2E)))
                        .child(div().size(px(3.5)).rounded_full().bg(rgb(0x28C840))),
                )
                .child(div().w_full().h(px(9.0)).rounded(px(2.0)).bg(gpui::white()))
                .child(div().w_full().flex_1().rounded(px(2.0)).bg(gpui::white())),
        )
        .child(
            div()
                .w(px(23.0))
                .h_full()
                .bg(rgb(0x1E2028))
                .p(px(3.5))
                .pt(px(9.5))
                .flex()
                .flex_col()
                .gap(px(2.5))
                .child(div().w_full().h(px(9.0)).rounded(px(2.0)).bg(rgb(0x2C303B)))
                .child(div().w_full().flex_1().rounded(px(2.0)).bg(rgb(0x2C303B))),
        )
        .into_any_element()
}

/// 无边框圆形步进按钮（`−` / `+`），用于字号与行高微调。
pub(crate) fn stepper_button(
    id: impl Into<ElementId>,
    label: &'static str,
    theme: UiTheme,
    is_dark: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .w(px(24.0))
        .h(px(24.0))
        .rounded_full()
        .bg(theme.text.opacity(if is_dark { 0.085 } else { 0.06 }))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(13.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text)
        .hover(move |style| style.bg(theme.text.opacity(if is_dark { 0.16 } else { 0.12 })))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |ev, window, cx| {
            cx.stop_propagation();
            on_click(ev, window, cx);
        })
        .child(label)
        .into_any_element()
}

/// 无边框快捷键键帽标签（如 `⌘ ,`）。
pub(crate) fn keycap(keys: &[&'static str], theme: UiTheme, is_dark: bool) -> AnyElement {
    let mut row = div().flex().flex_row().items_center().gap(px(4.0));
    for key in keys {
        row = row.child(
            div()
                .min_w(px(22.0))
                .h(px(22.0))
                .px(px(6.0))
                .rounded(px(6.0))
                .bg(theme.text.opacity(if is_dark { 0.09 } else { 0.065 }))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text)
                .child(*key),
        );
    }
    row.into_any_element()
}

/// 在柔和半透明底槽上使用的前景色：确保暗色主题下不过暗、亮色主题下不过亮。
pub(crate) fn tinted_label_color(color: Hsla, is_dark: bool) -> Hsla {
    if is_dark {
        Hsla {
            l: color.l.max(0.64),
            ..color
        }
    } else {
        Hsla {
            l: color.l.min(0.46),
            ..color
        }
    }
}

/// macOS Tahoe 弹窗主操作胶囊按钮（跟随当前主题 `theme.accent`）。
pub(crate) fn macos_primary_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    theme: UiTheme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let bg = theme.accent;
    let hover_bg = theme.accent_hover;
    div()
        .id(id)
        .h(px(28.0))
        .min_w(px(64.0))
        .px(px(16.0))
        .rounded_full()
        .bg(bg)
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(12.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.accent_foreground)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |ev, window, cx| {
            cx.stop_propagation();
            on_click(ev, window, cx);
        })
        .child(label.into())
        .into_any_element()
}

/// macOS Tahoe 弹窗次级胶囊按钮（柔和主题强调色底槽 + 主题强调色文字，对应「取消」）。
pub(crate) fn macos_secondary_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    theme: UiTheme,
    is_dark: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let accent = theme.accent;
    let bg = accent.opacity(if is_dark { 0.16 } else { 0.10 });
    let hover_bg = accent.opacity(if is_dark { 0.25 } else { 0.17 });
    let text_color = tinted_label_color(accent, is_dark);
    div()
        .id(id)
        .h(px(28.0))
        .min_w(px(64.0))
        .px(px(15.0))
        .rounded_full()
        .bg(bg)
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(12.5))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(text_color)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |ev, window, cx| {
            cx.stop_propagation();
            on_click(ev, window, cx);
        })
        .child(label.into())
        .into_any_element()
}

/// macOS Tahoe 弹窗危险操作胶囊按钮（跟随 `theme.error`，对应「删除主机…」）。
pub(crate) fn macos_destructive_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    theme: UiTheme,
    is_dark: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let danger = theme.error;
    let bg = danger.opacity(if is_dark { 0.16 } else { 0.10 });
    let hover_bg = danger.opacity(if is_dark { 0.25 } else { 0.17 });
    let text_color = tinted_label_color(danger, is_dark);
    div()
        .id(id)
        .h(px(28.0))
        .px(px(13.0))
        .rounded_full()
        .bg(bg)
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .text_size(px(12.5))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(text_color)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |ev, window, cx| {
            cx.stop_propagation();
            on_click(ev, window, cx);
        })
        .child(
            gpui::svg()
                .size(px(12.5))
                .path("icons/trash.svg")
                .text_color(text_color),
        )
        .child(label.into())
        .into_any_element()
}

/// 行内紧凑强调色胶囊按钮（24px 高，跟随 `theme.accent`，对应端口转发行的「添加」按钮）。
pub(crate) fn macos_inline_accent_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    theme: UiTheme,
    is_dark: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let accent = theme.accent;
    let bg = accent.opacity(if is_dark { 0.16 } else { 0.10 });
    let hover_bg = accent.opacity(if is_dark { 0.26 } else { 0.18 });
    let text_color = tinted_label_color(accent, is_dark);
    div()
        .id(id)
        .h(px(24.0))
        .px(px(10.0))
        .rounded_full()
        .bg(bg)
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .text_size(px(11.5))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(text_color)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |ev, window, cx| {
            cx.stop_propagation();
            on_click(ev, window, cx);
        })
        .child(label.into())
        .into_any_element()
}
