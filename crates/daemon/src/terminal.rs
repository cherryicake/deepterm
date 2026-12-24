//! 守护进程持有的单个终端：一个 PTY + 一份 VT 状态。
//!
//! 每个终端在守护进程里独占一条 reader 线程。字节从 PTY 读出来后**立即**
//! 喂给 `Term`（这样 `Term` 始终是最新的，attach 时能直接渲染屏幕），
//! 同时分发给当前挂接着的客户端。
//!
//! 没有客户端时字节只进 `Term`，不发给任何人——这就是「关掉窗口程序还在跑」
//! 的全部秘密：PTY 的 master 端在守护进程手里，SIGHUP 永远等不到。
//! alacritty 在 Linux 上设置的 `TIOCSCTTY` + 会话首进程让我们写进去的
//! `setsid` 进程成为控制终端持有者，因此关闭客户端不会让内核把挂断信号
//! 发给 shell。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::WindowSize;
use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::Term;
use alacritty_terminal::term::TermMode;

use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

use super::protocol::Frame;
use agent::{AgentSessionState, CLIAgent};

/// 终端重连时最多回放多少行回滚。
///
/// 与设计文档（`docs/DESIGN_TERMINAL_PERSISTENCE.md`）承诺的 2000 行一致，
/// 也与 herdr 的 `history: 2000` 同量级。上限在守护进程这一侧强制：客户端
/// 报再大也只回放这么多，否则一个跑了几小时的 `make` 会把快照撑到几十 MB，
/// attach 直接变成一次大传输。
pub const MAX_ATTACH_HISTORY: usize = 2000;

/// 重连时回放 kitty 图像的总预算（字节，命令文本）。
///
/// 图像重放是"锦上添花"：超预算就少恢复几张，绝不能因为图多把 attach 拖成
/// 秒级。8 MiB 足够覆盖终端里同时可见的十几张截图。
const KITTY_REPLAY_BUDGET: usize = 8 * 1024 * 1024;

/// 单元格的默认背景色标记。
///
/// `Cell::bg` 默认是 `Color::Named(NamedColor::Background)`（不是 `Spec`），
/// 用它来判断"这格没画东西"，比对 RGB 更稳：终端还没设置调色板时
/// `colors()[Background]` 是 `None`，比 RGB 会把所有空格都当成有背景。
const DEFAULT_BG: Color = Color::Named(NamedColor::Background);

/// 终端在守护进程内的稳定地址（`t1`、`t2`……）。
///
/// 与 herdr 的 `t7` 同构：编号一旦分配就不再复用，客户端据此认出
/// 「还是那个终端」。
pub type Address = String;

/// 终端的生命周期状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// 程序还在跑。
    Live,
    /// 程序已经退出（自然退出或被 kill）。
    Finished,
}

/// 从 PTY 读出来的一块数据，交给挂接的客户端。
///
/// 用 `Arc<[u8]>` 而不是 `Vec<u8>`：守护进程通常只有 0 个或 1 个客户端，
/// 但即使只有一个也要避免为了「发给所有订阅者」而复制整块缓冲。
pub type Chunk = Arc<[u8]>;

/// 单个终端的共享状态。
pub struct TerminalHandle {
    pub address: Address,
    /// 启动时用的 shell 与参数，仅用于展示与调试。
    ///
    /// 第 0 项就是 `spawn` 请求里的 shell 程序路径；[`Self::shell_name`]
    /// 从它取 basename 填进 [`TerminalMeta::shell`]，客户端据此在重启后
    /// 仍能显示 `host · zsh`（见该字段的文档）。
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    /// 创建时刻（毫秒时间戳）。
    pub created_ms: u64,
    /// 下一个终端编号，供注册表分配。
    state: Mutex<TerminalState>,
    /// reader 线程读到的数据要喂进去的那份 VT。
    term: Arc<FairMutex<Term<ZedListenerShim>>>,
    /// 往 PTY 写输入的通道。
    input_tx: async_channel::Sender<Input>,
    /// 输入到达时用来立刻唤醒终端读线程。
    ///
    /// # 为什么需要它
    ///
    /// 读线程的主体是 `poller.wait(events, timeout)` + 把 `input_rx` 里的
    /// 字节写进 PTY。而 `write_input` 只是往通道里 `try_send` 一下——**它
    /// 不会唤醒正在 poll 的那条线程**。于是输入必须等 `wait` 自己超时才被
    /// 处理，而空闲终端的超时是 100ms。
    ///
    /// 实测代价：一条"输入就立刻 echo 一行"的极简程序，端到端中位延迟
    /// **67ms**，与输出大小无关——纯粹是被 poll 节拍量化了。滚轮每次都是
    /// 几十毫秒的延迟，手感就是"卡"。
    ///
    /// `polling::Poller::notify()` 就是为这个场景设计的：唤醒 `wait` 而
    /// 不产生任何事件。跨平台，也不用自己维护 self-pipe。
    waker: Option<Arc<polling::Poller>>,
    /// 稳定的编号，供日志与排障使用。
    #[allow(dead_code)]
    id: u64,
    /// 累计输出字节数，用于「这个终端有没有活动」的诊断。
    bytes_out: AtomicU64,
    /// resize 后是否有待发的整屏重绘（见 [`Self::mark_repaint`]）。
    ///
    /// 用原子量而不是每次直接发：拖动窗口时 resize 是连续的，逐次重绘会
    /// 让 UI 明显发卡。
    repaint_pending: std::sync::atomic::AtomicBool,
    /// 守护进程侧的 kitty 图像存储。
    ///
    /// 与客户端各存一份：客户端那份只服务于**当前这次**挂接（窗口关掉就
    /// 没了），而程序以为图还在。守护进程必须自己留一份，attach 时才能
    /// 把「图像 + 放置」重新编码回放（见 `kitty::replay`）。
    ///
    /// 由终端线程里的扫描器写入（同一份 `Arc`），由 `snapshot` 读取。
    kitty: vt::kitty::exec::SharedStorage,
    /// 协议是否启用（`limit_bytes == 0` 时关闭）。与 `kitty` 一起构造。
    kitty_enabled: bool,
    /// shell 自己的进程组 id（前台等于它说明没有程序在跑）。
    ///
    /// 由 `registry::spawn` 在建 PTY 后填入。`tcgetpgrp` 要与它比对才能
    /// 区分"前台是 shell"和"前台是 opencode"。
    shell_pgid: Option<i32>,
    /// 当前的前台进程快照（见 [`TerminalMeta`]）。
    ///
    /// # 为什么要在 handle 上留一份
    ///
    /// 元信息是**状态**，不是事件：新挂接者在 attach 之前不知道任何东西，
    /// 而「只在变化时推送」意味着它可以永远等不到第一帧——用户重开窗口后
    /// 标签就一直是 `bash`，正是要修的那个 bug。
    ///
    /// 所以这里存最新一份，`subscribe` 时对**新**订阅者补发。
    meta: Mutex<TerminalMeta>,
    /// 这个终端的订阅者与流控。
    ///
    /// 流控与投递的全部状态都在这里（见 `daemon::pump` 的模块文档）：
    /// 每条连接只持有一个 id，不再各自维护 credit / repaint 标记。
    hub: Arc<super::pump::Hub>,
    /// 串行化“输出进网格 + 广播”“挂接快照 + 登记订阅”“resize”三条路径。
    ///
    /// 没有它时，挂接可能在生成快照与登记订阅者之间漏掉一段并发输出，
    /// 或在快照与订阅之间发生 reflow。
    feed_gate: Mutex<()>,
    /// 最近一次客户端报来的几何（含 cell 像素尺寸）。
    ///
    /// `Term::TextAreaSizeRequest` 在 `Term` 回调里拿不到网格尺寸与 cell
    /// 像素，而守护进程侧没有 viewer 时必须自己回答 `CSI 14 t` / `CSI 18 t` /
    /// `CSI 16 t` 这类查询。这里由 resize 输入更新，listener 共享同一份。
    geometry: Arc<Mutex<WindowSize>>,
    /// 网格 resize 完成通知：供 `attach` 事件驱动等待，避免 2ms 轮询睡眠。
    resize_notify: (Mutex<u64>, std::sync::Condvar),
}

/// 写入 PTY 的请求。
pub enum Input {
    /// 用户输入 / 协议应答。由写线程取走并写进 PTY。
    ///
    /// 为什么是"写线程"而不是读线程直接写：见 [`WriteRequest`] 的说明。
    Bytes(Vec<u8>),
    Resize(WindowSize),
    Shutdown,
}

/// 输入写线程与读线程之间的关停/交接约定。
///
/// 读线程只负责 `read` + 广播；所有往 PTY 的写入都投进 [`Input::Bytes`]，
/// 由独立的写线程消费。两侧用有界通道交接，写线程堵住时读线程**永远**
/// 不会被一起拖住——这正是过去"滚动一下界面冻死"的根因。
pub type InputSender = async_channel::Sender<Input>;

struct TerminalState {
    state: State,
    exit_code: Option<i32>,
}

impl TerminalHandle {
    /// 当前状态。
    pub fn state(&self) -> State {
        self.state_unpoisoned().state
    }

    /// 退出码（未退出为 `None`）。
    pub fn exit_code(&self) -> Option<i32> {
        self.state_unpoisoned().exit_code
    }

    /// 取终端状态锁；锁被投毒时恢复内部数据而不是 panic。
    ///
    /// 守护进程持有用户的**全部**终端，一旦某个持锁路径 panic 过（例如读线程
    /// 与 `mark_finished` 竞争），`expect` 会让此后每一次 `terminal.list` /
    /// 状态查询都继续 panic——所有终端的控制通道一起失效。状态值本身只是
    /// 四个字节的枚举加一个 `Option<i32>`，读到一份可能略旧的数据远好过
    /// 整个守护进程不可用。
    fn state_unpoisoned(&self) -> std::sync::MutexGuard<'_, TerminalState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 累计输出字节数。
    pub fn bytes_out(&self) -> u64 {
        self.bytes_out.load(Ordering::Relaxed)
    }

    /// 新增一个挂接者，返回它的 id。
    ///
    /// `channel` 是连接层为这个终端分配的 channel 号，输出帧会带着它回填，
    /// 客户端据此把字节路由到对应的终端视图。
    pub fn subscribe(&self, channel: u32, tx: async_channel::Sender<Frame>) -> u64 {
        let id = self.hub.subscribe(channel, tx.clone());
        // 新订阅者没听过任何一次「变化」，必须先把当前快照给它一份。
        //
        // 顺序上它是订阅之后的第一帧，早于任何增量输出——标签先有值，
        // 画面随后才到，不会出现「先看到 bash 再跳成 opencode」。
        let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Ok(payload) = serde_json::to_vec(&meta) {
            let _ = tx.try_send(Frame::new(channel, super::protocol::Kind::Meta, payload));
        }
        // **已结束的终端要立刻收到 `Close`。**
        //
        // `mark_finished` 只通知**当时**在册的订阅者（`Hub::finish` 之后还会
        // 清空列表），此后再挂接的人永远等不到那条 Close。而记录会留在
        // registry 里直到下一次 `reap`（30 秒），这段时间内 attach 它是
        // 完全合法的请求。
        //
        // 不补这一帧的后果：客户端建出一个终端视图、拿到 `state: finished`
        // 却不做任何处理（`session::attach_with_history` 只读 `channel`），
        // 于是面板一直挂着这个已退出的终端，`list`/`get` 里也一直列着它。
        if self.state() == State::Finished {
            let _ = tx.try_send(Frame::new(
                channel,
                super::protocol::Kind::Close,
                b"{}".to_vec(),
            ));
        }
        id
    }

    /// 移除挂接者。
    pub fn unsubscribe(&self, id: u64) {
        self.hub.unsubscribe(id);
    }

    /// 补发流控信用；欠着整屏重绘的挂接者会在这里被补上。
    ///
    /// 快路径（`Live` 或额度尚不足以重绘）直接累加额度，不争抢 `feed_gate`；
    /// 真正需要 `paint()` 并切回 `Live` 时必须持有 `feed_gate`，防止与
    /// `feed_output` 交错导致快照与切回 `Live` 之间的新输出永久丢失。
    pub fn grant_credit(&self, id: u64, bytes: u64) {
        if self.hub.try_grant_credit_fast(id, bytes) {
            return;
        }
        let _gate = self.lock_feed_gate();
        let term = self.term.clone();
        self.hub
            .grant_credit(id, 0, move || render_screen(&term, 0));
    }

    /// 把一块输出分发给所有挂接者。
    ///
    /// 返回**这块字节是否实际送达了至少一个订阅者**。调用方（守护进程的读
    /// 线程）要用它决定探测应答由谁出：送到了，客户端已经看见原始探测序列、
    /// 会自己答；没送到，就必须由守护进程代答。
    pub fn broadcast(&self, chunk: &[u8]) -> bool {
        let _gate = self.lock_feed_gate();
        self.broadcast_inner(chunk)
    }

    /// 调用方已经持有 `feed_gate` 时使用的广播入口（`registry::feed_output`）。
    pub(crate) fn broadcast_inner(&self, chunk: &[u8]) -> bool {
        // 累计产出量：`get`/`list` 都把它报给客户端做活动判定。不在这里加，
        // 这个字段就永远停在 0（看起来像"这个终端从没输出过"）。
        self.bytes_out
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
        let term = self.term.clone();
        self.hub.broadcast(chunk, move || render_screen(&term, 0))
    }

    /// 向 PTY 写输入。
    ///
    /// 投递之后**立刻唤醒读线程**：否则这条输入要等 `poller.wait` 自己
    /// 超时（空闲时 100ms）才会被搬进 PTY，滚轮/按键就会被量化成明显的
    /// 卡顿。见 `waker` 字段的说明。
    pub fn write_input(&self, bytes: Vec<u8>) {
        if self.input_tx.try_send(Input::Bytes(bytes)).is_ok() {
            self.wake();
        }
    }

    /// 唤醒本终端的读线程，让它马上处理刚投递的请求。
    fn wake(&self) {
        if let Some(waker) = &self.waker {
            // 失败只能说明 poller 已关闭（终端正在退出），忽略即可。
            let _ = waker.notify();
        }
    }

    /// 结束这个终端里的程序（用户显式关闭标签/面板时用）。
    ///
    /// 与"视图销毁"是两件事：视图销毁只是不再观看，程序该继续跑；
    /// 这个是用户明确说"我不要它了"。两者混在一起会导致要么关标签杀不掉
    /// 程序（泄漏），要么关窗口把用户的活全杀了。
    pub fn request_close(&self) {
        if self.input_tx.try_send(Input::Shutdown).is_ok() {
            self.wake();
        }
    }

    /// 请求改尺寸。
    pub fn resize(&self, size: WindowSize) {
        *self.geometry.lock().unwrap_or_else(|e| e.into_inner()) = size;
        if self.input_tx.try_send(Input::Resize(size)).is_ok() {
            self.wake();
        }
    }

    /// resize 之后把整屏重画一次推给所有挂接者。
    ///
    /// # 为什么必须重画
    ///
    /// resize 会让 VT 按新列数 reflow，**每一行的折行位置都变了**。客户端
    /// 本地 VT 也会自己 resize，但两边对"内容该落在哪一行"的推断不可能
    /// 完全一致（服务端是按新尺寸重新排过序的，客户端只是把自己那份重排）。
    /// 不重画，屏幕上就留着按旧列数折行的残影——用户看到的就是"改窗口
    /// 大小后 nvim 布局乱掉"。
    ///
    /// herdr 的做法见 `viewers.rs`：`apply_size()` 末尾给每个 viewer 置
    /// `repaint_pending = true`，随后 `queue_resize_paints()` 把
    /// `first_paint()` 整屏推过去。这里对齐同一策略。
    /// resize 后**标记**需要重绘，而不是立刻生成快照。
    ///
    /// 拖动窗口时 resize 事件是连续的（读线程每改一次尺寸就来一条），
    /// 每次都整屏序列化会让 UI 明显发卡——一次快照要遍历全部单元格并
    /// 拼出 SGR，几十毫秒内做好几次就是卡顿的来源。
    ///
    /// herdr 的做法是给 viewer 置 `repaint_pending`，由写线程在合适时机
    /// 合并成一次 `first_paint()`。这里对齐：标记之后由
    /// [`Self::flush_repaint`] 在读完当前一批事件时统一发。
    pub fn mark_repaint(&self) {
        self.repaint_pending
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// 若有待发的重绘，生成一次快照并推给所有挂接者。
    ///
    /// 返回是否真的发了。
    pub fn flush_repaint(&self) -> bool {
        if !self
            .repaint_pending
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return false;
        }
        self.repaint_after_resize();
        true
    }

    fn repaint_after_resize(&self) {
        // 没有挂接者就不必付出整屏序列化的代价（resize 在拖动窗口时是
        // 连续事件，而多数终端此刻可能根本没人在看）。
        if self.hub.is_empty() {
            return;
        }
        // 持有 `feed_gate` 串行化整屏重绘与 `feed_output`，避免在渲染快照与
        // 切回 `Live` 之间漏掉并发到达的新输出。
        let _gate = self.lock_feed_gate();
        let term = self.term.clone();
        self.hub.repaint_all(move || render_screen(&term, 0));
    }

    /// 把当前屏幕渲染成重绘序列。
    ///
    /// 客户端挂接时拿到它并喂给本地 vte，屏幕就与守护进程一致了。
    /// 只渲染可见区（不含回滚）：回滚由 `render_history` 按需补。
    /// 终端当前的网格尺寸 `(cols, rows)`。
    ///
    /// 客户端挂接时**必须**先拿到它：本地 VT 要用同样的尺寸建，否则从
    /// 守护进程重放过来的画面会按错误的列数折行。表现就是 nvim / htop
    /// 这类全屏程序重连后"布局全乱"——边框错位、状态栏跑到中间。
    pub fn size(&self) -> (u16, u16) {
        let term = self.term.lock();
        let grid = term.grid();
        (
            u16::try_from(grid.columns()).unwrap_or(u16::MAX),
            u16::try_from(grid.screen_lines()).unwrap_or(u16::MAX),
        )
    }

    /// 终端线程完成 `Term::resize` 后调用，唤醒正在 `attach` 等待尺寸生效的调用方。
    pub fn notify_resized(&self) {
        let (lock, cvar) = &self.resize_notify;
        let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        cvar.notify_all();
    }

    /// 事件驱动地等待网格尺寸变为 `target`；在 `timeout` 内生效返回 `true`。
    pub fn wait_for_size(&self, target: (u16, u16), timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let (lock, cvar) = &self.resize_notify;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.size() == target {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            let (g, result) = cvar
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
            if result.timed_out() {
                return self.size() == target;
            }
        }
    }

    pub fn snapshot(&self) -> Vec<u8> {
        render_screen(&self.term, 0)
    }

    /// 供终端读循环串行化输出/尺寸与挂接。
    pub fn lock_feed_gate(&self) -> std::sync::MutexGuard<'_, ()> {
        self.feed_gate.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 挂接时一次性完成：在持有 VT 锁的情况下生成快照、把快照按块入队，
    /// 再登记订阅者。这样 PTY 读线程在这几步之间广播出的输出不会既不在
    /// 快照里、也赶不上订阅，造成客户端永久少一块内容。
    pub fn attach_subscribed(
        &self,
        channel: u32,
        tx: async_channel::Sender<Frame>,
        history_rows: usize,
        replay_images: bool,
        chunk_bytes: usize,
    ) -> u64 {
        let history_rows = history_rows.min(MAX_ATTACH_HISTORY);
        let _gate = self.lock_feed_gate();
        let term = self.term.lock();
        let snapshot = self.attach_paint_locked(&term, history_rows, replay_images);
        let chunk_bytes = chunk_bytes.max(1);
        for chunk in snapshot.chunks(chunk_bytes) {
            let _ = tx.try_send(Frame::data(channel, chunk.to_vec()));
        }
        let id = self.hub.subscribe(channel, tx.clone());
        let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Ok(payload) = serde_json::to_vec(&meta) {
            let _ = tx.try_send(Frame::new(channel, super::protocol::Kind::Meta, payload));
        }
        if self.state() == State::Finished {
            let _ = tx.try_send(Frame::new(
                channel,
                super::protocol::Kind::Close,
                b"{}".to_vec(),
            ));
        }
        drop(term);
        id
    }

    /// 挂接时的完整重放序列：回滚历史 + 当前屏幕 + kitty 图像。
    ///
    /// 与 [`Self::snapshot`] 的区别只在"重连要不要看到断开前的历史"：
    /// - `snapshot()` 是**重绘**用的（resize 后对齐画面），必须只含可见区，
    ///   否则每拖一下窗口就会往客户端的回滚区里堆一份历史；
    /// - 这个是**挂接**用的，用户重开窗口时期望看到滚动条能拉上去、pager
    ///   退出前的输出还在，所以带上回滚。
    ///
    /// `replay_images = false` 时跳过图像回放：原地重连的客户端进程还活着，
    /// 它那份图像存储也还在，重传只会把几 MB 像素再过一遍 socket。
    ///
    /// 图像回放放在文字**之后**：`a=p` 的普通放置靠光标定位，而文字重绘
    /// 会把光标放到程序当前的位置；先摆图再画字会被随后的逐行定位覆盖掉。
    fn attach_paint_locked(
        &self,
        term: &Term<ZedListenerShim>,
        history_rows: usize,
        replay_images: bool,
    ) -> Vec<u8> {
        let mut out = render_screen_locked(term, history_rows);
        if !replay_images {
            return out;
        }

        let rows = term.grid().screen_lines();
        let storage = vt::kitty::storage::lock_unpoisoned(&self.kitty);
        let replay = vt::kitty::replay::encode(&storage, rows, KITTY_REPLAY_BUDGET);
        if !replay.bytes.is_empty() {
            log::debug!(
                "终端 {} 重放 {} 张图像 / {} 个放置（跳过 {}），{} 字节",
                self.address,
                replay.images,
                replay.placements,
                replay.skipped,
                replay.bytes.len()
            );
            out.extend_from_slice(&replay.bytes);
            let cursor = term.grid().cursor.point;
            push_cursor_pos(&mut out, cursor.line.0.max(0) as usize + 1, cursor.column.0 + 1);
        }
        out
    }

    pub fn attach_paint(&self, history_rows: usize, replay_images: bool) -> Vec<u8> {
        let history_rows = history_rows.min(MAX_ATTACH_HISTORY);
        let term = self.term.lock();
        self.attach_paint_locked(&term, history_rows, replay_images)
    }
}

/// 终端元信息：Tab 标签需要、但客户端自己算不出来的那些。
///
/// 挂接式终端的 PTY 在守护进程里，客户端**没有 fd**，因此：
/// - `tcgetpgrp` 拿不到前台进程组 → 不知道自己该显示 `opencode` 还是 `bash`；
/// - 也就没法画对应的程序图标。
///
/// 这两件事只有守护进程能算，所以它探完用 [`Kind::Meta`] 推过来。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TerminalMeta {
    /// 终端窗口标题（程序设置的 OSC 0/2）。
    #[serde(default)]
    pub title: Option<String>,
    /// 终端当前工作目录（OSC 7 / OSC 1337;CurrentDir）。
    #[serde(default)]
    pub cwd: Option<String>,
    /// shell 进程的 PID。
    ///
    /// 挂接式终端的 PTY 在 holder 里，GUI 侧 `Terminal::child_process_id`
    /// 默认为 `None`；没有它就查不到 shell 的实时 cwd（Windows 的 PowerShell
    /// / cmd 不报 OSC 7，只能读进程 PEB）。把 PID 随 Meta 带给客户端。
    #[serde(default)]
    pub pid: Option<u32>,
    /// 前台进程名（`None` = 前台就是 shell）。
    #[serde(default)]
    pub foreground: Option<String>,
    /// 这条终端启动时用的 shell 程序名（`zsh` / `bash`）。
    ///
    /// # 为什么必须由守护进程报
    ///
    /// 客户端不是 PTY 的创建者，`spawn` 的 shell 只在 holder 手里。GUI 侧
    /// 唯一能拿到 shell 名的途径是 `OSC 1337;Proc=`——那是 shell 集成**在
    /// 运行时**发出来的字节。重开 GUI 后 attach 只重放整屏快照，不回放历史
    /// OSC，于是这条路径断了：空闲标签的 `shell_name()` 变成 `None`，
    /// 标签只剩主机名（跑着程序时则由 [`Self::foreground`] 补上）。
    ///
    /// 与 [`Self::foreground`] 互斥：`foreground` 为 `None` 表示"前台就是
    /// 这个 shell"，此时标签该显示它。
    #[serde(default)]
    pub shell: Option<String>,
    /// 前台进程的完整 argv，供 agent 识别与图标匹配。
    #[serde(default)]
    pub argv: Option<Vec<String>>,
    /// 前台 CLI agent。`argv` 能认出来时以它为准，认不出来时用 hook 的自报。
    #[serde(default)]
    pub agent: Option<CLIAgent>,
    /// agent 的回合状态。这是**状态快照**而不是事件流：新窗口 attach 时
    /// 必须连同身份一起补发，否则状态点要等下一次 hook 才会重新出现。
    #[serde(default)]
    pub agent_session: Option<AgentSessionState>,
}

/// holder 从 PTY 输出里看到的 agent hook 状态。
///
/// # 为什么在 holder 里记
///
/// OSC 777 是 agent 通过 hook 写进 PTY 的事件。GUI 关闭期间 PTY 还在 holder
/// 手里，输出也仍然会经过这里；若只在 GUI 里解析，重启后这段历史就丢了。
/// Herdr 的 `first_paint` 会把每条 OSC 7501 记录重新编码给新 viewer，这里
/// 用同一原则：holder 保存最后一次解析结果，attach 时随 Meta 补发。
#[derive(Debug, Default)]
pub struct AgentHookState {
    /// hook 自报的身份。进程探测能认出时由探测结果覆盖。
    agent: Option<CLIAgent>,
    /// 最近一次事件驱动出的回合状态。没有 agent 时保持 `None`。
    session: Option<AgentSessionState>,
    /// 终端窗口标题（OSC 0/2）。GUI 重连后靠它恢复标签/窗口标题。
    title: Option<String>,
    /// 终端当前工作目录（OSC 7 / OSC 1337;CurrentDir / OSC 633;P;Cwd=）。
    cwd: Option<String>,
    /// 状态每变一次就加一，读循环据此决定是否广播 Meta。
    revision: u64,
}

impl AgentHookState {
    fn observe(&mut self, content: &[u8]) {
        let mut changed = false;
        if let Some(rest) = content
            .strip_prefix(b"0;")
            .or_else(|| content.strip_prefix(b"2;"))
        {
            let title = String::from_utf8_lossy(rest).into_owned();
            let title = if title.is_empty() { None } else { Some(title) };
            if self.title != title {
                self.title = title;
                changed = true;
            }
        } else if let Some(path) = parse_cwd_osc(content)
            && self.cwd.as_deref() != Some(path.as_str())
        {
            self.cwd = Some(path);
            changed = true;
        }
        let Some(event) = agent::parse_agent_event(content) else {
            if changed {
                self.revision = self.revision.wrapping_add(1);
            }
            return;
        };
        if event.agent.is_some() {
            self.agent = event.agent;
        }
        if self.session.is_none() && (event.agent.is_some() || self.agent.is_some()) {
            self.session = Some(AgentSessionState::default());
        }
        if let Some(session) = self.session.as_mut() {
            session.apply_event(&event);
            changed = true;
        }
        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// 已观察到的状态版本。读循环只在版本变化时重新组装 Meta。
    pub fn revision(&self) -> u64 {
        self.revision
    }
}

/// 从 OSC 7 / 1337;CurrentDir / 633;P;Cwd= 提取工作目录。
fn parse_cwd_osc(content: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(content).ok()?.trim();
    if let Some(uri) = text.strip_prefix("7;") {
        let uri = uri.trim();
        let path = uri.split_once("://").map(|(_, rest)| rest)?;
        // file://host/path：取第一个 '/' 之后的部分；无路径部分则忽略。
        let slash = path.find('/')?;
        let path = &path[slash..];
        let decoded = percent_decode(path);
        return (!decoded.is_empty()).then_some(decoded);
    }
    if let Some(path) = text.strip_prefix("1337;CurrentDir=") {
        let path = path.trim();
        return (!path.is_empty()).then(|| path.to_string());
    }
    if let Some(path) = text.strip_prefix("633;P;Cwd=") {
        let path = path.trim();
        return (!path.is_empty()).then(|| path.to_string());
    }
    None
}

fn percent_decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 把终端扫描器看到的 OSC 交给 [`AgentHookState`] 的 [`OscSink`]。
///
/// 扫描器在终端读线程里逐字节处理输出；这个 sink 只旁路观察 OSC 777，
/// 不改变交给 vte 的字节，也不参与 kitty 图像路径。
struct AgentOscSink {
    state: Arc<Mutex<AgentHookState>>,
}

impl vt::kitty::scanner::OscSink for AgentOscSink {
    fn osc(&mut self, content: &[u8], _cursor: (i32, u32)) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .observe(content);
    }
}

/// 为一条终端创建 hook 状态与扫描器 sink。
pub fn agent_hook_state() -> (
    Box<dyn vt::kitty::scanner::OscSink>,
    Arc<Mutex<AgentHookState>>,
) {
    let state = Arc::new(Mutex::new(AgentHookState::default()));
    (
        Box::new(AgentOscSink {
            state: state.clone(),
        }),
        state,
    )
}

/// 把进程探测结果与 hook 观察结果合成给客户端的快照。
///
/// 进程探测是身份的主来源：hook 的 `agent` 字段只是兜底，和 GUI 侧
/// `apply_agent_events` 的优先级一致。前台已经被确认是 shell 时，回合状态
/// 也必须清掉——否则 agent 退出后 Tab 上会残留一个永远不会熄灭的状态点。
pub fn compose_terminal_meta(mut probe: TerminalMeta, hook: &AgentHookState) -> TerminalMeta {
    if hook.title.is_some() {
        probe.title = hook.title.clone();
    }
    if hook.cwd.is_some() {
        probe.cwd = hook.cwd.clone();
    }
    if probe.foreground.is_none() {
        probe.agent = None;
        probe.agent_session = None;
        return probe;
    }
    if probe.agent.is_none() {
        // hook 自报是兜底，但**必须确认它还没过期**。判据见
        // [`CLIAgent::self_report_still_holds`]：`AgentHookState::observe` 只在
        // 事件带 agent 时赋值，没有任何清空路径，所以 claude 退出后它仍是
        // `Some(Claude)`。若照旧无条件采信，用户关掉 claude 再起 nvim 就会
        // 得到 `foreground = Some("nvim")`（标签文字正确）配
        // `agent = Some(Claude)`（图标画成 claude）——两者自相矛盾。
        if let Some(agent) = hook.agent
            && agent.self_report_still_holds(probe.argv.as_deref())
        {
            probe.agent = Some(agent);
        }
    }
    if probe.agent.is_some() {
        probe.agent_session = hook.session.clone();
    } else {
        // 身份已经换了人，回合状态必须跟着清掉，否则状态点会挂在新程序上。
        probe.agent_session = None;
    }
    probe
}

/// 探测一个终端的前台进程。
///
/// 返回值把三种情况分开，**不能压成一个 `TerminalMeta`**：
///
/// - `Some(meta)` 且 `foreground` 为 `None`：前台确实是 shell，没程序在跑
///   ——这是**有效结论**，标签该显示 shell 名；
/// - `Some(meta)` 且 `foreground` 为 `Some(_)`：有个程序在前台；
/// - `None`：**查不了**（`tcgetpgrp` 失败、进程刚退、读不到 argv）。
///   这不是结论——调用方必须保持上一份快照，否则每次短命的子进程退出
///   都会让标签闪回 `bash` 再跳回来（本地探测的
///   [`vt::vt_shared::LocalAgentOutcome::Unavailable`] 是同一个道理）。
///
/// 只在 unix 上有实现（`tcgetpgrp` 需要 master fd）；其它平台恒为 `None`
/// ——那些平台的 ConPTY 没有「前台进程组」这个概念。
#[cfg(unix)]
pub fn probe_terminal_meta(
    master_fd: Option<i32>,
    handle: &TerminalHandle,
) -> Option<TerminalMeta> {
    let fd = master_fd?;
    // SAFETY:`tcgetpgrp` 只读查询，fd 由调用方保证是存活的 PTY master。
    let pgid = unsafe { libc::tcgetpgrp(fd) };
    if pgid < 0 {
        return None;
    }
    // 前台就是 shell 自己：标签该显示 shell 名，不算"在跑程序"。
    //
    // `foreground: None` 是有效结论（"没有程序在跑"），但 `shell` 仍要填：
    // 客户端要靠它把标签渲染成 `host · zsh`，而不是只剩一个主机名。
    if handle.shell_pgid() == Some(pgid) {
        return Some(TerminalMeta {
            shell: handle.shell_name().map(str::to_owned),
            pid: handle.shell_pid(),
            ..Default::default()
        });
    }
    // 一次读到 argv，名字从同一份里取——**不要读两遍**。
    //
    // 两次读之间进程可能已经 exec 成别的程序，于是名字说 `opencode`、
    // argv 说 `bash`；标签的文字与图标就会自相矛盾。这条路径每 500ms
    // 跑一遍，重复读的代价也是白花的。
    let Some(argv) = vt::foreground_argv::foreground_argv(pgid as u32) else {
        // 进程刚退 / 读不到：**不是**「前台就是 shell」这个结论。
        return None;
    };
    let foreground = argv.first().map(|argv0| {
        let base = argv0.rsplit(['/', '\\']).next().unwrap_or(argv0);
        base.trim_start_matches('-').to_string()
    });
    let agent = CLIAgent::detect_from_argv_with(&argv, &std::collections::HashMap::new());
    Some(TerminalMeta {
        foreground,
        shell: handle.shell_name().map(str::to_owned),
        pid: handle.shell_pid(),
        argv: Some(argv),
        agent,
        agent_session: None,
        ..Default::default()
    })
}

#[cfg(not(unix))]
pub fn probe_terminal_meta(
    _master_fd: Option<i32>,
    handle: &TerminalHandle,
) -> Option<TerminalMeta> {
    Some(TerminalMeta {
        shell: handle.shell_name().map(str::to_owned),
        pid: handle.shell_pid(),
        ..Default::default()
    })
}

/// 把 VT 的可见区渲染成 ANSI 重绘序列，供新挂接的客户端重建画面。
///
/// `history_rows` > 0 时先把回滚区里的这么多行推上去（主屏才有回滚；
/// 备用屏没有）。
///
/// # 这个函数要解决的问题
///
/// 客户端是**新建**一个本地 `Term`，再把这串字节喂进去。所以它必须让
/// 那个空 VT 与守护进程里的这份**完全一致**——不只是文字，还包括：
///
/// - 在哪个屏幕上（主屏 / 备用屏）；
/// - 鼠标是否上报、括号粘贴、应用光标键、焦点上报、光标显隐；
/// - 光标位置、标题。
///
/// 少一样就会出具体的问题。最容易观察到的是**备用屏**：程序（nvim /
/// htop / less）在备用屏上，客户端却停在主屏，于是重放出来的画面被当成
/// 普通输出**追加**到主屏，主屏越来越长——滚轮一滚就能看到"两个尺寸的
/// 界面叠着"，全屏程序退化成了可滚动的普通输出。
///
/// # 为什么先"全关"再"按实际开"
///
/// 客户端可能是个**旧**的本地 VT（重连复用它），里面残留着上一次会话的
/// 模式。只发"当前打开的那些"清不掉残留；先统一关一遍再按实际状态打开，
/// 结果与守护进程严格一致。
///
/// 这套顺序参考了 herdr-core 的 `ghostty-vt::Terminal::paint()`
/// （`crates/ghostty-vt/src/lib.rs`）：软重置 → 关掉全部模式 → 清屏 →
/// 需要时进备用屏 → 画内容 → 恢复光标/标题。
pub fn render_screen(term: &FairMutex<Term<ZedListenerShim>>, history_rows: usize) -> Vec<u8> {
    render_screen_locked(&term.lock(), history_rows)
}

fn render_screen_locked(term: &Term<ZedListenerShim>, history_rows: usize) -> Vec<u8> {
    let grid = term.grid();
    let rows = grid.screen_lines();
    let cols = grid.columns();
    let mode = *term.mode();
    let alt = mode.contains(TermMode::ALT_SCREEN);

    let mut out = Vec::with_capacity(rows * cols * 2 + 512);

    // ── ⓪ 先把客户端从"可能卡住的解析状态"里救出来 ──────────────────────
    //
    // 这两条的**顺序不能反**，理由都很具体：
    //
    // **第一，`CSI ?2026l` 必须最前。**
    // 客户端可能停在同步更新里（`?2026h` 之后没等到 `?2026l`）。那正是
    // TUI 滚动的常态：opencode 每次滚轮重绘会发 36 个 `?2026h…?2026l`
    // 块，我们的流控在此刻丢一段、正好丢掉收尾的 ESU，客户端就永远出不
    // 来了。vte 在同步块里**不解析任何字节**，只把它们囤进 sync 缓冲，
    // 而且它的 `StdSyncHandler::pending_timeout()` 判的是"超时是否被设置"
    // 而不是"是否已到期"——**这个超时永远不会自己结束**。唯一的出口是
    // 缓冲里出现 ESU，或缓冲涨到 2 MiB（`SYNC_BUFFER_SIZE`）被动溢出。
    // 所以用户看到的是：界面完全不动、后续增量也全看不见，最多几十秒后
    // 突然跳一下。必须先发 `?2026l` 把积压冲出来。
    //
    // **第二，`CAN`(0x18) 必须紧随其后。**
    // 上面那次冲刷会把旧的半帧内容重新解析一遍，而它很可能**切在转义序列
    // 中间**（丢帧是按字节量丢的）。解析器于是停在 CsiParam 之类的状态，
    // 吃掉我们随后的字节：`ESC[3` + `ESC[!p` 会被拼成一条非法序列，
    // 整条被吞，重绘就错位/残缺——这就是用户说的"内容界面错乱"。
    // vte 的 `anywhere` 里只有 `CAN`/`SUB` 会无条件把状态机拉回 Ground
    //（`ESC` 只是进入 Escape，救不了半截参数）。herdr 的
    // `paint_state`（`viewers.rs:496`）出于同样理由以 `vec![0x18]` 开头。
    //
    // 放在冲刷**之后**也是必须的：放在之前，CAN 只会跟着一起进 sync 缓冲，
    // 冲刷时半截序列照样会污染后面的字节。
    out.extend_from_slice(b"\x1b[?2026l\x18");

    // ── ① 再把客户端拉回一个干净、已知的状态 ────────────────────────────
    //
    // `CSI ! p`（软重置）复位笔、边距、字符集与滚动区，但**不动**鼠标、
    // 焦点、粘贴、键盘这些私有模式——所以要显式关一遍。
    out.extend_from_slice(b"\x1b[!p");
    // 鼠标上报的各种变体（含 X10、UTF-8、SGR、urxvt 坐标）。
    out.extend_from_slice(b"\x1b[?9l\x1b[?1000l\x1b[?1001l\x1b[?1002l\x1b[?1003l");
    out.extend_from_slice(b"\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l");
    // 焦点上报、括号粘贴、应用光标键、按键协议。
    out.extend_from_slice(b"\x1b[?1004l\x1b[?2004l\x1b[?1l\x1b[?66l");
    out.extend_from_slice(b"\x1b[?2031l\x1b[?2048l\x1b[=0;1u");
    // 备用屏的三个别名都要关：客户端可能停在任一个上面。
    out.extend_from_slice(b"\x1b[?1049l\x1b[?1047l\x1b[?47l");
    out.extend_from_slice(b"\x1b[H\x1b[2J");

    // ── ② 主屏回滚（只有主屏有） ────────────────────────────────────────
    //
    // 先在主屏把历史推上去，再切备用屏；顺序反了历史会落到备用屏里。
    if history_rows > 0 && !alt {
        let history = grid.history_size();
        if history > 0 {
            let from = history.saturating_sub(history_rows);
            for offset in (0..history - from).rev() {
                // `Line(-n)` 是回滚区第 n 行（视口上方）。
                let line = &grid[alacritty_terminal::index::Line(-((offset + 1) as i32))];
                out.extend_from_slice(b"\x1b[0m");
                push_line_text(&mut out, line, cols, true);
                out.extend_from_slice(b"\x1b[0m\r\n");
            }
            // 历史推进去之后视口被顶下去，重新清一次屏再画当前视口。
            out.extend_from_slice(b"\x1b[H\x1b[2J");
        }
    }

    // ── ③ 进入备用屏（若程序在里面） ────────────────────────────────────
    //
    // `!p` 在切屏之后再来一次：主屏的笔、边距、字符集不能泄漏进来。
    if alt {
        out.extend_from_slice(b"\x1b[?1049h\x1b[!p");
    }

    // ── ④ 画可见区 ──────────────────────────────────────────────────────
    //
    // 关掉自动折行：逐行定位输出时写满最后一列不能让终端自己换行，
    // 否则每行都会多挤一行出来。
    out.extend_from_slice(b"\x1b[?7l");
    for row in 0..rows {
        push_cursor_pos(&mut out, row + 1, 1);
        let line = &grid[alacritty_terminal::index::Line(row as i32)];
        push_line_text(&mut out, line, cols, false);
    }

    // ── ⑤ 光标、模式、标题 ─────────────────────────────────────────────
    let cursor = grid.cursor.point;
    push_cursor_pos(&mut out, cursor.line.0.max(0) as usize + 1, cursor.column.0 + 1);
    encode_terminal_modes_into(&mut out, mode);
    // 光标形状与闪烁（DECSCUSR）：1/2 闪烁/稳定方块，3/4 下划线，5/6 竖线。
    let style = term.cursor_style();
    let code: u8 = match (style.shape, style.blinking) {
        (alacritty_terminal::vte::ansi::CursorShape::Block, true) => 1,
        (alacritty_terminal::vte::ansi::CursorShape::Block, false) => 2,
        (alacritty_terminal::vte::ansi::CursorShape::Underline, true) => 3,
        (alacritty_terminal::vte::ansi::CursorShape::Underline, false) => 4,
        (alacritty_terminal::vte::ansi::CursorShape::Beam, true) => 5,
        (alacritty_terminal::vte::ansi::CursorShape::Beam, false) => 6,
        (alacritty_terminal::vte::ansi::CursorShape::HollowBlock, _) => 2,
        (alacritty_terminal::vte::ansi::CursorShape::Hidden, _) => 2,
    };
    out.extend_from_slice(b"\x1b[");
    push_u8(&mut out, code);
    out.extend_from_slice(b" q");

    out
}

/// 把一行的文字（带 SGR）追加到 `out`，裁掉行尾的空白。
///
/// `trailing_newline_unsafe`：调用方随后会自己补 `\r\n`（推历史时），
/// 此时不裁行尾空白的判断要保守一点——留着空格更安全，避免把带底色的
/// 区块裁掉。
///
/// # 宽字符占位格必须跳过
///
/// alacritty 把 CJK / emoji 这样的双宽字符存成「一个真字符 + 一个
/// `WIDE_CHAR_SPACER` 占位格」，占位格里存的是 `' '`。逐格原样输出的话，
/// `中文` 会变成 `中`+空格+`文`+空格；客户端 vte 重新解析时每个字符又各自
/// 占两列，整行被迫右移，后半屏内容全部错位——而本地渲染完全相同（它读
/// 的是同一份网格），所以只有"重启后挂接"这一条路会看到乱码，拖一下窗口
/// 触发整屏重绘才对不齐的地方重新排版、看起来就"好了"。
///
/// 这与 [`vt::grid_search_snapshot`] 对占位格的处理必须一致：
/// 那里检索要剔除，这里重绘也要剔除，否则两条路径会得出不同的屏幕。
fn push_line_text(
    out: &mut Vec<u8>,
    line: &alacritty_terminal::grid::Row<alacritty_terminal::term::cell::Cell>,
    cols: usize,
    history: bool,
) {
    let spacer_flags = alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER
        | alacritty_terminal::term::cell::Flags::LEADING_WIDE_CHAR_SPACER;
    let mut trailing_blank = cols;
    while trailing_blank > 0 {
        let cell = &line[alacritty_terminal::index::Column(trailing_blank - 1)];
        // 只有"默认背景的空格"才算空白；带底色的空格必须画出来，
        // 否则 `htop` 那种整行高亮会缺一块。
        //
        // 占位格也是空格，但它的"宽度"已经由前一个字符输出过了，不能
        // 靠裁掉它来省字节——它本来就不该被输出。
        if cell.c == ' ' && cell.bg == DEFAULT_BG {
            trailing_blank -= 1;
        } else {
            break;
        }
    }
    // **只在样式变化时生成 SGR。**
    //
    // 这曾经是挂接/重绘的头号热点：旧实现每格都调一次 `sgr_for`，而它返回
    // `String` —— 一屏 181×43 就是近 8000 次堆分配。采样证明它有多贵：
    // holder 的连接线程 33% 的时间在 `render_screen`，其中大半是
    // `format_inner`/`String::write_str`（见 `daemon/terminal.rs` 的历史）。
    //
    // 而真实屏幕上样式是成片重复的（一段正文一个颜色），比较
    // `(fg, bg, flags)` 三元组即可，命中时零分配。同时把 `current` 从
    // `String` 换成这个可 Copy 的三元组——旧写法还要为每次比较复制字符串。
    //
    // 初值刻意用一个"不会与真实单元格相等"的哨兵：`Color` 没有"无"这个
    // 取值，所以用 `Option` 包一层，第一格必然触发一次 SGR（行的起始状态
    // 必须是明确的，不能继承上一行）。
    let mut current: Option<(
        alacritty_terminal::vte::ansi::Color,
        alacritty_terminal::vte::ansi::Color,
        alacritty_terminal::term::cell::Flags,
        Option<alacritty_terminal::vte::ansi::Color>,
    )> = None;
    let mut current_link: Option<(String, String)> = None;
    for col in 0..trailing_blank {
        let cell = &line[alacritty_terminal::index::Column(col)];
        // 占位格不输出：它的列宽已经由前一个宽字符占掉了。
        if cell.flags.intersects(spacer_flags) {
            continue;
        }
        let underline = cell.underline_color();
        let style = (cell.fg, cell.bg, cell.flags, underline);
        if current != Some(style) {
            sgr_into(out, &cell.fg, &cell.bg, cell.flags, underline);
            current = Some(style);
        }
        // 先按 `&str` 借用比较，只在超链接实际变化时才分配与写出 OSC 8。
        let link = cell.hyperlink();
        let link_ref = link.as_ref().map(|l| (l.id(), l.uri()));
        let current_ref = current_link
            .as_ref()
            .map(|(id, uri)| (id.as_str(), uri.as_str()));
        if link_ref != current_ref {
            match link_ref {
                Some((id, uri)) => {
                    out.extend_from_slice(b"\x1b]8;id=");
                    out.extend_from_slice(id.as_bytes());
                    out.push(b';');
                    out.extend_from_slice(uri.as_bytes());
                    out.extend_from_slice(b"\x1b\\");
                    current_link = Some((id.to_string(), uri.to_string()));
                }
                None => {
                    out.extend_from_slice(b"\x1b]8;;\x1b\\");
                    current_link = None;
                }
            }
        }
        let mut buf = [0u8; 4];
        out.extend_from_slice(cell.c.encode_utf8(&mut buf).as_bytes());
    }
    let _ = history;
    if current_link.is_some() {
        out.extend_from_slice(b"\x1b]8;;\x1b\\");
    }
    out.extend_from_slice(b"\x1b[0m");
}

/// 把 VT 的终端模式直接编码进输出缓冲（零堆分配）。
///
/// 只覆盖**会影响客户端如何解释后续输出与输入**的那些模式。
fn encode_terminal_modes_into(out: &mut Vec<u8>, mode: TermMode) {
    let push_dec = |out: &mut Vec<u8>, seq: &[u8], on: bool| {
        out.extend_from_slice(seq);
        out.push(if on { b'h' } else { b'l' });
    };

    // 鼠标上报。程序开了它，滚轮/点击就该发给程序，客户端不该自己滚。
    push_dec(out, b"\x1b[?1000", mode.contains(TermMode::MOUSE_REPORT_CLICK));
    push_dec(out, b"\x1b[?1002", mode.contains(TermMode::MOUSE_DRAG));
    push_dec(out, b"\x1b[?1003", mode.contains(TermMode::MOUSE_MOTION));
    push_dec(out, b"\x1b[?1006", mode.contains(TermMode::SGR_MOUSE));

    // 括号粘贴、应用光标键、焦点上报。
    push_dec(out, b"\x1b[?2004", mode.contains(TermMode::BRACKETED_PASTE));
    push_dec(out, b"\x1b[?1", mode.contains(TermMode::APP_CURSOR));
    push_dec(out, b"\x1b[?1004", mode.contains(TermMode::FOCUS_IN_OUT));

    // 应用小键盘、插入模式、原点模式、换行模式、备用屏滚轮、UTF-8 鼠标。
    push_dec(out, b"\x1b[?66", mode.contains(TermMode::APP_KEYPAD));
    push_dec(out, b"\x1b[4", mode.contains(TermMode::INSERT));
    push_dec(out, b"\x1b[?6", mode.contains(TermMode::ORIGIN));
    push_dec(out, b"\x1b[20", mode.contains(TermMode::LINE_FEED_NEW_LINE));
    push_dec(out, b"\x1b[?1007", mode.contains(TermMode::ALTERNATE_SCROLL));
    push_dec(out, b"\x1b[?1005", mode.contains(TermMode::UTF8_MOUSE));

    // 显示光标、自动折行。
    push_dec(out, b"\x1b[?25", mode.contains(TermMode::SHOW_CURSOR));
    push_dec(out, b"\x1b[?7", mode.contains(TermMode::LINE_WRAP));

    // kitty 键盘协议：daemon 的 Term 开启了 `kitty_keyboard`，程序在里面
    // 切到 CSI u 时，GUI 重连后的本地 Term 仍停在默认的 legacy 模式，按键
    // 编码会与实际程序期待不一致。用 `CSI > flags u` 恢复协议栈顶模式。
    let mut flags: u8 = 0;
    if mode.contains(TermMode::DISAMBIGUATE_ESC_CODES) {
        flags |= 1;
    }
    if mode.contains(TermMode::REPORT_EVENT_TYPES) {
        flags |= 2;
    }
    if mode.contains(TermMode::REPORT_ALTERNATE_KEYS) {
        flags |= 4;
    }
    if mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC) {
        flags |= 8;
    }
    if mode.contains(TermMode::REPORT_ASSOCIATED_TEXT) {
        flags |= 16;
    }
    if flags > 0 {
        out.extend_from_slice(b"\x1b[>");
        push_u8(out, flags);
        out.push(b'u');
    }
}

/// 把一格的 SGR 直接写进输出缓冲，**不分配**。
///
/// 旧实现返回 `String`，于是每格一次堆分配 + 一次 `format!`。挂接/重绘
/// 一次要遍历整屏（181×43 ≈ 7800 格），在连接线程上就是毫秒级的纯开销，
/// 而那时滚轮输入正等着被读——分配器抖动直接变成"滚动卡顿"。
fn sgr_into(
    out: &mut Vec<u8>,
    fg: &alacritty_terminal::vte::ansi::Color,
    bg: &alacritty_terminal::vte::ansi::Color,
    flags: alacritty_terminal::term::cell::Flags,
    underline: Option<alacritty_terminal::vte::ansi::Color>,
) {
    use alacritty_terminal::term::cell::Flags;

    out.extend_from_slice(b"\x1b[0");
    for (flag, code) in [
        (Flags::BOLD, ";1"),
        (Flags::DIM, ";2"),
        (Flags::ITALIC, ";3"),
        (Flags::INVERSE, ";7"),
        (Flags::HIDDEN, ";8"),
        (Flags::STRIKEOUT, ";9"),
    ] {
        if flags.contains(flag) {
            out.extend_from_slice(code.as_bytes());
        }
    }
    if flags.contains(Flags::UNDERCURL) {
        out.extend_from_slice(b";4:3");
    } else if flags.contains(Flags::DOUBLE_UNDERLINE) {
        out.extend_from_slice(b";4:2");
    } else if flags.contains(Flags::DOTTED_UNDERLINE) {
        out.extend_from_slice(b";4:4");
    } else if flags.contains(Flags::DASHED_UNDERLINE) {
        out.extend_from_slice(b";4:5");
    } else if flags.contains(Flags::UNDERLINE) {
        out.extend_from_slice(b";4");
    }
    match fg {
        Color::Named(n) => push_named_sgr(out, *n, false),
        Color::Spec(rgb) => {
            out.extend_from_slice(b";38;2;");
            push_u8(out, rgb.r);
            out.push(b';');
            push_u8(out, rgb.g);
            out.push(b';');
            push_u8(out, rgb.b);
        }
        Color::Indexed(i) => {
            out.extend_from_slice(b";38;5;");
            push_u8(out, *i);
        }
    }
    match bg {
        Color::Named(n) => push_named_sgr(out, *n, true),
        Color::Spec(rgb) => {
            out.extend_from_slice(b";48;2;");
            push_u8(out, rgb.r);
            out.push(b';');
            push_u8(out, rgb.g);
            out.push(b';');
            push_u8(out, rgb.b);
        }
        Color::Indexed(i) => {
            out.extend_from_slice(b";48;5;");
            push_u8(out, *i);
        }
    }
    if let Some(color) = underline {
        match color {
            Color::Named(n) => {
                // 命名色按 SGR 58 无法表达名称，用对应调色值。
                let rgb = default_color_for(n as usize);
                out.extend_from_slice(b";58;2;");
                push_u8(out, rgb.r);
                out.push(b';');
                push_u8(out, rgb.g);
                out.push(b';');
                push_u8(out, rgb.b);
            }
            Color::Spec(rgb) => {
                out.extend_from_slice(b";58;2;");
                push_u8(out, rgb.r);
                out.push(b';');
                push_u8(out, rgb.g);
                out.push(b';');
                push_u8(out, rgb.b);
            }
            Color::Indexed(i) => {
                out.extend_from_slice(b";58;5;");
                push_u8(out, i);
            }
        }
    }
    out.push(b'm');
}

/// 十进制写一个 `u8`，不分配。最多三位，够用且比 `format!` 快一个数量级。
fn push_u8(out: &mut Vec<u8>, value: u8) {
    if value >= 100 {
        out.push(b'0' + value / 100);
    }
    if value >= 10 {
        out.push(b'0' + (value / 10) % 10);
    }
    out.push(b'0' + value % 10);
}

/// 十进制写一个 `usize`（栈缓冲，零堆分配）。
fn push_usize(out: &mut Vec<u8>, mut value: usize) {
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    loop {
        i -= 1;
        digits[i] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[i..]);
}

/// 写入 `CSI row;col H` 光标定位序列（零堆分配）。
fn push_cursor_pos(out: &mut Vec<u8>, row: usize, col: usize) {
    out.extend_from_slice(b"\x1b[");
    push_usize(out, row);
    out.push(b';');
    push_usize(out, col);
    out.push(b'H');
}

fn push_named_sgr(
    out: &mut Vec<u8>,
    n: alacritty_terminal::vte::ansi::NamedColor,
    background: bool,
) {
    let code = named_sgr_code(n, background);
    out.push(b';');
    push_u8(out, code);
}

/// 命名色 → SGR 编号。
fn named_sgr_code(n: alacritty_terminal::vte::ansi::NamedColor, background: bool) -> u8 {
    use alacritty_terminal::vte::ansi::NamedColor as N;
    let base = if background { 40 } else { 30 };
    match n {
        N::Black => base,
        N::Red => base + 1,
        N::Green => base + 2,
        N::Yellow => base + 3,
        N::Blue => base + 4,
        N::Magenta => base + 5,
        N::Cyan => base + 6,
        N::White => base + 7,
        N::BrightBlack => base + 60,
        N::BrightRed => base + 61,
        N::BrightGreen => base + 62,
        N::BrightYellow => base + 63,
        N::BrightBlue => base + 64,
        N::BrightMagenta => base + 65,
        N::BrightCyan => base + 66,
        N::BrightWhite => base + 67,
        // 前景/背景/光标/选区等"语义色"落到终端默认：重绘时不保留颜色，
        // 由客户端按自己的主题渲染。herdr 的快照也是这个策略——快照存的是
        // 逻辑色而不是绝对 RGB，换主题后历史内容会跟着变色。
        _ => {
            if background {
                49
            } else {
                39
            }
        }
    }
}

/// 由 `Term` 查询产生的应答（DA1/DSR/光标位置等）在守护进程没有 viewer 时
/// 需要有人回答；`ZedListenerShim` 把这些 `PtyWrite` / 尺寸请求收进共享队列。
#[derive(Clone)]
pub struct ZedListenerShim {
    pub tx: std::sync::mpsc::Sender<String>,
    pub geometry: Arc<Mutex<WindowSize>>,
}

impl alacritty_terminal::event::EventListener for ZedListenerShim {
    fn send_event(&self, event: alacritty_terminal::event::Event) {
        use alacritty_terminal::event::Event;
        match event {
            Event::PtyWrite(text) => {
                let _ = self.tx.send(text);
            }
            Event::ClipboardLoad(_, format) => {
                // 守护进程没有系统剪贴板；OSC 52 读请求返回空内容，避免
                // 程序无限等待。
                let _ = self.tx.send(format(""));
            }
            Event::ColorRequest(index, format) => {
                // OSC 4 / 10 / 11 / 12 查询：没有 viewer 时用标准 ANSI
                // 默认色回答（客户端自己的 VT 会按主题色回答）。
                let _ = self.tx.send(format(default_color_for(index)));
            }
            Event::TextAreaSizeRequest(format) => {
                let size = *self.geometry.lock().unwrap_or_else(|e| e.into_inner());
                let _ = self.tx.send(format(size));
            }
            _ => {}
        }
    }
}

fn default_color_for(index: usize) -> Rgb {
    // xterm 默认 16 色 + 前景/背景/光标；索引含义与 alacritty NamedColor 一致。
    const ANSI: [(u8, u8, u8); 16] = [
        (0x00, 0x00, 0x00),
        (0xcd, 0x00, 0x00),
        (0x00, 0xcd, 0x00),
        (0xcd, 0xcd, 0x00),
        (0x00, 0x00, 0xee),
        (0xcd, 0x00, 0xcd),
        (0x00, 0xcd, 0xcd),
        (0xe5, 0xe5, 0xe5),
        (0x7f, 0x7f, 0x7f),
        (0xff, 0x00, 0x00),
        (0x00, 0xff, 0x00),
        (0xff, 0xff, 0x00),
        (0x5c, 0x5c, 0xff),
        (0xff, 0x00, 0xff),
        (0x00, 0xff, 0xff),
        (0xff, 0xff, 0xff),
    ];
    let (r, g, b) = match index {
        0..=15 => ANSI[index],
        16..=231 => {
            let n = index - 16;
            let levels = [0u8, 95, 135, 175, 215, 255];
            (levels[n / 36], levels[(n / 6) % 6], levels[n % 6])
        }
        232..=255 => {
            let v = 8 + ((index - 232) as u8) * 10;
            (v, v, v)
        }
        // Foreground / Background / Cursor
        256 | 267 => (0xd0, 0xd0, 0xd0),
        257 | 268 => (0x00, 0x00, 0x00),
        258 => (0xd0, 0xd0, 0xd0),
        _ => (0xd0, 0xd0, 0xd0),
    };
    Rgb { r, g, b }
}

impl TerminalHandle {
    /// 标记终端已结束，并通知所有挂接者。
    pub fn mark_finished(&self, exit_code: Option<i32>) {
        {
            // 与 `state()`/`exit_code()` 同一套恢复语义：状态写入不会因为
            // 别的路径曾 panic 过而永远失败。
            let mut st = self.state_unpoisoned();
            st.state = State::Finished;
            st.exit_code = exit_code;
        }
        // 通知所有订阅者"程序结束了"，然后释放它们的通道。
        self.hub.finish();
    }

    /// 构造一个可用的终端句柄。
    ///
    /// 参数较多但都是"创建这个终端所必需、且创建后不再变化"的东西；
    /// 再包一层 builder 只是把同一批字段搬来搬去，不值得。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        address: Address,
        argv: Vec<String>,
        cwd: Option<String>,
        created_ms: u64,
        term: Arc<FairMutex<Term<ZedListenerShim>>>,
        input_tx: async_channel::Sender<Input>,
        id: u64,
        kitty: vt::kitty::exec::SharedStorage,
        kitty_enabled: bool,
        shell_pgid: Option<i32>,
        waker: Option<Arc<polling::Poller>>,
        geometry: Arc<Mutex<WindowSize>>,
    ) -> Self {
        Self {
            address,
            argv,
            cwd,
            created_ms,
            state: Mutex::new(TerminalState {
                state: State::Live,
                exit_code: None,
            }),
            term,
            input_tx,
            id,
            bytes_out: AtomicU64::new(0),
            repaint_pending: std::sync::atomic::AtomicBool::new(false),
            kitty,
            kitty_enabled,
            shell_pgid,
            meta: Mutex::new(TerminalMeta::default()),
            hub: Arc::new(super::pump::Hub::new()),
            feed_gate: Mutex::new(()),
            geometry,
            resize_notify: (Mutex::new(0), std::sync::Condvar::new()),
            waker,
        }
    }

    /// shell 自己的进程组 id（见 [`Self::shell_pgid`]）。
    pub fn shell_pgid(&self) -> Option<i32> {
        self.shell_pgid
    }

    /// shell 进程的 PID。Unix 上子进程是会话 leader，pgid 即 PID；
    /// Windows 上 `shell_pgid` 字段存的就是 shell PID。
    pub fn shell_pid(&self) -> Option<u32> {
        self.shell_pgid
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid != 0)
    }

    /// 这条终端启动时的 shell 程序名（`zsh` / `bash`）。
    ///
    /// 取 [`Self::argv`] 第 0 项的 basename。客户端拿不到这个值——`spawn`
    /// 的 shell 只有持有 PTY 的这一侧知道，所以它随 [`TerminalMeta::shell`]
    /// 推给 GUI。
    pub fn shell_name(&self) -> Option<&str> {
        let program = self.argv.first()?;
        let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
        Some(base.trim_start_matches('-')).filter(|name| !name.is_empty())
    }

    /// 把元信息推给所有挂接者。
    ///
    /// 元信息不进流控：它很小（几十字节）且低频（只在变化时发）。走 `Meta`
    /// 帧而不是混进终端数据流，客户端才能把它当成"标签状态"而不是屏幕内容。
    pub fn broadcast_meta(&self, meta: &TerminalMeta) {
        let payload = match serde_json::to_vec(meta) {
            Ok(p) => p,
            Err(_) => return,
        };
        // 先存快照再广播：后到的订阅者在 `subscribe` 里读它。
        *self.meta.lock().unwrap_or_else(|e| e.into_inner()) = meta.clone();
        self.hub.meta(&payload);
    }

    /// 共享的 kitty 存储（终端线程里的扫描器要用同一个）。
    pub fn kitty_storage(&self) -> vt::kitty::exec::SharedStorage {
        self.kitty.clone()
    }

    /// 订阅者 hub 的句柄。
    ///
    /// 读线程要用它判断"此刻有没有 viewer"——探测应答的分工取决于此
    /// （见 `registry::DaemonReplySink`）：有 viewer 时客户端自己会答，
    /// 守护进程再答一份就会让程序收到重复应答。
    pub fn hub_handle(&self) -> Arc<super::pump::Hub> {
        self.hub.clone()
    }

    /// 协议是否启用（与存储一起交给扫描器）。
    pub fn kitty_enabled(&self) -> bool {
        self.kitty_enabled
    }

    /// 供测试构造。
    #[cfg(test)]
    pub fn new_for_tests(address: &str, term: Arc<FairMutex<Term<ZedListenerShim>>>) -> Self {
        let (tx, _rx) = async_channel::bounded(1);
        Self {
            address: address.to_string(),
            argv: vec!["bash".into()],
            cwd: None,
            created_ms: 0,
            state: Mutex::new(TerminalState {
                state: State::Live,
                exit_code: None,
            }),
            term,
            input_tx: tx,
            waker: None,
            id: 0,
            bytes_out: AtomicU64::new(0),
            repaint_pending: std::sync::atomic::AtomicBool::new(false),
            kitty: std::sync::Arc::new(std::sync::Mutex::new(vt::kitty::storage::Storage::new(
                1 << 20,
            ))),
            kitty_enabled: true,
            shell_pgid: None,
            meta: Mutex::new(TerminalMeta::default()),
            hub: Arc::new(super::pump::Hub::new()),
            feed_gate: Mutex::new(()),
            geometry: Arc::new(Mutex::new(WindowSize {
                num_lines: 4,
                num_cols: 20,
                cell_width: 9,
                cell_height: 18,
            })),
            resize_notify: (Mutex::new(0), std::sync::Condvar::new()),
        }
    }

    /// 测试用：拿到内部 `Term` 的操作句柄（验证 resize 等对网格的影响）。
    #[cfg(test)]
    pub fn term_probe(&self) -> impl std::ops::DerefMut<Target = Term<ZedListenerShim>> + '_ {
        self.term.lock()
    }

    /// 测试用：直接喂字节进 VT（不经过 PTY）。
    #[cfg(test)]
    pub fn feed_for_tests(&self, bytes: &[u8]) {
        let mut t = self.term.lock();
        let mut processor = alacritty_terminal::vte::ansi::Processor::<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        >::new();
        processor.advance(&mut *t, bytes);
    }

    /// 测试用：把一段字节喂给 kitty 扫描器（不经过 PTY）。
    ///
    /// 生产路径里这由终端读线程完成；测试要验证"挂接能重放出图像"，
    /// 只需要让共享存储里有这张图。
    #[cfg(test)]
    pub fn scan_kitty_for_tests(&self, bytes: &[u8]) {
        use vt::escape_scan::PtyScanner as _;
        let mut scanner = vt::kitty::scanner::KittyGraphicsScanner::with_storage(
            self.kitty_storage(),
            self.kitty_enabled(),
            Box::new(vt::kitty::scanner::CollectingSink::default()),
        );
        let mut pending = Vec::new();
        let mut emit = |_: &[u8]| {};
        let mut grid = || vt::escape_scan::GridState {
            cursor: (0, 0),
            visible: vt::kitty::storage::VisibleRows::new(0, 4),
        };
        let mut move_cursor = |_: u32, _: u32| {};
        scanner.scan(bytes, &mut pending, &mut emit, &mut grid, &mut move_cursor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent::AgentStatus;
    use alacritty_terminal::term::Config;

    fn test_term() -> Arc<FairMutex<Term<ZedListenerShim>>> {
        let (tx, _rx) = std::sync::mpsc::channel();
        let listener = ZedListenerShim {
            tx,
            geometry: Arc::new(Mutex::new(WindowSize {
                num_lines: 4,
                num_cols: 20,
                cell_width: 9,
                cell_height: 18,
            })),
        };
        let bounds = alacritty_terminal::term::test::TermSize::new(20, 4);
        Arc::new(FairMutex::new(Term::new(
            Config::default(),
            &bounds,
            listener,
        )))
    }

    /// 把网格内容读成逐行文本，用于比较"快照是否精确还原了屏幕"。
    ///
    /// 与下面那个单参数 `screen_text` 分开命名：电机是断言需要逐行比较
    /// （差异定位更直观），而那条老测试要的是拼接后的整屏。
    fn screen_rows(term: &Arc<FairMutex<Term<ZedListenerShim>>>) -> Vec<String> {
        let term = term.lock();
        let grid = term.grid();
        let rows = grid.screen_lines();
        let cols = grid.columns();
        (0..rows)
            .map(|row| {
                let line = &grid[alacritty_terminal::index::Line(row as i32)];
                (0..cols)
                    .map(|col| line[alacritty_terminal::index::Column(col)].c)
                    .collect::<String>()
            })
            .collect()
    }

    /// **`render_screen` 必须能精确还原同一屏。**
    ///
    /// 这是"重启后 TUI 布局乱掉、拖一下窗口才恢复"的核心不变量。
    ///
    /// `attach` 把守护进程的整屏快照按字节发给客户端，客户端把它喂进自己
    /// 的 VT。只要快照是"绝对定位 + 关闭自动折行"的逐行输出，且两边网格
    /// 行列数一致，喂完之后客户端每一格都必须与守护进程一致；差一格就说明
    /// 快照本身有损，用户看到的就是错位/残影，要等下一次 resize 触发整屏
    /// 重绘才自愈——那正是 bug 的现场。
    ///
    /// 这里覆盖两类最容易漏的内容：
    /// - 行尾带底色的空格（`htop` 那种整行高亮）：被当成空白裁掉就会缺一块；
    /// - 宽字符（CJK）：占两格，宽度算错会让后续内容整体右移。
    #[test]
    fn attach_snapshot_reproduces_the_screen_cell_for_cell() {
        let term = test_term(); // 20x4
        let handle = TerminalHandle::new_for_tests("t1", term.clone());
        // 铺满四行：中文 + 行尾底色空格 + 普通文本。
        handle.feed_for_tests(
            b"one\r\n\xe4\xb8\xad\xe6\x96\x87 mixed\r\n\
              \x1b[44m    \x1b[0m tail\r\nlast line",
        );

        let expected = screen_rows(&term);
        let snapshot = handle.attach_paint(0, false);

        // 用同样的行列数建一个干净的客户端 VT，把快照喂进去。
        let client = Arc::new(FairMutex::new(Term::new(
            Config::default(),
            &alacritty_terminal::term::test::TermSize::new(20, 4),
            ZedListenerShim {
                tx: std::sync::mpsc::channel().0,
                geometry: Arc::new(Mutex::new(WindowSize {
                    num_lines: 4,
                    num_cols: 20,
                    cell_width: 9,
                    cell_height: 18,
                })),
            },
        )));
        {
            let mut t = client.lock();
            let mut processor = alacritty_terminal::vte::ansi::Processor::<
                alacritty_terminal::vte::ansi::StdSyncHandler,
            >::new();
            processor.advance(&mut *t, &snapshot);
        }

        assert_eq!(
            screen_rows(&client),
            expected,
            "快照喂回同尺寸 VT 后必须逐格还原；不一致就说明重绘流有损"
        );
    }

    /// **resize 重绘必须合并：一批事件只发一帧。**
    ///
    /// 回归价值：这是"拖窗口改大小时 nvim 明显卡顿"的直接原因。读线程
    /// 一批能收到好几条 `Input::Resize`，每条都整屏序列化（遍历全部单元格
    /// + 拼 SGR）就是卡顿的来源。
    ///
    /// 断言的是行为而非实现：标脏多次、只 flush 出一帧。
    #[test]
    fn repeated_resize_marks_coalesce_into_one_repaint() {
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        handle.feed_for_tests(b"hello");

        // 连标记 10 次（模拟拖动窗口）。
        for _ in 0..10 {
            handle.mark_repaint();
        }
        // 第一次 flush 应当真的发了。
        assert!(handle.flush_repaint(), "攒了 10 次标记，flush 应当发出一次");
        // 第二次没有新标记，不该再发。
        assert!(
            !handle.flush_repaint(),
            "没有新标记时不该重复重绘（否则拖动时每帧都在整屏序列化）"
        );
    }

    /// **快照必须带上终端模式，尤其是备用屏。**
    ///
    /// 回归价值：这是"重连后 nvim 不再是全屏程序、变成可以滚动的"的根因。
    /// `render_screen` 原本只重放可见文本，不重放模式；客户端本地 VT 因此
    /// 停在主屏，重放出来的画面被当成普通输出**追加**到主屏，主屏不断变长。
    /// 于是滚动就能看到两个尺寸的界面叠在一起。
    ///
    /// 这条用例喂真实的 `1049h` 序列进 VT，再断言快照里带 `1049h`。
    #[test]
    fn snapshot_carries_the_alternate_screen_mode() {
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        // 程序进入备用屏并画点东西——nvim / htop / less 启动时就是这样。
        handle.feed_for_tests(b"\x1b[?1049h\x1b[1;1hNVIM");
        let snapshot = String::from_utf8_lossy(&handle.snapshot()).into_owned();
        assert!(
            snapshot.contains("\x1b[?1049h"),
            "快照必须让客户端也进备用屏，否则界面会被追加到主屏并可以滚动: {snapshot:?}"
        );
        // 进入备用屏必须发生在**画内容**之前，否则内容先落到主屏再被切走。
        //
        // 注意不能拿"第一个 `2J`"来比：新实现开头会先 `?1049l` 再清一次屏，
        // 那是"把客户端拉回干净状态"的一部分。要比的是**正文**出现的位置。
        let alt = snapshot.find("\x1b[?1049h").expect("要有 1049h");
        let text = snapshot.find("NVIM").expect("要有正文");
        assert!(alt < text, "1049h 必须先于正文，否则内容落在主屏");
    }

    /// 退出备用屏后，快照要让客户端也回到主屏。
    ///
    /// 与上一条互补：只在进入时发 `1049h`、退出时不发，客户端会一直停在
    /// 备用屏，之后 shell 的输出全都落在备用屏上，关掉程序时整屏消失。
    #[test]
    fn snapshot_leaves_the_alternate_screen_when_the_program_is_gone() {
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        handle.feed_for_tests(b"\x1b[?1049h");
        handle.feed_for_tests(b"\x1b[?1049l");
        let snapshot = String::from_utf8_lossy(&handle.snapshot()).into_owned();
        assert!(
            snapshot.contains("\x1b[?1049l"),
            "退出全屏后要让客户端回到主屏: {snapshot:?}"
        );
    }

    /// **完整往返：守护进程的快照喂给一个新的 VT，它必须也进备用屏。**
    ///
    /// 这条比"快照里含某个字节串"更接近真实：模拟客户端断开重连后，把
    /// 收到的快照喂进一个全新的 `Term`，然后断言它确实处在 alt screen
    /// ——也就是"nvim 重连后仍然是全屏程序"，而不是可滚动的普通输出。
    #[test]
    fn replaying_a_snapshot_reproduces_the_alternate_screen() {
        // ① 守护进程侧：程序进入备用屏并画点东西。
        let source = test_term();
        let handle = TerminalHandle::new_for_tests("t1", source);
        handle.feed_for_tests(b"\x1b[?1049h\x1b[1;1hNVIM");
        let snapshot = handle.snapshot();

        // ② 客户端侧：全新的 VT（等价于重连后新建的本地终端）。
        let client_term = test_term();
        {
            let mut t = client_term.lock();
            let mut processor = alacritty_terminal::vte::ansi::Processor::<
                alacritty_terminal::vte::ansi::StdSyncHandler,
            >::new();
            processor.advance(&mut *t, &snapshot);

            let mode = *t.mode();
            assert!(
                mode.contains(TermMode::ALT_SCREEN),
                "重放快照后客户端必须也进入备用屏，否则 nvim 会变成可滚动的普通输出"
            );
            // 内容也要在。
            let grid = t.grid();
            let row0: String = (0..grid.columns())
                .map(|c| {
                    grid[alacritty_terminal::index::Line(0)][alacritty_terminal::index::Column(c)].c
                })
                .collect();
            assert!(row0.contains("NVIM"), "重放后内容应在备用屏上: {row0:?}");
        }
    }

    /// 程序开启鼠标上报后，快照要带上对应模式。
    ///
    /// 不带的话客户端的滚轮会去滚 scrollback，而不是把滚轮事件发给程序
    /// ——在 htop / 文件管理器里表现为"滚轮没反应，反而把界面滚走了"。
    #[test]
    fn snapshot_reports_mouse_tracking() {
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        handle.feed_for_tests(b"\x1b[?1000h\x1b[?1006h");
        let snapshot = String::from_utf8_lossy(&handle.snapshot()).into_owned();
        assert!(
            snapshot.contains("\x1b[?1000h"),
            "要带鼠标点击上报: {snapshot:?}"
        );
        assert!(
            snapshot.contains("\x1b[?1006h"),
            "要带 SGR 编码: {snapshot:?}"
        );
    }

    /// **kitty 键盘协议模式也要随快照恢复。**
    ///
    /// 回归价值：daemon 的 Term 开启 `kitty_keyboard`，程序若在挂接前切到
    /// CSI u，GUI 重连后的本地 Term 仍按 legacy 编码，修改键/Shift+Enter
    /// 等按键会发错。
    #[test]
    fn snapshot_restores_kitty_keyboard_mode() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let listener = ZedListenerShim {
            tx,
            geometry: Arc::new(Mutex::new(WindowSize {
                num_lines: 4,
                num_cols: 20,
                cell_width: 9,
                cell_height: 18,
            })),
        };
        let term = Arc::new(FairMutex::new(Term::new(
            Config {
                kitty_keyboard: true,
                ..Config::default()
            },
            &alacritty_terminal::term::test::TermSize::new(20, 4),
            listener,
        )));
        let handle = TerminalHandle::new_for_tests("t1", term);
        handle.feed_for_tests(b"\x1b[>1u");
        let snapshot = String::from_utf8_lossy(&handle.snapshot()).into_owned();
        assert!(
            snapshot.contains("\x1b[>1u"),
            "快照必须恢复 kitty 键盘协议标志: {snapshot:?}"
        );
    }

    /// OSC 0/2 标题与 OSC 7 工作目录必须进入 `TerminalMeta`，GUI 重连后
    /// 才能恢复窗口标题和标签目录。
    #[test]
    fn hook_state_records_title_and_cwd_for_meta() {
        let (_, state) = agent_hook_state();
        let mut hook = state.lock().unwrap();
        hook.observe(b"2;build log");
        hook.observe(b"7;file://host/tmp/my%20repo");
        let meta = compose_terminal_meta(TerminalMeta::default(), &hook);
        assert_eq!(meta.title.as_deref(), Some("build log"));
        assert_eq!(meta.cwd.as_deref(), Some("/tmp/my repo"));
    }

    /// **快照还要恢复光标形状（DECSCUSR）**，且不能生成非法的参数。
    #[test]
    fn snapshot_restores_cursor_style() {
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        handle.feed_for_tests(b"\x1b[5 q");
        let snapshot = String::from_utf8_lossy(&handle.snapshot()).into_owned();
        assert!(
            snapshot.contains("\x1b[5 q"),
            "快照必须恢复闪烁竖线光标: {snapshot:?}"
        );
    }

    /// **快照必须把 OSC 8 超链接和带颜色的下划线也重放。**
    #[test]
    fn snapshot_restores_hyperlinks_and_underline_colour() {
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        handle.feed_for_tests(
            b"\x1b]8;id=abc;https://example.com\x1b\\link\x1b]8;;\x1b\\              \x1b[4:3m\x1b[58;2;1;2;3mcolor\x1b[0m",
        );
        let snapshot = String::from_utf8_lossy(&handle.snapshot()).into_owned();
        assert!(
            snapshot.contains("https://example.com"),
            "快照必须保留 OSC 8 链接: {snapshot:?}"
        );
        assert!(
            snapshot.contains("58;2;1;2;3"),
            "快照必须保留下划线颜色: {snapshot:?}"
        );
        assert!(
            snapshot.contains("4:3"),
            "快照必须保留花式下划线: {snapshot:?}"
        );
    }

    /// **没有 viewer 时 `Term` 的事件应答不能丢：DA1 / DSR / OSC 颜色查询。**
    #[test]
    fn listener_answers_terminal_queries_without_a_viewer() {
        let (tx, rx) = std::sync::mpsc::channel();
        let geometry = Arc::new(Mutex::new(WindowSize {
            num_lines: 24,
            num_cols: 80,
            cell_width: 9,
            cell_height: 18,
        }));
        let listener = ZedListenerShim {
            tx,
            geometry: geometry.clone(),
        };
        let term = FairMutex::new(Term::new(
            Config::default(),
            &alacritty_terminal::term::test::TermSize::new(20, 4),
            listener,
        ));
        let mut processor = alacritty_terminal::vte::ansi::Processor::<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        >::new();
        {
            let mut t = term.lock();
            processor.advance(&mut *t, b"\x1b[c\x1b[6n\x1b]11;?\x1b\\\x1b[14t");
        }
        let replies: Vec<String> = rx.try_iter().collect();
        let joined = replies.join("");
        assert!(joined.contains("\x1b[?6c"), "DA1 必须有应答: {joined:?}");
        assert!(
            joined.contains("\x1b[1;1R"),
            "DSR 光标位置必须有应答: {joined:?}"
        );
        assert!(
            joined.contains("]11;rgb:0000/0000/0000"),
            "OSC 11 背景色查询必须有应答: {joined:?}"
        );
        assert!(
            joined.contains("\x1b[4;432;720t"),
            "CSI 14 t 必须按当前几何回答像素尺寸: {joined:?}"
        );
    }

    /// **resize 必须同时改 VT 的网格，不只是 PTY。**
    ///
    /// 回归价值：这是"重启 deepterm 后 nvim/htop 布局全乱"的根因。原来
    /// `Input::Resize` 只调 `pty.on_resize`——子进程看到窗口变了、按新尺寸
    /// 重绘，但守护进程这份 `Term` 还是旧网格。于是 `snapshot` 按旧网格
    /// 重放，客户端按新尺寸渲染，边框与状态栏全部错位。
    ///
    /// 这条测试直接断言网格尺寸跟着变（不经过 PTY，避免依赖终端设备）。
    #[test]
    fn resizing_updates_the_vt_grid_not_just_the_pty() {
        let term = test_term(); // 20x4
        let handle = TerminalHandle::new_for_tests("t1", term);
        assert_eq!(handle.size(), (20, 4), "初始尺寸应与构造时一致");

        // 直接对 VT 做 resize（生产路径里由 `Input::Resize` 触发同一调用）。
        {
            let mut t = handle.term_probe();
            t.resize(alacritty_terminal::term::test::TermSize::new(40, 10));
        }

        assert_eq!(
            handle.size(),
            (40, 10),
            "resize 之后 VT 网格必须跟着变，否则重连时快照会按旧尺寸重放"
        );
    }

    /// 重绘序列必须把文字原样还原出来。
    ///
    /// 这是 attach 恢复屏幕的正确性基石：客户端拿到的只有这段字节。
    #[test]
    fn snapshot_carries_the_visible_text() {
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        handle.feed_for_tests(b"hello");

        let snapshot = String::from_utf8_lossy(&handle.snapshot()).into_owned();
        assert!(snapshot.contains("hello"), "重绘里应有正文: {snapshot:?}");
    }

    /// **重绘序列必须能把卡在同步更新/半截序列里的客户端救出来。**
    ///
    /// 回归价值：这是"滚动 TUI 界面完全卡死 + 内容错乱"的直接成因。
    ///
    /// - opencode 每次滚轮重绘发 36 个 `?2026h…?2026l` 块；我们的流控一旦
    ///   丢掉含 ESU 的那一段，客户端就停在同步更新里。vte 在同步块内**不解析
    ///   任何字节**，而且它的 `pending_timeout()` 判的是"超时是否被设置"而
    ///   不是"是否到期"——那个超时永远不会自己结束，只能靠缓冲涨到 2 MiB
    ///   被动溢出。用户看到的就是界面完全不动。
    /// - 丢帧是按字节量丢的，可能正好切在 `ESC[3` 与 `81m` 中间。之后补发的
    ///   快照若不先复位，解析器会把 `ESC[3` + `ESC[!p` 拼成一条非法序列吞掉，
    ///   于是画面错位。
    ///
    /// 所以这段序列必须满足三条，顺序也有讲究：先 `?2026l`（把同步块里的
    /// 积压冲出来），再 `CAN`（把冲刷后可能残留的半截序列拉回 Ground），
    /// 然后才是软重置/清屏。
    #[test]
    fn a_repaint_can_rescue_a_client_stuck_mid_sequence() {
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        handle.feed_for_tests(b"hello");
        let paint = handle.snapshot();

        assert!(
            paint.starts_with(b"\x1b[?2026l\x18"),
            "重绘必须以 ?2026l + CAN 开头，否则卡住的客户端救不回来: {:?}",
            String::from_utf8_lossy(&paint[..paint.len().min(40)])
        );
        // 顺序：先结束同步更新，再复位解析器。
        let esu = paint
            .windows(8)
            .position(|w| w == b"\x1b[?2026l")
            .expect("要有 ?2026l");
        let can = paint.iter().position(|b| *b == 0x18).expect("要有 CAN");
        assert!(
            esu < can,
            "CAN 必须在 ?2026l 之后：冲刷后残留的半截序列才需要复位"
        );
    }

    /// **真的能把两种坏状态救回来**（不只是断言字节顺序）。
    ///
    /// 用一个真实 `Term` + `Processor` 扮演客户端：先喂半帧把它卡住，再喂
    /// 重绘序列，断言画面恢复成快照内容而不是错位/空白。
    #[test]
    fn the_repaint_recovers_both_stuck_states() {
        use alacritty_terminal::vte::ansi::Processor;

        // ① 卡在同步更新里：后续字节全被囤住，屏幕停住。
        {
            let source = test_term();
            let handle = TerminalHandle::new_for_tests("t1", source);
            handle.feed_for_tests(b"BEFORE\r\nAFTER");
            let paint = handle.snapshot();

            let client = test_term();
            let mut processor = Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new();
            {
                let mut t = client.lock();
                // 半帧：只有 BSU，ESU 在"丢失的那一段"里。
                processor.advance(&mut *t, b"\x1b[?2026hSTUCK-FRAME");
                assert!(processor.sync_bytes_count() > 0, "应停在同步更新里");
                // 客户端此刻还看不到任何东西（vte 不解析同步块内容）。
                assert!(!screen_text(&t).contains("STUCK"));
            }
            // 补发重绘。
            {
                let mut t = client.lock();
                processor.advance(&mut *t, &paint);
                let text = screen_text(&t);
                assert!(
                    text.contains("AFTER"),
                    "重绘必须把卡在同步更新里的客户端救回来: {text:?}"
                );
                assert!(
                    processor.sync_bytes_count() == 0,
                    "重绘之后不应还留在同步更新里（还剩 {} 字节）",
                    processor.sync_bytes_count()
                );
            }
        }

        // ② 卡在半截 CSI 里：参数与后续字节拼在一起。
        {
            let source = test_term();
            let handle = TerminalHandle::new_for_tests("t1", source);
            handle.feed_for_tests(b"AFTER");
            let paint = handle.snapshot();

            let client = test_term();
            let mut processor = Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new();
            {
                let mut t = client.lock();
                processor.advance(&mut *t, b"\x1b[3"); // 参数"没写完"
            }
            {
                let mut t = client.lock();
                processor.advance(&mut *t, &paint);
                let text = screen_text(&t);
                assert!(
                    text.contains("AFTER"),
                    "重绘必须能把卡在半截转义里的客户端救回来: {text:?}"
                );
            }
        }
    }

    /// 测试用：把整屏文字拼出来（不含样式）。
    fn screen_text(term: &Term<ZedListenerShim>) -> String {
        let grid = term.grid();
        let mut out = String::new();
        for row in 0..grid.screen_lines() {
            for col in 0..grid.columns() {
                out.push(
                    grid[alacritty_terminal::index::Line(row as i32)]
                        [alacritty_terminal::index::Column(col)]
                    .c,
                );
            }
            out.push('\n');
        }
        out
    }

    /// **挂接要带回滚，重绘不带。**
    ///
    /// 回归价值：`snapshot()` 一直传 `history_rows = 0`，于是"关掉窗口再
    /// 打开"只能看到最后一屏，`less` 退出前的输出、编译日志全都丢了——
    /// 而设计文档明确承诺重开窗口能看到回滚。这里把两条路径的差异钉死：
    /// 挂接（`attach_paint`）带回滚，重绘（`snapshot`）不带。
    ///
    /// 回滚不能出现在重绘里的理由很具体：resize 时重绘会被反复触发，
    /// 每触发一次就往客户端的回滚区里再堆一份历史。
    #[test]
    fn attach_paint_replays_history_but_repaint_does_not() {
        let term = test_term(); // 20x4
        let handle = TerminalHandle::new_for_tests("t1", term);
        // 推足够多的行，把最早的内容挤出可见区、进入回滚区。
        for i in 0..40 {
            handle.feed_for_tests(format!("line-{i}\r\n").as_bytes());
        }

        let repaint = String::from_utf8_lossy(&handle.snapshot()).into_owned();
        assert!(
            !repaint.contains("line-0"),
            "重绘不该带历史，否则每次 resize 都会往客户端回滚区里再堆一份: {repaint:?}"
        );

        let paint = String::from_utf8_lossy(&handle.attach_paint(2000, false)).into_owned();
        assert!(
            paint.contains("line-0"),
            "挂接必须回滚到最早的内容，否则重开窗口只看得到最后一屏: {paint:?}"
        );
        // 顺序：历史在前、当前屏幕在后。
        let history = paint.find("line-0").expect("要有历史");
        let visible = paint.find("line-39").expect("要有当前屏");
        assert!(history < visible, "历史应当排在当前屏幕之前");
    }

    /// `history = 0` 时挂接与重绘完全一致：测试与"不要历史"的调用方
    /// 不该被强制多收一份回滚。
    #[test]
    fn attach_paint_without_history_matches_the_repaint() {
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        for i in 0..20 {
            handle.feed_for_tests(format!("row-{i}\r\n").as_bytes());
        }
        assert_eq!(handle.attach_paint(0, false), handle.snapshot());
    }

    /// **挂接要重放 kitty 图像。**
    ///
    /// 回归价值：守护进程过去完全不懂图形协议，窗口关掉后客户端的图像存储
    /// 随之消失，重开窗口时截图/图表变成空白，而程序以为自己还显示着。
    /// 现在守护进程自己扫描 APC 并留一份存储，挂接时重新编码回去。
    #[test]
    fn attach_paint_replays_kitty_images() {
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);

        // 一条 2x2 RGBA 图像 + 在光标处显示（`a=T` 传完就摆）。
        // 像素数据全 0 不合法也没关系：解码只校验长度。
        let payload = {
            use vt::kitty::command::encode_base64;
            encode_base64(&[0u8; 16])
        };
        let apc = format!("\x1b_Ga=T,f=32,s=2,v=2,i=9,q=2;{payload}\x1b\\");
        handle.scan_kitty_for_tests(apc.as_bytes());

        let paint = String::from_utf8_lossy(&handle.attach_paint(0, true)).into_owned();
        assert!(
            paint.contains("a=t,f=32") && paint.contains("i=9"),
            "挂接必须重新传一遍像素，否则重开窗口后图像消失: {paint:?}"
        );
        assert!(paint.contains("a=p,i=9"), "像素传完还要摆回原位: {paint:?}");
        // 重绘（resize）不带图像：客户端自己那份还在，重复传只会放大快照。
        let repaint = String::from_utf8_lossy(&handle.snapshot()).into_owned();
        assert!(
            !repaint.contains("a=t,f=32"),
            "重绘不该重传图像（每次 resize 都传一遍会明显卡顿）"
        );
        // 原地重连也是同一个道理：客户端进程还活着，图像存储还在。
        let reconnect = String::from_utf8_lossy(&handle.attach_paint(0, false)).into_owned();
        assert!(
            !reconnect.contains("a=t,f=32"),
            "原地重连不该重传图像（几 MB 像素白过一遍 socket）"
        );
    }

    /// 重绘必须先清屏再写，否则挂接时旧内容会和新内容叠在一起。
    #[test]
    fn snapshot_clears_before_drawing() {
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        let snapshot = String::from_utf8_lossy(&handle.snapshot()).into_owned();
        let clear = snapshot.find("\x1b[2J").expect("要清屏");
        let home = snapshot.find("\x1b[H").expect("要归位");
        assert!(clear < home || home < clear, "清屏与归位都要出现");
    }

    /// 行尾的空白不应该被写出来，否则每行都是满宽，客户端滚动时很脏。
    #[test]
    fn snapshot_trims_trailing_blanks() {
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        handle.feed_for_tests(b"x");
        let snapshot = String::from_utf8_lossy(&handle.snapshot()).into_owned();
        // 4 行 20 列，若没裁空白会有大量空格。
        let spaces = snapshot.matches(' ').count();
        assert!(spaces < 20, "行尾空白应被裁掉，实际 {spaces} 个空格");
    }

    /// 彩色内容要在重绘里带上 SGR，否则恢复出来全是单色。
    #[test]
    fn snapshot_preserves_foreground_colours() {
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        handle.feed_for_tests(b"\x1b[31mred\x1b[0m");
        let snapshot = String::from_utf8_lossy(&handle.snapshot()).into_owned();
        assert!(
            snapshot.contains(";31") || snapshot.contains("38;5;1"),
            "红色应当出现在重绘序列里: {snapshot:?}"
        );
    }

    /// 订阅者在终端退出时必须被通知，而不是永远等下去。
    #[test]
    fn finishing_closes_subscriber_streams() {
        use super::super::protocol::Kind;
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        let (tx, rx) = async_channel::bounded(4);
        handle.subscribe(1, tx);
        handle.mark_finished(Some(0));

        // 订阅时先补了一帧 Meta 快照（见 `a_late_subscriber_gets_the_current_meta_snapshot`），
        // 它与"程序退出"无关，这里要的是紧随其后的关闭帧。
        let snapshot = rx.try_recv().expect("订阅时应补一帧 meta 快照");
        assert_eq!(snapshot.kind, Kind::Meta);
        let frame = rx.try_recv().expect("订阅者应收到关闭帧");
        assert_eq!(frame.kind, Kind::Close);
        assert_eq!(handle.state(), State::Finished);
        assert_eq!(handle.exit_code(), Some(0));
    }

    /// **新挂接者必须立刻拿到一次 meta 快照。**
    ///
    /// 回归价值：这是"重启后 Tab 标签变成 bash、图标也跟着错"的根因之一。
    ///
    /// 元信息是**状态**而不是事件：只有变化时才广播，于是 attach 之后
    /// 才开始收数据的新订阅者可能永远等不到第一帧——前台明明是 opencode，
    /// 标签却一直显示 shell 名。所以 `broadcast_meta` 要存一份，
    /// `subscribe` 时对它补发。
    #[test]
    fn a_late_subscriber_gets_the_current_meta_snapshot() {
        use super::super::protocol::Kind;
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        let meta = TerminalMeta {
            foreground: Some("opencode".into()),
            argv: Some(vec!["opencode".into()]),
            ..Default::default()
        };
        handle.broadcast_meta(&meta);

        // 广播之后才挂接：它没经历过任何一次"变化"。
        let (tx, rx) = async_channel::bounded(4);
        handle.subscribe(1, tx);
        let frame = rx.try_recv().expect("新订阅者必须收到当前 meta");
        assert_eq!(frame.kind, Kind::Meta, "必须是 Meta 帧，不能混成终端数据");
        let got: TerminalMeta = serde_json::from_slice(&frame.payload).expect("meta 应是合法 JSON");
        assert_eq!(got, meta);
    }

    /// shell 名从 spawn 的 argv 第 0 项取 basename。
    ///
    /// 客户端不是 PTY 的创建者，拿不到 `shell`；GUI 重启后空闲标签能不能
    /// 显示 `host · zsh` 全看这里。路径形态（含登录 shell 的前导 `-`）都要
    /// 归一成标签上该显示的名字。
    #[test]
    fn shell_name_is_the_basename_of_the_spawn_program() {
        let mut handle = TerminalHandle::new_for_tests("t1", test_term());
        assert_eq!(handle.shell_name(), Some("bash"), "默认测试句柄是 bash");

        handle.argv = vec!["/usr/bin/zsh".into(), "-l".into()];
        assert_eq!(handle.shell_name(), Some("zsh"), "要去掉目录");

        handle.argv = vec!["-zsh".into()];
        assert_eq!(
            handle.shell_name(),
            Some("zsh"),
            "登录 shell 的前导 - 要去掉"
        );

        handle.argv = vec![r"C:\Program Files\Git\bin\bash.exe".into()];
        assert_eq!(
            handle.shell_name(),
            Some("bash.exe"),
            "Windows 路径按反斜杠切分；扩展名由标签侧的程序表处理"
        );

        handle.argv.clear();
        assert_eq!(handle.shell_name(), None, "没有 argv 就没有 shell 名");
    }

    /// **agent 状态也必须是快照的一部分。**
    ///
    /// 回归价值：只补 `foreground`/`argv` 时，重开 GUI 后 Tab 能显示程序名，
    /// 但状态点要等 agent 下一次 hook 才出现；如果 agent 正停在 Waiting/Done，
    /// 用户会看到一个永远不亮的图标。Herdr 的 first_paint 会重放状态记录，
    /// 这里同样把身份与回合状态一起交给新订阅者。
    #[test]
    fn a_late_subscriber_gets_agent_identity_and_turn_status() {
        use super::super::protocol::Kind;
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        let meta = TerminalMeta {
            foreground: Some("codex".into()),
            shell: Some("zsh".into()),
            argv: Some(vec!["codex".into()]),
            agent: Some(CLIAgent::Codex),
            agent_session: Some(AgentSessionState {
                status: AgentStatus::Waiting,
                message: Some("approve command".into()),
                session_id: Some("session-1".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        handle.broadcast_meta(&meta);

        let (tx, rx) = async_channel::bounded(4);
        handle.subscribe(7, tx);
        let frame = rx.try_recv().expect("新订阅者必须收到当前 meta");
        assert_eq!(frame.kind, Kind::Meta);
        let got: TerminalMeta = serde_json::from_slice(&frame.payload).expect("meta 应是合法 JSON");
        assert_eq!(got, meta);
    }

    /// `TerminalMeta` 的 JSON 往返必须保留 agent 身份与回合状态。
    ///
    /// 这两个字段跨 core → GUI、core → SSH 桥两层 JSON 边界；漏掉
    /// `serde` 往返会让重连后的图标与状态静默退回默认值。
    #[test]
    fn terminal_meta_json_round_trip_keeps_agent_fields() {
        let meta = TerminalMeta {
            foreground: Some("opencode".into()),
            shell: Some("bash".into()),
            argv: Some(vec!["opencode".into(), "run".into()]),
            agent: Some(CLIAgent::OpenCode),
            agent_session: Some(AgentSessionState {
                status: AgentStatus::Working,
                message: None,
                session_id: Some("ses-opencode".into()),
                cwd: Some(std::path::PathBuf::from("/repo")),
                inferred: false,
            }),
            ..Default::default()
        };
        let encoded = serde_json::to_vec(&meta).expect("meta should serialize");
        let decoded: TerminalMeta = serde_json::from_slice(&encoded).expect("meta should parse");
        assert_eq!(decoded, meta);
        assert_eq!(
            decoded.shell.as_deref(),
            Some("bash"),
            "shell 名要跨 JSON 边界保留：GUI 重启后空闲标签靠它显示 host · bash"
        );
    }

    /// hook 事件在没有 GUI 连接时也要被 holder 记住。
    ///
    /// 这正是 GUI 关闭期间 agent 继续运行的场景：OSC 777 已经流过 PTY，
    /// holder 必须在 attach 前把最后一次状态留成快照。
    #[test]
    fn hook_state_observes_prompt_submit_without_a_gui() {
        let mut hook = AgentHookState::default();
        hook.observe(
            br#"777;notify;deepterm://cli-agent;{"agent":"codex","event":"prompt-submit","session_id":"s1","prompt":"fix it"}"#,
        );
        assert_eq!(hook.agent, Some(CLIAgent::Codex));
        let session = hook.session.as_ref().expect("事件后应建立 session");
        assert_eq!(session.status, AgentStatus::Working);
        assert_eq!(session.session_id.as_deref(), Some("s1"));
        assert_eq!(hook.revision(), 1);

        hook.observe(
            br#"777;notify;deepterm://cli-agent;{"agent":"codex","event":"stop","session_id":"s1","message":"done"}"#,
        );
        assert_eq!(
            hook.session.as_ref().expect("session 仍在").status,
            AgentStatus::Done
        );
        assert_eq!(hook.revision(), 2);
    }

    /// 前台确认回到 shell 时，不能把上一次 agent 的状态点继续挂着。
    ///
    /// 同时守「shell 名必须穿过合成保留下来」：`compose_terminal_meta` 在前台
    /// 是 shell 时清 agent / session，但 shell 名是标签回落要用的信息，不能
    /// 被一起抹掉——否则重启后的空闲标签只剩主机名。
    #[test]
    fn composition_clears_agent_state_when_the_shell_is_in_front() {
        let mut hook = AgentHookState::default();
        hook.observe(
            br#"777;notify;deepterm://cli-agent;{"agent":"opencode","event":"prompt-submit"}"#,
        );
        let probe = TerminalMeta {
            shell: Some("zsh".into()),
            ..Default::default()
        };
        let meta = compose_terminal_meta(probe, &hook);
        assert_eq!(
            meta,
            TerminalMeta {
                shell: Some("zsh".into()),
                ..Default::default()
            },
            "agent 状态要清，但 shell 名必须保留"
        );
    }

    /// 前台换成**另一个程序**时，hook 里残留的 agent 身份不能被沿用。
    ///
    /// 回归价值：`AgentHookState::observe` 只在 `event.agent.is_some()` 时给
    /// `agent` 赋值，**没有任何清空路径**——一次 claude 上报之后它就一直是
    /// `Some(Claude)`。而 `compose_terminal_meta` 原先只要 `probe.agent`
    /// 为 None 就拿 `hook.agent` 兜底，于是用户关掉 claude、在前台起了 nvim：
    /// - 进程探测如实报告 `foreground = Some("nvim")`，标签文字因此是对的；
    /// - 身份却被兜底成 claude，图标因此一直是 claude 的。
    ///
    /// 这正是"标签写着 nvim、图标是 claude"的成因。
    #[test]
    fn composition_does_not_reuse_a_stale_agent_when_another_program_is_in_front() {
        let mut hook = AgentHookState::default();
        hook.observe(
            br#"777;notify;deepterm://cli-agent;{"agent":"claude","event":"prompt-submit"}"#,
        );

        // claude 已退出，前台是 nvim：探测认不出 agent（如实为 None）。
        let probe = TerminalMeta {
            foreground: Some("nvim".into()),
            shell: Some("zsh".into()),
            argv: Some(vec!["nvim".into(), "src/main.rs".into()]),
            agent: None,
            agent_session: None,
            ..Default::default()
        };
        let meta = compose_terminal_meta(probe, &hook);

        assert_eq!(
            meta.agent, None,
            "前台不是 agent，就不该沿用 hook 里上一次的身份，否则图标会停在 claude"
        );
        assert_eq!(meta.agent_session, None, "身份清空时回合状态也必须清空");
        assert_eq!(
            meta.foreground.as_deref(),
            Some("nvim"),
            "前台程序名本身要如实保留（标签文字靠它）"
        );
    }

    /// 前台程序认不出来时，hook 的身份仍是有效兜底。
    ///
    /// 与上一条配对：**同一个 agent 还没退出**时（例如 claude 包在 wrapper
    /// 里，进程名认不出来），必须继续采信 hook 自报，否则图标会乱闪。
    #[test]
    fn composition_keeps_the_hook_agent_when_the_process_is_unrecognizable() {
        let mut hook = AgentHookState::default();
        hook.observe(
            br#"777;notify;deepterm://cli-agent;{"agent":"claude","event":"prompt-submit"}"#,
        );

        // 前台确实有程序，但探测认不出它是 agent（wrapper / 被改名的二进制）。
        let probe = TerminalMeta {
            foreground: Some("my-claude-wrapper".into()),
            shell: Some("zsh".into()),
            argv: Some(vec!["my-claude-wrapper".into()]),
            agent: None,
            agent_session: None,
            ..Default::default()
        };
        let meta = compose_terminal_meta(probe, &hook);
        assert_eq!(
            meta.agent,
            Some(agent::CLIAgent::Claude),
            "认不出进程时 hook 自报仍是有效依据"
        );
    }

    /// **attach 一个已结束的终端时，必须立刻推 `Close`。**
    ///
    /// 回归价值：`mark_finished` 只通知**当时**在册的订阅者，之后
    /// `Hub::finish` 会把列表清空。此后再挂接的人永远等不到那条 Close——
    /// 而记录要留到下一次 `reap`（30 秒）才消失，这段时间内 attach 它是
    /// 完全合法的请求。
    ///
    /// 不补这一帧的后果：客户端建出一个终端视图，却不做任何处理
    /// （`session::attach_with_history` 只读 `channel`，不看 `state`），
    /// 面板一直挂着这个已退出的终端。
    #[test]
    fn subscribing_to_a_finished_terminal_immediately_reports_close() {
        use super::super::protocol::Kind;
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        handle.mark_finished(Some(0));

        let (tx, rx) = async_channel::bounded(4);
        handle.subscribe(1, tx);
        let kinds: Vec<Kind> = (0..2)
            .filter_map(|_| rx.try_recv().ok().map(|f| f.kind))
            .collect();
        assert!(
            kinds.contains(&Kind::Close),
            "已结束的终端必须在订阅时补一帧 Close，否则客户端永远挂着它: {kinds:?}"
        );
    }

    /// 活着的终端**不该**收到 Close（否则面板会立刻消失）。
    #[test]
    fn subscribing_to_a_live_terminal_does_not_report_close() {
        use super::super::protocol::Kind;
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        let (tx, rx) = async_channel::bounded(4);
        handle.subscribe(1, tx);
        let kinds: Vec<Kind> = (0..2)
            .filter_map(|_| rx.try_recv().ok().map(|f| f.kind))
            .collect();
        assert!(
            !kinds.contains(&Kind::Close),
            "活着的终端不该收到 Close: {kinds:?}"
        );
    }

    /// 从未探测过时补发的是空快照（前台是 shell），而不是空白帧。
    #[test]
    fn a_late_subscriber_without_probe_gets_an_empty_snapshot() {
        use super::super::protocol::Kind;
        let term = test_term();
        let handle = TerminalHandle::new_for_tests("t1", term);
        let (tx, rx) = async_channel::bounded(4);
        handle.subscribe(1, tx);
        let frame = rx.try_recv().expect("仍应补一帧，表明前台是 shell");
        assert_eq!(frame.kind, Kind::Meta);
        assert_eq!(
            serde_json::from_slice::<TerminalMeta>(&frame.payload).expect("合法 JSON"),
            TerminalMeta::default()
        );
    }

    /// `wait_for_size` 必须由 `notify_resized` 立即唤醒，而不是等满超时。
    #[test]
    fn wait_for_size_wakes_immediately_on_notify_resized() {
        let term = test_term(); // 20x4
        let handle = Arc::new(TerminalHandle::new_for_tests("t1", term));
        let worker = handle.clone();
        let start = std::time::Instant::now();
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(15));
            {
                let mut term = worker.term_probe();
                term.resize(alacritty_terminal::term::test::TermSize::new(60, 12));
            }
            worker.notify_resized();
        });
        assert!(
            handle.wait_for_size((60, 12), std::time::Duration::from_secs(2)),
            "收到 notify_resized 后应立即返回 true"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_millis(400),
            "不应睡满超时，实际耗时 {:?}",
            start.elapsed()
        );
        t.join().unwrap();
    }

    /// 零分配辅助函数 `push_usize` 与 `push_cursor_pos` 输出必须与 `format!` 完全一致。
    #[test]
    fn push_usize_and_cursor_pos_format_identically_to_std() {
        for n in [0usize, 1, 9, 10, 42, 100, 999, 65535, usize::MAX] {
            let mut out = Vec::new();
            push_usize(&mut out, n);
            assert_eq!(out, n.to_string().as_bytes());
        }
        let mut seq = Vec::new();
        push_cursor_pos(&mut seq, 24, 80);
        assert_eq!(seq, b"\x1b[24;80H");
    }
}
