//! 编辑器底部状态栏渲染与快捷切换菜单（语言 / 缩进 / LSP 芯片 / 光标与只读徽章）。
//!
//! 通过 `#[path = "status_bar.rs"] mod status_bar;` 挂载在 `editor.rs` 下。

use super::*;

impl Editor {
    /// 状态栏语言 chip → 弹出语言选择菜单。
    pub(super) fn open_language_menu(
        &mut self,
        position: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::components::menu::PopupMenu;

        let Some(editor) = self.active_text_editor(cx) else {
            return;
        };
        let current = editor
            .read(cx)
            .language()
            .map(|l| l.to_string())
            .unwrap_or_default();
        let weak = cx.entity().downgrade();
        let dismiss_weak = cx.entity().downgrade();

        let menu = PopupMenu::build(window, cx, move |menu, _window, _cx| {
            let mut menu = menu.label("切换语言");
            for lang in Language::all() {
                let id = lang.name().to_string();
                let display = lang.display_name().to_string();
                let selected = id == current;
                let weak = weak.clone();
                menu = menu.item(
                    crate::components::menu::PopupMenuItem::new(display)
                        .checked(selected)
                        .on_click(move |_, _window, cx| {
                            if let Some(editor) = weak
                                .update(cx, |this, cx| this.active_text_editor(cx))
                                .ok()
                                .flatten()
                            {
                                editor.update(cx, |state, cx| {
                                    state.set_language(id.as_str(), _window, cx)
                                });
                            }
                        }),
                );
            }
            menu
        });

        let subscription = window.subscribe(&menu, cx, move |_, _: &gpui::DismissEvent, _, cx| {
            let _ = dismiss_weak.update(cx, |this: &mut Editor, cx| {
                this.language_menu = None;
                this._language_menu_subscription = None;
                cx.notify();
            });
        });
        self.language_menu = Some(menu);
        self._language_menu_subscription = Some(subscription);
        self.language_menu_position = position;
        // 两个菜单不并存：开一个就关另一个。
        self.lsp_menu = None;
        self._lsp_menu_subscription = None;
        cx.notify();
    }


    /// 状态栏缩进 chip → 弹出当前标签的缩进宽度与制表符类型菜单。
    pub(super) fn open_indent_menu(
        &mut self,
        position: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::components::input::TabSize;
        use crate::components::menu::{PopupMenu, PopupMenuItem};

        let Some(editor) = self.active_text_editor(cx) else {
            return;
        };
        let current = editor.read(cx).tab_size;
        let weak = cx.entity().downgrade();
        let dismiss_weak = cx.entity().downgrade();

        let presets = [
            ("2 个空格", TabSize { tab_size: 2, hard_tabs: false }),
            ("4 个空格", TabSize { tab_size: 4, hard_tabs: false }),
            ("8 个空格", TabSize { tab_size: 8, hard_tabs: false }),
            ("Tab (宽度 2)", TabSize { tab_size: 2, hard_tabs: true }),
            ("Tab (宽度 4)", TabSize { tab_size: 4, hard_tabs: true }),
            ("Tab (宽度 8)", TabSize { tab_size: 8, hard_tabs: true }),
        ];

        let menu = PopupMenu::build(window, cx, move |menu, _window, _cx| {
            let mut menu = menu.label("当前文件缩进");
            for (label, preset) in presets {
                let selected = current.tab_size == preset.tab_size
                    && current.hard_tabs == preset.hard_tabs;
                let weak = weak.clone();
                menu = menu.item(
                    PopupMenuItem::new(label)
                        .checked(selected)
                        .on_click(move |_, _window, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.set_active_indent(preset, cx);
                            });
                        }),
                );
            }
            menu
        });

        let subscription = window.subscribe(&menu, cx, move |_, _: &gpui::DismissEvent, _, cx| {
            let _ = dismiss_weak.update(cx, |this: &mut Editor, cx| {
                this.language_menu = None;
                this._language_menu_subscription = None;
                cx.notify();
            });
        });
        self.language_menu = Some(menu);
        self._language_menu_subscription = Some(subscription);
        self.language_menu_position = position;
        self.lsp_menu = None;
        self._lsp_menu_subscription = None;
        cx.notify();
    }

    /// 切换当前活动标签的缩进配置并触发重绘。
    pub(crate) fn set_active_indent(
        &mut self,
        tab_size: crate::components::input::TabSize,
        cx: &mut Context<Self>,
    ) {
        if let Some(editor) = self.active_text_editor(cx) {
            editor.update(cx, |state, cx| {
                state.tab_size = tab_size;
                cx.notify();
            });
            cx.notify();
        }
    }

    /// Status bar position text: `81% 141:28` / `Top 1:1` / `Bot 174:28`.
    pub(super) fn format_status_position(line: usize, column: usize, total: usize) -> String {
        let total = total.max(1);
        let line = line.min(total.saturating_sub(1));
        let percent = if total <= 1 {
            0.0
        } else {
            line as f64 * 100.0 / (total - 1) as f64
        };
        let percent = percent.round() as usize;
        let prefix = if percent == 0 {
            "Top".to_string()
        } else if percent >= 100 {
            "Bot".to_string()
        } else {
            format!("{percent}%")
        };
        format!("{prefix} {}:{}", line + 1, column + 1)
    }

    pub(super) fn render_status_bar(
        &self,
        file: &EditorFile,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use crate::components::input::RopeExt;

        let theme = cx.theme().ui;
        let chip_bg = cx.theme().editor_surface(1.05);
        let chip_hover = cx.theme().editor_surface(1.08);
        let state = file.editor_state.read(cx);
        let position = state.cursor_position(); // 0 基
        let selected_len = state.selected_range.len();
        let total = state.text().lines_len().max(1);
        let encoding_label = file.encoding.label();
        let language_id = state.language().map(|l| l.to_string()).unwrap_or_default();
        let language_label = Language::from_id(&language_id).display_name().to_string();
        // 就绪态 chip 上要显示服务器名（"rust-analyzer" 而不是"就绪"）。
        //
        // 每帧查一次：候选表的判定结果已按命令名缓存，所以这里只是一次
        // HashMap 查找；换来的是改语言/改设置后立刻生效，不必额外维护缓存。
        //
        // **按归属挑**：远端标签要问那台机器装了什么，否则 chip 上显示的是
        // 本机的服务器名，与远端实际跑的不是一个（本地 pyright、远端 ruff
        // 时会显示成 pyright）。
        let lsp_server_name = if language_id.is_empty() {
            None
        } else {
            crate::editor::lsp::LspManager::configured_command_on(
                cx,
                &language_id,
                file.ssh_config.as_ref(),
            )
        };
        // 缩进单元：硬 Tab 显示宽度，空格缩进显示单元宽度，点击可切换当前标签缩进。
        let tab_size = state.tab_size;
        let indent_label = format_indent_label(tab_size);
        let extra_cursors = state.extra_selections.len();
        let is_read_only = state.disabled;

        div()
            .id("editor-status-bar")
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            // 两端各收进 12px：父容器为 flex_col（default stretch），
            // 依赖 stretch 减去外边距后铺满，不能再用 w_full（会叠加溢出）
            .mx(px(12.0))
            .mt(px(2.0))
            .pt(px(6.0))
            // 与 Markdown 实时渲染编辑器一致：仅用一条分割线与内容区隔开
            .border_t_1()
            .border_color(theme.border.opacity(0.4))
            .text_size(px(11.0))
            .text_color(theme.text_muted)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_grow_1()
                    .gap(px(8.0))
                    // Vim 开关 + 模式徽章：放在最左，与 vim 的状态行位置一致。
                    // 未启用时也显示，点击即可开启——Linux 默认关闭，用户不必
                    // 手改 settings.json 才能用 `:`。
                    .child({
                        let vim_label = state
                            .vim
                            .as_ref()
                            .map(|vim| vim.mode.indicator())
                            .unwrap_or("Vim");
                        div()
                            .id("vim-status-chip-hit")
                            .cursor_pointer()
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .when_some(state.vim.as_ref(), |this, _| {
                                this.bg(theme.accent.opacity(0.15)).text_color(theme.accent)
                            })
                            .when(state.vim.is_none(), |this| this.bg(chip_bg.opacity(0.4)))
                            .hover(|this| this.bg(chip_hover))
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(move |this, _: &gpui::MouseDownEvent, window, cx| {
                                    this.toggle_vim(window, cx);
                                }),
                            )
                            .child(vim_label)
                    })
                    // Ex command line sits right after the vim mode badge.
                    .when_some(self.ex_command_panel.clone(), |this, panel| {
                        this.child(div().flex_grow_1().min_w(px(120.0)).child(panel))
                    })
                    .when(is_read_only, |this| {
                        this.child(
                            div()
                                .px(px(6.0))
                                .py(px(1.0))
                                .rounded(px(4.0))
                                .bg(theme.warning.opacity(0.15))
                                .text_color(theme.warning)
                                .child("只读"),
                        )
                    })
                    .when(extra_cursors > 0, |this| {
                        this.child(
                            div()
                                .px(px(6.0))
                                .py(px(1.0))
                                .rounded(px(4.0))
                                .bg(theme.accent.opacity(0.15))
                                .text_color(theme.accent)
                                .child(format!("{} 个光标", extra_cursors + 1)),
                        )
                    })
                    .when(selected_len > 0, |this| {
                        this.child(
                            div()
                                .text_color(theme.text_muted.opacity(0.8))
                                .child(format!("已选 {selected_len} 字")),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    // 语言服务器实时状态：转圈（工作时）+ 阶段名/进度/诊断计数。
                    // 没有 LSP 的文件（远程、无服务器）不占位。
                    //
                    // 点击弹出服务器控制菜单（启动/停止/重启/查看日志）——
                    // 状态栏是用户唯一能注意到 LSP 异常的地方，光显示不处理
                    // 等于把用户逼去重启整个应用。
                    .when_some(state.lsp_status(), |this, status| {
                        this.child(
                            div()
                                .id("lsp-status-chip-hit")
                                .cursor_pointer()
                                .rounded(px(6.0))
                                .hover(|this| this.bg(chip_hover))
                                .on_mouse_down(
                                    gpui::MouseButton::Left,
                                    cx.listener(
                                        move |this, event: &gpui::MouseDownEvent, window, cx| {
                                            this.open_lsp_menu(event.position, window, cx);
                                        },
                                    ),
                                )
                                .child(render_lsp_status_chip(
                                    status,
                                    lsp_server_name.as_deref(),
                                    &theme,
                                    &self.last_chip_log,
                                )),
                        )
                    })
                    // 缩进：点击弹出当前标签缩进设置菜单
                    .child(
                        div()
                            .id("indent-chip")
                            .cursor_pointer()
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(px(6.0))
                            .hover(|this| this.bg(chip_hover))
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(
                                    move |this, event: &gpui::MouseDownEvent, window, cx| {
                                        this.open_indent_menu(event.position, window, cx);
                                    },
                                ),
                            )
                            .child(indent_label),
                    )
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(px(6.0))
                            .child(encoding_label),
                    )
                    // 语言：点击弹出语言菜单
                    .child(
                        div()
                            .id("language-chip")
                            .cursor_pointer()
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(px(6.0))
                            .hover(|this| this.bg(chip_hover))
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(
                                    move |this, event: &gpui::MouseDownEvent, window, cx| {
                                        this.open_language_menu(event.position, window, cx);
                                    },
                                ),
                            )
                            .child(language_label),
                    )
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(px(6.0))
                            .text_color(theme.text_muted)
                            .child(Self::format_status_position(
                                position.line as usize,
                                position.character as usize,
                                total,
                            )),
                    ),
            )
            .into_any_element()
    }
}

pub(crate) fn format_indent_label(tab_size: crate::components::input::TabSize) -> String {
    if tab_size.hard_tabs {
        format!("缩进: Tab ({})", tab_size.tab_size)
    } else {
        format!("缩进: {} 空格", tab_size.tab_size)
    }
}

/// 抽出来是因为「默认关闭」这个产品决策正好落在这一处分支上：未启动态
/// 要显示**服务器名**（用户据此知道这个文件本来能接哪个 LSP、点什么能开），
/// 而 `Failed` 要显示原因。两者混在一个 `match` 里，只有渲染时才跑得到，
/// 测不了。
pub(crate) fn lsp_chip_content(
    status: &crate::editor::lsp::status::LspStatus,
    server_name: Option<&str>,
) -> (String, LspChipTone) {
    use crate::editor::lsp::status::LspStatus;

    match status {
        // 就绪 / 已停止 / 未启动都显示服务器名：状态由灯色表达，文字位留给名字。
        LspStatus::Ready { errors, warnings } => {
            let tone = if *errors > 0 {
                LspChipTone::Error
            } else if *warnings > 0 {
                LspChipTone::Warning
            } else {
                LspChipTone::Ok
            };
            // 没有名字时退回**状态本身**，而不是硬写「未启动」：Ready 分支下
            // 进程明明活着（远端候选链还没探完时就会这样），报「未启动」是把
            // 用户往反方向指。
            (
                server_name
                    .map(str::to_string)
                    .unwrap_or_else(|| status.label()),
                tone,
            )
        }
        // 停止是用户的选择，不报警；未启动没有任何进程，灯不亮。
        LspStatus::Stopped => (
            server_name
                .map(str::to_string)
                .unwrap_or_else(|| status.label()),
            LspChipTone::Muted,
        ),
        LspStatus::NotStarted => (
            server_name.unwrap_or("未启动").to_string(),
            LspChipTone::Dim,
        ),
        LspStatus::Starting | LspStatus::Working { .. } => (status.label(), LspChipTone::Busy),
        LspStatus::Failed { .. } => (status.label(), LspChipTone::Error),
    }
}

/// chip 是否点灯：**按状态判断，不按颜色分档**。
///
/// 灯表示「这个文件挂着一台服务器，它现在稳定了」——`Ready` 与 `Stopped`
/// 都点，两者靠灰度区分（见 `LspChipTone::Muted`）；忙的时候用转圈，不用灯。
/// 曾经它挂在 tone 上，于是 `Ready { errors > 0 }` 归到 `Error` 档 → 不画灯——
/// 最需要被看见的状态反倒成了唯一没有灯的态。实测现象：Rust 文件（0 诊断）有
/// 绿点，Python 文件（basedpyright 报了 59 条）只有红字、没有点，用户据此以为
/// 「Python 的 LSP 没起来」。
///
/// `Failed` / `NotStarted` 依然不点灯：那时压根没有可挂的进程。
pub(crate) fn lsp_chip_shows_lamp(status: &crate::editor::lsp::status::LspStatus) -> bool {
    use crate::editor::lsp::status::LspStatus;
    matches!(status, LspStatus::Ready { .. } | LspStatus::Stopped)
}

/// chip 的颜色分档（是否点灯见 [`lsp_chip_shows_lamp`]，是否转圈看 `Busy`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LspChipTone {
    /// 有进程在忙：转圈 + 强调色。
    Busy,
    /// 干净就绪：绿灯。
    Ok,
    /// 有警告：黄灯。
    Warning,
    /// 有错误 / 启动失败：红灯。
    Error,
    /// 用户主动停止：最淡的一档，灯仍呼吸。
    Muted,
    /// 未启动：没有进程，灯不亮。
    Dim,
}

/// 状态栏上的 LSP chip。
///
/// 视觉分档：
/// - **就绪**：**服务器名**（rust-analyzer / gopls …）+ 涟漪指示灯。灯芯的
///   颜色即状态：绿=干净、黄=有警告、红=有错误，外圈一圈圈从中心扩散。
///   用名字 + 一盏"活着"的灯代替原来的绿字"就绪"——名字才是用户排查时
///   真正需要的（哪个进程在服务这个文件），"就绪"两个字不携带这个信息；
/// - **工作中/启动中**：转圈图标 + 阶段名（+ 百分比），配色用主题强调色；
/// - **失败**：红色文字 + 原因；
/// - **未启动**（默认关闭时的初始态）：服务器名 + 淡色文字，**不点灯**——
///   没有进程可点。这是用户发现「这个文件可以接 LSP」并点开菜单开启的入口。
///
/// 就绪与已停止都走「涟漪灯 + 服务器名」：服务器名才是用户排查时真正需要的
/// 信息（哪个进程在服务这个文件），两种状态只差灯的颜色。
///
/// 外层由调用方包上点击命中区（`lsp-status-chip-hit`），这个函数只管内容，
/// 免得同一个 `id` 被渲染二遍。
///
/// `server_name`：当前语言的服务器命令名（如 `rust-analyzer`），只有就绪态
/// 会用到；该语言没有可用服务器时为 `None`，退化成原来的"就绪"。
fn render_lsp_status_chip(
    status: &crate::editor::lsp::status::LspStatus,
    server_name: Option<&str>,
    theme: &crate::theme::UiTheme,
    last_log: &std::cell::RefCell<Option<(String, crate::editor::lsp::status::LspStatus)>>,
) -> gpui::AnyElement {
    let (label, tone) = lsp_chip_content(status, server_name);
    // 状态栏是「用户唯一能看到 LSP 状态的地方」，它不变化就没有任何线索。
    // 这里只在标签真的变化时记录（`render` 每帧都跑，逐帧打会淹掉日志）。
    // 去重状态由调用方（每个 Editor 一份）传入，理由见
    // `Editor::last_chip_log`。
    //
    // 键必须带上**状态**：`NotStarted` / `Stopped` / `Ready` 的文案都是服务器
    // 名，只比文案的话「用户点了 Stop」「服务器起来了但一片红」这两条在日志
    // 里都不留痕迹——本次排查就是靠这条日志定位的，差点被这个盲区带偏。
    {
        let mut last = last_log.borrow_mut();
        let changed = match last.as_ref() {
            Some((prev_label, prev_status)) => prev_label != &label || prev_status != status,
            None => true,
        };
        if changed {
            log::info!("lsp-status: {label}   (raw={status:?})");
            *last = Some((label.clone(), status.clone()));
        }
    }
    let color = match tone {
        // 有进程在忙：转圈 + 强调色。
        LspChipTone::Busy => theme.accent,
        LspChipTone::Ok => theme.success,
        LspChipTone::Warning => theme.warning,
        LspChipTone::Error => theme.error,
        // 停止是用户的选择，不是故障：用最淡的一档，不报警。灯照旧呼吸——
        // 「还在跑」和「被停了」靠灰度区分，不靠静止。
        LspChipTone::Muted => theme.text_muted.opacity(0.6),
        // 未启动：没有进程，**不画灯**。灯意味着「有个东西活着」。
        LspChipTone::Dim => theme.text_muted.opacity(0.85),
    };
    let show_lamp = lsp_chip_shows_lamp(status);
    let show_spinner = tone == LspChipTone::Busy;

    let mut chip = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .px(px(8.0))
        .py(px(2.0))
        .rounded(px(6.0))
        .text_color(color);

    if show_spinner {
        // 转圈：与 tab 栏的 loading 图标同一套动画参数（800ms 匀速旋转）。
        chip = chip.child(
            gpui::svg()
                .size(px(11.0))
                .text_color(color)
                .path(crate::assets::Icon::Loader.path())
                .with_animation(
                    "lsp-status-spinner",
                    gpui::Animation::new(Duration::from_millis(800)).repeat(),
                    |this, delta| {
                        this.with_transformation(gpui::Transformation::rotate(gpui::percentage(
                            delta,
                        )))
                    },
                ),
        );
    } else if show_lamp {
        // 就绪 / 已停止共用一盏涟漪灯：颜色区分状态，动画表示"活着"。
        chip = chip.child(crate::editor::lsp_lamp::lamp(color));
    }

    chip.child(label).into_any_element()
}


#[cfg(test)]
mod status_bar_tests {
    use super::*;
    use crate::components::input::TabSize;

    #[test]
    fn format_indent_label_shows_spaces_and_tab_width() {
        assert_eq!(
            format_indent_label(TabSize { tab_size: 2, hard_tabs: false }),
            "缩进: 2 空格"
        );
        assert_eq!(
            format_indent_label(TabSize { tab_size: 4, hard_tabs: false }),
            "缩进: 4 空格"
        );
        assert_eq!(
            format_indent_label(TabSize { tab_size: 4, hard_tabs: true }),
            "缩进: Tab (4)"
        );
        assert_eq!(
            format_indent_label(TabSize { tab_size: 2, hard_tabs: true }),
            "缩进: Tab (2)"
        );
    }

    #[test]
    fn format_status_position_covers_top_middle_and_bot() {
        assert_eq!(Editor::format_status_position(0, 0, 100), "Top 1:1");
        assert_eq!(Editor::format_status_position(99, 5, 100), "Bot 100:6");
        assert_eq!(Editor::format_status_position(50, 2, 101), "50% 51:3");
    }
}
