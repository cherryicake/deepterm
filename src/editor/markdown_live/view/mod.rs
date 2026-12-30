//! [`LiveMarkdownView`]: the Obsidian-style live-preview markdown editor
//! entity. Owns a [`LiveBuffer`] (single truth), plans rows with reveal,
//! and renders decorations + [`LiveLine`](super::element::LiveLine) text.
//!
//! Rewritten for deepterm's GPUI fork; interaction semantics ported from
//! guise `markdown/editor.rs` (`on_key`/`on_mouse_down`/checkbox/link).

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    Animation, AnimationExt, App, ClickEvent, ClipboardEntry, ClipboardItem, Context, Entity,
    EntityInputHandler, EventEmitter, ExternalPaths, FocusHandle, Focusable, Hsla,
    InteractiveElement, IntoElement, KeyContext, KeyDownEvent, MouseButton, MouseDownEvent,
    ParentElement, Pixels, Render, ScrollHandle, ShapedLine, SharedString,
    StatefulInteractiveElement, Styled, StyledText, Subscription, TextAlign, TextRun,
    UTF16Selection, WeakEntity, Window, div, px, rems, svg,
};

use crate::assets::Icon;
use crate::components::input::{
    RopeExt as _,
    blink_cursor::{BlinkCursor, CURSOR_WIDTH},
    cursor::CursorShape,
    search::{SearchPanel, SearchTarget},
};
use crate::components::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use crate::editor::image_viewer::is_image_file;
use crate::editor::markdown::{Copy, MarkdownStyle, SelectAll, list_bullet};
use crate::editor::markdown_element::MarkdownElementBuilder;
use crate::editor::markdown_live::block::{
    Block, split_table_row, table_cell_spans, table_delimiter_cols,
};
use crate::editor::markdown_live::buffer::LiveBuffer;
use crate::editor::markdown_live::element::{
    LiveColors, LiveLine, apply_find_marks, apply_selection, apply_task_done, row_base_style,
    runs_for_row, visual_caret_metrics,
};
use crate::editor::markdown_live::emoji;
use crate::editor::markdown_live::export;
use crate::editor::markdown_live::format::{insert_link, toggle_wrap};
use crate::editor::markdown_live::highlight::HighlightCache;
use crate::editor::markdown_live::html::{self, Align, HBlock, HImage, HInline, HLength};
use crate::editor::markdown_live::image_resize::{self, Width as ImageWidth};
use crate::editor::markdown_live::images::{
    assets_dir_with_setting, format_extension, unique_file_name,
};
use crate::editor::markdown_live::inline;
#[cfg(test)]
use crate::editor::markdown_live::interactions::cell_content_cols;
use crate::editor::markdown_live::interactions::{
    OrderedCounter, SLASH_COMMANDS, backspace_marker, backspace_unwrap_link, classify_alone,
    exit_fence_block, fence_protected_backspace, fence_protected_delete, line_selection, list_cols,
    on_enter_block, on_tab, pos_of_offset, slash_items, slash_query_for, table_cell_at,
    table_cell_bounds, table_goto_cell, table_insert_row_below, table_last_row_line, table_nav,
    table_row_line, toggle_task, try_auto_close_fence_char, try_cjk_markdown_shortcut,
};
use crate::editor::markdown_live::layout::{
    RowKind, RowPlan, byte_for_col, col_for_byte, plan_cell, plan_cell_edit, src_for_vis,
    vis_for_src,
};
use crate::editor::markdown_live::links::{LinkTarget, Slugger, classify as classify_link};
use crate::editor::markdown_live::math_layout::{self, MathElement};
use crate::editor::markdown_live::mermaid::{
    MAX_DISPLAY_W, MermaidBody, MermaidColors, MermaidState, ZOOM_MAX, ZOOM_STEP, zoom_label,
    zoomed_size,
};
use crate::editor::markdown_live::model::{Line, Pos};
use crate::editor::markdown_live::paste;
use crate::editor::markdown_live::reveal::{
    CalloutKind, Classified, PlannedRow, Reveal, plan_range, refdefs_for_lines, reveal_set,
    strip_callout_prefix,
};
use crate::editor::markdown_live::scrollbar::{
    BAR_THICKNESS, ScrollBarMap, ScrollBarState, h_bar_strip, scroll_bar,
};
use crate::editor::markdown_live::suggest;
use crate::editor::markdown_live::table_render::{
    CELL_SLACK, SCROLL_BAR_ROOM, TABLE_FADE, TABLE_RADIUS, TableMetrics, column_min_width,
    column_widths, table_place,
};
use crate::editor::md_image::MAX_IMAGE_BYTES;
use crate::editor::vim::engine::{VimActions as _, VimHost};
use crate::editor::vim::vim_action_wrappers;
use crate::settings::{MarkdownContent, SettingsStore};
use crate::theme::ActiveTheme;
use ropey::Rope;

#[derive(Debug, Clone)]
pub enum LiveViewEvent {
    /// The document text changed. Carries only the new [`TextVersion`] — the
    /// text itself is fetched from the view on demand (`text()`), so a
    /// keystroke no longer pays a full-document `join` just to build an event
    /// nobody may consume. Subscribers that need the text (dirty check, save)
    /// read it explicitly; the shadow-`InputState` sync is debounced.
    Change {
        version: u64,
    },
    LinkClick(String),
}

/// 状态条字数缓存：`(text_version, selection, 非空白字符数, 行数, 选区字符数)`。
///
/// 键是 `(text_version, selection)`——文本或选区任一变化都要重算，其余情况
/// 直接命中。缓存的是统计结果而不是渲染产物，所以可以跨帧复用。
///
/// 非空白字数按**行**记账（[`StatCache::line_chars`]），击键只重算模型上报
/// 的脏行：全文档重算在 20k 行（约 25 万字符）上实测每击键 1.4 ms，比整帧
/// 其余工作还贵，而状态条只是显示一个字数。
#[derive(Debug, Clone)]
struct StatCache {
    version: u64,
    selection: Option<(Pos, Pos)>,
    /// 非空白字符数，`line_chars` 之和。
    chars: usize,
    selection_chars: Option<usize>,
    /// 每行的非空白字符数，与 `buffer.lines()` 同长。
    line_chars: Vec<u32>,
}

thread_local! {
    /// 已创建的 `LiveMarkdownView`（焦点句柄 + 弱引用），供 App 级击键
    /// 拦截器找到当前聚焦的 live 编辑器（vim `f`/`t`/`r` 的参数必须
    /// 在绑定解析前截住）。只存弱引用，避免阻止实体析构导致泄漏。
    static FOCUSED_LIVE_VIEWS: std::cell::RefCell<Vec<(FocusHandle, WeakEntity<LiveMarkdownView>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn register_live_for_intercept(handle: FocusHandle, weak: WeakEntity<LiveMarkdownView>) {
    FOCUSED_LIVE_VIEWS.with(|views| {
        let mut views = views.borrow_mut();
        views.retain(|(_, w)| w.upgrade().is_some());
        views.push((handle, weak));
    });
}

/// 当前持有键盘焦点的 live 编辑器（供 `components::input::state::init`
/// 的全局击键拦截器调用）。
pub(crate) fn focused_live_for_intercept(
    window: &mut Window,
    _cx: &mut App,
) -> Option<Entity<LiveMarkdownView>> {
    FOCUSED_LIVE_VIEWS.with(|views| {
        let mut views = views.borrow_mut();
        views.retain(|(_, weak)| weak.upgrade().is_some());
        views
            .iter()
            .find(|(handle, _)| handle.is_focused(window))
            .and_then(|(_, weak)| weak.upgrade())
    })
}

pub struct LiveMarkdownView {
    buffer: LiveBuffer,
    focus: FocusHandle,
    scroll: ScrollHandle,
    hl: HighlightCache,
    tab_size: usize,
    read_only: bool,
    placeholder: SharedString,
    selecting: bool,
    goal_x: Option<f32>,
    planned_version: u64,
    planned_key: (Pos, Option<(Pos, Pos)>, bool, bool, bool),
    /// Planned rows, one `Rc` per row. The per-row indirection is what makes
    /// incremental planning possible: re-planning a single row replaces one
    /// `Rc` instead of rebuilding (and re-allocating) the whole plan. The
    /// outer `Rc` lets `render` hold the plan while mutating `self`; because
    /// the previous frame's clone is dropped by then, `Rc::make_mut` is O(1)
    /// on the common path (it only copies the pointer table).
    planned: Rc<Vec<Rc<PlannedRow>>>,
    /// Per-row inputs the current `planned` was computed from, for the
    /// incremental diff: line text (compared by `Arc` pointer), block kind,
    /// and reveal flag. Cheap to keep (`lines × 8 B` for the pointer table)
    /// and turns a keystroke's re-plan into "the rows that actually changed".
    plan_input_lines: Vec<Line>,
    plan_input_blocks: Vec<Block>,
    plan_revealed: std::collections::BTreeSet<usize>,
    /// Reference definitions the current `planned` was built with, compared by
    /// value (refdefs are usually empty, so this is free) — a content change
    /// means link resolution changed and every row may need re-planning.
    plan_refs: HashMap<String, String>,
    /// Cursor-independent document geometry (grouping, buckets, ordered
    /// numbers, mermaid block list), cached by text version. See
    /// [`PlanGeometry`].
    planned_geometry: Rc<PlanGeometry>,
    planned_geometry_version: u64,
    /// Monotonic revision of `planned_geometry`. Bumped only when the geometry
    /// is actually rebuilt; a text-only edit keeps the same group list, so the
    /// O(groups) virtualization prefix/rates can be reused.
    geometry_revision: u64,
    /// `geometry_revision` the last `virtual_window` was built from.
    virt_geometry_revision: u64,
    /// P1: 按 text_version 缓存的文档分类结果（块类型 + 前置语法语言）。
    /// 只有文本变更才重算，纯光标移动时被 `plan_rows` 复用 —— 跳过两个
    /// O(n) 的分类/setext pass。
    planned_classified: Classified,
    planned_classified_version: u64,
    /// P1: 按 text_version 缓存的引用定义（`[label]: dest`）。同样是纯文本相关
    /// 且依赖 `planned_classified.blocks`，光标移动时复用 —— 跳过第三个 O(n)
    /// 的全文扫描。`Rc` 共享避免每次复用拷贝整表。
    planned_refs: Rc<HashMap<String, String>>,
    planned_refs_version: u64,
    copied_code_blocks: HashSet<usize>,
    /// 代码块「自动换行」按块开关（key = 围栏首行行号，同 `copied_code_blocks`）。
    code_wrap_blocks: HashSet<usize>,
    /// 代码块「显示行号」按块开关。
    code_line_numbers: HashSet<usize>,
    /// Mermaid 图渲染缓存 +「预览 | 源码」按钮状态（缓存键 = 块源码 + 主题指纹，
    /// 后台 + 防抖渲染；详见 `mermaid` 模块）。
    mermaid: MermaidState,
    /// 表格 / mermaid 卡片的横向滚动状态（`块首行 → 拖拽态 + 滚动位置`）。
    /// 滚动位置必须跨帧保持，所以存在视图上（见 `scrollbar` 模块）。
    h_scroll: ScrollBarMap,
    /// 编辑器自身的纵向滚动条状态（与代码编辑器同款，自绘常显）。
    v_scroll: Option<Entity<ScrollBarState>>,
    /// 窗口失活监听（惰性注册，见 [`Self::ensure_activation_observer`]）。
    activation_observer: Option<Subscription>,
    /// 「全宽显示」的块集合：表格/mermaid 卡片在 780px 窄栏里太挤时，
    /// 点卡片上的「全宽」按钮即可占据整个编辑器宽度（Typora 的宽表体验）。
    /// 键是块首行号（与 `h_scroll` 同款，文本编辑会让行号漂移，收帧时按
    /// 当前块集合裁剪）。
    wide_blocks: HashSet<usize>,
    /// 已折叠的标题行号集合（键为源码行号；收帧按当前标题集合裁剪，换文档清空）。
    folded_headings: HashSet<usize>,
    /// Bring the caret's row into view on the next render (set by every
    /// edit/move; consumed by the row-precise scroll in `render`).
    scroll_to_cursor: bool,
    /// The caret row's rect **from the last completed frame** (document space),
    /// as `(caret_line, text_version, doc_top, doc_bottom)`, kept across the
    /// per-frame `row_layouts` clear.
    ///
    /// `row_layouts` is emptied at the top of `render` and repopulated during
    /// paint, so it is always empty at the point the scroll decision is made.
    /// This field carries the previous frame's measurement forward, which is
    /// what lets the element-level `scroll_to_item` be skipped when the caret
    /// row is already visible (the common typing case).
    ///
    /// Both stamps matter: the text version catches an edit that reflowed the
    /// row, and the caret line catches a **cursor move**, which changes which
    /// row this rect describes without touching the text at all.
    caret_row_rect: Option<(usize, u64, f32, f32)>,
    /// 上一帧光标行的 `(line, doc_top, scroll_y)`，用于 `keep_caret_still`：
    /// 当同一光标行因块展开/收起导致 `doc_top` 漂移而用户未主动滚动时，
    /// 补偿滚动偏移使光标在屏幕上的 Y 坐标保持不动。
    caret_anchor: Option<(usize, f32, f32)>,
    /// Remaining post-layout correction passes for the current scroll request.
    /// Bounds `schedule_caret_scroll_correction` to
    /// [`CARET_SCROLL_CORRECTION_PASSES`] frames.
    caret_scroll_passes: u8,
    /// Source-line range per rendered row element (dead-zone hit fallback:
    /// clicks between/around rows map to the nearest element, then to a
    /// line within it via the recorded layouts).
    row_targets: Vec<(usize, usize)>,
    /// Last frame's per-line text layouts, recorded during `LiveLine`
    /// paint. Powers visual-row (soft-wrap) movement and the dead-zone
    /// click/drag fallbacks.
    row_layouts: std::collections::HashMap<usize, RowLayoutInfo>,
    /// 每格的帧内命中记录（键 = 源行号 + 格列，见 [`CellHit`]）：
    /// cell LiveLine 在 paint 时写入，`cell_div` 的元素级按下/移动监听
    /// 用它把窗口坐标映射回本格行列（spec #6 跨格拖拽）。
    cell_hits: std::collections::HashMap<(usize, usize), CellHit>,
    /// Fingerprint of the style inputs that bake colors into the highlight
    /// cache; a change (theme switch) clears it.
    hl_style_key: u64,
    blink: Entity<BlinkCursor>,
    cursor_shape: CursorShape,
    cursor_blink: bool,
    blink_on: bool,
    /// 光标四角弹簧动画状态（跨帧存活；光标行的 `LiveLine::paint` 每帧
    /// 只推进一次）。
    cursor_animator: crate::components::cursor_animation::CursorAnimator,
    /// Typora 风格大纲侧栏是否展开（`Cmd+Shift+O` / 状态条切换）。
    show_outline: bool,
    /// 本文档路径（编辑器传入）：图片粘贴/拖拽按 Typora 存入 `<stem>.assets/`。
    doc_path: Option<PathBuf>,
    /// 相对图片引用的兜底根（项目/工作区根，由近到远）。
    ///
    /// 文档目录始终是**第一**基准；这里只在文档目录找不到时兜底，
    /// 让 `docs/foo.md` 引用仓库根的 `assets/icon.png` 也能显示
    /// （VS Code 靠 `getWorkspaceFolder` 覆盖同一场景）。
    image_roots: Vec<PathBuf>,
    /// 源码模式（`Cmd+/` / 状态条切换）：全文档显示源码标记（Typora 源码模式）。
    show_source: bool,
    /// 文档级宽度：`true` = 全宽（所有行脱离 780px 阅读窄栏、占满编辑器宽度），
    /// `false` = 标宽。状态条「全宽」按钮切换，是**视图偏好**：
    /// 换文档（`set_text`）不重置，与 `show_source` / `show_outline` 一致。
    wide_doc: bool,
    /// Markdown 偏好（来自设置 `markdown.*`，可在状态条/快捷键切换）。
    focus_mode: bool,
    typewriter_mode: bool,
    heading_numbers: bool,
    selection_toolbar_enabled: bool,
    image_name_template: String,
    image_assets_dir: String,
    reading_width: f32,
    smart_punctuation: bool,
    /// 状态栏字数统计浮层开关（点击「共 N 字 · M 行」切换）。
    stats_popover_open: bool,
    /// 双击图片打开的大图预览 Lightbox：`(url, alt)`。
    lightbox_image: Option<(SharedString, SharedString)>,
    /// 代码块语言徽章下拉菜单（PopupMenu）。
    code_lang_menu: Option<Entity<PopupMenu>>,
    code_lang_menu_position: Option<gpui::Point<Pixels>>,
    code_lang_menu_subscription: Option<Subscription>,
    code_lang_menu_restore_focus: bool,
    /// 选区工具栏上次渲染的选区签名 `(text_version, start, end)`：只在选区
    /// 变化时补一帧，让工具栏位置基于刷新后的行布局计算。
    selection_toolbar_seen: Option<(u64, Pos, Pos)>,
    /// Slash 菜单高亮项；`slash_suppress` 为 Esc 忽略中的查询（内容变化即恢复）。
    slash_index: usize,
    slash_suppress: Option<String>,
    /// Slash 最近使用（最多 3 项，内存会话内有效；空查询时排在最前）。
    slash_recent: Vec<usize>,
    /// Slash 浮层上次渲染的签名 `(text_version, cursor_line)`：变化时补一帧，
    /// 让弹窗坐标基于最新一帧的 `row_layouts` 计算。
    slash_menu_seen: Option<(u64, usize)>,
    slash_scroll: ScrollHandle,
    /// 链接/图片/锚点路径补全：选中项、Esc 抑制键与查询依据（变化才重置选中）。
    suggest_index: usize,
    suggest_suppress: Option<String>,
    suggest_basis: Option<(usize, usize, String, suggest::SuggestMode)>,
    suggest_menu_seen: Option<(u64, usize)>,
    suggest_scroll: ScrollHandle,
    /// 代码编辑器同款 `SearchPanel`（`Cmd+F` 懒建）：匹配引擎、面板 UI、
    /// 跳转与替换逻辑全部复用，不再自实现（`SearchTarget` 桥接行列缓冲）。
    search_panel: Option<Entity<SearchPanel<LiveMarkdownView>>>,
    /// 已登记待同步的文本版本（`Some` = 防抖中）。避免连续击键起多个任务。
    search_sync_version: Option<u64>,
    _subscriptions: Vec<Subscription>,
    /// 行虚拟化（大文档）：每帧只建视口内 group 的元素，其余以占位撑高。
    /// group 粒度保证代码卡片/引用/表格不被拦腰截断；小文档走全量老路。
    /// 上一帧实测的 group 高（`scroll.bounds_for_item` 回填；跨帧保留，
    /// 缺失时用实测均值校准后的行数估算，绘制后逐帧自我修正）。
    group_heights: std::collections::HashMap<usize, f32>,
    /// 上一帧以图形态渲染的 Mermaid 块高度（`group_index -> dh`）。
    /// 后台异步渲染完成后，本帧 `virtual_window` 在重建 prefix 前即可感知
    /// 源码态→图态的高度跃变并同帧完成锚定补偿，消除 1 帧向上跳动。
    last_mermaid_image_h: HashMap<usize, f32>,
    heights_version: u64,
    /// Whether `virt_prefix` must be recomputed this frame. The prefix sum
    /// covers every group (O(groups)), so on an idle frame — a blink tick, or
    /// a scroll that did not move the window — the previous one is still
    /// exact and is reused. Set by anything that changes `group_heights` or
    /// the group list.
    prefix_dirty: bool,
    /// 上一帧视口宽：换行随宽度变化，变宽即清空 `group_heights`。
    last_vp_width: f32,
    /// 上一帧渲染的 group 窗口（含占位映射），供本帧回填实测高度。
    last_window: Option<(usize, usize)>,
    /// 上一帧窗口内每个 group 产生的滚动子项数（通常 1；源码态表格为行数）。
    /// 回填实测高度时按此切分 `bounds_for_item`，避免把高度记到错位的 group 上
    /// （错位会导致 prefix 跳变，是底部回滚上下抖动的主因之一）。
    last_window_counts: Vec<usize>,
    /// 本帧虚拟化几何（点击映射用；非虚拟化时为空）：前缀和、每 group
    /// 首末源码行、窗口下界、顶部占位占用的 child 序号偏移。
    virt_prefix: Vec<f32>,
    virt_group_lines: Vec<(usize, usize)>,
    virt_lo: usize,
    virt_hi: usize,
    virt_top_off: usize,
    /// `<details>` 折叠状态：键为 `(HTML 块源码哈希, details id)`，值为是否展开。
    /// 缺省取 `<details open>` 属性的值；不含行号，编辑别处导致行漂移不会重置。
    html_details: HashMap<(u64, usize), bool>,
    /// 图片拖拽缩放中的状态（拖动预览宽度 / 松手改写源文本）。
    image_resize: Option<ImageResizeState>,
    /// 状态条字数缓存：全文档字符统计每帧 O(n)，命中缓存后为 O(1)。
    stat_cache: Option<StatCache>,
    /// 已发出的 `Change` 对应的 `text_version`：`edit` 不再直接发射，
    /// 统一由 `after_edit`/`set_text` 按版本去重后发射，避免每键两次同步。
    emitted_version: u64,
    /// 文档级图片缓存（本地/远程解析 + 后台加载），与只读预览共用同一实现
    /// （`crate::editor::md_image::ImageCache`）。渲染路径只查缓存，首帧占位，
    /// 加载完 notify 重绘；本地文件 mtime/大小变化时自动失效。
    image_cache: Entity<crate::editor::md_image::ImageCache>,
    /// IME 组字区间（**字节**偏移，非 UTF-16）：组字期间文本恒等于该区间，
    /// 平台按 UTF-16 查询时经 [`Self::byte_to_utf16`] 换算。`None` = 无组字。
    ime_marked_range: Option<std::ops::Range<usize>>,
    /// 本帧是否已向 `Window` 注册 `EntityInputHandler`（`render` 每帧复位；
    /// 光标行每帧认领，其余行仅在未注册时兜底一次）。
    pub(crate) input_registered: bool,
    /// 本帧是否已注册统一的全局鼠标事件分发器（每帧只挂载 1 组 3 个监听，
    /// 替代每个可见 `LiveLine` 重复注册 3 个窗口级闭包）。
    pub(crate) mouse_registered: bool,
    /// 本帧非表格单元格 `LiveLine` 的屏幕命中几何（按 paint 顺序写入）。
    row_hits: Vec<RowHit>,
    /// Vim 状态：与代码编辑器共用 `crate::editor::vim::engine` 的共享引擎，
    /// 本视图只作为 [`VimHost`] 提供文本/选区/撤销等宿主原语。
    vim: Option<crate::editor::vim::VimState>,
    /// Insert 会话中用户真实键入的文本，供 `.` 重放。
    vim_insert_buffer: String,
    /// Insert 会话开始时模型光标对应的字节偏移。
    vim_insert_start: Option<usize>,
    /// `LiveBuffer` 文本的 `Rope` 镜像：共享引擎以字节偏移查询文本，
    /// 模型按行/字符列存储，因此这里维护一份按 `text_version` 同步的镜像。
    vim_text_cache: Rope,
    /// `vim_text_cache` 对应的 `LiveBuffer::text_version`。
    vim_text_version: u64,
    /// 测试探针：上帧 `(groups_total, groups_rendered, virtualized)`。
    #[cfg(test)]
    last_render_stats: (usize, usize, bool),
}

impl EventEmitter<LiveViewEvent> for LiveMarkdownView {}

impl LiveMarkdownView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self::with_text("", cx)
    }

    pub fn with_text(text: &str, cx: &mut Context<Self>) -> Self {
        let blink = cx.new(|_| BlinkCursor::new());
        let image_cache = cx.new(|_| crate::editor::md_image::ImageCache::new());
        let buffer = LiveBuffer::new(text);
        let vim = crate::editor::vim::initial_state(cx);
        let (vim_text_cache, vim_text_version) = if vim.is_some() {
            (Rope::from(buffer.text()), buffer.text_version())
        } else {
            (Rope::new(), u64::MAX)
        };
        let focus = cx.focus_handle();
        register_live_for_intercept(focus.clone(), cx.entity().downgrade());
        let vim_subscription = cx.observe_global::<SettingsStore>(|this, cx| {
            let mut changed = this.sync_vim_state(cx);
            if let Some(md) = cx
                .try_global::<SettingsStore>()
                .and_then(|s| s.get::<MarkdownContent>().cloned())
            {
                let next_width = md.reading_width.clamp(560.0, 1400.0);
                if (this.reading_width - next_width).abs() > 0.5 {
                    this.reading_width = next_width;
                    changed = true;
                }
                if this.smart_punctuation != md.smart_punctuation {
                    this.smart_punctuation = md.smart_punctuation;
                    changed = true;
                }
                if this.image_assets_dir != md.image_assets_dir {
                    this.image_assets_dir = md.image_assets_dir;
                    changed = true;
                }
                if this.image_name_template != md.image_name_template {
                    this.image_name_template = md.image_name_template;
                    changed = true;
                }
                if this.focus_mode != md.focus_mode {
                    this.focus_mode = md.focus_mode;
                    changed = true;
                }
                if this.typewriter_mode != md.typewriter_mode {
                    this.typewriter_mode = md.typewriter_mode;
                    changed = true;
                }
                if this.heading_numbers != md.heading_numbers {
                    this.heading_numbers = md.heading_numbers;
                    changed = true;
                }
                if this.selection_toolbar_enabled != md.selection_toolbar {
                    this.selection_toolbar_enabled = md.selection_toolbar;
                    changed = true;
                }
            }
            if changed {
                cx.notify();
            }
        });
        let _subscriptions = vec![
            cx.observe(&blink, |_, _, cx| cx.notify()),
            // 图片在后台加载完成时由缓存实体 notify，这里转发成整视图重绘。
            cx.observe(&image_cache, |_, _, cx| cx.notify()),
            vim_subscription,
        ];
        let md_settings = cx
            .try_global::<SettingsStore>()
            .and_then(|store| store.get::<MarkdownContent>().cloned())
            .unwrap_or_default();
        Self {
            buffer,
            focus,
            scroll: ScrollHandle::new(),
            hl: HighlightCache::new(),
            tab_size: 4,
            read_only: false,
            placeholder: SharedString::from(""),
            selecting: false,
            goal_x: None,
            planned_version: u64::MAX,
            planned_key: (Pos::default(), None, false, false, false),
            planned: Rc::new(Vec::new()),
            plan_input_lines: Vec::new(),
            plan_input_blocks: Vec::new(),
            plan_revealed: std::collections::BTreeSet::new(),
            plan_refs: HashMap::new(),
            planned_geometry: Rc::new(PlanGeometry {
                groups: Vec::new(),
                group_of_row: Vec::new(),
                ginfo: Vec::new(),
                display_numbers: Vec::new(),
                has_table: false,
                mermaid_blocks: Vec::new(),
                wide_anchors: Vec::new(),
            }),
            planned_geometry_version: u64::MAX,
            geometry_revision: 0,
            virt_geometry_revision: 0,
            planned_classified: Classified {
                blocks: Vec::new(),
                lang_before: Vec::new(),
                changed: 0..0,
                states: Vec::new(),
            },
            planned_classified_version: u64::MAX,
            planned_refs: Rc::new(HashMap::new()),
            planned_refs_version: u64::MAX,
            copied_code_blocks: HashSet::new(),
            code_wrap_blocks: HashSet::new(),
            code_line_numbers: HashSet::new(),
            mermaid: MermaidState::new(),
            h_scroll: ScrollBarMap::default(),
            v_scroll: None,
            activation_observer: None,
            wide_blocks: HashSet::new(),
            folded_headings: HashSet::new(),
            scroll_to_cursor: false,
            caret_row_rect: None,
            caret_anchor: None,
            caret_scroll_passes: 0,
            row_targets: Vec::new(),
            row_layouts: std::collections::HashMap::new(),
            cell_hits: std::collections::HashMap::new(),
            hl_style_key: 0,
            blink,
            cursor_shape: CursorShape::Bar,
            cursor_blink: true,
            blink_on: false,
            cursor_animator: crate::components::cursor_animation::CursorAnimator::new(),
            show_outline: false,
            doc_path: None,
            image_roots: Vec::new(),
            show_source: false,
            wide_doc: false,
            focus_mode: md_settings.focus_mode,
            typewriter_mode: md_settings.typewriter_mode,
            heading_numbers: md_settings.heading_numbers,
            selection_toolbar_enabled: md_settings.selection_toolbar,
            image_name_template: md_settings.image_name_template,
            image_assets_dir: md_settings.image_assets_dir,
            reading_width: md_settings.reading_width.clamp(560.0, 1400.0),
            smart_punctuation: md_settings.smart_punctuation,
            stats_popover_open: false,
            lightbox_image: None,
            code_lang_menu: None,
            code_lang_menu_position: None,
            code_lang_menu_subscription: None,
            code_lang_menu_restore_focus: false,
            selection_toolbar_seen: None,
            slash_index: 0,
            slash_suppress: None,
            slash_recent: Vec::new(),
            slash_menu_seen: None,
            slash_scroll: ScrollHandle::new(),
            suggest_index: 0,
            suggest_suppress: None,
            suggest_basis: None,
            suggest_menu_seen: None,
            suggest_scroll: ScrollHandle::new(),
            search_panel: None,
            search_sync_version: None,
            _subscriptions,
            group_heights: std::collections::HashMap::new(),
            last_mermaid_image_h: HashMap::new(),
            heights_version: u64::MAX,
            prefix_dirty: true,
            last_vp_width: 0.0,
            last_window: None,
            last_window_counts: Vec::new(),
            virt_prefix: Vec::new(),
            virt_group_lines: Vec::new(),
            virt_lo: 0,
            virt_hi: 0,
            virt_top_off: 0,
            html_details: HashMap::new(),
            image_resize: None,
            stat_cache: None,
            emitted_version: 0,
            image_cache,
            ime_marked_range: None,
            input_registered: false,
            mouse_registered: false,
            row_hits: Vec::new(),
            vim,
            vim_insert_buffer: String::new(),
            vim_insert_start: None,
            vim_text_cache,
            vim_text_version,
            #[cfg(test)]
            last_render_stats: (0, 0, false),
        }
    }

    pub fn value(mut self, text: &str) -> Self {
        self.buffer = LiveBuffer::new(text);
        if self.vim.is_some() {
            self.vim_text_cache = Rope::from(self.buffer.text());
            self.vim_text_version = self.buffer.text_version();
        } else {
            self.vim_text_cache = Rope::new();
            self.vim_text_version = u64::MAX;
        }
        self
    }

    pub fn placeholder(mut self, text: impl Into<SharedString>) -> Self {
        self.placeholder = text.into();
        self
    }

    pub fn read_only(mut self, ro: bool) -> Self {
        self.read_only = ro;
        self
    }

    /// 文档落盘路径：图片粘贴/拖拽以此定位 `<stem>.assets/`（Typora 布局），
    /// 同时也是相对图片引用的第一基准（取其父目录）。
    pub fn doc_path(mut self, path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        if !path.as_os_str().is_empty() {
            self.doc_path = Some(path.to_path_buf());
        }
        self
    }

    /// 相对图片引用的兜底根（项目/工作区根，由近到远）。
    ///
    /// 文档目录永远优先；这些目录只在文档目录里找不到同名图片时才尝试，
    /// 用来兜住「笔记在子目录、图片放在仓库根」这类 VS Code 里能显示、
    /// 纯文档目录相对却找不到的引用。
    pub fn image_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.image_roots = roots;
        self
    }

    /// 异步加载完成后同步只读态（`Editor::spawn_file_load`）：仅影子
    /// `InputState::disabled` 不足以锁住 live 视图自身编辑。
    pub fn set_read_only(&mut self, ro: bool, cx: &mut Context<Self>) {
        if self.read_only != ro {
            self.read_only = ro;
            cx.notify();
        }
    }

    pub fn text(&self) -> String {
        self.buffer.text()
    }

    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.buffer.set_text(text);
        if self.vim.is_some() {
            self.vim_text_cache = Rope::from(self.buffer.text());
            self.vim_text_version = self.buffer.text_version();
        } else {
            self.vim_text_cache = Rope::new();
            self.vim_text_version = u64::MAX;
        }
        self.vim_insert_buffer.clear();
        self.vim_insert_start = None;
        if let Some(vim) = self.vim.as_mut() {
            vim.clear_pending();
            vim.visual_anchor = None;
            vim.visual_head = None;
            vim.last_visual = None;
        }
        self.pause_caret(cx);
        self.hl.clear();
        self.copied_code_blocks.clear();
        self.code_wrap_blocks.clear();
        self.code_line_numbers.clear();
        self.code_lang_menu = None;
        self.code_lang_menu_position = None;
        self.code_lang_menu_subscription = None;
        self.selection_toolbar_seen = None;
        self.slash_menu_seen = None;
        self.suggest_index = 0;
        self.suggest_suppress = None;
        self.suggest_basis = None;
        self.suggest_menu_seen = None;
        self.image_resize = None;
        // 按块首行记账的 UI 状态只对**上一份文档**有意义：新文本在同一个行号
        // 上可能是另一个块，留着旧状态会把它错误地撑成全宽/缩放。收帧裁剪挡不住
        // 这种情况（行号仍命中某个锚点），只有这里能兜住。
        self.wide_blocks.clear();
        self.folded_headings.clear();
        self.mermaid.clear_block_state();
        self.last_mermaid_image_h.clear();
        self.h_scroll.clear();
        // 同理：图片缓存以**解析后的身份**（绝对路径 / 远程 URL）为键持有解码后的
        // 位图（`Arc<gpui::Image>`，单张可达数 MB），键空间是「本文档出现过的每个
        // 图片」——不清则每次 set_text（切文档/外部重载）都往上一份文档的残留里
        // 再叠一份，反复编辑长会话下只增不减。
        //
        // 代价是每次 set_text 后首帧要重新读盘 + 解码本文档的所有图片
        // （外部重载 / stale-while-revalidate 刷新都会触发 set_text）。
        // 只清「新文档里不再出现的 URL」不解决问题：重载时图片大多仍在，
        // 却因内容变化必须重解码；而真正的大头（上一个文档的残留）全都会被清掉。
        self.image_cache.update(cx, |cache, cx| cache.clear(cx));
        self.scroll_to_cursor = true;
        self.emitted_version = self.buffer.text_version();
        if let Some(panel) = self.search_panel.clone() {
            let text = Rope::from(self.buffer.text());
            panel.update(cx, |p, _| p.sync_text(&text));
        }
        cx.emit(LiveViewEvent::Change {
            version: self.buffer.text_version(),
        });
        cx.notify();
    }

    pub fn mark_saved(&mut self) {
        self.buffer.mark_saved();
    }

    pub fn is_dirty(&self) -> bool {
        self.buffer.is_dirty()
    }

    /// O(1) dirty check: `false` means "no text mutation since the last save /
    /// load" (see [`LiveBuffer::is_dirty_fast`]). Used by the editor's
    /// per-keystroke tab-marker update, which must not join the document.
    pub fn is_dirty_fast(&self) -> bool {
        self.buffer.is_dirty_fast()
    }

    pub fn text_version(&self) -> u64 {
        self.buffer.text_version()
    }

    /// 当前光标位置（诊断/测试用）。
    pub fn cursor_pos(&self) -> Pos {
        self.buffer.cursor()
    }

    /// 测试探针：上帧 `(groups_total, groups_rendered, virtualized)`。
    #[cfg(test)]
    pub fn last_virtualization_stats(&self) -> (usize, usize, bool) {
        self.last_render_stats
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn set_cursor_shape(&mut self, shape: CursorShape, cx: &mut Context<Self>) {
        if self.cursor_shape != shape {
            self.cursor_shape = shape;
            self.blink.update(cx, |b, cx| b.show_cursor(cx));
            cx.notify();
        }
    }

    pub fn set_cursor_blink(&mut self, blink: bool, cx: &mut Context<Self>) {
        if self.cursor_blink != blink {
            self.cursor_blink = blink;
            self.blink
                .update(cx, |b, cx| b.set_blink_enabled(blink, cx));
            cx.notify();
        }
    }

    /// 按设置同步 vim 状态：开启时装上，关闭时清掉（与代码编辑器
    /// `InputState::sync_vim_state` 同一语义）。
    pub(crate) fn sync_vim_state(&mut self, cx: &App) -> bool {
        if crate::editor::vim::enabled(cx) {
            if self.vim.is_none() {
                self.vim = crate::editor::vim::initial_state(cx);
                self.refresh_vim_text();
                return true;
            }
        } else if self.vim.is_some() {
            self.vim = None;
            self.vim_text_cache = Rope::new();
            self.vim_text_version = u64::MAX;
            self.vim_insert_buffer.clear();
            self.vim_insert_start = None;
            return true;
        }
        false
    }

    /// 状态栏 vim 徽章点击：切换 `settings.vim.enabled`（与代码编辑器
    /// `Editor::toggle_vim` 一致）。
    fn toggle_vim(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if cx.try_global::<SettingsStore>().is_none() {
            return;
        }
        let enabled = crate::editor::vim::enabled(cx);
        SettingsStore::update_user(cx, |content| {
            content.vim.enabled = !enabled;
        });
        crate::keymap::reload(cx);
        crate::editor::vim::disable_all(cx);
        self.sync_vim_state(cx);
        cx.notify();
    }

    /// 把 `LiveBuffer` 当前文本同步到引擎使用的 `Rope` 镜像（仅 Vim 启用时按版本惰性同步）。
    fn refresh_vim_text(&mut self) {
        if self.vim.is_none() {
            return;
        }
        let version = self.buffer.text_version();
        if self.vim_text_version != version {
            self.vim_text_cache = Rope::from(self.buffer.text());
            self.vim_text_version = version;
        }
    }

    fn vim_blocks_text_input(&self) -> bool {
        self.vim.as_ref().is_some_and(|vim| vim.blocks_text_input())
    }

    /// 实际绘制光标形状：vim 启用时按模式（Normal/Visual 用配置形状），
    /// 否则沿用编辑器自身设置。
    fn effective_cursor_shape(&self) -> CursorShape {
        if let Some(vim) = self.vim.as_ref() {
            vim.cursor_shape(self.cursor_shape)
        } else {
            self.cursor_shape
        }
    }

    /// App 级击键拦截器入口：`f`/`t`/`r` 等「等待一个字符」命令在绑定
    /// 解析前截住参数（与 `InputState::on_intercept_keystroke` 同一套）。
    pub(crate) fn on_vim_intercept_keystroke(
        &mut self,
        event: &gpui::KeystrokeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self
            .vim
            .as_ref()
            .is_some_and(|vim| vim.pending_char.is_some())
        {
            return false;
        }
        let keystroke = &event.keystroke;
        if keystroke.modifiers.platform || keystroke.modifiers.control {
            return false;
        }
        let Some(ch) = keystroke
            .key_char
            .as_deref()
            .and_then(|s| s.chars().next())
            .filter(|ch| !ch.is_control())
        else {
            return false;
        };
        self.refresh_vim_text();
        self.vim_do_apply_pending_char(ch, window, cx);
        true
    }

    fn pause_caret(&mut self, cx: &mut Context<Self>) {
        if self.blink_on {
            self.blink.update(cx, |b, cx| b.pause_blinking(cx));
        }
    }

    /// 本帧是否应当绘制光标。
    ///
    /// 比单纯的 `blink.visible()` 宽：淡入窗口内后者仍为 false（相位尚未
    /// 翻转），但透明度已大于 0——此时必须绘制，否则淡入会变成「到点突然
    /// 出现」。
    fn should_paint_caret(&self, window: &Window, cx: &App) -> bool {
        if self.read_only || !self.focus.is_focused(window) || !window.is_window_active() {
            return false;
        }
        let blink = self.blink.read(cx);
        blink.visible() || blink.needs_repaint()
    }

    /// 光标当前的绘制不透明度（0.0 = 完全隐藏，1.0 = 实心）。
    ///
    /// 与终端 / 代码编辑器一致：闪烁相位末尾 100ms 线性淡出 / 淡入。
    /// 只读、失焦、窗口非活动时恒为 1.0（由 [`Self::should_paint_caret`]
    /// 决定是否绘制）。
    fn caret_opacity(&self, window: &Window, cx: &App) -> f32 {
        if self.read_only || !self.focus.is_focused(window) || !window.is_window_active() {
            return 1.0;
        }
        self.blink.read(cx).opacity()
    }

    /// 推进光标弹簧一帧，返回本帧四边形与是否仍在运动。
    ///
    /// 由光标行的 `LiveLine::paint` 调用（那里才有光标几何）。
    pub(crate) fn step_caret_animation(
        &mut self,
        target: crate::components::cursor_animation::CursorTarget,
        reduce_motion: bool,
        now: std::time::Instant,
    ) -> (
        Option<crate::components::cursor_animation::CursorQuad>,
        bool,
    ) {
        if reduce_motion {
            self.cursor_animator.reset();
        }
        let quad = self.cursor_animator.step(Some(target), now);
        (quad, self.cursor_animator.is_animating())
    }

    // ---- image paste / drop (Typora parity) -----------------------------
    // 剪贴板图片字节 / 拖拽或 Finder 拷贝的图片文件落盘到 `<stem>.assets/`，
    // 正文插入 `![](相对路径)`（图片独占行时渲染为图片卡片）。

    /// 图片字节落盘，返回文档相对引用名（无文档路径时用临时目录绝对路径）。
    fn save_image_bytes(&self, bytes: &[u8], ext: &str) -> Option<String> {
        if bytes.is_empty() || bytes.len() as u64 > MAX_IMAGE_BYTES {
            return None;
        }
        let (dir, doc_dir) = match self.doc_path.as_deref() {
            Some(doc) => (
                assets_dir_with_setting(doc, &self.image_assets_dir),
                doc.parent().map(Path::to_path_buf),
            ),
            None => (std::env::temp_dir().join("deepterm-md-images"), None),
        };
        std::fs::create_dir_all(&dir).ok()?;
        let now = chrono::Local::now();
        let prefix = crate::editor::markdown_live::images::image_name_prefix(
            &self.image_name_template,
            self.doc_path.as_deref(),
            &now.format("%Y%m%d").to_string(),
            &now.format("%H%M%S").to_string(),
        );
        let name = unique_file_name(&dir, &prefix, ext);
        let full = dir.join(&name);
        std::fs::write(&full, bytes).ok()?;
        if let Some(base) = doc_dir
            && let Ok(rel) = full.strip_prefix(&base)
        {
            Some(rel.to_string_lossy().replace('\\', "/"))
        } else {
            Some(full.to_string_lossy().to_string())
        }
    }

    /// 单个图片文件导入 assets（拖拽 / Finder 拷贝），返回引用名。
    fn import_image_file(&self, src: &Path) -> Option<String> {
        if !is_image_file(src) {
            return None;
        }
        let ext = src.extension()?.to_str()?.to_ascii_lowercase();
        let bytes = std::fs::read(src).ok()?;
        self.save_image_bytes(&bytes, &ext)
    }

    /// 引用名插入正文：空行直接插入，非空行另起一行（Typora 图片独占段落）。
    fn insert_image_refs(&mut self, refs: &[String], cx: &mut Context<Self>) {
        if refs.is_empty() {
            return;
        }
        let md: String = refs
            .iter()
            .map(|r| format!("![]({r})"))
            .collect::<Vec<_>>()
            .join("\n");
        let cur = self.buffer.cursor();
        let blank = self
            .buffer
            .line(cur.line)
            .is_some_and(|l| l.trim().is_empty());
        self.edit(cx, |m| {
            if blank {
                m.insert(&md);
            } else {
                m.insert(&format!("\n{md}"));
            }
        });
    }

    /// 剪贴板图片粘贴：无文本但有图片/图片路径时落盘插入。
    /// 有图片条目即视为消费（返回 true），调用方直接 `after_edit`。
    fn paste_images(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) -> bool {
        let mut saw_image = false;
        let mut refs = Vec::new();
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(img) => {
                    saw_image = true;
                    if let Some(r) = self.save_image_bytes(&img.bytes, format_extension(img.format))
                    {
                        refs.push(r);
                    }
                }
                ClipboardEntry::ExternalPaths(paths) => {
                    for path in paths.paths() {
                        if !is_image_file(path) {
                            continue;
                        }
                        saw_image = true;
                        if let Some(r) = self.import_image_file(path) {
                            refs.push(r);
                        }
                    }
                }
                _ => {}
            }
        }
        self.insert_image_refs(&refs, cx);
        saw_image
    }

    /// 图片文件拖拽投放（`on_drop::<ExternalPaths>`）：导入并插入。
    fn drop_image_files(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) -> bool {
        let refs: Vec<String> = paths
            .iter()
            .filter_map(|p| self.import_image_file(p))
            .collect();
        if refs.is_empty() {
            return false;
        }
        self.insert_image_refs(&refs, cx);
        true
    }

    // ---- find / replace: 代码编辑器同款 `SearchPanel` -------------------
    // 经 `SearchTarget` 桥接行列缓冲：匹配引擎、面板 UI、跳转与替换逻辑
    // 全部复用 `components::input::search`，此处只做字节偏移↔行列映射。

    /// 打开 `SearchPanel`（`Cmd+F`，只读也允许查找）：懒建面板、同步全文、
    /// 预填选区首行、聚焦输入框并定位到光标后首个命中（`show` 内完成）。
    fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search_panel.is_none() {
            self.search_panel = Some(SearchPanel::new(cx.entity().downgrade(), window, cx));
        }
        let text = Rope::from(self.buffer.text());
        let prefill = self.search_prefill();
        if let Some(panel) = self.search_panel.clone() {
            panel.update(cx, |p, cx| {
                p.sync_text(&text);
                p.show(&prefill, window, cx);
            });
            cx.notify();
        }
    }

    /// 查找/替换输入框是否持有焦点（此时回车走面板跳转而非正文换行）。
    fn search_panel_focused(&self, window: &Window, cx: &App) -> bool {
        self.search_panel
            .as_ref()
            .is_some_and(|p| p.read(cx).input_focused(window, cx))
    }

    /// 光标的全文字节偏移（`SearchTarget::search_caret` / `anchor_offset`）。
    fn search_caret_offset(&self) -> usize {
        let cur = self.buffer.cursor();
        let mut off = 0usize;
        for (i, line) in self.buffer.lines().iter().enumerate() {
            if i == cur.line {
                return off + byte_for_col(line, cur.col);
            }
            off += line.len() + 1;
        }
        off
    }

    /// UTF-16 偏移 → 字节偏移：floor 到所在字符（代理对中间 → 代理对起点），
    /// 越界返回 `text.len()`。平台 IME 的 range 全是 UTF-16，落库前必须换算。
    fn utf16_to_byte(text: &str, off: usize) -> usize {
        let mut u = 0usize;
        for (i, ch) in text.char_indices() {
            if off < u + ch.len_utf16() {
                return i;
            }
            u += ch.len_utf16();
        }
        text.len()
    }

    /// 字节偏移 → UTF-16 偏移：floor 到字符边界，越界 clamp 到末尾。
    fn byte_to_utf16(text: &str, off: usize) -> usize {
        let mut off = off.min(text.len());
        while off > 0 && !text.is_char_boundary(off) {
            off -= 1;
        }
        text[..off].encode_utf16().count()
    }

    /// [`Pos`] → 全文字节偏移（[`pos_of_offset`] 的逆，`search_caret_offset`
    /// 的推广）。行号越界时 clamp 到文档末尾。
    fn offset_of_pos(lines: &[Line], pos: Pos) -> usize {
        let mut off = 0usize;
        for (i, line) in lines.iter().enumerate() {
            if i == pos.line {
                return off + byte_for_col(line, pos.col);
            }
            off += line.len() + 1;
        }
        // 越界：循环多算了末行的换行符（空文档为 0，saturating 兜住）。
        off.saturating_sub(1)
    }

    /// IME 请求的替换区间 → 全文字节区间 `(start, end)`：显式 UTF-16
    /// 区间（平台权威）→ 组字区间（字节，直接可用）→ 选区/光标。
    fn resolve_input_range(&self, range: Option<std::ops::Range<usize>>) -> (usize, usize) {
        if let Some(r) = range {
            let doc = self.buffer.text();
            let s = Self::utf16_to_byte(&doc, r.start);
            let e = Self::utf16_to_byte(&doc, r.end);
            return (s.min(e), s.max(e));
        }
        if let Some(r) = self.ime_marked_range.clone() {
            return (r.start, r.end);
        }
        match self.buffer.selection() {
            Some((s, e)) => (
                Self::offset_of_pos(self.buffer.lines(), s),
                Self::offset_of_pos(self.buffer.lines(), e),
            ),
            None => {
                let off = self.search_caret_offset();
                (off, off)
            }
        }
    }

    /// 把模型选区预置到全文字节区间 `[start, end)`（IME 替换前定位，让
    /// 后续 `insert`/`delete_selection` 走标准选区语义）。折叠区间只放
    /// 光标；已在目标位置时**不动**（`move_to` 会打断撤销合并，逐字输入
    /// 必须保持一步撤销）。
    fn set_range_selection(&mut self, start: usize, end: usize, cx: &mut Context<Self>) {
        let s = pos_of_offset(self.buffer.lines(), start);
        if start == end {
            if self.buffer.cursor() != s || self.buffer.selection().is_some() {
                self.edit(cx, |m| m.move_to(s.line, s.col, false));
            }
            return;
        }
        let e = pos_of_offset(self.buffer.lines(), end);
        self.edit(cx, |m| {
            m.move_to(s.line, s.col, false);
            m.move_to(e.line, e.col, true);
        });
    }

    /// IME 候选框/组字下划线定位：某行的**行内字节** → 窗口坐标 bounds。
    /// 表格行走格命中记录（内容包含该字节的格）；普通行走 `row_layouts`；
    /// 跨行或未渲染时退回 `element_bounds`（平台只要求一个锚点）。
    fn ime_point_bounds(
        &self,
        line: usize,
        in_line: usize,
        element_bounds: gpui::Bounds<Pixels>,
    ) -> gpui::Bounds<Pixels> {
        // 表格行：内容区间是闭区间（空格格为退化点），命中即用本格排版。
        if self.cell_hits.keys().any(|(l, _)| *l == line) {
            let hit = self
                .cell_hits
                .iter()
                .find(|((l, _), hit)| {
                    *l == line && in_line >= hit.content.start && in_line <= hit.content.end
                })
                .map(|(_, hit)| hit);
            let Some(hit) = hit else {
                return element_bounds;
            };
            let vis = vis_for_src(&hit.segs, in_line).min(hit.text_len);
            let pos = hit
                .layout
                .position_for_index(vis)
                .or_else(|| (hit.text_len == 0).then_some(hit.text_bounds.origin));
            let Some(pos) = pos else {
                return element_bounds;
            };
            let tb = hit.text_bounds;
            return gpui::Bounds::new(
                gpui::point(pos.x, tb.top()),
                gpui::size((tb.right() - pos.x).max(px(0.)), tb.size.height),
            );
        }
        // 普通行：可见字节 → 字形位置。
        if let (Some(info), Some(row)) = (
            self.row_layouts.get(&line),
            self.planned.iter().find(|r| r.line == line),
        ) {
            let vis = vis_for_src(&row.plan.segs, in_line).min(info.text_len);
            let pos = info
                .layout
                .position_for_index(vis)
                .or_else(|| (info.text_len == 0).then_some(info.layout.bounds().origin));
            if let Some(pos) = pos {
                let b = info.layout.bounds();
                return gpui::Bounds::new(
                    gpui::point(pos.x, b.top()),
                    gpui::size((b.right() - pos.x).max(px(0.)), b.size.height),
                );
            }
        }
        element_bounds
    }

    fn caret_block_for(
        shape: CursorShape,
        ch: Option<char>,
        base: &gpui::TextStyle,
        font_size: Pixels,
        line_height: Pixels,
        window: &mut Window,
        cx: &mut App,
    ) -> (Pixels, Option<ShapedLine>) {
        if !matches!(
            shape,
            CursorShape::Block | CursorShape::Hollow | CursorShape::Underline
        ) {
            return (CURSOR_WIDTH, None);
        }
        let font = base.font();
        // 一个等宽字符格的宽度（`'0'` 的前进宽度）：用于空行 / 行尾 / 空白，
        // 以及缺字形时按 unicode 宽度回退。英文占 1 格、中文等宽字符占 2 格。
        let cell_width = {
            let font_id = window.text_system().resolve_font(&font);
            window
                .text_system()
                .ch_advance(font_id, font_size)
                .ok()
                .filter(|w| *w > px(0.))
                .unwrap_or_else(|| (line_height * 0.6).max(CURSOR_WIDTH))
        };
        let Some(ch) = ch else {
            return (cell_width, None);
        };
        if ch == '\n' || ch == '\r' {
            return (cell_width, None);
        }
        if ch.is_whitespace() {
            return (cell_width, None);
        }
        let editor_bg = cx.theme().editor_background();
        let text_color = if editor_bg.a < 0.75 {
            if cx.theme().appearance.is_dark() {
                gpui::black()
            } else {
                gpui::white()
            }
        } else {
            editor_bg
        };
        let s: SharedString = ch.to_string().into();
        let shaped = window.text_system().shape_line(
            s.clone(),
            font_size,
            &[TextRun {
                len: s.len(),
                font: font.clone(),
                color: text_color,
                background_color: None,
                underline: None,
                strikethrough: None,
            }],
            None,
        );
        // Normal 模式块光标宽度：覆盖当前字符的实际字形宽度。
        // 英文按实际字形宽（`i` 窄、`W` 宽），中文全角字符本身约两格宽；
        // 仅当字体缺字形导致 shaping 只返回一格时，按 unicode 宽度回退到
        // 1 格（英文）/ 2 格（中文），避免中文光标被画成半格。
        let cells = unicode_width::UnicodeWidthChar::width(ch)
            .unwrap_or(1)
            .max(1) as f32;
        let width = if shaped.width <= px(0.) || (cells > 1.0 && shaped.width < cell_width * 1.25) {
            cell_width * cells
        } else {
            shaped.width
        };
        (width.max(CURSOR_WIDTH), Some(shaped))
    }

    /// Current vertical scroll offset (0 at top, negative when scrolled
    /// down). Diagnostics/test helper.
    pub fn scroll_offset_y(&self) -> f32 {
        f32::from(self.scroll.offset().y)
    }

    /// Scroll by `dy` pixels (negative scrolls down). Diagnostics/bench helper:
    /// exercises the same `ScrollHandle` offset mutation the wheel listener
    /// performs, so a benchmark measures a real scroll frame.
    pub fn scroll_by_y(&mut self, dy: f32, cx: &mut Context<Self>) {
        let cur = self.scroll.offset();
        self.scroll.set_offset(gpui::point(cur.x, cur.y + px(dy)));
        cx.notify();
    }

    /// Insert `text` at the cursor through the full editing path
    /// (`insert` → `after_edit`: table re-format gate, search sync, `Change`
    /// emission, notify). Bench/diagnostic helper.
    pub fn insert_text_for_bench(&mut self, text: &str, cx: &mut Context<Self>) {
        self.type_text(text, false, cx);
    }

    /// Delete one char before the cursor through the full editing path.
    /// Bench/diagnostic helper (pairs with [`Self::insert_text_for_bench`] to
    /// keep a benchmark's document size stable across iterations).
    pub fn backspace_for_bench(&mut self, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        self.edit(cx, |m| {
            m.backspace();
        });
        self.after_edit(cx);
    }

    /// Record a row's layout from `LiveLine::paint` (element.rs): powers
    /// visual-row movement and the dead-zone hit fallbacks.
    pub(crate) fn record_row_layout(
        &mut self,
        line: usize,
        layout: gpui::TextLayout,
        text_len: usize,
        doc_top: f32,
        doc_bottom: f32,
    ) {
        // Carry the caret row's rect across frames: `row_layouts` is cleared at
        // the top of `render`, so the scroll decision (which runs before paint)
        // needs a separately retained copy to know whether a scroll is needed.
        // Stamped with the caret line and text version so an edit or a cursor
        // move invalidates it.
        if line == self.buffer.cursor().line {
            self.caret_row_rect = Some((line, self.buffer.text_version(), doc_top, doc_bottom));
            let cur_offset = self.scroll.offset();
            let scroll_y = f32::from(cur_offset.y);
            if let Some((prev_line, prev_doc_top, prev_scroll_y)) = self.caret_anchor
                && prev_line == line
                && !self.scroll_to_cursor
                && (doc_top - prev_doc_top).abs() > 0.5
                && (scroll_y - prev_scroll_y).abs() < 0.5
            {
                let prev_screen_y = prev_doc_top + prev_scroll_y;
                let compensated_y = (prev_screen_y - doc_top).min(0.0);
                if (compensated_y - scroll_y).abs() > 0.5 {
                    self.scroll.set_offset(gpui::point(cur_offset.x, px(compensated_y)));
                    self.caret_anchor = Some((line, doc_top, compensated_y));
                } else {
                    self.caret_anchor = Some((line, doc_top, scroll_y));
                }
            } else {
                self.caret_anchor = Some((line, doc_top, scroll_y));
            }
        }
        self.row_layouts.insert(
            line,
            RowLayoutInfo {
                layout,
                text_len,
                doc_top,
                doc_bottom,
            },
        );
    }

    /// 记录某格的命中信息（cell LiveLine `paint` 调用；纯字段写入，不
    /// notify —— 与 [`Self::record_row_layout`] 同款约定）。
    pub(crate) fn record_cell_hit(&mut self, key: (usize, usize), hit: CellHit) {
        self.cell_hits.insert(key, hit);
    }

    /// `LiveLine::paint` 认领本帧 `EntityInputHandler` 注册权（中文 IME 等
    /// 平台文本输入的唯一写路径）：焦点在本视图，且**本行是光标行**或
    /// 本帧尚未注册过时返回焦点句柄并置位；`render` 每帧复位
    /// [`Self::input_registered`]。光标行每帧注册，保证 IME 候选框/组字
    /// 下划线贴着光标行；其余行只在首帧兜底一次（输入法在首帧就可输入）。
    pub(crate) fn claim_input_registration(
        &mut self,
        is_caret_line: bool,
        window: &Window,
    ) -> Option<FocusHandle> {
        if !self.focus.is_focused(window) {
            return None;
        }
        if is_caret_line || !self.input_registered {
            self.input_registered = true;
            Some(self.focus.clone())
        } else {
            None
        }
    }

    /// 记录非表格单元格 `LiveLine` 的屏幕命中信息（纯字段写入，不 notify）。
    pub(crate) fn record_row_hit(&mut self, hit: RowHit) {
        self.row_hits.push(hit);
    }

    /// 认领本帧唯一的全局鼠标监听注册权（每帧仅首次调用返回 `true`）。
    pub(crate) fn claim_mouse_registration(&mut self) -> bool {
        if !self.mouse_registered {
            self.mouse_registered = true;
            true
        } else {
            false
        }
    }

    /// 容器级统一处理非表格行的左键按下事件。
    pub(crate) fn dispatch_row_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let y = event.position.y;
        let Some((line, raw)) = self
            .row_hits
            .iter()
            .find(|h| y >= h.bounds.top() && y <= h.bounds.bottom())
            .and_then(|h| {
                let raw = if event.position.x >= h.bounds.right() {
                    h.text_len
                } else if event.position.x < h.bounds.left() {
                    if h.gutter {
                        return None;
                    }
                    0
                } else {
                    match h.layout.index_for_position(event.position) {
                        Ok(ix) | Err(ix) => ix.min(h.text_len),
                    }
                };
                Some((h.line, raw))
            })
        else {
            return;
        };
        self.on_line_mouse_down(
            line,
            raw,
            event.click_count,
            event.modifiers.shift,
            event.modifiers.platform,
            window,
            cx,
        );
    }

    /// 容器级统一处理拖拽选区（优先命中当前行，否则走死区回退）。
    pub(crate) fn dispatch_row_mouse_move(
        &mut self,
        event: &gpui::MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.selecting {
            return;
        }
        let y = event.position.y;
        if let Some((line, raw)) = self
            .row_hits
            .iter()
            .find(|h| y >= h.bounds.top() && y <= h.bounds.bottom())
            .map(|h| {
                let raw = match h.layout.index_for_position(event.position) {
                    Ok(ix) | Err(ix) => ix.min(h.text_len),
                };
                (h.line, raw)
            })
        {
            self.on_line_drag(line, raw, window, cx);
        } else {
            self.on_fallback_drag(event.position, cx);
        }
    }

    /// 内容视口（`#live-markdown-content`）的矩形范围。`LiveLine` 的
    /// 鼠标监听是窗口级全局的（不受命中测试约束），用它判断点击是否真的
    /// 落在本视图横向范围内 —— 右侧终端等兄弟面板的点击超出此范围，必须
    /// 放行，否则会被当成“行尾空白”认领并抢走焦点。
    pub(crate) fn content_viewport_bounds(&self) -> gpui::Bounds<Pixels> {
        self.scroll.bounds()
    }

    /// Mutate + rerender (the `edit` transaction). Never emits `Change`
    /// itself: every text mutation is followed by `after_edit`, which emits
    /// once per transaction (deduped by `emitted_version`). Emitting here
    /// as well doubled shadow-`InputState` sync + `buffer.text()` clones.
    pub fn edit<R>(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut crate::editor::markdown_live::model::EditorModel) -> R,
    ) -> R {
        self.scroll_to_cursor = true;
        self.pause_caret(cx);
        let out = self.buffer.edit(f);
        self.refresh_vim_text();
        cx.notify();
        out
    }

    /// [`Self::edit`] for **pointer-driven** caret placement: never scrolls.
    ///
    /// A click or drag can only land on a row that is on screen at that moment
    /// (the pointer has to be over it), so the row is visible by construction
    /// and there is nothing to scroll to. Requesting a scroll anyway is what
    /// produced the reported bug: `scroll_to_item` targets the caret's whole
    /// *group*, and GPUI resolves a group taller than the viewport by pinning
    /// its **top edge** to the viewport top. So clicking the last row of a tall
    /// table/code card yanked the view back up to the container's first row
    /// (the table header, the opening fence) — pushing the clicked row off
    /// screen and making it impossible to edit. The row-precise correction pass
    /// only recovers when the clicked row is still painted; once it falls out
    /// of the virtualization window `row_layouts` has no entry for it and the
    /// view stays stuck at the container top.
    ///
    /// Clearing the request here (rather than teaching `caret_row_in_view`
    /// about the new line) also avoids a wasted `scroll_to_item` +
    /// correction-pass cycle on every single click.
    pub fn edit_no_scroll<R>(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut crate::editor::markdown_live::model::EditorModel) -> R,
    ) -> R {
        let out = self.edit(cx, f);
        self.cancel_caret_scroll();
        out
    }

    /// Drop any pending scroll-to-caret request and stop the correction passes.
    ///
    /// `edit` arms `scroll_to_cursor`; the render loop then consumes it (and
    /// re-arms `caret_scroll_passes`). Both must be cleared together, otherwise
    /// a stale budget lets a later frame's deferred correction move the view
    /// after the user has already positioned the caret themselves.
    fn cancel_caret_scroll(&mut self) {
        self.scroll_to_cursor = false;
        self.caret_scroll_passes = 0;
    }

    // ---- in-document jumps (anchors / footnotes) ------------------------

    /// Move the caret to `line` (column 0) and scroll it into view. Reuses
    /// the outline-click path (`edit` arms the caret scroll).
    fn jump_to_line(&mut self, line: usize, cx: &mut Context<Self>) {
        if line < self.buffer.model().line_count() {
            self.unfold_containing_line(line);
            self.edit(cx, |m| m.move_to(line, 0, false));
        }
    }

    /// 跳转到 1 基行号/列号（终端/链接语法的 `line[:col]`）。Markdown live
    /// 视图由实时模型持有正文，必须同步这里而不是只改影子 InputState。
    pub fn jump_to_line_col(&mut self, line: u32, col: Option<u32>, cx: &mut Context<Self>) {
        let rows = self.buffer.model().line_count().max(1);
        let row = (line.max(1) as usize - 1).min(rows - 1);
        let col = col.map(|c| c.max(1) as usize - 1).unwrap_or(0);
        self.unfold_containing_line(row);
        self.edit(cx, |m| m.move_to(row, col, false));
    }

    /// Jump to the heading whose GitHub-style slug equals `slug` (without `#`).
    /// Returns false when no heading matches.
    pub fn jump_to_anchor(&mut self, slug: &str, cx: &mut Context<Self>) -> bool {
        // A freshly opened/restored tab has not rendered yet, so its planned
        // rows may be empty; build them once before searching headings.
        if self.planned_version != self.buffer.text_version() || self.planned.is_empty() {
            let _ = self.planned_rows(false);
        }
        let target = slug.trim().trim_start_matches('#').to_lowercase();
        if target.is_empty() {
            return false;
        }
        let mut slugger = Slugger::new();
        let mut found = None;
        let rows = &self.planned;
        let mut i = 0;
        while i < rows.len() {
            if matches!(rows[i].block, Block::Html) {
                let start = i;
                let mut lines = Vec::new();
                while i < rows.len() && matches!(rows[i].block, Block::Html) {
                    lines.push(self.buffer.line(rows[i].line).unwrap_or(""));
                    i += 1;
                }
                let end_i = i - 1;
                let doc = html::parse(&lines.join("\n"));
                if let Some(&(_, off)) = doc.anchors.iter().find(|(id, _)| *id == target) {
                    let idx = (start + off).min(end_i);
                    found = Some(rows[idx].line);
                    break;
                }
                for (off, _level, text) in &doc.headings {
                    if slugger.slug(text) == target {
                        let idx = (start + *off).min(end_i);
                        found = Some(rows[idx].line);
                        break;
                    }
                }
                if found.is_some() {
                    break;
                }
                continue;
            }
            if let Block::Heading { content, .. } = &rows[i].block {
                // Preview plans already hide inline markers; a revealed heading
                // (the caret's line) shows raw source, so strip markers by hand.
                let text = if rows[i].plan.revealed {
                    let src = self.buffer.line(rows[i].line).unwrap_or("");
                    let start = if *content > 0 { *content } else { 0 };
                    plain_inline_text(src.get(start..).unwrap_or(""))
                } else {
                    rows[i].plan.visible.to_string()
                };
                if slugger.slug(&text) == target {
                    found = Some(rows[i].line);
                    break;
                }
            }
            i += 1;
        }
        let Some(line) = found else {
            return false;
        };
        self.jump_to_line(line, cx);
        true
    }

    /// Jump to the `[^label]: ...` definition line. Returns false when absent.
    pub fn jump_to_footnote_def(&mut self, label: &str, cx: &mut Context<Self>) -> bool {
        let Some(line) = self.footnote_def_line(label) else {
            return false;
        };
        self.jump_to_line(line, cx);
        true
    }

    /// Jump back to the first reference of `label` (definition `↩` button).
    pub fn jump_to_footnote_ref(&mut self, label: &str, cx: &mut Context<Self>) -> bool {
        let Some(line) = self.footnote_ref_line(label) else {
            return false;
        };
        self.jump_to_line(line, cx);
        true
    }

    fn footnote_def_line(&self, label: &str) -> Option<usize> {
        let want = inline::norm_label(label);
        for row in self.planned.iter() {
            if let Block::FootnoteDef {
                label_start,
                label_end,
                ..
            } = &row.block
            {
                let Some(src) = self.buffer.line(row.line) else {
                    continue;
                };
                let got = src.get(*label_start..*label_end).unwrap_or("");
                if inline::norm_label(got) == want {
                    return Some(row.line);
                }
            }
        }
        None
    }

    fn footnote_ref_line(&self, label: &str) -> Option<usize> {
        let want = inline::norm_label(label);
        self.planned.iter().find_map(|row| {
            row.plan
                .footnotes
                .iter()
                .any(|(_, l)| inline::norm_label(l) == want)
                .then_some(row.line)
        })
    }

    /// 统一的可打印文本写入路径（平台 `EntityInputHandler` 与快捷键兜底
    /// 共用；`on_key` 不再直接写文本）：
    /// 控制字符（除 `\n \r \t`）整体丢弃 → spec #6 跨格选区合并 → 单字符
    /// 自动配对（`autopair` 时）→ 常规插入，收尾统一走 [`Self::after_edit`]。
    fn type_text(&mut self, text: &str, autopair: bool, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        // 控制字符残留（IME/平台异常输入）：不进 buffer。
        if text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return;
        }
        // 记录 Insert 会话中真实键入的文本供 `.` 重放（与代码编辑器同口径：
        // 只记真实键入 `autopair`，程序化插入不算用户输入）。
        if autopair
            && self
                .vim
                .as_ref()
                .is_some_and(|vim| vim.mode == crate::editor::vim::VimMode::Insert)
        {
            self.vim_insert_buffer.push_str(text);
        }
        use crate::editor::markdown_live::table_ops as t;
        // spec #6：跨格选区的覆盖输入 = 合并首尾格并把 typed 写进合并点
        //（一个撤销步）；同格/无选区落空，继续下面的自动配对/常规插入。
        if self.edit(cx, |m| t::merge_cross_cell_selection(m, text)) {
            self.after_edit(cx);
            return;
        }
        if autopair {
            let mut cs = text.chars();
            if let (Some(ch), None) = (cs.next(), cs.next()) {
                if self.try_smart_punctuation(ch, cx) {
                    self.after_edit(cx);
                    return;
                }
                if self.try_autopair(ch, cx) {
                    self.after_edit(cx);
                    return;
                }
            }
        }
        self.edit(cx, |m| {
            m.insert(text);
        });
        self.after_edit(cx);
    }

    /// Typora 风格智能标点（单步可撤销，代码块/数学/源码块内禁用）：
    /// - `--` → `—`（继续输入第三个 `-` 自动还原为 `---`，保留分割线/frontmatter 输入）
    /// - `...` → `…`
    fn try_smart_punctuation(&mut self, ch: char, cx: &mut Context<Self>) -> bool {
        if !self.smart_punctuation
            || self.buffer.selection().is_some()
            || self.cursor_is_source_only()
        {
            return false;
        }
        if !matches!(ch, '-' | '.') {
            return false;
        }
        let cur = self.buffer.cursor();
        let Some(line) = self.buffer.line(cur.line) else {
            return false;
        };
        let byte_idx = byte_for_col(line, cur.col);
        let prefix = &line[..byte_idx];
        match ch {
            '-' => {
                if prefix.ends_with('—') {
                    self.edit(cx, |m| {
                        m.backspace();
                        m.insert("---");
                    });
                    return true;
                }
                if prefix.ends_with('-') && !prefix.ends_with("--") {
                    self.edit(cx, |m| {
                        m.backspace();
                        m.insert("—");
                    });
                    return true;
                }
                false
            }
            '.' => {
                if prefix.ends_with("..") && !prefix.ends_with("...") {
                    self.edit(cx, |m| {
                        m.backspace();
                        m.backspace();
                        m.insert("…");
                    });
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    /// 状态条三元组：`(非空白字符数, 行数, 选区非空白字符数)`。
    ///
    /// 逐帧调用（`render`），因此代价必须与文档规模无关或只与**改动**规模
    /// 有关。非空白字数按行记账：文本变了只重算模型上报的脏行，行数变了才
    /// 整表重建，纯选区变化不碰文本。
    ///
    /// 旧实现每帧全文档重算（20k 行 ≈ 25 万字符，实测每帧约 1.4 ms）——状态
    /// 条只是显示一个字数，却比整帧其余工作还贵。
    fn status_bar_counts(&mut self) -> (usize, usize, Option<usize>) {
        let stat_version = self.buffer.text_version();
        let stat_sel = self.buffer.selection();
        let line_count = self.buffer.lines().len();
        match self.stat_cache.take() {
            // 行表长度变了（换文档 / 插删行）：下面的 `_` 分支整表重建。
            Some(mut cache) if cache.line_chars.len() == line_count => {
                let text_changed = cache.version != stat_version;
                if text_changed {
                    match self.buffer.dirty_range() {
                        // 已知脏区间：只重算这一段。
                        //
                        // `dirty_range` 是**半开**区间（`mark_dirty` 的调用点
                        // 传的是 `line..line + 1` / `start..end + 1`），所以
                        // 直接 `start..range.end` 就是被改动的行，不能再 +1：
                        // 多算一行虽然结果一样，但每次击键都白扫一行。
                        Some(range) => {
                            let lines = self.buffer.lines();
                            let start = range.start.min(line_count);
                            let end = range.end.min(line_count);
                            for i in start..end {
                                let Some(line) = lines.get(i) else { continue };
                                let n = line.chars().filter(|c| !c.is_whitespace()).count() as u32;
                                let slot = &mut cache.line_chars[i];
                                // 饱和减法：缓存与文本一旦失配（不该发生），
                                // 下溢会在 debug 下 panic、release 下绕成天文数字
                                // 显示在状态栏。宁可少算也不要炸。
                                cache.chars =
                                    cache.chars.saturating_sub(*slot as usize) + n as usize;
                                *slot = n;
                            }
                        }
                        // 未知（撤销 / 重做 / 整篇替换）：退回全量。
                        None => {
                            let mut total = 0usize;
                            for (i, line) in self.buffer.lines().iter().enumerate() {
                                let n = line.chars().filter(|c| !c.is_whitespace()).count();
                                cache.line_chars[i] = n as u32;
                                total += n;
                            }
                            cache.chars = total;
                        }
                    }
                    cache.version = stat_version;
                }
                // 选区字数与文本无关地各自过期：只移动光标时文本没变，
                // 但高亮的字数必须跟着选区走。
                if text_changed || cache.selection != stat_sel {
                    cache.selection_chars = self
                        .selected_source_text()
                        .map(|t| t.chars().filter(|c| !c.is_whitespace()).count());
                    cache.selection = stat_sel;
                }
                let out = (cache.chars, line_count, cache.selection_chars);
                self.stat_cache = Some(cache);
                out
            }
            _ => {
                let mut line_chars: Vec<u32> = Vec::with_capacity(line_count);
                let mut chars = 0usize;
                for line in self.buffer.lines() {
                    let n = line.chars().filter(|c| !c.is_whitespace()).count();
                    line_chars.push(n as u32);
                    chars += n;
                }
                let sel_chars = self
                    .selected_source_text()
                    .map(|t| t.chars().filter(|c| !c.is_whitespace()).count());
                self.stat_cache = Some(StatCache {
                    version: stat_version,
                    selection: stat_sel,
                    chars,
                    selection_chars: sel_chars,
                    line_chars,
                });
                (chars, line_count, sel_chars)
            }
        }
    }

    /// Plan rows, reusing everything that did not change.
    ///
    /// A keystroke or cursor move changes a contiguous run of rows; the rest
    /// keep their previous `Rc<PlannedRow>` verbatim. Three diffs drive it:
    ///
    /// * **text**: rows whose `Arc<Line>` pointer differs from the previous
    ///   plan's input (line edits replace the `Arc`, so pointer identity is an
    ///   exact change test). A changed line can also move a block boundary, so
    ///   the dirty range is extended to the enclosing block run — bounded by
    ///   the next blank line for paragraphs, or by the fence/math/frontmatter
    ///   run for those constructs.
    /// * **reveal**: rows whose revealed flag differs (cursor/selection move).
    /// * **refdefs**: a content change invalidates link resolution document
    ///   wide, so the whole plan is rebuilt (refdefs are almost always empty,
    ///   making this the rare path).
    ///
    /// Correctness is pinned by a differential test against the full planner
    /// (`incremental_matches_full_plan`) over a random edit stream.
    fn planned_rows(&mut self, focused: bool) -> Rc<Vec<Rc<PlannedRow>>> {
        let old_key = self.planned_key;
        let key = (
            self.buffer.cursor(),
            self.buffer.selection(),
            focused,
            self.read_only,
            self.show_source,
        );
        if self.planned_version == self.buffer.text_version() && self.planned_key == key {
            return self.planned.clone();
        }
        let text_changed = self.planned_classified_version != self.buffer.text_version();

        // The model's dirty range is *read* here and cleared only once a plan
        // has actually been committed for this text version (see the clears
        // below). `mark_dirty` merges ranges monotonically, so never clearing
        // makes every later keystroke re-scan from the first line ever edited
        // to the last: two distant edits were enough to pin the window at the
        // whole document for the rest of the session (measured: ~8k `Arc` +
        // ~8k block comparisons per keystroke on an 8k-line document), which
        // silently defeated the incremental planner this module exists for.
        //
        // Clearing must not happen here, at read time: `after_edit` can mutate
        // the document again (table auto-format) *after* a plan was computed
        // but before the next one, and a read-time clear would drop the
        // original edit's marks along with it. Clearing on commit keeps the
        // merged range intact until the view has actually caught up.
        //
        // `None` (undo/redo/whole-document replace) means "unknown" and is
        // handled as a full comparison below.
        let dirty_range = self.buffer.dirty_range();

        // ---- classification / refdefs -------------------------------------
        // Classification resumes from a checkpointed state before the dirty
        // range and stops when the state reconverges, so a keystroke only
        // re-classifies the affected run instead of the whole document.
        if text_changed {
            // The whole merged range is passed, not just its start: a single
            // edit can touch several separated lines (replace-all, a coalesced
            // undo), and the classifier must not reuse a tail containing any of
            // them. `None` (unknown / whole-document replace) becomes `0..0`,
            // which disables resumption and forces a full pass.
            let dirty = dirty_range.clone().unwrap_or(0..0);
            let lines = self.buffer.lines();
            if self.planned_classified.blocks.len() == lines.len()
                && self.planned_classified.lang_before.len() == lines.len()
            {
                // Same line count: mutate the old tables in place instead of
                // allocating and copying the unchanged prefix/tail per key.
                crate::editor::markdown_live::reveal::classify_incremental_in_place(
                    &mut self.planned_classified,
                    lines,
                    dirty,
                );
            } else {
                let (classified, _reprocessed) =
                    crate::editor::markdown_live::reveal::classify_incremental(
                        lines,
                        Some(&self.planned_classified),
                        dirty,
                    );
                self.planned_classified = classified;
            }
            self.planned_classified_version = self.buffer.text_version();
        }
        if self.planned_refs_version != self.buffer.text_version() {
            // Refdefs are document-wide, but only a line that *looks like* a
            // definition can change the table. Checking the dirty range on
            // both sides (old text for deleted definitions, new text for
            // added ones) lets ordinary prose/code edits reuse the previous
            // map instead of re-scanning every line on each keystroke — the
            // old path was O(document) per keystroke.
            let refs_may_change = match &dirty_range {
                None => true,
                Some(range) => {
                    let lines = self.buffer.lines();
                    let start = range.start;
                    let end = (range.end + 1).min(lines.len());
                    (start..end).any(|i| {
                        lines.get(i).is_some_and(|line| line_may_be_refdef(line))
                            || self
                                .plan_input_lines
                                .get(i)
                                .is_some_and(|line| line_may_be_refdef(line))
                    })
                }
            };
            if refs_may_change {
                self.planned_refs = Rc::new(refdefs_for_lines(
                    self.buffer.lines(),
                    &self.planned_classified.blocks,
                ));
            }
            self.planned_refs_version = self.buffer.text_version();
        }

        // ---- reveal set for this frame -----------------------------------
        // 源码模式：用覆盖全文档的选区迫使 `line_set` 揭示每一行
        //（`Reveal` 不变，所有调用点零改动）。
        let last = self.buffer.lines().len().saturating_sub(1);
        let (cursor, selection) = if self.show_source {
            (
                self.buffer.cursor(),
                Some((Pos::new(0, 0), Pos::new(last, usize::MAX))),
            )
        } else {
            (self.buffer.cursor(), self.buffer.selection())
        };
        let reveal = Reveal {
            cursor,
            selection,
            focused,
            read_only: self.read_only,
            show_source: self.show_source,
        };
        let blocks = &self.planned_classified.blocks;
        let lines = self.buffer.lines();
        let revealed = reveal_set(blocks, lines.len(), reveal);

        // ---- decide the dirty range --------------------------------------
        // Structural change (line count, block kinds, refdefs) or the very
        // first plan → rebuild everything. Otherwise splice the changed run.
        let structural = self.planned.is_empty()
            || self.plan_input_lines.len() != lines.len()
            || self.plan_input_blocks.len() != blocks.len()
            || self.plan_refs != *self.planned_refs;

        if structural {
            let mut planned = plan_range(
                lines,
                &self.planned_classified,
                &self.planned_refs,
                &revealed,
                &reveal,
                0,
                lines.len(),
                false,
                None,
            );
            // Callout openers hide their `[!TAG] ` prefix unless revealed
            // (preview parity). Applied here, not in the planner, so the
            // planner keeps emitting source-exact segments.
            for row in &mut planned {
                strip_callout_prefix(row, lines.get(row.line).map(|l| l.as_str()).unwrap_or(""));
            }
            self.planned = Rc::new(planned.into_iter().map(Rc::new).collect());
            self.plan_input_lines = lines.to_vec();
            self.plan_input_blocks = blocks.to_vec();
            self.plan_revealed = revealed;
            self.plan_refs = (*self.planned_refs).clone();
            if self.planned_geometry_version != self.buffer.text_version() {
                self.planned_geometry = Rc::new(PlanGeometry::build_owned(&self.planned, lines));
                self.geometry_revision = self.geometry_revision.wrapping_add(1);
                self.planned_geometry_version = self.buffer.text_version();
            }
            self.planned_version = self.buffer.text_version();
            self.planned_key = key;
            return self.planned.clone();
        }

        // Dirty rows: text pointer changed, block kind changed, or the reveal
        // flag changed. Extend the range to a block-safe boundary (see the
        // doc comment): a line edit can flip a neighbouring line's
        // classification (lookahead: setext underlines, GFM tables) or the
        // fence/math state that runs after it.
        let mut lo = usize::MAX;
        let mut hi = 0usize;
        // Whether any row's *block kind* changed. Grouping and the calibration
        // buckets are functions of the block kinds, so an unchanged kind list
        // means the cached geometry is still valid.
        let mut blocks_changed = false;
        let dirty = |i: usize, lo: &mut usize, hi: &mut usize| {
            *lo = (*lo).min(i);
            *hi = (*hi).max(i);
        };
        // Text changes come from the model's tracked dirty range (O(changed)
        // instead of comparing every line's `Arc`), widened by one line on
        // each side because a neighbouring line's classification can depend on
        // the edited text (one-line lookahead).
        if text_changed {
            // 逐行比较 `plan_input_lines` 与当前行的 `Arc` 指针；行号仍需参与
            // `dirty(i, ..)`（它记录的是行下标范围），因此这里保留索引循环，
            // 但把「取行 + 比较」收进一个闭包，避免两处重复同一段逻辑。
            let changed_at = |i: usize| {
                !self
                    .plan_input_lines
                    .get(i)
                    .is_some_and(|l| Arc::ptr_eq(l, &lines[i]))
            };
            match dirty_range {
                Some(r) => {
                    let start = r.start.saturating_sub(1);
                    let end = (r.end + 1).min(lines.len());
                    for i in start..end {
                        if changed_at(i) {
                            dirty(i, &mut lo, &mut hi);
                        }
                    }
                }
                // Unknown range (undo/redo/whole-document replace): compare all.
                None => {
                    for i in 0..lines.len() {
                        if changed_at(i) {
                            dirty(i, &mut lo, &mut hi);
                        }
                    }
                }
            }
        }
        // Which lines' *block kind* changed. This drives both the re-plan
        // window and the geometry gate, and it must be exact.
        //
        // It used to compare only inside the narrow ±1 text window, which is
        // wrong in both directions: the setext restyle rewrites lines far
        // above the edit, and fence/math state propagates far below it, so a
        // genuine structural change could sit outside the window and leave the
        // geometry gate stamping stale grouping as current. (That bug was
        // masked while `mark_dirty` accumulated ranges forever, because the
        // window eventually covered the whole document.)
        //
        // The span to compare comes from the classifier itself
        // ([`Classified::changed`]), which is the only component that knows how
        // far the edit actually propagated. Scanning the whole table instead
        // would be correct but costs a full pass per keystroke — the exact
        // thing the incremental classifier exists to avoid.
        if text_changed {
            let changed = self.planned_classified.changed.clone();
            for i in changed.start.min(self.plan_input_blocks.len())
                ..changed.end.min(self.plan_input_blocks.len())
            {
                if self.plan_input_blocks.get(i) != blocks.get(i) {
                    blocks_changed = true;
                    dirty(i, &mut lo, &mut hi);
                }
            }
        }
        // Reveal changes are enumerated from the two (tiny) sets instead of
        // testing every line: `BTreeSet::contains` is O(log n) per row, which
        // made this loop O(rows × log rows) on a keystroke.
        for l in self.plan_revealed.symmetric_difference(&revealed) {
            dirty(*l, &mut lo, &mut hi);
        }
        // Granular editing reveal depends on the caret column / head line, not
        // only on the line-level reveal flag: moving inside one revealed line
        // (or between two already-revealed selection lines) must re-plan the
        // old and new cursor lines. Toggling whole-document source mode flips
        // every row between granular and raw, including rows already revealed
        // before the toggle.
        if old_key != key {
            if old_key.4 != key.4 {
                if !lines.is_empty() {
                    lo = 0;
                    hi = lines.len() - 1;
                }
            } else if !self.show_source {
                for l in [old_key.0.line, cursor.line] {
                    if l < lines.len() {
                        dirty(l, &mut lo, &mut hi);
                    }
                }
            }
        }
        if lo > hi {
            // Nothing to re-plan (e.g. a cursor move that changed no line's
            // reveal state, like moving inside an already-revealed line).
            self.planned_key = key;
            return self.planned.clone();
        }
        let (lo, hi) = self.expand_dirty_range(lines, blocks, lo, hi);
        // The window above is deliberately narrow (±1 around the edit), but a
        // text edit can flip the classification of lines outside it: the setext
        // restyle reaches backward over a whole paragraph run, and fence/math
        // state propagates forward. Those lines are inside the *expanded* range
        // that is about to be re-planned, so also compare block kinds there —
        // otherwise `blocks_changed` stays false and the geometry gate stamps
        // the stale grouping/`has_table`/ordered numbers as current.
        for i in lo..=hi.min(lines.len().saturating_sub(1)) {
            if self.plan_input_blocks.get(i) != blocks.get(i) {
                blocks_changed = true;
                break;
            }
        }

        // Callout state entering the range: the row before `lo` carries it.
        let (mut prev_was_quote, mut callout_kind) = if lo == 0 {
            (false, None)
        } else {
            let prev = &self.planned[lo - 1];
            (
                matches!(prev.block, Block::Quote { .. }),
                prev.callout.as_ref().map(|c| c.kind),
            )
        };
        let _ = &mut prev_was_quote;
        let _ = &mut callout_kind;
        let mut replanned = plan_range(
            lines,
            &self.planned_classified,
            &self.planned_refs,
            &revealed,
            &reveal,
            lo,
            hi + 1,
            prev_was_quote,
            callout_kind,
        );
        for row in &mut replanned {
            strip_callout_prefix(row, lines.get(row.line).map(|l| l.as_str()).unwrap_or(""));
        }

        // Snapshot the new kinds before consuming the rows, and the old kinds
        // **before** the splice overwrites them. Reading the old kind back out
        // of `self.planned` after splicing compares the new rows against
        // themselves, which made this test vacuously false and left the
        // geometry gate relying on `blocks_changed` alone.
        let replanned_kinds: Vec<RowKind> = replanned.iter().map(|r| r.plan.kind.clone()).collect();
        let previous_kinds: Vec<Option<RowKind>> = (lo..=hi)
            .map(|i| self.planned.get(i).map(|r| r.plan.kind.clone()))
            .collect();

        // Splice in place. `make_mut` copies the pointer table only when the
        // previous frame still holds a clone; it never copies row contents.
        let planned = Rc::make_mut(&mut self.planned);
        for (off, row) in replanned.into_iter().enumerate() {
            if let Some(slot) = planned.get_mut(lo + off) {
                *slot = Rc::new(row);
            }
        }
        // Refresh the input snapshot for the spliced rows only.
        for i in lo..=hi {
            if let Some(l) = self.plan_input_lines.get_mut(i) {
                l.clone_from(&lines[i]);
            }
            if let Some(b) = self.plan_input_blocks.get_mut(i) {
                b.clone_from(&blocks[i]);
            }
        }
        self.plan_revealed = revealed;

        // Geometry inputs are the block kinds, the per-row `RowKind`
        // (ordered-list numbers, list indent columns) and the mermaid block
        // sources. A plain paragraph edit changes none of them, so the cached
        // geometry stays valid — rebuilding it is ~0.8 ms at 20k rows, which
        // would otherwise dominate the remaining keystroke cost.
        // A kind change invalidates the calibration buckets; an ordered-list
        // row in the range can shift the *display* numbers of every later
        // ordered item (the counter is sequential), even though those rows'
        // own kinds are unchanged.
        let kinds_changed = replanned_kinds
            .iter()
            .zip(previous_kinds.iter())
            .any(|(kind, old)| old.as_ref() != Some(kind))
            || replanned_kinds
                .iter()
                .any(|k| matches!(k, RowKind::Ordered { .. }));
        // Mermaid sources live in the geometry, so any edit inside a mermaid
        // block's fence-to-close span invalidates it.
        let mermaid_touched = self.planned_geometry.mermaid_blocks.iter().any(|b| {
            let start = b.block_id;
            let end = b
                .code_rows
                .last()
                .copied()
                .map_or(start, |last| last.max(start))
                + 1;
            lo <= end && hi >= start
        });
        if self.planned_geometry_version != self.buffer.text_version()
            && (blocks_changed || kinds_changed || mermaid_touched)
        {
            self.planned_geometry = Rc::new(PlanGeometry::build_owned(&self.planned, lines));
            self.geometry_revision = self.geometry_revision.wrapping_add(1);
            self.planned_geometry_version = self.buffer.text_version();
        } else if self.planned_geometry_version != self.buffer.text_version() {
            // Inputs unchanged: keep the geometry but re-stamp the version so
            // the next edit still sees a fresh cache.
            self.planned_geometry_version = self.buffer.text_version();
        }
        self.planned_version = self.buffer.text_version();
        self.planned_key = key;
        // Consume the marks: this plan accounted for all of them (the exact
        // block comparison above covers the whole document, and the text scan
        // covered the model's range). `mark_dirty` merges ranges monotonically,
        // so without this the window grows to the span of every edit in the
        // session — measured at ~8k `Arc` + ~8k block comparisons per keystroke
        // on an 8k-line document, which defeats the incremental planner.
        self.buffer.take_dirty_range();
        self.planned.clone()
    }

    /// Widen a dirty row range to the smallest range that can be re-planned
    /// without depending on rows outside it.
    ///
    /// Block classification has one line of lookahead (setext underlines, GFM
    /// table headers) and threads fence/math/frontmatter state forward, so:
    ///
    /// * a **line edit** (`lo..=hi` came from a text change) must extend to the
    ///   enclosing "run" — the maximal span with no blank line and no
    ///   fence/math/frontmatter boundary — because that is the largest region
    ///   whose block kinds can flip from one line's text.
    /// * a **reveal-only** change affects just the flagged rows.
    fn expand_dirty_range(
        &self,
        lines: &[Line],
        blocks: &[Block],
        lo: usize,
        hi: usize,
    ) -> (usize, usize) {
        let text_changed = self.planned_version != self.buffer.text_version();
        if !text_changed {
            // Reveal-only: the block kinds are unchanged, so only the flagged
            // rows need re-planning.
            return (lo, hi);
        }
        let mut lo = lo;
        let mut hi = hi;
        // Backwards over the preceding run.
        while lo > 0 {
            let prev = lo - 1;
            if lines.get(prev).is_none_or(|l| l.trim().is_empty()) {
                break;
            }
            // A fence/math/frontmatter boundary is self-delimiting: stop
            // before it (its own plan does not depend on this run's text).
            if matches!(
                blocks.get(prev),
                Some(
                    Block::Fence { .. }
                        | Block::CodeLine
                        | Block::Math { .. }
                        | Block::MathDelim { .. }
                        | Block::FrontMatter
                )
            ) {
                break;
            }
            lo = prev;
        }
        // Forwards over the following run.
        while hi + 1 < lines.len() {
            let next = hi + 1;
            if lines.get(next).is_none_or(|l| l.trim().is_empty()) {
                break;
            }
            if matches!(
                blocks.get(next),
                Some(
                    Block::Fence { .. }
                        | Block::CodeLine
                        | Block::Math { .. }
                        | Block::MathDelim { .. }
                        | Block::FrontMatter
                )
            ) {
                break;
            }
            hi = next;
        }
        // A partially included self-delimiting run (fence / `$$` math /
        // frontmatter) must be widened to cover the whole run: every line in
        // it depends on the run's *opening* state, so editing the opener
        // changes the code lines' `RowKind::Code { lang }` (which drives
        // tree-sitter) and editing a code line can change where the run ends.
        self.run_bounds(blocks, lo, hi)
    }

    /// Widen `lo..=hi` to cover any fence / math / frontmatter run it touches.
    fn run_bounds(&self, blocks: &[Block], lo: usize, hi: usize) -> (usize, usize) {
        let in_run = |b: Option<&Block>| {
            matches!(
                b,
                Some(
                    Block::Fence { .. }
                        | Block::CodeLine
                        | Block::Math { .. }
                        | Block::MathDelim { .. }
                        | Block::FrontMatter
                )
            )
        };
        // Only widen when the range actually touches such a run.
        let touches = (lo..=hi).any(|i| in_run(blocks.get(i)));
        if !touches {
            return (lo, hi);
        }
        let mut lo = lo;
        let mut hi = hi;
        // A run's boundaries are the nearest lines that are *not* part of it.
        while lo > 0 && in_run(blocks.get(lo - 1)) {
            lo -= 1;
        }
        while hi + 1 < blocks.len() && in_run(blocks.get(hi + 1)) {
            hi += 1;
        }
        (lo, hi)
    }

    fn after_edit(&mut self, cx: &mut Context<Self>) {
        // 搜索/替换等程序化移动可能把光标送进图模式块（源码未渲染）：
        // 统一夹出块外，保证「编辑只能经『源码』tab」不被旁路。
        self.clamp_cursor_out_of_image_blocks(cx);
        // Slash menu highlight resets on every edit (Up/Down move through
        // `after_move`, which preserves it); the query itself re-derives
        // from the buffer each frame.
        self.slash_index = 0;
        let version = self.buffer.text_version();
        if version != self.emitted_version {
            self.refresh_vim_text();
            self.emitted_version = self.buffer.text_version();
            // 查找面板的匹配跟随文档（`InputState::update_search` parity）。
            //
            // 面板关着时**完全跳过**：没有面板就没有匹配要维护，全文
            // `Rope::from(text)` + 重扫纯属浪费（这是每击键一次的 O(文档)）。
            // 面板开着时也走防抖：连续打字只在停顿后重扫一次最终文本，
            // 高亮延迟一帧不影响「边打字边看匹配」的体感。
            if let Some(panel) = self.search_panel.clone() {
                let panel_open = panel.read(cx).is_open();
                if panel_open {
                    let version = self.buffer.text_version();
                    if self.search_sync_version != Some(version) {
                        self.search_sync_version = Some(version);
                        let weak = cx.entity().downgrade();
                        cx.spawn(async move |_this, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(Self::SEARCH_SYNC_DEBOUNCE_MS))
                                .await;
                            let _ = weak.update(cx, |view, cx| {
                                view.flush_search_sync(cx);
                            });
                        })
                        .detach();
                    }
                }
            }
            cx.emit(LiveViewEvent::Change {
                version: self.buffer.text_version(),
            });
        }
        cx.notify();
        cx.stop_propagation();
    }

    fn after_move(&mut self, cx: &mut Context<Self>) {
        // 图模式 mermaid 块是移动禁区（源码行未渲染）：Up/Down 越过、
        // 搜索跳转/点击落进来时夹到块外——光标永远不驻留在隐藏源码里。
        self.clamp_cursor_out_of_image_blocks(cx);
        let line = self.buffer.cursor().line;
        self.unfold_containing_line(line);
        cx.notify();
        cx.stop_propagation();
    }

    /// True when the cursor's row is source-only (code / fence / table /
    /// frontmatter): rich inline toggles (Cmd+B/I/K) must insert literally
    /// there instead of wrapping. Reads the last frame's plan for document
    /// context (fences are only knowable with it).
    fn cursor_is_source_only(&self) -> bool {
        let line = self.buffer.cursor().line;
        self.planned
            .iter()
            .find(|r| r.line == line)
            .is_some_and(|r| crate::editor::markdown_live::interactions::is_source_only(&r.block))
    }

    /// Open slash-command menu `(query, SLASH_COMMANDS indices)` when the
    /// cursor sits in a `<=3 spaces + /query` trigger with no selection
    /// and the query isn't Esc-suppressed. Typora/Notion `/` parity.
    fn slash_menu(&mut self) -> Option<(String, Vec<usize>)> {
        if self.read_only || self.buffer.selection().is_some() {
            return None;
        }
        let cur = self.buffer.cursor();
        let line_text = self.buffer.line(cur.line)?;
        let query = slash_query_for(line_text, cur.col, false)?;
        if self.slash_suppress.as_deref() == Some(query.as_str()) {
            return None;
        }
        let mut items = slash_items(&query);
        if items.is_empty() {
            return None;
        }
        if query.is_empty() {
            // 最近使用排最前，其余保持原表顺序。
            let mut ordered: Vec<usize> = Vec::with_capacity(items.len());
            for r in &self.slash_recent {
                if items.contains(r) && !ordered.contains(r) {
                    ordered.push(*r);
                }
            }
            for i in items {
                if !ordered.contains(&i) {
                    ordered.push(i);
                }
            }
            items = ordered;
        }
        Some((query, items))
    }

    /// Apply slash command `cmd_ix`: replace the `/query` before the
    /// cursor with the snippet. Fenced code parks the cursor inside the
    /// block; links park it between the parens.
    fn apply_slash(&mut self, cmd_ix: usize, cx: &mut Context<Self>) {
        let Some(cmd) = SLASH_COMMANDS.get(cmd_ix) else {
            return;
        };
        let (insert, back, middle) = (cmd.insert, cmd.back, cmd.middle);
        let cur = self.buffer.cursor();
        let line_text = self
            .buffer
            .line(cur.line)
            .map(str::to_string)
            .unwrap_or_default();
        let col = cur.col.min(line_text.chars().count());
        let end_byte = byte_for_col(&line_text, col);
        let indent = line_text
            .bytes()
            .take_while(|&b| b == b' ')
            .count()
            .min(end_byte);
        let start = Pos::new(cur.line, col_for_byte(&line_text, indent));
        let end = Pos::new(cur.line, col);
        self.edit(cx, |m| m.replace_range(start, end, insert));
        if middle {
            self.edit(cx, |m| m.move_to(cur.line + 1, usize::MAX, false));
        } else {
            for _ in 0..back {
                self.edit(cx, |m| m.move_left(false));
            }
        }
        self.slash_recent.retain(|r| *r != cmd_ix);
        self.slash_recent.insert(0, cmd_ix);
        self.slash_recent.truncate(3);
        self.slash_index = 0;
        self.after_edit(cx);
    }

    // ---- 链接/图片/锚点路径补全 -----------------------------------------

    fn suggest_base_dir(&self) -> Option<PathBuf> {
        self.doc_path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| self.image_roots.first().cloned())
            .or_else(|| std::env::current_dir().ok())
    }

    fn suggest_context_key(&self) -> Option<String> {
        let cur = self.buffer.cursor();
        let line = self.buffer.line(cur.line)?;
        let ctx = suggest::context(line, cur.col)?;
        Some(format!(
            "{}:{}:{}:{:?}",
            cur.line, ctx.start, ctx.end, ctx.mode
        ))
    }

    /// Active link/image/anchor destination suggestions + selected index
    /// source. `None` when not inside an unclosed `](`.
    fn suggest_menu(&mut self) -> Option<(suggest::SuggestContext, Vec<suggest::Suggestion>)> {
        if self.read_only || self.buffer.selection().is_some() {
            return None;
        }
        let cur = self.buffer.cursor();
        let line = self.buffer.line(cur.line)?.to_string();
        let Some(ctx) = suggest::context(&line, cur.col) else {
            self.suggest_suppress = None;
            self.suggest_basis = None;
            return None;
        };
        let key = format!("{}:{}:{}:{:?}", cur.line, ctx.start, ctx.end, ctx.mode);
        if self.suggest_suppress.as_deref() == Some(key.as_str()) {
            return None;
        }
        let items = match ctx.mode {
            suggest::SuggestMode::Anchor => {
                let rows = self.planned_rows(false);
                let headings = outline_entries(rows.as_slice());
                suggest::heading_suggestions(&headings, &ctx.query)
            }
            _ => {
                let base = self.suggest_base_dir()?;
                suggest::file_suggestions(&base, &ctx.query, ctx.mode)
            }
        };
        if items.is_empty() {
            return None;
        }
        let basis = (cur.line, ctx.start, ctx.query.clone(), ctx.mode);
        if self.suggest_basis.as_ref() != Some(&basis) {
            self.suggest_index = 0;
            self.suggest_basis = Some(basis);
        }
        self.suggest_index = self.suggest_index.min(items.len() - 1);
        Some((ctx, items))
    }

    fn apply_suggestion(
        &mut self,
        ctx: &suggest::SuggestContext,
        item: &suggest::Suggestion,
        cx: &mut Context<Self>,
    ) {
        let line = self.buffer.cursor().line;
        self.edit(cx, |m| {
            m.move_to(line, ctx.start, false);
            m.move_to(line, ctx.end, true);
            m.insert(&item.insert);
        });
        self.after_edit(cx);
        self.suggest_suppress = self.suggest_context_key();
        self.suggest_basis = None;
        self.suggest_index = 0;
    }

    /// Auto-pair brackets/quotes (Typora parity): closers skip over an
    /// identical char ahead, opens wrap the selection or insert a pair
    /// with the cursor inside. Quotes pair only at word boundaries so
    /// `don't` stays literal; a backtick after a backtick stays literal
    /// so triple-backtick fences type naturally. True when handled.
    /// Return `(open_line, close_line)` if `line` is inside or on a fenced code block.
    fn fence_bounds_at(&self, line: usize) -> Option<(usize, Option<usize>)> {
        let idx = self.planned.iter().position(|r| r.line == line)?;
        match &self.planned[idx].block {
            Block::CodeLine | Block::Fence { .. } => {}
            _ => return None,
        }
        let mut open_idx = idx;
        while !matches!(self.planned[open_idx].block, Block::Fence { open: true, .. }) {
            if open_idx == 0 {
                return None;
            }
            open_idx -= 1;
        }
        let open_line = self.planned[open_idx].line;
        let mut close_line = None;
        for row in self.planned.iter().skip(open_idx + 1) {
            match &row.block {
                Block::CodeLine => continue,
                Block::Fence { open: false, .. } => {
                    close_line = Some(row.line);
                    break;
                }
                _ => break,
            }
        }
        Some((open_line, close_line))
    }

    fn try_autopair(&mut self, ch: char, cx: &mut Context<Self>) -> bool {
        const OPENS: [(char, char); 11] = [
            ('(', ')'),
            ('[', ']'),
            ('{', '}'),
            ('"', '"'),
            ('\'', '\''),
            ('`', '`'),
            ('【', '】'),
            ('「', '」'),
            ('《', '》'),
            ('“', '”'),
            ('（', '）'),
        ];
        const CLOSERS: [char; 8] = [')', ']', '}', '】', '」', '》', '”', '）'];
        // 中文全角快捷语法（＃+空格、》+空格、··· 围栏）与第 3 个反引号/波浪号即时补全闭合围栏。
        if self.buffer.selection().is_none() {
            let cur = self.buffer.cursor();
            let in_fence = self.fence_bounds_at(cur.line).is_some();
            if matches!(ch, '`' | '~') {
                let closed = self.edit(cx, |m| try_auto_close_fence_char(m, ch, in_fence));
                if closed {
                    return true;
                }
            }
            if matches!(ch, ' ' | '　' | '·') {
                let converted = self.edit(cx, |m| try_cjk_markdown_shortcut(m, ch, in_fence));
                if converted {
                    return true;
                }
            }
        }
        if self.buffer.selection().is_some() {
            if let Some((open, close)) = OPENS.iter().find(|(o, _)| *o == ch).copied() {
                self.edit(cx, |m| {
                    m.wrap_selection(open, close);
                });
                return true;
            }
            return false;
        }
        if CLOSERS.contains(&ch) {
            self.edit(cx, |m| {
                m.insert_closer(ch);
            });
            return true;
        }
        let Some((open, close)) = OPENS.iter().find(|(o, _)| *o == ch).copied() else {
            return false;
        };
        if open != close {
            self.edit(cx, |m| m.insert_pair(open, close));
            return true;
        }
        // Symmetric quote/backtick.
        let cur = self.buffer.cursor();
        let src = self.buffer.line(cur.line).unwrap_or("");
        let chars: Vec<char> = src.chars().collect();
        let ahead = chars.get(cur.col.min(chars.len())).copied();
        let behind = cur.col.checked_sub(1).and_then(|i| chars.get(i)).copied();
        let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        if ahead == Some(ch) {
            self.edit(cx, |m| m.move_right(false));
        } else if ch == '`' && behind == Some('`') {
            self.edit(cx, |m| m.insert(&ch.to_string()));
        } else if word(behind) || word(ahead) {
            self.edit(cx, |m| m.insert(&ch.to_string()));
        } else {
            self.edit(cx, |m| m.insert_pair(open, close));
        }
        true
    }

    // ---- dead-zone hit fallback (B4/B5) ---------------------------------

    /// The rendered row element whose band contains (or is nearest to)
    /// window-space `y`, as a source-line range. Uses the scroll handle's
    /// per-child bounds (document space) and the current offset.
    fn nearest_row_for_y(&self, y: Pixels) -> Option<(usize, usize)> {
        let n = self.row_targets.len();
        if n == 0 {
            return None;
        }
        let doc_y = f32::from(y) - f32::from(self.scroll.offset().y);
        // Virtualized: clicks landing on spacers (unrendered territory)
        // map through prefix sums to the group under the cursor instead of
        // snapping to the nearest *rendered* row.
        if !self.virt_prefix.is_empty() && !self.virt_group_lines.is_empty() {
            let g = self.virt_group_lines.len();
            let rendered_top = self.virt_prefix[self.virt_lo.min(g)];
            let rendered_bot = self.virt_prefix[(self.virt_hi + 1).min(g)];
            if doc_y < rendered_top || doc_y > rendered_bot {
                let total = self.virt_prefix[g];
                let y = doc_y.clamp(0.0, total);
                let mut gi = g - 1;
                for (i, w) in self.virt_prefix.windows(2).enumerate() {
                    if y < w[1] || i == g - 1 {
                        gi = i;
                        break;
                    }
                }
                return Some(self.virt_group_lines[gi.min(g - 1)]);
            }
        }
        // Rendered rows live after the top spacer (if any) in the scroll
        // column's child list.
        let base = self.virt_top_off;
        let mut best: Option<(usize, f32)> = None;
        for ix in 0..n {
            let Some(b) = self.scroll.bounds_for_item(ix + base) else {
                continue;
            };
            let (top, bottom) = (f32::from(b.top()), f32::from(b.bottom()));
            if doc_y >= top && doc_y <= bottom {
                return Some(self.row_targets[ix]);
            }
            let dist = if doc_y < top {
                top - doc_y
            } else {
                doc_y - bottom
            };
            if best.is_none_or(|(_, d)| dist < d) {
                best = Some((ix, dist));
            }
        }
        best.map(|(ix, _)| self.row_targets[ix])
    }

    /// Resolve a click to a concrete source line: the row element range
    /// from [`Self::nearest_row_for_y`], then the line within the range
    /// whose recorded layout band contains the click.
    fn line_for_click(&self, position: gpui::Point<Pixels>) -> Option<usize> {
        let (a, b) = self.nearest_row_for_y(position.y)?;
        for line in a..=b {
            if let Some(info) = self.row_layouts.get(&line) {
                let lb = info.layout.bounds();
                if position.y >= lb.top() && position.y <= lb.bottom() {
                    return Some(line);
                }
            }
        }
        Some(a)
    }

    /// Column for a fallback click on `line`: through the recorded layout
    /// when one exists (x-precise like a real text click), else line end.
    fn col_for_click(&self, line: usize, position: gpui::Point<Pixels>) -> usize {
        let (Some(info), Some(row), Some(text)) = (
            self.row_layouts.get(&line),
            self.planned.iter().find(|r| r.line == line),
            self.buffer.line(line),
        ) else {
            return usize::MAX;
        };
        let b = info.layout.bounds();
        let y = position.y.clamp(b.top(), b.bottom() - px(1.));
        let x = position.x.max(b.left());
        let vis = match info.layout.index_for_position(gpui::point(x, y)) {
            Ok(ix) | Err(ix) => ix.min(info.text_len),
        };
        let src = src_for_vis(&row.plan.segs, vis);
        col_for_byte(text, src)
    }

    /// Root-level fallback for clicks that no `LiveLine`/row element
    /// claimed: margins between rows, card paddings, areas past EOL.
    /// Mirrors guise's continuous `hit()` — every click in the document
    /// area lands the cursor somewhere sensible.
    fn on_fallback_mouse_down(
        &mut self,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Only claim clicks inside the document scroll area; everything
        // else (app chrome, other panes) keeps bubbling.
        let sb = self.scroll.bounds();
        if ev.position.y < sb.top() || ev.position.y > sb.bottom() {
            return;
        }
        window.focus(&self.focus, cx);
        self.goal_x = None;
        let Some(line) = self.line_for_click(ev.position) else {
            return;
        };
        // 点击图模式 mermaid 图片区：无文本可落点，不移动光标
        //（仍聚焦并停冒泡——但绝不会把光标放进隐藏源码里）。
        if self.line_in_mermaid_image(line) {
            cx.stop_propagation();
            return;
        }
        let col = self.col_for_click(line, ev.position);
        let shift = ev.modifiers.shift;
        let click_count = ev.click_count;
        // Pointer-driven: never scroll (see `edit_no_scroll`).
        self.edit_no_scroll(cx, |m| {
            m.move_to(line, col, shift);
            if !shift {
                if click_count == 2 {
                    m.select_word();
                } else if click_count > 2 {
                    m.select_line();
                }
            }
        });
        self.selecting = click_count <= 1;
        cx.stop_propagation();
        cx.notify();
    }

    /// Fallback for drags through zones no `LiveLine` covers (blank rows,
    /// margins): keep the selection extending to the nearest line.
    ///
    /// Table rows need care. A cell's `cell_div` claims drags over its own box,
    /// but this fallback also fires for pointer positions outside the *first*
    /// row element's band — which includes the whole grid below that first row.
    /// Mapping such a position with [`Self::col_for_click`] uses whole-line
    /// geometry (the rendered row, not the cell), so it lands on column 0 and
    /// **overwrites** the precise column the cell drag just set. The user sees
    /// the caret refuse to follow the mouse and the selection snap back to the
    /// start of the row. So when the drag is already inside a table, defer to
    /// the cell path: extend within the pointer's own cell only.
    pub(crate) fn on_fallback_drag(
        &mut self,
        position: gpui::Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if !self.selecting {
            return;
        }
        // 正在拖滚动条（表格/图的横向条）：不扩展选区。滚动条的按下监听会
        // `stop_propagation`，但拖拽起点若落在行上（行监听先注册、先跑），
        // `selecting` 已经被置位，这里必须让行。
        if self.h_scroll.any_dragging(cx) {
            return;
        }
        let Some(line) = self.line_for_click(position) else {
            return;
        };
        // 拖拽扫过图模式图片区：忽略（保持光标在块外），不扩展进隐藏源码。
        if self.line_in_mermaid_image(line) {
            return;
        }
        // spec #6：锚点在表内、目标越出该表 → 不延伸（避免跨块选区毁表）。
        if self.drag_cross_table(line) {
            return;
        }
        // In-table: map through the pointer's cell when one owns this position,
        // so the endpoint stays cell-precise instead of collapsing to column 0.
        // (`cell_hits` is written during paint for every rendered cell.)
        if self.line_is_table(line)
            && let Some(col) = self.cell_col_at_any(line, position)
        {
            self.edit_no_scroll(cx, |m| m.move_to(line, col, true));
            return;
        }
        let col = self.col_for_click(line, position);
        self.edit_no_scroll(cx, |m| m.move_to(line, col, true));
    }

    /// The cell column under `position` on `line`, whichever cell of that row
    /// contains it.
    ///
    /// [`Self::cell_col_at`] needs the cell's own `(line, col)` key, which the
    /// fallback path does not know; this finds the owning cell by hit box.
    fn cell_col_at_any(&self, line: usize, position: gpui::Point<Pixels>) -> Option<usize> {
        // Try each recorded cell of this row; their text boxes do not overlap.
        let mut keys: Vec<usize> = self
            .cell_hits
            .keys()
            .filter(|(l, _)| *l == line)
            .map(|(_, c)| *c)
            .collect();
        keys.sort_unstable();
        for col in keys {
            let hit = self.cell_hits.get(&(line, col))?;
            if position.y >= hit.text_bounds.top()
                && position.y <= hit.text_bounds.bottom()
                && position.x >= hit.text_bounds.left()
                && position.x <= hit.text_bounds.right()
            {
                return self.cell_col_at(line, col, position);
            }
        }
        None
    }

    // ---- mermaid 图模式禁区（严格 tab-only：图可见时源码不可编辑） -------

    // ---- 表格单元格编辑（点击格内直接改，不退回源码） -------------------

    /// 供 `LiveLine` 的单元格模式取整行文本（映射需要 char 列）。
    pub(crate) fn line_text(&self, line: usize) -> Option<String> {
        self.buffer.line(line).map(str::to_string)
    }

    /// 窗口坐标 → `(line, col)` 格的行内 char 列（spec #6）。映射走本格
    /// LiveLine 的帧内记录 [`CellHit`]：文本右侧空白 → 文本末、左侧空白
    /// → 文本首、中间 → 字形位置，再经 segs 换回源列并夹进本格内容
    /// （空格 segs 为空时防落回管道上）。格盒本身的认领由 `cell_div`
    /// 的命中框负责（含内边距/未填满区域），这里不做格间判定。
    pub(crate) fn cell_col_at(
        &self,
        line: usize,
        col: usize,
        position: gpui::Point<Pixels>,
    ) -> Option<usize> {
        let hit = self.cell_hits.get(&(line, col))?;
        let raw = if position.x >= hit.text_bounds.right() {
            hit.text_len
        } else if position.x < hit.text_bounds.left() {
            0
        } else {
            match hit.layout.index_for_position(position) {
                Ok(ix) | Err(ix) => ix.min(hit.text_len),
            }
        };
        let src_byte = src_for_vis(&hit.segs, raw).clamp(hit.content.start, hit.content.end);
        let out = col_for_byte(&self.line_text(line)?, src_byte);
        // 空格/映射越界时夹回本格内容（绝不允许光标停在管道上）。
        Some(match self.table_cell_content_at(line, out) {
            Some((cs, ce)) => out.clamp(cs, ce),
            None => out,
        })
    }

    /// 光标所在单元格的**内容 char 列范围**（去 padding），用于把双击选词
    /// / 三击选格夹在格内。光标不在表格格里时返回 `None`。
    fn table_cell_content_at(&self, line: usize, col: usize) -> Option<(usize, usize)> {
        let text = self.buffer.line(line)?;
        let spans = table_cell_spans(text);
        let byte = byte_for_col(text, col);
        let (s, e) = spans
            .iter()
            .copied()
            .find(|(s, e)| byte >= *s && byte <= *e)
            .or_else(|| spans.iter().copied().find(|(s, _)| *s >= byte))
            .or_else(|| spans.last().copied())?;
        let raw = &text[s..e];
        let lead = raw.len() - raw.trim_start().len();
        let trail = raw.len() - raw.trim_end().len();
        let cs = col_for_byte(text, s + lead);
        let ce = col_for_byte(text, (e - trail).max(s + lead));
        Some((cs, ce.max(cs)))
    }

    /// 单元格内的点击：把光标放到格内对应位置（不再整块跳回源码首行）。
    pub(crate) fn on_table_cell_mouse_down(
        &mut self,
        line: usize,
        col: usize,
        click_count: usize,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        self.goal_x = None;
        // 双击选词 / 三击选格：都夹在本格内容范围内（Typora 表格语义：
        // 双击选格内的词，三击选整个单元格内容，而不是整行含管道）。
        let cell_range = self.table_cell_content_at(line, col);
        // Pointer-driven: never scroll (see `edit_no_scroll`).
        self.edit_no_scroll(cx, |m| {
            m.move_to(line, col, shift);
            if !shift {
                if click_count == 2 {
                    if let Some((s, e)) = cell_range {
                        m.select_word_within(s, e);
                    } else {
                        m.select_word();
                    }
                } else if click_count > 2 {
                    if let Some((s, e)) = cell_range {
                        m.select_range(s, e);
                    } else {
                        m.select_line();
                    }
                }
            }
        });
        self.selecting = click_count <= 1;
        cx.stop_propagation();
        cx.notify();
    }

    /// 光标落在表格行的**管道或 padding 空白**上时，移到最近的格内容位置。
    ///
    /// 表格里光标只应停在格内容上（Typora 语义）：`|` 与格间空格不是可停靠
    /// 位置。只在光标已落在某个格内容里时保持不动，否则夹到相邻格内容。
    fn clamp_cursor_off_table_pipe(&mut self, cx: &mut Context<Self>) {
        let cur = self.buffer.cursor();
        if !self.line_is_table(cur.line) {
            return;
        }
        let Some((cs, ce)) = self.table_cell_content_at(cur.line, cur.col) else {
            return;
        };
        if cur.col >= cs && cur.col <= ce {
            return;
        }
        // 夹到格内容里（优先光标右侧的格内容，与前进方向一致）。
        let target = if cur.col < cs { cs } else { ce };
        self.edit(cx, |m| m.move_to(cur.line, target, false));
    }

    /// 拖拽延伸目标 `target_line` 是否越出锚点所在的表块（spec #6 的成形
    /// 前提）：表外按下拖进格、表内拖到表外、或拖进另一张表都会形成**跨块**
    /// 选区，而跨块删除会按行拼接、毁掉表格结构 —— 一律不延伸（与「拖到
    /// 无单元格监听的区域时选区自然冻结」的既有表现一致）。普通文字段落间
    /// 的拖拽（两端都不在表里）不受影响。
    fn drag_cross_table(&self, target_line: usize) -> bool {
        // 用上一帧的 `planned` 分类（拖拽是每帧鼠标移动的热路径，不能在这里
        // 重跑 O(n) 全文档分类）；无表格的文档直接零额外开销。
        let flags = self.table_line_flags();
        if !flags.iter().any(|f| *f) {
            return false;
        }
        let lines: Vec<Line> = self.buffer.lines().to_vec();
        // 锚点 = 拖拽起点（退化为光标，覆盖 down 后尚未扩展的首帧）。
        let anchor_line = self
            .buffer
            .model()
            .anchor()
            .map(|p| p.line)
            .unwrap_or_else(|| self.buffer.cursor().line);
        let blk = |l: usize| {
            crate::editor::markdown_live::table_ops::table_block_range_flagged(&lines, &flags, l)
        };
        let anchor_blk = blk(anchor_line);
        let target_blk = blk(target_line);
        anchor_blk != target_blk && (anchor_blk.is_some() || target_blk.is_some())
    }

    /// 单元格内拖拽：把选区终点扩到**指针所在格**的对应位置（spec #6：
    /// 端点由 `cell_div` 的元素级监听按命中格给出，不再夹回起点格 ——
    /// 跨格选区由此成形；跨块延伸由 [`Self::drag_cross_table`] 拦下）。
    pub(crate) fn on_table_cell_drag(&mut self, line: usize, col: usize, cx: &mut Context<Self>) {
        if !self.selecting {
            return;
        }
        if self.drag_cross_table(line) {
            return;
        }
        self.edit_no_scroll(cx, |m| m.move_to(line, col, true));
    }

    /// Typora：表格里 Cmd/Ctrl+A 只选**当前格**内容（不升级到整表/整文档）；
    /// 表格外返回 `false`，由调用方走整篇全选。返回 `true` 表示已处理。
    fn select_table_cell_contents(&mut self, cx: &mut Context<Self>) -> bool {
        let cur = self.buffer.cursor();
        // 必须真的在表格行上：`table_cell_content_at` 对普通行也会成功
        //（无管道时退化成整行一个 span），不守卫会吞掉表格外的 Cmd+A。
        if !self.line_is_table(cur.line) {
            return false;
        }
        let Some((cs, ce)) = self.table_cell_content_at(cur.line, cur.col) else {
            return false;
        };
        self.edit(cx, |m| m.select_range(cs, ce));
        cx.notify();
        true
    }

    /// Typora spec #15：表格内光标**折叠**时 Cmd/Ctrl+C = `lineWiseCopyCut`
    /// 整行复制——选中该行并把源码写进剪贴板；有选区/表外则原样复制选区。
    fn copy_selection_or_table_row(&mut self, cx: &mut Context<Self>) {
        if self.buffer.selection().is_none() && self.select_table_row(cx) {
            if let Some(t) = self.selected_source_text() {
                cx.write_to_clipboard(ClipboardItem::new_string(t));
            }
        } else if let Some(t) = self.selected_source_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(t));
        }
    }

    /// Typora：Cmd/Ctrl+L 选**整行**（含所有格与管道）。返回 `true` 表示
    /// 已处理（光标在表格里）。
    fn select_table_row(&mut self, cx: &mut Context<Self>) -> bool {
        let cur = self.buffer.cursor();
        if !self.line_is_table(cur.line) {
            return false;
        }
        let len = self
            .buffer
            .line(cur.line)
            .map(|l| l.chars().count())
            .unwrap_or(0);
        self.edit(cx, |m| m.select_range(0, len));
        cx.notify();
        true
    }

    /// Typora spec #12（哨兵退格）：光标在**格内容起点**按退格 ——
    /// - **空**格 → 跳到流序上一格**末**（不删字符、不合并单元格）；
    ///   表格首格且整表为空 → 删除整个表格；首格但表非空 → 原地消费；
    /// - **非空**格 → 命中零宽哨兵，消费按键但**什么都不删**。
    ///
    /// 不在格内容起点、或不在表格 → 返回 `false`，走通用退格。
    fn table_backspace_at_start(&mut self, cx: &mut Context<Self>) -> bool {
        let cur = self.buffer.cursor();
        let lines: Vec<Line> = self.buffer.lines().to_vec();
        // 预先算出「哪些行是表格行」，闭包不再借用 `self`（`self.edit`
        // 需要可变借用，闭包持不可变借用会冲突）。
        let table_lines = self.table_line_flags();
        let is_table = |l: usize| table_lines.get(l).copied().unwrap_or(false);
        let Some((row, col, (cs, _))) = table_cell_at(&lines, &is_table, cur.line, cur.col) else {
            return false;
        };
        if cur.col > cs {
            return false;
        }
        // 该格内容（去 padding）为空吗？
        let cell_empty = lines
            .get(cur.line)
            .map(|l| l.as_str())
            .and_then(|text| {
                table_cell_bounds(text)
                    .get(col)
                    .map(|&(s, e)| text[s..e].trim().is_empty())
            })
            .unwrap_or(false);
        if !cell_empty {
            // 非空格首：Typora 命中零宽哨兵 → 消费但无操作（不跳、不删）。
            return true;
        }
        // 空格 → 流序上一格末：同行前一格，或上一行末格。
        let (prev_row, prev_col) = if col > 0 {
            (row, col - 1)
        } else {
            match row.checked_sub(1) {
                Some(r) => (r, usize::MAX),
                None => {
                    // 表格首格：整表为空 → 删除整张表；否则原地消费。
                    use crate::editor::markdown_live::table_ops as t;
                    if let Some(block) = t::table_block_range(&lines, cur.line)
                        && table_block_all_empty(&lines, block)
                    {
                        self.run_table_op(cx, t::delete_table);
                    }
                    return true;
                }
            }
        };
        let prev_col = if prev_col == usize::MAX {
            let Some(l) = table_row_line(&lines, &is_table, cur.line, prev_row) else {
                return true;
            };
            table_cell_bounds(lines.get(l).map(|l| l.as_str()).unwrap_or(""))
                .len()
                .saturating_sub(1)
        } else {
            prev_col
        };
        let moved = self.edit(cx, |m| {
            table_goto_cell(
                m, &lines, &is_table, cur.line, prev_row, prev_col, true, false,
            )
        });
        if moved {
            self.after_move(cx);
        }
        true
    }

    // ---- 代码块卡片工具（换行 / 行号 / 语言切换） -----------------------

    /// 切换代码块「自动换行」（按围栏首行行号记账；视图偏好）。
    fn toggle_code_wrap(&mut self, block_id: usize, cx: &mut Context<Self>) {
        if !self.code_wrap_blocks.remove(&block_id) {
            self.code_wrap_blocks.insert(block_id);
        }
        cx.notify();
    }

    /// 切换代码块「显示行号」。
    fn toggle_code_line_numbers(&mut self, block_id: usize, cx: &mut Context<Self>) {
        if !self.code_line_numbers.remove(&block_id) {
            self.code_line_numbers.insert(block_id);
        }
        cx.notify();
    }

    /// 选区工具栏：切换行内标记（`**`/`*`/`~~`/`` ` ``/`==`），行为与快捷键一致。
    fn apply_format_mark(&mut self, mark: &str, cx: &mut Context<Self>) {
        if self.read_only || mark.is_empty() {
            return;
        }
        let literal = self.cursor_is_source_only();
        self.edit(cx, |m| {
            if literal {
                m.insert(mark);
            } else {
                toggle_wrap(m, mark);
            }
        });
        self.after_edit(cx);
    }

    /// 选区工具栏：包裹链接。
    fn apply_format_link(&mut self, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let literal = self.cursor_is_source_only();
        self.edit(cx, |m| {
            if literal {
                m.insert("[]()");
            } else {
                insert_link(m);
            }
        });
        self.after_edit(cx);
    }

    /// 右键菜单「插入」：在当前位置插入常用 Markdown 块级模板。
    fn insert_block_snippet(&mut self, snippet: &str, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let cur = self.buffer.cursor();
        let needs_leading_nl = self
            .buffer
            .line(cur.line)
            .is_some_and(|l| !l.trim().is_empty());
        let text = if needs_leading_nl {
            format!("\n{snippet}")
        } else {
            snippet.to_string()
        };
        self.edit(cx, |m| m.insert(&text));
        self.after_edit(cx);
    }

    /// 剪切当前选区到剪贴板（Cmd+X 与正文右键菜单共用）。
    fn cut_selection_to_clipboard(&mut self, cx: &mut Context<Self>) -> bool {
        use crate::editor::markdown_live::table_ops as t;
        if self.read_only {
            if let Some(text) = self.selected_source_text() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            return false;
        }
        let cut = self.edit(cx, |m| {
            let taken = m.selected_text();
            if t::merge_cross_cell_selection(m, "") {
                taken
            } else {
                m.cut()
            }
        });
        if let Some(text) = cut {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.after_edit(cx);
            true
        } else {
            false
        }
    }

    /// 从剪贴板粘贴（支持图片、表格分发、富文本 HTML→Markdown 与智能纯文本粘贴）。
    fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        use crate::editor::markdown_live::table_ops as t;
        if self.read_only {
            return;
        }
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        // 图片优先：截图/图片字节或 Finder 拷贝的图片文件落盘插入。
        if self.paste_images(&item, cx) {
            self.after_edit(cx);
            return;
        }
        if let Some(text) = item.text() {
            let text = text.replace('\r', "");
            if !text.is_empty() {
                // spec #6：跨格选区的粘贴 = 合并删除后从首格分发；
                // 含表格语法的粘贴先清掉跨格选区再分发，普通文本
                // 直接并入合并点。
                let handled = self.run_table_op(cx, |m| {
                    if text.contains('|') && m.selection().is_some() {
                        t::merge_cross_cell_selection(m, "");
                        t::paste_into_table(m, &text)
                    } else if t::merge_cross_cell_selection(m, &text) {
                        true
                    } else {
                        t::paste_into_table(m, &text)
                    }
                });
                if handled {
                    self.after_edit(cx);
                    return;
                }
                let selected = if self.buffer.selection().is_some() {
                    self.selected_source_text()
                } else {
                    None
                };
                let cur = self.buffer.cursor();
                let line = self.buffer.line(cur.line).unwrap_or("");
                #[allow(unused_mut)]
                let mut transformed = paste::transform(&text, selected.as_deref(), line);
                // 富文本粘贴（Typora 风格）：非代码/源码块且未触发 URL 包裹选区时，
                // 尝试读取系统剪贴板的 HTML 片段转为 Markdown。
                #[cfg(not(test))]
                if !self.cursor_is_source_only()
                    && transformed == text
                    && let Some(md) = paste::read_clipboard_html()
                        .and_then(|html| paste::html_to_markdown(&html))
                {
                    transformed = md;
                }
                self.edit(cx, |m| m.insert(&transformed));
                self.after_edit(cx);
            }
        }
    }

    /// 复制选区（无选区时复制整篇文档）为纯文本，去除 Markdown 标记。
    fn copy_as_plain_text(&mut self, cx: &mut Context<Self>) {
        let src = self
            .selected_source_text()
            .unwrap_or_else(|| self.buffer.text());
        let plain = export::markdown_to_plain_text(&src);
        cx.write_to_clipboard(ClipboardItem::new_string(plain));
    }

    /// 复制选区（无选区时复制整篇文档）为 HTML 片段。
    fn copy_as_html(&mut self, cx: &mut Context<Self>) {
        let src = self
            .selected_source_text()
            .unwrap_or_else(|| self.buffer.text());
        let html = export::markdown_to_html_fragment(&src);
        cx.write_to_clipboard(ClipboardItem::new_string(html));
    }

    fn default_export_dir_and_stem(&self) -> (PathBuf, String) {
        if let Some(doc) = self.doc_path.as_deref() {
            let dir = doc
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            let stem = doc
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("document")
                .to_string();
            (dir, stem)
        } else {
            let dir = dirs::desktop_dir()
                .or_else(dirs::home_dir)
                .unwrap_or_else(|| PathBuf::from("."));
            (dir, "document".to_string())
        }
    }

    /// 导出当前文档为独立样式 HTML 文件。
    fn export_html(&mut self, cx: &mut Context<Self>) {
        let (dir, stem) = self.default_export_dir_and_stem();
        let suggested = format!("{stem}.html");
        let markdown = self.buffer.text();
        let dark = cx.theme().appearance.is_dark();
        let width = self.reading_width;
        let html = export::markdown_to_standalone_html(&markdown, &stem, dark, width);
        let receiver = cx.prompt_for_new_path(&dir, Some(&suggested));
        cx.spawn(async move |_this, cx| {
            if let Ok(Ok(Some(path))) = receiver.await {
                let _ = cx
                    .background_executor()
                    .spawn(async move { std::fs::write(&path, html) })
                    .await;
            }
        })
        .detach();
    }

    /// 导出当前文档为 PDF（优先无头浏览器 / wkhtmltopdf，否则回退打印就绪 HTML）。
    fn export_pdf(&mut self, cx: &mut Context<Self>) {
        let (dir, stem) = self.default_export_dir_and_stem();
        let suggested = format!("{stem}.pdf");
        let markdown = self.buffer.text();
        let width = self.reading_width;
        let html = export::markdown_to_standalone_html(&markdown, &stem, false, width);
        let receiver = cx.prompt_for_new_path(&dir, Some(&suggested));
        cx.spawn(async move |_this, cx| {
            if let Ok(Ok(Some(path))) = receiver.await {
                let _ = cx
                    .background_executor()
                    .spawn(async move { export::export_pdf_from_html(&html, &path) })
                    .await;
            }
        })
        .detach();
    }

    /// 图片 Lightbox 大图预览覆盖层（双击图片打开，Esc 或点击遮罩关闭）。
    fn render_lightbox_overlay(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let (url, alt) = self.lightbox_image.clone()?;
        let ui = cx.theme().ui;
        let cache = self.image_cache.clone();
        let doc_dir = self
            .doc_path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let mut ctx = crate::editor::md_image::ImageContext::from_doc_dir(doc_dir);
        ctx.roots = self.image_roots.clone();
        let state = cache.update(cx, |cache, cx| cache.slot(url.as_ref(), &ctx, cx));
        let caption = if alt.is_empty() { url.clone() } else { alt };
        let body = match state {
            crate::editor::md_image::SlotState::Ready(image, (w, h)) => div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.))
                .child(
                    gpui::img(image)
                        .max_w(px(1100.))
                        .max_h(px(760.))
                        .object_fit(gpui::ObjectFit::Contain)
                        .rounded(px(6.)),
                )
                .child(
                    div()
                        .px(px(12.))
                        .py(px(4.))
                        .rounded_full()
                        .bg(gpui::black().opacity(0.65))
                        .text_size(px(12.))
                        .text_color(gpui::white().opacity(0.92))
                        .child(format!("{caption}  ({w} × {h})")),
                )
                .into_any_element(),
            _ => div()
                .px(px(16.))
                .py(px(12.))
                .rounded(px(8.))
                .bg(ui.panel_background)
                .text_size(px(13.))
                .text_color(ui.text)
                .child(format!("图片加载中或无法读取：{caption}"))
                .into_any_element(),
        };
        Some(
            div()
                .id("live-image-lightbox")
                .debug_selector(|| "live-image-lightbox".into())
                .absolute()
                .inset_0()
                .bg(gpui::black().opacity(0.78))
                .flex()
                .items_center()
                .justify_center()
                .p(px(32.))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _e, _window, cx| {
                        this.lightbox_image = None;
                        cx.notify();
                        cx.stop_propagation();
                    }),
                )
                .child(
                    div()
                        .relative()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(body),
                )
                .into_any_element(),
        )
    }

    /// 打开语言徽章下拉菜单。
    fn open_code_lang_menu(
        &mut self,
        position: gpui::Point<Pixels>,
        block_id: usize,
        current: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_code_lang_menu(cx);
        let ent = cx.entity();
        let menu = PopupMenu::build(window, cx, move |menu, _window, _cx| {
            code_lang_menu_body(menu, ent.clone(), block_id, current.clone())
        });
        let subscription = cx.subscribe(&menu, |this, _, _: &gpui::DismissEvent, cx| {
            this.close_code_lang_menu(cx);
        });
        self.code_lang_menu = Some(menu);
        self.code_lang_menu_position = Some(position);
        self.code_lang_menu_subscription = Some(subscription);
        cx.notify();
    }

    /// 关闭语言下拉菜单（点菜单项 / 点别处 / 再次打开前）。
    fn close_code_lang_menu(&mut self, cx: &mut Context<Self>) {
        let had = self.code_lang_menu.take();
        self.code_lang_menu_position = None;
        self.code_lang_menu_subscription.take();
        if had.is_some() {
            self.code_lang_menu_restore_focus = true;
            cx.notify();
        }
    }

    /// 改写围栏开头的语言标记（` ```rust `），保持光标/选区不变，单步撤销。
    fn set_code_block_language(&mut self, block_id: usize, lang: &str, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(old_line) = self.buffer.line(block_id).map(str::to_string) else {
            return;
        };
        let trimmed = old_line.trim_start();
        let Some(ch) = trimmed.chars().next().filter(|c| matches!(c, '`' | '~')) else {
            return;
        };
        let indent_len = old_line.len() - trimmed.len();
        let run = trimmed.chars().take_while(|c| *c == ch).count().max(3);
        let prefix = format!("{}{}", &old_line[..indent_len], ch.to_string().repeat(run));
        let new_line = if lang.is_empty() {
            prefix
        } else {
            format!("{prefix}{lang}")
        };
        if new_line == old_line {
            return;
        }
        let saved_cursor = self.buffer.cursor();
        let saved_sel = self.buffer.selection();
        let len_chars = old_line.chars().count();
        self.edit(cx, |m| {
            m.move_to(block_id, 0, false);
            m.move_to(block_id, len_chars, true);
            m.insert(&new_line);
            match saved_sel {
                Some((s, e)) => {
                    m.move_to(s.line, s.col, false);
                    m.move_to(e.line, e.col, true);
                }
                None => m.move_to(saved_cursor.line, saved_cursor.col, false),
            }
        });
        self.after_edit(cx);
    }

    /// Execute a Winc table toolbar / context-menu action (`op` is the
    /// operation name shared by both surfaces).
    fn run_table_tool(&mut self, op: &str, cx: &mut Context<Self>) {
        use crate::editor::markdown_live::table_ops as t;
        match op {
            "delete" => {
                self.run_table_op(cx, t::delete_table);
            }
            "move-row-up" => {
                self.run_table_op(cx, |m| t::move_row(m, true));
            }
            "move-row-down" => {
                self.run_table_op(cx, |m| t::move_row(m, false));
            }
            "move-col-left" => {
                self.run_table_op(cx, |m| t::move_column(m, true));
            }
            "move-col-right" => {
                self.run_table_op(cx, |m| t::move_column(m, false));
            }
            "prettify" => {
                self.run_table_op(cx, t::prettify_table);
            }
            _ => {
                self.run_table_op(cx, |m| t::apply_table_tool(m, op));
            }
        }
    }

    /// 跑一个表格结构操作（纯函数）+ 事务收尾。返回是否真的改了东西。
    fn run_table_op(
        &mut self,
        cx: &mut Context<Self>,
        op: impl FnOnce(&mut crate::editor::markdown_live::model::EditorModel) -> bool,
    ) -> bool {
        if self.read_only {
            return false;
        }
        let changed = self.edit(cx, op);
        if changed {
            self.after_edit(cx);
        }
        changed
    }

    /// 表格里的上下移动（Typora）：按**列索引**换行，不是按像素 x。
    /// 越过表头/末行则退出表格。返回 `true` 表示已处理。
    fn table_move_vertical(&mut self, down: bool, extend: bool, cx: &mut Context<Self>) -> bool {
        let cur = self.buffer.cursor();
        let lines: Vec<Line> = self.buffer.lines().to_vec();
        // 预先算出「哪些行是表格行」，闭包不再借用 `self`（`self.edit`
        // 需要可变借用，闭包持不可变借用会冲突）。
        let table_lines = self.table_line_flags();
        let is_table = |l: usize| table_lines.get(l).copied().unwrap_or(false);
        let Some((row, col, _)) = table_cell_at(&lines, &is_table, cur.line, cur.col) else {
            return false;
        };
        let target_row = if down {
            row + 1
        } else {
            match row.checked_sub(1) {
                Some(r) => r,
                None => return false,
            }
        };
        // Typora: ↑ 落在目标格**末**，↓ 落在**首**。
        let moved = self.edit(cx, |m| {
            table_goto_cell(
                m, &lines, &is_table, cur.line, target_row, col, !down, extend,
            )
        });
        if moved {
            self.after_move(cx);
            return true;
        }
        false
    }

    /// 表格里的左右移动（Typora spec #8）：「行即文本行」——行内横移的换行
    /// 被映射成**同列格的纵向换行**：`←` 在格首折到同列上一格（落在其
    /// **末**），`→` 在格尾折到同列下一格（落在其**首**）。格中间返回
    /// `false`（调用方走字符级移动 + 管道钳制）。表头格首 / 末行格尾无
    /// 目标格，消费按键原地不动。支持 shift 扩展选区。
    fn table_move_horizontal(
        &mut self,
        forward: bool,
        extend: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let cur = self.buffer.cursor();
        let lines: Vec<Line> = self.buffer.lines().to_vec();
        // 预先算出「哪些行是表格行」，闭包不再借用 `self`（`self.edit`
        // 需要可变借用，闭包持不可变借用会冲突）。
        let table_lines = self.table_line_flags();
        let is_table = |l: usize| table_lines.get(l).copied().unwrap_or(false);
        let Some((row, col, (cs, ce))) = table_cell_at(&lines, &is_table, cur.line, cur.col) else {
            return false;
        };
        let at_edge = if forward {
            cur.col >= ce
        } else {
            cur.col <= cs
        };
        if !at_edge {
            return false;
        }
        let target_row = if forward {
            row + 1
        } else {
            match row.checked_sub(1) {
                Some(r) => r,
                None => {
                    // 表头格首：同列无上一格，不环绕，原地消费。
                    self.after_move(cx);
                    return true;
                }
            }
        };
        let moved = self.edit(cx, |m| {
            table_goto_cell(
                m, &lines, &is_table, cur.line, target_row, col, !forward, extend,
            )
        });
        if !moved {
            // 末行格尾（或目标行列数不足）：无下一格，原地消费。
            self.after_move(cx);
            return true;
        }
        self.after_move(cx);
        true
    }

    /// 某行是否属于表格块（读上一帧的行分类，与 Tab/Enter 分支同源）。
    fn line_is_table(&self, line: usize) -> bool {
        self.planned
            .iter()
            .find(|r| r.line == line)
            .is_some_and(|r| matches!(r.block, Block::Table))
    }

    /// 全文档「哪些行是表格行」的位图。闭包持 `self` 的不可变借用会与
    /// `self.edit` 的可变借用冲突，需要事先物化。
    ///
    /// 表格行分类来自按文本版本缓存的 `planned_geometry`（`Block::Table` 是
    /// 纯文本分类），所以拖拽这条每帧鼠标移动的热路径不再触碰 plan 内容。
    fn table_line_flags(&self) -> Vec<bool> {
        let mut v = vec![false; self.buffer.line_count()];
        let geo = &self.planned_geometry;
        for gi in 0..geo.group_count() {
            if !geo.group_is_table(gi) {
                continue;
            }
            if let Some((a, b)) = geo.group_row_bounds(gi) {
                for r in a..=b {
                    if r < v.len() {
                        v[r] = true;
                    }
                }
            }
        }
        v
    }

    /// 光标是否落在表格块里。
    fn cursor_in_table(&self) -> bool {
        self.line_is_table(self.buffer.cursor().line)
    }

    /// 表格里的 Enter（Typora）：移到**下方同列**格；没有下一行则退出表格。
    /// 返回 `true` 表示已处理。
    fn table_enter_down(&mut self, cx: &mut Context<Self>) -> bool {
        let cur = self.buffer.cursor();
        let lines: Vec<Line> = self.buffer.lines().to_vec();
        // 预先算出「哪些行是表格行」，闭包不再借用 `self`（`self.edit`
        // 需要可变借用，闭包持不可变借用会冲突）。
        let table_lines = self.table_line_flags();
        let is_table = |l: usize| table_lines.get(l).copied().unwrap_or(false);
        let Some((row, col, _)) = table_cell_at(&lines, &is_table, cur.line, cur.col) else {
            return false;
        };
        let moved = self.edit(cx, |m| {
            table_goto_cell(m, &lines, &is_table, cur.line, row + 1, col, false, false)
        });
        if moved {
            self.after_move(cx);
            return true;
        }
        // 末行：退出表格（落到表格后一行）。
        if let Some(last) = table_last_row_line(&lines, &is_table, cur.line) {
            let exit = (last + 1).min(lines.len().saturating_sub(1));
            self.edit(cx, |m| m.move_to(exit, 0, false));
            self.after_move(cx);
            return true;
        }
        false
    }

    /// 表格里的 Esc（Typora）：**不退出表格**，只关闭弹窗类 UI。
    /// 这里保留搜索面板关闭，其余情况清掉选区/不做动作。
    fn table_escape(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.cursor_in_table() {
            return false;
        }
        if self.buffer.selection().is_some() {
            self.edit(cx, |m| m.clear_selection());
            cx.notify();
        }
        true
    }

    /// 表格活动单元格：光标所在行 + 列 + 该格的**内容字节范围**。
    ///
    /// 与渲染分支共用同一套切分（`block::table_cell_spans`），所以点哪个格
    /// 就编辑哪个格，不会出现「Grid 画 3 列、Tab 走 2 格」这类错位。
    fn table_active_cell(
        &self,
        rows: &[Rc<PlannedRow>],
        idxs: &[usize],
        cursor: Pos,
    ) -> Option<(usize, usize, std::ops::Range<usize>)> {
        let cursor_line = cursor.line;
        // 光标行必须真的属于这个表格组（防御：调用点已保证，双保险）。
        idxs.iter()
            .copied()
            .find(|pi| rows[*pi].line == cursor_line)?;
        let line = self.buffer.line(cursor_line)?;
        let col = cursor.col.min(line.chars().count());
        let byte = byte_for_col(line, col);
        let spans = table_cell_spans(line);
        // 光标在格内容里 → 该格；落在管道/空白等「格间」位置 → 取光标
        // **右侧**那一格（与 Tab 前进方向一致，不会莫名跳到最后一格）。
        let found: (usize, (usize, usize)) = spans
            .iter()
            .enumerate()
            .find(|(_, (s, e))| byte >= *s && byte <= *e)
            .map(|(i, (s, e))| (i, (*s, *e)))
            .or_else(|| {
                spans
                    .iter()
                    .enumerate()
                    .find(|(_, (s, _))| *s >= byte)
                    .map(|(i, (s, e))| (i, (*s, *e)))
            })
            .or_else(|| spans.last().map(|(s, e)| (spans.len() - 1, (*s, *e))))
            .expect("table_cell_spans 恒非空");
        let (ci, (s, e)) = found;
        // 内容范围 = 去 padding 后的实际文本（光标落在文字上，不落在空格里）。
        let cell = &line[s..e];
        let lead = cell.len() - cell.trim_start().len();
        let trail = cell.len() - cell.trim_end().len();
        let content = (s + lead)..(e - trail).max(s + lead);
        Some((cursor_line, ci, content))
    }

    /// 「预览 | 源码」按钮的唯一入口：切状态 + 切到预览时把光标夹出块外。
    ///
    /// 夹光标必须在**切换的同一帧**做完：只改状态的话，光标会滞留在下一帧
    /// 就不可见的源码区里（真实点击路径实测复现，见 `live_mermaid_graph_mode`
    /// 第 4 步）。
    fn set_mermaid_showing_code(&mut self, block_id: usize, showing: bool, cx: &mut Context<Self>) {
        if self.mermaid.set_showing_code(block_id, showing) && !showing {
            self.clamp_cursor_out_of_image_blocks(cx);
        }
        cx.notify();
    }

    /// 全文档源码模式开关（`Cmd+/` / 状态条芯片）：关掉源码模式时，原本
    /// 可编辑的 mermaid 块会变回图，光标必须同帧夹出隐藏区。
    fn toggle_show_source(&mut self, cx: &mut Context<Self>) {
        self.show_source = !self.show_source;
        if !self.show_source {
            self.clamp_cursor_out_of_image_blocks(cx);
        }
        cx.notify();
    }

    /// 切换某块（表格 / mermaid 卡片）的「全宽显示」。
    ///
    /// 全宽 = 卡片脱离 780px 阅读窄栏，占满编辑器可用宽度。窄栏对宽表是
    /// 灾难：列数一多每列只剩几十像素，内容全被压成一列一个字。全宽之外
    /// 还有横向滚动（`scrollbar` 模块）兜底。
    pub(crate) fn toggle_wide_block(&mut self, block_id: usize, cx: &mut Context<Self>) {
        if !self.wide_blocks.insert(block_id) {
            self.wide_blocks.remove(&block_id);
        }
        cx.notify();
    }

    /// 全文档宽度切换（状态条「全宽」按钮）：`false` = 780px 阅读窄栏，
    /// `true` = 所有行占满编辑器宽度。
    ///
    /// 宽度变了，每行的换行位置随之改变：上一帧实测的组高全部作废，
    /// 否则虚拟化会拿旧高度估算滚动总高（大文档滚动条跳变）。
    pub(crate) fn toggle_wide_doc(&mut self, cx: &mut Context<Self>) {
        self.wide_doc = !self.wide_doc;
        self.group_heights.clear();
        self.last_mermaid_image_h.clear();
        self.prefix_dirty = true;
        cx.notify();
    }

    /// 收尾所有进行中的滚动条拖拽（窗口失活时调用）。
    ///
    /// 拖拽状态由窗口级 MouseUp 清除，而失活后窗口收不到该事件：拖到一半
    /// Cmd-Tab 会让 `grab` 永久留在 `Some`，`on_fallback_drag` 之后每次拖拽
    /// 都让行，静默禁用该路径下的选区扩展。
    fn end_scroll_drags(&mut self, cx: &mut Context<Self>) {
        self.h_scroll.clear_drags(cx);
        if let Some(v) = self.v_scroll.clone() {
            v.update(cx, |s, _| s.clear_drag());
        }
    }

    /// 注册「窗口失活 → 收尾拖拽」监听（每窗口一次）。
    ///
    /// `observe_window_activation` 需要 `&mut Window`，而视图构造时拿不到窗口，
    /// 所以在 render 里惰性注册。
    fn ensure_activation_observer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.activation_observer.is_some() {
            return;
        }
        self.activation_observer =
            Some(cx.observe_window_activation(window, |view, window, cx| {
                if !window.is_window_active() {
                    view.end_scroll_drags(cx);
                }
            }));
    }

    /// 某块是否处于「全宽显示」。
    pub(crate) fn is_wide_block(&self, block_id: usize) -> bool {
        self.wide_blocks.contains(&block_id)
    }

    /// 某块实际是否按「全宽」渲染：**文档级全宽**下所有块都是全宽，否则按
    /// 逐块状态。渲染分支与缩放基准必须走这个（而不是 `is_wide_block`），
    /// 否则文档全宽时 mermaid 图仍按阅读态 640 上限展示、表格卡片也不撑开。
    pub(crate) fn block_is_wide(&self, block_id: usize) -> bool {
        self.wide_doc || self.is_wide_block(block_id)
    }

    /// 某 mermaid 块的**显式**缩放倍率（`None` = 按适配宽度展示）。
    #[cfg(test)]
    pub(crate) fn mermaid_zoom(&self, block_id: usize) -> Option<f32> {
        self.mermaid.zoom(block_id)
    }

    /// 放大 / 缩小 / 还原某 mermaid 块（`+` / `−` / 百分比按钮）。
    ///
    /// `+` / `−` 从**当前实际显示**的倍率出发，而不是从 100%：默认展示可能是
    /// 「阅读态 640 上限」或「全宽适配宽度」，其等效倍率通常不是 1（大图远小于
    /// 1，小图可能大于 1）。从 100% 出发会让第一次点击跳变（例如 0.6 → 1.25，
    /// 或 4.0 → 5.0 直接被夹住毫无反应），从当前值出发才是连续缩放。
    ///
    /// 基准必须与百分比标签同源（[`Self::mermaid_display_scale`]），否则标签
    /// 显示的和 `+` 实际跳到的位置会对不上。
    pub(crate) fn mermaid_zoom_by(
        &mut self,
        block_id: usize,
        action: MermaidZoom,
        cx: &mut Context<Self>,
    ) {
        match action {
            MermaidZoom::Reset => self.mermaid.clear_zoom(block_id),
            MermaidZoom::In | MermaidZoom::Out => {
                let cur = self.mermaid.zoom(block_id).unwrap_or_else(|| {
                    self.mermaid_display_scale(block_id, self.block_is_wide(block_id))
                });
                let next = match action {
                    MermaidZoom::In => cur * ZOOM_STEP,
                    _ => cur / ZOOM_STEP,
                };
                self.mermaid.set_zoom(block_id, next);
            }
        }
        cx.notify();
    }

    /// **无显式缩放时**图的实际显示倍率（相对自然尺寸）。
    ///
    /// 与渲染分支的取尺寸逻辑一一对应（`display_size` / `fit_width` 都是等比
    /// 缩放），所以百分比标签与图的实际大小永远一致 —— 两处各写一套比例是
    /// 标签撒谎的直接原因。
    pub(crate) fn mermaid_display_scale(&self, block_id: usize, wide: bool) -> f32 {
        let Some(nat_w) = self.mermaid_natural_width(block_id) else {
            return 1.0;
        };
        if nat_w <= 0.0 {
            return 1.0;
        }
        if wide {
            match self.mermaid_viewport_w(block_id) {
                Some(vp) => (vp / nat_w).clamp(1.0 / ZOOM_MAX, ZOOM_MAX),
                None => 1.0,
            }
        } else {
            // 阅读态：`MAX_DISPLAY_W / nat_w`，且只缩不放。
            (MAX_DISPLAY_W / nat_w).min(1.0)
        }
    }

    /// 某块滚动视口的实测宽度（上一帧；`None` = 还没测到）。
    fn mermaid_viewport_w(&self, block_id: usize) -> Option<f32> {
        let w = f32::from(self.h_scroll.handle(block_id)?.bounds().size.width);
        (w > 1.0).then_some(w)
    }

    /// 某块图的自然宽度（渲染未完成时为 `None`）。
    fn mermaid_natural_width(&self, block_id: usize) -> Option<f32> {
        let src = self.planned_geometry.mermaid_source(block_id)?;
        match self.mermaid.body(src) {
            MermaidBody::Image { image, .. } => Some(image.natural_size().0),
            MermaidBody::Source { .. } => None,
        }
    }

    /// 收帧：把「全宽」状态裁剪到本帧仍存在的块。
    ///
    /// 行号会随编辑漂移（在表格上方插一行，整块锚点就变了），不裁剪的话
    /// 一个残留行号可能命中另一个块、把它意外撑成全宽。裁剪是保守的：漂移后
    /// 拿不到原锚点的块回到窄栏，而不是赌它还是同一个块。
    fn prune_wide_blocks(&mut self) {
        if self.wide_blocks.is_empty() {
            return;
        }
        let anchors = &self.planned_geometry.wide_anchors;
        self.wide_blocks
            .retain(|b| anchors.binary_search(b).is_ok());
    }

    /// 裁剪已折叠标题集合：行号随编辑漂移或标题被删后，自动移除不再是标题的行号。
    fn prune_folded_headings(&mut self) {
        if self.folded_headings.is_empty() {
            return;
        }
        let rows = &self.planned;
        self.folded_headings.retain(|&line| {
            rows.get(line)
                .is_some_and(|r| matches!(r.plan.kind, RowKind::Heading(_)))
        });
    }

    /// 切换指定标题行的折叠/展开状态。若折叠后光标落在隐藏区内，自动移至标题行尾。
    fn toggle_heading_fold(&mut self, line: usize, cx: &mut Context<Self>) {
        if self.planned_version != self.buffer.text_version() || self.planned.is_empty() {
            let _ = self.planned_rows(false);
        }
        if self.folded_headings.remove(&line) {
            cx.notify();
            return;
        }
        let ranges = heading_fold_ranges(&self.planned);
        if let Some(&end_line) = ranges.get(&line)
            && end_line > line + 1
        {
            self.folded_headings.insert(line);
            let cur = self.buffer.cursor();
            if cur.line > line && cur.line < end_line {
                self.edit_no_scroll(cx, |m| m.move_to(line, usize::MAX, false));
            }
            cx.notify();
        }
    }

    /// 若 `line` 位于任何已折叠标题的隐藏区间内，自动展开对应标题（跳转/搜索/移动兜底）。
    fn unfold_containing_line(&mut self, line: usize) {
        if self.folded_headings.is_empty() {
            return;
        }
        if self.planned_version != self.buffer.text_version() || self.planned.is_empty() {
            let _ = self.planned_rows(false);
        }
        let ranges = heading_fold_ranges(&self.planned);
        self.folded_headings.retain(|&h_line| {
            !(h_line < line && ranges.get(&h_line).is_some_and(|&end| line < end))
        });
    }

    /// `line` 是否落在某个「正在画图」的 mermaid 块源码区间内。
    fn line_in_mermaid_image(&self, line: usize) -> bool {
        self.mermaid_image_ranges()
            .iter()
            .any(|&(a, b)| line >= a && line <= b)
    }

    /// 图模式下（卡片画着图、源码行未渲染）mermaid 块占用的源码行范围
    /// `(开围栏行, 末行)`。与渲染分支共用 `MermaidState::body` 判定，
    /// 永远与「眼睛看到的」一致：图在画 → 禁区；回退源码 / 源码 tab → 不是。
    fn mermaid_image_ranges(&self) -> Vec<(usize, usize)> {
        if self.mermaid.is_empty() {
            return Vec::new();
        }
        // `planned` 是上一帧规划（帧间判定只关心文本相关范围，光标无关）。
        let rows = &self.planned;
        let mut out = Vec::new();
        let mut i = 0;
        while i < rows.len() {
            let Block::Fence { open: true, lang } = &rows[i].block else {
                i += 1;
                continue;
            };
            let is_mermaid = lang
                .as_deref()
                .is_some_and(|l| l.eq_ignore_ascii_case("mermaid"));
            let open_pi = i;
            i += 1;
            let mut last_code = open_pi;
            while i < rows.len() && matches!(rows[i].block, Block::CodeLine) {
                last_code = i;
                i += 1;
            }
            let close_pi =
                if i < rows.len() && matches!(rows[i].block, Block::Fence { open: false, .. }) {
                    let c = i;
                    i += 1;
                    Some(c)
                } else {
                    None
                };
            // 非 mermaid / 空块：与渲染分支一致（空块恒显源码）。
            if !is_mermaid || last_code == open_pi {
                continue;
            }
            let block_id = rows[open_pi].line;
            // 与渲染分支同源：mermaid 块不吃「光标停在围栏行」的行级揭示
            //（严格 tab-only），只有全文档源码模式才回源码。
            let fence_revealed =
                rows[open_pi].plan.revealed || close_pi.is_some_and(|c| rows[c].plan.revealed);
            let revealed = fence_revealed && self.show_source;
            if revealed || self.mermaid.is_showing_code(block_id) {
                continue;
            }
            // 这条路径是光标禁区判定（低频），没有 geometry 的 Arc 可用，
            // 现场 join 后转 `Arc<str>` 供 `body` 查询（`From<String>` 直接
            // 接管缓冲区，不多一次整块拷贝）。
            let source: Arc<str> = (open_pi + 1..=last_code)
                .map(|pi| self.buffer.line(rows[pi].line).unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n")
                .into();
            if matches!(self.mermaid.body(&source), MermaidBody::Image { .. }) {
                let end = close_pi.unwrap_or(last_code);
                out.push((rows[open_pi].line, rows[end].line));
            }
        }
        out
    }

    /// 光标落进图模式 mermaid 块（隐藏源码区）→ 夹到块外：优先块后一行，
    /// 贴文档尾则块前一行。移动（`after_move`）与编辑（`after_edit`）、
    /// 搜索跳转统一走这里 —— 隐藏源码永远不会被就地编辑。
    fn clamp_cursor_out_of_image_blocks(&mut self, cx: &mut Context<Self>) {
        if self.mermaid.is_empty() {
            return;
        }
        let ranges = self.mermaid_image_ranges();
        if ranges.is_empty() {
            return;
        }
        let cur = self.buffer.cursor();
        let line_count = self.buffer.line_count();
        for (a, b) in ranges {
            if cur.line < a || cur.line > b {
                continue;
            }
            let after = b + 1;
            let target = if after < line_count {
                after
            } else if a > 0 {
                a - 1
            } else {
                // 整篇文档就是这一张图：无处可夹，留在原地（光标在图上
                // 不绘制；on_key 入口的防御分支会吞掉编辑键）。
                return;
            };
            self.edit(cx, |m| m.move_to(target, 0, false));
            return;
        }
    }

    // ---- visual-row movement (B6) ---------------------------------------

    /// Up/Down across *visual* rows (soft-wrapped lines inside a source
    /// line), with a sticky row-relative goal x — guise `move_visual`
    /// parity. Falls back to plain source-line movement when the last
    /// frame's layouts are stale or missing.
    fn move_visual(&mut self, down: bool, extend: bool, cx: &mut Context<Self>) {
        if self.planned_version != self.buffer.text_version() || self.row_layouts.is_empty() {
            self.edit(cx, |m| {
                if down {
                    m.move_down(extend)
                } else {
                    m.move_up(extend)
                }
            });
            self.after_move(cx);
            return;
        }
        let cursor = self.buffer.cursor();
        let fallback = |this: &mut Self, cx: &mut Context<Self>| {
            this.edit(cx, |m| {
                if down {
                    m.move_down(extend)
                } else {
                    m.move_up(extend)
                }
            });
            this.after_move(cx);
        };
        let Some(row) = self.planned.iter().find(|r| r.line == cursor.line) else {
            fallback(self, cx);
            return;
        };
        let Some(info) = self.row_layouts.get(&cursor.line) else {
            fallback(self, cx);
            return;
        };
        let text = self.buffer.line(cursor.line).unwrap_or("").to_string();
        let vis = vis_for_src(&row.plan.segs, byte_for_col(&text, cursor.col));
        let Some(pos) = info.layout.position_for_index(vis.min(info.text_len)) else {
            fallback(self, cx);
            return;
        };
        let origin = info.layout.bounds().origin;
        let line_h = f32::from(info.layout.line_height()).max(1.0);
        let text_h = f32::from(info.layout.bounds().size.height);
        // `position_for_index` has END semantics at wrap boundaries: the
        // caret before a wrapped row's first char reports the PREVIOUS row's
        // end. Detect that (the next byte sits lower) and adopt start
        // semantics — guise's `Row::caret()` does the same with explicit
        // wrap boundaries.
        let pos_y = f32::from(pos.y);
        let next_pos = info.layout.position_for_index((vis + 1).min(info.text_len));
        let (vrow_f, caret_x_rel) = match next_pos {
            Some(np) if vis < info.text_len && f32::from(np.y) > pos_y => {
                // `vis` starts a new visual row: its row is the next one and
                // its x is the row start.
                (((f32::from(np.y - origin.y)) / line_h).round(), 0.0)
            }
            _ => (
                // Round, not floor: pixel snapping can put a row top at
                // 26.0 with line_height 26.25 and floor would miscount.
                ((f32::from(pos.y - origin.y)) / line_h).round(),
                f32::from(pos.x - origin.x),
            ),
        };
        let vrow = vrow_f as usize;
        let vrow_count = ((text_h / line_h).ceil() as usize).max(1);
        // Sticky goal x, relative to the row's text origin so it survives
        // scroll and inset changes between frames.
        let goal_rel = self.goal_x.unwrap_or(caret_x_rel);
        self.goal_x = Some(goal_rel);

        let target = if down {
            if vrow + 1 < vrow_count {
                Some((cursor.line, vrow + 1))
            } else if cursor.line + 1 < self.buffer.line_count() {
                Some((cursor.line + 1, 0))
            } else {
                None
            }
        } else if vrow > 0 {
            Some((cursor.line, vrow - 1))
        } else if cursor.line > 0 {
            let prev = cursor.line - 1;
            let prev_count = self
                .row_layouts
                .get(&prev)
                .map(|i| {
                    let h = f32::from(i.layout.bounds().size.height);
                    let lh = f32::from(i.layout.line_height()).max(1.0);
                    ((h / lh).ceil() as usize).max(1)
                })
                .unwrap_or(1);
            Some((prev, prev_count.saturating_sub(1)))
        } else {
            None
        };
        let Some((tline, tvrow)) = target else {
            self.edit(cx, |m| {
                if down {
                    m.doc_end(extend)
                } else {
                    m.doc_start(extend)
                }
            });
            self.after_move(cx);
            return;
        };
        let col = if let Some(tinfo) = self.row_layouts.get(&tline) {
            let torigin = tinfo.layout.bounds().origin;
            let tline_h = f32::from(tinfo.layout.line_height()).max(1.0);
            let ty = torigin.y + px((tvrow as f32 + 0.5) * tline_h);
            let tx = torigin.x + px(goal_rel);
            let vis = match tinfo.layout.index_for_position(gpui::point(tx, ty)) {
                Ok(ix) | Err(ix) => ix.min(tinfo.text_len),
            };
            let trow = self.planned.iter().find(|r| r.line == tline);
            let ttext = self.buffer.line(tline).unwrap_or("");
            let src = trow.map_or(vis, |r| src_for_vis(&r.plan.segs, vis));
            col_for_byte(ttext, src)
        } else {
            usize::MAX // blank rows: line end
        };
        self.edit(cx, |m| m.move_to(tline, col, extend));
        self.after_move(cx);
    }

    // ---- mouse ----------------------------------------------------------

    /// Hit raw visible byte `raw` on `line`: link activation first, then
    /// cursor placement / word / line selection.
    #[allow(clippy::too_many_arguments)]
    pub fn on_line_mouse_down(
        &mut self,
        line: usize,
        raw: usize,
        click_count: usize,
        shift: bool,
        platform: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        self.goal_x = None;
        // 图模式 mermaid 块内不渲染文本行：真实 LiveLine 命中不该出现，
        // 防御性兜底——落进禁区直接忽略，光标留在块外。
        if self.line_in_mermaid_image(line) {
            cx.stop_propagation();
            return;
        }
        let Some(src_line) = self.buffer.line(line).map(str::to_string) else {
            return;
        };
        // Snapshot the plan mapping before the mutable edit borrow.
        let (vis_len, segs, link, footnote) = match self.planned.iter().find(|r| r.line == line) {
            Some(row) => {
                let vis = raw.min(row.plan.visible.len());
                let src = src_for_vis(&row.plan.segs, vis);
                (
                    row.plan.visible.len(),
                    row.plan.segs.clone(),
                    row.plan.link_at(src).map(str::to_string),
                    row.plan.footnote_at(src).map(str::to_string),
                )
            }
            None => return,
        };
        let _ = vis_len;
        let vis = raw.min(vis_len);
        let src = src_for_vis(&segs, vis);
        if (platform || self.read_only)
            && let Some(target) = link
        {
            match classify_link(&target) {
                // In-document heading anchors jump inside the view; every
                // other target is handled by the editor (external URL or
                // document-relative local file).
                LinkTarget::Anchor(slug) => {
                    self.jump_to_anchor(&slug, cx);
                }
                _ => cx.emit(LiveViewEvent::LinkClick(target)),
            }
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if (platform || self.read_only)
            && let Some(label) = footnote
        {
            self.jump_to_footnote_def(&label, cx);
            cx.notify();
            cx.stop_propagation();
            return;
        }
        let col = col_for_byte(&src_line, src);
        // Pointer-driven: the clicked row is on screen by construction, so
        // never scroll (see `edit_no_scroll`).
        self.edit_no_scroll(cx, |m| {
            // `move_to` clamps, and `extend` anchors a selection even when
            // none exists yet (shift-click starts a selection like guise).
            m.move_to(line, col, shift);
            if !shift {
                if click_count == 2 {
                    m.select_word();
                } else if click_count > 2 {
                    m.select_line();
                }
            }
        });
        self.selecting = click_count <= 1;
        // Claim the event so the root dead-zone fallback doesn't also run.
        cx.stop_propagation();
    }

    pub fn on_line_drag(
        &mut self,
        line: usize,
        raw: usize,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.selecting {
            return;
        }
        if self.drag_cross_table(line) {
            return;
        }
        let (vis_len, segs, src_line) = match self.planned.iter().find(|r| r.line == line) {
            Some(row) => (
                row.plan.visible.len(),
                row.plan.segs.clone(),
                self.buffer
                    .line(line)
                    .map(str::to_string)
                    .unwrap_or_default(),
            ),
            None => return,
        };
        let vis = raw.min(vis_len);
        let col = col_for_byte(&src_line, src_for_vis(&segs, vis));
        self.edit_no_scroll(cx, |m| m.move_to(line, col, true));
        // Claim the drag so the dead-zone fallback doesn't also run.
        cx.stop_propagation();
    }

    pub fn on_line_mouse_up(&mut self, cx: &mut Context<Self>) {
        if self.selecting {
            self.selecting = false;
            cx.notify();
        }
    }

    pub fn toggle_task_at(&mut self, line: usize, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(text) = self.buffer.line(line).map(str::to_string) else {
            return;
        };
        let changed = self.edit_no_scroll(cx, |m| toggle_task(m, &text, line));
        if changed {
            self.after_edit(cx);
        }
    }

    // ---- keyboard --------------------------------------------------------

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        use crate::editor::markdown_live::table_ops as t;
        let ks = &event.keystroke;
        let key = ks.key.as_str();
        if key != "up" && key != "down" {
            self.goal_x = None;
        }
        let shift = ks.modifiers.shift;
        let platform = ks.modifiers.platform;
        let control = ks.modifiers.control;
        let alt = ks.modifiers.alt;
        // 查找面板输入框聚焦时正文快捷键全部让行（`SearchPanel` 自带
        // Enter/Escape/Tab action），仅保留 Cmd+F / Cmd+G / Esc。
        if self.search_panel_focused(window, cx)
            && !matches!((key, platform), ("f", true) | ("g", true) | ("escape", _))
        {
            return;
        }

        // Vim Normal / Visual 下普通按键是命令：已绑定的键由 action 处理器
        // 消费（不会走到这里），未绑定的键（含可打印字符、Backspace 等）
        // 一律吞掉，不得落入 live markdown 自身的编辑/文本输入路径。
        if self.vim_blocks_text_input()
            && !platform
            && !control
            && !self.search_panel_focused(window, cx)
        {
            cx.stop_propagation();
            return;
        }

        // 防御：光标若经非常规路径落入图模式 mermaid 块（隐藏源码区），
        // 先夹出块外并吞掉本键——源码可见才可编辑，编辑必须经「源码」tab
        //（严格 tab-only，无任何自动显示源码的行为）。
        if !platform && !control && !alt && self.line_in_mermaid_image(self.buffer.cursor().line) {
            self.clamp_cursor_out_of_image_blocks(cx);
            self.after_move(cx);
            return;
        }

        // Slash `/` command menu (Typora/Notion parity): plain Up/Down
        // cycle, Enter/Tab apply, Esc suppresses until the query changes.
        // Anything else falls through so typing filters the menu live.
        if !platform
            && !control
            && !alt
            && self.buffer.selection().is_none()
            && !self.search_panel_focused(window, cx)
            && let Some((query, items)) = self.slash_menu()
        {
            match key {
                "up" => {
                    self.slash_index = (self.slash_index + items.len() - 1) % items.len();
                    self.slash_scroll.scroll_to_item(self.slash_index);
                    self.after_move(cx);
                    return;
                }
                "down" => {
                    self.slash_index = (self.slash_index + 1) % items.len();
                    self.slash_scroll.scroll_to_item(self.slash_index);
                    self.after_move(cx);
                    return;
                }
                "enter" | "tab" => {
                    let ix = self.slash_index.min(items.len() - 1);
                    self.apply_slash(items[ix], cx);
                    return;
                }
                "escape" => {
                    self.slash_suppress = Some(query);
                    self.slash_index = 0;
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        // 链接/图片/锚点路径补全：与 Slash 同套按键（仅当补全列表非空）。
        if !platform
            && !control
            && !alt
            && self.buffer.selection().is_none()
            && !self.search_panel_focused(window, cx)
            && let Some((ctx, items)) = self.suggest_menu()
        {
            match key {
                "up" => {
                    self.suggest_index = (self.suggest_index + items.len() - 1) % items.len();
                    self.suggest_scroll.scroll_to_item(self.suggest_index);
                    self.after_move(cx);
                    return;
                }
                "down" => {
                    self.suggest_index = (self.suggest_index + 1) % items.len();
                    self.suggest_scroll.scroll_to_item(self.suggest_index);
                    self.after_move(cx);
                    return;
                }
                "enter" | "tab" => {
                    let ix = self.suggest_index.min(items.len() - 1);
                    let item = items[ix].clone();
                    self.apply_suggestion(&ctx, &item, cx);
                    return;
                }
                "escape" => {
                    self.suggest_suppress = self.suggest_context_key();
                    self.suggest_index = 0;
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        match key {
            "left" => {
                // spec #8/#14：Alt+← 表格里整列左移；普通文本按词左移。
                // （Cmd/Ctrl+方向键绕过表格导航，见下方 gate。）
                if !platform && alt {
                    if self.cursor_in_table() {
                        self.run_table_op(cx, |m| t::move_column(m, true));
                        return;
                    }
                    self.edit(cx, |m| m.word_left(shift));
                    self.clamp_cursor_off_table_pipe(cx);
                    self.after_move(cx);
                    return;
                }
                // 表格格首 → 同列上一格（Typora spec #8 的纵向换行）。
                if !platform && !control && !alt && self.table_move_horizontal(false, shift, cx) {
                    return;
                }
                self.edit(cx, |m| {
                    if platform {
                        m.home(shift)
                    } else {
                        m.move_left(shift)
                    }
                });
                self.clamp_cursor_off_table_pipe(cx);
                self.after_move(cx);
            }
            "right" => {
                // spec #8/#14：Alt+→ 表格里整列右移；普通文本按词右移。
                if !platform && alt {
                    if self.cursor_in_table() {
                        self.run_table_op(cx, |m| t::move_column(m, false));
                        return;
                    }
                    self.edit(cx, |m| m.word_right(shift));
                    self.clamp_cursor_off_table_pipe(cx);
                    self.after_move(cx);
                    return;
                }
                // 表格格尾 → 同列下一格（Typora spec #8 的纵向换行）。
                if !platform && !control && !alt && self.table_move_horizontal(true, shift, cx) {
                    return;
                }
                self.edit(cx, |m| {
                    if platform {
                        m.end(shift)
                    } else {
                        m.move_right(shift)
                    }
                });
                self.clamp_cursor_off_table_pipe(cx);
                self.after_move(cx);
            }
            "up" => {
                if platform {
                    self.edit(cx, |m| m.doc_start(shift));
                    self.after_move(cx);
                } else if alt && self.cursor_in_table() {
                    // spec #14：Alt+↑ 上移整行（表头等不可动情形按键原地消费）。
                    let changed = self.run_table_op(cx, |m| t::move_row(m, true));
                    if !changed {
                        cx.stop_propagation();
                    }
                } else if control {
                    // spec #8：Ctrl+↑ 绕过表格导航。
                    self.move_visual(false, shift, cx);
                } else if self.table_move_vertical(false, shift, cx) {
                    // 表格内：按列索引上移（Typora）。
                } else {
                    self.move_visual(false, shift, cx);
                }
            }
            "down" => {
                if platform {
                    self.edit(cx, |m| m.doc_end(shift));
                    self.after_move(cx);
                } else if alt && self.cursor_in_table() {
                    // spec #14：Alt+↓ 下移整行（末行等不可动情形按键原地消费）。
                    let changed = self.run_table_op(cx, |m| t::move_row(m, false));
                    if !changed {
                        cx.stop_propagation();
                    }
                } else if control {
                    // spec #8：Ctrl+↓ 绕过表格导航。
                    self.move_visual(true, shift, cx);
                } else if self.table_move_vertical(true, shift, cx) {
                    // 表格内：按列索引下移（Typora）。
                } else {
                    self.move_visual(true, shift, cx);
                }
            }
            "home" => {
                self.edit(cx, |m| {
                    if platform {
                        m.doc_start(shift)
                    } else {
                        m.home(shift)
                    }
                });
                self.after_move(cx);
            }
            "end" => {
                self.edit(cx, |m| {
                    if platform {
                        m.doc_end(shift)
                    } else {
                        m.end(shift)
                    }
                });
                self.after_move(cx);
            }
            "backspace" => {
                if self.read_only {
                    return;
                }
                // Marker strip first (plain backspace, no selection).
                let cur = self.buffer.cursor();
                let sel_none = self.buffer.selection().is_none();
                // spec #12：表格里 Cmd+Shift+退格 = 删除整行（无选区时）；
                // 表格外保持原来的「删到行首」。
                if sel_none && platform && shift && self.cursor_in_table() {
                    self.run_table_op(cx, t::delete_row);
                    return;
                }
                if sel_none && !platform && !alt {
                    let paired = self.edit(cx, |m| m.delete_pair());
                    if paired {
                        self.after_edit(cx);
                        return;
                    }
                    if let Some(text) = self.buffer.line(cur.line).map(str::to_string) {
                        let stripped = self.edit(cx, |m| backspace_marker(m, &text));
                        if stripped {
                            self.after_edit(cx);
                            return;
                        }
                    }
                    // 围栏代码块首行行首退格保护：空块整块删除，非空块不破坏开围栏。
                    if let Some((open_line, close_line)) = self.fence_bounds_at(cur.line) {
                        let handled = self.edit(cx, |m| {
                            fence_protected_backspace(m, open_line, close_line)
                        });
                        if handled {
                            self.after_edit(cx);
                            cx.stop_propagation();
                            return;
                        }
                    }
                    // 智能删链接壳：光标紧跟 `[label](url)` 的 `)` 后按退格，剥去链接壳保留 label。
                    if !self.cursor_is_source_only() {
                        let unwrapped = self.edit(cx, backspace_unwrap_link);
                        if unwrapped {
                            self.after_edit(cx);
                            cx.stop_propagation();
                            return;
                        }
                    }
                }
                // 表格格首退格（Typora）：光标在该格内容起点时，跳到上一格
                // **末**，不删字符、不合并单元格。必须在通用 backspace 之前
                // 判断，否则行内字符会被先删掉。
                if sel_none && !platform && !alt && self.table_backspace_at_start(cx) {
                    return;
                }
                // spec #12：表格里 Cmd+退格删到**格内容首**（不是行首，避免
                // 把管道和同排格子一起切掉）。
                let cell_cs = if sel_none && platform && !shift && self.cursor_in_table() {
                    self.table_cell_content_at(cur.line, cur.col)
                        .map(|(cs, _)| cs)
                } else {
                    None
                };
                let changed = self.edit(cx, |m| {
                    if m.selection().is_some() {
                        // spec #6：跨格选区走结构化合并（首尾格合并、中间清空），
                        // 同格选区仍走常规文本删除。
                        t::merge_cross_cell_selection(m, "") || m.delete_selection()
                    } else if platform {
                        match cell_cs {
                            Some(cs) if cur.col > cs => {
                                m.move_to(cur.line, cs, true);
                                m.delete_selection()
                            }
                            Some(_) => false, // 已在格首：原地消费
                            None => {
                                m.home(true);
                                m.delete_selection()
                            }
                        }
                    } else if alt {
                        m.word_left(true);
                        m.delete_selection()
                    } else {
                        m.backspace()
                    }
                });
                if changed {
                    self.after_edit(cx);
                } else {
                    cx.stop_propagation();
                }
            }
            "delete" => {
                if self.read_only {
                    return;
                }
                let cur = self.buffer.cursor();
                let sel_none = self.buffer.selection().is_none();
                // spec #12：光标在格内容**末尾** → 命中零宽哨兵，Delete 无操作；
                // 表格外（或格中间）不受影响。同时给 Cmd+Delete 提供格尾边界。
                let cell_ce = if sel_none && self.cursor_in_table() {
                    self.table_cell_content_at(cur.line, cur.col)
                        .map(|(_, ce)| ce)
                } else {
                    None
                };
                if !platform && !alt && cell_ce.is_some_and(|ce| cur.col >= ce) {
                    cx.stop_propagation();
                    return;
                }
                // 围栏代码块末行行尾 Delete 保护：避免把闭合围栏拉进代码行破块。
                if sel_none
                    && !platform
                    && !alt
                    && let Some((_, Some(close_line))) = self.fence_bounds_at(cur.line)
                    && fence_protected_delete(self.buffer.model(), close_line)
                {
                    cx.stop_propagation();
                    return;
                }
                let changed = self.edit(cx, |m| {
                    if m.selection().is_some() {
                        // spec #6：跨格选区合并删除，同格选区常规删除。
                        t::merge_cross_cell_selection(m, "") || m.delete_selection()
                    } else if platform {
                        match cell_ce {
                            Some(ce) if cur.col < ce => {
                                m.move_to(cur.line, ce, true);
                                m.delete_selection()
                            }
                            Some(_) => false, // 已在格尾：原地消费
                            None => {
                                m.end(true);
                                m.delete_selection()
                            }
                        }
                    } else if alt {
                        m.word_right(true);
                        m.delete_selection()
                    } else {
                        m.delete()
                    }
                });
                if changed {
                    self.after_edit(cx);
                } else {
                    cx.stop_propagation();
                }
            }
            "enter" => {
                // Typora 表格内的 Enter 家族优先（否则会被下面的
                // Cmd+Enter 任务切换等分支抢先消费）：
                //  - Shift+Enter → 插入 `<br />`（GFM 单元格不支持换行）
                //  - Cmd/Ctrl+Enter → 在当前行下方插入空行
                //  - Enter → 移到**下方同列**格；末行则退出表格
                if !self.read_only && self.cursor_in_table() {
                    if self.buffer.selection().is_some() {
                        // spec #6：跨格选区先结构化合并（同格走常规删除），
                        // 否则 Enter 会按行拼接、毁掉表格。
                        self.edit(cx, |m| {
                            t::merge_cross_cell_selection(m, "") || m.delete_selection()
                        });
                    }
                    if shift {
                        self.edit(cx, |m| m.insert("<br />"));
                        self.after_edit(cx);
                        return;
                    }
                    if platform || control {
                        if self.edit(cx, table_insert_row_below) {
                            self.after_edit(cx);
                        }
                        return;
                    }
                    if self.table_enter_down(cx) {
                        return;
                    }
                }
                if platform {
                    if self.read_only {
                        return;
                    }
                    let cur = self.buffer.cursor();
                    if let Some(text) = self.buffer.line(cur.line).map(str::to_string) {
                        let toggled = self.edit(cx, |m| toggle_task(m, &text, cur.line));
                        if toggled {
                            self.after_edit(cx);
                            return;
                        }
                    }
                    // Cmd+Enter 在围栏代码块内：直接跳出到闭合围栏之后。
                    if let Some((_, Some(close_line))) = self.fence_bounds_at(cur.line) {
                        self.edit(cx, |m| exit_fence_block(m, close_line));
                        self.after_edit(cx);
                    }
                    return;
                }
                if self.read_only {
                    return;
                }
                let cur = self.buffer.cursor();
                let text = self
                    .buffer
                    .line(cur.line)
                    .map(str::to_string)
                    .unwrap_or_default();
                let planned_block = self
                    .planned
                    .iter()
                    .find(|r| r.line == cur.line)
                    .map(|r| r.block.clone());
                self.edit(cx, |m| {
                    on_enter_block(m, &text, planned_block.as_ref());
                });
                self.after_edit(cx);
            }
            "tab" => {
                if platform || self.read_only {
                    return;
                }
                let cur = self.buffer.cursor();
                let text = self
                    .buffer
                    .line(cur.line)
                    .map(str::to_string)
                    .unwrap_or_default();
                let tab_size = self.tab_size;
                // Typora Tab inside a table: grid navigation (no selection).
                if self.buffer.selection().is_none() && self.line_is_table(cur.line) {
                    let grid: HashSet<usize> = self
                        .planned
                        .iter()
                        .filter(|r| matches!(r.block, Block::Table))
                        .map(|r| r.line)
                        .collect();
                    let forward = !shift;
                    self.edit(cx, |m| {
                        table_nav(m, forward, &|l| grid.contains(&l));
                    });
                    self.after_edit(cx);
                    return;
                }
                // Code/fence/frontmatter keep literal tabs.
                if !matches!(
                    classify_alone(&text),
                    Block::CodeLine | Block::Fence { .. } | Block::FrontMatter
                ) {
                    self.edit(cx, |m| on_tab(m, &text, shift, tab_size));
                    self.after_edit(cx);
                } else if !shift {
                    self.edit(cx, |m| {
                        m.tab();
                    });
                    self.after_edit(cx);
                } else {
                    // 代码块 Shift+Tab：无操作也必须停传播 —— 否则平台
                    // 回退路径会把 key_char（"\t"）当可打印文本再插一遍。
                    cx.stop_propagation();
                }
            }
            "escape" => {
                if self.lightbox_image.is_some() {
                    self.lightbox_image = None;
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if self.stats_popover_open {
                    self.stats_popover_open = false;
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if let Some(panel) = self.search_panel.clone()
                    && panel.read(cx).is_open()
                {
                    panel.update(cx, |p, cx| p.hide(window, cx));
                    cx.stop_propagation();
                    return;
                }
                // Typora：Esc 在表格里**不退出表格**，只关闭弹窗类 UI
                //（搜索面板已在上方处理）。这里额外清掉选区，其余不动。
                if self.table_escape(cx) {
                    cx.stop_propagation();
                    return;
                }
                if self.buffer.selection().is_some() {
                    self.edit(cx, |m| m.clear_selection());
                    cx.notify();
                }
            }
            "a" if platform => {
                // Typora：表格里 Cmd/Ctrl+A 只选**当前格**内容，不升级到
                // 整表/整文档。
                if self.select_table_cell_contents(cx) {
                    cx.stop_propagation();
                    return;
                }
                self.edit(cx, |m| m.select_all());
                cx.notify();
                cx.stop_propagation();
            }
            // Typora 的表格选择快捷键：Cmd/Ctrl+E 选格、Cmd/Ctrl+L 选整行。
            // 表格外 Cmd/Ctrl+E 切换行内代码（与 Cmd+B/I 同一套 toggle）。
            "e" if platform => {
                if self.select_table_cell_contents(cx) {
                    cx.stop_propagation();
                    return;
                }
                if !shift && !self.read_only {
                    let literal = self.cursor_is_source_only();
                    self.edit(cx, |m| {
                        if literal {
                            m.insert("`");
                        } else {
                            toggle_wrap(m, "`");
                        }
                    });
                    self.after_edit(cx);
                }
            }
            "h" if platform && shift && !alt => {
                if !self.read_only {
                    let literal = self.cursor_is_source_only();
                    self.edit(cx, |m| {
                        if literal {
                            m.insert("==");
                        } else {
                            toggle_wrap(m, "==");
                        }
                    });
                    self.after_edit(cx);
                }
            }
            "l" if platform => {
                // spec #14 快捷键：Cmd+Shift+Alt+L = 删除行——表格里删除本行，
                // 表格外删除光标整行（连同行尾换行）。
                if shift && alt {
                    if !self.read_only {
                        if self.cursor_in_table() {
                            self.run_table_op(cx, t::delete_row);
                        } else {
                            let line = self.buffer.cursor().line;
                            let changed = self.edit(cx, |m| {
                                let len = m.line(line).map(|l| l.chars().count()).unwrap_or(0);
                                if line + 1 < m.line_count() {
                                    // 连同行尾换行一起删。
                                    m.move_to(line, 0, false);
                                    m.move_to(line + 1, 0, true);
                                } else if line > 0 {
                                    // 末行：连同上一行末尾的换行一起删。
                                    let prev_len =
                                        m.line(line - 1).map(|l| l.chars().count()).unwrap_or(0);
                                    m.move_to(line - 1, prev_len, false);
                                    m.move_to(line, len, true);
                                } else {
                                    m.move_to(line, 0, false);
                                    m.move_to(line, len, true);
                                }
                                m.delete_selection()
                            });
                            if changed {
                                self.after_edit(cx);
                            }
                        }
                    }
                    cx.stop_propagation();
                    return;
                }
                if self.select_table_row(cx) {
                    cx.stop_propagation();
                }
            }
            "b" if platform => {
                if !self.read_only {
                    let literal = self.cursor_is_source_only();
                    self.edit(cx, |m| {
                        if literal {
                            m.insert("**");
                        } else {
                            toggle_wrap(m, "**");
                        }
                    });
                    self.after_edit(cx);
                }
            }
            "i" if platform => {
                if !self.read_only {
                    let literal = self.cursor_is_source_only();
                    self.edit(cx, |m| {
                        if literal {
                            m.insert("*");
                        } else {
                            toggle_wrap(m, "*");
                        }
                    });
                    self.after_edit(cx);
                }
            }
            "k" if platform => {
                if !self.read_only {
                    let literal = self.cursor_is_source_only();
                    self.edit(cx, |m| {
                        if literal {
                            m.insert("[]()");
                        } else {
                            insert_link(m);
                        }
                    });
                    self.after_edit(cx);
                }
            }
            "c" if platform => {
                self.copy_selection_or_table_row(cx);
                cx.stop_propagation();
            }
            "x" if platform && shift && !alt => {
                if !self.read_only {
                    let literal = self.cursor_is_source_only();
                    self.edit(cx, |m| {
                        if literal {
                            m.insert("~~");
                        } else {
                            toggle_wrap(m, "~~");
                        }
                    });
                    self.after_edit(cx);
                }
            }
            "x" if platform => {
                if !self.cut_selection_to_clipboard(cx) {
                    cx.stop_propagation();
                }
            }
            "v" if platform => {
                self.paste_from_clipboard(cx);
                cx.stop_propagation();
            }
            "z" if platform => {
                if self.read_only {
                    cx.stop_propagation();
                    return;
                }
                // 撤销/重做恢复历史原样（表格不再自动重排）。
                let changed = self.edit(cx, |m| if shift { m.redo() } else { m.undo() });
                if changed {
                    self.after_edit(cx);
                } else {
                    cx.stop_propagation();
                }
            }
            "f" if platform => {
                // 代码编辑器同款查找面板（只读也允许查找，替换行自动隐藏）。
                self.open_search(window, cx);
                cx.stop_propagation();
            }
            "g" if platform => {
                if self.search_panel.is_none() {
                    self.open_search(window, cx);
                    if shift && let Some(panel) = self.search_panel.clone() {
                        panel.update(cx, |p, cx| p.jump(-1, window, cx));
                    }
                } else if let Some(panel) = self.search_panel.clone() {
                    panel.update(cx, |p, cx| p.jump(if shift { -1 } else { 1 }, window, cx));
                }
                cx.stop_propagation();
            }
            "/" if platform => {
                // Typora 源码模式切换（与状态条"源码"芯片同一开关）。
                self.toggle_show_source(cx);
                cx.stop_propagation();
            }
            "o" if platform && shift => {
                // Typora 大纲侧栏显隐（与状态条按钮同一开关）。
                self.show_outline = !self.show_outline;
                cx.notify();
                cx.stop_propagation();
            }
            _ => {}
        }
        // 可打印文本不再在这里写：统一走平台 `EntityInputHandler`
        //（`replace_text_in_range` → [`Self::type_text`]）。本函数只处理
        // 具名键；未消费的可打印键由平台回退到 input handler，中文 IME
        // 的 `insertText` 与 ASCII 输入因此走同一条写路径。
    }

    /// Selected text as *source* markdown (markers included), for copy.
    fn selected_source_text(&self) -> Option<String> {
        let (s, e) = self.buffer.selection()?;
        let mut out = String::new();
        for line in s.line..=e.line {
            let text = self.buffer.line(line)?;
            let chars: Vec<char> = text.chars().collect();
            let (a, b) = if line == s.line && line == e.line {
                (s.col.min(chars.len()), e.col.min(chars.len()))
            } else if line == s.line {
                (s.col.min(chars.len()), chars.len())
            } else if line == e.line {
                (0, e.col.min(chars.len()))
            } else {
                (0, chars.len())
            };
            if line > s.line {
                out.push('\n');
            }
            out.extend(chars[a..b].iter());
        }
        Some(out)
    }

    /// The source text of the fenced code block whose opening fence is at
    /// source line `block_id` (used by the copy button).
    ///
    /// Reads the buffer at call time: the joined text is only needed on click,
    /// so the render path never builds it. The block's row range comes from the
    /// cached geometry, so this is exact even for nested fences.
    fn code_block_source(&self, block_id: usize) -> String {
        let geo = &self.planned_geometry;
        for gi in 0..geo.group_count() {
            let Some((code, _lang)) = geo.group_fence(gi) else {
                continue;
            };
            if geo.group_fence_open_line(gi) != Some(block_id) {
                continue;
            }
            return code
                .iter()
                .map(|pi| self.buffer.line(*pi).unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n");
        }
        String::new()
    }

    /// 图片卡片：本地文件 / 远程 URL 统一走文档级缓存 + 后台加载。
    fn image_card_cached(
        &mut self,
        url: &str,
        alt: &str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let cache = self.image_cache.clone();
        // `doc_path` 是**文档文件**路径（粘贴归档用它定位 `<stem>.assets/`）；
        // 相对图片引用要的是**所在目录**，不是文件本身。
        let doc_dir = self
            .doc_path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let mut ctx = crate::editor::md_image::ImageContext::from_doc_dir(doc_dir);
        ctx.roots = self.image_roots.clone();
        let state = cache.update(cx, |cache, cx| cache.slot(url, &ctx, cx));
        let max_width = self.image_resize_max_width();
        MarkdownElementBuilder::image_card_slot(url, alt, None, state, max_width, cx)
    }

    /// 查询图片缓存里已解码的自然尺寸（未就绪返回 None）。
    fn image_natural_size(&mut self, url: &str, cx: &mut Context<Self>) -> Option<(u32, u32)> {
        use crate::editor::md_image::{ImageContext, SlotState};
        let cache = self.image_cache.clone();
        let doc_dir = self
            .doc_path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let mut ctx = ImageContext::from_doc_dir(doc_dir);
        ctx.roots = self.image_roots.clone();
        let state = cache.update(cx, |cache, cx| cache.slot(url, &ctx, cx));
        match state {
            SlotState::Ready(_, size) => Some(size),
            _ => None,
        }
    }

    /// 当前正文栏可用宽度（跟随自定义阅读宽度）。
    fn image_resize_max_width(&self) -> f32 {
        let max_col = self.reading_width.clamp(560.0, 1400.0);
        let w = f32::from(self.scroll.bounds().size.width);
        if w > 100.0 {
            (w - 64.0).clamp(200.0, max_col)
        } else {
            (max_col - 64.0).max(200.0)
        }
    }

    fn begin_image_resize(
        &mut self,
        target: ImageResizeTarget,
        x: f32,
        start_width: f32,
        ratio: f32,
    ) {
        self.image_resize = Some(ImageResizeState {
            target,
            start_x: x,
            start_width,
            ratio: ratio.max(0.05),
            width: start_width,
            dragging: false,
            pointer: gpui::point(px(x), px(0.0)),
        });
    }

    fn update_image_resize(&mut self, position: gpui::Point<Pixels>, cx: &mut Context<Self>) {
        let max_w = self.image_resize_max_width();
        if let Some(r) = self.image_resize.as_mut() {
            let delta = f32::from(position.x) - r.start_x;
            r.width = (r.start_width + delta).clamp(24.0, max_w);
            r.dragging = true;
            r.pointer = position;
            cx.notify();
        }
    }

    fn finish_image_resize(&mut self, cx: &mut Context<Self>) {
        let Some(r) = self.image_resize.take() else {
            return;
        };
        if r.dragging && (r.width - r.start_width).abs() >= 1.0 {
            let width = ImageWidth::Px(r.width.round().max(1.0) as u32);
            self.apply_image_width(r.target, Some(width), cx);
        }
        cx.notify();
    }

    fn resize_image_to_percent(
        &mut self,
        target: ImageResizeTarget,
        percent: u32,
        cx: &mut Context<Self>,
    ) {
        let width = (percent > 0).then_some(ImageWidth::Percent(percent * 100));
        self.apply_image_width(target, width, cx);
    }

    /// 把图片宽度写回源码（保留光标/选区，一步撤销）。
    fn apply_image_width(
        &mut self,
        target: ImageResizeTarget,
        width: Option<ImageWidth>,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let line_no = match target {
            ImageResizeTarget::Markdown { line, .. } | ImageResizeTarget::Html { line, .. } => line,
        };
        let Some(old_line) = self.buffer.line(line_no).map(str::to_string) else {
            return;
        };
        let new_line = match target {
            ImageResizeTarget::Markdown { index, .. } => {
                let Some((_, offset)) = image_body_span(&old_line) else {
                    return;
                };
                // 只有纯图片行（可选缩进，无列表/引用/标题前缀）改写为 HTML
                // 块；带前缀的行改成行内 HTML 不会渲染成图片。
                if !old_line[..offset].trim().is_empty() {
                    return;
                }
                let Some(images) = parse_image_line_multi(&old_line) else {
                    return;
                };
                if index >= images.len() {
                    return;
                }
                let tags: Vec<String> = images
                    .iter()
                    .enumerate()
                    .map(|(i, (alt, url))| {
                        image_resize::img_tag(url, alt, if i == index { width } else { None })
                    })
                    .collect();
                format!("{}{}", &old_line[..offset], tags.join(" "))
            }
            ImageResizeTarget::Html { start, end, .. } => {
                let Some(tag) = old_line.get(start..end) else {
                    return;
                };
                let Some(new_tag) = image_resize::resize_html_img_tag(tag, width) else {
                    return;
                };
                match image_resize::replace_range(&old_line, start..end, &new_tag) {
                    Some(line) => line,
                    None => return,
                }
            }
        };
        if new_line == old_line {
            return;
        }
        let saved_cursor = self.buffer.cursor();
        let saved_sel = self.buffer.selection();
        let old_chars = old_line.chars().count();
        self.edit(cx, |m| {
            m.move_to(line_no, 0, false);
            m.move_to(line_no, old_chars, true);
            m.insert(&new_line);
            match saved_sel {
                Some((s, e)) => {
                    m.move_to(s.line, s.col, false);
                    m.move_to(e.line, e.col, true);
                }
                None => m.move_to(saved_cursor.line, saved_cursor.col, false),
            }
        });
        self.after_edit(cx);
    }

    /// 图片右侧拖拽把手：hover 图片显现；按下记录起点，拖动经
    /// `on_drag_move` 更新宽度，松手由根节点 `on_drop` 改写源码。
    fn image_resize_handle(
        &self,
        target: ImageResizeTarget,
        start_width: f32,
        ratio: f32,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let ui = cx.theme().ui;
        let id = match target {
            ImageResizeTarget::Markdown { line, index } => {
                format!("live-img-handle-{line}-{index}")
            }
            ImageResizeTarget::Html { line, start, .. } => {
                format!("live-img-handle-{line}-{start}")
            }
        };
        div()
            .id(SharedString::from(id))
            .debug_selector(|| "live-image-resize-handle".into())
            .absolute()
            .right(px(-7.0))
            .top(px(0.0))
            .bottom(px(0.0))
            .flex()
            .items_center()
            .invisible()
            .group_hover("live-md-image", |s| s.visible())
            .cursor_ew_resize()
            .child(
                div()
                    .w(px(4.0))
                    .h(px(28.0))
                    .rounded_full()
                    .bg(ui.accent.opacity(0.5))
                    .hover(|s| s.bg(ui.accent.opacity(0.85))),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                    this.begin_image_resize(target, f32::from(e.position.x), start_width, ratio);
                }),
            )
            .on_drag(ImageResizeDrag, move |_, _, _window, cx| {
                cx.stop_propagation();
                cx.new(|_| ImageResizeGhost)
            })
            .into_any_element()
    }

    /// 一行里的多张图片：横向排布（`README` 徽章风格），自动换行。
    ///
    /// 单张也走这里，保证「纯图片行」的间距/宽度上限只有一处口径。
    fn image_strip(
        &mut self,
        images: &[(String, String)],
        line: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let ent = cx.entity();
        let src_line = self
            .buffer
            .line(line)
            .map(str::to_string)
            .unwrap_or_default();
        let pure = image_body_span(&src_line)
            .is_some_and(|(_, offset)| src_line[..offset].trim().is_empty());
        let mut strip = gpui::div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_start()
            .gap_2();
        for (idx, (alt, url)) in images.iter().enumerate() {
            let card = self.image_card_cached(url, alt, cx);
            let lb_url = SharedString::from(url.clone());
            let lb_alt = SharedString::from(alt.clone());
            let wrap = gpui::div()
                .flex_shrink_0()
                .relative()
                .group("live-md-image")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, e: &MouseDownEvent, _window, cx| {
                        if e.click_count >= 2 {
                            this.lightbox_image = Some((lb_url.clone(), lb_alt.clone()));
                            cx.notify();
                            cx.stop_propagation();
                        }
                    }),
                )
                .child(card);
            if pure
                && !self.read_only
                && let Some((w, h)) = self.image_natural_size(url, cx)
            {
                let ratio = w as f32 / h.max(1) as f32;
                let start_width = (w as f32).min(self.image_resize_max_width());
                let target = ImageResizeTarget::Markdown { line, index: idx };
                let handle = self.image_resize_handle(target, start_width, ratio, cx);
                let ent_clone = ent.clone();
                let el = wrap
                    .child(handle)
                    .context_menu(
                        SharedString::from(format!("live-img-menu-{line}-{idx}")),
                        move |menu, _window, _cx| {
                            image_resize_menu(menu, ent_clone.clone(), target)
                        },
                    )
                    .into_any_element();
                strip = strip.child(el);
                continue;
            }
            strip = strip.child(wrap);
        }
        strip.into_any_element()
    }

    /// 测试探针：图片缓存实体（渲染路径实际使用的那一个）。
    #[cfg(test)]
    pub(crate) fn image_cache_entity(&self) -> Entity<crate::editor::md_image::ImageCache> {
        self.image_cache.clone()
    }

    /// 将当前文本同步进查找面板（防抖落地点）。
    ///
    /// 面板已关时跳过（没有匹配要维护）。`SearchMatcher::update` 内部有
    /// `Rope` 相等性早退，因此这里无需自己判重。
    fn flush_search_sync(&mut self, cx: &mut Context<Self>) {
        self.search_sync_version = None;
        let Some(panel) = self.search_panel.clone() else {
            return;
        };
        if !panel.read(cx).is_open() {
            return;
        }
        let text = Rope::from(self.buffer.text());
        panel.update(cx, |p, _| p.sync_text(&text));
    }

    /// 立即把文本同步进查找面板（打开面板 / 跳转 / 替换前调用，保证匹配
    /// 与当前文本一致）。
    fn sync_search_now(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.search_panel.clone() {
            let text = Rope::from(self.buffer.text());
            panel.update(cx, |p, _| p.sync_text(&text));
        }
    }

    /// 查找面板匹配同步的防抖窗口（面板开着时）。
    const SEARCH_SYNC_DEBOUNCE_MS: u64 = 120;

    /// Copy-button feedback for fenced code cards (mirrors `Markdown`).
    pub fn mark_code_block_copied(&mut self, id: usize, cx: &mut Context<Self>) {
        self.copied_code_blocks.insert(id);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            this.update(cx, |this, cx| {
                this.copied_code_blocks.remove(&id);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ---- HTML 块渲染（README 风格的居中头图 / 徽章 / details） -----------

    /// 激活 HTML 里的链接（`<a href>` / 图片链接）：锚点走文档内跳转，
    /// 其余交给编辑器处理（外链安全打开 / 文档相对路径）。
    fn html_activate_link(&mut self, href: &str, cx: &mut Context<Self>) {
        if href.is_empty() {
            return;
        }
        match classify_link(href) {
            LinkTarget::Anchor(slug) => {
                self.jump_to_anchor(&slug, cx);
            }
            _ => cx.emit(LiveViewEvent::LinkClick(href.to_string())),
        }
        cx.notify();
    }

    // ---- `[TOC]` 目录卡片（光标进入该行即 reveal 回 `[TOC]` 源码） --------

    fn toc_card(
        &self,
        outline: &[(usize, u8, String)],
        numbers: &HashMap<usize, String>,
        toc_line: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let ui = cx.theme().ui;
        let card_bg = cx.theme().editor_surface(1.06);
        let mut card = div()
            .id(("live-toc", toc_line))
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(2.))
            .rounded(px(8.))
            .border_1()
            .border_color(ui.border.opacity(0.5))
            .bg(card_bg)
            .px(px(14.))
            .py(px(10.))
            .text_size(px(13.5))
            .line_height(rems(1.55))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                    if e.modifiers.platform {
                        return;
                    }
                    window.focus(&this.focus, cx);
                    this.edit_no_scroll(cx, |m| m.move_to(toc_line, 0, false));
                    cx.notify();
                    cx.stop_propagation();
                }),
            )
            .child(
                div()
                    .pb(px(4.))
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(ui.text_muted)
                    .child("目录"),
            );
        if outline.is_empty() {
            return card
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(ui.text_muted)
                        .child("（暂无标题）"),
                )
                .into_any_element();
        }
        for (target_line, level, title) in outline {
            let target = *target_line;
            let lvl = (*level).clamp(1, 6);
            let indent = px(((lvl - 1) as f32) * 14.0);
            let size = match lvl {
                1 => 15.0,
                2 => 14.0,
                3 => 13.5,
                _ => 13.0,
            };
            let color = match lvl {
                1 | 2 => ui.text,
                3 => ui.text.opacity(0.86),
                _ => ui.text_muted,
            };
            let weight = if lvl <= 2 {
                gpui::FontWeight::SEMIBOLD
            } else {
                gpui::FontWeight::NORMAL
            };
            let row = div()
                .id(SharedString::from(format!(
                    "live-toc-item-{toc_line}-{target}"
                )))
                .w_full()
                .flex()
                .items_center()
                .rounded(px(4.))
                .pl(indent)
                .pr(px(4.))
                .py(px(2.))
                .cursor_pointer()
                .hover(|s| s.bg(ui.tab_hover_background))
                .text_size(px(size))
                .font_weight(weight)
                .text_color(color)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                        if e.modifiers.platform {
                            return;
                        }
                        window.focus(&this.focus, cx);
                        this.jump_to_line(target, cx);
                        cx.notify();
                        cx.stop_propagation();
                    }),
                )
                .child(match numbers.get(&target) {
                    Some(num) => format!("{num} {title}"),
                    None => title.clone(),
                });
            card = card.child(row);
        }
        card.into_any_element()
    }

    /// 给 HTML 子块套一层「点击把光标落到对应源行」的外壳（进入源码态）。
    fn html_clickable_block(
        &self,
        id: SharedString,
        line: usize,
        inner: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .w_full()
            .flex_shrink_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                    if e.modifiers.platform {
                        return;
                    }
                    window.focus(&this.focus, cx);
                    this.edit_no_scroll(cx, |m| m.move_to(line, 0, false));
                    cx.notify();
                    cx.stop_propagation();
                }),
            )
            .child(inner)
    }

    /// 一段行内文本（可含链接）→ StyledText / InteractiveText 元素。
    /// 空文本返回 None。
    #[allow(clippy::too_many_arguments)]
    fn html_text_piece(
        &self,
        items: &[&HInline],
        base: &gpui::TextStyle,
        block_line: usize,
        style: &MarkdownStyle,
        colors: &LiveColors,
        cx: &mut Context<Self>,
        next_id: &mut usize,
    ) -> Option<gpui::AnyElement> {
        let (text, runs, links) = html_text_runs(items, base, style, colors);
        if text.is_empty() {
            return None;
        }
        if links.is_empty() {
            return Some(
                div()
                    .child(StyledText::new(text).with_runs(runs))
                    .into_any_element(),
            );
        }
        let idx = *next_id;
        *next_id += 1;
        let entity = cx.entity();
        let ranges: Vec<std::ops::Range<usize>> = links.iter().map(|(r, _)| r.clone()).collect();
        let targets: Vec<String> = links.into_iter().map(|(_, href)| href).collect();
        let interactive = gpui::InteractiveText::new(
            SharedString::from(format!("live-html-text-{block_line}-{idx}")),
            StyledText::new(text).with_runs(runs),
        )
        .on_click(ranges, move |ix, window, cx| {
            if !window.modifiers().platform {
                return;
            }
            if let Some(href) = targets.get(ix).cloned() {
                entity.update(cx, |this, cx| this.html_activate_link(&href, cx));
            }
        });
        Some(interactive.into_any_element())
    }

    /// 渲染一行（Break 拆分后的）HTML 行内序列：纯文本用对齐的
    /// StyledText；含图片时用 flex-wrap 行排列（居中徽章/截图）。
    #[allow(clippy::too_many_arguments)]
    fn html_inline_line(
        &mut self,
        items: &[&HInline],
        base: &gpui::TextStyle,
        align: Align,
        block_line: usize,
        click_line: usize,
        style: &MarkdownStyle,
        colors: &LiveColors,
        cx: &mut Context<Self>,
        next_id: &mut usize,
    ) -> gpui::AnyElement {
        let has_image = items
            .iter()
            .any(|inline| matches!(inline, HInline::Image(_)));
        if has_image
            && items.len() == 1
            && let HInline::Image(image) = items[0]
            && image
                .width
                .and_then(HLength::fraction)
                .is_some_and(|frac| frac >= 0.999)
        {
            // 100% 宽图片走块级容器：百分比宽度直接相对正文栏宽，不依赖
            // 弹性容器对百分比 flex item 的解析。
            let sub = *next_id;
            *next_id += 1;
            let el = self.html_image_element(image, block_line, click_line, sub, cx);
            return div().w_full().flex_shrink_0().child(el).into_any_element();
        }
        if !has_image {
            let ta = match align {
                Align::Center => TextAlign::Center,
                Align::Right => TextAlign::Right,
                _ => TextAlign::Left,
            };
            let mut line = div().w_full().flex_shrink_0().text_align(ta);
            if let Some(piece) =
                self.html_text_piece(items, base, block_line, style, colors, cx, next_id)
            {
                line = line.child(piece);
            } else {
                line = line.h(px(10.));
            }
            return line.into_any_element();
        }
        let mut row = div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_2();
        row = match align {
            Align::Center => row.justify_center(),
            Align::Right => row.justify_end(),
            _ => row.justify_start(),
        };
        let mut buf: Vec<&HInline> = Vec::new();
        for inline in items {
            match inline {
                HInline::Text { .. } => buf.push(*inline),
                HInline::Break => {
                    if let Some(piece) =
                        self.html_text_piece(&buf, base, block_line, style, colors, cx, next_id)
                    {
                        row = row.child(div().flex_shrink_0().min_w_0().child(piece));
                    }
                    buf.clear();
                }
                HInline::Image(image) => {
                    if let Some(piece) =
                        self.html_text_piece(&buf, base, block_line, style, colors, cx, next_id)
                    {
                        row = row.child(div().flex_shrink_0().min_w_0().child(piece));
                    }
                    buf.clear();
                    let sub = *next_id;
                    *next_id += 1;
                    let el = self.html_image_element(image, block_line, click_line, sub, cx);
                    row = row.child(el);
                }
            }
        }
        if let Some(piece) =
            self.html_text_piece(&buf, base, block_line, style, colors, cx, next_id)
        {
            row = row.child(div().flex_shrink_0().min_w_0().child(piece));
        }
        row.into_any_element()
    }

    /// 渲染一个 HTML 块：遵守 align/heading 样式、图片按 px / 百分比
    /// 缩放，`<details>` 用 `html_details` 记住折叠状态。
    #[allow(clippy::too_many_arguments)]
    fn render_html_blocks(
        &mut self,
        blocks: &[HBlock],
        block_line: usize,
        block_last: usize,
        doc_hash: u64,
        style: &MarkdownStyle,
        colors: &LiveColors,
        cx: &mut Context<Self>,
        next_id: &mut usize,
    ) -> gpui::Div {
        let mut out = div().w_full().flex().flex_col();
        let base_body = style.base_text_style.clone();
        for block in blocks {
            match block {
                HBlock::Paragraph {
                    align,
                    line,
                    inlines,
                } => {
                    let click_line = (block_line + *line).min(block_last);
                    let lines = html_split_lines(inlines);
                    let mut para = div().w_full().flex().flex_col().my_1();
                    for items in lines {
                        let el = self.html_inline_line(
                            &items, &base_body, *align, block_line, click_line, style, colors, cx,
                            next_id,
                        );
                        para = para.child(el);
                    }
                    let id = *next_id;
                    *next_id += 1;
                    let wrapper = self.html_clickable_block(
                        SharedString::from(format!("live-html-p-{block_line}-{id}")),
                        click_line,
                        para,
                        cx,
                    );
                    out = out.child(wrapper);
                }
                HBlock::Heading {
                    level,
                    align,
                    line,
                    inlines,
                } => {
                    let level = (*level).clamp(1, 6);
                    let click_line = (block_line + *line).min(block_last);
                    let mut head = match level {
                        1 => div().mt_8().mb_4().pb_2(),
                        2 => div().mt_7().mb_3().pb_2(),
                        3 => div().mt_6().mb_3(),
                        4 => div().mt_6().mb_2(),
                        _ => div().mt_4().mb_2(),
                    };
                    head = head.w_full().flex_shrink_0().flex().flex_col();
                    head.style().refine(&style.heading);
                    let level_ref = style
                        .heading_level_styles
                        .get(level as usize - 1)
                        .cloned()
                        .flatten();
                    if let Some(r) = level_ref.clone() {
                        head.style().refine(&gpui::StyleRefinement {
                            text: r,
                            ..Default::default()
                        });
                    }
                    if level <= 2
                        && let Some(color) = style.heading_border_color
                    {
                        head = head.border_b_1().border_color(color);
                    }
                    let mut base = base_body.clone();
                    if let Some(r) = &level_ref {
                        base.refine(r);
                    }
                    for items in html_split_lines(inlines) {
                        let el = self.html_inline_line(
                            &items, &base, *align, block_line, click_line, style, colors, cx,
                            next_id,
                        );
                        head = head.child(el);
                    }
                    let id = *next_id;
                    *next_id += 1;
                    let wrapper = self.html_clickable_block(
                        SharedString::from(format!("live-html-h-{block_line}-{id}")),
                        click_line,
                        head,
                        cx,
                    );
                    out = out.child(wrapper);
                }
                HBlock::Rule => {
                    let base_font = f32::from(style.base_font_size_px);
                    let rule_h = MarkdownStyle::rule_thickness(base_font);
                    let rule_margin = MarkdownStyle::rule_spacing(base_font);
                    let inner = div()
                        .w_full()
                        .mt(px(rule_margin))
                        .mb(px(rule_margin))
                        .h(px(rule_h))
                        .bg(colors.rule);
                    let id = *next_id;
                    *next_id += 1;
                    let wrapper = self.html_clickable_block(
                        SharedString::from(format!("live-html-rule-{block_line}-{id}")),
                        block_line,
                        inner,
                        cx,
                    );
                    out = out.child(wrapper);
                }
                HBlock::Details {
                    id: details_id,
                    open: open_attr,
                    summary,
                    blocks: body_blocks,
                    line,
                } => {
                    let key = (doc_hash, *details_id);
                    let is_open = *self.html_details.entry(key).or_insert(*open_attr);
                    let click_line = (block_line + *line).min(block_last);
                    let mut card = div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .my_2()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(cx.theme().ui.border.opacity(0.6))
                        .bg(cx.theme().editor_surface(1.06))
                        .overflow_hidden();
                    let sid = *next_id;
                    *next_id += 1;
                    let mut summary_base = base_body.clone();
                    summary_base.font_weight = gpui::FontWeight(600.);
                    let summary_refs: Vec<&HInline> = summary.iter().collect();
                    let summary_piece = self.html_text_piece(
                        &summary_refs,
                        &summary_base,
                        block_line,
                        style,
                        colors,
                        cx,
                        next_id,
                    );
                    let initial_open = *open_attr;
                    let mut head = div()
                        .id(SharedString::from(format!(
                            "live-html-details-{block_line}-{sid}"
                        )))
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .cursor_pointer()
                        .hover(|s| s.bg(cx.theme().ui.tab_hover_background))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _e, window, cx| {
                                let cur = *this.html_details.entry(key).or_insert(initial_open);
                                this.html_details.insert(key, !cur);
                                window.focus(&this.focus, cx);
                                cx.notify();
                                cx.stop_propagation();
                            }),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(12.))
                                .text_color(cx.theme().ui.text_muted)
                                .child(if is_open { "▾" } else { "▸" }),
                        );
                    if let Some(piece) = summary_piece {
                        head = head.child(div().flex_1().min_w_0().child(piece));
                    } else {
                        head = head.child(div().flex_1().min_w_0().child("Details"));
                    }
                    card = card.child(head);
                    if is_open && !body_blocks.is_empty() {
                        let body = self.render_html_blocks(
                            body_blocks,
                            block_line,
                            block_last,
                            doc_hash,
                            style,
                            colors,
                            cx,
                            next_id,
                        );
                        let bid = *next_id;
                        *next_id += 1;
                        let body = self
                            .html_clickable_block(
                                SharedString::from(format!(
                                    "live-html-details-body-{block_line}-{bid}"
                                )),
                                click_line,
                                body,
                                cx,
                            )
                            .px_3()
                            .pb_2();
                        card = card.child(body);
                    }
                    out = out.child(card);
                }
                HBlock::Code { lang, text } => {
                    let mut card = div().w_full().flex().flex_col();
                    card.style().refine(&style.code_block);
                    if let Some(lang) = lang
                        && !lang.is_empty()
                    {
                        card = card.child(
                            div()
                                .text_size(px(10.))
                                .line_height(px(14.))
                                .font_weight(gpui::FontWeight(600.))
                                .text_color(colors.dim)
                                .mb_1()
                                .child(lang.clone()),
                        );
                    }
                    for line in if text.is_empty() {
                        vec![""]
                    } else {
                        text.lines().collect()
                    } {
                        card = card.child(div().child(SharedString::from(line.to_string())));
                    }
                    let id = *next_id;
                    *next_id += 1;
                    let wrapper = self.html_clickable_block(
                        SharedString::from(format!("live-html-code-{block_line}-{id}")),
                        block_line,
                        card,
                        cx,
                    );
                    out = out.child(wrapper);
                }
                HBlock::Raw { tag, text } => {
                    let mut card = div()
                        .w_full()
                        .my_2()
                        .flex()
                        .flex_col()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(cx.theme().ui.border.opacity(0.4))
                        .bg(colors.elevated_bg)
                        .px_3()
                        .py_2()
                        .text_size(px(12.))
                        .line_height(rems(1.5))
                        .text_color(colors.dim);
                    if let Some(family) = &style.inline_code.font_family {
                        card = card.font_family(family.clone());
                    }
                    card = card.child(
                        div()
                            .text_size(px(10.))
                            .text_color(colors.dim.opacity(0.8))
                            .child(*tag),
                    );
                    for line in text.lines() {
                        card = card.child(div().child(SharedString::from(line.to_string())));
                    }
                    let id = *next_id;
                    *next_id += 1;
                    let wrapper = self.html_clickable_block(
                        SharedString::from(format!("live-html-raw-{block_line}-{id}")),
                        block_line,
                        card,
                        cx,
                    );
                    out = out.child(wrapper);
                }
            }
        }
        out
    }

    /// HTML 图片：与只读预览共用文档级图片缓存，但按 HTML 的
    /// width/height（px 或百分比）排版，不加 Notion 卡片外框。
    fn html_image_element(
        &mut self,
        img: &HImage,
        block_line: usize,
        click_line: usize,
        sub_id: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use crate::editor::md_image::{ImageContext, SlotState};
        let cache = self.image_cache.clone();
        let doc_dir = self
            .doc_path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let mut ctx = ImageContext::from_doc_dir(doc_dir);
        ctx.roots = self.image_roots.clone();
        let state = cache.update(cx, |cache, cx| cache.slot(&img.url, &ctx, cx));
        let ui = cx.theme().ui;
        let alt = if img.alt.is_empty() {
            img.url.clone()
        } else {
            img.alt.clone()
        };
        let mut el = div()
            .id(SharedString::from(format!(
                "live-html-img-{click_line}-{sub_id}"
            )))
            .flex_shrink_0();
        let mut natural: Option<(f32, f32)> = None;
        match state {
            SlotState::Ready(image, (w, h)) => {
                let nw = w.max(1) as f32;
                let nh = h.max(1) as f32;
                let ratio = nw / nh;
                let column_w = self.image_resize_max_width();
                let initial_width = match (img.width, img.height) {
                    (Some(HLength::Px(pw)), _) => pw as f32,
                    (Some(HLength::Percent(bp)), _) => column_w * (bp as f32 / 10_000.0),
                    (None, Some(HLength::Px(ph))) => nw * (ph as f32 / nh),
                    (None, Some(HLength::Percent(bp))) => column_w * (bp as f32 / 10_000.0),
                    (None, None) => nw.min(640.0),
                };
                natural = Some((initial_width, ratio));
                match (img.width, img.height) {
                    (Some(HLength::Px(pw)), Some(HLength::Px(ph))) => {
                        el = el.w(px(pw as f32)).h(px(ph as f32));
                    }
                    (Some(HLength::Px(pw)), Some(HLength::Percent(bp))) => {
                        el = el.w(px(pw as f32)).h(gpui::relative(bp as f32 / 10_000.0));
                    }
                    (Some(HLength::Px(pw)), None) => {
                        let pw_f = pw as f32;
                        el = el.w(px(pw_f)).h(px((pw_f / ratio).max(1.0)));
                    }
                    (Some(HLength::Percent(bp)), Some(HLength::Px(ph))) => {
                        el = el.w(gpui::relative(bp as f32 / 10_000.0)).h(px(ph as f32));
                    }
                    (Some(HLength::Percent(bp)), _) => {
                        el = el
                            .w(gpui::relative(bp as f32 / 10_000.0))
                            .aspect_ratio(ratio);
                    }
                    (None, Some(HLength::Px(ph))) => {
                        let wpx = (nw * (ph as f32 / nh)).min(16_384.0);
                        el = el.w(px(wpx)).h(px(ph as f32));
                    }
                    (None, Some(HLength::Percent(bp))) => {
                        el = el
                            .w(px(nw.min(640.)))
                            .h(gpui::relative(bp as f32 / 10_000.0));
                    }
                    (None, None) => {
                        let w_px = nw.min(640.0);
                        el = el.w(px(w_px)).h(px((w_px / ratio).max(1.0)));
                    }
                }
                el = el.child(
                    gpui::img(image)
                        .w_full()
                        .h_full()
                        .object_fit(gpui::ObjectFit::Contain),
                );
            }
            SlotState::Loading | SlotState::Failed | SlotState::Unsupported => {
                el = el
                    .px(px(4.))
                    .py(px(2.))
                    .rounded(px(4.))
                    .text_size(px(11.))
                    .text_color(ui.text_muted)
                    .child(alt);
            }
        }
        let mut resize_target = None;
        if let Some((start_width, ratio)) = natural
            && !self.read_only
            && img.tag_range.end > img.tag_range.start
        {
            let target = ImageResizeTarget::Html {
                line: block_line + img.line,
                start: img.tag_range.start,
                end: img.tag_range.end,
            };
            let handle = self.image_resize_handle(target, start_width, ratio, cx);
            el = el.relative().group("live-md-image").child(handle);
            resize_target = Some(target);
        }
        if let Some(href) = img.link.clone() {
            el = el.cursor_pointer().on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    if e.modifiers.platform || this.read_only {
                        this.html_activate_link(&href, cx);
                    } else {
                        this.edit_no_scroll(cx, |m| m.move_to(click_line, 0, false));
                        cx.notify();
                    }
                    cx.stop_propagation();
                }),
            );
        } else {
            el = el.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                    if e.modifiers.platform {
                        return;
                    }
                    window.focus(&this.focus, cx);
                    this.edit_no_scroll(cx, |m| m.move_to(click_line, 0, false));
                    cx.notify();
                    cx.stop_propagation();
                }),
            );
        }
        if let Some(target) = resize_target {
            let ent = cx.entity();
            el.context_menu(
                SharedString::from(format!(
                    "live-html-img-menu-{}-{}",
                    block_line + img.line,
                    img.tag_range.start
                )),
                move |menu, _window, _cx| image_resize_menu(menu, ent.clone(), target),
            )
            .into_any_element()
        } else {
            el.into_any_element()
        }
    }
}

mod geometry;
mod helpers;
mod render;
mod traits;
#[cfg(test)]
mod tests;

pub(crate) use geometry::{CellHit, Group, PlanGeometry, RowHit, RowLayoutInfo};
use geometry::*;
pub(crate) use helpers::{
    MermaidZoom, folded_hidden_ranges, has_rich_inline_runs, heading_fold_ranges, is_line_folded,
};
use helpers::*;
#[allow(unused_imports)]
use render::*;
