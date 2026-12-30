use super::*;

impl TerminalView {
    // ── Scrollback search ─────────────────────────────────────────────────

    /// 打开搜索浮层：创建（或复用）输入框并聚焦。
    pub fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.active {
            // 已激活：仅重新聚焦输入框
            if let Some(input) = &self.search_input {
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            return;
        }

        self.search.active = true;
        if self.search_input.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("搜索终端内容...")
                    .placeholder_font_size(px(13.0))
                    .font_size(px(13.0))
                    .clean_on_escape()
            });
            let subscription = cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
                match event {
                    InputEvent::Change => {
                        this.schedule_search_recompute(cx);
                    }
                    InputEvent::Focus | InputEvent::Blur => {
                        // 聚焦态变化需要重绘（边框高亮在 render 时直接向 window 查询）
                        cx.notify();
                    }
                    _ => {}
                }
            });
            self._search_input_subscription = Some(subscription);
            self.search_input = Some(input);
        }
        if let Some(input) = &self.search_input {
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        // 再次打开：输入框里还留着上次的词，立即重算命中。
        let has_text = self
            .search_input
            .as_ref()
            .is_some_and(|input| input.read(cx).text().len() > 0);
        if has_text {
            self.start_search_from_scratch(cx);
        }
        cx.notify();
    }

    /// 关闭搜索浮层：清高亮、还焦点、保留输入词（再次打开时可继续）。
    pub fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.search.active {
            return;
        }
        self.search.active = false;
        self.search.matches.clear();
        self.search.active_index = 0;
        // 作废在飞的后台任务：Task drop 只是 detach，回写靠 request id 失效。
        self.invalidate_search_request();
        self.search_task = None;
        // 恢复终端焦点（搜索框抢占了 focus handle）
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// 终端内容变了就重算命中集（render 每帧调用一次）。
    ///
    /// 命中存的是 grid 绝对坐标，新输出 / scrollback 环形滚动会让它们整体漂移，
    /// 不重算则高亮画在错行、跳转也错行。持续输出时这里会被节流到
    /// [`SEARCH_DRIFT_THROTTLE_MS`]，效果等于「停手 150ms（防抖）后才算一次」。
    pub(super) fn maybe_schedule_search_for_content_change(&mut self, cx: &mut Context<Self>) {
        if !self.search.active || self.search.query.is_empty() {
            return;
        }
        let generation = self.terminal.read(cx).content_generation;
        let throttled = self
            .search_last_schedule
            .is_some_and(|t| t.elapsed() < Duration::from_millis(SEARCH_DRIFT_THROTTLE_MS));
        if generation != self.search_generation && !throttled {
            self.search_last_schedule = Some(Instant::now());
            self.schedule_search_recompute(cx);
        }
    }

    /// 自增搜索请求序号，使已发出的后台任务在回写时被判定为过期。
    fn invalidate_search_request(&mut self) {
        self.search_request_id = self.search_request_id.wrapping_add(1);
    }

    /// 调度一次命中重算（150ms 防抖）：
    /// 主线程抓 grid 快照 → **后台线程**比对 → 回主线程落地。
    ///
    /// 两个触发点：
    /// - 输入框内容变化（`InputEvent::Change`）；
    /// - 终端内容代次变化：新输出 / scrollback 环形滚动会让命中集里的
    ///   grid 绝对坐标整体漂移，不重算就会高亮错行、跳转错行。
    ///
    /// 持续输出时每帧都会重调度，等效于「停手 150ms 后才算一次」。
    fn schedule_search_recompute(&mut self, cx: &mut Context<Self>) {
        let query = self
            .search_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default();

        // 空词：直接清空，无需惊动后台线程
        if query.trim().is_empty() {
            self.invalidate_search_request();
            self.search_task = None;
            self.search.query.clear();
            self.search.matches.clear();
            self.search.active_index = 0;
            self.search_generation = self.terminal.read(cx).content_generation;
            cx.notify();
            return;
        }

        self.invalidate_search_request();
        let request_id = self.search_request_id;
        let query_for_apply = query.clone();
        let terminal = self.terminal.clone();
        self.search_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(SEARCH_DEBOUNCE_MS))
                .await;

            // 让位给更新的请求：旧任务被 drop 只是 detach，仍会跑到这里，
            // 先确认自己还是「最新一个」再干活，避免重复全量扫描。
            let still_current = this
                .update(cx, |this, _| this.search_request_id == request_id)
                .unwrap_or(false);
            if !still_current {
                return;
            }

            // 快照必须在主线程抓（要持 term 锁），代价是一次 O(字符数) 拷贝；
            // 代次也要在抓快照的同一时刻读，才能准确反映「这批命中对应哪一版内容」。
            let Ok((snapshot, snapshot_generation)) = this.update(cx, |_, cx| {
                let terminal = terminal.read(cx);
                (terminal.search_snapshot(), terminal.content_generation)
            }) else {
                return;
            };

            // 折叠 + 滑动窗口比对是整段扫描里最贵的部分，放后台线程。
            let matches = cx
                .background_spawn(async move {
                    crate::terminal::terminal::search_matches_in_snapshot(&snapshot, &query)
                })
                .await;

            this.update(cx, |this, cx| {
                // 过期结果（期间又有新请求 / 搜索已关闭）直接丢弃。
                if this.search_request_id != request_id {
                    return;
                }
                this.apply_search_matches(query_for_apply, matches, snapshot_generation, cx);
            })
            .ok();
        }));
    }

    /// 落地后台算出的命中集：尽量保持当前命中的相对位置，并把它滚到视口中央。
    fn apply_search_matches(
        &mut self,
        query: String,
        matches: Vec<crate::terminal::terminal::SearchMatch>,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        self.search.query = query.trim().to_string();
        let previous = self.search.active_match().copied();
        self.search.matches = matches;
        self.search.active_index = match previous {
            // 重算（终端输出导致坐标漂移）：按「同列优先、行号最近」找回旧命中，
            // 否则用户正在看的命中会被拽到别处。
            Some(prev) => self
                .search
                .matches
                .iter()
                .enumerate()
                .min_by_key(|(_, m)| {
                    (
                        m.start.column.0.abs_diff(prev.start.column.0),
                        (m.start.line.0 - prev.start.line.0).abs(),
                    )
                })
                .map(|(idx, _)| idx)
                .unwrap_or(0),
            // 首次搜索：从当前视口附近开始
            None => self.pick_initial_match_index(cx),
        };
        self.search_generation = generation;

        // 命中变化后把当前命中滚到视口中央
        if let Some(m) = self.search.active_match() {
            let line = m.start.line;
            self.terminal.update(cx, |terminal, _| {
                terminal.scroll_line_to_center(line);
            });
        }
        cx.notify();
    }

    /// 首次命中的选择：视口内第一个 → 视口下方最近 → （全在上方时）上方最近。
    ///
    /// 早先实现在没有「视口下方命中」时退回 index 0（最旧的一条），会把视图
    /// 一路滚回几千行之前；这里改为就近优先。
    fn pick_initial_match_index(&self, cx: &App) -> usize {
        let matches = &self.search.matches;
        if matches.is_empty() {
            return 0;
        }
        let content = self.terminal.read(cx).last_content();
        let top = -(content.display_offset as i32);
        let bottom = top + content.rows as i32 - 1;
        matches
            .iter()
            .position(|m| (top..=bottom).contains(&m.start.line.0))
            .or_else(|| matches.iter().position(|m| m.start.line.0 > bottom))
            .unwrap_or(matches.len() - 1)
    }

    /// 跳到下一个 / 上一个命中（wrap-around），并把该命中滚到视口中央。
    fn search_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.search.matches.is_empty() {
            return;
        }
        let len = self.search.matches.len();
        self.search.active_index = if forward {
            (self.search.active_index + 1) % len
        } else {
            (self.search.active_index + len - 1) % len
        };
        if let Some(m) = self.search.active_match() {
            let line = m.start.line;
            self.terminal.update(cx, |terminal, _| {
                terminal.scroll_line_to_center(line);
            });
        }
        cx.notify();
    }

    /// 打开搜索浮层时，用输入框里的既有词算一次（走同一条防抖 + 后台链路）。
    pub fn start_search_from_scratch(&mut self, cx: &mut Context<Self>) {
        self.schedule_search_recompute(cx);
    }

    /// 渲染搜索 UI：右上角搜索框（无外层浮层背景）。
    ///
    /// 样式对齐侧边栏 Host 面板的搜索框：32px 高、圆角 12、聚焦 3px accent 发光描边。
    /// 布局：搜索图标 → 输入区（transparent EditorInput）→ 命中计数 → 关闭钮。
    ///
    /// 按键：Enter / Down = 下一个命中，Shift-Enter / Up = 上一个，
    /// Escape 关闭（经 DismissSearch action，仅搜索激活时消费）。
    /// 这些按键在容器层拦截（on_key_down + stop_propagation），
    /// 不会下漏到终端输入。
    fn render_search_bar(&self, is_focused: bool, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme().ui;
        let match_count = self.search.matches.len();
        let counter: SharedString = if match_count == 0 {
            "0".into()
        } else {
            format!("{}/{}", self.search.active_index + 1, match_count).into()
        };
        let input = self
            .search_input
            .clone()
            .expect("search input must exist while search is active");
        div()
            .absolute()
            .top(px(6.0))
            .right(px(10.0))
            .id("terminal-search")
            .flex()
            .items_center()
            .gap(px(6.0))
            // 样式对齐侧边栏 Host 面板搜索框：32px 高、圆角 12、
            // 未聚焦无描边，聚焦时 3px accent 描边（发光式外圈高亮）。
            .h(px(32.0))
            .w(px(260.0))
            .px(px(10.0))
            .rounded(px(12.0))
            .bg(theme.tab_hover_background)
            .when(is_focused, |this| {
                this.border(px(3.0)).border_color(theme.accent.opacity(0.5))
            })
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                let mods = &event.keystroke.modifiers;
                let plain = !mods.control && !mods.platform && !mods.alt;
                match key {
                    // Enter / Down（无修饰）：下一个命中
                    "enter" | "return" if plain && !mods.shift => {
                        this.search_step(true, cx);
                        cx.stop_propagation();
                    }
                    // Shift-Enter / Up：上一个
                    "enter" | "return" if plain && mods.shift => {
                        this.search_step(false, cx);
                        cx.stop_propagation();
                    }
                    "down" if plain => {
                        this.search_step(true, cx);
                        cx.stop_propagation();
                    }
                    "up" if plain => {
                        this.search_step(false, cx);
                        cx.stop_propagation();
                    }
                    "escape" => {
                        this.close_search(window, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            // 搜索图标（灰，仅装饰）
            .child(
                gpui::svg()
                    .size(px(14.0))
                    .flex_none()
                    .text_color(theme.text_muted)
                    .path(Icon::MagnifyingGlass.path()),
            )
            // 输入区：transparent EditorInput 占满剩余宽度，无内建背景/高度
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .items_center()
                    .child(EditorInput::new(&input).small().transparent()),
            )
            // 命中计数：紧凑灰字，宽度固定避免输入时跳动
            .child(
                div()
                    .flex_none()
                    .min_w(px(28.0))
                    .text_size(px(11.0))
                    .text_color(if match_count == 0 {
                        theme.text_muted
                    } else {
                        theme.text
                    })
                    .text_align(gpui::TextAlign::Right)
                    .child(counter),
            )
            // 关闭按钮：终端 tab 同款 XmarkCircleFill 图标
            .child(
                gpui::svg()
                    .size(px(14.0))
                    .flex_none()
                    .cursor_pointer()
                    .text_color(theme.text_muted)
                    .path(Icon::XmarkCircleFill.path())
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _event, window, cx| {
                            this.close_search(window, cx);
                        }),
                    ),
            )
            .into_any_element()
    }

    /// BEL 到达：
    /// - 视区短促视觉闪烁（限频，防频闪）；
    /// - 视图未聚焦时点亮所属 tab 的红点（BellRangWhileUnfocused）。
    pub(super) fn on_bell(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        // 限频：150ms 内的连环铃只闪一次。
        if self
            .last_bell_at
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(150))
        {
            self.last_bell_at = Some(now);
            return;
        }
        self.last_bell_at = Some(now);

        self.bell_flash_at = Some(now);
        self.bell_flash_task = None;
        self.bell_flash_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(BELL_FLASH_MS))
                .await;
            this.update(cx, |this, cx| {
                this.bell_flash_at = None;
                this.bell_flash_task = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();

        if !self.was_focused {
            cx.emit(Event::BellRangWhileUnfocused);
        }
    }

    /// OSC 9 / 777 通知到达：信息型 Toast + 未聚焦时点亮 tab 红点。
    /// 通知不触发 BEL 闪烁（Toast 本身已是视觉反馈）。
    pub(super) fn on_notification(&mut self, title: String, body: String, cx: &mut Context<Self>) {
        self.info_toast = Some((title, body));
        self.info_toast_hide_task = None;
        self.info_toast_hide_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            this.update(cx, |this, cx| {
                this.info_toast = None;
                this.info_toast_hide_task = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();

        if !self.was_focused {
            cx.emit(Event::BellRangWhileUnfocused);
        }
    }

    /// 显示 Toast 错误通知
    pub(super) fn show_toast(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        self.toast_message = Some(("操作失败".to_string(), message));

        // 取消之前的隐藏任务
        self.toast_hide_task.take();

        // 4秒后自动隐藏
        self.toast_hide_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            this.update(cx, |this, cx| {
                this.toast_message = None;
                this.toast_hide_task = None;
                cx.notify();
            })
            .ok();
        }));

        cx.notify();
    }

    /// 渲染错误 Toast（macOS 通知中心风格横幅）
    fn render_toast(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some((title, message)) = self.toast_message.clone() else {
            return div().into_any_element();
        };
        let ui = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let weak = cx.entity().downgrade();
        let banner = crate::components::notification::notification_banner(
            "terminal-error-toast",
            "terminal-error-toast-dismiss",
            ui,
            is_dark,
            crate::components::notification::NotificationKind::Error,
            title.into(),
            message.into(),
            move |_event, _window, cx| {
                if let Some(view) = weak.upgrade() {
                    view.update(cx, |this, cx| {
                        this.toast_message = None;
                        this.toast_hide_task = None;
                        cx.notify();
                    });
                }
            },
        );
        div()
            .absolute()
            .top(px(8.0))
            .left(px(8.0))
            .right(px(8.0))
            .flex()
            .justify_end()
            .child(banner)
            .into_any_element()
    }

    /// 渲染信息型 Toast（OSC 9/777 终端通知）：macOS 通知中心风格横幅。
    fn render_info_toast(
        &self,
        title: &str,
        body: &str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let ui = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let weak = cx.entity().downgrade();
        let banner = crate::components::notification::notification_banner(
            "terminal-info-toast",
            "terminal-info-toast-dismiss",
            ui,
            is_dark,
            crate::components::notification::NotificationKind::Info,
            title.to_string().into(),
            body.to_string().into(),
            move |_event, _window, cx| {
                if let Some(view) = weak.upgrade() {
                    view.update(cx, |this, cx| {
                        this.info_toast = None;
                        this.info_toast_hide_task = None;
                        cx.notify();
                    });
                }
            },
        );
        div()
            .absolute()
            .top(px(8.0))
            .left(px(8.0))
            .right(px(8.0))
            .flex()
            .justify_end()
            .child(banner)
            .into_any_element()
    }

}

/// BEL 视觉闪烁层：视区四周一层强调色描边，透明度随剩余时间线性衰减。
///
/// 颜色用终端前景色（跟随主题），不额外引入语义色，深浅主题下均可见。
fn render_bell_flash(started: Instant, cx: &App) -> gpui::AnyElement {
    let theme = cx.theme();
    let terminal_theme = theme.terminal;
    let progress = (started.elapsed().as_secs_f32()
        / Duration::from_millis(BELL_FLASH_MS).as_secs_f32())
    .clamp(0.0, 1.0);
    let alpha = (1.0 - progress) * 0.55;
    if alpha <= 0.01 {
        return div().into_any_element();
    }

    let color = terminal_theme.foreground.opacity(alpha);
    div()
        .absolute()
        .inset_0()
        .border_2()
        .border_color(color)
        .rounded(px(4.0))
        .into_any_element()
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 记下窗口句柄：系统弹窗（Window::prompt）只能在拿到 window 的地方发，
        // 而装 hook 提示的触发点（AgentChanged 订阅）里没有 window。
        self.window_handle = Some(window.window_handle());
        let terminal = self.terminal.clone();
        let focus_handle = self.focus_handle.clone();
        let view_entity = cx.entity().clone();
        let is_focused = focus_handle.is_focused(window);

        // ── 主题色同步（OSC 10/11/12/4 查询闭环）───────────────────────────
        // 首帧与主题切换时把当前主题灌入 Term.colors：查询应答与渲染回退
        // 均以此为准（应用改色写入 Term.colors 的实时生效也经由渲染层快照）。
        {
            let theme_changed = self.applied_theme_id.as_deref()
                != Some(
                    crate::theme::ThemeState::global(cx)
                        .active_theme()
                        .id
                        .as_str(),
                );
            if theme_changed {
                let active_theme_id = crate::theme::ThemeState::global(cx)
                    .active_theme()
                    .id
                    .clone();
                let theme = crate::theme::ThemeState::global(cx).active_theme().terminal;
                self.terminal.update(cx, |terminal, _| {
                    terminal.apply_theme_colors(&theme);
                });
                self.applied_theme_id = Some(active_theme_id);
            }
        }

        // ── 搜索命中集跟随内容变化 ──────────────────────────────────────────
        // 命中存的是 grid 绝对坐标，终端一输出（新行进入 scrollback）就会整体
        // 漂移，不重算则高亮画在错行、跳转也错行。持续输出时这里会反复重调度，
        // 效果等于「停手 150ms 后才真正算一次」。
        self.maybe_schedule_search_for_content_change(cx);

        // React to focus edges so we can start/stop blinking.
        self.on_focus_changed(is_focused, cx);
        let cursor_opacity = self.cursor_opacity(is_focused, cx);
        let show_scrollbar = self.should_show_scrollbar(cx);

        // ── Kitty 动画帧推进 ──────────────────────────────────────────────────
        // 唯一驱动源：GPUI 不每 vsync 重绘，所以这里既推进动画、也安排下一次
        // 唤醒。只有"确实到换帧点"才重新调度 `cx.notify()`，静止的动画不会
        // 让渲染循环空转。换帧会 bump 图像代际，元素 prepaint 的
        // `take_kitty_damage()` 随后认出来并全量重绘。
        self.tick_kitty_animations(cx);

        // ── 光标动画 / 平滑闪烁的帧推进 ────────────────────────────────────────
        // 弹簧本身在元素 prepaint 里推进；这里只决定「还要不要下一帧」，
        // 收敛后立刻停止重绘请求。
        self.tick_cursor_animations(window, cx);

        // Pre-read terminal state needed below to avoid redundant entity locks.
        let last_scroll_time = self.terminal.read(cx).last_scroll_time.get();

        // Schedule a single refresh when the scrollbar should actually hide.
        // Polling every 100ms keeps repainting even when terminal content is unchanged.
        if show_scrollbar {
            let should_reschedule = self.scrollbar_hide_scheduled_at != Some(last_scroll_time);
            if should_reschedule {
                self.scrollbar_hide_task = None;
                self.scrollbar_hide_scheduled_at = Some(last_scroll_time);
            }
            if should_reschedule || self.scrollbar_hide_task.is_none() {
                let elapsed_since_scroll = last_scroll_time.elapsed();
                let hide_delay = SCROLLBAR_VISIBLE_AFTER_SCROLL
                    .checked_sub(elapsed_since_scroll)
                    .unwrap_or_else(|| Duration::from_millis(1));
                self.scrollbar_hide_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(hide_delay).await;
                    this.update(cx, |this, cx| {
                        if this.scrollbar_hide_scheduled_at == Some(last_scroll_time) {
                            this.scrollbar_hide_task = None;
                            this.scrollbar_hide_scheduled_at = None;
                            cx.notify();
                        }
                    })
                    .ok();
                }));
            }
        } else {
            self.scrollbar_hide_task = None;
            self.scrollbar_hide_scheduled_at = None;
        }

        // Read the mode from the per-frame snapshot instead of taking the
        // fair `term` mutex: the render path must never queue behind the PTY
        // reader's parse lease (see `Terminal::update_last_content`). The
        // snapshot is refreshed on every wakeup, so it is current enough for
        // choosing the cursor style.
        let terminal_mouse_mode = {
            let mode = self.terminal.read(cx).last_content().mode;
            mode.intersects(TermMode::MOUSE_MODE) && !mode.contains(TermMode::VI)
        };

        // 终端进入 mouse mode 时，鼠标事件已经由 ncurses、vim、tmux、lazygit 等 TUI 应用接管，
        // 此时用户在屏幕上的拖拽并不是 DeepTerm 本地文本选择，而是需要原样转发给远端应用的终端鼠标协议。
        // 参考 alacritty 的策略，这种场景下应显示普通箭头光标，而不是文本输入区域常用的 IBeam：
        // 1. 箭头能更准确表达“当前由 TUI 应用处理鼠标交互”，避免误导用户以为是在选择宿主应用文本；
        // 2. macOS 上一些全局划词/翻译工具会把 IBeam + 拖选识别为普通文本选择，并监听或改写系统剪切板；
        // 3. OSC52 复制本身由远端 TUI 通过转义序列完成，若外部工具在拖选期间介入，会造成 DeepTerm 写入成功但 Cmd+V 得到旧内容。
        // 因此只有在非 mouse mode、由 DeepTerm 自己负责本地终端选区时，才继续显示 IBeam。
        let cursor_style = if self.hovered_link.is_some() {
            CursorStyle::PointingHand
        } else if terminal_mouse_mode {
            CursorStyle::Arrow
        } else {
            CursorStyle::IBeam
        };

        // 键位上下文：有选区时追加 `selection`，让 `ctrl-c` 命中复制绑定；
        // 无选区时 `ctrl-c` 不命中任何绑定，按键继续走 on_key_down →
        // `to_esc_str` → `0x03`（中断前台进程）。
        //
        // 上下文必须手工构造：`Element::key_context` 收字符串时走
        // `KeyContext::parse`，它只认「标识符 + `key = value`」，不解析
        // `&&` 谓词（绑定侧才走 `KeyBindingContextPredicate`）。
        let mut key_context = gpui::KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add(CONTEXT);
        if self
            .terminal
            .read(cx)
            .last_content()
            .selection_range
            .is_some()
        {
            key_context.add("selection");
        }

        div()
            .id("terminal-view")
            .size_full()
            .track_focus(&self.focus_handle)
            .key_context(key_context)
            .cursor(cursor_style)
            .on_action(cx.listener(|this, _: &Copy, _window, cx| {
                this.copy(cx);
            }))
            .on_action(cx.listener(|this, _: &Paste, _window, cx| {
                this.paste(cx);
            }))
            .on_action(cx.listener(|this, _: &SelectAll, _window, cx| {
                this.select_all(cx);
            }))
            .on_action(cx.listener(|this, _: &StartSearch, window, cx| {
                this.open_search(window, cx);
            }))
            .on_action(cx.listener(|this, _: &DismissSearch, window, cx| {
                // 仅在搜索激活时消费 Escape；否则显式 propagate，
                // 让按键继续走 on_key_down → to_esc_str → PTY。
                // GPUI 的 action 在 bubble 阶段默认不再传播，
                // 不调 propagate() 会吞掉 ESC，TUI 应用永远收不到 \x1b。
                if this.search.active {
                    this.close_search(window, cx);
                    cx.stop_propagation();
                } else {
                    cx.propagate();
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_key_down(event, window, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    #[cfg(target_os = "macos")]
                    let is_cmd = event.modifiers.platform;
                    #[cfg(not(target_os = "macos"))]
                    let is_cmd = event.modifiers.control;

                    if is_cmd {
                        // 按点击坐标实时重算，不依赖 hover 缓存：
                        // 按住修饰键后不移动鼠标直接点击、或点击前终端有新输出
                        // 滚动时，缓存的行列可能为空或已指向别的文本。
                        if let Some(link) = this.hover_at_position(event.position, cx) {
                            if this.activate_hovered_link(&link, window, cx) {
                                return;
                            }
                        } else if this.hovered_link.take().is_some() {
                            cx.notify();
                        }
                    }

                    this.selecting = true;
                    // 新一次按下：重置上一次拖拽残留的自动滚动状态，
                    // 避免旧任务在新选区开始时继续滚动。
                    this.stop_selection_autoscroll();
                    this.terminal.update(cx, |terminal, cx| {
                        terminal.mouse_down(event, cx);
                    });
                    cx.notify();
                }),
            )
            // 中键/右键：转发给终端（mouse mode 下应用程序需要收到这些事件，
            // 例如 vim/tmux 的中键粘贴、less 的右键菜单）。本地模式下中键
            // 粘贴剪贴板、右键无默认行为。不参与文本选择，不动 `selecting`。
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                    this.terminal.update(cx, |terminal, cx| {
                        terminal.mouse_down(event, cx);
                    });
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                    this.terminal.update(cx, |terminal, cx| {
                        terminal.mouse_down(event, cx);
                    });
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _window, cx| {
                    // 视图内释放时，TerminalElement::paint 注册的全局释放
                    // 监听器（bubble 阶段先于本 handler 触发）通常已处理过
                    // 并清掉了 `selecting`；这里退化为兜底路径。
                    this.finish_mouse_selection(event, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|this, event: &MouseUpEvent, _window, cx| {
                    this.terminal.update(cx, |terminal, cx| {
                        terminal.mouse_up(event, cx);
                    });
                }),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, event: &MouseUpEvent, _window, cx| {
                    this.terminal.update(cx, |terminal, cx| {
                        terminal.mouse_up(event, cx);
                    });
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, cx| {
                // Ignore mouse moves while a global drag is in progress (e.g. dragging a tab or panel)
                // to prevent terminal applications like tmux from receiving spurious drag events.
                if cx.has_active_drag() {
                    return;
                }

                // Detect link modifier key state (Cmd on macOS, Ctrl elsewhere)
                #[cfg(target_os = "macos")]
                let modifiers_pressed = event.modifiers.platform;
                #[cfg(not(target_os = "macos"))]
                let modifiers_pressed = event.modifiers.control;

                // Link hover detection (only when modifier is held).
                // Priority: OSC8 hyperlink > URL regex > inferred file path.
                // 命中测试按需从当前快照现算，不需要「修饰键按下沿」的预热。
                if modifiers_pressed {
                    this.hover_at_position(event.position, cx);
                } else if this.hovered_link.take().is_some() {
                    // 修饰键松开：清除悬停（hover_at_position 只负责置位）。
                    cx.notify();
                }

                // 元素级 `on_mouse_up` 仅在指针位于本元素内时触发：若左键
                // 在视图外释放（例如拖到侧边栏/标签栏后松开），释放事件不会
                // 送达，拖拽状态会泄漏——后续悬停移动会无按键地继续扩展
                // 选区（幽灵拖拽）。此处用 `pressed_button` 检测并就地收尾。
                if this.selecting && event.pressed_button != Some(MouseButton::Left) {
                    this.selecting = false;
                    this.stop_selection_autoscroll();
                }

                this.terminal.update(cx, |terminal, cx| {
                    // Always send mouse move events in mouse mode (e.g., neovim)
                    // so the application can handle selection in real-time
                    if terminal.mouse_mode(event.modifiers.shift) {
                        terminal.mouse_move(event, cx);
                    }
                    // Also handle terminal selection if we're dragging
                    if this.selecting {
                        terminal.mouse_drag(event, cx);
                    }
                });
                // 拖拽时检测指针是否在视口上下边缘区域，启动/停止边缘
                // 自动滚动任务（鼠标静止在边缘时也能持续滚动并延伸选区）。
                if this.selecting {
                    let (position_y, line_height, viewport_height) = {
                        let term = this.terminal.read(cx);
                        let bounds = term.terminal_bounds;
                        let position = event.position - bounds.bounds.origin;
                        (position.y, bounds.line_height, bounds.bounds.size.height)
                    };
                    this.update_selection_autoscroll(position_y, line_height, viewport_height, cx);
                }
                // Only request a repaint when something visible changes.
                // - Link hover changes are already notified above (`link_changed`).
                // - Mouse-mode moves forward bytes to the PTY; the application's own
                //   redraw output drives the subsequent repaint, so no notify is needed.
                // - Active drag selection needs an immediate repaint to update the
                //   selection highlight as the cursor moves.
                if this.selecting {
                    cx.notify();
                }
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _window, cx| {
                let line_height = this.terminal.read(cx).terminal_bounds.line_height;

                // 精确滚动（触摸板）保持 1:1 像素映射；普通滚轮每格 3 行；
                // 程序接管滚轮时倍率恒为 1。不要再按事件速度放大——速度
                // 追踪会把一次触摸板滑动放大 3~8 倍，导致滚过头且摩擦感重。
                let program_owns_wheel = this.terminal.read(cx).program_owns_scroll();
                let scroll_multiplier =
                    wheel_scroll_multiplier(event.delta.precise(), program_owns_wheel);

                // Detect direction change and tell Terminal to reset accumulator.
                let current_direction = event.delta.pixel_delta(line_height).y.signum() as i32;
                let direction_changed = current_direction != 0
                    && this.last_scroll_direction != 0
                    && current_direction != this.last_scroll_direction;
                if direction_changed {
                    this.terminal.update(cx, |t, _cx| {
                        t.reset_scroll_px();
                    });
                }
                this.last_scroll_direction = current_direction;

                // 本次滚轮会不会真的改动本地画面。必须在 `scroll_wheel`
                // **之前**取：它读的是当时的模式位（`scroll_wheel` 只写
                // PTY，不改模式，所以前后取到的是同一份，但顺序上读在前
                // 更能表达"决定要不要重绘"这个因果）。
                let wheel_is_forwarded_only =
                    this.terminal.read(cx).wheel_is_forwarded_only(event.shift);

                this.terminal.update(cx, |terminal, _cx| {
                    terminal.scroll_wheel(event, scroll_multiplier);
                });

                cx.stop_propagation();
                // 程序接管滚轮时，本地画面**一个像素都没变**：`scroll_wheel`
                // 只是把 N 条鼠标报告写给程序，内容要等程序自己重绘后经
                // `Wakeup` 回来。这里再 `notify` 就是一次纯空转的整窗重绘
                // （prepaint + paint + present），而触摸板滚动事件是
                // 60–120Hz——滚动期间等于往 UI 线程塞几十上百帧空帧，
                // 与真正要画的输出帧抢同一个线程。
                //
                // 本地滚动（`wheel_is_forwarded_only == false`）必须保留这次
                // notify：`scroll_display` 改的是 display_offset，没有输出
                // 会来驱动重绘。
                if !wheel_is_forwarded_only {
                    cx.notify();
                }
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                // Clear the hovered-link highlight when the pointer leaves the
                // terminal. `on_mouse_move` only fires inside this element, so
                // without this the underline would stay stuck until the next
                // in-view mouse move (e.g. after moving to the sidebar while
                // holding Cmd).
                if !*hovered && this.hovered_link.take().is_some() {
                    cx.notify();
                }
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                this.add_paths_to_terminal(paths.paths(), cx);
            }))
            .on_drop(cx.listener(
                |this,
                 dragged: &crate::sidebar_view::file_tree_context_menu::DraggedTreeEntry,
                 _window,
                 cx| {
                    this.add_paths_to_terminal(&dragged.paths, cx);
                },
            ))
            .child(
                // Use relative positioning: terminal fills container, scrollbar floats on top
                div()
                    .relative()
                    .size_full()
                    .child(
                        // Terminal content fills entire container
                        TerminalElement::new(
                            terminal.clone(),
                            focus_handle,
                            is_focused,
                            cursor_opacity,
                            view_entity,
                        ),
                    )
                    .when(show_scrollbar, |this| {
                        // Scrollbar positioned absolutely on the right
                        // No background color - only the thumb is visible (Zed style)
                        this.child(
                            div()
                                .absolute()
                                .right(px(2.0))
                                .top_0()
                                .bottom_0()
                                // 与全应用滚动条同宽（`markdown_live::scrollbar::
                                // BAR_THICKNESS`）。终端这条独立绘制，不共用
                                // 常量，改宽度时两处要一起改。
                                .w(px(6.0))
                                .child(TerminalScrollbar::new(terminal, cx)),
                        )
                    })
                    .when(
                        self.builtin_command_manager.should_render_overlay(),
                        |this| this.child(self.render_builtin_command_overlay(cx)),
                    )
                    .when(self.toast_message.is_some(), |this| {
                        this.child(self.render_toast(cx))
                    })
                    // OSC 9/777 信息型 Toast（与错误 Toast 分层：通知场景优先展示）
                    .when_some(self.info_toast.clone(), |this, (title, body)| {
                        this.child(self.render_info_toast(&title, &body, cx))
                    })
                    // 回滚区搜索浮层（右上角）
                    .when(self.search.active, |this| {
                        // 直接向 window 查询输入框聚焦态（事件链可能丢帧，这里每次渲染都为准）
                        let is_focused = self.search_input.as_ref().is_some_and(|input| {
                            input.read(cx).focus_handle(cx).is_focused(window)
                        });
                        this.child(self.render_search_bar(is_focused, cx))
                    })
                    // BEL 视觉闪烁：视区边缘一层随时间衰减的强调色描边。
                    .when_some(
                        self.bell_flash_at
                            .filter(|t| t.elapsed() < Duration::from_millis(BELL_FLASH_MS)),
                        |this, started| this.child(render_bell_flash(started, cx)),
                    )
                    // SSH 连接进度视图覆盖层 - 在连接建立期间覆盖终端内容
                    .when_some(self.ssh_connect_view.clone(), |this, connect_view| {
                        this.child(div().absolute().inset_0().child(connect_view))
                    }),
            )
    }
}
