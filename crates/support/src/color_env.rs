//! 清掉从**启动环境**继承来的「关配色」变量。
//!
//! 终端模拟器不该把自己被拉起来时的环境永久烙进用户的 shell。GUI 应用由
//! launchd 启动，其环境往往继承自某个脚本化调用方（CI、编辑器内置终端、
//! agent 沙箱……），而这类调用方习惯性地导出 `NO_COLOR=1` / `FORCE_COLOR=0`
//! 来让它自己收集到的日志保持纯文本。这些变量一旦进入本进程，就会随
//! `fork` 传给每一个 shell 与 TUI：
//!
//! - `NO_COLOR` 让任何遵守 <https://no-color.org> 的程序整体降级成单色——
//!   grok 一类的 TUI 会直接判定「终端不支持颜色」，连主题列表都只剩不依赖
//!   truecolor 的几个，用户看到的就是「整个界面没有任何主题色」；
//! - `FORCE_COLOR=0` 是 Node 生态对同一件事的另一个开关；
//! - `CLICOLOR=0` / `CLICOLOR_FORCE=0` 是 BSD 系的对应约定。
//!
//! 判据是「这些变量属于**启动本进程的那个环境**，不属于用户的 shell」：用户
//! 若确实想要单色，在 `.zshrc` 里自己导出即可，那会覆盖这里的清理。
//!
//! `TERM` 不在此列：每个 PTY 的 `TERM` 由 `vt::mappings::default_terminal_env`
//! 单独设定（`deepterm` 或 `xterm-256color`），启动环境里的 `TERM=dumb` 漏不进
//! 子进程。

/// 会压制配色的环境变量。
///
/// 只收**跨工具通用**的四个。工具私有开关（`CARGO_TERM_COLOR`、
/// `NPM_CONFIG_COLOR`、`PIP_NO_COLOR`、`GRADLE_OPTS`、`MAVEN_OPTS`……）
/// 刻意不动：它们既可能是启动方的策略，也可能是用户的偏好，终端模拟器
/// 没有依据区分。`NO_COLOR` 这一族则是「我在收集纯文本日志」的通用信号，
/// 与「我想要一个没有颜色的终端」是两件事。
pub const INHERITED_COLOR_OPT_OUTS: &[&str] =
    &["NO_COLOR", "FORCE_COLOR", "CLICOLOR", "CLICOLOR_FORCE"];

/// 从本进程环境里删除 [`INHERITED_COLOR_OPT_OUTS`]。
///
/// # 调用时机
///
/// 必须在起线程**之前**调用一次：进程环境表不是线程安全的，而此后再进来的
/// 子进程（shell、SSH、ConPTY）都会继承清理后的环境。两个入口分别在
/// `src/bin/deepterm.rs`（GUI）与 `crates/daemon/src/main.rs`（core / holder /
/// stdio 桥）的启动早期——PTY 可能由其中任何一个进程创建。
///
/// 幂等：变量不存在时是空操作。
pub fn strip_inherited_color_opt_outs() {
    for name in INHERITED_COLOR_OPT_OUTS {
        // SAFETY: 约定见函数文档——只在启动早期、任何线程创建之前调用，
        // 因此没有其它线程可能在并发读写环境表（这正是 `remove_var` 被标成
        // unsafe 的唯一原因）。
        unsafe { std::env::remove_var(name) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 名单里不能有重复项：重复只会多一次 `remove_var`，但说明有人复制粘贴
    /// 时没看一眼。
    #[test]
    fn opt_out_names_are_unique() {
        let mut names = INHERITED_COLOR_OPT_OUTS.to_vec();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(
            before,
            names.len(),
            "名单里有重复项：{INHERITED_COLOR_OPT_OUTS:?}"
        );
    }

    /// `NO_COLOR` 必须被清掉——它是「整个终端没有主题色」的直接原因。
    #[test]
    fn no_color_is_stripped() {
        assert!(
            INHERITED_COLOR_OPT_OUTS.contains(&"NO_COLOR"),
            "NO_COLOR 必须清理，否则遵守 no-color.org 的 TUI 一律变单色"
        );
    }

    /// `TERM` 不得进入名单：每个 PTY 的 `TERM` 由 `default_terminal_env` 单独
    /// 设定，这里动它会把真正的终端类型也抹掉。
    #[test]
    fn term_is_not_stripped() {
        assert!(
            !INHERITED_COLOR_OPT_OUTS.contains(&"TERM"),
            "TERM 属于终端身份，由 `default_terminal_env` 逐 PTY 设定"
        );
    }

    /// 实际删除，且不留空值：`NO_COLOR=`（空串）在多数实现里**仍然算已设置**，
    /// 所以必须真正 unset。
    #[test]
    fn stripping_removes_the_variables_entirely() {
        let previous = std::env::var_os("NO_COLOR");
        // SAFETY: 这几个变量只有本模块关心；函数结束时恢复原值。
        unsafe { std::env::set_var("NO_COLOR", "1") };
        assert!(std::env::var_os("NO_COLOR").is_some());

        strip_inherited_color_opt_outs();

        assert!(
            std::env::var_os("NO_COLOR").is_none(),
            "清理必须真正 unset；置空字符串仍会被多数程序判成已设置"
        );

        // 恢复原值，避免影响同进程里其它用例。
        // SAFETY: 同上。
        unsafe {
            match previous {
                Some(value) => std::env::set_var("NO_COLOR", value),
                None => std::env::remove_var("NO_COLOR"),
            }
        }
    }
}
