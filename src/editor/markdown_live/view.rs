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
                if !self.cursor_is_source_only() && transformed == text {
                    if let Some(md) = paste::read_clipboard_html()
                        .and_then(|html| paste::html_to_markdown(&html))
                    {
                        transformed = md;
                    }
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
                        let unwrapped = self.edit(cx, |m| backspace_unwrap_link(m));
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
                let _ = entity.update(cx, |this, cx| this.html_activate_link(&href, cx));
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

/// Render a display formula into a GPUI element. Formulas wider than the
/// available reading column are scaled down (to at most half size), matching
/// Winc's `math_block` behavior.
fn math_formula_el(
    tex: &str,
    base_font: f32,
    avail_w: f32,
    colors: &LiveColors,
    error: Hsla,
    window: &Window,
) -> gpui::AnyElement {
    let mut b = math_layout::layout_math(tex, base_font, true, colors.text, error, window);
    if b.w > avail_w.max(1.0) && b.w > 0.0 {
        let scaled = (base_font * (avail_w / b.w)).max(base_font * 0.5);
        b = math_layout::layout_math(tex, scaled, true, colors.text, error, window);
    }
    MathElement::new(b).into_any_element()
}

/// Compute each heading's collapsible section range `heading_line -> end_line`
/// (exclusive, up to the next heading with `level <= self.level` or document end).
pub(crate) fn heading_fold_ranges(rows: &[Rc<PlannedRow>]) -> HashMap<usize, usize> {
    let mut ranges = HashMap::new();
    let total = rows.len();
    for (i, row) in rows.iter().enumerate() {
        let RowKind::Heading(level) = row.plan.kind else {
            continue;
        };
        let mut end_line = total;
        for next in rows.iter().skip(i + 1) {
            if let RowKind::Heading(other) = next.plan.kind
                && other <= level
            {
                end_line = next.line;
                break;
            }
        }
        ranges.insert(row.line, end_line);
    }
    ranges
}

/// Merge hidden line intervals `(h_line + 1, end_line)` for all folded headings.
pub(crate) fn folded_hidden_ranges(
    ranges: &HashMap<usize, usize>,
    folded: &HashSet<usize>,
) -> Vec<(usize, usize)> {
    if folded.is_empty() {
        return Vec::new();
    }
    let mut ivs: Vec<(usize, usize)> = folded
        .iter()
        .filter_map(|&h| {
            let end = *ranges.get(&h)?;
            (end > h + 1).then_some((h + 1, end))
        })
        .collect();
    ivs.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ivs.len());
    for (lo, hi) in ivs {
        if let Some(last) = merged.last_mut()
            && lo <= last.1
        {
            last.1 = last.1.max(hi);
        } else {
            merged.push((lo, hi));
        }
    }
    merged
}

/// True if `line` falls inside any merged folded range `[lo, hi)`.
pub(crate) fn is_line_folded(hidden: &[(usize, usize)], line: usize) -> bool {
    hidden
        .binary_search_by(|&(lo, hi)| {
            if line < lo {
                std::cmp::Ordering::Greater
            } else if line >= hi {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// True when an unrevealed row contains rich inline atomic constructs
/// (inline math `$...$`, superscript `^sup^`, subscript `~sub~`,
/// emoji `:shortcode:`, or footnote reference `[^label]`) that benefit
/// from structured atomic rendering over plain single-baseline text runs.
pub(crate) fn has_rich_inline_runs(plan: &RowPlan) -> bool {
    !plan.revealed
        && plan.runs.iter().any(|r| {
            !r.marker
                && (r.style.math
                    || r.style.sup
                    || r.style.sub
                    || r.style.emoji
                    || r.style.footnote)
        })
}

/// Render an unrevealed non-caret prose/heading/list/quote row containing
/// inline math, true superscript/subscript, decoded emoji shortcodes, or
/// footnote superscript badges. Clicking any segment focuses the editor and
/// places the caret at that segment's source column, seamlessly transitioning
/// the row to `LiveLine` for granular inline editing.
#[allow(clippy::too_many_arguments)]
fn render_rich_inline_row(
    row: &PlannedRow,
    src_line: &str,
    font_size: f32,
    colors: &LiveColors,
    error_color: Hsla,
    footnote_numbers: &HashMap<String, usize>,
    window: &Window,
    cx: &mut Context<LiveMarkdownView>,
) -> gpui::AnyElement {
    let line = row.line;
    let vis = row.plan.visible.as_ref();
    let mut container = div()
        .id(("live-rich-inline", line))
        .w_full()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_baseline()
        .cursor_text()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                window.focus(&this.focus, cx);
                this.edit_no_scroll(cx, |m| m.move_to(line, usize::MAX, e.modifiers.shift));
                cx.notify();
                cx.stop_propagation();
            }),
        );

    let mut off = 0usize;
    for (ri, run) in row.plan.runs.iter().enumerate() {
        let end = (off + run.len).min(vis.len());
        let slice = &vis[off..end];
        let seg_src_byte = src_for_vis(&row.plan.segs, off);
        let seg_col = col_for_byte(src_line, seg_src_byte);
        off = end;
        if slice.is_empty() {
            continue;
        }
        let st = &run.style;
        let click_move = cx.listener(move |this, e: &MouseDownEvent, window, cx| {
            window.focus(&this.focus, cx);
            this.edit_no_scroll(cx, |m| m.move_to(line, seg_col, e.modifiers.shift));
            cx.notify();
            cx.stop_propagation();
        });

        let piece: gpui::AnyElement = if st.math {
            let boxed = math_layout::layout_math(
                slice,
                font_size,
                false,
                colors.text,
                error_color,
                window,
            );
            div()
                .id(("live-rich-math", line * 1024 + ri))
                .flex_shrink_0()
                .px(px(1.5))
                .child(MathElement::new(boxed))
                .on_mouse_down(MouseButton::Left, click_move)
                .into_any_element()
        } else if st.emoji {
            let glyph = emoji::find_shortcode(slice, 0)
                .map(|(_, g)| g)
                .or_else(|| emoji::lookup(slice.trim_matches(':')))
                .unwrap_or(slice);
            div()
                .id(("live-rich-emoji", line * 1024 + ri))
                .flex_shrink_0()
                .text_size(px(font_size))
                .child(glyph.to_string())
                .on_mouse_down(MouseButton::Left, click_move)
                .into_any_element()
        } else if st.footnote {
            let label = slice.to_string();
            let badge = footnote_numbers
                .get(&inline::norm_label(slice))
                .map(|n| format!("[{n}]"))
                .unwrap_or_else(|| format!("[{slice}]"));
            div()
                .id(("live-rich-fn", line * 1024 + ri))
                .flex_shrink_0()
                .px(px(3.5))
                .mx(px(1.))
                .mb(px((font_size * 0.34).max(3.0)))
                .rounded(px(3.))
                .bg(colors.accent.opacity(0.14))
                .text_size(px((font_size * 0.72).max(10.0)))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(colors.accent)
                .cursor_pointer()
                .child(badge)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                        window.focus(&this.focus, cx);
                        if e.modifiers.platform || e.modifiers.control {
                            this.jump_to_footnote_def(&label, cx);
                        } else {
                            this.edit_no_scroll(cx, |m| {
                                m.move_to(line, seg_col, e.modifiers.shift)
                            });
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }),
                )
                .into_any_element()
        } else if st.sup {
            div()
                .id(("live-rich-sup", line * 1024 + ri))
                .flex_shrink_0()
                .mb(px((font_size * 0.35).max(3.0)))
                .text_size(px((font_size * 0.72).max(10.0)))
                .text_color(colors.text)
                .child(slice.to_string())
                .on_mouse_down(MouseButton::Left, click_move)
                .into_any_element()
        } else if st.sub {
            div()
                .id(("live-rich-sub", line * 1024 + ri))
                .flex_shrink_0()
                .mt(px((font_size * 0.24).max(2.0)))
                .text_size(px((font_size * 0.72).max(10.0)))
                .text_color(colors.text)
                .child(slice.to_string())
                .on_mouse_down(MouseButton::Left, click_move)
                .into_any_element()
        } else {
            let mut span = div()
                .id(("live-rich-txt", line * 1024 + ri))
                .text_size(px(if st.small {
                    (font_size * 0.85).max(11.0)
                } else {
                    font_size
                }))
                .text_color(if st.link {
                    colors.accent
                } else if run.dim {
                    colors.dim
                } else {
                    colors.text
                });
            if st.bold {
                span = span.font_weight(gpui::FontWeight::BOLD);
            }
            if st.italic {
                span = span.italic();
            }
            if st.underline || st.link {
                span = span.underline();
            }
            if st.strike {
                span = span.line_through();
            }
            if st.code {
                span = span
                    .px(px(4.))
                    .mx(px(1.))
                    .rounded(px(4.))
                    .bg(colors.code_bg)
                    .text_color(colors.text);
            }
            if st.highlight {
                span = span.px(px(2.)).rounded(px(2.)).bg(colors.highlight_bg);
            }
            if let Some([r, g, b, a]) = st.fg {
                span = span.text_color(Hsla::from(gpui::Rgba {
                    r: r as f32 / 255.0,
                    g: g as f32 / 255.0,
                    b: b as f32 / 255.0,
                    a: a as f32 / 255.0,
                }));
            }
            if let Some([r, g, b, a]) = st.bg {
                span = span.bg(Hsla::from(gpui::Rgba {
                    r: r as f32 / 255.0,
                    g: g as f32 / 255.0,
                    b: b as f32 / 255.0,
                    a: a as f32 / 255.0,
                }));
            }
            span.child(slice.to_string())
                .on_mouse_down(MouseButton::Left, click_move)
                .into_any_element()
        };
        container = container.child(piece);
    }

    container.into_any_element()
}

/// LaTeX source runs for the math source card: commands (`\sum`, `\frac`, …)
/// use the accent color (blue in dark themes), `$` delimiters are dimmed.
fn latex_source_runs(text: &str, base: &gpui::TextStyle, colors: &LiveColors) -> Vec<TextRun> {
    let mut runs: Vec<TextRun> = Vec::new();
    let mut seg_start = 0usize;
    let mut seg_color: Option<Hsla> = None;
    let mut flush = |end: usize, color: Option<Hsla>, runs: &mut Vec<TextRun>| {
        if end > seg_start {
            let mut style = base.clone();
            if let Some(c) = color {
                style.color = c;
            }
            runs.push(style.to_run(end - seg_start));
        }
        seg_start = end;
    };
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let (at, ch) = chars[i];
        let mut color = None;
        let mut next = i + 1;
        if ch == '\\' {
            color = Some(colors.accent);
            while next < chars.len() && chars[next].1.is_ascii_alphabetic() {
                next += 1;
            }
        } else if ch == '$' {
            color = Some(colors.dim);
        }
        if color != seg_color {
            flush(at, seg_color, &mut runs);
            seg_color = color;
        }
        i = next;
    }
    let end = text.len();
    flush(end, seg_color, &mut runs);
    if runs.is_empty() && !text.is_empty() {
        runs.push(base.to_run(text.len()));
    }
    runs
}

/// HTML 内联序列按 `<br>` 拆成视觉行，每行保留该行内的 Text/Image 引用。
fn html_split_lines(inlines: &[HInline]) -> Vec<Vec<&HInline>> {
    let mut lines: Vec<Vec<&HInline>> = vec![Vec::new()];
    for inline in inlines {
        match inline {
            HInline::Break => lines.push(Vec::new()),
            other => {
                if let Some(last) = lines.last_mut() {
                    last.push(other);
                }
            }
        }
    }
    lines
}

fn html_rgba_hsla(c: [u8; 4]) -> Hsla {
    Hsla::from(gpui::Rgba {
        r: c[0] as f32 / 255.0,
        g: c[1] as f32 / 255.0,
        b: c[2] as f32 / 255.0,
        a: c[3] as f32 / 255.0,
    })
}

/// HTML 文本片段编码结果：可见字符串、`TextRun`s 与可点击链接区间。
type HtmlTextRuns = (String, Vec<TextRun>, Vec<(std::ops::Range<usize>, String)>);

/// 把一行里的 Text 片段编成可见字符串 + `TextRun`s + 可点击链接区间。
fn html_text_runs(
    items: &[&HInline],
    base: &gpui::TextStyle,
    style: &MarkdownStyle,
    colors: &LiveColors,
) -> HtmlTextRuns {
    let mut text = String::new();
    let mut runs = Vec::new();
    let mut links: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    for item in items {
        let HInline::Text {
            text: t,
            style: hs,
            link,
        } = item
        else {
            continue;
        };
        if t.is_empty() {
            continue;
        }
        let mut ts = base.clone();
        if hs.strong {
            ts.font_weight = gpui::FontWeight::BOLD;
        }
        if hs.emphasis {
            ts.font_style = gpui::FontStyle::Italic;
        }
        if hs.code {
            if let Some(family) = &style.inline_code.font_family {
                ts.font_family = family.clone();
            }
            if let Some(fallbacks) = &style.inline_code.font_fallbacks {
                ts.font_fallbacks = Some(fallbacks.clone());
            }
            if let Some(bg) = style.inline_code.background_color {
                ts.background_color = Some(bg);
            }
        }
        if hs.mark {
            ts.background_color = Some(colors.highlight_bg);
        }
        if hs.sup || hs.sub {
            ts.color = colors.accent;
        }
        if let Some(c) = hs.fg {
            ts.color = html_rgba_hsla(c);
        }
        if let Some(c) = hs.bg {
            ts.background_color = Some(html_rgba_hsla(c));
        }
        if link.is_some() {
            if hs.fg.is_none() {
                ts.color = colors.accent;
            }
            ts.underline = Some(gpui::UnderlineStyle {
                thickness: px(1.),
                color: Some(ts.color),
                wavy: false,
            });
        } else if hs.underline {
            ts.underline = Some(gpui::UnderlineStyle {
                thickness: px(1.),
                color: Some(ts.color),
                wavy: false,
            });
        }
        if hs.strike {
            ts.strikethrough = Some(gpui::StrikethroughStyle {
                thickness: px(1.),
                color: Some(ts.color),
            });
        }
        let start = text.len();
        text.push_str(t);
        let end = text.len();
        runs.push(ts.to_run(t.len()));
        if let Some(href) = link {
            links.push((start..end, href.clone()));
        }
    }
    (text, runs, links)
}

/// Fingerprint of the style inputs baked into highlighted runs: a change
/// (theme/appearance switch, font size change) must invalidate the
/// `HighlightCache`, which otherwise returns stale-colored runs.
fn style_fingerprint(style: &MarkdownStyle, is_dark: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    is_dark.hash(&mut h);
    let b = &style.base_text_style;
    b.color.h.to_bits().hash(&mut h);
    b.color.s.to_bits().hash(&mut h);
    b.color.l.to_bits().hash(&mut h);
    b.color.a.to_bits().hash(&mut h);
    b.font_family.hash(&mut h);
    b.font_weight.0.to_bits().hash(&mut h);
    b.font_style.hash(&mut h);
    f32::from(b.font_size.to_pixels(px(16.)))
        .to_bits()
        .hash(&mut h);
    f32::from(style.paragraph_line_height_px)
        .to_bits()
        .hash(&mut h);
    // The code-block mono style feeds `row_base_style` for code runs.
    style.inline_code.font_family.hash(&mut h);
    if let Some(fs) = &style.inline_code.font_size {
        f32::from(fs.to_pixels(px(16.))).to_bits().hash(&mut h);
    }
    h.finish()
}

/// Callout accent per kind (same mapping as the read-only preview).
fn callout_accent(kind: CalloutKind, theme: &crate::theme::AppTheme) -> Hsla {
    let ui = &theme.ui;
    match kind {
        CalloutKind::Note => ui.accent,
        CalloutKind::Tip => ui.success,
        CalloutKind::Important => gpui::rgb(0x8250DF).into(),
        CalloutKind::Warning => ui.warning,
        CalloutKind::Caution => ui.error,
    }
}

/// Whether a source line *could* be a CommonMark reference definition.
///
/// This is a conservative pre-filter for the incremental refdef cache: false
/// positives only cause an unnecessary full scan, while a false negative would
/// leave stale link targets. Matches `collect_refdefs`'s shape (≤3 leading
/// spaces, `[label]:`, not a footnote).
fn line_may_be_refdef(line: &str) -> bool {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return false;
    }
    let rest = &line[indent..];
    rest.starts_with('[') && !rest.starts_with("[^")
}

/// Plain (rendered) text of one line's inline markdown, used for heading
/// slugs when the heading's source line is revealed.
fn plain_inline_text(text: &str) -> String {
    let parsed = inline::parse(text);
    let mut out = String::new();
    for span in &parsed.spans {
        if !span.marker {
            out.push_str(&text[span.range.clone()]);
        }
    }
    html::decode_entities(&out)
}

/// First-reference-order footnote numbers: only labels with a matching
/// definition are numbered, in order of first reference; unreferenced
/// definitions follow in document order. Keys are normalized labels
/// (`inline::norm_label`).
fn footnote_number_map(
    rows: &[Rc<PlannedRow>],
    buffer: &crate::editor::markdown_live::buffer::LiveBuffer,
) -> HashMap<String, usize> {
    let mut defined: Vec<String> = Vec::new();
    let mut is_defined = HashSet::new();
    for row in rows {
        let Block::FootnoteDef {
            label_start,
            label_end,
            ..
        } = &row.block
        else {
            continue;
        };
        let Some(src) = buffer.line(row.line) else {
            continue;
        };
        let key = inline::norm_label(src.get(*label_start..*label_end).unwrap_or(""));
        if is_defined.insert(key.clone()) {
            defined.push(key);
        }
    }
    let mut map = HashMap::new();
    let mut next = 1usize;
    for row in rows {
        for (_, label) in &row.plan.footnotes {
            let key = inline::norm_label(label);
            if is_defined.contains(&key)
                && let std::collections::hash_map::Entry::Vacant(slot) = map.entry(key)
            {
                slot.insert(next);
                next += 1;
            }
        }
    }
    for key in defined {
        if let std::collections::hash_map::Entry::Vacant(slot) = map.entry(key) {
            slot.insert(next);
            next += 1;
        }
    }
    map
}

/// Outline entries `(source line, level, title)` in document order.
fn outline_entries(rows: &[Rc<PlannedRow>]) -> Vec<(usize, u8, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < rows.len() {
        match &rows[i].block {
            Block::Heading { level, .. } => {
                out.push((rows[i].line, *level, outline_title(&rows[i].plan.visible)));
                i += 1;
            }
            Block::Html => {
                let start = i;
                let mut src = String::new();
                while i < rows.len() && matches!(rows[i].block, Block::Html) {
                    if i > start {
                        src.push('\n');
                    }
                    src.push_str(&rows[i].plan.visible);
                    i += 1;
                }
                let doc = html::parse(&src);
                for (off, level, text) in doc.headings {
                    let idx = (start + off).min(i - 1);
                    out.push((rows[idx].line, level, outline_title(&text)));
                }
            }
            _ => i += 1,
        }
    }
    out
}

/// `[TOC]` 单独成段（大小写不敏感，允许首尾空白）。
fn is_toc_line(src: &str) -> bool {
    src.trim().eq_ignore_ascii_case("[toc]")
}

/// YAML 单行 `key: value`：第一个后跟空白/行尾的冒号分隔；没有则返回 None
/// （数组项 / 缩进续行由调用方按原样值行展示）。
fn front_matter_kv(line: &str) -> Option<(&str, &str)> {
    for (i, ch) in line.char_indices() {
        if ch == ':' {
            let rest = &line[i + 1..];
            if rest.is_empty() || rest.chars().next().is_some_and(|c| c.is_whitespace()) {
                return Some((line[..i].trim(), rest.trim()));
            }
        }
    }
    None
}

/// 标题自动编号：按大纲层级计算 `1` / `1.1` / `1.1.1`。
fn heading_number_map(entries: &[(usize, u8, String)]) -> HashMap<usize, String> {
    let mut counters = [0u32; 6];
    let mut map = HashMap::new();
    for (line, level, _) in entries {
        let lvl = (*level).clamp(1, 6) as usize;
        counters[lvl - 1] += 1;
        for c in &mut counters[lvl..] {
            *c = 0;
        }
        let num = counters[..lvl]
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(".");
        map.insert(*line, num);
    }
    map
}

/// Outline display title: single line, max 42 chars.
fn outline_title(visible: &str) -> String {
    let one = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.is_empty() {
        return "(空标题)".to_string();
    }
    if one.chars().count() > 42 {
        format!("{}…", one.chars().take(42).collect::<String>())
    } else {
        one
    }
}

/// mermaid 图卡片的缩放动作（`+` / `-` / 百分比还原按钮）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MermaidZoom {
    In,
    Out,
    Reset,
}

/// 图片右键菜单「图片大小」：比例预设 + 原始尺寸（移除 written width）。
fn image_resize_menu(
    menu: PopupMenu,
    ent: Entity<LiveMarkdownView>,
    target: ImageResizeTarget,
) -> PopupMenu {
    let mut menu = menu;
    for (label, percent) in [
        ("25%", 25u32),
        ("50%", 50),
        ("75%", 75),
        ("100%", 100),
        ("原始尺寸", 0),
    ] {
        let ent = ent.clone();
        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
            ent.update(cx, |v, cx| v.resize_image_to_percent(target, percent, cx));
        }));
    }
    menu
}

/// 正文区域右键菜单（Typora 风格：剪贴板 / 复制为纯文本或 HTML / 格式 / 插入块 / 导出）。
fn body_context_menu(
    menu: PopupMenu,
    ent: Entity<LiveMarkdownView>,
    read_only: bool,
    has_selection: bool,
) -> PopupMenu {
    let mod_sym = if cfg!(target_os = "macos") { "⌘" } else { "Ctrl+" };
    let ent_cut = ent.clone();
    let ent_copy = ent.clone();
    let ent_paste = ent.clone();
    let ent_plain = ent.clone();
    let ent_html = ent.clone();
    let ent_bold = ent.clone();
    let ent_italic = ent.clone();
    let ent_strike = ent.clone();
    let ent_code = ent.clone();
    let ent_hl = ent.clone();
    let ent_link = ent.clone();
    let ent_table = ent.clone();
    let ent_fence = ent.clone();
    let ent_math = ent.clone();
    let ent_callout = ent.clone();
    let ent_hr = ent.clone();
    let ent_exp_html = ent.clone();
    let ent_exp_pdf = ent;

    menu.item(
        PopupMenuItem::new("剪切")
            .shortcut(format!("{mod_sym}X"))
            .disabled(read_only || !has_selection)
            .on_click(move |_, _, cx| {
                ent_cut.update(cx, |v, cx| {
                    v.cut_selection_to_clipboard(cx);
                });
            }),
    )
    .item(
        PopupMenuItem::new("复制")
            .shortcut(format!("{mod_sym}C"))
            .on_click(move |_, _, cx| {
                ent_copy.update(cx, |v, cx| v.copy_selection_or_table_row(cx));
            }),
    )
    .item(
        PopupMenuItem::new("粘贴")
            .shortcut(format!("{mod_sym}V"))
            .disabled(read_only)
            .on_click(move |_, _, cx| {
                ent_paste.update(cx, |v, cx| v.paste_from_clipboard(cx));
            }),
    )
    .separator()
    .item(PopupMenuItem::new("复制为纯文本").on_click(move |_, _, cx| {
        ent_plain.update(cx, |v, cx| v.copy_as_plain_text(cx));
    }))
    .item(PopupMenuItem::new("复制为 HTML").on_click(move |_, _, cx| {
        ent_html.update(cx, |v, cx| v.copy_as_html(cx));
    }))
    .separator()
    .label("格式")
    .item(
        PopupMenuItem::new("加粗")
            .shortcut(format!("{mod_sym}B"))
            .disabled(read_only)
            .on_click(move |_, _, cx| {
                ent_bold.update(cx, |v, cx| v.apply_format_mark("**", cx));
            }),
    )
    .item(
        PopupMenuItem::new("斜体")
            .shortcut(format!("{mod_sym}I"))
            .disabled(read_only)
            .on_click(move |_, _, cx| {
                ent_italic.update(cx, |v, cx| v.apply_format_mark("*", cx));
            }),
    )
    .item(
        PopupMenuItem::new("删除线")
            .disabled(read_only)
            .on_click(move |_, _, cx| {
                ent_strike.update(cx, |v, cx| v.apply_format_mark("~~", cx));
            }),
    )
    .item(
        PopupMenuItem::new("行内代码")
            .shortcut(format!("{mod_sym}E"))
            .disabled(read_only)
            .on_click(move |_, _, cx| {
                ent_code.update(cx, |v, cx| v.apply_format_mark("`", cx));
            }),
    )
    .item(
        PopupMenuItem::new("高亮")
            .disabled(read_only)
            .on_click(move |_, _, cx| {
                ent_hl.update(cx, |v, cx| v.apply_format_mark("==", cx));
            }),
    )
    .item(
        PopupMenuItem::new("插入链接")
            .shortcut(format!("{mod_sym}K"))
            .disabled(read_only)
            .on_click(move |_, _, cx| {
                ent_link.update(cx, |v, cx| v.apply_format_link(cx));
            }),
    )
    .separator()
    .label("插入")
    .item(
        PopupMenuItem::new("表格")
            .disabled(read_only)
            .on_click(move |_, _, cx| {
                ent_table.update(cx, |v, cx| {
                    v.insert_block_snippet("| 列 1 | 列 2 |\n| --- | --- |\n|  |  |\n", cx);
                });
            }),
    )
    .item(
        PopupMenuItem::new("代码块")
            .disabled(read_only)
            .on_click(move |_, _, cx| {
                ent_fence.update(cx, |v, cx| v.insert_block_snippet("```\n\n```\n", cx));
            }),
    )
    .item(
        PopupMenuItem::new("数学公式块")
            .disabled(read_only)
            .on_click(move |_, _, cx| {
                ent_math.update(cx, |v, cx| v.insert_block_snippet("$$\n\n$$\n", cx));
            }),
    )
    .item(
        PopupMenuItem::new("提示块 (Callout)")
            .disabled(read_only)
            .on_click(move |_, _, cx| {
                ent_callout.update(cx, |v, cx| {
                    v.insert_block_snippet("> [!NOTE]\n> ", cx);
                });
            }),
    )
    .item(
        PopupMenuItem::new("分割线")
            .disabled(read_only)
            .on_click(move |_, _, cx| {
                ent_hr.update(cx, |v, cx| v.insert_block_snippet("---\n", cx));
            }),
    )
    .separator()
    .label("导出")
    .item(PopupMenuItem::new("导出为 HTML...").on_click(move |_, _, cx| {
        ent_exp_html.update(cx, |v, cx| v.export_html(cx));
    }))
    .item(PopupMenuItem::new("导出为 PDF...").on_click(move |_, _, cx| {
        ent_exp_pdf.update(cx, |v, cx| v.export_pdf(cx));
    }))
}

/// Winc table context-menu entries, using the same operation names as the
/// floating table toolbar.
fn table_menu_body(menu: PopupMenu, ent: Entity<LiveMarkdownView>) -> PopupMenu {
    let mk = move |label: &'static str, op: &'static str| {
        let ent = ent.clone();
        PopupMenuItem::new(label).on_click(move |_, _, cx| {
            ent.update(cx, |v, cx| v.run_table_tool(op, cx));
        })
    };
    menu.item(mk("在上方插入行", "row-above"))
        .item(mk("在下方插入行", "row"))
        .item(mk("在左侧插入列", "column-left"))
        .item(mk("在右侧插入列", "column"))
        .separator()
        .item(mk("上移行", "move-row-up"))
        .item(mk("下移行", "move-row-down"))
        .item(mk("左移列", "move-col-left"))
        .item(mk("右移列", "move-col-right"))
        .separator()
        .item(mk("左对齐", "left"))
        .item(mk("居中", "center"))
        .item(mk("右对齐", "right"))
        .item(mk("格式化表格", "prettify"))
        .separator()
        .item(mk("删除行", "delete-row"))
        .item(mk("删除列", "delete-column"))
        .item(mk("删除表格", "delete"))
}

/// 语言徽章下拉菜单条目：常用代码围栏语言（「纯文本」清空语言）。
fn code_lang_menu_body(
    menu: PopupMenu,
    ent: Entity<LiveMarkdownView>,
    block_id: usize,
    current: Option<String>,
) -> PopupMenu {
    const LANGS: &[(&str, &str)] = &[
        ("Rust", "rust"),
        ("Python", "python"),
        ("JavaScript", "javascript"),
        ("TypeScript", "typescript"),
        ("Go", "go"),
        ("C", "c"),
        ("C++", "cpp"),
        ("Java", "java"),
        ("Kotlin", "kotlin"),
        ("Swift", "swift"),
        ("Ruby", "ruby"),
        ("Bash", "bash"),
        ("JSON", "json"),
        ("YAML", "yaml"),
        ("TOML", "toml"),
        ("HTML", "html"),
        ("CSS", "css"),
        ("SQL", "sql"),
        ("Markdown", "markdown"),
        ("Mermaid", "mermaid"),
        ("纯文本", ""),
    ];
    let cur = current.unwrap_or_default().to_ascii_lowercase();
    let mut menu = menu;
    for (label, lang) in LANGS {
        let ent = ent.clone();
        let checked = cur == *lang;
        let lang = *lang;
        menu = menu.item(
            PopupMenuItem::new(*label)
                .checked(checked)
                .on_click(move |_, _, cx| {
                    ent.update(cx, |v, cx| v.set_code_block_language(block_id, lang, cx));
                }),
        );
    }
    menu
}

/// 表格块内所有数据格都为空吗（分隔行不计）——spec #12 的「空表退格删表」判定。
fn table_block_all_empty(lines: &[Line], block: (usize, usize)) -> bool {
    use crate::editor::markdown_live::table_ops as t;
    for i in block.0..=block.1 {
        let Some(line) = lines.get(i) else {
            continue;
        };
        if t::is_delimiter_row(line) {
            continue; // 分隔行不是内容
        }
        if split_table_row(line).iter().any(|c| !c.trim().is_empty()) {
            return false;
        }
    }
    true
}

/// 整行是否**只由图片组成**（一张或多张，可被空白分隔）。
///
/// 这是 README 徽章那种写法的判据：`![a](x.svg) ![b](y.svg)` 一行两张。
/// 返回全部 `(alt, url)`；只要行里还有别的文字就返回 `None`——那种行交给
/// 文本渲染。
///
/// 已知限制：与文字混排的行内图片（`see ![a](a.png) here`）仍按链接的样子
/// 显示 alt 文本，不做内联图片替换。`LiveLine` 是单一 `StyledText`，插入图片
/// 会打乱光标↔字节偏移映射；要做需要把整行拆成「文本段 + 图片段」的布局，
/// 属于独立改动。
fn parse_image_line_multi(line: &str) -> Option<Vec<(String, String)>> {
    let (body, _) = image_body_span(line)?;
    let mut rest = body.trim();
    if rest.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    while let Some(tail) = rest.strip_prefix("![") {
        let close = tail.find("](")?;
        let alt = tail[..close].to_string();
        let after = &tail[close + 2..];
        let end = after.find(')')?;
        let spec = after[..end].trim();
        // `![](<a b.png>)`：尖括号里可以有空格；`![](a.png "title")`：忽略标题。
        let url = match spec.strip_prefix('<') {
            Some(angle) => angle.split('>').next().unwrap_or(angle).to_string(),
            None => spec.split_whitespace().next().unwrap_or("").to_string(),
        };
        if url.is_empty() {
            return None;
        }
        out.push((alt, url));
        rest = after[end + 1..].trim_start();
    }
    // 剩下的必须为空：还有文字就不是「纯图片行」。
    if rest.is_empty() && !out.is_empty() {
        Some(out)
    } else {
        None
    }
}

/// 行的内容区（剥掉块前缀）及其在源行里的字节偏移。
///
/// 前缀指的是列表符号（`- ` / `* ` / `+ ` / `1. `）、任务框（`- [x] `）、
/// 引用箭头（`> `，可嵌套）与 ATX 标题井号（`## `）。
///
/// 这些前缀在渲染态由**容器**负责画（竖线、圆点、标题字号），正文只负责
/// 内容。图片卡片要贴在正文该在的位置，所以偏移必须一起返回——卡片插进
/// 列表项时仍要缩进到项目符号右侧，而不是顶到行首。
fn image_body_span(line: &str) -> Option<(&str, usize)> {
    let mut at = 0usize;
    loop {
        let rest = &line[at..];
        // 引用箭头（连同它后面那一个空格）
        let after_ws = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        let rest = &rest[after_ws..];
        at += after_ws;
        if rest.starts_with('>') {
            at += 1;
            // `>` 后允许一个空格
            if line[at..].starts_with(' ') {
                at += 1;
            }
            continue;
        }
        // 列表符号：`-` / `*` / `+` 或 `1.` / `1)`
        let trimmed = rest;
        let mut consumed;
        match trimmed.as_bytes().first() {
            Some(b'-' | b'*' | b'+') => {
                consumed = 1;
                // 列表符号后必须是空白，否则 `-foo` 不是列表
                if !trimmed[1..].starts_with([' ', '\t']) {
                    return Some((&line[at..], at));
                }
                consumed += 1;
                // 任务框 `[x]` / `[ ]`
                let after_marker = &trimmed[consumed..];
                if after_marker.starts_with('[')
                    && let Some(close) = after_marker.find(']')
                    && close <= 2
                {
                    consumed += close + 1;
                    if trimmed[consumed..].starts_with(' ') {
                        consumed += 1;
                    }
                }
            }
            Some(b'0'..=b'9') => {
                let digits = trimmed
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(trimmed.len());
                if digits == 0 || digits > 9 {
                    return Some((&line[at..], at));
                }
                consumed = digits;
                match trimmed.as_bytes().get(consumed) {
                    Some(b'.' | b')') => {
                        consumed += 1;
                        if trimmed[consumed..].starts_with([' ', '\t']) {
                            consumed += 1;
                        } else {
                            return Some((&line[at..], at));
                        }
                    }
                    _ => return Some((&line[at..], at)),
                }
            }
            _ => {
                // ATX 标题：1~6 个 `#` 后接空白
                let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
                if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with([' ', '\t']) {
                    consumed = hashes;
                    while trimmed[consumed..].starts_with([' ', '\t']) {
                        consumed += 1;
                    }
                } else {
                    return Some((&line[at..], at));
                }
            }
        }
        at += consumed;
        // 剥完一层前缀再看下一层（`> - ![](a.png)` 这种嵌套）
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CellAlign {
    Left,
    Center,
    Right,
    None,
}

fn align_of(cell: &str) -> CellAlign {
    let c = cell.trim();
    let l = c.starts_with(':');
    let r = c.ends_with(':');
    match (l, r) {
        (true, true) => CellAlign::Center,
        (true, false) => CellAlign::Left,
        (false, true) => CellAlign::Right,
        _ => CellAlign::None,
    }
}

/// One table cell's fully prepared render data (built before column widths
/// are known, then consumed into `LiveLine` cells).
struct TableCellBuild {
    col: usize,
    plan: RowPlan,
    runs: Vec<TextRun>,
    content: std::ops::Range<usize>,
    align: CellAlign,
    active: bool,
    caret_vis: Option<usize>,
    caret_block_width: Pixels,
    caret_block_text: Option<ShapedLine>,
}

/// Measure a table cell's single-line natural width and widest single glyph
/// advance (excluding whitespace), using the same styled runs the editor will
/// paint. Mirrors Winc `Cx::measure_raw`: `(longest_line, widest_atom)`.
fn measure_table_cell(
    text: &str,
    runs: &[TextRun],
    font_size: Pixels,
    window: &gpui::Window,
) -> (f32, f32) {
    if text.is_empty() {
        return (0.0, 0.0);
    }
    let shaped = window.text_system().shape_line(
        SharedString::from(text.to_string()),
        font_size,
        runs,
        None,
    );
    let line_width = f32::from(shaped.width());
    let mut positions: Vec<(f32, usize)> = Vec::new();
    for run in shaped.runs.iter() {
        for glyph in run.glyphs.iter() {
            positions.push((f32::from(glyph.position.x), glyph.index));
        }
    }
    if positions.is_empty() {
        return (line_width, 0.0);
    }
    positions.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut widest: f32 = 0.0;
    for i in 0..positions.len() {
        let (x, index) = positions[i];
        let next_x = positions
            .get(i + 1)
            .map(|(x, _)| *x)
            .unwrap_or(line_width)
            .max(x);
        let advance = next_x - x;
        if advance <= widest {
            continue;
        }
        let is_space = text
            .get(index..)
            .and_then(|s| s.chars().next())
            .is_none_or(|c| c.is_whitespace());
        if !is_space {
            widest = advance;
        }
    }
    (line_width, widest)
}

/// Winc-style edge fade for a horizontally scrollable table: a soft gradient
/// from `bg` at the clipped edge to transparent inward over [`TABLE_FADE`].
///
/// The overlay covers only the outermost 24px strip; at the clipped edge it
/// must be fully `bg`, fading to transparent toward the table interior.
fn table_fade_overlay(left: bool, strength: f32, bg: Hsla) -> gpui::AnyElement {
    // 90° runs left → right (CSS convention: 0° top, 90° right).
    let clear = bg.opacity(0.0);
    let edge = bg.opacity(strength);
    let fade = if left {
        // Left edge: opaque `bg` at x=0, transparent inward (to the right).
        gpui::linear_gradient(
            90.0,
            gpui::linear_color_stop(edge, 0.0),
            gpui::linear_color_stop(clear, 1.0),
        )
    } else {
        // Right edge: transparent inward (left), opaque `bg` at the clip edge.
        gpui::linear_gradient(
            90.0,
            gpui::linear_color_stop(clear, 0.0),
            gpui::linear_color_stop(edge, 1.0),
        )
    };
    div()
        .absolute()
        .top_0()
        .bottom_0()
        .w(px(TABLE_FADE))
        .bg(fade)
        .when(left, |this| this.left_0())
        .when(!left, |this| this.right_0())
        .into_any_element()
}

/// Winc's compact table toolbar, drawn above the active table (or pinned over
/// its top edge when there is no room above): column alignment (toggled by
/// clicking the active one), insert row, insert column, delete row, delete
/// column, delete table.
fn table_toolbar(
    ent: Entity<LiveMarkdownView>,
    start_line: usize,
    align: CellAlign,
    inside: bool,
    left: Pixels,
    colors: &LiveColors,
    ui: crate::theme::UiTheme,
) -> gpui::AnyElement {
    let _ = colors;
    let align_btn =
        |name: &'static str, op: &'static str, want: CellAlign, ent: Entity<LiveMarkdownView>| {
            let on = align == want;
            let click_op = if on { "none" } else { op };
            let color = if on { ui.accent } else { ui.text_muted };
            let mut icon = div()
                .w(px(12.0))
                .flex()
                .flex_col()
                .gap(px(1.5))
                .when(want == CellAlign::Center, |this| this.items_center())
                .when(want == CellAlign::Right, |this| this.items_end())
                .when(
                    want != CellAlign::Center && want != CellAlign::Right,
                    |this| this.items_start(),
                );
            for (k, len) in [12.0f32, 8.0, 12.0, 8.0].into_iter().enumerate() {
                let _ = k;
                icon = icon.child(div().w(px(len)).h(px(1.5)).bg(color));
            }
            div()
                .id(SharedString::from(format!(
                    "live-table-tb-align-{start_line}-{name}"
                )))
                .debug_selector(move || format!("live-table-toolbar-align-{name}"))
                .w(px(20.0))
                .h(px(20.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.0))
                .cursor_pointer()
                .when(on, |this| this.bg(ui.accent.opacity(0.18)))
                .hover(|s| s.bg(ui.text.opacity(0.08)))
                .child(icon)
                .on_click(move |_: &ClickEvent, _, cx: &mut gpui::App| {
                    ent.update(cx, |v, cx| v.run_table_tool(click_op, cx));
                })
        };
    let text_btn = |probe: &'static str,
                    label: &'static str,
                    op: &'static str,
                    ent: Entity<LiveMarkdownView>| {
        div()
            .id(SharedString::from(format!(
                "live-table-tb-{probe}-{start_line}"
            )))
            .debug_selector(move || format!("live-table-toolbar-{probe}"))
            .h(px(20.0))
            .px(px(8.0))
            .flex()
            .items_center()
            .rounded(px(4.0))
            .cursor_pointer()
            .text_size(px(12.0))
            .line_height(px(16.0))
            .text_color(ui.text_muted)
            .hover(|s| s.bg(ui.text.opacity(0.08)).text_color(ui.text))
            .child(label)
            .on_click(move |_: &ClickEvent, _, cx: &mut gpui::App| {
                ent.update(cx, |v, cx| v.run_table_tool(op, cx));
            })
    };
    let sep = || div().w(px(1.0)).h(px(12.0)).mx(px(4.0)).bg(ui.border);
    div()
        .id(("live-table-toolbar", start_line))
        .debug_selector(|| "live-table-toolbar".into())
        .absolute()
        .top(if inside { px(2.0) } else { px(-32.0) })
        .left(left)
        .h(px(26.0))
        .px(px(3.0))
        .flex()
        .items_center()
        .rounded(px(6.0))
        .bg(ui.menu_background)
        .shadow(vec![gpui::BoxShadow {
            color: ui.shadow,
            offset: gpui::point(px(0.0), px(6.0)),
            blur_radius: px(8.0),
            spread_radius: px(2.0),
            inset: false,
        }])
        .on_mouse_down(MouseButton::Left, |_, _, cx: &mut gpui::App| {
            cx.stop_propagation()
        })
        .child(align_btn("left", "left", CellAlign::Left, ent.clone()))
        .child(align_btn(
            "center",
            "center",
            CellAlign::Center,
            ent.clone(),
        ))
        .child(align_btn("right", "right", CellAlign::Right, ent.clone()))
        .child(sep())
        .child(text_btn("row", "插入行", "row", ent.clone()))
        .child(text_btn("column", "插入列", "column", ent.clone()))
        .child(sep())
        .child(text_btn("delete-row", "删除行", "delete-row", ent.clone()))
        .child(text_btn(
            "delete-column",
            "删除列",
            "delete-column",
            ent.clone(),
        ))
        .child(sep())
        .child(text_btn("delete", "删除表格", "delete", ent))
        .into_any_element()
}

impl SearchTarget for LiveMarkdownView {
    fn search_text(&self) -> Rope {
        Rope::from(self.buffer.text())
    }

    fn search_prefill(&self) -> Rope {
        let first: String = self
            .selected_source_text()
            .as_deref()
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(200)
            .collect();
        Rope::from(first)
    }

    fn search_caret(&self) -> usize {
        self.search_caret_offset()
    }

    fn anchor_offset(&self) -> Option<usize> {
        Some(self.search_caret_offset())
    }

    fn reveal_match(
        &mut self,
        range: std::ops::Range<usize>,
        _w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 防抖可能让面板的匹配落后于当前文本：跳转前先对齐。
        self.sync_search_now(cx);
        let lines = self.buffer.lines().to_vec();
        let s = pos_of_offset(&lines, range.start);
        let e = pos_of_offset(&lines, range.end);
        self.unfold_containing_line(s.line);
        self.edit(cx, |m| {
            m.move_to(s.line, s.col, false);
            m.move_to(e.line, e.col, true);
        });
        // 搜索跳转可能落进图模式块（隐藏源码区）：夹到块外。
        self.clamp_cursor_out_of_image_blocks(cx);
    }

    fn replace_match(
        &mut self,
        range: std::ops::Range<usize>,
        text: &str,
        _w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        // 替换前对齐匹配，避免按过期的偏移改写文本。
        self.sync_search_now(cx);
        let lines = self.buffer.lines().to_vec();
        let s = pos_of_offset(&lines, range.start);
        let e = pos_of_offset(&lines, range.end);
        self.edit(cx, |m| m.replace_range(s, e, text));
        // 替换后的落点可能在图模式块内：夹到块外再发射变更。
        self.clamp_cursor_out_of_image_blocks(cx);
        self.after_edit(cx);
    }

    fn replace_all_matches(
        &mut self,
        pairs: &[(std::ops::Range<usize>, String)],
        _w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        // 全量替换前对齐匹配（同 `replace_match`）。
        self.sync_search_now(cx);
        let lines = self.buffer.lines().to_vec();
        let ranges: Vec<(Pos, Pos, String)> = pairs
            .iter()
            .map(|(r, t)| {
                (
                    pos_of_offset(&lines, r.start),
                    pos_of_offset(&lines, r.end),
                    t.clone(),
                )
            })
            .collect();
        if ranges.is_empty() {
            return;
        }
        self.edit(cx, |m| m.replace_ranges_each(&ranges));
        self.after_edit(cx);
    }

    fn scroll_to_offset(
        &mut self,
        _offset: usize,
        _direction: Option<crate::components::input::movement::MoveDirection>,
        _cx: &mut Context<Self>,
    ) {
        // `edit` 已置 `scroll_to_cursor`（光标落在替换处），与旧自实现行为一致。
    }

    fn search_replaceable(&self) -> bool {
        !self.read_only
    }

    fn target_focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// `LiveMarkdownView` 的 [`VimHost`] 适配器：共享引擎只通过这里访问
/// live markdown 的模型（行列 `Pos`）、文本镜像（`Rope` 字节偏移）、
/// `EditorModel` 快照撤销与视图滚动状态。按键逻辑全部在
/// `crate::editor::vim::engine::VimActions`，本文件不再写任何 vim 命令实现。
impl<'a> VimHost<Context<'a, LiveMarkdownView>> for LiveMarkdownView {
    fn vim_state(&self) -> Option<&crate::editor::vim::VimState> {
        self.vim.as_ref()
    }

    fn vim_state_mut(&mut self) -> Option<&mut crate::editor::vim::VimState> {
        self.vim.as_mut()
    }

    fn vim_insert_buffer_mut(&mut self) -> &mut String {
        &mut self.vim_insert_buffer
    }

    fn vim_set_insert_start(&mut self, start: Option<usize>) {
        self.vim_insert_start = start;
    }

    fn vim_text(&self) -> &Rope {
        &self.vim_text_cache
    }

    fn vim_cursor_byte(&self) -> usize {
        self.buffer.offset_of_pos(self.buffer.cursor())
    }

    fn vim_selection(&self) -> std::ops::Range<usize> {
        let cursor = self.vim_cursor_byte();
        match self.buffer.selection() {
            Some((s, e)) => self.buffer.offset_of_pos(s)..self.buffer.offset_of_pos(e),
            None => cursor..cursor,
        }
    }

    fn vim_selection_reversed(&self) -> bool {
        self.buffer
            .selection()
            .is_some_and(|(start, _)| self.buffer.cursor() == start)
    }

    fn vim_set_selection(
        &mut self,
        range: std::ops::Range<usize>,
        reversed: bool,
        cx: &mut Context<LiveMarkdownView>,
    ) {
        let len = self.vim_text_cache.len();
        let start = self
            .vim_text_cache
            .clip_offset(range.start.min(len), sum_tree::Bias::Left);
        let end = self
            .vim_text_cache
            .clip_offset(range.end.min(len), sum_tree::Bias::Left);
        let start = self.buffer.pos_of_offset(start);
        let end = self.buffer.pos_of_offset(end);
        if start == end {
            self.edit(cx, |m| m.move_to(start.line, start.col, false));
        } else if reversed {
            self.edit(cx, |m| {
                m.move_to(end.line, end.col, false);
                m.move_to(start.line, start.col, true);
            });
        } else {
            self.edit(cx, |m| {
                m.move_to(start.line, start.col, false);
                m.move_to(end.line, end.col, true);
            });
        }
    }

    fn vim_move_to(
        &mut self,
        offset: usize,
        bias: Option<sum_tree::Bias>,
        cx: &mut Context<LiveMarkdownView>,
    ) {
        let len = self.vim_text_cache.len();
        let offset = self
            .vim_text_cache
            .clip_offset(offset.min(len), bias.unwrap_or(sum_tree::Bias::Left));
        let pos = self.buffer.pos_of_offset(offset);
        self.edit(cx, |m| m.move_to(pos.line, pos.col, false));
    }

    fn vim_move_vertical(
        &mut self,
        delta: isize,
        _window: &mut Window,
        cx: &mut Context<LiveMarkdownView>,
    ) {
        if delta == 0 {
            return;
        }
        let steps = delta.unsigned_abs();
        self.edit(cx, |m| {
            for _ in 0..steps {
                if delta > 0 {
                    m.move_down(false);
                } else {
                    m.move_up(false);
                }
            }
            m.clamp_cursor_to_last_char();
        });
    }

    fn vim_host_page_down(&mut self, window: &mut Window, cx: &mut Context<LiveMarkdownView>) {
        let rows = self.vim_visible_rows().max(1) as isize;
        self.vim_move_vertical(rows, window, cx);
    }

    fn vim_host_page_up(&mut self, window: &mut Window, cx: &mut Context<LiveMarkdownView>) {
        let rows = self.vim_visible_rows().max(1) as isize;
        self.vim_move_vertical(-rows, window, cx);
    }

    fn vim_scroll_to(&mut self, _offset: usize, cx: &mut Context<LiveMarkdownView>) {
        self.scroll_to_cursor = true;
        cx.notify();
    }

    fn vim_next_boundary(&self, offset: usize) -> usize {
        let text = &self.vim_text_cache;
        let len = text.len();
        if offset >= len {
            return len;
        }
        let mut next = text.clip_offset(offset.saturating_add(1), sum_tree::Bias::Right);
        if text.char_at(next) == Some('\n') {
            next = (next + 1).min(len);
        }
        next.min(len)
    }

    fn vim_previous_boundary(&self, offset: usize) -> usize {
        let text = &self.vim_text_cache;
        if offset == 0 {
            return 0;
        }
        let mut prev = text.clip_offset(offset.saturating_sub(1), sum_tree::Bias::Left);
        if text.char_at(prev) == Some('\n') {
            prev = prev.saturating_sub(1);
        }
        prev
    }

    fn vim_apply_replace(
        &mut self,
        range: std::ops::Range<usize>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<LiveMarkdownView>,
    ) {
        if self.read_only {
            return;
        }
        let len = self.vim_text_cache.len();
        let start = self
            .vim_text_cache
            .clip_offset(range.start.min(len), sum_tree::Bias::Left);
        let end = self
            .vim_text_cache
            .clip_offset(range.end.min(len), sum_tree::Bias::Left);
        let (s, e) = (
            self.buffer.pos_of_offset(start),
            self.buffer.pos_of_offset(end),
        );
        self.edit(cx, |m| m.replace_range(s, e, new_text));
        self.after_edit(cx);
    }

    fn vim_history_start_group(&mut self) {
        self.buffer.break_coalescing();
    }

    fn vim_history_end_group(&mut self) {
        self.buffer.break_coalescing();
    }

    fn vim_history_break_group(&mut self) {
        self.buffer.break_coalescing();
    }

    fn vim_undo_action(&mut self, _window: &mut Window, cx: &mut Context<LiveMarkdownView>) {
        let changed = self.edit(cx, |m| m.undo());
        if changed {
            self.after_edit(cx);
        } else {
            cx.notify();
        }
    }

    fn vim_redo_action(&mut self, _window: &mut Window, cx: &mut Context<LiveMarkdownView>) {
        let changed = self.edit(cx, |m| m.redo());
        if changed {
            self.after_edit(cx);
        } else {
            cx.notify();
        }
    }

    fn vim_indent_unit(&self) -> String {
        " ".repeat(self.tab_size.max(1))
    }

    fn vim_visible_rows(&self) -> usize {
        let rows = self.row_layouts.len();
        if rows > 0 { rows } else { 24 }
    }

    fn vim_visible_top_line(&self) -> usize {
        let rows = self.vim_visible_rows();
        self.buffer.cursor().line.saturating_sub(rows / 2)
    }

    fn vim_matching_bracket_at(&self, cursor: usize) -> Option<(usize, usize)> {
        crate::components::input::InputState::matching_bracket(&self.vim_text_cache, cursor)
    }

    fn vim_search_word_impl(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<LiveMarkdownView>,
    ) {
        let cursor = self.vim_cursor_byte();
        let Some(range) = crate::components::input::word_range_at(&self.vim_text_cache, cursor)
        else {
            return;
        };
        if range.is_empty() {
            return;
        }
        self.vim_set_selection(range, !forward, cx);
        self.open_search(window, cx);
        let ignore_case = self.vim.as_ref().is_some_and(|vim| vim.ignore_case);
        if let Some(panel) = self.search_panel.clone() {
            panel.update(cx, |panel, cx| {
                panel.set_case_insensitive(ignore_case, cx);
            });
        }
    }

    fn vim_search_step(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<LiveMarkdownView>,
    ) {
        if let Some(panel) = self.search_panel.clone() {
            panel.update(cx, |panel, cx| {
                panel.jump(if forward { 1 } else { -1 }, window, cx);
            });
        }
    }

    fn vim_toggle_comment_impl(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<LiveMarkdownView>,
    ) {
        if self.read_only {
            return;
        }
        let (start_line, end_line) = match self.buffer.selection() {
            Some((s, e)) => (s.line.min(e.line), s.line.max(e.line)),
            None => {
                let line = self.buffer.cursor().line;
                (line, line)
            }
        };
        let last = self.buffer.line_count().saturating_sub(1);
        let start_line = start_line.min(last);
        let end_line = end_line.min(last);
        let mut edits: Vec<(usize, String)> = Vec::new();
        let mut all_commented = true;
        for line in start_line..=end_line {
            let Some(text) = self.buffer.line(line) else {
                continue;
            };
            let trimmed = text.trim();
            if !(trimmed.starts_with("<!--") && trimmed.ends_with("-->")) {
                all_commented = false;
            }
        }
        for line in start_line..=end_line {
            let Some(text) = self.buffer.line(line).map(str::to_string) else {
                continue;
            };
            let first = text.len() - text.trim_start().len();
            let last_end = text.trim_end().len();
            let indent = &text[..first];
            let body = &text[first..last_end];
            let trailing = &text[last_end..];
            let new = if all_commented {
                let inner = &body[4..body.len().saturating_sub(3)];
                let inner = inner.strip_prefix(' ').unwrap_or(inner);
                let inner = inner.strip_suffix(' ').unwrap_or(inner);
                format!("{indent}{inner}{trailing}")
            } else if body.is_empty() {
                format!("{indent}<!-- -->{trailing}")
            } else {
                format!("{indent}<!-- {body} -->{trailing}")
            };
            if new != text {
                edits.push((line, new));
            }
        }
        if edits.is_empty() {
            return;
        }
        self.edit(cx, |m| m.replace_rows_and_move(&edits, None));
        self.after_edit(cx);
    }
}

vim_action_wrappers!(
    LiveMarkdownView,
    Context<'_, LiveMarkdownView>,
    {
        vim_change_to_end_of_line: crate::editor::vim::actions::ChangeToEndOfLine,
        vim_count_1: crate::editor::vim::actions::Count1,
        vim_count_2: crate::editor::vim::actions::Count2,
        vim_count_3: crate::editor::vim::actions::Count3,
        vim_count_4: crate::editor::vim::actions::Count4,
        vim_count_5: crate::editor::vim::actions::Count5,
        vim_count_6: crate::editor::vim::actions::Count6,
        vim_count_7: crate::editor::vim::actions::Count7,
        vim_count_8: crate::editor::vim::actions::Count8,
        vim_count_9: crate::editor::vim::actions::Count9,
        vim_delete_char: crate::editor::vim::actions::DeleteChar,
        vim_delete_to_end_of_line: crate::editor::vim::actions::DeleteToEndOfLine,
        vim_down: crate::editor::vim::actions::Down,
        vim_end_of_document: crate::editor::vim::actions::EndOfDocument,
        vim_end_of_line: crate::editor::vim::actions::EndOfLine,
        vim_first_non_whitespace: crate::editor::vim::actions::FirstNonWhitespace,
        vim_first_non_whitespace_down: crate::editor::vim::actions::FirstNonWhitespaceDown,
        vim_half_page_down: crate::editor::vim::actions::HalfPageDown,
        vim_half_page_up: crate::editor::vim::actions::HalfPageUp,
        vim_indent: crate::editor::vim::actions::IndentLine,
        vim_insert_after: crate::editor::vim::actions::InsertAfter,
        vim_insert_before: crate::editor::vim::actions::InsertBefore,
        vim_insert_end_of_line: crate::editor::vim::actions::InsertEndOfLine,
        vim_insert_first_non_whitespace: crate::editor::vim::actions::InsertFirstNonWhitespace,
        vim_join_lines: crate::editor::vim::actions::JoinLines,
        vim_left: crate::editor::vim::actions::Left,
        vim_matching_bracket: crate::editor::vim::actions::MatchingBracket,
        vim_next_word_end: crate::editor::vim::actions::NextWordEnd,
        vim_next_word_start: crate::editor::vim::actions::NextWordStart,
        vim_normal_mode: crate::editor::vim::actions::NormalMode,
        vim_object_key_action: crate::editor::vim::actions::ObjectKey,
        vim_object_word: crate::editor::vim::actions::ObjectWord,
        vim_open_line_above: crate::editor::vim::actions::OpenLineAbove,
        vim_open_line_below: crate::editor::vim::actions::OpenLineBelow,
        vim_outdent: crate::editor::vim::actions::OutdentLine,
        vim_page_down: crate::editor::vim::actions::PageDown,
        vim_page_up: crate::editor::vim::actions::PageUp,
        vim_paste_after: crate::editor::vim::actions::PasteAfter,
        vim_paste_before: crate::editor::vim::actions::PasteBefore,
        vim_previous_word_start: crate::editor::vim::actions::PreviousWordStart,
        vim_push_change: crate::editor::vim::actions::PushChange,
        vim_push_delete: crate::editor::vim::actions::PushDelete,
        vim_push_find_after: crate::editor::vim::actions::PushFindAfter,
        vim_push_find_backward: crate::editor::vim::actions::PushFindBackward,
        vim_push_find_before: crate::editor::vim::actions::PushFindBefore,
        vim_push_find_forward: crate::editor::vim::actions::PushFindForward,
        vim_push_jump_mark: crate::editor::vim::actions::PushJumpMark,
        vim_push_jump_mark_line: crate::editor::vim::actions::PushJumpMarkLine,
        vim_push_object_around: crate::editor::vim::actions::PushObjectAround,
        vim_push_object_inner: crate::editor::vim::actions::PushObjectInner,
        vim_push_register: crate::editor::vim::actions::PushRegister,
        vim_push_replace: crate::editor::vim::actions::PushReplace,
        vim_push_set_mark: crate::editor::vim::actions::PushSetMark,
        vim_push_yank: crate::editor::vim::actions::PushYank,
        vim_redo: crate::editor::vim::actions::Redo,
        vim_repeat_change: crate::editor::vim::actions::RepeatChange,
        vim_repeat_find: crate::editor::vim::actions::RepeatFind,
        vim_repeat_find_reversed: crate::editor::vim::actions::RepeatFindReversed,
        vim_reselect_visual: crate::editor::vim::actions::ReselectVisual,
        vim_right: crate::editor::vim::actions::Right,
        vim_search_next: crate::editor::vim::actions::SearchNext,
        vim_search_prev: crate::editor::vim::actions::SearchPrev,
        vim_search_word_backward: crate::editor::vim::actions::SearchWordBackward,
        vim_search_word_forward: crate::editor::vim::actions::SearchWordForward,
        vim_start_of_document: crate::editor::vim::actions::StartOfDocument,
        vim_start_of_line: crate::editor::vim::actions::StartOfLine,
        vim_substitute_char: crate::editor::vim::actions::SubstituteChar,
        vim_substitute_line: crate::editor::vim::actions::SubstituteLine,
        vim_toggle_case: crate::editor::vim::actions::ToggleCase,
        vim_toggle_comment: crate::editor::vim::actions::ToggleComment,
        vim_undo: crate::editor::vim::actions::Undo,
        vim_up: crate::editor::vim::actions::Up,
        vim_visual_change: crate::editor::vim::actions::VisualChange,
        vim_visual_char: crate::editor::vim::actions::VisualChar,
        vim_visual_delete: crate::editor::vim::actions::VisualDelete,
        vim_visual_indent: crate::editor::vim::actions::VisualIndent,
        vim_visual_line: crate::editor::vim::actions::VisualLine,
        vim_visual_outdent: crate::editor::vim::actions::VisualOutdent,
        vim_visual_swap_ends: crate::editor::vim::actions::VisualSwapEnds,
        vim_visual_yank: crate::editor::vim::actions::VisualYank,
        vim_window_bottom: crate::editor::vim::actions::WindowBottom,
        vim_window_middle: crate::editor::vim::actions::WindowMiddle,
        vim_window_top: crate::editor::vim::actions::WindowTop,
        vim_yank_line: crate::editor::vim::actions::YankLine,
    }
);

impl Focusable for LiveMarkdownView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

/// 平台文本输入（中文 IME 组字 / `insertText`）的唯一写路径。ASCII 可打印
/// 键也走这里：`on_key` 只处理具名键，未消费的键由平台回退到 input
/// handler（`dispatch_keystroke` → `dispatch_input`）。范围全部是 UTF-16，
/// 落库前经 [`LiveMarkdownView::utf16_to_byte`] 折成字节。
impl EntityInputHandler for LiveMarkdownView {
    fn text_for_range(
        &mut self,
        range: std::ops::Range<usize>,
        adjusted_range: &mut Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let doc = self.buffer.text();
        let s = Self::utf16_to_byte(&doc, range.start);
        let e = Self::utf16_to_byte(&doc, range.end);
        let (s, e) = (s.min(e), s.max(e));
        // 回报**实际**取到的区间（floor 后的），平台据此记账。
        *adjusted_range = Some(Self::byte_to_utf16(&doc, s)..Self::byte_to_utf16(&doc, e));
        Some(doc[s..e].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let doc = self.buffer.text();
        let (range, reversed) = match self.buffer.selection() {
            Some((s, e)) => {
                let sb = Self::offset_of_pos(self.buffer.lines(), s);
                let eb = Self::offset_of_pos(self.buffer.lines(), e);
                // 选区终点（光标）在区间起点 = 反向选择。
                let reversed = self.buffer.model().anchor() == Some(e);
                (
                    Self::byte_to_utf16(&doc, sb)..Self::byte_to_utf16(&doc, eb),
                    reversed,
                )
            }
            None => {
                let off = self.search_caret_offset();
                let u = Self::byte_to_utf16(&doc, off);
                (u..u, false)
            }
        };
        Some(UTF16Selection { range, reversed })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<std::ops::Range<usize>> {
        let r = self.ime_marked_range.clone()?;
        let doc = self.buffer.text();
        Some(Self::byte_to_utf16(&doc, r.start)..Self::byte_to_utf16(&doc, r.end))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.ime_marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<std::ops::Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 只读/搜索面板聚焦/失焦：静默丢弃（**不**置 stop，避免平台仍在
        // 派发的 `on_key` 被吞）。vim Normal/Visual 下文本输入也必须让路，
        // 否则平台输入处理器仍会把命令字符当文本插入。
        if self.read_only
            || self.vim_blocks_text_input()
            || self.search_panel_focused(window, cx)
            || !self.focus.is_focused(window)
        {
            return;
        }
        // 控制字符残留整体丢弃（与 type_text 同规），且不动选区。
        if text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return;
        }
        // 提交语义在进入时判定：有组字区间 = 组字内的替换（不做自动配对），
        // 无 = 真正的提交/普通输入（单字符走自动配对）。
        let autopair = self.ime_marked_range.is_none();
        let (start, end) = self.resolve_input_range(range);
        self.ime_marked_range = None;
        if text.is_empty() {
            // 空提交 = 取消组字：删掉区间、光标塌缩在起点（折叠区间为 no-op）。
            self.set_range_selection(start, end, cx);
            self.edit(cx, |m| {
                m.delete_selection();
            });
            self.after_edit(cx);
            return;
        }
        self.set_range_selection(start, end, cx);
        self.type_text(text, autopair, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<std::ops::Range<usize>>,
        new_text: &str,
        new_selected_range: Option<std::ops::Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only
            || self.vim_blocks_text_input()
            || self.search_panel_focused(window, cx)
            || !self.focus.is_focused(window)
        {
            return;
        }
        if new_text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return;
        }
        let (start, end) = self.resolve_input_range(range);
        if new_text.is_empty() {
            self.ime_marked_range = None;
            self.set_range_selection(start, end, cx);
            self.edit(cx, |m| {
                m.delete_selection();
            });
            self.after_edit(cx);
            return;
        }
        // 预置组字区间（组字期间文本恒等于该区间）：必须在插入**前**置位，
        // 让本次 after_edit 跳过表格自动重排（重排会挪动区间前的字节）。
        // 插入后按光标重算，覆盖跨格合并（写入点 ≠ 请求区间）的情况。
        self.ime_marked_range = Some(start..start + new_text.len());
        self.set_range_selection(start, end, cx);
        self.type_text(new_text, false, cx);
        let caret = self.search_caret_offset();
        let marked_start = caret.saturating_sub(new_text.len());
        self.ime_marked_range = Some(marked_start..caret);
        // 新选区（UTF-16，相对**刚插入的文本**）→ 移动光标；组字态保持。
        if let Some(r) = new_selected_range {
            let cs = marked_start + Self::utf16_to_byte(new_text, r.start);
            let ce = marked_start + Self::utf16_to_byte(new_text, r.end);
            self.set_range_selection(cs, ce, cx);
        }
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: std::ops::Range<usize>,
        element_bounds: gpui::Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<gpui::Bounds<Pixels>> {
        let doc = self.buffer.text();
        let s = Self::utf16_to_byte(&doc, range_utf16.start);
        let e = Self::utf16_to_byte(&doc, range_utf16.end);
        let (s, e) = (s.min(e), s.max(e));
        let ps = pos_of_offset(self.buffer.lines(), s);
        let pe = pos_of_offset(self.buffer.lines(), e);
        if ps.line != pe.line {
            // 跨行区间没有单一锚点：退回元素盒。
            return Some(element_bounds);
        }
        let text = self.buffer.line(ps.line)?;
        let in_line = byte_for_col(text, ps.col);
        Some(self.ime_point_bounds(ps.line, in_line, element_bounds))
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line = self.line_for_click(point)?;
        // 表格行：优先指针所在的格（命中框含整格），否则通用映射兜底。
        let cell = self
            .cell_hits
            .iter()
            .find(|((l, _), hit)| *l == line && hit.text_bounds.contains(&point))
            .map(|(key, _)| *key);
        let col = match cell {
            Some((l, c)) => self
                .cell_col_at(l, c, point)
                .unwrap_or_else(|| self.col_for_click(line, point)),
            None => self.col_for_click(line, point),
        };
        // `col_for_click` 兜底给 usize::MAX（无布局）：`byte_for_col` 会
        // clamp 到行尾。
        let pos = Pos::new(line, col);
        let byte = Self::offset_of_pos(self.buffer.lines(), pos);
        let doc = self.buffer.text();
        Some(Self::byte_to_utf16(&doc, byte))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: std::ops::Range<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let doc = self.buffer.text();
        let s = Self::utf16_to_byte(&doc, range_utf16.start);
        let e = Self::utf16_to_byte(&doc, range_utf16.end);
        self.set_range_selection(s.min(e), s.max(e), cx);
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.buffer.text().encode_utf16().count())
    }

    fn accepts_text_input(&self, window: &mut Window, _cx: &mut Context<Self>) -> bool {
        !self.read_only && !self.vim_blocks_text_input() && self.focus.is_focused(window)
    }
}

/// Per-row painted data, computed once per frame before grouping.
struct RowPaint {
    runs: Vec<TextRun>,
    caret_vis: Option<usize>,
    /// Visual caret height for this row (tight to glyphs, centered in line box).
    caret_h: Pixels,
    caret_y_offset: Pixels,
    caret_block_width: Pixels,
    caret_block_text: Option<ShapedLine>,
}

/// A source line's last-frame text layout, recorded by `LiveLine::paint`.
#[derive(Clone)]
/// 单元格的帧内命中记录（spec #6）：cell LiveLine 在 `paint` 时写入，
/// `cell_div` 的元素级按下/移动监听用它做坐标 → 格内行列的映射（与
/// LiveLine 窗口监听同一套：文本三段夹取 + segs 可见列 → 源列换算）。
pub(crate) struct CellHit {
    /// 本格文本的排版（窗口坐标系，`position_for_index` 已折入原点）。
    pub layout: gpui::TextLayout,
    /// 本格可见文本字节数。
    pub text_len: usize,
    /// 本格文本的布局盒（≠ 格盒：格盒由 cell_div 命中框覆盖，这里只
    /// 负责「右空白 → 文本末 / 左空白 → 文本首 / 中间 → 字形映射」）。
    pub text_bounds: gpui::Bounds<gpui::Pixels>,
    /// 可见字节 → 行内源字节的映射段（本格内容范围，绝对行内偏移）。
    pub segs: Vec<crate::editor::markdown_live::layout::Seg>,
    /// 本格内容的行内字节范围（去 padding）。
    pub content: std::ops::Range<usize>,
}

pub(crate) struct RowLayoutInfo {
    pub layout: gpui::TextLayout,
    pub text_len: usize,
    /// The row's text rect in **document space** (window space minus the
    /// scroll offset in effect at paint time).
    ///
    /// This is what makes the caret scroll row-precise: it tells the view
    /// whether the caret's *own line* is visible, independent of how tall its
    /// container is (a table grid or code card is a single element holding
    /// many rows).
    pub doc_top: f32,
    pub doc_bottom: f32,
}

/// 非表格单元格 `LiveLine` 的屏幕空间命中信息，供每帧唯一的全局鼠标分发器使用。
pub(crate) struct RowHit {
    pub line: usize,
    pub bounds: gpui::Bounds<Pixels>,
    pub layout: gpui::TextLayout,
    pub text_len: usize,
    pub gutter: bool,
}

/// 可调整宽度的图片来源：Markdown 纯图片行（整行改写为 `<img>`）或 HTML
/// `<img>` 标签（按字节范围改写属性）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageResizeTarget {
    Markdown {
        line: usize,
        index: usize,
    },
    Html {
        line: usize,
        start: usize,
        end: usize,
    },
}

/// 正在拖动图片右侧把手时的状态（当前宽度/尺寸预览）。
#[derive(Debug, Clone)]
struct ImageResizeState {
    target: ImageResizeTarget,
    start_x: f32,
    start_width: f32,
    ratio: f32,
    width: f32,
    dragging: bool,
    pointer: gpui::Point<Pixels>,
}

/// GPUI 拖拽载荷（类型标识即可；状态存在视图的 `image_resize`）。
#[derive(Clone, Copy)]
struct ImageResizeDrag;

/// 拖拽跟随视图：真正的尺寸预览胶囊由视图 overlay 绘制，这里返回空元素。
struct ImageResizeGhost;
impl Render for ImageResizeGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// 行虚拟化调参：超过该 group 数即只建视口内元素（`OVERSCAN_GROUPS`
/// 上下各多建一点 cover 滚动）。
const VIRTUALIZE_GROUPS: usize = 200;
/// 行数闸门：**只看 group 数是不够的**。
///
/// 一个 group 可以装很多行（一个代码栅栏、一张大表格都是一组），所以
/// 「组数很少」不等于「文档很小」：一篇以长代码块为主的文档可能只有几十组、
/// 却有上万行。旧判据在这种情况下会关掉虚拟化，**每帧把整篇都建出来**——
/// 实测一帧能出 50 万个图元，把 gpui 的实例缓冲从 2 MB 顶到 128 MB 并常驻。
///
/// 阈值取「远超任何视口能显示的行数」：5K 全屏也就两三百行，4000 行的文档
/// 没有任何理由整篇渲染。
const VIRTUALIZE_ROWS: usize = 4000;

/// pass1 是否该渲染这个 mermaid 块。
///
/// `window = None` 表示这一帧没有虚拟化（小文档），此时全部块都算可见。
///
/// 只看**是否全部** mermaid 块都渲染过是不够的：`MermaidCache::end_frame` 会把
/// 上一帧 ensure 到的块整批保留下来，所以「全量 ensure」等价于「整篇的图都
/// 常驻显存」。一张图的栅格纹理最多 ~16 MB，16 张就是一二百 MB。
fn mermaid_block_in_window(
    geometry: &PlanGeometry,
    block: &MermaidBlockRef,
    window: Option<(usize, usize)>,
) -> bool {
    let Some((lo, hi)) = window else {
        return true;
    };
    block
        .code_rows
        .iter()
        .any(|pi| geometry.row_in_window(*pi, lo, hi))
}

/// 这篇文档是否整篇渲染（关掉虚拟化）。
///
/// 两个条件必须**同时**成立：组少（省一层间接值得）且行少（整篇建出来的
/// 图元量可控）。只看组数是旧的判据，长代码块组成的文档会因此整篇渲染。
fn renders_whole_document(group_count: usize, row_count: usize) -> bool {
    // 没有 group 就**必须**整篇渲染：`virtual_window` 的虚拟化分支里有
    // `g - 1`（取末组、夹取窗口），空列表走到那里会下溢 panic。这个状态
    // 本不该出现（plan 与 geometry 同时重建），但兜底比 panic 便宜。
    if row_count == 0 || group_count == 0 {
        return true;
    }
    group_count <= VIRTUALIZE_GROUPS && row_count <= VIRTUALIZE_ROWS
}
const OVERSCAN_GROUPS: usize = 12;
/// 窗口迟滞：视口移动不足该 group 数时复用上帧窗口，避免 1-group 步进
/// 带动顶部占位逐帧跳变（底部回滚上下抖动的直接观感）。
const WIN_HYST_GROUPS: usize = 6;
/// 首帧视口未知时预建的 group 数（滚动后按真实视口修正）。
const FIRST_WINDOW_GROUPS: usize = 80;
/// `group_heights` 每帧只保留当前窗口 ± 该余量的 group，超出即淘汰。
/// 保证跨滚动滚过大量 group 时缓存大小恒定（与文档规模无关）；淘汰的项
/// 读取时回退到估算并由下一帧实测自修正，因此是安全的（见 M3）。
const GROUP_HEIGHT_KEEP_MARGIN: usize = 128;
/// How many post-layout frames the caret scroll may spend correcting itself.
///
/// The element-level scroll aligns a whole container; the correction then moves
/// the caret's *row* into view. Each pass can shift the layout (revealing a
/// table grid also reveals its toolbar above it, changing the grid's height),
/// so a few passes are allowed to settle. Bounded to keep a pathological
/// layout from looping.
const CARET_SCROLL_CORRECTION_PASSES: u8 = 3;

/// 未实测 group 的高度估算：单行高 + 各容器 chrome。
const EST_LINE_H: f32 = 26.0;
/// Pitch 回填时代的默认行高：含组间 margin（标题 pitch 62.5、空白 38~58、
/// 段落 40 左右），只在尚无任一实测样本的首帧使用。
const EST_PITCH_H: f32 = 40.0;

/// A render group: consecutive rows sharing one chrome container.
pub(crate) enum Group {
    One(usize),
    Fence {
        open: usize,
        code: Vec<usize>,
        close: Option<usize>,
        lang: Option<String>,
    },
    /// Consecutive plain-paragraph rows rendered as ONE block: the preview
    /// joins them into a single paragraph (soft-wrap + hard breaks), so
    /// the live editor must not put inter-row margins between them (C2).
    Para(Vec<usize>),
    Quote(Vec<usize>),
    Table(Vec<usize>),
    /// Consecutive raw-HTML rows (`Block::Html`): rendered as rich HTML when
    /// not revealed, or as a run of source lines when the block is revealed.
    Html(Vec<usize>),
    /// Contiguous YAML front-matter rows (`Block::FrontMatter`): rendered as
    /// an aligned key/value card when not revealed, source lines otherwise.
    FrontMatter(Vec<usize>),
    /// Display-math group: a multi-line `$$` block (open delimiter +
    /// formula rows + close delimiter) or a standalone `$$…$$` row. Rendered
    /// as one centered formula; when the caret is inside, source is shown in
    /// a LaTeX-highlighted code card with the rendered preview underneath
    /// (Winc behavior).
    Math {
        open: Option<usize>,
        content: Vec<usize>,
        close: Option<usize>,
    },
}

/// Document-shape geometry derived from the plan: everything the render loop
/// used to rebuild from scratch every frame (grouping, calibration buckets,
/// line ranges, per-row group membership, ordered-list numbers, mermaid
/// blocks).
///
/// This is a pure function of (`planned` blocks, line texts) — i.e. of the
/// text version only, *not* of the cursor/selection/reveal. Caching it here
/// means a scroll-only frame (or a blink tick) stops paying O(document) for
/// work whose answer cannot have changed; only the virtual window itself is
/// per-frame. The reveal-dependent parts (`plan.revealed`, visible text) stay
/// in `planned`.
pub(crate) struct PlanGeometry {
    /// Render groups in document order.
    groups: Vec<Group>,
    /// Group index of every source row (`group_of_row[row]`).
    group_of_row: Vec<u32>,
    /// One entry per group: `(row_count, cal_bucket, (first_line, last_line))`.
    pub(crate) ginfo: Vec<(usize, u8, (usize, usize))>,
    /// Ordered-list display numbers per row (`None` outside ordered lists).
    display_numbers: Vec<Option<u64>>,
    /// Whether any group is a table. 用于测试对照几何缓存的诊断字段。
    #[allow(dead_code)]
    pub(crate) has_table: bool,
    /// Mermaid blocks in document order.
    pub(crate) mermaid_blocks: Vec<MermaidBlockRef>,
    /// 可作为「全宽」目标的块首行（表格组首行 + mermaid 围栏行），升序去重。
    ///
    /// 「全宽」状态按块首行号记账，而行号会随编辑漂移：收帧时用它裁剪，
    /// 保证一个块被删/改类型后，旧行号不会把别的块意外撑成全宽。
    pub(crate) wide_anchors: Vec<usize>,
}

/// A mermaid fence as located by [`PlanGeometry`].
#[derive(Debug, Clone)]
pub(crate) struct MermaidBlockRef {
    /// Source line of the opening fence (the mermaid cache key id).
    pub(crate) block_id: usize,
    /// Row indices of the code lines (used to detect edits inside the block).
    pub(crate) code_rows: Vec<usize>,
    /// The block's joined source text. Cached here so a frame never has to
    /// re-join the code lines just to look the block up in the render cache
    /// (the source only changes when the text does, i.e. when this geometry is
    /// rebuilt). `Arc<str>` shares with the cache key.
    pub(crate) source: Arc<str>,
}

impl PlanGeometry {
    /// Derive geometry from the planned rows. `lines` supplies the code text
    /// for the cached mermaid sources.
    /// [`Self::build`] over `Rc`-wrapped rows (the view's storage).
    fn build_owned(rows: &[Rc<PlannedRow>], lines: &[Line]) -> Self {
        let borrowed: Vec<&PlannedRow> = rows.iter().map(|r| r.as_ref()).collect();
        Self::build_refs(&borrowed, lines)
    }

    fn build_refs(rows: &[&PlannedRow], lines: &[Line]) -> Self {
        // ---- grouping: consecutive rows sharing one chrome container ----
        let mut groups: Vec<Group> = Vec::new();
        let mut i = 0;
        while i < rows.len() {
            match &rows[i].block {
                Block::Fence { open: true, lang } => {
                    let lang = lang.as_deref().map(str::to_string);
                    let open = i;
                    i += 1;
                    let mut code = Vec::new();
                    while i < rows.len() && matches!(rows[i].block, Block::CodeLine) {
                        code.push(i);
                        i += 1;
                    }
                    let close = if i < rows.len()
                        && matches!(rows[i].block, Block::Fence { open: false, .. })
                    {
                        let c = Some(i);
                        i += 1;
                        c
                    } else {
                        None
                    };
                    groups.push(Group::Fence {
                        open,
                        code,
                        close,
                        lang,
                    });
                }
                Block::Quote { depth, .. } => {
                    let depth = *depth;
                    let mut v = vec![i];
                    i += 1;
                    while i < rows.len()
                        && matches!(rows[i].block, Block::Quote { depth: d, .. } if d == depth)
                    {
                        v.push(i);
                        i += 1;
                    }
                    groups.push(Group::Quote(v));
                }
                Block::Paragraph => {
                    let mut v = vec![i];
                    i += 1;
                    while i < rows.len() && matches!(rows[i].block, Block::Paragraph) {
                        v.push(i);
                        i += 1;
                    }
                    groups.push(Group::Para(v));
                }
                Block::Table => {
                    let mut v = vec![i];
                    i += 1;
                    while i < rows.len() && matches!(rows[i].block, Block::Table) {
                        v.push(i);
                        i += 1;
                    }
                    groups.push(Group::Table(v));
                }
                Block::Html => {
                    let mut v = vec![i];
                    i += 1;
                    while i < rows.len() && matches!(rows[i].block, Block::Html) {
                        v.push(i);
                        i += 1;
                    }
                    groups.push(Group::Html(v));
                }
                Block::FrontMatter => {
                    let mut v = vec![i];
                    i += 1;
                    while i < rows.len() && matches!(rows[i].block, Block::FrontMatter) {
                        v.push(i);
                        i += 1;
                    }
                    groups.push(Group::FrontMatter(v));
                }
                Block::MathDelim { open: true } => {
                    let open = Some(i);
                    i += 1;
                    let mut content = Vec::new();
                    while i < rows.len() && matches!(rows[i].block, Block::Math { .. }) {
                        content.push(i);
                        i += 1;
                    }
                    let close = if i < rows.len()
                        && matches!(rows[i].block, Block::MathDelim { open: false })
                    {
                        let c = Some(i);
                        i += 1;
                        c
                    } else {
                        None
                    };
                    groups.push(Group::Math {
                        open,
                        content,
                        close,
                    });
                }
                Block::Math { .. } => {
                    // Standalone `$$…$$` line (or math line outside a delimited block).
                    groups.push(Group::Math {
                        open: None,
                        content: vec![i],
                        close: None,
                    });
                    i += 1;
                }
                _ => {
                    groups.push(Group::One(i));
                    i += 1;
                }
            }
        }

        // ---- per-group info + row -> group membership ----
        let mut ginfo: Vec<(usize, u8, (usize, usize))> = Vec::with_capacity(groups.len());
        let mut group_of_row: Vec<u32> = vec![0; rows.len()];
        let mut prev_base: u8 = 9;
        for (gi, gr) in groups.iter().enumerate() {
            let base = gr.cal_bucket(rows);
            let b = if base == 9 {
                10 + prev_base.min(9)
            } else {
                base
            };
            ginfo.push((gr.row_count(), b, gr.line_range(rows)));
            prev_base = base;
            let gi = gi as u32;
            match gr {
                Group::One(pi) => {
                    if let Some(slot) = group_of_row.get_mut(*pi) {
                        *slot = gi;
                    }
                }
                Group::Fence {
                    open, code, close, ..
                } => {
                    if let Some(slot) = group_of_row.get_mut(*open) {
                        *slot = gi;
                    }
                    for pi in code {
                        if let Some(slot) = group_of_row.get_mut(*pi) {
                            *slot = gi;
                        }
                    }
                    if let Some(c) = close
                        && let Some(slot) = group_of_row.get_mut(*c)
                    {
                        *slot = gi;
                    }
                }
                Group::Math {
                    open,
                    content,
                    close,
                } => {
                    if let Some(o) = open
                        && let Some(slot) = group_of_row.get_mut(*o)
                    {
                        *slot = gi;
                    }
                    for pi in content {
                        if let Some(slot) = group_of_row.get_mut(*pi) {
                            *slot = gi;
                        }
                    }
                    if let Some(c) = close
                        && let Some(slot) = group_of_row.get_mut(*c)
                    {
                        *slot = gi;
                    }
                }
                Group::Para(v)
                | Group::Quote(v)
                | Group::Table(v)
                | Group::Html(v)
                | Group::FrontMatter(v) => {
                    for pi in v {
                        if let Some(slot) = group_of_row.get_mut(*pi) {
                            *slot = gi;
                        }
                    }
                }
            }
        }

        // ---- ordered-list display numbers (document order) ----
        let mut ordered = OrderedCounter::new();
        let mut display_numbers: Vec<Option<u64>> = Vec::with_capacity(rows.len());
        for row in rows {
            display_numbers.push(ordered.visit(&row.plan.kind, list_cols(&row.plan.kind)));
        }

        // ---- mermaid blocks ----
        let mut mermaid_blocks: Vec<MermaidBlockRef> = Vec::new();
        for gr in &groups {
            let Group::Fence { open, code, .. } = gr else {
                continue;
            };
            let lang = match &rows[*open].block {
                Block::Fence { open: true, lang } => lang.as_deref(),
                _ => None,
            };
            if code.is_empty() || !lang.is_some_and(|l| l.eq_ignore_ascii_case("mermaid")) {
                continue;
            }
            mermaid_blocks.push(MermaidBlockRef {
                block_id: rows[*open].line,
                code_rows: code.clone(),
                source: Arc::from(
                    code.iter()
                        .map(|c| lines.get(rows[*c].line).map(|l| l.as_str()).unwrap_or(""))
                        .collect::<Vec<_>>()
                        .join("\n")
                        .as_str(),
                ),
            });
        }

        let has_table = groups.iter().any(|g| matches!(g, Group::Table(_)));
        // 「全宽」锚点：表格组首行 + mermaid 围栏行（`mermaid_blocks` 的
        // block_id 就是围栏首行）。两者都在文档序里，直接归并去重。
        let mut wide_anchors: Vec<usize> = groups
            .iter()
            .filter_map(|g| match g {
                Group::Table(v) => v.first().map(|pi| rows[*pi].line),
                _ => None,
            })
            .chain(mermaid_blocks.iter().map(|b| b.block_id))
            .collect();
        wide_anchors.sort_unstable();
        wide_anchors.dedup();
        Self {
            groups,
            group_of_row,
            ginfo,
            display_numbers,
            has_table,
            mermaid_blocks,
            wide_anchors,
        }
    }

    /// The group at index `gi` (for window iteration).
    #[inline]
    pub(crate) fn group_at(&self, gi: usize) -> Option<&Group> {
        self.groups.get(gi)
    }

    /// Whether group `gi` is a fence (code block).
    /// The cached joined source of the mermaid block whose opening fence is at
    /// source line `block_id`, if that fence is a non-empty mermaid block.
    ///
    /// Blocks are in document order, so this is a binary search. The render
    /// branch uses it to avoid re-joining the code lines every frame just to
    /// look the block up in the mermaid render cache.
    pub(crate) fn mermaid_source(&self, block_id: usize) -> Option<&Arc<str>> {
        let i = self
            .mermaid_blocks
            .binary_search_by_key(&block_id, |b| b.block_id)
            .ok()?;
        self.mermaid_blocks.get(i).map(|b| &b.source)
    }
    #[inline]
    pub(crate) fn group_fence(&self, gi: usize) -> Option<(&[usize], &str)> {
        match self.groups.get(gi) {
            Some(Group::Fence { code, lang, .. }) if !code.is_empty() => {
                Some((code.as_slice(), lang.as_deref().unwrap_or("")))
            }
            _ => None,
        }
    }

    /// Source line of the opening fence of group `gi` (when it is a fence).
    #[inline]
    pub(crate) fn group_fence_open_line(&self, gi: usize) -> Option<usize> {
        match self.groups.get(gi) {
            // Rows map 1:1 onto source lines, so the row index is the line.
            Some(Group::Fence { open, .. }) => Some(*open),
            _ => None,
        }
    }

    /// Whether group `gi` is a table group.
    #[inline]
    pub(crate) fn group_is_table(&self, gi: usize) -> bool {
        matches!(self.groups.get(gi), Some(Group::Table(_)))
    }

    /// `(first_row, last_row)` covered by group `gi`.
    #[inline]
    pub(crate) fn group_row_bounds(&self, gi: usize) -> Option<(usize, usize)> {
        let g = self.groups.get(gi)?;
        Some(match g {
            Group::One(pi) => (*pi, *pi),
            Group::Fence {
                open, code, close, ..
            } => (
                *open,
                close
                    .or_else(|| code.last().copied())
                    .unwrap_or(*open)
                    .max(*open),
            ),
            Group::Para(v)
            | Group::Quote(v)
            | Group::Table(v)
            | Group::Html(v)
            | Group::FrontMatter(v) => (*v.first().unwrap_or(&0), *v.last().unwrap_or(&0)),
            Group::Math {
                open,
                content,
                close,
            } => {
                let first = open
                    .or_else(|| content.first().copied())
                    .or(*close)
                    .unwrap_or(0);
                let last = close
                    .or_else(|| content.last().copied())
                    .or(*open)
                    .unwrap_or(first)
                    .max(first);
                (first, last)
            }
        })
    }

    /// Row range covered by groups `lo..=hi` (rows are contiguous in a group,
    /// and groups are contiguous in the document).
    pub(crate) fn window_rows(&self, lo: usize, hi: usize) -> Option<(usize, usize)> {
        let (a, _) = self.group_row_bounds(lo)?;
        let (_, b) = self.group_row_bounds(hi)?;
        Some((a, b.max(a)))
    }

    /// Total group count.
    #[inline]
    pub(crate) fn group_count(&self) -> usize {
        self.groups.len()
    }

    /// Whether source row `pi` belongs to a group inside the window.
    #[inline]
    fn row_in_window(&self, pi: usize, lo: usize, hi: usize) -> bool {
        match self.group_of_row.get(pi) {
            Some(&gi) => {
                let gi = gi as usize;
                gi >= lo && gi <= hi
            }
            None => false,
        }
    }
}

impl Group {
    /// Source-row count (height-estimate input for virtualization).
    fn row_count(&self) -> usize {
        match self {
            Group::One(_) => 1,
            Group::Fence { code, .. } => code.len() + 2,
            Group::Para(v)
            | Group::Quote(v)
            | Group::Table(v)
            | Group::Html(v)
            | Group::FrontMatter(v) => v.len(),
            Group::Math {
                open,
                content,
                close,
            } => usize::from(open.is_some()) + content.len() + usize::from(close.is_some()),
        }
    }

    /// Calibration bucket (20): estimate = rows x rate[bucket], with the
    /// container chrome amortized into the rate. Learning chrome
    /// separately proved unidentifiable (para chrome guessed 20 vs true
    /// ~2 pushed the rate into its clamp floor and biased every unmeasured
    /// para +6px); mixing headings (46px) with blanks (26px) in one bucket
    /// swung the total whenever the window mix changed (bottom-up jitter).
    /// Blanks are bimodal by neighbour (38 after heading vs 58 after para
    /// in the pitch model, margins included), so bucket 9 is split by
    /// predecessor: 10 + prev_base (11 = after blank/unknown-first, ...).
    /// Each sub-bucket is unimodal; median then resists the margin-less
    /// trailing 26px outliers.
    fn cal_bucket(&self, rows: &[&PlannedRow]) -> u8 {
        match self {
            Group::Para(_) => 1,
            Group::Quote(_) => 3,
            Group::Table(_) => 6,
            Group::Fence { .. } => 4,
            Group::Html(_) => 4,
            Group::FrontMatter(_) => 8,
            Group::Math { .. } => 7,
            Group::One(pi) => match rows.get(*pi).map(|r| &r.plan.kind) {
                Some(RowKind::Heading(_)) => 0,
                Some(RowKind::Paragraph | RowKind::FootnoteDef) => 1,
                Some(RowKind::Bullet { .. } | RowKind::Ordered { .. } | RowKind::Task { .. }) => 2,
                Some(RowKind::Quote { .. }) => 3,
                Some(RowKind::Fence { .. } | RowKind::Code { .. } | RowKind::Html) => 4,
                Some(RowKind::Rule) => 5,
                Some(RowKind::Table) => 6,
                Some(RowKind::Math | RowKind::MathDelim { .. }) => 7,
                Some(RowKind::Setext | RowKind::FrontMatter) => 8,
                Some(RowKind::Blank) | None => 9,
            },
        }
    }

    /// (first, last) source line covered (click mapping for virtualization).
    fn line_range(&self, rows: &[&PlannedRow]) -> (usize, usize) {
        match self {
            Group::One(pi) => {
                let l = rows.get(*pi).map(|r| r.line).unwrap_or(0);
                (l, l)
            }
            Group::Fence {
                open, code, close, ..
            } => {
                let a = rows.get(*open).map(|r| r.line).unwrap_or(0);
                let last_pi = close.or_else(|| code.last().copied()).unwrap_or(*open);
                let b = rows.get(last_pi).map(|r| r.line).unwrap_or(a);
                (a, b)
            }
            Group::Para(v)
            | Group::Quote(v)
            | Group::Table(v)
            | Group::Html(v)
            | Group::FrontMatter(v) => {
                let a = v
                    .first()
                    .and_then(|pi| rows.get(*pi))
                    .map(|r| r.line)
                    .unwrap_or(0);
                let b = v
                    .last()
                    .and_then(|pi| rows.get(*pi))
                    .map(|r| r.line)
                    .unwrap_or(a);
                (a, b)
            }
            Group::Math {
                open,
                content,
                close,
            } => {
                let first_pi = open
                    .or_else(|| content.first().copied())
                    .or(*close)
                    .unwrap_or(0);
                let last_pi = close
                    .or_else(|| content.last().copied())
                    .or(*open)
                    .unwrap_or(first_pi)
                    .max(first_pi);
                let a = rows.get(first_pi).map(|r| r.line).unwrap_or(0);
                let b = rows.get(last_pi).map(|r| r.line).unwrap_or(a);
                (a, b)
            }
        }
    }
}

impl LiveMarkdownView {
    /// This frame's group window for row virtualization (`None` = small doc,
    /// render everything on the legacy path).
    ///
    /// Large markdown docs build thousands of row elements per frame; each
    /// costs layout + paint on the UI thread (~0.1ms/row in debug), so every
    /// blink tick / cursor move / theme refresh freezes the app. Only the
    /// viewport window (+ overscan) becomes elements; spacers preserve total
    /// scroll height. Group granularity keeps code cards, quotes and tables
    /// whole. Heights self-correct: measured child bounds feed back into
    /// `group_heights`, estimates cover the rest.
    fn virtual_window(
        &mut self,
        ginfo: &[(usize, u8, (usize, usize))],
        row_count: usize,
        cursor_line: usize,
        text_version: u64,
        geometry_revision: u64,
        want_caret: bool,
    ) -> Option<(usize, usize, f32, f32)> {
        let g = ginfo.len();
        // 小文档整篇渲染省掉一层间接；但「组少」必须和「行少」同时成立，
        // 否则长代码块组成的文档会被整篇建出来（见 `VIRTUALIZE_ROWS`）。
        if renders_whole_document(g, row_count) {
            self.virt_prefix.clear();
            self.virt_group_lines.clear();
            self.virt_lo = 0;
            self.virt_hi = 0;
            self.virt_top_off = 0;
            self.last_window = None;
            self.last_window_counts.clear();
            return None;
        }
        // Text edits shift group indices, but measured heights are kept:
        // dropping the whole map on every keystroke reverts to estimates
        // for a frame (scroll-height flicker + re-measure churn). Stale
        // entries self-correct below via measured child bounds; only a
        // viewport-width change (rewrap) needs a full clear.
        // `heights_version` still tracks the last text revision for tests.
        let text_changed = text_version != self.heights_version;
        if text_changed {
            self.heights_version = text_version;
            // Only a rebuilt `PlanGeometry` can change the group list / row
            // counts / calibration buckets that feed the prefix sum. A plain
            // text edit usually keeps it identical; the measured-height
            // feedback below still marks the prefix dirty if a visible group
            // actually reflowed. Unconditionally invalidating here made every
            // keystroke O(groups) (≈6.7k at 20k lines) even for a prose edit.
            if geometry_revision != self.virt_geometry_revision {
                self.prefix_dirty = true;
            }
        }
        self.virt_geometry_revision = geometry_revision;
        // 上帧几何快照（锚定补偿用）：prefix 逐帧重算会漂，`lo` 越大顶部占位
        // 跳变越大；用同一 anchor 的新旧差修正 scroll offset，视口内容不动。
        // 缓冲复用：`mem::take` 接管上帧的 prefix（容量留用），避免每帧克隆
        // 整份 `Vec<f32>`。
        let mut old_prefix = std::mem::take(&mut self.virt_prefix);
        let old_window = self.last_window;
        let old_same_shape = old_prefix.len() == g + 1;
        // Wrapping follows viewport width: re-measure after resize.
        let vp = self.scroll.bounds();
        let vp_w = f32::from(vp.size.width);
        if vp_w > 0.0 && (self.last_vp_width - vp_w).abs() > 1.0 {
            self.group_heights.clear();
            self.prefix_dirty = true;
        }
        self.last_vp_width = vp_w;
        // Feed back last frame's measured heights. Children are
        // [top spacer?] + window groups (each 1 child, except revealed
        // tables which expand to N row children) + [bottom spacer?].
        // The old code assumed 1 group = 1 child, so a revealed table
        // shifted every later group's height onto the wrong index and the
        // prefix/total jumped each frame (bottom-up scroll抖动).
        if let Some((plo, phi)) = self.last_window
            && phi < g
            && self.last_window_counts.len() == phi - plo + 1
        {
            let counts = std::mem::take(&mut self.last_window_counts);
            let top_off = usize::from(plo > 0);
            let bot_off = usize::from(phi + 1 < g);
            let expected: usize = counts.iter().sum::<usize>() + top_off + bot_off;
            let mut count = 0usize;
            while count < expected && self.scroll.bounds_for_item(count).is_some() {
                count += 1;
            }
            if count == expected {
                // Pitch-based measurement: group height = distance from its
                // first child's top to the next child's top. Unlike
                // border-box sums this captures the inter-element margins
                // the flex column adds between rows/cards; missing them
                // underestimated the total by hundreds of px and the
                // scrollbar thumb lied about position/size.
                let mut tops: Vec<f32> = Vec::with_capacity(expected + 1);
                for ix in 0..expected {
                    // Guaranteed `Some` by the count check above.
                    match self.scroll.bounds_for_item(ix) {
                        Some(b) => tops.push(f32::from(b.origin.y)),
                        None => break,
                    }
                }
                if tops.len() == expected {
                    let last_bottom = self
                        .scroll
                        .bounds_for_item(expected - 1)
                        .map(|b| f32::from(b.origin.y) + f32::from(b.size.height));
                    let mut first_of = top_off;
                    for (k, c) in counts.iter().enumerate() {
                        let h = if k + 1 < counts.len() || bot_off == 1 {
                            // Next top exists: a group child or the bottom
                            // spacer (its top is the content end, so the
                            // last group's trailing margin is included).
                            tops[first_of + c] - tops[first_of]
                        } else if let Some(bb) = last_bottom {
                            // At the very end: no bottom spacer, and the
                            // trailing margin sits outside content_size
                            // (matches scrollbar max semantics).
                            bb - tops[first_of]
                        } else {
                            first_of += *c;
                            continue;
                        };
                        if h > 0.0 {
                            // Only a *changed* height invalidates the prefix
                            // sum. Re-measuring the same value (the steady
                            // state for every settled group) must not force a
                            // full O(groups) rebuild every frame.
                            match self.group_heights.get(&(plo + k)) {
                                Some(&old) if (old - h).abs() < 0.01 => {}
                                _ => {
                                    self.group_heights.insert(plo + k, h);
                                    self.prefix_dirty = true;
                                }
                            }
                        }
                        first_of += *c;
                    }
                }
            }
        }
        // Prefix sums over measured heights, per-row-kind calibrated
        // estimates for the rest (see `Group::cal_bucket`). Rates are
        // derived from the currently measured groups every frame, so no
        // persistent state can drift; unknown buckets fall back to the
        // global mean, then `EST_LINE_H`.
        // Per-bucket median pitch: each measured group contributes one
        // sample `v = h / rows`. The mean proved fragile: two trailing
        // margin-less blank groups (pitch 26) dragged the blank-bucket mean
        // 48.0 -> 46.9, swinging the total by ~600px on next measure.
        // Median over >=4 groups is immune to those outliers and to the
        // 38/58 blank phase mix (median ~= 48, errors cancel in total).
        fn median(vals: &mut [f32]) -> f32 {
            vals.sort_by(|a, b| a.total_cmp(b));
            let n = vals.len();
            if n % 2 == 1 {
                vals[n / 2]
            } else {
                (vals[n / 2 - 1] + vals[n / 2]) * 0.5
            }
        }
        // The rate samples only feed the prefix sum below, so they are skipped
        // together with it on an unchanged frame.
        let need_rates = self.prefix_dirty || old_prefix.len() != g + 1;
        let mut kind_vals: Vec<Vec<f32>> = vec![Vec::new(); 20];
        let mut all_vals: Vec<f32> = Vec::new();
        for (i, (r, b, _)) in ginfo.iter().enumerate() {
            if !need_rates {
                break;
            }
            if let Some(h) = self.group_heights.get(&i) {
                // The last group is measured border-box (no next top, no
                // trailing margin) and trailing blanks collapse their
                // margins (26 vs 58 mid-doc): neither is a pitch sample,
                // feeding them in would bias the shared rates.
                if i + 1 >= g && g > 1 {
                    continue;
                }
                let v = (*h / (*r as f32).max(1.0)).clamp(8.0, 96.0);
                kind_vals[*b as usize].push(v);
                all_vals.push(v);
            }
        }
        // Fallback chain: bucket median -> global median -> pitch default.
        // `EST_LINE_H` is the border-box-era row height and no longer a
        // valid pitch fallback (it misses ~12px of margins per group).
        let global_rate = if all_vals.is_empty() {
            EST_PITCH_H
        } else {
            median(&mut all_vals).clamp(8.0, 96.0)
        };
        let mut kind_rate = [global_rate; 20];
        for k in 0..20 {
            if kind_vals[k].len() >= 4 {
                kind_rate[k] = median(&mut kind_vals[k]).clamp(8.0, 96.0);
            }
        }
        // Trailing-blank prior: the last two groups' blanks render
        // without block margins (measured 26 = line height vs 38/58
        // mid-doc pitch). Estimating them at pitch rates injects ~32px
        // per group of one-time settling jump on first bottom arrival.
        let is_trailing_blank = |i: usize| -> bool {
            if i + 2 < g {
                return false;
            }
            matches!(ginfo.get(i).map(|(_, b, _)| *b), Some(10..=19))
        };
        // Reuse the previous prefix sum when nothing that feeds it changed
        // (an idle/blink frame, or a scroll that did not move the window).
        // The scan covers every group, so skipping it is what keeps the frame
        // cost independent of document size. `old_prefix` was `mem::take`n
        // above, so it is ours to reuse or drop.
        // `prefix` is the freshly computed sum; `old_prefix` is last frame's
        // (used by the anchor compensation to detect drift).
        let mut prefix = Vec::with_capacity(g + 1);
        if need_rates {
            prefix.clear();
            prefix.push(0.0f32);
            for (i, (rows, b, _)) in ginfo.iter().enumerate() {
                let h = self.group_heights.get(&i).copied().unwrap_or_else(|| {
                    if is_trailing_blank(i) {
                        (*rows as f32) * EST_LINE_H
                    } else {
                        (*rows as f32) * kind_rate[*b as usize]
                    }
                });
                prefix.push(prefix[i] + h);
            }
            self.prefix_dirty = false;
        } else {
            // Unchanged inputs: last frame's sum is still exact. Take the
            // buffer instead of copying all groups (the anchor compensation
            // below only runs when the prefix was rebuilt).
            prefix = std::mem::take(&mut old_prefix);
        }
        // Viewport window in content pixels (scroll-anchored).
        let vp_h = f32::from(vp.size.height);
        let mut off_y = -f32::from(self.scroll.offset().y);
        // 锚定补偿：锚点取旧空间下视口顶部 group（不是窗口顶部，也不是
        // 内容末端——两者都会把锚点下方新实测 group 的修正漏成视口位移），
        // 组内按比例跟随；视口下方（含底部）的修正由底部占位吸收，视口内容
        // 保持不动，用户滚轮位移被完整保留。
        if need_rates && !text_changed && !want_caret && vp_h > 0.0 && old_same_shape {
            // First group whose *end* is past the viewport top: binary search
            // instead of a linear scan (O(log g) per frame).
            let k = old_prefix.partition_point(|&p| p <= off_y);
            let a = k.saturating_sub(1).min(g - 1);
            let h_old = (old_prefix[a + 1] - old_prefix[a]).max(1.0);
            let frac = ((off_y - old_prefix[a]) / h_old).clamp(0.0, 1.0);
            let h_new = (prefix[a + 1] - prefix[a]).max(1.0);
            let want = prefix[a] + frac * h_new;
            if (want - off_y).abs() > 0.01 && (want - off_y).abs() < 4000.0 {
                let cur = self.scroll.offset();
                self.scroll.set_offset(gpui::point(cur.x, -px(want)));
                off_y = want;
            }
        }
        let (mut lo, mut hi) = if vp_h <= 0.0 {
            (0, FIRST_WINDOW_GROUPS.min(g - 1))
        } else {
            // lo0: first group ending past the viewport top.
            let lo0 = prefix
                .partition_point(|&p| p <= off_y)
                .saturating_sub(1)
                .min(g - 1);
            // hi0: last group starting before the viewport bottom.
            let hi0 = prefix
                .partition_point(|&p| p < off_y + vp_h)
                .saturating_sub(1)
                .min(g - 1);
            (
                lo0.saturating_sub(OVERSCAN_GROUPS),
                (hi0 + OVERSCAN_GROUPS).min(g - 1),
            )
        };
        // 窗口迟滞：小幅滚动复用上帧窗口（overscan 覆盖视口），避免 lo/hi
        // 逐 group 步进带动顶部占位跳变；该跳变是底部回滚上下抖动的直接观感。
        if !text_changed
            && !want_caret
            && old_same_shape
            && let Some((olo, ohi)) = old_window
            && ohi < g
            && olo <= ohi
            && lo.abs_diff(olo) <= WIN_HYST_GROUPS
            && hi.abs_diff(ohi) <= WIN_HYST_GROUPS
            && prefix[olo] <= off_y + 1.0
            && off_y + vp_h <= prefix[ohi + 1] + 1.0
        {
            lo = olo;
            hi = ohi;
        }
        // Caret edits/moves must land inside the window: the caret row has to
        // be *built* so the scroll logic can measure and reveal it (and so the
        // caret paints). `ginfo` is ordered by line range, so the containing
        // group is a binary search (the old linear scan ran every caret frame).
        if want_caret {
            let gc = match ginfo.binary_search_by(|(_, _, (a, b))| {
                if cursor_line < *a {
                    std::cmp::Ordering::Greater
                } else if cursor_line > *b {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            }) {
                Ok(i) => i,
                Err(_) => g - 1,
            };
            if gc < lo || gc > hi {
                lo = gc.saturating_sub(OVERSCAN_GROUPS);
                hi = (gc + OVERSCAN_GROUPS + 64).min(g - 1);
            }
        }
        self.virt_prefix = prefix;
        // `virt_group_lines` mirrors the cached geometry's line ranges; only
        // copy it when the geometry changed (otherwise the existing copy is
        // already exact, and this loop is O(groups) per frame).
        if self.prefix_dirty || self.virt_group_lines.len() != g {
            self.virt_group_lines.clear();
            self.virt_group_lines
                .extend(ginfo.iter().map(|(_, _, lr)| *lr));
        }
        self.virt_lo = lo;
        self.virt_hi = hi;
        self.virt_top_off = usize::from(lo > 0);
        self.last_window = Some((lo, hi));
        self.prune_group_heights(lo, hi);
        let total = self.virt_prefix[g];
        Some((
            lo,
            hi,
            self.virt_prefix[lo],
            total - self.virt_prefix[hi + 1],
        ))
    }

    /// Whether the caret's own row is already inside the viewport.
    ///
    /// Uses [`Self::caret_row_rect`] — the rect recorded by the **previous**
    /// frame's paint. `row_layouts` cannot be consulted here: it is cleared at
    /// the top of `render` and only repopulated during paint, i.e. after this
    /// decision is made, so looking it up always returned `None` and the
    /// caller's "already visible → do not scroll" fast path never engaged.
    ///
    /// The rect is accepted whenever it describes the **same caret line**,
    /// including after an edit changed the text version. Requiring a matching
    /// version was a mistake: it invalidated the rect on every single keystroke,
    /// so typing in a tall container re-armed the element-level scroll and
    /// jumped to the container's top edge on each character — the same
    /// jump-to-header bug as clicking, just triggered by the keyboard. The
    /// rect being one frame old is fine, because staleness is exactly what
    /// [`Self::correct_caret_scroll`] is for: it re-measures the caret row from
    /// the freshly painted layout and nudges by the minimal amount, so an edit
    /// that genuinely reflowed the row still ends up visible. Suppressing the
    /// element-level scroll only ever removes the *gross* jump; the precise
    /// correction still runs.
    ///
    /// `None` when no rect has been recorded yet, or when it describes a
    /// different caret line — a cursor move (arrow keys, Enter, a long jump)
    /// genuinely needs the element-level scroll to reach the new row.
    fn caret_row_in_view(&self) -> Option<bool> {
        let (line, _version, doc_top, doc_bottom) = self.caret_row_rect?;
        if line != self.buffer.cursor().line {
            return None;
        }
        let vp_h = f32::from(self.scroll.bounds().size.height);
        if vp_h <= 0.0 {
            return None;
        }
        let vp_top = -f32::from(self.scroll.offset().y);
        let vp_bottom = vp_top + vp_h;
        Some(doc_top >= vp_top - 1.0 && doc_bottom <= vp_bottom + 1.0)
    }

    /// Re-measure the caret row after the frame's layout and correct the scroll
    /// if it ended up outside the viewport.
    ///
    /// This is the row-precise half of the caret scroll (see the call site in
    /// `render`): the element-level scroll can only align a whole container, so
    /// a caret on a late row of a tall table/code card would be left off-screen.
    /// Here the container's measured child bounds are available, so the caret
    /// row's own rect can be derived and the view nudged by the smallest amount.
    ///
    /// Bounded to [`CARET_SCROLL_CORRECTION_PASSES`] frames, one pass each:
    /// moving the scroll changes the row's rect, so a second pass in the same
    /// frame would compute from stale geometry. Re-arming per frame lets the
    /// layout settle (a table toolbar appearing above the grid changes its
    /// height) while keeping each decision exact.
    fn schedule_caret_scroll_correction(&mut self, cx: &mut Context<Self>) {
        // Budget is per scroll request, re-armed by `scroll_to_cursor`; without
        // this the re-arm would loop for as long as the row stayed off-screen.
        if self.caret_scroll_passes == 0 {
            return;
        }
        self.caret_scroll_passes -= 1;
        let weak = cx.entity().downgrade();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |view, cx| {
                if !view.scroll_to_cursor {
                    return;
                }
                if view.correct_caret_scroll() {
                    view.schedule_caret_scroll_correction(cx);
                }
            });
        });
    }

    /// One correction pass over the freshly measured caret row.
    ///
    /// Returns `true` when another pass (next frame) could help.
    fn correct_caret_scroll(&mut self) -> bool {
        let line = self.buffer.cursor().line;
        let vp = self.scroll.bounds();
        let vp_h = f32::from(vp.size.height);
        if vp_h <= 0.0 {
            return false;
        }
        // The caret row's rect, in the same space the scroll handle uses:
        // derive it from the row's layout (recorded during paint, which ran
        // with the *current* offset) rather than from stale element bounds.
        let Some(info) = self.row_layouts.get(&line) else {
            return false;
        };
        let (row_top, row_bottom) = (info.doc_top, info.doc_bottom);
        let vp_top = -f32::from(self.scroll.offset().y);
        let vp_bottom = vp_top + vp_h;
        let row_h = (row_bottom - row_top).max(1.0);
        let target_top = if self.typewriter_mode {
            (row_top - (vp_h - row_h) / 2.0).max(0.0)
        } else if row_h >= vp_h || row_top < vp_top {
            row_top
        } else if row_bottom > vp_bottom {
            row_bottom - vp_h
        } else {
            self.scroll_to_cursor = false;
            return false; // Already fully visible: never scroll.
        };
        let want = -target_top;
        let cur = self.scroll.offset();
        if (f32::from(cur.y) - want).abs() <= 0.5 {
            self.scroll_to_cursor = false;
            return false;
        }
        self.scroll.set_offset(gpui::point(cur.x, px(want)));
        true
    }

    /// 滚动窗口化：只保留当前窗口 `lo..=hi` ± 余量内的实测高度，其余淘汰。
    /// 淘汰的 group 读取时回退到估算（`prefix` 与速率采样都用 `unwrap_or_else`
    /// 估算兜底），下一帧进入窗口时实测自修正；因此保留内存从「随滚动遍历
    /// 整个大文档持续增长」变为与文档规模无关的常数窗口（M3）。
    fn prune_group_heights(&mut self, lo: usize, hi: usize) {
        let before = self.group_heights.len();
        self.group_heights.retain(|&gi, _| {
            hi < lo
                || (gi >= lo.saturating_sub(GROUP_HEIGHT_KEEP_MARGIN)
                    && gi <= hi + GROUP_HEIGHT_KEEP_MARGIN)
        });
        if self.group_heights.len() != before {
            self.prefix_dirty = true;
        }
    }
}

/// 代码 / mermaid 卡片左上角胶囊的基础样式（mermaid「预览 | 源码」等 tab 与
/// 语言徽章共用同一套数值：10px 字号、600 字重、14px 行高、圆角 5、上下 2
/// 左右 9 内边距）。
///
/// 调用方补颜色与交互：tab 挂 `cursor_pointer`/`on_click`，语言徽章只复用
/// 样式、不可点击。
fn card_pill(bg: Hsla, fg: Hsla) -> gpui::Div {
    div()
        .px(px(9.0))
        .py(px(2.0))
        .rounded(px(5.0))
        .bg(bg)
        .text_size(px(10.0))
        .line_height(px(14.0))
        .font_weight(gpui::FontWeight(600.))
        .text_color(fg)
}

impl Render for LiveMarkdownView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme_shared();
        let ui = theme.ui;
        let editor_bg = cx.theme().editor_background();
        let editor_surface = cx.theme().editor_surface(1.06);
        let editor_hover = cx.theme().editor_surface(1.08);
        let editor_float = cx.theme().editor_surface(1.10);
        let is_dark = theme.appearance.is_dark();
        let style = MarkdownStyle::themed(window, cx);
        let colors = LiveColors::resolve(&style, &theme);
        let focused = self.focus.is_focused(window);
        let cursor = self.buffer.cursor();
        let selection = self.buffer.selection().map(|(mut s, mut e)| {
            if e < s {
                std::mem::swap(&mut s, &mut e);
            }
            (s, e)
        });

        // 选区格式工具栏位置：用上一帧 `row_layouts` 的文本排版算选区起点/
        // 终点的窗口坐标；选区变化时额外补一帧，让下一帧用刚布局完的新
        // 坐标修正（只补一帧，不形成渲染循环）。
        let sel_key = selection.map(|(s, e)| (self.buffer.text_version(), s, e));
        if self.selection_toolbar_seen != sel_key {
            self.selection_toolbar_seen = sel_key;
            if sel_key.is_some() {
                let view_id = cx.entity_id();
                window.on_next_frame(move |_, cx| cx.notify(view_id));
            }
        }
        let selection_toolbar_pos = selection.and_then(|(s, e)| {
            if !focused
                || self.read_only
                || !self.selection_toolbar_enabled
                || s.line != e.line
                || self.planned_version != self.buffer.text_version()
                || self.cursor_in_table()
            {
                return None;
            }
            let info = self.row_layouts.get(&s.line)?;
            let row = self.planned.iter().find(|r| r.line == s.line)?;
            let text = self.buffer.line(s.line)?;
            let chars = text.chars().count();
            let b0 = byte_for_col(text, s.col.min(chars));
            let b1 = byte_for_col(text, e.col.min(chars));
            let v0 = vis_for_src(&row.plan.segs, b0).min(info.text_len);
            let v1 = vis_for_src(&row.plan.segs, b1).min(info.text_len);
            let p0 = info.layout.position_for_index(v0)?;
            let p1 = info.layout.position_for_index(v1).unwrap_or(p0);
            let same_row = f32::from(p0.y) == f32::from(p1.y);
            let x = if same_row {
                (f32::from(p0.x) + f32::from(p1.x)) / 2.0
            } else {
                f32::from(p0.x) + 24.0
            };
            // 优先放在选区首行上方 6px；但若选区贴近内容视口顶部（滚动后
            // 常见），上方空间会被标签栏/工具栏标题区占掉——浮层会盖住 Tab
            // 的关闭按钮导致点不到 x。此时改放到选区下方 6px；工具栏总高约
            // 30px，这里按 34px 留余量。
            let vp_top = f32::from(self.scroll.bounds().top());
            let above_y = f32::from(p0.y) - 6.0;
            let line_h = f32::from(info.layout.line_height()).max(1.0);
            if above_y >= vp_top + 34.0 {
                Some((gpui::point(px(x), px(above_y)), gpui::Anchor::BottomCenter))
            } else {
                Some((
                    gpui::point(px(x), px(f32::from(p0.y) + line_h + 6.0)),
                    gpui::Anchor::TopCenter,
                ))
            }
        });

        // Slash `/` 语法块补全浮层位置：锚定在 `/` 所在行的字符起点下方
        // （接近视口底部时自动翻转到上方），使用上一帧 `row_layouts` 的窗口坐标；
        // 首次输入 `/`（如空行变非空行）时补一帧，确保坐标基于最新排版。
        let active_slash = if focused && !self.read_only {
            self.slash_menu()
        } else {
            None
        };
        let slash_key = active_slash
            .as_ref()
            .map(|_| (self.buffer.text_version(), cursor.line));
        if self.slash_menu_seen != slash_key {
            self.slash_menu_seen = slash_key;
            if slash_key.is_some() {
                let view_id = cx.entity_id();
                window.on_next_frame(move |_, cx| cx.notify(view_id));
            }
        }
        let slash_menu_pos = active_slash.as_ref().and_then(|(_, items)| {
            let info = self.row_layouts.get(&cursor.line)?;
            let text = self.buffer.line(cursor.line)?;
            let slash_byte = text.find('/').unwrap_or(0);
            let vis = if self.planned_version == self.buffer.text_version() {
                self.planned
                    .iter()
                    .find(|r| r.line == cursor.line)
                    .map(|row| vis_for_src(&row.plan.segs, slash_byte))
                    .unwrap_or(slash_byte)
                    .min(info.text_len)
            } else {
                slash_byte.min(info.text_len)
            };
            let p = info
                .layout
                .position_for_index(vis)
                .or_else(|| info.layout.position_for_index(0))?;
            let line_h = f32::from(info.layout.line_height()).max(1.0);
            let vp = self.scroll.bounds();
            if f32::from(p.y) + line_h < f32::from(vp.top())
                || f32::from(p.y) > f32::from(vp.bottom())
            {
                return None;
            }
            let below_y = f32::from(p.y) + line_h + 4.0;
            let above_y = f32::from(p.y) - 4.0;
            let est_h = (items.len() as f32 * 28.0 + 10.0).min(300.0);
            let space_below = f32::from(vp.bottom()) - below_y;
            let space_above = above_y - f32::from(vp.top());
            if space_below >= est_h || space_below >= space_above {
                Some((gpui::point(p.x, px(below_y)), gpui::Anchor::TopLeft))
            } else {
                Some((gpui::point(p.x, px(above_y)), gpui::Anchor::BottomLeft))
            }
        });

        // 链接/图片/锚点路径补全浮层位置：与 Slash 浮层一致，锚定在触发区间起点
        // （`(` 或 `#` 后）下方 4px，贴近视口底部时自动翻转到上方。
        let active_suggest = if focused && !self.read_only {
            self.suggest_menu()
        } else {
            None
        };
        let suggest_key = active_suggest
            .as_ref()
            .map(|_| (self.buffer.text_version(), cursor.line));
        if self.suggest_menu_seen != suggest_key {
            self.suggest_menu_seen = suggest_key;
            if suggest_key.is_some() {
                let view_id = cx.entity_id();
                window.on_next_frame(move |_, cx| cx.notify(view_id));
            }
        }
        let suggest_menu_pos = active_suggest.as_ref().and_then(|(ctx, items)| {
            let info = self.row_layouts.get(&cursor.line)?;
            let text = self.buffer.line(cursor.line)?;
            let chars = text.chars().count();
            let anchor_byte = byte_for_col(text, ctx.start.min(chars));
            let vis = if self.planned_version == self.buffer.text_version() {
                self.planned
                    .iter()
                    .find(|r| r.line == cursor.line)
                    .map(|row| vis_for_src(&row.plan.segs, anchor_byte))
                    .unwrap_or(anchor_byte)
                    .min(info.text_len)
            } else {
                anchor_byte.min(info.text_len)
            };
            let p = info
                .layout
                .position_for_index(vis)
                .or_else(|| info.layout.position_for_index(0))?;
            let line_h = f32::from(info.layout.line_height()).max(1.0);
            let vp = self.scroll.bounds();
            if f32::from(p.y) + line_h < f32::from(vp.top())
                || f32::from(p.y) > f32::from(vp.bottom())
            {
                return None;
            }
            let below_y = f32::from(p.y) + line_h + 4.0;
            let above_y = f32::from(p.y) - 4.0;
            let est_h = (items.len() as f32 * 28.0 + 10.0).min(280.0);
            let space_below = f32::from(vp.bottom()) - below_y;
            let space_above = above_y - f32::from(vp.top());
            if space_below >= est_h || space_below >= space_above {
                Some((gpui::point(p.x, px(below_y)), gpui::Anchor::TopLeft))
            } else {
                Some((gpui::point(p.x, px(above_y)), gpui::Anchor::BottomLeft))
            }
        });

        // 光标所在表格是否离内容视口顶部太近：工具栏浮在表格上方（top:-30）
        // 会被滚动视口裁剪/点不到，此时改为叠在表格上沿内侧（top:2），
        // 两种位置都不改变表格的文档流布局（Winc 同样的「上方放不下就贴边
        // 覆盖」策略）。
        let table_toolbar_inside = if let Some(gi) = self
            .planned_geometry
            .group_of_row
            .get(cursor.line)
            .copied()
            .map(|g| g as usize)
            && self.planned_geometry.group_is_table(gi)
            && let Some((a, _)) = self.planned_geometry.group_row_bounds(gi)
        {
            let top_line = self.planned.get(a).map(|r| r.line).unwrap_or(a);
            self.row_layouts
                .get(&top_line)
                .or_else(|| self.row_layouts.get(&cursor.line))
                .and_then(|info| info.layout.position_for_index(0))
                .is_some_and(|p| {
                    f32::from(p.y) - 8.0 < f32::from(self.content_viewport_bounds().top()) + 32.0
                })
        } else {
            false
        };

        // Highlight colors are baked into cached runs; a theme/base-style
        // change (appearance switch, font size change) must invalidate them.
        let hl_key = style_fingerprint(&style, is_dark);
        if self.hl_style_key != hl_key {
            self.hl_style_key = hl_key;
            self.hl.clear();
            self.group_heights.clear();
            self.prefix_dirty = true;
            self.geometry_revision = self.geometry_revision.wrapping_add(1);
        }

        // Blink management (Zed BlinkManager parity): enable on focus+active,
        // disable otherwise. `enable` is idempotent; `disable` is guarded by
        // `blink_on` so unfocused frames don't notify-loop.
        let window_active = window.is_window_active();
        self.ensure_activation_observer(window, cx);
        let want_blink = focused && window_active && !self.read_only;
        if want_blink && !self.blink_on {
            self.blink.update(cx, |b, cx| b.enable(cx));
            self.blink_on = true;
        } else if !want_blink && self.blink_on {
            self.blink.update(cx, |b, cx| b.disable(cx));
            self.blink_on = false;
        }
        let show_caret = self.should_paint_caret(window, cx);
        let caret_opacity = self.caret_opacity(window, cx);
        let cursor_shape = self.effective_cursor_shape();
        // 闪烁淡入淡出窗口内需要连续帧（与光标动画同一套「按需续帧」约定：
        // 相位中间 `needs_repaint()` 为 false，静止即停、不空转）。
        if self.blink.read(cx).needs_repaint() {
            let view_id = cx.entity_id();
            window.on_next_frame(move |_, cx| cx.notify(view_id));
        }
        // 光标动画的**名义**度量：一律用基础正文视觉光标高，与行类型无关。
        // 标题/代码/表格行的真实行高各不相同，若把本行实际行高当动画度量，
        // 跨块移动会被误判成「布局变化」而瞬移（动画退化成跳变）。
        let base_font_size = style.base_text_style.font_size.to_pixels(window.rem_size());
        let body_line_height = window.pixel_snap(style.paragraph_line_height_px);
        let (base_caret_h, base_caret_y_offset) =
            visual_caret_metrics(base_font_size, body_line_height);
        let caret_metric_height = window.pixel_snap(base_caret_h);
        let base_caret_y_offset = window.pixel_snap(base_caret_y_offset);
        // 文档级宽度：本帧全宽（所有行脱离 780px 窄栏）。逐块「全宽」按钮在
        // 此状态下隐藏（见 mermaid 卡片 / 表格工具栏）。
        let wide_doc = self.wide_doc;

        // Fresh per-frame hit geometry (LiveLine::paint repopulates).
        self.row_layouts.clear();
        self.row_hits.clear();
        self.cell_hits.clear();
        self.row_targets.clear();
        // 本帧的输入法处理器与鼠标分发器注册权（LiveLine::paint 认领）。
        self.input_registered = false;
        self.mouse_registered = false;

        // Plan rows (cached on version+cursor+selection+focus). `Rc` clone:
        // no per-frame deep copy of the document's planned rows.
        let rows: Rc<Vec<Rc<PlannedRow>>> = self.planned_rows(focused);
        let last_line = rows.len().saturating_sub(1);
        let footnote_numbers = footnote_number_map(&rows, &self.buffer);
        let heading_numbers: HashMap<usize, String> = if self.heading_numbers {
            heading_number_map(&outline_entries(rows.as_slice()))
        } else {
            HashMap::new()
        };
        let entity = cx.entity();

        // ---- geometry (cached by text version; NOT rebuilt per frame) -----
        // Grouping, calibration buckets, ordered-list numbers and the mermaid
        // block list are pure functions of the text, so a scroll-only frame or
        // blink tick must not recompute them. `group_of_row` also makes the
        // visibility test O(1) instead of an O(rows) bitmap rebuild.
        let geometry: Rc<PlanGeometry> = self.planned_geometry.clone();
        let ginfo = &geometry.ginfo;

        // Row virtualization window, computed BEFORE per-row paint so
        // `code_runs` / `find_marks` / `paints` / `display_numbers` only pay
        // for the viewport (+ overscan). Small docs render everything.
        let text_version = self.buffer.text_version();
        let want_caret = self.scroll_to_cursor;
        let vw = self.virtual_window(
            ginfo,
            rows.len(),
            cursor.line,
            text_version,
            self.geometry_revision,
            want_caret,
        );
        let virtualized = vw.is_some();
        let (v_lo, v_hi, v_top_px, v_bot_px) =
            vw.unwrap_or((0, ginfo.len().saturating_sub(1), 0.0, 0.0));
        // Visibility is a group-membership test (O(1) per row) — no per-frame
        // `vec![false; rows.len()]` and no `position()` scan for the caret row.
        let is_visible = |pi: usize| -> bool {
            if !virtualized {
                return true;
            }
            geometry.row_in_window(pi, v_lo, v_hi)
        };
        // The caret's row must paint even when it sits just outside the window
        // (it is the scroll target and carries the caret).
        // `planned` has exactly one row per source line, in document order
        // (`plan_range` pushes `PlannedRow { line: i, .. }` for every `i`), so
        // the cursor's row index *is* its source line. Scanning all rows with
        // `position()` here made every caret frame O(document).
        let caret_row: Option<usize> = if virtualized && cursor.line < rows.len() {
            Some(cursor.line)
        } else {
            None
        };
        let row_visible = |pi: usize| -> bool { is_visible(pi) || caret_row == Some(pi) };

        // ---- per-row paint (runs + selection + caret) --------------------
        // (`row.plan` already carries callout tag-stripping from
        // `planned_rows`, shared with hit-testing.)
        //
        // Code rows highlight as whole blocks (one tree-sitter parse per
        // fence, split per line) so multi-line constructs keep their spans;
        // pre-compute the per-line runs here, keyed by source line.
        //
        // Only window groups are walked: off-screen fences skip tree-sitter
        // entirely, and the walk itself no longer touches every row.
        let mut code_runs: std::collections::HashMap<usize, Vec<TextRun>> =
            std::collections::HashMap::new();
        for gi in v_lo..=v_hi {
            let Some((code, lang)) = geometry.group_fence(gi) else {
                continue;
            };
            let base = row_base_style(&rows[code[0]].plan, &style);
            let src_lines: Vec<&str> = code
                .iter()
                .map(|pi| self.buffer.line(rows[*pi].line).unwrap_or(""))
                .collect();
            let per_line = self.hl.runs_for_block(lang, &src_lines, &base, &theme);
            for (pi, runs) in code.iter().copied().zip(per_line) {
                if is_visible(pi) {
                    code_runs.insert(rows[pi].line, runs);
                }
            }
        }
        // Find highlights: byte ranges → source lines → visible cols
        // (multi-line matches split per row, hidden-marker spans dropped).
        let find_marks: HashMap<usize, Vec<(usize, usize, bool)>> = {
            let mut marks: HashMap<usize, Vec<(usize, usize, bool)>> = HashMap::new();
            let search = self.search_panel.as_ref().map(|p| p.read(cx));
            if let Some(matcher) = search.as_ref().and_then(|p| p.matcher()) {
                // Borrow the matcher's ranges instead of cloning the whole
                // match list on every frame while the find panel is open.
                let match_ranges = matcher.match_ranges();
                let current = matcher.current_ix();
                if !match_ranges.is_empty() {
                    let row_by_line: HashMap<usize, usize> = rows
                        .iter()
                        .enumerate()
                        .filter(|(pi, _)| row_visible(*pi))
                        .map(|(pi, r)| (r.line, pi))
                        .collect();
                    let lines = self.buffer.lines();
                    for (ix, range) in match_ranges.iter().enumerate() {
                        // O(log lines) offset → Pos instead of a linear scan per
                        // match (was O(matches × lines) per frame with the find
                        // panel open — the worst hidden hotspot on large docs).
                        let start = self.buffer.pos_of_offset(range.start);
                        let end = self.buffer.pos_of_offset(range.end);
                        for line in start.line..=end.line {
                            let Some(src) = lines.get(line) else {
                                continue;
                            };
                            let bs = if line == start.line {
                                byte_for_col(src, start.col)
                            } else {
                                0
                            };
                            let be = if line == end.line {
                                byte_for_col(src, end.col)
                            } else {
                                src.len()
                            };
                            if bs >= be {
                                continue;
                            }
                            let Some(pi) = row_by_line.get(&line) else {
                                continue;
                            };
                            if virtualized && !is_visible(*pi) {
                                continue;
                            }
                            let segs = &rows[*pi].plan.segs;
                            let (vs, ve) = (vis_for_src(segs, bs), vis_for_src(segs, be));
                            if vs < ve {
                                marks.entry(line).or_default().push((vs, ve, ix == current));
                            }
                        }
                    }
                }
            }
            marks
        };
        // Only viewport rows pay for runs/selection/caret shaping;
        // off-screen rows are skipped entirely (no per-row clones). The loop
        // walks the window's row range instead of every row in the document.
        let mut paints: HashMap<usize, RowPaint> = HashMap::new();
        let paint_rows: (usize, usize) = geometry
            .window_rows(v_lo, v_hi)
            .unwrap_or((0, rows.len().saturating_sub(1)));
        for pi in paint_rows.0..=paint_rows.1.min(rows.len().saturating_sub(1)) {
            let row = &rows[pi];
            if virtualized && !row_visible(pi) {
                continue;
            }
            let plan = &row.plan;
            let base = row_base_style(plan, &style);
            let mut runs = if let Some(block_runs) = code_runs.remove(&row.line) {
                block_runs
            } else {
                runs_for_row(plan, &base, &colors, &style, &self.hl, &theme)
            };
            if plan.revealed {
                match plan.kind {
                    RowKind::Math => {
                        runs = latex_source_runs(&plan.visible, &base, &colors);
                    }
                    RowKind::MathDelim { .. } => {
                        let mut dim = base.clone();
                        dim.color = colors.dim;
                        runs = vec![dim.to_run(plan.visible.len())];
                    }
                    _ => {}
                }
            }
            if matches!(row.plan.kind, RowKind::Task { checked: true, .. }) {
                runs = apply_task_done(runs, ui.text_muted, ui.text_muted.opacity(0.6));
            }
            // Selection overlay: source cols → bytes → visible bytes.
            let vsel = selection.and_then(|(s, e)| {
                let src_line = self.buffer.line(row.line)?;
                let line_len = src_line.chars().count();
                let (cs, ce, _) = line_selection(s, e, row.line, line_len)?;
                let bs = byte_for_col(src_line, cs);
                let be = byte_for_col(src_line, ce);
                Some((vis_for_src(&plan.segs, bs), vis_for_src(&plan.segs, be)))
            });
            runs = apply_selection(runs, plan.visible.len(), vsel, colors.selection);
            if let Some(marks) = find_marks.get(&row.line) {
                runs = apply_find_marks(
                    runs,
                    plan.visible.len(),
                    marks,
                    colors.find_bg,
                    colors.find_current,
                );
            }
            let caret_vis = if show_caret && cursor.line == row.line {
                let src_line = self.buffer.line(row.line).unwrap_or("");
                Some(vis_for_src(&plan.segs, byte_for_col(src_line, cursor.col)))
            } else {
                None
            };
            // Visual caret height = tight to this row's glyphs (1.25× font
            // size, clamped to line height) and vertically centered in the
            // row's rendered line box.
            let font_size = base.font_size.to_pixels(window.rem_size());
            let row_line_h = window.pixel_snap(
                base.line_height
                    .to_pixels(font_size.into(), window.rem_size()),
            );
            let (raw_caret_h, raw_caret_y_offset) = visual_caret_metrics(font_size, row_line_h);
            let caret_h = window.pixel_snap(raw_caret_h);
            let caret_y_offset = window.pixel_snap(raw_caret_y_offset);
            let (caret_block_width, caret_block_text) = if caret_vis.is_some() {
                let src_line = self.buffer.line(row.line).unwrap_or("");
                let ch = src_line.chars().nth(cursor.col);
                Self::caret_block_for(cursor_shape, ch, &base, font_size, caret_h, window, cx)
            } else {
                (CURSOR_WIDTH, None)
            };
            // Stash paint for the windowed grouping pass below.
            paints.insert(
                pi,
                RowPaint {
                    runs,
                    caret_vis,
                    caret_h,
                    caret_y_offset,
                    caret_block_width,
                    caret_block_text,
                },
            );
        }
        // Ordered display numbers come from the cached geometry (computed
        // once per text version, in document order — counters must see every
        // preceding list item to number correctly). The per-frame cost is a
        // `Vec<Option<u64>>` lookup instead of a scan from line 0.
        let display_numbers = &geometry.display_numbers;
        // `row_els` index of the element containing the caret's source line.
        // Used only as the *fallback* scroll target when the caret row's own
        // rect is unknown (see `scroll_caret_row_into_view`); the precise path
        // never scrolls by element, because that mis-handles tall containers.
        let mut caret_el_ix: Option<usize> = None;
        let mut row_els: Vec<gpui::AnyElement> = Vec::new();
        // 「全宽」块的下标：这些行元素要脱离 780px 阅读窄栏、占满编辑器宽度。
        // 下标是 `row_els` 内的下标，与「滚动列的子元素」一一对应（顶部占位
        // 已经先 push 进 `row_els`，所以下标无需再加偏移）。
        let mut wide_rows: HashSet<usize> = HashSet::new();
        // Table rows get their own full-width wrapper (px_8, or px_4 in
        // full-width document mode) so tables can bleed into the side margins.
        let mut table_rows: HashSet<usize> = HashSet::new();
        // The first row element's LiveLine also carries the dead-zone drag
        // fallback (exactly one handler per frame); the closure consumes
        // the flag so call sites stay unchanged.
        let mut first_row_el = true;
        // `render_line` needs lots of context: build rows inline via closure.
        let mut live_line = |pi: usize,
                             paints: &mut HashMap<usize, RowPaint>,
                             entity: &Entity<Self>,
                             colors: &LiveColors|
         -> LiveLine {
            let drag_fallback = first_row_el;
            first_row_el = false;
            // Each visible row is built exactly once; move its paint data out
            // instead of deep-cloning the run vector into the element (and
            // `LiveLine::request_layout` takes it from there into StyledText).
            let mut paint = paints.remove(&pi).expect("visible row must have paint");
            let plan = &rows[pi].plan;
            LiveLine::new(
                ("live-line", rows[pi].line),
                plan.visible.clone(),
                std::mem::take(&mut paint.runs),
                rows[pi].line,
                entity.clone(),
                matches!(rows[pi].plan.kind, RowKind::Task { .. }),
                paint.caret_vis,
                colors.caret,
                CURSOR_WIDTH,
                paint.caret_h,
            )
            .with_drag_fallback(drag_fallback)
            .with_caret_shape(cursor_shape)
            .with_caret_block(paint.caret_block_width, paint.caret_block_text.take())
            .with_caret_opacity(caret_opacity)
            .with_caret_metric_height(caret_metric_height)
            .with_caret_y_offset(paint.caret_y_offset)
        };

        if virtualized && v_top_px > 0.0 {
            row_els.push(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .h(px(v_top_px))
                    .into_any_element(),
            );
        }

        // ---- mermaid pass1：只对**视口内**的 mermaid 块 ensure 渲染缓存
        // （后台 + 200ms 防抖），随后推进缓存帧。
        //
        // 曾经这里是全量的（含视口外），理由是「回退图按文档序对齐，只扫
        // 视口会在滑动时错位」。但全量的代价极大：一张图的栅格纹理最多
        // 约 16 MB（gpui 还按 2× 放大成面积 4 倍），一篇 16 张图的文档就是
        // 一两百 MB 常驻——用户看到的「打开大 md 内存暴涨、关掉也不回落」
        // 就是它。回退图已改成按**块 id** 对齐（`prev_block_images`），
        // 所以这里可以安全地只扫可见块。
        {
            let mm_colors = MermaidColors::resolve(&theme);
            self.mermaid.begin_frame(mm_colors.fingerprint());
            for block in &geometry.mermaid_blocks {
                if !mermaid_block_in_window(&geometry, block, virtualized.then_some((v_lo, v_hi))) {
                    continue;
                }
                self.mermaid
                    .ensure(block.block_id, &block.source, &mm_colors, cx);
            }
            self.mermaid.end_frame();
        }
        // 横向滚动条（表格 / 图）与纵向滚动条的状态帧：`slot` 记录本帧用到的
        // 块，`end_frame` 淘汰其余（删块后不留垃圾）。
        self.h_scroll.begin_frame();
        let v_state = self
            .v_scroll
            .get_or_insert_with(|| cx.new(|_| ScrollBarState::default()))
            .clone();
        let mut window_counts: Vec<usize> = Vec::new();
        // Virtualized frames only build the window's groups. Walking
        // `0..group_count()` and skipping the rest made every frame O(groups)
        // (≈6.7k iterations at 20k lines) even when the window did not move.
        let group_count = geometry.group_count();
        let (group_lo, group_hi) = if virtualized {
            (
                v_lo.min(group_count),
                v_hi.saturating_add(1).min(group_count),
            )
        } else {
            (0, group_count)
        };
        let fold_ranges = heading_fold_ranges(&rows);
        let hidden_ranges = folded_hidden_ranges(&fold_ranges, &self.folded_headings);
        for gi in group_lo..group_hi {
            if !hidden_ranges.is_empty()
                && let Some(&(_, _, (g_first, _))) = ginfo.get(gi)
                && is_line_folded(&hidden_ranges, g_first)
            {
                window_counts.push(0);
                continue;
            }
            let Some(group) = geometry.group_at(gi) else {
                continue;
            };
            let els_before = row_els.len();
            match group {
                Group::One(pi) => {
                    let pi = *pi;
                    let row = &rows[pi];
                    let is_first = row.line == 0;
                    let is_last = row.line == last_line;
                    // Ordered display numbers sequence like the preview
                    // (windowed; see display_numbers).
                    let display_number = display_numbers.get(pi).copied().flatten();
                    let el: gpui::AnyElement = match &row.plan.kind {
                        RowKind::Blank => {
                            // Blanks have no text hitbox: explicit click moves
                            // the cursor here. The cursor line also paints the
                            // caret inside an (empty) LiveLine.
                            let line = row.line;
                            // 空行收紧到约 0.65× 正文行高（不小于视觉光标高），配合段落
                            // `my_1` 使标准 `\n\n` 分段总间距落在 ~24px 左右而非 50px。
                            let blank_h = window
                                .pixel_snap((body_line_height * 0.65).max(caret_metric_height));
                            let blank = div()
                                .id(("live-blank", line))
                                .debug_selector(|| "live-blank-row".into())
                                .w_full()
                                .h(blank_h)
                                // The scroll column is a fixed-height flex
                                // container: without shrink-0 a blank row's
                                // fixed 26px collapses to 0 on any doc taller
                                // than the viewport (unclickable + caret
                                // overlap). Every row element needs this.
                                .flex_shrink_0()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _e, window, cx| {
                                        window.focus(&this.focus, cx);
                                        // Col clamps to the line end, like
                                        // guise's hit() (whitespace-only
                                        // lines land at their end, not col 0).
                                        this.edit_no_scroll(cx, |m| {
                                            m.move_to(line, usize::MAX, false)
                                        });
                                        cx.notify();
                                        cx.stop_propagation();
                                    }),
                                );
                            if paints.get(&pi).is_some_and(|p| p.caret_vis.is_some()) {
                                blank
                                    .child(live_line(pi, &mut paints, &entity, &colors))
                                    .into_any_element()
                            } else {
                                blank.into_any_element()
                            }
                        }
                        RowKind::Rule => {
                            let base_font = f32::from(style.base_font_size_px);
                            let rule_h = MarkdownStyle::rule_thickness(base_font);
                            let rule_margin = MarkdownStyle::rule_spacing(base_font);
                            if row.plan.revealed {
                                let mut d = div()
                                    .h(px(rule_h))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .child(live_line(pi, &mut paints, &entity, &colors));
                                if !is_first {
                                    d = d.mt(px(rule_margin));
                                }
                                if !is_last {
                                    d = d.mb(px(rule_margin));
                                }
                                d.into_any_element()
                            } else {
                                // Winc §Rule: `0.25 × body` thick bar, outer
                                // margins `1.5 × body`, border color (square
                                // ends, full body width).
                                let line = row.line;
                                let mut d = div()
                                    .id(("live-rule", line))
                                    .flex_shrink_0()
                                    .h(px(rule_h))
                                    .w_full()
                                    .bg(colors.rule)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _e, window, cx| {
                                            window.focus(&this.focus, cx);
                                            this.edit_no_scroll(cx, |m| {
                                                m.move_to(line, usize::MAX, false)
                                            });
                                            cx.notify();
                                            cx.stop_propagation();
                                        }),
                                    );
                                if !is_first {
                                    d = d.mt(px(rule_margin));
                                }
                                if !is_last {
                                    d = d.mb(px(rule_margin));
                                }
                                d.into_any_element()
                            }
                        }
                        RowKind::Heading(level) => {
                            let level = *level;
                            let mut head = match level {
                                1 => div().mt_7().mb_2().pb_2(),
                                2 => div().mt_6().mb_2().pb_2(),
                                3 => div().mt_5().mb_1(),
                                4 => div().mt_4().mb_1(),
                                _ => div().mt_3().mb_1(),
                            };
                            if is_first {
                                head = head.mt_0();
                            }
                            if is_last {
                                head = head.mb_0();
                            }
                            head = head
                                .relative()
                                .w_full()
                                .flex_shrink_0()
                                .flex()
                                .flex_wrap()
                                .items_start()
                                .group("heading");
                            head.style().refine(&style.heading);
                            if let Some(r) = style
                                .heading_level_styles
                                .get(level as usize - 1)
                                .cloned()
                                .flatten()
                            {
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
                            let h_line = row.line;
                            let end_line = fold_ranges
                                .get(&h_line)
                                .copied()
                                .unwrap_or(h_line + 1);
                            let hidden_count = end_line.saturating_sub(h_line + 1);
                            let is_folded = self.folded_headings.contains(&h_line);
                            if hidden_count > 0 {
                                let mut chevron = div()
                                    .id(("live-heading-fold", h_line))
                                    .absolute()
                                    .left(px(-22.))
                                    .top(px(4.))
                                    .w(px(18.))
                                    .h(px(20.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(4.))
                                    .text_size(px(13.))
                                    .text_color(if is_folded {
                                        colors.accent
                                    } else {
                                        ui.text_muted.opacity(0.65)
                                    })
                                    .cursor_pointer()
                                    .hover(|s| s.bg(ui.tab_hover_background))
                                    .child(if is_folded { "▸" } else { "▾" })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _e, _w, cx| {
                                            this.toggle_heading_fold(h_line, cx);
                                            cx.stop_propagation();
                                        }),
                                    );
                                if !is_folded {
                                    chevron = chevron
                                        .invisible()
                                        .group_hover("heading", |s| s.visible());
                                }
                                head = head.child(chevron);
                            }
                            if let Some(num) = heading_numbers.get(&row.line) {
                                head = head.child(
                                    div()
                                        .flex_shrink_0()
                                        .mr_1()
                                        .text_color(ui.text_muted.opacity(0.75))
                                        .child(format!("{num}")),
                                );
                            }
                            let anchor = div()
                                .ml_2()
                                .flex_shrink_0()
                                .text_size(px(13.))
                                .text_color(ui.text_muted.opacity(0.35))
                                .invisible()
                                .group_hover("heading", |s| s.visible())
                                .child("#")
                                .into_any_element();
                            let src = self.buffer.line(row.line).unwrap_or("");
                            let h_font = f32::from(style.base_font_size_px)
                                * match level {
                                    1 => 1.85,
                                    2 => 1.5,
                                    3 => 1.25,
                                    4 => 1.1,
                                    _ => 1.0,
                                };
                            let use_rich = has_rich_inline_runs(&row.plan)
                                && row.line != cursor.line
                                && !find_marks.contains_key(&row.line)
                                && !selection
                                    .is_some_and(|(s, e)| row.line >= s.line && row.line <= e.line);
                            let inner: gpui::AnyElement = match (!row.plan.revealed)
                                .then(|| parse_image_line_multi(src))
                                .flatten()
                            {
                                Some(images) => self.image_strip(&images, row.line, cx),
                                None if use_rich => render_rich_inline_row(
                                    row,
                                    src,
                                    h_font,
                                    &colors,
                                    theme.ui.error,
                                    &footnote_numbers,
                                    window,
                                    cx,
                                ),
                                None => {
                                    live_line(pi, &mut paints, &entity, &colors).into_any_element()
                                }
                            };
                            head = head.child(div().flex_1().min_w_0().child(inner));
                            if is_folded && hidden_count > 0 {
                                head = head.child(
                                    div()
                                        .id(("live-heading-fold-pill", h_line))
                                        .ml_2()
                                        .px(px(6.))
                                        .py(px(1.))
                                        .flex_shrink_0()
                                        .rounded(px(4.))
                                        .bg(colors.accent.opacity(0.12))
                                        .text_size(px(11.))
                                        .text_color(colors.accent)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(colors.accent.opacity(0.2)))
                                        .child(format!("··· {hidden_count} 行"))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _e, _w, cx| {
                                                this.toggle_heading_fold(h_line, cx);
                                                cx.stop_propagation();
                                            }),
                                        ),
                                );
                            }
                            head.child(anchor).into_any_element()
                        }
                        RowKind::Bullet { cols }
                        | RowKind::Ordered { cols, .. }
                        | RowKind::Task { cols, .. } => {
                            // Preview parity: nesting indent 24px per level,
                            // item row flex/gap/mb/lh, preview-exact gutters.
                            let depth = cols / 2;
                            let indent = px(depth as f32 * 24.0);
                            let gutter: gpui::AnyElement = match &row.plan.kind {
                                RowKind::Task { checked, .. } => {
                                    let checked = *checked;
                                    let line = row.line;
                                    let box_el = if checked {
                                        div()
                                            .size(px(16.))
                                            .rounded(px(4.))
                                            .debug_selector(|| "md-list-task-box".to_string())
                                            .bg(colors.success)
                                            .border_1()
                                            .border_color(colors.success)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                svg()
                                                    .size(px(10.))
                                                    .text_color(gpui::white())
                                                    .path(Icon::Check.path()),
                                            )
                                            .into_any_element()
                                    } else {
                                        div()
                                            .size(px(16.))
                                            .rounded(px(4.))
                                            .debug_selector(|| "md-list-task-box".to_string())
                                            .border_1()
                                            .border_color(ui.text_muted.opacity(0.35))
                                            .bg(gpui::transparent_black())
                                            .into_any_element()
                                    };
                                    div()
                                        .id(("live-task", line))
                                        .w(px(22.))
                                        .h(body_line_height)
                                        .flex()
                                        .items_center()
                                        .flex_shrink_0()
                                        .child(div().child(box_el).on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _e, _w, cx| {
                                                this.toggle_task_at(line, cx);
                                                cx.stop_propagation();
                                            }),
                                        ))
                                        .into_any_element()
                                }
                                RowKind::Ordered { number, .. } => {
                                    let n = display_number.unwrap_or(*number);
                                    div()
                                        .w(px(24.))
                                        .flex()
                                        .justify_end()
                                        .flex_shrink_0()
                                        .text_size(px(
                                            (f32::from(base_font_size) * (14.0 / 15.0)).max(10.0),
                                        ))
                                        .font_weight(gpui::FontWeight(500.))
                                        .pr(px(4.))
                                        .child(format!("{n}."))
                                        .text_color(ui.text_muted)
                                        .into_any_element()
                                }
                                _ => list_bullet(body_line_height, base_font_size, ui.accent)
                                    .into_any_element(),
                            };
                            let mut item = div()
                                .flex()
                                .flex_row()
                                .flex_shrink_0()
                                .items_start()
                                .gap_1()
                                .w_full()
                                .mb_1()
                                .line_height(style.paragraph_line_height_value())
                                .pl(indent);
                            if is_first {
                                item = item.mt_2();
                            }
                            // 图片独占列表项时渲染成卡片（预览同款）；否则
                            // 照常渲染文本行。`- ![](a.png)` 在预览里有图，
                            // 实时编辑不能只画一个 `![](…)` 文本。
                            let src_line = self.buffer.line(row.line).unwrap_or("");
                            let use_rich = has_rich_inline_runs(&row.plan)
                                && row.line != cursor.line
                                && !find_marks.contains_key(&row.line)
                                && !selection
                                    .is_some_and(|(s, e)| row.line >= s.line && row.line <= e.line);
                            let body: gpui::AnyElement = match (!row.plan.revealed)
                                .then(|| parse_image_line_multi(src_line))
                                .flatten()
                            {
                                Some(images) => self.image_strip(&images, row.line, cx),
                                None if use_rich => render_rich_inline_row(
                                    row,
                                    src_line,
                                    f32::from(style.base_font_size_px),
                                    &colors,
                                    theme.ui.error,
                                    &footnote_numbers,
                                    window,
                                    cx,
                                ),
                                None => {
                                    live_line(pi, &mut paints, &entity, &colors).into_any_element()
                                }
                            };
                            item.child(gutter)
                                .child(div().flex_1().w_0().min_w_0().child(body))
                                .into_any_element()
                        }
                        RowKind::Quote { .. } => {
                            // Single quote lines are grouped above; unreachable.
                            div()
                                .flex_shrink_0()
                                .child(live_line(pi, &mut paints, &entity, &colors))
                                .into_any_element()
                        }
                        RowKind::Setext => {
                            // A setext underline (`===`/`---` under a heading
                            // line): the preview consumes it into the heading,
                            // so in rendered mode it is a small gap whose
                            // click targets the line; revealed, it shows the
                            // raw marker for editing.
                            if row.plan.revealed {
                                div()
                                    .flex_shrink_0()
                                    .child(live_line(pi, &mut paints, &entity, &colors))
                                    .into_any_element()
                            } else {
                                let line = row.line;
                                div()
                                    .id(("live-setext", line))
                                    .flex_shrink_0()
                                    .w_full()
                                    .h(px(8.))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _e, window, cx| {
                                            window.focus(&this.focus, cx);
                                            this.edit_no_scroll(cx, |m| {
                                                m.move_to(line, usize::MAX, false)
                                            });
                                            cx.notify();
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .into_any_element()
                            }
                        }
                        RowKind::Math => {
                            // 显示公式：非 reveal 态渲染结构化 TeX 子集排版
                            // （分数/根号/上下标/希腊字母）；光标进入整块时
                            // reveal 显示可编辑源码。
                            if row.plan.revealed {
                                div()
                                    .w_full()
                                    .flex_shrink_0()
                                    .flex()
                                    .justify_center()
                                    .my_2()
                                    .line_height(style.paragraph_line_height_value())
                                    .child(live_line(pi, &mut paints, &entity, &colors))
                                    .into_any_element()
                            } else {
                                let tex = match &row.block {
                                    Block::Math { start, end } => self
                                        .buffer
                                        .line(row.line)
                                        .and_then(|l| l.get(*start..*end))
                                        .unwrap_or(""),
                                    _ => "",
                                };
                                let base_font = f32::from(style.base_font_size_px);
                                let vp_w = {
                                    let w = f32::from(self.scroll.bounds().size.width);
                                    if w > 1.0 {
                                        w
                                    } else {
                                        f32::from(window.viewport_size().width)
                                    }
                                };
                                let avail_w = if self.wide_doc {
                                    (vp_w - 32.0).max(1.0)
                                } else {
                                    (vp_w.min(780.0) - 64.0).max(1.0)
                                };
                                let body = math_formula_el(
                                    tex,
                                    base_font,
                                    avail_w,
                                    &colors,
                                    theme.ui.error,
                                    window,
                                );
                                div()
                                    .w_full()
                                    .flex_shrink_0()
                                    .flex()
                                    .justify_center()
                                    .items_center()
                                    .my(px(base_font * 0.5))
                                    .text_color(colors.text)
                                    .child(body)
                                    .into_any_element()
                            }
                        }
                        RowKind::MathDelim { .. } => {
                            // A hidden `$$` delimiter: revealed it shows the
                            // raw marker; otherwise a small click gap
                            // (Setext parity) that targets the line.
                            if row.plan.revealed {
                                div()
                                    .flex_shrink_0()
                                    .child(live_line(pi, &mut paints, &entity, &colors))
                                    .into_any_element()
                            } else {
                                let line = row.line;
                                div()
                                    .id(("live-math", line))
                                    .flex_shrink_0()
                                    .w_full()
                                    .h(px(8.))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _e, window, cx| {
                                            window.focus(&this.focus, cx);
                                            this.edit_no_scroll(cx, |m| {
                                                m.move_to(line, usize::MAX, false)
                                            });
                                            cx.notify();
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .into_any_element()
                            }
                        }
                        RowKind::Code { .. }
                        | RowKind::Fence { .. }
                        | RowKind::Table
                        | RowKind::FrontMatter
                        | RowKind::Html => {
                            // Ungrouped source-only rows (revealed blocks,
                            // lone fences, frontmatter, html): plain mono lines.
                            div()
                                .flex_shrink_0()
                                .child(live_line(pi, &mut paints, &entity, &colors))
                                .into_any_element()
                        }
                        RowKind::FootnoteDef => {
                            let line = row.line;
                            let label = match &row.block {
                                Block::FootnoteDef {
                                    label_start,
                                    label_end,
                                    ..
                                } => self
                                    .buffer
                                    .line(line)
                                    .and_then(|s| s.get(*label_start..*label_end))
                                    .map(str::to_string)
                                    .unwrap_or_default(),
                                _ => String::new(),
                            };
                            let number = footnote_numbers.get(&inline::norm_label(&label)).copied();
                            let revealed = row.plan.revealed;
                            let body = live_line(pi, &mut paints, &entity, &colors);
                            let mut row_el = div()
                                .id(("live-footnote-def", line))
                                .w_full()
                                .flex_shrink_0()
                                .flex()
                                .items_start()
                                .gap_1()
                                .py(px(2.));
                            if !revealed && let Some(n) = number {
                                row_el = row_el.child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(4.))
                                        .mt(px(2.))
                                        .rounded(px(4.))
                                        .bg(colors.accent.opacity(0.12))
                                        .text_size(px(12.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(colors.accent)
                                        .child(format!("[{n}]")),
                                );
                            }
                            row_el
                                .child(div().flex_1().min_w_0().child(body))
                                .child(
                                    div()
                                        .id(("live-footnote-back", line))
                                        .flex_shrink_0()
                                        .px(px(4.))
                                        .rounded(px(4.))
                                        .text_size(px(13.))
                                        .text_color(colors.accent.opacity(0.8))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(ui.tab_hover_background))
                                        .child("↩")
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _e, window, cx| {
                                                window.focus(&this.focus, cx);
                                                this.jump_to_footnote_ref(&label, cx);
                                                cx.stop_propagation();
                                            }),
                                        ),
                                )
                                .into_any_element()
                        }
                        RowKind::Paragraph => {
                            // Paragraphs are grouped above; unreachable
                            // (kept as a defensive plain row).
                            div()
                                .flex_shrink_0()
                                .child(live_line(pi, &mut paints, &entity, &colors))
                                .into_any_element()
                        }
                    };
                    if row.line == cursor.line {
                        caret_el_ix = Some(row_els.len());
                    }
                    self.row_targets.push((row.line, row.line));
                    row_els.push(el);
                }
                Group::Fence {
                    open,
                    code,
                    close,
                    lang,
                } => {
                    // Only the fence LINES flip the card to source mode (the
                    // cursor sitting on ```). Code lines stay rendered in
                    // the card while editing them — Obsidian behavior — so
                    // clicking into code never un-renders it.
                    //
                    // mermaid 例外（严格 tab-only）：光标停在围栏行**不再**翻
                    // 源码 —— 否则「光标路过」就等于自动显示源码/可编辑，违背
                    // 「只能点『源码』tab 才能编辑」。只保留全文档源码模式
                    //（`Cmd+/`，plan_document 会把所有行 revealed）这条用户显式
                    // 通道。
                    let is_mermaid = lang
                        .as_deref()
                        .is_some_and(|l| l.eq_ignore_ascii_case("mermaid"));
                    let fence_revealed =
                        rows[*open].plan.revealed || close.is_some_and(|c| rows[c].plan.revealed);
                    let revealed = fence_revealed && (!is_mermaid || self.show_source);
                    let block_id = rows[*open].line;
                    if revealed || code.is_empty() {
                        // Source editing mode: mono lines, fences visible.
                        // One horizontal scroll container per block so long
                        // Nowrap lines scroll instead of being clipped
                        // (preview parity: its code card scrolls too).
                        let mut idxs = vec![*open];
                        idxs.extend(code.iter().cloned());
                        idxs.extend(close.iter().cloned());
                        let mut src = div()
                            .id(("live-code-src", block_id))
                            .flex_shrink_0()
                            .overflow_x_scroll();
                        for &pi in &idxs {
                            if rows[pi].line == cursor.line {
                                caret_el_ix = Some(row_els.len());
                            }
                            src = src.child(live_line(pi, &mut paints, &entity, &colors));
                        }
                        let last_idx = *idxs.last().unwrap();
                        self.row_targets
                            .push((rows[*open].line, rows[last_idx].line));
                        row_els.push(src.into_any_element());
                        window_counts.push(row_els.len() - els_before);
                        continue;
                    }
                    // Preview-parity code card (fences hidden, like preview).
                    let is_first = rows[*open].line == 0;
                    let is_last = close.is_some_and(|c| rows[c].line == last_line);
                    // ---- mermaid：预览/源码切换（唯一的状态改变入口） -------
                    let showing_code = is_mermaid && self.mermaid.is_showing_code(block_id);
                    // The mermaid source is cached in the geometry (rebuilt on
                    // text change only) — no per-frame join of the code lines.
                    // Non-mermaid fences never need the joined text unless the
                    // copy button is clicked, so it is built lazily below.
                    let mm_body = if is_mermaid {
                        geometry
                            .mermaid_source(block_id)
                            .map(|src| self.mermaid.body(src))
                    } else {
                        None
                    };
                    // 图模式且真的画出了图 → 卡体画图；其余（回退源码 /
                    // 源码 tab / 渲染中无旧图）都画源码行。
                    let show_image =
                        !showing_code && matches!(&mm_body, Some(MermaidBody::Image { .. }));
                    // 「全宽」：图卡片脱离 780px 窄栏。结构图（flowchart 等）
                    // 在窄栏里被压到 640px 上限，节点文字挤成一团 —— 全宽让图
                    // 用满编辑器宽度（**只缩不放**，见下），横向滚动再兜底超宽图。
                    let wide = self.block_is_wide(block_id);
                    // 缩放：`None` = 没按过 `+`/`−`，按「适配宽度」展示。
                    let zoom = self.mermaid.zoom(block_id);
                    // 百分比标签显示**实际显示**的倍率：没设过显式倍率时，展示
                    // 是「适配宽度」（或阅读态 640 上限），其等效倍率就是标签值，
                    // 否则用户看到的数字会与图的实际大小不符。
                    let zoom_pct = zoom_label(zoom.unwrap_or_else(|| {
                        if show_image {
                            self.mermaid_display_scale(block_id, wide)
                        } else {
                            1.0
                        }
                    }));
                    let (mm_h_state, mm_h_handle) = if show_image {
                        let (s, h) = self.h_scroll.slot(block_id, cx);
                        (Some(s), Some(h))
                    } else {
                        (None, None)
                    };
                    let mut outer = div()
                        .group("live-code")
                        .relative()
                        .w_full()
                        .flex_shrink_0()
                        .rounded(px(8.0))
                        .overflow_hidden();
                    outer.style().refine(&style.code_block);
                    if is_first {
                        outer.style().refine(&gpui::StyleRefinement {
                            margin: gpui::EdgesRefinement {
                                top: Some(gpui::Length::Definite(px(0.).into())),
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                    }
                    if is_last {
                        outer.style().refine(&gpui::StyleRefinement {
                            margin: gpui::EdgesRefinement {
                                bottom: Some(gpui::Length::Definite(px(0.).into())),
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                    }
                    let wrap = !is_mermaid && self.code_wrap_blocks.contains(&block_id);
                    let line_numbers = !is_mermaid && self.code_line_numbers.contains(&block_id);
                    let mut inner = if show_image {
                        // 图体：图片保持自然尺寸，视口装不下时左右滚动查看。
                        // gpui 的滚轮在「只开 x 轴」时会把纵向增量喂给 x 轴，
                        // 所以限制到实际轴（纵向继续冒泡给文档滚动）。
                        div()
                            .id(("live-code-inner", block_id))
                            .debug_selector(|| "live-code-inner".into())
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                    } else if is_mermaid {
                        // mermaid 源码同样限制到 x 轴：纵向滚动不该被卡片截胡。
                        div()
                            .id(("live-code-inner", block_id))
                            .debug_selector(|| "live-code-inner".into())
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .whitespace_nowrap()
                    } else if wrap {
                        // 自动换行：不再开横向滚动，行内文本按可用宽度折行。
                        div()
                            .id(("live-code-inner", block_id))
                            .debug_selector(|| "live-code-inner".into())
                            .w_full()
                            .whitespace_normal()
                    } else {
                        div()
                            .id(("live-code-inner", block_id))
                            .debug_selector(|| "live-code-inner".into())
                            // Preview parity: the read-only card scrolls long
                            // Nowrap lines horizontally instead of clipping them.
                            .overflow_x_scroll()
                            // 与上面两个分支一致：必须限制到 x 轴。gpui 的滚动
                            // 监听在「只开 x 轴且未限制轴」时会把纵向增量喂给 x
                            // 轴；本容器没有横向溢出能力时，这次「消费」什么也
                            // 滚不动，但事件已不再冒泡到文档——于是触控板横向
                            // 滑动（自带 y 分量）会把文档纵向滚走。
                            .restrict_scroll_to_axis()
                            .whitespace_nowrap()
                    };
                    if lang.is_some() {
                        inner = inner.pt(px(24.0));
                    }
                    if let Some(h_handle) = &mm_h_handle {
                        inner = inner.track_scroll(h_handle);
                    }
                    if show_image {
                        if let Some(MermaidBody::Image { image, pending }) = &mm_body {
                            let (nat_w, nat_h) = image.natural_size();
                            // 展示尺寸：
                            // - 有显式缩放 → 自然尺寸 × 倍率（100% = 自然尺寸）；
                            // - 无显式缩放 → 全宽时**适配卡片宽度**（图占据整个
                            //   宽度，既不溢出也不放大到自然尺寸）；否则沿用阅读
                            //   态尺寸（最多 640）。
                            //
                            // 视口宽取滚动句柄的实测值（gpui 在 prepaint 回填，
                            // 与 `max_offset` 同源）：宽度只在窗口 resize 时变，
                            // 一帧滞后看不出来；首帧为 0 → 回退阅读尺寸，下一帧
                            // 收敛。
                            let (dw, dh) = match zoom {
                                Some(z) => zoomed_size((nat_w, nat_h), z),
                                None if wide => match self.mermaid_viewport_w(block_id) {
                                    Some(vp) => image.fit_width(vp),
                                    None => image.display_size(),
                                },
                                None => image.display_size(),
                            };
                            let fig_box = div()
                                .w(px(dw))
                                .h(px(dh))
                                .flex_shrink_0()
                                .child(image.render_element(dw, dh));
                            // 重渲染中：旧图继续显示 + 呼吸提示（不闪回源码）。
                            let fig = if *pending {
                                fig_box
                                    .with_animation(
                                        ("live-mm-pulse", block_id),
                                        Animation::new(Duration::from_millis(1600))
                                            .repeat()
                                            .with_easing(gpui::pulsating_between(0.45, 1.0)),
                                        |el, delta| el.opacity(delta),
                                    )
                                    .into_any_element()
                            } else {
                                fig_box.into_any_element()
                            };
                            // 图比视口窄时居中；比视口宽时 `min_w` 顶开内容宽度
                            //（`justify_center` 在溢出时自然退化为从左开始 ——
                            //  flex 的居中只在有剩余空间时生效），滚动才有意义。
                            inner = inner.child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .min_w(px(dw))
                                    .justify_center()
                                    .child(fig),
                            );
                        }
                    } else if line_numbers || wrap {
                        let digits = code.len().max(1).to_string().len();
                        let gutter_w = digits as f32 * 7.5 + 16.0;
                        for (li, pi) in code.iter().enumerate() {
                            let code_el = live_line(*pi, &mut paints, &entity, &colors);
                            if line_numbers {
                                let line_box = if wrap {
                                    div().flex_1().min_w_0().whitespace_normal().child(code_el)
                                } else {
                                    div().flex_shrink_0().whitespace_nowrap().child(code_el)
                                };
                                let mut row = div().flex().flex_row().items_start();
                                if wrap {
                                    row = row.w_full().flex_shrink_0();
                                } else {
                                    row = row.flex_shrink_0();
                                }
                                inner = inner.child(
                                    row.child(
                                        div()
                                            .w(px(gutter_w))
                                            .flex_shrink_0()
                                            .pr(px(8.0))
                                            .pt(px(1.5))
                                            .text_align(TextAlign::Right)
                                            .text_size(px(12.0))
                                            .line_height(rems(1.6))
                                            .text_color(ui.text_muted.opacity(0.55))
                                            .child(format!("{}", li + 1)),
                                    )
                                    .child(line_box),
                                );
                            } else {
                                inner =
                                    inner.child(div().w_full().whitespace_normal().child(code_el));
                            }
                        }
                    } else {
                        for pi in code {
                            inner = inner.child(live_line(*pi, &mut paints, &entity, &colors));
                        }
                    }
                    let mut card = outer.child(inner);
                    if is_mermaid {
                        // 测试探针：mermaid 卡片当前态。`live-mm-graph` 只在
                        // **真的画着图**（含重渲染中的旧图）时出现，渲染中/失败
                        // 回退源码时是 `live-mm-source` —— 与禁区判定同源，
                        // 避免测试靠 tab 状态猜渲染结果。
                        let is_image = show_image;
                        card = card.debug_selector(move || {
                            if is_image {
                                "live-mm-graph".into()
                            } else {
                                "live-mm-source".into()
                            }
                        });
                    }
                    if !is_mermaid && let Some(lang) = lang {
                        let lang_ent = entity.clone();
                        let current = Some(lang.to_string());
                        card = card.child(
                            div()
                                .id(("live-code-lang-btn", block_id))
                                .debug_selector(|| "live-code-lang".into())
                                .cursor_pointer()
                                .absolute()
                                .top(px(9.0))
                                .left(px(10.0))
                                .hover(|s| s.opacity(0.85))
                                .child(
                                    card_pill(ui.text.opacity(0.05), ui.text_muted)
                                        .child(format!("{} ▾", lang.to_uppercase())),
                                )
                                .on_click(move |event: &ClickEvent, window, cx: &mut gpui::App| {
                                    let position = match event {
                                        ClickEvent::Mouse(e) => e.down.position,
                                        _ => return,
                                    };
                                    let current = current.clone();
                                    lang_ent.update(cx, |v, cx| {
                                        v.open_code_lang_menu(
                                            position, block_id, current, window, cx,
                                        )
                                    });
                                })
                                .into_any_element(),
                        );
                    }
                    let is_copied = self.copied_code_blocks.contains(&block_id);
                    let view_ent = entity.clone();
                    let copy_btn = div()
                        .id(("live-copy", block_id))
                        .debug_selector(|| "live-copy".into())
                        .px_2()
                        .py_1()
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .invisible()
                        .group_hover("live-code", |s| s.visible())
                        .child(if is_copied {
                            svg()
                                .size(px(16.0))
                                .text_color(ui.success)
                                .path(Icon::Check.path())
                        } else {
                            svg()
                                .size(px(16.0))
                                .text_color(ui.text_muted)
                                .path(Icon::Copy.path())
                        })
                        .on_click(move |_: &ClickEvent, _, cx: &mut gpui::App| {
                            // The joined text is only needed when the button is
                            // actually pressed, so read it then (no per-frame
                            // join of every code block).
                            view_ent.update(cx, |v, cx| {
                                let text = v.code_block_source(block_id);
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                                v.mark_code_block_copied(block_id, cx)
                            });
                        })
                        .into_any_element();
                    if is_mermaid {
                        // 「预览」「源码」两个独立圆角矩形按钮，贴左上角
                        //（原语言徽章的位置），中间留一点间隔。tab 是图/源码
                        // 的唯一切换入口；复制按钮仍独占右上角、组级 hover。
                        //
                        // 垂直对齐：复制按钮 = top 6 + py 4 + 16px 图标 → 中心
                        // 18px；这里 top 9 + 高度 18（py 2 + 行高 14）→ 中心也是
                        // 18px，两者文字/图标落在同一条水平线上。
                        let tab_btn = |label: &'static str,
                                       active: bool,
                                       id: (&'static str, usize),
                                       sel: &'static str,
                                       to_source: bool,
                                       ent: Entity<Self>| {
                            card_pill(
                                if active {
                                    ui.text.opacity(0.12)
                                } else {
                                    ui.text.opacity(0.05)
                                },
                                if active { ui.text } else { ui.text_muted },
                            )
                            .id(id)
                            .debug_selector(move || sel.to_string())
                            .cursor_pointer()
                            .child(label)
                            .on_click(
                                move |_: &ClickEvent, _, cx: &mut gpui::App| {
                                    ent.update(cx, |v, cx| {
                                        v.set_mermaid_showing_code(block_id, to_source, cx)
                                    });
                                },
                            )
                        };
                        card = card.child(
                            div()
                                .absolute()
                                .top(px(9.0))
                                .left(px(10.0))
                                .flex()
                                .items_center()
                                .gap(px(5.0))
                                .child(tab_btn(
                                    "预览",
                                    !showing_code,
                                    ("live-mm-tab-graph", block_id),
                                    "live-mm-tab-graph",
                                    false,
                                    entity.clone(),
                                ))
                                .child(tab_btn(
                                    "源码",
                                    showing_code,
                                    ("live-mm-tab-src", block_id),
                                    "live-mm-tab-src",
                                    true,
                                    entity.clone(),
                                ))
                                // 「全宽」：图卡片撑满编辑器宽度。结构图在
                                // 780px 窄栏里被压到 640px 上限，节点文字挤成
                                // 一团；全宽让图用满可用宽度，超宽图再横向滚动。
                                // 文档级全宽（状态条「全宽」芯片）时该按钮没有
                                // 可切换的效果（已全宽），隐藏；按块状态保留，
                                // 切回标宽后原样恢复。
                                .when(!wide_doc, |bar| {
                                    bar.child({
                                        let wide_ent = entity.clone();
                                        div()
                                            .id(("live-mm-tab-wide", block_id))
                                            .debug_selector(|| "live-mm-tab-wide".into())
                                            .px(px(9.0))
                                            .py(px(2.0))
                                            .rounded(px(5.0))
                                            .cursor_pointer()
                                            .bg(if wide {
                                                ui.accent.opacity(0.18)
                                            } else {
                                                ui.text.opacity(0.05)
                                            })
                                            .text_size(px(10.0))
                                            .line_height(px(14.0))
                                            .font_weight(gpui::FontWeight(600.))
                                            .text_color(if wide {
                                                ui.accent
                                            } else {
                                                ui.text_muted
                                            })
                                            .child(if wide { "全宽 ✓" } else { "全宽" })
                                            .on_click(
                                                move |_: &ClickEvent, _, cx: &mut gpui::App| {
                                                    wide_ent.update(cx, |v, cx| {
                                                        v.toggle_wide_block(block_id, cx)
                                                    });
                                                },
                                            )
                                    })
                                })
                                // 缩放：`−` / 百分比（点=还原默认展示）/ `+`。
                                // 没按过时标签显示**当前实际**的显示倍率
                                // （适配宽度 / 阅读尺寸），不是 100%。
                                .child({
                                    let zoom_ent = entity.clone();
                                    let step = |glyph: &'static str,
                                                action: MermaidZoom,
                                                sel: &'static str| {
                                        let ent = zoom_ent.clone();
                                        div()
                                            .id(SharedString::from(format!(
                                                "live-mm-zoom-{sel}-{block_id}"
                                            )))
                                            .debug_selector(move || sel.to_string())
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .rounded(px(5.0))
                                            .cursor_pointer()
                                            .bg(ui.text.opacity(0.05))
                                            .text_size(px(10.0))
                                            .line_height(px(14.0))
                                            .font_weight(gpui::FontWeight(600.))
                                            .text_color(ui.text_muted)
                                            .hover(|s| {
                                                s.bg(ui.text.opacity(0.12)).text_color(ui.text)
                                            })
                                            .child(glyph)
                                            .on_click(move |_: &ClickEvent, _, cx: &mut gpui::App| {
                                                ent.update(cx, |v, cx| {
                                                    v.mermaid_zoom_by(block_id, action, cx)
                                                });
                                            })
                                    };
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(3.0))
                                        .child(step("−", MermaidZoom::Out, "live-mm-zoom-out"))
                                        .child({
                                            let ent = zoom_ent.clone();
                                            div()
                                                .id(SharedString::from(format!(
                                                    "live-mm-zoom-pct-{block_id}"
                                                )))
                                                .debug_selector(|| "live-mm-zoom-pct".into())
                                                .px(px(5.0))
                                                .py(px(2.0))
                                                .rounded(px(5.0))
                                                .cursor_pointer()
                                                .text_size(px(10.0))
                                                .line_height(px(14.0))
                                                .font_weight(gpui::FontWeight(600.))
                                                .text_color(ui.text_muted)
                                                // 点百分比 = 还原（回到适配宽度 /
                                                // 阅读尺寸）。
                                                .hover(|s| {
                                                    s.bg(ui.text.opacity(0.12)).text_color(ui.text)
                                                })
                                                .child(zoom_pct)
                                                .on_click(
                                                    move |_: &ClickEvent, _, cx: &mut gpui::App| {
                                                        ent.update(cx, |v, cx| {
                                                            v.mermaid_zoom_by(
                                                                block_id,
                                                                MermaidZoom::Reset,
                                                                cx,
                                                            )
                                                        });
                                                    },
                                                )
                                        })
                                        .child(step("+", MermaidZoom::In, "live-mm-zoom-in"))
                                })
                                .into_any_element(),
                        );
                    }
                    let mut top_right = div()
                        .absolute()
                        .top(px(6.0))
                        .right(px(6.0))
                        .flex()
                        .items_center()
                        .gap(px(4.0));
                    if !is_mermaid {
                        let wrap_ent = entity.clone();
                        let mut wrap_btn = div()
                            .id(("live-code-wrap", block_id))
                            .debug_selector(|| "live-code-wrap".into())
                            .cursor_pointer();
                        if !wrap {
                            wrap_btn = wrap_btn
                                .invisible()
                                .group_hover("live-code", |s| s.visible());
                        }
                        let wrap_btn = wrap_btn
                            .child(
                                card_pill(
                                    if wrap {
                                        ui.accent.opacity(0.16)
                                    } else {
                                        ui.text.opacity(0.05)
                                    },
                                    if wrap { ui.accent } else { ui.text_muted },
                                )
                                .child(if wrap {
                                    "换行 ✓"
                                } else {
                                    "换行"
                                }),
                            )
                            .hover(|s| s.opacity(0.85))
                            .on_mouse_down(
                                MouseButton::Left,
                                move |_: &MouseDownEvent, _: &mut Window, cx: &mut gpui::App| {
                                    cx.stop_propagation();
                                    wrap_ent.update(cx, |v, cx| v.toggle_code_wrap(block_id, cx));
                                },
                            );
                        let lines_ent = entity.clone();
                        let mut lines_btn = div()
                            .id(("live-code-lines", block_id))
                            .debug_selector(|| "live-code-lines".into())
                            .cursor_pointer();
                        if !line_numbers {
                            lines_btn = lines_btn
                                .invisible()
                                .group_hover("live-code", |s| s.visible());
                        }
                        let lines_btn = lines_btn
                            .child(
                                card_pill(
                                    if line_numbers {
                                        ui.accent.opacity(0.16)
                                    } else {
                                        ui.text.opacity(0.05)
                                    },
                                    if line_numbers {
                                        ui.accent
                                    } else {
                                        ui.text_muted
                                    },
                                )
                                .child(if line_numbers {
                                    "行号 ✓"
                                } else {
                                    "行号"
                                }),
                            )
                            .hover(|s| s.opacity(0.85))
                            .on_mouse_down(
                                MouseButton::Left,
                                move |_: &MouseDownEvent, _: &mut Window, cx: &mut gpui::App| {
                                    cx.stop_propagation();
                                    lines_ent.update(cx, |v, cx| {
                                        v.toggle_code_line_numbers(block_id, cx)
                                    });
                                },
                            );
                        top_right = top_right.child(wrap_btn).child(lines_btn);
                    }
                    card = card.child(top_right.child(copy_btn).into_any_element());
                    // Mermaid 源码 tab（编辑态）下方实时渲染预览（对齐 Winc raw_with_preview）。
                    if is_mermaid && showing_code {
                        match &mm_body {
                            Some(MermaidBody::Image { image, pending }) => {
                                let (nat_w, nat_h) = image.natural_size();
                                let (dw, dh) = match zoom {
                                    Some(z) => zoomed_size((nat_w, nat_h), z),
                                    None if wide => match self.mermaid_viewport_w(block_id) {
                                        Some(vp) => image.fit_width(vp),
                                        None => image.display_size(),
                                    },
                                    None => image.display_size(),
                                };
                                let fig_box = div()
                                    .w(px(dw))
                                    .h(px(dh))
                                    .flex_shrink_0()
                                    .child(image.render_element(dw, dh));
                                let fig = if *pending {
                                    fig_box
                                        .with_animation(
                                            ("live-mm-edit-pulse", block_id),
                                            Animation::new(Duration::from_millis(1600))
                                                .repeat()
                                                .with_easing(gpui::pulsating_between(0.45, 1.0)),
                                            |el, delta| el.opacity(delta),
                                        )
                                        .into_any_element()
                                } else {
                                    fig_box.into_any_element()
                                };
                                card = card.child(
                                    div()
                                        .id(("live-mermaid-live-preview", block_id))
                                        .debug_selector(|| "live-mermaid-live-preview".into())
                                        .w_full()
                                        .border_t_1()
                                        .border_color(colors.code_border)
                                        .px(px(12.0))
                                        .py(px(10.0))
                                        .overflow_x_scroll()
                                        .restrict_scroll_to_axis()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_shrink_0()
                                                .min_w(px(dw))
                                                .justify_center()
                                                .child(fig),
                                        ),
                                );
                            }
                            Some(MermaidBody::Source { error: Some(msg) }) => {
                                card = card.child(
                                    div()
                                        .id(("live-mermaid-live-error", block_id))
                                        .w_full()
                                        .border_t_1()
                                        .border_color(colors.code_border)
                                        .px(px(12.0))
                                        .py(px(6.0))
                                        .text_size(px(11.0))
                                        .text_color(theme.ui.error)
                                        .child(msg.clone()),
                                );
                            }
                            _ => {}
                        }
                    }
                    // 图模式回退源码时的 footer：失败给出原因 / 渲染中给出呼吸提示。
                    if is_mermaid && !showing_code && !show_image {
                        let (label, pending) = match &mm_body {
                            Some(MermaidBody::Source { error: Some(msg) }) => (msg.clone(), false),
                            _ => ("渲染中…".to_string(), true),
                        };
                        let foot = div()
                            .px(px(12.0))
                            .py(px(6.0))
                            .text_size(px(11.0))
                            .text_color(ui.text_muted.opacity(0.7))
                            .child(label);
                        let foot_el = if pending {
                            foot.with_animation(
                                ("live-mm-foot", block_id),
                                Animation::new(Duration::from_millis(1600))
                                    .repeat()
                                    .with_easing(gpui::pulsating_between(0.5, 1.0)),
                                |el, delta| el.opacity(delta),
                            )
                            .into_any_element()
                        } else {
                            foot.into_any_element()
                        };
                        card = card.child(foot_el);
                    }
                    // 图体的横向滚动条：独立条带（排在滚动容器之后 —— 轨道挂
                    // 在视口坐标上，不跟着内容滚走）。只在画图时出现。
                    if let (Some(h_state), Some(h_handle)) = (mm_h_state, mm_h_handle) {
                        card = card.child(h_bar_strip(
                            ("live-mm-hbar", block_id),
                            h_state,
                            h_handle.clone(),
                            px(6.0),
                            ui.border.opacity(0.75),
                            ui.border_strong,
                            h_handle.max_offset().x > px(0.5),
                        ));
                    }
                    let group_last_line = close
                        .map(|c| rows[c].line)
                        .unwrap_or_else(|| rows[*code.last().unwrap()].line);
                    // 图模式不画光标（源码行未渲染，光标不可驻留——移动/
                    // 点击/搜索路径均已在 `mermaid_image_ranges` 处夹取）。
                    if !show_image
                        && rows[*open].line <= cursor.line
                        && cursor.line <= group_last_line
                    {
                        caret_el_ix = Some(row_els.len());
                    }
                    // Fallback target: the first code line (lands the cursor
                    // inside the block without flipping the card).
                    self.row_targets
                        .push((rows[*code.first().unwrap()].line, group_last_line));
                    if wide {
                        wide_rows.insert(row_els.len());
                    }
                    row_els.push(card.into_any_element());
                }
                Group::Html(idxs) => {
                    let first_line = rows[idxs[0]].line;
                    let last_block_line = rows[*idxs.last().unwrap()].line;
                    let is_first = first_line == 0;
                    let is_last = last_block_line == last_line;
                    let revealed = idxs.iter().any(|pi| rows[*pi].plan.revealed);
                    if revealed {
                        // 源码态：上方代码卡片编辑源码 + 下方实时 HTML 预览（对齐 Winc / Group::Math）。
                        let mut group_el = div().w_full().flex_shrink_0().flex().flex_col();
                        let mut card = div()
                            .id(("live-html-source", first_line))
                            .debug_selector(|| "live-html-source".into())
                            .w_full()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .rounded(px(8.0))
                            .overflow_hidden();
                        card.style().refine(&style.code_block);
                        let mut src = div()
                            .id(("live-html-src-inner", first_line))
                            .w_full()
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .whitespace_nowrap();
                        for &pi in idxs {
                            if rows[pi].line == cursor.line {
                                caret_el_ix = Some(row_els.len());
                            }
                            src = src.child(live_line(pi, &mut paints, &entity, &colors));
                        }
                        card = card.child(src);
                        group_el = group_el.child(card);

                        let src_lines: Vec<&str> = idxs
                            .iter()
                            .map(|pi| self.buffer.line(rows[*pi].line).unwrap_or(""))
                            .collect();
                        let src_text = src_lines.join("\n");
                        let doc = html::parse(&src_text);
                        if !doc.blocks.is_empty() {
                            let mut hasher = std::collections::hash_map::DefaultHasher::new();
                            src_text.hash(&mut hasher);
                            let doc_hash = hasher.finish();
                            let mut next_id = 0usize;
                            let content = self.render_html_blocks(
                                &doc.blocks,
                                first_line,
                                last_block_line,
                                doc_hash,
                                &style,
                                &colors,
                                cx,
                                &mut next_id,
                            );
                            let preview_wrap = div()
                                .id(("live-html-preview", first_line))
                                .debug_selector(|| "live-html-preview".into())
                                .w_full()
                                .flex_shrink_0()
                                .flex()
                                .flex_col()
                                .mt_2()
                                .text_size(style.base_font_size_px)
                                .line_height(style.paragraph_line_height_value())
                                .text_color(colors.text)
                                .child(content)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                                        if e.modifiers.platform {
                                            return;
                                        }
                                        window.focus(&this.focus, cx);
                                        this.edit_no_scroll(cx, |m| m.move_to(first_line, 0, false));
                                        cx.notify();
                                        cx.stop_propagation();
                                    }),
                                );
                            group_el = group_el.child(preview_wrap);
                        }
                        self.row_targets.push((first_line, last_block_line));
                        row_els.push(group_el.into_any_element());
                    } else {
                        let src_lines: Vec<&str> = idxs
                            .iter()
                            .map(|pi| self.buffer.line(rows[*pi].line).unwrap_or(""))
                            .collect();
                        let src_text = src_lines.join("\n");
                        let doc = html::parse(&src_text);
                        let mut hasher = std::collections::hash_map::DefaultHasher::new();
                        src_text.hash(&mut hasher);
                        let doc_hash = hasher.finish();
                        let mut next_id = 0usize;
                        let content = self.render_html_blocks(
                            &doc.blocks,
                            first_line,
                            last_block_line,
                            doc_hash,
                            &style,
                            &colors,
                            cx,
                            &mut next_id,
                        );
                        let mut block_el = div()
                            .id(("live-html", first_line))
                            .w_full()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .my_3()
                            .text_size(style.base_font_size_px)
                            .line_height(style.paragraph_line_height_value())
                            .text_color(colors.text)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                                    if e.modifiers.platform {
                                        return;
                                    }
                                    window.focus(&this.focus, cx);
                                    this.edit_no_scroll(cx, |m| m.move_to(first_line, 0, false));
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            );
                        if is_first {
                            block_el = block_el.mt_0();
                        }
                        if is_last {
                            block_el = block_el.mb_0();
                        }
                        if doc.blocks.is_empty() {
                            let placeholder = self.html_clickable_block(
                                SharedString::from(format!("live-html-empty-{first_line}")),
                                first_line,
                                div().w_full().h(px(8.)),
                                cx,
                            );
                            block_el = block_el.child(placeholder);
                        } else {
                            block_el = block_el.child(content);
                        }
                        self.row_targets.push((first_line, last_block_line));
                        row_els.push(block_el.into_any_element());
                    }
                }
                Group::FrontMatter(idxs) => {
                    let first_line = rows[idxs[0]].line;
                    let last_block_line = rows[*idxs.last().unwrap()].line;
                    let is_first = first_line == 0;
                    let is_last = last_block_line == last_line;
                    let revealed = idxs.iter().any(|pi| rows[*pi].plan.revealed);
                    if revealed {
                        // 源码态：原样逐行可编辑（与旧 FrontMatter 行一致）。
                        let mut src = div().w_full().flex_shrink_0().flex().flex_col();
                        for &pi in idxs {
                            if rows[pi].line == cursor.line {
                                caret_el_ix = Some(row_els.len());
                            }
                            src = src.child(live_line(pi, &mut paints, &entity, &colors));
                        }
                        self.row_targets.push((first_line, last_block_line));
                        row_els.push(src.into_any_element());
                    } else {
                        // 非编辑态：隐藏 `---` 分隔线，渲染为对齐键值卡片。
                        let mut entries: Vec<(usize, Option<String>, String)> = Vec::new();
                        for &pi in idxs {
                            let line_no = rows[pi].line;
                            let raw = self.buffer.line(line_no).unwrap_or("");
                            let trimmed = raw.trim();
                            if trimmed.is_empty() || trimmed == "---" || trimmed == "..." {
                                continue;
                            }
                            match front_matter_kv(raw) {
                                Some((k, v)) => {
                                    entries.push((line_no, Some(k.to_string()), v.to_string()))
                                }
                                None => entries.push((line_no, None, trimmed.to_string())),
                            }
                        }
                        let key_w = entries
                            .iter()
                            .filter_map(|(_, k, _)| k.as_deref())
                            .map(|k| {
                                k.chars()
                                    .map(|c| if c.is_ascii() { 7.4 } else { 13.5 })
                                    .sum::<f32>()
                                    + 10.0
                            })
                            .fold(44.0f32, f32::max);
                        let mut card = div()
                            .id(("live-fm", first_line))
                            .w_full()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .my_3()
                            .rounded(px(8.))
                            .border_1()
                            .border_color(ui.border.opacity(0.55))
                            .bg(editor_surface)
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
                                    this.edit_no_scroll(cx, |m| m.move_to(first_line, 0, false));
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            );
                        if is_first {
                            card = card.mt_0();
                        }
                        if is_last {
                            card = card.mb_0();
                        }
                        if entries.is_empty() {
                            card = card.child(div().h(px(4.)));
                        }
                        for (line_no, key, value) in entries {
                            let has_key = key.is_some();
                            let mut row = div()
                                .id(("live-fm-row", line_no))
                                .w_full()
                                .flex()
                                .items_start()
                                .rounded(px(4.))
                                .px(px(2.))
                                .py(px(1.))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                                        if e.modifiers.platform {
                                            return;
                                        }
                                        window.focus(&this.focus, cx);
                                        this.edit_no_scroll(cx, |m| m.move_to(line_no, 0, false));
                                        cx.notify();
                                        cx.stop_propagation();
                                    }),
                                );
                            let key_el = if let Some(k) = key {
                                div()
                                    .w(px(key_w))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(colors.accent)
                                            .child(k),
                                    )
                                    .child(div().text_color(colors.dim).child(":"))
                            } else {
                                div().w(px(key_w)).flex_shrink_0()
                            };
                            let value_color = if has_key { colors.text } else { colors.dim };
                            row = row.child(key_el).child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_color(value_color)
                                    .child(value),
                            );
                            card = card.child(row);
                        }
                        self.row_targets.push((first_line, last_block_line));
                        row_els.push(card.into_any_element());
                    }
                }
                Group::Math {
                    open,
                    content,
                    close,
                } => {
                    let first_pi = open
                        .or_else(|| content.first().copied())
                        .or(*close)
                        .unwrap_or(0);
                    let last_pi = close
                        .or_else(|| content.last().copied())
                        .or(*open)
                        .unwrap_or(first_pi)
                        .max(first_pi);
                    let first_line = rows[first_pi].line;
                    let last_block_line = rows[last_pi].line;
                    let is_first = first_line == 0;
                    let is_last = last_block_line == last_line;
                    let revealed = open
                        .iter()
                        .chain(content.iter())
                        .chain(close.iter())
                        .any(|pi| rows[*pi].plan.revealed);
                    let tex: String = if open.is_none() && close.is_none() && content.len() == 1 {
                        let pi = content[0];
                        let raw = self.buffer.line(rows[pi].line).unwrap_or("");
                        match &rows[pi].block {
                            Block::Math { start, end } => {
                                raw.get(*start..*end).unwrap_or("").to_string()
                            }
                            _ => rows[pi].plan.visible.to_string(),
                        }
                    } else {
                        content
                            .iter()
                            .map(|pi| self.buffer.line(rows[*pi].line).unwrap_or(""))
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    let base_font = f32::from(style.base_font_size_px);
                    let error_color = theme.ui.error;
                    let vp_w = {
                        let w = f32::from(self.scroll.bounds().size.width);
                        if w > 1.0 {
                            w
                        } else {
                            f32::from(window.viewport_size().width)
                        }
                    };
                    let avail_w = if self.wide_doc {
                        (vp_w - 32.0).max(1.0)
                    } else {
                        (vp_w.min(780.0) - 64.0).max(1.0)
                    };
                    let click_line = open
                        .or_else(|| content.first().copied())
                        .unwrap_or(first_pi);
                    let click_line_no = rows[click_line].line;
                    let mut group_el = div().w_full().flex_shrink_0().flex().flex_col();
                    if revealed {
                        let mut card = div()
                            .id(("live-math-source", first_line))
                            .debug_selector(|| "live-math-source".into())
                            .w_full()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .rounded(px(8.0))
                            .overflow_hidden();
                        card.style().refine(&style.code_block);
                        card.style().refine(&gpui::StyleRefinement {
                            margin: gpui::EdgesRefinement {
                                top: Some(gpui::Length::Definite(
                                    px(if is_first { 2.0 } else { 8.0 }).into(),
                                )),
                                bottom: Some(gpui::Length::Definite(px(0.0).into())),
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                        let mut src = div()
                            .id(("live-math-src-inner", first_line))
                            .w_full()
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .whitespace_nowrap();
                        if let Some(pi) = *open
                            && rows[pi].line == cursor.line
                        {
                            caret_el_ix = Some(row_els.len());
                            src = src.child(live_line(pi, &mut paints, &entity, &colors));
                        }
                        for &pi in content {
                            if rows[pi].line == cursor.line {
                                caret_el_ix = Some(row_els.len());
                            }
                            src = src.child(live_line(pi, &mut paints, &entity, &colors));
                        }
                        if let Some(pi) = *close
                            && rows[pi].line == cursor.line
                        {
                            caret_el_ix = Some(row_els.len());
                            src = src.child(live_line(pi, &mut paints, &entity, &colors));
                        }
                        card = card.child(src);
                        group_el = group_el.child(card);
                        let preview =
                            math_formula_el(&tex, base_font, avail_w, &colors, error_color, window);
                        let preview_wrap = div()
                            .id(("live-math-preview", first_line))
                            .debug_selector(|| "live-math-preview".into())
                            .w_full()
                            .flex()
                            .justify_center()
                            .items_center()
                            .py(px(base_font * 0.5))
                            .text_color(colors.text)
                            .child(preview)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.edit_no_scroll(cx, |m| m.move_to(click_line_no, 0, false));
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            );
                        group_el = group_el.child(preview_wrap);
                    } else {
                        let preview =
                            math_formula_el(&tex, base_font, avail_w, &colors, error_color, window);
                        let mut wrap = div()
                            .id(("live-math", first_line))
                            .debug_selector(|| "live-math".into())
                            .w_full()
                            .flex()
                            .justify_center()
                            .items_center()
                            .my(px(base_font * 0.5))
                            .text_color(colors.text);
                        if is_first {
                            wrap = wrap.mt(px(base_font * 0.25));
                        }
                        if is_last {
                            wrap = wrap.mb(px(base_font * 0.25));
                        }
                        wrap = wrap.child(preview).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _e, window, cx| {
                                window.focus(&this.focus, cx);
                                this.edit_no_scroll(cx, |m| m.move_to(click_line_no, 0, false));
                                cx.notify();
                                cx.stop_propagation();
                            }),
                        );
                        group_el = group_el.child(wrap);
                    }
                    if open
                        .iter()
                        .chain(content.iter())
                        .chain(close.iter())
                        .any(|pi| rows[*pi].line == cursor.line)
                    {
                        caret_el_ix = Some(row_els.len());
                    }
                    self.row_targets.push((first_line, last_block_line));
                    row_els.push(group_el.into_any_element());
                }
                Group::Para(idxs) => {
                    // Consecutive paragraphs render as ONE block (preview
                    // parity: joined into a single paragraph there, so no
                    // inter-row margins). Image-only lines inside the run
                    // keep their shared card.
                    let first = &rows[idxs[0]];
                    let is_first = first.line == 0;
                    let is_last = rows[*idxs.last().unwrap()].line == last_line;
                    let mut d = div()
                        .w_full()
                        .flex_shrink_0()
                        .my_1()
                        .line_height(style.paragraph_line_height_value())
                        .debug_selector(|| "live-para".into());
                    if is_first {
                        d = d.mt_0();
                    }
                    if is_last {
                        d = d.mb_0();
                    }
                    let mut toc_outline: Option<Vec<(usize, u8, String)>> = None;
                    for pi in idxs {
                        let src = self.buffer.line(rows[*pi].line).unwrap_or("");
                        // `[TOC]` 单独成段：非 reveal 态渲染目录卡片；光标进入
                        // 该行（plan.revealed）自动切回原文 `[TOC]` 可编辑。
                        if !rows[*pi].plan.revealed && is_toc_line(src) {
                            let outline =
                                toc_outline.get_or_insert_with(|| outline_entries(rows.as_slice()));
                            d = d.child(self.toc_card(
                                outline,
                                &heading_numbers,
                                rows[*pi].line,
                                cx,
                            ));
                            continue;
                        }
                        // 纯图片行（一张或多张）渲染成图片；含文字的行走文本。
                        let use_rich = has_rich_inline_runs(&rows[*pi].plan)
                            && rows[*pi].line != cursor.line
                            && !find_marks.contains_key(&rows[*pi].line)
                            && !selection.is_some_and(|(s, e)| {
                                rows[*pi].line >= s.line && rows[*pi].line <= e.line
                            });
                        match (!rows[*pi].plan.revealed)
                            .then(|| parse_image_line_multi(src))
                            .flatten()
                        {
                            // 徽章式一行多图横排；单图也走这条路。
                            Some(images) => {
                                d = d.child(self.image_strip(&images, rows[*pi].line, cx))
                            }
                            None if use_rich => {
                                d = d.child(render_rich_inline_row(
                                    &rows[*pi],
                                    src,
                                    f32::from(style.base_font_size_px),
                                    &colors,
                                    theme.ui.error,
                                    &footnote_numbers,
                                    window,
                                    cx,
                                ))
                            }
                            None => d = d.child(live_line(*pi, &mut paints, &entity, &colors)),
                        }
                    }
                    let a = rows[idxs[0]].line;
                    let b = rows[*idxs.last().unwrap()].line;
                    if a <= cursor.line && cursor.line <= b {
                        caret_el_ix = Some(row_els.len());
                    }
                    self.row_targets.push((a, b));
                    row_els.push(d.into_any_element());
                }
                Group::Quote(idxs) => {
                    let first = &rows[idxs[0]];
                    let depth = match first.block {
                        Block::Quote { depth, .. } => depth,
                        _ => 1,
                    };
                    let callout = first
                        .callout
                        .as_ref()
                        .filter(|c| c.is_first)
                        .map(|c| c.kind);
                    let is_first = first.line == 0;
                    let is_last = rows[*idxs.last().unwrap()].line == last_line;
                    let (border_color, bg, bw) = match callout {
                        Some(kind) => {
                            let accent = callout_accent(kind, &theme);
                            (
                                accent,
                                accent.opacity(if is_dark { 0.18 } else { 0.13 }),
                                px(4.),
                            )
                        }
                        None => (
                            colors.quote_bar,
                            ui.text.opacity(if is_dark { 0.05 } else { 0.03 }),
                            px(3.),
                        ),
                    };
                    let mut card = div()
                        .flex_shrink_0()
                        .my_3()
                        .py_3()
                        .pr_4()
                        .rounded(px(6.0))
                        .bg(bg);
                    card.style().refine(&gpui::StyleRefinement {
                        padding: gpui::EdgesRefinement {
                            left: Some(gpui::DefiniteLength::Absolute(
                                gpui::AbsoluteLength::Pixels(px(20.)),
                            )),
                            ..Default::default()
                        },
                        border_widths: gpui::EdgesRefinement {
                            left: Some(gpui::AbsoluteLength::Pixels(bw)),
                            ..Default::default()
                        },
                        border_color: Some(border_color),
                        ..Default::default()
                    });
                    if is_first {
                        card = card.mt_0();
                    }
                    if is_last {
                        card = card.mb_0();
                    }
                    if depth > 1 {
                        card = card.ml(px((depth - 1) as f32 * 20.0));
                    }
                    if let Some(kind) = callout {
                        let accent = callout_accent(kind, &theme);
                        card = card.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .mb_2()
                                .text_size(px(12.))
                                .font_weight(gpui::FontWeight(700.))
                                .text_color(accent)
                                .child(div().size(px(10.)).rounded_full().bg(accent))
                                .child(kind.label().to_string())
                                .into_any_element(),
                        );
                    }
                    for pi in idxs {
                        let src = self.buffer.line(rows[*pi].line).unwrap_or("");
                        let use_rich = has_rich_inline_runs(&rows[*pi].plan)
                            && rows[*pi].line != cursor.line
                            && !find_marks.contains_key(&rows[*pi].line)
                            && !selection.is_some_and(|(s, e)| {
                                rows[*pi].line >= s.line && rows[*pi].line <= e.line
                            });
                        // 引用里的独占图片行同样渲染成卡片（预览同款）。
                        let el: gpui::AnyElement = match (!rows[*pi].plan.revealed)
                            .then(|| parse_image_line_multi(src))
                            .flatten()
                        {
                            Some(images) => self.image_strip(&images, rows[*pi].line, cx),
                            None if use_rich => render_rich_inline_row(
                                &rows[*pi],
                                src,
                                f32::from(style.base_font_size_px),
                                &colors,
                                theme.ui.error,
                                &footnote_numbers,
                                window,
                                cx,
                            ),
                            None => {
                                live_line(*pi, &mut paints, &entity, &colors).into_any_element()
                            }
                        };
                        card = card.child(el);
                    }
                    if idxs.iter().any(|pi| rows[*pi].line == cursor.line) {
                        caret_el_ix = Some(row_els.len());
                    }
                    self.row_targets
                        .push((rows[idxs[0]].line, rows[*idxs.last().unwrap()].line));
                    row_els.push(card.into_any_element());
                }
                Group::Table(idxs) => {
                    let revealed = idxs.iter().any(|c| rows[*c].plan.revealed);
                    let src_lines: Vec<Line> = idxs
                        .iter()
                        .map(|c| {
                            Arc::new(self.buffer.line(rows[*c].line).unwrap_or("").to_string())
                        })
                        .collect();
                    let grid_rows: Vec<Vec<String>> =
                        src_lines.iter().map(|l| split_table_row(l)).collect();
                    // GFM: the delimiter row must carry the header's column
                    // count, otherwise this is not a table at all (same rule
                    // pulldown-cmark applies in the read-only preview).
                    let has_delimiter = grid_rows.len() > 1
                        && table_delimiter_cols(&src_lines[1])
                            .is_some_and(|c| c == grid_rows[0].len() && c > 0);
                    if revealed || !has_delimiter {
                        // Whole-block source view (`Cmd+/`) or not really a
                        // table: mono rows.
                        for pi in idxs {
                            if rows[*pi].line == cursor.line {
                                caret_el_ix = Some(row_els.len());
                            }
                            self.row_targets.push((rows[*pi].line, rows[*pi].line));
                            row_els.push(
                                div()
                                    .flex_shrink_0()
                                    .child(live_line(*pi, &mut paints, &entity, &colors))
                                    .into_any_element(),
                            );
                        }
                        window_counts.push(row_els.len() - els_before);
                        continue;
                    }

                    let start_line = rows[idxs[0]].line;
                    let is_last = rows[*idxs.last().unwrap()].line == last_line;
                    let col_count = grid_rows.iter().map(|r| r.len()).max().unwrap_or(1).max(1);
                    let aligns: Vec<CellAlign> = (0..col_count)
                        .map(|c| {
                            grid_rows
                                .get(1)
                                .and_then(|r| r.get(c))
                                .map(|c| align_of(c))
                                .unwrap_or(CellAlign::None)
                        })
                        .collect();
                    // The active cell is absent on the (hidden) delimiter row;
                    // Winc does not draw a toolbar in that state either.
                    let active = self
                        .table_active_cell(rows.as_slice(), idxs, cursor)
                        .filter(|(line, ..)| {
                            !crate::editor::markdown_live::table_ops::is_delimiter_row(
                                self.buffer.line(*line).unwrap_or(""),
                            )
                        });

                    // ── Winc-style table layout ─────────────────────────────
                    // Text is one step smaller than body copy; every cell is
                    // measured with its actual styled runs (header bold, live
                    // cell markers revealed) to derive per-column min/max
                    // widths, then widths are water-filled across the table
                    // column plus the side margins (bleed), falling back to a
                    // horizontal scroller only when even that cannot hold the
                    // minimum widths.
                    let base_font_px = style.base_text_style.font_size.to_pixels(window.rem_size());
                    let base_font = f32::from(base_font_px);
                    let metrics = TableMetrics::from_base(base_font);
                    let table_font_px = px(metrics.font);
                    let table_line_h = window.pixel_snap(px(metrics.line_h));
                    let (raw_table_caret_h, raw_table_caret_y) =
                        visual_caret_metrics(table_font_px, table_line_h);
                    let table_caret_h = window.pixel_snap(raw_table_caret_h);
                    let table_caret_y_offset = window.pixel_snap(raw_table_caret_y);
                    let table_refs = self.planned_refs.clone();
                    let mut min_widths = vec![metrics.padding_x(); col_count];
                    let mut max_widths = vec![metrics.padding_x(); col_count];
                    let mut table_rows_data: Vec<(usize, usize, Vec<TableCellBuild>)> = Vec::new();
                    for (di, src_line) in src_lines.iter().enumerate() {
                        // Row 1 is the GFM delimiter row: structural, never drawn.
                        if di == 1 {
                            continue;
                        }
                        let row_line = rows[idxs[di]].line;
                        let is_header = di == 0;
                        let spans = table_cell_spans(src_line);
                        let mut cells = Vec::with_capacity(col_count);
                        for col in 0..col_count {
                            let (s, e) = spans
                                .get(col)
                                .copied()
                                .unwrap_or((src_line.len(), src_line.len()));
                            let raw = &src_line[s..e];
                            let lead = raw.len() - raw.trim_start().len();
                            let trail = raw.len() - raw.trim_end().len();
                            let content = (s + lead)..(e - trail).max(s + lead);
                            let active_here = active
                                .as_ref()
                                .is_some_and(|(l, c, _)| *l == row_line && *c == col);
                            let plan = if active_here {
                                let byte = byte_for_col(src_line, cursor.col);
                                plan_cell_edit(src_line, content.clone(), Some(byte), &table_refs)
                            } else {
                                plan_cell(src_line, content.clone(), None, &table_refs)
                            };
                            let mut base = row_base_style(&plan, &style);
                            if is_header {
                                base.refine(&gpui::TextStyleRefinement {
                                    font_weight: Some(gpui::FontWeight::BOLD),
                                    ..Default::default()
                                });
                            }
                            let mut runs =
                                runs_for_row(&plan, &base, &colors, &style, &self.hl, &theme);
                            if let Some((sel_s, sel_e)) = selection {
                                let line_len = src_line.chars().count();
                                if let Some((cs, ce, _)) =
                                    line_selection(sel_s, sel_e, row_line, line_len)
                                {
                                    let bs = byte_for_col(src_line, cs).max(content.start);
                                    let be = byte_for_col(src_line, ce).min(content.end);
                                    if be > bs {
                                        let vsel = (
                                            vis_for_src(&plan.segs, bs),
                                            vis_for_src(&plan.segs, be),
                                        );
                                        runs = apply_selection(
                                            runs,
                                            plan.visible.len(),
                                            Some(vsel),
                                            colors.selection,
                                        );
                                    }
                                }
                            }
                            if !plan.visible.is_empty() {
                                let (line_w, atom_w) =
                                    measure_table_cell(&plan.visible, &runs, table_font_px, window);
                                // 向上取整并留 1px 余量：GPUI 布局按像素取整/裁切，
                                // 恰好等于自然宽的列会把最后一个字/单词挤到下一行。
                                let line_w = line_w.ceil() + CELL_SLACK;
                                let atom_w = atom_w.ceil() + CELL_SLACK;
                                min_widths[col] =
                                    min_widths[col].max(column_min_width(metrics, line_w, atom_w));
                                max_widths[col] = max_widths[col].max(line_w + metrics.padding_x());
                            }
                            let caret_vis = (active_here && show_caret).then(|| {
                                let byte = byte_for_col(src_line, cursor.col);
                                vis_for_src(&plan.segs, byte).min(plan.visible.len())
                            });
                            let (caret_block_width, caret_block_text) = if active_here && show_caret
                            {
                                let ch = src_line.chars().nth(cursor.col);
                                Self::caret_block_for(
                                    cursor_shape,
                                    ch,
                                    &base,
                                    table_font_px,
                                    table_caret_h,
                                    window,
                                    cx,
                                )
                            } else {
                                (CURSOR_WIDTH, None)
                            };
                            cells.push(TableCellBuild {
                                col,
                                plan,
                                runs,
                                content,
                                align: aligns.get(col).copied().unwrap_or(CellAlign::None),
                                active: active_here,
                                caret_vis,
                                caret_block_width,
                                caret_block_text,
                            });
                        }
                        table_rows_data.push((di, row_line, cells));
                    }

                    // Available width inside this row's wrapper: default rows
                    // use the 780px reading column (px_8 padding), full-width
                    // document mode uses px_4 padding.
                    let vp_w = {
                        let w = f32::from(self.scroll.bounds().size.width);
                        if w > 1.0 {
                            w
                        } else {
                            f32::from(window.viewport_size().width)
                        }
                    };
                    let wide_doc = self.wide_doc;
                    let avail_w = if wide_doc {
                        (vp_w - 32.0).max(1.0)
                    } else {
                        (vp_w - 64.0).max(1.0)
                    };
                    let col_w = if wide_doc {
                        avail_w
                    } else {
                        (vp_w.min(780.0) - 64.0).max(1.0)
                    };
                    let bleed_left = if wide_doc {
                        0.0
                    } else {
                        ((vp_w - 780.0) / 2.0).max(0.0)
                    };
                    let bleed_right = if wide_doc {
                        0.0
                    } else {
                        (avail_w - bleed_left - col_w).max(0.0)
                    };
                    let budget = (col_w + bleed_left + bleed_right - 1.0).max(1.0);
                    let widths = column_widths(&min_widths, &max_widths, budget);
                    // Winc's table rect adds 1 to the sum of column widths
                    // for the outer frame; our outer box is border-box with
                    // 1px borders on both sides, so reserve one more pixel
                    // from the final column so the inside fits exactly.
                    let total: f32 = widths.iter().sum::<f32>() + 1.0;
                    let (content_left, bleed) = if wide_doc {
                        (0.0, (0.0, 0.0))
                    } else {
                        (bleed_left, (bleed_left, bleed_right))
                    };
                    let (rel_x, scroll_view) = table_place(0.0, col_w, total, bleed);
                    let table_left = (content_left + rel_x).max(0.0);
                    let overflow = scroll_view.is_some();
                    let (h_state, h_handle) = self.h_scroll.slot(start_line, cx);

                    let mut render_widths = widths.clone();
                    if let Some(last) = render_widths.last_mut() {
                        *last = (*last - 1.0).max(1.0);
                    }

                    // Build the grid: header fill + rounded frame, row
                    // separators only (no vertical lines, no zebra), bold
                    // header text, Winc text/padding/line-height.
                    let mut grid = div()
                        .id(("live-table", start_line))
                        .debug_selector(|| "live-table-outer".into())
                        .w(px(total))
                        .flex()
                        .flex_col()
                        .flex_shrink_0()
                        .rounded(px(TABLE_RADIUS))
                        .border_1()
                        .border_color(colors.table_frame)
                        .overflow_hidden()
                        .text_size(table_font_px)
                        .line_height(px(metrics.line_h))
                        .text_color(colors.text);
                    for (di, row_line, cells) in table_rows_data {
                        let is_header = di == 0;
                        let mut row_div = div()
                            .w_full()
                            .flex()
                            .flex_shrink_0()
                            .min_h(px(metrics.min_row_height()));
                        if is_header {
                            row_div = row_div
                                .bg(colors.table_head)
                                .rounded_tl(px(TABLE_RADIUS))
                                .rounded_tr(px(TABLE_RADIUS));
                        } else {
                            row_div = row_div.border_t(px(1.0)).border_color(colors.table_line);
                        }
                        for cell in cells {
                            let col = cell.col;
                            let align = match cell.align {
                                CellAlign::Center => TextAlign::Center,
                                CellAlign::Right => TextAlign::Right,
                                _ => TextAlign::Left,
                            };
                            let mut cell_div = div()
                                .w(px(render_widths[col]))
                                .flex_shrink_0()
                                .px(px(metrics.pad_x))
                                .py(px(metrics.pad_y))
                                .text_align(align);
                            if cell.active {
                                cell_div = cell_div.debug_selector(move || {
                                    format!("live-table-active-{di}-{col}")
                                });
                            } else {
                                cell_div = cell_div
                                    .debug_selector(move || format!("live-table-cell-{di}-{col}"));
                            }
                            let cell_caret_h = if cell.active { table_caret_h } else { px(0.0) };
                            let cell_caret_y = if cell.active {
                                table_caret_y_offset
                            } else {
                                px(0.0)
                            };
                            let live = LiveLine::new(
                                SharedString::from(format!("live-table-cell-{row_line}-{col}")),
                                cell.plan.visible.clone(),
                                cell.runs,
                                row_line,
                                entity.clone(),
                                false,
                                cell.caret_vis,
                                colors.caret,
                                CURSOR_WIDTH,
                                cell_caret_h,
                            )
                            .with_cell_segs(cell.plan.segs.clone(), cell.content.clone())
                            .with_caret_shape(cursor_shape)
                            .with_caret_opacity(caret_opacity)
                            .with_caret_metric_height(caret_metric_height)
                            .with_caret_y_offset(cell_caret_y)
                            .with_cell_key(row_line, col);
                            let live = if cell.active {
                                live.with_caret_block(cell.caret_block_width, cell.caret_block_text)
                            } else {
                                live
                            };
                            let hit_key = (row_line, col);
                            let cell_el = cell_div
                                .child(live)
                                .on_mouse_down(
                                    gpui::MouseButton::Left,
                                    cx.listener(
                                        move |this, event: &gpui::MouseDownEvent, window, cx| {
                                            let Some(c) = this.cell_col_at(
                                                hit_key.0,
                                                hit_key.1,
                                                event.position,
                                            ) else {
                                                return;
                                            };
                                            this.on_table_cell_mouse_down(
                                                hit_key.0,
                                                c,
                                                event.click_count,
                                                event.modifiers.shift,
                                                window,
                                                cx,
                                            );
                                        },
                                    ),
                                )
                                .on_mouse_move(cx.listener(
                                    move |this, event: &gpui::MouseMoveEvent, _window, cx| {
                                        if !matches!(
                                            event.pressed_button,
                                            Some(gpui::MouseButton::Left)
                                        ) {
                                            return;
                                        }
                                        let Some(c) =
                                            this.cell_col_at(hit_key.0, hit_key.1, event.position)
                                        else {
                                            return;
                                        };
                                        this.on_table_cell_drag(hit_key.0, c, cx);
                                    },
                                ));
                            row_div = row_div.child(cell_el.into_any_element());
                        }
                        grid = grid.child(row_div);
                    }

                    // Stage: gripless table body in its scroll viewport (if
                    // overflowing), Winc edge fades, reserved scrollbar room,
                    // and the floating toolbar above the table.
                    let bg = editor_bg;
                    let mut table_area = div().relative().w_full().flex_shrink_0();
                    if overflow {
                        let scroll = div()
                            .id(("live-table-scroll", start_line))
                            .debug_selector(|| "live-table-scroll".into())
                            .w_full()
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .track_scroll(&h_handle)
                            .child(grid);
                        table_area = table_area.child(scroll);
                        let max_scroll = (total - avail_w).max(0.0);
                        let off = (-f32::from(h_handle.offset().x)).clamp(0.0, max_scroll);
                        let left_strength = (off / TABLE_FADE).min(1.0);
                        let right_strength = ((max_scroll - off) / TABLE_FADE).min(1.0);
                        if left_strength > 0.001 {
                            table_area =
                                table_area.child(table_fade_overlay(true, left_strength, bg));
                        }
                        if right_strength > 0.001 {
                            table_area =
                                table_area.child(table_fade_overlay(false, right_strength, bg));
                        }
                    } else {
                        let row = div().w_full().flex().flex_shrink_0().justify_start();
                        let row = if table_left > 0.01 {
                            row.child(div().ml(px(table_left)).flex().flex_shrink_0().child(grid))
                        } else {
                            row.child(grid)
                        };
                        table_area = table_area.child(row);
                    }
                    let mut stage = div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .relative()
                        .mt_0()
                        .flex_shrink_0();
                    if !is_last {
                        stage = stage.mb(px(base_font));
                    }
                    stage = stage.child(table_area);
                    if overflow {
                        stage = stage.child(h_bar_strip(
                            ("live-table-hbar", start_line),
                            h_state,
                            h_handle.clone(),
                            px(SCROLL_BAR_ROOM),
                            ui.border.opacity(0.7),
                            ui.border_strong,
                            true,
                        ));
                    }
                    if let Some((_, active_col, _)) = active.as_ref() {
                        let cur_align = aligns.get(*active_col).copied().unwrap_or(CellAlign::None);
                        let toolbar_left = if overflow { 0.0 } else { table_left };
                        stage = stage.child(table_toolbar(
                            entity.clone(),
                            start_line,
                            cur_align,
                            table_toolbar_inside,
                            px(toolbar_left),
                            &colors,
                            ui,
                        ));
                    }
                    if idxs.iter().any(|pi| rows[*pi].line == cursor.line) {
                        caret_el_ix = Some(row_els.len());
                    }
                    self.row_targets
                        .push((rows[idxs[0]].line, rows[*idxs.last().unwrap()].line));
                    let menu_ent = entity.clone();
                    let row_el = stage
                        .context_menu(
                            ("live-table-menu", start_line),
                            move |menu, _window, _cx| table_menu_body(menu, menu_ent.clone()),
                        )
                        .into_any_element();
                    table_rows.insert(row_els.len());
                    row_els.push(row_el);
                }
            }
            window_counts.push(row_els.len() - els_before);
        }
        self.last_window_counts = if virtualized {
            window_counts
        } else {
            Vec::new()
        };

        if virtualized && v_bot_px > 0.0 {
            row_els.push(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .h(px(v_bot_px))
                    .into_any_element(),
            );
        }
        #[cfg(test)]
        {
            self.last_render_stats = (geometry.group_count(), v_hi - v_lo + 1, virtualized);
        }

        if rows.is_empty() || self.buffer.is_empty() {
            let show_ph = self.buffer.is_empty() && !focused && !self.placeholder.is_empty();
            if show_ph {
                self.row_targets.push((0, 0));
                row_els.push(
                    div()
                        .text_color(colors.marker)
                        .child(self.placeholder.clone())
                        .into_any_element(),
                );
            } else if rows.is_empty() {
                let ent = entity.clone();
                let (empty_block_width, empty_block_text) = Self::caret_block_for(
                    cursor_shape,
                    None,
                    &style.base_text_style,
                    base_font_size,
                    caret_metric_height,
                    window,
                    cx,
                );

                self.row_targets.push((0, 0));
                row_els.push(
                    div()
                        .flex_1()
                        .child(
                            LiveLine::new(
                                ("live-line", 0usize),
                                SharedString::from(""),
                                vec![],
                                0,
                                ent,
                                false,
                                show_caret.then_some(0),
                                colors.caret,
                                CURSOR_WIDTH,
                                caret_metric_height,
                            )
                            .with_caret_shape(cursor_shape)
                            .with_caret_opacity(caret_opacity)
                            .with_caret_metric_height(caret_metric_height)
                            .with_caret_y_offset(base_caret_y_offset)
                            .with_caret_block(empty_block_width, empty_block_text),
                        )
                        .into_any_element(),
                );
            }
        }

        // Scroll-to-caret: bring the caret's *own row* into view, minimally.
        //
        // The rows column registers one child per group with the scroll
        // handle, and a group can be far taller than the viewport (a table
        // grid, a code card, a quote/paragraph run). GPUI's element-level
        // `scroll_to_item` resolves that case by pinning the child's **top**
        // edge to the viewport top (`scroll_handle_aligns_tall_children_to_top_edge`),
        // which yanks the view up to the block's first row whenever the caret
        // sits on a later row — pushing the row being edited off-screen and
        // making it permanently unreachable. That is the bug this fixes.
        //
        // Two steps, because a scroll can only be computed from bounds that
        // already exist:
        //
        // 1. *here* (before layout): if the caret row's element is known, ask
        //    the scroll handle to bring that element into view — but only when
        //    the caret row is not already inside the viewport, so typing in a
        //    tall table never scrolls at all;
        // 2. *next frame* (`correct_caret_scroll`): re-measure the caret row's
        //    own rect (now exact, post-layout) and, if the block-level scroll
        //    of step 1 left it outside the viewport, nudge by the minimal
        //    amount. This is what makes a tall container behave like a normal
        //    line: the container's top edge is never the final resting place.
        if self.scroll_to_cursor {
            match caret_el_ix {
                Some(ix) => {
                    // Skip the element-level scroll when the caret row is
                    // already visible (the common typing case: no movement at
                    // all). Unknown geometry (row not painted yet) must still
                    // scroll, otherwise a long jump never reaches its target.
                    if self.caret_row_in_view() != Some(true) {
                        self.scroll.scroll_to_item(ix);
                    }
                    self.caret_scroll_passes = CARET_SCROLL_CORRECTION_PASSES;
                    self.schedule_caret_scroll_correction(cx);
                }
                None => self.scroll_to_cursor = false,
            }
        }

        // Outline (Typora Outline parity) + current section highlight.
        // Hidden panel: skip the O(rows) scan entirely (large docs pay it
        // per frame otherwise).
        let (outline, current_section) = if self.show_outline {
            let outline = outline_entries(rows.as_slice());
            let current = outline
                .iter()
                .rfind(|(line, _, _)| *line <= cursor.line)
                .map(|(line, _, _)| *line);
            (outline, current)
        } else {
            (Vec::new(), None)
        };

        let (stat_chars, stat_lines, sel_chars) = self.status_bar_counts();
        let vim_label = self
            .vim
            .as_ref()
            .map(|vim| vim.mode.indicator())
            .unwrap_or("Vim");
        let vim_on = self.vim.is_some();
        let show_outline = self.show_outline;
        let show_source = self.show_source;
        let focus_mode = self.focus_mode;
        let typewriter_mode = self.typewriter_mode;
        let heading_numbers_on = self.heading_numbers;
        let status = div()
            .id("live-status-bar")
            .debug_selector(|| "live-status".into())
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .mt(px(2.))
            .pt(px(6.))
            .border_t_1()
            .border_color(ui.border.opacity(0.4))
            .text_size(px(11.))
            .text_color(ui.text_muted)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("live-vim-chip")
                            .debug_selector(|| "live-vim-chip".into())
                            .cursor_pointer()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .when(vim_on, |this| {
                                this.bg(ui.accent.opacity(0.15)).text_color(ui.accent)
                            })
                            .when(!vim_on, |this| this.bg(editor_surface.opacity(0.4)))
                            .hover(|this| this.bg(editor_hover))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.toggle_vim(window, cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .child(vim_label),
                    )
                    .child(format!("行 {}, 列 {}", cursor.line + 1, cursor.col + 1))
                    .child(
                        div()
                            .id("live-stats-chip")
                            .debug_selector(|| "live-stats-chip".into())
                            .cursor_pointer()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .when(self.stats_popover_open, |this| {
                                this.bg(ui.accent.opacity(0.15)).text_color(ui.accent)
                            })
                            .hover(|this| this.bg(editor_hover))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.stats_popover_open = !this.stats_popover_open;
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            )
                            .child(format!("共 {stat_chars} 字 · {stat_lines} 行")),
                    )
                    .when_some(sel_chars, |this, n| {
                        this.child(
                            div()
                                .text_color(ui.text_muted.opacity(0.8))
                                .child(format!("已选 {n} 字")),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    // 全宽：单个按钮切换整个文档的渲染宽度（未选中 = 标宽
                    // 780px 阅读窄栏，选中 = 所有行铺满编辑器宽度）。选中态
                    // 高亮，与「源码」「大纲」同款样式。
                    .child(
                        div()
                            .id("live-width-toggle")
                            .debug_selector(|| "live-width-toggle".into())
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .text_color(if wide_doc { ui.accent } else { ui.text_muted })
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child("全宽")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.toggle_wide_doc(cx);
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("live-source-toggle")
                            .debug_selector(|| "live-source-toggle".into())
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .text_color(if show_source {
                                ui.accent
                            } else {
                                ui.text_muted
                            })
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child("源码")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.toggle_show_source(cx);
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("live-outline-toggle")
                            .debug_selector(|| "live-outline-toggle".into())
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .text_color(if show_outline {
                                ui.accent
                            } else {
                                ui.text_muted
                            })
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child("大纲")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.show_outline = !this.show_outline;
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("live-focus-toggle")
                            .debug_selector(|| "live-focus-toggle".into())
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .text_color(if focus_mode { ui.accent } else { ui.text_muted })
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child("专注")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.focus_mode = !this.focus_mode;
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("live-typewriter-toggle")
                            .debug_selector(|| "live-typewriter-toggle".into())
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .text_color(if typewriter_mode {
                                ui.accent
                            } else {
                                ui.text_muted
                            })
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child("打字机")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.typewriter_mode = !this.typewriter_mode;
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("live-numbers-toggle")
                            .debug_selector(|| "live-numbers-toggle".into())
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .text_color(if heading_numbers_on {
                                ui.accent
                            } else {
                                ui.text_muted
                            })
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child("编号")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.heading_numbers = !this.heading_numbers;
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            ),
                    ),
            );

        // Toggleable outline side panel: click jumps (focus kept).
        let outline_panel = show_outline.then(|| {
            div()
                .id("live-outline")
                .w(px(230.))
                .h_full()
                .flex_shrink_0()
                .border_l_1()
                .border_color(ui.border.opacity(0.5))
                .bg(editor_surface)
                .flex()
                .flex_col()
                .py_4()
                .child(
                    div()
                        .px(px(12.))
                        .mb_2()
                        .text_size(px(12.))
                        .font_weight(gpui::FontWeight(600.))
                        .text_color(ui.text_muted)
                        .child("大纲"),
                )
                .child(if outline.is_empty() {
                    div()
                        .px(px(12.))
                        .text_size(px(12.))
                        .text_color(ui.text_muted.opacity(0.6))
                        .child("暂无标题")
                        .into_any_element()
                } else {
                    div()
                        .id("live-outline-list")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .px(px(6.))
                        .children(outline.iter().map(|(line, level, title)| {
                            let line = *line;
                            let current = Some(line) == current_section;
                            div()
                                .id(("live-outline-item", line))
                                .pl(px(6. + (*level as f32 - 1.) * 12.))
                                .pr(px(6.))
                                .py(px(3.))
                                .rounded(px(6.))
                                .text_size(px(12.))
                                .whitespace_nowrap()
                                .truncate()
                                .overflow_hidden()
                                .cursor_pointer()
                                .text_color(if current { ui.accent } else { ui.text })
                                .when(current, |this| this.bg(ui.accent.opacity(0.12)))
                                .hover(|this| this.bg(ui.tab_hover_background))
                                .child(title.clone())
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _e, window, cx| {
                                        window.focus(&this.focus, cx);
                                        this.edit(cx, |m| m.move_to(line, 0, false));
                                        cx.notify();
                                        cx.stop_propagation();
                                    }),
                                )
                                .into_any_element()
                        }))
                        .into_any_element()
                })
        });

        // Find bar (Typora Cmd+F parity): query + count + prev/next/close,
        // option chips, collapsible replace row. Fixed above the content.
        // Slash `/` 语法块补全浮层（Notion/Typora 风格）：跟随光标所在行的 `/` 坐标
        // 悬浮在下方（贴近底部时自动翻转到上方），可上下键滚动切换，不挤占文档流。
        let slash_overlay: Option<gpui::AnyElement> = active_slash.zip(slash_menu_pos).map(
            |((_query, items), (position, anchor))| {
                let sel = self.slash_index.min(items.len() - 1);
                let mut bar = div()
                    .id("live-slash-bar")
                    .debug_selector(|| "live-slash-bar".into())
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .w(px(260.))
                    .max_h(px(300.))
                    .overflow_y_scroll()
                    .track_scroll(&self.slash_scroll)
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .p(px(4.))
                    .rounded(px(8.))
                    .bg(editor_float)
                    .border_1()
                    .border_color(ui.border.opacity(0.65))
                    .shadow_md();
                for (i, cmd_ix) in items.iter().copied().enumerate() {
                    let cmd = &SLASH_COMMANDS[cmd_ix];
                    let (title, hint) = (cmd.title, cmd.hint);
                    let active = i == sel;
                    let item = div()
                        .id(("live-slash", cmd_ix))
                        .debug_selector(|| "live-slash-item".into())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .flex_shrink_0()
                        .w_full()
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .when(active, |this| this.bg(ui.accent.opacity(0.12)))
                        .hover(|this| this.bg(ui.tab_hover_background))
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(if active { ui.accent } else { ui.text })
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(ui.text_muted.opacity(0.7))
                                .child(hint),
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _e, window, cx| {
                                window.focus(&this.focus, cx);
                                this.slash_index = i;
                                this.apply_slash(cmd_ix, cx);
                                cx.stop_propagation();
                            }),
                        );
                    bar = bar.child(item);
                }
                gpui::deferred(
                    gpui::anchored()
                        .position(position)
                        .anchor(anchor)
                        .snap_to_window_with_margin(px(8.0))
                        .child(bar),
                )
                .with_priority(100)
                .into_any_element()
            },
        );

        // 链接/图片/锚点路径补全浮层：与 Slash 菜单同款跟随光标定位浮层。
        let suggest_overlay: Option<gpui::AnyElement> = active_suggest.zip(suggest_menu_pos).map(
            |((ctx, items), (position, anchor))| {
                let sel = self.suggest_index.min(items.len() - 1);
                let mut bar = div()
                    .id("live-suggest-bar")
                    .debug_selector(|| "live-suggest-bar".into())
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .w(px(300.))
                    .max_h(px(280.))
                    .overflow_y_scroll()
                    .track_scroll(&self.suggest_scroll)
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .p(px(4.))
                    .rounded(px(8.))
                    .bg(editor_float)
                    .border_1()
                    .border_color(ui.border.opacity(0.65))
                    .shadow_md();
                for (i, item) in items.iter().cloned().enumerate() {
                    let active = i == sel;
                    let ctx_for_click = ctx.clone();
                    bar = bar.child(
                        div()
                            .id(("live-suggest", i))
                            .debug_selector(move || format!("live-suggest-{i}"))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .flex_shrink_0()
                            .w_full()
                            .px(px(8.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .when(active, |this| this.bg(ui.accent.opacity(0.12)))
                            .hover(|this| this.bg(ui.tab_hover_background))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .text_color(if active { ui.accent } else { ui.text })
                                    .child(item.label.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(ui.text_muted.opacity(0.7))
                                    .child(item.detail.clone()),
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.suggest_index = i;
                                    this.apply_suggestion(&ctx_for_click, &item, cx);
                                    cx.stop_propagation();
                                }),
                            ),
                    );
                }
                gpui::deferred(
                    gpui::anchored()
                        .position(position)
                        .anchor(anchor)
                        .snap_to_window_with_margin(px(8.0))
                        .child(bar),
                )
                .with_priority(100)
                .into_any_element()
            },
        );

        // 选区格式工具栏浮层（Bold/Italic/Strike/Code/Highlight/Link），
        // 只在视图聚焦且有**单行选区**时出现；按钮不抢焦点、不打开新撤销步。
        let selection_toolbar = selection_toolbar_pos.map(|(position, anchor)| {
            let mk_fmt = |label: &'static str, sel: &'static str, mark: &'static str| {
                let ent = entity.clone();
                let mark = mark.to_string();
                div()
                    .id(format!("live-sel-fmt-{sel}"))
                    .debug_selector(move || format!("live-sel-fmt-{sel}"))
                    .px(px(7.0))
                    .py(px(3.0))
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .line_height(px(16.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(ui.text)
                    .hover(|s| s.bg(ui.tab_hover_background).text_color(ui.accent))
                    .child(label)
                    .on_mouse_down(
                        MouseButton::Left,
                        move |_: &MouseDownEvent, _: &mut Window, cx: &mut gpui::App| {
                            cx.stop_propagation();
                            let mark = mark.clone();
                            ent.update(cx, |v, cx| v.apply_format_mark(&mark, cx));
                        },
                    )
            };
            let link_ent = entity.clone();
            let link_btn = div()
                .id("live-sel-fmt-link")
                .debug_selector(|| "live-sel-fmt-link".into())
                .px(px(7.0))
                .py(px(3.0))
                .rounded(px(5.0))
                .cursor_pointer()
                .text_size(px(12.0))
                .line_height(px(16.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(ui.text)
                .hover(|s| s.bg(ui.tab_hover_background).text_color(ui.accent))
                .child("链接")
                .on_mouse_down(
                    MouseButton::Left,
                    move |_: &MouseDownEvent, _: &mut Window, cx: &mut gpui::App| {
                        cx.stop_propagation();
                        link_ent.update(cx, |v, cx| v.apply_format_link(cx));
                    },
                );
            let bar = div()
                .id("live-selection-toolbar")
                .debug_selector(|| "live-selection-toolbar".into())
                .flex()
                .items_center()
                .gap(px(1.0))
                .px(px(4.0))
                .py(px(3.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(ui.border.opacity(0.65))
                .bg(editor_float)
                .child(mk_fmt("B", "bold", "**"))
                .child(mk_fmt("I", "italic", "*"))
                .child(mk_fmt("S", "strike", "~~"))
                .child(mk_fmt("</>", "code", "`"))
                .child(mk_fmt("H", "highlight", "=="))
                .child(link_btn);
            gpui::deferred(
                gpui::anchored()
                    .position(position)
                    .anchor(anchor)
                    .snap_to_window_with_margin(px(8.0))
                    .child(bar),
            )
            .with_priority(100)
            .into_any_element()
        });

        // 图片拖拽缩放时的尺寸预览胶囊（跟随鼠标）。
        let image_resize_preview = self.image_resize.as_ref().filter(|r| r.dragging).map(|r| {
            let w = r.width.round().max(1.0) as u32;
            let h = (r.width / r.ratio).round().max(1.0) as u32;
            let pill = div()
                .id("live-image-resize-preview")
                .debug_selector(|| "live-image-resize-preview".into())
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .bg(ui.accent)
                .text_size(px(11.0))
                .line_height(px(14.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(gpui::white())
                .child(format!("{w} × {h}"));
            gpui::deferred(
                gpui::anchored()
                    .position(gpui::point(
                        px(f32::from(r.pointer.x)),
                        px(f32::from(r.pointer.y) - 12.0),
                    ))
                    .anchor(gpui::Anchor::BottomCenter)
                    .snap_to_window_with_margin(px(8.0))
                    .child(pill),
            )
            .with_priority(100)
            .into_any_element()
        });

        // 代码块语言徽章下拉菜单浮层（PopupMenu）。
        let code_lang_overlay = self
            .code_lang_menu
            .clone()
            .zip(self.code_lang_menu_position)
            .map(|(menu, position)| {
                let menu_focus = menu.focus_handle(cx);
                if !menu_focus.contains_focused(window, cx) {
                    menu_focus.focus(window, cx);
                }
                gpui::deferred(
                    gpui::anchored()
                        .position(position)
                        .anchor(gpui::Anchor::TopLeft)
                        .snap_to_window_with_margin(px(8.0))
                        .child(menu),
                )
                .with_priority(100)
                .into_any_element()
            });

        // 菜单刚关闭（Esc / 点菜单项 / 点别处）：焦点还悬在已卸载的菜单句柄
        // 上，这里把它还回编辑器，键盘输入才不会失联。
        if self.code_lang_menu_restore_focus && self.code_lang_menu.is_none() {
            self.code_lang_menu_restore_focus = false;
            window.focus(&self.focus, cx);
        }

        // 横向滚动条收帧：淘汰文档里已不存在的块（`wide_anchors` 就是全部
        // 可能带横向条的块）。滚出窗口/切源码视图的块保留句柄与滚动位置。
        self.h_scroll.end_frame(&geometry.wide_anchors);
        // 「全宽」状态按块首行记账，行号会随编辑漂移 —— 收帧时裁到仍存在的块。
        self.prune_wide_blocks();
        self.prune_folded_headings();

        let focus_active_el_ix = if self.focus_mode { caret_el_ix } else { None };

        // 文末脚注汇总卡片（MVP：定义行仍保留原位置，额外在底部汇总一份可
        // 点击回跳的清单；show_source 源码模式不显示）。
        if !self.show_source && !rows.is_empty() {
            let mut defs: Vec<(usize, usize, String, Option<usize>)> = Vec::new();
            for row in rows.iter() {
                let Block::FootnoteDef {
                    label_start,
                    label_end,
                    content,
                } = &row.block
                else {
                    continue;
                };
                let Some(src) = self.buffer.line(row.line) else {
                    continue;
                };
                let label = src.get(*label_start..*label_end).unwrap_or("");
                let norm = inline::norm_label(label);
                let number = footnote_numbers
                    .get(&norm)
                    .copied()
                    .unwrap_or(defs.len() + 1);
                let needle = format!("[^{label}]");
                let ref_line = rows.iter().find_map(|r| {
                    if matches!(r.block, Block::FootnoteDef { .. }) {
                        return None;
                    }
                    let line_str = self.buffer.line(r.line)?;
                    line_str.contains(&needle).then_some(r.line)
                });
                let text = src.get(*content..).unwrap_or("").trim().to_string();
                defs.push((row.line, number, text, ref_line));
            }
            if !defs.is_empty() {
                let mut card = div()
                    .id("live-footnote-summary")
                    .debug_selector(|| "live-footnote-summary".into())
                    .w_full()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .my_3()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(ui.border.opacity(0.5))
                    .bg(editor_surface)
                    .px(px(14.))
                    .py(px(10.))
                    .text_size(px(13.5))
                    .line_height(rems(1.55))
                    .child(
                        div()
                            .pb(px(4.))
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(ui.text_muted)
                            .child("脚注"),
                    );
                for (def_line, num, text, ref_line) in defs {
                    card = card.child(
                        div()
                            .id(("live-footnote-summary-item", def_line))
                            .debug_selector(|| "live-footnote-summary-item".into())
                            .w_full()
                            .flex()
                            .items_start()
                            .gap_1()
                            .rounded(px(4.))
                            .px(px(2.))
                            .py(px(1.))
                            .cursor_pointer()
                            .hover(|s| s.bg(ui.tab_hover_background))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _e, window, cx| {
                                    window.focus(&this.focus, cx);
                                    this.jump_to_line(def_line, cx);
                                    cx.notify();
                                    cx.stop_propagation();
                                }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(4.))
                                    .rounded(px(4.))
                                    .bg(colors.accent.opacity(0.12))
                                    .text_size(px(12.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(colors.accent)
                                    .child(format!("[{num}]")),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_color(ui.text.opacity(0.9))
                                    .child(text),
                            )
                            .when_some(ref_line, |this, target_line| {
                                this.child(
                                    div()
                                        .id(("live-footnote-backref", def_line))
                                        .debug_selector(|| "live-footnote-backref".into())
                                        .flex_shrink_0()
                                        .px(px(4.))
                                        .rounded(px(4.))
                                        .text_size(px(12.))
                                        .text_color(ui.text_muted)
                                        .hover(|s| {
                                            s.bg(colors.accent.opacity(0.14))
                                                .text_color(colors.accent)
                                        })
                                        .child("↩")
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _e, window, cx| {
                                                window.focus(&this.focus, cx);
                                                this.jump_to_line(target_line, cx);
                                                cx.notify();
                                                cx.stop_propagation();
                                            }),
                                        ),
                                )
                            }),
                    );
                }
                row_els.push(card.into_any_element());
            }
        }

        // Preview-parity container: centered 780px column, no editor chrome.
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("LiveMarkdown");
        if let Some(vim) = self.vim.as_ref() {
            vim.extend_key_context(&mut key_context);
        } else {
            key_context.add(crate::editor::vim::NO_VIM_CONTEXT);
        }
        let vim_action_entity = cx.entity();
        div()
            .id("live-markdown")
            .key_context(key_context)
            .on_action(window.listener_for(&vim_action_entity, Self::vim_change_to_end_of_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_1))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_2))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_3))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_4))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_5))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_6))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_7))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_8))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_count_9))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_delete_char))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_delete_to_end_of_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_down))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_end_of_document))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_end_of_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_first_non_whitespace))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_first_non_whitespace_down))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_half_page_down))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_half_page_up))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_indent))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_insert_after))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_insert_before))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_insert_end_of_line))
            .on_action(
                window.listener_for(&vim_action_entity, Self::vim_insert_first_non_whitespace),
            )
            .on_action(window.listener_for(&vim_action_entity, Self::vim_join_lines))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_left))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_matching_bracket))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_next_word_end))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_next_word_start))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_normal_mode))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_object_key_action))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_object_word))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_open_line_above))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_open_line_below))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_outdent))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_page_down))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_page_up))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_paste_after))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_paste_before))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_previous_word_start))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_change))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_delete))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_find_after))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_find_backward))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_find_before))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_find_forward))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_jump_mark))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_jump_mark_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_object_around))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_object_inner))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_register))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_replace))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_set_mark))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_push_yank))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_redo))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_repeat_change))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_repeat_find))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_repeat_find_reversed))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_reselect_visual))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_right))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_search_next))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_search_prev))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_search_word_backward))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_search_word_forward))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_start_of_document))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_start_of_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_substitute_char))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_substitute_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_toggle_case))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_toggle_comment))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_undo))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_up))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_change))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_char))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_delete))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_indent))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_line))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_outdent))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_swap_ends))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_visual_yank))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_window_bottom))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_window_middle))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_window_top))
            .on_action(window.listener_for(&vim_action_entity, Self::vim_yank_line))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.on_key(event, window, cx);
            }))
            // Dead-zone fallback: clicks no row element claimed (margins,
            // card paddings, past-EOL areas) land the cursor on the nearest
            // line. Runs after every row handler (registration order), so
            // claimed clicks never reach it.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.on_fallback_mouse_down(event, window, cx);
                }),
            )
            // OS 文件拖拽投放：图片文件导入 assets 并插入引用（Typora parity）。
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                if this.read_only {
                    return;
                }
                if this.drop_image_files(paths.paths(), cx) {
                    this.after_edit(cx);
                }
            }))
            // 图片拖拽缩放：拖动中实时更新预览宽度，松手（落在视图内）改写源。
            .on_drag_move::<ImageResizeDrag>(cx.listener(
                |this, event: &gpui::DragMoveEvent<ImageResizeDrag>, _window, cx| {
                    this.update_image_resize(event.event.position, cx);
                },
            ))
            .on_drop(cx.listener(|this, _drag: &ImageResizeDrag, _window, cx| {
                this.finish_image_resize(cx);
            }))
            .on_action(cx.listener(|this, _: &Copy, _window, cx| {
                if let Some(t) = this.selected_source_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(t));
                }
            }))
            .on_action(cx.listener(|this, _: &SelectAll, _window, cx| {
                this.edit(cx, |m| m.select_all());
                cx.notify();
            }))
            .flex()
            .justify_center()
            .size_full()
            .overflow_hidden()
            .bg(editor_bg)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .relative()
                            .flex()
                            .flex_col()
                            .w_full()
                            .pt_8()
                            .pb_2()
                            .h_full()
                            .overflow_hidden()
                            // 查找面板 / slash 菜单 / 状态条跟随自定义阅读窄栏
                            //（默认 780px 居中）；正文行各自决定宽度，见下面的
                            // 「全宽」包装。文档级全宽时三者同样铺满。
                            .when_some(self.search_panel.clone(), |this, panel| {
                                let rw = self.reading_width;
                                this.child(if wide_doc {
                                    wide_row(center_narrow(panel.into_any_element(), rw))
                                } else {
                                    center_narrow(panel.into_any_element(), rw)
                                })
                            })
                            .child({
                                let rw = self.reading_width;
                                let menu_ent = cx.entity();
                                let menu_ro = self.read_only;
                                let menu_has_sel = self.buffer.selection().is_some();
                                div()
                                    .relative()
                                    .w_full()
                                    .flex_1()
                                    .min_h_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .id("live-markdown-content")
                                            .debug_selector(|| "live-markdown-content".into())
                                            .text_size(style.base_text_style.font_size)
                                            .font_family(style.base_text_style.font_family.clone())
                                            .font_weight(style.base_text_style.font_weight)
                                            .line_height(style.paragraph_line_height_value())
                                            .flex()
                                            .flex_col()
                                            .w_full()
                                            .flex_1()
                                            .min_h_0()
                                            .overflow_y_scroll()
                                            // **必须限制到 y 轴。** gpui 的滚动监听
                                            // （`div.rs` 的 `paint_scroll_listener`）
                                            // 在「只开一个轴且未限制轴」时会把**另一个
                                            // 轴**的增量喂给本轴：这里只开 y，于是触控板
                                            // 横扫的 x 分量被当成纵向增量——用户看到的是
                                            // 「左右滑动文档内容却上下滚」。开了限制后，
                                            // 手势按起始主导轴锁定，横滑不再纵向滚动。
                                            .restrict_scroll_to_axis()
                                            .track_scroll(&self.scroll)
                                            // 每行一个包装：默认居中在自定义阅读窄栏里，
                                            // 「全宽」块（`wide_rows`）占满编辑器宽度。
                                            // 文档级全宽时**所有行**都走全宽包装。
                                            .children(row_els.into_iter().enumerate().map(
                                                move |(ix, el)| {
                                                    let el = if let Some(active) =
                                                        focus_active_el_ix
                                                        && active != ix
                                                    {
                                                        div()
                                                            .opacity(0.3)
                                                            .child(el)
                                                            .into_any_element()
                                                    } else {
                                                        el
                                                    };
                                                    if table_rows.contains(&ix) {
                                                        div()
                                                            .w_full()
                                                            .flex_shrink_0()
                                                            .when(wide_doc, |this| this.px_4())
                                                            .when(!wide_doc, |this| this.px_8())
                                                            .debug_selector(|| {
                                                                "live-table-row".into()
                                                            })
                                                            .child(el)
                                                            .into_any_element()
                                                    } else if wide_doc || wide_rows.contains(&ix) {
                                                        wide_row(el)
                                                    } else {
                                                        center_narrow(el, rw)
                                                    }
                                                },
                                            )),
                                    )
                                    // 纵向滚动条：贴内容区右缘的覆盖层（与代码编辑器
                                    // 同款）。挂在滚动容器**外面** —— 挂进内容里会跟着
                                    // 内容一起滚走。
                                    .child(
                                        div()
                                            .id("live-vscroll-bar")
                                            .debug_selector(|| "live-vscroll-bar".into())
                                            .absolute()
                                            .top_0()
                                            .bottom_0()
                                            .right_0()
                                            .w(BAR_THICKNESS)
                                            .child(scroll_bar(
                                                gpui::Axis::Vertical,
                                                v_state,
                                                self.scroll.clone(),
                                                ui.border.opacity(0.7),
                                                ui.border_strong,
                                                // 只认 thumb：轨道压在内容右缘，
                                                // 轨道点击会把「点行尾」吃掉。
                                                false,
                                            )),
                                    )
                                    .context_menu("live-body-menu", move |menu, _window, _cx| {
                                        body_context_menu(menu, menu_ent.clone(), menu_ro, menu_has_sel)
                                    })
                            })
                            .when(self.stats_popover_open, |this| {
                                let stats = export::compute_stats(&self.buffer.text());
                                let pop = div()
                                    .id("live-stats-popover")
                                    .debug_selector(|| "live-stats-popover".into())
                                    .absolute()
                                    .bottom(px(36.))
                                    .left(px(32.))
                                    .w(px(268.))
                                    .p(px(12.))
                                    .rounded(px(10.))
                                    .bg(ui.panel_background)
                                    .border_1()
                                    .border_color(ui.border_strong)
                                    .shadow_md()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.))
                                    .text_size(px(12.))
                                    .text_color(ui.text)
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .pb(px(4.))
                                            .border_b_1()
                                            .border_color(ui.border.opacity(0.5))
                                            .child(
                                                div()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .child("文档统计"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(ui.text_muted)
                                                    .child(format!("约 {} 分钟阅读", stats.reading_minutes)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .justify_between()
                                            .child(div().text_color(ui.text_muted).child("词数"))
                                            .child(format!("{}", stats.words)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .justify_between()
                                            .child(div().text_color(ui.text_muted).child("字符（不含空白）"))
                                            .child(format!("{}", stats.chars_without_spaces)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .justify_between()
                                            .child(div().text_color(ui.text_muted).child("字符（含空白）"))
                                            .child(format!("{}", stats.chars_with_spaces)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .justify_between()
                                            .child(div().text_color(ui.text_muted).child("段落 / 行数"))
                                            .child(format!("{} 段 · {} 行", stats.paragraphs, stats.lines)),
                                    )
                                    .child(
                                        div()
                                            .pt(px(6.))
                                            .mt(px(2.))
                                            .border_t_1()
                                            .border_color(ui.border.opacity(0.5))
                                            .flex()
                                            .flex_row()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .id("live-stats-export-html")
                                                    .flex_1()
                                                    .py(px(4.))
                                                    .rounded(px(6.))
                                                    .bg(editor_surface)
                                                    .hover(|s| s.bg(editor_hover))
                                                    .cursor_pointer()
                                                    .text_center()
                                                    .text_size(px(11.))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.stats_popover_open = false;
                                                            this.export_html(cx);
                                                            cx.notify();
                                                            cx.stop_propagation();
                                                        }),
                                                    )
                                                    .child("导出 HTML"),
                                            )
                                            .child(
                                                div()
                                                    .id("live-stats-export-pdf")
                                                    .flex_1()
                                                    .py(px(4.))
                                                    .rounded(px(6.))
                                                    .bg(editor_surface)
                                                    .hover(|s| s.bg(editor_hover))
                                                    .cursor_pointer()
                                                    .text_center()
                                                    .text_size(px(11.))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.stats_popover_open = false;
                                                            this.export_pdf(cx);
                                                            cx.notify();
                                                            cx.stop_propagation();
                                                        }),
                                                    )
                                                    .child("导出 PDF"),
                                            ),
                                    );
                                this.child(pop)
                            })
                            .child(if wide_doc {
                                wide_row(status.into_any_element())
                            } else {
                                center_narrow(status.into_any_element(), self.reading_width)
                            }),
                    ),
            )
            .when_some(outline_panel, |this, panel| this.child(panel))
            .when_some(code_lang_overlay, |this, menu| this.child(menu))
            .when_some(slash_overlay, |this, bar| this.child(bar))
            .when_some(suggest_overlay, |this, bar| this.child(bar))
            .when_some(selection_toolbar, |this, bar| this.child(bar))
            .when_some(image_resize_preview, |this, el| this.child(el))
            .when_some(self.render_lightbox_overlay(cx), |this, el| this.child(el))
    }
}

/// 把一行元素居中放进自定义阅读窄栏（默认 780px，可在设置中调整 560–1400px）。
fn center_narrow(el: gpui::AnyElement, reading_width: f32) -> gpui::AnyElement {
    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .justify_center()
        .child(
            div()
                .w_full()
                .max_w(px(reading_width.clamp(560.0, 1400.0)))
                .px_8()
                .child(el),
        )
        .into_any_element()
}

/// 把一行元素铺满编辑器宽度（「全宽」版式）。
///
/// 与逐块「全宽」（表格 / mermaid 卡片）同一套包装：`px_4` 留出与窄栏
/// `px_8` 相称的呼吸空间。文档级全宽时所有行都走这里。
fn wide_row(el: gpui::AnyElement) -> gpui::AnyElement {
    div()
        .w_full()
        .flex_shrink_0()
        .px_4()
        .debug_selector(|| "live-wide-row".into())
        .child(el)
        .into_any_element()
}

#[cfg(test)]
mod mermaid_window_tests {
    use super::*;

    /// 回归：**只有视口内的 mermaid 块才允许渲染**。
    ///
    /// 旧实现每帧对所有块（含视口外）调 `ensure`，而缓存会把上一帧 ensure
    /// 到的块整批保留——于是打开一篇 16 张图的文档 = 16 张栅格纹理常驻
    /// （实测 180–340 MB），而且关掉标签后要等 atlas 淘汰才回落。
    #[test]
    fn only_visible_mermaid_blocks_are_rendered() {
        // 造一篇 30 个 mermaid 栅栏、每块之间夹正文的文档。
        let mut doc = String::new();
        for i in 0..30 {
            doc.push_str(&format!(
                "段落 {i}\n\n```mermaid\nflowchart LR\n  A{i}[节点] --> B{i}\n```\n\n"
            ));
        }
        let lines: Vec<Line> = crate::editor::markdown_live::model::lines_from_text(&doc);
        let rows = crate::editor::markdown_live::reveal::plan_document(
            &lines,
            Reveal {
                cursor: Pos::new(0, 0),
                selection: None,
                focused: false,
                read_only: false,
                ..Default::default()
            },
        );
        let planned: Vec<Rc<PlannedRow>> = rows.into_iter().map(Rc::new).collect();
        let geometry = PlanGeometry::build_owned(&planned, &lines);
        assert!(
            geometry.mermaid_blocks.len() >= 30,
            "expected every fence to be discovered, got {}",
            geometry.mermaid_blocks.len()
        );

        // 非虚拟化（小文档）：全部都算可见。
        for block in &geometry.mermaid_blocks {
            assert!(mermaid_block_in_window(&geometry, block, None));
        }

        // 只有第一块自己所在的组在窗口内：远端那些块必须被排除。
        let first = &geometry.mermaid_blocks[0];
        let last = geometry.mermaid_blocks.last().unwrap();
        let first_group = geometry.group_of_row[first.code_rows[0]] as usize;
        assert!(
            mermaid_block_in_window(&geometry, first, Some((first_group, first_group))),
            "the block inside the window must be rendered"
        );
        assert!(
            !mermaid_block_in_window(&geometry, last, Some((0, 0))),
            "a block far below the window must not be rendered"
        );

        // 空窗口（v_lo > v_hi，滚动回弹的边界）不渲染任何块，不 panic。
        assert!(!mermaid_block_in_window(&geometry, first, Some((3, 1))));
    }
}

#[cfg(test)]
mod virtualize_gate_tests {
    use super::*;

    /// 回归：**组少不等于文档小**。
    ///
    /// 一个代码栅栏、一张表格都只是一个 group，却能装下上万行。旧判据只看
    /// group 数，于是「以长代码块为主的文档」会被判定成小文档、每帧整篇
    /// 建元素——实测一帧 50 万个图元，把 gpui 的实例缓冲顶到 128 MB 常驻。
    #[test]
    fn long_code_fence_does_not_disable_virtualization() {
        // 小文档：照旧整篇渲染。
        assert!(renders_whole_document(50, 300));
        assert!(renders_whole_document(0, 0));
        // 组很少但行很多：必须虚拟化。
        assert!(!renders_whole_document(50, 20_000));
        assert!(!renders_whole_document(1, VIRTUALIZE_ROWS + 1));
        // 兜底：没有 group 时不能虚拟化（下游 `g - 1` 会下溢），只能整篇渲染。
        assert!(renders_whole_document(0, 20_000));
        // 边界：正好在闸门上仍然整篇渲染，多一行就虚拟化。
        assert!(renders_whole_document(50, VIRTUALIZE_ROWS));
        assert!(!renders_whole_document(50, VIRTUALIZE_ROWS + 1));
        // 组很多、行不多：没必要整篇渲染，交给虚拟化。
        assert!(!renders_whole_document(VIRTUALIZE_GROUPS + 1, 500));
    }
}

#[cfg(test)]
mod live_render_tests {
    use super::*;
    use crate::editor::markdown_live::reveal::plan_document;
    use gpui::{point, size};

    const SAMPLE: &str = "# Title\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\npara text\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";
    const SHOWCASE: &str = include_str!("../../../docs/markdown-showcase.md");

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            gpui::div()
        }
    }

    /// Every non-blank planned row (code, table, quote, …) must shape to a
    /// non-zero box with the real theme + fonts + tree-sitter runs.
    #[gpui::test]
    fn live_lines_shape_with_nonzero_size(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(SAMPLE, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        // 1. Build the exact LiveLines the view would build.
        struct Case {
            label: String,
            line: LiveLine,
        }
        let cases: Vec<Case> = cx.update(|window, cx| {
            let theme = cx.theme_shared();
            let style = MarkdownStyle::themed(window, cx);
            let colors = LiveColors::resolve(&style, &theme);
            let hl = HighlightCache::new();
            let lines: Vec<Line> = crate::editor::markdown_live::model::lines_from_text(SAMPLE);
            let rows = plan_document(
                &lines,
                Reveal {
                    cursor: Pos::new(0, 0),
                    selection: None,
                    focused: false,
                    read_only: false,
                    ..Default::default()
                },
            );
            rows.iter()
                .enumerate()
                .filter(|(_, r)| !r.plan.visible.is_empty())
                .map(|(pi, r)| {
                    let base = row_base_style(&r.plan, &style);
                    let runs = runs_for_row(&r.plan, &base, &colors, &style, &hl, &theme);
                    let total: usize = runs.iter().map(|x| x.len).sum();
                    let label = format!("line {} {:?} {:?}", r.line, r.plan.kind, r.plan.visible);
                    assert_eq!(total, r.plan.visible.len(), "runs must cover {label}");
                    for run in &runs {
                        assert!(
                            run.color.a > 0.01,
                            "transparent text run for {label} (run={run:?})"
                        );
                    }
                    let line = LiveLine::new(
                        ("live-test-line", pi),
                        r.plan.visible.clone(),
                        runs,
                        r.line,
                        view.clone(),
                        false,
                        None,
                        colors.caret,
                        px(2.),
                        px(24.),
                    );
                    Case { label, line }
                })
                .collect()
        });
        assert!(!cases.is_empty(), "sample must produce rows");
        // 2. Shape each line for real: full request_layout → prepaint → paint.
        for case in cases {
            let (styled, _) = cx.draw(point(px(0.), px(0.)), size(px(700.), px(200.)), |_, _| {
                case.line
            });
            let bounds = styled.layout().bounds();
            assert!(bounds.size.width > px(0.), "zero width for {}", case.label);
            assert!(
                bounds.size.height > px(0.),
                "zero height for {}",
                case.label
            );
        }
    }

    /// M3: the measured-height cache stays a constant rolling window, not a
    /// map that grows with how far you scroll. After seeding a large range and
    /// pruning for a mid-document window, only the window ± margin survives
    /// and the out-of-window entries are gone (they were estimators-only).
    #[gpui::test]
    fn group_heights_pruned_to_rolling_window(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(SAMPLE, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        view.update(cx, |v, _| {
            // Simulate having measured every group of a very large doc as we
            // scrolled through it (index 0..50_000).
            for gi in 0..50_000usize {
                v.group_heights.insert(gi, 40.0);
            }
            assert!(v.group_heights.len() >= 50_000);
            // Now "the viewport is" around group 30_000..30_100.
            let lo = 30_000usize;
            let hi = 30_100usize;
            v.prune_group_heights(lo, hi);
            // Bounded to the window + margins, regardless of the doc size.
            assert!(v.group_heights.len() <= hi - lo + 1 + 2 * GROUP_HEIGHT_KEEP_MARGIN);
            // In-window entries survived.
            for gi in lo..=hi {
                assert!(v.group_heights.contains_key(&gi));
            }
            // Far-out entries were dropped.
            assert!(!v.group_heights.contains_key(&0));
            assert!(
                !v.group_heights
                    .contains_key(&(hi + GROUP_HEIGHT_KEEP_MARGIN + 1))
            );
            // Margin neighbors survive.
            assert!(
                v.group_heights
                    .contains_key(&lo.saturating_sub(GROUP_HEIGHT_KEEP_MARGIN))
            );
        });
    }

    /// Showcase repro: shape every row of the real showcase doc and dump
    /// heights per kind. Code rows must not collapse.
    #[gpui::test]
    fn showcase_rows_keep_sane_heights(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (host, cx) = cx
            .add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(SHOWCASE, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        struct Case {
            label: String,
            line: LiveLine,
        }
        let cases: Vec<Case> = cx.update(|window, cx| {
            let theme = cx.theme_shared();
            let style = MarkdownStyle::themed(window, cx);
            let colors = LiveColors::resolve(&style, &theme);
            let hl = HighlightCache::new();
            let lines: Vec<Line> = crate::editor::markdown_live::model::lines_from_text(SHOWCASE);
            let rows = plan_document(
                &lines,
                Reveal {
                    cursor: Pos::new(0, 0),
                    selection: None,
                    focused: false,
                    read_only: false,
                    ..Default::default()
                },
            );
            rows.iter()
                .enumerate()
                .filter(|(_, r)| !r.plan.visible.is_empty())
                .map(|(pi, r)| {
                    let base = row_base_style(&r.plan, &style);
                    let runs = runs_for_row(&r.plan, &base, &colors, &style, &hl, &theme);
                    let label = format!(
                        "L{} {:?} {:?}",
                        r.line,
                        r.plan.kind,
                        r.plan.visible.chars().take(24).collect::<String>()
                    );
                    Case {
                        label,
                        line: LiveLine::new(
                            ("live-showcase-line", pi),
                            r.plan.visible.clone(),
                            runs,
                            r.line,
                            view.clone(),
                            false,
                            None,
                            colors.caret,
                            px(2.),
                            px(24.),
                        ),
                    }
                })
                .collect()
        });
        let mut code_h = Vec::new();
        let mut body_h = Vec::new();
        for case in cases {
            let label = case.label.clone();
            let (styled, _) = cx.draw(point(px(0.), px(0.)), size(px(700.), px(200.)), |_, _| {
                case.line
            });
            let b = styled.layout().bounds();
            if label.contains("Code {") {
                code_h.push((label, b.size.height, b.size.width));
            } else if label.contains("Paragraph") {
                body_h.push(b.size.height);
            }
        }
        eprintln!("SHOWCASE code rows: {code_h:?}");
        eprintln!("SHOWCASE body heights: {body_h:?}");
        assert!(!code_h.is_empty(), "showcase must have code rows");
        for (label, h, _) in &code_h {
            assert!(*h > px(10.), "collapsed code row {label} h={h:?}");
        }
    }
}

#[cfg(test)]
mod live_frame_tests {
    use super::*;
    use crate::editor::markdown_live::reveal::plan_document;

    const SAMPLE: &str = "# Title\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\npara text\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    /// 语言徽章必须和 mermaid 卡片左上角「预览 | 源码」tab 同款：共用
    /// [`card_pill`] 的胶囊样式（同高、左偏移一致），区别只是不可点击。
    #[gpui::test]
    fn code_language_badge_matches_mermaid_tab_pill(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        const DOC: &str =
            "```rust\nfn main() {}\n```\n\n```mermaid\nflowchart TD\n    A --> B\n```\n";
        let (_host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        cx.refresh().unwrap();
        cx.run_until_parked();
        let lang = cx.debug_bounds("live-code-lang").expect("语言徽章");
        let tab = cx.debug_bounds("live-mm-tab-graph").expect("预览 tab");
        assert!(
            (f32::from(lang.size.height) - f32::from(tab.size.height)).abs() <= 0.5,
            "语言徽章与 mermaid tab 必须同高：{lang:?} vs {tab:?}"
        );
        assert!(
            (f32::from(lang.origin.x) - f32::from(tab.origin.x)).abs() <= 0.5,
            "语言徽章与 mermaid tab 必须左边对齐：{lang:?} vs {tab:?}"
        );
    }

    /// Full-frame assertions shared by all window sizes.
    fn assert_frames(cx: &mut gpui::VisualTestContext, view: &gpui::Entity<LiveMarkdownView>) {
        // Frame 1: unfocused full preview → code card + table grid present.
        cx.refresh().unwrap();
        cx.run_until_parked();
        let code = cx.debug_bounds("live-code-inner");
        let table = cx.debug_bounds("live-table-outer");
        eprintln!("F1 CODE bounds: {code:?}");
        eprintln!("F1 TABLE bounds: {table:?}");
        assert!(
            code.is_some_and(|b| b.size.height > px(0.) && b.size.width > px(0.)),
            "code card inner missing/collapsed: {code:?}"
        );
        assert!(
            table.is_some_and(|b| b.size.height > px(0.) && b.size.width > px(0.)),
            "table grid missing/collapsed: {table:?}"
        );
        // Frame 2: focused, cursor on a CODE line → the card stays and the
        // code is edited in place (Obsidian behavior; only fence lines flip
        // a block to source mode).
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
            view.update(cx, |v, cx| {
                v.edit(cx, |m| m.move_to(3, 2, false));
            });
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("live-code-inner").is_some(),
            "cursor on a code line must keep the rendered card"
        );
        // Frame 3: cursor on the opening fence line → source mode, the
        // card disappears (fences visible for editing).
        cx.update(|_window, cx| {
            view.update(cx, |v, cx| {
                v.edit(cx, |m| m.move_to(2, 3, false));
            });
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("live-code-inner").is_none(),
            "cursor on the fence line must drop the card (source mode)"
        );
    }

    /// Dynamic repro: type inside a code block and move the cursor around;
    /// code rows must keep painting after every replan (no stale caches).
    /// Since the card no longer flips while editing code (only fence lines
    /// flip it), the card must stay present the whole time.
    #[gpui::test]
    fn live_typing_keeps_code_painted(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(SAMPLE, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        // Reset the paint log so assertions below see only this test's
        // frames (it is a process-wide static).
        let _ = crate::editor::markdown_live::element::LIVE_LINE_PAINT_LOG
            .lock()
            .unwrap()
            .drain(..)
            .collect::<Vec<_>>();
        // Move cursor into the code block (line 3) and type.
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(3, 2, false));
        });
        cx.simulate_input("x");
        cx.run_until_parked();
        let painted: Vec<(usize, usize)> =
            crate::editor::markdown_live::element::LIVE_LINE_PAINT_LOG
                .lock()
                .unwrap()
                .drain(..)
                .collect();
        eprintln!("AFTER-TYPE painted: {painted:?}");
        // Card mode: the code lines render inside the card; the fence
        // lines themselves stay hidden.
        for must in [3usize, 4, 5] {
            assert!(
                painted.iter().any(|(l, _)| *l == must),
                "code line {must} missing after typing (painted={painted:?})"
            );
        }
        // (No negative "fence hidden" assertion here: the paint log is a
        // process-wide static and parallel tests pollute it. The card
        // presence below is the semantic check — a flipped block would have
        // dropped `live-code-inner`.)
        assert!(
            cx.debug_bounds("live-code-inner")
                .is_some_and(|b| b.size.height > px(50.)),
            "code card must stay while editing inside it"
        );
        // Move cursor far away (line 0): the card stays (it never left) and
        // code keeps painting.
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 0, false));
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("live-code-inner")
                .is_some_and(|b| b.size.height > px(50.)),
            "code card missing after leaving the block"
        );
        // The typed char must have stuck in the buffer.
        let text = view.read_with(cx, |v, _| v.text());
        assert!(
            text.contains("fnx ") || text.contains("fn x"),
            "typed char lost: {text:?}"
        );
    }

    /// Repro: the real showcase doc, unfocused (full preview) — code cards
    /// and table grids must all be in the render tree with real boxes.
    /// Guards the `:---` delimiter regression (left-aligned columns used to
    /// fail, so every grid fell back to raw source lines).
    /// Large docs virtualize rows: jump the cursor onto each block first so
    /// its group enters the rendered window, then assert (this also covers
    /// virtualized scrolling to far blocks).
    #[gpui::test]
    fn live_showcase_frame_renders_code_and_tables(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        const DOC: &str = include_str!("../../../docs/markdown-showcase.md");
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        let lines: Vec<Line> = DOC.split('\n').map(|l| Arc::new(l.to_string())).collect();
        let rows = plan_document(
            &lines,
            Reveal {
                cursor: Pos::new(0, 0),
                selection: None,
                focused: false,
                read_only: false,
                ..Default::default()
            },
        );
        // Code lines (not fences: the cursor on a fence flips the card to
        // source mode) and table rows to jump onto.
        let code_line = rows
            .iter()
            .find(|r| matches!(r.plan.kind, RowKind::Code { .. }))
            .map(|r| r.line);
        let table_line = rows
            .iter()
            .find(|r| matches!(r.plan.kind, RowKind::Table))
            .map(|r| r.line);
        let jump_to = |cx: &mut gpui::VisualTestContext, line: usize| {
            cx.update(|_, cx| {
                view.update(cx, |v, cx| {
                    v.edit(cx, |m| m.move_to(line, 0, false));
                });
            });
            cx.refresh().unwrap();
            cx.run_until_parked();
        };
        if let Some(line) = code_line {
            jump_to(cx, line);
            let code = cx.debug_bounds("live-code-inner");
            eprintln!("SHOWCASE CODE: {code:?}");
            assert!(
                code.is_some_and(|b| b.size.height > px(0.) && b.size.width > px(0.)),
                "showcase code card missing: {code:?}"
            );
        }
        if let Some(line) = table_line {
            jump_to(cx, line);
            let table = cx.debug_bounds("live-table-outer");
            eprintln!("SHOWCASE TABLE: {table:?}");
            assert!(
                table.is_some_and(|b| b.size.height > px(0.) && b.size.width > px(0.)),
                "showcase table grid missing: {table:?}"
            );
        }
        assert!(
            code_line.is_some() && table_line.is_some(),
            "showcase must contain code + table rows for this guard"
        );
    }

    /// Mermaid 图模式端到端：卡片默认画图（源码行不渲染）→ 源码 tab 可编辑
    /// → 回图 tab 复原；图模式下光标是禁区（移动越过、编辑被吞）。
    #[gpui::test]
    fn live_mermaid_graph_mode_and_source_tab(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        // 0:# 标题 1:空 2:```mermaid 3:A-->B 4:``` 5:空 6:尾段
        const DOC: &str = "# T\n\n```mermaid\nflowchart TD\n    A[开始] --> B[结束]\n```\n\ntail\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        // 等后台渲染落地：防抖 200ms 是 `background_executor` 的定时器，
        // 测试里必须推进假时钟才会到期（纯 sleep 不会）。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut ready = false;
        while std::time::Instant::now() < deadline {
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(250));
            cx.run_until_parked();
            if cx.debug_bounds("live-mm-graph").is_some() {
                ready = true;
                break;
            }
        }
        assert!(ready, "mermaid 图应在若干帧内渲染完成（graph 卡片出现）");
        let graph = cx.debug_bounds("live-mm-graph").expect("图卡片应有实体");
        assert!(graph.size.height > px(40.), "图卡片高度异常：{graph:?}");
        assert!(
            cx.debug_bounds("live-mm-source").is_none(),
            "图模式不该有源码卡片"
        );
        // 布局：两个 tab 与复制图标必须落在同一条水平中心线上
        //（`top 9 + 高 18` 对齐 `top 6 + py 4 + 图标 16` 的中心 18px）。
        let src_tab_b = cx.debug_bounds("live-mm-tab-src").expect("源码按钮");
        let copy_b = cx.debug_bounds("live-copy").expect("复制按钮");
        let tab_cy = src_tab_b.center().y;
        let copy_cy = copy_b.center().y;
        assert!(
            (f32::from(tab_cy) - f32::from(copy_cy)).abs() <= 1.0,
            "按钮与复制图标必须水平对齐：tab_cy={tab_cy:?} copy_cy={copy_cy:?}"
        );

        // 1) 图模式：光标不能驻留在块内（从块前一行向下移动，应直接跳到块后）。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(1, 0, false));
        });
        cx.update(|_, cx| {
            view.update(cx, |v, cx| v.move_visual(true, false, cx));
        });
        let line = view.read_with(cx, |v, _| v.buffer.cursor().line);
        assert!(
            line >= 5,
            "图模式下 Down 必须越过整个 mermaid 块（落点 line={line}）"
        );

        // 2) 图模式：落到块内的编辑（模拟搜索跳转）会被夹出块外，源码不变。
        let before = view.read_with(cx, |v, _| v.text());
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(3, 1, false));
            v.clamp_cursor_out_of_image_blocks(cx);
        });
        let line = view.read_with(cx, |v, _| v.buffer.cursor().line);
        assert!(line >= 5, "块内落点必须被夹到块外（line={line}）");
        assert_eq!(
            view.read_with(cx, |v, _| v.text()),
            before,
            "夹取不得改动文本"
        );

        // 3) 真实鼠标点击「源码」按钮：卡片切成源码、图消失，且光标可进入块内编辑。
        //（这是用户唯一允许的切换入口，必须验证点击没被文档级鼠标处理器吃掉。）
        let src_tab = cx
            .debug_bounds("live-mm-tab-src")
            .expect("源码按钮应有实体");
        cx.simulate_click(src_tab.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(
            view.read_with(cx, |v, _| v.mermaid.is_showing_code(2)),
            "点击「源码」按钮必须真的切到源码（tab 是唯一入口）"
        );
        assert!(
            cx.debug_bounds("live-mm-source").is_some(),
            "源码 tab 应显示源码卡片"
        );
        assert!(
            cx.debug_bounds("live-mm-graph").is_none(),
            "源码 tab 不该还在画图"
        );
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(3, 0, false));
            v.after_move(cx);
        });
        let line = view.read_with(cx, |v, _| v.buffer.cursor().line);
        assert_eq!(line, 3, "源码模式下光标应能进入块内（line={line}）");

        // 4) 真实点击「预览」按钮：图重新出现，光标被夹出块外。
        let graph_tab = cx
            .debug_bounds("live-mm-tab-graph")
            .expect("预览按钮应有实体");
        cx.simulate_click(graph_tab.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(
            !view.read_with(cx, |v, _| v.mermaid.is_showing_code(2)),
            "点击「预览」按钮必须切回图模式"
        );
        assert!(
            cx.debug_bounds("live-mm-graph").is_some(),
            "回预览应恢复图卡片"
        );
        let line = view.read_with(cx, |v, _| v.buffer.cursor().line);
        assert!(
            !(2..=5).contains(&line),
            "切回预览后光标必须被夹出隐藏源码区（line={line}）"
        );

        // 5) 全文档源码模式（Cmd+/ 同一开关）关闭时同样要夹光标：先开源码、
        // 把光标放进块内、再关掉，光标不得滞留在隐藏区。
        view.update(cx, |v, cx| {
            v.toggle_show_source(cx);
            v.edit(cx, |m| m.move_to(3, 0, false));
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        let line = view.read_with(cx, |v, _| v.buffer.cursor().line);
        assert_eq!(line, 3, "全文档源码模式下光标应能进入块内（line={line}）");
        view.update(cx, |v, cx| v.toggle_show_source(cx));
        cx.refresh().unwrap();
        cx.run_until_parked();
        let line = view.read_with(cx, |v, _| v.buffer.cursor().line);
        assert!(
            !(2..=5).contains(&line),
            "关闭全文档源码模式后光标必须被夹出隐藏区（line={line}）"
        );
    }

    /// 表格格内编辑：点击单元格 → 光标落在格内（不整块跳源码）→ 打字只改
    /// 该格；Tab 跨格（末格加行）、Esc 不退出表格；`Cmd+/` 仍可看整块源码。
    #[gpui::test]
    fn live_table_cell_editing_stays_in_grid(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        // 0:表头 1:分隔 2:数据 3:数据 4:空 5:尾段
        const DOC: &str = "| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\ntail\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        // 未聚焦光标在第 0 行（表头）→ 网格照常渲染，不退回源码。
        assert!(
            cx.debug_bounds("live-table-outer").is_some(),
            "表格必须渲染成网格"
        );

        // 1) 点击第 2 行第 2 格（`2`）→ 光标落在格内，网格仍在。
        // 先把光标放进目标格（点击需要 bounds，bounds 只在该格是活动格时
        // 才有探针，所以先用编辑接口定位，再断言点击路径本身）。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 2, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        let cell = cx
            .debug_bounds("live-table-active-2-0")
            .expect("第 2 行第 1 格应为活动格");
        cx.simulate_click(cell.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("live-table-outer").is_some(),
            "点击单元格后网格必须保留（不退回源码行）"
        );
        let (line, col) = view.read_with(cx, |v, _| {
            let c = v.buffer.cursor();
            (c.line, c.col)
        });
        assert_eq!(line, 2, "光标应落在被点的数据行");
        assert!(
            (1..=11).contains(&col),
            "光标应落在该行某个格内（col={col}）"
        );

        // 2) 打字只改被点的那一格（line 2 的某一格），其他行不动。
        let line_before = view.read_with(cx, |v, _| v.buffer.line(2).unwrap_or("").to_string());
        cx.simulate_input("9");
        cx.run_until_parked();
        let text = view.read_with(cx, |v, _| v.text());
        let line_after = view.read_with(cx, |v, _| v.buffer.line(2).unwrap_or("").to_string());
        assert_ne!(line_before, line_after, "打字必须改到被点的行：{text:?}");
        assert!(
            line_after.contains('9'),
            "插入的字符应在该行：{line_after:?}"
        );
        assert!(
            text.contains("| A | B |"),
            "Winc 不自动重排：源表格保持原样：{text:?}"
        );
        assert!(text.contains("| 3 | 4 |"), "其他数据行结构不变：{text:?}");
        assert_eq!(
            text.lines().count(),
            6,
            "打字不得破坏表格结构（不新增/删除行）：{text:?}"
        );

        // 3) Tab 跨格：光标移动到下一个格位（同行下一格，或跨到下一行首格）。
        let (line_b, col_b) = view.read_with(cx, |v, _| {
            let c = v.buffer.cursor();
            (c.line, c.col)
        });
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        let (line_a, col_a) = view.read_with(cx, |v, _| {
            let c = v.buffer.cursor();
            (c.line, c.col)
        });
        assert!(
            (line_a, col_a) != (line_b, col_b),
            "Tab 必须把光标移到另一个格位（{line_b},{col_b} → {line_a},{col_a}）"
        );
        assert!(line_a <= 3, "Tab 不得离开表格（line={line_a}）");

        // 4) Esc：Typora 在表格里**不退出表格**（只关弹窗/清选区），光标
        // 留在格内、文本不变。
        let before = view.read_with(cx, |v, _| v.text());
        let line_before = view.read_with(cx, |v, _| v.buffer.cursor().line);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        let line = view.read_with(cx, |v, _| v.buffer.cursor().line);
        assert_eq!(line, line_before, "Esc 不该把光标移出表格（Typora 语义）");
        assert_eq!(
            view.read_with(cx, |v, _| v.text()),
            before,
            "Esc 不得改动文本"
        );

        // 5) Enter：移到**下方同列**格（Typora），不是插入新行。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 2, false));
            v.after_move(cx);
        });
        let rows_before = view.read_with(cx, |v, _| v.buffer.line_count());
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let (line, col) = view.read_with(cx, |v, _| {
            let c = v.buffer.cursor();
            (c.line, c.col)
        });
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.line_count()),
            rows_before,
            "Enter 不该改变行数（Typora：移到下方同列格）"
        );
        assert!(line > 2, "Enter 应移到下方单元格（line={line}, col={col}）");

        // 6) Cmd/Ctrl+Enter：在当前行下方插入空行（Typora）。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 2, false));
            v.after_move(cx);
        });
        let rows_before = view.read_with(cx, |v, _| v.buffer.line_count());
        cx.simulate_keystrokes("cmd-enter");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.line_count()),
            rows_before + 1,
            "Cmd+Enter 应插入一行（Typora）"
        );
    }

    /// Typora 表格键盘语义：Cmd+A 只选当前格、格首退格跳到上一格末（不合并）、
    /// 格边界上左右键纵向换行（spec #8）、上下键按列索引。
    #[gpui::test]
    fn live_table_typora_keyboard_semantics(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        // 0:表头 1:分隔 2:数据 3:数据
        const DOC: &str = "| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\ntail\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });

        // 1) Cmd+A：只选当前格内容（`2`），不是整行/整文档。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 8, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("cmd-a");
        cx.run_until_parked();
        let sel = view.read_with(cx, |v, _| v.buffer.selection());
        let text = view.read_with(cx, |v, _| v.selected_source_text());
        assert!(sel.is_some(), "Cmd+A 应产生选区");
        assert_eq!(
            text.as_deref(),
            Some("2"),
            "Cmd+A 在表格里只选当前格内容（Typora）"
        );

        // 2) spec #12 哨兵退格：**非空**格首按退格 → 消费但什么都不做
        //    （不删字符、不合并、也不跳格）。
        let before = view.read_with(cx, |v, _| v.text());
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 6, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("backspace");
        cx.run_until_parked();
        let (line, col) = view.read_with(cx, |v, _| {
            let c = v.buffer.cursor();
            (c.line, c.col)
        });
        assert_eq!(
            view.read_with(cx, |v, _| v.text()),
            before,
            "格首退格不得删字符/合并单元格"
        );
        assert_eq!(
            (line, col),
            (2, 6),
            "非空格首退格应原地消费（line={line}, col={col}）"
        );

        // 3) spec #8：「行即文本行」—— 格尾按右 → 同列下一格**首**；
        //    格首按左 → 同列上一格**末**（不再是流序相邻格）。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 7, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("right");
        cx.run_until_parked();
        let (line_r, col_r) = view.read_with(cx, |v, _| {
            let c = v.buffer.cursor();
            (c.line, c.col)
        });
        assert_eq!(
            (line_r, col_r),
            (3, 6),
            "格尾右键应到同列下一格首（line={line_r}, col={col_r}）"
        );
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(3, 6, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("left");
        cx.run_until_parked();
        let (line_l, col_l) = view.read_with(cx, |v, _| {
            let c = v.buffer.cursor();
            (c.line, c.col)
        });
        assert_eq!(
            (line_l, col_l),
            (2, 7),
            "格首左键应到同列上一格末（line={line_l}, col={col_l}）"
        );

        // 3b) 表头格首按左键：同列无上一格 → 消费按键，原地不动。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 2, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("left");
        cx.run_until_parked();
        let (line_h, col_h) = view.read_with(cx, |v, _| {
            let c = v.buffer.cursor();
            (c.line, c.col)
        });
        assert_eq!(
            (line_h, col_h),
            (0, 2),
            "表头格首按左键应原地消费（line={line_h}, col={col_h}）"
        );

        // 3c) Shift+右（格尾）→ 选区扩展进同列下一格（extend 生效）。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 7, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("shift-right");
        cx.run_until_parked();
        let sel = view.read_with(cx, |v, _| v.buffer.selection());
        assert_eq!(
            sel,
            Some((
                crate::editor::markdown_live::model::Pos::new(2, 7),
                crate::editor::markdown_live::model::Pos::new(3, 6)
            )),
            "Shift+右应把选区从格尾扩展到同列下一格首"
        );

        // 4) 上下键按列索引：从第 2 行第 2 格向下 → 第 3 行第 2 格首。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 8, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        let (line, col) = view.read_with(cx, |v, _| {
            let c = v.buffer.cursor();
            (c.line, c.col)
        });
        assert_eq!(line, 3, "下键应到下一行（line={line}）");
        assert_eq!(col, 6, "下键应保持**列索引**并落在下一格首（col={col}）");
    }

    /// spec #12（哨兵退格/删除）：**空**格首退格跳到流序上一格末；**非空**格
    /// 首与格尾 Delete 原地消费；Cmd+退格 / Cmd+Delete 分别删到格内容首/尾，
    /// 不切掉管道。
    #[gpui::test]
    fn live_table_sentinel_backspace_delete_spec12(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        // 0:表头 1:分隔 2:数据(第1格空) 3:数据 4:空行 5:尾段
        const DOC: &str = "| A | B |\n|---|---|\n|   | 2 |\n| 3 | 4 |\n\ntail\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        // 1) **空**格首退格 → 跳到流序上一格（表头 B 格）**末**，文本不动。
        let before = view.read_with(cx, |v, _| v.text());
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 2, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("backspace");
        cx.run_until_parked();
        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!(
            (c.line, c.col),
            (0, 7),
            "空格首退格应到流序上一格末（line={}, col={}）",
            c.line,
            c.col
        );
        assert_eq!(
            view.read_with(cx, |v, _| v.text()),
            before,
            "跳格不得改文本"
        );

        // 2) **非空**格首退格 → 原地消费。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 2, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("backspace");
        cx.run_until_parked();
        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!((c.line, c.col), (0, 2), "非空格首退格原地消费");

        // 3) 格内容**末尾**按 Delete → 哨兵命中，无操作。
        let before = view.read_with(cx, |v, _| v.text());
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 7, false)); // `2` 的内容末
            v.after_move(cx);
        });
        cx.simulate_keystrokes("delete");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.text()),
            before,
            "格尾 Delete 不得删字符"
        );
        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!((c.line, c.col), (2, 7), "格尾 Delete 原地消费");

        // 4) Cmd+退格 → 删到格内容首（管道与同排格子保留）。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 7, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("cmd-backspace");
        cx.run_until_parked();
        let line2 = view.read_with(cx, |v, _| v.buffer.line(2).map(str::to_string));
        // Winc 不自动重排：只删掉格内容（`2`），管道和原有空格保持。
        assert_eq!(
            line2.as_deref(),
            Some("|   |  |"),
            "Cmd+退格只删格内容，保留管道"
        );
        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!((c.line, c.col), (2, 6), "空格内容起点 = 右管道前");

        // 5) Cmd+Delete → 删到格内容尾。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(3, 2, false)); // `3` 的内容首
            v.after_move(cx);
        });
        cx.simulate_keystrokes("cmd-delete");
        cx.run_until_parked();
        let line3 = view.read_with(cx, |v, _| v.buffer.line(3).map(str::to_string));
        assert_eq!(
            line3.as_deref(),
            Some("|  | 4 |"),
            "Cmd+Delete 只删到格内容尾"
        );
    }

    /// spec #12 续：**整表为空**时，表格首格按退格 → 删除整张表。
    #[gpui::test]
    fn live_table_empty_table_backspace_deletes_table(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        const DOC: &str = "|  |  |\n|---|---|\n|  |  |\n\ntail\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 2, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("backspace");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.text()),
            "\ntail\n",
            "空表首格退格应删除整张表"
        );
    }

    /// spec #13：表格内打字后自动重排（列宽/对齐/分隔行），光标留在同
    /// (行, 格, 格内偏移)；「打字 + 重排」合并成**一步**撤销；撤销/重做
    /// 恢复历史原样、不再次重排。
    #[gpui::test]
    fn live_table_auto_prettify_after_typing_spec13(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        const DOC: &str = "| a | bb |\n|---|---|\n| 1 | 2 |\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        // 1) 在第 1 条数据行第 1 格内容首输入 `x` → 整表按 Typora 规则重排，
        //    光标保持 (行, 格, 格内偏移) = (2, 0格, 偏移1) → (2, 3)。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 2, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("x");
        cx.run_until_parked();
        let lines: Vec<String> = view.read_with(cx, |v, _| {
            (0..3)
                .filter_map(|i| v.buffer.line(i).map(str::to_string))
                .collect()
        });
        assert_eq!(lines[0], "| a | bb |", "源表头原样保留（Winc 不重排）");
        assert_eq!(lines[1], "|---|---|", "分隔行原样保留");
        assert_eq!(lines[2], "| x1 | 2 |", "数据行原样保留");
        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!((c.line, c.col), (2, 3), "光标留在同格同偏移（x 与 1 之间）");

        // 2) 再输入 `y`：内容变宽（仍在列宽内）→ 光标跟随。
        cx.simulate_keystrokes("y");
        cx.run_until_parked();
        let line2 = view.read_with(cx, |v, _| v.buffer.line(2).map(str::to_string));
        assert_eq!(line2.as_deref(), Some("| xy1 | 2 |"));
        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!((c.line, c.col), (2, 4), "光标继续跟在 xy 之后");

        // 3) **一步**撤销跨过「打字」→ 回到原始文档。
        cx.simulate_keystrokes("cmd-z");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.text()),
            DOC,
            "打字必须是一步撤销"
        );

        // 4) 重做恢复打字后的形态。
        cx.simulate_keystrokes("cmd-shift-z");
        cx.run_until_parked();
        let line2 = view.read_with(cx, |v, _| v.buffer.line(2).map(str::to_string));
        assert_eq!(line2.as_deref(), Some("| xy1 | 2 |"), "重做恢复打字后状态");
    }

    /// spec #13 续：「源码」模式里裸编辑**不**自动重排（保护手写格式）；
    /// 退出源码模式后恢复正常。
    #[gpui::test]
    fn live_table_source_mode_skips_prettify_spec13(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        const DOC: &str = "| a | bb |\n|---|---|\n| 1 | 2 |\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        // 源码模式里输入 → 保持裸源码，不重排。
        view.update(cx, |v, cx| v.toggle_show_source(cx));
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 2, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("x");
        cx.run_until_parked();
        let line0 = view.read_with(cx, |v, _| v.buffer.line(0).map(str::to_string));
        let line2 = view.read_with(cx, |v, _| v.buffer.line(2).map(str::to_string));
        assert_eq!(line0.as_deref(), Some("| a | bb |"), "源码模式：表头不动");
        assert_eq!(line2.as_deref(), Some("| x1 | 2 |"), "源码模式：不自动重排");

        // 退出源码模式后再输入 → 恢复自动重排。
        view.update(cx, |v, cx| v.toggle_show_source(cx));
        cx.simulate_keystrokes("y");
        cx.run_until_parked();
        let line0 = view.read_with(cx, |v, _| v.buffer.line(0).map(str::to_string));
        let line2 = view.read_with(cx, |v, _| v.buffer.line(2).map(str::to_string));
        assert_eq!(
            line0.as_deref(),
            Some("| a | bb |"),
            "退出源码模式仍保持 Winc 原始表格文本"
        );
        assert_eq!(line2.as_deref(), Some("| xy1 | 2 |"));
    }

    /// spec #15/#14：表格内光标折叠 Cmd+C = 整行复制（选中该行 + 源码进剪贴板）；
    /// 菜单「复制表格」复制整表源码；Cmd+Shift+Alt+L 删行（表内删本行、表外删整行）。
    #[gpui::test]
    fn live_table_copy_and_delete_line_spec15(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        const DOC: &str = "| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\ntail\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        // 1) 折叠光标 Cmd+C → 复制**整行源码**，该行进入选中态。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 6, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("cmd-c");
        cx.run_until_parked();
        let clip = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(clip.as_deref(), Some("| 1 | 2 |"), "折叠光标复制整行源码");
        assert!(
            view.read_with(cx, |v, _| v.buffer.selection()).is_some(),
            "复制后该行应处于选中态（Typora lineWiseCopyCut）"
        );

        // 2) Winc 的表格工具栏不含「复制表格」：直接调复制语义已移除，
        //    文本保持不变（工具栏只保留对齐/插入/删除）。
        assert_eq!(
            view.read_with(cx, |v, _| v.text()),
            DOC,
            "表格工具栏不得改动文本"
        );

        // 3) Cmd+Shift+Alt+L 在表格里 → 删除本行（行数 -1）。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 6, false));
            v.after_move(cx);
        });
        let rows_before = view.read_with(cx, |v, _| v.buffer.line_count());
        cx.simulate_keystrokes("cmd-shift-alt-l");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.line_count()),
            rows_before - 1,
            "表格里 Cmd+Shift+Alt+L 应删除本行"
        );
        let text = view.read_with(cx, |v, _| v.text());
        assert!(!text.contains('1'), "被删行的文本不应残留：{text:?}");

        // 4) Cmd+Shift+Alt+L 在表格外 → 删除光标整行（连同行尾换行）。
        let rows_before = view.read_with(cx, |v, _| v.buffer.line_count());
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(4, 2, false));
            v.after_move(cx);
        });
        cx.simulate_keystrokes("cmd-shift-alt-l");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.line_count()),
            rows_before - 1,
            "表格外应删除整行"
        );
        let text = view.read_with(cx, |v, _| v.text());
        assert!(!text.contains("tail"), "行文本应被删除：{text:?}");
    }

    /// 回归：菜单「下方插入行」出来的空白行，点击**非首格**应把光标落在
    /// 被点格的内容里（此前空白格 `segs` 为空，`src_for_vis` 兜底 0 →
    /// 经内容夹取后落回**首格**，只有 Tab 能过去）。
    #[gpui::test]
    fn live_table_blank_row_click_lands_in_clicked_cell(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        const DOC: &str = "| a | b |\n|---|---|\n| 1 | 2 |\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        // 光标进数据行 → 「下方插入行」→ 新空白行（第 3 行，可能已被重排
        // 补齐 padding，列位置按内容范围动态取）。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 2, false));
            v.after_move(cx);
        });
        view.update(cx, |v, cx| v.run_table_tool("row", cx));
        cx.refresh().unwrap();
        cx.run_until_parked();

        let blank = view.read_with(cx, |v, _| v.buffer.line(3).unwrap_or("").to_string());
        let (cs, ce) = cell_content_cols(&blank, 1).expect("新行应是表格行");
        let nb = cx
            .debug_bounds("live-table-cell-3-1")
            .expect("新空白行的第 2 格应有探针与命中框");
        cx.simulate_click(nb.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        cx.run_until_parked();

        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!(c.line, 3, "点击应落在新插入的空白行");
        assert!(
            (cs..=ce).contains(&c.col),
            "光标应落在被点格（第 2 格）的内容内：col={}，格=[{cs},{ce}]，行={blank:?}",
            c.col
        );
    }

    /// spec #6：跨格选区全链路 —— ①点非活动格由该格认领（不再被活动格
    /// 串认领整行后夹回）；②拖拽端点跟随指针所在格成形跨格选区；③覆盖
    /// 输入 = 合并首尾格 + 写入 typed（一个动作）；④退格 = 同样的合并
    /// 删除、中间格清空、结构不动；⑤粘贴 = 先合并删除、再按 `|` 分发。
    #[gpui::test]
    fn live_table_cross_cell_selection_merge_spec6(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        // 0:表头 1:分隔 2:数据 3:数据 4:空 5:尾段
        const DOC: &str = "| aa | bb |\n|---|---|\n| cc | dd |\n| ee | ff |\n\ntail\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        let line_count_before = view.read_with(cx, |v, _| v.buffer.line_count());

        /// 某格的内容（去 padding）。`ci` 用探测列定位：0 → 第一格，
        /// 其余 → 最后一格（映射兜底取末格），对重排后的宽度不敏感。
        fn cell_text(v: &LiveMarkdownView, line: usize, ci: usize) -> String {
            let text = v.buffer.line(line).unwrap_or("").to_string();
            let (cs, ce) = v
                .table_cell_content_at(line, if ci == 0 { 0 } else { 999 })
                .expect("该行应是表格格");
            let chars: Vec<char> = text.chars().collect();
            chars
                .get(cs..ce)
                .map(|s| s.iter().collect())
                .unwrap_or_default()
        }
        /// 某格的内容起点 char 列（空格 = 去 padding 后的空位）。
        fn cell_cs(v: &LiveMarkdownView, line: usize, ci: usize) -> usize {
            v.table_cell_content_at(line, if ci == 0 { 0 } else { 999 })
                .expect("该行应是表格格")
                .0
        }
        /// 拖出跨格选区：锚 = `(la, ca)` 格、终点 = `(lb, cb)` 格。
        fn drag_range(
            host: &gpui::Entity<Host>,
            cx: &mut gpui::TestAppContext,
            la: usize,
            ca: usize,
            lb: usize,
            cb: usize,
        ) {
            let view = host.read_with(cx, |h, _| h.0.clone());
            view.update(cx, |v, cx| {
                v.edit(cx, |m| m.move_to(la, ca, false));
                v.after_move(cx);
                v.selecting = true;
                v.on_table_cell_drag(lb, cb, cx);
            });
            cx.refresh().unwrap();
            cx.run_until_parked();
        }

        // 1) 点非活动格：元素级认领 → 光标落进被点的格（line2 cell1），
        //    而不是被活动格（cell0）的窗口监听夹回。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 2, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        let nb = cx
            .debug_bounds("live-table-cell-2-1")
            .expect("非活动格应有探针与命中框");
        cx.simulate_click(nb.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        cx.run_until_parked();
        let (line, col) = view.read_with(cx, |v, _| {
            let c = v.buffer.cursor();
            (c.line, c.col)
        });
        assert_eq!(line, 2, "点击应落在被点的数据行");
        let cs1 = view.read_with(cx, |v, _| cell_cs(v, 2, 1));
        let ce1 = view.read_with(cx, |v, _| {
            v.table_cell_content_at(2, 999).map(|(_, e)| e).unwrap()
        });
        assert!(
            (cs1..=ce1).contains(&col),
            "光标应落在被点的非活动格内容内（col={col}，格=[{cs1},{ce1}]）"
        );

        // 2) 覆盖输入：拖 (2, cs0+1) → (3, cell1 内容首)，输入 `z`
        //    = 合并首尾格 + typed 写进合并点。
        let prefix_col = view.read_with(cx, |v, _| cell_cs(v, 2, 0) + 1); // 前缀 = "c"
        let end_col = view.read_with(cx, |v, _| cell_cs(v, 3, 1)); // 后缀 = "ff"
        drag_range(&host, cx, 2, prefix_col, 3, end_col);
        let sel = view.read_with(cx, |v, _| v.buffer.selection());
        assert_eq!(
            sel,
            Some((Pos::new(2, prefix_col), Pos::new(3, end_col))),
            "拖拽端点应跟随指针所在格（跨格选区成形）"
        );
        cx.simulate_input("z");
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 2, 0)),
            "czff",
            "覆盖输入：首格 ← 前缀 + typed + 尾格后缀"
        );
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 2, 1)),
            "",
            "同排后格应清空"
        );
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 3, 0)),
            "",
            "尾格前的格应清空"
        );
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 3, 1)),
            "",
            "尾格应清空"
        );
        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!(
            (c.line, c.col),
            (2, view.read_with(cx, |v, _| cell_cs(v, 2, 0)) + 2), // "c" + "z" 之后
            "光标应落在首格合并点"
        );
        assert!(view.read_with(cx, |v, _| v.buffer.selection()).is_none());

        // 3) 退格：表头里拖同排跨格选区 → 合并删除（首格保留前缀 +
        //    尾格后缀），数据行与结构不动。
        let h0 = view.read_with(cx, |v, _| cell_cs(v, 0, 0) + 1); // 前缀 = "a"
        let h1 = view.read_with(cx, |v, _| cell_cs(v, 0, 1)); // 后缀 = "bb"
        drag_range(&host, cx, 0, h0, 0, h1);
        cx.simulate_keystrokes("backspace");
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 0, 0)),
            "abb",
            "退格合并：首格 ← 前缀 + 尾格后缀"
        );
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 0, 1)),
            "",
            "同排尾格应清空"
        );
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 2, 0)),
            "czff",
            "选区外的数据行不受影响"
        );

        // 4) 粘贴：跨格选区 + 含 `|` 的文本 = 先合并删除，再从首格分发。
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("P|Q".to_string()));
        let p0 = view.read_with(cx, |v, _| cell_cs(v, 2, 0));
        let p1 = view.read_with(cx, |v, _| cell_cs(v, 3, 1));
        drag_range(&host, cx, 2, p0, 3, p1);
        cx.simulate_keystrokes("cmd-v");
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 2, 0)),
            "P",
            "粘贴分发：首格 ← 第一列"
        );
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 2, 1)),
            "Q",
            "粘贴分发：同排次格 ← 第二列"
        );
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 3, 0)),
            "",
            "选区内尾行应已清空"
        );
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 3, 1)),
            "",
            "选区内尾行应已清空"
        );

        // 5) 结构始终完好：行数不变、表格块范围不变（分隔行仍是结构行）。
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.line_count()),
            line_count_before,
            "合并/分发都不得增删行"
        );
        let lines: Vec<Line> = view.read_with(cx, |v, _| v.buffer.lines().to_vec());
        assert_eq!(
            crate::editor::markdown_live::table_ops::table_block_range(&lines, 0),
            Some((0, 3)),
            "表格块范围（含分隔行）应保持不变"
        );
    }

    /// Winc-aligned table toolbar: compact align/insert/delete buttons above
    /// the active table; no Typora resize popover, More menu, wide toggle or
    /// gutter handles.
    #[gpui::test]
    fn live_table_toolbar_resize_and_gutter_spec14(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::components::init(cx);
        });
        let doc = "| A | B |\n|---|---|\n| 1 | 2 |\n\ntail\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(doc, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 2, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("live-table-toolbar").is_some(),
            "表格工具栏应渲染"
        );
        for probe in [
            "live-table-toolbar-align-left",
            "live-table-toolbar-align-center",
            "live-table-toolbar-align-right",
            "live-table-toolbar-row",
            "live-table-toolbar-column",
            "live-table-toolbar-delete-row",
            "live-table-toolbar-delete-column",
            "live-table-toolbar-delete",
        ] {
            assert!(
                cx.debug_bounds(probe).is_some(),
                "缺少 Winc 工具栏按钮 {probe}"
            );
        }
        // Old Typora chrome must be gone.
        for old in [
            "live-table-toolbar-resize",
            "live-table-toolbar-more",
            "live-table-toolbar-wide",
            "live-table-resize-panel",
            "live-table-row-gutter-2",
            "live-table-col-gutter-1",
        ] {
            assert!(cx.debug_bounds(old).is_none(), "旧表格 UI 应已删除：{old}");
        }
        // Insert row below (Winc "row" op) adds a row.
        let before_rows = view.read_with(cx, |v, _| v.buffer.line_count());
        view.update(cx, |v, cx| {
            v.run_table_tool("row", cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        let rows = view.read_with(cx, |v, _| v.buffer.line_count());
        assert_eq!(
            rows,
            before_rows + 1,
            "插入行后应多一行（tail 保留）：{:?}",
            view.read_with(cx, |v, _| v.text())
        );
        // Insert column to the right of the active column (col 0 -> col 1).
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 2, false));
            v.after_move(cx);
        });
        view.update(cx, |v, cx| {
            v.run_table_tool("column", cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| split_table_row(v.buffer.line(0).unwrap()).len()),
            3,
            "插入列后表头应为 3 列：{:?}",
            view.read_with(cx, |v, _| v.text())
        );
        // Alignment button writes Winc-style colon marks.
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 2, false));
            v.after_move(cx);
        });
        view.update(cx, |v, cx| {
            v.run_table_tool("center", cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(
            view.read_with(cx, |v, _| v.buffer.line(1).unwrap().contains(":--")),
            "居中应写成 Winc 对齐标记：{:?}",
            view.read_with(cx, |v, _| v.text())
        );
        // Clicking the row button should also work through the real hitbox.
        let btn = cx.debug_bounds("live-table-toolbar-row").expect("row 按钮");
        let before = view.read_with(cx, |v, _| v.buffer.line_count());
        cx.simulate_click(btn.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.line_count()),
            before + 1,
            "点击工具栏插入行应生效"
        );
    }

    /// 表格里方向键不应把光标停在管道或格间空格上（Typora 语义：只有格
    /// 内容是可停靠位置）。
    #[gpui::test]
    fn live_table_arrow_keys_skip_pipes(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        // `| foo | bar |`：内容分别在第 2..5 与 8..11 列。
        const DOC: &str = "| foo | bar |\n|---|---|\n| baz | qux |\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        // 光标放到第一格内容末尾（`foo` 之后，col 5）。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 5, false));
            v.after_move(cx);
        });
        // 再按 Right：源码上会走到 col 6（空格）或 7（管道），必须被夹回
        // 某个格内容里（要么本格末，要么下一格内容首）。
        for _ in 0..3 {
            cx.update(|_, cx| {
                view.update(cx, |v, cx| {
                    v.edit(cx, |m| m.move_right(false));
                    v.clamp_cursor_off_table_pipe(cx);
                    v.after_move(cx);
                });
            });
        }
        let (line, col) = view.read_with(cx, |v, _| {
            let c = v.buffer.cursor();
            (c.line, c.col)
        });
        assert_eq!(line, 0, "Right 不该跨行（line={line}）");
        assert!(
            (2..=5).contains(&col) || (8..=11).contains(&col),
            "光标必须停在某个格内容里，不能停在管道/空格上（col={col}）"
        );
        // Left 同理：从第二格内容首往回退，不能停在管道上。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 8, false));
            for _ in 0..3 {
                v.edit(cx, |m| m.move_left(false));
                v.clamp_cursor_off_table_pipe(cx);
            }
            v.after_move(cx);
        });
        let col = view.read_with(cx, |v, _| v.buffer.cursor().col);
        assert!(
            (2..=5).contains(&col) || (8..=11).contains(&col),
            "Left 后光标必须停在格内容里（col={col}）"
        );
    }

    /// 表格里「光标在哪个格」的判定必须与 GFM 切分一致：含转义管道的行
    /// 仍然分格正确（旧实现用朴素 split，会把 `\|` 也当边界）。
    #[gpui::test]
    fn live_table_escaped_pipe_keeps_cell_mapping(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        const DOC: &str = "| a\\|b | c |\n|---|---|\n| 1 | 2 |\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        // 光标放在第一格内容里（`a` 上）→ 该格是活动格，且映射到行内正确位置。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 2, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("live-table-active-0-0").is_some(),
            "第一格应为活动格（转义管道不能把它切成两格）"
        );
        assert!(
            cx.debug_bounds("live-table-active-0-1").is_none(),
            "第二格不该同时是活动格"
        );
    }

    /// Image paste/drop (Typora parity): files land in `<stem>.assets/`
    /// with Typora-layout refs, clipboard bytes get unique names.
    #[gpui::test]
    fn live_image_drop_imports_into_assets(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let dir = std::env::temp_dir().join(format!("deepterm-live-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("shot.PNG");
        std::fs::write(&src, b"fake-png-bytes").unwrap();
        let doc = dir.join("notes.md");
        let (host, cx) = cx.add_window_view(|_, cx| {
            Host(cx.new(|cx| LiveMarkdownView::with_text("hello\n", cx).doc_path(doc.clone())))
        });
        let view = host.read_with(cx, |h, _| h.0.clone());
        // 1. Drop an image file → copied into notes.assets, ref inserted.
        view.update(cx, |v, cx| {
            assert!(v.drop_image_files(std::slice::from_ref(&src), cx));
        });
        let text = view.read_with(cx, |v, _| v.text());
        assert!(
            text.contains("![](notes.assets/image.png)"),
            "drop ref missing: {text:?}"
        );
        assert!(dir.join("notes.assets/image.png").exists());
        // 2. Non-image drops are ignored (fall through to text paste).
        let txt = dir.join("data.txt");
        std::fs::write(&txt, b"hi").unwrap();
        view.update(cx, |v, cx| {
            assert!(!v.drop_image_files(std::slice::from_ref(&txt), cx));
        });
        // 3. Clipboard image bytes → unique name alongside the first.
        use gpui::{ClipboardEntry, ClipboardItem, Image, ImageFormat};
        let item = ClipboardItem {
            entries: vec![ClipboardEntry::Image(Image {
                format: ImageFormat::Png,
                bytes: b"more-bytes".to_vec(),
                id: 7,
            })],
        };
        view.update(cx, |v, cx| {
            assert!(v.paste_images(&item, cx));
        });
        let text = view.read_with(cx, |v, _| v.text());
        assert!(
            text.contains("![](notes.assets/image-1.png)"),
            "pasted ref missing: {text:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Real repo docs: every fenced block / table in the file must come out
    /// as a card in the live editor too, not as raw source lines.
    #[gpui::test]
    fn live_real_docs_render_code_and_tables(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        for (name, doc, want_code, want_table) in [
            (
                "DESIGN",
                include_str!("../../../docs/DESIGN_LSP_REMOTE.md"),
                true,
                true,
            ),
            (
                "GHOSTTY_REVIEW",
                include_str!("../../../docs/GHOSTTY_1.4_DEEPTERM_REVIEW_2026-11-02.md"),
                true,
                true,
            ),
            (
                "AUDIT",
                include_str!("../../../docs/CODE_AUDIT_2026-09-04.md"),
                false,
                true,
            ),
        ] {
            let (host, cx) =
                cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(doc, cx))));
            let view = host.read_with(cx, |h, _| h.0.clone());
            // Large docs virtualize rows: presence must be checked with the
            // block scrolled into the rendered window (jump the cursor onto
            // it); absence is decided at classification level (a grid/card
            // cannot render for rows that were never classified as such).
            let lines: Vec<Line> = crate::editor::markdown_live::model::lines_from_text(doc);
            let rows = plan_document(
                &lines,
                Reveal {
                    cursor: Pos::new(0, 0),
                    selection: None,
                    focused: false,
                    read_only: false,
                    ..Default::default()
                },
            );
            let jump_to = |cx: &mut gpui::VisualTestContext, line: usize| {
                cx.update(|_, cx| {
                    view.update(cx, |v, cx| {
                        v.edit(cx, |m| m.move_to(line, 0, false));
                    });
                });
                cx.refresh().unwrap();
                cx.run_until_parked();
            };
            let code_line = rows
                .iter()
                .find(|r| matches!(r.plan.kind, RowKind::Code { .. }))
                .map(|r| r.line);
            let table_line = rows
                .iter()
                .find(|r| matches!(r.plan.kind, RowKind::Table))
                .map(|r| r.line);
            assert_eq!(
                code_line.is_some(),
                want_code,
                "{name}: doc classifies code={} expected={want_code}",
                code_line.is_some()
            );
            assert_eq!(
                table_line.is_some(),
                want_table,
                "{name}: doc classifies table={} expected={want_table}",
                table_line.is_some()
            );
            if let Some(line) = code_line {
                jump_to(cx, line);
                let code = cx.debug_bounds("live-code-inner");
                assert!(
                    code.is_some_and(|b| b.size.height > px(0.)),
                    "{name}: code card missing after scroll: {code:?}"
                );
            }
            if let Some(line) = table_line {
                jump_to(cx, line);
                let table = cx.debug_bounds("live-table-outer");
                assert!(
                    table.is_some_and(|b| b.size.height > px(0.)),
                    "{name}: table grid missing after scroll: {table:?}"
                );
            }
        }
    }

    /// Repro of the field bug: the view nested inside the editor tab
    /// container (`flex_1 / min_h_0 / overflow_hidden` chain), where code
    /// cards collapsed to a thin pill strip — language badge visible, code
    /// rows gone. The bare-window tests above can't see this.
    #[gpui::test]
    fn live_inside_editor_tab_container_keeps_code_rows(cx: &mut gpui::TestAppContext) {
        struct EditorHost(gpui::Entity<LiveMarkdownView>);
        impl gpui::Render for EditorHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                // Mirrors the `md-live` branch in editor.rs.
                div().size_full().flex().flex_col().child(
                    div()
                        .id("md-live")
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .overflow_hidden()
                        .px(px(6.0))
                        .pb(px(12.0))
                        .child(self.0.clone()),
                )
            }
        }
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (host, cx) = cx.add_window_view(|_, cx| {
            EditorHost(cx.new(|cx| LiveMarkdownView::with_text(SAMPLE, cx)))
        });
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.refresh().unwrap();
        cx.run_until_parked();
        let code = cx.debug_bounds("live-code-inner");
        eprintln!("TAB-CONTAINER CODE: {code:?}");
        assert!(
            code.is_some_and(|b| b.size.height > px(50.)),
            "code rows collapsed inside the tab container: {code:?}"
        );
        let _ = view;
    }

    #[gpui::test]
    fn live_frame_maximized(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(SAMPLE, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        assert_frames(cx, &view);
    }

    #[gpui::test]
    fn live_frame_narrow_pane(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(gpui::size(px(800.), px(600.)), |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(SAMPLE, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        assert_frames(&mut vc, &view);
    }
}

#[cfg(test)]
mod live_caret_animation_tests {
    use super::*;

    const SAMPLE: &str = "# Title\n\npara one\n\npara two\n\n```rust\nfn main() {}\n```\n";

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    /// 开一个测试窗口、激活并聚焦（测试窗口默认不活跃，光标不会绘制）。
    fn setup_with(
        cx: &mut gpui::TestAppContext,
        text: &str,
    ) -> (gpui::Entity<LiveMarkdownView>, gpui::VisualTestContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(gpui::size(px(800.), px(600.)), |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(text, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        vc.update(|window, cx| {
            window.activate_window();
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        (view, vc)
    }

    /// 推进一帧：消费 `on_next_frame` 回调 → 推进模拟时钟 → 重绘。
    ///
    /// 动画的续帧靠 `on_next_frame`，测试里必须显式 `simulate_next_frame`
    /// 消费（`refresh` 只标脏、不跑绘制）。
    fn tick(vc: &mut gpui::VisualTestContext) {
        vc.update(|window, cx| {
            window.simulate_next_frame(cx);
        });
        vc.executor()
            .advance_clock(std::time::Duration::from_millis(16));
        vc.refresh().unwrap();
        vc.run_until_parked();
    }

    /// 光标移动应产生弹簧动画并收敛。
    #[gpui::test]
    fn caret_move_animates_and_settles(cx: &mut gpui::TestAppContext) {
        let (view, mut vc) = setup_with(cx, SAMPLE);
        tick(&mut vc);

        // 首帧：光标就位、无动画。
        assert!(
            !view.read_with(&vc, |v, _| v.cursor_animator.is_animating()),
            "首帧不应处于动画中"
        );

        // 光标下移到下一段（跨行）：应起动画。
        vc.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.edit(cx, |m| m.move_to(2, 0, false));
            });
        });
        tick(&mut vc);
        assert!(
            view.read_with(&vc, |v, _| v.cursor_animator.is_animating()),
            "光标移动应产生动画"
        );

        // 推进到收敛。
        let mut frames = 0;
        for _ in 0..300 {
            if !view.read_with(&vc, |v, _| v.cursor_animator.is_animating()) {
                break;
            }
            tick(&mut vc);
            frames += 1;
        }
        assert!(frames > 1, "应有多帧中间态，实际 {frames} 帧");
        assert!(
            !view.read_with(&vc, |v, _| v.cursor_animator.is_animating()),
            "动画应收敛"
        );
    }

    /// 跨不同左缩进块（段落 → 列表项）及 Block 模式下跨不等宽字符移动时，
    /// 光标动画仍应触发，不得因 `bounds.left()` 或 `block_width` 变化退化为瞬移。
    #[gpui::test]
    fn caret_move_across_blocks_and_block_mode_animates(cx: &mut gpui::TestAppContext) {
        let doc = "iWiW paragraph\n\n- list item\n";
        let (view, mut vc) = setup_with(cx, doc);
        vc.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.set_cursor_shape(CursorShape::Block, cx);
            });
        });
        for _ in 0..30 {
            tick(&mut vc);
            if !view.read_with(&vc, |v, _| v.cursor_animator.is_animating()) {
                break;
            }
        }

        // 1) Block 模式下从窄字符 `i` 移到宽字符 `W`：必须触发动画而非瞬移。
        vc.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.edit(cx, |m| m.move_to(0, 1, false));
            });
        });
        tick(&mut vc);
        assert!(
            view.read_with(&vc, |v, _| v.cursor_animator.is_animating()),
            "Block 模式下跨不等宽字符移动应触发光标动画"
        );

        // 收敛后再测试跨块移动。
        for _ in 0..300 {
            if !view.read_with(&vc, |v, _| v.cursor_animator.is_animating()) {
                break;
            }
            tick(&mut vc);
        }

        // 2) 从普通段落移到带左侧缩进/圆点的列表项：必须触发动画而非瞬移。
        vc.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.edit(cx, |m| m.move_to(2, 2, false));
            });
        });
        tick(&mut vc);
        assert!(
            view.read_with(&vc, |v, _| v.cursor_animator.is_animating()),
            "从段落移到列表项（不同左边界）应触发光标动画"
        );
    }

    /// 滚动不应产生光标动画（光标应钉在内容上）。
    #[gpui::test]
    fn caret_scroll_does_not_animate(cx: &mut gpui::TestAppContext) {
        // 长文档才滚得动。
        let long: String = (0..200)
            .map(|i| format!("paragraph number {i} with some filler text\n\n"))
            .collect();
        let (view, mut vc) = setup_with(cx, &long);

        // 就位并收敛。
        for _ in 0..300 {
            tick(&mut vc);
            if !view.read_with(&vc, |v, _| v.cursor_animator.is_animating()) {
                break;
            }
        }

        let before = view.read_with(&vc, |v, _| v.cursor_animator.last_quad());

        // 只滚动，不移动光标。
        vc.update(|_, cx| {
            view.update(cx, |v, cx| {
                let cur = v.scroll.offset();
                v.scroll.set_offset(gpui::point(cur.x, cur.y - px(120.0)));
                cx.notify();
            });
        });
        tick(&mut vc);

        assert!(
            !view.read_with(&vc, |v, _| v.cursor_animator.is_animating()),
            "滚动不应产生光标动画（光标应钉在内容上）"
        );

        // 滚动量必须真的被动画器看到：四边形应整体上移 120px。
        let after = view.read_with(&vc, |v, _| v.cursor_animator.last_quad());
        match (before, after) {
            (Some(b), Some(a)) => {
                let dy = a.corners[0].1 - b.corners[0].1;
                assert!(
                    (dy - (-120.0)).abs() < 2.0,
                    "滚动应把光标整体平移 -120px，实际 {dy}（before={:?} after={:?}）",
                    b.corners[0],
                    a.corners[0]
                );
            }
            other => panic!("两侧都应有四边形: {other:?}"),
        }
    }

    /// md 编辑器 Normal 模式的块状光标宽度：英文按字形实际宽、中文按全角宽，
    /// 不再统一被 0.6×行高的过宽估算值撑大。
    #[gpui::test]
    fn block_caret_width_tracks_actual_glyph_width(cx: &mut gpui::TestAppContext) {
        let (_view, mut vc) = setup_with(cx, SAMPLE);
        tick(&mut vc);
        vc.update(|window, cx| {
            let style = MarkdownStyle::themed(window, cx);
            let base = &style.base_text_style;
            let font_size = base.font_size.to_pixels(window.rem_size());
            let caret_h = base
                .line_height
                .to_pixels(font_size.into(), window.rem_size());
            let (i_w, _) = LiveMarkdownView::caret_block_for(
                CursorShape::Block,
                Some('i'),
                base,
                font_size,
                caret_h,
                window,
                cx,
            );
            let (wide_w, _) = LiveMarkdownView::caret_block_for(
                CursorShape::Block,
                Some('W'),
                base,
                font_size,
                caret_h,
                window,
                cx,
            );
            let (cjk_w, _) = LiveMarkdownView::caret_block_for(
                CursorShape::Block,
                Some('中'),
                base,
                font_size,
                caret_h,
                window,
                cx,
            );
            let (eol_w, _) = LiveMarkdownView::caret_block_for(
                CursorShape::Block,
                None,
                base,
                font_size,
                caret_h,
                window,
                cx,
            );
            assert!(
                f32::from(i_w) < f32::from(caret_h) * 0.6,
                "窄英文字母块宽应贴合实际字形（旧实现至少为 0.6×行高）: i={i_w:?} h={caret_h:?}"
            );
            assert!(
                f32::from(cjk_w) > f32::from(i_w),
                "中文块宽应明显大于窄英文字母: cjk={cjk_w:?} i={i_w:?}"
            );
            assert!(
                f32::from(wide_w) >= f32::from(i_w),
                "宽英文字母块宽不应小于窄英文字母: wide={wide_w:?} i={i_w:?}"
            );
            assert!(
                f32::from(cjk_w) >= f32::from(wide_w),
                "中文全角块宽不应小于英文单字块宽: cjk={cjk_w:?} wide={wide_w:?}"
            );
            assert!(f32::from(eol_w) > 0.0, "行尾仍按一格宽绘制");
        });
    }
}

#[cfg(test)]
mod live_showcase_tests {
    use super::*;
    use crate::editor::markdown_live::reveal::plan_document;

    const SHOWCASE: &str = include_str!("../../../docs/markdown-showcase.md");

    /// The exact user repro: plan the showcase doc and report every code /
    /// table row whose visible text is empty or suspiciously short.
    #[test]
    fn showcase_code_and_table_rows_have_visible_text() {
        let lines: Vec<Line> = crate::editor::markdown_live::model::lines_from_text(SHOWCASE);
        let rows = plan_document(
            &lines,
            Reveal {
                cursor: Pos::new(0, 0),
                selection: None,
                focused: false,
                read_only: false,
                ..Default::default()
            },
        );
        assert_eq!(rows.len(), lines.len());
        let mut empties = Vec::new();
        let mut code_count = 0;
        let mut table_count = 0;
        for row in &rows {
            match &row.plan.kind {
                RowKind::Code { lang } => {
                    code_count += 1;
                    let src = &lines[row.line];
                    if row.plan.visible.is_empty() && !src.is_empty() {
                        empties.push((row.line, format!("CODE[{lang:?}] src={src:?}")));
                    }
                }
                RowKind::Table => {
                    table_count += 1;
                    let src = &lines[row.line];
                    if row.plan.visible.is_empty() && !src.is_empty() {
                        empties.push((row.line, format!("TABLE src={src:?}")));
                    }
                }
                RowKind::Fence { .. } => {}
                _ => {}
            }
        }
        eprintln!("code rows: {code_count}, table rows: {table_count}");
        assert!(code_count > 10, "showcase must contain plenty of code rows");
        assert!(
            empties.is_empty(),
            "code/table rows with empty visible: {empties:?}"
        );
    }

    /// Parity guard: every block the read-only preview (pulldown-cmark)
    /// turns into a code card / table grid must be classified the same way
    /// by the live classifier, or the two renderers drift apart again —
    /// which is exactly how `:---` tables and list-nested fences were lost.
    #[test]
    fn outline_collects_headings_in_order() {
        let doc = "# A\n\ntext\n\n## B\n\n### C\n\n## D\n";
        let lines: Vec<Line> = crate::editor::markdown_live::model::lines_from_text(doc);
        let rows: Vec<Rc<PlannedRow>> = plan_document(
            &lines,
            Reveal {
                cursor: Pos::new(0, 0),
                selection: None,
                focused: false,
                read_only: false,
                ..Default::default()
            },
        )
        .into_iter()
        .map(Rc::new)
        .collect();
        let outline = outline_entries(&rows);
        assert_eq!(
            outline
                .iter()
                .map(|(l, v, t)| (*l, *v, t.clone()))
                .collect::<Vec<_>>(),
            vec![
                (0, 1, "A".to_string()),
                (4, 2, "B".to_string()),
                (6, 3, "C".to_string()),
                (8, 2, "D".to_string()),
            ]
        );
        assert_eq!(outline_title("  a  b  "), "a b");
        assert_eq!(outline_title(""), "(空标题)");
    }

    #[test]
    fn live_blocks_match_preview_blocks() {
        for (name, doc) in [
            ("showcase", SHOWCASE),
            (
                "list_fence",
                "- item\n\n    ```python\n    x = 1\n    ```\n\nafter\n",
            ),
            ("pipeless_table", "\na | b\n--- | ---\n1 | 2\n\nend\n"),
            (
                "aligned_table",
                "| left | center | right |\n| :--- | :---: | ---: |\n| a | b | c |\n",
            ),
        ] {
            let lines: Vec<Line> = crate::editor::markdown_live::model::lines_from_text(doc);
            let rows = plan_document(
                &lines,
                Reveal {
                    cursor: Pos::new(0, 0),
                    selection: None,
                    focused: false,
                    read_only: false,
                    ..Default::default()
                },
            );
            for (kind, a, b) in preview_block_ranges(doc) {
                for row in rows.iter().take(b + 1).skip(a) {
                    let ok = match kind {
                        "code" => matches!(row.block, Block::Fence { .. } | Block::CodeLine),
                        _ => matches!(row.block, Block::Table),
                    };
                    assert!(
                        ok,
                        "{name}: preview sees {kind} on L{}, live says {:?} (src={:?})",
                        row.line,
                        row.block,
                        lines.get(row.line)
                    );
                }
            }
        }
    }

    /// Source line ranges of code blocks / tables, as pulldown-cmark sees
    /// them (same options as the read-only preview).
    fn preview_block_ranges(doc: &str) -> Vec<(&'static str, usize, usize)> {
        use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
        let mut starts = vec![0usize];
        let mut off = 0usize;
        for l in doc.split('\n') {
            off += l.len() + 1;
            starts.push(off);
        }
        let line_of = |b: usize| starts.iter().rposition(|&s| s <= b).unwrap_or(0);
        let mut opts = Options::empty();
        opts.insert(Options::ENABLE_TABLES);
        opts.insert(Options::ENABLE_TASKLISTS);
        opts.insert(Options::ENABLE_STRIKETHROUGH);
        let mut out = Vec::new();
        let mut code: Option<usize> = None;
        let mut table: Option<usize> = None;
        for (ev, range) in Parser::new_ext(doc, opts).into_offset_iter() {
            match ev {
                Event::Start(Tag::CodeBlock(_)) => code = Some(range.start),
                Event::End(TagEnd::CodeBlock) => {
                    if let Some(s) = code.take() {
                        out.push(("code", line_of(s), line_of(range.end.saturating_sub(1))));
                    }
                }
                Event::Start(Tag::Table(_)) => table = Some(range.start),
                Event::End(TagEnd::Table) => {
                    if let Some(s) = table.take() {
                        out.push(("table", line_of(s), line_of(range.end.saturating_sub(1))));
                    }
                }
                _ => {}
            }
        }
        out
    }
}

/// Manual visual diagnostic: renders the live view offscreen with real Metal
/// and saves `/tmp/live_code.png`.
/// Requires a macOS GUI session + main thread (fails headless):
/// `cargo test -p deepterm --lib live_code_screenshot -- --ignored --test-threads=1`
#[cfg(all(test, target_os = "macos"))]
mod live_screenshot_tests {
    use super::*;

    /// Mirrors markdown-showcase.md §5.1: one fenced block per language.
    const SHOT_SAMPLE: &str = "### 5.1 fence\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\n```python\ndef f(x):\n    return x\n```\n";

    struct ShotHost(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for ShotHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    #[test]
    #[ignore]
    fn live_code_screenshot() {
        let mut cx = gpui::VisualTestAppContext::new(gpui_platform::current_platform(false));
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let window = cx
            .open_offscreen_window(gpui::size(px(900.), px(800.)), |_, cx| {
                cx.new(|cx| ShotHost(cx.new(|cx| LiveMarkdownView::with_text(SHOT_SAMPLE, cx))))
            })
            .unwrap();
        cx.run_until_parked();
        let shot = cx.capture_screenshot(window.into()).unwrap();
        shot.save("/tmp/live_code.png").unwrap();
        eprintln!("saved /tmp/live_code.png");
    }

    /// 人工验收用：宽表 + 结构图在窄栏 / 全宽两种状态下的对照截图。
    ///
    /// `cargo test --lib live_wide_and_graph_screenshot -- --ignored --nocapture`
    const SHOT_WIDE: &str = "\
## 宽表（12 列，窄栏里应能横向滚动）

| 环境 | 区域 | 实例 | 规格 | 镜像 | 状态 | 负责人 | 创建时间 | 到期时间 | 成本 | 标签 | 备注 |
|---|---|---|---|---|---|---|---|---|---|---|---|
| prod | cn-north | i-0a1b2c3d | 8C16G | registry/app:1.4.2 | running | 张三 | 2026-01-04 | 2026-12-31 | ¥1,240 | team-a | 主力 |
| stage | cn-south | i-4e5f6a7b | 4C8G | registry/app:1.4.2-rc1 | stopped | 李四 | 2026-02-11 | 2026-06-30 | ¥420 | team-b | 灰度 |
| dev | cn-east | i-8c9d0e1f | 2C4G | registry/app:dev | running | 王五 | 2026-03-02 | — | ¥96 | team-c | 临时 |

## 结构图（flowchart，窄栏里节点会挤）

```mermaid
flowchart TD
    A[\"改 my_policy/policy.py<br/>或 v1-SKILL.md\"] --> B
    B[\"探活端点<br/>probe_endpoint.py\"] --> C{模型可用?}
    C -->|\"否\"| B1[\"换端点 / 等配额<br/>改 .env.local\"]
    B1 --> B
    C -->|\"是\"| D[\"离线自检<br/>test_my_policy.py\"] --> E{通过?}
    E -->|\"否\"| A
    E -->|\"是\"| F[\"构建 pack<br/>trajectoryrl-miner build\"] --> G[\"同步到服务器\"]
    G --> H[\"真场景评测<br/>eval_local.py\"] --> I{分数提升?}
    I -->|\"否\"| K[\"看 transcript<br/>定位 agent 死因\"]
    I -->|\"是\"| L[\"保留 · 更新 README\"]
    K --> A
```

尾段文字，用于确认正文仍居中在阅读窄栏里。
";

    #[test]
    #[ignore]
    fn live_wide_and_graph_screenshot() {
        let mut cx = gpui::VisualTestAppContext::new(gpui_platform::current_platform(false));
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let cell = std::cell::RefCell::new(None);
        let window = cx
            .open_offscreen_window(gpui::size(px(1200.), px(900.)), |_, cx| {
                let v = cx.new(|cx| LiveMarkdownView::with_text(SHOT_WIDE, cx));
                *cell.borrow_mut() = Some(v.clone());
                cx.new(|_| ShotHost(v))
            })
            .unwrap();
        let view = cell.into_inner().unwrap();
        let handle: gpui::AnyWindowHandle = window.into();
        // 等 mermaid 后台渲染：防抖 200ms 走假时钟，必须推进；渲染完成的
        // 判据取自视图状态本身（`MermaidState::body`），不依赖窗口内部字段。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut ready = false;
        while std::time::Instant::now() < deadline {
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(300));
            cx.update_window(handle, |_, window, _| window.refresh())
                .unwrap();
            cx.run_until_parked();
            ready = cx.read(|cx| {
                view.read(cx)
                    .planned_geometry
                    .mermaid_blocks
                    .iter()
                    .any(|b| {
                        matches!(
                            view.read(cx).mermaid.body(&b.source),
                            MermaidBody::Image { pending: false, .. }
                        )
                    })
            });
            if ready {
                break;
            }
        }
        eprintln!("mermaid ready: {ready}");
        cx.update_window(handle, |_, window, _| window.refresh())
            .unwrap();
        cx.run_until_parked();
        let shot = cx.capture_screenshot(handle).unwrap();
        shot.save("/tmp/live_wide_narrow.png").unwrap();
        eprintln!("saved /tmp/live_wide_narrow.png");

        // 切全宽：表格首行 = 2（标题 + 空行），mermaid 围栏行 = 14。
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.toggle_wide_block(2, cx);
                v.toggle_wide_block(14, cx);
            });
        });
        for _ in 0..3 {
            cx.update_window(handle, |_, window, _| window.refresh())
                .unwrap();
            cx.run_until_parked();
        }
        let shot = cx.capture_screenshot(handle).unwrap();
        shot.save("/tmp/live_wide_full.png").unwrap();
        eprintln!("saved /tmp/live_wide_full.png");

        // 文档级全宽（状态条「全宽」按钮）：全部行铺满，状态条同样铺满，
        // 表格工具栏与 mermaid 卡片的单块「全宽」按钮隐藏。
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.toggle_wide_block(2, cx);
                v.toggle_wide_block(14, cx);
                v.toggle_wide_doc(cx);
            });
        });
        for _ in 0..3 {
            cx.update_window(handle, |_, window, _| window.refresh())
                .unwrap();
            cx.run_until_parked();
        }
        let shot = cx.capture_screenshot(handle).unwrap();
        shot.save("/tmp/live_doc_wide.png").unwrap();
        eprintln!("saved /tmp/live_doc_wide.png");
    }
}

#[cfg(test)]
mod layout_shrink_tests {
    use super::*;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    /// Regression: `live-markdown-content` is a fixed-height flex column;
    /// every row element must be `flex_shrink_0` or blank/rule rows collapse
    /// to 0px on any document taller than the viewport (unclickable blank
    /// lines, caret overlapping the next row, lost paragraph spacing).
    #[gpui::test]
    fn long_doc_small_window_keeps_row_heights(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let mut doc = String::new();
        for i in 0..12 {
            doc.push_str(&format!("# Heading {i}\n\n"));
            doc.push_str(
                "```rust\nfn a() {\n    let x = 1;\n    let y = 2;\n    println!(\"{x} {y}\");\n}\n```\n\n",
            );
            doc.push_str("some paragraph text to fill space and wrap around a bit here\n\n");
            doc.push_str("- item one\n- item two\n- item three\n\n");
            doc.push_str("---\n\n");
        }
        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(gpui::size(px(700.), px(400.)), |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(&doc, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let _view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        vc.refresh().unwrap();
        vc.run_until_parked();

        let code = vc.debug_bounds("live-code-inner");
        assert!(
            code.is_some_and(|b| b.size.height > px(50.)),
            "code card collapsed on long doc: {code:?}"
        );
        // Blank rows must keep their 26px (they were 0px before the
        // flex_shrink_0 fix): clickable + visible caret row.
        let blank = vc.debug_bounds("live-blank-row");
        assert!(
            blank.is_some_and(|b| b.size.height > px(10.)),
            "blank row collapsed on long doc: {blank:?}"
        );
        // The scroll container must exist with a definite height.
        let content = vc.debug_bounds("live-markdown-content");
        assert!(
            content.is_some_and(|b| b.size.height > px(0.)),
            "content bounds missing: {content:?}"
        );
    }
}

#[cfg(test)]
mod scroll_to_caret_tests {
    use super::*;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    /// Editing a **tall container's later rows** must not scroll the view to
    /// the container's top.
    ///
    /// A table grid / code card / quote run is ONE rendered element holding
    /// many rows. GPUI's `ScrollHandle::scroll_to_item` pins an oversized
    /// child's top edge to the viewport top, so a caret on the last table row
    /// used to yank the view up to the table header — pushing the row being
    /// edited off-screen and making it permanently unreachable.
    ///
    /// This asserts the caret's own row stays visible (and that the view did
    /// not jump to the block's top) for a table taller than the viewport.
    #[gpui::test]
    /// Every container taller than the viewport must leave the scroll alone
    /// when the user clicks a row that is already on screen.
    ///
    /// `scroll_to_item` targets the caret's whole *group*, and GPUI resolves a
    /// group taller than the viewport by pinning its **top edge** to the
    /// viewport top. So a click on a late row of any such container used to
    /// yank the view back to the container's first row — pushing the clicked
    /// row off screen and making it uneditable. The correction pass only
    /// rescues the case where the clicked row is still painted; once it falls
    /// out of the virtualization window the view stays stuck at the top.
    ///
    /// The group kinds that can exceed the viewport are exactly
    /// [`Group::Table`] (grid), [`Group::Fence`] (code card), [`Group::Quote`]
    /// and [`Group::Para`] (unbroken runs); [`Group::One`] is a single row and
    /// cannot. This covers all four.
    #[gpui::test]
    fn clicking_visible_row_of_any_tall_container_does_not_scroll(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });

        // Each fixture: (label, document, first line of the tall container).
        // 60 rows/lines is comfortably taller than the 300px window.
        let mut table = String::from("intro paragraph\n\n| col a | col b |\n|---|---|\n");
        for i in 0..40 {
            table.push_str(&format!("| row {i} | value {i} |\n"));
        }
        table.push_str("\nafter\n");

        let mut fence = String::from("intro paragraph\n\n```rust\n");
        for i in 0..60 {
            fence.push_str(&format!("let x{i} = {i};\n"));
        }
        fence.push_str("```\n\nafter\n");

        // One quote run and one unbroken paragraph run: no blank lines inside,
        // so each collapses into a single group.
        let mut quote = String::from("intro paragraph\n\n");
        for i in 0..60 {
            quote.push_str(&format!("> quoted line {i}\n"));
        }
        quote.push_str("\nafter\n");

        let mut para = String::from("intro paragraph\n\n");
        for i in 0..60 {
            para.push_str(&format!("paragraph line {i} with some prose text\n"));
        }
        para.push_str("\nafter\n");

        let mut failures: Vec<String> = Vec::new();
        for (label, doc) in [
            ("table", table),
            ("code card", fence),
            ("quote run", quote),
            ("paragraph run", para),
        ] {
            let cell = std::cell::RefCell::new(None);
            let handle = cx.open_window(gpui::size(px(700.), px(300.)), |_, cx| {
                let view = cx.new(|cx| LiveMarkdownView::with_text(&doc, cx));
                *cell.borrow_mut() = Some(view.clone());
                Host(view)
            });
            let view = cell.into_inner().unwrap();
            let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
            vc.refresh().unwrap();
            vc.run_until_parked();
            vc.update(|window, cx| {
                window.focus(&view.read(cx).focus_handle(), cx);
            });

            // Park the caret on line 0, then scroll well past the container's
            // top so its first line is off screen — the state the bug needs.
            view.update(&mut vc, |v, cx| {
                v.edit(cx, |m| m.move_to(0, 0, false));
            });
            vc.refresh().unwrap();
            vc.run_until_parked();
            view.update(&mut vc, |v, _| {
                v.scroll.set_offset(gpui::point(px(0.), px(-900.)));
            });
            for _ in 0..2 {
                vc.refresh().unwrap();
                vc.run_until_parked();
            }

            // Precondition for the bug: the caret's own row is off screen, so
            // the "already visible → do not scroll" guard does *not* suppress
            // the element-level scroll. (A container's individual rows may not
            // have a recorded layout — a code card paints as one element — so
            // this is checked on the caret row, which always has one.)
            let (offset_before, guard) =
                view.read_with(&vc, |v, _| (v.scroll_offset_y(), v.caret_row_in_view()));
            assert_eq!(
                guard,
                Some(false),
                "{label}: setup: the caret row must be off screen so the guard does not \
                 suppress the scroll (offset {offset_before:.1})"
            );

            // Click a window point inside the viewport (and therefore over the
            // visible part of the tall container).
            let vp_win = view.read_with(&vc, |v, _| v.scroll.bounds());
            let click_at = gpui::point(
                vp_win.origin.x + px(100.),
                vp_win.origin.y + vp_win.size.height / 2.0,
            );
            let cursor_before = view.read_with(&vc, |v, _| v.buffer.cursor().line);
            vc.simulate_click(click_at, gpui::Modifiers::none());
            for _ in 0..6 {
                vc.refresh().unwrap();
                vc.run_until_parked();
            }
            let (cursor_after, offset_after) =
                view.read_with(&vc, |v, _| (v.buffer.cursor().line, v.scroll_offset_y()));

            assert_ne!(
                cursor_after, cursor_before,
                "{label}: setup: the click must move the caret into the container"
            );
            if (offset_after - offset_before).abs() > 1.0 {
                failures.push(format!(
                    "{label}: click moved the view: offset {offset_before:.1} -> \
                     {offset_after:.1} (caret line {cursor_before} -> {cursor_after})"
                ));
            }

            // ...and typing the first character must not scroll either. This is
            // the same requirement one frame later: a keystroke re-arms
            // `scroll_to_cursor`, and if the clicked row's rect was never
            // recorded (a code card paints as one element, so its inner rows
            // may have no layout entry) the guard degrades to "unknown" and the
            // element-level scroll fires again — jumping to the container top
            // exactly when the user starts editing.
            view.update(&mut vc, |v, cx| {
                v.insert_text_for_bench("x", cx);
            });
            for _ in 0..6 {
                vc.refresh().unwrap();
                vc.run_until_parked();
            }
            let offset_typed = view.read_with(&vc, |v, _| v.scroll_offset_y());
            if (offset_typed - offset_after).abs() > 1.0 {
                failures.push(format!(
                    "{label}: typing after the click moved the view: offset \
                     {offset_after:.1} -> {offset_typed:.1}"
                ));
            }
        }

        // Report every failing container, not just the first: they exercise
        // different group kinds and can regress independently.
        assert!(
            failures.is_empty(),
            "clicking an already-visible row must not scroll the view, but these \
             containers moved:\n  {}",
            failures.join("\n  ")
        );
    }

    /// Clicking a visible row of a tall table must not scroll the view.
    ///
    /// The reported bug: with the table's header scrolled out of view, clicking
    /// a late row scrolls the view to the container's **first** row (GPUI's
    /// element-level `scroll_to_item` pins a tall child's top edge to the
    /// viewport top). That pushes the clicked row off-screen, so the user can
    /// never edit the data they clicked on. Code cards and every other
    /// container taller than the viewport behave the same way.
    #[gpui::test]
    fn clicking_visible_row_of_tall_table_does_not_scroll(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let mut doc = String::from("intro paragraph\n\n| col a | col b |\n|---|---|\n");
        for i in 0..40 {
            doc.push_str(&format!("| row {i} | value {i} |\n"));
        }
        doc.push_str("\nafter\n");

        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(gpui::size(px(700.), px(300.)), |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(&doc, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        vc.refresh().unwrap();
        vc.run_until_parked();
        vc.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });

        view.update(&mut vc, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 0, false));
        });
        vc.refresh().unwrap();
        vc.run_until_parked();
        view.update(&mut vc, |v, _| {
            v.scroll.set_offset(gpui::point(px(0.), px(-900.)));
        });
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }

        let (offset_before, vp_h, header_top) = view.read_with(&vc, |v, _| {
            (
                v.scroll_offset_y(),
                f32::from(v.scroll.bounds().size.height),
                v.row_layouts.get(&2).map(|i| i.doc_top).unwrap_or(f32::MAX),
            )
        });
        let vp_top_before = -offset_before;
        assert!(
            header_top < vp_top_before,
            "setup: the table header (top {header_top:.1}) must be scrolled out of \
             view (viewport top {vp_top_before:.1})"
        );

        let table = vc
            .debug_bounds("live-table-outer")
            .expect("table grid must be rendered");
        let vp_win = view.read_with(&vc, |v, _| v.scroll.bounds());
        let click_at = gpui::point(
            vp_win.origin.x + px(100.),
            vp_win.origin.y + vp_win.size.height / 2.0,
        );
        let (click_y, tbl_top, tbl_bottom) = (
            f32::from(click_at.y),
            f32::from(table.origin.y),
            f32::from(table.origin.y + table.size.height),
        );
        assert!(
            click_y >= tbl_top && click_y <= tbl_bottom,
            "the click point must be over the table grid (y {click_y:.1}, \
             table {tbl_top:.1}..{tbl_bottom:.1})"
        );

        let cursor_before = view.read_with(&vc, |v, _| v.buffer.cursor().line);
        vc.simulate_click(click_at, gpui::Modifiers::none());
        for _ in 0..6 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let (cursor_after, offset_after) =
            view.read_with(&vc, |v, _| (v.buffer.cursor().line, v.scroll_offset_y()));

        assert_ne!(
            cursor_after, cursor_before,
            "setup: the click must actually move the caret into the table"
        );
        assert!(
            (offset_after - offset_before).abs() <= 1.0,
            "clicking a visible row of a tall table must not scroll the view: \
             offset {offset_before:.1} -> {offset_after:.1} (caret line {cursor_before} -> \
             {cursor_after}, viewport height {vp_h:.1})"
        );
    }

    #[gpui::test]
    fn tall_table_last_row_stays_visible(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        // A table with many rows: the grid is far taller than the 300px window.
        let mut doc = String::from("intro paragraph\n\n");
        doc.push_str("| col a | col b |\n|---|---|\n");
        for i in 0..40 {
            doc.push_str(&format!("| row {i} | value {i} |\n"));
        }
        doc.push_str("\nafter\n");

        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(gpui::size(px(700.), px(300.)), |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(&doc, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        vc.refresh().unwrap();
        vc.run_until_parked();
        vc.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });

        // Put the caret on the table's LAST data row (line index: 2 intro
        // lines + 2 header lines + 40 rows → the last row is line 43).
        let last_row = 2 + 2 + 39;
        view.update(&mut vc, |v, cx| {
            v.edit(cx, |m| m.move_to(last_row, 3, false));
        });
        vc.refresh().unwrap();
        vc.run_until_parked();
        // The caret row must be inside the viewport.
        let (offset, vp_h, row_top, row_bottom) = view.read_with(&vc, |v, _| {
            let line = v.buffer.cursor().line;
            let info = v
                .row_layouts
                .get(&line)
                .unwrap_or_else(|| panic!("caret row {line} has no recorded layout"));
            (
                v.scroll_offset_y(),
                f32::from(v.scroll.bounds().size.height),
                info.doc_top,
                info.doc_bottom,
            )
        });
        let vp_top = -offset;
        let vp_bottom = vp_top + vp_h;
        assert!(
            row_top >= vp_top - 1.0 && row_bottom <= vp_bottom + 1.0,
            "caret row must be visible: row {row_top:.1}..{row_bottom:.1} \
             viewport {vp_top:.1}..{vp_bottom:.1}"
        );
        // And the view must NOT have jumped to the table's first line: the
        // header (line 2) must be above the viewport top.
        let header_bottom = view.read_with(&vc, |v, _| {
            v.row_layouts
                .get(&2)
                .map(|i| i.doc_bottom)
                .unwrap_or(f32::MAX)
        });
        assert!(
            header_bottom <= vp_top + 1.0,
            "view must not scroll back to the table header \
             (header bottom {header_bottom:.1} vs viewport top {vp_top:.1})"
        );
    }

    /// Same guarantee for a code card: editing a late code line must not jump
    /// the view to the card's first line.
    #[gpui::test]
    fn tall_code_card_late_line_stays_visible(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let mut doc = String::from("intro\n\n```rust\n");
        for i in 0..60 {
            doc.push_str(&format!("let x{i} = {i};\n"));
        }
        doc.push_str("```\n\nafter\n");

        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(gpui::size(px(700.), px(300.)), |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(&doc, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        vc.refresh().unwrap();
        vc.run_until_parked();
        vc.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });

        // A late code line (inside the card).
        let late = 2 + 1 + 55;
        view.update(&mut vc, |v, cx| {
            v.edit(cx, |m| m.move_to(late, 3, false));
        });
        vc.refresh().unwrap();
        vc.run_until_parked();

        let (offset, vp_h, row_top, row_bottom) = view.read_with(&vc, |v, _| {
            let line = v.buffer.cursor().line;
            let info = v
                .row_layouts
                .get(&line)
                .unwrap_or_else(|| panic!("caret row {line} has no recorded layout"));
            (
                v.scroll_offset_y(),
                f32::from(v.scroll.bounds().size.height),
                info.doc_top,
                info.doc_bottom,
            )
        });
        let vp_top = -offset;
        let vp_bottom = vp_top + vp_h;
        assert!(
            row_top >= vp_top - 1.0 && row_bottom <= vp_bottom + 1.0,
            "caret row must be visible: row {row_top:.1}..{row_bottom:.1} \
             viewport {vp_top:.1}..{vp_bottom:.1}"
        );
        let first_code_bottom = view.read_with(&vc, |v, _| {
            v.row_layouts
                .get(&3)
                .map(|i| i.doc_bottom)
                .unwrap_or(f32::MAX)
        });
        assert!(
            first_code_bottom <= vp_top + 1.0,
            "view must not scroll back to the card's first line \
             (first line bottom {first_code_bottom:.1} vs viewport top {vp_top:.1})"
        );
    }

    /// The same guarantee for the remaining multi-row containers: a tall
    /// blockquote run and a tall paragraph run. Both are one element holding
    /// many rows, so the element-level scroll would pin their first row to the
    /// viewport top and push a late row's caret off-screen.
    #[gpui::test]
    fn tall_quote_and_paragraph_late_rows_stay_visible(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });

        // `(label, doc, caret line)` — each container is far taller than the
        // 300px window.
        let mut quote = String::from("intro\n\n");
        for i in 0..40 {
            quote.push_str(&format!("> quoted line {i}\n"));
        }
        quote.push_str("\nafter\n");

        // A single paragraph run (no blank lines) is one `Group::Para`.
        let mut para = String::from("intro\n\n");
        for i in 0..40 {
            para.push_str(&format!("paragraph line {i}\n"));
        }
        para.push_str("\nafter\n");

        for (label, doc, caret_line) in [("quote", quote, 2 + 39), ("paragraph", para, 2 + 39)] {
            let cell = std::cell::RefCell::new(None);
            let handle = cx.open_window(gpui::size(px(700.), px(300.)), |_, cx| {
                let view = cx.new(|cx| LiveMarkdownView::with_text(&doc, cx));
                *cell.borrow_mut() = Some(view.clone());
                Host(view)
            });
            let view = cell.into_inner().unwrap();
            let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
            vc.refresh().unwrap();
            vc.run_until_parked();
            vc.update(|window, cx| {
                window.focus(&view.read(cx).focus_handle(), cx);
            });

            view.update(&mut vc, |v, cx| {
                v.edit(cx, |m| m.move_to(caret_line, 2, false));
            });
            vc.refresh().unwrap();
            vc.run_until_parked();

            let (offset, vp_h, row_top, row_bottom) = view.read_with(&vc, |v, _| {
                let line = v.buffer.cursor().line;
                let info = v
                    .row_layouts
                    .get(&line)
                    .unwrap_or_else(|| panic!("{label}: caret row {line} has no layout"));
                (
                    v.scroll_offset_y(),
                    f32::from(v.scroll.bounds().size.height),
                    info.doc_top,
                    info.doc_bottom,
                )
            });
            let vp_top = -offset;
            let vp_bottom = vp_top + vp_h;
            assert!(
                row_top >= vp_top - 1.0 && row_bottom <= vp_bottom + 1.0,
                "{label}: caret row must be visible: row {row_top:.1}..{row_bottom:.1} \
                 viewport {vp_top:.1}..{vp_bottom:.1}"
            );
            // The container's first row must be scrolled past (not pinned to
            // the viewport top).
            let first_row_bottom = view.read_with(&vc, |v, _| {
                v.row_layouts
                    .get(&2)
                    .map(|i| i.doc_bottom)
                    .unwrap_or(f32::MAX)
            });
            assert!(
                first_row_bottom <= vp_top + 1.0,
                "{label}: view must not scroll back to the container's first row \
                 (first row bottom {first_row_bottom:.1} vs viewport top {vp_top:.1})"
            );
        }
    }

    /// The "caret row already visible → do not scroll at all" fast path must
    /// actually engage, and must be reachable when the scroll decision is made.
    ///
    /// `caret_row_in_view` used to read `row_layouts`, which `render` clears at
    /// its top and only repopulates during paint — so the lookup always returned
    /// `None`, the guard was dead, and the element-level `scroll_to_item` (the
    /// very call that yanks a tall container's top edge to the viewport top)
    /// ran on every caret frame. The rect now comes from the previous frame, so
    /// this asserts the state the guard depends on is genuinely available at the
    /// point of use, not just that the end position is right.
    #[gpui::test]
    fn caret_row_rect_is_available_for_the_scroll_decision(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        // Tall table: a single element containing many rows.
        let mut doc = String::from("intro paragraph\n\n| col a | col b |\n|---|---|\n");
        for i in 0..40 {
            doc.push_str(&format!("| row {i} | value {i} |\n"));
        }
        doc.push_str("\nafter\n");

        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(gpui::size(px(700.), px(300.)), |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(&doc, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        vc.refresh().unwrap();
        vc.run_until_parked();
        vc.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });

        // Put the caret on a middle table row and let the scroll settle.
        let caret_line = 2 + 2 + 20;
        view.update(&mut vc, |v, cx| {
            v.edit(cx, |m| m.move_to(caret_line, 3, false));
        });
        for _ in 0..6 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }

        // The retained rect must exist, match the caret row, and be stamped
        // with the current text version — otherwise the guard degrades to
        // `None` and the fast path is dead again.
        //
        // Crucially this is asserted with `row_layouts` **cleared**, which is
        // the state `render` leaves it in when the scroll decision is made
        // (`render` empties it at the top; `LiveLine::paint` refills it later
        // in the same frame). Asserting from outside a frame without clearing
        // would observe the post-paint map and pass even with the dead lookup.
        let (rect, in_view) = view.update(&mut vc, |v, _| {
            v.row_layouts.clear();
            (v.caret_row_rect, v.caret_row_in_view())
        });
        let (_line, _version, doc_top, doc_bottom) =
            rect.expect("caret row rect must be retained across the per-frame clear");
        assert!(
            doc_bottom > doc_top,
            "retained rect must be a real measurement ({doc_top}..{doc_bottom})"
        );
        assert_eq!(
            in_view,
            Some(true),
            "with `row_layouts` cleared (the state at the scroll decision), the guard \
             must still report caret row {caret_line} visible from the retained rect \
             {doc_top:.1}..{doc_bottom:.1} — `Some(true)` is what suppresses the \
             element-level scroll on the next typing frame"
        );

        // The guard must survive an intervening edit. Keying it on the text
        // version made every keystroke invalidate the rect, so typing in a tall
        // container re-armed `scroll_to_item` on each character and jumped to
        // the container's top edge — the same jump-to-header bug as clicking,
        // from the keyboard. Staleness is handled by the correction pass, which
        // re-measures and nudges minimally.
        // Deliberately NO refresh between the edit and the check: `render` makes
        // this decision *before* paint, so at that moment the text version has
        // already advanced while `caret_row_rect` still carries the previous
        // frame's stamp. That is precisely the state a typing frame sees.
        let (stale_version, in_view_after_edit) = view.update(&mut vc, |v, cx| {
            v.insert_text_for_bench("y", cx);
            v.row_layouts.clear();
            let stale = v.caret_row_rect.map(|(_, ver, _, _)| ver) != Some(v.buffer.text_version());
            (stale, v.caret_row_in_view())
        });
        assert!(
            stale_version,
            "setup: the rect must still carry the pre-edit version at this point"
        );
        assert_eq!(
            in_view_after_edit,
            Some(true),
            "an edit that did not move the caret must not invalidate the rect: the \
             guard has to stay `Some(true)` so typing does not re-arm the scroll"
        );

        // Typing one character must not move the view at all: the caret row is
        // visible, so the fast path suppresses `scroll_to_item`.
        let before = view.read_with(&vc, |v, _| v.scroll_offset_y());
        view.update(&mut vc, |v, cx| {
            v.insert_text_for_bench("x", cx);
        });
        for _ in 0..6 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let after = view.read_with(&vc, |v, _| v.scroll_offset_y());
        assert!(
            (after - before).abs() <= 1.0,
            "typing in a visible tall container must not scroll: {before:.1} -> {after:.1}"
        );
    }

    /// Starting to edit must not scroll the view, for every tall container.
    ///
    /// This is the keyboard half of the reported bug. A keystroke goes through
    /// `edit`, which arms `scroll_to_cursor`; the render loop then resolves it
    /// with the element-level `scroll_to_item`, and GPUI pins a group taller
    /// than the viewport by its **top edge** — so the first character typed on
    /// a late row of a tall table/code card/quote/paragraph jumped the view
    /// back to the container's first row, off the row being edited. Typing on
    /// an already-visible row must move nothing at all.
    #[gpui::test]
    fn typing_in_visible_tall_container_does_not_scroll(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });

        let mut table = String::from("intro paragraph\n\n| col a | col b |\n|---|---|\n");
        for i in 0..40 {
            table.push_str(&format!("| row {i} | value {i} |\n"));
        }
        table.push_str("\nafter\n");

        let mut fence = String::from("intro paragraph\n\n```rust\n");
        for i in 0..60 {
            fence.push_str(&format!("let x{i} = {i};\n"));
        }
        fence.push_str("```\n\nafter\n");

        let mut quote = String::from("intro paragraph\n\n");
        for i in 0..60 {
            quote.push_str(&format!("> quoted line {i}\n"));
        }
        quote.push_str("\nafter\n");

        let mut para = String::from("intro paragraph\n\n");
        for i in 0..60 {
            para.push_str(&format!("paragraph line {i} with some prose text\n"));
        }
        para.push_str("\nafter\n");

        let mut failures: Vec<String> = Vec::new();
        for (label, doc, caret_line) in [
            ("table", table, 2 + 2 + 30usize),
            ("code card", fence, 2 + 1 + 40),
            ("quote run", quote, 2 + 40),
            ("paragraph run", para, 2 + 40),
        ] {
            let cell = std::cell::RefCell::new(None);
            let handle = cx.open_window(gpui::size(px(700.), px(300.)), |_, cx| {
                let view = cx.new(|cx| LiveMarkdownView::with_text(&doc, cx));
                *cell.borrow_mut() = Some(view.clone());
                Host(view)
            });
            let view = cell.into_inner().unwrap();
            let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
            vc.refresh().unwrap();
            vc.run_until_parked();
            vc.update(|window, cx| {
                window.focus(&view.read(cx).focus_handle(), cx);
            });

            // Put the caret on a late row of the container and let the scroll
            // settle, then confirm the row is on screen and the container's
            // first line is not.
            view.update(&mut vc, |v, cx| {
                v.edit(cx, |m| m.move_to(caret_line, 2, false));
            });
            for _ in 0..4 {
                vc.refresh().unwrap();
                vc.run_until_parked();
            }
            let (offset_before, guard) =
                view.read_with(&vc, |v, _| (v.scroll_offset_y(), v.caret_row_in_view()));
            assert_eq!(
                guard,
                Some(true),
                "{label}: setup: the caret row must be visible before typing"
            );

            // The decision that matters is made in `render`, *before* paint:
            // `scroll_to_item` runs only when this guard is not `Some(true)`.
            // Check it immediately after the edit, with no repaint in between —
            // that is exactly the state a typing frame sees. (Sampling the
            // offset alone cannot detect the defect: the element-level scroll
            // pins the container's top edge for one prepaint and the deferred
            // correction pass restores it inside the same refresh, so the
            // observable offset barely moves. In a large document the
            // correction cannot recover at all — the jumped-away row is
            // virtualized out, so `row_layouts` has no entry and the view stays
            // stuck at the container top.)
            let guard_during_typing = view.update(&mut vc, |v, cx| {
                v.insert_text_for_bench("x", cx);
                v.caret_row_in_view()
            });
            if guard_during_typing != Some(true) {
                failures.push(format!(
                    "{label}: typing re-armed the element-level scroll (guard \
                     {guard_during_typing:?} instead of Some(true)), which pins the \
                     container's top edge to the viewport top (caret line {caret_line})"
                ));
            }
            // ...and the view must stay put across every frame of the repaint.
            let mut worst = 0.0f32;
            for _ in 0..6 {
                vc.refresh().unwrap();
                vc.run_until_parked();
                let off = view.read_with(&vc, |v, _| v.scroll_offset_y());
                worst = worst.max((off - offset_before).abs());
            }
            if worst > 1.0 {
                failures.push(format!(
                    "{label}: typing moved the view by up to {worst:.1}px \
                     (settled at {offset_before:.1}, caret line {caret_line})"
                ));
            }
        }

        assert!(
            failures.is_empty(),
            "typing on a visible row must not scroll the view, but these containers \
             moved:\n  {}",
            failures.join("\n  ")
        );
    }

    /// Moving the caret below the viewport must scroll it into view
    /// (guise `ensure_cursor_visible` parity; the rows column tracks its
    /// children with the scroll handle and we `scroll_to_item` the caret's
    /// element).
    #[gpui::test]
    fn caret_below_viewport_scrolls_into_view(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let mut doc = String::new();
        for i in 0..30 {
            doc.push_str(&format!("paragraph {i} with some text\n\n"));
        }
        doc.push_str("final line\n");
        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(gpui::size(px(700.), px(300.)), |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(&doc, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        vc.refresh().unwrap();
        vc.run_until_parked();

        // Before: at top (offset 0).
        let offset0 = view.read_with(&vc, |v, _| v.scroll_offset_y());
        assert_eq!(offset0, 0.0, "initial scroll must be at top");

        // Focus + jump the caret to the last line.
        vc.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        view.update(&mut vc, |v, cx| {
            v.edit(cx, |m| m.doc_end(false));
        });
        vc.refresh().unwrap();
        vc.run_until_parked();
        let offset1 = view.read_with(&vc, |v, _| v.scroll_offset_y());
        assert!(
            offset1 < -50.0,
            "caret at doc end must scroll down (offset {offset1})"
        );

        // Jump back to the top: the caret's element scrolls back up.
        view.update(&mut vc, |v, cx| {
            v.edit(cx, |m| m.doc_start(false));
        });
        vc.refresh().unwrap();
        vc.run_until_parked();
        let offset2 = view.read_with(&vc, |v, _| v.scroll_offset_y());
        assert!(
            offset2 > -50.0,
            "caret back at doc start must scroll up (offset {offset2})"
        );
    }

    /// 大文档行虚拟化：只建视口内 group 的元素（blink/主题刷新不再
    /// 全量布局绘制，主线程不再被大文档卡死）；caret 跳转仍把 caret 组
    /// 纳入窗口并滚动到位。
    #[gpui::test]
    fn large_doc_virtualizes_row_elements(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let mut doc = String::new();
        for i in 0..300 {
            doc.push_str(&format!("# Heading {i}\n\npara {i} text here\n\n"));
        }
        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(gpui::size(px(700.), px(400.)), |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(&doc, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        vc.refresh().unwrap();
        vc.run_until_parked();
        let (total, rendered, virtualized) =
            view.read_with(&vc, |v, _| v.last_virtualization_stats());
        assert!(virtualized, "300-heading doc must virtualize");
        assert!(total > 200, "expected hundreds of groups, got {total}");
        assert!(
            rendered < total,
            "only the viewport window may render ({rendered}/{total})"
        );
        assert!(rendered > 0, "viewport must render something");
        // Caret 跳到文末：caret 组必须进窗口，视图随之滚动。
        view.update(&mut vc, |v, cx| {
            v.edit(cx, |m| m.doc_end(false));
        });
        vc.refresh().unwrap();
        vc.run_until_parked();
        let (total2, rendered2, virtualized2) =
            view.read_with(&vc, |v, _| v.last_virtualization_stats());
        assert!(virtualized2, "must stay virtualized after caret jump");
        assert_eq!(total2, total, "group count must be stable");
        assert!(rendered2 < total2);
        let offset = view.read_with(&vc, |v, _| v.scroll_offset_y());
        assert!(
            offset < -50.0,
            "caret at doc end must scroll down (offset {offset})"
        );
    }
}

#[cfg(test)]
mod scroll_stability_tests {
    use super::*;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    struct Snap {
        /// Viewport-relative position of two fixed groups (one near the
        /// bottom window, one far above it): group_top_in_content -
        /// scroll_distance. With no input these must be bit-stable, else
        /// the user sees content jump (bottom-up jitter).
        pos_a: f32,
        pos_b: f32,
    }

    /// Diagnostic: scroll to bottom, then step upward like wheel events.
    /// No-input frames must keep every content point glued; scroll steps
    /// must move content by exactly the input delta.
    #[gpui::test]
    fn bottom_scroll_up_diagnostic(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let mut doc = String::new();
        for i in 0..300 {
            doc.push_str(&format!("# Heading {i}\n\npara {i} text here\n\n"));
        }
        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(gpui::size(px(700.), px(400.)), |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(&doc, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        // Fixed probe groups: A near the bottom window, B far above it.
        let (ga, gb) = (1190usize, 600usize);
        let snap =
            |view: &gpui::Entity<LiveMarkdownView>, vc: &mut gpui::VisualTestContext| -> Snap {
                view.read_with(vc, |v, _| {
                    let off = f32::from(v.scroll.offset().y);
                    Snap {
                        pos_a: v.virt_prefix.get(ga).copied().unwrap_or(-99999.0) + off,
                        pos_b: v.virt_prefix.get(gb).copied().unwrap_or(-99999.0) + off,
                    }
                })
            };
        let force_frame = |view: &gpui::Entity<LiveMarkdownView>,
                           vc: &mut gpui::VisualTestContext| {
            view.update(vc, |_, cx| cx.notify());
            vc.refresh().unwrap();
            vc.run_until_parked();
        };
        let assert_glued = |prev: &Snap, s: &Snap, ctx: &str| {
            assert!(
                (s.pos_a - prev.pos_a).abs() <= 1.0 && (s.pos_b - prev.pos_b).abs() <= 1.0,
                "content jumped with no input at {ctx}: posA {:.1}->{:.1} posB {:.1}->{:.1}",
                prev.pos_a,
                s.pos_a,
                prev.pos_b,
                s.pos_b
            );
        };
        // Settle onto the true bottom: `max_offset` lags layout by a
        // frame, so a single set-to-max can land above the bottom when the
        // total is still converging. Repeat until the offset reaches max.
        for _ in 0..6 {
            vc.refresh().unwrap();
            vc.run_until_parked();
            let done = view.read_with(&vc, |v, _| {
                let o = v.scroll.offset();
                let m = v.scroll.max_offset();
                (f32::from(o.y) + f32::from(m.y)).abs() <= 1.0
            });
            view.update(&mut vc, |v, _| {
                let m = v.scroll.max_offset();
                v.scroll.set_offset(gpui::point(px(0.), -m.y));
            });
            if done {
                break;
            }
        }
        vc.refresh().unwrap();
        vc.run_until_parked();
        let mut prev = snap(&view, &mut vc);
        view.read_with(&vc, |v, _| {
            let o = f32::from(v.scroll.offset().y);
            let m = f32::from(v.scroll.max_offset().y);
            assert!(
                (o + m).abs() <= 1.0,
                "test setup never reached bottom: off {o:.1} max {m:.1}"
            );
        });
        for k in 0..4 {
            force_frame(&view, &mut vc);
            let s = snap(&view, &mut vc);
            assert_glued(&prev, &s, &format!("bottom+f{k}"));
            prev = s;
        }
        for step in 0..12 {
            view.update(&mut vc, |v, _| {
                let o = v.scroll.offset();
                v.scroll.set_offset(gpui::point(o.x, o.y + px(80.)));
            });
            vc.refresh().unwrap();
            vc.run_until_parked();
            let s = snap(&view, &mut vc);
            // Scroll-up adds +80 to offset.y, so each group's
            // viewport-relative position must grow by exactly +80 (not jump).
            let d = s.pos_a - prev.pos_a;
            assert!(
                (d - 80.0).abs() <= 25.0,
                "step {step}: content moved {d:.1}px for 80px input (jump?)"
            );
            prev = s;
            for k in 0..2 {
                force_frame(&view, &mut vc);
                let f = snap(&view, &mut vc);
                assert_glued(&prev, &f, &format!("up{step}+f{k}"));
                prev = f;
            }
        }
    }
}

#[cfg(test)]
mod interaction_fallback_tests {
    use super::*;
    use gpui::point;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    const DOC: &str = "hello world text\n\nsecond paragraph here";

    fn setup(
        cx: &mut gpui::TestAppContext,
        doc: &str,
    ) -> (gpui::Entity<LiveMarkdownView>, gpui::VisualTestContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(gpui::size(px(700.), px(500.)), |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(doc, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        vc.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        vc.refresh().unwrap();
        vc.run_until_parked();
        (view, vc)
    }

    /// Dragging inside one table cell must track the pointer, even though the
    /// table's toolbar appears as the gesture starts.
    ///
    /// The toolbar is laid out at the table's **top**, so revealing it (which
    /// happens as soon as the cursor enters the table) makes the table taller
    /// and slides every row down. When that happens between the press and the
    /// drag moves, the rows move out from under the pointer: the endpoint lands
    /// on the row above and the drag spans two rows — reported as "the caret
    /// doesn't follow the mouse, it selects a whole table row".
    #[gpui::test]
    fn dragging_in_a_cell_tracks_the_pointer_despite_the_toolbar(cx: &mut gpui::TestAppContext) {
        const D: &str = "intro paragraph above\n\n| alpha bravo charlie | second cell |\n|---|---|\n| delta echo foxtrot | golf hotel |\n| india juliet | kilo lima |\n\ntail\n";
        let (view, mut vc) = setup(cx, D);
        // Park the caret OUTSIDE the table so the toolbar starts hidden.
        view.update(&mut vc, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 3, false));
            v.after_move(cx);
        });
        vc.refresh().unwrap();
        vc.run_until_parked();

        // `di` is the `grid_rows` index: 0 = header, 1 = delimiter,
        // 2 = source line 4, 3 = source line 5 (the last data row).
        let cell = vc
            .debug_bounds("live-table-cell-3-0")
            .expect("the last data row's cell must render");
        let y = cell.center().y;
        let x0 = cell.left() + px(30.);
        vc.simulate_mouse_down(
            point(x0, y),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vc.run_until_parked();
        let pressed = view.read_with(&vc, |v, _| v.buffer.cursor());
        assert_eq!(
            pressed.line, 5,
            "setup: the press must land on the intended row, got {pressed:?}"
        );

        // Drag rightwards across the same cell, sampling the endpoint.
        let mut ends = Vec::new();
        for step in 1..=6 {
            let x = x0 + px(step as f32 * 15.);
            vc.simulate_mouse_move(
                point(x, y),
                gpui::MouseButton::Left,
                gpui::Modifiers::default(),
            );
            vc.run_until_parked();
            let (cursor, sel) =
                view.read_with(&vc, |v, _| (v.buffer.cursor(), v.buffer.selection()));
            // Sample the selection's *end* when there is one (the drag's moving
            // end), else the caret.
            ends.push((step, sel.map(|(_, e)| e).unwrap_or(cursor)));
        }
        for (step, end) in &ends {
            assert_eq!(
                end.line, 5,
                "step{step}: the drag endpoint must stay on the pressed row, got {end:?} \
                 (all samples: {ends:?})"
            );
        }
        let cols: Vec<usize> = ends.iter().map(|(_, e)| e.col).collect();
        assert!(
            cols.windows(2).all(|w| w[0] <= w[1]) && cols.last() > cols.first(),
            "the endpoint must follow the pointer across the cell text, got {cols:?}"
        );
    }

    /// B4: a click on live text is claimed by the LiveLine and lands a
    /// precise column.
    #[gpui::test]
    fn click_on_text_is_precise(cx: &mut gpui::TestAppContext) {
        let (view, mut vc) = setup(cx, "hello world text");
        let para = vc.debug_bounds("live-para").expect("para group");
        // Click 40px into the first paragraph's text.
        vc.simulate_mouse_down(
            point(para.left() + px(40.), para.top() + px(13.)),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vc.run_until_parked();
        let cursor = view.read_with(&vc, |v, _| v.buffer.cursor());
        assert_eq!(cursor.line, 0, "click in first paragraph");
        assert!(
            (1..=12).contains(&cursor.col),
            "x-precise column expected, got {}",
            cursor.col
        );
    }

    /// B4: clicks in dead zones (margins between rows, the blank row's
    /// padding) still land the cursor on the nearest line — no dead clicks.
    #[gpui::test]
    fn dead_zone_clicks_land_nearest_line(cx: &mut gpui::TestAppContext) {
        let (view, mut vc) = setup(cx, DOC);
        let blank = vc.debug_bounds("live-blank-row").expect("blank row");
        // 1) Click inside the blank row itself: its handler targets line 1.
        vc.simulate_mouse_down(
            point(blank.left() + px(100.), blank.top() + px(13.)),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vc.run_until_parked();
        assert_eq!(view.read_with(&vc, |v, _| v.buffer.cursor()).line, 1);

        // 2) Click in the margin just above the blank (paragraph A's
        // my_3 margin — no row element owns it): the root fallback maps to
        // the nearest line.
        vc.simulate_mouse_down(
            point(blank.left() + px(100.), blank.top() - px(6.)),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vc.run_until_parked();
        let cursor = view.read_with(&vc, |v, _| v.buffer.cursor());
        assert!(
            cursor.line <= 1,
            "margin click should land on the blank or the paragraph above, got line {}",
            cursor.line
        );

        // 3) Click in the margin just below the blank (paragraph B's
        // margin): nearest is the blank or paragraph B.
        vc.simulate_mouse_down(
            point(blank.left() + px(100.), blank.bottom() + px(6.)),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vc.run_until_parked();
        let cursor = view.read_with(&vc, |v, _| v.buffer.cursor());
        assert!(
            (1..=2).contains(&cursor.line),
            "margin click below the blank should land on line 1 or 2, got {}",
            cursor.line
        );
    }

    /// B5: dragging across the blank row keeps extending the selection
    /// (the drag fallback covers positions no LiveLine band contains).
    #[gpui::test]
    fn drag_across_blank_keeps_selecting(cx: &mut gpui::TestAppContext) {
        let (view, mut vc) = setup(cx, DOC);
        let blank = vc.debug_bounds("live-blank-row").expect("blank row");
        // Press on paragraph A, drag into the blank band, then into B.
        vc.simulate_mouse_down(
            point(blank.left() + px(10.), blank.top() - px(16.)),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vc.simulate_mouse_move(
            point(blank.left() + px(60.), blank.top() + px(13.)),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vc.run_until_parked();
        let mid = view.read_with(&vc, |v, _| v.buffer.selection());
        assert!(
            mid.is_some_and(|(s, e)| s.line == 0 && e.line == 1),
            "drag into the blank should extend the selection to line 1, got {:?}",
            mid
        );
        vc.simulate_mouse_move(
            point(blank.left() + px(60.), blank.bottom() + px(40.)),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vc.run_until_parked();
        let end = view.read_with(&vc, |v, _| v.buffer.selection());
        assert!(
            end.is_some_and(|(s, e)| s.line == 0 && e.line == 2),
            "drag into paragraph B should extend the selection to line 2, got {:?}",
            end
        );
    }

    /// B6: Up/Down move by visual (soft-wrapped) rows with a sticky goal x.
    #[gpui::test]
    fn visual_row_movement(cx: &mut gpui::TestAppContext) {
        let long = "word ".repeat(60); // wraps to 3+ visual rows at 700px
        let doc = format!("{long}\nsecond line\n");
        let (view, mut vc) = setup(cx, &doc);
        let cursor = |vc: &gpui::VisualTestContext| view.read_with(vc, |v, _| v.buffer.cursor());
        // Start at the beginning of the wrapped paragraph.
        view.update(&mut vc, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 0, false));
        });
        vc.refresh().unwrap();
        vc.run_until_parked();
        // Down twice stays on source line 0 (visual rows 1 → 2).
        view.update(&mut vc, |v, cx| v.move_visual(true, false, cx));
        let c1 = cursor(&vc);
        assert_eq!(c1.line, 0, "first Down stays on the wrapped line");
        assert!(c1.col > 0, "column advanced to visual row 2");
        // Keep moving down within the wrapped line: columns only advance.
        let mut prev = c1.col;
        let mut downs = 0;
        while cursor(&vc).line == 0 && downs < 10 {
            view.update(&mut vc, |v, cx| v.move_visual(true, false, cx));
            downs += 1;
            let c = cursor(&vc);
            if c.line != 0 {
                break; // crossed to the next source line
            }
            assert!(c.col > prev, "Down must advance within the line: {c:?}");
            prev = c.col;
        }
        // It eventually crosses to the next source line.
        let c3 = cursor(&vc);
        assert_eq!(c3.line, 1, "repeated Down crosses to line 1");
        // Up goes back to the LAST visual row of line 0 (sticky goal x).
        view.update(&mut vc, |v, cx| v.move_visual(false, false, cx));
        let c4 = cursor(&vc);
        assert_eq!(c4.line, 0, "Up returns to line 0");
        assert!(c4.col > c1.col, "and lands on its last visual row");
    }

    /// C2: consecutive paragraph lines render as ONE group without
    /// inter-row margins (the preview joins them into one paragraph).
    #[gpui::test]
    fn paragraph_run_renders_as_one_block(cx: &mut gpui::TestAppContext) {
        let (view, mut vc) = setup(cx, "line one here\nline two here");
        let para = vc.debug_bounds("live-para").expect("para group");
        // Two 15px/1.75 rows ≈ 52.5px. The old per-row my_3 layout added a
        // 24px gap between them (≈76.5px); one block must stay near 2 rows.
        assert!(
            para.size.height < px(65.),
            "two joined paragraph lines must not carry inter-row margins: {para:?}"
        );
        assert!(para.size.height > px(45.), "two lines of text: {para:?}");
        let _ = view;
    }

    /// 回归：点击实时编辑器内容视口之外的右侧兄弟面板（如终端）时，
    /// `LiveLine` 的窗口级全局鼠标监听不得认领该点击 —— 否则会
    /// `window.focus` 把焦点抢回 live 编辑器并 `stop_propagation`，
    /// 导致点击终端无法把焦点切过去。
    #[gpui::test]
    fn click_outside_content_viewport_keeps_sibling_focus(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });

        struct RightPane {
            focus: gpui::FocusHandle,
        }
        impl RightPane {
            fn new(cx: &mut Context<Self>) -> Self {
                Self {
                    focus: cx.focus_handle(),
                }
            }
        }
        impl gpui::Render for RightPane {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
                    .size_full()
                    .track_focus(&self.focus)
                    .debug_selector(|| "right-pane".into())
            }
        }

        struct SplitHost {
            live: gpui::Entity<LiveMarkdownView>,
            right: gpui::Entity<RightPane>,
        }
        impl gpui::Render for SplitHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
                    .size_full()
                    .flex()
                    .flex_row()
                    .child(gpui::div().w(px(600.)).h_full().child(self.live.clone()))
                    .child(gpui::div().flex_1().h_full().child(self.right.clone()))
            }
        }

        let (host, vc) = cx.add_window_view(|_, cx| {
            let live = cx.new(|cx| LiveMarkdownView::with_text(DOC, cx));
            let right = cx.new(RightPane::new);
            SplitHost { live, right }
        });
        let live = host.read_with(vc, |h, _| h.live.clone());
        let right_focus = host.read_with(vc, |h, cx| h.right.read(cx).focus.clone());
        vc.update(|window, cx| {
            window.focus(&live.read(cx).focus_handle(), cx);
        });
        vc.refresh().unwrap();
        vc.run_until_parked();

        let para = vc.debug_bounds("live-para").expect("para group");
        let right = vc.debug_bounds("right-pane").expect("right pane");
        // 点击右侧面板：x 在 live 内容视口之外，y 落在首行带内 —— 修复前
        // LiveLine 的全局监听会把它当成“行尾空白”认领并抢走焦点。
        vc.simulate_mouse_down(
            point(right.left() + px(20.), para.top() + px(13.)),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vc.run_until_parked();
        vc.update(|window, _| {
            assert!(
                right_focus.is_focused(window),
                "点击兄弟面板必须把焦点切过去，live 编辑器不得抢回"
            );
        });
    }
}

#[cfg(test)]
mod live_ime_tests {
    use super::*;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    /// 建视图 + 聚焦 + 首帧（输入处理器注册与命中记录都发生在 paint）。
    fn setup<'a>(
        cx: &'a mut gpui::TestAppContext,
        doc: &str,
    ) -> (
        gpui::Entity<LiveMarkdownView>,
        &'a mut gpui::VisualTestContext,
    ) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(doc, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        (view, cx)
    }

    /// 某格内容文本（去 padding）。
    fn cell_text(v: &LiveMarkdownView, line: usize, ci: usize) -> String {
        let text = v.buffer.line(line).unwrap_or("").to_string();
        let (cs, ce) = cell_content_cols(&text, ci).expect("该行应是表格行");
        text.chars().skip(cs).take(ce - cs).collect()
    }

    /// 中文 IME 全链路：拼音组字两帧 + 提交中文 —— 组字区间（UTF-16）与
    /// 光标逐帧跟随，提交后标记清除、光标在提交文本之后。
    #[gpui::test]
    fn live_ime_composition_and_commit_cjk(cx: &mut gpui::TestAppContext) {
        let (view, cx) = setup(cx, "héllo\n");
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 5, false)); // 行尾（byte 6）
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        // 第 1 帧：平台无显式区间，插入拼音 `n`，相对插入文本的选区 1..1。
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.replace_and_mark_text_in_range(None, "n", Some(1..1), window, cx);
            });
        });
        assert_eq!(
            view.read_with(cx, |v, _| v.text()),
            "héllon\n",
            "组字文本应入 buffer"
        );
        let marked =
            cx.update(|window, cx| view.update(cx, |v, cx| v.marked_text_range(window, cx)));
        assert_eq!(marked, Some(5..6), "组字区间 = 刚插入的 n（UTF-16）");
        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!((c.line, c.col), (0, 6), "光标应在组字文本末尾");

        // 第 2 帧：显式区间（旧标记 5..6）替换为整段拼音 `nihao`。
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.replace_and_mark_text_in_range(Some(5..6), "nihao", Some(5..5), window, cx);
            });
        });
        assert_eq!(view.read_with(cx, |v, _| v.text()), "héllonihao\n");
        let marked =
            cx.update(|window, cx| view.update(cx, |v, cx| v.marked_text_range(window, cx)));
        assert_eq!(marked, Some(5..10), "组字区间跟随整段拼音");
        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!((c.line, c.col), (0, 10), "光标在拼音末尾");

        // 提交：显式区间 → 中文；标记清除，光标在提交文本后。
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.replace_text_in_range(Some(5..10), "你好", window, cx);
            });
        });
        assert_eq!(
            view.read_with(cx, |v, _| v.text()),
            "héllo你好\n",
            "提交文本应替换拼音"
        );
        let marked =
            cx.update(|window, cx| view.update(cx, |v, cx| v.marked_text_range(window, cx)));
        assert_eq!(marked, None, "提交后无组字标记");
        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!((c.line, c.col), (0, 7), "光标在提交文本之后");
    }

    /// 跨行 UTF-16：`中` 占 1 个 UTF-16 单元，偏移 2 应落在换行后的 `文` 前。
    #[gpui::test]
    fn live_ime_utf16_multiline_commit(cx: &mut gpui::TestAppContext) {
        let (view, cx) = setup(cx, "中\n文");
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.replace_text_in_range(Some(2..2), "好", window, cx);
            });
        });
        assert_eq!(view.read_with(cx, |v, _| v.text()), "中\n好文");
        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!(
            (c.line, c.col),
            (1, 1),
            "跨行 UTF-16 定位：换行后第 1 个字符"
        );
    }

    /// 未聚焦 / 只读：IME 写路径静默丢弃（不落文本、不动选区）。
    #[gpui::test]
    fn live_ime_unfocused_and_read_only_drop(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        const DOC: &str = "abc\n";
        // 不聚焦：连处理器注册都不该认领。
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(
            !view.read_with(cx, |v, _| v.input_registered),
            "未聚焦不得认领输入处理器注册权"
        );
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.replace_text_in_range(None, "x", window, cx);
            });
        });
        assert_eq!(view.read_with(cx, |v, _| v.text()), DOC, "未聚焦不得写入");

        // 聚焦 + 只读：处理器注册但写路径丢弃。
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(
            view.read_with(cx, |v, _| v.input_registered),
            "聚焦后光标行应认领注册权"
        );
        view.update(cx, |v, cx| v.set_read_only(true, cx));
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.replace_text_in_range(None, "x", window, cx);
            });
        });
        assert_eq!(view.read_with(cx, |v, _| v.text()), DOC, "只读不得写入");
    }

    /// 跨格选区 + IME 写路径（等价 `simulate_input("z")` 的平台回退）：
    /// 合并首尾格、typed 写进合并点，与 spec #6 同款结果。
    #[gpui::test]
    fn live_ime_cross_cell_merge_via_handler(cx: &mut gpui::TestAppContext) {
        const DOC: &str = "| aa | bb |\n|---|---|\n| cc | dd |\n| ee | ff |\n\ntail\n";
        let (view, cx) = setup(cx, DOC);
        // 拖出跨格选区：(2, cell0 内容首 + 1) → (3, cell1 内容首)。
        let (a_col, b_col) = view.read_with(cx, |v, _| {
            let l2 = v.buffer.line(2).unwrap().to_string();
            let l3 = v.buffer.line(3).unwrap().to_string();
            (
                cell_content_cols(&l2, 0).unwrap().0 + 1,
                cell_content_cols(&l3, 1).unwrap().0,
            )
        });
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, a_col, false));
            v.after_move(cx);
            v.selecting = true;
            v.on_table_cell_drag(3, b_col, cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.replace_text_in_range(None, "z", window, cx);
            });
        });
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 2, 0)),
            "czff",
            "覆盖输入：首格 ← 前缀 + typed + 尾格后缀"
        );
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 2, 1)),
            "",
            "同排后格应清空"
        );
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 3, 0)),
            "",
            "尾格前的格应清空"
        );
        assert_eq!(
            view.read_with(cx, |v, _| cell_text(v, 3, 1)),
            "",
            "尾格应清空"
        );
    }

    /// 代码块里 Tab / Shift+Tab：普通 Tab 缩进一次（不得经 handler 再插一遍
    /// 制表符）；Shift+Tab 无操作但**必须**停传播（否则平台回退把 "\t" 当
    /// 可打印文本插入）。同时覆盖 Enter 不双插换行。
    #[gpui::test]
    fn live_ime_code_block_tab_and_enter_no_double_write(cx: &mut gpui::TestAppContext) {
        let (view, cx) = setup(cx, "```\ncode\n```\n");
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(1, 0, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        cx.simulate_keystrokes("tab");
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.line(1).unwrap().to_string()),
            "    code",
            "代码块 Tab 只缩进一次（on_key 消费，handler 不得再插）"
        );

        // Shift+Tab：代码行无操作（on_tab 的 outdent 对非列表不缩进）。
        cx.simulate_keystrokes("shift-tab");
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.line(1).unwrap().to_string()),
            "    code",
            "代码块 Shift+Tab 无操作，且不得插入字面制表符"
        );

        // Enter 换行一次（on_key 的 enter 分支消费，handler 不得再插 \n）。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(1, 8, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        let lines_before = view.read_with(cx, |v, _| v.buffer.line_count());
        cx.simulate_keystrokes("enter");
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.line_count()),
            lines_before + 1,
            "Enter 只换一行（不得双插）"
        );
    }

    /// 空提交 = 取消组字：删掉标记文本、标记清除、光标塌缩回起点。
    #[gpui::test]
    fn live_ime_empty_commit_cancels_marked_text(cx: &mut gpui::TestAppContext) {
        let (view, cx) = setup(cx, "héllo\n");
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 5, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.replace_and_mark_text_in_range(None, "n", Some(1..1), window, cx);
            });
        });
        assert_eq!(view.read_with(cx, |v, _| v.text()), "héllon\n");

        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.replace_and_mark_text_in_range(Some(5..6), "", None, window, cx);
            });
        });
        assert_eq!(
            view.read_with(cx, |v, _| v.text()),
            "héllo\n",
            "取消组字应删掉标记文本"
        );
        let marked =
            cx.update(|window, cx| view.update(cx, |v, cx| v.marked_text_range(window, cx)));
        assert_eq!(marked, None, "取消后无组字标记");
        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!((c.line, c.col), (0, 5), "光标塌缩回组字起点");
    }

    /// ASCII 输入走同一条写路径且只写一次；单字符自动配对仍生效。
    #[gpui::test]
    fn live_ime_ascii_typing_single_write_with_autopair(cx: &mut gpui::TestAppContext) {
        let (view, cx) = setup(cx, "ab\n");
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 2, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        cx.simulate_input("x");
        assert_eq!(
            view.read_with(cx, |v, _| v.text()),
            "abx\n",
            "ASCII 应经 handler 单次写入（on_key 不再直写）"
        );
        cx.simulate_input("(");
        assert_eq!(
            view.read_with(cx, |v, _| v.text()),
            "abx()\n",
            "handler 路径的单字符自动配对仍生效"
        );
        let c = view.read_with(cx, |v, _| v.buffer.cursor());
        assert_eq!((c.line, c.col), (0, 4), "光标应在配对括号内");
    }

    /// 表格内组字不触发自动重排（组字区间按字节记账），提交后恢复重排。
    #[gpui::test]
    fn live_ime_table_composition_defers_prettify(cx: &mut gpui::TestAppContext) {
        const DOC: &str = "| a | b |\n|---|---|\n| 1 | 2 |\n";
        let (view, cx) = setup(cx, DOC);
        let cs = view.read_with(cx, |v, _| {
            let l = v.buffer.line(2).unwrap().to_string();
            cell_content_cols(&l, 0).unwrap().0
        });
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, cs, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.replace_and_mark_text_in_range(None, "n", Some(1..1), window, cx);
            });
        });
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.line(0).unwrap().to_string()),
            "| a | b |",
            "组字期间不得重排表格（区间会错位）"
        );

        let marked = cx
            .update(|window, cx| view.update(cx, |v, cx| v.marked_text_range(window, cx)))
            .expect("应有组字区间");
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.replace_text_in_range(Some(marked), "你", window, cx);
            });
        });
        let line0 = view.read_with(cx, |v, _| v.buffer.line(0).unwrap().to_string());
        assert_eq!(line0, "| a | b |", "提交后仍是 Winc 原始表格（无自动重排）");
        let line2 = view.read_with(cx, |v, _| v.buffer.line(2).unwrap().to_string());
        assert!(line2.contains('你'), "提交文本应在格内：{line2:?}");
    }

    /// IME 锚点：普通行 `bounds_for_range` 有行高；格内点映射回该格内容。
    #[gpui::test]
    fn live_ime_bounds_and_point_mapping(cx: &mut gpui::TestAppContext) {
        const DOC: &str = "hello\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";
        let (view, cx) = setup(cx, DOC);
        let fallback = gpui::Bounds::new(gpui::point(px(0.), px(0.)), gpui::size(px(10.), px(10.)));
        let b = cx
            .update(|window, cx| {
                view.update(cx, |v, cx| v.bounds_for_range(0..0, fallback, window, cx))
            })
            .expect("普通行应有 bounds");
        assert!(b.size.height > px(0.), "bounds 应有行高：{b:?}");

        // 表格第 2 格内的一点 → 应映射到该格内容的 UTF-16 区间内。
        let nb = cx.debug_bounds("live-table-cell-2-1").expect("第 2 格探针");
        let idx = cx
            .update(|window, cx| {
                view.update(cx, |v, cx| {
                    v.character_index_for_point(nb.center(), window, cx)
                })
            })
            .expect("格内点应可映射");
        let expect = view.read_with(cx, |v, _| {
            let doc = v.text();
            let l = v.buffer.line(4).unwrap().to_string();
            let (cs, ce) = cell_content_cols(&l, 1).unwrap();
            let sb = LiveMarkdownView::offset_of_pos(v.buffer.lines(), Pos::new(4, cs));
            let eb = LiveMarkdownView::offset_of_pos(v.buffer.lines(), Pos::new(4, ce));
            (
                LiveMarkdownView::byte_to_utf16(&doc, sb),
                LiveMarkdownView::byte_to_utf16(&doc, eb),
            )
        });
        assert!(
            (expect.0..=expect.1).contains(&idx),
            "格内点应映射到该格内容：idx={idx}，期望 {expect:?}"
        );
    }
}

#[cfg(test)]
mod live_table_regression_tests {
    use super::*;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    fn setup<'a>(
        cx: &'a mut gpui::TestAppContext,
        doc: &str,
    ) -> (
        gpui::Entity<LiveMarkdownView>,
        &'a mut gpui::VisualTestContext,
    ) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(doc, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        (view, cx)
    }

    /// 回归（评审发现）：表格**外** Cmd+A 必须选中整篇文档 —— 修复前
    /// `select_table_cell_contents` 没有表格守卫，`table_cell_content_at`
    /// 对普通行也返回整行范围，于是 Cmd+A 只选当前行并吞掉按键。
    #[gpui::test]
    fn live_cmd_a_outside_table_selects_document(cx: &mut gpui::TestAppContext) {
        const DOC: &str = "第一段\n\n第二段\n";
        let (view, cx) = setup(cx, DOC);
        // 光标放在第一段中间（非表格行）。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 2, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        cx.simulate_keystrokes("cmd-a");
        cx.run_until_parked();
        let sel = view.read_with(cx, |v, _| v.selected_source_text());
        assert_eq!(
            sel.as_deref(),
            Some(DOC),
            "表格外 Cmd+A 应选中整篇文档（不得只选当前行）"
        );
    }

    /// 表格外 Cmd+E 不选整行，而是切换光标词的**行内代码**（表格内仍选格）。
    #[gpui::test]
    fn live_cmd_e_outside_table_toggles_inline_code(cx: &mut gpui::TestAppContext) {
        const DOC: &str = "第一段\n\n第二段\n";
        let (view, cx) = setup(cx, DOC);
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 2, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-e");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.text()),
            "`第一段`\n\n第二段\n",
            "表格外 Cmd+E 应切换当前词的行内代码"
        );
        // 再按一次撤销代码标记。
        cx.simulate_keystrokes("cmd-e");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.text()),
            "第一段\n\n第二段\n",
            "再次 Cmd+E 应移除行内代码标记"
        );
    }

    /// 回归（评审发现）：紧邻表格前、只是恰好含 `|` 的段落行不得被表格
    /// 结构操作改写 —— 修复前块范围按「行内含 `|`」扩张，删列会把该段
    /// 落当成表格行切割。
    #[gpui::test]
    fn live_table_op_does_not_rewrite_pipe_paragraph(cx: &mut gpui::TestAppContext) {
        const DOC: &str = "用 `a | b` 表示或运算\n| a | b |\n|---|---|\n| 1 | 2 |\n";
        let (view, cx) = setup(cx, DOC);
        // 光标进表格数据行 → 删除本列。
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(3, 4, false));
            v.after_move(cx);
        });
        view.update(cx, |v, cx| v.run_table_tool("delete-column", cx));
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.line(0).unwrap().to_string()),
            "用 `a | b` 表示或运算",
            "段落行必须原样保留（不得被当成表格行改写）"
        );
        assert_eq!(
            view.read_with(cx, |v, _| {
                let l = v.buffer.line(1).unwrap().to_string();
                split_table_row(&l)
            }),
            vec!["b"],
            "表头应只删掉被删列（宽度由自动重排补齐）"
        );
    }

    /// 回归（评审发现）：文件末尾无换行时「删除本行」不得静默无操作。
    #[gpui::test]
    fn live_table_delete_row_at_eof_without_newline(cx: &mut gpui::TestAppContext) {
        const DOC: &str = "| a | b |\n|---|---|\n| 1 | 2 |";
        let (view, cx) = setup(cx, DOC);
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 4, false));
            v.after_move(cx);
        });
        view.update(cx, |v, cx| v.run_table_tool("delete-row", cx));
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.line_count()),
            2,
            "末行（文件无尾换行）应被真正删除"
        );
        let kept = view.read_with(cx, |v, _| v.text());
        assert!(kept.contains("a"), "表头应保留：{kept:?}");
        assert!(!kept.contains('1'), "被删行不得残留：{kept:?}");
    }
}

#[cfg(test)]
mod setext_parity_tests {
    use super::*;
    use crate::editor::markdown_live::reveal::Reveal;
    use crate::editor::markdown_live::reveal::plan_document;

    /// Live setext classification must match pulldown-cmark (the read-only
    /// preview's parser) on the constructs where setext, rules, and tables
    /// interact — the precedence was chosen from pulldown's behavior.
    #[test]
    fn setext_matches_pulldown() {
        use pulldown_cmark::{Event, Options, Parser, Tag};
        for (doc, expect_h) in [
            ("Title\n===\n", vec![(0, 1)]),
            ("Sub\n---\n", vec![(0, 1)]),
            ("a\nb\n===\n", vec![(0, 2)]),
            // Single-column delimiter after a word: setext wins (h2).
            ("a\n---\n", vec![(0, 1)]),
            // Multi-column delimiter row: a table, not a heading.
            ("a | b\n--- | ---\n", vec![]),
            // Blank line between: no setext.
            ("a\n\n---\n", vec![]),
        ] {
            let mut opts = Options::empty();
            opts.insert(Options::ENABLE_TABLES);
            let mut pulldown_ranges: Vec<(usize, usize)> = Vec::new();
            let mut starts = vec![0usize];
            let mut off = 0usize;
            for l in doc.split('\n') {
                off += l.len() + 1;
                starts.push(off);
            }
            let line_of = |b: usize| starts.iter().rposition(|&s| s <= b).unwrap_or(0);
            let mut open: Option<usize> = None;
            for (ev, range) in Parser::new_ext(doc, opts).into_offset_iter() {
                match ev {
                    Event::Start(Tag::Heading { .. }) => open = Some(range.start),
                    Event::End(pulldown_cmark::TagEnd::Heading(_)) => {
                        if let Some(s) = open.take() {
                            pulldown_ranges
                                .push((line_of(s), line_of(range.end.saturating_sub(1))));
                        }
                    }
                    _ => {}
                }
            }
            let lines: Vec<Line> = crate::editor::markdown_live::model::lines_from_text(doc);
            let rows = plan_document(
                &lines,
                Reveal {
                    cursor: Pos::new(0, 0),
                    selection: None,
                    focused: false,
                    read_only: false,
                    ..Default::default()
                },
            );
            let mut live_ranges: Vec<(usize, usize)> = Vec::new();
            let mut open: Option<usize> = None;
            for row in &rows {
                let is_heading = matches!(row.block, Block::Heading { .. })
                    && !matches!(row.plan.kind, RowKind::Setext);
                let is_underline = matches!(row.block, Block::SetextUnderline { .. });
                if is_heading && open.is_none() {
                    open = Some(row.line);
                }
                if is_underline && let Some(s) = open.take() {
                    live_ranges.push((s, row.line));
                }
                if !is_heading && !is_underline && open.is_some() {
                    live_ranges.push((open.unwrap(), open.unwrap()));
                    open = None;
                }
            }
            if let Some(s) = open.take() {
                live_ranges.push((s, s));
            }
            assert_eq!(
                live_ranges, expect_h,
                "{doc:?}: live setext heading ranges {:?} != expected",
                live_ranges
            );
            assert_eq!(
                pulldown_ranges, expect_h,
                "{doc:?}: pulldown heading ranges {:?} != expected (live drift guard)",
                pulldown_ranges
            );
        }
    }
}

#[cfg(test)]
mod e2e_smoke_tests {
    use super::*;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    /// Combined document exercising every fixed feature at once: setext
    /// headings, paragraph runs, a code card (edited in place), ordered
    /// numbering, blank rows, and scroll-to-caret.
    #[gpui::test]
    fn combined_document_smoke(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let doc = "Title\n===\n\nintro one\nintro two\n\n```rust\nfn main() {}\n```\n\n1. first\n2. second\n\nfinal\n";
        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(gpui::size(px(700.), px(240.)), |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(doc, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        vc.refresh().unwrap();
        vc.run_until_parked();

        // Everything renders: code card, table-free, setext gap row.
        assert!(
            vc.debug_bounds("live-code-inner")
                .is_some_and(|b| b.size.height > px(20.)),
            "code card renders"
        );
        // Focus + edit inside the code: card stays.
        vc.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        view.update(&mut vc, |v, cx| {
            v.edit(cx, |m| m.move_to(7, 11, false)); // inside fn main() {}
        });
        vc.refresh().unwrap();
        vc.run_until_parked();
        assert!(
            vc.debug_bounds("live-code-inner").is_some(),
            "card stays while editing code"
        );
        // Jump to the end: scrolls into view.
        view.update(&mut vc, |v, cx| {
            v.edit(cx, |m| m.doc_end(false));
        });
        vc.refresh().unwrap();
        vc.run_until_parked();
        assert!(
            view.read_with(&vc, |v, _| v.scroll_offset_y()) < -10.0,
            "doc end scrolls into view"
        );
        // Click the blank above "final" via the fallback: lands a line.
        let blank = vc.debug_bounds("live-blank-row").expect("blank");
        vc.simulate_mouse_down(
            gpui::point(blank.left() + px(50.), blank.top() + px(13.)),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vc.run_until_parked();
        let line = view.read_with(&vc, |v, _| v.buffer.cursor().line);
        assert!(
            line >= 10,
            "blank click lands near the end, got line {line}"
        );
    }
}

#[cfg(test)]
mod perf_diagnostics {
    use super::*;
    use crate::editor::markdown_live::reveal::classify_document;
    use std::time::Instant;

    /// 诊断（非断言）：按文档规模拆解「每次击键」各阶段耗时，用于定位
    /// 大文档下打字变慢的残余 O(文档) 环节。
    ///
    /// 需要显式运行：`cargo test --lib typing_phase_breakdown -- --ignored --nocapture`
    ///
    /// 判读（release 口径，20k 行）：
    /// - `plan` / `classify` 是**全量**口径，只用于对照；
    /// - `incr_classify` 是击键实际走的增量分类，应与文档规模基本无关；
    /// - `geometry` 是几何全量重建（仅在块结构变化时发生）。
    #[test]
    #[ignore = "diagnostic: run with --ignored --nocapture"]
    fn typing_phase_breakdown() {
        for lines in [1_000usize, 5_000, 20_000] {
            let mut doc = String::new();
            let mut i = 0;
            while i < lines {
                doc.push_str(&format!("# H{i}\n\npara {i} **b** `c`\n\n"));
                i += 3;
            }
            let mut buf = LiveBuffer::new(&doc);
            let classified = classify_document(buf.lines());
            let refs = refdefs_for_lines(buf.lines(), &classified.blocks);
            let reveal = Reveal {
                cursor: Pos::new(0, 0),
                selection: None,
                focused: true,
                read_only: false,
                show_source: false,
            };

            let t = Instant::now();
            for _ in 0..10 {
                let _ = buf.text();
            }
            let join_ms = t.elapsed().as_secs_f64() * 100.0;

            let t = Instant::now();
            let _ = classify_document(buf.lines());
            let classify_ms = t.elapsed().as_secs_f64() * 1000.0;

            let t = Instant::now();
            let _ = crate::editor::markdown_live::reveal::plan_rows_with_refs(
                buf.lines(),
                &classified,
                &refs,
                reveal,
            );
            let plan_ms = t.elapsed().as_secs_f64() * 1000.0;

            let t = Instant::now();
            buf.edit(|m| m.insert("x"));
            let edit_ms = t.elapsed().as_secs_f64() * 1000.0;

            let planned: Vec<Rc<PlannedRow>> =
                crate::editor::markdown_live::reveal::plan_rows_with_refs(
                    buf.lines(),
                    &classified,
                    &refs,
                    reveal,
                )
                .into_iter()
                .map(Rc::new)
                .collect();
            let t = Instant::now();
            let _ = PlanGeometry::build_owned(&planned, buf.lines());
            let geo_ms = t.elapsed().as_secs_f64() * 1000.0;

            // The path a keystroke actually takes: incremental classification
            // from the model's tracked dirty range.
            let t = Instant::now();
            let (_, repro) = crate::editor::markdown_live::reveal::classify_incremental(
                buf.lines(),
                Some(&classified),
                buf.dirty_range().unwrap_or(0..0),
            );
            let incr_classify_ms = t.elapsed().as_secs_f64() * 1000.0;

            println!(
                "lines={lines:6} join={join_ms:7.3}ms full_classify={classify_ms:7.3}ms \
                 full_plan={plan_ms:8.3}ms edit={edit_ms:6.3}ms \
                 geometry={geo_ms:7.3}ms incr_classify={incr_classify_ms:6.3}ms \
                 (reproc={repro})"
            );
        }
    }
}

#[cfg(test)]
mod status_bar_tests {
    use super::*;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    /// 增量字数必须与整篇重算**逐字相等**，并在一次击键后保持增量口径。
    ///
    /// 旧实现每帧遍历整篇文档数非空白字符（20k 行 ≈ 25 万字符，实测 1.4 ms
    /// 每帧）；现在按行记账、只重算脏行。这里既验证正确性（增量 == 全量），
    /// 也用分配口径证明一次击键不再付全文档的代价。
    #[gpui::test]
    fn status_bar_counts_match_full_recount(cx: &mut gpui::TestAppContext) {
        use crate::utils::alloc_probe::AllocObserver;

        fn doc(lines: usize) -> String {
            let mut out = String::new();
            for i in 0..lines {
                out.push_str(&format!("plain line {i} with 中文 filler text\n"));
                if i % 7 == 0 {
                    out.push('\n');
                }
            }
            out
        }
        fn naive(text: &str) -> usize {
            text.chars().filter(|c| !c.is_whitespace()).count()
        }

        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });

        for lines in [200usize, 20_000] {
            let text = doc(lines);
            let (host, cx2) = cx
                .add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(&text, cx))));
            let view = host.read_with(cx2, |h, _| h.0.clone());
            view.update(cx2, |v, _| {
                let (chars, count_lines, sel) = v.status_bar_counts();
                assert_eq!(chars, naive(&text), "initial recount diverged");
                assert_eq!(count_lines, v.buffer.lines().len());
                assert_eq!(sel, None);
            });

            // 一串编辑：插入 / 退格 / 换行，每一步都要与全量重算一致。
            for step in 0..24 {
                view.update(cx2, |v, cx| match step % 4 {
                    0 => v.insert_text_for_bench("x", cx),
                    1 => v.insert_text_for_bench("多行", cx),
                    2 => v.backspace_for_bench(cx),
                    _ => v.insert_text_for_bench("\n", cx),
                });
                view.update(cx2, |v, _| {
                    let (chars, count_lines, _) = v.status_bar_counts();
                    assert_eq!(
                        chars,
                        naive(&v.buffer.text()),
                        "incremental recount diverged at step {step}"
                    );
                    assert_eq!(count_lines, v.buffer.lines().len());
                });
            }

            // 一次击键后的重新计数必须是零分配增量路径：只读脏行、原地改
            // `line_chars`。这里钉的是「不要为了计数而构造中间字符串/Vec」。
            view.update(cx2, |v, cx| v.insert_text_for_bench("x", cx));
            let (_, incr) = AllocObserver::scope(|| {
                view.update(cx2, |v, _| {
                    let _ = v.status_bar_counts();
                });
            });
            assert!(
                incr.bytes < 1024,
                "recounting after a keystroke allocated {} bytes ({} allocations) \
                 on a {lines}-line document",
                incr.bytes,
                incr.allocations
            );
        }
    }
}

#[cfg(test)]
mod incremental_plan_tests {
    use super::*;
    use crate::editor::markdown_live::reveal::plan_rows_with_refs;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            gpui::div()
        }
    }

    /// A document exercising every construct whose block kind depends on
    /// neighbouring lines (the reason the dirty range must be widened):
    /// setext underlines, GFM tables with and without outer pipes, fences,
    /// `$$` math runs, frontmatter, callouts, quotes and ordered lists.
    ///
    /// It is deliberately **longer than `CLASSIFY_CHECKPOINT`** (padded with
    /// prose runs) so the incremental classifier's checkpoint-resume path is
    /// actually entered. The original fixture was ~30 lines, i.e. below the
    /// checkpoint granularity, which meant every edit took the full-pass path
    /// and the resume logic was never exercised by this differential test.
    fn tricky_doc() -> String {
        let mut d = String::new();
        d.push_str("---\ntitle: x\n---\n\n");
        // Prose runs long enough to straddle checkpoint boundaries.
        for i in 0..60 {
            d.push_str(&format!("prose line {i} of a paragraph run\n"));
            if i % 4 == 3 {
                d.push('\n');
            }
        }
        d.push_str("Setext title\n===\n\n");
        d.push_str("multi line\nsetext run\n---\n\n");
        d.push_str("```rust\nfn a() {}\n```\n\n");
        d.push_str("| h1 | h2 |\n|---|---|\n| a | b |\n\n");
        d.push_str("no pipes a | b\n--- | ---\n1 | 2\n\n");
        d.push_str("$$\nx = 1\n$$\n\n");
        d.push_str("> [!NOTE]\n> card body\n> more\n\n");
        d.push_str("> plain quote\n\n");
        d.push_str("1. one\n2. two\n\n");
        d.push_str("tail paragraph\n");
        d
    }

    /// Build the expected plan from scratch for the view's current state.
    ///
    /// The classification and refdefs are recomputed with a genuine full pass
    /// ([`classify_document`]) rather than reused from `v.planned_classified`.
    /// That reuse made this oracle blind by construction: it compared the
    /// incremental plan against a plan built from the *same* incrementally
    /// derived classification, so any error in the classification itself
    /// cancelled out and the differential test stayed green.
    fn full_plan(v: &LiveMarkdownView, focused: bool) -> Vec<PlannedRow> {
        let last = v.buffer.lines().len().saturating_sub(1);
        let (cursor, selection) = if v.show_source {
            (
                v.buffer.cursor(),
                Some((Pos::new(0, 0), Pos::new(last, usize::MAX))),
            )
        } else {
            (v.buffer.cursor(), v.buffer.selection())
        };
        let reveal = Reveal {
            cursor,
            selection,
            focused,
            read_only: v.read_only,
            show_source: v.show_source,
        };
        let lines = v.buffer.lines();
        let fresh = crate::editor::markdown_live::reveal::classify_document(lines);
        let refs = crate::editor::markdown_live::reveal::refdefs_for_lines(lines, &fresh.blocks);
        let mut expected = plan_rows_with_refs(lines, &fresh, &refs, reveal);
        for row in &mut expected {
            strip_callout_prefix(row, v.buffer.line(row.line).unwrap_or(""));
        }
        expected
    }

    /// Compare the view's incrementally-maintained plan against a from-scratch
    /// plan for the same text and reveal state, and the cached geometry
    /// against a from-scratch build.
    fn assert_matches_full(v: &mut LiveMarkdownView, round: usize, what: &str) {
        let incremental = v.planned_rows(false);
        let expected = full_plan(v, false);
        // The view's own classification is maintained incrementally, so it must
        // be compared against the full pass explicitly — otherwise a stale
        // classification would show up only as a mysterious plan difference
        // (or not at all, if the oracle reuses it).
        let truth = crate::editor::markdown_live::reveal::classify_document(v.buffer.lines());
        assert_eq!(
            v.planned_classified.blocks, truth.blocks,
            "classification diverged from a full pass after round {round} edit {what:?}"
        );
        assert_eq!(
            v.planned_classified.lang_before, truth.lang_before,
            "classification lang_before diverged after round {round} edit {what:?}"
        );
        // Geometry is cached separately and gated on "did the inputs change";
        // a wrong gate would render stale grouping/ordered numbers/mermaid
        // blocks while the plan itself looked right.
        let expected_geo = PlanGeometry::build_owned(
            &expected.iter().cloned().map(Rc::new).collect::<Vec<_>>(),
            v.buffer.lines(),
        );
        assert_eq!(
            v.planned_geometry.ginfo, expected_geo.ginfo,
            "geometry ginfo diverged after round {round} edit {what:?}"
        );
        assert_eq!(
            v.planned_geometry.group_of_row, expected_geo.group_of_row,
            "geometry group_of_row diverged after round {round} edit {what:?}"
        );
        assert_eq!(
            v.planned_geometry.display_numbers, expected_geo.display_numbers,
            "geometry display_numbers diverged after round {round} edit {what:?}"
        );
        assert_eq!(
            v.planned_geometry.has_table, expected_geo.has_table,
            "geometry has_table diverged after round {round} edit {what:?}"
        );
        let got_mermaid: Vec<(usize, &str)> = v
            .planned_geometry
            .mermaid_blocks
            .iter()
            .map(|b| (b.block_id, b.source.as_ref()))
            .collect();
        let want_mermaid: Vec<(usize, &str)> = expected_geo
            .mermaid_blocks
            .iter()
            .map(|b| (b.block_id, b.source.as_ref()))
            .collect();
        assert_eq!(
            got_mermaid, want_mermaid,
            "geometry mermaid blocks diverged after round {round} edit {what:?}"
        );
        assert_eq!(
            incremental.len(),
            expected.len(),
            "row count diverged after round {round} edit {what:?}"
        );
        for (i, (got, want)) in incremental.iter().zip(expected.iter()).enumerate() {
            assert_eq!(
                got.line, want.line,
                "row {i} line index diverged after round {round} edit {what:?}"
            );
            assert_eq!(
                got.block,
                want.block,
                "row {i} block diverged after round {round} edit {what:?}\n\
                 text: {:?}",
                v.buffer.line(got.line).unwrap_or("")
            );
            assert_eq!(
                got.plan,
                want.plan,
                "row {i} plan diverged after round {round} edit {what:?}\n\
                 text: {:?}",
                v.buffer.line(got.line).unwrap_or("")
            );
            assert_eq!(
                got.callout, want.callout,
                "row {i} callout diverged after round {round} edit {what:?}"
            );
        }
    }

    /// Editing a fence's *info string* changes every code line's
    /// `RowKind::Code { lang }` (which drives tree-sitter highlighting) even
    /// though those lines' `Block` stays `CodeLine`. The dirty range must
    /// therefore cover the whole fence, not just the edited fence line.
    #[gpui::test]
    fn fence_language_edit_replans_its_code_rows(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let doc = "para\n\n```\nfn a() {}\nfn b() {}\n```\n\ntail\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(doc, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        // Warm the plan.
        view.update(cx, |v, _| {
            v.planned_rows(false);
        });
        // Type the language into the opening fence (line 2).
        view.update(cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 3, false));
        });
        view.update(cx, |v, cx| {
            v.insert_text_for_bench("rust", cx);
        });
        view.update(cx, |v, _| {
            assert_matches_full(v, 0, "fence lang");
            // The code rows must carry the new language.
            let row = v
                .planned
                .iter()
                .find(|r| matches!(r.plan.kind, RowKind::Code { .. }))
                .expect("code row present");
            match &row.plan.kind {
                RowKind::Code { lang } => assert_eq!(
                    lang.as_deref(),
                    Some("rust"),
                    "code row kept a stale language"
                ),
                other => panic!("unexpected kind {other:?}"),
            }
        });
    }

    /// The incremental planner must produce *exactly* the same rows as a full
    /// re-plan, for an arbitrary edit stream.
    ///
    /// This is the correctness contract of the whole optimization: the frame
    /// path now reuses untouched rows, and any divergence (a stale block kind,
    /// a missed callout transition, a stale reveal flag) would show up here.
    /// The comparison is on the full `PlannedRow` (block, plan, callout), not
    /// just the rendered text.
    #[gpui::test]
    fn incremental_matches_full_plan(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (host, cx) = cx.add_window_view(|_, cx| {
            Host(cx.new(|cx| LiveMarkdownView::with_text(&tricky_doc(), cx)))
        });
        let view = host.read_with(cx, |h, _| h.0.clone());

        let edits: &[&str] = &[
            "x",
            "# ",
            "\n",
            "===\n",
            "| a | b |\n",
            "|---|---|\n",
            "```\n",
            "\n",
            "```\n",
            "rust", // fence info string: changes code rows' RowKind
            "```\n",
            "$$\n",
            "y = 2\n",
            "$$\n",
            "[!TIP]\n",
            "> [!WARNING]\n", // callout kind change inside a quote run
            "1. item\n",
            "    indented\n",
        ];

        for round in 0..3 {
            for text in edits {
                view.update(cx, |v, cx| {
                    let n = v.buffer.line_count();
                    // Sweep the target across a full checkpoint period so the
                    // resume path is entered at every offset, including the
                    // exact multiples of `CLASSIFY_CHECKPOINT` that used to
                    // freeze the line above the edit.
                    let target = (round * 7 + n / 3) % n.max(1);
                    v.edit(cx, |m| m.move_to(target, 0, false));
                    v.insert_text_for_bench(text, cx);
                    assert_matches_full(v, round, text);
                    // Pure cursor moves (reveal-only changes).
                    let n = v.buffer.line_count();
                    v.edit(cx, |m| m.move_to(n / 2, 0, false));
                    assert_matches_full(v, round, "<cursor>");
                });
            }
        }
    }

    /// Drive the view through **every line of a full checkpoint period**,
    /// including the exact multiples of `CLASSIFY_CHECKPOINT`.
    ///
    /// The general stream above samples a single target per round, so the
    /// boundary offsets were only hit by luck. This test walks the whole
    /// period with a fresh view per offset and asserts the rendered plan still
    /// matches a genuine full pass — the case that silently froze the line
    /// above the edit before the resume point was pulled back one checkpoint.
    ///
    /// Two details make this actually exercise the resume path:
    /// * each edit is a **pure in-line replacement** (select the line's
    ///   content, type over it). Inserting a `\n` dirties the range to
    ///   end-of-document and disables tail reuse entirely, which would hide
    ///   the bug;
    /// * the document is a single unbroken prose run, so the line *above*
    ///   every checkpoint multiple is a paragraph. A blank line there would
    ///   end the setext run and make the bug unreachable.
    #[gpui::test]
    fn checkpoint_boundary_edits_match_full_plan(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let period = crate::editor::markdown_live::reveal::CLASSIFY_CHECKPOINT;
        // One unbroken paragraph run (no blank lines) several periods long.
        let mut text = String::new();
        for i in 0..(period * 4) {
            text.push_str(&format!("prose line {i}\n"));
        }
        text.push_str("tail\n");
        for off in 0..period {
            let (host, cx) = cx
                .add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(&text, cx))));
            let view = host.read_with(cx, |h, _| h.0.clone());
            // Warm the cached plan/classification: a real screen has always
            // rendered before the user types, and `classify_incremental` only
            // takes the resume path when a previous classification exists.
            view.update(cx, |v, _| {
                let _ = v.planned_rows(false);
            });
            view.update(cx, |v, cx| {
                let n = v.buffer.line_count();
                // Land the edit on `off` modulo the checkpoint period. Start
                // past line 0 so the line above is an ordinary prose line.
                let target = period + off;
                if target >= n {
                    return;
                }
                let len = v
                    .buffer
                    .line(target)
                    .map(|l| l.chars().count())
                    .unwrap_or(0);
                v.edit(cx, |m| {
                    m.move_to(target, 0, false);
                    m.move_to(target, len, true);
                });
                v.insert_text_for_bench("===", cx);
                assert_matches_full(v, off, "checkpoint-boundary setext edit");
            });
        }
    }

    /// The model's dirty accumulator must stay bounded to the *current* edit.
    ///
    /// `mark_dirty` merges ranges monotonically and nothing else clears them,
    /// so before this was fixed two distant edits pinned the per-keystroke
    /// window at the span between them — eventually the whole document — which
    /// silently turned the incremental planner back into a full scan while
    /// every functional test still passed.
    #[gpui::test]
    fn dirty_accumulator_stays_bounded_across_distant_edits(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let mut doc = String::new();
        for i in 0..4000 {
            doc.push_str(&format!("paragraph line {i} with some text\n\n"));
        }
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(&doc, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        view.update(cx, |v, cx| {
            let _ = v.planned_rows(false);

            let mut spans = Vec::new();
            for &line in &[2usize, 7000, 6] {
                let n = v.buffer.line_count();
                let target = line.min(n - 2);
                v.edit(cx, |m| m.move_to(target, 3, false));
                v.insert_text_for_bench("A", cx);
                let _ = v.planned_rows(false);
                if let Some(r) = v.buffer.dirty_range() {
                    spans.push((target, r.end - r.start));
                }
            }
            // A settled plan consumes its marks; anything still pending must at
            // least be scoped to the edit that produced it, never to the union
            // of every edit so far.
            for (line, span) in &spans {
                assert!(
                    *span < 200,
                    "dirty range after the edit at line {line} spans {span} lines; \
                     the accumulator is not being consumed (spans so far: {spans:?})"
                );
            }
        });
    }
}

#[cfg(test)]
mod hscroll_and_wide_tests {
    use super::*;
    use crate::editor::markdown_live::scrollbar::{TRACK_INSET, scroll_for_drag, thumb_metrics};
    use gpui::{point, size};

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    fn setup(
        cx: &mut gpui::TestAppContext,
        window: gpui::Size<Pixels>,
        doc: &str,
    ) -> (gpui::Entity<LiveMarkdownView>, gpui::VisualTestContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(window, |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(doc, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        vc.refresh().unwrap();
        vc.run_until_parked();
        (view, vc)
    }

    /// thumb 几何：内容不溢出 → 无条；溢出 → 条长按比例、位置随偏移走。
    #[test]
    fn thumb_metrics_scale_and_follow_offset() {
        // 视口 1000、内容 1000：不溢出。
        assert!(thumb_metrics(px(1000.), px(1000.), px(0.)).is_none());
        // 内容 2000（可滚 1000）：条长 = 轨道一半。
        let (start, len) = thumb_metrics(px(1000.), px(2000.), px(0.)).expect("溢出应有条");
        assert_eq!(start, TRACK_INSET);
        assert!(
            (f32::from(len) - (1000.0 - f32::from(TRACK_INSET) * 2.0) / 2.0).abs() < 1.0,
            "条长应约为轨道一半，实际 {len:?}"
        );
        // 滚到底：条贴轨道右端。
        let (start_bottom, _) =
            thumb_metrics(px(1000.), px(2000.), px(-1000.)).expect("溢出应有条");
        assert!(
            f32::from(start_bottom) > f32::from(start),
            "滚到底后条应右移（{start:?} → {start_bottom:?}）"
        );
        // 极长内容：条不小于 MIN_THUMB（抓得住）。
        let (_, tiny) = thumb_metrics(px(1000.), px(100_000.), px(0.)).expect("溢出应有条");
        assert!(f32::from(tiny) >= 28.0 - 0.01, "条长有下限，实际 {tiny:?}");
    }

    /// 窄视口：轨道比 MIN_THUMB 还短时条长压到轨道，不得 panic。
    ///
    /// `Pixels::clamp` 是 `Ord::clamp`（断言 `min <= max`），纵向条在矮分屏里
    /// 会走到这条路径。
    #[test]
    fn thumb_metrics_survives_track_shorter_than_min_thumb() {
        for viewport in [px(6.), px(20.), px(31.), px(34.)] {
            let (_, len) = thumb_metrics(viewport, px(2000.), px(0.))
                .unwrap_or_else(|| panic!("视口 {viewport:?} 溢出时应有条"));
            let track = viewport - TRACK_INSET * 2.0;
            let min_thumb = px(28.).min(track);
            assert!(
                len >= min_thumb - px(0.01) && len <= track,
                "条长应落在 [min(MIN_THUMB, 轨道), 轨道]，视口 {viewport:?} 实际 {len:?}"
            );
        }
    }

    /// 拖动换算：thumb 位移按 `max_scroll / travel` 放大，并夹在 `[0, max]`。
    #[test]
    fn drag_maps_thumb_travel_to_scroll_range() {
        // 视口 1000、内容 2000、条长 500 → max_scroll 1000。
        // travel = 1000 - 2*TRACK_INSET - 500，拖一半行程正好滚到中点。
        let travel = 1000.0 - f32::from(TRACK_INSET) * 2.0 - 500.0;
        let half = scroll_for_drag(px(0.), px(travel / 2.0), px(1000.), px(2000.), px(500.));
        assert!(
            (f32::from(half) - 500.0).abs() < 2.0,
            "拖到轨道中点应滚到一半，实际 {half:?}"
        );
        // 超程夹紧。
        assert_eq!(
            scroll_for_drag(px(0.), px(9999.), px(1000.), px(2000.), px(500.)),
            px(1000.)
        );
        assert_eq!(
            scroll_for_drag(px(100.), px(-9999.), px(1000.), px(2000.), px(500.)),
            px(0.)
        );
        // 不可滚：不动。
        assert_eq!(
            scroll_for_drag(px(0.), px(50.), px(1000.), px(1000.), px(500.)),
            px(0.)
        );
    }

    /// 窄窗口里的宽表：横向滚动容器存在、可滚（`max_offset.x > 0`），
    /// 且滚动条条带画出来了。
    #[gpui::test]
    fn wide_table_in_narrow_pane_scrolls_horizontally(cx: &mut gpui::TestAppContext) {
        // 12 列 × 每列 96px ≈ 1168px 下界，窗口只有 700px。
        let mut doc = String::from("intro\n\n|");
        for c in 0..12 {
            doc.push_str(&format!(" 列{c} 标题 |"));
        }
        doc.push_str("\n|");
        for _ in 0..12 {
            doc.push_str("---|");
        }
        doc.push('\n');
        for r in 0..3 {
            doc.push('|');
            for c in 0..12 {
                doc.push_str(&format!(" r{r}c{c} |"));
            }
            doc.push('\n');
        }
        let (view, mut vc) = setup(cx, size(px(700.), px(600.)), &doc);
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let outer = vc.debug_bounds("live-table-outer").expect("表格应渲染");
        assert!(
            f32::from(outer.size.width) > 600.0,
            "表格卡片应占据可用宽，实际 {outer:?}"
        );
        // 横向可滚：容器的 max_offset.x > 0（内容比视口宽）。
        let max_x = view.read_with(&vc, |v, _| {
            v.h_scroll
                .handle_for(2) // 表格首行 = 2（intro + 空行）
                .map(|h| f32::from(h.max_offset().x))
                .unwrap_or(0.0)
        });
        assert!(
            max_x > 1.0,
            "12 列宽表在 700px 窗口里应横向可滚，实际 max_offset.x = {max_x}"
        );
        // 滚动条条带（独立占位）应存在。
        assert!(
            vc.debug_bounds("live-hscroll-bar").is_some(),
            "横向滚动条应画出来"
        );
    }

    /// Winc table bleed: a table wider than the 780px reading column expands
    /// into the side margins (centered) before any horizontal scrolling is
    /// needed; no per-table "wide" toggle exists.
    #[gpui::test]
    fn wide_toggle_breaks_table_out_of_narrow_column(cx: &mut gpui::TestAppContext) {
        let mut doc = String::from("|");
        for _ in 0..6 {
            doc.push_str(&format!(" {} |", "x".repeat(25)));
        }
        doc.push_str("\n|");
        for _ in 0..6 {
            doc.push_str(" --- |");
        }
        doc.push_str("\n|");
        for c in 0..6 {
            doc.push_str(&format!(" v{c} |"));
        }
        doc.push_str("\n\ntail\n");
        let (_view, mut vc) = setup(cx, size(px(1400.), px(600.)), &doc);
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let table = vc.debug_bounds("live-table-outer").expect("表格应渲染");
        assert!(
            f32::from(table.size.width) > 780.0,
            "宽表应占用两侧留白、明显宽于 780 窄栏，实际 {table:?}"
        );
        assert!(
            f32::from(table.size.width) <= 1336.0,
            "表格最多占满可用宽度（1400 − 64），实际 {table:?}"
        );
        let center = f32::from(table.origin.x) + f32::from(table.size.width) / 2.0;
        assert!(
            (center - 700.0).abs() < 2.0,
            "占用两侧留白时应以阅读栏为中心，实际中心 {center}"
        );
        assert!(
            vc.debug_bounds("live-table-toolbar-wide").is_none(),
            "不得再有按块全宽按钮"
        );
    }

    /// 回归：短内容不应在列内换行（中文两字 / 英文单词都保持单行），
    /// 列宽按自然宽度撑开而不是被压成很窄。
    #[gpui::test]
    fn short_table_cells_do_not_wrap(cx: &mut gpui::TestAppContext) {
        let doc = "| 姓名 | 年龄 | 城市 |\n| --- | --- | --- |\n| Alice | 30 | 北京 |\n| Bob | 25 | 上海 |\n";
        let (view, mut vc) = setup(cx, size(px(900.), px(600.)), doc);
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let outer = vc.debug_bounds("live-table-outer").expect("table");
        assert!(
            f32::from(outer.size.width) >= 140.0,
            "自然宽度表格不应被压窄: {outer:?}"
        );
        view.read_with(&vc, |v, _| {
            let mut keys: Vec<_> = v.cell_hits.keys().copied().collect();
            keys.sort_unstable();
            for key in keys {
                let hit = &v.cell_hits[&key];
                assert!(
                    !hit.layout.wrapped_text().contains('\n'),
                    "表格单元格 {:?} 不应换行: {:?} / bounds={:?}",
                    key,
                    hit.layout.wrapped_text(),
                    hit.text_bounds
                );
            }
        });
    }

    /// 状态条「全宽」按钮：整个文档脱离 780px 窄栏（含正文段落），
    /// 再点一次回到标宽。走真实点击链路（不是直接调状态）。
    #[gpui::test]
    fn clicking_width_chip_toggles_doc_wide(cx: &mut gpui::TestAppContext) {
        let doc = "第一段正文，用来量宽度。\n\n第二段正文，同样要脱离窄栏。\n";
        let (view, mut vc) = setup(cx, size(px(1400.), px(600.)), doc);
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        // 标宽：正文落在 780px 窄栏里（px_8 两侧 → 716）。
        let narrow = vc.debug_bounds("live-para").expect("段落应渲染");
        assert!(
            f32::from(narrow.size.width) <= 720.0,
            "默认标宽应落在 780px 阅读窄栏里，实际 {narrow:?}"
        );
        // 按钮文案恒定「全宽」（不随状态变），顺序为 全宽 < 源码 < 大纲。
        let chip = vc
            .debug_bounds("live-width-toggle")
            .expect("「全宽」按钮应渲染");
        let src = vc.debug_bounds("live-source-toggle").expect("源码芯片");
        let outline = vc.debug_bounds("live-outline-toggle").expect("大纲芯片");
        assert!(
            chip.left() < src.left() && src.left() < outline.left(),
            "三个芯片应依次为 全宽 / 源码 / 大纲：{chip:?} {src:?} {outline:?}"
        );
        // 点一下 → 全宽。
        vc.simulate_click(chip.center(), gpui::Modifiers::none());
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert!(
            view.read_with(&vc, |v, _| v.wide_doc),
            "点击「全宽」按钮应置位文档级全宽"
        );
        let wide = vc.debug_bounds("live-para").expect("段落应仍在");
        assert!(
            f32::from(wide.size.width) > 1000.0,
            "全宽后正文应占满 1400px 窗口（含边距），实际 {wide:?}"
        );
        assert!(
            f32::from(wide.size.width) > f32::from(narrow.size.width) + 200.0,
            "全宽应显著宽于窄栏：{narrow:?} → {wide:?}"
        );
        // 状态条本身也铺满（两端贴内容区）。
        let status = vc.debug_bounds("live-status").expect("状态条");
        assert!(
            f32::from(status.size.width) > 1000.0,
            "全宽时状态条应铺满，实际 {status:?}"
        );
        // 再点一次 → 标宽。
        let chip = vc.debug_bounds("live-width-toggle").expect("按钮仍在");
        vc.simulate_click(chip.center(), gpui::Modifiers::none());
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert!(
            !view.read_with(&vc, |v, _| v.wide_doc),
            "再点一次应回到标宽"
        );
        let back = vc.debug_bounds("live-para").expect("段落应仍在");
        assert!(
            f32::from(back.size.width) <= 720.0,
            "取消全宽应回到窄栏，实际 {back:?}"
        );
    }

    /// Cursor in a table always shows the compact Winc toolbar (and never a
    /// per-block wide button), in both normal and full-width document modes.
    #[gpui::test]
    fn doc_wide_hides_per_block_wide_button(cx: &mut gpui::TestAppContext) {
        let doc = "| a | b |\n|---|---|\n| 1 | 2 |\n\ntail\n";
        let (view, mut vc) = setup(cx, size(px(1200.), px(600.)), doc);
        view.update(&mut vc, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 2, false));
            v.after_move(cx);
        });
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert!(
            vc.debug_bounds("live-table-toolbar").is_some(),
            "光标在表内应显示 Winc 工具栏"
        );
        assert!(
            vc.debug_bounds("live-table-toolbar-wide").is_none(),
            "Winc 工具栏没有全宽按钮"
        );
        view.update(&mut vc, |v, cx| v.toggle_wide_doc(cx));
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert!(
            vc.debug_bounds("live-table-toolbar-wide").is_none(),
            "文档全宽时也没有按块全宽按钮"
        );
    }

    /// 换文档（`set_text`）：文档级宽度是视图偏好，保留；按块状态照旧清空。
    #[gpui::test]
    fn set_text_keeps_doc_wide_but_resets_block_state(cx: &mut gpui::TestAppContext) {
        let doc = "| a | b |\n|---|---|\n| 1 | 2 |\n\ntail\n";
        let (view, mut vc) = setup(cx, size(px(1000.), px(500.)), doc);
        view.update(&mut vc, |v, cx| {
            v.toggle_wide_doc(cx);
            v.toggle_wide_block(0, cx);
        });
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        view.update(&mut vc, |v, cx| {
            v.set_text("| x | y |\n|---|---|\n| 3 | 4 |\n\n别的文档\n", cx)
        });
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert!(
            view.read_with(&vc, |v, _| v.wide_doc),
            "文档级宽度是视图偏好，换文档后应保留"
        );
        assert!(
            !view.read_with(&vc, |v, _| v.is_wide_block(0)),
            "换文档后不得保留上一个文档的按块全宽状态"
        );
    }

    /// 文档级全宽下 mermaid 图按全宽适配（不再是阅读态 640 上限），且不溢出。
    #[gpui::test]
    fn doc_wide_mermaid_fits_width(cx: &mut gpui::TestAppContext) {
        let mut doc = String::from("```mermaid\nflowchart LR\n");
        for i in 0..14 {
            doc.push_str(&format!("    N{i}[\"节点{i}\"] --> N{}\n", i + 1));
        }
        doc.push_str("```\n");
        let (view, mut vc) = setup(cx, size(px(1200.), px(700.)), &doc);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut ready = false;
        while std::time::Instant::now() < deadline {
            vc.executor()
                .advance_clock(std::time::Duration::from_millis(300));
            vc.refresh().unwrap();
            vc.run_until_parked();
            ready = vc.debug_bounds("live-mm-graph").is_some();
            if ready {
                break;
            }
        }
        assert!(ready, "mermaid 图应在若干帧内渲染完成");
        let narrow = vc.debug_bounds("live-code-inner").expect("图卡片内层");
        view.update(&mut vc, |v, cx| v.toggle_wide_doc(cx));
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let wide = vc.debug_bounds("live-code-inner").expect("图卡片内层");
        assert!(
            f32::from(wide.size.width) > f32::from(narrow.size.width) + 50.0,
            "文档全宽后图的视口应明显变宽：{narrow:?} → {wide:?}"
        );
        let max_x = view.read_with(&vc, |v, _| {
            v.h_scroll
                .handle_for(0)
                .map(|h| f32::from(h.max_offset().x))
                .unwrap_or(0.0)
        });
        assert!(
            max_x <= 0.5,
            "全宽适配不应溢出到需要横向滚动（max_x={max_x}）"
        );
    }

    /// 编辑器自身的纵向滚动条：长文档下出现，且贴内容区右侧。
    #[gpui::test]
    fn editor_has_vertical_scrollbar_on_long_doc(cx: &mut gpui::TestAppContext) {
        let mut doc = String::new();
        for i in 0..200 {
            doc.push_str(&format!("paragraph line {i}\n\n"));
        }
        let (view, mut vc) = setup(cx, size(px(900.), px(400.)), &doc);
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let bar = vc
            .debug_bounds("live-vscroll-bar")
            .expect("长文档应有纵向滚动条");
        let content = vc
            .debug_bounds("live-markdown-content")
            .expect("内容区应有实体");
        // 条贴在内容区右侧。
        assert!(
            f32::from(bar.right()) >= f32::from(content.right()) - 2.0,
            "滚动条应贴内容区右缘：bar={bar:?} content={content:?}"
        );
        assert!(bar.size.height > px(50.), "滚动条应占满内容区高度");
        // 文档确实可滚（否则上面的断言没有意义）。
        let max_y = view.read_with(&vc, |v, _| f32::from(v.scroll.max_offset().y));
        assert!(max_y > 100.0, "长文档应可纵向滚动，实际 {max_y}");
    }

    /// 换文档（`set_text`）必须丢弃按行号记账的 UI 状态。
    ///
    /// 新文本在同一行号上可能是另一个块：留着旧的全宽/缩放/滚动位置会把它们
    /// 错误地套到无关的块上，而收帧裁剪挡不住（行号仍命中某个锚点）。
    #[gpui::test]
    fn set_text_resets_per_block_ui_state(cx: &mut gpui::TestAppContext) {
        // 表格（行 0）+ mermaid（行 4）：两类状态各有一个真实锚点。
        let doc = "| a | b |\n|---|---|\n| 1 | 2 |\n\n```mermaid\nflowchart LR\n    A --> B\n```\n";
        let (view, mut vc) = setup(cx, size(px(1000.), px(500.)), doc);
        view.update(&mut vc, |v, cx| {
            v.toggle_wide_block(0, cx);
            v.mermaid.set_zoom(4, 2.0);
        });
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert!(
            view.read_with(&vc, |v, _| v.is_wide_block(0)
                && v.mermaid_zoom(4).is_some()),
            "setup：全宽与缩放状态应已置位"
        );

        // 换文档：同样的行号上仍是表格 + mermaid，但都是**另一个**文档的块。
        view.update(&mut vc, |v, cx| {
            v.set_text(
                "| x | y |\n|---|---|\n| 3 | 4 |\n\n```mermaid\nflowchart LR\n    C --> D\n```\n",
                cx,
            )
        });
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert!(
            !view.read_with(&vc, |v, _| v.is_wide_block(0)),
            "换文档后不得保留上一个文档的全宽状态"
        );
        assert_eq!(
            view.read_with(&vc, |v, _| v.mermaid_zoom(4)),
            None,
            "换文档后不得保留上一个文档的缩放倍率"
        );
    }

    /// 滚出虚拟化窗口的块：横向滚动位置必须留住（滚回来不能跳回最左）。
    ///
    /// 句柄被 `end_frame` 淘汰就等于把偏移归零 —— 这跟「删块后不留垃圾」
    /// 是两件事，判据必须是「文档里还有没有这个块」。
    #[gpui::test]
    fn hscroll_survives_virtualization_window_exit(cx: &mut gpui::TestAppContext) {
        // 宽表 + 大量填充行：窗口足够矮时表格会被虚拟化排除在窗口外。
        let mut doc = String::from("|");
        for c in 0..12 {
            doc.push_str(&format!(" 列{c} 标题 |"));
        }
        doc.push_str("\n|");
        for _ in 0..12 {
            doc.push_str("---|");
        }
        doc.push('\n');
        for r in 0..3 {
            doc.push('|');
            for c in 0..12 {
                doc.push_str(&format!(" r{r}c{c} |"));
            }
            doc.push('\n');
        }
        for i in 0..300 {
            doc.push_str(&format!("填充段落 {i}\n\n"));
        }
        let (view, mut vc) = setup(cx, size(px(700.), px(400.)), &doc);
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let groups = view.read_with(&vc, |v, _| v.planned_geometry.group_count());
        assert!(
            groups > 200,
            "setup：文档分组数应超过虚拟化阈值（{groups}）"
        );
        let max_x = view.read_with(&vc, |v, _| {
            v.h_scroll
                .handle_for(0)
                .map(|h| f32::from(h.max_offset().x))
                .unwrap_or(0.0)
        });
        assert!(max_x > 1.0, "setup：宽表应可横向滚动（max_x={max_x}）");
        // 直接改偏移（模拟用户横向滚动后离开）。
        view.update(&mut vc, |v, cx| {
            if let Some(h) = v.h_scroll.handle(0) {
                let mut off = h.offset();
                off.x = px(-80.);
                h.set_offset(off);
            }
            cx.notify();
        });
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let scrolled = view.read_with(&vc, |v, _| {
            v.h_scroll
                .handle_for(0)
                .map(|h| f32::from(h.offset().x))
                .unwrap_or(0.0)
        });
        assert!(scrolled < -1.0, "setup：横向偏移应已生效（{scrolled}）");

        // 滚到文档底部：表格滚出虚拟化窗口。
        view.update(&mut vc, |v, cx| {
            v.scroll_by_y(-100_000.0, cx);
        });
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let offscreen = vc.debug_bounds("live-table-scroll").is_none();
        assert!(offscreen, "setup：表格应已滚出虚拟化窗口");
        let kept = view.read_with(&vc, |v, _| {
            v.h_scroll.handle_for(0).map(|h| f32::from(h.offset().x))
        });
        assert_eq!(
            kept.map(|x| (x - scrolled).abs() < 1.0),
            Some(true),
            "滚出窗口后横向滚动位置必须保留（{scrolled} → {kept:?}）"
        );
    }

    /// 窗口失活：进行中的滚动条拖拽必须收尾。
    ///
    /// 拖拽状态由窗口级 MouseUp 清除，而失活后窗口收不到该事件；不清的话
    /// `on_fallback_drag` 之后每次都让行，静默禁用该路径下的选区扩展。
    #[gpui::test]
    fn window_deactivation_ends_scroll_drag(cx: &mut gpui::TestAppContext) {
        let doc = "| a | b |\n|---|---|\n| 1 | 2 |\n\ntail\n";
        let (view, mut vc) = setup(cx, size(px(1000.), px(500.)), doc);
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        // 直接置位拖拽状态（等价于按下 thumb 后的状态）。
        view.update(&mut vc, |v, cx| {
            let (state, _) = v.h_scroll.slot(0, cx);
            state.update(cx, |s, _| s.set_drag_for_test(px(0.), px(0.)));
        });
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert!(
            view.read_with(&vc, |v, cx| v.h_scroll.any_dragging(cx)),
            "setup：拖拽状态应已置位"
        );
        // `deactivate_window` 只对「当前活跃窗口」生效，测试窗口默认不活跃：
        // 先激活，再失活，走完整的平台回调链路。
        vc.update(|window, _| window.activate_window());
        vc.run_until_parked();
        vc.deactivate_window();
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert!(
            !view.read_with(&vc, |v, cx| v.h_scroll.any_dragging(cx)),
            "窗口失活后不得残留拖拽状态"
        );
    }

    /// 全宽状态裁剪：块被删掉后，残留的行号不得把别的块意外撑开。
    #[gpui::test]
    fn wide_state_pruned_when_block_disappears(cx: &mut gpui::TestAppContext) {
        let doc = "| a | b |\n|---|---|\n| 1 | 2 |\n\ntail\n";
        let (view, mut vc) = setup(cx, size(px(1000.), px(500.)), doc);
        view.update(&mut vc, |v, cx| v.toggle_wide_block(0, cx));
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert!(
            view.read_with(&vc, |v, _| v.is_wide_block(0)),
            "全宽状态应在"
        );
        // 把表格整块删掉（首行 + 后三行）：状态必须被裁剪，不留悬空行号。
        view.update(&mut vc, |v, cx| {
            v.edit(cx, |m| {
                m.move_to(0, 0, false);
                m.select_all();
                m.insert("plain text\n");
            });
            v.after_edit(cx);
        });
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert!(
            !view.read_with(&vc, |v, _| v.is_wide_block(0)),
            "表格删除后全宽状态应被裁剪"
        );
    }

    /// 横向滚轮（触控板双指左右滑）能滚宽表，且**纵向**滚轮不被表格截胡
    /// （`restrict_scroll_to_axis` 的意义所在）。
    #[gpui::test]
    fn table_scroll_container_is_x_only(cx: &mut gpui::TestAppContext) {
        // 12 列 ≈ 1168px 下界，窗口 700px → 可横向滚动；正文够长 → 可纵向滚动。
        let mut doc = String::from("|");
        for c in 0..12 {
            doc.push_str(&format!(" 列{c} 标题 |"));
        }
        doc.push_str("\n|");
        for _ in 0..12 {
            doc.push_str("---|");
        }
        doc.push('\n');
        for r in 0..3 {
            doc.push('|');
            for c in 0..12 {
                doc.push_str(&format!(" r{r}c{c} |"));
            }
            doc.push('\n');
        }
        for i in 0..80 {
            doc.push_str(&format!("尾巴行 {i}\n"));
        }
        let (view, mut vc) = setup(cx, size(px(700.), px(500.)), &doc);
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let grid = vc.debug_bounds("live-table-scroll").expect("表格滚动容器");
        let (max_x, h_before, v_before) = view.read_with(&vc, |v, _| {
            (
                v.h_scroll
                    .handle_for(0)
                    .map(|h| f32::from(h.max_offset().x))
                    .unwrap_or(0.0),
                v.h_scroll
                    .handle_for(0)
                    .map(|h| f32::from(h.offset().x))
                    .unwrap_or(0.0),
                v.scroll_offset_y(),
            )
        });
        assert!(max_x > 1.0, "setup：宽表应可横向滚动（max_x={max_x}）");
        assert!(
            v_before.abs() < 1.0,
            "setup：文档应从顶部开始（offset.y={v_before}）"
        );

        // 纵向滚轮落在表格网格上：必须滚的是文档，不是表格的 x 轴
        // （`restrict_scroll_to_axis` 的全部意义）。指针必须落在**窗口内**：
        // 表格高度是内容高度（远超视口），`grid.center()` 会落到窗口外、命中失败。
        vc.simulate_event(gpui::ScrollWheelEvent {
            source: gpui::ScrollSource::Pointer,
            position: point(grid.center().x, grid.top() + px(20.)),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-60.))),
            modifiers: gpui::Modifiers::none(),
            touch_phase: gpui::TouchPhase::Moved,
        });
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let (h_after, v_after) = view.read_with(&vc, |v, _| {
            (
                v.h_scroll
                    .handle_for(0)
                    .map(|h| f32::from(h.offset().x))
                    .unwrap_or(0.0),
                v.scroll_offset_y(),
            )
        });
        assert!(
            v_after < v_before - 1.0,
            "纵向滚轮应滚文档（offset.y {v_before} → {v_after}）"
        );
        assert!(
            (h_after - h_before).abs() < 1.0,
            "纵向滚轮不得改动表格横向偏移（offset.x {h_before} → {h_after}）"
        );
    }

    /// 触控板横向滑动不得把文档纵向滚走。
    ///
    /// 回归：文档滚动容器（`live-markdown-content`）只开了 `overflow_y_scroll`
    /// 而没有 `restrict_scroll_to_axis()`。gpui 的滚动监听在「只开一个轴且
    /// 未限制轴」时会把另一个轴的增量喂给本轴（`div.rs::paint_scroll_listener`），
    /// 于是触控板横扫的 x 分量被当成纵向增量——用户看到「左右滑动，内容却
    /// 上下滚」。真实横扫不可能完全笔直，所以这个 bug 几乎必现。
    #[gpui::test]
    fn horizontal_trackpad_swipe_does_not_scroll_document(cx: &mut gpui::TestAppContext) {
        // 足够长的文档（可纵滚）+ 长代码行（触发内层横滚容器）。
        let mut doc = String::from("```\n");
        doc.push_str(&"let x = 1; ".repeat(60));
        doc.push_str("\n```\n\n");
        for i in 0..80 {
            doc.push_str(&format!("正文行 {i}\n\n"));
        }
        let (view, mut vc) = setup(cx, size(px(700.), px(500.)), &doc);
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let content = vc
            .debug_bounds("live-markdown-content")
            .expect("文档滚动容器");
        let v_before = view.read_with(&vc, |v, _| v.scroll_offset_y());
        assert!(
            v_before.abs() < 1.0,
            "setup：文档应从顶部开始（offset.y={v_before}）"
        );

        // 模拟触控板横扫：x 主导，但带一点 y（真实手势不可能完全笔直）。
        let at = point(content.center().x, content.top() + px(40.));
        vc.simulate_event(gpui::ScrollWheelEvent {
            source: gpui::ScrollSource::Pointer,
            position: at,
            delta: gpui::ScrollDelta::Pixels(point(px(-30.), px(-3.))),
            modifiers: gpui::Modifiers::none(),
            touch_phase: gpui::TouchPhase::Started,
        });
        vc.simulate_event(gpui::ScrollWheelEvent {
            source: gpui::ScrollSource::Pointer,
            position: at,
            delta: gpui::ScrollDelta::Pixels(point(px(-60.), px(-4.))),
            modifiers: gpui::Modifiers::none(),
            touch_phase: gpui::TouchPhase::Moved,
        });
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let v_after = view.read_with(&vc, |v, _| v.scroll_offset_y());
        assert!(
            (v_after - v_before).abs() < 1.0,
            "横向滑动不得纵向滚动文档（offset.y {v_before} → {v_after}）"
        );
    }

    /// 纯纵向滑动仍然正常滚动（轴锁定不能把正常滚动也锁死）。
    #[gpui::test]
    fn vertical_scroll_still_works_after_axis_lock(cx: &mut gpui::TestAppContext) {
        let mut doc = String::new();
        for i in 0..120 {
            doc.push_str(&format!("正文行 {i}\n\n"));
        }
        let (view, mut vc) = setup(cx, size(px(700.), px(500.)), &doc);
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let content = vc
            .debug_bounds("live-markdown-content")
            .expect("文档滚动容器");
        let v_before = view.read_with(&vc, |v, _| v.scroll_offset_y());

        let at = point(content.center().x, content.top() + px(40.));
        vc.simulate_event(gpui::ScrollWheelEvent {
            source: gpui::ScrollSource::Pointer,
            position: at,
            delta: gpui::ScrollDelta::Pixels(point(px(1.), px(-60.))),
            modifiers: gpui::Modifiers::none(),
            touch_phase: gpui::TouchPhase::Started,
        });
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let v_after = view.read_with(&vc, |v, _| v.scroll_offset_y());
        assert!(
            v_after < v_before - 1.0,
            "纵向滑动必须仍能滚文档（offset.y {v_before} → {v_after}）"
        );
    }

    /// 12 列 ≈ 1168px 下界：700px 窗口里必定横向溢出。
    fn wide_table_doc() -> String {
        let mut doc = String::from("|");
        for c in 0..12 {
            doc.push_str(&format!(" 列{c} 标题 |"));
        }
        doc.push_str("\n|");
        for _ in 0..12 {
            doc.push_str("---|");
        }
        doc.push('\n');
        for r in 0..3 {
            doc.push('|');
            for c in 0..12 {
                doc.push_str(&format!(" r{r}c{c} |"));
            }
            doc.push('\n');
        }
        doc
    }

    /// 鼠标悬停滚动条触发区（不按键）不能 panic。
    ///
    /// 回归背景：悬停监听在**事件派发阶段**（绘制之外）执行，那里
    /// `window.current_view()` 的实体栈已清空，`unwrap()` panic 后
    /// 穿过 macOS 的 FFI 回调无法 unwind，直接 abort 整个进程。
    ///
    /// 与拖拽测试的区别：按下拖动时，注册在悬停监听之后的 move 监听会
    /// `stop_propagation`，悬停监听只收到 capture 阶段就返回；必须用
    /// 不按键的普通移动才能走到出事的冒泡分支。
    #[gpui::test]
    fn hovering_scrollbar_does_not_abort(cx: &mut gpui::TestAppContext) {
        let doc = wide_table_doc();
        let (_view, mut vc) = setup(cx, size(px(700.), px(600.)), &doc);
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let bar = vc.debug_bounds("live-hscroll-bar").expect("滚动条应画出来");

        // 移入触发区：hovered false→true，触发重绘。
        vc.simulate_mouse_move(bar.center(), None, gpui::Modifiers::none());
        vc.run_until_parked();
        // 移出：hovered true→false，同样走一次重绘。
        vc.simulate_mouse_move(
            point(bar.center().x, bar.top() - px(40.)),
            None,
            gpui::Modifiers::none(),
        );
        vc.run_until_parked();
    }

    /// 拖动横向滚动条 thumb：内容真的跟着滚，松手后停住。
    ///
    /// 这是「过宽内容能左右滚动查看」的核心交互 —— 只断言容器可滚是不够的，
    /// 必须验证按下/拖动/松开整条链路真的改到了滚动偏移。
    #[gpui::test]
    fn dragging_hscroll_thumb_moves_table_content(cx: &mut gpui::TestAppContext) {
        let doc = wide_table_doc();
        let (view, mut vc) = setup(cx, size(px(700.), px(600.)), &doc);
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let table_start = 0usize;
        let max_x = view.read_with(&vc, |v, _| {
            v.h_scroll
                .handle_for(table_start)
                .map(|h| f32::from(h.max_offset().x))
                .unwrap_or(0.0)
        });
        assert!(max_x > 1.0, "setup：宽表应可横向滚动（max_x={max_x}）");

        // 条带（含 thumb）的窗口坐标。
        let bar = vc.debug_bounds("live-hscroll-bar").expect("滚动条应画出来");
        let before = view.read_with(&vc, |v, _| {
            v.h_scroll
                .handle_for(table_start)
                .map(|h| f32::from(h.offset().x))
                .unwrap_or(0.0)
        });
        // 从条带左侧按下并向右拖 → 内容右移（offset.x 变小 / 更负）。
        let start = point(bar.left() + px(10.), bar.center().y);
        let end = point(bar.left() + px(120.), bar.center().y);
        vc.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::none());
        vc.simulate_mouse_move(end, Some(gpui::MouseButton::Left), gpui::Modifiers::none());
        vc.simulate_mouse_move(
            point(end.x + px(60.), end.y),
            Some(gpui::MouseButton::Left),
            gpui::Modifiers::none(),
        );
        vc.run_until_parked();
        let during = view.read_with(&vc, |v, _| {
            v.h_scroll
                .handle_for(table_start)
                .map(|h| f32::from(h.offset().x))
                .unwrap_or(0.0)
        });
        assert!(
            during < before - 1.0,
            "向右拖 thumb 应让内容右移（offset.x {before} → {during}）"
        );
        vc.simulate_mouse_up(end, gpui::MouseButton::Left, gpui::Modifiers::none());
        vc.run_until_parked();
        let after = view.read_with(&vc, |v, _| {
            v.h_scroll
                .handle_for(table_start)
                .map(|h| f32::from(h.offset().x))
                .unwrap_or(0.0)
        });
        assert!(
            (after - during).abs() < 1.0,
            "松开后不应继续滚动（{during} → {after}）"
        );
        // 拖拽结束后不能还挂着「拖动中」状态（否则点击/选择会被永久让行）。
        assert!(
            !view.read_with(&vc, |v, cx| v.h_scroll.any_dragging(cx)),
            "松开后拖拽状态必须清空"
        );
    }

    /// mermaid 图卡片的「全宽」：图脱离 780px 窄栏、占满编辑器宽度。
    ///
    /// 全宽**不**把图放大到自然尺寸：图按视口宽度等比适配，因此全宽后反而
    /// 不出现横向滚动（自然宽大于视口时也不溢出）。
    #[gpui::test]
    fn mermaid_wide_toggle_enlarges_graph_and_scrolls(cx: &mut gpui::TestAppContext) {
        // 宽图：flowchart 横向铺开，自然宽度明显超过 640。
        let mut doc = String::from("```mermaid\nflowchart LR\n");
        for i in 0..14 {
            doc.push_str(&format!("    N{i}[\"节点{i}\"] --> N{}\n", i + 1));
        }
        doc.push_str("```\n");
        let (view, mut vc) = setup(cx, size(px(900.), px(700.)), &doc);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut ready = false;
        while std::time::Instant::now() < deadline {
            vc.executor()
                .advance_clock(std::time::Duration::from_millis(300));
            vc.refresh().unwrap();
            vc.run_until_parked();
            ready = view.read_with(&vc, |v, _cx| {
                v.planned_geometry.mermaid_blocks.iter().any(|b| {
                    matches!(
                        v.mermaid.body(&b.source),
                        MermaidBody::Image { pending: false, .. }
                    )
                }) && v.planned_geometry.mermaid_blocks.len() == 1
            }) && vc.debug_bounds("live-mm-graph").is_some();
            if ready {
                break;
            }
        }
        assert!(ready, "mermaid 图应在若干帧内渲染完成");
        // `live-mm-graph` 是**卡片**；图的滚动视口是 `live-code-inner`，
        // 全宽与否要对比同一元素。
        let narrow = vc.debug_bounds("live-code-inner").expect("图卡片内层");
        // 阅读态：图最多 640px 宽（`MAX_DISPLAY_W`）。
        let (img_narrow, img_natural) = view.read_with(&vc, |v, _| {
            v.planned_geometry
                .mermaid_blocks
                .iter()
                .find_map(|b| match v.mermaid.body(&b.source) {
                    MermaidBody::Image { image, .. } => {
                        Some((image.display_size().0, image.natural_size().0))
                    }
                    _ => None,
                })
                .unwrap_or((0.0, 0.0))
        });
        assert!(
            img_narrow <= 640.0 + 0.5,
            "阅读态图宽应不超过 640 上限，实际 {img_narrow}"
        );
        assert!(
            img_natural > 640.0 + 50.0,
            "setup：本用例的图自然宽应明显超过 640（{img_natural}），否则断言没有意义"
        );
        // 切全宽 → 图占据整个宽度。**不放大到自然尺寸**：自然宽比全宽视口还
        // 大，若按自然尺寸展示就会溢出并可横向滚动 —— 现在应当「只占据宽度、
        // 不溢出」。
        view.update(&mut vc, |v, cx| v.toggle_wide_block(0, cx));
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let wide = vc.debug_bounds("live-code-inner").expect("图卡片内层");
        assert!(
            f32::from(wide.size.width) > f32::from(narrow.size.width) + 50.0,
            "全宽后图的视口应明显变宽：{narrow:?} → {wide:?}"
        );
        let max_x = view.read_with(&vc, |v, _| {
            v.h_scroll
                .handle_for(0)
                .map(|h| f32::from(h.max_offset().x))
                .unwrap_or(0.0)
        });
        assert!(
            max_x <= 0.5,
            "全宽只让图占据整个宽度，不应溢出到需要横向滚动（max_x={max_x}）"
        );
    }

    /// 缩放：`+` 放大、`−` 缩小、点百分比还原 100%，且长宽比不变。
    #[gpui::test]
    fn mermaid_zoom_in_out_and_reset(cx: &mut gpui::TestAppContext) {
        let doc = "```mermaid\nflowchart LR\n    A[开始] --> B[结束]\n```\n";
        let (view, mut vc) = setup(cx, size(px(900.), px(700.)), doc);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut ready = false;
        while std::time::Instant::now() < deadline {
            vc.executor()
                .advance_clock(std::time::Duration::from_millis(300));
            vc.refresh().unwrap();
            vc.run_until_parked();
            if vc.debug_bounds("live-mm-zoom-in").is_some() {
                ready = true;
                break;
            }
        }
        assert!(ready, "缩放控件应在图渲染后出现");
        // 初始：没设过缩放（按适配宽度 / 阅读尺寸展示）。
        assert_eq!(
            view.read_with(&vc, |v, _| v.mermaid_zoom(0)),
            None,
            "初始不应有显式缩放倍率"
        );
        let (nat_w, nat_h) = view.read_with(&vc, |v, _| {
            v.planned_geometry
                .mermaid_blocks
                .iter()
                .find_map(|b| match v.mermaid.body(&b.source) {
                    MermaidBody::Image { image, .. } => Some(image.natural_size()),
                    _ => None,
                })
                .unwrap_or((1.0, 1.0))
        });

        // 点两次 `+`：从**当前显示倍率**出发连续放大（不是从 100% 跳变），
        // 每次 × 1.25。当前显示倍率 = 阅读态尺寸 / 自然尺寸。
        let base = view.read_with(&vc, |v, _| v.mermaid_display_scale(0, false));
        for _ in 0..2 {
            let btn = vc.debug_bounds("live-mm-zoom-in").expect("+ 按钮");
            vc.simulate_click(btn.center(), gpui::Modifiers::none());
            for _ in 0..2 {
                vc.refresh().unwrap();
                vc.run_until_parked();
            }
        }
        let z = view
            .read_with(&vc, |v, _| v.mermaid_zoom(0))
            .expect("放大后应有倍率");
        let want = (base * 1.25 * 1.25).min(4.0);
        assert!(
            (z - want).abs() < 0.01,
            "两次放大应为当前倍率 × 1.5625（{base} → {want}），实际 {z}"
        );
        // 尺寸按倍率走，且长宽比不变。
        let (dw, dh) = zoomed_size((nat_w, nat_h), z);
        assert!(
            (dw / dh - nat_w / nat_h).abs() < 0.01,
            "缩放必须保持长宽比：({dw}, {dh}) vs ({nat_w}, {nat_h})"
        );

        // 点百分比 → 还原：清掉显式倍率，回到「适配宽度 / 阅读尺寸」。
        let pct = vc.debug_bounds("live-mm-zoom-pct").expect("百分比按钮");
        vc.simulate_click(pct.center(), gpui::Modifiers::none());
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert_eq!(
            view.read_with(&vc, |v, _| v.mermaid_zoom(0)),
            None,
            "点百分比应还原（清除显式倍率）"
        );
        // 点 `−`：从当前显示倍率缩小一档。
        let base = view.read_with(&vc, |v, _| v.mermaid_display_scale(0, false));
        let btn = vc.debug_bounds("live-mm-zoom-out").expect("− 按钮");
        vc.simulate_click(btn.center(), gpui::Modifiers::none());
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let z = view
            .read_with(&vc, |v, _| v.mermaid_zoom(0))
            .expect("缩小后应有倍率");
        let want = (base / 1.25).max(0.25);
        assert!(
            (z - want).abs() < 0.01,
            "一次缩小应为当前倍率 ÷ 1.25（{base} → {want}），实际 {z}"
        );
    }

    /// 横向滚轮（触控板双指左右滑）能滚宽表。
    ///
    /// 「纵向滚轮不被表格截胡」由 `table_scroll_container_is_x_only` 覆盖。
    #[gpui::test]
    fn horizontal_wheel_scrolls_table_without_hijacking_vertical(cx: &mut gpui::TestAppContext) {
        let mut doc = String::from("|");
        for c in 0..12 {
            doc.push_str(&format!(" 列{c} 标题 |"));
        }
        doc.push_str("\n|");
        for _ in 0..12 {
            doc.push_str("---|");
        }
        doc.push('\n');
        for r in 0..3 {
            doc.push('|');
            for c in 0..12 {
                doc.push_str(&format!(" r{r}c{c} |"));
            }
            doc.push('\n');
        }
        let (view, mut vc) = setup(cx, size(px(700.), px(600.)), &doc);
        for _ in 0..3 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        let max_x = view.read_with(&vc, |v, _| {
            v.h_scroll
                .handle_for(0)
                .map(|h| f32::from(h.max_offset().x))
                .unwrap_or(0.0)
        });
        assert!(max_x > 1.0, "setup：宽表应可横向滚动（max_x={max_x}）");

        // 指针落在表格网格上，发一个横向滚轮事件。
        let grid = vc.debug_bounds("live-table-scroll").expect("滚动容器");
        let at = grid.center();
        let before = view.read_with(&vc, |v, _| {
            v.h_scroll
                .handle_for(0)
                .map(|h| f32::from(h.offset().x))
                .unwrap_or(0.0)
        });
        vc.simulate_event(gpui::ScrollWheelEvent {
            source: gpui::ScrollSource::Pointer,
            position: at,
            delta: gpui::ScrollDelta::Pixels(point(px(-60.), px(0.))),
            modifiers: gpui::Modifiers::none(),
            touch_phase: gpui::TouchPhase::Moved,
        });
        vc.refresh().unwrap();
        vc.run_until_parked();
        let after = view.read_with(&vc, |v, _| {
            v.h_scroll
                .handle_for(0)
                .map(|h| f32::from(h.offset().x))
                .unwrap_or(0.0)
        });
        assert!(
            after < before - 1.0,
            "横向滚轮应让表格内容右移（offset.x {before} → {after}）"
        );
    }

    /// 点击 mermaid 卡片的「全宽」按钮：同样走真实点击链路。
    #[gpui::test]
    fn clicking_mermaid_wide_button_toggles_full_width(cx: &mut gpui::TestAppContext) {
        let doc = "```mermaid\nflowchart TD\n    A[开始] --> B[结束]\n```\n";
        let (view, mut vc) = setup(cx, size(px(1200.), px(700.)), doc);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut ready = false;
        while std::time::Instant::now() < deadline {
            vc.executor()
                .advance_clock(std::time::Duration::from_millis(300));
            vc.refresh().unwrap();
            vc.run_until_parked();
            if vc.debug_bounds("live-mm-tab-wide").is_some() {
                ready = true;
                break;
            }
        }
        assert!(ready, "mermaid 卡片（含「全宽」tab）应在若干帧内出现");
        let btn = vc.debug_bounds("live-mm-tab-wide").expect("全宽按钮");
        vc.simulate_click(btn.center(), gpui::Modifiers::none());
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert!(
            view.read_with(&vc, |v, _| v.is_wide_block(0)),
            "点击 mermaid「全宽」应置位状态"
        );
        let wide = vc.debug_bounds("live-mm-graph").expect("图卡片");
        assert!(
            f32::from(wide.size.width) > 900.0,
            "全宽后图卡片应占满 1200px 窗口，实际 {wide:?}"
        );
        let btn = vc.debug_bounds("live-mm-tab-wide").expect("全宽按钮");
        vc.simulate_click(btn.center(), gpui::Modifiers::none());
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
        assert!(
            !view.read_with(&vc, |v, _| v.is_wide_block(0)),
            "再点一次应取消"
        );
    }
}

#[cfg(test)]
mod links_and_footnotes_tests {
    use super::*;
    use crate::editor::markdown_live::buffer::LiveBuffer;
    use crate::editor::markdown_live::model::lines_from_text;
    use crate::editor::markdown_live::reveal::{Reveal, plan_document};

    fn footnote_numbers(doc: &str) -> HashMap<String, usize> {
        let buffer = LiveBuffer::new(doc);
        let lines = lines_from_text(doc);
        let rows: Vec<Rc<PlannedRow>> = plan_document(&lines, Reveal::default())
            .into_iter()
            .map(Rc::new)
            .collect();
        footnote_number_map(&rows, &buffer)
    }

    #[test]
    fn footnote_numbers_follow_resolved_first_references() {
        let map = footnote_numbers(
            "见 [^b] 与 [^a]，未解析 [^ghost]。\n\n\
             [^c]: 未被引用但先定义\n\
             [^a]: A\n\
             [^b]: B\n\
             [^b]: B 重复定义\n",
        );
        // Only references with a definition take numbers; first reference
        // order wins (b → 1, a → 2), unreferenced definitions follow (c → 3).
        assert_eq!(map.get("b"), Some(&1));
        assert_eq!(map.get("a"), Some(&2));
        assert_eq!(map.get("c"), Some(&3));
        assert!(!map.contains_key("ghost"));

        // Duplicate references share one number.
        let map = footnote_numbers("a[^x] b[^x] c[^y]\n[^y]: Y\n[^x]: X\n");
        assert_eq!(map.get("x"), Some(&1));
        assert_eq!(map.get("y"), Some(&2));
    }

    #[test]
    fn heading_anchor_text_strips_inline_markup() {
        let src = "**Hello** `code` [link](https://x.dev) 世界";
        let plain = plain_inline_text(src);
        assert_eq!(plain, "Hello code link 世界");
        assert_eq!(
            crate::editor::markdown_live::links::slugify(&plain),
            "hello-code-link-世界"
        );
    }

    #[test]
    fn showcase_anchor_links_resolve_to_headings() {
        let doc = include_str!("../../../docs/markdown-showcase.md");
        let lines = lines_from_text(doc);
        let rows = plan_document(&lines, Reveal::default());
        let mut slugger = crate::editor::markdown_live::links::Slugger::new();
        let slugs: Vec<String> = rows
            .iter()
            .filter_map(|row| match &row.block {
                Block::Heading { .. } => Some(slugger.slug(&row.plan.visible)),
                _ => None,
            })
            .collect();
        for want in ["1-标题层级--含悬停锚点", "10-脚注-footnote"] {
            assert!(
                slugs.iter().any(|s| s == want),
                "showcase anchor `#{want}` missing from {slugs:?}"
            );
        }
    }

    #[test]
    fn readme_header_plans_as_five_html_groups() {
        let readme = include_str!("../../../README.md");
        let text = readme.lines().take(23).collect::<Vec<_>>().join("\n");
        let lines = lines_from_text(&text);
        let rows: Vec<Rc<PlannedRow>> = plan_document(&lines, Reveal::default())
            .into_iter()
            .map(Rc::new)
            .collect();
        let geo = PlanGeometry::build_owned(&rows, &lines);
        let mut docs = Vec::new();
        for gi in 0..geo.group_count() {
            match geo.group_at(gi) {
                Some(Group::Html(idxs)) => {
                    let src = idxs
                        .iter()
                        .map(|pi| lines[rows[*pi].line].as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    docs.push(html::parse(&src));
                }
                Some(Group::One(pi)) => {
                    assert!(
                        matches!(rows[*pi].block, Block::Blank),
                        "README header line {} should be blank",
                        rows[*pi].line
                    );
                }
                _ => panic!("unexpected non-html group in README header"),
            }
        }
        assert_eq!(docs.len(), 5, "README 1-23 should be five HTML blocks");

        // 块 1：居中图标（width=88）。
        let HBlock::Paragraph { align, inlines, .. } = &docs[0].blocks[0] else {
            panic!("block 1 not paragraph");
        };
        assert_eq!(*align, Align::Center);
        let HInline::Image(icon) = &inlines[0] else {
            panic!("block 1 not image");
        };
        assert_eq!(icon.url, "assets/icon.png");
        assert_eq!(icon.alt, "DeepTerm");
        assert_eq!(icon.width, Some(HLength::Px(88)));

        // 块 2：居中 H1。
        let HBlock::Heading {
            level,
            align,
            inlines,
            ..
        } = &docs[1].blocks[0]
        else {
            panic!("block 2 not heading");
        };
        assert_eq!((*level, *align), (1, Align::Center));
        assert_eq!(html::plain_text(inlines), "DeepTerm");

        // 块 3：粗体 + <br/> + 普通行。
        let HBlock::Paragraph { align, inlines, .. } = &docs[2].blocks[0] else {
            panic!("block 3 not paragraph");
        };
        assert_eq!(*align, Align::Center);
        assert!(matches!(
            &inlines[0],
            HInline::Text { text, style, .. }
                if text == "Rust + GPUI 打造的现代终端模拟器" && style.strong
        ));
        assert_eq!(inlines[1], HInline::Break);
        assert!(matches!(
            &inlines[2],
            HInline::Text { text, .. }
                if text == "终端、SSH/SFTP、编辑器与 AI CLI Agent，一站式工作台"
        ));

        // 块 4：四个徽章（首个带外链），无显式尺寸 → 自然像素宽。
        let HBlock::Paragraph { align, inlines, .. } = &docs[3].blocks[0] else {
            panic!("block 4 not paragraph");
        };
        assert_eq!(*align, Align::Center);
        let images: Vec<&HImage> = inlines
            .iter()
            .filter_map(|i| match i {
                HInline::Image(img) => Some(img),
                _ => None,
            })
            .collect();
        assert_eq!(images.len(), 4);
        assert_eq!(
            images[0].link.as_deref(),
            Some("https://github.com/cherryicake/deepterm/actions/workflows/ci.yml")
        );
        assert_eq!(images[0].alt, "CI");
        assert_eq!(images[1].alt, "Rust 1.95+");
        assert_eq!(images[2].alt, "GPUI");
        assert_eq!(images[3].alt, "macOS | Linux | Windows");
        assert!(
            images
                .iter()
                .all(|i| i.width.is_none() && i.height.is_none())
        );

        // 块 5：100% 宽截图。
        let HBlock::Paragraph { align, inlines, .. } = &docs[4].blocks[0] else {
            panic!("block 5 not paragraph");
        };
        assert_eq!(*align, Align::Center);
        let HInline::Image(shot) = &inlines[0] else {
            panic!("block 5 not image");
        };
        assert_eq!(shot.url, "assets/screenshot.png");
        assert_eq!(shot.width, Some(HLength::Percent(10_000)));
    }

    #[test]
    fn outline_includes_html_headings() {
        let text = "<h1 align=\"center\">DeepTerm</h1>\n\n## 简介\n";
        let lines = lines_from_text(text);
        let rows: Vec<Rc<PlannedRow>> = plan_document(&lines, Reveal::default())
            .into_iter()
            .map(Rc::new)
            .collect();
        let outline = outline_entries(&rows);
        assert_eq!(
            outline,
            vec![(0, 1, "DeepTerm".to_string()), (2, 2, "简介".to_string())]
        );
    }

    #[test]
    fn front_matter_helpers_and_toc_detection() {
        assert_eq!(
            front_matter_kv("title: DeepTerm"),
            Some(("title", "DeepTerm"))
        );
        assert_eq!(
            front_matter_kv("url: https://x.dev"),
            Some(("url", "https://x.dev"))
        );
        assert_eq!(front_matter_kv("key:"), Some(("key", "")));
        assert_eq!(front_matter_kv("  - item"), None);
        assert_eq!(front_matter_kv("plain line"), None);
        assert!(is_toc_line("[TOC]"));
        assert!(is_toc_line("  [toc]  "));
        assert!(!is_toc_line("[toc] extra"));
        assert!(!is_toc_line("## [TOC]"));
    }

    #[test]
    fn front_matter_plans_as_one_group() {
        let text = "---\ntitle: DeepTerm\nauthor: Alice\n---\n\nbody\n";
        let lines = lines_from_text(text);
        let rows: Vec<Rc<PlannedRow>> = plan_document(&lines, Reveal::default())
            .into_iter()
            .map(Rc::new)
            .collect();
        let geo = PlanGeometry::build_owned(&rows, &lines);
        let mut fm = None;
        for gi in 0..geo.group_count() {
            if let Some(Group::FrontMatter(idxs)) = geo.group_at(gi) {
                fm = Some(idxs.clone());
            }
        }
        let idxs = fm.expect("front matter group");
        assert_eq!(idxs.len(), 4);
        assert!(
            idxs.iter()
                .all(|pi| matches!(rows[*pi].block, Block::FrontMatter))
        );
    }

    #[gpui::test]
    fn frontmatter_and_toc_render_without_panicking(cx: &mut gpui::TestAppContext) {
        struct Host(gpui::Entity<LiveMarkdownView>);
        impl gpui::Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                self.0.clone()
            }
        }
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let text = "---\ntitle: DeepTerm\nauthor: Alice\nversion: 0.1.3\n---\n\n# Heading One\n\n## Sub Heading\n\n[TOC]\n\nTail paragraph\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(text, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        // 光标在末尾：front matter 与 [TOC] 都处于非编辑渲染态。
        view.update(cx, |v, cx| {
            v.edit_no_scroll(cx, |m| m.move_to(12, 0, false));
        });
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        // 光标进入 [TOC] 行 → reveal 原文可编辑。
        view.update(cx, |v, cx| {
            v.edit_no_scroll(cx, |m| m.move_to(10, 0, false));
        });
        cx.refresh().unwrap();
        // 光标进入 front matter 任一行 → 整块 reveal 源码。
        view.update(cx, |v, cx| {
            v.edit_no_scroll(cx, |m| m.move_to(1, 0, false));
        });
        cx.refresh().unwrap();
        let revealed: Vec<usize> = view.update(cx, |v, _cx| {
            v.planned_rows(true)
                .iter()
                .filter(|r| r.plan.revealed)
                .map(|r| r.line)
                .collect()
        });
        assert!(revealed.contains(&0) && revealed.contains(&4));
    }

    #[gpui::test]
    fn readme_header_renders_html_without_panicking(cx: &mut gpui::TestAppContext) {
        struct Host(gpui::Entity<LiveMarkdownView>);
        impl gpui::Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                self.0.clone()
            }
        }
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let readme = include_str!("../../../README.md");
        let header = readme.lines().take(23).collect::<Vec<_>>().join("\n");
        let text = format!("{header}\n\n## tail\n");
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(&text, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        view.update(cx, |v, cx| {
            v.edit_no_scroll(cx, |m| m.move_to(24, 0, false));
        });
        cx.refresh().unwrap();
        cx.refresh().unwrap();
    }

    #[gpui::test]
    fn jumps_to_html_anchor_and_heading(cx: &mut gpui::TestAppContext) {
        struct Host(gpui::Entity<LiveMarkdownView>);
        impl gpui::Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                self.0.clone()
            }
        }
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        const DOC: &str = "<a id=\"intro\"></a>\n\n<h1 align=\"center\">Guide</h1>\n\n<h2 align=\"center\">Part</h2>\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        cx.refresh().unwrap();
        cx.run_until_parked();
        let view = host.read_with(cx, |h, _| h.0.clone());
        view.update(cx, |v, cx| {
            v.planned_rows(false);
            assert!(v.jump_to_anchor("intro", cx));
            assert_eq!(v.buffer.cursor().line, 0);
            assert!(v.jump_to_anchor("guide", cx));
            assert_eq!(v.buffer.cursor().line, 2);
            assert!(v.jump_to_anchor("part", cx));
            assert_eq!(v.buffer.cursor().line, 4);
        });
    }

    #[gpui::test]
    fn jumps_move_cursor_to_anchors_and_footnotes(cx: &mut gpui::TestAppContext) {
        struct Host(gpui::Entity<LiveMarkdownView>);
        impl gpui::Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                self.0.clone()
            }
        }
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        const DOC: &str = "# Intro\n\n## Section\n\n## Section\n\nsee [^n].\n\n[^n]: note\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        cx.refresh().unwrap();
        cx.run_until_parked();
        let view = host.read_with(cx, |h, _| h.0.clone());
        view.update(cx, |v, cx| {
            v.planned_rows(false);
            // Duplicate headings get the GFM `-1` suffix.
            assert!(v.jump_to_anchor("section", cx));
            assert_eq!(v.buffer.cursor().line, 2);
            assert!(v.jump_to_anchor("section-1", cx));
            assert_eq!(v.buffer.cursor().line, 4);
            assert!(!v.jump_to_anchor("missing", cx));
            // Footnote reference → definition and back.
            assert!(v.jump_to_footnote_def("n", cx));
            assert_eq!(v.buffer.cursor().line, 8);
            assert!(v.jump_to_footnote_ref("n", cx));
            assert_eq!(v.buffer.cursor().line, 6);
        });
    }

    #[gpui::test]
    fn footnote_summary_card_renders_and_hides_in_source_mode(cx: &mut gpui::TestAppContext) {
        struct Host(gpui::Entity<LiveMarkdownView>);
        impl gpui::Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                self.0.clone()
            }
        }
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        const DOC: &str = "# Intro\n\nSee [^a] and [^b].\n\n[^a]: first note\n[^b]: second note\n";
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(DOC, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        view.update(cx, |v, cx| {
            v.edit_no_scroll(cx, |m| m.move_to(0, 0, false));
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let card = cx
            .debug_bounds("live-footnote-summary")
            .expect("底部脚注汇总卡片必须渲染");
        assert!(card.size.height > px(0.0), "脚注卡片高度应为正：{card:?}");
        assert!(
            cx.debug_bounds("live-footnote-summary-item").is_some(),
            "脚注汇总至少列出条定义"
        );
        view.update(cx, |v, cx| v.toggle_show_source(cx));
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("live-footnote-summary").is_none(),
            "源码模式不应显示底部脚注汇总"
        );
    }
}

#[cfg(test)]
mod format_and_smart_paste_tests {
    use super::*;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    fn open<'a>(
        cx: &'a mut gpui::TestAppContext,
        doc: &str,
    ) -> (
        gpui::Entity<LiveMarkdownView>,
        &'a mut gpui::VisualTestContext,
    ) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(doc, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        (view, cx)
    }

    #[gpui::test]
    fn shortcuts_toggle_code_strike_and_highlight(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx, "hello world");
        view.update(&mut *cx, |v, cx| {
            v.edit(cx, |m| m.move_to(0, 3, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        for (keys, wrapped) in [
            ("cmd-shift-x", "~~hello~~ world"),
            ("cmd-shift-x", "hello world"),
            ("cmd-e", "`hello` world"),
            ("cmd-e", "hello world"),
            ("cmd-shift-h", "==hello== world"),
            ("cmd-shift-h", "hello world"),
        ] {
            cx.simulate_keystrokes(keys);
            cx.run_until_parked();
            assert_eq!(
                view.read_with(cx, |v, _| v.buffer.text()),
                wrapped,
                "after {keys}"
            );
        }
    }

    #[gpui::test]
    fn smart_paste_wraps_selection_url(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx, "DeepTerm\n");
        view.update(&mut *cx, |v, cx| {
            v.edit(cx, |m| {
                m.move_to(0, 0, false);
                m.move_to(0, 8, true);
            });
            v.after_move(cx);
        });
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
            "https://example.com/docs".to_string(),
        ));
        cx.simulate_keystrokes("cmd-v");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.text()),
            "[DeepTerm](https://example.com/docs)\n"
        );
    }

    #[gpui::test]
    fn smart_paste_tsv_becomes_table(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx, "ab\n");
        view.update(&mut *cx, |v, cx| {
            v.edit(cx, |m| {
                m.move_to(0, 0, false);
                m.move_to(0, 2, true);
            });
            v.after_move(cx);
        });
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
            "Name\tAge\nAlice\t30\n".to_string(),
        ));
        cx.simulate_keystrokes("cmd-v");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.buffer.text()),
            "| Name | Age |\n| --- | --- |\n| Alice | 30 |\n"
        );
    }
}

#[cfg(test)]
mod code_card_tools_tests {
    use super::*;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    fn open<'a>(
        cx: &'a mut gpui::TestAppContext,
        doc: &str,
    ) -> (
        gpui::Entity<LiveMarkdownView>,
        &'a mut gpui::VisualTestContext,
    ) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(doc, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.refresh().unwrap();
        cx.run_until_parked();
        (view, cx)
    }

    #[gpui::test]
    fn code_wrap_and_line_numbers_toggle(cx: &mut gpui::TestAppContext) {
        let long =
            "let value = some_function(alpha, beta, gamma, delta, epsilon, zeta, eta, theta); "
                .repeat(3);
        let doc = format!("```rust\n{long}\n{long}\n```\n");
        let (view, cx) = open(cx, &doc);
        let before = cx.debug_bounds("live-code-inner").expect("code card");
        view.update(&mut *cx, |v, cx| v.toggle_code_wrap(0, cx));
        cx.refresh().unwrap();
        cx.run_until_parked();
        let after = cx.debug_bounds("live-code-inner").expect("code card");
        assert!(
            after.size.height > before.size.height,
            "wrap should grow the card for long lines: {before:?} -> {after:?}"
        );
        assert_eq!(
            view.read_with(&*cx, |v, _| v.code_wrap_blocks.contains(&0)),
            true
        );

        view.update(&mut *cx, |v, cx| v.toggle_code_line_numbers(0, cx));
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(cx.debug_bounds("live-code-lines").is_some());
        assert_eq!(
            view.read_with(&*cx, |v, _| v.code_line_numbers.contains(&0)),
            true
        );
        // 再次切换关闭。
        view.update(&mut *cx, |v, cx| {
            v.toggle_code_wrap(0, cx);
            v.toggle_code_line_numbers(0, cx);
        });
        assert!(!view.read_with(&*cx, |v, _| v.code_wrap_blocks.contains(&0)
            || v.code_line_numbers.contains(&0)));
    }

    #[gpui::test]
    fn language_switch_rewrites_fence_and_undoes(cx: &mut gpui::TestAppContext) {
        let doc = "```rust\nfn main() {}\n```\n";
        let (view, cx) = open(cx, doc);
        view.update(&mut *cx, |v, cx| {
            v.set_code_block_language(0, "python", cx);
        });
        cx.run_until_parked();
        assert_eq!(
            view.read_with(&*cx, |v, _| v.buffer.text()),
            "```python\nfn main() {}\n```\n"
        );
        // 「纯文本」清空语言标记。
        view.update(&mut *cx, |v, cx| {
            v.set_code_block_language(0, "", cx);
        });
        cx.run_until_parked();
        assert_eq!(
            view.read_with(&*cx, |v, _| v.buffer.text()),
            "```\nfn main() {}\n```\n"
        );
    }

    #[gpui::test]
    fn selection_toolbar_formats_active_selection(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx, "hello world\n");
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        view.update(&mut *cx, |v, cx| {
            v.edit(cx, |m| {
                m.move_to(0, 0, false);
                m.move_to(0, 5, true);
            });
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let toolbar = cx
            .debug_bounds("live-selection-toolbar")
            .expect("single-line selection shows toolbar");
        assert!(toolbar.size.width > px(50.0));
        let bold = cx.debug_bounds("live-sel-fmt-bold").expect("bold button");
        cx.simulate_click(bold.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            view.read_with(&*cx, |v, _| v.buffer.text()),
            "**hello** world\n"
        );
        // 折叠选区后工具栏消失。
        view.update(&mut *cx, |v, cx| {
            v.edit(cx, |m| m.clear_selection());
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(cx.debug_bounds("live-selection-toolbar").is_none());
    }

    #[gpui::test]
    fn slash_menu_anchors_near_cursor_line(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx, "first line\n/\n");
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        view.update(&mut *cx, |v, cx| {
            v.edit(cx, |m| m.move_to(1, 1, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();

        let slash_bounds = cx
            .debug_bounds("live-slash-bar")
            .expect("slash command popup should render");
        let slash_line_pos = view
            .read_with(&*cx, |v, _| {
                v.row_layouts.get(&1).and_then(|info| {
                    info.layout
                        .position_for_index(0)
                        .map(|p| (p, info.layout.line_height()))
                })
            })
            .expect("slash line should have recorded layout");

        let (p, line_h) = slash_line_pos;
        // 浮层应紧贴 `/` 所在行下方（约 4px 间距），而不是沉在窗口底部状态栏上方。
        let dy = f32::from(slash_bounds.top()) - (f32::from(p.y) + f32::from(line_h));
        assert!(
            (-2.0..=16.0).contains(&dy),
            "slash popup top should sit right below the `/` line: popup={slash_bounds:?}, line_y={:?}, line_h={line_h:?}, dy={dy}",
            p.y
        );
        let dx = (f32::from(slash_bounds.left()) - f32::from(p.x)).abs();
        assert!(
            dx <= 16.0,
            "slash popup left should align with `/` column: popup={slash_bounds:?}, line_x={:?}, dx={dx}",
            p.x
        );
    }
}

#[cfg(test)]
mod suggest_view_tests {
    use super::*;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    fn open<'a>(
        cx: &'a mut gpui::TestAppContext,
        doc: &str,
    ) -> (
        gpui::Entity<LiveMarkdownView>,
        &'a mut gpui::VisualTestContext,
    ) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(doc, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        (view, cx)
    }

    #[gpui::test]
    fn file_suggest_bar_lists_and_accepts_path(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!("dt-suggest-view-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets/guide.md"), b"x").unwrap();
        std::fs::write(dir.join("assets/icon.png"), b"x").unwrap();
        let (view, cx) = open(cx, "[doc](gu)");
        view.update(&mut *cx, |v, cx| {
            v.doc_path = Some(dir.join("note.md"));
            v.edit(cx, |m| m.move_to(0, 8, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let bar = cx
            .debug_bounds("live-suggest-bar")
            .expect("typing in link destination shows file suggestions");
        let (p, line_h) = view
            .read_with(&*cx, |v, _| {
                v.row_layouts.get(&0).and_then(|info| {
                    info.layout
                        .position_for_index(0)
                        .map(|p| (p, info.layout.line_height()))
                })
            })
            .expect("link line should have recorded layout");
        let dy = f32::from(bar.top()) - (f32::from(p.y) + f32::from(line_h));
        assert!(
            (-2.0..=16.0).contains(&dy),
            "suggest popup should sit right below the link line: bar={bar:?}, line_y={:?}, line_h={line_h:?}, dy={dy}",
            p.y
        );
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(&*cx, |v, _| v.buffer.text()),
            "[doc](assets/guide.md)"
        );

        // `![alt](` 只列图片文件。
        view.update(&mut *cx, |v, cx| {
            v.buffer.set_text("[doc](gu)");
            v.doc_path = Some(dir.join("note.md"));
            v.edit(cx, |m| m.move_to(0, 8, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn anchor_suggest_uses_document_headings(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx, "# First\n\n## Second\n\n[x](#sec)");
        view.update(&mut *cx, |v, cx| {
            v.edit(cx, |m| m.move_to(4, 8, false));
            v.after_move(cx);
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        assert!(cx.debug_bounds("live-suggest-bar").is_some());
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(&*cx, |v, _| v.buffer.line(4).unwrap().to_string()),
            "[x](#second)"
        );
    }

    #[gpui::test]
    fn table_tools_move_row_col_and_prettify(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx, "| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n");
        // 光标在数据行 1（| 1 | 2 |）第一列，下移行应与 | 3 | 4 | 交换。
        view.update(&mut *cx, |v, cx| {
            v.edit(cx, |m| m.move_to(2, 2, false));
            v.run_table_tool("move-row-down", cx);
        });
        cx.run_until_parked();
        assert_eq!(
            view.read_with(&*cx, |v, _| v.buffer.line(2).unwrap().to_string()),
            "| 3 | 4 |"
        );
        assert_eq!(
            view.read_with(&*cx, |v, _| v.buffer.line(3).unwrap().to_string()),
            "| 1 | 2 |"
        );
        // 右移第一列，A/B 列应互换。
        view.update(&mut *cx, |v, cx| {
            v.run_table_tool("move-col-right", cx);
        });
        cx.run_until_parked();
        assert!(
            view.read_with(&*cx, |v, _| v.buffer.line(0).unwrap().to_string())
                .starts_with("| B | A")
        );
    }
}

#[cfg(test)]
mod image_resize_view_tests {
    use super::*;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    fn open<'a>(
        cx: &'a mut gpui::TestAppContext,
        doc: &str,
    ) -> (
        gpui::Entity<LiveMarkdownView>,
        &'a mut gpui::VisualTestContext,
    ) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (host, cx) =
            cx.add_window_view(|_, cx| Host(cx.new(|cx| LiveMarkdownView::with_text(doc, cx))));
        let view = host.read_with(cx, |h, _| h.0.clone());
        cx.refresh().unwrap();
        cx.run_until_parked();
        (view, cx)
    }

    #[gpui::test]
    fn markdown_image_resize_rewrites_to_html_img(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx, "![icon](assets/icon.png)\n");
        let target = ImageResizeTarget::Markdown { line: 0, index: 0 };
        view.update(&mut *cx, |v, cx| v.resize_image_to_percent(target, 50, cx));
        cx.run_until_parked();
        assert_eq!(
            view.read_with(&*cx, |v, _| v.buffer.text()),
            "<img src=\"assets/icon.png\" alt=\"icon\" width=\"50%\">\n"
        );
        // 「原始尺寸」去掉 width。
        let html_target = ImageResizeTarget::Html {
            line: 0,
            start: 0,
            end: "<img src=\"assets/icon.png\" alt=\"icon\" width=\"50%\">".len(),
        };
        view.update(&mut *cx, |v, cx| {
            v.resize_image_to_percent(html_target, 0, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            view.read_with(&*cx, |v, _| v.buffer.text()),
            "<img src=\"assets/icon.png\" alt=\"icon\">\n"
        );
    }

    #[gpui::test]
    fn image_drag_resize_updates_width_and_finishes(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx, "<img src=\"a.png\" alt=\"x\" width=\"100\">\n");
        let target = ImageResizeTarget::Html {
            line: 0,
            start: 0,
            end: 37,
        };
        view.update(&mut *cx, |v, cx| {
            v.begin_image_resize(target, 100.0, 100.0, 0.5);
            v.update_image_resize(gpui::point(px(180.0), px(40.0)), cx);
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("live-image-resize-preview").is_some());
        assert_eq!(
            view.read_with(&*cx, |v, _| v
                .image_resize
                .as_ref()
                .map(|r| r.width.round() as u32)),
            Some(180)
        );
        view.update(&mut *cx, |v, cx| v.finish_image_resize(cx));
        cx.run_until_parked();
        assert_eq!(
            view.read_with(&*cx, |v, _| v.buffer.text()),
            "<img src=\"a.png\" alt=\"x\" width=\"180\">\n"
        );
        assert!(view.read_with(&*cx, |v, _| v.image_resize.is_none()));
    }

    #[gpui::test]
    fn multiline_image_resize_menu_writes_html_tags(cx: &mut gpui::TestAppContext) {
        // 多图行：只改目标图宽度，其余图片转成无 width 的 <img> 标签。
        let (view, cx) = open(cx, "![one](1.png) ![two](2.png)\n");
        let target = ImageResizeTarget::Markdown { line: 0, index: 1 };
        view.update(&mut *cx, |v, cx| v.resize_image_to_percent(target, 75, cx));
        cx.run_until_parked();
        assert_eq!(
            view.read_with(&*cx, |v, _| v.buffer.text()),
            "<img src=\"1.png\" alt=\"one\"> <img src=\"2.png\" alt=\"two\" width=\"75%\">\n"
        );
    }
}

#[cfg(test)]
mod live_reveal_stability_tests {
    use super::*;

    struct Host(gpui::Entity<LiveMarkdownView>);
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            self.0.clone()
        }
    }

    fn setup(
        cx: &mut gpui::TestAppContext,
        doc: &str,
    ) -> (gpui::Entity<LiveMarkdownView>, gpui::VisualTestContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let cell = std::cell::RefCell::new(None);
        let handle = cx.open_window(gpui::size(px(900.), px(700.)), |_, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(doc, cx));
            *cell.borrow_mut() = Some(view.clone());
            Host(view)
        });
        let view = cell.into_inner().unwrap();
        let mut vc = gpui::VisualTestContext::from_window(handle.into(), cx);
        vc.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        vc.refresh().unwrap();
        vc.run_until_parked();
        (view, vc)
    }

    fn settle(vc: &mut gpui::VisualTestContext) {
        for _ in 0..2 {
            vc.refresh().unwrap();
            vc.run_until_parked();
        }
    }

    fn move_cursor(
        view: &gpui::Entity<LiveMarkdownView>,
        vc: &mut gpui::VisualTestContext,
        line: usize,
        col: usize,
    ) {
        view.update(vc, |v, cx| {
            v.edit_no_scroll(cx, |m| m.move_to(line, col, false));
            v.after_move(cx);
        });
        settle(vc);
    }

    /// Winc 行为：多行 `$$` 公式合并成一个居中公式；光标进入后显示带语法
    /// 高亮的源码卡片 + 下方公式预览，再次点击公式回到源码编辑。
    #[gpui::test]
    fn math_block_joins_lines_and_reveals_source_with_preview(cx: &mut gpui::TestAppContext) {
        const DOC: &str = "公式：\n\n$$\n\\sum_{i=1}^n i = \\frac{n(n+1)}{2}\n\\int_0^\\infty e^{-x} dx = 1\n\\sqrt{a^2 + b^2} = c\n$$\n\ntail\n";
        let (view, mut vc) = setup(cx, DOC);
        // 非编辑态：三行公式合成一个公式，不是三个堆叠的行。
        let formula = vc.debug_bounds("live-math").expect("公式应渲染");
        assert_eq!(
            view.read_with(&vc, |v, _| v
                .planned_geometry
                .groups
                .iter()
                .filter(|g| matches!(g, Group::Math { .. }))
                .count()),
            1,
            "整个 $$ 块是一个 math group"
        );
        assert!(vc.debug_bounds("live-math-source").is_none());
        assert!(
            formula.size.width > px(320.0),
            "多行公式应拼成一条宽公式: {formula:?}"
        );
        assert!(
            formula.size.height < px(120.0),
            "多行公式应在一行内排版而不是三行堆叠: {formula:?}"
        );

        // 点击公式进入源码：源码卡片在上、公式预览在下。
        vc.simulate_click(formula.center(), gpui::Modifiers::none());
        settle(&mut vc);
        let source = vc
            .debug_bounds("live-math-source")
            .expect("编辑公式时应显示源码卡片");
        let preview = vc
            .debug_bounds("live-math-preview")
            .expect("源码卡片下方应显示公式预览");
        assert!(
            source.size.height > px(30.0),
            "源码卡片应有内容: {source:?}"
        );
        assert!(
            preview.origin.y >= source.origin.y + source.size.height - px(1.0),
            "公式预览应在源码卡片下方: source={source:?} preview={preview:?}"
        );
        assert_eq!(
            view.read_with(&vc, |v, _| v.cursor_pos().line),
            2,
            "点击公式后光标落在开合行（$$）"
        );
        let with_open = vc.debug_bounds("live-math-source").unwrap();

        // 光标移到内容行：开合围栏隐藏，只显示三条公式源码。
        move_cursor(&view, &mut vc, 3, 0);
        let content_only = vc.debug_bounds("live-math-source").expect("源码卡片仍在");
        assert!(
            content_only.size.height < with_open.size.height,
            "光标不在开合行时围栏应隐藏: with_open={with_open:?} content={content_only:?}"
        );
        assert!(vc.debug_bounds("live-math-preview").is_some());
    }

    #[gpui::test]
    fn granular_cursor_reveal_keeps_line_rendered_and_replans_markers(
        cx: &mut gpui::TestAppContext,
    ) {
        const DOC: &str = "see **bold** and [link](https://x.dev) ok\n\ntail\n";
        let (view, mut vc) = setup(cx, DOC);
        let line = DOC.lines().next().unwrap();
        let bold_col = line[..line.find("bold").unwrap()].chars().count() + 1;
        let link_col = line[..line.find("link").unwrap()].chars().count() + 1;

        // 光标在普通文字上：整行保持渲染态，** 和链接标记全部隐藏。
        move_cursor(&view, &mut vc, 0, 2);
        let (visible, markers) = view.read_with(&vc, |v, _| {
            let row = &v.planned[0];
            (
                row.plan.visible.to_string(),
                row.plan
                    .runs
                    .iter()
                    .filter(|r| r.marker)
                    .map(|r| r.len)
                    .sum::<usize>(),
            )
        });
        assert_eq!(visible, "see bold and link ok");
        assert_eq!(markers, 0, "普通文字处不得显示标记");
        let para_plain = vc.debug_bounds("live-para").expect("段落");

        // 光标进入粗体内容：只显示 **，链接仍渲染、整行仍用渲染样式。
        view.update(&mut vc, |v, _| v.planned_rows(true).len());
        vc.update(|window, cx| {
            window.focus(&view.read(cx).focus_handle(), cx);
        });
        move_cursor(&view, &mut vc, 0, bold_col);
        let (visible, markers) = view.read_with(&vc, |v, _| {
            let row = &v.planned[0];
            (
                row.plan.visible.to_string(),
                row.plan
                    .runs
                    .iter()
                    .filter(|r| r.marker)
                    .map(|r| r.len)
                    .sum::<usize>(),
            )
        });
        assert_eq!(visible, "see **bold** and link ok");
        assert_eq!(markers, 4, "只显示粗体两侧的 4 字节标记");
        let para_bold = vc.debug_bounds("live-para").expect("段落");
        assert!(
            (f32::from(para_plain.origin.y) - f32::from(para_bold.origin.y)).abs() < 1.0,
            "同一行内切换标记可见性不应让整段上下跳动：{para_plain:?} → {para_bold:?}"
        );

        // 光标进入链接文字：只显示 [text](url)，粗体标记重新隐藏。
        move_cursor(&view, &mut vc, 0, link_col);
        let visible = view.read_with(&vc, |v, _| v.planned[0].plan.visible.to_string());
        assert_eq!(visible, "see bold and [link](https://x.dev) ok");

        // 光标回到行首普通文字：所有标记再次隐藏（增量规划器按光标列重排）。
        move_cursor(&view, &mut vc, 0, 0);
        let visible = view.read_with(&vc, |v, _| v.planned[0].plan.visible.to_string());
        assert_eq!(visible, "see bold and link ok");
    }

    #[gpui::test]
    fn table_toolbar_floats_above_without_shifting_table(cx: &mut gpui::TestAppContext) {
        const DOC: &str = "intro\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\ntail\n";
        let (view, mut vc) = setup(cx, DOC);
        move_cursor(&view, &mut vc, 0, 0);
        let before = vc.debug_bounds("live-table-outer").expect("表格外框");
        assert!(
            vc.debug_bounds("live-table-toolbar").is_none(),
            "光标不在表内时不显示表格工具栏"
        );

        // 光标进入表格：工具栏出现，且浮在表格上方，而不是把表格向下挤。
        move_cursor(&view, &mut vc, 2, 6);
        let after = vc.debug_bounds("live-table-outer").expect("表格外框");
        let toolbar = vc
            .debug_bounds("live-table-toolbar")
            .expect("进入表格后工具栏出现");
        assert!(
            (f32::from(after.origin.y) - f32::from(before.origin.y)).abs() < 0.5,
            "工具栏出现不得移动表格：{before:?} → {after:?}"
        );
        assert!(
            (f32::from(after.size.height) - f32::from(before.size.height)).abs() < 0.5,
            "工具栏出现不得改变表格高度"
        );
        assert!(
            toolbar.origin.y < after.origin.y,
            "工具栏应浮在表格上方：toolbar={toolbar:?} table={after:?}"
        );

        // 浮层上面的按钮仍能点中（Winc 对齐按钮，不再有尺寸弹层）。
        let align = vc
            .debug_bounds("live-table-toolbar-align-center")
            .expect("居中按钮");
        vc.simulate_click(align.center(), gpui::Modifiers::none());
        settle(&mut vc);
        assert!(
            view.read_with(&vc, |v, _| v.buffer.line(3).unwrap().contains(":---:")),
            "点击对齐按钮应改写分隔行：{:?}",
            view.read_with(&vc, |v, _| v.text())
        );
        assert!(
            vc.debug_bounds("live-table-resize-panel").is_none(),
            "不应再有旧尺寸弹层"
        );

        // 光标离开表格：工具栏收起，表格位置仍与初始一致。
        move_cursor(&view, &mut vc, 0, 0);
        assert!(vc.debug_bounds("live-table-toolbar").is_none());
        let back = vc.debug_bounds("live-table-outer").expect("表格外框");
        assert!(
            (f32::from(back.origin.y) - f32::from(before.origin.y)).abs() < 0.5
                && (f32::from(back.size.height) - f32::from(before.size.height)).abs() < 0.5,
            "工具栏收起不得移动表格：{before:?} → {back:?}"
        );
    }
}

#[cfg(test)]
mod vim_markdown_tests {
    use super::*;
    use crate::editor::vim::VimMode;
    use gpui::{
        Entity, InputEvent as _, KeyDownEvent, Keystroke, Render, TestAppContext, VisualTestContext,
    };

    struct LiveHost {
        view: Entity<LiveMarkdownView>,
    }

    impl Render for LiveHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.view.clone())
        }
    }

    fn live_vim<'a>(
        cx: &'a mut TestAppContext,
        text: &str,
    ) -> (Entity<LiveMarkdownView>, &'a mut VisualTestContext) {
        cx.update(|cx| {
            crate::settings::SettingsStore::init_for_test(cx);
            crate::theme::init(cx);
            crate::sidebar_view::font_settings::FontState::init(cx);
            crate::settings::SettingsStore::update_user(cx, |content| {
                content.vim.enabled = true;
            });
            crate::keymap::reload(cx);
            crate::editor::vim::init(cx);
            crate::components::input::state::init(cx);
        });
        let cell = std::cell::RefCell::new(None);
        let (host, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| LiveMarkdownView::with_text(text, cx));
            let focus = view.read(cx).focus_handle();
            window.focus(&focus, cx);
            *cell.borrow_mut() = Some(view.clone());
            LiveHost { view }
        });
        let _ = host;
        (cell.into_inner().unwrap(), cx)
    }

    fn text_of(view: &Entity<LiveMarkdownView>, cx: &mut VisualTestContext) -> String {
        view.read_with(cx, |v, _| v.text())
    }

    fn mode_of(view: &Entity<LiveMarkdownView>, cx: &mut VisualTestContext) -> VimMode {
        view.read_with(cx, |v, _| v.vim.as_ref().expect("vim 应已启用").mode)
    }

    fn cursor_byte(view: &Entity<LiveMarkdownView>, cx: &mut VisualTestContext) -> usize {
        view.read_with(cx, |v, _| v.vim_cursor_byte())
    }

    fn press(cx: &mut VisualTestContext, keystroke: &str) {
        let parsed = Keystroke::parse_with_os(keystroke, crate::keymap::default_operating_system())
            .expect("击键应可解析")
            .with_simulated_ime();
        cx.update(|window, cx| {
            window.dispatch_event(
                KeyDownEvent {
                    keystroke: parsed,
                    is_held: false,
                    prefer_character_input: false,
                }
                .to_platform_input(),
                cx,
            );
        });
        cx.run_until_parked();
    }

    fn press_all(cx: &mut VisualTestContext, keys: &str) {
        for key in keys.split_whitespace() {
            press(cx, key);
        }
    }

    fn type_text(cx: &mut VisualTestContext, text: &str) {
        cx.simulate_input(text);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn live_editor_normal_mode_swallows_text_and_moves(cx: &mut TestAppContext) {
        let (view, cx) = live_vim(cx, "hello world\n");
        assert_eq!(mode_of(&view, cx), VimMode::Normal);

        press(cx, "l");
        assert_eq!(cursor_byte(&view, cx), 1);
        press(cx, "h");
        assert_eq!(cursor_byte(&view, cx), 0);

        press(cx, "z");
        press(cx, "q");
        type_text(cx, "zq");
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.replace_text_in_range(None, "INSERTED", window, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(text_of(&view, cx), "hello world\n");
    }

    #[gpui::test]
    fn live_editor_insert_escape_and_undo(cx: &mut TestAppContext) {
        let (view, cx) = live_vim(cx, "abc\n");
        press(cx, "shift-a");
        assert_eq!(mode_of(&view, cx), VimMode::Insert);

        type_text(cx, "XY");
        assert_eq!(text_of(&view, cx), "abcXY\n");

        press(cx, "escape");
        assert_eq!(mode_of(&view, cx), VimMode::Normal);
        assert_eq!(cursor_byte(&view, cx), 4, "Esc 后光标落到最后输入的字符上");

        press(cx, "u");
        assert_eq!(text_of(&view, cx), "abc\n", "一次 Insert 会话可一步撤销");
        press(cx, "ctrl-r");
        assert_eq!(text_of(&view, cx), "abcXY\n", "ctrl-r 重做插入");
    }

    #[gpui::test]
    fn live_editor_operator_delete_and_change(cx: &mut TestAppContext) {
        let (view, cx) = live_vim(cx, "hello world\n");
        press_all(cx, "d w");
        assert_eq!(text_of(&view, cx), "world\n");

        let (view, cx) = live_vim(cx, "hello world\n");
        press_all(cx, "c w");
        assert_eq!(mode_of(&view, cx), VimMode::Insert);
        type_text(cx, "HI");
        press(cx, "escape");
        assert_eq!(text_of(&view, cx), "HI world\n");
    }

    #[gpui::test]
    fn live_editor_visual_delete_and_text_object(cx: &mut TestAppContext) {
        let (view, cx) = live_vim(cx, "hello\n");
        press_all(cx, "v l d");
        assert_eq!(text_of(&view, cx), "llo\n");
        assert_eq!(mode_of(&view, cx), VimMode::Normal);

        let (view, cx) = live_vim(cx, "hello world\n");
        press_all(cx, "d i w");
        assert_eq!(text_of(&view, cx), " world\n");
    }

    #[gpui::test]
    fn live_editor_dot_repeats_modification(cx: &mut TestAppContext) {
        let (view, cx) = live_vim(cx, "abc\n");
        press(cx, "x");
        assert_eq!(text_of(&view, cx), "bc\n");
        press(cx, ".");
        assert_eq!(text_of(&view, cx), "c\n");
    }

    #[gpui::test]
    fn live_editor_find_char_uses_keystroke_interceptor(cx: &mut TestAppContext) {
        let (view, cx) = live_vim(cx, "hello\n");
        press(cx, "f");
        press(cx, "l");
        assert_eq!(cursor_byte(&view, cx), 2, "f l 应跳到第一个 l");
    }

    #[gpui::test]
    fn live_editor_toggle_comment_line(cx: &mut TestAppContext) {
        let (view, cx) = live_vim(cx, "hello\n");
        press_all(cx, "g c");
        assert_eq!(text_of(&view, cx), "<!-- hello -->\n");
        press_all(cx, "g c");
        assert_eq!(text_of(&view, cx), "hello\n");
    }

    #[gpui::test]
    fn live_editor_line_operations_and_paste(cx: &mut TestAppContext) {
        let (view, cx) = live_vim(cx, "one\ntwo\n");
        press_all(cx, "d d");
        assert_eq!(text_of(&view, cx), "two\n");

        let (view, cx) = live_vim(cx, "one\ntwo\n");
        press_all(cx, "y y");
        press(cx, "p");
        assert_eq!(text_of(&view, cx), "one\none\ntwo\n");

        let (view, cx) = live_vim(cx, "one\ntwo\n");
        press(cx, "o");
        assert_eq!(mode_of(&view, cx), VimMode::Insert);
        type_text(cx, "X");
        press(cx, "escape");
        assert_eq!(text_of(&view, cx), "one\nX\ntwo\n");
    }

    #[gpui::test]
    fn live_editor_visual_line_indent_and_join(cx: &mut TestAppContext) {
        let (view, cx) = live_vim(cx, "one\ntwo\n");
        press(cx, "shift-v");
        press(cx, "j");
        press(cx, ">");
        assert_eq!(text_of(&view, cx), "    one\n    two\n");

        let (view, cx) = live_vim(cx, "one\ntwo\n");
        press(cx, "shift-j");
        assert_eq!(text_of(&view, cx), "one two\n");
    }

    #[gpui::test]
    fn live_editor_toggle_vim_updates_view_and_keymap(cx: &mut TestAppContext) {
        let (view, cx) = live_vim(cx, "abc\n");
        assert!(view.read_with(cx, |v, _| v.vim.is_some()));
        cx.update(|window, cx| {
            view.update(cx, |v, cx| v.toggle_vim(window, cx));
        });
        cx.run_until_parked();
        assert!(
            view.read_with(cx, |v, _| v.vim.is_none()),
            "关闭后应清空 vim 状态"
        );
        type_text(cx, "Z");
        assert_eq!(
            text_of(&view, cx),
            "Zabc\n",
            "关闭 vim 后应恢复普通文本输入"
        );
    }

    #[test]
    fn heading_fold_ranges_and_hidden_interval_merging() {
        let doc = "# H1\nbody 1\n## H2\nbody 2\n# Next H1\ntail";
        let buf = crate::editor::markdown_live::buffer::LiveBuffer::new(doc);
        let rows: Vec<Rc<PlannedRow>> = crate::editor::markdown_live::reveal::plan_document(
            buf.lines(),
            crate::editor::markdown_live::reveal::Reveal::default(),
        )
        .into_iter()
        .map(Rc::new)
        .collect();
        let ranges = heading_fold_ranges(&rows);
        assert_eq!(ranges.get(&0), Some(&4));
        assert_eq!(ranges.get(&2), Some(&4));
        assert_eq!(ranges.get(&4), Some(&6));

        let mut folded = HashSet::new();
        folded.insert(0);
        folded.insert(2);
        let hidden = folded_hidden_ranges(&ranges, &folded);
        assert_eq!(hidden, vec![(1, 4)]);
        assert!(!is_line_folded(&hidden, 0));
        assert!(is_line_folded(&hidden, 1));
        assert!(is_line_folded(&hidden, 2));
        assert!(is_line_folded(&hidden, 3));
        assert!(!is_line_folded(&hidden, 4));
    }

    #[test]
    fn rich_inline_detection_flags_math_sup_sub_emoji_footnote() {
        let mut st = crate::editor::markdown_live::block::DocState::default();
        let mut check = |line: &str, revealed: bool| {
            let block = crate::editor::markdown_live::block::classify(line, &mut st);
            let plan = crate::editor::markdown_live::layout::plan(line, &block, None, revealed);
            has_rich_inline_runs(&plan)
        };
        assert!(check("Euler $e^{i\\pi}+1=0$ formula", false));
        assert!(!check("Euler $e^{i\\pi}+1=0$ formula", true));
        assert!(check("Water H~2~O and x^2^", false));
        assert!(check("Ship it :rocket:", false));
        assert!(check("Ref[^1] here", false));
        assert!(!check("Plain **bold** and *italic* text", false));
    }
}
