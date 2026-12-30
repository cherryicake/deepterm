//! DeepTerm 应用库：GUI 侧业务模块。
//!
//! 这个文件只做三件事：
//!
//! 1. **声明模块**——每个 `pub mod` 对应 `src/` 下的一个目录；
//! 2. **转发独立 crate**——`support` / `vt` / `agent` / `ssh` / `daemon` 是
//!    workspace 成员，这里用 `pub use <crate>;` 让全仓既有的 `crate::ssh::xxx`
//!    这类路径继续成立。旧写法是 `src/ssh.rs` 里写一行 `pub use ssh::*;`，
//!    那只是给编译器看的一层空壳文件，删掉后路径不变；`vim` 引擎同样是独立
//!    crate（`crates/vim`），但 `src/editor/vim` 还承载设置/输入框/键位接线胶水，故
//!    保持模块形式并在内部 `pub use vim_crate::*` 转发核心引擎；
//! 3. **启动初始化**——[`init`] 按顺序装配各子系统的全局状态。
//!
//! 窗口本体（`AppWindow`）在 [`workspace::app_window`]，不在这里：它一度占据本
//! 文件 1.9k 行，但它是「窗口」这个层次的实现，放在模块根目录只会让所有改动
//! 都触发全 crate 重编。

pub mod assets;
pub mod builtin_commands;
pub mod components;
pub mod editor;
pub mod file_manager;
pub mod keymap;
pub mod settings;
pub mod settings_view;
pub mod sidebar_view;
pub mod single_instance;
pub mod ssh_view;
pub mod terminal;
pub mod terminal_view;
pub mod theme;
pub mod updater;
pub mod workspace;

/// 独立 crate 的转发。
///
/// `pub use <crate>;` 会把整个 crate 根命名空间挂到 `crate::<name>` 下，等价于
/// 原来的 `pub use <crate>::*;`，但**不需要**再占用一个 `src/<name>.rs`。
///
/// `support` 额外改名为 `utils`：它在本仓库里的历史路径是 `crate::utils::xxx`。
pub use agent;
pub use agent::programs;
pub use daemon;
pub use ssh;
pub use support as utils;

pub use updater::CheckForUpdates;
pub use workspace::app_window::{AppWindow, NewWindow, OpenSettings, Quit};

/// 测试二进制的分配计数器装配（见 [`utils::alloc_probe`]）。
/// 仅 `cargo test`（lib 自身 harness）时存在；bench 由各自的
/// bench crate 自行声明，正式构建不受影响。
#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: utils::alloc_probe::CountingAllocator<std::alloc::System> =
    utils::alloc_probe::CountingAllocator {
        inner: std::alloc::System,
    };

/// 应用启动时的子系统初始化（`main.rs` 调用）。
///
/// 抽到库里是为了**可测**：`main.rs` 是二进制目标，`cargo test --lib`
/// 覆盖不到它。此前 `vim::init` 漏调用导致 `Registers` / `Marks` 两个全局
/// 从未注册，用户按 `yy` 直接 panic——而测试全绿，因为它们各自手动装了
/// 那两个全局，走的不是生产路径。
///
/// 顺序有依赖，不要随意调整：
/// 1. `settings` 必须最先（theme/font/keymap 都从它取值）；
/// 2. `keymap` 依赖 settings（vim 开关决定是否加载 vim 键位表）；
/// 3. `lsp` 必须在 `editor` 之前（开 tab 时向它查询服务器）；
/// 4. `vim` 必须在任何编辑操作之前（寄存器/标记是编辑路径上的全局）。
pub fn init(cx: &mut gpui::App) {
    settings::init(cx);
    theme::init(cx);
    settings::FontState::init(cx);
    keymap::init(cx);
    file_manager::watcher::init(cx);
    editor::lsp::init(cx);
    editor::vim::init(cx);
    components::init(cx);
    terminal_view::init(cx);
    workspace::init(cx);
    editor::init(cx);
    workspace::window_manager::WindowManager::init(cx);
    updater::init(cx);

    // macOS 的 Cmd+Q 走平台原生退出，不保证经过 `actions!(Quit)`；只靠
    // 快捷键 Action 补存会漏掉用户最常见的退出路径。退出钩子在任何退出
    // 方式下都先同步落盘，保证活动 Tab、窗口尺寸和远端挂接地址是最新的。
    cx.on_app_quit(|cx| {
        for handle in cx.windows() {
            if let Some(handle) = handle.downcast::<AppWindow>() {
                let _ = handle.update(cx, |app, _window, cx| app.flush_pending_save(cx));
            }
        }
        async {}
    })
    .detach();
}

#[cfg(test)]
mod init_tests {
    /// 启动初始化必须注册 vim 的两个全局。
    ///
    /// 回归：`vim::init` 曾在 `main.rs` 里漏调用，`Registers` / `Marks`
    /// 从未注册，用户按 `yy` 就 panic
    /// （`no global registered of type deepterm::vim::registers::Registers`）。
    ///
    /// 这条用例驱动的是**生产同一条初始化函数**（`crate::init`），
    /// 而不是测试里手动装全局——后者会让这类漏接线永远隐形。
    #[gpui::test]
    fn init_registers_vim_globals(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::init(cx);
        });
        cx.update(|cx| {
            assert!(
                cx.has_global::<crate::editor::vim::Registers>(),
                "crate::init must register vim Registers"
            );
            assert!(
                cx.has_global::<crate::editor::vim::Marks>(),
                "crate::init must register vim Marks"
            );
        });
    }

    /// 启动初始化必须注册其余关键全局（同一类缺陷的通用护栏）。
    #[gpui::test]
    fn init_registers_core_globals(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::init(cx);
        });
        cx.update(|cx| {
            assert!(
                cx.has_global::<crate::settings::SettingsStore>(),
                "SettingsStore"
            );
            assert!(cx.has_global::<crate::theme::ThemeState>(), "ThemeState");
            assert!(cx.has_global::<crate::settings::FontState>(), "FontState");
            assert!(
                cx.has_global::<crate::editor::lsp::LspManager>(),
                "LspManager"
            );
        });
    }
}
