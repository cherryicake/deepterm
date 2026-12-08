//! LSP 全局管理器：gpui 侧的门面。
//!
//! 纯状态机在 `lsp::project` 里（无 gpui 依赖）。这一层只把
//! 状态挂成 gpui `Global`，并把 `&App` 转成对状态机的调用。
//!
//! 拆分理由见 crate 文档：协议层与进程管理不需要 GUI，把它们留在 app 里
//! 会让「编一个 LSP 客户端」变成「编整个编辑器」。

use std::path::Path;
use std::sync::Arc;

use lsp::client::LspClient;
// 以下只在测试里用：生产路径经 `LspManager` 的方法走。
use gpui::{App, Global};
#[cfg(test)]
use lsp::project::{
    ROOT_PROBE_RETRY, fallback_root, project_root, remote_project_root, remote_root_is_known,
    root_cache_key, root_probe_failures_lock,
};
use lsp::project::{ServerKey, ServerSnapshot, ServerState, ServerTable};
use lsp::registry::LspContent;

/// LSP 全局管理器（gpui 门面）。
///
/// 实际状态在 [`LspManager::table`] 里，这一层只提供 gpui 侧的入口。
pub struct LspManager {
    table: Arc<parking_lot::Mutex<ServerTable>>,
}

impl Global for LspManager {}

/// 读 `lsp` 段设置；未注册 `SettingsStore` 时按「全局关闭」处理。
///
/// **必须走 `try_global`**：单测里很多用例只初始化了 `LspManager` 而没有
/// `SettingsStore`，用 `global` 会直接 panic。
fn lsp_settings(_cx: &App) -> std::sync::Arc<LspContent> {
    // **单一数据源**：`SettingsStore::recompute` 每次合并完设置就推给协议层
    // （见 `settings::set_lsp_content`），这里读同一份。
    //
    // 不再直接 `cx.try_global::<SettingsStore>()`：那样 crate 内的
    // `registry` / `project` 得不到设置（它们没有 `&App`），于是同一个
    // `lsp.enabled` 在门面层和状态机层各读一次、口径可能分叉。
    lsp::settings::lsp_content()
}

impl LspManager {
    pub fn init(cx: &mut App) {
        cx.set_global(Self {
            table: Arc::new(parking_lot::Mutex::new(ServerTable::default())),
        });
    }

    /// 某个文件**该归哪个服务器键**（本地与远端同一个口径）。
    ///
    /// 取代原来的 `server_for_file` / `server_for_remote_file` 两个几乎重复的
    /// 入口：两者只在「根怎么算」与「键里带不带主机」上不同，而调用方
    /// （`LspSession::connect`）还需要拿到**算出来的那个根**——只管发请求的
    /// 包装函数给不了。跨文件跳转要靠它把目标文件挂回发起跳转的那个进程
    /// （见 `crate::editor::Editor::lsp_jump_roots`）。
    ///
    /// 远端的根在**那台机器上**探测（经 [`root_for`]）：退回本地
    /// `project_root` 看的是本地磁盘，结果必错。探测是一次同步往返，
    /// 只在「首次为该目录算根」时发生，之后走缓存（见 [`remote_root_is_known`]）。
    pub fn key_for_file(
        path: &Path,
        language: &str,
        ssh_config: Option<ssh::SshConnectionConfig>,
    ) -> ServerKey {
        ServerKey {
            root: lsp::project::root_for(path, ssh_config.as_ref()),
            language: language.to_string(),
            ssh_config,
        }
    }

    /// 按 key 取（必要时启动）服务器。
    ///
    /// 与 [`Self::key_for_file`] 分成两层：菜单要操作的服务器不一定对应
    /// 「当前打开的文件」，而项目根 + 语言才是进程的唯一标识。
    ///
    /// 返回 `None` 表示：该语言无可用服务器、已被显式禁用、用户手动停掉、
    /// 或之前启动失败。调用方降级为「无 LSP」即可。
    ///
    /// 返回 `Some(rx)` 时，结果通过 channel 送达——启动握手可能耗时数百毫秒，
    /// 不能在 UI 线程上等。
    pub fn server_for_key(
        cx: &mut App,
        key: &ServerKey,
    ) -> Option<async_channel::Receiver<Option<Arc<LspClient>>>> {
        Self::server_for_key_with_override(cx, key, false)
    }

    /// 按 key 取（必要时启动）服务器，`override_disabled` 时无视全局开关。
    ///
    /// # 为什么需要这个开关
    ///
    /// 默认关闭（`lsp.enabled = false`）是产品决策，但用户仍然要能**手动开启**
    /// ——需求原话就是「默认关闭 + 用户可通过菜单开启/关闭」。若菜单的
    /// 「Start Server」也走全局开关，那默认状态下这一项点了没反应：
    /// 用户看到 chip、点开菜单、按启动，什么都没有发生。
    ///
    /// 所以只有**用户显式操作**（菜单 Start / Restart）才传 `true`：
    /// 那是一次明确的授权，不该被全局默认值挡回去。自动路径
    /// （打开文件、切换标签）一律传 `false`，保持默认关闭。
    ///
    /// 语言级的显式禁用（`servers.<lang>.enabled = false` 或空命令）**仍然
    /// 生效**：那是用户针对这门语言的明确选择，与全局默认值不是一回事。
    ///
    /// 实现上把 `override_disabled` 一路传到候选链的 gate，而不是克隆一份
    /// 改过 `enabled` 的设置——这个入口在渲染/菜单路径上会被反复调用。
    pub fn server_for_key_with_override(
        cx: &mut App,
        key: &ServerKey,
        override_disabled: bool,
    ) -> Option<async_channel::Receiver<Option<Arc<LspClient>>>> {
        let settings = lsp_settings(cx);
        let table = cx.global::<Self>().table.clone();

        // 用户按过「停止」：不再自动拉起。这一条必须排在 `ready` 查询**之前**，
        // 否则「停止 → 换标签再切回来」会把服务器复活。
        if lock(&table).is_stopped(key) {
            log::debug!(
                "lsp: {} for {:?} is stopped by user, not starting",
                key.language,
                key.root
            );
            return None;
        }

        // 已就绪：立即投递，不起任务。
        //
        // **这一步与全局开关无关**：进程是用户显式拉起来的（菜单 Start），
        // 那时已经授权过一次。默认关闭的含义是「不自动起」，不是「起了也要
        // 装作没起」——否则用户在项目里开第二个文件时会另起一个进程，
        // 两个进程各持一份文档，诊断与补全互相错。
        {
            let mut guard = lock(&table);
            if let Some(client) = guard.get(key) {
                let (tx, rx) = async_channel::bounded(1);
                let _ = tx.try_send(Some(client));
                return Some(rx);
            }
            // 进程已死（崩溃/被杀）：清掉旧记录，允许重启。
            if guard.ready.contains_key(key) {
                guard.ready.remove(key);
            }
            if guard.failed.contains(key) {
                return None;
            }
            // **正在握手的也算「已经有授权了」**：菜单按「Start」时
            // `start_lsp_server_for_key` 先用 `override_disabled = true` 把进程
            // 拉起来，紧接着对每个标签调 `start_lsp_for_tab`，而那条路走的是
            // `override_disabled = false`。若这里只认 `ready` 不认 `starting`，
            // 全局开关（默认关闭）就会在 gate 处把标签挡在门外：进程起了，
            // 但没有任何标签向它 `didOpen`，当前文件依旧没有诊断。Restart 更糟
            // ——`stop_sessions_for_key` 已经把会话拆了，从此再也接不回来。
            // 与上面 `ready` 那一档同理：进程是用户显式拉起来的，那时已经授权
            // 过一次，「默认关闭」是不自动起，不是起了也装作没起。
            if let Some(waiters) = guard.starting.get_mut(key) {
                // 只登记，不发东西：结果由启动任务完成时统一投递给所有 waiter。
                let (tx, rx) = async_channel::bounded(1);
                waiters.push(tx);
                return Some(rx);
            }
        }

        // 到这里才查语言配置：前面两条（已停止 / 已就绪）与开关无关，
        // 而这个 gate 只该挡「要不要**新起**一个进程」。
        //
        // gate **只看设置，不碰主机**：三种拒绝原因（全局关闭且未授权、
        // 语言级禁用、不在表里）都不需要一次往返，而候选链「装没装」的探测
        // 挪到下面的 spawn 任务里做——这个函数在 UI 线程上被调用（打开文件、
        // 切标签、菜单启动），远端探测是同步 SSH 往返，放在这里就是界面卡顿。
        let candidates =
            crate::editor::lsp::registry::launch_gate(&key.language, &settings, override_disabled);
        if candidates.is_empty() {
            return None;
        }

        let (tx, rx) = async_channel::bounded(1);
        let should_spawn = {
            let mut guard = lock(&table);
            match guard.starting.get_mut(key) {
                Some(waiters) => {
                    waiters.push(tx);
                    false
                }
                None => {
                    guard.starting.insert(key.clone(), vec![tx]);
                    true
                }
            }
        };

        if should_spawn {
            let table2 = table.clone();
            let key2 = key.clone();
            // 日志 sink 在 spawn 前就建好：`initialize` 握手那几帧要能看到。
            // 挂在连接上而不是客户端上——发送与接收都发生在 `Connection` 里。
            let logger = crate::editor::lsp::log::sink_for(&key2);
            smol::spawn(async move {
                // 按**目标主机**挑候选：远端文件必须问那台机器，否则本地有
                // pyright、远端只有 ruff 时会选中前者并在远端失败。
                // 这一步在后台线程上阻塞是故意的（见上面的 gate）。
                let Some(config) = crate::editor::lsp::registry::pick_from_candidates(
                    &candidates,
                    key2.ssh_config.as_ref(),
                ) else {
                    lock(&table2).finish(key2, None);
                    return;
                };
                let program = config.command.clone();
                let args = config.args.clone();
                // 只标 `user@host`（不带端口）：日志是给人扫的，一台机器的多个
                // 端口转发在服务器归属上没有区别。
                let remote_tag = key2
                    .ssh_config
                    .as_ref()
                    .map(|c| format!(" (remote {}@{})", c.username, c.host))
                    .unwrap_or_default();
                // 本地起子进程，远端经 SSH channel。两者共用同一条握手代码，
                // 差别只在「连接怎么来」（见 `LspClient::start_remote`）。
                let result = match key2.ssh_config.clone() {
                    Some(ssh_config) => {
                        LspClient::start_remote(
                            &ssh_config,
                            &program,
                            &args,
                            key2.root.clone(),
                            Some(logger),
                        )
                        .await
                    }
                    None => {
                        LspClient::start_with_logger(
                            &program,
                            &args,
                            key2.root.clone(),
                            Some(logger),
                        )
                        .await
                    }
                };
                // 「问不到主机」与「这台机器没装」必须分道收尾：前者不写
                // `failed`，否则一次 SSH 抖动就永久拉黑这个项目的服务器。
                let unreachable = matches!(
                    &result,
                    Err(e) if e.downcast_ref::<ssh::lsp_channel::RemoteUnreachable>().is_some()
                );
                let client = match result {
                    Ok(client) => {
                        log::info!("lsp: started `{program}` for {}{remote_tag}", key2.language);
                        Some(Arc::new(client))
                    }
                    Err(e) => {
                        // 降级：只记日志。服务器缺失是常态，不能弹窗打断编辑。
                        //
                        // `{e:#}` 而不是 `{e}`：后者只打最外层的上下文
                        // （`failed to spawn language server \`rust-analyzer\``），
                        // 把真正的原因（`No such file or directory`——即命令不在
                        // `PATH` 里）藏在 source chain 里，排查时看不出是缺二进制
                        // 还是别的问题。
                        //
                        // 远端多一类失败：命令在那台机器上不存在。
                        // `resolve_remote_binary` 已经把原因写进错误消息
                        // （含 user@host 与「去装还是给绝对路径」的建议），
                        // 这里原样透出即可，不要再包一层。
                        log::error!(
                            "lsp: failed to start `{program}` for {}{remote_tag}: {e:#}",
                            key2.language
                        );
                        None
                    }
                };
                if unreachable && client.is_none() {
                    lock(&table2).finish_retryable(key2);
                } else {
                    lock(&table2).finish(key2, client);
                }
            })
            .detach();
        }

        Some(rx)
    }

    /// 某语言在**目标主机**上最终生效的启动命令（无可用服务器时为 `None`）。
    ///
    /// 供失败提示与 chip「指名道姓」用：只说「rust 服务器启动失败」，用户
    /// 不知道缺的是哪个二进制、该装什么。给出 `rust-analyzer` 就能直接对照。
    ///
    /// 状态栏渲染远端标签时必须传 `ssh_config`：否则 chip 上显示的是
    /// **本机**装的那个服务器名，与远端实际跑的不是一个。
    ///
    /// **绕开全局 `enabled` 开关**（`override_disabled = true`）：这里回答的是
    /// 「这个文件归哪个服务器管」，而开关回答的是「现在起没起」——两者混用
    /// 时，默认关闭会让 chip 显示不出服务器名、菜单也只能退回语言名 `python`，
    /// 用户既不知道该接哪个 LSP，也看不出点「启动」会起什么。
    /// 语言级的显式禁用（`enabled: false` / 空命令）仍然返回 `None`。
    ///
    /// **只读缓存，绝不在这里发网络请求**（`Resolve::Cached`）：这个函数在
    /// 状态栏的 `render` 路径上，每帧一次。远端探测是同步 SSH 往返，
    /// 主机不可达时一次要 15s——每帧去问等于把界面冻死。返回 `None` 表示
    /// 「还不知道或确实没有」，编辑器起后台补探（见 [`Self::pending_chain_probe`]）。
    pub fn configured_command_on(
        cx: &App,
        language: &str,
        ssh_config: Option<&ssh::SshConnectionConfig>,
    ) -> Option<String> {
        let settings = lsp_settings(cx);
        crate::editor::lsp::registry::server_for_language_cached(
            language,
            Some(&settings),
            ssh_config,
            true,
        )
        .map(|c| c.command)
    }

    /// 这台主机上还有哪些候选「没探过」——编辑器据此起一次后台补探。
    ///
    /// 返回空表示不需要探（本机、用户显式配了命令、或全部已有确定结论）。
    /// 本函数自身只读缓存，所以可以在开标签/开菜单时随手调。
    pub fn pending_chain_probe(
        cx: &App,
        language: &str,
        ssh_config: Option<&ssh::SshConnectionConfig>,
    ) -> Vec<String> {
        let settings = lsp_settings(cx);
        crate::editor::lsp::registry::pending_chain_probe(language, &settings, ssh_config)
    }

    /// 冷却期里最早还有多久可以重问（远端专用）。
    ///
    /// 待探列表为空**不等于**不用探：主机不可达时那 30 秒的退避窗口内候选
    /// 不会被列出，于是没人再去问。编辑器据此排一次延迟重试。
    pub fn chain_probe_cooldown(
        cx: &App,
        language: &str,
        ssh_config: Option<&ssh::SshConnectionConfig>,
    ) -> Option<std::time::Duration> {
        let settings = lsp_settings(cx);
        crate::editor::lsp::registry::chain_probe_cooldown(language, &settings, ssh_config)
    }

    /// 这门语言**有**可用的服务器吗（不关心此刻起没起），候选链在**目标主机**上问。
    ///
    /// 与 [`Self::configured_command_on`] 的差别只有返回值：这个给「状态栏该不该
    /// 占位」用。默认关闭时 `server_for_language` 返回 `None`，但语言表里
    /// 确实有 rust-analyzer——此时状态栏要显示「未启动」而不是留白，
    /// 否则用户无从得知这个文件本来可以接 LSP。
    ///
    /// 远端标签必须传 `ssh_config`：否则「有没有服务器」按本机 PATH 判定，
    /// 而实际能不能起要看那台机器。两边口径不一致会表现成两种坏结果——
    /// 本机没装、远端装了 → 该显示「未启动」却留白；
    /// 本机装了、远端没装 → 显示「未启动」，用户点了启动后在远端失败。
    ///
    /// 同样**不阻塞**：还没探过的远端答 `true`（宁可先挂出一个可点的 chip，
    /// 也别把唯一的开启入口藏起来），探明全都没有才答 `false`。
    pub fn language_has_server_on(
        cx: &App,
        language: &str,
        ssh_config: Option<&ssh::SshConnectionConfig>,
    ) -> bool {
        let settings = lsp_settings(cx);
        crate::editor::lsp::registry::language_might_have_server_on(&settings, language, ssh_config)
    }

    /// 列举当前已知的全部服务器进程。
    ///
    /// 顺序：跑着的在前，启动中、已停止、失败的排后面；同状态内按语言名排，
    /// 让菜单每次刷新不要跳。
    ///
    /// **只在用户打开菜单时调一次**：这里要读每个 client 的 pid / 版本并解析
    /// 生效命令，不该出现在 `render` 路径上。
    ///
    /// 先在持锁下把表抄成 (key, state, client) 列表，**放锁之后**再解析命令：
    /// 候选链的「装没装」在缓存未命中时会跑 `--version` 子进程或 SSH 探测，
    /// 持着锁做这些 I/O 会把并发的 `server_for_key` / `stop` 全部堵住。
    pub fn snapshots(cx: &App) -> Vec<ServerSnapshot> {
        let table = cx.global::<Self>().table.clone();
        let settings = lsp_settings(cx);

        // 持锁只做拷贝；下面的命令解析会跑子进程 / SSH 探测，不能持锁。
        let entries = {
            let guard = lock(&table);
            guard.snapshot_entries()
        };

        let mut out: Vec<ServerSnapshot> = entries
            .into_iter()
            .map(|(key, state, client)| {
                // 名字要**绕开全局开关**：进程已经起在那里（多半是菜单 Start
                // 起的），而默认关闭会让开关把命令判成 `None`，菜单里那一行就
                // 只剩语言名——用户看不出这是哪个进程。
                // 同样只读缓存（`Cached`）：这个函数在点开菜单时调用，远端
                // 探测不能在这儿阻塞。启动路径自己探过，所以跑着的服务器
                // 一定有确定答案。
                let command = crate::editor::lsp::registry::server_for_language_cached(
                    &key.language,
                    Some(&settings),
                    key.ssh_config.as_ref(),
                    true,
                )
                .map(|c| c.command)
                .unwrap_or_default();
                let client = client.as_ref();
                ServerSnapshot {
                    pid: client.and_then(|c| c.connection_pid()),
                    version: client.and_then(|c| {
                        c.capabilities()
                            .server_info
                            .as_ref()
                            .and_then(|i| i.version.clone())
                    }),
                    key,
                    command,
                    state,
                }
            })
            .collect();
        // 同一 key 可能同时出现在 ready 和 stopped（停止后未被摘干净）：
        // 按 key 去重，保留先出现的（优先级即上面 entries 的组装顺序）。
        let mut seen = std::collections::HashSet::new();
        out.retain(|s| seen.insert(s.key.clone()));
        out.sort_by(|a, b| {
            state_rank(a.state)
                .cmp(&state_rank(b.state))
                .then_with(|| a.key.language.cmp(&b.key.language))
                .then_with(|| a.key.root.cmp(&b.key.root))
        });
        out
    }

    /// 按 key 停服务器。菜单里操作的是 key（不依赖当前打开哪个文件）。
    ///
    /// **不**回收日志桶：重启（先停后起）也走这里，而重启正是为了看报文
    /// 排障，把桶一起删掉就没了证据。只有用户显式「Stop」才回收桶
    /// （见 [`Self::stop_server_for_key_and_purge_logs`]）。
    pub fn stop_server_for_key(cx: &App, key: &ServerKey) -> bool {
        let client = lock(&cx.global::<Self>().table).stop(key);
        if let Some(client) = client {
            log::info!(
                "lsp: stopped `{}` for {:?} (user request)",
                key.language,
                key.root
            );
            client.shutdown();
            true
        } else {
            log::debug!(
                "lsp: no running `{}` server for {:?}, marking stopped",
                key.language,
                key.root
            );
            false
        }
    }

    /// 按 key 停服务器并回收日志桶（菜单里用户显式「Stop」用）。
    ///
    /// 桶数无界（键 = 会话中启动过的每个 (项目根, 语言)），停止的服务器其桶
    /// 会永久驻留，见 `log::remove_server`。启动失败的桶**不**回收——那是
    /// 用户排障「服务器为什么没起来」的唯一证据。
    pub fn stop_server_for_key_and_purge_logs(cx: &App, key: &ServerKey) -> bool {
        let stopped = Self::stop_server_for_key(cx, key);
        crate::editor::lsp::log::remove_server(key);
        stopped
    }

    /// 按 key 解除停止/失败标记。
    pub fn resume_server_for_key(cx: &App, key: &ServerKey) {
        lock(&cx.global::<Self>().table).allow_start(key);
    }

    /// 停掉全部服务器（用户显式操作：菜单/设置里「停止全部」）。
    ///
    /// 返回停掉的进程数——「停止全部」在没有任何服务器跑着时是个空操作，
    /// 调用方拿这个数字决定要不要弹提示。
    ///
    /// 日志桶一并回收：这是用户主动清场的批量操作，不打算再留着这些报文。
    /// （单键的 `stop_server_for_key` 不回收，重启要走它。）
    pub fn stop_all(cx: &mut App) -> usize {
        // 状态机的批量停止在 crate 里；这里只补「回收日志桶 + 打点」。
        let keys = lock(&cx.global::<Self>().table).stop_all();
        for key in &keys {
            crate::editor::lsp::log::remove_server(key);
        }
        let stopped = keys.len();
        log::info!("lsp: stopped all servers ({stopped}) (user request)");
        stopped
    }

    /// 关闭全部服务器进程（应用退出或设置里全局禁用时）。
    ///
    /// 与 [`Self::stop_all`] 的区别：这是**应用生命周期**的收尾，不写
    /// `stopped` 标记（进程都要没了，标记没有意义）。
    pub fn shutdown_all(cx: &mut App) {
        lock(&cx.global::<Self>().table).shutdown_all();
    }
}

/// 菜单里的排序权重：用户关心的排在前面。
///
/// 跑着的服务器是菜单的主要内容；已停止的排最后面——它们只是"可以再启动"
/// 的记录，不该占据最显眼的位置。
fn state_rank(state: ServerState) -> u8 {
    match state {
        ServerState::Running => 0,
        ServerState::Starting => 1,
        ServerState::Failed => 2,
        ServerState::Stopped => 3,
    }
}

/// 取锁。
///
/// `parking_lot` 的锁不带毒化语义——持锁线程 panic 时数据可能处于半更新
/// 状态，但锁本身仍可用。这里不做额外处理：表内只有「服务器句柄」这类
/// 可丢弃的状态，最坏情况是重试一次启动，而不是崩溃。
fn lock(table: &Arc<parking_lot::Mutex<ServerTable>>) -> parking_lot::MutexGuard<'_, ServerTable> {
    table.lock()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("deepterm-lsp-test-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn root_is_nearest_marker_directory() {
        let base = tmp_dir("root-marker");
        let nested = base.join("src").join("deep").join("inner");
        std::fs::create_dir_all(&nested).unwrap();
        // 标记放在中间层：应从文件向上找到它，而不是 base。
        std::fs::write(base.join("src").join("Cargo.toml"), "").unwrap();

        let file = nested.join("main.rs");
        std::fs::write(&file, "fn main() {}").unwrap();
        assert_eq!(project_root(&file), base.join("src"));
    }

    #[test]
    fn root_prefers_closest_ancestor() {
        let base = tmp_dir("root-closest");
        let inner = base.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir_all(base.join(".git")).unwrap();
        std::fs::write(base.join(".git").join("HEAD"), "ref: refs/heads/main").unwrap();
        std::fs::write(inner.join("package.json"), "{}").unwrap();

        let file = inner.join("index.js");
        std::fs::write(&file, "").unwrap();
        // inner 的 package.json 比 base 的 .git 更近。
        assert_eq!(project_root(&file), inner);
    }

    #[test]
    fn root_falls_back_to_file_directory() {
        // 无标记：回退到文件所在目录，让游离文件仍有 LSP。
        let dir = tmp_dir("root-fallback");
        let file = dir.join("notes.txt");
        std::fs::write(&file, "hi").unwrap();
        assert_eq!(project_root(&file), dir);
    }

    #[test]
    fn root_of_marked_directory_returns_itself() {
        let dir = tmp_dir("root-dir");
        std::fs::write(dir.join("go.mod"), "module x").unwrap();
        assert_eq!(project_root(&dir), dir);
    }

    #[test]
    fn root_never_panics_on_filesystem_root() {
        let _ = project_root(Path::new("/"));
    }

    /// 兜底口径：文件路径与目录路径给出一致的结果。
    ///
    /// 各处（本地探测、远端探测、`root_for` 的两个分支）共用这一个
    /// 函数，口径漂移的后果是「编辑器算的根」与「服务器表里的键」对不上——
    /// 表现为起了一个服务器却连不上已打开的标签。
    #[test]
    fn fallback_root_treats_files_and_directories_alike() {
        let dir = tmp_dir("fallback-root");
        let file = dir.join("src").join("main.rs");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(&file, "fn main() {}").unwrap();

        assert_eq!(fallback_root(&file), dir.join("src"));
        // 传目录时返回它自己，而不是它的父目录。
        assert_eq!(fallback_root(&dir.join("src")), dir.join("src"));
        // 根目录不会 panic。
        let _ = fallback_root(Path::new("/"));
    }

    /// 远端探测在连不上主机时必须**降级**而不是 panic。
    ///
    /// 这里传一个必然连不上的地址：会话建立失败时探测脚本压根跑不起来，
    /// 函数按「找不到标记」落回兜底目录。若改成 `?` 或 `unwrap`，一次网络
    /// 抖动就会让打开远程文件直接报错。
    ///
    /// 顺带钉住另一条：这类失败**不能进缓存**——否则一次抖动就把这台主机
    /// 永久判成「没有项目根」，主机恢复之后也再也探不回来。
    #[test]
    fn remote_root_degrades_when_host_is_unreachable() {
        let config = ssh::SshConnectionConfig::new("127.0.0.1", "nobody", ssh::AuthMethod::Agent)
            .with_port(1); // 保留端口之外无人监听
        assert_eq!(
            remote_project_root(&config, "/some/remote/project/src/lib.rs"),
            PathBuf::from("/some/remote/project/src"),
            "探测不到时必须退回文件所在目录，与本地口径一致"
        );
    }

    /// 「挂起等根」必须有尽头，且这个尽头要能自己收回。
    ///
    /// `Editor::start_lsp_for_tab` 在项目根未知时把标签挂起、把探测丢给后台，
    /// 探完再重走接标签。整套做法押在两条不变量上，这里一条一个断言：
    ///
    /// 1. **问到了答案就结束挂起**——包括「问不到主机」这种没有答案的问法。
    ///    否则主机不可达时每个远程标签都陷入 挂起 → 后台超时 → 再挂起，
    ///    界面永远停在接不上 LSP 的那一态。
    /// 2. **尽头不是永久判决**——失败只买一段 [`ROOT_PROBE_RETRY`] 的静默，
    ///    过了就得重新变成「不知道」。反过来（把失败当事实缓存）会让主机
    ///    恢复之后这个项目永远探不回真正的根，`ServerKey.root` 停在兜底目录，
    ///    于是「起了服务器却接不上标签」重现。
    ///
    /// 不测真机：`127.0.0.1:1` 无人监听，会话建立必然失败，走的正是第 1 条
    /// 那条降级分支。第 2 条靠把记录的时刻拨旧来触发，不睡 30 秒。
    #[test]
    fn deferred_attach_ends_even_when_the_probe_fails() {
        let config = ssh::SshConnectionConfig::new("127.0.0.1", "nobody", ssh::AuthMethod::Agent)
            .with_port(1);
        // 独占一个目录：缓存键含「主机:端口|起始目录」，别的用例（同端口同
        // 主机但不同目录）才不会被这里的拨表影响。
        let path = "/some/remote/deferred/src/main.rs";
        let fallback = PathBuf::from("/some/remote/deferred/src");

        assert!(
            !remote_root_is_known(&config, path),
            "没问过就是不知道——调用方据此才该走后台"
        );

        assert_eq!(remote_project_root(&config, path), fallback);

        assert!(
            remote_root_is_known(&config, path),
            "问过（哪怕没问到）就必须给挂起的标签一个尽头"
        );
        let key = root_cache_key(&config, &fallback);
        assert!(
            root_probe_failures_lock().contains_key(&key),
            "记下的是时刻，重试间隔才有得算"
        );
        // 静默期内答复必须是「知道」：UI 线程因此一趟网络都不撞。
        let started = std::time::Instant::now();
        assert_eq!(remote_project_root(&config, path), fallback);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "已知（含静默期内的失败）的根不该再联网: {:?}",
            started.elapsed()
        );

        // 把记录的时刻拨到静默期之外。
        root_probe_failures_lock().insert(
            key.clone(),
            std::time::Instant::now() - ROOT_PROBE_RETRY - std::time::Duration::from_secs(1),
        );
        assert!(
            !remote_root_is_known(&config, path),
            "静默期过后要允许再探一次，主机恢复才探得回真根"
        );
    }

    #[test]
    fn table_finish_marks_failure_and_wakes_waiters() {
        let table = Arc::new(parking_lot::Mutex::new(ServerTable::default()));
        let key = ServerKey {
            root: PathBuf::from("/tmp/x"),
            language: "rust".into(),
            ssh_config: None,
        };
        let (tx, rx) = async_channel::bounded(1);
        table.lock().starting.insert(key.clone(), vec![tx]);

        table.lock().finish(key.clone(), None);

        assert!(rx.try_recv().unwrap().is_none());
        assert!(table.lock().failed.contains(&key));
        assert!(table.lock().starting.is_empty());
    }

    #[test]
    fn table_get_filters_out_dead_clients() {
        // `is_closed` 在连接未真正建立时也为 false，这里只验证
        // 「表里没有 → None」这一分支，避免构造真实进程。
        let table = ServerTable::default();
        let key = ServerKey {
            root: PathBuf::from("/tmp/y"),
            language: "go".into(),
            ssh_config: None,
        };
        assert!(table.get(&key).is_none());
    }

    #[test]
    fn stop_marks_key_stopped() {
        let mut table = ServerTable::default();
        let key = ServerKey {
            root: PathBuf::from("/tmp/stop-a"),
            language: "rust".into(),
            ssh_config: None,
        };
        // 没在跑也返回 None，但标记必须写下去——否则「停止」之后
        // 一次标签切换就把服务器悄悄拉起来了。
        assert!(table.stop(&key).is_none());
        assert!(table.is_stopped(&key));
    }

    #[test]
    fn allow_start_clears_both_stopped_and_failed() {
        let mut table = ServerTable::default();
        let key = ServerKey {
            root: PathBuf::from("/tmp/stop-b"),
            language: "rust".into(),
            ssh_config: None,
        };
        table.stop(&key);
        table.failed.insert(key.clone());

        table.allow_start(&key);

        assert!(!table.is_stopped(&key));
        assert!(!table.failed.contains(&key));
    }

    /// 回归：启动握手是异步的，用户在等待期间按「停止」。
    ///
    /// 旧实现里 `finish` 无条件写 `ready`，这个迟到的进程会回到表里被复用
    /// ——停止等于没按。现在 `stopped` 必须优先于启动结果。
    #[test]
    fn late_start_after_user_stop_is_discarded() {
        let mut table = ServerTable::default();
        let key = ServerKey {
            root: PathBuf::from("/tmp/stop-c"),
            language: "rust".into(),
            ssh_config: None,
        };
        assert!(
            table.accepts_start(&key),
            "启动前没有 stopped 标记，理应接受"
        );

        // 用户按下停止。
        table.stop(&key);

        assert!(
            !table.accepts_start(&key),
            "握手期间按了停止，迟到的启动结果必须被丢弃"
        );
    }
}
