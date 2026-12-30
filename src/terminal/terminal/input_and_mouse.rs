use super::*;

impl Terminal {
    /// Get the total number of lines in the terminal including scrollback history
    pub fn total_lines(&self) -> usize {
        let term = self.term.lock();
        term.total_lines()
    }

    /// Get the number of visible lines in the viewport (screen lines)
    pub fn viewport_lines(&self) -> usize {
        let term = self.term.lock();
        term.screen_lines()
    }

    // Mouse handling
    pub fn mouse_mode(&self, shift: bool) -> bool {
        if shift {
            return false;
        }
        let term = self.term.lock();
        let mode = term.mode();
        mode.intersects(TermMode::MOUSE_MODE) && !mode.contains(TermMode::VI)
    }

    /// SGR-Pixels 鼠标编码（DECSET 1016）当前是否生效。
    ///
    /// 该模式的开关状态无法从 `TermMode` 读出（vte/alacritty 不认识 1016），
    /// 因此按路径分别取：
    /// - 本地终端：读线程里的扫描器写入 `local_mode_1016` 共享原子量；
    /// - 远程终端：UI 线程在 `process_pty_data` 里写入 `remote_mode_1016`。
    ///
    /// 两条路径只会有一条是活跃的，因此本地标志为假时回退到远程字段即可，
    /// 无需额外的分支判断。
    pub(super) fn sgr_pixels_active(&self) -> bool {
        self.local_mode_1016
            .load(std::sync::atomic::Ordering::Relaxed)
            || self.remote_protocol.mode_1016
    }

    /// 配色方案变化上报（DECSET ?2031）当前是否生效。
    pub fn mode_2031_active(&self) -> bool {
        self.local_mode_2031
            .load(std::sync::atomic::Ordering::Relaxed)
            || self.remote_protocol.mode_2031
    }

    /// 当前生效的 xterm `modifyOtherKeys` 级别（0 = 关闭，1 = level 1，2 = level 2）。
    pub fn modify_other_keys(&self) -> u8 {
        let local = self
            .local_modify_other_keys
            .load(std::sync::atomic::Ordering::Relaxed);
        if local != 0 {
            local
        } else {
            self.remote_protocol.modify_other_keys
        }
    }

    /// 清空旧选区并开始新选区（单次持锁，避免连续两次 term 锁）。
    fn restart_selection(&mut self, ty: SelectionType, point: AlacPoint, side: Side) {
        let mut term = self.term.lock();
        term.selection = Some(Selection::new(ty, point, side));
        self.selection_phase = SelectionPhase::Started;
    }

    fn update_selection(&mut self, mut point: AlacPoint, side: Side) -> bool {
        let mut term = self.term.lock();
        let mut selection = match term.selection.take() {
            Some(selection) => selection,
            None => return false,
        };

        point.line = std::cmp::min(point.line, term.bottommost_line());
        selection.update(point, side);
        term.selection = Some(selection);
        true
    }

    /// 将 gpui 的 click_count 归一化为 1..=3 的循环：1=字符、2=词、3=行。
    /// macOS 原生 clickCount 会随连续点击无限递增，第 4 击应回到字符选择
    /// （与 alacritty 的 1→2→3→1 循环一致），而不是落入未定义分支。
    pub(super) fn normalized_click_count(click_count: usize) -> usize {
        if click_count == 0 {
            1
        } else {
            (click_count - 1) % 3 + 1
        }
    }

    pub fn mouse_down(&mut self, e: &gpui::MouseDownEvent, cx: &mut Context<Self>) {
        let position = e.position - self.terminal_bounds.bounds.origin;

        if self.mouse_mode(e.modifiers.shift) {
            self.mouse_report_active = true;
            let point = grid_point(
                position,
                self.terminal_bounds,
                self.last_content.display_offset,
            );
            if let Some(bytes) = mouse_button_report(
                point,
                position,
                e.button,
                e.modifiers,
                true,
                self.last_content.mode,
                crate::terminal::mappings::mouse::PixelCoords::from_flag(
                    self.sgr_pixels_active(),
                    self.display_scale,
                ),
            ) {
                self.write(&bytes);
            }
            return;
        }

        match e.button {
            gpui::MouseButton::Left => {
                let (point, side) = grid_point_and_side(
                    position,
                    self.terminal_bounds,
                    self.last_content.display_offset,
                );

                // Ctrl 按住时统一为矩形选区；否则按点击次数循环：
                // 1=字符 2=词 3=行（归一化后 4 击重新回到字符选择）。
                let ty = if e.modifiers.control {
                    SelectionType::Block
                } else {
                    match Self::normalized_click_count(e.click_count) {
                        1 => SelectionType::Simple,
                        2 => SelectionType::Semantic,
                        _ => SelectionType::Lines,
                    }
                };
                self.restart_selection(ty, point, side);
                cx.emit(Event::SelectionsChanged);
            }
            // 中键：本地模式下粘贴剪贴板（终端惯例；mouse mode 下已在上方转发给应用）
            gpui::MouseButton::Middle => {
                self.paste(cx);
            }
            // 右键：本地模式下无默认行为（mouse mode 下已在上方转发给应用）
            gpui::MouseButton::Right => {}
            gpui::MouseButton::Navigate(_) => {}
        }
    }

    pub fn mouse_up(&mut self, e: &gpui::MouseUpEvent, cx: &mut Context<Self>) {
        // 释放报文必须与按下报文配对：只有 mouse_down 时确实向应用上报了
        // press（mouse_report_active），才上报 release。若中途按住/松开
        // shift 导致 mouse_mode 判定翻转，也不会发出幽灵报文或丢失配对。
        if self.mouse_report_active {
            self.mouse_report_active = false;
            let position = e.position - self.terminal_bounds.bounds.origin;
            let point = grid_point(
                position,
                self.terminal_bounds,
                self.last_content.display_offset,
            );
            if let Some(bytes) = mouse_button_report(
                point,
                position,
                e.button,
                e.modifiers,
                false,
                self.last_content.mode,
                crate::terminal::mappings::mouse::PixelCoords::from_flag(
                    self.sgr_pixels_active(),
                    self.display_scale,
                ),
            ) {
                self.write(&bytes);
            }
            return;
        }

        // 本地模式：左键释放时若存在非空选区则 copy-on-select。
        // （右键不再复制：避免与未来的上下文菜单冲突，且原实现从未被触发过。）
        if e.button == gpui::MouseButton::Left {
            self.copy(cx);
        }

        self.selection_phase = SelectionPhase::Ended;
    }

    pub fn mouse_drag(&mut self, e: &gpui::MouseMoveEvent, cx: &mut Context<Self>) {
        if self.selection_phase == SelectionPhase::Ended {
            return;
        }

        // 若左键已不再按下，说明拖拽在终端视图外结束（GPUI 元素级
        // `on_mouse_up` 仅在指针位于元素内时触发，视图外的释放不会送达）。
        // 此时收尾选择而不是继续延伸，否则后续悬停移动会无按键地
        // 继续扩展选区（幽灵拖拽）。
        if e.pressed_button != Some(gpui::MouseButton::Left) {
            self.selection_phase = SelectionPhase::Ended;
            return;
        }

        if self.mouse_mode(e.modifiers.shift) {
            return;
        }

        self.selection_phase = SelectionPhase::Selecting;
        let position = e.position - self.terminal_bounds.bounds.origin;
        self.last_mouse_position = Some(position);
        self.update_selection_at_position(position, cx);
    }

    /// 用相对于终端内容区域的像素坐标更新选区头部。
    /// display_offset 从 term 实时读取（拖拽期间自动滚动会改变它，
    /// `last_content.display_offset` 快照会滞后）。
    fn update_selection_at_position(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let display_offset = {
            let term = self.term.lock();
            term.grid().display_offset()
        };
        let (point, side) = grid_point_and_side(position, self.terminal_bounds, display_offset);
        if self.update_selection(point, side) {
            cx.emit(Event::SelectionsChanged);
        }
    }

    /// 拖拽选择时的边缘自动滚动：每次滚动 `lines` 行（正=向上进入
    /// scrollback，负=向下回到最新内容），然后用最后已知的鼠标位置
    /// 延伸选区头部到当前视口边缘。
    /// 由视图层的周期任务驱动（见 `TerminalView` 的 auto-scroll task）。
    pub fn autoscroll_selection(&mut self, lines: i32, cx: &mut Context<Self>) {
        if self.selection_phase == SelectionPhase::Ended {
            return;
        }

        let display_offset_changed = {
            let mut term = self.term.lock();
            let before = term.grid().display_offset();
            term.scroll_display(AlacScroll::Delta(lines));
            let after = term.grid().display_offset();
            before != after
        };

        if display_offset_changed {
            self.content_dirty = true;
            self.last_scroll_time.set(Instant::now());
        }

        if let Some(position) = self.last_mouse_position {
            self.update_selection_at_position(position, cx);
        }
    }

    pub fn mouse_move(&mut self, e: &gpui::MouseMoveEvent, _cx: &mut Context<Self>) {
        // Convert to local coordinates relative to terminal bounds
        let position = e.position - self.terminal_bounds.bounds.origin;
        self.last_mouse_position = Some(position);

        if self.mouse_mode(e.modifiers.shift) {
            let (point, _side) = grid_point_and_side(
                position,
                self.terminal_bounds,
                self.last_content.display_offset,
            );

            // 按网格坐标去重：MOUSE_MOTION 模式下移动事件可达数百 Hz，
            // 每个（行,列）只发一次报文（alacritty 同样按 cell 去重），
            // 否则远端应用的重绘回报会成倍放大为全帧重排版。
            //
            // **SGR-Pixels 例外**：该模式下坐标精度是像素，同一单元格内的
            // 移动也必须上报，否则应用只能拿到单元格粒度的位置。ghostty
            // 在 `mouse_encode.zig:108` 显式豁免了 `.sgr_pixels`。因此这种
            // 情况下跳过去重、也不更新 `last_reported_mouse_cell`。
            if !self.sgr_pixels_active() {
                if self.last_reported_mouse_cell == Some((point.line, point.column)) {
                    return;
                }
                self.last_reported_mouse_cell = Some((point.line, point.column));
            }

            if let Some(bytes) = mouse_moved_report(
                point,
                position,
                e.pressed_button,
                e.modifiers,
                self.last_content.mode,
                crate::terminal::mappings::mouse::PixelCoords::from_flag(
                    self.sgr_pixels_active(),
                    self.display_scale,
                ),
            ) {
                self.write(&bytes);
            }
        }
    }

    /// Scroll the terminal
    pub fn scroll_wheel(&mut self, e: &gpui::ScrollEvent, scroll_multiplier: f32) {
        let mouse_mode = self.mouse_mode(e.shift);
        let scroll_multiplier = if mouse_mode { 1. } else { scroll_multiplier };

        if let Some(scroll_lines) = self.determine_scroll_lines(e, scroll_multiplier)
            && scroll_lines != 0
        {
            if mouse_mode {
                let position = e.position - self.terminal_bounds.bounds.origin;
                let point = grid_point(
                    position,
                    self.terminal_bounds,
                    self.last_content.display_offset,
                );

                if let Some(scrolls) = scroll_report(
                    point,
                    position,
                    scroll_lines,
                    e,
                    self.last_content.mode,
                    crate::terminal::mappings::mouse::PixelCoords::from_flag(
                        self.sgr_pixels_active(),
                        self.display_scale,
                    ),
                ) {
                    // 一次写出：N 条报告本来就是同一条字节串的重复，逐条
                    // `write` 只会多出 N-1 次网格锁、帧头和唤醒（见
                    // `scroll_report` 的文档）。
                    self.write(&scrolls);
                };
            } else if !e.shift && self.in_alternate_screen() {
                // 备用屏上滚轮一律转成方向键交给程序。
                //
                // 这与 herdr 一致（`terminal.rs` 的 `scroll`：先判
                // `alt_screen()` 就发方向键）。不用 `ALTERNATE_SCROLL`
                // 作条件：它默认就开着，靠它判断等于没判断；真正该区分
                // 的是"在不在备用屏"。
                //
                // 备用屏没有回滚区，本地滚动只会把 TUI 画面平移出去。
                self.write(&alt_scroll(scroll_lines));
            } else {
                self.scroll_by(AlacScroll::Delta(scroll_lines));
            }
        }
    }

    fn determine_scroll_lines(
        &mut self,
        e: &gpui::ScrollEvent,
        scroll_multiplier: f32,
    ) -> Option<i32> {
        let line_height = self.terminal_bounds.line_height;
        if line_height <= px(0.0) {
            return None;
        }
        let line_height_f = line_height.as_f32();

        match e.touch_phase {
            // Cancelled：放弃本次手势，不提交残余的不足一行部分。
            gpui::TouchPhase::Cancelled => {
                self.scroll_px = px(0.0);
                return None;
            }
            // Started：只重置累加器，但本次事件携带的 delta 不能丢——
            // macOS 触摸板的 Began 事件可能已经带有有效位移，旧实现直接
            // `return None` 会吞掉每段滑动的第一下。
            gpui::TouchPhase::Started => {
                self.scroll_px = px(0.0);
            }
            gpui::TouchPhase::Moved | gpui::TouchPhase::Ended => {}
        }

        // 用像素精确累加，按整行提交，余数留在 `scroll_px` 里等下一次
        // 事件。不要对 viewport 高度取模：那会在视口高度不是行高整数倍
        // 时吞掉/错位小数余量，表现为滚动速率忽快忽慢、位置对不上手指。
        let delta = e.delta.pixel_delta(line_height).y.as_f32() * scroll_multiplier;
        self.scroll_px = px(self.scroll_px.as_f32() + delta);

        let lines = (self.scroll_px.as_f32() / line_height_f) as i32;
        self.scroll_px = px(self.scroll_px.as_f32() - lines as f32 * line_height_f);

        if e.touch_phase == gpui::TouchPhase::Ended {
            let fraction = self.scroll_px.as_f32() / line_height_f;
            let extra = if fraction > 0.5 {
                1
            } else if fraction < -0.5 {
                -1
            } else {
                0
            };
            self.scroll_px = px(0.0);
            let total = lines + extra;
            (total != 0).then_some(total)
        } else {
            (lines != 0).then_some(lines)
        }
    }

    /// Reset the scroll-pixel accumulator (called on direction change).
    pub fn reset_scroll_px(&mut self) {
        self.scroll_px = px(0.);
    }

    pub fn clear_selection(&mut self) {
        let mut term = self.term.lock();
        term.selection = None;
        self.selection_phase = SelectionPhase::Ended;
        // `is_cell_selected` / the render path read `last_content.selection_range`
        // instead of re-locking the term. Keep the cached value in sync here:
        // because `selection_phase` is now `Ended`, `sync()`'s else-branch will
        // NOT refresh it, so without this it would linger stale until the next
        // `content_dirty` frame.
        self.last_content.selection_range = None;
    }

    /// 全选：从 scrollback 顶行到屏幕底行（含最后一列）。
    /// 此前实现用 `Selection::new(Lines, Line(0)..Line(0))`，两个锚点相同，
    /// `to_range` 只会把范围扩展到首个逻辑行的边界——实际只选中了第一行。
    /// 正确范围应从 `topmost_line()`（scrollback 最顶部，负值）到
    /// `bottommost_line()`（屏幕底行）。
    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        let mut term = self.term.lock();
        term.selection = Some(build_select_all_selection(&term));
        // Resolve the new selection immediately so the first frame after a
        // "select all" action shows the highlight without waiting for a
        // content-dirty cycle.
        self.last_content.selection_range = term.selection.as_ref().and_then(|s| s.to_range(&term));
        self.selection_phase = SelectionPhase::Ended;
        cx.emit(Event::SelectionsChanged);
    }

    // Scrolling
    // 注意：scroll_display 只更新 term 内部的 display_offset，视口快照
    // （last_content）依赖 sync() 的 content_dirty 分支刷新。这里统一置位
    // content_dirty，否则键盘滚动后视口/选区高亮会停留在旧数据。
    /// 滚轮事件是否由程序自己处理（而非本地滚动）。
    ///
    /// 两种情形都算：
    /// - 程序开了鼠标上报（`MOUSE_MODE`）：要收到滚轮报告；
    /// - 程序在备用屏上：滚轮要转成方向键发过去。
    ///
    /// 这里的意义是**关掉客户端的滚动放大**。放大的初衷是让普通终端里
    /// "一格滚轮滚多点"，但程序接管后，每一次报告都会触发一次重绘——
    /// 乘 3~8 倍就是一次滚轮让 nvim 重绘 8 次，输出暴涨、界面卡死。
    pub fn program_owns_scroll(&self) -> bool {
        // 必须用**实时** mode，不能读 `last_content` 快照。
        //
        // 快照在拿不到网格锁时会整轮跳过（`MAX_SNAPSHOT_LOCK_SKIPS`），
        // 于是程序刚切到备用屏、快照还没更新时读到的是"普通终端"——滚轮
        // 于是走进本地 `scroll_display`，把整个 TUI 画面平移出去。这条约定
        // 由 `full_screen_detection_ignores_a_stale_render_snapshot` 钉着。
        //
        // 代价是一次 `term.lock()`；它只在滚轮事件上发生（不是每帧），
        // 可以接受。
        let mode = *self.term.lock().mode();
        mode.intersects(TermMode::MOUSE_MODE) || mode.contains(TermMode::ALT_SCREEN)
    }

    /// [`Self::scroll_wheel`] 这一次会不会**改动本地画面**。
    ///
    /// 与 [`Self::program_owns_scroll`] 的区别：那个答的是"滚轮倍率是否
    /// 归程序"，这个答的是"本次事件是否产生本地可见变化"。两者在 VI 模式
    /// 下会分叉——`scroll_wheel` 用 [`Self::mouse_mode`]，VI 模式里返回
    /// 假、于是走本地滚动（画面会变），而 `program_owns_scroll` 仍为真。
    ///
    /// 视图层用它决定要不要 `cx.notify()`：不改画面的滚轮再请求重绘，只会
    /// 得到一帧"无 damage"的整窗重绘（prepaint + paint + present），而
    /// 触摸板滚动事件是 60–120Hz。
    ///
    /// 判定必须与 [`Self::scroll_wheel`] 的分派逐条对应：
    /// - `mouse_mode` 为真 → 转发 `scroll_report`，不改画面；
    /// - 非鼠标模式只剩两种结局，**在备用屏上都改不了画面**：无 shift 时
    ///   转成方向键发给程序；有 shift 时落进 `scroll_by`，而它对备用屏
    ///   直接返回（备用屏没有回滚区，滚了就是把 TUI 平移出去）。
    ///
    /// 后一条依赖 `scroll_by` 的备用屏守卫；那边若放开，这里要一起改
    /// （`wheel_forwarding_matches_the_dispatch_in_scroll_wheel` 钉着）。
    pub fn wheel_is_forwarded_only(&self, shift: bool) -> bool {
        if self.mouse_mode(shift) {
            return true;
        }
        self.in_alternate_screen()
    }

    /// 当前是否在备用屏（全屏程序）上。
    ///
    /// 备用屏**没有回滚区**：它的那一片就是程序的全部画面。对它调用
    /// `scroll_display` 只会把画面整体平移出去，露出下面的空白——用户看到
    /// 的就是"htop / nvim 整个界面被滚走了"。
    pub fn in_alternate_screen(&self) -> bool {
        self.term.lock().mode().contains(TermMode::ALT_SCREEN)
    }

    /// 所有滚动入口的公共尾部：滚动 + 置脏 + 记录时间。
    ///
    /// 备用屏上**直接忽略**：那里没有回滚区可滚，滚了就是把 TUI 画面
    /// 平移出去。herdr 的做法是在 `scroll` 里先判 `alt_screen()`，走方向键
    /// 转发而不是 `scroll_viewport`；这里守在最底层，让所有入口（滚轮、
    /// PgUp/PgDn、Home/End、滚动条拖拽）都受同一约束。
    fn scroll_by(&mut self, scroll: AlacScroll) {
        if self.in_alternate_screen() {
            return;
        }
        let mut term = self.term.lock();
        term.scroll_display(scroll);
        drop(term);
        self.content_dirty = true;
        self.last_scroll_time.set(Instant::now());
    }

    pub fn scroll_line_up(&mut self) {
        self.scroll_by(AlacScroll::Delta(1));
    }

    pub fn scroll_line_down(&mut self) {
        self.scroll_by(AlacScroll::Delta(-1));
    }

    pub fn scroll_page_up(&mut self) {
        let lines = self.term.lock().screen_lines() as i32;
        self.scroll_by(AlacScroll::Delta(lines));
    }

    pub fn scroll_page_down(&mut self) {
        let lines = self.term.lock().screen_lines() as i32;
        self.scroll_by(AlacScroll::Delta(-lines));
    }

    pub fn scroll_to_top(&mut self) {
        self.scroll_by(AlacScroll::Top);
    }

    pub fn scroll_to_bottom(&mut self) {
        self.scroll_by(AlacScroll::Bottom);
    }

    /// Set the display offset directly (for scrollbar dragging).
    ///
    /// 必须读取实时网格 offset，不能读 `last_content.display_offset` 快照：
    /// 拖拽时同一帧内可能连续收到多个 MouseMove，而快照要到下一次
    /// render/sync 才刷新。旧实现用旧快照算 delta，后一个 move 会把前一个
    /// move 已提交的位移再叠加一次，表现为拖动越快滚得越离谱。
    pub fn set_display_offset(&mut self, offset: usize, cx: &mut Context<Self>) {
        let (current_offset, max_offset) = {
            let term = self.term.lock();
            let grid = term.grid();
            (grid.display_offset(), grid.history_size())
        };
        let target = offset.min(max_offset);
        let delta = target as i32 - current_offset as i32;
        if delta != 0 {
            self.scroll_by(AlacScroll::Delta(delta));
            cx.emit(Event::Wakeup);
        }
    }

    /// 滚动条所需的实时指标：`(total_lines, viewport_lines, display_offset, max_offset)`。
    ///
    /// 全部在同一把网格锁内读取，避免 `last_content` 快照滞后导致滚动条
    /// thumb 位置/拖拽映射落后一帧。`max_offset` 取 `history_size`，防止
    /// 滑块映射超出真实可滚范围。
    pub fn scrollbar_metrics(&self) -> (usize, usize, usize, usize) {
        let term = self.term.lock();
        let grid = term.grid();
        (
            term.total_lines(),
            term.screen_lines(),
            grid.display_offset(),
            grid.history_size(),
        )
    }

    // ── Scrollback search ─────────────────────────────────────────────────

    /// 在全部滚动区（scrollback + 屏幕）内搜索 needle（**同步，阻塞调用线程**）。
    ///
    /// 抓取当前 grid 的搜索快照（持 term 锁，成本为 O(可见字符数) 的一次拷贝）。
    ///
    /// 快照与 grid 解耦后可安全 move 到后台线程做比对，避免逐键全量扫描卡住 UI。
    pub fn search_snapshot(&self) -> SearchSnapshot {
        let term = self.term.lock();
        grid_search_snapshot(&term)
    }

    /// 把滚动位置调整到使 grid 行 `line` 尽量居中显示。
    ///
    /// `line` 为 grid 绝对坐标（屏幕顶行 = Line(0)，scrollback 为负）。
    /// 返回调整是否发生（供调用方决定是否重绘）。
    pub fn scroll_line_to_center(&mut self, line: Line) -> bool {
        let (viewport_rows, current_offset, history_size) = {
            let term = self.term.lock();
            let grid = term.grid();
            (
                grid.screen_lines(),
                grid.display_offset(),
                grid.history_size(),
            )
        };
        let target = scroll_offset_to_center(viewport_rows, history_size, line);
        if target == current_offset {
            return false;
        }
        self.scroll_by(AlacScroll::Delta(target as i32 - current_offset as i32));
        true
    }

    // Copy/Paste
    pub fn copy(&mut self, cx: &mut Context<Self>) {
        let term = self.term.lock();
        if let Some(text) = term.selection_to_string().filter(|text| !text.is_empty()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    pub fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };

        // Check if clipboard contains an image
        // If so, forward Ctrl+V to let the terminal application handle it
        if clipboard.entries.iter().any(|entry| match entry {
            ClipboardEntry::Image(image) => !image.bytes.is_empty(),
            _ => false,
        }) {
            self.write(&[crate::terminal::CTRL_V]);
            return;
        }

        // Otherwise, paste text content with bracketed paste mode support
        if let Some(text) = clipboard.text() {
            let term = self.term.lock();
            let bracketed = term.mode().contains(TermMode::BRACKETED_PASTE);
            drop(term);

            let sanitized = sanitize_pasted_text(&text, bracketed);

            if bracketed {
                // bracketed paste：单次写入，避免 start/payload/end 被拆成
                // 多个 PTY 写入块（中间可能被其他输出插入、破坏粘贴语义）
                let mut data = Vec::with_capacity(sanitized.len() + 12);
                data.extend_from_slice(b"\x1b[200~");
                data.extend_from_slice(sanitized.as_bytes());
                data.extend_from_slice(b"\x1b[201~");
                self.write(&data);
            } else {
                // Normal mode
                self.write(sanitized.as_bytes());
            }
        }
    }

    // Clear
    pub fn clear(&mut self) {
        use alacritty_terminal::vte::ansi::ClearMode;
        // 清屏后光标归位到屏幕左上角，旧锚点坐标必然过期。
        self.input_area_start = None;
        let mut term = self.term.lock();
        term.clear_screen(ClearMode::All);
    }
}
