//! 项目根探测 + 服务器实例管理。
//!
//! `LspManager` 是 gpui 全局（`Global`），按「项目根 + 语言」复用服务器
//! 进程：同一项目里开十个 Rust 文件只启动一个 rust-analyzer。
//!
//! 服务器进程是有状态的（它持有自己那一份文档文本），所以复用不是优化
//! 而是正确性要求——两个进程各持一份会导致诊断与补全对不上。
//!
//! **为什么状态放在 `Arc<Mutex<..>>` 而不是 gpui 全局里**：gpui 的 `App`
//! 不是 `Send`，后台启动任务（spawn + initialize 握手）无法访问它。所以
//! 真正的服务器表放在一个 `Send + Sync` 的共享结构里，`LspManager` 只是
//! 它的 gpui 门面。这与 Zed 把 `LspStore` 做成 entity、内部状态分开存放
//! 是同一个约束下的同一解法。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::client::LspClient;

/// 项目根的标记文件：命中任一个即认定该目录为根。
const ROOT_MARKERS: &[&str] = &[
    ".git",
    "Cargo.toml",
    "package.json",
    "go.mod",
    "pyproject.toml",
    "setup.py",
    "pom.xml",
    "build.gradle",
    "CMakeLists.txt",
    "Makefile",
    "tsconfig.json",
    "jsconfig.json",
    "composer.json",
    "Gemfile",
    "deno.json",
    "build.zig",
    "flake.nix",
];

/// 项目根探测的最大向上深度。
///
/// 本地探测靠 `parent()` 自然收敛到 `/`，不需要这个上限；远端探测是
/// 一条在远端跑的 `while` 循环（见 [`remote_project_root`]），没有上限的话
/// 一个深层路径要向上问几十层——每层十几个 `test`。
const MAX_ROOT_DEPTH: usize = 12;

/// 探测失败时的根：文件所在目录。
///
/// 抽出来是因为**多个地方**要用同一个口径（本地 `project_root` 的兜底、
/// `remote_project_root` 的兜底、`root_for` 的兜底、编辑器
/// 菜单算 key 的兜底）——口径漂移会让「编辑器算的根」与「服务器表里的键」
/// 对不上，表现为启动了一个服务器却连不上已打开的标签。
pub fn fallback_root(path: &Path) -> PathBuf {
    if path.is_dir() {
        return path.to_path_buf();
    }
    path.parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| path.to_path_buf())
}

/// 向上探测项目根。
///
/// 从 `path` 所在目录开始逐级向上，返回第一个含标记文件的目录。
/// 找不到标记时回退到**文件所在目录**——这样单个游离文件仍有 LSP
/// （服务器以该文件所在目录为根，能工作但不跨文件），而不是完全没有。
pub fn project_root(path: &Path) -> PathBuf {
    let dir = fallback_root(path);

    let mut current = dir.clone();
    loop {
        for marker in ROOT_MARKERS {
            if current.join(marker).exists() {
                return current.clone();
            }
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => break,
        }
    }
    dir
}

/// 在**远端主机上**探测项目根（同步，一次远端命令）。
///
/// 与 [`project_root`] 同样的标记规则，只是存在性判断走远端。网络失败或
/// 拿不到会话时按「找不到标记」处理，最终落回 [`fallback_root`]——这里不
/// 猜更深的目录：猜错根会让两个不同项目共用一台服务器，比退回「文件所在
/// 目录」更糟。因此本函数**总有**结果，口径与本地 `project_root` 一致。
///
/// # 为什么一条命令走完，而不是逐级 SFTP stat
///
/// 逐级探测是 `深度 × 标记数` 次往返（本仓库 17 个标记 × 12 层 ≈ 200 次），
/// 而这个函数在 UI 路径上被调用（算 `ServerKey.root`：开标签、点开菜单、
/// `tabs_for_server_key` 每标签一次）。实测一次 LAN 往返 ~1ms 时那是
/// 0.2s 的卡顿，主机稍慢或跨 WAN 就是几秒的界面冻结，而且**每次**都冻。
/// 改成一条 `while` 脚本后固定一次往返，代价是远端要 fork 几个 `dirname`。
///
/// # 结果按 (主机, 起始目录) 缓存
///
/// 同一项目里开 10 个标签原本要探 10 遍（`tabs_for_server_key` 对每个标签
/// 都算一次根）。会话期内缓存，理由与候选链的探测缓存相同：项目根在一次
/// 编辑会话里不会变，而口径必须稳定——根算不一致会让菜单操作落到一个
/// 不存在的进程上。
/// **探测失败不缓存根**：那是问话失败，不是「这里没有标记」的事实，缓存下来
/// 会把第一次赶上连接未就绪的主机永久判成无根项目（同 registry 的策略）。
/// 但要记下「问过且没问到」（`root_probe_failures_lock`）——调用方靠它区分
/// 「还没问」与「问不到」，见 [`remote_root_is_known`]。
pub fn remote_project_root(config: &ssh::SshConnectionConfig, path: &str) -> PathBuf {
    let dir = fallback_root(std::path::Path::new(path));
    let key = root_cache_key(config, &dir);
    if let Some(hit) = root_cache_lock().get(&key).cloned() {
        return hit;
    }
    // 刚问过且没问到：退回兜底根，不再撞第二次超时。间隔过后自然重试。
    if root_probe_failures_lock()
        .get(&key)
        .is_some_and(|at| at.elapsed() < ROOT_PROBE_RETRY)
    {
        return dir;
    }

    // 同一目录只允许一次探测在飞。后来者在这里等：前一个探测无论成功
    // （写根）还是失败（写时间戳）都会留下结论，下面复查一遍就能直接返回，
    // 不必再打一趟 SSH。等待发生在后台线程（调用方都已改成后台探测）。
    let probe_lock = root_probe_lock(&key);
    let _probing = probe_lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hit) = root_cache_lock().get(&key).cloned() {
        return hit;
    }
    if root_probe_failures_lock()
        .get(&key)
        .is_some_and(|at| at.elapsed() < ROOT_PROBE_RETRY)
    {
        return dir;
    }

    let probed = ssh::sftp_fs::with_cached_session(config, |session| {
        session.execute_command_bytes(&root_probe_script(&dir), 15)
    });
    match probed {
        // 脚本正常跑完并打印了一个目录：那就是根。
        Ok(raw) if raw.success() => {
            match ssh::lsp_channel::first_path_line(&raw.stdout) {
                Some(found) => {
                    let root = PathBuf::from(found);
                    root_cache_lock().insert(key, root.clone());
                    root
                }
                // 跑成了却没输出：与退出码 1 同义（没有标记），走兜底并缓存。
                None => {
                    root_cache_lock().insert(key.clone(), dir.clone());
                    dir
                }
            }
        }
        // 退出码 1：脚本走到头没找到标记。确定性结论——缓存兜底根，
        // 免得每标签每次菜单都重问一遍。
        Ok(_) => {
            root_cache_lock().insert(key.clone(), dir.clone());
            dir
        }
        // 问不到（连不上 / 超时 / shell 缺失）：如实兜底，但**不落缓存**。
        Err(err) => {
            log::debug!("lsp(remote): project root probe failed for {dir:?}: {err}");
            // 记下「问过但没问到」的时刻：否则每次为该目录接标签都要再撞一遍
            // 15s 超时，而 `remote_root_is_known` 会一直回答「不知道」，把接标签
            // 的路径拖成无限期的后台重试。
            root_probe_failures_lock().insert(key, std::time::Instant::now());
            dir
        }
    }
}

/// 这个远端文件的项目根**现在**能不能不联网算出来。
///
/// 为 `false` 时调用方别在 UI 线程上调 [`remote_project_root`]——那是一次最多
/// 15s 的同步往返（主机卡住时就是 15s 的界面冻结）。正确做法是把探测丢到后台，
/// 探完再接这个标签。
///
/// 「最近问过但没问到」的目录也算知道：兜底根就是当下的答案，重试由
/// [`ROOT_PROBE_RETRY`] 间隔管着，不该让调用方为此再等一趟往返。
pub fn remote_root_is_known(config: &ssh::SshConnectionConfig, path: &str) -> bool {
    let dir = fallback_root(std::path::Path::new(path));
    let key = root_cache_key(config, &dir);
    if root_cache_lock().contains_key(&key) {
        return true;
    }
    root_probe_failures_lock()
        .get(&key)
        .is_some_and(|at| at.elapsed() < ROOT_PROBE_RETRY)
}

/// 探测失败后的重试间隔：与候选链探测同一个口径。
///
/// 「问不到」既不是事实（这台机器可能装有标记），也不能每次都当作第一次问——
/// 主机不可达时每个标签、每次菜单点击都会撞一次 15s 超时。记一次时间戳，
/// 间隔内直接返回兜底根，间隔外允许重试。
pub const ROOT_PROBE_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

/// 项目根**探测失败**的时间戳（键同 [`root_cache_key`]）。
///
/// 与缓存根互斥：这里记的是「问过但没问到」，所以既不当作答案缓存，
/// 也不让调用方以为还得再问一次。理由见 [`remote_project_root`]。
pub fn root_probe_failures_lock()
-> std::sync::MutexGuard<'static, HashMap<String, std::time::Instant>> {
    use std::sync::{Mutex, OnceLock};
    static FAILURES: OnceLock<Mutex<HashMap<String, std::time::Instant>>> = OnceLock::new();
    FAILURES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// 项目根缓存键：主机维度 + 起始目录。
///
/// 主机维度用 `username@host:port`，与 [`crate::registry`] 的候选探测
/// 缓存同一个口径：两台机器的同名目录是两个不同的根。
pub fn root_cache_key(config: &ssh::SshConnectionConfig, dir: &Path) -> String {
    format!("{}|{}", config.connection_string(), dir.display())
}

/// 正在探测中的根（按 `root_cache_key` 串行化）。
///
/// 同一目录下的 N 个标签会各自发起探测（`pending_root_attach` 只按 tab id
/// 去重，同一目录的不同文件仍是不同 tab），而每次探测都是一次 SSH 往返。
/// 让后来者在同一把锁上等：前一个探完把结果（根或失败时间戳）写进缓存，
/// 后来者拿到锁后走「复查缓存」直接返回，不再多打一趟。
///
/// 表里只存 `Weak`：最后一个持有者释放后条目就是死引用，下次插入时清掉。
/// 常态下这张表是空的，不会随目录数增长。
fn root_probe_locks()
-> &'static std::sync::Mutex<HashMap<String, std::sync::Weak<std::sync::Mutex<()>>>> {
    use std::sync::{Mutex, OnceLock, Weak};
    static LOCKS: OnceLock<Mutex<HashMap<String, Weak<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 取某个目录的探测锁（没有就建一个）。
fn root_probe_lock(key: &str) -> Arc<std::sync::Mutex<()>> {
    let mut locks = root_probe_locks().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = locks.get(key).and_then(std::sync::Weak::upgrade) {
        return existing;
    }
    // 顺手回收死引用，表的大小跟着「同时探测的目录数」走。
    locks.retain(|_, weak| weak.strong_count() > 0);
    let lock = Arc::new(std::sync::Mutex::new(()));
    locks.insert(key.to_string(), Arc::downgrade(&lock));
    lock
}

fn root_cache_lock() -> std::sync::MutexGuard<'static, HashMap<String, PathBuf>> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
    CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// 远端项目根探测脚本（POSIX sh，不依赖 bash）。
///
/// 从起始目录逐级向上，打印第一个含任一标记的目录并以 0 退出；走到根或
/// 超过 [`MAX_ROOT_DEPTH`] 仍以 1 退出——「找过且没有」与「跑不起来」由此
/// 区分开（后者由传输层报错，压根到不了这个退出码）。
fn root_probe_script(dir: &Path) -> String {
    let markers = ROOT_MARKERS
        .iter()
        .map(|m| support::shell::shell_quote_single(m))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r#"d={start}
i=0
while : ; do
  for m in {markers}; do
    if [ -e "$d/$m" ]; then printf '%s\n' "$d"; exit 0; fi
  done
  p=$(dirname "$d")
  [ "$p" = "$d" ] && exit 1
  d="$p"
  i=$((i + 1))
  [ "$i" -gt {depth} ] && exit 1
done"#,
        start = support::shell::shell_quote_single(&dir.to_string_lossy()),
        markers = markers,
        depth = MAX_ROOT_DEPTH,
    )
}

/// 按文件归属算项目根：远端在那台主机上探测，本地走本地探测。
///
/// 唯一的口径来源。编辑器（菜单快照、标签归属）与 `LspManager`
/// （`key_for_file`）都从这里算，三处若各写各的回退，
/// 「编辑器算的根」与「服务器表里的键」会错开——远端一侧尤其危险，
/// 用本地 `project_root` 回退是在**本地磁盘**上找一个远端路径。
pub fn root_for(path: &Path, ssh_config: Option<&ssh::SshConnectionConfig>) -> PathBuf {
    match ssh_config {
        Some(config) => remote_project_root(config, &path.to_string_lossy()),
        None => project_root(path),
    }
}

/// 服务器实例的键：项目根 + 语言 + （可选的）远端主机。
///
/// `ssh_config` 是 `None` 时表示本地。加上这一维是因为**同一路径在不同
/// 主机上是两个不同的服务器**：两台机器都有 `/home/user/project`，
/// 路径字符串完全相同，但跑的是两个 rust-analyzer 进程、持有两份文档。
/// 只用 `root + language` 做键会让它们互相顶掉（表现为「连了 B 机之后
/// A 机的诊断没了」）。
///
/// `os` 等字段**不参与**键的比较，见 [`host_identity`]。
#[derive(Debug, Clone)]
pub struct ServerKey {
    pub root: PathBuf,
    pub language: String,
    pub ssh_config: Option<ssh::SshConnectionConfig>,
}

/// 服务器进程「跑在哪台机器的哪个账号上」。
///
/// 只取 host + port + username。不用 `SshConnectionConfig` 的整体相等性，
/// 因为它把 `os` 也算进去，而 `os` 是**连上之后探测再写回**的
/// （`workspace.rs` 里 `conn.os = Some(os_id)`）。于是同一个进程空间会有
/// 「探测前」与「探测后」两个键：`HashMap` 找不到已在跑的服务器 → 再起一个，
/// 两个 rust-analyzer 各持一份文档，诊断互相打脸；按 key 匹配已打开标签的
/// 归属（菜单 Start 后接回标签）也会一起失效。
///
/// 昵称、超时、端口转发同理：它们改变**怎么连**，不改变**连到谁**。
/// 认证方式也不算身份——同一主机换一种认证重连，服务器该复用而不是再起一个。
///
/// 标签归属判断（`Editor::tabs_for_server_key`）共用这一份口径：那里若改回
/// 整份配置比较，键这边合了、那边不合，菜单 Start 仍然接不回标签。
pub fn host_identity(cfg: Option<&ssh::SshConnectionConfig>) -> Option<(&String, u16, &String)> {
    cfg.map(|c| (&c.host, c.port, &c.username))
}

impl PartialEq for ServerKey {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
            && self.language == other.language
            && host_identity(self.ssh_config.as_ref()) == host_identity(other.ssh_config.as_ref())
    }
}

impl Eq for ServerKey {}

/// 口径必须与上面那份 `PartialEq` **逐项一致**，否则违反
/// `a == b ⇒ hash(a) == hash(b)`，`HashMap` 会把相等的键分到两个桶里——
/// 表现正是「表里明明有，查不到」。
impl std::hash::Hash for ServerKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.root.hash(state);
        self.language.hash(state);
        host_identity(self.ssh_config.as_ref()).hash(state);
    }
}

/// 一个服务器进程的运行状态。
///
/// 状态栏和控制菜单共用这一份枚举：菜单里的圆点颜色、可用操作都从它推。
/// 对照 Zed 的 `BinaryStatus` / `ServerHealth` 两个维度，这里合成一个——
/// DeepTerm 一个 key 只有一个进程，没有 Zed 的"下载二进制"那几步。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerState {
    /// 进程活着，握手已完成。
    Running,
    /// 进程已 spawn，`initialize` 握手中。
    Starting,
    /// 用户主动停掉的。
    Stopped,
    /// 启动失败（二进制不存在、握手超时等）。
    Failed,
}

/// 一个服务器进程的快照，供 UI 列举（菜单 / 状态栏）。
///
/// 之所以拷贝成不依赖锁的结构：UI 渲染不能持着 `parking_lot` 的 guard，
/// 而 `Arc<LspClient>` 又只该被用来发请求，不该被 UI 攥着。
#[derive(Debug, Clone)]
pub struct ServerSnapshot {
    pub key: ServerKey,
    /// 最终生效的启动命令名（`rust-analyzer` / `gopls` …）。
    pub command: String,
    pub state: ServerState,
    /// 服务器自报的 pid（`true` 表示进程仍活着）。
    pub pid: Option<u32>,
    /// 服务器自报的版本，如 "1.98.0-nightly"。
    pub version: Option<String>,
}

impl ServerSnapshot {
    /// 是否在跑（菜单据此决定「启动」还是「停止」可用）。
    pub fn is_running(&self) -> bool {
        self.state == ServerState::Running
    }
}

/// 后台可见的服务器表。
///
/// 全部字段在 `Mutex` 下，`Send + Sync`，可被 `smol::spawn` 的任务直接访问。
#[derive(Default)]
pub struct ServerTable {
    /// 已就绪的服务器。
    pub ready: HashMap<ServerKey, Arc<LspClient>>,
    /// 启动失败的 key：不再重试。避免 `rust-analyzer` 不存在时，
    /// 每开一个 Rust 文件都白 spawn 一次进程。
    pub failed: HashSet<ServerKey>,
    /// 正在启动的 key → 等待结果的通知 channel。并发开同语言文件时
    /// 只 spawn 一次，其余排队。
    pub starting: HashMap<ServerKey, Vec<async_channel::Sender<Option<Arc<LspClient>>>>>,
    /// 被用户手动停掉的 key：`server_for_key` 直接返回 `None`。
    ///
    /// 对照 Zed：`LocalLspStore::stopped_language_servers` +
    /// `all_language_servers_stopped`。没有这张表的话，关掉服务器后
    /// 【换个标签再切回来】就会把它重新拉起来——用户的「停止」活不过一次
    /// 切换，等同于没这个功能。
    pub stopped: HashSet<ServerKey>,
}

impl ServerTable {
    /// 已就绪且进程存活的服务器。
    pub fn get(&self, key: &ServerKey) -> Option<Arc<LspClient>> {
        self.ready.get(key).filter(|c| !c.is_closed()).cloned()
    }

    /// 停掉一个已就绪的服务器，并把它标记为「用户已停止」。
    ///
    /// 返回被停掉的客户端（调用方负责发关闭握手）；本来就没在跑时返回
    /// `None`——这种情况下**仍然**要写 `stopped` 标记：用户按「停止」时
    /// 服务器可能正在握手（`starting` 里），不放标记会在他松手那一刻被
    /// 拉起。
    pub fn stop(&mut self, key: &ServerKey) -> Option<Arc<LspClient>> {
        self.stopped.insert(key.clone());
        self.starting.remove(key);
        self.ready.remove(key)
    }

    /// 是否被用户停掉。
    pub fn is_stopped(&self, key: &ServerKey) -> bool {
        self.stopped.contains(key)
    }

    /// 解除停止/失败标记，允许重新拉起。
    ///
    /// 「启动」「重启」「重启全部」都走这里。两条标记都要清：`failed`
    /// 是上次启动失败的疤痕，用户改了命令路径后本就不该再生效；
    /// `stopped` 则是本次要解开的。
    pub fn allow_start(&mut self, key: &ServerKey) {
        self.stopped.remove(key);
        self.failed.remove(key);
    }

    /// 启动完成：写入结果并唤醒全部等待者。
    ///
    /// **`stopped` 优先于结果**：启动是异步的，用户在握手期间按「停止」后
    /// 这里才收到结果。此时必须把这个「迟到」的进程丢掉，否则它会悄悄回到
    /// `ready` 里，下次打开文件直接被复用——停止白按。
    pub fn finish(&mut self, key: ServerKey, client: Option<Arc<LspClient>>) {
        if !self.accepts_start(&key) {
            log::info!(
                "lsp: discarding late-started `{language}` for {root:?} (stopped by user)",
                language = key.language,
                root = key.root,
            );
            self.starting.remove(&key);
            return;
        }
        let waiters = self.starting.remove(&key).unwrap_or_default();
        match client {
            Some(client) => {
                self.ready.insert(key, client.clone());
                for tx in waiters {
                    let _ = tx.try_send(Some(client.clone()));
                }
            }
            None => {
                self.failed.insert(key);
                for tx in waiters {
                    let _ = tx.try_send(None);
                }
            }
        }
    }

    /// 启动「问不到主机」时的收尾：唤醒等待者，但**不拉黑**。
    ///
    /// 与 `finish(key, None)` 的唯一区别就是不写 `failed`。理由见
    /// [`ssh::lsp_channel::RemoteUnreachable`]：SSH 抖动、认证临时失败、
    /// 探测超时都不是「这台机器上没有这个服务器」的事实，写成事实的话
    /// 一次网络抖动就永久拉黑这个项目的服务器——之后每次开文件都直接失败，
    /// 直到重启应用。
    pub fn finish_retryable(&mut self, key: ServerKey) {
        log::debug!(
            "lsp: {} for {:?} not reachable; not marking as failed",
            key.language,
            key.root
        );
        let waiters = self.starting.remove(&key).unwrap_or_default();
        for tx in waiters {
            let _ = tx.try_send(None);
        }
    }

    /// 这次启动的结果能不能落地。
    ///
    /// 抽成纯判定是为了可测：`finish` 要一个真实的 `LspClient` 才能在
    /// 单测里跑到那一步，而这个「停止」判错正是最贵的那种 bug（用户必须
    /// 重启应用才能把服务器停下来）。
    pub fn accepts_start(&self, key: &ServerKey) -> bool {
        !self.stopped.contains(key)
    }

    /// 停掉全部服务器（用户显式「停止全部」）。
    ///
    /// 返回真正停掉的进程数——调用方拿它决定要不要弹提示。
    /// **不**回收日志桶：那是门面层的事（它还要决定哪些桶值得留）。
    pub fn stop_all(&mut self) -> Vec<ServerKey> {
        let keys: Vec<ServerKey> = self.ready.keys().cloned().collect();
        for key in &keys {
            self.stop(key);
        }
        keys
    }

    /// 关闭全部服务器进程（应用退出或全局禁用时）。
    ///
    /// 与 [`Self::stop_all`] 的区别：这是**应用生命周期**的收尾，不写
    /// `stopped` 标记（进程都要没了，标记没有意义）。
    pub fn shutdown_all(&mut self) {
        for (_, client) in self.ready.drain() {
            client.shutdown();
        }
        self.starting.clear();
        self.stopped.clear();
    }

    /// 把表抄成 `(key, state, client)` 快照。
    ///
    /// **持锁只做拷贝**：候选链的「装没装」判定在缓存未命中时会跑
    /// `--version` 子进程或 SSH 探测，持锁做那些 I/O 会把并发的
    /// `get` / `stop` 全部堵住。
    pub fn snapshot_entries(&self) -> Vec<(ServerKey, ServerState, Option<Arc<LspClient>>)> {
        let mut entries = Vec::new();
        for (key, client) in &self.ready {
            // `ready` 里可能留着刚崩溃的进程（`get` 才清）。
            // 如实报成 Failed，别让用户点一个已经死了的「停止」。
            if client.is_closed() {
                entries.push((key.clone(), ServerState::Failed, None));
            } else {
                entries.push((key.clone(), ServerState::Running, Some(client.clone())));
            }
        }
        for key in self.starting.keys() {
            entries.push((key.clone(), ServerState::Starting, None));
        }
        for key in &self.stopped {
            entries.push((key.clone(), ServerState::Stopped, None));
        }
        for key in &self.failed {
            entries.push((key.clone(), ServerState::Failed, None));
        }
        entries
    }
}
