use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    Animation, AnimationExt, App, ClickEvent, Context, CursorStyle, Element, ElementId, Entity,
    GlobalElementId, IntoElement, ParentElement, Pixels, Render, SharedString, Styled,
    Subscription, WeakEntity, Window, actions, div, px, svg,
};

use crate::assets::Icon;
use crate::assets::file_icon_or_default;
use crate::components::input::RopeExt as _;
use crate::components::input::{EditorInput, InputState};
use crate::components::notification::NotificationKind;
use crate::editor::completion;
use crate::editor::encoding::{self, FileEncoding};
use crate::editor::ex_command;
use crate::editor::git_marks::compute_git_diff_summary;
use crate::editor::git_repository::GitRepository;
use crate::editor::goto_line;
use crate::editor::hover;
use crate::editor::image_viewer::{ActualSize, FitToView, ResetZoom, ZoomIn, ZoomOut};
use crate::editor::rename;
use crate::editor::symbols;
use crate::editor::syntax::languages::Language;
use crate::editor::vim::engine::VimActions as _;
use crate::file_manager::filesystem::RemoteFileSystem;
use crate::file_manager::watcher::{FsChangeEvent, FsChangeKind, WatcherContext};
use crate::ssh::SshConnectionConfig;
use crate::theme::ActiveTheme;
use crate::workspace::tab_bar::{DraggedTab, TabBar, TabItem};

const EDITOR_DEFAULT_WIDTH: f32 = 680.0;
const EDITOR_MIN_WIDTH: f32 = 200.0;
/// 首次打开文件时编辑器占「可用宽度」（窗口宽 − 侧边栏占位）的比例：
/// 0.5 即与终端区域平分。只在空 → 非空的开合路径生效。
const EDITOR_OPEN_SPLIT_RATIO: f32 = 0.5;
/// 窗口拉宽/窄时编辑器吃掉的增量比例：0.5 与主区（终端）平分，
/// 1.0 则编辑器独占（终端宽度只随内部分屏变化）。
const EDITOR_WINDOW_FOLLOW_RATIO: f32 = 0.5;

/// 图片解码任务：从本地磁盘或远端 SFTP 读取字节并解码，返回 `(图片, 像素尺寸)`。
/// 用 `Arc` 包装以便在后台执行器与 UI 线程之间共享。
type ImageLoader = Arc<dyn Fn() -> Result<(Arc<gpui::Image>, (u32, u32)), String> + Send + Sync>;

/// 编辑器展开/收起动画时长（与侧边栏展开动画一致，ease_in_out）。
const EDITOR_OPEN_ANIMATION_MS: u64 = 120;
/// Cmd/Ctrl 悬停探测 definition 的防抖时长（毫秒）。
///
/// 只在指针于同一个词上停稳后发一次 `textDocument/definition`；验证通过才
/// 画下划线，避免在注释/字符串等不可跳转位置显示误导性提示。
const GOTO_LINK_PROBE_DELAY_MS: u64 = 80;

actions!(
    editor_panel,
    [
        CloseActiveEditorTab,
        SaveActiveEditorTab,
        GotoLine,
        /// 跳转定义（F12）。
        GotoDefinition,
        /// 跳转声明（ctrl-F12）：C 头文件原型 vs .c 实现。
        GotoDeclaration,
        /// 跳转类型定义（ctrl-shift-F12）：变量 → 它的类型。
        GotoTypeDefinition,
        /// 跳转实现（cmd-F12）：trait → 实现类型。
        GotoImplementation,
        /// 返回上一个跳转位置（ctrl--）。
        NavigateBack,
        /// 查找引用（shift-F12）。
        FindReferences,
        /// 重命名符号（F2）。
        RenameSymbol,
        /// 格式化文档（alt-shift-f）。
        FormatDocument,
        /// 手动触发补全（ctrl-space）。
        TriggerCompletion,
        /// 切换 Vim 模式（状态栏徽章 / 快捷键）。
        ToggleVim,
        /// 打开 Vim `:` 命令行。
        ExCommandLine,
        /// `:` 命令行：提交。
        ExSubmit,
        /// `:` 命令行：取消。
        ExCancel,
        /// `:` 命令行：Tab 补全。
        ExComplete,
        /// `:` 命令行：上一条历史。
        ExHistoryPrev,
        /// `:` 命令行：下一条历史。
        ExHistoryNext,
        /// 补全菜单：上下移动 / 首尾 / 确认 / 取消。
        CompletionNext,
        CompletionPrev,
        CompletionFirst,
        CompletionLast,
        CompletionConfirm,
        CompletionCancel,
        /// 文档符号大纲（cmd-shift-o）。
        DocumentSymbols,
        /// 显示问题标签页（cmd-shift-m）。
        ShowProblems,
        /// 打开 Code Action 选择菜单（快速修复，cmd-.）。
        CodeAction,
        /// 切换 hover 浮层的键盘接管（vim normal 下的 `K`）。
        ///
        /// 第一次按：用**光标位置**请求 hover 并显示。
        /// 第二次按：把焦点移进浮层，此后 `hjkl` / 方向键滚动内容，
        /// 鼠标移动与编辑器失焦都不再收起它。
        ///
        /// 对照 Zed：它的 `K` 绑到 `editor::Hover`，而 `show_keyboard_hover`
        /// （`hover_popover.rs:98`）在已有键盘触发的浮层时会重新显示它，
        /// 配合 `InfoPopover::focused()` 达成同样的「第二次进入」语义。
        Hover
    ]
);
actions!(
    editor_tab_context_menu,
    [
        CloseTab,
        CloseOtherTabs,
        CloseRightTabs,
        CloseLeftTabs,
        CloseAllTabs,
    ]
);

pub fn init(cx: &mut App) {
    // 语言服务器控制菜单的 Escape 关闭。
    crate::editor::lsp_menu::init(cx);
    // hover 浮层的键盘接管（`K` 第二次按下）靠全局按键拦截器实现 ——
    // 卡片是 `defer_draw` 出来的，进不了 dispatch 树，`window.focus` 无效。
    // 详情见 `hover::init_keystroke_interceptor`。
    crate::editor::hover::init_keystroke_interceptor(cx);
    // 实时 markdown 与只读预览共用复制/全选语义，仅上下文不同。
    crate::keymap::bind(
        cx,
        [
            // 复制/全选：`secondary-` 覆盖 macOS 的 ⌘ 与其他平台的 Ctrl，
            // 一行即可；原先 cmd/ctrl 各绑一次，在 Windows/Linux 上
            // cmd 那行会变成 Super 键，等于多注册了一个用不到的绑定。
            crate::keymap::binding(
                "secondary-c",
                crate::editor::markdown::Copy,
                Some("LiveMarkdown"),
                cx,
            ),
            crate::keymap::binding(
                "secondary-a",
                crate::editor::markdown::SelectAll,
                Some("LiveMarkdown"),
                cx,
            ),
        ],
    );
    crate::keymap::bind(
        cx,
        [
            // 编辑器面板内：`secondary-` = macOS ⌘ / 其他平台 Ctrl。
            // 原先 `CloseActiveEditorTab` 只在 macOS 绑了 cmd-w，
            // Linux/Windows 上根本没有关闭编辑器标签的键。
            crate::keymap::binding("secondary-w", CloseActiveEditorTab, Some("EditorPanel"), cx),
            crate::keymap::binding("secondary-s", SaveActiveEditorTab, Some("EditorPanel"), cx),
            // 跳转到行：ctrl-g 全平台；macOS 额外保留 ⌘L
            crate::keymap::binding("ctrl-g", GotoLine, Some("EditorPanel"), cx),
            #[cfg(target_os = "macos")]
            crate::keymap::binding("secondary-l", GotoLine, Some("EditorPanel"), cx),
            // 图片查看器
            crate::keymap::binding("secondary-+", ZoomIn, Some("ImageViewer"), cx),
            crate::keymap::binding("secondary-=", ZoomIn, Some("ImageViewer"), cx),
            crate::keymap::binding("secondary--", ZoomOut, Some("ImageViewer"), cx),
            crate::keymap::binding("secondary-0", ActualSize, Some("ImageViewer"), cx),
            crate::keymap::binding("secondary-9", FitToView, Some("ImageViewer"), cx),
            crate::keymap::binding("secondary-1", ResetZoom, Some("ImageViewer"), cx),
            // LSP：跳转定义 / 查找引用 / 重命名 / 格式化，全平台同键。
            crate::keymap::binding("f12", GotoDefinition, Some("EditorPanel"), cx),
            crate::keymap::binding("ctrl-f12", GotoDeclaration, Some("EditorPanel"), cx),
            crate::keymap::binding(
                "ctrl-shift-f12",
                GotoTypeDefinition,
                Some("EditorPanel"),
                cx,
            ),
            crate::keymap::binding("secondary-f12", GotoImplementation, Some("EditorPanel"), cx),
            // 跳转返回：与 VSCode/Zed 一致用 ctrl--（macOS 上也常见 cmd--）。
            crate::keymap::binding("ctrl--", NavigateBack, Some("EditorPanel"), cx),
            crate::keymap::binding("shift-f12", FindReferences, Some("EditorPanel"), cx),
            crate::keymap::binding("f2", RenameSymbol, Some("EditorPanel"), cx),
            crate::keymap::binding("alt-shift-f", FormatDocument, Some("EditorPanel"), cx),
            crate::keymap::binding(
                "secondary-shift-o",
                DocumentSymbols,
                Some("EditorPanel"),
                cx,
            ),
            crate::keymap::binding("secondary-shift-m", ShowProblems, Some("EditorPanel"), cx),
            crate::keymap::binding("secondary-.", CodeAction, Some("EditorPanel"), cx),
            // 键盘触发 hover 的**非 vim** 快捷键：`alt-h`。
            //
            // vim 用户仍用 `K`（`assets/keymaps/vim.json` 的
            // `vim_mode == normal` 段）。原先这里绑的是裸 `K`，而 `EditorPanel`
            // 覆盖整个编辑区 —— gpui 在 macOS 上 `prefer_character_input` 恒为
            // false，绑定命中就 `stop_propagation`，于是非 vim 与 vim Insert
            // 下每打一个大写 K 都会被吃掉、还顺带弹一次 hover。
            //
            // **刻意不用 `secondary-k secondary-i`**（Zed 原键）：本仓
            // `bin/deepterm.rs` 把 `secondary-k` 全局绑给了 SSH 选择器
            // （无上下文）。gpui 的 `dispatch_key` 在「还有更长序列在等第二键」
            // 时会把输入挂起 1 秒（`PENDING_INPUT_TIMEOUT`），于是 SSH 选择器
            // 会被一并拖慢一秒。`alt-h` 不与任何现有绑定共享前缀。
            crate::keymap::binding("alt-h", Hover, Some("EditorPanel"), cx),
            // 补全触发/导航键在 `assets/keymaps/completion.json`：
            // - 全部无条件绑在 `Input` 上，先于普通编辑键；
            // - handler 在菜单不可见时 `cx.propagate()`，普通 Enter/Tab/
            //   方向键/escape 照常执行；菜单可见时才消费。
            //
            // **不能**绑在 `EditorPanel`：`Input` 上已有 enter/escape/up/down，
            // 同深度下更深（Input）的绑定先派发并消费事件，补全动作永远收不到。
        ],
    );
}

/// 路径前缀替换：`from` 自身 → `to`，`from` 的后代 → `to` 下的同层级路径。
/// 与文件树 `rekey_path` 同语义，供已打开标签跟随目录重命名。
fn rekey_open_path(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    if path == from {
        return Some(to.to_path_buf());
    }
    path.strip_prefix(from).ok().map(|rest| to.join(rest))
}

/// `path` 是否等于 `ancestor` 或位于其下。
fn path_is_under(path: &Path, ancestor: &Path) -> bool {
    path == ancestor || path.starts_with(ancestor)
}

/// 一个标签当前展示的内容形态。互斥选项收进 enum，避免
/// `markdown/live/image/diff` 同时为 Some 的非法状态。
enum TabContent {
    /// 普通文本编辑器（`editor_state`）。
    Code,
    /// md 实时编辑器：渲染 + 就地编辑，已经涵盖只读预览的全部能力
    /// （旧的只读预览 tab 已删除，见 `default_live_mode`）。
    Live(Entity<crate::editor::markdown_live::LiveMarkdownView>),
    Image(Entity<crate::editor::image_viewer::ImageViewer>),
    Diff {
        view: Entity<crate::editor::diff::DiffView>,
        /// diff 所属仓库；会话恢复时可能暂时缺失，由 DiffView 自行重载。
        repo: Option<crate::editor::git_repository::GitRepository>,
    },
    /// LSP 报文日志标签页（View Logs）：只读输出，占满内容区。
    LspLog(Entity<crate::editor::lsp_log_view::LspLogView>),
    /// 诊断/问题标签页（Problems）：聚合当前打开标签的诊断。
    Problems(Entity<crate::editor::problems::ProblemsView>),
}

impl TabContent {
    fn live(&self) -> Option<&Entity<crate::editor::markdown_live::LiveMarkdownView>> {
        match self {
            Self::Live(live) => Some(live),
            _ => None,
        }
    }

    fn image(&self) -> Option<&Entity<crate::editor::image_viewer::ImageViewer>> {
        match self {
            Self::Image(image) => Some(image),
            _ => None,
        }
    }

    fn diff(&self) -> Option<&Entity<crate::editor::diff::DiffView>> {
        match self {
            Self::Diff { view, .. } => Some(view),
            _ => None,
        }
    }

    fn diff_repo(&self) -> Option<&crate::editor::git_repository::GitRepository> {
        match self {
            Self::Diff { repo, .. } => repo.as_ref(),
            _ => None,
        }
    }

    fn log(&self) -> Option<&Entity<crate::editor::lsp_log_view::LspLogView>> {
        match self {
            Self::LspLog(view) => Some(view),
            _ => None,
        }
    }

    fn problems(&self) -> Option<&Entity<crate::editor::problems::ProblemsView>> {
        match self {
            Self::Problems(view) => Some(view),
            _ => None,
        }
    }
}

struct EditorFile {
    id: SharedString,
    path: String,
    label: String,
    ssh_config: Option<SshConnectionConfig>,
    editor_state: Entity<InputState>,
    original_content: String,
    /// 文件的磁盘编码（加载时检测，保存时按此编码写回）。
    encoding: FileEncoding,
    /// 文件无写权限：编辑器置为只读，避免保存时才报错。
    read_only: bool,
    pending_reload: bool,
    /// 外部变更与本地未保存修改冲突时，确认弹窗已打开。
    reload_prompt_pending: bool,
    is_loading: bool,
    /// 正在保存中：防止并发保存（与 DiffView 相同的防护）。
    saving: bool,
    /// 关闭确认弹窗已打开：防止重复弹窗。
    close_prompt_pending: bool,
    /// 远端文件保存时的冲突确认弹窗已打开：防止重复弹窗。
    save_conflict_pending: bool,
    /// 远端文件最近一次加载/保存时的 metadata 快照，用于保存前检测外部修改。
    remote_stamp: Option<crate::ssh::sftp_fs::RemoteFileStamp>,
    /// 上一次脏检查时的 InputState::text_version（O(1) 闸门，避免每次光标移动全量比较）。
    last_checked_text_version: u64,
    /// 当前标签页是否显示未保存标记。
    dirty: bool,
    /// 当前标签的展示内容；与 `editor_state`（影子/文本编辑器）配合。
    content: TabContent,
    /// LSP 会话。本地文件由本地子进程服务；远程文件由**那台主机上**的进程
    /// 服务（见 `LspSession::ssh_config`）——远端路径在远端服务器看来就是
    /// 它自己的绝对路径，语义成立。
    ///
    /// `None` 也可能是「该语言没有服务器」或「默认关闭且还没手动起」——
    /// 失败一律降级为普通编辑器。
    lsp: Option<crate::editor::lsp::session::LspSession>,
}

impl EditorFile {
    fn live(&self) -> Option<&Entity<crate::editor::markdown_live::LiveMarkdownView>> {
        self.content.live()
    }

    fn image(&self) -> Option<&Entity<crate::editor::image_viewer::ImageViewer>> {
        self.content.image()
    }

    fn diff(&self) -> Option<&Entity<crate::editor::diff::DiffView>> {
        self.content.diff()
    }

    fn diff_repo(&self) -> Option<&crate::editor::git_repository::GitRepository> {
        self.content.diff_repo()
    }

    fn log(&self) -> Option<&Entity<crate::editor::lsp_log_view::LspLogView>> {
        self.content.log()
    }

    fn problems(&self) -> Option<&Entity<crate::editor::problems::ProblemsView>> {
        self.content.problems()
    }

    /// 这个标签是否承载可诊断的文件内容（日志/问题/图片/diff 不是）。
    fn supports_diagnostics(&self) -> bool {
        self.diff().is_none()
            && self.image().is_none()
            && self.log().is_none()
            && self.problems().is_none()
    }

    /// 这个标签的语言是否匹配某个服务器 key。
    ///
    /// 会话是权威来源（它记录了接入时用的 `language_id`，不会随用户在标签里
    /// 临时改语言而变）；没有会话时退回编辑器当前的语言。
    fn lsp_language_matches(&self, language: &str, cx: &App) -> bool {
        match self.lsp.as_ref() {
            Some(session) => session.language_id() == language,
            None => self.editor_state.read(cx).language().as_deref() == Some(language),
        }
    }
}

/// 编辑器打开文件的简化信息，用于标签页组切换时保存
#[derive(Clone)]
pub struct EditorOpenFileInfo {
    pub id: SharedString,
    pub path: String,
    pub label: String,
    pub ssh_config: Option<SshConnectionConfig>,
    pub is_loading: bool,
    /// 磁盘上的内容基线（最后一次加载/保存后的内容），用于跨文件树切换后恢复未保存状态。
    /// 加载中的文件为 None。
    pub original_content: Option<String>,
    /// 磁盘编码（跨标签页组保留，避免重新检测）。
    pub encoding: FileEncoding,
    /// 只读文件标记。
    pub read_only: bool,
    /// 有未保存修改：文件树状态淘汰时据此跳过（淘汰会丢全文与撤销历史，
    /// 脏文件必须留下等用户处理）。加载中的文件为 false。
    pub dirty: bool,
    /// diff tab 的仓库快照（仅 `diff-` tab 为 Some）：恢复时后台重载 diff，
    /// 而不是走纯文本 `restore_file_from_cache`（否则页面空白）。
    pub diff_repo: Option<crate::editor::git_repository::GitRepository>,
}

/// 一次 Cmd/Ctrl 跳转链接探测的缓存键。
///
/// 指针在同一词内移动时键不变，不会重复请求 LSP；切词/切标签/文本变化/
/// URI 变化都会生成新键，旧请求由代号比对丢弃。
#[derive(Clone, Debug, PartialEq, Eq)]
struct GotoLinkProbeKey {
    editor_id: gpui::EntityId,
    uri: lsp_types::Url,
    range: std::ops::Range<usize>,
    offset: usize,
    text_version: u64,
}

#[derive(Clone, Debug)]
struct GotoLinkProbeState {
    key: GotoLinkProbeKey,
    /// `true` = LSP 已返回可跳转目标；`false` = 正在等待或已确认不可跳转。
    verified: bool,
}

/// `open_local_file_inner` / `open_remote_file_inner` 的附加选项。
///
/// 只剩「静默」一个维度：展示形态不再由调用方指定——`.md` 一律走实时
/// 编辑器（只读预览已删除），图片走图像查看器，其余走代码编辑器。
#[derive(Clone, Copy)]
struct OpenOptions {
    silent: bool,
}

/// 打开一个已加载文件的完整请求；把 `open_file_with_content` 的 13 个
/// 位置参数收成一个具名结构，避免布尔参数含义在调用点丢失。
struct OpenFileRequest {
    tab_id: String,
    path_str: String,
    content: String,
    path: PathBuf,
    ssh_config: Option<SshConnectionConfig>,
    encoding: FileEncoding,
    read_only: bool,
    is_loading: bool,
    live_mode: bool,
}

pub(crate) use crate::editor::file_io::{
    LoadedText, MAX_EDITOR_FILE_BYTES, MAX_EDITOR_FILE_MB, content_matches_baseline,
    load_local_text, load_remote_text, rope_uses_crlf,
};

/// 比较读取必须有硬上限：metadata 只负责提前拒绝，take 负责防止文件随后增长。
fn load_comparison_text(
    path: &Path,
    ssh_config: Option<&SshConnectionConfig>,
) -> Result<String, String> {
    const MAX_COMPARE_BYTES: usize = MAX_EDITOR_FILE_BYTES;
    const READ_LIMIT: u64 = MAX_COMPARE_BYTES as u64 + 1;
    let too_large = || format!("文件超过 20 MiB: {}", path.display());

    if let Some(config) = ssh_config {
        if let Ok(meta) = crate::ssh::sftp_fs::metadata(config, &path.to_string_lossy())
            && meta.size > MAX_COMPARE_BYTES as u64
        {
            return Err(too_large());
        }
    } else if let Ok(meta) = std::fs::metadata(path)
        && meta.len() > MAX_COMPARE_BYTES as u64
    {
        return Err(too_large());
    }

    let bytes = if let Some(config) = ssh_config {
        crate::ssh::sftp_fs::read_preview_bytes(
            config,
            &path.to_string_lossy(),
            MAX_COMPARE_BYTES + 1,
        )
        .map_err(|error| error.to_string())?
        // 远程 open 不存在会返回 Err；None 在这里表示已成功读取空文件。
        .unwrap_or_default()
    } else {
        use std::io::Read as _;
        let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
        let mut bytes = Vec::new();
        file.take(READ_LIMIT)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        bytes
    };
    if bytes.len() > MAX_COMPARE_BYTES {
        return Err(too_large());
    }
    if crate::ssh::sftp_fs::is_binary_bytes(&bytes) {
        return Err(format!("二进制文件不支持比较: {}", path.display()));
    }
    Ok(encoding::decode_bytes(&bytes).text)
}

/// 文件树标识符，用于区分不同的文件树（终端会话）
#[derive(Hash, Eq, PartialEq, Clone, Debug)]
pub struct FileTreeKey(String);

impl FileTreeKey {
    pub fn new(
        path: Option<PathBuf>,
        is_local: bool,
        ssh_config: Option<SshConnectionConfig>,
    ) -> Self {
        let key = match (path, is_local, ssh_config) {
            (Some(path), true, _) => format!("local:{}", path.display()),
            (Some(path), false, Some(config)) => {
                format!(
                    "remote:{}@{}:{}{}",
                    config.username,
                    config.host,
                    config.port,
                    path.display()
                )
            }
            (None, true, _) => "local:".to_string(),
            (None, false, Some(config)) => {
                format!("remote:{}@{}:{}", config.username, config.host, config.port)
            }
            _ => "unknown".to_string(),
        };
        Self(key)
    }
}

/// 按 tab id 索引的 LSP 会话表：切标签页组/文件树时随编辑器状态换手。
type LspSessionMap = HashMap<SharedString, crate::editor::lsp::session::LspSession>;

/// 每个文件树的编辑器状态
pub struct FileTreeEditorState {
    pub open_files_info: Vec<EditorOpenFileInfo>,
    pub cached_editor_states: HashMap<SharedString, Entity<InputState>>,
    /// diff tab 的视图缓存：切组时整实体保留，未保存的右侧编辑、滚动、折叠状态不丢。
    pub cached_diff_views: HashMap<SharedString, Entity<crate::editor::diff::DiffView>>,
    /// 各标签的 LSP 会话：切组时随 `InputState` 一起换手。
    ///
    /// 不能留在 `EditorFile` 里。`save_to_file_tree_state` 会 `clear()` 整个
    /// 编辑器，会话的 `Drop` 于是发出 `didClose`；而恢复路径原本只重建文本与
    /// tab，从不重建会话——服务器进程仍活在 `LspManager` 里，编辑器手上却
    /// 没有 client，hover / 跳转 / 补全全部静默失效。把会话搬进状态表，
    /// 切回来原样放回 `EditorFile`，文档在服务器侧一直开着，无需重连。
    ///
    /// 有界性：随 `FileTreeEditorStates`（`lib.rs`）的 8 条上限一起淘汰；
    /// 淘汰即 drop 会话 → 正常补发 `didClose`。
    pub cached_lsp_sessions: LspSessionMap,
    pub active_file_id: Option<SharedString>,
}

impl FileTreeEditorState {
    /// 是否含未保存修改（决定文件树状态能否被淘汰）。
    ///
    /// 淘汰会丢掉 `cached_editor_states` 里的 InputState 实体——那是该树下
    /// 所有打开文件的全文与撤销历史的唯一持有者，切回时只能重新从磁盘读。
    /// 因此脏条目必须留下，宁可让有界表暂时超限。
    pub fn has_unsaved_edits(&self) -> bool {
        self.open_files_info.iter().any(|info| info.dirty)
    }
}

/// 恢复编辑器时按 tab id 索引的三类缓存。
///
/// 三张表必须一起传：`InputState` 是文本的唯一持有者，LSP 会话与它必须落在
/// 同一个 tab id 上。分开传参时恢复路径只认识前两张，会话就被落下了
/// ——`lsp: None` 那个历史 bug 正是这么来的。
struct RestoreBuffers<'a> {
    states: &'a HashMap<SharedString, Entity<InputState>>,
    diffs: &'a HashMap<SharedString, Entity<crate::editor::diff::DiffView>>,
    lsp_sessions: &'a mut LspSessionMap,
}

pub struct Editor {
    tab_bar: Entity<TabBar>,
    open_files: Vec<EditorFile>,
    active_file_id: Option<SharedString>,
    /// 文件树单击打开的临时预览标签；普通打开/编辑会将其固定。
    preview_file_id: Option<SharedString>,
    width: f32,
    /// 用户通过面板右上角 `-` 按钮收起编辑器；文件与标签保留，重新打开/切换
    /// 文件时自动展开。收起期间目标宽度为 0，主区占满剩余空间。
    collapsed: bool,
    resize_drag_x: Option<Pixels>,
    /// 上帧窗口宽：`render` 用它算窗口增量并按比例跟随（`width` 保持
    /// 固定 px，拖拽/最小宽度语义不变）。0 表示尚未记录（首帧只记不跟）。
    last_window_width: f32,
    /// 窗口跟随的宽度上限：由 AppWindow 每帧下发（窗口宽 − 侧边栏占位 −
    /// 主区最小宽）。`f32::INFINITY` 表示未下发（如单测），不设上限。
    window_follow_limit: f32,
    /// 「可用宽度」：窗口宽 − 侧边栏占位，由 AppWindow 每帧下发。
    /// 首次打开文件时按它的一半确定默认宽度（与终端区域平分）。
    /// 0.0 表示尚未下发（如单测），此时沿用 [`EDITOR_DEFAULT_WIDTH`]。
    available_width: f32,
    app_window: Option<WeakEntity<crate::AppWindow>>,
    /// 侧边栏弱引用：`sidebar_workspace_root` 直接读侧边栏文件树，
    /// 不再绕道 `app_window.read(cx).sidebar`，避免在 `AppWindow::update`
    /// 期间触发 GPUI double-lease panic。
    sidebar: Option<WeakEntity<crate::workspace::sidebar::MacosSidebar>>,
    /// 主窗口句柄：fs 事件回调中没有 Window，弹窗时用它取回窗口。
    window_handle: Option<gpui::AnyWindowHandle>,
    tab_bar_pad_epoch: u32,
    tab_bar_pad_start: f32,
    tab_bar_pad_end: f32,
    tab_bar_pad_duration_ms: u64,
    /// 编辑器「空 ↔ 非空」翻转纪元：每次转变 +1。AppWindow 用它同步标题栏
    /// padding / tab 栏内边距动画，因此**不能**被侧边栏跟随（面板宽度动画）污染。
    open_anim_epoch: u32,
    /// 面板宽度动画纪元：开合与侧边栏跟随共用，作为 with_animation 的 key。
    panel_anim_epoch: u32,
    /// 面板宽度动画起始宽度
    panel_anim_start: f32,
    /// 面板宽度动画目标宽度
    panel_anim_end: f32,
    /// 面板宽度动画时长（开合 120ms；侧边栏跟随与侧边栏动画等长）
    panel_anim_ms: u64,
    /// 恢复文件树/会话状态期间为 true：禁止播放展开动画（避免切换标签页组/文件树时闪动）
    suppress_open_animation: bool,
    /// 恢复文件树状态期间的工作区根覆盖值。
    ///
    /// 恢复通常由 `AppWindow::update` 发起（见 `on_file_tree_switched`），
    /// 此时 AppWindow 正被租借；编辑器若再从 `app_window.read(cx)` 取文件树，
    /// 会触发 gpui 的 double-lease panic。外层 `Some` 表示「正在恢复」，
    /// 内层是恢复后的工作区根（远端树没有本机路径，就是 `None`）。
    restore_workspace_root: Option<Option<std::path::PathBuf>>,
    /// 恢复（切标签页组/文件树）后请求 AppWindow 静态对齐 tab 栏 pad。
    ///
    /// 恢复期间编辑器内容被整体替换，pad 的目标值（随「编辑器空满 × 侧边栏
    /// 显隐」变化）无人同步；残留的旧 epoch 会在下次渲染时带着旧起点重播一次
    /// 滑动动画。AppWindow 消费此标志后按当前目标静态应用。
    tab_bar_pad_snap_request: bool,
    content_left_padding: f32,
    content_bottom_padding: f32,
    watcher_subscription: Option<Subscription>,
    remote_watcher_subscription: Option<Subscription>,
    /// Subscriptions to each open editor's InputState so that state changes
    /// (hover popup, completion menu, search matches, cursor, …) re-render
    /// the Editor — the popups are rendered by EditorInput, not by the input
    /// element itself, so without this the UI never updates.
    /// key = tab_id, value = subscription; removed when tab closes to avoid leak.
    editor_state_subscriptions: HashMap<SharedString, Subscription>,
    /// tab_id -> in-flight load generation (supersedes stale tasks after tab-group swap).
    loading_gens: HashMap<String, u64>,
    /// live tab 的影子 `InputState` 待同步集合：live 编辑器不再每次击键
    /// 都把全文写进影子 `InputState`（那是 `Rope` 重建 + 整篇软换行，纯浪费
    /// —— live tab 根本不渲染它，只有保存/切标签页组/关闭确认才读）。
    /// 击键只登记版本号并起一个防抖任务，真正同步时取最终文本。
    pending_live_sync: HashMap<SharedString, u64>,
    /// tab_id -> pending `Cmd+Click` line/col jump (applied after async load).
    pending_jumps: HashMap<String, (u32, Option<u32>)>,
    /// tab_id -> pending markdown heading anchor jump (applied after async load).
    pending_anchors: HashMap<String, String>,
    /// tab_id -> pending LSP jump (applied after async load).
    ///
    /// LSP 的 `Position.character` 是 UTF-16 code unit，而 `jump_to_line_col`
    /// 的列按 Unicode `char` 计数。若把 LSP 列直接塞进 `pending_jumps`，
    /// 目标行里有 emoji 等非 BMP 字符时光标会左偏。这里保留原始 Position，
    /// 等文件内容加载完成后再按 UTF-16 精确换算字节 offset。
    pending_lsp_jumps: HashMap<String, lsp_types::Position>,
    /// 跳转到行面板（cmd-l / ctrl-g 切换）。
    goto_line_panel: Option<Entity<goto_line::GotoLinePanel>>,
    /// Vim `:` 命令行面板。
    ex_command_panel: Option<Entity<ex_command::ExCommandPanel>>,
    /// 语言选择弹出菜单（状态栏语言 chip 点击时创建）。
    language_menu: Option<Entity<crate::components::menu::PopupMenu>>,
    _language_menu_subscription: Option<Subscription>,
    language_menu_position: gpui::Point<Pixels>,
    /// 语言服务器控制菜单（状态栏 LSP chip 点击时创建）。
    ///
    /// 只服务**当前文件的那一个服务器**：chip 本身就是「这个文件的服务器」，
    /// 用户点它想知道的是「它怎么了、能不能重启」。对照 Zed 的
    /// `crates/language_tools/src/lsp_button.rs`——它在同一位置列出全部服务器，
    /// 那是 workspace 级状态栏的取舍，这里不需要。
    lsp_menu: Option<Entity<crate::editor::lsp_menu::LspMenu>>,
    _lsp_menu_subscription: Option<Subscription>,
    lsp_menu_position: gpui::Point<Pixels>,
    /// LSP Code Action 选择菜单（cmd-.）。
    code_action_menu: Option<Entity<crate::components::menu::PopupMenu>>,
    _code_action_menu_subscription: Option<Subscription>,
    code_action_menu_position: Option<gpui::Point<Pixels>>,
    /// 菜单关闭后下一帧把键盘焦点还给当前文本编辑器。
    ///
    /// DismissEvent 回调拿不到 `Window`；与其在回调里 spawn 一个窗口任务，
    /// 不如像 markdown 语言菜单那样留一个标志，由下一帧 `render` 归还焦点。
    code_action_restore_focus: bool,
    /// 问题标签页快照指纹（`None` = 下次刷新必须重建）。
    problems_stamp: Option<u64>,
    /// Cmd/Ctrl 悬停跳转链接的当前探测状态（见 [`GotoLinkProbeKey`]）。
    goto_link_probe: Option<GotoLinkProbeState>,
    /// 跳转链接探测代号：改写它即可作废旧后台响应。
    goto_link_probe_generation: u64,
    /// 跳转链接防抖/请求任务句柄（替换即 detach，由代号保证结果不写回）。
    goto_link_probe_task: Option<gpui::Task<()>>,
    /// LSP 悬浮提示浮层状态。
    hover: hover::HoverState,
    /// LSP 补全菜单状态。
    completion: completion::CompletionState,
    /// LSP 重命名输入面板（F2）。
    rename_panel: Option<Entity<rename::RenamePanel>>,
    /// LSP 文档符号面板（cmd-shift-o）。
    symbols_panel: Option<Entity<symbols::SymbolsPanel>>,
    /// 跳转历史栈：每次跳转前压入「从哪来」，`NavigateBack` 弹栈回去。
    ///
    /// 对照 Zed：它在 workspace pane 上维护 `ItemNavHistory`。这里放在
    /// Editor 上，粒度是「编辑器内的位置」——足够覆盖「跳到定义后返回」，
    /// 不必引入 workspace 层的历史模型。
    nav_history: Vec<NavLocation>,
    /// 上次请求文档高亮时的光标位置（避免重复请求）。
    last_highlight_cursor: Option<usize>,
    /// 上次请求 Inlay Hint 的 `(uri, 文本版本, 刷新代际, 可见区间)`。
    ///
    /// 不能只记可见区间：切标签后区间可能恰好相同，打字后区间也通常不变，
    /// 只比区间会让 hint 一直挂着旧位置或干脆不再刷新。
    last_inlay_request: Option<(lsp_types::Url, u64, u64, lsp_types::Range)>,
    /// 上次请求签名帮助时的光标位置（避免重复请求）。
    last_signature_cursor: Option<usize>,
    /// 当前 hover 浮层里显示的是不是签名帮助。
    ///
    /// 签名帮助复用 hover 浮层，所以不能再用「浮层存在」判断是否该请求：
    /// 那个判断会把签名帮助自己挡住，光标在参数间移动时永远不刷新。
    signature_help_active: bool,
    /// 签名帮助写进浮层时的锚点，用来识别浮层是否已经被普通 hover 换掉。
    signature_hover_anchor: Option<usize>,
    /// 签名帮助请求代号：快速移动光标时只允许最新响应落地。
    signature_request_generation: u64,
    /// 上一次记进日志的 chip（文案 + 状态），`render_lsp_status_chip` 的去重状态。
    ///
    /// 键含文案与状态（不只是文案）：`NotStarted`/`Stopped`/`Ready` 文案相同，
    /// 只记文案就把「点了 Stop」和「起来了但有错」这两条抹平了。
    ///
    /// 存状态本身而不是拼好的键：`render` 每帧都跑，拼键就是每帧 3 次分配。
    ///
    /// 放在 Editor 上而不是 `thread_local!`：多个编辑器（多窗口、多工作区）
    /// 交替重绘时共享一份「上一条」会让文案每帧来回变化，去重形同不存在——
    /// 而它防的正是渲染路径逐帧打日志（实测一次会话 6.9 万行，把有用线索冲掉）。
    last_chip_log: std::cell::RefCell<Option<(String, crate::editor::lsp::status::LspStatus)>>,
    /// 上一次记进日志的补全菜单可见性（同上，`drain_lsp_results` 用）。
    last_completion_visible_log: std::cell::Cell<bool>,
    /// 远端标签：项目根还在后台探测、因此暂时接不上 LSP 的那些。
    ///
    /// 接标签要先算 `ServerKey.root`，而远端的根只能在那台机器上探。这趟
    /// 往返若在 UI 线程上等，主机卡住就是 15 秒的界面冻结——所以先挂起，
    /// 探完由后台任务把对应的标签取回来重走 `start_lsp_for_tab`。
    pending_root_attach: Vec<String>,
    /// LSP 跳转打开的文件：目标路径 → **发起跳转的那个会话的根**。
    ///
    /// 键含主机（`(路径, host:port:user)`）：`/srv/app/main.py` 在两台主机上
    /// 是两个文件，各自的服务器也是两个。
    ///
    /// 为什么要有这张表：跳转的落点经常**不在当前项目里**——Python 点进
    /// `List[int]` 会落到 typeshed 的 `typing.pyi`，Rust 会落到 registry 里
    /// 的源。目标文件若按自己的路径重算根，就在存根目录边上另起了一个服务器
    /// （Python 侧 pyright 冷启动要索引整个 typeshed，用户体感是「跳一次卡
    /// 一次」，且多占一个进程）。这些文件属于**报告这个位置的服务器的工作区**，
    /// 所以把它的根传过去，二者复用同一个进程。
    ///
    /// 跨文件跳转的落点根：`(项目根, 服务器身份三元组)` → 目标项目根。
    ///
    /// 用表而不是函数参数：跨文件打开要经过 `open_*_at_line_col`
    /// （终端 Cmd+Click 也用它，那边没有会话概念），而远端文件还是异步加载的
    /// ——真正接 LSP 的时刻在 `finish_file_load` 里，中间没有传参的通道。
    lsp_jump_roots: HashMap<LspJumpRootKey, PathBuf>,
    next_load_generation: u64,
}

/// 光标是否处于「参数列表内」——即前面有未闭合的 `(`。
///
/// 只做括号配平的粗判：不解析字符串/注释里的括号。签名帮助是提示性的，
/// 偶尔多弹一次比引入一套词法分析划算。
///
/// **索引换算一律走 `RopeExt` 的既有原语**（`clip_offset` / `offset_to_char_index`
/// / `char_index_to_offset`）：它们做过边界吸附且有测试覆盖。手写
/// `offset - 1` 或直接把字节偏移喂给 `Rope::char` 会落在多字节字符内部而
/// panic——本项目大量中文注释，一撞就必现崩溃。
///
/// 回溯限长：签名帮助只关心最近的参数列表，不必扫到文件开头（大文件上
/// 每次渲染都全量回溯会拖慢输入）。
fn signature_trigger_for(text: &ropey::Rope, cursor: usize) -> bool {
    use crate::components::input::rope_ext::RopeExt as _;

    const MAX_SCAN_CHARS: usize = 4096;
    if text.len() == 0 {
        return false;
    }
    // 先吸附到字符边界（向左），越界偏移会被钳制。
    let upto = text.clip_offset(cursor.min(text.len()), sum_tree::Bias::Left);
    if upto == 0 {
        return false;
    }
    let mut ci = text.offset_to_char_index(upto);
    let floor = ci.saturating_sub(MAX_SCAN_CHARS);
    let mut depth = 0i32;
    while ci > floor {
        let byte_off = text.char_index_to_offset(ci - 1);
        match text.char(byte_off) {
            ')' => depth += 1,
            '(' => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            _ => {}
        }
        ci -= 1;
    }
    false
}

/// 光标前一个字符（`None` = 文本开头）。
///
/// **不要**把 `byte_to_char_idx` 的结果直接喂给 `Rope::char`：ropey 2.0 的
/// `char` 收的是**字节下标**，字符下标喂进去会落在多字节字符内部并 panic
/// （本项目大量中文/emoji，一撞就必现）。这里统一走 `RopeExt` 的换算原语。
fn char_before(text: &ropey::Rope, offset: usize) -> Option<char> {
    use crate::components::input::rope_ext::RopeExt as _;

    let byte = text.clip_offset(offset.min(text.len()), sum_tree::Bias::Left);
    let ci = text.offset_to_char_index(byte);
    (ci > 0).then(|| text.char(text.char_index_to_offset(ci - 1)))
}

impl Editor {
    /// Markdown 编辑模式 tab 的 id 后缀：预览中双击后新开的纯编辑 tab。
    /// Markdown 实时预览编辑 tab 的 id 后缀：同屏所见即所得，直接编辑渲染后的文档。
    const MARKDOWN_LIVE_SUFFIX: &str = "#live";

    /// live tab 影子 `InputState` 同步的防抖窗口。影子状态只服务于
    /// 保存/切组/关闭确认，不参与渲染；连续打字只在停顿后同步一次最终文本。
    const LIVE_SHADOW_SYNC_DEBOUNCE_MS: u64 = 250;

    /// 相对图片引用的兜底根：文件树根 → 项目根标记（去重，由近到远）。
    ///
    /// 对应 VS Code 的预览基准规则：它以「工作区文件夹」为根
    /// （`getWorkspaceFolder(document)`），文档不在工作区里才退回文档目录
    /// （`dirname`）。deepterm 没有 workbench 级的工作区对象，但同一条信息
    /// 有两处来源：
    ///
    /// 1. **文件树根**——侧栏当前打开的目录（= 终端 cwd），也就是用户眼里的
    ///    「工作区」，最贴近 VS Code 那档语义，所以排第一；
    /// 2. **项目根标记**（`.git`/`Cargo.toml`/`package.json` …，见
    ///    [`crate::editor::lsp::project::project_root`]）——文件树根够不到时的兜底。
    ///    编辑器与 LSP 已经用同一套口径找服务器根，拿它当图片根不会与用户
    ///    心智冲突。
    ///
    /// 两者都拿不到时返回空表，行为与以前完全一致（只按文档目录解析）。
    /// 文档目录永远排第一（见 [`crate::editor::md_image::ImageContext`]）：
    /// Typora 式同级引用（`note.assets/a.png`）必须优先命中，否则仓库里
    /// 另一个同名 `assets/` 会把图片串掉。
    fn md_image_roots(
        path: &std::path::Path,
        workspace: Option<&std::path::Path>,
    ) -> Vec<std::path::PathBuf> {
        let doc_dir = path.parent().map(std::path::Path::to_path_buf);
        let mut roots: Vec<std::path::PathBuf> = Vec::new();
        let mut push = |dir: Option<std::path::PathBuf>| {
            if let Some(dir) = dir
                && doc_dir.as_deref() != Some(dir.as_path())
                && !roots.contains(&dir)
            {
                roots.push(dir);
            }
        };
        // 顺序即优先级：先用户眼里的「工作区」（文件树根），再项目根标记。
        push(workspace.map(std::path::Path::to_path_buf));
        if let Some(dir) = &doc_dir {
            push(Some(crate::editor::lsp::project::project_root(dir)));
        }
        roots
    }

    /// md 文档默认走实时编辑器（只读预览 tab 已删除）。
    ///
    /// 实时编辑器本身涵盖预览能力（渲染 + 就地编辑），所以 `.md` 不需要
    /// 第二个只读形态；非 `.md` 仍走代码编辑器。
    fn default_live_mode(path: &std::path::Path) -> bool {
        path.extension().and_then(|e| e.to_str()) == Some("md")
    }

    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let tab_bar = TabBar::new("editor-tab-bar", cx);
        tab_bar.update(cx, |bar, cx| {
            bar.set_transparent_bg(true, cx);
            bar.set_compact(true, cx);
            // 编辑器栏只显示文件：agent 图标 / 状态点 / 扫光都属于跑着 agent 的
            // 终端标签，混进来会让人误以为「这个文件在跑 agent」。
            bar.set_accepts_agent_state(false, cx);
        });

        let mut this = Self {
            tab_bar,
            open_files: Vec::new(),
            active_file_id: None,
            preview_file_id: None,
            width: EDITOR_DEFAULT_WIDTH,
            collapsed: false,
            resize_drag_x: None,
            last_window_width: 0.0,
            window_follow_limit: f32::INFINITY,
            available_width: 0.0,
            app_window: None,
            sidebar: None,
            window_handle: Some(_window.window_handle()),
            tab_bar_pad_epoch: 0,
            tab_bar_pad_start: 2.0,
            tab_bar_pad_end: 2.0,
            tab_bar_pad_duration_ms: 0,
            open_anim_epoch: 0,
            panel_anim_epoch: 0,
            panel_anim_start: 0.0,
            panel_anim_end: 0.0,
            panel_anim_ms: EDITOR_OPEN_ANIMATION_MS,
            suppress_open_animation: false,
            restore_workspace_root: None,
            tab_bar_pad_snap_request: false,
            content_left_padding: 0.0,
            content_bottom_padding: 0.0,
            watcher_subscription: None,
            remote_watcher_subscription: None,
            editor_state_subscriptions: HashMap::new(),
            loading_gens: HashMap::new(),
            pending_live_sync: HashMap::new(),
            pending_jumps: HashMap::new(),
            pending_anchors: HashMap::new(),
            pending_lsp_jumps: HashMap::new(),
            goto_line_panel: None,
            ex_command_panel: None,
            language_menu: None,
            _language_menu_subscription: None,
            language_menu_position: gpui::point(px(0.0), px(0.0)),
            lsp_menu: None,
            _lsp_menu_subscription: None,
            lsp_menu_position: gpui::point(px(0.0), px(0.0)),
            code_action_menu: None,
            _code_action_menu_subscription: None,
            code_action_menu_position: None,
            code_action_restore_focus: false,
            problems_stamp: None,
            goto_link_probe: None,
            goto_link_probe_generation: 0,
            goto_link_probe_task: None,
            hover: hover::HoverState::new(),
            completion: completion::CompletionState::new(),
            rename_panel: None,
            symbols_panel: None,
            nav_history: Vec::new(),
            last_highlight_cursor: None,
            last_inlay_request: None,
            last_signature_cursor: None,
            signature_help_active: false,
            signature_hover_anchor: None,
            signature_request_generation: 0,
            last_chip_log: std::cell::RefCell::new(None),
            last_completion_visible_log: std::cell::Cell::new(false),
            pending_root_attach: Vec::new(),
            lsp_jump_roots: HashMap::new(),
            next_load_generation: 0,
        };

        this.setup_tab_bar_handlers(cx);
        this.setup_watcher(cx);
        this
    }

    pub fn bind_app_window(&mut self, app_window: WeakEntity<crate::AppWindow>) {
        self.app_window = Some(app_window);
    }

    pub fn bind_sidebar(&mut self, sidebar: WeakEntity<crate::workspace::sidebar::MacosSidebar>) {
        self.sidebar = Some(sidebar);
    }

    pub fn is_empty(&self) -> bool {
        self.open_files.is_empty()
    }

    pub fn is_collapsed(&self) -> bool {
        self.collapsed
    }

    /// 收起编辑器面板（保留所有打开的文件与状态，仅将面板宽度动画收至 0）。
    pub fn collapse_editor(&mut self, cx: &mut Context<Self>) {
        if self.collapsed || self.open_files.is_empty() {
            return;
        }
        self.collapsed = true;
        self.resize_drag_x = None;
        self.open_anim_epoch = self.open_anim_epoch.wrapping_add(1);
        self.panel_anim_epoch = self.panel_anim_epoch.wrapping_add(1);
        self.panel_anim_start = self.width;
        self.panel_anim_end = 0.0;
        self.panel_anim_ms = EDITOR_OPEN_ANIMATION_MS;
        cx.notify();
        self.notify_app_window(cx);
    }

    /// 重新展开被收起的编辑器面板（打开/切换文件时调用）。
    pub fn expand_editor(&mut self, cx: &mut Context<Self>) {
        if !self.collapsed {
            return;
        }
        self.collapsed = false;
        self.open_anim_epoch = self.open_anim_epoch.wrapping_add(1);
        self.panel_anim_epoch = self.panel_anim_epoch.wrapping_add(1);
        self.panel_anim_start = 0.0;
        self.panel_anim_end = self.width;
        self.panel_anim_ms = EDITOR_OPEN_ANIMATION_MS;
        cx.notify();
        self.notify_app_window(cx);
    }

    /// 展开/收起动画纪元（供 AppWindow 同步标题栏 padding 动画）。
    pub fn open_anim_epoch(&self) -> u32 {
        self.open_anim_epoch
    }

    /// 编辑器从关闭 → 打开（首个文件打开）：记录展开动画（0 → 当前宽度）。
    ///
    /// 打开时默认宽度 = 可用宽度的一半（与终端区域平分），见
    /// [`Self::apply_open_split_width`]；恢复路径（`suppress_open_animation`）
    /// 不在此列，保留用户当前宽度。
    fn begin_open_animation(&mut self) {
        if self.suppress_open_animation {
            return;
        }
        self.apply_open_split_width();
        self.open_anim_epoch = self.open_anim_epoch.wrapping_add(1);
        self.panel_anim_epoch = self.panel_anim_epoch.wrapping_add(1);
        self.panel_anim_start = 0.0;
        self.panel_anim_end = self.width;
        self.panel_anim_ms = EDITOR_OPEN_ANIMATION_MS;
    }

    /// 首次打开文件时的默认宽度：与主区（终端）平分可用宽度。
    ///
    /// 只在空 → 非空的开合路径生效：打开后用户拖拽的宽度、恢复（切标签页组/
    /// 文件树）保留的宽度都不受影响。可用宽度未知（未下发布局，如单测）时
    /// 保留现有宽度。
    fn apply_open_split_width(&mut self) {
        if self.available_width <= 0.0 {
            return;
        }
        let max_w = self.window_follow_limit.max(EDITOR_MIN_WIDTH);
        self.width =
            (self.available_width * EDITOR_OPEN_SPLIT_RATIO).clamp(EDITOR_MIN_WIDTH, max_w);
    }

    /// 编辑器从打开 → 关闭（最后一个文件关闭）：记录收起动画（当前宽度 → 0）。
    fn begin_close_animation(&mut self) {
        self.open_anim_epoch = self.open_anim_epoch.wrapping_add(1);
        self.panel_anim_epoch = self.panel_anim_epoch.wrapping_add(1);
        self.panel_anim_start = self.width;
        self.panel_anim_end = 0.0;
        self.panel_anim_ms = EDITOR_OPEN_ANIMATION_MS;
    }

    /// 内容被整体替换（恢复文件树/标签页组状态）后，把面板宽度动画槽钉死为
    /// 「当前宽度 → 当前宽度」：渲染层的「起止无差」守卫会跳过插值，恢复后
    /// 第一帧就是最终宽度。
    ///
    /// 不做这一步的话，恢复前残留的 `panel_anim_*`（旧起点）会与新内容一起
    /// 渲染，表现为编辑器/终端整体滑动一下。
    fn snap_panel_width(&mut self) {
        self.panel_anim_epoch = 0;
        self.panel_anim_start = self.width;
        self.panel_anim_end = self.width;
        self.panel_anim_ms = 0;
    }

    /// AppWindow 取走「恢复后需要静态对齐 tab 栏 pad」的请求（取走即清除）。
    ///
    /// 恢复期间 `open_anim_epoch` 不 bump（`suppress_open_animation`），
    /// `sidebar_epoch` 也不变，pad 的三条同步路径都不进；若不显式对齐，
    /// `tab_bar_pad_end` 会保持旧值并在下次渲染重播一次滑动动画。
    pub fn take_tab_bar_pad_snap_request(&mut self) -> bool {
        std::mem::take(&mut self.tab_bar_pad_snap_request)
    }

    /// 侧边栏改变了宽度（显隐动画或拖拽）：编辑器按
    /// `EDITOR_WINDOW_FOLLOW_RATIO` 分摊其中一部分，其余留给主区（终端）。
    ///
    /// `sidebar_delta` 是侧边栏宽度的变化量（正 = 侧边栏变宽、主区可用宽度
    /// 变小）。`ms > 0` 时播放等长动画（显隐，由调用方与侧边栏动画对齐，
    /// 保证两者同步插值、终端不会先跳变再被拉回）；`ms == 0` 时立即结算
    /// （拖拽需要 1:1 跟手）。
    ///
    /// `width` 始终立即写为目标值（作为窗口跟随/拖拽的基准），动画只负责
    /// 渲染插值；拖拽或窗口缩放一旦改动 `width`，渲染层的目标守卫会自动
    /// 取消该动画，与开合动画同一套失效逻辑。
    pub fn follow_sidebar_width(
        &mut self,
        sidebar_delta: f32,
        limit: f32,
        ms: u64,
        cx: &mut Context<Self>,
    ) {
        // 隐藏状态（空或无文件 / 用户收起）：宽度目标为 0，变化的宽度归主区。
        if self.is_empty() || self.collapsed {
            return;
        }
        let max_w = limit.max(EDITOR_MIN_WIDTH);
        let start = self.width;
        let end = (self.width - sidebar_delta * EDITOR_WINDOW_FOLLOW_RATIO)
            .clamp(EDITOR_MIN_WIDTH, max_w);
        if (end - self.width).abs() <= 0.5 {
            return;
        }
        // 立即结算（拖拽）时让起点=终点：渲染层的「起止无差」守卫会跳过动画，
        // 既保证 1:1 跟手，也避免之后拖回旧目标宽度时重播一次过期的动画。
        self.panel_anim_start = if ms > 0 { start } else { end };
        self.panel_anim_end = end;
        self.panel_anim_ms = ms;
        if ms > 0 {
            self.panel_anim_epoch = self.panel_anim_epoch.wrapping_add(1);
        }
        self.width = end;
        cx.notify();
    }

    /// 获取当前活动文件 ID
    pub fn active_file_id(&self) -> Option<&SharedString> {
        self.active_file_id.as_ref()
    }

    /// 活动标签对应的磁盘位置，供文件树「定位当前文件」使用。
    pub fn active_location(&self) -> Option<(PathBuf, Option<SshConnectionConfig>)> {
        let id = self.active_file_id.as_ref()?;
        let file = self.open_files.iter().find(|file| file.id == *id)?;
        // 日志/问题标签没有磁盘位置。
        if file.log().is_some() || file.problems().is_some() {
            return None;
        }
        Some((PathBuf::from(&file.path), file.ssh_config.clone()))
    }

    /// 获取打开文件的基本信息列表，用于标签页组切换
    ///
    /// `dirty` 必须**当场从实体读**（diff tab 的编辑状态不在 `EditorFile.dirty`
    /// 上：那个字段由 `InputState` 的文本变化驱动，而 diff tab 的占位
    /// `InputState` 永远是空的）。淘汰保护只看这份快照，读错就等于丢编辑。
    pub fn get_open_files_info(&self, cx: &App) -> Vec<EditorOpenFileInfo> {
        self.open_files
            .iter()
            // 日志/问题标签是进程内的临时工具页：不随文件树状态持久化，
            // 切换标签页组时自然关闭。
            .filter(|f| f.log().is_none() && f.problems().is_none())
            .map(|f| EditorOpenFileInfo {
                id: f.id.clone(),
                path: f.path.clone(),
                label: f.label.clone(),
                ssh_config: f.ssh_config.clone(),
                is_loading: f.is_loading,
                original_content: if f.is_loading {
                    None
                } else {
                    Some(f.original_content.clone())
                },
                encoding: f.encoding,
                read_only: f.read_only,
                dirty: match f.diff() {
                    Some(diff) => diff.read(cx).is_dirty(),
                    None => f.dirty,
                },
                diff_repo: match f.diff() {
                    Some(diff) if diff.read(cx).is_comparison() || diff.read(cx).is_combined() => {
                        None
                    }
                    _ => f.diff_repo().cloned(),
                },
            })
            .collect()
    }

    /// 取出远程文件的 InputState entity，用于标签页组切换
    /// 本地文件返回 None（不需要缓存内容）
    pub fn take_cached_editor_states(&mut self) -> HashMap<SharedString, Entity<InputState>> {
        let mut cached_states = HashMap::new();
        for file in &mut self.open_files {
            // 缓存所有非加载中的文件，避免本地文件切换时重复从磁盘读取。
            // 图片文件不走文本 InputState 恢复，无需缓存。
            // diff tab 的 InputState 只是占位的空 disabled state，内容由 DiffView
            // 后台从 git 重载：不缓存，避免恢复时走纯文本路径导致空白。
            if !file.is_loading
                && file.image().is_none()
                && file.diff().is_none()
                && file.log().is_none()
                && file.problems().is_none()
            {
                let state = file.editor_state.clone();
                cached_states.insert(file.id.clone(), state);
            }
        }
        cached_states
    }

    /// 取出 diff tab 的 DiffView 实体，用于标签页组切换时整实体保留。
    fn take_cached_diff_views(
        &mut self,
    ) -> HashMap<SharedString, Entity<crate::editor::diff::DiffView>> {
        let mut cached = HashMap::new();
        for file in &mut self.open_files {
            if let Some(diff) = file.diff().cloned() {
                cached.insert(file.id.clone(), diff);
            }
        }
        cached
    }

    /// 取出各标签的 LSP 会话，用于标签页组/文件树切换时随状态一起换手。
    ///
    /// 必须在 `clear(cx)` **之前**调用：`EditorFile` 一旦被析构，`LspSession`
    /// 的 `Drop` 就会发 `didClose`，服务器此后不再持有这些文档；而进程本身
    /// 仍活在 `LspManager` 的表里。会话原样搬进 `FileTreeEditorState`，切回来
    /// 时再放回 `EditorFile`——文档仍开着，hover/跳转无需重连。
    fn take_cached_lsp_sessions(&mut self) -> LspSessionMap {
        let mut sessions = HashMap::new();
        for file in &mut self.open_files {
            if let Some(session) = file.lsp.take() {
                sessions.insert(file.id.clone(), session);
            }
        }
        sessions
    }

    /// 保存当前编辑器状态到文件树状态
    pub fn save_to_file_tree_state(&mut self, cx: &mut Context<Self>) -> FileTreeEditorState {
        // 切标签页组会缓存影子 InputState：先把防抖中的 live 文本落盘，
        // 否则切回来会看到滞后的内容。
        self.flush_all_live_shadows(cx);
        let open_files_info = self.get_open_files_info(cx);
        let cached_editor_states = self.take_cached_editor_states();
        let cached_diff_views = self.take_cached_diff_views();
        // LSP 会话同样必须在 `clear` 之前摘出来：`clear` 释放 `EditorFile`，
        // 会话的 `Drop` 会补发 `didClose`，切回来就只剩一个“进程还在、没人
        // 连得上”的空壳（hover/跳转/补全静默失效）。
        let cached_lsp_sessions = self.take_cached_lsp_sessions();
        let active_file_id = self.active_file_id.clone().filter(|id| {
            self.open_files
                .iter()
                .any(|f| f.id == *id && f.log().is_none() && f.problems().is_none())
        });

        // 清空编辑器
        self.clear(cx);

        FileTreeEditorState {
            open_files_info,
            cached_editor_states,
            cached_diff_views,
            cached_lsp_sessions,
            active_file_id,
        }
    }

    /// 从文件树状态恢复编辑器。
    pub fn restore_from_file_tree_state(
        &mut self,
        state: FileTreeEditorState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let FileTreeEditorState {
            open_files_info,
            cached_editor_states,
            cached_diff_views,
            mut cached_lsp_sessions,
            active_file_id,
        } = state;
        self.restore_from_info(
            open_files_info,
            active_file_id,
            RestoreBuffers {
                states: &cached_editor_states,
                diffs: &cached_diff_views,
                lsp_sessions: &mut cached_lsp_sessions,
            },
            window,
            cx,
        );
    }

    /// 从文件树状态恢复编辑器，并显式指定恢复后的工作区根。
    ///
    /// 生产路径必须走这个版本：调用方 `AppWindow::on_file_tree_switched`
    /// 本身处于 `AppWindow::update` 内，恢复期间不能再 `read` AppWindow
    /// （否则 gpui 报 “cannot read AppWindow while it is already being
    /// updated” 并 abort）。调用方在更新栈外先算好根路径，这里临时覆盖
    /// [`Self::sidebar_workspace_root`] 的返回值。
    pub(crate) fn restore_from_file_tree_state_with_workspace_root(
        &mut self,
        state: FileTreeEditorState,
        workspace_root: Option<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_workspace_root = Some(workspace_root);
        self.restore_from_file_tree_state(state, window, cx);
        self.restore_workspace_root = None;
    }

    /// 从缓存恢复文件列表。
    ///
    /// `buffers.lsp_sessions` 按 tab id 一一对应：能原样放回的会话由
    /// `restore_file_from_cache_with_session` 取走；没被接走的
    /// （加载中的文件、图片、diff、切换期间被删的 tab）在本函数末尾统一
    /// drop，`Drop` 会补发 `didClose`，服务器侧不会留下僵尸文档。
    fn restore_from_info(
        &mut self,
        files_info: Vec<EditorOpenFileInfo>,
        active_file_id: Option<SharedString>,
        buffers: RestoreBuffers<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear(cx);
        // 恢复期间不播放展开动画（编辑器宽度保持原值，标题栏 padding 同步保持瞬时）
        self.suppress_open_animation = true;
        // 内容整体替换：面板宽度动画槽钉死为当前宽度（不滑动），并请求
        // AppWindow 在本帧渲染时静态对齐 tab 栏 pad（见字段注释）。
        self.snap_panel_width();
        self.tab_bar_pad_snap_request = true;
        for file_info in &files_info {
            // diff tab：优先复用缓存的 DiffView 实体（保留未保存编辑/滚动/折叠），
            // 无缓存时用保存的仓库后台重载；走纯文本恢复会得到空白页。
            if let Some(cached_diff) = buffers.diffs.get(&file_info.id) {
                let diff_repo = file_info.diff_repo.clone();
                self.push_existing_diff_tab(
                    file_info.id.to_string(),
                    file_info.path.clone(),
                    file_info.label.clone(),
                    cached_diff.clone(),
                    diff_repo,
                    window,
                    cx,
                );
                continue;
            }
            if let Some(ref diff_repo) = file_info.diff_repo {
                self.open_diff_file_loading(
                    file_info.path.clone(),
                    diff_repo.clone(),
                    false,
                    window,
                    cx,
                );
                continue;
            }
            // 没有缓存视图、又缺仓库快照时无法恢复 Diff；跳过空白只读页。
            if file_info.id.as_ref().starts_with("diff-") {
                log::warn!(
                    "skip restoring diff tab without repo snapshot: {}",
                    file_info.id.as_ref()
                );
                continue;
            }
            let is_image = crate::editor::image_viewer::is_image_file(Path::new(&file_info.path));

            // 图片文件不能从文本 InputState 缓存恢复，必须重新加载二进制
            if is_image {
                if let Some(ref ssh_config) = file_info.ssh_config {
                    self.open_remote_file_inner(
                        file_info.path.clone(),
                        ssh_config.clone(),
                        window,
                        cx,
                        OpenOptions { silent: true },
                    );
                } else {
                    self.open_local_file_inner(
                        std::path::PathBuf::from(&file_info.path),
                        window,
                        cx,
                        OpenOptions { silent: true },
                    );
                }
                continue;
            }

            // 检查是否有缓存的 InputState（远程文件）
            if let Some(cached_state) = buffers.states.get(&file_info.id) {
                // 直接使用缓存的 InputState，并把切走前的 LSP 会话一起放回。
                match buffers.lsp_sessions.remove(&file_info.id) {
                    Some(lsp_session) => self.restore_file_from_cache_with_session(
                        file_info,
                        cached_state.clone(),
                        Some(lsp_session),
                        window,
                        cx,
                    ),
                    // 切走前就没有会话（LSP 关闭 / 用户 Stop / 无服务器）：
                    // 保持没有，不在这里擅自拉起服务器。
                    None => {
                        self.restore_file_from_cache(file_info, cached_state.clone(), window, cx)
                    }
                }
            } else {
                // 本地文件或正在加载的文件，重新打开。
                // 旧会话的编辑器句柄指向即将被替换的 InputState，不能复用；
                // 留在表里由本函数末尾统一 drop（补发 didClose），加载完成
                // 后由 `finish_file_load` 重新接服务器。
                if let Some(ref ssh_config) = file_info.ssh_config {
                    self.open_remote_file_inner(
                        file_info.path.clone(),
                        ssh_config.clone(),
                        window,
                        cx,
                        OpenOptions { silent: true },
                    );
                } else {
                    self.open_local_file_inner(
                        std::path::PathBuf::from(&file_info.path),
                        window,
                        cx,
                        OpenOptions { silent: true },
                    );
                }
            }
        }
        // 没有任何标签接走的会话：图片/diff/加载中的 tab、切换期间被删的文件。
        // 统一在这里释放，`Drop` 会补发 `didClose`，服务器侧不留僵尸文档。
        buffers.lsp_sessions.clear();
        if let Some(ref active_id) = active_file_id {
            self.switch_to_file(active_id, cx);
        }
        self.suppress_open_animation = false;
    }

    /// 从缓存恢复单个文件（测试与不需要会话恢复的调用方使用）。
    fn restore_file_from_cache(
        &mut self,
        file_info: &EditorOpenFileInfo,
        editor_state: Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_file_from_cache_with_session(file_info, editor_state, None, window, cx);
    }

    /// 从缓存恢复单个文件，并尝试接回切走前的 LSP 会话。
    ///
    /// 只有**仍然连着服务器**的会话能原样放回。已经断开的（服务器崩溃、
    /// 用户 Stop、握手未完成就被切走）不能复活：它的 `client` 要么已关闭、
    /// 要么从未就绪，`active_lsp_session()` 拿到它只会让 hover/跳转继续
    /// 静默失败。丢弃后走一次正常接回路径（`start_lsp_for_tab`），由它按
    /// 「用户是否 Stop / 语言是否禁用 / 远端根是否已知」重新决策。
    fn restore_file_from_cache_with_session(
        &mut self,
        file_info: &EditorOpenFileInfo,
        editor_state: Entity<InputState>,
        lsp_session: Option<crate::editor::lsp::session::LspSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 复用的 InputState 与切走前是同一个实体，会话里的编辑器句柄仍然有效。
        let (lsp, needs_reattach) = match lsp_session {
            Some(session) if session.is_active() => (Some(session), false),
            Some(session) => {
                log::info!(
                    "lsp: session for {} is not connected after restore; reconnecting",
                    file_info.path
                );
                // drop 会补发 didClose；没 didOpen 过时是无害的空操作。
                drop(session);
                (None, true)
            }
            None => (None, false),
        };
        if needs_reattach {
            // 旧会话留下的 Ready 状态与诊断已经没有来源，且新会话的 didOpen
            // 从 version 0 重新计数；不清理会让状态栏显示一个假 Ready，诊断
            // 版本门控也会把新服务器推来的诊断全判为过期。
            editor_state.update(cx, |state, _| {
                state.reset_lsp_diagnostics();
                state.set_lsp_status(None);
            });
        }
        let path_str = file_info.path.clone();
        let label = file_info.label.clone();
        let ssh_config = file_info.ssh_config.clone();

        let content = editor_state.read(cx).value().to_string();
        let original_content = file_info
            .original_content
            .clone()
            .unwrap_or_else(|| content.clone());
        let is_md = std::path::Path::new(&path_str)
            .extension()
            .and_then(|e| e.to_str())
            == Some("md");
        let is_live = is_md;
        // 恢复 ID 必须与全新打开一致，否则同一 Markdown 会出现两个标签。
        let restored_id = if is_live && !file_info.id.as_ref().ends_with(Self::MARKDOWN_LIVE_SUFFIX)
        {
            format!("{}{}", file_info.id, Self::MARKDOWN_LIVE_SUFFIX)
        } else {
            file_info.id.to_string()
        };
        // live 标签的影子文本已按模型口径剥掉 `\r`，与保留原始行尾的基线
        // 比较必须同口径，否则 CRLF 文件恢复回来就会被误标为「已修改」。
        let is_dirty = !content_matches_baseline(&content, &original_content, is_live);
        // 相对图片引用的基准（远程文件的路径不在本机，不拿它当本地目录用）。
        let workspace_root = self.sidebar_workspace_root(cx);
        let md_image_ctx = if ssh_config.is_none() {
            let path = std::path::Path::new(&path_str);
            crate::editor::md_image::ImageContext {
                doc_dir: path.parent().map(std::path::Path::to_path_buf),
                roots: Self::md_image_roots(path, workspace_root.as_deref()),
            }
        } else {
            crate::editor::md_image::ImageContext::default()
        };
        let live = if is_live {
            let content_clone = content.clone();
            // 图片粘贴/拖拽落盘需要文档位置（Typora `<stem>.assets/` 布局）。
            let live_doc_path = path_str.clone();
            let live_read_only = file_info.read_only;
            let roots = md_image_ctx.roots.clone();
            Some(cx.new(|cx| {
                crate::editor::markdown_live::LiveMarkdownView::with_text(&content_clone, cx)
                    .read_only(live_read_only)
                    .doc_path(std::path::Path::new(&live_doc_path))
                    .image_roots(roots)
            }))
        } else {
            None
        };

        // Re-render the Editor when the restored editor's InputState changes
        // (hover popup / completion menu / search matches).
        let restored_tab_id: SharedString = restored_id.clone().into();
        if let Some(live) = live.clone() {
            // Live tab：脏标记由 LiveMarkdownView 的 Change 事件驱动；链接
            // 点击（外链/相对路径/wikilink）走 LinkClick。
            let live_tab_id = restored_tab_id.clone();
            self.editor_state_subscriptions.insert(
                restored_tab_id.clone(),
                cx.subscribe_in(
                    &live,
                    window,
                    move |this,
                          _live_entity,
                          event: &crate::editor::markdown_live::LiveViewEvent,
                          window,
                          cx| match event {
                        crate::editor::markdown_live::LiveViewEvent::Change { version } => {
                            this.on_live_change(&live_tab_id.clone(), *version, cx);
                        }
                        crate::editor::markdown_live::LiveViewEvent::LinkClick(target) => {
                            this.on_live_link_click(&live_tab_id.clone(), target, window, cx);
                        }
                    },
                ),
            );
        } else {
            let observe_tab_id = restored_tab_id.clone();
            self.editor_state_subscriptions.insert(
                restored_tab_id.clone(),
                cx.observe(&editor_state, move |this, state_entity, cx| {
                    // 与 open_file_with_content 相同的脏检查逻辑，恢复后同样需要维护未保存标记。
                    let text_version = state_entity.read(cx).text_version;
                    let idx = this.open_files.iter().position(|f| f.id == observe_tab_id);
                    if let Some(idx) = idx
                        && this.open_files[idx].last_checked_text_version != text_version
                    {
                        let dirty = this.file_is_dirty(&this.open_files[idx], cx);
                        this.open_files[idx].last_checked_text_version = text_version;
                        if this.open_files[idx].dirty != dirty {
                            this.open_files[idx].dirty = dirty;
                            if dirty && this.preview_file_id.as_ref() == Some(&observe_tab_id) {
                                this.preview_file_id = None;
                            }
                            this.sync_tab_modified(&observe_tab_id, dirty, cx);
                        }
                    }
                    this.refresh_problems_view(cx);
                    cx.notify();
                }),
            );
        }

        let file = EditorFile {
            id: restored_tab_id.clone(),
            path: path_str.clone(),
            label,
            ssh_config: ssh_config.clone(),
            editor_state: editor_state.clone(),
            // 恢复磁盘基线，保留文件树切换前的未保存状态；
            // 加载中状态没有磁盘基线时，以当前缓存内容为准。
            original_content,
            encoding: file_info.encoding,
            read_only: file_info.read_only,
            pending_reload: false,
            reload_prompt_pending: false,
            is_loading: false,
            saving: false,
            close_prompt_pending: false,
            save_conflict_pending: false,
            remote_stamp: None,
            last_checked_text_version: 0,
            dirty: is_dirty,
            content: if let Some(live) = live {
                TabContent::Live(live)
            } else {
                TabContent::Code
            },
            lsp,
        };

        // 只读文件：恢复后同样置为禁用，避免可编辑后保存才报错。
        if file_info.read_only {
            editor_state.update(cx, |state, _| state.disabled = true);
        }

        self.open_files.push(file);

        // 启动文件监视器
        if let Some(config) = ssh_config {
            let fs = Arc::new(RemoteFileSystem::new(config));
            Self::watch_remote_file(Path::new(&file_info.path), fs, cx);
        } else {
            Self::watch_file(Path::new(&file_info.path), cx);
        }

        // 一律用**规范化后**的 id：恢复时 md tab 可能带着只读预览时代的旧
        // id（没有 `#live` 后缀），而 `open_files` 里存的是补过后缀的那份。
        // 两者混用会让标签栏/切 tab/LSP 指向一个不存在的 tab。
        self.tab_bar.update(cx, |tab_bar, cx| {
            tab_bar.add_tab(
                TabItem::new(&restored_tab_id, &file_info.label)
                    .with_icon(Some(file_icon_or_default(Path::new(&file_info.path))))
                    .with_modified(is_dirty),
                cx,
            );
        });

        // 会话在切走期间断了：像正常打开一样重新接一次。`start_lsp_for_tab`
        // 会尊重用户 Stop / 语言禁用 / 远端根未探到等既有门控；失败时只记
        // 日志并退回「无 LSP」，不会阻塞恢复。
        if needs_reattach {
            self.start_lsp_for_tab(&restored_tab_id, cx);
        }

        self.switch_to_file(&restored_tab_id, cx);
        cx.notify();
    }

    fn setup_watcher(&mut self, cx: &mut Context<Self>) {
        let watcher = cx.fs_watcher();
        let remote_watcher = cx.remote_fs_watcher();
        self.watcher_subscription = Some(cx.subscribe(
            &watcher,
            move |this, _, event: &FsChangeEvent, cx| {
                this.handle_fs_event(event, cx);
            },
        ));
        self.remote_watcher_subscription = Some(cx.subscribe(
            &remote_watcher,
            move |this, _, event: &FsChangeEvent, cx| {
                this.handle_fs_event(event, cx);
            },
        ));
    }

    fn handle_fs_event(&mut self, event: &FsChangeEvent, cx: &mut Context<Self>) {
        if !matches!(event.kind, FsChangeKind::Modify | FsChangeKind::Create) {
            return;
        }

        // 通知语言服务器「这个文件在磁盘上变了」。
        //
        // 编辑器之外的工具（`cargo add`、`git checkout`、另一个编辑器）改动
        // 文件时服务器不会自动知道，它的分析会基于过期内容。对照 Zed：它订阅
        // 文件系统事件后发 `workspace/didChangeWatchedFiles`。
        //
        // 本地与远端都发，但**事件的来源必须匹配当前会话的归属**：远程事件
        // 推给本地会话（或反过来）时，那个 uri 在服务器眼里根本不存在，
        // 属于无意义的噪声；两台主机有同名路径时更是错配。
        // `is_from_backend(session.ssh_config())` 同时承担了「匹配主机」与
        // 「匹配本地/远程」两件事。
        let backend = self
            .active_lsp_session()
            .and_then(|s| s.ssh_config().cloned());
        if event.is_from_backend(backend.as_ref())
            && let Some(path) = crate::editor::lsp::client::path_to_uri(&event.path).ok()
            && let Some(session) = self.active_lsp_session()
            && let Some(client) = session.client().cloned()
            // **路径过滤**：服务器只关心它注册过的 glob（服务器没注册过时
            // 退回排除 `target/` 等构建产物目录）。缺这一步会形成自持循环 ——
            // rust-analyzer 自己在跑的 `cargo check` 持续写 `target/`，我们把
            // 每次写入都推过去，它就重载工程、再跑 cargo、再写……实测 19 分钟
            // 重载 401 次，期间所有请求都被回 `-32801 content modified`，
            // 表现为「补全不出现、hover 弹几次就没了、状态栏反复变加载中」。
            && client.should_notify_watched_file(&event.path)
        {
            let change_type = match event.kind {
                FsChangeKind::Create => lsp_types::FileChangeType::CREATED,
                FsChangeKind::Modify => lsp_types::FileChangeType::CHANGED,
                FsChangeKind::Remove => lsp_types::FileChangeType::DELETED,
                _ => lsp_types::FileChangeType::CHANGED,
            };
            let changes = vec![lsp_types::FileEvent {
                uri: path,
                typ: change_type,
            }];
            smol::spawn(async move {
                if let Err(e) = client.did_change_watched_files(changes).await {
                    log::debug!("lsp: didChangeWatchedFiles failed: {e}");
                }
            })
            .detach();
        }

        for file in &mut self.open_files {
            if Path::new(&file.path) != event.path.as_path() {
                continue;
            }
            // 事件来源必须与文件后端一致：多台主机可能存在相同路径字符串的文件
            // （如两台机器的 /root/notes.txt），只有来自同一后端的事件才触发重载。
            if !event.is_from_backend(file.ssh_config.as_ref()) {
                continue;
            }
            if file.pending_reload {
                return;
            }

            file.pending_reload = true;
            let path = file.path.clone();
            let ssh_config = file.ssh_config.clone();
            let is_image = file.image().is_some();
            let weak = cx.entity().downgrade();

            if is_image {
                cx.spawn(async move |_, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(200))
                        .await;

                    let result = if let Some(config) = ssh_config {
                        let path_for_task = path.clone();
                        cx.background_executor()
                            .spawn(async move {
                                let bytes =
                                    crate::ssh::sftp_fs::read_file_bytes(&config, &path_for_task)?;
                                bytes
                                    .ok_or_else(|| anyhow::anyhow!("Empty file"))
                                    .and_then(|b| {
                                        crate::editor::image_viewer::load_image_from_bytes(
                                            &b,
                                            Path::new(&path_for_task),
                                        )
                                    })
                            })
                            .await
                    } else {
                        let path_for_task = path.clone();
                        cx.background_executor()
                            .spawn(async move {
                                let bytes = std::fs::read(&path_for_task)?;
                                crate::editor::image_viewer::load_image_from_bytes(
                                    &bytes,
                                    Path::new(&path_for_task),
                                )
                            })
                            .await
                    };

                    if let Ok((image, size)) = result {
                        let _ = weak.update(cx, |this, cx| {
                            if let Some(file) = this.open_files.iter_mut().find(|f| f.path == path)
                            {
                                if let Some(viewer) = file.image() {
                                    viewer.update(cx, |viewer, cx| {
                                        viewer.set_image(image, size, cx);
                                    });
                                }
                                file.pending_reload = false;
                            }
                            cx.notify();
                        });
                    } else {
                        let _ = weak.update(cx, |this, _cx| {
                            if let Some(file) = this.open_files.iter_mut().find(|f| f.path == path)
                            {
                                file.pending_reload = false;
                            }
                        });
                    }
                })
                .detach();

                return;
            }

            cx.spawn(async move |_, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;

                // 读取完整字节并检测编码（磁盘编码可能已变化），
                // 不再用 read_to_string：GBK 等非 UTF-8 文件也能正确重载。
                let loaded = if let Some(config) = ssh_config {
                    let path_for_task = path.clone();
                    cx.background_executor()
                        .spawn(async move {
                            // 与打开路径同规：先 stat 粗筛。磁盘上持续增长的
                            // 大文件（如日志）在外部变更重载时若直接全量读，
                            // 会把整个文件拉进内存（打开时的 20MB 限制
                            // 管不到这条重载路径）。
                            let pre_meta = crate::ssh::sftp_fs::metadata(&config, &path_for_task).ok();
                            if let Some(meta) = &pre_meta
                                && meta.size > MAX_EDITOR_FILE_BYTES as u64
                            {
                                return Err(format!(
                                    "文件过大（{} MB），超过 {MAX_EDITOR_FILE_MB} MB 限制，已跳过重载",
                                    meta.size / (1024 * 1024)
                                ));
                            }
                            let stamp = pre_meta
                                .as_ref()
                                .map(crate::ssh::sftp_fs::RemoteFileStamp::from);
                            let bytes =
                                crate::ssh::sftp_fs::read_file_bytes(&config, &path_for_task)
                                    .map_err(|e| e.to_string())?
                                    .ok_or_else(|| "文件不存在".to_string())?;
                            if crate::ssh::sftp_fs::is_binary_bytes(&bytes) {
                                return Err("内容为二进制".to_string());
                            }
                            Ok((crate::editor::encoding::decode_bytes(&bytes), stamp))
                        })
                        .await
                } else {
                    let path_for_task = path.clone();
                    cx.background_executor()
                        .spawn(async move {
                            // 同远端分支：先 metadata 粗筛，超限跳过重载。
                            if let Ok(meta) = std::fs::metadata(&path_for_task)
                                && meta.len() > MAX_EDITOR_FILE_BYTES as u64
                            {
                                return Err(format!(
                                    "文件过大（{} MB），超过 {MAX_EDITOR_FILE_MB} MB 限制，已跳过重载",
                                    meta.len() / (1024 * 1024)
                                ));
                            }
                            let bytes = std::fs::read(&path_for_task).map_err(|e| e.to_string())?;
                            if crate::ssh::sftp_fs::is_binary_bytes(&bytes) {
                                return Err("内容为二进制".to_string());
                            }
                            Ok((crate::editor::encoding::decode_bytes(&bytes), None))
                        })
                        .await
                };

                match loaded {
                    Ok((decoded, remote_stamp)) => {
                        let content = decoded.text;
                        let encoding = decoded.encoding;
                        let _ = weak.update(cx, |this, cx| {
                            this.apply_external_reload(
                                &path,
                                content,
                                encoding,
                                remote_stamp,
                                cx,
                            );
                            cx.notify();
                        });
                    }
                    Err(e) => {
                        log::warn!("重载文件失败 {}: {}", path, e);
                        let _ = weak.update(cx, |this, _cx| {
                            let ids: Vec<SharedString> = this
                                .open_files
                                .iter()
                                .filter(|f| f.path == path)
                                .map(|f| f.id.clone())
                                .collect();
                            for id in ids {
                                if let Some(file) = this.open_files.iter_mut().find(|f| f.id == id)
                                {
                                    file.pending_reload = false;
                                }
                            }
                        });
                    }
                }
            })
            .detach();

            return;
        }
    }

    /// 外部变更到达时，对同路径的所有 tab 应用三路处理：
    ///
    /// 1. 无本地修改 → 自动重载磁盘内容（含编码）；
    /// 2. 磁盘内容 == 编辑器内容（在别处保存/写入的正是当前文本）→ 只更新基线；
    /// 3. 本地修改与磁盘内容冲突 → 弹窗让用户选择「重新加载 / 保留我的修改」。
    fn apply_external_reload(
        &mut self,
        path: &str,
        content: String,
        encoding: FileEncoding,
        remote_stamp: Option<crate::ssh::sftp_fs::RemoteFileStamp>,
        cx: &mut Context<Self>,
    ) {
        // 影子 `InputState` 是 250ms 防抖同步的，而下面的「有没有本地修改」判据
        // 正是读它。不先落盘的话，刚打完字（防抖未到期）就遇到外部写入时，
        // `current` 还是旧文本 → `no_local_edits` 误判为真 → 分支 1 直接用磁盘
        // 内容覆盖 live 视图，而 `EditorModel::set_text` 会清空撤销栈，用户刚输入
        // 的内容既无提示也无法撤销。这里必须先对齐，判据才是当下的真实状态。
        self.flush_all_live_shadows(cx);

        let matched_ids: Vec<SharedString> = self
            .open_files
            .iter()
            .filter(|f| f.path == path)
            .map(|f| f.id.clone())
            .collect();

        for id in matched_ids {
            let Some(file_ix) = self.open_files.iter().position(|f| f.id == id) else {
                continue;
            };

            // 零拷贝比较：避免大文件外部重载时将整篇 Rope 拷贝成 String。
            // live 标签的影子文本是归一化（剥 `\r`）的，而磁盘内容与基线保留
            // 原始行尾：比较必须同口径，否则 CRLF 文件在没有本地修改时也会被
            // 误判成「有本地修改」→ 明明只是外部保存，却弹冲突确认。
            let is_live = self.open_files[file_ix].live().is_some();
            let (no_local_edits, disk_matches_editor) = {
                let state = self.open_files[file_ix].editor_state.read(cx);
                let original = self.open_files[file_ix].original_content.as_str();
                if is_live {
                    (
                        state.text_eq_ignoring_cr(original),
                        state.text_eq_ignoring_cr(&content),
                    )
                } else {
                    (state.text_equals(original), state.text_equals(&content))
                }
            };

            if no_local_edits || disk_matches_editor {
                // 分支 1+2：直接采用磁盘内容，同步基线/编码/标签。
                let changed = self.open_files[file_ix].original_content != content;
                self.open_files[file_ix].original_content = content.clone();
                self.open_files[file_ix].encoding = encoding;
                self.open_files[file_ix].remote_stamp = remote_stamp.clone();
                self.open_files[file_ix].dirty = false;
                if changed {
                    self.open_files[file_ix]
                        .editor_state
                        .update(cx, |state, cx| {
                            state.set_text(content.clone(), cx);
                        });
                    if let Some(live) = self.open_files[file_ix].live() {
                        live.update(cx, |view, cx| {
                            view.set_text(&content, cx);
                        });
                    }
                }
                let tab_id = id.clone();
                self.tab_bar.update(cx, |tab_bar, cx| {
                    tab_bar.modify_tab(tab_id.as_ref(), |tab| tab.is_modified = false, cx);
                });
                // 同步更新远程文件内容缓存，避免重开后仍是旧内容
                if let Some(ref ssh_config) = self.open_files[file_ix].ssh_config {
                    crate::file_manager::file_tree_cache::RemoteFileTreeCache::global()
                        .lock()
                        .insert_file_content(
                            ssh_config,
                            std::path::Path::new(path),
                            content.clone(),
                            encoding,
                            true,
                        );
                }
                self.open_files[file_ix].pending_reload = false;
                continue;
            }

            // 分支 3：冲突。
            log::info!("File changed externally with unsaved local edits: {}", path);
            let file = &mut self.open_files[file_ix];
            file.dirty = true;
            let tab_id = id.clone();
            self.tab_bar.update(cx, |tab_bar, cx| {
                tab_bar.modify_tab(tab_id.as_ref(), |tab| tab.is_modified = true, cx);
            });

            // 已有弹窗（关闭确认 / 其他重载确认）挂着：不叠加确认弹窗，
            // 保持脏标记，等下一次事件再试。
            if self.any_prompt_pending() {
                self.open_files[file_ix].pending_reload = false;
                continue;
            }

            let Some(window_handle) = self.window_handle else {
                self.open_files[file_ix].pending_reload = false;
                continue;
            };
            // reload_prompt_pending 保持 true：弹窗期间抑制同路径后续事件。
            self.open_files[file_ix].reload_prompt_pending = true;
            let label = self.open_files[file_ix].label.clone();
            let weak = cx.entity().downgrade();
            let prompt_path = path.to_string();
            let prompt_tab_id = id.to_string();
            // 冲突分支把磁盘内容交给弹窗回调使用；克隆一份避免移走循环体
            // 后续 tab 仍在使用的 `content`。
            let prompt_content = content.clone();
            let prompt_stamp = remote_stamp.clone();
            cx.spawn(async move |_, cx| {
                let answer = match cx.update_window(window_handle, |_view, window, cx| {
                    window.prompt(
                        gpui::PromptLevel::Warning,
                        "文件已在磁盘上被修改",
                        Some(&format!(
                            "“{label}”在磁盘上的内容已变化，而编辑器中还有未保存的修改。\n\n选择“重新加载”将丢弃本地修改并载入磁盘内容。"
                        )),
                        &["重新加载", "保留我的修改"],
                        cx,
                    )
                }) {
                    Ok(promise) => promise.await.unwrap_or(1),
                    Err(_) => 1,
                };

                let _ = weak.update(cx, |this, cx| {
                    let Some(file_ix) = this
                        .open_files
                        .iter()
                        .position(|f| f.id.as_ref() == prompt_tab_id.as_str())
                    else {
                        return;
                    };
                    this.open_files[file_ix].reload_prompt_pending = false;
                    this.open_files[file_ix].pending_reload = false;
                    if answer == 0 {
                        // 重新加载：丢弃本地修改，采用磁盘内容与编码。
                        this.open_files[file_ix].original_content = prompt_content.clone();
                        this.open_files[file_ix].encoding = encoding;
                        this.open_files[file_ix].remote_stamp = prompt_stamp;
                        this.open_files[file_ix].dirty = false;
                        this.open_files[file_ix].editor_state.update(cx, |state, cx| {
                            state.set_text(prompt_content.clone(), cx);
                        });
                        if let Some(live) = this.open_files[file_ix].live() {
                            live.update(cx, |view, cx| {
                                view.set_text(&prompt_content, cx);
                            });
                        }
                        if let Some(ref ssh_config) = this.open_files[file_ix].ssh_config {
                            crate::file_manager::file_tree_cache::RemoteFileTreeCache::global()
                                .lock()
                                .insert_file_content(
                                    ssh_config,
                                    std::path::Path::new(&prompt_path),
                                    prompt_content.clone(),
                                    encoding,
                                    true,
                                );
                        }
                        this.tab_bar.update(cx, |tab_bar, cx| {
                            tab_bar.modify_tab(prompt_tab_id.as_str(), |tab| {
                                tab.is_modified = false
                            }, cx);
                        });
                    }
                    // 「保留我的修改」：维持现状（脏标记 + 旧基线），下次保存覆盖磁盘。
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// 任一标签页的确认弹窗（关闭确认 / 重载确认）是否已打开。
    fn any_prompt_pending(&self) -> bool {
        self.open_files
            .iter()
            .any(|f| f.close_prompt_pending || f.reload_prompt_pending || f.save_conflict_pending)
    }

    fn watch_file(path: &Path, cx: &mut Context<Self>) {
        cx.watch_path(path);
    }

    fn watch_remote_file(
        path: &Path,
        fs: Arc<dyn crate::file_manager::FileSystem>,
        cx: &mut Context<Self>,
    ) {
        cx.watch_remote_path(path, fs);
    }

    fn unwatch_file(path: &Path, cx: &mut Context<Self>) {
        cx.unwatch_path(path);
    }

    fn unwatch_remote_file(
        path: &Path,
        ssh_config: &crate::ssh::SshConnectionConfig,
        cx: &mut Context<Self>,
    ) {
        // unwatch 需要与 watch 同一台服务器的 fs 才能定位到引用计数
        let fs: Arc<dyn crate::file_manager::FileSystem> = Arc::new(
            crate::file_manager::filesystem::RemoteFileSystem::new(ssh_config.clone()),
        );
        cx.unwatch_remote_path(path, &fs);
    }

    fn unwatch_all_files(&mut self, cx: &mut Context<Self>) {
        // 按路径去重，并把 ssh_config 一并带走：远程文件需要自己的服务器 key
        // 才能定位到 watch 引用计数（同一编辑器可打开多台主机的文件）。
        let mut paths: Vec<(PathBuf, Option<crate::ssh::SshConnectionConfig>)> = Vec::new();
        for f in &self.open_files {
            if f.log().is_some() || f.problems().is_some() {
                continue;
            }
            let path = PathBuf::from(&f.path);
            if !paths.iter().any(|(p, _)| p == &path) {
                paths.push((path, f.ssh_config.clone()));
            }
        }
        for (path, ssh_config) in paths {
            match ssh_config {
                Some(config) => Self::unwatch_remote_file(&path, &config, cx),
                None => Self::unwatch_file(&path, cx),
            }
        }
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        // 标签全部销毁前收起补全：`CompletionState` 是 Editor 级别的，
        // 不清会留下一个指向已释放 InputState 的可见菜单。
        if let Some(editor) = self.active_text_editor(cx) {
            self.completion.hide_in(&editor, cx);
        } else {
            self.completion.hide();
        }
        self.unwatch_all_files(cx);
        self.open_files.clear();
        self.active_file_id = None;
        self.code_action_menu = None;
        self._code_action_menu_subscription = None;
        self.code_action_menu_position = None;
        self.code_action_restore_focus = false;
        self.problems_stamp = None;
        self.stop_goto_link_probe();
        self.preview_file_id = None;
        self.loading_gens.clear();
        self.editor_state_subscriptions.clear();
        // 挂起表里存的是 tab id，标签都没了就没有意义。清掉后，重新打开的
        // 同一路径（id 相同）会自己发起探测，而不是命中 `start_lsp_for_tab`
        // 的「已有探测在飞」早退、把接入托付给一次属于旧标签的回调。
        // 根探测已按目录去重（见 `remote_project_root`），重复发起不会多打一趟。
        self.pending_root_attach.clear();
        self.tab_bar.update(cx, |tab_bar, cx| {
            tab_bar.clear_tabs(cx);
        });
        cx.notify();
    }

    fn begin_load(&mut self, tab_id: &str) -> u64 {
        self.next_load_generation = self.next_load_generation.wrapping_add(1);
        let load_gen = self.next_load_generation;
        self.loading_gens.insert(tab_id.to_string(), load_gen);
        load_gen
    }

    fn is_load_current(&self, tab_id: &str, load_gen: u64) -> bool {
        self.loading_gens.get(tab_id).copied() == Some(load_gen)
    }

    pub fn is_dragging(&self) -> bool {
        self.resize_drag_x.is_some()
    }

    pub fn start_resize(&mut self, pos: Pixels) {
        self.resize_drag_x = Some(pos);
    }

    pub fn update_resize(&mut self, pos: Pixels) {
        if let Some(start) = self.resize_drag_x {
            let delta: f32 = (pos - start).into();
            // 上限与窗口跟随一致：拖拽也不能把主区挤出窗口（固定 px 为硬约束）。
            let max_w = self.window_follow_limit.max(EDITOR_MIN_WIDTH);
            self.width = (self.width + delta).clamp(EDITOR_MIN_WIDTH, max_w);
            self.resize_drag_x = Some(pos);
        }
    }

    pub fn end_resize(&mut self) {
        self.resize_drag_x = None;
    }

    /// 窗口宽度跟随：窗口每变化 1px，编辑器跟 `EDITOR_WINDOW_FOLLOW_RATIO`。
    /// 调用方保证非拖拽态（拖拽中分割线必须与鼠标 1:1，窗口增量只更新基线，
    /// 松手不结算，避免弹跳）。首帧（基线为 0）只记录不跟随。
    /// 上限 `window_follow_limit`（窗口宽 − 侧边栏占位 − 主区最小宽）保证
    /// 跟随不会把主区挤出窗口。
    fn apply_window_follow(&mut self, win_w: f32) {
        if self.last_window_width > 0.0 && !self.collapsed {
            let dw = win_w - self.last_window_width;
            if dw.abs() > 0.5 {
                let max_w = self.window_follow_limit.max(EDITOR_MIN_WIDTH);
                self.width =
                    (self.width + dw * EDITOR_WINDOW_FOLLOW_RATIO).clamp(EDITOR_MIN_WIDTH, max_w);
            }
        }
        self.last_window_width = win_w;
    }

    /// 由 AppWindow 每帧下发窗口跟随的宽度上限（窗口宽 − 侧边栏占位 −
    /// 主区最小宽）。仅用于钳制窗口跟随，不影响拖拽/最小宽度语义。
    pub fn set_window_follow_limit(&mut self, limit: f32) {
        self.window_follow_limit = limit;
    }

    /// 由 AppWindow 每帧下发「可用宽度」（窗口宽 − 侧边栏占位）。
    /// 仅用于首次打开文件时的默认宽度（与终端区域平分），见
    /// [`Self::apply_open_split_width`]。
    pub fn set_available_width(&mut self, available: f32) {
        self.available_width = available;
    }

    pub fn set_paddings(&mut self, content_left: f32, content_bottom: f32, cx: &mut Context<Self>) {
        if (self.content_left_padding - content_left).abs() > 0.5
            || (self.content_bottom_padding - content_bottom).abs() > 0.5
        {
            self.content_left_padding = content_left;
            self.content_bottom_padding = content_bottom;
            cx.notify();
        }
    }

    /// 切换 Vim 模式。与 Zed 的 `vim::ToggleVimMode` 一致：状态栏徽章可点，
    /// 键位也可绑定 `editor_panel::ToggleVim`。Linux 默认关闭，但用户不必手改
    /// settings.json。
    fn toggle_vim(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if cx.try_global::<crate::settings::SettingsStore>().is_none() {
            return;
        }
        let enabled = crate::editor::vim::enabled(cx);
        crate::settings::SettingsStore::update_user(cx, |content| {
            content.vim.enabled = !enabled;
        });
        // `settings::observe` 在正常启动路径也会做这两件事；这里显式调用是为了
        // 组件测试/嵌入式渲染没有注册 observe 时也能立刻生效。
        crate::keymap::reload(cx);
        crate::editor::vim::disable_all(cx);
        cx.notify();
    }

    /// `:`：打开 Vim Ex 命令行。
    fn open_ex_command(&mut self, _: &ExCommandLine, window: &mut Window, cx: &mut Context<Self>) {
        if self.ex_command_panel.take().is_some() {
            // 理论上焦点在命令行里时 `:` 会输入字符而不是再次派发 action；
            // 保留这个兜底，避免状态卡住。
            if let Some(editor) = self.active_text_editor(cx) {
                editor.read(cx).focus_handle.clone().focus(window, cx);
            }
            cx.notify();
            return;
        }
        let Some(editor) = self.active_text_editor(cx) else {
            return;
        };
        let visual = editor.read(cx).vim.as_ref().is_some_and(|vim| {
            matches!(
                vim.mode,
                crate::editor::vim::VimMode::Visual | crate::editor::vim::VimMode::VisualLine
            )
        });
        // `2:` 这类前缀不应把计数留到命令执行后的下一次移动。
        editor.update(cx, |state, cx| {
            if let Some(vim) = state.vim.as_mut() {
                vim.clear_pending();
            }
            cx.notify();
        });
        self.completion.hide_in(&editor, cx);
        let panel = ex_command::ExCommandPanel::new(cx.entity().downgrade(), window, cx);
        if visual {
            panel.update(cx, |panel, cx| panel.set_input("'<,'>", window, cx));
        }
        panel.update(cx, |panel, cx| panel.focus(window, cx));
        self.ex_command_panel = Some(panel);
        cx.notify();
    }

    /// 关闭 `:` 面板并把焦点还给编辑区。
    pub(crate) fn close_ex_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ex_command_panel.take();
        if let Some(editor) = self.active_text_editor(cx) {
            // 从 Visual 进入 `:` 时，命令执行/取消后都应回到 Normal。
            editor.update(cx, |state, cx| {
                if let Some(vim) = state.vim.as_ref() {
                    let was_visual = matches!(
                        vim.mode,
                        crate::editor::vim::VimMode::Visual
                            | crate::editor::vim::VimMode::VisualLine
                    );
                    if was_visual {
                        let cursor = state.cursor();
                        state.selected_range = (cursor..cursor).into();
                    }
                }
                if state.vim.is_some() {
                    state.vim_switch_mode(crate::editor::vim::VimMode::Normal, cx);
                }
            });
            editor.read(cx).focus_handle.clone().focus(window, cx);
        }
        cx.notify();
    }

    // Ex 命令执行引擎已拆分至独立子模块 `src/editor/ex_exec.rs`。


    /// cmd-l / ctrl-g：切换「跳转到行」悬浮面板。
    fn toggle_goto_line(&mut self, _: &GotoLine, window: &mut Window, cx: &mut Context<Self>) {
        // 面板已开（或当前不是文本编辑器）→ 关闭并把焦点还给编辑器
        let active_editor = self.active_text_editor(cx);
        if let Some(panel) = self.goto_line_panel.take() {
            if let Some(editor) = active_editor {
                editor.read(cx).focus_handle.clone().focus(window, cx);
            } else {
                panel
                    .read(cx)
                    .input
                    .read(cx)
                    .focus_handle
                    .clone()
                    .focus(window, cx);
            }
            cx.notify();
            return;
        }
        let Some(editor) = active_editor else {
            return;
        };
        let handle = self.window_handle.unwrap_or_else(|| window.window_handle());
        let panel = goto_line::GotoLinePanel::new(editor, handle, window, cx);
        panel.update(cx, |p, cx| p.focus(window, cx));
        self.goto_line_panel = Some(panel);
        cx.notify();
    }

    // LSP 语义交互与服务器管理已拆分至 `src/editor/lsp_ops.rs`。
    // 底部状态栏与快捷切换菜单已拆分至 `src/editor/status_bar.rs`。

    /// 测试用：取某个已打开文件的光标位置（0 基行列）。
    #[cfg(test)]
    pub(crate) fn cursor_position_of_open_path(
        &self,
        path: &std::path::Path,
        cx: &App,
    ) -> Option<(usize, usize)> {
        let want = path.to_string_lossy();
        let file = self.open_files.iter().find(|f| f.path == want)?;
        let pos = file.editor_state.read(cx).cursor_position();
        Some((pos.line as usize, pos.character as usize))
    }

    /// 测试用：跳转之后**键盘焦点**有没有落在这个路径的编辑器上。
    ///
    /// 为什么单独立一条：`cursor_position_of_open_path` 那种断言（选区落在
    /// 目标行列）本来就有，却仍然漏掉了用户报的缺陷——选区设了也没用，
    /// **绘制与按键都以 focus 为门**，界面上看到的就是「只打开了文件」。
    #[cfg(test)]
    pub(crate) fn is_text_editor_of_path_focused(
        &self,
        path: &std::path::Path,
        window: &Window,
        cx: &App,
    ) -> bool {
        let want = path.to_string_lossy();
        self.open_files
            .iter()
            .find(|f| f.path == want)
            .filter(|f| {
                f.diff().is_none()
                    && f.image().is_none()
                    && f.live().is_none()
                    && f.log().is_none()
                    && f.problems().is_none()
            })
            .is_some_and(|f| f.editor_state.read(cx).focus_handle.is_focused(window))
    }

    /// 当前激活 tab 对应的文本编辑器（diff/图片/实时 md 返回 None）。
    pub(crate) fn active_text_editor(&self, _cx: &App) -> Option<Entity<InputState>> {
        let active_id = self.active_file_id.as_ref()?;
        let file = self.open_files.iter().find(|f| f.id == *active_id)?;
        if file.diff().is_some()
            || file.image().is_some()
            || file.live().is_some()
            || file.log().is_some()
            || file.problems().is_some()
        {
            return None;
        }
        Some(file.editor_state.clone())
    }

    pub fn set_tab_bar_pad_animation(
        &mut self,
        epoch: u32,
        start: f32,
        end: f32,
        duration_ms: u64,
        cx: &mut Context<Self>,
    ) {
        if self.tab_bar_pad_epoch != epoch
            || (self.tab_bar_pad_start - start).abs() > 0.5
            || (self.tab_bar_pad_end - end).abs() > 0.5
            || self.tab_bar_pad_duration_ms != duration_ms
        {
            self.tab_bar_pad_epoch = epoch;
            self.tab_bar_pad_start = start;
            self.tab_bar_pad_end = end;
            self.tab_bar_pad_duration_ms = duration_ms;
            cx.notify();
        }
    }

    /// 侧栏文件树的根（= 终端 cwd），即用户眼里的「工作区」。
    ///
    /// 只用于给相对图片引用兜底（见 [`Self::md_image_roots`]）：拿不到
    /// （未绑定窗口 / 没有文件树 / 远端树）就返回 `None`，行为与以前一致。
    fn sidebar_workspace_root(&self, cx: &mut App) -> Option<std::path::PathBuf> {
        if let Some(root) = &self.restore_workspace_root {
            return root.clone();
        }
        // 直接读侧边栏弱引用，不经由 `app_window.read(cx)`，
        // 彻底避免在 `AppWindow::update` 租约期间触发 double-lease panic。
        let sidebar = self.sidebar.as_ref()?.upgrade()?;
        let tree = sidebar.read(cx).file_tree_view()?;
        let tree = tree.read(cx);
        // 远端树根是本机看不见的路径，拿它当本地基准只会读不到文件。
        tree.is_local().then(|| tree.root_path().to_path_buf())
    }

    pub fn notify_app_window(&self, cx: &mut App) {
        let Some(aw) = &self.app_window else {
            return;
        };
        let aw = aw.clone();
        // 必须延后到当前 effect cycle 结束时再会签 AppWindow：编辑器状态恢复
        // 由 `AppWindow::update` 里的 `on_file_tree_switched` 发起，此时 AppWindow
        // 仍处于 update lease 中。恢复路径会把文件切换交给 `switch_to_file`，
        // 收起状态下它会 `expand_editor` 并走到这里；同步 `update` AppWindow
        // 会触发 gpui 的 double-lease panic（切标签页组直接崩溃）。
        cx.defer(move |cx| {
            aw.update(cx, |_, cx| cx.notify()).ok();
        });
    }

    pub fn show_notification(
        &self,
        message: impl Into<gpui::SharedString>,
        kind: crate::components::notification::NotificationKind,
        cx: &mut App,
    ) {
        let Some(aw) = &self.app_window else {
            return;
        };
        let aw = aw.clone();
        let message: gpui::SharedString = message.into();
        // 与 `notify_app_window` 同理：编辑器方法可能在 `AppWindow::update`
        // 租约内被调用（如恢复文件树时打开失败），同步 `aw.update` 会触发
        // double-lease panic。
        cx.defer(move |cx| {
            aw.update(cx, |this, cx| {
                this.show_notification(message, kind, cx);
            })
            .ok();
        });
    }

    fn setup_tab_bar_handlers(&mut self, cx: &mut Context<Self>) {
        let editor = cx.entity();
        self.tab_bar.update(cx, |tab_bar, _cx| {
            tab_bar.on_tab_click({
                let editor = editor.clone();
                move |tab_id, window, cx| {
                    let id = tab_id.to_string();
                    editor.update(cx, |_, cx| {
                        cx.defer_in(window, move |this, _window, cx| {
                            this.switch_to_file(&id, cx);
                        });
                    });
                }
            });

            tab_bar.on_tab_close({
                let editor = editor.clone();
                move |tab_id, window, cx| {
                    let id = tab_id.to_string();
                    editor.update(cx, |_, cx| {
                        cx.defer_in(window, move |this, window, cx| {
                            this.close_file(&id, window, cx);
                        });
                    });
                }
            });

            tab_bar.on_tab_reorder({
                let editor = editor.clone();
                move |dragged, to_index, cx| {
                    editor.update(cx, |this, cx| {
                        this.handle_tab_reorder(dragged, to_index, cx);
                    });
                }
            });

            tab_bar.on_context_menu({
                let tabs = self.tab_bar.clone();
                move |tab_id, menu, _window, _cx| {
                    // 记录本次右键的 tab：ContextMenu 包装器在 window 层先收到
                    // 右键并 stop_propagation，行内 Right 监听器收不到事件，
                    // 构建闭包是唯一可靠的记录点（defer 一帧后执行，无竞态）。
                    tabs.update(_cx, |bar, _| {
                        bar.set_context_menu_tab(tab_id.clone());
                    });
                    menu.menu("关闭", Box::new(CloseTab))
                        .menu("关闭其他标签页", Box::new(CloseOtherTabs))
                        .menu("关闭左侧标签页", Box::new(CloseLeftTabs))
                        .menu("关闭右侧标签页", Box::new(CloseRightTabs))
                        .menu("关闭所有标签页", Box::new(CloseAllTabs))
                }
            });
        });
    }
}

// 测试用：关掉 LSP 接入（见 `Editor::start_lsp_for_tab`）。
// 用 `//` 而不是 `///`：下面是宏调用，rustdoc 不收宏调用的文档注释。
#[cfg(test)]
thread_local! {
    pub(crate) static TEST_DISABLE_LSP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 测试用：在闭包内关掉 LSP 接入。
///
/// 打开文件会尝试连接语言服务器，而那条路径用 `smol::spawn`（全局执行器，
/// 真实线程）——gpui 的 `TestScheduler` 会因此判定测试非确定性并 abort
/// 整个二进制。跳转/打开类测试不关心 LSP，关掉即可。
#[cfg(test)]
pub(crate) fn with_lsp_disabled<R>(f: impl FnOnce() -> R) -> R {
    TEST_DISABLE_LSP.with(|flag| {
        let prev = flag.replace(true);
        let out = f();
        flag.set(prev);
        out
    })
}

/// 跳转历史里的一项：从哪个文件的哪个偏移跳出去的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NavLocation {
    /// 标签 id（`EditorFile::id`）。
    pub tab_id: String,
    /// 跳转发生时的光标字节偏移。
    pub offset: usize,
}

/// 跳转历史的容量上限。
///
/// 不设上限的话长时间使用会无限增长（每次跳转都压栈）。100 条足够覆盖
/// 任何真实的「往回翻」需求，与多数编辑器的默认值同量级。
pub(crate) const NAV_HISTORY_LIMIT: usize = 100;

/// 跳转种类（四个动作只有请求方法不同）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LspGotoKind {
    Definition,
    Declaration,
    TypeDefinition,
    Implementation,
}

/// 发起跳转的那个会话的归属，在**发请求之前**捕获。
///
/// 结果是在 `cx.spawn_in` 里 await 之后才回到 UI 线程的，那时用户可能已经
/// 切了标签。若到那时再问 `active_lsp_session()`，拿到的是**新标签**的会话，
/// 两处会错：
/// - 跨文件时按错的归属开文件——远端结果去本机磁盘上找一个不存在的路径
///   （表现为「跳了但什么也没发生」），本地结果反过来去开一个远程标签；
/// - 同文件判定比的是新标签的 uri，跨标签的跳转会被误判成原地跳。
///
/// 所以归属必须随请求一起走，不能事后重问。
#[derive(Debug, Clone)]
struct LspJumpOrigin {
    uri: lsp_types::Url,
    ssh_config: Option<crate::ssh::SshConnectionConfig>,
    /// 发起跳转的会话挂在哪个项目根上（= 它的 `ServerKey.root`）。
    ///
    /// 跳转的落点常常在**那个工作区里**而不在当前文件目录下（typeshed 存根、
    /// registry 里的依赖源码）。目标文件因此要挂回同一个根，否则会在落点旁边
    /// 另起一个服务器（见 [`Editor::lsp_jump_roots`]）。
    ///
    /// `None` = 会话还没连上（`connect` 之后才有根），退回按路径自己算。
    root: Option<PathBuf>,
    /// 发起请求时活动标签的 id。
    ///
    /// 「同文件原地跳」必须落回**这个**标签：`same_file` 是用上面的 uri 算
    /// 的，而用户在等待响应期间可以切走。没有它就只能跳当前活动标签，光标
    /// 会进错文件（`uri` 无法反查出标签：同一文件在远端/本地、或两个文件树
    /// 分组里可以有多个 id）。
    tab_id: Option<SharedString>,
}

/// [`Editor::lsp_jump_roots`] 的键：目标文件路径 + 它所在的主机（本地为 `None`）。
///
/// 主机必须在键里：同一个绝对路径（`/srv/app/main.py`）在两台主机上是两个
/// 文件，各自的服务器也是两个进程。这与 `ServerKey` 用
/// `(root, language, 主机)` 认身份是同一个理由。
/// LSP 跳转根表的键：`(文件路径, 服务器身份)`。
///
/// 服务器身份是 `(host, port, username)` 而不是整份 `SshConnectionConfig`
/// ——昵称、超时、端口转发不改变「连到哪台机器」，同一个文件经不同认证方式
/// 打开时应当命中同一条记录（见 [`lsp_jump_root_key`]）。
pub(crate) type LspJumpRootKey = (String, Option<(String, u16, String)>);

pub(crate) fn lsp_jump_root_key(
    path: &str,
    ssh: Option<&crate::ssh::SshConnectionConfig>,
) -> LspJumpRootKey {
    (
        path.to_string(),
        ssh.map(|c| (c.host.clone(), c.port, c.username.clone())),
    )
}

/// LSP 跳转该怎么做（纯决策，便于单测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LspJumpAction {
    /// 目标就是当前文件：原地跳。
    JumpInPlace { position: lsp_types::Position },
    /// 目标在别的文件（或尚未打开）：打开它并定位。
    OpenFile {
        path: PathBuf,
        position: lsp_types::Position,
    },
    /// 无法处理（非 `file://` uri）。
    Ignore,
}

/// 把当前行范围内重叠的诊断转回 LSP 形态，作为 `codeAction` 的上下文。
///
/// 服务器（尤其 rust-analyzer / clangd）常依赖 `context.diagnostics` 才能
/// 给出针对性的快速修复（例如「补上缺失的 trait import」）。内部诊断只
/// 保存 UI 需要的字段，这里按位置、严重级别、来源与消息还原最小必要信息；
/// 诊断集合里没有的其他字段（code/data）无法还原，保持缺省。
fn code_action_context_diagnostics(
    text: &ropey::Rope,
    diagnostics: &crate::editor::syntax::DiagnosticSet,
    line_range: std::ops::Range<usize>,
) -> Vec<lsp_types::Diagnostic> {
    use crate::editor::syntax::DiagnosticSeverity;

    diagnostics
        .items()
        .iter()
        .filter(|d| d.range.start <= line_range.end && d.range.end >= line_range.start)
        .map(|d| lsp_types::Diagnostic {
            range: lsp_types::Range::new(
                crate::editor::lsp::features::offset_to_position(text, d.range.start),
                crate::editor::lsp::features::offset_to_position(text, d.range.end),
            ),
            severity: Some(match d.severity {
                DiagnosticSeverity::Error => lsp_types::DiagnosticSeverity::ERROR,
                DiagnosticSeverity::Warning => lsp_types::DiagnosticSeverity::WARNING,
                DiagnosticSeverity::Info => lsp_types::DiagnosticSeverity::INFORMATION,
                DiagnosticSeverity::Hint => lsp_types::DiagnosticSeverity::HINT,
            }),
            source: d.source.clone(),
            message: d.message.clone(),
            ..Default::default()
        })
        .collect()
}

/// 由 `Location` 与「是否当前文件」决定跳转动作。
///
/// 对照 Zed 的 `go_to_definition_of_kind`：它拿到 `Location` 后一律打开目标
/// buffer 再选中区间，**不区分**同文件/跨文件。这里区分只是为了省一次
/// 「打开」往返，语义等价。
///
/// 之所以抽成纯函数：跨文件跳转的失败模式（旧实现直接 return）在真实
/// 绘制/文件系统环境里很难断言，而这个决策本身就是唯一的分支点。
///
/// 位置保留 LSP 原始的 0 基 `Position`：它的 `character` 是 UTF-16 code
/// unit，不能直接交给按 Unicode char 计列的 `jump_to_line_col`。真正的
/// 字节 offset 在目标文本可用后由 `position_to_offset` 换算。
pub(crate) fn lsp_location_action(
    location: &lsp_types::Location,
    same_file: bool,
) -> LspJumpAction {
    let position = location.range.start;

    if same_file {
        return LspJumpAction::JumpInPlace { position };
    }
    match crate::editor::lsp::client::uri_to_path(&location.uri) {
        Some(path) => LspJumpAction::OpenFile { path, position },
        None => LspJumpAction::Ignore,
    }
}

/// Cmd+Click 跳定义的触发条件（纯判定，便于单测）。
///
/// 照抄 VSCode `gotoSymbol/browser/link/clickLinkGesture.ts` 的三条守卫：
/// 左键、单次按下（对应它的 `event.detail <= 1`——双击/三击各有语义）、
/// 触发键在**按下那一刻**就按住（它记 `_hasTriggerModifierOnMouseDown`，
/// 避免拖选途中按下修饰键把选区当成一次跳转）。
///
/// macOS 的触发键是 Cmd、其余平台是 Ctrl，这正是
/// [`gpui::Modifiers::secondary`] 的语义。VSCode 默认
/// `editor.multiCursorModifier: "alt"`，把 Cmd/Ctrl 让给了跳转（实测其
/// 安装包里的默认值也是 `"altKey"`）。
pub(crate) fn is_goto_definition_click(event: &gpui::MouseDownEvent) -> bool {
    event.button == gpui::MouseButton::Left
        && crate::keymap::is_secondary(&event.modifiers)
        && event.click_count <= 1
}

pub(crate) fn guess_language_from_extension(path: &Path) -> String {
    // Makefile 通常没有扩展名：按文件名匹配（Makefile / GNUmakefile / BSDmakefile）。
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let lower = name.to_ascii_lowercase();
        if lower == "makefile"
            || lower == "gnumakefile"
            || lower == "bsdmakefile"
            || lower == "makefile.am"
            || lower == "makefile.in"
        {
            return "make".to_string();
        }
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| match ext {
            "mk" | "mak" | "make" => "make",
            "rs" => "rust",
            "js" | "jsx" => "javascript",
            "ts" => "typescript",
            "tsx" => "tsx",
            "json" => "json",
            // `.pyi` 是 Python 的**类型声明存根**（typeshed / stub 包），
            // 语法就是 Python，`List[int]` 这类跳转的落点正是它。
            // 原来只认 `py`，于是点开一个存根得到 `text`：高亮没了、`#`
            // 注释切换没了、LSP 也不接（`text` 不在语言表里，没有候选服务器，
            // chip 都不出现）——用户看到的「跳到了 .pyi
            // 但编辑器不认这个文件」就是这一条。语言 id 保持 `python`
            // （与 pyright/basedpyright 的 `didOpen` 口径一致，它们把存根
            // 也当 python 文档处理）。
            "py" | "pyi" => "python",
            "go" => "go",
            "cpp" | "cc" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "h++" | "inl" | "ipp" | "tpp"
            | "ixx" | "cppm" | "ino" | "C" => "cpp",
            "cu" | "cuh" | "CU" | "CUH" => "cuda",
            "c" | "h" => "c",
            "asm" | "s" | "S" | "nasm" => "asm",
            "html" | "htm" | "vue" | "svelte" => "html",
            "css" | "scss" | "sass" => "css",
            "md" | "markdown" => "markdown",
            "sh" | "bash" | "zsh" => "bash",
            "toml" => "toml",
            "yaml" | "yml" => "yaml",
            "xml" => "xml",
            // 暂无高亮查询的语言统一回落 plain，避免存下无配置的非规范 id
            //（"sql"/"ruby"/"swift"/"php"/"perl"/"groovy" 会使高亮静默为空
            // 且状态栏需二次回落）。后续补 query 时再把对应分支改回规范 id。
            "java" => "java",
            "kt" | "kts" => "kotlin",
            "lua" => "lua",
            "zig" => "zig",
            _ => "text",
        })
        .unwrap_or("text")
        .to_string()
}


mod file_ops;
mod render;
#[path = "../ex_exec.rs"]
mod ex_exec;
#[path = "../lsp_ops.rs"]
mod lsp_ops;
#[path = "../status_bar.rs"]
mod status_bar;
#[cfg(test)]
mod tests;

pub(crate) use file_ops::{is_rename_rejection, save_text_to_file};
#[allow(unused_imports)]
use file_ops::*;
#[allow(unused_imports)]
use render::*;
#[cfg(test)]
pub(crate) use status_bar::{LspChipTone, lsp_chip_content, lsp_chip_shows_lamp};
