//! 应用主窗口：标题栏 + 侧边栏 + 编辑器 + 主区（终端）的组合与接线。
//!
//! # 为什么单独成文件
//!
//! 这里装的是「窗口」这个层次的东西：哪些实体要建、它们之间怎么互相通知、
//! 标签页组怎么切换、会话怎么落盘。它**不属于** `workspace`（那是单个工作区
//! 内部的 tab / 分屏），也不该压在 `lib.rs` 里——`lib.rs` 只负责声明模块与
//! 启动初始化。
//!
//! # 三个有界状态的由来
//!
//! 见 [`FileTreeEditorStates`]：每个标签页组为每个访问过的文件树缓存一份
//! 编辑器状态（全文基线 + Rope + 撤销历史），无上限时随访问过的目录数线性
//! 增长，长时间使用会把 RSS 推到 1GB+。

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnimationExt, App, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, Styled, Subscription, WeakEntity, Window, actions, div, px, svg,
};

use crate::assets::Icon;
use crate::components::macos_select::{MacosSelect, SelectPopupPosition};
use crate::components::notification::{NotificationKind, NotificationManager};
use crate::editor::{Editor, FileTreeEditorState, FileTreeKey};
use crate::sidebar_view::font_view::FontSettingsView;
use crate::sidebar_view::host_view::HostView;
use crate::sidebar_view::keychain_view::KeychainSidebarView;
use crate::ssh_view::picker::{ShowSshPicker, SshPicker};
use crate::theme::ActiveTheme;
use crate::workspace::ToggleSidebar;
use crate::workspace::client_decorations::client_side_decorations;
use crate::workspace::persistence::PersistenceManager;
use crate::workspace::session_state::{
    AppSessionState, WorkspaceGroupSessionState, WorkspaceSessionState,
};
use crate::workspace::sidebar::{
    DEFAULT_TAB_GROUP_ID, MacosSidebar, SidebarEvent, SidebarTabGroupState, SidebarTabItem,
};
use crate::workspace::title_bar::TitleBar;
use crate::workspace::transfer_bell::TransferBellPanel;
use crate::workspace::window_manager::WindowManager;
use crate::workspace::workspace::{Workspace, WorkspaceEvent};

// Define application-level actions
actions!(app, [Quit, NewWindow]);

const CONTEXT: &str = "AppWindow";

/// 编辑器「窗口跟随」时为主区（终端）保留的最小宽度：窗口变窄时编辑器
/// 按此上限收缩，避免吃掉全部增量把主区挤出窗口。
const MAIN_AREA_MIN_WIDTH: f32 = 320.0;

/// 顶部标签页组下拉在标签页组之后追加的一级菜单（用分割线隔开），
/// 让二级页可以直接切换而无需先返回一级菜单。(菜单 id, 显示名)
const SIDEBAR_QUICK_MENUS: &[(&str, &str)] = &[
    ("host", "Host"),
    ("keychain", "Keychain"),
    ("themes", "主题"),
    ("font", "字体"),
];

/// 每个标签页组保留的「非当前」文件树编辑器状态上限（FIFO 淘汰最旧）。
///
/// 每个条目持有该文件树下所有打开文件的全文基线（`original_content`）、
/// InputState 实体（Rope + 撤销历史 + tree-sitter 树）与 DiffView 实体，
/// 单条目即可达数十 MB。键空间 = 会话中访问过的每个终端/目录：关闭终端
/// 不会回收、只有切回同一棵树才 `take`，无上限时长会话单调增长
/// （长时间使用 RSS 涨到 1GB+ 的主要来源之一）。
///
/// 超出上限时淘汰最旧条目：被淘汰的树切回时按空状态恢复（文件需重新打开），
/// 内存从「随访问过的目录数线性增长」收敛为常数窗口。含未保存修改的条目
/// **不淘汰**（见 [`FileTreeEditorStates::save`]）。
const MAX_FILE_TREE_EDITOR_STATES: usize = 8;

/// `FileTreeKey -> FileTreeEditorState` 的有界表（FIFO 淘汰）。
///
/// 两处使用：默认标签页组（`AppWindow::default_file_tree_editor_states`）与
/// 各标签页组（`TabGroupWorkspace::file_tree_editor_states`）。
#[derive(Default)]
struct FileTreeEditorStates {
    map: HashMap<FileTreeKey, FileTreeEditorState>,
    /// 插入序（只含仍存活的键）。淘汰从队首取；`take` 时同步摘除。
    order: VecDeque<FileTreeKey>,
}

impl FileTreeEditorStates {
    /// 保存一个文件树的状态。已存在的键刷新内容并保持原队位（不重复入队）。
    ///
    /// 淘汰跳过带未保存修改的条目：`FileTreeEditorState` 是这些编辑的唯一
    /// 持有者，淘汰即静默丢失用户还没保存的工作（切回时只能重新从磁盘读）。
    fn save(&mut self, key: FileTreeKey, state: FileTreeEditorState) {
        if self.map.insert(key.clone(), state).is_none() {
            self.order.push_back(key);
        }
        // 淘汰跳过脏条目：每轮最多绕队列一周，全脏时保留全部（宁占内存不丢数据）。
        let mut scanned = 0usize;
        while self.map.len() > MAX_FILE_TREE_EDITOR_STATES && scanned < self.order.len() {
            let Some(oldest) = self.order.front().cloned() else {
                break;
            };
            scanned += 1;
            if self
                .map
                .get(&oldest)
                .is_some_and(|state| state.has_unsaved_edits())
            {
                // 脏条目不可淘汰：挪到队尾，让它排在干净条目之后被淘汰。
                self.order.pop_front();
                self.order.push_back(oldest);
                continue;
            }
            self.order.pop_front();
            self.map.remove(&oldest);
            // 淘汰成功说明队列里还有干净条目，下一轮重新计扫描预算。
            scanned = 0;
        }
    }

    /// 取出并移除一个文件树的状态（切回该树时恢复用）。
    fn take(&mut self, key: &FileTreeKey) -> Option<FileTreeEditorState> {
        self.order.retain(|k| k != key);
        self.map.remove(key)
    }
}

const TITLE_BAR_EXTRA_PAD_MACOS: f32 = 116.0;
const TITLE_BAR_EXTRA_PAD_MACOS_FS: f32 = 40.0;
const TITLE_BAR_EXTRA_PAD_WIN: f32 = 44.0;
const TITLE_BAR_EDITOR_ANIM_MS: u64 = 120;
const SIDEBAR_ENTER_MS: u64 = 300;
const SIDEBAR_EXIT_MS: u64 = 250;

/// 编辑器为空且侧边栏关闭时，标题栏为交通灯 + 侧边栏开关预留的左侧宽度。
fn title_bar_closed_pad(fullscreen: bool) -> f32 {
    if cfg!(target_os = "macos") {
        if fullscreen {
            TITLE_BAR_EXTRA_PAD_MACOS_FS
        } else {
            TITLE_BAR_EXTRA_PAD_MACOS
        }
    } else {
        TITLE_BAR_EXTRA_PAD_WIN
    }
}

/// 决定标题栏额外左内边距的三个状态维度（变化即需重新对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TitlePadContext {
    editor_empty: bool,
    sidebar_visible: bool,
    fullscreen: bool,
}

/// 标题栏额外左内边距的动画状态。
///
/// 正常翻转（编辑器开合、侧边栏显隐）用对应时长的动画从上一帧实际
/// padding 滑向新目标；但有些路径会改变目标却不 bump 开合纪元——例如
/// 切标签页组/文件树时 `save_to_file_tree_state` 清空编辑器或恢复文件
/// （`suppress_open_animation`），以及全屏切换改变预留常量。这类变化
/// 若沿用旧动画终点，标题栏 padding 会永久停在旧值（胶囊被压在交通灯
/// 下，或编辑器打开后胶囊仍多缩进一段）。所以按上下文快照识别突变并
/// 瞬时对齐。
#[derive(Debug)]
struct TitlePad {
    epoch: u32,
    start: f32,
    end: f32,
    ms: u64,
    last_context: Option<TitlePadContext>,
}

impl TitlePad {
    fn new() -> Self {
        Self {
            epoch: 0,
            start: 0.0,
            end: 0.0,
            ms: 0,
            last_context: None,
        }
    }

    /// 某上下文下标题栏应有的额外 padding。
    fn target_for(context: TitlePadContext) -> f32 {
        if context.editor_empty && !context.sidebar_visible {
            title_bar_closed_pad(context.fullscreen)
        } else {
            0.0
        }
    }

    /// 同步一帧并返回该帧的目标 padding。
    fn sync(
        &mut self,
        editor_flipped: bool,
        sidebar_flipped: bool,
        pad_snap: bool,
        context: TitlePadContext,
        editor_ms: u64,
        sidebar_ms: u64,
    ) -> f32 {
        let target = Self::target_for(context);
        let previous = self.last_context;
        let context_changed = previous != Some(context);
        self.last_context = Some(context);
        let previous_pad = previous.map(Self::target_for).unwrap_or(target);
        if editor_flipped {
            self.epoch = self.epoch.wrapping_add(1);
            self.start = previous_pad;
            self.end = target;
            self.ms = editor_ms;
        } else if sidebar_flipped {
            self.epoch = self.epoch.wrapping_add(1);
            self.start = previous_pad;
            self.end = target;
            self.ms = sidebar_ms;
        } else if pad_snap || context_changed {
            self.start = target;
            self.end = target;
            self.ms = 0;
        }
        target
    }

    /// 是否需要播放插值动画（无变化/已瞬时对齐时走静态分支）。
    fn is_animating(&self) -> bool {
        self.epoch != 0 && self.start != self.end
    }
}

/// Root component that contains title bar, sidebar and workspace
struct TabGroupWorkspace {
    id: String,
    workspace: Option<Entity<Workspace>>,
    pending_session: Option<WorkspaceSessionState>,
    /// 每个文件树的编辑器状态（有界，见 [`FileTreeEditorStates`]）
    file_tree_editor_states: FileTreeEditorStates,
}

pub struct AppWindow {
    title_bar: Entity<TitleBar>,
    /// 传输任务铃铛面板：通过 TitleBar 的 trailing 插槽挂载。
    transfer_bell: Entity<TransferBellPanel>,
    default_workspace: Entity<Workspace>,
    workspace: Entity<Workspace>,
    tab_group_workspaces: Vec<TabGroupWorkspace>,
    ssh_picker: Entity<SshPicker>,
    /// 侧边栏实体。曾是 crate 根模块里的同级可见字段，搬进子模块后需要
    /// `pub(crate)` 才能被 `editor`（文件树定位）与 `window_manager` 访问。
    pub(crate) sidebar: Entity<MacosSidebar>,
    pub(crate) editor: Entity<Editor>,
    notification_manager: Entity<NotificationManager>,
    tab_group_select: Entity<MacosSelect>,
    /// 默认标签页组的文件树编辑器状态（有界，见 [`FileTreeEditorStates`]）
    default_file_tree_editor_states: FileTreeEditorStates,
    /// 当前活动的文件树标识符
    current_file_tree_key: Option<FileTreeKey>,
    _sidebar_hide_task: Option<gpui::Task<()>>,
    host_view: Entity<HostView>,
    keychain_view: Entity<KeychainSidebarView>,
    persistence: PersistenceManager,
    /// 本窗口是否负责写盘（多窗口共用 session_state.json，只能有一个写者）
    is_main_window: bool,
    workspace_subscriptions: HashMap<gpui::EntityId, Subscription>,
    pending_save_task: Option<gpui::Task<()>>,
    /// 关窗时要落盘的窗口尺寸（由 `before_window_remove` 传入）。
    ///
    /// 用一次性中转而不是直接字段传递：`save_session_with_default` 还有
    /// 其他调用方（普通自动保存），它们没有窗口上下文，这里留 `None`
    /// 表示"这次不更新尺寸"，而不是"把尺寸清空"。
    pending_window_size: Option<(f32, f32)>,
    _sidebar_subscription: Option<Subscription>,
    /// 标题栏左侧预留 padding 的动画状态：侧边栏 + 编辑器 + 全屏切换共同驱动。
    /// 由 [`TitlePad`] 统一维护，避免恢复/切组等不换纪元的路径停在旧值。
    title_pad: TitlePad,
    last_sidebar_epoch: u32,
    /// 上帧侧边栏宽度：拖拽右边缘时宽度连续变化但不换 epoch，用它算增量
    /// 并让编辑器按比例分摊（显隐动画期间宽度不变，不会误触发）。
    last_sidebar_width: f32,
    last_editor_epoch: u32,
    /// 编辑器 tab 栏左内边距动画纪元：与侧边栏/编辑器翻转同步递增。
    tab_pad_epoch: u32,
    /// 上次渲染时的全屏状态，用于全屏切换后重新同步静态 pad。
    last_fullscreen: bool,
}

/// AppWindow::new 构建的全部实体（从 300 行内联构造拆出，便于阅读）。
struct BuiltEntities {
    workspace: Entity<Workspace>,
    transfer_bell: Entity<TransferBellPanel>,
    title_bar: Entity<TitleBar>,
    ssh_picker: Entity<SshPicker>,
    host_view: Entity<HostView>,
    keychain_view: Entity<KeychainSidebarView>,
    sidebar: Entity<MacosSidebar>,
    is_main_window: bool,
}

/// wire_callbacks 产出的实体与订阅。
struct WiredCallbacks {
    subscription: Subscription,
    tab_group_select: Entity<MacosSelect>,
    editor: Entity<Editor>,
}

impl AppWindow {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let persistence = PersistenceManager::new();
        let session = persistence.load_session().ok().flatten();
        let workspace = session
            .as_ref()
            .and_then(|session| {
                session.groups.iter().find_map(|group| {
                    (group.id == DEFAULT_TAB_GROUP_ID)
                        .then_some(group.workspace.as_ref())
                        .flatten()
                        .and_then(|workspace| Workspace::from_session_state(workspace, window, cx))
                })
            })
            .unwrap_or_else(|| Workspace::new(window, cx));
        let bundle = Self::build_entities(workspace.clone(), window, cx);

        let wired = Self::wire_callbacks(&bundle, window, cx);
        let mut this = Self {
            title_bar: bundle.title_bar.clone(),
            transfer_bell: bundle.transfer_bell.clone(),
            default_workspace: workspace.clone(),
            workspace: bundle.workspace.clone(),
            tab_group_workspaces: Vec::new(),
            ssh_picker: bundle.ssh_picker.clone(),
            sidebar: bundle.sidebar.clone(),
            editor: wired.editor,
            notification_manager: cx.new(|_cx| NotificationManager::new()),
            tab_group_select: wired.tab_group_select,
            default_file_tree_editor_states: FileTreeEditorStates::default(),
            current_file_tree_key: None,
            _sidebar_hide_task: None,
            host_view: bundle.host_view.clone(),
            keychain_view: bundle.keychain_view.clone(),
            persistence,
            is_main_window: bundle.is_main_window,
            workspace_subscriptions: HashMap::new(),
            pending_save_task: None,
            pending_window_size: None,
            _sidebar_subscription: Some(wired.subscription),
            title_pad: TitlePad::new(),
            last_sidebar_epoch: 0,
            last_sidebar_width: 0.0,
            last_editor_epoch: 0,
            tab_pad_epoch: 0,
            last_fullscreen: window.is_fullscreen(),
        };

        this.subscribe_workspace_events(workspace.clone(), window, cx);
        if let Some(session) = session {
            this.restore_tab_group_workspaces(session, cx);
        }
        this.sync_sidebar_tab_groups(cx);

        // 首帧 `render` 之前也可能打开文件：`deepterm <file>` 在 `window.defer`
        // 里执行，早于第一帧渲染。先下发一次可用宽度，保证这种打开也能按
        // 「与终端平分」确定默认宽度（之后每帧由 `render` 刷新）。
        let available_width = this.main_area_width(window, cx);
        this.editor.update(cx, |editor, _cx| {
            editor.set_available_width(available_width);
        });

        this
    }

    fn build_entities(
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> BuiltEntities {
        let tab_bar = workspace.read(cx).tab_bar.clone();
        let workspace_weak = workspace.downgrade();
        // 传输铃铛面板：独立的业务组件，通过 TitleBar 的 trailing 插槽挂载，
        // 自行观察 workspace 的传输任务。
        let transfer_bell = cx.new(|cx| {
            let mut bell = TransferBellPanel::new();
            bell.bind_workspace(workspace_weak, cx);
            bell
        });
        let title_bar = cx.new(|cx| {
            TitleBar::new("title-bar")
                .with_tab_bar(tab_bar, cx)
                .with_trailing(transfer_bell.clone())
        });

        let workspace_for_picker = workspace.clone();
        let ssh_picker =
            cx.new(|cx| SshPicker::new(window, cx).with_workspace(workspace_for_picker));

        workspace.update(cx, |ws, cx| {
            ws.set_ssh_picker(ssh_picker.clone(), cx);
        });

        // 创建侧边栏相关视图
        let font_settings_view = FontSettingsView::new(window, cx);
        let host_view = HostView::new(window, cx);
        let keychain_view = KeychainSidebarView::new(window, cx);

        // 创建 Sidebar Entity
        let app_window = cx.entity();
        // 多窗口共用同一个 session_state.json，必须指定唯一窗口负责写盘，
        // 否则后落盘的窗口会覆盖其他窗口的全部标签页与 SSH 会话。
        let is_main_window = WindowManager::claim_main_window(cx, &app_window);
        let sidebar = cx.new(|_cx| {
            let mut sidebar = MacosSidebar::new();
            sidebar.set_font_view(font_settings_view);
            sidebar.set_host_view(host_view.clone());
            sidebar.set_keychain_view(keychain_view.clone());
            sidebar.bind_app_window(app_window.downgrade());
            sidebar
        });
        BuiltEntities {
            workspace: workspace.clone(),
            transfer_bell,
            title_bar,
            ssh_picker,
            host_view: host_view.clone(),
            keychain_view: keychain_view.clone(),
            sidebar: sidebar.clone(),
            is_main_window,
        }
    }

    fn wire_callbacks(
        bundle: &BuiltEntities,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> WiredCallbacks {
        // 解构为与旧 new 内联代码相同的局部名，避免逐行改写接线代码。
        let BuiltEntities {
            workspace,
            transfer_bell: _,
            title_bar: _,
            ssh_picker: _,
            host_view,
            keychain_view,
            sidebar,
            is_main_window: _,
        } = bundle;
        let _workspace = workspace.clone();
        let host_view = host_view.clone();
        let keychain_view = keychain_view.clone();
        let sidebar = sidebar.clone();
        let app_window = cx.entity();

        let app_window_for_tab_group = app_window.downgrade();
        sidebar.update(cx, |sidebar, _cx| {
            sidebar.on_tab_group_select(move |group_id, window, cx| {
                if let Some(app_window) = app_window_for_tab_group.upgrade() {
                    let group_id = group_id.to_string();
                    app_window.update(cx, |this, cx| {
                        this.switch_tab_group_workspace(&group_id, window, cx);
                    });
                }
            });
        });

        let app_window_for_select = app_window.downgrade();
        let tab_group_select = MacosSelect::new(window, cx, vec!["0个标签页".into()], "0个标签页");
        tab_group_select.update(cx, |select, cx| {
            select.set_popup_position(SelectPopupPosition::BelowTrigger, cx);
            select.on_select(move |_label, index, window, cx| {
                if let Some(app_window) = app_window_for_select.upgrade() {
                    // 先以只读方式取标签页组快照，避免在回调内嵌套 update AppWindow
                    let tab_items = {
                        let app = app_window.read(cx);
                        let count = app.default_workspace.read(cx).tab_bar.read(cx).tabs.len();
                        app.sidebar
                            .read(cx)
                            .tab_group_select_items(format!("{}个标签页", count))
                    };
                    let tab_count = tab_items.len();
                    if index < tab_count {
                        if let Some((group_id, _)) = tab_items.get(index) {
                            let group_id = group_id.clone();
                            app_window.update(cx, |this, cx| {
                                this.switch_tab_group_workspace(&group_id, window, cx);
                            });
                        }
                    } else if let Some((menu_id, menu_label)) =
                        SIDEBAR_QUICK_MENUS.get(index - tab_count)
                    {
                        let menu_id = menu_id.to_string();
                        let menu_label = menu_label.to_string();
                        // 延后到下一帧更新 sidebar / MacosSelect，避开
                        // MacosSelect::confirm 更新栈内的重入 panic
                        let app_window = app_window.clone();
                        window.defer(cx, move |_window, cx| {
                            app_window.update(cx, |this, cx| {
                                this.sidebar.update(cx, |sidebar, cx| {
                                    sidebar.handle_item_select(&menu_id, cx);
                                });
                                // 二级页本身即为选中态，触发器显示对应一级菜单名
                                this.tab_group_select.update(cx, |select, cx| {
                                    select.set_selected(menu_label.clone(), cx);
                                });
                                cx.notify();
                            });
                        });
                    }
                }
            });
        });

        // 设置侧边栏标签页双击回调：立即打开文件树页，后台加载内容
        let app_window_for_dblclick = app_window.downgrade();
        let sidebar_for_dblclick = sidebar.clone();
        sidebar.update(cx, |sidebar, _cx| {
            sidebar.on_tab_double_click(move |group_id, tab_id, _tab_label, this, window, cx| {
                let sidebar = sidebar_for_dblclick.clone();
                let group_id = group_id.to_string();
                let tab_id = tab_id.to_string();
                if let Some(workspace) = Self::activate_sidebar_tab(
                    app_window_for_dblclick.clone(),
                    &group_id,
                    &tab_id,
                    this,
                    window,
                    cx,
                ) {
                    this.show_file_tree_page();
                    window.defer(cx, move |window, cx| {
                        workspace.update(cx, |ws, cx| {
                            ws.handle_sidebar_tab_double_click(&tab_id, sidebar, window, cx);
                        });
                    });
                }
            });
        });

        // 设置侧边栏标签页单击回调：切换 workspace + 顶部标签页 + 聚焦终端 + 高亮侧边栏（立即执行）
        let app_window_for_single = app_window.downgrade();
        sidebar.update(cx, |sidebar, _cx| {
            sidebar.on_tab_single_click(move |group_id, tab_id, _tab_label, this, window, cx| {
                Self::activate_sidebar_tab(
                    app_window_for_single.clone(),
                    group_id,
                    tab_id,
                    this,
                    window,
                    cx,
                );
            });
        });
        let sidebar_for_host = sidebar.clone();
        host_view.update(cx, |hv, _cx| {
            hv.on_select(move |id, _window, cx| {
                sidebar_for_host.update(cx, |this, cx| {
                    this.handle_item_select(id, cx);
                    this.notify_app_window(cx);
                });
            });
        });
        let app_window_for_host = app_window.downgrade();
        host_view.update(cx, |hv, _cx| {
            hv.on_connect(move |config, window, cx| {
                if let Some(app_window) = app_window_for_host.upgrade() {
                    app_window.update(cx, |this, cx| {
                        this.workspace.update(cx, |ws, cx| {
                            ws.create_ssh_terminal_with_config(config, window, cx);
                        });
                    });
                }
            });
        });

        // 设置 KeychainSidebarView 回调
        let sidebar_for_keychain = sidebar.clone();
        keychain_view.update(cx, |kv, _cx| {
            kv.on_select(move |id, _window, cx| {
                sidebar_for_keychain.update(cx, |this, cx| {
                    this.handle_item_select(id, cx);
                    this.notify_app_window(cx);
                });
            });
        });

        // 创建 Editor
        let editor: Entity<Editor> = cx.new(|cx| Editor::new(window, cx));
        editor.update(cx, |editor, _cx| {
            editor.bind_app_window(app_window.downgrade());
        });

        // 文件树点击 → Editor 打开文件
        let editor_for_open = editor.downgrade();
        let sidebar_subscription = cx.subscribe_in(
            &sidebar,
            window,
            move |_this, _, event: &SidebarEvent, window, cx| match event {
                SidebarEvent::TabGroupsChanged => {
                    let app_window = cx.entity().clone();
                    window.defer(cx, move |_window, cx| {
                        app_window.update(cx, |this, cx| {
                            this.sync_sidebar_tab_groups(cx);
                        });
                    });
                }
                SidebarEvent::FocusActiveTerminal => {
                    _this.workspace.update(cx, |workspace, cx| {
                        workspace.focus_active_tab_panel(window, cx);
                    });
                }
                SidebarEvent::LocateActiveFile => {
                    let location = _this.editor.read(cx).active_location();
                    let sidebar = _this.sidebar.clone();
                    window.defer(cx, move |_window, cx| {
                        let Some((path, config)) = location else {
                            return;
                        };
                        let Some(tree) = sidebar.read(cx).file_tree_view() else {
                            return;
                        };
                        let matches_backend = tree.read(cx).matches_backend(config.as_ref());
                        if matches_backend {
                            tree.update(cx, |tree, cx| {
                                tree.reveal(path, cx);
                            });
                        }
                    });
                }
                SidebarEvent::OpenInTerminal {
                    path,
                    ssh_config,
                    run_script,
                } => {
                    let workspace = _this.workspace.clone();
                    let path = path.clone();
                    let config = ssh_config.as_deref().cloned();
                    let run_script = *run_script;
                    window.defer(cx, move |window, cx| {
                        workspace.update(cx, |workspace, cx| {
                            if let Some(config) = config {
                                workspace.create_ssh_terminal_with_config_and_cwd(
                                    &config,
                                    Some(path.to_string_lossy().into_owned()),
                                    window,
                                    cx,
                                );
                            } else if run_script {
                                workspace.run_local_script_in_terminal(path, window, cx);
                            } else {
                                workspace.create_local_terminal_in_directory(path, window, cx);
                            }
                        });
                    });
                }
                SidebarEvent::CompareFiles {
                    left,
                    right,
                    ssh_config,
                } => {
                    let editor = editor_for_open.clone();
                    let (left, right) = (left.clone(), right.clone());
                    let config = ssh_config.as_deref().cloned();
                    window.defer(cx, move |window, cx| {
                        if let Some(editor) = editor.upgrade() {
                            editor.update(cx, |editor, cx| {
                                editor.open_file_comparison(left, right, config, window, cx);
                            });
                        }
                    });
                }
                SidebarEvent::PreviewFile { path, ssh_config } => {
                    let editor = editor_for_open.clone();
                    let path = path.clone();
                    let config = ssh_config.clone();
                    window.defer(cx, move |window, cx| {
                        if let Some(editor) = editor.upgrade() {
                            editor.update(cx, |e, cx| {
                                if let Some(config) = config {
                                    e.preview_remote_file(
                                        path.to_string_lossy().to_string(),
                                        *config,
                                        window,
                                        cx,
                                    );
                                } else {
                                    e.preview_local_file(path, window, cx);
                                }
                            });
                        }
                    });
                }
                SidebarEvent::OpenFile { path, ssh_config } => {
                    let editor = editor_for_open.clone();
                    let path = path.clone();
                    let config = ssh_config.clone();
                    window.defer(cx, move |window, cx| {
                        if let Some(editor) = editor.upgrade() {
                            editor.update(cx, |e, cx| {
                                if let Some(config) = config {
                                    e.open_remote_file(
                                        path.to_string_lossy().to_string(),
                                        *config,
                                        window,
                                        cx,
                                    );
                                } else {
                                    e.open_file(path, window, cx);
                                }
                            });
                        }
                    });
                }
                SidebarEvent::StartTransfer { request } => {
                    // 文件树发起的传输（右键下载 / 拖拽上传）：交给当前激活 workspace
                    // 的传输协调器，复用统一的进度 / 冲突 / 取消链路。
                    let workspace = _this.workspace.clone();
                    let request = (**request).clone();
                    window.defer(cx, move |window, cx| {
                        workspace.update(cx, |ws, cx| {
                            ws.start_transfer_request(
                                "sidebar".to_string(),
                                request,
                                window.window_handle(),
                                cx,
                            );
                        });
                    });
                }
                SidebarEvent::PathRenamed {
                    from,
                    to,
                    ssh_config,
                } => {
                    // 文件树里改了名：已打开的标签必须跟着改，否则保存时会把内容
                    // 写回旧路径、把刚删掉的旧文件又复活出来。
                    let editor = editor_for_open.clone();
                    let (from, to) = (from.clone(), to.clone());
                    let config = ssh_config.as_deref().cloned();
                    window.defer(cx, move |_window, cx| {
                        if let Some(editor) = editor.upgrade() {
                            editor.update(cx, |e, cx| {
                                e.rename_open_path(&from, &to, config.as_ref(), cx);
                            });
                        }
                    });
                }
                SidebarEvent::PathRemoved { path, ssh_config } => {
                    // 文件树里删掉了：关闭干净标签；未保存标签保留最后一份内存内容。
                    let editor = editor_for_open.clone();
                    let path = path.clone();
                    let config = ssh_config.as_deref().cloned();
                    window.defer(cx, move |_window, cx| {
                        if let Some(editor) = editor.upgrade() {
                            editor.update(cx, |e, cx| {
                                e.close_open_path(&path, config.as_ref(), cx);
                            });
                        }
                    });
                }
                SidebarEvent::OpenDiffLoading { path, repo, staged } => {
                    let editor = editor_for_open.clone();
                    let (path, repo) = (path.clone(), repo.clone());
                    let staged = *staged;
                    window.defer(cx, move |window, cx| {
                        if let Some(editor) = editor.upgrade() {
                            editor.update(cx, |e, cx| {
                                e.open_diff_file_loading(path, repo, staged, window, cx)
                            });
                        }
                    });
                }
                SidebarEvent::GitIndexChanged { path } => {
                    // Git 面板已经自行刷新列表，这里让编辑器重算行标记；
                    // 放弃更改还会改变工作区内容，已打开的 diff 页一并刷新。
                    let editor = editor_for_open.clone();
                    let path = path.clone();
                    window.defer(cx, move |_, cx| {
                        if let Some(editor) = editor.upgrade() {
                            editor.update(cx, |e, cx| {
                                e.refresh_git_marks_for_path(&path, cx);
                                e.refresh_diff_for_path(&path, cx);
                            });
                        }
                    });
                }
                SidebarEvent::GitOperationFailed { message } => {
                    _this.show_notification(
                        message.clone(),
                        crate::components::notification::NotificationKind::Error,
                        cx,
                    );
                }
                SidebarEvent::GitCommitDone => {
                    let editor = editor_for_open.clone();
                    window.defer(cx, move |_, cx| {
                        if let Some(editor) = editor.upgrade() {
                            editor.update(cx, |e, cx| {
                                // HEAD 前移：所有 diff 页的左栏与 hunk 全部过期。
                                e.refresh_all_diff_views(cx);
                                // 已打开文件的行变更标记（HEAD↔工作区）同样
                                // 整体过期，一并重算——此前缺失，刚提交完的
                                // 文件行号区还显示满屏“已修改”色条。
                                e.refresh_all_git_marks(cx);
                            });
                        }
                    });
                    _this.show_notification(
                        "提交成功",
                        crate::components::notification::NotificationKind::Success,
                        cx,
                    );
                }
                SidebarEvent::GitRepoChanged => {
                    let editor = editor_for_open.clone();
                    window.defer(cx, move |_, cx| {
                        if let Some(editor) = editor.upgrade() {
                            editor.update(cx, |e, cx| {
                                // stash pop/冲突解决会整体改写工作区：所有
                                // diff 页与行标记全部重算；操作本身在面板
                                // 已有行内反馈，这里不再弹通知。
                                e.refresh_all_diff_views(cx);
                                e.refresh_all_git_marks(cx);
                            });
                        }
                    });
                }
            },
        );

        WiredCallbacks {
            subscription: sidebar_subscription,
            tab_group_select,
            editor,
        }
    }

    /// 提取侧边栏标签页单击/双击的公共切换逻辑：切换 workspace、top tab、聚焦终端、高亮侧边栏。
    /// 返回当前 workspace entity，供双击回调后续用于创建文件树。
    fn activate_sidebar_tab(
        app_window: WeakEntity<Self>,
        group_id: &str,
        tab_id: &str,
        sidebar: &mut MacosSidebar,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<Workspace>> {
        let aw = app_window.upgrade()?;
        let workspace = {
            let app = aw.read(cx);
            if group_id == DEFAULT_TAB_GROUP_ID {
                app.default_workspace.clone()
            } else if let Some(ws) = app.tab_group_workspace(group_id) {
                ws
            } else {
                log::warn!("未找到标签页组 workspace: {}", group_id);
                return None;
            }
        };
        aw.update(cx, |app_window, cx| {
            app_window.switch_tab_group_workspace(group_id, window, cx);
        });
        workspace.update(cx, |ws, cx| {
            ws.switch_to_tab(tab_id, cx);
            ws.focus_active_tab_panel(window, cx);
        });
        sidebar.select_item(group_id);
        aw.update(cx, |_, cx| cx.notify());
        Some(workspace)
    }

    fn subscribe_workspace_events(
        &mut self,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entity_id = workspace.entity_id();
        if self.workspace_subscriptions.contains_key(&entity_id) {
            return;
        }

        let subscription = cx.subscribe_in(
            &workspace,
            window,
            |this, _, event: &WorkspaceEvent, window, cx| match event {
                WorkspaceEvent::SessionChanged => {
                    this.defer_save_session(cx);
                    let sidebar = this.sidebar.clone();
                    let workspace = this.workspace.clone();
                    window.defer(cx, move |window, cx| {
                        if sidebar.read(cx).current_view()
                            != &crate::workspace::sidebar::SidebarView::FileTree
                        {
                            return;
                        }
                        let active_tab_id = workspace.read(cx).active_tab_id().to_string();
                        workspace.update(cx, |ws, cx| {
                            ws.handle_sidebar_tab_double_click(&active_tab_id, sidebar, window, cx);
                        });
                    });
                }
                WorkspaceEvent::TabBarChanged => {
                    let app_window = cx.entity();
                    window.defer(cx, move |_window, cx| {
                        app_window.update(cx, |this, cx| {
                            this.sync_sidebar_tab_groups(cx);
                        });
                    });
                }
                WorkspaceEvent::OpenPath {
                    path,
                    line,
                    col,
                    ssh_config,
                    terminal_cwd,
                } => {
                    crate::workspace::sidebar::handle_open_path(
                        this.editor.clone(),
                        this.sidebar.clone(),
                        crate::workspace::sidebar::OpenPathRequest {
                            path: path.clone(),
                            line: *line,
                            col: *col,
                            ssh_config: ssh_config.as_deref().cloned(),
                            terminal_cwd: terminal_cwd.clone(),
                        },
                        window,
                        cx,
                    );
                }
                WorkspaceEvent::TransferFinished { dirs, moves } => {
                    // 传输真正结束后再刷新文件树（远端没有 watcher，只能靠这条链路）。
                    // Move 必须按传输层返回的真实目标同步树和已打开标签，尤其是冲突自动改名。
                    let sidebar = this.sidebar.clone();
                    let dirs = dirs.clone();
                    let moves = moves.clone();
                    window.defer(cx, move |_window, cx| {
                        let Some(tree) = sidebar.read(cx).file_tree_view() else {
                            return;
                        };
                        tree.update(cx, |tree, cx| {
                            for (from, to) in &moves {
                                if from.matches_fs(tree.is_local(), tree.ssh_config())
                                    && to.matches_fs(tree.is_local(), tree.ssh_config())
                                {
                                    tree.apply_path_renamed(&from.path_buf(), &to.path_buf(), cx);
                                }
                            }
                            tree.refresh_affected_dirs(&dirs, cx);
                        });
                    });
                }
            },
        );
        self.workspace_subscriptions.insert(entity_id, subscription);

        // 注入「最后一个 tab 关闭、窗口即将移除」回调：
        // 关窗会销毁本窗口的 AppWindow，防抖任务随之丢失，必须同步落盘。
        let app_window_weak = cx.entity().downgrade();
        workspace.update(cx, |ws, _cx| {
            ws.set_on_last_tab_close(Box::new(move |cx, default_state, window_size| {
                if let Some(app) = app_window_weak.upgrade() {
                    app.update(cx, |app, cx| {
                        app.flush_pending_save_with_default(default_state, window_size, cx)
                    });
                }
            }));
        });
    }

    fn tab_group_workspace(&self, group_id: &str) -> Option<Entity<Workspace>> {
        self.tab_group_workspaces
            .iter()
            .find(|group| group.id == group_id)
            .and_then(|group| group.workspace.clone())
    }

    fn active_tab_group_id(&self) -> String {
        self.tab_group_workspaces
            .iter()
            .find_map(|group| {
                let workspace = group.workspace.as_ref()?;
                (workspace.entity_id() == self.workspace.entity_id()).then(|| group.id.clone())
            })
            .unwrap_or_else(|| DEFAULT_TAB_GROUP_ID.to_string())
    }

    fn restore_tab_group_workspaces(&mut self, session: AppSessionState, cx: &mut Context<Self>) {
        let mut seen_group_ids = std::collections::HashSet::new();
        let sidebar_groups = session
            .groups
            .iter()
            .filter(|group| {
                group.id != DEFAULT_TAB_GROUP_ID && seen_group_ids.insert(group.id.clone())
            })
            .map(|group| SidebarTabGroupState {
                id: group.id.clone(),
                label: group.label.clone().unwrap_or_else(|| group.id.clone()),
                collapsed: group.collapsed,
            })
            .collect();
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.restore_tab_groups(sidebar_groups, cx);
        });

        // 用户创建的标签页组只恢复侧边栏元数据，具体 workspace 延迟到用户
        // 手动选中该组时再创建。这样启动后不会自动连接非默认组里的 SSH，
        // 也不会默认打开用户未选中的标签页组内容。
        let mut seen_group_ids = std::collections::HashSet::new();
        self.tab_group_workspaces = session
            .groups
            .iter()
            .filter(|group| {
                group.id != DEFAULT_TAB_GROUP_ID && seen_group_ids.insert(group.id.clone())
            })
            .map(|group| TabGroupWorkspace {
                id: group.id.clone(),
                workspace: None,
                pending_session: group.workspace.clone(),
                file_tree_editor_states: FileTreeEditorStates::default(),
            })
            .collect();

        // 侧边栏默认已选中 DEFAULT_TAB_GROUP_ID（MacosSidebar::new 中设置），
        // 而 workspace 启动时始终是默认标签页组（见 AppWindow::new 中 workspace 的创建逻辑）。
        // 两者天然对齐，无需用 session.active_group_id 覆盖侧边栏选中项。
        // 此外自定义标签页组的 workspace 会在用户手动点击时才创建（延迟创建），
        // 此时用 session.active_group_id 同步侧边栏会导致高亮与实际内容不一致。
        self.sync_sidebar_tab_groups(cx);
    }

    /// 构造完整窗口会话状态；默认标签页组的状态由调用方提供。
    ///
    /// 关窗路径上 `default_workspace` 正在被 `do_tab_close` 更新，不能再
    /// `read(cx)`；调用方（`Workspace::before_window_remove`）已经在自己
    /// 的 `&mut self` 里算好了这份状态。
    fn session_state_with_default(
        &self,
        default_state: WorkspaceSessionState,
        cx: &mut Context<Self>,
    ) -> AppSessionState {
        let active_group_id = self.active_tab_group_id();
        let mut groups = Vec::with_capacity(self.tab_group_workspaces.len() + 1);

        groups.push(WorkspaceGroupSessionState {
            id: DEFAULT_TAB_GROUP_ID.to_string(),
            label: Some("标签页".to_string()),
            collapsed: false,
            workspace: Some(default_state),
        });

        let sidebar_groups = self.sidebar.read(cx).tab_group_states();
        let mut seen_group_ids = std::collections::HashSet::new();
        groups.extend(sidebar_groups.into_iter().filter_map(|sidebar_group| {
            if !seen_group_ids.insert(sidebar_group.id.clone()) {
                return None;
            }
            let workspace_entry = self
                .tab_group_workspaces
                .iter()
                .find(|group| group.id == sidebar_group.id);
            Some(WorkspaceGroupSessionState {
                id: sidebar_group.id,
                label: Some(sidebar_group.label),
                collapsed: sidebar_group.collapsed,
                workspace: workspace_entry.and_then(|group| {
                    group
                        .workspace
                        .as_ref()
                        .map(|workspace| workspace.read(cx).session_state(cx))
                        .or_else(|| group.pending_session.clone())
                }),
            })
        }));

        AppSessionState {
            version: crate::workspace::session_state::SESSION_STATE_VERSION,
            active_group_id,
            groups,
            // 由调用方（能拿到窗口的地方）填；这里留 None，写盘时会补上。
            window_size: None,
        }
    }

    fn save_session(&mut self, cx: &mut Context<Self>) {
        let default_state = self.default_workspace.read(cx).session_state(cx);
        // 自动保存是**唯一稳定会跑的保存路径**（关窗回调在 SIGTERM / 崩溃
        // 时根本不会触发）。窗口尺寸必须在这里带走，否则它永远存不下来。
        self.pending_window_size = self.default_workspace.read(cx).remembered_window_size();
        self.save_session_with_default(default_state, cx);
    }

    /// 落盘会话；默认标签页组的状态由调用方提供，避免重入读
    /// `default_workspace`（关窗路径正在 `&mut` 更新它）。
    fn save_session_with_default(
        &mut self,
        default_state: WorkspaceSessionState,
        cx: &mut Context<Self>,
    ) {
        let window_size = self.pending_window_size.take();
        // 只有主窗口写盘：多窗口共用 session_state.json，
        // 若各窗口都写，后写者会整体覆盖其他窗口的标签页与 SSH 会话。
        if !self.ensure_session_ownership(cx) {
            log::debug!("跳过会话落盘：本窗口不是主窗口");
            return;
        }
        let mut session = self.session_state_with_default(default_state, cx);
        // 窗口尺寸跟着会话一起存：重开时用它恢复窗口，避免守护进程里的
        // 全屏程序因为窗口变小而重新布局（那是"重启后 TUI 乱掉"的一环）。
        session.window_size = window_size;
        if let Err(error) = self.persistence.save_session(&session) {
            log::warn!("Failed to save session state: {error}");
        }
    }

    /// 主窗口关闭后，由存活的窗口接管落盘职责，
    /// 避免"主窗口一关，剩下的窗口再也无法持久化"。
    fn ensure_session_ownership(&mut self, cx: &mut Context<Self>) -> bool {
        if self.is_main_window {
            return true;
        }
        let entity = cx.entity();
        if WindowManager::take_over_main_window(cx, &entity) {
            log::info!("主窗口已关闭，本窗口接管会话持久化");
            self.is_main_window = true;
        }
        self.is_main_window
    }

    /// 设置初始焦点到工作区的第一个终端
    ///
    /// `pub(crate)`：`window_manager` 在新建窗口后要从外部触发。
    pub(crate) fn setup_initial_focus(&self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        self.workspace.update(cx, |workspace, cx| {
            workspace.set_initial_focus(window, cx);
        });
    }

    fn bind_active_workspace(
        &mut self,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace = workspace.clone();
        self.title_bar.update(cx, |title_bar, cx| {
            title_bar.set_workspace(workspace.clone(), cx);
        });
        self.transfer_bell.update(cx, |bell, cx| {
            bell.bind_workspace(workspace.downgrade(), cx);
        });
        self.ssh_picker.update(cx, |picker, _cx| {
            picker.set_workspace(workspace.clone());
        });
        workspace.update(cx, |workspace, cx| {
            workspace.set_ssh_picker(self.ssh_picker.clone(), cx);
        });
        self.subscribe_workspace_events(workspace.clone(), window, cx);
        workspace.update(cx, |_, cx| {
            cx.emit(WorkspaceEvent::TabBarChanged);
        });
        // 胶囊挂在**当前** workspace 的标签栏上：切换分组后把入口、菜单项与
        // 选中态重新挂到新的那一条，否则胶囊还指着上一组的标签栏。
        //
        // 必须延后执行：切换分组可能由侧边栏标签点击、侧边栏顶部 MacosSelect
        // 下拉或标签栏胶囊菜单的回调触发，回调所在实体仍在 update lease 中。
        // `sync_workspace_chip` 要读 sidebar、写 workspace.tab_bar，同步执行
        // 会撞上 double-lease panic（`cannot read MacosSidebar while it is
        // already being updated`）；完整侧边栏同步由 `TabBarChanged` 的
        // deferred 路径继续负责。
        let app_window = cx.entity().downgrade();
        window.defer(cx, move |_window, cx| {
            app_window
                .update(cx, |this, cx| this.sync_workspace_chip(cx))
                .ok();
        });
        cx.notify();
    }

    fn defer_save_session(&mut self, cx: &mut Context<Self>) {
        // 只在没有待执行任务时排一次，而不是每次事件都重建任务。
        //
        // 终端的标题/目录变化是持续事件；旧实现每次都会替换定时任务，只要
        // 事件间隔小于 300ms，保存就被无限推迟。用户切到远端 Tab 后退出时，
        // 会话文件仍是启动时的旧内容，重启自然回到旧 Tab。这里改成「合并
        // 这一段时间内的变更，首次事件后固定 300ms 落盘」。
        if self.pending_save_task.is_some() {
            return;
        }
        // 首次变更后固定等待 300ms，把这段时间里的连续变更合并成一次写盘。
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(300))
                .await;
            let _ = this.update(cx, |this, cx| {
                // 清理句柄，避免持有 Task
                this.pending_save_task = None;
                this.save_session(cx);
            });
        });
        self.pending_save_task = Some(task);
    }

    /// 同步落盘会话并取消防抖任务。退出/关窗前调用，
    /// 避免防抖窗口内的最后变更丢失。
    pub fn flush_pending_save(&mut self, cx: &mut Context<Self>) {
        let default_state = self.default_workspace.read(cx).session_state(cx);
        // `None` = 本次不更新窗口尺寸（这条路径拿不到窗口，且已有尺寸
        // 不该被覆盖）。传 `Some` 的只有关窗那条路。
        self.flush_pending_save_with_default(default_state, None, cx);
    }

    /// 与 [`Self::flush_pending_save`] 相同，但默认标签页组状态由
    /// `Workspace::before_window_remove` 预先算好，避免在 Workspace
    /// 正在更新时重入 `read(cx)`。
    pub fn flush_pending_save_with_default(
        &mut self,
        default_state: WorkspaceSessionState,
        window_size: Option<(f32, f32)>,
        cx: &mut Context<Self>,
    ) {
        self.pending_save_task.take();
        self.pending_window_size = window_size;
        self.save_session_with_default(default_state, cx);
    }

    /// 消费侧边栏「展开标签页组选择器」的请求（顶部胶囊点出来的）。
    ///
    /// 胶囊在标签栏里，真正的 `MacosSelect` 在侧边栏顶部：两者不在同一棵
    /// 子树，只能经侧边栏的一个一次性标志中转。放在每帧渲染前消费，
    /// 保证侧边栏已经按展开后的状态完成了一次布局，弹窗才落得对位置。
    fn flush_tab_group_select_request(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let requested = self.sidebar.update(cx, |sidebar, _| {
            sidebar.take_tab_group_select_open_request()
        });
        if requested {
            self.tab_group_select.update(cx, |select, cx| {
                select.open(window, cx);
            });
        }
    }

    fn sync_sidebar_tab_groups(&self, cx: &mut Context<Self>) {
        let default_tabs = Self::sidebar_tabs_for_workspace(&self.default_workspace, cx);
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.set_tab_group_tabs(DEFAULT_TAB_GROUP_ID, default_tabs, cx);
        });

        for group in &self.tab_group_workspaces {
            if let Some(workspace) = &group.workspace {
                let tabs = Self::sidebar_tabs_for_workspace(workspace, cx);
                self.sidebar.update(cx, |sidebar, cx| {
                    sidebar.set_tab_group_tabs(group.id.clone(), tabs, cx);
                });
            }
        }

        let default_tab_count = self.default_workspace.read(cx).tab_bar.read(cx).tabs.len();
        let default_label = format!("{}个标签页", default_tab_count);
        let active_group_id = self.active_tab_group_id();
        let (items, tab_selected_label) = {
            let sidebar = self.sidebar.read(cx);
            let items = sidebar.tab_group_select_items(default_label.clone());
            let selected_label = items
                .iter()
                .find(|(id, _)| id == &active_group_id)
                .map(|(_, label)| label.clone())
                .unwrap_or_else(|| default_label.clone().into());
            (items, selected_label)
        };
        // 根据侧边栏当前视图决定下拉的选中态：二级页时高亮对应一级菜单
        let current_view = self.sidebar.read(cx).current_view().clone();
        let selected_label: SharedString = match current_view {
            crate::workspace::sidebar::SidebarView::Host => "Host".into(),
            crate::workspace::sidebar::SidebarView::Keychain => "Keychain".into(),
            crate::workspace::sidebar::SidebarView::Theme => "主题".into(),
            crate::workspace::sidebar::SidebarView::Font => "字体".into(),
            _ => tab_selected_label,
        };
        let mut item_labels: Vec<SharedString> =
            items.into_iter().map(|(_, label)| label).collect();
        let separator_after = item_labels.len().checked_sub(1);
        // 追加一级菜单，带分隔线与标签页组隔开
        item_labels.extend(
            SIDEBAR_QUICK_MENUS
                .iter()
                .map(|(_, label)| SharedString::from(*label)),
        );
        self.tab_group_select.update(cx, |select, cx| {
            select.set_items_with_separator(item_labels, separator_after, cx);
            select.set_selected(selected_label.clone(), cx);
        });

        // 顶部「空间胶囊」只在侧边栏关闭（且退出动画结束）时显示。
        self.sync_workspace_chip(cx);
    }

    /// 只同步终端标签栏上的「x个标签页」胶囊（显隐 / 文案 / 菜单项 / 选中态），
    /// 不碰侧边栏顶部的 MacosSelect。
    ///
    /// 切换标签页组路径上的调用方必须延后到这里执行（见 `bind_active_workspace`）：
    /// 回调所在实体可能仍被 update lease 占着，读取 sidebar 或更新
    /// MacosSelect 都会触发 GPUI 的 double-lease panic。
    fn sync_workspace_chip(&self, cx: &mut Context<Self>) {
        let default_tab_count = self.default_workspace.read(cx).tab_bar.read(cx).tabs.len();
        let default_label = format!("{}个标签页", default_tab_count);
        let active_group_id = self.active_tab_group_id();
        let (chip_items, tab_selected_label) = {
            let sidebar = self.sidebar.read(cx);
            let items = sidebar.tab_group_select_items(default_label.clone());
            let selected_label = items
                .iter()
                .find(|(id, _)| id == &active_group_id)
                .map(|(_, label)| label.clone())
                .unwrap_or_else(|| default_label.clone().into());
            let chip_items = items
                .iter()
                .map(|(id, label)| (SharedString::from(id.clone()), label.clone()))
                .collect();
            (chip_items, selected_label)
        };
        let sidebar_open = self.sidebar.read(cx).is_visible_or_animating_out();
        let chip_label = (!sidebar_open).then_some(tab_selected_label);
        // 点胶囊直接在胶囊下方弹出标签页组菜单，不展开侧边栏。
        let app_window = cx.entity().downgrade();
        let on_chip_select: crate::workspace::tab_bar::WorkspaceChipSelectCallback =
            std::rc::Rc::new(move |group_id, window, cx| {
                if let Some(app_window) = app_window.upgrade() {
                    app_window.update(cx, |this, cx| {
                        this.switch_tab_group_workspace(group_id.as_ref(), window, cx);
                    });
                }
            });
        self.workspace.update(cx, |workspace, cx| {
            workspace.tab_bar.update(cx, |bar, cx| {
                bar.set_workspace_chip(
                    chip_label,
                    chip_items,
                    Some(SharedString::from(active_group_id)),
                    Some(on_chip_select),
                    cx,
                );
            });
        });
    }

    fn sidebar_tabs_for_workspace(
        workspace: &Entity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Vec<SidebarTabItem> {
        let tab_bar = workspace.read(cx).tab_bar.clone();
        tab_bar
            .read(cx)
            .tabs
            .iter()
            .map(|tab| SidebarTabItem {
                label: tab.label.to_string(),
                icon: tab.icon,
                tiles: tab.stacked_tiles(None),
                agent_status: tab.agent_status,
                active: tab_bar
                    .read(cx)
                    .active_tab_id()
                    .map(|active_id| active_id == &tab.id)
                    .unwrap_or(false),
                tab_id: Some(tab.id.to_string()),
            })
            .collect()
    }

    fn create_tab_group_workspace(
        &mut self,
        group_id: String,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = Workspace::new(window, cx);
        self.subscribe_workspace_events(workspace.clone(), window, cx);
        self.tab_group_workspaces.push(TabGroupWorkspace {
            id: group_id.clone(),
            workspace: Some(workspace.clone()),
            pending_session: None,
            file_tree_editor_states: FileTreeEditorStates::default(),
        });
        self.switch_tab_group_workspace(&group_id, window, cx);
    }

    fn switch_tab_group_workspace(
        &mut self,
        group_id: &str,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let from_group_id = self.active_tab_group_id();
        if from_group_id == group_id {
            self.defer_return_to_file_tree(window, cx);
            return;
        }

        // 保存当前组的编辑器状态到对应的文件树
        if let Some(file_tree_key) = self.current_file_tree_key.clone() {
            let file_tree_state = self
                .editor
                .update(cx, |editor, cx| editor.save_to_file_tree_state(cx));

            if from_group_id == DEFAULT_TAB_GROUP_ID {
                self.default_file_tree_editor_states
                    .save(file_tree_key, file_tree_state);
            } else if let Some(group) = self
                .tab_group_workspaces
                .iter_mut()
                .find(|group| group.id == from_group_id)
            {
                group
                    .file_tree_editor_states
                    .save(file_tree_key, file_tree_state);
            }
        }

        // 清空当前文件树标识符
        self.current_file_tree_key = None;
        // 切换标签页组时丢弃侧边栏拖拽基线：下一帧按当前宽度重新建立基线，
        // 避免把跨组的宽度差当成一次拖拽增量分摊给编辑器（编辑器宽度是
        // 全局的，而基线属于上一组的状态）。
        self.last_sidebar_width = 0.0;

        if group_id == DEFAULT_TAB_GROUP_ID {
            self.bind_active_workspace(self.default_workspace.clone(), window, cx);
            self.defer_return_to_file_tree(window, cx);
            self.defer_save_session(cx);
            return;
        }

        let workspace = if let Some(workspace) = self.tab_group_workspace(group_id) {
            workspace
        } else {
            let pending_session = self
                .tab_group_workspaces
                .iter_mut()
                .find(|group| group.id == group_id)
                .and_then(|group| group.pending_session.take());
            let workspace = pending_session
                .as_ref()
                .and_then(|state| Workspace::from_session_state(state, window, cx))
                .unwrap_or_else(|| Workspace::new(window, cx));
            self.subscribe_workspace_events(workspace.clone(), window, cx);
            if let Some(group) = self
                .tab_group_workspaces
                .iter_mut()
                .find(|group| group.id == group_id)
            {
                group.workspace = Some(workspace.clone());
            } else {
                self.tab_group_workspaces.push(TabGroupWorkspace {
                    id: group_id.to_string(),
                    workspace: Some(workspace.clone()),
                    pending_session: None,
                    file_tree_editor_states: FileTreeEditorStates::default(),
                });
            }
            workspace
        };

        self.bind_active_workspace(workspace, window, cx);
        self.defer_return_to_file_tree(window, cx);
        self.defer_save_session(cx);
    }

    /// 延后返回文件树：若当前在二级页（Host/Keychain/主题/字体）则切到文件树，
    /// 并将文件树同步到当前活动终端的目录。
    ///
    /// 必须通过 window.defer 延后执行：切换可能发自 MacosSelect::confirm 的
    /// 更新栈内，同步读取/更新 MacosSidebar 会触发重入 panic。
    /// 已在文件树/菜单页时同步为无操作（同终端提前返回 / 非文件树页跳过）。
    fn defer_return_to_file_tree(&self, window: &mut Window, cx: &mut Context<Self>) {
        let app_window = cx.entity().downgrade();
        window.defer(cx, move |window, cx| {
            if let Some(app_window) = app_window.upgrade() {
                app_window.update(cx, |this, cx| {
                    let is_secondary_view = {
                        let view = this.sidebar.read(cx).current_view();
                        !matches!(
                            view,
                            crate::workspace::sidebar::SidebarView::Menu
                                | crate::workspace::sidebar::SidebarView::FileTree
                        )
                    };
                    if is_secondary_view {
                        this.sidebar.update(cx, |sidebar, _| {
                            sidebar.show_file_tree_page();
                        });
                    }
                    this.sync_file_tree_with_active_tab(window, cx);
                });
            }
        });
    }

    /// 文件树切换时调用：保存旧文件树的编辑器状态，恢复新文件树的编辑器状态
    pub fn on_file_tree_switched(
        &mut self,
        old_key: Option<FileTreeKey>,
        new_key: FileTreeKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 1. 保存旧文件树的编辑器状态
        if let Some(old_key) = old_key {
            let file_tree_state = self
                .editor
                .update(cx, |editor, cx| editor.save_to_file_tree_state(cx));

            let from_group_id = self.active_tab_group_id();
            if from_group_id == DEFAULT_TAB_GROUP_ID {
                self.default_file_tree_editor_states
                    .save(old_key, file_tree_state);
            } else if let Some(group) = self
                .tab_group_workspaces
                .iter_mut()
                .find(|group| group.id == from_group_id)
            {
                group.file_tree_editor_states.save(old_key, file_tree_state);
            }
        }

        // 2. 更新当前文件树标识符
        self.current_file_tree_key = Some(new_key.clone());

        // 3. 从新文件树的存储中恢复之前保存的文件
        let from_group_id = self.active_tab_group_id();
        let file_tree_state = if from_group_id == DEFAULT_TAB_GROUP_ID {
            self.default_file_tree_editor_states.take(&new_key)
        } else {
            self.tab_group_workspaces
                .iter_mut()
                .find(|group| group.id == from_group_id)
                .and_then(|group| group.file_tree_editor_states.take(&new_key))
        };

        // 4. 如果有需要恢复的文件，恢复到编辑器
        if let Some(state) = file_tree_state
            && !state.open_files_info.is_empty()
        {
            // 这里仍在 `AppWindow::update` 内。恢复过程会重建 md 图片上下文，
            // 需要文件树根；必须在进入 editor 更新之前直接读 sidebar 算好，
            // 不能留给 Editor 在恢复途中回头 read AppWindow——那会触发
            // “cannot read AppWindow while it is already being updated”。
            let new_tree = self.sidebar.read(cx).file_tree_view();
            let workspace_root = new_tree.and_then(|tree| {
                let tree = tree.read(cx);
                tree.is_local().then(|| tree.root_path().to_path_buf())
            });
            self.editor.update(cx, |editor, cx| {
                editor.restore_from_file_tree_state_with_workspace_root(
                    state,
                    workspace_root,
                    window,
                    cx,
                );
            });
        }
    }

    /// 如果当前侧边栏处于文件树页面，将文件树同步到当前活动工作区的活动终端目录。
    fn sync_file_tree_with_active_tab(&self, window: &mut Window, cx: &mut Context<Self>) {
        let sidebar = self.sidebar.clone();
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            if *sidebar.read(cx).current_view() != crate::workspace::sidebar::SidebarView::FileTree
            {
                return;
            }
            let active_tab_id = workspace.read(cx).active_tab_id().to_string();
            workspace.update(cx, |ws, cx| {
                ws.handle_sidebar_tab_double_click(&active_tab_id, sidebar, window, cx);
            });
        });
    }

    /// 切换侧边栏显示/隐藏
    fn toggle_sidebar(&mut self, _window: &mut gpui::Window, cx: &mut Context<Self>) {
        let needs_hide_task = self.sidebar.update(cx, |s, _cx| s.toggle());
        // 侧边栏显隐直接决定终端标签栏的空间胶囊该不该出现。
        self.sync_sidebar_tab_groups(cx);
        if needs_hide_task {
            let sidebar = self.sidebar.clone();
            let app_window = cx.entity();
            self._sidebar_hide_task = Some(cx.spawn(async move |_, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(250 + 40))
                    .await;
                sidebar.update(cx, |s, cx| {
                    s.finish_animation();
                    cx.notify();
                });
                app_window.update(cx, |this, cx| {
                    this.sync_sidebar_tab_groups(cx);
                    cx.notify();
                });
            }));
        } else {
            self._sidebar_hide_task = None;
        }
        cx.notify();
    }

    /// 编辑器与主区（终端）共享的可用横向宽度：窗口宽 − 侧边栏占位。
    ///
    /// 编辑器首次打开文件时按它的一半作为默认宽度（与终端区域平分），
    /// 窗口跟随的宽度上限也由它推出。侧边栏隐藏时占位为 0。
    fn main_area_width(&self, window: &gpui::Window, cx: &gpui::App) -> f32 {
        let win_w: f32 = window.viewport_size().width.into();
        let sidebar = self.sidebar.read(cx);
        let sidebar_occ = if sidebar.is_visible() {
            sidebar.width() + 8.0
        } else {
            0.0
        };
        (win_w - sidebar_occ).max(0.0)
    }

    /// 编辑器「窗口跟随」的宽度上限：可用宽度 − 主区最小宽。
    /// `render` 与 `render_main_area` 共用（两处都要下发同一上限）。
    fn editor_follow_limit(&self, window: &gpui::Window, cx: &gpui::App) -> f32 {
        (self.main_area_width(window, cx) - MAIN_AREA_MIN_WIDTH).max(0.0)
    }

    /// 渲染侧边栏切换按钮
    fn render_sidebar_toggle(
        &self,
        window: &gpui::Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        self.sidebar.read(cx).render_toggle_button(
            cx,
            window.is_fullscreen(),
            cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                this.toggle_sidebar(window, cx);
            }),
        )
    }

    /// 渲染新建标签页组按钮
    fn render_new_tab_group_button(
        &self,
        window: &gpui::Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        self.sidebar.read(cx).render_new_tab_group_button(
            cx,
            window.is_fullscreen(),
            cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                let group_id = this.sidebar.update(cx, |sidebar, cx| {
                    let group_id = sidebar.create_tab_group(window, cx);
                    cx.notify();
                    group_id
                });
                this.create_tab_group_workspace(group_id, window, cx);
            }),
        )
    }

    /// 渲染标签页组选择下拉列表（在侧边栏二级页面时显示）。
    fn render_tab_group_select(
        &self,
        window: &gpui::Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        self.sidebar.read(cx).render_tab_group_select(
            cx,
            window.is_fullscreen(),
            self.tab_group_select.clone(),
        )
    }

    /// 渲染右侧主内容区域（TitleBar + Workspace）。
    /// TitleBar 的 padding 补偿动画与侧边栏显隐/编辑器展开收起同步。
    fn render_main_area(
        &mut self,
        window: &gpui::Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_fullscreen = window.is_fullscreen();

        // 全屏切换会改变 closed pad 的目标值；重置 tab 栏 pad 动画纪元，
        // 以便下方的静态分支重新与目标同步。
        let fullscreen_changed = is_fullscreen != self.last_fullscreen;
        self.last_fullscreen = is_fullscreen;
        if fullscreen_changed {
            self.tab_pad_epoch = 0;
        }

        // 从 Sidebar / Editor Entity 读取状态
        let (is_visible, sidebar_epoch, sidebar_w) = {
            let sidebar = self.sidebar.read(cx);
            (
                sidebar.is_visible(),
                sidebar.animation_epoch(),
                sidebar.width(),
            )
        };
        let (editor_is_empty, editor_epoch) = {
            let editor = self.editor.read(cx);
            (
                editor.is_empty() || editor.is_collapsed(),
                editor.open_anim_epoch(),
            )
        };

        // 编辑器的 tab 栏左内边距同步驱动：侧边栏显隐时与侧边栏宽度动画同时长/同缓动，
        // 保证 tab 标签随编辑器整体平滑移动而不是先瞬时弹开再滑回。
        // 打开态与标签栏顶部留白一致（2px），左右边界不再比上下更宽。
        let tab_pad_open = 2.0;
        let tab_pad_closed = if cfg!(target_os = "macos") && !is_fullscreen {
            124.0
        } else if cfg!(target_os = "macos") {
            48.0
        } else {
            50.0
        };
        let tab_pad_target = if editor_is_empty || is_visible {
            tab_pad_open
        } else {
            tab_pad_closed
        };

        // 恢复（切标签页组/文件树）请求：内容被整体替换，`open_anim_epoch` 与
        // `sidebar_epoch` 都不变，下面三条同步路径都不进，残留的旧 epoch 会在
        // 下次渲染带着旧起点重播一次滑动动画（文件 tab 从中间滑到左侧）。
        // 无条件消费，避免请求滞留到之后某帧误触发。
        let pad_snap = self
            .editor
            .update(cx, |editor, _cx| editor.take_tab_bar_pad_snap_request());
        // 本帧是否有真实翻转：分支体会更新 `last_*`，必须在进入分支前判定
        // （否则恢复时的静态对齐会覆盖同帧真实的侧边栏 pad 动画）。
        let editor_flipped = editor_epoch != self.last_editor_epoch;
        let sidebar_flipped = sidebar_epoch != self.last_sidebar_epoch;

        // 标题栏左内边距（交通灯 + 侧边栏开关占位）：编辑器打开或侧边栏
        // 可见时为 0，否则为平台/全屏相关的 closed pad。上下文或快照请求
        // 变化但无正常翻转时瞬时对齐，不让旧动画终点残留。
        let pad_target = self.title_pad.sync(
            editor_flipped,
            sidebar_flipped,
            pad_snap,
            TitlePadContext {
                editor_empty: editor_is_empty,
                sidebar_visible: is_visible,
                fullscreen: is_fullscreen,
            },
            TITLE_BAR_EDITOR_ANIM_MS,
            if is_visible {
                SIDEBAR_ENTER_MS
            } else {
                SIDEBAR_EXIT_MS
            },
        );

        if editor_flipped {
            self.last_editor_epoch = editor_epoch;
            // 编辑器展开/收起时 tab 栏处于裁剪渐显/渐隐中，pad 瞬时应用即可
            if !editor_is_empty {
                self.editor.update(cx, |editor, cx| {
                    editor.set_tab_bar_pad_animation(0, tab_pad_target, tab_pad_target, 0, cx);
                });
            }
        } else if sidebar_flipped {
            self.last_sidebar_epoch = sidebar_epoch;
            // 翻转前侧边栏处于相反可见状态
            let before_visible = !is_visible;
            // tab 栏 pad 与侧边栏动画同步：从翻转前的 pad 滑向目标 pad
            if !editor_is_empty {
                let before = if before_visible {
                    tab_pad_open
                } else {
                    tab_pad_closed
                };
                self.tab_pad_epoch = self.tab_pad_epoch.wrapping_add(1);
                let epoch = self.tab_pad_epoch;
                let ms = if is_visible {
                    SIDEBAR_ENTER_MS
                } else {
                    SIDEBAR_EXIT_MS
                };
                self.editor.update(cx, |editor, cx| {
                    editor.set_tab_bar_pad_animation(epoch, before, tab_pad_target, ms, cx);
                });
            }
            // 侧边栏显隐释放/占用的宽度：编辑器按比例分摊，其余留给主区（终端）。
            // 与侧边栏动画同时长同缓动，避免终端先跳变再被拉回。
            let sidebar_delta = if is_visible { sidebar_w } else { -sidebar_w };
            let ms = if is_visible {
                SIDEBAR_ENTER_MS
            } else {
                SIDEBAR_EXIT_MS
            };
            let limit = self.editor_follow_limit(window, cx);
            self.editor.update(cx, |editor, cx| {
                editor.follow_sidebar_width(sidebar_delta, limit, ms, cx);
            });
        } else if self.tab_pad_epoch == 0 {
            // 无翻转（初始状态/全屏切换等）：保持静态 pad 与目标同步
            if !editor_is_empty {
                self.editor.update(cx, |editor, cx| {
                    editor.set_tab_bar_pad_animation(0, tab_pad_target, tab_pad_target, 0, cx);
                });
            }
        }

        // 恢复后的静态对齐：放在翻转分支之后，避免覆盖同帧真实的侧边栏/开合动画。
        // 仅在「本帧无翻转」时生效（有翻转时 pad 已由上面分支同步到目标）。
        if pad_snap && !editor_is_empty && !editor_flipped && !sidebar_flipped {
            self.editor.update(cx, |editor, cx| {
                editor.set_tab_bar_pad_animation(0, tab_pad_target, tab_pad_target, 0, cx);
            });
        }

        // 侧边栏拖拽：宽度连续变化但不换 epoch（显隐动画只改渲染层，不动
        // `width`），所以这里的增量只可能来自拖拽。与显隐走同一套分摊比例，
        // 但不播动画（拖拽要 1:1 跟手，按当前鼠标位置立即结算）。
        // 0.0 作为「尚未记录」的哨兵（宽度下限 220，不会与真实值冲突）。
        if self.last_sidebar_width > 0.0 && (sidebar_w - self.last_sidebar_width).abs() > 0.5 {
            let delta = sidebar_w - self.last_sidebar_width;
            let limit = self.editor_follow_limit(window, cx);
            self.editor.update(cx, |editor, cx| {
                editor.follow_sidebar_width(delta, limit, 0, cx);
            });
        }
        self.last_sidebar_width = sidebar_w;

        // 编辑器打开时，TitleBar 内部 left_padding 设为 3px，
        // 使终端 TabBar 与编辑器分割线统一保持 3px 间距；
        // 编辑器关闭时恢复平台默认内边距。
        self.title_bar.update(cx, |tb, _| {
            if editor_is_empty {
                tb.reset_left_padding();
            } else {
                tb.set_left_padding(px(6.0));
            }
        });

        // 无动画时直接应用最终 padding，避免启动/恢复时出现无谓的展开动画
        let animated_title_bar: gpui::AnyElement = if !self.title_pad.is_animating() {
            div()
                .child(self.title_bar.clone())
                .pl(px(pad_target))
                .into_any_element()
        } else {
            let (start, end, ms) = (self.title_pad.start, self.title_pad.end, self.title_pad.ms);
            let epoch = self.title_pad.epoch;
            div()
                .child(self.title_bar.clone())
                .with_animation(
                    ("titlebar-pad-anim", epoch),
                    gpui::Animation::new(std::time::Duration::from_millis(ms))
                        .with_easing(gpui::ease_in_out),
                    move |this, delta| this.pl(px(start + (end - start) * delta)),
                )
                .into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .child(animated_title_bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(self.workspace.clone()),
            )
    }

    pub fn show_notification(
        &mut self,
        message: impl Into<SharedString>,
        kind: NotificationKind,
        cx: &mut Context<Self>,
    ) {
        let id = self
            .notification_manager
            .update(cx, |manager, _cx| manager.add(message, kind));
        let entity = self.notification_manager.downgrade();
        cx.spawn(async move |_, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(4)).await;
                let should_dismiss = entity
                    .update(cx, |manager, _cx| manager.should_auto_dismiss(id))
                    .unwrap_or(true);
                if should_dismiss {
                    let _ = entity.update(cx, |manager, cx| {
                        manager.dismiss(id);
                        cx.notify();
                    });
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }
}

impl Render for AppWindow {
    fn render(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.flush_tab_group_select_request(window, cx);

        // 记住窗口尺寸：关窗回调拿不到 `&Window`（那时窗口已在销毁），
        // 所以趁每帧渲染先存进 Workspace 的 `Cell`，关窗时由
        // `before_window_remove` 读走写进会话。
        //
        // 这一步直接关系到"重启后 TUI 布局乱"：尺寸没存，重开就退回
        // 1400×900，守护进程里的 nvim 被迫按新列数重新布局。
        let win_size = window.bounds().size;
        self.default_workspace
            .update(cx, |ws, _cx| ws.remember_window_size(win_size));

        let editor_is_empty = {
            let editor = self.editor.read(cx);
            editor.is_empty() || editor.is_collapsed()
        };

        // 编辑器「窗口跟随」的宽度上限：窗口宽 − 侧边栏占位 − 主区最小宽。
        // 每帧下发，保证窗口缩窄时编辑器让位，不会把主区挤出窗口。
        // 同时下发可用宽度：编辑器首次打开文件时按它的一半作为默认宽度
        //（与终端区域平分）。
        let main_area_width = self.main_area_width(window, cx);
        let editor_limit = (main_area_width - MAIN_AREA_MIN_WIDTH).max(0.0);
        self.editor.update(cx, |editor, _cx| {
            editor.set_window_follow_limit(editor_limit);
            editor.set_available_width(main_area_width);
        });

        if editor_is_empty {
            self.editor.update(cx, |editor, cx| {
                editor.set_paddings(0.0, 0.0, cx);
            });
        } else {
            // 左 padding 不随侧边栏显隐变化：内容区与面板边框的间距需保持一致
            //（侧边栏开关按钮只悬浮在 TabBar 区域，由 tab_pad_target 单独补偿）。
            let content_left = 0.0;
            let content_bottom = 8.0;
            self.editor.update(cx, |editor, cx| {
                editor.set_paddings(content_left, content_bottom, cx);
            });
        }

        let is_menu_view =
            *self.sidebar.read(cx).current_view() == crate::workspace::sidebar::SidebarView::Menu;
        let top_control: gpui::AnyElement = if is_menu_view {
            self.render_new_tab_group_button(window, cx)
                .into_any_element()
        } else {
            self.render_tab_group_select(window, cx).into_any_element()
        };

        let mut root = div()
            .size_full()
            // island：窗口底色比卡片暗一档，卡片四周的留白因此可见。
            .bg(cx.theme().island_frame_background())
            .flex()
            .flex_row()
            .relative()
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &ShowSshPicker, window, cx| {
                this.ssh_picker
                    .update(cx, |picker, cx| picker.toggle(window, cx));
            }))
            .on_action(cx.listener(|_this, _: &NewWindow, _window, cx| {
                WindowManager::open_window(cx, Vec::new());
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, window, cx| {
                this.toggle_sidebar(window, cx);
            }))
            .child(self.sidebar.clone())
            .child(self.editor.clone())
            .child(self.render_main_area(window, cx))
            .child(top_control)
            .child(self.render_sidebar_toggle(window, cx))
            .child(self.ssh_picker.clone());

        // Host Modal 必须在窗口根节点渲染，才能全屏居中，不被侧边栏裁剪。
        if let Some(modal) = self.host_view.update(cx, |hv, cx| hv.build_modal(cx)) {
            root = root.child(modal);
        }

        // Keychain Modal 同样在窗口根节点渲染
        if let Some(modal) = self.keychain_view.update(cx, |kv, cx| kv.build_modal(cx)) {
            root = root.child(modal);
        }

        // 全局通知 Toast（单条：最新一条覆盖旧的）
        if let Some(notification) = self.notification_manager.read(cx).current() {
            let theme = cx.theme().ui;
            let id = notification.id;
            let entity = self.notification_manager.clone();
            let (bg_color, icon_color, icon) = match notification.kind {
                NotificationKind::Error => {
                    (theme.error_background, theme.error, Icon::XmarkCircleFill)
                }
                NotificationKind::Warning => (
                    theme.warning_background,
                    theme.warning,
                    Icon::EllipsisCircleFill,
                ),
                NotificationKind::Success => (
                    theme.success_background,
                    theme.success,
                    Icon::PlusCircleFull,
                ),
                NotificationKind::Info => (theme.notification_background, theme.text, Icon::Bell),
            };

            let entity_hover = self.notification_manager.clone();
            let toast = div()
                .id("global-notification")
                .absolute()
                .top(px(12.0))
                .left(px(12.0))
                .right(px(12.0))
                .flex()
                .justify_center()
                .on_hover(move |hovered, _window, cx| {
                    cx.update_entity(&entity_hover, |manager, _cx| {
                        manager.set_hovered(id, *hovered);
                    });
                })
                .child(
                    div()
                        .px(px(16.0))
                        .py(px(10.0))
                        .rounded(px(10.0))
                        .bg(bg_color)
                        .border_1()
                        .border_color(theme.border)
                        .shadow_lg()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            svg()
                                .size(px(18.0))
                                .text_color(icon_color)
                                .path(icon.path()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .text_color(theme.text)
                                .child(notification.message.clone()),
                        )
                        .child(
                            div()
                                .id("notification-dismiss")
                                .cursor_pointer()
                                .on_click(move |_event, _window, cx| {
                                    cx.update_entity(&entity, |manager, cx| {
                                        manager.dismiss(id);
                                        cx.notify();
                                    });
                                })
                                .child(
                                    svg()
                                        .size(px(16.0))
                                        .text_color(theme.text_muted)
                                        .path(Icon::WindowClose.path()),
                                ),
                        ),
                )
                .into_any_element();
            root = root.child(toast);
        }

        client_side_decorations(root, window, cx)
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn closed_context() -> TitlePadContext {
        TitlePadContext {
            editor_empty: true,
            sidebar_visible: false,
            fullscreen: false,
        }
    }

    fn opened_context() -> TitlePadContext {
        TitlePadContext {
            editor_empty: false,
            ..closed_context()
        }
    }

    #[test]
    fn title_pad_initial_closed_state_is_static() {
        let mut pad = TitlePad::new();
        let target = pad.sync(false, false, false, closed_context(), 120, 300);
        assert_eq!(target, title_bar_closed_pad(false));
        assert!(!pad.is_animating());
    }

    #[test]
    fn title_pad_editor_flip_animates_from_previous_pad() {
        let mut pad = TitlePad::new();
        let closed = title_bar_closed_pad(false);
        pad.sync(false, false, false, closed_context(), 120, 300);
        let target = pad.sync(true, false, false, opened_context(), 120, 300);
        assert_eq!(target, 0.0);
        assert!(pad.is_animating());
        assert_eq!((pad.start, pad.end, pad.ms), (closed, 0.0, 120));
    }

    #[test]
    fn title_pad_sidebar_flip_uses_sidebar_duration() {
        let mut pad = TitlePad::new();
        let closed = title_bar_closed_pad(false);
        pad.sync(false, false, false, closed_context(), 120, 300);
        let visible = TitlePadContext {
            sidebar_visible: true,
            ..closed_context()
        };
        let target = pad.sync(false, true, false, visible, 120, 300);
        assert_eq!(target, 0.0);
        assert!(pad.is_animating());
        assert_eq!((pad.start, pad.end, pad.ms), (closed, 0.0, 300));
    }

    /// 回归：切标签页组/文件树会清空编辑器（save_to_file_tree_state ->
    /// clear）但不 bump open_anim_epoch。若标题栏 padding 仍停在编辑器打开
    /// 时的动画终点 0，编辑器消失后主区铺满窗口，胶囊就会压到交通灯下面。
    #[test]
    fn title_pad_snaps_when_editor_clears_without_epoch_bump() {
        let mut pad = TitlePad::new();
        let closed = title_bar_closed_pad(false);
        pad.sync(false, false, false, closed_context(), 120, 300);
        pad.sync(true, false, false, opened_context(), 120, 300);
        assert!(pad.is_animating());

        // 清空编辑器：上下文回到 closed，但没有 editor_flipped。
        let target = pad.sync(false, false, false, closed_context(), 120, 300);
        assert_eq!(target, closed);
        assert!(!pad.is_animating());
        assert_eq!((pad.start, pad.end), (closed, closed));
    }

    /// 回归：恢复/切回带文件的标签页组时编辑器重新出现，但不 bump 开合
    /// 纪元；标题栏 padding 必须瞬时归零，不能残留 116 的额外缩进。
    #[test]
    fn title_pad_snaps_when_editor_restores_without_epoch_bump() {
        let mut pad = TitlePad::new();
        pad.sync(false, false, false, closed_context(), 120, 300);
        let target = pad.sync(false, false, true, opened_context(), 120, 300);
        assert_eq!(target, 0.0);
        assert!(!pad.is_animating());
        assert_eq!((pad.start, pad.end), (0.0, 0.0));
    }

    #[test]
    fn title_pad_snaps_on_fullscreen_change_without_epoch_bump() {
        let mut pad = TitlePad::new();
        pad.sync(false, false, false, closed_context(), 120, 300);
        let fullscreen = TitlePadContext {
            fullscreen: true,
            ..closed_context()
        };
        let target = pad.sync(false, false, false, fullscreen, 120, 300);
        assert_eq!(target, title_bar_closed_pad(true));
        assert!(!pad.is_animating());
        assert_eq!((pad.start, pad.end), (target, target));
    }
}
