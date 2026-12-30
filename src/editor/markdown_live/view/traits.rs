use super::*;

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
