//! macOS 设置窗口各二级页面内容渲染。
//!
//! 重点承载从侧边栏迁移过来的「主题」与「字体」设置，同时完整对接
//! `SettingsContent` 中已有的终端、编辑器、Vim、Markdown 配置项。

use gpui::prelude::*;
use gpui::{AnyElement, Context, MouseButton, Window, div, px};

use crate::assets::Icon;
use crate::components::input::EditorInput;
use crate::settings::{
    EditorContent, FontState, MarkdownContent, SettingsStore, TerminalContent, UpdateContent,
    VimContent,
};
use crate::theme::{ActiveTheme, ThemeAppearance, ThemeState};
use crate::updater::{CheckTrigger, UpdateStatus};

use super::controls::{
    AppearancePreviewKind, appearance_preview_card, card_background, keycap,
    macos_inline_accent_button, macos_input, macos_segmented, macos_toggle, settings_card,
    settings_row, settings_section, stepper_button,
};
use super::{SettingsPage, SettingsWindow, ThemeAppearanceFilter};

impl SettingsWindow {
    pub(super) fn render_active_page(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.history.current() {
            SettingsPage::RemoteHosts => self.render_remote_hosts_page(window, cx),
            SettingsPage::Keychain => self.render_keychain_page(window, cx),
            SettingsPage::Themes => self.render_themes_page(window, cx),
            SettingsPage::General => self.render_general_page(cx),
            SettingsPage::Terminal => self.render_terminal_page(window, cx),
            SettingsPage::Editor => self.render_editor_page(window, cx),
            SettingsPage::Markdown => self.render_markdown_page(window, cx),
            SettingsPage::Shortcuts => self.render_shortcuts_page(cx),
            SettingsPage::Developer => self.render_developer_page(cx),
        }
    }

    // ============================== 主题页 ==============================

    fn render_themes_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let active_theme_id = ThemeState::global(cx).active_theme_id().to_string();
        let active_theme_name = cx.theme().name.clone();
        let active_appearance = if is_dark { "深色" } else { "浅色" };
        let filter = self.theme_appearance_filter;

        // 1. 外观筛选卡片（复刻截图顶部 Color scheme 预览卡片）
        let preview_row = div()
            .w_full()
            .px(px(16.0))
            .py(px(14.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.text_muted)
                    .child("配色方案筛选"),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(14.0))
                    .child(appearance_preview_card(
                        "theme-filter-all",
                        AppearancePreviewKind::Auto,
                        "全部",
                        filter == ThemeAppearanceFilter::All,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.theme_appearance_filter = ThemeAppearanceFilter::All;
                            cx.notify();
                        }),
                    ))
                    .child(appearance_preview_card(
                        "theme-filter-light",
                        AppearancePreviewKind::Light,
                        "浅色",
                        filter == ThemeAppearanceFilter::Light,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.theme_appearance_filter = ThemeAppearanceFilter::Light;
                            cx.notify();
                        }),
                    ))
                    .child(appearance_preview_card(
                        "theme-filter-dark",
                        AppearancePreviewKind::Dark,
                        "深色",
                        filter == ThemeAppearanceFilter::Dark,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.theme_appearance_filter = ThemeAppearanceFilter::Dark;
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element();

        let active_summary_row = settings_row(
            "当前激活主题",
            Some("点击下方任意主题即可实时预览并自动保存"),
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .size(px(10.0))
                        .rounded_full()
                        .bg(theme.accent),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(format!("{active_theme_name} · {active_appearance}")),
                ),
            theme,
        );

        let appearance_section = settings_section(
            "外观",
            settings_card(vec![preview_row, active_summary_row], theme, is_dark),
            theme,
        );

        // 2. 主题搜索 + 主题网格卡片
        let theme_search_focused = self
            .theme_search_input
            .read(cx)
            .focus_handle
            .is_focused(window);
        let has_theme_query = !self.theme_search_query.is_empty();
        let theme_search_bar = div()
            .w_full()
            .h(px(28.0))
            .px(px(11.0))
            .rounded_full()
            .bg(if is_dark {
                theme.text.opacity(0.07)
            } else {
                gpui::black().opacity(0.055)
            })
            .border_1()
            .border_color(if theme_search_focused {
                theme.accent
            } else {
                gpui::transparent_black()
            })
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                gpui::svg()
                    .size(px(12.5))
                    .path(Icon::MagnifyingGlass.path())
                    .text_color(theme.text_muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(EditorInput::new(&self.theme_search_input).small().transparent()),
            )
            .when(has_theme_query, |this| {
                this.child(
                    div()
                        .id("clear-theme-search")
                        .size(px(16.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.theme_search_query.clear();
                            this.theme_search_input.update(cx, |input, cx| {
                                input.set_text(String::new(), cx);
                            });
                            cx.notify();
                        }))
                        .child(
                            gpui::svg()
                                .size(px(13.0))
                                .path(Icon::XmarkCircleFill.path())
                                .text_color(theme.text_muted),
                        ),
                )
            });

        let query_lower = self.theme_search_query.trim().to_lowercase();
        let filtered: Vec<_> = ThemeState::themes(cx)
            .iter()
            .filter(|item| match filter {
                ThemeAppearanceFilter::All => true,
                ThemeAppearanceFilter::Light => item.appearance == ThemeAppearance::Light,
                ThemeAppearanceFilter::Dark => item.appearance == ThemeAppearance::Dark,
            })
            .filter(|item| {
                if query_lower.is_empty() {
                    return true;
                }
                item.name.to_lowercase().contains(&query_lower)
                    || item.description.to_lowercase().contains(&query_lower)
                    || item.id.to_lowercase().contains(&query_lower)
            })
            .map(|item| {
                (
                    item.id.clone(),
                    item.name.clone(),
                    item.description.clone(),
                    item.appearance,
                    item.ui.accent,
                    item.terminal.background,
                    item.terminal.foreground,
                    item.terminal.preview_colors(),
                )
            })
            .collect();

        let count_label = format!("内置主题（{}）", filtered.len());
        let mut grid = div().w_full().flex().flex_col().gap(px(8.0));

        if filtered.is_empty() {
            grid = grid.child(
                div()
                    .w_full()
                    .py(px(28.0))
                    .rounded(px(12.0))
                    .bg(card_background(theme, is_dark))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.0))
                    .text_color(theme.text_muted)
                    .child("没有匹配的主题"),
            );
        } else {
            // 两列网格排布，每行两张主题预览卡片
            for (row_idx, pair) in filtered.chunks(2).enumerate() {
                let mut row = div()
                    .id(("theme-grid-row", row_idx))
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(10.0));
                for (
                    col_idx,
                    (id, name, desc, appearance, accent, term_bg, term_fg, preview_colors),
                ) in pair.iter().enumerate()
                {
                    let is_active = *id == active_theme_id;
                    let theme_id = id.clone();
                    let ring_color = theme.accent;

                    let swatch_strip = div().flex().flex_row().gap(px(2.5)).children(
                        preview_colors[..8].iter().copied().map(|color| {
                            div()
                                .w(px(10.0))
                                .h(px(10.0))
                                .rounded(px(2.5))
                                .bg(color)
                        }),
                    );

                    let card = div()
                        .id(("settings-theme-card", row_idx * 2 + col_idx))
                        .flex_1()
                        .min_w_0()
                        .p(px(11.0))
                        .rounded(px(12.0))
                        .bg(card_background(theme, is_dark))
                        .border_2()
                        .border_color(if is_active {
                            ring_color
                        } else {
                            gpui::transparent_black()
                        })
                        .cursor_pointer()
                        .hover(move |style| {
                            if is_active {
                                style
                            } else {
                                style.bg(theme.text.opacity(if is_dark { 0.085 } else { 0.06 }))
                            }
                        })
                        .on_click(move |_, _window, cx| {
                            ThemeState::set_active(&theme_id, cx);
                        })
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        // 迷你终端预览条
                        .child(
                            div()
                                .w_full()
                                .h(px(34.0))
                                .px(px(8.0))
                                .rounded(px(7.0))
                                .bg(*term_bg)
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(5.0))
                                        .child(div().size(px(8.0)).rounded_full().bg(*accent))
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(*term_fg)
                                                .child("$ deepterm"),
                                        ),
                                )
                                .child(swatch_strip),
                        )
                        // 标题 + 标签
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .text_size(px(12.5))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.text)
                                                .child(name.clone()),
                                        )
                                        .child(if is_active {
                                            div()
                                                .px(px(7.0))
                                                .h(px(18.0))
                                                .rounded_full()
                                                .bg(ring_color)
                                                .flex()
                                                .items_center()
                                                .text_size(px(10.0))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.accent_foreground)
                                                .child("当前")
                                        } else {
                                            div()
                                                .px(px(6.0))
                                                .h(px(18.0))
                                                .rounded_full()
                                                .bg(theme.text.opacity(0.06))
                                                .flex()
                                                .items_center()
                                                .text_size(px(10.0))
                                                .text_color(theme.text_muted)
                                                .child(if appearance.is_dark() {
                                                    "深色"
                                                } else {
                                                    "浅色"
                                                })
                                        }),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .h(px(16.0))
                                        .overflow_hidden()
                                        .text_size(px(11.0))
                                        .text_color(theme.text_muted)
                                        .child(desc.clone()),
                                ),
                        );

                    row = row.child(card);
                }
                if pair.len() == 1 {
                    row = row.child(div().flex_1());
                }
                grid = grid.child(row);
            }
        }

        let themes_section = settings_section(
            count_label,
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(theme_search_bar)
                .child(grid),
            theme,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(appearance_section)
            .child(themes_section)
            .into_any_element()
    }

    // ============================== 终端页 ==============================

    fn render_terminal_page(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().ui;
        let term_theme = cx.theme().terminal;
        let is_dark = cx.theme().appearance.is_dark();
        let error_color = theme.error;
        let font = FontState::global(cx).settings.clone();
        let terminal = cx
            .try_global::<SettingsStore>()
            .and_then(|s| s.get::<TerminalContent>())
            .cloned()
            .unwrap_or_default();

        // 终端字号控制：- / 输入框 / +
        let term_size_control = div()
            .flex()
            .flex_col()
            .items_end()
            .gap(px(3.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(stepper_button(
                        "term-font-size-dec",
                        "−",
                        theme,
                        is_dark,
                        cx.listener(|this, _, _, cx| this.nudge_terminal_font_size(-1.0, cx)),
                    ))
                    .child(
                        div()
                            .w(px(62.0))
                            .child(macos_input(&self.font_size_input, window, cx, theme, is_dark)),
                    )
                    .child(stepper_button(
                        "term-font-size-inc",
                        "+",
                        theme,
                        is_dark,
                        cx.listener(|this, _, _, cx| this.nudge_terminal_font_size(1.0, cx)),
                    )),
            )
            .when(!self.font_size_valid, |d| {
                d.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(error_color)
                        .child("范围须在 6 – 72 之间"),
                )
            });

        // 行高控制：- / 输入框 / +
        let line_height_control = div()
            .flex()
            .flex_col()
            .items_end()
            .gap(px(3.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(stepper_button(
                        "term-lh-dec",
                        "−",
                        theme,
                        is_dark,
                        cx.listener(|this, _, _, cx| this.nudge_line_height(-0.1, cx)),
                    ))
                    .child(
                        div()
                            .w(px(62.0))
                            .child(macos_input(&self.line_height_input, window, cx, theme, is_dark)),
                    )
                    .child(stepper_button(
                        "term-lh-inc",
                        "+",
                        theme,
                        is_dark,
                        cx.listener(|this, _, _, cx| this.nudge_line_height(0.1, cx)),
                    )),
            )
            .when(!self.line_height_valid, |d| {
                d.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(error_color)
                        .child("范围须在 0.8 – 3.0 之间"),
                )
            });

        // 实时终端字体预览条
        let term_preview = div()
            .w_full()
            .px(px(14.0))
            .py(px(12.0))
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(8.0))
                    .bg(term_theme.background)
                    .font_family(font.terminal_font_family.clone())
                    .font_weight(gpui::FontWeight(font.terminal_font_weight))
                    .text_size(px(font.terminal_font_size.clamp(10.0, 28.0)))
                    .line_height(gpui::relative(font.terminal_line_height))
                    .text_color(term_theme.foreground)
                    .child("➜  deepterm git:(main) cargo test --lib  # 0123456789"),
            )
            .into_any_element();

        let terminal_font_section = settings_section(
            "终端字体",
            settings_card(
                vec![
                    settings_row(
                        "字体族",
                        Some("应用于所有终端标签与分屏"),
                        div().w(px(210.0)).child(self.font_select.clone()),
                        theme,
                    ),
                    settings_row(
                        "字重",
                        None,
                        div().w(px(150.0)).child(self.weight_select.clone()),
                        theme,
                    ),
                    settings_row("字体大小 (px)", None, term_size_control, theme),
                    settings_row("行高倍率", None, line_height_control, theme),
                    term_preview,
                ],
                theme,
                is_dark,
            ),
            theme,
        );

        let cursor_control = macos_segmented(
            "terminal-cursor-shape",
            &[("bar", "竖线"), ("block", "方块"), ("underline", "下划线")],
            &terminal.cursor_shape,
            theme,
            is_dark,
            |value, _window, cx| {
                SettingsStore::update_user(cx, |content| {
                    content.terminal.cursor_shape = value.to_string();
                });
            },
        );

        let scrollback_value = match terminal.scrollback_lines {
            0..=5_000 => "5000",
            5_001..=20_000 => "10000",
            20_001..=60_000 => "50000",
            _ => "100000",
        };
        let scrollback_control = macos_segmented(
            "terminal-scrollback",
            &[
                ("5000", "5K"),
                ("10000", "10K"),
                ("50000", "50K"),
                ("100000", "100K"),
            ],
            scrollback_value,
            theme,
            is_dark,
            |value, _window, cx| {
                if let Ok(lines) = value.parse::<usize>() {
                    SettingsStore::update_user(cx, |content| {
                        content.terminal.scrollback_lines = lines;
                    });
                }
            },
        );

        let behavior_section = settings_section(
            "终端行为",
            settings_card(
                vec![
                    settings_row(
                        "光标样式",
                        Some("新建与现有终端会话的默认光标外观"),
                        cursor_control,
                        theme,
                    ),
                    settings_row(
                        "回滚缓冲区行数",
                        Some(&format!("当前保存最近 {} 行输出", terminal.scrollback_lines)),
                        scrollback_control,
                        theme,
                    ),
                ],
                theme,
                is_dark,
            ),
            theme,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(terminal_font_section)
            .child(behavior_section)
            .into_any_element()
    }

    // ============================== 编辑器页 ==============================

    fn render_editor_page(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let error_color = theme.error;
        let font = FontState::global(cx).settings.clone();
        let editor = cx
            .try_global::<SettingsStore>()
            .and_then(|s| s.get::<EditorContent>())
            .cloned()
            .unwrap_or_default();
        let vim = cx
            .try_global::<SettingsStore>()
            .and_then(|s| s.get::<VimContent>())
            .cloned()
            .unwrap_or_default();

        let editor_size_control = div()
            .flex()
            .flex_col()
            .items_end()
            .gap(px(3.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(stepper_button(
                        "editor-font-size-dec",
                        "−",
                        theme,
                        is_dark,
                        cx.listener(|this, _, _, cx| this.nudge_editor_font_size(-1.0, cx)),
                    ))
                    .child(
                        div()
                            .w(px(62.0))
                            .child(macos_input(&self.editor_size_input, window, cx, theme, is_dark)),
                    )
                    .child(stepper_button(
                        "editor-font-size-inc",
                        "+",
                        theme,
                        is_dark,
                        cx.listener(|this, _, _, cx| this.nudge_editor_font_size(1.0, cx)),
                    )),
            )
            .when(!self.editor_size_valid, |d| {
                d.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(error_color)
                        .child("范围须在 6 – 72 之间"),
                )
            });

        let editor_preview = div()
            .w_full()
            .px(px(14.0))
            .py(px(12.0))
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(8.0))
                    .bg(cx.theme().editor_background())
                    .font_family(font.editor_font_family.clone())
                    .font_weight(gpui::FontWeight(font.editor_font_weight))
                    .text_size(px(font.editor_font_size.clamp(10.0, 28.0)))
                    .text_color(theme.text)
                    .child("fn main() -> anyhow::Result<()> { println!(\"Hello DeepTerm\"); Ok(()) }"),
            )
            .into_any_element();

        let editor_font_section = settings_section(
            "编辑器字体",
            settings_card(
                vec![
                    settings_row(
                        "字体族",
                        Some("独立于终端字体，作用于内置代码编辑器"),
                        div().w(px(210.0)).child(self.editor_font_select.clone()),
                        theme,
                    ),
                    settings_row(
                        "字重",
                        None,
                        div().w(px(150.0)).child(self.editor_weight_select.clone()),
                        theme,
                    ),
                    settings_row("字体大小 (px)", None, editor_size_control, theme),
                    editor_preview,
                ],
                theme,
                is_dark,
            ),
            theme,
        );

        let tab_size_str = match editor.tab_size {
            2 => "2",
            8 => "8",
            _ => "4",
        };

        let editor_section = settings_section(
            "编辑器行为",
            settings_card(
                vec![
                    settings_row(
                        "光标样式",
                        None,
                        macos_segmented(
                            "editor-cursor",
                            &[("bar", "竖线"), ("block", "方块"), ("underline", "下划线")],
                            &editor.cursor_shape,
                            theme,
                            is_dark,
                            |value, _, cx| {
                                SettingsStore::update_user(cx, |c| {
                                    c.editor.cursor_shape = value.to_string();
                                });
                            },
                        ),
                        theme,
                    ),
                    settings_row(
                        "光标闪烁",
                        None,
                        macos_toggle("editor-blink", editor.cursor_blink, theme, is_dark, |_, cx| {
                            SettingsStore::update_user(cx, |c| c.editor.cursor_blink = !c.editor.cursor_blink);
                        }),
                        theme,
                    ),
                    settings_row(
                        "自动换行 (Soft Wrap)",
                        None,
                        macos_toggle("editor-wrap", editor.soft_wrap, theme, is_dark, |_, cx| {
                            SettingsStore::update_user(cx, |c| c.editor.soft_wrap = !c.editor.soft_wrap);
                        }),
                        theme,
                    ),
                    settings_row(
                        "缩进宽度",
                        None,
                        macos_segmented(
                            "editor-tab-size",
                            &[("2", "2 空格"), ("4", "4 空格"), ("8", "8 空格")],
                            tab_size_str,
                            theme,
                            is_dark,
                            |value, _, cx| {
                                if let Ok(size) = value.parse::<usize>() {
                                    SettingsStore::update_user(cx, |c| c.editor.tab_size = size);
                                }
                            },
                        ),
                        theme,
                    ),
                    settings_row(
                        "显示行号",
                        None,
                        macos_toggle("editor-line-num", editor.line_number, theme, is_dark, |_, cx| {
                            SettingsStore::update_user(cx, |c| c.editor.line_number = !c.editor.line_number);
                        }),
                        theme,
                    ),
                    settings_row(
                        "代码折叠",
                        None,
                        macos_toggle("editor-folding", editor.folding, theme, is_dark, |_, cx| {
                            SettingsStore::update_user(cx, |c| c.editor.folding = !c.editor.folding);
                        }),
                        theme,
                    ),
                    settings_row(
                        "缩进参考线",
                        None,
                        macos_toggle("editor-indent-guides", editor.indent_guides, theme, is_dark, |_, cx| {
                            SettingsStore::update_user(cx, |c| c.editor.indent_guides = !c.editor.indent_guides);
                        }),
                        theme,
                    ),
                ],
                theme,
                is_dark,
            ),
            theme,
        );

        let vim_section = settings_section(
            "Vim 模式",
            settings_card(
                vec![
                    settings_row(
                        "启用 Vim 键位",
                        Some("在内置代码编辑器中使用 Vim 模式与操作"),
                        macos_toggle("vim-enabled", vim.enabled, theme, is_dark, |_, cx| {
                            SettingsStore::update_user(cx, |c| c.vim.enabled = !c.vim.enabled);
                        }),
                        theme,
                    ),
                    settings_row(
                        "默认模式",
                        None,
                        macos_segmented(
                            "vim-default-mode",
                            &[("normal", "Normal"), ("insert", "Insert")],
                            &vim.default_mode,
                            theme,
                            is_dark,
                            |value, _, cx| {
                                SettingsStore::update_user(cx, |c| {
                                    c.vim.default_mode = value.to_string();
                                });
                            },
                        ),
                        theme,
                    ),
                    settings_row(
                        "相对行号",
                        None,
                        macos_toggle(
                            "vim-relative-lines",
                            vim.relative_line_numbers,
                            theme,
                            is_dark,
                            |_, cx| {
                                SettingsStore::update_user(cx, |c| {
                                    c.vim.relative_line_numbers = !c.vim.relative_line_numbers;
                                });
                            },
                        ),
                        theme,
                    ),
                ],
                theme,
                is_dark,
            ),
            theme,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(editor_font_section)
            .child(editor_section)
            .child(vim_section)
            .into_any_element()
    }

    // ============================== Markdown 页 ==============================

    fn render_markdown_page(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let error_color = theme.error;
        let font = FontState::global(cx).settings.clone();
        let md = cx
            .try_global::<SettingsStore>()
            .and_then(|s| s.get::<MarkdownContent>())
            .cloned()
            .unwrap_or_default();

        let md_size_control = div()
            .flex()
            .flex_col()
            .items_end()
            .gap(px(3.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(stepper_button(
                        "md-font-size-dec",
                        "−",
                        theme,
                        is_dark,
                        cx.listener(|this, _, _, cx| this.nudge_markdown_font_size(-1.0, cx)),
                    ))
                    .child(
                        div()
                            .w(px(62.0))
                            .child(macos_input(&self.markdown_size_input, window, cx, theme, is_dark)),
                    )
                    .child(stepper_button(
                        "md-font-size-inc",
                        "+",
                        theme,
                        is_dark,
                        cx.listener(|this, _, _, cx| this.nudge_markdown_font_size(1.0, cx)),
                    )),
            )
            .when(!self.markdown_size_valid, |d| {
                d.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(error_color)
                        .child("范围须在 6 – 72 之间"),
                )
            });

        let md_line_height_control = div()
            .flex()
            .flex_col()
            .items_end()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(stepper_button(
                        "md-line-height-dec",
                        "−",
                        theme,
                        is_dark,
                        cx.listener(|this, _, _, cx| this.nudge_markdown_line_height(-0.05, cx)),
                    ))
                    .child(div().w(px(62.0)).child(macos_input(
                        &self.markdown_line_height_input,
                        window,
                        cx,
                        theme,
                        is_dark,
                    )))
                    .child(stepper_button(
                        "md-line-height-inc",
                        "+",
                        theme,
                        is_dark,
                        cx.listener(|this, _, _, cx| this.nudge_markdown_line_height(0.05, cx)),
                    )),
            )
            .when(!self.markdown_line_height_valid, |d| {
                d.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(error_color)
                        .child("范围须在 1.0 – 3.0 之间"),
                )
            });

        let md_width_control = div()
            .flex()
            .flex_col()
            .items_end()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(stepper_button(
                        "md-reading-width-dec",
                        "−",
                        theme,
                        is_dark,
                        cx.listener(|this, _, _, cx| this.nudge_markdown_reading_width(-20.0, cx)),
                    ))
                    .child(div().w(px(68.0)).child(macos_input(
                        &self.markdown_reading_width_input,
                        window,
                        cx,
                        theme,
                        is_dark,
                    )))
                    .child(stepper_button(
                        "md-reading-width-inc",
                        "+",
                        theme,
                        is_dark,
                        cx.listener(|this, _, _, cx| this.nudge_markdown_reading_width(20.0, cx)),
                    )),
            )
            .when(!self.markdown_reading_width_valid, |d| {
                d.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(error_color)
                        .child("范围须在 560 – 1400 之间"),
                )
            });

        let md_preview = div()
            .w_full()
            .px(px(14.0))
            .py(px(12.0))
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(8.0))
                    .bg(cx.theme().editor_background())
                    .when(!font.markdown_font_family.is_empty(), |d| {
                        d.font_family(font.markdown_font_family.clone())
                    })
                    .font_weight(gpui::FontWeight(font.markdown_font_weight))
                    .text_size(px(font.markdown_font_size.clamp(10.0, 28.0)))
                    .line_height(gpui::relative(font.markdown_line_height.clamp(1.0, 3.0)))
                    .text_color(theme.text)
                    .child(
                        "DeepTerm Markdown 实时排版预览 · The quick brown fox jumps over 0123456789\n第二行用于直观预览行高倍率与段落呼吸感。",
                    ),
            )
            .into_any_element();

        let markdown_font_section = settings_section(
            "Markdown 字体",
            settings_card(
                vec![
                    settings_row(
                        "字体族",
                        Some("应用于 Markdown 实时编辑器的正文排版"),
                        div().w(px(210.0)).child(self.markdown_font_select.clone()),
                        theme,
                    ),
                    settings_row(
                        "字重",
                        None,
                        div().w(px(150.0)).child(self.markdown_weight_select.clone()),
                        theme,
                    ),
                    settings_row("字体大小 (px)", None, md_size_control, theme),
                    settings_row(
                        "行高倍率",
                        Some("调节 Markdown 正文行间距（默认 1.55）"),
                        md_line_height_control,
                        theme,
                    ),
                    settings_row(
                        "阅读最大宽度 (px)",
                        Some("窄栏居中阅读时的最大正文宽度（默认 780）"),
                        md_width_control,
                        theme,
                    ),
                    md_preview,
                ],
                theme,
                is_dark,
            ),
            theme,
        );

        let markdown_behavior_section = settings_section(
            "Markdown 实时编辑器",
            settings_card(
                vec![
                    settings_row(
                        "专注模式",
                        Some("淡化非光标所在的段落与区块"),
                        macos_toggle("md-focus", md.focus_mode, theme, is_dark, |_, cx| {
                            SettingsStore::update_user(cx, |c| c.markdown.focus_mode = !c.markdown.focus_mode);
                        }),
                        theme,
                    ),
                    settings_row(
                        "打字机模式",
                        Some("输入时保持光标行处于视口垂直居中"),
                        macos_toggle("md-typewriter", md.typewriter_mode, theme, is_dark, |_, cx| {
                            SettingsStore::update_user(cx, |c| {
                                c.markdown.typewriter_mode = !c.markdown.typewriter_mode;
                            });
                        }),
                        theme,
                    ),
                    settings_row(
                        "选区格式工具栏",
                        None,
                        macos_toggle(
                            "md-sel-toolbar",
                            md.selection_toolbar,
                            theme,
                            is_dark,
                            |_, cx| {
                                SettingsStore::update_user(cx, |c| {
                                    c.markdown.selection_toolbar = !c.markdown.selection_toolbar;
                                });
                            },
                        ),
                        theme,
                    ),
                    settings_row(
                        "代码块自动换行",
                        None,
                        macos_toggle("md-code-wrap", md.code_wrap, theme, is_dark, |_, cx| {
                            SettingsStore::update_user(cx, |c| c.markdown.code_wrap = !c.markdown.code_wrap);
                        }),
                        theme,
                    ),
                    settings_row(
                        "代码块显示行号",
                        None,
                        macos_toggle(
                            "md-code-lines",
                            md.code_line_numbers,
                            theme,
                            is_dark,
                            |_, cx| {
                                SettingsStore::update_user(cx, |c| {
                                    c.markdown.code_line_numbers = !c.markdown.code_line_numbers;
                                });
                            },
                        ),
                        theme,
                    ),
                    settings_row(
                        "标题自动编号",
                        Some("在标题与目录中自动展示 1 / 1.1 / 1.1.1 编号"),
                        macos_toggle(
                            "md-heading-nums",
                            md.heading_numbers,
                            theme,
                            is_dark,
                            |_, cx| {
                                SettingsStore::update_user(cx, |c| {
                                    c.markdown.heading_numbers = !c.markdown.heading_numbers;
                                });
                            },
                        ),
                        theme,
                    ),
                    settings_row(
                        "智能标点",
                        Some("输入 -- 自动转为 —，输入 ... 自动转为 …（可撤销）"),
                        macos_toggle(
                            "md-smart-punct",
                            md.smart_punctuation,
                            theme,
                            is_dark,
                            |_, cx| {
                                SettingsStore::update_user(cx, |c| {
                                    c.markdown.smart_punctuation = !c.markdown.smart_punctuation;
                                });
                            },
                        ),
                        theme,
                    ),
                    settings_row(
                        "图片保存目录",
                        Some("留空为 <文件名>.assets，支持相对/绝对路径及 ${filename}"),
                        div().w(px(210.0)).child(macos_input(
                            &self.markdown_assets_dir_input,
                            window,
                            cx,
                            theme,
                            is_dark,
                        )),
                        theme,
                    ),
                ],
                theme,
                is_dark,
            ),
            theme,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(markdown_font_section)
            .child(markdown_behavior_section)
            .into_any_element()
    }

    // ============================== 通用页 ==============================

    fn render_general_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let active_theme_name = cx.theme().name.clone();
        let font = FontState::global(cx).settings.clone();

        let quick_nav = settings_section(
            "快速入口",
            settings_card(
                vec![
                    div()
                        .id("general-goto-remote-hosts")
                        .cursor_pointer()
                        .hover(move |s| s.bg(theme.text.opacity(0.03)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.navigate_to(SettingsPage::RemoteHosts, cx);
                        }))
                        .child(settings_row(
                            "远程主机",
                            Some("管理已保存的 SSH 服务器、分组与一键直连"),
                            gpui::svg()
                                .size(px(10.0))
                                .path(Icon::ChevronRight.path())
                                .text_color(theme.text_muted),
                            theme,
                        ))
                        .into_any_element(),
                    div()
                        .id("general-goto-keychain")
                        .cursor_pointer()
                        .hover(move |s| s.bg(theme.text.opacity(0.03)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.navigate_to(SettingsPage::Keychain, cx);
                        }))
                        .child(settings_row(
                            "钥匙串",
                            Some("管理 SSH 私钥与认证身份凭据"),
                            gpui::svg()
                                .size(px(10.0))
                                .path(Icon::ChevronRight.path())
                                .text_color(theme.text_muted),
                            theme,
                        ))
                        .into_any_element(),
                    div()
                        .id("general-goto-themes")
                        .cursor_pointer()
                        .hover(move |s| s.bg(theme.text.opacity(0.03)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.navigate_to(SettingsPage::Themes, cx);
                        }))
                        .child(settings_row(
                            "主题配色",
                            Some(&active_theme_name),
                            gpui::svg()
                                .size(px(10.0))
                                .path(Icon::ChevronRight.path())
                                .text_color(theme.text_muted),
                            theme,
                        ))
                        .into_any_element(),
                    div()
                        .id("general-goto-terminal")
                        .cursor_pointer()
                        .hover(move |s| s.bg(theme.text.opacity(0.03)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.navigate_to(SettingsPage::Terminal, cx);
                        }))
                        .child(settings_row(
                            "终端",
                            Some(&format!(
                                "{} · {}px · 字重 {}",
                                font.terminal_font_family,
                                font.terminal_font_size,
                                font.terminal_font_weight as u32
                            )),
                            gpui::svg()
                                .size(px(10.0))
                                .path(Icon::ChevronRight.path())
                                .text_color(theme.text_muted),
                            theme,
                        ))
                        .into_any_element(),
                    div()
                        .id("general-goto-editor")
                        .cursor_pointer()
                        .hover(move |s| s.bg(theme.text.opacity(0.03)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.navigate_to(SettingsPage::Editor, cx);
                        }))
                        .child(settings_row(
                            "编辑器",
                            Some(&format!(
                                "{} · {}px · 字重 {}",
                                font.editor_font_family,
                                font.editor_font_size,
                                font.editor_font_weight as u32
                            )),
                            gpui::svg()
                                .size(px(10.0))
                                .path(Icon::ChevronRight.path())
                                .text_color(theme.text_muted),
                            theme,
                        ))
                        .into_any_element(),
                    div()
                        .id("general-goto-markdown")
                        .cursor_pointer()
                        .hover(move |s| s.bg(theme.text.opacity(0.03)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.navigate_to(SettingsPage::Markdown, cx);
                        }))
                        .child(settings_row(
                            "Markdown",
                            Some(&format!(
                                "{} · {}px · 行高 {:.2} · 字重 {}",
                                if font.markdown_font_family.is_empty() {
                                    "系统默认"
                                } else {
                                    font.markdown_font_family.as_str()
                                },
                                font.markdown_font_size,
                                font.markdown_line_height,
                                font.markdown_font_weight as u32
                            )),
                            gpui::svg()
                                .size(px(10.0))
                                .path(Icon::ChevronRight.path())
                                .text_color(theme.text_muted),
                            theme,
                        ))
                        .into_any_element(),
                ],
                theme,
                is_dark,
            ),
            theme,
        );

        let update_settings = cx
            .try_global::<SettingsStore>()
            .and_then(|s| s.get::<UpdateContent>())
            .cloned()
            .unwrap_or_default();
        let update_status = crate::updater::global_checker(cx)
            .map(|c| c.read(cx).status().clone())
            .unwrap_or_default();

        let (status_text, status_color) = match &update_status {
            UpdateStatus::Idle => (
                format!("当前版本 v{}", env!("CARGO_PKG_VERSION")),
                theme.text_muted,
            ),
            UpdateStatus::Checking => ("正在检查更新…".to_string(), theme.text_muted),
            UpdateStatus::UpToDate { checked_at } => (
                format!("已是最新版本 v{}（上次检查 {checked_at}）", env!("CARGO_PKG_VERSION")),
                theme.text_muted,
            ),
            UpdateStatus::UpdateAvailable(info) => (
                format!("发现新版本 v{}（当前 v{}）", info.version, env!("CARGO_PKG_VERSION")),
                theme.accent,
            ),
            UpdateStatus::Error(err) => (format!("检查失败：{err}"), theme.error),
        };

        let update_action_control: AnyElement = match &update_status {
            UpdateStatus::Checking => div()
                .h(px(24.0))
                .px(px(10.0))
                .rounded_full()
                .bg(theme.text.opacity(if is_dark { 0.08 } else { 0.06 }))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .text_color(theme.text_muted)
                .child("检查中…")
                .into_any_element(),
            UpdateStatus::UpdateAvailable(info) => {
                let release = info.clone();
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(macos_inline_accent_button(
                        "settings-update-view-btn",
                        "查看更新",
                        theme,
                        is_dark,
                        move |_, _, cx| {
                            crate::updater::show_update_available_prompt(release.clone(), cx);
                        },
                    ))
                    .child(
                        div()
                            .id("settings-update-recheck-btn")
                            .h(px(24.0))
                            .px(px(10.0))
                            .rounded_full()
                            .bg(theme.text.opacity(if is_dark { 0.08 } else { 0.06 }))
                            .hover(move |s| {
                                s.bg(theme.text.opacity(if is_dark { 0.14 } else { 0.11 }))
                            })
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.5))
                            .text_color(theme.text)
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(|_, _, cx| {
                                cx.stop_propagation();
                                crate::updater::check_for_updates(
                                    CheckTrigger::ManualSettings,
                                    cx,
                                );
                            })
                            .child("重新检查"),
                    )
                    .into_any_element()
            }
            _ => macos_inline_accent_button(
                "settings-check-updates-btn",
                "检查更新",
                theme,
                is_dark,
                |_, _, cx| {
                    crate::updater::check_for_updates(CheckTrigger::ManualSettings, cx);
                },
            ),
        };

        let check_update_row = div()
            .w_full()
            .min_h(px(38.0))
            .px(px(12.0))
            .py(px(6.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.5))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme.text)
                            .child("检查更新"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(status_color)
                            .child(status_text),
                    ),
            )
            .child(div().flex_shrink_0().child(update_action_control))
            .into_any_element();

        let software_update = settings_section(
            "软件更新",
            settings_card(
                vec![
                    check_update_row,
                    settings_row(
                        "启动时自动检查更新",
                        Some("打开 DeepTerm 时在后台检查最新发布版本"),
                        macos_toggle(
                            "update-auto-check",
                            update_settings.auto_check,
                            theme,
                            is_dark,
                            |_, cx| {
                                SettingsStore::update_user(cx, |c| {
                                    c.update.auto_check = !c.update.auto_check;
                                });
                            },
                        ),
                        theme,
                    ),
                ],
                theme,
                is_dark,
            ),
            theme,
        );

        let about = settings_section(
            "关于 DeepTerm",
            settings_card(
                vec![
                    settings_row(
                        "版本",
                        None,
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child(env!("CARGO_PKG_VERSION")),
                        theme,
                    ),
                    settings_row(
                        "配置文件",
                        Some("所有设置修改都会自动同步写入 settings.json"),
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child("settings.json"),
                        theme,
                    ),
                ],
                theme,
                is_dark,
            ),
            theme,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(quick_nav)
            .child(software_update)
            .child(about)
            .into_any_element()
    }

    // ============================== 快捷键页 ==============================

    fn render_shortcuts_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let mod_key = if cfg!(target_os = "macos") {
            "⌘"
        } else {
            "Ctrl"
        };

        settings_section(
            "全局快捷键",
            settings_card(
                vec![
                    settings_row("打开设置", None, keycap(&[mod_key, ","], theme, is_dark), theme),
                    settings_row("新建窗口", None, keycap(&[mod_key, "N"], theme, is_dark), theme),
                    settings_row("新建标签页", None, keycap(&[mod_key, "T"], theme, is_dark), theme),
                    settings_row(
                        "SSH 快速连接面板",
                        None,
                        keycap(&[mod_key, "K"], theme, is_dark),
                        theme,
                    ),
                    settings_row("退出 DeepTerm", None, keycap(&[mod_key, "Q"], theme, is_dark), theme),
                ],
                theme,
                is_dark,
            ),
            theme,
        )
        .into_any_element()
    }

    // ============================== 开发者页 ==============================

    fn render_developer_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let active_id = ThemeState::global(cx).active_theme_id().to_string();
        let theme_count = ThemeState::themes(cx).len();
        let font = FontState::global(cx).settings.clone();

        settings_section(
            "运行时诊断",
            settings_card(
                vec![
                    settings_row(
                        "活动主题 ID",
                        None,
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child(active_id),
                        theme,
                    ),
                    settings_row(
                        "已加载内置主题数",
                        None,
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child(format!("{theme_count}")),
                        theme,
                    ),
                    settings_row(
                        "终端字体快照",
                        None,
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child(format!(
                                "{} {}px / {}x",
                                font.terminal_font_family,
                                font.terminal_font_size,
                                font.terminal_line_height
                            )),
                        theme,
                    ),
                ],
                theme,
                is_dark,
            ),
            theme,
        )
        .into_any_element()
    }
}
