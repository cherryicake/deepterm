use super::*;

/// 把编辑区内的弹出菜单（状态栏菜单 / Code Action 菜单）挂到指定锚点。
///
/// 两层 `anchored`：外层铺满整个窗口，负责「点外面就关」；内层按锚点定位。
///
/// 状态栏菜单传 `Anchor::BottomRight`：菜单从 chip 正上方往上长，右对齐保证
/// 它不会从窗口右边缘跑出去（`snap_to_window_with_margin` 管左/上/下三侧）。
/// Code Action 菜单传 `TopLeft`，从光标下方往右下长，贴着触发位置。
///
/// ## 为什么关闭要挂在外层 div 上，而不是菜单自己的 `on_mouse_down_out`
///
/// `on_mouse_down_out` 的触发条件是「指针在该元素的 bounds 之外」，判定完全
/// 依赖命中测试。而这里是 `deferred` + `anchored` 的浮层，命中测试的结果不
/// 总是如我们所愿——实测点了外面菜单毫无反应。外层这块铺满窗口的 div 则没有
/// 这个问题：任何一次按下都先落到它头上（菜单画在它之上，但**捕获阶段是
/// 父先子后**，所以父永远先收到）。
///
/// 代价是「点菜单项也会触发关闭」。这恰好是 Zed / VSCode 的行为（菜单项点完
/// 即关），比留着菜单让人再点一次外面更符合预期。
///
/// 菜单点击外部时触发的关闭回调。
///
/// 抽成别名而不是在签名里重复 `Rc<dyn Fn(&mut Window, &mut App)>`：
/// 它出现在状态栏菜单、语言菜单、LSP 菜单与 Code Action 菜单等处，读代码
/// 时应该一眼看出「这是一个关闭回调」而不是先解析一遍泛型。
pub(super) type DismissCallback = std::rc::Rc<dyn Fn(&mut Window, &mut gpui::App)>;

/// 泛型在 `E` 上：不同菜单只有 `Render` 与锚点不同，外层遮罩和定位逻辑一样。
pub(super) fn render_anchored_menu<E: Render + 'static>(
    menu: &Entity<E>,
    anchor: gpui::Anchor,
    position: gpui::Point<Pixels>,
    window: &Window,
    on_dismiss: DismissCallback,
) -> gpui::AnyElement {
    gpui::deferred(
        gpui::anchored().child(
            div()
                .w(window.bounds().size.width)
                .h(window.bounds().size.height)
                .on_scroll(|_, _, cx| cx.stop_propagation())
                // 整窗遮罩：任何按下都关菜单。不再依赖命中测试。
                .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                    on_dismiss(window, cx)
                })
                .child(
                    gpui::anchored()
                        .anchor(anchor)
                        .position(position)
                        .snap_to_window_with_margin(px(8.0))
                        .child(menu.clone()),
                ),
        ),
    )
    .with_priority(1)
    .into_any_element()
}

pub(super) fn render_status_menu<E: Render + 'static>(
    menu: &Entity<E>,
    position: gpui::Point<Pixels>,
    window: &Window,
    on_dismiss: DismissCallback,
) -> gpui::AnyElement {
    render_anchored_menu(
        menu,
        gpui::Anchor::BottomRight,
        position,
        window,
        on_dismiss,
    )
}


impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 搬移后台算好的 LSP 结果（hover / 补全）：后台任务只能把结果写进
        // `InputState` 的槽，浮层状态在 `Editor` 上，渲染前搬到本帧可见。
        self.drain_lsp_results(window, cx);
        // 光标处的符号高亮：跟着光标走，渲染前发请求（有位置闸门，不会每帧发）。
        self.request_document_highlight(cx);
        self.request_inlay_hints(cx);
        self.request_signature_help(cx);
        // 窗口跟随只吃“变化量”：拖拽中仅更新基线（松手不结算、无弹跳）。
        // 空编辑器不参与布局（宽度目标为 0），此时不累积窗口增量、只追踪基线，
        // 避免关闭期间改窗口大小导致之后打开文件时宽度突变。
        let win_w: f32 = window.viewport_size().width.into();
        let is_empty = self.open_files.is_empty();
        if self.resize_drag_x.is_some() || is_empty {
            self.last_window_width = win_w;
        } else {
            self.apply_window_follow(win_w);
        }
        let theme = cx.theme().ui;

        // Code Action 菜单通过 Esc/回车/点外部关闭时没有 Window 可用：
        // 下一帧在这里把焦点还给编辑器，避免键盘输入失联。
        if self.code_action_restore_focus && self.code_action_menu.is_none() {
            self.code_action_restore_focus = false;
            self.restore_code_action_focus(window, cx);
        }

        let inner = self.tab_bar.clone();

        let tab_bar: gpui::AnyElement = if is_empty {
            div()
                .w(px(0.0))
                .h(px(30.0))
                .overflow_hidden()
                .child(inner)
                .into_any_element()
        } else {
            let collapse_button = div()
                .id("editor-collapse-button")
                .debug_selector(|| "editor-collapse-button".into())
                .absolute()
                .top(px(4.0))
                .right(px(5.0))
                .size(px(22.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .cursor_pointer()
                .hover(|s| s.bg(theme.text.opacity(0.08)))
                .child(
                    svg()
                        .size(px(12.0))
                        .text_color(theme.text_muted)
                        .path(Icon::MinusThick.path()),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    cx.stop_propagation();
                    this.collapse_editor(cx);
                }));
            let base = div()
                .h(px(30.0))
                .mt(px(0.5))
                .w_full()
                .relative()
                .px(px(2.0))
                .pr(px(28.0))
                .child(inner)
                .child(collapse_button);
            let epoch = self.tab_bar_pad_epoch;
            let start = self.tab_bar_pad_start;
            let end = self.tab_bar_pad_end;
            let dur = self.tab_bar_pad_duration_ms;
            if epoch > 0 {
                let id = ("editor-tab-pad", epoch);
                base.with_animation(
                    id,
                    Animation::new(Duration::from_millis(dur)).with_easing(gpui::ease_in_out),
                    move |this, delta| this.pl(px(start + (end - start) * delta)),
                )
                .into_any_element()
            } else if end > 0.0 {
                base.pl(px(end)).into_any_element()
            } else {
                base.into_any_element()
            }
        };

        let content: gpui::AnyElement = if !is_empty {
            if let Some(active_id) = &self.active_file_id {
                if let Some(file) = self.open_files.iter().find(|f| f.id == *active_id) {
                    if let Some(diff) = file.diff() {
                        // Report the available content width so `Auto` layout can
                        // switch between unified (default) and split.
                        diff.update(cx, |view, cx| {
                            view.set_available_width(self.width - self.content_left_padding, cx)
                        });
                        div()
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .bg(gpui::transparent_black())
                            .px(px(6.0))
                            .pl(px(self.content_left_padding + 6.0))
                            .pb(px(self.content_bottom_padding))
                            .child(diff.clone())
                            .into_any_element()
                    } else if let Some(image) = file.image() {
                        div()
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .bg(gpui::transparent_black())
                            .px(px(6.0))
                            .pl(px(self.content_left_padding + 6.0))
                            .pb(px(self.content_bottom_padding))
                            .child(image.clone())
                            .into_any_element()
                    } else if let Some(live) = file.live() {
                        div()
                            .id("md-live")
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .bg(gpui::transparent_black())
                            .px(px(6.0))
                            .pl(px(self.content_left_padding + 6.0))
                            .pb(px(self.content_bottom_padding))
                            .child(live.clone())
                            .into_any_element()
                    } else if let Some(log) = file.log() {
                        // LSP 报文日志现在是编辑器内的完整标签页：直接占满
                        // 内容区，不再作为底部浮层盖在状态栏上。
                        div()
                            .id("lsp-log-tab")
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .bg(gpui::transparent_black())
                            .px(px(6.0))
                            .pl(px(self.content_left_padding + 6.0))
                            .pb(px(self.content_bottom_padding))
                            .child(log.clone())
                            .into_any_element()
                    } else if let Some(problems) = file.problems() {
                        div()
                            .id("problems-tab")
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .bg(gpui::transparent_black())
                            .px(px(6.0))
                            .pl(px(self.content_left_padding + 6.0))
                            .pb(px(self.content_bottom_padding))
                            .child(problems.clone())
                            .into_any_element()
                    } else {
                        let status_bar = self.render_status_bar(file, window, cx);
                        div()
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .bg(gpui::transparent_black())
                            .px(px(6.0))
                            .pl(px(self.content_left_padding + 6.0))
                            .pb(px(self.content_bottom_padding))
                            .child(
                                div()
                                    .id("editor-code-surface")
                                    .relative()
                                    .flex_1()
                                    .min_h_0()
                                    // 修饰键变化（尤其按住/松开 Cmd/Ctrl）不一定
                                    // 伴随鼠标移动：用窗口当前鼠标位置即时刷新
                                    // 跳转下划线，才能做到「一按住 Cmd 就标记符号」。
                                    .on_modifiers_changed(cx.listener(
                                        move |this,
                                              event: &gpui::ModifiersChangedEvent,
                                              window,
                                              cx| {
                                            let secondary =
                                                crate::keymap::is_secondary(&event.modifiers);
                                            this.update_goto_link_highlight(
                                                Some(window.mouse_position()),
                                                secondary,
                                                cx,
                                            );
                                            if secondary {
                                                this.suppress_hover_for_goto(cx);
                                            }
                                        },
                                    ))
                                    .on_hover(cx.listener(
                                        move |this, hovered: &bool, _window, cx| {
                                            if !*hovered {
                                                this.clear_goto_link_highlight(cx);
                                            }
                                        },
                                    ))
                                    .child(EditorInput::new(&file.editor_state))
                                    // Cmd+Click 跳定义。挂在**容器**上而不是输入框
                                    // 内部：那里拿不到 uri/client，也碰不到 Editor 的
                                    // 跳转管线。输入框自己的按下监听更深一层，先跑完
                                    // （它把光标移到点击处），我们随后接上——与 VSCode
                                    // 「setPosition 之后再发请求」同序。
                                    .on_mouse_down(
                                        gpui::MouseButton::Left,
                                        cx.listener(
                                            move |this,
                                                  event: &gpui::MouseDownEvent,
                                                  window,
                                                  cx| {
                                                this.goto_definition_at_click(event, window, cx);
                                            },
                                        ),
                                    )
                                    // LSP 悬浮提示：鼠标停稳后请求，浮层跟随命中字符。
                                    // 用 `on_mouse_move` 而不是 input 内部的事件：
                                    // 后者既没有 uri/client，也不能碰 Editor 的浮层状态。
                                    .on_mouse_move(cx.listener(
                                        move |this, event: &gpui::MouseMoveEvent, _window, cx| {
                                            let Some(editor) = this.active_text_editor(cx) else {
                                                return;
                                            };
                                            // 浮层被键盘接管时，鼠标移动完全不参与：
                                            // 既不重新查询也不隐藏。
                                            // 对照 Zed `element/mouse.rs:466`：它开头
                                            // 就是 `if editor.hover_state.focused(..) { return }`。
                                            if editor.read(cx).hover_keyboard_takeover() {
                                                this.clear_goto_link_highlight(cx);
                                                return;
                                            }
                                            // **指针在 hover 卡片上时不再向底下发请求。**
                                            //
                                            // 主机制是卡片根节点的 `.occlude()`
                                            // （`hover.rs::render_hover_card`，照抄
                                            // Zed `InfoPopover::render`）：命中测试
                                            // 走到卡片的 hitbox 就停住，编辑器容器的
                                            // hitbox 根本不在 hovered 列表里，本监听器
                                            // 压根不会触发 —— 这是 Zed 的做法（它
                                            // `.occlude()` 与 `stop_propagation` 两个
                                            // 都挂）。
                                            //
                                            // 这里保留几何判断作**兜底**，因为浮层是
                                            // `defer_draw` 到窗口层的，它的 hitbox 要
                                            // 等到自己那一帧的 prepaint 才登记，早于该
                                            // 帧的命中测试里还没有它；而且 `is_hovered`
                                            // 只看「在不在命中列表里」，
                                            // `stop_propagation` 又注册在本监听器之后
                                            // （Bubble 阶段我们先跑），拦不住。
                                            //
                                            // 漏掉这层的后果：`index_for_mouse_position`
                                            // 把卡片上的坐标映射成编辑器里的某个字符，
                                            // 在那儿发一次 hover 请求，拿到「无内容」后
                                            // `clear_hover_popover` 把卡片擦掉 —— 表现为
                                            // **指针一移到卡片上，卡片立即消失**。
                                            if editor
                                                .read(cx)
                                                .hover_popover_contains(event.position)
                                            {
                                                this.clear_goto_link_highlight(cx);
                                                return;
                                            }
                                            // Cmd/Ctrl 悬停：在发起 LSP hover 之前先更新
                                            // 跳转下划线（只做本地词范围，不发请求）。
                                            let secondary =
                                                crate::keymap::is_secondary(&event.modifiers);
                                            this.update_goto_link_highlight(
                                                Some(event.position),
                                                secondary,
                                                cx,
                                            );
                                            if secondary {
                                                this.suppress_hover_for_goto(cx);
                                                return;
                                            }
                                            // 指针回到编辑区 = 离开了浮层。复位这个标记，
                                            // 否则隐藏逻辑会一直以为指针还在卡片上，
                                            // 浮层就再也收不掉了。
                                            if editor.read(cx).hover_pointer_inside() {
                                                editor.update(cx, |state, cx| {
                                                    state.set_hover_pointer_inside(false);
                                                    cx.notify();
                                                });
                                            }
                                            // 只取命中偏移。浮层的**像素位置在绘制阶段**
                                            // 用当前帧的行布局算（照抄 Zed 的
                                            // `layout_hover_popovers`）——在这里预先算
                                            // 像素会随滚动/软换行过期，正是之前位置错乱的根因。
                                            //
                                            // 取不到偏移 = 指针不在正文上（gutter），
                                            // 走 Zed `hover_at(..., None, position)` 那一支。
                                            let offset = match editor
                                                .read(cx)
                                                .hover_offset_for_mouse(event.position)
                                            {
                                                Some(offset) => offset,
                                                None => {
                                                    this.hover_pointer_off_target(
                                                        Some(event.position),
                                                        cx,
                                                    );
                                                    cx.notify();
                                                    return;
                                                }
                                            };
                                            let uri =
                                                this.active_lsp_session().map(|s| s.uri().clone());
                                            let Some(uri) = uri else {
                                                // 没有 LSP 会话：把可能还挂着的浮层收掉。
                                                this.schedule_hover_hide(cx);
                                                return;
                                            };
                                            let client = this.active_lsp_client(cx);
                                            // 鼠标 hover 显示的是注释卡；此后
                                            // 签名帮助不能再把它当作自己的卡片。
                                            this.signature_help_active = false;
                                            this.signature_hover_anchor = None;
                                            this.hover
                                                .on_mouse_moved(offset, &editor, client, uri, cx);
                                            cx.notify();
                                        },
                                    ))
                                    // 鼠标移出编辑区：收起浮层（否则它会一直挂着）。
                                    // 键盘接管中不收 —— 用户正用 hjkl 看内容，
                                    // 点外部只是顺手，浮层必须留着。
                                    .on_mouse_down_out(cx.listener(
                                        move |this, _: &gpui::MouseDownEvent, _window, cx| {
                                            this.clear_goto_link_highlight(cx);
                                            let Some(editor) = this.active_text_editor(cx) else {
                                                return;
                                            };
                                            if editor.read(cx).hover_keyboard_takeover() {
                                                return;
                                            }
                                            this.hover.hide_in(&editor, cx);
                                            cx.notify();
                                        },
                                    ))
                                    // 跳转到行：顶部居中悬浮卡片
                                    .when_some(self.goto_line_panel.clone(), |this, panel| {
                                        this.child(
                                            div()
                                                .absolute()
                                                .top(px(8.0))
                                                .left_0()
                                                .right_0()
                                                .flex()
                                                .justify_center()
                                                .child(panel),
                                        )
                                    })
                                    // LSP 补全菜单：与 hover 同样在绘制阶段定位
                                    // （`TextElement::paint_completion_menu`）。
                                    // LSP 重命名输入：顶部居中
                                    .when_some(self.rename_panel.clone(), |this, panel| {
                                        this.child(
                                            div()
                                                .absolute()
                                                .top(px(8.0))
                                                .left_0()
                                                .right_0()
                                                .flex()
                                                .justify_center()
                                                .child(panel),
                                        )
                                    })
                                    // LSP 符号大纲：顶部居中列表
                                    .when_some(self.symbols_panel.clone(), |this, panel| {
                                        this.child(
                                            div()
                                                .absolute()
                                                .top(px(8.0))
                                                .left_0()
                                                .right_0()
                                                .flex()
                                                .justify_center()
                                                .child(panel),
                                        )
                                    }),
                            )
                            .child(status_bar)
                            .into_any_element()
                    }
                } else {
                    div().into_any_element()
                }
            } else {
                div().into_any_element()
            }
        } else {
            div().into_any_element()
        };

        let is_dark = cx.theme().appearance.is_dark();
        let resize_handle: gpui::AnyElement = if !is_empty {
            div()
                .absolute()
                .right(px(0.0))
                .top(px(8.0))
                .bottom(px(8.0))
                .w(px(4.0))
                .cursor_col_resize()
                .hover(|s| s.bg(theme.drop_target.opacity(0.3)))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, event: &gpui::MouseDownEvent, _, cx| {
                        this.start_resize(event.position.x);
                        cx.notify();
                        this.notify_app_window(cx);
                    }),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };

        // 面板宽度动画（开合 / 侧边栏跟随）：外层 wrapper 控制可见宽度（动画
        // 期间由 with_animation 从 anim_start 驱动到 anim_end），内层 root 用
        // w_full() 填满 wrapper —— 否则内层固定在 anim_start(=0) 会导致内容/
        // 分割线全部 0 宽不可见。
        // epoch == 0（从未播放过动画，如启动/恢复）或动画目标与当前宽度不匹配
        // （clear()/外部改写宽度等状态突变）时直接应用目标宽度，避免残留旧动画终值。
        let anim_epoch = self.panel_anim_epoch;
        let (anim_start, anim_end, anim_ms) = (
            self.panel_anim_start,
            self.panel_anim_end,
            self.panel_anim_ms,
        );
        let target_width = if is_empty || self.collapsed {
            0.0
        } else {
            self.width
        };
        let animating = anim_epoch > 0
            && (anim_end - target_width).abs() <= 0.5
            && (anim_end - anim_start).abs() > 0.5;

        let with_panel_actions = |panel: gpui::Div| {
            panel
                .on_action(cx.listener(|this, _: &CloseActiveEditorTab, window, cx| {
                    if let Some(active_id) = this.active_file_id.clone() {
                        this.close_file(active_id.as_ref(), window, cx);
                    }
                }))
                .on_action(cx.listener(|this, _: &SaveActiveEditorTab, _window, cx| {
                    this.save_active_file(cx);
                }))
                .on_action(cx.listener(|this, _: &GotoLine, window, cx| {
                    this.toggle_goto_line(&GotoLine, window, cx);
                }))
                .on_action(cx.listener(|this, _: &ToggleVim, window, cx| {
                    this.toggle_vim(window, cx);
                }))
                .on_action(cx.listener(|this, _: &ExCommandLine, window, cx| {
                    this.open_ex_command(&ExCommandLine, window, cx);
                }))
                .on_action(cx.listener(|this, _: &GotoDefinition, window, cx| {
                    this.goto_definition(&GotoDefinition, window, cx);
                }))
                .on_action(cx.listener(|this, _: &GotoDeclaration, window, cx| {
                    this.goto_declaration(&GotoDeclaration, window, cx);
                }))
                .on_action(cx.listener(|this, _: &GotoTypeDefinition, window, cx| {
                    this.goto_type_definition(&GotoTypeDefinition, window, cx);
                }))
                .on_action(cx.listener(|this, _: &GotoImplementation, window, cx| {
                    this.goto_implementation(&GotoImplementation, window, cx);
                }))
                .on_action(cx.listener(|this, _: &NavigateBack, window, cx| {
                    this.navigate_back(&NavigateBack, window, cx);
                }))
                .on_action(cx.listener(|this, _: &FindReferences, window, cx| {
                    this.find_references(&FindReferences, window, cx);
                }))
                .on_action(cx.listener(|this, _: &FormatDocument, window, cx| {
                    this.format_document(&FormatDocument, window, cx);
                }))
                .on_action(cx.listener(|this, _: &TriggerCompletion, window, cx| {
                    this.trigger_completion(&TriggerCompletion, window, cx);
                }))
                .on_action(cx.listener(|this, _: &CompletionNext, window, cx| {
                    this.completion_next(&CompletionNext, window, cx);
                }))
                .on_action(cx.listener(|this, _: &CompletionPrev, window, cx| {
                    this.completion_prev(&CompletionPrev, window, cx);
                }))
                .on_action(cx.listener(|this, _: &CompletionFirst, window, cx| {
                    this.completion_first(&CompletionFirst, window, cx);
                }))
                .on_action(cx.listener(|this, _: &CompletionLast, window, cx| {
                    this.completion_last(&CompletionLast, window, cx);
                }))
                .on_action(cx.listener(|this, _: &CompletionConfirm, window, cx| {
                    this.completion_confirm(&CompletionConfirm, window, cx);
                }))
                .on_action(cx.listener(|this, _: &CompletionCancel, window, cx| {
                    this.completion_cancel(&CompletionCancel, window, cx);
                }))
                .on_action(cx.listener(|this, _: &RenameSymbol, window, cx| {
                    this.toggle_rename(&RenameSymbol, window, cx);
                }))
                .on_action(cx.listener(|this, _: &DocumentSymbols, window, cx| {
                    this.toggle_symbols(&DocumentSymbols, window, cx);
                }))
                .on_action(cx.listener(|this, _: &ShowProblems, window, cx| {
                    this.open_problems_tab(window, cx);
                }))
                .on_action(cx.listener(|this, _: &Hover, window, cx| {
                    this.toggle_hover(&Hover, window, cx);
                }))
                .on_action(cx.listener(|this, _: &CodeAction, window, cx| {
                    this.apply_code_action(&CodeAction, window, cx);
                }))
                .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                    if let Some(tab_id) = this.tab_bar.read(cx).context_menu_tab_id() {
                        this.close_file(&tab_id, window, cx);
                    }
                }))
                .on_action(cx.listener(|this, _: &CloseOtherTabs, window, cx| {
                    if let Some(tab_id) = this.tab_bar.read(cx).context_menu_tab_id() {
                        this.close_other_tabs(&tab_id, window, cx);
                    }
                }))
                .on_action(cx.listener(|this, _: &CloseRightTabs, window, cx| {
                    if let Some(tab_id) = this.tab_bar.read(cx).context_menu_tab_id() {
                        this.close_right_tabs(&tab_id, window, cx);
                    }
                }))
                .on_action(cx.listener(|this, _: &CloseAllTabs, window, cx| {
                    this.close_all_tabs(window, cx);
                }))
                .on_action(cx.listener(|this, _: &CloseLeftTabs, window, cx| {
                    if let Some(tab_id) = this.tab_bar.read(cx).context_menu_tab_id() {
                        this.close_left_tabs(&tab_id, window, cx);
                    }
                }))
        };
        // 状态栏 chip 的弹出菜单（语言 / LSP 共用 `render_status_menu`）。
        //
        // 关闭回调在建树前备好：它们要捕获 Editor 的弱句柄，而 `when_some`
        // 的闭包里再 `cx.entity()` 会把 `cx` 的借用和 `self` 的借用搅在一起。
        let editor_weak = cx.entity().downgrade();
        let close_language_menu = {
            let weak = editor_weak.clone();
            std::rc::Rc::new(move |_window: &mut Window, cx: &mut gpui::App| {
                weak.update(cx, |editor: &mut Editor, cx| {
                    editor.language_menu = None;
                    editor._language_menu_subscription = None;
                    cx.notify();
                })
                .ok();
            })
        };
        let close_lsp_menu = {
            let weak = editor_weak.clone();
            std::rc::Rc::new(move |_window: &mut Window, cx: &mut gpui::App| {
                weak.update(cx, |editor: &mut Editor, cx| {
                    editor.lsp_menu = None;
                    editor._lsp_menu_subscription = None;
                    cx.notify();
                })
                .ok();
            })
        };
        let close_code_action_menu = {
            let weak = editor_weak.clone();
            std::rc::Rc::new(move |_window: &mut Window, cx: &mut gpui::App| {
                weak.update(cx, |editor: &mut Editor, cx| {
                    editor.close_code_action_menu(None, cx);
                })
                .ok();
            })
        };
        let root: gpui::AnyElement = if is_empty {
            with_panel_actions(
                div()
                    .key_context("EditorPanel")
                    .w_full()
                    .h_full()
                    .relative()
                    .flex()
                    .flex_col()
                    .items_start()
                    .overflow_hidden(),
            )
            .child(tab_bar)
            .child(content)
            .when_some(self.language_menu.clone(), |this, menu| {
                this.child(render_status_menu(
                    &menu,
                    self.language_menu_position,
                    window,
                    close_language_menu.clone(),
                ))
            })
            .when_some(self.lsp_menu.clone(), |this, menu| {
                this.child(render_status_menu(
                    &menu,
                    self.lsp_menu_position,
                    window,
                    close_lsp_menu.clone(),
                ))
            })
            .when_some(
                self.code_action_menu
                    .clone()
                    .zip(self.code_action_menu_position),
                |this, (menu, position)| {
                    this.child(render_anchored_menu(
                        &menu,
                        gpui::Anchor::TopLeft,
                        position,
                        window,
                        close_code_action_menu.clone(),
                    ))
                },
            )
            .into_any_element()
        } else {
            // island 卡片（侧边栏 / 标签栏同款 Liquid Glass）：不随焦点画
            // 高亮边框——光标进入编辑器时卡片外观不变。底色必须与编辑区
            // 同色（editor_background），标签栏透明、行号栏不再单独铺底，
            // 整张面板才是一体的；玻璃层次由双层柔和投影 + 内侧顶部受光 +
            // 底部暗边承担，不再用 hairline 亮边。
            let editor_bg = cx.theme().editor_background();
            let glass_panel: gpui::AnyElement = div()
                .relative()
                .h_full()
                .w_full()
                .rounded(crate::theme::ISLAND_RADIUS)
                .bg(editor_bg)
                .border(px(if is_dark { 0.5 } else { 0.75 }))
                .border_color(gpui::transparent_black())
                .shadow(theme.liquid_glass_shadows(is_dark, true))
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(tab_bar)
                .child(content)
                .into_any_element();
            let padded: gpui::AnyElement = div()
                .w_full()
                .h_full()
                .pl(crate::theme::ISLAND_MARGIN)
                .pt(crate::theme::ISLAND_MARGIN)
                .pb(crate::theme::ISLAND_MARGIN)
                .relative()
                .child(glass_panel)
                .child(resize_handle)
                .child(EditorResizeElement {
                    editor: cx.entity().downgrade(),
                })
                .into_any_element();
            with_panel_actions(
                div()
                    .key_context("EditorPanel")
                    .w_full()
                    .h_full()
                    .relative()
                    .flex()
                    .flex_col()
                    .overflow_hidden(),
            )
            .child(padded)
            .when_some(self.language_menu.clone(), |this, menu| {
                this.child(render_status_menu(
                    &menu,
                    self.language_menu_position,
                    window,
                    close_language_menu.clone(),
                ))
            })
            .when_some(self.lsp_menu.clone(), |this, menu| {
                this.child(render_status_menu(
                    &menu,
                    self.lsp_menu_position,
                    window,
                    close_lsp_menu.clone(),
                ))
            })
            .when_some(
                self.code_action_menu
                    .clone()
                    .zip(self.code_action_menu_position),
                |this, (menu, position)| {
                    this.child(render_anchored_menu(
                        &menu,
                        gpui::Anchor::TopLeft,
                        position,
                        window,
                        close_code_action_menu.clone(),
                    ))
                },
            )
            .into_any_element()
        };

        // wrapper 保持固定 px：拖拽 1:1 跟手、最小宽度钳制精确。
        // 窗口级跟随另见 render 开头的 `apply_window_follow`（按比例吃掉
        // 窗口宽度增量），不经过 flex，避免 basis/渲染 1:2 脱节和
        // “basis 已触底、渲染还很宽”的假最小宽度问题。
        let display_width = if animating { anim_start } else { target_width };
        let wrapper = div()
            .id("editor-panel-width")
            .debug_selector(|| "editor-panel-width".into())
            .w(px(display_width))
            .h_full()
            // 固定 px 必须是硬约束：GPUI 默认 flex_shrink=1，否则面板过宽时
            // 会被 flex 收缩，实际渲染宽度与 `self.width` 脱节，破坏拖拽基准。
            .flex_shrink_0()
            .overflow_hidden()
            .child(root);
        if animating {
            wrapper
                .with_animation(
                    ("editor-panel-anim", anim_epoch),
                    Animation::new(Duration::from_millis(anim_ms)).with_easing(gpui::ease_in_out),
                    move |this, delta| this.w(px(anim_start + (anim_end - anim_start) * delta)),
                )
                .into_any_element()
        } else {
            wrapper.into_any_element()
        }
    }
}

struct EditorResizeElement {
    editor: WeakEntity<Editor>,
}

impl Element for EditorResizeElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    crate::impl_source_location_none!();

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (gpui::LayoutId, ()) {
        (window.request_layout(gpui::Style::default(), [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _bounds: gpui::Bounds<Pixels>,
        _request_layout: &mut (),
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _bounds: gpui::Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint_state: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(editor) = self.editor.upgrade() else {
            return;
        };

        if editor.read(cx).is_dragging() {
            window.set_window_cursor_style(CursorStyle::ResizeColumn);
        }

        let ed = editor.clone();
        window.on_mouse_event(move |event: &gpui::MouseMoveEvent, _, _, cx| {
            ed.update(cx, |this, cx| {
                if this.is_dragging() {
                    this.update_resize(event.position.x);
                    cx.notify();
                    this.notify_app_window(cx);
                }
            });
        });

        let ed = editor.clone();
        window.on_mouse_event(move |_: &gpui::MouseUpEvent, _, _, cx| {
            ed.update(cx, |this, cx| {
                if this.is_dragging() {
                    this.end_resize();
                    cx.notify();
                    this.notify_app_window(cx);
                }
            });
        });
    }
}
