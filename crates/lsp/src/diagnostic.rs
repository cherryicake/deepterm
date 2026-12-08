//! 诊断与补全结果的**纯数据**形态。
//!
//! 这里的类型与 app 侧 `editor::syntax::Diagnostic` / `DiagnosticSeverity`
//! 逐字段同构，但**不带任何 UI 方法**（配色、波浪线那类挂在 gpui 上的
//! 逻辑留在 app 侧）。
//!
//! 为什么要复制一份：诊断的产出属于协议层（LSP 响应 → 结构化数据），
//! 而它的展示属于 UI 层。把前者放进本 crate 才能让协议层不依赖 gpui；
//! 两者之间的转换由 app 侧的 `impl From<lsp::Diagnostic> for
//! editor::syntax::Diagnostic` 承担（约 15 行），代价远低于把整个 LSP
//! 客户端留在 app 里。

use std::ops::Range;

/// 诊断级别。
///
/// 与 app 侧 `editor::syntax::DiagnosticSeverity` 同序：`Error` 最重要。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticSeverity {
    Hint,
    Info,
    Warning,
    Error,
}

/// 一条诊断。`range` 是 UTF-8 字节区间。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub range: Range<usize>,
    pub severity: DiagnosticSeverity,
    /// 面向用户的说明（hover / 状态栏用）。
    pub message: String,
    /// 产出方标识，如 `"lsp:rust-analyzer"`。
    pub source: Option<String>,
}

impl Diagnostic {
    pub fn new(
        range: Range<usize>,
        severity: DiagnosticSeverity,
        message: impl Into<String>,
    ) -> Self {
        Self {
            range,
            severity,
            message: message.into(),
            source: None,
        }
    }

    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }
}
