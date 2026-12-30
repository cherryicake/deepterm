//! Pure editing interactions for live markdown (zero GPUI).
//!
//! Ported from guise `markdown/editor.rs:1406-1537` pure helpers plus the
//! `toggle_task`/`on_enter`/`on_tab`/`backspace_marker` logic expressed
//! against [`crate::editor::markdown_live::model::EditorModel`]. The view
//! layer (`view.rs`) wraps these in `buffer.edit(...)` transactions.

use crate::editor::markdown_live::block::{Block, DocState, classify, table_delimiter_cols};

use crate::editor::markdown_live::layout::{RowKind, byte_for_col, col_for_byte};
use crate::editor::markdown_live::model::{EditorModel, Line, Pos};

/// Ordered-list display numbering (preview parity).
///
/// CommonMark/pulldown-cmark semantics the read-only preview renders:
/// each list's first item shows its source number and subsequent items
/// increment; a *nested* list starts from its own source number; blank
/// lines continue a (loose) list; any other block row — or a bullet/task
/// item, which starts a different list — ends the runs at that depth and
/// deeper. A single global counter (the old code) mis-numbered nested and
/// post-bullet lists.
#[derive(Default)]
pub struct OrderedCounter {
    /// Next display number per nesting depth.
    next: Vec<u64>,
}

impl OrderedCounter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Note that a row of `kind` (indent `cols` columns) is being rendered;
    /// returns the display number when the row is an ordered item.
    pub fn visit(&mut self, kind: &RowKind, cols: usize) -> Option<u64> {
        match kind {
            RowKind::Ordered { number, .. } => {
                let depth = cols / 2;
                let n = self.next.get(depth).copied().unwrap_or(*number);
                self.next.truncate(depth + 1);
                while self.next.len() <= depth {
                    self.next.push(0);
                }
                self.next[depth] = n + 1;
                Some(n)
            }
            RowKind::Bullet { .. } | RowKind::Task { .. } => {
                self.next.truncate(cols / 2);
                None
            }
            RowKind::Blank => None,
            _ => {
                self.next.clear();
                None
            }
        }
    }
}

/// Indent columns of a list row kind (0 for non-list rows).
pub fn list_cols(kind: &RowKind) -> usize {
    match kind {
        RowKind::Bullet { cols } | RowKind::Ordered { cols, .. } | RowKind::Task { cols, .. } => {
            *cols
        }
        _ => 0,
    }
}

/// Classify a single line without document context (fences/frontmatter need
/// the full pass; lists/quotes/headings don't). Matches guise
/// `classify_alone`: feed one empty line so a lone `---` reads as a rule.
pub fn classify_alone(line: &str) -> Block {
    let mut state = DocState::default();
    classify("", &mut state);
    classify(line, &mut state)
}

/// True for rows where rich inline toggles (Cmd+B/I/K) must insert literally
/// instead: code, fences and frontmatter are source-only.
pub fn is_source_only(block: &Block) -> bool {
    matches!(
        block,
        Block::CodeLine | Block::Fence { .. } | Block::FrontMatter | Block::Table | Block::Html
    )
}

/// The list/quote marker continuing `line` onto the next line, ready to
/// insert after Enter. `None` when the line isn't a continuable item.
pub fn continuation(line: &str) -> Option<String> {
    match classify_alone(line) {
        Block::Task { indent, .. } => {
            let ch = line.as_bytes().get(indent).copied().unwrap_or(b'-') as char;
            Some(format!("{ch} [ ] "))
        }
        Block::Bullet { indent, .. } => {
            let ch = line.as_bytes().get(indent).copied().unwrap_or(b'-') as char;
            Some(format!("{ch} "))
        }
        Block::Ordered { indent, number, .. } => {
            let delim = line[indent..]
                .bytes()
                .find(|b| *b == b'.' || *b == b')')
                .unwrap_or(b'.') as char;
            Some(format!("{}{delim} ", number + 1))
        }
        Block::Quote { depth, .. } => Some("> ".repeat(depth as usize)),
        _ => None,
    }
}

/// Where a continuable item's marker prefix ends (its content offset).
pub fn prefix_end(line: &str) -> usize {
    match classify_alone(line) {
        Block::Task { content, .. }
        | Block::Bullet { content, .. }
        | Block::Ordered { content, .. }
        | Block::Quote { content, .. } => content,
        _ => 0,
    }
}

/// Handle Enter on the cursor line. Returns true when handled.
/// - Empty item (`marker` + blank rest) → strip the marker, exit the list.
/// - Continuable item → newline + marker.
/// - Else → plain newline (indent preserved by `EditorModel::newline`).
pub fn on_enter(model: &mut EditorModel, line_text: &str, in_code: bool) -> bool {
    if model.selection().is_some() || in_code {
        model.newline();
        return true;
    }
    let Some(marker) = continuation(line_text) else {
        model.newline();
        return true;
    };
    let rest = line_text.get(prefix_end(line_text)..).unwrap_or("");
    if rest.trim().is_empty() {
        // Empty item: delete the whole marker and leave the list.
        let col = model.cursor().col;
        let line = model.cursor().line;
        let end = prefix_end(line_text).min(col);
        model.move_to(line, 0, false);
        model.move_to(line, end, true);
        model.delete_selection();
        return true;
    }
    model.newline();
    model.insert(&marker);
    true
}

/// Enter with block context from the planned rows:
/// - fence opener (``` / ~~~) at end of line → auto-close the fence pair and
///   land on the empty body line;
/// - code / fence / frontmatter lines → plain newline (leading indent is
///   preserved by [`EditorModel::newline`]);
/// - everything else → [`on_enter`] (list/quote continuation and exit).
pub fn on_enter_block(model: &mut EditorModel, line_text: &str, block: Option<&Block>) -> bool {
    if model.selection().is_some() {
        model.newline();
        return true;
    }
    match block {
        Some(Block::Fence { open: true, .. }) => {
            enter_fence(model, line_text);
            true
        }
        Some(Block::CodeLine | Block::Fence { .. } | Block::FrontMatter) => {
            model.newline();
            true
        }
        _ => on_enter(model, line_text, false),
    }
}

/// Insert a closing fence below an opener and move the caret into the blank
/// line between them. Only fires when the caret sits at the end of the
/// opener (editing mid-line keeps the ordinary split).
///
/// If a matching closing fence is already right below an empty body line
/// (e.g. from typing the 3rd backtick/tilde auto-close), simply step into
/// that body line instead of duplicating the closing fence.
fn enter_fence(model: &mut EditorModel, line_text: &str) {
    let cur = model.cursor();
    let len = line_text.chars().count();
    if cur.col != len {
        model.newline();
        return;
    }
    let trimmed = line_text.trim_start();
    let Some(ch) = trimmed.chars().next().filter(|c| matches!(c, '`' | '~')) else {
        model.newline();
        return;
    };
    let run = trimmed.chars().take_while(|c| *c == ch).count().max(3);
    let indent: String = line_text
        .chars()
        .take_while(|c| matches!(c, ' ' | '\t'))
        .collect();
    let fence = ch.to_string().repeat(run);
    let is_matching_close = |l: &str| {
        let t = l.trim();
        t.len() >= run && t.chars().all(|c| c == ch)
    };
    if let Some(next1) = model.line(cur.line + 1)
        && next1.trim().is_empty()
        && model.line(cur.line + 2).is_some_and(is_matching_close)
    {
        let target_col = next1.chars().count();
        model.move_to(cur.line + 1, target_col, false);
        return;
    }
    model.newline();
    let body_line = model.cursor().line;
    model.insert(&format!("\n{indent}{fence}"));
    model.move_to(body_line, indent.chars().count(), false);
}

/// Auto-close a fenced code block immediately when typing the 3rd `` ` `` or
/// `~` at the end of a `<indent>`` ` / `<indent>~~` line (outside an existing
/// fence). Keeps the caret at the end of the opening fence so the user can
/// type a language identifier immediately.
pub fn try_auto_close_fence_char(
    model: &mut EditorModel,
    ch: char,
    in_fence: bool,
) -> bool {
    if in_fence || !matches!(ch, '`' | '~') || model.selection().is_some() {
        return false;
    }
    let cur = model.cursor();
    let Some(line_text) = model.line(cur.line).map(str::to_string) else {
        return false;
    };
    if cur.col != line_text.chars().count() {
        return false;
    }
    let indent_len = line_text
        .chars()
        .take_while(|c| matches!(c, ' ' | '\t'))
        .count();
    let indent: String = line_text.chars().take(indent_len).collect();
    let rest: String = line_text.chars().skip(indent_len).collect();
    if rest.chars().count() != 2 || !rest.chars().all(|c| c == ch) {
        return false;
    }
    let fence = ch.to_string().repeat(3);
    model.insert(&format!("{ch}\n{indent}\n{indent}{fence}"));
    model.move_to(cur.line, indent_len + 3, false);
    true
}

/// Exit a fenced code block (Cmd+Enter): jump to the line after `close_line`,
/// appending a new blank line if `close_line` is at the end of the document.
pub fn exit_fence_block(model: &mut EditorModel, close_line: usize) {
    let last_line = model.line_count().saturating_sub(1);
    if close_line < last_line {
        model.move_to(close_line + 1, 0, false);
    } else {
        let end_col = model
            .line(close_line)
            .map(|l| l.chars().count())
            .unwrap_or(0);
        model.move_to(close_line, end_col, false);
        model.newline();
    }
}

/// Protect fenced code block boundaries on Backspace at column 0 of the first
/// code line (`open_line + 1`). If the block is completely empty (single blank
/// body line), removes the whole empty block cleanly; otherwise consumes the
/// keystroke without corrupting the opening fence.
pub fn fence_protected_backspace(
    model: &mut EditorModel,
    open_line: usize,
    close_line: Option<usize>,
) -> bool {
    if model.selection().is_some() {
        return false;
    }
    let cur = model.cursor();
    if cur.col != 0 || cur.line != open_line + 1 {
        return false;
    }
    if let Some(close) = close_line
        && close == open_line + 2
        && model.line(cur.line).is_some_and(|l| l.trim().is_empty())
    {
        let close_len = model
            .line(close)
            .map(|l| l.chars().count())
            .unwrap_or(0);
        model.move_to(open_line, 0, false);
        model.move_to(close, close_len, true);
        model.delete_selection();
        return true;
    }
    true
}

/// Protect the closing fence on Delete at the end of the last code line
/// (`close_line - 1`). Returns true when the keystroke should be consumed.
pub fn fence_protected_delete(model: &EditorModel, close_line: usize) -> bool {
    if model.selection().is_some() || close_line == 0 {
        return false;
    }
    let cur = model.cursor();
    if cur.line + 1 != close_line {
        return false;
    }
    let line_len = model
        .line(cur.line)
        .map(|l| l.chars().count())
        .unwrap_or(0);
    cur.col >= line_len
}

/// Handle Tab / Shift+Tab. List items indent/outdent by `tab_size` spaces
/// from anywhere on the line; otherwise Tab inserts to the next stop
/// (outdent is a no-op there).
pub fn on_tab(model: &mut EditorModel, line_text: &str, outdent: bool, tab_size: usize) {
    let is_item = matches!(
        classify_alone(line_text),
        Block::Bullet { .. } | Block::Ordered { .. } | Block::Task { .. }
    );
    if !is_item {
        if !outdent {
            model.tab();
        }
        return;
    }
    let n = tab_size.max(1);
    let line = model.cursor().line;
    let col = model.cursor().col;
    if outdent {
        let lead = line_text.chars().take_while(|c| *c == ' ').take(n).count();
        if lead > 0 {
            model.move_to(line, 0, false);
            model.move_to(line, lead, true);
            model.delete_selection();
        }
    } else {
        let pad: String = " ".repeat(n);
        model.move_to(line, 0, false);
        model.insert(&pad);
        model.move_to(line, col + n, false);
    }
}

/// Chinese/CJK Markdown input shortcuts (Winc parity):
/// - Full-width `＃` (1..=6) + Space (` ` or `　`) at line start -> `# `..`###### `
/// - Full-width `》` + Space at line start -> `> `
/// - Full-width `·` (Chinese backtick key) typed 3rd time at EOL -> auto-closed ```` ``` ```` fence
pub fn try_cjk_markdown_shortcut(model: &mut EditorModel, ch: char, in_fence: bool) -> bool {
    if in_fence || model.selection().is_some() {
        return false;
    }
    let cur = model.cursor();
    let Some(line_text) = model.line(cur.line).map(str::to_string) else {
        return false;
    };
    let line_chars: Vec<char> = line_text.chars().collect();
    let col = cur.col.min(line_chars.len());
    let indent_len = line_chars
        .iter()
        .take_while(|&&c| c == ' ')
        .take(3)
        .count();
    if col <= indent_len {
        return false;
    }
    let before = &line_chars[indent_len..col];
    // 1. `··` + `·` at EOL -> ```\n\n```
    if ch == '·' && col == line_chars.len() && before == ['·', '·'] {
        let indent: String = line_chars[..indent_len].iter().collect();
        model.replace_range(
            Pos::new(cur.line, indent_len),
            Pos::new(cur.line, col),
            &format!("```\n{indent}\n{indent}```"),
        );
        model.move_to(cur.line, indent_len + 3, false);
        return true;
    }
    // 2. `＃`..`＃＃＃＃＃＃` or `》` + space -> `# `..`###### ` / `> `
    if matches!(ch, ' ' | '　') {
        if !before.is_empty() && before.len() <= 6 && before.iter().all(|&c| c == '＃') {
            let hashes = format!("{} ", "#".repeat(before.len()));
            model.replace_range(
                Pos::new(cur.line, indent_len),
                Pos::new(cur.line, col),
                &hashes,
            );
            return true;
        }
        if before == ['》'] {
            model.replace_range(
                Pos::new(cur.line, indent_len),
                Pos::new(cur.line, col),
                "> ",
            );
            return true;
        }
    }
    false
}

/// Smart link shell unwrap on Backspace: when the caret sits right after the
/// closing `)` of a Markdown link `[label](url)` (and not an image `![alt](url)`),
/// unwrap `[label](url)` to `label` in one edit with the caret at the end of `label`.
pub fn backspace_unwrap_link(model: &mut EditorModel) -> bool {
    if model.selection().is_some() {
        return false;
    }
    let cur = model.cursor();
    let Some(line_text) = model.line(cur.line).map(str::to_string) else {
        return false;
    };
    let chars: Vec<char> = line_text.chars().collect();
    if cur.col == 0 || cur.col > chars.len() || chars[cur.col - 1] != ')' {
        return false;
    }
    let mut depth = 0usize;
    let mut open_paren = None;
    for i in (0..cur.col).rev() {
        match chars[i] {
            ')' => depth += 1,
            '(' => {
                depth -= 1;
                if depth == 0 {
                    open_paren = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(open_p) = open_paren else {
        return false;
    };
    if open_p < 2 || chars[open_p - 1] != ']' {
        return false;
    }
    let mut b_depth = 0usize;
    let mut open_bracket = None;
    for i in (0..open_p).rev() {
        match chars[i] {
            ']' => b_depth += 1,
            '[' => {
                b_depth -= 1;
                if b_depth == 0 {
                    open_bracket = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(open_b) = open_bracket else {
        return false;
    };
    if open_b > 0 && chars[open_b - 1] == '!' {
        return false;
    }
    let label: String = chars[open_b + 1..open_p - 1].iter().collect();
    let label_len = label.chars().count();
    model.replace_range(
        Pos::new(cur.line, open_b),
        Pos::new(cur.line, cur.col),
        &label,
    );
    model.move_to(cur.line, open_b + label_len, false);
    true
}

/// Strip a list/quote marker when Backspace sits at the content start.
/// Returns true when a marker was removed.
pub fn backspace_marker(model: &mut EditorModel, line_text: &str) -> bool {
    let (content, is_marked) = match classify_alone(line_text) {
        Block::Bullet { content, .. }
        | Block::Ordered { content, .. }
        | Block::Task { content, .. }
        | Block::Quote { content, .. } => (content, true),
        _ => (0, false),
    };
    if !is_marked || model.cursor().col != content {
        return false;
    }
    let line = model.cursor().line;
    model.move_to(line, 0, false);
    model.move_to(line, content, true);
    model.delete_selection();
    true
}

/// Toggle the checkbox on `line`. Returns true when the line is a task.
pub fn toggle_task(model: &mut EditorModel, line_text: &str, line: usize) -> bool {
    let Block::Task { checked, state, .. } = classify_alone(line_text) else {
        return false;
    };
    let saved = model.cursor();
    let saved_sel = model.selection();
    model.move_to(line, state, false);
    model.move_to(line, state + 1, true);
    model.insert(if checked { " " } else { "x" });
    // Restore cursor (shifted by 0: same-length replacement).
    match saved_sel {
        Some((s, e)) => {
            model.move_to(s.line, s.col, false);
            model.move_to(e.line, e.col, true);
        }
        None => model.move_to(saved.line, saved.col, false),
    }
    true
}

/// The selected char-column range on `line` for normalized `(start, end)`,
/// or `None` on a miss. Bool = continues past this line's end.
/// 文档字数统计（Typora 状态栏 parity）：非空白字符数 + 行数。
/// 空文档计 1 行；中英文统一按字符计（`共 N 字`）。
pub fn word_stats(text: &str) -> (usize, usize) {
    let chars = text.chars().filter(|c| !c.is_whitespace()).count();
    let lines = if text.is_empty() {
        1
    } else {
        text.lines().count()
    };
    (chars, lines)
}

/// Cell spans of a table source row as byte ranges (Typora grid nav).
///
/// Splits on `|` outside code spans, honoring `\\|` escapes; the outer
/// pipes may be absent (GFM pipeless rows) — each segment still counts.
pub fn table_cell_bounds(line: &str) -> Vec<(usize, usize)> {
    crate::editor::markdown_live::block::table_cell_spans(line)
}

/// Content char-cols `(start, end)` of each cell: trimmed of padding, so
/// the caret lands on text (empty cells land just before the right pipe).
///
/// 逐格委托 [`cell_content_cols`]（`table_nav` 与表格自动重排的光标重映射
/// 共用同一份公式，避免两处各自演化出边界差异）。
fn table_cell_contents(line: &str) -> Vec<(usize, usize)> {
    table_cell_bounds(line)
        .iter()
        .enumerate()
        .map(|(ci, _)| cell_content_cols(line, ci).unwrap_or((0, 0)))
        .collect()
}

/// Move the cursor to the next (`forward`) / previous table cell, spanning
/// the whole grid via `is_table`. Past the last cell a fresh empty row is
/// appended (Typora); before the first cell the cursor goes to line start.
/// Returns true when handled (the caller owns selection clearing, if any).
pub fn table_nav(model: &mut EditorModel, forward: bool, is_table: &dyn Fn(usize) -> bool) -> bool {
    let cur = model.cursor();
    let Some(line_text) = model.line(cur.line).map(str::to_string) else {
        return false;
    };
    let cells = table_cell_contents(&line_text);
    if cells.is_empty() {
        return false;
    }
    // Cell stops are content starts: forward takes the first stop past
    // the cursor, backward the last stop before it (strict on both sides,
    // so Tab/Shift+Tab never get stuck inside one cell).
    if forward {
        if let Some((cs, _)) = cells.iter().find(|(cs, _)| *cs > cur.col).copied() {
            model.move_to(cur.line, cs, false);
            return true;
        }
        let next = cur.line + 1;
        if is_table(next) {
            let text = model.line(next).map(str::to_string).unwrap_or_default();
            let (cs, _) = table_cell_contents(&text)
                .first()
                .copied()
                .unwrap_or((0, 0));
            model.move_to(next, cs, false);
            return true;
        }
        return table_insert_row_below(model);
    }
    if let Some((cs, _)) = cells.iter().rev().find(|(cs, _)| *cs < cur.col).copied() {
        model.move_to(cur.line, cs, false);
        return true;
    }
    if cur.line > 0 && is_table(cur.line - 1) {
        let prev = cur.line - 1;
        let text = model.line(prev).map(str::to_string).unwrap_or_default();
        let span = table_cell_contents(&text).last().copied().unwrap_or((0, 0));
        model.move_to(prev, span.0, false);
        return true;
    }
    model.move_to(cur.line, 0, false);
    true
}

/// Insert an empty table row below the cursor row and land in its first
/// cell (Typora Enter). When the next line is the delimiter row, the new
/// row goes below it so header + delimiter stay glued.
pub fn table_insert_row_below(model: &mut EditorModel) -> bool {
    let cur = model.cursor();
    let Some(line_text) = model.line(cur.line).map(str::to_string) else {
        return false;
    };
    let cols = table_cell_bounds(&line_text).len();
    if cols == 0 {
        return false;
    }
    let mut target = cur.line;
    if let Some(next) = model.line(cur.line + 1).map(str::to_string)
        && table_delimiter_cols(&next) == Some(cols)
    {
        target = cur.line + 1;
    }
    model.move_to(target, usize::MAX, false);
    model.newline();
    model.insert(&format!("|{}", "  |".repeat(cols)));
    let fresh = model
        .line(target + 1)
        .map(str::to_string)
        .unwrap_or_default();
    let (cs, _) = table_cell_contents(&fresh)
        .first()
        .copied()
        .unwrap_or((0, 0));
    model.move_to(target + 1, cs, false);
    true
}

/// Which table row/column the cursor sits in, for cross-cell navigation.
/// Returns `(row_index_in_table, col_index, cell_content_char_cols)`.
pub fn table_cell_at(
    lines: &[Line],
    is_table: &dyn Fn(usize) -> bool,
    line: usize,
    col: usize,
) -> Option<(usize, usize, (usize, usize))> {
    if !is_table(line) {
        return None;
    }
    let text = lines.get(line)?;
    let spans = table_cell_bounds(text);
    let byte = byte_for_col(text, col);
    let ci = spans
        .iter()
        .position(|(s, e)| byte >= *s && byte <= *e)
        .or_else(|| spans.iter().position(|(s, _)| *s >= byte))
        .unwrap_or(spans.len().saturating_sub(1));
    // Row index counts table rows from the block start, skipping the
    // delimiter row (Typora's header is a real row, the delimiter is not).
    let mut row = 0usize;
    let mut l = line;
    while l > 0 && is_table(l - 1) {
        l -= 1;
    }
    let start = l;
    // 用切片迭代而不是索引：`lines[start..line]` 已经保证边界安全。
    row += lines[start..line]
        .iter()
        .filter(|l| table_delimiter_cols(l).is_none())
        .count();
    let range = cell_content_cols(text, ci)?;
    Some((row, ci, range))
}

/// The table row (line index) at `row` index within the block containing
/// `line`. `None` when the index falls outside the table.
pub fn table_row_line(
    lines: &[Line],
    is_table: &dyn Fn(usize) -> bool,
    line: usize,
    row: usize,
) -> Option<usize> {
    if !is_table(line) {
        return None;
    }
    let mut l = line;
    while l > 0 && is_table(l - 1) {
        l -= 1;
    }
    let mut seen = 0usize;
    let mut i = l;
    while i < lines.len() && is_table(i) {
        if table_delimiter_cols(&lines[i]).is_none() {
            if seen == row {
                return Some(i);
            }
            seen += 1;
        }
        i += 1;
    }
    None
}

/// The last table row line of the block containing `line`.
pub fn table_last_row_line(
    lines: &[Line],
    is_table: &dyn Fn(usize) -> bool,
    line: usize,
) -> Option<usize> {
    if !is_table(line) {
        return None;
    }
    let mut i = line;
    let mut last = None;
    while i < lines.len() && is_table(i) {
        if table_delimiter_cols(&lines[i]).is_none() {
            last = Some(i);
        }
        i += 1;
    }
    last
}

/// Move the caret to the cell `row`/`col` of the table, landing at the
/// **start** (`to_end = false`) or **end** of its content. `extend` keeps
/// the selection anchor (shift 移动)。`None` when that cell does not exist
/// (caller then exits the table).
#[allow(clippy::too_many_arguments)]
pub fn table_goto_cell(
    model: &mut EditorModel,
    lines: &[Line],
    is_table: &dyn Fn(usize) -> bool,
    line: usize,
    row: usize,
    col: usize,
    to_end: bool,
    extend: bool,
) -> bool {
    let Some(target) = table_row_line(lines, is_table, line, row) else {
        return false;
    };
    let Some(text) = lines.get(target) else {
        return false;
    };
    let Some((cs, ce)) = cell_content_cols(text, col) else {
        return false;
    };
    model.move_to(target, if to_end { ce } else { cs }, extend);
    true
}

/// 第 `ci` 格的**内容** char 列范围 `(cs, ce)`（去两侧 padding；空格的格
/// 落在 padding 末端）。`table_cell_at` / `table_goto_cell` 与表格自动
/// 重排（spec #13 的光标重映射）共用这一份公式。
pub fn cell_content_cols(text: &str, ci: usize) -> Option<(usize, usize)> {
    let (s, e) = table_cell_bounds(text).get(ci).copied()?;
    let raw = &text[s..e];
    let lead = raw.len() - raw.trim_start().len();
    let trail = raw.len() - raw.trim_end().len();
    let cs = col_for_byte(text, s + lead);
    let ce = col_for_byte(text, (e - trail).max(s + lead));
    Some((cs, ce.max(cs)))
}

/// [`Pos`] of full-text byte `off` (lines joined by single newlines).
/// Interior offsets floor to the char start; past-end clamps to doc end.
pub fn pos_of_offset(lines: &[Line], mut off: usize) -> Pos {
    for (i, line) in lines.iter().enumerate() {
        if off <= line.len() {
            return Pos::new(i, col_for_byte(line, off));
        }
        off -= line.len() + 1;
    }
    let last = lines.len().saturating_sub(1);
    Pos::new(
        last,
        lines.get(last).map(|l| l.chars().count()).unwrap_or(0),
    )
}

/// A `/` block command (Typora/Notion slash menu): `title` shows in the
/// menu, `hint` shows the marker preview, `filter` matches the query,
/// `insert` replaces the `/query`, `back` retreats the cursor afterwards,
/// `middle` parks one line up (fenced code lands inside the block).
pub struct SlashCommand {
    pub title: &'static str,
    pub hint: &'static str,
    pub filter: &'static str,
    pub insert: &'static str,
    pub back: usize,
    pub middle: bool,
}

pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        title: "标题 1",
        hint: "#",
        filter: "标题 1 h1 biao ti heading",
        insert: "# ",
        back: 0,
        middle: false,
    },
    SlashCommand {
        title: "标题 2",
        hint: "##",
        filter: "标题 2 h2 biao ti heading",
        insert: "## ",
        back: 0,
        middle: false,
    },
    SlashCommand {
        title: "标题 3",
        hint: "###",
        filter: "标题 3 h3 biao ti heading",
        insert: "### ",
        back: 0,
        middle: false,
    },
    SlashCommand {
        title: "无序列表",
        hint: "-",
        filter: "无序列表 bullet list wu xu lie biao",
        insert: "- ",
        back: 0,
        middle: false,
    },
    SlashCommand {
        title: "有序列表",
        hint: "1.",
        filter: "有序列表 ordered numbered you xu lie biao",
        insert: "1. ",
        back: 0,
        middle: false,
    },
    SlashCommand {
        title: "任务列表",
        hint: "- [ ]",
        filter: "任务列表 task todo ren wu lie biao",
        insert: "- [ ] ",
        back: 0,
        middle: false,
    },
    SlashCommand {
        title: "引用",
        hint: ">",
        filter: "引用 quote yin yong",
        insert: "> ",
        back: 0,
        middle: false,
    },
    SlashCommand {
        title: "代码块",
        hint: "```",
        filter: "代码块 code fence dai ma kuai",
        insert: "```\n\n```",
        back: 0,
        middle: true,
    },
    SlashCommand {
        title: "表格",
        hint: "│ │",
        filter: "表格 table biao ge",
        insert: "|  |  |\n| --- | --- |\n|  |  |",
        back: 0,
        middle: false,
    },
    SlashCommand {
        title: "分隔线",
        hint: "---",
        filter: "分隔线 divider hr fen ge xian",
        insert: "---",
        back: 0,
        middle: false,
    },
    SlashCommand {
        title: "数学块",
        hint: "$$",
        filter: "数学块 公式 math formula latex shu xue kuai gong shi",
        insert: "$$\n\n$$",
        back: 0,
        middle: true,
    },
    SlashCommand {
        title: "脚注",
        hint: "[^1]:",
        filter: "脚注 footnote note jiao zhu",
        insert: "[^1]: ",
        back: 0,
        middle: false,
    },
    SlashCommand {
        title: "Mermaid 流程图",
        hint: "flowchart",
        filter: "mermaid 流程图 flowchart liu cheng tu",
        insert: "```mermaid\nflowchart LR\n  A[开始] --> B[结束]\n```",
        back: 0,
        middle: true,
    },
    SlashCommand {
        title: "Mermaid 时序图",
        hint: "sequence",
        filter: "mermaid 时序图 sequence shi xu tu",
        insert: "```mermaid\nsequenceDiagram\n  Alice->>Bob: Hello\n  Bob-->>Alice: Hi\n```",
        back: 0,
        middle: true,
    },
    SlashCommand {
        title: "Mermaid 甘特图",
        hint: "gantt",
        filter: "mermaid 甘特图 gantt gan te tu",
        insert: "```mermaid\ngantt\n  title 计划\n  section 阶段\n  任务 :a1, 2026-01-01, 7d\n```",
        back: 0,
        middle: true,
    },
    SlashCommand {
        title: "Mermaid 类图",
        hint: "class",
        filter: "mermaid 类图 class lei tu",
        insert: "```mermaid\nclassDiagram\n  class Animal {\n    +String name\n    +eat()\n  }\n```",
        back: 0,
        middle: true,
    },
    SlashCommand {
        title: "Mermaid 状态图",
        hint: "state",
        filter: "mermaid 状态图 state zhuang tai tu",
        insert: "```mermaid\nstateDiagram-v2\n  [*] --> Idle\n  Idle --> Done\n  Done --> [*]\n```",
        back: 0,
        middle: true,
    },
    SlashCommand {
        title: "Mermaid 饼图",
        hint: "pie",
        filter: "mermaid 饼图 pie bing tu",
        insert: "```mermaid\npie title 占比\n  \"A\" : 40\n  \"B\" : 60\n```",
        back: 0,
        middle: true,
    },
    SlashCommand {
        title: "链接",
        hint: "[]()",
        filter: "链接 link lian jie",
        insert: "[]()",
        back: 3,
        middle: false,
    },
];

/// The `/query` before `cursor_col` (chars) on `line`, when the line is
/// `≤3 spaces + /query` with no whitespace in the query (menu trigger).
/// `None` with a selection (typing state only).
pub fn slash_query_for(line: &str, cursor_col: usize, selected: bool) -> Option<String> {
    if selected {
        return None;
    }
    let col = cursor_col.min(line.chars().count());
    let bytes = byte_for_col(line, col);
    let before = line.get(..bytes)?;
    let indent = before.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let query = before[indent..].strip_prefix('/')?;
    if query.contains(char::is_whitespace) {
        return None;
    }
    Some(query.to_string())
}

/// Indices into [`SLASH_COMMANDS`] matching `query` (empty shows all).
pub fn slash_items(query: &str) -> Vec<usize> {
    let q = query.to_ascii_lowercase();
    SLASH_COMMANDS
        .iter()
        .enumerate()
        .filter(|(_, c)| q.is_empty() || c.filter.contains(q.as_str()))
        .map(|(i, _)| i)
        .collect()
}
pub fn line_selection(
    start: Pos,
    end: Pos,
    line: usize,
    line_len: usize,
) -> Option<(usize, usize, bool)> {
    if line < start.line || line > end.line {
        return None;
    }
    let s = if line == start.line {
        start.col.min(line_len)
    } else {
        0
    };
    let e = if line == end.line {
        end.col.min(line_len)
    } else {
        line_len
    };
    let e = e.max(s);
    let newline = line < end.line;
    if e == s && !newline {
        return None;
    }
    Some((s, e, newline))
}

/// Visual rows spanned by visible range, given wrap-boundary bytes.
pub fn split_visual(bounds: &[usize], vs: usize, ve: usize) -> (usize, usize) {
    let sr = bounds.iter().filter(|&&b| b <= vs).count();
    let er = bounds.iter().filter(|&&b| b < ve).count();
    (sr, er.max(sr))
}

/// Adjust scroll offset (0/negative) so `top..bottom` is inside `view`.
pub fn scroll_adjust(offset: f32, view: f32, top: f32, bottom: f32) -> f32 {
    let mut adjusted = offset;
    if bottom + adjusted > view {
        adjusted = view - bottom;
    }
    if top + adjusted < 0.0 {
        adjusted = -top;
    }
    adjusted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pos_of_offset_roundtrips_lines() {
        let lines = crate::editor::markdown_live::model::lines_from_text("ab\ncde\n");
        assert_eq!(pos_of_offset(&lines, 0), Pos::new(0, 0));
        assert_eq!(pos_of_offset(&lines, 2), Pos::new(0, 2));
        assert_eq!(pos_of_offset(&lines, 3), Pos::new(1, 0));
        assert_eq!(pos_of_offset(&lines, 6), Pos::new(1, 3));
        assert_eq!(pos_of_offset(&lines, 7), Pos::new(2, 0));
        assert_eq!(pos_of_offset(&lines, 999), Pos::new(2, 0));
    }

    #[test]
    fn slash_query_triggers_at_line_start() {
        assert_eq!(slash_query_for("/h", 2, false).as_deref(), Some("h"));
        assert_eq!(slash_query_for("/", 1, false).as_deref(), Some(""));
        assert_eq!(slash_query_for("  /tab", 6, false).as_deref(), Some("tab"));
        assert!(slash_query_for("    /x", 6, false).is_none());
        assert!(slash_query_for("/a b", 4, false).is_none());
        assert!(slash_query_for("x/y", 3, false).is_none());
        assert!(slash_query_for("/h", 2, true).is_none());
    }

    #[test]
    fn slash_items_filter() {
        assert_eq!(slash_items("").len(), SLASH_COMMANDS.len());
        assert!(
            slash_items("h1")
                .iter()
                .any(|&i| SLASH_COMMANDS[i].title == "标题 1")
        );
        assert!(
            slash_items("table")
                .iter()
                .any(|&i| SLASH_COMMANDS[i].title == "表格")
        );
        assert!(slash_items("zzz").is_empty());
    }

    #[test]
    fn continuation_markers() {
        assert_eq!(continuation("- item"), Some("- ".into()));
        assert_eq!(continuation("* item"), Some("* ".into()));
        assert_eq!(continuation("  - item"), Some("- ".into()));
        assert_eq!(continuation("- [x] done"), Some("- [ ] ".into()));
        assert_eq!(continuation("3. third"), Some("4. ".into()));
        assert_eq!(continuation("3) third"), Some("4) ".into()));
        assert_eq!(continuation("> quote"), Some("> ".into()));
        assert_eq!(continuation("> > deep"), Some("> > ".into()));
        assert_eq!(continuation("plain"), None);
        assert_eq!(continuation("# head"), None);
    }

    #[test]
    fn prefix_end_finds_content() {
        assert_eq!(prefix_end("- item"), 2);
        assert_eq!(prefix_end("  - [ ] x"), 8);
        assert_eq!(prefix_end("> q"), 2);
        assert_eq!(prefix_end("plain"), 0);
    }

    #[test]
    fn enter_continues_and_exits_lists() {
        let mut m = EditorModel::new("- item");
        m.move_to(0, 6, false);
        on_enter(&mut m, "- item", false);
        assert_eq!(m.text(), "- item\n- ");
        // Empty item exits.
        let mut m = EditorModel::new("- ");
        m.move_to(0, 2, false);
        on_enter(&mut m, "- ", false);
        assert_eq!(m.text(), "");
        // Ordered increments, delimiter preserved.
        let mut m = EditorModel::new("3) x");
        m.move_to(0, 4, false);
        on_enter(&mut m, "3) x", false);
        assert_eq!(m.text(), "3) x\n4) ");
        // Code: plain newline.
        let mut m = EditorModel::new("let x = 1;");
        m.move_to(0, 10, false);
        on_enter(&mut m, "let x = 1;", true);
        assert_eq!(m.text(), "let x = 1;\n");
    }

    #[test]
    fn enter_on_fence_opener_auto_closes() {
        let opener = "```rust";
        let mut m = EditorModel::new(opener);
        m.move_to(0, opener.chars().count(), false);
        let block = Block::Fence {
            open: true,
            lang: Some(std::sync::Arc::from("rust")),
        };
        assert!(on_enter_block(&mut m, opener, Some(&block)));
        assert_eq!(m.text(), "```rust\n\n```");
        assert_eq!(m.cursor().line, 1);
        assert_eq!(m.cursor().col, 0);

        // Indented opener keeps the same indent on the closing fence.
        let opener = "  ~~~";
        let mut m = EditorModel::new(opener);
        m.move_to(0, opener.chars().count(), false);
        let block = Block::Fence {
            open: true,
            lang: None,
        };
        assert!(on_enter_block(&mut m, opener, Some(&block)));
        assert_eq!(m.text(), "  ~~~\n  \n  ~~~");
        assert_eq!(m.cursor().line, 1);
        assert_eq!(m.cursor().col, 2);

        // Caret mid-line splits normally without inserting a fence.
        let mut m = EditorModel::new("```rust");
        m.move_to(0, 3, false);
        assert!(on_enter_block(&mut m, "```rust", Some(&block)));
        assert_eq!(m.text(), "```\nrust");
    }

    #[test]
    fn enter_in_code_preserves_indent() {
        let line = "    let x = 1;";
        let mut m = EditorModel::new(line);
        m.move_to(0, line.chars().count(), false);
        assert!(on_enter_block(&mut m, line, Some(&Block::CodeLine)));
        assert_eq!(m.text(), "    let x = 1;\n    ");
        assert_eq!(m.cursor().line, 1);
        assert_eq!(m.cursor().col, 4);

        // Fence lines are source-only too: plain newline keeps the indent.
        let line = "  ```";
        let mut m = EditorModel::new(line);
        m.move_to(0, line.chars().count(), false);
        let close = Block::Fence {
            open: false,
            lang: None,
        };
        assert!(on_enter_block(&mut m, line, Some(&close)));
        assert_eq!(m.text(), "  ```\n  ");
    }

    #[test]
    fn enter_on_empty_quote_exits_quote() {
        let mut m = EditorModel::new("> ");
        m.move_to(0, 2, false);
        assert!(on_enter_block(
            &mut m,
            "> ",
            Some(&Block::Quote {
                depth: 1,
                content: 2
            })
        ));
        assert_eq!(m.text(), "");

        // Nested empty quote removes every marker in one step.
        let mut m = EditorModel::new("> > ");
        m.move_to(0, 4, false);
        on_enter(&mut m, "> > ", false);
        assert_eq!(m.text(), "");

        // Non-empty quote continues the marker.
        let mut m = EditorModel::new("> q");
        m.move_to(0, 3, false);
        on_enter(&mut m, "> q", false);
        assert_eq!(m.text(), "> q\n> ");
    }

    #[test]
    fn tab_indents_list_items() {
        let mut m = EditorModel::new("- item");
        m.move_to(0, 3, false);
        on_tab(&mut m, "- item", false, 4);
        assert_eq!(m.text(), "    - item");
        on_tab(&mut m, "    - item", true, 4);
        assert_eq!(m.text(), "- item");
    }

    #[test]
    fn table_cells_split_on_pipes() {
        assert_eq!(table_cell_bounds("| a | b |"), vec![(1, 4), (5, 8)]);
        assert_eq!(table_cell_bounds("a | b"), vec![(0, 2), (3, 5)]);
        // `\|` is not a boundary.
        assert_eq!(table_cell_bounds("| a\\|b | c |").len(), 2);
        // Code spans do NOT shield pipes: GFM splits on every unescaped `|`
        // (the backslash is eaten by the table parser, not the code span) —
        // verified against pulldown-cmark, which is what the preview uses.
        assert_eq!(table_cell_bounds("| `a|b` | c |").len(), 3);
        // A backslash *run* before the pipe keeps the parity rule: `\\|`
        // is a literal backslash followed by a real boundary.
        assert_eq!(table_cell_bounds("| a\\\\|b | c |").len(), 3);
    }

    #[test]
    fn table_nav_moves_across_cells_and_rows() {
        let mut m = EditorModel::new("| a | b |\n| 1 | 2 |");
        let is_table = |l: usize| l < 2;
        m.move_to(0, 0, false);
        assert!(table_nav(&mut m, true, &is_table));
        assert_eq!(m.cursor(), Pos::new(0, 2));
        assert!(table_nav(&mut m, true, &is_table));
        assert_eq!(m.cursor(), Pos::new(0, 6));
        assert!(table_nav(&mut m, true, &is_table));
        assert_eq!(m.cursor(), Pos::new(1, 2));
        assert!(table_nav(&mut m, false, &is_table));
        assert_eq!(m.cursor(), Pos::new(0, 6));
    }

    #[test]
    fn table_nav_appends_row_past_the_end() {
        let mut m = EditorModel::new("| a |\n| 1 |");
        let is_table = |l: usize| l < 2;
        m.move_to(1, 2, false);
        assert!(table_nav(&mut m, true, &is_table));
        assert_eq!(m.text(), "| a |\n| 1 |\n|  |");
        assert_eq!(m.cursor(), Pos::new(2, 3));
    }

    #[test]
    fn table_insert_row_below_keeps_delimiter_glued() {
        let mut m = EditorModel::new("| a | b |\n|---|---|");
        m.move_to(0, 3, false);
        assert!(table_insert_row_below(&mut m));
        assert_eq!(m.text(), "| a | b |\n|---|---|\n|  |  |");
        assert_eq!(m.cursor(), Pos::new(2, 3));
    }

    #[test]
    fn word_stats_counts_chars_and_lines() {
        assert_eq!(word_stats(""), (0, 1));
        assert_eq!(word_stats("hello world"), (10, 1));
        assert_eq!(word_stats("你好世界"), (4, 1));
        assert_eq!(word_stats("hi 你好\n\nbye"), (7, 3));
    }

    #[test]
    fn backspace_strips_marker_at_content_start() {
        let mut m = EditorModel::new("- item");
        m.move_to(0, 2, false);
        assert!(backspace_marker(&mut m, "- item"));
        assert_eq!(m.text(), "item");
        let mut m = EditorModel::new("- item");
        m.move_to(0, 3, false);
        assert!(!backspace_marker(&mut m, "- item"));
    }

    #[test]
    fn task_toggle_rewrites_state_char() {
        let mut m = EditorModel::new("- [ ] todo");
        assert!(toggle_task(&mut m, "- [ ] todo", 0));
        assert_eq!(m.text(), "- [x] todo");
        assert!(toggle_task(&mut m, "- [x] todo", 0));
        assert_eq!(m.text(), "- [ ] todo");
        let mut m = EditorModel::new("- item");
        assert!(!toggle_task(&mut m, "- item", 0));
    }

    #[test]
    fn ordered_numbering_matches_preview() {
        use crate::editor::markdown_live::block::{DocState, classify};
        use crate::editor::markdown_live::layout::plan;

        // Plan each doc line (preview-mode) and collect the ordered display
        // numbers exactly like the render loop does.
        let numbers = |doc: &str| -> Vec<String> {
            let mut st = DocState::default();
            let mut counter = OrderedCounter::new();
            let mut out = Vec::new();
            for line in doc.split('\n') {
                let block = classify(line, &mut st);
                let p = plan(line, &block, None, false);
                if let Some(n) = counter.visit(&p.kind, list_cols(&p.kind)) {
                    out.push(format!("{n}."));
                }
            }
            out
        };
        // A blank line keeps a loose list going: sequential numbers.
        assert_eq!(numbers("1. a\n\n3. b"), vec!["1.", "2."]);
        // Nested lists restart at their own source number.
        assert_eq!(
            numbers("1. a\n   1. b\n   2. c\n2. d"),
            vec!["1.", "1.", "2.", "2."]
        );
        // A bullet item ends the ordered run: the next ordered list starts
        // from its own source number (CommonMark: a different marker type
        // begins a new list).
        assert_eq!(numbers("1. a\n- b\n1. c"), vec!["1.", "1."]);
        // Any non-list block row resets everything.
        assert_eq!(numbers("1. a\ntext\n5. b"), vec!["1.", "5."]);
        // Sibling ordered lists after a bullet child restart correctly.
        assert_eq!(numbers("1. a\n   - b\n   1. c"), vec!["1.", "1."]);
    }

    #[test]
    fn split_visual_rows() {
        assert_eq!(split_visual(&[], 0, 10), (0, 0));
        assert_eq!(split_visual(&[10], 2, 8), (0, 0));
        assert_eq!(split_visual(&[10], 2, 15), (0, 1));
        assert_eq!(split_visual(&[10], 12, 15), (1, 1));
        assert_eq!(split_visual(&[10], 10, 15), (1, 1));
        assert_eq!(split_visual(&[10], 2, 10), (0, 0));
        assert_eq!(split_visual(&[10], 10, 10), (1, 1));
    }

    #[test]
    fn line_selection_matches_editor_semantics() {
        let s = Pos::new(1, 2);
        let e = Pos::new(1, 5);
        assert_eq!(line_selection(s, e, 1, 9), Some((2, 5, false)));
        assert_eq!(
            line_selection(Pos::new(0, 3), Pos::new(2, 2), 1, 9),
            Some((0, 9, true))
        );
        assert_eq!(line_selection(s, e, 0, 9), None);
        assert_eq!(
            line_selection(Pos::new(0, 0), Pos::new(2, 2), 1, 0),
            Some((0, 0, true))
        );
    }

    #[test]
    fn scroll_adjust_reveals_target() {
        assert_eq!(scroll_adjust(-10.0, 100.0, 20.0, 40.0), -10.0);
        assert_eq!(scroll_adjust(-50.0, 100.0, 20.0, 40.0), -20.0);
        assert_eq!(scroll_adjust(0.0, 100.0, 150.0, 170.0), -70.0);
    }

    #[test]
    fn third_backtick_or_tilde_auto_closes_fence_and_enter_steps_in() {
        let mut m = EditorModel::new("``");
        m.move_to(0, 2, false);
        assert!(try_auto_close_fence_char(&mut m, '`', false));
        assert_eq!(m.text(), "```\n\n```");
        assert_eq!(m.cursor(), Pos::new(0, 3));

        // Typing language then pressing Enter steps into existing body line without duplicating fence.
        m.insert("rust");
        let opener = m.line(0).unwrap().to_string();
        let block = Block::Fence {
            open: true,
            lang: Some(std::sync::Arc::from("rust")),
        };
        assert!(on_enter_block(&mut m, &opener, Some(&block)));
        assert_eq!(m.text(), "```rust\n\n```");
        assert_eq!(m.cursor(), Pos::new(1, 0));

        // Inside an existing fence, typing the 3rd backtick does NOT auto-close.
        let mut m2 = EditorModel::new("~~");
        m2.move_to(0, 2, false);
        assert!(!try_auto_close_fence_char(&mut m2, '~', true));
        assert!(try_auto_close_fence_char(&mut m2, '~', false));
        assert_eq!(m2.text(), "~~~\n\n~~~");
    }

    #[test]
    fn fence_boundary_backspace_delete_and_exit() {
        // Non-empty fence: Backspace at first code line col 0 is protected (no-op).
        let mut m = EditorModel::new("```rs\nlet x = 1;\n```");
        m.move_to(1, 0, false);
        assert!(fence_protected_backspace(&mut m, 0, Some(2)));
        assert_eq!(m.text(), "```rs\nlet x = 1;\n```");

        // Delete at last code line EOL is protected.
        m.move_to(1, "let x = 1;".len(), false);
        assert!(fence_protected_delete(&m, 2));

        // Cmd+Enter exits fence block (appending a line at EOF).
        exit_fence_block(&mut m, 2);
        assert_eq!(m.text(), "```rs\nlet x = 1;\n```\n");
        assert_eq!(m.cursor(), Pos::new(3, 0));

        // Empty fence: Backspace at body line removes the whole empty block cleanly.
        let mut empty = EditorModel::new("```\n\n```");
        empty.move_to(1, 0, false);
        assert!(fence_protected_backspace(&mut empty, 0, Some(2)));
        assert_eq!(empty.text(), "");
    }

    #[test]
    fn cjk_markdown_shortcuts_convert_heading_quote_and_fence() {
        let mut m = EditorModel::new("＃＃");
        m.move_to(0, 2, false);
        assert!(try_cjk_markdown_shortcut(&mut m, ' ', false));
        assert_eq!(m.text(), "## ");
        assert_eq!(m.cursor(), Pos::new(0, 3));

        let mut q = EditorModel::new("》");
        q.move_to(0, 1, false);
        assert!(try_cjk_markdown_shortcut(&mut q, ' ', false));
        assert_eq!(q.text(), "> ");

        let mut f = EditorModel::new("··");
        f.move_to(0, 2, false);
        assert!(try_cjk_markdown_shortcut(&mut f, '·', false));
        assert_eq!(f.text(), "```\n\n```");
        assert_eq!(f.cursor(), Pos::new(0, 3));
        assert!(!try_cjk_markdown_shortcut(&mut f, '·', true));
    }

    #[test]
    fn backspace_unwraps_link_shell_but_not_image() {
        let mut m = EditorModel::new("see [DeepTerm](https://example.com) now");
        let end_col = "see [DeepTerm](https://example.com)".chars().count();
        m.move_to(0, end_col, false);
        assert!(backspace_unwrap_link(&mut m));
        assert_eq!(m.text(), "see DeepTerm now");
        assert_eq!(m.cursor(), Pos::new(0, "see DeepTerm".chars().count()));

        let mut img = EditorModel::new("![pic](a.png)");
        img.move_to(0, img.line(0).unwrap().chars().count(), false);
        assert!(!backspace_unwrap_link(&mut img));
        assert_eq!(img.text(), "![pic](a.png)");
    }
}
