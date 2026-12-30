use super::*;

/// Per-row painted data, computed once per frame before grouping.
pub(super) struct RowPaint {
    pub(super) runs: Vec<TextRun>,
    pub(super) caret_vis: Option<usize>,
    /// Visual caret height for this row (tight to glyphs, centered in line box).
    pub(super) caret_h: Pixels,
    pub(super) caret_y_offset: Pixels,
    pub(super) caret_block_width: Pixels,
    pub(super) caret_block_text: Option<ShapedLine>,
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
pub(super) enum ImageResizeTarget {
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
pub(super) struct ImageResizeState {
    pub(super) target: ImageResizeTarget,
    pub(super) start_x: f32,
    pub(super) start_width: f32,
    pub(super) ratio: f32,
    pub(super) width: f32,
    pub(super) dragging: bool,
    pub(super) pointer: gpui::Point<Pixels>,
}

/// GPUI 拖拽载荷（类型标识即可；状态存在视图的 `image_resize`）。
#[derive(Clone, Copy)]
pub(super) struct ImageResizeDrag;

/// 拖拽跟随视图：真正的尺寸预览胶囊由视图 overlay 绘制，这里返回空元素。
pub(super) struct ImageResizeGhost;
impl Render for ImageResizeGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// 行虚拟化调参：超过该 group 数即只建视口内元素（`OVERSCAN_GROUPS`
/// 上下各多建一点 cover 滚动）。
pub(super) const VIRTUALIZE_GROUPS: usize = 200;
/// 行数闸门：**只看 group 数是不够的**。
///
/// 一个 group 可以装很多行（一个代码栅栏、一张大表格都是一组），所以
/// 「组数很少」不等于「文档很小」：一篇以长代码块为主的文档可能只有几十组、
/// 却有上万行。旧判据在这种情况下会关掉虚拟化，**每帧把整篇都建出来**——
/// 实测一帧能出 50 万个图元，把 gpui 的实例缓冲从 2 MB 顶到 128 MB 并常驻。
///
/// 阈值取「远超任何视口能显示的行数」：5K 全屏也就两三百行，4000 行的文档
/// 没有任何理由整篇渲染。
pub(super) const VIRTUALIZE_ROWS: usize = 4000;

/// pass1 是否该渲染这个 mermaid 块。
///
/// `window = None` 表示这一帧没有虚拟化（小文档），此时全部块都算可见。
///
/// 只看**是否全部** mermaid 块都渲染过是不够的：`MermaidCache::end_frame` 会把
/// 上一帧 ensure 到的块整批保留下来，所以「全量 ensure」等价于「整篇的图都
/// 常驻显存」。一张图的栅格纹理最多 ~16 MB，16 张就是一二百 MB。
pub(super) fn mermaid_block_in_window(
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
pub(super) fn renders_whole_document(group_count: usize, row_count: usize) -> bool {
    // 没有 group 就**必须**整篇渲染：`virtual_window` 的虚拟化分支里有
    // `g - 1`（取末组、夹取窗口），空列表走到那里会下溢 panic。这个状态
    // 本不该出现（plan 与 geometry 同时重建），但兜底比 panic 便宜。
    if row_count == 0 || group_count == 0 {
        return true;
    }
    group_count <= VIRTUALIZE_GROUPS && row_count <= VIRTUALIZE_ROWS
}
pub(super) const OVERSCAN_GROUPS: usize = 12;
/// 窗口迟滞：视口移动不足该 group 数时复用上帧窗口，避免 1-group 步进
/// 带动顶部占位逐帧跳变（底部回滚上下抖动的直接观感）。
pub(super) const WIN_HYST_GROUPS: usize = 6;
/// 首帧视口未知时预建的 group 数（滚动后按真实视口修正）。
pub(super) const FIRST_WINDOW_GROUPS: usize = 80;
/// `group_heights` 每帧只保留当前窗口 ± 该余量的 group，超出即淘汰。
/// 保证跨滚动滚过大量 group 时缓存大小恒定（与文档规模无关）；淘汰的项
/// 读取时回退到估算并由下一帧实测自修正，因此是安全的（见 M3）。
pub(super) const GROUP_HEIGHT_KEEP_MARGIN: usize = 128;
/// How many post-layout frames the caret scroll may spend correcting itself.
///
/// The element-level scroll aligns a whole container; the correction then moves
/// the caret's *row* into view. Each pass can shift the layout (revealing a
/// table grid also reveals its toolbar above it, changing the grid's height),
/// so a few passes are allowed to settle. Bounded to keep a pathological
/// layout from looping.
pub(super) const CARET_SCROLL_CORRECTION_PASSES: u8 = 3;

/// 未实测 group 的高度估算：单行高 + 各容器 chrome。
pub(super) const EST_LINE_H: f32 = 26.0;
/// Pitch 回填时代的默认行高：含组间 margin（标题 pitch 62.5、空白 38~58、
/// 段落 40 左右），只在尚无任一实测样本的首帧使用。
pub(super) const EST_PITCH_H: f32 = 40.0;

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
    pub(super) groups: Vec<Group>,
    /// Group index of every source row (`group_of_row[row]`).
    pub(super) group_of_row: Vec<u32>,
    /// One entry per group: `(row_count, cal_bucket, (first_line, last_line))`.
    pub(crate) ginfo: Vec<(usize, u8, (usize, usize))>,
    /// Ordered-list display numbers per row (`None` outside ordered lists).
    pub(super) display_numbers: Vec<Option<u64>>,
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
    pub(super) fn build_owned(rows: &[Rc<PlannedRow>], lines: &[Line]) -> Self {
        let borrowed: Vec<&PlannedRow> = rows.iter().map(|r| r.as_ref()).collect();
        Self::build_refs(&borrowed, lines)
    }

    pub(super) fn build_refs(rows: &[&PlannedRow], lines: &[Line]) -> Self {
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
    pub(super) fn row_in_window(&self, pi: usize, lo: usize, hi: usize) -> bool {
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
    pub(super) fn row_count(&self) -> usize {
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
    pub(super) fn cal_bucket(&self, rows: &[&PlannedRow]) -> u8 {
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
    pub(super) fn line_range(&self, rows: &[&PlannedRow]) -> (usize, usize) {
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
