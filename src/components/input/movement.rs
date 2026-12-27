use gpui::{Context, Point, Window};

use crate::components::input::{
    InputState, MoveDown, MoveEnd, MoveHome, MoveLeft, MovePageDown, MovePageUp, MoveRight,
    MoveToEnd, MoveToNextWord, MoveToPreviousWord, MoveToStart, MoveUp, RopeExt as _,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MoveDirection {
    Up,
    Down,
}

impl InputState {
    /// Called after moving the cursor. Updates preferred_column if we know where the cursor now is.
    pub(crate) fn update_preferred_column(&mut self) {
        let Some(last_layout) = &self.last_layout else {
            self.preferred_column = None;
            return;
        };

        let point = self.text.offset_to_point(self.cursor());
        let Some(line) = last_layout.line(point.row) else {
            self.preferred_column = None;
            return;
        };

        let Some(pos) = line.position_for_index(point.column, last_layout, false) else {
            self.preferred_column = None;
            return;
        };

        self.preferred_column = Some((pos.x, point.column));
    }

    /// Move the cursor to the given offset.
    ///
    /// The offset is the UTF-8 offset.
    ///
    /// Ensure the offset use self.next_boundary or self.previous_boundary to get the correct offset.
    pub(crate) fn move_to(
        &mut self,
        offset: usize,
        direction: Option<MoveDirection>,
        cx: &mut Context<Self>,
    ) {
        let offset = offset.clamp(0, self.text.len());
        // 光标真的挪了位置就收起 hover 卡片。
        //
        // 对照 Zed：`set_selection` 在 `local` 分支里调 `hide_hover(editor, cx)`
        // —— 键盘移动、点击定位、跳转都会经过那里。我们所有移动路径最终都
        // 落到 `move_to`，同一处收口即可。
        //
        // 只判 `offset != cursor`：`MoveLeft` 已在行首、`move_to` 被原样
        // 调用时不该把卡片打掉（那时光标没动，用户的视线也没动）。
        if offset != self.cursor() && self.hover_popover().is_some() {
            self.clear_hover_popover();
            self.cancel_hover_hide();
        }
        self.cursor_line_end_affinity = false;
        self.selected_range = (offset..offset).into();
        self.scroll_to(offset, direction, cx);
        self.pause_blink_cursor(cx);
        self.update_preferred_column();
        cx.notify()
    }

    /// 计算垂直移动 `move_lines` 行后的目标字节偏移（复用 `preferred_column`）。
    ///
    /// 无布局缓存时退化到按逻辑行列计算，保证无窗口单元测试或首帧前也能正确移动。
    fn vertical_move_offset(&self, move_lines: isize) -> Option<usize> {
        if self.mode.is_single_line() {
            return None;
        }
        let offset = self.cursor();
        let was_preferred_column = self.preferred_column;

        let Some(last_layout) = &self.last_layout else {
            let pt = self.text.offset_to_point(offset);
            let max_row = self.text.lines_len().saturating_sub(1);
            let target_row = pt.row.saturating_add_signed(move_lines).min(max_row);
            let target_col = was_preferred_column.map(|(_, c)| c).unwrap_or(pt.column);
            let line_start = self.text.line_start_offset(target_row);
            let max_len = self
                .text
                .line_content_end_offset(target_row)
                .saturating_sub(line_start);
            return Some(
                self.text
                    .clip_offset(line_start + target_col.min(max_len), sum_tree::Bias::Left),
            );
        };

        let mut display_point = self.display_map.offset_to_wrap_display_point(offset);

        // Convert wrap row → display row (skips folded rows), move, then convert back
        let current_display_row = self
            .display_map
            .wrap_row_to_display_row(display_point.row)
            .unwrap_or_else(|| {
                self.display_map
                    .nearest_visible_display_row(display_point.row)
            });
        let max_display_row = self.display_map.display_row_count().saturating_sub(1);
        let target_display_row = current_display_row
            .saturating_add_signed(move_lines)
            .min(max_display_row);
        let target_wrap_row = self
            .display_map
            .display_row_to_wrap_row(target_display_row)
            .unwrap_or(display_point.row);

        display_point.row = target_wrap_row;
        display_point.column = 0;
        let mut new_offset = self.display_map.wrap_display_point_to_offset(display_point);

        if let Some((preferred_x, column)) = was_preferred_column {
            // Get display point again to update local_row.
            let mut next_display_point = self.display_map.offset_to_wrap_display_point(new_offset);
            next_display_point.column = 0;
            let next_point = self
                .display_map
                .wrap_display_point_to_point(next_display_point);
            let line_start_offset = self.text.line_start_offset(next_point.row);

            // If in visible range, prefer to use position to get column.
            if let Some(line) = last_layout.line(next_point.row) {
                if let Some(x) = line.closest_index_for_position(
                    Point {
                        x: preferred_x,
                        y: next_display_point.local_row * last_layout.line_height,
                    },
                    last_layout,
                ) {
                    new_offset = line_start_offset + x;
                }
            } else {
                // Not in visible range, use column directly.
                let max_line_len = self.text.slice_line(next_point.row).len();
                new_offset = line_start_offset + column.min(max_line_len);
            }
        }

        Some(new_offset)
    }

    /// Move the cursor vertically by one line (up or down) while preserving the column if possible.
    ///
    /// move_lines: Number of lines to move vertically (positive for down, negative for up).
    pub(crate) fn move_vertical(
        &mut self,
        move_lines: isize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode.is_single_line() {
            return;
        }
        let was_preferred_column = self.preferred_column;
        let Some(new_offset) = self.vertical_move_offset(move_lines) else {
            return;
        };

        self.pause_blink_cursor(cx);
        let direction = if move_lines < 0 {
            MoveDirection::Up
        } else {
            MoveDirection::Down
        };
        self.move_to(new_offset, Some(direction), cx);
        // Set back the preferred_column
        self.preferred_column = was_preferred_column;
        cx.notify();
    }

    /// 垂直扩展选区（Shift+Up / Shift+Down），保持 `preferred_column` 并自动滚动可见。
    pub(crate) fn select_vertical(&mut self, move_lines: isize, cx: &mut Context<Self>) {
        if self.mode.is_single_line() {
            return;
        }
        if self.preferred_column.is_none() {
            self.update_preferred_column();
        }
        let was_preferred_column = self.preferred_column;
        let Some(new_offset) = self.vertical_move_offset(move_lines) else {
            return;
        };

        self.pause_blink_cursor(cx);
        let direction = if move_lines < 0 {
            MoveDirection::Up
        } else {
            MoveDirection::Down
        };
        self.select_to(new_offset, cx);
        self.preferred_column = was_preferred_column;
        self.scroll_to(new_offset, Some(direction), cx);
        cx.notify();
    }

    pub(crate) fn left(&mut self, _: &MoveLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.pause_blink_cursor(cx);
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor()), None, cx);
        } else {
            self.move_to(self.selected_range.start, None, cx)
        }
    }

    pub(crate) fn right(&mut self, _: &MoveRight, _: &mut Window, cx: &mut Context<Self>) {
        self.pause_blink_cursor(cx);
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), None, cx);
        } else {
            self.move_to(self.selected_range.end, None, cx)
        }
    }

    pub(crate) fn up(&mut self, _action: &MoveUp, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode.is_single_line() {
            return;
        }

        if !self.selected_range.is_empty() {
            self.move_to(
                self.previous_boundary(self.selected_range.start.saturating_sub(1)),
                Some(MoveDirection::Up),
                cx,
            );
        }
        self.pause_blink_cursor(cx);
        self.move_vertical(-1, window, cx);
    }

    pub(crate) fn down(&mut self, _action: &MoveDown, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode.is_single_line() {
            return;
        }

        if !self.selected_range.is_empty() {
            self.move_to(
                self.next_boundary(self.selected_range.end.saturating_sub(1)),
                Some(MoveDirection::Down),
                cx,
            );
        }

        self.pause_blink_cursor(cx);
        self.move_vertical(1, window, cx);
    }

    pub(crate) fn page_up(&mut self, _: &MovePageUp, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode.is_single_line() {
            return;
        }

        let Some(last_layout) = &self.last_layout else {
            return;
        };

        let display_lines = (self.input_bounds.size.height / last_layout.line_height) as isize;
        self.move_vertical(-display_lines, window, cx);
    }

    pub(crate) fn page_down(
        &mut self,
        _: &MovePageDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode.is_single_line() {
            return;
        }

        let Some(last_layout) = &self.last_layout else {
            return;
        };

        let display_lines = (self.input_bounds.size.height / last_layout.line_height) as isize;
        self.move_vertical(display_lines, window, cx);
    }

    pub(crate) fn home(&mut self, _: &MoveHome, _: &mut Window, cx: &mut Context<Self>) {
        self.pause_blink_cursor(cx);
        let offset = self.smart_home_offset();
        self.move_to(offset, Some(MoveDirection::Up), cx);
    }

    /// Zed `indented_line_beginning` 的偏移域移植：软换行可视行首 → 缩进 → 逻辑行首。
    pub(crate) fn smart_home_offset(&self) -> usize {
        if self.mode.is_single_line() {
            return 0;
        }
        let cursor = self.cursor();
        let row = self.text.offset_to_point(cursor).row;
        let logical_start = self.text.line_start_offset(row);
        // 首个非空白（仅空格/Tab；空行回落行首，避免在空白行来回跳）。
        let line = self.text.slice_line(row).to_string();
        let trimmed = line.trim_end_matches(['\n', '\r']);
        let indent_start = if trimmed.trim().is_empty() {
            logical_start
        } else {
            let prefix: usize = trimmed
                .bytes()
                .take_while(|b| *b == b' ' || *b == b'\t')
                .count();
            logical_start + prefix
        };
        // 软换行可视行首（与 `start_of_line` 同算法，但不做两步切换，只取值）。
        let mut visual_start = logical_start;
        if self.soft_wrap && self.mode.is_code_editor() {
            let wrap_point = self.display_map.offset_to_wrap_display_point(cursor);
            if let Some(wline) = self.display_map.lines().get(row)
                && let Some(range) = wline.wrapped_lines.get(wrap_point.local_row)
            {
                visual_start = logical_start + range.start;
            }
        }
        if visual_start > indent_start && cursor != visual_start {
            visual_start
        } else if cursor > indent_start || cursor == logical_start {
            indent_start
        } else {
            logical_start
        }
    }

    pub(crate) fn end(&mut self, _: &MoveEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.pause_blink_cursor(cx);
        let offset = self.end_of_line();
        self.move_to(offset, Some(MoveDirection::Down), cx);
        self.cursor_line_end_affinity = true;
    }

    pub(crate) fn move_to_start(
        &mut self,
        _: &MoveToStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to(0, None, cx);
    }

    pub(crate) fn move_to_end(&mut self, _: &MoveToEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.text.len(), None, cx);
    }

    pub(crate) fn move_to_previous_word(
        &mut self,
        _: &MoveToPreviousWord,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let offset = self.previous_start_of_word();
        self.move_to(offset, None, cx);
    }

    pub(crate) fn move_to_next_word(
        &mut self,
        _: &MoveToNextWord,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let offset = self.next_end_of_word();
        self.move_to(offset, None, cx);
    }
}
