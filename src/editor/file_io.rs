//! 编辑器文件读写、大小/二进制安全检查与零分配行尾比较模块。
//!
//! 从单体 `editor.rs` 中按职责拆分出的 I/O 子模块，供本地/SFTP 打开、重载与脏检查共用。

use std::path::Path;

use crate::editor::encoding::{self, FileEncoding};
use crate::ssh::SshConnectionConfig;

/// 后台加载得到的文件内容：解码后的文本 + 检测到的编码 + 只读标记 + 可选大文件提示。
pub(crate) struct LoadedText {
    pub text: String,
    pub encoding: FileEncoding,
    pub read_only: bool,
    pub remote_stamp: Option<crate::ssh::sftp_fs::RemoteFileStamp>,
    /// 超过 20 MB 自动切换 `LargeTextDocument` 只读预览模式时的提示文案。
    pub large_file_note: Option<String>,
}

/// 编辑器允许全量内存加载的最大文件（字节）。超过后本地文件自动切入 `LargeTextDocument` 按需只读预览。
pub(crate) const MAX_EDITOR_FILE_MB: usize = 20;
pub(crate) const MAX_EDITOR_FILE_BYTES: usize = MAX_EDITOR_FILE_MB * 1024 * 1024;
/// 大文件只读预览首屏窗口大小（2 MiB）。
const LARGE_FILE_PREVIEW_BYTES: usize = 2 * 1024 * 1024;

/// 读取并解码本地文件字节（后台线程调用）。
pub(crate) fn load_local_text(path: &Path) -> Result<LoadedText, String> {
    // 超过 20 MB 的本地文本文件：先抽检前 8 KiB 排除二进制，再自动切入 LargeTextDocument 只读预览。
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len() > MAX_EDITOR_FILE_BYTES as u64
    {
        return load_large_local_preview(path, meta.len());
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_EDITOR_FILE_BYTES {
        return load_large_local_preview(path, bytes.len() as u64);
    }
    if crate::ssh::sftp_fs::is_binary_bytes(&bytes) {
        return Err("二进制文件，无法作为文本编辑".to_string());
    }
    let decoded = encoding::decode_bytes(&bytes);
    let read_only = std::fs::metadata(path)
        .map(|m| m.permissions().readonly())
        .unwrap_or(false);
    Ok(LoadedText {
        text: decoded.text,
        encoding: decoded.encoding,
        read_only,
        remote_stamp: None,
        large_file_note: None,
    })
}

/// 超过 20 MB 的本地文件自动走 `LargeTextDocument` 稀疏行索引 + 首屏 2 MB 只读预览。
fn load_large_local_preview(path: &Path, total_bytes: u64) -> Result<LoadedText, String> {
    use std::io::Read as _;
    use crate::editor::core::TextDocument as _;

    let mut head = vec![0u8; 8192];
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let n = f.read(&mut head).map_err(|e| e.to_string())?;
    if crate::ssh::sftp_fs::is_binary_bytes(&head[..n]) {
        return Err("二进制文件，无法作为文本编辑".to_string());
    }
    drop(f);

    let doc = crate::editor::large_text::LargeTextDocument::open(path)?;
    let total_lines = doc.line_count();
    let preview_len = doc.len_bytes().min(LARGE_FILE_PREVIEW_BYTES);
    let preview_text = doc.slice_bytes(0..preview_len);
    let mb = total_bytes as f64 / (1024.0 * 1024.0);
    Ok(LoadedText {
        text: preview_text,
        encoding: FileEncoding::Utf8,
        read_only: true,
        remote_stamp: None,
        large_file_note: Some(format!(
            "大文件只读预览（共 {mb:.1} MB / {total_lines} 行，当前已按需加载前 2 MB）"
        )),
    })
}

/// 读取并解码远端 SFTP 文件（先 `stat` 预检大小，>20MB 直接拒绝）。
pub(crate) fn load_remote_text(
    config: &SshConnectionConfig,
    path: &str,
) -> Result<LoadedText, String> {
    log::info!("remote-open: metadata start {path}");
    let mut remote_stamp = None;
    if let Ok(meta) = crate::ssh::sftp_fs::metadata(config, path) {
        if meta.size > MAX_EDITOR_FILE_BYTES as u64 {
            return Err(format!(
                "文件过大（{} MB），超过 {MAX_EDITOR_FILE_MB} MB 限制",
                meta.size / (1024 * 1024)
            ));
        }
        remote_stamp = Some(crate::ssh::sftp_fs::RemoteFileStamp::from(&meta));
    }
    log::info!("remote-open: read start {path}");
    let bytes = crate::ssh::sftp_fs::read_file_bytes(config, path)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "文件不存在或为空".to_string())?;
    log::info!("remote-open: read finished {path} len={}", bytes.len());
    if bytes.len() > MAX_EDITOR_FILE_BYTES {
        return Err(format!(
            "文件过大（{} MB），超过 {MAX_EDITOR_FILE_MB} MB 限制",
            bytes.len() / (1024 * 1024)
        ));
    }
    if crate::ssh::sftp_fs::is_binary_bytes(&bytes) {
        return Err("二进制文件，无法作为文本编辑".to_string());
    }
    let decoded = encoding::decode_bytes(&bytes);
    Ok(LoadedText {
        text: decoded.text,
        encoding: decoded.encoding,
        read_only: false,
        remote_stamp,
        large_file_note: None,
    })
}

/// 零拷贝检测 Rope 是否使用 CRLF 行尾（仅扫描到首个换行符，O(1) 均摊）。
pub(crate) fn rope_uses_crlf(text: &ropey::Rope) -> bool {
    let mut prev_cr = false;
    for chunk in text.chunks() {
        for &b in chunk.as_bytes() {
            if b == b'\n' {
                return prev_cr;
            }
            prev_cr = b == b'\r';
        }
    }
    false
}

/// 编辑器文本与磁盘基线是否等价（`file_is_dirty` 等比较的统一口径）。
pub(crate) fn content_matches_baseline(text: &str, original: &str, is_live: bool) -> bool {
    match text == original {
        true => true,
        false if !is_live => false,
        false => eq_ignoring_cr(text, original),
    }
}

/// `a` 与 `b` 在忽略所有 `\r` 字节后是否相等。零分配、单遍。
pub(crate) fn eq_ignoring_cr(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0usize, 0usize);
    let (mut next_a, mut next_b): (Option<usize>, Option<usize>) = (None, None);
    loop {
        while i < a.len() && a[i] == b'\r' {
            i += 1;
        }
        while j < b.len() && b[j] == b'\r' {
            j += 1;
        }
        if i == a.len() || j == b.len() {
            return i == a.len() && j == b.len();
        }
        if next_a.is_none_or(|k| k < i) {
            next_a = Some(memchr::memchr(b'\r', &a[i..]).map_or(a.len(), |k| i + k));
        }
        if next_b.is_none_or(|k| k < j) {
            next_b = Some(memchr::memchr(b'\r', &b[j..]).map_or(b.len(), |k| j + k));
        }
        let (na, nb) = (next_a.unwrap_or(a.len()), next_b.unwrap_or(b.len()));
        if na == i || nb == j {
            return false;
        }
        let n = (na - i).min(nb - j);
        if a[i..i + n] != b[j..j + n] {
            return false;
        }
        i += n;
        j += n;
    }
}
