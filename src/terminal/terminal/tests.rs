use super::MAX_SYNC_HOLD;
use super::{
    IndexedCell, PackedCell, RESIZE_COALESCE_DELAY, Terminal, TerminalBounds, TerminalContent,
    TerminalType, packed_zerowidth,
};
/// 本地路径的 OSC 通知类型。
use crate::terminal::local_pty::LocalNotice;
use alacritty_terminal::term::test::mock_term;
use alacritty_terminal::vte::ansi::Handler;
use gpui::{AppContext as _, Bounds, Entity, TestAppContext, point, px, size};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// **停在同步更新里必须能被强制解冻。**
///
/// 回归价值：这是"opencode TUI 直接卡死界面"的根因之一。
///
/// 程序发 `?2026h` 后 vte **停止解析**、把后续字节全囤进 sync 缓冲；
/// 而它的 `Timeout` 实现判的是"是否被设置"而不是"是否到期"，
/// **永远不会自己结束**。opencode 一次滚轮重绘发 51 对 `?2026h/?2026l`，
/// 只要收尾那一对丢了，画面就永久冻住。
///
/// herdr 对此有 `MAX_HOLD = 1s` 的兜底（`herdr-app/src/vt.rs:1674`）。
/// 这条用例钉住同样的行为：卡住超过 `MAX_SYNC_HOLD` 后，积压的字节必须
/// 被真正解析进网格，并且发出重绘事件。
#[gpui::test]
fn a_stuck_synchronized_update_is_released_after_the_hold_limit(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| Terminal::new_headless(cx, 1_000));
    terminal.update(cx, |t, cx| {
        // 半帧：只有 `?2026h`，收尾的 `?2026l` 丢了。
        t.handle_remote_data(b"\x1b[?2026hSTUCK-FRAME", cx);

        // 此刻解析器确实停在同步块里，屏幕上看不到这行。
        assert!(
            t.vte_processor.sync_bytes_count() > 0,
            "构造失败：应停在同步更新里"
        );
        let text_before = t.screen_text_for_test();
        assert!(
            !text_before.contains("STUCK-FRAME"),
            "同步块里的内容不该已经显示: {text_before:?}"
        );

        // 把"卡住起点"往前拨到超过上限，再喂一帧触发检查。
        //
        // 真实路径上这由 `watch_sync_hold` 里的计时器完成；这里直接操纵
        // 时间戳，避免测试真的 sleep 1 秒（那会让整批测试变慢）。
        t.sync_held_since = Some(std::time::Instant::now() - MAX_SYNC_HOLD * 2);
        t.handle_remote_data(b"", cx);

        assert_eq!(
            t.vte_processor.sync_bytes_count(),
            0,
            "超过上限后必须强制解冻，否则界面永久冻住"
        );
        let text_after = t.screen_text_for_test();
        assert!(
            text_after.contains("STUCK-FRAME"),
            "解冻后积压的字节必须真的画出来: {text_after:?}"
        );
    });
}

/// 正常收到 `?2026l` 时不该触发解冻，也不该留下计时器。
#[gpui::test]
fn a_complete_synchronized_update_is_not_disturbed(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| Terminal::new_headless(cx, 1_000));
    terminal.update(cx, |t, cx| {
        t.handle_remote_data(b"\x1b[?2026hOK-FRAME\x1b[?2026l", cx);
        assert_eq!(
            t.vte_processor.sync_bytes_count(),
            0,
            "成对的同步更新应当正常结束"
        );
        assert!(t.sync_held_since.is_none(), "没卡住就不该记起止点");
        assert!(t.sync_hold_task.is_none(), "没卡住就不该留空转的计时器");
        assert!(
            t.screen_text_for_test().contains("OK-FRAME"),
            "内容应当已经画出来"
        );
    });
}

/// **全屏程序（备用屏）不能滚动它的“界面”。**
///
/// 回归价值：这是"htop / nvim / opencode 整个界面被滚走"的直接原因。
/// 备用屏没有回滚区，`scroll_display` 只会把画面整体平移出去，露出
/// 底下的空白。herdr 在滚轮入口先判 `alt_screen()` 走方向键转发；
/// 这里把约束下沉到 `scroll_by`，让**所有**滚动入口（滚轮、PgUp/PgDn、
/// Home/End、滚动条拖拽）都受同一保护。
#[gpui::test]
fn alternate_screen_ignores_every_scroll_entry_point(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| Terminal::new_headless(cx, 1_000));
    terminal.update(cx, |t, cx| {
        // 先堆出可滚动的历史，确认普通模式下确实能滚。
        for i in 0..80 {
            t.handle_remote_data(format!("line {i}\r\n").as_bytes(), cx);
        }
        t.scroll_line_up();
        assert!(
            t.term.lock().grid().display_offset() > 0,
            "普通终端里应当能滚进回滚区"
        );

        // 进备用屏——nvim / htop 启动时发的就是它。
        t.handle_remote_data(b"\x1b[?1049h", cx);
        t.term
            .lock()
            .scroll_display(alacritty_terminal::grid::Scroll::Bottom);

        // 所有入口都不该改动显示区。
        let before = t.term.lock().grid().display_offset();
        t.scroll_line_up();
        t.scroll_page_up();
        t.scroll_to_top();
        assert_eq!(
            t.term.lock().grid().display_offset(),
            before,
            "备用屏下任何滚动入口都不该移动画面（TUI 会被滚走）"
        );
    });
}

/// 备用屏里的滚轮要转成方向键发给程序，而不是本地滚动。
///
/// 与上一条互补：不是"什么都不做"——nvim 里滚轮该能看到内容滚动，
/// 那是程序收到方向键后自己重绘的。本地滚动则是错的（会把整个界面
/// 连同边框一起平移）。
#[gpui::test]
fn wheel_in_the_alternate_screen_is_forwarded_as_arrow_keys(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| Terminal::new_headless(cx, 1_000));
    terminal.update(cx, |t, cx| {
        t.handle_remote_data(b"\x1b[?1049h", cx);
        assert!(t.in_alternate_screen());
        // 这一层的判断：是备用屏 → 走方向键转发。
        assert!(t.in_alternate_screen(), "备用屏下滚轮应转发方向键");
        // 生成的字节必须是方向键，不是滚动指令。
        let seq = crate::terminal::mappings::mouse::alt_scroll(-3);
        assert_eq!(seq, b"\x1bOB\x1bOB\x1bOB");
    });
}

/// **全屏程序的滚动判断必须用实时模式，不能用滞后的渲染快照。**
///
/// 回归价值：`scroll_wheel` 原本读 `last_content.mode`。那是渲染快照，
/// 而 `update_last_content` 为了不阻塞渲染，拿不到网格锁时会整轮跳过
/// （`MAX_SNAPSHOT_LOCK_SKIPS`）。nvim / htop 持续重绘，锁争用频繁，
/// 快照常常落后几帧——于是在程序刚切到全屏时，滚轮被判成"普通终端"，
/// 走进 `scroll_display` 把整个 TUI 界面平移出去。
///
/// 这条用例刻意**不刷新** `last_content`：它模拟的正是"快照还停在旧状态"
/// 的那一刻。两个真实闸门必须仍然判对：
///
/// - [`Terminal::program_owns_scroll`] —— 决定滚轮倍率是否归程序；
/// - [`Terminal::in_alternate_screen`] —— 决定滚轮走方向键还是本地滚动。
///
/// （曾有一个 `full_screen_wheel_mode` 私有函数与这条用例对应，但它用
/// `ALT_SCREEN | ALTERNATE_SCROLL` 的位与判定，而 `ALTERNATE_SCROLL`
/// 默认开启、等于没判；生产路径从未调用它，见 `scroll_wheel` 里"不用
/// `ALTERNATE_SCROLL` 作条件"的说明。已删除，用例改钉真实闸门。）
#[gpui::test]
fn full_screen_detection_ignores_a_stale_render_snapshot(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| Terminal::new_headless(cx, 1_000));
    terminal.update(cx, |t, cx| {
        // 先确认普通 shell 下两个闸门都判"不是全屏程序"。
        assert!(!t.in_alternate_screen(), "普通终端不该在备用屏");
        assert!(!t.program_owns_scroll(), "普通终端不该由程序接管滚轮");

        // nvim 启动时发的序列：切到备用屏。
        t.handle_remote_data(b"\x1b[?1049h", cx);

        // 此刻 `last_content` 仍是旧快照（真实场景里锁争用让更新被跳过）。
        // 判断仍必须是"全屏"——否则滚轮会把界面滚走。
        assert!(
            t.in_alternate_screen(),
            "快照滞后时也必须认出备用屏（否则 nvim 里滚轮会滚走界面）"
        );
        assert!(
            t.program_owns_scroll(),
            "快照滞后时也必须判出程序接管滚轮（否则倍率会把界面滚飞）"
        );

        // 退出全屏后要回到普通模式。
        t.handle_remote_data(b"\x1b[?1049l", cx);
        assert!(!t.in_alternate_screen(), "退出备用屏后应恢复普通滚动");
        assert!(!t.program_owns_scroll(), "退出备用屏后倍率应恢复本地策略");
    });
}

/// 滚轮「只转发」的判定必须与 `scroll_wheel` 的真实分派逐条一致。
///
/// 视图层用它决定要不要 `cx.notify()`：判错成"只转发"会漏掉本地滚动
/// 的重绘（画面卡住不动），判错成"有本地变化"则退化成纯空转的整窗
/// 重绘（滚动期间 60–120Hz 的空帧）。
///
/// 这里逐条覆盖 `scroll_wheel` 的三个分支，并顺带断言真实行为与判定
/// 一致（用 display_offset 是否变化当证据）。
#[gpui::test]
fn wheel_forwarding_matches_the_dispatch_in_scroll_wheel(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| Terminal::new_headless(cx, 1_000));
    terminal.update(cx, |t, cx| {
        for i in 0..80 {
            t.handle_remote_data(format!("line {i}\r\n").as_bytes(), cx);
        }

        // ① 普通主屏、无鼠标模式：本地滚动，会改画面。
        assert!(!t.program_owns_scroll());
        assert!(
            !t.wheel_is_forwarded_only(false),
            "主屏非鼠标模式必须走本地滚动，否则 notify 会被误吞"
        );

        // ② 主屏 + 程序开了鼠标上报：只转发报告。
        t.handle_remote_data(b"\x1b[?1000h\x1b[?1006h", cx);
        assert!(t.mouse_mode(false));
        assert!(
            t.wheel_is_forwarded_only(false),
            "鼠标模式只转发报告，不该请求重绘"
        );

        // 按住 shift 时 `mouse_mode` 让路给本地滚动——这一条最容易错，
        // 视图层的 notify 必须跟着回来。
        assert!(!t.mouse_mode(true));
        assert!(
            !t.wheel_is_forwarded_only(true),
            "shift 覆盖鼠标模式后走本地滚动，必须保留重绘"
        );

        // ③ 备用屏：滚轮转方向键，只转发。
        t.handle_remote_data(b"\x1b[?1049h", cx);
        assert!(
            t.wheel_is_forwarded_only(false),
            "备用屏滚轮只转发方向键，不该请求重绘"
        );
        // 备用屏 + shift：`scroll_wheel` 会落进 `scroll_by`，而后者对
        // 备用屏直接返回（没有回滚区可滚），所以画面同样不变。
        assert!(
            t.wheel_is_forwarded_only(true),
            "备用屏 + shift 走 scroll_by，但它不改画面，仍不该请求重绘"
        );
        let before = t.term.lock().grid().display_offset();
        t.scroll_wheel(
            &gpui::ScrollEvent {
                source: gpui::ScrollSource::Pointer,
                position: gpui::point(px(0.0), px(0.0)),
                delta: gpui::ScrollDelta::Lines(gpui::point(0.0f32, 1.0f32)),
                modifiers: gpui::Modifiers {
                    shift: true,
                    ..Default::default()
                },
                touch_phase: gpui::TouchPhase::Moved,
            },
            1.0,
        );
        assert_eq!(
            t.term.lock().grid().display_offset(),
            before,
            "备用屏 + shift 的本地滚动是空操作——判定与真实行为必须一致"
        );
    });
}

/// 滚动条拖拽必须做「绝对定位」：同一帧内可能连续收到多个 MouseMove，
/// 不能拿滞后的 `last_content.display_offset` 反复叠加 delta。
#[gpui::test]
fn set_display_offset_uses_live_grid_offset_across_rapid_moves(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| Terminal::new_headless(cx, 1_000));
    terminal.update(cx, |t, cx| {
        t.terminal_bounds = bounds_for(80, 24);
        for i in 0..120 {
            t.handle_remote_data(format!("line {i}\r\n").as_bytes(), cx);
        }
        t.update_last_content(true);
        let max_offset = t.scrollbar_metrics().3;
        assert!(
            max_offset >= 40,
            "测试需要足够 scrollback，实际 {max_offset}"
        );
        let snapshot_offset = t.last_content.display_offset;

        t.set_display_offset(10, cx);
        t.set_display_offset(20, cx);
        assert_eq!(
            t.term.lock().grid().display_offset(),
            20,
            "第二次绝对定位不能把第一次的位移再叠加一遍（旧快照导致变成 30）"
        );
        assert_eq!(
            t.last_content.display_offset, snapshot_offset,
            "测试必须在未刷新快照的窗口内执行才有回归价值"
        );

        t.set_display_offset(usize::MAX, cx);
        assert_eq!(
            t.term.lock().grid().display_offset(),
            max_offset,
            "越界 offset 应 clamp 到历史末尾"
        );
        t.set_display_offset(0, cx);
        assert_eq!(t.term.lock().grid().display_offset(), 0);
    });
}

/// 滚轮累加器：保留不足一行的像素余数、Started 事件的首个 delta 不丢、
/// Ended 把超过半行的余数结算成一行，且不能用 viewport 高度取模。
#[gpui::test]
fn wheel_scroll_accumulates_fractional_lines_accurately(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| Terminal::new_headless(cx, 1_000));
    terminal.update(cx, |t, cx| {
        t.terminal_bounds = bounds_for(80, 24);
        for i in 0..80 {
            t.handle_remote_data(format!("line {i}\r\n").as_bytes(), cx);
        }
        let ev = |delta: gpui::ScrollDelta, touch_phase: gpui::TouchPhase| gpui::ScrollEvent {
            source: gpui::ScrollSource::Pointer,
            position: gpui::point(px(0.0), px(0.0)),
            delta,
            modifiers: gpui::Modifiers::default(),
            touch_phase,
        };
        let offset = |t: &Terminal| t.term.lock().grid().display_offset();

        // Started 事件自身携带的 delta 不能被吞掉。line_height=16，
        // Lines(1) * 3 倍率 => 3 行。
        let before = offset(t);
        t.scroll_wheel(
            &ev(
                gpui::ScrollDelta::Lines(gpui::point(0.0f32, 1.0f32)),
                gpui::TouchPhase::Started,
            ),
            3.0,
        );
        assert_eq!(offset(t), before + 3, "Started 的首个位移不应丢失");

        // 精确像素滚动：半行 8px 不滚，再 8px 滚一行，再来两个 8px
        // 继续保留余数，总计精确 2 行。
        let before = offset(t);
        let pixels = |py: f32| gpui::ScrollDelta::Pixels(gpui::point(px(0.0), px(py)));
        t.scroll_wheel(&ev(pixels(8.0), gpui::TouchPhase::Started), 1.0);
        assert_eq!(offset(t), before, "不足一行不应滚动");
        t.scroll_wheel(&ev(pixels(8.0), gpui::TouchPhase::Moved), 1.0);
        assert_eq!(offset(t), before + 1, "满一行应精确滚一行");
        t.scroll_wheel(&ev(pixels(8.0), gpui::TouchPhase::Moved), 1.0);
        t.scroll_wheel(&ev(pixels(8.0), gpui::TouchPhase::Moved), 1.0);
        assert_eq!(offset(t), before + 2, "小数余量必须保留，不能丢失或重复");

        // 一次滑过一整个视口高度（24 行 = 384px）：不应因按视口高度
        // 取模而被吞行/错位。
        let before = offset(t);
        t.scroll_wheel(&ev(pixels(24.0 * 16.0), gpui::TouchPhase::Started), 1.0);
        assert_eq!(offset(t), before + 24, "跨越一个视口高度仍应精确滚 24 行");

        // Ended 时把超过半行的余数结算成一行。
        let before = offset(t);
        t.scroll_wheel(&ev(pixels(10.0), gpui::TouchPhase::Started), 1.0);
        assert_eq!(offset(t), before);
        t.scroll_wheel(&ev(pixels(0.0), gpui::TouchPhase::Ended), 1.0);
        assert_eq!(offset(t), before + 1, "Ended 时 0.625 行余数应结算为 1 行");
    });
}

#[gpui::test]
fn focus_check_never_blocks_on_grid_lock(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| Terminal::new_headless(cx, 1_000));
    terminal.update(cx, |terminal, _cx| {
        // 模拟读线程持 lease/网格锁：Wakeup 里的检查必须立刻返回并置
        // pending，而不是排队等锁。克隆 Arc 只是为了让 guard 不借用
        // `terminal` 本身，避免与下面的 `&mut` 调用冲突。
        let term = terminal.term.clone();
        let guard = term.lock();
        let started = std::time::Instant::now();
        terminal.check_focus_mode_enabled();
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "拿不到网格锁时不应阻塞"
        );
        assert!(terminal.focus_check_pending);
        drop(guard);

        // 锁释放后的下一轮检查应清掉 pending，并正常应用模式。
        terminal.check_focus_mode_enabled();
        assert!(!terminal.focus_check_pending);
    });
}

/// 挂接式终端必须能把外部灌进来的字节解析成内容。
///
/// 这条保护 `new_attached` 与 `handle_remote_data` 之间的接线：
/// 挂接式终端没有本地读线程，字节**只**能从 `handle_remote_data` 进，
/// 一旦那条路断了，界面上永远是空屏——而所有本地终端的测试都不会发现。
#[gpui::test]
fn attached_terminal_parses_bytes_from_its_byte_source(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| {
        Terminal::new_attached(
            cx,
            "t1".to_string(),
            80,
            24,
            1_000,
            |_| {},
            |_, _, _, _, _| {},
        )
    });

    terminal.update(cx, |t, cx| {
        t.handle_remote_data(b"attached-hello", cx);
        // 直接读 `Term` 而不是 `last_content()`：后者是渲染快照，
        // 要等一次 `update_last_content` 才刷新，与"字节有没有进网格"
        // 是两件事。这条测的是后者。
        let text: String = {
            let term = t.term.lock();
            let grid = term.grid();
            let mut out = String::new();
            let rows = alacritty_terminal::grid::Dimensions::screen_lines(grid);
            let cols = alacritty_terminal::grid::Dimensions::columns(grid);
            for row in 0..rows {
                let line = &grid[alacritty_terminal::index::Line(row as i32)];
                for col in 0..cols {
                    out.push(line[alacritty_terminal::index::Column(col)].c);
                }
            }
            out
        };
        assert!(
            text.contains("attached-hello"),
            "挂接式终端应解析外部字节，实际内容: {text:?}"
        );
    });
}

/// 挂接式终端的类型标识必须能被认出来。
///
/// 这条钉住的是"关窗不杀程序"的前提：界面上要能区分"这是挂在守护
/// 进程上的终端"，否则 `cmd-w` / 退出流程会照本地终端的方式去
/// shutdown，把用户的程序杀掉。
#[gpui::test]
fn attached_terminals_identify_themselves(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| {
        Terminal::new_attached(
            cx,
            "t7".to_string(),
            80,
            24,
            1_000,
            |_| {},
            |_, _, _, _, _| {},
        )
    });
    terminal.read_with(cx, |t, _| {
        assert!(t.is_attached(), "应被识别为挂接式终端");
        assert!(!t.is_remote(), "挂接式终端不是 SSH 远程终端");
        assert_eq!(t.attached_address(), Some("t7"));
    });
}

/// 远端视图先于连接存在时，地址为空；attach 成功后同一实体必须接收
/// 返回的 `machine/tN`。若这里仍是空串，会话保存会再次丢掉地址，GUI
/// 重启只能新建终端，前台 `opencode` 也会丢失。
#[gpui::test]
fn attached_address_can_be_bound_after_the_view_is_created(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| {
        Terminal::new_attached(cx, String::new(), 80, 24, 1_000, |_| {}, |_, _, _, _, _| {})
    });
    terminal.update(cx, |terminal, _cx| {
        assert_eq!(terminal.attached_address(), None);
        terminal.set_attached_address("lingsi-ubuntu/t42".into());
        assert_eq!(terminal.attached_address(), Some("lingsi-ubuntu/t42"));
    });
}

/// 普通本地终端不能被误判成挂接式。
///
/// 反向保护：若 `is_attached` 写错（比如 `matches!` 用反了），
/// 所有本地终端都会走"关窗不清理"的路径，泄漏 PTY 与子进程。
#[gpui::test]
fn a_headless_terminal_is_not_attached(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| Terminal::new_headless(cx, 1_000));
    terminal.read_with(cx, |t, _| {
        assert!(!t.is_attached());
        assert_eq!(t.attached_address(), None);
    });
}

/// **挂接式终端的渲染几何在构造时必须等于会话网格。**
///
/// 这是"恢复后 TUI 布局全乱、拖一下窗口才好"的直接修复：`Term` 按
/// attach 的 cols/rows 建，但 `terminal_bounds` 若停在 `default()`
/// （55×18），`TerminalView::remote_attach_grid` 会把 55×18 当成真实
/// 尺寸报给守护进程，远端 TUI 于是按 55 列重排一次，随后又被改回来。
#[gpui::test]
fn attached_terminal_geometry_starts_at_the_session_grid(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| {
        Terminal::new_attached(cx, "t1".into(), 126, 43, 1_000, |_| {}, |_, _, _, _, _| {})
    });
    terminal.read_with(cx, |t, _| {
        assert_eq!(
            (
                t.terminal_bounds.num_columns(),
                t.terminal_bounds.num_lines()
            ),
            (126, 43),
            "挂接式终端一开始就必须按会话网格渲染，否则首帧会把错误尺寸报给守护进程"
        );
    });
}

/// attach 回复里的实际网格与本地不同时必须能对齐过去。
///
/// 守护进程的 resize 只等 120ms，超时就会按旧网格生成快照；快照是
/// "绝对定位 + `?7l`"的字节流，网格差一列就会错位。`adopt_daemon_grid`
/// 是唯一能在喂字节之前纠正它的地方。
#[gpui::test]
fn adopt_daemon_grid_reflows_the_local_vt(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| {
        Terminal::new_attached(cx, "t1".into(), 126, 43, 1_000, |_| {}, |_, _, _, _, _| {})
    });
    terminal.update(cx, |t, cx| {
        assert!(t.adopt_daemon_grid(174, 66));
        assert_eq!(t.terminal_bounds.num_columns(), 174);
        assert_eq!(t.terminal_bounds.num_lines(), 66);
        {
            let term = t.term.lock();
            assert_eq!(
                alacritty_terminal::grid::Dimensions::columns(term.grid()),
                174
            );
        }
        // 已经一致：不该再 reflow（resize 会重排回滚、并触发整屏重绘）。
        assert!(!t.adopt_daemon_grid(174, 66));
        // 非法尺寸不能把网格弄成 0 列（`num_columns` 是除法，0 会 panic）。
        assert!(!t.adopt_daemon_grid(0, 0));
        let _ = cx;
    });
}

/// "已知行列数反算像素尺寸"必须真的换回同样的行列数。
///
/// `num_columns()` 是 `(size / cell).floor()`：浮点乘一次就可能少算一格
/// （实测 `cell = 9.6px` 时 15 列会算成 14 列）。少一格会让渲染层与
/// `term_geometry` 上报都按错误列数走。
#[test]
fn extent_for_round_trips_every_grid_count() {
    let cells = [9.0f32, 9.6, 8.5, 7.8, 11.11, 6.666_666_5, 1.0, 16.0];
    for cell in cells {
        let cell = px(cell);
        for n in 1..=400usize {
            let extent = TerminalBounds::extent_for(cell, n);
            let back = (extent.as_f32() / cell.as_f32()).floor() as usize;
            assert_eq!(back, n, "cell={cell:?} n={n} extent={extent:?}");
        }
    }
    // 0 单元格不能返回正数（否则调用方会拿到一个假的尺寸）。
    assert_eq!(TerminalBounds::extent_for(px(9.0), 0), px(0.0));
}

#[test]
fn scrollback_budget_shrinks_wide_windows_only() {
    // 31 列默认几何下 10k 行仍在 32 MB 预算内。
    assert_eq!(super::scrollback_lines_for_cols(10_000, 31), 10_000);
    // 250 列：每行 32 + 24*250 = 6032 B，32 MB / 6032 ≈ 5563 行。
    let wide = super::scrollback_lines_for_cols(10_000, 250);
    assert!((5_000..=5_800).contains(&wide), "wide={wide}");
    // 用户显式配置更小时不放大。
    assert_eq!(super::scrollback_lines_for_cols(2_000, 31), 2_000);
    // 不允许超过全局上限。
    assert!(super::scrollback_lines_for_cols(usize::MAX, 31) <= super::MAX_SCROLLBACK_LINES);
}

#[gpui::test]
fn user_scroll_exposes_positive_shift(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| Terminal::new_headless(cx, 1_000));
    terminal.update(cx, |t, cx| {
        let mut bytes = Vec::new();
        for i in 0..80 {
            bytes.extend_from_slice(format!("line {i}\r\n").as_bytes());
        }
        t.handle_remote_data(&bytes, cx);
        t.sync_for_test(cx);
        assert!(t.scroll_shift() == 0, "首次快照不应有位移");

        t.scroll_line_up();
        t.sync_for_test(cx);
        // 视口向历史方向移动：新第 i 行 = 旧第 i-1 行，位移是 -1。
        assert_eq!(t.scroll_shift(), -1, "上滚一行应识别为 -1");
    });
}

#[test]
fn detect_scroll_shift_recognizes_one_line_and_clear() {
    let old = [1u64, 2, 3, 4, 5, 6];
    // 上滚一行：新行 = 旧行 i+1，最后一行是全新内容。
    let new = [2u64, 3, 4, 5, 6, 99];
    assert_eq!(super::detect_scroll_shift(&old, &new), 1);
    // 下滚一行：新行 = 旧行 i-1。
    let new = [99u64, 1, 2, 3, 4, 5];
    assert_eq!(super::detect_scroll_shift(&old, &new), -1);
    // 清屏/无关重绘：不应误判成滚动。
    let new = [99u64, 98, 97, 96, 95, 94];
    assert_eq!(super::detect_scroll_shift(&old, &new), 0);
}

#[test]
fn search_finds_matches_across_scrollback_case_folded() {
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::term::test::TermSize;

    // 4 行屏、10k 回滚：写入两行后 linefeed 两次，制造 scrollback。
    let size = TermSize::new(20, 4);
    let mut term = alacritty_terminal::term::Term::new(
        alacritty_terminal::term::Config::default(),
        &size,
        alacritty_terminal::event::VoidListener,
    );
    term.goto(0, 0);
    for c in "hello".chars() {
        term.input(c);
    }
    term.linefeed();
    for c in "World".chars() {
        term.input(c);
    }
    // 光标移到屏底再 linefeed：两行内容整体进 scrollback（hello → Line(-1)）
    term.goto(3, 0);
    term.linefeed();

    let matches = super::search_matches_in_grid(&term, "HELLO");
    assert_eq!(matches.len(), 1, "大小写折叠应命中 hello");
    let m = &matches[0];
    assert_eq!(m.start.line, Line(-1), "应命中 scrollback 里的 hello");
    assert_eq!(m.start.column, Column(0));
    // end 为开区间：命中尾字符列 + 1
    assert_eq!(m.end.column, Column(5));

    // 多行命中："l" 在两行都有
    let l_matches = super::search_matches_in_grid(&term, "l");
    assert_eq!(l_matches.len(), 3, "hello 两个 l + World 一个 l");
}

#[test]
fn search_finds_cjk_text() {
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::term::test::TermSize;

    // 4 行屏：写入中文 + 英文混合行，验证宽字符检索。
    let size = TermSize::new(20, 4);
    let mut term = alacritty_terminal::term::Term::new(
        alacritty_terminal::term::Config::default(),
        &size,
        alacritty_terminal::event::VoidListener,
    );
    term.goto(0, 0);
    for c in "你好 deepterm 世界".chars() {
        term.input(c);
    }

    let matches = super::search_matches_in_grid(&term, "你好");
    assert_eq!(matches.len(), 1, "应命中中文词");
    let m = &matches[0];
    assert_eq!(m.start.line, Line(0));
    assert_eq!(m.start.column, Column(0));
    // 宽字符占 2 格：end 应为列 4（开区间，尾字符列 0+占宽 2、第二个字列 2+占宽 2）
    assert_eq!(m.end.column, Column(4));

    // 单个中文字 + 英文词
    assert_eq!(super::search_matches_in_grid(&term, "世界").len(), 1);
    assert_eq!(super::search_matches_in_grid(&term, "deepterm").len(), 1);
}

#[test]
fn search_skips_empty_and_overlapping_hits() {
    let term = mock_term("aaaa");
    // "aa" 应命中 2 次（重叠跳过），而不是 3 次（滑动窗口）
    let matches = super::search_matches_in_grid(&term, "aa");
    assert_eq!(matches.len(), 2);
    assert_eq!(
        matches[0].start.column,
        alacritty_terminal::index::Column(0)
    );
    assert_eq!(
        matches[1].start.column,
        alacritty_terminal::index::Column(2)
    );
    // 空串 / 纯空白无命中
    assert!(super::search_matches_in_grid(&term, "").is_empty());
    assert!(super::search_matches_in_grid(&term, "   ").is_empty());
}

#[test]
fn search_snapshot_matches_sync_scan_and_follows_grid_drift() {
    use super::AlacPoint;
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::term::test::TermSize;

    let size = TermSize::new(20, 4);
    let mut term = alacritty_terminal::term::Term::new(
        alacritty_terminal::term::Config::default(),
        &size,
        alacritty_terminal::event::VoidListener,
    );
    term.goto(0, 0);
    for c in "hello".chars() {
        term.input(c);
    }
    term.linefeed();
    for c in "world".chars() {
        term.input(c);
    }

    // 后台搜索走快照路径，必须与同步扫描结果完全一致。
    let snapshot = super::grid_search_snapshot(&term);
    assert_eq!(snapshot.lines.len(), term.grid().total_lines());
    let via_snapshot = super::search_matches_in_snapshot(&snapshot, "HELLO");
    let via_grid = super::search_matches_in_grid(&term, "HELLO");
    assert_eq!(via_snapshot, via_grid, "快照路径与同步路径必须一致");
    assert_eq!(via_snapshot[0].start, AlacPoint::new(Line(0), Column(0)));

    // 继续输出 3 行：旧内容整体上移，grid 绝对坐标随之漂移。
    // 这正是命中集必须跟随内容代次重算的原因——沿用旧坐标会高亮到错行。
    for _ in 0..3 {
        term.goto(3, 0);
        term.linefeed();
    }
    let shifted = super::search_matches_in_grid(&term, "hello");
    assert_eq!(shifted.len(), 1);
    assert_eq!(
        shifted[0].start.line,
        Line(-3),
        "重算后应指向内容当前所在行"
    );
    assert_ne!(shifted[0].start.line, via_snapshot[0].start.line);
}

#[test]
fn scroll_center_clamps_offset_to_history() {
    // 视口 10 行、scrollback 100 行：
    // - 屏内行 Line(0)：居中需要 offset = 5 - 0 = 5（屏顶行落在视口第 5 行）
    assert_eq!(
        super::scroll_offset_to_center(10, 100, alacritty_terminal::index::Line(0)),
        5
    );
    // - scrollback 行 Line(-50)：offset = 5 + 50 = 55
    assert_eq!(
        super::scroll_offset_to_center(10, 100, alacritty_terminal::index::Line(-50)),
        55
    );
    // - 无 scrollback 时屏内行也居不了中：clamp 到 0（正常视图）
    assert_eq!(
        super::scroll_offset_to_center(10, 0, alacritty_terminal::index::Line(0)),
        0
    );
    // - 越过历史的行（无 scrollback 时）：clamp 到 history=0
    assert_eq!(
        super::scroll_offset_to_center(10, 0, alacritty_terminal::index::Line(-50)),
        0
    );
    // - 零行视口（防御）：0
    assert_eq!(
        super::scroll_offset_to_center(0, 100, alacritty_terminal::index::Line(-50)),
        0
    );
}

#[test]
fn parses_osc_notification_forms() {
    // iTerm2 OSC 9;notify;Title;Body
    let (title, body) =
        Terminal::parse_notification_osc("9;notify;构建失败;请检查日志".as_bytes()).unwrap();
    assert_eq!(title, "构建失败");
    assert_eq!(body, "请检查日志");
    // urxvt OSC 777;notify;Title;Body
    let (title, body) = Terminal::parse_notification_osc(b"777;notify;Deploy;done").unwrap();
    assert_eq!(title, "Deploy");
    assert_eq!(body, "done");
    // 简化 OSC 9;message：全文作标题，body 为空
    let (title, body) = Terminal::parse_notification_osc(b"9;hello world").unwrap();
    assert_eq!(title, "hello world");
    assert_eq!(body, "");
    // OSC 9;4 进度上报（ConEmu）不是通知
    assert!(Terminal::parse_notification_osc(b"9;4;50").is_none());
    assert!(Terminal::parse_notification_osc(b"9;4;3;50").is_none());
    // 无效形态
    assert!(Terminal::parse_notification_osc(b"9;").is_none());
    assert!(Terminal::parse_notification_osc(b"8;").is_none());
}

#[test]
fn click_count_normalizes_in_cycles_of_three() {
    // macOS 的 clickCount 随连续点击无限递增：1/2/3 击后第 4 击
    // 应回到字符选择，而不是落入未定义分支。
    assert_eq!(Terminal::normalized_click_count(1), 1);
    assert_eq!(Terminal::normalized_click_count(2), 2);
    assert_eq!(Terminal::normalized_click_count(3), 3);
    assert_eq!(Terminal::normalized_click_count(4), 1);
    assert_eq!(Terminal::normalized_click_count(5), 2);
    assert_eq!(Terminal::normalized_click_count(6), 3);
    assert_eq!(Terminal::normalized_click_count(7), 1);
    // 异常输入退化到单击。
    assert_eq!(Terminal::normalized_click_count(0), 1);
}

#[test]
fn select_all_covers_scrollback_to_bottom() {
    // 2 行屏幕，写入额外换行制造 scrollback 历史。
    let mut term = mock_term("one\ntwo");
    for _ in 0..3 {
        term.input('\n');
    }

    let selection = super::build_select_all_selection(&term);
    let range = selection
        .to_range(&term)
        .expect("select-all selection should not be empty");

    use alacritty_terminal::grid::Dimensions;
    assert_eq!(
        range.start.line,
        term.topmost_line(),
        "应从 scrollback 顶部开始"
    );
    assert_eq!(range.start.column, alacritty_terminal::index::Column(0));
    assert_eq!(
        range.end.line,
        term.bottommost_line(),
        "应覆盖到屏幕底行（而不仅是第一行）"
    );
    assert_eq!(range.end.column, term.last_column());
}

#[test]
fn select_all_without_scrollback_covers_screen() {
    let term = mock_term("abc\ndef");
    let selection = super::build_select_all_selection(&term);
    let range = selection.to_range(&term).expect("range should exist");

    use alacritty_terminal::grid::Dimensions;
    assert_eq!(range.start.line, term.topmost_line());
    assert_eq!(range.end.line, term.bottommost_line());
}

#[test]
fn parses_file_scheme_osc7_cwd() {
    assert_eq!(
        Terminal::parse_osc7_working_directory_uri(
            "file://remote-host/home/alice/project",
            false
        ),
        Some("/home/alice/project".to_string())
    );
}

#[test]
fn parses_kitty_shell_cwd_scheme() {
    assert_eq!(
        Terminal::parse_osc7_working_directory_uri(
            "kitty-shell-cwd://remote-host/tmp/build",
            false
        ),
        Some("/tmp/build".to_string())
    );
}

#[test]
fn decodes_percent_encoded_path_segments() {
    assert_eq!(
        Terminal::parse_osc7_working_directory_uri(
            "file://remote-host/Users/alice/My%20Project/%E4%B8%AD%E6%96%87",
            false
        ),
        Some("/Users/alice/My Project/中文".to_string())
    );
}

#[test]
fn rejects_relative_osc7_paths() {
    assert_eq!(
        Terminal::parse_osc7_working_directory_uri("file://remote-host/../relative", false),
        Some("/../relative".to_string())
    );
    assert_eq!(
        Terminal::parse_osc7_working_directory_uri("relative/path", false),
        None
    );
}

#[test]
fn local_context_requires_local_host() {
    assert_eq!(
        Terminal::parse_osc7_working_directory_uri(
            "file://definitely-not-this-machine.local/tmp",
            true
        ),
        None
    );
}

#[test]
fn parses_remote_working_directory_osc_variants() {
    assert_eq!(
        Terminal::parse_working_directory_osc(b"7;file://host/home/alice", false),
        Some("/home/alice".to_string())
    );
    assert_eq!(
        Terminal::parse_working_directory_osc(b"1337;CurrentDir=/var/www", false),
        Some("/var/www".to_string())
    );
    assert_eq!(
        Terminal::parse_working_directory_osc(b"633;P;Cwd=/opt/app", false),
        Some("/opt/app".to_string())
    );
}

/// 挂接式终端（远端 core / 守护进程）的前台程序也必须参与关闭确认。
///
/// 回归价值：这类终端**没有** master fd、也没有子进程 pid，原先
/// `needs_close_confirmation` 落进本地分支后三项判据全部为假，于是关闭
/// 一个正在远端跑 `claude` / `nvim` 的面板时**静默**杀掉进程，连确认框
/// 都不弹。唯一可用的信号是守护进程经 `Kind::Meta` 推来的前台进程名。
#[gpui::test]
fn attached_terminals_confirm_close_while_a_program_is_in_front(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| {
        let mut t = Terminal::create_error_terminal();
        t.terminal_type = TerminalType::Attached {
            address: "lingsi-ubuntu/t7".into(),
        };
        t
    });

    terminal.update(cx, |t, _cx| {
        // 守护进程还没报：按"没有需要保护的程序"处理，别弹框。
        assert!(
            !t.needs_close_confirmation(),
            "还没有前台程序信息时不该弹确认框"
        );

        // 守护进程报来 nvim 在前台 → 必须确认。
        t.remote_process_name = Some("nvim".into());
        assert!(
            t.needs_close_confirmation(),
            "远端在跑 nvim，关闭面板必须确认，不能静默杀掉"
        );

        // 回到 shell（守护进程报 None）→ 不再确认。
        t.remote_process_name = None;
        assert!(!t.needs_close_confirmation(), "回到 shell 后直接关闭即可");
    });
}

/// 回归：本地持久终端（PTY 在守护进程里，本进程视为 `Attached`）空闲时
/// 关闭不得弹确认框。
///
/// 根因是壳集成 `precmd` 每个提示符都会发 `OSC 1337;Proc=zsh`；它表示
/// 「回到 shell」，但过去被原样存进 `remote_process_name`，于是
/// `attached_has_foreground_program` 把 shell 名当成前台程序，导致关闭
/// 没有运行任何命令的本地终端也弹确认框。
#[gpui::test]
fn attached_shell_prompt_does_not_require_close_confirmation(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| {
        let mut t = Terminal::create_error_terminal();
        t.terminal_type = TerminalType::Attached {
            address: "local/t1".into(),
        };
        t.shell_program = Some("/bin/zsh".into());
        t
    });

    terminal.update(cx, |t, cx| {
        // 壳集成回到提示符上报 shell 自己：不应当成前台程序。
        t.handle_pty_data(b"\x1b]1337;Proc=zsh\x07", false, cx);
        assert_eq!(
            t.remote_process_name(),
            None,
            "shell 名必须归一化为无前台程序"
        );
        assert!(
            !t.needs_close_confirmation(),
            "本地持久终端空闲时关闭不应弹确认框"
        );

        // 真正运行前台程序时必须确认。
        t.handle_pty_data(b"\x1b]1337;Proc=nvim\x07", false, cx);
        assert_eq!(t.remote_process_name(), Some("nvim"));
        assert!(
            t.needs_close_confirmation(),
            "前台跑着 nvim 时关闭必须确认，不能静默杀掉"
        );

        // 程序退出回到 shell：立刻恢复为无需确认，无需等待下一拍 Meta。
        t.handle_pty_data(b"\x1b]1337;Proc=zsh\x07", false, cx);
        assert!(
            !t.needs_close_confirmation(),
            "回到 shell 后应立刻恢复为无需确认"
        );
    });
}

// ===== 输入区锚点（空行判定）测试 =====

/// 构造无 PTY 的终端，并伪装成"就绪的远程 shell"，
/// 使 `is_shell_in_foreground` 走 `remote_shell_ready` 分支返回 true。
fn anchor_test_terminal() -> Terminal {
    let mut t = Terminal::create_error_terminal();
    t.terminal_type = TerminalType::Remote {
        host: "test".into(),
        username: "user".into(),
        port: 22,
    };
    t.remote_shell_ready = true;
    t
}

/// 远程集成 shell 的提示符数据在同一 chunk 内：
/// 133;A + 提示符文本 + 133;B + 用户输入回显。
/// 锚点必须落在提示符文本之后、回显之前（验证分段喂入）。
#[gpui::test]
fn osc133_b_anchor_reflects_preceding_prompt_text(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        t.handle_pty_data(b"\x1b]133;A\x1b\\$ \x1b]133;B\x1b\\abc", false, cx);
        let anchor = t.input_area_start.expect("133;B 应捕获锚点");
        let cursor = t.current_cursor_point();
        assert_eq!(anchor.column.0, 2, "锚点应在 '$ ' 之后（列 2）");
        assert_eq!(cursor.column.0, 5, "回显 'abc' 后光标应在列 5");
        assert_eq!(anchor.line, cursor.line);
    });
}

/// 回归：新建的本地终端必须持有输入通道（`local_sender`），否则用户打的
/// 每个字符都被 `Terminal::write` 静默丢弃。
///
/// 症状极具迷惑性：终端能打开、提示符照常出现（输出侧正常，因为解析
/// PTY 字节的读线程在跑），但**打不进任何字**。
///
/// 历史上这是平台接线漏了一条的 bug：unix 走 `local_sender`、windows 走
/// alacritty `EventLoop` 的 `sender`，而 `EventLoop::spawn` 会消费 self，
/// channel 必须在 spawn **之前**取走。现在两条平台统一走 `LocalReader`，
/// 这条不变量照着钉：本地终端必有 `local_sender`。
#[gpui::test]
fn local_terminal_keeps_an_input_channel(cx: &mut TestAppContext) {
    let terminal = cx.update(|cx| Terminal::new(cx, None));
    terminal.update(cx, |t, _| {
        assert!(
            t.local_sender.is_some(),
            "本地终端必须持有 LocalReader 的 sender，否则输入被静默丢弃"
        );
    });
    // 显式 drop：LocalReader 会 join gather/parse，确保线程在 GPUI 测试
    // 调度器检查前退出；否则 parser 线程退出时 drop listener 唤醒 UI
    // 任务，会被 `#[gpui::test]` 判成「非确定性线程活动」。
    drop(terminal);
}

/// 计时器的等待时间必须按「离待办还有多久」算。
///
/// 以前写成 `elapsed - deadline`：到期前恒为 0，agent 干活时每 250ms 醒
/// 一次，最长持续 30 分钟——正是文档里承诺「分钟级」的反面。
#[test]
fn agent_timer_delay_counts_down_to_the_deadline() {
    use crate::agent::{AgentSessionState, AgentStatus};
    use std::time::Instant;

    let min = Duration::from_millis(250);
    let mut term = Terminal::create_error_terminal();

    // 打断宽限窗：1 秒后结算，醒来必须在这一秒之内。
    term.agent_interrupt_pending = Some(Instant::now());
    let delay = term.agent_timer_delay(min);
    assert!(
        delay <= super::AGENT_INTERRUPT_SETTLE && delay >= min,
        "打断宽限窗的等待时间不对：{delay:?}"
    );

    // 静默过期：离到期还有 2 秒 → 一半时间醒来。
    term.agent_interrupt_pending = None;
    term.agent_session = Some(AgentSessionState {
        status: AgentStatus::Working,
        ..Default::default()
    });
    term.agent_last_event =
        Some(Instant::now() - (super::AGENT_STALE_AFTER - Duration::from_secs(2)));
    let delay = term.agent_timer_delay(min);
    assert!(
        delay <= Duration::from_secs(2) && delay >= min,
        "静默过期的等待时间不对：{delay:?}"
    );

    // 刚收到事件：离到期还早，不该被 250ms 的下限拖着空转。
    term.agent_last_event = Some(Instant::now());
    let delay = term.agent_timer_delay(min);
    assert!(
        delay > Duration::from_secs(60),
        "回合刚开始时不该频繁醒来：{delay:?}"
    );
}

/// 输出停下后，计时器必须排在输出窗口末尾醒来。
///
/// 否则「不再输出」要等到下一个 hook 事件或 30 分钟的静默兜底才被看见，
/// tab 的扫光就会在 agent 安静下来以后继续转几十分钟。
#[test]
fn agent_timer_wakes_at_the_end_of_the_output_window() {
    use crate::agent::{AgentSessionState, AgentStatus};
    use std::time::Instant;

    let min = Duration::from_millis(250);
    let mut term = Terminal::create_error_terminal();
    term.agent_session = Some(AgentSessionState {
        status: AgentStatus::Working,
        ..Default::default()
    });
    term.agent_last_event = Some(Instant::now());

    // 刚有输出：窗口还剩 ~800ms，计时器必须在窗口末尾醒来。
    term.last_output_at = Some(Instant::now());
    assert!(
        term.output_streaming(super::AGENT_STREAM_WINDOW),
        "刚写入的终端必须算「正在输出」"
    );
    let delay = term.agent_timer_delay(min);
    assert!(
        delay <= super::AGENT_STREAM_WINDOW && delay >= Duration::from_millis(700),
        "输出窗口的唤醒点不对：{delay:?}"
    );

    // 窗口已过：不再算正在输出，计时器回到长时间的静默等待。
    term.last_output_at = Some(Instant::now() - super::AGENT_STREAM_WINDOW * 2);
    assert!(
        !term.output_streaming(super::AGENT_STREAM_WINDOW),
        "超过窗口仍算「正在输出」，扫光会停不下来"
    );
    let delay = term.agent_timer_delay(min);
    assert!(
        delay > Duration::from_secs(60),
        "输出已停时不该频繁醒来：{delay:?}"
    );
}

/// OSC 终止符落在下一个 chunk 时应被拼接重扫，而不是永久丢失。
#[gpui::test]
fn osc133_b_split_across_chunks_is_reassembled(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        t.handle_pty_data(b"$ \x1b]133", false, cx);
        assert!(t.input_area_start.is_none(), "不完整 OSC 不应误判");
        t.handle_pty_data(b";B\x1b\\", false, cx);
        let anchor = t.input_area_start.expect("跨 chunk 的 133;B 也应被捕获");
        assert_eq!(anchor.column.0, 2);
        assert!(t.pending_osc.is_empty(), "处理后残尾应清空");
    });
}

/// 无终止符的超长 ESC ] 输出不应无限累积在 pending 缓冲中。
#[gpui::test]
fn oversized_unterminated_osc_does_not_accumulate(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    let mut data = vec![0x1b, b']'];
    data.extend(std::iter::repeat_n(b'x', 9 * 1024));
    terminal.update(cx, |t, cx| {
        t.handle_pty_data(&data, false, cx);
        assert!(t.pending_osc.is_empty());
    });
}

/// 端到端：windows 本地终端里写入的字节必须真的到达子进程。
///
/// `local_terminal_keeps_an_input_channel` 只钉住「有通道」这个不变量；
/// 这条钉住「按键确实穿过 conpty 到了对端」。做法是让子进程自己把读到的
/// 那一行落盘（`set /p` 读一行 → 重定向到文件），再等文件出现——
/// 不依赖渲染层的单元格内容，因此不受排版/光标动画影响。
#[cfg(windows)]
#[gpui::test]
fn windows_local_terminal_delivers_typed_bytes_to_the_child(cx: &mut TestAppContext) {
    let out = std::env::temp_dir().join(format!(
        "deepterm-e2e-input-{}-{}.txt",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let _ = std::fs::remove_file(&out);
    // `!VAR!` + `/v:on`（延迟展开）：`%VAR%` 会在整行解析期就展开，
    // 那时 `set /p` 还没跑，读到的永远是空串。
    let script = format!(
        "set /p DEEPTERM_PROBE=&& echo !DEEPTERM_PROBE!>\"{}\"",
        out.display()
    );

    let terminal = cx.update(|cx| {
        Terminal::new_with_command(
            cx,
            None,
            "cmd.exe",
            &["/v:on".to_string(), "/c".to_string(), script],
        )
    });
    terminal.update(cx, |t, _| t.write(b"deepterm-e2e-ok\r\n"));

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut written = None;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        if let Ok(text) = std::fs::read_to_string(&out) {
            if !text.trim().is_empty() {
                written = Some(text);
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&out);
    assert_eq!(
        written.as_deref().map(str::trim),
        Some("deepterm-e2e-ok"),
        "写入终端的字节必须到达子进程（cmd.exe 未读到该行）"
    );
}

// ===== 本地路径 OSC 拦截测试 =====
//
// 与上面几条的分工：那些走 `handle_pty_data`（远程/UI 线程内的就地判定），
// 这些走 `handle_local_osc`（读线程旁路通知后由 UI 线程判定，本地路径）。
// 两条路径的处理函数相同，差异只在入口与 `require_local_osc7_host`。
// 不摘除 `LocalNotice` 的构造：读线程通知这一跳正是被测对象。

/// 本地路径的 OSC 133;B 必须被消费并设置输入区锚点。
///
/// 这条锁住的是"读线程旁路通知 → LocalNotice::Osc → UI 线程判定"整条链：
/// 修补前本地 shell 的提示符标记全部石沉大海（vte 没有 133 分支）。
#[gpui::test]
fn local_osc133_b_sets_input_area_anchor(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        t.advance_vte(b"$ ");
        // 读线程在序列位置取样的光标是 (0,2)；UI 线程必须采信它，
        // 而不是现读 `Term`（那时同 chunk 的后续字节已解析完）。
        t.handle_local_notice(
            LocalNotice::Osc {
                content: b"133;B".to_vec(),
                cursor: (0, 2),
            },
            cx,
        );
        let anchor = t.input_area_start.expect("本地 133;B 应被消费并捕获锚点");
        assert_eq!(anchor.column.0, 2, "锚点应取自通知里的序列时刻光标");
    });
}

/// 回归护栏：`133;B` 之后的输入回显**不得**污染锚点。
///
/// 这是"本地路径空行判定"最容易错的形态：读线程把整个 chunk 解析完后才
/// 发通知，若 UI 线程现读 `Term` 的光标，拿到的是行尾（回显之后）而不是
/// 锚点，`input_line_blank` 就会把有内容的行误判为空行——`/` 前缀会被
/// 错误拦截成内建命令。
#[gpui::test]
fn local_osc133_b_anchor_ignores_trailing_echo(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        // 模拟读线程：`$ ` + 锚点 + 用户输入 `abc` 全部已解析进 term。
        t.advance_vte(b"$ \x1b]133;B\x07abc");
        // 通知稍后才到，带的是序列时刻的光标 (0,2)。
        t.handle_local_notice(
            LocalNotice::Osc {
                content: b"133;B".to_vec(),
                cursor: (0, 2),
            },
            cx,
        );

        assert_eq!(
            t.input_area_start.map(|p| p.column.0),
            Some(2),
            "锚点必须是提示符末尾，不能被后续回显推到行尾"
        );
        assert!(!t.input_line_blank(), "行内已有 'abc'，不该被判定为空行");
    });
}

/// 本地路径的 OSC 777 通知应被消费。
///
/// 断言方式说明：`Event::NotificationReceived` 的订阅需要 `Entity`
/// 回调机制，在 `TestAppContext` 里写起来脆；这里退一步验证"消费判定
/// 本身"——它决定应用层是否派发通知。通知事件的派发是既有代码，
/// 远程路径的同类测试已覆盖。
#[gpui::test]
fn local_osc_notification_is_consumed(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        let consumed = t.try_handle_osc_sequence(cx, b"777;notify;Build;done", true, None);
        assert!(consumed, "本地 OSC 777 通知应由应用层消费");
    });
}

/// Kitty clipboard 的写入事务经 OSC 5522 提交后，系统剪贴板必须更新。
#[gpui::test]
fn kitty_clipboard_write_updates_system_clipboard(cx: &mut TestAppContext) {
    use crate::terminal::kitty::command::encode_base64;

    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        let mime = encode_base64(b"text/plain");
        let payload = encode_base64(b"hello kitty");
        let write = format!("5522;type=write:mime={mime};{payload}");
        assert!(t.try_handle_osc_sequence(cx, write.as_bytes(), true, None));
        assert!(t.try_handle_osc_sequence(cx, b"5522;type=wdata;", true, None));
    });
    let text = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("剪贴板应有文本");
    assert_eq!(text, "hello kitty");
}

/// 应用层不认识的 OSC（调色板、标题、超链接…）必须被判为"未消费"。
///
/// 这条守住两条管线的分工：这类序列由 **vte** 处理，而扫描器已把它们按
/// 原位置喂进 vte（见 `scanner::KittyGraphicsScanner::scan`）。若这里误判
/// 成"消费"，应用层就会以为自己处理过了——虽然字节仍在流里，但语义上
/// 把 vte 的职责划到了应用层，后续任何"消费了就不喂"的改动都会让超链接
/// 与调色板静默失效。
///
/// 用 OSC 4（调色板）做探针：vte 认它，应用层不认，两边界限清晰。
#[gpui::test]
fn unclaimed_local_osc_is_left_to_vte(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        assert!(
            !t.try_handle_osc_sequence(cx, b"4;1;#123456", true, None),
            "OSC 4（调色板）不应由应用层消费，它归 vte 处理"
        );
        // 同理：OSC 8（超链接）是 vte 的职责，应用层不得认领。
        assert!(
            !t.try_handle_osc_sequence(cx, b"8;;https://example.com", true, None),
            "OSC 8（超链接）不应由应用层消费，它归 vte 处理"
        );
    });
}

// ===== 阶段 3：agent 状态测试 =====
//
// 这些测试集中的不变式：
// - agent 事件走 OSC 777 与桌面通知**共用**的信道，但绝不能被当成通知；
// - 状态只由 hook 事件驱动，进程检测只管"是哪个 agent"；
// - 只有真正变化才发 `AgentChanged`。

/// 判定一条 OSC 应落到哪条路由。
///
/// 把 `try_handle_osc_sequence` 顶部的两个分支抽成纯函数穷举测试，比订阅
/// 式断言稳（订阅需要 `Entity` 回调机制，`TestAppContext` 里写起来脆）。
/// 返回 `(是否会被 agent 路由拿走, 是否会产生桌面通知)`。
///
/// 注意第二个分量不是"`parse_notification_osc` 能解析"——那只说明格式像通知。
/// **真正会不会弹通知取决于顺序**：agent 判定在前，一旦被它拿走，
/// `parse_notification_osc` 在 `try_handle_osc_sequence` 里根本不会被调用。
/// 所以这里显式表达顺序（与实现同构），否则测试无法暴露排序写反。
#[cfg(test)]
fn route_osc(content: &[u8]) -> (bool, bool) {
    if crate::agent::parse_agent_event(content).is_some() {
        return (true, false);
    }
    (false, Terminal::parse_notification_osc(content).is_some())
}

/// agent sentinel 与三种真实通知/无关序列的路由互不串台。
///
/// 关键是第一行：sentinel 必须**只**命中 agent，绝不能同时被判成通知
/// ——否则每报一次 hook 事件用户就多收一条垃圾桌面通知。
#[test]
fn agent_sentinel_does_not_route_to_notification() {
    assert_eq!(
        route_osc(b"777;notify;deepterm://cli-agent;{\"event\":\"stop\"}"),
        (true, false),
        "sentinel 负载应只走 agent 路由"
    );
    assert_eq!(
        route_osc(b"777;notify;Build;done"),
        (false, true),
        "普通 777 通知不受影响"
    );
    assert_eq!(route_osc(b"9;hello"), (false, true), "OSC 9 通知不受影响");
    assert_eq!(
        route_osc(b"4;1;#123456"),
        (false, false),
        "调色板既非 agent 也非通知，应透传"
    );
}

/// 一条 title 恰为字面量 `deepterm://cli-agent` 的**真实**通知必须送达。
///
/// 这条钉住"为什么不需要 tty7 那句显式 sentinel 检查"：tty7 是回查解析出的
/// title 来排除 sentinel，因此会把这种命名撞车的真实通知静默吞掉。deepterm 的
/// `parse_agent_event` 要求完整前缀 `777;notify;deepterm://cli-agent;`（带分号
/// 与 JSON），title 只有 sentinel 且 body 不是 JSON 时它返回 `None`，于是正确
/// 落入通知路由。若有人为了"对齐 tty7"补回检查，这条会失败。
#[test]
fn user_notification_titled_like_sentinel_still_delivered() {
    assert_eq!(
        route_osc(b"777;notify;deepterm://cli-agent;hello world"),
        (false, true),
        "title 撞车的真实通知不应被 agent 路由吞掉"
    );
}

/// 远程路径：sentinel 经 `try_handle_osc_sequence` 后建立 session，
/// 且**不**产生 `NotificationReceived`。
#[gpui::test]
fn remote_agent_sentinel_builds_session_without_notification(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    let events = Arc::new(Mutex::new(Vec::<crate::terminal::Event>::new()));
    let sink = events.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&terminal, move |_, ev: &crate::terminal::Event, _| {
            sink.lock().unwrap().push(ev.clone());
        })
    });

    let payload =
        br#"777;notify;deepterm://cli-agent;{"v":1,"agent":"claude","event":"prompt-submit","session_id":"s-1"}"#;
    terminal.update(cx, |t, cx| {
        assert!(
            t.try_handle_osc_sequence(cx, payload, false, None),
            "远程 sentinel 应被消费"
        );
        let session = t.agent_session().expect("hook 事件应建立 session");
        assert_eq!(session.status, crate::agent::AgentStatus::Working);
        assert_eq!(session.session_id.as_deref(), Some("s-1"));
        assert_eq!(t.foreground_agent(), Some(crate::agent::CLIAgent::Claude));
    });

    // 关键：绝不能弹出一条虚假桌面通知（订阅回调在 update 返回后才跑）。
    let seen = events.lock().unwrap();
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, crate::terminal::Event::NotificationReceived { .. })),
        "sentinel 不得被当成桌面通知，实际事件 {seen:?}"
    );
    assert!(
        seen.contains(&crate::terminal::Event::AgentChanged),
        "应发出 AgentChanged，实际事件 {seen:?}"
    );
}

/// 本地路径：同一负载经 `handle_local_notice(LocalNotice::Osc(..))`。
///
/// 这条专门锁住 `handle_local_notice` 里 agent 判定**先于** `handle_local_osc`
/// 的排序——写反的话事件会落进 `parse_notification_osc`，session 建不起来。
#[gpui::test]
fn local_agent_sentinel_builds_session_without_notification(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    let events = Arc::new(Mutex::new(Vec::<crate::terminal::Event>::new()));
    let sink = events.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&terminal, move |_, ev: &crate::terminal::Event, _| {
            sink.lock().unwrap().push(ev.clone());
        })
    });

    let payload =
        br#"777;notify;deepterm://cli-agent;{"v":1,"agent":"claude","event":"prompt-submit","session_id":"s-2"}"#;
    terminal.update(cx, |t, cx| {
        t.handle_local_notice(
            LocalNotice::Osc {
                content: payload.to_vec(),
                cursor: (0, 0),
            },
            cx,
        );
        let session = t
            .agent_session()
            .expect("本地 sentinel 应建立 session（排序写反就会失败）");
        assert_eq!(session.status, crate::agent::AgentStatus::Working);
        assert_eq!(t.foreground_agent(), Some(crate::agent::CLIAgent::Claude));
    });

    let seen = events.lock().unwrap();
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, crate::terminal::Event::NotificationReceived { .. })),
        "本地 sentinel 不得被当成桌面通知，实际事件 {seen:?}"
    );
}

/// 本地路径的普通通知仍然照常派发，别被 agent 判定顺手吃掉。
///
/// 这条是上一条的对照：agent 判定只该拿走 sentinel，其余一切照旧。
#[gpui::test]
fn local_plain_notification_still_delivered(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    let events = Arc::new(Mutex::new(Vec::<crate::terminal::Event>::new()));
    let sink = events.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&terminal, move |_, ev: &crate::terminal::Event, _| {
            sink.lock().unwrap().push(ev.clone());
        })
    });

    terminal.update(cx, |t, cx| {
        t.handle_local_notice(
            LocalNotice::Osc {
                content: b"777;notify;Build;done".to_vec(),
                cursor: (0, 0),
            },
            cx,
        );
        assert!(
            t.agent_session().is_none(),
            "普通通知不应建出 agent session"
        );
        assert!(t.foreground_agent().is_none());
    });

    let seen = events.lock().unwrap();
    assert!(
        seen.iter().any(|e| matches!(
            e,
            crate::terminal::Event::NotificationReceived { title, body }
                if title == "Build" && body == "done"
        )),
        "普通 777 通知必须照常派发，实际事件 {seen:?}"
    );
}

/// 远程路径的普通通知也应照常派发（对照上一条的远程版本）。
#[gpui::test]
fn remote_plain_notification_still_delivered(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    let events = Arc::new(Mutex::new(Vec::<crate::terminal::Event>::new()));
    let sink = events.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&terminal, move |_, ev: &crate::terminal::Event, _| {
            sink.lock().unwrap().push(ev.clone());
        })
    });

    terminal.update(cx, |t, cx| {
        assert!(t.try_handle_osc_sequence(cx, b"777;notify;Build;done", false, None));
        assert!(t.agent_session().is_none());
    });

    let seen = events.lock().unwrap();
    assert!(
        seen.iter().any(|e| matches!(
            e,
            crate::terminal::Event::NotificationReceived { title, body }
                if title == "Build" && body == "done"
        )),
        "远程普通 777 通知必须照常派发，实际事件 {seen:?}"
    );
}

/// hook 声明的 agent 在进程检测失败时兜底，但**不覆盖**已检测出的身份。
///
/// 检测结果来自真实进程 argv，比事件里的自称可靠：包装器脚本可能报错、也可能
/// 一个 pane 里套了两层 agent，都不该让身份来回翻。
#[gpui::test]
fn hook_agent_fills_in_only_when_detection_failed(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        let ev = |agent: Option<crate::agent::CLIAgent>, kind| crate::agent::AgentEvent {
            agent,
            kind,
            session_id: None,
            message: None,
            cwd: None,
            prompt: None,
        };

        assert!(t.foreground_agent().is_none());
        t.apply_agent_events(
            &[ev(
                Some(crate::agent::CLIAgent::Claude),
                crate::agent::AgentEventKind::SessionStart,
            )],
            cx,
        );
        assert_eq!(
            t.foreground_agent(),
            Some(crate::agent::CLIAgent::Claude),
            "检测失败时应采信 hook 声明的 agent"
        );

        // 再来一个自称别的 agent 的事件：身份必须保持不变。
        t.apply_agent_events(
            &[ev(
                Some(crate::agent::CLIAgent::Aider),
                crate::agent::AgentEventKind::Notification,
            )],
            cx,
        );
        assert_eq!(
            t.foreground_agent(),
            Some(crate::agent::CLIAgent::Claude),
            "已确定的身份不应被后续事件覆盖"
        );
    });
}

/// 门控：没有任何 agent 声明的事件不得凭空建出孤儿 session。
///
/// 场景是"杂散 sentinel 输出"——比如用户 `cat` 了一个含 hook 日志的文件。
/// 建出 session 会让界面显示状态点却没有品牌图标。
#[gpui::test]
fn agentless_event_does_not_create_orphan_session(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        t.apply_agent_events(
            &[crate::agent::AgentEvent {
                agent: None,
                kind: crate::agent::AgentEventKind::Stop,
                session_id: None,
                message: None,
                cwd: None,
                prompt: None,
            }],
            cx,
        );
        assert!(t.agent_session().is_none(), "无 agent 不应建 session");
        assert!(t.foreground_agent().is_none());
    });
}

/// `AgentChanged` 只在真正变化时发一次。
///
/// 检测按 TTL 周期跑、hook 事件也可能重复投递，若每次都 emit 会让订阅方
/// 无谓重绘。
///
/// 注意 gpui 的派发时机：`cx.emit` 的订阅回调在**发射方 `update` 闭包返回之后**
/// 才跑。所以断言必须放在闭包外——在闭包内断言 `emissions` 恒为 0（这不是本实现
/// 的缺陷，是 `Context` 借用期的语义）。曾经在闭包内断言，白白排查了很久。
#[gpui::test]
fn agent_changed_emitted_only_on_real_change(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    let emissions = Arc::new(Mutex::new(Vec::<crate::terminal::Event>::new()));
    let sink = emissions.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&terminal, move |_, ev: &crate::terminal::Event, _| {
            sink.lock().unwrap().push(ev.clone());
        })
    });
    assert_eq!(emissions.lock().unwrap().len(), 0, "订阅应已挂上（无事件）");

    let session_start = || crate::agent::AgentEvent {
        agent: Some(crate::agent::CLIAgent::Claude),
        kind: crate::agent::AgentEventKind::SessionStart,
        session_id: None,
        message: None,
        cwd: None,
        prompt: None,
    };

    // 第一次：建立 session，必须发一次。
    terminal.update(cx, |t, cx| t.apply_agent_events(&[session_start()], cx));
    assert_eq!(
        emissions.lock().unwrap().len(),
        1,
        "第一次事件就该发 AgentChanged"
    );

    // 第二次：同一事件，session 前后全等，不该再发。
    terminal.update(cx, |t, cx| t.apply_agent_events(&[session_start()], cx));
    assert_eq!(
        emissions.lock().unwrap().len(),
        1,
        "重复的同一事件只应发一次"
    );

    // 第三次：状态从 Idle 变 Done，要发。
    terminal.update(cx, |t, cx| {
        t.apply_agent_events(
            &[crate::agent::AgentEvent {
                agent: Some(crate::agent::CLIAgent::Claude),
                kind: crate::agent::AgentEventKind::Stop,
                session_id: None,
                message: None,
                cwd: None,
                prompt: None,
            }],
            cx,
        )
    });
    assert_eq!(emissions.lock().unwrap().len(), 2, "状态真的变了要再发一次");
}

/// **仅身份变化**（session 全等）也必须发 `AgentChanged`。
///
/// 这是最容易踩的坑：tty7 的片段末尾只判 `agent_session != before`。
/// 这里构造 session_id 已设、status 已是 Idle 的情形——此时再来一条
/// `SessionStart`（同样把 status 设成 Idle、带同一个 session_id）会让 session
/// 前后逐字段相等，但它顺带把 `foreground_agent` 从 `None` 兜底成 `Some(Claude)`。
/// 界面必须收到事件才显示得出图标，只判 session 的实现会静默丢掉。
#[gpui::test]
fn agent_changed_emitted_for_identity_only_change(cx: &mut TestAppContext) {
    use crate::agent::{AgentEvent, AgentEventKind, AgentSessionState, AgentStatus, CLIAgent};

    let terminal = cx.new(|_| anchor_test_terminal());
    let emissions = Arc::new(Mutex::new(0usize));
    let sink = emissions.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&terminal, move |_, ev: &crate::terminal::Event, _| {
            if *ev == crate::terminal::Event::AgentChanged {
                *sink.lock().unwrap() += 1;
            }
        })
    });

    // 起点：身份已确定（模拟进程检测结果），session 由一条事件建立。
    terminal.update(cx, |t, cx| {
        t.foreground_agent = Some(CLIAgent::Claude);
        t.apply_agent_events(
            &[AgentEvent {
                agent: None,
                kind: AgentEventKind::SessionStart,
                session_id: Some("fixed".to_string()),
                message: None,
                cwd: None,
                prompt: None,
            }],
            cx,
        )
    });

    let expected = AgentSessionState {
        status: AgentStatus::Idle,
        session_id: Some("fixed".to_string()),
        ..Default::default()
    };
    terminal.update(cx, |t, _cx| {
        assert_eq!(
            t.agent_session(),
            Some(&expected),
            "起点 session 应为 Idle + 固定 id"
        );
    });
    let before = *emissions.lock().unwrap();

    // 关键一幕：身份被清掉（模拟检测短暂失败），再收一条事件把它兜底回
    // `Some(Claude)`。session 前后逐字段相等，只有身份变了。
    terminal.update(cx, |t, cx| {
        t.foreground_agent = None;
        t.apply_agent_events(
            &[AgentEvent {
                agent: Some(CLIAgent::Claude),
                kind: AgentEventKind::SessionStart,
                session_id: Some("fixed".to_string()),
                message: None,
                cwd: None,
                prompt: None,
            }],
            cx,
        )
    });

    terminal.update(cx, |t, _cx| {
        assert_eq!(
            t.agent_session(),
            Some(&expected),
            "前提：session 在这次事件前后必须逐字段相等（否则测的不是纯身份变更）"
        );
        assert_eq!(t.foreground_agent(), Some(CLIAgent::Claude));
    });
    assert_eq!(
        *emissions.lock().unwrap(),
        before + 1,
        "仅身份变化（session 全等）也必须发 AgentChanged"
    );
}

/// 一个回合里的几十次 `ToolComplete` **不得**各发一次 `AgentChanged`。
///
/// 这是上面那条「只在真正变化时发」最容易失守的形态：判断用的是整份
/// session 相等，只要 `ToolComplete` 里塞了任何自增字段，状态明明停在
/// `Working`，每次工具调用却都判为"变了"。订阅方（`TerminalView` → panel →
/// workspace → tab 栏）于是被每 100ms 级的工具调用拖着反复重绘、反复同步。
///
/// 曾经的 `AgentSessionState::activity` 正是这样一个字段，且没有任何渲染
/// 消费方。这条测试锁住「状态不变 ⇒ 不发事件」。
#[gpui::test]
fn tool_completions_do_not_storm_agent_changed(cx: &mut TestAppContext) {
    use crate::agent::{AgentEvent, AgentEventKind, CLIAgent};

    let terminal = cx.new(|_| anchor_test_terminal());
    let emissions = Arc::new(Mutex::new(0usize));
    let sink = emissions.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&terminal, move |_, ev: &crate::terminal::Event, _| {
            if *ev == crate::terminal::Event::AgentChanged {
                *sink.lock().unwrap() += 1;
            }
        })
    });

    let ev = |kind| AgentEvent {
        agent: Some(CLIAgent::Claude),
        kind,
        session_id: None,
        message: None,
        cwd: None,
        prompt: None,
    };

    // 起手：一个回合开始（建立 session + 进 Working）。
    terminal.update(cx, |t, cx| {
        t.apply_agent_events(&[ev(AgentEventKind::PromptSubmit)], cx)
    });
    let after_prompt = *emissions.lock().unwrap();
    assert_eq!(after_prompt, 1, "建立 session 并进 Working 应发一次");

    // 二十次工具完成：状态一直是 Working，不该再发。
    for _ in 0..20 {
        terminal.update(cx, |t, cx| {
            t.apply_agent_events(&[ev(AgentEventKind::ToolComplete)], cx)
        });
    }
    assert_eq!(
        *emissions.lock().unwrap(),
        after_prompt,
        "Working 状态下的 ToolComplete 不该再发 AgentChanged（状态没变）"
    );

    // 收尾仍然要发——别把真实变化一起静默掉。
    terminal.update(cx, |t, cx| {
        t.apply_agent_events(&[ev(AgentEventKind::Stop)], cx)
    });
    assert_eq!(
        *emissions.lock().unwrap(),
        after_prompt + 1,
        "Working → Done 是真实变化，必须发"
    );
}

/// agent 退出、shell 回到前台时清空身份与 session。
///
/// 远程的清除机制靠"检测对 shell 名返回 `None`"，所以这里直接喂壳集成在
/// 回到提示符时上报的值（`OSC 1337;Proc=zsh`，见
/// `crates/vt/assets/shell-integration/zsh/deepterm-integration:126`）。
#[gpui::test]
fn returning_to_shell_clears_agent_and_session(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        // 先进 agent。
        t.handle_pty_data(b"\x1b]1337;Proc=claude\x1b\\", false, cx);
        assert_eq!(t.foreground_agent(), Some(crate::agent::CLIAgent::Claude));
        t.apply_agent_events(
            &[crate::agent::AgentEvent {
                agent: None,
                kind: crate::agent::AgentEventKind::PromptSubmit,
                session_id: None,
                message: None,
                cwd: None,
                prompt: None,
            }],
            cx,
        );
        assert!(t.agent_session().is_some());

        // 回提示符：壳集成重新上报 shell 自己的 basename。
        t.handle_pty_data(b"\x1b]1337;Proc=zsh\x1b\\", false, cx);
        assert!(
            t.foreground_agent().is_none(),
            "回到 shell 后身份应清空，实际 {:?}",
            t.foreground_agent()
        );
        assert!(t.agent_session().is_none(), "身份清空必须一并清掉 session");
    });
}

/// 钉住上一条测试的前提：**没有任何 agent alias 与 shell 名冲突**。
///
/// 这条前提是"远程靠检测返回 `None` 来清空"能成立的**唯一**依据。若将来
/// 给某个 agent 加了 `sh`/`bash` 之类的 alias，`OSC 1337;Proc=zsh` 会被误判
/// 成 agent，回到提示符也清不掉——那时这条测试会先失败，比线上怪异行为好。
#[test]
fn no_agent_alias_collides_with_shell_names() {
    use std::collections::HashMap;
    for shell in ["zsh", "bash", "fish", "sh", "dash", "tcsh", "ksh"] {
        let argv = vec![shell.to_string()];
        assert_eq!(
            crate::agent::CLIAgent::detect_from_argv_with(&argv, &HashMap::new()),
            None,
            "shell 名 {shell:?} 不应被识别成任何 agent"
        );
    }
}

/// `set_foreground_agent` 值不变时不发事件；清空时顺带清 session。
#[gpui::test]
fn set_foreground_agent_is_idempotent(cx: &mut TestAppContext) {
    use crate::agent::{AgentEvent, AgentEventKind, CLIAgent};

    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        t.set_foreground_agent(Some(CLIAgent::Claude), cx);
        assert_eq!(t.foreground_agent(), Some(CLIAgent::Claude));
        t.apply_agent_events(
            &[AgentEvent {
                agent: None,
                kind: AgentEventKind::PromptSubmit,
                session_id: None,
                message: None,
                cwd: None,
                prompt: None,
            }],
            cx,
        );
        assert!(t.agent_session().is_some());

        // 同一个值：不得清 session（否则周期检测会把状态洗掉）。
        t.set_foreground_agent(Some(CLIAgent::Claude), cx);
        assert!(t.agent_session().is_some(), "值未变化时不应动 session");

        t.set_foreground_agent(None, cx);
        assert!(t.foreground_agent().is_none());
        assert!(t.agent_session().is_none());
    });
}

/// 守护进程报来的 meta 也必须守住「agent 清空 ⇒ session 清空」。
///
/// 回归价值：这条不变量原本由 `set_foreground_agent` 独占维护，而
/// `apply_daemon_meta` 一度直接写 `foreground_agent` / `agent_session`
/// 两个字段，把它绕开了。`compose_terminal_meta` 现在不会送出
/// `agent: None + agent_session: Some(..)`，但那是**另一个进程**的约定；
/// 一旦它变了（版本错配、mock、新增生产者），客户端会留下一个没有图标
/// 却一直亮着的状态点，而本地没有任何路径能把它消掉。
#[gpui::test]
fn daemon_meta_never_leaves_a_session_without_an_agent(cx: &mut TestAppContext) {
    use crate::agent::{AgentSessionState, CLIAgent};
    use crate::daemon::terminal::TerminalMeta;

    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        // 前提：先有一个真的在跑 agent 的状态。
        t.set_foreground_agent(Some(CLIAgent::Claude), cx);
        t.agent_session = Some(AgentSessionState::default());
        assert!(t.agent_session().is_some());

        // 不一致的快照：没有 agent，却带着回合状态。
        t.apply_daemon_meta(
            TerminalMeta {
                foreground: None,
                argv: None,
                agent: None,
                agent_session: Some(AgentSessionState::default()),
                ..Default::default()
            },
            cx,
        );

        assert!(
            t.foreground_agent().is_none(),
            "守护进程说前台是 shell，身份必须清空"
        );
        assert!(
            t.agent_session().is_none(),
            "身份清空后不能残留 session（否则状态点永不熄灭）"
        );
    });
}

/// 守护进程的 Meta 必须补上 `remote_process_name` 与 shell 名。
///
/// 回归价值（用户实测现象）：重启 GUI 后接回远端终端，**标签上不再显示
/// 正在运行的程序**，但图标是对的。两个数据源分叉了：
///
/// - 图标读 `foreground_argv`，由本函数写入 → 正确；
/// - 标签文字读 `remote_process_name`，唯一的写入点是运行期的
///   `OSC 1337;Proc=`。attach 只重放整屏快照、不回放历史 OSC，于是它
///   停在 `None`，标签只剩主机名。
///
/// 顺带守两条同源回归：
/// - 空闲时（`foreground: None`）`shell_name()` 必须有值，否则标签连
///   `host · zsh` 都拼不出来；
/// - `needs_close_confirmation` 读的也是 `remote_process_name`，缺了它
///   关闭一个正在跑 `nvim` 的远端面板不会弹确认。
#[gpui::test]
fn daemon_meta_restores_the_foreground_program_and_shell_name(cx: &mut TestAppContext) {
    use crate::daemon::terminal::TerminalMeta;

    let terminal = cx.new(|_| {
        let mut t = Terminal::create_error_terminal();
        t.terminal_type = TerminalType::Attached {
            address: "lingsi-ubuntu/t2".into(),
        };
        t
    });

    terminal.update(cx, |t, cx| {
        // 前提：刚 attach 回来，历史 OSC 没有重放。
        assert!(t.remote_process_name().is_none());
        assert!(t.shell_name().is_none());

        // 守护进程报：opencode 在前台，shell 是 zsh。
        t.apply_daemon_meta(
            TerminalMeta {
                foreground: Some("opencode".into()),
                shell: Some("zsh".into()),
                argv: Some(vec!["opencode".into()]),
                ..Default::default()
            },
            cx,
        );
        assert_eq!(
            t.remote_process_name(),
            Some("opencode"),
            "标签文字靠它：必须与图标同源，不能等下一次 OSC"
        );
        assert_eq!(t.shell_name(), Some("zsh"), "空闲时标签要能回落成 shell 名");
        assert!(
            t.needs_close_confirmation(),
            "远端在跑程序，关闭面板必须确认，不能静默杀掉"
        );

        // 回到 shell：程序名清空（有效结论），shell 名保留。
        t.apply_daemon_meta(
            TerminalMeta {
                foreground: None,
                shell: Some("zsh".into()),
                argv: None,
                ..Default::default()
            },
            cx,
        );
        assert!(
            t.remote_process_name().is_none(),
            "回到 shell 后不能残留已经退出的程序名"
        );
        assert_eq!(t.shell_name(), Some("zsh"), "shell 名不该被清掉");
        assert!(!t.needs_close_confirmation(), "回到 shell 后直接关闭即可");

        // 旧版本 core 不报 shell（`None`）：已有名字必须保留，不能被抹掉。
        t.apply_daemon_meta(
            TerminalMeta {
                foreground: None,
                shell: None,
                ..Default::default()
            },
            cx,
        );
        assert_eq!(
            t.shell_name(),
            Some("zsh"),
            "缺字段是「不知道」，不是「没有 shell」"
        );
    });
}

/// 本地 OSC 7 的 host 必须是本机才采信（`require_local_osc7_host = true`）。
///
/// 远程路径传 `false`（host 属于远端，拿本机 hostname 比对必然失败）。
/// 若本地误传 `false`，伪造的 host 会被当成合法 cwd 写进来。
#[gpui::test]
fn local_osc7_rejects_foreign_host(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        t.handle_local_notice(
            LocalNotice::Osc {
                content: b"7;file://definitely-not-this-machine.local/tmp".to_vec(),
                cursor: (0, 0),
            },
            cx,
        );
        assert!(
            t.reported_working_directory.is_none(),
            "非本机 host 的本地 OSC 7 不应被采信，实际 {:?}",
            t.reported_working_directory
        );
    });
}

/// 空行判定随回显内容变化：空 → 输入后非空 → 退格删空后恢复可触发。
/// 对应用户报告的两个症状。
#[gpui::test]
fn input_line_blank_tracks_echoed_content(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        t.handle_pty_data(b"$ \x1b]133;B\x1b\\", false, cx);
        assert!(t.input_line_blank(), "新提示符处应为空行");

        t.handle_pty_data(b"abc", false, cx);
        assert!(!t.input_line_blank(), "行内已有内容时不应触发（症状二）");

        // BS + 空格覆盖 + BS：退格删除一个字符（光标净减一）
        t.handle_pty_data(b"\x08 \x08\x08 \x08\x08 \x08", false, cx);
        assert!(t.input_line_blank(), "退格删空后应恢复可触发");
    });
}

/// Ctrl+C 后 shell 重绘提示符并重新发 133;B：空行判定恢复（症状一）。
#[gpui::test]
fn input_line_blank_recovered_after_prompt_redraw(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        t.handle_pty_data(b"$ \x1b]133;B\x1b\\abc", false, cx);
        assert!(!t.input_line_blank());

        // 光标回到提示符末尾并重发 133;B
        t.handle_pty_data(b"\r  \x1b]133;B\x1b\\", false, cx);
        assert!(t.input_line_blank());
    });
}

/// 本地路径（无 133;B）：write 捕获回显锚点，回车写入使锚点失效。
#[gpui::test]
fn write_captures_and_resets_echo_anchor(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        t.handle_pty_data(b"$ ", false, cx);
        assert!(t.input_area_start.is_none(), "无 133;B 时锚点待捕获");

        // 首次输入前捕获：锚点 = 提示符末尾（回显尚未发生）
        t.write(b"ab");
        assert_eq!(t.input_area_start.unwrap().column.0, 2);

        // 回车写入：提示符将重绘，锚点失效等待重捕
        t.write(b"\r");
        assert!(t.input_area_start.is_none());
    });
}

/// 前台程序退出后（fg 转换），旧锚点失效，首次输入重新捕获。
#[gpui::test]
fn foreground_return_recaptures_anchor(cx: &mut TestAppContext) {
    let terminal = cx.new(|_| anchor_test_terminal());
    terminal.update(cx, |t, cx| {
        t.handle_pty_data(b"$ \x1b]133;B\x1b\\", false, cx);
        assert!(t.input_line_blank());

        // 133;C：程序进入前台 → 不允许触发
        t.handle_pty_data(b"\x1b]133;C\x1b\\vim running...", false, cx);
        assert!(!t.input_line_blank());

        // 程序退出后 shell 回到前台（133;A）；
        // 模拟本地 shell（无 133;B）：首次输入触发 fg 转换重捕
        t.remote_shell_ready = true;
        t.write(b"x");
        let anchor = t.input_area_start.expect("fg 转换后应重新捕获锚点");
        assert_eq!(anchor, t.current_cursor_point());
    });
}

// ===== resize 通知合并器测试 =====

/// 构造 `cols×rows` 的 `TerminalBounds`（line_height=16、cell_width=9）。
fn bounds_for(cols: usize, rows: usize) -> TerminalBounds {
    TerminalBounds::new(
        px(16.0),
        px(9.0),
        Bounds::new(
            point(px(0.0), px(0.0)),
            size(px(9.0 * cols as f32), px(16.0 * rows as f32)),
        ),
    )
}

/// 构造一个 `cols×rows` 的终端，把 `text` 当作 PTY 输出喂进去并刷新快照，
/// 返回可以直接做命中测试的实体。
///
/// 走真实的 `vte` 解析 + `update_last_content` 快照，因此宽字符占位格、
/// `WRAPLINE`、行尾空格这些「网格事实」都在里面 —— 单元测试里手工拼
/// `IndexedCell` 是拼不出这些的。
fn link_probe_terminal(
    cx: &mut TestAppContext,
    cols: usize,
    rows: usize,
    text: &str,
) -> Entity<Terminal> {
    let bounds = bounds_for(cols, rows);
    let text = text.to_string();
    let terminal = cx.new(|_| Terminal::create_error_terminal());
    terminal.update(cx, |t, cx| {
        t.resize(bounds, 1.0, cx);
        t.process_pty_data(text.as_bytes(), false, cx);
        t.update_last_content(true);
        assert_eq!(grid_size(t), (cols, rows), "网格尺寸应等于测试请求的尺寸");
    });
    terminal
}

/// 命中测试的简写：`(url, start_col, end_col)`。
fn url_at(t: &Terminal, row: usize, col: usize) -> Option<(String, usize, usize)> {
    t.link_hits_at_viewport_position(row, col)
        .url
        .map(|(u, s, e)| (u.to_string(), s, e))
}

/// 整行逐格命中测试：哪些列上有链接。
fn url_cols(t: &Terminal, row: usize, cols: usize) -> Vec<usize> {
    (0..cols).filter(|c| url_at(t, row, *c).is_some()).collect()
}

#[gpui::test]
fn hit_url_after_wide_chars(cx: &mut TestAppContext) {
    // 「见」占两格：URL 起点必须落在第 3 列，而不是被占位格顶偏一列。
    let terminal = link_probe_terminal(cx, 40, 3, "见 https://example.com/a");
    terminal.update(cx, |t, _| {
        assert_eq!(grid_size(t), (40, 3));
        assert_eq!(
            url_at(t, 0, 3),
            Some(("https://example.com/a".into(), 3, 24)),
            "URL 命中区必须是 3..24（21 个字符）"
        );
        // 「见」的右半格（第 1 列）与它前面的空格都不是链接
        assert!(url_at(t, 0, 0).is_none());
        assert!(url_at(t, 0, 1).is_none());
        assert!(url_at(t, 0, 2).is_none());
        // 末列之后是行尾填充空格
        assert!(url_at(t, 0, 24).is_none());
        assert_eq!(url_cols(t, 0, 40), (3..24).collect::<Vec<_>>());
    });
}

#[gpui::test]
fn hit_url_split_by_soft_wrap(cx: &mut TestAppContext) {
    // 20 列窄终端：链接被软换行折成两半，两半都必须指向**同一个**完整
    // 地址。旧实现两半都不认（前半截 `https://example.` 被截断、后半截
    // `com/long/path` 没有锚点）。
    let terminal = link_probe_terminal(cx, 20, 4, "see https://example.com/long/path");
    terminal.update(cx, |t, _| {
        let url = "https://example.com/long/path".to_string();
        // 第 0 行：`see ` 之后是 URL 的前 16 个字符，占满 4..20
        assert_eq!(url_at(t, 0, 4), Some((url.clone(), 4, 20)));
        assert_eq!(url_cols(t, 0, 20), (4..20).collect::<Vec<_>>());
        // 第 1 行：URL 剩下的 `com/long/path`（13 列）
        assert_eq!(url_at(t, 1, 0), Some((url.clone(), 0, 13)));
        assert_eq!(url_at(t, 1, 12), Some((url, 0, 13)));
        assert_eq!(url_cols(t, 1, 20), (0..13).collect::<Vec<_>>());
        // 「see 」不带链接
        assert!(url_at(t, 0, 0).is_none());
        assert!(url_at(t, 0, 3).is_none());
    });
}

#[gpui::test]
fn hit_wrapped_osc8_link(cx: &mut TestAppContext) {
    // OSC8 显式链接被折行后，后半截仍必须解析到**同一个** uri（而不是
    // 掉到正则分支被当成裸域名）。
    let uri = "https://example.com/very/long/target";
    let text = format!("\x1b]8;id=link1;{uri}\x07{uri}\x1b]8;;\x07");
    let terminal = link_probe_terminal(cx, 20, 4, &text);
    terminal.update(cx, |t, _| {
        assert_eq!(
            t.link_hits_at_viewport_position(0, 0).hyperlink,
            Some((uri.to_string(), "link1".into(), 0, 20))
        );
        assert_eq!(
            t.link_hits_at_viewport_position(1, 15).hyperlink,
            Some((uri.to_string(), "link1".into(), 0, 16)),
            "续行仍应命中同一个 OSC8 链接"
        );
        // 第 1 行第 16 列之后是空白填充，不该命中
        assert!(t.link_hits_at_viewport_position(1, 16).hyperlink.is_none());
        // 正则分支此时也能认出同一条完整 URL（优先 OSC8 还是 URL 是
        // `terminal_view::hit_test_link` 的事，两条路径都得给全地址）。
        assert_eq!(url_at(t, 1, 0), Some((uri.to_string(), 0, 16)));
    });
}

#[gpui::test]
fn hit_url_not_truncated_at_viewport_top(cx: &mut TestAppContext) {
    // 19 列：`see https://a.exam` 折行后滚出视口，视口第 0 行只剩
    // `ple.com/long/path`。旧实现只看视口内的行，会把后半截（前半截在
    // scrollback 里）当成完整的裸域名；新实现从 grid 补回前缀行。
    let terminal = link_probe_terminal(
        cx,
        19,
        3,
        "see https://a.example.com/long/path\r\n1\r\n2\r\n3\r\n",
    );
    terminal.update(cx, |t, cx| {
        // 滚到 offset=2：视口第 0 行 = 内容第 1 行（URL 的后半截）。
        t.set_display_offset(2, cx);
        t.update_last_content(true);
        assert_eq!(
            t.link_hits_at_viewport_position(0, 0).url,
            Some(("https://a.example.com/long/path".into(), 0, 16)),
            "scrollback 里的前半截必须接回来"
        );
        // 视口第 1 行是内容行 `1`，不带链接。
        assert!(t.link_hits_at_viewport_position(1, 0).url.is_none());
    });
}

#[gpui::test]
fn hit_path_with_wide_chars_is_one_token(cx: &mut TestAppContext) {
    // 旧实现把 `~/项目/src/main.rs` 按宽字符占位格切成 `~/项`、`目`、
    // `/src/main.rs` 三个 token（真实路径永远命不中），尾部还会退化成
    // 绝对路径 `/src/main.rs`。
    let terminal = link_probe_terminal(cx, 40, 3, "~/项目/src/main.rs");
    terminal.update(cx, |t, _| {
        assert_eq!(
            t.link_hits_at_viewport_position(0, 0).file.unwrap().path,
            "~/项目/src/main.rs"
        );
        let hits: Vec<_> = (0..40)
            .filter_map(|c| {
                t.link_hits_at_viewport_position(0, c)
                    .file
                    .map(|h| (c, h.path.clone()))
            })
            .collect();
        assert_eq!(
            hits,
            (0..18)
                .map(|c| (c, "~/项目/src/main.rs".to_string()))
                .collect::<Vec<_>>(),
            "整条路径应当是一个 token，且每列（含宽字符右半格）都命中它"
        );
    });
}

#[gpui::test]
fn hit_path_range_excludes_wrapping_punct(cx: &mut TestAppContext) {
    let terminal = link_probe_terminal(cx, 40, 3, "(src/main.rs)");
    terminal.update(cx, |t, _| {
        let hit = t
            .link_hits_at_viewport_position(0, 1)
            .file
            .expect("路径应可命中");
        assert_eq!(hit.path, "src/main.rs");
        // `(` 在第 0 列，路径占 1..=11，`)` 在第 12 列
        assert_eq!((hit.start_col, hit.end_col), (1, 12));
        assert!(
            t.link_hits_at_viewport_position(0, 0).file.is_none(),
            "`(` 不该可点"
        );
        assert!(
            t.link_hits_at_viewport_position(0, 12).file.is_none(),
            "`)` 不该可点"
        );
    });
}

#[gpui::test]
fn hit_prose_words_are_not_paths(cx: &mut TestAppContext) {
    // 正文高频词 + 版本号 + 时间戳不再变成链接
    let terminal = link_probe_terminal(
        cx,
        60,
        3,
        "error in src target index main v1.2.3 12:30:45\r\nmain.rs",
    );
    terminal.update(cx, |t, _| {
        for col in 0..60 {
            let hit = t.link_hits_at_viewport_position(0, col).file;
            assert!(
                hit.is_none(),
                "第 {col} 列不该是可点击路径：{:?}",
                hit.map(|h| h.raw.clone())
            );
        }
        // 下一行里真正的文件名仍然可点
        assert_eq!(
            t.link_hits_at_viewport_position(1, 0)
                .file
                .map(|h| h.path.clone()),
            Some("main.rs".to_string())
        );
    });
}

/// 记录下来的尺寸通知：`(cols, rows, cell_width, cell_height, scale)`。
type RecordedResizes = Arc<Mutex<Vec<(u16, u16, u16, u16, f32)>>>;

/// 构造一个无 PTY、但带记录型 `remote_resize_callback` 的终端，
/// 以便观察「窗口尺寸通知」的下发次数与内容（含缩放）。
fn resize_test_terminal(cx: &mut TestAppContext) -> (Entity<Terminal>, RecordedResizes) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sink = calls.clone();
    let terminal = cx.new(move |_| {
        let mut t = Terminal::create_error_terminal();
        t.remote_resize_callback = Some(Box::new(
            move |cols, rows, cell_width, cell_height, scale| {
                sink.lock()
                    .unwrap()
                    .push((cols, rows, cell_width, cell_height, scale));
            },
        ));
        t
    });
    (terminal, calls)
}

fn grid_size(t: &Terminal) -> (usize, usize) {
    let c = t.last_content();
    (c.cols, c.rows)
}

/// **行列数不变、只有字体度量变化时也必须重新通知。**
///
/// 早退条件只看 `cols`/`rows` 会吞掉字号/字体变更：`CSI 14/16 t` 上报、
/// kitty 扫描器的像素换算、PTY 的 `ws_xpixel` 全读 `terminal_bounds`
/// 里的 cell 宽高。吞掉之后 TUI 按旧像素尺寸算图像缩放与布局比例，
/// 本地渲染却每帧重算度量——只有远端程序表现错。
///
/// 挂接式终端同样依赖它：`new_attached` 用默认度量预置网格，首帧真实
/// 布局若行列数恰好相同，没有这条就永远停在默认度量上。
#[gpui::test]
fn metric_only_resize_still_notifies(cx: &mut TestAppContext) {
    let (terminal, calls) = resize_test_terminal(cx);

    terminal.update(cx, |t, cx| t.resize(bounds_for(40, 14), 1.0, cx));
    assert_eq!(calls.lock().unwrap().len(), 1);

    // 同一组行列数，只把 cell 宽高换成真实字体度量。
    //
    // 尺寸必须按新度量反算，否则行列数会跟着变，走的是 reflow 路径而
    // 不是这里要测的「度量-only」分支。
    let metrics_only = TerminalBounds::new(
        px(15.25),
        px(8.5),
        Bounds::new(
            point(px(0.0), px(0.0)),
            size(px(8.5 * 40.0), px(15.25 * 14.0)),
        ),
    );
    terminal.update(cx, |t, cx| t.resize(metrics_only, 1.0, cx));
    terminal.read_with(cx, |t, _| {
        assert_eq!(t.terminal_bounds.cell_width, px(8.5), "度量必须落盘");
        assert_eq!(t.terminal_bounds.line_height, px(15.25));
        assert_eq!(grid_size(t), (40, 14), "行列数不变，不应 reflow");
    });
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "度量变化必须重新通知 PTY / 扫描器"
    );

    // 完全相同的输入应当早退，不再通知。
    terminal.update(cx, |t, cx| t.resize(metrics_only, 1.0, cx));
    assert_eq!(calls.lock().unwrap().len(), 2, "无变化时应早退");
}

/// 尺寸通知必须带上**物理像素**的 cell 尺寸。
///
/// 回归价值：挂接式终端的 PTY 在守护进程里，那一侧没有窗口，`CSI 16 t`
/// 与 `?2048` 的像素几何只能靠这条通知送过去。早先回调只带
/// `(cols, rows, scale)`，两个挂接调用点只能填 0——上报于是变成
/// `\x1b[6;0;0t` / `\x1b[48;24;80;0;0t`，TUI 按退化几何缩放图像、
/// 算错布局比例，而且**不会报错**，只是画面比例一直不对。
#[gpui::test]
fn resize_notification_carries_physical_cell_pixels(cx: &mut TestAppContext) {
    let (terminal, calls) = resize_test_terminal(cx);

    terminal.update(cx, |t, cx| t.resize(bounds_for(40, 12), 1.0, cx));

    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1, "首帧应立即通知一次");
    let (cols, rows, cell_width, cell_height, scale) = recorded[0];
    assert_eq!((cols, rows), (40, 12));
    assert_eq!(scale, 1.0);
    // `bounds_for` 的格子是 9x16 逻辑点；1x 下物理像素与之相同。
    assert_eq!(
        (cell_width, cell_height),
        (9, 16),
        "cell 像素不能是 0：守护进程要用它回答 CSI 16 t / ?2048"
    );

    // 2x 屏（Retina）：像素翻倍，行列数不变。
    let calls_2x = calls.clone();
    calls_2x.lock().unwrap().clear();
    terminal.update(cx, |t, cx| t.resize(bounds_for(40, 12), 2.0, cx));
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(
        recorded.len(),
        1,
        "缩放变化也要通知（PTY 的 ws_xpixel 变了）"
    );
    let (cols, rows, cell_width, cell_height, scale) = recorded[0];
    assert_eq!((cols, rows), (40, 12), "行列数不随缩放变化");
    assert_eq!(scale, 2.0);
    assert_eq!(
        (cell_width, cell_height),
        (18, 32),
        "2x 屏的 cell 像素必须翻倍，否则上报的物理尺寸偏小一半"
    );
}

/// ghostty 语义：25ms 非重置节流（定时器活动期间只更新最新值），
/// 到点一次性原子应用「网格 reflow + PTY/SSH 通知」，只应用最新尺寸。
#[gpui::test]
fn resize_throttles_like_ghostty(cx: &mut TestAppContext) {
    let (terminal, calls) = resize_test_terminal(cx);

    // 首帧立即校正（deepterm 特有：PTY 以默认 55×18 启动）。
    terminal.update(cx, |t, cx| {
        t.resize(bounds_for(30, 10), 1.0, cx);
        assert_eq!(grid_size(t), (30, 10));
    });
    assert_eq!(calls.lock().unwrap().as_slice(), &[(30, 10, 9, 16, 1.0)]);

    // 合并窗口内网格保持旧尺寸，只保留最新 pending。
    terminal.update(cx, |t, cx| {
        t.resize(bounds_for(40, 14), 1.0, cx);
        assert_eq!(grid_size(t), (30, 10), "合并窗口内网格不应变化");
    });
    assert_eq!(calls.lock().unwrap().len(), 1, "合并窗口内不应通知");

    // 定时器活动期间后续事件不重置定时器（ghostty handleResize 语义）。
    cx.background_executor
        .advance_clock(Duration::from_millis(10));
    cx.run_until_parked();
    terminal.update(cx, |t, cx| t.resize(bounds_for(50, 15), 1.0, cx));
    cx.background_executor
        .advance_clock(Duration::from_millis(15));
    cx.run_until_parked();
    terminal.read_with(cx, |t, _| {
        assert_eq!(grid_size(t), (50, 15), "25ms 到点应应用最新尺寸");
    });
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[(30, 10, 9, 16, 1.0), (50, 15, 9, 16, 1.0)],
        "只通知最新尺寸"
    );
}

/// 零尺寸（cols=0）不应用、不通知；恢复后能再次应用。
#[gpui::test]
fn resize_zero_bounds_does_not_apply(cx: &mut TestAppContext) {
    let (terminal, calls) = resize_test_terminal(cx);
    terminal.update(cx, |t, cx| t.resize(bounds_for(40, 10), 1.0, cx));
    let before = calls.lock().unwrap().len();

    terminal.update(cx, |t, cx| {
        t.resize(bounds_for(0, 10), 1.0, cx);
        assert_eq!(grid_size(t), (40, 10), "零尺寸不应改变网格");
    });
    assert_eq!(calls.lock().unwrap().len(), before, "零尺寸不应通知");

    // 恢复有效尺寸：走合并窗口后应用。
    terminal.update(cx, |t, cx| t.resize(bounds_for(41, 10), 1.0, cx));
    cx.background_executor.advance_clock(RESIZE_COALESCE_DELAY);
    cx.run_until_parked();
    assert_eq!(
        calls.lock().unwrap().last().copied(),
        Some((41, 10, 9, 16, 1.0)),
        "恢复尺寸后应应用最新尺寸"
    );
}

/// 尺寸拖回已应用值时撤销 pending 并取消合并任务，不多发一次通知。
#[gpui::test]
fn resize_dedupes_when_returning_to_applied_size(cx: &mut TestAppContext) {
    let (terminal, calls) = resize_test_terminal(cx);
    terminal.update(cx, |t, cx| t.resize(bounds_for(30, 10), 1.0, cx)); // prime
    assert_eq!(calls.lock().unwrap().as_slice(), &[(30, 10, 9, 16, 1.0)]);

    terminal.update(cx, |t, cx| {
        t.resize(bounds_for(40, 14), 1.0, cx); // 武装合并定时器
        t.resize(bounds_for(30, 10), 1.0, cx); // 拖回已应用尺寸
    });
    cx.background_executor.advance_clock(RESIZE_COALESCE_DELAY);
    cx.run_until_parked();
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[(30, 10, 9, 16, 1.0)],
        "拖回原尺寸不应产生多余通知"
    );
}

/// 护栏：任何时刻 `last_content` 的网格尺寸都必须与 `terminal_bounds` 一致
/// （两者只在 apply 时一起变化），防止渲染/命中错位。
#[gpui::test]
fn resize_snapshot_stays_in_sync_with_grid(cx: &mut TestAppContext) {
    let (terminal, _calls) = resize_test_terminal(cx);
    terminal.update(cx, |t, cx| {
        t.resize(bounds_for(30, 10), 1.0, cx); // prime

        // 合并窗口内两者都不变，不变量成立
        t.resize(bounds_for(80, 35), 1.0, cx);
        let c = t.last_content();
        assert_eq!(c.cols, t.terminal_bounds.num_columns());
        assert_eq!(c.rows, t.terminal_bounds.num_lines());
        assert_eq!((c.cols, c.rows), (30, 10));
    });
    cx.background_executor.advance_clock(RESIZE_COALESCE_DELAY);
    cx.run_until_parked();
    terminal.read_with(cx, |t, _| {
        let c = t.last_content();
        assert_eq!(c.cols, t.terminal_bounds.num_columns());
        assert_eq!(c.rows, t.terminal_bounds.num_lines());
        assert_eq!((c.cols, c.rows), (80, 35));
    });
}

/// 两个几何投影必须同口径。
///
/// `TermGeometry`（尺寸上报用）与 `WindowSize`（PTY/SIGWINCH 用）都是
/// 从同一份 `TerminalBounds` 投影出来的，任何一处漂移都会让终端应用算出
/// 错误的像素尺寸（画面比例错乱）。这里把两者钉在一起。
#[test]
fn from_bounds_matches_window_size_conversion() {
    use alacritty_terminal::event::WindowSize;

    let bounds = bounds_for(80, 24);
    let geometry: crate::terminal::escape_scan::TermGeometry = bounds.into();
    let window: WindowSize = bounds.into();

    assert_eq!(geometry.rows, window.num_lines);
    assert_eq!(geometry.cols, window.num_cols);
    assert_eq!(geometry.cell_width, window.cell_width);
    assert_eq!(geometry.cell_height, window.cell_height);
}

/// 几何投影的像素结果必须自洽：`cell_width` 是宽度、`cell_height` 是高度。
///
/// `bounds_for` 用 line_height=16、cell_width=9，因此 80x24 的文本区
/// 应是 720x384 像素。若两处字段被互换（`csi_16_t` 的高在前极易踩到
/// 这个坑），这条会失败。
#[test]
fn from_bounds_keeps_cell_axes_straight() {
    let bounds = bounds_for(80, 24);
    let geometry: crate::terminal::escape_scan::TermGeometry = bounds.into();

    assert_eq!(geometry.cell_width, 9);
    assert_eq!(geometry.cell_height, 16);
    assert_eq!(geometry.width_pixels(), 720);
    assert_eq!(geometry.height_pixels(), 384);
}

/// 缩放投影必须按 DPI 放大 cell 像素尺寸（Retina 上就是 2×）。
///
/// 终端应用（如 `terminal-browser`）拿这个尺寸决定渲染 surface 的像素
/// 规模；少报一半就会渲染出低分辨率画面再放大。ghostty 从字号起就按
/// `content_scale` 换算（`font/face.zig:55-58`），这里锁定同一行为。
#[test]
fn scaled_geometry_doubles_extents() {
    let bounds = bounds_for(80, 24);
    let scaled = bounds.term_geometry(2.0);

    assert_eq!(scaled.cell_width, 18, "cell 宽应随缩放翻倍");
    assert_eq!(scaled.cell_height, 32, "cell 高应随缩放翻倍");
    assert_eq!(scaled.width_pixels(), 1440);
    assert_eq!(scaled.height_pixels(), 768);
    // 行列数是格子数，与 DPI 无关。
    assert_eq!((scaled.cols, scaled.rows), (80, 24));
}

/// 缩放后的取整必须四舍五入，与 ghostty `font/Metrics.zig:265` 的
/// `@round(face_width)` 一致。
///
/// 截断（`as u16`）在 1.5× 这种分数缩放下每列稳定少 1px，几十列累积
/// 后宽高比就歪了。
#[test]
fn scaled_geometry_rounds_like_ghostty() {
    let bounds = bounds_for(80, 24);
    let scaled = bounds.term_geometry(1.5);

    // 9 * 1.5 = 13.5 → 14（截断会得 13）
    assert_eq!(scaled.cell_width, 14);
    // 16 * 1.5 = 24，正好整除
    assert_eq!(scaled.cell_height, 24);
}

/// `WindowSize` 随缩放只改 cell 像素尺寸，**绝不能**改行列数。
///
/// `num_lines`/`num_cols` 是 PTY 的 `TIOCSWINSZ` 行列数，被缩放会让
/// 子进程的网格尺寸直接错乱。
#[test]
fn window_size_keeps_grid_counts_unscaled() {
    let bounds = bounds_for(80, 24);
    let base = bounds.window_size(1.0);
    let scaled = bounds.window_size(2.0);

    assert_eq!((base.num_lines, base.num_cols), (24, 80));
    assert_eq!((scaled.num_lines, scaled.num_cols), (24, 80));
    assert_eq!(scaled.cell_width, base.cell_width * 2);
    assert_eq!(scaled.cell_height, base.cell_height * 2);
}

/// 非法的缩放值（0 / 负数 / NaN）退化为 1.0，而不是算出 0 尺寸。
///
/// 平台初始化早期或 headless 测试可能拿到 0；若直接相乘，终端应用会
/// 按 0×0 建 surface，比低分辨率更糟。
#[test]
fn degenerate_scale_falls_back_to_one() {
    let bounds = bounds_for(80, 24);

    for bad in [0.0, -2.0, f32::NAN, f32::INFINITY] {
        let geometry = bounds.term_geometry(bad);
        assert_eq!(geometry.cell_width, 9, "scale={bad} 应退化为 1.0");
        assert_eq!(geometry.cell_height, 16, "scale={bad} 应退化为 1.0");
    }
}

// ===== 远程路径的尺寸上报 =====

/// 构造一个远程式终端：无 PTY，应答经 `remote_input_callback` 收集。
fn remote_size_test_terminal(
    cx: &mut TestAppContext,
    cols: usize,
    rows: usize,
) -> (Entity<Terminal>, Arc<Mutex<Vec<u8>>>) {
    let written = Arc::new(Mutex::new(Vec::new()));
    let sink = written.clone();
    let terminal = cx.new(move |_| {
        let mut t = Terminal::create_error_terminal();
        t.terminal_bounds = bounds_for(cols, rows);
        t.remote_input_callback = Some(Box::new(move |bytes| {
            sink.lock().unwrap().extend_from_slice(bytes);
        }));
        t
    });
    (terminal, written)
}

/// 远程式终端 + Kitty 扫描器，供 resize 相关的协议用例使用。
///
/// 与 [`remote_size_test_terminal`] 的差别：带上扫描器（`apply_pending_resize`
/// 会把几何推给它），并置 `resize_primed` 跳过首帧校正分支，让用例里的
/// resize 直接走「应用」路径而不是「首次校正」路径。
fn remote_kitty_terminal(cx: &mut TestAppContext) -> (Entity<Terminal>, Arc<Mutex<Vec<u8>>>) {
    use crate::terminal::kitty::scanner::KittyGraphicsScanner;

    let written = Arc::new(Mutex::new(Vec::new()));
    let sink = written.clone();
    let terminal = cx.new(move |_| {
        let mut t = Terminal::create_error_terminal();
        t.terminal_bounds = bounds_for(80, 24);
        t.remote_input_callback = Some(Box::new(move |bytes| {
            sink.lock().unwrap().extend_from_slice(bytes);
        }));
        t.kitty_scanner = Some(KittyGraphicsScanner::with_storage(
            t.images.storage(),
            true,
            Box::new(crate::terminal::kitty::scanner::CollectingSink::default()),
        ));
        t.resize_primed = true;
        t
    });
    (terminal, written)
}

/// `CSI 16 t` 在远程路径上被应答，且序列不进 vte。
///
/// 格式必须是 ghostty 的 `\x1b[6;{cell_height};{cell_width}t`——**高在前**。
/// `bounds_for` 给的是 cell_width=9、line_height=16。
#[gpui::test]
fn remote_csi_16_t_answered_with_cell_height_then_width(cx: &mut TestAppContext) {
    let (terminal, written) = remote_size_test_terminal(cx, 80, 24);

    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[16t", false, cx);
    });

    let out = written.lock().unwrap().clone();
    assert_eq!(
        out,
        b"\x1b[6;16;9t".to_vec(),
        "应回应 `cell_height;cell_width`（高在前），实际 {:?}",
        String::from_utf8_lossy(&out)
    );
}

/// `CSI 14 t` / `CSI 18 t` 不得被拦截——vte 已能正确应答，重复拦截会
/// 造成双重应答（客户端收到两条尺寸）。
#[gpui::test]
fn remote_csi_14_and_18_not_intercepted(cx: &mut TestAppContext) {
    let (terminal, written) = remote_size_test_terminal(cx, 80, 24);

    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[14t", false, cx);
        t.process_pty_data(b"\x1b[18t", false, cx);
    });

    assert!(
        written.lock().unwrap().is_empty(),
        "14/18 的应答由 vte 负责，本层不应写入任何字节"
    );
}

/// `CSI 16 t` 的应答随显示缩放放大——这是「分辨率低一半」的主修复点。
///
/// Retina 上 `display_scale` 是 2.0，因此 9x16 的 cell 必须报成 18x32。
#[gpui::test]
fn remote_csi_16_t_scales_with_display_scale(cx: &mut TestAppContext) {
    let (terminal, written) = remote_size_test_terminal(cx, 80, 24);

    terminal.update(cx, |t, cx| {
        t.display_scale = 2.0;
        t.process_pty_data(b"\x1b[16t", false, cx);
    });

    let out = written.lock().unwrap().clone();
    assert_eq!(
        out,
        b"\x1b[6;32;18t".to_vec(),
        "Retina 上应报物理像素 32x18，实际 {:?}",
        String::from_utf8_lossy(&out)
    );
}

/// 远程终端在 resize 后必须把几何推给扫描器。
///
/// 本地路径由读线程维护扫描器几何，远程路径没有读线程——只有在
/// `apply_pending_resize` 里补上，否则删除类命令（`d=c`）拿不到单元格
/// 尺寸，未显式给出 `c=`/`r=` 的放置会被当成 1×1 格，跨格的图像删不掉。
///
/// 观察点是共享存储里的放置数量：先用 `a=T` 把 30x60 像素的图放在光标处
/// （`bounds_for` 的格子在 1x 下是 9x16 像素 → 占 4 列 4 行），再用 `d=c`
/// 打它内部的**非锚点**格。几何若没送达，矩形退化成 1x1，这次删除就匹配
/// 不到任何东西。
///
/// 不用尺寸上报做观察点：远程路径的 `CSI 16 t` 与 `?2048` 都由
/// `handle_probe_sequences` 在 `terminal.rs` 里直接应答，且序列在进扫描器前
/// 就被摘除，看不到扫描器自己的状态。
#[gpui::test]
fn remote_resize_pushes_geometry_to_scanner(cx: &mut TestAppContext) {
    use crate::terminal::kitty::scanner::KittyGraphicsScanner;

    let terminal = cx.new(|_| {
        let mut t = Terminal::create_error_terminal();
        // 初始尺寸必须与下面 resize 的目标**不同**：行列与缩放都没变时
        // `resize` 会早退（对应 ghostty 的同名早退），几何就不会被推送，
        // 测的就不是本用例要覆盖的那条路径了。
        t.terminal_bounds = bounds_for(80, 24);
        t.remote_input_callback = Some(Box::new(|_bytes| {}));
        t.kitty_scanner = Some(KittyGraphicsScanner::with_storage(
            t.images.storage(),
            true,
            Box::new(crate::terminal::kitty::scanner::CollectingSink::default()),
        ));
        // 跳过首帧校正分支，让下面的 resize 直接走应用路径。
        t.resize_primed = true;
        t
    });

    // resize 走 apply_pending_resize，应把几何（1x，cell 9x16）同步给扫描器。
    terminal.update(cx, |t, cx| {
        t.resize(bounds_for(60, 20), 1.0, cx);
    });

    let storage = terminal.read_with(cx, |t, _| t.images_handle());
    type Store = std::sync::Arc<std::sync::Mutex<crate::terminal::kitty::storage::Storage>>;
    // 观测共享存储里 id=1 的放置数：几何送达与否直接决定这次删除命不命中。
    fn placements(store: &Store) -> usize {
        store
            .lock()
            .unwrap()
            .get(1)
            .map_or(0, |s| s.placements.len())
    }

    // 30x60 像素 → 除以 9x16 向上取整 = 4 列 4 行。
    let mut raw = Vec::with_capacity(30 * 60 * 4);
    for _ in 0..30 * 60 {
        raw.extend_from_slice(&[255, 0, 0, 255]);
    }
    let b64 = crate::terminal::kitty::command::encode_base64(&raw);

    // `a=T` 才是"传输并显示"；`a=t` 只存不显示，不会有放置。
    let seq = format!("\x1b[3;3H\x1b_Ga=T,i=1,f=32,s=30,v=60;{b64}\x1b\\");
    terminal.update(cx, |t, cx| {
        t.process_pty_data(seq.as_bytes(), false, cx);
    });

    assert_eq!(placements(&storage), 1, "a=T 应在光标 (2, 2) 处建立放置");

    // 锚点在 (2, 2)，矩形覆盖 2..=5 行 x 2..=5 列；打内部的 (4, 4)。
    // CUP 与 APC 分两次投递：APC 的锚点取自 vte 当前光标，同一批字节里
    // 光标尚未推进，会把删除算到旧位置上。
    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[5;5H", false, cx);
        t.process_pty_data(b"\x1b_Ga=d,d=c\x1b\\", false, cx);
    });

    assert_eq!(
        placements(&storage),
        0,
        "d=c 打在矩形内部格应删除放置；未删说明几何没送达、矩形退化成 1x1"
    );
}

/// resize 时若 in-band size reports（DECSET ?2048）已启用，必须**重报一次**
/// 新尺寸，且这次重报要真的写回 SSH 通道。
///
/// 对齐 ghostty `stream_terminal.zig` 的 `resize()`：模式启用期间每次尺寸
/// 变化都要主动告知客户端，否则它只能靠 `CSI 14 t` 轮询。
///
/// 远程路径的 2048 开关由 `Terminal` 自己在 `handle_probe_sequences` 里观察，
/// 序列随即被摘除——进不到扫描器，所以扫描器的 `set_geometry` 重报不会发生，
/// 必须由 `apply_pending_resize` 用 `remote_mode_2048` 自己补报一次。
#[gpui::test]
fn remote_resize_re_reports_2048_to_channel(cx: &mut TestAppContext) {
    let (terminal, written) = remote_kitty_terminal(cx);

    // 开启 2048：此时会立即上报一次当前几何，先清掉，只观察 resize 那一次。
    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[?2048h", false, cx);
    });
    assert!(
        !written.lock().unwrap().is_empty(),
        "置位 2048 时应立即上报一次当前几何"
    );
    written.lock().unwrap().clear();

    // 行列都变 → 走 apply_pending_resize 的应用路径。
    terminal.update(cx, |t, cx| {
        t.resize(bounds_for(60, 20), 1.0, cx);
    });

    let out = written.lock().unwrap().clone();
    assert!(
        !out.is_empty(),
        "resize 后必须立刻重报 2048 尺寸，实际没有写出任何字节"
    );
    let text = String::from_utf8_lossy(&out);
    // 格式 `\x1b[48;{rows};{cols};{height_px};{width_px}t`；
    // 60x20 网格、9x16 的 cell → 540 高 320 宽。
    assert!(
        text.contains("\x1b[48;20;60;320;540t"),
        "应报新网格 20 行 60 列与 320x540 像素，实际 {text:?}"
    );
}

/// `?2048l` 复位后 resize 不得再上报（对齐 ghostty：只有置位才发）。
#[gpui::test]
fn remote_resize_does_not_report_2048_after_reset(cx: &mut TestAppContext) {
    let (terminal, written) = remote_kitty_terminal(cx);

    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[?2048h", false, cx);
        t.process_pty_data(b"\x1b[?2048l", false, cx);
    });
    written.lock().unwrap().clear();

    terminal.update(cx, |t, cx| {
        t.resize(bounds_for(60, 20), 1.0, cx);
    });

    assert!(
        written.lock().unwrap().is_empty(),
        "2048 已复位，resize 不应再上报，实际 {:?}",
        String::from_utf8_lossy(&written.lock().unwrap())
    );
}

/// `CSI 14 t` 的应答同样必须按物理像素给出。
///
/// 走的是 `TextAreaSizeRequest`（alacritty 在闭包里算
/// `num_lines * cell_height`，即 `term/mod.rs:2258`），与 `CSI 16 t`
/// 是**两条独立的投影路径**，必须分别覆盖。80x24 的文本区在 2× 下是
/// 1440x768。
///
/// 这里直接投递事件而不喂字节：vte 的 `EventProxy` 是异步的，字节路径
/// 需要事件循环泵才能观察到 `PtyWrite`。闭包按 alacritty 原样构造，因此
/// 测到的仍是真实格式化逻辑。
#[gpui::test]
fn remote_csi_14_t_reports_scaled_grid_extent(cx: &mut TestAppContext) {
    use alacritty_terminal::event::WindowSize;

    let (terminal, written) = remote_size_test_terminal(cx, 80, 24);

    terminal.update(cx, |t, cx| {
        t.display_scale = 2.0;
        // 与 `Term::text_area_size_pixels` 完全同构的格式化闭包。
        t.process_event(
            alacritty_terminal::event::Event::TextAreaSizeRequest(std::sync::Arc::new(
                move |window_size: WindowSize| {
                    format!(
                        "\x1b[4;{};{}t",
                        window_size.num_lines * window_size.cell_height,
                        window_size.num_cols * window_size.cell_width
                    )
                },
            )),
            cx,
        );
    });

    let out = written.lock().unwrap().clone();
    assert_eq!(
        out,
        b"\x1b[4;768;1440t".to_vec(),
        "CSI 14 t 应报物理像素 768x1440（高在前），实际 {:?}",
        String::from_utf8_lossy(&out)
    );
}

/// DPI 变化而网格不变时，几何也必须被重新下发。
///
/// 跨显示器拖动窗口时 cols/rows 往往一点没变、只有缩放变了。若
/// `resize` 的早退吞掉这次更新，PTY 与读线程就会一直用旧几何上报。
/// 这里两次 resize 尺寸相同、只换缩放，第二次必须仍产生通知。
#[gpui::test]
fn dpi_change_without_grid_change_updates_geometry(cx: &mut TestAppContext) {
    let (terminal, calls) = resize_test_terminal(cx);

    terminal.update(cx, |t, cx| {
        t.resize(bounds_for(80, 24), 1.0, cx);
        t.resize(bounds_for(80, 24), 2.0, cx);
    });

    let calls = calls.lock().unwrap().clone();
    let scales: Vec<f32> = calls.iter().map(|&(_, _, _, _, s)| s).collect();
    assert!(
        scales.contains(&2.0),
        "仅缩放变化也必须重新下发几何（否则 SSH/PTY 侧分辨率退回半分辨率），\
         实际通知序列 {calls:?}"
    );
}

/// 普通文本与尺寸序列混合时，只有尺寸序列被摘除，文本完整进入网格。
#[gpui::test]
fn remote_text_around_size_sequence_still_reaches_grid(cx: &mut TestAppContext) {
    let (terminal, written) = remote_size_test_terminal(cx, 40, 10);

    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"ab\x1b[16tcd", false, cx);
    });

    assert_eq!(written.lock().unwrap().clone(), b"\x1b[6;16;9t".to_vec());

    // 文本 `abcd` 应完整落在网格上（尺寸序列不产生任何单元格）。
    let text: String = terminal.read_with(cx, |t, _| {
        let term = t.term.lock();
        term.grid().display_iter().map(|c| c.cell.c).collect()
    });
    assert!(
        text.starts_with("abcd"),
        "`ab` + `cd` 应拼成 abcd（序列被摘除后无残留），实际 {text:?}"
    );
}

/// 与 2048 合写的其它模式必须照常生效（回归：曾整条摘除导致粘贴保护消失）。
///
/// `ESC[?2004;2048h` 里 `2004` 是 bracketed paste，由 vte 处理。若把整条
/// 序列摘掉，应用的粘贴保护就没了——zsh/fish 这类会插入裸文本而没有
/// `\x1b[200~`/`\x1b[201~` 包裹。
#[gpui::test]
fn remote_multi_param_decset_keeps_other_modes(cx: &mut TestAppContext) {
    let (terminal, _written) = remote_size_test_terminal(cx, 80, 24);

    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[?2004;2048h", false, cx);
    });

    let bracketed = terminal.read_with(cx, |t, _| {
        t.term
            .lock()
            .mode()
            .contains(alacritty_terminal::term::TermMode::BRACKETED_PASTE)
    });
    assert!(
        bracketed,
        "`?2004;2048h` 不得吞掉 2004（bracketed paste），否则粘贴保护失效"
    );

    // 2048 本身也必须被识别（我们额外跟踪的那一份）。
    let mode_2048 = terminal.read_with(cx, |t, _| t.remote_protocol.mode_2048);
    assert!(mode_2048, "同一序列里的 2048 也必须被识别并置位");
}

/// DECSET 2048 置位时立即上报几何；复位静默。
#[gpui::test]
fn remote_mode_2048_enable_reports_and_disable_is_silent(cx: &mut TestAppContext) {
    let (terminal, written) = remote_size_test_terminal(cx, 80, 24);

    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[?2048h", false, cx);
    });
    // 80x24, cell 9x16 → 720x384 像素。
    assert_eq!(
        written.lock().unwrap().clone(),
        b"\x1b[48;24;80;384;720t".to_vec(),
        "置位应立即上报（rows;cols;height_px;width_px）"
    );

    written.lock().unwrap().clear();
    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[?2048l", false, cx);
    });
    assert!(written.lock().unwrap().is_empty(), "复位不应产生上报");
}

/// 模式 1016（SGR-Pixels 鼠标）的完整往返。
///
/// 这是 terminal-browser 实际发出的序列组合：
/// `\x1b[?1016h` 置位、`\x1b[?1016$p` 探测。ghostty 对已置位的模式答
/// `2`，客户端据此启用像素级命中测试。修复前这里答的是 `?1016;0$y`
/// （vte/alacritty 的「不识别」），会让客户端退回单元格粒度。
#[gpui::test]
fn remote_mode_1016_probe_reports_recognized(cx: &mut TestAppContext) {
    let (terminal, written) = remote_size_test_terminal(cx, 80, 24);

    // 未置位时应答「已识别但复位」= 1。
    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[?1016$p", false, cx);
    });
    assert_eq!(
        written.lock().unwrap().clone(),
        b"\x1b[?1016;1$y".to_vec(),
        "置位前的探测应答 `1`（已识别/复位），绝不能是 `0`（不识别）"
    );

    // 置位本身不产生应答（纯状态开关）。
    written.lock().unwrap().clear();
    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[?1016h", false, cx);
    });
    assert!(
        written.lock().unwrap().is_empty(),
        "DECSET 1016 是纯状态开关，不应产生任何应答"
    );

    // 置位后探测应答 `2`。
    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[?1016$p", false, cx);
    });
    assert_eq!(
        written.lock().unwrap().clone(),
        b"\x1b[?1016;2$y".to_vec(),
        "置位后探测应答 `2`（已识别/置位）"
    );
}

/// 1016 的状态必须真的影响鼠标报文的坐标格式。
#[gpui::test]
fn remote_mode_1016_switches_mouse_report_to_pixels(cx: &mut TestAppContext) {
    let (terminal, _written) = remote_size_test_terminal(cx, 80, 24);

    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[?1016h", false, cx);
        assert!(
            t.sgr_pixels_active(),
            "置位后 sgr_pixels_active 应为真（否则报文仍是单元格坐标）"
        );
    });

    // 复位后必须回到假，否则像素模式会粘住。
    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[?1016l", false, cx);
        assert!(!t.sgr_pixels_active(), "复位后 sgr_pixels_active 应为假");
    });
}

/// 鼠标移动去重的完整语义（含 1016 开关后的行为）。
///
/// 去重缓存（`last_reported_mouse_cell`）只按**网格坐标**拦阻，且
/// **不随 1016 开关重置**——这是对齐 ghostty 的有意行为，不是缺陷：
/// `input/mouse_encode.zig:37` 的 `last_cell` 同样持久存在，
/// `Surface.zig:3713` 只在移动时写入、从不在模式开关时清空。
/// ghostty 唯一相关的拦阻条件是
/// `if (event.action == .motion and opts.format != .sgr_pixels)`（`:108-113`），
/// 与这里的 `if !self.sgr_pixels_active()` 等价。
///
/// 之所以不会「吞掉新模式后的第一次移动」：像素格式下整段去重被跳过，
/// 报文照发；切回单元格格式后，只要指针换了格子缓存自然失效。
///
/// 本用例钉住三条：同格重复 → 去重；换格 → 必发；1016 开关一轮后换格
/// → 仍必发（缓存按格子失效，不因模式切换而误判）。
#[gpui::test]
fn mouse_move_dedup_is_per_cell_and_survives_1016_toggle(cx: &mut TestAppContext) {
    let written = Arc::new(Mutex::new(Vec::new()));
    let sink = written.clone();
    let terminal = cx.new(move |_| {
        let mut t = Terminal::create_error_terminal();
        t.terminal_bounds = bounds_for(80, 24);
        t.remote_input_callback = Some(Box::new(move |bytes| {
            sink.lock().unwrap().extend_from_slice(bytes);
        }));
        t
    });

    // `mouse_mode()` 读的是 alacritty 的实时模式位，所以必须真的把
    // `?1002h`（按钮拖动）+ `?1003h`（任意移动）喂进 vte。
    //
    // 但报文编码读的是 `last_content.mode` **快照**（`mouse_move` 尾部），
    // 它只在 `update_last_content` 里从 `Term` 同步（真实路径由每帧负责）。
    // 只置位 Term 而不刷新快照，`mouse_mode()` 会通过、报文却因快照里没有
    // MOUSE_MOTION 而被 `mouse_moved_report` 判为 None —— 表现为一次都不写。
    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[?1002h\x1b[?1003h", false, cx);
        let _ = t.update_last_content(false);
        assert!(t.mouse_mode(false), "1002/1003 置位后应进入鼠标模式");
    });
    written.lock().unwrap().clear();

    // bounds_for 是 9x16 的格子、原点 (0,0)：x∈[9,18) 是列 1，
    // x∈[18,27) 是列 2；y=24 恒定落在行 1 中部，纵向不参与断言。
    let ev = |x: f32| gpui::MouseMoveEvent {
        position: point(px(x), px(24.0)),
        pressed_button: Some(gpui::MouseButton::Left),
        modifiers: gpui::Modifiers::default(),
    };

    // 1) 列 1 内首次移动 → 上报一次。
    terminal.update(cx, |t, cx| {
        t.mouse_move(&ev(13.0), cx);
    });
    let after_first = written.lock().unwrap().len();
    assert!(after_first > 0, "首次移动应上报");

    // 2) 同一格内再移动 → 被去重。
    terminal.update(cx, |t, cx| {
        t.mouse_move(&ev(14.0), cx);
    });
    assert_eq!(
        written.lock().unwrap().len(),
        after_first,
        "同格重复移动应被去重"
    );

    // 3) 换到列 2 → 新格子必发。
    terminal.update(cx, |t, cx| {
        t.mouse_move(&ev(22.0), cx);
    });
    let after_cross = written.lock().unwrap().len();
    assert!(after_cross > after_first, "跨格移动必须上报");

    // 4) 开关 1016 一轮（指针不动）。
    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[?1016h", false, cx);
        t.process_pty_data(b"\x1b[?1016l", false, cx);
    });
    assert!(
        !terminal.read_with(cx, |t, _| t.sgr_pixels_active()),
        "一轮开关后 1016 应回到复位状态"
    );

    // 5) 回到列 1（缓存里此刻是列 2）→ 属于换格，必发。开关本身不清缓存，
    //    但换格令缓存失效，所以这次不会被陈旧坐标吞掉。
    terminal.update(cx, |t, cx| {
        t.mouse_move(&ev(13.0), cx);
    });
    assert!(
        written.lock().unwrap().len() > after_cross,
        "1016 开关后换格移动必须上报（缓存按格子失效，不因模式切换而误判）"
    );
}

/// `CSI 16 t` 整条落在同一个 chunk 里时必然被应答。
///
/// 注：跨 chunk 被切断的形态（如 `\x1b[1` + `6t`）会交给 vte 状态机，
/// 本轮不保证应答——终端应用的探测都是整条发送，且真发生也只是退化为
/// 「拿不到尺寸」（与修复前一致），不会更糟。这里只钉住整条到达的情形。
#[gpui::test]
fn remote_csi_16_t_answered_when_whole(cx: &mut TestAppContext) {
    let (terminal, written) = remote_size_test_terminal(cx, 80, 24);

    terminal.update(cx, |t, cx| {
        t.process_pty_data(b"\x1b[16t", false, cx);
    });
    assert_eq!(written.lock().unwrap().clone(), b"\x1b[6;16;9t".to_vec());
}

/// 占位符单元格能被拍平出来，且行/列/颜色/变音符齐全。
///
/// 走一遍真实路径：用 vte 处理器往 alacritty 网格里打
/// `U+10EEEE` + 组合变音符，再让 `Terminal` 的快照把它捞出来。
#[test]
fn kitty_placeholder_cells_extracts_placeholder_with_diacritics() {
    use alacritty_terminal::term::test::TermSize;
    use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor};

    let size = TermSize::new(20, 4);
    let mut term = alacritty_terminal::term::Term::new(
        alacritty_terminal::term::Config::default(),
        &size,
        alacritty_terminal::event::VoidListener,
    );

    // 必须走真正的 vte 解析器：`Handler::input` 只处理可打印/零宽字符，
    // 不解析转义序列，直接喂字节会把 `[38;5;42m` 当正文打出来。
    // `CSI 2;4H` 是 1-based 的行/列，落到位图第 1 行第 3 列。
    let mut processor: Processor = Processor::new();
    processor.advance(
        &mut term,
        "\x1b[2;4H\x1b[38;5;42m\u{10EEEE}\u{0305}\u{030D}".as_bytes(),
    );

    // 把这一行快照成 TerminalContent，再走 Terminal 的拍平函数。
    let mut content = TerminalContent {
        cells: Vec::new(),
        row_ranges: Vec::new(),
        cursor: alacritty_terminal::index::Point::new(
            alacritty_terminal::index::Line(0),
            alacritty_terminal::index::Column(0),
        ),
        cursor_cell: PackedCell::from(&alacritty_terminal::term::cell::Cell::default()),
        cursor_shape: alacritty_terminal::vte::ansi::CursorShape::Block,
        display_offset: 0,
        mode: alacritty_terminal::term::TermMode::empty(),
        cols: 20,
        rows: 4,
        total_lines: 4,
        viewport_lines: 4,
        selection_range: None,
        palette: Default::default(),
        palette_hash: 0,
        row_hashes: Vec::new(),
        scroll_shift: 0,
    };
    let renderable = term.renderable_content();
    content
        .cells
        .extend(renderable.display_iter.map(|ic| IndexedCell {
            point: ic.point,
            cell: PackedCell::from(ic.cell),
            zerowidth: packed_zerowidth(ic.cell),
            hyperlink: ic.cell.hyperlink(),
        }));
    assert_eq!(
        content.cells.len(),
        80,
        "display_iter 会给出整个 20x4 视口的单元格（含空白格）"
    );

    // 只有占位符那一个格子有内容，其余都是空白。
    let non_blank: Vec<_> = content.cells.iter().filter(|c| c.cell.c != ' ').collect();
    assert_eq!(non_blank.len(), 1, "非空单元格只有一个");

    // 直接验证拍平后的字段，而不是构造整个 Terminal（那需要 GPUI 上下文）。
    let cell = non_blank[0];
    assert_eq!(cell.cell.c, crate::terminal::kitty::unicode::PLACEHOLDER);
    assert_eq!(cell.point.line.0, 1, "行号 = 网格绝对行");
    assert_eq!(cell.point.column.0, 3, "列号");
    assert_eq!(cell.cell.fg, Color::Indexed(42));
    assert_eq!(
        cell.zerowidth,
        Some(['\u{0305}', '\u{030D}', '\0']),
        "变音符应被带上，且不足 3 个时补 0"
    );
    // 颜色与变音符能解码出正确的图像 id 与行列。
    let decoded = crate::terminal::kitty::unicode::IncompletePlacement::decode(
        crate::terminal::kitty::unicode::color_to_id(&cell.cell.fg),
        cell.cell
            .underline_color
            .as_ref()
            .map_or(0, crate::terminal::kitty::unicode::color_to_id),
        &cell.zerowidth.unwrap(),
    );
    assert_eq!(decoded.image_id_low, 42);
    assert_eq!(decoded.row, Some(0));
    assert_eq!(decoded.col, Some(1));

    // 命名色的对照：默认前景色解出来是 0 号命名色，不会误判成图像。
    assert_eq!(
        crate::terminal::kitty::unicode::color_to_id(&Color::Named(NamedColor::Foreground)),
        NamedColor::Foreground as u32
    );
}

#[cfg(test)]
mod paste_sanitize_tests {
    use super::super::sanitize_pasted_text;

    #[test]
    fn strips_escape_and_control_chars_in_normal_mode() {
        // 经典粘贴攻击：ESC 序列 + 换行执行。
        // ESC 剔除后残留的 "[2J" 只是普通文本，不再构成转义序列
        let malicious = "echo hi\n\u{1b}[2Jrm -rf /\u{7}";
        let out = sanitize_pasted_text(malicious, false);
        assert_eq!(out, "echo hi\n[2Jrm -rf /");
        assert!(!out.contains('\u{1b}'));
        assert!(!out.contains('\u{7}'));
    }

    #[test]
    fn normalizes_cr_and_crlf_to_lf_in_normal_mode() {
        // CRLF 不能变成两个 LF（否则每行之间多一个空行）
        assert_eq!(sanitize_pasted_text("a\r\nb\rc", false), "a\nb\nc");
        assert_eq!(sanitize_pasted_text("a\r\n\r\nb", false), "a\n\nb");
    }

    #[test]
    fn keeps_tabs_and_multiline_in_normal_mode() {
        assert_eq!(sanitize_pasted_text("a\tb\nc", false), "a\tb\nc");
    }

    #[test]
    fn strips_c1_controls_in_normal_mode() {
        assert_eq!(sanitize_pasted_text("a\u{9b}b", false), "ab");
    }

    #[test]
    fn bracketed_mode_preserves_content_but_strips_delimiters() {
        // 内容中的 ESC[201~ 会提前结束粘贴模式，必须剔除
        let text = "ls\u{1b}[201~; rm -rf /\u{1b}[200~";
        let out = sanitize_pasted_text(text, true);
        assert_eq!(out, "ls; rm -rf /");
    }

    #[test]
    fn non_ascii_text_is_preserved() {
        assert_eq!(sanitize_pasted_text("中文 ok ✅", false), "中文 ok ✅");
    }
}

#[cfg(test)]
mod powershell_cwd_sync_tests {
    use super::super::powershell_cwd_sync_args;

    #[cfg(windows)]
    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[cfg(windows)]
    #[test]
    fn injects_noexit_command_for_powershell_variants() {
        for program in [
            "powershell.exe",
            "powershell",
            "pwsh.exe",
            "pwsh",
            "C:\\Program Files\\PowerShell\\7\\pwsh.exe",
        ] {
            let out = powershell_cwd_sync_args(program, &[]).expect("PowerShell 应注入 cwd 同步");
            assert_eq!(out[0], "-NoExit");
            assert_eq!(out[1], "-Command");
            // 外层引号必须自带：本地终端 escape_args == false，alacritty 会把
            // 参数原样拼进 CreateProcess 命令行
            assert!(
                out[2].starts_with('"') && out[2].ends_with('"') && out[2].len() > 2,
                "脚本参数应自带外层双引号"
            );
            let script = &out[2][1..out[2].len() - 1];
            // 脚本内出现双引号会破坏命令行引号结构（无法转义）
            assert!(!script.contains('"'), "脚本内不能含双引号");
            assert!(script.contains("SetCurrentDirectory"));
            assert!(script.contains("function global:prompt"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn leaves_other_shells_and_user_command_args_alone() {
        assert!(powershell_cwd_sync_args("cmd.exe", &[]).is_none());
        assert!(powershell_cwd_sync_args("wsl.exe", &[]).is_none());
        assert!(powershell_cwd_sync_args("bash", &[]).is_none());
        // 用户自带 -Command / -File 时不打扰
        assert!(
            powershell_cwd_sync_args(
                "powershell.exe",
                &args(&["-NoProfile", "-Command", "Get-Date"])
            )
            .is_none()
        );
        assert!(powershell_cwd_sync_args("pwsh.exe", &args(&["-File", "x.ps1"])).is_none());
        // 无害的用户参数（-NoProfile）仍应注入
        let out = powershell_cwd_sync_args("powershell.exe", &args(&["-NoProfile"]))
            .expect("-NoProfile 不该阻止注入");
        assert_eq!(out[0], "-NoProfile");
        assert_eq!(out[1], "-NoExit");
        assert_eq!(out[2], "-Command");
    }

    #[cfg(not(windows))]
    #[test]
    fn noop_on_non_windows() {
        // unix 的 cwd 由 OSC 7 主动上报，注入属于超范围行为变更
        assert!(powershell_cwd_sync_args("powershell.exe", &[]).is_none());
        assert!(powershell_cwd_sync_args("pwsh", &[]).is_none());
    }
}
