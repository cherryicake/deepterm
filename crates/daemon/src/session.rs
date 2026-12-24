//! UI 侧：与守护进程的会话。
//!
//! 全应用共用一条连接（见 [`super::client::Client`] 的说明）。本模块负责：
//!
//! 1. 惰性连接（第一次需要时才拉起守护进程，冷启动不拖慢开窗）；
//! 2. 起终端 / 挂接终端，并把字节泵进对应的 [`Terminal`](vt::Terminal)；
//! 3. **区分"终端结束"与"连接丢失"**——这是整个功能的关键语义。
//!
//! # 为什么"断开"不等于"结束"
//!
//! 挂接式终端里，守护进程发来的 `Close` 帧表示**程序退出了**；而 socket
//! 本身断掉只表示**我们看不到它了**，程序还在跑。把两者混为一谈，用户会
//! 看到终端莫名其妙变成"已退出"，然后在守护进程还活着的时候又被判成
//! "重连失败"。herdr 用 `Stream::Closed` / `Stream::Lost` 区分这两件事，
//! 这里照做。

use std::sync::Arc;

use super::client::Client;
use super::protocol::Frame;

/// 全局连接。
///
/// `OnceLock` 而不是每次新建：守护进程侧每条连接要占两个线程，几十个
/// 终端各连一次就是上百个线程。
///
/// 用 `Mutex<Option<Arc<Client>>>` 而不是 `OnceLock`：连接会**断**（守护
/// 进程崩溃、被更新、被用户结束），断了必须能换一条新的。`OnceLock`
/// 只写一次，第一次的连接一旦关闭，后面所有调用都会拿到那条死连接，
/// 表现为"守护进程明明重启了，终端却再也接不回来"。
static CLIENT: std::sync::Mutex<Option<Arc<Client>>> = std::sync::Mutex::new(None);
/// 串行化冷启动与断线重连：防止并发恢复多个标签页时惊群拉起 N 个 `deepcore connect`。
///
/// 锁序恒为 `CONNECT_LOCK` → `CLIENT`，绝不反向持锁。
static CONNECT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 取（必要时建立）全局连接。失败时返回 `None` 并记日志——终端不该因为
/// 守护进程起不来就打不开，调用方应退回普通本地终端。
pub fn client() -> Option<Arc<Client>> {
    let guard = || {
        CLIENT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };

    // 快路径：已有一条活着的连接就直接复用（不抢 CONNECT_LOCK）。
    if let Some(client) = guard().as_ref()
        && !client.is_closed()
    {
        return Some(client.clone());
    }

    // 慢路径：单飞建连，避免冷启动并发恢复 N 个标签时同时拉起 N 个桥进程。
    let _connecting = CONNECT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(client) = guard().as_ref()
        && !client.is_closed()
    {
        return Some(client.clone());
    }

    // 连接断了（或从没连过）：重建。`connect_or_start` 会顺带把守护进程
    // 拉起来——它可能刚崩溃或被更新。
    match Client::connect_or_start() {
        Ok(client) => {
            let client = Arc::new(client);
            let mut slot = guard();
            *slot = Some(client.clone());
            log::info!("已（重新）建立与终端守护进程的连接");
            Some(client)
        }
        Err(e) => {
            log::error!("无法连接终端守护进程: {e}");
            None
        }
    }
}

/// 一个已挂接的终端会话。
///
/// 可 `Clone`：输入/尺寸回调各持一份，这样它们不需要回头查"我是哪个
/// channel"——查表那种写法在 detach 之后会静默写错终端。
#[derive(Clone)]
pub struct Session {
    pub address: String,
    pub channel: u32,
    /// 终端在守护进程里的网格尺寸 `(cols, rows)`。
    ///
    /// 客户端**必须**用它建本地 VT。尺寸不一致时，重放的整屏画面会按
    /// 错误的列数折行——nvim / htop 这类全屏程序重连后布局全乱就是这个。
    pub cols: u16,
    pub rows: u16,
    client: Arc<Client>,
}

impl Session {
    /// 往终端写键入。
    pub fn write(&self, bytes: &[u8]) {
        if let Err(e) = self.client.input(self.channel, bytes.to_vec()) {
            log::warn!("向终端 {} 写入失败: {e}", self.address);
        }
    }

    /// 订阅本会话的输出流。
    ///
    /// 给 GUI 侧的泵任务用：拿到的接收端上每个帧都是本 channel 的输出。
    /// 不直接暴露 `client` 字段——那会让调用方有机会碰到别的 channel
    /// （连错终端很难查）。
    pub fn subscribe_output(&self) -> async_channel::Receiver<Frame> {
        self.client.attach_channel(self.channel)
    }

    /// 注销本会话的输出订阅。
    pub fn unsubscribe_output(&self) {
        self.client.detach_channel(self.channel);
    }

    /// 归还流控信用（收到多少字节就还多少）。
    ///
    /// 不发这条回执，守护进程侧的额度只减不增，用尽后**所有输出都被丢弃**
    /// ——界面从此不再刷新，看起来就是"卡死"。
    pub fn credit(&self, bytes: u32) {
        let _ = self.client.credit(self.channel, bytes);
    }

    /// 通知尺寸。
    pub fn resize(&self, cols: u16, rows: u16, cell_width: u16, cell_height: u16) {
        if let Err(e) = self
            .client
            .resize(self.channel, cols, rows, cell_width, cell_height)
        {
            log::debug!("终端 {} 尺寸通知失败: {e}", self.address);
        }
    }

    /// 停止观看（**不**结束终端）。
    pub fn detach(&self) {
        let _ = self.client.call(serde_json::json!({
            "op": "detach",
            "channel": self.channel,
        }));
        self.client.detach_channel(self.channel);
    }
}

/// 一个终端视图当前绑定的 daemon 会话。
///
/// 视图先建立、连接后建立时，输入和尺寸回调不能捕获某一次的 `Session`：
/// 断线重挂会换 channel，旧 channel 上的键入会静默丢失。这里与 herdr 的
/// `Grid { channel: Option<u32> }` 等价——终端持有“当前会话”，attach/重挂成功
/// 后原位替换，回调永远写到最新 channel。
#[derive(Clone, Default)]
pub struct SessionHandle {
    state: Arc<std::sync::Mutex<SessionHandleState>>,
}

#[derive(Default)]
struct SessionHandleState {
    current: Option<Session>,
    /// 最后一次客户端尺寸。视图在 attach 完成前也会收到布局 resize；
    /// 那些通知没有 channel 可写，不能直接丢掉，否则恢复后会一直按旧网格
    /// 显示，直到用户再次拖动窗口。绑定新会话时补发最新值。
    size: Option<(u16, u16, u16, u16)>,
    /// 最近一次真正发给守护进程的尺寸（含 cell 像素）。
    last_sent: Option<(u16, u16, u16, u16)>,
}

impl SessionHandle {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SessionHandleState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 装上新会话；同一视图内的重挂也走这里。
    pub fn bind(&self, session: Session) {
        // 在单次加锁内原子完成绑定、去重判定与 `last_sent` 更新，避免并发
        // `resize` 插在多次加锁之间把较新的 `last_sent` 覆写成旧值。
        let to_send = {
            let mut state = self.lock();
            state.current = Some(session.clone());
            match state.size {
                Some((cols, rows, cell_width, cell_height))
                    if state.last_sent != Some((cols, rows, cell_width, cell_height))
                        && (cols != session.cols
                            || rows != session.rows
                            || cell_width > 0
                            || cell_height > 0) =>
                {
                    state.last_sent = Some((cols, rows, cell_width, cell_height));
                    Some((cols, rows, cell_width, cell_height))
                }
                _ => None,
            }
        };
        if let Some((cols, rows, cell_width, cell_height)) = to_send {
            session.resize(cols, rows, cell_width, cell_height);
        }
    }

    /// 连接彻底不可用时停止把输入发往已经不存在的 channel。
    pub fn clear(&self) {
        self.lock().current = None;
    }

    fn clone_current(&self) -> Option<Session> {
        self.lock().current.clone()
    }

    pub fn write(&self, bytes: &[u8]) {
        if let Some(session) = self.clone_current() {
            session.write(bytes);
        }
    }

    pub fn resize(&self, cols: u16, rows: u16, cell_width: u16, cell_height: u16) {
        let next = (cols, rows, cell_width, cell_height);
        let session = {
            let mut state = self.lock();
            if state.size == Some(next) && state.last_sent == Some(next) {
                return;
            }
            state.size = Some(next);
            if state.current.is_some() {
                state.last_sent = Some(next);
            }
            state.current.clone()
        };
        if let Some(session) = session {
            session.resize(cols, rows, cell_width, cell_height);
        }
    }

    /// 本视图最后一次向守护进程声明的网格。
    ///
    /// 供会话持久化使用：保存路径（每次自动保存、复制标签页、分屏）不该为了
    /// 一个尺寸去做同步 RPC——`terminal_grid` 是 150ms 超时的阻塞调用，而
    /// 这些路径都在 UI 线程上。这里返回的值正是 daemon 被 resize 成的那一份，
    /// 与远端真实网格一致。
    pub fn grid(&self) -> Option<(u16, u16)> {
        self.lock().size.map(|(cols, rows, _, _)| (cols, rows))
    }
}

/// 在守护进程里起一个新终端并返回它的地址。
pub fn spawn_terminal(
    cwd: Option<&std::path::Path>,
    command: Option<&str>,
    args: &[String],
    cols: u16,
    rows: u16,
) -> Result<String, String> {
    spawn_with(cwd, command, args, &[], false, cols, rows)
}

/// 起一个远程（SSH）终端。
///
/// `env` 里可能带 `SSHPASS` 之类的**凭据**：它只随这一次 spawn 请求发出，
/// 守护进程把它交给子进程环境后就不再保留，也不会写进终端记录。
pub fn spawn_remote_terminal(
    command: &str,
    args: &[String],
    env: &[(String, String)],
    cols: u16,
    rows: u16,
) -> Result<String, String> {
    spawn_with(None, Some(command), args, env, true, cols, rows)
}

/// 把一台 SSH 主机加入机器表，并返回包含运行时状态的机器视图。
///
/// 认证配置只是交给本地 core；core 仍走 DeepTerm 原有的 russh / Keychain /
/// 主机密钥校验路径，不会改用系统 `ssh` 命令。
pub fn add_machine(
    config: &ssh::SshConnectionConfig,
    name: Option<String>,
    session: Option<String>,
) -> Result<serde_json::Value, String> {
    let client = client().ok_or_else(|| "守护进程不可用".to_string())?;
    let mut request = serde_json::json!({
        "op": "machine.add",
        "ssh": config,
        // `SshConnectionConfig::use_system_proxy` 是 `serde(skip)` 的（它只是
        // 这一次连接的选择，不该写进 `ssh.json`），所以上面那份序列化出来的
        // 配置里恒为 false。不单独带一个字段过去，core 就永远按直连处理
        // ——「使用系统代理连接」在远端 core 路径上会静默失效。
        "use_system_proxy": config.use_system_proxy,
    });
    if let Some(name) = name {
        request["name"] = serde_json::json!(name);
    }
    if let Some(session) = session {
        request["session"] = serde_json::json!(session);
    }
    let reply = client
        .call(request)
        .map_err(|e| format!("添加机器失败: {e}"))?;
    if reply["ok"] != true {
        return Err(reply["error"]
            .as_str()
            .unwrap_or("守护进程拒绝添加机器")
            .to_string());
    }
    Ok(reply["machine"].clone())
}

/// 把一台已有机器的配置同步成最新（不新建条目），返回机器视图。
///
/// 与 [`add_machine`] 的区别：`machine.add` 用 `ssh.id()`（含昵称）匹配，
/// 用户在 Host 表单里改了昵称之后就会多出一条记录。恢复标签时手里有旧地址
/// 的前缀，那才是稳定的机器身份。
pub fn sync_machine_config(
    name: &str,
    config: &ssh::SshConnectionConfig,
) -> Result<serde_json::Value, String> {
    let client = client().ok_or_else(|| "守护进程不可用".to_string())?;
    let reply = client
        .call(serde_json::json!({
            "op": "machine.sync",
            "name": name,
            "ssh": config,
            "use_system_proxy": config.use_system_proxy,
        }))
        .map_err(|e| format!("同步机器配置失败: {e}"))?;
    if reply["ok"] != true {
        let error = reply["error"]
            .as_str()
            .unwrap_or("守护进程拒绝同步机器配置");
        return Err(match reply["kind"].as_str() {
            Some(kind) => format!("{error}（kind: {kind}）"),
            None => error.to_string(),
        });
    }
    Ok(reply["machine"].clone())
}

/// 从机器表里删掉一台机器。
///
/// 对端 core 换了身份（`kind: rebuilt`）时，唯一正确的恢复路径是
/// “删掉旧条目 + 用同一份 SSH 配置重新添加”：新条目的 `remote_core_id` 从
/// 空开始，第一次握手就会记下对端当前的身份。保留旧 id 硬改是不行的——
/// 那等于把两个不同的 core 当成同一个，它名下的终端地址会指向不存在的东西。
pub fn remove_machine(name: &str) -> Result<(), String> {
    let client = client().ok_or_else(|| "守护进程不可用".to_string())?;
    let reply = client
        .call(serde_json::json!({"op": "machine.remove", "name": name}))
        .map_err(|e| format!("删除机器失败: {e}"))?;
    if reply["ok"] != true {
        return Err(reply["error"]
            .as_str()
            .unwrap_or("守护进程拒绝删除机器")
            .to_string());
    }
    Ok(())
}

/// 当前机器表（每项含 `name` / `ssh` / `remote_core_id` / `state` 等）。
pub fn list_machines() -> Result<Vec<serde_json::Value>, String> {
    let client = client().ok_or_else(|| "守护进程不可用".to_string())?;
    let reply = client
        .call(serde_json::json!({"op": "machine.list"}))
        .map_err(|e| format!("读取机器表失败: {e}"))?;
    if reply["ok"] != true {
        return Err(reply["error"]
            .as_str()
            .unwrap_or("守护进程拒绝列出机器")
            .to_string());
    }
    Ok(reply["machines"].as_array().cloned().unwrap_or_default())
}

/// 读取一台机器当前的端口转发状态（各字段见
/// [`ssh::tunnel::TunnelReport`]）。
///
/// 非阻塞：守护进程只读内存里的状态快照，不会在这里等隧道建立。
pub fn machine_port_forward(name: &str) -> Result<serde_json::Value, String> {
    let client = client().ok_or_else(|| "守护进程不可用".to_string())?;
    let reply = client
        .call(serde_json::json!({"op": "machine.port_forward", "name": name}))
        .map_err(|e| format!("读取端口转发状态失败: {e}"))?;
    if reply["ok"] != true {
        return Err(reply["error"]
            .as_str()
            .unwrap_or("守护进程拒绝读取端口转发状态")
            .to_string());
    }
    Ok(reply["port_forward"].clone())
}

/// 一条机器视图是否指向给定的 SSH 目标。
///
/// 逐字段比较，不用 `SshConnectionConfig::id()`：那个 id 把昵称也算进去，
/// 而这里要找的正是“同一个目标的所有条目”，昵称恰恰是不该参与的部分。
/// 字段在机器视图里是平铺的（见 `Machine::view`），不是嵌在 `ssh` 下面。
///
/// 抽成纯函数是为了可测：真正调用会走 RPC 删条目，单测里碰不到。
fn targets_same_host(machine: &serde_json::Value, config: &ssh::SshConnectionConfig) -> bool {
    machine.get("host").and_then(serde_json::Value::as_str) == Some(config.host.as_str())
        && machine
            .get("port")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(22)
            == config.port as u64
        && machine.get("username").and_then(serde_json::Value::as_str)
            == Some(config.username.as_str())
}

/// 删掉指向同一个 SSH 目标的机器条目，返回删掉的条目数。
///
/// 按 **SSH 目标**而不是名字查找，因为 `MachineBook::ensure` 在名字冲突时
/// 会自动加后缀（`host` → `host-2`）。用户给的昵称对不上实际条目名时，
/// 按名删会静默失败，而 `ensure` 随后又会把新身份并进那条旧记录里——
/// 结果是 rebuilt 永远自愈不了。
fn forget_target_machine(config: &ssh::SshConnectionConfig) -> usize {
    let Ok(machines) = list_machines() else {
        return 0;
    };
    let mut removed = 0;
    for machine in machines {
        if !targets_same_host(&machine, config) {
            continue;
        }
        let Some(name) = machine["name"].as_str() else {
            continue;
        };
        match remove_machine(name) {
            Ok(()) => {
                removed += 1;
                log::info!("远端 core 身份已变化，已清掉旧机器条目 {name}");
            }
            // 条目本来就不在不是失败：下面的添加会重建它。
            Err(error) => log::info!("清掉旧机器条目 {name} 未成功: {error}"),
        }
    }
    removed
}

/// 在远端 core 里创建终端，返回 `machine/tN` 地址。
///
/// 首次连接可能要建立 SSH、拉起远端 core，因此超时比普通控制请求长；
/// 不能让 app 在本地 core 仍等待远端握手时先超时。
pub fn spawn_machine_terminal(
    machine: &str,
    cwd: Option<&str>,
    cols: u16,
    rows: u16,
) -> Result<String, String> {
    let client = client().ok_or_else(|| "守护进程不可用".to_string())?;
    let mut request = serde_json::json!({
        "op": "spawn",
        "machine": machine,
        "cols": cols,
        "rows": rows,
    });
    if let Some(cwd) = cwd.filter(|cwd| !cwd.trim().is_empty()) {
        request["cwd"] = serde_json::json!(cwd);
    }
    let reply = client
        .call_timeout(request, crate::machines::MACHINE_SPAWN_TIMEOUT)
        .map_err(|e| format!("远端终端没有响应: {e}"))?;
    if reply["ok"] != true {
        return Err(reply["error"]
            .as_str()
            .unwrap_or("远端 core 拒绝创建终端")
            .to_string());
    }
    reply["address"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "远端 core 没有返回终端地址".to_string())
}

/// 守护进程对「远端 core 换了身份」给出的 `kind`。
///
/// 这是 [`restore_machine_terminal`] 需要单独处理的第三条路径：不是“终端
/// 没了”，也不是“临时连不上”，而是对端已是另一个 core、旧身份整体作废。
pub const REBUILT_MACHINE_MARKER: &str = "kind: rebuilt";

pub(crate) fn is_rebuilt_machine_error(error: &str) -> bool {
    error.contains(REBUILT_MACHINE_MARKER)
}

/// 对端 core 换了身份之后清掉旧条目。
///
/// 只删不建：调用方随后会走“添加机器 + 新建终端”的正常路径。新条目的
/// `remote_core_id` 是 `None`，第一次握手就会记下对端当前身份，不需要客户端
/// 猜。必须删掉而不能只改 `remote_core_id`——机器名由 `MachineBook::ensure`
/// 按 SSH 目标去重，旧条目留着会让新身份被并进那条旧记录里。
fn forget_rebuilt_machine(config: &ssh::SshConnectionConfig) {
    if forget_target_machine(config) == 0 {
        // 没有条目可删同样是正常情况：本地 core 刚重启、或用户已经删过。
        log::info!(
            "远端 core 身份已变化，没有可清理的旧条目；直接重新添加 {}",
            config.host_label()
        );
    }
}

/// 恢复一个远端终端：优先接回会话里保存的 `machine/tN`，接不上再新建。
///
/// 这个函数会做阻塞的 daemon RPC（包括首次部署远端 core 时的 SSH 握手），
/// 因此**只能从后台线程调用**。UI 线程负责在结果返回后装配 `TerminalView`。
///
/// 保存的地址仍然存在时必须优先复用：那正是“关掉 GUI 再重开，远端的
/// `opencode` / 编译任务还在原来的屏幕上”这一能力的核心。只有守护进程
/// 明确回答 `not_found` 才新建；超时、连接中断等错误直接上报，避免把一次
/// 临时拥塞误判成“终端已消失”，从而额外拉起一个重复的 shell。
///
/// 对端 core 换了身份（[`REBUILT_MACHINE_MARKER`]）是第三条路径：那不是
/// “终端没了”，也不是“临时连不上”，而是旧身份整体作废。此时清掉同目标的
/// 机器条目，让底部的“添加机器 + 新建终端”用对端当前身份重来一次。
pub fn restore_machine_terminal(
    config: &ssh::SshConnectionConfig,
    name: Option<String>,
    cwd: Option<&str>,
    address: Option<&str>,
    cols: u16,
    rows: u16,
) -> Result<Session, String> {
    // **先把当前配置同步给本地 core，再谈接回。**
    //
    // 以前只有在地址挂不上 / 机器未知时才 `add_machine`。可是「地址还能
    // attach」恰恰是最常见的情况：用户改了 `ssh.json` 里的端口转发规则后
    // 重连一个已有标签，守护进程里的机器配置仍是旧的，新规则永远到不了
    // 共享隧道。现在无论走哪条分支都先同步一次；`MachineBook` 对未变化的
    // 配置不落盘，重复调用是廉价的。
    //
    // 有保存地址时按**地址前缀**同步：那才是这台机器的稳定身份。用
    // `machine.add` 会按含昵称的 `ssh.id()` 匹配，用户改过昵称就会多出一条
    // 机器记录，并让新条目去连同一台主机。
    let mut machine = match address.and_then(|address| address.split_once('/')) {
        Some((machine_name, _)) => match sync_machine_config(machine_name, config) {
            Ok(machine) => machine,
            // 旧本地 core 不认识 `machine.sync`，或者条目刚被清掉：退回
            // `machine.add`。它按 `ssh.id()` 匹配，可能多出一条记录，但
            // 「能连上」优先；core 升级后条目会自然收敛。
            Err(error) => {
                log::info!("同步机器 {machine_name} 的配置未成功，退回重新登记: {error}");
                add_machine(config, name.clone(), None)?
            }
        },
        None => add_machine(config, name.clone(), None)?,
    };

    // 新登记的条目名可能和旧地址前缀不同（昵称冲突时 `ensure` 会加后缀）。
    // 地址里的终端号 `tN` 是终端身份，前缀只是机器身份：前缀对不上时换成
    // 新条目名再挂，不能因为一次重登记就丢掉原 shell。
    let resolved_address = address.map(|address| {
        let machine_name = machine["name"].as_str().unwrap_or_default();
        rebind_address_prefix(address, machine_name)
    });
    let address = resolved_address.as_deref();

    if let Some(address) = address {
        match attach_with_history(address, Some((cols, rows)), DEFAULT_ATTACH_HISTORY) {
            Ok(session) => {
                log::info!("已接回远端终端 {address}");
                return Ok(session);
            }
            Err(error) if is_missing_terminal_error(&error) => {
                log::info!("远端终端 {address} 已不存在，将新建终端: {error}");
            }
            Err(error) if is_unknown_machine_error(&error) => {
                // 本地 core 刚重启时机器表还没恢复。上面已经登记过配置，
                // 直接挂**原地址**；地址本身仍是终端身份，不能因为一次
                // core 重启就新建一个 shell。
                log::info!("远端机器尚未恢复，重新登记后接回 {address}: {error}");
                match attach_with_history(address, Some((cols, rows)), DEFAULT_ATTACH_HISTORY) {
                    Ok(session) => {
                        log::info!("已接回远端终端 {address}");
                        return Ok(session);
                    }
                    Err(error) if is_missing_terminal_error(&error) => {
                        log::info!("远端终端 {address} 已不存在，将新建终端: {error}");
                    }
                    Err(error) => {
                        return Err(format!("接回远端终端 {address} 失败: {error}"));
                    }
                }
            }
            Err(error) if is_rebuilt_machine_error(&error) => {
                // 对端换了一个 core：旧地址属于**那个** core，接不回来了。
                // 清掉旧条目后重新登记，落到底部的“新建”路径，不要拿旧地址
                // 再试。
                log::warn!("{error}");
                forget_rebuilt_machine(config);
                machine = add_machine(config, name, None)?;
            }
            Err(error) => {
                return Err(format!("接回远端终端 {address} 失败: {error}"));
            }
        }
    }

    let machine_name = machine["name"]
        .as_str()
        .ok_or_else(|| "守护进程没有返回机器名".to_string())?;
    let new_address = spawn_machine_terminal(machine_name, cwd, cols, rows)?;
    match attach_with_history(&new_address, Some((cols, rows)), DEFAULT_ATTACH_HISTORY) {
        Ok(session) => Ok(session),
        Err(error) => {
            // 新终端已经建出来却挂不上时，不能把它留在远端占着 PTY；
            // 用户看不到它，也没有任何入口再关闭它。
            close_terminal(&new_address);
            Err(format!(
                "远端终端 {new_address} 已创建，但挂接失败: {error}"
            ))
        }
    }
}

/// 机器条目重命名后，把保存的 `old/tN` 地址改到新条目名上。
///
/// 地址里的终端号是终端身份，前缀只是机器身份。`ensure` 在昵称冲突时会
/// 给条目名加后缀（`host` → `host-2`），本地 core 重启后重新登记的条目名
/// 可能和会话里存的前缀不同；此时按终端号挂到新前缀上，才接得回原 shell。
///
/// 抽成纯函数是为了能直接测：这里错了的后果是「重启后凭空多一个 shell」。
fn rebind_address_prefix(address: &str, machine_name: &str) -> String {
    if machine_name.is_empty() {
        return address.to_string();
    }
    match address.split_once('/') {
        Some((prefix, terminal)) if prefix != machine_name => {
            log::info!("机器条目已重命名为 {machine_name}，按原终端号接回 {terminal}");
            format!("{machine_name}/{terminal}")
        }
        _ => address.to_string(),
    }
}

/// 守护进程对已消失终端给出的稳定错误标记。
///
/// 与人类可读文案分开：`attach_with_history` 会把守护进程的 `kind` 原样拼
/// 进错误串（见 [`describe_attach_failure`]），下游据此判定"真的不存在"
/// 还是"临时连不上"。只认 `kind` 字段，不再匹配中文文案。
pub const MISSING_TERMINAL_MARKER: &str = "kind: not_found";

/// 把 `attach` 的失败回复压成一个错误串，保留 `kind` 供下游判别。
fn describe_attach_failure(reply: &serde_json::Value) -> String {
    let error = reply["error"].as_str().unwrap_or("守护进程拒绝挂接");
    match reply["kind"].as_str() {
        Some(kind) => format!("{error}（kind: {kind}）"),
        None => error.to_string(),
    }
}

pub fn is_missing_terminal_error(error: &str) -> bool {
    error.contains(MISSING_TERMINAL_MARKER)
        || error.contains("没有这个终端")
        || error.contains("not_found")
}

fn is_unknown_machine_error(error: &str) -> bool {
    error.contains("未知机器")
        || error.contains("没有这台机器")
        || error.contains("unknown machine")
        || error.contains("machine_unknown")
}

/// 起终端请求的统一实现。
///
/// `remote` 为 true 时守护进程**不套**本地 shell integration：远程主机上没有
/// deepterm 的集成脚本，注入 `ZDOTDIR`/`ENV` 只会把对方的 shell 弄坏。
fn spawn_with(
    cwd: Option<&std::path::Path>,
    command: Option<&str>,
    args: &[String],
    env: &[(String, String)],
    remote: bool,
    cols: u16,
    rows: u16,
) -> Result<String, String> {
    let client = client().ok_or_else(|| "守护进程不可用".to_string())?;
    let mut request = serde_json::json!({
        "op": "spawn",
        "cols": cols,
        "rows": rows,
    });
    if let Some(cwd) = cwd {
        request["cwd"] = serde_json::json!(cwd.to_string_lossy());
    }
    if let Some(command) = command {
        request["shell"] = serde_json::json!(command);
        request["args"] = serde_json::json!(args);
    }
    if !env.is_empty() {
        let map: serde_json::Map<String, serde_json::Value> = env
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::json!(v)))
            .collect();
        request["env"] = serde_json::Value::Object(map);
    }
    if remote {
        request["remote"] = serde_json::json!(true);
    }
    let reply = client
        .call(request)
        .map_err(|e| format!("守护进程没有响应: {e}"))?;
    if reply["ok"] != true {
        return Err(reply["error"]
            .as_str()
            .unwrap_or("守护进程拒绝创建终端")
            .to_string());
    }
    reply["address"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "守护进程没有返回终端地址".to_string())
}

/// 结束守护进程里某个终端里的程序（用户显式关闭标签/面板）。
///
/// 与"断开挂接"是两件事：断开只是不再观看，程序继续跑。
pub fn close_terminal(address: &str) {
    let Some(client) = client() else { return };
    match client.call(serde_json::json!({"op": "close", "address": address})) {
        Ok(reply) if reply["ok"] == true => {
            log::info!("已结束守护进程终端 {address}");
        }
        Ok(reply) => {
            log::warn!("结束终端 {address} 失败: {}", reply["error"]);
        }
        Err(e) => log::warn!("结束终端 {address} 时无法联系守护进程: {e}"),
    }
}

/// 挂接一个终端。
///
/// `size` 是**客户端当前的网格尺寸**。它必须随 attach 一起发出去：守护
/// 进程会先按这个尺寸 resize 终端，**再**生成快照。反过来（先按旧尺寸
/// 快照、客户端再 resize）会直接导致 TUI 布局错乱——见 herdr-core
/// `viewers.rs::apply_size` 与 `first_paint` 的先后关系。
///
/// 传 `None` 时退回守护进程当前尺寸（用于测试/无窗口场景）。
///
/// 默认**不要**回滚历史。这个入口同时服务于"连接断了重新挂接"：那时
/// 客户端本地 VT 里已经有断开前的回滚，再要一份会把它翻倍。只有"新窗口
/// 挂接"（本地 VT 是空的）才该用 [`attach_with_history`]。
pub fn attach(address: &str, size: Option<(u16, u16)>) -> Result<Session, String> {
    attach_with_history(address, size, 0)
}

/// 要回放多少行回滚。与守护进程的上限一致（`MAX_ATTACH_HISTORY`）。
///
/// 2000 行是设计文档承诺的量级：足够覆盖"关掉窗口前在看的那一屏 pager /
/// 编译输出"，又不至于让 attach 变成一次几 MB 的传输。
pub const DEFAULT_ATTACH_HISTORY: usize = 2000;

/// 远端 attach 要允许本地 core 先重拨 SSH、再等首帧穿过慢链路。
///
/// 本地 core 的最坏路径是等待新 line（30 秒）加远端 attach（30 秒），
/// 所以 app 侧必须比它更长；否则 app 先超时重试，会同时留下多条未完成的
/// attach，反而制造更多快照和在途数据。本机 attach 仍用默认的 10 秒。
const REMOTE_ATTACH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(70);

/// 带显式回滚行数的挂接。
///
/// `history = 0` 表示只要当前屏幕（测试与"重连时不想看见旧内容"的场景）。
pub fn attach_with_history(
    address: &str,
    size: Option<(u16, u16)>,
    history: usize,
) -> Result<Session, String> {
    let client = client().ok_or_else(|| "守护进程不可用".to_string())?;
    let mut request = serde_json::json!({
        "op": "attach",
        "address": address,
        "history": history,
    });
    if let Some((cols, rows)) = size {
        request["cols"] = serde_json::json!(cols);
        request["rows"] = serde_json::json!(rows);
    }
    let timeout = if address.contains('/') {
        REMOTE_ATTACH_TIMEOUT
    } else {
        std::time::Duration::from_secs(10)
    };
    let reply = client
        .call_timeout(request, timeout)
        .map_err(|e| format!("挂接失败: {e}"))?;
    if reply["ok"] != true {
        // **把守护进程给的 `kind` 一起带回去。**
        //
        // 旧实现只保留 `error` 文案，调用方（`restore_machine_terminal`、
        // `pump_into`）只能靠 `contains("没有这个终端")` 猜——改一句措辞就
        // 会把"终端已消失"判成"临时故障"，于是多开一个远端 shell，或者
        // 让重连循环永远转下去。
        return Err(describe_attach_failure(&reply));
    }
    // 守护进程回来的数字都是不可信输入：`as u16` 会把 65537 截成 1，
    // 于是客户端"成功"地按 1 列布局整屏。范围外一律当缺失处理（走下面的
    // 保守默认值），而不是截断。
    let channel = u32::try_from(
        reply["channel"]
            .as_u64()
            .ok_or_else(|| "挂接回复缺少 channel".to_string())?,
    )
    .map_err(|_| "挂接回复的 channel 超出 u32".to_string())?;
    // 尺寸缺失时退回一个保守值而不是报错：老版本守护进程不会带这两个字段，
    // 直接失败会让"升级 GUI 但没升级 core"变成打不开终端。
    let cols = reply["cols"]
        .as_u64()
        .and_then(|cols| u16::try_from(cols).ok())
        .unwrap_or(80)
        .max(1);
    let rows = reply["rows"]
        .as_u64()
        .and_then(|rows| u16::try_from(rows).ok())
        .unwrap_or(24)
        .max(1);
    Ok(Session {
        address: address.to_string(),
        channel,
        cols,
        rows,
        client,
    })
}

/// 每轮输出处理的时间片预算。
///
/// 与 herdr 的 `OUTPUT_TIME_PER_TURN`（6ms）同量级：足够把一批 16~64 KiB
/// 的帧吞下，又不会让渲染等太久。
pub const OUTPUT_TURN_BUDGET: std::time::Duration = std::time::Duration::from_millis(6);

/// 查询某个终端在守护进程里的真实网格尺寸。
///
/// 供会话持久化用：客户端本地 VT 的尺寸对**非活动标签**毫无意义（那些
/// 终端从未布局，`terminal_bounds` 还是构造时的默认值 55×18）。要记住
/// "上次关掉时它是多大"，只能问真正持有它的守护进程。
///
/// 用最短超时：这是保存路径上的一次附加查询，绝不能因为守护进程慢就
/// 把 UI 卡住。查不到就返回 `None`——保存一个缺失值，比存一个错的强。
pub fn terminal_grid(address: &str) -> Option<(u16, u16)> {
    let client = client()?;
    let reply = client
        .call_timeout(
            serde_json::json!({"op": "get", "address": address}),
            std::time::Duration::from_millis(150),
        )
        .ok()?;
    let term = reply.get("terminal")?;
    // 同上：不可信数字不做截断转换，越界直接当"查不到"。
    let cols = term
        .get("cols")?
        .as_u64()
        .and_then(|cols| u16::try_from(cols).ok())?;
    let rows = term
        .get("rows")?
        .as_u64()
        .and_then(|rows| u16::try_from(rows).ok())?;
    if cols == 0 || rows == 0 {
        return None;
    }
    Some((cols, rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 挂接不存在的终端必须返回错误，而不是给一个空会话。
    ///
    /// 这条保护重连路径：守护进程重启后所有地址都不存在了，`attach`
    /// 若在这里"成功"返回，泵任务就会挂在一个永远没有数据的 channel 上，
    /// 终端静默冻住——比明确报"接不回来"糟糕得多。
    #[test]
    fn attaching_to_an_unknown_terminal_fails() {
        let _env = super::super::IsolatedTestEnv::new("/tmp/deepterm-none-2");
        let result = attach("t404", None);
        assert!(result.is_err(), "没有守护进程时应报错");
    }

    /// 拿不到守护进程时必须返回错误而不是 panic。
    ///
    /// 这条保护的是降级路径：守护进程起不来（比如只读的 HOME、受限沙箱）
    /// 时，终端仍然应该能退回普通本地 PTY 打开，而不是整个应用崩掉。
    ///
    /// 必须同时禁掉"自动拉起"：查找 `deepcore` 的兜底是 PATH，而装了正式版
    /// 的机器 PATH 里就有 `/Applications/DeepTerm.app/Contents/MacOS`。只隔离
    /// 运行时目录的话，这条用例会真的起一个**生产守护进程**，然后在断言处
    /// 反向失败，还留下一个跑着真实 shell 的进程。
    #[test]
    fn spawning_without_a_daemon_reports_an_error() {
        let _env = super::super::IsolatedTestEnv::new("/tmp/deepterm-none");
        let result = spawn_terminal(None, None, &[], 80, 24);
        assert!(result.is_err(), "没有守护进程时应报错");
    }

    /// attach 完成前收到的布局 resize 不能丢：绑定会话后必须还能拿到
    /// 最后一次真实尺寸并补发。否则连接期间用户改过窗口，远端会一直停在
    /// attach 时的旧网格，直到下一次 resize。
    #[test]
    fn session_handle_keeps_the_latest_resize_before_binding() {
        let handle = SessionHandle::new();
        handle.resize(126, 50, 0, 0);
        handle.resize(126, 43, 2, 3);
        assert_eq!(handle.lock().size, Some((126, 43, 2, 3)));

        handle.clear();
        assert_eq!(
            handle.lock().size,
            Some((126, 43, 2, 3)),
            "clear 只断开当前会话，最新尺寸要留给下一次 bind"
        );
    }

    /// bind 时网格相同但 cell 像素变化必须补发 resize。
    #[test]
    fn session_handle_bind_sends_changed_cell_metrics() {
        let client = Arc::new(
            Client::from_transport(std::io::Cursor::new(Vec::<u8>::new()), Vec::<u8>::new())
                .expect("in-memory client"),
        );
        let session = Session {
            address: "t1".into(),
            channel: 1,
            cols: 80,
            rows: 24,
            client: client.clone(),
        };
        let handle = SessionHandle::new();
        handle.resize(80, 24, 9, 18);
        handle.bind(session);
        // 发送端发出的是 Resize 帧（channel 1，8 字节负载）。
        // 通过观察 last_sent 判断确实走过了发送路径。
        assert_eq!(handle.lock().last_sent, Some((80, 24, 9, 18)));
        // 再次绑定同一尺寸不重复发送。
        let session2 = Session {
            address: "t1".into(),
            channel: 2,
            cols: 80,
            rows: 24,
            client,
        };
        handle.bind(session2);
        assert_eq!(handle.lock().last_sent, Some((80, 24, 9, 18)));
    }

    /// 重复的相同尺寸 resize 应去重，避免 GPUI 布局重算反复触发远端 reflow 与重绘。
    #[cfg(unix)]
    #[test]
    fn session_handle_deduplicates_identical_resizes() {
        use std::os::unix::net::UnixStream;

        let (read_stream, _peer_write) = UnixStream::pair().expect("read pair");
        let (write_stream, mut peer_read) = UnixStream::pair().expect("write pair");
        peer_read
            .set_read_timeout(Some(std::time::Duration::from_millis(80)))
            .unwrap();
        let client = Arc::new(Client::from_transport(read_stream, write_stream).expect("client"));
        let session = Session {
            address: "t1".into(),
            channel: 1,
            cols: 80,
            rows: 24,
            client,
        };
        let handle = SessionHandle::new();
        handle.bind(session);
        handle.resize(100, 30, 9, 18);
        handle.resize(100, 30, 9, 18);

        let first = super::super::protocol::read_frame(&mut peer_read)
            .expect("应收到首次 resize")
            .expect("帧不应为空");
        assert_eq!(first.kind, super::super::protocol::Kind::Resize);
        assert_eq!(Frame::decode_resize(&first.payload), Some((100, 30, 9, 18)));

        // 第二次相同尺寸不应再发帧（读超时即证明没有多余帧）。
        let second = super::super::protocol::read_frame(&mut peer_read);
        assert!(second.is_err(), "重复 resize 不应再次发送帧: {second:?}");
    }

    /// 重建机器时按**目标**找条目，不看昵称。
    ///
    /// `ensure` 在名字冲突时会加后缀（`host` → `host-2`），所以用户给的昵称
    /// 未必等于条目名。按名删会静默漏掉那条旧记录，然后 `ensure` 又把新身份
    /// 并进旧记录里——`rebuilt` 就永远自愈不了。
    #[test]
    fn rebuilding_matches_entries_by_target_not_by_nickname() {
        let config =
            ssh::SshConnectionConfig::new("10.0.0.9", "me", ssh::config::AuthMethod::Agent);

        let entry = |host: &str, port: u64, user: &str| {
            serde_json::json!({
                "name": "whatever-the-book-called-it",
                "host": host,
                "port": port,
                "username": user,
                "nickname": "a-name-the-user-typed",
            })
        };

        assert!(targets_same_host(&entry("10.0.0.9", 22, "me"), &config));
        // 昵称与条目名不一致不影响判定。
        assert!(targets_same_host(&entry("10.0.0.9", 22, "me"), &config));

        // 主机、端口、用户任一不同都不是同一目标；误删会毁掉用户的其它机器。
        assert!(!targets_same_host(&entry("10.0.0.10", 22, "me"), &config));
        assert!(!targets_same_host(&entry("10.0.0.9", 2222, "me"), &config));
        assert!(!targets_same_host(
            &entry("10.0.0.9", 22, "someone"),
            &config
        ));
    }

    /// 缺字段的旧条目按 22 端口处理，不能因为一次 serde 变化就删不掉。
    #[test]
    fn a_machine_without_a_port_is_port_22() {
        let config = ssh::SshConnectionConfig::new("h", "u", ssh::config::AuthMethod::Agent);
        let machine = serde_json::json!({"name": "h", "host": "h", "username": "u"});
        assert!(targets_same_host(&machine, &config));
    }

    /// 条目名变了（昵称冲突被加后缀）也要按原终端号接回。
    ///
    /// 回归价值：重新登记后 `machine/t3` 变成 `machine-2/t3`，若继续拿旧前缀
    /// 去 attach 只会得到「未知机器」，然后走新建路径——用户重启 app 后
    /// 凭空多一个 shell，原来的 `opencode` 永远接不回来。
    #[test]
    fn a_renamed_machine_keeps_the_original_terminal_number() {
        assert_eq!(rebind_address_prefix("box/t3", "box-2"), "box-2/t3");
        assert_eq!(rebind_address_prefix("box/t3", "box"), "box/t3");
        // 没有前缀的裸地址原样返回（上层会按新条目名重新拼）。
        assert_eq!(rebind_address_prefix("t3", "box"), "t3");
        // 拿不到条目名时不要瞎改。
        assert_eq!(rebind_address_prefix("box/t3", ""), "box/t3");
    }
}
