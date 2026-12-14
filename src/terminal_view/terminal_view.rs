//! Terminal view component - Full featured

use std::cell::Cell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, Context, CursorStyle, Entity, EntityInputHandler, EventEmitter, ExternalPaths,
    FocusHandle, Focusable, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Render, ScrollWheelEvent, SharedString, Subscription, Task,
    UTF16Selection, Window, actions, div, point, px,
};
use gpui::{KeyBinding, prelude::*};
use unicode_width::UnicodeWidthStr;

use crate::builtin_commands::executor::CommandResult;
use crate::file_manager::TransferRequest;
use crate::ssh::platform::RemoteOS;
use crate::ssh_view::connect::{Event::Reconnect, ReconnectTarget};
/// Events emitted by TerminalView
#[derive(Clone, Debug)]
pub enum Event {
    /// Terminal process exited - container should close this view
    CloseTerminal,
    /// 子进程退出（带退出状态）
    ProcessExited(i32),
    /// Open a file or directory in the editor or file tree.
    /// `terminal_cwd` is this terminal's working directory: the file-tree
    /// root always equals it, clicked subdirectories only reveal inside it.
    OpenPath {
        path: String,
        line: Option<u32>,
        col: Option<u32>,
        ssh_config: Option<SshConnectionConfig>,
        terminal_cwd: Option<String>,
    },
    /// 发起一次文件传输（由 /scp 等内建命令触发）
    StartTransfer {
        request: TransferRequest,
    },
    /// SSH 重新连接请求
    SshReconnect {
        config: SshConnectionConfig,
    },
    /// 用户要求重试远端 core。由 Panel 重建默认路径，不能切换到旧 SSH。
    RetryRemoteCore,
    /// 远程操作系统已检测到
    RemoteOsDetected {
        os: RemoteOS,
    },
    WorkingDirectoryChanged,
    /// 终端标题变化（可能由前台进程设置）
    TitleChanged,
    /// 后台铃：终端 BEL / 通知到达且本视图未聚焦，
    /// 面板链路据此点亮 tab 的需关注红点。
    BellRangWhileUnfocused,
    /// 前台 CLI agent 的身份或回合状态发生变化。
    ///
    /// 与 [`Terminal::Event::AgentChanged`] 一样有意不带载荷：订阅方通过
    /// [`TerminalView::agent_tab_state`] 现场取「身份 + 状态」的快照，
    /// 避免事件里带一份可能与终端实际状态脱节的副本。
    AgentChanged,
}

impl EventEmitter<Event> for TerminalView {}

/// 远端 core 初次恢复失败后的重拨退避。与机器运行时自己的拨号逻辑一致：
/// 尽快接上刚恢复的网络，同时在长时间离线时保持低请求频率。
const REMOTE_ATTACH_RETRY_MIN: Duration = Duration::from_millis(300);
const REMOTE_ATTACH_RETRY_MAX: Duration = Duration::from_secs(30);
/// 首次远端 attach 前等待一次真实布局的上限。
///
/// attach 会先按客户端尺寸 resize 远端终端，再生成整屏快照。若这里用恢复
/// 文件里的旧网格（窗口改过大小后可能是 126×50），而当前 pane 只有 43 行，
/// 本地 VT 随后会 reflow，把快照顶部几行推进回滚区，表现为恢复后页面整体
/// 下移、标题栏丢失。Herdr 同样在首次 attach 前等待 pane 布局，最多 100ms；
/// 未显示的标签不会布局，超时后仍用保存尺寸继续，不能因此永远不连接。
const REMOTE_ATTACH_LAYOUT_WAIT: Duration = Duration::from_millis(100);

/// ASCII control character for Ctrl+V (SYN - Synchronous Idle)
///
/// 定义在 `terminal` 模块（终端域常量）；此处 re-export 保持
/// `terminal_view::CTRL_V` 旧路径。此前定义在本模块，使 `terminal`
/// 反向 use `terminal_view`，形成 terminal ↔ terminal_view 模块环。
pub use crate::terminal::CTRL_V;

/// IME state for tracking marked (pre-edit) text during composition
pub struct ImeState {
    pub marked_text: String,
}

use alacritty_terminal::selection::SelectionRange;
use alacritty_terminal::term::TermMode;

use crate::agent::{AgentStatus, CLIAgent};
use crate::assets::Icon;
use crate::builtin_commands::{BuiltinCommandManager, resolve_command_line};
use crate::components::input::{EditorInput, InputEvent, InputState};
use crate::ssh::SshConnectionConfig;
use crate::ssh::config::SshGlobalConfig;
use crate::ssh_view::SshConnectView;
use crate::ssh_view::picker::ShowSshPicker;
use crate::terminal::mappings::keys::to_esc_str;
use crate::terminal::terminal::{Event as TerminalEvent, LinkHits, Terminal};
use crate::terminal_view::blink_cursor::BlinkCursor;
use crate::terminal_view::terminal_element::{
    FlattenedRenderCache, RowRenderCache, TerminalElement,
};
use crate::terminal_view::terminal_scrollbar::TerminalScrollbar;
use crate::theme::ActiveTheme;
use crate::workspace::session_state::TerminalSessionState;

// Define terminal actions
actions!(
    terminal,
    [Copy, Paste, Clear, SelectAll, StartSearch, DismissSearch]
);
const CONTEXT: &str = "Terminal";
/// 有选区时的终端上下文（**绑定侧**字符串）。
///
/// 由 `KeyBindingContextPredicate` 解析（支持 `&&`），只在 render 把
/// `selection` 追加进元素上下文时命中；挂到元素上的上下文走的是另一套
/// 解析器（`KeyContext::parse`），所以那里不能直接复用这个字符串。
/// 仅非 macOS 的 Ctrl+C 绑定使用（macOS 用 `cmd-c` 无条件复制）。
#[cfg(not(target_os = "macos"))]
const SELECTION_CONTEXT: &str = "Terminal && selection";

/// Cursor blink policy. Mirrors Zed's `TerminalBlink` setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TerminalBlink {
    /// Never blink the cursor, regardless of what the application asks for.
    Off,
    /// Always blink the cursor.
    On,
    /// Default. Do not blink unless the running application explicitly
    /// enables blinking via DEC private mode `?12h` or CSI `Ps SP q`.
    #[default]
    TerminalControlled,
}
const SCROLLBAR_VISIBLE_AFTER_SCROLL: Duration = Duration::from_secs(2);
const TAB_LABEL_DEBOUNCE_DELAY: Duration = Duration::from_millis(100);
/// 本地 shell 进程 cwd 后台查询缓存的 TTL（见 `TerminalView::local_process_cwd`）。
/// 仅 unix：lsof 贵需要节流；windows 的 PEB 读微秒级不走 TTL，每次调用直接刷新。
#[cfg(not(windows))]
const PROCESS_CWD_TTL: Duration = Duration::from_secs(2);

/// WSL cwd 轮询的「输出静默窗口」。
///
/// 每次轮询都要进发行版起一个 `wsl.exe`（扫 `/proc/*/environ`），所以不能跟着
/// 输出走——长输出（`ls -R`、编译日志）期间 cwd 并不会变，扫了纯属浪费。改成
/// **尾沿**防抖：只要还在出字就把窗口往后推，输出停下来才真扫一次。`cd foo`
/// 回车 → 回显与新提示符到齐 → 静默 250ms → 扫一次 → 文件树换根。
const WSL_CWD_QUIET_DELAY: Duration = Duration::from_millis(250);

/// 拖拽选择边缘自动滚动：指针距视口上下边缘小于此行数时激活。
const SELECTION_AUTOSCROLL_EDGE_LINES: f32 = 1.5;
/// 边缘自动滚动周期。过快会在高频终端上产生过多重绘，过慢则滚动不连贯。
const SELECTION_AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(50);

// Scroll velocity tracking constants
const SCROLL_VELOCITY_WINDOW_SIZE: usize = 3;
const SCROLL_MULTIPLIER_BASE: f32 = 3.0;
const SCROLL_MULTIPLIER_MAX: f32 = 8.0;
const SCROLL_VELOCITY_SCALE: f32 = 2000.0;

// Scrollbar thumb animation duration (seconds)
const SCROLLBAR_ANIMATION_DURATION: f32 = 0.15;

/// 输出驱动的重绘合并间隔。
///
/// 16ms ≈ 60fps：一帧最多画一次，再快也看不出来，但每帧都重绘会让渲染
/// 线程被请求淹没（实测 nvim 滚动时 CPU 冲到 400%+，界面反而卡死）。
const OUTPUT_REPAINT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(16);

/// 被合并掉的那一帧还要等多久才补画。
///
/// `pending_output_repaint_at` 记的是**上一次真正 notify 的时刻**，所以
/// 下一个允许重绘的点是 `last + OUTPUT_REPAINT_INTERVAL`，不是 `now + 间隔`。
///
/// 用整段间隔会把这个节拍系统性推迟：每次合并都要多等「距上次重绘已经
/// 过去的那一小段」，稳态输出下的帧间隔于是在 16ms 与 16+Δt 之间来回跳
/// （Δt 常是 3–8ms）——画面不是慢，是**不匀**，观感就是滚动时一顿一顿。
///
/// 下限 1ms 只防 `busy-loop`：到点后 `pending_output_repaint_at` 会被刷新，
/// 正常不会连续命中 0。
fn output_repaint_wait(now: Instant, last: Instant) -> std::time::Duration {
    const MIN: std::time::Duration = std::time::Duration::from_millis(1);
    let elapsed = now.saturating_duration_since(last);
    OUTPUT_REPAINT_INTERVAL.saturating_sub(elapsed).max(MIN)
}

/// BEL 视觉闪烁总时长（毫秒）：视区边缘呼吸式高亮，随后自然衰减。
const BELL_FLASH_MS: u64 = 350;

/// 搜索防抖窗口（毫秒）：输入停顿 / 终端停止输出后才重算命中集。
const SEARCH_DEBOUNCE_MS: u64 = 150;

/// 内容漂移触发重算的节流窗口（毫秒）。持续输出时最坏每此间隔重算一次，
/// 避免每帧调度堆积出几十个后台扫描任务（Task drop 不会取消已排队的任务）。
const SEARCH_DRIFT_THROTTLE_MS: u64 = 400;

/// 终端视图的键位表。
///
/// 抽成独立函数：`init` 之外，测试也要按同一张表断言 Ctrl+C / Ctrl+V 的
/// 平台语义（见本文件测试 `ctrl_c_copies_only_with_selection`）。
fn terminal_key_bindings(cx: &gpui::App) -> Vec<KeyBinding> {
    // macOS 走上面的平台无关绑定，不会向 `bindings` 追加任何项。
    #[cfg_attr(target_os = "macos", allow(unused_mut))]
    let mut bindings = vec![
        crate::keymap::binding("cmd-c", Copy, Some(CONTEXT), cx),
        crate::keymap::binding("cmd-v", Paste, Some(CONTEXT), cx),
        // 全选：macOS 用 cmd-a；其他平台用 ctrl-shift-a（ctrl-a 是 shell
        // 的行首快捷键，不能占用）。
        #[cfg(target_os = "macos")]
        crate::keymap::binding("cmd-a", SelectAll, Some(CONTEXT), cx),
        #[cfg(not(target_os = "macos"))]
        crate::keymap::binding("ctrl-shift-a", SelectAll, Some(CONTEXT), cx),
        #[cfg(target_os = "windows")]
        crate::keymap::binding("ctrl-k", ShowSshPicker, Some(CONTEXT), cx),
        #[cfg(not(target_os = "windows"))]
        crate::keymap::binding("cmd-k", ShowSshPicker, Some(CONTEXT), cx),
        // 回滚区搜索：macOS 用 cmd-f，其他平台 ctrl-shift-f
        //（ctrl-f 是 shell 的 forward-char，不能占用）。
        #[cfg(target_os = "macos")]
        crate::keymap::binding("cmd-f", StartSearch, Some(CONTEXT), cx),
        #[cfg(not(target_os = "macos"))]
        crate::keymap::binding("ctrl-shift-f", StartSearch, Some(CONTEXT), cx),
        // Escape 关闭搜索浮层（仅在搜索激活时消费，其余时候传播给 shell）
        crate::keymap::binding("escape", DismissSearch, Some(CONTEXT), cx),
    ];

    // Windows / Linux：Windows Terminal 惯用组合键。
    //
    // 平台修饰键语义：`cmd` 在 Windows / Linux 上解析为平台键（⊞ / Super），
    // 只有 macOS 的键盘才真的产出 `cmd`。此前只有上面的 `cmd-c` / `cmd-v`，
    // 于是在 Windows 上 Ctrl+C / Ctrl+V 从来没有命中的绑定：Ctrl+C 落到
    // `on_key_down` → `to_esc_str`（发 0x03 能中断进程，但没有复制选区的
    // 快捷键），Ctrl+V 发的是 0x16（SYN，任何 shell 都不会把它当粘贴）。
    //
    // `ctrl-c` 刻意只挂在 `Terminal && selection`：有选区才复制；无选区时
    // 没有绑定命中，按键继续走 `on_key_down` → `to_esc_str` → `0x03` 中断
    // 前台进程。若在这里无条件绑定 Copy，Ctrl+C 将永远无法中断进程。
    #[cfg(not(target_os = "macos"))]
    {
        bindings.push(crate::keymap::binding(
            "ctrl-c",
            Copy,
            Some(SELECTION_CONTEXT),
            cx,
        ));
        bindings.push(crate::keymap::binding(
            "ctrl-shift-c",
            Copy,
            Some(CONTEXT),
            cx,
        ));
        bindings.push(crate::keymap::binding(
            "ctrl-insert",
            Copy,
            Some(CONTEXT),
            cx,
        ));
        bindings.push(crate::keymap::binding("ctrl-v", Paste, Some(CONTEXT), cx));
        bindings.push(crate::keymap::binding(
            "ctrl-shift-v",
            Paste,
            Some(CONTEXT),
            cx,
        ));
        bindings.push(crate::keymap::binding(
            "shift-insert",
            Paste,
            Some(CONTEXT),
            cx,
        ));
    }

    bindings
}

pub fn init(cx: &mut App) {
    // Bind keyboard shortcuts
    crate::keymap::bind(cx, terminal_key_bindings(cx));

    // Windows：把「默认发行版名」提前在后台问好。
    //
    // `TerminalSessionState::file_tree_target` 要用它把 Linux 路径翻成 UNC，而那个
    // 查询要起一个 `wsl.exe`（几百毫秒，冷启动发行版更久）。虽然结果有
    // `OnceLock` 缓存，但**首次**调用发生在 UI 线程上（文件树订阅 TitleChanged），
    // 于是第一个 WSL 标签页会卡一下。启动时预热掉这次查询。
    #[cfg(windows)]
    {
        let background = cx.background_executor().clone();
        cx.spawn(async move |_cx| {
            background
                .spawn(async { crate::utils::wsl::default_distro() })
                .await;
        })
        .detach();
    }
}

/// 广播消息 - 广播组内同步的内容。
///
/// - `Raw`：原始终端输入字节（普通 shell 输入），接收方直接写入 PTY。
/// - `BuiltinSync`：内建命令缓冲的最新状态（文本 + 光标 + 浮层折叠），接收方据此镜像显示。
/// - `BuiltinEnd`：内建命令输入结束（Ctrl+C 取消 / 提交后清理），接收方同步清空本地镜像。
/// - `BuiltinCommand`：内建命令整行（如 `/scp ...`），接收方在各自上下文静默执行。
#[derive(Clone, Debug)]
pub enum BroadcastMsg {
    Raw(Vec<u8>),
    BuiltinSync {
        text: String,
        cursor: usize,
        dismissed: bool,
    },
    BuiltinEnd,
    BuiltinCommand(String),
}

/// 广播输入回调类型 - 用于将输入广播给其他终端
pub type BroadcastInputCallback = Box<dyn Fn(BroadcastMsg)>;

/// 广播回环抑制作用域守卫。
///
/// 构造时把标志置为 `true`，在作用域结束时（**包括 panic unwind**）复位为 `false`。
/// 用于广播接收逻辑（静默执行内建命令 / 镜像内建输入）期间抑制再次广播，避免回环。
///
/// 之所以不用「手动置 true、结尾置 false」而改用守卫：后者若中间 panic，
/// `broadcast_suppressed` 会永久停留在 `true`，导致该面板后续所有广播被静默吞掉且无任何报错。
///
/// 持有 `Rc<Cell<bool>>` 而非 `&mut bool`：守卫需要与 `self` 上的其它 `&mut self`
/// 方法调用共存，直接借用字段会产生别名冲突；共享所有权的内部可变性容器是安全做法。
struct BroadcastSuppressionGuard {
    flag: Rc<Cell<bool>>,
}

impl BroadcastSuppressionGuard {
    fn new(flag: &Rc<Cell<bool>>) -> Self {
        flag.set(true);
        Self {
            flag: Rc::clone(flag),
        }
    }
}

impl Drop for BroadcastSuppressionGuard {
    fn drop(&mut self) {
        self.flag.set(false);
    }
}

/// 内建命令执行模式。
///
/// - `Interactive`：正常交互提交，发射 UI 事件、弹 Toast。
/// - `Silent`：广播接收方（目标面板），静默执行：不弹 Toast、冲突策略降级
///   （避免弹冲突对话框），其余行为与 Interactive 一致。
#[derive(Clone, Copy, PartialEq, Eq)]
enum BuiltinExecMode {
    Interactive,
    Silent,
}

/// 当前鼠标悬停的可点击链接信息。
#[derive(Clone, Debug, PartialEq)]
pub struct HoveredLink {
    pub kind: HoveredLinkKind,
    pub url: SharedString,
    pub row: usize,
    pub start_col: usize,
    pub end_col: usize,
    /// Resolved absolute path for file links (local path or remote path).
    pub resolved_path: Option<String>,
    pub line: Option<u32>,
    pub col: Option<u32>,
    pub ssh_config: Option<SshConnectionConfig>,
}

/// Hovered link kind. Hit-test priority: `OscHyperlink > Url > FilePath`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoveredLinkKind {
    /// Regex-detected `http(s)` URL.
    Url,
    /// Explicit OSC8 hyperlink (`file://` or `http(s)`).
    OscHyperlink,
    /// Inferred file path (`ls` output, `file:line:col`).
    FilePath,
}

/// 链接命中测试的「上一格」记忆：同一格、且终端内容/视口/布局都没变时，
/// 直接复用上一次的三种链接候选，避免每次 mousemove 都重建软换行链。
struct LinkHitMemo {
    row: usize,
    col: usize,
    /// 终端内容代次（有输出即 +1）。
    generation: u64,
    /// 视口滚动偏移：滚动不改内容，但同一 (row, col) 下的网格行会整体平移。
    display_offset: usize,
    /// 布局尺寸：resize 会重排网格，命中必须跟着失效。
    cols: usize,
    rows: usize,
    hits: LinkHits,
}

fn decode_pct_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Extract a local absolute path from an OSC8 `file://` URI.
/// `file:///etc/hosts` / `file://localhost/etc/hosts` → `/etc/hosts`.
fn parse_file_uri_local_path(uri: &str) -> Option<std::path::PathBuf> {
    let trimmed = uri.trim();
    // `get(..7)` 而非 `&trimmed[..7]`：OSC8 内容完全由终端输出控制，
    // 首部含多字节字符时字节切片会 panic。
    if !trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("file://"))
    {
        return None;
    }
    let rest = &trimmed[7..];
    // Split `host/path`; empty/localhost host means local path.
    let path = {
        let idx = rest.find('/')?;
        &rest[idx..]
    };
    let decoded = decode_pct_path(path);
    if !decoded.starts_with('/') {
        return None;
    }
    Some(std::path::PathBuf::from(decoded))
}

/// Extract a remote absolute path from an OSC8 `file://` URI.
/// The host part is the *remote* host by construction (bytes came from SSH).
fn parse_file_uri_remote_path(uri: &str) -> Option<String> {
    parse_file_uri_local_path(uri).map(|p| p.to_string_lossy().to_string())
}

/// 终端滚动区搜索状态（由 Cmd-F / Ctrl-Shift-F 激活）。
///
/// - `matches` 为 grid 绝对坐标命中集（后台线程比对产出）；
/// - 元素在 prepaint 阶段按当前 display_offset 映射到视口行并绘制高亮，
///   因此滚动无需重算（视口行映射每帧重算）；
/// - 命中集是**快照**：终端继续输出会让 grid 绝对坐标整体漂移，
///   由 `TerminalView::search_generation` 比对内容代次后触发重算。
#[derive(Default)]
pub struct TerminalSearchState {
    /// 搜索浮层是否展开（激活）
    pub active: bool,
    /// 搜索词（已去除首尾空白）
    pub query: String,
    /// 全部命中（行序从旧到新）
    pub matches: Vec<crate::terminal::terminal::SearchMatch>,
    /// 当前命中索引（matches 下标）
    pub active_index: usize,
}

impl TerminalSearchState {
    /// 当前命中的 grid 坐标（无命中返回 None）。
    pub fn active_match(&self) -> Option<&crate::terminal::terminal::SearchMatch> {
        self.matches.get(self.active_index)
    }
}

/// 本地 shell 进程 cwd 的后台刷新缓存。
///
/// 查询走 PEB 读（windows）/ lsof / /proc 子进程（unix，单次几十至几百
/// 毫秒），不能在 UI 线程执行：按键（内建命令补全）、标签刷新、拖拽等
/// 路径只读缓存，由 [`TerminalView::local_process_cwd`] 在后台线程刷新。
#[derive(Default)]
struct ProcessCwdCache {
    /// 最近一次后台查询结果
    cwd: Option<PathBuf>,
    /// 最近一次查询时间（含无 pid / 失败，避免重复 spawn）
    checked_at: Option<Instant>,
    /// 后台查询进行中（同时只允许一个）
    refresh_in_flight: bool,
    /// 「过期后唤醒补查」已排期（见 `TerminalView::schedule_process_cwd_recheck`）。
    /// 与 `refresh_in_flight` 一样是防抖位：同一时刻至多一个唤醒任务。
    recheck_scheduled: bool,
}

/// 本地前台 agent 的后台检测节流。
///
/// 与 [`ProcessCwdCache`] 的区别在于**不存结果**：检测结论直接写进
/// `Terminal`（`apply_detected_agent`），那里才是 agent 身份与回合状态的
/// 唯一真源，tab 图标走的 `agent_tab_state()` 也是从 `Terminal` 取。
/// 这里只留节流所需的两项——存一份副本只会多一个可能与真源脱节的地方。
///
/// 之所以还需要这个 struct 而不是散落两个字段：TTL 与 in-flight 是同一件
/// 事的两个面（「最近查过没有」/「正在查」），放一起不容易用错。
///
/// 仅 unix：前台 agent 检测要 `tcgetpgrp`（`Terminal::detect_agent_for_local`
/// 本身是 `#[cfg(unix)]`）。
#[cfg(unix)]
#[derive(Default)]
struct ForegroundAgentCache {
    /// 最近一次检测时间。含「查不了」的结果——那也是一次有效的轮询，
    /// 记下来才能避免同一秒内反复 spawn 后台任务。
    checked_at: Option<Instant>,
    /// 后台检测进行中（同时只允许一个）
    refresh_in_flight: bool,
}

/// 终端事件订阅所处的连接阶段。
///
/// 三处订阅大部分事件处理完全一致，只有 `Wakeup` / `SelectionsChanged`
/// 依赖本地终端、首次 SSH 连接或重连后的差异；用枚举把这些差异显式列在
/// 统一分发函数里，避免三份事件匹配分支各自漂移。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalEventSource {
    Local,
    SshConnecting,
    SshReconnected,
}

pub struct TerminalView {
    terminal: Entity<Terminal>,
    terminal_subscription: Option<Subscription>,
    working_directory: Option<PathBuf>,
    ssh_config: Option<SshConnectionConfig>,
    /// 用户是否显式选择了旧 SSH 兼容模式。
    legacy_ssh: bool,
    /// 本地终端以指定命令启动时保存的命令（如 wsl.exe / powershell.exe），用于会话重连
    command: Option<String>,
    /// 与 `command` 配套的启动参数，用于会话重连
    command_args: Vec<String>,
    focus_handle: FocusHandle,
    /// Drives cursor blink on/off. `visible()` is the final signal
    /// consumed by the element.
    blink_manager: Entity<BlinkCursor>,
    /// Subscriptions that must stay alive for the blink manager to fire
    /// repaints and the focus in/out hooks to run.
    _blink_subscriptions: Vec<Subscription>,
    /// Current blink policy. See `TerminalBlink`.
    blink_setting: TerminalBlink,
    /// Whether the running application currently wants the cursor to blink
    /// (set via DEC private mode `?12` or CSI `Ps SP q`).
    app_requests_blink: bool,
    /// Track previous focus state so we can only react on edges.
    was_focused: bool,
    title: SharedString,
    selecting: bool,
    /// 拖拽选择时的边缘自动滚动方向：+1 = 向上滚入 scrollback，
    /// -1 = 向下滚回最新内容，None = 未激活。
    /// 由鼠标移动事件更新，由 `selection_autoscroll_task` 周期性消费。
    selection_autoscroll_direction: Option<i32>,
    /// 边缘自动滚动周期任务（约 50ms/次）。拖拽结束或鼠标离开
    /// 边缘区域时置 None 取消。
    selection_autoscroll_task: Option<Task<()>>,
    /// IME composition state for CJK input methods
    ime_state: Option<ImeState>,
    /// DeepTerm 内置命令管理器
    builtin_command_manager: BuiltinCommandManager,
    /// `/scp` 主机候选的磁盘配置缓存（加载时刻 + 快照）。
    /// 避免在 `/scp` 输入期间每个按键都读盘解析 ssh.json；短 TTL 兼顾
    /// 「新建/修改连接后尽快可见」。
    scp_hosts_cache: Option<(std::time::Instant, Vec<crate::ssh::SshConnectionConfig>)>,
    /// 广播输入回调 - 当终端输入需要广播给其他终端时使用
    broadcast_callback: Option<BroadcastInputCallback>,
    /// 应用远端同步的内建命令缓冲期间置位，阻止 mutate_builtin_command 再次广播（防回环）。
    /// 使用 `Rc<Cell<bool>>` 以便与 `&mut self` 方法共存（见 BroadcastSuppressionGuard）。
    broadcast_suppressed: Rc<Cell<bool>>,
    /// Pending scrollbar hide task - prevents spawning a new timer every render frame
    scrollbar_hide_task: Option<Task<()>>,
    /// Scroll timestamp used for the currently scheduled hide task.
    scrollbar_hide_scheduled_at: Option<Instant>,
    /// 等待"该换动画帧了"的定时任务；到点唤醒一次重绘。
    ///
    /// 复用任务而不是每帧 spawn：动画活跃期间每帧都会走到调度点，不缓存任务
    /// 会以帧率泄漏定时任务。
    kitty_animation_task: Option<Task<()>>,
    /// SSH 连接进度视图 - 在连接建立期间覆盖终端内容
    ssh_connect_view: Option<Entity<SshConnectView>>,
    /// SSH 连接视图订阅 - 用于取消订阅重新连接事件
    ssh_connect_subscription: Option<Subscription>,
    /// SSH 连接视图隐藏任务 - 用于取消延迟隐藏任务
    ssh_connect_hide_task: Option<Task<()>>,
    /// 当前视图绑定的 daemon 会话。先行建视图时为空，attach 成功后装入；
    /// 断线重挂会在同一个句柄里替换 channel。
    attached_session: Option<crate::daemon::session::SessionHandle>,
    /// 每次发起远端 attach 递增；迟到的旧结果据此丢弃，不能覆盖新连接。
    remote_attach_generation: u64,
    /// 检测到的远程操作系统（仅对SSH终端有意义）
    remote_os: Option<RemoteOS>,
    cached_working_directory: Option<String>,
    /// 本地 shell 进程 cwd（后台线程刷新，UI 路径只读）
    process_cwd: ProcessCwdCache,
    /// WSL 标签页的 **Linux 侧** cwd（/home/you/...）。
    ///
    /// 与 process_cwd 分开：那个存的是 Windows 进程 cwd，对 WSL 没有意义
    /// （见 current_local_working_directory）。
    wsl_cwd: Option<String>,
    /// [`Self::poll_wsl_cwd`] 的静默窗口：全程只留一个计时任务，
    /// 靠 [`Self::wsl_scan_seq`] 判断「睡的这一觉里有没有被打断」。
    ///
    /// GPUI 的 `Task` 被 drop 只是 detach（见 `search_request_id` 的注释），
    /// 所以重置窗口既不能靠丢任务，也不能每戳一次就 spawn 一个（刷屏时会攒
    /// 出几百个）。任务醒来比对序号：变了就重睡一轮，没变才去扫描。
    wsl_scan_task: Option<Task<()>>,
    /// 每次输出把 `poll_wsl_cwd` 打进来的「戳」计数，供上面的计时器比对。
    wsl_scan_seq: u64,
    /// 一次 `/proc` 扫描正在后台跑（防重入）。
    wsl_scan_in_flight: bool,
    /// 扫描期间又来了新输出：跑完立刻再扫一次，免得漏掉最后一次 `cd`。
    wsl_scan_again: bool,
    /// 本地前台 agent（后台线程检测，UI 路径只读）
    #[cfg(unix)]
    foreground_agent: ForegroundAgentCache,
    pending_remote_cwd_restore: Option<String>,
    /// 当前鼠标悬停的可点击链接（仅在按住 Cmd/Ctrl 时有效）
    pub hovered_link: Option<HoveredLink>,
    /// 最近一次链接命中测试的输入与结果（见 [`LinkHitMemo`]）。
    link_hit_memo: Option<LinkHitMemo>,
    /// 滚动区搜索状态（Cmd-F 激活）
    pub search: TerminalSearchState,
    /// 搜索输入框实体（打开搜索时创建；None = 从未打开）
    search_input: Option<Entity<InputState>>,
    /// 搜索输入 Change 订阅（重算命中集）
    _search_input_subscription: Option<Subscription>,
    /// 搜索任务：150ms 防抖 → 主线程抓快照 → 后台线程比对 → 回主线程落地。
    /// 只保留最新一个（旧任务的回写会因 request id 过期被丢弃）。
    search_task: Option<Task<()>>,
    /// 后台搜索请求序号：每次调度 +1，回写时校验，丢弃过期结果
    /// （GPUI 的 Task 被 drop 只是 detach，旧任务仍会跑完）。
    search_request_id: u64,
    /// 上次重算命中集时的终端内容代次。内容变化（终端有输出 / scrollback
    /// 滚动）会让命中集的 grid 绝对坐标整体漂移，据此触发重算。
    search_generation: u64,
    /// 上次因「内容变化」而调度重算的时刻。
    ///
    /// GPUI 的 `Task` 被 drop 只是 detach（旧任务仍会跑完），持续输出时若每帧
    /// 都调度，会堆积出几十个全量扫描任务。这里对内容变化路径做节流：
    /// 用户改词则立即调度（见 `schedule_search_recompute` 的调用处重置）。
    search_last_schedule: Option<Instant>,
    /// 文件悬停的存在性校验缓存：`Cmd` 按住划过同一文件时避免每个
    /// mousemove 都做一次 `metadata` syscall。短 TTL（新建/删除文件后
    /// 最多延迟片刻即刷新），有界防止无限增长。
    file_hover_stat_cache: std::collections::HashMap<PathBuf, (bool, Instant)>,
    /// Per-row render cache, indexed by viewport row (0 = top).
    pub row_render_cache: Vec<RowRenderCache>,
    /// Flattened render data reused across frames when nothing changed.
    pub flattened_render_cache: FlattenedRenderCache,
    /// Last theme id used to build row cache.
    ///
    /// 字号 / 行高 / 列数等度量变化不在此列：`TerminalElement::prepaint` 另有
    /// `RenderMetricsSignature` 比对，度量一变就整体清空行缓存。
    pub cached_theme_id: Option<String>,
    /// 最近一次灌入 Terminal.colors 的主题 id（OSC 颜色查询闭环）。
    applied_theme_id: Option<String>,
    /// Last selection range used to build row cache.
    pub cached_selection_range: Option<SelectionRange>,
    /// Last mouse mode state used to build row cache.
    pub cached_selection_mouse_mode: bool,
    // ── Render scratch buffers ──────────────────────────────────────────────
    // Reused across frames in `prepaint` to avoid per-frame allocations when
    // copying out the terminal's dirty-row / dirty-row-bound snapshots. These
    // are only read (never mutated) after being filled each frame.
    pub scratch_dirty_rows: Vec<bool>,
    pub scratch_dirty_row_bounds: Vec<Option<(usize, usize)>>,
    /// Kitty 图像纹理缓存（跨帧复用）。
    ///
    /// 放在视图而非元素上：元素是每次 `render` 新建的临时对象，缓存必须
    /// 跨帧存活才有意义。内容代际不变时复用同一张 `RenderImage`，避免每帧
    /// 对大图做 RGBA→BGRA 的全量重写。见 [`crate::terminal::kitty::render`]。
    pub kitty_image_cache: crate::terminal::kitty::render::ImageCache,
    /// Kitty image generation at the last texture-cache prune. Idle frames
    /// must not take the storage lock and walk the cache again.
    pub(crate) kitty_prune_generation: u64,
    /// Kitty 动画帧的时钟与唤醒调度。
    ///
    /// GPUI 只在有变化时重绘，不像专用终端渲染器那样每 vsync 都驱动一遍
    /// 动画，所以这里记住"下次该换帧的时刻"，只有到点才请求重绘——否则
    /// 只要有动画在跑，`render` 就会自己把自己无限地重新调度下去。
    pub kitty_animation_clock: crate::terminal::kitty::AnimationClock,
    // ── Cursor animation ────────────────────────────────────────────────────
    /// 光标弹簧动画状态（四角独立弹簧 + 形状 morph + 滚动同步）。
    ///
    /// 与行缓存 / Kitty 缓存同处视图上：元素是每帧新建的临时对象，
    /// 弹簧必须跨帧存活才有意义。元素在 prepaint 里借它推进一帧。
    pub cursor_animator: crate::components::cursor_animation::CursorAnimator,
    // ── Scrollbar thumb animation ───────────────────────────────────────────
    /// Current animated thumb Y offset (relative to track top).
    pub scrollbar_thumb_y: Pixels,
    /// Target thumb Y offset for the ongoing animation.
    scrollbar_target_y: Pixels,
    /// Thumb Y offset at animation start.
    scrollbar_anim_from_y: Pixels,
    /// Animation start instant.
    scrollbar_anim_start: Instant,
    /// Whether a thumb-position animation is currently running.
    scrollbar_animating: bool,
    /// 上一次因输出而请求重绘的时刻（见 `OUTPUT_REPAINT_INTERVAL`）。
    pending_output_repaint_at: Option<Instant>,
    /// 为"被合并掉的那一帧"排的补帧任务。
    output_repaint_task: Option<gpui::Task<()>>,
    // ── Scroll velocity tracking ────────────────────────────────────────────
    /// Instant of the last scroll-wheel event (for velocity calculation).
    last_scroll_instant: Instant,
    /// Sliding window of recent scroll velocities (pixels / second).
    recent_scroll_velocities: VecDeque<f32>,
    /// Last scroll direction: -1 = up, 1 = down, 0 = none.
    last_scroll_direction: i32,
    // ── Toast notification ─────────────────────────────────────────────────
    /// 当前显示的 Toast 消息（错误提示等）
    toast_message: Option<String>,
    /// Toast 自动隐藏任务
    toast_hide_task: Option<Task<()>>,
    /// 信息型 Toast（OSC 9/777 通知）：(标题, 正文)，与错误 Toast 分离。
    info_toast: Option<(String, String)>,
    /// 信息 Toast 自动隐藏任务
    info_toast_hide_task: Option<Task<()>>,
    /// agent 计时器：驱动打断宽限窗与静默过期（见
    /// `Terminal::settle_agent_interrupt` / `expire_stale_agent`）。
    ///
    /// 只在有待办事项时存在（`Terminal::has_pending_agent_timers`），到点跑完
    /// 就清掉自己；静止的 agent 不会让渲染循环空转。第二个字段是**计划醒来的
    /// 时刻**：更早的待办（比如用户按了 Esc）出现时要撤掉旧任务重排。
    agent_timer_task: Option<(Task<()>, Instant)>,
    /// 上一次上报给宿主的「正在输出」判定（见
    /// [`crate::terminal::AGENT_STREAM_WINDOW`]）。
    ///
    /// 只在边沿发事件：输出是高频的，每个 chunk 都发一次 `AgentChanged`
    /// 会让整条 panel → workspace → tab 链白重绘上千次。
    agent_streaming_reported: bool,
    // ── Bell visual flash ─────────────────────────────────────────────────
    /// 最近一次 BEL 到达时刻：驱动视区边缘的短促视觉闪烁。
    /// `None` 或距今超过 [`BELL_FLASH_MS`] 时不绘制。
    bell_flash_at: Option<Instant>,
    /// 闪烁自动结束任务（到点清 bell_flash_at 并重绘）
    bell_flash_task: Option<Task<()>>,
    /// 上一次 BEL 时刻（限频，防止快速连环铃把闪烁刷成频闪）。
    last_bell_at: Option<Instant>,
    // ── Tab label tracking ─────────────────────────────────────────────────
    /// 上一次计算出的 tab 标签，用于检测是否需要更新
    last_tab_label: Option<String>,
    /// Tab 标签防抖：延迟计算任务
    tab_label_debounce_task: Option<Task<()>>,
    /// Tab 标签是否需要在防抖触发后重新计算
    tab_label_pending: bool,
    // ── Hook 安装引导 ──────────────────────────────────────────────────────
    /// 本次进程里**已经问过**的 agent 集合。
    ///
    /// **按 agent 记**（用户明确要求），不能用一个 bool 了事：Claude 与 CodeBuddy
    /// 各自弹不同的窗，共用一个标志会让「先跑了 CodeBuddy」把 Claude 的安装引导
    /// 永久吞掉——用户明明还没被问过要不要装 Claude 的 hook。
    ///
    /// **只存内存、不落盘**（用户明确要求）：用户选「暂不」后本次进程不再骚扰，
    /// 但关掉 deepterm 重开就会再问一次。这是刻意的——安装状态可能在两次运行
    /// 之间被用户自己改掉（换机器、重装 agent），落盘记「已问过」会让引导
    /// 永久失效且用户无从恢复。
    hook_prompt_answered: std::collections::HashSet<CLIAgent>,
    /// 该 agent 的 hook 是否已装（最近一次读取配置文件得出的结论）。
    ///
    /// `None` = 还没查过。查过之后缓存，避免每次 `AgentChanged` 都读盘——
    /// 那是热路径（agent 干活时每个工具调用都会发事件）。
    /// 「该 agent 的上报机制装了没」的缓存，**按 agent 分别记**。
    ///
    /// 三个 agent 装的是三个不同文件，共用一个布尔会把它们互相污染。
    /// `None`（key 不存在）＝还没查过。
    hook_installed_checked: std::collections::HashMap<CLIAgent, bool>,
    /// 正在后台查「装了没」的 agent。
    ///
    /// 判定要读盘（远程还要开 SFTP 会话），所以走后台线程；这个集合防止同一
    /// agent 被重复派活——`AgentChanged` 在 agent 干活时每个工具调用都发。
    hook_install_checks_in_flight: std::collections::HashSet<CLIAgent>,
    /// 本视图所在窗口的句柄，「装 hook」提示要用**系统原生弹窗**（NSAlert）。
    ///
    /// GPUI 的 `Window::prompt` 必须拿得到 `&mut Window`，而本视图的事件订阅
    /// 回调（`AgentChanged`）里没有 window，只有 render 时才有——所以 render
    /// 时把句柄记下来。`None` = 还没渲染过；此时跳过提示即可，下一次
    /// `AgentChanged` 会重试（「已问过」在真正弹窗时才记，见
    /// `maybe_prompt_hook_install`）。
    window_handle: Option<gpui::AnyWindowHandle>,
    /// CodeBuddy 的「暂不支持」提示框。
    ///
    /// 安装提示已改成系统弹窗（不需要实体），这个保留应用内弹窗：它没有
    /// 安装按钮，只是长解释文案，系统弹窗放不下也不合适。
    hook_unsupported_modal: Entity<crate::components::modal::ModalState>,
}

/// SSH 连接状态检查结果
enum SshCheckOutcome {
    Connected,
    Failed(String),
    Pending,
}

impl SshCheckOutcome {
    fn check(terminal: &Entity<Terminal>, cx: &App) -> Self {
        let term = terminal.read(cx);
        if term.is_ssh_connected() {
            SshCheckOutcome::Connected
        } else if term.is_ssh_failed() {
            SshCheckOutcome::Failed(
                term.ssh_error_message()
                    .unwrap_or_else(|| "Unknown error".to_string()),
            )
        } else {
            SshCheckOutcome::Pending
        }
    }
}

/// 浮窗垂直锚点：贴住光标的哪一边。
///
/// 当光标在窗口顶部、下方有空间时用 `Top`，浮窗顶端贴近光标，列表向下展开；
/// 当光标在窗口底部、上方有空间时用 `Bottom`，浮窗底端贴近光标，列表从下往上增长。
/// 这两种锚点都保证「靠近光标的一边」始终贴合光标行。
use crate::builtin_commands::OverlayAnchor;

/// 用磁盘上的当前配置替换调用方手里那份可能过期的快照。
///
/// 恢复会话时传进来的是 `session_state.json` 里存的 config 副本（见
/// `Panel::from_session_state`）。那份副本是保存会话那一刻的快照，用户之后在
/// Host 表单里改的任何东西（端口转发规则、超时、昵称…）都不在里面。表现就是
/// 「明明配了端口转发，恢复出来的终端却不建隧道」——规则被旧快照悄悄丢掉了。
///
/// 按 id 回查：查到就用当前配置（保留用户最新的规则），查不到（主机已删、或
/// 从未保存过的临时连接）才退回快照——「连得上」优先于「参数最新」。
///
/// 抽成自由函数是为了能直接测：这是纯数据决策，不需要窗口或连接。
fn resolve_current_ssh_config(
    snapshot: &crate::ssh::SshConnectionConfig,
    saved: &[crate::ssh::SshConnectionConfig],
) -> crate::ssh::SshConnectionConfig {
    let mut resolved = match saved.iter().find(|current| current.id() == snapshot.id()) {
        Some(current) => {
            if current.port_forwards != snapshot.port_forwards {
                log::info!(
                    "SSH: 采用磁盘上的最新配置（转发规则 {} 条，会话快照里 {} 条）",
                    current.port_forwards.len(),
                    snapshot.port_forwards.len()
                );
            }
            current.clone()
        }
        None => snapshot.clone(),
    };
    // 传输选择只存在于内存（`use_system_proxy` 不落盘，见该字段的文档），
    // 因此必须从调用方手里那份带过来：否则「使用系统代理连接」点下去，
    // 紧接着的这次磁盘刷新就把标记抹掉，用户看到的还是直连。
    resolved.use_system_proxy = snapshot.use_system_proxy;
    resolved
}

/// 读「该 agent 的上报机制是否已装」。**不碰 `TerminalView`**，因此可以整个
/// 丢到后台线程执行。
///
/// 为什么必须是自由函数：远程判定要开 SFTP 会话（`with_cached_session` 在缓存
/// 未命中时同步连接），在 UI 线程上跑会把窗口卡住。触发源是 `AgentChanged`，
/// agent 干活时每个工具调用都会发——虽然缓存把重复读挡掉了，但**首次**那次
/// 仍然会卡住首帧交互。
///
/// 本地路径一律经 [`hooks::local_bridge_path`] 换算，**不**自己拼
/// `$HOME/<rel>`：那个函数统一处理 `CLAUDE_CONFIG_DIR` / `XDG_CONFIG_HOME`
/// 等覆盖。曾经 Claude 走的是另一条分支（直接读 `SETTINGS_REL_PATH`），
/// 于是 `local_bridge_path` 里的 Claude 分支成了死代码——设了
/// `CLAUDE_CONFIG_DIR` 的用户会被反复引导安装，因为读的地方根本找不到
/// 已装好的配置。
///
/// 读不到一律按「未安装」处理：文件不存在是首次使用的正常状态，应当引导
/// 安装，而不是弹一个错误。
fn read_installed_state_offline(
    agent: CLIAgent,
    ssh_config: Option<&crate::ssh::SshConnectionConfig>,
    home: Option<&std::path::Path>,
) -> bool {
    use crate::agent::hooks;

    // Claude 没有 `HookInstallPlan`（它的 settings.json 要**合并**而非覆盖，
    // 且另有一个 hook 脚本，见 `hook_install_plan` 的文档），所以这里单独
    // 取相对路径；其余 agent 的相对路径由计划给出。
    let plan = hooks::hook_install_plan(agent);
    let rel = match &plan {
        Some(plan) => plan.rel_path,
        None if agent == CLIAgent::Claude => hooks::SETTINGS_REL_PATH,
        None => return false,
    };

    let bytes = match (ssh_config, home) {
        // 远端：读远端同一路径。本机的环境变量不能拿去解释远端路径
        // （见 `local_bridge_path` 的文档）。
        (Some(config), _) => {
            let cmd = format!("cat \"$HOME/{rel}\" 2>/dev/null || true");
            crate::ssh::sftp_fs::with_cached_session(config, |session| {
                session.execute_command_bytes(&cmd, 5)
            })
            .map(|out| out.stdout)
            .unwrap_or_default()
        }
        (None, Some(home)) => {
            std::fs::read(hooks::local_bridge_path(agent, home, rel)).unwrap_or_default()
        }
        (None, None) => return false,
    };

    match &plan {
        Some(plan) => hooks::bridge_installed(agent, plan, &bytes),
        None => hooks::has_deepterm_hook(&bytes),
    }
}

/// 「用指定命令（重新）启动本地会话」时，把目标目录翻译成
/// `(启动参数, 宿主进程 cwd)`。
///
/// - 非 WSL：目标目录直接作为新进程的 cwd；`None` 退回家目录（保持
///   [`TerminalView::new_with_command`] 的历史行为）。
/// - WSL：目录在 Linux 侧，不能当 Windows 进程 cwd（`CreateProcessW` 收到
///   `/home/...` 直接失败），翻译成 `wsl.exe --cd <dir>` 参数；拿不到
///   Linux 路径时保持原参数（picker 写的默认起点 `--cd ~`）。
///
/// WSL 分支用 `cfg!(windows)` 把关——见 [`crate::utils::wsl::is_wsl_command`]
/// 的文档契约：非 Windows 上恰好叫 `wsl` 的程序是普通 shell，给它换 `--cd`
/// 或丢掉进程 cwd 都是凭空改变行为。
///
/// 复制 / 重连本地标签都走这里，保证「新会话起点 = 源标签当前目录」在
/// 两类会话上语义一致（见 `handle_tab_duplicate` / `reconnect_terminal`）。
fn plan_local_session_startup(
    command: &str,
    args: &[String],
    working_directory: Option<PathBuf>,
) -> (Vec<String>, Option<PathBuf>) {
    if cfg!(windows) && crate::utils::wsl::is_wsl_command(command) {
        let args = match working_directory.as_deref().and_then(|p| p.to_str()) {
            Some(cwd) => crate::utils::wsl::args_with_cd(args, cwd),
            None => args.to_vec(),
        };
        (args, None)
    } else {
        (args.to_vec(), working_directory.or_else(dirs::home_dir))
    }
}

/// 把一个"普通字符"按键转成要写入 PTY 的字节。
///
/// 只处理 `to_esc_str` 明确不管的情形：无 Ctrl / Alt / Cmd 修饰、且确实
/// 产出了可打印文本的按键。其余一律返回 `None`，交回原有路径。
///
/// # 为什么需要这层兜底
///
/// 未修饰字符按 kitty 协议不该编成 CSI u，`to_esc_str` 因此返回 `None`，
/// 由框架的文本输入分发（`EntityInputHandler`）发送。但那次转换要求窗口
/// 的焦点与字符坐标都处于就绪状态：刚重连、或输入法有残留状态时，事件会
/// 被静默丢弃——表现为"nvim 里 j/k 失灵、shell 里又看着正常"。
///
/// herdr 直接用 `key_char` 兜底，不依赖框架；这里做同样的事。
/// 是否是"命名键"（方向键、功能键、Home/End 之类）而非字面字符。
///
/// 这些键的 `key` 字段是名字（"up"、"f1"、"pageup"），不是要输入的字符。
/// 把它们当正文发出去会把方向键变成字母。
fn is_named_key(key: &str) -> bool {
    matches!(
        key,
        "up" | "down"
            | "left"
            | "right"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "insert"
            | "delete"
            | "backspace"
            | "tab"
            | "return"
            | "enter"
            | "escape"
            | "space"
            | "capslock"
            | "shift"
            | "control"
            | "alt"
            | "platform"
            | "function"
    ) || key
        .strip_prefix('f')
        .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()) && !n.is_empty())
}

fn plain_text_bytes(event: &KeyDownEvent) -> Option<Vec<u8>> {
    let keystroke = &event.keystroke;
    let m = keystroke.modifiers;
    // 带修饰的组合键由 `to_esc_str` 负责；这里只补纯字符。
    if m.control || m.alt || m.platform || m.function {
        return None;
    }
    // Windows 的原生组字预览要继续交给输入法，否则拼音候选会被当正文发出。
    #[cfg(windows)]
    if event.prefer_character_input {
        return None;
    }

    // 命名键（方向键、功能键、Home/End…）一律不走这条路径：它们的 `key`
    // 是名字不是字符，`key_char` 即便有值也是平台塞进来的噪声。编码交给
    // `to_esc_str`（它对功能键有完整映射表）。
    if is_named_key(keystroke.key.as_str()) {
        return None;
    }

    if let Some(text) = keystroke.key_char.as_deref() {
        // 空串没有可发的内容；控制字符（含 IME 的中间态）也一样跳过。
        if !text.is_empty() && !text.chars().any(|c| (c as u32) < 0x20) {
            return Some(text.as_bytes().to_vec());
        }
        return None;
    }

    // 少数平台/输入法不给 `key_char`：单字符的 `key` 本身就是要发的文本。
    //
    // 但要排除命名键——`shift-up` 的 `key` 是 "up"，`f1` 的 `key` 是 "f1"，
    // 它们不是"一个字面字符"，当正文发出去会把方向键变成字母 u/p。
    // 命名键一律交给 `to_esc_str`（它对功能键有完整的编码表）。
    let key = keystroke.key.as_str();
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) if !ch.is_control() => {
            let mut buf = [0u8; 4];
            Some(ch.encode_utf8(&mut buf).as_bytes().to_vec())
        }
        _ => None,
    }
}

impl TerminalView {
    /// 处理 SSH 连接异常断开事件
    fn handle_ssh_abnormal_disconnect(&self, cx: &mut Context<Self>) {
        if !self.legacy_ssh {
            // 远端 core 的 SSH line 断开会由本地 supervisor 自动重连并重新
            // attach，不能把 panel 切到旧 SSH 模式——那会静默改变保活语义。
            log::info!("忽略非旧 SSH 会话的异常断开事件，交由远端机器 supervisor 处理");
            return;
        }
        if let Some(config) = self.ssh_config.as_ref() {
            log::info!("SSH 连接异常断开，触发重连: {}", config.host_label());
            cx.emit(Event::SshReconnect {
                config: config.clone(),
            });
        } else {
            // 这不应该发生：SSH 异常断开事件应该只由 SSH 终端触发
            log::warn!("收到 SSH 异常断开事件，但 ssh_config 为 None");
        }
    }

    /// Apply the current blink policy to the `BlinkCursor` entity.
    ///
    /// Called from `on_blink_changed` and on focus/policy transitions.
    fn sync_blink_manager(&self, focused: bool, cx: &mut Context<Self>) {
        let should_blink = focused
            && match self.blink_setting {
                TerminalBlink::Off => false,
                TerminalBlink::On => true,
                TerminalBlink::TerminalControlled => self.app_requests_blink,
            };

        self.blink_manager.update(cx, |blink, cx| {
            if should_blink {
                blink.start(cx);
            } else {
                blink.stop(cx);
            }
        });
    }

    /// React to a `BlinkChanged` event from the terminal (DEC ?12 or
    /// CSI `Ps SP q`). Only toggles the manager when the current policy
    /// actually consults the application's preference.
    fn on_blink_changed(&mut self, blinking: bool, cx: &mut Context<Self>) {
        self.app_requests_blink = blinking;
        if matches!(self.blink_setting, TerminalBlink::TerminalControlled) {
            self.sync_blink_manager(self.was_focused, cx);
        }
    }

    /// Called on every key event that reaches the terminal input path.
    /// Keeps the caret solid for `PAUSE_DELAY` so typing never produces
    /// a mid-stroke blank frame.
    fn pause_blink(&self, cx: &mut Context<Self>) {
        self.blink_manager.update(cx, |blink, cx| blink.pause(cx));
    }

    /// Returns the cursor's current draw opacity (0.0 = hidden, 1.0 = solid).
    /// Failing the focused check renders the hollow/outline form of the cursor;
    /// the blink manager only runs while focused.
    fn cursor_opacity(&self, focused: bool, cx: &App) -> f32 {
        if !focused {
            // When unfocused we always draw the hollow outline; element
            // maps Block->Hollow unconditionally.
            return 1.0;
        }
        self.blink_manager.read(cx).opacity()
    }

    /// Reacts to focus edges. Enables blinking on focus-in (subject to
    /// policy) and disables it on focus-out.
    fn on_focus_changed(&mut self, focused: bool, cx: &mut Context<Self>) {
        if self.was_focused == focused {
            return;
        }
        self.was_focused = focused;
        self.terminal.update(cx, |terminal, _| {
            terminal.set_focused(focused);
        });
        self.sync_blink_manager(focused, cx);
    }

    /// 检查终端是否检测到新的远程操作系统，如果是则发出事件
    fn check_remote_os(&mut self, terminal: Entity<Terminal>, cx: &mut Context<Self>) {
        if let Some(os) = terminal.read(cx).remote_os
            && self.remote_os != Some(os)
        {
            self.remote_os = Some(os);
            cx.emit(Event::RemoteOsDetected { os });
        }
    }

    fn on_working_directory_changed(&mut self, cwd: &str, cx: &mut Context<Self>) {
        self.cached_working_directory = Some(cwd.to_string());
        cx.emit(Event::WorkingDirectoryChanged);
    }

    /// 处理 SSH 连接进度视图状态更新
    fn handle_ssh_connect_status(
        &mut self,
        connect_view: &Entity<SshConnectView>,
        outcome: SshCheckOutcome,
        cx: &mut Context<Self>,
    ) {
        match outcome {
            SshCheckOutcome::Connected => {
                connect_view.update(cx, |view, cx| view.set_connected(cx));
                // 取消之前的隐藏任务（如果有）
                self.ssh_connect_hide_task.take();
                // 延迟移除连接视图，让用户看到完成状态
                self.ssh_connect_hide_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    this.update(cx, |this, cx| {
                        this.ssh_connect_view = None;
                        this.ssh_connect_hide_task = None;
                        cx.notify();
                    })
                    .ok();
                }));
            }
            SshCheckOutcome::Failed(msg) => {
                // 直接传递 msg，避免 &str -> String 的克隆
                connect_view.update(cx, |view, cx| view.set_failed(msg, cx));
            }
            SshCheckOutcome::Pending => {}
        }
    }

    /// 创建本地终端视图的通用方法
    fn create_terminal_view(
        cx: &mut App,
        terminal: Entity<Terminal>,
        working_directory: Option<PathBuf>,
        ssh_config: Option<SshConnectionConfig>,
        initial_title: SharedString,
        command: Option<String>,
        command_args: Vec<String>,
    ) -> Entity<Self> {
        let focus_handle = cx.focus_handle();

        cx.new(|cx| {
            let mut this = Self::build_with_terminal(
                cx,
                terminal,
                working_directory,
                ssh_config,
                initial_title,
                command,
                command_args,
                focus_handle,
            );
            this.update_title(cx);
            this.last_tab_label = Some(this.tab_label(cx));
            this.refresh_wsl_cwd(cx);
            this
        })
    }

    /// WSL 标签页：一次性量出发行版的 Linux 家目录，存进 `wsl_cwd`。
    ///
    /// 为什么需要：WSL 的 cwd 在 Linux 侧，而 Windows 侧的进程 cwd 查询拿到的是
    /// `wsl.exe` 的目录（会翻译成 `/mnt/c/...`），完全对不上。发行版家目录只能
    /// 由 `wsl.exe` 自己说（`--cd ~ -- pwd`）。
    ///
    /// 只在**没有** OSC 7 上报时兜底（`wsl_cwd` 已有值就跳过）：bash 的
    /// 交互式启动没有干净的环境变量注入点，所以拿不到实时 cwd，这里给一个
    /// 正确的起点；shell 若上报了 OSC 7，会走 `on_working_directory_changed`。
    ///
    /// 放后台线程：起一个 wsl 进程要几百毫秒到数秒（发行版冷启动更久），不能
    /// 挡住 UI。
    fn refresh_wsl_cwd(&mut self, cx: &mut Context<Self>) {
        if !self.is_wsl_terminal() || self.wsl_cwd.is_some() {
            return;
        }
        let Some(distro) = crate::utils::wsl::distro_from_args(&self.command_args)
            .or_else(|| crate::utils::wsl::default_distro().map(str::to_string))
        else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let home = cx
                .background_executor()
                .spawn(async move { crate::utils::wsl::distro_home(&distro) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(home) = home {
                    this.wsl_cwd = Some(home);
                    // 文件树要换根到发行版家目录。
                    cx.emit(Event::TitleChanged);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// WSL 标签页：终端有新输出时，尾沿防抖一次，再去问「shell 现在在哪」。
    ///
    /// 为什么靠「新输出」而不是定时器：WSL 的 bash 没有 OSC 7（没有 shell
    /// integration），`cd` 之后唯一可靠的信号就是终端又吐了东西。防抖窗口
    /// [`WSL_CWD_QUIET_DELAY`] 内的连打（粘贴脚本、make 刷屏）只触发一次扫描。
    ///
    /// # 为什么是「一个会自己重置的计时器」而不是每次戳一个新任务
    ///
    /// GPUI 的 `Task` 被 drop **只是 detach，不会取消**（见
    /// [`Self::wsl_scan_task`] 的字段注释），所以既不能靠丢任务来重置窗口，
    /// 也不能每次输出都 spawn 一个——刷屏时那样会攒出几百个各睡各的计时器。
    /// 这里全程只留一个：戳一下就把序号 [`Self::wsl_scan_seq`] 加一，任务醒来
    /// 比对序号，对不上说明窗口被推后过，回去重睡；对得上才开枪。
    fn poll_wsl_cwd(&mut self, cx: &mut Context<Self>) {
        if !self.is_wsl_terminal() {
            return;
        }
        self.wsl_scan_seq = self.wsl_scan_seq.wrapping_add(1);
        if self.wsl_scan_task.is_some() {
            // 已有计时器在睡：序号已更新，它醒来自然会重睡一轮。
            return;
        }
        let first_seq = self.wsl_scan_seq;
        let task = cx.spawn(async move |this, cx| {
            let mut seen = first_seq;
            loop {
                cx.background_executor().timer(WSL_CWD_QUIET_DELAY).await;
                let settled = match this.update(cx, |this, cx| {
                    if this.wsl_scan_seq != seen {
                        // 窗口内又被戳了：往后推，重睡一轮。
                        seen = this.wsl_scan_seq;
                        return false;
                    }
                    this.wsl_scan_task = None;
                    this.scan_wsl_cwd(cx);
                    true
                }) {
                    Ok(settled) => settled,
                    // 视图已销毁：没人等这把计时器了，自己了断。
                    Err(_) => return,
                };
                if settled {
                    return;
                }
            }
        });
        self.wsl_scan_task = Some(task);
    }

    /// 扫一次发行版里的 shell cwd；结果变了就往外发事件。
    ///
    /// 扫描本身起子进程（`wsl.exe --exec sh`），几十到几百毫秒，必须放后台。
    /// 期间再来输出只会置 [`Self::wsl_scan_again`]，等这一趟跑完再补一趟——
    /// 不会并发起两个 `wsl.exe`。
    fn scan_wsl_cwd(&mut self, cx: &mut Context<Self>) {
        if self.wsl_scan_in_flight {
            self.wsl_scan_again = true;
            return;
        }
        let Some(distro) = crate::utils::wsl::distro_from_args(&self.command_args)
            .or_else(|| crate::utils::wsl::default_distro().map(str::to_string))
        else {
            return;
        };
        let Some(token) = self.terminal.read(cx).wsl_cwd_token().map(str::to_string) else {
            return;
        };
        self.wsl_scan_in_flight = true;
        cx.spawn(async move |this, cx| {
            let cwd = cx
                .background_executor()
                .spawn(async move { crate::utils::wsl::query_distro_cwd(Some(&distro), &token) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.wsl_scan_in_flight = false;
                if let Some(cwd) = cwd
                    && this.wsl_cwd.as_deref() != Some(cwd.as_str())
                {
                    this.wsl_cwd = Some(cwd);
                    // 文件树换根 + tab 标签里的 `~/...` 都要跟着走。
                    cx.emit(Event::WorkingDirectoryChanged);
                    this.check_tab_label_changed(cx);
                }
                cx.notify();
                if std::mem::take(&mut this.wsl_scan_again) {
                    this.scan_wsl_cwd(cx);
                }
            });
        })
        .detach();
    }

    /// 从既有 Terminal 实体构建视图值。
    ///
    /// [`Self::create_terminal_view`] 的实体构建体抽出的纯构造部分，
    /// 供 `replace_root` 式的基准窗口直接调用。
    ///
    /// 参数沿用 [`Self::create_terminal_view`] 的原始参数集（clippy 的
    /// 7 参上限在此放宽：这是纯机械拆分，合并参数会改变公开构造签名）。
    #[allow(clippy::too_many_arguments)]
    fn build_with_terminal(
        cx: &mut Context<Self>,
        terminal: Entity<Terminal>,
        working_directory: Option<PathBuf>,
        ssh_config: Option<SshConnectionConfig>,
        initial_title: SharedString,
        command: Option<String>,
        command_args: Vec<String>,
        focus_handle: FocusHandle,
    ) -> Self {
        let terminal_clone = terminal.clone();

        // 本地终端只需要处理基本事件，不需要处理 SSH 相关事件
        let subscription = cx.subscribe(
            &terminal_clone,
            |this: &mut TerminalView, terminal, event: &TerminalEvent, cx| {
                this.handle_terminal_event(&terminal, event, TerminalEventSource::Local, cx);
            },
        );

        let blink_manager = cx.new(|_| BlinkCursor::new());
        let blink_subscriptions = vec![cx.observe(&blink_manager, |_, _, cx| cx.notify())];

        Self {
            terminal: terminal_clone,
            terminal_subscription: Some(subscription),
            working_directory,
            ssh_config,
            legacy_ssh: false,
            command,
            command_args,
            focus_handle,
            blink_manager,
            _blink_subscriptions: blink_subscriptions,
            blink_setting: TerminalBlink::default(),
            app_requests_blink: false,
            was_focused: false,
            title: initial_title,
            selecting: false,
            selection_autoscroll_direction: None,
            selection_autoscroll_task: None,
            ime_state: None,
            builtin_command_manager: BuiltinCommandManager::new(),
            scp_hosts_cache: None,
            broadcast_callback: None,
            broadcast_suppressed: Rc::new(Cell::new(false)),
            scrollbar_hide_task: None,
            scrollbar_hide_scheduled_at: None,
            kitty_animation_task: None,
            ssh_connect_view: None,
            ssh_connect_subscription: None,
            ssh_connect_hide_task: None,
            attached_session: None,
            remote_attach_generation: 0,
            remote_os: None,
            cached_working_directory: None,
            process_cwd: ProcessCwdCache::default(),
            wsl_cwd: None,
            wsl_scan_task: None,
            wsl_scan_seq: 0,
            wsl_scan_in_flight: false,
            wsl_scan_again: false,
            #[cfg(unix)]
            foreground_agent: ForegroundAgentCache::default(),
            pending_remote_cwd_restore: None,
            hovered_link: None,
            link_hit_memo: None,
            search: TerminalSearchState::default(),
            search_input: None,
            _search_input_subscription: None,
            search_task: None,
            search_request_id: 0,
            search_generation: 0,
            search_last_schedule: None,
            file_hover_stat_cache: std::collections::HashMap::new(),
            row_render_cache: Vec::new(),
            flattened_render_cache: FlattenedRenderCache::default(),
            cached_theme_id: None,
            applied_theme_id: None,
            cached_selection_range: None,
            cached_selection_mouse_mode: false,
            scratch_dirty_rows: Vec::new(),
            scratch_dirty_row_bounds: Vec::new(),
            kitty_image_cache: crate::terminal::kitty::render::ImageCache::new(),
            kitty_prune_generation: 0,
            kitty_animation_clock: crate::terminal::kitty::AnimationClock::new(),
            cursor_animator: crate::components::cursor_animation::CursorAnimator::new(),
            scrollbar_thumb_y: px(0.0),
            scrollbar_target_y: px(0.0),
            scrollbar_anim_from_y: px(0.0),
            scrollbar_anim_start: Instant::now(),
            scrollbar_animating: false,
            pending_output_repaint_at: None,
            output_repaint_task: None,
            last_scroll_instant: Instant::now(),
            recent_scroll_velocities: VecDeque::with_capacity(SCROLL_VELOCITY_WINDOW_SIZE),
            last_scroll_direction: 0,
            toast_message: None,
            toast_hide_task: None,
            info_toast: None,
            info_toast_hide_task: None,
            agent_timer_task: None,
            agent_streaming_reported: false,
            bell_flash_at: None,
            bell_flash_task: None,
            last_bell_at: None,
            last_tab_label: None,
            tab_label_debounce_task: None,
            tab_label_pending: false,
            hook_prompt_answered: std::collections::HashSet::new(),
            hook_installed_checked: std::collections::HashMap::new(),
            hook_install_checks_in_flight: std::collections::HashSet::new(),
            window_handle: None,
            hook_unsupported_modal: crate::components::modal::ModalState::entity(cx),
        }
    }

    /// 测试 / 基准专用：从无驱动 Terminal 构建视图（配合 `replace_root` 使用）。
    #[doc(hidden)]
    pub fn build_headless(cx: &mut Context<Self>, terminal: Entity<Terminal>) -> Self {
        let focus_handle = cx.focus_handle();
        let mut this = Self::build_with_terminal(
            cx,
            terminal,
            None,
            None,
            "Terminal".into(),
            None,
            Vec::new(),
            focus_handle,
        );
        this.update_title(cx);
        this.last_tab_label = Some(this.tab_label(cx));
        this
    }

    /// 测试 / 基准专用：focus 句柄（构造 TerminalElement 需要）。
    #[doc(hidden)]
    pub fn focus_handle_for_test(&self) -> gpui::FocusHandle {
        self.focus_handle.clone()
    }

    /// 创建新的本地终端
    pub fn new(cx: &mut App) -> Entity<Self> {
        let working_directory = dirs::home_dir();
        Self::new_with_working_directory(cx, working_directory)
    }

    pub fn new_with_working_directory(
        cx: &mut App,
        working_directory: Option<PathBuf>,
    ) -> Entity<Self> {
        let terminal = Terminal::new(cx, working_directory.clone());
        Self::create_terminal_view(
            cx,
            terminal,
            working_directory,
            None,
            "Terminal".into(),
            None,
            Vec::new(),
        )
    }

    /// 挂接式终端的 scrollback 行数。
    ///
    /// 取用户设置：守护进程按固定值开了 10k 行回滚，但客户端想要的可能更小
    /// （省内存）。这里**只是客户端的显示上限**——真正的历史在守护进程里，
    /// 改大改小都不影响数据还在，重新挂接就能拿到更多。
    fn persistent_scrollback_lines(cx: &App) -> usize {
        cx.try_global::<crate::settings::SettingsStore>()
            .and_then(|store| store.get::<crate::settings::content::TerminalContent>())
            .map(|content| content.scrollback_lines)
            .unwrap_or(10_000)
    }

    /// 在守护进程里起一个终端并挂接到视图。
    ///
    /// 与 [`Self::new_with_working_directory`] 的区别只有一点：**PTY 不在本进程里**。
    /// 因此关掉窗口不会杀掉 shell，重开时用 [`Self::attach_existing`] 接回来。
    ///
    /// 守护进程不可用时返回 `Err`，调用方应退回普通的本地终端——持久化是
    /// 增强功能，不能成为"终端打不开"的新故障点。
    pub fn new_persistent(
        cx: &mut App,
        working_directory: Option<PathBuf>,
        command: Option<&str>,
        args: &[String],
        cols: u16,
        rows: u16,
    ) -> Result<Entity<Self>, String> {
        let address = crate::daemon::session::spawn_terminal(
            working_directory.as_deref(),
            command,
            args,
            cols,
            rows,
        )?;
        // 尺寸是现成的（spawn 时就是这么建的），直接传给 attach：
        // 守护进程据此确认网格，不必再按别的尺寸重排一次。
        let hint = Some(crate::workspace::panel::TerminalGridHint { cols, rows });
        Self::attach_existing(cx, &address, working_directory, command, args, hint)
            .ok_or_else(|| "无法挂接刚创建的终端".to_string())
    }

    /// 挂接一个已经存在于守护进程里的终端。
    ///
    /// 返回 `None` 表示挂接失败（终端已经退出，或守护进程不可用）。
    /// 窗口尺寸提示：`(网格列数, 行数)`，由最近一次布局写入。
    ///
    /// # 为什么要有这个东西
    ///
    /// `attach` 必须带上**客户端的真实尺寸**，否则守护进程只能按它自己
    /// 记录的旧尺寸生成快照，客户端再用新尺寸渲染——两者错位，TUI 布局
    /// 就乱了（herdr-core 在 `viewers::attach` 里正是先 `apply_size()`
    /// 再 `first_paint()`，herdr-app 还有两条测试钉这个顺序）。
    ///
    /// 麻烦在于恢复会话的调用链（`Workspace::from_session_state` →
    /// `SplitContainer` → `Panel`）一路把 `window` 丢掉了，到面板创建时
    /// 已经拿不到窗口。所以在渲染时把**最近一次**布局算出的网格存进
    /// [`crate::terminal::grid_hint`]，attach 时直接取。
    ///
    /// 取不到（首次启动、还没渲染过）时返回 `None`，attach 退回守护进程
    /// 的尺寸——那是次优但不会出错的路径。
    pub fn remember_grid_size(cols: u16, rows: u16) {
        crate::terminal::grid_hint::remember(cols, rows);
    }

    /// 读回 [`Self::remember_grid_size`] 记下的网格尺寸。
    pub fn grid_size_hint() -> Option<(u16, u16)> {
        crate::terminal::grid_hint::get()
    }

    /// 当前活动窗口换算出的网格尺寸。
    ///
    /// 用于**新建**终端：那时还没有任何布局记录（`grid_size_hint` 是
    /// `None`），但窗口已经存在，可以按它估一个。
    ///
    /// 取不到（没有活动窗口、处于测试环境）返回 `None`，调用方退回默认值。
    pub fn grid_size_from_active_window(cx: &mut gpui::App) -> Option<(u16, u16)> {
        let handle = cx.active_window()?;
        let bounds = handle.update(cx, |_, window, _| window.bounds()).ok()?;
        crate::workspace::panel::TerminalGridHint::from_window_size(
            bounds.size.width.into(),
            bounds.size.height.into(),
        )
        .map(|hint| (hint.cols, hint.rows))
    }

    pub fn attach_existing(
        cx: &mut App,
        address: &str,
        working_directory: Option<PathBuf>,
        command: Option<&str>,
        args: &[String],
        hint: Option<crate::workspace::panel::TerminalGridHint>,
    ) -> Option<Entity<Self>> {
        Self::attach_existing_with_history(
            cx,
            address,
            working_directory,
            command,
            args,
            hint,
            // 新窗口接回旧终端：本地 VT 是空的，把这 2000 行回滚一起要来，
            // 用户才看得到关窗前的输出、滚动条也拉得上去。
            crate::daemon::session::DEFAULT_ATTACH_HISTORY,
        )
    }

    /// 带显式回滚行数的挂接。
    ///
    /// `history = 0` 用于"同一个视图原地重连"：本地 VT 里的回滚还在，
    /// 再要一份会把历史翻倍（而且每次重连都翻一倍）。
    #[allow(clippy::too_many_arguments)]
    pub fn attach_existing_with_history(
        cx: &mut App,
        address: &str,
        working_directory: Option<PathBuf>,
        command: Option<&str>,
        args: &[String],
        hint: Option<crate::workspace::panel::TerminalGridHint>,
        history: usize,
    ) -> Option<Entity<Self>> {
        // 报给守护进程的尺寸必须准：它会先按这个尺寸 resize、再生产快照，
        // 报错了快照就按错误列数折行——全屏程序重开时布局当场错位。
        //
        // 优先级（越靠前越准）：
        // 1. 调用方给的 hint：恢复会话时传的是**上次关掉前这个终端真实的
        //    网格尺寸**（存在 `daemon_grid` 里）。非活动标签也能拿到，
        //    这是最可靠的一项；
        // 2. 全局网格提示：由 `prepaint` 的真实布局写入，但它是**单一
        //    静态量**，多面板时会互相覆盖，只能当兜底；
        // 3. 都没有 → `None`，守护进程保持现状。
        let size = hint.map(|h| (h.cols, h.rows)).or_else(Self::grid_size_hint);
        let session = match crate::daemon::session::attach_with_history(address, size, history) {
            Ok(session) => session,
            Err(e) => {
                log::warn!("挂接终端 {address} 失败: {e}");
                return None;
            }
        };
        Some(Self::from_attached_session(
            cx,
            session,
            working_directory,
            command,
            args,
        ))
    }

    /// 用一条**已经完成 daemon attach** 的会话装配终端视图。
    ///
    /// 把 attach 与视图构造拆开，是为了让会话恢复可以在后台线程完成阻塞
    /// 的 daemon/SSH 握手，而 UI 线程只在结果返回后做本地对象装配。若在
    /// UI 线程里先 attach 再构造，守护进程慢一次就会让整个窗口无响应。
    pub(crate) fn from_attached_session(
        cx: &mut App,
        session: crate::daemon::session::Session,
        working_directory: Option<PathBuf>,
        command: Option<&str>,
        args: &[String],
    ) -> Entity<Self> {
        // 输入与尺寸回写：各持一份 `Session`，直接用自己的 channel，
        // 不查表——查表在 detach 之后会静默写到别的终端上。
        let address = session.address.clone();
        let handle = crate::daemon::session::SessionHandle::new();
        handle.bind(session.clone());
        let input_handle = handle.clone();
        let resize_handle = handle.clone();
        // 用守护进程报的真实尺寸建本地 VT。
        //
        // 这里以前硬编码 80×24，而守护进程里的终端可能是 174×66：重放的
        // 整屏画面按 80 列折行，nvim / htop 的边框与状态栏于是全部错位。
        // 这是"重连后 TUI 布局全乱"的直接原因。
        let terminal = Terminal::new_attached(
            cx,
            address.to_string(),
            session.cols,
            session.rows,
            Self::persistent_scrollback_lines(cx),
            move |bytes| input_handle.write(bytes),
            move |cols, rows, cell_width, cell_height, _scale| {
                resize_handle.resize(cols, rows, cell_width, cell_height)
            },
        );

        let view = Self::create_terminal_view(
            cx,
            terminal.clone(),
            working_directory,
            None,
            "Terminal".into(),
            command.map(str::to_owned),
            args.to_vec(),
        );

        view.update(cx, |this, _cx| {
            this.attached_session = Some(handle.clone());
        });

        super::daemon_bridge::pump_into(session, terminal, handle, cx);
        view
    }

    /// 使用指定命令创建新的本地终端（起点目录可继承：复制 / 重连标签）。
    ///
    /// # 参数
    ///
    /// * `cx` - GPUI 上下文
    /// * `command` - 要执行的命令（如 "powershell.exe", "cmd.exe", "wsl.exe"）
    /// * `args` - 命令参数
    /// * `working_directory` - **宿主进程侧**起点目录；`None` 时非 WSL 会话
    ///   退回用户家目录，WSL 会话保持参数里自己的起点（picker 写的 `--cd ~`）。
    ///   WSL 的 Linux cwd 由 [`plan_local_session_startup`] 翻译成
    ///   `wsl.exe --cd` 参数，不会当 Windows 进程 cwd 传给 conpty。
    pub fn new_with_command(
        cx: &mut App,
        command: &str,
        args: &[String],
        working_directory: Option<PathBuf>,
    ) -> Entity<Self> {
        let command_string = command.to_string();
        let (args_vec, working_dir) = plan_local_session_startup(command, args, working_directory);
        let terminal =
            Terminal::new_with_command(cx, working_dir.clone(), &command_string, &args_vec);
        Self::create_terminal_view(
            cx,
            terminal,
            working_dir,
            None,
            command_string.clone().into(),
            Some(command_string),
            args_vec,
        )
    }

    /// 创建新的 SSH 远程终端
    ///
    /// 优先使用 russh 连接，如果失败则回退到 PTY + ssh 命令方式
    ///
    /// # 参数
    ///
    /// * `cx` - GPUI 上下文
    /// * `ssh_config` - SSH 连接配置
    pub fn new_ssh(cx: &mut App, ssh_config: &SshConnectionConfig) -> Entity<Self> {
        Self::new_ssh_with_initial_remote_cwd(cx, ssh_config, None)
    }

    fn new_ssh_with_initial_remote_cwd(
        cx: &mut App,
        ssh_config: &SshConnectionConfig,
        initial_remote_cwd: Option<String>,
    ) -> Entity<Self> {
        log::info!("=== 创建 SSH 远程终端（优先 russh，失败回退到 ssh 命令）===");
        log::info!(
            "目标: {}@{}:{}",
            ssh_config.username,
            ssh_config.host,
            ssh_config.port
        );

        let ssh_config =
            &resolve_current_ssh_config(ssh_config, &SshGlobalConfig::load().saved_connections);

        let focus_handle = cx.focus_handle();
        let ssh_config_clone = ssh_config.clone();
        let initial_remote_cwd = initial_remote_cwd.filter(|cwd| !cwd.trim().is_empty());

        cx.new(|cx| {
            // 首先尝试 russh 方式创建终端
            let terminal = Terminal::new_ssh_with_remote_cwd(
                cx,
                &ssh_config_clone,
                initial_remote_cwd.clone(),
            );
            let terminal_clone = terminal.clone();

            // 创建 SSH 连接进度视图（在连接成功前覆盖在终端上方）
            let connect_view = cx.new(|cx| SshConnectView::new(ssh_config_clone.clone(), cx));

            let terminal_subscription = cx.subscribe(
                &terminal_clone,
                |this: &mut TerminalView, terminal, event: &TerminalEvent, cx| {
                    this.handle_terminal_event(
                        &terminal,
                        event,
                        TerminalEventSource::SshConnecting,
                        cx,
                    );
                },
            );

            let blink_manager = cx.new(|_| BlinkCursor::new());
            let blink_subscriptions = vec![cx.observe(&blink_manager, |_, _, cx| cx.notify())];

            let mut this = Self {
                terminal: terminal_clone,
                terminal_subscription: Some(terminal_subscription),
                working_directory: None,
                ssh_config: Some(ssh_config_clone.clone()),
                legacy_ssh: true,
                command: None,
                command_args: Vec::new(),
                focus_handle,
                blink_manager,
                _blink_subscriptions: blink_subscriptions,
                blink_setting: TerminalBlink::default(),
                app_requests_blink: false,
                was_focused: false,
                title: ssh_config_clone.host_label().into(),
                selecting: false,
                selection_autoscroll_direction: None,
                selection_autoscroll_task: None,
                ime_state: None,
                builtin_command_manager: BuiltinCommandManager::new(),
                scp_hosts_cache: None,
                broadcast_callback: None,
                broadcast_suppressed: Rc::new(Cell::new(false)),
                scrollbar_hide_task: None,
                scrollbar_hide_scheduled_at: None,
                kitty_animation_task: None,
                ssh_connect_view: Some(connect_view.clone()),
                ssh_connect_subscription: None,
                ssh_connect_hide_task: None,
                attached_session: None,
                remote_attach_generation: 0,
                remote_os: None,
                cached_working_directory: None,
                process_cwd: ProcessCwdCache::default(),
                wsl_cwd: None,
                wsl_scan_task: None,
                wsl_scan_seq: 0,
                wsl_scan_in_flight: false,
                wsl_scan_again: false,
                #[cfg(unix)]
                foreground_agent: ForegroundAgentCache::default(),
                pending_remote_cwd_restore: None,
                hovered_link: None,
                link_hit_memo: None,
                search: TerminalSearchState::default(),
                search_input: None,
                _search_input_subscription: None,
                search_task: None,
                search_request_id: 0,
                search_generation: 0,
                search_last_schedule: None,
                file_hover_stat_cache: std::collections::HashMap::new(),
                row_render_cache: Vec::new(),
                flattened_render_cache: FlattenedRenderCache::default(),
                cached_theme_id: None,
                applied_theme_id: None,
                cached_selection_range: None,
                cached_selection_mouse_mode: false,
                scratch_dirty_rows: Vec::new(),
                scratch_dirty_row_bounds: Vec::new(),
                kitty_image_cache: crate::terminal::kitty::render::ImageCache::new(),
                kitty_prune_generation: 0,
                kitty_animation_clock: crate::terminal::kitty::AnimationClock::new(),
                cursor_animator: crate::components::cursor_animation::CursorAnimator::new(),
                scrollbar_thumb_y: px(0.0),
                scrollbar_target_y: px(0.0),
                scrollbar_anim_from_y: px(0.0),
                scrollbar_anim_start: Instant::now(),
                scrollbar_animating: false,
                pending_output_repaint_at: None,
                output_repaint_task: None,
                last_scroll_instant: Instant::now(),
                recent_scroll_velocities: VecDeque::with_capacity(SCROLL_VELOCITY_WINDOW_SIZE),
                last_scroll_direction: 0,
                toast_message: None,
                toast_hide_task: None,
                info_toast: None,
                info_toast_hide_task: None,
                agent_timer_task: None,
                agent_streaming_reported: false,
                bell_flash_at: None,
                bell_flash_task: None,
                last_bell_at: None,
                last_tab_label: None,
                tab_label_debounce_task: None,
                tab_label_pending: false,
                hook_prompt_answered: std::collections::HashSet::new(),
                hook_installed_checked: std::collections::HashMap::new(),
                hook_install_checks_in_flight: std::collections::HashSet::new(),
                window_handle: None,
                hook_unsupported_modal: crate::components::modal::ModalState::entity(cx),
            };

            // 订阅 SshConnectView 的重新连接事件并存储订阅
            this.ssh_connect_subscription =
                Some(this.subscribe_ssh_connect_view(&connect_view, cx));

            this.update_title(cx);
            this.last_tab_label = Some(this.tab_label(cx));
            this
        })
    }

    /// 把一个已挂接的终端视图标记成 SSH 会话。
    ///
    /// 用于"接回守护进程里的远程终端"：socket 那边只有字节，视图本身
    /// 不知道它连的是哪台主机。接回后把会话信息补回去，重连、状态栏、
    /// 会话保存才拿得到主机信息。
    pub fn adopt_ssh_session(&mut self, config: SshConnectionConfig, remote_cwd: Option<String>) {
        self.ssh_config = Some(config);
        self.pending_remote_cwd_restore = remote_cwd;
        self.legacy_ssh = false;
    }

    /// 把视图标记为显式旧 SSH 会话。
    pub fn adopt_legacy_ssh_session(
        &mut self,
        config: SshConnectionConfig,
        remote_cwd: Option<String>,
    ) {
        self.ssh_config = Some(config);
        self.pending_remote_cwd_restore = remote_cwd;
        self.legacy_ssh = true;
    }

    /// 在远端机器上起一个由远端 core 持有的 SSH 终端。
    ///
    /// 与旧路径 [`Self::new_persistent_legacy_ssh`] 的区别：SSH 连接由本地
    /// core 建立，但 `deepcore` 与 PTY 都在远端；本地只中转帧。关掉本机
    /// deepterm 后远端的 `htop`、编译任务继续跑，重开时按 `machine/tN`
    /// 接回同一条远端 line 与终端。
    ///
    /// 与 herdr 一样，这里**只同步建立视图**；SSH 握手、远端 core 部署、
    /// attach 全部由 [`Self::connect_remote_core`] 放到后台 executor 执行。
    /// 窗口首帧因此不会被一次慢连接拖住。
    pub fn new_remote_core_ssh(
        cx: &mut App,
        ssh_config: &SshConnectionConfig,
        remote_cwd: Option<String>,
        cols: u16,
        rows: u16,
    ) -> Entity<Self> {
        Self::new_remote_core_ssh_resuming(cx, ssh_config, remote_cwd, None, cols, rows)
    }

    /// 从持久化会话恢复远端终端。
    ///
    /// `address` 是上次保存的 `machine/tN`。视图立即出现并保留这个地址，
    /// 后台先 attach 原终端；只有守护进程明确回答不存在时才建立新终端。
    /// 这避免 GUI 重启时同步等 SSH，也避免每次重开都新建 shell 从而丢掉
    /// `opencode` 等前台程序。
    pub fn new_remote_core_ssh_resuming(
        cx: &mut App,
        ssh_config: &SshConnectionConfig,
        remote_cwd: Option<String>,
        address: Option<String>,
        cols: u16,
        rows: u16,
    ) -> Entity<Self> {
        Self::new_remote_core_view(cx, ssh_config, remote_cwd, address, cols, rows, None, true)
    }

    /// 远端 core 启动失败的可见错误页。
    ///
    /// 默认路径失败时**不得**静默启动旧 SSH：那会让用户误以为远端任务仍由
    /// 远端 core 持有。这里保留终端面板并显示失败原因，用户可从标签菜单
    /// 显式选择旧 SSH 模式。
    pub fn new_remote_core_error(
        cx: &mut App,
        ssh_config: &SshConnectionConfig,
        remote_cwd: Option<String>,
        error: impl Into<String>,
    ) -> Entity<Self> {
        Self::new_remote_core_view(
            cx,
            ssh_config,
            remote_cwd,
            None,
            80,
            24,
            Some(error.into()),
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_remote_core_view(
        cx: &mut App,
        ssh_config: &SshConnectionConfig,
        remote_cwd: Option<String>,
        address: Option<String>,
        cols: u16,
        rows: u16,
        error: Option<String>,
        connect: bool,
    ) -> Entity<Self> {
        let config = ssh_config.clone();
        let focus_handle = cx.focus_handle();
        cx.new(|cx| {
            let handle = crate::daemon::session::SessionHandle::new();
            let input_handle = handle.clone();
            let resize_handle = handle.clone();
            // 首帧布局会通过尺寸回调发一次信号。attach 任务只在第一次连接
            // 时等它（最多 100ms），随后从 Terminal 的已应用几何读取真实
            // pane 大小，而不是继续使用恢复文件里的旧网格。
            let layout_ready = connect.then(|| async_channel::bounded::<()>(1));
            let layout_ready_tx = layout_ready.as_ref().map(|(tx, _)| tx.clone());
            let scrollback_lines = Self::persistent_scrollback_lines(cx);
            let terminal = crate::terminal::Terminal::new_attached(
                cx,
                address.clone().unwrap_or_default(),
                cols,
                rows,
                scrollback_lines,
                move |bytes| input_handle.write(bytes),
                move |cols, rows, cell_width, cell_height, _scale| {
                    resize_handle.resize(cols, rows, cell_width, cell_height);
                    if let Some(ready) = &layout_ready_tx {
                        let _ = ready.try_send(());
                    }
                },
            );
            let terminal_clone = terminal.clone();
            let subscription = cx.subscribe(
                &terminal_clone,
                |this: &mut TerminalView, terminal, event: &TerminalEvent, cx| {
                    this.handle_terminal_event(
                        &terminal,
                        event,
                        TerminalEventSource::SshConnecting,
                        cx,
                    );
                },
            );
            let connect_view = cx.new(|cx| {
                let mut view = crate::ssh_view::SshConnectView::new(config.clone(), cx);
                view.set_reconnect_target(ReconnectTarget::RemoteCore);
                if let Some(error) = &error {
                    view.set_failed(error.clone(), cx);
                }
                view
            });
            let mut this = Self::build_with_terminal(
                cx,
                terminal_clone,
                None,
                Some(config.clone()),
                config.host_label().into(),
                None,
                Vec::new(),
                focus_handle,
            );
            this.terminal_subscription = Some(subscription);
            this.ssh_connect_subscription =
                Some(this.subscribe_ssh_connect_view(&connect_view, cx));
            this.ssh_connect_view = Some(connect_view);
            this.pending_remote_cwd_restore = remote_cwd;
            this.attached_session = Some(handle.clone());
            if connect {
                let layout_ready = layout_ready.map(|(_, ready)| ready);
                this.connect_remote_core(handle, address, layout_ready, cx);
            }
            this
        })
    }

    /// 当前窗口真实的远端 attach 网格。
    ///
    /// 远端 attach 必须按 Terminal 已经应用的网格发出，不能继续使用视图
    /// 构造时的持久化尺寸。首帧布局可能已经把本地 VT reflow 到真实 pane
    /// 大小；报告旧尺寸会让远端快照按错误行数生成，恢复后顶部内容进入
    /// 回滚区。
    fn remote_attach_grid(&self, cx: &gpui::App) -> (u16, u16) {
        let bounds = self.terminal.read(cx).terminal_bounds;
        (
            bounds.num_columns().clamp(2, u16::MAX as usize) as u16,
            bounds.num_lines().clamp(1, u16::MAX as usize) as u16,
        )
    }

    /// 在后台连接/挂接远端终端；成功后把 channel 装进**现有**视图。
    ///
    /// 这是 DeepTerm 对应 herdr `TerminalView::connect` 的位置：阻塞的
    /// `restore_machine_terminal` 永远在 background executor 上执行，UI
    /// 线程只处理结果。重试也复用同一实体，不会先结束旧会话。
    #[allow(clippy::too_many_arguments)]
    fn connect_remote_core(
        &mut self,
        handle: crate::daemon::session::SessionHandle,
        saved_address: Option<String>,
        layout_ready: Option<async_channel::Receiver<()>>,
        cx: &mut Context<Self>,
    ) {
        let Some(config) = self.ssh_config.clone() else {
            return;
        };
        let remote_cwd = self.pending_remote_cwd_restore.clone();
        let terminal = self.terminal.clone();
        let connect_view = self.ssh_connect_view.clone();
        self.remote_attach_generation = self.remote_attach_generation.wrapping_add(1);
        let generation = self.remote_attach_generation;

        if let Some(connect_view) = &connect_view {
            connect_view.update(cx, |view, cx| view.set_connecting(cx));
        }

        cx.spawn(async move |this, cx| {
            enum Attempt {
                Attached,
                Retry,
                Stale,
            }

            let mut retry_delay = REMOTE_ATTACH_RETRY_MIN;
            let mut layout_ready = layout_ready;
            // attach 成功后从地址前缀拿到机器名，再异步轮询该机器的端口转发
            // 状态。转发建立与终端 attach 是两条独立的路径：这里只负责把
            // 结果告诉用户，绝不让 attach 等隧道。
            let mut attached_machine: Option<String> = None;
            loop {
                // 等首帧真实布局。活动标签通常在一个渲染帧内完成；隐藏标签
                // 永远不会布局，100ms 后按保存尺寸继续连接，避免后台标签
                // 因为等不到信号而一直不 attach。
                if let Some(ready) = layout_ready.take() {
                    let deadline = cx.background_executor().timer(REMOTE_ATTACH_LAYOUT_WAIT);
                    let mut ready = std::pin::pin!(ready.recv());
                    let mut deadline = std::pin::pin!(deadline);
                    std::future::poll_fn(|cx| {
                        if ready.as_mut().poll(cx).is_ready()
                            || deadline.as_mut().poll(cx).is_ready()
                        {
                            std::task::Poll::Ready(())
                        } else {
                            std::task::Poll::Pending
                        }
                    })
                    .await;
                }

                // attach 必须先 resize 远端、再取快照，因此这里必须使用
                // Terminal 已应用的网格，而不是构造视图时的旧提示。
                let Ok(size) = this.update(cx, |this, cx| this.remote_attach_grid(cx)) else {
                    break;
                };
                let attach_cols = size.0;
                let attach_rows = size.1;

                let name = config.nickname.clone();
                let config_for_attach = config.clone();
                let cwd_for_attach = remote_cwd.clone();
                let saved_for_attach = saved_address.clone();
                let attached = cx
                    .background_executor()
                    .spawn(async move {
                        crate::daemon::session::restore_machine_terminal(
                            &config_for_attach,
                            name,
                            cwd_for_attach.as_deref(),
                            saved_for_attach.as_deref(),
                            attach_cols,
                            attach_rows,
                        )
                    })
                    .await;

                let newly_created = saved_address.is_none();
                let orphan = match (&attached, newly_created) {
                    (Ok(session), true) => Some(session.address.clone()),
                    _ => None,
                };
                let attempt = this
                    .update(cx, |this, cx| {
                        if this.remote_attach_generation != generation {
                            return Attempt::Stale;
                        }
                        match attached {
                            Ok(session) => {
                                let address = session.address.clone();
                                log::info!(
                                    "远端终端已挂接: {address}（网格 {}x{}）",
                                    session.cols,
                                    session.rows
                                );
                                // 快照的字节是按守护进程**实际**网格生成的。若它与
                                // 本地 VT 预置的网格不同（attach 时守护进程的 resize
                                // 超时、或另一个 viewer 改过尺寸），必须先对齐再喂
                                // 数据，否则整屏快照会错位——"恢复后 TUI 布局乱掉，
                                // 拖一下窗口才好"。
                                let machine_prefix = address
                                    .split_once('/')
                                    .map(|(machine, _)| machine.to_string());
                                let grid_changed = terminal.update(cx, |terminal, _cx| {
                                    terminal.set_attached_address(address);
                                    terminal.adopt_daemon_grid(session.cols, session.rows)
                                });
                                if grid_changed {
                                    cx.notify();
                                }
                                handle.bind(session.clone());
                                super::daemon_bridge::pump_into(
                                    session,
                                    terminal.clone(),
                                    handle.clone(),
                                    cx,
                                );
                                if let Some(connect_view) = &connect_view {
                                    this.handle_ssh_connect_status(
                                        connect_view,
                                        SshCheckOutcome::Connected,
                                        cx,
                                    );
                                }
                                attached_machine = machine_prefix;
                                // `machine/tN` 是恢复身份，必须在 attach 成功后
                                // 尽快落盘，不能等下一次布局变化。
                                cx.emit(Event::WorkingDirectoryChanged);
                                cx.notify();
                                Attempt::Attached
                            }
                            Err(error) => {
                                log::warn!(
                                    "远端 core 会话连接失败: {error}；{}ms 后重试",
                                    retry_delay.as_millis()
                                );
                                handle.clear();
                                if let Some(connect_view) = &connect_view {
                                    connect_view.update(cx, |view, cx| {
                                        view.set_failed(error, cx);
                                    });
                                }
                                cx.notify();
                                Attempt::Retry
                            }
                        }
                    })
                    .unwrap_or(Attempt::Stale);

                match attempt {
                    Attempt::Attached => {
                        if let Some(machine) = attached_machine.take() {
                            let _ = this.update(cx, |this, cx| {
                                this.poll_port_forward_report(machine, cx);
                            });
                        }
                        break;
                    }
                    Attempt::Stale => {
                        // 视图在连接期间被关闭：新建出来的远端终端没人观看，
                        // 回收它；原本就存在的 `machine/tN` 不能动。
                        if let Some(address) = orphan {
                            cx.background_executor()
                                .spawn(async move {
                                    crate::daemon::session::close_terminal(&address);
                                })
                                .await;
                        }
                        break;
                    }
                    Attempt::Retry => {
                        cx.background_executor().timer(retry_delay).await;
                        retry_delay = (retry_delay * 2).min(REMOTE_ATTACH_RETRY_MAX);
                        let still_current = this
                            .update(cx, |this, cx| {
                                if this.remote_attach_generation != generation {
                                    return false;
                                }
                                if let Some(connect_view) = &connect_view {
                                    connect_view.update(cx, |view, cx| view.set_connecting(cx));
                                }
                                cx.notify();
                                true
                            })
                            .unwrap_or(false);
                        if !still_current {
                            break;
                        }
                    }
                }
            }
        })
        .detach();
    }

    /// 用户的 Retry 按钮：在同一个视图上重新 attach，不先 kill 旧会话。
    pub fn retry_remote_core(&mut self, cx: &mut Context<Self>) {
        if self.legacy_ssh {
            return;
        }
        let Some(handle) = self.attached_session.clone() else {
            return;
        };
        let address = self.terminal.read(cx).attached_address().map(str::to_owned);
        self.connect_remote_core(handle, address, None, cx);
    }

    /// 旧的兼容路径：在本地 core 的 PTY 里运行 `ssh`。
    ///
    /// 只作为用户显式选择的降级方案保留。默认连接必须走
    /// [`Self::new_remote_core_ssh`]；自动回退会掩盖远端部署失败，并让用户
    /// 误以为关掉窗口后远端任务仍会继续。
    pub fn new_persistent_legacy_ssh(
        cx: &mut App,
        ssh_config: &SshConnectionConfig,
        remote_cwd: Option<String>,
        cols: u16,
        rows: u16,
    ) -> Result<Entity<Self>, String> {
        let (program, args, env, _proxy) = crate::ssh::ssh_pty::SshPtyTerminal::build_ssh_command(
            ssh_config,
            remote_cwd.as_deref(),
        )
        .map_err(|e| format!("构造 SSH 命令失败: {e}"))?;

        let env_pairs: Vec<(String, String)> = env.into_iter().collect();

        let address =
            crate::daemon::session::spawn_remote_terminal(&program, &args, &env_pairs, cols, rows)?;
        let hint = Some(crate::workspace::panel::TerminalGridHint { cols, rows });
        let view = Self::attach_existing(cx, &address, None, None, &[], hint)
            .ok_or_else(|| "无法挂接刚创建的远程终端".to_string())?;
        view.update(cx, |this, _cx| {
            this.adopt_legacy_ssh_session(ssh_config.clone(), remote_cwd);
        });
        Ok(view)
    }

    pub fn new_ssh_with_remote_cwd(
        cx: &mut App,
        ssh_config: &SshConnectionConfig,
        remote_cwd: Option<String>,
    ) -> Entity<Self> {
        let remote_cwd = remote_cwd.filter(|cwd| !cwd.trim().is_empty());
        let terminal_view =
            Self::new_ssh_with_initial_remote_cwd(cx, ssh_config, remote_cwd.clone());
        terminal_view.update(cx, |this, _cx| {
            this.pending_remote_cwd_restore = remote_cwd;
        });
        terminal_view
    }

    /// 更新终端标题
    fn update_title(&mut self, cx: &mut Context<Self>) {
        self.title = self.terminal.read(cx).remote_info().map_or_else(
            || "Terminal".into(),
            |(host, username, port)| {
                if port == 22 {
                    format!("{}@{}", username, host)
                } else {
                    format!("{}@{}:{}", username, host, port)
                }
                .into()
            },
        );
        cx.emit(Event::TitleChanged);
    }

    fn handle_terminal_event(
        &mut self,
        terminal: &Entity<Terminal>,
        event: &TerminalEvent,
        source: TerminalEventSource,
        cx: &mut Context<Self>,
    ) {
        match event {
            TerminalEvent::TitleChanged => {
                self.update_title(cx);
            }
            TerminalEvent::Wakeup | TerminalEvent::SelectionsChanged => {
                if source != TerminalEventSource::Local
                    && let Some(connect_view) = self.ssh_connect_view.clone()
                {
                    self.handle_ssh_connect_status(
                        &connect_view,
                        SshCheckOutcome::check(terminal, cx),
                        cx,
                    );
                }
                if source != TerminalEventSource::SshReconnected {
                    self.check_remote_os(terminal.clone(), cx);
                }
                if source == TerminalEventSource::Local {
                    self.poll_wsl_cwd(cx);
                }
                self.check_tab_label_changed(cx);
                // 输出驱动的重绘要合并，不能每帧数据来一发。
                //
                // `handle_remote_data` 每收一帧就 `emit(Wakeup)`，一条大输出
                // 会被切成几十上百帧。每帧都 `cx.notify()` 就是每帧一次
                // 整屏重绘：nvim 滚动/重绘时 CPU 能冲到 400% 以上，界面反而
                // 卡住（渲染线程被重绘请求淹没）。
                //
                // 合并策略与 herdr 的输出时间片同源：一个时间片内只排一次
                // 重绘，把这一片攒下的所有内容一次性画出来。
                let now = Instant::now();
                let last_repaint = self.pending_output_repaint_at;
                let due =
                    last_repaint.is_none_or(|at| now.duration_since(at) >= OUTPUT_REPAINT_INTERVAL);
                if due {
                    self.pending_output_repaint_at = Some(now);
                    cx.notify();
                } else {
                    // 被合并掉的那一帧必须补回来。
                    //
                    // 只做"限流"而不补最后一帧，输出停下时画面会停在合并
                    // 之前的状态——用户看到"最后几行没出来"。这里排一个
                    // 定时器，到点再请求一次；已在排队就不重复排。
                    if self.output_repaint_task.is_none() {
                        // 等「距上次重绘满一个间隔」的**剩余**时间，而不是
                        // 整段间隔：后者会把每一帧都推迟「已经过去的那一段」，
                        // 帧间隔在 16ms 与 16+Δt 之间抖动。见 `output_repaint_wait`。
                        let wait = output_repaint_wait(now, last_repaint.expect("due 为假必有值"));
                        self.output_repaint_task = Some(cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(wait).await;
                            let _ = this.update(cx, |this, cx| {
                                this.output_repaint_task = None;
                                this.pending_output_repaint_at = Some(Instant::now());
                                cx.notify();
                            });
                        }));
                    }
                }
                // 输出边沿要把「正在滚字」同步给 tab（扫光动画用），
                // 并保证输出停下时有一个计时器把状态翻回去。
                if self.sync_agent_streaming(cx) {
                    self.ensure_agent_timer(cx);
                }
            }
            TerminalEvent::WorkingDirectoryChanged(cwd) => {
                self.on_working_directory_changed(cwd, cx);
            }
            TerminalEvent::Bell => {
                self.on_bell(cx);
            }
            TerminalEvent::NotificationReceived { title, body } => {
                self.on_notification(title.clone(), body.clone(), cx);
            }
            TerminalEvent::CloseTerminal => {
                cx.emit(Event::CloseTerminal);
            }
            TerminalEvent::ProcessExited(status) => {
                cx.emit(Event::ProcessExited(*status));
            }
            TerminalEvent::SshAbnormalDisconnect => {
                if source != TerminalEventSource::Local {
                    self.handle_ssh_abnormal_disconnect(cx);
                }
            }
            TerminalEvent::BlinkChanged(blinking) => {
                self.on_blink_changed(*blinking, cx);
            }
            TerminalEvent::PortForwardChanged => {
                if source != TerminalEventSource::Local {
                    self.notify_port_forward(cx);
                }
            }
            // agent 身份或状态变了：先转发给上层（panel → workspace → tab 图标/状态点），
            // 再重绘本视图。转发不带载荷，订阅方用 `agent_tab_state()` 现场取快照。
            TerminalEvent::AgentChanged => {
                cx.emit(Event::AgentChanged);
                cx.notify();
                self.maybe_prompt_hook_install(cx);
                // 状态可能变成 Working/打断待决：把计时器拉起来。
                self.agent_streaming_reported = self.agent_output_streaming(cx);
                self.ensure_agent_timer(cx);
            }
            // shell 刚画完提示符 / 刚收回前台：立刻重查本地前台 agent，
            // 不等 TTL。远程路径在这里早退（见 refresh_foreground_agent）。
            TerminalEvent::ForegroundGroupChanged => {
                self.refresh_foreground_agent_now(cx);
            }
        }
    }

    /// 订阅终端事件（用于重新连接时）
    fn subscribe_terminal_events(
        &mut self,
        terminal: &Entity<Terminal>,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(
            terminal,
            |this: &mut TerminalView, term, event: &TerminalEvent, cx| {
                this.handle_terminal_event(&term, event, TerminalEventSource::SshReconnected, cx);
            },
        )
    }

    /// 订阅 SshConnectView 的重新连接事件
    fn subscribe_ssh_connect_view(
        &mut self,
        connect_view: &Entity<SshConnectView>,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(
            connect_view,
            move |this: &mut TerminalView, _view, event: &crate::ssh_view::connect::Event, cx| {
                let Reconnect { config, target } = event;
                if *target == ReconnectTarget::RemoteCore {
                    log::info!(
                        "远端 core 会话请求重试: {}；保持远端 core 模式",
                        config.host_label()
                    );
                    cx.emit(Event::RetryRemoteCore);
                    return;
                }
                log::info!("重新连接 SSH: {}", config.host_label());

                // 清理旧订阅
                this.terminal_subscription.take();
                this.ssh_connect_subscription.take();

                // 创建新的连接视图
                let new_connect_view =
                    cx.new(|cx| crate::ssh_view::SshConnectView::new(config.clone(), cx));

                // 订阅新视图的重新连接事件并存储订阅
                this.ssh_connect_subscription =
                    Some(this.subscribe_ssh_connect_view(&new_connect_view, cx));

                this.ssh_connect_view = Some(new_connect_view);

                // 创建新的终端
                let remote_cwd = this.current_remote_working_directory(cx);
                let old_terminal = this.terminal.clone();
                let new_terminal = Terminal::new_ssh_with_remote_cwd(cx, config, remote_cwd);
                // 旧终端显式关闭：避免依赖引用计数回收时的 Drop 兜底，
                // 也确保旧 SSH 会话立即断开而非等到下次回收。
                old_terminal.update(cx, |t, _| t.kill());
                // 旧终端的行渲染缓存/扁平化缓存内容属于旧 terminal 实体。
                // 新实体 dirty_rows 初始为空，若保留旧缓存，连接完成的首帧
                // （尚无 Wakeup）可能复用旧终端的文本内容闪现一帧。
                this.row_render_cache.clear();
                this.flattened_render_cache = Default::default();
                this.terminal_subscription =
                    Some(this.subscribe_terminal_events(&new_terminal, cx));
                this.terminal = new_terminal;
                cx.notify();
            },
        )
    }

    pub fn terminal(&self) -> &Entity<Terminal> {
        &self.terminal
    }

    /// 取出全部已缓存的 Kitty 纹理（tab/panel 关闭时释放 GPU 图集用）。
    ///
    /// 调用方必须把返回的纹理逐个 `Window::drop_image`。缓存清空后若视图
    /// 复活（如 undo 恢复），重绘会按需重建纹理，无副作用。
    pub fn take_kitty_textures(&mut self) -> Vec<std::sync::Arc<gpui::RenderImage>> {
        self.kitty_image_cache.take_all()
    }

    /// 标签页被切到后台时释放可重建的渲染缓冲（视口快照 + 行缓存）。
    ///
    /// 不杀进程、不清终端网格；重新切回时 `content_dirty` 会让下一帧重建
    /// 快照。隐藏标签通常有几十个，每个省 1–2 MB，长期挂很多标签时是可观
    /// 的常驻内存。Kitty GPU 纹理需要 `Window` 才能 `drop_image`，单独在
    /// 关闭路径处理。
    pub fn release_background_memory(&mut self, cx: &mut Context<Self>) {
        self.row_render_cache.clear();
        self.flattened_render_cache = Default::default();
        self.terminal.update(cx, |terminal, _| {
            terminal.release_snapshot_buffers();
        });
    }

    pub fn working_directory(&self) -> Option<&PathBuf> {
        self.working_directory.as_ref()
    }

    pub fn ssh_config(&self) -> Option<&SshConnectionConfig> {
        self.ssh_config.as_ref()
    }

    /// 供会话持久化的网格：优先用 `SessionHandle` 缓存的"最后一次声明值"。
    ///
    /// 保存路径（自动保存、复制标签页、分屏）都在 UI 线程上，而
    /// `session::terminal_grid` 是个 150ms 超时的同步 RPC；core 一慢就会
    /// 变成"每个标签卡 150ms"的界面冻结。缓存命中时零成本。
    ///
    /// 只有在没有绑定会话（例如刚恢复、还没 attach 上）时才退回 RPC，
    /// 那时也确实没有"本视图声明过的尺寸"可用。
    fn daemon_grid(&self, address: Option<&str>) -> Option<(u16, u16)> {
        if let Some(grid) = self.attached_session.as_ref().and_then(|h| h.grid()) {
            return Some(grid);
        }
        address.and_then(crate::daemon::session::terminal_grid)
    }

    pub fn session_state(&self, cx: &App) -> TerminalSessionState {
        if let Some(config) = self.ssh_config.clone() {
            // 远程终端同样要记住守护进程地址：否则重开只能重连，远端
            // 正在跑的任务就断了。
            let mut state =
                TerminalSessionState::ssh(config, self.current_remote_working_directory(cx))
                    .with_legacy_ssh(self.legacy_ssh);
            let address = self.terminal.read(cx).attached_address().map(str::to_owned);
            // 与本地终端同理：尺寸要用"守护进程被 resize 成的那一份"，
            // 不能用本地 VT 的 `terminal_bounds`（非活动标签停在构造默认值）。
            // 优先读 `SessionHandle` 缓存：保存路径在 UI 线程上，不该为了一
            // 个尺寸去做 150ms 的同步 RPC。
            let grid = self.daemon_grid(address.as_deref());
            if let TerminalSessionState::Ssh {
                daemon_address,
                daemon_grid,
                ..
            } = &mut state
            {
                *daemon_address = address;
                *daemon_grid = grid;
            }
            return state;
        }

        let cwd = self.current_local_working_directory(cx);
        // 挂接式终端要记住它在守护进程里的地址：重开 deepterm 时靠它
        // 接回**同一个进程**，而不是新建一个 shell 把原来的丢掉。
        let daemon_address = self.terminal.read(cx).attached_address().map(str::to_owned);
        // 记下真实网格尺寸：重开时靠它向守护进程 attach，守护进程据此
        // 先 resize 再生产快照。
        //
        // **不能用本地 VT 的 `terminal_bounds`**：非活动标签从未布局过，那个
        // 值还停在构造时的默认 55×18，存下来等于存了个错的——重开时照它
        // resize，全屏程序就排到错误的列数上。优先读 `SessionHandle` 里记的
        // 那份（就是本视图最后一次 resize 声明给 daemon 的值）。
        let daemon_grid = self.daemon_grid(daemon_address.as_deref());
        TerminalSessionState::Local {
            cwd: cwd.map(|path| path.to_string_lossy().to_string()),
            command: self.command.clone(),
            args: self.command_args.clone(),
            daemon_address,
            daemon_grid,
        }
    }

    /// 终止该视图背后的终端（本地 shell 进程 / 远程 SSH 连接），用于替换或关闭前主动回收资源。
    pub fn kill(&self, cx: &mut App) {
        self.terminal.update(cx, |terminal, _| {
            terminal.kill();
        });
    }

    /// 本标签页是否是一个 WSL 终端（命令是 `wsl.exe` 之类的启动器）。
    ///
    /// `cfg!(windows)` 前置：WSL 标签页只在 Windows 上存在。非 Windows 上即使
    /// 命令名恰好叫 `wsl` 也必须返回 `false`，否则下面两条 WSL 分支会生效——
    /// 给普通 shell 注入 WSLENV，或把它的 `/home/...` 翻成打不开的 UNC 路径。
    fn is_wsl_terminal(&self) -> bool {
        if !cfg!(windows) {
            return false;
        }
        self.command
            .as_deref()
            .is_some_and(crate::utils::wsl::is_wsl_command)
    }

    fn current_local_working_directory(&self, cx: &App) -> Option<PathBuf> {
        if let Some(cwd) = self.cached_working_directory.as_deref() {
            return Some(PathBuf::from(cwd));
        }

        // WSL：cwd 在 **Linux 侧**，形状是 `/home/you/...`。
        //
        // 绝不能拿 `process_cwd`（Windows 进程 cwd 查询）来填：那是 `wsl.exe`
        // 这个 Windows 进程的目录，会被翻译成 `/mnt/c/...`（宿主目录），与发行版
        // 里的 shell 位置毫无关系。只能用 shell 自己上报的 OSC 7，或一次
        // `wsl.exe -- pwd` 量出来的发行版家目录。
        if self.is_wsl_terminal() {
            return self
                .wsl_cwd
                .as_deref()
                .map(PathBuf::from)
                .or_else(|| self.working_directory.clone());
        }

        let terminal = self.terminal.read(cx);
        terminal
            .reported_working_directory()
            .map(PathBuf::from)
            // 进程 cwd 只读后台缓存（local_process_cwd 刷新），不在 UI 线程起 lsof
            .or_else(|| self.process_cwd.cwd.clone())
            .or_else(|| self.working_directory.clone())
    }

    /// 读取并按需后台刷新本地 shell 进程的实时 cwd（PEB / lsof / /proc）。
    ///
    /// 查询移到后台线程：此前按键、标签刷新、拖拽等高频路径在 UI 线程
    /// 同步起 lsof 子进程，单次可达几十到几百毫秒，造成明显卡顿。
    /// 节流按平台分：unix 缓存 2 秒内复用（`PROCESS_CWD_TTL`，lsof 贵）；
    /// windows 的 PEB 读是微秒级、不节流，每次调用都刷（cd 后即时跟随），
    /// 靠 in-flight 防抖合并并发，期间返回旧值。
    /// 无 pid（远程终端/尚未启动）也记录时间戳，避免重复进入。
    fn local_process_cwd(&mut self, cx: &mut Context<Self>) -> Option<PathBuf> {
        // windows：TTL 缓存不再节流，每次调用都派一次后台查询。
        //
        // cwd 只能靠「问 OS」拿（见上方 doc：PowerShell/cmd 无 OSC 7，
        // `Set-Location` 不给任何可观测事件）。unix 上这一问是起 lsof
        // 子进程（几十~几百毫秒），必须 TTL 节流；windows 上只是
        // OpenProcess + ReadProcessMemory，微秒级——节流换不来什么，
        // 反而把「cd 后跟随」拖慢到 TTL（prompt 输出到达时 PEB 早已
        // 更新，立刻查就能拿到新值）。in-flight 防抖保证同时至多一个
        // 查询，调用再密也只会合并。
        #[cfg(windows)]
        let cache_fresh = false;
        #[cfg(not(windows))]
        let cache_fresh = self
            .process_cwd
            .checked_at
            .is_some_and(|at| at.elapsed() < PROCESS_CWD_TTL);
        if cache_fresh || self.process_cwd.refresh_in_flight {
            // 查询在途时返回旧值（见下）。在途的查询可能在 cd 生效前
            // 就读走了 PEB，结果会停留在旧目录——排一次「落地后唤醒」
            // 补查，避免此后再无输出时卡死在旧值。见
            // `schedule_process_cwd_recheck`。
            #[cfg(windows)]
            self.schedule_process_cwd_recheck(cx);
            return self.process_cwd.cwd.clone();
        }

        let Some(pid) = self.terminal.read(cx).child_process_id else {
            // 无 pid：记录检查时间，避免每次调用都重走到这里
            self.process_cwd.checked_at = Some(Instant::now());
            return self.process_cwd.cwd.clone();
        };

        self.process_cwd.refresh_in_flight = true;
        cx.spawn(async move |this, cx| {
            let cwd = cx
                .background_executor()
                .spawn(async move {
                    crate::builtin_commands::PathResolver::query_process_working_directory(pid)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // cwd 变了要**主动发事件**（仅 windows），不能只 `notify()`。
                //
                // tab 标签里含 cwd（见 `tab_label`），侧边栏又是靠
                // `TitleChanged` 把文件树换根到本终端的 cwd。只重绘的话标签
                // 文字会变（渲染时重算），但订阅方收不到通知，文件树就停在
                // 旧目录——要等下一次终端输出事件才补上。
                //
                // 这条对没有 OSC 7 的 shell 尤其关键：windows 的
                // PowerShell/cmd 不上报 OSC 7，进程 cwd 查询是唯一来源。
                // OSC 7 优先（见 `current_local_working_directory`），所以它
                // 仍在上报时以 `WorkingDirectoryChanged` 为准，这里只在
                // 进程查询是唯一来源时补一次通知。
                //
                // `cfg(windows)`：unix 上 OSC 7 / shell integration 一直在供
                // cwd，事件早已由 `WorkingDirectoryChanged` 发出；在这里补发只会
                // 让无 OSC 7 的 unix shell 多触发一轮文件树换根——那是超出
                // 「Windows 兼容」范围的既有行为变更，故不启用。
                #[cfg(windows)]
                if this.process_cwd.cwd.as_deref() != cwd.as_deref()
                    && this.cached_working_directory.is_none()
                    && this
                        .terminal
                        .read(cx)
                        .reported_working_directory()
                        .is_none()
                {
                    cx.emit(Event::TitleChanged);
                }
                this.process_cwd = ProcessCwdCache {
                    cwd,
                    checked_at: Some(Instant::now()),
                    refresh_in_flight: false,
                    // 已排期的「过期后唤醒」可能还在等这次查询落地，别把它清掉
                    recheck_scheduled: this.process_cwd.recheck_scheduled,
                };
                cx.notify();
            });
        })
        .detach();
        self.process_cwd.cwd.clone()
    }

    /// 查询在途时排一次「落地后唤醒补查」。
    ///
    /// windows 上 `local_process_cwd` 每次调用都会派查询（TTL 不再节流），
    /// 唯一的盲区是「prompt 输出到达时恰有查询在途」：那次查询可能在
    /// cd 生效前就读走了 PEB，落地结果停在旧目录——此后若再无输出，
    /// 没有任何东西会再触发查询，标签与文件树就卡死在旧值。这里补一个
    /// 唤醒：醒来时若查询已落地就立即补派一次（此时 PEB 必然是新值）。
    ///
    /// 调用点保证了查询在途（windows 的 `cache_fresh` 恒为 false，
    /// 走到排程必然是 `refresh_in_flight`），固定短间隔等它落地即可。
    /// 防抖：同一时刻至多一个唤醒任务（`recheck_scheduled`）；醒来仍在
    /// 在途就再排一次，落地后的补派会让任务自然终止。
    #[cfg(windows)]
    fn schedule_process_cwd_recheck(&mut self, cx: &mut Context<Self>) {
        if self.process_cwd.recheck_scheduled {
            return;
        }
        self.process_cwd.recheck_scheduled = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(50))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.process_cwd.recheck_scheduled = false;
                this.local_process_cwd(cx);
            });
        })
        .detach();
    }

    /// 按需后台检测本地前台 agent，结果写回 `Terminal::apply_detected_agent`。
    ///
    /// 与 [`Self::local_process_cwd`] 同构：TTL + in-flight 防抖，过期期间不重复
    /// 派活。检测本身在后台线程跑（macOS 走 `sysctl`、Linux 读 `/proc`），
    /// `tcgetpgrp` 拿到的前台进程组在检测期间可能已经消失——那类情况返回
    /// [`LocalAgentProbe::Unavailable`]，**不**当成「agent 退出了」。
    ///
    /// 写回走 `apply_detected_agent` 而不是 `set_foreground_agent`：后者会把
    /// 「查不了」当成「确认没有 agent」，进而清掉 hook 建立的会话状态，
    /// tab 上的图标和状态点会跟着闪。
    ///
    /// 远程终端直接返回：远程的 `1337;Proc=` 已在 `Terminal` 侧同步检测过了。
    ///
    /// # 为什么要 `now`
    ///
    /// 纯 TTL 轮询有一个等不到的盲区：agent 画完首屏就坐下等按键，此后 pty
    /// 不再有输出 → 没有 `Wakeup` → 没有调用点 → 图标要么延迟到下一次任意
    /// 输出，要么永远不出现。tty7 的解法是在读线程里按「提示符标记」与
    /// 「前台组变化」两个**事件**驱动探测（`daemon/pane.rs` 的 `poll_now`），
    /// 间隔只是兜底。这里用 OSC 133 提示符标记做同一个信号：shell 画完
    /// 提示符意味着上一条命令结束，此刻前台是 agent 还是 shell 正好要重新
    /// 判一次。
    ///
    /// 仅 unix：本地检测要 `tcgetpgrp`（无 fd 的平台上不存在这个概念）与
    /// `/proc`（Linux）/ `KERN_PROCARGS2`（macOS），`Terminal::detect_agent_for_local`
    /// 本身就是 `#[cfg(unix)]`。非 unix 保留空实现而不是删掉调用点——调用点在
    /// `do_check_tab_label_changed` 里，与平台无关。
    #[cfg(unix)]
    fn refresh_foreground_agent(&mut self, cx: &mut Context<Self>) {
        self.refresh_foreground_agent_inner(false, cx);
    }

    /// 同上，但**绕过 TTL**：由 OSC 133 提示符标记（[`crate::terminal::Event`]
    /// 的 `ForegroundGroupChanged`）触发。
    ///
    /// 仍然受 in-flight 防抖约束——上一发还没回来就不重复派，否则一次
    /// `cd` 引发的连串提示符重绘会攒出多个后台任务。
    #[cfg(unix)]
    fn refresh_foreground_agent_now(&mut self, cx: &mut Context<Self>) {
        self.refresh_foreground_agent_inner(true, cx);
    }

    #[cfg(unix)]
    fn refresh_foreground_agent_inner(&mut self, force: bool, cx: &mut Context<Self>) {
        // 兜底间隔。事件驱动（提示符标记）负责「及时」，这个间隔只负责
        // 「没集成 shell 时也不会完全瞎」。从 2s 降到 500ms：识别滞后是用户
        // 明确抱怨的症状，而检测本身只是两次 syscall + 一次 `/proc` 读。
        const TTL: Duration = Duration::from_millis(500);

        if self.is_remote(cx) {
            return;
        }
        // 挂接式终端：前台进程由**守护进程**探（它持有 PTY），并经
        // `Kind::Meta` 推给 `Terminal::apply_daemon_meta`。本进程没有 fd，
        // `detect_agent_for_local` 只会拿 `None` 返回 `Unavailable`，白起
        // 一个后台任务、白扫一遍 `sysctl`。
        if self.terminal.read(cx).is_attached() {
            return;
        }

        let cache_fresh = self
            .foreground_agent
            .checked_at
            .is_some_and(|at| at.elapsed() < TTL);
        if !force && cache_fresh {
            return;
        }
        if self.foreground_agent.refresh_in_flight {
            return;
        }

        let (fd, shell_pgid) = {
            let term = self.terminal.read(cx);
            (term.pty_master_fd(), term.shell_process_group_id())
        };

        self.foreground_agent.refresh_in_flight = true;
        let terminal = self.terminal.clone();
        cx.spawn(async move |this, cx| {
            let probe = cx
                .background_executor()
                .spawn(async move { Terminal::detect_agent_for_local(fd, shell_pgid) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.foreground_agent = ForegroundAgentCache {
                    checked_at: Some(Instant::now()),
                    refresh_in_flight: false,
                };
                // 结论不变时 `apply_detected_agent` 自己不发事件，
                // 所以这里无需再比一次新旧——重复调用是廉价的。
                terminal.update(cx, |term, cx| term.apply_detected_agent(probe, cx));
            });
        })
        .detach();
    }

    /// 非 unix：本地 agent 检测不可用（见 unix 版文档）。
    ///
    /// 远程 SSH tab 仍能通过 `1337;Proc=` 得到 agent 身份——那条路径在
    /// `Terminal::try_handle_osc_sequence` 里，与平台无关。
    #[cfg(not(unix))]
    fn refresh_foreground_agent(&mut self, _cx: &mut Context<Self>) {}

    /// 非 unix：同上，无本地检测可做（见 unix 版文档）。
    #[cfg(not(unix))]
    fn refresh_foreground_agent_now(&mut self, _cx: &mut Context<Self>) {}

    /// 确保 agent 计时器在跑（打断宽限窗 / 静默过期）。
    ///
    /// 只在有待办事项时排一次，到点跑完就清掉自己，所以静止的 agent 不会让
    /// 渲染循环空转。
    ///
    /// 轮询间隔取「离下一件待办还有多久」的一半：宽限窗未过时是亚秒级，
    /// 只剩静默过期时是分钟级——一个 30 分钟的等待不该变成上千次唤醒。
    /// 期限提前了（比如用户按了 Esc）就撤掉旧任务重排，否则打断的结算会被
    /// 静默过期的长定时器拖到几十分钟以后。
    fn ensure_agent_timer(&mut self, cx: &mut Context<Self>) {
        let delay = {
            let term = self.terminal.read(cx);
            if !term.has_pending_agent_timers() {
                // 没有待办：在途的定时器醒来也只是空跑，撤掉。
                self.agent_timer_task = None;
                return;
            }
            term.agent_timer_delay(Duration::from_millis(250))
        };
        let deadline = Instant::now() + delay;
        // 已有在途任务且它醒得不比新的晚 → 什么都不用做。
        if let Some((_, scheduled)) = &self.agent_timer_task
            && *scheduled <= deadline
        {
            return;
        }
        // 期限提前了：撤掉旧任务（drop 即取消）重排一个。
        self.agent_timer_task = None;
        let terminal = self.terminal.clone();
        self.agent_timer_task = Some((
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(delay).await;
                let _ = this.update(cx, |this, cx| {
                    // 只有还是我们这个任务时才清掉并重排——期间可能已经换成了
                    // 一个期限更早的新任务。
                    let ours = this
                        .agent_timer_task
                        .as_ref()
                        .is_some_and(|(_, scheduled)| *scheduled == deadline);
                    if ours {
                        this.agent_timer_task = None;
                    }
                    terminal.update(cx, |term, cx| {
                        term.settle_agent_interrupt(cx);
                        term.expire_stale_agent(cx);
                    });
                    if ours {
                        // 输出窗口可能刚好到点：把「已经停了」补报给 tab，
                        // 然后重排下一轮（静默过期 / 输出窗口）。
                        this.sync_agent_streaming(cx);
                        this.ensure_agent_timer(cx);
                    }
                });
            }),
            deadline,
        ));
    }

    fn current_remote_working_directory(&self, cx: &App) -> Option<String> {
        self.cached_working_directory
            .clone()
            .or_else(|| {
                self.terminal
                    .read(cx)
                    .reported_working_directory()
                    .map(String::from)
            })
            .or_else(|| self.pending_remote_cwd_restore.clone())
    }

    /// Hover at a view position: map the pixels to a grid cell, hit-test
    /// against the live snapshot, and refresh `hovered_link`.
    /// Shared by mouse-move hover and mouse-down click (click must not rely
    /// on a possibly stale/missing hover cache).
    fn hover_at_position(
        &mut self,
        position: gpui::Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> Option<HoveredLink> {
        let (row, col) = {
            let terminal = self.terminal.read(cx);
            let rel = position - terminal.terminal_bounds.bounds.origin;
            if rel.x < px(0.0) || rel.y < px(0.0) {
                return None;
            }
            let cell_width = terminal.terminal_bounds.cell_width;
            let line_height = terminal.terminal_bounds.line_height;
            let content = terminal.last_content();
            let col = (rel.x.as_f32() / cell_width.as_f32()).floor() as usize;
            let row = (rel.y.as_f32() / line_height.as_f32()).floor() as usize;
            if col >= content.cols || row >= content.rows {
                return None;
            }
            (row, col)
        };
        let link = self.hit_test_link(row, col, cx);
        if self.hovered_link != link {
            self.hovered_link = link.clone();
            cx.notify();
        }
        link
    }

    /// Activate a hovered link. Returns true when the click is consumed
    /// (opened or deliberately swallowed) and must not start a selection.
    fn activate_hovered_link(
        &self,
        link: &HoveredLink,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match link.kind {
            HoveredLinkKind::Url => {
                // 关键安全：仅 http(s) 经白名单二次校验后外部打开。
                crate::utils::safe_open::open_url_safely(link.url.as_ref());
                true
            }
            HoveredLinkKind::OscHyperlink => {
                let lower = link.url.as_ref().to_ascii_lowercase();
                if lower.starts_with("http://") || lower.starts_with("https://") {
                    crate::utils::safe_open::open_url_safely(link.url.as_ref());
                    return true;
                }
                // `file://` OSC8: fall through to OpenPath.
                if let Some(ref resolved) = link.resolved_path {
                    self.emit_open_path_for_link(
                        resolved.clone(),
                        link.line,
                        link.col,
                        link.ssh_config.clone(),
                        window,
                        cx,
                    );
                    return true;
                }
                // Unknown scheme: swallow the click so it
                // never starts a text selection.
                true
            }
            HoveredLinkKind::FilePath => {
                if let Some(ref resolved) = link.resolved_path {
                    self.emit_open_path_for_link(
                        resolved.clone(),
                        link.line,
                        link.col,
                        link.ssh_config.clone(),
                        window,
                        cx,
                    );
                }
                true
            }
        }
    }

    /// Hit-test a grid position while the link modifier is held.
    /// Priority: OSC8 hyperlink > URL regex > inferred file path.
    /// Each terminal read is scoped so the `&mut self` file-hit below never
    /// aliases a live borrow.
    fn hit_test_link(&mut self, row: usize, col: usize, cx: &App) -> Option<HoveredLink> {
        // 三种候选一次命中测试拿全（见 `link_hits_at` 的同格记忆）。
        let hits = self.link_hits_at(row, col, cx);
        // 1. Explicit OSC8 hyperlink (highest priority).
        if let Some((uri, _id, start_col, end_col)) = hits.hyperlink.as_ref()
            && let Some(link) =
                self.hovered_for_osc_uri(uri, row, *start_col, *end_col, hits.file.as_ref())
        {
            return Some(link);
        }
        // Unknown scheme: fall through to URL/file detection on the
        // display text (the visible filename may still be clickable).
        // 2. Regex URL.
        if let Some((url, start_col, end_col)) = hits.url {
            return Some(HoveredLink {
                kind: HoveredLinkKind::Url,
                url,
                row,
                start_col,
                end_col,
                resolved_path: None,
                line: None,
                col: None,
                ssh_config: None,
            });
        }
        // 3. Inferred file path.
        let hit = hits.file?;
        self.hovered_for_file_hit(&hit, row, cx)
    }

    /// 命中测试的取数层：同一格、且终端内容/视口/布局都没变时复用上次结果，
    /// 否则现算并写回记忆（见 [`LinkHitMemo`]）。
    fn link_hits_at(&mut self, row: usize, col: usize, cx: &App) -> LinkHits {
        let (generation, display_offset, cols, rows) = {
            let terminal = self.terminal.read(cx);
            let content = terminal.last_content();
            (
                terminal.content_generation,
                content.display_offset,
                content.cols,
                content.rows,
            )
        };
        if let Some(memo) = &self.link_hit_memo
            && memo.row == row
            && memo.col == col
            && memo.generation == generation
            && memo.display_offset == display_offset
            && memo.cols == cols
            && memo.rows == rows
        {
            return memo.hits.clone();
        }
        let hits = self
            .terminal
            .read(cx)
            .link_hits_at_viewport_position(row, col);
        self.link_hit_memo = Some(LinkHitMemo {
            row,
            col,
            generation,
            display_offset,
            cols,
            rows,
            hits: hits.clone(),
        });
        hits
    }

    fn hovered_for_osc_uri(
        &mut self,
        uri: &str,
        row: usize,
        start_col: usize,
        end_col: usize,
        file_hit: Option<&crate::terminal::file_link_detector::FileHit>,
    ) -> Option<HoveredLink> {
        let trimmed = uri.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return Some(HoveredLink {
                kind: HoveredLinkKind::OscHyperlink,
                url: trimmed.to_string().into(),
                row,
                start_col,
                end_col,
                resolved_path: None,
                line: None,
                col: None,
                ssh_config: None,
            });
        }
        if lower.starts_with("file://") {
            // Display text may carry `:line:col` (e.g. `foo.rs:12` linked to
            // `file:///abs/foo.rs`); the hit test already ran the file
            // detector on the same cell, reuse that result.
            let (line, col_num) = file_hit.map(|h| (h.line, h.col)).unwrap_or((None, None));
            let is_remote = self.ssh_config.is_some();
            if is_remote {
                let remote_path = parse_file_uri_remote_path(trimmed)?;
                return Some(HoveredLink {
                    kind: HoveredLinkKind::OscHyperlink,
                    url: trimmed.to_string().into(),
                    row,
                    start_col,
                    end_col,
                    resolved_path: Some(remote_path),
                    line,
                    col: col_num,
                    ssh_config: self.ssh_config.clone(),
                });
            }
            let local_path = parse_file_uri_local_path(trimmed)?;
            // Local OSC8 file links point at absolute paths; still verify
            // existence so stale links never navigate (cached, see hover).
            if !self.cached_path_exists(&local_path) {
                return None;
            }
            return Some(HoveredLink {
                kind: HoveredLinkKind::OscHyperlink,
                url: trimmed.to_string().into(),
                row,
                start_col,
                end_col,
                resolved_path: Some(local_path.to_string_lossy().to_string()),
                line,
                col: col_num,
                ssh_config: None,
            });
        }
        None
    }

    fn hovered_for_file_hit(
        &mut self,
        hit: &crate::terminal::file_link_detector::FileHit,
        row: usize,
        cx: &App,
    ) -> Option<HoveredLink> {
        if let Some(ssh_config) = self.ssh_config.clone() {
            let cwd = self.current_remote_working_directory(cx);
            let resolved =
                crate::builtin_commands::PathResolver::resolve_remote(&hit.path, cwd.as_deref())?;
            // Hover shows immediately; existence is validated asynchronously
            // on click (SFTP round-trip must not block mouse-move).
            return Some(HoveredLink {
                kind: HoveredLinkKind::FilePath,
                url: hit.raw.clone().into(),
                row,
                start_col: hit.start_col,
                end_col: hit.end_col,
                resolved_path: Some(resolved),
                line: hit.line,
                col: hit.col,
                ssh_config: Some(ssh_config),
            });
        }
        let cwd = self.current_local_working_directory(cx);
        let ctx = crate::builtin_commands::LocalPathContext {
            working_directory: cwd.clone(),
            process_cwd: cwd,
        };
        let resolved = crate::builtin_commands::PathResolver::resolve_local(&hit.path, &ctx);
        // Existence check kills false positives (`ls` prose vs real files).
        // Both files and directories are clickable. Cached with a short TTL
        // so sweeping the mouse across one file doesn't stat per mousemove.
        if !self.cached_path_exists(&resolved) {
            return None;
        }
        Some(HoveredLink {
            kind: HoveredLinkKind::FilePath,
            url: hit.raw.clone().into(),
            row,
            start_col: hit.start_col,
            end_col: hit.end_col,
            resolved_path: Some(resolved.to_string_lossy().to_string()),
            line: hit.line,
            col: hit.col,
            ssh_config: None,
        })
    }

    /// Cached `metadata` existence check for link hover (short TTL, bounded).
    fn cached_path_exists(&mut self, path: &std::path::Path) -> bool {
        const TTL: Duration = Duration::from_secs(2);
        const MAX_ENTRIES: usize = 256;
        if let Some((exists, at)) = self.file_hover_stat_cache.get(path)
            && at.elapsed() < TTL
        {
            return *exists;
        }
        let exists = std::fs::metadata(path).is_ok();
        if self.file_hover_stat_cache.len() >= MAX_ENTRIES {
            self.file_hover_stat_cache.clear();
        }
        self.file_hover_stat_cache
            .insert(path.to_path_buf(), (exists, Instant::now()));
        exists
    }

    /// Emit `Event::OpenPath` for a clicked link. Remote paths are validated
    /// asynchronously (SFTP `metadata`) so a stale hover never opens an
    /// error tab; local paths were already validated on hover.
    fn emit_open_path_for_link(
        &self,
        resolved: String,
        line: Option<u32>,
        col: Option<u32>,
        ssh_config: Option<SshConnectionConfig>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ssh_config) = ssh_config else {
            let terminal_cwd = self
                .current_local_working_directory(cx)
                .map(|p| p.to_string_lossy().to_string());
            cx.emit(Event::OpenPath {
                path: resolved,
                line,
                col,
                ssh_config: None,
                terminal_cwd,
            });
            return;
        };
        // Remote: validate existence in the background, then emit.
        // NOTE: terminal_cwd is read inside the update below (at validation
        // completion time) so a `cd` during the SFTP round-trip still lands
        // the tree on the fresh cwd.
        cx.spawn(async move |this, cx| {
            let exists = cx
                .background_executor()
                .spawn({
                    let ssh_config = ssh_config.clone();
                    let resolved = resolved.clone();
                    async move {
                        use crate::file_manager::filesystem::FileSystem;
                        let backend =
                            crate::file_manager::filesystem::RemoteFileSystem::new(ssh_config);
                        backend
                            .metadata(&std::path::PathBuf::from(&resolved))
                            .is_ok()
                    }
                })
                .await;
            if !exists {
                log::warn!("Cmd+Click: remote path does not exist: {resolved:?}");
                return;
            }
            let _ = this.update(cx, |this, cx| {
                cx.emit(Event::OpenPath {
                    path: resolved,
                    line,
                    col,
                    ssh_config: Some(ssh_config),
                    terminal_cwd: this.current_remote_working_directory(cx),
                });
            });
        })
        .detach();
    }

    pub fn title(&self) -> SharedString {
        self.title.clone()
    }

    /// 生成用于 TabBar 的标签文本。
    /// 格式：
    /// - shell 在前台时：`shell_name: ~/shortened/cwd`
    /// - 有前台应用时：`process_name: ~/shortened/cwd`（若 cwd 获取不到则只显示进程名）
    pub fn tab_label(&self, cx: &App) -> String {
        let term = self.terminal.read(cx);

        // 远程终端：HostName - process: ~/cwd
        //
        // **判据不能只是 `term.is_remote()`。** 远端 core 的终端在本进程看来
        // 是 `TerminalType::Attached`（PTY 在远端 holder 里，本地只是挂接者），
        // `is_remote()` 恒为 false。只认 `is_remote()` 的话它会掉进下面的本地
        // 分支：本机没有 PTY fd、拿不到前台进程，`cwd` 也只能取到本机目录，
        // 两者都为空时就显示成 "Local Terminal"——重启 GUI 后远端标签变成
        // "Local Terminal" 就是这么来的。
        //
        // 只要这个视图带着 SSH 配置，它就是一台远程主机上的终端，与"谁持有
        // PTY""谁建立 SSH"无关。
        if term.is_remote() || self.ssh_config.is_some() {
            let host = self
                .ssh_config
                .as_ref()
                .map(|c| c.nickname.clone().unwrap_or_else(|| c.host.clone()))
                .unwrap_or_else(|| self.title().to_string());
            let process = term
                .remote_process_name()
                // GUI 重开后历史 OSC 不再重放，空闲标签的进程名由守护进程
                // 快照补（`apply_daemon_meta`）；它报 `None` 表示前台就是
                // 这个 shell，回落成 shell 名才能维持 `host · zsh` 的形态。
                .or_else(|| term.shell_name());
            let username = self.ssh_config.as_ref().map(|c| c.username.as_str());
            let cwd = self
                .current_remote_working_directory(cx)
                .map(|p| {
                    if let Some(user) = username {
                        let home_path = format!("/home/{}", user);
                        if p == home_path {
                            return "~".to_string();
                        }
                        let home_prefix = format!("{}/", home_path);
                        if let Some(rest) = p.strip_prefix(&home_prefix) {
                            return format!("~/{}", rest);
                        }
                    }
                    if p == "/home" { "/home".to_string() } else { p }
                })
                .unwrap_or_default();
            let mut parts = Vec::with_capacity(2);
            if let Some(proc) = process {
                parts.push(proc.to_string());
            }
            if !cwd.is_empty() {
                parts.push(cwd);
            }
            return if parts.is_empty() {
                host
            } else {
                format!("{} - {}", host, parts.join(": "))
            };
        }

        let process_name = term
            .foreground_process_name()
            .or_else(|| term.shell_name().map(|s| s.to_string()));

        // 优先走 current_local_working_directory：它认得 WSL（Linux 侧 cwd，
        // 见其文档），而这里的三段 fallback 全是 Windows 侧视角——WSL 标签页
        // 会落到 `process_cwd`，显示成 `/mnt/c/Users/...` 这种宿主路径。
        // 不在标签/拖拽路径同步起 lsof（由 do_check_tab_label_changed 后台预热）。
        let cwd = self.current_local_working_directory(cx);

        let cwd_display = cwd.as_ref().and_then(|p| {
            let path = p.to_string_lossy();
            let home = dirs::home_dir()?;
            let home_str = home.to_string_lossy();
            if path.starts_with(home_str.as_ref()) {
                Some(format!("~{}", &path[home_str.len()..]))
            } else {
                Some(path.to_string())
            }
        });

        match (process_name, cwd_display) {
            (Some(proc), Some(cwd)) => format!("{}: {}", proc, cwd),
            (Some(proc), None) => proc,
            (None, Some(cwd)) => cwd,
            (None, None) => "Local Terminal".to_string(),
        }
    }

    /// herdr 风格的标签两段式文本：`(名称, 目录)`。
    ///
    /// herdr 的 terminals-bar 把标签拆成「名字」与「所在目录」两段：名字用
    /// 主文字色、目录用弱化色，中间留一个 gap——一条标签同时回答「这是什么」
    /// 和「在哪儿」。deepterm 的 `tab_label` 把两者拼成一个字符串喂给旧版
    /// 单行标签，这里按同样的信息源拆开，名字仍是 `tab_label` 的前半段，
    /// 保证搜索/拖拽预览等旧调用点行为不变。
    ///
    /// 返回值里目录为空串表示没有可显示的目录（远程尚未上报、取不到 cwd），
    /// 调用方据此不画第二段。
    pub fn tab_title_parts(&self, cx: &App) -> (String, String) {
        let term = self.terminal.read(cx);

        // 与 [`Self::tab_label`] 同一个判据：远端 core 的终端是 `Attached`，
        // `is_remote()` 为 false，但它确实在远端主机上。只认 `is_remote()`
        // 会让重启后的远端标签显示成本地的 "Local Terminal"。
        if term.is_remote() || self.ssh_config.is_some() {
            let host = self
                .ssh_config
                .as_ref()
                .map(|c| c.nickname.clone().unwrap_or_else(|| c.host.clone()))
                .unwrap_or_else(|| self.title().to_string());
            let process = term
                .remote_process_name()
                // 同 `tab_label`：重启后空闲标签靠守护进程快照补 shell 名。
                .or_else(|| term.shell_name());
            let username = self.ssh_config.as_ref().map(|c| c.username.as_str());
            let cwd = self
                .current_remote_working_directory(cx)
                .map(|p| {
                    if let Some(user) = username {
                        let home_path = format!("/home/{}", user);
                        if p == home_path {
                            return "~".to_string();
                        }
                        let home_prefix = format!("{}/", home_path);
                        if let Some(rest) = p.strip_prefix(&home_prefix) {
                            return format!("~/{}", rest);
                        }
                    }
                    if p == "/home" { "/home".to_string() } else { p }
                })
                .unwrap_or_default();
            // 远程：名字段带上主机，目录段是远端 cwd。进程名在 herdr 里是
            // 程序方块的身份（图标已说明），这里只在没有进程名时退而用它。
            let name = match process {
                Some(proc) => format!("{} · {}", host, proc),
                None => host,
            };
            return (name, cwd);
        }

        let process_name = term
            .foreground_process_name()
            .or_else(|| term.shell_name().map(|s| s.to_string()));
        let cwd = self.current_local_working_directory(cx);
        let cwd_display = cwd.as_ref().and_then(|p| {
            let path = p.to_string_lossy();
            let home = dirs::home_dir()?;
            let home_str = home.to_string_lossy();
            if path.starts_with(home_str.as_ref()) {
                Some(format!("~{}", &path[home_str.len()..]))
            } else {
                Some(path.to_string())
            }
        });

        match (process_name, cwd_display) {
            (Some(proc), Some(cwd)) => (proc, cwd),
            (Some(proc), None) => (proc, String::new()),
            // 没有前台程序（shell 自己）：名字用 shell 名，目录单独一段。
            (None, Some(cwd)) => (term.shell_name().unwrap_or("Terminal").to_string(), cwd),
            (None, None) => ("Local Terminal".to_string(), String::new()),
        }
    }

    /// Tab 图标/状态点所需的 agent 快照：`(身份, 回合状态)`。
    ///
    /// 两者在同一个 `terminal.read` 里取出，保证不会读到「新身份配旧状态」的
    /// 撕裂帧——`AgentChanged` 的订阅方紧接着就要拿它去改 tab。
    ///
    /// 没有 agent 时身份为 `None`，状态回落 `AgentStatus::default()`（`Idle`）：
    /// 此时调用方应当忽略状态，只用 `None` 去把 tab 图标换回 OS 图标。
    /// 当前前台程序在 `crate::programs` 表里的外观（图标 / 方块色 / 名称）。
    ///
    /// 输入是**同一次探测**产出的 argv 与（可能的）agent 身份：
    ///
    /// - 本地终端：`Terminal::foreground_argv` 是 `tcgetpgrp` + `/proc` /
    ///   `sysctl` 拿到的前台进程命令行，`vim` / `node .../vite` 都能认出来；
    ///   shell 回到前台时 argv 为 `None`，直接按 shell 名解析。
    /// - 远程终端：没有本机进程可查，退回 SSH 上报的前台进程名
    ///   （[`Terminal::remote_process_name`]）与 shell 名。
    ///
    /// agent 身份优先：它是唯一知道「我到底是谁」的来源，进程名常被包装成
    /// `node` / `python`。这与 herdr 的 `programs::of(app, argv)` 同一套顺序。
    pub fn foreground_program(&self, cx: &App) -> crate::programs::Program {
        let term = self.terminal.read(cx);
        let own_argv = term.foreground_argv();
        // agent 身份优先，但**不能与前台程序自相矛盾**。
        //
        // `programs::of` 的第一步就是"agent 自报优先"，它直接返回、根本不看
        // argv。只要 `foreground_agent` 里残留着上一个 agent，图标就会停在
        // 那个 agent 上，而标签文字取自 argv、显示的是真正的前台程序——
        // "文字写 nvim、图标画 claude"。
        //
        // 判据与守护进程侧共用 [`CLIAgent::self_report_still_holds`]，两个
        // 进程边界不能各写一套；那段注释解释了为什么失效的身份必须丢弃。
        let agent = term
            .foreground_agent()
            .filter(|agent| agent.self_report_still_holds(own_argv));
        let app = agent.map(|agent| agent.slug());
        let remote = term.remote_process_name();
        let shell = term.shell_name();
        if own_argv.is_none()
            && let Some(name) = remote
        {
            // 远程：只有进程名，够查表了（`claude` / `vim` / `htop` …）。
            return crate::programs::of(app, &[name.to_string()]);
        }
        match own_argv {
            Some(argv) if !argv.is_empty() => crate::programs::of(app, argv),
            // 前台是 shell（没有前台程序）：按 shell 程序路径解析，
            // 让标签显示 `Shell` 的绿色终端方块而不是空图标。
            _ => crate::programs::of(
                app,
                &shell.map(str::to_string).into_iter().collect::<Vec<_>>(),
            ),
        }
    }

    pub fn agent_tab_state(&self, cx: &App) -> (Option<CLIAgent>, AgentStatus) {
        let term = self.terminal.read(cx);
        let agent = term.foreground_agent();
        // 状态**只认 agent 上报**（hook 事件驱动的 `agent_session`）。
        //
        // 没有 session 时返回 `Idle`（不画点），而不是拿"屏幕在滚字"去猜：
        // - herdr 的 `model.rs::status()` 也是这个语义——`a.word.as_deref()?`
        //   在 agent 没上报 `word` 时直接返回 `None`，不画任何点；
        // - 猜出来的点会在「只是普通命令输出」时误亮，反而比没有点更糟。
        //
        // 曾经的"输出推断"兜底是错的：`AGENT_STREAM_WINDOW` 是 800ms 的
        // **屏幕滚动**判据（给扫光动画用的），拿它当回合状态必然抖动——
        // agent 思考/等工具时整秒没有字节，点就会闪断。
        let status = term
            .agent_session()
            .map(|session| session.status)
            .unwrap_or_default();
        (agent, status)
    }

    /// 这个 tab 此刻是否在「滚字」：`Working` **且** 最近有 PTY 输出。
    ///
    /// 与 [`Self::agent_tab_state`] 的状态分开是有意的：状态来自 agent 上报的
    /// 回合事件，会被迟到的 `Stop`、甚至缺了回合结束映射的 agent 拖住
    /// 几十分钟；而这里只看屏幕最近有没有真的在动。tab 的扫光用它，
    /// 才不会在 agent 停下来以后继续转。
    pub fn agent_output_streaming(&self, cx: &App) -> bool {
        let term = self.terminal.read(cx);
        term.agent_session()
            .is_some_and(|session| session.status == AgentStatus::Working)
            && term.output_streaming(crate::terminal::AGENT_STREAM_WINDOW)
    }

    /// 把「正在输出」的上报状态与真实状态对齐，返回是否发生了变化。
    ///
    /// 高频路径（每个 PTY chunk 都会调）：只有边沿才发 `AgentChanged`。
    fn sync_agent_streaming(&mut self, cx: &mut Context<Self>) -> bool {
        let streaming = self.agent_output_streaming(cx);
        if streaming == self.agent_streaming_reported {
            return false;
        }
        self.agent_streaming_reported = streaming;
        cx.emit(Event::AgentChanged);
        true
    }

    // ── Hook 安装引导 ──────────────────────────────────────────────────────

    /// 检测到 agent 之后，按需弹出「要不要装 hook」的提示框。
    ///
    /// # 为什么挂在这里而不是 `set_foreground_agent`
    ///
    /// `refresh_foreground_agent` 对**远程早退**（见其文档），所以只挂它会让
    /// SSH tab 永远不弹。而 `set_foreground_agent`（terminal.rs）是本地/远程
    /// 两条管线的唯一交汇点，但它属于 `Terminal`——`Terminal` 不该知道
    /// 「弹窗」与「询问历史」的存在。`AgentChanged` 事件已经把两者解耦好了：
    /// 无论哪条管线写入身份，都会经订阅走到这里。三处订阅都必须调用本方法，
    /// 漏掉任何一处，对应构造路径下就不弹。
    ///
    /// # 为什么读取「是否已装」要缓存
    ///
    /// `AgentChanged` 在 agent 干活时**每个工具调用**都会发一次，而判断是否已装
    /// 需要读配置文件（远程还要开 SFTP 会话）。不缓存会让热路径上反复读盘。
    /// 缓存的生命周期是「本视图」：用户在弹窗里点安装后会**立即清掉**缓存并
    /// 重新判定，所以不存在「装完还在弹」的问题。
    fn maybe_prompt_hook_install(&mut self, cx: &mut Context<Self>) {
        let (agent, _) = self.agent_tab_state(cx);
        let Some(agent) = agent else {
            return;
        };

        // CodeBuddy 走纯解释弹窗：两个机制它都不支持（见 `agent::hooks` 的
        // 模块文档），写配置也不会有状态点。给它弹安装窗是在骗用户。
        if agent == CLIAgent::CodeBuddy {
            if self.hook_prompt_answered.insert(agent) {
                self.hook_unsupported_modal
                    .update(cx, |state, cx| state.open(cx));
            }
            return;
        }

        // 其余 agent 静默：没有可装的机制，弹窗也无从下手。
        // 这张名单由 `INSTALLABLE_AGENTS` 说了算，不要在这里另写一份。
        if !crate::agent::hooks::INSTALLABLE_AGENTS.contains(&agent) {
            return;
        }

        // 已经问过：不再读配置、也不弹（本次进程内只问一次）。
        if self.hook_prompt_answered.contains(&agent) {
            return;
        }

        // 已查过：直接按结论决定弹不弹。
        if let Some(&installed) = self.hook_installed_checked.get(&agent) {
            self.prompt_hook_install_if_needed(agent, installed, cx);
            return;
        }

        // 还没查过：**异步**查。
        //
        // 远程判定要开 SFTP 会话（`with_cached_session` 在缓存未命中时同步
        // 连接），跑在 UI 线程上会把整个窗口卡住——而这条路径的触发源是
        // `AgentChanged`，agent 干活时每个工具调用都会发。
        if !self.hook_install_checks_in_flight.insert(agent) {
            return; // 已经有一发在飞，别重复派活
        }

        let config = self.ssh_config.clone();
        let home = dirs::home_dir();
        cx.spawn(async move |this, cx| {
            let installed = cx
                .background_executor()
                .spawn(async move {
                    read_installed_state_offline(agent, config.as_ref(), home.as_deref())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.hook_install_checks_in_flight.remove(&agent);
                this.hook_installed_checked.insert(agent, installed);
                this.prompt_hook_install_if_needed(agent, installed, cx);
            });
        })
        .detach();
    }

    /// 查完了：该弹就弹。`installed == true` 或已问过时什么都不做。
    fn prompt_hook_install_if_needed(
        &mut self,
        agent: CLIAgent,
        installed: bool,
        cx: &mut Context<Self>,
    ) {
        if !crate::agent::hooks::should_prompt_hook_install(
            Some(agent),
            self.hook_prompt_answered.contains(&agent),
            installed,
        ) {
            return;
        }

        // 系统弹窗必须拿得到窗口。`AgentChanged` 可能赶在首帧 render 之前到达，
        // 此时先跳过：「已问过」还没记，下一次事件（每个工具调用都会发）会重试。
        let Some(handle) = self.window_handle else {
            return;
        };
        // 先记「问过」再弹：系统弹窗没有 on_close 回调可记，且用户无论怎么关
        // 都不应在同一会话里被反复打扰。
        self.hook_prompt_answered.insert(agent);

        // 精简文案：一句话说清「装了能得到什么」，必要的后续步骤各一行。
        // 不再列文件清单——那是实现细节，用户关心的是效果。
        let Some(copy) = crate::agent::hooks::hook_install_copy(agent) else {
            return;
        };
        let mut detail = copy.blurb;
        if let Some(after) = copy.after_install {
            detail.push('\n');
            detail.push_str(&after);
        }

        let clicked = handle.update(cx, |_, window, cx| {
            window.prompt(
                gpui::PromptLevel::Info,
                &copy.title,
                Some(&detail),
                &["安装", "暂不"],
                cx,
            )
        });
        // 窗口可能已在关闭中（更新失败），那就不弹了。
        let Some(clicked) = clicked.ok() else { return };
        cx.spawn(async move |this, cx| {
            // macOS 上 Esc/关闭对应直接丢弃应答，两者都视为「暂不」。
            if clicked.await.ok() == Some(0) {
                // 装的是**本次弹窗对应的那个 agent**：弹窗是异步应答的，
                // 期间前台 agent 可能已经换了，不能等到这里再问一遍
                // `agent_tab_state`（那会装错人）。
                this.update(cx, |this, cx| this.install_hook_for(agent, cx))
                    .ok();
            }
        })
        .detach();
    }

    /// 用户点了「安装」：写 hook 脚本 + 合并进 agent 的配置文件。
    ///
    /// # 为什么是「写配置 + 明确告知需确认」而不是「装完就完事」
    ///
    /// CodeBuddy 与 Claude Code 都会在启动时**快照** hooks 配置，外部改动需要
    /// 用户在其面板里确认后才生效（CodeBuddy 官方文档：
    /// 「直接编辑设置文件中的 hooks 不会立即生效……需要在 `/hooks` 菜单中
    /// 审查才能应用更改」）。所以装完必须**明确告诉用户去确认**，否则用户会
    /// 以为没装上。
    ///
    /// # 两条路径
    ///
    /// - 本地：写 `~/.deepterm/hooks/claude-hook.sh`，再把 `~/.claude/settings.json`
    ///   原子替换（tmp + rename）。
    /// - 远程：同内容经 `cat > file` 写到远端家目录，权限用 `chmod`。
    ///
    /// **合并而非覆盖**：`plan_install` 保证了这一点（见其文档）——本机
    /// `~/.claude/settings.json` 里就有 Otty 装的 hook，覆盖会毁掉别人的集成。
    ///
    /// `agent` 由调用方给出（弹窗的应答是异步的，装时必须用**弹窗当时**的
    /// 那个 agent，不能在这里重新读前台——期间前台可能已经换了，那会装错人）。
    fn install_hook_for(&mut self, agent: CLIAgent, cx: &mut Context<Self>) {
        let result = if let Some(config) = self.ssh_config.clone() {
            self.install_bridge_for_agent(agent, Some(&config))
        } else {
            self.install_bridge_for_agent(agent, None)
        };

        match result {
            Ok(()) => {
                // 装完清缓存：否则 `hook_installed_checked` 会一直说「没装」，
                // 用户下次开终端又被问一遍。
                self.hook_installed_checked.clear();
                let message = match (agent, self.ssh_config.is_some()) {
                    // Claude 需要用户在 /hooks 里确认一次才生效（见上面文档）。
                    (CLIAgent::Claude, true) => {
                        "已在远程主机写入 hook 配置。请在 Claude Code 中运行 /hooks 确认后生效"
                            .to_string()
                    }
                    (CLIAgent::Claude, false) => {
                        "已写入 hook 配置。请在 Claude Code 中运行 /hooks 确认后生效".to_string()
                    }
                    // opencode / pi 是插件，重启 agent 后自然加载，没有确认步骤。
                    (other, true) => format!(
                        "已在远程主机写入 {} 状态集成。重启 {} 后生效",
                        other.display_name(),
                        other.display_name()
                    ),
                    (other, false) => format!(
                        "已写入 {} 状态集成。重启 {} 后生效",
                        other.display_name(),
                        other.display_name()
                    ),
                };
                self.notify_hook_install(
                    message,
                    crate::components::notification::NotificationKind::Success,
                    cx,
                );
            }
            Err(err) => {
                self.notify_hook_install(
                    format!("写入失败：{err}"),
                    crate::components::notification::NotificationKind::Error,
                    cx,
                );
            }
        }
    }

    /// 按 agent 分派安装：Claude 走 settings.json 合并，其余走计划文件。
    fn install_bridge_for_agent(
        &self,
        agent: CLIAgent,
        remote: Option<&crate::ssh::SshConnectionConfig>,
    ) -> Result<(), String> {
        match agent {
            CLIAgent::Claude => match remote {
                Some(config) => self.install_claude_hook_remote(config),
                None => self.install_claude_hook_local(),
            },
            other => {
                let plan = crate::agent::hooks::hook_install_plan(other)
                    .ok_or_else(|| format!("{} 暂无可安装的上报机制", other.display_name()))?;
                self.write_plan_file(agent, &plan, remote)
            }
        }
    }

    /// 把一份 [`crate::agent::hooks::HookInstallPlan`] 写到本地或远端。
    ///
    /// 共享 JSON/TOML 只替换 deepterm handler，独占插件文件整体更新。
    /// 两条路径都会先写**上报脚本**（[`hooks::agent_report_script`]）——
    /// hook 命令全部指向它，它是纯 shell，远端因此不需要任何 deepterm
    /// 二进制（旧的「远端必须有 deepterm」就绪探测已随此删除）。
    fn write_plan_file(
        &self,
        agent: CLIAgent,
        plan: &crate::agent::hooks::HookInstallPlan,
        remote: Option<&crate::ssh::SshConnectionConfig>,
    ) -> Result<(), String> {
        let Some(config) = remote else {
            // 本地：`atomic_write` 会自动建父目录。
            let home = dirs::home_dir().ok_or_else(|| "找不到用户主目录".to_string())?;
            self.write_reporter_script_local(&home)?;
            let path = crate::agent::hooks::local_bridge_path(agent, &home, plan.rel_path);
            let existing = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(format!("读取 {} 失败：{e}", path.display())),
            };
            let content = crate::agent::hooks::merge_bridge_config(agent, plan, &existing)?;
            // 顺序刻意如此：**先开特性、后落盘**。反过来（先写 hooks.json
            // 再开特性）一旦开特性失败，`bridge_installed` 只看文件内容，
            // 会判定「装好了」——用户再也不会被引导，状态点却永远不亮。
            // 现在失败则文件里没有我们的条目，下次 agent 活动会重新引导。
            if agent == CLIAgent::Codex {
                self.enable_codex_hooks_local(&home)?;
            }
            crate::utils::fs_atomic::atomic_write(&path, content.as_bytes())
                .map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
            return Ok(());
        };

        // 脚本和配置写完即完成安装：上报通路就是那个 shell 脚本本身，
        // 不再依赖远端有任何二进制，也就没有「就绪探测」这一步了。
        let parent = std::path::Path::new(plan.rel_path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        crate::ssh::sftp_fs::with_cached_session(config, |session| {
            self.write_reporter_script_remote(session)?;
            let read = session.execute_command_bytes(&format!("if [ -e \"$HOME/{}\" ]; then cat \"$HOME/{}\"; fi", plan.rel_path, plan.rel_path), 10)?;
            if !read.success() { anyhow::bail!("读取远端配置失败：{}", read.stderr); }
            let content = crate::agent::hooks::merge_bridge_config(agent, plan, &read.stdout).map_err(anyhow::Error::msg)?;
            // 与本地同一条顺序理由：先开特性，失败就还没落盘，下次会重新引导。
            if agent == CLIAgent::Codex {
                let enabled = session
                    .execute_command_bytes(&crate::agent::hooks::codex_enable_hooks_command(), 15)?;
                if !enabled.success() {
                    anyhow::bail!(
                        "启用远端 Codex hooks 失败（已在 PATH 中补入 ~/.local/bin 等用户目录，请确认远端装了 codex）：{}",
                        enabled.stderr.trim()
                    );
                }
            }
            let write = format!(
                "mkdir -p \"$HOME/{parent}\" && printf %s {} > \"$HOME/{}.deepterm-tmp\" && mv \"$HOME/{}.deepterm-tmp\" \"$HOME/{}\"",
                crate::utils::shell::shell_quote_single(&content), plan.rel_path, plan.rel_path, plan.rel_path
            );
            let written = session.execute_command_bytes(&write, 15)?;
            if !written.success() { anyhow::bail!("远端写入失败：{}", written.stderr); }
            Ok(())
        })
        .map_err(|e| format!("远程写入失败：{e}"))?;
        Ok(())
    }

    /// 本地启用 Codex 的 `hooks` 特性。
    ///
    /// # 为什么要自己拼 `PATH`
    ///
    /// `Command::new("codex")` 不走 shell。`default_terminal_env` 给出的
    /// `PATH` 是「系统目录 + Homebrew」，不含用户级可执行目录；Codex 的
    /// standalone 安装器把二进制装在 `~/.local/bin`（`~/.codex/packages/
    /// standalone/current/bin/codex` 的软链），那种装法下直接 `NotFound`，
    /// 安装在写 `hooks.json` 之前就失败。远端同因（见
    /// [`crate::agent::hooks::codex_enable_hooks_command`]），所以两边共用
    /// 同一份目录表。
    ///
    /// 找不到 `codex` 时报错而不是静默跳过：跳过会留下「hook 装好了但
    /// 特性没开」的半装状态，用户看到的是状态点永远不亮。
    fn enable_codex_hooks_local(&self, home: &std::path::Path) -> Result<(), String> {
        let mut env = crate::terminal::mappings::default_terminal_env();
        // 与语言服务器、git 走同一条拼装（`local_spawn_path_for`）：用户级
        // 目录（standalone / cargo / npm 装法）+ 系统与 Homebrew 表
        // （Finder 启动时本进程的 PATH 只有 launchd 那几个目录，Homebrew 的
        // codex 全靠它）。本进程自己的 PATH 已在 `system_search_path()` 的
        // 第一段里，不重复拼。
        env.insert(
            "PATH".to_string(),
            crate::utils::path::local_spawn_path_for(
                home,
                crate::utils::path::system_search_path(),
            ),
        );

        let output = crate::utils::console::hidden_command("codex")
            .args(["features", "enable", "hooks"])
            .envs(env)
            .output()
            .map_err(|e| format!("无法启用 Codex hooks（找不到 codex？）：{e}"))?;
        if !output.status.success() {
            return Err(format!(
                "启用 Codex hooks 失败：{}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(())
    }

    /// 把上报脚本写到本地 `$HOME` 下。
    ///
    /// 可执行位必须每次都设：`atomic_write` 走「写临时文件 + rename」，
    /// 每次装出来都是一个新文件，别指望上次的权限还在。
    fn write_reporter_script_local(&self, home: &std::path::Path) -> Result<(), String> {
        use crate::agent::hooks::{REPORTER_REL_PATH, agent_report_script};

        let path = home.join(REPORTER_REL_PATH);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建 {} 失败：{e}", parent.display()))?;
        }
        crate::utils::fs_atomic::atomic_write(&path, agent_report_script().as_bytes())
            .map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("设置可执行权限失败：{e}"))?;
        }
        Ok(())
    }

    /// 把上报脚本写到远端 `$HOME` 下（chmod 755 在 mv 之前做，rename 保留权限）。
    fn write_reporter_script_remote(
        &self,
        session: &mut crate::ssh::sftp_fs::BlockingSftpSession,
    ) -> anyhow::Result<()> {
        use crate::agent::hooks::{HOOK_SCRIPT_REL_DIR, REPORTER_REL_PATH, agent_report_script};
        use crate::utils::shell::shell_quote_single;

        let script = agent_report_script();
        let write = format!(
            "mkdir -p \"$HOME/{HOOK_SCRIPT_REL_DIR}\" && printf %s {} > \"$HOME/{REPORTER_REL_PATH}.deepterm-tmp\" \
             && chmod 755 \"$HOME/{REPORTER_REL_PATH}.deepterm-tmp\" && mv \"$HOME/{REPORTER_REL_PATH}.deepterm-tmp\" \"$HOME/{REPORTER_REL_PATH}\"",
            shell_quote_single(&script)
        );
        let written = session.execute_command_bytes(&write, 15)?;
        if !written.success() {
            anyhow::bail!("远端写入上报脚本失败：{}", written.stderr);
        }
        Ok(())
    }

    /// 本地安装。
    fn install_claude_hook_local(&self) -> Result<(), String> {
        use crate::agent::hooks;
        use crate::utils::fs_atomic::atomic_write;

        let home = dirs::home_dir().ok_or_else(|| "找不到用户主目录".to_string())?;

        // 1. hook 脚本。权限 0755：Claude Code 会直接执行它。
        let script_path = home
            .join(hooks::HOOK_SCRIPT_REL_DIR)
            .join(hooks::HOOK_SCRIPT_FILE_NAME);
        if let Some(parent) = script_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建 {} 失败：{e}", parent.display()))?;
        }
        std::fs::write(&script_path, hooks::hook_script())
            .map_err(|e| format!("写入 {} 失败：{e}", script_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("设置可执行权限失败：{e}"))?;
        }

        // 2. 合并进 settings.json。读不到就当作空 JSON——那正是首次安装。
        //
        // 路径必须经 `local_bridge_path` 换算，与「是否已装」的读取侧（
        // `read_installed_state`）同源：否则设了 `CLAUDE_CONFIG_DIR` 的用户会
        // 写进 `$HOME/.claude/`、读却看 `$CLAUDE_CONFIG_DIR`（或反之），
        // 表现为「装完还在反复引导」。
        let settings_path =
            hooks::local_bridge_path(CLIAgent::Claude, &home, hooks::SETTINGS_REL_PATH);
        let existing = std::fs::read(&settings_path).unwrap_or_else(|_| b"{}".to_vec());
        let planned = hooks::plan_install(&existing).map_err(|e| match e {
            hooks::HookPlanError::Unparsable => format!(
                "{} 不是合法 JSON，为避免写坏你的配置已中止",
                settings_path.display()
            ),
            hooks::HookPlanError::NotAnObject => format!(
                "{} 的顶层或 hooks 字段不是对象，已中止",
                settings_path.display()
            ),
        })?;
        atomic_write(&settings_path, &planned)
            .map_err(|e| format!("写入 {} 失败：{e}", settings_path.display()))?;
        Ok(())
    }
    /// 远程安装：同内容写到远端家目录。
    fn install_claude_hook_remote(
        &self,
        config: &crate::ssh::SshConnectionConfig,
    ) -> Result<(), String> {
        use crate::agent::hooks;
        use crate::utils::shell::shell_quote_single;

        let script_rel = format!(
            "{}/{}",
            hooks::HOOK_SCRIPT_REL_DIR,
            hooks::HOOK_SCRIPT_FILE_NAME
        );
        let script = hooks::hook_script();
        let settings_rel = hooks::SETTINGS_REL_PATH;

        crate::ssh::sftp_fs::with_cached_session(config, |session| {
            // 先确保目录存在（`~/.deepterm/hooks`；`~/.claude` 可能也没有）。
            let mkdir = format!(
                "mkdir -p \"$HOME/{}\" \"$HOME/{}\"",
                hooks::HOOK_SCRIPT_REL_DIR,
                ".claude"
            );
            session.execute_command_bytes(&mkdir, 10)?;

            // 写脚本：整体做单引号转义，避免内容里的引号/反斜杠被 shell 解释。
            let write_script = format!(
                "printf %s {} > \"$HOME/{script_rel}\" && chmod 755 \"$HOME/{script_rel}\"",
                shell_quote_single(&script)
            );
            session.execute_command_bytes(&write_script, 15)?;

            // 读回远端现有配置（可能是空），在本地合并后再整体写回。
            let read_settings = format!("cat \"$HOME/{settings_rel}\" 2>/dev/null || true");
            let existing = session
                .execute_command_bytes(&read_settings, 10)
                .map(|out| out.stdout)
                .unwrap_or_default();
            let existing = if existing.iter().all(|b| b.is_ascii_whitespace()) {
                b"{}".to_vec()
            } else {
                existing
            };
            let planned = hooks::plan_install(&existing)
                .map_err(|e| anyhow::anyhow!("远端配置无法解析（{e:?}），已中止以免写坏"))?;

            // 原子替换：先写 tmp 再 mv，避免中途失败把用户配置截断。
            let planned_str = String::from_utf8(planned)
                .map_err(|_| anyhow::anyhow!("合并结果不是合法 UTF-8"))?;
            let write_settings = format!(
                "printf %s {} > \"$HOME/{settings_rel}.tmp\" && mv \"$HOME/{settings_rel}.tmp\" \"$HOME/{settings_rel}\"",
                shell_quote_single(&planned_str)
            );
            session.execute_command_bytes(&write_settings, 15)?;
            Ok(())
        })
        .map_err(|e| format!("{e:#}"))
    }

    /// attach 成功后轮询该机器的端口转发状态，把最终结果弹成 toast。
    ///
    /// 隧道建立与终端 attach 解耦，因此这里只能轮询：守护进程不会为了
    /// 一条提示再开推送通道。最多等 10 秒；`pending` 之外的状态（含
    /// `none`）就停。RPC 失败同样停止——机器刚被删除或守护进程重启时
    /// 继续重试只会刷日志。
    fn poll_port_forward_report(&mut self, machine: String, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            for _ in 0..40 {
                let name = machine.clone();
                let report = cx
                    .background_executor()
                    .spawn(async move { crate::daemon::session::machine_port_forward(&name) })
                    .await;
                let Ok(report) = report else {
                    return;
                };
                match report["state"].as_str().unwrap_or("none") {
                    "pending" => {}
                    "none" => return,
                    _ => {
                        let _ = this.update(cx, |this, cx| {
                            this.notify_port_forward_report(&report, cx);
                        });
                        return;
                    }
                }
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
            }
        })
        .detach();
    }

    /// 把守护进程回报的转发状态翻成一条 toast。
    ///
    /// 纯复用 / 纯接手没有消息，不打扰用户；冲突（同主机两个条目把同一个
    /// 远端端口映射到不同目标）作为警告附在消息后面。
    fn notify_port_forward_report(&mut self, report: &serde_json::Value, cx: &mut Context<Self>) {
        use crate::components::notification::NotificationKind;

        let state = report["state"].as_str().unwrap_or("none");
        let message = report["message"].as_str().unwrap_or_default();
        let warnings: Vec<&str> = report["warnings"]
            .as_array()
            .map(|items| items.iter().filter_map(|item| item.as_str()).collect())
            .unwrap_or_default();
        if message.is_empty() && warnings.is_empty() {
            return;
        }

        let kind = match state {
            "failed" | "partial" => NotificationKind::Error,
            _ if !warnings.is_empty() => NotificationKind::Warning,
            _ => NotificationKind::Success,
        };
        let text = if warnings.is_empty() {
            message.to_string()
        } else if message.is_empty() {
            warnings.join("；")
        } else {
            format!("{message}；注意：{}", warnings.join("；"))
        };
        self.show_terminal_toast("端口转发".to_string(), text, kind, cx);
    }

    /// 端口转发结果到达：弹一条 toast。
    ///
    /// 与 [`Self::notify_hook_install`] 共用同一套 toast 字段（本视图没有窗口引用，
    /// 走宿主 `show_notification` 需要额外加一条 Event 转发链路）。
    fn notify_port_forward(&mut self, cx: &mut Context<Self>) {
        let Some(status) = self.terminal.read(cx).port_forward_status().cloned() else {
            return;
        };
        let kind = if status.ok {
            crate::components::notification::NotificationKind::Success
        } else {
            crate::components::notification::NotificationKind::Error
        };
        self.show_terminal_toast("端口转发".to_string(), status.message, kind, cx);
    }

    /// 在终端上弹一条 Toast 反馈安装结果。
    ///
    /// 复用本视图已有的 toast（`toast_message` 是错误型的、`info_toast` 是信息型，
    /// 见字段定义），而不是去够宿主窗口的 `show_notification`：`TerminalView`
    /// 没有窗口引用，为这一条提示加一条 `Event` 转发链路得不偿失。
    ///
    /// 成功走 `info_toast`，失败走 `toast_message`——后者在渲染里是警示色，
    /// 用户一眼能看出「配置没写成」这件事需要处理。
    fn notify_hook_install(
        &mut self,
        message: String,
        kind: crate::components::notification::NotificationKind,
        cx: &mut Context<Self>,
    ) {
        self.show_terminal_toast("Hook 安装".to_string(), message, kind, cx);
    }

    /// 通用 Toast：`toast_message` 是错误型（警示色），`info_toast` 是信息型
    /// （带标题）。见 [`Self::notify_hook_install`] 对「为什么不用宿主通知」的说明。
    fn show_terminal_toast(
        &mut self,
        title: String,
        message: String,
        kind: crate::components::notification::NotificationKind,
        cx: &mut Context<Self>,
    ) {
        use crate::components::notification::NotificationKind;
        match kind {
            NotificationKind::Error => {
                self.toast_message = Some(message);
                self.toast_hide_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_secs(6)).await;
                    this.update(cx, |this, cx| {
                        this.toast_message = None;
                        this.toast_hide_task = None;
                        cx.notify();
                    })
                    .ok();
                }));
            }
            _ => {
                self.info_toast = Some((title, message));
                self.info_toast_hide_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_secs(8)).await;
                    this.update(cx, |this, cx| {
                        this.info_toast = None;
                        this.info_toast_hide_task = None;
                        cx.notify();
                    })
                    .ok();
                }));
            }
        }
        cx.notify();
    }

    /// 检查 tab 标签是否发生变化，带防抖：首次立即计算，后续快速调用在间隔内只触发一次。
    fn check_tab_label_changed(&mut self, cx: &mut Context<Self>) {
        if self.tab_label_debounce_task.is_none() {
            self.do_check_tab_label_changed(cx);
            self.tab_label_debounce_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(TAB_LABEL_DEBOUNCE_DELAY)
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.tab_label_debounce_task = None;
                    if this.tab_label_pending {
                        this.tab_label_pending = false;
                        this.do_check_tab_label_changed(cx);
                    }
                });
            }));
            return;
        }
        self.tab_label_pending = true;
    }

    fn do_check_tab_label_changed(&mut self, cx: &mut Context<Self>) {
        // 先后台刷新进程 cwd 缓存（防抖后低频），标签计算只读缓存
        self.local_process_cwd(cx);
        // 同理刷新前台 agent（检测结果经 `apply_detected_agent` 落到 `Terminal`，
        // 有变化时由 `Terminal::Event::AgentChanged` 一路发到 tab 图标/状态点）
        self.refresh_foreground_agent(cx);
        let current = self.tab_label(cx);
        if self.last_tab_label.as_deref() != Some(&current) {
            self.last_tab_label = Some(current);
            cx.emit(Event::TitleChanged);
        }
    }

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
    fn tick_kitty_animations(&mut self, cx: &mut Context<Self>) {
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
    fn tick_cursor_animations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.blink_manager.read(cx).needs_repaint() {
            let view_id = cx.entity_id();
            window.on_next_frame(move |_, cx| cx.notify(view_id));
        }
    }

    /// Calculate the scrollbar thumb Y offset (relative to track top) from
    /// the current terminal `display_offset`.
    fn calculate_scrollbar_thumb_y(&self, cx: &App) -> Pixels {
        let term = self.terminal.read(cx);
        let content = term.last_content();
        let line_height = term.terminal_bounds.line_height;

        crate::terminal_view::terminal_scrollbar::calculate_thumb_metrics(
            content.total_lines,
            content.viewport_lines,
            content.display_offset,
            line_height,
            term.terminal_bounds.bounds.size.height,
        )
        .map(|(y, _)| y)
        .unwrap_or(px(0.0))
    }

    /// Kick off a short ease-out animation of the scrollbar thumb to `target_y`.
    fn animate_scrollbar(&mut self, target_y: Pixels) {
        self.scrollbar_anim_from_y = self.scrollbar_thumb_y;
        self.scrollbar_target_y = target_y;
        self.scrollbar_anim_start = Instant::now();
        self.scrollbar_animating = true;
    }

    /// 停止拖拽选择的边缘自动滚动（取消周期任务并清除方向）。
    fn stop_selection_autoscroll(&mut self) {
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
    fn update_selection_autoscroll(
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
    fn render_builtin_command_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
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
    fn maybe_schedule_search_for_content_change(&mut self, cx: &mut Context<Self>) {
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
    fn on_bell(&mut self, cx: &mut Context<Self>) {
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
    fn on_notification(&mut self, title: String, body: String, cx: &mut Context<Self>) {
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
    fn show_toast(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        self.toast_message = Some(message);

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

    /// 渲染 Toast 通知条
    fn render_toast(&self, cx: &mut Context<Self>) -> impl IntoElement + 'static {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();

        div()
            .absolute()
            .top(px(8.0))
            .left(px(0.0))
            .right(px(0.0))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(theme.error.opacity(if is_dark { 0.15 } else { 0.1 }))
                    .border_1()
                    .border_color(theme.error.opacity(0.3))
                    .child(
                        gpui::svg()
                            .size(px(16.0))
                            .text_color(theme.error)
                            .path(crate::assets::Icon::WindowClose.path()),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme.text)
                            .child(self.toast_message.clone().unwrap_or_default()),
                    ),
            )
    }

    /// 渲染信息型 Toast（OSC 9/777 终端通知）：顶部居中的通知卡片。
    fn render_info_toast(
        &self,
        title: &str,
        body: &str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let title_shared: SharedString = title.to_string().into();
        let body_shared: SharedString = body.to_string().into();
        let body_element = if body.is_empty() {
            None
        } else {
            Some(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.text_muted)
                    .child(body_shared),
            )
        };

        div()
            .absolute()
            .top(px(8.0))
            .left(px(0.0))
            .right(px(0.0))
            .flex()
            .justify_center()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .max_w(px(400.0))
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(theme
                        .elevated_background
                        .opacity(if is_dark { 0.92 } else { 0.97 }))
                    .border_1()
                    .border_color(theme.border_strong)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                gpui::svg()
                                    .size(px(14.0))
                                    .flex_none()
                                    .text_color(theme.text_muted)
                                    .path(crate::assets::Icon::Bell.path()),
                            )
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .text_ellipsis()
                                    .child(title_shared),
                            ),
                    )
                    .when_some(body_element, |this, body| this.child(body)),
            )
            .into_any_element()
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
        let mode = self.terminal.read(cx).last_content().mode;
        to_esc_str(&event.keystroke, &mode).is_some()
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
    fn add_paths_to_terminal(&mut self, paths: &[std::path::PathBuf], cx: &mut Context<Self>) {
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

    fn handle_key_down(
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
            if let Some(bytes) = to_esc_str(&event.keystroke, &mode) {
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

crate::impl_focusable!(TerminalView);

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
        let (scrollbar_drag_offset, last_scroll_time) = {
            let term = self.terminal.read(cx);
            (
                term.scrollbar_drag_offset.get(),
                term.last_scroll_time.get(),
            )
        };

        // ── Scrollbar thumb position ─────────────────────────────────────────
        // While dragging, snap to the exact position and kill any animation.
        let scrollbar_thumb_y = if scrollbar_drag_offset.is_some() {
            self.scrollbar_animating = false;
            self.scrollbar_thumb_y = self.calculate_scrollbar_thumb_y(cx);
            self.scrollbar_thumb_y
        } else if self.scrollbar_animating {
            let elapsed = self.scrollbar_anim_start.elapsed().as_secs_f32();
            let duration = SCROLLBAR_ANIMATION_DURATION;
            let t = (elapsed / duration).min(1.0);
            let ease = 1.0 - (1.0 - t).powi(3);
            self.scrollbar_thumb_y = px(self.scrollbar_anim_from_y.as_f32()
                + (self.scrollbar_target_y.as_f32() - self.scrollbar_anim_from_y.as_f32()) * ease);
            if t < 1.0 {
                cx.notify();
            } else {
                self.scrollbar_animating = false;
            }
            self.scrollbar_thumb_y
        } else {
            self.scrollbar_thumb_y
        };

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
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _window, cx| {
                let now = Instant::now();
                let elapsed = this.last_scroll_instant.elapsed().as_secs_f32();
                this.last_scroll_instant = now;

                let line_height = this.terminal.read(cx).terminal_bounds.line_height;

                // Compute instantaneous velocity (pixels / second).
                let delta_px = event.delta.pixel_delta(line_height).y.as_f32().abs();
                let velocity = if elapsed > 0.001 {
                    delta_px / elapsed
                } else {
                    0.0
                };

                // Maintain a sliding window of recent velocities.
                this.recent_scroll_velocities.push_back(velocity);
                if this.recent_scroll_velocities.len() > SCROLL_VELOCITY_WINDOW_SIZE {
                    this.recent_scroll_velocities.pop_front();
                }
                let avg_velocity: f32 = this.recent_scroll_velocities.iter().sum::<f32>()
                    / this.recent_scroll_velocities.len().max(1) as f32;

                // 倍率只对"本地滚动"有意义，对转发给程序的滚轮必须关掉。
                //
                // 全屏程序（nvim / htop / less）会把每一次滚轮报告变成一次
                // 重绘：`scroll_report` 是按 `scroll_lines` 逐条生成的，
                // 乘 3~8 倍就是一次滚轮打出 3~8 条报告 → 程序重绘 3~8 次
                // → 输出暴涨。用户滚动时的感受就是"卡死"。
                //
                // herdr 完全不乘（`terminal.rs::scroll`：严格按像素折算行数），
                // 这里对齐：程序接管滚轮时倍率恒为 1。
                let program_owns_wheel = this.terminal.read(cx).program_owns_scroll();
                let dynamic_multiplier = if program_owns_wheel {
                    1.0
                } else {
                    (SCROLL_MULTIPLIER_BASE + avg_velocity / SCROLL_VELOCITY_SCALE)
                        .min(SCROLL_MULTIPLIER_MAX)
                };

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
                    terminal.scroll_wheel(event, dynamic_multiplier);
                });

                // 滚动条动画只在**滚动条真的可见**时才启动。
                //
                // 全屏程序（opencode / nvim / htop）里滚动条根本不显示
                // （`should_show_scrollbar` 对备用屏直接返回 false），但旧
                // 代码仍会无条件启动一个 0.15 秒的缓动：动画期间 render 每帧
                // 都 `cx.notify()`，而 TUI 滚动本来就已经是"一次滚轮换一整
                // 屏"。两件事叠起来就是明显的掉帧。
                //
                // 判据用 `in_alternate_screen` 而不是完整走一遍
                // `should_show_scrollbar`：后者还要读 last_content 的
                // total_lines/viewport_lines，在滚轮热路径上没必要。
                let scrollbar_visible = !this.terminal.read(cx).in_alternate_screen();
                if scrollbar_visible {
                    let target_y = this.calculate_scrollbar_thumb_y(cx);
                    this.animate_scrollbar(target_y);
                } else {
                    // 画面已经不在主屏：确保没有遗留动画在继续唤醒渲染。
                    this.scrollbar_animating = false;
                }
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
                                .child(TerminalScrollbar::new(
                                    terminal,
                                    Some(scrollbar_thumb_y),
                                    cx,
                                )),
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
            // Hook「暂不支持」弹窗。挂在终端根部的**兄弟节点**上（而不是嵌在
            // 终端内容里），这样 `Modal` 的遮罩能盖住整个视图；否则它在
            // 终端元素的层叠上下文里，遮罩范围会被终端内容裁掉。
            // （装 hook 的提示已改为系统原生弹窗，不走这里。）
            //
            // 返回的是 `tuple` 而不是单个元素：GPUI 的 `Render` 要求单一类型，
            // 用 `(a, b)` 表达「两个并列的兄弟」是既有惯例。
            .when(self.hook_unsupported_modal.read(cx).is_rendered(), |this| {
                this.child(self.render_hook_prompts(cx))
            })
    }
}

impl TerminalView {
    /// 「暂不支持」提示框的容器。
    ///
    /// 用 `relative` + `absolute inset_0` 的经典遮罩组合，与
    /// `workspace::render_close_confirm_body` 的挂法一致：`Modal` 自己负责
    /// 遮罩与居中，这里只提供一个铺满的定位容器。
    fn render_hook_prompts(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div().absolute().inset_0().when(
            self.hook_unsupported_modal.read(cx).is_rendered(),
            |this| {
                let state = self.hook_unsupported_modal.read(cx);
                let view = cx.entity().downgrade();
                this.child(
                    crate::components::modal::Modal::new("terminal-hook-unsupported")
                        .closing(state.is_closing())
                        .epoch(state.epoch())
                        .width(px(440.0))
                        .on_close(move |window, cx| {
                            let _ = window;
                            if let Some(view) = view.upgrade() {
                                view.update(cx, |this, cx| {
                                    this.hook_unsupported_modal
                                        .update(cx, |state, cx| state.close(cx));
                                });
                            }
                        })
                        .child(self.render_hook_unsupported_body(cx)),
                )
            },
        )
    }

    /// CodeBuddy 的「暂不支持」提示框（**没有安装按钮**）。
    ///
    /// 刻意不提供安装：CodeBuddy 的 hook 无法发出 OSC 序列（见
    /// `agent::hooks` 的模块文档），装上也不会有状态点。给一个装了没用的按钮
    /// 比不给按钮更糟——用户会以为是自己配错了。
    ///
    /// 名字从 `display_name()` 取而不是写字面量：当前只有 CodeBuddy 走这条路，
    /// 但文案里出现两处硬编码的 `CodeBuddy` 意味着将来若有第二个不可装的 agent，
    /// 弹窗会指着它说 CodeBuddy。
    fn render_hook_unsupported_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::components::button::{Button, Sizable, Size as ButtonSize};
        let theme = cx.theme().ui;
        let (agent, _) = self.agent_tab_state(cx);
        let name = agent.unwrap_or(CLIAgent::CodeBuddy).display_name();

        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(format!("{name} 暂不支持状态指示")),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme.text_muted)
                            .line_height(gpui::relative(1.5))
                            .child(format!(
                                "deepterm 可以读取 agent 上报的状态事件，但 {name} 的 \
                                 hook 目前无法把这类事件发出来。"
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme.text_muted)
                            .line_height(gpui::relative(1.5))
                            .child(format!(
                                "这不是你的配置问题——装上 hook 也不会有状态点。\
                                 标签上仍会显示 {name} 的图标，只是不会有工作状态点。"
                            )),
                    ),
            )
            .child(
                div().flex().gap(px(8.0)).justify_end().child(
                    Button::new("hook-unsupported-ok")
                        .label("知道了")
                        .rounded(px(10.0))
                        .with_size(ButtonSize::Small)
                        .px(px(14.0))
                        .on_click(cx.listener(|this, _, _window, cx| {
                            this.hook_unsupported_modal
                                .update(cx, |state, cx| state.close(cx));
                        })),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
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
            crate::sidebar_view::font_settings::FontState::init(cx);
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
            crate::sidebar_view::font_settings::FontState::init(cx);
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
            crate::sidebar_view::font_settings::FontState::init(cx);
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
            crate::sidebar_view::font_settings::FontState::init(cx);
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
            crate::sidebar_view::font_settings::FontState::init(cx);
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
            crate::sidebar_view::font_settings::FontState::init(cx);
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
            crate::sidebar_view::font_settings::FontState::init(cx);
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
            crate::sidebar_view::font_settings::FontState::init(cx);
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
            crate::sidebar_view::font_settings::FontState::init(cx);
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
            crate::sidebar_view::font_settings::FontState::init(cx);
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
            crate::sidebar_view::font_settings::FontState::init(cx);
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
            crate::sidebar_view::font_settings::FontState::init(cx);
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
            crate::sidebar_view::font_settings::FontState::init(cx);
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
}
