//! Terminal view component - Full featured

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, Context, CursorStyle, Entity, EntityInputHandler, EventEmitter, ExternalPaths,
    FocusHandle, Focusable, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Render, ScrollEvent, SharedString, Subscription, Task,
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
use crate::terminal::mappings::keys::to_esc_str_with_modify_other_keys;
use crate::terminal::terminal::{Event as TerminalEvent, LinkHits, Terminal};
use crate::components::blink_cursor::BlinkCursor;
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

/// 非精确滚轮（鼠标滚轮按格）每格滚动的行数；触摸板精确像素滚动保持
/// 1:1 像素映射，不再按速度放大。
const WHEEL_LINES_PER_NOTCH: f32 = 3.0;

/// 计算一次滚轮事件的滚动倍率。
///
/// - 精确滚动（触摸板/高精度滚轮，`ScrollDelta::Pixels`）：倍率 1.0，
///   手指移动的像素与终端滚动像素一一对应；
/// - 非精确滚轮（`ScrollDelta::Lines`）：每格 3 行，符合桌面终端习惯；
/// - 程序接管滚轮（鼠标模式 / 备用屏）时恒为 1.0，避免把一次滚轮放大成
///   多条鼠标报告或方向键导致 TUI 重绘风暴。
fn wheel_scroll_multiplier(precise_delta: bool, program_owns_wheel: bool) -> f32 {
    if program_owns_wheel || precise_delta {
        1.0
    } else {
        WHEEL_LINES_PER_NOTCH
    }
}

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
    /// 上一次因输出而请求重绘的时刻（见 `OUTPUT_REPAINT_INTERVAL`）。
    pending_output_repaint_at: Option<Instant>,
    /// 为"被合并掉的那一帧"排的补帧任务。
    output_repaint_task: Option<gpui::Task<()>>,
    /// Last scroll direction: -1 = up, 1 = down, 0 = none.
    last_scroll_direction: i32,
    // ── Toast notification ─────────────────────────────────────────────────
    /// 当前显示的错误 Toast：(标题, 消息)
    toast_message: Option<(String, String)>,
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
    /// 本视图所在窗口的句柄，「装 hook」提示要用 `Window::prompt` 弹窗。
    ///
    /// GPUI 的 `Window::prompt` 必须拿得到 `&mut Window`，而本视图的事件订阅
    /// 回调（`AgentChanged`）里没有 window，只有 render 时才有——所以 render
    /// 时把句柄记下来。`None` = 还没渲染过；此时跳过提示即可，下一次
    /// `AgentChanged` 会重试（「已问过」在真正弹窗时才记，见
    /// `maybe_prompt_hook_install`）。
    window_handle: Option<gpui::AnyWindowHandle>,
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
pub(crate) fn plan_local_session_startup(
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

        let blink_manager = cx.new(|_| BlinkCursor::for_terminal());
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
            pending_output_repaint_at: None,
            output_repaint_task: None,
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

            let blink_manager = cx.new(|_| BlinkCursor::for_terminal());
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
                pending_output_repaint_at: None,
                output_repaint_task: None,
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
                // 挂接式本地终端拿到守护进程报来的 shell PID 后立刻刷新一次
                // 进程 cwd，让文件树跟上当前目录（PowerShell/cmd 不报 OSC 7）。
                self.local_process_cwd(cx);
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
}

crate::impl_focusable!(TerminalView);

mod input_and_builtin;
mod links_and_hooks;
mod search_and_render;
#[cfg(test)]
mod tests;
