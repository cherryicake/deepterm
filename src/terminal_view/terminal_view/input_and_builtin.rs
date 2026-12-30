use super::*;

impl TerminalView {
    /// 设置广播输入回调
    /// 当终端有输入时，会调用此回调将输入数据广播给其他终端
    pub fn set_broadcast_callback(&mut self, callback: BroadcastInputCallback) {
        self.broadcast_callback = Some(callback);
    }

    /// 清除广播输入回调
    pub fn clear_broadcast_callback(&mut self) {
        self.broadcast_callback = None;
    }

    /// 检查是否是远程终端
    pub fn is_remote(&self, cx: &App) -> bool {
        self.terminal.read(cx).is_remote()
    }

    /// Check if the scrollbar should be visible
    /// Scrollbar is visible when:
    /// 1. There's scrollable content (total_lines > viewport_lines)
    /// 2. User is dragging the scrollbar, OR
    /// 3. Less than 2 seconds have passed since the last scroll
    pub fn should_show_scrollbar(&self, cx: &App) -> bool {
        let term = self.terminal.read(cx);

        // 全屏程序（备用屏）**没有回滚区**，不该有滚动条。
        //
        // 这不仅是"画蛇添足"的问题。滚动条一旦显示，可见性判断就依赖
        // `last_scroll_time`（滚动后 2 秒内可见），而全屏程序持续输出会
        // 不断刷新那个时间戳；于是"滚动条动画推进 → cx.notify() → 整屏
        // 重绘"这条链永远收敛不了，60fps 空转把 CPU 顶到 140%。
        //
        // 用户感受到的就是"在 nvim 里来回滚动，界面卡住"。
        if term.in_alternate_screen() {
            return false;
        }

        let content = term.last_content();
        let total_lines = content.total_lines;
        let viewport_lines = content.viewport_lines;

        // No scrollbar if no scrollable content
        if total_lines <= viewport_lines {
            return false;
        }

        // Always show scrollbar while dragging
        if term.scrollbar_drag_offset.get().is_some() {
            return true;
        }

        // Show scrollbar if scrolled within the last 2 seconds
        let last_scroll = term.last_scroll_time.get();
        let elapsed = last_scroll.elapsed();
        elapsed < SCROLLBAR_VISIBLE_AFTER_SCROLL
    }

    /// 推进 Kitty 动画帧，并在下一次该换帧时安排一次重绘。
    ///
    /// 每帧 `render` 调一次。约定：
    /// - 到点了（或还没有在途计划）才推进时钟；否则只等定时任务唤醒，
    ///   避免同一帧内对同一批动画反复 tick；
    /// - tick 后如果仍有动画在跑，用一次 `cx.spawn` 定时到调度器给的延迟上，
    ///   到点 `cx.notify()` 触发下一帧——这就是动画唯一的驱动力；
    /// - 没有动画在跑就什么都不做，渲染循环保持静止（不会空转）。
    pub(super) fn tick_kitty_animations(&mut self, cx: &mut Context<Self>) {
        // Generation 0 means this terminal has never stored a Kitty image;
        // skip the storage lock every idle frame. Once an image exists the
        // generation is non-zero, so this only short-circuits the common case.
        if self.terminal.read(cx).kitty_generation() == 0 {
            self.kitty_animation_task = None;
            return;
        }
        if self.kitty_animation_clock.is_pending() && !self.kitty_animation_clock.due() {
            return;
        }

        // 推进必须在终端实体上做：存储在里面，且 tick 会 bump 代际。
        let now_ms = self.kitty_animation_clock.now_ms();
        let delay = {
            let terminal = self.terminal.clone();
            terminal.update(cx, |terminal, _cx| terminal.animation_tick(now_ms))
        };
        self.kitty_animation_clock.schedule(delay);

        // 没有动画在跑就彻底停下：否则每帧都会重新调度一次空转。
        if delay.is_none() {
            self.kitty_animation_task = None;
            return;
        }

        // 已有一个在途任务就不重复 spawn（动画活跃时每帧都会走到这里）。
        if self.kitty_animation_task.is_some() {
            return;
        }

        let delay = self.kitty_animation_clock.time_until_due();
        self.kitty_animation_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |this, cx| {
                this.kitty_animation_task = None;
                cx.notify();
            })
            .ok();
        }));
    }

    /// 平滑闪烁淡入淡出窗口的帧驱动。
    ///
    /// 与 [`Self::tick_kitty_animations`] 同一套约定：只有确实需要连续帧
    /// （渐变窗口内）才请求下一帧，相位中间静止即停，不会让渲染循环空转。
    /// 请求走 `Window::on_next_frame`，由平台帧源（macOS 上 `CVDisplayLink`）
    /// 按显示器刷新率驱动——比 `background_executor` 的定时器更准、
    /// 与 vsync 对齐，观感更顺。
    ///
    /// 光标弹簧的推进在 `TerminalElement::prepaint` 里做（那里才有光标目标
    /// 与元素坐标），推进完若仍在运动，同样请求下一帧。
    pub(super) fn tick_cursor_animations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.blink_manager.read(cx).needs_repaint() {
            let view_id = cx.entity_id();
            window.on_next_frame(move |_, cx| cx.notify(view_id));
        }
    }

    /// 停止拖拽选择的边缘自动滚动（取消周期任务并清除方向）。
    pub(super) fn stop_selection_autoscroll(&mut self) {
        self.selection_autoscroll_task = None;
        self.selection_autoscroll_direction = None;
    }

    /// 结束左键拖拽选择（若正在进行）：清除拖拽状态、停止边缘自动滚动，
    /// 并把释放事件转发给终端（copy-on-select / mouse mode release 报文）。
    /// 返回是否确有进行中的拖拽被结束。
    ///
    /// 供两个释放路径共用：视图元素级 `on_mouse_up`（指针在视图内）与
    /// `TerminalElement::paint` 注册的窗口级监听器（指针在视图外时元素
    /// 级 handler 不会触发）。后者先触发并清除 `selecting`，前者随后
    /// 因守卫早退，不会重复调用 `mouse_up`。
    pub(crate) fn finish_mouse_selection(
        &mut self,
        event: &MouseUpEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.selecting {
            return false;
        }
        self.selecting = false;
        self.stop_selection_autoscroll();
        self.terminal.update(cx, |terminal, cx| {
            terminal.mouse_up(event, cx);
        });
        cx.notify();
        true
    }

    /// 拖拽选择期间由鼠标移动事件调用：根据指针 `position_y` 是否位于
    /// 视口上下边缘区域（约 1.5 行内），启动/停止边缘自动滚动任务。
    /// 鼠标静止在边缘时 mouse_move 不再触发，因此需要一个周期任务
    /// （而非仅在事件中滚动）才能持续滚动并延伸选区。
    pub(super) fn update_selection_autoscroll(
        &mut self,
        position_y: Pixels,
        line_height: Pixels,
        viewport_height: Pixels,
        cx: &mut Context<Self>,
    ) {
        // +1 = 向上滚入 scrollback，-1 = 向下滚回最新内容，None = 不滚动。
        // （边界裁剪由 `Terminal::autoscroll_selection` 内部处理，滚到顶/底
        // 后 display_offset 不再变化。）
        let edge = line_height * SELECTION_AUTOSCROLL_EDGE_LINES;
        let direction = if position_y < edge {
            Some(1)
        } else if position_y > viewport_height - edge {
            Some(-1)
        } else {
            None
        };

        if direction == self.selection_autoscroll_direction {
            return;
        }
        self.selection_autoscroll_direction = direction;
        match direction {
            Some(_) => self.start_selection_autoscroll(cx),
            None => self.selection_autoscroll_task = None,
        }
    }

    /// 启动边缘自动滚动周期任务（先取消旧任务）。
    /// 方向由 `selection_autoscroll_direction` 字段提供，方向变化时
    /// `update_selection_autoscroll` 会重启本任务。
    fn start_selection_autoscroll(&mut self, cx: &mut Context<Self>) {
        self.selection_autoscroll_task = None;
        self.selection_autoscroll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(SELECTION_AUTOSCROLL_INTERVAL)
                    .await;
                // 返回值表示任务是否应继续运行：拖拽结束或方向被清除时停。
                match this.update(cx, |view, cx| {
                    let Some(direction) = view.selection_autoscroll_direction else {
                        return false;
                    };
                    if !view.selecting {
                        return false;
                    }
                    view.terminal.update(cx, |terminal, cx| {
                        terminal.autoscroll_selection(direction, cx);
                    });
                    cx.notify();
                    true
                }) {
                    Ok(true) => continue,
                    _ => break,
                }
            }
        }));
    }

    // IME handling methods for CJK input methods
    /// Sets the marked (pre-edit) text from the IME.
    /// During composition, this is called repeatedly to update the candidate text.
    /// The text is NOT sent to the terminal - it's only for display purposes.
    pub fn set_marked_text(&mut self, text: String, cx: &mut Context<Self>) {
        if text.is_empty() {
            return self.clear_marked_text(cx);
        }
        self.ime_state = Some(ImeState { marked_text: text });
        cx.notify();
    }

    /// Gets the current marked range (UTF-16).
    pub fn marked_text_range(&self) -> Option<std::ops::Range<usize>> {
        self.ime_state
            .as_ref()
            .map(|state| 0..state.marked_text.encode_utf16().count())
    }

    /// Returns true if IME composition is currently active.
    pub fn has_ime_composition(&self) -> bool {
        self.ime_state
            .as_ref()
            .is_some_and(|s| !s.marked_text.is_empty())
    }

    /// 是否存在本地覆盖输入。
    ///
    /// 这里包括 IME 预编辑文本和内建命令缓冲；只要存在其一，就由覆盖层负责显示输入。
    pub fn has_local_overlay_input(&self) -> bool {
        self.builtin_command_manager.is_active() || self.has_ime_composition()
    }

    /// Returns a reference to the current IME state, if any.
    pub fn ime_state(&self) -> Option<&ImeState> {
        self.ime_state.as_ref()
    }

    /// Returns the active builtin command buffer, if any.
    pub fn builtin_command_text(&self) -> &str {
        self.builtin_command_manager.query().unwrap_or_default()
    }

    /// 内建命令缓冲内的光标字节偏移；无活跃输入时为 0（等同末尾）。
    pub fn builtin_command_cursor(&self) -> usize {
        self.builtin_command_manager.cursor().unwrap_or(0)
    }

    /// Returns the current IME pre-edit text, if any.
    pub fn ime_text(&self) -> &str {
        self.ime_state
            .as_ref()
            .map(|state| state.marked_text.as_str())
            .unwrap_or_default()
    }

    /// 组合覆盖层要显示的文本。
    ///
    /// 内建命令缓冲显示在前，IME 预编辑文本追加在后，保持用户当前看到的输入顺序。
    pub fn local_overlay_text(&self) -> Option<String> {
        let builtin_text = self.builtin_command_text();
        let ime_text = self.ime_text();

        if builtin_text.is_empty() && ime_text.is_empty() {
            None
        } else {
            Some(format!("{builtin_text}{ime_text}"))
        }
    }

    /// 生成这次提交应该使用的命令行文本。
    ///
    /// 当存在选中项时，会按 `force_selected` 规则决定是否用选中命令替换当前前缀。
    fn builtin_command_submission_text(&self, force_selected: bool) -> Option<String> {
        let query = self.builtin_command_manager.query()?;
        let selected = self.builtin_command_manager.selected_command();
        Some(resolve_command_line(
            query,
            selected.as_deref(),
            force_selected,
        ))
    }

    /// 计算建议浮层在终端内的绘制位置。
    ///
    /// 浮层是 `div().relative().size_full()` 的子元素，使用 `.absolute().top().left()`
    /// 定位，因此返回的坐标必须是**相对父级**的偏移，绝不能掺入 `terminal_bounds.bounds.origin`
    /// 那一份窗口绝对坐标，否则会把面板偏移加两遍。
    ///
    /// 终端内容只在水平方向有 `TERMINAL_HORIZONTAL_PADDING` 的 padding（见
    /// `terminal_element::terminal_content_bounds`），垂直方向无内边距。
    ///
    /// 返回 `(anchor, left)`：当 `anchor` 为 [`OverlayAnchor::Top`] 时浮窗用 `.top()` 锚定、
    /// 列表向下展开；当为 [`OverlayAnchor::Bottom`] 时浮窗用 `.bottom()` 锚定、
    /// 列表从下往上贴着光标增长（光标在窗口底部时使用，避免被裁切）。
    ///
    /// `visual_extra_rows` 与 `visual_col` 表示由内建命令缓冲文本换行后导致的
    /// 视觉光标偏移：当文本超过终端列宽自动折行时，浮窗应贴着用户**视觉上**看到的
    /// 光标行，而不是 PTY 光标行（否则会盖在用户正在输入的最后一行上）。
    fn builtin_command_overlay_position(
        &self,
        cx: &App,
        anchor_cells: f32,
        overlay_width: f32,
        overlay_height: f32,
        visual_extra_rows: usize,
        visual_col: usize,
    ) -> (OverlayAnchor, Pixels) {
        const TERMINAL_HORIZONTAL_PADDING: f32 = 4.0;

        let term = self.terminal.read(cx);
        let content = term.last_content();
        let bounds = term.terminal_bounds;
        let cursor_row_in_viewport = content.cursor.line.0.max(0) as f32 + visual_extra_rows as f32;
        // 当文本未换行时延用原有的 cursor_col + anchor_cells 偏移；换行后视觉光标列
        // 从 0 重新开始，anchor 也基于视觉列。
        let cursor_col = if visual_extra_rows == 0 {
            content.cursor.column.0 as f32 + anchor_cells
        } else {
            visual_col as f32
        };

        let cell_w = bounds.cell_width.as_f32();
        let line_h = bounds.line_height.as_f32();

        // 相对父级 (relative div = 终端元素整体) 的光标坐标
        let cursor_left = TERMINAL_HORIZONTAL_PADDING + (cursor_col * cell_w).floor();
        let cursor_top = (cursor_row_in_viewport * line_h).floor();

        // 父级宽高：terminal_bounds 是去掉左右 padding 后的内容区，加回两侧 padding 即父级尺寸
        let parent_width = bounds.bounds.size.width.as_f32() + 2.0 * TERMINAL_HORIZONTAL_PADDING;
        let parent_height = bounds.bounds.size.height.as_f32();

        const GAP: f32 = 2.0;
        const VIEWPORT_GUTTER: f32 = 6.0;
        const RIGHT_GUTTER: f32 = 16.0;

        let cursor_bottom = cursor_top + line_h;
        let space_below = parent_height - cursor_bottom;
        let space_above = cursor_top;

        // 优先在光标下方紧贴一行；下方放不下且上方更宽裕 ⇒ 切到上方锚点（列表从下往上增长）。
        // 这样光标贴近窗口底部时，浮窗顶端不会被裁，靠近光标的一边始终贴合。
        let anchor = if space_below >= overlay_height + GAP + VIEWPORT_GUTTER {
            // 下方足够 ⇒ 用 top
            let top = cursor_bottom + GAP;
            OverlayAnchor::Top(px(top))
        } else if space_above >= overlay_height + GAP + VIEWPORT_GUTTER {
            // 上方足够 ⇒ 用 bottom，距离父容器底部的偏移 = 父高度 - 光标行顶端 + GAP
            let bottom = (parent_height - cursor_top) + GAP;
            OverlayAnchor::Bottom(px(bottom))
        } else if space_below >= space_above {
            // 都放不下，下方略宽：top 贴底，列表内部 max_h 处理裁切
            let top = (parent_height - overlay_height - VIEWPORT_GUTTER).max(cursor_bottom + GAP);
            OverlayAnchor::Top(px(top.max(VIEWPORT_GUTTER)))
        } else {
            // 都放不下，上方略宽：bottom 贴顶
            let bottom = (parent_height - cursor_top + GAP).max(VIEWPORT_GUTTER);
            OverlayAnchor::Bottom(px(bottom))
        };

        let max_left = (parent_width - overlay_width - RIGHT_GUTTER).max(0.0);
        let left = cursor_left.max(0.0).min(max_left);

        (anchor, px(left))
    }

    fn builtin_command_path_anchor_cells(&self) -> f32 {
        let Some(buffer) = self.builtin_command_manager.query() else {
            return 0.0;
        };
        if !self.builtin_command_manager.is_argument_input() {
            return 0.0;
        }
        let cursor = self.builtin_command_cursor();

        let anchor_byte = self
            .scp_path_anchor_byte(buffer, cursor)
            .or_else(|| self.generic_path_anchor_byte(buffer, cursor))
            .unwrap_or(0);
        // 防御：锚点必须落在字符边界上，否则切片 panic（应用崩溃）。
        // 正常路径下各 anchor 计算已保证边界，这里兜底避免未来回归。
        let mut anchor = anchor_byte.min(buffer.len());
        while anchor > 0 && !buffer.is_char_boundary(anchor) {
            anchor -= 1;
        }
        UnicodeWidthStr::width(&buffer[..anchor]) as f32
    }

    fn generic_path_anchor_byte(&self, buffer: &str, cursor: usize) -> Option<usize> {
        // 锚到光标所在参数 token 的目录前缀之后（与补全替换的起点一致）。
        let (token_start, token_end) =
            crate::builtin_commands::generic_arg_token_range_at(buffer, cursor);
        let token = &buffer[token_start..token_end];
        let (dir_part, _) = crate::builtin_commands::PathCompletionEngine::split_path_prefix(token);
        Some(token_start + dir_part.len().min(token.len()))
    }

    fn scp_path_anchor_byte(&self, buffer: &str, cursor: usize) -> Option<usize> {
        if buffer.split_whitespace().next()? != "/scp" {
            return None;
        }
        crate::builtin_commands::scp_completion::path_anchor_byte(buffer, cursor)
    }

    /// 渲染内建命令建议浮层，并把鼠标选择转成一次显式补全。
    pub(super) fn render_builtin_command_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let view = cx.entity().clone();

        // 内建命令缓冲在面板内可能因列宽不足自动换行，浮窗需要贴着视觉光标行而非
        // PTY 光标行，否则会覆盖用户正在输入的最后一行。
        let (visual_extra_rows, visual_col) = self.builtin_command_visual_cursor(cx);

        if self.builtin_command_manager.is_argument_input() {
            let anchor_cells = self.builtin_command_path_anchor_cells();
            let (anchor, left) = self.builtin_command_overlay_position(
                cx,
                anchor_cells,
                320.0,
                288.0,
                visual_extra_rows,
                visual_col,
            );
            // 参数输入阶段：渲染路径补全浮层
            let path_completions = self.builtin_command_manager.path_completions.clone();
            let selected_index = self.builtin_command_manager.path_selected_index;
            let scroll_handle = self.builtin_command_manager.path_scroll_handle().clone();
            let history = self.builtin_command_manager.history_matches().to_vec();
            let history_selected = self.builtin_command_manager.history_selected_index();
            let view_history = view.clone();

            crate::builtin_commands::render_path_overlay(
                &path_completions,
                selected_index,
                &history,
                history_selected,
                anchor,
                left,
                theme,
                is_dark,
                &scroll_handle,
                move |index, _window, cx| {
                    view.update(cx, |this, cx| {
                        this.mutate_builtin_command(cx, |manager| manager.pick_path(index));
                    });
                },
                move |index, _window, cx| {
                    view_history.update(cx, |this, cx| {
                        this.mutate_builtin_command(cx, |manager| manager.pick_history(index));
                    });
                },
            )
            .into_any_element()
        } else {
            let (anchor, _) = self.builtin_command_overlay_position(
                cx,
                0.0,
                640.0,
                460.0,
                visual_extra_rows,
                visual_col,
            );
            // 命令名输入阶段：渲染命令建议浮层
            let suggestions = self.builtin_command_manager.suggestions();
            let selected_index = self.builtin_command_manager.selected_index();
            let history = self.builtin_command_manager.history_matches().to_vec();
            let history_selected = self.builtin_command_manager.history_selected_index();
            let view_history = view.clone();

            crate::builtin_commands::render_overlay(
                suggestions,
                selected_index,
                &history,
                history_selected,
                anchor,
                theme,
                is_dark,
                move |index, _window, cx| {
                    view.update(cx, |this, cx| {
                        this.mutate_builtin_command(cx, |manager| manager.pick(index));
                    });
                },
                move |index, _window, cx| {
                    view_history.update(cx, |this, cx| {
                        this.mutate_builtin_command(cx, |manager| manager.pick_history(index));
                    });
                },
            )
            .into_any_element()
        }
    }

    /// 推算内建命令文本换行后的视觉光标偏移。
    ///
    /// 返回 `(extra_rows, visual_col)`：
    /// - `extra_rows`：相对 PTY 光标行向下偏移的视觉行数（未换行时为 0）；
    /// - `visual_col`：换行后视觉光标所在列；未换行时调用方应继续使用 PTY 列。
    fn builtin_command_visual_cursor(&self, cx: &App) -> (usize, usize) {
        let builtin = self.builtin_command_text();
        let ime = self.ime_text();
        if builtin.is_empty() && ime.is_empty() {
            return (0, 0);
        }
        let cursor_byte = self.builtin_command_cursor();
        let term = self.terminal.read(cx);
        let bounds = term.terminal_bounds;
        let cols = bounds.num_columns();
        let cursor_col = term.last_content().cursor.column.0;
        let wrapped = crate::terminal_view::overlay_wrap::wrap_overlay_text(
            builtin,
            ime,
            cursor_byte,
            cursor_col,
            cols,
        );
        (wrapped.cursor_row, wrapped.cursor_col)
    }

    /// Clears the marked (pre-edit) text state.
    /// Called when composition is cancelled or completed.
    pub fn clear_marked_text(&mut self, cx: &mut Context<Self>) {
        if self.ime_state.is_some() {
            self.ime_state = None;
            cx.notify();
        }
    }

    /// 只有 本地/远程 shell 仍处于可接管输入的前台交互状态时，才允许 DeepTerm 拦截 `/`。
    fn can_trigger_builtin_command_here(&self, cx: &App) -> bool {
        self.terminal.read(cx).is_shell_in_foreground()
    }

    /// 判断一段新文本是否应该开启内建命令模式。
    ///
    /// 只有输入行仍为空（光标停在输入区起点）、shell 处于前台可接管状态、
    /// 且输入内容以 `/` 开头且不含换行时才会进入。空行判定由
    /// [`crate::terminal::Terminal::input_line_blank`] 完成（OSC 133;B 锚点 /
    /// 回显锚点），不再依赖按键历史启发式 flag。
    fn should_start_builtin_command(&self, text: &str, cx: &mut Context<Self>) -> bool {
        !self.builtin_command_manager.is_active()
            && text.starts_with('/')
            && !text.contains(['\n', '\r'])
            && self
                .terminal
                .update(cx, |terminal, _| terminal.input_line_blank())
    }

    /// 把文本写入内建命令缓冲，并刷新浮层。
    fn update_builtin_command(&mut self, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }

        self.mutate_builtin_command(cx, |manager| manager.update(text));
    }

    /// 清空内建命令状态。
    ///
    /// 只有原先处于激活状态时才触发一次通知，避免无意义刷新。
    /// 清空意味着本面板的内建输入结束（Ctrl+C 取消 / 提交后清理等），
    /// 广播开启时同步发送 `BuiltinEnd`，让目标面板一并清空镜像输入。
    fn clear_builtin_command(&mut self, cx: &mut Context<Self>) {
        let was_active = self.builtin_command_manager.is_active();
        self.builtin_command_manager.clear();

        if was_active {
            if !self.broadcast_suppressed.get()
                && let Some(ref callback) = self.broadcast_callback
            {
                callback(BroadcastMsg::BuiltinEnd);
            }
            cx.notify();
        }
    }

    /// 从内建命令缓冲末尾删除一个字符。
    fn pop_builtin_command(&mut self, cx: &mut Context<Self>) {
        self.mutate_builtin_command(cx, BuiltinCommandManager::pop);
    }

    /// 尝试把文本路由到内建命令缓冲。
    ///
    /// 已经在内建命令模式下时会继续追加；否则只有满足起始条件时才会新建缓冲。
    fn route_text_to_builtin_command(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        if text.is_empty() {
            return false;
        }

        if self.builtin_command_manager.is_active() || self.should_start_builtin_command(text, cx) {
            self.update_builtin_command(text, cx);
            return true;
        }

        false
    }

    /// 执行已经解析完成的内建命令。
    ///
    /// 返回 `Some(result)` 表示该命令由应用接管（不应再回落到 shell）；
    /// 返回 `None` 表示未命中注册表，调用方应把原文交给 shell。
    fn execute_builtin_command(
        &mut self,
        command_line: &str,
        cx: &mut Context<Self>,
        mode: BuiltinExecMode,
    ) -> Option<CommandResult> {
        use crate::builtin_commands::executor::global_executor;
        use crate::builtin_commands::{ArgumentParser, CommandContext, global_registry};

        // 提取命令名和参数
        let command_name = command_line
            .split_whitespace()
            .next()
            .unwrap_or(command_line);
        let argument = ArgumentParser::extract_argument(command_line, command_name);

        // 在注册表中查找命令
        let command = global_registry().find(command_name)?;

        log::info!("builtin command {}: {}", command.name, command.description);

        // 查询 shell 进程的实时工作目录
        let (process_cwd, remote_cwd) = if self.ssh_config.is_some() {
            // 远程终端：通过 OSC 序列动态追踪
            let remote_cwd = self.current_remote_working_directory(cx);
            (None, remote_cwd)
        } else {
            // 本地终端：优先使用 OSC 7 上报的 cwd。OSC 7 来自 shell prompt hook，
            // 能实时反映 shell 内建 `cd` 后的目录；进程 cwd 查询只作为兼容兜底，
            // 因为某些平台/场景下拿到的可能是启动 shell 或前台程序的旧目录。
            self.local_process_cwd(cx); // 顺带后台刷新缓存
            let process_cwd = self.current_local_working_directory(cx);
            (process_cwd, None)
        };

        // 构建命令上下文
        let ctx = CommandContext {
            terminal_view: Some(cx.entity()),
            working_directory: self.working_directory.clone(),
            process_cwd,
            remote_cwd,
            is_remote: self.ssh_config.is_some(),
            ssh_config: self.ssh_config.clone(),
        };

        // 执行命令
        let result = {
            let executor = global_executor().lock();
            executor.execute(&command, argument, ctx)
        };

        match &result {
            Some(CommandResult::OpenPath {
                path,
                line,
                col,
                ssh_config,
                terminal_cwd,
            }) => {
                // 打开编辑器 / 文件树不是弹窗，广播接收方也按各自上下文打开
                cx.emit(Event::OpenPath {
                    path: path.clone(),
                    line: *line,
                    col: *col,
                    ssh_config: ssh_config.clone(),
                    terminal_cwd: terminal_cwd.clone(),
                });
            }
            Some(CommandResult::StartTransfer { request }) => {
                if mode == BuiltinExecMode::Interactive {
                    cx.emit(Event::StartTransfer {
                        request: request.clone(),
                    });
                } else {
                    // 静默（广播接收）模式：文件传输是**全局副作用**（工作区级任务），
                    // 而不是面板局部行为。若每个接收面板都各自启动一次，同一份文件
                    // 会被并发传 N 次；并发写同一目标路径还可能损坏文件。
                    // 因此传输只由发起面板执行一次，接收面板不重复执行。
                    log::info!(
                        "Broadcast /scp suppressed on receiving panel (transfer executes once on the origin panel)"
                    );
                }
            }
            Some(CommandResult::Log { .. }) => {
                // LogOnly 命令不需要发射事件
            }
            Some(CommandResult::None) => {}
            Some(CommandResult::Error { message }) => {
                if mode == BuiltinExecMode::Interactive {
                    log::warn!("Command error: {}", message);
                    self.show_toast(message, cx);
                } else {
                    // 静默模式：仅记录日志，不弹 Toast
                    log::info!("Broadcast builtin command error (suppressed): {}", message);
                }
            }
            Some(CommandResult::FallThrough { shell_command }) => {
                // Handler 做完副作用 / 预处理，把（原始或改写过的）文本交给 shell
                let to_send = shell_command
                    .clone()
                    .unwrap_or_else(|| command_line.to_string());
                if mode == BuiltinExecMode::Interactive {
                    self.send_command_line_to_shell(&to_send, cx);
                } else if self.can_trigger_builtin_command_here(cx) {
                    // 静默模式：直接写本机 PTY，不走 write_with_broadcast，防止再次广播形成回环；
                    // 仅在 shell 处于前台时写入，避免注入正在运行的全屏程序
                    let mut data = to_send.as_bytes().to_vec();
                    data.push(b'\n');
                    self.terminal.update(cx, |terminal, _| {
                        terminal.write(&data);
                    });
                }
            }
            None => {}
        }

        result
    }

    /// 提交一条已经确定好的命令行。
    ///
    /// 如果不是应用内建命令，就把它按普通 shell 输入发回终端。
    fn submit_resolved_builtin_command(&mut self, command_line: String, cx: &mut Context<Self>) {
        self.finish_builtin_command_input(cx);

        let result = self.execute_builtin_command(&command_line, cx, BuiltinExecMode::Interactive);

        // 记录到命令历史（仅首 token 命中注册表的内建命令），供下次召回整行。
        // 只在执行成功时记录：失败的命令（如未知主机）召回出来只会再次失败。
        if crate::builtin_commands::find_builtin_command(&command_line).is_some()
            && !matches!(
                result,
                Some(crate::builtin_commands::CommandResult::Error { .. })
            )
        {
            crate::builtin_commands::history::record_command(&command_line);
        }

        match result {
            // 未命中注册表：整行回落到 shell（内部经 write_with_broadcast 广播原始输入）
            None => {
                self.send_command_line_to_shell(&command_line, cx);
            }
            // FallThrough 已在 execute_builtin_command 内部回落到 shell 并完成原始广播
            Some(CommandResult::FallThrough { .. }) => {}
            // 应用层命令已接管：把整行命令广播给组内其他面板，让面板局部命令（如 /open）
            // 在各自上下文静默执行。注意：全局副作用命令（如 /scp 的文件传输）在接收面板
            // 会被抑制（见 execute_builtin_command 的 StartTransfer 分支），只由本面板执行一次。
            // 另外不能走 Raw 广播 —— 内建命令文本从未进入 PTY，其他 shell 拿到它毫无意义。
            Some(_) => {
                if let Some(ref callback) = self.broadcast_callback {
                    callback(BroadcastMsg::BuiltinCommand(command_line));
                }
            }
        }
    }

    /// 解析并提交当前内建命令缓冲。
    fn submit_builtin_command(&mut self, force_selected: bool, cx: &mut Context<Self>) {
        let Some(command_line) = self.builtin_command_submission_text(force_selected) else {
            return;
        };

        self.submit_resolved_builtin_command(command_line, cx);
    }

    /// 广播接收方入口：以静默模式执行一条内建命令。
    ///
    /// 各面板用自己的 cwd / ssh 上下文解析并执行（命令历史、Toast、冲突弹窗等
    /// UI 副作用只在发起面板发生）；**全局副作用（/scp 的文件传输）会被抑制**，
    /// 只由发起面板执行一次。若本面板正处于内建命令输入中，先清空其缓冲。
    pub fn execute_broadcast_command(&mut self, command_line: &str, cx: &mut Context<Self>) {
        // 接收方执行不产生任何广播：清缓冲的 BuiltinEnd 已由发起面板发出，
        // 这里再发会造成冗余消息甚至回环。用守卫确保即使在 panic 时也复位标志。
        let _guard = BroadcastSuppressionGuard::new(&self.broadcast_suppressed);
        if self.builtin_command_manager.is_active() {
            self.finish_builtin_command_input(cx);
        }
        self.execute_builtin_command(command_line, cx, BuiltinExecMode::Silent);
    }

    /// 广播接收方入口：把发起面板的内建命令缓冲（文本 + 光标 + 浮层折叠）镜像到本面板。
    ///
    /// 仅在 shell 处于前台可接管输入时应用；应用期间抑制再次广播，避免回环。
    /// 补全列表由本面板按自己的 cwd / ssh 上下文独立计算（remote 目录按需异步加载）。
    pub fn apply_broadcast_builtin_input(
        &mut self,
        text: &str,
        cursor: usize,
        dismissed: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.can_trigger_builtin_command_here(cx) {
            return;
        }
        // 作用域守卫：镜像期间抑制再次广播避免回环，panic 时自动复位。
        let _guard = BroadcastSuppressionGuard::new(&self.broadcast_suppressed);
        self.mutate_builtin_command(cx, |manager| {
            manager.set_buffer(text, cursor);
            if dismissed && manager.is_active() {
                // 镜像发起面板的 ESC 折叠状态，保持浮层可见性一致
                manager.dismiss();
            }
        });
    }

    /// 广播接收方入口：同步清空本地镜像的内建输入。
    ///
    /// 对应发起面板的 Ctrl+C 取消 / 提交后清理；应用期间抑制广播避免回环。
    pub fn apply_broadcast_builtin_end(&mut self, cx: &mut Context<Self>) {
        if !self.builtin_command_manager.is_active() {
            return;
        }
        // 作用域守卫：清理镜像期间抑制广播避免回环，panic 时自动复位。
        let _guard = BroadcastSuppressionGuard::new(&self.broadcast_suppressed);
        self.finish_builtin_command_input(cx);
    }

    /// 将内置命令缓冲区的内容直接发送给 shell（不执行内置命令处理）
    fn send_builtin_command_to_shell(&mut self, cx: &mut Context<Self>) {
        let Some(command_line) = self.builtin_command_manager.query().map(|s| s.to_string()) else {
            return;
        };

        self.finish_builtin_command_input(cx);

        // 直接发送给 shell，不尝试执行内置命令
        self.send_command_line_to_shell(&command_line, cx);
    }

    /// 把一整行命令作为用户输入发回 shell，并自动补一个换行。
    fn send_command_line_to_shell(&mut self, command_line: &str, cx: &mut Context<Self>) {
        let mut data = command_line.as_bytes().to_vec();
        data.push(b'\n');
        self.write_with_broadcast(&data, cx);
    }

    /// 修改内建命令管理器状态，并统一触发一次刷新。
    fn mutate_builtin_command(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut BuiltinCommandManager),
    ) {
        // 同步"本机端 cwd"：本地终端用 shell 进程实时 cwd（后台刷新的缓存，
        // 不在按键路径同步起 lsof），远程终端用 DeepTerm 进程的初始工作目录。
        // 补全引擎拿到的 cwd 必须是当前终端 shell 的实际位置。
        let local_cwd = if self.ssh_config.is_some() {
            self.working_directory.clone()
        } else {
            self.local_process_cwd(cx)
                .or_else(|| self.working_directory.clone())
        };
        self.builtin_command_manager.set_local_cwd(local_cwd);

        // 注入"当前终端"的连接上下文：
        // - 本地终端 → ssh = None
        // - 远程终端 → ssh = Some(...)，remote_cwd 取 OSC 7 上报的实时路径
        // 这样 `/scp` 没有显式 host 的 token 会跟随当前终端所在主机
        // （远程终端走 SFTP 列远端目录，本地终端列本机文件）。
        let terminal_remote_cwd = if self.ssh_config.is_some() {
            self.current_remote_working_directory(cx)
        } else {
            None
        };
        self.builtin_command_manager
            .set_terminal_context(self.ssh_config.clone(), terminal_remote_cwd);

        // 进入 /scp 之前先把保存的 SSH 连接注入管理器，供 host / 远端目录补全使用。
        // 调用点可能很多（每次输入字符），读盘解析 ssh.json 的开销不可接受；
        // 用短 TTL 缓存：连续输入期间不重复读盘，新建/修改的连接至多 5 秒后可见。
        let should_refresh_hosts = self
            .builtin_command_manager
            .query()
            .map(|q| q.trim_start().starts_with("/scp"))
            .unwrap_or(false);
        if should_refresh_hosts {
            const SCP_HOSTS_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);
            // 需要重读：从未加载过，或缓存已过 TTL
            let needs_reload = self
                .scp_hosts_cache
                .as_ref()
                .map(|(loaded_at, _)| loaded_at.elapsed() >= SCP_HOSTS_CACHE_TTL)
                .unwrap_or(true);
            if needs_reload {
                let configs = crate::ssh::config::SshGlobalConfig::load().saved_connections;
                self.builtin_command_manager
                    .set_ssh_configs(configs.clone());
                self.scp_hosts_cache = Some((std::time::Instant::now(), configs));
            }
        }

        // 注入命令历史快照（内存克隆，不读盘），供补全弹窗召回历史整行。
        // `mutate_builtin_command` 只在内建命令上下文被调用，故无条件注入即可；
        // 注入须早于 `f()`，这样 `f()` 内部的 refresh_state 能用最新历史算 matches。
        self.builtin_command_manager
            .set_history(crate::builtin_commands::history::snapshot());

        f(&mut self.builtin_command_manager);

        // 本地/远端目录按需加载：后台读取，避免同步 read_dir 卡住 UI。
        while let Some(request) = self.builtin_command_manager.pending_local_request() {
            self.spawn_local_dir_load(request, cx);
        }
        while let Some(request) = self.builtin_command_manager.pending_remote_request() {
            self.spawn_remote_dir_load(request, cx);
        }

        // 广播缓冲最新状态（文本 / 光标 / 浮层折叠），让广播组内其他面板镜像显示
        // 同一段输入。应用远端同步（broadcast_suppressed）时不广播，防止回环。
        if !self.broadcast_suppressed.get()
            && let Some(ref callback) = self.broadcast_callback
        {
            callback(BroadcastMsg::BuiltinSync {
                text: self.builtin_command_text().to_string(),
                cursor: self.builtin_command_cursor(),
                dismissed: self.builtin_command_manager.is_dismissed(),
            });
        }

        cx.notify();
    }

    /// 后台读取本地目录并把结果回写到 `BuiltinCommandManager`。
    ///
    /// 40ms 防抖把连续击键合并成一次读盘；醒来先校验代次，过期请求直接丢弃。
    fn spawn_local_dir_load(
        &self,
        request: crate::builtin_commands::LocalCompletionRequest,
        cx: &mut Context<Self>,
    ) {
        let id = request.id;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(40))
                .await;
            let still_current = this
                .update(cx, |this, _| {
                    this.builtin_command_manager.is_local_request_current(id)
                })
                .unwrap_or(false);
            if !still_current {
                return;
            }
            let prefix = request.prefix.clone();
            let cwd = request.cwd.clone();
            let items = cx
                .background_executor()
                .spawn(async move {
                    crate::builtin_commands::PathCompletionEngine::complete(&prefix, cwd.as_deref())
                })
                .await;
            this.update(cx, |this, cx| {
                this.builtin_command_manager
                    .apply_local_completion_result(id, items);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 后台读取远端目录并把结果回写到 `BuiltinCommandManager`。
    ///
    /// 请求自带连接配置快照（见 `RemoteCompletionRequest`），不再回读磁盘上的
    /// 保存配置：当前终端的连接可能未保存/已被改名，只靠 id 查表会永远查不到。
    fn spawn_remote_dir_load(
        &self,
        request: crate::builtin_commands::RemoteCompletionRequest,
        cx: &mut Context<Self>,
    ) {
        let config = request.config;
        let abs_dir = request.absolute_dir;
        let cfg_id = config.id();

        cx.spawn(async move |this, cx| {
            let abs_dir_task = abs_dir.clone();
            let config_task = config.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    crate::ssh::sftp_fs::with_cached_session_once(&config_task, |session| {
                        let effective = if abs_dir_task == "~" {
                            session
                                .canonicalize(".")
                                .or_else(|_| session.canonicalize("~"))
                                .unwrap_or_else(|_| "/".to_string())
                        } else if let Some(rest) = abs_dir_task.strip_prefix("~/") {
                            let home = session
                                .canonicalize(".")
                                .or_else(|_| session.canonicalize("~"))
                                .unwrap_or_else(|_| "/".to_string());
                            crate::ssh::sftp_fs::join_remote_path(&home, rest)
                        } else {
                            abs_dir_task.clone()
                        };
                        let entries = session.read_dir(&effective);
                        Ok((effective, entries))
                    })
                    .unwrap_or_else(|err| (abs_dir_task, Err(err)))
                })
                .await;

            let (canonical_dir, read) = result;
            let payload = match read {
                Ok(entries) => {
                    let list: Vec<crate::builtin_commands::RemoteEntrySnapshot> = entries
                        .into_iter()
                        .map(|e| crate::builtin_commands::RemoteEntrySnapshot {
                            is_directory: matches!(
                                e.kind,
                                crate::ssh::sftp_fs::RemoteFileKind::Directory
                            ),
                            full_path: e.path,
                            name: e.name,
                        })
                        .collect();
                    Ok(list)
                }
                Err(err) => Err(err.to_string()),
            };
            this.update(cx, |this, cx| {
                // canonical 与 original 都写一次，避免 prefix 用 "~" 查不到
                let original_dir = abs_dir.clone();
                let duplicated = canonical_dir != original_dir;
                this.builtin_command_manager.apply_remote_dir_result(
                    cfg_id.clone(),
                    original_dir,
                    payload.clone(),
                );
                if duplicated {
                    this.builtin_command_manager.apply_remote_dir_result(
                        cfg_id,
                        canonical_dir,
                        payload,
                    );
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }


    /// 结束当前内建命令输入，恢复普通终端输入状态。
    fn finish_builtin_command_input(&mut self, cx: &mut Context<Self>) {
        self.clear_marked_text(cx);
        self.clear_builtin_command(cx);
    }
    /// 判断某个按键在内建命令模式下是否应该被本地吞掉。
    ///
    /// 只要这个按键本来会被编码成终端输入，就不应该再透传到 PTY。
    fn should_swallow_builtin_command_key(
        &self,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        let terminal = self.terminal.read(cx);
        let mode = terminal.last_content().mode;
        let modify_other_keys = terminal.modify_other_keys();
        to_esc_str_with_modify_other_keys(&event.keystroke, &mode, modify_other_keys).is_some()
    }

    /// 处理内建命令模式下的按键。
    ///
    /// 这里优先消费导航、补全、取消、提交等按键，避免它们落到真实 shell。
    fn handle_builtin_command_key_down(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.builtin_command_manager.is_active() {
            return false;
        }

        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;

        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
            if modifiers.control && key.eq_ignore_ascii_case("c") {
                self.finish_builtin_command_input(cx);
                return true;
            }

            // Ctrl+P / Ctrl+N 用于在列表中导航
            if modifiers.control && key.eq_ignore_ascii_case("p") {
                self.mutate_builtin_command(cx, BuiltinCommandManager::select_previous);
                return true;
            }
            if modifiers.control && key.eq_ignore_ascii_case("n") {
                self.mutate_builtin_command(cx, BuiltinCommandManager::select_next);
                return true;
            }

            // ── 光标编辑组合键 ───────────────────────────────────────────────
            // macOS 习惯：Opt+←/→ 按词移动、Opt+Backspace 删词、Cmd+←/→ 跳行首尾。
            // 仅在「无 Ctrl」时启用，避免与上面的 Ctrl 导航冲突。
            if !modifiers.control && !modifiers.function {
                // Cmd（platform）+ ←/→：跳到行首 / 行尾
                if modifiers.platform {
                    match key {
                        "left" => {
                            self.mutate_builtin_command(
                                cx,
                                BuiltinCommandManager::move_cursor_home,
                            );
                            return true;
                        }
                        "right" => {
                            self.mutate_builtin_command(cx, BuiltinCommandManager::move_cursor_end);
                            return true;
                        }
                        _ => {}
                    }
                }
                // Opt（alt）+ ←/→：按词移动；Opt+Backspace：删词
                if modifiers.alt {
                    match key {
                        "left" => {
                            self.mutate_builtin_command(
                                cx,
                                BuiltinCommandManager::move_cursor_word_left,
                            );
                            return true;
                        }
                        "right" => {
                            self.mutate_builtin_command(
                                cx,
                                BuiltinCommandManager::move_cursor_word_right,
                            );
                            return true;
                        }
                        "backspace" => {
                            self.mutate_builtin_command(
                                cx,
                                BuiltinCommandManager::delete_word_backward,
                            );
                            return true;
                        }
                        _ => {}
                    }
                }
            }

            if self.should_swallow_builtin_command_key(event, cx) {
                return true;
            }

            return false;
        }

        // 当前输入阶段（为未来可能的分支保留；Tab 目前统一用于切换高亮）
        let _is_argument_phase = self.builtin_command_manager.is_argument_input();

        match key {
            "up" => {
                self.mutate_builtin_command(cx, BuiltinCommandManager::select_previous);
                true
            }
            "down" => {
                self.mutate_builtin_command(cx, BuiltinCommandManager::select_next);
                true
            }
            "tab" => {
                // Tab / Shift+Tab 仅在补全列表中切换高亮，不直接插入。
                if modifiers.shift {
                    self.mutate_builtin_command(cx, BuiltinCommandManager::select_previous);
                } else {
                    self.mutate_builtin_command(cx, BuiltinCommandManager::select_next);
                }
                true
            }
            "backspace" => {
                self.pop_builtin_command(cx);
                true
            }
            "delete" => {
                self.mutate_builtin_command(cx, BuiltinCommandManager::delete_forward);
                true
            }
            "left" => {
                self.mutate_builtin_command(cx, BuiltinCommandManager::move_cursor_left);
                true
            }
            "right" => {
                self.mutate_builtin_command(cx, BuiltinCommandManager::move_cursor_right);
                true
            }
            "home" => {
                self.mutate_builtin_command(cx, BuiltinCommandManager::move_cursor_home);
                true
            }
            "end" => {
                self.mutate_builtin_command(cx, BuiltinCommandManager::move_cursor_end);
                true
            }
            "escape" => {
                self.clear_marked_text(cx);
                // ESC 关闭命令列表 UI，标记 dismiss 状态，但保留输入
                self.mutate_builtin_command(cx, BuiltinCommandManager::dismiss);
                true
            }
            "enter" | "return" => {
                // 回车的三段语义（参考 Warp 的渐进补全流程）：
                //  A. 浮层 visible 且**有高亮项** ⇒ 应用补全；之后判断该命令是否还需更多
                //     参数，是则追加空格触发下一阶段浮层（auto-advance），否则 hide 浮层。
                //  B. 浮层 visible 但**未高亮**（用户没按 ↓/Tab） ⇒ 仅关浮层，不补全也不
                //     提交；用户接着输入字符会自动重开浮层。
                //  C. 浮层 hidden（HiddenAfterPick / DismissedUntilReset） ⇒ 提交命令。
                let mgr = &self.builtin_command_manager;
                let overlay_visible_with_results =
                    !mgr.is_overlay_hidden() && mgr.should_render_overlay();
                let has_highlight = mgr.has_active_completion();

                if has_highlight {
                    // 选中历史项 ⇒ 回填整行后收起浮层，等待用户再次回车提交（不 auto-advance）。
                    if self
                        .builtin_command_manager
                        .history_selected_index()
                        .is_some()
                    {
                        self.mutate_builtin_command(cx, BuiltinCommandManager::complete_history);
                    } else {
                        let is_arg = mgr.is_argument_input();
                        self.mutate_builtin_command(cx, |manager| {
                            if is_arg {
                                manager.complete_path();
                            } else {
                                manager.complete();
                            }
                            manager.advance_after_pick();
                        });
                    }
                } else if overlay_visible_with_results {
                    // B：用户没选任何项，只是想关掉浮层
                    // 但如果缓冲区第一个 token 精确匹配了某个注册命令，应该提交执行
                    let first_token = self
                        .builtin_command_manager
                        .query()
                        .and_then(|q| q.split_whitespace().next());
                    let is_exact_command = first_token
                        .and_then(|name| crate::builtin_commands::global_registry().find(name))
                        .is_some();
                    if is_exact_command {
                        self.submit_builtin_command(false, cx);
                    } else {
                        self.mutate_builtin_command(cx, BuiltinCommandManager::hide_overlay);
                    }
                } else if self.builtin_command_manager.is_dismissed() {
                    // 用户已显式 ESC 取消，直接把命令发给 shell
                    self.send_builtin_command_to_shell(cx);
                } else {
                    self.submit_builtin_command(false, cx);
                }
                true
            }
            "space" => {
                self.update_builtin_command(" ", cx);
                true
            }
            _ => self.should_swallow_builtin_command_key(event, cx),
        }
    }

    /// Commits (sends) the given text to the PTY.
    /// This is called when the user confirms the input (e.g., pressing Space to select).
    pub fn commit_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if !text.is_empty() {
            self.write_with_broadcast(text.as_bytes(), cx);
        }
    }

    /// 写入数据到终端，并可选地广播给其他终端
    fn write_with_broadcast(&mut self, data: &[u8], cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, _| {
            terminal.write(data);
        });
        // 打断键会开一个宽限窗（见 `Terminal::note_interrupt_key`），把计时器
        // 拉起来；其它按键下 `ensure_agent_timer` 自己判断有没有待办。
        self.ensure_agent_timer(cx);
        // 如果有广播回调，调用它来广播输入
        if let Some(ref callback) = self.broadcast_callback {
            callback(BroadcastMsg::Raw(data.to_vec()));
        }
    }

    /// 将拖拽的文件路径写入终端
    /// 参考 alacritty 的实现，将路径格式化后粘贴到终端
    pub(super) fn add_paths_to_terminal(&mut self, paths: &[std::path::PathBuf], cx: &mut Context<Self>) {
        use itertools::Itertools;

        // 应用注册了 Kitty DnD 时，文件拖入必须走 OSC 72，而不是把路径
        // 当文本粘贴到 shell。
        if self.terminal.read(cx).kitty_dnd_registered() {
            let paths = paths.to_vec();
            self.terminal.update(cx, |terminal, _| {
                terminal.kitty_dnd_begin_file_drop(&paths, (0, 0), (0, 0));
            });
            return;
        }

        // 构建路径字符串，参考 alacritty 的实现：path + " "
        let text = paths
            .iter()
            .map(|path| {
                let path_str = path.to_string_lossy().into_owned();
                format!("{path_str} ")
            })
            .join("");

        self.terminal.update(cx, |terminal, _| {
            let bracketed = terminal
                .last_content()
                .mode
                .contains(TermMode::BRACKETED_PASTE);

            // 统一走粘贴清洗：过滤 ESC 等控制字符，防止拖拽文件名/恶意
            // 文本中的转义序列被终端当作输入执行
            let filtered = crate::terminal::terminal::sanitize_pasted_text(&text, bracketed);

            if bracketed {
                // 使用 bracketed paste 模式（单次写入，避免定界符与内容被拆开）
                let mut data = Vec::with_capacity(filtered.len() + 12);
                data.extend_from_slice(b"\x1b[200~");
                data.extend_from_slice(filtered.as_bytes());
                data.extend_from_slice(b"\x1b[201~");
                terminal.write(&data);
            } else {
                // 普通模式
                terminal.write(filtered.as_bytes());
            }
        });
    }

    // Actions
    pub fn copy(&mut self, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, cx| {
            terminal.copy(cx);
            // 复制动作收尾时收起选区（鼠标松手时的 copy-on-select 不走
            // 这里，拖选高亮保持原样）。
            //
            // 目的有二：
            // 1. 有可见反馈。deepterm 已有 copy-on-select，复制前后剪贴板
            //    内容一致时「无任何变化」看起来就是「Ctrl+C 没反应」；
            // 2. 让 Ctrl+C 能中断进程。有选区时 ctrl-c 命中复制绑定（不发
            //    0x03）；若选区不清，下一次 Ctrl+C 只会再复制一遍——想停止
            //    进程得先点一下鼠标。清掉后：第一次 Ctrl+C 复制并收起
            //    选区，第二次 Ctrl+C 走 to_esc_str → 0x03 中断前台进程。
            terminal.clear_selection();
        });
        cx.notify();
    }

    pub fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };

        // Check if clipboard contains an image
        // If so, forward Ctrl+V to let the terminal application handle it
        if clipboard.entries.iter().any(|entry| match entry {
            gpui::ClipboardEntry::Image(image) => !image.bytes.is_empty(),
            _ => false,
        }) {
            self.forward_ctrl_v(cx);
            return;
        }

        // Otherwise, paste text content with bracketed paste mode support
        if let Some(text) = clipboard.text() {
            if self.route_text_to_builtin_command(&text, cx) {
                return;
            }

            let bracketed = self.terminal.update(cx, |terminal, _| {
                terminal
                    .last_content()
                    .mode
                    .contains(TermMode::BRACKETED_PASTE)
            });

            // 粘贴前清洗：非 bracketed 模式剔除 ESC/控制字符，
            // bracketed 模式剔除粘贴定界符（防止提前结束粘贴模式而执行后续文本）
            let sanitized = crate::terminal::terminal::sanitize_pasted_text(&text, bracketed);

            if bracketed {
                // Use bracketed paste mode to preserve whitespace
                let mut data = Vec::with_capacity(sanitized.len() + 12);
                data.extend_from_slice(b"\x1b[200~");
                data.extend_from_slice(sanitized.as_bytes());
                data.extend_from_slice(b"\x1b[201~");
                self.write_with_broadcast(&data, cx);
            } else {
                // Normal mode
                self.write_with_broadcast(sanitized.as_bytes(), cx);
            }
        }
    }

    /// Forward Ctrl+V to the terminal as raw input
    /// This lets TUI applications handle clipboard images themselves
    fn forward_ctrl_v(&mut self, cx: &mut Context<Self>) {
        self.write_with_broadcast(&[CTRL_V], cx);
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, _cx| {
            terminal.clear();
        });
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, cx| {
            terminal.select_all(cx);
        });
        cx.notify();
    }

    // Scrolling
    pub fn scroll_line_up(&mut self, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, _cx| {
            terminal.scroll_line_up();
        });
        cx.notify();
    }

    pub fn scroll_line_down(&mut self, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, _cx| {
            terminal.scroll_line_down();
        });
        cx.notify();
    }

    pub fn scroll_page_up(&mut self, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, _cx| {
            terminal.scroll_page_up();
        });
        cx.notify();
    }

    pub fn scroll_page_down(&mut self, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, _cx| {
            terminal.scroll_page_down();
        });
        cx.notify();
    }

    pub fn scroll_to_top(&mut self, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, _cx| {
            terminal.scroll_to_top();
        });
        cx.notify();
    }

    pub fn scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, _cx| {
            terminal.scroll_to_bottom();
        });
        cx.notify();
    }

    pub(super) fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Keep the cursor solid while the user is actively typing.
        self.pause_blink(cx);

        // If user has scrolled up, pressing any key should scroll back to bottom
        let was_scrolled = self.terminal.update(cx, |terminal, _cx| {
            let display_offset = terminal.last_content().display_offset;
            if display_offset > 0 {
                terminal.scroll_to_bottom();
                true
            } else {
                false
            }
        });

        if was_scrolled {
            // Scroll back to bottom, then process the key
            cx.notify();
        }

        if self.handle_builtin_command_key_down(event, cx) {
            cx.stop_propagation();
            return;
        }

        let mut input_bytes: Option<Vec<u8>> = None;
        let handled = self.terminal.update(cx, |terminal, _cx| {
            let mode = terminal.last_content().mode;
            let modify_other_keys = terminal.modify_other_keys();
            if let Some(bytes) =
                to_esc_str_with_modify_other_keys(&event.keystroke, &mode, modify_other_keys)
            {
                // `write` 只需要切片；发送完把已拥有的 Vec 直接交给广播路径，
                // 避免每个按键多一次 `to_vec()` 拷贝。
                terminal.write(&bytes);
                input_bytes = Some(bytes);
                true
            } else if let Some(bytes) = plain_text_bytes(event) {
                // 编码器不负责的普通字符（`j` / `k` / 字母 / 数字……）。
                //
                // `to_esc_str` 对这类键返回 `None` 是**有意的**：kitty 协议
                // 规定未修饰字符走文本路径，不该编成 CSI u。问题在于那条
                // 文本路径要靠框架把 KeyDownEvent 转成一次文本提交，而这条
                // 转换**并不可靠**——窗口刚重连、焦点/坐标状态未就绪，或
                // 输入法处于某种状态时，事件就被吞掉了。表现出来就是
                // "nvim 里 j/k 按了没反应"，而 shell 里看起来又正常。
                //
                // herdr 的 `key_down` 对所有按键都产生字节（`key_char` 兜底），
                // 从不依赖这条转换。这里对齐同一策略：只在这一层兜底，
                // `to_esc_str` 的协议语义保持不变。
                terminal.write(&bytes);
                input_bytes = Some(bytes);
                true
            } else {
                false
            }
        });

        // 如果有输入数据且广播回调已设置，调用广播回调
        if let Some(ref bytes) = input_bytes
            && let Some(ref callback) = self.broadcast_callback
        {
            callback(BroadcastMsg::Raw(bytes.clone()));
        }

        if handled {
            // 空行 / 前台判定已由 Terminal::write 内的输入区锚点统一维护：
            // 回车写入后锚点自动失效（提示符将重绘），其余输入的回显会推动
            // 光标离开锚点。这里不再需要按按键历史猜测 shell 行是否为空。
            cx.stop_propagation();
        }
        // Otherwise, let the event propagate to EntityInputHandler
        // which will handle regular character input (including uppercase letters)
    }
}

impl EntityInputHandler for TerminalView {
    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<std::ops::Range<usize>> {
        self.marked_text_range()
    }

    fn text_for_range(
        &mut self,
        _range: std::ops::Range<usize>,
        _adjusted_range: &mut Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    /// Called when text is committed (e.g., user pressed Space to confirm CJK input).
    /// This sends the text to the terminal and clears any marked text state.
    fn replace_text_in_range(
        &mut self,
        _range: Option<std::ops::Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pause_blink(cx);
        self.clear_marked_text(cx);
        if !self.route_text_to_builtin_command(text, cx) {
            self.commit_text(text, cx);
        }
        // 对齐上游 zed（TerminalInputHandler::replace_text_in_range）：
        // 提交后光标已前移，把 IME 坐标刷到新光标处。候选窗跨提交保持
        // 打开的输入法（如微软拼音连续输入）会复用上一次的位置，不刷
        // 就会贴回旧光标。
        window.invalidate_character_coordinates();
    }

    /// Called during IME composition to update the pre-edit text.
    /// This does NOT send text to the terminal - it only updates the marked text state
    /// for display purposes (showing the candidate text while typing pinyin).
    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<std::ops::Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<std::ops::Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_marked_text(new_text.to_string(), cx);
    }

    /// Called when IME composition is cancelled (e.g., user pressed Escape).
    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.clear_marked_text(cx);
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: std::ops::Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // 不能按「ime_state 是否已有值」过滤：Windows 的
        // `WM_IME_STARTCOMPOSITION` 只在组合开始时**一次性**查询本方法
        // （gpui_windows：`handle_ime_position` → `ImmSetCandidateWindow`），
        // 而那时刻第一条 preedit 还没到达、ime_state 必为 None——若在此
        // 返回 None，候选窗就永远不会被定位，退到 IME 默认的屏幕右下角。
        // macOS 的 `firstRectForCharacterRange:` 是组合期间反复查询的，
        // preedit 到达后自然命中，所以同样的门槛在 mac 上看不出问题。
        // 上游 zed 的 `TerminalInputHandler::bounds_for_range` 同样不设
        // 门槛，始终返回光标单元格位置。
        self.terminal.update(cx, |terminal, _cx| {
            let content = terminal.last_content();
            let bounds = terminal.terminal_bounds;

            let cursor_line_in_viewport = content.cursor.line.0 + content.display_offset as i32;

            let viewport_lines = bounds.num_lines() as i32;
            if cursor_line_in_viewport < 0 || cursor_line_in_viewport >= viewport_lines {
                return None;
            }

            let cursor_x = bounds.bounds.left()
                + px((content.cursor.column.0 as f32 * bounds.cell_width.as_f32()).floor());
            let cursor_y = bounds.bounds.top()
                + px(cursor_line_in_viewport as f32 * bounds.line_height.as_f32());

            Some(Bounds {
                origin: point(cursor_x, cursor_y),
                size: gpui::Size {
                    width: bounds.cell_width,
                    height: bounds.line_height,
                },
            })
        })
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        true
    }
}
