//! 内置的 shell integration 脚本。
//!
//! 本地终端与远端 SSH 会话共用同一份资源：本地由 [`crate::vt_shared`] 写到
//! 运行时目录，远端由 `ssh` crate 拼进 bootstrap 脚本。两份拷贝曾各自维护，
//! 修改时极易只改一侧，导致本地与远端行为静默分叉——所以统一从这里取。

/// bash 集成入口（设置 prompt 标记、上报 OSC 1337 等）。
pub const BASH_INTEGRATION: &str = include_str!("../assets/shell-integration/bash/deepterm.bash");

/// bash-preexec：把命令开始/结束钩子接进 bash。
pub const BASH_PREEXEC: &str = include_str!("../assets/shell-integration/bash/bash-preexec.sh");

/// zsh 的 `.zshenv`（ZDOTDIR 指向集成目录后由 zsh 自动 source）。
pub const ZSH_ENV: &str = include_str!("../assets/shell-integration/zsh/.zshenv");

/// zsh 的集成主体（prompt 标记、precmd/preexec）。
pub const ZSH_INTEGRATION: &str =
    include_str!("../assets/shell-integration/zsh/deepterm-integration");
