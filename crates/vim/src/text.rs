//! Vim 引擎对 `Rope` 的最小文本扩展（不依赖 app 的 `RopeExt`）。
//!
//! 行边界口径与编辑器 `components::input::rope_ext::RopeExt` 一致：
//! `LineType::LF`、行内容不包含 `\r`/`\n`，所有偏移都是 UTF-8 字节偏移。

use std::ops::Range;

use ropey::{LineType, Rope};
use sum_tree::Bias;

/// 文本中的行列位置（仅 `row` 当前被引擎使用，保留 `column` 便于扩展）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VimPoint {
    pub row: usize,
    pub column: usize,
}

pub trait RopeExt {
    fn line_start_offset(&self, row: usize) -> usize;
    fn line_end_offset(&self, row: usize) -> usize;
    fn line_content_end_offset(&self, row: usize) -> usize;
    fn lines_len(&self) -> usize;
    fn offset_to_point(&self, offset: usize) -> VimPoint;
    fn clip_offset(&self, offset: usize, bias: Bias) -> usize;
}

impl RopeExt for Rope {
    fn line_start_offset(&self, row: usize) -> usize {
        if row >= self.lines_len() {
            return self.len();
        }
        self.line_to_byte_idx(row, LineType::LF)
    }

    fn line_end_offset(&self, row: usize) -> usize {
        if row > self.lines_len() {
            return self.len();
        }
        self.line_start_offset(row) + slice_line_len(self, row)
    }

    fn line_content_end_offset(&self, row: usize) -> usize {
        if row >= self.lines_len() {
            return self.len();
        }
        let line = self.line(row, LineType::LF);
        let mut end = line.len();
        while end > 0 {
            match line.byte(end - 1) {
                b'\r' | b'\n' => end -= 1,
                _ => break,
            }
        }
        self.line_start_offset(row) + end
    }

    fn lines_len(&self) -> usize {
        self.len_lines(LineType::LF)
    }

    fn offset_to_point(&self, offset: usize) -> VimPoint {
        let offset = self.clip_offset(offset, Bias::Left);
        let row = self.byte_to_line_idx(offset, LineType::LF);
        let line_start = self.line_to_byte_idx(row, LineType::LF);
        VimPoint {
            row,
            column: offset.saturating_sub(line_start),
        }
    }

    fn clip_offset(&self, offset: usize, bias: Bias) -> usize {
        if offset > self.len() {
            return self.len();
        }
        if self.is_char_boundary(offset) {
            return offset;
        }
        if bias == Bias::Left {
            self.floor_char_boundary(offset)
        } else {
            self.ceil_char_boundary(offset)
        }
    }
}

/// `slice_line(row).len()`：取行内容（含 `\r`、不含 `\n`）。
fn slice_line_len(rope: &Rope, row: usize) -> usize {
    if row >= rope.lines_len() {
        return 0;
    }
    let line = rope.line(row, LineType::LF);
    let mut end = line.len();
    if end > 0 && line.is_char_boundary(end - 1) && line.byte(end - 1) == b'\n' {
        end -= 1;
    }
    end
}

/// 词字符判定（与编辑器双击选词/同词高亮同一口径）。
pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// 光标处的词字节范围（要求光标在词内或紧贴词边界）。
///
/// 单个非 ASCII 字符（如孤立 CJK 单字）返回 `None`，避免噪音。
pub fn word_range_at(text: &Rope, offset: usize) -> Option<Range<usize>> {
    let len = text.len();
    let offset = text.clip_offset(offset.min(len), Bias::Left);
    let prev_is_word = if offset == 0 {
        false
    } else {
        let pb = text.clip_offset(offset - 1, Bias::Left);
        text.get_char(pb).is_ok_and(is_word_char)
    };
    let next_is_word = offset < len && text.get_char(offset).is_ok_and(is_word_char);
    if !prev_is_word && !next_is_word {
        return None;
    }
    let mut start = offset;
    while start > 0 {
        let pb = text.clip_offset(start - 1, Bias::Left);
        match text.get_char(pb) {
            Ok(c) if is_word_char(c) => start = pb,
            _ => break,
        }
    }
    let mut end = offset;
    while end < len {
        match text.get_char(end) {
            Ok(c) if is_word_char(c) => end += c.len_utf8(),
            _ => break,
        }
    }
    if start >= end {
        return None;
    }
    let mut chars = text.slice(start..end).chars();
    let first = chars.next();
    if chars.next().is_none() && first.is_some_and(|c| !c.is_ascii()) {
        return None;
    }
    Some(start..end)
}
