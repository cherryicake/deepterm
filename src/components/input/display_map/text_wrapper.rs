use std::ops::Range;

use gpui::{
    App, Font, Half, LineFragment, Pixels, Point, ShapedLine, Size, TextAlign, Window, point, px,
    size,
};
use ropey::Rope;
use smallvec::SmallVec;

use crate::components::input::{
    LastLayout, Point as TreeSitterPoint, RopeExt, WhitespaceIndicators,
};

/// A line with soft wrapped lines info.
#[derive(Debug, Clone)]
pub(crate) struct LineItem {
    /// The original line text, without end `\n`.
    line: Rope,
    /// The soft wrapped lines relative byte range (0..line.len) of this line (Include first line).
    ///
    /// Not contains the line end `\n`.
    pub(crate) wrapped_lines: Vec<Range<usize>>,
}

/// 把字节下标收敛成一个可以安全切片的位置：钳进 `[min, len]`，并对齐到
/// UTF-8 字符边界。
///
/// `wrap_line` 的边界来自字体测量，正常情况下总落在字符边界上；但增量更新
/// 一旦让 `self.text` 与 `self.lines` 短暂失同步，越界或落在多字节字符中间
/// 的下标会让 `&line_str[ix..]` 直接 panic —— 而这些下标还会被存进
/// `LineItem::wrapped_lines`，最终在 paint 路径上引爆。
fn clamp_boundary(line: &str, ix: usize, min: usize) -> usize {
    let mut ix = ix.clamp(min, line.len());
    while ix > min && !line.is_char_boundary(ix) {
        ix -= 1;
    }
    ix
}

impl LineItem {
    /// Get the bytes length of this line.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.line.len()
    }

    /// Get number of soft wrapped lines of this line (include the first line).
    #[inline]
    pub(crate) fn lines_len(&self) -> usize {
        self.wrapped_lines.len()
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LongestRow {
    /// The 0-based row index.
    pub row: usize,
    /// The bytes length of the longest line.
    pub len: usize,
}

/// 重新扫描所有行，找到最长行（仅在旧最长行被编辑替换时使用）。
fn recompute_longest(lines: &[LineItem]) -> LongestRow {
    let mut longest = LongestRow::default();
    for (ix, line) in lines.iter().enumerate() {
        if line.len() > longest.len {
            longest = LongestRow {
                row: ix,
                len: line.len(),
            };
        }
    }
    longest
}

/// Used to prepare the text with soft wrap to be get lines to displayed in the Editor.
///
/// After use lines to calculate the scroll size of the Editor.
pub(crate) struct TextWrapper {
    text: Rope,
    /// Total wrapped lines (Inlucde the first line), value is start and end index of the line.
    soft_lines: usize,
    font: Font,
    font_size: Pixels,
    /// If is none, it means the text is not wrapped
    wrap_width: Option<Pixels>,
    /// The longest (row, bytes len) in characters, used to calculate the horizontal scroll width.
    pub(crate) longest_row: LongestRow,
    /// The lines by split \n
    pub(crate) lines: Vec<LineItem>,

    _initialized: bool,
}

impl TextWrapper {
    pub(crate) fn new(font: Font, font_size: Pixels, wrap_width: Option<Pixels>) -> Self {
        Self {
            text: Rope::new(),
            font,
            font_size,
            wrap_width,
            soft_lines: 0,
            longest_row: LongestRow::default(),
            lines: Vec::new(),
            _initialized: false,
        }
    }

    /// Get reference to the rope text.
    #[inline]
    pub(crate) fn text(&self) -> &Rope {
        &self.text
    }

    /// Get the total number of lines including wrapped lines.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.soft_lines
    }

    /// 当前的换行宽度（`None` = 不换行，内部按 `Pixels::MAX` 处理）。
    pub(crate) fn wrap_width(&self) -> Option<Pixels> {
        self.wrap_width
    }

    pub(crate) fn set_wrap_width(&mut self, wrap_width: Option<Pixels>, cx: &mut App) {
        if wrap_width == self.wrap_width {
            return;
        }

        self.wrap_width = wrap_width;
        self.update_all(&self.text.clone(), cx);
    }

    /// 字体或字号真的变化时重排，返回是否发生了重排。
    pub(crate) fn set_font(&mut self, font: Font, font_size: Pixels, cx: &mut App) -> bool {
        if self.font.eq(&font) && self.font_size == font_size {
            return false;
        }

        self.font = font;
        self.font_size = font_size;
        self.update_all(&self.text.clone(), cx);
        true
    }

    pub(crate) fn prepare_if_need(&mut self, text: &Rope, cx: &mut App) -> bool {
        if self._initialized {
            return false;
        }
        self._initialized = true;
        self.update_all(text, cx);
        true
    }

    /// Update the text wrapper and recalculate the wrapped lines.
    ///
    /// If the `text` is the same as the current text, do nothing.
    ///
    /// - `changed_text`: The text [`Rope`] that has changed.
    /// - `range`: The `selected_range` before change.
    /// - `new_text`: The inserted text.
    /// - `force`: Whether to force the update, if false, the update will be skipped if the text is the same.
    /// - `cx`: The application context.
    ///
    /// Returns the buffer row at which the edit begins (the start of the
    /// affected `lines` range), so callers can rebuild downstream derived
    /// data (e.g. `WrapMap`'s prefix-sum cache) incrementally from there.
    pub(crate) fn update(
        &mut self,
        changed_text: &Rope,
        range: &Range<usize>,
        new_text: &Rope,
        cx: &mut App,
    ) -> usize {
        let mut line_wrapper = cx
            .text_system()
            .line_wrapper(self.font.clone(), self.font_size);
        self._update(
            changed_text,
            range,
            new_text,
            &mut |line_str, wrap_width| {
                line_wrapper
                    .wrap_line(
                        &[LineFragment::text(line_str)],
                        wrap_width,
                        gpui::IndentAdjustment::SameIndent,
                    )
                    .collect()
            },
        )
    }

    fn _update<F>(
        &mut self,
        changed_text: &Rope,
        range: &Range<usize>,
        new_text: &Rope,
        wrap_line: &mut F,
    ) -> usize
    where
        F: FnMut(&str, Pixels) -> Vec<gpui::Boundary>,
    {
        // Remove the old changed lines.
        let start_row = self.text.offset_to_point(range.start).row;
        let start_row = start_row.min(self.lines.len().saturating_sub(1));
        let end_row = self.text.offset_to_point(range.end).row;
        let end_row = end_row.min(self.lines.len().saturating_sub(1));

        let new_start_row = changed_text.offset_to_point(range.start).row;
        let new_end_row = changed_text
            .offset_to_point(range.start + new_text.len())
            .row;

        // 只替换受这次编辑影响的行。`new_start_row` 是插入点所在的新行，
        // `new_end_row` 覆盖插入/删除后仍属于同一段的行（含尾部空行）。
        // 之前多行编辑会重排到文档末尾，在长文件里一次回车就是 O(尾部)。
        let rows_range = start_row..=end_row;
        let new_range = changed_text.line_start_offset(new_start_row)
            ..changed_text.line_end_offset(new_end_row);

        let old_longest = self.longest_row;
        let longest_row_in_replaced = old_longest.row >= start_row && old_longest.row <= end_row;
        let removed_rows = if self.lines.is_empty() {
            0
        } else {
            end_row - start_row + 1
        };
        let removed_soft: usize = if self.lines.is_empty() {
            0
        } else {
            self.lines[rows_range.clone()]
                .iter()
                .map(|line| line.lines_len())
                .sum()
        };

        let mut new_lines = vec![];
        let wrap_width = self.wrap_width;

        // line not contains `\n`.
        for line in Rope::from(changed_text.slice(new_range)).iter_lines() {
            let line_str = line.to_string();
            let mut wrapped_lines = vec![];
            let mut prev_boundary_ix = 0;

            // If wrap_width is Pixels::MAX, skip wrapping to disable word wrap
            if let Some(wrap_width) = wrap_width {
                // Here only have wrapped line, if there is no wrap meet, the `line_wraps` result will empty.
                for boundary in wrap_line(&line_str, wrap_width) {
                    let ix = clamp_boundary(&line_str, boundary.ix, prev_boundary_ix);
                    if ix > prev_boundary_ix {
                        wrapped_lines.push(prev_boundary_ix..ix);
                        prev_boundary_ix = ix;
                    }
                }
            }

            prev_boundary_ix = clamp_boundary(&line_str, prev_boundary_ix, 0);

            // Reset of the line
            if prev_boundary_ix < line_str.len() || prev_boundary_ix == 0 {
                wrapped_lines.push(prev_boundary_ix..line_str.len());
            }

            new_lines.push(LineItem {
                line: Rope::from(line),
                wrapped_lines,
            });
        }

        let added_soft: usize = new_lines.iter().map(|line| line.lines_len()).sum();
        let inserted_rows = new_lines.len();
        let new_longest_in_replaced = new_lines
            .iter()
            .enumerate()
            .max_by_key(|(_, line)| line.len())
            .map(|(ix, line)| (start_row + ix, line.len()));

        if self.lines.is_empty() {
            self.lines = new_lines;
            self.soft_lines = added_soft;
        } else {
            self.lines.splice(rows_range, new_lines);
            self.soft_lines = self.soft_lines.saturating_sub(removed_soft) + added_soft;
        }

        self.text = changed_text.clone();

        if longest_row_in_replaced {
            // 旧最长行被替换：新的全局最长可能在被替换区间之外（之前没重排
            // 的部分），保守重扫一次。只在“恰好编辑到最长行”时发生。
            self.longest_row = recompute_longest(&self.lines);
        } else {
            let mut row = old_longest.row;
            if row > end_row {
                let shift = inserted_rows as isize - removed_rows as isize;
                row = (row as isize + shift).max(0) as usize;
            }
            let mut len = old_longest.len;
            if let Some((new_row, new_len)) = new_longest_in_replaced
                && new_len > len
            {
                row = new_row;
                len = new_len;
            }
            self.longest_row = LongestRow { row, len };
        }
        start_row
    }

    /// Update the text wrapper and recalculate the wrapped lines.
    ///
    /// If the `text` is the same as the current text, do nothing.
    pub(crate) fn update_all(&mut self, text: &Rope, cx: &mut App) {
        // `range` 是**旧文本**里被替换的区间；用新文本长度会让缩短后的
        // 全量重排只覆盖前几行，旧尾部残留。
        let old_len = self.text.len();
        self.update(text, &(0..old_len), text, cx);
    }

    /// Return display point (with soft wrap) from the given byte offset in the text.
    ///
    /// Panics if the `offset` is out of bounds.
    pub(crate) fn offset_to_display_point(&self, offset: usize) -> WrapDisplayPoint {
        let row = self.text.offset_to_point(offset).row;
        let start = self.text.line_start_offset(row);

        let wrapped_row = self
            .lines
            .iter()
            .take(row)
            .map(|l| l.lines_len())
            .sum::<usize>();

        // `self.text` 与 `self.lines` 在增量更新时序错开时会短暂不一致，
        // 直接下标会 panic；宁可返回退化的显示点。
        let Some(line) = self.lines.get(row) else {
            return WrapDisplayPoint::new(wrapped_row, 0, 0);
        };

        let local_offset = offset.saturating_sub(start);
        for (ix, range) in line.wrapped_lines.iter().enumerate() {
            if range.contains(&local_offset) {
                return WrapDisplayPoint::new(
                    wrapped_row + ix,
                    ix,
                    local_offset.saturating_sub(range.start),
                );
            }
        }

        // Otherwise return the eof of the line.
        let last_range = line.wrapped_lines.last().unwrap_or(&(0..0));
        let ix = line.lines_len().saturating_sub(1);
        WrapDisplayPoint::new(wrapped_row + ix, ix, last_range.len())
    }

    /// Return byte offset in the text from the given display point (with soft wrap).
    ///
    /// Panics if the `point.row` is out of bounds.
    pub(crate) fn display_point_to_offset(&self, point: WrapDisplayPoint) -> usize {
        let mut wrapped_row = 0;
        for (row, line) in self.lines.iter().enumerate() {
            if wrapped_row + line.lines_len() > point.row {
                let line_start = self.text.line_start_offset(row);
                let local_row = point.row.saturating_sub(wrapped_row);
                if let Some(range) = line.wrapped_lines.get(local_row) {
                    return line_start + (range.start + point.column).min(range.end);
                } else {
                    // If not found, return the end of the line.
                    return line_start + line.len();
                }
            }

            wrapped_row += line.lines_len();
        }

        self.text.len()
    }

    pub(crate) fn display_point_to_point(&self, point: WrapDisplayPoint) -> TreeSitterPoint {
        let offset = self.display_point_to_offset(point);
        self.text.offset_to_point(offset)
    }
}

/// A display point within the soft-wrapped text.
///
/// This represents a position in the text after soft-wrapping,
/// with an additional `local_row` field tracking the wrap line
/// within the original buffer line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WrapDisplayPoint {
    /// The 0-based soft wrapped row index in the text.
    pub row: usize,
    /// The 0-based row index in local line (include first line).
    ///
    /// This value only valid when return from [`TextWrapper::offset_to_display_point`], otherwise it will be ignored.
    pub local_row: usize,
    /// The 0-based column byte index in the display line (with soft wrap).
    pub column: usize,
}

impl WrapDisplayPoint {
    pub fn new(row: usize, local_row: usize, column: usize) -> Self {
        Self {
            row,
            local_row,
            column,
        }
    }
}

/// 一段插入在 shaped line 里的虚拟文本（LSP Inlay Hint）。
#[derive(Clone, Debug)]
pub(crate) struct InlaySplice {
    /// 该视觉行内的 buffer 字节偏移（hint 插在这个位置**之前**）。
    pub(crate) at: usize,
    /// hint 文本的 UTF-8 字节长度（已计入 shaped line 的 `text`）。
    pub(crate) len: usize,
}

/// 一个视觉行与 buffer 文本的映射。
///
/// 未插 hint 时 `buffer_len == shaped.len`、`splices` 为空，映射是恒等的；
/// 插入 hint 后 shaped line 比 buffer 片段长，所有「buffer 偏移 ↔ 像素/显示
/// 偏移」的换算都必须经过这里，否则光标/选区会被 hint 文本带偏。
#[derive(Clone, Debug, Default)]
pub(crate) struct LineSegment {
    /// 该视觉行对应的 buffer 字节长度（不含 hint 文本）。
    pub(crate) buffer_len: usize,
    /// 该视觉行 buffer 末字符的 UTF-8 字节数（软换行边界修正用）。
    pub(crate) last_char_len: usize,
    /// 按 `at` 升序的 hint 插槽。
    pub(crate) splices: SmallVec<[InlaySplice; 2]>,
}

impl LineSegment {
    pub(crate) fn identity(buffer_len: usize, last_char_len: usize) -> Self {
        Self {
            buffer_len,
            last_char_len,
            splices: SmallVec::new(),
        }
    }

    /// buffer 偏移（段内）→ shaped line 的显示字节偏移。
    ///
    /// 位于 hint 锚点时映射到 hint **之前**：光标/选区停在锚点，hint 始终在
    /// 光标右侧（与 VSCode / Neovim 的 virtual text 行为一致）。
    pub(crate) fn display_index(&self, buffer_index: usize) -> usize {
        let buffer_index = buffer_index.min(self.buffer_len);
        self.splices
            .iter()
            .take_while(|s| s.at < buffer_index)
            .map(|s| s.len)
            .sum::<usize>()
            + buffer_index
    }

    /// shaped line 的显示字节偏移 → buffer 偏移（段内）。
    ///
    /// 落在 hint 文本内部时吸附到 hint 锚点：虚拟文本不产生光标停靠点。
    pub(crate) fn buffer_index(&self, display_index: usize) -> usize {
        let mut shift = 0;
        for splice in &self.splices {
            let start = splice.at + shift;
            if display_index < start {
                break;
            }
            if display_index < start + splice.len {
                return splice.at;
            }
            shift += splice.len;
        }
        display_index.saturating_sub(shift).min(self.buffer_len)
    }

    /// 显示偏移是否落在某段 hint 文本内部（空白指示器要跳过这些空格）。
    pub(crate) fn is_hint_text(&self, display_index: usize) -> bool {
        let mut shift = 0;
        for splice in &self.splices {
            let start = splice.at + shift;
            if display_index < start {
                return false;
            }
            if display_index < start + splice.len {
                return true;
            }
            shift += splice.len;
        }
        false
    }
}

/// The layout info of a line with soft wrapped lines.
pub(crate) struct LineLayout {
    /// Total bytes length of this line.
    len: usize,
    /// The soft wrapped lines of this line (Include the first line).
    pub(crate) wrapped_lines: SmallVec<[ShapedLine; 1]>,
    /// 每个视觉行与 buffer 的映射，与 `wrapped_lines` 平行。
    segments: SmallVec<[LineSegment; 1]>,
    pub(crate) longest_width: Pixels,
    pub(crate) whitespace_indicators: Option<WhitespaceIndicators>,
    /// Whitespace indicators: (line_index, x_position, is_tab)
    pub(crate) whitespace_chars: Vec<(usize, Pixels, bool)>,
}

impl LineLayout {
    pub(crate) fn new() -> Self {
        Self {
            len: 0,
            longest_width: px(0.),
            wrapped_lines: SmallVec::new(),
            segments: SmallVec::new(),
            whitespace_chars: Vec::new(),
            whitespace_indicators: None,
        }
    }

    pub(crate) fn lines(self, wrapped_lines: SmallVec<[ShapedLine; 1]>) -> Self {
        let segments = wrapped_lines
            .iter()
            .map(|line| {
                let last_char_len = line
                    .text
                    .chars()
                    .next_back()
                    .map(char::len_utf8)
                    .unwrap_or(0);
                LineSegment::identity(line.len, last_char_len)
            })
            .collect::<SmallVec<[LineSegment; 1]>>();
        self.with_segments(wrapped_lines, segments)
    }

    /// 用带 hint 插槽的视觉行构造。
    pub(crate) fn lines_with_segments(
        self,
        wrapped_lines: SmallVec<[ShapedLine; 1]>,
        segments: SmallVec<[LineSegment; 1]>,
    ) -> Self {
        debug_assert_eq!(wrapped_lines.len(), segments.len());
        self.with_segments(wrapped_lines, segments)
    }

    fn with_segments(
        mut self,
        wrapped_lines: SmallVec<[ShapedLine; 1]>,
        segments: SmallVec<[LineSegment; 1]>,
    ) -> Self {
        self.len = segments.iter().map(|s| s.buffer_len).sum();
        let width = wrapped_lines
            .iter()
            .map(|l| l.width)
            .max()
            .unwrap_or_default();
        self.longest_width = width;
        self.wrapped_lines = wrapped_lines;
        self.segments = segments;
        self
    }

    pub(crate) fn with_whitespaces(mut self, indicators: Option<WhitespaceIndicators>) -> Self {
        self.whitespace_indicators = indicators;
        let Some(indicators) = self.whitespace_indicators.as_ref() else {
            return self;
        };

        let space_indicator_offset = indicators.space.width.half();

        for (line_index, wrapped_line) in self.wrapped_lines.iter().enumerate() {
            let segment = &self.segments[line_index];
            for (relative_offset, c) in wrapped_line.text.char_indices() {
                // hint 文本里的空格/制表符不是 buffer 内容，不画空白点。
                if segment.is_hint_text(relative_offset) {
                    continue;
                }
                if matches!(c, ' ' | '\t') {
                    let is_tab = c == '\t';
                    let start_x = wrapped_line.x_for_index(relative_offset);
                    let end_x = wrapped_line.x_for_index(relative_offset + c.len_utf8());
                    // Center the indicator in the actual character's space
                    let x_position = if c == ' ' {
                        (start_x + end_x).half() - space_indicator_offset
                    } else {
                        start_x
                    };

                    self.whitespace_chars.push((line_index, x_position, is_tab));
                }
            }
        }
        self
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// 该行的第 `ix` 个视觉行的映射。
    #[inline]
    fn segment(&self, ix: usize) -> &LineSegment {
        &self.segments[ix]
    }

    /// Get the position (x, y) for the given index in this line layout.
    ///
    /// - The `offset` is a local byte index in this line layout.
    /// - When `line_end_affinity` is true, an offset at a soft wrap boundary is placed at
    ///   the end of the current visual line rather than the start of the next one.
    /// - The return value is relative to the top-left corner of this line layout, start from (0, 0)
    pub(crate) fn position_for_index(
        &self,
        offset: usize,
        last_layout: &LastLayout,
        line_end_affinity: bool,
    ) -> Option<Point<Pixels>> {
        let mut acc_len = 0;
        let mut offset_y = px(0.);

        let x_offset = last_layout.alignment_offset(self.longest_width);

        for (i, line) in self.wrapped_lines.iter().enumerate() {
            let segment = self.segment(i);
            let is_last = i + 1 == self.wrapped_lines.len();

            let matches = if is_last || line_end_affinity {
                // Inclusive: cursor can sit at end of this visual line.
                offset >= acc_len && offset <= acc_len + segment.buffer_len
            } else {
                // Exclusive: boundary offset belongs to the next visual line.
                offset >= acc_len && offset < acc_len + segment.buffer_len
            };

            if matches {
                let local = offset.saturating_sub(acc_len);
                let x = line.x_for_index(segment.display_index(local)) + x_offset;
                return Some(point(x, offset_y));
            }

            acc_len += segment.buffer_len;
            offset_y += last_layout.line_height;
        }

        None
    }

    /// Get the closest index for the given x in this line layout.
    pub(crate) fn closest_index_for_x(&self, x: Pixels, last_layout: &LastLayout) -> usize {
        let mut acc_len = 0;
        let x_offset = last_layout.alignment_offset(self.longest_width);
        let x = x - x_offset;

        for (i, line) in self.wrapped_lines.iter().enumerate() {
            let segment = self.segment(i);
            let is_last = i + 1 == self.wrapped_lines.len();
            if x <= line.width {
                let mut ix = segment.buffer_index(line.closest_index_for_x(x));
                if !is_last && ix == segment.buffer_len {
                    // For soft wrap line, we can't put the cursor at the end of the line.
                    ix = ix.saturating_sub(segment.last_char_len);
                }

                return acc_len + ix;
            }
            acc_len += segment.buffer_len;
        }

        acc_len
    }

    /// Get the index for the given position (x, y) in this line layout.
    ///
    /// The `pos` is relative to the top-left corner of this line layout, start from (0, 0)
    /// The return value is a local byte index in this line layout, start from 0.
    pub(crate) fn closest_index_for_position(
        &self,
        pos: Point<Pixels>,
        last_layout: &LastLayout,
    ) -> Option<usize> {
        let mut offset = 0;
        let mut line_top = px(0.);
        let x_offset = last_layout.alignment_offset(self.longest_width);
        for (i, line) in self.wrapped_lines.iter().enumerate() {
            let segment = self.segment(i);
            let is_last = i + 1 == self.wrapped_lines.len();
            let line_bottom = line_top + last_layout.line_height;
            if pos.y >= line_top && pos.y < line_bottom {
                let mut ix = segment.buffer_index(line.closest_index_for_x(pos.x - x_offset));
                if !is_last && ix == segment.buffer_len {
                    // For soft wrap line, we can't put the cursor at the end of the line.
                    ix = ix.saturating_sub(segment.last_char_len);
                }
                return Some(offset + ix);
            }

            offset += segment.buffer_len;
            line_top = line_bottom;
        }

        None
    }

    pub(crate) fn index_for_position(
        &self,
        pos: Point<Pixels>,
        last_layout: &LastLayout,
    ) -> Option<usize> {
        let mut offset = 0;
        let mut line_top = px(0.);
        let x_offset = last_layout.alignment_offset(self.longest_width);
        for (i, line) in self.wrapped_lines.iter().enumerate() {
            let segment = self.segment(i);
            let line_bottom = line_top + last_layout.line_height;
            if pos.y >= line_top && pos.y < line_bottom {
                let ix = segment.buffer_index(line.index_for_x(pos.x - x_offset)?);
                return Some(offset + ix);
            }

            offset += segment.buffer_len;
            line_top = line_bottom;
        }

        None
    }

    pub(crate) fn size(&self, line_height: Pixels) -> Size<Pixels> {
        size(self.longest_width, self.wrapped_lines.len() * line_height)
    }

    pub(crate) fn paint(
        &self,
        pos: Point<Pixels>,
        line_height: Pixels,
        text_align: TextAlign,
        align_width: Option<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        for (ix, line) in self.wrapped_lines.iter().enumerate() {
            _ = line.paint(
                pos + point(px(0.), ix * line_height),
                line_height,
                text_align,
                align_width,
                window,
                cx,
            );
        }

        // Paint whitespace indicators
        if let Some(indicators) = self.whitespace_indicators.as_ref() {
            for (line_index, x_position, is_tab) in &self.whitespace_chars {
                let invisible = if *is_tab {
                    indicators.tab.clone()
                } else {
                    indicators.space.clone()
                };

                let origin = point(
                    pos.x + *x_position,
                    pos.y + *line_index as f32 * line_height,
                );

                _ = invisible.paint(origin, line_height, text_align, align_width, window, cx);
            }
        }
    }
}

#[cfg(test)]
// 测试里大量「单元素 range 数组」喂给接收 `&[Range<T>]` 的 API（折行区间、
// 折叠区间），单个元素是刻意的边界用例，不是漏写。
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;
    use gpui::{Boundary, FontFeatures, FontStyle, FontWeight, px};

    #[test]
    fn test_update() {
        let font = gpui::Font {
            family: "Arial".into(),
            weight: FontWeight::default(),
            style: FontStyle::Normal,
            features: FontFeatures::default(),
            fallbacks: None,
        };

        let mut wrapper = TextWrapper::new(font, px(14.), None);
        let mut text = Rope::from(
            "Hello, 世界!\r\nThis is second line.\nThis is third line.\n这里是第 4 行。",
        );

        fn fake_wrap_line(_line: &str, _wrap_width: Pixels) -> Vec<Boundary> {
            vec![]
        }

        #[track_caller]
        fn assert_wrapper_lines(text: &Rope, wrapper: &TextWrapper, expected_lines: &[&[&str]]) {
            let mut actual_lines = vec![];
            let mut offset = 0;
            for line in wrapper.lines.iter() {
                actual_lines.push(
                    line.wrapped_lines
                        .iter()
                        .map(|range| text.slice(offset + range.start..offset + range.end))
                        .collect::<Vec<_>>(),
                );
                // +1 \n
                offset += line.len() + 1;
            }
            assert_eq!(actual_lines, expected_lines);
        }

        wrapper._update(&text, &(0..text.len()), &text, &mut fake_wrap_line);
        assert_eq!(wrapper.lines.len(), 4);
        assert_wrapper_lines(
            &text,
            &wrapper,
            &[
                &["Hello, 世界!\r"],
                &["This is second line."],
                &["This is third line."],
                &["这里是第 4 行。"],
            ],
        );

        // Add a new text to end
        let range = text.len()..text.len();
        let new_text = "New text";
        text.replace(range.clone(), new_text);
        wrapper._update(&text, &range, &Rope::from(new_text), &mut fake_wrap_line);
        assert_eq!(
            text.to_string(),
            "Hello, 世界!\r\nThis is second line.\nThis is third line.\n这里是第 4 行。New text"
        );
        assert_eq!(wrapper.lines.len(), 4);
        assert_eq!(wrapper.lines.len(), 4);
        assert_wrapper_lines(
            &text,
            &wrapper,
            &[
                &["Hello, 世界!\r"],
                &["This is second line."],
                &["This is third line."],
                &["这里是第 4 行。New text"],
            ],
        );

        // Replace first line `Hello` to `AAA`
        let range = 0..5;
        let new_text = "AAA";
        text.replace(range.clone(), new_text);
        wrapper._update(&text, &range, &Rope::from(new_text), &mut fake_wrap_line);
        assert_eq!(
            text.to_string(),
            "AAA, 世界!\r\nThis is second line.\nThis is third line.\n这里是第 4 行。New text"
        );
        assert_eq!(wrapper.lines.len(), 4);
        assert_wrapper_lines(
            &text,
            &wrapper,
            &[
                &["AAA, 世界!\r"],
                &["This is second line."],
                &["This is third line."],
                &["这里是第 4 行。New text"],
            ],
        );

        // Remove the second line
        let start_offset = text.line_start_offset(1);
        let end_offset = text.line_end_offset(1);
        let range = start_offset..end_offset + 1;
        text.replace(range.clone(), "");
        wrapper._update(&text, &range, &Rope::from(""), &mut fake_wrap_line);
        assert_eq!(
            text.to_string(),
            "AAA, 世界!\r\nThis is third line.\n这里是第 4 行。New text"
        );
        assert_eq!(wrapper.lines.len(), 3);
        assert_wrapper_lines(
            &text,
            &wrapper,
            &[
                &["AAA, 世界!\r"],
                &["This is third line."],
                &["这里是第 4 行。New text"],
            ],
        );

        // Replace the first 2 lines to "This is a new line."
        let range = text.line_start_offset(0)..text.line_end_offset(1) + 1;
        let new_text = "This is a new line.\nThis is new line 2.\n";
        text.replace(range.clone(), new_text);
        wrapper._update(&text, &range, &Rope::from(new_text), &mut fake_wrap_line);
        assert_eq!(
            text.to_string(),
            "This is a new line.\nThis is new line 2.\n这里是第 4 行。New text"
        );
        assert_eq!(wrapper.lines.len(), 3);
        assert_wrapper_lines(
            &text,
            &wrapper,
            &[
                &["This is a new line."],
                &["This is new line 2."],
                &["这里是第 4 行。New text"],
            ],
        );

        // Add a new line at the end
        let range = text.len()..text.len();
        let new_text = "\nThis is a new line at the end.";
        text.replace(range.clone(), new_text);
        wrapper._update(&text, &range, &Rope::from(new_text), &mut fake_wrap_line);
        assert_eq!(
            text.to_string(),
            "This is a new line.\nThis is new line 2.\n这里是第 4 行。New text\nThis is a new line at the end."
        );
        assert_eq!(wrapper.lines.len(), 4);
        assert_wrapper_lines(
            &text,
            &wrapper,
            &[
                &["This is a new line."],
                &["This is new line 2."],
                &["这里是第 4 行。New text"],
                &["This is a new line at the end."],
            ],
        );

        // Add a new line at the beginning
        let range = 0..0;
        let new_text = "This is a new line at the beginning.\n";
        text.replace(range.clone(), new_text);
        wrapper._update(&text, &range, &Rope::from(new_text), &mut fake_wrap_line);
        assert_eq!(
            text.to_string(),
            "This is a new line at the beginning.\nThis is a new line.\nThis is new line 2.\n这里是第 4 行。New text\nThis is a new line at the end."
        );
        assert_eq!(wrapper.lines.len(), 5);
        assert_wrapper_lines(
            &text,
            &wrapper,
            &[
                &["This is a new line at the beginning."],
                &["This is a new line."],
                &["This is new line 2."],
                &["这里是第 4 行。New text"],
                &["This is a new line at the end."],
            ],
        );

        // Remove all to at least one line in `lines`.
        let range = 0..text.len();
        let new_text = "";
        text.replace(range.clone(), new_text);
        wrapper._update(&text, &range, &Rope::from(new_text), &mut fake_wrap_line);
        assert_eq!(text.to_string(), "");
        assert_eq!(wrapper.lines.len(), 1);
        assert_eq!(wrapper.lines[0].wrapped_lines, vec![0..0]);

        // Test update_all
        let range = 0..text.len();
        let new_text = "This is a full text.\nThis is a second line.";
        text.replace(range.clone(), new_text);
        wrapper._update(&text, &range, &text, &mut fake_wrap_line);
        assert_eq!(
            text.to_string(),
            "This is a full text.\nThis is a second line."
        );
        assert_eq!(wrapper.lines.len(), 2);
    }

    #[test]
    fn test_offset_to_display_point() {
        let font = gpui::Font {
            family: "Arial".into(),
            weight: FontWeight::default(),
            style: FontStyle::Normal,
            features: FontFeatures::default(),
            fallbacks: None,
        };

        let mut wrapper = TextWrapper::new(font, px(14.), None);
        wrapper.text = Rope::from(
            "Hello, 世界!\r\nThis is second line.\nThis is third line.\n这里是第 4 行。",
        );
        wrapper.lines = vec![
            // range: 0..15
            LineItem {
                line: Rope::from("Hello, 世界!\r"),
                wrapped_lines: vec![0..15],
            },
            // range: 16..36
            LineItem {
                line: Rope::from("This is second line."),
                wrapped_lines: vec![0..10, 10..20],
            },
            // range: 37..56
            LineItem {
                line: Rope::from("This is third line."),
                wrapped_lines: vec![0..9, 9..15, 15..20],
            },
            // range: 57..79
            LineItem {
                line: Rope::from("这里是第 4 行。"),
                wrapped_lines: vec![0..22],
            },
        ];

        assert_eq!(
            wrapper.offset_to_display_point(12),
            WrapDisplayPoint::new(0, 0, 12)
        );
        assert_eq!(
            wrapper.offset_to_display_point(15),
            WrapDisplayPoint::new(0, 0, 15)
        );

        assert_eq!(
            wrapper.offset_to_display_point(16),
            WrapDisplayPoint::new(1, 0, 0)
        );
        assert_eq!(
            wrapper.offset_to_display_point(21),
            WrapDisplayPoint::new(1, 0, 5)
        );
        assert_eq!(
            wrapper.offset_to_display_point(27),
            WrapDisplayPoint::new(2, 1, 1)
        );
        assert_eq!(
            wrapper.offset_to_display_point(37),
            WrapDisplayPoint::new(3, 0, 0)
        );
        assert_eq!(
            wrapper.offset_to_display_point(54),
            WrapDisplayPoint::new(5, 2, 2)
        );
        assert_eq!(
            wrapper.offset_to_display_point(59),
            WrapDisplayPoint::new(6, 0, 2)
        );

        assert_eq!(
            wrapper.display_point_to_offset(WrapDisplayPoint::new(6, 0, 2)),
            59
        );
        assert_eq!(
            wrapper.display_point_to_offset(WrapDisplayPoint::new(5, 2, 2)),
            54
        );
        assert_eq!(
            wrapper.display_point_to_offset(WrapDisplayPoint::new(3, 0, 0)),
            37
        );
        assert_eq!(
            wrapper.display_point_to_offset(WrapDisplayPoint::new(2, 1, 1)),
            27
        );
        assert_eq!(
            wrapper.display_point_to_offset(WrapDisplayPoint::new(1, 0, 5)),
            21
        );
        assert_eq!(
            wrapper.display_point_to_offset(WrapDisplayPoint::new(1, 0, 0)),
            16
        );
        assert_eq!(
            wrapper.display_point_to_offset(WrapDisplayPoint::new(0, 0, 15)),
            15
        );
    }

    /// 单行编辑只重排受影响行，不再把文档尾部全部送给 `wrap_line`。
    #[test]
    fn single_line_edit_does_not_rewrap_tail() {
        let font = gpui::font("Arial");
        let mut wrapper = TextWrapper::new(font, px(14.), Some(px(200.)));
        let text: String = (0..10_000).map(|i| format!("line {i}\n")).collect();
        let rope = Rope::from(text);
        let mut fake_wrap_line = |_: &str, _: Pixels| Vec::new();
        wrapper._update(&rope, &(0..rope.len()), &rope, &mut fake_wrap_line);

        let mut calls = 0usize;
        let mut counting_wrap = |_: &str, _: Pixels| {
            calls += 1;
            Vec::new()
        };
        let mut edited = rope.clone();
        edited.insert(0, "x");
        wrapper._update(&edited, &(0..0), &Rope::from("x"), &mut counting_wrap);

        assert!(
            calls <= 2,
            "单行编辑不应重排文档尾部，实际调用 wrap_line {calls} 次"
        );
    }

    #[gpui::test]
    fn update_all_shortening_drops_stale_tail(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let mut wrapper = TextWrapper::new(gpui::font("Arial"), px(14.), None);
            let long = Rope::from("a\nb\nc\nd");
            wrapper.update_all(&long, cx);
            assert_eq!(wrapper.lines.len(), 4);

            let short = Rope::from("x");
            wrapper.update_all(&short, cx);
            assert_eq!(wrapper.lines.len(), 1);
            assert_eq!(wrapper.lines[0].line.to_string(), "x");
            assert_eq!(wrapper.soft_lines, 1);
            assert_eq!(wrapper.text.to_string(), "x");
        });
    }

    /// 增量 splice 与全量重排必须得到相同的行表、软换行数和最长行。
    #[test]
    fn incremental_update_matches_full_rebuild() {
        fn apply_edit(
            incr: &mut TextWrapper,
            full: &mut TextWrapper,
            text: &mut Rope,
            range: Range<usize>,
            new: &str,
        ) {
            let new_rope = Rope::from(new);
            let full_range = 0..full.text.len();
            text.replace(range.clone(), new);
            let mut fake_wrap_line = |_: &str, _: gpui::Pixels| Vec::new();
            incr._update(text, &range, &new_rope, &mut fake_wrap_line);
            full._update(text, &full_range, text, &mut fake_wrap_line);

            assert_eq!(
                incr.lines.len(),
                full.lines.len(),
                "line count diverged after edit {range:?} -> {new:?}"
            );
            assert_eq!(
                incr.soft_lines, full.soft_lines,
                "soft line count diverged after edit {range:?} -> {new:?}"
            );
            assert_eq!(
                incr.longest_row.row, full.longest_row.row,
                "longest row index diverged after edit {range:?} -> {new:?}"
            );
            assert_eq!(
                incr.longest_row.len, full.longest_row.len,
                "longest row length diverged after edit {range:?} -> {new:?}"
            );
            for (left, right) in incr.lines.iter().zip(full.lines.iter()) {
                assert_eq!(
                    left.line.to_string(),
                    right.line.to_string(),
                    "line text diverged after edit {range:?} -> {new:?}"
                );
                assert_eq!(
                    left.wrapped_lines, right.wrapped_lines,
                    "wrapped ranges diverged after edit {range:?} -> {new:?}"
                );
            }
        }

        let font = gpui::font("Arial");
        let mut incr = TextWrapper::new(font.clone(), px(14.), None);
        let mut full = TextWrapper::new(font, px(14.), None);
        let mut text = Rope::from("alpha\nbeta\ngamma\ndelta\nepsilon");

        let mut fake_wrap_line = |_: &str, _: gpui::Pixels| Vec::new();
        incr._update(&text, &(0..text.len()), &text, &mut fake_wrap_line);
        full._update(&text, &(0..text.len()), &text, &mut fake_wrap_line);

        // 行内插入、顶部插入、尾部追加、唯一最长行被替换、跨行替换、整段删除。
        apply_edit(&mut incr, &mut full, &mut text, 6..6, "x");
        let len = text.len();
        apply_edit(&mut incr, &mut full, &mut text, 0..0, "prefix\n");
        apply_edit(&mut incr, &mut full, &mut text, len..len, "\nend");
        let row = text.line_start_offset(2)..text.line_end_offset(2);
        apply_edit(&mut incr, &mut full, &mut text, row, "X");
        apply_edit(&mut incr, &mut full, &mut text, 3..8, "yz\nw");
        let first_line = 0..text.line_start_offset(1);
        apply_edit(&mut incr, &mut full, &mut text, first_line, "ré\n");
        let all = 0..text.len();
        apply_edit(&mut incr, &mut full, &mut text, all, "");
    }

    #[test]
    fn line_segment_maps_buffer_and_display_indices() {
        // 文本 `let x = 1`；在 `x` 之后（offset 5）插入 `: i32`。
        let segment = LineSegment {
            buffer_len: 9,
            last_char_len: 1,
            splices: smallvec::smallvec![InlaySplice { at: 5, len: 5 }],
        };

        // 锚点处的光标停在 hint 之前；锚点之后的字符整体右移 hint 宽度。
        assert_eq!(segment.display_index(5), 5);
        assert_eq!(segment.display_index(6), 11);
        assert_eq!(segment.display_index(9), 14);

        // hint 内部任意显示位置都吸附回锚点：虚拟文本不产生光标停靠点。
        assert_eq!(segment.buffer_index(5), 5);
        assert_eq!(segment.buffer_index(9), 5);
        assert_eq!(segment.buffer_index(10), 5);
        assert_eq!(segment.buffer_index(11), 6);

        assert!(segment.is_hint_text(5));
        assert!(segment.is_hint_text(9));
        assert!(!segment.is_hint_text(4));
        assert!(!segment.is_hint_text(10));
    }

    #[test]
    fn line_segment_keeps_same_offset_hints_in_order_and_cursor_before_them() {
        let segment = LineSegment {
            buffer_len: 3,
            last_char_len: 1,
            splices: smallvec::smallvec![
                InlaySplice { at: 1, len: 2 },
                InlaySplice { at: 1, len: 3 },
            ],
        };

        // 同一锚点的多个 hint 按插入顺序累加。
        assert_eq!(segment.display_index(1), 1);
        assert_eq!(segment.display_index(2), 7);
        assert_eq!(segment.buffer_index(2), 1);
        assert_eq!(segment.buffer_index(5), 1);
        assert_eq!(segment.buffer_index(6), 1);
        assert_eq!(segment.buffer_index(7), 2);

        // 行尾锚点的 hint 在光标右侧，不把光标推进行尾之外。
        let end_hint = LineSegment {
            buffer_len: 3,
            last_char_len: 1,
            splices: smallvec::smallvec![InlaySplice { at: 3, len: 4 }],
        };
        assert_eq!(end_hint.display_index(3), 3);
        assert_eq!(end_hint.buffer_index(4), 3);
        assert!(end_hint.is_hint_text(3));
    }
}
