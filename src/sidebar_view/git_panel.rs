//! Git 源代码管理面板：对标 Winc / VSCode Source Control 视图。
//!
//! 布局（自上而下）：
//! 1. 顶部工具栏（视图切换、折叠/展开全部、审核全部、刷新、更多操作）
//! 2. Git 上下文栏（多仓库下拉选择器 + 始终可见的当前分支 + 上游 `↑N ↓M` 状态）
//! 3. 主体变更列表（`flex_1` 占满剩余空间，支持树形单子节点压缩视图与平铺视图，
//!    所有行统一 `24px` 高度；部分暂存文件同时出现在「已暂存的更改」与「更改」两组，
//!    分别显示对应侧的状态徽标、行数统计与操作按钮）
//! 4. 底部提交卡片（提交输入框 + 行内错误 + 修正复选框 + 紧凑提交分段按钮）

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnimationExt, App, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    IntoElement, MouseButton, ParentElement, PromptLevel, Render, Stateful, Styled, Subscription,
    Task, UniformListScrollHandle, Window, div, px, svg, uniform_list,
};

use crate::assets::Icon;
use crate::assets::file_icon_or_default;
use crate::components::input::{EditorInput, InputEvent, InputState};
use crate::components::macos_select::{MacosSelect, SelectPopupPosition};
use crate::components::menu::{PopupMenu, PopupMenuItem};
use crate::components::tooltip::Tooltip;
use crate::editor::git_repository::{
    BranchItem, CommitEntry, CommitFileEntry, ConflictSide, GitInProgressOp, GitRepository,
    StashEntry, WorktreeItem, discover_repositories,
};
use crate::editor::git_status::{
    BranchInfo, DiffStat, FileStatus, RepoStatusSnapshot, Section, StageStatus, StatusEntry,
};
use crate::file_manager::filesystem::FileSystem;
use crate::file_manager::watcher::{FsChangeEvent, WatcherContext};
use crate::ssh::SshConnectionConfig;
use crate::theme::ActiveTheme;

const LIST_ROW_HEIGHT: f32 = 26.0;
const HISTORY_ROW_HEIGHT: f32 = 44.0;
const STASH_ROW_HEIGHT: f32 = 44.0;
const WORKTREE_ROW_HEIGHT: f32 = 44.0;
const HISTORY_COMMIT_LIMIT: usize = 60;
/// 树形视图每级缩进宽度（px）。
const TREE_INDENT_PX: f32 = 12.0;

/// Git 面板子标签页（对标 Winc）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitPanelTab {
    Changes,
    History,
    Stash,
    Worktrees,
}

impl GitPanelTab {
    fn order(self) -> i32 {
        match self {
            Self::Changes => 0,
            Self::History => 1,
            Self::Stash => 2,
            Self::Worktrees => 3,
        }
    }
}

/// 参照 Winc 的分组/目录展开收起动画时长（160ms ease-out）。
const GIT_TREE_ANIMATION: Duration = Duration::from_millis(160);

/// 参照 Winc `TreeMotion`：Git 变更树分组/目录展开收起手风琴动画。
#[derive(Clone)]
struct GitTreeMotion {
    parent: usize,
    count: usize,
    expanding: bool,
    removed: Vec<GitListEntry>,
    started_at: std::time::Instant,
}

impl GitTreeMotion {
    fn done(&self) -> bool {
        self.started_at.elapsed() >= GIT_TREE_ANIMATION
    }

    fn reveal(&self) -> f32 {
        let t = (self.started_at.elapsed().as_secs_f32() / GIT_TREE_ANIMATION.as_secs_f32())
            .clamp(0.0, 1.0);
        let eased = 1.0 - (1.0 - t).powi(3);
        if self.expanding { eased } else { 1.0 - eased }
    }

    fn block(&self) -> (usize, usize) {
        (self.parent + 1, self.parent + 1 + self.count)
    }

    fn hidden(&self) -> f32 {
        (1.0 - self.reveal()) * self.count as f32 * LIST_ROW_HEIGHT
    }
}

/// 分支下拉组件选项映射。
#[derive(Clone, Debug, PartialEq, Eq)]
enum BranchSelectAction {
    Checkout { name: String, is_remote: bool },
    NewBranch,
}
/// 工作区下最多识别的仓库数（防御超大目录）。
const MAX_DISCOVERED_REPOS: usize = 32;
const REFRESH_DEBOUNCE_DELAY: Duration = Duration::from_millis(150);
/// Fallback poll for remote git status (now also watches .git/index directly,
/// so interval can be longer than file watcher but still catch missed events).
/// 远程 git status 需要一次完整的 SFTP/命令往返；文件系统 watcher 仍会在
/// 变更时立即触发刷新，因此把兜底轮询从 10s 放宽到 30s，降低后台负载。
const REMOTE_STATUS_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Git panel events
///
/// 体积：`SshConnectionConfig` 有 248 字节，直接内嵌会让这个枚举涨到 272 字节
/// ——每次 emit/克隆/`match` 都要搬这么多。`OpenFile` 里的字段装箱后枚举降到
/// 40 字节，与 [`crate::workspace::sidebar::SidebarEvent::PathRemoved`] 的
/// 处理方式保持一致（那边同样是 `Option<Box<SshConnectionConfig>>`）。
pub enum GitPanelEvent {
    /// Instant open: content loads asynchronously in DiffView.
    /// `staged` 为 true 时打开已暂存 diff（HEAD↔暂存区，只读）。
    OpenDiffLoading {
        path: String,
        repo: GitRepository,
        staged: bool,
    },
    /// 打开历史提交中单个文件的只读 diff（<hash>^ vs <hash>）。
    OpenCommitDiff {
        hash: String,
        short_hash: String,
        path: String,
        repo: GitRepository,
    },
    /// 打开「全部未提交更改」的合并审阅标签。
    OpenAllChanges { repo: GitRepository },
    /// 在文件树/编辑器中打开该文件（右键菜单“打开文件”）。
    OpenFile {
        path: std::path::PathBuf,
        ssh_config: Option<Box<SshConnectionConfig>>,
    },
    /// Emitted after `git add` succeeds; the HEAD → worktree diff must be recomputed.
    StageFile { path: String },
    /// Emitted after `git reset` succeeds; same effect as [`Self::StageFile`].
    UnstageFile { path: String },
    /// 放弃更改成功（含未跟踪文件删除）：编辑器行标记与 diff 页需刷新。
    DiscardFile { path: String },
    /// 提交成功：调用方弹成功提示并刷新 diff 页。
    CommitDone,
    /// 仓库结构级变化（stash push/pop、冲突解决、初始化等）：
    /// diff 页与编辑器行标记需整体刷新，但不弹通知（操作本身已有反馈）。
    RepoChanged,
    /// 暂存/取消暂存/放弃/提交失败：调用方弹错误提示。
    OperationFailed { message: String },
    /// 状态列表已刷新（含清空）：文件树据此着色变更文件。
    StatusChanged,
}

/// 树形视图中的目录节点（支持单子目录路径压缩，如 `src/sidebar_view`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitDirEntry {
    pub section: Section,
    /// 相对仓库根的完整目录路径（作为折叠键与批量操作前缀）。
    pub path: String,
    /// 当前节点展示名（压缩后可能含 `/`）。
    pub label: String,
    /// 视觉缩进层级（0 = 紧跟分组头之下）。
    pub depth: usize,
    /// 该目录下在此分组中的变更文件总数。
    pub file_count: usize,
}

/// A single entry in the git panel list (all variants render at `LIST_ROW_HEIGHT`)
#[derive(Clone, Debug)]
pub enum GitListEntry {
    Header(Section),
    Dir(GitDirEntry),
    File { entry: GitFileEntry, depth: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitFileEntry {
    pub path: String,
    pub status: FileStatus,
    pub section: Section,
}

impl GitFileEntry {
    /// 右侧单字母徽标（按所在分组区分：Staged 用暂存区字母，Changes 用工作区字母）。
    pub fn badge_letter(&self) -> char {
        self.status.badge_letter_for_section(self.section)
    }

    pub fn badge_color(&self, theme: &crate::theme::UiTheme) -> gpui::Hsla {
        match self.badge_letter() {
            'A' | 'U' => theme.status_added,
            'D' => theme.status_deleted,
            'M' => theme.status_modified,
            // C 冲突：冲突色；R 改名 / T 类型变更：沿用修改色（VSCode 同款）。
            'C' => theme.status_conflict,
            'R' | 'T' => theme.status_modified,
            _ => theme.text_subtle,
        }
    }

    /// 是否显示“暂存”按钮（仅在更改组且存在未暂存改动/未跟踪时；冲突文件不可暂存）。
    pub fn can_stage(&self) -> bool {
        self.section == Section::Changes
            && !self.status.is_conflicted()
            && self.status.has_unstaged_changes()
    }

    /// 是否显示“取消暂存”按钮（仅在已暂存组且存在已暂存改动时）。
    pub fn can_unstage(&self) -> bool {
        self.section == Section::Staged && self.status.has_staged_changes()
    }

    /// 是否允许行内“放弃更改”（仅在更改组且非冲突文件）。
    pub fn can_discard(&self) -> bool {
        self.section == Section::Changes && !self.status.is_conflicted()
    }

    /// 行内主操作：有未暂存改动则暂存，否则取消暂存。
    pub fn should_stage(&self) -> bool {
        self.can_stage()
    }

    /// 文件名与父目录（平铺模式下文件名左对齐，父目录右侧弱化展示）。
    pub fn file_name(&self) -> &str {
        match self.path.rsplit_once('/') {
            Some((_, name)) => name,
            None => &self.path,
        }
    }

    pub fn parent_dir(&self) -> Option<&str> {
        match self.path.rsplit_once('/') {
            Some((dir, _)) => Some(dir),
            None => None,
        }
    }
}

/// 悬停行稳定标识：按 `(Section, path)` 区分，避免部分暂存文件在两组同时高亮。
#[derive(Clone, Debug, PartialEq, Eq)]
enum HoveredRow {
    File(Section, String),
    Dir(Section, String),
}

/// 提交范围：全部（无已暂存时先暂存全部，即智能提交）或仅已暂存。
#[derive(Clone, Copy, PartialEq, Eq)]
enum CommitScope {
    Smart,
    StagedOnly,
}

/// 暂存区批量操作的目标。
#[derive(Clone, Copy, PartialEq, Eq)]
enum IndexOp {
    Stage,
    Unstage,
}

/// 发现到的一个仓库（根路径 + 展示名 + 句柄）。
#[derive(Clone)]
struct RepoEntry {
    root: String,
    label: String,
    repo: GitRepository,
}

/// 把 `GitStatus::entries`（每文件一条）展开为面板列表条目：
/// 部分暂存文件（`MM`/`AM` 等）会同时出现在 `Section::Staged` 和 `Section::Changes`。
fn expand_status_entries(entries: &[StatusEntry]) -> Vec<GitFileEntry> {
    let mut file_entries = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.status.is_conflicted() {
            file_entries.push(GitFileEntry {
                path: entry.path.clone(),
                status: entry.status,
                section: Section::Conflict,
            });
        } else {
            match entry.status.staging() {
                StageStatus::Staged => {
                    file_entries.push(GitFileEntry {
                        path: entry.path.clone(),
                        status: entry.status,
                        section: Section::Staged,
                    });
                }
                StageStatus::Unstaged => {
                    file_entries.push(GitFileEntry {
                        path: entry.path.clone(),
                        status: entry.status,
                        section: Section::Changes,
                    });
                }
                StageStatus::PartiallyStaged => {
                    file_entries.push(GitFileEntry {
                        path: entry.path.clone(),
                        status: entry.status,
                        section: Section::Staged,
                    });
                    file_entries.push(GitFileEntry {
                        path: entry.path.clone(),
                        status: entry.status,
                        section: Section::Changes,
                    });
                }
            }
        }
    }
    file_entries.sort_by(|a, b| {
        a.section
            .order()
            .cmp(&b.section.order())
            .then_with(|| a.path.cmp(&b.path))
    });
    file_entries
}

/// 树形视图内部临时节点。
#[derive(Default)]
struct ChangeTreeNode {
    dirs: BTreeMap<String, ChangeTreeNode>,
    files: Vec<GitFileEntry>,
}

impl ChangeTreeNode {
    fn insert(&mut self, parts: &[&str], entry: GitFileEntry) {
        if parts.len() <= 1 {
            self.files.push(entry);
            return;
        }
        self.dirs
            .entry(parts[0].to_string())
            .or_default()
            .insert(&parts[1..], entry);
    }

    fn file_count(&self) -> usize {
        self.files.len() + self.dirs.values().map(Self::file_count).sum::<usize>()
    }

    fn emit_entries(
        &self,
        section: Section,
        prefix: &str,
        depth: usize,
        collapsed_dirs: &HashSet<(Section, String)>,
        out: &mut Vec<GitListEntry>,
    ) {
        // 目录优先于文件，各自按字典序排列。
        for (name, child) in &self.dirs {
            let mut label = name.clone();
            let mut full_path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let mut cur = child;
            // 单子目录路径压缩（无直属文件且只有一个子目录时合并显示，如 `src/sidebar_view`）。
            while cur.files.is_empty() && cur.dirs.len() == 1 {
                let (next_name, next_node) = cur.dirs.iter().next().expect("dirs.len() == 1");
                label.push('/');
                label.push_str(next_name);
                full_path.push('/');
                full_path.push_str(next_name);
                cur = next_node;
            }
            let file_count = cur.file_count();
            out.push(GitListEntry::Dir(GitDirEntry {
                section,
                path: full_path.clone(),
                label,
                depth,
                file_count,
            }));
            if !collapsed_dirs.contains(&(section, full_path.clone())) {
                cur.emit_entries(section, &full_path, depth + 1, collapsed_dirs, out);
            }
        }
        let mut sorted_files = self.files.clone();
        sorted_files.sort_by(|a, b| a.file_name().cmp(b.file_name()));
        for entry in sorted_files {
            out.push(GitListEntry::File { entry, depth });
        }
    }
}

/// 为单个分组构建列表条目（树形或平铺）。
fn build_section_entries(
    section: Section,
    files: &[GitFileEntry],
    tree_mode: bool,
    collapsed_dirs: &HashSet<(Section, String)>,
) -> Vec<GitListEntry> {
    if !tree_mode {
        return files
            .iter()
            .cloned()
            .map(|entry| GitListEntry::File { entry, depth: 0 })
            .collect();
    }
    let mut root = ChangeTreeNode::default();
    for entry in files {
        let parts: Vec<&str> = entry.path.split('/').collect();
        root.insert(&parts, entry.clone());
    }
    let mut out = Vec::with_capacity(files.len());
    root.emit_entries(section, "", 0, collapsed_dirs, &mut out);
    out
}

/// 解析仓库相对路径到真实磁盘/远端绝对路径（多仓库时使用当前活动仓库根，而非 workspace 根）。
fn resolve_untracked_full_path(repo: &GitRepository, rel: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(repo.resolve_path(rel))
}

/// 由仓库根算出在面板选择器里的展示名：workspace 内用相对路径。
fn repo_label(workspace: Option<&std::path::Path>, root: &str) -> String {
    let root_trimmed = root.trim_end_matches(['/', '\\']);
    if let Some(workspace) = workspace {
        let ws = workspace.to_string_lossy();
        let ws = ws.trim_end_matches(['/', '\\']);
        if root_trimmed == ws {
            return workspace
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "当前目录".to_string());
        }
        if let Some(rel) = root_trimmed
            .strip_prefix(ws)
            .and_then(|rest| rest.strip_prefix(['/', '\\']))
            .filter(|rest| !rest.is_empty())
        {
            return rel.to_string();
        }
    }
    root_trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(root_trimmed)
        .to_string()
}

/// 判断路径是否位于指定目录前缀之下。
fn path_in_dir(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Git panel component
pub struct GitPanel {
    focus_handle: FocusHandle,
    workspace_path: Option<std::path::PathBuf>,
    is_local: bool,
    ssh_config: Option<SshConnectionConfig>,
    filesystem: Option<Arc<dyn FileSystem>>,
    repo: Option<GitRepository>,
    repo_error: Option<String>,
    entries: Vec<GitListEntry>,
    file_entries: Vec<GitFileEntry>,
    /// 已暂存改动行数统计（`git diff --cached --numstat`）。
    staged_diff_stats: HashMap<String, DiffStat>,
    /// 未暂存改动行数统计（`git diff --numstat`）。
    unstaged_diff_stats: HashMap<String, DiffStat>,
    /// 被 `.gitignore` 忽略的路径（相对仓库根，目录带尾部 `/`）。
    ///
    /// 文件树据此把对应行变淡。只在 `refresh` 时随 status 一起取回：status
    /// 与忽略规则都受 `.gitignore` / `.git/info/exclude` 影响，同一节奏刷新
    /// 才不会出现「文件已取消忽略、树里还是灰的」。
    ignored_paths: Arc<HashSet<String>>,
    scroll_handle: UniformListScrollHandle,
    loading: bool,
    /// 是否以树形视图展示变更文件（默认开启，可一键切换为平铺视图）。
    tree_mode: bool,
    /// hover 行稳定标识（按 `(Section, path)` 区分）。
    hovered_row: Option<HoveredRow>,
    /// 当前打开 diff 的文件（按 `(Section, path)` 区分，与文件树 `theme.selection` 对齐）。
    selected_key: Option<(Section, String)>,
    /// 已折叠的分组。
    collapsed: HashSet<Section>,
    /// 树形视图下已折叠的目录 `(Section, dir_path)`。
    collapsed_dirs: HashSet<(Section, String)>,
    /// 当前分支名（后台获取，上下文栏展示）。
    branch_name: Option<String>,
    /// ahead/behind 计数与上游名（`(领先, 落后, upstream)`，None = 尚未取回）。
    branch_status: Option<(u32, u32, Option<String>)>,
    /// 提交输入框（懒创建：需要 Window，只能在有窗口的回调中初始化）。
    commit_editor: Option<Entity<InputState>>,
    commit_subscription: Option<Subscription>,
    /// “修正”复选框状态。
    amend_checked: bool,
    committing: bool,
    initializing: bool,
    /// 最近一次 git 写操作的错误（行内展示 + 事件透出给通知）。
    op_error: Option<String>,
    /// 右键/下拉菜单（手动模式，与文件树一致：实体 + 位置 + 订阅）。
    context_menu: Option<Entity<PopupMenu>>,
    context_menu_position: Option<gpui::Point<gpui::Pixels>>,
    context_menu_subscription: Option<Subscription>,
    context_menu_window: Option<gpui::AnyWindowHandle>,
    watcher_subscription: Option<Subscription>,
    refresh_debounce_task: Option<Task<()>>,
    status_poll_task: Option<Task<()>>,
    refresh_pending: bool,
    workspace_generation: u64,
    /// Extra remote watches for `.git/index` and `.git/HEAD` to notice stage/commit quickly.
    remote_git_watched: Vec<std::path::PathBuf>,
    /// 当前工作区下发现的所有仓库（含嵌套仓库）。
    repos: Vec<RepoEntry>,
    /// 当前面板操作的仓库根；None 表示尚未就绪。
    active_root: Option<String>,
    /// 所有仓库的最新状态快照（文件树着色 / 选择器 / 汇总用）。
    repo_snapshots: Vec<RepoStatusSnapshot>,
    /// 切换当前仓库的代际：与 workspace_generation 一起丢弃过期的异步结果。
    repo_generation: u64,
    // ---- P1: 子标签、远端同步、分支、历史与贮藏 ----
    active_tab: GitPanelTab,
    syncing: bool,
    branches: Vec<BranchItem>,
    creating_branch: bool,
    new_branch_editor: Option<Entity<InputState>>,
    new_branch_subscription: Option<Subscription>,
    commits: Vec<CommitEntry>,
    history_loading: bool,
    history_scroll_handle: UniformListScrollHandle,
    selected_commit_hash: Option<String>,
    selected_commit_files: Vec<CommitFileEntry>,
    loading_commit_files: bool,
    stashes: Vec<StashEntry>,
    stash_scroll_handle: UniformListScrollHandle,
    hovered_stash: Option<String>,
    // ---- P2: 进行中操作状态与 Worktrees ----
    in_progress_op: Option<GitInProgressOp>,
    worktrees: Vec<WorktreeItem>,
    worktree_loading: bool,
    worktree_scroll_handle: UniformListScrollHandle,
    creating_worktree: bool,
    new_worktree_editor: Option<Entity<InputState>>,
    new_worktree_subscription: Option<Subscription>,
    hovered_worktree: Option<String>,
    // ---- 过渡动画与标准 MacosSelect 下拉组件 ----
    prev_tab: GitPanelTab,
    tab_anim_epoch: u32,
    tree_motion: Option<GitTreeMotion>,
    commit_drawer_epoch: u32,
    new_branch_epoch: u32,
    new_worktree_epoch: u32,
    repo_select: Option<Entity<MacosSelect>>,
    repo_select_roots: Vec<String>,
    repo_select_sig: (Option<String>, Vec<(String, String)>),
    branch_select: Option<Entity<MacosSelect>>,
    branch_select_actions: Vec<BranchSelectAction>,
    branch_select_sig: (Option<String>, Vec<(String, bool, bool)>),
}

impl GitPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            workspace_path: None,
            is_local: true,
            ssh_config: None,
            filesystem: None,
            repo: None,
            repo_error: None,
            entries: Vec::new(),
            file_entries: Vec::new(),
            staged_diff_stats: HashMap::new(),
            unstaged_diff_stats: HashMap::new(),
            ignored_paths: Arc::new(HashSet::new()),
            scroll_handle: UniformListScrollHandle::new(),
            loading: false,
            tree_mode: true,
            hovered_row: None,
            selected_key: None,
            collapsed: HashSet::new(),
            collapsed_dirs: HashSet::new(),
            branch_name: None,
            branch_status: None,
            commit_editor: None,
            commit_subscription: None,
            amend_checked: false,
            committing: false,
            initializing: false,
            op_error: None,
            context_menu: None,
            context_menu_position: None,
            context_menu_subscription: None,
            context_menu_window: None,
            watcher_subscription: None,
            refresh_debounce_task: None,
            status_poll_task: None,
            refresh_pending: false,
            workspace_generation: 0,
            remote_git_watched: Vec::new(),
            repos: Vec::new(),
            active_root: None,
            repo_snapshots: Vec::new(),
            repo_generation: 0,
            active_tab: GitPanelTab::Changes,
            syncing: false,
            branches: Vec::new(),
            creating_branch: false,
            new_branch_editor: None,
            new_branch_subscription: None,
            commits: Vec::new(),
            history_loading: false,
            history_scroll_handle: UniformListScrollHandle::new(),
            selected_commit_hash: None,
            selected_commit_files: Vec::new(),
            loading_commit_files: false,
            stashes: Vec::new(),
            stash_scroll_handle: UniformListScrollHandle::new(),
            hovered_stash: None,
            in_progress_op: None,
            worktrees: Vec::new(),
            worktree_loading: false,
            worktree_scroll_handle: UniformListScrollHandle::new(),
            creating_worktree: false,
            new_worktree_editor: None,
            new_worktree_subscription: None,
            hovered_worktree: None,
            prev_tab: GitPanelTab::Changes,
            tab_anim_epoch: 0,
            tree_motion: None,
            commit_drawer_epoch: 0,
            new_branch_epoch: 0,
            new_worktree_epoch: 0,
            repo_select: None,
            repo_select_roots: Vec::new(),
            repo_select_sig: (None, Vec::new()),
            branch_select: None,
            branch_select_actions: Vec::new(),
            branch_select_sig: (None, Vec::new()),
        }
    }

    /// 懒创建提交输入框（需要 Window；在 Tab 切换/占位点击等有窗口的回调中调用）。
    pub fn ensure_commit_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.commit_editor.clone() {
            let want = self.commit_placeholder();
            if editor.read(cx).placeholder.as_ref() != want.as_str() {
                cx.update_entity(&editor, |s, cx| {
                    s.set_placeholder(want, window, cx);
                });
            }
            return;
        }
        let placeholder = self.commit_placeholder();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .font_size(px(13.0))
                .auto_grow(2, 6)
                .placeholder(placeholder)
        });
        let sub = cx.subscribe(&input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => cx.notify(),
            // Ctrl/Cmd+Enter 提交（与 VSCode / Winc 一致）。
            InputEvent::PressEnter { secondary } if *secondary => {
                this.do_commit(CommitScope::Smart, cx);
            }
            _ => {}
        });
        self.commit_editor = Some(input);
        self.commit_subscription = Some(sub);
        cx.notify();
    }

    fn commit_message(&self, cx: &App) -> String {
        self.commit_editor
            .as_ref()
            .map(|e| e.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn commit_placeholder(&self) -> String {
        #[cfg(target_os = "macos")]
        {
            "提交信息（⌘↩）".to_string()
        }
        #[cfg(not(target_os = "macos"))]
        {
            "提交信息（Ctrl+Enter）".to_string()
        }
    }

    fn staged_count(&self) -> usize {
        self.file_entries
            .iter()
            .filter(|e| e.section == Section::Staged)
            .count()
    }

    /// 当前活动仓库的去重变更文件总数。
    fn unique_change_count(&self) -> usize {
        let mut seen = HashSet::with_capacity(self.file_entries.len());
        for entry in &self.file_entries {
            seen.insert(entry.path.as_str());
        }
        seen.len()
    }

    fn diff_stat_for_entry(&self, entry: &GitFileEntry) -> Option<DiffStat> {
        match entry.section {
            Section::Staged => self.staged_diff_stats.get(&entry.path).copied(),
            Section::Changes | Section::Conflict => {
                self.unstaged_diff_stats.get(&entry.path).copied()
            }
        }
    }

    /// Set the workspace path and refresh git status
    pub fn set_workspace_path(
        &mut self,
        path: std::path::PathBuf,
        is_local: bool,
        ssh_config: Option<SshConnectionConfig>,
        filesystem: Option<Arc<dyn FileSystem>>,
        cx: &mut Context<Self>,
    ) {
        // Skip if same path and backend
        if self.workspace_path.as_ref() == Some(&path)
            && self.is_local == is_local
            && self.ssh_config == ssh_config
        {
            return;
        }

        // Unwatch old path if exists
        if let Some(ref old_path) = self.workspace_path {
            self.watcher_subscription.take();
            self.refresh_debounce_task.take();
            self.status_poll_task.take();
            self.refresh_pending = false;
            if self.is_local {
                cx.unwatch_recursive_path(old_path);
            } else if let Some(ref old_fs) = self.filesystem {
                // unwatch 需要与当初 watch 同一台服务器的 fs 才能定位到引用计数
                cx.unwatch_remote_path(old_path, old_fs);
                for p in self.remote_git_watched.drain(..) {
                    cx.unwatch_remote_path(&p, old_fs);
                }
            }
        }

        self.workspace_path = Some(path.clone());
        self.is_local = is_local;
        self.ssh_config = ssh_config.clone();
        self.filesystem = filesystem.clone();
        self.refresh_debounce_task.take();
        self.status_poll_task.take();
        self.refresh_pending = false;
        self.repo = None;
        self.repo_error = None;
        self.entries.clear();
        self.file_entries.clear();
        self.staged_diff_stats.clear();
        self.unstaged_diff_stats.clear();
        self.branch_name = None;
        self.branch_status = None;
        self.selected_key = None;
        self.hovered_row = None;
        self.collapsed.clear();
        self.collapsed_dirs.clear();
        self.op_error = None;
        self.committing = false;
        self.amend_checked = false;
        self.repos.clear();
        self.active_root = None;
        self.repo_snapshots.clear();
        self.branches.clear();
        self.commits.clear();
        self.selected_commit_hash = None;
        self.selected_commit_files.clear();
        self.loading_commit_files = false;
        self.history_loading = false;
        self.stashes.clear();
        self.hovered_stash = None;
        self.creating_branch = false;
        self.syncing = false;
        self.repo_generation += 1;
        self.close_context_menu(cx);
        self.loading = true;
        cx.notify();

        // Watch the workspace directory recursively.
        // 注意：`.git/index` / `.git/HEAD` 不在这里 watch —— 此时尚不知
        // 是否为仓库；对非仓库目录提前 watch 会让轮询器每轮都在 SFTP 上
        // 报 `No such file`（日志刷屏 + 浪费往返）。确认是仓库后
        // （下方 find 完成回调）再按需 watch，离开时由上面的 unwatch 分支统一释放。
        if is_local {
            cx.watch_recursive_path(&path);
        } else if let Some(ref fs) = filesystem {
            cx.watch_remote_path(&path, fs.clone());
        }

        // Set up file watching for auto-refresh
        let weak = cx.entity().downgrade();
        self.watcher_subscription = if is_local {
            let watcher = cx.fs_watcher();
            Some(
                cx.subscribe(&watcher, move |_, _, event: &FsChangeEvent, cx| {
                    if is_git_noise_path(event) {
                        return;
                    }
                    let weak = weak.clone();
                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.schedule_refresh(cx);
                        });
                    });
                }),
            )
        } else {
            let watcher = cx.remote_fs_watcher();
            let ssh_config = ssh_config.clone();
            Some(
                cx.subscribe(&watcher, move |_, _, event: &FsChangeEvent, cx| {
                    if is_git_noise_path(event) {
                        return;
                    }
                    if !event.is_from_backend(ssh_config.as_ref()) {
                        return;
                    }
                    let weak = weak.clone();
                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.schedule_refresh(cx);
                        });
                    });
                }),
            )
        };

        self.workspace_generation += 1;
        let generation = self.workspace_generation;
        let weak = cx.entity().downgrade();

        // 远程仓库：文件事件不可靠（commit 只改 .git 内部，远程轮询看不到），
        // 用低频定时器兜底刷新状态。本地仓库依赖 inotify 事件即可，不轮询。
        if !is_local {
            let poll_weak = weak.clone();
            self.status_poll_task = Some(cx.spawn(async move |_, cx| {
                loop {
                    cx.background_executor()
                        .timer(REMOTE_STATUS_POLL_INTERVAL)
                        .await;
                    let should_stop = poll_weak
                        .update(cx, |this, cx| {
                            if this.workspace_generation != generation {
                                return true;
                            }
                            if this.repo.is_some() && !this.loading {
                                this.schedule_refresh(cx);
                            }
                            false
                        })
                        .unwrap_or(true);
                    if should_stop {
                        break;
                    }
                }
            }));
        }

        cx.spawn(async move |_, cx| {
            let ssh_for_discover = ssh_config.clone();
            let (found, discovered) = cx
                .background_executor()
                .spawn(async move {
                    let found = GitRepository::find(&path, is_local, ssh_config);
                    let discovered =
                        discover_repositories(&path, is_local, ssh_for_discover.as_ref());
                    (found, discovered)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if generation != this.workspace_generation {
                    return;
                }
                this.loading = false;
                let (found_repo, find_error) = match found {
                    Ok(repo) => (repo, None),
                    Err(e) => (None, Some(e)),
                };
                let workspace_path = this.workspace_path.clone();
                let mut entries: Vec<RepoEntry> = Vec::new();
                let mut roots: Vec<String> = Vec::new();
                let normalize = |root: &str| root.trim_end_matches(['/', '\\']).to_string();
                if let Some(repo) = found_repo.as_ref() {
                    let root = normalize(repo.root());
                    roots.push(root.clone());
                    entries.push(RepoEntry {
                        label: repo_label(workspace_path.as_deref(), &root),
                        root,
                        repo: repo.clone(),
                    });
                }
                let ssh_for_construct = this.ssh_config.clone();
                for path in discovered {
                    let root = normalize(&path.to_string_lossy());
                    if roots.contains(&root) {
                        continue;
                    }
                    let repo = GitRepository::at_root(root.clone(), ssh_for_construct.as_ref());
                    let label = repo_label(workspace_path.as_deref(), &root);
                    roots.push(root.clone());
                    entries.push(RepoEntry { label, root, repo });
                    if entries.len() >= MAX_DISCOVERED_REPOS {
                        break;
                    }
                }
                this.repos = entries;
                this.repo_snapshots = this
                    .repos
                    .iter()
                    .map(|e| RepoStatusSnapshot {
                        root: e.root.clone(),
                        ..Default::default()
                    })
                    .collect();
                if this.repos.is_empty() {
                    this.repo = None;
                    this.active_root = None;
                    this.repo_error = find_error;
                    cx.emit(GitPanelEvent::StatusChanged);
                } else {
                    this.repo_error = None;
                    if !this.is_local
                        && let Some(fs) = this.filesystem.clone()
                    {
                        let watched_roots: Vec<String> =
                            this.repos.iter().map(|e| e.root.clone()).collect();
                        for root in watched_roots {
                            for rel in [".git/index", ".git/HEAD"] {
                                let git_path = std::path::PathBuf::from(format!("{root}/{rel}"));
                                cx.watch_remote_path(&git_path, fs.clone());
                                this.remote_git_watched.push(git_path);
                            }
                        }
                    }
                    let active = this
                        .active_root
                        .clone()
                        .filter(|r| this.repos.iter().any(|e| &e.root == r))
                        .or_else(|| this.repos.first().map(|e| e.root.clone()))
                        .expect("repos is not empty");
                    this.activate_repo(active, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 切换当前操作的仓库（多仓库选择器点击）。
    fn activate_repo(&mut self, root: String, cx: &mut Context<Self>) {
        let normalize = |v: &str| v.trim_end_matches(['/', '\\']).to_string();
        let root = normalize(&root);
        let Some(entry) = self.repos.iter().find(|e| e.root == root).cloned() else {
            return;
        };
        self.active_root = Some(root);
        self.repo = Some(entry.repo);
        self.repo_generation += 1;
        self.repo_error = None;
        self.loading = true;
        self.entries.clear();
        self.file_entries.clear();
        self.staged_diff_stats.clear();
        self.unstaged_diff_stats.clear();
        self.ignored_paths = Arc::new(HashSet::new());
        self.branch_name = None;
        self.branch_status = None;
        self.selected_key = None;
        self.hovered_row = None;
        self.op_error = None;
        self.committing = false;
        self.amend_checked = false;
        self.collapsed.clear();
        self.collapsed_dirs.clear();
        self.branches.clear();
        self.commits.clear();
        self.selected_commit_hash = None;
        self.selected_commit_files.clear();
        self.loading_commit_files = false;
        self.history_loading = false;
        self.stashes.clear();
        self.hovered_stash = None;
        self.creating_branch = false;
        self.syncing = false;
        self.in_progress_op = None;
        self.worktrees.clear();
        self.worktree_loading = false;
        self.creating_worktree = false;
        self.hovered_worktree = None;
        self.close_context_menu(cx);
        cx.notify();
        self.refresh(cx);
    }

    /// 切换到另一个已发现的仓库。
    fn switch_repo(&mut self, root: String, cx: &mut Context<Self>) {
        let normalize = |v: &str| v.trim_end_matches(['/', '\\']).to_string();
        let root = normalize(&root);
        if self.active_root.as_deref() == Some(root.as_str()) {
            return;
        }
        if self.repos.iter().any(|e| e.root == root) {
            self.activate_repo(root, cx);
        }
    }

    fn set_repo_snapshot(&mut self, snapshot: RepoStatusSnapshot) {
        if let Some(existing) = self
            .repo_snapshots
            .iter_mut()
            .find(|s| s.root == snapshot.root)
        {
            *existing = snapshot;
        } else {
            self.repo_snapshots.push(snapshot);
        }
    }

    /// 后台刷新非当前仓库的状态快照，供文件树着色与多仓库汇总。
    fn refresh_other_snapshots(&mut self, cx: &mut Context<Self>) {
        let active = self.active_root.clone();
        let targets: Vec<GitRepository> = self
            .repos
            .iter()
            .filter(|e| Some(e.root.as_str()) != active.as_deref())
            .map(|e| e.repo.clone())
            .collect();
        if targets.is_empty() {
            return;
        }
        let workspace_generation = self.workspace_generation;
        let repo_generation = self.repo_generation;
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let snapshots = cx
                .background_executor()
                .spawn(async move {
                    targets
                        .into_iter()
                        .map(|repo| {
                            let (by_path, branch) = match repo.status_report() {
                                Ok(report) => (
                                    report
                                        .entries
                                        .iter()
                                        .map(|entry| (entry.path.clone(), entry.status))
                                        .collect::<HashMap<_, _>>(),
                                    report.branch,
                                ),
                                Err(_) => (HashMap::new(), BranchInfo::default()),
                            };
                            let ignored = repo
                                .ignored_paths()
                                .map(|paths| paths.into_iter().collect::<HashSet<_>>())
                                .unwrap_or_default();
                            RepoStatusSnapshot {
                                root: repo.root().to_string(),
                                by_path: Arc::new(by_path),
                                ignored: Arc::new(ignored),
                                branch,
                            }
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if workspace_generation != this.workspace_generation
                    || repo_generation != this.repo_generation
                {
                    return;
                }
                for snapshot in snapshots {
                    this.set_repo_snapshot(snapshot);
                }
                cx.emit(GitPanelEvent::StatusChanged);
            });
        })
        .detach();
    }

    /// 在当前工作区初始化仓库（空态“初始化仓库”按钮）。
    fn init_repo(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.workspace_path.clone() else {
            return;
        };
        if self.initializing {
            return;
        }
        self.initializing = true;
        self.op_error = None;
        cx.notify();

        let ssh_config = self.ssh_config.clone();
        let weak = cx.entity().downgrade();
        let generation = self.workspace_generation;
        cx.spawn(async move |_, cx| {
            let root_str = root.to_string_lossy().to_string();
            let result = cx
                .background_executor()
                .spawn(async move { GitRepository::init(&root_str, ssh_config.as_ref()) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.initializing = false;
                if generation != this.workspace_generation {
                    return;
                }
                match result {
                    Ok(()) => {
                        if let Some(p) = this.workspace_path.clone() {
                            let (is_local, ssh, fs) = (
                                this.is_local,
                                this.ssh_config.clone(),
                                this.filesystem.clone(),
                            );
                            this.workspace_path = None;
                            this.set_workspace_path(p, is_local, ssh, fs, cx);
                        }
                    }
                    Err(e) => this.report_op_error(format!("初始化仓库失败：{e}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Refresh git status
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            self.entries.clear();
            self.file_entries.clear();
            self.staged_diff_stats.clear();
            self.unstaged_diff_stats.clear();
            self.ignored_paths = Arc::new(HashSet::new());
            cx.emit(GitPanelEvent::StatusChanged);
            cx.notify();
            return;
        };

        self.loading = true;
        cx.notify();

        let weak = cx.entity().downgrade();
        let workspace_generation = self.workspace_generation;
        let repo_generation = self.repo_generation;
        let load_history = self.active_tab == GitPanelTab::History;

        cx.spawn(async move |_, cx| {
            let (
                report_result,
                ignored_paths,
                staged_stats,
                unstaged_stats,
                branches,
                stashes,
                commits,
                in_progress_op,
                worktrees,
            ) = cx
                .background_executor()
                .spawn(async move {
                    let report = repo.status_report();
                    let ignored = repo
                        .ignored_paths()
                        .map(|paths| paths.into_iter().collect::<HashSet<_>>())
                        .unwrap_or_default();
                    let (staged, unstaged) = repo.diff_stat_split().unwrap_or_default();
                    let staged_map: HashMap<String, DiffStat> = staged.into_iter().collect();
                    let unstaged_map: HashMap<String, DiffStat> = unstaged.into_iter().collect();
                    let branches = repo.list_branches().unwrap_or_default();
                    let stashes = repo.stash_list().unwrap_or_default();
                    let commits = if load_history {
                        Some(repo.log(HISTORY_COMMIT_LIMIT).unwrap_or_default())
                    } else {
                        None
                    };
                    let in_progress_op = repo.in_progress_operation();
                    let worktrees = repo.list_worktrees().unwrap_or_default();
                    (
                        report,
                        ignored,
                        staged_map,
                        unstaged_map,
                        branches,
                        stashes,
                        commits,
                        in_progress_op,
                        worktrees,
                    )
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.loading = false;
                if workspace_generation != this.workspace_generation
                    || repo_generation != this.repo_generation
                {
                    return;
                }

                this.branches = branches;
                this.stashes = stashes;
                this.in_progress_op = in_progress_op;
                this.worktrees = worktrees;
                if let Some(commits) = commits {
                    this.commits = commits;
                }

                match report_result {
                    Ok(report) => {
                        this.branch_name = report.branch.display_name();
                        this.branch_status = Some(match report.branch.upstream.clone() {
                            Some(upstream) => {
                                (report.branch.ahead, report.branch.behind, Some(upstream))
                            }
                            None => (0, 0, None),
                        });
                        this.staged_diff_stats = staged_stats;
                        this.unstaged_diff_stats = unstaged_stats;
                        this.ignored_paths = Arc::new(ignored_paths);
                        this.file_entries = expand_status_entries(&report.entries);
                        this.rebuild_entries();

                        // 选中文件若已不在列表（提交/放弃后消失），清除选中态。
                        if let Some((sec, path)) = this.selected_key.clone()
                            && !this
                                .file_entries
                                .iter()
                                .any(|e| e.section == sec && e.path == path)
                        {
                            this.selected_key = None;
                        }

                        let by_path: Arc<HashMap<String, FileStatus>> = Arc::new(
                            report
                                .entries
                                .iter()
                                .map(|e| (e.path.clone(), e.status))
                                .collect(),
                        );
                        let root = this
                            .repo
                            .as_ref()
                            .map(|r| r.root().to_string())
                            .unwrap_or_default();
                        this.set_repo_snapshot(RepoStatusSnapshot {
                            root,
                            by_path,
                            ignored: this.ignored_paths.clone(),
                            branch: report.branch.clone(),
                        });
                    }
                    Err(e) => {
                        log::warn!("Failed to get git status: {e}");
                        this.entries.clear();
                        this.file_entries.clear();
                        this.staged_diff_stats.clear();
                        this.unstaged_diff_stats.clear();
                        this.ignored_paths = Arc::new(HashSet::new());
                        if let Some(root) = this.repo.as_ref().map(|r| r.root().to_string()) {
                            this.set_repo_snapshot(RepoStatusSnapshot {
                                root,
                                ..Default::default()
                            });
                        }
                    }
                }

                cx.emit(GitPanelEvent::StatusChanged);

                // Prefetch only the first file for remote repos.
                if let Some(repo) = this.repo.clone().filter(|r| r.ssh_config().is_some()) {
                    for entry in this.file_entries.iter().take(1) {
                        let repo = repo.clone();
                        let path = entry.path.clone();
                        cx.background_executor()
                            .spawn(async move {
                                let _ = repo.diff_file_contents(&path);
                            })
                            .detach();
                    }
                }

                if this.refresh_pending && this.repo.is_some() {
                    this.refresh_pending = false;
                    this.schedule_refresh(cx);
                }

                this.refresh_other_snapshots(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 所有已发现仓库的状态快照（含当前仓库与嵌套仓库）。
    pub fn status_snapshots(&self) -> Vec<RepoStatusSnapshot> {
        self.repo_snapshots.clone()
    }

    /// 文件树着色用快照：`(仓库根, 仓库相对路径 → 状态)`。
    pub fn status_snapshot(&self) -> Option<(String, Arc<HashMap<String, FileStatus>>)> {
        let root = self.repo.as_ref()?.root().trim_end_matches('/').to_string();
        if root.is_empty() {
            return None;
        }
        let map: HashMap<String, FileStatus> = self
            .file_entries
            .iter()
            .map(|e| (e.path.clone(), e.status))
            .collect();
        Some((root, Arc::new(map)))
    }

    /// 被忽略的路径（相对仓库根）。非 git 仓库时为空。
    pub fn ignored_paths(&self) -> Arc<HashSet<String>> {
        self.ignored_paths.clone()
    }

    /// Schedule a refresh with a debounce to avoid refreshing too frequently
    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_pending = true;
        if self.refresh_debounce_task.is_some() {
            return;
        }

        let weak = cx.entity().downgrade();
        self.refresh_debounce_task = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(REFRESH_DEBOUNCE_DELAY).await;
            let _ = weak.update(cx, |this, cx| {
                this.refresh_debounce_task = None;
                if this.refresh_pending && !this.loading {
                    this.refresh_pending = false;
                    this.refresh(cx);
                } else if this.refresh_pending {
                    this.schedule_refresh(cx);
                }
            });
        }));
    }

    /// Opens the diff tab instantly; content loads in the background.
    /// 已暂存分组的文件打开已暂存 diff（HEAD↔暂存区，只读），其余打开工作区 diff。
    fn open_diff(&mut self, entry: &GitFileEntry, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.as_ref() else {
            return;
        };
        self.selected_key = Some((entry.section, entry.path.clone()));
        let staged = entry.section == Section::Staged;
        cx.emit(GitPanelEvent::OpenDiffLoading {
            path: entry.path.clone(),
            repo: repo.clone(),
            staged,
        });
        cx.notify();
    }

    /// 在编辑器中打开工作区文件（右键菜单/行内按钮）。
    fn open_file(&self, entry: &GitFileEntry, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.as_ref() else {
            return;
        };
        let full = repo.resolve_path(&entry.path);
        cx.emit(GitPanelEvent::OpenFile {
            path: std::path::PathBuf::from(full),
            ssh_config: repo.ssh_config().map(Box::new),
        });
    }

    /// Warms the diff cache in the background for faster open on click.
    fn prefetch_diff(&self, path: &str, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.as_ref().filter(|r| r.ssh_config().is_some()) else {
            return;
        };
        let repo = repo.clone();
        let path = path.to_owned();
        cx.background_executor()
            .spawn(async move {
                let _ = repo.diff_file_contents(&path);
            })
            .detach();
    }

    fn report_op_error(&mut self, message: String, cx: &mut Context<Self>) {
        log::warn!("git panel op failed: {message}");
        self.op_error = Some(message.clone());
        cx.emit(GitPanelEvent::OperationFailed { message });
        cx.notify();
    }

    /// Stage / Unstage 中不需要二次确认的部分。
    fn run_index_op(&self, paths: Vec<String>, op: IndexOp, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.as_ref() else {
            return;
        };
        if paths.is_empty() {
            return;
        }

        let repo = repo.clone();
        let weak = cx.entity().downgrade();

        cx.spawn(async move |_, cx| {
            let op_paths: Vec<String> = paths.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let refs: Vec<&str> = op_paths.iter().map(|s| s.as_str()).collect();
                    match op {
                        IndexOp::Stage => repo.stage(&refs),
                        IndexOp::Unstage => repo.unstage(&refs),
                    }
                })
                .await;

            let _ = weak.update(cx, |this, cx| match result {
                Ok(()) => {
                    this.op_error = None;
                    for path in &paths {
                        match op {
                            IndexOp::Stage => {
                                cx.emit(GitPanelEvent::StageFile { path: path.clone() });
                            }
                            IndexOp::Unstage => {
                                cx.emit(GitPanelEvent::UnstageFile { path: path.clone() });
                            }
                        }
                    }
                    this.refresh(cx);
                }
                Err(e) => {
                    let verb = match op {
                        IndexOp::Stage => "暂存",
                        IndexOp::Unstage => "取消暂存",
                    };
                    this.report_op_error(format!("{verb}失败：{e}"), cx);
                }
            });
        })
        .detach();
    }

    fn stage_file(&self, path: &str, cx: &mut Context<Self>) {
        self.run_index_op(vec![path.to_string()], IndexOp::Stage, cx);
    }

    fn unstage_file(&self, path: &str, cx: &mut Context<Self>) {
        self.run_index_op(vec![path.to_string()], IndexOp::Unstage, cx);
    }

    fn stage_all_in(&self, section: Section, cx: &mut Context<Self>) {
        let paths: Vec<String> = self
            .file_entries
            .iter()
            .filter(|e| e.section == section && e.can_stage())
            .map(|e| e.path.clone())
            .collect();
        self.run_index_op(paths, IndexOp::Stage, cx);
    }

    fn unstage_all_in(&self, section: Section, cx: &mut Context<Self>) {
        let paths: Vec<String> = self
            .file_entries
            .iter()
            .filter(|e| e.section == section && e.can_unstage())
            .map(|e| e.path.clone())
            .collect();
        self.run_index_op(paths, IndexOp::Unstage, cx);
    }

    fn stage_dir(&self, section: Section, dir: &str, cx: &mut Context<Self>) {
        let paths: Vec<String> = self
            .file_entries
            .iter()
            .filter(|e| e.section == section && e.can_stage() && path_in_dir(&e.path, dir))
            .map(|e| e.path.clone())
            .collect();
        self.run_index_op(paths, IndexOp::Stage, cx);
    }

    fn unstage_dir(&self, section: Section, dir: &str, cx: &mut Context<Self>) {
        let paths: Vec<String> = self
            .file_entries
            .iter()
            .filter(|e| e.section == section && e.can_unstage() && path_in_dir(&e.path, dir))
            .map(|e| e.path.clone())
            .collect();
        self.run_index_op(paths, IndexOp::Unstage, cx);
    }

    fn discard_dir(&self, section: Section, dir: &str, window: &mut Window, cx: &mut Context<Self>) {
        let tracked: Vec<String> = self
            .file_entries
            .iter()
            .filter(|e| {
                e.section == section
                    && !e.status.is_conflicted()
                    && !e.status.is_untracked()
                    && path_in_dir(&e.path, dir)
            })
            .map(|e| e.path.clone())
            .collect();
        let untracked: Vec<String> = self
            .file_entries
            .iter()
            .filter(|e| {
                e.section == section && e.status.is_untracked() && path_in_dir(&e.path, dir)
            })
            .map(|e| e.path.clone())
            .collect();
        if tracked.is_empty() && untracked.is_empty() {
            return;
        }
        let detail = match (tracked.len(), untracked.len()) {
            (t, 0) => format!("将放弃目录「{dir}」下 {t} 个文件的更改，此操作不可撤销。"),
            (0, u) => format!("将删除目录「{dir}」下 {u} 个未跟踪文件，此操作不可撤销。"),
            (t, u) => format!(
                "将放弃目录「{dir}」下 {t} 个文件的更改并删除 {u} 个未跟踪文件，此操作不可撤销。"
            ),
        };
        self.discard_paths_with_prompt(tracked, untracked, "放弃目录更改", detail, "放弃", window, cx);
    }

    /// 放弃更改：跟踪文件 `git restore` 回 HEAD；未跟踪文件经文件系统删除（需二次确认）。
    fn discard_file(&self, entry: &GitFileEntry, window: &mut Window, cx: &mut Context<Self>) {
        if entry.status.is_conflicted() {
            self.report_op_error_deferred("冲突文件请先解决冲突后再放弃更改".to_string(), cx);
            return;
        }
        if entry.status.is_untracked() {
            self.delete_untracked_files(std::slice::from_ref(&entry.path), window, cx);
            return;
        }
        let detail = format!(
            "将放弃「{}」的更改（含已暂存部分），此操作不可撤销。",
            entry.path
        );
        self.discard_paths_with_prompt(
            vec![entry.path.clone()],
            Vec::new(),
            "放弃更改",
            detail,
            "放弃",
            window,
            cx,
        );
    }

    /// 放弃整个分组的更改（组头操作）：跟踪文件走 git，未跟踪文件按当前活动仓库根删除。
    fn discard_all_in(&self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        let tracked: Vec<String> = self
            .file_entries
            .iter()
            .filter(|e| {
                e.section == section
                    && !e.status.is_conflicted()
                    && !e.status.is_untracked()
                    && (e.status.has_unstaged_changes() || e.status.has_staged_changes())
            })
            .map(|e| e.path.clone())
            .collect();
        let untracked: Vec<String> = self
            .file_entries
            .iter()
            .filter(|e| e.section == section && e.status.is_untracked())
            .map(|e| e.path.clone())
            .collect();
        if tracked.is_empty() && untracked.is_empty() {
            return;
        }
        let detail = match (tracked.len(), untracked.len()) {
            (t, 0) => format!("将放弃 {t} 个文件的更改，此操作不可撤销。"),
            (0, u) => format!("将删除 {u} 个未跟踪文件，此操作不可撤销。"),
            (t, u) => {
                format!("将放弃 {t} 个文件的更改并删除 {u} 个未跟踪文件，此操作不可撤销。")
            }
        };
        self.discard_paths_with_prompt(tracked, untracked, "放弃更改", detail, "放弃", window, cx);
    }

    /// 统一执行跟踪文件 `repo.discard` + 未跟踪文件删除（路径严格基于当前活动 `repo.resolve_path`）。
    #[allow(clippy::too_many_arguments)]
    fn discard_paths_with_prompt(
        &self,
        tracked: Vec<String>,
        untracked: Vec<String>,
        title: &'static str,
        detail: String,
        confirm_label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let prompt = window.prompt(
            PromptLevel::Warning,
            title,
            Some(&detail),
            &[confirm_label, "取消"],
            cx,
        );
        let is_local = self.is_local;
        let filesystem = self.filesystem.clone();
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(choice) = prompt.await else {
                return;
            };
            if choice != 0 {
                return;
            }
            let tracked_for_task = tracked.clone();
            let untracked_for_task = untracked.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    if !tracked_for_task.is_empty() {
                        let refs: Vec<&str> =
                            tracked_for_task.iter().map(|s| s.as_str()).collect();
                        repo.discard(&refs)?;
                    }
                    for rel in &untracked_for_task {
                        let full = resolve_untracked_full_path(&repo, rel);
                        if is_local {
                            crate::file_manager::filesystem::LocalFileSystem
                                .remove_path(&full)
                                .map_err(|e| e.to_string())?;
                        } else if let Some(ref fs) = filesystem {
                            fs.remove_path(&full).map_err(|e| e.to_string())?;
                        } else {
                            return Err("缺少远端文件系统，无法删除".to_string());
                        }
                    }
                    Ok::<_, String>(())
                })
                .await;
            let _ = weak.update(cx, |this, cx| match result {
                Ok(()) => {
                    this.op_error = None;
                    for path in tracked.into_iter().chain(untracked) {
                        cx.emit(GitPanelEvent::DiscardFile { path });
                    }
                    this.refresh(cx);
                }
                Err(e) => this.report_op_error(format!("放弃更改失败：{e}"), cx),
            });
        })
        .detach();
    }

    fn report_op_error_deferred(&self, message: String, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |this, cx| {
                this.report_op_error(message, cx);
            });
        });
    }

    /// 未跟踪文件没有 HEAD 可回退：放弃 = 删除文件（基于当前活动仓库根解析路径）。
    fn delete_untracked_files(&self, rels: &[String], window: &mut Window, cx: &mut Context<Self>) {
        if rels.is_empty() {
            return;
        }
        let detail = if rels.len() == 1 {
            format!("将删除「{}」，此操作不可撤销。", rels[0])
        } else {
            format!("将删除 {} 个未跟踪文件，此操作不可撤销。", rels.len())
        };
        self.discard_paths_with_prompt(
            Vec::new(),
            rels.to_vec(),
            "删除未跟踪文件",
            detail,
            "删除",
            window,
            cx,
        );
    }

    /// 贮藏当前更改（消息取提交框内容，空则不带消息）。
    fn stash_push(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        if self.file_entries.is_empty() {
            self.report_op_error("没有更改可贮藏".to_string(), cx);
            return;
        }
        let message = self.commit_message(cx);
        let message = (!message.trim().is_empty()).then_some(message);
        self.run_repo_op(
            cx,
            async move { repo.stash_push(message.as_deref()) },
            "贮藏失败",
        );
    }

    /// 弹出最近贮藏（有冲突时 git 保留贮藏并报错，用户可重试）。
    fn stash_pop(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        self.run_repo_op(cx, async move { repo.stash_pop() }, "弹出贮藏失败");
    }

    fn run_repo_op<F>(&mut self, cx: &mut Context<Self>, op: F, error_prefix: &'static str)
    where
        F: std::future::Future<Output = Result<(), String>> + Send + 'static,
    {
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let result = cx.background_executor().spawn(op).await;
            let _ = weak.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.op_error = None;
                        cx.emit(GitPanelEvent::RepoChanged);
                    }
                    Err(e) => {
                        this.report_op_error(format!("{error_prefix}：{e}"), cx);
                    }
                }
                this.refresh(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 冲突解决三选一（右键菜单）。
    fn resolve_conflict(
        &mut self,
        path: &str,
        side: ConflictSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let path = path.to_string();
        let prompt = if matches!(side, ConflictSide::Ours | ConflictSide::Theirs) {
            let side_label = match side {
                ConflictSide::Ours => "当前",
                ConflictSide::Theirs => "传入",
                ConflictSide::Both => "两侧",
            };
            Some(window.prompt(
                PromptLevel::Warning,
                "解决冲突",
                Some(&format!(
                    "采用{side_label}更改解决「{path}」的冲突？另一侧的改动将被覆盖。"
                )),
                &["采用", "取消"],
                cx,
            ))
        } else {
            None
        };
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            if let Some(prompt) = prompt
                && let Ok(choice) = prompt.await
                && choice != 0
            {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(async move { repo.resolve_conflict(&path, side) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.op_error = None;
                        cx.emit(GitPanelEvent::RepoChanged);
                    }
                    Err(e) => this.report_op_error(format!("解决冲突失败：{e}"), cx),
                }
                this.refresh(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 勾选「修正」且提交框为空时，预填上次提交信息。
    fn prefill_amend_message(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let weak = cx.entity().downgrade();
        let generation = self.workspace_generation;
        cx.spawn(async move |_, cx| {
            let message = cx
                .background_executor()
                .spawn(async move { repo.last_commit_message() })
                .await;
            let Some(message) = message else {
                return;
            };
            let _ = weak.update(cx, |this, cx| {
                if generation != this.workspace_generation
                    || !this.amend_checked
                    || !this.commit_message(cx).trim().is_empty()
                {
                    return;
                }
                if let Some(editor) = this.commit_editor.clone() {
                    editor.update(cx, |state, cx| state.set_text(message, cx));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn do_commit(&mut self, scope: CommitScope, cx: &mut Context<Self>) {
        if self.committing {
            return;
        }
        let message = self.commit_message(cx);
        if message.trim().is_empty() {
            self.report_op_error("请输入提交信息".to_string(), cx);
            return;
        }
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let amend = self.amend_checked;
        let need_stage_all =
            matches!(scope, CommitScope::Smart) && !amend && self.staged_count() == 0;
        if matches!(scope, CommitScope::StagedOnly) && self.staged_count() == 0 {
            self.report_op_error("没有已暂存的更改，先暂存要提交的文件".to_string(), cx);
            return;
        }
        if amend && self.staged_count() == 0 {
            self.report_op_error(
                "修正是提交已暂存的更改：先暂存要并入的改动，或取消勾选「修正」".to_string(),
                cx,
            );
            return;
        }
        self.committing = true;
        self.op_error = None;
        cx.notify();

        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if need_stage_all {
                        repo.stage_all()?;
                    }
                    if amend {
                        repo.commit_amend(&message)
                    } else {
                        repo.commit(&message)
                    }
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.committing = false;
                match result {
                    Ok(()) => {
                        if let Some(editor) = this.commit_editor.clone() {
                            editor.update(cx, |state, cx| state.set_text(String::new(), cx));
                        }
                        this.amend_checked = false;
                        cx.emit(GitPanelEvent::CommitDone);
                        this.refresh(cx);
                    }
                    Err(e) => {
                        let verb = if amend { "修正" } else { "提交" };
                        this.report_op_error(format!("{verb}失败：{e}"), cx)
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Commit 分段按钮右侧的下拉菜单。
    fn open_commit_menu(
        &mut self,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        self.open_menu(position, window, cx, move |menu, _window, _cx| {
            let mut menu = menu;
            {
                let this = this.clone();
                menu = menu.item(PopupMenuItem::new("提交").on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.close_context_menu(cx);
                        this.do_commit(CommitScope::Smart, cx);
                    });
                }));
            }
            {
                let this = this.clone();
                menu = menu.item(
                    PopupMenuItem::new("提交已暂存部分").on_click(move |_, _, cx| {
                        this.update(cx, |this, cx| {
                            this.close_context_menu(cx);
                            this.do_commit(CommitScope::StagedOnly, cx);
                        });
                    }),
                );
            }
            {
                let this = this.clone();
                menu = menu.item(
                    PopupMenuItem::new("修正上次提交").on_click(move |_, _, cx| {
                        this.update(cx, |this, cx| {
                            this.close_context_menu(cx);
                            this.amend_checked = true;
                            this.do_commit(CommitScope::Smart, cx);
                        });
                    }),
                );
            }
            {
                let this = this.clone();
                menu = menu.item(
                    PopupMenuItem::new("撤销上次提交").on_click(move |_, window, cx| {
                        this.update(cx, |this, cx| {
                            this.close_context_menu(cx);
                            this.soft_reset_last_commit(window, cx);
                        });
                    }),
                );
            }
            menu = menu.separator();
            {
                let this = this.clone();
                menu = menu.item(PopupMenuItem::new("贮藏更改").on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.close_context_menu(cx);
                        this.stash_push(cx);
                    });
                }));
            }
            {
                let this = this.clone();
                menu = menu.item(
                    PopupMenuItem::new("弹出最近贮藏").on_click(move |_, _, cx| {
                        this.update(cx, |this, cx| {
                            this.close_context_menu(cx);
                            this.stash_pop(cx);
                        });
                    }),
                );
            }
            menu
        });
    }

    /// 顶部工具栏「更多操作」下拉菜单。
    fn open_more_menu(
        &mut self,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        let has_changes = self
            .file_entries
            .iter()
            .any(|e| e.section == Section::Changes && e.can_stage());
        let has_staged = self.staged_count() > 0;
        let tree_mode = self.tree_mode;
        self.open_menu(position, window, cx, move |menu, _window, _cx| {
            let mut menu = menu;
            {
                let this = this.clone();
                menu = menu.item(PopupMenuItem::new("拉取 (Pull)").on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.close_context_menu(cx);
                        this.pull(cx);
                    });
                }));
            }
            {
                let this = this.clone();
                menu = menu.item(PopupMenuItem::new("推送 (Push)").on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.close_context_menu(cx);
                        this.push(cx);
                    });
                }));
            }
            {
                let this = this.clone();
                menu = menu.item(
                    PopupMenuItem::new("获取远端 (Fetch)").on_click(move |_, _, cx| {
                        this.update(cx, |this, cx| {
                            this.close_context_menu(cx);
                            this.fetch(cx);
                        });
                    }),
                );
            }
            menu = menu.separator();
            {
                let this = this.clone();
                menu = menu.item(
                    PopupMenuItem::new("新建分支…").on_click(move |_, window, cx| {
                        this.update(cx, |this, cx| {
                            this.close_context_menu(cx);
                            this.start_new_branch(window, cx);
                        });
                    }),
                );
            }
            {
                let this = this.clone();
                menu = menu.item(
                    PopupMenuItem::new("撤销上次提交").on_click(move |_, window, cx| {
                        this.update(cx, |this, cx| {
                            this.close_context_menu(cx);
                            this.soft_reset_last_commit(window, cx);
                        });
                    }),
                );
            }
            if has_changes || has_staged {
                menu = menu.separator();
            }
            if has_changes {
                let this = this.clone();
                menu = menu.item(PopupMenuItem::new("暂存全部更改").on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.close_context_menu(cx);
                        this.stage_all_in(Section::Changes, cx);
                    });
                }));
            }
            if has_staged {
                let this = this.clone();
                menu = menu.item(
                    PopupMenuItem::new("取消暂存全部更改").on_click(move |_, _, cx| {
                        this.update(cx, |this, cx| {
                            this.close_context_menu(cx);
                            this.unstage_all_in(Section::Staged, cx);
                        });
                    }),
                );
            }
            menu = menu.separator();
            {
                let this = this.clone();
                menu = menu.item(PopupMenuItem::new("贮藏更改").on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.close_context_menu(cx);
                        this.stash_push(cx);
                    });
                }));
            }
            {
                let this = this.clone();
                menu = menu.item(
                    PopupMenuItem::new("弹出最近贮藏").on_click(move |_, _, cx| {
                        this.update(cx, |this, cx| {
                            this.close_context_menu(cx);
                            this.stash_pop(cx);
                        });
                    }),
                );
            }
            menu = menu.separator();
            {
                let this = this.clone();
                let label = if tree_mode {
                    "切换为列表视图"
                } else {
                    "切换为树形视图"
                };
                menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.close_context_menu(cx);
                        this.toggle_view_mode(cx);
                    });
                }));
            }
            menu
        });
    }

    // ---- P1: 远端同步、分支管理、历史与贮藏操作 ----

    fn run_sync_op<F>(&mut self, cx: &mut Context<Self>, op: F, error_prefix: &'static str)
    where
        F: std::future::Future<Output = Result<(), String>> + Send + 'static,
    {
        if self.syncing {
            return;
        }
        self.syncing = true;
        self.op_error = None;
        cx.notify();

        let weak = cx.entity().downgrade();
        let workspace_generation = self.workspace_generation;
        let repo_generation = self.repo_generation;
        cx.spawn(async move |_, cx| {
            let result = cx.background_executor().spawn(op).await;
            let _ = weak.update(cx, |this, cx| {
                this.syncing = false;
                if workspace_generation != this.workspace_generation
                    || repo_generation != this.repo_generation
                {
                    return;
                }
                match result {
                    Ok(()) => {
                        this.op_error = None;
                        cx.emit(GitPanelEvent::RepoChanged);
                    }
                    Err(e) => {
                        this.report_op_error(format!("{error_prefix}：{e}"), cx);
                    }
                }
                this.refresh(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn fetch(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        self.run_sync_op(cx, async move { repo.fetch() }, "获取远端失败");
    }

    fn pull(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        self.run_sync_op(cx, async move { repo.pull() }, "拉取失败");
    }

    fn push(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        self.run_sync_op(cx, async move { repo.push(true) }, "推送失败");
    }

    fn start_new_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.creating_branch = true;
        self.new_branch_epoch = self.new_branch_epoch.wrapping_add(1);
        if let Some(editor) = self.new_branch_editor.clone() {
            editor.update(cx, |s, cx| s.set_text(String::new(), cx));
            let handle = editor.read(cx).focus_handle.clone();
            handle.focus(window, cx);
        } else {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .font_size(px(12.0))
                    .placeholder("输入新分支名，回车创建")
            });
            let sub = cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_new_branch(cx);
                }
            });
            let handle = input.read(cx).focus_handle.clone();
            handle.focus(window, cx);
            self.new_branch_editor = Some(input);
            self.new_branch_subscription = Some(sub);
        }
        cx.notify();
    }

    fn cancel_new_branch(&mut self, cx: &mut Context<Self>) {
        self.creating_branch = false;
        if let Some(editor) = self.new_branch_editor.clone() {
            editor.update(cx, |s, cx| s.set_text(String::new(), cx));
        }
        cx.notify();
    }

    fn submit_new_branch(&mut self, cx: &mut Context<Self>) {
        let name = self
            .new_branch_editor
            .as_ref()
            .map(|e| e.read(cx).value().trim().to_string())
            .unwrap_or_default();
        if name.is_empty() {
            self.report_op_error("请输入新分支名称".to_string(), cx);
            return;
        }
        let Some(repo) = self.repo.clone() else {
            return;
        };
        self.creating_branch = false;
        if let Some(editor) = self.new_branch_editor.clone() {
            editor.update(cx, |s, cx| s.set_text(String::new(), cx));
        }
        self.run_repo_op(cx, async move { repo.create_branch(&name) }, "创建分支失败");
    }

    fn checkout_branch(&mut self, name: String, is_remote: bool, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        self.run_repo_op(
            cx,
            async move { repo.checkout_branch(&name, is_remote) },
            "切换分支失败",
        );
    }

    fn switch_tab(&mut self, tab: GitPanelTab, cx: &mut Context<Self>) {
        if self.active_tab == tab {
            return;
        }
        self.prev_tab = self.active_tab;
        self.active_tab = tab;
        self.tab_anim_epoch = self.tab_anim_epoch.wrapping_add(1);
        self.close_context_menu(cx);
        match tab {
            GitPanelTab::History if self.commits.is_empty() => self.refresh_history(cx),
            GitPanelTab::Stash => self.refresh_stashes(cx),
            GitPanelTab::Worktrees => self.refresh_worktrees(cx),
            _ => {}
        }
        cx.notify();
    }

    fn refresh_history(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            self.commits.clear();
            return;
        };
        self.history_loading = true;
        cx.notify();

        let weak = cx.entity().downgrade();
        let workspace_generation = self.workspace_generation;
        let repo_generation = self.repo_generation;
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { repo.log(HISTORY_COMMIT_LIMIT) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.history_loading = false;
                if workspace_generation != this.workspace_generation
                    || repo_generation != this.repo_generation
                {
                    return;
                }
                match result {
                    Ok(commits) => this.commits = commits,
                    Err(e) => log::warn!("Failed to load git log: {e}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_commit(&mut self, hash: String, cx: &mut Context<Self>) {
        if self.selected_commit_hash.as_deref() == Some(hash.as_str()) {
            self.selected_commit_hash = None;
            self.selected_commit_files.clear();
            self.loading_commit_files = false;
            cx.notify();
            return;
        }
        let Some(repo) = self.repo.clone() else {
            return;
        };
        self.selected_commit_hash = Some(hash.clone());
        self.commit_drawer_epoch = self.commit_drawer_epoch.wrapping_add(1);
        self.selected_commit_files.clear();
        self.loading_commit_files = true;
        cx.notify();

        let weak = cx.entity().downgrade();
        let workspace_generation = self.workspace_generation;
        let repo_generation = self.repo_generation;
        let target_hash = hash.clone();
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { repo.commit_files(&hash) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if workspace_generation != this.workspace_generation
                    || repo_generation != this.repo_generation
                    || this.selected_commit_hash.as_deref() != Some(target_hash.as_str())
                {
                    return;
                }
                this.loading_commit_files = false;
                match result {
                    Ok(files) => this.selected_commit_files = files,
                    Err(e) => log::warn!("Failed to load commit files: {e}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_commit_context_menu(
        &mut self,
        commit: &CommitEntry,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let hash = commit.hash.clone();
        let short_hash = commit.short_hash.clone();
        let subject = commit.subject.clone();
        self.open_menu(position, window, cx, move |mut menu, _window, _cx| {
            {
                let hash = hash.clone();
                menu = menu.item(PopupMenuItem::new("复制完整哈希").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(hash.clone()));
                }));
            }
            {
                let short_hash = short_hash.clone();
                menu = menu.item(PopupMenuItem::new("复制短哈希").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(short_hash.clone()));
                }));
            }
            {
                let subject = subject.clone();
                menu = menu.item(PopupMenuItem::new("复制提交信息").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(subject.clone()));
                }));
            }
            menu
        });
    }

    fn open_commit_file(&self, rel_path: &str, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.as_ref() else {
            return;
        };
        let full = repo.resolve_path(rel_path);
        cx.emit(GitPanelEvent::OpenFile {
            path: std::path::PathBuf::from(full),
            ssh_config: repo.ssh_config().map(Box::new),
        });
    }

    fn open_commit_file_diff(
        &self,
        hash: &str,
        short_hash: &str,
        rel_path: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        cx.emit(GitPanelEvent::OpenCommitDiff {
            hash: hash.to_string(),
            short_hash: short_hash.to_string(),
            path: rel_path.to_string(),
            repo,
        });
    }

    // ---- P2: 撤销上次提交、中止进行中操作与 Worktrees 管理 ----

    fn soft_reset_last_commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let detail = "将执行 git reset --soft HEAD~1，保留所有更改在暂存区，并将上次提交信息回填到提交输入框。";
        let prompt = window.prompt(
            PromptLevel::Warning,
            "撤销上次提交",
            Some(detail),
            &["撤销提交", "取消"],
            cx,
        );
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(choice) = prompt.await else {
                return;
            };
            if choice != 0 {
                return;
            }
            let (last_msg, result) = cx
                .background_executor()
                .spawn(async move {
                    let msg = repo.last_commit_message();
                    let res = repo.soft_reset_last_commit();
                    (msg, res)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.op_error = None;
                        if let Some(msg) = last_msg
                            && !msg.trim().is_empty()
                            && let Some(editor) = this.commit_editor.clone()
                            && editor.read(cx).value().trim().is_empty()
                        {
                            editor.update(cx, |s, cx| s.set_text(msg, cx));
                        }
                        cx.emit(GitPanelEvent::RepoChanged);
                    }
                    Err(e) => this.report_op_error(format!("撤销上次提交失败：{e}"), cx),
                }
                this.refresh(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn abort_in_progress_op(
        &mut self,
        op: GitInProgressOp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let detail = format!("将中止当前{}，未提交的冲突解决进度将被放弃。", op.label());
        let prompt = window.prompt(
            PromptLevel::Warning,
            &format!("中止{}", op.label()),
            Some(&detail),
            &["中止", "取消"],
            cx,
        );
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(choice) = prompt.await else {
                return;
            };
            if choice != 0 {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(async move { repo.abort_operation(op) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.op_error = None;
                        cx.emit(GitPanelEvent::RepoChanged);
                    }
                    Err(e) => this.report_op_error(format!("中止{}失败：{e}", op.label()), cx),
                }
                this.refresh(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_worktrees(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            self.worktrees.clear();
            return;
        };
        self.worktree_loading = true;
        cx.notify();
        let weak = cx.entity().downgrade();
        let workspace_generation = self.workspace_generation;
        let repo_generation = self.repo_generation;
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { repo.list_worktrees() })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.worktree_loading = false;
                if workspace_generation != this.workspace_generation
                    || repo_generation != this.repo_generation
                {
                    return;
                }
                match result {
                    Ok(list) => this.worktrees = list,
                    Err(e) => this.report_op_error(format!("加载工作树失败：{e}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_new_worktree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.creating_worktree = true;
        self.new_worktree_epoch = self.new_worktree_epoch.wrapping_add(1);
        if let Some(editor) = self.new_worktree_editor.clone() {
            editor.update(cx, |s, cx| s.set_text(String::new(), cx));
            let handle = editor.read(cx).focus_handle.clone(); 
            handle.focus(window, cx);
        } else {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .font_size(px(12.0))
                    .placeholder("输入分支名，回车新建工作树")
            });
            let sub = cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_new_worktree(cx);
                }
            });
            let handle = input.read(cx).focus_handle.clone();
            handle.focus(window, cx);
            self.new_worktree_editor = Some(input);
            self.new_worktree_subscription = Some(sub);
        }
        cx.notify();
    }

    fn cancel_new_worktree(&mut self, cx: &mut Context<Self>) {
        self.creating_worktree = false;
        if let Some(editor) = self.new_worktree_editor.clone() {
            editor.update(cx, |s, cx| s.set_text(String::new(), cx));
        }
        cx.notify();
    }

    fn submit_new_worktree(&mut self, cx: &mut Context<Self>) {
        let branch = self
            .new_worktree_editor
            .as_ref()
            .map(|e| e.read(cx).value().trim().to_string())
            .unwrap_or_default();
        if branch.is_empty() {
            self.report_op_error("请输入分支名称".to_string(), cx);
            return;
        }
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let root_path = std::path::Path::new(repo.root());
        let parent = root_path
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| repo.root().to_string());
        let repo_name = root_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("repo");
        let slug: String = branch
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
            .collect();
        let target_path = format!("{}/{}-{}", parent.trim_end_matches('/'), repo_name, slug);
        let branch_exists = self
            .branches
            .iter()
            .any(|b| !b.is_remote && b.name == branch);
        let create_branch = !branch_exists;

        self.creating_worktree = false;
        if let Some(editor) = self.new_worktree_editor.clone() {
            editor.update(cx, |s, cx| s.set_text(String::new(), cx));
        }
        self.run_repo_op(
            cx,
            async move { repo.add_worktree(&target_path, Some(&branch), create_branch) },
            "创建工作树失败",
        );
    }

    fn remove_worktree(&mut self, wt_path: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let detail = format!("将移除工作树「{wt_path}」（git worktree remove）。");
        let prompt = window.prompt(
            PromptLevel::Warning,
            "移除工作树",
            Some(&detail),
            &["移除", "取消"],
            cx,
        );
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(choice) = prompt.await else {
                return;
            };
            if choice != 0 {
                return;
            }
            let rm_path = wt_path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { repo.remove_worktree(&rm_path, false) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.op_error = None;
                        let norm = wt_path.trim_end_matches(['/', '\\']).to_string();
                        if this.active_root.as_deref() != Some(norm.as_str()) {
                            this.repos.retain(|r| r.root != norm);
                        }
                        cx.emit(GitPanelEvent::RepoChanged);
                    }
                    Err(e) => this.report_op_error(format!("移除工作树失败：{e}"), cx),
                }
                this.refresh_worktrees(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn switch_to_worktree(&mut self, wt_path: String, cx: &mut Context<Self>) {
        let norm = wt_path.trim_end_matches(['/', '\\']).to_string();
        if self.active_root.as_deref() == Some(norm.as_str()) {
            return;
        }
        if self.repos.iter().any(|e| e.root == norm) {
            self.activate_repo(norm, cx);
            return;
        }
        let is_local = self.is_local;
        let ssh_config = self.ssh_config.clone();
        let weak = cx.entity().downgrade();
        let workspace_generation = self.workspace_generation;
        cx.spawn(async move |_, cx| {
            let path_clone = norm.clone();
            let found = cx
                .background_executor()
                .spawn(async move {
                    GitRepository::find(std::path::Path::new(&path_clone), is_local, ssh_config)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if workspace_generation != this.workspace_generation {
                    return;
                }
                match found {
                    Ok(Some(repo)) => {
                        let root = repo.root().trim_end_matches(['/', '\\']).to_string();
                        if !this.repos.iter().any(|e| e.root == root) {
                            let label = std::path::Path::new(&root)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or(&root)
                                .to_string();
                            this.repos.push(RepoEntry {
                                root: root.clone(),
                                label,
                                repo,
                            });
                        }
                        this.activate_repo(root, cx);
                    }
                    Ok(None) => this.report_op_error("无法打开该工作树目录".to_string(), cx),
                    Err(e) => this.report_op_error(format!("切换工作树失败：{e}"), cx),
                }
            });
        })
        .detach();
    }

    fn refresh_stashes(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            self.stashes.clear();
            return;
        };
        let weak = cx.entity().downgrade();
        let workspace_generation = self.workspace_generation;
        let repo_generation = self.repo_generation;
        cx.spawn(async move |_, cx| {
            let stashes = cx
                .background_executor()
                .spawn(async move { repo.stash_list().unwrap_or_default() })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if workspace_generation != this.workspace_generation
                    || repo_generation != this.repo_generation
                {
                    return;
                }
                this.stashes = stashes;
                cx.notify();
            });
        })
        .detach();
    }

    fn stash_apply(&mut self, reference: &str, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let reference = reference.to_string();
        self.run_repo_op(
            cx,
            async move { repo.stash_apply(&reference) },
            "应用贮藏失败",
        );
    }

    fn stash_pop_ref(&mut self, reference: &str, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let reference = reference.to_string();
        self.run_repo_op(
            cx,
            async move { repo.stash_pop_ref(&reference) },
            "弹出贮藏失败",
        );
    }

    fn stash_drop(&mut self, reference: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let reference = reference.to_string();
        let detail = format!("将永久删除贮藏「{reference}」，此操作不可撤销。");
        let prompt = window.prompt(
            PromptLevel::Warning,
            "删除贮藏",
            Some(&detail),
            &["删除", "取消"],
            cx,
        );
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(choice) = prompt.await else {
                return;
            };
            if choice != 0 {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(async move { repo.stash_drop(&reference) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.op_error = None;
                        cx.emit(GitPanelEvent::RepoChanged);
                    }
                    Err(e) => this.report_op_error(format!("删除贮藏失败：{e}"), cx),
                }
                this.refresh(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_view_mode(&mut self, cx: &mut Context<Self>) {
        self.tree_mode = !self.tree_mode;
        self.rebuild_entries();
        cx.notify();
    }

    fn toggle_collapse_all(&mut self, cx: &mut Context<Self>) {
        let present_sections: HashSet<Section> =
            self.file_entries.iter().map(|e| e.section).collect();
        if present_sections.is_empty() {
            return;
        }
        let all_collapsed = present_sections
            .iter()
            .all(|s| self.collapsed.contains(s));
        if all_collapsed {
            self.collapsed.clear();
            self.collapsed_dirs.clear();
        } else if self.tree_mode && self.collapsed.is_empty() {
            // 如果当前有展开的目录，优先折叠所有目录；若无目录或已折叠则折叠分组。
            let all_dirs: HashSet<(Section, String)> = self
                .entries
                .iter()
                .filter_map(|e| match e {
                    GitListEntry::Dir(d) => Some((d.section, d.path.clone())),
                    _ => None,
                })
                .collect();
            if !all_dirs.is_empty() && all_dirs.iter().any(|k| !self.collapsed_dirs.contains(k)) {
                self.collapsed_dirs.extend(all_dirs);
            } else {
                self.collapsed.extend(present_sections);
            }
        } else {
            self.collapsed.extend(present_sections);
        }
        self.rebuild_entries();
        cx.notify();
    }

    /// 查找分组标题在 `entries` 中的行号及其后属于该分组的子行范围 `(parent, start, end)`。
    fn find_section_span(&self, section: Section) -> Option<(usize, usize, usize)> {
        let parent = self
            .entries
            .iter()
            .position(|e| matches!(e, GitListEntry::Header(s) if *s == section))?;
        let start = parent + 1;
        let mut end = start;
        while end < self.entries.len() {
            if matches!(self.entries[end], GitListEntry::Header(_)) {
                break;
            }
            end += 1;
        }
        Some((parent, start, end))
    }

    /// 查找目录行在 `entries` 中的行号及其展开的子孙范围 `(parent, start, end)`。
    fn find_dir_span(&self, section: Section, path: &str) -> Option<(usize, usize, usize)> {
        let parent = self.entries.iter().position(|e| {
            matches!(e, GitListEntry::Dir(d) if d.section == section && d.path == path)
        })?;
        let parent_depth = match &self.entries[parent] {
            GitListEntry::Dir(d) => d.depth,
            _ => return None,
        };
        let start = parent + 1;
        let mut end = start;
        while end < self.entries.len() {
            let depth = match &self.entries[end] {
                GitListEntry::Header(_) => break,
                GitListEntry::Dir(d) => d.depth,
                GitListEntry::File { depth, .. } => *depth,
            };
            if depth <= parent_depth {
                break;
            }
            end += 1;
        }
        Some((parent, start, end))
    }

    fn toggle_section(&mut self, section: Section, cx: &mut Context<Self>) {
        self.tree_motion = None;
        let collapsing = !self.collapsed.contains(&section);
        let collapse_snapshot = if collapsing && !cfg!(test) {
            self.find_section_span(section).and_then(|(parent, start, end)| {
                let removed = self.entries[start..end].to_vec();
                (!removed.is_empty()).then_some((parent, removed))
            })
        } else {
            None
        };
        if collapsing {
            self.collapsed.insert(section);
        } else {
            self.collapsed.remove(&section);
        }
        self.rebuild_entries();
        if !cfg!(test) {
            if let Some((parent, removed)) = collapse_snapshot {
                let count = removed.len();
                self.tree_motion = Some(GitTreeMotion {
                    parent,
                    count,
                    expanding: false,
                    removed,
                    started_at: std::time::Instant::now(),
                });
            } else if !collapsing
                && let Some((parent, start, end)) = self.find_section_span(section)
                && end > start
            {
                self.tree_motion = Some(GitTreeMotion {
                    parent,
                    count: end - start,
                    expanding: true,
                    removed: Vec::new(),
                    started_at: std::time::Instant::now(),
                });
            }
        }
        cx.notify();
    }

    fn toggle_dir(&mut self, section: Section, path: String, cx: &mut Context<Self>) {
        self.tree_motion = None;
        let key = (section, path.clone());
        let collapsing = !self.collapsed_dirs.contains(&key);
        let collapse_snapshot = if collapsing && !cfg!(test) {
            self.find_dir_span(section, &path).and_then(|(parent, start, end)| {
                let removed = self.entries[start..end].to_vec();
                (!removed.is_empty()).then_some((parent, removed))
            })
        } else {
            None
        };
        if collapsing {
            self.collapsed_dirs.insert(key);
        } else {
            self.collapsed_dirs.remove(&key);
        }
        self.rebuild_entries();
        if !cfg!(test) {
            if let Some((parent, removed)) = collapse_snapshot {
                let count = removed.len();
                self.tree_motion = Some(GitTreeMotion {
                    parent,
                    count,
                    expanding: false,
                    removed,
                    started_at: std::time::Instant::now(),
                });
            } else if !collapsing
                && let Some((parent, start, end)) = self.find_dir_span(section, &path)
                && end > start
            {
                self.tree_motion = Some(GitTreeMotion {
                    parent,
                    count: end - start,
                    expanding: true,
                    removed: Vec::new(),
                    started_at: std::time::Instant::now(),
                });
            }
        }
        cx.notify();
    }

    fn rebuild_entries(&mut self) {
        self.entries.clear();
        for section in [Section::Conflict, Section::Staged, Section::Changes] {
            let section_files: Vec<GitFileEntry> = self
                .file_entries
                .iter()
                .filter(|e| e.section == section)
                .cloned()
                .collect();
            if section_files.is_empty() {
                continue;
            }
            self.entries.push(GitListEntry::Header(section));
            if !self.collapsed.contains(&section) {
                self.entries.extend(build_section_entries(
                    section,
                    &section_files,
                    self.tree_mode,
                    &self.collapsed_dirs,
                ));
            }
        }
    }

    // ---- 右键/下拉菜单（手动模式，与文件树一致） ----

    fn open_menu(
        &mut self,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
        build: impl FnOnce(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu,
    ) {
        self.close_context_menu(cx);
        let menu = PopupMenu::build(window, cx, build);
        menu.focus_handle(cx).focus(window, cx);
        let subscription = cx.subscribe(&menu, |this, _, _: &gpui::DismissEvent, cx| {
            this.close_context_menu(cx);
        });
        self.context_menu = Some(menu);
        self.context_menu_position = Some(position);
        self.context_menu_subscription = Some(subscription);
        self.context_menu_window = Some(window.window_handle());
        cx.notify();
    }

    fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        self.context_menu.take();
        self.context_menu_position = None;
        self.context_menu_subscription.take();
        self.context_menu_window.take();
        cx.notify();
    }

    fn render_context_menu_overlay(&self) -> Option<gpui::AnyElement> {
        let menu = self.context_menu.clone()?;
        let position = self.context_menu_position.unwrap_or_default();
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(position)
                    .anchor(gpui::Anchor::TopLeft)
                    .snap_to_window_with_margin(px(8.0))
                    .child(menu),
            )
            .with_priority(100)
            .into_any_element(),
        )
    }

    fn open_context_menu_for_entry(
        &mut self,
        entry: &GitFileEntry,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        let entry = entry.clone();
        let can_stage = entry.can_stage();
        let can_unstage = entry.can_unstage();
        let can_discard = entry.can_discard();
        let is_conflicted = entry.status.is_conflicted();
        self.open_menu(position, window, cx, move |menu, _window, _cx| {
            let mut menu = menu;
            {
                let this = this.clone();
                let entry = entry.clone();
                menu = menu.item(PopupMenuItem::new("打开更改").on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.close_context_menu(cx);
                        this.open_diff(&entry, cx);
                    });
                }));
            }
            {
                let this = this.clone();
                let entry = entry.clone();
                menu = menu.item(PopupMenuItem::new("打开文件").on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.close_context_menu(cx);
                        this.open_file(&entry, cx);
                    });
                }));
            }
            menu = menu.separator();
            if is_conflicted {
                for (label, side) in [
                    ("采用当前更改", ConflictSide::Ours),
                    ("采用传入更改", ConflictSide::Theirs),
                    ("保留两侧更改", ConflictSide::Both),
                ] {
                    let this = this.clone();
                    let entry = entry.clone();
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        this.update(cx, |this, cx| {
                            this.close_context_menu(cx);
                            this.resolve_conflict(&entry.path, side, window, cx);
                        });
                    }));
                }
                menu = menu.separator();
            }
            if can_stage {
                let this = this.clone();
                let path = entry.path.clone();
                menu = menu.item(PopupMenuItem::new("暂存更改").on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.close_context_menu(cx);
                        this.stage_file(&path, cx);
                    });
                }));
            }
            if can_unstage {
                let this = this.clone();
                let path = entry.path.clone();
                menu = menu.item(
                    PopupMenuItem::new("取消暂存更改").on_click(move |_, _, cx| {
                        this.update(cx, |this, cx| {
                            this.close_context_menu(cx);
                            this.unstage_file(&path, cx);
                        });
                    }),
                );
            }
            if can_discard {
                let this = this.clone();
                let entry = entry.clone();
                menu = menu.item(
                    PopupMenuItem::new("放弃更改").on_click(move |_, window, cx| {
                        this.update(cx, |this, cx| {
                            this.close_context_menu(cx);
                            this.discard_file(&entry, window, cx);
                        });
                    }),
                );
            }
            menu = menu.separator();
            {
                let path = entry.path.clone();
                menu = menu.item(PopupMenuItem::new("复制路径").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
                }));
            }
            menu
        });
    }

    // ---- 渲染（Winc 风格：顶部工具栏 + 上下文栏 + 主体列表 + 底部提交卡片） ----

    /// 仓库当前改动文件数（按唯一路径去重，不重复计入部分暂存文件）。
    fn repo_change_count(&self, root: &str) -> usize {
        if self.active_root.as_deref() == Some(root) {
            return self.unique_change_count();
        }
        self.repo_snapshots
            .iter()
            .find(|s| s.root.trim_end_matches(['/', '\\']) == root)
            .map(|s| s.by_path.len())
            .unwrap_or(0)
    }

    fn active_repo_label(&self) -> String {
        self.active_root
            .as_deref()
            .and_then(|root| self.repos.iter().find(|r| r.root == root))
            .map(|r| r.label.clone())
            .unwrap_or_else(|| "仓库".to_string())
    }

    /// 顶部紧凑工具栏 + macOS 风格胶囊上下文栏（仓库/分支/同步）+
    /// 进行中操作横幅 + 内联新建分支卡片 + macOS 分段控制器（更改 / 历史 / 贮藏 / 工作树）。
    /// 懒创建并同步多仓库 / 分支 `MacosSelect` 下拉组件（与侧边栏顶部标签页组切换器保持统一）。
    fn sync_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 1. 多仓库下拉选择器
        if self.repos.len() > 1 {
            let repo_sig: (Option<String>, Vec<(String, String)>) = (
                self.active_root.clone(),
                self.repos
                    .iter()
                    .map(|r| {
                        let mut label = r.label.clone();
                        let count = self.repo_change_count(&r.root);
                        if count > 0 {
                            label.push_str(&format!(" ({count})"));
                        }
                        (r.root.clone(), label)
                    })
                    .collect(),
            );
            if self.repo_select.is_none() || self.repo_select_sig != repo_sig {
                self.repo_select_sig = repo_sig.clone();
                self.repo_select_roots = repo_sig.1.iter().map(|(r, _)| r.clone()).collect();
                let items: Vec<gpui::SharedString> =
                    repo_sig.1.iter().map(|(_, l)| l.clone().into()).collect();
                let selected_label: gpui::SharedString = repo_sig
                    .1
                    .iter()
                    .find(|(r, _)| self.active_root.as_deref() == Some(r.as_str()))
                    .map(|(_, l)| l.clone().into())
                    .or_else(|| items.first().cloned())
                    .unwrap_or_else(|| "仓库".into());

                if let Some(select) = self.repo_select.clone() {
                    select.update(cx, |s, cx| {
                        s.set_items(items, cx);
                        s.set_selected(selected_label, cx);
                    });
                } else {
                    let select = MacosSelect::new(window, cx, items, selected_label);
                    let weak = cx.entity().downgrade();
                    select.update(cx, |s, cx| {
                        s.set_popup_position(SelectPopupPosition::BelowTrigger, cx);
                        s.on_select(move |_label, index, window, cx| {
                            let weak = weak.clone();
                            window.defer(cx, move |_window, cx| {
                                if let Some(panel) = weak.upgrade() {
                                    let root = panel.read(cx).repo_select_roots.get(index).cloned();
                                    if let Some(root) = root {
                                        panel.update(cx, |this, cx| {
                                            this.switch_repo(root, cx);
                                        });
                                    }
                                }
                            });
                        });
                    });
                    self.repo_select = Some(select);
                }
            }
        }

        // 2. 分支下拉选择器
        let branch_sig: (Option<String>, Vec<(String, bool, bool)>) = (
            self.branch_name.clone(),
            self.branches
                .iter()
                .map(|b| (b.name.clone(), b.is_current, b.is_remote))
                .collect(),
        );
        if self.branch_select.is_none() || self.branch_select_sig != branch_sig {
            self.branch_select_sig = branch_sig;
            let current_label: gpui::SharedString = self
                .branch_name
                .clone()
                .unwrap_or_else(|| "HEAD".to_string())
                .into();
            let mut items: Vec<gpui::SharedString> = Vec::new();
            let mut actions: Vec<BranchSelectAction> = Vec::new();
            for b in self.branches.iter().filter(|b| !b.is_remote) {
                items.push(b.name.clone().into());
                actions.push(BranchSelectAction::Checkout {
                    name: b.name.clone(),
                    is_remote: false,
                });
            }
            for b in self.branches.iter().filter(|b| b.is_remote).take(20) {
                items.push(b.name.clone().into());
                actions.push(BranchSelectAction::Checkout {
                    name: b.name.clone(),
                    is_remote: true,
                });
            }
            if items.is_empty() {
                items.push(current_label.clone());
                actions.push(BranchSelectAction::Checkout {
                    name: current_label.to_string(),
                    is_remote: false,
                });
            }
            let sep_after = Some(items.len().saturating_sub(1));
            items.push("+ 新建分支…".into());
            actions.push(BranchSelectAction::NewBranch);
            self.branch_select_actions = actions;

            if let Some(select) = self.branch_select.clone() {
                select.update(cx, |s, cx| {
                    s.set_items_with_separator(items, sep_after, cx);
                    s.set_selected(current_label, cx);
                });
            } else {
                let select = MacosSelect::new(window, cx, items.clone(), current_label.clone());
                let weak = cx.entity().downgrade();
                select.update(cx, |s, cx| {
                    s.set_items_with_separator(items, sep_after, cx);
                    s.set_popup_position(SelectPopupPosition::BelowTrigger, cx);
                    s.on_select(move |_label, index, window, cx| {
                        let weak = weak.clone();
                        window.defer(cx, move |window, cx| {
                            if let Some(panel) = weak.upgrade() {
                                let action =
                                    panel.read(cx).branch_select_actions.get(index).cloned();
                                match action {
                                    Some(BranchSelectAction::Checkout { name, is_remote }) => {
                                        panel.update(cx, |this, cx| {
                                            if this.branch_name.as_deref() != Some(name.as_str()) {
                                                this.checkout_branch(name, is_remote, cx);
                                            }
                                        });
                                    }
                                    Some(BranchSelectAction::NewBranch) => {
                                        let cur: gpui::SharedString = panel
                                            .read(cx)
                                            .branch_name
                                            .clone()
                                            .unwrap_or_else(|| "HEAD".to_string())
                                            .into();
                                        if let Some(sel) = panel.read(cx).branch_select.clone() {
                                            sel.update(cx, |s, cx| s.set_selected(cur, cx));
                                        }
                                        panel.update(cx, |this, cx| {
                                            this.start_new_branch(window, cx);
                                        });
                                    }
                                    None => {}
                                }
                            }
                        });
                    });
                });
                self.branch_select = Some(select);
            }
        }
    }

    fn render_top_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let change_count = self.unique_change_count();
        let stash_count = self.stashes.len();
        let worktree_count = self.worktrees.len();
        let tree_mode = self.tree_mode;
        let is_multi_repo = self.repos.len() > 1;
        let active_repo_label = self.active_repo_label();
        let active_tab = self.active_tab;
        let syncing = self.syncing;
        let in_progress_op = self.in_progress_op;
        let branch_label = self
            .branch_name
            .clone()
            .unwrap_or_else(|| "无提交".to_string());
        let branch_tooltip = match self.branch_status.as_ref() {
            Some((ahead, behind, Some(upstream))) => {
                format!("点击切换分支 · {branch_label} → {upstream}（↑{ahead} ↓{behind}）")
            }
            _ => format!("点击切换分支 · 当前：{branch_label}"),
        };

        let toolbar_btn = |id: &'static str, icon: Icon, tip: &'static str| {
            div()
                .id(id)
                .flex_none()
                .w(px(22.0))
                .h(px(22.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(|s| s.bg(theme.text.opacity(0.08)).text_color(theme.text))
                .tooltip(Tooltip::text(tip))
                .child(
                    svg()
                        .size(px(13.0))
                        .text_color(theme.text.opacity(0.82))
                        .path(icon.path()),
                )
        };

        let toolbar_row = div()
            .w_full()
            .h(px(30.0))
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text_muted)
                    .child("源代码管理"),
            )
            .when(change_count > 0, |this| {
                this.child(
                    div()
                        .flex_none()
                        .px(px(6.0))
                        .h(px(16.0))
                        .rounded(px(8.0))
                        .bg(theme.text.opacity(0.08))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(theme.text_muted)
                        .child(change_count.to_string()),
                )
            })
            .child(div().flex_1())
            .when(active_tab == GitPanelTab::Changes, |this| {
                this.child(
                    toolbar_btn(
                        "git-toggle-view-mode",
                        if tree_mode {
                            Icon::Stack
                        } else {
                            Icon::FolderOutline
                        },
                        if tree_mode {
                            "切换为列表视图"
                        } else {
                            "切换为树形视图"
                        },
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.toggle_view_mode(cx);
                        }),
                    ),
                )
                .when(!self.file_entries.is_empty(), |this| {
                    this.child(
                        toolbar_btn("git-collapse-all", Icon::CollapseFolders, "折叠/展开全部")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.toggle_collapse_all(cx);
                                }),
                            ),
                    )
                })
                .when(self.repo.is_some(), |this| {
                    this.child(
                        toolbar_btn("git-review-all", Icon::Eye, "审核全部未提交更改")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    if let Some(repo) = this.repo.clone() {
                                        cx.emit(GitPanelEvent::OpenAllChanges { repo });
                                    }
                                }),
                            ),
                    )
                })
            })
            .child(
                toolbar_btn("git-refresh", Icon::RefreshThick, "刷新").on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.op_error = None;
                        this.refresh(cx);
                    }),
                ),
            )
            .child(
                toolbar_btn("git-more-menu", Icon::Ellipsis, "更多操作").on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.open_more_menu(event.position, window, cx);
                    }),
                ),
            );

        let (ahead, behind, upstream) = self
            .branch_status
            .clone()
            .unwrap_or((0, 0, None));
        let show_publish = !syncing && upstream.is_none() && self.branch_name.is_some();

        let _ = (&active_repo_label, &branch_label, &branch_tooltip);
        let repo_select = self.repo_select.clone();
        let branch_select = self.branch_select.clone();
        let context_row = div()
            .id("git-context-row")
            .w_full()
            .px(px(8.0))
            .pb(px(6.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .when(is_multi_repo, |this| {
                this.when_some(repo_select, |this, select| {
                    this.child(
                        div()
                            .id("git-repo-picker")
                            .flex_none()
                            .max_w(px(110.0))
                            .min_w_0()
                            .child(select),
                    )
                })
            })
            .child(
                div()
                    .id("git-branch-pill")
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .when_some(branch_select, |this, select| this.child(select)),
            )
            .when(syncing, |this| {
                this.child(
                    div()
                        .flex_none()
                        .h(px(24.0))
                        .px(px(6.0))
                        .rounded(px(6.0))
                        .bg(theme.text.opacity(0.05))
                        .flex()
                        .items_center()
                        .text_xs()
                        .text_color(theme.text_subtle)
                        .child("同步中…"),
                )
            })
            .when(!syncing && behind > 0, |this| {
                let up_tip = upstream
                    .as_deref()
                    .map(|u| format!("从 {u} 拉取 {behind} 个提交（git pull）"))
                    .unwrap_or_else(|| format!("拉取 {behind} 个提交（git pull）"));
                this.child(
                    div()
                        .id("git-sync-pull")
                        .flex_none()
                        .h(px(24.0))
                        .px(px(7.0))
                        .rounded(px(6.0))
                        .bg(theme.text.opacity(0.06))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.text.opacity(0.11)).text_color(theme.text))
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_muted)
                        .tooltip(Tooltip::text(up_tip))
                        .child(format!("↓{behind}"))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.pull(cx);
                            }),
                        ),
                )
            })
            .when(!syncing && ahead > 0, |this| {
                let up_tip = upstream
                    .as_deref()
                    .map(|u| format!("推送 {ahead} 个提交到 {u}（git push）"))
                    .unwrap_or_else(|| format!("推送 {ahead} 个提交（git push）"));
                this.child(
                    div()
                        .id("git-sync-push")
                        .flex_none()
                        .h(px(24.0))
                        .px(px(7.0))
                        .rounded(px(6.0))
                        .bg(theme.accent.opacity(0.14))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.accent.opacity(0.22)))
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.accent)
                        .tooltip(Tooltip::text(up_tip))
                        .child(format!("↑{ahead}"))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.push(cx);
                            }),
                        ),
                )
            })
            .when(show_publish, |this| {
                this.child(
                    div()
                        .id("git-sync-publish")
                        .flex_none()
                        .h(px(24.0))
                        .px(px(7.0))
                        .rounded(px(6.0))
                        .bg(theme.accent.opacity(0.14))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.accent.opacity(0.22)))
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.accent)
                        .tooltip(Tooltip::text("发布当前分支到远端（git push -u origin HEAD）"))
                        .child("发布")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.push(cx);
                            }),
                        ),
                )
            });

        let in_progress_banner = in_progress_op.map(|op| {
            div()
                .mx(px(8.0))
                .mb(px(6.0))
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .bg(theme.warning_background)
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.warning)
                        .child(format!("正在进行{}", op.label())),
                )
                .child(
                    div()
                        .id("git-abort-in-progress")
                        .flex_none()
                        .h(px(20.0))
                        .px(px(8.0))
                        .rounded(px(5.0))
                        .bg(theme.warning.opacity(0.18))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.warning.opacity(0.28)))
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.warning)
                        .child("中止")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.abort_in_progress_op(op, window, cx);
                            }),
                        ),
                )
        });

        let new_branch_epoch = self.new_branch_epoch;
        let new_branch_bar = self.creating_branch.then(|| {
            let editor = self.new_branch_editor.clone();
            div()
                .mx(px(8.0))
                .mb(px(6.0))
                .p(px(6.0))
                .rounded(px(8.0))
                .bg(theme.elevated_background.opacity(0.75))
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h(px(24.0))
                        .px(px(7.0))
                        .rounded(px(6.0))
                        .bg(theme.panel_background.opacity(0.85))
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .when_some(editor, |this, ed| this.child(EditorInput::new(&ed))),
                )
                .child(
                    div()
                        .id("git-new-branch-confirm")
                        .flex_none()
                        .h(px(22.0))
                        .px(px(8.0))
                        .rounded(px(6.0))
                        .bg(theme.accent)
                        .text_color(theme.accent_foreground)
                        .flex()
                        .items_center()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .cursor_pointer()
                        .child("创建")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.submit_new_branch(cx);
                            }),
                        ),
                )
                .child(
                    div()
                        .id("git-new-branch-cancel")
                        .flex_none()
                        .w(px(20.0))
                        .h(px(20.0))
                        .rounded(px(5.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.text.opacity(0.08)))
                        .text_xs()
                        .text_color(theme.text_muted)
                        .child("×")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.cancel_new_branch(cx);
                            }),
                        ),
                )
                .with_animation(
                    ("git-new-branch-bar", new_branch_epoch),
                    gpui::Animation::new(Duration::from_millis(150)).with_easing(gpui::ease_in_out),
                    |this, delta| {
                        this.opacity(0.2 + 0.8 * delta)
                            .mt(px(-6.0 * (1.0 - delta)))
                    },
                )
        });

        let tab_btn = |tab: GitPanelTab, label: String, count: Option<usize>| {
            let active = active_tab == tab;
            div()
                .id(format!("git-subtab-{tab:?}"))
                .flex_1()
                .min_w_0()
                .h(px(22.0))
                .px(px(4.0))
                .rounded(px(5.0))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(3.0))
                .cursor_pointer()
                .text_xs()
                .font_weight(if active {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(if active { theme.text } else { theme.text_muted })
                .when(active, |this| this.bg(theme.elevated_background))
                .when(!active, |this| {
                    this.hover(|s| s.text_color(theme.text))
                })
                .child(
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .child(label),
                )
                .when_some(count.filter(|&c| c > 0), |this, c| {
                    this.child(
                        div()
                            .flex_none()
                            .text_color(if active {
                                theme.accent
                            } else {
                                theme.text_subtle
                            })
                            .child(c.to_string()),
                    )
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.switch_tab(tab, cx);
                    }),
                )
        };

        let tab_strip = div()
            .mx(px(8.0))
            .mb(px(6.0))
            .p(px(2.0))
            .rounded(px(7.0))
            .bg(theme.text.opacity(0.06))
            .flex()
            .items_center()
            .gap(px(2.0))
            .child(tab_btn(
                GitPanelTab::Changes,
                "更改".to_string(),
                Some(change_count),
            ))
            .child(tab_btn(GitPanelTab::History, "历史".to_string(), None))
            .child(tab_btn(
                GitPanelTab::Stash,
                "贮藏".to_string(),
                Some(stash_count),
            ))
            .child(tab_btn(
                GitPanelTab::Worktrees,
                "工作树".to_string(),
                (worktree_count > 1).then_some(worktree_count),
            ));

        div()
            .w_full()
            .flex_none()
            .flex()
            .flex_col()
            .child(toolbar_row)
            .child(context_row)
            .when_some(in_progress_banner, |this, banner| this.child(banner))
            .when_some(new_branch_bar, |this, bar| this.child(bar))
            .child(tab_strip)
    }

    /// 「历史」子标签：提交列表（uniform_list）+ 底部选中提交的变更文件抽屉。
    fn render_history_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let op_error = self.op_error.clone();
        let selected_hash = self.selected_commit_hash.clone();
        let selected_pair = selected_hash
            .as_ref()
            .map(|h| (h.clone(), h.chars().take(7).collect::<String>()));
        let selected_files = self.selected_commit_files.clone();
        let loading_files = self.loading_commit_files;

        let list_area: gpui::AnyElement = if self.history_loading && self.commits.is_empty() {
            div()
                .w_full()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.text_subtle)
                .child("加载提交历史…")
                .into_any_element()
        } else if self.commits.is_empty() {
            div()
                .w_full()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .px(px(16.0))
                .child(
                    div()
                        .w(px(36.0))
                        .h(px(36.0))
                        .rounded(px(10.0))
                        .bg(theme.text.opacity(0.05))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .size(px(16.0))
                                .text_color(theme.text_muted)
                                .path(Icon::Git.path()),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("暂无提交记录"),
                )
                .into_any_element()
        } else {
            let count = self.commits.len();
            let scroll_handle = self.history_scroll_handle.clone();
            uniform_list(
                "git-history-list",
                count,
                cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                    let theme = cx.theme().ui;
                    range
                        .map(|ix| {
                            let Some(commit) = this.commits.get(ix).cloned() else {
                                return div().h(px(HISTORY_ROW_HEIGHT)).into_any_element();
                            };
                            let is_selected =
                                this.selected_commit_hash.as_deref() == Some(commit.hash.as_str());
                            let is_head = ix == 0;
                            let hash_for_click = commit.hash.clone();
                            let commit_for_menu = commit.clone();
                            let first_ref = commit.refs.first().cloned();
                            let meta = format!("{} · {}", commit.author, commit.relative_time);

                            div()
                                .id(("git-commit-row", ix))
                                .w_full()
                                .h(px(HISTORY_ROW_HEIGHT))
                                .px(px(6.0))
                                .py(px(2.0))
                                .cursor_pointer()
                                .tooltip(Tooltip::text(format!(
                                    "{} — {}\n{} · {}",
                                    commit.short_hash, commit.subject, commit.author, commit.relative_time
                                )))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        this.select_commit(hash_for_click.clone(), cx);
                                    }),
                                )
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(
                                        move |this, event: &gpui::MouseDownEvent, window, cx| {
                                            cx.stop_propagation();
                                            this.open_commit_context_menu(
                                                &commit_for_menu,
                                                event.position,
                                                window,
                                                cx,
                                            );
                                        },
                                    ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .h_full()
                                        .px(px(8.0))
                                        .rounded(px(7.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .bg(if is_selected {
                                            theme.accent.opacity(0.14)
                                        } else {
                                            theme.elevated_background.opacity(0.0)
                                        })
                                        .hover(|s| {
                                            if is_selected {
                                                s
                                            } else {
                                                s.bg(theme.text.opacity(0.06))
                                            }
                                        })
                                        .child(
                                            div()
                                                .flex_none()
                                                .w(px(6.0))
                                                .h(px(6.0))
                                                .rounded_full()
                                                .bg(if is_selected || is_head {
                                                    theme.accent
                                                } else {
                                                    theme.text_subtle.opacity(0.45)
                                                }),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .justify_center()
                                                .gap(px(2.0))
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(6.0))
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .overflow_hidden()
                                                                .whitespace_nowrap()
                                                                .truncate()
                                                                .text_xs()
                                                                .font_weight(if is_selected {
                                                                    gpui::FontWeight::SEMIBOLD
                                                                } else {
                                                                    gpui::FontWeight::MEDIUM
                                                                })
                                                                .text_color(theme.text)
                                                                .child(commit.subject),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_none()
                                                                .px(px(5.0))
                                                                .h(px(16.0))
                                                                .rounded(px(4.0))
                                                                .bg(if is_selected {
                                                                    theme.accent.opacity(0.16)
                                                                } else {
                                                                    theme.text.opacity(0.06)
                                                                })
                                                                .flex()
                                                                .items_center()
                                                                .text_xs()
                                                                .text_color(if is_selected {
                                                                    theme.accent
                                                                } else {
                                                                    theme.text_muted
                                                                })
                                                                .child(commit.short_hash),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(5.0))
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .overflow_hidden()
                                                                .whitespace_nowrap()
                                                                .truncate()
                                                                .text_xs()
                                                                .text_color(theme.text_subtle)
                                                                .child(meta),
                                                        )
                                                        .when_some(first_ref, |this, r| {
                                                            this.child(
                                                                div()
                                                                    .flex_none()
                                                                    .max_w(px(90.0))
                                                                    .px(px(5.0))
                                                                    .h(px(16.0))
                                                                    .rounded(px(4.0))
                                                                    .bg(theme.accent.opacity(0.14))
                                                                    .flex()
                                                                    .items_center()
                                                                    .overflow_hidden()
                                                                    .whitespace_nowrap()
                                                                    .truncate()
                                                                    .text_xs()
                                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                                    .text_color(theme.accent)
                                                                    .child(r),
                                                            )
                                                        }),
                                                ),
                                        ),
                                )
                                .into_any_element()
                        })
                        .collect()
                }),
            )
            .with_sizing_behavior(gpui::ListSizingBehavior::Infer)
            .track_scroll(&scroll_handle)
            .flex_1()
            .min_h_0()
            .into_any_element()
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .when_some(op_error, |this, err| {
                this.child(
                    div()
                        .mx(px(8.0))
                        .mt(px(6.0))
                        .rounded(px(6.0))
                        .px(px(8.0))
                        .py(px(5.0))
                        .bg(theme.error_background)
                        .text_xs()
                        .text_color(theme.error)
                        .child(err),
                )
            })
            .child(list_area)
            .when_some(selected_pair, |this, (full_hash, short)| {
                let file_count = selected_files.len();
                let drawer_epoch = self.commit_drawer_epoch;
                this.child(
                    div()
                        .flex_none()
                        .mx(px(8.0))
                        .mb(px(8.0))
                        .mt(px(4.0))
                        .max_h(px(188.0))
                        .rounded(px(8.0))
                        .bg(theme.elevated_background.opacity(0.65))
                        .flex()
                        .flex_col()
                        .with_animation(
                            ("git-commit-drawer", drawer_epoch),
                            gpui::Animation::new(Duration::from_millis(160))
                                .with_easing(gpui::ease_in_out),
                            |this, delta| {
                                this.opacity(0.2 + 0.8 * delta)
                                    .mt(px(4.0 + 8.0 * (1.0 - delta)))
                            },
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(26.0))
                                .px(px(8.0))
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text_muted)
                                        .child(format!("提交 {short} 变更文件 ({file_count})")),
                                )
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .id("git-close-commit-detail")
                                        .w(px(18.0))
                                        .h(px(18.0))
                                        .rounded(px(5.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.text.opacity(0.08)))
                                        .text_xs()
                                        .text_color(theme.text_muted)
                                        .child("×")
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.selected_commit_hash = None;
                                                this.selected_commit_files.clear();
                                                cx.notify();
                                            }),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("git-commit-files-scroll")
                                .w_full()
                                .flex_1()
                                .overflow_y_scroll()
                                .px(px(4.0))
                                .pb(px(4.0))
                                .when(loading_files, |this| {
                                    this.child(
                                        div()
                                            .px(px(8.0))
                                            .py(px(6.0))
                                            .text_xs()
                                            .text_color(theme.text_subtle)
                                            .child("加载中…"),
                                    )
                                })
                                .when(!loading_files, |this| {
                                    this.children(selected_files.into_iter().enumerate().map(
                                        |(i, f)| {
                                            let badge_color = match f.status {
                                                'A' => theme.status_added,
                                                'D' => theme.status_deleted,
                                                _ => theme.status_modified,
                                            };
                                            let file_icon =
                                                file_icon_or_default(std::path::Path::new(&f.path));
                                            let diff_path = f.path.clone();
                                            let open_path = f.path.clone();
                                            let hash_for_diff = full_hash.clone();
                                            let short_for_diff = short.clone();
                                            div()
                                                .id(("git-commit-file", i))
                                                .w_full()
                                                .h(px(24.0))
                                                .px(px(6.0))
                                                .rounded(px(5.0))
                                                .flex()
                                                .items_center()
                                                .gap(px(5.0))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.text.opacity(0.07)))
                                                .tooltip(Tooltip::text(format!(
                                                    "点击查看提交差异 · {}",
                                                    f.path
                                                )))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.open_commit_file_diff(
                                                            &hash_for_diff,
                                                            &short_for_diff,
                                                            &diff_path,
                                                            cx,
                                                        );
                                                    }),
                                                )
                                                .child(
                                                    svg()
                                                        .size(px(14.0))
                                                        .flex_none()
                                                        .text_color(theme.text_muted)
                                                        .path(file_icon.path()),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .truncate()
                                                        .text_xs()
                                                        .text_color(theme.text)
                                                        .child(f.path),
                                                )
                                                .child(
                                                    div()
                                                        .id(("git-commit-file-open", i))
                                                        .flex_none()
                                                        .w(px(18.0))
                                                        .h(px(18.0))
                                                        .rounded(px(4.0))
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .cursor_pointer()
                                                        .hover(|s| s.bg(theme.text.opacity(0.1)))
                                                        .tooltip(Tooltip::text("打开工作区文件"))
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.open_commit_file(
                                                                    &open_path,
                                                                    cx,
                                                                );
                                                            }),
                                                        )
                                                        .child(
                                                            svg()
                                                                .size(px(11.0))
                                                                .text_color(theme.text_muted)
                                                                .path(Icon::GoToFile.path()),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .flex_none()
                                                        .w(px(16.0))
                                                        .h(px(16.0))
                                                        .rounded(px(4.0))
                                                        .bg(badge_color.opacity(0.14))
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .text_xs()
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(badge_color)
                                                        .child(f.status.to_string()),
                                                )
                                        },
                                    ))
                                }),
                        ),
                )
            })
    }

    /// 「贮藏」子标签：顶部一键贮藏栏 + 贮藏列表（悬停支持 Apply / Pop / Drop）。
    fn render_stash_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let op_error = self.op_error.clone();
        let has_changes = !self.file_entries.is_empty();

        let top_bar = div()
            .w_full()
            .px(px(8.0))
            .py(px(4.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id("git-stash-push-btn")
                    .h(px(24.0))
                    .px(px(9.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .text_xs()
                    .bg(if has_changes {
                        theme.text.opacity(0.07)
                    } else {
                        theme.text.opacity(0.03)
                    })
                    .text_color(if has_changes {
                        theme.text
                    } else {
                        theme.text_subtle
                    })
                    .when(has_changes, |this| {
                        this.cursor_pointer()
                            .hover(|s| s.bg(theme.accent).text_color(theme.accent_foreground))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.stash_push(cx);
                                }),
                            )
                    })
                    .child("贮藏当前更改"),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(theme.text_subtle)
                    .child(format!("共 {} 项", self.stashes.len())),
            );

        let list_area: gpui::AnyElement = if self.stashes.is_empty() {
            div()
                .w_full()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .px(px(16.0))
                .child(
                    div()
                        .w(px(36.0))
                        .h(px(36.0))
                        .rounded(px(10.0))
                        .bg(theme.text.opacity(0.05))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .size(px(16.0))
                                .text_color(theme.text_muted)
                                .path(Icon::Stack.path()),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("没有贮藏记录"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.text_subtle)
                        .child("可将当前未提交更改暂存到贮藏栈"),
                )
                .into_any_element()
        } else {
            let count = self.stashes.len();
            let scroll_handle = self.stash_scroll_handle.clone();
            uniform_list(
                "git-stash-list",
                count,
                cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                    let theme = cx.theme().ui;
                    range
                        .map(|ix| {
                            let Some(stash) = this.stashes.get(ix).cloned() else {
                                return div().h(px(STASH_ROW_HEIGHT)).into_any_element();
                            };
                            let is_hovered =
                                this.hovered_stash.as_deref() == Some(stash.reference.as_str());
                            let ref_hover = stash.reference.clone();
                            let ref_apply = stash.reference.clone();
                            let ref_pop = stash.reference.clone();
                            let ref_drop = stash.reference.clone();

                            let stash_btn = |id: String, icon: Icon, tip: &'static str, danger: bool| {
                                div()
                                    .id(id)
                                    .flex_none()
                                    .w(px(22.0))
                                    .h(px(22.0))
                                    .rounded(px(5.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(move |s| {
                                        if danger {
                                            s.bg(theme.error_background)
                                        } else {
                                            s.bg(theme.text.opacity(0.10))
                                        }
                                    })
                                    .tooltip(Tooltip::text(tip))
                                    .child(
                                        svg()
                                            .size(px(12.0))
                                            .text_color(if danger {
                                                theme.error
                                            } else {
                                                theme.text.opacity(0.82)
                                            })
                                            .path(icon.path()),
                                    )
                            };

                            div()
                                .id(("git-stash-row", ix))
                                .w_full()
                                .h(px(STASH_ROW_HEIGHT))
                                .px(px(6.0))
                                .py(px(2.0))
                                .tooltip(Tooltip::text(format!(
                                    "{}\n{} ({})",
                                    stash.reference, stash.message, stash.relative_time
                                )))
                                .on_hover(cx.listener(move |this, hovered, _, cx| {
                                    if *hovered {
                                        this.hovered_stash = Some(ref_hover.clone());
                                    } else if this.hovered_stash.as_deref()
                                        == Some(ref_hover.as_str())
                                    {
                                        this.hovered_stash = None;
                                    }
                                    cx.notify();
                                }))
                                .child(
                                    div()
                                        .w_full()
                                        .h_full()
                                        .px(px(8.0))
                                        .rounded(px(7.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(7.0))
                                        .bg(if is_hovered {
                                            theme.text.opacity(0.06)
                                        } else {
                                            theme.elevated_background.opacity(0.0)
                                        })
                                        .child(
                                            svg()
                                                .size(px(13.0))
                                                .flex_none()
                                                .text_color(theme.text_muted)
                                                .path(Icon::Stack.path()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .justify_center()
                                                .gap(px(2.0))
                                                .child(
                                                    div()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .truncate()
                                                        .text_xs()
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(theme.text)
                                                        .child(stash.message),
                                                )
                                                .child(
                                                    div()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .truncate()
                                                        .text_xs()
                                                        .text_color(theme.text_subtle)
                                                        .child(format!(
                                                            "{} · {}",
                                                            stash.reference, stash.relative_time
                                                        )),
                                                ),
                                        )
                                        .when(is_hovered, |this| {
                                            this.child(
                                                div()
                                                    .flex_none()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(2.0))
                                                    .child(
                                                        stash_btn(
                                                            format!("git-stash-apply-{ix}"),
                                                            Icon::Check,
                                                            "应用贮藏（保留记录）",
                                                            false,
                                                        )
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.stash_apply(&ref_apply, cx);
                                                            }),
                                                        ),
                                                    )
                                                    .child(
                                                        stash_btn(
                                                            format!("git-stash-pop-{ix}"),
                                                            Icon::GoToFile,
                                                            "弹出贮藏（应用并删除）",
                                                            false,
                                                        )
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.stash_pop_ref(&ref_pop, cx);
                                                            }),
                                                        ),
                                                    )
                                                    .child(
                                                        stash_btn(
                                                            format!("git-stash-drop-{ix}"),
                                                            Icon::Trash,
                                                            "删除贮藏",
                                                            true,
                                                        )
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(
                                                                move |this, _, window, cx| {
                                                                    cx.stop_propagation();
                                                                    this.stash_drop(
                                                                        &ref_drop, window, cx,
                                                                    );
                                                                },
                                                            ),
                                                        ),
                                                    ),
                                            )
                                        }),
                                )
                                .into_any_element()
                        })
                        .collect()
                }),
            )
            .with_sizing_behavior(gpui::ListSizingBehavior::Infer)
            .track_scroll(&scroll_handle)
            .flex_1()
            .min_h_0()
            .into_any_element()
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(top_bar)
            .when_some(op_error, |this, err| {
                this.child(
                    div()
                        .mx(px(8.0))
                        .mt(px(6.0))
                        .rounded(px(6.0))
                        .px(px(8.0))
                        .py(px(5.0))
                        .bg(theme.error_background)
                        .text_xs()
                        .text_color(theme.error)
                        .child(err),
                )
            })
            .child(list_area)
    }

    /// 「工作树」子标签：顶部一键新建栏 + 工作树列表（点击切换、悬停移除）。
    fn render_worktrees_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let op_error = self.op_error.clone();
        let active_root = self.active_root.clone();
        let wt_count = self.worktrees.len();

        let top_bar = div()
            .w_full()
            .px(px(8.0))
            .py(px(4.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id("git-worktree-add-btn")
                    .h(px(24.0))
                    .px(px(9.0))
                    .rounded(px(6.0))
                    .bg(theme.text.opacity(0.07))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .text_xs()
                    .text_color(theme.text)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.text.opacity(0.12)))
                    .child(
                        svg()
                            .size(px(11.0))
                            .text_color(theme.text_muted)
                            .path(Icon::PlusThick.path()),
                    )
                    .child("新建工作树")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.start_new_worktree(window, cx);
                        }),
                    ),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(theme.text_subtle)
                    .child(format!("{wt_count} 个工作树")),
            );

        let new_worktree_epoch = self.new_worktree_epoch;
        let create_bar = self.creating_worktree.then(|| {
            let editor = self.new_worktree_editor.clone();
            div()
                .mx(px(8.0))
                .mb(px(6.0))
                .p(px(6.0))
                .rounded(px(8.0))
                .bg(theme.elevated_background.opacity(0.75))
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h(px(24.0))
                        .px(px(7.0))
                        .rounded(px(6.0))
                        .bg(theme.panel_background.opacity(0.85))
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .when_some(editor, |this, ed| this.child(EditorInput::new(&ed))),
                )
                .child(
                    div()
                        .id("git-new-worktree-confirm")
                        .flex_none()
                        .h(px(22.0))
                        .px(px(8.0))
                        .rounded(px(6.0))
                        .bg(theme.accent)
                        .text_color(theme.accent_foreground)
                        .flex()
                        .items_center()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .cursor_pointer()
                        .child("创建")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.submit_new_worktree(cx);
                            }),
                        ),
                )
                .child(
                    div()
                        .id("git-new-worktree-cancel")
                        .flex_none()
                        .w(px(20.0))
                        .h(px(20.0))
                        .rounded(px(5.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.text.opacity(0.08)))
                        .text_xs()
                        .text_color(theme.text_muted)
                        .child("×")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.cancel_new_worktree(cx);
                            }),
                        ),
                )
                .with_animation(
                    ("git-new-worktree-bar", new_worktree_epoch),
                    gpui::Animation::new(Duration::from_millis(150)).with_easing(gpui::ease_in_out),
                    |this, delta| {
                        this.opacity(0.2 + 0.8 * delta)
                            .mt(px(-6.0 * (1.0 - delta)))
                    },
                )
        });

        let list_area: gpui::AnyElement = if self.worktree_loading && self.worktrees.is_empty() {
            div()
                .w_full()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.text_subtle)
                .child("加载工作树…")
                .into_any_element()
        } else if self.worktrees.is_empty() {
            div()
                .w_full()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .px(px(16.0))
                .child(
                    div()
                        .w(px(36.0))
                        .h(px(36.0))
                        .rounded(px(10.0))
                        .bg(theme.text.opacity(0.05))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .size(px(16.0))
                                .text_color(theme.text_muted)
                                .path(Icon::Git.path()),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("暂无工作树"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.text_subtle)
                        .child("点击上方「新建工作树」并行检出分支"),
                )
                .into_any_element()
        } else {
            let count = self.worktrees.len();
            let scroll = self.worktree_scroll_handle.clone();
            uniform_list(
                "git-worktree-list",
                count,
                cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                    let theme = cx.theme().ui;
                    range
                        .map(|ix| {
                            let Some(wt) = this.worktrees.get(ix).cloned() else {
                                return div().h(px(WORKTREE_ROW_HEIGHT)).into_any_element();
                            };
                            let norm = wt.path.trim_end_matches(['/', '\\']).to_string();
                            let is_active = active_root.as_deref() == Some(norm.as_str());
                            let is_hovered =
                                this.hovered_worktree.as_deref() == Some(wt.path.as_str());
                            let title = wt.branch.clone().unwrap_or_else(|| {
                                let short: String = wt.head.chars().take(7).collect();
                                if wt.is_bare {
                                    "裸仓库 (bare)".to_string()
                                } else {
                                    format!("分离头指针 ({short})")
                                }
                            });
                            let dir_name = std::path::Path::new(&wt.path)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or(&wt.path)
                                .to_string();
                            let hover_path = wt.path.clone();
                            let click_path = wt.path.clone();
                            let remove_path = wt.path.clone();
                            let can_remove = !wt.is_main && !is_active;

                            div()
                                .id(("git-worktree-row", ix))
                                .w_full()
                                .h(px(WORKTREE_ROW_HEIGHT))
                                .px(px(6.0))
                                .py(px(2.0))
                                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                    if *hovered {
                                        this.hovered_worktree = Some(hover_path.clone());
                                    } else if this.hovered_worktree.as_deref()
                                        == Some(hover_path.as_str())
                                    {
                                        this.hovered_worktree = None;
                                    }
                                    cx.notify();
                                }))
                                .child(
                                    div()
                                        .id(("git-worktree-card", ix))
                                        .w_full()
                                        .h_full()
                                        .px(px(8.0))
                                        .rounded(px(7.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .cursor_pointer()
                                        .when(is_active, |d| d.bg(theme.accent.opacity(0.12)))
                                        .when(!is_active && is_hovered, |d| {
                                            d.bg(theme.text.opacity(0.06))
                                        })
                                        .tooltip(Tooltip::text(wt.path.clone()))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.switch_to_worktree(click_path.clone(), cx);
                                            }),
                                        )
                                        .child(
                                            svg()
                                                .size(px(13.0))
                                                .flex_none()
                                                .text_color(if is_active {
                                                    theme.accent
                                                } else {
                                                    theme.text_muted
                                                })
                                                .path(Icon::Git.path()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .justify_center()
                                                .gap(px(1.0))
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(4.0))
                                                        .child(
                                                            div()
                                                                .min_w_0()
                                                                .overflow_hidden()
                                                                .whitespace_nowrap()
                                                                .truncate()
                                                                .text_xs()
                                                                .font_weight(if is_active {
                                                                    gpui::FontWeight::SEMIBOLD
                                                                } else {
                                                                    gpui::FontWeight::MEDIUM
                                                                })
                                                                .text_color(theme.text)
                                                                .child(title),
                                                        )
                                                        .when(wt.is_main, |d| {
                                                            d.child(
                                                                div()
                                                                    .flex_none()
                                                                    .px(px(4.0))
                                                                    .rounded(px(4.0))
                                                                    .bg(theme.text.opacity(0.08))
                                                                    .text_xs()
                                                                    .text_color(theme.text_muted)
                                                                    .child("主"),
                                                            )
                                                        })
                                                        .when(is_active, |d| {
                                                            d.child(
                                                                div()
                                                                    .flex_none()
                                                                    .px(px(4.0))
                                                                    .rounded(px(4.0))
                                                                    .bg(theme.accent.opacity(0.18))
                                                                    .text_xs()
                                                                    .text_color(theme.accent)
                                                                    .child("当前"),
                                                            )
                                                        })
                                                        .when(wt.is_locked, |d| {
                                                            d.child(
                                                                div()
                                                                    .flex_none()
                                                                    .px(px(4.0))
                                                                    .rounded(px(4.0))
                                                                    .bg(theme.warning_background)
                                                                    .text_xs()
                                                                    .text_color(theme.warning)
                                                                    .child("锁定"),
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .truncate()
                                                        .text_xs()
                                                        .text_color(theme.text_subtle)
                                                        .child(dir_name),
                                                ),
                                        )
                                        .when(is_hovered && can_remove, |d| {
                                            d.child(
                                                div()
                                                    .id(("git-worktree-rm", ix))
                                                    .flex_none()
                                                    .w(px(22.0))
                                                    .h(px(22.0))
                                                    .rounded(px(5.0))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme.error_background))
                                                    .tooltip(Tooltip::text("移除工作树"))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |this, _, window, cx| {
                                                            cx.stop_propagation();
                                                            this.remove_worktree(
                                                                remove_path.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        }),
                                                    )
                                                    .child(
                                                        svg()
                                                            .size(px(12.0))
                                                            .text_color(theme.error)
                                                            .path(Icon::Trash.path()),
                                                    ),
                                            )
                                        }),
                                )
                                .into_any_element()
                        })
                        .collect()
                }),
            )
            .with_sizing_behavior(gpui::ListSizingBehavior::Infer)
            .track_scroll(&scroll)
            .flex_1()
            .min_h_0()
            .into_any_element()
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(top_bar)
            .when_some(create_bar, |this, bar| this.child(bar))
            .when_some(op_error, |this, err| {
                this.child(
                    div()
                        .mx(px(8.0))
                        .mb(px(6.0))
                        .rounded(px(6.0))
                        .px(px(8.0))
                        .py(px(5.0))
                        .bg(theme.error_background)
                        .text_xs()
                        .text_color(theme.error)
                        .child(err),
                )
            })
            .child(list_area)
    }

    /// 底部提交卡片（macOS 柔和圆角卡片）：行内错误 + 无硬边框输入框 + 修正复选框 + 主题自适应分段提交按钮。
    fn render_commit_box(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let op_error = self.op_error.clone();
        let amend_checked = self.amend_checked;
        let committing = self.committing;
        let staged_count = self.staged_count();

        let commit_label = if committing {
            "提交中…".to_string()
        } else if amend_checked {
            "修正".to_string()
        } else if staged_count > 0 {
            format!("提交 ({staged_count})")
        } else {
            "提交".to_string()
        };

        div()
            .flex_none()
            .mx(px(8.0))
            .mb(px(8.0))
            .mt(px(4.0))
            .p(px(8.0))
            .rounded(px(10.0))
            .bg(theme.elevated_background.opacity(0.65))
            .flex()
            .flex_col()
            .gap(px(7.0))
            .when_some(op_error, |this, err| {
                this.child(
                    div()
                        .w_full()
                        .rounded(px(6.0))
                        .px(px(8.0))
                        .py(px(5.0))
                        .bg(theme.error_background)
                        .text_xs()
                        .text_color(theme.error)
                        .child(err),
                )
            })
            .child({
                if let Some(editor) = self.commit_editor.clone() {
                    div()
                        .w_full()
                        .min_h(px(50.0))
                        .overflow_hidden()
                        .rounded(px(7.0))
                        .bg(theme.panel_background.opacity(0.8))
                        .px(px(8.0))
                        .py(px(6.0))
                        .child(EditorInput::new(&editor))
                        .into_any_element()
                } else {
                    div()
                        .id("git-commit-placeholder")
                        .w_full()
                        .min_h(px(50.0))
                        .rounded(px(7.0))
                        .bg(theme.panel_background.opacity(0.8))
                        .px(px(8.0))
                        .py(px(6.0))
                        .cursor_text()
                        .text_sm()
                        .text_color(theme.text_subtle)
                        .child(self.commit_placeholder())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                this.ensure_commit_editor(window, cx);
                            }),
                        )
                        .into_any_element()
                }
            })
            // 底部操作行：左「修正」复选框，右「提交 ⌄」分段按钮。
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("git-amend-check")
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.amend_checked = !this.amend_checked;
                                    if this.amend_checked
                                        && this.commit_message(cx).trim().is_empty()
                                    {
                                        this.prefill_amend_message(cx);
                                    }
                                    cx.notify();
                                }),
                            )
                            .child(
                                div()
                                    .w(px(14.0))
                                    .h(px(14.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(4.0))
                                    .bg(if amend_checked {
                                        theme.accent
                                    } else {
                                        theme.text.opacity(0.1)
                                    })
                                    .when(amend_checked, |this| {
                                        this.child(
                                            svg()
                                                .size(px(10.0))
                                                .text_color(theme.accent_foreground)
                                                .path(Icon::Check.path()),
                                        )
                                    }),
                            )
                            .child(div().text_xs().text_color(theme.text_muted).child("修正")),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .flex_none()
                            .h(px(26.0))
                            .flex()
                            .flex_row()
                            .rounded(px(7.0))
                            .overflow_hidden()
                            .bg(if committing {
                                theme.text.opacity(0.08)
                            } else {
                                theme.accent
                            })
                            .text_color(if committing {
                                theme.text_subtle
                            } else {
                                theme.accent_foreground
                            })
                            .child(
                                div()
                                    .id("git-commit-button")
                                    .h_full()
                                    .px(px(12.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .when(!committing, |this| this.cursor_pointer())
                                    .child(commit_label)
                                    .when(!committing, |this| {
                                        this.on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.do_commit(CommitScope::Smart, cx);
                                            }),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .w(px(1.0))
                                    .h_full()
                                    .flex_none()
                                    .bg(theme.accent_foreground.opacity(0.25)),
                            )
                            .child(
                                div()
                                    .id("git-commit-menu")
                                    .w(px(24.0))
                                    .h_full()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .tooltip(Tooltip::text("提交选项"))
                                    .when(!committing, |this| {
                                        this.cursor_pointer()
                                            .hover(|s| s.bg(theme.text.opacity(0.12)))
                                    })
                                    .child(
                                        svg()
                                            .size(px(12.0))
                                            .text_color(theme.accent_foreground)
                                            .path(Icon::ChevronDownThick.path()),
                                    )
                                    .when(!committing, |this| {
                                        this.on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(
                                                |this, event: &gpui::MouseDownEvent, window, cx| {
                                                    cx.stop_propagation();
                                                    this.open_commit_menu(
                                                        event.position,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                            ),
                                        )
                                    }),
                            ),
                    ),
            )
    }

    /// 分组头：统一 `LIST_ROW_HEIGHT (24px)` 高度，避免 `uniform_list` 高度错位。
    fn render_header(
        &self,
        section: Section,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui::Div> {
        let theme = cx.theme().ui;
        let collapsed = self.collapsed.contains(&section);

        let count = self
            .file_entries
            .iter()
            .filter(|e| e.section == section)
            .count();

        let chevron_open = match &self.tree_motion {
            Some(m) if m.parent == index => m.reveal(),
            _ if !collapsed => 1.0,
            _ => 0.0,
        };
        let chevron = svg()
            .size(px(9.0))
            .flex_none()
            .text_color(theme.text_subtle.opacity(0.85))
            .path(Icon::ChevronRightThin.path())
            .with_transformation(gpui::Transformation::rotate(gpui::percentage(
                0.25 * chevron_open,
            )));

        let show_stage_all = section == Section::Changes
            && self
                .file_entries
                .iter()
                .any(|e| e.section == section && e.can_stage());
        let show_discard_all = section == Section::Changes
            && self
                .file_entries
                .iter()
                .any(|e| e.section == section && e.can_discard());
        let show_unstage_all = section == Section::Staged
            && self
                .file_entries
                .iter()
                .any(|e| e.section == section && e.can_unstage());

        let is_conflict = section == Section::Conflict;

        div()
            .id(format!("git-header-{section:?}"))
            .w_full()
            .h(px(LIST_ROW_HEIGHT))
            .px(px(6.0))
            .py(px(1.0))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.toggle_section(section, cx);
                }),
            )
            .child(
                div()
                    .w_full()
                    .h_full()
                    .px(px(6.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .hover(|s| s.bg(theme.text.opacity(0.05)))
                    .child(
                        div()
                            .w(px(14.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(chevron),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if is_conflict {
                                theme.status_conflict
                            } else {
                                theme.text_muted
                            })
                            .child(section.title()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(px(5.0))
                            .h(px(15.0))
                            .rounded(px(7.5))
                            .bg(if is_conflict {
                                theme.status_conflict.opacity(0.14)
                            } else {
                                theme.text.opacity(0.07)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(if is_conflict {
                                theme.status_conflict
                            } else {
                                theme.text_muted
                            })
                            .child(format!("{count}")),
                    )
                    .child(div().flex_1())
                    .when(show_discard_all, |this| {
                        this.child(
                            div()
                                .id(format!("git-discard-all-{section:?}"))
                                .flex_none()
                                .w(px(20.0))
                                .h(px(20.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.text.opacity(0.09)).text_color(theme.text))
                                .tooltip(Tooltip::text("放弃全部更改"))
                                .child(
                                    svg()
                                        .size(px(12.0))
                                        .text_color(theme.text.opacity(0.82))
                                        .path(Icon::DiscardThick.path()),
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.discard_all_in(section, window, cx);
                                    }),
                                ),
                        )
                    })
                    .when(show_stage_all, |this| {
                        this.child(
                            div()
                                .id(format!("git-stage-all-{section:?}"))
                                .flex_none()
                                .w(px(20.0))
                                .h(px(20.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.text.opacity(0.09)).text_color(theme.text))
                                .tooltip(Tooltip::text("暂存全部更改"))
                                .child(
                                    svg()
                                        .size(px(12.0))
                                        .text_color(theme.text.opacity(0.82))
                                        .path(Icon::PlusThick.path()),
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.stage_all_in(section, cx);
                                    }),
                                ),
                        )
                    })
                    .when(show_unstage_all, |this| {
                        this.child(
                            div()
                                .id(format!("git-unstage-all-{section:?}"))
                                .flex_none()
                                .w(px(20.0))
                                .h(px(20.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.text.opacity(0.09)).text_color(theme.text))
                                .tooltip(Tooltip::text("取消暂存全部更改"))
                                .child(
                                    svg()
                                        .size(px(12.0))
                                        .text_color(theme.text.opacity(0.82))
                                        .path(Icon::MinusThick.path()),
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.unstage_all_in(section, cx);
                                    }),
                                ),
                        )
                    }),
            )
    }

    /// 树形视图中的目录行（统一 `24px` 高度，支持折叠与目录级批量暂存/取消暂存/放弃）。
    fn render_dir_entry(
        &self,
        dir: &GitDirEntry,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui::Div> {
        let theme = cx.theme().ui;
        let section = dir.section;
        let path = dir.path.clone();
        let collapsed = self.collapsed_dirs.contains(&(section, path.clone()));
        let is_hovered =
            self.hovered_row == Some(HoveredRow::Dir(section, path.clone()));
        let indent = px(8.0 + dir.depth as f32 * TREE_INDENT_PX);
        let chevron_open = match &self.tree_motion {
            Some(m) if m.parent == index => m.reveal(),
            _ if !collapsed => 1.0,
            _ => 0.0,
        };
        let chevron = svg()
            .size(px(9.0))
            .flex_none()
            .text_color(theme.text_subtle.opacity(0.85))
            .path(Icon::ChevronRightThin.path())
            .with_transformation(gpui::Transformation::rotate(gpui::percentage(
                0.25 * chevron_open,
            )));

        let hover_path = path.clone();
        let toggle_path = path.clone();
        let can_stage = section == Section::Changes;
        let can_unstage = section == Section::Staged;

        let dir_action_btn = |id: String, icon: Icon, tip: &'static str| {
            div()
                .id(id)
                .flex_none()
                .w(px(20.0))
                .h(px(20.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .cursor_pointer()
                .hover(|s| s.bg(theme.text.opacity(0.10)).text_color(theme.text))
                .tooltip(Tooltip::text(tip))
                .child(
                    svg()
                        .size(px(12.0))
                        .text_color(theme.text.opacity(0.82))
                        .path(icon.path()),
                )
        };

        let outer = div()
            .id(format!("git-dir-{index}"))
            .w_full()
            .h(px(LIST_ROW_HEIGHT))
            .px(px(6.0))
            .py(px(1.0))
            .cursor_pointer()
            .tooltip(Tooltip::text(path.clone()))
            .on_hover(cx.listener(move |this, hovered, _, cx| {
                let target = HoveredRow::Dir(section, hover_path.clone());
                if *hovered {
                    this.hovered_row = Some(target);
                } else if this.hovered_row.as_ref() == Some(&target) {
                    this.hovered_row = None;
                }
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.toggle_dir(section, toggle_path.clone(), cx);
                }),
            );

        let inner = div()
                    .w_full()
                    .h_full()
                    .pl(indent)
                    .pr(px(5.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .bg(if is_hovered {
                        theme.text.opacity(0.06)
                    } else {
                        theme.elevated_background.opacity(0.0)
                    })
                    .child(chevron)
                    .child(
                        svg()
                            .size(px(13.0))
                            .flex_none()
                            .text_color(theme.text_muted)
                            .path(Icon::FolderOutline.path()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_xs()
                            .text_color(theme.text_muted)
                            .child(dir.label.clone()),
                    )
                    .when(!is_hovered, |this| {
                        this.child(
                            div()
                                .flex_none()
                                .px(px(5.0))
                                .h(px(15.0))
                                .rounded(px(7.5))
                                .bg(theme.text.opacity(0.06))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(theme.text_subtle)
                                .child(dir.file_count.to_string()),
                        )
                    })
                    .when(is_hovered, |this| {
                        this.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(2.0))
                                .when(can_stage, |this| {
                                    let p_discard = path.clone();
                                    let p_stage = path.clone();
                                    this.child(
                                        dir_action_btn(
                                            format!("git-dir-discard-{index}"),
                                            Icon::DiscardThick,
                                            "放弃目录下所有更改",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.discard_dir(section, &p_discard, window, cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        dir_action_btn(
                                            format!("git-dir-stage-{index}"),
                                            Icon::PlusThick,
                                            "暂存目录下所有更改",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.stage_dir(section, &p_stage, cx);
                                            }),
                                        ),
                                    )
                                })
                                .when(can_unstage, |this| {
                                    let p_unstage = path.clone();
                                    this.child(
                                        dir_action_btn(
                                            format!("git-dir-unstage-{index}"),
                                            Icon::MinusThick,
                                            "取消暂存目录下所有更改",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.unstage_dir(section, &p_unstage, cx);
                                            }),
                                        ),
                                    )
                                }),
                        )
                    });

        outer.child(inner)
    }

    /// 文件行：统一 `24px` 高度；树形视图按 depth 缩进，平铺视图内联弱化父目录；
    /// 紧凑增删统计（省略 0 侧且无定宽挤压文件名）；悬停/选中展示按分组限定的操作按钮。
    fn render_file_entry(
        &self,
        entry: &GitFileEntry,
        depth: usize,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui::Div> {
        let theme = cx.theme().ui;
        let section = entry.section;
        let path = entry.path.clone();
        let is_hovered =
            self.hovered_row == Some(HoveredRow::File(section, path.clone()));
        let is_selected = self.selected_key.as_ref() == Some(&(section, path.clone()));
        let badge_letter = entry.badge_letter();
        let badge_color = entry.badge_color(&theme);
        let entry_clone = entry.clone();
        let entry_for_menu = entry.clone();
        let show_actions = is_hovered || is_selected;

        let row_background = if is_selected {
            theme.accent.opacity(0.14)
        } else if is_hovered {
            theme.text.opacity(0.06)
        } else {
            theme.elevated_background.opacity(0.0)
        };
        let row_text = theme.text;

        let hover_path = path.clone();
        let file_icon = file_icon_or_default(std::path::Path::new(&path));
        let can_stage = entry.can_stage();
        let can_unstage = entry.can_unstage();
        let can_discard = entry.can_discard();
        let name = entry.file_name().to_string();
        let flat_parent_dir = (!self.tree_mode)
            .then(|| entry.parent_dir().map(str::to_string))
            .flatten();
        let diff_stat = self.diff_stat_for_entry(entry);
        let indent = if self.tree_mode {
            // 对齐目录标签起点（留出 chevron 宽度空间）
            px(16.0 + depth as f32 * TREE_INDENT_PX)
        } else {
            px(8.0)
        };

        let action_btn = |id: String, icon: Icon, tip: &'static str| {
            div()
                .id(id)
                .flex_none()
                .w(px(20.0))
                .h(px(20.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .cursor_pointer()
                .hover(|s| s.bg(theme.text.opacity(0.10)).text_color(theme.text))
                .tooltip(Tooltip::text(tip))
                .child(
                    svg()
                        .size(px(12.0))
                        .text_color(theme.text.opacity(0.82))
                        .path(icon.path()),
                )
        };

        let outer = div()
            .id(format!("git-entry-{index}"))
            .w_full()
            .h(px(LIST_ROW_HEIGHT))
            .px(px(6.0))
            .py(px(1.0))
            .cursor_pointer()
            .tooltip(Tooltip::text(path.clone()))
            .on_hover(cx.listener(move |this, hovered, _, cx| {
                let target = HoveredRow::File(section, hover_path.clone());
                if *hovered {
                    this.hovered_row = Some(target);
                    this.prefetch_diff(&hover_path, cx);
                } else if this.hovered_row.as_ref() == Some(&target) {
                    this.hovered_row = None;
                }
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.open_diff(&entry_clone, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.selected_key = Some((entry_for_menu.section, entry_for_menu.path.clone()));
                    this.open_context_menu_for_entry(&entry_for_menu, event.position, window, cx);
                    cx.notify();
                }),
            );

        let inner = div()
                    .w_full()
                    .h_full()
                    .pl(indent)
                    .pr(px(5.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .bg(row_background)
                    .child(
                        svg()
                            .size(px(14.0))
                            .flex_none()
                            .text_color(if is_selected {
                                theme.accent
                            } else {
                                theme.text_muted
                            })
                            .path(file_icon.path()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .overflow_hidden()
                            .child(
                                div()
                                    .when(flat_parent_dir.is_none(), |this| this.flex_1())
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(if is_selected {
                                        gpui::FontWeight::MEDIUM
                                    } else {
                                        gpui::FontWeight::NORMAL
                                    })
                                    .text_color(row_text)
                                    .child(name),
                            )
                            .when_some(flat_parent_dir, |this, dir| {
                                this.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .truncate()
                                        .text_xs()
                                        .text_color(theme.text_subtle)
                                        .child(dir),
                                )
                            }),
                    )
                    .when(!show_actions, |this| {
                        this.when_some(diff_stat, |this, stat| {
                            this.when(stat.added > 0 || stat.deleted > 0, |this| {
                                this.child(
                                    // 紧凑增删统计：省略 0 侧且不设固定宽度，避免窄侧栏挤压文件名。
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.0))
                                        .text_xs()
                                        .when(stat.added > 0, |this| {
                                            this.child(
                                                div()
                                                    .text_color(theme.status_added)
                                                    .child(format!("+{}", stat.added)),
                                            )
                                        })
                                        .when(stat.deleted > 0, |this| {
                                            this.child(
                                                div()
                                                    .text_color(theme.status_deleted)
                                                    .child(format!("-{}", stat.deleted)),
                                            )
                                        }),
                                )
                            })
                        })
                        .child(
                            div()
                                .flex_none()
                                .w(px(16.0))
                                .h(px(16.0))
                                .rounded(px(4.0))
                                .bg(badge_color.opacity(0.14))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(badge_color)
                                .child(badge_letter.to_string()),
                        )
                    })
                    .when(show_actions, |this| {
                        this.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(2.0))
                                .child(
                                    action_btn(
                                        format!("git-row-open-{index}"),
                                        Icon::GoToFile,
                                        "打开文件",
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener({
                                            let entry = entry.clone();
                                            move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.open_file(&entry, cx);
                                            }
                                        }),
                                    ),
                                )
                                .when(can_discard, |this| {
                                    let entry = entry.clone();
                                    this.child(
                                        action_btn(
                                            format!("git-row-discard-{index}"),
                                            Icon::DiscardThick,
                                            "放弃更改",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.discard_file(&entry, window, cx);
                                            }),
                                        ),
                                    )
                                })
                                .when(can_stage, |this| {
                                    let p = path.clone();
                                    this.child(
                                        action_btn(
                                            format!("git-row-stage-{index}"),
                                            Icon::PlusThick,
                                            "暂存更改",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.stage_file(&p, cx);
                                            }),
                                        ),
                                    )
                                })
                                .when(can_unstage, |this| {
                                    let p = path.clone();
                                    this.child(
                                        action_btn(
                                            format!("git-row-unstage-{index}"),
                                            Icon::MinusThick,
                                            "取消暂存更改",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.unstage_file(&p, cx);
                                            }),
                                        ),
                                    )
                                }),
                        )
                    });

        outer.child(inner)
    }
}

impl EventEmitter<GitPanelEvent> for GitPanel {}

crate::impl_focusable!(GitPanel);

impl Render for GitPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        self.sync_selects(window, cx);

        if self
            .tree_motion
            .as_ref()
            .is_some_and(|m| m.done() || m.parent >= self.entries.len())
        {
            self.tree_motion = None;
        }
        if self.tree_motion.is_some() {
            window.request_animation_frame();
        }

        if let Some(editor) = self.commit_editor.clone() {
            let want = self.commit_placeholder();
            if editor.read(cx).placeholder.as_ref() != want.as_str() {
                cx.update_entity(&editor, |s, cx| {
                    s.set_placeholder(want, window, cx);
                });
            }
        }

        if self.loading && self.entries.is_empty() && self.repo.is_none() {
            return div()
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.text_subtle)
                .child("加载中…")
                .into_any_element();
        }

        if self.repo.is_none() {
            let message = self
                .repo_error
                .clone()
                .unwrap_or_else(|| "当前文件夹不是 Git 仓库".to_string());
            let initializing = self.initializing;
            let op_error = self.op_error.clone();
            return div()
                .w_full()
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .px(px(20.0))
                .child(
                    div()
                        .w(px(40.0))
                        .h(px(40.0))
                        .rounded(px(11.0))
                        .bg(theme.text.opacity(0.05))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .size(px(18.0))
                                .text_color(theme.text_muted)
                                .path(Icon::Git.path()),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(message),
                )
                .when_some(op_error, |this, err| {
                    this.child(
                        div()
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .bg(theme.error_background)
                            .text_xs()
                            .text_color(theme.error)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .id("git-init-repo")
                        .mt(px(4.0))
                        .px(px(14.0))
                        .h(px(28.0))
                        .flex()
                        .items_center()
                        .rounded(px(7.0))
                        .bg(if initializing {
                            theme.text.opacity(0.08)
                        } else {
                            theme.accent
                        })
                        .text_color(if initializing {
                            theme.text_subtle
                        } else {
                            theme.accent_foreground
                        })
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .when(!initializing, |this| this.cursor_pointer())
                        .child(if initializing {
                            "初始化中…".to_string()
                        } else {
                            "初始化 Git 仓库".to_string()
                        })
                        .when(!initializing, |this| {
                            this.on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.init_repo(cx);
                                }),
                            )
                        }),
                )
                .child(
                    div()
                        .id("git-empty-refresh")
                        .px(px(12.0))
                        .h(px(24.0))
                        .flex()
                        .items_center()
                        .rounded(px(6.0))
                        .text_color(theme.text_muted)
                        .text_xs()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.text.opacity(0.07)).text_color(theme.text))
                        .child("重新检测")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                if let Some(p) = this.workspace_path.clone() {
                                    let (is_local, ssh, fs) = (
                                        this.is_local,
                                        this.ssh_config.clone(),
                                        this.filesystem.clone(),
                                    );
                                    this.workspace_path = None;
                                    this.set_workspace_path(p, is_local, ssh, fs, cx);
                                }
                            }),
                        ),
                )
                .into_any_element();
        }

        let menu_overlay = self.render_context_menu_overlay();

        let body: gpui::AnyElement = match self.active_tab {
            GitPanelTab::Changes => {
                let list_element: gpui::AnyElement = if self.entries.is_empty() {
                    let sync_hint =
                        match (self.branch_name.as_deref(), self.branch_status.as_ref()) {
                            (Some(branch), Some((ahead, behind, Some(_))))
                                if *ahead > 0 || *behind > 0 =>
                            {
                                format!("分支 {branch} · ↑{ahead} ↓{behind}")
                            }
                            (Some(branch), Some((0, 0, Some(_)))) => {
                                format!("分支 {branch} · 与上游同步")
                            }
                            (Some(branch), _) => format!("当前分支 {branch}"),
                            _ => "暂无未提交更改".to_string(),
                        };
                    div()
                        .w_full()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .px(px(16.0))
                        .child(
                            div()
                                .w(px(36.0))
                                .h(px(36.0))
                                .rounded(px(10.0))
                                .bg(theme.text.opacity(0.05))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    svg()
                                        .size(px(16.0))
                                        .text_color(theme.text_muted)
                                        .path(Icon::Check.path()),
                                ),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child("工作区干净"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.text_subtle)
                                .child(sync_hint),
                        )
                        .into_any_element()
                } else {
                    let entry_count = self.entries.len();
                    let removed_len = self.tree_motion.as_ref().map_or(0, |m| m.removed.len());
                    let total_rows = entry_count + removed_len;
                    let scroll_handle = self.scroll_handle.clone();

                    uniform_list(
                        "git-panel-list",
                        total_rows,
                        cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                            let render_entry = |this: &GitPanel, entry: &GitListEntry, ix: usize, cx: &mut Context<GitPanel>| -> gpui::AnyElement {
                                match entry {
                                    GitListEntry::Header(section) => {
                                        this.render_header(*section, ix, cx).into_any_element()
                                    }
                                    GitListEntry::Dir(dir) => {
                                        this.render_dir_entry(dir, ix, cx).into_any_element()
                                    }
                                    GitListEntry::File { entry, depth } => this
                                        .render_file_entry(entry, *depth, ix, cx)
                                        .into_any_element(),
                                }
                            };

                            let motion = this.tree_motion.clone();
                            let Some((block_start, block_end, reveal, hidden, removed)) = motion
                                .as_ref()
                                .map(|m| {
                                    let (s, e) = m.block();
                                    (s, e, m.reveal(), m.hidden(), m.removed.as_slice())
                                })
                            else {
                                return range
                                    .map(|ix| {
                                        let Some(entry) = this.entries.get(ix).cloned() else {
                                            return div().h(px(LIST_ROW_HEIGHT)).into_any_element();
                                        };
                                        render_entry(this, &entry, ix, cx)
                                    })
                                    .collect();
                            };

                            let total = this.entries.len() + removed.len();
                            let visible_h = reveal * (block_end - block_start) as f32 * LIST_ROW_HEIGHT;
                            let slot_entry = |this: &GitPanel, v: usize| -> Option<(GitListEntry, usize)> {
                                if !removed.is_empty() && v >= block_start {
                                    if v < block_end {
                                        Some((removed.get(v - block_start)?.clone(), v))
                                    } else {
                                        let real_ix = v - removed.len();
                                        Some((this.entries.get(real_ix)?.clone(), real_ix))
                                    }
                                } else {
                                    Some((this.entries.get(v)?.clone(), v))
                                }
                            };

                            let last_slot = range.end.saturating_sub(1);
                            let mut out = Vec::with_capacity(range.len());
                            for v in range.clone() {
                                let base = if let Some((entry, ix)) = slot_entry(this, v) {
                                    let row_el = render_entry(this, &entry, ix, cx);
                                    if (block_start..block_end).contains(&v) {
                                        let local_y = (v - block_start) as f32 * LIST_ROW_HEIGHT;
                                        let clip_h = (visible_h - local_y).clamp(0.0, LIST_ROW_HEIGHT);
                                        div()
                                            .w_full()
                                            .h(px(LIST_ROW_HEIGHT))
                                            .child(
                                                div()
                                                    .w_full()
                                                    .h(px(clip_h))
                                                    .overflow_hidden()
                                                    .child(row_el),
                                            )
                                            .into_any_element()
                                    } else if v >= block_end {
                                        div()
                                            .w_full()
                                            .h(px(LIST_ROW_HEIGHT))
                                            .relative()
                                            .child(
                                                div()
                                                    .absolute()
                                                    .left_0()
                                                    .right_0()
                                                    .top(px(-hidden))
                                                    .h(px(LIST_ROW_HEIGHT))
                                                    .child(row_el),
                                            )
                                            .into_any_element()
                                    } else {
                                        row_el
                                    }
                                } else {
                                    div().w_full().h(px(LIST_ROW_HEIGHT)).into_any_element()
                                };

                                if v == last_slot && hidden > 0.5 {
                                    let extra = (hidden / LIST_ROW_HEIGHT).ceil() as usize;
                                    let first_tail = range.end.max(block_end);
                                    let last_tail = (range.end + extra).min(total);
                                    if first_tail < last_tail {
                                        let mut wrapper = div()
                                            .w_full()
                                            .h(px(LIST_ROW_HEIGHT))
                                            .relative()
                                            .child(base);
                                        for tail_v in first_tail..last_tail {
                                            if let Some((entry, ix)) = slot_entry(this, tail_v) {
                                                let row_el = render_entry(this, &entry, ix, cx);
                                                let top_rel =
                                                    (tail_v as f32 - v as f32) * LIST_ROW_HEIGHT - hidden;
                                                wrapper = wrapper.child(
                                                    div()
                                                        .absolute()
                                                        .left_0()
                                                        .right_0()
                                                        .top(px(top_rel))
                                                        .h(px(LIST_ROW_HEIGHT))
                                                        .child(row_el),
                                                );
                                            }
                                        }
                                        out.push(wrapper.into_any_element());
                                        continue;
                                    }
                                }

                                out.push(base);
                            }
                            out
                        }),
                    )
                    .with_sizing_behavior(gpui::ListSizingBehavior::Infer)
                    .track_scroll(&scroll_handle)
                    .flex_1()
                    .min_h_0()
                    .into_any_element()
                };

                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .py(px(2.0))
                            .child(list_element),
                    )
                    .child(self.render_commit_box(cx))
                    .into_any_element()
            }
            GitPanelTab::History => self.render_history_tab(cx).into_any_element(),
            GitPanelTab::Stash => self.render_stash_tab(cx).into_any_element(),
            GitPanelTab::Worktrees => self.render_worktrees_tab(cx).into_any_element(),
        };

        let tab_anim_epoch = self.tab_anim_epoch;
        let slide_dir: f32 = if self.active_tab.order() >= self.prev_tab.order() {
            1.0
        } else {
            -1.0
        };
        let animated_body: gpui::AnyElement = if tab_anim_epoch > 0 {
            div()
                .id(("git-tab-body", tab_anim_epoch))
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(body)
                .with_animation(
                    ("git-tab-body-anim", tab_anim_epoch),
                    gpui::Animation::new(Duration::from_millis(160))
                        .with_easing(gpui::ease_in_out),
                    move |this, delta| {
                        this.opacity(0.25 + 0.75 * delta)
                            .ml(px(slide_dir * 10.0 * (1.0 - delta)))
                    },
                )
                .into_any_element()
        } else {
            body
        };

        div()
            .w_full()
            .h_full()
            .flex()
            .flex_col()
            .child(self.render_top_header(cx))
            .child(animated_body)
            .when_some(menu_overlay, |this, overlay| this.child(overlay))
            .into_any_element()
    }
}

/// 判断事件是否来自 git 内部的高频噪声路径。
fn is_git_noise_path(event: &FsChangeEvent) -> bool {
    let mut components = event.path.components();
    while let Some(component) = components.next() {
        if component.as_os_str() != ".git" {
            continue;
        }
        for rest in components.by_ref() {
            match rest.as_os_str().to_str() {
                Some("objects") | Some("logs") | Some("hooks") | Some("info") => return true,
                Some(name) if name.ends_with(".lock") || name.starts_with("tmp_") => {
                    return true;
                }
                _ => {}
            }
        }
        return false;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::git_status::{StatusCode, TrackedStatus};
    use crate::file_manager::watcher::FsChangeKind;

    fn event(path: &str) -> FsChangeEvent {
        FsChangeEvent::new(std::path::PathBuf::from(path), FsChangeKind::Modify)
    }

    #[test]
    fn git_state_signal_paths_are_not_noise() {
        assert!(!is_git_noise_path(&event("/repo/.git/index")));
        assert!(!is_git_noise_path(&event("/repo/.git/HEAD")));
        assert!(!is_git_noise_path(&event("/repo/.git/refs/heads/main")));
        assert!(!is_git_noise_path(&event("/repo/.git/COMMIT_EDITMSG")));
        assert!(!is_git_noise_path(&event("/repo/.git/MERGE_HEAD")));
    }

    #[test]
    fn git_high_frequency_paths_are_noise() {
        assert!(is_git_noise_path(&event("/repo/.git/objects/ab/cdef123")));
        assert!(is_git_noise_path(&event("/repo/.git/logs/HEAD")));
        assert!(is_git_noise_path(&event("/repo/.git/hooks/pre-commit")));
        assert!(is_git_noise_path(&event("/repo/.git/info/exclude")));
    }

    #[test]
    fn git_lock_and_temp_files_are_noise() {
        assert!(is_git_noise_path(&event("/repo/.git/index.lock")));
        assert!(is_git_noise_path(&event("/repo/.git/refs/heads/main.lock")));
        assert!(is_git_noise_path(&event("/repo/.git/tmp_obj_123")));
    }

    #[test]
    fn working_tree_and_non_git_paths_are_not_noise() {
        assert!(!is_git_noise_path(&event("/repo/src/main.rs")));
        assert!(!is_git_noise_path(&event("/other/project/file.txt")));
        assert!(!is_git_noise_path(&event("/repo/.git")));
        assert!(!is_git_noise_path(&event("/repo/github.md")));
    }

    #[gpui::test]
    fn git_panel_defers_git_file_watches_until_repo_confirmed(cx: &mut gpui::TestAppContext) {
        cx.update(crate::file_manager::watcher::init);
        let panel = cx.new(GitPanel::new);
        let mut config = SshConnectionConfig::local();
        config.host = "127.0.0.1".to_string();
        config.port = 9;
        let fs: Arc<dyn FileSystem> = Arc::new(
            crate::file_manager::filesystem::RemoteFileSystem::new(config.clone()),
        );
        panel.update(cx, |p, cx| {
            p.set_workspace_path(
                std::path::PathBuf::from("/root/sn105_workspace/docs"),
                false,
                Some(config),
                Some(fs),
                cx,
            );
        });
        panel.update(cx, |p, _| {
            assert!(
                p.remote_git_watched.is_empty(),
                "确认仓库前不得 watch .git 文件，实际: {:?}",
                p.remote_git_watched
            );
            assert_eq!(
                p.workspace_path.as_deref(),
                Some(std::path::Path::new("/root/sn105_workspace/docs"))
            );
        });
    }

    #[test]
    fn untracked_files_stage_not_unstage() {
        let entry = GitFileEntry {
            path: "new.txt".to_string(),
            status: FileStatus::Untracked,
            section: Section::Changes,
        };
        assert!(entry.can_stage());
        assert!(!entry.can_unstage());
        assert!(entry.should_stage());
        assert_eq!(entry.badge_letter(), 'U');
        assert_eq!(entry.file_name(), "new.txt");
        assert_eq!(entry.parent_dir(), None);
    }

    #[test]
    fn staged_file_unstages_not_stages() {
        let entry = GitFileEntry {
            path: "a.rs".to_string(),
            status: FileStatus::Tracked(TrackedStatus {
                index_status: StatusCode::Modified,
                worktree_status: StatusCode::Unmodified,
            }),
            section: Section::Staged,
        };
        assert_eq!(entry.status.staging(), StageStatus::Staged);
        assert!(!entry.can_stage());
        assert!(entry.can_unstage());
        assert!(!entry.should_stage());
    }

    #[test]
    fn file_name_and_dir_split() {
        let entry = GitFileEntry {
            path: "src/main.rs".to_string(),
            status: FileStatus::Untracked,
            section: Section::Changes,
        };
        assert_eq!(entry.file_name(), "main.rs");
        assert_eq!(entry.parent_dir(), Some("src"));
    }

    #[test]
    fn partially_staged_splits_into_both_sections_with_section_badges() {
        let status = FileStatus::Tracked(TrackedStatus {
            index_status: StatusCode::Added,
            worktree_status: StatusCode::Modified,
        });
        let raw = vec![StatusEntry {
            path: "src/lib.rs".to_string(),
            orig_path: None,
            status,
            section: Section::Changes,
        }];
        let expanded = expand_status_entries(&raw);
        assert_eq!(expanded.len(), 2);
        assert_eq!(expanded[0].section, Section::Staged);
        assert_eq!(expanded[0].badge_letter(), 'A');
        assert!(expanded[0].can_unstage());
        assert!(!expanded[0].can_stage());
        assert!(!expanded[0].can_discard());

        assert_eq!(expanded[1].section, Section::Changes);
        assert_eq!(expanded[1].badge_letter(), 'M');
        assert!(expanded[1].can_stage());
        assert!(!expanded[1].can_unstage());
        assert!(expanded[1].can_discard());
    }

    #[test]
    fn tree_view_compacts_single_child_dirs_and_respects_collapse() {
        let files = vec![
            GitFileEntry {
                path: "src/sidebar_view/git_panel.rs".to_string(),
                status: FileStatus::Untracked,
                section: Section::Changes,
            },
            GitFileEntry {
                path: "src/sidebar_view/file_tree.rs".to_string(),
                status: FileStatus::Untracked,
                section: Section::Changes,
            },
            GitFileEntry {
                path: "Cargo.toml".to_string(),
                status: FileStatus::Untracked,
                section: Section::Changes,
            },
        ];

        let mut collapsed = HashSet::new();
        let entries = build_section_entries(Section::Changes, &files, true, &collapsed);
        // 期望：压缩目录 `src/sidebar_view` (depth 0) → 2 个文件 (depth 1) → 根目录 `Cargo.toml` (depth 0)
        assert_eq!(entries.len(), 4);
        match &entries[0] {
            GitListEntry::Dir(d) => {
                assert_eq!(d.path, "src/sidebar_view");
                assert_eq!(d.label, "src/sidebar_view");
                assert_eq!(d.depth, 0);
                assert_eq!(d.file_count, 2);
            }
            other => panic!("expected compacted Dir, got {other:?}"),
        }
        match &entries[1] {
            GitListEntry::File { entry, depth } => {
                assert_eq!(entry.file_name(), "file_tree.rs");
                assert_eq!(*depth, 1);
            }
            other => panic!("expected File, got {other:?}"),
        }
        match &entries[3] {
            GitListEntry::File { entry, depth } => {
                assert_eq!(entry.file_name(), "Cargo.toml");
                assert_eq!(*depth, 0);
            }
            other => panic!("expected root File, got {other:?}"),
        }

        // 折叠 `src/sidebar_view` 后只剩目录行和根文件
        collapsed.insert((Section::Changes, "src/sidebar_view".to_string()));
        let collapsed_entries = build_section_entries(Section::Changes, &files, true, &collapsed);
        assert_eq!(collapsed_entries.len(), 2);
    }

    #[test]
    fn flat_view_emits_depth_zero_files_without_dirs() {
        let files = vec![GitFileEntry {
            path: "src/sidebar_view/git_panel.rs".to_string(),
            status: FileStatus::Untracked,
            section: Section::Changes,
        }];
        let entries = build_section_entries(Section::Changes, &files, false, &HashSet::new());
        assert_eq!(entries.len(), 1);
        match &entries[0] {
            GitListEntry::File { entry, depth } => {
                assert_eq!(entry.path, "src/sidebar_view/git_panel.rs");
                assert_eq!(*depth, 0);
            }
            other => panic!("expected File, got {other:?}"),
        }
    }

    #[test]
    fn resolve_untracked_path_uses_active_nested_repo_root() {
        let repo = GitRepository::at_root("/workspace/packages/subrepo".to_string(), None);
        let full = resolve_untracked_full_path(&repo, "src/new_file.rs");
        assert_eq!(
            full,
            std::path::PathBuf::from("/workspace/packages/subrepo/src/new_file.rs")
        );
    }

    struct WrapProbeHost {
        input: Entity<InputState>,
    }

    impl Render for WrapProbeHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            use crate::components::input::EditorInput;
            div().w(px(300.)).child(
                div()
                    .w_full()
                    .min_h(px(64.0))
                    .max_h(px(160.0))
                    .overflow_hidden()
                    .child(EditorInput::new(&self.input)),
            )
        }
    }

    #[gpui::test]
    fn commit_style_input_soft_wraps(cx: &mut gpui::TestAppContext) {
        use crate::components::input::InputState;

        cx.update(crate::theme::init);
        let long =
            "这是一段很长的提交信息应该在到达盒子右缘时自动折行而不是横向滚出视野 ".repeat(6);
        let window = cx.open_window(gpui::size(px(400.), px(200.)), |window, cx| {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .auto_grow(3, 6)
                    .placeholder("消息")
            });
            input.update(cx, |state, cx| state.set_text(long.clone(), cx));
            WrapProbeHost { input }
        });
        let handle: gpui::AnyWindowHandle = window.into();
        let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
        cx.run_until_parked();

        let wrap_rows = cx.cx.update(|cx| {
            window
                .read_with(cx, |host, cx| {
                    host.input.read(cx).display_map.wrap_row_count()
                })
                .unwrap_or(0)
        });
        assert!(
            wrap_rows > 1,
            "单行长文本在 300px 盒子里必须折成多行，实际 wrap 行数={wrap_rows}"
        );

        let handle = cx.cx.update(|cx| {
            window
                .read_with(cx, |host: &WrapProbeHost, cx| {
                    host.input.read(cx).focus_handle.clone()
                })
                .unwrap()
        });
        cx.update(|w, cx| {
            w.focus(&handle, cx);
        });
        cx.run_until_parked();
        cx.simulate_input("第一行提交信息 ");
        cx.simulate_input(&"很长的补充说明 ".repeat(10));
        cx.run_until_parked();
        let (typed_text, typed_wraps) = cx.cx.update(|cx| {
            window
                .read_with(cx, |host: &WrapProbeHost, cx| {
                    let state = host.input.read(cx);
                    (
                        state.value().to_string(),
                        state.display_map.wrap_row_count(),
                    )
                })
                .unwrap_or_default()
        });
        assert!(
            typed_text.contains("补充说明"),
            "打字必须进入输入框，实际={typed_text:?}"
        );
        assert!(
            typed_wraps > 1,
            "打字输入的长文本必须折行，实际 wrap 行数={typed_wraps}"
        );

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let after_enter = cx.cx.update(|cx| {
            window
                .read_with(cx, |host: &WrapProbeHost, cx| {
                    host.input.read(cx).value().to_string()
                })
                .unwrap_or_default()
        });
        assert!(
            after_enter.contains('\n'),
            "回车必须插入换行，实际={after_enter:?}"
        );

        let input = cx.cx.update(|cx| {
            window
                .read_with(cx, |host: &WrapProbeHost, _| host.input.clone())
                .unwrap()
        });
        input.update(cx, |state, cx| {
            state.set_text("提交信息没有换行需要检查修复验证回归测试覆盖".repeat(8), cx);
        });
        cx.run_until_parked();
        let cjk_wraps = cx.cx.update(|cx| {
            window
                .read_with(cx, |host: &WrapProbeHost, cx| {
                    host.input.read(cx).display_map.wrap_row_count()
                })
                .unwrap_or(0)
        });
        assert!(
            cjk_wraps > 1,
            "纯中文无空格长行必须折行，实际 wrap 行数={cjk_wraps}"
        );

        input.update(cx, |state, cx| {
            state.set_text("x".repeat(300), cx);
        });
        cx.run_until_parked();
        let ascii_wraps = cx.cx.update(|cx| {
            window
                .read_with(cx, |host: &WrapProbeHost, cx| {
                    host.input.read(cx).display_map.wrap_row_count()
                })
                .unwrap_or(0)
        });
        assert!(
            ascii_wraps > 1,
            "无断点 ASCII 长串必须折行，实际 wrap 行数={ascii_wraps}"
        );

        input.update(cx, |state, cx| {
            state.set_text("l1\nl2\nl3\nl4\nl5", cx);
        });
        cx.run_until_parked();
        let grown_rows = cx.cx.update(|cx| {
            window
                .read_with(cx, |host: &WrapProbeHost, cx| {
                    host.input.read(cx).mode.rows()
                })
                .unwrap_or(0)
        });
        assert_eq!(grown_rows, 5, "5 行内容盒子应长到 5 行，实际={grown_rows}");

        input.update(cx, |state, cx| {
            state.set_text("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8", cx);
        });
        cx.run_until_parked();
        let capped_rows = cx.cx.update(|cx| {
            window
                .read_with(cx, |host: &WrapProbeHost, cx| {
                    host.input.read(cx).mode.rows()
                })
                .unwrap_or(0)
        });
        assert_eq!(capped_rows, 6, "8 行内容应钳制在 6 行，实际={capped_rows}");
    }
}
