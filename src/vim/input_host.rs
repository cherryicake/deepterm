//! `InputState`（代码编辑器 / 文本编辑器）的 [`VimHost`] 适配器。
//!
//! 与 `LiveMarkdownView` 的适配器共享 [`crate::vim::engine::VimActions`] 中
//! 的全部按键处理、motion/object/operator 与寄存器逻辑；这里只提供
//! `InputState` 的文本/选区/历史/视图原语与搜索/注释等宿主特定动作。

use std::ops::Range;

use gpui::{Context, Window};
use sum_tree::Bias;

use super::VimState;
use super::actions::*;
use super::engine::VimHost;
use super::vim_action_wrappers;
use crate::components::input::RopeExt as _;
use crate::components::input::state::InputState;

impl<'a> VimHost<Context<'a, InputState>> for InputState {
    fn vim_state(&self) -> Option<&VimState> {
        self.vim.as_ref()
    }

    fn vim_state_mut(&mut self) -> Option<&mut VimState> {
        self.vim.as_mut()
    }

    fn vim_insert_buffer_mut(&mut self) -> &mut String {
        &mut self.vim_insert_buffer
    }

    fn vim_set_insert_start(&mut self, start: Option<usize>) {
        self.vim_insert_start = start;
    }

    fn vim_text(&self) -> &ropey::Rope {
        &self.text
    }

    fn vim_cursor_byte(&self) -> usize {
        InputState::cursor(self)
    }

    fn vim_selection(&self) -> Range<usize> {
        self.selected_range.start..self.selected_range.end
    }

    fn vim_selection_reversed(&self) -> bool {
        self.selection_reversed
    }

    fn vim_set_selection(
        &mut self,
        range: Range<usize>,
        reversed: bool,
        _cx: &mut Context<InputState>,
    ) {
        self.selected_range = (range.start..range.end).into();
        self.selection_reversed = reversed;
    }

    fn vim_move_to(
        &mut self,
        offset: usize,
        _bias: Option<Bias>,
        cx: &mut Context<InputState>,
    ) {
        InputState::move_to(self, offset, None, cx);
    }

    fn vim_move_vertical(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<InputState>,
    ) {
        InputState::move_vertical(self, delta, window, cx);
    }

    fn vim_host_page_down(&mut self, window: &mut Window, cx: &mut Context<InputState>) {
        InputState::page_down(self, &crate::components::input::MovePageDown, window, cx);
    }

    fn vim_host_page_up(&mut self, window: &mut Window, cx: &mut Context<InputState>) {
        InputState::page_up(self, &crate::components::input::MovePageUp, window, cx);
    }

    fn vim_scroll_to(&mut self, offset: usize, cx: &mut Context<InputState>) {
        InputState::scroll_to(self, offset, None, cx);
    }

    fn vim_next_boundary(&self, offset: usize) -> usize {
        InputState::next_boundary(self, offset)
    }

    fn vim_previous_boundary(&self, offset: usize) -> usize {
        InputState::previous_boundary(self, offset)
    }

    fn vim_apply_replace(
        &mut self,
        range: Range<usize>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<InputState>,
    ) {
        let range_utf16 = self.range_to_utf16(&range);
        self.replace_text_in_range_silent(Some(range_utf16), new_text, window, cx);
    }

    fn vim_history_start_group(&mut self) {
        self.history.start_grouping();
    }

    fn vim_history_end_group(&mut self) {
        self.history.end_grouping();
    }

    fn vim_history_break_group(&mut self) {
        self.history.break_group();
    }

    fn vim_undo_action(&mut self, window: &mut Window, cx: &mut Context<InputState>) {
        InputState::undo(self, &crate::components::input::Undo, window, cx);
    }

    fn vim_redo_action(&mut self, window: &mut Window, cx: &mut Context<InputState>) {
        InputState::redo(self, &crate::components::input::Redo, window, cx);
    }

    fn vim_indent_unit(&self) -> String {
        self.tab_size.indent_unit().into_owned()
    }

    fn vim_visible_rows(&self) -> usize {
        self.last_layout.as_ref().map_or(0, |l| l.lines.len())
    }

    fn vim_visible_top_line(&self) -> usize {
        let Some(last_layout) = self.last_layout.as_ref() else {
            return 0;
        };
        let first_offset = last_layout
            .visible_line_byte_offsets
            .first()
            .copied()
            .unwrap_or(0);
        self.text.offset_to_point(first_offset).row
    }

    fn vim_matching_bracket_at(&self, cursor: usize) -> Option<(usize, usize)> {
        InputState::matching_bracket(&self.text, cursor)
    }

    fn vim_search_word_impl(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<InputState>,
    ) {
        let cursor = self.cursor();
        let Some(range) = crate::components::input::word_range_at(&self.text, cursor) else {
            return;
        };
        if range.is_empty() {
            return;
        }
        self.selected_range = (range.start..range.end).into();
        self.selection_reversed = false;
        if !forward {
            self.move_to(range.start, None, cx);
        }
        self.on_action_search(&crate::components::input::Search, window, cx);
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
        cx: &mut Context<InputState>,
    ) {
        if let Some(panel) = self.search_panel.clone() {
            if forward {
                panel.update(cx, |panel, cx| {
                    panel.on_action_enter(
                        &crate::components::input::Enter { secondary: false },
                        window,
                        cx,
                    );
                });
            } else {
                panel.update(cx, |panel, cx| {
                    panel.on_action_search_previous(
                        &crate::components::input::SearchPrevious,
                        window,
                        cx,
                    );
                });
            }
        }
    }

    fn vim_toggle_comment_impl(
        &mut self,
        window: &mut Window,
        cx: &mut Context<InputState>,
    ) {
        self.toggle_comment(&crate::components::input::ToggleComment, window, cx);
    }
}

vim_action_wrappers!(
    InputState,
    Context<'_, InputState>,
    {
        vim_change_to_end_of_line: ChangeToEndOfLine,
        vim_count_1: Count1,
        vim_count_2: Count2,
        vim_count_3: Count3,
        vim_count_4: Count4,
        vim_count_5: Count5,
        vim_count_6: Count6,
        vim_count_7: Count7,
        vim_count_8: Count8,
        vim_count_9: Count9,
        vim_delete_char: DeleteChar,
        vim_delete_to_end_of_line: DeleteToEndOfLine,
        vim_down: Down,
        vim_end_of_document: EndOfDocument,
        vim_end_of_line: EndOfLine,
        vim_first_non_whitespace: FirstNonWhitespace,
        vim_first_non_whitespace_down: FirstNonWhitespaceDown,
        vim_half_page_down: HalfPageDown,
        vim_half_page_up: HalfPageUp,
        vim_indent: IndentLine,
        vim_insert_after: InsertAfter,
        vim_insert_before: InsertBefore,
        vim_insert_end_of_line: InsertEndOfLine,
        vim_insert_first_non_whitespace: InsertFirstNonWhitespace,
        vim_join_lines: JoinLines,
        vim_left: Left,
        vim_matching_bracket: MatchingBracket,
        vim_next_word_end: NextWordEnd,
        vim_next_word_start: NextWordStart,
        vim_normal_mode: NormalMode,
        vim_object_key_action: ObjectKey,
        vim_object_word: ObjectWord,
        vim_open_line_above: OpenLineAbove,
        vim_open_line_below: OpenLineBelow,
        vim_outdent: OutdentLine,
        vim_page_down: PageDown,
        vim_page_up: PageUp,
        vim_paste_after: PasteAfter,
        vim_paste_before: PasteBefore,
        vim_previous_word_start: PreviousWordStart,
        vim_push_change: PushChange,
        vim_push_delete: PushDelete,
        vim_push_find_after: PushFindAfter,
        vim_push_find_backward: PushFindBackward,
        vim_push_find_before: PushFindBefore,
        vim_push_find_forward: PushFindForward,
        vim_push_jump_mark: PushJumpMark,
        vim_push_jump_mark_line: PushJumpMarkLine,
        vim_push_object_around: PushObjectAround,
        vim_push_object_inner: PushObjectInner,
        vim_push_register: PushRegister,
        vim_push_replace: PushReplace,
        vim_push_set_mark: PushSetMark,
        vim_push_yank: PushYank,
        vim_redo: Redo,
        vim_repeat_change: RepeatChange,
        vim_repeat_find: RepeatFind,
        vim_repeat_find_reversed: RepeatFindReversed,
        vim_reselect_visual: ReselectVisual,
        vim_right: Right,
        vim_search_next: SearchNext,
        vim_search_prev: SearchPrev,
        vim_search_word_backward: SearchWordBackward,
        vim_search_word_forward: SearchWordForward,
        vim_start_of_document: StartOfDocument,
        vim_start_of_line: StartOfLine,
        vim_substitute_char: SubstituteChar,
        vim_substitute_line: SubstituteLine,
        vim_toggle_case: ToggleCase,
        vim_toggle_comment: ToggleComment,
        vim_undo: Undo,
        vim_up: Up,
        vim_visual_change: VisualChange,
        vim_visual_char: VisualChar,
        vim_visual_delete: VisualDelete,
        vim_visual_indent: VisualIndent,
        vim_visual_line: VisualLine,
        vim_visual_outdent: VisualOutdent,
        vim_visual_swap_ends: VisualSwapEnds,
        vim_visual_yank: VisualYank,
        vim_window_bottom: WindowBottom,
        vim_window_middle: WindowMiddle,
        vim_window_top: WindowTop,
        vim_yank_line: YankLine,
    }
);
