//! 端口转发隧道：同一主机的所有终端标签**共享一条专职隧道连接**。
//!
//! # 为什么需要它
//!
//! 反向监听端口是**远端资源**：`<bind_host>:<bind_port>` 在同一台远端上只能被
//! 一个 SSH 会话持有。若每个终端标签各自建连、各自发一次 `tcpip-forward`，
//! 第二个标签起必然被远端拒绝（`RequestDenied`，远端日志里是「port already
//! in use」）——而占住端口的恰恰是本进程上一个标签自己。用户看到的现象就是
//! 「每开一个标签弹一次端口被占用」。
//!
//! 这里把隧道从「某条终端连接」上摘出来，按主机（`user@host:port`）在进程内
//! 共享：
//!
//! - 首个需要转发的标签建立隧道（一条不承载 shell、只做转发的 SSH 连接）；
//! - 后续标签复用同一条隧道，**不再重复请求监听**，也就不会再撞端口；
//! - 隧道连接断开（网络故障、远端重启）时下一次使用自动重建；
//! - 规则变更时**增量对齐**：新增的补建、移除的撤销，已有的一条都不动。
//!
//! # 谁需要哪些规则：owner 聚合
//!
//! 默认远端 core 路径与旧 SSH 路径都会用到本模块，而且同一台主机可能存了
//! 两份机器配置（不同昵称、不同认证方式、规则集也可能不同）。如果每台机器
//! 各按自己的规则集调用一次，"把隧道对齐到本次传入的规则"就会**撤销对方的
//! 监听**，两个条目互相踩踏。
//!
//! 所以这里引入 owner：每个机器条目（`machine:<uuid>`）和每个主机上的旧 SSH
//! 路径各自登记自己的规则，真正装到远端的是**所有 owner 的并集**。释放一个
//! owner 只撤销它独有、且没人再需要的规则。同一绑定位被映射到不同目标时保留
//! 先出现的那条，并把冲突报给被丢掉规则的那个 owner（状态带进
//! [`TunnelReport`]）。
//!
//! 远端 core 路径用 [`acquire_owned`]（多 owner），旧 SSH 路径用 [`acquire`]
//! （单一 owner，语义与改动前一致）。
//!
//! # 端口已被占住时不再误报
//!
//! 按主机共享只解决了**本进程**自己撞自己。端口还可能被进程外的会话占着：
//! 早先版本的 DeepTerm（那时每个标签各自建监听）留下的连接、用户自己跑的
//! `ssh -R`、或上一个进程还没被内核回收的会话。此时 `tcpip-forward` 照样被拒，
//! 但那个监听**正在服务**——远端确实能连上该端口，用户要的效果已经成立。
//!
//! 所以请求被拒后先探一下端口上是否有人在听（[`port_forward::establish`] 内部的
//! `direct-tcpip` 探测）：在听就**接手**这条监听（登记认领、静默复用），只有
//! 确实没人听时才报错。接手来的监听不属于我们，撤销时不会向远端发
//! `cancel_tcpip_forward`。
//!
//! # 生命周期
//!
//! 隧道按主机常驻进程（取舍与 OpenSSH `ControlPersist` 一致），不随某个标签
//! 关闭而消失：否则「关掉所有标签再打开」会在旧监听的释放与新请求之间赛跑，
//! 重新撞上同一个端口——那正是本模块要消灭的现象。进程退出时 TCP 断开，
//! 远端监听随之撤销，不留残余。
//!
//! 隧道与承载 shell 的连接是两条独立连接：关掉任何一个标签都不影响其它标签
//! 正在使用的转发。
//!
//! # 与系统 ssh 路径的关系
//!
//! 系统 ssh（FIDO2 / Touch ID 密钥）路径没有 russh 连接可用，反向隧道只能由
//! 它自己的 `-R` 承担，本模块不参与建立；但若该主机已有活着的共享隧道（另一个
//! russh 标签建的），[`rules_for_openssh`] 会把已覆盖的规则摘掉——再绑一次只会
//! 拿到同样的「端口被占用」警告。
//!
//! # 跨进程
//!
//! 注册表是**进程内**的。旧 SSH 路径跑在 GUI 进程，远端 core 路径跑在本地
//! core 进程：同一台主机同时开两种标签时，后请求的一方会因端口被拒而走
//! 「接手」。目标相同的规则实际可用，目标不同则接手方收不到流量。这是已知
//! 边界，详见 `docs/DESIGN_TERMINAL_PERSISTENCE.md`。

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use russh::client;
use serde::Serialize;

use crate::ssh::config::SshConnectionConfig;
use crate::ssh::port_forward::{
    self, EstablishedForward, PortForwardRule, RemoteForwardTable, wire_host,
};
use crate::ssh::russh_terminal::SshClientHandler;

/// 旧 SSH 路径的 owner 前缀。
///
/// 旧路径没有稳定的标签 id 可用，同一主机上的多个旧标签共用同一个 owner
/// （与改动前「最后一次 acquire 的规则生效」语义一致）。owner 里带上主机键，
/// 这样另一台主机上的旧标签不会把这个 owner 从当前主机「移走」、进而撤销
/// 当前主机正在使用的监听。
const LEGACY_OWNER_PREFIX: &str = "legacy:";

/// 释放 owner 后重新对齐时，单条 `tcpip-forward` 的等待上限。
const RELEASE_RECONCILE_TIMEOUT: Duration = Duration::from_secs(10);

/// 隧道的主机键：`user@host:port`。
///
/// 端口转发是「远端监听」语义，与本地无关；同一台主机的不同凭据共用一条隧道
/// 不会跨越安全边界（隧道本身就是用该主机的配置建立的）。
pub fn host_key(config: &SshConnectionConfig) -> String {
    format!("{}@{}:{}", config.username, config.host, config.port)
}

/// 一条已装上的转发：原始规则 + 远端实际绑定。
///
/// 规则（而不是「绑定地址 + 端口」）才是复用的判据：`bind_port == 0` 的规则
/// 每次请求都会拿到不同的随机端口，按端口比对会把同一条规则认成新的，于是
/// 每开一个标签就多绑一个监听——泄漏。按规则比对，同一条规则只绑一次。
#[derive(Clone, Debug, PartialEq, Eq)]
struct InstalledForward {
    rule: PortForwardRule,
    /// `established.adopted == true` 表示这个监听**不归我们管**（见
    /// [`crate::ssh::port_forward::probe_existing_listener`]）：撤销时不能向
    /// 远端发 `cancel_tcpip_forward`，那是别人的监听。
    established: EstablishedForward,
}

/// 两条规则是否**在转发语义上**等价。
///
/// `description` 是纯展示字段（见 [`PortForwardRule::description`]）：改个备注
/// 不该让监听重建——重建期间端口会短暂空出来，可能被别的进程抢走。比对时
/// 忽略它，只比真正决定隧道的四个字段。
fn same_forward(a: &PortForwardRule, b: &PortForwardRule) -> bool {
    a.bind_host == b.bind_host
        && a.bind_port == b.bind_port
        && a.target_host == b.target_host
        && a.target_port == b.target_port
}

/// 规则占用的远端监听位（wire 形态地址 + 端口）。
///
/// `bind_port == 0` 的规则这里恒为 0，不会与任何已装上的实际端口相同——
/// 「让远端挑端口」本来就不占固定端口，谈不上冲突。
fn bind_key(rule: &PortForwardRule) -> (String, u16) {
    (wire_host(&rule.bind_host).to_string(), rule.bind_port)
}

/// 上一次每条规则失败的原因，按规则键存。
///
/// 用来**去重失败提示**：远端端口被别的进程占着时，每开一个标签都会再失败
/// 一次，但用户早就看到过那条提示了。同一条规则、同一个原因只报一次；原因
/// 变了（例如从「被占用」变成「sshd 禁了转发」）才重新报。连接重建后这份
/// 记录随连接一起消失，新连接上的失败会重新报一次——那是新情况。
///
/// 独立成类型而不是散在 `TunnelConnection` 上：去重逻辑（首次报、同因不报、
/// 异因重报、成功即清）是本次修复的核心判定之一，不该只能靠真连一台机器来验。
#[derive(Default)]
struct FailureLog {
    entries: Mutex<Vec<(PortForwardRule, String)>>,
}

impl FailureLog {
    /// 记录该规则本次的失败原因；返回 `true` 表示与上次不同、应当报给用户。
    fn remember(&self, rule: &PortForwardRule, message: &str) -> bool {
        let mut entries = self.entries.lock();
        match entries.iter_mut().find(|(r, _)| same_forward(r, rule)) {
            Some(slot) if slot.1 == message => false,
            Some(slot) => {
                slot.1 = message.to_string();
                true
            }
            None => {
                entries.push((rule.clone(), message.to_string()));
                true
            }
        }
    }

    /// 该规则成功了：忘掉它的失败记录，下次失败重新报。
    fn clear(&self, rule: &PortForwardRule) {
        self.entries.lock().retain(|(r, _)| !same_forward(r, rule));
    }
}

/// 一条专职隧道连接。
struct TunnelConnection {
    handle: client::Handle<SshClientHandler>,
    /// 与 handler 里那份是同一个表（`Arc` 克隆）：`forwarded-tcpip` 通道到达时
    /// 由 handler 查它认领目标，这里负责登记/撤销。
    forwards: RemoteForwardTable,
    /// 已装上的转发；对齐与复用判断都读它。
    installed: Mutex<Vec<InstalledForward>>,
    /// 逐条失败去重，见 [`FailureLog`]。
    failures: FailureLog,
}

impl TunnelConnection {
    /// 连接是否还活着。russh 在会话循环结束时关闭 handle 的发送端，
    /// 因此这个判断能反映真实断连（网络故障、远端重启）。
    fn is_alive(&self) -> bool {
        !self.handle.is_closed()
    }

    fn installed_snapshot(&self) -> Vec<InstalledForward> {
        self.installed.lock().clone()
    }
}

/// 一个 owner（某台机器条目 / 旧 SSH 路径）对某台主机的转发需求。
struct OwnerRules {
    /// 仅用于冲突提示与日志，例如机器名。
    label: String,
    /// 该 owner 建隧道时使用的配置。隧道按主机共享，认证方式可能不同，
    /// 建立失败时按这里记录的配置依次回退。
    config: SshConnectionConfig,
    /// 已过滤掉不完整规则的规则集。
    rules: Vec<PortForwardRule>,
}

/// 某台机器条目的端口转发状态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelReportState {
    /// 该机器没有转发规则。
    #[default]
    None,
    /// 规则已登记，尚未完成对齐。
    Pending,
    /// 全部建立 / 复用 / 接手，无错误。
    Ready,
    /// 部分规则失败，或存在同一主机上的规则冲突。
    Partial,
    /// 隧道连接失败，或全部规则失败。
    Failed,
}

/// 给 UI 看的一份转发状态快照。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TunnelReport {
    pub state: TunnelReportState,
    /// 一行说明；纯复用 / 纯接手时为空，不打扰用户。
    pub message: Option<String>,
    /// 不致命但需要用户知道的问题（目前只有同主机规则冲突）。
    pub warnings: Vec<String>,
    pub updated_ms: u64,
}

impl TunnelReport {
    fn pending() -> Self {
        Self {
            state: TunnelReportState::Pending,
            message: None,
            warnings: Vec::new(),
            updated_ms: now_ms(),
        }
    }
}

/// 单个主机的隧道状态。
struct HostTunnel {
    /// 已建立的隧道；`None` = 尚未建立或已断开。
    ///
    /// `parking_lot::Mutex` 而非 tokio 的：这里只做「读一眼、换一个指针」，
    /// 不进 await，同步锁让 [`installed_rules`] 这类同步查询也能用。
    installed: Mutex<Option<Arc<TunnelConnection>>>,
    /// 建立流程串行化：同一主机同时只允许一个标签在建立隧道，否则并发开标签
    /// 会各建一条、两条又互相撞端口。建立过程要 await（连接 + 认证 + 逐条
    /// 请求监听），所以必须是 `tokio::sync::Mutex`。
    establishing: tokio::sync::Mutex<()>,
    /// 该主机上所有 owner 的规则。真正要装到远端的是这些规则的**并集**：
    /// 两个机器条目指向同一台主机时，各自调用 `acquire` 会互相撤销对方的
    /// 监听，必须先把需求聚合起来再对齐。
    ///
    /// `BTreeMap` 而不是 `HashMap`：冲突时「保留谁」必须可预测，否则同一份
    /// 配置在不同进程里的结果可能不同，测试也不稳定。
    owners: Mutex<BTreeMap<String, OwnerRules>>,
    /// 每个 owner 的状态快照，由最近一次对齐结果生成。
    reports: Mutex<BTreeMap<String, TunnelReport>>,
    /// 最近一次建立隧道用的配置。owner 被释放、需要撤销监听时，规则来源
    /// 已经没了，仍需要一份配置去连上原隧道。
    last_config: Mutex<Option<SshConnectionConfig>>,
    /// 最近一次**隧道级**失败的原因。
    ///
    /// 逐条规则的失败有 [`FailureLog`] 去重；连接/认证失败发生在拿到连接
    /// 之前，没有地方挂这份记录。supervisor 每 30 秒复查一次，凭据长期失效
    /// 时不该每半分钟刷一条同样的 warn。
    last_tunnel_error: Mutex<Option<String>>,
}

fn registry() -> &'static Mutex<HashMap<String, Arc<HostTunnel>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Arc<HostTunnel>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn host_tunnel(key: &str) -> Arc<HostTunnel> {
    let mut map = registry().lock();
    map.entry(key.to_string())
        .or_insert_with(|| {
            Arc::new(HostTunnel {
                installed: Mutex::new(None),
                establishing: tokio::sync::Mutex::new(()),
                owners: Mutex::new(BTreeMap::new()),
                reports: Mutex::new(BTreeMap::new()),
                last_config: Mutex::new(None),
                last_tunnel_error: Mutex::new(None),
            })
        })
        .clone()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 该主机当前是否有活着的隧道（**不**新建注册表条目）。
///
/// 供调用方判断「这次虽然没配转发，但是不是该去撤销上次装上的」——用户把
/// 规则全删了以后，远端监听不该留在那里。
pub fn has_live_tunnel(config: &SshConnectionConfig) -> bool {
    let host = registry().lock().get(&host_key(config)).cloned();
    host.and_then(|h| alive_connection(&h)).is_some()
}

/// 该主机上是否有任何 owner 登记了转发需求。
///
/// 与 [`has_live_tunnel`] 的区别：这里看的是「有人要转发」，不管隧道是否
/// 已经建立、也不管调用方自己有没有规则。同一主机存了两份机器配置时，
/// 其中一份的认证可能一直失败，但另一份连上了——它应当能看到对方登记的
/// 规则并用自己的配置把并集建起来。
pub fn host_has_demand(config: &SshConnectionConfig) -> bool {
    let host = registry().lock().get(&host_key(config)).cloned();
    let Some(host) = host else {
        return false;
    };
    host.owners
        .lock()
        .values()
        .any(|info| !info.rules.is_empty())
}

/// 取活着的隧道；已断开的顺手摘掉（下一次 [`acquire`] 会重建）。
fn alive_connection(host: &HostTunnel) -> Option<Arc<TunnelConnection>> {
    let mut installed = host.installed.lock();
    match installed.as_ref() {
        Some(conn) if conn.is_alive() => Some(conn.clone()),
        Some(_) => {
            *installed = None;
            None
        }
        None => None,
    }
}

/// 一台主机上所有 owner 的规则并集，以及被挡下来的冲突。
#[derive(Debug, Default)]
struct MergedRules {
    rules: Vec<PortForwardRule>,
    conflicts: Vec<ConflictWarning>,
}

/// 一条因「同一远端绑定位、不同目标」被丢掉的规则。
///
/// 带上 owner：冲突只该提示被丢掉规则的那台机器，不该提醒保留了监听的那台。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ConflictWarning {
    owner: String,
    message: String,
}

/// 把所有 owner 的规则合并成并集。
///
/// - 语义完全相同的规则去重（两个条目都配了 7893 只监听一次）；
/// - 同一绑定位、目标不同是**冲突**：保留先出现的那条，另一条不建立，
///   并生成一条可读的警告。`bind_port == 0`（让远端挑端口）不参与固定
///   端口冲突判断。
fn merge_owners(owners: &BTreeMap<String, OwnerRules>) -> MergedRules {
    let mut merged = MergedRules::default();
    let mut kept: Vec<(PortForwardRule, &str)> = Vec::new();
    for (owner_id, info) in owners.iter() {
        for rule in info.rules.iter().filter(|r| r.is_complete()) {
            if merged.rules.iter().any(|r| same_forward(r, rule)) {
                continue;
            }
            if rule.bind_port != 0
                && let Some((existing, existing_label)) =
                    kept.iter().find(|(r, _)| bind_key(r) == bind_key(rule))
            {
                merged.conflicts.push(ConflictWarning {
                    owner: owner_id.clone(),
                    message: format!(
                        "远端 {}:{} 被多个条目映射到不同目标（{} → {}:{}，{} → {}:{}），保留前者",
                        rule.bind_host,
                        rule.bind_port,
                        existing_label,
                        existing.target_host,
                        existing.target_port,
                        info.label,
                        rule.target_host,
                        rule.target_port
                    ),
                });
                continue;
            }
            kept.push((rule.clone(), &info.label));
            merged.rules.push(rule.clone());
        }
    }
    merged
}

/// 两组规则在转发语义上是否相同（忽略顺序、重复和备注）。
fn same_rule_set(a: &[PortForwardRule], b: &[PortForwardRule]) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|rule| b.iter().any(|other| same_forward(rule, other)))
}

/// 登记 / 更新一个 owner 的规则（同步，不建立连接）。
///
/// 同一台主机可能有多个机器条目（例如同一个 `user@host:port` 存了两份不同
/// 昵称的配置），它们各自带一份规则。这里只更新内存里的 owner 表，真正建立
/// 或撤销监听由 [`acquire_owned`] / [`release_owner`] 触发的对齐完成。
pub fn register_owner(
    config: &SshConnectionConfig,
    owner: &str,
    label: &str,
    rules: &[PortForwardRule],
) {
    let complete: Vec<PortForwardRule> =
        rules.iter().filter(|r| r.is_complete()).cloned().collect();
    let has_rules = !complete.is_empty();
    let key = host_key(config);
    let target = registry().lock().get(&key).cloned();
    let mut affected: Vec<(String, Arc<HostTunnel>)> = Vec::new();

    // 同一个 owner 只能挂在一台主机上：机器 host 改了，要先把旧主机上的
    // 需求摘掉，否则旧主机会一直保留已经不该存在的监听。
    {
        let map = registry().lock();
        for (old_key, host) in map.iter() {
            if old_key.as_str() == key {
                continue;
            }
            let removed_rules = host.owners.lock().remove(owner).is_some();
            let removed_report = host.reports.lock().remove(owner).is_some();
            if removed_rules || removed_report {
                affected.push((old_key.clone(), host.clone()));
            }
        }
    }

    match (has_rules, target) {
        (true, target) => {
            let host = target.unwrap_or_else(|| host_tunnel(&key));
            let rules_changed = {
                let mut owners = host.owners.lock();
                let changed = match owners.get(owner) {
                    Some(previous) => !same_rule_set(&previous.rules, &complete),
                    None => true,
                };
                owners.insert(
                    owner.to_string(),
                    OwnerRules {
                        label: label.to_string(),
                        config: config.clone(),
                        rules: complete,
                    },
                );
                changed
            };
            *host.last_config.lock() = Some(config.clone());
            // 规则没变就不要把已经 `ready` 的状态打回 `pending`：`ensure`
            // 每次 attach 都会登记 owner，反复闪「正在建立」会让状态轮询误报。
            if rules_changed {
                host.reports
                    .lock()
                    .insert(owner.to_string(), TunnelReport::pending());
            }
        }
        (false, Some(host)) => {
            let removed_rules = host.owners.lock().remove(owner).is_some();
            let removed_report = host.reports.lock().remove(owner).is_some();
            if removed_rules || removed_report {
                affected.push((key.clone(), host));
            }
        }
        // 没规则、目标主机也没登记过：不要为它建注册表条目。
        (false, None) => {}
    }

    // 旧主机上的并集可能缩小了：异步撤掉不再需要的监听。
    for (old_key, old_host) in affected {
        spawn_reconcile(&old_key, old_host);
    }
}

/// 删除一个 owner；如果它在某台主机上还有规则，异步撤掉并集里不再需要的
/// 监听。owner 的 id 必须稳定（机器用 `machine:<uuid>`），不依赖当前配置，
/// 这样机器被删时即使配置已经取不到也能清理干净。
pub fn release_owner(owner: &str) {
    let hosts: Vec<(String, Arc<HostTunnel>)> = registry()
        .lock()
        .iter()
        .map(|(key, host)| (key.clone(), host.clone()))
        .collect();
    for (key, host) in hosts {
        let removed = host.owners.lock().remove(owner).is_some();
        let had_report = host.reports.lock().remove(owner).is_some();
        if removed || had_report {
            spawn_reconcile(&key, host);
        }
    }
}

/// 异步把某台主机的监听对齐到当前 owner 并集（在共享 SSH runtime 上跑）。
///
/// 供同步的 [`register_owner`] / [`release_owner`] 使用：它们的调用方可能在
/// 守护进程的控制线程里，不能 `block_on` 一条 SSH 连接。
///
/// **只对齐已有的隧道，不新建连接。** 这两个入口的语义是「有人不再需要转发
/// 了」；没有活隧道时远端本来就没有我们的监听，不需要为了撤销而专门连一次。
/// 仍然需要的规则由那台机器的 supervisor 在 line 连上后自己建立。
fn spawn_reconcile(key: &str, host: Arc<HostTunnel>) {
    if alive_connection(&host).is_none() {
        return;
    }
    let Some(config) = host.last_config.lock().clone() else {
        return;
    };
    let merged = merge_owners(&host.owners.lock());
    let key = key.to_string();
    crate::ssh::shared_runtime::shared_ssh_runtime().spawn(async move {
        let (outcome, conflicts) = ensure_union(&host, &config, RELEASE_RECONCILE_TIMEOUT).await;
        update_reports(&host, &outcome, &conflicts);
        log::info!(
            "russh: 端口转发已按 {} 个 owner 对齐（{}），{} 条规则，{} 个错误",
            host.owners.lock().len(),
            key,
            merged.rules.len(),
            outcome.errors.len() + outcome.suppressed_errors
        );
    });
}

/// 读取某个机器条目的转发状态；未知 owner 返回 `None` 状态。
pub fn report_for_owner(owner: &str) -> TunnelReport {
    let hosts: Vec<Arc<HostTunnel>> = registry().lock().values().cloned().collect();
    for host in hosts {
        if let Some(report) = host.reports.lock().get(owner) {
            return report.clone();
        }
    }
    TunnelReport::default()
}

/// 一次「确保该主机的转发已就绪」的结果。
#[derive(Debug, Default)]
pub struct TunnelOutcome {
    /// 本次调用新建的转发。
    pub established: Vec<EstablishedForward>,
    /// 本次调用复用的转发（隧道里早就装好了，本标签没有再请求一次监听）。
    pub reused: Vec<EstablishedForward>,
    /// 本次调用**接手**的转发：请求监听被拒，但探明远端端口已经有监听在服务
    /// （见 [`crate::ssh::port_forward::probe_existing_listener`]）。效果上等价于可用，
    /// 因此不算失败；但监听不是我们建的，撤销时不能碰。
    pub adopted: Vec<EstablishedForward>,
    /// 失败原因（逐条独立：一条失败不影响其它条）。
    pub errors: Vec<String>,
    /// 不致命但值得提示的问题（目前是「本机目标端口没有服务在监听」），
    /// 带上所属规则：同一主机有多个 owner 时只提示规则自己的人。
    pub warnings: Vec<ForwardWarning>,
    /// 本次失败、但被 [`FailureLog`] 去重掉的规则数。状态报告据此判断
    /// 「仍然失败」而不是误判成「全部就绪」。
    pub suppressed_errors: usize,
    /// 隧道本身建不起来（连接 / 认证失败）。调用方据此决定是否换一份
    /// 同主机的配置重试；单条规则失败不会置位。
    pub tunnel_failed: bool,
}

/// 一条「转发建好了、但本机目标可能没在听」的提示。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardWarning {
    pub rule: PortForwardRule,
    pub message: String,
}

impl TunnelOutcome {
    /// 隧道本身建不起来（连接/认证失败）时的结果。
    fn tunnel_error(message: String) -> Self {
        Self {
            errors: vec![message],
            tunnel_failed: true,
            ..Default::default()
        }
    }
}

/// 旧 SSH 路径的入口：规则记在共享的 `legacy` owner 下。
///
/// 同一主机的多个旧标签共用这个 owner，语义与改动前一致（最后一次
/// `acquire` 的规则集生效）。远端 core 的机器条目请用 [`acquire_owned`]，
/// 它们需要按 owner 聚合而不是互相覆盖。
pub async fn acquire(
    config: &SshConnectionConfig,
    rules: &[PortForwardRule],
    timeout: Duration,
) -> TunnelOutcome {
    let owner = format!("{LEGACY_OWNER_PREFIX}{}", host_key(config));
    register_owner(config, &owner, "旧 SSH", rules);
    let host = host_tunnel(&host_key(config));
    let (outcome, conflicts) = ensure_union(&host, config, timeout).await;
    update_reports(&host, &outcome, &conflicts);
    outcome
}

/// 远端 core 路径的入口：登记该机器条目的规则，并把该主机的监听对齐到
/// **所有 owner 的并集**。
///
/// 同一 `user@host:port` 可能存了两份机器配置（不同昵称、不同认证方式、
/// 不同规则集）。各自调用 [`acquire`] 会互相撤销对方的监听，因此这里先
/// 合并需求再对齐。隧道建立失败时按「调用方配置 → 其它 owner 配置」的
/// 顺序回退（同一认证路径只试一次），避免一条认证失败的配置让整台主机的
/// 转发都建不起来。
pub async fn acquire_owned(
    config: &SshConnectionConfig,
    owner: &str,
    label: &str,
    rules: &[PortForwardRule],
    timeout: Duration,
) -> TunnelOutcome {
    register_owner(config, owner, label, rules);
    let key = host_key(config);
    let host = host_tunnel(&key);

    // 调用方优先；其余 owner 的配置按 BTreeMap 的稳定顺序补齐。
    // 排除旧 SSH 路径的 owner：它不是机器条目，且它的规则已经并入并集，
    // 用它的配置重试只会把一次 GUI 进程里的认证选择带进来。
    let candidates: Vec<SshConnectionConfig> = {
        let owners = host.owners.lock();
        let mut candidates = vec![config.clone()];
        for (id, info) in owners.iter() {
            if id.starts_with(LEGACY_OWNER_PREFIX) {
                continue;
            }
            if !candidates
                .iter()
                .any(|c| c.same_connection_route(&info.config))
            {
                candidates.push(info.config.clone());
            }
        }
        candidates
    };

    let mut outcome = TunnelOutcome::default();
    let mut conflicts = Vec::new();
    for candidate in candidates {
        let (attempt, attempt_conflicts) = ensure_union(&host, &candidate, timeout).await;
        let retry = attempt.tunnel_failed;
        outcome = attempt;
        conflicts = attempt_conflicts;
        if !retry {
            break;
        }
        log::warn!(
            "russh: 端口转发隧道用 {} 建立失败，尝试同一主机的另一份配置",
            candidate.username
        );
    }

    update_reports(&host, &outcome, &conflicts);
    outcome
}

/// 把该主机所有 owner 的并集对齐到隧道上（建立或增量对齐），
/// 返回本次结果与规则冲突说明。
async fn ensure_union(
    host: &Arc<HostTunnel>,
    config: &SshConnectionConfig,
    timeout: Duration,
) -> (TunnelOutcome, Vec<ConflictWarning>) {
    let merged = merge_owners(&host.owners.lock());
    let outcome = ensure_rules(host, config, &merged.rules, timeout).await;
    (outcome, merged.conflicts)
}

/// 把一组规则对齐到隧道上：已有隧道走增量对齐，没有则先建立连接。
async fn ensure_rules(
    host: &Arc<HostTunnel>,
    config: &SshConnectionConfig,
    desired: &[PortForwardRule],
    timeout: Duration,
) -> TunnelOutcome {
    // 没有规则、也没有活着的隧道：无事可做，也不该为此建立连接。
    if desired.is_empty() && alive_connection(host).is_none() {
        return TunnelOutcome::default();
    }

    // 串行化建立：并发开标签时后来者在这里等，等到的是同一条隧道。
    let _establishing = host.establishing.lock().await;

    if let Some(conn) = alive_connection(host) {
        // 快速路径：隧道上装的正好就是这批规则、且没有「接手」的条目要复查。
        // 30 秒定时复查会走到这里，不能在没有任何变化时每 30 秒打一条
        // 「复用隧道」日志、也不该为已就绪的状态做无谓的远端往返。
        let before = conn.installed_snapshot();
        let has_adopted = before.iter().any(|f| f.established.adopted);
        let before_rules: Vec<PortForwardRule> = before.iter().map(|f| f.rule.clone()).collect();
        if !has_adopted && same_rule_set(&before_rules, desired) {
            return TunnelOutcome {
                reused: before.iter().map(|f| f.established.clone()).collect(),
                ..Default::default()
            };
        }
        // 走对齐而不是直接返回：`desired` 可能比隧道上装着的多（用户新加了
        // 规则）或少（用户删了规则，此时 `desired` 为空 = 全部撤销）。
        log::info!(
            "russh: 复用端口转发隧道（{}），对齐到 {} 条规则",
            host_key(config),
            desired.len()
        );
        return reconcile(&conn, desired, timeout).await;
    }

    let forwards = RemoteForwardTable::default();
    let handle = match crate::ssh::russh_terminal::connect_and_authenticate(
        config,
        SshClientHandler {
            host: config.host.clone(),
            port: config.port,
            host_key_policy: crate::ssh::host_key::policy_from_global_config(),
            port_forwards: forwards.clone(),
        },
    )
    .await
    {
        Ok(handle) => handle,
        Err(e) => {
            let message = format!("端口转发隧道建立失败：{e:#}");
            // 每 30 秒复查一次，凭据长期失效时不该每半分钟刷同一条 warn。
            let mut last = host.last_tunnel_error.lock();
            if last.as_deref() != Some(message.as_str()) {
                log::warn!("russh: {message}（{}）", host_key(config));
                *last = Some(message.clone());
            }
            return TunnelOutcome::tunnel_error(message);
        }
    };
    log::info!("russh: 端口转发隧道已建立（{}）", host_key(config));
    *host.last_tunnel_error.lock() = None;

    let conn = Arc::new(TunnelConnection {
        handle,
        forwards,
        installed: Mutex::new(Vec::new()),
        failures: FailureLog::default(),
    });
    let outcome = reconcile(&conn, desired, timeout).await;
    // 装完才发布：中途让别的标签看到一条「还没有转发」的隧道，它会白等一次。
    *host.installed.lock() = Some(conn);
    outcome
}

/// 根据本次对齐结果刷新该主机上每个 owner 的状态。
///
/// 消息里的「已就绪 / 沿用」按 owner 自己的规则过滤：同一主机可能存了两份
/// 机器配置，A 的端口不该出现在 B 的提示里。冲突也只提示被丢掉规则的那台
/// 机器。失败原因无法逐条归属（远端只回一个错误串），因此仍然全主机共享
/// ——宁可多报，也不要漏报。
fn update_reports(host: &HostTunnel, outcome: &TunnelOutcome, conflicts: &[ConflictWarning]) {
    let owners = host.owners.lock();
    let mut reports = host.reports.lock();
    for (owner, info) in owners.iter() {
        if info.rules.is_empty() {
            reports.remove(owner);
            continue;
        }
        let own_conflicts: Vec<String> = conflicts
            .iter()
            .filter(|conflict| conflict.owner == *owner)
            .map(|conflict| conflict.message.clone())
            .collect();
        reports.insert(
            owner.clone(),
            report_for_rules(&info.rules, outcome, &own_conflicts),
        );
    }
}

/// 把一条已装上的转发对回规则判据（与 [`same_forward`] 基本一致）。
///
/// 唯一的差别是 `bind_port == 0`：那种规则由远端分配实际端口，已装条目里
/// 记的是分配结果，不能按 0 比对，否则这条规则永远匹配不上自己的成功项。
fn forward_matches_rule(forward: &EstablishedForward, rule: &PortForwardRule) -> bool {
    forward.bind_host == rule.bind_host
        && (rule.bind_port == 0 || forward.bind_port == rule.bind_port)
        && forward.target_host == rule.target_host
        && forward.target_port == rule.target_port
}

/// 某个 owner 视角的状态：成功项只保留它自己配置里的规则。
fn report_for_rules(
    own: &[PortForwardRule],
    outcome: &TunnelOutcome,
    conflicts: &[String],
) -> TunnelReport {
    let mine = |items: &[EstablishedForward]| -> Vec<EstablishedForward> {
        items
            .iter()
            .filter(|forward| own.iter().any(|rule| forward_matches_rule(forward, rule)))
            .cloned()
            .collect()
    };
    let filtered = TunnelOutcome {
        established: mine(&outcome.established),
        reused: mine(&outcome.reused),
        adopted: mine(&outcome.adopted),
        errors: outcome.errors.clone(),
        warnings: outcome
            .warnings
            .iter()
            .filter(|warning| own.iter().any(|rule| same_forward(rule, &warning.rule)))
            .cloned()
            .collect(),
        suppressed_errors: outcome.suppressed_errors,
        tunnel_failed: outcome.tunnel_failed,
    };
    report_from_outcome(&filtered, conflicts, true)
}

/// 把一次对齐结果压成给 UI 的状态。
fn report_from_outcome(
    outcome: &TunnelOutcome,
    conflicts: &[String],
    has_rules: bool,
) -> TunnelReport {
    let warnings: Vec<String> = conflicts
        .iter()
        .chain(outcome.warnings.iter().map(|warning| &warning.message))
        .cloned()
        .collect();
    if !has_rules {
        return TunnelReport {
            state: TunnelReportState::None,
            message: None,
            warnings,
            updated_ms: now_ms(),
        };
    }

    let success = !outcome.established.is_empty()
        || !outcome.reused.is_empty()
        || !outcome.adopted.is_empty();
    let failures = outcome.errors.len() + outcome.suppressed_errors;
    let state = if outcome.tunnel_failed || (failures > 0 && !success) {
        TunnelReportState::Failed
    } else if failures > 0 || !conflicts.is_empty() {
        TunnelReportState::Partial
    } else {
        TunnelReportState::Ready
    };

    let message = if !outcome.errors.is_empty() {
        crate::ssh::port_forward::tunnel_outcome_message(
            &outcome.established,
            &outcome.reused,
            &outcome.adopted,
            &outcome.errors,
        )
        .map(|(_, text)| text)
    } else if outcome.suppressed_errors > 0 {
        Some(format!(
            "{} 条端口转发仍失败（原因与上次相同，详见日志）",
            outcome.suppressed_errors
        ))
    } else {
        // 纯复用 / 纯接手不打扰用户；本次新建了监听才值得提示。
        crate::ssh::port_forward::tunnel_outcome_message(
            &outcome.established,
            &outcome.reused,
            &outcome.adopted,
            &[],
        )
        .map(|(_, text)| text)
    };

    TunnelReport {
        state,
        message,
        warnings,
        updated_ms: now_ms(),
    }
}

/// 一次对齐要做的事：先撤什么、再建什么、最后撤什么、哪些直接复用。
///
/// 拆成纯函数是为了能单测：这里的判定（谁该复用、谁该让位）正是
/// 「每开一个标签撞一次端口」那类 bug 的藏身处，不该只能靠真连一台机器来验。
#[derive(Debug, Default, PartialEq, Eq)]
struct Plan {
    /// 同 bind 位、但规则已改（例如目标端口变了）：**先**撤掉，把监听位让出来。
    supersede: Vec<InstalledForward>,
    /// 需要新建的规则。
    establish: Vec<PortForwardRule>,
    /// 其余不再需要的（用户删了规则）：新建完成后撤。
    cancel: Vec<InstalledForward>,
    /// 规则未变、隧道上已装好：直接复用，不再请求监听。
    reused: Vec<EstablishedForward>,
}

fn plan(before: &[InstalledForward], desired: &[PortForwardRule]) -> Plan {
    // 没填完的规则（缺目标端口/目标地址）从不建立：`is_complete` 是唯一的
    // 判据，在这里过滤而不是交给调用方，避免漏一处就把半截规则发出去。
    let desired: Vec<&PortForwardRule> = desired.iter().filter(|r| r.is_complete()).collect();

    let mut plan = Plan::default();
    for f in before {
        if desired.iter().any(|d| same_forward(d, &f.rule)) {
            plan.reused.push(f.established.clone());
        }
    }

    for rule in &desired {
        if before.iter().any(|f| same_forward(rule, &f.rule)) {
            continue;
        }
        // 目标变了但绑定位没变：旧监听还占着端口，必须先撤再建，否则新建
        // 会被远端以「端口被占用」拒绝——占住它的正是我们自己。
        let key = bind_key(rule);
        for f in before {
            if !desired.iter().any(|d| same_forward(d, &f.rule))
                && bind_key(&f.rule) == key
                && !plan.supersede.contains(f)
            {
                plan.supersede.push(f.clone());
            }
        }
        plan.establish.push((*rule).clone());
    }

    for f in before {
        if !desired.iter().any(|d| same_forward(d, &f.rule)) && !plan.supersede.contains(f) {
            plan.cancel.push(f.clone());
        }
    }
    plan
}

/// 把隧道上的转发对齐到 `desired`：已有的复用、缺的补建、多的撤销。
async fn reconcile(
    conn: &TunnelConnection,
    desired: &[PortForwardRule],
    timeout: Duration,
) -> TunnelOutcome {
    prune_stale_adopted(conn).await;
    let before = conn.installed_snapshot();
    let plan = plan(&before, desired);
    let mut outcome = TunnelOutcome::default();

    for f in &plan.supersede {
        cancel_forward(conn, f).await;
    }
    for rule in &plan.establish {
        // 同一绑定位上有一个**别人的**监听、而规则又变了：我们既不能撤销它，
        // 也无法把新目标接上去（远端监听归对方会话所有，数据不会送到我们这条
        // 连接）。此时**不**允许「探到有人在听就接手」——接手会登记一个永远
        // 收不到流量的目标，让用户以为新规则生效了。照实报冲突。
        let allow_adopt = !supersedes_adopted(&before, rule);
        match port_forward::establish(&conn.handle, rule, &conn.forwards, timeout, allow_adopt)
            .await
        {
            Ok(done) => {
                // 成功（含接手）：清掉这条规则上次的失败记录，让下一次失败能报出来。
                conn.failures.clear(rule);
                let entry = InstalledForward {
                    rule: rule.clone(),
                    established: done.clone(),
                };
                if done.adopted {
                    log::info!("russh: 端口转发沿用远端已有监听 {}", done.summary());
                    outcome.adopted.push(done);
                } else {
                    log::info!("russh: 端口转发已建立 {}", done.summary());
                    if let Some(message) = probe_local_target(rule).await {
                        outcome.warnings.push(ForwardWarning {
                            rule: rule.clone(),
                            message,
                        });
                    }
                    outcome.established.push(done);
                }
                conn.installed.lock().push(entry);
            }
            Err(e) => {
                let message = format!("{e:#}");
                log::warn!("russh: 端口转发失败: {message}");
                // 同一条规则、同一个原因只报一次：远端端口被别人占着时，
                // 每开一个标签都会失败一遍，反复弹同一句话是噪音。
                if conn.failures.remember(rule, &message) {
                    outcome.errors.push(message);
                } else {
                    outcome.suppressed_errors += 1;
                    log::info!("russh: 端口转发失败与上次相同，不再重复提示");
                }
            }
        }
    }
    for f in &plan.cancel {
        cancel_forward(conn, f).await;
    }

    outcome.reused = plan.reused;
    outcome
}

/// 探测一条新建立规则的本机目标是否在监听。
///
/// 远端监听建好不代表转发可用：本机目标端口没服务时，远端一旦连上来，
/// `forwarded-tcpip` 通道会在桥接阶段立刻断开，用户看到的是「端口能连、
/// 但瞬间断」。提前提示比让用户自己猜更省事。
///
/// 只对新建立的规则做一次，复用 / 接手不重复探测；失败也只是警告，不改
/// 转发状态。
async fn probe_local_target(rule: &PortForwardRule) -> Option<String> {
    let host = rule
        .target_host
        .trim_start_matches('[')
        .trim_end_matches(']');
    if host.is_empty() || matches!(host, "0.0.0.0" | "::") {
        return None;
    }
    let connected = tokio::time::timeout(
        Duration::from_millis(300),
        tokio::net::TcpStream::connect((host, rule.target_port)),
    )
    .await;
    match connected {
        Ok(Ok(stream)) => {
            drop(stream);
            None
        }
        _ => Some(format!(
            "转发目标 {}:{} 当前没有服务在监听，远端连上后会立刻断开",
            rule.target_host, rule.target_port
        )),
    }
}

/// 丢掉已经失效的**接手**监听。
///
/// 接手的监听不归我们管，因此它的生死不受本连接影响：持有它的会话一旦结束
/// （旧版本的标签关掉、用户自己的 `ssh -R` 退出），端口就空了。而我们的
/// `installed` 里还记着它，`plan` 会把它当「已装好」而一直复用——转发静静地
/// 不可用，且永远不会重建。
///
/// 所以每次对齐前先复查一遍接手的条目：探不到了就摘掉，让 `plan` 把它当
/// 缺失的规则重新建立（这次建的是我们自己的监听，后续归我们维护）。
///
/// 只查接手的条目：我们自己建的监听由本连接的生命周期保证，不需要额外探测
/// （多探一次就是多一次无谓的往返）。
async fn prune_stale_adopted(conn: &TunnelConnection) {
    let adopted: Vec<InstalledForward> = conn
        .installed_snapshot()
        .into_iter()
        .filter(|f| f.established.adopted)
        .collect();
    for f in adopted {
        let wire = wire_host(&f.rule.bind_host);
        let port = f.established.bind_port;
        if port_forward::probe_existing_listener(&conn.handle, wire, port).await {
            continue;
        }
        log::info!(
            "russh: 接手的监听 {} 已不存在，改为由本连接重新建立",
            f.established.summary()
        );
        conn.forwards.unregister(wire, port);
        conn.installed.lock().retain(|x| x.rule != f.rule);
    }
}

/// `rule` 是否与某个**接手的**（非我方）监听占用同一个绑定位。
///
/// 是的话就不能再靠「探到有人在听」来接手：那个监听属于别的会话，它上面的
/// 流量不会经过我们这条连接，接手只会让用户以为规则生效。
fn supersedes_adopted(before: &[InstalledForward], rule: &PortForwardRule) -> bool {
    let key = bind_key(rule);
    before
        .iter()
        .any(|f| f.established.adopted && bind_key(&f.rule) == key && !same_forward(&f.rule, rule))
}

/// 撤销一条转发：先让远端停掉监听，再摘掉认领表条目。
///
/// **接手的监听不发撤销请求**：远端那个监听是别人的会话建的，
/// `cancel_tcpip_forward` 撤不掉它（端口不属于本会话），却可能被服务器理解为
/// 一次越权请求。只把认领表条目和本地记录摘掉。
async fn cancel_forward(conn: &TunnelConnection, f: &InstalledForward) {
    let wire = wire_host(&f.rule.bind_host);
    let port = f.established.bind_port;
    if f.established.adopted {
        log::info!("russh: 释放接手的端口转发 {}", f.established.summary());
    } else {
        match conn
            .handle
            .cancel_tcpip_forward(wire.to_string(), u32::from(port))
            .await
        {
            Ok(()) => log::info!("russh: 端口转发已撤销 {}", f.established.summary()),
            Err(e) => log::warn!("russh: 撤销端口转发 {} 失败: {e}", f.established.summary()),
        }
    }
    conn.forwards.unregister(wire, port);
    conn.installed.lock().retain(|x| x.rule != f.rule);
}

/// 该主机活着的隧道上已装好的规则（没有隧道时为**空**）。
///
/// 同步查询（不 await）：系统 ssh 路径要在构造 ssh 参数前判断哪些规则不必再
/// 请求一次监听，那时还在同步上下文里。
pub fn installed_rules(config: &SshConnectionConfig) -> Vec<PortForwardRule> {
    let host = registry().lock().get(&host_key(config)).cloned();
    let Some(host) = host else {
        return Vec::new();
    };
    let Some(conn) = alive_connection(&host) else {
        return Vec::new();
    };
    conn.installed_snapshot()
        .into_iter()
        .map(|f| f.rule)
        .collect()
}

/// 系统 ssh 路径还需要自己用 `-R` 请求的规则：共享隧道已覆盖的摘掉。
///
/// 逐条判断而不是「要么全给要么全不给」：部分覆盖时（隧道是另一个标签建的，
/// 规则集不完全相同）只省掉已覆盖的那些，其余照旧请求——全给会让已覆盖的
/// 端口报一次「被占用」（占住的是我们自己），全不给则会漏掉真正需要的转发。
pub fn rules_for_openssh(
    config: &SshConnectionConfig,
    rules: &[PortForwardRule],
) -> Vec<PortForwardRule> {
    let installed = installed_rules(config);
    if installed.is_empty() {
        return rules.to_vec();
    }
    rules
        .iter()
        .filter(|r| !installed.iter().any(|i| same_forward(r, i)))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::config::{AuthMethod, SshConnectionConfig};

    fn rule(bind_port: u16, target_port: u16) -> PortForwardRule {
        PortForwardRule {
            bind_host: "127.0.0.1".to_string(),
            bind_port,
            target_host: "127.0.0.1".to_string(),
            target_port,
            description: String::new(),
        }
    }

    fn installed(rule: PortForwardRule, actual_bind_port: u16) -> InstalledForward {
        InstalledForward {
            established: EstablishedForward {
                bind_host: rule.bind_host.clone(),
                bind_port: actual_bind_port,
                target_host: rule.target_host.clone(),
                target_port: rule.target_port,
                adopted: false,
            },
            rule,
        }
    }

    /// 与 [`installed`] 同理，但模拟「远端端口上已经有别人的监听、我们只是接手」
    /// 的那条记录：撤销时不能向远端发 `cancel_tcpip_forward`。
    fn adopted(rule: PortForwardRule, actual_bind_port: u16) -> InstalledForward {
        InstalledForward {
            established: EstablishedForward {
                bind_host: rule.bind_host.clone(),
                bind_port: actual_bind_port,
                target_host: rule.target_host.clone(),
                target_port: rule.target_port,
                adopted: true,
            },
            rule,
        }
    }

    fn config(host: &str) -> SshConnectionConfig {
        let mut c = SshConnectionConfig::new(host, "root", AuthMethod::Auto);
        c.port = 22;
        c
    }

    #[test]
    fn host_key_is_per_user_host_port() {
        let mut a = config("10.0.0.1");
        let b = config("10.0.0.2");
        assert_ne!(host_key(&a), host_key(&b));

        // 同一主机不同端口是不同隧道（两个 sshd 各自的监听空间）
        let mut other_port = config("10.0.0.1");
        other_port.port = 2222;
        assert_ne!(host_key(&a), host_key(&other_port));

        // 用户不同也是不同隧道（远端监听属于那个登录会话）
        let mut other_user = config("10.0.0.1");
        other_user.username = "deploy".to_string();
        assert_ne!(host_key(&a), host_key(&other_user));

        a.nickname = Some("别名".to_string());
        assert_eq!(
            host_key(&a),
            host_key(&config("10.0.0.1")),
            "昵称只是显示用，不该分裂隧道"
        );
        assert_eq!(host_key(&b), "root@10.0.0.2:22");
    }

    #[test]
    fn plan_reuses_unchanged_rules_without_rebinding() {
        // 这是「每开一个标签撞一次端口」的直接回归测试：同一条规则第二次来
        // 必须复用，而不是再 establish 一遍。
        let r = rule(3801, 3801);
        let before = vec![installed(r.clone(), 3801)];

        let p = plan(&before, std::slice::from_ref(&r));
        assert!(p.establish.is_empty(), "已装好的规则不该重复请求监听");
        assert!(p.supersede.is_empty());
        assert!(p.cancel.is_empty());
        assert_eq!(p.reused.len(), 1);
        assert_eq!(p.reused[0].bind_port, 3801);
    }

    #[test]
    fn plan_establishes_only_missing_rules() {
        let existing = rule(3801, 3801);
        let added = rule(3800, 3800);
        let before = vec![installed(existing.clone(), 3801)];

        let p = plan(&before, &[existing.clone(), added.clone()]);
        assert_eq!(p.establish, vec![added]);
        assert_eq!(p.reused.len(), 1, "已有那条仍是复用");
        assert!(p.cancel.is_empty());
        assert!(p.supersede.is_empty());
    }

    #[test]
    fn plan_cancels_rules_removed_from_config() {
        let kept = rule(3801, 3801);
        let dropped = rule(3800, 3800);
        let before = vec![installed(kept.clone(), 3801), installed(dropped, 3800)];

        let p = plan(&before, std::slice::from_ref(&kept));
        assert!(p.establish.is_empty());
        assert_eq!(p.cancel.len(), 1, "配置里删掉的规则要撤销监听");
        assert_eq!(p.cancel[0].rule.bind_port, 3800);
    }

    #[test]
    fn plan_supersedes_same_bind_port_before_rebinding() {
        // 目标改了、绑定端口没变：旧监听还占着端口，必须先撤再建，
        // 否则新建会被远端以「端口被占用」拒绝（占住的是我们自己）。
        let old = rule(3801, 3801);
        let new = rule(3801, 9090);
        let before = vec![installed(old.clone(), 3801)];

        let p = plan(&before, std::slice::from_ref(&new));
        assert_eq!(p.supersede.len(), 1);
        assert_eq!(p.supersede[0].rule, old);
        assert_eq!(p.establish, vec![new]);
        assert!(
            p.cancel.is_empty(),
            "被顶替的那条已进 supersede，不该再撤一次"
        );
        assert!(p.reused.is_empty(), "规则变了就不是复用");
    }

    #[test]
    fn plan_does_not_supersede_across_different_bind_ports() {
        // 换端口不该牵连旧监听：那是两条互不相干的规则，旧的那条按「移除」撤。
        let old = rule(3801, 3801);
        let new = rule(3802, 3802);
        let before = vec![installed(old.clone(), 3801)];

        let p = plan(&before, std::slice::from_ref(&new));
        assert!(p.supersede.is_empty());
        assert_eq!(p.establish, vec![new]);
        assert_eq!(p.cancel.len(), 1);
        assert_eq!(p.cancel[0].rule, old);
    }

    #[test]
    fn plan_matches_port_zero_rules_by_rule_not_by_assigned_port() {
        // 「让远端挑端口」的规则实际绑定端口每次都不同；按端口比对会把它
        // 认成新规则、每开一个标签多绑一个监听。按规则比对才是对的。
        let r = rule(0, 3000);
        let before = vec![installed(r.clone(), 40001)];

        let p = plan(&before, std::slice::from_ref(&r));
        assert!(p.establish.is_empty(), "端口 0 的规则也不该重复绑定");
        assert_eq!(p.reused.len(), 1);
        assert_eq!(p.reused[0].bind_port, 40001, "复用要回报服务器分配的端口");
    }

    #[test]
    fn plan_ignores_incomplete_rules() {
        let mut incomplete = rule(3801, 0);
        incomplete.target_port = 0;
        let p = plan(&[], &[incomplete]);
        assert!(p.establish.is_empty(), "半截规则不该被发出去");
        assert!(p.cancel.is_empty());
    }

    #[test]
    fn plan_reuses_rule_when_only_description_changed() {
        // 备注是纯展示字段：改它不该重建监听（重建期间端口会短暂空出来，
        // 可能被别的进程抢走）。
        let mut old = rule(3801, 3801);
        old.description = "改前的备注".to_string();
        let mut new = rule(3801, 3801);
        new.description = "改后的备注".to_string();

        let p = plan(&[installed(old, 3801)], std::slice::from_ref(&new));
        assert!(p.establish.is_empty(), "只改备注不该重新绑定");
        assert!(p.cancel.is_empty());
        assert!(p.supersede.is_empty());
        assert_eq!(p.reused.len(), 1);
    }

    #[test]
    fn plan_treats_target_change_as_a_rebind() {
        // 目标变了是真正的变更：必须重建（不是复用）。
        let old = rule(3801, 3801);
        let new = rule(3801, 9090);
        let p = plan(&[installed(old, 3801)], std::slice::from_ref(&new));
        assert_eq!(p.establish, vec![new]);
        assert_eq!(p.supersede.len(), 1);
        assert!(p.reused.is_empty());
    }

    #[test]
    fn bind_key_uses_wire_form_of_ipv6() {
        let mut v6 = rule(3801, 3801);
        v6.bind_host = "[::1]".to_string();
        assert_eq!(bind_key(&v6), ("::1".to_string(), 3801));
    }

    #[test]
    fn empty_rules_do_not_create_registry_entries() {
        // 没配转发的主机不该因为「连过一次」就在注册表里留条目：那会让
        // 每台连过的机器都占一份状态，且 `has_live_tunnel` 会误报。
        let c = config("198.51.100.9");
        assert!(!has_live_tunnel(&c));
        assert!(installed_rules(&c).is_empty());
        assert!(!has_live_tunnel(&c), "查询本身不该留下痕迹");
    }

    #[test]
    fn rules_for_openssh_is_passthrough_when_no_tunnel_is_installed() {
        // 没有共享隧道（纯 PTY 用户）：规则原样交给 `-R`，行为与改动前一致。
        let c = config("198.51.100.10");
        let rules = vec![rule(3801, 3801), rule(3800, 3800)];
        assert_eq!(rules_for_openssh(&c, &rules), rules);
        assert!(installed_rules(&c).is_empty());

        // 单条规则同理（`from_ref` 避免为一条规则建 Vec）。
        let single = rule(3801, 3801);
        assert_eq!(
            rules_for_openssh(&c, std::slice::from_ref(&single)),
            vec![single]
        );
    }

    #[test]
    fn has_live_tunnel_is_false_before_any_tunnel_exists() {
        // 未建立过隧道的主机：既没有活隧道，也没有已装规则。
        let c = config("198.51.100.8");
        assert!(!has_live_tunnel(&c));
        assert!(installed_rules(&c).is_empty());
    }

    #[test]
    fn adopted_listener_is_reused_and_not_reestablished() {
        // 接手来的监听也是「已装好」：同一条规则第二次来必须复用，
        // 不能再发一次 tcpip_forward（那会再撞一次端口）。
        let r = rule(3801, 3801);
        let before = vec![adopted(r.clone(), 3801)];

        let p = plan(&before, std::slice::from_ref(&r));
        assert!(p.establish.is_empty(), "已接手的规则不该再请求监听");
        assert!(p.cancel.is_empty());
        assert!(p.supersede.is_empty());
        assert_eq!(p.reused.len(), 1);
    }

    #[test]
    fn adopted_listener_is_not_cancelled_remotely() {
        // 接手来的监听属于别人的会话：`cancel_tcpip_forward` 撤不掉它，
        // 发过去只会得到错误。因此 `cancel_forward` 对它必须走「只摘本地记录」
        // 这条路。这里直接验证判据本身（真发请求需活连接，无法单测）。
        let r = rule(3801, 3801);
        assert!(adopted(r.clone(), 3801).established.adopted);
        assert!(!installed(r, 3801).established.adopted);
    }

    #[test]
    fn adopted_listener_blocks_silent_takeover_when_rule_changed() {
        // 同绑定位上占着的是**别人的**监听、而目标变了：不能靠「探到有人在听」
        // 接手（那个监听上的流量不会经过我们这条连接），必须照实报冲突。
        let old = rule(3801, 3801);
        let new = rule(3801, 9090);
        let before = vec![adopted(old.clone(), 3801)];

        assert!(
            supersedes_adopted(&before, &new),
            "规则变了 + 占位是别人的监听 ⇒ 不允许接手"
        );
        // 规则没变就是普通复用，不涉及接手。
        assert!(!supersedes_adopted(&before, &old));
        // 我们自己建的监听被顶替是正常路径（先撤后建），不受这条限制。
        assert!(!supersedes_adopted(&[installed(old.clone(), 3801)], &new));
        // 不同绑定位互不相干。
        assert!(!supersedes_adopted(&before, &rule(3802, 9090)));
    }

    #[test]
    fn repeated_identical_failure_is_reported_only_once() {
        // 远端端口被别的进程占着时，每开一个标签都会失败一遍；同一原因
        // 只该报一次，否则用户被同一句话反复打扰。
        let failures = FailureLog::default();
        let r = rule(3801, 3801);

        assert!(failures.remember(&r, "端口已被占用"), "首次要报");
        assert!(!failures.remember(&r, "端口已被占用"), "同一原因不再报");
        assert!(
            failures.remember(&r, "sshd 关闭了转发"),
            "原因变了要重报（那是新情况）"
        );
        assert!(!failures.remember(&r, "sshd 关闭了转发"));

        // 不同规则各自记账，互不影响。
        let other = rule(3802, 3802);
        assert!(failures.remember(&other, "端口已被占用"));

        // 成功一次就清掉记录：之后再失败应当重新报出来。
        failures.clear(&r);
        assert!(failures.remember(&r, "sshd 关闭了转发"));
    }

    #[test]
    fn failure_dedupe_ignores_description_changes() {
        // 判据是转发语义（`same_forward`），改备注不算另一条规则。
        let failures = FailureLog::default();
        let mut before = rule(3801, 3801);
        before.description = "改前".to_string();
        let mut after = rule(3801, 3801);
        after.description = "改后".to_string();

        assert!(failures.remember(&before, "端口已被占用"));
        assert!(
            !failures.remember(&after, "端口已被占用"),
            "只改备注不该让同一条失败重新报"
        );
    }

    fn established(rule: PortForwardRule) -> EstablishedForward {
        // 端口 0 的规则由远端分配实际端口；模拟成 40001，用来验证归属匹配
        // 不能按规则里的 0 比对。
        let bind_port = if rule.bind_port == 0 {
            40001
        } else {
            rule.bind_port
        };
        EstablishedForward {
            bind_host: rule.bind_host.clone(),
            bind_port,
            target_host: rule.target_host.clone(),
            target_port: rule.target_port,
            adopted: false,
        }
    }

    fn owner(label: &str, rules: Vec<PortForwardRule>) -> OwnerRules {
        OwnerRules {
            label: label.to_string(),
            config: config("owner.test"),
            rules,
        }
    }

    #[test]
    fn merge_owners_unions_rules_from_multiple_machines() {
        // 同一个 host 存了两份机器配置（不同昵称）时，转发必须是并集：
        // 任何一台直接按自己的规则 acquire 都会撤掉另一台的监听。
        let mut owners = BTreeMap::new();
        owners.insert(
            "machine:a".to_string(),
            owner("lingsi-ubuntu", vec![rule(3080, 3080), rule(7893, 7893)]),
        );
        owners.insert(
            "machine:b".to_string(),
            owner(
                "lingsi_ubuntu24.04",
                vec![rule(3801, 3801), rule(7893, 7893)],
            ),
        );

        let merged = merge_owners(&owners);
        assert!(merged.conflicts.is_empty());
        assert_eq!(merged.rules.len(), 3, "7893 重复只保留一条");
        assert!(merged.rules.iter().any(|r| r.bind_port == 3080));
        assert!(merged.rules.iter().any(|r| r.bind_port == 3801));
        assert!(merged.rules.iter().any(|r| r.bind_port == 7893));
    }

    #[test]
    fn merge_owners_reports_conflicting_targets_and_keeps_first() {
        // 同一远端端口映射到不同目标：只能保留一条，另一条必须报出来，
        // 不能静默丢弃让用户以为两条都生效了。
        let mut owners = BTreeMap::new();
        owners.insert(
            "machine:a".to_string(),
            owner("机器 A", vec![rule(7893, 7893)]),
        );
        owners.insert(
            "machine:b".to_string(),
            owner("机器 B", vec![rule(7893, 8080)]),
        );

        let merged = merge_owners(&owners);
        assert_eq!(merged.rules.len(), 1);
        assert_eq!(merged.rules[0].target_port, 7893, "BTreeMap 顺序第一条保留");
        assert_eq!(merged.conflicts.len(), 1);
        let conflict = &merged.conflicts[0];
        assert_eq!(conflict.owner, "machine:b", "冲突只归给被丢掉规则的那台");
        assert!(conflict.message.contains("机器 A") && conflict.message.contains("机器 B"));
        assert!(conflict.message.contains("7893") && conflict.message.contains("8080"));
    }

    #[test]
    fn merge_owners_does_not_conflict_on_random_bind_ports() {
        // bind_port == 0 让远端每次挑一个随机端口，不占固定监听位，
        // 两条规则可以同时存在。
        let mut owners = BTreeMap::new();
        owners.insert("machine:a".to_string(), owner("A", vec![rule(0, 3000)]));
        owners.insert("machine:b".to_string(), owner("B", vec![rule(0, 3001)]));

        let merged = merge_owners(&owners);
        assert!(merged.conflicts.is_empty());
        assert_eq!(merged.rules.len(), 2);
    }

    #[test]
    fn register_owner_moves_owner_between_hosts() {
        let host_a = "owner-move-a.test";
        let host_b = "owner-move-b.test";
        let a = config(host_a);
        let b = config(host_b);

        register_owner(&a, "machine:move", "A", &[rule(3801, 3801)]);
        assert!(
            host_tunnel(&host_key(&a))
                .owners
                .lock()
                .contains_key("machine:move")
        );

        // host 改了：旧主机上不能留下这个 owner 的需求。
        register_owner(&b, "machine:move", "B", &[rule(3802, 3802)]);
        let old = host_tunnel(&host_key(&a));
        let new = host_tunnel(&host_key(&b));
        assert!(!old.owners.lock().contains_key("machine:move"));
        assert!(new.owners.lock().contains_key("machine:move"));
        assert_eq!(
            merge_owners(&new.owners.lock()).rules,
            vec![rule(3802, 3802)]
        );

        // 没有活隧道时 release 不会 spawn 真的 SSH 连接；这里直接清表。
        registry().lock().remove(&host_key(&a));
        registry().lock().remove(&host_key(&b));
    }

    #[test]
    fn same_rule_set_ignores_order_and_description() {
        let mut renamed = rule(3801, 3801);
        renamed.description = "新备注".to_string();
        assert!(same_rule_set(
            &[rule(3801, 3801), rule(3800, 3800)],
            &[rule(3800, 3800), renamed]
        ));
        assert!(!same_rule_set(&[rule(3801, 3801)], &[rule(3801, 9090)]));
    }

    #[test]
    fn report_ready_when_only_new_forwards_established() {
        let mut outcome = TunnelOutcome::default();
        outcome.established.push(established(rule(7893, 7893)));
        let report = report_from_outcome(&outcome, &[], true);
        assert_eq!(report.state, TunnelReportState::Ready);
        assert!(
            report
                .message
                .as_deref()
                .unwrap_or_default()
                .contains("7893")
        );
    }

    #[test]
    fn report_ready_is_quiet_when_only_reusing_or_adopting() {
        // 隧道是另一个标签/机器条目建的：本标签只是复用它，不该再弹一次。
        let mut outcome = TunnelOutcome::default();
        outcome.reused.push(established(rule(7893, 7893)));
        assert_eq!(
            report_from_outcome(&outcome, &[], true).state,
            TunnelReportState::Ready
        );
        assert!(report_from_outcome(&outcome, &[], true).message.is_none());

        let mut adopted_outcome = TunnelOutcome::default();
        adopted_outcome.adopted.push(established(rule(7893, 7893)));
        assert!(
            report_from_outcome(&adopted_outcome, &[], true)
                .message
                .is_none()
        );
    }

    #[test]
    fn report_partial_when_some_rules_fail() {
        let mut outcome = TunnelOutcome::default();
        outcome.established.push(established(rule(7893, 7893)));
        outcome.errors.push("端口 3080 被占用".to_string());
        let report = report_from_outcome(&outcome, &[], true);
        assert_eq!(report.state, TunnelReportState::Partial);
        assert!(
            report
                .message
                .as_deref()
                .unwrap_or_default()
                .contains("3080")
        );
    }

    #[test]
    fn report_failed_when_tunnel_could_not_be_established() {
        let outcome = TunnelOutcome::tunnel_error("认证失败".to_string());
        assert!(outcome.tunnel_failed);
        let report = report_from_outcome(&outcome, &[], true);
        assert_eq!(report.state, TunnelReportState::Failed);
    }

    #[test]
    fn report_failed_when_all_rules_fail_without_a_success() {
        let mut outcome = TunnelOutcome::default();
        outcome.errors.push("端口 3080 被占用".to_string());
        assert_eq!(
            report_from_outcome(&outcome, &[], true).state,
            TunnelReportState::Failed
        );
    }

    #[test]
    fn report_partial_when_conflicts_exist() {
        let mut outcome = TunnelOutcome::default();
        outcome.established.push(established(rule(7893, 7893)));
        let conflicts = vec!["远端 7893 被映射到不同目标".to_string()];
        let report = report_from_outcome(&outcome, &conflicts, true);
        assert_eq!(report.state, TunnelReportState::Partial);
        assert_eq!(report.warnings, conflicts);
    }

    #[test]
    fn report_none_when_machine_has_no_rules() {
        let report = report_from_outcome(&TunnelOutcome::default(), &[], false);
        assert_eq!(report.state, TunnelReportState::None);
        assert!(report.message.is_none());
    }

    #[test]
    fn local_target_warning_does_not_turn_ready_into_failure() {
        // 远端监听建好了、只是本机目标没起服务：转发本身是成功的，
        // 状态应保持 Ready，警告单独带出去。
        let mut outcome = TunnelOutcome::default();
        outcome.established.push(established(rule(7893, 7893)));
        outcome.warnings.push(ForwardWarning {
            rule: rule(7893, 7893),
            message: "转发目标 127.0.0.1:7893 当前没有服务在监听".to_string(),
        });
        let report = report_from_outcome(&outcome, &[], true);
        assert_eq!(report.state, TunnelReportState::Ready);
        assert_eq!(report.warnings.len(), 1);
    }

    #[test]
    fn reports_only_mention_the_owners_own_rules() {
        // 同一主机两份机器配置：A 的端口不该出现在 B 的提示里。
        let mut outcome = TunnelOutcome::default();
        outcome.established.push(established(rule(3080, 3080)));
        outcome.established.push(established(rule(3801, 3801)));

        let a = report_for_rules(&[rule(3080, 3080)], &outcome, &[]);
        assert_eq!(a.state, TunnelReportState::Ready);
        let text = a.message.unwrap_or_default();
        assert!(text.contains("3080"), "{text}");
        assert!(!text.contains("3801"), "A 不该看到 B 的端口：{text}");

        let b = report_for_rules(&[rule(3801, 3801)], &outcome, &[]);
        let text = b.message.unwrap_or_default();
        assert!(text.contains("3801") && !text.contains("3080"), "{text}");
    }

    #[test]
    fn reports_only_include_warnings_for_the_owners_own_rules() {
        let mut outcome = TunnelOutcome::default();
        outcome.established.push(established(rule(3080, 3080)));
        outcome.established.push(established(rule(3801, 3801)));
        outcome.warnings.push(ForwardWarning {
            rule: rule(3080, 3080),
            message: "本机 3080 没有服务".to_string(),
        });

        let a = report_for_rules(&[rule(3080, 3080)], &outcome, &[]);
        assert_eq!(a.warnings, vec!["本机 3080 没有服务".to_string()]);

        let b = report_for_rules(&[rule(3801, 3801)], &outcome, &[]);
        assert!(b.warnings.is_empty(), "B 不该收到 A 的警告");
    }

    #[test]
    fn random_bind_port_rules_still_match_their_established_entry() {
        // 远端分配的端口与规则里的 0 不同；按 0 比对会让这条规则永远
        // 匹配不上自己的成功项，状态误报成「全部失败」。
        let mut outcome = TunnelOutcome::default();
        outcome.established.push(established(rule(0, 3000)));
        let report = report_for_rules(&[rule(0, 3000)], &outcome, &[]);
        assert_eq!(report.state, TunnelReportState::Ready);
    }
}
