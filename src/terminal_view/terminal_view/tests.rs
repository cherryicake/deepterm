use super::*;
use crate::terminal::Terminal;
use crate::terminal::terminal::TerminalBounds;
use gpui::{TestAppContext, size};

/// 网格尺寸提示必须能存能取，且拒绝无效值。
///
/// 回归价值：这是 `attach` 报对尺寸的唯一来源。恢复会话的调用链
/// （`Workspace::from_session_state` → `SplitContainer` → `Panel`）
/// 一路把 `window` 丢掉了，拿不到窗口就只能靠这个提示。取错了会让
/// attach 报错尺寸，守护进程按错的尺寸 resize，TUI 布局照样乱。
#[test]
fn the_grid_size_hint_round_trips() {
    TerminalView::remember_grid_size(174, 66);
    assert_eq!(TerminalView::grid_size_hint(), Some((174, 66)));

    // 0 是"未知"的哨兵，不能被当成有效尺寸写进去。
    TerminalView::remember_grid_size(0, 40);
    assert_eq!(
        TerminalView::grid_size_hint(),
        Some((174, 66)),
        "无效尺寸不该覆盖已有的有效提示"
    );
}

/// 被合并的输出帧要等「距上次重绘满一个间隔」，而不是从现在起整段。
///
/// 回归价值：旧实现固定等 `OUTPUT_REPAINT_INTERVAL`，于是每次合并都把
/// 帧往后推「距上次重绘已经过去的那一段」。稳态输出下帧间隔在
/// 16ms 与 16+Δt 之间交替，画面不是慢而是不匀（滚动一顿一顿的直接
/// 来源之一）。
#[test]
fn a_coalesced_output_frame_waits_only_the_remaining_interval() {
    let last = Instant::now();

    // 刚 notify 完立刻来的输出：几乎要等满一个间隔。
    let wait = output_repaint_wait(last + Duration::from_millis(1), last);
    assert_eq!(wait, Duration::from_millis(15));

    // 已经过去 12ms：只剩 4ms，不能又等 16ms。
    let wait = output_repaint_wait(last + Duration::from_millis(12), last);
    assert_eq!(wait, Duration::from_millis(4));

    // 到点或已过点：走 `due` 分支，这里只兜住 0 不自旋。
    let wait = output_repaint_wait(last + Duration::from_millis(40), last);
    assert_eq!(wait, Duration::from_millis(1));
}

/// attach 必须使用首帧布局后的真实网格，而不是恢复文件里的旧网格。
///
/// 回归：窗口从 50 行变成 43 行后恢复远程终端，若仍按 50 行 attach，
/// 本地 VT reflow 会把快照顶部 7 行推进回滚区，`top`/`opencode` 的
/// 标题栏看起来像丢了。
#[gpui::test]
fn remote_attach_grid_tracks_the_applied_layout(cx: &mut TestAppContext) {
    cx.update(|cx| {
        crate::theme::init(cx);
        crate::settings::FontState::init(cx);
    });
    let (view, cx) = cx.add_window_view(|_window, cx| {
        let terminal = Terminal::new_headless(cx, 1_000);
        TerminalView::build_headless(cx, terminal)
    });

    let actual = TerminalBounds::new(
        px(16.0),
        px(9.0),
        Bounds::new(
            point(px(0.0), px(0.0)),
            size(px(9.0 * 126.0), px(16.0 * 43.0)),
        ),
    );
    view.update(cx, |view, cx| {
        view.terminal
            .update(cx, |terminal, cx| terminal.resize(actual, 1.0, cx));
        assert_eq!(
            view.remote_attach_grid(cx),
            (126, 43),
            "attach 网格必须跟随首帧布局，不能用旧尺寸"
        );
    });
}

fn key_event(spec: &str) -> KeyDownEvent {
    KeyDownEvent {
        keystroke: gpui::Keystroke::parse_with_os(
            spec,
            crate::keymap::default_operating_system(),
        )
        .expect("击键应可解析"),
        is_held: false,
        prefer_character_input: false,
    }
}

/// **`j` / `k` 这类普通字符必须能直接变成字节。**
///
/// 回归价值：nvim 里"按键失灵"的根因就在这里。`to_esc_str` 对未修饰
/// 字符返回 `None`（kitty 协议要求走文本路径），而那条文本路径依赖
/// 框架把 KeyDownEvent 转成一次文本提交——重连后焦点/坐标状态未就绪
/// 时会被静默丢弃。这条用例钉住 `key_down` 里的兜底：只要有
/// `key_char`，就一定能拿到要写入的字节。
#[test]
fn plain_letters_produce_bytes_without_the_text_input_path() {
    for key in ["j", "k", "h", "l", "0", "9", "/", ":"] {
        let mut ev = key_event(key);
        ev.keystroke.key_char = Some(key.to_string());
        assert_eq!(
            plain_text_bytes(&ev).as_deref(),
            Some(key.as_bytes()),
            "{key} 必须能直接编码（否则 nvim 里按键会失灵）"
        );
    }
}

/// 带修饰键的组合不能走这条兜底，否则会把 Ctrl-C 之类当成字符发出去。
///
/// 这正是这条兜底最危险的地方：它必须在"编码器不管、且确实是纯字符"
/// 的狭窄区间里生效。越界就会把快捷键变成正文输入。
#[test]
fn modified_keys_never_take_the_plain_text_path() {
    for spec in ["ctrl-c", "alt-x", "ctrl-a", "shift-up"] {
        let mut ev = key_event(spec);
        ev.keystroke.key_char = Some("x".to_string());
        assert_eq!(
            plain_text_bytes(&ev),
            None,
            "{spec} 不该走纯字符兜底（会被当成正文发进终端）"
        );
    }
}

/// 控制字符（IME 中间态、退格等）不能被当成正文发出去。
#[test]
fn control_characters_are_rejected() {
    let mut ev = key_event("a");
    ev.keystroke.key_char = Some("\u{1}".to_string());
    assert_eq!(plain_text_bytes(&ev), None, "控制字符不该被当正文发送");
}

/// 复制 / 重连本地标签时，新会话的起点跟着源标签走（见
/// [`plan_local_session_startup`]）。
///
/// 回归：「复制标签页」对 picker 创建的命令型标签（PowerShell/CMD 等）
/// 曾直接丢弃 cwd、固定在家目录启动——`handle_tab_duplicate` 走到了
/// 不接收目录的 `create_local_terminal_with_command`。
#[test]
fn local_restart_plan_keeps_the_source_cwd_for_command_tabs() {
    let shell_args = vec!["-NoLogo".to_string()];
    let (args, cwd) = plan_local_session_startup(
        "powershell.exe",
        &shell_args,
        Some(PathBuf::from(r"D:\work\proj")),
    );
    assert_eq!(args, shell_args);
    assert_eq!(cwd.as_deref(), Some(std::path::Path::new(r"D:\work\proj")));
}

/// WSL 会话的目录在 Linux 侧，不能当宿主进程 cwd（`CreateProcessW`
/// 收到 `/home/...` 直接失败），翻译进 `wsl.exe --cd`；进程 cwd 必须
/// 保持 `None`。WSL 分支只在 Windows 上生效（见 `is_wsl_command` 的
/// 文档契约），所以与上一条分开、单独门控——否则 macOS CI 上必挂。
#[test]
#[cfg(windows)]
fn local_restart_plan_translates_wsl_cwd_into_cd_argument() {
    let to_vec = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let wsl_args = to_vec(&["-d", "Ubuntu-24.04", "--cd", "~"]);

    let (args, cwd) =
        plan_local_session_startup("wsl.exe", &wsl_args, Some(PathBuf::from("/home/you/proj")));
    assert!(cwd.is_none(), "WSL 的 Linux 路径不能当宿主进程 cwd");
    assert_eq!(
        args,
        to_vec(&["-d", "Ubuntu-24.04", "--cd", "/home/you/proj"])
    );

    // 拿不到 Linux cwd 时保持 picker 的默认起点参数（--cd ~）。
    let (args, cwd) = plan_local_session_startup("wsl.exe", &wsl_args, None);
    assert_eq!(args, wsl_args);
    assert!(cwd.is_none());
}

/// 状态点只认 agent 上报，不拿「屏幕在滚字」去猜。
///
/// 这条钉的是与 herdr 一致的语义：`model.rs::status()` 在 agent 没上报
/// `word` 时直接返回 `None`（不画点）。曾经的"输出推断"兜底是错的——
/// `AGENT_STREAM_WINDOW` 是 800ms 的**屏幕滚动**判据（给扫光动画用的），
/// 拿它当回合状态必然抖动：agent 思考/等工具时整秒没有字节，点会闪断，
/// 普通命令输出时又会误亮。
#[gpui::test]
fn agent_status_follows_reports_not_raw_output(cx: &mut TestAppContext) {
    cx.update(|cx| {
        crate::theme::init(cx);
        crate::settings::FontState::init(cx);
    });
    let (view, cx) = cx.add_window_view(|_window, cx| {
        let terminal = Terminal::new_headless(cx, 1_000);
        TerminalView::build_headless(cx, terminal)
    });

    // 有 agent、屏幕在滚字，但没有任何上报 → Idle（不画点）。
    view.update(cx, |v, cx| {
        v.terminal.update(cx, |term, cx| {
            term.set_foreground_agent(Some(CLIAgent::Claude), cx);
            term.mark_output_for_tests();
        });
    });
    let (agent, status) = view.read_with(cx, |v, cx| v.agent_tab_state(cx));
    assert_eq!(agent, Some(CLIAgent::Claude));
    assert_eq!(
        status,
        AgentStatus::Idle,
        "没有上报时不该凭输出猜测（否则普通命令输出也会点亮状态点）"
    );

    // agent 上报 Working → 立刻反映。
    view.update(cx, |v, cx| {
        v.terminal.update(cx, |term, _| {
            term.set_session_status_for_tests(AgentStatus::Working);
        });
    });
    let (_, status) = view.read_with(cx, |v, cx| v.agent_tab_state(cx));
    assert_eq!(status, AgentStatus::Working, "上报的回合状态必须被采信");

    // 上报 Done → 立刻反映（不需要等输出窗口过期）。
    view.update(cx, |v, cx| {
        v.terminal.update(cx, |term, _| {
            term.set_session_status_for_tests(AgentStatus::Done);
        });
    });
    let (_, status) = view.read_with(cx, |v, cx| v.agent_tab_state(cx));
    assert_eq!(
        status,
        AgentStatus::Done,
        "回合结束后状态点应立即改成「完成」，不必等 800ms 输出窗口"
    );
}

/// 文件树的目标目录取自**进程 cwd 缓存**（无 OSC 7 时的唯一来源）。    /// 文件树的目标目录取自**进程 cwd 缓存**（无 OSC 7 时的唯一来源）。
///
/// 这条不需要真 PTY：`build_headless` 出的视图没有后台线程，gpui 的测试
/// 调度器才允许断言（真起 conpty 会被判为「测试不确定」——PTY 读线程会在
/// 调度器之外碰 app 状态）。进程 cwd 能不能跟随 `cd` 由
/// `utils::win_process_cwd` 的用例单独负责。
#[gpui::test]
fn file_tree_target_uses_the_process_cwd_cache(cx: &mut TestAppContext) {
    cx.update(|cx| {
        crate::theme::init(cx);
        crate::settings::FontState::init(cx);
    });
    let (view, cx) = cx.add_window_view(|_window, cx| {
        let terminal = Terminal::new_headless(cx, 1_000);
        TerminalView::build_headless(cx, terminal)
    });

    // 缓存为空 → 退回启动目录（headless 下为 None）。
    let (cwd, _) = view.read_with(cx, |v, cx| v.session_state(cx).file_tree_target());
    assert!(cwd.is_none(), "无任何 cwd 来源时不应编造一个根");

    // 写入缓存 → 文件树目标立刻跟着变。
    let dir = std::path::PathBuf::from(if cfg!(windows) {
        "C:\\Users\\Public\\dt-ft-cache"
    } else {
        "/tmp/dt-ft-cache"
    });
    view.update(cx, |v, _cx| {
        v.process_cwd = ProcessCwdCache {
            cwd: Some(dir.clone()),
            checked_at: Some(std::time::Instant::now()),
            refresh_in_flight: false,
            recheck_scheduled: false,
        };
    });
    let (cwd, _) = view.read_with(cx, |v, cx| v.session_state(cx).file_tree_target());
    assert_eq!(cwd.as_deref(), Some(dir.as_path()));

    // 标签里也应带上 cwd（侧边栏靠标签变化感知「要换根了」）。
    let label = view.read_with(cx, |v, cx| v.tab_label(cx));
    assert!(
        label.contains("dt-ft-cache"),
        "tab 标签应包含 cwd，实际={label:?}"
    );
}

/// 组合尚未开始（`ime_state` 为 None）时，`bounds_for_range` 也必须能给出
/// 光标单元格位置——这正是 Windows `WM_IME_STARTCOMPOSITION` 的查询时刻
/// （gpui_windows：`handle_ime_position` → `ImmSetCandidateWindow`，全程只查
/// 这一次）。若此处返回 None，候选窗就永远不会被定位，退到 IME 默认的
/// 屏幕右下角。macOS 的 `firstRectForCharacterRange:` 是组合期间反复查询的，
/// preedit 到达后自然命中，所以同样的门槛在 mac 上看不出问题。
#[gpui::test]
fn ime_bounds_available_before_composition_starts(cx: &mut TestAppContext) {
    cx.update(|cx| {
        crate::theme::init(cx);
        crate::settings::FontState::init(cx);
    });
    let (view, cx) = cx.add_window_view(|_window, cx| {
        let terminal = Terminal::new_headless(cx, 1_000);
        TerminalView::build_headless(cx, terminal)
    });

    let bounds = TerminalBounds::new(
        px(16.0),
        px(9.0),
        Bounds::new(point(px(0.0), px(0.0)), size(px(360.0), px(160.0))),
    );
    view.update(cx, |view, cx| {
        view.terminal.update(cx, |terminal, cx| {
            terminal.resize(bounds, 1.0, cx);
        });
    });

    // 前提：组合尚未开始——复现 WM_IME_STARTCOMPOSITION 的时序。
    assert!(
        view.read_with(cx, |v, _| v.ime_state.is_none()),
        "测试前提：尚无 IME 组合状态"
    );

    let cursor_bounds = view
        .downgrade()
        .update_in(cx, |view, window, cx| {
            view.bounds_for_range(0..0, Bounds::default(), window, cx)
        })
        .expect("窗口上下文应可用")
        .expect(
            "组合开始前就应能给出光标位置，否则 Windows 的 ImmSetCandidateWindow \
             永远不会被调用，候选窗停留在屏幕右下角",
        );
    assert_eq!(
        cursor_bounds.origin,
        point(px(0.0), px(0.0)),
        "光标在网格 (0, 0)，位置即候选窗锚点"
    );
    assert_eq!(cursor_bounds.size, size(px(9.0), px(16.0)), "一格单元格");
}

/// 搜索全链路（输入 → 后台比对 → 回写 → 内容漂移后重算）。
///
/// 覆盖点：
/// - 命中集在**后台线程**算出并正确回写（而不是卡在主线程同步扫描）；
/// - 终端继续输出导致 grid 坐标漂移后，重算能把命中带到新的行号上
///   （这是命中集必须跟随内容代次重算的原因）。
#[gpui::test]
fn search_runs_in_background_and_follows_content_drift(cx: &mut TestAppContext) {
    cx.update(|cx| {
        crate::theme::init(cx);
        crate::settings::FontState::init(cx);
    });

    let (view, cx) = cx.add_window_view(|_window, cx| {
        let terminal = Terminal::new_headless(cx, 1_000);
        TerminalView::build_headless(cx, terminal)
    });

    // headless 默认 bounds 行数列数不直观，显式指定 40×10 便于推算漂移。
    let bounds = TerminalBounds::new(
        px(16.0),
        px(9.0),
        Bounds::new(point(px(0.0), px(0.0)), size(px(360.0), px(160.0))),
    );
    // 灌入内容：先填满一屏（10 行）把 hello 挤进 scrollback，
    // 否则内容不滚动，坐标也就无从漂移。
    let mut boot = String::new();
    for i in 0..60 {
        boot.push_str(&format!("filler line {i}\r\n"));
    }
    boot.push_str("hello world\r\n");
    let boot = boot.into_bytes();

    // 灌入内容 + 打开搜索浮层 + 填入查询词
    view.downgrade()
        .update_in(cx, |view, window, cx| {
            view.terminal.update(cx, |terminal, cx| {
                terminal.resize(bounds, 1.0, cx);
                terminal.handle_remote_data(&boot, cx);
            });
            view.open_search(window, cx);
            let input = view.search_input.clone().expect("搜索输入框应已创建");
            input.update(cx, |input, cx| input.set_value("hello", window, cx));
            view.start_search_from_scratch(cx);
        })
        .unwrap();

    // 防抖 + 后台比对 + 回写：推进时钟直到任务全部落地
    cx.background_executor
        .advance_clock(Duration::from_millis(SEARCH_DEBOUNCE_MS * 2));
    cx.run_until_parked();

    let first = view.read_with(cx, |view, _| {
        (view.search.query.clone(), view.search.matches.clone())
    });
    assert_eq!(first.0, "hello");
    assert_eq!(first.1.len(), 1, "后台比对应命中 1 处");
    let initial_line = first.1[0].start.line;

    // 追加 3 行输出：旧内容整体上移，坐标必须跟着漂移
    view.downgrade()
        .update_in(cx, |view, _window, cx| {
            view.terminal.update(cx, |terminal, cx| {
                for _ in 0..3 {
                    terminal.handle_remote_data(b"more output\r\n", cx);
                }
            });
            // 模拟 render 每帧的代次检查（清掉节流标记以便立即调度）
            view.search_last_schedule = None;
            view.maybe_schedule_search_for_content_change(cx);
        })
        .unwrap();
    cx.background_executor
        .advance_clock(Duration::from_millis(SEARCH_DEBOUNCE_MS * 2));
    cx.run_until_parked();

    let recomputed = view.read_with(cx, |view, _| view.search.matches.clone());
    assert_eq!(recomputed.len(), 1, "重算后仍应命中 1 处");
    assert_ne!(
        recomputed[0].start.line, initial_line,
        "内容漂移后命中必须落到新的 grid 行，否则高亮会画错行"
    );
}

/// agent 状态要从 `Terminal` 一路转发到 `TerminalView::Event`。
///
/// 这条链路曾经断在中间一跳：`Terminal::Event::AgentChanged` 有，
/// `TerminalView::Event::AgentChanged` 没有，三处订阅只 `cx.notify()` 就完事。
/// 编译通过、测试全绿，但 tab 上什么都看不到——因为**没人把事件转发上去**。
/// 这个测试就是那个断点的回归护栏：它断言的是「转发发生了」，
/// 而不只是「Terminal 的状态变了」。
#[cfg(unix)]
#[gpui::test]
fn agent_changed_is_forwarded_out_of_the_view(cx: &mut TestAppContext) {
    use crate::agent::{AGENT_EVENT_SENTINEL, AgentStatus, CLIAgent};
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        crate::theme::init(cx);
        crate::settings::FontState::init(cx);
    });

    let (view, cx) = cx.add_window_view(|_window, cx| {
        let terminal = Terminal::new_headless(cx, 200);
        TerminalView::build_headless(cx, terminal)
    });

    // 记录 TerminalView 向上发出的事件。
    //
    // 注意断言必须放在 `update` 闭包**外面**：gpui 的 `cx.emit` 订阅回调
    // 要等发出方那个 update 闭包返回之后才跑（见 feedback_gpui_emit_timing）。
    let forwarded: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = forwarded.clone();
    cx.update(|_window, cx| {
        cx.subscribe(&view, move |_view, event: &Event, _cx| {
            sink.borrow_mut().push(match event {
                Event::AgentChanged => "agent",
                _ => "other",
            });
        })
        .detach();
    });

    // 1) 身份先落地：直接写 Terminal 的前台 agent（本地检测走 sysctl，
    //    测试里没有真实 pty，所以从这一层注入）。
    view.downgrade()
        .update_in(cx, |view, _window, cx| {
            view.terminal.update(cx, |term, cx| {
                term.set_foreground_agent(Some(CLIAgent::CodeBuddy), cx)
            });
        })
        .unwrap();
    cx.run_until_parked();

    assert_eq!(
        forwarded.borrow().as_slice(),
        ["agent"],
        "身份变化必须转发成 TerminalView::Event::AgentChanged"
    );

    // 2) 再验证状态也走同一条路：经 OSC 777 哨兵通道灌一个回合事件。
    forwarded.borrow_mut().clear();
    // 线上形状是 `777;notify;<sentinel>;<json>`——`parse_agent_event` 硬剥这两段
    // 前缀，少一段就退化成 `None`、被当成普通桌面通知。
    // 本地路径用 `LocalNotice::Osc`（读线程旁路通知的 content，不含 `ESC ]` / ST）。
    let payload = format!(
        "777;notify;{AGENT_EVENT_SENTINEL};{}",
        r#"{"v":1,"event":"prompt-submit"}"#
    );
    view.downgrade()
        .update_in(cx, |view, _window, cx| {
            view.terminal.update(cx, |term, cx| {
                term.handle_local_notice(
                    crate::terminal::local_pty::LocalNotice::Osc {
                        content: payload.clone().into_bytes(),
                        cursor: (0, 0),
                    },
                    cx,
                )
            });
        })
        .unwrap();
    cx.run_until_parked();

    // 状态快照必须已经是 Working，且事件已转发。
    let (agent, status) = view.read_with(cx, |view, cx| view.agent_tab_state(cx));
    assert_eq!(agent, Some(CLIAgent::CodeBuddy), "身份应保持 CodeBuddy");
    assert_eq!(status, AgentStatus::Working, "prompt-submit 应进 Working");
    assert_eq!(
        forwarded.borrow().as_slice(),
        ["agent"],
        "状态变化也必须转发出去，否则 tab 上的状态点不会动"
    );
}

/// 检测**查不了**时不能清掉 hook 上报的会话状态。
///
/// 检测是每 500 毫秒一次的轮询，它会因为「没有 pty fd」这类原因查不出东西。
/// 早期实现把所有 `None` 都当成「agent 退出了」，于是 agent 正在干活、
/// 状态点刚变成 Working，一次检测抖动就让状态点凭空消失，而且**不会
/// 自己回来**——hook 要等下一个回合事件才再报一次。
///
/// 这个测试锁住「查不了 ≠ 没有 agent」这条不变量。
/// 其对立面见 [`conclusive_no_agent_probe_clears_the_icon`]。
#[cfg(unix)]
#[gpui::test]
fn failed_local_detection_does_not_clear_hook_reported_session(cx: &mut TestAppContext) {
    use crate::agent::{AGENT_EVENT_SENTINEL, AgentStatus};

    cx.update(|cx| {
        crate::theme::init(cx);
        crate::settings::FontState::init(cx);
    });

    let view = cx.new(|cx| {
        let terminal = Terminal::new_headless(cx, 200);
        TerminalView::build_headless(cx, terminal)
    });

    // hook 报了一个回合事件：agent 自己在事件里声明了身份。
    //
    // 走本地路径：读线程旁路通知 OSC，经 `LocalNotice::Osc` 交给 UI 线程
    // （`handle_local_osc` → `try_handle_osc_sequence`），这是本地终端
    // 真实经过的一跳；`handle_remote_data` 是 SSH 那条管线，在这里会绕过
    // 读线程的摘除逻辑。
    let payload = format!(
        "777;notify;{AGENT_EVENT_SENTINEL};{}",
        r#"{"v":1,"event":"prompt-submit","agent":"claude"}"#
    );
    view.update(cx, |view, cx| {
        view.terminal.update(cx, |term, cx| {
            term.handle_local_notice(
                crate::terminal::local_pty::LocalNotice::Osc {
                    content: payload.clone().into_bytes(),
                    cursor: (0, 0),
                },
                cx,
            )
        });
    });
    cx.run_until_parked();

    let (agent, status) = view.read_with(cx, |view, cx| view.agent_tab_state(cx));
    assert_eq!(agent, Some(crate::agent::CLIAgent::Claude));
    assert_eq!(
        status,
        AgentStatus::Working,
        "前提：hook 已把状态推到 Working"
    );

    // 模拟一次「检测什么都不知道」：headless 没有 pty fd，
    // 检测会返回 `Unavailable`（缺 fd 属于「查不了」，不是「没有 agent」）。
    assert_eq!(
        Terminal::detect_agent_for_local(None, None).outcome,
        crate::terminal::terminal::LocalAgentOutcome::Unavailable,
        "前提：缺 fd 必须是「查不了」，不能是有效结论"
    );
    view.update(cx, |view, cx| {
        view.refresh_foreground_agent(cx);
    });
    cx.background_executor.advance_clock(Duration::from_secs(3));
    cx.run_until_parked();

    // 「查不了」不该被当成「agent 退出了」。
    let (agent_after, status_after) = view.read_with(cx, |view, cx| view.agent_tab_state(cx));
    assert_eq!(
        status_after,
        AgentStatus::Working,
        "检测查不了时状态点不能消失——那不是「agent 退出」的证据"
    );
    assert_eq!(
        agent_after,
        Some(crate::agent::CLIAgent::Claude),
        "hook 声明的身份也不该被检测失败抹掉"
    );
}

/// 但**有效结论**「前台不是 agent」必须让图标落回去。
///
/// 与上一条测试是一对：`Unavailable` 保持现状，`NoAgent` 清空。
/// 少了这条，修完上一条之后很容易把 `NoAgent` 也一起忽略掉，
/// 结果是 agent 退出后图标永远挂着。
///
/// 仅 unix：`LocalAgentProbe` / `apply_detected_agent` 都是 `#[cfg(unix)]`
/// （本地检测要 `tcgetpgrp` 与 `/proc` / `KERN_PROCARGS2`）。
#[cfg(unix)]
#[gpui::test]
fn conclusive_no_agent_probe_clears_the_icon(cx: &mut TestAppContext) {
    use crate::agent::CLIAgent;
    use crate::terminal::terminal::{LocalAgentOutcome, LocalAgentProbe};

    cx.update(|cx| {
        crate::theme::init(cx);
        crate::settings::FontState::init(cx);
    });

    let view = cx.new(|cx| {
        let terminal = Terminal::new_headless(cx, 200);
        TerminalView::build_headless(cx, terminal)
    });

    view.update(cx, |view, cx| {
        view.terminal.update(cx, |term, cx| {
            term.set_foreground_agent(Some(CLIAgent::CodeBuddy), cx)
        });
    });
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |view, cx| view.agent_tab_state(cx)).0,
        Some(CLIAgent::CodeBuddy),
        "前提：身份已建立"
    );

    // 拿到了 argv 但没有一个 token 命中：这是**结论**。
    view.update(cx, |view, cx| {
        view.terminal.update(cx, |term, cx| {
            term.apply_detected_agent(
                LocalAgentProbe {
                    argv: Some(vec!["vim".to_string()]),
                    outcome: LocalAgentOutcome::NoAgent,
                },
                cx,
            )
        });
    });
    cx.run_until_parked();

    assert_eq!(
        view.read_with(cx, |view, cx| view.agent_tab_state(cx)).0,
        None,
        "有效结论「前台不是 agent」必须清掉图标，否则 agent 退出后图标永远挂着"
    );
}

// ── Hook 安装引导 ──────────────────────────────────────────────────────

/// 每个 agent **各记各的**「已问过」。
///
/// 这条守的是一个真实的设计缺陷：最初两种提示共用一个 `bool`，于是
/// 「先跑了 CodeBuddy」会把 Claude 的安装引导永久吞掉——用户明明还没被问过
/// 要不要给 Claude 装 hook。用 `HashSet<CLIAgent>` 之后两者互不影响。
///
/// 用纯数据结构直接验证（不碰弹窗实体）：这里要锁的是**判定规则**，
/// 弹窗能否渲染是 GPUI 的事。
#[test]
fn hook_prompt_is_tracked_per_agent() {
    use crate::agent::CLIAgent;
    use crate::agent::hooks::should_prompt_hook_install;

    let mut answered = std::collections::HashSet::new();

    // 前提：还没问过、也没装 → Claude 该弹。
    assert!(should_prompt_hook_install(
        Some(CLIAgent::Claude),
        answered.contains(&CLIAgent::Claude),
        false
    ));

    // 用户先跑了 CodeBuddy：只该记下 CodeBuddy。
    answered.insert(CLIAgent::CodeBuddy);

    assert!(
        should_prompt_hook_install(
            Some(CLIAgent::Claude),
            answered.contains(&CLIAgent::Claude),
            false
        ),
        "记下 CodeBuddy 不该影响 Claude 的引导——两者是独立的"
    );

    // 用户又对 Claude 选了「暂不」：这才轮到 Claude 被抑制。
    answered.insert(CLIAgent::Claude);
    assert!(!should_prompt_hook_install(
        Some(CLIAgent::Claude),
        answered.contains(&CLIAgent::Claude),
        false
    ));
}

/// 「是否已装」的读取必须走 `local_bridge_path` 换算后的路径。
///
/// 这是「装完还在反复引导」那类 bug 的护栏：读侧与写侧（`install_claude_hook_local`）
/// 必须解析到**同一个文件**。曾经读侧硬拼 `$HOME/.claude/settings.json`，
/// 而写侧尊重 `CLAUDE_CONFIG_DIR`——两边一分叉，配置写进去了却读不到，
/// 用户被无限引导。
///
/// 断言用的是「经 `local_bridge_path` 算出的路径」（而不是硬编码的
/// `$HOME/.claude/...`），所以设不设 `CLAUDE_CONFIG_DIR` 都成立，
/// 且恰好锁住了「读侧确实调用了那个函数」这件事。
#[test]
fn installed_state_reads_from_the_same_path_the_installer_writes() {
    use crate::agent::hooks;

    let home =
        std::env::temp_dir().join(format!("deepterm-hook-path-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();

    let path = hooks::local_bridge_path(CLIAgent::Claude, &home, hooks::SETTINGS_REL_PATH);

    // 前提：文件还不存在 → 判为「未装」（首次使用的正常状态）。
    assert!(
        !read_installed_state_offline(CLIAgent::Claude, None, Some(&home)),
        "配置文件不存在时应判为未安装"
    );

    // 写入一份**真实**的安装结果（`plan_install` 生成的内容），
    // 位置就是 `local_bridge_path` 给出的那个。
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, hooks::plan_install(b"{}").unwrap()).unwrap();

    assert!(
        read_installed_state_offline(CLIAgent::Claude, None, Some(&home)),
        "写入 {} 后必须判为已安装；判不出来说明读侧没有走 local_bridge_path",
        path.display()
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// 「已装」判定必须**按 agent 分开**。
///
/// 三个 agent 装的是三个不同文件。共用一个布尔会让「Claude 装了」把
/// opencode 也判成已装，于是 opencode 永远不弹安装引导——用户看到的现象
/// 就是「跑 opencode 什么都不提示」。
#[test]
fn installed_state_is_per_agent() {
    use crate::agent::hooks;

    let home = std::env::temp_dir().join(format!(
        "deepterm-hook-peragent-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();

    // 只给 Claude 装上。
    let claude = hooks::local_bridge_path(CLIAgent::Claude, &home, hooks::SETTINGS_REL_PATH);
    if let Some(parent) = claude.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&claude, hooks::plan_install(b"{}").unwrap()).unwrap();

    assert!(
        read_installed_state_offline(CLIAgent::Claude, None, Some(&home)),
        "前提：Claude 已装"
    );
    assert!(
        !read_installed_state_offline(CLIAgent::OpenCode, None, Some(&home)),
        "opencode 装的是另一个文件，不该继承 Claude 的结论"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// 没有上游 hook 适配的 agent 不弹安装窗。
///
/// Cursor **不在**这个名单里：它有 `~/.cursor/hooks.json`（扁平形状，
/// 见 `agent::hooks::adapter_events` 的 Cursor 分支）。早先它在这里，
/// 理由是「没有 terminalSequence 也没有插件机制」——那个判断落后于
/// Cursor 自己的 hook 支持，tty7 早就适配了。
#[test]
fn other_agents_are_not_prompted() {
    use crate::agent::CLIAgent;
    use crate::agent::hooks::should_prompt_hook_install;

    for agent in [
        CLIAgent::Aider,
        CLIAgent::Hermes,
        CLIAgent::Vibe,
        CLIAgent::Amp,
        CLIAgent::Auggie,
    ] {
        assert!(
            !should_prompt_hook_install(Some(agent), false, false),
            "{agent:?} 不该弹安装引导——它既没有 terminalSequence，也没有可装的插件机制"
        );
    }
    // 前台没有 agent 时同样不弹。
    assert!(!should_prompt_hook_install(None, false, false));
}

/// 恢复会话时，端口转发规则必须来自磁盘上的当前配置，而不是会话快照。
///
/// 回归用例：曾经 `Panel::from_session_state` 直接把快照里的 config 交给
/// 终端，用户在 Host 表单里新加的转发规则永远不会生效——隧道静默不建，
/// 表现为「远端连不上本机服务」。
#[test]
fn restored_session_picks_up_port_forwards_added_after_the_snapshot() {
    use crate::ssh::SshConnectionConfig;
    use crate::ssh::config::AuthMethod;
    use crate::ssh::port_forward::PortForwardRule;

    let mut snapshot = SshConnectionConfig::new("88.216.68.169", "root", AuthMethod::Agent);
    snapshot.nickname = Some("M101".to_string());
    // 快照保存时还没有任何转发规则（这正是用户遇到的情形）
    assert!(snapshot.port_forwards.is_empty());

    // 之后用户在 Host 表单里加了规则，已落盘
    let mut current = snapshot.clone();
    current.port_forwards = vec![PortForwardRule {
        bind_host: "127.0.0.1".to_string(),
        bind_port: 3801,
        target_host: "127.0.0.1".to_string(),
        target_port: 3801,
        description: String::new(),
    }];

    let resolved = resolve_current_ssh_config(&snapshot, &[current.clone()]);
    assert_eq!(
        resolved.port_forwards, current.port_forwards,
        "必须采用磁盘上的规则，而不是快照里的空列表"
    );
}

/// 主机已从配置里删除（或从未保存）时退回快照：连得上优先于参数最新。
#[test]
fn unknown_host_falls_back_to_the_snapshot() {
    use crate::ssh::SshConnectionConfig;
    use crate::ssh::config::AuthMethod;

    let mut snapshot = SshConnectionConfig::new("example.com", "root", AuthMethod::Agent);
    snapshot.port = 2222;

    // 磁盘上有别的主机，但没有这一台
    let other = SshConnectionConfig::new("other.example.com", "root", AuthMethod::Agent);
    let resolved = resolve_current_ssh_config(&snapshot, &[other]);

    assert_eq!(resolved.host, "example.com");
    assert_eq!(resolved.port, 2222, "查不到时保留快照，避免连错主机");
}

/// 代理标记只存在于内存，磁盘刷新不能把它抹掉。
///
/// 回归用例：`use_system_proxy` 是 `serde(skip)` 的，磁盘上那份配置里恒为
/// false。若这里不显式从快照带过来，「使用系统代理连接」点下去会在紧接着的
/// 这次配置刷新中失效，用户看到的仍是直连。
#[test]
fn proxy_choice_survives_the_disk_refresh() {
    use crate::ssh::SshConnectionConfig;
    use crate::ssh::config::AuthMethod;

    let mut snapshot =
        SshConnectionConfig::new("overseas.example.com", "root", AuthMethod::Agent);
    snapshot.use_system_proxy = true;

    // 磁盘上的同一台主机（从未记录过代理选择，因此是 false）
    let mut on_disk = snapshot.clone();
    on_disk.use_system_proxy = false;
    assert!(
        !on_disk.use_system_proxy,
        "前提：磁盘配置不带代理标记（该字段 serde(skip)）"
    );

    let resolved = resolve_current_ssh_config(&snapshot, &[on_disk.clone()]);
    assert!(
        resolved.use_system_proxy,
        "采用磁盘配置时仍须保留本次的代理选择"
    );

    // 反向：未选代理的快照不会被磁盘配置带上代理（磁盘上恒为 false，这里显式
    // 造出 true 以证明标记来自快照而不是磁盘）。
    let mut proxied_disk = on_disk.clone();
    proxied_disk.use_system_proxy = true;
    let plain_snapshot =
        SshConnectionConfig::new("overseas.example.com", "root", AuthMethod::Agent);
    let resolved = resolve_current_ssh_config(&plain_snapshot, &[proxied_disk]);
    assert!(!resolved.use_system_proxy, "未选代理时不得凭空开启代理");
}

/// 会话恢复的完整链路：会话文件 → 还原配置 → 对齐磁盘配置，代理标记不丢。
///
/// 这是「退出重启后是否还用系统代理」的端到端判定。两段都可能丢标记：
/// 会话文件不存（`SshConnectionConfig` 上该字段 `serde(skip)`），或
/// `resolve_current_ssh_config` 对齐磁盘配置时没带过来。
#[test]
fn restored_session_keeps_the_proxy_choice_through_config_alignment() {
    use crate::ssh::SshConnectionConfig;
    use crate::ssh::config::AuthMethod;
    use crate::workspace::session_state::TerminalSessionState;

    // 用户点了「使用系统代理连接」后保存会话
    let mut live = SshConnectionConfig::new("overseas.example.com", "root", AuthMethod::Agent);
    live.use_system_proxy = true;
    let saved = TerminalSessionState::ssh(live.clone(), None);
    let json = serde_json::to_string(&saved).unwrap();

    // 重启：读回会话文件
    let restored: TerminalSessionState = serde_json::from_str(&json).unwrap();
    let restored_config = restored.ssh_config_with_proxy().expect("Ssh 分支应有配置");

    // 恢复时按 id 对齐磁盘配置（磁盘上该字段恒为 false）
    let mut on_disk = restored_config.clone();
    on_disk.use_system_proxy = false;
    let resolved = resolve_current_ssh_config(&restored_config, &[on_disk]);

    assert!(
        resolved.use_system_proxy,
        "重启恢复后仍须经系统代理（用户点的就是这个）"
    );
}

/// Windows / Linux 的 Ctrl+C / Ctrl+V 绑定语义。
///
/// 回归：`cmd-c` / `cmd-v` 在 Windows 上解析成 ⊞+C / ⊞+V（平台键），
/// 终端里按 Ctrl+C / Ctrl+V 从来没有命中的绑定；Ctrl+V 落到 `to_esc_str`
/// 发出的是 0x16（SYN）——「不能粘贴」的直接原因。
///
/// 关键约束：无选区时 `ctrl-c` **必须没有绑定**——空手让它落到
/// `on_key_down` → `to_esc_str` → `0x03`；一旦在这里命中 Copy，
/// Ctrl+C 会永远无法中断前台进程。
#[gpui::test]
fn ctrl_c_copies_only_with_selection(cx: &mut TestAppContext) {
    cx.update(|cx| {
        // 单独注册终端键位表而不是调 `init`：后者在 Windows 上会预热
        // `wsl.exe`，测试调度器下会被判为不确定。
        crate::keymap::bind(cx, terminal_key_bindings(cx));

        let resolve = |key: &str, stack: &[gpui::KeyContext]| -> Option<String> {
            let keys = vec![
                gpui::Keystroke::parse_with_os(key, crate::keymap::default_operating_system())
                    .unwrap(),
            ];
            let (bindings, _) = cx.key_bindings().borrow().bindings_for_input(&keys, stack);
            bindings.first().map(|b| b.action().name().to_string())
        };

        let context = |with_selection: bool| {
            let mut context = gpui::KeyContext::new_with_defaults(cx.platform_info().os);
            context.add(CONTEXT);
            if with_selection {
                context.add("selection");
            }
            [context]
        };

        let with_selection = context(true);
        let without_selection = context(false);

        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                resolve("cmd-c", &without_selection).as_deref(),
                Some("terminal::Copy")
            );
            assert_eq!(
                resolve("cmd-v", &without_selection).as_deref(),
                Some("terminal::Paste")
            );
            // macOS 保留 Ctrl+C = SIGINT 语义（复制走 cmd-c）。
            assert_eq!(resolve("ctrl-c", &with_selection), None);
        }

        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(
                resolve("ctrl-c", &with_selection).as_deref(),
                Some("terminal::Copy"),
                "有选区时 Ctrl+C 应复制"
            );
            assert_eq!(
                resolve("ctrl-c", &without_selection),
                None,
                "无选区时 Ctrl+C 不能命中任何绑定，必须留给 to_esc_str 发 0x03"
            );
            assert_eq!(
                resolve("ctrl-v", &without_selection).as_deref(),
                Some("terminal::Paste"),
                "Ctrl+V 必须命中粘贴"
            );
            assert_eq!(
                resolve("ctrl-shift-v", &without_selection).as_deref(),
                Some("terminal::Paste")
            );
            assert_eq!(
                resolve("ctrl-shift-c", &without_selection).as_deref(),
                Some("terminal::Copy")
            );
        }
    });
}

/// 复制动作收尾必须收起选区——这是「两次 Ctrl+C」工作流的一半：
/// 第一次复制并清掉选区，第二次没有绑定命中，Ctrl+C 变成 0x03 中断进程。
/// 若这里不清，有选区时 Ctrl+C 会永远停在复制上，进程停不下来。
#[gpui::test]
fn copy_action_clears_the_selection(cx: &mut TestAppContext) {
    cx.update(|cx| {
        crate::theme::init(cx);
        crate::settings::FontState::init(cx);
    });
    let (view, cx) = cx.add_window_view(|_window, cx| {
        let terminal = Terminal::new_headless(cx, 1_000);
        TerminalView::build_headless(cx, terminal)
    });

    view.update(cx, |view, cx| {
        view.select_all(cx);
        assert!(
            view.terminal
                .read(cx)
                .last_content()
                .selection_range
                .is_some(),
            "前提：全选后有选区"
        );

        view.copy(cx);
        assert!(
            view.terminal
                .read(cx)
                .last_content()
                .selection_range
                .is_none(),
            "复制后选区必须清空，否则下一次 Ctrl+C 仍只会复制"
        );
    });
}

/// 远端 core 失败页的 Reconnect 必须继续走远端 core。
///
/// 曾经这里复用旧 SSH 的重连事件：首次连接只要慢于 20 秒，用户点一下
/// Reconnect 就会悄悄切到“本地 PTY 里跑 ssh”。标签看起来能用了，但断网
/// 后远端程序随 SSH 一起消失，完全违背保活语义。
#[gpui::test]
fn remote_core_error_retry_stays_on_the_remote_core_path(cx: &mut TestAppContext) {
    use crate::ssh::config::AuthMethod;

    cx.update(|cx| {
        crate::theme::init(cx);
        crate::settings::FontState::init(cx);
    });
    let config = SshConnectionConfig::new("example.com", "tester", AuthMethod::Agent);
    let remote_cwd = Some("/srv/work".to_string());
    let view = cx.update(|cx| {
        TerminalView::new_remote_core_error(cx, &config, remote_cwd, "connecting")
    });

    let (target, legacy_ssh) = view.read_with(cx, |view, cx| {
        let target = view
            .ssh_connect_view
            .as_ref()
            .expect("error view must keep a retry control")
            .read(cx)
            .reconnect_target;
        let state = view.session_state(cx);
        let legacy_ssh = match state {
            TerminalSessionState::Ssh { legacy_ssh, .. } => legacy_ssh,
            _ => panic!("remote core error must still describe an SSH session"),
        };
        (target, legacy_ssh)
    });

    assert_eq!(target, ReconnectTarget::RemoteCore);
    assert!(!legacy_ssh, "远端 core 错误页不能被记成旧 SSH 会话");
}

/// 远端 core 的标签必须显示主机名，而不是 "Local Terminal"。
///
/// 回归价值：远端 core 的终端在本进程看来是 `TerminalType::Attached`
/// ——PTY 在远端 holder 里，本地只是挂接者——所以 `Terminal::is_remote()`
/// 恒为 false。`tab_label` / `tab_title_parts` 原本只认 `is_remote()`，
/// 于是这类标签掉进本地分支：本机没有 PTY fd 取不到前台进程、cwd 也只能
/// 取到本机目录，两者皆空时就渲染成 "Local Terminal"，
/// 用户重启 GUI 后看到远端标签变成 "Local Terminal" 正是这个原因。
///
/// 判据必须是「带着 SSH 配置」，与谁持有 PTY、谁建立 SSH 无关。
#[gpui::test]
fn remote_core_tab_shows_the_host_not_local_terminal(cx: &mut TestAppContext) {
    use crate::ssh::config::AuthMethod;

    let _env = crate::daemon::IsolatedTestEnv::new("/tmp/deepterm-remote-label");
    cx.update(|cx| {
        crate::theme::init(cx);
        crate::settings::FontState::init(cx);
    });

    // 手工 ssh 连接（没有 nickname）应显示 host。
    let config = SshConnectionConfig::new("192.168.194.4", "tester", AuthMethod::Agent);
    let view = cx.update(|cx| {
        TerminalView::new_remote_core_ssh_resuming(
            cx,
            &config,
            Some("/home/tester".into()),
            Some("lingsi-ubuntu/t19".to_string()),
            120,
            40,
        )
    });

    view.read_with(cx, |view, cx| {
        // 前提：这类终端确实不是 `Remote`，所以本测试守的是"不能只靠它"。
        assert!(
            !view.terminal.read(cx).is_remote(),
            "前提：远端 core 终端是 Attached，is_remote() 为 false"
        );

        let label = view.tab_label(cx);
        assert!(
            !label.contains("Local Terminal"),
            "远端标签不得显示成 Local Terminal，实际 {label:?}"
        );
        assert!(
            label.contains("192.168.194.4"),
            "手工 ssh 连接的标签应包含服务器地址，实际 {label:?}"
        );
        // 远端工作路径也要出现，并且把 `/home/<user>` 缩成 `~`。
        assert!(
            label.contains("~"),
            "远端 cwd 应相对家目录缩写，实际 {label:?}"
        );

        let (name, _cwd) = view.tab_title_parts(cx);
        assert!(
            !name.contains("Local Terminal"),
            "两段式标签的名字段也不能是 Local Terminal，实际 {name:?}"
        );
        assert!(
            name.contains("192.168.194.4"),
            "两段式标签的名字段应含主机，实际 {name:?}"
        );
    });
}

/// 重启 GUI 接回远端终端后，标签必须显示"正在跑什么"，空闲时显示 shell。
///
/// 回归价值（用户实测）：重启 deepterm 后接回远端标签，**图标是对的、
/// 文字里却没有程序名**。两个数据源分叉了——
///
/// - 图标读 `foreground_argv`，由守护进程 `Kind::Meta` 补发快照 → 正确；
/// - 标签文字读 `remote_process_name`，唯一写入点是运行期的
///   `OSC 1337;Proc=`，而 attach 只重放整屏快照、不回放历史 OSC。
///
/// 空闲时连 shell 名也没有（客户端没见过 spawn 的 shell），标签只剩主机名。
/// 这条用例从"视图 + 一份 Meta"出发，走真实的 `tab_label` 路径断言三段
/// 信息齐备：主机、程序名（或 shell 名）、远端 cwd。
#[gpui::test]
fn restored_remote_tab_shows_the_foreground_program_then_falls_back_to_shell(
    cx: &mut TestAppContext,
) {
    use crate::daemon::terminal::TerminalMeta;
    use crate::ssh::config::AuthMethod;

    let _env = crate::daemon::IsolatedTestEnv::new("/tmp/deepterm-remote-restored-label");
    cx.update(|cx| {
        crate::theme::init(cx);
        crate::settings::FontState::init(cx);
    });

    let config = SshConnectionConfig::new("192.168.194.4", "tester", AuthMethod::Agent);
    let view = cx.update(|cx| {
        TerminalView::new_remote_core_ssh_resuming(
            cx,
            &config,
            Some("/home/tester/project".into()),
            Some("lingsi-ubuntu/t2".to_string()),
            120,
            40,
        )
    });

    // 守护进程的 Meta 快照：opencode 在前台，shell 是 zsh。
    view.update(cx, |view, cx| {
        let terminal = view.terminal().clone();
        terminal.update(cx, |term, cx| {
            term.apply_daemon_meta(
                TerminalMeta {
                    foreground: Some("opencode".into()),
                    shell: Some("zsh".into()),
                    argv: Some(vec!["opencode".into()]),
                    ..Default::default()
                },
                cx,
            );
        });
    });

    view.read_with(cx, |view, cx| {
        let label = view.tab_label(cx);
        assert!(
            label.contains("192.168.194.4"),
            "标签必须带主机，实际 {label:?}"
        );
        assert!(
            label.contains("opencode"),
            "重启后标签必须显示正在跑的程序，实际 {label:?}"
        );
        assert!(
            label.contains("~/project"),
            "远端 cwd 应相对家目录缩写，实际 {label:?}"
        );

        let (name, cwd) = view.tab_title_parts(cx);
        assert!(
            name.contains("opencode"),
            "两段式标签的名字段应含程序名，实际 {name:?}"
        );
        assert_eq!(cwd, "~/project", "目录段应单独给出缩写后的路径");
    });

    // 回到 shell：程序名清空，标签回落成 shell 名，而不是只剩主机。
    view.update(cx, |view, cx| {
        let terminal = view.terminal().clone();
        terminal.update(cx, |term, cx| {
            term.apply_daemon_meta(
                TerminalMeta {
                    foreground: None,
                    shell: Some("zsh".into()),
                    ..Default::default()
                },
                cx,
            );
        });
    });

    view.read_with(cx, |view, cx| {
        let label = view.tab_label(cx);
        assert!(
            label.contains("zsh"),
            "空闲时标签要回落成 shell 名，实际 {label:?}"
        );
        assert!(
            !label.contains("opencode"),
            "已经退出的程序名不能残留在标签上，实际 {label:?}"
        );
    });
}

/// Herdr 式恢复：视图必须在任何网络调用之前返回，并把保存的
/// `machine/tN` 保留为自己的身份。旧实现会在这里同步等 SSH，GUI 重启
/// 时整窗无响应；地址丢失则会另起一个 shell，让 `opencode` 消失。
#[gpui::test]
fn remote_core_view_returns_before_connecting_and_keeps_its_address(cx: &mut TestAppContext) {
    use crate::ssh::config::AuthMethod;

    let _env = crate::daemon::IsolatedTestEnv::new("/tmp/deepterm-remote-view");
    cx.update(|cx| {
        crate::theme::init(cx);
        crate::settings::FontState::init(cx);
    });
    let config = SshConnectionConfig::new("unreachable.invalid", "tester", AuthMethod::Agent);
    let address = Some("lingsi-ubuntu/t19".to_string());
    let started = std::time::Instant::now();
    let view = cx.update(|cx| {
        TerminalView::new_remote_core_ssh_resuming(cx, &config, None, address.clone(), 120, 40)
    });
    assert!(
        started.elapsed() < std::time::Duration::from_millis(250),
        "视图构造不得等待后台 SSH/daemon attach"
    );
    view.read_with(cx, |view, cx| {
        assert!(!view.legacy_ssh, "默认远端路径不能降级成旧 SSH");
        assert_eq!(view.session_state(cx).daemon_address(), address.as_deref());
    });
}

/// 滚轮倍率：触摸板精确像素 1:1，普通滚轮每格 3 行，程序接管恒为 1。
#[test]
fn wheel_scroll_multiplier_matches_input_precision() {
    assert_eq!(wheel_scroll_multiplier(true, false), 1.0);
    assert_eq!(wheel_scroll_multiplier(false, false), WHEEL_LINES_PER_NOTCH);
    assert_eq!(wheel_scroll_multiplier(true, true), 1.0);
    assert_eq!(wheel_scroll_multiplier(false, true), 1.0);
}
