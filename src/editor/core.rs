//! 无头编辑器文档核心抽象（`editor-core` 解耦层）。
//!
//! 将文档存储、行索引、增量编辑、行尾检测与缩进探测从 GPUI 视图组件
//! （`components/input`）中解耦出来，使小文件（`RopeDocument`）与超大文件
//! （`LargeTextDocument`）共享统一接口，并可在无窗口/无 GPUI 环境下独立测试与复用。

use std::ops::Range;

use ropey::Rope;

use crate::components::input::rope_ext::RopeExt as _;
use crate::editor::indent_detect::{EndOfLine, ResolvedIndentConfig, resolve_indent_config};

/// 编辑器文档存储后端的统一抽象。
pub trait TextDocument {
    /// 文档总字节数。
    fn len_bytes(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len_bytes() == 0
    }

    /// 文档总行数（至少为 1）。
    fn line_count(&self) -> usize;

    /// 获取指定 0-based 行（不含尾部换行符）的内容。
    fn line_content(&self, line: usize) -> String;

    /// 读取指定字节范围的 UTF-8 切片（越界自动裁剪到字符边界）。
    fn slice_bytes(&self, range: Range<usize>) -> String;

    /// 替换指定字节范围的文本。
    fn replace_range(&mut self, range: Range<usize>, replacement: &str);

    /// 返回指定 0-based 行的起始字节偏移。
    fn line_start_offset(&self, line: usize) -> usize;

    /// 返回字节偏移对应的 `(line, col_bytes)`（均 0-based）。
    fn offset_to_line_col(&self, offset: usize) -> (usize, usize);

    /// 检测文档当前使用的主换行符（O(1) 均摊）。
    fn detect_eol(&self) -> EndOfLine {
        let sample = self.slice_bytes(0..self.len_bytes().min(4096));
        if sample.contains("\r\n") {
            EndOfLine::CrLf
        } else if sample.contains('\r') && !sample.contains('\n') {
            EndOfLine::Cr
        } else {
            EndOfLine::Lf
        }
    }
}

/// 基于 `ropey::Rope` 的内存文档后端（默认用于 <= 20MB 的常规源码文件）。
#[derive(Clone, Debug, Default)]
pub struct RopeDocument {
    rope: Rope,
    version: u64,
}

impl RopeDocument {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(text: &str) -> Self {
        Self {
            rope: Rope::from(text),
            version: 0,
        }
    }

    pub fn from_rope(rope: Rope) -> Self {
        Self { rope, version: 0 }
    }

    pub fn rope(&self) -> &Rope {
        &self.rope
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn resolve_indent(
        &self,
        path: Option<&std::path::Path>,
        fallback: crate::components::input::TabSize,
    ) -> ResolvedIndentConfig {
        let sample = self.slice_bytes(0..self.len_bytes().min(64 * 1024));
        resolve_indent_config(path, &sample, fallback)
    }
}

impl TextDocument for RopeDocument {
    fn len_bytes(&self) -> usize {
        self.rope.len()
    }

    fn line_count(&self) -> usize {
        self.rope.lines_len().max(1)
    }

    fn line_content(&self, line: usize) -> String {
        if line >= self.rope.lines_len() {
            return String::new();
        }
        self.rope.line_content(line).to_string()
    }

    fn slice_bytes(&self, range: Range<usize>) -> String {
        let len = self.rope.len();
        let start = self
            .rope
            .clip_offset(range.start.min(len), sum_tree::Bias::Left);
        let end = self
            .rope
            .clip_offset(range.end.min(len), sum_tree::Bias::Right)
            .max(start);
        self.rope.slice(start..end).to_string()
    }

    fn replace_range(&mut self, range: Range<usize>, replacement: &str) {
        let len = self.rope.len();
        let start = self
            .rope
            .clip_offset(range.start.min(len), sum_tree::Bias::Left);
        let end = self
            .rope
            .clip_offset(range.end.min(len), sum_tree::Bias::Right)
            .max(start);
        self.rope.replace(start..end, replacement);
        self.version = self.version.wrapping_add(1);
    }

    fn line_start_offset(&self, line: usize) -> usize {
        self.rope.line_start_offset(line)
    }

    fn offset_to_line_col(&self, offset: usize) -> (usize, usize) {
        let clamped = self
            .rope
            .clip_offset(offset.min(self.rope.len()), sum_tree::Bias::Left);
        let pos = self.rope.offset_to_position(clamped);
        let line_start = self.rope.line_start_offset(pos.line as usize);
        (pos.line as usize, clamped.saturating_sub(line_start))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rope_document_basic_ops() {
        let mut doc = RopeDocument::from_str("hello\nworld\n");
        assert_eq!(doc.line_count(), 3);
        assert_eq!(doc.line_content(0), "hello");
        assert_eq!(doc.line_content(1), "world");
        assert_eq!(doc.detect_eol(), EndOfLine::Lf);

        doc.replace_range(6..11, "deepterm");
        assert_eq!(doc.line_content(1), "deepterm");
        assert_eq!(doc.version(), 1);
        assert_eq!(doc.offset_to_line_col(6), (1, 0));
    }
}
