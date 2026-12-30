use super::*;

impl Terminal {
    /// 处理 PTY/SSH 原始输出。
    ///
    /// 所有原始 bytes 都先经过这里旁路识别 OSC 7，再继续喂给 alacritty 的 VTE
    /// parser。这样不需要改 vte/alacritty 上游源码，也不会改变终端渲染数据流。
    pub(super) fn handle_pty_data(
        &mut self,
        data: &[u8],
        require_local_osc7_host: bool,
        cx: &mut Context<Self>,
    ) {
        // 分段喂入：处理某个 OSC 时，其前置文本已经过 vte 解析，
        // 这样 OSC 133;B 捕获的光标位置精确反映提示符末尾，
        // 不受同 chunk 后续回显的影响。需要由应用层消费的 OSC
        // 序列（如 133;B、cwd 更新）在此被拦截，OSC 52 等则透传给 vte；
        // Kitty 图形 APC 同样在此被摘出交给扫描器。
        self.process_pty_data(data, require_local_osc7_host, cx);

        // 同步更新卡住了吗？卡住就起一个定时器，到点强制解冻。
        //
        // 这一条对齐 herdr 的 `MAX_HOLD`（`herdr-app/src/vt.rs:1674`）：
        // 程序发了 `?2026h` 却没能发出收尾的 `?2026l`（丢帧、崩溃、写一半）
        // 时，vte 会**永久停止解析**并把后续字节囤起来。没有这个兜底，
        // 界面就冻结在最后一帧——用户看到的就是"TUI 直接卡死"。
        self.watch_sync_hold(cx);

        // 扫描器刚产生的协议应答（如 `OK`、隐式 id 回报）回写给远端。
        self.flush_kitty_replies();
        // 远程路径的扫描发生在本线程，图像变更同步是即时的。
        self.sync_kitty_state();

        // 标记内容已更新
        self.note_output();

        // 远程路径不走本地读线程（`local_pty`），也不发 AlacTermEvent::Wakeup，
        // 在这里比对焦点上报模式位（本地终端的同类检查在 process_event）。
        self.check_focus_mode_enabled();
    }

    /// 比较焦点上报模式位与上次快照，捕获应用 DECSET ?1004h 的开启跳变，
    /// 按需补发当前焦点状态（xterm 约定：开启时立即上报一次基线）。
    ///
    /// Wakeup 路径不能阻塞在网格锁上：`try_lock_unfair` 拿不到就置
    /// `focus_check_pending`，等下一次 `update_last_content` 持锁时补检。
    /// 这样既不会漏掉「应用刚开启 1004」的跳变沿，也不会让读线程的 lease
    /// 把 UI 卡在 `__psynch_cvwait`（9/25 采样 46.5%）。
    pub(super) fn check_focus_mode_enabled(&mut self) {
        let mode = match self.term.try_lock_unfair() {
            Some(term) => *term.mode(),
            None => {
                self.focus_check_pending = true;
                return;
            }
        };
        self.apply_focus_mode(mode);
    }

    /// 根据一份已读到的 mode 更新焦点上报状态。
    pub(super) fn apply_focus_mode(&mut self, mode: TermMode) {
        self.focus_check_pending = false;
        let focus_mode_now = mode.contains(TermMode::FOCUS_IN_OUT);
        if focus_mode_now != self.focus_mode_reported {
            self.focus_mode_reported = focus_mode_now;
            if focus_mode_now {
                // `report_focus_state` 只读 last_content.mode，不会再加锁；
                // 这里把刚读到的 mode 先写进快照，保证基线报得出去。
                self.last_content.mode = mode;
                self.report_focus_state();
            }
        }
    }

    /// 处理从 SSH 接收的数据
    pub fn process_ssh_data(&mut self, data: &[u8], cx: &mut Context<Self>) {
        self.handle_pty_data(data, false, cx);
    }

    pub fn handle_remote_data(&mut self, data: &[u8], cx: &mut Context<Self>) {
        self.process_ssh_data(data, cx);
        cx.emit(Event::Wakeup);
    }

    /// 守护进程报告：这个终端里的**程序退出了**。
    ///
    /// 与"连接断了"是两件事，必须分开处理：
    /// - 程序退出 → 和本地终端的 `ChildExit` 一样，走 `CloseTerminal` /
    ///   `ProcessExited`，界面该关面板就关面板；
    /// - 连接断了 → 什么都不做，程序还在守护进程里跑，等重连
    ///   （见 `daemon::session` 的说明）。
    ///
    /// 混为一谈的后果：网线一抖，用户所有终端都被判成"已退出"并关掉面板，
    /// 而实际上程序全都还活着。
    /// 与守护进程的连接彻底断了，且挂接不回去。
    ///
    /// 与 [`Self::handle_program_exit`] 是**相反**的语义：程序可能还在
    /// 守护进程里活着，只是我们看不到了。所以这里**不关面板、不报
    /// "已退出"**——那会让用户以为任务死了从而重启一遍，而实际上原来的
    /// 还在后面跑。
    ///
    /// 做法：往屏幕上写一行说明，并把状态标成"连接丢失"。用户能看到
    /// 发生了什么，也能自己决定要不要重连。
    pub fn handle_connection_lost(&mut self, cx: &mut Context<Self>) {
        log::warn!(
            "与守护进程的连接丢失，终端 {:?} 无法挂接回去",
            self.attached_address()
        );
        // 用一行可见的提示代替静默冻结：终端停在最后一屏且不再更新，
        // 用户最先怀疑的是"程序卡住了"，而不是"连接断了"。
        let notice = "\r\n\x1b[33m[deepterm] 与终端守护进程的连接已断开。\r\n\
                      程序可能仍在运行；重新打开 deepterm 可尝试接回。\x1b[0m\r\n";
        self.process_ssh_data(notice.as_bytes(), cx);
        self.note_output();
        cx.emit(Event::Wakeup);
    }

    pub fn handle_program_exit(&mut self, cx: &mut Context<Self>) {
        log::info!("挂接式终端的程序已退出: {:?}", self.attached_address());
        // 先把最后一点输出刷上屏，再报退出——否则用户永远看不到
        // 那条 "command not found" 之后的提示。
        self.flush_kitty_replies();
        self.sync_kitty_state();
        self.note_output();
        cx.emit(Event::CloseTerminal);
    }

    /// 记录一次「输出进网格」：快照失效 + 输出时刻 + 代际自增。
    ///
    /// 三件事永远一起发生——代际用于缓存/搜索失效，时刻用于扫光动画与
    /// agent 计时器的时间窗。分开写迟早会有某个入口漏掉其中一件。
    pub(super) fn note_output(&mut self) {
        self.content_dirty = true;
        self.content_generation += 1;
        self.last_output_at = Some(std::time::Instant::now());
    }

    /// 目前是否「正在持续输出」（见 [`AGENT_STREAM_WINDOW`]）。
    pub fn output_streaming(&self, window: Duration) -> bool {
        self.last_output_at.is_some_and(|at| at.elapsed() < window)
    }

    /// 距离「不再算正在输出」还有多久；已经停了（或从未输出）时返回 `None`。
    ///
    /// 给 agent 计时器用：正在输出时它要把唤醒点排在这个窗口的末尾，
    /// 否则扫光的关闭要等到下一次事件或 30 分钟的静默兜底。
    pub(super) fn output_stream_remaining(&self, window: Duration) -> Option<Duration> {
        let at = self.last_output_at?;
        let elapsed = at.elapsed();
        (elapsed < window).then(|| window - elapsed)
    }

    /// 处理本地读线程的通知。
    ///
    /// 读线程只做 vte 解析（不需要 `Context`），凡涉及事件派发/重绘的
    /// 副作用统一回到 UI 线程在这里完成。
    /// `pub(crate)` 而非私有：测试要能灌一条 OSC 走**本地**这条真实入口
    /// （远程那条是 `handle_remote_data`，两者在 OSC 处理上并不等价）。
    pub(crate) fn handle_local_notice(
        &mut self,
        notice: crate::terminal::local_pty::LocalNotice,
        cx: &mut Context<Self>,
    ) {
        use crate::terminal::local_pty::LocalNotice;
        match notice {
            LocalNotice::Wakeup => {
                // 字节已被读线程解析进 `term`，这里只负责触发重绘。
                // 协议应答的常规回写由读线程取走并直写 PTY；这里的
                // `flush_kitty_replies` 只兜底 UI 侧扫描产生的应答
                // （两条路径靠 `mem::take` 互斥，见 `KittyReplySink`）。
                self.flush_kitty_replies();
                self.sync_kitty_state();
                self.note_output();
                cx.emit(Event::Wakeup);
                self.check_focus_mode_enabled();
            }
            LocalNotice::ChildExit(status) => {
                // 退出事件已由读线程通过 `ZedListener` 发出（process_event
                // 会处理 CloseTerminal / ProcessExited）；这里只兜底触发一次重绘，
                // 保证 drain 出来的最后一段输出能上屏。
                self.flush_kitty_replies();
                self.sync_kitty_state();
                self.note_output();
                cx.emit(Event::Wakeup);
                let _ = status;
            }
            LocalNotice::Osc { content, cursor } => {
                // agent 事件与桌面通知共用 OSC 777 信道，必须**先**试 agent 解析：
                // 否则会落进 handle_local_osc → try_handle_osc_sequence →
                // parse_notification_osc，弹出一条虚假桌面通知（同远程侧的排序理由）。
                //
                // 顺序必须在这个分支里，不能塞进 `handle_local_osc` 内部靠后的位置
                // ——那时通知已经发出去了。
                if let Some(event) = crate::agent::parse_agent_event(&content) {
                    self.apply_agent_events(&[event], cx);
                } else {
                    self.handle_local_osc(&content, Some(cursor), cx);
                }
            }
            LocalNotice::Error(reason) => {
                log::error!("本地 PTY 读线程错误: {reason}");
            }
        }
    }

    /// 判定读线程报来的一条 OSC 是否由应用层消费。
    ///
    /// 与远程路径的关系：远程路径在 `process_pty_data` 里就地判定；本地路径的
    /// 判定发生在序列被读线程**旁路通知**之后（判定要 `Context` 与 `Terminal`
    /// 字段，读线程都没有）。字节本身不必在这里补喂——扫描器已按原位置喂给
    /// vte 了（见 `NoticeOscSink`），这里只做「是否消费」的判定，避免与 vte
    /// 争抢同一序列的处理权。
    ///
    /// `cursor_at_sequence`：见 [`Self::try_handle_osc_sequence`]。本地路径必须
    /// 由读线程带上（同 chunk 的后续字节已经解析完），不能现读光标。
    ///
    /// `require_local_osc7_host = true`：这条序列来自本机 PTY，OSC 7 的 host
    /// 必须解析为**本机**才采信。远程路径传 `false`（host 属于远端，不该拿
    /// 本机 hostname 比对）。这正是两条管线共用 `try_handle_osc_sequence` 时
    /// 唯一需要区分的语义。
    fn handle_local_osc(
        &mut self,
        content: &[u8],
        cursor_at_sequence: Option<(i32, u32)>,
        cx: &mut Context<Self>,
    ) {
        self.try_handle_osc_sequence(cx, content, true, cursor_at_sequence);
    }

    /// 把一批 agent 事件并入状态。
    ///
    /// 与 tty7 的 `apply_agent_signals` 的差异（均为刻意）：
    /// - 无 daemon 通知通道，改用 `Event::AgentChanged` 让订阅方主动取状态；
    /// - 不接收 `notification` 参数——deepterm 的桌面通知与 agent 状态**不关联**
    ///   （已确认：普通通知完全忽略，状态只由 hook 事件驱动）；
    /// - 无 `rich` / `launch_argv`——那两个服务于 daemon 跨重启保留 pane 状态，
    ///   本仓库没有 daemon（见 `cli_agent.rs` 对 `AgentSessionState` 的说明）。
    pub fn apply_agent_events(&mut self, events: &[AgentEvent], cx: &mut Context<Self>) {
        if events.is_empty() {
            return;
        }
        let before_agent = self.foreground_agent;
        let before_session = self.agent_session.clone();

        for event in events {
            // hook 自己声明的 agent 是**兜底**：进程检测认不出（包装器、临时进程名）
            // 时才采信；已经认出来的不覆盖——检测结果来自真实进程，比事件里的自称可靠。
            if self.foreground_agent.is_none() && event.agent.is_some() {
                self.foreground_agent = event.agent;
            }
            // 门控建 session：仅当"确实有 agent"时才建，避免杂散 sentinel 输出
            // 凭空造出一个没有 agent 的孤儿 session（那会让界面显示状态点却无图标）。
            if self.agent_session.is_none()
                && (event.agent.is_some() || self.foreground_agent.is_some())
            {
                self.agent_session = Some(AgentSessionState::default());
            }
            if let Some(session) = self.agent_session.as_mut() {
                session.apply_event(event);
            }
        }
        // 事件到了：静默计时重置，宽限窗里等的那个中断也不需要再猜了——
        // 这条事件本身就是 agent 对那个按键的回应（或与它无关的新活动）。
        self.agent_last_event = Some(std::time::Instant::now());
        self.agent_interrupt_pending = None;

        // 两个判定**不可合并**：agent 身份可能单独变化而 session 全等。
        // 例如 session_id 已经设好、status 已经是 Idle 时再收一条 `SessionStart`，
        // session 前后完全相同，但若这次事件顺带把 `foreground_agent` 从 None 补成了
        // `Some(Claude)`（兜底路径），界面必须刷新才显示得出图标。
        // tty7 的片段只判 session，照抄会静默丢掉这类"纯身份"变更。
        //
        // 这里能直接比整份 session，前提是它**没有**「每个事件都变」的字段：
        // 曾经有个 `activity`（工具调用计数）在 `ToolComplete` 里自增，于是
        // 一个回合里几十次 `ToolComplete` 每次都判为"变了"，每次都发
        // `AgentChanged`，订阅方白重绘、白转发。那个字段已删除（它当时也没有
        // 任何渲染消费方）。**新增字段时请确认它不会在状态未变时自增。**
        if self.foreground_agent != before_agent || self.agent_session != before_session {
            cx.emit(Event::AgentChanged);
        }
    }

    /// 前台 agent 身份的**权威**写入：`Some` 建立身份，`None` 表示确认退出了。
    ///
    /// `None` 会一并清掉 `agent_session`——所以调用方必须确认「真的没有 agent」，
    /// 而不是「这一次没查出来」。
    ///
    /// 两条管线的「回到 None」机制并不对称，各自都在这条路径上落地：
    /// - 本地：`tcgetpgrp(fd) == shell_process_group_id` 时 `detect_agent_for_local`
    ///   直接返回 `None`，连 argv 都不取。但检测是**轮询**，它的 `None` 不可靠，
    ///   所以走 [`Self::apply_detected_agent`] 而不是这里。
    /// - 远程：没有 pgrp 概念，壳集成回到提示符时会**重新上报 shell 自己的 basename**
    ///   （`crates/vt/assets/shell-integration/zsh/deepterm-integration:126` 发 `OSC 1337;Proc=zsh`），
    ///   解析时会把 shell 名归一化成 `remote_process_name = None`；
    ///   这是**事件驱动**、结论明确，所以直接调这里。
    ///
    /// 值不变时不发事件（检测按 TTL 周期性跑，重复结果很多）。
    /// 测试用：把「最近一次输出时刻」置为现在。
    ///
    /// 真实路径是 PTY 读到字节时更新；headless 终端没有 PTY，测试需要
    /// 直接伪造这个事实来验证「输出驱动的状态推断」。
    #[doc(hidden)]
    pub fn mark_output_for_tests(&mut self) {
        self.last_output_at = Some(std::time::Instant::now());
    }

    /// 测试用：写 agent 的回合状态（模拟 agent 上报）。
    #[doc(hidden)]
    pub fn set_session_status_for_tests(&mut self, status: AgentStatus) {
        self.agent_session
            .get_or_insert_with(AgentSessionState::default)
            .status = status;
    }

    pub fn set_foreground_agent(&mut self, agent: Option<CLIAgent>, cx: &mut Context<Self>) {
        if self.foreground_agent == agent {
            return;
        }
        if agent.is_none() && self.agent_session.is_some() {
            self.agent_session = None;
        }
        self.foreground_agent = agent;
        cx.emit(Event::AgentChanged);
    }

    /// 进程检测结果的写入路径。
    ///
    /// 与 [`Self::set_foreground_agent`] 的区别在于**`NoAgent` 与 `Unavailable`
    /// 被区别对待**：检测是每 500 毫秒一次的轮询，它「查不了」和「查了、前台不是
    /// agent」是两件事，混为一谈会让图标乱闪。
    ///
    /// - [`LocalAgentProbe::Agent`]：认出来了，更新身份。
    /// - [`LocalAgentProbe::NoAgent`]：前台确实是个我们认识的程序序列里
    ///   没有的东西（shell 提示符、`vim`、`grep`…）。**这是有效结论**：
    ///   agent 已经退到后台或退出了，图标该落回去。
    /// - [`LocalAgentProbe::Unavailable`]：没有 fd、`tcgetpgrp` 失败、
    ///   取不到 argv。**这不是结论**，保持现状。
    ///
    /// 为什么 `Unavailable` 必须保持现状：agent 启动的瞬间、或它 fork 出的
    /// 短命子进程短暂占据前台时，检测会连续几轮拿不到有效结果。如果那时把
    /// 身份清掉，tab 上的图标就会闪一下再回来，而 hook 报的状态点更是会
    /// 直接消失且**不会自己恢复**——hook 要等下一个回合事件才再报一次。
    ///
    /// 取舍是「宁可多留一会儿」而不是「宁可闪一下」：图标多留一会儿是轻微
    /// 的信息滞后，闪一下则是明显的视觉噪声。
    pub fn apply_detected_agent(&mut self, probe: LocalAgentProbe, cx: &mut Context<Self>) {
        let LocalAgentProbe { argv, outcome } = probe;
        // 「查不了」：身份与 argv 都保持现状（见 [`LocalAgentOutcome`]）——
        // 这一支必须在写 argv **之前**判掉，否则一次短暂的读失败会把
        // 前台程序抹成「什么都没有」。
        let agent = match outcome {
            LocalAgentOutcome::Agent(agent) => Some(agent),
            LocalAgentOutcome::NoAgent => None,
            LocalAgentOutcome::Unavailable => return,
        };

        // argv 是「终端里跑的是什么」的唯一原始输入：标签方块的程序识别
        // （`crate::programs`）全靠它，而不只是 agent 身份。
        // `NoAgent` 且 argv 为 `None` 表示 shell 回到了前台，此时清空是**结论**，
        // 不是「查不了」——两者在上面已经分流。
        let argv_changed = argv.as_ref() != self.foreground_argv.as_ref();
        self.foreground_argv = argv;

        let agent_changed = self.foreground_agent != agent;
        self.set_foreground_agent(agent, cx);
        // 身份没变但程序变了（`vim` → `nvim`、shell → `htop`）也要让上层
        // 重画，否则标签会一直举着旧图标。
        if argv_changed && !agent_changed {
            cx.emit(Event::TitleChanged);
        }
    }

    /// 应用守护进程报来的前台进程信息。
    ///
    /// # 为什么需要从守护进程拿
    ///
    /// 挂接式终端的 PTY 在守护进程里，客户端**没有 master fd**，于是
    /// `tcgetpgrp` 查不了、`foreground_process_name()` 永远返回 `None` ——
    /// Tab 标签只能退回 `shell_name()`，重启后一律显示 `bash`，且程序图标
    /// 也跟着错。
    ///
    /// 这个入口把守护进程的结论写进与本地探测**同一组字段**
    /// （`foreground_argv` / `foreground_agent`），于是标签、图标、agent
    /// 状态点等所有下游消费者都无需区分终端类型。
    ///
    /// # 另外两条必须一并补齐的状态
    ///
    /// `remote_process_name` 与 `shell_program` 在本地探测路径里根本不存在
    /// （它们只服务远程终端），而 GUI 侧唯一的历史写入点是
    /// `OSC 1337;Proc=`。重开 GUI 后 attach 只重放整屏快照、不回放历史
    /// OSC，于是：
    ///
    /// - `tab_label` 的远程分支取 `remote_process_name` 得到 `None`，标签
    ///   少了"正在跑什么"那一段；
    /// - 空闲时连 shell 名都没有，标签只剩主机名；
    /// - `needs_close_confirmation` 读的也是 `remote_process_name`，关闭
    ///   正在跑 `nvim` 的远端面板不再弹确认。
    ///
    /// 守护进程每 500ms 实测一次这两件事，且快照会在 `subscribe` 时补发，
    /// 所以落到这里就是重启后唯一可靠的数据来源。
    pub fn apply_daemon_meta(
        &mut self,
        meta: crate::daemon::terminal::TerminalMeta,
        cx: &mut Context<Self>,
    ) {
        // 重开 GUI 后 GUI 侧没有看到历史 OSC，窗口标题与 cwd 只能在 Meta
        // 快照里带回；有值就写进与本地 OSC 相同的字段。
        let title_changed = if let Some(title) = meta.title.clone()
            && self.window_title.as_deref() != Some(title.as_str())
        {
            self.window_title = Some(title);
            true
        } else {
            false
        };
        let pid_changed = if let Some(pid) = meta.pid
            && self.child_process_id != Some(pid)
        {
            self.child_process_id = Some(pid);
            true
        } else {
            false
        };
        if let Some(cwd) = meta.cwd.clone()
            && self.reported_working_directory.as_deref() != Some(cwd.as_str())
        {
            self.reported_working_directory = Some(cwd.clone());
            cx.emit(Event::WorkingDirectoryChanged(cwd));
        }
        if title_changed || pid_changed {
            cx.emit(Event::TitleChanged);
        }

        // 守护进程说"前台就是 shell"：这是一条**有效结论**，要清空而不是保持。
        //
        // 与本地探测的 `LocalAgentOutcome::Unavailable` 相反：那里是"查不了"，
        // 必须保留旧值；这里是"查了，确实没有程序"。
        let argv_changed = meta.argv.as_ref() != self.foreground_argv.as_ref();
        self.foreground_argv = meta
            .argv
            .clone()
            .or_else(|| meta.foreground.as_ref().map(|name| vec![name.clone()]));

        // 远程终端的"前台程序名"：与 `OSC 1337;Proc=` 是同一个字段的两个
        // 来源（运行期事件 / 进程探测快照）。先记 `None` 也要写——那是
        // "回到 shell"的结论，留着旧程序名会让标签停在已经退出的程序上。
        let process_changed = meta.foreground != self.remote_process_name;
        self.remote_process_name = meta.foreground.clone();

        // shell 名只在 spawn 时确定，客户端拿不到；空值时保持原值，避免旧
        // 版本 core（不报这个字段）把已有名字抹掉。
        if let Some(shell) = meta.shell.clone() {
            self.shell_program = Some(shell);
        }

        // 复用同一套 agent 识别，保证本地/挂接两条路径的结论一致。
        //
        // 空的自定义映射是有意的：它是**用户配置**（包装器名 → agent slug），
        // 由 `TerminalView` 那一层持有；这里拿不到 `App`，而认错一个自定义
        // 包装器的代价（标签晚 500ms 才更新）远小于把它写成另一套识别逻辑。
        // 内置 agent 的识别不依赖它。
        let agent = meta.agent.or_else(|| {
            self.foreground_argv.as_deref().and_then(|argv| {
                CLIAgent::detect_from_argv_with(argv, &std::collections::HashMap::new())
            })
        });

        let agent_changed = self.foreground_agent != agent;
        // **「没有 agent 就没有 session」这条不变量由这里兜底。**
        //
        // 守护进程的 `compose_terminal_meta` 目前保证不会报出
        // `agent: None, agent_session: Some(..)`，但那是另一个进程的约定，
        // 隔着协议边界；不能把它当成客户端状态的唯一保障。版本错配、mock、
        // 或以后新增的生产者都可能送出这个组合，落地后会留下一个没有图标
        // 却一直亮着的状态点，而本地没有任何路径把它消掉。
        let next_session = if agent.is_none() {
            None
        } else {
            meta.agent_session
        };
        let session_changed = self.agent_session != next_session;

        if agent_changed {
            // 走 setter：它维护「清空 agent ⇒ 清空 session」，并 emit
            // `AgentChanged`。直接写字段就绕过了这条不变量——本函数此前
            // 正是在这里把它丢掉的。
            self.set_foreground_agent(agent, cx);
            self.agent_session = next_session;
        } else if session_changed {
            // agent 没变、只有回合状态变了（hook 又报了一次），或者当前
            // 正处于「agent 已是 None 但 session 还留着」的不一致状态：
            // 后者会被 setter 的提前返回放过，只能在这里修掉。
            self.agent_session = next_session;
            cx.emit(Event::AgentChanged);
        }

        if !agent_changed && !session_changed && (argv_changed || process_changed) {
            cx.emit(Event::TitleChanged);
        }
    }

    /// 本地前台 agent 检测。
    ///
    /// **必须在后台线程调用**：macOS 走 `sysctl`，Linux 读 `/proc`。之所以做成
    /// 自由函数而不是 `Terminal` 方法，就是因为后台线程不能碰 `Terminal`——
    /// 这里只接受两个 `Copy` 值。
    #[cfg(unix)]
    pub fn detect_agent_for_local(
        pty_master_fd: Option<i32>,
        shell_process_group_id: Option<i32>,
    ) -> LocalAgentProbe {
        // 「查不了」和「查了，不是 agent」必须区分开——见 [`LocalAgentOutcome`]。
        let unavailable = LocalAgentProbe {
            argv: None,
            outcome: LocalAgentOutcome::Unavailable,
        };
        let Some(fd) = pty_master_fd else {
            return unavailable;
        };
        // SAFETY:`tcgetpgrp` 只读查询，传入存活的 pty master fd；
        // 失败返回 -1，由下面判掉。
        let pgid = unsafe { libc::tcgetpgrp(fd) };
        if pgid < 0 {
            return unavailable;
        }
        // shell 在前台：这是**确定**的「前台不是 agent」，属于有效结论。
        // argv 交给上层按 shell 名补（`shell_program` 有更准的那一份）。
        if shell_process_group_id == Some(pgid) {
            return LocalAgentProbe {
                argv: None,
                outcome: LocalAgentOutcome::NoAgent,
            };
        }
        // 取不到 argv（进程已退出、权限不足）：退回「查不了」，
        // 不能据此断言前台不是 agent。
        let Some(argv) = crate::terminal::foreground_argv::foreground_argv(pgid as u32) else {
            return unavailable;
        };
        let outcome = match CLIAgent::detect_from_argv_with(&argv, &HashMap::new()) {
            Some(agent) => LocalAgentOutcome::Agent(agent),
            // 拿到了 argv 但没有一个 token 命中已知 agent：
            // 前台确实跑着某个程序，只是我们不认识它。
            None => LocalAgentOutcome::NoAgent,
        };
        LocalAgentProbe {
            argv: Some(argv),
            outcome,
        }
    }

    /// 供后台线程取 pty master fd（[`Self::detect_agent_for_local`] 的入参）。
    #[cfg(unix)]
    pub(crate) fn pty_master_fd(&self) -> Option<i32> {
        self.pty_master_fd
    }

    /// 供后台线程取 shell 进程组 id（[`Self::detect_agent_for_local`] 的入参）。
    #[cfg(unix)]
    pub(crate) fn shell_process_group_id(&self) -> Option<i32> {
        self.shell_process_group_id
    }

    /// 把读线程置位的「图像已变化」标志同步为 `Terminal` 自己的代际号。
    ///
    /// 读线程只 `store(true)`；真正读取存储、决定重绘的时机在 UI 线程，
    /// 这样渲染层不会在读线程刚写入一半时读到中间状态。
    pub(super) fn sync_kitty_state(&mut self) {
        let changed = self
            .kitty_images_dirty
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        if changed {
            self.images.bump_generation();
        }
        self.kitty_generation = self.images.generation();
    }

    /// 把一段字节喂给 vte 解析器（作用于 term）。空段直接跳过。
    pub(super) fn advance_vte(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut term = self.term.lock();
        self.vte_processor.advance(&mut *term, bytes);
    }

    /// 喂给 vte 之前，先按 `removals`（相对**整块** `data` 的偏移）把探测类序列摘下。
    ///
    /// `slice` 是整块中 `[base, base + slice.len())` 这一段；`removals` 沿用
    /// 整块的坐标系，因此这里用 `base` 换算。
    fn advance_vte_without_removals(
        &mut self,
        slice: &[u8],
        base: usize,
        removals: &[(usize, usize)],
    ) {
        if slice.is_empty() {
            return;
        }
        if removals.is_empty() {
            self.advance_vte(slice);
            return;
        }
        let end = base + slice.len();
        let mut cursor = base;
        for &(start, len) in removals {
            if start >= end {
                break;
            }
            if start + len <= base {
                continue;
            }
            let cut_start = start.max(base);
            let cut_end = (start + len).min(end);
            if cut_start > cursor {
                self.advance_vte(&slice[cursor - base..cut_start - base]);
            }
            cursor = cursor.max(cut_end);
        }
        if cursor < end {
            self.advance_vte(&slice[cursor - base..]);
        }
    }

    /// 摘除并应答远程路径上的尺寸上报类序列。
    ///
    /// 返回需要从字节流中摘除的区间（相对 `data` 的偏移，升序）。
    /// 应答经 `write_raw` 立刻回写——与 `TextAreaSizeRequest` 走同一通道。
    ///
    /// 处理 vte/alacritty 要么不应答、要么答错的探测序列：
    /// - `CSI 16 t`：cell 像素尺寸 → `\x1b[6;{cell_height};{cell_width}t`
    /// - `DECSET/DECRST ?2048`：in-band size reports → 置位时立即上报几何
    /// - `CSI > {Ps} q`（XTVERSION）：终端自报 → `\x1bP>|deepterm {版本}\x1b\\`；
    ///   vte 只认 DECSCUSR，对它**无应答**
    /// - `CSI > {Ps} c`（DA2）：→ `\x1b[>0;{Pv};1c`；不摘的话 alacritty 会
    ///   代答它自己的库版本号，把 deepterm 报成 alacritty
    ///
    /// 与本地读线程路径的分工：本地字节在 `KittyGraphicsScanner` 里拦截，
    /// 远程（SSH）字节在 UI 线程这里就地判定；两边用同一组
    /// `escape_scan` 查找器与应答构造函数，保证行为一致。
    ///
    /// `CSI 14 t` / `CSI 18 t` **不在此列**：vte 已能正确应答（格式与 ghostty
    /// 一致），在这里再拦一次会造成双重应答。
    fn handle_probe_sequences(
        &mut self,
        data: &[u8],
        _cx: &mut Context<Self>,
    ) -> Vec<(usize, usize)> {
        // 上报必须用物理像素：`CSI 16 t` 的 cell 尺寸是终端应用推算宽高比的
        // 唯一依据，给逻辑点会让 Retina 上的应用把 surface 建小一半。
        let geometry = self.terminal_bounds.term_geometry(self.display_scale);
        let is_dark = self
            .is_dark_theme
            .load(std::sync::atomic::Ordering::Relaxed);
        let mut replies = Vec::new();
        let removals = self
            .remote_protocol
            .scan(data, Some(geometry), is_dark, &mut |bytes| {
                replies.extend_from_slice(bytes);
            });
        if !replies.is_empty() {
            self.write_raw(&replies);
        }
        removals
    }

    /// 逐段扫描数据块：普通文本段直接喂给 vte，完整 OSC 交由应用层
    /// 判定（消费则丢弃，否则透传给 vte），完整 APC（Kitty 图形协议）
    /// 交给扫描器消费。跨 chunk 未完成的序列存入 `pending_osc`，与下一个
    /// 数据块拼接后重新扫描。
    ///
    /// 快速路径：两种起始符都不含时一次性喂入，避免分段锁开销。
    pub(super) fn process_pty_data(
        &mut self,
        data: &[u8],
        require_local_osc7_host: bool,
        cx: &mut Context<Self>,
    ) {
        use crate::terminal::escape_scan::{self, Extract};

        // 未完成 OSC 的缓存上限；超过则放弃拼接直接透传，防止异常输出
        // （无终止符的 ESC ]）无限占用内存。
        const MAX_PENDING_OSC: usize = 8 * 1024;
        // 未完成 APC（Kitty 图形）的上限与单条命令负载上限一致：
        // 图形分片单条可达数 MB（terminal-browser 的整帧传输），8 KiB 会
        // 把合法序列透传给 vte 而丢失图像。
        const MAX_PENDING_APC: usize = crate::terminal::kitty::command::MAX_COMMAND_BYTES;

        // 纯文本快速路径：没有 ESC 且没有残尾时，不可能出现 OSC/APC/CSI，
        // 直接喂 vte。旧代码仍会跑 3 次 memmem 查找，且每次都重建 searcher。
        if self.pending_osc.is_empty() && memchr::memchr(0x1b, data).is_none() {
            self.advance_vte(data);
            return;
        }

        // 有跨 chunk 残尾时先拼接（拷贝一次，仅在有残尾时发生）。
        let pending = std::mem::take(&mut self.pending_osc);
        let joined: Vec<u8>;
        let data: &[u8] = if pending.is_empty() {
            data
        } else {
            joined = [pending.as_slice(), data].concat();
            joined.as_slice()
        };

        let next_osc = escape_scan::OSC_FINDER.find(data);
        let next_apc = escape_scan::APC_FINDER.find(data);
        let next_csi = escape_scan::CSI_FINDER.find(data);
        if next_osc.is_none() && next_apc.is_none() && next_csi.is_none() {
            self.advance_vte(data);
            return;
        }

        // 探测类序列（`CSI 16 t` / DECSET 2048 / XTVERSION / DA2）就地摘除
        // 并应答。
        //
        // vte 对 `CSI 16 t` 与 XTVERSION 是 `unhandled!()`、alacritty 把 2048
        // 视为未知模式、DA2 又会被它代答成 alacritty 的库版本，因此必须在
        // 这一层处理。几何直接取 `self.terminal_bounds`（UI 线程，恒为最新），
        // 无须像本地路径那样经过扫描器缓存。
        let probe_removals = self.handle_probe_sequences(data, cx);
        if next_osc.is_none() && next_apc.is_none() {
            // 只有探测序列：喂入剩余文本即可。
            self.advance_vte_without_removals(data, 0, &probe_removals);
            return;
        }

        let mut pos = 0;
        loop {
            // 下一个起始符（OSC / APC 中较早者）。
            let osc_offset = escape_scan::OSC_FINDER.find(&data[pos..]);
            let apc_offset = escape_scan::APC_FINDER.find(&data[pos..]);
            let (offset, is_apc) = match (osc_offset, apc_offset) {
                (Some(o), Some(a)) => {
                    if a < o {
                        (a, true)
                    } else {
                        (o, false)
                    }
                }
                (Some(o), None) => (o, false),
                (None, Some(a)) => (a, true),
                (None, None) => break,
            };
            let seq_pos = pos + offset;

            // 先喂入序列之前的普通文本，使光标反映这些内容。
            // 尺寸序列只出现在这些"普通文本"里，逐段摘下。
            self.advance_vte_without_removals(&data[pos..seq_pos], pos, &probe_removals);

            if is_apc {
                match escape_scan::extract_apc(&data[seq_pos..]) {
                    Extract::Complete { len, content } => {
                        // 图形 APC 由扫描器消费，不进入 vte（vte 会丢弃内容，
                        // 但序列本身仍走一遍状态机——提前摘除更干净）。
                        self.handle_kitty_apc(content);
                        pos = seq_pos + len;
                    }
                    Extract::Incomplete => {
                        if data.len() - seq_pos > MAX_PENDING_APC {
                            self.advance_vte(&data[seq_pos..]);
                        } else {
                            self.pending_osc = data[seq_pos..].to_vec();
                        }
                        pos = data.len();
                    }
                    Extract::NotStart => pos = seq_pos + escape_scan::APC_START.len(),
                }
                continue;
            }

            match escape_scan::extract_osc(&data[seq_pos..]) {
                Extract::Complete { len, content } => {
                    // 远程路径按序列**分段**喂入：处理到这里时其前置文本已经过
                    // vte 解析，所以 133;B 的光标现读即正确（`None`）。
                    if !self.try_handle_osc_sequence(cx, content, require_local_osc7_host, None) {
                        // 不是应用层关心的 OSC，保留给 vte 自己处理。
                        self.advance_vte(&data[seq_pos..seq_pos + len]);
                    }
                    pos = seq_pos + len;
                }
                Extract::Incomplete => {
                    // 序列不完整：若残尾过大则直接透传，否则暂存等下一个 chunk。
                    if data.len() - seq_pos > MAX_PENDING_OSC {
                        self.advance_vte(&data[seq_pos..]);
                    } else {
                        self.pending_osc = data[seq_pos..].to_vec();
                    }
                    pos = data.len();
                }
                Extract::NotStart => pos = seq_pos + escape_scan::OSC_START.len(),
            }
        }

        if pos < data.len() {
            self.advance_vte_without_removals(&data[pos..], pos, &probe_removals);
        }
    }

    /// 处理一条完整的 APC 内容（远程路径：扫描在 UI 线程完成）。
    ///
    /// 先同步光标位置——`a=T`/`a=p`/`d=c` 以光标为锚点，而扫描器不与 `term`
    /// 争锁，只能由调用方在解析字节的间隙告知。可见行窗口同理：`d=a` 只删
    /// 屏幕内可见的放置，而窗口随滚动变化。
    fn handle_kitty_apc(&mut self, content: &[u8]) {
        use crate::terminal::escape_scan;
        if !escape_scan::is_kitty_graphics(content) {
            return;
        }
        // 同步更新（`CSI ?2026h`）期间 vte 把字节攒在 processor 的同步缓冲
        // 里不解析，grid 停在块开始前——锚点（CSI 定位）会取到旧光标。
        // 取光标前先回灌，语义与本地路径的 `ScanCtx::flush_sync_update` 一致。
        if self.vte_processor.sync_bytes_count() > 0 {
            let mut term = self.term.lock();
            self.vte_processor.stop_sync(&mut *term);
        }
        let (cursor, visible) = {
            let term = self.term.lock();
            let grid = term.grid();
            let point = grid.cursor.point;
            (
                (point.line.0, point.column.0 as u32),
                crate::terminal::kitty::storage::VisibleRows::new(
                    grid.display_offset(),
                    grid.screen_lines(),
                ),
            )
        };
        let Some(scanner) = self.kitty_scanner.as_mut() else {
            return;
        };
        scanner.set_cursor(cursor.0, cursor.1);
        scanner.set_visible_rows(visible);
        // 与本地路径相同：光标推进在 APC 处理时立即完成，后续文本
        // 才会从正确的位置继续。
        let term = &self.term;
        scanner.scan_apc(content, &mut |rows, target_col| {
            let mut term = term.lock();
            for _ in 0..rows {
                term.linefeed();
            }
            term.goto_col(target_col as usize);
        });
    }

    /// 把扫描器攒下的协议应答回写给 PTY/SSH。
    fn flush_kitty_replies(&mut self) {
        let replies = match self.kitty_replies.lock() {
            Ok(mut buf) if !buf.is_empty() => std::mem::take(&mut *buf),
            _ => return,
        };
        self.write_raw(&replies);
    }

    /// 处理 Kitty DnD（OSC 72）命令。
    fn handle_kitty_dnd(&mut self, content: &[u8]) {
        let (reply, _action) = self.kitty_dnd.handle(content);
        if !reply.is_empty() {
            self.write_raw(&reply);
        }
    }

    /// 客户端是否已注册 Kitty DnD drop target。
    pub fn kitty_dnd_registered(&self) -> bool {
        self.kitty_dnd.is_registered()
    }

    /// 把原生文件拖入转成 Kitty `t=M` drop 事件；未注册时返回 false。
    ///
    /// GPUI 的 `on_drop` 不提供指针坐标，这里用 (0,0) 作为网格/像素位置；
    /// 客户端仍可从 `text/uri-list` 读取文件。hover/accept 阶段尚未接入。
    pub fn kitty_dnd_begin_file_drop(
        &mut self,
        paths: &[std::path::PathBuf],
        cell: (i32, i32),
        pixel: (i32, i32),
    ) -> bool {
        use crate::terminal::kitty::dnd::Item;

        if paths.is_empty() {
            return false;
        }
        let mut uris = String::new();
        let mut plain = String::new();
        for path in paths {
            uris.push_str(&file_uri(path));
            uris.push_str("\r\n");
            plain.push_str(&path.to_string_lossy());
            plain.push('\n');
        }
        let items = vec![
            Item {
                mime: "text/uri-list".to_string(),
                data: uris.into_bytes(),
            },
            Item {
                mime: "text/plain".to_string(),
                data: plain.into_bytes(),
            },
        ];
        let Some(reply) = self.kitty_dnd.begin_drop(items, cell, pixel) else {
            return false;
        };
        self.write_raw(&reply);
        true
    }

    /// 处理 Kitty clipboard（OSC 5522）请求。
    ///
    /// 写入/读取都走当前 GPUI 剪贴板；读取沿用 OSC 52 的既有信任模型
    /// （应用运行在终端里即可读），不额外弹权限窗。协议错误由解析层编码
    /// 成 `EINVAL`/`EFBIG` 回包。
    fn handle_kitty_clipboard(&mut self, cx: &mut Context<Self>, content: &[u8]) {
        use crate::terminal::kitty::clipboard::{self, Content, ReadData, Request};

        let request = self.kitty_clipboard.handle(content);
        if let Some(reply) = self.kitty_clipboard.take_reply() {
            self.write_raw(&reply);
        }
        match request {
            Request::None => {}
            Request::Write { content, .. } => match content {
                Content::Text(text) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                Content::Image { mime, data } => {
                    let format = match mime.as_str() {
                        "image/jpeg" => gpui::ImageFormat::Jpeg,
                        "image/webp" => gpui::ImageFormat::Webp,
                        "image/gif" => gpui::ImageFormat::Gif,
                        _ => gpui::ImageFormat::Png,
                    };
                    let image = gpui::Image::from_bytes(format, data);
                    cx.write_to_clipboard(ClipboardItem::new_image(&image));
                }
            },
            Request::Read {
                id,
                mimes,
                list,
                primary,
            } => {
                let item = cx.read_from_clipboard();
                let text = item.as_ref().and_then(|item| item.text());
                let image = item.as_ref().and_then(|item| {
                    item.entries.iter().find_map(|entry| match entry {
                        ClipboardEntry::Image(image) => {
                            Some((image.format.mime_type().to_string(), image.bytes.clone()))
                        }
                        _ => None,
                    })
                });
                let data = ReadData { text, image };
                let reply = clipboard::encode_read_response(&id, &mimes, list, primary, &data);
                self.write_raw(&reply);
            }
        }
    }

    /// 判定一条 OSC 是否由应用层消费。
    ///
    /// `cursor_at_sequence`：序列出现时刻的网格光标，由**读线程**在字节流里
    /// 就地取样后随通知带上来。只有本地路径能给（那条管线的字节在读线程解析，
    /// 等通知到 UI 线程时同一 chunk 的后续字节早已喂完）；远程路径传 `None`，
    /// 因为它在 UI 线程内**分段**喂入，处理到这里时光标恰好就是序列位置。
    ///
    /// 只有 `133;B`（输入区锚点）需要它，其余分支与光标无关。
    pub(super) fn try_handle_osc_sequence(
        &mut self,
        cx: &mut Context<Self>,
        osc_content: &[u8],
        require_local_osc7_host: bool,
        cursor_at_sequence: Option<(i32, u32)>,
    ) -> bool {
        // Kitty DnD（OSC 72）：注册/查询/drop-target 数据请求。
        if let Some(rest) = osc_content.strip_prefix(b"72;") {
            self.handle_kitty_dnd(rest);
            return true;
        }
        // Kitty clipboard（OSC 5522）：解析/事务/应答编码在
        // `kitty::clipboard`，这里只负责系统剪贴板读写与回写 PTY。
        if let Some(rest) = osc_content.strip_prefix(b"5522;") {
            self.handle_kitty_clipboard(cx, rest);
            return true;
        }

        // agent 事件与桌面通知**共用** OSC 777 信道，所以这一判定必须排在
        // `parse_notification_osc` 之前。理由（已核实）：后者在 `777;notify;`
        // 分支里会把 sentinel 负载切成 `title="deepterm://cli-agent"`、
        // `body="<json>"`，于是弹出一条**虚假桌面通知**——hook 每报一次事件
        // 用户就收到一条垃圾通知。
        //
        // 为什么不需要 tty7 那句 `if title != Some(AGENT_EVENT_SENTINEL)` 显式检查：
        // tty7 的 `osc::parse_notification` 是通用解析器，必须回查 title 才能排除
        // sentinel；而本仓库的 `parse_agent_event`（`cli_agent.rs:550`）**硬剥**
        // `777;notify;deepterm://cli-agent;` 字面前缀，非此一律 `None`。
        // 因此"先试 agent 解析、`None` 再落通知解析"这个结构本身就已完备。
        //
        // 那句检查还**有害**：一条 title 恰好是字面量 `deepterm://cli-agent` 的
        // 真实用户通知会被静默吞掉，而这里会正确送达。**请勿**为了"对齐 tty7"补回来。
        if let Some(event) = crate::agent::parse_agent_event(osc_content) {
            self.apply_agent_events(&[event], cx);
            return true;
        }

        if Self::matches_osc_prefix(osc_content, "133;A") {
            self.remote_shell_ready = true;
            // shell 接管前台（刚画完提示符）→ 前台组可能刚从 agent 变回 shell。
            cx.emit(Event::ForegroundGroupChanged);
            return true;
        }

        if Self::matches_osc_prefix(osc_content, "133;B") {
            // 输入区起点标记，作为空行判定的锚点。
            // （兼容 `133;B;aid=...` 等带后缀的变体。）
            //
            // 光标必须取**序列出现时**的位置，不能现读 `Term`：
            // - 本地路径：同一 chunk 里 `133;B` 之后的输入回显早已被读线程
            //   解析完，现读拿到的是行尾，`input_line_blank` 于是把非空行
            //   误判为空行（`/` 前缀会被错误拦截成内建命令）。
            // - 远程路径：`process_pty_data` 按序列分段喂入，处理到这里时
            //   光标恰好就是锚点，`None` 分支现读即正确。
            let point = match cursor_at_sequence {
                Some((line, column)) => AlacPoint::new(Line(line), Column(column as usize)),
                None => {
                    let term = self.term.lock();
                    term.grid().cursor.point
                }
            };
            self.input_area_start = Some(point);
            // 提示符画完 = 上一条命令（含 agent）已结束。此时重查前台的代价
            // 最低、收益最高：agent 若已退出，图标此刻就该落回去。
            cx.emit(Event::ForegroundGroupChanged);
            return true;
        }

        if Self::matches_osc_prefix(osc_content, "133;C") {
            self.remote_shell_ready = false;
            return true;
        }

        if let Some(path) = Self::parse_working_directory_osc(osc_content, require_local_osc7_host)
        {
            if self.reported_working_directory.as_deref() != Some(path.as_str()) {
                log::info!(
                    "OSC reported cwd changed: {:?} -> {}",
                    self.reported_working_directory.as_deref(),
                    path
                );
                self.reported_working_directory = Some(path.clone());
                cx.emit(Event::WorkingDirectoryChanged(path));
            }
            return true;
        }

        if let Some(proc) = Self::parse_remote_process_osc(osc_content) {
            // 壳集成的 precmd 会在回到提示符时上报 shell 自身的 basename
            // （`OSC 1337;Proc=zsh`），语义是「没有前台程序」而不是「前台
            // 跑着 zsh」。以前直接存成 `Some("zsh")`，导致挂接式本地/远端
            // 终端在空闲提示符下关标签也被 `needs_close_confirmation` 拦截。
            let is_shell = self.shell_name().is_some_and(|shell| shell == proc);
            let next_proc = (!is_shell).then_some(proc);
            if is_shell || self.remote_process_name != next_proc {
                // 远程检测是**纯字符串比较、无 fork**，所以就地同步执行，不必
                // 走 `TerminalView` 那套异步缓存（那套存在的理由是本地检测要
                // sysctl / 读 /proc）。顺带也不用等 2 秒 TTL。
                let agent = next_proc.as_deref().and_then(|proc| {
                    let argv = [proc.to_string()];
                    CLIAgent::detect_from_argv_with(&argv, &HashMap::new())
                });
                self.remote_process_name = next_proc;
                self.set_foreground_agent(agent, cx);
            }
            return true;
        }

        if let Some(os) = Self::parse_remote_os_osc(osc_content) {
            self.remote_os = Some(os);
            return true;
        }

        // 桌面通知（应用请求）：
        // - iTerm2 OSC 9;message（单段文本，标题用消息首行或固定为“通知”）
        // - iTerm2/rxvt 扩展 OSC 9;notify;Title;Body
        // - rxvt OSC 777;notify;Title;Body
        if let Some((title, body)) = Self::parse_notification_osc(osc_content) {
            cx.emit(Event::NotificationReceived { title, body });
            return true;
        }

        false
    }

    /// 解析通知类 OSC（9 / 777），返回 (标题, 正文)。
    /// 空内容返回 None，不消费。
    pub(super) fn parse_notification_osc(osc_content: &[u8]) -> Option<(String, String)> {
        let content = std::str::from_utf8(osc_content).ok()?.trim();

        let (title, body) = if let Some(rest) = content.strip_prefix("9;notify;") {
            // OSC 9;notify;Title;Body
            let mut parts = rest.splitn(2, ';');
            let title = parts.next().unwrap_or("").trim().to_string();
            let body = parts.next().unwrap_or("").trim().to_string();
            (title, body)
        } else if let Some(rest) = content.strip_prefix("777;notify;") {
            // OSC 777;notify;Title;Body
            let mut parts = rest.splitn(2, ';');
            let title = parts.next().unwrap_or("").trim().to_string();
            let body = parts.next().unwrap_or("").trim().to_string();
            (title, body)
        } else {
            let message = content.strip_prefix("9;")?;
            // OSC 9;message（iTerm2 兼容形态）：首行作标题，其余作正文。
            // 排除 OSC 9;4（进度上报，暂不支持，透传给 vte 忽略），
            // 避免把进度参数误当通知文本。
            if message.trim_start().starts_with("4;") {
                return None;
            }
            let message = message.trim();
            if message.is_empty() {
                return None;
            }
            let mut lines = message.splitn(2, '\n');
            let title = lines.next().unwrap_or("").trim().to_string();
            let body = lines.next().unwrap_or("").trim().to_string();
            (title, body)
        };

        if title.is_empty() && body.is_empty() {
            return None;
        }
        Some((title, body))
    }

    fn matches_osc_prefix(osc_content: &[u8], prefix: &str) -> bool {
        std::str::from_utf8(osc_content)
            .ok()
            .is_some_and(|s| s.trim().starts_with(prefix))
    }

    pub(super) fn parse_working_directory_osc(
        osc_content: &[u8],
        require_local_osc7_host: bool,
    ) -> Option<String> {
        let content = std::str::from_utf8(osc_content).ok()?.trim();

        if let Some(uri) = content.strip_prefix("7;") {
            return Self::parse_osc7_working_directory_uri(uri.trim(), require_local_osc7_host);
        }

        if let Some(path) = content.strip_prefix("1337;CurrentDir=") {
            return Self::normalize_remote_working_directory(path.trim());
        }

        if let Some(path) = content.strip_prefix("633;P;Cwd=") {
            return Self::normalize_remote_working_directory(path.trim());
        }

        None
    }

    fn parse_remote_process_osc(osc_content: &[u8]) -> Option<String> {
        let content = std::str::from_utf8(osc_content).ok()?.trim();
        let proc = content.strip_prefix("1337;Proc=")?;
        let proc = proc.trim();
        if proc.is_empty() {
            return None;
        }
        Some(proc.to_string())
    }

    fn parse_remote_os_osc(osc_content: &[u8]) -> Option<RemoteOS> {
        let content = std::str::from_utf8(osc_content).ok()?.trim();
        let id = content.strip_prefix("1338;")?;
        let os = RemoteOS::from_id(id.trim());
        if os == RemoteOS::Unknown {
            return None;
        }
        Some(os)
    }

    pub(super) fn parse_osc7_working_directory_uri(uri: &str, require_local_host: bool) -> Option<String> {
        // OSC 7 常见有两种形态：
        // - file://host/path：标准/通用格式，path 是 URL percent-encoding。
        // - kitty-shell-cwd://host/path：Kitty/Ghostty 使用的格式，语义同样是 cwd。
        //
        // 和 Ghostty 一样，解析 URL 时保持“本地/远程上下文”分层：
        // - 本地 PTY 通过 `handle_local_osc` 进入，要求 host 是本机。
        // - SSH 数据流通过 try_handle_osc_sequence 进入，host 属于远端，不做本机校验。
        let (host, path) = if let Some(rest) = uri.strip_prefix("file://") {
            Self::split_osc7_host_path(rest)?
        } else if let Some(rest) = uri.strip_prefix("kitty-shell-cwd://") {
            Self::split_osc7_host_path(rest)?
        } else {
            ("", uri)
        };

        if require_local_host && !Self::is_local_osc7_host(host) {
            log::warn!("Ignoring OSC 7 cwd from non-local host: {host}");
            return None;
        }

        Self::normalize_remote_working_directory(path)
    }

    fn split_osc7_host_path(value: &str) -> Option<(&str, &str)> {
        let slash_index = value.find('/')?;
        let (host, path) = value.split_at(slash_index);
        Some((host, path))
    }

    fn is_local_osc7_host(host: &str) -> bool {
        let host = host.trim();
        if host.is_empty() {
            return false;
        }

        if matches!(host, "localhost" | "127.0.0.1" | "::1") {
            return true;
        }

        fn cached_hostname() -> &'static str {
            static HOSTNAME: OnceLock<String> = OnceLock::new();
            HOSTNAME.get_or_init(hostname_via_syscall)
        }
        let hostname = cached_hostname();
        host == hostname
            || hostname
                .split_once('.')
                .map(|(short, _)| host == short)
                .unwrap_or(false)
            || host
                .split_once('.')
                .map(|(short, _)| short == hostname)
                .unwrap_or(false)
    }

    fn normalize_remote_working_directory(path: &str) -> Option<String> {
        let path = path.trim();
        if !path.starts_with('/') {
            return None;
        }

        Some(Self::decode_pct_path(path))
    }

    fn decode_pct_path(path: &str) -> String {
        let bytes = path.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut index = 0;

        while index < bytes.len() {
            if bytes[index] == b'%' && index + 2 < bytes.len() {
                let hex = [bytes[index + 1], bytes[index + 2]];
                if let Ok(hex) = std::str::from_utf8(&hex)
                    && let Ok(value) = u8::from_str_radix(hex, 16)
                {
                    decoded.push(value);
                    index += 3;
                    continue;
                }
            }

            decoded.push(bytes[index]);
            index += 1;
        }

        String::from_utf8(decoded).unwrap_or_else(|_| path.to_string())
    }

    pub(super) fn process_event(&mut self, event: AlacTermEvent, cx: &mut Context<Self>) {
        match event {
            AlacTermEvent::Title(title) => {
                self.window_title = Some(title);
                cx.emit(Event::TitleChanged);
            }
            AlacTermEvent::Wakeup => {
                self.note_output();
                cx.emit(Event::Wakeup);
                // 数据刚被 vte 处理：捕获应用 DECSET ?1004h 的开启时机
                // （本地终端的解析发生在 `local_pty` 读线程，远程在
                // handle_pty_data；两种路径处理完都会到达这里或那里）。
                self.check_focus_mode_enabled();
            }
            AlacTermEvent::Bell => {
                cx.emit(Event::Bell);
            }
            AlacTermEvent::Exit => {
                cx.emit(Event::CloseTerminal);
            }
            AlacTermEvent::ChildExit(status) => {
                let exit_code = status.code().unwrap_or(-1);
                if exit_code == 0 {
                    cx.emit(Event::CloseTerminal);
                } else {
                    cx.emit(Event::ProcessExited(exit_code));
                }
            }
            AlacTermEvent::ClipboardStore(_, data) => {
                if self.focused {
                    cx.write_to_clipboard(ClipboardItem::new_string(data));
                }
            }
            AlacTermEvent::ClipboardLoad(_clipboard_type, format) => {
                if !self.focused {
                    return;
                }
                let clipboard_content = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text().map(|t| t.to_string()))
                    .unwrap_or_default();
                let response = format(&clipboard_content);
                self.write_raw(response.as_bytes());
            }
            AlacTermEvent::TextAreaSizeRequest(format) => {
                // 响应窗口大小查询 (CSI t) —— 这里是 `CSI 14 t` 的主路径
                // （alacritty 在 `term/mod.rs:2258` 用闭包算 `num_lines *
                // cell_height` / `num_cols * cell_width`，即 grid 的像素范围）。
                // cell 尺寸同样必须是物理像素，理由同 `handle_probe_sequences`。
                let window_size = self.terminal_bounds.window_size(self.display_scale);
                let response = format(window_size);
                self.write_raw(response.as_bytes());
            }
            AlacTermEvent::PtyWrite(text) => {
                self.write_raw(text.as_bytes());
            }
            AlacTermEvent::MouseCursorDirty => {
                // 鼠标光标形状可能需要变化，触发刷新
                cx.emit(Event::Wakeup);
            }
            AlacTermEvent::ResetTitle => {
                self.window_title = None;
                cx.emit(Event::TitleChanged);
            }
            AlacTermEvent::ColorRequest(index, format) => {
                // 响应颜色查询（OSC 10/11/12;? 与 OSC 4;idx;?）：
                // 优先读 `Term.colors`（主题基色已由 apply_theme_colors 灌入，
                // 应用改色写入其中），未覆盖的槽位（如 16..=255 色立方）
                // 回退到当前主题的静态色板。
                let color = {
                    let term = self.term.lock();
                    term.colors()[index].unwrap_or_else(|| {
                        let theme = crate::theme::ThemeState::global(cx).active_theme().terminal;
                        Self::theme_color_for_index(&theme, index)
                    })
                };
                let response = format(color);
                self.write_raw(response.as_bytes());
            }
            AlacTermEvent::CursorBlinkingChange => {
                // Application requested a cursor blink state change via DEC
                // private mode `?12h` / `?12l` or CSI `Ps SP q`. Forward the
                // new flag so the view layer can run (or stop) its blink
                // state machine.
                let blinking = self.term.lock().cursor_style().blinking;
                cx.emit(Event::BlinkChanged(blinking));
            }
        }
    }
}
