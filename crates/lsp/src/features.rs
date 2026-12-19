//! LSP 响应 → 编辑器数据结构的转换。
//!
//! 这一层是「协议世界」与「编辑器世界」的边界：
//! - 偏移口径：LSP 用 (line, character)，编辑器用 UTF-8 字节 offset；
//! - 诊断形态：LSP 的 `Diagnostic` 要变成 [`DiagnosticSet`] 认识的结构；
//! - `WorkspaceEdit` 要变成可以直接打到 `Rope` 上的编辑。
//!
//! 所有转换都是纯函数（不碰 UI），所以可以单测。

use std::collections::HashMap;
use std::ops::Range;

use lsp_types::{
    DiagnosticSeverity as LspSeverity, Location, Position, TextEdit, Url, WorkspaceEdit,
};
use ropey::Rope;

use crate::diagnostic::{Diagnostic, DiagnosticSeverity};

// ------------------------------------------------------------------ 位置转换

/// LSP `Position` → 编辑器 UTF-8 字节 offset。
///
/// 复用了 [`RopeExt::position_to_offset`]：按 **UTF-16 code unit** 计数，
/// 与 LSP 规范的 `character` 语义（及 Zed 的 `PointUtf16`）一致。
/// 星体字符（emoji）占 2 个 code unit，换算正确。
pub fn position_to_offset(rope: &Rope, position: Position) -> usize {
    crate::position::position_to_offset(rope, position).min(rope.len())
}

/// 编辑器 UTF-8 字节 offset → LSP `Position`。
pub fn offset_to_position(rope: &Rope, offset: usize) -> Position {
    crate::position::offset_to_position(rope, offset.min(rope.len()))
}

/// LSP `Range` → 编辑器字节区间。
///
/// 起点大于终点时交换：少数服务器在错误恢复路径上会给出反向区间，
/// 直接 `start..end` 会得到一个空区间并静默丢掉整条诊断。
pub fn range_to_bytes(rope: &Rope, range: lsp_types::Range) -> Range<usize> {
    let start = position_to_offset(rope, range.start);
    let end = position_to_offset(rope, range.end);
    if start > end { end..start } else { start..end }
}

// ------------------------------------------------------------------ 诊断

/// LSP 诊断 → 编辑器诊断。
///
/// `source` 前缀成 `lsp:<source>`，与 tree-sitter 的 `"tree-sitter"`
/// 区分开，便于将来在 UI 上标注诊断来源。
pub fn to_diagnostics(rope: &Rope, lsp: Vec<lsp_types::Diagnostic>) -> Vec<Diagnostic> {
    lsp.into_iter()
        .map(|d| {
            let range = visible_diagnostic_range(rope, range_to_bytes(rope, d.range));
            let message = build_message(&d);
            let source = d.source.map(|s| format!("lsp:{s}"));
            let mut diag = Diagnostic::new(range, severity(d.severity), message);
            if let Some(source) = source {
                diag = diag.with_source(source);
            }
            diag
        })
        .collect()
}

/// 把零宽诊断扩成一个字符的可视区间。
///
/// LSP 允许诊断只给一个插入点（`start == end`），例如
/// “expected `;` here”。编辑器的下划线与 gutter 都按区间绘制，零宽区间
/// 等于完全不可见；直接丢弃又会让服务器明确报告的问题凭空消失。
/// 这里向后扩一个字符；若位置在文件末尾则向前扩，至少保留一个可见标记。
fn visible_diagnostic_range(rope: &Rope, range: Range<usize>) -> Range<usize> {
    if !range.is_empty() {
        return range;
    }
    let len = rope.len();
    if len == 0 {
        return 0..0;
    }
    let start = range.start.min(len);
    if start < len {
        // `Rope::char` 收**字节**下标（ropey 2.0），别把 char 下标喂进去。
        let end = start + rope.char(start).len_utf8();
        return start..end;
    }
    // 文件末尾：向前扩最后一个字符。
    let last_ix = rope.len_chars().saturating_sub(1);
    rope.char_to_byte_idx(last_ix)..len
}

/// LSP 严重级别 → 编辑器严重级别。
///
/// `None` 按 LSP 规范视为 `Error`（1）——规范里 `severity` 可选，
/// 省略时默认值是 1。
fn severity(s: Option<LspSeverity>) -> DiagnosticSeverity {
    match s.unwrap_or(LspSeverity::ERROR) {
        LspSeverity::ERROR => DiagnosticSeverity::Error,
        LspSeverity::WARNING => DiagnosticSeverity::Warning,
        LspSeverity::INFORMATION => DiagnosticSeverity::Info,
        LspSeverity::HINT => DiagnosticSeverity::Hint,
        _ => DiagnosticSeverity::Info,
    }
}

/// 把诊断的关联信息（`relatedInformation`）拼进消息。
///
/// rust-analyzer 的很多主诊断正文很短，真正的解释在 related 里
/// （"consider importing this trait"）。不拼的话用户只看到一句废话。
fn build_message(d: &lsp_types::Diagnostic) -> String {
    let mut msg = d.message.clone();
    if let Some(related) = &d.related_information {
        for info in related {
            let location = format_location_short(&info.location);
            msg.push_str(&format!("\n  {location}: {}", info.message));
        }
    }
    msg
}

fn format_location_short(location: &Location) -> String {
    let name = location
        .uri
        .to_file_path()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_else(|| location.uri.to_string());
    format!("{}:{}", name, location.range.start.line + 1)
}

// ------------------------------------------------------------------ 编辑

/// 一次待应用的文本编辑（已换算成字节区间，按应用顺序排好）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByteEdit {
    pub range: Range<usize>,
    pub new_text: String,
}

/// `TextEdit[]` → 字节区间编辑，**按应用顺序（从后往前）排序**。
///
/// 必须逆序应用：先改后面的区间才不会让前面区间的偏移失效。
/// 调用方拿到后直接顺序 `replace` 即可，不需要自己再排。
pub fn to_byte_edits(rope: &Rope, edits: Vec<TextEdit>) -> Vec<ByteEdit> {
    let mut out: Vec<ByteEdit> = edits
        .into_iter()
        .map(|e| ByteEdit {
            range: range_to_bytes(rope, e.range),
            new_text: e.new_text,
        })
        .collect();
    // 按起点降序：后编辑的先应用。
    out.sort_by_key(|b| std::cmp::Reverse(b.range.start));
    out
}

/// 把字节编辑应用到文本上，返回新文本。
///
/// 区间已按降序排好（见 [`to_byte_edits`]），直接顺序替换。
pub fn apply_byte_edits(text: &str, edits: &[ByteEdit]) -> String {
    let mut out = text.to_string();
    for edit in edits {
        let start = edit.range.start.min(out.len());
        let end = edit.range.end.min(out.len());
        if start > end {
            continue;
        }
        out.replace_range(start..end, &edit.new_text);
    }
    out
}

/// `WorkspaceEdit` 里属于某个 uri 的编辑。
///
/// 重命名可能跨多个文件；编辑器一次只能改当前文件，所以按 uri 分组后
/// 由调用方决定处理哪些（首版只应用当前文件的部分）。
/// 从 `WorkspaceEdit` 取出属于某个 uri 的编辑。
///
/// LSP 允许服务器用**两种形态**表达编辑（规范里 `changes` 与
/// `documentChanges` 至少有一个）：
///
/// - `changes`：`{ uri: TextEdit[] }` 的映射；
/// - `documentChanges`：`TextDocumentEdit[]`（带版本信息）或
///   `DocumentChangeOperation[]`（含创建/重命名/删除等资源操作）。
///
/// 两种都要认。此前只读 `changes`，于是只发 `documentChanges` 的服务器
/// （rust-analyzer 的重命名、部分服务器的格式化）编辑会被**静默丢弃**。
///
/// 两种形态同时出现时（规范允许，但少见）合并结果：先 `changes`，
/// 再按顺序追加 `documentChanges` 里的文本编辑。
pub fn edits_for_uri(edit: &WorkspaceEdit, uri: &Url) -> Option<Vec<TextEdit>> {
    let mut out: Vec<TextEdit> = Vec::new();

    if let Some(changes) = edit.changes.as_ref()
        && let Some(edits) = changes.get(uri)
    {
        out.extend(edits.iter().cloned());
    }

    if let Some(document_changes) = &edit.document_changes {
        match document_changes {
            // `TextDocumentEdit[]`：每个条目属于一个 uri，带若干编辑。
            //
            // uri 比较走 `uri_eq`：windows 上服务器回的盘符大小写可能与本地
            // 不一致，精确比较会把本文件的编辑当成「别的文件的」丢掉
            // （症状：代码动效 / 重命名 / 格式化对该文件不生效）。
            lsp_types::DocumentChanges::Edits(edits) => {
                for e in edits {
                    if crate::client::uri_eq(&e.text_document.uri, uri) {
                        // `OneOf<TextEdit, AnnotatedTextEdit>`：两种都取出
                        // 底层 `TextEdit`（我们暂不消费 annotation id）。
                        for edit in &e.edits {
                            out.push(one_of_text_edit(edit));
                        }
                    }
                }
            }
            // `DocumentChangeOperation[]`：只有 `Edit` 变体带文本编辑，
            // 资源操作（create/rename/delete）由调用方另行处理。
            lsp_types::DocumentChanges::Operations(ops) => {
                for op in ops {
                    if let lsp_types::DocumentChangeOperation::Edit(e) = op
                        && crate::client::uri_eq(&e.text_document.uri, uri)
                    {
                        for edit in &e.edits {
                            out.push(one_of_text_edit(edit));
                        }
                    }
                }
            }
        }
    }

    if out.is_empty() { None } else { Some(out) }
}

/// 从 `OneOf<TextEdit, AnnotatedTextEdit>` 取出底层 `TextEdit`。
///
/// `AnnotatedTextEdit` 只是多带一个 `annotation_id`（用于「哪些编辑属于
/// 同一次改动」的 UI 提示），我们暂不消费它，取文本编辑部分即可。
fn one_of_text_edit(edit: &lsp_types::OneOf<TextEdit, lsp_types::AnnotatedTextEdit>) -> TextEdit {
    match edit {
        lsp_types::OneOf::Left(e) => e.clone(),
        lsp_types::OneOf::Right(e) => e.text_edit.clone(),
    }
}

/// `WorkspaceEdit` 影响的文件 uri 列表。
pub fn affected_uris(edit: &WorkspaceEdit) -> Vec<Url> {
    let mut uris: Vec<Url> = edit
        .changes
        .as_ref()
        .map(|c| c.keys().cloned().collect())
        .unwrap_or_default();
    if let Some(ops) = &edit.document_changes {
        match ops {
            lsp_types::DocumentChanges::Edits(edits) => {
                for e in edits {
                    uris.push(e.text_document.uri.clone());
                }
            }
            lsp_types::DocumentChanges::Operations(ops) => {
                for op in ops {
                    match op {
                        lsp_types::DocumentChangeOperation::Edit(e) => {
                            uris.push(e.text_document.uri.clone())
                        }
                        lsp_types::DocumentChangeOperation::Op(op) => match op {
                            lsp_types::ResourceOp::Create(c) => uris.push(c.uri.clone()),
                            lsp_types::ResourceOp::Rename(r) => {
                                uris.push(r.old_uri.clone());
                                uris.push(r.new_uri.clone());
                            }
                            lsp_types::ResourceOp::Delete(d) => uris.push(d.uri.clone()),
                        },
                    }
                }
            }
        }
    }
    uris.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    uris.dedup();
    uris
}

// ------------------------------------------------------------------ 跳转

/// `GotoDefinitionResponse` 的第一个位置。
///
/// 多个结果时首版跳第一个（与 Zed 在无 "split" 意图时的行为一致）；
/// 调用方要列多个结果可直接用 [`locations_of`]。
pub fn first_location(response: &lsp_types::GotoDefinitionResponse) -> Option<Location> {
    match response {
        lsp_types::GotoDefinitionResponse::Scalar(l) => Some(l.clone()),
        lsp_types::GotoDefinitionResponse::Array(v) => v.first().cloned(),
        // `target_range` 是整个定义（通常从 `fn`/`struct` 关键字开始），
        // `target_selection_range` 才是符号名本身。跳转、引用列表都该落在
        // 标识符上——Zed 的 `definition_locations_from_lsp` 同样取后者。
        lsp_types::GotoDefinitionResponse::Link(links) => links.first().map(|l| Location {
            uri: l.target_uri.clone(),
            range: l.target_selection_range,
        }),
    }
}

/// 展平 `GotoDefinitionResponse` 的全部位置。
pub fn locations_of(response: &lsp_types::GotoDefinitionResponse) -> Vec<Location> {
    match response {
        lsp_types::GotoDefinitionResponse::Scalar(l) => vec![l.clone()],
        lsp_types::GotoDefinitionResponse::Array(v) => v.clone(),
        lsp_types::GotoDefinitionResponse::Link(links) => links
            .iter()
            .map(|l| Location {
                uri: l.target_uri.clone(),
                range: l.target_selection_range,
            })
            .collect(),
    }
}

// ------------------------------------------------------------------ 补全

/// 补全项的展示文本（`label` 优先，回退 `insertText`/`textEdit` 的新文本）。
///
/// `label` 为空的项在菜单里会显示成一条空白，直接过滤掉。
/// LSP 允许 label 里带换行/制表符（部分服务器会把签名整段塞进 label），
/// 菜单是单行列表，这里统一压成一行。
pub fn completion_label(item: &lsp_types::CompletionItem) -> String {
    let raw = if !item.label.is_empty() {
        item.label.clone()
    } else if let Some(new_text) = completion_text_edit_text(item) {
        new_text
    } else if let Some(insert) = &item.insert_text {
        insert.clone()
    } else {
        String::new()
    };
    sanitize_completion_text(&raw)
}

/// 补全项的补充说明（右侧灰字）。
///
/// 与 Zed 的 `CodeLabelExt::fallback_for_completion` 同优先级：
/// `detail` → `label_details.detail` → `label_details.description`。
/// 与 label 完全相同的说明没有信息量，直接丢掉。
pub fn completion_detail(item: &lsp_types::CompletionItem) -> Option<String> {
    let label = completion_label(item);
    let detail = item
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
        .or_else(|| {
            item.label_details
                .as_ref()
                .and_then(|details| details.detail.as_deref())
                .map(str::trim)
                .filter(|detail| !detail.is_empty())
        })
        .or_else(|| {
            item.label_details
                .as_ref()
                .and_then(|details| details.description.as_deref())
                .map(str::trim)
                .filter(|description| !description.is_empty())
        })?;
    let detail = sanitize_completion_text(detail);
    (!detail.is_empty() && detail != label).then_some(detail)
}

/// 补全项的文档（Markdown 或纯文本）。
///
/// `CompletionItem.documentation` 有两种协议形态（字符串 / MarkupContent）；
/// 统一归一成 Markdown 文本（保留代码块与段落，供 UI 渲染）；空白结果视为
/// 没有文档。`completionItem/resolve` 返回后的文档也走同一入口。
pub fn completion_documentation(item: &lsp_types::CompletionItem) -> Option<String> {
    let raw = match item.documentation.as_ref()? {
        lsp_types::Documentation::String(text) => text.clone(),
        lsp_types::Documentation::MarkupContent(content) => content.value.clone(),
    };
    let text = normalize_newlines(raw.trim());
    (!text.trim().is_empty()).then_some(text)
}

/// 补全项的排序键：sortText 优先，否则 label。
///
/// 服务器给的 `sortText` 才是它期望的顺序（比如 `_` 前缀的私有项排后面），
/// 直接用 label 排会把服务器精心安排的顺序打乱。
pub fn completion_sort_key(item: &lsp_types::CompletionItem) -> &str {
    item.sort_text.as_deref().unwrap_or(&item.label)
}

/// 补全项的过滤文本：`filterText` 优先，否则 label。
///
/// 与展示文本分开：服务器可以用 `filterText` 让 `Vec::new` 这种候选
/// 同时被 `vec` / `new` 两种前缀命中。
pub fn completion_filter_text(item: &lsp_types::CompletionItem) -> &str {
    item.filter_text.as_deref().unwrap_or(&item.label)
}

/// `textEdit`（两种形态）里的新文本。
fn completion_text_edit_text(item: &lsp_types::CompletionItem) -> Option<String> {
    match item.text_edit.as_ref()? {
        lsp_types::CompletionTextEdit::Edit(edit) => Some(edit.new_text.clone()),
        lsp_types::CompletionTextEdit::InsertAndReplace(edit) => Some(edit.new_text.clone()),
    }
}

/// 补全项要插入的**原始**文本（未做 snippet 展开）。
///
/// 单独暴露给调用方判断「这段文本是否含 tabstop 语法」，用它决定插入时
/// 要不要按 snippet 语义对齐多行缩进。
pub fn completion_raw_insert_text(item: &lsp_types::CompletionItem) -> String {
    let raw = completion_text_edit_text(item)
        .or_else(|| item.insert_text.clone())
        .unwrap_or_else(|| item.label.clone());
    normalize_newlines(&raw)
}

/// 补全项要插入的文本。
///
/// 优先 `textEdit.newText`（服务器精确指定了替换区间），
/// 否则 `insertText`，最后回退 `label`。
///
/// **snippet 要转成纯文本**：客户端已声明 `snippet_support: true`，
/// 服务器会返回 `foo(${1:a})$0` 这类文本；原样插入会把占位符写进代码，
/// 这里降级成 `foo(a)` 并保留括号/参数。
pub fn completion_insert_text(item: &lsp_types::CompletionItem) -> String {
    completion_insert_edit(item).text
}

/// 补全插入文本 + snippet 光标/占位符位置。
///
/// `completion_insert_text` 只返回文本；插入路径还需要知道 `$0` 在哪、
/// 第一个 tabstop 选中哪段，才能像 Zed 一样把光标放进括号/选中参数。
pub fn completion_insert_edit(item: &lsp_types::CompletionItem) -> SnippetEdit {
    // 统一行尾：后续的 `apply_completion` 按字节区间替换，
    // CRLF 会在行号/折行计算里留下一个不可见的 `\r`。
    let raw = completion_raw_insert_text(item);
    // 判据是**内容**而不是 `insertTextFormat`：tsserver、老版本 gopls 会给出
    // `${1:…}` 却漏标 `SNIPPET`，只看格式标记就会把占位符原样插进代码。
    // Zed 的 `Snippet::parse` 同样是「有 tabstop 语法就解析」。
    if item.insert_text_format == Some(lsp_types::InsertTextFormat::SNIPPET)
        || looks_like_snippet(&raw)
    {
        parse_snippet(&raw)
    } else {
        SnippetEdit {
            text: raw,
            cursor: None,
            selection: None,
        }
    }
}

/// 补全项替换的字节区间。
///
/// `textEdit` 带了区间就用它（服务器会吃掉用户已输入的前缀），
/// 否则替换光标前的整个当前词——这是「无 textEdit」时的通用做法。
///
/// `InsertAndReplace` 用 `replace` 半区：我们声明了
/// `insert_replace_support`，但插入路径只有一条（替换），选 `replace`
/// 与 VSCode 的默认意图一致。
///
/// 返回 `None` 表示服务器给的区间**在当前文本里不成立**（越界、落在
/// 字符中间、起点在光标之后）。这类候选必须整条丢弃：钳制到合法范围
/// 会把它替换到错误位置——正是「补全写到上一行/下一行」的来源。
/// 对照 Zed 的 `parse_completion_text_edit`：它也返回 `Option`，
/// 不合法就让这条候选消失并把结果标记成不完整。
pub fn completion_replace_range(
    rope: &Rope,
    offset: usize,
    item: &lsp_types::CompletionItem,
) -> Option<Range<usize>> {
    let range = match &item.text_edit {
        // `${1:…}` 这类文本自身含换行时，`textEdit.range` 覆盖的是**旧文本**
        // 的范围，与插入文本的行数无关，直接换算即可。
        Some(lsp_types::CompletionTextEdit::Edit(edit)) => {
            range_to_bytes_checked(rope, edit.range)?
        }
        Some(lsp_types::CompletionTextEdit::InsertAndReplace(edit)) => {
            range_to_bytes_checked(rope, edit.replace)?
        }
        // 服务器没给 `textEdit`：按光标前的词推断。
        None => word_range_before(rope, offset),
    };
    // 起点越过光标的区间一定不可用（服务器按旧版本算的）：丢掉候选，
    // 而不是把它拉到词区间——拉回来会插入「看起来像对了其实是猜的」内容。
    if range.start > offset {
        return None;
    }
    (range.end <= rope.len()).then_some(range)
}

/// LSP `Range` → 字节区间，且要求**严格落在字符边界内**。
///
/// 与 [`range_to_bytes`] 的区别：那个是「尽力而为」（诊断要尽量显示），
/// 这里用于**编辑**，位置对不上就必须失败——按被钳制的位置改文本，
/// 会把补全写到用户没看的地方。
fn range_to_bytes_checked(rope: &Rope, range: lsp_types::Range) -> Option<Range<usize>> {
    let start = position_to_offset_checked(rope, range.start)?;
    let end = position_to_offset_checked(rope, range.end)?;
    if start > end {
        return None;
    }
    Some(start..end)
}

/// LSP `Position` → 字节 offset；越界或落在字符中间时返回 `None`。
fn position_to_offset_checked(rope: &Rope, position: Position) -> Option<usize> {
    // 行号越界：服务器按旧文档算的，不能猜。
    if position.line as usize >= rope.len_lines(ropey::LineType::LF) {
        return None;
    }
    let offset = position_to_offset(rope, position);
    rope.is_char_boundary(offset).then_some(offset)
}

/// 把补全文本按「当前行缩进」对齐（LSP 的 `InsertTextMode::ADJUST_INDENTATION`）。
///
/// VSCode 与 Zed 的默认行为：多行 snippet 的第二行起，要跟着插入点所在行的
/// 缩进整体右移；snippet 自己想再缩进一级（`    $0`）就在基准之上叠加。
///
/// `base_indent` 是插入点所在行的前导空白（制表符原样保留）。第一行不加：
/// 它接在替换区间之后，缩进由文档本身决定。
///
/// 实现同 VSCode 的 `normalizeIndentationFromWhitespace`：以 snippet 自身
/// 非空行的**最小行首缩进**为基准，多出来的部分保留，再统一叠加
/// `base_indent`。snippet 的 tabstop 偏移会跟着重算，所以光标/选区在缩进
/// 后依然落在原来那个字符上。
pub fn adjust_snippet_indentation(edit: &SnippetEdit, base_indent: &str) -> SnippetEdit {
    if !edit.text.contains('\n') || base_indent.is_empty() {
        // 单行（缩进只在第一行，由文档决定），或插入点在行首（没有可叠加
        // 的基准）——两种情况都不需要改写文本，偏移自然也不变。
        return edit.clone();
    }

    let lines: Vec<&str> = edit.text.split('\n').collect();

    // snippet 自身的最小行首缩进（只统计非空行）。让空行参与会把基准
    // 压成 0，多行结构就再也对齐不到插入点了。
    let mut common: Option<&str> = None;
    for line in lines.iter().skip(1) {
        if line.trim().is_empty() {
            continue;
        }
        let indent_len = line.len() - line.trim_start().len();
        let indent = &line[..indent_len];
        common = Some(match common {
            None => indent,
            Some(prev) => {
                // 取公共前缀：制表符/空格混用只能逐字符比，再换算回字节。
                let shared = prev
                    .chars()
                    .zip(indent.chars())
                    .take_while(|(a, b)| a == b)
                    .count();
                let bytes = prev
                    .char_indices()
                    .nth(shared)
                    .map(|(i, _)| i)
                    .unwrap_or(prev.len());
                &prev[..bytes]
            }
        });
    }
    let common = common.unwrap_or("");

    // 原文本每行的起始偏移，用来把 tabstop 偏移映射到新文本。
    let mut line_starts = Vec::with_capacity(lines.len());
    let mut offset = 0usize;
    for line in &lines {
        line_starts.push(offset);
        offset += line.len() + 1;
    }

    // 逐行重建文本，同时记录「旧偏移 → 新偏移」的行起点对照表。
    let mut line_starts = Vec::with_capacity(lines.len());
    let mut offset = 0usize;
    for line in &lines {
        line_starts.push(offset);
        offset += line.len() + 1;
    }
    let mut new_line_starts = Vec::with_capacity(lines.len());
    let mut out = String::with_capacity(edit.text.len() + base_indent.len() * lines.len());
    new_line_starts.push(0usize);
    out.push_str(lines[0]);
    for line in &lines[1..] {
        out.push('\n');
        new_line_starts.push(out.len());
        if line.is_empty() {
            // 真正的空行：不加缩进，否则文件里会多出看不见的尾随空白。
            continue;
        }
        out.push_str(base_indent);
        let indent_len = line.len() - line.trim_start().len();
        // `common` 一定落在行首缩进里，切片安全。
        out.push_str(&line[common.len().min(indent_len)..]);
    }

    // 每行「新增的前导空白字节数」= 基准缩进 - 被剥掉的公共缩进。
    // 同一行内的字符位置要整体右移这么多，否则光标会落在缩进里。
    let mut shifts: Vec<isize> = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        if i == 0 || line.is_empty() {
            shifts.push(0);
            continue;
        }
        let indent_len = line.len() - line.trim_start().len();
        let kept = indent_len.saturating_sub(common.len());
        shifts.push(base_indent.len() as isize + kept as isize - indent_len as isize);
    }

    let remap = |at: usize| -> usize {
        remap_offset(at, &line_starts, &new_line_starts, &shifts, edit.text.len())
    };

    let cursor = edit.cursor.map(remap);
    let selection = edit
        .selection
        .as_ref()
        .map(|range| remap(range.start)..remap(range.end));
    SnippetEdit {
        text: out,
        cursor,
        selection,
    }
}

/// 把旧文本里的字节偏移映射到缩进后的新文本。
///
/// 只在同一行内平移：缩进只改变行首空白，行内字符的相对位置不变。
fn remap_offset(
    at: usize,
    old_starts: &[usize],
    new_starts: &[usize],
    shifts: &[isize],
    len: usize,
) -> usize {
    let at = at.min(len);
    // 定位所在行；`binary_search` 命中行首时直接用那一行。
    let idx = match old_starts.binary_search(&at) {
        Ok(i) => i,
        Err(i) => i.saturating_sub(1),
    };
    let within = at - old_starts[idx];
    let shift = shifts.get(idx).copied().unwrap_or(0);
    let Some(start) = new_starts.get(idx) else {
        return at;
    };
    // 行首偏移取整行的新起点；行内字符跟着缩进变化平移。
    if within == 0 {
        *start
    } else {
        (*start as isize + within as isize + shift).max(0) as usize
    }
}

/// 插入点所在行的前导空白。
pub fn line_indent_before(rope: &Rope, offset: usize) -> String {
    let offset = offset.min(rope.len());
    if !rope.is_char_boundary(offset) {
        return String::new();
    }
    let row = rope.byte_to_line_idx(offset, ropey::LineType::LF);
    let line_start = rope.line_to_byte_idx(row, ropey::LineType::LF);
    let prefix = rope.slice(line_start..offset).to_string();
    let indent_len = prefix.len() - prefix.trim_start().len();
    prefix[..indent_len].to_string()
}

/// 单行化补全文本：换行/制表符 → 空格，连续空白压成一个。
fn sanitize_completion_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(512));
    let mut last_was_space = false;
    let mut count = 0usize;
    for ch in text.chars() {
        let ch = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if ch == ' ' {
            if last_was_space || out.is_empty() {
                continue;
            }
            last_was_space = true;
        } else {
            last_was_space = false;
        }
        out.push(ch);
        count += 1;
        if count >= 512 {
            out.push('…');
            break;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// `\r\n` / `\r` → `\n`。
fn normalize_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// 解析后的 snippet：纯文本 + 光标/占位符位置。
///
/// 当前编辑器还没有完整的 tabstop 编辑，但至少要做到和 Zed 一致的
/// **插入结果**：`foo(${1:a})$0` 写入 `foo(a)` 并选中 `a`，
/// `println!($0)` 写入 `println!()` 且光标停在括号内。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnippetEdit {
    pub text: String,
    /// `$0` / `${0}` 的最终光标（相对 `text` 的字节偏移）。
    pub cursor: Option<usize>,
    /// 第一个普通 tabstop（`$1` / `${1:...}`）的字节范围。
    pub selection: Option<Range<usize>>,
}

/// LSP snippet 语法 → 纯文本（保留占位符位置，供插入后定位光标）。
///
/// 支持 `$1`、`${1}`、`${1:default}`、`${1|a,b|}`、`$0`、`\$` 转义；
/// 变量（`$TM_FILENAME` 等）按空串处理；`${1/(.*)/${1:/upcase}/}` 这类
/// 变换语法没有静态值，整段略过（与 Zed 的 `snippet` crate 一致：
/// 变换在展开阶段才求值，这里只要不把语法字符写进代码即可）。
///
/// **实现照抄 Zed 的 `crates/snippet/src/snippet.rs`**，按 `&str` 游标
/// 递归下降。旧实现按 `Vec<char>` 下标扫描，`${1:...}` 遇到 `}` 就收尾、
/// 不认嵌套，于是 `${1:foo("}")}` 会被截成 `foo("")` 并把多出来的 `}`
/// 写进代码；`${1/(.*)/${1:/upcase}/}` 更会留下 `/}` 这样的垃圾字符。
pub fn parse_snippet(snippet: &str) -> SnippetEdit {
    let mut edit = SnippetEdit::default();
    // 解析失败（括号不配对等）时整段降级成原文：宁可把 `${1:…}` 原样插进
    // 代码，也不能用半截解析结果把语句截断。
    if parse_snippet_segment(snippet, false, &mut edit).is_none() {
        return SnippetEdit {
            text: snippet.to_string(),
            cursor: None,
            selection: None,
        };
    }
    edit
}

/// 只取 snippet 的纯文本（兼容旧调用/测试）。
pub fn snippet_to_plain_text(snippet: &str) -> String {
    parse_snippet(snippet).text
}

/// snippet 里是否含有 tabstop 语法（`$1` / `${1:…}` / `$0`）。
///
/// 用来决定「这段文本要不要按 snippet 解析」。只看
/// `insertTextFormat` 不够：tsserver、老版本 gopls 等服务器会给出
/// `${1:…}` 却漏标 `SNIPPET`，原样插入就会把占位符写进代码。
/// Zed 的 `Snippet::parse` 同样是「有 `$` 就解析」，不看格式标记。
pub fn looks_like_snippet(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            // 跳过被转义的字符：`\$1` 是字面量，不是 tabstop。
            i += 2;
            continue;
        }
        if bytes[i] == b'$' {
            match bytes.get(i + 1) {
                Some(b'{') => return true,
                Some(c) if c.is_ascii_digit() => return true,
                _ => {}
            }
        }
        i += 1;
    }
    false
}

/// 递归解析一段 snippet 文本，返回**尚未消费的剩余部分**。
///
/// 与 Zed 的 `parse_snippet` 同构：`nested` 为真时，遇到 `}` 就停下并把它
/// 留给调用方（`parse_snippet_tabstop` 负责收尾），这样 `${1:foo("}")}`
/// 里出现在默认值内部的 `}` 不会被误当成结束符。
///
/// 返回 `None` 表示语法不完整（例如 `${1:abc` 缺右括号）。调用方据此决定
/// 是否整体降级成原文——**绝不能**把半截解析结果当成功。
fn parse_snippet_segment<'a>(
    mut src: &'a str,
    nested: bool,
    edit: &mut SnippetEdit,
) -> Option<&'a str> {
    loop {
        match src.chars().next() {
            None => return if nested { None } else { Some(src) },
            Some('$') => {
                src = parse_snippet_tabstop(&src[1..], edit)?;
            }
            Some('\\') => {
                // 规范只允许转义 `$`、`}`、`\`；其它字符原样保留反斜杠。
                let rest = &src[1..];
                match rest.chars().next() {
                    Some(c @ ('$' | '}' | '\\')) => {
                        edit.text.push(c);
                        src = &rest[c.len_utf8()..];
                    }
                    _ => {
                        edit.text.push('\\');
                        src = rest;
                    }
                }
            }
            Some('}') => {
                if nested {
                    // 不消费 `}`：交给 `parse_snippet_tabstop` 收尾。
                    return Some(src);
                }
                // 顶层多余的 `}` 是普通字符（服务器偶尔在字符串里给）。
                edit.text.push('}');
                src = &src[1..];
            }
            Some(_) => {
                // 一次吞掉一整段普通字符，避免逐字符 push。
                let end = src.find(['}', '$', '\\']).unwrap_or(src.len());
                let (chunk, rest) = src.split_at(end);
                edit.text.push_str(chunk);
                src = rest;
            }
        }
    }
}

/// 解析 `$` 之后的部分：`$1` / `${1}` / `${1:默认}` / `${1|a,b|}` /
/// `${1/(regex)/(fmt)/}` / `$VAR` / `${VAR}`。
fn parse_snippet_tabstop<'a>(mut src: &'a str, edit: &mut SnippetEdit) -> Option<&'a str> {
    let start = edit.text.len();

    if !src.starts_with('{') {
        // `$1` 简写形式；`$VAR` 是变量名（没有静态值，整段略过）。
        let Some((index, rest)) = parse_snippet_int(src) else {
            // 变量名：`[A-Za-z_][A-Za-z0-9_]*`，后面可以跟 `:默认值` 的形式
            // 只出现在带花括号的写法里，这里直接吃到非变量字符为止。
            let end = src
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(src.len());
            if end == 0 {
                // 既不是数字也不是变量名（例如 `$ `）：`$` 是普通字符。
                edit.text.push('$');
                return Some(src);
            }
            return Some(&src[end..]);
        };
        record_tabstop(edit, index, start..edit.text.len());
        return Some(rest);
    }

    src = &src[1..];

    // `${VAR}` / `${VAR:默认}`：变量由客户端在展开时求值，这里没有静态值。
    // 必须先于「读数字」判断，否则 `${TM_FILENAME}` 会被当成语法错。
    if !src.starts_with(|c: char| c.is_ascii_digit()) {
        return skip_snippet_variable(src);
    }

    let (index, rest) = parse_snippet_int(src)?;
    src = rest;

    if let Some(after_pipe) = src.strip_prefix('|') {
        // `${1|a,b|}`：第一个选项就是静态文本。
        src = parse_snippet_choices(after_pipe, edit)?;
    } else if let Some(after_colon) = src.strip_prefix(':') {
        src = parse_snippet_segment(after_colon, true, edit)?;
    } else if src.starts_with('/') {
        // 变换语法 `${1/(regex)/(format)/(options)}`：静态展开就是占位符
        // 本身，变换段整段丢弃。**它自带收尾 `}`**（规范里 `}` 属于
        // 变换段的一部分），所以这里直接返回。
        return skip_snippet_transform(src);
    }

    // 此时必须停在收尾的 `}` 上。
    src = src.strip_prefix('}')?;

    record_tabstop(edit, index, start..edit.text.len());
    Some(src)
}

/// `${1:默认}` 里的十进制序号；没有数字即语法错。
fn parse_snippet_int(src: &str) -> Option<(usize, &str)> {
    let len = src.find(|c: char| !c.is_ascii_digit()).unwrap_or(src.len());
    if len == 0 {
        return None;
    }
    let (prefix, suffix) = src.split_at(len);
    Some((prefix.parse().ok()?, suffix))
}

/// `${1|a,b|}` 的选项段：把**第一个**选项写进文本，返回收尾 `|` 之后的部分。
fn parse_snippet_choices<'a>(mut src: &'a str, edit: &mut SnippetEdit) -> Option<&'a str> {
    let mut first = String::new();
    let mut seen_comma = false;
    loop {
        match src.chars().next() {
            // 走到末尾还没有收尾 `|`：语法不完整。
            None => return None,
            Some('\\') => {
                let rest = &src[1..];
                let c = rest.chars().next()?;
                if !seen_comma {
                    first.push(c);
                }
                src = &rest[c.len_utf8()..];
            }
            Some(',') => {
                seen_comma = true;
                src = &src[1..];
            }
            Some('|') => {
                src = &src[1..];
                break;
            }
            Some(_) => {
                let end = src.find([',', '|', '\\'])?;
                let (chunk, rest) = src.split_at(end);
                if !seen_comma {
                    first.push_str(chunk);
                }
                src = rest;
            }
        }
    }
    edit.text.push_str(&first);
    Some(src)
}

/// 跳过变换段 `${1/(regex)/(format)/}`，返回收尾 `}` 之后的部分。
///
/// 变换在展开阶段才求值，静态插入时没有意义；这里只需要**正确跳过**，
/// 不能把 `/`、`}` 之类的语法字符写进代码（旧实现会留下 `/}`）。
fn skip_snippet_transform<'a>(mut src: &'a str) -> Option<&'a str> {
    let mut depth = 0usize;
    loop {
        let rest = src.strip_prefix("${");
        if let Some(rest) = rest {
            depth += 1;
            src = rest;
            continue;
        }
        match src.chars().next()? {
            '\\' => {
                let rest = &src[1..];
                let c = rest.chars().next()?;
                src = &rest[c.len_utf8()..];
            }
            '}' if depth > 0 => {
                depth -= 1;
                src = &src[1..];
            }
            '}' => return Some(&src[1..]),
            c => src = &src[c.len_utf8()..],
        }
    }
}

/// `${VAR}` / `${VAR:默认}`：变量没有静态值（`$TM_FILENAME` → 空串）。
///
/// 连默认值也丢弃：VSCode 展开变量失败时才用默认值，我们不能保证
/// 变量环境与用户编辑器一致，写死默认值反而会插进错的内容。
fn skip_snippet_variable<'a>(mut src: &'a str) -> Option<&'a str> {
    let mut depth = 0usize;
    loop {
        let rest = src.strip_prefix("${");
        if let Some(rest) = rest {
            depth += 1;
            src = rest;
            continue;
        }
        match src.chars().next()? {
            '\\' => {
                let rest = &src[1..];
                let c = rest.chars().next()?;
                src = &rest[c.len_utf8()..];
            }
            '}' if depth > 0 => {
                depth -= 1;
                src = &src[1..];
            }
            '}' => return Some(&src[1..]),
            c => src = &src[c.len_utf8()..],
        }
    }
}

fn record_tabstop(edit: &mut SnippetEdit, index: usize, range: Range<usize>) {
    match index {
        0 => edit.cursor = Some(range.end),
        _ if edit.selection.is_none() => edit.selection = Some(range),
        _ => {}
    }
}

/// 字符在「词」中的角色。对照 Zed 的 `language::CharKind`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharKind {
    Whitespace,
    Punctuation,
    Word,
}

/// 判断字符是否属于标识符（Zed 的 `CharScopeContext`）。
///
/// 默认与 Zed 的 `kind_with` 完全一致：
/// ```text
/// c.is_alphanumeric() || c == '_'  -> Word
/// c.is_whitespace()                -> Whitespace
/// 其余                             -> Punctuation
/// ```
///
/// `extra_word_chars` 对应 Zed 的 `scope.completion_query_characters()`：
/// 某些语言把 `.`（import 路径 `foo.ts`）或 `-`（Tailwind `bg-yellow-100`）
/// 也算词字符。**不能无条件把 `.` 当词字符**——在 Rust 里 `foo.` 的点是
/// 标点，把它算进词会让补全替换区间多吞一个点。
pub fn char_kind(c: char, extra_word_chars: &[char]) -> CharKind {
    if c.is_alphanumeric() || c == '_' {
        return CharKind::Word;
    }
    if extra_word_chars.contains(&c) {
        return CharKind::Word;
    }
    if c.is_whitespace() {
        return CharKind::Whitespace;
    }
    CharKind::Punctuation
}

/// 默认的补全查询字符集（无语言作用域信息时）。
///
/// 空集：只有字母数字与 `_` 算词字符。语言相关的额外字符由调用方通过
/// [`char_kind`] 的 `extra_word_chars` 传入。
pub const DEFAULT_EXTRA_WORD_CHARS: &[char] = &[];

/// 按语言给「词字符」补充额外字符。
///
/// 对照 Zed 的 `language_settings().word_characters`：它按语言配置，`LSP`
/// 侧通过 `CharScopeContext` 传进来。我们只覆盖最容易踩坑的几类——判据是
/// **补全的替换区间会不会算错**，而不是「这个字符像不像词」。
///
/// 例：`foo.ba|` 在 JS/TS/Rust 里 `.` 不属于标识符，词起点是 `ba`（读
/// `foo` 的属性）；但在 import 路径 `./src/a|` 或 Tailwind 类名
/// `bg-red-|` 里，`.`/`-`/`/` 都属于「正在输入的那个词」，切断了就只替换
/// 最后一段，补全结果被拼成 `./src/append`。
pub fn extra_word_chars_for(language_id: &str) -> &'static [char] {
    // **保守**：只收那些「出现在正在输入的标识符中间、且绝不会把查询
    // 引到错误字段」的字符。
    //
    // 判据是「补全的替换区间会不会算错」，而这条判据**双向**成立：
    // 收得太少 → 只替换最后一段（`./src/append` 这种拼接错误）；
    // 收得太多 → 查询串多出一截服务器不认识的文本，候选全被本地过滤
    // 掉（`cx.cd|` 的查询变成 `cx.cd`，`add`/`clone` 一条都匹配不上，
    // 表现为**成员补全什么都不弹**）。
    //
    // 因此 `.`（成员访问）、`:`（rust 的类型分隔、CSS 的伪类）一律不收：
    // 它们是**结构分隔符**，收到词里只会制造错误前缀。
    // 真正需要跨段补全的只有路径/模块名，那几类字符（`/`、`\`）单独收。
    match language_id {
        // `use crate::a::b|`、`mod foo::bar|`：路径分隔符 `:` 与 `/`。
        // `::` 之后跟的是**模块/条目名**，正是要补的东西。
        "rust" => &['/'],
        // import 路径：`import "./com|"`、`from "@/lib|"`。
        "javascript" | "javascriptreact" | "typescript" | "typescriptreact" | "vue" | "svelte" => {
            &['/', '@', '-', '$']
        }
        // CSS/Tailwind 类名：`bg-red-500|`、`md:flex|` 里 `-` 属于类名。
        "css" | "scss" | "less" | "sass" | "tailwindcss" => &['-'],
        // HTML/XML 标签名与属性名：`<my-comp|`、`data-foo|`。
        "html" | "xml" | "svg" | "erb" => &['-'],
        // shell 路径。
        "shell" | "bash" | "zsh" | "sh" => &['/', '-'],
        _ => DEFAULT_EXTRA_WORD_CHARS,
    }
}

/// 光标前连续「词字符」的区间（Zed 的 `surrounding_word` 左半部分）。
///
/// 词字符的判定见 [`char_kind`]：字母数字与 `_`，外加调用方给的
/// `extra_word_chars`（如 import 路径里的 `.`）。
///
/// **必须走 `RopeExt` 的边界吸附原语**：`offset` 可能落在多字节字符内部
/// （上游换算偏差、或 LSP 给的列号），而 `Rope::char` 在非字符边界上会
/// panic。这里先把 offset 向左吸附，再**按字符下标**回退。
pub fn word_range_before(rope: &Rope, offset: usize) -> Range<usize> {
    word_range_before_with(rope, offset, DEFAULT_EXTRA_WORD_CHARS)
}

/// 带语言额外词字符的 [`word_range_before`]。
pub fn word_range_before_with(
    rope: &Rope,
    offset: usize,
    extra_word_chars: &[char],
) -> Range<usize> {
    let end = offset.min(rope.len());
    if end == 0 {
        return 0..0;
    }
    // 先吸附：越界偏移钳制到文本长度，落在字符中间则向左对齐。
    // 向左吸附到字符边界：落在多字节字符内部时回退到它的起点。
    let mut end = end.min(rope.len());
    while end > 0 && !rope.is_char_boundary(end) {
        end -= 1;
    }
    let mut ci = rope.byte_to_char_idx(end);
    while ci > 0 {
        let byte_off = rope.char_to_byte_idx(ci - 1);
        let ch = rope.char(byte_off);
        if char_kind(ch, extra_word_chars) == CharKind::Word {
            ci -= 1;
        } else {
            break;
        }
    }
    let start = rope.char_to_byte_idx(ci);
    start..end
}

// ------------------------------------------------------------------ 悬浮

/// `Hover` 的展示文本。
///
/// `MarkupContent`（markdown，可能有代码块）优先；旧服务器返回
/// `MarkedString` 数组，逐个拼接。`{language:..., value:...}` 形态的
/// `MarkedString` 需要带上语言标记才能正确高亮，这里把它包成代码块。
pub fn hover_contents(hover: &lsp_types::Hover) -> String {
    match &hover.contents {
        lsp_types::HoverContents::Scalar(s) => marked_string_to_text(s),
        lsp_types::HoverContents::Markup(m) => m.value.clone(),
        lsp_types::HoverContents::Array(items) => items
            .iter()
            .map(marked_string_to_text)
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}

fn marked_string_to_text(s: &lsp_types::MarkedString) -> String {
    match s {
        lsp_types::MarkedString::String(text) => text.clone(),
        lsp_types::MarkedString::LanguageString(ls) => {
            format!("```{}\n{}\n```", ls.language, ls.value)
        }
    }
}

/// `Hover` 覆盖的源区间（用于给 hover 位置加高亮）。
pub fn hover_range(rope: &Rope, hover: &lsp_types::Hover) -> Option<Range<usize>> {
    hover.range.map(|r| range_to_bytes(rope, r))
}

// ------------------------------------------------------------------ 语义 token

/// 语义 token 的扁平数组 → (行, 起始列, 长度, token 类型索引) 列表。
///
/// LSP 的编码是：每 5 个整数一组
/// `[delta_line, delta_start_char, length, token_type, token_modifiers]`。
/// `delta_line` 是相对上一 token 的行差，`delta_start_char` 在换行的
/// 情况下是绝对列、否则是相对上一 token 的列差——这个「换行重置」的
/// 规则是最容易写错的地方。
pub fn decode_semantic_tokens(data: &[u32]) -> Vec<(u32, u32, u32, u32)> {
    let mut out = Vec::with_capacity(data.len() / 5);
    let mut line = 0u32;
    let mut start = 0u32;
    for chunk in data.as_chunks::<5>().0 {
        let delta_line = chunk[0];
        let delta_start = chunk[1];
        let length = chunk[2];
        let token_type = chunk[3];

        line += delta_line;
        if delta_line == 0 {
            start += delta_start;
        } else {
            start = delta_start;
        }
        out.push((line, start, length, token_type));
    }
    out
}

/// 语义 token 类型 → tree-sitter 高亮名。
///
/// 只有一部分 token 类型能映射到现有高亮名；其余返回 `None`，
/// 调用方跳过（保留 tree-sitter 已有的着色，比套一个错的类别好）。
///
/// 用 `if` 链而不是 `match`：`SemanticTokenType` 内部是
/// `Cow<'static, str>`，不是结构化常量，不能出现在模式位置。
pub fn semantic_token_highlight(token_type: &lsp_types::SemanticTokenType) -> Option<&'static str> {
    let t = token_type.as_str();
    let name = match t {
        "namespace" => "namespace",
        "type" => "type",
        "class" => "type",
        "enum" => "type",
        "interface" => "type",
        "struct" => "type",
        "typeParameter" => "type",
        "parameter" => "variable.parameter",
        "variable" => "variable",
        "property" => "property",
        "function" => "function",
        "method" => "function.method",
        "macro" => "function.macro",
        "keyword" => "keyword",
        "comment" => "comment",
        "string" => "string",
        "number" => "number",
        "operator" => "operator",
        _ => return None,
    };
    Some(name)
}

// ------------------------------------------------------------------ 符号

/// 扁平化后的文档符号（含嵌套层级）。
#[derive(Debug, Clone)]
pub struct FlatSymbol {
    pub name: String,
    /// 符号种类（`function` / `class` / …），用于选图标。
    pub kind: lsp_types::SymbolKind,
    /// 定义位置的字节区间。
    pub range: Range<usize>,
    /// 嵌套深度，0 为顶层。
    pub depth: usize,
}

/// `DocumentSymbolResponse` → 扁平符号列表。
///
/// 嵌套符号（`DocumentSymbol.children`）递归展开成带 `depth` 的平表，
/// 这样 UI 只渲染一个列表，缩进由 depth 决定。
pub fn flatten_symbols(
    rope: &Rope,
    response: &lsp_types::DocumentSymbolResponse,
) -> Vec<FlatSymbol> {
    let mut out = Vec::new();
    match response {
        lsp_types::DocumentSymbolResponse::Nested(nested) => {
            for symbol in nested {
                collect_nested(rope, symbol, 0, &mut out);
            }
        }
        lsp_types::DocumentSymbolResponse::Flat(flat) => {
            for symbol in flat {
                // 扁平形态（`SymbolInformation`）：位置在 `location.range`。
                out.push(FlatSymbol {
                    name: symbol.name.clone(),
                    kind: symbol.kind,
                    range: range_to_bytes(rope, symbol.location.range),
                    depth: 0,
                });
            }
        }
    }
    out
}

fn collect_nested(
    rope: &Rope,
    symbol: &lsp_types::DocumentSymbol,
    depth: usize,
    out: &mut Vec<FlatSymbol>,
) {
    // `selection_range` 是标识符本身，`range` 是整个定义体。
    // 跳转要用前者——后者会选中整个函数体。
    let range = range_to_bytes(rope, symbol.selection_range);
    out.push(FlatSymbol {
        name: symbol.name.clone(),
        kind: symbol.kind,
        range,
        depth,
    });
    if let Some(children) = &symbol.children {
        for child in children {
            collect_nested(rope, child, depth + 1, out);
        }
    }
}

/// 符号种类 → 展示用的单字符标记。
///
/// 图标资源有限，用文本标记代替（也能在纯文本面板里正常工作）。
pub fn symbol_kind_marker(kind: lsp_types::SymbolKind) -> &'static str {
    match kind {
        lsp_types::SymbolKind::FUNCTION | lsp_types::SymbolKind::METHOD => "ƒ",
        lsp_types::SymbolKind::CLASS => "C",
        lsp_types::SymbolKind::STRUCT => "S",
        lsp_types::SymbolKind::INTERFACE => "I",
        lsp_types::SymbolKind::ENUM => "E",
        lsp_types::SymbolKind::CONSTANT => "c",
        lsp_types::SymbolKind::VARIABLE => "v",
        lsp_types::SymbolKind::PROPERTY | lsp_types::SymbolKind::FIELD => "p",
        lsp_types::SymbolKind::MODULE | lsp_types::SymbolKind::NAMESPACE => "M",
        lsp_types::SymbolKind::TYPE_PARAMETER => "T",
        _ => "•",
    }
}

// ------------------------------------------------------------------ 折叠

/// 折叠范围（字节区间）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldRange {
    /// 起始行（0 基，含）。
    pub start_line: u32,
    /// 结束行（0 基，含）。
    pub end_line: u32,
}

/// `FoldingRange[]` → 折叠范围。
///
/// `start_line`/`end_line` 是规范里的主字段；`start_character`/
/// `end_character` 只做行内精确定位，行级折叠用不上。
pub fn to_fold_ranges(ranges: Vec<lsp_types::FoldingRange>) -> Vec<FoldRange> {
    ranges
        .into_iter()
        .filter_map(|r| {
            if r.end_line <= r.start_line {
                // 单行或反向：折叠它没有意义。
                return None;
            }
            Some(FoldRange {
                start_line: r.start_line,
                end_line: r.end_line,
            })
        })
        .collect()
}

// ------------------------------------------------------------------ Inlay hint

/// 一个 inlay hint（已换算成字节偏移）。
#[derive(Debug, Clone)]
pub struct InlayHintData {
    /// 插入位置（字节偏移）。hint 文本插在这个位置**之前**，
    /// 即该位置的 buffer 字符仍在 hint 之后。
    pub offset: usize,
    pub text: String,
}

/// `InlayHint[]` → 编辑器 hint。
///
/// 与 Zed/VSCode 一致：`padding_left` / `padding_right` 是**间距**，
/// 不是「放在插入点前/后」；按需补一个空格即可（label 本身已带空格则不补）。
pub fn to_inlay_hints(rope: &Rope, hints: Vec<lsp_types::InlayHint>) -> Vec<InlayHintData> {
    hints
        .into_iter()
        .filter_map(|h| {
            let mut text = match &h.label {
                lsp_types::InlayHintLabel::String(s) => s.clone(),
                lsp_types::InlayHintLabel::LabelParts(parts) => {
                    parts.iter().map(|p| p.value.clone()).collect()
                }
            };
            if text.is_empty() {
                return None;
            }
            // 单行渲染：label 里的换行/制表符按空格处理，避免破坏行内排版。
            text = text.replace(['\n', '\r', '\t'], " ");
            if h.padding_left.unwrap_or(false) && !text.starts_with(' ') {
                text.insert(0, ' ');
            }
            if h.padding_right.unwrap_or(false) && !text.ends_with(' ') {
                text.push(' ');
            }
            Some(InlayHintData {
                offset: position_to_offset(rope, h.position),
                text,
            })
        })
        .collect()
}

// ------------------------------------------------------------------ 签名帮助

/// 签名帮助的展示文本。
///
/// 把参数列表里当前参数高亮出来：普通文本面板无法做富文本，
/// 用 `>` 前缀标记当前参数。
pub fn signature_text(help: &lsp_types::SignatureHelp) -> String {
    let signature = match help
        .signatures
        .get(help.active_signature.unwrap_or(0) as usize)
    {
        Some(s) => s,
        None => return String::new(),
    };
    let mut out = signature.label.clone();
    // `let_chains` 在 edition 2024 可用，但这里保持嵌套以兼容更老的工具链。
    if let Some(active) = help.active_parameter.or(signature.active_parameter)
        && let Some(param) = signature
            .parameters
            .as_ref()
            .and_then(|ps| ps.get(active as usize))
    {
        // 参数标签有两种形态：直接字符串，或相对整个签名的 [start, end] 偏移。
        let label = match &param.label {
            lsp_types::ParameterLabel::Simple(s) => s.clone(),
            lsp_types::ParameterLabel::LabelOffsets(offs) => signature
                .label
                .chars()
                .skip(offs[0] as usize)
                .take((offs[1] - offs[0]) as usize)
                .collect(),
        };
        out.push_str(&format!("\n\n> {label}"));
    }
    out
}

/// Code Action → `(标题, 是否首选)`。
pub fn code_action_label(action: &lsp_types::CodeActionOrCommand) -> Option<(String, bool)> {
    match action {
        lsp_types::CodeActionOrCommand::CodeAction(a) => {
            Some((a.title.clone(), a.is_preferred.unwrap_or(false)))
        }
        lsp_types::CodeActionOrCommand::Command(c) => Some((c.title.clone(), false)),
    }
}

/// 文档高亮 → 字节区间。
pub fn to_highlight_ranges(
    rope: &Rope,
    highlights: Vec<lsp_types::DocumentHighlight>,
) -> Vec<Range<usize>> {
    highlights
        .into_iter()
        .map(|h| range_to_bytes(rope, h.range))
        .collect()
}

/// 诊断计数（按严重级别），供状态栏显示。
pub fn severity_counts(
    diagnostics: &[lsp_types::Diagnostic],
) -> HashMap<DiagnosticSeverity, usize> {
    let mut map = HashMap::new();
    for d in diagnostics {
        *map.entry(severity(d.severity)).or_insert(0) += 1;
    }
    map
}

#[cfg(test)]
#[allow(deprecated)]
mod tests {
    use super::*;
    use lsp_types::Position;

    fn rope(s: &str) -> Rope {
        Rope::from(s)
    }

    fn pos(line: u32, character: u32) -> Position {
        Position::new(line, character)
    }

    fn range(sl: u32, sc: u32, el: u32, ec: u32) -> lsp_types::Range {
        lsp_types::Range::new(pos(sl, sc), pos(el, ec))
    }

    #[test]
    fn position_roundtrip() {
        let text = rope("hello world\nsecond line\n");
        let offset = position_to_offset(&text, pos(1, 7));
        assert_eq!(&text.slice(offset..offset + 4).to_string(), "line");
        assert_eq!(offset_to_position(&text, offset), pos(1, 7));
    }

    #[test]
    fn position_clamps_past_end() {
        // 服务器可能给越界位置（旧版本诊断），不能 panic。
        let text = rope("ab");
        assert_eq!(position_to_offset(&text, pos(99, 0)), text.len());
    }

    #[test]
    fn range_swaps_reversed() {
        let text = rope("abcdef");
        // 反向区间应被交换，而不是塌陷成空区间。
        assert_eq!(range_to_bytes(&text, range(0, 4, 0, 1)), 1..4);
    }

    /// 零宽诊断（`start == end`，例如 “expected `;` here”）不能丢弃：
    /// 下划线与 gutter 都按区间绘制，零宽等于完全不可见。规则是向后扩一个
    /// 字符，文件末尾则向前扩最后一个字符。
    #[test]
    fn diagnostics_expand_empty_ranges() {
        let emit = |line: u32, col: u32| lsp_types::Diagnostic {
            range: range(line, col, line, col),
            message: "expected `;` here".into(),
            severity: Some(LspSeverity::ERROR),
            source: Some("rustc".into()),
            ..Default::default()
        };

        // 文本中间：0:1 落在 'b' 上，扩成 1..2。
        let out = to_diagnostics(&rope("abc"), vec![emit(0, 1)]);
        assert_eq!(out.len(), 1, "零宽诊断不能被丢弃");
        assert_eq!(out[0].range, 1..2);

        // 文件末尾：向前扩最后一个字符 'c'，而不是保留 3..3。
        let out = to_diagnostics(&rope("abc"), vec![emit(0, 3)]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].range, 2..3);

        // 空文档：没有可扩的字符，保留空区间（不 panic、不丢诊断）。
        let out = to_diagnostics(&rope(""), vec![emit(0, 0)]);
        assert_eq!(out.len(), 1);
        assert!(out[0].range.is_empty());

        // 多字节文本（中文）：`Rope::char` 必须收字节下标；用 char 下标会
        // 落在字符内部 panic。UTF-16 列 1 → 字节 3（'文'），列 2 → 字节 6。
        let cjk = rope("中文abc");
        let out = to_diagnostics(&cjk, vec![emit(0, 1)]);
        assert_eq!(out[0].range, 3..6, "零宽诊断应扩成完整的 '文'");
        let out = to_diagnostics(&cjk, vec![emit(0, 2)]);
        assert_eq!(out[0].range, 6..7, "零宽诊断应扩成完整的 'a'");
    }

    #[test]
    fn diagnostics_map_severity_and_source() {
        let text = rope("let x = 1;");
        let d = lsp_types::Diagnostic {
            range: range(0, 0, 0, 3),
            message: "unused".into(),
            severity: Some(LspSeverity::WARNING),
            source: Some("rust-analyzer".into()),
            ..Default::default()
        };
        let out = to_diagnostics(&text, vec![d]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].severity, DiagnosticSeverity::Warning);
        assert_eq!(out[0].source.as_deref(), Some("lsp:rust-analyzer"));
        assert_eq!(out[0].range, 0..3);
    }

    #[test]
    fn missing_severity_defaults_to_error() {
        let text = rope("abc");
        let d = lsp_types::Diagnostic {
            range: range(0, 0, 0, 1),
            message: "x".into(),
            severity: None,
            ..Default::default()
        };
        assert_eq!(
            to_diagnostics(&text, vec![d])[0].severity,
            DiagnosticSeverity::Error
        );
    }

    #[test]
    fn related_information_is_appended() {
        let text = rope("abc");
        let d = lsp_types::Diagnostic {
            range: range(0, 0, 0, 1),
            message: "main".into(),
            related_information: Some(vec![lsp_types::DiagnosticRelatedInformation {
                location: Location {
                    uri: Url::parse("file:///lib.rs").unwrap(),
                    range: range(10, 0, 10, 5),
                },
                message: "defined here".into(),
            }]),
            ..Default::default()
        };
        let out = to_diagnostics(&text, vec![d]);
        assert!(out[0].message.contains("main"));
        assert!(out[0].message.contains("defined here"));
        // 行号对用户是 1 基。
        assert!(out[0].message.contains("lib.rs:11"));
    }

    #[test]
    fn byte_edits_sorted_back_to_front() {
        let text = rope("aaa bbb ccc");
        let edits = vec![
            TextEdit {
                range: range(0, 0, 0, 3),
                new_text: "X".into(),
            },
            TextEdit {
                range: range(0, 8, 0, 11),
                new_text: "Z".into(),
            },
        ];
        let out = to_byte_edits(&text, edits);
        // 逆序：后面的先。
        assert!(out[0].range.start > out[1].range.start);
        assert_eq!(apply_byte_edits("aaa bbb ccc", &out), "X bbb Z");
    }

    #[test]
    fn apply_edits_tolerates_stale_ranges() {
        // 服务器基于旧文本给的区间可能越界（文本被删短了）。
        let edits = vec![ByteEdit {
            range: 5..100,
            new_text: "".into(),
        }];
        assert_eq!(apply_byte_edits("hello", &edits), "hello");
    }

    /// 回归：多字节文本不能让回退 panic。
    ///
    /// 曾经按字节回退并调 `Rope::char`，落在多字节字符内部会 panic——
    /// 打开含中文注释的文件、光标停在注释后即崩溃。
    #[test]
    fn word_range_multibyte_does_not_panic() {
        let text = rope("中文abc");
        // 光标在末尾：CJK 也是 alphanumeric，所以整段 `中文abc` 是一个词。
        assert_eq!(word_range_before(&text, text.len()), 0..9);
        // 光标落在多字节字符**中间**：必须安全返回，不能 panic。
        let r = word_range_before(&text, 1);
        assert!(r.start <= r.end);
        assert!(text.is_char_boundary(r.start) && text.is_char_boundary(r.end));
    }

    #[test]
    fn word_range_after_cjk_word() {
        // CJK 本身也是 alphanumeric，所以光标在 CJK 后应把整段 CJK 取进来。
        let text = rope("变量 x");
        assert_eq!(
            word_range_before(&text, text.len()),
            text.len() - 1..text.len()
        );
    }

    #[test]
    fn word_range_offset_past_end_is_clamped() {
        let text = rope("ab");
        // 越界偏移：钳制到文本长度，不 panic。
        let r = word_range_before(&text, 999);
        assert_eq!(r, 0..2);
    }

    #[test]
    fn word_range_stops_at_punctuation() {
        let text = rope("foo.bar baz");
        // 点在偏移 3：光标在 8（"ba" 之后）时应取 "baz"? 这里 offset=8
        // 处前面是空格，取空区间。
        assert_eq!(word_range_before(&text, 8), 8..8);
        // offset=6 → 前面是 "ba"？
        let text2 = rope("ab cd");
        assert_eq!(word_range_before(&text2, 5), 3..5);
        // 点号不被当作词字符：foo.|bar 取空。
        let text3 = rope("foo.bar");
        assert_eq!(word_range_before(&text3, 4), 4..4);
    }

    #[test]
    fn completion_prefers_text_edit_range() {
        let item = lsp_types::CompletionItem {
            label: "println".into(),
            text_edit: Some(lsp_types::CompletionTextEdit::Edit(TextEdit {
                range: range(0, 0, 0, 3),
                new_text: "println!".into(),
            })),
            ..Default::default()
        };
        let text = rope("pri");
        assert_eq!(completion_replace_range(&text, 3, &item), Some(0..3));
        assert_eq!(completion_insert_text(&item), "println!");
        assert_eq!(completion_label(&item), "println");
    }

    #[test]
    fn completion_falls_back_to_word_range() {
        let item = lsp_types::CompletionItem {
            label: "foo".into(),
            ..Default::default()
        };
        let text = rope("ab cd");
        assert_eq!(completion_replace_range(&text, 5, &item), Some(3..5));
    }

    /// `InsertAndReplace` 是 LSP 3.16 的第二种 `textEdit` 形态。
    ///
    /// 只认 `Edit` 会让这类候选的替换区间退回「光标前的整个词」，
    /// 服务器要求的精确区间（例如 `foo.ba|` 只替换 `ba`）就丢了。
    #[test]
    fn completion_handles_insert_and_replace_edit() {
        let item = lsp_types::CompletionItem {
            label: "bar".into(),
            text_edit: Some(lsp_types::CompletionTextEdit::InsertAndReplace(
                lsp_types::InsertReplaceEdit {
                    new_text: "bar()".into(),
                    insert: lsp_types::Range::new(
                        lsp_types::Position::new(0, 8),
                        lsp_types::Position::new(0, 8),
                    ),
                    replace: lsp_types::Range::new(
                        lsp_types::Position::new(0, 4),
                        lsp_types::Position::new(0, 8),
                    ),
                },
            )),
            ..Default::default()
        };
        let text = rope("foo.bar");
        assert_eq!(completion_replace_range(&text, 7, &item), Some(4..7));
        assert_eq!(completion_insert_text(&item), "bar()");
    }

    #[test]
    fn completion_snippet_is_flattened_to_plain_text() {
        let item = lsp_types::CompletionItem {
            label: "println".into(),
            insert_text: Some("println!(\"${1:msg}\")${0}".into()),
            insert_text_format: Some(lsp_types::InsertTextFormat::SNIPPET),
            ..Default::default()
        };
        assert_eq!(completion_insert_text(&item), "println!(\"msg\")");
    }

    #[test]
    fn snippet_metadata_tracks_cursor_and_first_placeholder() {
        let with_arg = parse_snippet("foo(${1:a})$0");
        assert_eq!(with_arg.text, "foo(a)");
        assert_eq!(with_arg.selection, Some(4..5));
        assert_eq!(with_arg.cursor, Some(6));

        let no_arg = parse_snippet("println!($0)");
        assert_eq!(no_arg.text, "println!()");
        assert_eq!(no_arg.cursor, Some(9));
        assert_eq!(no_arg.selection, None);

        let multi = parse_snippet("for ${1:pat} in ${2:iter} {\n    $0\n}");
        assert_eq!(multi.text, "for pat in iter {\n    \n}");
        assert_eq!(multi.selection, Some(4..7));
    }

    /// 开启 `snippetSupport` 后，rust-analyzer 的函数补全是
    /// `foo(${1:a})$0` / `foo($0)`；降级成纯文本时必须保留括号。
    #[test]
    fn function_snippet_keeps_parentheses() {
        let with_arg = lsp_types::CompletionItem {
            label: "foo(…)".into(),
            insert_text_format: Some(lsp_types::InsertTextFormat::SNIPPET),
            text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                range: range(0, 0, 0, 2),
                new_text: "foo(${1:a})$0".into(),
            })),
            ..Default::default()
        };
        assert_eq!(completion_insert_text(&with_arg), "foo(a)");

        let no_arg = lsp_types::CompletionItem {
            label: "bar(…)".into(),
            insert_text_format: Some(lsp_types::InsertTextFormat::SNIPPET),
            text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                range: range(0, 0, 0, 3),
                new_text: "bar($0)".into(),
            })),
            ..Default::default()
        };
        assert_eq!(completion_insert_text(&no_arg), "bar()");
    }

    #[test]
    fn snippet_choice_takes_first_option_and_unescapes() {
        assert_eq!(
            snippet_to_plain_text("${1|alpha,beta|}-${2:gamma}"),
            "alpha-gamma"
        );
        assert_eq!(snippet_to_plain_text("\\$5"), "$5");
        assert_eq!(snippet_to_plain_text("$TM_FILENAME"), "");
    }

    /// 回归：默认值里出现的 `}` 不能被当成 `${1:…}` 的结束符。
    ///
    /// 旧实现按 `Vec<char>` 下标扫描，遇到 `}` 就收尾，于是
    /// `${1:foo("}")}` 被截成 `foo("")`，多出来的 `}` 被写进代码——
    /// 插入结果直接是语法错误。Zed 的 `snippet` crate 用递归下降
    /// （`parse_snippet(nested=true)`）正确处理嵌套。
    #[test]
    fn snippet_default_value_ends_at_the_first_closing_brace() {
        // 规范（snippet grammar）：占位符占位值的 `}` 不能处于嵌套状态，
        // 因此 `${1:foo("…")}` 的 `any` 段在第一个 `}` 处结束。这与
        // Zed 的 `snippet` crate 行为一致（它的 `nested` 参数同样是
        // 「遇到 `}` 就返回」，不负责任何花括号配对）。
        assert_eq!(
            snippet_to_plain_text("${1:foo(\"}\")}$0"),
            "foo(\"\")}",
            "第一个 `}}` 结束占位符，余下的 `}}` 是普通字符"
        );
        // 更常见的形态：默认值里出现结构体/对象字面量，右侧一定要成对。
        assert_eq!(
            snippet_to_plain_text("println!(\"${1:{}}\");$0"),
            "println!(\"{}\");"
        );
    }

    /// 回归：`${1/(.*)/${1:/upcase}/}` 这类变换段必须整段丢掉。
    ///
    /// 旧的按字符扫描会把收尾的 `/}` 当普通字符写进代码，得到 `name/}`。
    #[test]
    fn snippet_transform_section_is_dropped() {
        assert_eq!(
            snippet_to_plain_text("${1:name}${1/(.*)/${1:/upcase}/}"),
            "name"
        );
        assert_eq!(
            snippet_to_plain_text("${1:foo}/${2:bar}${1/(.*)/(x)/}"),
            "foo/bar"
        );
    }

    /// 回归：缺右括号时整段降级成原文，不能留下半截解析结果。
    #[test]
    fn snippet_with_unbalanced_braces_falls_back_to_raw_text() {
        let edit = parse_snippet("${1:abc");
        assert_eq!(edit.text, "${1:abc", "不能把半截解析结果当真");
        assert_eq!(edit.cursor, None);
        assert_eq!(edit.selection, None);
    }

    /// 有 tabstop 语法就按 snippet 解析，即使服务器漏标 `insertTextFormat`。
    ///
    /// tsserver / 老版本 gopls 会给出 `${1:…}` 却不设 format；只看格式标记
    /// 会把占位符原样插进代码。
    #[test]
    fn snippet_syntax_is_detected_from_content_not_only_format() {
        assert!(looks_like_snippet("foo(${1:a})$0"));
        assert!(looks_like_snippet("foo($0)"));
        assert!(!looks_like_snippet("foo(a)"));
        // 被转义的 `$` 是字面量，不算 tabstop。
        assert!(!looks_like_snippet("cost \\$5"));
        // 裸变量名（`$TM_FILENAME`）没有 tabstop 语义、也不会写进代码，
        // 不值得为它走一遍 snippet 解析。
        assert!(!looks_like_snippet("$TM_FILENAME"));

        let item = lsp_types::CompletionItem {
            label: "foo".into(),
            insert_text: Some("foo(${1:a})$0".into()),
            // 故意不设 insert_text_format。
            ..Default::default()
        };
        assert_eq!(completion_insert_text(&item), "foo(a)");
    }

    /// 回归：`textEdit` 区间与当前文档对不上时**丢弃候选**，不能钳制。
    ///
    /// 钳制会把补全写到用户没看的位置（「代码跑到上一行/下一行」）。
    /// 对照 Zed 的 `parse_completion_text_edit`：不合法返回 `None`。
    #[test]
    fn invalid_text_edit_range_drops_the_candidate() {
        let text = rope("fn main() {}\n");
        // 行号越界：服务器按旧文档算的。
        let out_of_doc = lsp_types::CompletionItem {
            label: "foo".into(),
            text_edit: Some(lsp_types::CompletionTextEdit::Edit(TextEdit {
                range: range(99, 0, 99, 3),
                new_text: "foo".into(),
            })),
            ..Default::default()
        };
        assert_eq!(
            completion_replace_range(&text, 12, &out_of_doc),
            None,
            "越界区间必须丢弃候选"
        );

        // 起点越过光标：同样是旧版本的区间。
        let past_cursor = lsp_types::CompletionItem {
            label: "foo".into(),
            text_edit: Some(lsp_types::CompletionTextEdit::Edit(TextEdit {
                range: range(1, 0, 1, 3),
                new_text: "foo".into(),
            })),
            ..Default::default()
        };
        assert_eq!(
            completion_replace_range(&text, 3, &past_cursor),
            None,
            "起点在光标之后的区间必须丢弃候选"
        );
    }

    /// `InsertTextMode::ADJUST_INDENTATION`：多行 snippet 跟着插入点缩进。
    ///
    /// 不调整的话 `for … {\n    $0\n}` 插在 8 空格缩进的行里，第二行仍是
    /// 4 空格、右花括号落到第 0 列。
    #[test]
    fn multi_line_completion_is_indented_to_the_insertion_point() {
        let edit = parse_snippet("for ${1:pat} in ${2:iter} {\n    $0\n}");
        assert_eq!(edit.text, "for pat in iter {\n    \n}");
        let adjusted = adjust_snippet_indentation(&edit, "        ");
        assert_eq!(
            adjusted.text, "for pat in iter {\n            \n        }",
            "第二行要紧跟插入点缩进，右花括号也要收回基准列"
        );

        // 单行文本不受影响（缩进只在第一行，由文档决定）。
        let single = SnippetEdit {
            text: "foo()".into(),
            ..Default::default()
        };
        assert_eq!(adjust_snippet_indentation(&single, "    ").text, "foo()");
        // 插入点在行首：没有可叠加的基准。
        let at_col0 = SnippetEdit {
            text: "a\n  b".into(),
            ..Default::default()
        };
        assert_eq!(adjust_snippet_indentation(&at_col0, "").text, "a\n  b");
    }

    /// snippet 自身的相对缩进要在基准之上保留。
    #[test]
    fn nested_indentation_is_preserved_relative_to_the_base() {
        let edit = SnippetEdit {
            text: "if x {\n    y\n}".into(),
            ..Default::default()
        };
        assert_eq!(
            adjust_snippet_indentation(&edit, "    ").text,
            "if x {\n        y\n    }"
        );
    }

    /// 缩进后 snippet 的 tabstop 偏移必须同步平移，光标不能跑掉。
    ///
    /// `foo(${1:a})$0` 在 4 空格缩进的 `if x {` 行下方插入时，`$0` 的
    /// 字节偏移要跟着 +4，否则光标会停在括号外面。
    #[test]
    fn indentation_remaps_snippet_tabstop_offsets() {
        let edit = parse_snippet("if x {\n    foo(${1:a})$0\n}");
        // `a` 在第 15 字节，`$0` 落在第 17 字节（`)` 之后）。
        assert_eq!(edit.selection, Some(15..16));
        assert_eq!(edit.cursor, Some(17));

        let adjusted = adjust_snippet_indentation(&edit, "    ");
        assert_eq!(adjusted.text, "if x {\n        foo(a)\n    }");
        // 选区仍落在 `a` 上，光标仍在 `)` 之后。
        assert_eq!(&adjusted.text[adjusted.selection.clone().unwrap()], "a");
        assert_eq!(&adjusted.text[adjusted.cursor.unwrap()..], "\n    }");
    }

    #[test]
    fn line_indent_reads_leading_whitespace_before_the_offset() {
        let text = rope("        let x = 1;");
        assert_eq!(line_indent_before(&text, 16), "        ");
        let tabs = rope("\t\tfoo");
        assert_eq!(line_indent_before(&tabs, 3), "\t\t");
        // 光标在行首缩进中间：只取到光标为止的空白。
        assert_eq!(line_indent_before(&text, 4), "    ");
    }

    #[test]
    fn completion_documentation_handles_both_wire_shapes() {
        let plain = lsp_types::CompletionItem {
            label: "a".into(),
            documentation: Some(lsp_types::Documentation::String(
                "line 1\r\n\r\nline 2".into(),
            )),
            ..Default::default()
        };
        assert_eq!(
            completion_documentation(&plain).as_deref(),
            Some("line 1\n\nline 2")
        );

        let markup = lsp_types::CompletionItem {
            label: "b".into(),
            documentation: Some(lsp_types::Documentation::MarkupContent(
                lsp_types::MarkupContent {
                    kind: lsp_types::MarkupKind::Markdown,
                    value: "  ```rust\nfn b() {}\n```  ".into(),
                },
            )),
            ..Default::default()
        };
        assert_eq!(
            completion_documentation(&markup).as_deref(),
            Some("```rust\nfn b() {}\n```")
        );

        let empty = lsp_types::CompletionItem {
            label: "c".into(),
            documentation: Some(lsp_types::Documentation::String("  \n ".into())),
            ..Default::default()
        };
        assert_eq!(completion_documentation(&empty), None);
        assert_eq!(
            completion_documentation(&lsp_types::CompletionItem::default()),
            None
        );
    }

    #[test]
    fn completion_detail_prefers_detail_then_label_details() {
        let with_detail = lsp_types::CompletionItem {
            label: "foo".into(),
            detail: Some("fn() -> i32".into()),
            label_details: Some(lsp_types::CompletionItemLabelDetails {
                detail: Some("ignored".into()),
                description: Some("desc".into()),
            }),
            ..Default::default()
        };
        assert_eq!(
            completion_detail(&with_detail).as_deref(),
            Some("fn() -> i32")
        );

        let only_description = lsp_types::CompletionItem {
            label: "foo".into(),
            label_details: Some(lsp_types::CompletionItemLabelDetails {
                detail: None,
                description: Some("std::collections".into()),
            }),
            ..Default::default()
        };
        assert_eq!(
            completion_detail(&only_description).as_deref(),
            Some("std::collections")
        );

        let duplicate = lsp_types::CompletionItem {
            label: "foo".into(),
            detail: Some("foo".into()),
            ..Default::default()
        };
        assert_eq!(completion_detail(&duplicate), None);
    }

    #[test]
    fn completion_label_is_single_line() {
        let item = lsp_types::CompletionItem {
            label: "fn foo(\n  x: i32\n)".into(),
            ..Default::default()
        };
        assert_eq!(completion_label(&item), "fn foo( x: i32 )");
    }

    #[test]
    fn completion_filter_text_prefers_filter_text() {
        let item = lsp_types::CompletionItem {
            label: "Vec::new".into(),
            filter_text: Some("new".into()),
            ..Default::default()
        };
        assert_eq!(completion_filter_text(&item), "new");
        assert_eq!(completion_sort_key(&item), "Vec::new");
    }

    #[test]
    fn hover_plaintext_content() {
        let hover = lsp_types::Hover {
            contents: lsp_types::HoverContents::Scalar(lsp_types::MarkedString::String(
                "docs".into(),
            )),
            range: Some(range(0, 0, 0, 3)),
        };
        assert_eq!(hover_contents(&hover), "docs");
        assert_eq!(hover_range(&rope("abc"), &hover), Some(0..3));
    }

    #[test]
    fn hover_language_string_becomes_code_block() {
        let hover = lsp_types::Hover {
            contents: lsp_types::HoverContents::Scalar(lsp_types::MarkedString::LanguageString(
                lsp_types::LanguageString {
                    language: "rust".into(),
                    value: "fn f()".into(),
                },
            )),
            range: None,
        };
        let text = hover_contents(&hover);
        assert!(text.starts_with("```rust"), "got {text:?}");
        assert!(text.contains("fn f()"));
    }

    #[test]
    fn semantic_tokens_decode_resets_column_on_new_line() {
        // 两个 token：第 0 行第 5 列长 3，第 2 行第 1 列长 4。
        let data = vec![0u32, 5, 3, 1, 0, 2, 1, 4, 2, 0];
        let out = decode_semantic_tokens(&data);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], (0, 5, 3, 1));
        // 换行后 delta_start 是绝对列，不是累加。
        assert_eq!(out[1], (2, 1, 4, 2));
    }

    #[test]
    fn semantic_tokens_same_line_accumulates_column() {
        let data = vec![0u32, 2, 1, 0, 0, 0, 3, 2, 0, 0];
        let out = decode_semantic_tokens(&data);
        assert_eq!(out[1], (0, 5, 2, 0));
    }

    #[test]
    fn symbols_flatten_with_depth() {
        let rope = rope("fn a() {}\nfn b() {}");
        let nested = lsp_types::DocumentSymbol {
            name: "outer".into(),
            detail: None,
            kind: lsp_types::SymbolKind::FUNCTION,
            tags: None,
            deprecated: None,
            range: range(0, 0, 1, 9),
            selection_range: range(0, 3, 0, 4),
            children: Some(vec![lsp_types::DocumentSymbol {
                name: "inner".into(),
                detail: None,
                kind: lsp_types::SymbolKind::VARIABLE,
                tags: None,
                deprecated: None,
                range: range(0, 9, 0, 10),
                selection_range: range(0, 9, 0, 10),
                children: None,
            }]),
        };
        let response = lsp_types::DocumentSymbolResponse::Nested(vec![nested]);
        let flat = flatten_symbols(&rope, &response);
        assert_eq!(flat.len(), 2);
        assert_eq!(flat[0].name, "outer");
        assert_eq!(flat[0].depth, 0);
        assert_eq!(flat[1].name, "inner");
        assert_eq!(flat[1].depth, 1);
        // 跳转位置用 selection_range（标识符本身），不是整个函数体。
        assert_eq!(flat[0].range, 3..4);
    }

    #[test]
    fn fold_ranges_drop_single_line() {
        let ranges = vec![lsp_types::FoldingRange {
            start_line: 3,
            end_line: 3,
            ..Default::default()
        }];
        assert!(to_fold_ranges(ranges).is_empty());
    }

    #[test]
    fn fold_ranges_keep_valid() {
        let ranges = vec![lsp_types::FoldingRange {
            start_line: 1,
            end_line: 5,
            ..Default::default()
        }];
        let out = to_fold_ranges(ranges);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].start_line, out[0].end_line), (1, 5));
    }

    #[test]
    fn inlay_hints_convert_and_drop_empty() {
        let rope = rope("let x = 1;");
        let hints = vec![
            lsp_types::InlayHint {
                position: pos(0, 4),
                label: lsp_types::InlayHintLabel::String(": i32".into()),
                kind: None,
                text_edits: None,
                tooltip: None,
                padding_left: Some(true),
                padding_right: None,
                data: None,
            },
            lsp_types::InlayHint {
                position: pos(0, 0),
                label: lsp_types::InlayHintLabel::String(String::new()),
                kind: None,
                text_edits: None,
                tooltip: None,
                padding_left: None,
                padding_right: None,
                data: None,
            },
        ];
        let out = to_inlay_hints(&rope, hints);
        assert_eq!(out.len(), 1);
        // padding_left 补在 label 左侧，与 Zed 一致。
        assert_eq!(out[0].text, " : i32");
        assert_eq!(out[0].offset, 4);
    }

    #[test]
    fn inlay_hints_apply_right_padding_and_keep_position() {
        let rope = rope("foo(a, b);");
        let hints = vec![lsp_types::InlayHint {
            position: pos(0, 4),
            label: lsp_types::InlayHintLabel::String("a:".into()),
            kind: None,
            text_edits: None,
            tooltip: None,
            padding_left: None,
            padding_right: Some(true),
            data: None,
        }];
        let out = to_inlay_hints(&rope, hints);
        assert_eq!(out.len(), 1);
        // padding 是间距，hint 仍锚在 `a` 之前（offset = 4）。
        assert_eq!(out[0].text, "a: ");
        assert_eq!(out[0].offset, 4);
    }

    #[test]
    fn signature_marks_active_parameter() {
        let help = lsp_types::SignatureHelp {
            signatures: vec![lsp_types::SignatureInformation {
                label: "f(a: i32, b: i32)".into(),
                documentation: None,
                parameters: Some(vec![
                    lsp_types::ParameterInformation {
                        label: lsp_types::ParameterLabel::Simple("a: i32".into()),
                        documentation: None,
                    },
                    lsp_types::ParameterInformation {
                        label: lsp_types::ParameterLabel::Simple("b: i32".into()),
                        documentation: None,
                    },
                ]),
                active_parameter: None,
            }],
            active_signature: None,
            active_parameter: Some(1),
        };
        let text = signature_text(&help);
        assert!(text.starts_with("f(a: i32, b: i32)"));
        assert!(text.contains("> b: i32"));
    }

    #[test]
    fn affected_uris_deduplicates() {
        let mut changes = HashMap::new();
        let uri = Url::parse("file:///a.rs").unwrap();
        changes.insert(uri.clone(), vec![]);
        changes.insert(uri.clone(), vec![]);
        let edit = WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        };
        // HashMap 的键天然唯一，这里验证的是「重复插入不会留下两份」。
        assert_eq!(affected_uris(&edit).len(), 1);
    }

    // ------------------------------------------------ WorkspaceEdit 两种形态

    fn uri(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn text_edit(sl: u32, sc: u32, el: u32, ec: u32, text: &str) -> TextEdit {
        TextEdit {
            range: lsp_types::Range::new(
                lsp_types::Position::new(sl, sc),
                lsp_types::Position::new(el, ec),
            ),
            new_text: text.to_string(),
        }
    }

    /// `changes` 形态：能取到编辑。
    #[test]
    fn workspace_edit_reads_changes_shape() {
        let mut changes = HashMap::new();
        changes.insert(uri("file:///a.rs"), vec![text_edit(0, 0, 0, 3, "foo")]);
        let edit = WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        };
        let edits = edits_for_uri(&edit, &uri("file:///a.rs")).expect("changes shape must work");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "foo");
    }

    /// `documentChanges`（`TextDocumentEdit[]`）形态：也必须能取到编辑。
    ///
    /// 回归：早期只读 `changes`，只发 `documentChanges` 的服务器
    /// （rust-analyzer 重命名、部分格式化）编辑被静默丢弃。
    #[test]
    fn workspace_edit_reads_document_changes_edits_shape() {
        let edit = WorkspaceEdit {
            changes: None,
            document_changes: Some(lsp_types::DocumentChanges::Edits(vec![
                lsp_types::TextDocumentEdit {
                    text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                        uri: uri("file:///a.rs"),
                        version: Some(7),
                    },
                    edits: vec![lsp_types::OneOf::Left(text_edit(0, 0, 0, 3, "bar"))],
                },
            ])),
            change_annotations: None,
        };
        let edits = edits_for_uri(&edit, &uri("file:///a.rs")).expect("documentChanges must work");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "bar");
    }

    /// `documentChanges`（`DocumentChangeOperation[]`）形态：同样能取到编辑。
    #[test]
    fn workspace_edit_reads_document_changes_operations_shape() {
        let edit = WorkspaceEdit {
            changes: None,
            document_changes: Some(lsp_types::DocumentChanges::Operations(vec![
                lsp_types::DocumentChangeOperation::Edit(lsp_types::TextDocumentEdit {
                    text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                        uri: uri("file:///a.rs"),
                        version: None,
                    },
                    edits: vec![lsp_types::OneOf::Right(lsp_types::AnnotatedTextEdit {
                        text_edit: text_edit(1, 0, 1, 2, "baz"),
                        annotation_id: "ann-1".to_string(),
                    })],
                }),
            ])),
            change_annotations: None,
        };
        let edits = edits_for_uri(&edit, &uri("file:///a.rs")).expect("operations shape must work");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "baz");
    }

    /// 只返回**目标 uri** 的编辑，别的文件不掺进来。
    #[test]
    fn workspace_edit_filters_by_uri() {
        let edit = WorkspaceEdit {
            changes: None,
            document_changes: Some(lsp_types::DocumentChanges::Edits(vec![
                lsp_types::TextDocumentEdit {
                    text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                        uri: uri("file:///other.rs"),
                        version: None,
                    },
                    edits: vec![lsp_types::OneOf::Left(text_edit(0, 0, 0, 1, "other"))],
                },
                lsp_types::TextDocumentEdit {
                    text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                        uri: uri("file:///a.rs"),
                        version: None,
                    },
                    edits: vec![lsp_types::OneOf::Left(text_edit(0, 0, 0, 1, "mine"))],
                },
            ])),
            change_annotations: None,
        };
        let edits = edits_for_uri(&edit, &uri("file:///a.rs")).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(
            edits[0].new_text, "mine",
            "must not leak other files' edits"
        );
    }

    /// 目标 uri 没有任何编辑 → `None`（调用方据此跳过应用）。
    #[test]
    fn workspace_edit_absent_uri_is_none() {
        let edit = WorkspaceEdit {
            changes: Some(HashMap::new()),
            document_changes: None,
            change_annotations: None,
        };
        assert!(edits_for_uri(&edit, &uri("file:///a.rs")).is_none());
    }

    /// 两种形态同时出现：都要收进来（规范允许，合并处理）。
    #[test]
    fn workspace_edit_merges_both_shapes() {
        let mut changes = HashMap::new();
        changes.insert(
            uri("file:///a.rs"),
            vec![text_edit(0, 0, 0, 1, "from-changes")],
        );
        let edit = WorkspaceEdit {
            changes: Some(changes),
            document_changes: Some(lsp_types::DocumentChanges::Edits(vec![
                lsp_types::TextDocumentEdit {
                    text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                        uri: uri("file:///a.rs"),
                        version: None,
                    },
                    edits: vec![lsp_types::OneOf::Left(text_edit(
                        1,
                        0,
                        1,
                        1,
                        "from-doc-changes",
                    ))],
                },
            ])),
            change_annotations: None,
        };
        let edits = edits_for_uri(&edit, &uri("file:///a.rs")).unwrap();
        assert_eq!(edits.len(), 2, "both shapes must contribute");
        let texts: Vec<&str> = edits.iter().map(|e| e.new_text.as_str()).collect();
        assert!(texts.contains(&"from-changes"));
        assert!(texts.contains(&"from-doc-changes"));
    }

    /// 端到端：把 `documentChanges` 形态的编辑真正打到文本上。
    #[test]
    fn document_changes_edit_reaches_buffer_text() {
        let text = rope("fn main() { old_name(); }\n");
        // 替换 `old_name`（字节 12..20）。
        let edit = WorkspaceEdit {
            changes: None,
            document_changes: Some(lsp_types::DocumentChanges::Edits(vec![
                lsp_types::TextDocumentEdit {
                    text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                        uri: uri("file:///a.rs"),
                        version: None,
                    },
                    edits: vec![lsp_types::OneOf::Left(TextEdit {
                        range: lsp_types::Range::new(
                            lsp_types::Position::new(0, 12),
                            lsp_types::Position::new(0, 20),
                        ),
                        new_text: "new_name".to_string(),
                    })],
                },
            ])),
            change_annotations: None,
        };

        let edits =
            edits_for_uri(&edit, &uri("file:///a.rs")).expect("documentChanges must yield edits");
        let byte_edits = to_byte_edits(&text, edits);
        let out = apply_byte_edits(&text.to_string(), &byte_edits);
        assert_eq!(out, "fn main() { new_name(); }\n");
    }

    // ------------------------------------------------ 字符分类（对照 Zed CharKind）

    /// `.` 默认是**标点**，不是词字符。
    ///
    /// 回归：补全触发条件曾硬编码 `c == '.'` 算词字符，于是 Rust 里打完
    /// `foo.` 也会触发补全、且替换区间多吞一个点——「输入语法匹配不准确」。
    /// Zed 只在语言作用域声明了 `completion_query_characters` 时才把 `.`
    /// 当词字符（如 import 路径 `foo.ts`）。
    #[test]
    fn dot_is_punctuation_by_default() {
        assert_eq!(
            char_kind('.', DEFAULT_EXTRA_WORD_CHARS),
            CharKind::Punctuation
        );
        // 显式声明后才是词字符（对应 import 路径场景）。
        assert_eq!(char_kind('.', &['.']), CharKind::Word);
    }

    /// 字母、数字、下划线是词字符。
    #[test]
    fn alphanumeric_and_underscore_are_word_chars() {
        for c in ['a', 'Z', '0', '9', '_', '中', 'é'] {
            assert_eq!(
                char_kind(c, DEFAULT_EXTRA_WORD_CHARS),
                CharKind::Word,
                "{c:?} should be a word char"
            );
        }
    }

    /// 空白与其它标点的分类。
    #[test]
    fn whitespace_and_punctuation_are_classified() {
        for c in [' ', '\t', '\n'] {
            assert_eq!(char_kind(c, DEFAULT_EXTRA_WORD_CHARS), CharKind::Whitespace);
        }
        for c in ['-', '(', ')', '{', '}', ':', ',', ';', '+', '"', '\''] {
            assert_eq!(
                char_kind(c, DEFAULT_EXTRA_WORD_CHARS),
                CharKind::Punctuation,
                "{c:?} should be punctuation"
            );
        }
    }

    /// `-` 在 Tailwind 场景（显式声明）下是词字符。
    #[test]
    fn hyphen_is_word_char_when_scope_declares_it() {
        assert_eq!(
            char_kind('-', DEFAULT_EXTRA_WORD_CHARS),
            CharKind::Punctuation
        );
        assert_eq!(char_kind('-', &['-']), CharKind::Word);
    }

    /// 替换区间：`foo.` 后不该把点吞进去（Rust 成员访问）。
    #[test]
    fn word_range_does_not_swallow_dot() {
        let text = rope("foo.");
        // 光标在末尾：`.` 是标点 → 替换区间为空（服务器会给 textEdit 指定范围）。
        assert_eq!(word_range_before(&text, 4), 4..4);
        // 光标在 `foo` 之后：取到 `foo`。
        assert_eq!(word_range_before(&text, 3), 0..3);
    }

    /// 带额外词字符时，`.` 会被并入词（import 路径场景）。
    #[test]
    fn word_range_includes_dot_with_extra_chars() {
        let text = rope("./foo.ts");
        // 显式声明 `.` 为词字符：`foo.ts` 整体算一个词（前导 `/` 仍是标点，
        // 因为路径分隔符不属于标识符）。
        assert_eq!(word_range_before_with(&text, text.len(), &['.']), 2..8);
        // 不声明 `.` 时只取 `ts`（点当标点）。
        assert_eq!(word_range_before(&text, text.len()), 6..8);
    }

    /// 普通标识符照常取全。
    #[test]
    fn word_range_takes_whole_identifier() {
        let text = rope("let value = 1;");
        assert_eq!(word_range_before(&text, 9), 4..9);
    }
}
