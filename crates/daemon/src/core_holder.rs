//! core 侧的 holder 连接：拉起 holder、把 spawn 转发给它、把输出接回来。
//!
//! # 数据流
//!
//! ```text
//! UI ──socket──▶ core ──holder socket──▶ holder
//!                 │                        │
//!                 └──── 输出原样转发 ◀───────┘
//! ```
//!
//! core 在这里是个**代理**：它对 UI 保持原来的协议不变，只是把 `spawn`
//! 和字节流中转给 holder。这样 UI 侧一行都不用改，而 PTY 的父进程从
//! core 变成了 holder——core 重启不再带走终端。
//!
//! # 为什么代理而不是"UI 直连 holder"
//!
//! UI 直连的话，`terminals.json`、`keep`、地址分配这些状态就得由 holder
//! 持有，而 holder 是个应当尽量无脑的进程（它的职责是"别死"）。让 core
//! 这个可以随便重启的进程做协调、holder 只负责持 PTY，职责更清楚，也和
//! herdr 的分工一致。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::protocol::{CONTROL, Frame, Kind};
use super::transport;

/// 等 holder 起来的最长时间。
const HOLDER_STARTUP: Duration = Duration::from_secs(5);

/// 拉起后重试连接的间隔。
const CONNECT_RETRY: Duration = Duration::from_millis(50);

/// 一个 holder 的身份。握手时由 holder 自报。
///
/// `build` 是**同一台机器上**的可执行文件指纹：core 与 holder 来自同一份
/// 二进制时必须相等。旧 holder 没有这个字段，按 `build == ""` 处理；它的
/// 终端仍然接管，但新终端不会再交给它。
#[derive(Clone, Debug, Default)]
pub struct HolderInfo {
    pub socket: PathBuf,
    pub instance: String,
    pub build: String,
    pub pid: u32,
    /// 与本 core 同一构建且没有在 drain：新终端只交给它。
    pub current: bool,
    pub draining: bool,
}

/// 与一个 holder 的连接。
///
/// 每条 core→holder 连接承载该 holder 下的所有终端。多个 holder 并存时，
/// 地址 → holder 的映射由 core 维护（全局 [`HolderSet`]）。
pub struct HolderClient {
    info: HolderInfo,
    /// 连接期间被要求 drain。`info.draining` 只是握手时的初始状态。
    draining: std::sync::atomic::AtomicBool,
    /// 待写帧的队列（由专用写线程消费）。
    ///
    /// # 为什么不在调用方线程直接写
    ///
    /// 旧实现是 `Mutex<BufWriter>` + 调用方持锁 `write_to`，而 `write_to`
    /// 结尾会 `flush()`。这带来两个问题：
    ///
    /// 1. **调用方是 core 的连接读线程**——它一边等着读 UI 发来的滚轮/按键，
    ///    一边同步往 holder 写。socket 一卡（holder 正在忙、内核缓冲满），
    ///    这条线程就停住，**后续所有输入**都排在它后面。
    /// 2. 每帧一次 `flush` 就是一次系统调用；滚轮是高频事件，一次滚动几十次
    ///    写，光 syscall 就够掉帧。
    ///
    /// 现在与 GUI→core 用同一套分工：投递进无界队列，写线程负责真正写出去。
    /// 投递永不阻塞调用方。
    outbox: async_channel::Sender<Frame>,
    /// holder 控制回复的分发表：请求 id → 该请求的等待者。
    ///
    /// # 为什么不能用共享队列
    ///
    /// 旧实现是一个共享的 `incoming` 接收端，`call` 从里面抢回复、**id 不
    /// 匹配就直接丢弃**，而且用的是**没有超时**的 `recv_blocking()`。于是：
    ///
    /// - 并发两个 call（打开窗口时 `get`/`list`/`attach` 确实是并发的）时，
    ///   B 把 A 的回复吃掉并丢掉，A 永远等不到；
    /// - `recv_blocking()` 没有超时，A 会**永久阻塞在 core 的连接线程上**。
    ///
    /// 后果正是用户报的那个现象：关掉窗口再重开，终端视图拿不到 `attach`
    /// 回复 → 不登记路由 → 数据全进 `pending` → 界面冻在最后一屏。
    ///
    /// 现在按 id 分发，并给每个等待者一个带超时的等待，谁也吃不掉谁的。
    pending_replies: Arc<Mutex<std::collections::HashMap<u64, std::sync::mpsc::Sender<Frame>>>>,
    /// 与 holder 的连接是否已断。
    closed: Arc<std::sync::atomic::AtomicBool>,
    /// holder 的 channel → 转发目标与登记前缓冲。
    ///
    /// 路由表与 `pending` 共用一把锁：登记路由、补发 pending、写入 held
    /// 必须是同一个原子步骤，否则 reader 线程可能把更新的帧排在旧快照前，
    /// 或把旧快照排到新输出后面。
    routes: Arc<Mutex<RouteTable>>,
}

impl HolderClient {
    pub fn info(&self) -> &HolderInfo {
        &self.info
    }

    pub fn socket(&self) -> &Path {
        &self.info.socket
    }

    pub fn is_current(&self) -> bool {
        self.info.current && !self.draining.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// 一条 holder channel 的转发目标。
struct Route {
    /// 目标连接的出帧队列。
    tx: async_channel::Sender<Frame>,
    /// 目标连接的本地 channel 号（改写后用它）。
    ///
    /// 两端的 channel 号各自独立编号：holder 那条连接从它自己的
    /// `next_channel` 取值，而 GUI 连接从 1 递增。转发时必须改写，
    /// 否则 GUI 的路由表里找不到这个号。
    local_channel: u32,
    /// 还没开闸时攒下的帧（见 [`HolderClient::resume`]）。
    ///
    /// `attach` 时先压住数据，等回复写出去之后再放行：客户端必须先拿到
    /// channel 号才能登记路由，提前收到数据只能靠它自己缓冲（有上限，
    /// 超限就得丢，丢了就要重新对齐）。
    held: Vec<Frame>,
    /// `held` 中已攒的 payload 字节数，用于按 [`MAX_PENDING`] 封顶。
    held_bytes: usize,
    /// 是否还在压着。
    paused: bool,
    /// 开闸用的全局唯一票据。
    ///
    /// **不能用 `local_channel` 代替**：它是每条 GUI 连接**各自**从 1 开始
    /// 编号的。两个窗口同时挂着各自的 t1 时，两条连接的 local channel 都是
    /// 1，按它匹配就会把别人的数据流一起开闸（或者反过来，自己的没开）。
    /// 这类错配的结果是"某个窗口的终端永久收不到数据"。
    ticket: u64,
}

impl Route {
    /// 暂停期间按字节上限压入一帧；超限时整段清空，避免截断转义序列或无界涨内存。
    fn push_held(&mut self, frame: Frame) {
        let len = frame.payload.len();
        if self.held_bytes + len <= MAX_PENDING {
            self.held_bytes += len;
            self.held.push(frame);
        } else {
            log::warn!(
                "channel {} 暂停期间积压超过 {MAX_PENDING} 字节，丢弃整段等待重绘",
                self.local_channel
            );
            self.held.clear();
            self.held_bytes = 0;
        }
    }
}

/// 全局唯一的开闸票据。
static NEXT_TICKET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_ticket() -> u64 {
    NEXT_TICKET.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// 路由登记之前到达的一批帧。
///
/// **必须整帧保留，不能只留 payload**：`Kind::Meta` 与 `Kind::Data` 走
/// 同一条 channel，语义完全不同。只留字节的话，一条早到的 `Meta` 会
/// 被当成终端输出补发，VT 里于是直接画出 `{"foreground":...}` 这段 JSON。
#[derive(Default)]
struct Pending {
    frames: Vec<Frame>,
    /// 已攒的 payload 字节数（`MAX_PENDING` 只按它算）。
    bytes: usize,
}

/// 路由表与登记前缓冲。两者必须在同一把锁下变更，否则 reader 线程会在
/// “登记路由”和“搬 pending”之间插入新帧，导致快照顺序错乱。
#[derive(Default)]
struct RouteTable {
    routes: std::collections::HashMap<u32, Route>,
    pending: std::collections::HashMap<u32, Pending>,
}

/// 单个 channel 在登记前或暂停期间最多攒多少字节。
///
/// 与 `client::MAX_PENDING`（16 MiB）对齐：最坏情况的 `attach_paint` 包含
/// 2000 行回滚外加 8 MiB `KITTY_REPLAY_BUDGET` 图像重放，旧的 8 MiB 上限
/// 会在高像素重放时把整段快照误判为超限并丢弃。
const MAX_PENDING: usize = 16 * 1024 * 1024;

/// core 见到的全部 holder。
///
/// herdr 的模型：新旧 holder 同时存在。新终端只交给与当前 core 同 build 的
/// holder；旧 holder 继续服务它手里的终端，直到那些终端结束。这样 core 升级
/// 不会杀掉任何程序，同时新终端能用上新协议（前台程序、agent 状态、回滚等）。
#[derive(Default)]
struct HolderSet {
    clients: Vec<Arc<HolderClient>>,
    by_address: std::collections::HashMap<String, Arc<HolderClient>>,
    next_address: u64,
}

/// 全局 holder 表。`None` 表示还没扫描过。
static HOLDERS: Mutex<Option<HolderSet>> = Mutex::new(None);
/// 扫描/接管只做一次；start 有自己的锁，避免并发拉起两个同 build holder。
static ADOPTING: Mutex<()> = Mutex::new(());
static STARTING: Mutex<()> = Mutex::new(());
static ADOPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn holders_guard() -> std::sync::MutexGuard<'static, Option<HolderSet>> {
    HOLDERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn current_in_set() -> Option<Arc<HolderClient>> {
    holders_guard()
        .as_ref()?
        .clients
        .iter()
        .find(|client| client.is_current() && !client.is_closed())
        .cloned()
}

fn snapshot_clients() -> Vec<Arc<HolderClient>> {
    holders_guard()
        .as_ref()
        .map(|set| set.clients.clone())
        .unwrap_or_default()
}

/// 当前活跃的 holder 连接数（只读快照，不触发扫描或重连）。
pub fn active_holder_count() -> usize {
    holders_guard()
        .as_ref()
        .map(|set| set.clients.iter().filter(|c| !c.is_closed()).count())
        .unwrap_or(0)
}

/// core 当前已知的活跃 holder 终端地址数（只读快照，不触发 RPC）。
pub fn tracked_terminal_count() -> usize {
    holders_guard()
        .as_ref()
        .map(|set| set.by_address.values().filter(|c| !c.is_closed()).count())
        .unwrap_or(0)
}

/// 清理已关闭的 holder 连接，并将指向旧连接的地址表重链到同 `(socket, instance)` 的存活连接。
fn prune_closed_in_set(set: &mut HolderSet) {
    set.clients.retain(|client| !client.is_closed());
    let live: std::collections::HashMap<(PathBuf, String), Arc<HolderClient>> = set
        .clients
        .iter()
        .map(|client| {
            (
                (client.info.socket.clone(), client.info.instance.clone()),
                client.clone(),
            )
        })
        .collect();
    set.by_address.retain(|_, client| {
        if !client.is_closed() {
            return true;
        }
        if let Some(fresh) = live.get(&(client.info.socket.clone(), client.info.instance.clone())) {
            *client = fresh.clone();
            true
        } else {
            false
        }
    });
}

fn prune_closed() {
    let closed: Vec<(String, PathBuf)> = {
        let guard = holders_guard();
        let Some(set) = guard.as_ref() else {
            return;
        };
        set.clients
            .iter()
            .filter(|client| client.is_closed())
            .map(|client| (client.info.instance.clone(), client.info.socket.clone()))
            .collect()
    };

    // 连接断开但 holder 进程还活着（socket 仍在）：尝试重新握手接管，
    // 相当于 herdr 的 holder relink。已挂接的 GUI 已经收到 `Kind::Lost`
    // 并会重新 attach；只要按地址映射换到新连接即可。失败的旧连接交给
    // 下面统一清理。
    if !closed.is_empty() {
        let mut replacements = Vec::new();
        for (instance, socket) in closed {
            if !socket.exists() {
                continue;
            }
            match connect_existing_holder(&socket) {
                Ok(reconnected) => {
                    log::info!(
                        "重新连接 holder: socket={} instance={}",
                        socket.display(),
                        reconnected.info.instance
                    );
                    replacements.push((instance, Arc::new(reconnected)));
                }
                Err(error) => {
                    log::debug!(
                        "无法重新连接 holder {}（{}）: {error}",
                        socket.display(),
                        instance
                    );
                }
            }
        }
        if !replacements.is_empty() {
            let mut guard = holders_guard();
            if let Some(set) = guard.as_mut() {
                for (old_instance, fresh) in replacements {
                    let Some(pos) = set.clients.iter().position(|client| {
                        client.info.instance == old_instance && client.is_closed()
                    }) else {
                        continue;
                    };
                    set.clients[pos] = fresh.clone();
                    for holder in set.by_address.values_mut() {
                        if holder.info.instance == old_instance {
                            *holder = fresh.clone();
                        }
                    }
                }
            }
        }
    }

    let mut guard = holders_guard();
    let Some(set) = guard.as_mut() else {
        return;
    };
    prune_closed_in_set(set);
}

/// 接管运行时目录里所有还活着的 holder。
///
/// core 启动时调用一次，且必须在接受 GUI 连接之前完成：GUI 恢复会话时会
/// 立刻按地址 `attach`，地址到 holder 的映射必须先建立好。
pub fn adopt_all() -> std::io::Result<()> {
    let _adopting = ADOPTING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if ADOPTED.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(());
    }

    let mut clients: Vec<Arc<HolderClient>> = Vec::new();
    for socket in super::holder_socket_candidates() {
        if !socket.exists() {
            continue;
        }
        match connect_existing_holder(&socket) {
            Ok(client) => {
                log::info!(
                    "接管 holder: socket={} instance={} pid={} build={} current={}",
                    socket.display(),
                    client.info.instance,
                    client.info.pid,
                    if client.info.build.is_empty() {
                        "legacy"
                    } else {
                        client.info.build.as_str()
                    },
                    client.info.current
                );
                clients.push(Arc::new(client));
            }
            Err(error) => {
                log::warn!("无法接管 holder {}: {error}", socket.display());
                remove_stale_holder_files(&socket, &error);
            }
        }
    }

    let mut seen = std::collections::HashSet::new();
    {
        let mut guard = holders_guard();
        let set = guard.get_or_insert_with(HolderSet::default);
        for client in clients {
            if seen.insert(client.info.instance.clone()) {
                set.clients.push(client);
            }
        }
    }

    // 同一个 build 只保留一个 current；多余的让它 drain，只服务已有终端。
    let snapshot = snapshot_clients();
    let mut kept_current = false;
    for client in snapshot {
        if client.is_current() {
            if kept_current {
                client.send_drain();
            } else {
                kept_current = true;
            }
        } else {
            // 旧 build / 已在 drain：接管它的终端，但不再给它新终端。
            client.send_drain();
        }
    }

    if !kept_current {
        start_current_holder()?;
    }
    refresh_addresses();
    ADOPTED.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

fn connect_existing_holder(socket: &Path) -> std::io::Result<HolderClient> {
    let stream = transport::connect(socket)?;
    HolderClient::from_stream(stream, socket.to_path_buf())
}

/// 只清真正“没有监听者”的残留文件。
///
/// 连接被拒绝说明进程已经不在；权限错误、超时等则可能是活着的 holder
/// 暂时忙，绝不能删它的 socket 把终端变成孤儿。
fn remove_stale_holder_files(socket: &Path, error: &std::io::Error) {
    if error.kind() != std::io::ErrorKind::ConnectionRefused
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return;
    }
    let _ = std::fs::remove_file(socket);
    let _ = std::fs::remove_file(socket.with_extension("pid"));
    let _ = std::fs::remove_file(super::token_path_for(socket));
}

/// 取（必要时拉起）当前 build 的 holder。
pub fn current_holder() -> Option<Arc<HolderClient>> {
    prune_closed();
    if let Some(client) = current_in_set() {
        return Some(client);
    }
    match start_current_holder() {
        Ok(client) => Some(client),
        Err(error) => {
            log::error!("无法启动当前 build 的 holder: {error}");
            None
        }
    }
}

fn start_current_holder() -> std::io::Result<Arc<HolderClient>> {
    let _starting = STARTING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    prune_closed();
    if let Some(client) = current_in_set() {
        return Ok(client);
    }

    let socket = super::new_holder_socket_path();
    spawn_holder(&socket)?;
    let deadline = Instant::now() + HOLDER_STARTUP;
    let mut last = None;
    loop {
        match connect_existing_holder(&socket) {
            Ok(client) => {
                let client = Arc::new(client);
                if !client.info.current {
                    client.send_drain();
                    return Err(std::io::Error::other(format!(
                        "新 holder 的 build {} 与 core {} 不一致",
                        client.info.build,
                        super::identity::build_id()
                    )));
                }
                {
                    let mut guard = holders_guard();
                    let set = guard.get_or_insert_with(HolderSet::default);
                    if !set
                        .clients
                        .iter()
                        .any(|item| item.info.instance == client.info.instance)
                    {
                        set.clients.push(client.clone());
                    }
                }
                log::info!(
                    "新 holder 已就绪: socket={} instance={} pid={}",
                    socket.display(),
                    client.info.instance,
                    client.info.pid
                );
                return Ok(client);
            }
            Err(error) if Instant::now() < deadline => {
                last = Some(error);
                std::thread::sleep(CONNECT_RETRY);
            }
            Err(error) => {
                return Err(last.unwrap_or(error));
            }
        }
    }
}

/// 拉起 `deepcore --holder --socket <path>`。
fn spawn_holder(socket: &Path) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    // macOS 上优先用 GUI 内嵌的 `DeepHolder.app`：它与 core 来自同一份构建，
    // 但有自己的 bundle，活动监视器里能区分“谁在持 PTY”。找不到就退回 core
    // 自己的路径（同一个二进制，仍然可用）。
    let exe = super::platform::gui_holder_executable(&exe).unwrap_or_else(|| {
        log::debug!("未找到 DeepHolder.app，holder 复用 core 的可执行文件");
        exe
    });
    let socket_text = socket.to_string_lossy().into_owned();
    log::info!(
        "拉起 holder: {}（socket {}）",
        exe.display(),
        socket.display()
    );

    #[cfg(unix)]
    return super::launcher::spawn_detached(
        &exe,
        &[
            super::holder::HOLDER_FLAG,
            super::holder::HOLDER_SOCKET_FLAG,
            socket_text.as_str(),
        ],
        "holder",
    );

    #[cfg(windows)]
    {
        let mut command = std::process::Command::new(exe);
        command.args([
            super::holder::HOLDER_FLAG,
            super::holder::HOLDER_SOCKET_FLAG,
            socket_text.as_str(),
        ]);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        use std::os::windows::process::CommandExt as _;
        // `DETACHED_PROCESS` + `CREATE_NEW_PROCESS_GROUP`：不附着到 core 的
        // 控制台，也不接收 core 的控制台事件（Ctrl+C 之类）。
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        command.spawn()?;
        Ok(())
    }
}

/// 一条控制请求的结果以及处理它的 holder。
pub struct HolderCall {
    pub holder: Arc<HolderClient>,
    pub reply: Value,
}

/// 地址属于哪个 holder。
pub fn holder_for_address(address: &str) -> Option<Arc<HolderClient>> {
    prune_closed();
    holders_guard()
        .as_ref()?
        .by_address
        .get(address)
        .filter(|client| !client.is_closed())
        .cloned()
}

fn record_address(address: &str, holder: &Arc<HolderClient>) {
    let id = super::registry::parse_address_id(address);
    let mut guard = holders_guard();
    let set = guard.get_or_insert_with(HolderSet::default);
    match set.by_address.get(address) {
        Some(existing) if existing.info.instance != holder.info.instance => {
            log::warn!(
                "终端地址 {address} 同时出现在 holder {} 与 {}；保留先登记的那个",
                existing.info.instance,
                holder.info.instance
            );
        }
        _ => {
            set.by_address.insert(address.to_string(), holder.clone());
        }
    }
    if let Some(id) = id {
        // `saturating_add`：id 来自 holder 上报的地址，与 `registry` 那边同理，
        // 不能假设它一定小于 `u64::MAX`。
        set.next_address = set.next_address.max(id.saturating_add(1));
    }
}

fn forget_address(address: &str, holder: &Arc<HolderClient>) {
    let mut guard = holders_guard();
    if let Some(set) = guard.as_mut()
        && set
            .by_address
            .get(address)
            .is_some_and(|existing| existing.info.instance == holder.info.instance)
    {
        set.by_address.remove(address);
    }
}

fn record_list(reply: &Value, holder: &Arc<HolderClient>) {
    let Some(terminals) = reply.get("terminals").and_then(Value::as_array) else {
        return;
    };
    for terminal in terminals {
        if let Some(address) = terminal.get("address").and_then(Value::as_str) {
            record_address(address, holder);
        }
    }
}

/// 并发向多个活跃 holder 发送同一控制请求；单 holder 时直接当前线程执行，避免无谓建线程。
fn query_live_holders(
    clients: Vec<Arc<HolderClient>>,
    request: Value,
    timeout: Duration,
) -> Vec<(Arc<HolderClient>, std::io::Result<Value>)> {
    let live: Vec<Arc<HolderClient>> = clients
        .into_iter()
        .filter(|client| !client.is_closed())
        .collect();
    if live.len() <= 1 {
        return live
            .into_iter()
            .map(|client| {
                let res = client.call_timeout(request.clone(), timeout);
                (client, res)
            })
            .collect();
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = live
            .into_iter()
            .map(|client| {
                let req = request.clone();
                scope.spawn(move || {
                    let res = client.call_timeout(req, timeout);
                    (client, res)
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().ok())
            .collect()
    })
}

/// 向所有 holder 查一遍终端地址。返回是否有 holder 答上。
pub fn refresh_addresses() -> bool {
    let mut answered = false;
    for (client, result) in
        query_live_holders(snapshot_clients(), json!({"op": "list"}), Duration::from_secs(3))
    {
        match result {
            Ok(reply) if reply["ok"] == true => {
                record_list(&reply, &client);
                answered = true;
            }
            Ok(reply) => log::warn!(
                "holder {} 的 list 失败: {}",
                client.info.instance,
                reply["error"].as_str().unwrap_or("未知错误")
            ),
            Err(error) => log::warn!("holder {} 的 list 超时/断开: {error}", client.info.instance),
        }
    }
    answered
}

/// 把一条带 `address` 的请求交给正确的 holder。
///
/// 地址映射可能因为 holder 里刚 spawn、刚 reap 而短暂过期：遇到
/// `not_found` 时刷新一次映射并重试，避免把“映射旧了”误报成“终端没了”。
pub fn call_for_address(request: &Value) -> Option<HolderCall> {
    let address = request.get("address").and_then(Value::as_str)?.to_string();
    for attempt in 0..2 {
        let holder = if attempt == 0 {
            holder_for_address(&address)
        } else {
            refresh_addresses();
            holder_for_address(&address)
        };
        let Some(holder) = holder else {
            continue;
        };
        match holder.call(request.clone()) {
            Ok(reply) => {
                if reply["ok"] == true {
                    record_address(&address, &holder);
                    return Some(HolderCall { holder, reply });
                }
                if reply["kind"].as_str() == Some("not_found") {
                    forget_address(&address, &holder);
                    if attempt == 0 {
                        continue;
                    }
                }
                return Some(HolderCall { holder, reply });
            }
            Err(error) => {
                log::warn!(
                    "向 holder {} 发送 {} 失败: {error}",
                    holder.info.instance,
                    request.get("op").and_then(Value::as_str).unwrap_or("?")
                );
            }
        }
    }
    None
}

/// 起一个新终端。地址由 core 统一分配，避免多个 holder 各自从 `t1` 开始。
///
/// 两次尝试复用**同一个地址**：如果第一次 `spawn` 已经成功、只是回复在
/// 半路丢失，第二次用新地址重试会在 holder 里凭空多出一个没人看的
/// shell；沿用同一地址时 holder 会返回已有终端。
pub fn spawn(request: &Value) -> Option<HolderCall> {
    let address = allocate_address();
    for _ in 0..2 {
        let holder = current_holder()?;
        let mut request = request.clone();
        request["address"] = json!(address);
        match holder.call(request) {
            Ok(reply) => {
                if reply["ok"] == true
                    && let Some(address) = reply["address"].as_str()
                {
                    record_address(address, &holder);
                }
                return Some(HolderCall { holder, reply });
            }
            Err(error) => {
                log::warn!("holder {} 创建终端失败: {error}", holder.info.instance);
            }
        }
    }
    None
}

fn allocate_address() -> String {
    prune_closed();
    let mut guard = holders_guard();
    let set = guard.get_or_insert_with(HolderSet::default);
    allocate_address_in_set(set)
}

fn allocate_address_in_set(set: &mut HolderSet) -> String {
    const MAX_PROBES: usize = 1024;
    for _ in 0..MAX_PROBES {
        let id = set.next_address.max(1);
        // 回绕到 1 而不是 `saturating_add(1)`：若某 holder 上报了 `tffffffffffffffff`，
        // `saturating_add` 会让 `next_address` 永远停在 `u64::MAX` 并在查重循环中死锁。
        set.next_address = if id == u64::MAX { 1 } else { id + 1 };
        let address = format!("t{id:x}");
        let occupied = set
            .by_address
            .get(&address)
            .is_some_and(|client| !client.is_closed());
        if !occupied {
            return address;
        }
    }
    // 极端碰撞兜底：退回随机十六进制后缀，保证必然终止。
    format!("t{}", &uuid::Uuid::new_v4().simple().to_string()[..16])
}

/// 合并所有 holder 的终端清单。
pub fn list_all() -> Option<Value> {
    prune_closed();
    if snapshot_clients().is_empty() && current_holder().is_none() {
        return None;
    }
    let mut terminals = Vec::new();
    let mut answered = false;
    for (client, result) in
        query_live_holders(snapshot_clients(), json!({"op": "list"}), Duration::from_secs(5))
    {
        match result {
            Ok(reply) if reply["ok"] == true => {
                answered = true;
                record_list(&reply, &client);
                if let Some(items) = reply.get("terminals").and_then(Value::as_array) {
                    terminals.extend(items.iter().cloned());
                }
            }
            Ok(reply) => log::warn!(
                "holder {} 的 list 失败: {}",
                client.info.instance,
                reply["error"].as_str().unwrap_or("未知错误")
            ),
            Err(error) => log::warn!("holder {} 的 list 超时/断开: {error}", client.info.instance),
        }
    }
    if !answered {
        return None;
    }
    terminals.sort_by(|left, right| {
        left.get("address")
            .and_then(Value::as_str)
            .cmp(&right.get("address").and_then(Value::as_str))
    });
    Some(json!({"ok": true, "terminals": terminals}))
}

/// 清扫所有 holder 里已结束的终端。
pub fn reap_all() -> Vec<String> {
    let mut removed = Vec::new();
    for (client, result) in
        query_live_holders(snapshot_clients(), json!({"op": "reap"}), Duration::from_secs(5))
    {
        match result {
            Ok(reply) if reply["ok"] == true => {
                if let Some(items) = reply.get("removed").and_then(Value::as_array) {
                    for item in items.iter().filter_map(Value::as_str) {
                        forget_address(item, &client);
                        removed.push(item.to_string());
                    }
                }
            }
            Ok(_) => {}
            Err(error) => log::warn!("holder {} 的 reap 失败: {error}", client.info.instance),
        }
    }
    removed
}

/// 一次 holder 控制调用的登记清理守卫。
///
/// `call_timeout` 登记等待者之后，无论走哪条退出路径都必须把它摘掉：
/// 正常回复由 reader 线程 `remove`，超时/发送失败/连接断开由这里的
/// `Drop` 兜底（再摘一次是幂等的）。
struct PendingHolderReply {
    map: Arc<Mutex<std::collections::HashMap<u64, std::sync::mpsc::Sender<Frame>>>>,
    id: u64,
}

impl Drop for PendingHolderReply {
    fn drop(&mut self) {
        if let Ok(mut replies) = self.map.lock() {
            replies.remove(&self.id);
        }
    }
}

impl HolderClient {
    fn from_stream(stream: transport::Stream, socket: PathBuf) -> std::io::Result<Self> {
        let read_stream = transport::try_clone(&stream)?;
        // 握手失败时用它半关闭连接，让持有 read_stream 的 reader 线程收到
        // EOF 并退出，而不是永久阻塞。
        let abort_stream = transport::try_clone(&stream)?;
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = closed.clone();
        let pending_replies: Arc<
            Mutex<std::collections::HashMap<u64, std::sync::mpsc::Sender<Frame>>>,
        > = Arc::default();
        let reader_replies = pending_replies.clone();
        // 路由与 pending 共用一把锁，保证登记路由/补发的原子性。
        let routes: Arc<Mutex<RouteTable>> = Arc::default();
        let reader_routes = routes.clone();

        std::thread::Builder::new()
            .name("holder-reader".into())
            .spawn(move || {
                let mut reader = std::io::BufReader::new(read_stream);
                loop {
                    match super::protocol::read_frame(&mut reader) {
                        Ok(Some(frame)) => {
                            if frame.channel == CONTROL {
                                // 按 id 只喂给等它的那一个 call。
                                //
                                // **兼容旧 holder**：早期版本（以及 11 月 16 日
                                // 之前构建的所有版本）的 hello 回复不带 `id`。
                                // 新 core 若严格要求 id，就会在握手时把手上一份
                                // 正在跑的旧 holder 判成"连接断开"——而它持有
                                // 用户的终端，绝不能因此被抛弃。
                                //
                                // 兜底策略：回复没有 id 时交给唯一等待者（或最早
                                // 登记的那个）。控制面是低频请求，同一时刻通常只有
                                // 一个在等；即使并发，最坏结果是某次请求拿到别家的
                                // 回复并被上层判为无效字段，而不是整条连接不可用。
                                let parsed = serde_json::from_slice::<Value>(&frame.payload).ok();
                                let id = parsed
                                    .as_ref()
                                    .and_then(|v| v.get("id").and_then(Value::as_u64));
                                let waiter = {
                                    let mut replies = reader_replies
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    match id {
                                        Some(id) => replies.remove(&id),
                                        None => {
                                            // 取最早登记的一个（HashMap 无序，
                                            // 用最小 id 保证确定性）。
                                            let key = replies.keys().min().copied();
                                            key.and_then(|k| replies.remove(&k))
                                        }
                                    }
                                };
                                if let Some(tx) = waiter {
                                    let _ = tx.send(frame);
                                } else {
                                    log::debug!("收到无人等待的 holder 控制回复，丢弃");
                                }
                                continue;
                            }
                            let channel = frame.channel;
                            // 就地改写 channel 号并转发。
                            //
                            // 这一步以前在每条 attach 各自的 relay 线程里做；
                            // 现在直接在这里做，见 `HolderClient::routes` 的说明。
                            // 就地改写 channel 号并转发；**压着的时候先攒起来**。
                            enum Action {
                                Send(async_channel::Sender<Frame>, Frame),
                                Hold,
                            }
                            let kind = frame.kind;
                            let payload = frame.payload;
                            let action = {
                                let mut table = reader_routes
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                match table.routes.get_mut(&channel) {
                                    Some(route) if route.paused => {
                                        // 还没开闸（attach 的回复还在路上）：
                                        // 按字节上限攒着，等 `resume` 按序放行。
                                        route.push_held(Frame::new(
                                            route.local_channel,
                                            kind,
                                            payload,
                                        ));
                                        Action::Hold
                                    }
                                    Some(route) => Action::Send(
                                        route.tx.clone(),
                                        Frame::new(route.local_channel, kind, payload),
                                    ),
                                    None => {
                                        let buf = table.pending.entry(channel).or_default();
                                        // 上限保护：没人来认领的 channel 不该
                                        // 无限吃内存（正常会在毫秒内被取走）。
                                        if buf.bytes + payload.len() <= MAX_PENDING {
                                            buf.bytes += payload.len();
                                            buf.frames.push(Frame::new(channel, kind, payload));
                                        }
                                        Action::Hold
                                    }
                                }
                            };
                            match action {
                                Action::Send(tx, f) => {
                                    if tx.try_send(f).is_err() {
                                        reader_routes
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .routes
                                            .remove(&channel);
                                    }
                                }
                                Action::Hold => {}
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            log::debug!("与 holder 的连接断开: {e}");
                            break;
                        }
                    }
                }
                let lost: Vec<(async_channel::Sender<Frame>, Frame)> = {
                    let mut table = reader_routes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let lost = table
                        .routes
                        .values()
                        .map(|route| {
                            (
                                route.tx.clone(),
                                Frame::new(
                                    route.local_channel,
                                    Kind::Lost,
                                    b"{\"reason\":\"holder_lost\"}".to_vec(),
                                ),
                            )
                        })
                        .collect();
                    table.routes.clear();
                    table.pending.clear();
                    lost
                };
                for (tx, frame) in lost {
                    let _ = tx.try_send(frame);
                }
                reader_replies
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            })?;

        // 写线程：独占 socket 写端。见 `outbox` 字段的说明。
        let (out_tx, out_rx) = async_channel::unbounded::<Frame>();
        {
            let mut buf = std::io::BufWriter::new(stream);
            let closed_flag = closed.clone();
            let pending_replies_for_writer = pending_replies.clone();
            std::thread::Builder::new()
                .name("holder-writer".into())
                .spawn(move || {
                    while let Ok(frame) = out_rx.recv_blocking() {
                        if frame.write_buffered(&mut buf).is_err() {
                            break;
                        }
                        let mut failed = false;
                        for _ in 0..63 {
                            match out_rx.try_recv() {
                                Ok(next) => {
                                    if next.write_buffered(&mut buf).is_err() {
                                        failed = true;
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        if failed || std::io::Write::flush(&mut buf).is_err() {
                            break;
                        }
                    }
                    let _ = std::io::Write::flush(&mut buf);
                    pending_replies_for_writer
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                    closed_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                })
                // 创建失败必须上报：否则 `send` 在一个没有消费者的无界
                // 队列上永远返回 `Ok`，而每次 `call_timeout` 都要白等满
                // 10 秒才发现没人回。
                .map_err(|e| std::io::Error::other(format!("无法启动 holder 写线程: {e}")))?;
        }

        let mut client = Self {
            info: HolderInfo {
                socket: socket.clone(),
                ..HolderInfo::default()
            },
            draining: std::sync::atomic::AtomicBool::new(false),
            outbox: out_tx,
            pending_replies,
            closed,
            routes,
        };
        client.info = match client.handshake(&socket) {
            Ok(info) => info,
            Err(error) => {
                let _ = transport::shutdown_both(&abort_stream);
                return Err(error);
            }
        };
        client.info.current = holder_is_current(&client.info.build, client.info.draining);
        client
            .draining
            .store(client.info.draining, std::sync::atomic::Ordering::SeqCst);
        Ok(client)
    }

    /// 与 holder 完成鉴权握手。
    ///
    /// holder 与 core 各有一份 token（见 `token_path_for`）；这里读 holder
    /// 的那份。漏掉这一步时，后续每条请求都会被服务端拒掉，而表面上
    /// 连接是"成功"的——最初的表现就是"spawn 说成功，holder 里却没有"。
    fn handshake(&self, socket: &Path) -> std::io::Result<HolderInfo> {
        let token = super::read_token_for(socket).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("读不到 holder token: {e}"),
            )
        })?;
        let request = json!({
            "id": 0,
            "op": "hello",
            "token": token,
            "protocol": super::protocol::PROTOCOL_VERSION,
        });
        // 先登记 id=0 的等待者，再发请求（回复可能来得比登记更早）。
        let (tx, rx) = std::sync::mpsc::channel::<Frame>();
        self.pending_replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(0, tx);
        // 和其它 call 一样加清理守卫：超时/失败时摘掉 id=0，避免僵尸等待者
        // 抢走后续不带 id 的旧 holder 回复。
        let _pending = PendingHolderReply {
            map: self.pending_replies.clone(),
            id: 0,
        };
        self.send(Frame::json(serde_json::to_vec(&request)?))?;

        match rx.recv_timeout(HOLDER_STARTUP) {
            Ok(frame) => {
                let reply: Value = serde_json::from_slice(&frame.payload).unwrap_or(Value::Null);
                if reply["ok"] != true {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "holder 拒绝了鉴权",
                    ));
                }
                // **与 GUI↔core 不同：holder 的版本不匹配只警告，不拒绝。**
                //
                // holder 是 PTY 的父进程，它手上的终端进程全靠它活着。为了
                // 一次版本差异把它踢掉，等于把用户正在跑的编译、编辑器一起
                // 杀掉——而版本差异只影响 `attach` 的可选字段（history /
                // 图像回放），不影响帧格式与终端存活。
                //
                // 代价说清楚：旧 holder 会静默忽略 `history` 与图像回放，
                // 即"重连后没有回滚/图片"。这条警告就是排查该现象的唯一
                // 线索，因此必须写明。
                let holder_protocol = reply
                    .get("protocol")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32)
                    .unwrap_or(1);
                if holder_protocol != super::protocol::PROTOCOL_VERSION {
                    log::warn!(
                        "holder 协议版本为 {holder_protocol}、本进程为 {}：\
                         终端仍按旧 holder 继续运行（它持有 PTY，不能为了升级\
                         把它结束掉），但重连时不会恢复回滚与 kitty 图像。\
                         等所有终端退出后重启 deepterm 即可恢复正常。",
                        super::protocol::PROTOCOL_VERSION
                    );
                }
                let mut info = HolderInfo {
                    socket: socket.to_path_buf(),
                    instance: reply
                        .get("generation")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| {
                            socket
                                .file_stem()
                                .map(|stem| stem.to_string_lossy().into_owned())
                        })
                        .unwrap_or_default(),
                    build: reply
                        .get("build")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    pid: reply
                        .get("pid")
                        .and_then(Value::as_u64)
                        .and_then(|pid| u32::try_from(pid).ok())
                        .unwrap_or(0),
                    current: false,
                    draining: reply
                        .get("draining")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                if info.instance.is_empty() {
                    info.instance = info.socket.display().to_string();
                }
                Ok(info)
            }
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "鉴权时与 holder 的连接断开",
            )),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 告诉 holder：不要再接新终端，把现有终端跑完即可退出。
    ///
    /// 旧 holder 不认识这个 op，只会回一条错误；那不影响它继续服务已有
    /// 终端，core 也不会再向它发 spawn。
    pub fn send_drain(&self) {
        self.draining
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Err(error) = self.call_timeout(json!({"op": "drain"}), Duration::from_secs(2)) {
            log::debug!("向 holder {} 发送 drain 失败: {error}", self.info.instance);
        }
    }

    /// 登记一条 holder channel 的转发目标。
    ///
    /// holder 会在回复 `attach` 之前就把整屏快照推过来，所以登记之前到达
    /// 的帧必须补发（见 `pending`）。补发必须在返回前完成：调用方拿到回执
    /// 就立刻开始收数据，晚一步那份快照会被排到新输出后面，画面顺序就反了。
    pub fn register_route(
        &self,
        holder_channel: u32,
        local_channel: u32,
        tx: async_channel::Sender<Frame>,
        paused: bool,
    ) -> u64 {
        let ticket = next_ticket();
        let mut table = self
            .routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // 搬运 pending 与插入路由在同一把锁里完成：否则 reader 线程可能在
        // 两步之间把新帧塞进新路由的 held，或让更早的 pending 落到新帧后。
        let buffered = table.pending.remove(&holder_channel);
        let mut held = Vec::new();
        let mut held_bytes = 0usize;
        if let Some(pending) = buffered {
            if paused {
                held_bytes = pending.bytes;
                held.extend(
                    pending
                        .frames
                        .into_iter()
                        .map(|f| Frame::new(local_channel, f.kind, f.payload)),
                );
            } else {
                log::debug!(
                    "补发 {holder_channel} 的 {} 字节（登记前到达）",
                    pending.bytes
                );
                for frame in pending.frames {
                    let _ = tx.try_send(Frame::new(local_channel, frame.kind, frame.payload));
                }
            }
        }
        table.routes.insert(
            holder_channel,
            Route {
                tx,
                local_channel,
                held,
                held_bytes,
                paused,
                ticket,
            },
        );
        drop(table);
        ticket
    }

    /// 剔除一条转发路由（不发请求）。
    ///
    /// 与 [`Self::resume`] 一样按 **holder 的** channel 号索引——那是路由表
    /// 的键，不是对端的本地编号。
    pub fn drop_route(&self, holder_channel: u32) {
        let mut table = self
            .routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        table.routes.remove(&holder_channel);
        table.pending.remove(&holder_channel);
    }

    /// 开闸：把压住的帧按序发出去。
    ///
    /// 参数是 [`Self::register_route`] 返回的**票据**，不是 channel 号——
    /// 后者在每条连接内独立编号，按它匹配会误伤别的连接。
    pub fn resume(&self, tickets: Vec<u64>) {
        if tickets.is_empty() {
            return;
        }
        // 在持有路由表锁期间放行 held：一旦把 paused 置 false，reader 线程
        // 就会开始把新帧直接投给 tx；如果先解锁再发 held，新帧会抢在旧帧
        // 前面，画面顺序被打乱。
        let mut table = self
            .routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut dropped = Vec::new();
        for (&holder_channel, route) in table.routes.iter_mut() {
            if !route.paused || !tickets.contains(&route.ticket) {
                continue;
            }
            route.paused = false;
            route.held_bytes = 0;
            let held = std::mem::take(&mut route.held);
            if held.is_empty() {
                continue;
            }
            let total: usize = held.iter().map(|f| f.payload.len()).sum();
            log::info!("开闸 channel {}：放行 {total} 字节", route.local_channel);
            for frame in held {
                if route.tx.try_send(frame).is_err() {
                    dropped.push(holder_channel);
                    break;
                }
            }
        }
        for channel in dropped {
            table.routes.remove(&channel);
        }
    }

    /// 发一帧给 holder。
    pub fn send(&self, frame: Frame) -> std::io::Result<()> {
        // 只投递，不等写线程：调用方是连接读线程，绝不能阻塞在 socket 上。
        self.outbox
            .try_send(frame)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "holder 写线程已退出"))
    }

    /// 控制面调用。
    pub fn call(&self, request: Value) -> std::io::Result<Value> {
        self.call_timeout(request, Duration::from_secs(10))
    }

    /// 带超时的控制面调用。
    pub fn call_timeout(&self, request: Value, timeout: Duration) -> std::io::Result<Value> {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut request = request;
        if let Some(obj) = request.as_object_mut() {
            obj.insert("id".into(), json!(id));
        }
        // 登记 id → 等待者，然后带超时地等。见 `pending_replies` 的说明：
        // 共享队列 + id 不匹配就丢弃的旧写法会让并发 call 互相吞回复，
        // 而且 `recv_blocking` 没有超时会**永久卡住 core 的连接线程**。
        //
        // **每条退出路径都要摘掉登记**（守卫的 `Drop` 负责）：超时、发送
        // 失败、读线程已退出都会走到这里。以前只在读到回复时由 reader
        // `remove`，于是"holder 卡住 + 周期性的 list/reap"会让这张表
        // 无界增长，每个僵尸条目还 pin 着一个 `Sender`。
        let (tx, rx) = std::sync::mpsc::channel::<Frame>();
        self.pending_replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, tx);
        let _pending = PendingHolderReply {
            map: self.pending_replies.clone(),
            id,
        };
        self.send(Frame::json(serde_json::to_vec(&request)?))?;

        match rx.recv_timeout(timeout) {
            Ok(frame) => {
                let reply: Value = serde_json::from_slice(&frame.payload).unwrap_or(Value::Null);
                Ok(reply)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "holder 没有回复",
            )),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "与 holder 的连接已断开",
            )),
        }
    }

    /// 单元测试用的空连接：没有读/写线程，只用来验证路由表。
    #[cfg(test)]
    pub fn for_tests() -> Self {
        let (outbox, _) = async_channel::unbounded();
        Self {
            info: HolderInfo::default(),
            draining: std::sync::atomic::AtomicBool::new(false),
            outbox,
            pending_replies: Arc::default(),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            routes: Arc::default(),
        }
    }
}

/// 一个 holder 是否有资格接收新终端。
///
/// 旧 holder 的 hello 没有 `build`，空串必须判为旧构建。只按版本号判是不
/// 够的：本地构建、开发构建和补丁版都可能共享 `0.1.0`，Herdr 也因此用
/// 二进制 build id 而不是版本号。
fn holder_is_current(build: &str, draining: bool) -> bool {
    !build.is_empty() && build == super::identity::build_id() && !draining
}

#[cfg(test)]
mod tests {
    use super::super::protocol::Kind;
    use super::*;

    /// **登记前到达的帧必须保留帧类型。**
    ///
    /// 回归价值：`attach` 的整屏快照总在回复之前到达，所以需要一个登记前的
    /// 缓冲。缓冲若只留 payload 字节，`Kind::Meta` 就会被当成终端输出补发
    /// ——客户端 VT 里会直接画出 `{"foreground":...}` 这段 JSON，还会把真正
    /// 的画面挤出屏幕。
    #[test]
    fn buffered_frames_keep_their_kind() {
        let mut pending = Pending::default();
        pending
            .frames
            .push(Frame::new(1, Kind::Meta, b"{\"foreground\":null}".to_vec()));
        pending.bytes += pending.frames.last().expect("刚推入").payload.len();
        pending.frames.push(Frame::data(1, b"screen".to_vec()));
        pending.bytes += pending.frames.last().expect("刚推入").payload.len();

        // 补发路径把每条帧原样发出（这里直接验证保留的 kind 序列）。
        let kinds: Vec<Kind> = pending.frames.iter().map(|f| f.kind).collect();
        assert_eq!(
            kinds,
            vec![Kind::Meta, Kind::Data],
            "缓冲不能把 Meta 压成 Data"
        );
        assert!(
            pending.bytes > 0,
            "字节计数要跟上，否则 MAX_PENDING 不起作用"
        );
    }

    /// holder 与 core 必须用不同的 socket。
    #[test]
    fn the_holder_socket_differs_from_the_core_socket() {
        assert_ne!(
            super::super::socket_path(),
            super::super::holder_socket_path()
        );
    }

    /// 拉起 holder 时用的参数必须能被 `holder::is_holder_invocation` 认出来。
    ///
    /// 这条防的是"两边各写一个常量"：`spawn_holder` 拼的参数如果和识别
    /// 逻辑对不上，holder 会以 core 身份启动，然后和自己抢同一个 socket。
    #[test]
    fn the_spawn_flag_matches_the_detection() {
        assert!(super::super::holder::is_holder_invocation(&[
            "deepcore".into(),
            super::super::holder::HOLDER_FLAG.into()
        ]));
    }

    /// 旧 holder 没有 `build` 字段；它手里的终端要接管，但绝不能再接新终端。
    #[test]
    fn legacy_holders_are_not_current() {
        assert!(!holder_is_current("", false));
        assert!(!holder_is_current("sha256:another-build", false));
        assert!(!holder_is_current(super::super::identity::build_id(), true));
        assert!(holder_is_current(super::super::identity::build_id(), false));
    }

    /// `next_address` 触及 `u64::MAX` 且对应地址已占用时必须回绕，不能死循环。
    #[test]
    fn allocate_address_wraps_past_u64_max_without_spinning() {
        let holder = Arc::new(HolderClient::for_tests());
        let mut set = HolderSet {
            clients: vec![holder.clone()],
            by_address: std::collections::HashMap::from([
                (format!("t{:x}", u64::MAX), holder),
            ]),
            next_address: u64::MAX,
        };
        let allocated = allocate_address_in_set(&mut set);
        assert_eq!(allocated, "t1");
        assert_eq!(set.next_address, 2);
    }

    /// `Route::push_held` 必须受 `MAX_PENDING`（16 MiB）封顶，超限时整段清空而不是无限涨内存。
    #[test]
    fn route_push_held_caps_bytes_at_max_pending() {
        let (tx, _rx) = async_channel::unbounded();
        let mut route = Route {
            tx,
            local_channel: 7,
            held: Vec::new(),
            held_bytes: 0,
            paused: true,
            ticket: 1,
        };
        assert_eq!(MAX_PENDING, 16 * 1024 * 1024);
        route.push_held(Frame::data(7, vec![b'a'; 10 * 1024 * 1024]));
        assert_eq!(route.held.len(), 1);
        assert_eq!(route.held_bytes, 10 * 1024 * 1024);

        // 再压入 7 MiB 超过 16 MiB 上限：整段清空，防止截断转义序列或 OOM。
        route.push_held(Frame::data(7, vec![b'b'; 7 * 1024 * 1024]));
        assert!(route.held.is_empty());
        assert_eq!(route.held_bytes, 0);
    }

    /// 当存在同 `(socket, instance)` 的存活替换连接时，已关闭的旧连接必须被清出
    /// `clients`，且 `by_address` 中指向旧连接的条目应重链到存活连接；无替换的
    /// 已关闭连接及其地址条目则应彻底移除。
    #[test]
    fn prune_closed_in_set_drops_closed_duplicate_when_live_replacement_exists() {
        let mut dead_dup = HolderClient::for_tests();
        dead_dup.info.socket = PathBuf::from("/tmp/holder-a.sock");
        dead_dup.info.instance = "inst-a".into();
        dead_dup
            .closed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let dead_dup = Arc::new(dead_dup);

        let mut live_dup = HolderClient::for_tests();
        live_dup.info.socket = PathBuf::from("/tmp/holder-a.sock");
        live_dup.info.instance = "inst-a".into();
        let live_dup = Arc::new(live_dup);

        let mut dead_orphan = HolderClient::for_tests();
        dead_orphan.info.socket = PathBuf::from("/tmp/holder-b.sock");
        dead_orphan.info.instance = "inst-b".into();
        dead_orphan
            .closed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let dead_orphan = Arc::new(dead_orphan);

        let mut set = HolderSet {
            clients: vec![dead_dup.clone(), live_dup.clone(), dead_orphan.clone()],
            by_address: std::collections::HashMap::from([
                ("t1".into(), dead_dup),
                ("t2".into(), dead_orphan),
            ]),
            next_address: 3,
        };

        prune_closed_in_set(&mut set);

        assert_eq!(set.clients.len(), 1, "已关闭的重复连接与孤儿连接都必须被移除");
        assert!(!set.clients[0].is_closed());
        assert!(Arc::ptr_eq(&set.clients[0], &live_dup));
        assert!(!set.by_address.contains_key("t2"));
        let t1_holder = set.by_address.get("t1").expect("t1 应重链到存活替换连接");
        assert!(Arc::ptr_eq(t1_holder, &live_dup));
    }
}
