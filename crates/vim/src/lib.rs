//! 可复用的 Vim/Nvim 引擎 crate。
//!
//! 本 crate 不依赖 deepterm 应用层：通过 [`engine::VimHost`] 适配任意宿主
//! （代码编辑器、Markdown 实时编辑器、测试宿主等），所有按键 action、模式/
//! 待决状态、motion/object/operator、寄存器与标记逻辑都在这里共享。
//! 宿主只需提供文本、光标/选区、编辑与撤销等原语；应用特有的设置读取、
//! 输入框胶水与键位接线留在 `deepterm` 的 `crate::editor::vim` 集成层。

pub mod actions;
pub mod engine;
pub mod marks;
pub mod motion;
pub mod object;
pub mod registers;
pub mod state;
mod text;

pub use marks::Marks;
pub use registers::Registers;
pub use state::{CursorShape, MotionKind, Operator, VimMode, VimState};
pub use text::{is_word_char, word_range_at};

/// 普通输入框的键位上下文标记：vim 键位对这个输入框整体不适用。
///
/// 详细原因见 `assets/keymaps/vim.json` 与 deepterm 应用层 `crate::editor::vim` 的文档。
pub const NO_VIM_CONTEXT: &str = "NoVim";

use gpui::KeyContext;

impl VimState {
    /// 把模式写入键位上下文。
    ///
    /// 产出的谓词与 `assets/keymaps/vim.json` 的 `context` 字段一一对应：
    ///
    /// - `VimControl` —— Normal / Visual / 操作符待决时存在；
    /// - `vim_mode == normal|insert|replace|visual` —— 模式专属键位；
    /// - `vim_operator == d|y|c|i|a|none` —— 操作符待决时的后续键位。
    pub fn extend_key_context(&self, context: &mut KeyContext) {
        let mode = match self.mode {
            VimMode::Normal => "normal",
            VimMode::Insert => "insert",
            VimMode::Replace => "replace",
            VimMode::Visual | VimMode::VisualLine => "visual",
        };

        let operator = self.active_operator_id();

        if matches!(
            self.mode,
            VimMode::Normal | VimMode::Visual | VimMode::VisualLine
        ) {
            context.add("VimControl");
        }

        context.set("vim_mode", mode);
        context.set("vim_operator", operator);
    }

    /// 当前操作符的键位标识；无操作符时为 `none`。
    pub fn active_operator_id(&self) -> &'static str {
        match self.operator_stack.last() {
            Some(Operator::Delete) => "d",
            Some(Operator::Yank) => "y",
            Some(Operator::Change) => "c",
            Some(Operator::Object { around: false }) => "i",
            Some(Operator::Object { around: true }) => "a",
            None => "none",
        }
    }

    /// 是否处于「不接受文本输入」的模式。
    pub fn blocks_text_input(&self) -> bool {
        matches!(
            self.mode,
            VimMode::Normal | VimMode::Visual | VimMode::VisualLine
        )
    }
}
