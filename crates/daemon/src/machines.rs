//! 远端机器表与每台机器一条的 core line。
//!
//! 目标结构与 herdr 相同：本地 core 只持有连接和镜像，终端进程与历史都在
//! 远端 core（它的 holder 里）。一条 line 的字节流是：
//!
//! ```text
//! 本地 core ── russh exec ──▶ 远端 `deepcore connect` ──socket──▶ 远端 core
//! ```
//
//! 这里刻意不复用系统的 `ssh` 命令：认证必须继续走 DeepTerm 已有的
//! Keychain / 密码 / 主机密钥校验路径，而那条路径在 `crate::ssh` 的 russh
//! 实现里。

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use ssh::SshConnectionConfig;
use ssh::russh_terminal::{SshClientHandler, connect_and_authenticate};

use super::client::Client;
use super::deploy::{self, InstallMode, InstallOutcome};
use super::protocol::{Frame, Kind};

const RECONNECT_MIN: Duration = Duration::from_millis(250);
const RECONNECT_MAX: Duration = Duration::from_secs(30);
/// 远端 core 自动更新失败后的重试退避：失败后至少等 30 秒再试，避免在受限
/// 网络下每次几十秒超时后又立刻重试，让界面一直卡在「正在更新远端 core」。
const UPDATE_RETRY_MIN: Duration = Duration::from_secs(30);
const UPDATE_RETRY_MAX: Duration = Duration::from_secs(300);
const LOGIN_RECONNECT_STEPS: [Duration; 3] = [
    Duration::from_secs(120),
    Duration::from_secs(300),
    Duration::from_secs(600),
];
/// 一条已经建立的 line 完成协议握手的时间。
const REMOTE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
/// 首次连接还要 SSH 握手、认证、安装并启动远端 core。20 秒会把正常的慢认证
/// 误判成失败；失败页再切旧 SSH 就会静默丢掉保活语义。
pub(crate) const MACHINE_START_TIMEOUT: Duration = Duration::from_secs(60);
/// app → 本地 core 的整次 spawn 请求必须比 supervisor 的等待更长，否则 UI 会
/// 在本地 core 仍等待远端时先超时。
pub(crate) const MACHINE_SPAWN_TIMEOUT: Duration = Duration::from_secs(70);
/// 已连接 line 上一次普通调用的上限。
///
/// 10 秒只够低延迟网络。实测跨 Wi-Fi 丢包时，远端 core 已经回复、但
/// 11 KiB 的首帧穿过 SSH 就可能超过 10 秒；此时若继续复用这条 line，
/// 每次 attach 都会超时，界面永远停在失败页。真正无响应的 line 仍由
/// [`MachineRuntime::invalidate_line`] 主动关闭并重连。
const REMOTE_CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// 一条 line 多久没有任何真实字节就算死。
///
/// herdr 用 `machine_timeout(30s) + heartbeat_every(15s)`；这里没有单独的
/// 事件心跳，但 supervisor 每 3 秒发一次 `server.status`，健康 line 不会
/// 静默这么久。按真实到达字节计时而不是按请求成败计时，慢链路上的大帧
/// 只要仍在流动就不会被误杀。
const REMOTE_SILENCE_TIMEOUT: Duration = Duration::from_secs(45);
const REMOTE_LIST_TIMEOUT: Duration = Duration::from_millis(1200);
const STATUS_REFRESH: Duration = Duration::from_secs(3);
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);
const MISSING_MARKER: &str = "deepcore is not installed here";
/// 已连接期间端口转发的复查间隔：兼顾「隧道断开后自动重建」与「之前失败
/// 的规则重试」，同时不会对远端造成可见负担。
const PORT_FORWARD_REFRESH: Duration = Duration::from_secs(30);

/// 端口转发 owner 的稳定 id。不能用机器名（可能被用户改、也可能重名），
/// 也不能用 `SshConnectionConfig::id()`（昵称不同会被当成两台机器）。
fn port_forward_owner(machine_id: &str) -> String {
    format!("machine:{machine_id}")
}

/// 一台远端机器。配置里只存 Keychain 引用，不存明文密码或私钥。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Machine {
    /// 本地稳定 id；远端 core 重启、IP 变化都不变。
    pub id: String,
    /// 地址前缀：`<name>/t3`。
    pub name: String,
    /// 复用 DeepTerm 现有 SSH 配置、认证与主机密钥策略。
    pub ssh: SshConnectionConfig,
    /// 远端独立运行时目录（测试/并行安装）；`None` 使用远端默认目录。
    #[serde(default)]
    pub session: Option<String>,
    /// 上一次握手确认的远端 core 永久 id。
    #[serde(default)]
    pub remote_core_id: Option<String>,
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub keeps_running_after_logout: Option<bool>,
    #[serde(default)]
    pub logout_linger_user: Option<String>,
}

impl Machine {
    pub(crate) fn view(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "host": self.ssh.host,
            "port": self.ssh.port,
            "username": self.ssh.username,
            "nickname": self.ssh.nickname,
            "session": self.session,
            "remote_core_id": self.remote_core_id,
            "hostname": self.hostname,
            "version": self.version,
            "keeps_running_after_logout": self.keeps_running_after_logout,
            "logout_linger_user": self.logout_linger_user,
        })
    }
}

/// 机器配置不允许携带内联明文凭据（只接受 Keychain 引用 / Agent / Auto）。
///
/// `machines.json` 会被守护进程长期落盘并反复读写；虽然新版本用 0600 写，
/// 但旧格式的 `Password { password }` / `PrivateKey { passphrase }` 仍然
/// 是明文。GUI 早在 `ssh.json` 保存时就会阻断这类条目，这里再收一次口：
/// 要么让上层先完成迁移，要么明确报错，不要静默把密码写到磁盘上。
fn reject_inline_credentials(ssh: &SshConnectionConfig) -> Result<(), String> {
    match &ssh.auth_method {
        ssh::config::AuthMethod::Password { .. } => {
            Err("拒绝保存机器配置：包含明文密码，请先完成 Keychain 迁移".into())
        }
        ssh::config::AuthMethod::PrivateKey {
            passphrase: Some(_),
            ..
        } => Err("拒绝保存机器配置：包含明文私钥口令，请先完成 Keychain 迁移".into()),
        _ => Ok(()),
    }
}

/// 机器配置的落盘部分与运行时监督分开。
pub struct MachineBook {
    path: std::path::PathBuf,
    machines: Mutex<Vec<Machine>>,
}

impl MachineBook {
    pub fn default_path() -> std::path::PathBuf {
        support::path::deepterm_config_dir().join("machines.json")
    }

    pub fn load_default() -> Arc<Self> {
        match Self::load(Self::default_path()) {
            Ok(book) => Arc::new(book),
            Err(e) => {
                log::warn!("无法读取 machines.json，使用空机器表: {e}");
                Arc::new(Self::empty(Self::default_path()))
            }
        }
    }

    pub fn load(path: std::path::PathBuf) -> io::Result<Self> {
        let machines = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Vec<Machine>>(&bytes).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} 不是有效的机器表: {e}", path.display()),
                )
            })?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        // **落盘值也必须校验。**
        //
        // `session` 会拼进远端 shell 命令与安装路径。只在 `ensure` 校验
        // 挡不住这条路径：`machines.json` 是普通文件，回滚、手改、从别处
        // 拷一份过来都会绕过 `ensure`。这里拒绝整份文件，而不是丢掉坏行
        // ——静默丢行会让用户的机器列表凭空少一台，比明确报错更难查。
        for machine in &machines {
            if let Some(session) = machine.session.as_deref() {
                super::validate_session(session).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{} 中机器 {} 的 {e}", path.display(), machine.name),
                    )
                })?;
            }
        }
        Ok(Self {
            path,
            machines: Mutex::new(machines),
        })
    }

    pub fn empty(path: std::path::PathBuf) -> Self {
        Self {
            path,
            machines: Mutex::new(Vec::new()),
        }
    }

    pub fn snapshot(&self) -> Vec<Machine> {
        self.lock().clone()
    }

    pub fn get(&self, id: &str) -> Option<Machine> {
        self.lock().iter().find(|m| m.id == id).cloned()
    }

    pub fn by_name(&self, name: &str) -> Option<Machine> {
        self.lock()
            .iter()
            .find(|m| m.name == name || m.id == name)
            .cloned()
    }

    /// 同一 SSH 目标 + session 只保留一条记录；名称冲突时自动加后缀。
    pub fn ensure(
        &self,
        ssh: SshConnectionConfig,
        requested_name: Option<String>,
        session: Option<String>,
    ) -> Result<Machine, String> {
        if let Some(session) = session.as_deref() {
            super::validate_session(session)?;
        }
        reject_inline_credentials(&ssh)?;
        let mut machines = self.lock();
        if let Some(existing) = machines
            .iter_mut()
            .find(|m| m.ssh.id() == ssh.id() && m.session == session)
        {
            // 认证引用/超时/代理等可能在上次连接后被用户修改，更新配置但
            // 保留稳定 id 与地址名。
            //
            // 以前这里写 `ssh.use_system_proxy = existing.ssh.use_system_proxy;`
            // 想"保留代理选择"，但那个值恒为 false——字段是 `serde(skip)`，
            // `existing` 来自 `machines.json`。结果是从 GUI 传过来的选择每次
            // 都被抹掉。现在代理标记随请求显式送达（见 `add_machine`），
            // 语义就是"以本次连接的选择为准"，直接采用即可。
            //
            // 只在真正变化时落盘：`ensure` 每次 attach / 恢复都会调用，
            // 无条件重写 `machines.json` 既慢又会制造无谓的磁盘写。
            // 代理标记不落盘（`serde(skip)`），只更新内存。
            let changed = existing.ssh != ssh;
            existing.ssh = ssh;
            let machine = existing.clone();
            if changed {
                self.save_locked(&machines)?;
            }
            return Ok(machine);
        }

        let name = unique_name(
            requested_name
                .or_else(|| ssh.nickname.clone())
                .unwrap_or_else(|| default_name(&ssh)),
            &machines,
        );
        let machine = Machine {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            ssh,
            session,
            remote_core_id: None,
            hostname: None,
            version: None,
            keeps_running_after_logout: None,
            logout_linger_user: None,
        };
        machines.push(machine.clone());
        self.save_locked(&machines)?;
        Ok(machine)
    }

    pub fn remove(&self, name_or_id: &str) -> Option<Machine> {
        let mut machines = self.lock();
        let pos = machines
            .iter()
            .position(|m| m.name == name_or_id || m.id == name_or_id)?;
        let machine = machines.remove(pos);
        if let Err(e) = self.save_locked(&machines) {
            log::warn!("无法保存删除后的机器表: {e}");
        }
        Some(machine)
    }

    /// 按**已有条目名/id** 原地更新配置，不新建条目。
    ///
    /// [`Self::ensure`] 用 `ssh.id()`（含昵称）匹配：用户在 Host 表单里改了
    /// 昵称后再恢复标签，就会凭空多出一条机器记录。恢复路径手里有旧地址的
    /// 前缀（也就是条目名），那才是稳定的机器身份，用它定位才不会越同步越多。
    pub fn update_ssh(&self, target: &str, ssh: SshConnectionConfig) -> Option<Machine> {
        if reject_inline_credentials(&ssh).is_err() {
            log::warn!("拒绝同步机器 {target} 的配置：包含内联明文凭据");
            return None;
        }
        let mut machines = self.lock();
        let machine = machines
            .iter_mut()
            .find(|m| m.name == target || m.id == target)?;
        let changed = machine.ssh != ssh;
        machine.ssh = ssh;
        let updated = machine.clone();
        if changed && let Err(e) = self.save_locked(&machines) {
            log::warn!("无法保存更新后的机器配置: {e}");
        }
        Some(updated)
    }

    pub fn update_identity(&self, id: &str, hello: &Value) {
        let mut machines = self.lock();
        let Some(machine) = machines.iter_mut().find(|m| m.id == id) else {
            return;
        };
        let remote_core_id = hello["core_id"].as_str().map(str::to_owned);
        let hostname = hello["hostname"].as_str().map(str::to_owned);
        let version = hello["version"].as_str().map(str::to_owned);
        let keeps_running_after_logout = hello["keeps_running_after_logout"].as_bool();
        let logout_linger_user = hello["logout_linger_user"].as_str().map(str::to_owned);
        let changed = machine.remote_core_id != remote_core_id
            || machine.hostname != hostname
            || machine.version != version
            || machine.keeps_running_after_logout != keeps_running_after_logout
            || machine.logout_linger_user != logout_linger_user;
        if !changed {
            return;
        }
        machine.remote_core_id = remote_core_id;
        machine.hostname = hostname;
        machine.version = version;
        machine.keeps_running_after_logout = keeps_running_after_logout;
        machine.logout_linger_user = logout_linger_user;
        if let Err(e) = self.save_locked(&machines) {
            log::warn!("无法保存远端 core 身份: {e}");
        }
    }

    fn save_locked(&self, machines: &[Machine]) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(machines).map_err(|e| e.to_string())?;
        support::fs_atomic::atomic_write_private(&self.path, &bytes, true)
            .map_err(|e| e.to_string())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Machine>> {
        self.machines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn default_name(ssh: &SshConnectionConfig) -> String {
    let host = ssh.host.trim();
    let host = host.split(':').next().unwrap_or(host);
    let candidate: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(32)
        .collect();
    let candidate = candidate.trim_matches(['-', '.']);
    if candidate.is_empty() {
        "machine".to_string()
    } else {
        candidate.to_string()
    }
}

fn clean_name(name: &str) -> String {
    let clean: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(32)
        .collect();
    let clean = clean.trim_matches(['-', '.']);
    if clean.is_empty() {
        "machine".to_string()
    } else {
        clean.to_string()
    }
}

fn unique_name(requested: String, machines: &[Machine]) -> String {
    let base = clean_name(&requested);
    if !machines.iter().any(|m| m.name == base) {
        return base;
    }
    for n in 2.. {
        let candidate = format!("{base}-{n}");
        if !machines.iter().any(|m| m.name == candidate) {
            return candidate;
        }
    }
    unreachable!()
}

/// line 的连接状态。与“终端程序退出”严格分开：机器掉线时终端记录仍保留。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkKind {
    Connecting,
    Installing,
    Updating,
    Connected,
    NeedsLogin,
    CoreMissing,
    Incompatible,
    InstallFailed,
    Unreachable,
    /// 对端 core 换了身份：同一 SSH 目标上现在跑的是另一个 core。
    ///
    /// 与 [`Self::Incompatible`] 分开是必要的：那一种是「这个 core 太旧/太新，
    /// 更新它就能继续用」，这一种是「对方已经是另一个东西了，本机记的身份
    /// 永远对不上」。前者能自动更新，后者只能由用户确认重建机器条目。
    Rebuilt,
}

impl LinkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Installing => "installing",
            Self::Updating => "updating",
            Self::Connected => "connected",
            Self::NeedsLogin => "needs_login",
            Self::CoreMissing => "core_missing",
            Self::Incompatible => "incompatible",
            Self::InstallFailed => "install_failed",
            Self::Unreachable => "unreachable",
            Self::Rebuilt => "rebuilt",
        }
    }
}

/// 机器被重建时的说明文案。
///
/// 客户端靠 `kind: rebuilt` 判断这一种失败，不靠这段文案——文案会随版本
/// 变化，拿中文子串去匹配迟早出错。这里把新身份写进括号只是为了排障时
/// 能在日志和错误页上直接看到“对端现在是哪个 core”。
pub fn rebuilt_message(remote_core_id: &str) -> String {
    format!("远端 core 已更换（新身份 {remote_core_id}）")
}

#[derive(Clone, Debug)]
struct LinkStatus {
    kind: LinkKind,
    since_ms: u64,
    why: Option<String>,
}

#[derive(Clone)]
struct LiveLine {
    generation: u64,
    client: Arc<Client>,
    /// 建立这条 line 时用的 SSH 配置。
    ///
    /// 用来判断"用户改了 host/port/认证之后，这条 line 还在对着旧目标
    /// 说话"。只存与本机身份相关的那部分（`PartialEq` 已经把代理标记与
    /// 时间戳排除在外）。
    config: SshConnectionConfig,
}

struct RuntimeState {
    status: LinkStatus,
    live: Option<LiveLine>,
    generation: u64,
}

/// 一个进程内的远端 line，负责连接、握手、重连与远端调用。
pub struct MachineRuntime {
    book: Arc<MachineBook>,
    id: String,
    state: Mutex<RuntimeState>,
    changed: Condvar,
    stop: AtomicBool,
    install_requested: AtomicBool,
    install_force: AtomicBool,
    /// 端口转发对齐是否已有一个任务在跑：定时刷新和「line 刚连上」可能
    /// 同时触发，叠加会并发建两条隧道（最后还是会被串行化，但白连一次）。
    port_forward_inflight: AtomicBool,
    /// 对齐进行中又收到了新需求：当前任务结束后必须再对齐一次，
    /// 否则「刚改完规则」的那一次可能被丢掉，要等 30 秒复查才生效。
    port_forward_pending: AtomicBool,
}

impl MachineRuntime {
    pub fn start(book: Arc<MachineBook>, id: String) -> Arc<Self> {
        let runtime = Arc::new(Self {
            book,
            id: id.clone(),
            state: Mutex::new(RuntimeState {
                status: LinkStatus {
                    kind: LinkKind::Connecting,
                    since_ms: now_ms(),
                    why: None,
                },
                live: None,
                generation: 0,
            }),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            install_requested: AtomicBool::new(false),
            install_force: AtomicBool::new(false),
            port_forward_inflight: AtomicBool::new(false),
            port_forward_pending: AtomicBool::new(false),
        });
        let supervisor = runtime.clone();
        std::thread::Builder::new()
            .name(format!("machine-{id}"))
            .spawn(move || supervisor.supervise())
            .map(|_| runtime.clone())
            .unwrap_or_else(|e| {
                log::error!("无法启动机器监督线程: {e}");
                runtime.set_down(LinkKind::Unreachable, format!("无法启动监督线程: {e}"));
                runtime
            })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn error_kind(&self) -> &'static str {
        self.status().kind.as_str()
    }

    pub fn machine(&self) -> Option<Machine> {
        self.book.get(&self.id)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let line = {
            let mut state = self.lock_state();
            state.live.take().map(|live| live.client)
        };
        if let Some(client) = line {
            client.close();
        }
        self.changed.notify_all();
    }

    /// 这台机器是否已被移除（监督线程与所有中继线程的退出条件）。
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// 配置（host/port/认证/端口转发）变了就作废当前 line，让监督线程按新
    /// 配置重拨。
    ///
    /// 只在"确实变了"时动手：`ensure` 每次连接都会被调用，无条件重拨会让
    /// 每条 GUI 请求都踢掉一条健康的 SSH 连接。
    pub fn invalidate_if_config_changed(&self, current: &SshConnectionConfig) {
        let stale = {
            let state = self.lock_state();
            state
                .live
                .as_ref()
                .is_some_and(|line| !line.config.same_connection_target(current))
        };
        if !stale {
            return;
        }
        let generation = self.lock_state().live.as_ref().map(|line| line.generation);
        if let Some(generation) = generation {
            log::info!("机器 {} 的连接配置已变更，作废当前 line", self.id);
            self.invalidate_line(generation, "连接配置已变更");
        }
    }

    /// 请求监督线程安装/更新 core。`force` 为 true 时即使版本相同也重新
    /// 下载并替换（用于修复损坏的远端二进制）。
    pub fn request_install(&self, force: bool) {
        self.install_force.fetch_or(force, Ordering::SeqCst);
        self.install_requested.store(true, Ordering::SeqCst);
        self.changed.notify_all();
    }

    pub fn view(&self) -> Value {
        let machine = self.machine().unwrap_or_else(|| Machine {
            id: self.id.clone(),
            name: self.id.clone(),
            ssh: SshConnectionConfig::new("unknown", "unknown", ssh::config::AuthMethod::Auto),
            session: None,
            remote_core_id: None,
            hostname: None,
            version: None,
            keeps_running_after_logout: None,
            logout_linger_user: None,
        });
        let state = self.lock_state();
        let mut view = machine.view();
        let object = view.as_object_mut().expect("machine view is an object");
        object.insert("state".into(), json!(state.status.kind.as_str()));
        object.insert(
            "since_ms".into(),
            if state.status.kind == LinkKind::Connected {
                Value::Null
            } else {
                json!(state.status.since_ms)
            },
        );
        object.insert(
            "why".into(),
            state
                .status
                .why
                .as_ref()
                .map(|why| json!(why))
                .unwrap_or(Value::Null),
        );
        object.insert("generation".into(), json!(state.generation));
        drop(state);
        // 端口转发状态放在 view 里，`machine.add` / `machine.list` / 合并列表
        // 都能直接带出去，不需要额外的推送通道。取报告必须在释放运行时状态
        // 锁之后：tunnel 自己有一把锁，别嵌套两把无关的锁。
        object.insert("port_forward".into(), self.port_forward_report());
        view
    }

    /// 该机器当前的端口转发状态（不等待隧道建立）。
    pub fn port_forward_report(&self) -> Value {
        let report = ssh::tunnel::report_for_owner(&port_forward_owner(&self.id));
        serde_json::to_value(report).unwrap_or(Value::Null)
    }

    /// 异步把该机器的端口转发对齐到「同一主机所有机器条目的并集」。
    ///
    /// 不阻塞监督线程：隧道要建 SSH 连接、逐条请求远端监听，放在 supervisor
    /// 的循环里会把状态刷新和重拨都拖慢。失败只记日志（并体现在 `view()`
    /// 的 `port_forward` 里），不影响终端连接。
    fn refresh_port_forwards(self: &Arc<Self>) {
        if self.is_stopped() {
            return;
        }
        let Some(machine) = self.machine() else {
            return;
        };
        let has_rules = machine
            .ssh
            .port_forwards
            .iter()
            .any(ssh::port_forward::PortForwardRule::is_complete);
        // 自己没规则也要看一眼：同一主机可能存了另一份配置（认证方式不同）
        // 且它登记了规则，而那份配置的 line 一直连不上。这台机器连上了，
        // 就应该按并集把整台主机的转发建起来。
        if !has_rules
            && !ssh::tunnel::has_live_tunnel(&machine.ssh)
            && !ssh::tunnel::host_has_demand(&machine.ssh)
        {
            return;
        }
        if self.port_forward_inflight.swap(true, Ordering::SeqCst) {
            // 已有任务在跑：把这次需求记下来，等它结束后再对齐一次。
            // 直接丢掉会让「用户刚改的规则」要等 30 秒复查才生效。
            self.port_forward_pending.store(true, Ordering::SeqCst);
            return;
        }

        let runtime = self.clone();
        let owner = port_forward_owner(&self.id);
        let label = machine.name.clone();
        let config = machine.ssh.clone();
        let timeout = Duration::from_secs(config.timeout.max(1));
        ssh::shared_runtime::shared_ssh_runtime().spawn(async move {
            let outcome =
                ssh::tunnel::acquire_owned(&config, &owner, &label, &config.port_forwards, timeout)
                    .await;
            runtime.port_forward_inflight.store(false, Ordering::SeqCst);

            // 机器在 acquire 期间被删除：owner 可能被重新写回注册表，
            // 这里再释放一次，避免留下幽灵需求。
            if runtime.is_stopped() {
                ssh::tunnel::release_owner(&owner);
                return;
            }

            for error in &outcome.errors {
                log::warn!("机器 {label} 端口转发失败: {error}");
            }
            // 30 秒复查在「什么都没有变」时也会走到这里。每台机器每天约
            // 2880 次，写 info 会让 deepcore.log 无意义地长大；没有变化时
            // 降到 debug，只有真正建/撤了监听或出了新错误才记一条。
            let changed = !outcome.established.is_empty()
                || !outcome.adopted.is_empty()
                || !outcome.errors.is_empty();
            let summary = format!(
                "机器 {label} 端口转发已对齐：新建 {}，复用 {}，接手 {}，失败 {}",
                outcome.established.len(),
                outcome.reused.len(),
                outcome.adopted.len(),
                outcome.errors.len() + outcome.suppressed_errors
            );
            if changed {
                log::info!("{summary}");
            } else {
                log::debug!("{summary}");
            }

            // 对齐期间又来了新需求：再跑一轮。规则已经从最新配置登记进
            // owner 表，这一轮会把并集拉到最新。
            if runtime.port_forward_pending.swap(false, Ordering::SeqCst) {
                runtime.refresh_port_forwards();
            }
        });
    }

    fn status(&self) -> LinkStatus {
        self.lock_state().status.clone()
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, RuntimeState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set_down(&self, kind: LinkKind, why: impl Into<String>) {
        let mut state = self.lock_state();
        let since_ms = if state.status.kind == LinkKind::Connected {
            now_ms()
        } else {
            state.status.since_ms
        };
        state.live = None;
        state.status = LinkStatus {
            kind,
            since_ms,
            why: Some(why.into()),
        };
        self.changed.notify_all();
    }

    fn set_connecting(&self) {
        let mut state = self.lock_state();
        if state.live.is_none() {
            state.status = LinkStatus {
                kind: LinkKind::Connecting,
                since_ms: now_ms(),
                why: None,
            };
            self.changed.notify_all();
        }
    }

    fn wait_for_line(&self, timeout: Duration) -> Result<LiveLine, String> {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock_state();
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return Err("机器已被移除".into());
            }
            if let Some(line) = &state.live {
                return Ok(line.clone());
            }
            // `rebuilt` 是终态：对端已经是另一个 core，本机的旧身份永远对不上，
            // 监督线程只会一直按退避重拨同一个失败的握手。等满超时没有意义，
            // 立刻把结论交给调用方，让它走“清掉旧条目 + 重新添加”。
            if state.status.kind == LinkKind::Rebuilt {
                return Err(state
                    .status
                    .why
                    .clone()
                    .unwrap_or_else(|| LinkKind::Rebuilt.as_str().to_string()));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let status = &state.status;
                return Err(status
                    .why
                    .clone()
                    .unwrap_or_else(|| status.kind.as_str().to_string()));
            }
            let (guard, _) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|p| p.into_inner());
            state = guard;
        }
    }

    fn wait_for_line_after(&self, generation: u64, timeout: Duration) -> Option<LiveLine> {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock_state();
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return None;
            }
            if let Some(line) = &state.live
                && line.generation > generation
            {
                return Some(line.clone());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (guard, _) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|p| p.into_inner());
            state = guard;
        }
    }

    fn current_line(&self) -> Option<LiveLine> {
        self.lock_state().live.clone()
    }

    /// 监督线程手里这条 line 是否仍是运行时当前使用的 line。
    ///
    /// `invalidate_line` 会把 `state.live` 清空，但不会让半开 SSH 的
    /// `Client::is_closed()` 立刻变 true。监督线程只看 is_closed 时会永远
    /// 留在 connected 循环里：状态已经是 unreachable，generation 却停在 1，
    /// GUI 的所有恢复请求都只能反复超时。
    fn line_is_current(&self, generation: u64) -> bool {
        self.lock_state()
            .live
            .as_ref()
            .is_some_and(|line| line.generation == generation)
    }

    fn call_now(&self, mut request: Value, timeout: Duration) -> Result<Value, String> {
        // **一个截止时间管两段。** 先等 line、再发请求；两段各自用满
        // `timeout` 会让整次调用翻倍（spawn 最长 120 秒，而 app 侧在
        // `MACHINE_SPAWN_TIMEOUT`（70 秒）就放弃了）。用户重试后远端
        // 会多出一个 shell，而它的地址从未返回——`close_terminal` 从此
        // 够不到它。
        let deadline = Instant::now() + timeout;
        let line = self.wait_for_line(timeout)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        match line.client.call_timeout(request.take(), remaining) {
            Ok(reply) => Ok(reply),
            Err(e) => {
                self.invalidate_line(line.generation, format!("远端调用失败: {e}"));
                // 带上机器名：多机器日志里"远端 core 没有响应"没法定位是谁。
                Err(format!(
                    "{}: 远端 core 没有响应: {e}",
                    self.machine()
                        .map(|m| m.name)
                        .unwrap_or_else(|| self.id.clone())
                ))
            }
        }
    }

    fn call_connected(&self, request: Value, timeout: Duration) -> Result<Value, String> {
        let Some(line) = self.current_line() else {
            return Err(self.status().why.unwrap_or_else(|| "机器未连接".into()));
        };
        // 这里不能因一次短超时就作废 line：列表/快照探测故意用 1~5 秒
        // 预算，慢线路上的正常拥塞会被误判成断线。恢复路径的 attach 和
        // spawn 各自使用长超时，并在那里负责作废真正的死 line。
        line.client
            .call_timeout(request, timeout)
            .map_err(|e| format!("远端 core 没有响应: {e}"))
    }

    /// 等一条仍在收字节的 line。
    ///
    /// SSH 半开连接不会让 `is_closed()` 立即变真。若调用方拿到一条已经
    /// 静默超过上限的 line 再发 attach，只会白等满 30 秒。这里先按 Herdr
    /// 的静默判据丢弃它，supervisor 会在同一轮立刻重拨。
    fn wait_for_usable_line(&self, timeout: Duration) -> Result<LiveLine, String> {
        self.wait_for_usable_line_for(timeout, REMOTE_SILENCE_TIMEOUT)
    }

    fn wait_for_usable_line_for(
        &self,
        timeout: Duration,
        silence_timeout: Duration,
    ) -> Result<LiveLine, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(self
                    .status()
                    .why
                    .unwrap_or_else(|| "等待远端 line 超时".into()));
            }
            let line = self.wait_for_line(remaining)?;
            if !line.client.silent_for(silence_timeout) {
                return Ok(line);
            }
            let why = format!("远端 line 已静默 {} 秒", silence_timeout.as_secs());
            self.invalidate_line(line.generation, why.clone());
            if Instant::now() >= deadline {
                return Err(why);
            }
        }
    }

    fn attach_once(
        &self,
        remote_address: &str,
        mut request: Value,
    ) -> Result<(Value, LiveLine, u32), String> {
        let line = self.wait_for_usable_line(REMOTE_CALL_TIMEOUT)?;
        request["op"] = json!("attach");
        request["address"] = json!(remote_address);
        let reply = match line.client.call_timeout(request, REMOTE_CALL_TIMEOUT) {
            Ok(reply) => reply,
            Err(e) => {
                // attach 是恢复界面的关键路径。超时说明这条 line 已经不足以
                // 承载首帧（半开 TCP、远端 core 重启、丢包打满窗口），必须
                // 丢弃它并让监督线程拨一条新 line，不能把错误页永久留在前台。
                self.invalidate_line(line.generation, format!("远端 attach 超时: {e}"));
                return Err(format!("远端 attach 失败: {e}"));
            }
        };
        if reply["ok"] != true {
            return Err(reply["error"]
                .as_str()
                .unwrap_or("远端拒绝 attach")
                .to_string());
        }
        let channel = reply["channel"]
            .as_u64()
            .ok_or_else(|| "远端 attach 回复缺少 channel".to_string())?
            as u32;
        Ok((reply, line, channel))
    }

    /// 丢弃指定 generation 的 line，让监督线程重新拨号。
    ///
    /// `Client::is_closed()` 只能发现 socket 已经关闭。SSH 半开（对端 core
    /// 已退出、链路恢复后旧 TCP 仍在）时它永远为 false，于是所有后续调用都
    /// 超时，而状态还显示 `connected`。这正是“重启 GUI 后远程终端一直卡在
    /// 恢复中”的根因。调用方在请求超时后显式作废它。
    ///
    /// 只作废 `generation` 仍然匹配的那一条：并发的多个调用可能同时超时，
    /// 旧调用不能误杀监督线程刚建立的新 line。
    fn invalidate_line(&self, generation: u64, why: impl Into<String>) {
        // **取 client 与写状态必须在同一个临界区。**
        //
        // 旧写法先在锁里 `take` 出 client、放锁、再交给 `set_down` 重新
        // 加锁写 `live = None`。中间这段窗口里监督线程可能刚好发布一条新
        // line，`set_down` 会把那条健康的 `Connected` 一起抹成 `Unreachable`
        // 并触发重拨。
        let why = why.into();
        let client = {
            let mut state = self.lock_state();
            let stale = state
                .live
                .as_ref()
                .is_some_and(|line| line.generation == generation);
            if !stale {
                return;
            }
            let since_ms = if state.status.kind == LinkKind::Connected {
                now_ms()
            } else {
                state.status.since_ms
            };
            let client = state.live.take().map(|live| live.client);
            state.status = LinkStatus {
                kind: LinkKind::Unreachable,
                since_ms,
                why: Some(format!("line 失活: {why}")),
            };
            client
        };
        log::warn!(
            "机器 {} 的 line generation {generation} 失活，关闭并重连: {why}",
            self.id
        );
        self.changed.notify_all();
        if let Some(client) = client {
            client.close();
        }
    }

    fn supervise(self: Arc<Self>) {
        let mut backoff = RECONNECT_MIN;
        let mut update_backoff = UPDATE_RETRY_MIN;
        let mut login_step = 0usize;
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            let Some(machine) = self.machine() else {
                return;
            };
            if self.install_requested.swap(false, Ordering::SeqCst) {
                let force = self.install_force.swap(false, Ordering::SeqCst);
                let line = { self.lock_state().live.take().map(|live| live.client) };
                if let Some(client) = line {
                    client.close();
                }
                let active_kind = if force {
                    LinkKind::Updating
                } else {
                    LinkKind::Installing
                };
                match self.install_core(&machine, force, active_kind) {
                    Ok(()) => {
                        backoff = RECONNECT_MIN;
                        login_step = 0;
                        self.sleep_or_stop(RECONNECT_MIN);
                        continue;
                    }
                    Err(e) => {
                        self.set_down(LinkKind::InstallFailed, e.clone());
                        log::warn!("机器 {} 手动安装失败: {e}", machine.name);
                        self.sleep_or_stop(backoff);
                        backoff = (backoff * 2).min(RECONNECT_MAX);
                        continue;
                    }
                }
            }
            self.set_connecting();
            let transport = match RemoteTransport::open(&machine.ssh, machine.session.as_deref()) {
                Ok(transport) => transport,
                Err(e) => {
                    let text = e.to_string();
                    let kind = classify_connect_error(&text);
                    self.set_down(kind, text.clone());
                    let wait = if kind == LinkKind::NeedsLogin {
                        let wait =
                            LOGIN_RECONNECT_STEPS[login_step.min(LOGIN_RECONNECT_STEPS.len() - 1)];
                        login_step = (login_step + 1).min(LOGIN_RECONNECT_STEPS.len() - 1);
                        wait
                    } else {
                        backoff
                    };
                    log::info!(
                        "机器 {} 连接失败（{}）: {text}；{:?} 后重试",
                        machine.name,
                        kind.as_str(),
                        wait
                    );
                    self.sleep_or_stop(wait);
                    backoff = (backoff * 2).min(RECONNECT_MAX);
                    continue;
                }
            };
            let diagnostics = transport.diagnostics();
            let (reader, writer) = transport.into_io();
            let client = match Client::from_transport(reader, writer) {
                Ok(client) => Arc::new(client),
                Err(e) => {
                    self.set_down(LinkKind::Unreachable, format!("无法建立远端协议连接: {e}"));
                    self.sleep_or_stop(backoff);
                    backoff = (backoff * 2).min(RECONNECT_MAX);
                    continue;
                }
            };

            let hello = match client.hello(None, REMOTE_HANDSHAKE_TIMEOUT) {
                Ok(hello) => hello,
                Err(e) => {
                    let stderr = diagnostics.snapshot();
                    let text = if stderr.contains(MISSING_MARKER) {
                        MISSING_MARKER.to_string()
                    } else if stderr.trim().is_empty() {
                        e.to_string()
                    } else {
                        format!("{e}: {}", stderr.trim())
                    };
                    let kind = classify_handshake_error(&e, &text);
                    client.close();
                    if kind == LinkKind::CoreMissing {
                        log::info!("机器 {} 没有 deepcore，尝试自动安装", machine.name);
                        match self.install_core(&machine, false, LinkKind::Installing) {
                            Ok(()) => {
                                backoff = RECONNECT_MIN;
                                update_backoff = UPDATE_RETRY_MIN;
                                login_step = 0;
                                self.sleep_or_stop(RECONNECT_MIN);
                                continue;
                            }
                            Err(install_error) => {
                                let message =
                                    format!("远端没有 deepcore，自动安装失败: {install_error}");
                                self.set_down(LinkKind::InstallFailed, message.clone());
                                log::warn!("机器 {} {message}", machine.name);
                                self.sleep_or_stop(update_backoff);
                                update_backoff = (update_backoff * 2).min(UPDATE_RETRY_MAX);
                                continue;
                            }
                        }
                    }
                    self.set_down(kind, text.clone());
                    let wait = if kind == LinkKind::NeedsLogin {
                        let wait =
                            LOGIN_RECONNECT_STEPS[login_step.min(LOGIN_RECONNECT_STEPS.len() - 1)];
                        login_step = (login_step + 1).min(LOGIN_RECONNECT_STEPS.len() - 1);
                        wait
                    } else {
                        backoff
                    };
                    log::info!(
                        "机器 {} 握手失败（{}）: {text}",
                        machine.name,
                        kind.as_str()
                    );
                    self.sleep_or_stop(wait);
                    backoff = (backoff * 2).min(RECONNECT_MAX);
                    continue;
                }
            };

            let remote_version = hello["version"].as_str().unwrap_or_default();
            if remote_version != deploy::core_version() {
                client.close();
                log::info!(
                    "机器 {} 的 core 版本 {} 与本机 {} 不一致，尝试更新",
                    machine.name,
                    remote_version,
                    deploy::core_version()
                );
                match self.install_core(&machine, false, LinkKind::Updating) {
                    Ok(()) => {
                        backoff = RECONNECT_MIN;
                        update_backoff = UPDATE_RETRY_MIN;
                        login_step = 0;
                        self.sleep_or_stop(RECONNECT_MIN);
                        continue;
                    }
                    Err(install_error) => {
                        let message = format!(
                            "远端 core 版本为 {remote_version}，需要 {}；自动更新失败: {install_error}",
                            deploy::core_version()
                        );
                        self.set_down(LinkKind::Incompatible, message.clone());
                        log::warn!("机器 {} {message}", machine.name);
                        self.sleep_or_stop(update_backoff);
                        update_backoff = (update_backoff * 2).min(UPDATE_RETRY_MAX);
                        continue;
                    }
                }
            }

            let remote_core_id = hello["core_id"].as_str().unwrap_or_default();
            if let Some(expected) = machine.remote_core_id.as_deref()
                && !expected.is_empty()
                && expected != remote_core_id
            {
                // 这不一定是"出错了"：远端重装、换了磁盘、或者身份文件刚从
                // tmpfs 挪到持久目录，都会让 id 变化。但它也不能被自动接受
                // ——本机记着的终端地址属于**那个** core，静默改写身份等于
                // 把两个不同的东西当成同一个。
                //
                // 所以这里明确停下，用独立的 `rebuilt` 类型交给客户端：GUI
                // 据此提示"这台机器被重建了"，由用户确认后才清掉旧条目重新
                // 添加。新旧 id 都写进日志，排障时能直接看到是哪一个。
                log::warn!(
                    "机器 {} 的 core 身份已变化（期望 {expected}，实际 {remote_core_id}），需要用户确认重建",
                    machine.name
                );
                self.set_down(LinkKind::Rebuilt, rebuilt_message(remote_core_id));
                self.sleep_or_stop(backoff);
                backoff = (backoff * 2).min(RECONNECT_MAX);
                continue;
            }

            self.book.update_identity(&self.id, &hello);
            let generation = {
                let mut state = self.lock_state();
                state.generation += 1;
                let generation = state.generation;
                state.status = LinkStatus {
                    kind: LinkKind::Connected,
                    since_ms: now_ms(),
                    why: None,
                };
                state.live = Some(LiveLine {
                    generation,
                    client: client.clone(),
                    config: machine.ssh.clone(),
                });
                self.changed.notify_all();
                generation
            };
            log::info!(
                "机器 {} 已连接（{}，generation {generation}）",
                machine.name,
                hello["hostname"].as_str().unwrap_or("unknown")
            );
            // 每次 line 连上都对齐一次：隧道按主机共享，line 重连不代表
            // 隧道断了，`plan` 会复用已装好的规则，不会重复请求监听。
            self.refresh_port_forwards();
            backoff = RECONNECT_MIN;
            update_backoff = UPDATE_RETRY_MIN;
            login_step = 0;
            let mut next_status = Instant::now() + STATUS_REFRESH;
            let mut next_port_forward = Instant::now() + PORT_FORWARD_REFRESH;

            while !self.stop.load(Ordering::SeqCst)
                && !client.is_closed()
                && !self.install_requested.load(Ordering::SeqCst)
            {
                if Instant::now() >= next_port_forward {
                    next_port_forward = Instant::now() + PORT_FORWARD_REFRESH;
                    self.refresh_port_forwards();
                }
                if client.silent_for(REMOTE_SILENCE_TIMEOUT) {
                    self.invalidate_line(
                        generation,
                        format!("远端 line 已静默 {} 秒", REMOTE_SILENCE_TIMEOUT.as_secs()),
                    );
                    break;
                }
                // 调用方在 attach/call 超时后会用 invalidate_line 替换掉
                // `state.live`。半开 TCP 不会触发 is_closed，因此这里必须
                // 主动发现“本 generation 已被作废”，退出旧连接并重新拨号。
                if !self.line_is_current(generation) {
                    break;
                }
                if Instant::now() >= next_status {
                    next_status = Instant::now() + STATUS_REFRESH;
                    match client.call_timeout(json!({"op": "server.status"}), STATUS_TIMEOUT) {
                        Ok(status) if status["ok"] == true => {
                            self.book.update_identity(&self.id, &status);
                        }
                        Ok(status) => {
                            log::debug!(
                                "机器 {} 的状态刷新被拒绝: {}",
                                machine.name,
                                status["error"].as_str().unwrap_or("unknown")
                            );
                        }
                        Err(_) if client.is_closed() => break,
                        Err(e) => {
                            log::debug!("机器 {} 的状态刷新失败: {e}", machine.name);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            if self.install_requested.load(Ordering::SeqCst) {
                client.close();
                continue;
            }
            if !self.line_is_current(generation) {
                // invalidate_line 已经写好更具体的失败原因，不能再用笼统的
                // “line 已断开”覆盖。关闭旧 client 后立即开始新一次拨号。
                client.close();
                continue;
            }
            self.set_down(LinkKind::Unreachable, "line 已断开");
            client.close();
            // 远端 core 重启后 holder 仍在，立刻重拨就能接回同一批终端。
            self.sleep_or_stop(RECONNECT_MIN);
        }
    }

    fn sleep_or_stop(&self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while !self.stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            if self.install_requested.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100).min(duration));
        }
    }

    fn install_core(
        &self,
        machine: &Machine,
        force: bool,
        active_kind: LinkKind,
    ) -> Result<(), String> {
        self.set_down(
            active_kind,
            if force {
                "正在重新安装远端 core"
            } else if active_kind == LinkKind::Updating {
                "正在更新远端 core"
            } else {
                "正在安装远端 core"
            },
        );
        let mode = if force {
            InstallMode::Force
        } else {
            InstallMode::Ensure
        };
        let outcome = deploy::ensure_remote_core(&machine.ssh, machine.session.as_deref(), mode)?;
        match outcome {
            InstallOutcome::Installed {
                version,
                previous_version,
                ..
            } => {
                log::info!(
                    "机器 {} 的 deepcore 已安装为 {version}（原版本 {}），holder 保持不变",
                    machine.name,
                    previous_version.as_deref().unwrap_or("无")
                );
                Ok(())
            }
            InstallOutcome::AlreadyInstalled { version, .. } => {
                if active_kind == LinkKind::Updating {
                    // 版本不一致但磁盘上已是新版本：直接重启旧 core，否则
                    // 监督线程会一直连回旧进程并重复走这条失败路径。
                    deploy::restart_remote_core_only(&machine.ssh, machine.session.as_deref())?;
                    return Ok(());
                }
                if force {
                    return Ok(());
                }
                Err(format!(
                    "远端已安装 deepcore {version}，但仍无法完成握手；请检查远端运行时目录或手动修复"
                ))
            }
        }
    }
}

fn classify_connect_error(error: &str) -> LinkKind {
    let lower = error.to_ascii_lowercase();
    if lower.contains("permission denied")
        || lower.contains("authentication")
        || lower.contains("认证被拒绝")
        || lower.contains("所有默认密钥")
        || lower.contains("no auth method")
    {
        LinkKind::NeedsLogin
    } else {
        LinkKind::Unreachable
    }
}

fn classify_handshake_error(error: &io::Error, text: &str) -> LinkKind {
    if text.contains(MISSING_MARKER) {
        LinkKind::CoreMissing
    } else if error.kind() == io::ErrorKind::Unsupported {
        LinkKind::Incompatible
    } else if error.kind() == io::ErrorKind::PermissionDenied
        || classify_connect_error(text) == LinkKind::NeedsLogin
        || classify_connect_error(&error.to_string()) == LinkKind::NeedsLogin
    {
        LinkKind::NeedsLogin
    } else {
        LinkKind::Unreachable
    }
}

/// 机器集合：配置 + 每台机器的运行时。
pub struct Machines {
    book: Arc<MachineBook>,
    runtimes: Mutex<HashMap<String, Arc<MachineRuntime>>>,
}

impl Machines {
    pub fn load_default() -> Arc<Self> {
        Self::from_book(MachineBook::load_default())
    }

    pub fn empty() -> Arc<Self> {
        Self::from_book(Arc::new(MachineBook::empty(MachineBook::default_path())))
    }

    fn from_book(book: Arc<MachineBook>) -> Arc<Self> {
        let machines = Arc::new(Self {
            book: book.clone(),
            runtimes: Mutex::new(HashMap::new()),
        });
        let snapshot = book.snapshot();
        // 先把所有机器条目的转发需求登记进共享隧道，再启动监督线程。
        // 同一主机可能有多份配置：先登记完，第一个连上的 line 就能看到完整
        // 并集；否则它只会按自己那份规则建隧道，另一份稍后再把规则改掉。
        for machine in &snapshot {
            ssh::tunnel::register_owner(
                &machine.ssh,
                &port_forward_owner(&machine.id),
                &machine.name,
                &machine.ssh.port_forwards,
            );
        }
        for machine in snapshot {
            machines.start_runtime(machine.id);
        }
        machines
    }

    pub fn ensure(
        &self,
        ssh: SshConnectionConfig,
        name: Option<String>,
        session: Option<String>,
    ) -> Result<Machine, String> {
        let machine = self.book.ensure(ssh, name, session)?;
        // 配置（含端口转发规则）可能在上次连接后被用户改过：先更新 owner，
        // 即使 line 已经连着，隧道也会按新的并集增量对齐。
        ssh::tunnel::register_owner(
            &machine.ssh,
            &port_forward_owner(&machine.id),
            &machine.name,
            &machine.ssh.port_forwards,
        );
        let mut runtimes = self
            .runtimes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match runtimes.get(&machine.id) {
            Some(runtime) => {
                // **连接目标变了就必须作废现有 line。**
                //
                // `MachineBook::ensure` 只更新 `machines.json` 里的配置，而
                // 活着的 line 用的是建连时的 host/port/认证。用户改了端口
                // 或换了主机后，旧实现会继续对着**旧目标**说话，直到 45 秒
                // 静默超时把它作废——这期间的所有操作都打到了错误的机器上。
                //
                // 只改端口转发规则不在此列：转发由独立的共享隧道承担，
                // line 不需要为它重拨。
                runtime.invalidate_if_config_changed(&machine.ssh);
                // 只在**已有活着的 line** 时立刻对齐隧道：刚创建的 runtime
                // 还没连上，这时候去建隧道会并发发起第二条 SSH 连接
                // （密码 / Touch ID 会弹两次）。连上之后 supervisor 会自己
                // 触发一次，30 秒复查也会兜住后续修改。
                if runtime.current_line().is_some() {
                    runtime.refresh_port_forwards();
                }
            }
            None => {
                let runtime = MachineRuntime::start(self.book.clone(), machine.id.clone());
                runtimes.insert(machine.id.clone(), runtime);
            }
        }
        Ok(machine)
    }

    pub fn remove(&self, name_or_id: &str) -> Option<Machine> {
        let machine = self.book.remove(name_or_id)?;
        let runtime = self
            .runtimes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&machine.id);
        if let Some(runtime) = runtime {
            runtime.stop();
        }
        // 撤销这台机器独有的规则；同一主机上其它条目的并集保留。
        ssh::tunnel::release_owner(&port_forward_owner(&machine.id));
        Some(machine)
    }

    /// 把已有条目的配置同步成最新（不新建条目），并让隧道按新规则对齐。
    ///
    /// 用于「恢复一个已有标签」：用户可能在这期间改过 `ssh.json` 里的端口
    /// 转发规则、认证或超时，但地址前缀没变。按地址前缀定位条目比按
    /// [`Self::ensure`] 的 `ssh.id()`（含昵称）更可靠——后者会多建一条。
    pub fn sync_config(&self, target: &str, ssh: SshConnectionConfig) -> Option<Machine> {
        let machine = self.book.update_ssh(target, ssh)?;
        ssh::tunnel::register_owner(
            &machine.ssh,
            &port_forward_owner(&machine.id),
            &machine.name,
            &machine.ssh.port_forwards,
        );
        if let Some(runtime) = self.runtime(&machine.id) {
            runtime.invalidate_if_config_changed(&machine.ssh);
            // 与 `ensure` 同理：line 还没连上时不要在后台另外发起一条 SSH
            // 连接；连上后 supervisor 会按并集对齐。
            if runtime.current_line().is_some() {
                runtime.refresh_port_forwards();
            }
        }
        Some(machine)
    }

    /// 请求安装/更新远端 core。真正工作由该机器的监督线程完成，避免
    /// 一条 app 控制请求阻塞整个本地 core 的连接线程。
    pub fn request_install(&self, name_or_id: &str, force: bool) -> Result<Value, String> {
        let runtime = self
            .find(name_or_id)
            .ok_or_else(|| "没有这台机器".to_string())?;
        runtime.request_install(force);
        Ok(runtime.view())
    }

    pub fn list(&self) -> Vec<Value> {
        self.book
            .snapshot()
            .into_iter()
            .map(|machine| {
                self.runtime(&machine.id)
                    .map(|runtime| runtime.view())
                    .unwrap_or_else(|| machine.view())
            })
            .collect()
    }

    pub fn runtime(&self, id: &str) -> Option<Arc<MachineRuntime>> {
        self.runtimes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    pub fn find(&self, name_or_id: &str) -> Option<Arc<MachineRuntime>> {
        let machine = self.book.by_name(name_or_id)?;
        self.runtime(&machine.id)
    }

    /// 把 `name/t3` 或 `id/t3` 拆成运行时与远端裸地址。
    pub fn resolve(&self, address: &str) -> Option<(Arc<MachineRuntime>, String)> {
        let (prefix, rest) = address.split_once('/')?;
        if prefix.is_empty() || rest.is_empty() || rest.contains('/') {
            return None;
        }
        Some((self.find(prefix)?, rest.to_string()))
    }

    pub fn spawn(&self, machine: &str, mut request: Value) -> Result<Value, String> {
        let runtime = self
            .find(machine)
            .ok_or_else(|| format!("未知机器 {machine}"))?;
        request.as_object_mut().map(|o| o.remove("machine"));
        request["op"] = json!("spawn");
        let mut reply = runtime.call_now(request, MACHINE_START_TIMEOUT)?;
        if reply["ok"] == true
            && let Some(address) = reply["address"].as_str()
        {
            let name = runtime
                .machine()
                .map(|m| m.name)
                .unwrap_or_else(|| machine.to_string());
            reply["address"] = json!(format!("{name}/{address}"));
        }
        Ok(reply)
    }

    pub fn call_address(
        &self,
        address: &str,
        mut request: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, String> {
        let Some((runtime, remote_address)) = self.resolve(address) else {
            return Ok(None);
        };
        request["address"] = json!(remote_address);
        let mut reply = runtime.call_connected(request, timeout)?;
        localize_reply(&runtime, &mut reply);
        Ok(Some(reply))
    }

    /// 合并本地调用：远端列表失败不阻塞本地列表，只把机器状态带回去。
    pub fn terminals(&self, timeout: Duration) -> (Vec<Value>, Vec<Value>) {
        let runtimes: Vec<Arc<MachineRuntime>> = self
            .runtimes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        // 每台机器一次 `list`，彼此独立 → fork-join。
        //
        // 用 `thread::scope` 而不是若干 `thread::spawn` + `mpsc`：作用域保证
        // 所有线程在返回前 join，既不会留下没人管的游离线程（旧写法在超时
        // 后直接返回，那些线程还在跑并各自持着一个 `Arc<MachineRuntime>`），
        // 也省掉手工 fan-in。
        //
        // 单次调用本身有上界（`call_connected` 内部按 per-call 超时收），
        // 所以 join 不会无限等；这里再把 per-call 预算钳到调用方给的整体
        // 预算之内，保证整个函数不超过 `timeout`。
        let per_call = timeout.min(REMOTE_LIST_TIMEOUT);
        let results: Vec<(Arc<MachineRuntime>, Result<Value, String>)> =
            std::thread::scope(|scope| {
                let handles: Vec<_> = runtimes
                    .into_iter()
                    .map(|runtime| {
                        let runtime_for_call = runtime.clone();
                        let handle = scope.spawn(move || {
                            runtime_for_call.call_connected(json!({"op": "list"}), per_call)
                        });
                        (runtime, handle)
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|(runtime, handle)| {
                        let result = handle
                            .join()
                            .unwrap_or_else(|_| Err("远端 list 线程异常退出".to_string()));
                        (runtime, result)
                    })
                    .collect()
            });

        let mut terminals = Vec::new();
        let mut states = Vec::new();
        for (runtime, result) in results {
            match result {
                Ok(mut reply) if reply["ok"] == true => {
                    localize_reply(&runtime, &mut reply);
                    if let Some(items) = reply["terminals"].as_array() {
                        terminals.extend(items.iter().cloned());
                    }
                }
                Ok(_) | Err(_) => {}
            }
            states.push(runtime.view());
        }
        // 超时没回的机器也出现在状态里，用户能看到它在连接而不是“凭空消失”。
        for machine in self.list() {
            if !states.iter().any(|state| state["id"] == machine["id"]) {
                states.push(machine);
            }
        }
        (terminals, states)
    }

    pub fn attach(
        &self,
        machine: &str,
        remote_address: &str,
        request: Value,
        local_channel: u32,
        sink: async_channel::Sender<Frame>,
    ) -> Result<(Value, RemoteAttachment), String> {
        let runtime = self
            .find(machine)
            .ok_or_else(|| format!("未知机器 {machine}"))?;
        let size = request
            .get("cols")
            .and_then(Value::as_u64)
            .zip(request.get("rows").and_then(Value::as_u64))
            .map(|(cols, rows)| {
                (
                    cols.min(u16::MAX as u64) as u16,
                    rows.min(u16::MAX as u64) as u16,
                )
            });
        let (mut reply, line, remote_channel) = runtime.attach_once(remote_address, request)?;
        let receiver = line.client.attach_channel(remote_channel);
        let attachment = RemoteAttachment {
            runtime: runtime.clone(),
            remote_address: remote_address.to_string(),
            bound: Arc::new(Mutex::new(Some(BoundChannel {
                generation: line.generation,
                channel: remote_channel,
            }))),
            size: Arc::new(Mutex::new(size)),
            stop: Arc::new(AtomicBool::new(false)),
        };
        localize_reply(&runtime, &mut reply);
        let relay = attachment.clone();
        let generation = line.generation;
        // 中继线程创建失败时必须先退订：否则远端仍为我们推数据、额度只减
        // 不增，最后停在 `NeedsPaint` 谁也救不回来。
        if let Err(e) = std::thread::Builder::new()
            .name("machine-attach".into())
            .spawn(move || relay.run(receiver, generation, local_channel, sink))
        {
            attachment.detach();
            return Err(format!("无法启动远端终端中继: {e}"));
        }
        Ok((reply, attachment))
    }

    fn start_runtime(&self, id: String) {
        let runtime = MachineRuntime::start(self.book.clone(), id.clone());
        self.runtimes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, runtime);
    }
}

fn localize_reply(runtime: &MachineRuntime, reply: &mut Value) {
    let Some(name) = runtime.machine().map(|m| m.name) else {
        return;
    };
    if let Some(address) = reply.get_mut("address")
        && let Some(raw) = address.as_str().map(str::to_owned)
        && !raw.contains('/')
    {
        *address = json!(format!("{name}/{raw}"));
    }
    if let Some(terminals) = reply.get_mut("terminals").and_then(Value::as_array_mut) {
        for terminal in terminals {
            if let Some(address) = terminal.get_mut("address")
                && let Some(raw) = address.as_str().map(str::to_owned)
                && !raw.contains('/')
            {
                *address = json!(format!("{name}/{raw}"));
            }
        }
    }
}

/// 远端通道号与其所属的 line 代际绑定。
///
/// 断线重连时 supervisor 会先发布 generation N+1 的新 line，随后 `RemoteAttachment::run`
/// 才完成新 line 上的 `attach_once` 并获得新的 `channel`。两者必须原子绑定并在发送前
/// 校验 `line.generation == bound.generation`，否则旧 channel 号会被误投到新 line 上
/// 恰好同号的另一个终端。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BoundChannel {
    generation: u64,
    channel: u32,
}

/// 一个 app 连接对远端终端的订阅。可克隆给中继线程共享停止标志。
#[derive(Clone)]
pub struct RemoteAttachment {
    runtime: Arc<MachineRuntime>,
    remote_address: String,
    bound: Arc<Mutex<Option<BoundChannel>>>,
    size: Arc<Mutex<Option<(u16, u16)>>>,
    stop: Arc<AtomicBool>,
}

impl RemoteAttachment {
    pub fn send(&self, kind: Kind, payload: Vec<u8>) {
        let Some(bound) = *self
            .bound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        else {
            return;
        };
        if let Some(line) = self.runtime.current_line()
            && line.generation == bound.generation
        {
            let _ = line.client.send(Frame::new(bound.channel, kind, payload));
        }
    }

    pub fn resize(&self, cols: u16, rows: u16, payload: Vec<u8>) {
        *self
            .size
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((cols, rows));
        self.send(Kind::Resize, payload);
    }

    pub fn detach(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let bound = self
            .bound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(bound) = bound
            && let Some(line) = self.runtime.current_line()
            && line.generation == bound.generation
        {
            let _ = line.client.call_timeout(
                json!({"op": "detach", "channel": bound.channel}),
                Duration::from_secs(1),
            );
            // **必须注销本地的接收端。**
            //
            // `run` 阻塞在 `receiver.recv_blocking()`：置 `stop` 唤不醒它，
            // 而 detach 之后远端不再产帧，于是它永远等下去——每关一个远端
            // 标签就漏一条线程加一个 `Arc<RemoteAttachment>`，直到整台机器
            // 被移除、`client.close()` 把所有 route sender 一起丢弃。
            line.client.detach_channel(bound.channel);
        }
    }

    fn run(
        self,
        mut receiver: async_channel::Receiver<Frame>,
        mut generation: u64,
        local_channel: u32,
        sink: async_channel::Sender<Frame>,
    ) {
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            while let Ok(frame) = receiver.recv_blocking() {
                if self.stop.load(Ordering::SeqCst) {
                    return;
                }
                let close = frame.kind == Kind::Close;
                if sink
                    .try_send(Frame::new(local_channel, frame.kind, frame.payload))
                    .is_err()
                {
                    self.detach();
                    return;
                }
                if close {
                    return;
                }
            }

            // 流已断开：立刻解绑旧的 `(generation, channel)`，确保重连窗口内
            // 到达的按键/Resize/Credit 暂停丢弃、绝不跨代误投到新 line。
            *self
                .bound
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

            // 流断开不是终端结束：写一行提示，然后等同一台机器的新 line。
            let name = self
                .runtime
                .machine()
                .map(|m| m.name)
                .unwrap_or_else(|| "remote".into());
            let notice = format!("\x18\r\n[line to {name} lost; reconnecting...]\r\n");
            if sink
                .try_send(Frame::data(local_channel, notice.into_bytes()))
                .is_err()
            {
                self.detach();
                return;
            }

            // 流已经断了：先作废我们挂着的这一条 line。
            //
            // 不能只等 supervisor 的静默判据（45 秒）：半开 SSH 上它仍是
            // `is_current`，`wait_for_line_after` 会永远等不到更大的
            // generation——这正是"终端永久冻在最后一屏"的成因。作废之后
            // supervisor 立刻重拨，新 generation 由它递增。
            self.runtime
                .invalidate_line(generation, "attach 流中断，重建 line");

            // 恢复：一直等到重新挂上，或者确认终端已不存在。
            //
            // `generation` 只从成功的 attach 取（`line.generation`），绝不
            // 本地自增——它必须始终是运行时真的发布过的值，否则一定超前。
            loop {
                // **两个退出条件都要检查。** `wait_for_line_after` 在运行时
                // 停止时会**立刻**返回 `None`，而下面 `continue` 会不带任何
                // 睡眠地空转——100% CPU 直到进程退出。`MachineRuntime::stop`
                // 也不会去置 attachment 自己的 `stop`（那只由 `detach` 置），
                // 所以这里必须直接看运行时。
                if self.stop.load(Ordering::SeqCst) || self.runtime.is_stopped() {
                    return;
                }
                if self
                    .runtime
                    .wait_for_line_after(generation, Duration::from_millis(500))
                    .is_none()
                {
                    continue;
                }
                let mut request = json!({"op": "attach", "history": 0});
                if let Some((cols, rows)) = *self
                    .size
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                {
                    request["cols"] = json!(cols);
                    request["rows"] = json!(rows);
                }
                match self.runtime.attach_once(&self.remote_address, request) {
                    // `attach_once` 对 `ok != true` 一律返回 `Err`，所以拿到
                    // `Ok` 就一定是成功，不需要再判 `reply["ok"]`。
                    Ok((_, line, channel)) => {
                        // **必须是比我们手里更新的一条 line。** `attach_once`
                        // 内部只保证"拿到一条不静默的 line"，不保证它比传入的
                        // generation 大；若在旧 line 上反复 attach 成功，这里
                        // 会拿着同一个 generation 无限循环 attach 同一条线。
                        if line.generation <= generation {
                            log::debug!(
                                "attach 命中了旧 line（generation {} <= {generation}），等新的",
                                line.generation
                            );
                            self.runtime.sleep_or_stop(RECONNECT_MIN);
                            continue;
                        }
                        generation = line.generation;
                        *self
                            .bound
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(BoundChannel {
                                generation,
                                channel,
                            });
                        receiver = line.client.attach_channel(channel);
                        break;
                    }
                    // "终端已不存在"走的是错误分支——原来的
                    // `Ok(..) if kind == "not_found"` 永远不可达。
                    Err(error) if crate::session::is_missing_terminal_error(&error) => {
                        let _ = sink.try_send(Frame::new(
                            local_channel,
                            Kind::Close,
                            b"remote terminal no longer exists".to_vec(),
                        ));
                        return;
                    }
                    Err(error) => {
                        // 远端还没恢复（core 重启中 / 机器掉线）：等下一轮。
                        // 这里**不能**本地 generation += 1，那会让等待条件
                        // 永远不成立；靠 sleep 限速，靠 supervisor 出新 line。
                        log::debug!("远端 attach 失败，稍后重试: {error}");
                        self.runtime.sleep_or_stop(RECONNECT_MIN);
                    }
                }
            }
        }
    }
}

/// 一条 SSH 上的 framed 字节管道。
struct RemoteTransport {
    reader: ChannelReader,
    writer: ChannelWriter,
    diagnostics: RemoteDiagnostics,
}

impl RemoteTransport {
    fn open(config: &SshConnectionConfig, session: Option<&str>) -> io::Result<Self> {
        let config = config.clone();
        let command = remote_connect_command(session);
        let (tx_in, rx_in) = async_channel::bounded::<Vec<u8>>(64);
        let (tx_out, rx_out) = async_channel::bounded::<WireOut>(64);
        let diagnostics = RemoteDiagnostics::default();
        let task_diagnostics = diagnostics.clone();

        ssh::shared_runtime::shared_ssh_runtime().block_on(async move {
            let handler = SshClientHandler {
                host: config.host.clone(),
                port: config.port,
                host_key_policy: ssh::host_key::policy_from_global_config(),
                port_forwards: ssh::port_forward::RemoteForwardTable::default(),
            };
            let handle = connect_and_authenticate(&config, handler)
                .await
                .map_err(|e| io::Error::other(e.to_string()))?;
            let channel = handle
                .channel_open_session()
                .await
                .map_err(|e| io::Error::other(e.to_string()))?;
            channel
                .exec(true, command)
                .await
                .map_err(|e| io::Error::other(e.to_string()))?;
            let (mut read_half, write_half) = channel.split();

            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        message = read_half.wait() => match message {
                            Some(russh::ChannelMsg::Data { data }) => {
                                if tx_in.send(data.to_vec()).await.is_err() {
                                    break;
                                }
                            }
                            Some(russh::ChannelMsg::ExtendedData { data, ext: 1 }) => {
                                task_diagnostics.push(&data);
                            }
                            Some(russh::ChannelMsg::Eof)
                            | Some(russh::ChannelMsg::Close)
                            | None => break,
                            _ => {}
                        },
                        outbound = rx_out.recv() => match outbound {
                            Ok(WireOut::Data(data)) => {
                                if write_half.data_bytes(data).await.is_err() {
                                    break;
                                }
                            }
                            Ok(WireOut::Shutdown) | Err(_) => {
                                let _ = write_half.eof().await;
                                break;
                            }
                        }
                    }
                }
                drop(tx_in);
                let _ = write_half.close().await;
                let _ = handle
                    .disconnect(russh::Disconnect::ByApplication, "", "English")
                    .await;
            });

            Ok(Self {
                reader: ChannelReader {
                    rx: rx_in,
                    buffer: Vec::new(),
                    offset: 0,
                },
                writer: ChannelWriter { tx: tx_out },
                diagnostics,
            })
        })
    }

    fn diagnostics(&self) -> RemoteDiagnostics {
        self.diagnostics.clone()
    }

    fn into_io(self) -> (ChannelReader, ChannelWriter) {
        (self.reader, self.writer)
    }
}

enum WireOut {
    Data(Vec<u8>),
    Shutdown,
}

/// 把 SSH 读任务产出的块变成同步 `Read`，供现有 `Client` 分帧线程使用。
struct ChannelReader {
    rx: async_channel::Receiver<Vec<u8>>,
    buffer: Vec<u8>,
    offset: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.offset < self.buffer.len() {
                let n = (self.buffer.len() - self.offset).min(out.len());
                out[..n].copy_from_slice(&self.buffer[self.offset..self.offset + n]);
                self.offset += n;
                return Ok(n);
            }
            match self.rx.recv_blocking() {
                Ok(bytes) => {
                    self.buffer = bytes;
                    self.offset = 0;
                    if self.buffer.is_empty() {
                        continue;
                    }
                }
                Err(_) => return Ok(0),
            }
        }
    }
}

/// 把 `Client` 写线程的同步 `Write` 变成 SSH 写任务的有界队列。
struct ChannelWriter {
    tx: async_channel::Sender<WireOut>,
}

impl Write for ChannelWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.tx
            .send_blocking(WireOut::Data(bytes.to_vec()))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "远端 line 已断开"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for ChannelWriter {
    fn drop(&mut self) {
        let _ = self.tx.try_send(WireOut::Shutdown);
    }
}

#[derive(Clone, Default)]
struct RemoteDiagnostics {
    text: Arc<Mutex<Vec<u8>>>,
}

impl RemoteDiagnostics {
    fn push(&self, bytes: &[u8]) {
        let mut text = self
            .text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if text.len() < 64 * 1024 {
            let room = 64 * 1024 - text.len();
            text.extend_from_slice(&bytes[..bytes.len().min(room)]);
        }
    }

    fn snapshot(&self) -> String {
        String::from_utf8_lossy(
            &self
                .text
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_owned()
    }
}

fn remote_connect_command(session: Option<&str>) -> String {
    match session {
        // `session` 已由 `validate_session` 收口，这里仍然统一加引号：
        // 这是拼进 `sh -c` 的最后一道边，不该依赖上游一定校验过。
        Some(session) => {
            // `$HOME` 必须在远端展开：之前这里用 `shell_quote` 包成单引号，
            // 远端收到的是字面量 `$HOME/...`，`[ -x ... ]` 永远为假，session
            // 模式因此必然报 `deepcore is not installed here`。
            // session 已由 `validate_session` 限制为 `[A-Za-z0-9._-]`。
            format!(
                "dir=\"$HOME/.local/share/deepterm/sessions/{session}\"; \
                 export DEEPTERM_RUNTIME_DIR=\"$dir\"; \
                 if [ -x \"$dir/deepcore\" ]; then \
                 exec \"$dir/deepcore\" connect; \
                 else echo \"{MISSING_MARKER}\" >&2; exit 127; fi"
            )
        }
        None => format!(
            "if [ -x \"$HOME/.local/share/deepterm/deepcore\" ]; then \
             exec \"$HOME/.local/share/deepterm/deepcore\" connect; \
             elif command -v deepcore >/dev/null 2>&1; then \
             exec deepcore connect; \
             else echo \"{MISSING_MARKER}\" >&2; exit 127; fi"
        ),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssh::config::AuthMethod;

    fn book() -> (Arc<MachineBook>, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "deepterm-machines-{}-{}.json",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        (Arc::new(MachineBook::empty(path.clone())), path)
    }

    /// 代理选择必须按「本次连接」生效，而不是被上一次的值盖掉。
    ///
    /// 回归价值：`use_system_proxy` 是 `serde(skip)` 的，所以 `machines.json`
    /// 里那份永远是 `false`。旧代码在更新已有记录时写
    /// `ssh.use_system_proxy = existing.ssh.use_system_proxy;`——等于每次都把
    /// GUI 传进来的选择抹成 `false`，于是「使用系统代理连接」连海外主机时
    /// 静默走直连（通常直接超时）。
    #[test]
    fn the_proxy_choice_follows_the_latest_connection() {
        let (book, path) = book();
        let mut ssh = SshConnectionConfig::new("overseas.example", "root", AuthMethod::Agent);

        ssh.use_system_proxy = true;
        let machine = book.ensure(ssh.clone(), Some("box".into()), None).unwrap();
        assert!(
            machine.ssh.use_system_proxy,
            "第一次连接选了代理，记录里就该是 true"
        );

        // 用户这次选择直连：必须立刻生效，不能被旧值粘住。
        ssh.use_system_proxy = false;
        let machine = book.ensure(ssh.clone(), Some("box".into()), None).unwrap();
        assert!(!machine.ssh.use_system_proxy, "用户改回直连后仍被旧值粘住");

        // 再选回代理，同样要跟上。
        ssh.use_system_proxy = true;
        let machine = book.ensure(ssh, Some("box".into()), None).unwrap();
        assert!(machine.ssh.use_system_proxy);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn names_are_safe_unique_and_address_prefixes_round_trip() {
        let (book, path) = book();
        let ssh = SshConnectionConfig::new("192.168.1.8", "root", AuthMethod::Agent);
        let a = book
            .ensure(ssh.clone(), Some("box name".into()), None)
            .unwrap();
        let b = book.ensure(ssh, Some("box name".into()), None).unwrap();
        assert_eq!(a.name, "box-name");
        assert_eq!(b.id, a.id, "同一 SSH 目标必须复用机器记录");
        assert_eq!(path.extension().and_then(|s| s.to_str()), Some("json"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn different_name_is_suffixed_and_persisted() {
        let (book, path) = book();
        let a = book
            .ensure(
                SshConnectionConfig::new("a.example", "u", AuthMethod::Agent),
                Some("box".into()),
                None,
            )
            .unwrap();
        let b = book
            .ensure(
                SshConnectionConfig::new("b.example", "u", AuthMethod::Agent),
                Some("box".into()),
                None,
            )
            .unwrap();
        assert_eq!(a.name, "box");
        assert_eq!(b.name, "box-2");
        let reloaded = MachineBook::load(path.clone()).unwrap();
        assert_eq!(reloaded.snapshot().len(), 2);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn session_is_restricted_before_it_reaches_a_shell() {
        let (book, path) = book();
        let ssh = SshConnectionConfig::new("host", "u", AuthMethod::Agent);
        assert!(
            book.ensure(ssh.clone(), None, Some("bad;rm -rf /".into()))
                .is_err()
        );
        assert!(
            book.ensure(ssh.clone(), None, Some("ok.session-1".into()))
                .is_ok()
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn replies_and_nested_lists_are_prefixed_once() {
        let (book, path) = book();
        let machine = book
            .ensure(
                SshConnectionConfig::new("host", "u", AuthMethod::Agent),
                Some("box".into()),
                None,
            )
            .unwrap();
        let runtime = MachineRuntime::start(book.clone(), machine.id.clone());
        let mut reply = json!({"ok": true, "address": "t3", "terminals": [{"address": "t1"}]});
        localize_reply(&runtime, &mut reply);
        assert_eq!(reply["address"], "box/t3");
        assert_eq!(reply["terminals"][0]["address"], "box/t1");
        localize_reply(&runtime, &mut reply);
        assert_eq!(reply["address"], "box/t3", "已有前缀不能再加一次");
        runtime.stop();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn machine_addresses_require_a_nonempty_prefix_and_terminal() {
        let machines = Machines::empty();
        assert!(machines.resolve("box/t1").is_none());
        assert!(machines.resolve("/t1").is_none());
        assert!(machines.resolve("box/").is_none());
        assert!(machines.resolve("box/t1/extra").is_none());
        assert!(machines.resolve("t1").is_none());
    }

    /// 同步已有条目不能新建记录。
    ///
    /// 回归价值：恢复标签时用 `ensure` 会按含昵称的 `ssh.id()` 匹配，用户改过
    /// 昵称就会多出一条指向同一台主机的机器记录。按条目名原地更新才是对的。
    #[test]
    fn updating_an_existing_machine_never_adds_a_record() {
        let (book, path) = book();
        let mut ssh = SshConnectionConfig::new("10.1.1.1", "root", AuthMethod::Agent);
        let machine = book.ensure(ssh.clone(), Some("box".into()), None).unwrap();

        ssh.nickname = Some("改过的新昵称".into());
        let updated = book.update_ssh("box", ssh.clone()).expect("按名找到条目");
        assert_eq!(updated.id, machine.id, "不能换 id");
        assert_eq!(updated.name, machine.name);
        assert_eq!(book.snapshot().len(), 1, "不能多出一条记录");
        assert_eq!(book.snapshot()[0].ssh.nickname, ssh.nickname);

        // 认不出的名字要报 None，让调用方走重新登记。
        assert!(book.update_ssh("nope", ssh).is_none());
        let _ = std::fs::remove_file(path);
    }

    /// 没有转发规则的机器在视图里也带 `port_forward`，且状态是 `none`。
    #[test]
    fn machine_view_carries_a_port_forward_report() {
        let (book, path) = book();
        let ssh = SshConnectionConfig::new("10.2.2.2", "root", AuthMethod::Agent);
        let machine = book.ensure(ssh, Some("box".into()), None).unwrap();
        let runtime = MachineRuntime {
            book,
            id: machine.id.clone(),
            state: Mutex::new(RuntimeState {
                status: LinkStatus {
                    kind: LinkKind::Connecting,
                    since_ms: now_ms(),
                    why: None,
                },
                live: None,
                generation: 0,
            }),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            install_requested: AtomicBool::new(false),
            install_force: AtomicBool::new(false),
            port_forward_inflight: AtomicBool::new(false),
            port_forward_pending: AtomicBool::new(false),
        };

        let view = runtime.view();
        assert_eq!(view["port_forward"]["state"], "none");
        assert!(view["port_forward"]["message"].is_null());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn remote_command_checks_install_before_anything_else() {
        let command = remote_connect_command(Some("ok"));
        assert!(command.contains("DEEPTERM_RUNTIME_DIR"));
        assert!(!command.contains("%s"), "命令里不能留下未替换的格式占位符");
        assert!(command.contains(MISSING_MARKER));
        assert!(command.contains("connect"));
    }

    /// session 模式的远端命令必须让远端 shell 展开 `$HOME`。
    ///
    /// 回归价值：`shell_quote("$HOME/...")` 只会生成单引号字面量，远端
    /// `[ -x '$HOME/.../deepcore' ]` 恒假，session 隔离模式完全连不上。
    /// 这里用真实 `sh` 执行命令前缀，验证 `dir` 确实被展开成了家目录。
    #[cfg(unix)]
    #[test]
    fn remote_session_command_expands_home_on_the_remote_shell() {
        use std::process::Command;

        let dir = std::env::temp_dir().join(format!(
            "deepterm-remote-session-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let session_dir = dir.join(".local/share/deepterm/sessions/s1");
        std::fs::create_dir_all(&session_dir).unwrap();
        let core = session_dir.join("deepcore");
        std::fs::write(&core, b"#!/bin/sh\necho CONNECTED\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&core, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let command = remote_connect_command(Some("s1"));
        // 把开头的 `dir=...; export ...; if [ -x ... ]; then exec ... connect`
        // 截到 exec，避免真的启动一个长期进程；然后打印展开后的变量。
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(&command)
            .env("HOME", &dir)
            .output()
            .expect("run sh");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout.contains("CONNECTED") || stderr.contains("CONNECTED"),
            "session 命令没有在展开后的 HOME 下找到 deepcore: stdout={stdout:?} stderr={stderr:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **`machines.json` 必须是 0600**，且不能把内联明文凭据落盘。
    #[cfg(unix)]
    #[test]
    fn machine_file_is_private_and_inline_credentials_are_rejected() {
        use std::os::unix::fs::PermissionsExt as _;
        let (book1, path1) = book();
        let ssh = SshConnectionConfig::new("private.example", "root", AuthMethod::Agent);
        book1.ensure(ssh, Some("box".into()), None).unwrap();
        let mode = std::fs::metadata(&path1).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "machines.json 不能对同机其他用户可读");
        let _ = std::fs::remove_file(&path1);

        let (book2, path2) = book();
        let inline = SshConnectionConfig::new(
            "secret.example",
            "root",
            AuthMethod::Password {
                password: "hunter2".into(),
            },
        );
        assert!(
            book2.ensure(inline, Some("bad".into()), None).is_err(),
            "内联明文密码不能写进 machines.json"
        );
        assert!(!path2.exists(), "被拒绝的配置不应留下文件");
    }

    #[test]
    fn app_spawn_timeout_outlives_the_supervisor_start_wait() {
        assert!(MACHINE_SPAWN_TIMEOUT > MACHINE_START_TIMEOUT);
    }

    /// **配置变了才作废旧 line，配置没变不能重拨。**
    ///
    /// 回归价值：`Machines::ensure` 每次连接都会被调用，而旧实现只更新
    /// `machines.json`、从不碰活着的 line——用户改了端口后，监督线程会继续
    /// 对着**旧目标**说话，直到 45 秒静默超时。反过来，如果无条件作废，
    /// 每条 GUI 请求都会踢掉一条健康的 SSH 连接。
    #[test]
    fn a_config_change_invalidates_the_line_but_an_identical_one_does_not() {
        let (book, path) = book();
        let client = Arc::new(
            Client::from_transport(std::io::Cursor::new(Vec::<u8>::new()), Vec::<u8>::new())
                .expect("in-memory client"),
        );
        let original = SshConnectionConfig::new("old.example", "root", AuthMethod::Agent);
        let runtime = MachineRuntime {
            book,
            id: "box".into(),
            state: Mutex::new(RuntimeState {
                status: LinkStatus {
                    kind: LinkKind::Connected,
                    since_ms: now_ms(),
                    why: None,
                },
                live: Some(LiveLine {
                    generation: 3,
                    client,
                    config: original.clone(),
                }),
                generation: 3,
            }),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            install_requested: AtomicBool::new(false),
            install_force: AtomicBool::new(false),
            port_forward_inflight: AtomicBool::new(false),
            port_forward_pending: AtomicBool::new(false),
        };

        // 同样的配置（含代理标记这种"本次连接的选择"）：保持不动。
        let mut same = original.clone();
        same.use_system_proxy = true;
        runtime.invalidate_if_config_changed(&same);
        assert!(
            runtime.line_is_current(3),
            "配置没变不该重拨，否则每次请求都踢掉健康的 SSH 连接"
        );

        // 端口变了：必须作废。
        let mut changed = original.clone();
        changed.port = 2222;
        runtime.invalidate_if_config_changed(&changed);
        assert!(!runtime.line_is_current(3), "端口变了必须作废旧 line");
        assert_eq!(runtime.status().kind, LinkKind::Unreachable);

        let _ = std::fs::remove_file(path);
    }

    /// 半开 SSH 上 `Client::is_closed()` 可能永远为 false；只要运行时把
    /// `live` 清掉，监督线程就必须能从 generation 判断自己已被作废。
    #[test]
    fn an_invalidated_line_is_no_longer_current_and_keeps_its_reason() {
        let (book, path) = book();
        let client = Arc::new(
            Client::from_transport(std::io::Cursor::new(Vec::<u8>::new()), Vec::<u8>::new())
                .expect("in-memory client"),
        );
        let runtime = MachineRuntime {
            book,
            id: "box".into(),
            state: Mutex::new(RuntimeState {
                status: LinkStatus {
                    kind: LinkKind::Connected,
                    since_ms: now_ms(),
                    why: None,
                },
                live: Some(LiveLine {
                    generation: 7,
                    client,
                    config: SshConnectionConfig::new("host", "u", AuthMethod::Agent),
                }),
                generation: 7,
            }),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            install_requested: AtomicBool::new(false),
            install_force: AtomicBool::new(false),
            port_forward_inflight: AtomicBool::new(false),
            port_forward_pending: AtomicBool::new(false),
        };

        assert!(runtime.line_is_current(7));
        runtime.invalidate_line(7, "远端 attach 超时");
        assert!(!runtime.line_is_current(7));
        assert_eq!(runtime.status().kind, LinkKind::Unreachable);
        assert_eq!(
            runtime.status().why.as_deref(),
            Some("line 失活: 远端 attach 超时")
        );
        let _ = std::fs::remove_file(path);
    }

    /// 静默 line 不能继续承载恢复。
    ///
    /// 回归价值：GUI 重启接回远端时，本地 core 可能还留着一条 TCP 尚未
    /// 关闭、对端其实已经不可达的 SSH line。此时 `is_closed()` 为 false，
    /// 直接 attach 会白等 30 秒后才失败；必须按最后收到字节的时间先丢弃。
    #[test]
    fn attach_does_not_reuse_a_silent_line() {
        let (book, path) = book();
        let client = Arc::new(
            Client::from_transport(std::io::Cursor::new(Vec::<u8>::new()), Vec::<u8>::new())
                .expect("in-memory client"),
        );
        let runtime = MachineRuntime {
            book,
            id: "box".into(),
            state: Mutex::new(RuntimeState {
                status: LinkStatus {
                    kind: LinkKind::Connected,
                    since_ms: now_ms(),
                    why: None,
                },
                live: Some(LiveLine {
                    generation: 9,
                    client,
                    config: SshConnectionConfig::new("host", "u", AuthMethod::Agent),
                }),
                generation: 9,
            }),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            install_requested: AtomicBool::new(false),
            install_force: AtomicBool::new(false),
            port_forward_inflight: AtomicBool::new(false),
            port_forward_pending: AtomicBool::new(false),
        };

        std::thread::sleep(Duration::from_millis(30));
        let error = match runtime
            .wait_for_usable_line_for(Duration::from_millis(50), Duration::from_millis(10))
        {
            Ok(_) => panic!("静默 line 不能被复用"),
            Err(error) => error,
        };
        assert!(error.contains("静默"), "{error}");
        assert!(!runtime.line_is_current(9));
        assert_eq!(runtime.status().kind, LinkKind::Unreachable);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn identity_refresh_preserves_an_unknown_linger_state() {
        let (book, path) = book();
        let machine = book
            .ensure(
                SshConnectionConfig::new("host", "u", AuthMethod::Agent),
                None,
                None,
            )
            .unwrap();
        book.update_identity(
            &machine.id,
            &json!({
                "version": "0.1.0",
                "core_id": "core-1",
                "hostname": "box",
                "keeps_running_after_logout": null,
                "logout_linger_user": "u",
            }),
        );
        let refreshed = book.get(&machine.id).expect("machine");
        assert_eq!(refreshed.keeps_running_after_logout, None);
        assert_eq!(refreshed.logout_linger_user.as_deref(), Some("u"));
        let _ = std::fs::remove_file(path);
    }

    /// 身份变化必须报成 `rebuilt`，不能和「版本不兼容」混在一起。
    ///
    /// 两者的恢复路径完全不同：`incompatible` 会触发自动重装远端 core，
    /// `rebuilt` 只能由客户端删掉条目重新添加。混用会让自动重装反复跑在
    /// 一个永远装不成的情景里，而真正该做的重建一次都没发生。
    #[test]
    fn rebuilt_and_incompatible_are_distinct_kinds() {
        assert_eq!(LinkKind::Rebuilt.as_str(), "rebuilt");
        assert_ne!(LinkKind::Rebuilt.as_str(), LinkKind::Incompatible.as_str());
        assert_ne!(LinkKind::Rebuilt, LinkKind::Incompatible);
    }

    /// 客户端靠 `kind` 判定重建，不靠文案；文案里要能看见新身份。
    #[test]
    fn the_rebuilt_kind_is_what_clients_match_on() {
        let why = rebuilt_message("01f734da-48cd-4c2c-8d05-f9de1794e639");
        let described = format!("{why}（kind: {}）", LinkKind::Rebuilt.as_str());
        assert!(
            crate::session::is_rebuilt_machine_error(&described),
            "{described}"
        );
        assert!(
            described.contains("01f734da"),
            "新身份要能直接读到: {described}"
        );
        // 其它失败绝不能被误判成重建，否则会平白删掉用户的机器条目。
        for other in [
            LinkKind::Incompatible,
            LinkKind::Unreachable,
            LinkKind::NeedsLogin,
            LinkKind::CoreMissing,
        ] {
            let text = format!("boom（kind: {}）", other.as_str());
            assert!(!crate::session::is_rebuilt_machine_error(&text), "{text}");
        }
    }

    /// 断线重连进入新 generation 后，仍绑定在旧 generation 上的 `RemoteAttachment`
    /// 必须丢弃输入，绝不能把旧 channel 号的帧误投到新 line 上。
    #[test]
    fn remote_attachment_drops_input_when_line_generation_changes() {
        struct RecordingWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for RecordingWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (book, path) = book();
        let written = Arc::new(Mutex::new(Vec::<u8>::new()));
        let client = Arc::new(
            Client::from_transport(
                std::io::Cursor::new(Vec::<u8>::new()),
                RecordingWriter(written.clone()),
            )
            .expect("in-memory client"),
        );
        let runtime = Arc::new(MachineRuntime {
            book,
            id: "box".into(),
            state: Mutex::new(RuntimeState {
                status: LinkStatus {
                    kind: LinkKind::Connected,
                    since_ms: now_ms(),
                    why: None,
                },
                live: Some(LiveLine {
                    generation: 2,
                    client: client.clone(),
                    config: SshConnectionConfig::new("host", "u", AuthMethod::Agent),
                }),
                generation: 2,
            }),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            install_requested: AtomicBool::new(false),
            install_force: AtomicBool::new(false),
            port_forward_inflight: AtomicBool::new(false),
            port_forward_pending: AtomicBool::new(false),
        });

        let attachment = RemoteAttachment {
            runtime,
            remote_address: "t1".into(),
            bound: Arc::new(Mutex::new(Some(BoundChannel {
                generation: 1,
                channel: 7,
            }))),
            size: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
        };

        attachment.send(Kind::Data, b"stale-keystroke".to_vec());
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            written.lock().unwrap().is_empty(),
            "旧 generation 的输入绝不能被写进新 generation 的 line"
        );

        *attachment.bound.lock().unwrap() = Some(BoundChannel {
            generation: 2,
            channel: 7,
        });
        attachment.send(Kind::Data, b"fresh-keystroke".to_vec());
        let deadline = Instant::now() + Duration::from_millis(500);
        while written.lock().unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !written.lock().unwrap().is_empty(),
            "匹配当前 generation 的输入应当正常发往 line"
        );

        client.close();
        let _ = std::fs::remove_file(path);
    }
}
