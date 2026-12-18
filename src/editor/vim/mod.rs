//! Vim 的 deepterm 集成层。
//!
//! 核心引擎在独立 workspace crate `crates/vim`（依赖别名 `vim_crate`）：
//! 模式/待决状态、action 声明、motion/object/operator、寄存器/标记，以及
//! 宿主无关的 [`engine::VimHost`] / [`engine::VimActions`] 抽象都在那里。
//! 本模块通过 `pub use vim_crate::*;` 保持全仓既有 `crate::editor::vim::...` 路径，
//! 并只保留应用胶水：
//!
//! - 全局注册（`init`）与设置读取（`enabled` / `initial_state`）；
//! - [`InputState::sync_vim_state`] 及 `disable_all`；
//! - [`input_host`]：`InputState` 的 `VimHost` 适配器；
//! - `vim_action_wrappers!`：为各宿主生成 action 接线包装方法；
//! - 端到端 vim 回归测试（`vim_tests`；纯引擎单测在 `crates/vim` 内）。

pub use vim_crate::*;

mod input_host;
#[cfg(test)]
#[path = "vim_tests.rs"]
mod vim_tests;

/// 为 [`engine::VimActions`] 的 action 方法生成宿主同名的 inherent 包装方法。
///
/// `window.listener_for` 需要具体的 `fn(&mut Self, &Action, &mut Window,
/// &mut Context<Self>)` 函数项；而 `VimActions<Cx>` 是泛型 trait，裸写
/// `Type::vim_xxx` 无法推断 `Cx`。每个宿主模块用这个宏固定 `Cx` 并转发到
/// 共享引擎，既保留原有接线写法，又让所有宿主共用同一实现。
macro_rules! vim_action_wrappers {
    ($host:ty, $cx:ty, { $($name:ident : $action:ty),* $(,)? }) => {
        impl $host {
            $(
                pub(crate) fn $name(
                    &mut self,
                    action: &$action,
                    window: &mut gpui::Window,
                    cx: &mut $cx,
                ) {
                    <$host as crate::editor::vim::engine::VimActions<$cx>>::$name(
                        self, action, window, cx,
                    )
                }
            )*
        }
    };
}
pub(crate) use vim_action_wrappers;

use gpui::App;

/// 初始化 vim。
///
/// action 的注册走编译期的 `inventory`（`actions!` 宏内部），无需运行时注册；
/// 键位表由 `crate::keymap` 在 `settings.vim.enabled` 时加载。这里只安装
/// 跨标签共享的全局状态（寄存器/标记），并做一次设置日志便于定位问题。
pub fn init(cx: &mut App) {
    // 寄存器跨标签共享（vim 里 `"ayy` 之后切文件也能 `"ap`），所以是全局的。
    Registers::init(cx);
    Marks::init(cx);
    if enabled(cx) {
        log::info!("vim 模式已启用");
    }
}

/// 用户是否开启了 vim 模式。
pub fn enabled(cx: &App) -> bool {
    cx.try_global::<crate::settings::SettingsStore>()
        .and_then(|store| store.get::<crate::settings::VimContent>())
        .is_some_and(|vim| vim.enabled)
}

impl crate::components::input::InputState {
    /// 本输入框是否接受 vim 状态。
    ///
    /// 只有代码编辑器（含以「编辑」模式打开的 md 文件）接受：普通输入框里
    /// `h`/`j`/`k`/`l` 是要输入的字符而不是移动，一旦装上 vim，Normal 模式
    /// 会吞掉它们，搜索框、表单、提交框会变成「打不了字」。
    pub(crate) fn vim_capable(&self) -> bool {
        self.mode.is_code_editor()
    }

    /// 按设置同步 vim 状态：能装且开关打开时装上，否则清掉。
    ///
    /// 返回状态是否发生变化，调用方据此决定要不要 `notify`。
    /// 唯一入口——创建与设置变更两条路径共用，避免两处判断漂移。
    pub(crate) fn sync_vim_state(&mut self, cx: &App) -> bool {
        if self.vim_capable() && enabled(cx) {
            if self.vim.is_none() {
                self.vim = initial_state(cx);
                return true;
            }
        } else if self.vim.is_some() {
            self.vim = None;
            self.vim_insert_buffer.clear();
            self.vim_insert_start = None;
            return true;
        }
        false
    }
}

/// 按设置同步所有编辑器的 vim 状态。
///
/// 开启时给尚未启用 vim 的编辑器装上状态；关闭时清掉——清掉是必需的，
/// 否则残留的 Normal 模式会继续吞按键，而 vim 键位表已随开关卸载，
/// 编辑器在重启前无法输入。
///
/// 只装 [`InputState::vim_capable`] 的输入框：vim 是给代码/文本编辑器的，
/// 普通输入框（搜索、表单、提交框）装上它连打字都会失效。Markdown 实时
/// 编辑器（`LiveMarkdownView`）自己观察 `SettingsStore` 并调用同口径的
/// `sync_vim_state`，无需在这里枚举实体。
pub fn disable_all(cx: &mut App) {
    let inputs = crate::components::input::state::all_input_states();

    for input in inputs {
        input.update(cx, |state, cx| {
            if state.sync_vim_state(cx) {
                cx.notify();
            }
        });
    }
}

/// 从设置构造初始 vim 状态。
pub fn initial_state(cx: &App) -> Option<VimState> {
    if !enabled(cx) {
        return None;
    }
    let settings = cx
        .try_global::<crate::settings::SettingsStore>()
        .and_then(|store| store.get::<crate::settings::VimContent>())?;
    Some(VimState::from_config(
        &settings.default_mode,
        &settings.normal_cursor_shape,
        settings.relative_line_numbers,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::KeyContext;

    fn context_of(state: &VimState) -> KeyContext {
        let mut context = crate::keymap::default_key_context();
        context.add("Input");
        state.extend_key_context(&mut context);
        context
    }

    #[test]
    fn normal_mode_blocks_text_input_and_sets_context() {
        let state = VimState::default();
        assert!(state.blocks_text_input(), "Normal 不接受文本输入");

        let context = context_of(&state);
        assert!(context.contains("VimControl"));
        assert_eq!(context.get("vim_mode").map(|v| v.as_ref()), Some("normal"));
        assert_eq!(
            context.get("vim_operator").map(|v| v.as_ref()),
            Some("none")
        );
    }

    #[test]
    fn insert_mode_allows_text_input_and_omits_vim_control() {
        let state = VimState {
            mode: VimMode::Insert,
            ..VimState::default()
        };
        assert!(!state.blocks_text_input(), "Insert 必须接受文本输入");

        let context = context_of(&state);
        assert_eq!(context.get("vim_mode").map(|v| v.as_ref()), Some("insert"));
        assert!(
            !context.contains("VimControl"),
            "Insert 下不应暴露 vim 通用键位"
        );
    }

    #[test]
    fn visual_modes_map_to_visual_context() {
        for mode in [VimMode::Visual, VimMode::VisualLine] {
            let state = VimState {
                mode,
                ..VimState::default()
            };
            let context = context_of(&state);
            assert_eq!(
                context.get("vim_mode").map(|v| v.as_ref()),
                Some("visual"),
                "{mode:?}"
            );
            assert!(context.contains("VimControl"), "{mode:?}");
        }
    }

    #[test]
    fn operator_stack_drives_operator_context() {
        let mut state = VimState::default();
        assert_eq!(state.active_operator_id(), "none");

        state.operator_stack.push(Operator::Delete);
        assert_eq!(state.active_operator_id(), "d");
        assert_eq!(
            context_of(&state).get("vim_operator").map(|v| v.as_ref()),
            Some("d")
        );

        state
            .operator_stack
            .push(Operator::Object { around: false });
        assert_eq!(state.active_operator_id(), "i", "内层对象前缀优先");

        state.operator_stack.push(Operator::Object { around: true });
        assert_eq!(state.active_operator_id(), "a");
    }

    #[test]
    fn settings_drive_default_mode_and_cursor() {
        let mut settings = crate::settings::VimContent {
            enabled: true,
            ..Default::default()
        };
        settings.default_mode = "insert".to_string();
        let state = VimState::from_config(
            &settings.default_mode,
            &settings.normal_cursor_shape,
            settings.relative_line_numbers,
        );
        assert_eq!(state.mode, VimMode::Insert);

        settings.default_mode = "normal".to_string();
        settings.normal_cursor_shape = "hollow".to_string();
        let state = VimState::from_config(
            &settings.default_mode,
            &settings.normal_cursor_shape,
            settings.relative_line_numbers,
        );
        assert_eq!(state.mode, VimMode::Normal);
        assert_eq!(
            state.normal_cursor_shape,
            crate::components::input::CursorShape::Hollow
        );
    }

    #[test]
    fn unknown_cursor_shape_falls_back_to_block() {
        let settings = crate::settings::VimContent {
            enabled: true,
            normal_cursor_shape: "nonsense".to_string(),
            ..Default::default()
        };
        let state = VimState::from_config(
            &settings.default_mode,
            &settings.normal_cursor_shape,
            settings.relative_line_numbers,
        );
        assert_eq!(
            state.normal_cursor_shape,
            crate::components::input::CursorShape::Block
        );
    }
}
