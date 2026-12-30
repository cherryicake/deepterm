//! Terminal module - simplified but functional

// 与 GUI 无关的常量与纯逻辑（守护进程也要用，见 `vt_shared` 的模块文档）。
// 这里重导出保持全仓既有路径 `terminal::terminal::{MAX_SYNC_HOLD, ...}` 可用。
pub use super::vt_shared::{
    DriverEvent, DriverListener, IndexedCell, KITTY_IMAGE_BUDGET, LineSnapshot, MAX_SYNC_HOLD,
    PackedCell, SearchSnapshot, ZedListener, configure_local_shell_integration,
    grid_search_snapshot, packed_zerowidth,
};
// 这几个是 `vt_shared` 里的私有辅助，主 crate 的 `terminal.rs` 也要用；
// 在 vt 里是 `pub`，这里按名字导入即可。
use super::vt_shared::{KITTY_IMAGE_LIMIT, hostname_via_syscall, powershell_cwd_sync_args};

#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::{
    borrow::Cow,
    cell::Cell,
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    sync::OnceLock,
    time::{Duration, Instant},
};

use alacritty_terminal::{
    Term,
    event::{Event as AlacTermEvent, EventListener, WindowSize},
    grid::{Dimensions, Scroll as AlacScroll},
    index::{Column, Line, Point as AlacPoint, Side},
    selection::{Selection, SelectionType},
    sync::FairMutex,
    term::{Config, TermDamage, TermMode},
    tty::{self},
    vte::ansi::{
        CursorShape as AlacCursorShape, CursorStyle as AlacCursorStyle, Handler, Processor,
        StdSyncHandler,
    },
};
// 本地终端（含 Windows 的 conpty）统一走自建 `local_pty::LocalReader`，
// 不再构造 alacritty 的 EventLoop——理由见 `local_pty` 模块文档。
use futures::{
    StreamExt,
    channel::mpsc::{UnboundedReceiver, unbounded},
};
use gpui::prelude::*;
use gpui::{
    App, Bounds, ClipboardEntry, ClipboardItem, Context, Entity, EventEmitter, Pixels, Point,
    SharedString, Size, Task, Window, px,
};

use crate::agent::{AgentEvent, AgentSessionState, AgentStatus, CLIAgent};
use crate::ssh::{RusshTerminal, SshConnectionConfig, SshPtyTerminal, platform::detect_local_os};
use crate::ssh::{
    keychain::{PreferredSshTransport, preferred_ssh_transport},
    platform::RemoteOS,
};
use crate::terminal::file_link_detector::FileHit;
use crate::terminal::kitty::scanner::ReplySink;
use crate::terminal::kitty::storage::Storage as KittyStorage;
use crate::terminal::mappings::mouse::{
    alt_scroll, grid_point, grid_point_and_side, mouse_button_report, mouse_moved_report,
    scroll_report,
};

/// 最大滚动缓冲区行数限制
const MAX_SCROLLBACK_LINES: usize = 100000;

/// 未配置时默认的 scrollback 行数（与旧行为一致）。
const DEFAULT_SCROLLBACK_LINES: usize = 10_000;

/// 单终端 scrollback 的物理字节预算。
///
/// alacritty 按“行”限额，宽窗口（250 列）会线性放大到 60 MB+；这里再按
/// `32 + 24*cols` 折算行数，把每个终端的回滚内存压到约 32 MB 以内。
/// 只缩不涨：窗口变窄时不重新分配，避免一次性申请几千行造成 RSS 尖峰。
const SCROLLBACK_BUDGET_BYTES: usize = 32 * 1024 * 1024;

/// 按列数把“请求行数”折算到字节预算内。
fn scrollback_lines_for_cols(requested: usize, cols: usize) -> usize {
    let per_row = 32usize.saturating_add(cols.saturating_mul(24));
    let by_budget = SCROLLBACK_BUDGET_BYTES / per_row.max(1);
    requested.min(by_budget).min(MAX_SCROLLBACK_LINES)
}

/// 从设置读取请求的 scrollback 行数（设置未初始化时用默认值）。
fn settings_scrollback_lines(cx: &App) -> usize {
    cx.try_global::<crate::settings::SettingsStore>()
        .and_then(|store| store.get::<crate::settings::content::TerminalContent>())
        .map(|content| content.scrollback_lines)
        .unwrap_or(DEFAULT_SCROLLBACK_LINES)
        .min(MAX_SCROLLBACK_LINES)
}

/// 渲染侧连续跳过多少次网格锁之后，退回公平锁（见 `update_last_content`）。
///
/// 取 4：足够吸收「读线程正在喂一个 chunk」的短暂窗口（一跳就是一帧），
/// 又不至于让持续大流量把画面永久饿住——超过这个次数说明锁确实被长期占用，
/// 此时排在 lease 后面的有界等待，比继续丢帧更划算。
pub(crate) const MAX_SNAPSHOT_LOCK_SKIPS: u32 = 4;

/// 跳过快照刷新后，隔多久主动补一帧（见 `sync_inner`）。
///
/// 跳过本身只在「恰好还有下一帧」时才安全：`sync` 的唯一调用点是元素
/// prepaint，所以**必须有人再排一帧**，否则最后一次唤醒（读线程退出前的
/// drain、SSH 断连、`ChildExit`）若撞上被占住的锁，`content_dirty` 会永久
/// 置位、画面停在旧内容上，直到用户碰鼠标。窗口内重绘不可靠（`notify` 与
/// `refresh` 在 prepaint 期间都不排队新帧），所以用一个短定时器兜底。
const SNAPSHOT_RETRY_DELAY: Duration = Duration::from_millis(8);

/// resize 合并间隔（1:1 移植 ghostty `termio/Thread.zig` 的 `Coalesce.min_ms = 25`）。
///
/// ghostty 语义：定时器活动期间只更新最新值、**不重置定时器**（节流而非防抖），
/// 持续拖动期间以稳定 ~40Hz 应用；应用时 pty、网格、渲染尺寸三者一次到位，
/// 渲染层在两次应用之间始终使用「已应用」的尺寸。
const RESIZE_COALESCE_DELAY: Duration = Duration::from_millis(25);

/// 用户按下打断键后，等多久才允许推断「回合已结束」。
///
/// 多数 agent 在 <kbd>Esc</kbd> / <kbd>Ctrl+C</kbd> 取消回合时不发 hook
/// （Claude 的 `Stop` 明确跳过用户中断），但少数会——Kimi 的 `Interrupt`、
/// 与按键赛跑的 `Stop`——而且都远在这个窗内。没有这个宽限，那些 agent 的
/// 回合会被过早判成结束，然后被自己随后的事件翻回去，图标抖一下。
pub const AGENT_INTERRUPT_SETTLE: Duration = Duration::from_millis(1000);

/// 一个回合可以多久不出任何 hook 事件，之后放弃它、状态落回 `Idle`。
///
/// 取 30 分钟：远大于任何真实回合的安静段（Claude 最长的单次工具调用上限
/// 十分钟），而每个工具跑完、每次权限询问都会把计时重置。它的作用是兜住
/// 「`Stop` 丢了」——否则状态点会永远停在蓝色。
pub const AGENT_STALE_AFTER: Duration = Duration::from_secs(30 * 60);

/// 连续这么久没有 PTY 输出，就不再算「正在输出」。
///
/// 它与 [`crate::agent::AgentStatus::Working`] **不是一回事**：`Working` 是
/// agent 上报的回合状态（一次工具调用可以安静跑几分钟），而这里描述的是
/// 「屏幕上正在滚字」。tab 的扫光动画只该代表后者——它对应用户真正想知道的
/// 「它还在干活吗」，也让 `Stop` 丢失时（旧版 opencode 桥接就没映射回合结束
/// 事件）动画不至于一直转到 30 分钟的静默兜底才停。
///
/// 取 800ms：TUI 的流式输出远密于此；而思考/等工具时通常整秒没有字节。
pub const AGENT_STREAM_WINDOW: Duration = Duration::from_millis(800);

/// 终端类型 - 区分本地和远程终端
#[derive(Clone, Debug, PartialEq)]
pub enum TerminalType {
    /// 本地终端（通过PTY）
    Local,
    /// 挂在守护进程上的本地终端。
    ///
    /// 与 [`Self::Local`] 的区别只在"谁持有 PTY"：这个变体的 PTY 在
    /// `deepterm __daemon` 进程里，本进程只是一个挂接者。因此关掉窗口
    /// 不会杀掉程序，重开时挂接回去即可（见 `docs/DESIGN_TERMINAL_PERSISTENCE.md`）。
    ///
    /// 之所以单列一个变体而不是复用 `Local`：`is_remote()`、`remote_info()`、
    /// 会话恢复、以及"前台进程组"这类判断对三者的答案不同，用类型区分
    /// 比到处写 `if attached { .. }` 更难写错。
    Attached {
        /// 守护进程里的终端地址（`t1`、`t2`…）。
        address: String,
    },
    /// 远程SSH终端
    Remote {
        /// 主机地址
        host: String,
        /// 用户名
        username: String,
        /// 端口
        port: u16,
    },
}

/// 一次本地前台 agent 检测的结果。
///
/// 存在的意义是把「查不了」和「查了、但不是 agent」分开——这两件事都会让
/// `detect_agent_for_local` 拿不到 `CLIAgent`，但对界面意味着相反的动作。
/// 折叠成 `Option` 会逼调用方猜，猜错的代价是图标乱闪或该消失时不消失。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalAgentProbe {
    /// 前台进程的 argv（探测到的话）。`None` = 没探到，调用方保持现有快照。
    ///
    /// 与 `agent` 分开：`agent` 是「argv 里认出了 agent」，而标签上的程序方块
    /// 需要的是完整 argv——`vim`、`node .../vite`、未知脚本都得能显示。
    pub argv: Option<Vec<String>>,
    /// 探测结论：[`LocalAgentProbe::Agent`] 认出了 agent，[`LocalAgentProbe::NoAgent`]
    /// 是有效结论（前台确实不是 agent），[`LocalAgentProbe::Unavailable`] 不是结论。
    pub outcome: LocalAgentOutcome,
}

/// [`LocalAgentProbe`] 的三态结论（历史名字保留，见 [`LocalAgentProbe`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalAgentOutcome {
    /// 认出来了：前台跑的就是这个 agent。
    Agent(CLIAgent),
    /// **有效结论**：拿到了前台进程的 argv，但没有任何 token 命中已知 agent
    /// （shell 提示符、`vim`、`grep`…）。agent 已经不在前台了。
    NoAgent,
    /// **不是结论**：缺 fd、`tcgetpgrp` 失败、取不到 argv。调用方应当保持现状。
    Unavailable,
}

/// Terminal events
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    TitleChanged,
    CloseTerminal,
    /// 子进程退出（带退出状态）
    ProcessExited(i32),
    /// SSH 连接异常断开（网络问题）
    SshAbnormalDisconnect,
    Bell,
    Wakeup,
    SelectionsChanged,
    WorkingDirectoryChanged(String),
    /// 终端应用请求的桌面通知（OSC 9 / OSC 777）。
    NotificationReceived {
        title: String,
        body: String,
    },
    /// 终端应用通过 DEC 私有模式 ?12 或 CSI `Ps SP q` 改变了光标闪烁策略。
    /// `bool` 为 true 表示应用希望光标闪烁。
    BlinkChanged(bool),
    /// 前台 CLI agent 的身份或回合状态发生变化（见 [`Terminal::foreground_agent`]
    /// 与 [`Terminal::agent_session`]）。
    ///
    /// 有意不带载荷：订阅方通过 `term.read(cx)` 现场取状态（`tab_label` 读
    /// `remote_process_name` 就是这个模式），把状态塞进变体会复制一份并迫使
    /// 每次 emit 都 `Clone`。与既有的 `TitleChanged` 等保持一致。
    AgentChanged,
    /// 前台进程组可能换了人：shell 刚画完提示符（OSC 133;A/B）或刚收回前台。
    ///
    /// 这是给**本地** agent 探测用的触发信号，载荷无关，订阅方收到即重查
    /// （见 `TerminalView::refresh_foreground_agent`）。它替代的是纯 TTL 轮询
    /// 等满 2 秒的那段等待：agent 画完首屏就坐下等按键时不再有输出，TTL
    /// 轮询永远等不到下一个 Wakeup。
    ///
    /// 只由 OSC 133 分支发：那是 shell 集成标记「命令结束、提示符重绘」的
    /// 唯一时刻，与「agent 刚退出、shell 回到前台」严格对应。远程路径同样
    /// 会收到它（远程集成 shell 也发 133;A/B），但远程检测走
    /// `1337;Proc=`，早退。
    ForegroundGroupChanged,
    /// 端口转发的建立结果到达（见 [`Terminal::port_forward_status`]）。
    PortForwardChanged,
}

/// 端口转发的建立结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortForwardStatus {
    /// 给用户看的一行说明（逐条摘要，或失败原因）。
    pub message: String,
    /// 是否没有失败项（系统 ssh 路径拿不到远端确认，`true` 仅表示「已随
    /// 连接请求转发」，见 [`DriverEvent::PortForward`]）。
    pub ok: bool,
}

/// Kitty 协议应答的投递通道。
///
/// 有两个消费者，靠 `mem::take` 保证应答只被回写一次：
/// - **本地读线程**：`take_pending()` 取走后直接 `write_all` 给 PTY。这是
///   常规路径——终端应用的能力探测只等数百毫秒，必须即时回写。
/// - **UI 线程**：`flush_kitty_replies()` 兜底（如应答产生于 UI 侧的扫描）。
struct KittyReplySink {
    /// 待回写的应答字节（kitty 规定应答必须按请求顺序回写）。
    replies: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    /// 图像集合已变化标志，UI 据此决定是否需要重绘。
    changed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ReplySink for KittyReplySink {
    fn reply(&mut self, bytes: &[u8]) {
        if let Ok(mut buf) = self.replies.lock() {
            buf.extend_from_slice(bytes);
        }
    }

    fn images_changed(&mut self) {
        self.changed
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// 把已排队的应答取走，供读线程直接回写 PTY。
    ///
    /// 与 UI 线程的 `flush_kitty_replies` 是**互斥**的两条回写路径：谁先
    /// 取到谁写，另一方看到空缓冲就跳过（`mem::take` 保证了不重复）。
    /// 之所以允许读线程直接写，是因为终端应用的能力探测只等 500ms，而
    /// UI 侧的重绘泵唤醒条件基于 vte 字节吞吐，探测负载（纯 APC）不满足。
    fn take_pending(&mut self) -> Vec<u8> {
        match self.replies.lock() {
            Ok(mut buf) => std::mem::take(&mut *buf),
            Err(_) => Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalBounds {
    pub cell_width: Pixels,
    pub line_height: Pixels,
    pub bounds: Bounds<Pixels>,
}

impl TerminalBounds {
    pub fn new(line_height: Pixels, cell_width: Pixels, bounds: Bounds<Pixels>) -> Self {
        TerminalBounds {
            cell_width,
            line_height,
            bounds,
        }
    }

    /// 让 `n` 个单元格正好落在 `size` 里，供"已知行列数、反算像素尺寸"使用。
    ///
    /// 不能直接写 `cell * n as f32`：`num_columns()` 是
    /// `(size / cell).floor()`，浮点乘法的一次舍入就可能把结果算少一格
    /// （实测 `cell = 9.6px` 时 15 列 → 14 列）。少一格会让渲染层按错误
    /// 列数排版、`term_geometry` 上报错像素，远端 TUI 的图像缩放跟着错。
    ///
    /// 逐次加 1/1024 px 直到向下取整落回 `n`；最多四次，不足一像素。
    fn extent_for(cell: Pixels, n: usize) -> Pixels {
        let cell = cell.as_f32();
        if cell <= 0.0 {
            return px(0.0);
        }
        let mut extent = cell * n as f32;
        let mut guard = 0;
        while ((extent / cell).floor() as usize) < n && guard < 4 {
            extent += 0.000_976_562_5;
            guard += 1;
        }
        px(extent)
    }

    pub fn num_lines(&self) -> usize {
        (self.bounds.size.height.as_f32() / self.line_height.as_f32()).floor() as usize
    }

    pub fn num_columns(&self) -> usize {
        (self.bounds.size.width.as_f32() / self.cell_width.as_f32()).floor() as usize
    }

    pub fn last_column(&self) -> Column {
        Column(self.num_columns().saturating_sub(1))
    }

    pub fn bottommost_line(&self) -> Line {
        Line(self.num_lines().saturating_sub(1) as i32)
    }

    pub fn width(&self) -> Pixels {
        self.bounds.size.width
    }

    pub fn height(&self) -> Pixels {
        self.bounds.size.height
    }

    /// 上报用的几何：cell 尺寸乘显示缩放，行列数不变。
    ///
    /// `self` 存的是**逻辑点**（布局与命中测试依赖它），而 ghostty 的
    /// `size_report` 用的是**物理设备像素**——`renderer/size.zig:24-27`
    /// 明确要求：「any pixel values should already be scaled to the current
    /// DPI of the screen」。ghostty 从字号就按 DPI 换算
    /// （`font/face.zig:55-58` 的 `points * ydpi / 72`，其中
    /// `ydpi = content_scale * 72`），所以 cell 尺寸天生就是物理像素。
    ///
    /// 取整用 `round` 对齐 `font/Metrics.zig:265` 的 `@round`：截断每列会
    /// 稳定少 1px，几十列累积后比例就歪了。
    pub fn term_geometry(&self, scale: f32) -> crate::terminal::escape_scan::TermGeometry {
        let scale = normalize_scale(scale);
        crate::terminal::escape_scan::TermGeometry {
            rows: self.num_lines() as u16,
            cols: self.num_columns() as u16,
            cell_width: (self.cell_width.as_f32() * scale).round().max(1.0) as u16,
            cell_height: (self.line_height.as_f32() * scale).round().max(1.0) as u16,
        }
    }

    /// 上报用的 `WindowSize`：只缩放 cell 像素尺寸，行列数保持原值。
    ///
    /// 两个消费方：
    /// - PTY 的 `TIOCSWINSZ`：alacritty 自己算 `ws_xpixel = ws_col *
    ///   cell_width`（`tty/unix.rs:433`），所以这里给物理像素即可。
    /// - `CSI 14 t`：`term/mod.rs:2261` 算 `num_lines * cell_height`。
    ///
    /// 与 ghostty 的有意偏差：ghostty 直接把 surface 的原始像素宽高塞进
    /// `ws_xpixel`（`termio/Exec.zig:912-913`），我们只能透传 cell 尺寸，
    /// 于是得到的是 **grid 范围**（`floor(W/cw) * cw * scale`），最多比真实
    /// surface 小一个缩放后的 cell。**不要为了补这个差去加字段**——差一个
    /// cell 远好过差 2×，而且 `WindowSize` 没有 xpixel 字段可填。
    ///
    /// `num_lines`/`num_cols` **绝不能缩放**：它们是格子数，与 DPI 无关。
    pub fn window_size(&self, scale: f32) -> WindowSize {
        let scale = normalize_scale(scale);
        WindowSize {
            num_lines: self.num_lines() as u16,
            num_cols: self.num_columns() as u16,
            cell_width: (self.cell_width.as_f32() * scale).round().max(1.0) as u16,
            cell_height: (self.line_height.as_f32() * scale).round().max(1.0) as u16,
        }
    }
}

/// 把外部传入的缩放归一为「可用的正数」。
///
/// `scale_factor()` 正常返回 1.0/2.0 这类值，但 headless 测试或平台初始化
/// 早期可能拿到 0 或 NaN——那种情况下 `cell * scale` 会算出 0 或垃圾值，
/// 让终端应用按 0×0 建 surface。退化为 1.0 至少保持上一轮修复前的行为。
/// 把本地路径编码成 `file://` URI（供 DnD `text/uri-list` 使用）。
fn file_uri(path: &std::path::Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !text.starts_with('/') {
        out.push('/');
    }
    for byte in text.bytes() {
        let keep =
            byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn normalize_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

impl Default for TerminalBounds {
    fn default() -> Self {
        TerminalBounds::new(
            px(16.0),
            px(9.0),
            Bounds {
                origin: Point::default(),
                size: Size {
                    width: px(500.0),
                    height: px(300.0),
                },
            },
        )
    }
}

impl From<TerminalBounds> for WindowSize {
    fn from(val: TerminalBounds) -> Self {
        WindowSize {
            num_lines: val.num_lines() as u16,
            num_cols: val.num_columns() as u16,
            cell_width: val.cell_width.as_f32() as u16,
            cell_height: val.line_height.as_f32() as u16,
        }
    }
}

/// 几何的第二种投影，供尺寸上报（`CSI 16 t` / in-band size reports）使用。
///
/// 与上面的 `WindowSize` 投影**必须保持同口径**：两者都由终端应用用来推算
/// 像素尺寸，出现分歧会导致画面比例错误。`from_bounds_matches_window_size`
/// 测试锁定这一点。
///
/// 这是按 `scale = 1.0`（即**逻辑点**）的便捷投影，只应在「还没有窗口、
/// 拿不到 DPI」的场合使用（如构造期的 PTY 初始尺寸）。真正上报给终端应用
/// 时必须走 [`TerminalBounds::term_geometry`]，否则 Retina 上会低报 2×。
impl From<TerminalBounds> for crate::terminal::escape_scan::TermGeometry {
    fn from(val: TerminalBounds) -> Self {
        Self {
            rows: val.num_lines() as u16,
            cols: val.num_columns() as u16,
            cell_width: val.cell_width.as_f32() as u16,
            cell_height: val.line_height.as_f32() as u16,
        }
    }
}

impl Dimensions for TerminalBounds {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        self.num_lines()
    }

    fn columns(&self) -> usize {
        self.num_columns()
    }
}

/// Selection phase
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectionPhase {
    Ended,
    Selecting,
    Started,
}

/// 构造覆盖整个 grid 的全选选区：从 `topmost_line()`（scrollback 顶部）
/// 的第 0 列到 `bottommost_line()`（屏幕底行）的最后一列。
/// 用 `SelectionType::Simple`（而非 `Lines`）：Simple 在两个端点都取
/// `Side::Left`/`Side::Right` 时不会裁剪行尾空格，能覆盖完整矩形区域。
fn build_select_all_selection<T: EventListener>(term: &Term<T>) -> Selection {
    let start = AlacPoint::new(term.topmost_line(), Column(0));
    let end = AlacPoint::new(term.bottommost_line(), term.last_column());
    let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
    selection.update(end, Side::Right);
    selection
}

/// Terminal content
#[derive(Clone, Debug)]
pub struct TerminalContent {
    pub cells: Vec<IndexedCell>,
    /// Contiguous row ranges into `cells`, in visible row order.
    /// Each tuple is `(start, end)` where `cells[start..end]` belongs to one visible row.
    pub row_ranges: Vec<(usize, usize)>,
    pub cursor: AlacPoint,
    pub cursor_cell: PackedCell,
    /// 光标形状 - 用于光标委托机制
    /// 当光标形状为Hidden时，终端不渲染光标，由应用程序（如Claude Code）自己处理
    pub cursor_shape: AlacCursorShape,
    pub display_offset: usize,
    pub mode: alacritty_terminal::term::TermMode,
    pub cols: usize,
    pub rows: usize,
    /// Total lines including scrollback history (cached to avoid extra mutex lock)
    pub total_lines: usize,
    /// Visible viewport lines (cached to avoid extra mutex lock)
    pub viewport_lines: usize,
    /// Current selection range, resolved while the term lock is already held
    /// in `update_last_content`. Read by the render hot path so it does not
    /// need to acquire the `FairMutex<Term>` a second time per frame.
    pub selection_range: Option<alacritty_terminal::selection::SelectionRange>,
    /// 当前生效调色板快照（主题基色 + 应用 OSC 4/10/11/12 改色叠加）。
    /// 见 [`crate::terminal::mappings::colors::TerminalPalette`]。
    pub palette: crate::terminal::mappings::colors::TerminalPalette,
    /// 调色板内容指纹；行缓存复用必须同时比对它，否则 OSC 改色后
    /// 会复用旧颜色。
    pub palette_hash: u64,
    /// 每个可见行的内容指纹（不含行号/坐标），供渲染层在全量 damage 时
    /// 复用未变化的行缓存。长度恒等于 `row_ranges`。
    pub row_hashes: Vec<u64>,
    /// 本帧内容相对上一帧的滚动位移：`new[i] == old[i + scroll_shift]`。
    /// 0 表示没有可识别的整体滚动（清屏/重绘/resize 等）。
    pub scroll_shift: isize,
}

impl Default for TerminalContent {
    fn default() -> Self {
        Self {
            cells: Vec::new(),
            row_ranges: Vec::new(),
            cursor: AlacPoint::new(Line(0), Column(0)),
            cursor_cell: PackedCell::from(&alacritty_terminal::term::cell::Cell::default()),
            cursor_shape: AlacCursorShape::Block,
            display_offset: 0,
            mode: alacritty_terminal::term::TermMode::default(),
            cols: 80,
            rows: 24,
            total_lines: 24,
            viewport_lines: 24,
            selection_range: None,
            palette: Default::default(),
            palette_hash: 0,
            row_hashes: Vec::new(),
            scroll_shift: 0,
        }
    }
}

/// FNV-1a 混合一个 u64。
#[inline]
fn hash_mix(hash: &mut u64, value: u64) {
    *hash ^= value;
    *hash = hash.wrapping_mul(0x100_0000_01b3);
}

/// 把 `Color` 的判别式与负载混进指纹（vte 的 Color 没有实现 Hash）。
#[inline]
fn hash_color(hash: &mut u64, color: alacritty_terminal::vte::ansi::Color) {
    use alacritty_terminal::vte::ansi::Color;
    match color {
        Color::Named(named) => {
            hash_mix(hash, 0);
            hash_mix(hash, named as u32 as u64);
        }
        Color::Spec(rgb) => {
            hash_mix(hash, 1);
            hash_mix(
                hash,
                u64::from(u32::from(rgb.r) << 16 | u32::from(rgb.g) << 8 | u32::from(rgb.b)),
            );
        }
        Color::Indexed(index) => {
            hash_mix(hash, 2);
            hash_mix(hash, u64::from(index));
        }
    }
}

/// 一行可见内容的指纹：只覆盖影响排版/配色的字段，不含行号与坐标。
///
/// `hyperlink` 用 Arc 指针做身份：滚动的行是同一批 `IndexedCell` 的拷贝，
/// Arc 不变；真正换了链接时指针会变，正是我们要的“内容变了”。
fn row_content_hash(cells: &[IndexedCell]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for cell in cells {
        let packed = &cell.cell;
        hash_mix(&mut hash, packed.c as u64);
        hash_color(&mut hash, packed.fg);
        hash_color(&mut hash, packed.bg);
        hash_mix(&mut hash, u64::from(packed.flags.bits()));
        match packed.underline_color {
            Some(color) => {
                hash_mix(&mut hash, 1);
                hash_color(&mut hash, color);
            }
            None => hash_mix(&mut hash, 0),
        }
        match cell.zerowidth {
            Some(chars) => {
                hash_mix(&mut hash, 1);
                for ch in chars {
                    hash_mix(&mut hash, ch as u64);
                }
            }
            None => hash_mix(&mut hash, 0),
        }
        match &cell.hyperlink {
            Some(link) => hash_mix(&mut hash, link.uri().as_ptr() as usize as u64),
            None => hash_mix(&mut hash, 0),
        }
    }
    hash
}

/// 在旧/新两帧的行指纹里找整体滚动位移。
///
/// 命中条件：至少 3/4 的行满足 `new[i] == old[i + shift]`。滚动 1 行时
/// 59 行里通常有 58 行命中；清屏/全量重绘则接近 0，退回 0（不复用）。
fn detect_scroll_shift(old: &[u64], new: &[u64]) -> isize {
    let rows = old.len();
    if rows < 4 || new.len() != rows {
        return 0;
    }
    let threshold = (rows * 3).div_ceil(4);
    let matches_at = |shift: isize| {
        let mut matches = 0usize;
        for (index, new_hash) in new.iter().enumerate() {
            let source = index as isize + shift;
            if source >= 0 && (source as usize) < rows && *new_hash == old[source as usize] {
                matches += 1;
            }
        }
        matches
    };
    // 常见场景是滚动 1~2 行，按 |shift| 递增搜索并在首次达到 3/4 阈值时
    // 返回即可。旧的 O(rows²) 全量扫描每次 Full damage（滚动/批量输出）
    // 都要把 2×rows−1 个候选全部算一遍。
    if matches_at(0) >= threshold {
        return 0;
    }
    for distance in 1..rows {
        let shift = distance as isize;
        if matches_at(shift) >= threshold {
            return shift;
        }
        if matches_at(-shift) >= threshold {
            return -shift;
        }
    }
    0
}

/// 软换行链一次最多拼多少行（见 [`Terminal::link_row_chain`]）。
///
/// 上限由「向上回溯」决定：`cat 巨大单行文件` 会让几百上千行都带 `WRAPLINE`，
/// 无上限回溯等于每次 hover 都重扫整段输出。URL/路径长到这个量级也不像人手输
/// 的，撞到上限就当没有链接 —— 只会「不认」，不会「认错」。
const MAX_LINK_CHAIN_ROWS: usize = 64;

/// 一次命中测试的完整结果：三种链接各自在**被点行**上的命中。
///
/// hover 的优先级（OSC8 > URL > 文件路径）由消费方决定；一次性给出全部
/// 候选，好让一次鼠标移动只重建一次软换行链（见
/// [`Terminal::link_hits_at_viewport_position`]）。
#[derive(Clone, Debug, Default)]
pub struct LinkHits {
    /// OSC8 显式链接：`(uri, id, start_col, end_col)`。
    pub hyperlink: Option<(String, String, usize, usize)>,
    /// 正则识别出的 URL：`(url, start_col, end_col)`。
    pub url: Option<(SharedString, usize, usize)>,
    /// 推断出的文件路径候选（含 `:line:col` 拆分结果）。
    pub file: Option<FileHit>,
}

/// 被点行所在的软换行链：`clicked_row` 是被点行在 `rows` 里的下标。
///
/// 行按文本顺序排列：视口内的行借用 `last_content` 的切片，链首越过视口
/// 顶端时补进来的 scrollback 行只能自持（见
/// [`Terminal::scrollback_rows_above_viewport`]）。
struct LinkChain<'a> {
    clicked_row: usize,
    rows: Vec<Cow<'a, [IndexedCell]>>,
}

impl LinkChain<'_> {
    /// `detect_*_in_rows` 消费的行切片迭代器。
    fn row_slices(&self) -> impl Iterator<Item = &[IndexedCell]> + '_ {
        self.rows.iter().map(|row| &row[..])
    }
}

/// 滚动区搜索命中：起点 / 终点为 grid 绝对坐标（同一行内，`end` 为开区间列）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchMatch {
    pub start: AlacPoint,
    pub end: AlacPoint,
}

/// 远程终端输入回调类型
pub type RemoteInputCallback = Box<dyn Fn(&[u8]) + Send>;

/// 远程终端调整大小回调类型
/// 远程窗口尺寸变更回调：`(cols, rows, cell_width, cell_height, scale)`。
///
/// `cell_width` / `cell_height` 是**物理像素**（已按 `scale` 换算），来自
/// 终端自己的 `terminal_bounds`。挂接式终端必须把它原样传给守护进程：
/// 那一侧要用它回答 `CSI 16 t` 与 `?2048` 尺寸上报，而它没有窗口、算不出
/// 单元格尺寸。早先回调只带 `(cols, rows, scale)`，调用方只能填 0——于是
/// 上报变成 `\\x1b[6;0;0t`，TUI 会按退化几何缩放图像、算错布局比例。
///
/// `scale` 一并保留：远程 SSH 那条路径要把它交给 `ws_xpixel`。
///
/// 放在参数里而不是让实现方自己捕获，是因为捕获会在终端创建时就固化一个
/// 值，跨显示器拖动后就是过期数据。
pub type RemoteResizeCallback = Box<dyn Fn(u16, u16, u16, u16, f32) + Send>;

/// Kitty 图形协议的图像集合。
///
/// 两条字节管线（本地读线程 / 远程 UI 线程）都写入同一份存储，因为本地
/// 终端的读线程与 UI 线程需要共享它：读线程解析并落盘图像，UI 线程渲染。
/// 用 `Arc<Mutex<..>>` 而非 `FairMutex`——读写都是短临界区（哈希表插入/
/// 快照遍历），不涉及 vte 解析，无需 alacritty 那套让锁语义。
///
/// `generation` 独立于 `Terminal::content_generation`：图像变化不改变网格内容，
/// 但需要触发重绘，用单独的代际号可以精确地区分「只有图像变了」。
///
/// 内部只有两个 `Arc`，`Clone` 即共享同一份存储与代际号（浅拷贝），这正是
/// 扫描器与渲染层看到同一份图像的语义。
#[derive(Clone)]
pub struct KittyImages {
    storage: std::sync::Arc<std::sync::Mutex<KittyStorage>>,
    /// 存储变更代际（每次插入/删除/放置时自增）。
    generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl KittyImages {
    pub fn new(limit_bytes: usize) -> Self {
        Self {
            storage: std::sync::Arc::new(std::sync::Mutex::new(KittyStorage::new(limit_bytes))),
            generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// 存储句柄（供扫描器构造 `ImageStore`）。
    pub fn storage(&self) -> std::sync::Arc<std::sync::Mutex<KittyStorage>> {
        self.storage.clone()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 在当前代际上叠加 `delta`（由渲染层读到时使用，避免额外加锁读两次）。
    pub fn bump_generation(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// 只读访问存储（渲染/测试用）。持锁期间执行，勿在其中再取 `term` 锁。
    pub fn with_storage<R>(&self, f: impl FnOnce(&KittyStorage) -> R) -> R {
        let guard = crate::terminal::kitty::storage::lock_unpoisoned(&self.storage);
        f(&guard)
    }

    /// 可变访问存储。只给 UI 线程上的操作使用（如推进动画帧）——读线程
    /// 永远只读，因此这里的可变借用不会与渲染路径冲突。同样勿在其中取
    /// `term` 锁。
    pub fn with_storage_mut<R>(&self, f: impl FnOnce(&mut KittyStorage) -> R) -> R {
        let mut guard = crate::terminal::kitty::storage::lock_unpoisoned(&self.storage);
        f(&mut guard)
    }
}

impl Default for KittyImages {
    fn default() -> Self {
        Self::new(KITTY_IMAGE_LIMIT)
    }
}

pub struct Terminal {
    term: Arc<FairMutex<Term<ZedListener>>>,
    /// 事件通道发送端，留在 UI 侧。
    ///
    /// `Term` 本身也持有一份，但读线程/解析线程退出时会 drop 它手里的
    /// 最后一份（如果 UI 不持），`futures::mpsc` 关闭通道会唤醒 GPUI 任务，
    /// 而这个唤醒发生在工作线程上——`#[gpui::test]` 会判成非确定性线程活动，
    /// 真实运行时也会把终端生命周期绑在读线程退出顺序上。UI 持有发送端后，
    /// 通道只在 `Terminal` 析构时关闭。
    _listener: ZedListener,
    /// 本地 PTY 启动出来的首个子进程 pid，通常就是 shell 进程。
    pub child_process_id: Option<u32>,
    /// shell 所在的进程组 id，用来判断当前前台程序是否仍然是 shell。
    #[cfg(unix)]
    shell_process_group_id: Option<i32>,
    /// 本地 PTY master fd，用来读取当前 TTY 的前台进程组。
    #[cfg(unix)]
    pty_master_fd: Option<i32>,
    /// 启动时使用的 shell 程序路径（如 "/bin/zsh"），用于生成 tab 标签。
    shell_program: Option<String>,
    /// 本会话注入发行版的 cwd 标记值（仅 WSL 标签页，见
    /// [`crate::utils::wsl::inject_cwd_token`]）。
    ///
    /// spawn 时随 `WSLENV` 送进发行版，之后轮询用同一个值去 `/proc` 里认出
    /// 这个标签页的 shell——没有它，`cd` 之后的 Linux 侧 cwd 就没人能问到。
    wsl_cwd_token: Option<String>,
    /// 远程 shell 提示符是否已准备好。
    remote_shell_ready: bool,
    /// 终端通过 OSC 7 / CurrentDir 等序列主动上报的工作目录。
    ///
    /// 两条管线都在这里汇合：
    /// - 本地 PTY：读线程的扫描器摘出 OSC，经 `LocalNotice::Osc` 回到 UI 线程
    ///   后由 `handle_local_osc` 喂进 `try_handle_osc_sequence`（host 须为本机）。
    /// - SSH：字节在 UI 线程解析，`process_pty_data` 就地判定。host 属于远端，
    ///   不做本机校验。
    ///
    /// 统一保存"终端自己声明的 cwd"，可以避免再用 `lsof`/进程 cwd 猜测 shell
    /// 状态；后者无法稳定追踪 shell 内建 `cd` 后的实时目录。
    ///
    /// 历史注记：这里曾写着"本地 PTY 走 vendored vte/alacritty 的 OSC 7 事件，
    /// 由 `PwdChanged` 写入"——**那是错的**。alacritty 0.26 与 vte 0.15 都没有
    /// `PwdChanged`，vte 的 `osc_dispatch` 对 OSC 7 直接落到 `unhandled()` 丢弃，
    /// 因此在补上本地拦截之前，本地 shell 的 cwd 上报一直是石沉大海。
    reported_working_directory: Option<String>,
    /// 检测到的远程操作系统
    pub remote_os: Option<RemoteOS>,
    /// 远程前台进程名（由远程 shell 的 preexec hook 通过 OSC 上报）
    remote_process_name: Option<String>,
    /// 端口转发的建立结果（`None` = 该连接未配置转发，或尚未回报）。
    /// 与 `remote_os` 同属「连接期一次性结果」，由 `DriverEvent::PortForward` 写入。
    port_forward_status: Option<PortForwardStatus>,
    /// 进程检测发现的前台 CLI agent。`None` = 前台不是 agent（含 shell 回到前台）。
    ///
    /// 只回答"是哪个 agent"，**不代表它在忙**——回合状态一律以
    /// `agent_session` 为准（见 [`Self::agent_session`]）。
    foreground_agent: Option<CLIAgent>,
    /// 前台进程的完整 argv（末次探测结果）。
    ///
    /// 与 `foreground_agent` 同源、同一次探测产出：agent 识别只是 argv 的一种
    /// 解读，而标签上的程序方块（`crate::programs`）需要完整命令行才能认出
    /// `node .../vite` 这类被解释器包着的程序。拆成两个字段而不是一个结构体，
    /// 是因为 `foreground_agent` 还有 hook 声明这条独立来源。
    foreground_argv: Option<Vec<String>>,
    /// hook 事件驱动的 agent 回合状态。
    ///
    /// 与 `foreground_agent` 的两种解耦情况：
    /// - 装了 hook 但进程检测认不出（agent 被包装器裹着）：靠事件里的 agent 兜底建 session。
    /// - 没装 hook：检测出身份、session 为 `None`，界面显示品牌图标 + Idle，绝不误报 Working。
    agent_session: Option<AgentSessionState>,
    /// 用户按下的「打断」键是否还在等宽限窗（见 [`Self::note_interrupt_key`]）。
    ///
    /// 存在的理由：多数 agent 在用户打断回合时不发 hook，但少数会（Kimi 的
    /// `Interrupt`、与按键赛跑的 `Stop`）。宽限窗让后者先说话，避免把还在
    /// 跑的回合过早判成结束。
    agent_interrupt_pending: Option<std::time::Instant>,
    /// 最近一次 agent 事件（或 session 重置）的时刻，用于放弃静默过久的回合。
    agent_last_event: Option<std::time::Instant>,
    window_title: Option<String>,
    /// 本地终端读线程的发送端（输入/尺寸/关闭的唯一通道）。
    ///
    /// 本地与远程互斥：本地终端只有这一条输入通道，远程走
    /// `remote_input_callback` / `remote_resize_callback`。
    local_sender: Option<crate::terminal::local_pty::LocalSender>,
    /// 本地读线程句柄。持有它以保证读线程存活至终端析构。
    /// 字段本身不被读取，故以下划线前缀标记。
    _local_reader: Option<crate::terminal::local_pty::LocalReader>,
    /// PTY 模式 SSH 的句柄。`kill()` 必须显式 `close()`：只 drop 回调闭包
    /// 会让事件循环的 sender 断开，alacritty 在收到 `Disconnected` 时
    /// `panic!("event loop channel closed")`，而 `ssh` 子进程也可能挂着。
    ssh_pty_terminal: Option<SshPtyTerminal>,
    /// Kitty 图形协议已存储的图像（本地路径：读线程写入，UI 线程只读渲染）。
    ///
    /// 远程路径下扫描发生在 UI 线程，直接由这里的扫描器更新。
    images: KittyImages,
    /// 待回写给 PTY 的协议应答（由读线程/扫描器投递，UI 线程消费）。
    kitty_replies: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    /// 图像集合自上次重绘以来是否变化（读线程置位，UI 线程清除）。
    kitty_images_dirty: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 图像变更代际：每次重绘时若与快照不同则触发一次全量重绘。
    kitty_generation: u64,
    last_kitty_generation: u64,
    /// 远程路径的协议扫描器。
    ///
    /// 本地路径的扫描发生在读线程内，UI 线程只读结果；远程路径的字节本来
    /// 就在 UI 线程解析，因此扫描器也放在这里（`None` = 本地/headless）。
    kitty_scanner: Option<crate::terminal::kitty::scanner::KittyGraphicsScanner>,
    /// Kitty clipboard（OSC 5522）的写入事务状态。
    kitty_clipboard: crate::terminal::kitty::clipboard::ClipboardState,
    /// Kitty DnD（OSC 72）注册与 drop-target 状态。
    kitty_dnd: crate::terminal::kitty::dnd::DndState,
    last_content: TerminalContent,
    /// Reusable buffer for the full-viewport row fingerprints. A Full damage
    /// frame used to allocate a fresh `Vec<u64>` every time; alternating with
    /// `last_content.row_hashes` keeps two buffers alive and allocation-free.
    row_hash_scratch: Vec<u64>,
    pub content_generation: u64,
    content_dirty: bool,
    /// 最近一次「有字节真的被解析进网格」的时刻（见 [`AGENT_STREAM_WINDOW`]）。
    ///
    /// 与 `content_generation` 同步更新：两者都是「输出发生了」的证据，只是
    /// 一个用于缓存失效，一个用于时间窗判定（扫光动画 / agent 计时器）。
    last_output_at: Option<std::time::Instant>,
    /// 同步更新卡住时的解冻计时器（见 [`Self::watch_sync_hold`]）。
    ///
    /// `Task` 被 drop 即取消；正常收到 `?2026l` 时清掉它，不留空转的定时器。
    sync_hold_task: Option<Task<()>>,
    /// 从什么时候起画面被同步更新（`CSI ?2026h`）冻住。
    ///
    /// `Some(t)` 表示解析器停在同步块里、且已经停了多久。超过
    /// [`MAX_SYNC_HOLD`] 就强制解冻一次（见 [`Self::release_stuck_sync`]）——
    /// 否则一帧丢掉收尾 `?2026l` 就会让界面永久冻死。
    sync_held_since: Option<std::time::Instant>,
    /// 连续多少次因为拿不到网格锁而跳过了快照刷新（见 `update_last_content`）。
    /// 超过 [`MAX_SNAPSHOT_LOCK_SKIPS`] 后退回公平锁，保证画面一定跟得上。
    snapshot_lock_skips: u32,
    /// 测试专用：增量快照分支的命中次数（见 `incremental_snapshot_count_for_test`）。
    #[cfg(test)]
    incremental_snapshot_count: u64,
    /// 测试专用：兜底全量重建分支的命中次数（见 `row_ranges` 不一致那条路径）。
    #[cfg(test)]
    snapshot_fallback_count: u64,
    /// 测试专用：累计重建了多少个 `IndexedCell`（增量快照收益的直接度量）。
    #[cfg(test)]
    snapshot_cells_built: u64,
    /// 测试专用：部分帧累计重算了多少行指纹（应只覆盖脏行）。
    #[cfg(test)]
    snapshot_rows_hashed: u64,
    /// 每次 update_last_content 后，标记哪些 viewport 行（0 = 顶行）发生了变化
    dirty_rows: Vec<bool>,
    /// 每次 update_last_content 后，记录 viewport 行的脏区列范围 `(left, right)`。
    /// 若该行无变更则为 `None`；全量刷新时所有行为 `Some((0, cols-1))`。
    dirty_row_bounds: Vec<Option<(usize, usize)>>,
    /// 事件循环任务（保持任务存活，防止被 drop；字段不被读取故加下划线前缀）
    _event_loop_task: Option<Task<()>>,
    /// 远程驱动任务（保持任务存活，防止被 drop；字段不被读取故加下划线前缀）
    _driver_task: Option<Task<()>>,
    /// 最新待应用的窗口尺寸（合并器只保留最新值；网格与 PTY/SSH 一起原子应用）。
    pending_resize: Option<TerminalBounds>,
    /// resize 合并任务句柄（ghostty 式 25ms 非重置节流）；drop 即取消。
    resize_task: Option<Task<()>>,
    /// 跳过快照刷新后的补帧任务句柄（见 [`SNAPSHOT_RETRY_DELAY`]）；drop 即取消。
    ///
    /// 只保证「一定会再有一帧」，不保证那一帧就能拿到锁——拿不到就再排一个，
    /// 直到 `MAX_SNAPSHOT_LOCK_SKIPS` 触发的公平锁兜底把它刷完为止。
    snapshot_retry_task: Option<Task<()>>,
    /// 是否已完成首次 resize。deepterm 特有：PTY 以默认 55×18 启动，首帧需立即
    /// 校正（ghostty spawn 时就用 surface 实际尺寸创建 PTY，无此问题）。
    resize_primed: bool,
    /// VTE 解析器状态（跨数据块保持，避免转义序列在 chunk 边界处被截断导致乱码）
    vte_processor: Processor<StdSyncHandler>,
    /// 输入区起点锚点（OSC 133;B 标记处 / 无集成 shell 时的回显锚点）。
    ///
    /// shell 回显会把光标留在当前行内容的末尾，因此“光标 == 锚点”即输入行为空。
    /// 判定逻辑见 [`Terminal::input_line_blank`]。
    /// - 远程集成 shell：提示符绘制完成时 OSC 133;B 精确设置锚点；
    /// - 本地未上报 133;B 的 shell（如未注入集成脚本）：退化为
    ///   [`Terminal::write`] 时捕获的“首个输入前的光标位置”（即提示符末尾）。
    ///
    /// 锚点失效时机：resize / clear（reflow 改变行列）、写入回车（提示符即将重绘）、
    /// shell 重回前台（旧提示符位置作废，如退出编辑器后）。
    input_area_start: Option<AlacPoint>,
    /// 上一次观察到的前台状态，用于检测“程序退出 → shell 回到前台”的转换；
    /// 转换发生时旧锚点必然过期，交由下一次输入重新捕获。
    shell_fg_observed: Option<bool>,
    /// 跨 chunk 未完成的 OSC 序列暂存。
    ///
    /// 若 OSC 终止符落在下一个 PTY 读取块中，直接把残尾透传给 vte 会导致
    /// 应用层（133;A/B/C、OSC 7 等）永远看不到这个序列；这里把残尾缓存
    /// 起来与下一个 chunk 拼接后再扫描。超过上限则放弃缓存直接透传，防止
    /// 异常输出（无终止符的 ESC ]）无限占用内存。
    pending_osc: Vec<u8>,
    pub terminal_bounds: TerminalBounds,
    /// 远程路径的统一 CSI 探测与私有模式协议状态（2048 / 1016 / 2031 / modifyOtherKeys 等）。
    remote_protocol: crate::terminal::escape_scan::CsiProtocolState,
    /// 本地路径的 1016 状态句柄（读线程写、UI 线程读）。
    local_mode_1016: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 本地路径的 2031（配色方案变化上报）状态句柄（读线程写、UI 线程读）。
    local_mode_2031: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 本地路径的 xterm modifyOtherKeys 级别句柄（0 / 1 / 2，读线程写、UI 线程读）。
    local_modify_other_keys: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// 当前主题是否为暗色（UI 线程写、读线程和远程探测读；默认 true）。
    is_dark_theme: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 当前窗口所在的显示缩放（`Window::scale_factor()`，Retina 上为 2.0）。
    ///
    /// `terminal_bounds` 存逻辑点，而尺寸上报必须给物理像素
    /// （ghostty `renderer/size.zig:24-27`），两者相差正好这个系数。
    /// 只用于 [`TerminalBounds::term_geometry`] / `window_size` 的投影，
    /// 绝不参与布局或命中测试。
    display_scale: f32,
    selection_phase: SelectionPhase,
    /// Whether a mouse press was reported to the terminal application (mouse
    /// mode active at `mouse_down` time). The release report must be paired
    /// with the press report even if the shift modifier changes mid-drag,
    /// otherwise applications receive an unpaired release (or never see the
    /// button go up and treat all later motion as a drag).
    mouse_report_active: bool,
    last_mouse_position: Option<Point<Pixels>>,
    /// MOUSE_MOTION 模式下最近一次已上报的网格坐标（行,列）。
    /// 移动事件可达数百 Hz，同一 cell 内的重复移动不再向 PTY 发报文
    /// （alacritty 同样按 cell 去重），避免远端重绘回报放大成全帧重排版。
    last_reported_mouse_cell: Option<(Line, Column)>,
    /// Scroll accumulator for smooth scrolling (trackpad support)
    /// Accumulates partial scroll amounts and applies them when they reach a full line
    scroll_px: Pixels,
    /// Scrollbar drag state - stores the y-offset within the thumb where dragging started
    /// This is stored in Terminal to persist across render cycles
    pub scrollbar_drag_offset: Rc<Cell<Option<Pixels>>>,
    /// Last time the terminal was scrolled (for scrollbar auto-hide)
    pub last_scroll_time: Cell<Instant>,
    /// 用户/默认请求的 scrollback 行数；实际行数还会按
    /// [`SCROLLBACK_BUDGET_BYTES`] 随列数折算。
    scrollback_requested: usize,
    /// 终端类型（本地或远程）
    terminal_type: TerminalType,
    /// 远程终端输入回调（用于发送数据到SSH）
    remote_input_callback: Option<RemoteInputCallback>,
    /// 远程终端调整大小回调
    remote_resize_callback: Option<RemoteResizeCallback>,
    /// russh 句柄（用于查询 SSH 连接状态）
    russh_handle: Option<RusshTerminal>,
    /// 终端视图是否获得焦点（用于剪辑板操作守卫）
    focused: bool,
    /// 上一次 Wakeup 时观察到的焦点上报模式（DECSET ?1004）状态。
    /// 用于检测「应用刚开启焦点上报」的跳变，补发初始 `CSI I`。
    focus_mode_reported: bool,
    /// Wakeup 时抢不到网格锁，焦点模式检查被推迟到下一次快照。
    /// 这样 Wakeup 路径完全不阻塞在 `FairMutex` 上（9/25 采样主线程
    /// 46.5% 的 `__psynch_cvwait` 就来自这里）。
    focus_check_pending: bool,
}

/// 把一个 argv[0] 变成标签上能显示的程序名。
///
/// 去掉目录、去掉 Windows 的 `.exe`、去掉登录 shell 的前导 `-`
/// （`-zsh` → `zsh`）：`argv[0]` 是程序自己填的，形状并不统一。
fn program_display_name(argv0: &str) -> String {
    let base = argv0.rsplit(['/', '\\']).next().unwrap_or(argv0);
    let base = base.trim_start_matches('-');
    match base.len().checked_sub(4) {
        Some(i) if base.is_char_boundary(i) && base[i..].eq_ignore_ascii_case(".exe") => {
            base[..i].to_string()
        }
        _ => base.to_string(),
    }
}

/// 构造「字节来自外部」的终端所需的全部输入源。
///
/// 这些字段成对出现（term/listener 绑定同一份网格，events/driver 是两条
/// 事件流，input/resize 是回写通道），因此打包传递而不是逐个罗列。
#[allow(clippy::too_many_arguments)]
struct AttachableParts<F, R>
where
    F: Fn(&[u8]) + Send + Sync + 'static,
    R: Fn(u16, u16, u16, u16, f32) + Send + Sync + 'static,
{
    term: Arc<FairMutex<Term<ZedListener>>>,
    listener: ZedListener,
    events_rx: UnboundedReceiver<AlacTermEvent>,
    driver_rx: async_channel::Receiver<DriverEvent>,
    input_handler: F,
    resize_handler: R,
    scrollback_requested: usize,
    russh_handle: Option<RusshTerminal>,
}

impl Terminal {
    fn terminal_config_with_scrollback(scrollback_lines: usize) -> Config {
        Config {
            scrolling_history: scrollback_lines.min(MAX_SCROLLBACK_LINES),
            default_cursor_style: AlacCursorStyle {
                shape: AlacCursorShape::Block,
                blinking: false,
            },
            osc52: alacritty_terminal::term::Osc52::CopyPaste,
            // Kitty 键盘协议：vte 负责解析 CSI u 模式栈并应答 CSI ? u 查询，
            // 键编码由 mappings/keys.rs 的 kitty 分支负责。
            kitty_keyboard: true,
            ..Config::default()
        }
    }

    /// 测试 / 基准专用：构造无 PTY、无驱动任务的终端实体。
    ///
    /// 内容通过 [`Terminal::handle_remote_data`]（直接驱动 vte 解析器）注入，
    /// 不产生子进程、不启动事件循环，保证基准与内存探针的输入完全确定。
    /// 正式代码路径请勿使用：`sender` 为空意味着所有 PTY 相关操作都是 no-op。
    #[doc(hidden)]
    pub fn new_headless(cx: &mut App, scrollback_lines: usize) -> Entity<Self> {
        let (events_tx, _events_rx) = unbounded();
        let listener = ZedListener(events_tx);
        let default_bounds = TerminalBounds::default();
        let config = Self::terminal_config_with_scrollback(scrollback_lines);
        let term = Arc::new(FairMutex::new(Term::new(
            config,
            &default_bounds,
            listener.clone(),
        )));

        cx.new(|_cx| Self {
            term,
            _listener: listener,
            child_process_id: None,
            #[cfg(unix)]
            shell_process_group_id: None,
            #[cfg(unix)]
            pty_master_fd: None,
            shell_program: None,
            wsl_cwd_token: None,
            remote_shell_ready: false,
            reported_working_directory: None,
            remote_os: None,
            remote_process_name: None,
            port_forward_status: None,
            foreground_agent: None,
            foreground_argv: None,
            agent_session: None,
            agent_interrupt_pending: None,
            agent_last_event: None,
            window_title: None,
            local_sender: None,
            _local_reader: None,
            ssh_pty_terminal: None,
            images: KittyImages::default(),
            kitty_replies: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            kitty_images_dirty: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            kitty_generation: 0,
            last_kitty_generation: 0,
            kitty_scanner: None,
            kitty_clipboard: Default::default(),
            kitty_dnd: Default::default(),
            last_content: TerminalContent::default(),
            row_hash_scratch: Vec::new(),
            content_generation: 0,
            content_dirty: false,
            last_output_at: None,
            sync_held_since: None,
            sync_hold_task: None,
            snapshot_lock_skips: 0,
            #[cfg(test)]
            incremental_snapshot_count: 0,
            #[cfg(test)]
            snapshot_fallback_count: 0,
            #[cfg(test)]
            snapshot_cells_built: 0,
            #[cfg(test)]
            snapshot_rows_hashed: 0,
            dirty_rows: Vec::new(),
            dirty_row_bounds: Vec::new(),
            _event_loop_task: None,
            _driver_task: None,
            pending_resize: None,
            resize_task: None,
            snapshot_retry_task: None,
            resize_primed: false,
            vte_processor: Processor::<StdSyncHandler>::new(),
            input_area_start: None,
            shell_fg_observed: None,
            pending_osc: Vec::new(),
            remote_protocol: crate::terminal::escape_scan::CsiProtocolState::default(),
            local_mode_1016: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            local_mode_2031: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            local_modify_other_keys: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            is_dark_theme: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            display_scale: 1.0,
            terminal_bounds: default_bounds,
            selection_phase: SelectionPhase::Ended,
            mouse_report_active: false,
            last_mouse_position: None,
            last_reported_mouse_cell: None,
            scroll_px: px(0.0),
            scrollbar_drag_offset: Rc::new(Cell::new(None)),
            last_scroll_time: Cell::new(Instant::now()),
            scrollback_requested: scrollback_lines.min(MAX_SCROLLBACK_LINES),
            terminal_type: TerminalType::Local,
            remote_input_callback: None,
            remote_resize_callback: None,
            russh_handle: None,
            focused: true,
            focus_mode_reported: false,
            focus_check_pending: false,
        })
    }

    fn build_local_terminal(
        cx: &mut App,
        mut pty_options: tty::Options,
        pty_error_message: String,
        remote_os: Option<RemoteOS>,
        shell_program: Option<String>,
    ) -> Entity<Self> {
        // 把当前二进制所在目录前置进子 shell 的 PATH：Finder 启动与
        // `cargo run` 都不保证 deepterm 已在 PATH 里，而用户在终端里可能想
        // 直接调它。仅注入本地 PTY，不能把本机路径传给 SSH。
        if let Ok(executable) = std::env::current_exe()
            && let Some(directory) = executable.parent()
        {
            let path = pty_options.env.get("PATH").cloned().unwrap_or_default();
            if let Ok(path) = std::env::join_paths(
                std::iter::once(directory.to_path_buf()).chain(std::env::split_paths(&path)),
            ) {
                pty_options
                    .env
                    .insert("PATH".into(), path.to_string_lossy().into_owned());
            }
        }
        // WSL 标签页：给本会话的 shell 打一个唯一 cwd 标记，并把它点名进
        // WSLENV——WSL 只透传 WSLENV 里列出的变量，不加就没法把标记送进发行版。
        //
        // 这是「cd 之后文件树根跟着走」的**唯一**实时来源：WSL 标签页没有
        // shell integration（拿不到 OSC 7），Windows 侧的进程 cwd 查询又只看得到
        // `wsl.exe` 自己。后续轮询用这个值进 `/proc` 里认出本标签页的 shell。
        //
        // `cfg(windows)`：WSL 标签页只在 Windows 上存在。unix 上不能进这个分支
        // ——那里若有个恰好叫 `wsl` 的程序，给它注入 `WSLENV`/`DEEPTERM_CWD_TOKEN`
        // 就是凭空改变用户 shell 的环境。
        #[cfg(windows)]
        let wsl_cwd_token = shell_program
            .as_deref()
            .filter(|program| crate::utils::wsl::is_wsl_command(program))
            .map(|_| crate::utils::wsl::inject_cwd_token(&mut pty_options.env));
        #[cfg(not(windows))]
        let wsl_cwd_token: Option<String> = None;
        let (events_tx, events_rx) = unbounded();
        let listener = ZedListener(events_tx.clone());
        let default_bounds = TerminalBounds::default();
        let pty = match tty::new(&pty_options, default_bounds.into(), 0) {
            Ok(pty) => pty,
            Err(err) => {
                log::error!("{}: {}", pty_error_message, err);
                return cx.new(|_cx| Self::create_error_terminal());
            }
        };
        let scrollback_requested = settings_scrollback_lines(cx);
        let scrollback_lines =
            scrollback_lines_for_cols(scrollback_requested, default_bounds.num_columns());
        let term = Arc::new(FairMutex::new(Term::new(
            Self::terminal_config_with_scrollback(scrollback_lines),
            &default_bounds,
            listener.clone(),
        )));
        #[cfg(unix)]
        let (child_process_id, shell_process_group_id, pty_master_fd) = {
            let pid = pty.child().id();
            // SAFETY:`getpgid` 传入刚创建的子进程 pid（有效正整数），
            // 无指针参数，失败时返回 -1 并设置 errno，已判 `>=0` 处理；
            // fd 复用竞态理论存在但窗口极小，失败仅降级为 None，不影响终端创建。
            let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
            (
                Some(pid),
                if pgid >= 0 { Some(pgid) } else { None },
                Some(pty.file().as_raw_fd()),
            )
        };
        #[cfg(not(unix))]
        let child_process_id = pty.child_watcher().pid().map(|p| p.get());

        // Kitty 图形协议：读线程/扫描器写入，UI 线程渲染。存储在这两条
        // 管线之间共享，因此这里先建好再分别交给扫描器与 `Terminal`。
        let images = KittyImages::default();
        let kitty_replies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kitty_images_dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // 模式 1016 / 2031 / modifyOtherKeys / 暗色主题的跨线程状态句柄。
        let local_mode_1016 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let local_mode_2031 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let local_modify_other_keys = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        let is_dark_theme = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));

        // 本地终端字节管线：自建读线程（`LocalReader`），字节经应用层扫描后
        // 再喂 vte，这样 APC（Kitty 图形协议）才能被拦截。Windows 的 conpty
        // 同样走这条管线（`Pty` 抽象已覆盖平台差异），扫描器不再是 unix 独占。
        // 系统 conhost 的 ConPTY 会丢 APC，Windows 上必须同时分发 WT 的
        // `conpty.dll`（见 `local_pty` 模块文档）。
        //
        // 初始几何由 `LocalReader::spawn` 统一注入（见其 `initial_geometry`
        // 参数），这里只需构造扫描器并交出跨线程状态句柄。
        let scanner = crate::terminal::kitty::scanner::KittyGraphicsScanner::with_storage(
            images.storage(),
            KITTY_IMAGE_LIMIT > 0,
            Box::new(KittyReplySink {
                replies: kitty_replies.clone(),
                changed: kitty_images_dirty.clone(),
            }),
        )
        .with_mode_1016_shared(local_mode_1016.clone())
        .with_mode_2031_shared(local_mode_2031.clone())
        .with_modify_other_keys_shared(local_modify_other_keys.clone())
        .with_is_dark_theme_shared(is_dark_theme.clone());
        let terminal_listener = listener.clone();
        let (local_reader, local_notices) = match crate::terminal::local_pty::LocalReader::spawn(
            pty,
            term.clone(),
            listener,
            Box::new(scanner),
            default_bounds.into(),
        ) {
            Ok(parts) => (Some(parts.reader), Some(parts.notices)),
            Err(e) => {
                log::error!("Failed to spawn local PTY reader: {e}");
                return cx.new(|_cx| Self::create_error_terminal());
            }
        };

        cx.new(|cx| {
            let term_clone = term.clone();
            let event_loop_task = cx.spawn(async move |this, cx| {
                let mut events_rx = events_rx;
                while let Some(event) = events_rx.next().await {
                    let _ = this.update(cx, |terminal: &mut Self, cx| {
                        terminal.process_event(event, cx);
                    });
                    smol::future::yield_now().await;
                }
            });

            // 把读线程的通知（重绘 / 子进程退出 / OSC 旁路）泵到 UI 线程。
            // 读线程自身只做 vte 解析，凡需要 `Context` 的副作用都在这里完成。
            let reader_notice_task = local_notices.map(|notices| {
                cx.spawn(async move |this, cx| {
                    while let Ok(notice) = notices.recv().await {
                        let handled = this.update(cx, |terminal: &mut Self, cx| {
                            terminal.handle_local_notice(notice, cx);
                        });
                        if handled.is_err() {
                            break;
                        }
                    }
                })
            });

            Self {
                term: term_clone,
                _listener: terminal_listener,
                child_process_id,
                #[cfg(unix)]
                shell_process_group_id,
                #[cfg(unix)]
                pty_master_fd,
                shell_program,
                wsl_cwd_token,
                remote_shell_ready: false,
                reported_working_directory: None,
                remote_os,
                remote_process_name: None,
                port_forward_status: None,
                foreground_agent: None,
                foreground_argv: None,
                agent_session: None,
                agent_interrupt_pending: None,
                agent_last_event: None,
                window_title: None,
                local_sender: local_reader.as_ref().map(|r| r.sender()),
                _local_reader: local_reader,
                ssh_pty_terminal: None,
                images,
                kitty_replies,
                kitty_images_dirty,
                kitty_generation: 0,
                last_kitty_generation: 0,
                kitty_scanner: None,
                kitty_clipboard: Default::default(),
                kitty_dnd: Default::default(),
                last_content: TerminalContent::default(),
                row_hash_scratch: Vec::new(),
                content_generation: 0,
                content_dirty: false,
                last_output_at: None,
                sync_held_since: None,
                sync_hold_task: None,
                snapshot_lock_skips: 0,
                #[cfg(test)]
                incremental_snapshot_count: 0,
                #[cfg(test)]
                snapshot_fallback_count: 0,
                #[cfg(test)]
                snapshot_cells_built: 0,
                #[cfg(test)]
                snapshot_rows_hashed: 0,
                dirty_rows: Vec::new(),
                dirty_row_bounds: Vec::new(),
                _event_loop_task: Some(event_loop_task),
                _driver_task: reader_notice_task,
                pending_resize: None,
                resize_task: None,
                snapshot_retry_task: None,
                resize_primed: false,
                vte_processor: Processor::<StdSyncHandler>::new(),
                input_area_start: None,
                shell_fg_observed: None,
                pending_osc: Vec::new(),
                remote_protocol: crate::terminal::escape_scan::CsiProtocolState::default(),
                // 复用上面交给扫描器的那几份 `Arc`：读线程写、UI 线程读。
                local_mode_1016: local_mode_1016.clone(),
                local_mode_2031: local_mode_2031.clone(),
                local_modify_other_keys: local_modify_other_keys.clone(),
                is_dark_theme: is_dark_theme.clone(),
                display_scale: 1.0,
                terminal_bounds: default_bounds,
                selection_phase: SelectionPhase::Ended,
                mouse_report_active: false,
                last_mouse_position: None,
                last_reported_mouse_cell: None,
                scroll_px: px(0.0),
                scrollbar_drag_offset: Rc::new(Cell::new(None)),
                last_scroll_time: Cell::new(Instant::now()),
                scrollback_requested,
                terminal_type: TerminalType::Local,
                remote_input_callback: None,
                remote_resize_callback: None,
                russh_handle: None,
                focused: true,
                focus_mode_reported: false,
                focus_check_pending: false,
            }
        })
    }

    pub fn new(cx: &mut App, working_directory: Option<PathBuf>) -> Entity<Self> {
        // Windows 上「挑默认 shell」是靠**真的跑一次**探测进程完成的，而
        // powershell/pwsh 都是控制台程序：从 GUI 子系统进程里用
        // `Command::output()` 启动它们，Windows 会新分配控制台并显示窗口，
        // 用户看到的是「标签页还没出来，先闪一个黑框」。
        // `hidden_command` 加上 `CREATE_NO_WINDOW` 消掉这个闪烁。
        #[cfg(windows)]
        let default_shell = {
            let probe_runs = |program: &str| {
                crate::utils::console::hidden_command(program)
                    .arg("-NoProfile")
                    .arg("-Command")
                    .arg("exit 0")
                    .output()
                    .is_ok()
            };
            if probe_runs("powershell.exe") {
                "powershell.exe".to_string()
            } else if probe_runs("pwsh.exe") {
                "pwsh.exe".to_string()
            } else {
                std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string())
            }
        };
        #[cfg(not(windows))]
        let default_shell: String =
            std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());

        let remote_os = Some(detect_local_os());

        let shell_program = default_shell.clone();
        let mut env = crate::terminal::mappings::default_terminal_env();
        let shell = configure_local_shell_integration(default_shell, Vec::new(), &mut env);

        Self::build_local_terminal(
            cx,
            tty::Options {
                shell: Some(shell),
                working_directory,
                env,
                ..Default::default()
            },
            "Failed to create PTY".to_string(),
            remote_os,
            Some(shell_program),
        )
    }

    /// 使用指定命令创建新的本地终端
    ///
    /// # 参数
    ///
    /// * `cx` - GPUI 上下文
    /// * `working_directory` - 工作目录
    /// * `command` - 要执行的命令（如 "powershell.exe", "cmd.exe", "wsl.exe"）
    /// * `args` - 命令参数
    pub fn new_with_command(
        cx: &mut App,
        working_directory: Option<PathBuf>,
        command: &str,
        args: &[String],
    ) -> Entity<Self> {
        let remote_os = {
            let cmd_lower = command.to_lowercase();
            let is_wsl = cmd_lower.ends_with("wsl") || cmd_lower.ends_with("wsl.exe");
            if is_wsl {
                Some(crate::ssh::platform::detect_wsl_os(command, args))
            } else {
                Some(detect_local_os())
            }
        };

        // 与默认 shell 路径（configure_local_shell_integration）相同的
        // PowerShell cwd 同步注入（见 powershell_cwd_sync_args）。注入放在
        // Terminal 层而不是 TerminalView 层：session_state 存的是这里的
        // 原始 command/args，重连重放时会重新注入一份，不会双重叠加。
        let args = powershell_cwd_sync_args(command, args).unwrap_or_else(|| args.to_vec());

        Self::build_local_terminal(
            cx,
            tty::Options {
                shell: Some(tty::Shell::new(command.to_string(), args)),
                working_directory,
                env: crate::terminal::mappings::default_terminal_env(),
                ..Default::default()
            },
            format!("Failed to create PTY for command '{command}'"),
            remote_os,
            Some(command.to_string()),
        )
    }

    fn create_error_terminal() -> Self {
        let listener = ZedListener(unbounded().0);
        let term = Arc::new(FairMutex::new(Term::new(
            Config::default(),
            &TerminalBounds::default(),
            listener.clone(),
        )));

        Self {
            term,
            _listener: listener,
            child_process_id: None,
            #[cfg(unix)]
            shell_process_group_id: None,
            #[cfg(unix)]
            pty_master_fd: None,
            shell_program: None,
            wsl_cwd_token: None,
            remote_shell_ready: false,
            reported_working_directory: None,
            remote_os: None,
            remote_process_name: None,
            port_forward_status: None,
            foreground_agent: None,
            foreground_argv: None,
            agent_session: None,
            agent_interrupt_pending: None,
            agent_last_event: None,
            window_title: None,
            local_sender: None,
            _local_reader: None,
            ssh_pty_terminal: None,
            images: KittyImages::default(),
            kitty_replies: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            kitty_images_dirty: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            kitty_generation: 0,
            last_kitty_generation: 0,
            kitty_scanner: None,
            kitty_clipboard: Default::default(),
            kitty_dnd: Default::default(),
            last_content: TerminalContent::default(),
            row_hash_scratch: Vec::new(),
            content_generation: 0,
            content_dirty: false,
            last_output_at: None,
            sync_held_since: None,
            sync_hold_task: None,
            snapshot_lock_skips: 0,
            #[cfg(test)]
            incremental_snapshot_count: 0,
            #[cfg(test)]
            snapshot_fallback_count: 0,
            #[cfg(test)]
            snapshot_cells_built: 0,
            #[cfg(test)]
            snapshot_rows_hashed: 0,
            dirty_rows: Vec::new(),
            dirty_row_bounds: Vec::new(),
            _event_loop_task: None,
            _driver_task: None,
            pending_resize: None,
            resize_task: None,
            snapshot_retry_task: None,
            resize_primed: false,
            vte_processor: Processor::<StdSyncHandler>::new(),
            input_area_start: None,
            shell_fg_observed: None,
            pending_osc: Vec::new(),
            remote_protocol: crate::terminal::escape_scan::CsiProtocolState::default(),
            local_mode_1016: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            local_mode_2031: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            local_modify_other_keys: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            is_dark_theme: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            display_scale: 1.0,
            terminal_bounds: TerminalBounds::default(),
            selection_phase: SelectionPhase::Ended,
            mouse_report_active: false,
            last_mouse_position: None,
            last_reported_mouse_cell: None,
            scroll_px: px(0.0),
            scrollbar_drag_offset: Rc::new(Cell::new(None)),
            last_scroll_time: Cell::new(Instant::now()),
            scrollback_requested: DEFAULT_SCROLLBACK_LINES,
            terminal_type: TerminalType::Local,
            remote_input_callback: None,
            remote_resize_callback: None,
            russh_handle: None,
            focused: true,
            focus_mode_reported: false,
            focus_check_pending: false,
        }
    }

    /// 构造一个没有 PTY 的错误占位终端。
    ///
    /// 远端 core 启动失败时，界面需要保留一个可渲染的终端实体来显示
    /// `SshConnectView` 的失败页；不能为此偷偷启动本地 shell 或旧 SSH 连接。
    pub fn new_error(cx: &mut App) -> Entity<Self> {
        cx.new(|_| Self::create_error_terminal())
    }

    /// 创建新的 SSH 远程终端
    ///
    /// 优先使用 russh 库进行原生 SSH 连接，采用异步初始化：
    /// - 立即返回终端面板，不阻塞 GPUI 渲染线程
    /// - 在后台建立 SSH 连接
    /// - 连接期间缓存输入数据，连接成功后自动转发
    /// - 若 russh 连接失败，自动回退到 PTY + 系统 ssh 命令方式
    pub fn new_ssh(cx: &mut App, ssh_config: &SshConnectionConfig) -> Entity<Self> {
        Self::new_ssh_with_remote_cwd(cx, ssh_config, None)
    }

    pub fn new_ssh_with_remote_cwd(
        cx: &mut App,
        ssh_config: &SshConnectionConfig,
        remote_cwd: Option<String>,
    ) -> Entity<Self> {
        match preferred_ssh_transport(&ssh_config.auth_method) {
            Ok(PreferredSshTransport::Pty) => {
                log::info!("SSH: 该凭据类型使用系统 ssh PTY 模式");
                Self::new_ssh_pty(cx, ssh_config, remote_cwd)
            }
            Ok(PreferredSshTransport::Russh) | Err(_) => {
                Self::new_ssh_russh(cx, ssh_config, remote_cwd)
            }
        }
    }

    /// 构造一个挂在守护进程上的终端。
    ///
    /// `address` 是守护进程里的终端地址。返回的实体与本地终端在使用上
    /// 没有区别；区别只在生命周期：**它不会因为本进程退出而结束**。
    ///
    /// 调用方负责：
    /// 1. 已经通过 `/attach` 拿到 `channel` 并建立了推送循环；
    /// 2. 把收到的字节喂给 [`Self::handle_remote_data`]；
    /// 3. 断开时不要调 `shutdown`——那不是"关闭终端"，只是"停止观看"。
    ///
    /// `input` / `resize` 是回写通道，由调用方接到守护进程客户端上。
    ///
    /// `resize` 的签名是 `(cols, rows, cell_width, cell_height, scale)`，后三个
    /// 用来回答守护进程侧的 `CSI 16 t` 与 `?2048` 上报——那一侧没有窗口，
    /// 单元格像素只能由这里送过去（见 [`RemoteResizeCallback`]）。
    #[allow(clippy::too_many_arguments)]
    pub fn new_attached(
        cx: &mut App,
        address: String,
        cols: u16,
        rows: u16,
        scrollback_lines: usize,
        input: impl Fn(&[u8]) + Send + Sync + 'static,
        resize: impl Fn(u16, u16, u16, u16, f32) + Send + Sync + 'static,
    ) -> Entity<Self> {
        let (events_tx, events_rx) = unbounded();
        // 挂接式终端没有独立的"驱动事件"来源：断线由调用方直接调用
        // `handle_remote_data` / 事件通知，这条通道留空即可（保持
        // `build_attachable` 的签名统一）。
        let (_driver_tx, driver_rx) = async_channel::bounded::<DriverEvent>(1);
        let listener = ZedListener(events_tx.clone());

        // 初始几何按守护进程给的 cols/rows 与默认单元格尺寸换算。
        //
        // **不能**把 cell_width / line_height 写成 0：`TerminalBounds` 的
        // `num_columns()` / `num_lines()` 是除法，0 会让 `Term::new` 拿到
        // 一个溢出的列数，直接 `capacity overflow` panic。
        let template = TerminalBounds::default();
        let initial = TerminalBounds::new(
            template.line_height,
            template.cell_width,
            Bounds {
                origin: Point::default(),
                size: Size {
                    width: TerminalBounds::extent_for(template.cell_width, cols as usize),
                    height: TerminalBounds::extent_for(template.line_height, rows as usize),
                },
            },
        );
        let term = Arc::new(FairMutex::new(Term::new(
            Self::terminal_config_with_scrollback(scrollback_lines),
            &initial,
            listener.clone(),
        )));

        let terminal = Self::build_attachable(
            cx,
            TerminalType::Attached { address },
            AttachableParts {
                term,
                listener,
                events_rx,
                driver_rx,
                input_handler: input,
                resize_handler: resize,
                scrollback_requested: scrollback_lines,
                russh_handle: None,
            },
        );
        // **`terminal_bounds` 必须与守护进程那份网格一致。**
        //
        // `build_attachable` 把 `terminal_bounds` 留成 `TerminalBounds::default()`
        // （55×18）。这对本地终端无害——首帧 layout 会立刻改正它；但挂接式终端
        // 的尺寸来源是它自己：
        //   1. `TerminalView::remote_attach_grid` 读 `terminal_bounds` 决定向远端
        //      报多少列行；
        //   2. `snapshot` 是"绝对定位 + `?7l`"的字节流，只有行列数与本地 VT
        //      完全一致才能还原成同一屏。
        // 于是首帧布局尚未到达时，55×18 会被当成真实尺寸发给远端：TUI 真的按
        // 55 列重排一次，随后又被改回真实尺寸，两套布局叠在同一屏上——用户看到
        // 的正是"恢复后 TUI 整个糊掉、拖一下窗口才好"。这里按 attach 拿到的
        // 真实网格预置，缺的那一步就补上了。
        terminal.update(cx, |this, _cx| this.terminal_bounds = initial);
        terminal
    }

    fn new_ssh_russh(
        cx: &mut App,
        ssh_config: &SshConnectionConfig,
        remote_cwd: Option<String>,
    ) -> Entity<Self> {
        let (events_tx, events_rx) = unbounded();
        // 有界通道（256 ≈ 8MB 在途上限）：见 DriverListener 文档。
        let (driver_tx, driver_rx) = async_channel::bounded(256);
        let listener = ZedListener(events_tx.clone());
        let driver_listener = DriverListener(driver_tx);

        let default_bounds = TerminalBounds::default();
        let scrollback_requested = settings_scrollback_lines(cx);
        let scrollback_lines =
            scrollback_lines_for_cols(scrollback_requested, default_bounds.num_columns());

        let term = Arc::new(FairMutex::new(Term::new(
            Self::terminal_config_with_scrollback(scrollback_lines),
            &default_bounds,
            listener.clone(),
        )));

        // 优先尝试 russh 原生连接（使用与 Term 初始化的 default_bounds 一致的大小）
        log::info!("SSH: 启动 russh 异步连接...");
        let initial_cols = default_bounds.num_columns() as u32;
        let initial_rows = default_bounds.num_lines() as u32;

        // 创建异步 russh 终端（立即返回，后台连接）
        let russh_term = RusshTerminal::new(
            ssh_config,
            initial_cols,
            initial_rows,
            listener.clone(),
            driver_listener,
            remote_cwd,
        );

        // 创建终端实体（立即返回，不阻塞 GPUI）
        let russh_for_input = russh_term.clone();
        let russh_for_resize = russh_term.clone();
        let russh_for_status = russh_term.clone();
        Self::create_remote_terminal(
            cx,
            ssh_config,
            AttachableParts {
                term: term.clone(),
                listener,
                events_rx,
                driver_rx,
                input_handler: move |data| russh_for_input.write(data),
                resize_handler: move |cols, rows, _cell_width, _cell_height, _scale| {
                    russh_for_resize.resize(cols, rows)
                },
                scrollback_requested,
                russh_handle: Some(russh_for_status),
            },
        )
    }

    fn new_ssh_pty(
        cx: &mut App,
        ssh_config: &SshConnectionConfig,
        remote_cwd: Option<String>,
    ) -> Entity<Self> {
        let (events_tx, events_rx) = unbounded();
        // 系统 ssh 路径原本没有驱动事件（`-R` 由 ssh 进程自己维护），这条通道
        // 现在回报两类「连接期一次性结果」：代理落点与端口转发。容量取 2——
        // 两类各一条，都发生在建连前，满了会 `try_send` 失败丢掉其中一条。
        let (driver_tx, driver_rx) = async_channel::bounded(2);
        let listener = ZedListener(events_tx.clone());
        let default_bounds = TerminalBounds::default();
        let scrollback_requested = settings_scrollback_lines(cx);
        let scrollback_lines =
            scrollback_lines_for_cols(scrollback_requested, default_bounds.num_columns());

        let term = Arc::new(FairMutex::new(Term::new(
            Self::terminal_config_with_scrollback(scrollback_lines),
            &default_bounds,
            listener.clone(),
        )));

        let terminal_listener = listener.clone();
        let (pty_terminal, proxy_outcome) = match SshPtyTerminal::new(
            ssh_config,
            // 构造期没有窗口、拿不到 DPI，先用 1.0；首帧 `resize` 会带上真实
            // 缩放纠正（与 PTY 初始尺寸走同一条路径）。
            default_bounds.window_size(1.0),
            term.clone(),
            listener,
            remote_cwd,
        ) {
            Ok(created) => created,
            Err(err) => {
                log::error!("SSH PTY 初始化失败: {}", err);
                return cx.new(|_cx| Self::create_error_terminal());
            }
        };

        let pty_input = pty_terminal.clone();
        let pty_resize = pty_terminal.clone();

        // 系统 ssh 路径的隧道由 ssh 进程自己维护（`-R` 已在 ssh 参数里），
        // 这里只把「本次带了哪些规则」报到 UI。
        //
        // 共享隧道已覆盖的规则不再计入：那些端口已经被本进程的专职隧道监听着，
        // 再加 `-R` 只会让 ssh 报「端口被占用」（占住的是我们自己），报到 UI
        // 就成了一条自己制造的假警报。
        //
        // 代理落点复用同一条通道：用户点了「使用系统代理连接」而这条路径表达
        // 不了时，必须弹出来而不是静默直连。
        let proxy_notice = match &proxy_outcome {
            crate::ssh::ssh_pty::ProxyCommandOutcome::Unavailable { reason } => {
                Some((format!("无法经系统代理连接：{reason}。本次为直连。"), false))
            }
            crate::ssh::ssh_pty::ProxyCommandOutcome::Applied { proxy } => {
                Some((format!("已随连接请求经系统代理 {proxy} 建立"), true))
            }
            crate::ssh::ssh_pty::ProxyCommandOutcome::NotRequested => None,
        };
        if let Some((message, ok)) = proxy_notice {
            driver_tx
                .try_send(DriverEvent::PortForward { message, ok })
                .ok();
        }
        let pending = crate::ssh::tunnel::rules_for_openssh(ssh_config, &ssh_config.port_forwards);
        if !pending.is_empty() {
            // 这条路径拿不到远端的确认（`-R` 的结果只体现在 ssh 的 stderr 上，
            // 直接落在终端里）。所以只陈述「请求了什么」，不谎称已绑定成功。
            let summary = pending
                .iter()
                .map(|r| r.summary())
                .collect::<Vec<_>>()
                .join("；");
            driver_tx
                .try_send(DriverEvent::PortForward {
                    message: format!(
                        "已随连接请求转发：{summary}（远端端口被占用时 ssh 会在终端里提示）"
                    ),
                    ok: true,
                })
                .ok();
        }
        // 全部由共享隧道覆盖时不报：与 russh 路径一致，纯复用是静默的
        // （每开一个标签弹一次「已就绪」就是噪音）。
        // 未配置：丢掉发送端，driver_rx 立即结束（与改动前行为一致）。
        drop(driver_tx);

        let terminal = Self::create_remote_terminal(
            cx,
            ssh_config,
            AttachableParts {
                term,
                listener: terminal_listener,
                events_rx,
                driver_rx,
                input_handler: move |data| pty_input.write(data),
                resize_handler: move |cols, rows, _cell_width, _cell_height, scale| {
                    let bounds = TerminalBounds::new(
                        default_bounds.line_height,
                        default_bounds.cell_width,
                        Bounds {
                            origin: Point::default(),
                            size: Size {
                                width: px(cols as f32 * default_bounds.cell_width.as_f32()),
                                height: px(rows as f32 * default_bounds.line_height.as_f32()),
                            },
                        },
                    );
                    pty_resize.resize(bounds.window_size(scale));
                },
                scrollback_requested,
                russh_handle: None,
            },
        );
        // 保存一份句柄供 `kill()` 显式 close；输入/尺寸闭包里的克隆仍然
        // 只是借用同一个 sender。
        terminal.update(cx, |terminal, _| {
            terminal.ssh_pty_terminal = Some(pty_terminal);
        });
        terminal
    }

    /// 通用远程终端实体创建（抽取 create_russh_terminal 和 create_ssh_pty_terminal 的公共部分）
    fn create_remote_terminal(
        cx: &mut App,
        ssh_config: &SshConnectionConfig,
        parts: AttachableParts<
            impl Fn(&[u8]) + Send + Sync + 'static,
            impl Fn(u16, u16, u16, u16, f32) + Send + Sync + 'static,
        >,
    ) -> Entity<Self> {
        let terminal_type = TerminalType::Remote {
            host: ssh_config.host.clone(),
            username: ssh_config.username.clone(),
            port: ssh_config.port,
        };
        Self::build_attachable(cx, terminal_type, parts)
    }

    /// 构造一个"字节来自外部"的终端：远程 SSH 与守护进程挂接共用这一条。
    ///
    /// 两者的差别只有 [`TerminalType`]（以及谁在喂字节），其余管线完全一致：
    /// 字节进 `handle_remote_data` → `process_pty_data` → vte，输入走
    /// `remote_input_callback`，尺寸走 `remote_resize_callback`。
    ///
    /// 抽出来的价值：挂接式终端不必复制一遍 200 行的字段初始化——那份
    /// 初始化里有一堆必须成对出现的 `Arc`（kitty 图像、应答队列、脏标记），
    /// 复制粘贴迟早漏一个，表现为"图片渲染不出来"这种很难查的故障。
    fn build_attachable(
        cx: &mut App,
        terminal_type: TerminalType,
        parts: AttachableParts<
            impl Fn(&[u8]) + Send + Sync + 'static,
            impl Fn(u16, u16, u16, u16, f32) + Send + Sync + 'static,
        >,
    ) -> Entity<Self> {
        let AttachableParts {
            term,
            listener,
            events_rx,
            driver_rx,
            input_handler,
            resize_handler,
            scrollback_requested,
            russh_handle,
        } = parts;
        let default_bounds = TerminalBounds::default();

        // 远程路径的字节在 UI 线程解析，因此扫描器/共享状态都在这里建立。
        let images = KittyImages::default();
        let kitty_replies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kitty_images_dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        cx.new(|cx| {
            let term_clone = term.clone();

            let event_loop_task = cx.spawn(async move |this, cx| {
                let mut events_rx = events_rx;
                while let Some(event) = events_rx.next().await {
                    let _ = this.update(cx, |terminal: &mut Self, cx| {
                        terminal.process_event(event, cx);
                    });
                }
            });

            let driver_task = cx.spawn(async move |this, cx| {
                let driver_rx = driver_rx;
                // async_channel::Receiver 为 !Unpin，用其原生 recv()（返回 Err 即通道关闭）
                while let Ok(event) = driver_rx.recv().await {
                    let _ = this.update(cx, |terminal: &mut Self, cx| match event {
                        DriverEvent::RemoteData(data) => terminal.handle_remote_data(&data, cx),
                        DriverEvent::AbnormalDisconnect { reason } => {
                            log::warn!("SSH 连接异常断开: {}", reason);
                            cx.emit(Event::SshAbnormalDisconnect);
                        }
                        DriverEvent::PortForward { message, ok } => {
                            terminal.port_forward_status =
                                Some(PortForwardStatus { message, ok });
                            cx.emit(Event::PortForwardChanged);
                        }
                    });
                }
            });

            Self {
                term: term_clone,
                _listener: listener,
                child_process_id: None,
                #[cfg(unix)]
                shell_process_group_id: None,
                #[cfg(unix)]
                pty_master_fd: None,
                shell_program: None,
                wsl_cwd_token: None,
                remote_shell_ready: false,
                reported_working_directory: None,
                remote_os: None,
                remote_process_name: None,
                port_forward_status: None,
                foreground_agent: None,
                foreground_argv: None,
                agent_session: None,
                agent_interrupt_pending: None,
                agent_last_event: None,
                window_title: None,
                local_sender: None,
                _local_reader: None,
                ssh_pty_terminal: None,
                // 复用上面交给扫描器的那三份共享句柄：扫描器（写）与渲染/
                // 应答路径（读）必须是**同一个** `Arc`，否则 SSH 下图像永远
                // 渲染不出来、应答也发不出去。它们在外层创建，此处克隆
                // （`kitty_scanner` 也在本字面量里用它们，故必须 clone）。
                images: images.clone(),
                kitty_replies: kitty_replies.clone(),
                kitty_images_dirty: kitty_images_dirty.clone(),
                kitty_generation: 0,
                last_kitty_generation: 0,
                kitty_clipboard: Default::default(),
                kitty_dnd: Default::default(),
                kitty_scanner: Some(
                    crate::terminal::kitty::scanner::KittyGraphicsScanner::with_storage_and_geometry(
                        images.storage(),
                        KITTY_IMAGE_LIMIT > 0,
                        Box::new(KittyReplySink {
                            replies: kitty_replies.clone(),
                            changed: kitty_images_dirty.clone(),
                        }),
                        default_bounds.into(),
                    ),
                ),
                last_content: TerminalContent::default(),
                row_hash_scratch: Vec::new(),
                content_generation: 0,
                content_dirty: false,
                last_output_at: None,
                sync_held_since: None,
                sync_hold_task: None,
                snapshot_lock_skips: 0,
                #[cfg(test)]
                incremental_snapshot_count: 0,
                #[cfg(test)]
                snapshot_fallback_count: 0,
                #[cfg(test)]
                snapshot_cells_built: 0,
            #[cfg(test)]
            snapshot_rows_hashed: 0,
                dirty_rows: Vec::new(),
                dirty_row_bounds: Vec::new(),
                _event_loop_task: Some(event_loop_task),
                _driver_task: Some(driver_task),
                pending_resize: None,
                resize_task: None,
                snapshot_retry_task: None,
                resize_primed: false,
                vte_processor: Processor::<StdSyncHandler>::new(),
                input_area_start: None,
                shell_fg_observed: None,
                pending_osc: Vec::new(),
                remote_protocol: crate::terminal::escape_scan::CsiProtocolState::default(),
                local_mode_1016: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                local_mode_2031: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                local_modify_other_keys: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
                is_dark_theme: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                display_scale: 1.0,
                terminal_bounds: default_bounds,
                selection_phase: SelectionPhase::Ended,
                mouse_report_active: false,
                last_mouse_position: None,
                last_reported_mouse_cell: None,
                scroll_px: px(0.0),
                scrollbar_drag_offset: Rc::new(Cell::new(None)),
                last_scroll_time: Cell::new(Instant::now()),
                scrollback_requested,
                terminal_type,
                remote_input_callback: Some(Box::new(input_handler)),
                remote_resize_callback: Some(Box::new(resize_handler)),
                russh_handle,
                focused: true,
                focus_mode_reported: false,
            focus_check_pending: false,
            }
        })
    }

    /// 获取终端类型
    pub fn terminal_type(&self) -> &TerminalType {
        &self.terminal_type
    }

    /// 检查是否是远程终端
    pub fn is_remote(&self) -> bool {
        matches!(self.terminal_type, TerminalType::Remote { .. })
    }

    /// 是否挂在守护进程上（终端不归本进程所有）。
    pub fn is_attached(&self) -> bool {
        matches!(self.terminal_type, TerminalType::Attached { .. })
    }

    /// 守护进程里的终端地址。
    pub fn attached_address(&self) -> Option<&str> {
        match &self.terminal_type {
            TerminalType::Attached { address } if !address.is_empty() => Some(address),
            _ => None,
        }
    }

    /// 后台 attach 成功后，把视图地址从占位状态换成真实的 `machine/tN`。
    ///
    /// 视图必须先于网络连接存在（Herdr 的 pane 模型），所以新建连接时地址
    /// 一开始是空的；同一个终端实体不能在成功后重建，否则首帧、搜索状态和
    /// 面板订阅都会丢。
    pub fn set_attached_address(&mut self, address: String) {
        if let TerminalType::Attached { address: current } = &mut self.terminal_type {
            *current = address;
        }
    }

    /// 把本地 VT 的网格对齐到 attach 回复里的**实际**尺寸。
    ///
    /// # 为什么必须在喂快照之前做
    ///
    /// `attach` 的整屏快照是"绝对定位 + 关闭自动折行"的字节流：每行以
    /// `CSI row;1H` 定位、写满 `cols` 个字符后手动换行。它只有在本地 VT 的
    /// 行列数与生成快照的那份网格**完全一致**时才能还原成同一屏。差一列就会
    /// 多出/截掉一截，差一行就会把底部内容顶掉——表现正是"恢复后 TUI 布局
    /// 乱掉"，而要等下一次 resize 触发整屏重绘才自己好。
    ///
    /// 正常情况下 `Terminal::new_attached` 已按会话尺寸建好网格，这里是兜底：
    /// - 守护进程在 `attach` 时按客户端尺寸 resize，但 resize 是**异步**的，
    ///   它只等 120ms 就生成快照；超过时限时回复里的 `cols`/`rows` 是真实值，
    ///   与客户端请求的尺寸不同；
    /// - 远端重挂时，另一个 viewer 可能已经把终端改成别的尺寸。
    ///
    /// 返回是否真的改了网格（调用方据此决定要不要重绘）。
    pub fn adopt_daemon_grid(&mut self, cols: u16, rows: u16) -> bool {
        if cols == 0 || rows == 0 {
            return false;
        }
        if self.terminal_bounds.num_columns() == cols as usize
            && self.terminal_bounds.num_lines() == rows as usize
        {
            return false;
        }
        let template = self.terminal_bounds;
        let bounds = TerminalBounds::new(
            template.line_height,
            template.cell_width,
            Bounds {
                origin: template.bounds.origin,
                size: Size {
                    width: TerminalBounds::extent_for(template.cell_width, cols as usize),
                    height: TerminalBounds::extent_for(template.line_height, rows as usize),
                },
            },
        );
        self.terminal_bounds = bounds;
        {
            let mut term = self.term.lock();
            // 与 `apply_pending_resize` 同一条理由：宽窗口会把"按行"的历史
            // 线性放大（250 列 × 10k 行 ≈ 60 MB）。必须在 reflow **之前**
            // 按新列数缩历史，否则峰值仍然顶到 60 MB，缩完才降下来。
            let desired = scrollback_lines_for_cols(self.scrollback_requested, cols as usize);
            if term.grid().history_size() > desired {
                term.set_options(Self::terminal_config_with_scrollback(desired));
            }
            term.resize(alacritty_terminal::term::test::TermSize::new(
                cols as usize,
                rows as usize,
            ));
        }
        // 扫描器的几何要跟着走：`CSI 16 t` / in-band size reports 与图像
        // 像素换算都读它，挂在旧行列数上会让远端程序按错误视口算布局。
        self.sync_remote_scanner_geometry();
        // 网格换了，旧的输入区锚点与快照都作废。
        self.input_area_start = None;
        let _ = self.update_last_content(true);
        true
    }

    /// 获取远程连接信息（如果是远程终端）
    pub fn remote_info(&self) -> Option<(&str, &str, u16)> {
        match &self.terminal_type {
            TerminalType::Remote {
                host,
                username,
                port,
            } => Some((host.as_str(), username.as_str(), *port)),
            _ => None,
        }
    }

    /// 判断当前交互上下文是否仍然是 shell 提示符。
    ///
    /// - 本地：看 PTY 的前台进程组是不是 shell；
    /// - 远程 / **挂接式**：看 OSC 133 提示符标记（`remote_shell_ready`）。
    ///   挂接式终端的 PTY 在守护进程里，本进程没有 fd，走本地分支恒为
    ///   `false`——那会让"输入区锚点"和 `/` 内建命令判定在远端面板上失效。
    ///   这些字节同样流经本进程的 VT，标记是可信的。
    pub fn is_shell_in_foreground(&self) -> bool {
        if self.is_remote() || self.is_attached() {
            return self.remote_shell_ready;
        }

        #[cfg(unix)]
        {
            match self.pty_master_fd {
                // SAFETY:`tcgetpgrp` 传入存活的 pty master fd，
                // 失败返回 -1，已判 `>=0`；fd 关闭竞态下仅降级为 false，不扩散。
                Some(fd) => match unsafe { libc::tcgetpgrp(fd) } {
                    pgid if pgid >= 0 => self.shell_process_group_id == Some(pgid),
                    _ => false,
                },
                None => false,
            }
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    pub fn window_title(&self) -> Option<&str> {
        self.window_title.as_deref()
    }

    pub fn shell_name(&self) -> Option<&str> {
        self.shell_program
            .as_deref()
            .and_then(|p| std::path::Path::new(p).file_name())
            .and_then(|n| n.to_str())
    }

    /// 获取远程前台进程名。
    ///
    /// 两个写入源，都是"事件/快照驱动"的权威结论：
    /// - **运行期**：远程 shell 的 preexec hook 通过 `OSC 1337;Proc=` 上报
    ///   （`try_handle_osc_sequence`），能跟上"刚敲下 vim"这种边沿；
    /// - **attach 后**：持有 PTY 的守护进程每 500ms 实测一次并经
    ///   `Kind::Meta` 推来快照（[`Self::apply_daemon_meta`]）。GUI 重开时
    ///   OSC 历史不会重放，只能靠它——否则标签会丢掉"正在跑什么"。
    ///
    /// `None` = 前台就是 shell（或还没有任何一方报过）。
    pub fn remote_process_name(&self) -> Option<&str> {
        self.remote_process_name.as_deref()
    }

    /// 前台 CLI agent 的身份（进程检测或 hook 声明）。
    ///
    /// `None` 表示前台不是 agent——包括"shell 回到了前台"和"检测认不出来"。
    /// 注意 `Some` 不代表它在忙：回合状态在 [`Self::agent_session`]。
    pub fn foreground_agent(&self) -> Option<CLIAgent> {
        self.foreground_agent
    }

    /// 前台进程的 argv（末次探测结果）。`None` = 前台是 shell，或还没探过。
    pub fn foreground_argv(&self) -> Option<&[String]> {
        self.foreground_argv.as_deref()
    }

    /// agent 的回合状态。`None` = 没有 agent 在前台，或没装 hook 所以没有状态来源。
    pub fn agent_session(&self) -> Option<&AgentSessionState> {
        self.agent_session.as_ref()
    }

    /// 当前 TTY 前台进程的名称（本地与挂接式终端都支持）。
    ///
    /// 返回 `None` 表示「前台就是 shell 自己」或「拿不到结论」，调用方据此
    /// 回落到 [`Self::shell_name`]。
    ///
    /// # 为什么有两套数据源
    ///
    /// | 终端类型 | 有没有 master fd | 来源 |
    /// | --- | --- | --- |
    /// | 本地 PTY | 有 | `tcgetpgrp` 实时查（能跟上「刚敲下 vim」） |
    /// | 挂接式 | **没有**（PTY 在守护进程里） | 守护进程推来的 [`Self::foreground_argv`] 快照 |
    ///
    /// 挂接式终端没有 fd 就没有「前台进程组」这个概念，`tcgetpgrp` 无从
    /// 谈起——过去这里直接 `?` 掉 fd 返回 `None`，于是重启后所有标签一律
    /// 显示 `bash`，哪怕前台正在跑 opencode。结论只能由持有 PTY 的守护进程
    /// 探、再经 `Kind::Meta` 推过来（见 [`Self::apply_daemon_meta`]）。
    ///
    /// # 不 fork
    ///
    /// 两处都走 [`crate::terminal::foreground_argv`]（macOS 走
    /// `KERN_PROCARGS2`，Linux 读 `/proc`），**不起 `/bin/ps`**。这条路径在
    /// 标签渲染里，macOS 上 fork 一次是几毫秒到几十毫秒，滚动时每帧都调
    /// 就是肉眼可见的掉帧。
    pub fn foreground_process_name(&self) -> Option<String> {
        if self.is_remote() {
            return None;
        }

        #[cfg(unix)]
        if let Some(fd) = self.pty_master_fd {
            // SAFETY:`tcgetpgrp` 只读查询，失败（`<0`）就退回快照。
            let pgid = unsafe { libc::tcgetpgrp(fd) };
            if pgid > 0 {
                // 前台进程组就是 shell 自己：没有前台应用，这是结论。
                if self.shell_process_group_id == Some(pgid) {
                    return None;
                }
                if let Some(argv) = crate::terminal::foreground_argv::foreground_argv(pgid as u32)
                    && let Some(name) = argv.first()
                {
                    return Some(program_display_name(name));
                }
            }
        }

        // 没有 fd（挂接式终端）：快照就是唯一来源。`None` 表示守护进程报的
        // 是「前台就是 shell」，与本地那条 `Some(pgid)` 分支同一个语义。
        self.foreground_argv
            .as_deref()
            .and_then(|argv| argv.first())
            .map(|name| program_display_name(name))
    }

    pub fn reported_working_directory(&self) -> Option<&str> {
        self.reported_working_directory.as_deref()
    }

    /// 本会话注入发行版的 cwd 标记（仅 WSL 标签页；见 [`Self::wsl_cwd_token`]）。
    ///
    /// 没有它就进 `/proc` 认不出哪个进程是这个标签页的 shell，也就问不到它
    /// `cd` 之后的实时目录。
    pub fn wsl_cwd_token(&self) -> Option<&str> {
        self.wsl_cwd_token.as_deref()
    }

    /// 检查 SSH 连接是否已就绪（russh 已连接）
    pub fn is_ssh_connected(&self) -> bool {
        self.russh_handle.as_ref().is_some_and(|h| h.is_ready())
    }

    /// 检查 SSH 连接是否已失败
    pub fn is_ssh_failed(&self) -> bool {
        self.russh_handle.as_ref().is_some_and(|h| h.is_failed())
    }

    /// 获取 SSH 连接错误信息（如果连接失败）
    pub fn ssh_error_message(&self) -> Option<String> {
        self.russh_handle.as_ref()?.error_message()
    }

    /// 端口转发的建立结果（未配置或尚未回报时为 `None`）。
    pub fn port_forward_status(&self) -> Option<&PortForwardStatus> {
        self.port_forward_status.as_ref()
    }

    /// 按索引解析主题色（用于颜色查询应答的回退）。
    ///
    /// 索引含义与 `Term.colors` 一致：0..=15 基础色，16..=255 色立方 / 灰阶，
    /// 256..=268 命名扩展色（前景 / 背景 / 光标 / 暗 / 亮前景）。
    /// 越界索引返回黑色（与旧行为一致，防御异常应用）。
    fn theme_color_for_index(
        theme: &crate::theme::TerminalTheme,
        index: usize,
    ) -> alacritty_terminal::vte::ansi::Rgb {
        use alacritty_terminal::vte::ansi::NamedColor;
        // vte 未提供 usize -> NamedColor 的转换；按枚举判别值手工映射。
        // 判别值序列：0..=15 基础色，256 前景，257 背景，258 光标，
        // 259..=266 暗色，267 亮前景，268 暗前景。
        const NAMED_ORDER: [NamedColor; 13] = [
            NamedColor::Foreground,
            NamedColor::Background,
            NamedColor::Cursor,
            NamedColor::DimBlack,
            NamedColor::DimRed,
            NamedColor::DimGreen,
            NamedColor::DimYellow,
            NamedColor::DimBlue,
            NamedColor::DimMagenta,
            NamedColor::DimCyan,
            NamedColor::DimWhite,
            NamedColor::BrightForeground,
            NamedColor::DimForeground,
        ];
        let hsla = if index <= 255 {
            theme.indexed_color(index as u8)
        } else {
            let named = NAMED_ORDER
                .get(index - 256)
                .copied()
                .unwrap_or(NamedColor::Foreground);
            theme.named_color(named)
        };
        crate::terminal::mappings::colors::hsla_to_rgb888(hsla)
    }

    /// 把当前主题色灌入 alacritty `Term.colors`（初始化与主题切换时调用）。
    ///
    /// 这是「颜色查询 / 改色闭环」的基座：
    /// - OSC 10/11/12/4 的查询应答读 `Term.colors`，灌入后返回主题色而非黑色；
    /// - 应用改色（OSC 4/10/11/12 SET）写入 `Term.colors`，渲染层通过
    ///   [`TerminalContent::palette`] 快照读到并立即生效；
    /// - 重置（OSC 104/110/111）把槽位清空，渲染回退主题色
    ///   （正是重置语义：回到终端默认色）。
    ///
    /// `set_color` 对非光标槽位自动标记全量 damage；光标色变化由末尾的
    /// 强制刷新兑付。
    pub fn apply_theme_colors(&mut self, theme: &crate::theme::TerminalTheme) {
        let is_dark = theme.background.l < 0.5;
        let was_dark = self
            .is_dark_theme
            .swap(is_dark, std::sync::atomic::Ordering::Relaxed);
        let overrides = crate::terminal::mappings::colors::theme_color_overrides(theme);
        {
            let mut term = self.term.lock();
            for (index, rgb) in overrides {
                // vte Handler trait：写入 Term.colors 并标记 damage。
                term.set_color(index, rgb);
            }
        }
        // DECSET ?2031 启用时，暗/亮色切换主动向应用推送 `CSI ? 997 ; 1/2 n`。
        if was_dark != is_dark && self.mode_2031_active() {
            let report = crate::terminal::escape_scan::encode_color_scheme_report(is_dark);
            self.write_raw(report);
        }
        // 光标槽位不自动 damage，这里强制刷新一次内容快照，
        // 保证 palette 立刻反映新主题。
        // 注意：`force_full_damage` 只是「拿不到锁时也退回公平锁」，首选仍是
        // 非阻塞的 `try_lock_unfair`，所以本调用**仍可能返回 false**（快照跳过
        // 本帧）。这不影响正确性：主题色已写进 `Term.colors`，下一帧快照自然
        // 会带上；调用方也无需重试。
        let _ = self.update_last_content(true);
    }

    /// 更新终端焦点状态。
    ///
    /// 应用通过 DECSET `?1004h` 开启焦点上报后，聚焦变化会向 PTY 发送
    /// `CSI I` / `CSI O`，让 vim/helix 等 TUI 在失焦时正确暂停或刷新。
    /// 模式关闭或远端通道不可用时只更新内部标志，不产生任何输出。
    pub fn set_focused(&mut self, focused: bool) {
        if self.focused == focused {
            return;
        }
        self.focused = focused;
        self.report_focus_state();
    }

    /// 若应用已开启焦点上报，按当前聚焦状态发送一次 `CSI I` / `CSI O`。
    ///
    /// 用最后一次快照里的 mode，而不是再取一次 `term.lock()`：焦点切换
    /// 可能发生在读线程持 lease 期间，这里排队等锁会把整个 UI 卡住。
    fn report_focus_state(&mut self) {
        if self.last_content.mode.contains(TermMode::FOCUS_IN_OUT) {
            // write_raw：应用应答通道不应维护输入区锚点。
            let bytes: &[u8] = if self.focused { b"\x1b[I" } else { b"\x1b[O" };
            self.write_raw(bytes);
        }
    }

    /// 判断关闭该终端是否需要用户确认：是否有非 shell 的前台进程仍在运行。
    ///
    /// - 本地（unix）：子进程存活且 TTY 前台进程组不是 shell → 有 TUI/长任务
    ///   在跑，关闭会杀掉它；shell 在提示符时直接关，不阻塞。
    /// - 远程（旧 SSH）：SSH 仍连接且远端不在 shell 提示符（OSC 133 标记位）。
    /// - **挂接式（远端 core / 守护进程）**：PTY 不在本进程，既没有 master fd
    ///   也没有子进程 pid，前两条判据都不成立。这里改用 `foreground_argv`
    ///   （守护进程 `Kind::Meta` 每 500ms 实测）与 `remote_process_name`
    ///   （壳集成 `OSC 1337;Proc=` 事件）。注意壳集成回到提示符时会主动上报
    ///   **shell 自身的名字**（`Proc=zsh`），那表示「前台是 shell」而非有程序
    ///   在跑——判定时必须把 shell 名排除，否则空闲终端关闭也会误弹确认框。
    /// - Windows：暂无前台进程组检测手段，不阻塞（后续可补 Job Object）。
    pub fn needs_close_confirmation(&self) -> bool {
        if self.is_remote() {
            self.is_ssh_connected() && !self.is_shell_in_foreground()
        } else if self.is_attached() {
            self.attached_has_foreground_program()
        } else {
            #[cfg(unix)]
            {
                self.pty_master_fd.is_some()
                    && self.shell_process_group_id.is_some()
                    && self.local_child_alive()
                    && !self.is_shell_in_foreground()
            }
            #[cfg(not(unix))]
            {
                false
            }
        }
    }

    /// 挂接式终端的前台是否有程序（由守护进程的 `Kind::Meta` / 壳集成得出）。
    ///
    /// 三个信号按优先级判断：
    /// 1. `remote_process_name` 等于 shell 自己的名字 → 明确是「回到 shell」，
    ///    直接返回 false（壳集成 `OSC 1337;Proc=zsh` 的语义，也是本地持久
    ///    终端空闲时关闭误弹确认框的根因；同时能立刻压掉尚未刷新的旧 argv）；
    /// 2. `foreground_argv` 非空 → 守护进程实测到前台程序；
    /// 3. `remote_process_name` 非空（非 shell 名）→ 壳集成上报的前台程序。
    ///
    /// `None` 表示"前台就是 shell"或"守护进程还没报"——两种都按"没有需要
    /// 保护的程序"处理，避免刚 attach 就弹确认框。
    fn attached_has_foreground_program(&self) -> bool {
        let is_shell_name = |name: &str| self.shell_name().is_some_and(|shell| shell == name);

        if let Some(name) = self.remote_process_name.as_deref()
            && !name.is_empty()
            && is_shell_name(name)
        {
            return false;
        }

        if self
            .foreground_argv
            .as_ref()
            .and_then(|argv| argv.first())
            .is_some_and(|name| !name.is_empty() && !is_shell_name(name))
        {
            return true;
        }

        self.remote_process_name
            .as_deref()
            .is_some_and(|name| !name.is_empty() && !is_shell_name(name))
    }

    /// 终端承载的进程是否仍在运行。
    ///
    /// - 本地：看 PTY 子进程是否还活着；
    /// - 远程（旧 SSH）：看 SSH 通道是否还连着；
    /// - 挂接式：PTY 不在本进程，没有 pid 可探。连接还在就保守地当成"还活着"
    ///   （终端由守护进程托管，本进程无从确认它是否已退出；真正的退出由守护
    ///   进程推 `Kind::Close` 通知）。判成 `false` 会让用户刚关掉的远端标签
    ///   进不了 undo 栈，`cmd-shift-t` 恢复不出来。
    /// - Windows：无进程存活探测手段，退化为 true（保守视为「可能还活着」）。
    ///
    /// 用于区分「用户主动关闭一个还在跑的终端」与「shell 已正常 exit 退出」——
    /// 后者不该进 undo 关闭栈，否则 `cmd-shift-t` 会恢复出一个死终端。
    pub fn process_alive(&self) -> bool {
        if self.is_remote() {
            self.is_ssh_connected()
        } else if self.is_attached() {
            // 没有本地 pid；由守护进程负责生命周期，这里保守返回 true。
            true
        } else {
            #[cfg(unix)]
            {
                self.local_child_alive()
            }
            #[cfg(not(unix))]
            {
                true
            }
        }
    }

    /// 本地 PTY 子进程是否仍存活（`kill(pid, 0)` 探测，不发送信号）。
    #[cfg(unix)]
    fn local_child_alive(&self) -> bool {
        match self.child_process_id {
            Some(pid) => {
                // SAFETY:`kill(pid, 0)` 仅做存在性探测，信号量为 0
                // 不产生任何实际信号；pid 为创建时捕获的有效子进程 pid。
                unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
            }
            None => false,
        }
    }

    /// 检查解析器是否停在同步更新里；卡住就起定时器，到点强制解冻。
    ///
    /// # 为什么 vte 自己不会解冻
    ///
    /// vte 的 `Processor` 在 `?2026h` 之后走 `advance_sync`：**不解析**，只把
    /// 字节追加进 `sync_state.buffer`。它有一个 `Timeout` trait，但
    /// `StdSyncHandler::pending_timeout()` 判的是"超时是否被**设置**"而
    /// 不是"是否已到期"——`set_timeout` 之后它恒为 true，**永远不会自己
    /// 结束**。唯一的内建出口是缓冲涨到 2 MiB（`SYNC_BUFFER_SIZE`）被动溢出。
    ///
    /// 所以必须由我们在时间维度上兜底。取 [`MAX_SYNC_HOLD`] = 1s：
    /// - 正常 TUI 一帧是毫秒级，1s 足够宽松，不会打断任何合法帧；
    /// - 真卡住时用户最多等 1 秒，而不是永久。
    fn watch_sync_hold(&mut self, cx: &mut Context<Self>) {
        let stuck = self.vte_processor.sync_bytes_count() > 0;
        if !stuck {
            self.sync_held_since = None;
            self.sync_hold_task = None;
            return;
        }
        let since = *self.sync_held_since.get_or_insert_with(Instant::now);
        let elapsed = since.elapsed();
        if elapsed >= MAX_SYNC_HOLD {
            self.release_stuck_sync(cx);
            return;
        }
        // 已有一个在途计时器就不重复起。
        if self.sync_hold_task.is_some() {
            return;
        }
        let wait = MAX_SYNC_HOLD.saturating_sub(elapsed);
        self.sync_hold_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                this.sync_hold_task = None;
                // 到点了再确认一次：期间可能已经正常收到 `?2026l`。
                if this.vte_processor.sync_bytes_count() > 0 {
                    this.release_stuck_sync(cx);
                }
            });
        }));
    }

    /// 强制结束卡住的同步更新并重绘。
    ///
    /// `stop_sync` 会把 sync 缓冲里的字节真正解析掉（它们本来就是程序画出来
    /// 的内容，只是被 `?2026h` 拦住了），然后我们标记内容脏，让下一帧把
    /// 画面画出来。
    fn release_stuck_sync(&mut self, cx: &mut Context<Self>) {
        let pending = self.vte_processor.sync_bytes_count();
        if pending == 0 {
            self.sync_held_since = None;
            return;
        }
        log::warn!(
            "终端停在同步更新（?2026h）里已超过 {MAX_SYNC_HOLD:?}，强制解冻（{pending} 字节待解析）"
        );
        {
            let mut term = self.term.lock();
            self.vte_processor.stop_sync(&mut *term);
        }
        self.sync_held_since = None;
        self.sync_hold_task = None;
        self.note_output();
        cx.emit(Event::Wakeup);
    }

}

/// 粘贴内容清洗，防止"复制网页上的恶意文本 → 粘贴即执行"类攻击。
///
/// - 非 bracketed 模式：剪贴板内容会被 shell/编辑器当成键盘输入处理，
///   ESC 与控制字符可注入转义序列、Ctrl-C 等，因此除 `\n` `\t` 外的
///   C0/C1/DEL 全部剔除，并把 CR 归一为 LF（避免多行文本被逐行立即执行）。
/// - bracketed 模式：应用已知这是粘贴内容，保留其余控制字符；
///   但仍要剔除粘贴定界符 `ESC[200~` / `ESC[201~`，否则内容里的
///   `ESC[201~` 会提前结束粘贴模式，后续文本重新变回键盘输入被执行。
pub fn sanitize_pasted_text(text: &str, bracketed: bool) -> String {
    if bracketed {
        // 只剔除定界符序列，其余内容原样保留
        return text.replace("\u{1b}[200~", "").replace("\u{1b}[201~", "");
    }

    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            // CRLF 只保留一个 LF，否则每行之间会多出一个空行
            '\r' if chars.peek() == Some(&'\n') => {}
            '\r' => out.push('\n'),
            '\n' | '\t' => out.push(ch),
            // C0 控制字符（含 ESC）与 DEL 全部丢弃
            c if c < ' ' || c == '\u{7f}' => {}
            // C1 控制字符丢弃
            c if ('\u{80}'..='\u{9f}').contains(&c) => {}
            c => out.push(c),
        }
    }
    out
}

impl EventEmitter<Event> for Terminal {}

impl Drop for Terminal {
    fn drop(&mut self) {
        // 挂接式终端：**什么都不做**。
        //
        // 这是整个持久化功能的关键一环。退出应用时每个视图都会被 drop：
        // 若在这里调用 `kill`（而 `kill` 会通知守护进程结束程序），
        // 那"关掉 deepterm 终端不死"就永远不可能成立——用户每次退出都在
        // 杀掉自己的所有终端。
        //
        // 视图销毁只是"不再观看"，守护进程里的程序该继续跑。
        if self.is_attached() {
            log::debug!(
                "挂接式终端随视图销毁，程序留在守护进程里: {:?}",
                self.attached_address()
            );
            return;
        }

        // 进程内终端：丢弃时必须显式回收资源。
        // - 本地 PTY：仅 drop `local_sender` 只关闭通道，读线程还阻塞在
        //   `Poller::wait` 上；必须显式发 `Shutdown` 让它退出并释放 `Pty`
        //   （触发 SIGHUP / `ClosePseudoConsole`，回收 shell 子进程）。
        // - russh 远程：连接任务仅在收到 `InputMsg::Close`（或发送端断开）时退出，
        //   仅 drop `RusshTerminal` 无法终止连接，必须显式 `close()`。
        // - PTY 模式远程：显式 `close()`，否则事件循环在 sender 断开时 panic。
        self.kill();
    }
}

/// 在快照中搜索 `needle`（大小写折叠），返回所有命中的行内区间。
///
/// 纯CPU、无锁、可在后台线程执行。坐标规则与 grid 一致：屏幕顶行 = Line(0)，
/// scrollback 为负；`end` 列为开区间（下一字符列号或尾字符列+占宽）。
/// 每行内重叠命中只取首个（不重复计数同一子串）。
pub fn search_matches_in_snapshot(snapshot: &SearchSnapshot, needle: &str) -> Vec<SearchMatch> {
    let needle = needle.trim();
    if needle.is_empty() {
        return Vec::new();
    }
    // 大小写折叠：每个字符取首个小写字母。
    // （对多字符折叠的个别 Unicode 情形不完美，可接受。）
    let needle_folded: Vec<char> = fold_chars(needle.chars());
    let window = needle_folded.len();
    if window == 0 {
        return Vec::new();
    }

    let mut out = Vec::new();
    for (row_index, line) in snapshot.lines.iter().enumerate() {
        // 大小写折叠是逐字符 1:1 映射，折叠后长度与原文一致，直接比窗口即可。
        let folded = fold_chars(line.text.chars());
        if folded.len() < window {
            continue;
        }

        let grid_line = Line(snapshot.topmost_line + row_index as i32);
        let mut start = 0usize;
        while start + window <= folded.len() {
            if folded[start..start + window] == needle_folded[..] {
                let start_col = line.col_at(start);
                // 结束列：优先用下一个字符的列号（稀疏行会自然跨过空档），
                // 行尾则用命中尾字符的列 + 占宽。
                let last = start + window - 1;
                let end_col = if last + 1 < folded.len() {
                    line.col_at(last + 1)
                } else {
                    line.col_at(last) + line.width_at(last)
                };
                out.push(SearchMatch {
                    start: AlacPoint::new(grid_line, Column(start_col)),
                    end: AlacPoint::new(grid_line, Column(end_col)),
                });
                // 重叠匹配跳过，避免同一位置重复命中。
                start += window;
            } else {
                start += 1;
            }
        }
    }
    out
}

/// 逐字符大小写折叠（取首个小写字母）。
#[inline]
fn fold_chars(iter: impl Iterator<Item = char>) -> Vec<char> {
    iter.map(|c| c.to_lowercase().next().unwrap_or(c)).collect()
}

/// 在 grid 中搜索 `needle`（大小写折叠），返回所有命中的行内区间。
///
/// 供测试与同步路径使用；UI 路径请用 [`grid_search_snapshot`] +
/// [`search_matches_in_snapshot`] 以避开主线程的全量扫描。
pub fn search_matches_in_grid<T: EventListener>(term: &Term<T>, needle: &str) -> Vec<SearchMatch> {
    let snapshot = grid_search_snapshot(term);
    search_matches_in_snapshot(&snapshot, needle)
}

/// 计算「使 grid 行 `line` 居中显示」所需的 display_offset。
///
/// 纯函数（供 [`Terminal::scroll_line_to_center`] 与测试复用）：
/// 屏幕行索引 = line.0 + display_offset，居中即让该索引落在 rows/2。
/// 结果 clamp 到 [0, history]，0 = 正常视图、history = 滚到最底 scrollback。
pub fn scroll_offset_to_center(viewport_rows: usize, history_size: usize, line: Line) -> usize {
    if viewport_rows == 0 {
        return 0;
    }
    let target = (viewport_rows / 2) as i32 - line.0;
    target.clamp(0, history_size as i32) as usize
}


mod input_and_mouse;
mod protocol_and_osc;
mod snapshot;
#[cfg(test)]
mod tests;
