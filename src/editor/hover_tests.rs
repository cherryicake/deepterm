//! hover / 编辑器快捷键的**归属**测试。
//!
//! 与 `hover.rs` 的纯函数测试、`hover_sticky_tests` 的状态机测试不同：
//! 这里只回答一个问题 —— 用户按下的这个键，在编辑区里到底归谁。
//!
//! 「归谁」比看上去重要：gpui 在 macOS 上 `prefer_character_input` 恒为
//! false（`gpui_macos/events.rs` 的 `KeyDownEvent` 构造），绑定命中就
//! `stop_propagation`，平台输入处理器再也拿不到这个字符。所以一个绑错
//! 上下文的快捷键会**静默吃掉字符输入**，而不是「多触发一个动作」。

use super::*;

/// 与 `EditorInput` 渲染时一致的上下文栈：外层 `EditorPanel` + 内层 `Input`。
fn editor_contexts(vim_mode: Option<&str>) -> Vec<gpui::KeyContext> {
    let mut panel = crate::keymap::default_key_context();
    panel.add("EditorPanel");

    let mut input = crate::keymap::default_key_context();
    input.add("Input");
    match vim_mode {
        Some(mode) => {
            input.add("VimControl");
            input.set("vim_mode", mode);
            input.set("vim_operator", "none");
        }
        None => input.add(crate::editor::vim::NO_VIM_CONTEXT),
    }
    vec![panel, input]
}

fn resolve(cx: &mut gpui::App, keystroke: &str, vim_mode: Option<&str>) -> Option<String> {
    let keys: Vec<gpui::Keystroke> = keystroke
        .split_whitespace()
        .map(|key| {
            gpui::Keystroke::parse_with_os(key, crate::keymap::default_operating_system())
                .expect("击键应可解析")
        })
        .collect();
    let stack = editor_contexts(vim_mode);
    let (bindings, _) = cx.key_bindings().borrow().bindings_for_input(&keys, &stack);
    bindings
        .first()
        .map(|binding| binding.action().name().to_string())
}

fn init_keymaps(cx: &mut gpui::App, vim: bool) {
    crate::settings::SettingsStore::init_for_test(cx);
    crate::settings::SettingsStore::update_user(cx, |content| {
        content.vim.enabled = vim;
    });
    crate::theme::init(cx);
    crate::sidebar_view::font_settings::FontState::init(cx);
    // `Hover` 等 LSP 快捷键注册在 Rust 侧（`Editor::init`），只加载 JSON 键位表
    // 是看不到它们的 —— 漏这一步，测试会对所有键都返回 `None` 而「假通过」。
    crate::editor::init(cx);
    crate::keymap::reload(cx);
}

/// 回归：大写 `K` 在普通编辑 / vim Insert 下必须是**字符**，不能是 hover。
///
/// `Hover` 曾绑在 `EditorPanel` 的 `K` 上。`EditorPanel` 覆盖整个编辑区
/// （vim 开不开、Insert 还是 Normal 都在它里面），而 `Input` 深度上没有同名
/// 绑定压过它 —— 于是每打一个大写 K 都会触发一次 hover 请求、字符本身被
/// 吃掉（gpui/macOS 绑定命中即 `stop_propagation`）。
///
/// 对照 Zed：`K` 只在 `Input && vim_mode == normal` 段
/// （`assets/keymaps/vim.json` 的 `"shift-k": "editor::Hover"`）；非 vim 用户
/// 用 `cmd-k cmd-i`（`default-macos.json`），与字符输入永不冲突。
#[gpui::test]
fn capital_k_is_a_character_outside_vim_normal(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| init_keymaps(cx, false));
    for mode in [None, Some("insert")] {
        let resolved = cx.update(|cx| resolve(cx, "shift-k", mode));
        assert!(
            !resolved
                .as_deref()
                .is_some_and(|action| action.ends_with("Hover")),
            "vim_mode={mode:?} 时大写 K 不得命中 hover（会把字符输入吃掉）；实际 {resolved:?}"
        );
    }
}

/// vim Normal 下大写 `K` 仍然是 hover（语义与 Zed 一致）。
#[gpui::test]
fn capital_k_is_hover_in_vim_normal(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| init_keymaps(cx, true));
    let resolved = cx.update(|cx| resolve(cx, "shift-k", Some("normal")));
    assert!(
        resolved
            .as_deref()
            .is_some_and(|action| action.ends_with("Hover")),
        "vim Normal 下大写 K 必须是 hover；实际 {resolved:?}"
    );
}

/// 非 vim 用户也要能触发 hover（本仓用 `alt-h`）。
///
/// 不采用 Zed 的 `cmd-k cmd-i`：本仓 `secondary-k` 被全局绑给 SSH 选择器，
/// gpui 会把 `cmd-k` 挂起一秒等第二键，等于拖慢那个全局快捷键。
#[gpui::test]
fn hover_has_a_non_vim_shortcut(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| init_keymaps(cx, false));
    let resolved = cx.update(|cx| resolve(cx, "alt-h", None));
    assert!(
        resolved
            .as_deref()
            .is_some_and(|action| action.ends_with("Hover")),
        "没有 vim 时必须留一个不与字符输入冲突的 hover 快捷键；实际 {resolved:?}"
    );
}
