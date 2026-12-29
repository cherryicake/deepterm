//! Row rendering helpers: `RowPlan` → `TextRun`s + resolved colors.
//!
//! Rewritten for deepterm's GPUI fork. Styling follows guise semantics
//! (markers dimmed, checked tasks dim, links accented, code mono) but every
//! token comes from [`crate::editor::markdown::MarkdownStyle`] / `UiTheme`
//! so dark/light stays consistent with the read-only preview.

use gpui::prelude::*;
use gpui::{
    App, Bounds, DispatchPhase, Element, ElementId, ElementInputHandler, Entity, GlobalElementId,
    Hitbox, HitboxBehavior, Hsla, InspectorElementId, LayoutId, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, ShapedLine, SharedString, StyledText, TextRun, TextStyle,
    TextStyleRefinement, Window,
};

use crate::components::input::cursor::{CursorLayout, CursorShape};

use crate::editor::markdown::MarkdownStyle;
use crate::editor::markdown_live::highlight::HighlightCache;
use crate::editor::markdown_live::layout::{RowKind, RowPlan, Seg};
use crate::editor::markdown_live::view::LiveMarkdownView;
use crate::theme::AppTheme;

/// Resolved row colors for one render pass.
///
/// Values mirror the read-only preview (`markdown_element.rs`) so the live
/// editor renders pixel-consistent chrome: task green, quote border, code
/// border, table dividers, terminal-consistent selection.
#[derive(Debug, Clone)]
pub struct LiveColors {
    pub text: Hsla,
    pub marker: Hsla,
    pub dim: Hsla,
    pub accent: Hsla,
    pub caret: Hsla,
    pub selection: Hsla,
    pub find_bg: Hsla,
    pub find_current: Hsla,
    pub code_bg: Hsla,
    pub highlight_bg: Hsla,
    pub rule: Hsla,
    pub quote_bar: Hsla,
    pub code_border: Hsla,
    pub success: Hsla,
    pub elevated_bg: Hsla,
    pub panel_bg: Hsla,
    pub table_border: Hsla,
    /// Winc table palette: header fill, outer rounded frame, row separator lines.
    pub table_head: Hsla,
    pub table_frame: Hsla,
    pub table_line: Hsla,
}

impl LiveColors {
    pub fn resolve(style: &MarkdownStyle, theme: &AppTheme) -> Self {
        let ui = &theme.ui;
        let is_dark = theme.appearance.is_dark();
        // Same fallback as `SelectableText::selection_color`: terminal
        // selection first, ui.selection at reduced opacity otherwise.
        let selection = if theme.terminal.selection_background.a > 0.01 {
            theme.terminal.selection_background
        } else {
            ui.selection.opacity(0.35)
        };
        Self {
            text: ui.text,
            marker: ui.text_muted,
            dim: ui.text_muted,
            accent: ui.accent,
            caret: ui.accent,
            selection,
            find_bg: ui.warning.opacity(if is_dark { 0.35 } else { 0.28 }),
            find_current: ui.accent.opacity(if is_dark { 0.50 } else { 0.40 }),
            code_bg: theme.editor_background(),
            highlight_bg: ui.warning.opacity(if is_dark { 0.30 } else { 0.22 }),
            rule: style.rule_color,
            quote_bar: style.block_quote_border_color,
            code_border: ui.border.opacity(if is_dark { 0.28 } else { 0.20 }),
            success: ui.success,
            elevated_bg: theme.editor_surface(1.06),
            panel_bg: theme.editor_surface(1.06),
            table_border: ui.border.opacity(if is_dark { 0.28 } else { 0.22 }),
            table_head: ui.text.opacity(if is_dark { 0.06 } else { 0.04 }),
            table_frame: ui.text.opacity(if is_dark { 0.14 } else { 0.11 }),
            table_line: ui.text.opacity(if is_dark { 0.09 } else { 0.07 }),
        }
    }
}

/// Base `TextStyle` for a row: body + heading/code/quote refinements.
pub fn row_base_style(row: &RowPlan, style: &MarkdownStyle) -> TextStyle {
    let mut base = style.base_text_style.clone();
    match &row.kind {
        RowKind::Heading(level) => {
            if let Some(r) = style
                .heading_level_styles
                .get((*level).min(6).saturating_sub(1) as usize)
                .and_then(|r| r.as_ref())
            {
                base.refine(r);
            }
        }
        RowKind::Code { .. }
        | RowKind::Fence { .. }
        | RowKind::Math
        | RowKind::MathDelim { .. } => {
            base.refine(&TextStyleRefinement {
                font_size: Some(gpui::px(13.5).into()),
                line_height: Some(gpui::rems(1.6).into()),
                white_space: Some(gpui::WhiteSpace::Nowrap),
                ..Default::default()
            });
            base.refine(&style.inline_code);
            // Whole-line code must not get the inline capsule background.
            base.background_color = None;
        }
        RowKind::FrontMatter | RowKind::Html => {
            base.refine(&style.inline_code);
            base.background_color = None;
        }
        RowKind::Table => {}
        RowKind::Quote { .. } => {
            base.refine(&style.block_quote);
        }
        _ => {}
    }
    base
}

/// `TextRun`s for a row's `visible` text.
///
/// Code rows with a language go through tree-sitter (`HighlightCache`);
/// everything else maps `RunAttrs` → refined styles: marker/dim → muted,
/// link → accent + underline, inline code → mono capsule, highlight →
/// tinted bg, strike → strikethrough, bold/heading → BOLD, italic → italic.
pub fn runs_for_row(
    row: &RowPlan,
    base: &TextStyle,
    colors: &LiveColors,
    style: &MarkdownStyle,
    hl: &HighlightCache,
    theme: &AppTheme,
) -> Vec<TextRun> {
    if let RowKind::Code { lang: Some(lang) } = &row.kind
        && !row.visible.is_empty()
    {
        return hl.runs_for(lang, &row.visible, base, theme);
    }
    let mono_block = matches!(
        row.kind,
        RowKind::Code { .. } | RowKind::Fence { .. } | RowKind::FrontMatter | RowKind::Html
    );
    let mut runs = Vec::with_capacity(row.runs.len().max(1));
    let mut at = 0usize;
    for r in &row.runs {
        let mut s = base.clone();
        let st = &r.style;
        if r.marker || r.dim {
            s.refine(&TextStyleRefinement {
                color: Some(if r.marker { colors.marker } else { colors.dim }),
                ..Default::default()
            });
        }
        if st.link {
            s.refine(&style.link);
        }
        if st.code && !mono_block {
            s.refine(&style.inline_code);
        }
        if st.highlight {
            s.refine(&TextStyleRefinement {
                background_color: Some(colors.highlight_bg),
                ..Default::default()
            });
        }
        if st.strike {
            s.refine(&TextStyleRefinement {
                strikethrough: Some(gpui::StrikethroughStyle {
                    thickness: gpui::px(1.),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        if st.bold || matches!(row.kind, RowKind::Heading(_)) {
            s.refine(&TextStyleRefinement {
                font_weight: Some(gpui::FontWeight::BOLD),
                ..Default::default()
            });
        }
        // 斜体与公式内容同为斜体（KaTeX 近似；公式分隔符已隐藏/弱化）。
        if st.italic || st.math {
            s.refine(&TextStyleRefinement {
                font_style: Some(gpui::FontStyle::Italic),
                ..Default::default()
            });
        }
        // 上标/下标/emoji/脚注引用：同尺寸主题色区分（gpui 单行单字号，
        // 真实基线升降不可行；分隔符已隐藏，见 `inline::mark_sup_sub`）。
        if st.sup || st.emoji || st.footnote {
            s.refine(&TextStyleRefinement {
                color: Some(colors.accent),
                ..Default::default()
            });
        }
        if st.sub {
            s.refine(&TextStyleRefinement {
                color: Some(colors.accent.opacity(0.7)),
                ..Default::default()
            });
        }
        if st.underline {
            s.refine(&TextStyleRefinement {
                underline: Some(gpui::UnderlineStyle {
                    thickness: gpui::px(1.),
                    color: None,
                    wavy: false,
                }),
                ..Default::default()
            });
        }
        if let Some(c) = st.bg {
            s.refine(&TextStyleRefinement {
                background_color: Some(rgba_hsla(c)),
                ..Default::default()
            });
        }
        if let Some(c) = st.fg {
            s.refine(&TextStyleRefinement {
                color: Some(rgba_hsla(c)),
                ..Default::default()
            });
        }
        runs.push(s.to_run(r.len));
        at += r.len;
    }
    if at < row.visible.len() {
        runs.push(base.to_run(row.visible.len() - at));
    }
    if runs.is_empty() && !row.visible.is_empty() {
        runs.push(base.to_run(row.visible.len()));
    }
    runs
}

/// RGBA bytes (from HTML `style="color:…"`) → GPUI color.
fn rgba_hsla(c: [u8; 4]) -> Hsla {
    Hsla::from(gpui::Rgba {
        r: c[0] as f32 / 255.0,
        g: c[1] as f32 / 255.0,
        b: c[2] as f32 / 255.0,
        a: c[3] as f32 / 255.0,
    })
}

/// Apply the completed-task style (preview parity): muted text +
/// strikethrough, like `markdown_element.rs` pushes for checked items.
pub fn apply_task_done(mut runs: Vec<TextRun>, dim: Hsla, strike_color: Hsla) -> Vec<TextRun> {
    for run in &mut runs {
        run.color = dim;
        run.strikethrough = Some(gpui::StrikethroughStyle {
            color: Some(strike_color),
            thickness: gpui::px(1.),
        });
    }
    runs
}

/// Overlay find-match ranges (visible bytes) onto runs: each mark is
/// `(start, end, current)`; the current match gets `current_bg`, the rest
/// `bg`. Single pass over sorted cut points (same template walk as
/// [`apply_selection`]).
pub fn apply_find_marks(
    runs: Vec<TextRun>,
    visible_len: usize,
    marks: &[(usize, usize, bool)],
    bg: Hsla,
    current_bg: Hsla,
) -> Vec<TextRun> {
    let mut cuts = vec![0, visible_len];
    for (s, e, _) in marks.iter().copied() {
        let (s, e) = (s.min(visible_len), e.min(visible_len));
        if s < e {
            cuts.push(s);
            cuts.push(e);
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    if cuts.len() <= 2 || runs.is_empty() {
        return runs;
    }
    let mut result: Vec<TextRun> = Vec::new();
    let mut templates = runs.into_iter();
    let mut tpl = templates.next();
    let mut t_left = tpl.as_ref().map(|r| r.len).unwrap_or(0);
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a >= b {
            continue;
        }
        let mark_bg = marks
            .iter()
            .find(|(s, e, _)| a >= *s && b <= *e)
            .map(|(_, _, current)| if *current { current_bg } else { bg });
        let mut rest = b - a;
        while rest > 0 {
            let tpl_ref = tpl.as_ref().expect("runs must cover visible");
            let take = rest.min(t_left);
            let mut run = tpl_ref.clone();
            run.len = take;
            if let Some(color) = mark_bg {
                run.background_color = Some(color);
            }
            match result.last_mut() {
                Some(last)
                    if last.background_color == run.background_color
                        && last.color == run.color
                        && last.font == run.font
                        && last.underline == run.underline
                        && last.strikethrough == run.strikethrough =>
                {
                    last.len += take;
                }
                _ => result.push(run),
            }
            rest -= take;
            t_left -= take;
            if t_left == 0 {
                tpl = templates.next();
                t_left = tpl.as_ref().map(|r| r.len).unwrap_or(0);
            }
        }
    }
    result
}

/// Overlay a visible-byte selection range onto runs (splits runs, tints the
/// middle with `selection` background). `vsel` is `None` when the row has no
/// selection.
pub fn apply_selection(
    runs: Vec<TextRun>,
    visible_len: usize,
    vsel: Option<(usize, usize)>,
    selection: Hsla,
) -> Vec<TextRun> {
    let Some((s, e)) = vsel else {
        return runs;
    };
    let (s, e) = (s.min(visible_len), e.min(visible_len));
    if s >= e || runs.is_empty() {
        return runs;
    }
    let mut cuts = vec![0, s, e, visible_len];
    cuts.sort_unstable();
    cuts.dedup();
    let mut result: Vec<TextRun> = Vec::new();
    let mut templates = runs.into_iter();
    let mut tpl = templates.next();
    let mut t_left = tpl.as_ref().map(|r| r.len).unwrap_or(0);
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a >= b {
            continue;
        }
        let in_sel = a >= s && b <= e;
        let mut rest = b - a;
        while rest > 0 {
            let tpl_ref = tpl.as_ref().expect("runs must cover visible");
            let take = rest.min(t_left);
            let mut run = tpl_ref.clone();
            run.len = take;
            if in_sel {
                run.background_color = Some(selection);
            }
            match result.last_mut() {
                Some(last)
                    if last.background_color == run.background_color
                        && last.color == run.color
                        && last.font == run.font
                        && last.underline == run.underline
                        && last.strikethrough == run.strikethrough =>
                {
                    last.len += take
                }
                _ => result.push(run),
            }
            t_left -= take;
            rest -= take;
            if t_left == 0 {
                tpl = templates.next();
                t_left = tpl.as_ref().map(|r| r.len).unwrap_or(0);
            }
        }
    }
    // Any trailing template bytes (rounding) pass through untouched.
    while let Some(t) = tpl.take() {
        if t_left > 0 {
            let mut run = t.clone();
            run.len = t_left;
            result.push(run);
        }
        tpl = templates.next();
        t_left = tpl.as_ref().map(|r| r.len).unwrap_or(0);
    }
    result
}

// ---- interactive line element ---------------------------------------------

/// Markdown 视觉光标高度与行内纵向偏移（无字形度量时的回退）。
///
/// 阅读排版行高较松（如正文 1.75×），光标若直接铺满整行高会明显高出字形上下缘；
/// 取 `1.20 × font_size`（不超过实际行高）并在行盒内垂直居中。
pub(crate) fn visual_caret_metrics(font_size: Pixels, row_line_height: Pixels) -> (Pixels, Pixels) {
    let caret_h = (font_size * 1.20).min(row_line_height);
    let y_offset = ((row_line_height - caret_h) * 0.5).max(gpui::px(0.));
    (caret_h, y_offset)
}

/// 基于 GPUI 实际排版基线计算视觉光标高度与行内 Y 偏移。
///
/// GPUI 绘制文字时把 `ascent + descent` 居中在 `line_height` 内：
/// `baseline = (line_height - ascent - descent) / 2 + ascent`。
/// 若光标仅按行盒几何居中，由于中文、大写字母与无下延小写的主体均位于基线之上，
/// 视觉上会显得上短下长、整体下移。改按真实基线锚定（基线上 `1.00 × font_size`、
/// 基线下 `0.20 × font_size`，总高 `1.20 × font_size` 并夹紧在行盒内），
/// 使中英文上下留白视觉对称。
pub(crate) fn baseline_caret_metrics(
    font_size: Pixels,
    row_line_height: Pixels,
    ascent: Pixels,
    descent: Pixels,
) -> (Pixels, Pixels) {
    let caret_h = (font_size * 1.20).min(row_line_height);
    let padding_top = (row_line_height - ascent - descent) * 0.5;
    let baseline = padding_top + ascent;
    let above = caret_h * (1.0 / 1.2);
    let max_offset = (row_line_height - caret_h).max(gpui::px(0.));
    let y_offset = (baseline - above).clamp(gpui::px(0.), max_offset);
    (caret_h, y_offset)
}

/// One rendered source line: `StyledText` + hitbox + caret + mouse gestures.
///
/// Created fresh every frame by [`LiveMarkdownView`](super::view::LiveMarkdownView);
/// all editing state lives in the view entity. Mirrors `SelectableText`'s
/// three-phase pattern (`request_layout`/`prepaint`/`paint`).
pub struct LiveLine {
    id: ElementId,
    pub text: SharedString,
    pub runs: Vec<TextRun>,
    pub line: usize,
    pub view: Entity<LiveMarkdownView>,
    /// True when the row has an interactive gutter on the left (task
    /// checkbox). Clicks left of the text are ignored then, so they never
    /// fight the checkbox toggle; otherwise they land at line start.
    pub gutter: bool,
    /// Visible byte offset of the caret when the cursor is on this line.
    pub caret_vis: Option<usize>,
    pub caret_color: Hsla,
    pub caret_width: Pixels,
    pub caret_shape: CursorShape,
    pub caret_block_width: Pixels,
    pub caret_block_text: Option<ShapedLine>,
    pub line_height: Pixels,
    /// 光标相对行盒顶部的垂直居中偏移（行高高于视觉光标高度时生效）。
    pub caret_y_offset: Pixels,
    /// 闪烁不透明度（相位末尾淡出 / 淡入；1.0 = 实心）。
    pub caret_opacity: f32,
    /// 光标动画名义行高（**固定**，与行类型无关）。
    ///
    /// 用基础字号行高而不是本行实际行高：标题/代码/表格行高各不相同，
    /// 若把它作为动画度量，跨块移动会被误判为「布局变化」而瞬移。
    pub caret_metric_height: Pixels,
    /// Set on the first rendered row only: its drag handler also covers
    /// positions outside every row's band (blank rows, margins), extending
    /// the selection to the nearest line — guise's continuous drag.
    pub drag_fallback: bool,
    /// Table cell mode: the element renders **one cell's** content of
    /// `line`, so mouse mapping must go through this cell's own `segs`
    /// (absolute in the line) and clamp to the cell's content range instead
    /// of the whole line. `None` = ordinary full-line row.
    pub cell: Option<(Vec<Seg>, std::ops::Range<usize>)>,
    /// 格键 `(源行, 格列)`：仅单元格模式设置。paint 时据此把本格命中信息
    /// 写回视图（[`crate::editor::markdown_live::view::CellHit`]），
    /// 供 `cell_div` 的元素级按下/移动监听映射坐标（spec #6）。
    pub cell_key: Option<(usize, usize)>,
}

impl LiveLine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: impl Into<ElementId>,
        text: SharedString,
        runs: Vec<TextRun>,
        line: usize,
        view: Entity<LiveMarkdownView>,
        gutter: bool,
        caret_vis: Option<usize>,
        caret_color: Hsla,
        caret_width: Pixels,
        line_height: Pixels,
    ) -> Self {
        Self {
            caret_shape: CursorShape::Bar,
            caret_block_width: caret_width,
            caret_block_text: None,
            caret_y_offset: gpui::px(0.),
            caret_opacity: 1.0,
            caret_metric_height: line_height,
            id: id.into(),
            text,
            runs,
            line,
            view,
            gutter,
            caret_vis,
            caret_color,
            caret_width,
            line_height,
            drag_fallback: false,
            cell: None,
            cell_key: None,
        }
    }

    /// Render one table cell's content (see [`LiveLine::cell`]): mouse
    /// mapping is confined to `content` and resolved through `segs`.
    pub fn with_cell_segs(mut self, segs: Vec<Seg>, content: std::ops::Range<usize>) -> Self {
        self.cell = Some((segs, content));
        self
    }

    /// 记录用的格键 `(源行, 格列)`（见 [`Self::cell_key`]；与
    /// [`Self::with_cell_segs`] 成对使用）。
    pub fn with_cell_key(mut self, line: usize, col: usize) -> Self {
        self.cell_key = Some((line, col));
        self
    }

    /// Enable the dead-zone drag fallback for this row (see field docs).
    pub fn with_drag_fallback(mut self, on: bool) -> Self {
        self.drag_fallback = on;
        self
    }

    pub fn with_caret_shape(mut self, shape: CursorShape) -> Self {
        self.caret_shape = shape;
        self
    }

    pub fn with_caret_block(mut self, block_width: Pixels, block_text: Option<ShapedLine>) -> Self {
        self.caret_block_width = block_width;
        self.caret_block_text = block_text;
        self
    }

    /// 闪烁不透明度（相位末尾淡出 / 淡入）。
    pub fn with_caret_opacity(mut self, opacity: f32) -> Self {
        self.caret_opacity = opacity;
        self
    }

    /// 动画名义行高（固定，与行类型无关；见字段说明）。
    pub fn with_caret_metric_height(mut self, height: Pixels) -> Self {
        self.caret_metric_height = height;
        self
    }

    /// 光标在行盒内的垂直居中偏移（见 [`visual_caret_metrics`]）。
    pub fn with_caret_y_offset(mut self, offset: Pixels) -> Self {
        self.caret_y_offset = offset;
        self
    }
}

/// What `LiveLine`'s prepaint hands to paint: the hitbox plus the scroll
/// translation in effect (`window.element_offset()`), captured while gpui
/// allows reading it.
pub struct LiveLinePrepaint {
    hitbox: Hitbox,
    /// Scroll offset applied to this row when painted; subtract it from the
    /// painted bounds to get content-space coordinates.
    element_offset: gpui::Point<Pixels>,
}

impl Element for LiveLine {
    type RequestLayoutState = StyledText;
    type PrepaintState = LiveLinePrepaint;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    crate::impl_source_location_none!();

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let _ = cx;
        // `runs` is consumed only here; the element is built fresh every frame,
        // so moving it into `StyledText` avoids one full `Vec<TextRun>` clone
        // per visible row per frame.
        let mut styled =
            StyledText::new(self.text.clone()).with_runs(std::mem::take(&mut self.runs));
        let (layout_id, _) = styled.request_layout(_id, _inspector_id, window, cx);
        (layout_id, styled)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        styled: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let _ = cx;
        styled.prepaint(_id, _inspector_id, bounds, &mut (), window, cx);
        // `element_offset` is only readable during layout/prepaint, so capture
        // it here for the paint-time row rect (used by the caret scroll).
        let element_offset = window.element_offset();
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        LiveLinePrepaint {
            hitbox,
            element_offset,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        styled: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        styled.paint(_id, _inspector_id, bounds, &mut (), &mut (), window, cx);
        window.set_cursor_style(gpui::CursorStyle::IBeam, &prepaint.hitbox);

        #[cfg(test)]
        record_paint(self.line, self.text.len());

        let layout = styled.layout().clone();
        let text_len = self.text.len();

        // 单元格模式：把本格命中信息记回视图（cell_div 的元素级按下/移动
        // 监听据此映射坐标；spec #6）。与 row_layouts 同为帧内字段写入。
        if let Some(key) = self.cell_key
            && let Some((segs, content)) = self.cell.clone()
        {
            let hit = crate::editor::markdown_live::view::CellHit {
                layout: layout.clone(),
                text_len,
                text_bounds: bounds,
                segs,
                content,
            };
            self.view.update(cx, |v, _| v.record_cell_hit(key, hit));
        }

        // Record this row's layout for the view's visual-row movement and
        // dead-zone hit fallbacks (plain field write; no notify).
        //
        // `bounds` is in window space; the caret scroll logic needs **content
        // space** so it can compare against the viewport in the same units the
        // scroll offset uses. The window's element offset *is* that scroll
        // translation (gpui applies the tracked handle's offset through
        // `with_element_offset` while painting children), so subtracting it
        // yields offset-independent coordinates — no dependence on when this
        // paint happens relative to a scroll this frame.
        {
            let view = self.view.clone();
            let layout = layout.clone();
            let offset = prepaint.element_offset;
            let doc_top = f32::from(bounds.top()) - f32::from(offset.y);
            let doc_bottom = f32::from(bounds.bottom()) - f32::from(offset.y);
            view.update(cx, |v, _| {
                v.record_row_layout(self.line, layout, text_len, doc_top, doc_bottom);
            });
        }

        // 平台文本输入（中文 IME）注册：光标行每帧注册（候选框贴光标行），
        // 其余行仅在本帧尚未注册时兜底一次。`render` 每帧复位认领标志。
        if let Some(focus) = self.view.update(cx, |v, _| {
            v.claim_input_registration(self.caret_vis.is_some(), window)
        }) {
            window.handle_input(
                &focus,
                ElementInputHandler::new(bounds, self.view.clone()),
                cx,
            );
        }

        // Caret: `position_for_index` already returns window coordinates
        // (it folds `bounds.origin` in), so paint at `pos` directly —
        // adding `bounds.origin` again would shift the caret down-right.
        if let Some(vis) = self.caret_vis {
            let pos = layout
                .position_for_index(vis.min(text_len))
                // Empty text has no glyphs to resolve: caret sits at origin.
                .or_else(|| (text_len == 0).then_some(bounds.origin));
            if let Some(pos) = pos {
                let actual_line_h = layout.line_height();
                let (caret_h, caret_y_offset, block_text_y_offset) = if let Some(line_layout) =
                    layout.line_layout_for_index(vis.min(text_len))
                {
                    let u = &line_layout.unwrapped_layout;
                    if u.ascent > gpui::px(0.)
                        && u.font_size > gpui::px(0.)
                        && actual_line_h > gpui::px(0.)
                    {
                        let (raw_h, raw_y) = baseline_caret_metrics(
                            u.font_size,
                            actual_line_h,
                            u.ascent,
                            u.descent,
                        );
                        let h = window.pixel_snap(raw_h);
                        let y = window.pixel_snap(raw_y);
                        // 块状光标反白字按行盒几何居中绘制，补回与视觉偏移的差值使基线与正文完全重合。
                        let geom_y =
                            window.pixel_snap(((actual_line_h - h) * 0.5).max(gpui::px(0.)));
                        (h, y, geom_y - y)
                    } else {
                        (self.line_height, self.caret_y_offset, gpui::px(0.))
                    }
                } else {
                    (self.line_height, self.caret_y_offset, gpui::px(0.))
                };
                let caret_pos = gpui::point(pos.x, pos.y + caret_y_offset);
                let block_width = if matches!(self.caret_shape, CursorShape::Bar) {
                    self.caret_width
                } else {
                    self.caret_block_width.max(self.caret_width)
                };

                // ── 光标弹簧动画 ────────────────────────────────────────────
                // 目标用屏幕坐标（`caret_pos` 已折入 `bounds.origin` 与行内基线偏移），
                // 滚动偏移单独经 `scroll_offset` 交给动画器：它按变化量平移四角，
                // 而 `destination` 同时也在变，两者相抵 → 滚动不算移动、
                // 不产生动画，光标钉在内容上（与终端 / 代码编辑器同一模型）。
                let scroll = prepaint.element_offset;
                let shape: crate::components::cursor_animation::CursorShape =
                    self.caret_shape.into();
                let span_w = block_width.as_f32();
                let span_h = self.caret_metric_height.as_f32();
                // 形状比例按**名义**尺寸算（Bar 宽 / Underline 高），
                // 与行类型无关，跨块移动不会因行高变化触发瞬移。
                let cell_percentage = match self.caret_shape {
                    CursorShape::Bar => {
                        (self.caret_width.as_f32() / span_w.max(1.0)).clamp(0.0, 1.0)
                    }
                    CursorShape::Underline => (2.0 / span_h.max(1.0)).clamp(0.0, 1.0),
                    _ => 1.0,
                };
                let viewport_origin = self.view.read(cx).content_viewport_bounds().origin;
                let target = crate::components::cursor_animation::CursorTarget {
                    destination: gpui::point(caret_pos.x.as_f32(), caret_pos.y.as_f32()),
                    cell: (span_w, caret_h.as_f32()),
                    // Bar 形状同样跟随当前行视觉光标高（如标题更高、正文更紧凑），
                    // 跨块移动时由弹簧平滑过渡高度，不触发瞬移（`metrics` 保持固定名义值）。
                    shape_span: (span_w, caret_h.as_f32()),
                    scroll_offset: gpui::point(scroll.x.as_f32(), scroll.y.as_f32()),
                    shape,
                    cell_percentage,
                    // 度量用固定名义值（光标线宽 + 名义光标高）：
                    // 1) 真实行高随块类型变化；
                    // 2) 非等宽字体下块状光标宽 `block_width` 随每个字符变化
                    //    （如 `i` vs `W` vs 中文）。
                    // 两者都不能放入 `metrics`，否则每次移到不同字符或跨块都会
                    // 被动画器误判为「布局变化」而瞬移。
                    metrics: (self.caret_width, self.caret_metric_height),
                    // 布局判据用编辑区滚动视口原点（而非单行 `bounds.left()`）：
                    // 列表、引用、代码块、表格列的左边界各不相同，用行左缘会导致
                    // 跨块/跨列移动全部退化成瞬移。
                    layout_origin: viewport_origin,
                };
                let now = cx.background_executor().now();
                let reduce_motion = cx.reduce_motion();
                let (quad, animating) = self.view.update(cx, |view, _cx| {
                    view.step_caret_animation(target, reduce_motion, now)
                });

                // 仍在运动 → 请求下一帧（平台帧源，与 vsync 对齐，收敛即停）。
                if animating {
                    let view_id = self.view.entity_id();
                    window.on_next_frame(move |_, cx| cx.notify(view_id));
                }

                let mut caret = CursorLayout::new(
                    caret_pos,
                    block_width,
                    caret_h,
                    self.caret_color,
                    self.caret_shape,
                    self.caret_block_text.clone(),
                )
                .with_block_text_y_offset(block_text_y_offset);
                if let Some(quad) = quad {
                    caret = caret.with_quad(quad);
                }
                caret.paint_with_opacity(self.caret_opacity, window, cx);
            }
        }

        // 非表格单元格行：把屏幕命中几何写入视图（纯字段写入，不 notify）。
        if self.cell.is_none() {
            let hit = crate::editor::markdown_live::view::RowHit {
                line: self.line,
                bounds,
                layout: layout.clone(),
                text_len,
                gutter: self.gutter,
            };
            self.view.update(cx, |v, _| v.record_row_hit(hit));
        }

        // 每帧仅由首个 painted `LiveLine` 注册 1 组 3 个窗口级鼠标监听，
        // 统一分发给 `row_hits`（或死区回退），避免每行重复挂载 3 个闭包。
        if self.view.update(cx, |v, _| v.claim_mouse_registration()) {
            let view = self.view.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || event.button != gpui::MouseButton::Left {
                    return;
                }
                let vp = view.read(cx).content_viewport_bounds();
                if event.position.x < vp.left()
                    || event.position.x > vp.right()
                    || event.position.y < vp.top()
                    || event.position.y > vp.bottom()
                {
                    return;
                }
                view.update(cx, |v, cx| v.dispatch_row_mouse_down(event, window, cx));
            });

            let view = self.view.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                if !matches!(event.pressed_button, Some(gpui::MouseButton::Left)) {
                    return;
                }
                let vp = view.read(cx).content_viewport_bounds();
                if event.position.x < vp.left()
                    || event.position.x > vp.right()
                    || event.position.y < vp.top()
                    || event.position.y > vp.bottom()
                {
                    return;
                }
                view.update(cx, |v, cx| v.dispatch_row_mouse_move(event, window, cx));
            });

            let view = self.view.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
                if phase != DispatchPhase::Bubble || event.button != gpui::MouseButton::Left {
                    return;
                }
                let vp = view.read(cx).content_viewport_bounds();
                if event.position.y < vp.top() || event.position.y > vp.bottom() {
                    return;
                }
                view.update(cx, |v, cx| v.on_line_mouse_up(cx));
            });
        }
    }
}

/// Test observability: records `(source line, visible bytes)` for every
/// non-empty `LiveLine` paint, so frame tests can assert a row really painted
/// (layout existing is not enough — invisible paint is the failure mode).
#[cfg(test)]
pub static LIVE_LINE_PAINT_LOG: std::sync::Mutex<Vec<(usize, usize)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn record_paint(line: usize, visible_len: usize) {
    if visible_len > 0 {
        LIVE_LINE_PAINT_LOG
            .lock()
            .unwrap()
            .push((line, visible_len));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_overlay_splits_runs() {
        let mk = |len: usize| TextRun {
            len,
            ..Default::default()
        };
        let runs = vec![mk(5), mk(5)];
        let sel = Hsla::default();
        let out = apply_selection(runs, 10, Some((3, 7)), sel);
        let total: usize = out.iter().map(|r| r.len).sum();
        assert_eq!(total, 10);
        assert_eq!(out.len(), 3);
        assert!(out[0].background_color.is_none());
        assert_eq!(out[1].background_color, Some(sel));
        assert!(out[2].background_color.is_none());
        // No selection → untouched.
        let runs = vec![mk(4)];
        assert_eq!(apply_selection(runs, 4, None, sel).len(), 1);
        // Empty range → untouched.
        let runs = vec![mk(4)];
        assert_eq!(apply_selection(runs, 4, Some((2, 2)), sel).len(), 1);
    }

    #[test]
    fn visual_caret_metrics_centers_within_loose_line_height() {
        // 15px 正文配 1.75× 行高（26.25px）：视觉光标高 18.0px，几何回退居中偏移 4.125px。
        let (h, geom_y_off) = visual_caret_metrics(gpui::px(15.0), gpui::px(26.25));
        assert!((f32::from(h) - 18.0).abs() < 0.01, "caret_h={h:?}");
        assert!(
            (f32::from(geom_y_off) - 4.125).abs() < 0.01,
            "geom_y_off={geom_y_off:?}"
        );

        // 紧凑行高低于 1.20× 字号时夹紧到行高，偏移为 0。
        let (h, tight_y_off) = visual_caret_metrics(gpui::px(16.0), gpui::px(18.0));
        assert!((f32::from(h) - 18.0).abs() < 0.01, "caret_h={h:?}");
        assert!(
            (f32::from(tight_y_off) - 0.0).abs() < 0.01,
            "tight_y_off={tight_y_off:?}"
        );

        // 基线锚定（PingFang SC 15px：ascent=15.9, descent=5.1, line_h=26.25）：
        // baseline = 2.625 + 15.9 = 18.525，光标 [3.525, 21.525]，比几何居中更高、上下更平衡。
        let (bh, by) =
            baseline_caret_metrics(gpui::px(15.0), gpui::px(26.25), gpui::px(15.9), gpui::px(5.1));
        assert!((f32::from(bh) - 18.0).abs() < 0.01, "baseline caret_h={bh:?}");
        assert!((f32::from(by) - 3.525).abs() < 0.01, "baseline y_off={by:?}");
        assert!(
            by < geom_y_off,
            "baseline-anchored caret should sit higher than geometric center"
        );
    }

    /// 单元格可见文本（走 live 的 `plan_cell`，与非活动格渲染同源）。
    fn rendered(cell: &str) -> String {
        use crate::editor::markdown_live::layout::plan_cell;
        let line = format!("| {cell} | c |");
        let plan = plan_cell(&line, 2..2 + cell.len(), None, &Default::default());
        plan.visible.to_string()
    }

    #[test]
    fn active_cell_plan_matches_inactive_cell_rendering() {
        // 光标移进/移出格子时文字不能跳变：活动格与非活动格必须走**同一份**
        // 规划器（`plan_cell`，标记隐藏），只是活动格多一个光标。
        use crate::editor::markdown_live::block::table_cell_spans;
        use crate::editor::markdown_live::layout::plan_cell;
        for line in [
            "| **bold** | c |",
            "| `code` and *it* | c |",
            "| [docs](https://x.dev) | c |",
            "| ~~gone~~ ==mark== | c |",
            "| E=mc^2^ H~2~O | c |",
            "| plain text | c |",
            "| a\\|b | c |",
            "| :tada: party | c |",
            "| [^note] | c |",
        ] {
            let spans = table_cell_spans(line);
            let (s, e) = spans[0];
            let cell = &line[s..e];
            let lead = cell.len() - cell.trim_start().len();
            let trail = cell.len() - cell.trim_end().len();
            let content = (s + lead)..(e - trail).max(s + lead);
            let inactive = plan_cell(line, content.clone(), None, &Default::default());
            let active = plan_cell(
                line,
                content.clone(),
                Some(content.clone()),
                &Default::default(),
            );
            // 两条路径都是 plan_cell：非揭示态只隐藏标记，可见文本一致。
            assert!(
                !inactive.visible.is_empty(),
                "非活动格必须有内容（line={line:?}）"
            );
            // 揭示态只是多出标记，内容字节仍在本格内。
            for seg in &active.segs {
                assert!(
                    seg.src.start >= content.start && seg.src.end <= content.end,
                    "活动格 segs 越界：{seg:?}（line={line:?}）"
                );
            }
        }
    }

    #[test]
    fn table_cell_rendering_matches_paragraph_rendering() {
        // 同一个源码片段，在段落里和在表格格里必须渲染成**同一种**样子
        // （live 编辑器的规则：保留原文 + 上样式，因为映射要字节精确；
        // 只有只读预览才把 `:tada:` 换成字形）。
        use crate::editor::markdown_live::block::table_cell_spans;
        use crate::editor::markdown_live::block::{DocState, classify};
        use crate::editor::markdown_live::layout::{plan, plan_cell};
        for src in [
            "**bold**",
            "`code` and *it*",
            "[docs](https://x.dev)",
            "~~gone~~ ==mark==",
            "E=mc^2^ H~2~O",
            ":tada: party",
            "plain text",
        ] {
            // 段落：整行就是内容。
            let mut st = DocState::default();
            let block = classify(src, &mut st);
            let para = plan(src, &block, None, false);
            // 单元格：`| {src} | c |` 的第一格。
            let line = format!("| {src} | c |");
            let spans = table_cell_spans(&line);
            let (s, e) = spans[0];
            let cell = &line[s..e];
            let lead = cell.len() - cell.trim_start().len();
            let trail = cell.len() - cell.trim_end().len();
            let content = (s + lead)..(e - trail).max(s + lead);
            let in_cell = plan_cell(&line, content, None, &Default::default());
            assert_eq!(
                para.visible, in_cell.visible,
                "段落与单元格的可见文本必须一致（src={src:?}）"
            );
            // 样式也必须一致（逐 run 对比）。
            let para_runs: Vec<_> = para
                .runs
                .iter()
                .map(|r| (r.len, r.style.bold, r.style.italic, r.style.code))
                .collect();
            let cell_runs: Vec<_> = in_cell
                .runs
                .iter()
                .map(|r| (r.len, r.style.bold, r.style.italic, r.style.code))
                .collect();
            assert_eq!(
                para_runs, cell_runs,
                "段落与单元格的样式 run 必须一致（src={src:?}）"
            );
        }
    }

    #[test]
    fn table_cells_hide_markers_like_preview() {
        assert_eq!(rendered("**bold**"), "bold");
        assert_eq!(rendered("*italic*"), "italic");
        assert_eq!(rendered("`code`"), "code");
        assert_eq!(rendered("~~gone~~"), "gone");
        assert_eq!(rendered("==note=="), "note");
        assert_eq!(rendered("[docs](https://x.dev)"), "docs");
        assert_eq!(rendered("$x + y$"), "x + y");
        assert_eq!(rendered("E=mc^2^"), "E=mc2");
        assert_eq!(rendered("H~2~O"), "H2O");
        assert_eq!(rendered("plain"), "plain");
        // Escapes render literally (`\\*` -> `*`).
        assert_eq!(rendered("\\*x\\*"), "*x*");
    }

    #[test]
    fn table_cells_keep_emoji_tokens_and_bracket_footnotes_like_live_rows() {
        // live 编辑器（含表格格）保留 `:shortcode:` 原文并上色 —— 只有只读
        // 预览才换字形（`markdown_element::replace_shortcodes`）。这样格内
        // 编辑的字节映射才精确（与段落里的 emoji 行为一致）。
        assert_eq!(rendered(":tada: party"), ":tada: party");
        // 脚注引用：`[]` 是标记（隐藏），`^` 与标签内容保留 —— 与段落在
        // live 里的渲染一致（`[^note]` → `note`）。
        assert_eq!(rendered("[^note]"), "note");
    }

    #[test]
    fn table_cells_resolve_reference_links() {
        use crate::editor::markdown_live::layout::plan_cell;
        use std::collections::HashMap;
        let mut refs = HashMap::new();
        refs.insert("docs".to_string(), "https://x.dev".to_string());
        let line = "| [docs] | c |";
        let plan = plan_cell(line, 2..8, None, &refs);
        assert_eq!(plan.visible, "docs");
        assert_eq!(plan.links.len(), 1, "引用链接必须解析出目标：{plan:?}");
        assert_eq!(plan.links[0].1, "https://x.dev");
        // Without the table the shortcut stays literal.
        assert_eq!(rendered("[docs]"), "[docs]");
    }

    #[test]
    fn find_marks_tint_current_differently() {
        let mk = |len: usize| TextRun {
            len,
            ..Default::default()
        };
        let bg = Hsla::default();
        let current_bg = Hsla {
            l: 0.5,
            ..Default::default()
        };
        let out = apply_find_marks(
            vec![mk(10)],
            10,
            &[(2, 4, false), (6, 8, true)],
            bg,
            current_bg,
        );
        let total: usize = out.iter().map(|r| r.len).sum();
        assert_eq!(total, 10);
        let colored: Vec<_> = out
            .iter()
            .filter(|r| r.background_color.is_some())
            .collect();
        assert_eq!(colored.len(), 2);
        assert_eq!(colored[0].background_color, Some(bg));
        assert_eq!(colored[1].background_color, Some(current_bg));
        // Empty marks → untouched.
        assert_eq!(
            apply_find_marks(vec![mk(4)], 4, &[], bg, current_bg).len(),
            1
        );
    }
}
