//! Inline Markdown formatting toggles (pure logic, byte offsets).
//!
//! Ported from Winc `winc-preview/src/markdown/format.rs`. The pure `toggle`
//! returns an edit description for one line; [`toggle_wrap`] applies it to
//! a live [`EditorModel`] selection (converting char columns ↔ bytes).

use std::ops::Range;

use crate::editor::markdown_live::layout::{byte_for_col, col_for_byte};
use crate::editor::markdown_live::model::EditorModel;
#[cfg(test)]
use crate::editor::markdown_live::model::Pos;

/// One edit description: replace `range` (byte offsets in the line) with
/// `text`, then select `select` (byte offsets in the resulting line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toggle {
    pub range: Range<usize>,
    pub text: String,
    pub select: Range<usize>,
}

/// Whether `selection` on `line` already has `mark` active (toggling removes it).
pub fn active(line: &str, selection: Range<usize>, mark: &str) -> bool {
    if selection.is_empty() || mark.is_empty() {
        return false;
    }
    let t = toggle(line, selection, mark);
    t.text.len() < t.range.len()
}

/// Description of toggling `mark` (`**`, `*`, `` ` ``, `~~`, `==`) on
/// `selection` within `line` (no trailing newline).
///
/// - Selected text already wrapped by the mark (outside or inside the
///   selection) → remove the marks.
/// - Otherwise wrap the selected core text; spaces at the ends of the
///   selection stay outside the marks (`" word "` → `" **word** "`).
/// - Empty selection: inside a symmetric pair → remove it; immediately
///   before a closing mark → skip it; otherwise insert a pair and park the
///   caret between the marks.
///
/// # Panics
/// Panics for an empty `mark` or a selection that does not fall on UTF-8
/// character boundaries.
pub fn toggle(line: &str, selection: Range<usize>, mark: &str) -> Toggle {
    assert!(!mark.is_empty(), "mark must not be empty");
    let (c, n) = (mark.as_bytes()[0], mark.len());
    let run = |text: &str, back: bool| {
        let same = |b: &u8| *b == c;
        if back {
            text.bytes().rev().take_while(same).count()
        } else {
            text.bytes().take_while(same).count()
        }
    };
    // A run of marker chars may contain several formats: one `*` is italic,
    // two are bold, three are both.
    let marked = |count: usize| if n == 1 { count % 2 == 1 } else { count >= n };
    let (start, end) = (selection.start, selection.end);
    assert!(line.is_char_boundary(start) && line.is_char_boundary(end));
    let before = marked(run(&line[..start], true));
    let after = marked(run(&line[end..], false));
    if start == end {
        return if before && after {
            Toggle {
                range: start - n..end + n,
                text: String::new(),
                select: start - n..start - n,
            }
        } else if after {
            Toggle {
                range: start..start,
                text: String::new(),
                select: start + n..start + n,
            }
        } else {
            Toggle {
                range: start..start,
                text: mark.repeat(2),
                select: start + n..start + n,
            }
        };
    }
    let inner = &line[start..end];
    if before && after {
        return Toggle {
            range: start - n..end + n,
            text: inner.to_owned(),
            select: start - n..end - n,
        };
    }
    if inner.len() >= 2 * n && marked(run(inner, false)) && marked(run(inner, true)) {
        let text = &inner[n..inner.len() - n];
        return Toggle {
            range: start..end,
            text: text.to_owned(),
            select: start..start + text.len(),
        };
    }
    let lead = inner.len() - inner.trim_start().len();
    let core = inner.trim();
    if core.is_empty() {
        return Toggle {
            range: start..end,
            text: format!("{mark}{inner}{mark}"),
            select: start + n..end + n,
        };
    }
    let tail = &inner[lead + core.len()..];
    Toggle {
        range: start..end,
        text: format!("{}{mark}{core}{mark}{tail}", &inner[..lead]),
        select: start + lead + n..start + lead + n + core.len(),
    }
}

/// Toggle `mark` on the current selection (or word at caret) of `model`.
/// Multiline selections are handled as a no-op. Always returns true when
/// called (read-only / source-only guards live in the caller).
pub fn toggle_wrap(model: &mut EditorModel, mark: &str) -> bool {
    if mark.is_empty() {
        return false;
    }
    if model.selection().is_none() {
        model.select_word();
    }
    let Some((s, e)) = model.selection() else {
        // Empty spot (blank line / no word): insert a pair and park inside,
        // or strip/skip an existing marker pair around the caret.
        let cur = model.cursor();
        let line = model.line(cur.line).unwrap_or("").to_string();
        let chars = line.chars().count();
        let byte = byte_for_col(&line, cur.col.min(chars));
        let t = toggle(&line, byte..byte, mark);
        apply_toggle(model, cur.line, &t);
        return true;
    };
    if s.line != e.line {
        return true;
    }
    let line = model.line(s.line).unwrap_or("").to_string();
    let chars = line.chars().count();
    let bs = byte_for_col(&line, s.col.min(chars));
    let be = byte_for_col(&line, e.col.min(chars));
    let t = toggle(&line, bs..be, mark);
    apply_toggle(model, s.line, &t);
    true
}

fn apply_toggle(model: &mut EditorModel, line_no: usize, t: &Toggle) {
    let old = model.line(line_no).unwrap_or("").to_string();
    let old_chars = old.chars().count();
    let start = col_for_byte(&old, t.range.start);
    let end = col_for_byte(&old, t.range.end).min(old_chars);
    model.move_to(line_no, start, false);
    model.move_to(line_no, end, true);
    model.insert(&t.text);
    let new_line = model.line(line_no).unwrap_or("").to_string();
    let new_chars = new_line.chars().count();
    let a = col_for_byte(&new_line, t.select.start.min(new_line.len())).min(new_chars);
    let b = col_for_byte(&new_line, t.select.end.min(new_line.len())).min(new_chars);
    if a == b {
        model.move_to(line_no, a, false);
    } else {
        model.move_to(line_no, a, false);
        model.move_to(line_no, b, true);
    }
}

/// Wrap the selection as `[sel]()` (caret into parens) or insert `[]()`
/// (caret into brackets). Single-line selections only; caller checks.
pub fn insert_link(model: &mut EditorModel) -> bool {
    match model.selection() {
        Some((s, e)) if s.line == e.line => {
            let cur = e;
            model.insert("]()");
            // Re-select original + brackets: insert `[` at start.
            model.move_to(s.line, s.col, false);
            model.insert("[");
            // Park caret inside parens: end moved by `[` (1) + `]()` (3).
            model.move_to(cur.line, cur.col + 1 + 3 - 1, false);
            true
        }
        _ => {
            model.insert("[]()");
            let cur = model.cursor();
            model.move_to(cur.line, cur.col.saturating_sub(3), false);
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_leaves_edge_spaces_outside_marks() {
        let t = toggle("say  hello world  now", 5..18, "**");
        assert_eq!(t.text, "**hello world**  ");
        assert_eq!(t.range, 5..18);
        // Resulting line: "say  **hello world**   now"
        let line = "say  hello world  now";
        let mut out = line.to_string();
        out.replace_range(t.range.clone(), &t.text);
        assert_eq!(&out[t.select.clone()], "hello world");
    }

    #[test]
    fn toggle_removes_marks_inside_and_around_selection() {
        // Selection includes the markers.
        let t = toggle("a **bold** b", 2..10, "**");
        assert_eq!(t.text, "bold");
        assert_eq!(t.select, 2..6);
        // Selection sits inside the markers.
        let t = toggle("a **bold** b", 4..8, "**");
        assert_eq!(t.range, 2..10);
        assert_eq!(t.text, "bold");
        assert_eq!(t.select, 2..6);
        // Inline code / strike / highlight marks work the same way.
        for (line, sel, mark, want) in [
            ("use `code`", 5..9, "`", "code"),
            ("~~gone~~", 2..6, "~~", "gone"),
            ("==hi==", 2..4, "==", "hi"),
        ] {
            let t = toggle(line, sel, mark);
            assert_eq!(t.text, want, "{line}");
        }
    }

    #[test]
    fn toggle_empty_selection_inserts_removes_or_skips() {
        // Plain caret: insert pair, caret between the marks.
        let t = toggle("ab", 1..1, "**");
        assert_eq!(t.text, "****");
        assert_eq!(t.select, 3..3);
        // Caret inside an existing pair: remove both marks.
        let t = toggle("****", 2..2, "**");
        assert_eq!(t.text, "");
        assert_eq!(t.range, 0..4);
        // Caret right before an opening pair: skip over the opening mark.
        let t = toggle("**ab", 0..0, "**");
        assert_eq!(t.text, "");
        assert_eq!(t.select, 2..2);
    }

    #[test]
    fn toggle_wrap_word_and_model_selection() {
        let mut m = EditorModel::new("hello world");
        m.move_to(0, 3, false);
        assert!(toggle_wrap(&mut m, "**"));
        assert_eq!(m.text(), "**hello** world");
        assert_eq!(m.selection(), Some((Pos::new(0, 2), Pos::new(0, 7))));
        // Toggle again removes it (selection inside marks).
        assert!(toggle_wrap(&mut m, "**"));
        assert_eq!(m.text(), "hello world");

        // Empty line: insert a pair and park the caret inside.
        let mut m = EditorModel::new("");
        assert!(toggle_wrap(&mut m, "~~"));
        assert_eq!(m.text(), "~~~~");
        assert_eq!(m.cursor(), Pos::new(0, 2));

        let mut m = EditorModel::new("abc");
        m.move_to(0, 1, false);
        m.move_to(0, 2, true);
        assert!(toggle_wrap(&mut m, "=="));
        assert_eq!(m.text(), "a==b==c");
    }
}
