//! 与 GUI 无关的终端公共项。
//!
//! 这个模块的存在理由只有一个：**守护进程与 GUI 必须共用同一套常量与
//! 纯逻辑**，但守护进程不能编译 GPUI。
//!
//! 放在 `terminal/terminal.rs`（那是 `Terminal` 实体的实现，依赖 `gpui::Context`）
//! 里的任何东西，守护进程都拿不到——除非把整个 GPUI 一起编进去，而那正是
//! `deepcore` 在 musl 上构建失败的原因。因此：
//!
//! - 常量（[`MAX_SYNC_HOLD`]、[`KITTY_IMAGE_BUDGET`]）：两边必须取同一个值，
//!   各写一份迟早分叉；
//! - 纯函数（[`configure_local_shell_integration`]、[`grid_search_snapshot`]）：
//!   守护进程起 shell、抓搜索快照时用的是同一份实现，保证行为一致。
//!
//! 本模块**不得**引入 `gpui`。`deepterm-daemon` 直接依赖它。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use alacritty_terminal::event::{Event as AlacTermEvent, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point as AlacPoint};
use alacritty_terminal::term::Term;
use alacritty_terminal::tty;
use futures::channel::mpsc::UnboundedSender;

/// 单行的搜索快照：紧凑字符流 + 每个字符的列号与占宽。
///
/// 与 grid 解耦后可整体 move 到后台线程，比对过程无需再持 `FairMutex<Term>`。
#[derive(Clone, Debug, Default)]
pub struct LineSnapshot {
    /// 剔除宽字符占位格与行尾 null 后的字符流。
    pub text: String,
    /// `text` 中每个字符对应的 grid 列号；`None` 表示列号就是从 0 开始的
    /// 连续序列（绝大多数 terminal 行都是这种形态，省掉一条 `Vec<u32>`）。
    pub cols: Option<Vec<u32>>,
    /// 每个字符占的 cell 宽（1 或 2）；`None` 表示全为 1（常见路径）。
    pub widths: Option<Vec<u8>>,
}

impl LineSnapshot {
    #[inline]
    pub fn col_at(&self, index: usize) -> usize {
        self.cols
            .as_ref()
            .map_or(index, |cols| cols[index] as usize)
    }

    #[inline]
    pub fn width_at(&self, index: usize) -> usize {
        self.widths
            .as_ref()
            .map_or(1, |widths| widths[index] as usize)
    }
}

/// 整个滚动区（scrollback + 屏幕）的搜索快照。
#[derive(Clone, Debug, Default)]
pub struct SearchSnapshot {
    /// `lines[0]` 对应的 grid 行号（最旧一行，通常为负）。
    pub topmost_line: i32,
    pub lines: Vec<LineSnapshot>,
}

/// 同步更新（`CSI ?2026h`）最多允许冻住画面的时长。
///
/// # 为什么必须有这个上限
///
/// 同步更新是 TUI 的常规手法：程序发 `?2026h`、整屏重绘、最后发 `?2026l`，
/// 让终端只在完整的帧之间刷新。opencode 一次滚轮重绘会发 **51 对**
/// `?2026h/?2026l`（实测）。
///
/// 问题在于 vte 收到 `?2026h` 后**停止解析**，把后续字节全囤进 sync 缓冲，
/// 直到看见 `?2026l`——而 `StdSyncHandler` 的"超时"判的是"是否被设置"，
/// **不会自己到期**。于是只要有一帧的收尾 `?2026l` 被丢掉（流控丢帧、程序
/// 崩溃、写了一半），画面就永久冻住，后续输出也全看不见。
///
/// herdr 为此设了 `MAX_HOLD = 1s`：到点就把 `SYNC_OUTPUT` 模式强制关掉并
/// 清掉"held"标记，再安排一次重绘（`herdr-app/src/vt.rs:1674` 的
/// `render_hold_deadline` 与 `frame()` 里的强制复位）。这里对齐同一策略。
pub const MAX_SYNC_HOLD: Duration = Duration::from_millis(1000);

/// Kitty 图形协议可占用的图像内存上限（128 MB，十进制）。
///
/// ghostty 的 `image-storage-limit` 默认值是 `320 * 1000 * 1000`，这里**故意
/// 取更小**：ghostty 上传 GPU 后即释放 CPU 像素（`renderer/image.zig` 的
/// `upload` 会 `deinit` 掉 pending 数据），常驻只有 1 份 CPU + 可见图的 GPU
/// 纹理；而 deepterm 同一张图常驻约 2 份 CPU 拷贝（`Storage` 的 RGBA +
/// `ImageCache` 里 `RenderImage` 的 BGRA）再加 GPU 纹理。按 ~2.5 倍系数折算，
/// 128 MB 的实际效果约等于 ghostty 默认 320 MB 的内存占用。
///
/// 单张图上限另有 [`crate::kitty::image`] 的 `MAX_IMAGE_BYTES`
/// 把关（64 MB，不会单张吃掉整个预算）；这里是**全部图像合计**，超限按
/// 优先级淘汰。
pub const KITTY_IMAGE_LIMIT: usize = 128 * 1000 * 1000;

/// 守护进程侧的图像预算。与客户端同一上限：两边淘汰的结果不一致时，
/// 重连会丢图（守护进程已经淘汰、客户端还在等它）。
pub const KITTY_IMAGE_BUDGET: usize = KITTY_IMAGE_LIMIT;

pub fn env_value(env: &HashMap<String, String>, key: &str) -> Option<String> {
    env.get(key).cloned().or_else(|| std::env::var(key).ok())
}

pub fn local_shell_name(program: &str) -> Option<&str> {
    Path::new(program).file_name()?.to_str()
}

/// PowerShell 的 cwd 同步脚本（注入背景见 [`powershell_cwd_sync_args`]）。
///
/// 只用单引号、不含双引号：本地终端 `escape_args == false`，参数会被
/// alacritty 的 `cmdline()` 原样拼进 `CreateProcess` 命令行，外层双引号
/// 由注入函数自己补，内层也就没有可转义的对象。
pub const POWERSHELL_CWD_SYNC_SCRIPT: &str = "$global:__dt_op = $function:prompt; function global:prompt { try { if ($PWD -and $PWD.Provider.Name -eq 'FileSystem') { [System.IO.Directory]::SetCurrentDirectory($PWD.Path) } } catch {}; if ($global:__dt_op) { & $global:__dt_op } else { 'PS ' + $PWD.Path + '> ' } }";

/// Windows 下给 PowerShell 注入 cwd 同步：命中返回注入后的参数，否则返回
/// [`None`]（调用方保持原样）。
///
/// 背景：windows 上本地终端的 cwd 唯一来源是进程 PEB 轮询
/// （见 `crate::win_process_cwd`）——OSC 7 走不通：alacritty 的
/// 事件循环独占字节流、没有 `set_current_dir` 处理，PowerShell 自己也不
/// 发 OSC 7。而 PowerShell 的 `Set-Location` 只改 `$PWD`、**不回写进程
/// 当前目录**（cmd 的 `cd` 会），于是 PEB 永远停在启动目录：cd 之后 tab
/// 标签与侧边栏文件树都停在旧路径。修复方式是补 `-NoExit -Command
/// <脚本>`，把 `prompt` 包一层，每次渲染提示符时用 `$PWD` 回写进程当前
/// 目录（`[System.IO.Directory]::SetCurrentDirectory` 即 Win32
/// `SetCurrentDirectoryW`，同步更新 PEB 的 `CurrentDirectory.DosPath`，
/// 已在真实子进程上实测）。
///
/// 包 `prompt` 而不是 `Set-Location`：cd / Push-Location / Pop-Location /
/// 脚本内切目录，最终都会走到下一次提示符渲染，一处覆盖全部；包 cmdlet
/// 只能覆盖用户直接调用的那几条。
///
/// 已实测的两个顺序前提：`powershell -Command` 时 profile 先加载（我们的
/// 包装随后覆盖 `prompt`，并把用户的原提示符函数存进
/// `$global:__dt_op` 继续调用）；非文件系统 provider（`Cert:` 等）与已
/// 删除目录被 try/catch 吞掉，不会打断提示符。
pub fn powershell_cwd_sync_args(program: &str, args: &[String]) -> Option<Vec<String>> {
    // 仅 windows：unix 的 cwd 由 OSC 7 主动上报，不存在本 bug；不引入
    // 超出「Windows 兼容」范围的既有行为变更。
    if !cfg!(windows) {
        return None;
    }
    let name = local_shell_name(program)?;
    if !matches!(name, "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe") {
        return None;
    }
    // 用户已经给了 `-Command` / `-EncodedCommand` / `-File` 时不打扰：
    // 再追加一份 `-Command` 不是报错就是改变用户意图。
    if args
        .iter()
        .any(|a| matches!(a.as_str(), "-Command" | "-EncodedCommand" | "-File"))
    {
        return None;
    }
    let mut args = args.to_vec();
    args.push("-NoExit".to_string());
    args.push("-Command".to_string());
    args.push(format!("\"{POWERSHELL_CWD_SYNC_SCRIPT}\""));
    Some(args)
}

/// 给一个本地 shell 套上 deepterm 的 shell integration（OSC 7 cwd 上报、
/// 提示符标记等），并把需要的环境变量写进 `env`。
///
/// `pub(crate)` 而非私有：守护进程起 shell 时必须走**同一套**准备逻辑，
/// 否则同一个 shell 在守护进程模式下拿不到 integration，`cd` 后文件树
/// 不跟随、agent 提示符标记收不到——表现成"开了持久化之后功能少了一半"。
pub fn configure_local_shell_integration(
    program: String,
    mut args: Vec<String>,
    env: &mut HashMap<String, String>,
) -> tty::Shell {
    let Some(shell_name) = local_shell_name(&program) else {
        return tty::Shell::new(program, args);
    };

    // PowerShell 的 cwd 同步只依赖启动参数、不依赖下面要写的资源文件，
    // 所以放在资源文件写入之前：写入失败时 zsh/bash 退回默认行为可以
    // 接受，PowerShell 若跟着退回就又回到「cd 不跟随」的本 bug 了。
    if let Some(synced) = powershell_cwd_sync_args(&program, &args) {
        return tty::Shell::new(program, synced);
    }

    let Some(root) = write_local_shell_integration_files() else {
        return tty::Shell::new(program, args);
    };

    env.insert(
        "DEEPTERM_RESOURCES_DIR".to_string(),
        root.to_string_lossy().to_string(),
    );

    match shell_name {
        "zsh" if args.is_empty() => {
            // 对齐 Ghostty 的 zsh 自动注入模型：把 ZDOTDIR 指到 DeepTerm
            // 资源目录，并把用户原来的 ZDOTDIR 保存在环境变量里。zsh 启动
            // 时会自然读取该目录下的启动文件；这些 wrapper 再 source 用户
            // 原本配置并加载 OSC 7 integration，全程不会向 PTY 写入脚本文本。
            if let Some(old_zdotdir) = env_value(env, "ZDOTDIR") {
                env.insert("DEEPTERM_ZSH_ZDOTDIR".to_string(), old_zdotdir);
            }
            env.insert(
                "ZDOTDIR".to_string(),
                root.join("shell-integration/zsh")
                    .to_string_lossy()
                    .to_string(),
            );
        }
        "bash" if args.is_empty() => {
            // 对齐 Ghostty 的 bash 自动注入模型：bash 先以 POSIX 模式启动，
            // POSIX shell 会读取 ENV 指向的 integration 脚本。脚本随后关闭
            // POSIX 模式并手动恢复 bash 原本的 profile/bashrc 加载流程。
            // macOS 系统自带 /bin/bash 与 Ghostty 一样跳过自动注入，因为它的
            // Apple patch 不可靠地支持这条 ENV/POSIX 启动路径。
            if cfg!(target_os = "macos") && program == "/bin/bash" {
                return tty::Shell::new(program, args);
            }
            if let Some(old_env) = env_value(env, "ENV") {
                env.insert("DEEPTERM_BASH_ENV".to_string(), old_env);
            }
            env.insert(
                "ENV".to_string(),
                root.join("shell-integration/bash/deepterm.bash")
                    .to_string_lossy()
                    .to_string(),
            );
            env.insert("DEEPTERM_BASH_INJECT".to_string(), "1".to_string());
            if env_value(env, "HISTFILE").is_none()
                && let Some(home) = env_value(env, "HOME")
            {
                env.insert("HISTFILE".to_string(), format!("{home}/.bash_history"));
                env.insert(
                    "DEEPTERM_BASH_UNEXPORT_HISTFILE".to_string(),
                    "1".to_string(),
                );
            }
            args.push("--posix".to_string());
        }
        _ => {}
    }

    tty::Shell::new(program, args)
}

/// shell integration 脚本目录：按 uid 隔离，避免多用户共享固定路径。
/// 共享固定路径存在两类风险：多实例写竞态；同机其他用户可预建目录/
/// 替换脚本，让本应用以当前用户身份执行任意 shell 代码。
pub fn shell_integration_root() -> PathBuf {
    #[cfg(unix)]
    {
        // temp_dir 本身在 macOS/Linux 上就是按用户隔离的，再叠加 uid
        // 兜底（如 TMPDIR 被指向共享目录时）
        // SAFETY:`getuid` 为 async-signal-safe 的纯查询调用，
        // 无指针参数、无全局状态写入，多线程并发调用安全。
        let uid = unsafe { libc::getuid() };
        std::env::temp_dir().join(format!("deepterm-shell-integration-{uid}"))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("deepterm-shell-integration")
    }
}

/// 校验 integration 根目录可信：必须存在、是目录、属主为当前用户、
/// 且对 group/other 不可写（防符号链接/替换攻击）。
#[cfg(unix)]
pub fn integration_dir_is_trusted(root: &std::path::Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    match fs::metadata(root) {
        Ok(md) => {
            // SAFETY:`getuid` 同上，为只读查询，并发安全；
            // `metadata` 结果与 `getuid` 比较用于防同机预建目录攻击。
            md.is_dir()
                && md.uid() == unsafe { libc::getuid() }
                && md.permissions().mode() & 0o022 == 0
        }
        Err(_) => false,
    }
}

/// 创建目录并把权限收紧为 0700（unix）。
pub fn ensure_secure_dir(path: &std::path::Path) -> Option<()> {
    fs::create_dir_all(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Some(())
}

/// 当前主机名（OSC 7 本地主机校验用）。
///
/// unix：gethostname(2) 纯 syscall（此前为一次 `/bin/hostname` 的
/// fork+exec+waitpid，且发生在数据处理路径上）。Windows：
/// COMPUTERNAME 环境变量足够本校验用途。
pub fn hostname_via_syscall() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY:gethostname 为只读 syscall，缓冲区指针/长度均有效；
        // 名字超长时 Linux 截断并补 NUL、macOS 返回 ERANGE（此时退回空串）。
        let ok = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
        if ok != 0 {
            return String::new();
        }
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..nul]).trim().to_string()
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
}

pub fn write_local_shell_integration_files() -> Option<PathBuf> {
    let root = shell_integration_root();

    // 已存在的根目录若不可信（非本人所有 / group·other 可写），整个清除重建
    #[cfg(unix)]
    if root.exists() && !integration_dir_is_trusted(&root) {
        fs::remove_dir_all(&root).ok()?;
    }

    let bash_dir = root.join("shell-integration/bash");
    let zsh_dir = root.join("shell-integration/zsh");
    ensure_secure_dir(&root)?;
    ensure_secure_dir(&bash_dir)?;
    ensure_secure_dir(&zsh_dir)?;

    // 关键点：这些文件直接来自 Ghostty 的 shell integration 资源结构，
    // 只做 DeepTerm 命名适配。运行时复制资源文件，而不是手写/拼接 shell
    // wrapper，避免 zsh/bash 启动语义和 Ghostty 分叉。
    let integration_files = [
        (
            bash_dir.join("deepterm.bash"),
            include_str!("../assets/shell-integration/bash/deepterm.bash"),
        ),
        (
            bash_dir.join("bash-preexec.sh"),
            include_str!("../assets/shell-integration/bash/bash-preexec.sh"),
        ),
        (
            zsh_dir.join(".zshenv"),
            include_str!("../assets/shell-integration/zsh/.zshenv"),
        ),
        (
            zsh_dir.join("deepterm-integration"),
            include_str!("../assets/shell-integration/zsh/deepterm-integration"),
        ),
    ];

    for (path, content) in integration_files {
        // 行尾归一化：Windows（core.autocrlf=true）下 `include_str!` 嵌入的
        // 脚本可能带 CRLF，本地 git-bash 等 Un*x shell 会报
        // `$'\r': command not found`（与远端 bootstrap 同一问题）。
        let content = support::shell::normalize_line_endings(content);
        // 脚本只允许属主读写（0600），防止被同机其他用户篡改
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)
                .ok()?
                .write_all(content.as_bytes())
                .ok()?;
        }
        #[cfg(not(unix))]
        fs::write(&path, content.as_bytes()).ok()?;
    }

    Some(root)
}

///
/// 两类格子跳过：
/// - 行尾 null cell（稀疏行）：不算内容
/// - 宽字符占位格（WIDE_CHAR_SPACER / LEADING_WIDE_CHAR_SPACER）：
///   alacritty 把 CJK 的第二格存成空格占位，检索必须剔除，
///   否则"你好"会被拆成 你/空格/好 而永远无法命中。
///
/// 占宽用于命中尾部 end_col 的计算（CJK 宽字符占 2 格）。
pub fn grid_search_snapshot<T: EventListener>(term: &Term<T>) -> SearchSnapshot {
    let grid = term.grid();
    let total = grid.total_lines();
    let cols = grid.columns();
    let topmost = grid.topmost_line();

    let mut lines = Vec::with_capacity(total);
    for i in 0..total {
        let line = Line(topmost.0 + i as i32);
        let row = &grid[line];

        let mut text = String::with_capacity(cols);
        // Most rows are a contiguous run of single-width chars; keep the
        // per-char column/width tables lazy so the common case allocates only
        // the text `String` instead of three allocations per line.
        let mut cols_of: Option<Vec<u32>> = None;
        let mut widths_of: Option<Vec<u8>> = None;
        let mut char_count = 0usize;
        for col in 0..cols {
            let cell = &row[Column(col)];
            let spacer_flags = alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER
                | alacritty_terminal::term::cell::Flags::LEADING_WIDE_CHAR_SPACER;
            if cell.c == '\0' || cell.flags.intersects(spacer_flags) {
                continue;
            }
            let wide = if cell
                .flags
                .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR)
            {
                2
            } else {
                1
            };
            if col != char_count {
                cols_of.get_or_insert_with(|| (0..char_count as u32).collect());
            }
            if wide == 2 {
                widths_of.get_or_insert_with(|| vec![1u8; char_count]);
            }
            text.push(cell.c);
            if let Some(cols_of) = cols_of.as_mut() {
                cols_of.push(col as u32);
            }
            if let Some(widths_of) = widths_of.as_mut() {
                widths_of.push(wide);
            }
            char_count += 1;
        }
        lines.push(LineSnapshot {
            text,
            cols: cols_of,
            widths: widths_of,
        });
    }

    SearchSnapshot {
        topmost_line: topmost.0,
        lines,
    }
}

#[derive(Clone, Debug)]
pub enum DriverEvent {
    RemoteData(bytes::Bytes),
    /// SSH 连接异常断开（网络问题或连接中断）
    AbnormalDisconnect {
        reason: String,
    },
    /// 端口转发的建立结果：`message` 是给用户看的一行说明（逐条摘要，或失败原因），
    /// `ok` 表示没有失败项。逐条独立——一条失败不影响其它条。
    ///
    /// 注意：系统 ssh 路径（`-R`）拿不到远端确认，那里的 `ok: true` 只表示
    /// 「已随连接请求转发」，不代表绑定成功——文案里已如实说明。
    PortForward {
        message: String,
        ok: bool,
    },
}

#[derive(Clone)]
pub struct ZedListener(pub UnboundedSender<AlacTermEvent>);

/// 远程数据驱动事件通道。
///
/// 有界（async_channel）：SSH 读循环在 UI 消费不过来时通过 `send().await`
/// 挂起，背压经 SSH 窗口传导到远端，避免无界队列在 UI 卡顿时无限膨胀。
#[derive(Clone)]
pub struct DriverListener(pub async_channel::Sender<DriverEvent>);

impl EventListener for ZedListener {
    fn send_event(&self, event: AlacTermEvent) {
        self.0.unbounded_send(event).ok();
    }
}

/// Compact snapshot of the fields from alacritty's `Cell` that the render
/// pipeline actually reads.
///
/// `IndexedCell.cell` stores this instead of a full `alacritty_terminal::Cell`
/// so that the per-frame clone of every visible cell (see `update_last_content`)
/// copies only `c`/`fg`/`bg`/`flags`/`underline_color`. OSC8 hyperlinks are
/// preserved separately as an interned `IndexedCell.hyperlink` (`None` for the
/// vast majority of cells) so hover hit-testing can run without the term lock.
/// See `link_detector::detect_hyperlinks_in_line`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackedCell {
    pub c: char,
    pub fg: alacritty_terminal::vte::ansi::Color,
    pub bg: alacritty_terminal::vte::ansi::Color,
    pub flags: alacritty_terminal::term::cell::Flags,
    /// SGR 58 下划线专用色（None = 未设置，渲染时回退前景色）。
    pub underline_color: Option<alacritty_terminal::vte::ansi::Color>,
}

impl From<&alacritty_terminal::term::cell::Cell> for PackedCell {
    #[inline]
    fn from(cell: &alacritty_terminal::term::cell::Cell) -> Self {
        Self {
            c: cell.c,
            fg: cell.fg,
            bg: cell.bg,
            flags: cell.flags,
            underline_color: cell.underline_color(),
        }
    }
}

/// 视口快照里的一个单元格。
///
/// `PartialEq` 是给平价测试用的：增量路径与整体重建必须逐格完全一致，
/// 包括 `zerowidth`（Kitty `U=1` 占位符的行/列编码）与 `hyperlink`。
/// 手写比对容易漏掉后来新增的字段，整格比较则不会。
#[derive(Clone, Debug, PartialEq)]
pub struct IndexedCell {
    pub point: AlacPoint,
    pub cell: PackedCell,
    /// 该单元格的组合变音符（zero-width），最多前 3 个。
    ///
    /// 只有 Kitty 图形协议的 Unicode 占位符（U+10EEEE）会读它——行/列下标
    /// 编码在第 1/2 个变音符、图像 id 的高 8 位在第 3 个（见
    /// [`crate::kitty::unicode`]）。绝大多数单元格是 `None`，所以
    /// 放在 `IndexedCell` 而不是 `PackedCell` 上：后者要维持 `Copy`，而
    /// alacritty 的 `zerowidth()` 返回的是借用切片。
    pub zerowidth: Option<[char; 3]>,
    /// OSC8 hyperlink for this cell (`None` = no link).
    /// alacritty's `Hyperlink` is `Arc`-backed, so snapshotting it per cell
    /// costs one refcount bump and no string allocation; `id`/`uri` strings
    /// are only materialized when grouping ranges for hover hit-testing.
    pub hyperlink: Option<alacritty_terminal::term::cell::Hyperlink>,
}

/// 取一个单元格的前 3 个组合变音符，没有则返回 `None`。
///
/// 位置不足 3 个时后面的位置填 `'\0'`；这些位置永远不会被查到
/// （占位符解码按 `diacritics[0]`/`[1]`/`[2]` 顺序读取，读不到就算"没写"，
/// 所以需要能区分"没有第 3 个变音符"与"第 3 个变音符是某个值"）。
pub fn packed_zerowidth(cell: &alacritty_terminal::term::cell::Cell) -> Option<[char; 3]> {
    let chars = cell.zerowidth()?;
    let mut out = ['\0'; 3];
    for (slot, ch) in out.iter_mut().zip(chars.iter()) {
        *slot = *ch;
    }
    Some(out)
}
