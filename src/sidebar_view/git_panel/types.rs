use super::*;

pub(super) const LIST_ROW_HEIGHT: f32 = 26.0;
pub(super) const HISTORY_ROW_HEIGHT: f32 = 44.0;
pub(super) const STASH_ROW_HEIGHT: f32 = 44.0;
pub(super) const WORKTREE_ROW_HEIGHT: f32 = 44.0;
pub(super) const HISTORY_COMMIT_LIMIT: usize = 60;
/// 树形视图每级缩进宽度（px）。
pub(super) const TREE_INDENT_PX: f32 = 12.0;

/// Git 面板子标签页（对标 Winc）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GitPanelTab {
    Changes,
    History,
    Stash,
    Worktrees,
}

impl GitPanelTab {
    pub(super) fn order(self) -> i32 {
        match self {
            Self::Changes => 0,
            Self::History => 1,
            Self::Stash => 2,
            Self::Worktrees => 3,
        }
    }
}

/// 参照 Winc 的分组/目录展开收起动画时长（160ms ease-out）。
pub(super) const GIT_TREE_ANIMATION: Duration = Duration::from_millis(160);

/// 参照 Winc `TreeMotion`：Git 变更树分组/目录展开收起手风琴动画。
#[derive(Clone)]
pub(super) struct GitTreeMotion {
    pub(super) parent: usize,
    pub(super) count: usize,
    pub(super) expanding: bool,
    pub(super) removed: Vec<GitListEntry>,
    pub(super) started_at: std::time::Instant,
}

impl GitTreeMotion {
    pub(super) fn done(&self) -> bool {
        self.started_at.elapsed() >= GIT_TREE_ANIMATION
    }

    pub(super) fn reveal(&self) -> f32 {
        let t = (self.started_at.elapsed().as_secs_f32() / GIT_TREE_ANIMATION.as_secs_f32())
            .clamp(0.0, 1.0);
        let eased = 1.0 - (1.0 - t).powi(3);
        if self.expanding { eased } else { 1.0 - eased }
    }

    pub(super) fn block(&self) -> (usize, usize) {
        (self.parent + 1, self.parent + 1 + self.count)
    }

    pub(super) fn hidden(&self) -> f32 {
        (1.0 - self.reveal()) * self.count as f32 * LIST_ROW_HEIGHT
    }
}

/// 分支下拉组件选项映射。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum BranchSelectAction {
    Checkout { name: String, is_remote: bool },
    NewBranch,
}
/// 工作区下最多识别的仓库数（防御超大目录）。
pub(super) const MAX_DISCOVERED_REPOS: usize = 32;
pub(super) const REFRESH_DEBOUNCE_DELAY: Duration = Duration::from_millis(150);
/// Fallback poll for remote git status (now also watches .git/index directly,
/// so interval can be longer than file watcher but still catch missed events).
/// 远程 git status 需要一次完整的 SFTP/命令往返；文件系统 watcher 仍会在
/// 变更时立即触发刷新，因此把兜底轮询从 10s 放宽到 30s，降低后台负载。
pub(super) const REMOTE_STATUS_POLL_INTERVAL: Duration = Duration::from_secs(30);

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
pub(super) enum HoveredRow {
    File(Section, String),
    Dir(Section, String),
}

/// 提交范围：全部（无已暂存时先暂存全部，即智能提交）或仅已暂存。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CommitScope {
    Smart,
    StagedOnly,
}

/// 暂存区批量操作的目标。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum IndexOp {
    Stage,
    Unstage,
}

/// 发现到的一个仓库（根路径 + 展示名 + 句柄）。
#[derive(Clone)]
pub(super) struct RepoEntry {
    pub(super) root: String,
    pub(super) label: String,
    pub(super) repo: GitRepository,
}

/// 把 `GitStatus::entries`（每文件一条）展开为面板列表条目：
/// 部分暂存文件（`MM`/`AM` 等）会同时出现在 `Section::Staged` 和 `Section::Changes`。
pub(super) fn expand_status_entries(entries: &[StatusEntry]) -> Vec<GitFileEntry> {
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
pub(super) struct ChangeTreeNode {
    pub(super) dirs: BTreeMap<String, ChangeTreeNode>,
    pub(super) files: Vec<GitFileEntry>,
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
pub(super) fn build_section_entries(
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
pub(super) fn resolve_untracked_full_path(repo: &GitRepository, rel: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(repo.resolve_path(rel))
}

/// 由仓库根算出在面板选择器里的展示名：workspace 内用相对路径。
pub(super) fn repo_label(workspace: Option<&std::path::Path>, root: &str) -> String {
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
pub(super) fn path_in_dir(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('/'))
}
