use gpui::prelude::*;
use gpui::{
    AnimationExt, AnyElement, App, AvailableSpace, Bounds, Context, FocusHandle, GlobalElementId,
    InspectorElementId, InteractiveElement, IntoElement, LayoutId, MouseButton, ParentElement,
    Pixels, Point, Render, Styled, Subscription, Task, UniformListDecoration,
    UniformListScrollHandle, Window, div, point, px, size, svg, uniform_list,
};
use smallvec::SmallVec;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::assets::Icon;
use crate::assets::file_icon_or_default;
use crate::components::tooltip::Tooltip;
use crate::editor::git_status::FileStatus;
use crate::file_manager::FileSystem;
use crate::file_manager::file_tree_cache::RemoteFileTreeCache;
use crate::file_manager::file_tree_event::FileTreeEvent;
use crate::file_manager::file_tree_loader::FileTreeLoader;
use crate::file_manager::types::{FileEntry, FileEntryKind};
use crate::file_manager::watcher::{FsChangeEvent, FsChangeKind, WatcherContext};
use crate::ssh::SshConnectionConfig;
use crate::theme::ActiveTheme;
use crate::theme::UiTheme;

use super::file_tree_context_menu::{DraggedTreeEntry, TreeEditMode, TreeEditing};

impl gpui::EventEmitter<crate::file_manager::file_tree_event::FileTreeEvent> for SidebarFileTree {}

/// 参照 Winc 的目录展开/收起动画时长（160ms ease-out）。
const TREE_ANIMATION: Duration = Duration::from_millis(160);

/// 参照 Winc `TreeMotion`：目录展开/收起手风琴动画。
#[derive(Clone)]
struct TreeMotion {
    parent: usize,
    count: usize,
    expanding: bool,
    removed: Vec<FlatRow>,
    started_at: std::time::Instant,
}

impl TreeMotion {
    fn done(&self) -> bool {
        self.started_at.elapsed() >= TREE_ANIMATION
    }

    fn reveal(&self) -> f32 {
        let t = (self.started_at.elapsed().as_secs_f32() / TREE_ANIMATION.as_secs_f32())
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

/// 原生 macOS 风格的平滑旋转折叠箭头（用于根目录/额外根）。
fn animated_tree_chevron(
    id: impl Into<gpui::ElementId>,
    size: Pixels,
    color: gpui::Hsla,
    expanded: bool,
    epoch: u32,
) -> AnyElement {
    let icon = svg()
        .size(size)
        .flex_none()
        .text_color(color)
        .path(Icon::ChevronRightThin.path());
    if epoch > 0 {
        icon.with_animation(
            id,
            gpui::Animation::new(TREE_ANIMATION).with_easing(gpui::ease_out_quint()),
            move |this, delta| {
                let angle = if expanded {
                    0.25 * delta
                } else {
                    0.25 * (1.0 - delta)
                };
                this.with_transformation(gpui::Transformation::rotate(gpui::percentage(angle)))
            },
        )
        .into_any_element()
    } else {
        let angle = if expanded { 0.25 } else { 0.0 };
        icon.with_transformation(gpui::Transformation::rotate(gpui::percentage(angle)))
            .into_any_element()
    }
}

fn entry_icon(entry: &FileEntry) -> Icon {
    if entry.is_dir() {
        Icon::Folder
    } else {
        file_icon_or_default(&entry.path)
    }
}

fn git_status_color(status: FileStatus, theme: &UiTheme) -> gpui::Hsla {
    if status.is_conflicted() {
        theme.status_conflict
    } else if status.is_created() {
        theme.status_added
    } else {
        theme.git_modified
    }
}

pub(crate) const LIST_ROW_HEIGHT: f32 = 24.0;
pub(crate) const INDENT_SIZE: f32 = 14.0;
/// git 徽标（目录是圆点、文件是首字母）的占位宽度。
const GIT_BADGE_WIDTH: Pixels = px(10.0);
/// git 徽标右缘与文件树内容区右缘的偏移：
/// 文件树外层 `SIDEBAR_FILE_TREE_RIGHT_INSET = 5px` 是为了补偿根目录 24×24 SVG 图标
/// 内置的 ~5.4px 透明留白；git 徽标字符自身只有 ~1.5px 居中余白，这里再往内收 5px
/// 后，`U`/`M` 可见右缘与根目录最右图标及顶部侧边栏开关按钮对齐在同一条垂直线（距侧栏
/// 右边界 ~12.2px），同时与外层纵向滚动条保持安全距离。
const GIT_BADGE_RIGHT_INSET: Pixels = px(5.0);
/// 文件名右缘与 git 徽标左缘之间保留的安全间隙，防止长文件名覆盖 `U`/`M`/圆点。
const GIT_BADGE_TEXT_GAP: Pixels = px(6.0);
/// watcher 事件触发目录刷新的防抖间隔，避免事件风暴（如 npm install / git checkout）
const REFRESH_DEBOUNCE_DELAY: Duration = Duration::from_millis(300);
/// 初次加载/可见目录加载失败后的重试基数，按指数退避到上限。
const LOAD_RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
const LOAD_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);

/// 拍平后的一行文件树。
///
/// 除了条目本身与缩进，还记下父目录行与子树结束位置。粘性行、键盘 `←` 找父目录、
/// 折叠整棵子树这类操作都能顺着索引走，不必再从当前行往回逐行扫描。
#[derive(Clone)]
pub(crate) struct FlatRow {
    pub(crate) entry: FileEntry,
    /// 缩进层级，根目录的直接子项为 0。
    pub(crate) depth: usize,
    /// 所在目录的行号；根目录与附加根的直接子项为 `None`。
    pub(crate) parent: Option<usize>,
    /// 这一行之后第一个不在它下面的行的行号；`row + 1..end` 是它展开后的全部子孙。
    pub(crate) end: usize,
}

/// 等待父目录异步加载的定位请求；新请求直接替换旧请求，保证最后一次定位生效。
#[derive(Clone, Debug)]
pub(super) struct PendingReveal {
    pub(super) path: PathBuf,
    pub(super) root_epoch: u32,
}

#[derive(Clone)]
struct RootViewState {
    selected_path: Option<PathBuf>,
    selected_paths: HashSet<PathBuf>,
    selection_anchor: Option<PathBuf>,
    vertical_offset: Point<Pixels>,
    horizontal_offset: Point<Pixels>,
}

#[derive(Clone, Copy, Debug)]
enum TreeTool {
    NewFile,
    NewFolder,
    Refresh,
    CollapseAll,
    LocateActive,
}

/// git 状态快照（文件树着色用）：仓库根 + 仓库相对路径 → 状态。
///
/// 除了 GitPanel 直接给的相对路径表，还预先折叠出两张绝对路径表：
/// 文件状态 O(1) 查，目录状态按「最深变更文件」直接查，不必每帧遍历全部变更。
#[derive(Clone, Default)]
pub struct GitStatusSnapshot {
    pub repo_root: Option<String>,
    pub by_path: Arc<HashMap<String, crate::editor::git_status::FileStatus>>,
    /// 绝对路径 → 该文件的状态。
    files: HashMap<PathBuf, crate::editor::git_status::FileStatus>,
    /// 目录的绝对路径 → 其子树内优先级最高的状态（冲突 > 新增 > 修改）。
    directories: HashMap<PathBuf, crate::editor::git_status::FileStatus>,
    /// 被 `.gitignore` 忽略的绝对路径（目录只记目录本身，不含其子项）。
    ignored: HashSet<PathBuf>,
}

impl GitStatusSnapshot {
    /// 由 GitPanel 的相对路径表折叠出可 O(1) 查询的两张绝对路径表。
    fn new(
        repo_root: String,
        by_path: Arc<HashMap<String, crate::editor::git_status::FileStatus>>,
        ignored: Arc<HashSet<String>>,
    ) -> Self {
        Self::from_repositories(vec![crate::editor::git_status::RepoStatusSnapshot {
            root: repo_root,
            by_path,
            ignored,
            ..Default::default()
        }])
    }

    /// 合并多个仓库（含嵌套仓库）的状态快照：绝对路径为键，天然区分仓库。
    fn from_repositories(repos: Vec<crate::editor::git_status::RepoStatusSnapshot>) -> Self {
        let repo_root = (repos.len() == 1).then(|| repos[0].root.clone());
        let only_by_path = if repos.len() == 1 {
            repos[0].by_path.clone()
        } else {
            Default::default()
        };
        let mut files: HashMap<PathBuf, crate::editor::git_status::FileStatus> = HashMap::new();
        let mut directories: HashMap<PathBuf, crate::editor::git_status::FileStatus> =
            HashMap::new();
        let mut ignored: HashSet<PathBuf> = HashSet::new();
        for repo in repos {
            let root = Path::new(&repo.root);
            for (relative, status) in repo.by_path.iter() {
                let path = root.join(relative.trim_end_matches('/'));
                files.insert(path.clone(), *status);
                // 把状态沿祖先链向上折叠：每条变更只在「自己到仓库根」这一段上合并一次，
                // 总量与变更数 × 深度成正比，而查询变成一次哈希查找。
                for ancestor in path.ancestors().skip(1) {
                    if !ancestor.starts_with(root) || ancestor == root {
                        break;
                    }
                    match directories.get_mut(ancestor) {
                        Some(existing) => {
                            if status_priority(*status) > status_priority(*existing) {
                                *existing = *status;
                            }
                        }
                        None => {
                            directories.insert(ancestor.to_path_buf(), *status);
                        }
                    }
                }
            }
            ignored.extend(
                repo.ignored
                    .iter()
                    .map(|relative| root.join(relative.trim_end_matches('/'))),
            );
        }
        Self {
            repo_root,
            by_path: only_by_path,
            files,
            directories,
            ignored,
        }
    }

    /// `path` 自身或任一祖先是否被忽略。
    fn is_ignored(&self, path: &Path) -> bool {
        if self.ignored.is_empty() {
            return false;
        }
        // `git ls-files --directory` 只报最外层被忽略的目录，其内容不逐个出现；
        // 所以子项要靠祖先链判断。深度通常 < 20，且集合为空时立即返回。
        path.ancestors()
            .any(|ancestor| self.ignored.contains(ancestor))
    }
}

/// 目录汇总时的优先级：冲突最需要引起注意，其次是新增，其余归为修改一类。
fn status_priority(status: crate::editor::git_status::FileStatus) -> u8 {
    if status.is_conflicted() {
        2
    } else if status.is_created() {
        1
    } else {
        0
    }
}

/// 侧边栏文件树组件 - 单列模式，类似 VSCode 文件树
///
/// View 层：只负责渲染和用户交互，所有文件操作委托给 `FileTreeLoader`。
pub struct SidebarFileTree {
    pub(crate) focus_handle: FocusHandle,
    pub(crate) root_path: PathBuf,
    /// root 切换代际，用于丢弃过期的异步结果（如 home_dir 解析）
    pub(crate) root_epoch: u32,
    /// 主选中项（键盘焦点/最近点击项）；多选集合见 selected_paths。
    pub(crate) selected_path: Option<PathBuf>,
    pub(crate) selected_paths: HashSet<PathBuf>,
    pub(super) selection_anchor: Option<PathBuf>,
    typed: Option<(String, std::time::Instant)>,
    pub(super) pending_reveal: Option<PendingReveal>,
    /// 所有文件操作都委托给 loader
    pub(crate) loader: FileTreeLoader,
    pub(crate) expanded_folders: HashSet<PathBuf>,
    pub(crate) root_expanded: bool,
    pub(crate) hovered_path: Option<PathBuf>,
    pub(crate) flat_cache: Option<Vec<FlatRow>>,
    /// 合并行最深层路径 -> 该行起始目录，供选择/reveal 使用。
    compact_roots: HashMap<PathBuf, PathBuf>,
    pub(super) compact_folders: bool,
    /// git 变更文件着色快照（由 GitPanel 刷新后推送）。
    pub(crate) git_status: GitStatusSnapshot,
    watcher_subscription: Option<Subscription>,
    pub(crate) watched_paths: HashSet<PathBuf>,
    scroll_handle: UniformListScrollHandle,
    horizontal_scroll_handle: gpui::ScrollHandle,
    /// 自绘滚动条的拖拽状态（纵/横各一个，互不干扰）。
    ///
    /// `uniform_list` 自己只预留滚动条宽度、不画滚动条，所以两条都由本组件绘制，
    /// 复用 markdown 编辑器的 `scroll_bar`（几何、拖拽换算、配色统一）。
    v_scrollbar: gpui::Entity<crate::editor::markdown_live::scrollbar::ScrollBarState>,
    h_scrollbar: gpui::Entity<crate::editor::markdown_live::scrollbar::ScrollBarState>,
    tree_content_width: Pixels,
    /// 最近一次 prepaint 测到的文件树横向视口宽度；侧栏拖拽缩放时若与渲染帧
    /// 不一致会触发补绘，避免徽标在拖拽结束后停留在旧视口宽度而被半裁或裁没。
    viewport_width: Pixels,
    extra_roots: Vec<PathBuf>,
    collapsed_extra_roots: HashSet<PathBuf>,
    root_view_states: HashMap<PathBuf, RootViewState>,
    /// 防抖中的目录刷新任务（按路径去重）
    refresh_debounce: HashMap<PathBuf, Task<()>>,
    /// 加载失败后的退避重试任务（按路径去重）
    load_retry_tasks: HashMap<PathBuf, Task<()>>,
    /// 连续加载失败次数（指数退避用；成功一次即清零）
    load_failures: HashMap<PathBuf, u32>,
    /// P1 预取任务（hover 预取，去重）
    prefetch_tasks: HashMap<PathBuf, Task<()>>,
    resolving_home: bool,
    /// 行内编辑状态（新建 / 重命名）：同一时刻最多一行处于编辑中
    pub(super) editing: Option<TreeEditing>,
    /// 右键菜单（手动模式：行 / 根 / 空白区各构建不同菜单，避免嵌套双开）
    pub(super) context_menu: Option<gpui::Entity<crate::components::menu::PopupMenu>>,
    pub(super) context_menu_position: Option<gpui::Point<gpui::Pixels>>,
    pub(super) context_menu_subscription: Option<Subscription>,
    /// 打开菜单时的窗口句柄：菜单结束后要把焦点还回来时用。
    pub(super) context_menu_window: Option<gpui::AnyWindowHandle>,
    visible_range: Range<usize>,
    drag_hover: Option<(PathBuf, std::time::Instant)>,
    drag_expand_task: Option<Task<()>>,
    /// 额外根折叠箭头旋转动画纪元。
    folder_anim_epochs: HashMap<PathBuf, u32>,
    /// 主根目录折叠箭头旋转动画纪元。
    root_anim_epoch: u32,
    /// 参照 Winc 的目录展开/收起手风琴动画状态。
    tree_motion: Option<TreeMotion>,
    /// 首次展开尚未缓存的目录时记录目标路径，待异步加载完成后立即触发手风琴展开动画。
    pending_expand_motion: Option<(PathBuf, std::time::Instant)>,
}

impl SidebarFileTree {
    pub fn new(
        cx: &mut Context<Self>,
        backend: Arc<dyn FileSystem>,
        root_path: Option<PathBuf>,
    ) -> Self {
        Self::new_inner(cx, backend, root_path, true)
    }

    #[cfg(test)]
    fn new_without_io(
        cx: &mut Context<Self>,
        backend: Arc<dyn FileSystem>,
        root_path: PathBuf,
    ) -> Self {
        Self::new_inner(cx, backend, Some(root_path), false)
    }

    fn new_inner(
        cx: &mut Context<Self>,
        backend: Arc<dyn FileSystem>,
        root_path: Option<PathBuf>,
        start_io: bool,
    ) -> Self {
        let resolving_home = root_path.is_none() && !backend.is_local();
        let is_local = backend.is_local();
        // 本地无 cwd：退到用户主目录，避免对 "/" 建立递归监听；
        // 远程无 cwd：先用 "/" 占位，异步解析 home 后再切换
        let root_path = root_path.unwrap_or_else(|| {
            if is_local {
                backend.home_dir().unwrap_or_else(|| PathBuf::from("/"))
            } else {
                PathBuf::from("/")
            }
        });

        let watcher_subscription = if !start_io {
            None
        } else if is_local {
            let watcher = cx.fs_watcher();
            Some(
                cx.subscribe(&watcher, move |this, _, event: &FsChangeEvent, cx| {
                    this.handle_fs_event(event, cx);
                }),
            )
        } else {
            let watcher = cx.remote_fs_watcher();
            Some(
                cx.subscribe(&watcher, move |this, _, event: &FsChangeEvent, cx| {
                    this.handle_fs_event(event, cx);
                }),
            )
        };

        let mut this = Self {
            focus_handle: cx.focus_handle(),
            root_path: root_path.clone(),
            root_epoch: 0,
            selected_path: None,
            selected_paths: HashSet::new(),
            selection_anchor: None,
            typed: None,
            pending_reveal: None,
            loader: FileTreeLoader::new(backend),
            expanded_folders: HashSet::new(),
            root_expanded: true,
            hovered_path: None,
            flat_cache: None,
            compact_roots: HashMap::new(),
            compact_folders: true,
            git_status: GitStatusSnapshot::default(),
            watcher_subscription,
            watched_paths: HashSet::new(),
            scroll_handle: UniformListScrollHandle::new(),
            horizontal_scroll_handle: gpui::ScrollHandle::new(),
            tree_content_width: px(240.0),
            viewport_width: px(0.0),
            extra_roots: Vec::new(),
            collapsed_extra_roots: HashSet::new(),
            root_view_states: HashMap::new(),
            refresh_debounce: HashMap::new(),
            load_retry_tasks: HashMap::new(),
            load_failures: HashMap::new(),
            prefetch_tasks: HashMap::new(),
            resolving_home,
            editing: None,
            context_menu: None,
            context_menu_position: None,
            context_menu_subscription: None,
            context_menu_window: None,
            visible_range: 0..0,
            drag_hover: None,
            drag_expand_task: None,
            folder_anim_epochs: HashMap::new(),
            root_anim_epoch: 0,
            tree_motion: None,
            pending_expand_motion: None,
            v_scrollbar: cx
                .new(|_| crate::editor::markdown_live::scrollbar::ScrollBarState::default()),
            h_scrollbar: cx
                .new(|_| crate::editor::markdown_live::scrollbar::ScrollBarState::default()),
        };

        if !start_io {
            // 纯状态测试不启动 watcher、目录读取、重试或预取。
        } else if is_local {
            cx.watch_recursive_path(&root_path);
        } else {
            cx.watch_remote_path(&root_path, this.loader.backend().clone());
            this.watched_paths.insert(root_path.clone());
        }

        // 根路径已确定时立即加载；resolving_home 时等待 home 解析结果
        if start_io && !resolving_home {
            let root = this.root_path.clone();
            this.load_directory(root, cx);
        }

        if start_io {
            this.restore_expanded_state(cx);
        }

        if start_io && resolving_home {
            let backend = this.loader.backend().clone();
            let weak = cx.weak_entity();
            let epoch = this.root_epoch;
            cx.spawn(async move |_, cx| {
                // home_dir 对远程后端是一次同步 SFTP RPC；放进 smol 的阻塞
                // 线程池，避免占住 GPUI 的共享后台 worker（见 spawn_read_dir）。
                let home = cx
                    .background_executor()
                    .spawn(async move { smol::unblock(move || backend.home_dir()).await })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    this.resolving_home = false;
                    // 期间 root 已被显式切换（如终端 cwd 同步）→ 丢弃过期结果
                    if this.root_epoch != epoch {
                        return;
                    }
                    let home = home.unwrap_or_else(|| PathBuf::from("/"));
                    if home == this.root_path {
                        let root = this.root_path.clone();
                        this.load_directory(root, cx);
                        cx.notify();
                    } else {
                        this.open_path(Some(home), cx);
                    }
                });
            })
            .detach();
        }

        this
    }

    fn save_root_view_state(&mut self, root: &Path) {
        let vertical_offset = self.scroll_handle.0.borrow().base_handle.offset();
        self.root_view_states.insert(
            root.to_path_buf(),
            RootViewState {
                selected_path: self.selected_path.clone(),
                selected_paths: self.selected_paths.clone(),
                selection_anchor: self.selection_anchor.clone(),
                vertical_offset,
                horizontal_offset: self.horizontal_scroll_handle.offset(),
            },
        );
    }

    fn restore_root_view_state(&mut self, root: &Path) {
        let Some(state) = self.root_view_states.get(root).cloned() else {
            return;
        };
        self.selected_path = state.selected_path;
        self.selected_paths = state.selected_paths;
        self.selection_anchor = state.selection_anchor;
        self.scroll_handle
            .0
            .borrow()
            .base_handle
            .set_offset(state.vertical_offset);
        self.horizontal_scroll_handle
            .set_offset(state.horizontal_offset);
    }

    pub fn open_path(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.resolving_home && path.is_none() {
            return;
        }
        let old_root = self.root_path.clone();

        if let Some(path) = path {
            if path == self.root_path {
                // 终端已给出明确 cwd：取消进行中的 home 解析并确保根目录已加载。
                // 同一路径此前加载失败时，这里也必须重新尝试；否则复用文件树的
                // 路径（切换 tab / 终端重复上报 cwd）会把空树原样保留下来。
                if self.resolving_home {
                    self.resolving_home = false;
                    self.root_epoch = self.root_epoch.wrapping_add(1);
                }
                if !self.loader.has_cached(&self.root_path)
                    && !self.loader.is_loading(&self.root_path)
                {
                    self.clear_load_failure(&path);
                    self.load_directory(path, cx);
                }
                cx.notify();
                return;
            }
            self.root_path = path;
            self.root_epoch = self.root_epoch.wrapping_add(1);
            self.resolving_home = false;
            cx.emit(FileTreeEvent::RootChanged);
        }

        if self.loader.is_local() {
            cx.unwatch_recursive_path(&old_root);
        } else {
            let backend = self.loader.backend();
            for watched in &self.watched_paths {
                cx.unwatch_remote_path(watched, backend);
            }
            self.watched_paths.clear();
        }

        // 切走前保存展开状态，便于切回时恢复；
        // 不清空 directory_cache，保留已加载的目录数据以加速切换
        self.save_expanded_state();
        self.save_root_view_state(&old_root);
        self.expanded_folders.clear();
        self.flat_cache = None;
        self.selected_path = None;
        self.selected_paths.clear();
        self.selection_anchor = None;
        self.typed = None;
        self.pending_reveal = None;
        self.hovered_path = None;
        self.cancel_editing(cx);
        self.close_context_menu(cx);
        self.loader.clear_pending_refresh();
        self.refresh_debounce.clear();
        self.load_retry_tasks.clear();
        self.load_failures.clear();
        self.prefetch_tasks.clear();
        self.drag_hover = None;
        self.drag_expand_task = None;
        self.scroll_handle = UniformListScrollHandle::new();
        let root = self.root_path.clone();
        self.load_directory(root, cx);
        // 恢复新根下的展开状态与视图选择/滚动。
        self.restore_expanded_state(cx);
        self.restore_root_view_state(&self.root_path.clone());

        if self.loader.is_local() {
            cx.watch_recursive_path(&self.root_path);
        } else {
            cx.watch_remote_path(&self.root_path, self.loader.backend().clone());
            self.watched_paths.insert(self.root_path.clone());
        }

        cx.notify();
    }

    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    /// 纵向滚动条要绑定的句柄（`uniform_list` 的 `base_handle`）。
    ///
    /// 滚动条画在侧栏层而不是本组件内部：侧栏的内容留白（`pr`/`pb`）会让
    /// 内部绘制的覆盖层离窗口边界差一整段留白，而布局上无法用负 margin 把
    /// 元素撑出父内容区。交给侧栏层绘制后，条带位置按窗口边界算，才能真的贴边。
    pub(crate) fn vertical_scroll_handle(&self) -> gpui::ScrollHandle {
        self.scroll_handle.0.borrow().base_handle.clone()
    }

    /// 横向滚动条的句柄。
    pub(crate) fn horizontal_scroll_handle(&self) -> gpui::ScrollHandle {
        self.horizontal_scroll_handle.clone()
    }

    /// 纵向滚动条的显示（自动隐藏）状态。
    pub(crate) fn vertical_scrollbar_state(
        &self,
    ) -> gpui::Entity<crate::editor::markdown_live::scrollbar::ScrollBarState> {
        self.v_scrollbar.clone()
    }

    /// 横向滚动条的显示（自动隐藏）状态。
    pub(crate) fn horizontal_scrollbar_state(
        &self,
    ) -> gpui::Entity<crate::editor::markdown_live::scrollbar::ScrollBarState> {
        self.h_scrollbar.clone()
    }

    /// 接收 GitPanel 推送的状态快照（仓库根 + 相对路径 → 状态 + 被忽略的路径）。
    pub fn set_git_status(
        &mut self,
        snapshot: Option<(
            String,
            Arc<HashMap<String, crate::editor::git_status::FileStatus>>,
        )>,
        ignored: Arc<HashSet<String>>,
        cx: &mut Context<Self>,
    ) {
        self.git_status = match snapshot {
            Some((repo_root, by_path)) => GitStatusSnapshot::new(repo_root, by_path, ignored),
            None => GitStatusSnapshot::default(),
        };
        cx.notify();
    }

    /// 多仓库版本：接收全部仓库的状态快照，按绝对路径合并。
    pub fn set_git_status_repositories(
        &mut self,
        snapshots: Vec<crate::editor::git_status::RepoStatusSnapshot>,
        cx: &mut Context<Self>,
    ) {
        self.git_status = GitStatusSnapshot::from_repositories(snapshots);
        cx.notify();
    }

    fn git_file_status(&self, path: &Path) -> Option<crate::editor::git_status::FileStatus> {
        self.git_status.files.get(path).copied()
    }

    fn git_directory_status(&self, path: &Path) -> Option<crate::editor::git_status::FileStatus> {
        self.git_status.directories.get(path).copied()
    }

    /// 该条目是否被 `.gitignore` 忽略。忽略目录只记目录本身，其子项在文件树里
    /// 随目录一起变淡（不逐个查表）。
    pub(crate) fn is_git_ignored(&self, path: &Path) -> bool {
        self.git_status.is_ignored(path)
    }

    /// 文件名按 git 状态着色：新增=绿、修改/改名=主题蓝、冲突=橙红。
    /// 非 git 仓库内、快照未就绪或文件无变更时返回 None（用默认色）。
    pub(crate) fn git_name_color(&self, path: &Path, theme: &UiTheme) -> Option<gpui::Hsla> {
        let status = self.git_file_status(path)?;
        Some(git_status_color(status, theme))
    }

    /// Terminal `Cmd+Click` reveal: expand ancestor chain + select + scroll
    /// into view **without** switching `root_path`.
    ///
    /// Returns `false` when `path` is outside the current root (the file-tree
    /// root always equals the terminal cwd, so callers keep it as-is; files
    /// outside the root still open in the editor).
    /// Missing intermediate directories are loaded asynchronously; the
    /// selection lands once their listings arrive (via the normal
    /// `load_directory` completion → `flat_cache` rebuild).
    pub fn reveal(&mut self, path: PathBuf, cx: &mut Context<Self>) -> bool {
        let workspace_root = std::iter::once(&self.root_path)
            .chain(self.extra_roots.iter())
            .find(|root| path.starts_with(root))
            .cloned();
        let Some(workspace_root) = workspace_root else {
            return false;
        };
        // Expand every ancestor from its workspace root down to the parent.
        let mut ancestors: Vec<PathBuf> = Vec::new();
        let mut cur = path.clone();
        // Kind of the target as far as the loader knows (`None` = the parent
        // listing hasn't arrived yet).
        let target_kind = self
            .loader
            .get_cached(path.parent().unwrap_or(&workspace_root))
            .and_then(|entries| entries.iter().find(|e| e.path == path))
            .map(FileEntry::is_dir);
        // 向上收集祖先，直到根路径；用 `while let` 表达「有父就继续」。
        while let Some(parent) = cur.parent().map(Path::to_path_buf) {
            if !parent.starts_with(&workspace_root) {
                break;
            }
            if parent != cur {
                ancestors.push(parent.clone());
            }
            if parent == workspace_root {
                break;
            }
            cur = parent;
        }
        ancestors.reverse();
        // Expand the target itself only when it is known to be a directory,
        // or when its kind is still unknown (parent listing in flight):
        // clicking an `ls` directory then expands as soon as it is listed.
        // Known files (`Makefile`, `LICENSE`, …) are never expanded, so no
        // doomed `load_directory` warn-spam and no stale `expanded_folders`.
        if (target_kind == Some(true) || target_kind.is_none()) && path != workspace_root {
            ancestors.push(path.clone());
        }
        let mut newly_expanded = false;
        for dir in ancestors {
            if dir == workspace_root {
                if dir == self.root_path {
                    if !self.root_expanded {
                        self.root_expanded = true;
                        newly_expanded = true;
                    }
                } else {
                    newly_expanded |= self.collapsed_extra_roots.remove(&dir);
                }
                if !self.loader.has_cached(&dir) && !self.loader.is_loading(&dir) {
                    self.load_directory(dir, cx);
                }
                continue;
            }
            if !self.expanded_folders.contains(&dir) {
                self.expanded_folders.insert(dir.clone());
                newly_expanded = true;
                if !self.loader.has_cached(&dir) && !self.loader.is_loading(&dir) {
                    self.load_directory(dir.clone(), cx);
                }
                if !self.loader.is_local() && self.watched_paths.insert(dir.clone()) {
                    cx.watch_remote_path(&dir, self.loader.backend().clone());
                }
            }
        }
        self.selected_path = Some(path.clone());
        self.selected_paths.clear();
        self.selected_paths.insert(path.clone());
        self.selection_anchor = Some(path.clone());
        self.pending_reveal = Some(PendingReveal {
            path,
            root_epoch: self.root_epoch,
        });
        if newly_expanded {
            self.invalidate_flat_cache();
        }
        // 已可见则立即居中；父目录仍在加载时由 settle_pending_reveal 在每次
        // 目录结果落地后继续，不依赖用户再次点击或 watcher 恰好再发事件。
        self.settle_pending_reveal();
        cx.notify();
        true
    }

    fn handle_fs_event(&mut self, event: &FsChangeEvent, cx: &mut Context<Self>) {
        // 事件按来源后端过滤：多台服务器可能 watch 同一路径（两个终端 tab 连
        // 不同主机、cwd 都是 /root），只应用来自自己后端的事件，否则 A 服务器的
        // 目录项会污染 B 服务器的文件树。（本地后端无 ssh_config，只匹配
        // server=None 的本地事件。）
        if !event.is_from_backend(self.loader.backend().ssh_config().as_ref()) {
            return;
        }

        let event_root = std::iter::once(&self.root_path)
            .chain(self.extra_roots.iter())
            .find(|root| event.path.starts_with(root))
            .cloned();
        let Some(event_root) = event_root else {
            return;
        };

        // 委托给 loader 处理缓存更新（主根与附加根各自判断根删除语义）
        let affected = self.loader.handle_fs_event(&event_root, event);

        // Remote watcher 直接提供了新 entries → loader 已直接更新本地缓存
        if event.entries.is_some() && self.loader.has_cached(&event.path) {
            self.clear_load_failure(&event.path);
            self.invalidate_flat_cache();
            self.settle_pending_reveal();
            cx.notify();
            return;
        }

        // Remove 事件
        if event.kind == FsChangeKind::Remove {
            let removed_path = &event.path;
            self.expanded_folders
                .retain(|p| !p.starts_with(removed_path));
            self.selected_paths
                .retain(|path| !path.starts_with(removed_path));
            if self
                .selected_path
                .as_ref()
                .is_some_and(|p| p.starts_with(removed_path))
            {
                self.selected_path = self.selected_paths.iter().next().cloned();
            }
            if self
                .selection_anchor
                .as_ref()
                .is_some_and(|path| path.starts_with(removed_path))
            {
                self.selection_anchor = self.selected_path.clone();
            }
            if self
                .hovered_path
                .as_ref()
                .is_some_and(|p| p.starts_with(removed_path))
            {
                self.hovered_path = None;
            }
            // 远程：停掉被删目录（及其子目录）的轮询，避免持续轮询不存在的路径。
            // 根路径保留监听，以便目录重建时能收到恢复事件。
            if !self.loader.is_local() {
                let to_unwatch: Vec<PathBuf> = self
                    .watched_paths
                    .iter()
                    .filter(|p| **p != self.root_path && p.starts_with(removed_path))
                    .cloned()
                    .collect();
                let backend = self.loader.backend();
                for p in to_unwatch {
                    cx.unwatch_remote_path(&p, backend);
                    self.watched_paths.remove(&p);
                }
            }
            if affected.is_some() || self.loader.has_cached(&self.root_path) {
                self.invalidate_flat_cache();
                cx.notify();
            }
            if let Some(ancestor) = affected {
                self.schedule_refresh(ancestor, cx);
            }
            return;
        }

        // Create/Modify 事件
        if let Some(ancestor) = affected {
            self.schedule_refresh(ancestor, cx);
        }
    }

    /// 防抖地刷新目录：短时间内的大量 watcher 事件只触发一次真实读取。
    pub(crate) fn schedule_refresh(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.refresh_debounce.contains_key(&path) {
            return;
        }
        let key = path.clone();
        let weak = cx.weak_entity();
        let task = cx.spawn(async move |_, cx| {
            cx.background_executor().timer(REFRESH_DEBOUNCE_DELAY).await;
            let _ = weak.update(cx, |this, cx| {
                this.refresh_debounce.remove(&path);
                this.refresh_directory(path, cx);
            });
        });
        self.refresh_debounce.insert(key, task);
    }

    /// 可见目录加载失败后按指数退避重试。
    ///
    /// 只在目录仍然可见（根目录或已展开目录）时保留任务；收起、换根或成功
    /// 加载都会取消它。远程连接抖动时，watcher 的事件可能也被同一次故障吞掉，
    /// 不能把恢复完全寄托在下一次文件变化上。
    fn schedule_load_retry(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.load_retry_tasks.contains_key(&path) {
            return;
        }
        let attempt = {
            let count = self.load_failures.entry(path.clone()).or_insert(0);
            *count = count.saturating_add(1);
            *count
        };
        let exponent = attempt.saturating_sub(1).min(5);
        let delay = std::cmp::min(
            LOAD_RETRY_BASE_DELAY * 2u32.pow(exponent),
            LOAD_RETRY_MAX_DELAY,
        );
        let root = self.root_path.clone();
        let retry_path = path.clone();
        let weak = cx.weak_entity();
        let task = cx.spawn(async move |_, cx| {
            cx.background_executor().timer(delay).await;
            let _ = weak.update(cx, |this, cx| {
                this.load_retry_tasks.remove(&retry_path);
                if this.root_path != root {
                    this.load_failures.remove(&retry_path);
                    return;
                }
                let visible = retry_path == this.root_path
                    || (this.extra_roots.contains(&retry_path)
                        && !this.collapsed_extra_roots.contains(&retry_path))
                    || this.expanded_folders.contains(&retry_path);
                if !visible {
                    this.load_failures.remove(&retry_path);
                    return;
                }
                if this.loader.is_loading(&retry_path) {
                    return;
                }
                if this.loader.has_cached(&retry_path) {
                    // 刷新失败会保留旧缓存，重试必须走 refresh 而不是被
                    // `has_cached` 直接挡掉。
                    this.refresh_directory(retry_path, cx);
                } else {
                    this.load_directory(retry_path, cx);
                }
            });
        });
        self.load_retry_tasks.insert(path, task);
    }

    /// 加载/刷新成功（或收到了 watcher 的完整目录内容）后重置退避状态。
    fn clear_load_failure(&mut self, path: &Path) {
        self.load_failures.remove(path);
        self.load_retry_tasks.remove(path);
    }

    /// 停止使用该文件树：保存展开状态、释放 watcher 与订阅。
    /// 共享缓存引用由 loader 的 `Drop` 归还，归零后缓存进入保温期。
    pub fn cleanup(&mut self, cx: &mut Context<Self>) {
        // 保存展开状态到共享缓存，以便重新打开时恢复
        self.save_expanded_state();
        self.save_root_view_state(&self.root_path.clone());
        if self.loader.is_local() {
            cx.unwatch_recursive_path(&self.root_path);
            for root in &self.extra_roots {
                cx.unwatch_recursive_path(root);
            }
        } else {
            let backend = self.loader.backend();
            for watched in &self.watched_paths {
                cx.unwatch_remote_path(watched, backend);
            }
            self.watched_paths.clear();
        }
        self.watcher_subscription.take();
        self.cancel_editing(cx);
        self.close_context_menu(cx);
        self.loader.clear_pending_refresh();
        self.refresh_debounce.clear();
        self.load_retry_tasks.clear();
        self.load_failures.clear();
        self.prefetch_tasks.clear();
        self.drag_hover = None;
        self.drag_expand_task = None;
    }

    /// 按主根/附加根分别保存展开状态，避免同服务器不同项目互相覆盖。
    fn save_expanded_state(&self) {
        if let Some(config) = self.loader.ssh_config() {
            let mut cache = RemoteFileTreeCache::global().lock();
            for root in std::iter::once(&self.root_path).chain(self.extra_roots.iter()) {
                let expanded = self
                    .expanded_folders
                    .iter()
                    .filter(|path| path.starts_with(root))
                    .cloned()
                    .collect();
                cache.save_expanded(config, root, expanded);
            }
        }
    }

    /// 逐根恢复展开状态，并为这些目录触发加载与监听。
    fn restore_expanded_state(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.loader.ssh_config().cloned() else {
            return;
        };
        let roots: Vec<PathBuf> = std::iter::once(self.root_path.clone())
            .chain(self.extra_roots.iter().cloned())
            .collect();
        let cached: HashSet<PathBuf> = {
            let mut cache = RemoteFileTreeCache::global().lock();
            roots
                .iter()
                .flat_map(|root| cache.load_expanded(&config, root))
                .collect()
        };
        let is_local = self.loader.is_local();
        for path in cached {
            self.expanded_folders.insert(path.clone());
            self.load_directory(path.clone(), cx);
            if !is_local && self.watched_paths.insert(path.clone()) {
                cx.watch_remote_path(&path, self.loader.backend().clone());
            }
        }
    }

    pub fn is_local(&self) -> bool {
        self.loader.is_local()
    }

    /// 文件事件中的后端标识：本地缓存的占位 local config 不能当成远程连接发出。
    pub(crate) fn event_ssh_config(&self) -> Option<Box<SshConnectionConfig>> {
        if self.loader.is_local() {
            None
        } else {
            self.loader
                .ssh_config()
                .map(|config| Box::new(config.clone()))
        }
    }

    pub fn ssh_config(&self) -> Option<&SshConnectionConfig> {
        self.loader.ssh_config()
    }

    pub fn filesystem(&self) -> &Arc<dyn FileSystem> {
        self.loader.backend()
    }

    pub fn matches_backend(&self, ssh_config: Option<&SshConnectionConfig>) -> bool {
        self.loader
            .backend()
            .matches(self.loader.is_local(), ssh_config)
    }

    pub fn matches_location(
        &self,
        path: &Path,
        is_local: bool,
        ssh_config: Option<&SshConnectionConfig>,
    ) -> bool {
        self.root_path == path && self.loader.backend().matches(is_local, ssh_config)
    }

    pub(crate) fn load_directory(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        // 委托给 loader；若已在加载中则跳过，避免重复任务
        if !self.loader.begin_load(&path) {
            return;
        }
        // `begin_load` 只改 loader 内部状态；行内的加载占位读的正是它，
        // 因此这里必须重绘一次，否则要等到加载完成才有下一次绘制。
        cx.notify();

        // 先查共享缓存，命中则立即显示 + 按 TTL 决定是否后台刷新
        if let Some(entries) = self.loader.get_shared_cache(&path) {
            let is_fresh = self.loader.is_shared_cache_fresh(&path);
            self.loader.finish_load(&path, entries);
            self.clear_load_failure(&path);
            self.invalidate_flat_cache();
            self.settle_pending_reveal();
            cx.notify();
            if !is_fresh {
                self.spawn_background_refresh(path, cx);
            }
            return;
        }

        let task = self.spawn_read_dir(&path, cx);
        let weak = cx.weak_entity();
        let path_for_loading = path.clone();
        let root_epoch = self.root_epoch;

        cx.spawn(async move |_, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                this.complete_directory_load(path_for_loading, root_epoch, result, cx);
            });
        })
        .detach();
    }

    fn path_in_workspace(&self, path: &Path) -> bool {
        std::iter::once(&self.root_path)
            .chain(self.extra_roots.iter())
            .any(|root| path.starts_with(root))
    }

    fn complete_directory_load(
        &mut self,
        path: PathBuf,
        root_epoch: u32,
        result: Result<Vec<FileEntry>, String>,
        cx: &mut Context<Self>,
    ) {
        // 切走后旧根的结果可以丢弃；若用户已切回同一路径，它仍是当前唯一加载，
        // 不能因为 epoch 不同就 fail_load，否则会留下永不结束的“正在加载”。
        if self.root_epoch != root_epoch && !self.path_in_workspace(&path) {
            self.loader.fail_load(&path);
            return;
        }
        // If the path was removed from loading_paths by a watcher event (which already
        // inserted fresher entries), skip writing potentially stale results.
        if self.loader.is_loading(&path) {
            match result {
                Ok(entries) => {
                    self.loader.set_shared_cache(&path, entries.clone());
                    self.loader.finish_load(&path, entries);
                    self.clear_load_failure(&path);
                    self.invalidate_flat_cache();
                    self.settle_pending_reveal();
                    cx.notify();
                    self.prefetch_dir_first_files(&path, cx);
                }
                Err(error) => {
                    log::warn!("Failed to read directory {}: {error}", path.display());
                    self.loader.fail_load(&path);
                    self.schedule_load_retry(path.clone(), cx);
                    cx.notify();
                }
            }
        }
        if self.loader.take_pending_refresh(&path) {
            self.refresh_directory(path, cx);
        }
    }

    /// 传输完成后刷新受影响的目录（由 `WorkspaceEvent::TransferFinished` 驱动）。
    ///
    /// 只刷新与本树同一文件系统的目录，且限定在根之内 —— 否则本地树会因为一次
    /// 远端传输去读本地路径（或反之），既无意义又会触发无谓的远端 IO。
    pub(crate) fn refresh_affected_dirs(
        &mut self,
        dirs: &[crate::file_manager::FileEndpoint],
        cx: &mut Context<Self>,
    ) {
        let is_local = self.loader.is_local();
        let ssh_config = self.loader.ssh_config().cloned();
        for dir in dirs {
            if !dir.matches_fs(is_local, ssh_config.as_ref()) {
                continue;
            }
            let path = dir.path_buf();
            let in_workspace = std::iter::once(&self.root_path)
                .chain(self.extra_roots.iter())
                .any(|root| path.starts_with(root));
            if in_workspace {
                self.refresh_directory(path, cx);
            }
        }
    }

    pub(crate) fn refresh_directory(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        // 委托给 loader；若正在加载则标记 pending，加载完成后补一次刷新
        if !self.loader.request_refresh(&path) {
            return;
        }
        // 刷新也会让该目录进入 loading 状态：同样需要立刻重绘才能看到行内占位。
        cx.notify();
        let task = self.spawn_read_dir(&path, cx);
        let weak = cx.weak_entity();
        let path_for_refresh = path.clone();
        let root_epoch = self.root_epoch;

        cx.spawn(async move |_, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                if this.root_epoch != root_epoch && !this.path_in_workspace(&path_for_refresh) {
                    this.loader.fail_load(&path_for_refresh);
                    return;
                }
                // If a watcher event already removed this path from loading_paths and inserted
                // fresher entries, skip writing potentially stale results.
                if this.loader.is_loading(&path_for_refresh) {
                    match result {
                        Ok(entries) => {
                            // finish_refresh 清除加载标记；内容有变化时更新缓存
                            if this
                                .loader
                                .finish_refresh(&path_for_refresh, entries.clone())
                            {
                                // 更新共享缓存
                                this.loader.set_shared_cache(&path_for_refresh, entries);
                                this.invalidate_flat_cache();
                                this.settle_pending_reveal();
                                cx.notify();
                            }
                            this.clear_load_failure(&path_for_refresh);
                        }
                        Err(e) => {
                            log::warn!(
                                "Failed to refresh directory {}: {}",
                                path_for_refresh.display(),
                                e
                            );
                            // 刷新失败不加区分地删缓存会让瞬时网络抖动直接清空
                            // 文件树；保留旧内容，同时安排重试。
                            let had_cache = this.loader.fail_refresh(&path_for_refresh);
                            if had_cache {
                                this.invalidate_flat_cache();
                                cx.notify();
                            }
                            this.schedule_load_retry(path_for_refresh.clone(), cx);
                            // 目录确实消失时，父目录的刷新会让它从列表里消失。
                            if let Some(parent) = path_for_refresh.parent()
                                && (this.loader.has_cached(parent)
                                    || this.loader.is_loading(parent))
                            {
                                this.schedule_refresh(parent.to_path_buf(), cx);
                            }
                        }
                    }
                }
                // If a refresh was requested while this directory was loading, run it now so we
                // don't drop events that arrived during the load.
                if this.loader.take_pending_refresh(&path_for_refresh) {
                    this.refresh_directory(path_for_refresh, cx);
                }
            });
        })
        .detach();
    }

    /// 缓存命中后发起的后台刷新：不显示加载状态，静默更新
    fn spawn_background_refresh(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let backend = self.loader.backend().clone();
        let weak = cx.weak_entity();
        let root_epoch = self.root_epoch;
        cx.spawn(async move |_, cx| {
            let result: Result<Vec<FileEntry>, String> = cx
                .background_executor()
                .spawn({
                    let backend = backend.clone();
                    let path = path.clone();
                    async move { smol::unblock(move || backend.read_dir(&path)).await }
                })
                .await;
            if let Ok(entries) = result {
                let _ = weak.update(cx, |this, cx| {
                    if this.root_epoch != root_epoch {
                        return;
                    }
                    this.loader.set_shared_cache(&path, entries.clone());
                    this.clear_load_failure(&path);
                    if this.loader.update_cached(&path, entries) {
                        this.invalidate_flat_cache();
                    }
                    this.settle_pending_reveal();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn spawn_read_dir(
        &mut self,
        path: &Path,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<FileEntry>, String>> {
        let path = path.to_path_buf();
        let backend = self.loader.backend().clone();
        // 远程 read_dir 内部是同步 SFTP RPC。直接放在 GPUI 的共享后台线程池里
        // 会占住 worker：远端 watcher 每 3s 会并发发起最多 8 个同样的阻塞调用，
        // 网络一慢就能把 worker 全部占满，根目录读取只能排在后面（最坏等到
        // SFTP 的 300s 超时），表现就是文件树长时间空白。smol::unblock 使用
        // 独立的阻塞线程池，等待结果时 worker 仍然可以调度其他任务。
        cx.background_executor()
            .spawn(async move { smol::unblock(move || backend.read_dir(&path)).await })
    }

    pub(crate) fn invalidate_flat_cache(&mut self) {
        self.flat_cache = None;
    }

    fn rebuild_flat_cache(&mut self) -> usize {
        self.compact_roots.clear();
        let mut flat = Vec::new();
        self.build_flat_list(&self.root_path.clone(), 0, None, &mut flat);
        for root in self.extra_roots.clone() {
            if !self.collapsed_extra_roots.contains(&root) {
                self.build_flat_list(&root, 0, None, &mut flat);
            }
        }
        let len = flat.len();
        self.flat_cache = Some(flat);
        // 横向可滚动范围按真实字体度量在绘制时计算（见 `measure_content_width`）：
        // 这里拿不到 `Window`，不做估算，留给渲染阶段刷新。
        self.tree_content_width = px(240.0);
        len
    }

    /// 计算文件的横向可滚动范围（逻辑像素）：最宽一行 + 右侧余量。
    ///
    /// 行高与字号来自 `cx`，字符宽度用 `em_width` 这类字体度量换算，而不是按
    /// 经验值估算——项目支持自定义字体，估算值在换字体后会明显偏窄或偏宽。
    fn measure_content_width(&self, window: &mut Window) -> Pixels {
        // 名称用侧栏的常规字号；取不到字体度量时退回等宽字体的近似值。
        let font_size = window.rem_size() * 0.875;
        let font = window.text_style().font();
        let cell = {
            let font_id = window.text_system().resolve_font(&font);
            window
                .text_system()
                .ch_advance(font_id, font_size)
                .ok()
                .filter(|width| *width > px(0.))
        };
        let Some(cell) = cell else {
            // 度量不可用时保守估计，宁可多留滚动范围也不要截断名字。
            return self
                .flat_cache
                .as_ref()
                .map(|flat| self.estimated_content_width(flat, px(48.0)))
                .unwrap_or(px(240.0));
        };
        let indent = px(52.0);
        let mut width = px(240.0);
        if let Some(flat) = &self.flat_cache {
            for row in flat {
                // 缩进与图标固定占位；名称按字符格宽换算。
                // CJK 与 emoji 在等宽字体里通常占两格，用 unicode-width 的列数。
                let columns = unicode_width::UnicodeWidthStr::width(row.entry.name.as_str());
                let row_width =
                    indent + px(row.depth as f32 * INDENT_SIZE) + cell * columns as f32 + px(24.0);
                if row_width > width {
                    width = row_width;
                }
            }
        }
        width
    }

    /// 字体度量不可用时的保守估算：按每个字符一个格子宽，格子宽用固定值近似。
    fn estimated_content_width(&self, flat: &[FlatRow], cell: Pixels) -> Pixels {
        let mut width = px(240.0);
        for row in flat {
            let columns = unicode_width::UnicodeWidthStr::width(row.entry.name.as_str());
            let row_width =
                px(52.0) + px(row.depth as f32 * INDENT_SIZE) + cell * columns as f32 + px(24.0);
            if row_width > width {
                width = row_width;
            }
        }
        width
    }

    /// 目录加载、刷新或 watcher 直接换入列表后，继续完成最新一次 reveal。
    fn settle_pending_reveal(&mut self) {
        let Some(pending) = self.pending_reveal.clone() else {
            return;
        };
        let in_workspace = std::iter::once(&self.root_path)
            .chain(self.extra_roots.iter())
            .any(|root| pending.path.starts_with(root));
        if pending.root_epoch != self.root_epoch || !in_workspace {
            self.pending_reveal = None;
            return;
        }
        if self.flat_cache.is_none() {
            self.rebuild_flat_cache();
        }
        let index = self.flat_cache.as_ref().and_then(|flat| {
            flat.iter()
                .position(|row| row.entry.path == pending.path)
                .or_else(|| {
                    flat.iter().position(|row| {
                        self.compact_roots.get(&row.entry.path) == Some(&pending.path)
                    })
                })
        });
        if let Some(index) = index {
            self.selected_path = Some(pending.path.clone());
            self.selected_paths.clear();
            self.selected_paths.insert(pending.path.clone());
            self.selection_anchor = Some(pending.path);
            self.scroll_handle
                .scroll_to_item(index, gpui::ScrollStrategy::Center);
            self.pending_reveal = None;
        }
    }

    /// 把 `directory` 的子项按展开状态追加到 `result`；`directory` 自身的行由调用方负责。
    ///
    /// `parent` 是 `directory` 那一行的行号（根目录为 `None`），子行的 `parent` 都指向它。
    fn build_flat_list(
        &mut self,
        directory: &Path,
        depth: usize,
        parent: Option<usize>,
        result: &mut Vec<FlatRow>,
    ) {
        /// 异常远程符号链接可能让路径字符串无限增长；这是总量保险而非目录深度限制。
        const MAX_FLAT_ROWS: usize = 100_000;
        const MAX_COMPACT_SEGMENTS: usize = 256;
        enum Frame {
            /// 目录路径、子项的缩进层级、目录自身的行号。
            Directory(PathBuf, usize, Option<usize>),
            /// 条目、缩进层级、所在目录的行号。
            Entry(FileEntry, usize, Option<usize>),
            /// 离开目录：解除环检测标记。
            Exit(PathBuf),
        }
        // 环检测用路径本身而不是 `canonicalize`：展开/折叠、watcher 事件都会触发拍平，
        // 对每个目录各做一次 `realpath` syscall 代价太高。这里只在同一祖先链上比较，
        // 符号链接成环时路径会重复，同样能识别出来。
        let mut active_directories: HashSet<PathBuf> = HashSet::new();
        let mut stack = vec![Frame::Directory(directory.to_path_buf(), depth, parent)];
        while let Some(frame) = stack.pop() {
            if result.len() >= MAX_FLAT_ROWS {
                log::warn!("文件树拍平达到 {MAX_FLAT_ROWS} 行保险上限，停止继续展开");
                break;
            }
            match frame {
                Frame::Exit(path) => {
                    active_directories.remove(&path);
                }
                Frame::Directory(directory, depth, parent) => {
                    if !active_directories.insert(directory.clone()) {
                        continue;
                    }
                    stack.push(Frame::Exit(directory.clone()));
                    if let Some(editing) = &self.editing
                        && let TreeEditMode::Create {
                            parent: edit_parent,
                            kind,
                            proposed,
                        } = &editing.mode
                        && edit_parent == &directory
                    {
                        result.push(FlatRow {
                            entry: FileEntry {
                                name: proposed.clone(),
                                path: edit_parent.join(proposed),
                                kind: kind.clone(),
                                size: 0,
                                symlink_target_is_dir: false,
                            },
                            depth,
                            parent,
                            end: 0,
                        });
                    }
                    if let Some(entries) = self.loader.get_cached(&directory).cloned() {
                        for entry in entries.into_iter().rev() {
                            stack.push(Frame::Entry(entry, depth, parent));
                        }
                    }
                }
                Frame::Entry(entry, depth, parent) => {
                    let is_directory = entry.is_dir();
                    let mut displayed = entry.clone();
                    if is_directory && self.compact_folders {
                        let start = entry.path.clone();
                        let mut current = entry.path.clone();
                        let mut names = vec![entry.name.clone()];
                        let mut compact_seen = HashSet::new();
                        compact_seen.insert(current.clone());
                        for _ in 0..MAX_COMPACT_SEGMENTS {
                            let only_child = self.loader.get_cached(&current).and_then(
                                |children| match children.as_slice() {
                                    [child] if child.is_dir() => Some(child.clone()),
                                    _ => None,
                                },
                            );
                            let Some(child) = only_child else {
                                break;
                            };
                            if !compact_seen.insert(child.path.clone()) {
                                break;
                            }
                            names.push(child.name.clone());
                            current = child.path;
                        }
                        if current != start {
                            displayed.path = current.clone();
                            displayed.name = names.join("/");
                            self.compact_roots.insert(current, start);
                        }
                    }
                    let is_expanded =
                        is_directory && self.expanded_folders.contains(&displayed.path);
                    let row = result.len();
                    result.push(FlatRow {
                        entry: displayed.clone(),
                        depth,
                        parent,
                        end: row + 1,
                    });
                    if is_expanded {
                        stack.push(Frame::Directory(displayed.path, depth + 1, Some(row)));
                    }
                }
            }
        }
        // 自下而上回填子树结束位置：子行把祖先链上各层的 `end` 推到自己之后。
        for index in (0..result.len()).rev() {
            if let Some(parent) = result[index].parent {
                let child_end = result[index].end;
                if let Some(parent_row) = result.get_mut(parent) {
                    parent_row.end = parent_row.end.max(child_end);
                }
            }
        }
    }

    /// 折叠全部文件夹（VSCode Collapse Folders：保留根目录展开）。
    pub(super) fn collapse_all(&mut self, cx: &mut Context<Self>) {
        self.cancel_editing(cx);
        self.expanded_folders.clear();
        self.root_expanded = true;
        self.invalidate_flat_cache();
        cx.notify();
    }

    /// 折叠 `path` 之前调用：把随之隐藏的后代行移出选区，主选中项落到被折叠的这一行。
    ///
    /// 依赖拍平表里的子树范围，不需要重新遍历；否则折叠后选区仍指向看不见的行，
    /// 接着按删除键会作用在用户看不到的文件上。
    fn collapse_selection_into(&mut self, path: &Path) {
        if self.flat_cache.is_none() {
            self.rebuild_flat_cache();
        }
        let Some(hidden) = self.flat_cache.as_ref().and_then(|flat| {
            let index = flat.iter().position(|row| row.entry.path == path)?;
            let end = flat[index].end.min(flat.len());
            (index + 1 < end).then(|| {
                flat[index + 1..end]
                    .iter()
                    .map(|row| row.entry.path.clone())
                    .collect::<Vec<_>>()
            })
        }) else {
            return;
        };
        if hidden.is_empty() {
            return;
        }
        let was_primary = self
            .selected_path
            .as_ref()
            .is_some_and(|selected| hidden.contains(selected));
        for row in &hidden {
            self.selected_paths.remove(row);
        }
        if was_primary {
            self.selected_path = Some(path.to_path_buf());
            self.selected_paths.insert(path.to_path_buf());
        } else if self.selected_path.is_none() {
            self.selected_path = self.selected_paths.iter().next().cloned();
        }
        if self
            .selection_anchor
            .as_ref()
            .is_some_and(|anchor| hidden.contains(anchor))
        {
            self.selection_anchor = self.selected_path.clone();
        }
    }

    /// 在当前 `flat_cache` 中找到 `path` 所在行号及其展开的子孙范围 `(parent, start, end)`。
    fn find_descendant_span(&self, path: &Path) -> Option<(usize, usize, usize)> {
        let flat = self.flat_cache.as_ref()?;
        let parent = flat.iter().position(|r| r.entry.path == path)?;
        let parent_depth = flat[parent].depth;
        let start = parent + 1;
        let mut end = start;
        while end < flat.len() && flat[end].depth > parent_depth {
            end += 1;
        }
        Some((parent, start, end))
    }

    pub(crate) fn toggle_folder_expanded(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.flat_cache.is_none() {
            self.rebuild_flat_cache();
        }
        self.tree_motion = None;
        self.pending_expand_motion = None;

        if self.expanded_folders.contains(&path) {
            let collapse_snapshot = if !cfg!(test) {
                self.find_descendant_span(&path).and_then(|(parent, start, end)| {
                    let flat = self.flat_cache.as_ref()?;
                    let removed = flat[start..end].to_vec();
                    (!removed.is_empty()).then_some((parent, removed))
                })
            } else {
                None
            };

            self.collapse_selection_into(&path);
            self.expanded_folders.remove(&path);
            self.loader.clear_pending_refresh_for(&path);
            self.refresh_debounce.retain(|p, _| !p.starts_with(&path));
            self.load_retry_tasks.retain(|p, _| !p.starts_with(&path));
            self.load_failures.retain(|p, _| !p.starts_with(&path));
            if !self.loader.is_local() {
                let to_unwatch: Vec<PathBuf> = self
                    .watched_paths
                    .iter()
                    .filter(|p| p.starts_with(&path))
                    .cloned()
                    .collect();
                let backend = self.loader.backend();
                for p in to_unwatch {
                    cx.unwatch_remote_path(&p, backend);
                    self.watched_paths.remove(&p);
                }
            }
            self.invalidate_flat_cache();
            self.rebuild_flat_cache();
            if let Some((parent, removed)) = collapse_snapshot {
                let count = removed.len();
                self.tree_motion = Some(TreeMotion {
                    parent,
                    count,
                    expanding: false,
                    removed,
                    started_at: std::time::Instant::now(),
                });
            }
        } else {
            self.expanded_folders.insert(path.clone());
            self.refresh_debounce.remove(&path);
            self.clear_load_failure(&path);
            if self.loader.has_cached(&path) {
                if !self.loader.is_shared_cache_fresh(&path) {
                    self.spawn_background_refresh(path.clone(), cx);
                }
            } else {
                self.load_directory(path.clone(), cx);
            }
            if !self.loader.is_local() && self.watched_paths.insert(path.clone()) {
                cx.watch_remote_path(&path, self.loader.backend().clone());
            }
            self.prefetch_dir_first_files(&path, cx);
            self.invalidate_flat_cache();
            self.rebuild_flat_cache();
            if !cfg!(test)
                && let Some((parent, start, end)) = self.find_descendant_span(&path)
            {
                let count = end.saturating_sub(start);
                if count > 0 {
                    self.tree_motion = Some(TreeMotion {
                        parent,
                        count,
                        expanding: true,
                        removed: Vec::new(),
                        started_at: std::time::Instant::now(),
                    });
                } else if !self.loader.has_cached(&path) {
                    self.pending_expand_motion = Some((path, std::time::Instant::now()));
                }
            }
        }
        cx.notify();
    }

    fn toggle_dir_recursively(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        const EXPAND_BUDGET: usize = 2_000;
        if self.expanded_folders.contains(&path) {
            self.expanded_folders
                .retain(|expanded| !expanded.starts_with(&path));
            self.invalidate_flat_cache();
            cx.notify();
            return;
        }
        let backend = self.loader.backend().clone();
        let root_epoch = self.root_epoch;
        let weak = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    smol::unblock(move || {
                        let mut pending = vec![path.clone()];
                        let mut listings = Vec::new();
                        let mut limited = false;
                        while let Some(dir) = pending.pop() {
                            if listings.len() >= EXPAND_BUDGET {
                                limited = true;
                                break;
                            }
                            let entries = match backend.read_dir(&dir) {
                                Ok(entries) => entries,
                                Err(error) => {
                                    log::warn!("递归展开读取失败 {}: {error}", dir.display());
                                    continue;
                                }
                            };
                            for entry in entries.iter().filter(|entry| entry.is_dir()) {
                                pending.push(entry.path.clone());
                            }
                            listings.push((dir, entries));
                        }
                        (listings, limited)
                    })
                    .await
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.root_epoch != root_epoch {
                    return;
                }
                let (listings, limited) = result;
                for (dir, entries) in listings {
                    this.loader.set_shared_cache(&dir, entries.clone());
                    this.loader.update_cached(&dir, entries);
                    this.expanded_folders.insert(dir);
                }
                if limited {
                    log::warn!("递归展开达到 {EXPAND_BUDGET} 个目录上限，已停止后续展开");
                }
                this.invalidate_flat_cache();
                this.settle_pending_reveal();
                cx.notify();
            });
        })
        .detach();
    }

    fn select_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.selected_path = Some(path.clone());
        self.selected_paths.clear();
        self.selected_paths.insert(path.clone());
        self.selection_anchor = Some(path);
        cx.notify();
    }

    pub(crate) fn is_selected(&self, path: &Path) -> bool {
        self.selected_paths.contains(path)
            || self
                .compact_roots
                .get(path)
                .is_some_and(|root| self.selected_paths.contains(root))
    }

    /// 点击选择：普通点击单选，Cmd/Ctrl 切换，Shift 以锚点扩展可见行范围。
    fn select_with_modifiers(
        &mut self,
        path: PathBuf,
        row_index: usize,
        modifiers: gpui::Modifiers,
    ) {
        if modifiers.shift {
            let anchor_index = self.selection_anchor.as_ref().and_then(|anchor| {
                self.flat_cache
                    .as_ref()?
                    .iter()
                    .position(|row| row.entry.path == *anchor)
            });
            if let Some(anchor_index) = anchor_index {
                let range = anchor_index.min(row_index)..=anchor_index.max(row_index);
                self.selected_paths.clear();
                let rows = self.flat_cache.as_ref().and_then(|flat| {
                    // 监听器来自已绘制帧；watcher 可能已经重建 flat_cache。
                    // 旧索引必须仍指向当前点击项，否则范围选择退化为安全单选。
                    flat.get(row_index)
                        .filter(|row| row.entry.path == path)
                        .and_then(|_| flat.get(range))
                });
                if let Some(rows) = rows {
                    for row in rows {
                        self.selected_paths.insert(row.entry.path.clone());
                    }
                } else {
                    self.selected_paths.insert(path.clone());
                    self.selection_anchor = Some(path.clone());
                }
            } else {
                self.selected_paths.clear();
                self.selected_paths.insert(path.clone());
                self.selection_anchor = Some(path.clone());
            }
        } else if crate::keymap::is_secondary(&modifiers) {
            if !self.selected_paths.remove(&path) {
                self.selected_paths.insert(path.clone());
            }
            self.selection_anchor = Some(path.clone());
        } else {
            self.selected_paths.clear();
            self.selected_paths.insert(path.clone());
            self.selection_anchor = Some(path.clone());
        }
        self.selected_path = self
            .selected_paths
            .contains(&path)
            .then_some(path)
            .or_else(|| self.selected_paths.iter().next().cloned());
    }

    /// 返回批量操作应处理的根项：已选目录覆盖其后代，避免重复移动/删除。
    pub(crate) fn selected_operation_paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self
            .selected_paths
            .iter()
            .filter(|path| **path != self.root_path)
            .filter(|path| {
                !path.ancestors().skip(1).any(|ancestor| {
                    ancestor != self.root_path && self.selected_paths.contains(ancestor)
                })
            })
            .cloned()
            .collect();
        paths.sort();
        paths
    }

    fn select_row(&mut self, index: usize, extend: bool) {
        let Some(entry) = self
            .flat_cache
            .as_ref()
            .and_then(|flat| flat.get(index))
            .map(|row| row.entry.clone())
        else {
            return;
        };
        if extend {
            self.select_with_modifiers(
                entry.path,
                index,
                gpui::Modifiers {
                    shift: true,
                    ..Default::default()
                },
            );
        } else {
            self.selected_path = Some(entry.path.clone());
            self.selected_paths.clear();
            self.selected_paths.insert(entry.path.clone());
            self.selection_anchor = Some(entry.path);
        }
        self.scroll_handle
            .scroll_to_item(index, gpui::ScrollStrategy::Nearest);
    }

    fn set_hovered_path(&mut self, path: PathBuf, hovered: bool, cx: &mut Context<Self>) {
        if hovered {
            self.hovered_path = Some(path.clone());
            // P1 预取：悬停文件 80ms 后后台拉取 <128K 文本，二次点击秒开
            self.schedule_prefetch(path, cx);
        } else if self.hovered_path.as_ref() == Some(&path) {
            self.hovered_path = None;
        }
        cx.notify();
    }

    /// Prefetch a hovered file if it is a small remote file not yet cached.
    fn schedule_prefetch(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.loader.is_local()
            || self.prefetch_tasks.len() >= 8
            || self.prefetch_tasks.contains_key(&path)
        {
            return;
        }
        let Some(ssh_cfg) = self.loader.ssh_config().cloned() else {
            return;
        };
        if RemoteFileTreeCache::global()
            .lock()
            .is_file_fresh(&ssh_cfg, &path)
        {
            return;
        }
        if self.is_large_or_non_file(&path) {
            return;
        }
        self.spawn_prefetch_task(path, ssh_cfg, Duration::from_millis(80), true, cx);
    }

    /// Prefetch the first few small files in a newly loaded directory.
    fn prefetch_dir_first_files(&mut self, dir: &Path, cx: &mut Context<Self>) {
        if self.loader.is_local() {
            return;
        }
        let Some(entries) = self.loader.get_cached(dir).cloned() else {
            return;
        };
        if entries.len() > 200 || self.prefetch_tasks.len() >= 8 {
            return;
        };
        let Some(ssh_cfg) = self.loader.ssh_config().cloned() else {
            return;
        };
        let mut spawned = 0;
        for entry in entries.iter().filter(|e| e.kind == FileEntryKind::File) {
            if spawned >= 3 {
                break;
            }
            if entry.size > 128 * 1024 {
                continue;
            }
            let path = &entry.path;
            if self.prefetch_tasks.contains_key(path) {
                continue;
            }
            let cache = RemoteFileTreeCache::global().lock();
            if cache.is_file_fresh(&ssh_cfg, path)
                || cache.get_file_content(&ssh_cfg, path).is_some()
            {
                continue;
            }
            drop(cache);
            self.spawn_prefetch_task(
                path.clone(),
                ssh_cfg.clone(),
                Duration::from_millis(150),
                false,
                cx,
            );
            spawned += 1;
        }
    }

    fn is_large_or_non_file(&self, path: &Path) -> bool {
        let Some(parent) = path.parent() else {
            return false;
        };
        let Some(entries) = self.loader.get_cached(parent) else {
            return false;
        };
        entries
            .iter()
            .find(|e| e.path == path)
            .is_some_and(|e| e.kind != FileEntryKind::File || e.size > 128 * 1024)
    }

    fn spawn_prefetch_task(
        &mut self,
        path: PathBuf,
        ssh_cfg: SshConnectionConfig,
        delay: Duration,
        check_hover: bool,
        cx: &mut Context<Self>,
    ) {
        let backend = self.loader.backend().clone();
        let weak = cx.weak_entity();
        let task_path = path.clone();
        let task_cfg = ssh_cfg.clone();
        let task = cx.spawn(async move |_, cx| {
            cx.background_executor().timer(delay).await;
            if check_hover {
                let still_hovered = weak
                    .update(cx, |this, _| this.hovered_path.as_ref() == Some(&task_path))
                    .unwrap_or(false);
                if !still_hovered {
                    let _ = weak.update(cx, |this, _| {
                        this.prefetch_tasks.remove(&task_path);
                    });
                    return;
                }
            }
            let result = cx
                .background_executor()
                .spawn({
                    let backend = backend.clone();
                    let path = task_path.clone();
                    // 关键性能：用 `read_preview_bytes(128KB)` 替代全量读，
                    // 先 metadata 预检，超限直接跳过，避免大文件浪费 IO/RTT。
                    // 同样是同步 SFTP，挪到阻塞线程池执行。
                    async move {
                        smol::unblock(move || backend.read_preview_bytes(&path, 128 * 1024)).await
                    }
                })
                .await;
            if let Ok(Some(bytes)) = result
                && bytes.len() <= 128 * 1024
                && !crate::ssh::sftp_fs::is_binary_bytes(&bytes)
            {
                let decoded = crate::editor::encoding::decode_bytes(&bytes);
                RemoteFileTreeCache::global().lock().insert_file_content(
                    &task_cfg,
                    &task_path,
                    decoded.text,
                    decoded.encoding,
                    // hover/目录预取只进内存缓存，不落盘（隐私边界）：
                    // 此前鼠标划过服务器上的 .env / 私钥即明文持久化
                    // 到 sftp_cache.json 且无过期机制。
                    false,
                );
            }
            let _ = weak.update(cx, |this, _| {
                this.prefetch_tasks.remove(&task_path);
            });
        });
        self.prefetch_tasks.insert(path, task);
    }

    pub(super) fn toggle_compact_folders(&mut self, cx: &mut Context<Self>) {
        self.compact_folders = !self.compact_folders;
        self.invalidate_flat_cache();
        cx.notify();
    }

    pub(super) fn refresh_all_loaded(&mut self, cx: &mut Context<Self>) {
        let root = self.root_path.clone();
        let mut dirs = vec![root.clone()];
        dirs.extend(
            self.loader
                .cached_paths()
                .into_iter()
                .filter(|path| path.starts_with(&root)),
        );
        dirs.sort();
        dirs.dedup();
        for dir in dirs {
            self.clear_load_failure(&dir);
            self.refresh_directory(dir, cx);
        }
    }

    fn selected_flat_entry(&self) -> Option<(usize, FileEntry, usize)> {
        let selected = self.selected_path.as_ref()?;
        self.flat_cache
            .as_ref()?
            .iter()
            .enumerate()
            .find_map(|(index, row)| {
                (row.entry.path == *selected).then_some((index, row.entry.clone(), row.depth))
            })
    }

    fn open_selected_from_keyboard(&mut self, cx: &mut Context<Self>) {
        let Some((_, entry, _)) = self.selected_flat_entry() else {
            return;
        };
        if entry.is_dir() {
            self.toggle_folder_expanded(entry.path, cx);
            return;
        }
        let selected = self.selected_operation_paths();
        let flat = self.flat_cache.clone().unwrap_or_default();
        for path in selected {
            if flat
                .iter()
                .any(|row| row.entry.path == path && !row.entry.is_dir())
            {
                cx.emit(FileTreeEvent::OpenFile {
                    path,
                    ssh_config: self.event_ssh_config(),
                });
            }
        }
    }

    fn typeahead_select(&mut self, text: &str) {
        const RESET_AFTER: Duration = Duration::from_millis(800);
        let now = std::time::Instant::now();
        let mut query = self
            .typed
            .take()
            .filter(|(_, at)| now.duration_since(*at) < RESET_AFTER)
            .map(|(query, _)| query)
            .unwrap_or_default();
        query.push_str(&text.to_lowercase());
        self.typed = Some((query.clone(), now));
        let Some(flat) = &self.flat_cache else {
            return;
        };
        let current = self
            .selected_flat_entry()
            .map(|(index, _, _)| index)
            .unwrap_or(0);
        let start = if query.chars().count() == 1 {
            (current + 1) % flat.len().max(1)
        } else {
            current
        };
        let index = (0..flat.len())
            .map(|offset| (start + offset) % flat.len())
            .find(|index| flat[*index].entry.name.to_lowercase().starts_with(&query));
        if let Some(index) = index {
            self.select_row(index, false);
        }
    }

    fn handle_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing.is_some() {
            return;
        }
        if self.flat_cache.is_none() {
            self.rebuild_flat_cache();
        }
        let len = self.flat_cache.as_ref().map_or(0, Vec::len);
        if len == 0 {
            return;
        }
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        let current = self
            .selected_flat_entry()
            .map(|(index, _, _)| index)
            .unwrap_or(0);
        let mut handled = true;
        match key {
            "up" => self.select_row(current.saturating_sub(1), modifiers.shift),
            "down" => self.select_row((current + 1).min(len - 1), modifiers.shift),
            "home" => self.select_row(0, modifiers.shift),
            "end" => self.select_row(len - 1, modifiers.shift),
            "pageup" => self.select_row(current.saturating_sub(10), modifiers.shift),
            "pagedown" => self.select_row((current + 10).min(len - 1), modifiers.shift),
            "left" => {
                if let Some((index, entry, depth)) = self.selected_flat_entry() {
                    if entry.is_dir() && self.expanded_folders.contains(&entry.path) {
                        self.toggle_folder_expanded(entry.path, cx);
                    } else if depth > 0 {
                        // 父行索引就在拍平表里，不必从当前行往回逐行找层级。
                        let parent = self
                            .flat_cache
                            .as_ref()
                            .and_then(|flat| flat.get(index))
                            .and_then(|row| row.parent);
                        if let Some(parent) = parent {
                            self.select_row(parent, modifiers.shift);
                        }
                    }
                }
            }
            "right" => {
                if let Some((_, entry, _)) = self.selected_flat_entry()
                    && entry.is_dir()
                {
                    if !self.expanded_folders.contains(&entry.path) {
                        self.toggle_folder_expanded(entry.path, cx);
                    } else {
                        self.select_row((current + 1).min(len - 1), modifiers.shift);
                    }
                }
            }
            "enter" | "return" => self.open_selected_from_keyboard(cx),
            "f2" => {
                if let Some((_, entry, _)) = self.selected_flat_entry() {
                    self.start_rename(&entry, window, cx);
                }
            }
            "delete" | "backspace" => {
                if let Some((_, entry, _)) = self.selected_flat_entry() {
                    self.start_delete(&entry, window, cx);
                }
            }
            "escape" if self.selected_paths.len() > 1 => {
                if let Some(path) = self.selected_path.clone() {
                    self.select_path(path, cx);
                }
            }
            "escape" => cx.emit(FileTreeEvent::FocusActiveTerminal),
            "c" if crate::keymap::is_secondary(&modifiers) => {
                self.copy_selection_to_clipboard(false, cx);
            }
            "x" if crate::keymap::is_secondary(&modifiers) => {
                self.copy_selection_to_clipboard(true, cx);
            }
            "v" if crate::keymap::is_secondary(&modifiers) => {
                let target = self.selected_directory();
                self.paste_into_tree(target, cx);
            }
            "a" if crate::keymap::is_secondary(&modifiers) => {
                self.selected_paths = self
                    .flat_cache
                    .as_ref()
                    .into_iter()
                    .flat_map(|flat| flat.iter())
                    .map(|row| row.entry.path.clone())
                    .collect();
            }
            _ => {
                handled = false;
                if !crate::keymap::is_secondary(&modifiers)
                    && !modifiers.control
                    && !modifiers.alt
                    && let Some(text) = event.keystroke.key_char.as_deref()
                    && !text.chars().any(char::is_control)
                {
                    self.typeahead_select(text);
                    handled = true;
                }
            }
        }
        if handled {
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn run_tree_tool(&mut self, tool: TreeTool, window: &mut Window, cx: &mut Context<Self>) {
        match tool {
            TreeTool::NewFile => {
                self.start_create(self.root_path.clone(), FileEntryKind::File, window, cx)
            }
            TreeTool::NewFolder => {
                self.start_create(self.root_path.clone(), FileEntryKind::Directory, window, cx)
            }
            TreeTool::Refresh => self.refresh_all_loaded(cx),
            TreeTool::CollapseAll => self.collapse_all(cx),
            TreeTool::LocateActive => cx.emit(FileTreeEvent::LocateActiveFile),
        }
    }

    fn render_root_tool_button(
        &self,
        id: &'static str,
        icon: Icon,
        tool: TreeTool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = cx.theme().ui;
        let tooltip = match tool {
            TreeTool::NewFile => "新建文件",
            TreeTool::NewFolder => "新建文件夹",
            TreeTool::Refresh => "刷新",
            TreeTool::CollapseAll => "折叠全部",
            TreeTool::LocateActive => "定位当前文件",
        };
        div()
            .id(id)
            // 容器贴近图标：24px 容器 + 22px 图标，只有 1px 呼吸空间，
            // 视觉上更像一组紧凑的图标而不是一排按钮。
            .w(px(24.0))
            .h(px(24.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .cursor_pointer()
            .tooltip(Tooltip::text(tooltip))
            .hover(|style| style.bg(theme.title_bar_hover))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.run_tree_tool(tool, window, cx);
                }),
            )
            .child(
                svg()
                    .size(px(22.0))
                    .text_color(theme.text)
                    .path(icon.path()),
            )
            .into_any_element()
    }

    fn render_root_toolbar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex_none()
            .flex()
            .items_center()
            // 无间隙：按钮之间只靠各自的图标留白分隔，整体更紧凑。
            .gap(px(0.0))
            .child(self.render_root_tool_button(
                "file-tree-new-file",
                Icon::FileIcon("icons/winc-new-file.svg"),
                TreeTool::NewFile,
                cx,
            ))
            .child(self.render_root_tool_button(
                "file-tree-new-folder",
                Icon::FileIcon("icons/winc-new-folder.svg"),
                TreeTool::NewFolder,
                cx,
            ))
            .child(self.render_root_tool_button(
                "file-tree-refresh",
                Icon::FileIcon("icons/winc-refresh.svg"),
                TreeTool::Refresh,
                cx,
            ))
            .child(self.render_root_tool_button(
                "file-tree-collapse-all",
                Icon::FileIcon("icons/winc-collapse-all.svg"),
                TreeTool::CollapseAll,
                cx,
            ))
            .child(self.render_root_tool_button(
                "file-tree-locate-active",
                Icon::FileIcon("icons/winc-locate.svg"),
                TreeTool::LocateActive,
                cx,
            ))
            .into_any_element()
    }

    fn schedule_drag_expand(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.expanded_folders.contains(&path) {
            return;
        }
        if self
            .drag_hover
            .as_ref()
            .is_some_and(|(current, _)| current == &path)
        {
            return;
        }
        self.drag_hover = Some((path.clone(), std::time::Instant::now()));
        self.drag_expand_task = None;
        let weak = cx.weak_entity();
        self.drag_expand_task = Some(cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(600))
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this
                    .drag_hover
                    .as_ref()
                    .is_some_and(|(current, _)| current == &path)
                {
                    this.drag_hover = None;
                    this.toggle_folder_expanded(path, cx);
                }
            });
        }));
    }

    pub(super) fn clear_drag_expand(&mut self) {
        self.drag_hover = None;
        self.drag_expand_task = None;
    }

    fn auto_scroll_for_drag(&mut self, event: &gpui::DragMoveEvent<DraggedTreeEntry>) {
        let y = event.event.position.y;
        let top = event.bounds.origin.y;
        let bottom = event.bounds.bottom();
        let edge = px(LIST_ROW_HEIGHT);
        let len = self.flat_cache.as_ref().map_or(0, Vec::len);
        if len == 0 {
            return;
        }
        if y < top + edge && self.visible_range.start > 0 {
            self.scroll_handle
                .scroll_to_item(self.visible_range.start - 1, gpui::ScrollStrategy::Nearest);
        } else if y > bottom - edge {
            self.scroll_handle.scroll_to_item(
                self.visible_range.end.min(len - 1),
                gpui::ScrollStrategy::Nearest,
            );
        }
    }

    pub(super) fn add_workspace_folder_prompt(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.loader.is_local() {
            return;
        }
        let picker = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("添加文件夹到当前工作区".into()),
        });
        let weak = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(paths))) = picker.await else {
                return;
            };
            let _ = weak.update(cx, |this, cx| {
                for path in paths {
                    let path = std::fs::canonicalize(&path).unwrap_or(path);
                    let overlaps = std::iter::once(&this.root_path)
                        .chain(this.extra_roots.iter())
                        .any(|root| path.starts_with(root) || root.starts_with(&path));
                    if overlaps || !path.is_dir() {
                        continue;
                    }
                    cx.watch_recursive_path(&path);
                    this.load_directory(path.clone(), cx);
                    this.extra_roots.push(path);
                }
                this.invalidate_flat_cache();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn remove_extra_root(&mut self, root: &Path, cx: &mut Context<Self>) {
        self.extra_roots.retain(|path| path != root);
        self.collapsed_extra_roots.remove(root);
        self.expanded_folders.retain(|path| !path.starts_with(root));
        self.selected_paths.retain(|path| !path.starts_with(root));
        self.loader.remove_cached_recursive(root);
        if self.loader.is_local() {
            cx.unwatch_recursive_path(root);
        }
        self.invalidate_flat_cache();
        cx.notify();
    }

    fn render_extra_root_rows(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.extra_roots
            .clone()
            .into_iter()
            .map(|root| {
                let is_expanded = !self.collapsed_extra_roots.contains(&root);
                let click_root = root.clone();
                let right_root = root.clone();
                let drop_root = root.clone();
                let move_root = root.clone();
                let theme = cx.theme().ui;
                let name = root
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| root.display().to_string())
                    .to_uppercase();
                div()
                    .id(format!("file-tree-extra-root-{}", root.display()))
                    .w_full()
                    .h(px(LIST_ROW_HEIGHT))
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(3.0))
                    .cursor_pointer()
                    .tooltip(Tooltip::text(root.to_string_lossy().into_owned()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.folder_anim_epochs
                            .entry(click_root.clone())
                            .and_modify(|e| *e = e.wrapping_add(1))
                            .or_insert(1);
                        this.tree_motion = None;
                        if !this.collapsed_extra_roots.remove(&click_root) {
                            this.collapsed_extra_roots.insert(click_root.clone());
                        } else if !this.loader.has_cached(&click_root) {
                            this.load_directory(click_root.clone(), cx);
                        }
                        this.invalidate_flat_cache();
                        cx.notify();
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.open_context_menu_for_extra_root(
                                right_root.clone(),
                                event.position,
                                window,
                                cx,
                            );
                        }),
                    )
                    .on_drop(
                        cx.listener(move |this, paths: &gpui::ExternalPaths, _, cx| {
                            this.drop_external_paths(paths.paths(), &drop_root, cx);
                        }),
                    )
                    .on_drop(
                        cx.listener(move |this, dragged: &DraggedTreeEntry, window, cx| {
                            let copy = window.modifiers().alt;
                            this.drop_tree_entry(dragged, &move_root, copy, cx);
                        }),
                    )
                    .child({
                        let epoch = self.folder_anim_epochs.get(&root).copied().unwrap_or(0);
                        div()
                            .w(px(12.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(animated_tree_chevron(
                                gpui::SharedString::from(format!(
                                    "file-tree-extra-chevron-{}-{epoch}",
                                    root.display()
                                )),
                                px(9.0),
                                theme.text_subtle.opacity(0.85),
                                is_expanded,
                                epoch,
                            ))
                    })
                    .child(
                        svg()
                            .size(px(14.0))
                            .text_color(theme.accent)
                            .path(Icon::Folder.path()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(name),
                    )
                    .into_any_element()
            })
            .collect()
    }

    fn render_root_row(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let root_path = self.root_path.clone();
        let is_expanded = self.root_expanded;
        let is_hovered = self.hovered_path.as_ref() == Some(&root_path);
        let theme = cx.theme().ui;
        let display_name = root_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| root_path.to_string_lossy().to_string())
            .to_uppercase();

        let row_background = if is_hovered {
            theme.tab_hover_background
        } else {
            theme.elevated_background.opacity(0.0)
        };

        // 悬停检测挂在「标题区」，与被高亮的元素是同一个 —— 否则鼠标停在
        // 工具条上也会点亮文件夹底色。
        let label_hover_path = root_path.clone();
        let drop_root = root_path.clone();
        let move_root = root_path.clone();
        let row = div()
            .id("sidebar-file-tree-root")
            .w_full()
            // 根行高度自适应（`min_h` 而非固定 `h`）：右侧工具条按钮是
            // 24px 容器 + 22px 图标，用最小高度保证按钮不被裁切，同时
            // 其余行仍按 `LIST_ROW_HEIGHT` 排。
            .min_h(px(LIST_ROW_HEIGHT))
            .pl(px(4.0))
            .cursor_pointer()
            // 注意：悬停高亮与点击折叠都挂在**标题区**（见下方
            // `sidebar-file-tree-root-label`），那一块才是「文件夹本身」。
            // 行级只保留右键菜单与拖放，鼠标停在工具条上不会点亮文件夹。
            // 右键：根目录菜单（新建 / 折叠全部；根不可重命名 / 删除）
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_context_menu_for_root(event.position, window, cx);
                }),
            )
            // 拖放目标：OS 文件拖入（上传）与树内条目拖入（移动）都落到根目录
            .drag_over::<gpui::ExternalPaths>(|style, _paths, _window, cx| {
                style
                    .bg(cx.theme().ui.drop_target)
                    .border_1()
                    .border_color(cx.theme().ui.drop_target_border)
            })
            .on_drop(
                cx.listener(move |this, paths: &gpui::ExternalPaths, _window, cx| {
                    this.drop_external_paths(paths.paths(), &drop_root, cx);
                }),
            )
            .drag_over::<DraggedTreeEntry>(|style, _dragged, _window, cx| {
                style
                    .bg(cx.theme().ui.drop_target)
                    .border_1()
                    .border_color(cx.theme().ui.drop_target_border)
            })
            .on_drop(
                cx.listener(move |this, dragged: &DraggedTreeEntry, window, cx| {
                    let copy = window.modifiers().alt;
                    this.drop_tree_entry(dragged, &move_root, copy, cx);
                }),
            );

        let row = row.child(
            div()
                .w_full()
                .h_full()
                .pl(px(2.0))
                .flex()
                .items_center()
                .gap(px(2.0))
                // 悬停底色只作用于左侧「文件夹本身」那一段（箭头 + 图标 +
                // 名字），右侧工具条是独立按钮组，不该被一起高亮。
                .child(
                    div()
                        .id("sidebar-file-tree-root-label")
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .rounded(px(4.0))
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .bg(row_background)
                        .on_hover(cx.listener(move |this, hovered, _, cx| {
                            this.set_hovered_path(label_hover_path.clone(), *hovered, cx);
                        }))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _window, cx| {
                                this.root_expanded = !this.root_expanded;
                                this.root_anim_epoch = this.root_anim_epoch.wrapping_add(1);
                                this.invalidate_flat_cache();
                                cx.notify();
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .w(px(12.0))
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(animated_tree_chevron(
                                            ("file-tree-root-chevron", self.root_anim_epoch),
                                            px(9.0),
                                            theme.text_subtle.opacity(0.85),
                                            is_expanded,
                                            self.root_anim_epoch,
                                        )),
                                )
                                .child(
                                    svg()
                                        .size(px(14.0))
                                        .text_color(theme.accent)
                                        .path(Icon::Folder.path()),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .truncate()
                                .text_sm()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(display_name),
                        ),
                )
                // 按需求固定在顶层目录名后面，而不是文件/搜索/Git 标签栏。
                .child(self.render_root_toolbar(cx)),
        );
        row.into_any_element()
    }

    fn render_sticky_folders(
        &self,
        visible_start: usize,
        theme: &UiTheme,
        entity: &gpui::Entity<Self>,
        max_rows: usize,
    ) -> SmallVec<[AnyElement; 8]> {
        let Some(flat) = self.flat_cache.as_ref() else {
            return SmallVec::new();
        };
        let ancestors = Self::sticky_ancestors(flat, visible_start, max_rows);

        ancestors
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let is_last = index == ancestors.len() - 1;
                self.render_sticky_row(&row.entry, row.depth + 1, is_last, theme, entity)
                    .into_any()
            })
            .collect()
    }

    /// 计算需要贴顶显示的祖先目录（`depth` 为相对列表的显示缩进）。
    ///
    /// 只保留「已经滚出视口顶部」的祖先：它们对应的真实行不可见，贴顶副本才
    /// 不会与真实行重叠。若把仍然可见的行也复制一份，一次点击会被粘性行和真实
    /// 行各处理一遍（先折叠、再展开），表现为文件夹「关了又开、永远关不上」。
    ///
    /// 顺着拍平表里的父行索引往上走，代价只与深度有关，与可见行之上有多少行无关。
    fn sticky_ancestors(flat: &[FlatRow], visible_start: usize, max_rows: usize) -> Vec<&FlatRow> {
        let mut ancestors: Vec<&FlatRow> = Vec::new();
        let mut current = flat.get(visible_start).and_then(|row| row.parent);
        while let Some(index) = current {
            let Some(row) = flat.get(index) else {
                break;
            };
            if row.entry.is_dir() {
                ancestors.push(row);
                if ancestors.len() >= max_rows {
                    break;
                }
            }
            current = row.parent;
        }
        // 由外到内排列，与屏幕上的层级一致。
        ancestors.reverse();
        ancestors
    }

    fn render_sticky_row(
        &self,
        entry: &FileEntry,
        depth: usize,
        is_bottom: bool,
        theme: &UiTheme,
        entity: &gpui::Entity<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let indent = px(depth as f32 * INDENT_SIZE);
        let name = entry.name.clone();
        let icon = entry_icon(entry);

        let sticky_entity = entity.clone();
        let sticky_path = entry.path.clone();
        let row = div()
            .id(format!("file-tree-sticky-{}", entry.path.display()))
            .w_full()
            .h(px(LIST_ROW_HEIGHT))
            .pl(px(4.0) + indent)
            .pr(px(4.0))
            .cursor_pointer()
            // 粘性头贴在列表顶部，背后就是真实行：必须挡住鼠标，否则两层会同时
            // 收到这次点击。滚动仍然放行，列表滚动不受影响。
            .block_mouse_except_scroll()
            // 与真实行保持一致：走 toggle（折叠时还要清理 pending refresh、远程
            // unwatch 等），并且用 click 而不是 mouse_down，避免误触。
            .on_click(move |_, _, cx| {
                sticky_entity.update(cx, |this, cx| {
                    this.toggle_folder_expanded(sticky_path.clone(), cx);
                });
            });

        let inner = div()
            .w_full()
            .h_full()
            .px(px(2.0))
            .rounded(px(4.0))
            .flex()
            .items_center()
            .gap(px(2.0))
            .bg(theme.elevated_background)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(1.0))
                    .child(
                        div()
                            .w(px(12.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                svg()
                                    .size(px(9.0))
                                    .flex_none()
                                    .text_color(theme.text_subtle.opacity(0.85))
                                    .path(Icon::ChevronRightThin.path())
                                    .with_transformation(gpui::Transformation::rotate(
                                        gpui::percentage(0.25),
                                    )),
                            ),
                    )
                    .child(
                        svg()
                            .size(px(14.0))
                            .text_color(theme.accent)
                            .path(icon.path()),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .truncate()
                    .text_sm()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(name),
            );

        let mut result = row.child(inner);

        if is_bottom {
            let shadow = div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(px(-1.5))
                .h(px(1.5))
                .bg(gpui::linear_gradient(
                    0.0,
                    gpui::linear_color_stop(theme.shadow.opacity(0.15), 1.0),
                    gpui::linear_color_stop(theme.shadow.opacity(0.0), 0.0),
                ));
            result = result.child(shadow);
        }

        result
    }

    fn render_tree_row(
        &mut self,
        entry: &FileEntry,
        depth: usize,
        row_index: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let path = entry.path.clone();
        // 行内编辑（新建合成行 / 重命名行）：输入框替换条目名
        if self
            .editing
            .as_ref()
            .is_some_and(|e| e.editing_path() == path)
        {
            return self.render_editing_row(depth, cx);
        }

        let is_selected = self.is_selected(&path);
        let is_directory = entry.is_dir();
        let is_expanded = is_directory && self.expanded_folders.contains(&path);
        let name = entry.name.clone();
        let icon = entry_icon(entry);
        let is_hovered = self.hovered_path.as_ref() == Some(&path);
        let theme = cx.theme().ui;

        let row_background = if is_selected {
            theme.selection
        } else if is_hovered {
            theme.tab_hover_background
        } else {
            theme.elevated_background.opacity(0.0)
        };

        let git_status = if is_directory {
            self.git_directory_status(&path)
        } else {
            self.git_file_status(&path)
        };
        // 被 `.gitignore` 忽略的条目变淡（VSCode 同款）：目录只记自己，
        // 所以这里先查自身，再由父目录状态控制子项的整行不透明度。
        let is_ignored = is_selected || self.is_git_ignored(&path);
        let row_text = if is_selected {
            theme.accent_foreground
        } else if is_ignored {
            theme.text_subtle
        } else if is_directory {
            git_status
                .map(|status| git_status_color(status, &theme))
                .unwrap_or(theme.text)
        } else {
            // git 变更文件着色：新增绿 / 修改蓝 / 冲突橙红（选中态优先）。
            self.git_name_color(&path, &theme).unwrap_or(theme.text)
        };
        let git_badge = git_status.map(|status| {
            let color = if is_selected {
                theme.accent_foreground
            } else {
                git_status_color(status, &theme)
            };
            if is_directory {
                div()
                    .w(px(6.0))
                    .h(px(6.0))
                    .flex_none()
                    .rounded_full()
                    .bg(color)
                    .into_any_element()
            } else {
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(color)
                    .child(status.badge_letter().to_string())
                    .into_any_element()
            }
        });

        let click_path = path.clone();
        let right_click_path = path.clone();
        let right_click_entry = entry.clone();
        let hover_path = path.clone();
        let drag_paths = if self.is_selected(&path) {
            self.selected_operation_paths()
        } else {
            vec![path.clone()]
        };
        let indent = px(depth as f32 * INDENT_SIZE);

        let row = div()
            .id(format!("sidebar-file-tree-entry-{}", path.display()))
            .relative()
            .w_full()
            .h(px(LIST_ROW_HEIGHT))
            .pl(px(4.0) + indent)
            .cursor_pointer()
            .tooltip(Tooltip::text(path.to_string_lossy().into_owned()))
            .on_hover(cx.listener(move |this, hovered, _, cx| {
                this.set_hovered_path(hover_path.clone(), *hovered, cx);
            }))
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    let focus = this.focus_handle.clone();
                    window.focus(&focus, cx);
                    let modifiers = event.modifiers();
                    this.select_with_modifiers(click_path.clone(), row_index, modifiers);
                    // 多选手势只改变选择，不展开目录或打开一批文件。
                    if modifiers.shift || crate::keymap::is_secondary(&modifiers) {
                        cx.notify();
                        return;
                    }
                    if is_directory {
                        if modifiers.alt {
                            this.toggle_dir_recursively(click_path.clone(), cx);
                        } else {
                            this.toggle_folder_expanded(click_path.clone(), cx);
                        }
                    } else {
                        let event = if event.click_count() >= 2 {
                            FileTreeEvent::OpenFile {
                                path: click_path.clone(),
                                ssh_config: this.event_ssh_config(),
                            }
                        } else {
                            FileTreeEvent::PreviewFile {
                                path: click_path.clone(),
                                ssh_config: this.event_ssh_config(),
                            }
                        };
                        cx.emit(event);
                    }
                }),
            )
            // 右键：选中该行 + 按目标类型（文件 / 文件夹）弹菜单（VSCode 同款区分）
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    if !this.is_selected(&right_click_path) {
                        this.select_path(right_click_path.clone(), cx);
                    }
                    let focus = this.focus_handle.clone();
                    window.focus(&focus, cx);
                    this.open_context_menu_for_entry(
                        &right_click_entry,
                        event.position,
                        window,
                        cx,
                    );
                }),
            )
            // 内部拖拽：拖动行移动文件 / 文件夹（拖到文件夹行 = 移入该目录）
            .on_drag(
                DraggedTreeEntry {
                    path: path.clone(),
                    paths: drag_paths,
                    name: if self.selected_paths.len() > 1 && self.is_selected(&path) {
                        format!("{} 个条目", self.selected_paths.len())
                    } else {
                        name.clone()
                    },
                    is_dir: is_directory,
                },
                |entry, _offset, _window, cx| {
                    cx.new(|_| DraggedTreeEntry {
                        path: entry.path.clone(),
                        paths: entry.paths.clone(),
                        name: entry.name.clone(),
                        is_dir: entry.is_dir,
                    })
                },
            );

        let drag_hover_path = path.clone();
        let row = row.on_drag_move(cx.listener(
            move |this, event: &gpui::DragMoveEvent<DraggedTreeEntry>, _, cx| {
                this.auto_scroll_for_drag(event);
                if is_directory {
                    this.schedule_drag_expand(drag_hover_path.clone(), cx);
                } else {
                    this.clear_drag_expand();
                }
            },
        ));

        // 拖放目标：目录行同时接受 OS 文件拖入（上传）与树内条目拖入（移动/复制）
        let row = if is_directory {
            let drop_target = path.clone();
            let move_target = path.clone();
            let hover_target = path.clone();
            row.drag_over::<gpui::ExternalPaths>(|style, _paths, _window, cx| {
                style
                    .bg(cx.theme().ui.drop_target)
                    .border_1()
                    .border_color(cx.theme().ui.drop_target_border)
            })
            .on_drop(
                cx.listener(move |this, paths: &gpui::ExternalPaths, _window, cx| {
                    this.drop_external_paths(paths.paths(), &drop_target, cx);
                }),
            )
            .drag_over::<DraggedTreeEntry>(move |style, dragged, window, cx| {
                let copy = window.modifiers().alt;
                if super::file_tree_context_menu::can_drop_tree_entry(dragged, &hover_target, copy)
                {
                    style
                        .bg(cx.theme().ui.drop_target)
                        .border_1()
                        .border_color(cx.theme().ui.drop_target_border)
                } else {
                    style
                }
            })
            .on_drop(cx.listener(
                move |this, dragged: &DraggedTreeEntry, window, cx| {
                    let copy = window.modifiers().alt;
                    this.drop_tree_entry(dragged, &move_target, copy, cx);
                },
            ))
        } else {
            row
        };

        let chevron_open = match &self.tree_motion {
            Some(m) if is_directory && m.parent == row_index => m.reveal(),
            _ if is_expanded => 1.0,
            _ => 0.0,
        };
        let chevron_color = if is_selected {
            theme.accent_foreground.opacity(0.88)
        } else {
            theme.text_subtle.opacity(0.85)
        };

        let viewport = if self.viewport_width > px(0.) {
            self.viewport_width
        } else {
            self.horizontal_scroll_handle.bounds().size.width
        };
        let shift = self.horizontal_scroll_handle.offset().x;
        let needs_hscroll = viewport > px(0.) && self.tree_content_width > viewport;
        let badge_left = (viewport - shift - GIT_BADGE_RIGHT_INSET - GIT_BADGE_WIDTH).max(px(0.));
        // 内容区起点 = row 的左侧缩进 + 背景胶囊的 2px 左内边距；
        // 右缘止于 git 徽标左侧再留 `GIT_BADGE_TEXT_GAP`，避免长文件名在
        // 任意侧栏宽度或横向滚动位置下延伸并覆盖右侧的 `U`/`M`/圆点。
        let content_left = px(4.0) + indent + px(2.0);
        let row_content = div()
            .h_full()
            .flex()
            .items_center()
            .gap(px(2.0))
            .overflow_hidden()
            .map(|el| {
                if needs_hscroll {
                    let max_w = (badge_left - GIT_BADGE_TEXT_GAP - content_left).max(px(0.));
                    el.w(max_w)
                } else {
                    el.flex_1()
                        .min_w_0()
                        .pr(GIT_BADGE_RIGHT_INSET + GIT_BADGE_WIDTH + GIT_BADGE_TEXT_GAP)
                }
            })
            .child(
                // Chevron + Icon
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(1.0))
                    .child(
                        div()
                            .w(px(12.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(is_directory, |this| {
                                this.child(
                                    svg()
                                        .size(px(9.0))
                                        .flex_none()
                                        .text_color(chevron_color)
                                        .path(Icon::ChevronRightThin.path())
                                        .with_transformation(gpui::Transformation::rotate(
                                            gpui::percentage(0.25 * chevron_open),
                                        )),
                                )
                            }),
                    )
                    .child(
                        svg()
                            .size(if is_directory { px(14.0) } else { px(18.0) })
                            .text_color(if is_selected {
                                theme.accent_foreground
                            } else if is_directory {
                                git_status
                                    .map(|status| git_status_color(status, &theme))
                                    .unwrap_or(theme.accent)
                            } else {
                                theme.icon_muted
                            })
                            .path(icon.path()),
                    ),
            )
            .child(
                // File name
                div()
                    .debug_selector(|| "file-tree-entry-name".to_string())
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .truncate()
                    .text_sm()
                    .text_color(row_text)
                    .child(name),
            )
            .when(entry.kind == FileEntryKind::Symlink, |row| {
                row.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(theme.text_subtle)
                        .child("↗"),
                )
            })
            .when(
                is_directory && is_expanded && self.loader.is_loading(&path),
                |row| {
                    row.child(
                        crate::components::spinner::Spinner::new()
                            .size_px(px(12.0))
                            .color(theme.text_subtle),
                    )
                },
            );
        let row = row.child(
            div()
                .w_full()
                .h_full()
                .pl(px(2.0))
                .rounded(px(4.0))
                .flex()
                .items_center()
                .bg(row_background)
                .child(row_content),
        );
        // git 徽标钉在**视口右缘**，不跟名称一起横向滚动。
        //
        // 为什么要这样：行的宽度等于内容层宽度（最长一行），徽标若按 flex
        // 排在名称之后，它就落在内容的最右端；侧栏变窄后视口比内容窄，
        // `overflow_x_scroll` 会把它裁到视口外，用户就看不到目录后的圆点。
        // 这里按「视口宽 - 横向滚动偏移」算出它在内容坐标系里的 x，锚定在
        // 视口可见区域的最右边。
        let badge_overlay = git_badge.map(|badge| {
            // 未触发横向滚动时直接按 `.right(GIT_BADGE_RIGHT_INSET)` 贴齐行右缘，
            // 拖拽侧栏宽度时零帧延迟、绝不会被列表边界半裁；内容宽于视口时改用
            // `left(badge_left)` 钉在视口右缘，并由外层视口宽度监听在缩放后补绘。
            div()
                .debug_selector(|| "file-tree-git-badge".to_string())
                .absolute()
                .top_0()
                .bottom_0()
                .map(|el| {
                    if needs_hscroll {
                        el.left(badge_left)
                    } else {
                        el.right(GIT_BADGE_RIGHT_INSET)
                    }
                })
                .w(GIT_BADGE_WIDTH)
                .flex()
                .items_center()
                .justify_center()
                .child(badge)
                .into_any_element()
        });
        let row = match badge_overlay {
            Some(badge) => row.child(badge),
            None => row,
        };
        let guides = (0..depth).map(|level| {
            div()
                .absolute()
                .left(px(9.0 + level as f32 * INDENT_SIZE))
                .top_0()
                .bottom_0()
                .w(px(1.0))
                .bg(theme.text_subtle.opacity(0.16))
                .into_any_element()
        });

        // 右键菜单 / 内部拖拽：由 on_mouse_down(Right) / on_drag 处理（见上）
        row.children(guides).into_any_element()
    }
}

crate::impl_focusable!(SidebarFileTree);

struct StickyFolderDecoration {
    entity: gpui::Entity<SidebarFileTree>,
}

impl UniformListDecoration for StickyFolderDecoration {
    fn compute(
        &self,
        visible_range: Range<usize>,
        bounds: Bounds<Pixels>,
        scroll_offset: Point<Pixels>,
        item_height: Pixels,
        _item_count: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let theme = cx.theme().ui;
        // 粘性头始终贴住列表顶部；它只表示「已滚出视口」的祖先层级。
        let sticky_items = self.entity.read_with(cx, |this, _cx| {
            this.render_sticky_folders(
                visible_range.start,
                &theme,
                &self.entity,
                ((f32::from(bounds.size.height) / f32::from(item_height) * 0.4).floor() as usize)
                    .min(7),
            )
        });

        let items_count = sticky_items.len();
        if items_count == 0 {
            return StickyItemsElement {
                rest_elements: SmallVec::new(),
            }
            .into_any();
        }

        // GPUI 把 decoration 的 `bounds.origin` 加上了 `scroll_offset`（见
        // gpui `uniform_list.rs` 的 `decoration.prepaint_at(bounds.origin)`），
        // 而粘性头必须永远贴在**视口**顶部。这里把纵向偏移减回去，否则一滚动
        // 粘性头就跟着内容移出视口，既看不见也点不到。
        let base_origin = bounds.origin - point(px(0.), scroll_offset.y);
        let element_available_space = size(
            AvailableSpace::Definite(bounds.size.width),
            AvailableSpace::Definite(item_height),
        );

        let mut rest_elements = sticky_items;
        for (ix, element) in rest_elements.iter_mut().enumerate() {
            let sticky_origin = base_origin + point(px(0.), item_height * ix);
            element.layout_as_root(element_available_space, window, cx);
            element.prepaint_at(sticky_origin, window, cx);
        }

        StickyItemsElement { rest_elements }.into_any()
    }
}

struct StickyItemsElement {
    rest_elements: SmallVec<[AnyElement; 8]>,
}

impl Element for StickyItemsElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    crate::impl_source_location_none!();

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (window.request_layout(gpui::Style::default(), [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // 先画rest元素
        for item in self.rest_elements.iter_mut().rev() {
            item.paint(window, cx);
        }
    }
}

impl Render for SidebarFileTree {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let focus_handle = self.focus_handle.clone();
        let directory = self.root_path.clone();
        let root_drop_target = self.root_path.clone();
        let root_move_target = self.root_path.clone();

        // Build flat cache if needed
        let flat_count = if let Some(ref flat) = self.flat_cache {
            flat.len()
        } else {
            self.rebuild_flat_cache()
        };

        if !cfg!(test)
            && let Some((pending_path, started)) = self.pending_expand_motion.clone()
        {
            if started.elapsed() > Duration::from_millis(600)
                || !self.expanded_folders.contains(&pending_path)
            {
                self.pending_expand_motion = None;
            } else if let Some((parent, start, end)) = self.find_descendant_span(&pending_path) {
                let count = end.saturating_sub(start);
                if count > 0 {
                    self.pending_expand_motion = None;
                    self.tree_motion = Some(TreeMotion {
                        parent,
                        count,
                        expanding: true,
                        removed: Vec::new(),
                        started_at: std::time::Instant::now(),
                    });
                }
            }
        }

        if self
            .tree_motion
            .as_ref()
            .is_some_and(|m| m.done() || m.parent >= flat_count)
        {
            self.tree_motion = None;
        }
        if self.tree_motion.is_some() {
            window.request_animation_frame();
        }

        let is_directory_loaded = self.loader.has_cached(&directory);
        let root_is_loading = self.loader.is_loading(&directory);
        let root_failed = self.load_failures.contains_key(&directory);
        let root_expanded = self.root_expanded;

        let rows_element: gpui::AnyElement = if !root_expanded {
            div()
                .id("sidebar-file-tree")
                .w_full()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(self.render_root_row(cx))
                .children(self.render_extra_root_rows(cx))
                .into_any_element()
        } else if !is_directory_loaded {
            // 加载中/失败重试中必须给出反馈。旧实现这里直接画一个空列表，
            // 与「空文件夹」视觉上没有区别，用户只能看到一棵不出内容的树。
            let status = if root_is_loading {
                "正在加载目录…"
            } else if root_failed {
                "目录加载失败，点击立即重试"
            } else {
                "正在加载目录…"
            };
            div()
                .id("sidebar-file-tree")
                .w_full()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(self.render_root_row(cx))
                .children(self.render_extra_root_rows(cx))
                .child(
                    div()
                        .id("file-tree-load-status")
                        .w_full()
                        .px(px(8.0))
                        .pt(px(12.0))
                        .text_sm()
                        .text_color(theme.text_subtle)
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                if root_failed && !this.loader.is_loading(&directory) {
                                    this.clear_load_failure(&directory);
                                    this.load_directory(directory.clone(), cx);
                                }
                            }),
                        )
                        .child(status),
                )
                .into_any_element()
        } else if is_directory_loaded && flat_count == 0 {
            div()
                .id("sidebar-file-tree")
                .w_full()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(self.render_root_row(cx))
                .children(self.render_extra_root_rows(cx))
                .child(
                    div()
                        .id("file-tree-empty-folder")
                        .w_full()
                        .px(px(8.0))
                        .pt(px(12.0))
                        .text_sm()
                        .text_color(theme.text_subtle)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                                if event.click_count >= 2 {
                                    let root = this.root_path.clone();
                                    this.start_create(root, FileEntryKind::File, window, cx);
                                }
                            }),
                        )
                        .child("空文件夹 · 双击新建文件"),
                )
                .into_any_element()
        } else {
            let scroll_handle = self.scroll_handle.clone();
            let removed_len = self.tree_motion.as_ref().map_or(0, |m| m.removed.len());
            let total_rows = flat_count + removed_len;
            // 参照 Winc：折叠动画期间被收回的子行留在列表里画完；子行区按 reveal 高度裁剪，
            // 下方行统一上移 hidden 像素，并在视口末槽补齐被上移拉进视口的尾行避免留白。
            let list = uniform_list(
                "sidebar-file-tree-list",
                total_rows,
                cx.processor(|this, range: Range<usize>, _window, cx| {
                    this.visible_range = range.clone();
                    let motion = this.tree_motion.clone();
                    let Some((block_start, block_end, reveal, hidden, removed)) = motion
                        .as_ref()
                        .map(|m| {
                            let (s, e) = m.block();
                            (s, e, m.reveal(), m.hidden(), m.removed.as_slice())
                        })
                    else {
                        let start = range.start;
                        let rows: Vec<(FileEntry, usize)> = if let Some(flat) = &this.flat_cache {
                            range
                                .filter_map(|ix| flat.get(ix))
                                .map(|row| (row.entry.clone(), row.depth))
                                .collect()
                        } else {
                            Vec::new()
                        };
                        return rows
                            .iter()
                            .enumerate()
                            .map(|(offset, (entry, depth))| {
                                this.render_tree_row(entry, depth + 1, start + offset, cx)
                            })
                            .collect();
                    };

                    let flat_len = this.flat_cache.as_ref().map_or(0, Vec::len);
                    let total = flat_len + removed.len();
                    let visible_h = reveal * (block_end - block_start) as f32 * LIST_ROW_HEIGHT;
                    let slot_row = |this: &SidebarFileTree, v: usize| -> Option<(FileEntry, usize, usize)> {
                        if !removed.is_empty() && v >= block_start {
                            if v < block_end {
                                let r = removed.get(v - block_start)?;
                                Some((r.entry.clone(), r.depth, v))
                            } else {
                                let real_ix = v - removed.len();
                                let r = this.flat_cache.as_ref()?.get(real_ix)?;
                                Some((r.entry.clone(), r.depth, real_ix))
                            }
                        } else {
                            let r = this.flat_cache.as_ref()?.get(v)?;
                            Some((r.entry.clone(), r.depth, v))
                        }
                    };

                    let last_slot = range.end.saturating_sub(1);
                    let mut out = Vec::with_capacity(range.len());
                    for v in range.clone() {
                        let base: AnyElement = if let Some((entry, depth, row_ix)) = slot_row(this, v) {
                            let row_el = this.render_tree_row(&entry, depth + 1, row_ix, cx);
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
                                    if let Some((entry, depth, row_ix)) = slot_row(this, tail_v) {
                                        let row_el =
                                            this.render_tree_row(&entry, depth + 1, row_ix, cx);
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
            .with_decoration(StickyFolderDecoration {
                entity: cx.entity(),
            })
            .flex_1()
            .min_h_0()
            // 关掉列表自带的纵向滚动，改由外层按**累计手势轴**统一分配。
            //
            // 原因：GPUI 的滚轮分派按「单个事件」的主轴判定整段手势
            // （`paint_scroll_listener` + `OngoingScroll`）。触控板左右滑的
            // 起手事件常常只有 1~3px、两轴大小随机；起始事件 y 略大时整段
            // 手势就被锁成纵向，随后几十像素的横向位移全被纵向列表吃掉，
            // 表现就是「左右滑、树上下跳」。`restrict_scroll_to_axis` 也治不了
            // 这个，它只是按那个已经判错的轴过滤。
            //
            // `uniform_list` 的文档写明它可以放进 `overflow-y: hidden` 的容器里
            // 做虚拟滚动，因此这里关掉它自己的滚动，由外层容器驱动。
            .map(|mut list| {
                list.interactivity().base_style.restrict_scroll_to_axis = Some(true);
                list
            });

            let horizontal_scroll = self.horizontal_scroll_handle.clone();
            // 横向范围取决于当前字体，每帧按度量刷新（候选行数受虚拟列表限制）。
            self.tree_content_width = self.measure_content_width(window);
            let rendered_viewport = if self.viewport_width > px(0.) {
                self.viewport_width
            } else {
                horizontal_scroll.bounds().size.width
            };
            let content_width = self.tree_content_width.max(rendered_viewport);
            let tree_weak = cx.entity().downgrade();
            let viewport_observer = gpui::canvas(
                move |bounds: gpui::Bounds<Pixels>, _window: &mut Window, cx: &mut App| {
                    let measured = bounds.size.width;
                    if measured > px(0.)
                        && (measured - rendered_viewport).abs() > px(0.5)
                        && let Some(tree) = tree_weak.upgrade()
                    {
                        tree.update(cx, |this, cx| {
                            if (this.viewport_width - measured).abs() > px(0.5) {
                                this.viewport_width = measured;
                                cx.notify();
                            }
                        });
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(0.));
            div()
                .id("sidebar-file-tree")
                .w_full()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(self.render_root_row(cx))
                .children(self.render_extra_root_rows(cx))
                .child(
                    // 滚动区 + 两条覆盖层滚动条。
                    //
                    // 滚动条必须挂在**视口坐标系**里：挂进滚动内容会跟着内容一起
                    // 滚走，拖到末端就摸不到了。纵向条贴右缘、横向条贴底缘，
                    // 都是覆盖层，不占行宽/行高。
                    div()
                        .relative()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .child(viewport_observer)
                        .child(
                            div()
                                .id("file-tree-horizontal-scroll")
                                .flex_1()
                                .min_h_0()
                                .overflow_x_scroll()
                                // 仅横向容器捕获 x 轴；纵向滚轮必须留给内部 uniform_list。
                                .restrict_scroll_to_axis()
                                .track_scroll(&horizontal_scroll)
                                .child(
                                    div()
                                        .min_w_full()
                                        .w(content_width)
                                        .h_full()
                                        .flex()
                                        .flex_col()
                                        .child(list),
                                ),
                        ),
                )
                .into_any_element()
        };

        // 右键菜单浮层（手动模式：deferred + anchored，随窗口边缘自适应）
        let menu_overlay = self.render_context_menu_overlay();

        div()
            .track_focus(&focus_handle)
            .key_context("FileTree")
            .on_key_down(cx.listener(Self::handle_key_down))
            .flex_1()
            .h_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            // 兑底拖放 / 右键：树的空白区域 → 根目录（VSCode 行为：新建 / 折叠）
            // drag_over 给空白区也加上高亮，否则拖到行间隙时没有任何落点反馈。
            .drag_over::<gpui::ExternalPaths>(|style, _paths, _window, cx| {
                style
                    .bg(cx.theme().ui.drop_target)
                    .border_1()
                    .border_color(cx.theme().ui.drop_target_border)
            })
            .on_drop(
                cx.listener(move |this, paths: &gpui::ExternalPaths, _window, cx| {
                    this.drop_external_paths(paths.paths(), &root_drop_target, cx);
                }),
            )
            .drag_over::<DraggedTreeEntry>(|style, _dragged, _window, cx| {
                style
                    .bg(cx.theme().ui.drop_target)
                    .border_1()
                    .border_color(cx.theme().ui.drop_target_border)
            })
            .on_drop(
                cx.listener(move |this, dragged: &DraggedTreeEntry, window, cx| {
                    let copy = window.modifiers().alt;
                    this.drop_tree_entry(dragged, &root_move_target, copy, cx);
                }),
            )
            .on_drag_move(cx.listener(
                |this, event: &gpui::DragMoveEvent<DraggedTreeEntry>, _, _| {
                    this.auto_scroll_for_drag(event);
                },
            ))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_context_menu_for_empty_area(event.position, window, cx);
                }),
            )
            .when_some(menu_overlay, |this, overlay| this.child(overlay))
            .child(rows_element)
    }
}

/// 文件树侧边栏内的子面板
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FileTreePanel {
    #[default]
    Files,
    Search,
    Git,
}

/// 文件树面板标签页状态（current/prev）
#[derive(Default)]
pub struct FileTreePanelTabs {
    pub current: FileTreePanel,
    pub prev: FileTreePanel,
    pub anim_epoch: u32,
}

impl FileTreePanelTabs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn select(&mut self, panel: FileTreePanel) {
        if self.current != panel {
            self.prev = std::mem::replace(&mut self.current, panel);
            self.anim_epoch = self.anim_epoch.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tree_state_tests {
    use super::*;
    use crate::file_manager::{LocalFileSystem, RemoteFileSystem};
    use gpui::Entity;

    #[gpui::test]
    fn remote_file_event_clones_backend_ssh_config(cx: &mut gpui::TestAppContext) {
        cx.update(crate::file_manager::watcher::init);
        let mut config = SshConnectionConfig::local();
        config.host = "event-config-test".to_string();
        config.username = "remote-user".to_string();
        let backend = Arc::new(RemoteFileSystem::new(config.clone()));
        let tree = cx.update(|cx| {
            cx.new(|cx| SidebarFileTree::new_without_io(cx, backend, PathBuf::from("/remote")))
        });
        tree.update(cx, |tree, cx| {
            let event_config = tree
                .event_ssh_config()
                .expect("远程文件事件必须携带后端 SSH 配置");
            assert_eq!(*event_config, config);
            assert!(tree.matches_backend(Some(&config)));
            tree.cleanup(cx);
        });
    }

    #[gpui::test]
    fn deep_tree_flattens_without_depth_cutoff_and_supports_range_selection(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::file_manager::watcher::init);
        let root = std::env::temp_dir().join(format!(
            "deepterm-deep-tree-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create test root");
        let tree = cx.update(|cx| {
            cx.new(|cx| {
                SidebarFileTree::new_without_io(cx, Arc::new(LocalFileSystem), root.clone())
            })
        });
        tree.update(cx, |tree, cx| {
            assert!(
                tree.event_ssh_config().is_none(),
                "本地文件事件绝不能携带缓存占位 SSH 配置"
            );
            assert!(tree.matches_backend(None), "定位按钮必须匹配本地后端");
            let mut parent = root.clone();
            for index in 0..30 {
                let child = parent.join(format!("d{index}"));
                let entry = FileEntry {
                    name: format!("d{index}"),
                    path: child.clone(),
                    kind: FileEntryKind::Directory,
                    size: 0,
                    symlink_target_is_dir: false,
                };
                tree.loader.fail_load(&parent);
                assert!(tree.loader.begin_load(&parent));
                tree.loader.finish_load(&parent, vec![entry]);
                tree.expanded_folders.insert(child.clone());
                parent = child;
            }
            assert_eq!(tree.rebuild_flat_cache(), 1, "紧凑目录合并单子目录链");
            tree.compact_folders = false;
            assert_eq!(tree.rebuild_flat_cache(), 30);
            // 拍平表必须带出父行与子树范围：粘性行和键盘 `←` 靠它们免去回溯扫描。
            {
                let flat = tree.flat_cache.as_ref().expect("拍平表已建立");
                assert!(flat[0].parent.is_none(), "第一层没有父行");
                for (index, row) in flat.iter().enumerate().skip(1) {
                    let parent = row.parent.expect("深层行必须有父行");
                    assert!(parent < index, "父行必须在子行之前");
                    assert_eq!(
                        flat[parent].depth + 1,
                        row.depth,
                        "父行层级必须恰好比子行浅一层"
                    );
                    assert!(row.end > index, "每行的子树范围至少要包含自己之后的位置");
                    assert!(row.end <= flat.len(), "子树范围不得越过表尾");
                }
                // 链式目录：每一层都只有一个子项，祖先的 `end` 都应到表尾。
                assert_eq!(flat[0].end, flat.len(), "最外层目录覆盖整棵子树");
            }
            tree.select_row(5, false);
            tree.select_row(9, true);
            assert_eq!(tree.selected_paths.len(), 5);
            let path_at = |depth: usize| {
                (0..=depth).fold(root.clone(), |path, index| path.join(format!("d{index}")))
            };
            assert!(tree.selected_paths.contains(&path_at(5)));
            assert!(tree.selected_paths.contains(&path_at(9)));

            // 已绘制行的索引可能因 watcher 重建而失效；不得切片越界或选错文件。
            let anchor = tree.flat_cache.as_ref().unwrap()[0].clone();
            tree.selection_anchor = Some(anchor.entry.path.clone());
            tree.flat_cache = Some(vec![anchor]);
            let clicked = path_at(9);
            tree.select_with_modifiers(
                clicked.clone(),
                20,
                gpui::Modifiers {
                    shift: true,
                    ..Default::default()
                },
            );
            assert_eq!(tree.selected_path.as_ref(), Some(&clicked));
            assert!(tree.selected_paths.contains(&clicked));

            let status_path = path_at(0).join("changed.rs");
            tree.set_git_status(
                Some((
                    root.to_string_lossy().into_owned(),
                    Arc::new(
                        [(
                            status_path
                                .strip_prefix(&root)
                                .expect("status path under root")
                                .to_string_lossy()
                                .into_owned(),
                            crate::editor::git_status::FileStatus::Untracked,
                        )]
                        .into_iter()
                        .collect(),
                    ),
                )),
                Arc::new(HashSet::new()),
                cx,
            );
            assert_eq!(
                tree.git_directory_status(&path_at(0)),
                Some(crate::editor::git_status::FileStatus::Untracked)
            );

            let conflict = FileStatus::Unmerged(crate::editor::git_status::UnmergedStatus {
                first_head: crate::editor::git_status::UnmergedStatusCode::Updated,
                second_head: crate::editor::git_status::UnmergedStatusCode::Updated,
            });
            let modified = FileStatus::Tracked(crate::editor::git_status::TrackedStatus {
                index_status: crate::editor::git_status::StatusCode::Unmodified,
                worktree_status: crate::editor::git_status::StatusCode::Modified,
            });
            for statuses in [
                vec![FileStatus::Untracked, modified, conflict],
                vec![conflict, modified, FileStatus::Untracked],
                vec![modified, conflict, FileStatus::Untracked],
            ] {
                // 折叠出的目录状态必须与输入顺序无关：冲突 > 新增 > 修改。
                let mut by_path = HashMap::new();
                for (index, status) in statuses.iter().enumerate() {
                    by_path.insert(format!("dir/changed{index}.rs"), *status);
                }
                let snapshot = GitStatusSnapshot::new(
                    root.to_string_lossy().into_owned(),
                    Arc::new(by_path),
                    Arc::new(HashSet::new()),
                );
                let directory = root.join("dir");
                let directory_status = if snapshot.repo_root.is_some() {
                    snapshot.directories.get(&directory).copied()
                } else {
                    None
                };
                assert_eq!(
                    directory_status,
                    Some(conflict),
                    "冲突必须不受 HashMap/输入顺序影响"
                );
                // 文件状态也必须能直接查到（用绝对路径，与目录状态同一次折叠）。
                assert_eq!(snapshot.files.len(), 3);
                assert!(
                    snapshot.files.values().any(|s| *s == conflict),
                    "折叠后的文件表必须保留冲突项"
                );
            }

            // 被忽略的路径：目录只记自己，子项靠祖先链 inherit（`git ls-files
            // --directory` 不会逐条列出目录内容）。
            let ignored_snapshot = GitStatusSnapshot::new(
                root.to_string_lossy().into_owned(),
                Arc::new(HashMap::new()),
                Arc::new(
                    ["target/", "scratch.log"]
                        .map(String::from)
                        .into_iter()
                        .collect(),
                ),
            );
            assert!(
                ignored_snapshot.is_ignored(&root.join("target")),
                "被忽略的目录本身必须命中"
            );
            assert!(
                ignored_snapshot.is_ignored(&root.join("target/debug/app")),
                "被忽略目录的子项必须继承忽略状态"
            );
            assert!(
                ignored_snapshot.is_ignored(&root.join("scratch.log")),
                "被忽略的单个文件必须命中"
            );
            assert!(
                !ignored_snapshot.is_ignored(&root.join("src/main.rs")),
                "普通文件不能被误判为忽略"
            );
            assert!(
                !GitStatusSnapshot::default().is_ignored(&root.join("target")),
                "没有 git 快照时任何路径都不应被判定为忽略"
            );

            let symlink_dir = path_at(0);
            let symlink_entry = FileEntry {
                name: "linked".into(),
                path: symlink_dir.clone(),
                kind: FileEntryKind::Symlink,
                size: 0,
                symlink_target_is_dir: true,
            };
            tree.flat_cache = Some(vec![FlatRow {
                entry: symlink_entry,
                depth: 0,
                parent: None,
                end: 1,
            }]);
            tree.selected_path = Some(symlink_dir.clone());
            assert_eq!(tree.selected_directory(), symlink_dir);
            tree.cleanup(cx);
        });
        let _ = std::fs::remove_dir_all(root);
    }

    #[gpui::test]
    fn completion_after_switching_back_to_loading_root_is_accepted(cx: &mut gpui::TestAppContext) {
        cx.update(crate::file_manager::watcher::init);
        let root_a = PathBuf::from("/workspace/a");
        let root_b = PathBuf::from("/workspace/b");
        let tree = cx.update(|cx| {
            cx.new(|cx| {
                SidebarFileTree::new_without_io(cx, Arc::new(LocalFileSystem), root_a.clone())
            })
        });
        tree.update(cx, |tree, cx| {
            assert!(tree.loader.begin_load(&root_a));
            let original_epoch = tree.root_epoch;

            tree.root_path = root_b;
            tree.root_epoch += 1;
            tree.root_path = root_a.clone();
            tree.root_epoch += 1;
            // 与原 open_path 一样：已有加载时不会重复创建任务。
            assert!(!tree.loader.begin_load(&root_a));

            let entry = FileEntry {
                name: "main.rs".into(),
                path: root_a.join("main.rs"),
                kind: FileEntryKind::File,
                size: 0,
                symlink_target_is_dir: false,
            };
            tree.complete_directory_load(root_a.clone(), original_epoch, Ok(vec![entry]), cx);
            assert!(tree.loader.has_cached(&root_a));
            assert!(!tree.loader.is_loading(&root_a));
            assert_eq!(tree.rebuild_flat_cache(), 1);
            tree.cleanup(cx);
        });
    }

    fn dir_entry(name: &str, path: PathBuf) -> FileEntry {
        FileEntry {
            name: name.to_string(),
            path,
            kind: FileEntryKind::Directory,
            size: 0,
            symlink_target_is_dir: false,
        }
    }

    fn file_entry(name: &str, path: PathBuf) -> FileEntry {
        FileEntry {
            name: name.to_string(),
            path,
            kind: FileEntryKind::File,
            size: 0,
            symlink_target_is_dir: false,
        }
    }

    struct ScrollHost {
        tree: Entity<SidebarFileTree>,
    }

    impl Render for ScrollHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.tree.clone()
        }
    }

    #[gpui::test]
    fn vertical_wheel_scrolls_list_not_horizontal_container(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::components::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        let root =
            std::env::temp_dir().join(format!("deepterm-scroll-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create scroll root");
        let tree = cx.update(|cx| {
            let tree = cx.new(|cx| {
                SidebarFileTree::new_without_io(cx, Arc::new(LocalFileSystem), root.clone())
            });
            tree.update(cx, |tree, _| {
                let entries = (0..100)
                    .map(|index| FileEntry {
                        name: format!("file-{index:03}.rs"),
                        path: root.join(format!("file-{index:03}.rs")),
                        kind: FileEntryKind::File,
                        size: 0,
                        symlink_target_is_dir: false,
                    })
                    .collect();
                tree.loader.begin_load(&root);
                tree.loader.finish_load(&root, entries);
                tree.compact_folders = false;
                tree.invalidate_flat_cache();
            });
            tree
        });
        let window = cx.open_window(gpui::size(px(300.), px(300.)), {
            let tree = tree.clone();
            move |_, _| ScrollHost { tree }
        });
        let handle: gpui::AnyWindowHandle = window.into();
        let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let before_x = tree.read_with(cx, |tree, _| tree.horizontal_scroll_handle.offset().x);
        assert_eq!(tree.read_with(cx, |tree, _| tree.visible_range.start), 0);
        cx.simulate_event(gpui::ScrollEvent {
            source: gpui::ScrollSource::Pointer,
            position: gpui::point(px(150.), px(150.)),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-240.))),
            modifiers: gpui::Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let start = tree.read_with(cx, |tree, _| tree.visible_range.clone());
        assert!(start.start > 0, "纵向滚轮必须推进 uniform_list 的可见行");
        assert_eq!(
            tree.read_with(cx, |tree, _| tree.horizontal_scroll_handle.offset().x),
            before_x,
            "纵向滚轮不得被横向容器消费"
        );
        tree.update(cx, |tree, cx| tree.cleanup(cx));
        let _ = std::fs::remove_dir_all(root);
    }

    /// 横向滚轮只应推动外层横向容器，不得让 `uniform_list` 纵向滚动。
    ///
    /// GPUI 的滚轮分派里，纵向滚动元素若未限制滚轴，会把 `delta.x` 当作
    /// `delta.y` 消费掉；这条用例守住修复，避免「左右滚树时上下乱跳」回归。
    #[gpui::test]
    fn horizontal_wheel_scrolls_container_not_list_vertically(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::components::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        let root =
            std::env::temp_dir().join(format!("deepterm-hscroll-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create hscroll root");
        let tree = cx.update(|cx| {
            let tree = cx.new(|cx| {
                SidebarFileTree::new_without_io(cx, Arc::new(LocalFileSystem), root.clone())
            });
            tree.update(cx, |tree, _| {
                let entries = (0..100)
                    .map(|index| FileEntry {
                        // 名字足够长，保证横向内容宽于视口、确实可横向滚动。
                        name: format!("file-{index:03}-with-a-rather-long-name.rs"),
                        path: root.join(format!("file-{index:03}.rs")),
                        kind: FileEntryKind::File,
                        size: 0,
                        symlink_target_is_dir: false,
                    })
                    .collect();
                tree.loader.begin_load(&root);
                tree.loader.finish_load(&root, entries);
                tree.compact_folders = false;
                tree.invalidate_flat_cache();
            });
            tree
        });
        let window = cx.open_window(gpui::size(px(300.), px(300.)), {
            let tree = tree.clone();
            move |_, _| ScrollHost { tree }
        });
        let handle: gpui::AnyWindowHandle = window.into();
        let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let before_x = tree.read_with(cx, |tree, _| tree.horizontal_scroll_handle.offset().x);
        assert_eq!(tree.read_with(cx, |tree, _| tree.visible_range.start), 0);

        // 重复几次横向滚动：单次小增量可能被手势轴锁过滤掉。
        for _ in 0..4 {
            cx.simulate_event(gpui::ScrollEvent {
                source: gpui::ScrollSource::Pointer,
                position: gpui::point(px(150.), px(150.)),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(-80.), px(0.))),
                modifiers: gpui::Modifiers::default(),
                touch_phase: gpui::TouchPhase::Moved,
            });
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }

        assert!(
            tree.read_with(cx, |tree, _| tree.horizontal_scroll_handle.offset().x) < before_x,
            "横向滚轮必须推动外层横向容器"
        );
        assert_eq!(
            tree.read_with(cx, |tree, _| tree.visible_range.start),
            0,
            "横向滚轮不得让 uniform_list 纵向滚动"
        );
        tree.update(cx, |tree, cx| tree.cleanup(cx));
        let _ = std::fs::remove_dir_all(root);
    }

    /// 端到端的真实输入形态：触控板横向滑动几乎总带一点 y 分量，
    /// 不能让它变成纵向滚动（这正是「左右滚也上下跳」的现场）。
    #[gpui::test]
    fn horizontal_wheel_with_drift_does_not_scroll_list(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::components::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        let root = std::env::temp_dir().join(format!("deepterm-drift-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create drift root");
        let tree = cx.update(|cx| {
            let tree = cx.new(|cx| {
                SidebarFileTree::new_without_io(cx, Arc::new(LocalFileSystem), root.clone())
            });
            tree.update(cx, |tree, _| {
                let entries = (0..100)
                    .map(|index| FileEntry {
                        name: format!("file-{index:03}-with-a-rather-long-name.rs"),
                        path: root.join(format!("file-{index:03}.rs")),
                        kind: FileEntryKind::File,
                        size: 0,
                        symlink_target_is_dir: false,
                    })
                    .collect();
                tree.loader.begin_load(&root);
                tree.loader.finish_load(&root, entries);
                tree.compact_folders = false;
                tree.invalidate_flat_cache();
            });
            tree
        });
        let window = cx.open_window(gpui::size(px(300.), px(300.)), {
            let tree = tree.clone();
            move |_, _| ScrollHost { tree }
        });
        let handle: gpui::AnyWindowHandle = window.into();
        let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(tree.read_with(cx, |tree, _| tree.visible_range.start), 0);

        // 横向为主、带一点 y 漂移：主轴仍然是横向。
        for _ in 0..6 {
            cx.simulate_event(gpui::ScrollEvent {
                source: gpui::ScrollSource::Pointer,
                position: gpui::point(px(150.), px(150.)),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(-60.), px(4.))),
                modifiers: gpui::Modifiers::default(),
                touch_phase: gpui::TouchPhase::Moved,
            });
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }

        assert_eq!(
            tree.read_with(cx, |tree, _| tree.visible_range.start),
            0,
            "横向手势里的少量 y 漂移不得让列表纵向滚动"
        );
        tree.update(cx, |tree, cx| tree.cleanup(cx));
        let _ = std::fs::remove_dir_all(root);
    }

    /// 内容不溢出时不画，溢出时长度小于视口、并且随滚动位置移动。
    #[gpui::test]
    fn vertical_scrollbar_tracks_list_scroll_range(cx: &mut gpui::TestAppContext) {
        use crate::editor::markdown_live::scrollbar::thumb_metrics;

        cx.update(|cx| {
            crate::theme::init(cx);
            crate::components::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        let root = std::env::temp_dir().join(format!("deepterm-sb-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create scrollbar root");
        let tree = cx.update(|cx| {
            let tree = cx.new(|cx| {
                SidebarFileTree::new_without_io(cx, Arc::new(LocalFileSystem), root.clone())
            });
            tree.update(cx, |tree, _| {
                let entries = (0..100)
                    .map(|index| FileEntry {
                        name: format!("file-{index:03}.rs"),
                        path: root.join(format!("file-{index:03}.rs")),
                        kind: FileEntryKind::File,
                        size: 0,
                        symlink_target_is_dir: false,
                    })
                    .collect();
                tree.loader.begin_load(&root);
                tree.loader.finish_load(&root, entries);
                tree.compact_folders = false;
                tree.invalidate_flat_cache();
            });
            tree
        });
        let window = cx.open_window(gpui::size(px(300.), px(300.)), {
            let tree = tree.clone();
            move |_, _| ScrollHost { tree }
        });
        let handle: gpui::AnyWindowHandle = window.into();
        let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        // `max_offset` 由 uniform_list 在 prepaint 里回填；100 行 × 24px 远超 300px 视口。
        let metrics = tree.read_with(cx, |tree, _| {
            let handle = tree.scroll_handle.0.borrow();
            let viewport = handle.base_handle.bounds().size.height;
            let content = viewport + handle.base_handle.max_offset().y;
            (
                thumb_metrics(viewport, content, px(0.)),
                thumb_metrics(viewport, content, -handle.base_handle.max_offset().y),
            )
        });
        let (at_top, at_bottom) = metrics;
        let (top_start, top_len) = at_top.expect("100 行内容必须溢出视口，纵向 thumb 应当出现");
        let (bottom_start, bottom_len) = at_bottom.expect("滚到底时 thumb 仍然存在");
        assert_eq!(top_len, bottom_len, "thumb 长度只取决于视口/内容比例");
        assert!(top_len < px(300.), "内容远大于视口，thumb 必须短于视口");
        assert!(bottom_start > top_start, "滚到底时 thumb 必须下移");

        // 内容装得下时不应画 thumb（`thumb_metrics` 返回 None）。
        assert!(
            thumb_metrics(px(300.), px(120.), px(0.)).is_none(),
            "内容不溢出时不能出现滚动条"
        );

        tree.update(cx, |tree, cx| tree.cleanup(cx));
        let _ = std::fs::remove_dir_all(root);
    }

    #[gpui::test]
    fn context_menu_does_not_reenter_tree_update(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::components::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        let root = std::env::temp_dir().join(format!("deepterm-menu-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create menu root");
        let tree = cx.update(|cx| {
            cx.new(|cx| {
                SidebarFileTree::new_without_io(cx, Arc::new(LocalFileSystem), root.clone())
            })
        });
        let window = cx.open_window(gpui::size(px(400.), px(300.)), {
            let tree = tree.clone();
            move |_, _| ScrollHost { tree }
        });
        let handle: gpui::AnyWindowHandle = window.into();
        let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
        let entry = FileEntry {
            name: "main.rs".into(),
            path: root.join("main.rs"),
            kind: FileEntryKind::File,
            size: 0,
            symlink_target_is_dir: false,
        };
        cx.update(|window, cx| {
            tree.update(cx, |tree, cx| {
                // 必须在同一个 tree.update 内调用，覆盖此前的 double-lease 崩溃路径。
                tree.open_context_menu_for_entry(&entry, gpui::point(px(50.), px(50.)), window, cx);
                assert!(tree.context_menu.is_some());
                tree.close_context_menu(cx);
                tree.open_context_menu_for_root(gpui::point(px(20.), px(20.)), window, cx);
                assert!(tree.context_menu.is_some());
                tree.close_context_menu(cx);
                tree.cleanup(cx);
            });
        });
        let _ = std::fs::remove_dir_all(root);
    }

    /// 点击「顶层文件夹下面那一层文件夹」应正常开关，不能折叠后立刻又展开。
    ///
    /// 修复前的根因：未滚动时粘性目录行也会生成，并与真实行完全重叠；
    /// sticky 行在 mouse-down 折叠，被盖住的真实行在 mouse-up 又展开。
    ///
    /// 构造上直接用 `new_without_io` 注入缓存，并让两个目录都保持
    /// `expanded_folders` 已含状态——点击时若走「展开」分支会触发后台
    /// 读盘（`spawn_background_refresh`），测试调度器不允许这种不确定性。
    /// 因此这里只验证「点一次 = 折叠一次」这条回归，不跨越展开分支。
    #[gpui::test]
    fn nested_folder_click_toggles_once(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::components::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        let root =
            std::env::temp_dir().join(format!("deepterm-sticky-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b")).expect("create sticky root");
        let dir_a = root.join("a");
        let dir_b = dir_a.join("b");
        let tree = cx.update(|cx| {
            let tree = cx.new(|cx| {
                SidebarFileTree::new_without_io(cx, Arc::new(LocalFileSystem), root.clone())
            });
            tree.update(cx, |tree, _| {
                tree.compact_folders = false;
                tree.loader.begin_load(&root);
                tree.loader
                    .finish_load(&root, vec![dir_entry("a", dir_a.clone())]);
                tree.loader.begin_load(&dir_a);
                tree.loader
                    .finish_load(&dir_a, vec![dir_entry("b", dir_b.clone())]);
                tree.loader.begin_load(&dir_b);
                tree.loader.finish_load(
                    &dir_b,
                    (0..20)
                        .map(|index| {
                            file_entry(
                                &format!("f{index:02}.rs"),
                                dir_b.join(format!("f{index:02}.rs")),
                            )
                        })
                        .collect(),
                );
                tree.expanded_folders.insert(dir_a.clone());
                tree.expanded_folders.insert(dir_b.clone());
                tree.invalidate_flat_cache();
            });
            tree
        });
        let window = cx.open_window(gpui::size(px(300.), px(300.)), {
            let tree = tree.clone();
            move |_, _| ScrollHost { tree }
        });
        let handle: gpui::AnyWindowHandle = window.into();
        let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        // 不滚动、直接点「顶层文件夹下面那一层」（目录 b）。
        // 列表上方还有一行根目录行（同样高 `LIST_ROW_HEIGHT`），
        // 杠杆行序：a(第 0 行) / b(第 1 行)，所以 b 的中线是 1.5 行高。
        let b_row_y = LIST_ROW_HEIGHT + LIST_ROW_HEIGHT * 1.5;
        cx.simulate_click(
            gpui::point(px(60.), px(b_row_y)),
            gpui::Modifiers::default(),
        );
        cx.run_until_parked();
        let after = tree.read_with(cx, |tree, _| {
            (
                tree.expanded_folders.contains(&dir_a),
                tree.expanded_folders.contains(&dir_b),
            )
        });
        assert_eq!(
            after,
            (true, false),
            "点一次只应折叠 b；若变成 (true, true) 说明被重叠的粘性行又切回来了"
        );

        tree.update(cx, |tree, cx| tree.cleanup(cx));
        let _ = std::fs::remove_dir_all(root);
    }

    /// 侧栏变窄时，目录行后面的 git 圆点必须仍然可见。
    ///
    /// 回归背景：横向可滚动宽度改成按字体度量实测之后，内容层被撑到「最宽
    /// 一行」的宽度。侧栏变窄时视口随之变窄，但内容层不变，行尾的徽标被
    /// `overflow_x_scroll` 裁到视口外——用户就看不到目录后的圆点了。
    #[gpui::test]
    /// 侧栏变窄时，目录行后面的 git 圆点必须仍然可见，且不被滚动条遮住。
    #[gpui::test]
    fn git_badge_stays_visible_when_sidebar_narrows(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::components::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        let root = std::env::temp_dir().join(format!("deepterm-badge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("verylongdirectoryname")).expect("create badge root");
        let dir = root.join("verylongdirectoryname");
        let tree = cx.update(|cx| {
            cx.new(|cx| {
                let mut tree =
                    SidebarFileTree::new_without_io(cx, Arc::new(LocalFileSystem), root.clone());
                tree.compact_folders = false;
                tree.loader.begin_load(&root);
                tree.loader
                    .finish_load(&root, vec![dir_entry("verylongdirectoryname", dir.clone())]);
                tree.invalidate_flat_cache();
                tree.set_git_status(
                    Some((
                        root.to_string_lossy().into_owned(),
                        Arc::new(
                            [(
                                "verylongdirectoryname/inner.rs".to_string(),
                                FileStatus::Untracked,
                            )]
                            .into_iter()
                            .collect(),
                        ),
                    )),
                    Arc::new(HashSet::new()),
                    cx,
                );
                tree
            })
        });
        // 侧栏很窄：远小于「最长名称 + 缩进 + 徽标」的宽度。
        let window = cx.open_window(gpui::size(px(120.), px(300.)), {
            let tree = tree.clone();
            move |_, _| ScrollHost { tree }
        });
        let handle: gpui::AnyWindowHandle = window.into();
        let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        // 目录行必须仍然带有 git 状态（徽标的数据源没丢）。
        let has_status = tree.read_with(cx, |tree, _| tree.git_directory_status(&dir).is_some());
        assert!(has_status, "目录行必须保留 git 状态（圆点才有内容可画）");

        // 徽标锚定的 x 必须落在视口内：视口 120px 时，计算出的左侧偏移
        // 加上徽标自身宽度不能越过 120px，否则它又被裁掉了。
        let content_w = tree.read_with(cx, |tree, _| tree.tree_content_width);
        assert!(
            content_w > px(0.),
            "内容宽度必须被测量出来（横向滚动范围依赖它）"
        );

        // 真实渲染几何（读 GPUI 记录的实际布局边界，不重算我自己的公式）：
        // 徽标必须完整落在视口内，且**不能与右侧纵向滚动条重叠**。
        // 这条覆盖了「滚动条遮住目录后圆点」那个回归。
        let badge = cx.debug_bounds("file-tree-git-badge");
        let badge = badge.expect("徽标必须被渲染出来");
        assert!(
            badge.left() >= px(0.) && badge.right() <= px(120.),
            "徽标必须完整落在视口内（left={:?} right={:?}）",
            badge.left(),
            badge.right()
        );

        // 纵向滚动条挂载在外层侧边栏面板的 12px 右侧 inset 内，不占文件树
        // 视口宽度；徽标右缘应贴齐内容视口右缘，与顶部侧边栏开关按钮及根目
        // 录操作按钮保持同一垂直对齐线。
        let viewport = tree.read_with(cx, |tree, _| {
            tree.horizontal_scroll_handle.bounds().size.width
        });
        assert!(viewport > px(0.), "视口宽度必须已回填");
        assert!(
            (viewport - GIT_BADGE_RIGHT_INSET - badge.right()).abs() <= px(0.5),
            "徽标右缘应落在内容视口右缘内侧 GIT_BADGE_RIGHT_INSET 处（badge.right={:?} viewport={:?}）",
            badge.right(),
            viewport
        );

        // 长文件名必须截断在 git 徽标左侧并留出可见间隙，不能延伸覆盖 `U`/`M`/圆点。
        let name_bounds = cx
            .debug_bounds("file-tree-entry-name")
            .expect("文件名节点必须被渲染出来");
        const MIN_NAME_BADGE_GAP: Pixels = px(4.0);
        assert!(
            name_bounds.right() <= badge.left() - MIN_NAME_BADGE_GAP,
            "文件名右缘不得超过 git 徽标位置（name.right={:?} badge.left={:?}）",
            name_bounds.right(),
            badge.left()
        );

        tree.update(cx, |tree, cx| tree.cleanup(cx));
        let _ = std::fs::remove_dir_all(root);
    }

    /// 侧边栏拉宽超过最短内容宽度（如 400px > 240px）时，目录后的 git 圆点
    /// 仍必须完整可见并贴齐视口右缘，不能被窄于视口的 `uniform_list` 截断成半圆或裁没。
    #[gpui::test]
    fn git_badge_stays_unclipped_when_sidebar_widens_past_content(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::components::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        let root = std::env::temp_dir().join(format!(
            "deepterm-wide-badge-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create wide badge root");
        let dir = root.join("src");
        let tree = cx.update(|cx| {
            cx.new(|cx| {
                let mut tree =
                    SidebarFileTree::new_without_io(cx, Arc::new(LocalFileSystem), root.clone());
                tree.compact_folders = false;
                tree.loader.begin_load(&root);
                tree.loader
                    .finish_load(&root, vec![dir_entry("src", dir.clone())]);
                tree.invalidate_flat_cache();
                tree.set_git_status(
                    Some((
                        root.to_string_lossy().into_owned(),
                        Arc::new(
                            [("src/main.rs".to_string(), FileStatus::Untracked)]
                                .into_iter()
                                .collect(),
                        ),
                    )),
                    Arc::new(HashSet::new()),
                    cx,
                );
                tree
            })
        });
        let window = cx.open_window(gpui::size(px(400.), px(300.)), {
            let tree = tree.clone();
            move |_, _| ScrollHost { tree }
        });
        let handle: gpui::AnyWindowHandle = window.into();
        let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let viewport = tree.read_with(cx, |tree, _| {
            tree.horizontal_scroll_handle.bounds().size.width
        });
        assert!(viewport >= px(399.), "宽侧栏视口应为 400px（实际 {:?}）", viewport);
        let badge = cx
            .debug_bounds("file-tree-git-badge")
            .expect("宽侧栏下 git 圆点必须被渲染出来");
        assert!(
            (viewport - GIT_BADGE_RIGHT_INSET - badge.right()).abs() <= px(0.5),
            "宽侧栏下圆点右缘应落在视口右缘内侧 GIT_BADGE_RIGHT_INSET（badge={:?} viewport={:?}）",
            badge,
            viewport
        );
        assert!(
            (badge.size.width - GIT_BADGE_WIDTH).abs() <= px(0.5),
            "圆点宽度不得被截断（actual={:?} expected={:?}）",
            badge.size.width,
            GIT_BADGE_WIDTH
        );

        tree.update(cx, |tree, cx| tree.cleanup(cx));
        let _ = std::fs::remove_dir_all(root);
    }

    /// 粘性目录行必须挡住背后的真实行，且只切换一次。
    #[gpui::test]
    fn sticky_folder_row_toggles_once_and_blocks_rows_behind(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::components::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        let root =
            std::env::temp_dir().join(format!("deepterm-sticky-block-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create sticky block root");
        let tree = cx.update(|cx| {
            cx.new(|cx| {
                SidebarFileTree::new_without_io(cx, Arc::new(LocalFileSystem), root.clone())
            })
        });
        let window = cx.open_window(gpui::size(px(300.), px(300.)), {
            let tree = tree.clone();
            move |_, _| ScrollHost { tree }
        });
        let handle: gpui::AnyWindowHandle = window.into();
        let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
        cx.run_until_parked();

        let dir_a = root.join("a");
        let dir_b = dir_a.join("b");
        let mut children: Vec<FileEntry> = (0..20)
            .map(|index| FileEntry {
                name: format!("f{index:02}.rs"),
                path: dir_b.join(format!("f{index:02}.rs")),
                kind: FileEntryKind::File,
                size: 0,
                symlink_target_is_dir: false,
            })
            .collect();
        children.push(FileEntry {
            name: "b".into(),
            path: dir_b.clone(),
            kind: FileEntryKind::Directory,
            size: 0,
            symlink_target_is_dir: false,
        });
        tree.update(cx, |tree, _| {
            tree.compact_folders = false;
            tree.loader.begin_load(&root);
            tree.loader.finish_load(
                &root,
                vec![FileEntry {
                    name: "a".into(),
                    path: dir_a.clone(),
                    kind: FileEntryKind::Directory,
                    size: 0,
                    symlink_target_is_dir: false,
                }],
            );
            tree.loader.begin_load(&dir_a);
            tree.loader.finish_load(
                &dir_a,
                vec![FileEntry {
                    name: "b".into(),
                    path: dir_b.clone(),
                    kind: FileEntryKind::Directory,
                    size: 0,
                    symlink_target_is_dir: false,
                }],
            );
            tree.loader.begin_load(&dir_b);
            tree.loader.finish_load(&dir_b, children);
            tree.expanded_folders.insert(dir_b.clone());
            tree.expanded_folders.insert(dir_a.clone());
            tree.invalidate_flat_cache();
        });

        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        // 滚到 b 的子项中间：此时 a / b 的 sticky 头贴在列表顶部。
        for _ in 0..20 {
            cx.simulate_event(gpui::ScrollEvent {
                source: gpui::ScrollSource::Pointer,
                position: gpui::point(px(150.), px(150.)),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-120.))),
                modifiers: gpui::Modifiers::default(),
                touch_phase: gpui::TouchPhase::Moved,
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
        }
        let visible = tree.read_with(cx, |tree, _| tree.visible_range.clone());
        assert!(visible.start > 1, "必须已滚动出首行，sticky 头才会出现");

        // 点击最顶上的 sticky 行：只应折叠一次，不能「关了又开」。
        //
        // 纵向坐标要落在**列表视口**内：列表上方还有一行根目录行（同样高
        // `LIST_ROW_HEIGHT`），sticky 头因此从 `LIST_ROW_HEIGHT` 开始。这里取
        // 第一层 sticky 行（目录 `a`）的中线。
        let sticky_y = LIST_ROW_HEIGHT + LIST_ROW_HEIGHT / 2.0;
        cx.simulate_click(
            gpui::point(px(60.), px(sticky_y)),
            gpui::Modifiers::default(),
        );
        cx.run_until_parked();
        let expanded = tree.read_with(cx, |tree, _| {
            (
                tree.expanded_folders.contains(&dir_a),
                tree.expanded_folders.contains(&dir_b),
            )
        });
        assert_eq!(
            expanded,
            (false, true),
            "点击最顶上的 sticky 行只应折叠对应目录一次（此前会被真实行的 click 再切回来）"
        );

        tree.update(cx, |tree, cx| tree.cleanup(cx));
        let _ = std::fs::remove_dir_all(root);
    }
}
