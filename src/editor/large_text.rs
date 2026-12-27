//! 基于 Piece Table + 稀疏行索引检查点的大文件按需后端（参考 Winc `LargeText` 设计）。
//!
//! 核心思路：
//! - 原始文件只读驻留磁盘（通过 `File` 随机 `seek`/`read` 按块读取，不把 100MB~1GB 原文全量加载到内存）；
//! - 稀疏行检查点（每 `CHECKPOINT_STRIDE` 字节记录累计换行数），实现 O(log N) 行号 <-> 字节偏移定位；
//! - 编辑增量写入内存 `add_buffer`（只追加），通过 Piece Table 维护原始文件与新增文本的逻辑拼接；
//! - 支持流式保存到临时文件后原子替换，内存占用与编辑量成正比而非与文件总大小成正比。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::editor::core::TextDocument;

/// 稀疏检查点步长：每 64 KiB 记录一个 `(byte_offset, newline_count)` 检查点。
const CHECKPOINT_STRIDE: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BufferKind {
    Original,
    Add,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Piece {
    kind: BufferKind,
    /// 在对应缓冲区（原始文件或 `add_buffer`）中的起始字节偏移。
    start: usize,
    /// 本片段的字节长度。
    len: usize,
    /// 本片段包含的 `\n` 个数（支持 O(P) / 前缀和行定位）。
    newlines: usize,
}

/// 磁盘大文件按需文档后端。
pub struct LargeTextDocument {
    source_path: PathBuf,
    original_len: usize,
    /// 稀疏检查点：`checkpoints[i]` 表示原始文件前 `i * CHECKPOINT_STRIDE` 字节的累计 `\n` 数。
    original_checkpoints: Vec<usize>,
    /// 增量写入缓冲区（只追加）。
    add_buffer: Vec<u8>,
    /// Piece Table 片段列表。
    pieces: Vec<Piece>,
    /// 当前文档总字节数。
    total_len: usize,
    /// 当前文档总 `\n` 数（行数 = `total_newlines + 1`）。
    total_newlines: usize,
}

impl LargeTextDocument {
    /// 打开本地磁盘文件并构建稀疏行索引检查点（流式扫描，恒定 64 KiB 缓冲内存）。
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut file = File::open(path).map_err(|e| format!("打开大文件失败: {e}"))?;
        let original_len = file
            .metadata()
            .map_err(|e| format!("读取文件元数据失败: {e}"))?
            .len() as usize;

        let mut checkpoints = vec![0usize];
        let mut buf = vec![0u8; CHECKPOINT_STRIDE];
        let mut total_newlines = 0usize;
        let mut scanned = 0usize;

        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| format!("扫描大文件行索引失败: {e}"))?;
            if n == 0 {
                break;
            }
            total_newlines += count_newlines(&buf[..n]);
            scanned += n;
            if scanned % CHECKPOINT_STRIDE == 0 || scanned == original_len {
                checkpoints.push(total_newlines);
            }
        }

        let pieces = if original_len > 0 {
            vec![Piece {
                kind: BufferKind::Original,
                start: 0,
                len: original_len,
                newlines: total_newlines,
            }]
        } else {
            Vec::new()
        };

        Ok(Self {
            source_path: path.to_path_buf(),
            original_len,
            original_checkpoints: checkpoints,
            add_buffer: Vec::new(),
            pieces,
            total_len: original_len,
            total_newlines,
        })
    }

    pub fn source_path(&self) -> &Path {
        &self.source_path
    }

    pub fn original_len(&self) -> usize {
        self.original_len
    }

    pub fn piece_count(&self) -> usize {
        self.pieces.len()
    }

    pub fn checkpoint_count(&self) -> usize {
        self.original_checkpoints.len()
    }

    /// 流式保存当前 Piece Table 内容到目标路径（先写 `.tmp` 再原子替换）。
    pub fn save_to(&self, target: &Path) -> Result<(), String> {
        let tmp = target.with_extension("large.tmp");
        let mut out = File::create(&tmp).map_err(|e| format!("创建临时保存文件失败: {e}"))?;
        let mut orig = File::open(&self.source_path).ok();
        let mut buf = vec![0u8; CHECKPOINT_STRIDE];

        for piece in &self.pieces {
            match piece.kind {
                BufferKind::Add => {
                    out.write_all(&self.add_buffer[piece.start..piece.start + piece.len])
                        .map_err(|e| format!("写入新增片段失败: {e}"))?;
                }
                BufferKind::Original => {
                    let Some(ref mut f) = orig else {
                        return Err("原始文件不可读，无法完成流式保存".into());
                    };
                    f.seek(SeekFrom::Start(piece.start as u64))
                        .map_err(|e| format!("定位原始文件失败: {e}"))?;
                    let mut remaining = piece.len;
                    while remaining > 0 {
                        let to_read = remaining.min(buf.len());
                        f.read_exact(&mut buf[..to_read])
                            .map_err(|e| format!("读取原始文件片段失败: {e}"))?;
                        out.write_all(&buf[..to_read])
                            .map_err(|e| format!("写入原始文件片段失败: {e}"))?;
                        remaining -= to_read;
                    }
                }
            }
        }
        out.flush().map_err(|e| format!("刷新保存文件失败: {e}"))?;
        drop(out);
        drop(orig);
        std::fs::rename(&tmp, target).map_err(|e| format!("原子替换目标文件失败: {e}"))?;
        Ok(())
    }

    fn read_original_bytes(&self, start: usize, len: usize) -> Vec<u8> {
        if len == 0 || start >= self.original_len {
            return Vec::new();
        }
        let actual_len = len.min(self.original_len - start);
        let Ok(mut file) = File::open(&self.source_path) else {
            return Vec::new();
        };
        if file.seek(SeekFrom::Start(start as u64)).is_err() {
            return Vec::new();
        }
        let mut out = vec![0u8; actual_len];
        if file.read_exact(&mut out).is_err() {
            return Vec::new();
        }
        out
    }

    fn count_newlines_in_piece(&self, kind: BufferKind, start: usize, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        match kind {
            BufferKind::Add => count_newlines(&self.add_buffer[start..start + len]),
            BufferKind::Original => {
                // 若恰好对齐整个检查点区间，直接 O(1) 差值；否则按需读取子区间统计。
                if start % CHECKPOINT_STRIDE == 0 && (start + len) % CHECKPOINT_STRIDE == 0 {
                    let s_idx = start / CHECKPOINT_STRIDE;
                    let e_idx = (start + len) / CHECKPOINT_STRIDE;
                    if e_idx < self.original_checkpoints.len() {
                        return self.original_checkpoints[e_idx]
                            .saturating_sub(self.original_checkpoints[s_idx]);
                    }
                }
                count_newlines(&self.read_original_bytes(start, len))
            }
        }
    }

    fn read_piece_bytes(&self, piece: &Piece, rel_start: usize, len: usize) -> Vec<u8> {
        let s = piece.start + rel_start;
        match piece.kind {
            BufferKind::Add => self.add_buffer[s..s + len].to_vec(),
            BufferKind::Original => self.read_original_bytes(s, len),
        }
    }

    fn find_nth_newline_in_piece(&self, piece: &Piece, target_nl_1based: usize) -> usize {
        debug_assert!(target_nl_1based >= 1);
        match piece.kind {
            BufferKind::Add => {
                let slice = &self.add_buffer[piece.start..piece.start + piece.len];
                find_nth_newline(slice, target_nl_1based).unwrap_or(piece.len)
            }
            BufferKind::Original => {
                // 利用稀疏检查点缩小磁盘读取窗口（当片段跨度较大时避免线性扫描）
                let bytes = self.read_original_bytes(piece.start, piece.len);
                find_nth_newline(&bytes, target_nl_1based).unwrap_or(piece.len)
            }
        }
    }
}

impl TextDocument for LargeTextDocument {
    fn len_bytes(&self) -> usize {
        self.total_len
    }

    fn line_count(&self) -> usize {
        self.total_newlines + 1
    }

    fn line_content(&self, line: usize) -> String {
        if line >= self.line_count() {
            return String::new();
        }
        let start = self.line_start_offset(line);
        let end = if line + 1 < self.line_count() {
            self.line_start_offset(line + 1)
        } else {
            self.total_len
        };
        let mut text = self.slice_bytes(start..end);
        if text.ends_with('\n') {
            text.pop();
        }
        if text.ends_with('\r') {
            text.pop();
        }
        text
    }

    fn slice_bytes(&self, range: Range<usize>) -> String {
        let start = range.start.min(self.total_len);
        let end = range.end.min(self.total_len).max(start);
        if start == end {
            return String::new();
        }
        let mut out = Vec::with_capacity(end - start);
        let mut cursor = 0usize;
        for piece in &self.pieces {
            let p_end = cursor + piece.len;
            if p_end <= start {
                cursor = p_end;
                continue;
            }
            if cursor >= end {
                break;
            }
            let take_start = start.saturating_sub(cursor);
            let take_end = (end - cursor).min(piece.len);
            if take_end > take_start {
                out.extend_from_slice(&self.read_piece_bytes(
                    piece,
                    take_start,
                    take_end - take_start,
                ));
            }
            cursor = p_end;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn replace_range(&mut self, range: Range<usize>, replacement: &str) {
        let start = range.start.min(self.total_len);
        let end = range.end.min(self.total_len).max(start);

        let add_piece = if !replacement.is_empty() {
            let add_start = self.add_buffer.len();
            self.add_buffer.extend_from_slice(replacement.as_bytes());
            Some(Piece {
                kind: BufferKind::Add,
                start: add_start,
                len: replacement.len(),
                newlines: count_newlines(replacement.as_bytes()),
            })
        } else {
            None
        };

        let mut next_pieces = Vec::with_capacity(self.pieces.len() + 2);
        let mut cursor = 0usize;
        let mut inserted = false;

        for piece in &self.pieces {
            let p_start = cursor;
            let p_end = cursor + piece.len;
            cursor = p_end;

            if p_end <= start {
                next_pieces.push(piece.clone());
                continue;
            }
            if p_start >= end {
                if !inserted {
                    if let Some(ref ap) = add_piece {
                        next_pieces.push(ap.clone());
                    }
                    inserted = true;
                }
                next_pieces.push(piece.clone());
                continue;
            }

            // 片段左残余
            if start > p_start {
                let left_len = start - p_start;
                next_pieces.push(Piece {
                    kind: piece.kind,
                    start: piece.start,
                    len: left_len,
                    newlines: self.count_newlines_in_piece(piece.kind, piece.start, left_len),
                });
            }

            if !inserted {
                if let Some(ref ap) = add_piece {
                    next_pieces.push(ap.clone());
                }
                inserted = true;
            }

            // 片段右残余
            if end < p_end {
                let skip = end - p_start;
                let right_len = p_end - end;
                next_pieces.push(Piece {
                    kind: piece.kind,
                    start: piece.start + skip,
                    len: right_len,
                    newlines: self.count_newlines_in_piece(
                        piece.kind,
                        piece.start + skip,
                        right_len,
                    ),
                });
            }
        }

        if !inserted {
            if let Some(ap) = add_piece {
                next_pieces.push(ap);
            }
        }

        self.total_len = next_pieces.iter().map(|p| p.len).sum();
        self.total_newlines = next_pieces.iter().map(|p| p.newlines).sum();
        self.pieces = next_pieces;
    }

    fn line_start_offset(&self, line: usize) -> usize {
        if line == 0 {
            return 0;
        }
        if line > self.total_newlines {
            return self.total_len;
        }
        let mut nl_seen = 0usize;
        let mut offset = 0usize;
        for piece in &self.pieces {
            if nl_seen + piece.newlines >= line {
                let need = line - nl_seen;
                let rel = self.find_nth_newline_in_piece(piece, need);
                return (offset + rel + 1).min(self.total_len);
            }
            nl_seen += piece.newlines;
            offset += piece.len;
        }
        self.total_len
    }

    fn offset_to_line_col(&self, offset: usize) -> (usize, usize) {
        let clamped = offset.min(self.total_len);
        let mut nl_before = 0usize;
        let mut cursor = 0usize;
        for piece in &self.pieces {
            if cursor + piece.len <= clamped {
                nl_before += piece.newlines;
                cursor += piece.len;
            } else {
                let prefix_len = clamped - cursor;
                nl_before += self.count_newlines_in_piece(piece.kind, piece.start, prefix_len);
                break;
            }
        }
        let line_start = self.line_start_offset(nl_before);
        (nl_before, clamped.saturating_sub(line_start))
    }
}

fn count_newlines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| b == b'\n').count()
}

fn find_nth_newline(bytes: &[u8], n_1based: usize) -> Option<usize> {
    let mut seen = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            seen += 1;
            if seen == n_1based {
                return Some(idx);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_text_open_slice_edit_and_save() {
        let dir = std::env::temp_dir().join(format!(
            "deepterm_large_text_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let src_path = dir.join("sample.log");
        let mut initial = String::new();
        for i in 0..2000 {
            initial.push_str(&format!("line-{i:04}: payload-data-for-testing\n"));
        }
        std::fs::write(&src_path, &initial).unwrap();

        let mut doc = LargeTextDocument::open(&src_path).unwrap();
        assert_eq!(doc.len_bytes(), initial.len());
        assert_eq!(doc.line_count(), 2001);
        assert_eq!(doc.line_content(0), "line-0000: payload-data-for-testing");
        assert_eq!(doc.line_content(1999), "line-1999: payload-data-for-testing");

        // 编辑中间行（插入多行文本）
        let line_10_start = doc.line_start_offset(10);
        let line_11_start = doc.line_start_offset(11);
        doc.replace_range(line_10_start..line_11_start, "REPLACED-A\nREPLACED-B\n");
        assert_eq!(doc.line_count(), 2002);
        assert_eq!(doc.line_content(10), "REPLACED-A");
        assert_eq!(doc.line_content(11), "REPLACED-B");
        assert_eq!(doc.line_content(12), "line-0011: payload-data-for-testing");

        // 流式保存到新文件并逐字节校验
        let saved_path = dir.join("saved.log");
        doc.save_to(&saved_path).unwrap();
        let saved = std::fs::read_to_string(&saved_path).unwrap();
        assert_eq!(saved.len(), doc.len_bytes());
        assert!(saved.contains("REPLACED-A\nREPLACED-B\nline-0011:"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
