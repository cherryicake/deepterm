//! LSP `Position` 与 `ropey::Rope` 的字节偏移互转。
//!
//! LSP 的 `character` 是 **UTF-16 code unit** 计数（我们只声明了这一种
//! `positionEncoding`），而编辑器内部一律用 UTF-8 字节偏移。这一层是唯一
//! 的换算点，所有协议转换都必须走它。
//!
//! 为什么不复用 app 侧的 `RopeExt`：那个 trait 挂在 `components::input`
//! 上，引入它会让本 crate 依赖 GUI 层。这里的实现只依赖 `ropey`，语义与
//! 之逐项一致（含越界钳制、行尾换行符排除、字符边界吸附）。

use lsp_types::{Position, Range};
use ropey::Rope;

/// 行内容的字节长度（不含行尾的 `\r` / `\n`）。
fn content_len(line: &ropey::RopeSlice<'_>) -> usize {
    let mut end = line.len();
    while end > 0 {
        match line.byte(end - 1) {
            b'\r' | b'\n' => end -= 1,
            _ => break,
        }
    }
    end
}

/// LSP `Position` → 字节偏移。
///
/// `line` 越界时钳到文本末尾（服务器给的过期位置不该 panic）；`character`
/// 按 UTF-16 计数前进，超出本行内容时钳到行尾（**不含**换行符，否则列会
/// 跨到下一行）。
#[must_use]
pub fn position_to_offset(rope: &Rope, position: Position) -> usize {
    let row = position.line as usize;
    if row >= rope.len_lines(ropey::LineType::LF) {
        return rope.len();
    }
    let line_start = rope.line_to_byte_idx(row, ropey::LineType::LF);
    let line_end = rope.line_to_byte_idx(row + 1, ropey::LineType::LF);
    let line = rope.slice(line_start..line_end);
    let content = content_len(&line);

    // 先把列钳到本行的 UTF-16 长度**再**换算：`utf16_to_byte_idx` 对越界列
    // 会 assert，服务器给的过期列不能直接喂进去。落在星体字符中间时它吸附
    // 到该字符**起点**（半个 emoji 不算一个字符位置）。
    let line_utf16_len = line.len_utf16();
    let character = (position.character as usize).min(line_utf16_len);
    let byte_col = line.utf16_to_byte_idx(character);
    // 再钳到行内容长度：`line` 可能带换行符，而列不该跨过它。
    (line_start + byte_col.min(content)).min(rope.len())
}

/// 字节偏移 → LSP `Position`。
///
/// `character` 输出 UTF-16 code unit 计数，与 [`position_to_offset`] 严格
/// 互逆：对任意字符边界偏移，往返得到原值。
#[must_use]
pub fn offset_to_position(rope: &Rope, offset: usize) -> Position {
    let offset = offset.min(rope.len());
    let row = rope.byte_to_line_idx(offset, ropey::LineType::LF);
    let line_start = rope.line_to_byte_idx(row, ropey::LineType::LF);
    let line = rope.line(row, ropey::LineType::LF);
    let content = content_len(&line);
    let byte_col = offset.saturating_sub(line_start).min(content);
    let character = line.byte_to_utf16_idx(byte_col);
    // LSP 的 `Position` 行列就是 `u32`，而 ropey 用 `usize`。超过 4G 行
    // 的文件不在支持范围内，这里的截断是有意为之（用 `try_from` 只会多
    // 一条不可达分支）。
    Position::new(row as u32, character as u32)
}

/// LSP `Range` → 字节区间。起点大于终点时交换：少数服务器在错误恢复路径
/// 上会给出反向区间，直接 `start..end` 会得到空区间并静默丢掉整条诊断。
#[must_use]
pub fn range_to_bytes(rope: &Rope, range: Range) -> std::ops::Range<usize> {
    let start = position_to_offset(rope, range.start);
    let end = position_to_offset(rope, range.end);
    if start > end { end..start } else { start..end }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rope(s: &str) -> Rope {
        Rope::from(s)
    }

    #[test]
    fn roundtrip_is_lossless_on_char_boundaries() {
        let text = rope("fn main() {\n    中文 ab\n}\n");
        for off in 0..=text.len() {
            if !text.is_char_boundary(off) {
                continue;
            }
            let pos = offset_to_position(&text, off);
            assert_eq!(position_to_offset(&text, pos), off, "offset {off} 往返");
        }
    }

    #[test]
    fn astral_chars_count_two_utf16_units() {
        let text = rope("😀x");
        // 😀 占 4 字节、2 个 UTF-16 code unit。
        assert_eq!(offset_to_position(&text, 4), Position::new(0, 2));
        assert_eq!(position_to_offset(&text, Position::new(0, 2)), 4);
        assert_eq!(
            position_to_offset(&text, Position::new(0, 1)),
            0,
            "半个星体字符吸附到起点"
        );
    }

    #[test]
    fn column_stops_before_the_newline() {
        let text = rope("ab\ncd");
        // character 超出第一行内容 → 停在行尾，不跨行。
        assert_eq!(position_to_offset(&text, Position::new(0, 99)), 2);
        assert_eq!(position_to_offset(&text, Position::new(1, 99)), 5);
    }

    #[test]
    fn out_of_range_line_clamps_to_end() {
        let text = rope("abc");
        assert_eq!(position_to_offset(&text, Position::new(9, 0)), 3);
    }

    #[test]
    fn reversed_range_is_normalized() {
        let text = rope("abcdef");
        let range = Range::new(Position::new(0, 4), Position::new(0, 1));
        assert_eq!(range_to_bytes(&text, range), 1..4);
    }
}
