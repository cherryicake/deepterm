use super::*;

/// Render a display formula into a GPUI element. Formulas wider than the
/// available reading column are scaled down (to at most half size), matching
/// Winc's `math_block` behavior.
pub(super) fn math_formula_el(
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
pub(super) fn render_rich_inline_row(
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
pub(super) fn latex_source_runs(text: &str, base: &gpui::TextStyle, colors: &LiveColors) -> Vec<TextRun> {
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
pub(super) fn html_split_lines(inlines: &[HInline]) -> Vec<Vec<&HInline>> {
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

pub(super) fn html_rgba_hsla(c: [u8; 4]) -> Hsla {
    Hsla::from(gpui::Rgba {
        r: c[0] as f32 / 255.0,
        g: c[1] as f32 / 255.0,
        b: c[2] as f32 / 255.0,
        a: c[3] as f32 / 255.0,
    })
}

/// HTML 文本片段编码结果：可见字符串、`TextRun`s 与可点击链接区间。
pub(super) type HtmlTextRuns = (String, Vec<TextRun>, Vec<(std::ops::Range<usize>, String)>);

/// 把一行里的 Text 片段编成可见字符串 + `TextRun`s + 可点击链接区间。
pub(super) fn html_text_runs(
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
pub(super) fn style_fingerprint(style: &MarkdownStyle, is_dark: bool) -> u64 {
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
pub(super) fn callout_accent(kind: CalloutKind, theme: &crate::theme::AppTheme) -> Hsla {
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
pub(super) fn line_may_be_refdef(line: &str) -> bool {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return false;
    }
    let rest = &line[indent..];
    rest.starts_with('[') && !rest.starts_with("[^")
}

/// Plain (rendered) text of one line's inline markdown, used for heading
/// slugs when the heading's source line is revealed.
pub(super) fn plain_inline_text(text: &str) -> String {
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
pub(super) fn footnote_number_map(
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
pub(super) fn outline_entries(rows: &[Rc<PlannedRow>]) -> Vec<(usize, u8, String)> {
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
pub(super) fn is_toc_line(src: &str) -> bool {
    src.trim().eq_ignore_ascii_case("[toc]")
}

/// YAML 单行 `key: value`：第一个后跟空白/行尾的冒号分隔；没有则返回 None
/// （数组项 / 缩进续行由调用方按原样值行展示）。
pub(super) fn front_matter_kv(line: &str) -> Option<(&str, &str)> {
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
pub(super) fn heading_number_map(entries: &[(usize, u8, String)]) -> HashMap<usize, String> {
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
pub(super) fn outline_title(visible: &str) -> String {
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
pub(super) fn image_resize_menu(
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
pub(super) fn body_context_menu(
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
pub(super) fn table_menu_body(menu: PopupMenu, ent: Entity<LiveMarkdownView>) -> PopupMenu {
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
pub(super) fn code_lang_menu_body(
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
pub(super) fn table_block_all_empty(lines: &[Line], block: (usize, usize)) -> bool {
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
pub(super) fn parse_image_line_multi(line: &str) -> Option<Vec<(String, String)>> {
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
pub(super) fn image_body_span(line: &str) -> Option<(&str, usize)> {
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
pub(super) enum CellAlign {
    Left,
    Center,
    Right,
    None,
}

pub(super) fn align_of(cell: &str) -> CellAlign {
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
pub(super) struct TableCellBuild {
    pub(super) col: usize,
    pub(super) plan: RowPlan,
    pub(super) runs: Vec<TextRun>,
    pub(super) content: std::ops::Range<usize>,
    pub(super) align: CellAlign,
    pub(super) active: bool,
    pub(super) caret_vis: Option<usize>,
    pub(super) caret_block_width: Pixels,
    pub(super) caret_block_text: Option<ShapedLine>,
}

/// Measure a table cell's single-line natural width and widest single glyph
/// advance (excluding whitespace), using the same styled runs the editor will
/// paint. Mirrors Winc `Cx::measure_raw`: `(longest_line, widest_atom)`.
pub(super) fn measure_table_cell(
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
pub(super) fn table_fade_overlay(left: bool, strength: f32, bg: Hsla) -> gpui::AnyElement {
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
pub(super) fn table_toolbar(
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
