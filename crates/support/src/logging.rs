//! 两个可执行文件共用的启动杂项：日志初始化与路径约定。
//!
//! `deepterm`（GUI）与 `deepcore`（终端守护进程）是两个独立进程，但它们
//! **必须写同一套日志配置**：排查"终端为什么没恢复"这类问题时，两边的
//! 时间线要能对着看。这份逻辑放库里，`src/cli/*.rs` 只保留各自的入口。

use std::io::{Seek as _, Write as _};

/// 日志文件上限：超过后**只保留末尾一小段**，不生成 `.1` 备份。
///
/// 之前是 16 MB + 一份 `.log.1`；用户只需要"崩溃前最后一点日志"，
/// 不需要多份历史文件。
///
/// 但 1 MiB / 保留 256 KiB 太小了：长跑进程（开一整天）里，256 KiB 只够
/// 十几分钟，排查"内存是从什么时候涨上去的"时历史早被裁掉了——实测一次
/// 3 小时的会话只剩最后 66 分钟。改成 8 MiB / 保留 4 MiB，对磁盘依旧无感
/// （单文件、无备份），但能覆盖数小时。
pub const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

/// 超限后保留的末尾字节数。
pub const KEEP_LOG_BYTES: usize = 4 * 1024 * 1024;

/// 单文件、超限裁尾的日志 writer。
///
/// `env_logger::Target::Pipe` 要求 `Write + Send`，这里只实现 `write`/
/// `flush`；裁剪失败（磁盘满、权限）时继续写当前文件，不能因为日志问题
/// 影响应用启动/运行。
pub struct CappedLog {
    path: std::path::PathBuf,
    file: std::fs::File,
    len: u64,
}

impl CappedLog {
    pub fn open(path: std::path::PathBuf) -> std::io::Result<Self> {
        // 升级清理：旧版本会留 `deepterm.log.1`，不再需要。
        let legacy_backup = path.with_extension("log.1");
        let _ = std::fs::remove_file(&legacy_backup);

        let mut file = std::fs::OpenOptions::new()
            .create(true)
            // 追加语义：显式关掉 truncate，避免「打开日志即清空」这类
            // 隐式行为漂移（旧版本靠平台默认值，不同文件系统不一致）。
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        file.seek(std::io::SeekFrom::End(0))?;
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut this = Self { path, file, len };
        if this.len > MAX_LOG_BYTES {
            let _ = this.trim_to_tail();
        }
        Ok(this)
    }

    /// 把文件原地截成最后 [`KEEP_LOG_BYTES`] 字节（尽量从行首开始）。
    ///
    /// 先读后写：日志文件最多 1 MiB，一次性读入内存没有压力。
    fn trim_to_tail(&mut self) -> std::io::Result<()> {
        let data = std::fs::read(&self.path)?;
        let mut start = data.len().saturating_sub(KEEP_LOG_BYTES);
        // 不要从半行开始：往后找到第一个换行；找不到就保留原起点。
        if start > 0
            && let Some(offset) = data[start..].iter().position(|byte| *byte == b'\n')
        {
            start += offset + 1;
        }
        let tail = &data[start..];

        // 复用同一个句柄原地截断，避免 Windows 上"旧句柄未关、再以
        // truncate 打开同名文件"的共享冲突。
        self.file.flush()?;
        self.file.set_len(0)?;
        self.file.seek(std::io::SeekFrom::Start(0))?;
        self.file.write_all(tail)?;
        self.file.flush()?;
        self.len = tail.len() as u64;
        Ok(())
    }
}

impl std::io::Write for CappedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.len.saturating_add(buf.len() as u64) > MAX_LOG_BYTES {
            // 裁剪失败**不能**让 `len` 继续停在超限状态。
            //
            // 旧写法是 `let _ = this.trim_to_tail();` 然后照常累加：裁剪一旦
            // 失败（磁盘满、文件被别的进程占着），`len` 就永远大于上限，于是
            // **每一次 write 都重试一次全文件 read + write_all**——日志越多
            // 越慢，最坏退化成每条日志读一兆字节。
            //
            // 这里改成：失败就把 `len` 重新对齐到文件的真实长度，下一次只在
            // 真的又长过上限时才重试。
            if self.trim_to_tail().is_err() {
                self.len = self.file.metadata().map(|m| m.len()).unwrap_or(self.len);
            }
        }
        let written = self.file.write(buf)?;
        self.len = self.len.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// GUI 的日志文件路径（`<config>/deepterm/deepterm.log`）。
pub fn app_log_path() -> Option<std::path::PathBuf> {
    dirs::config_dir().map(|d| d.join("deepterm").join("deepterm.log"))
}

/// 守护进程的日志文件路径（`<config>/deepterm/deepcore.log`）。
///
/// 与 GUI **分开**：两者都是长跑进程，混在一个文件里会让时间线互相穿插，
/// 而且 GUI 的裁尾会把守护进程的历史挤掉。
pub fn core_log_path() -> Option<std::path::PathBuf> {
    dirs::config_dir().map(|d| d.join("deepterm").join("deepcore.log"))
}

/// holder 的日志文件路径（`<config>/deepterm/holder.log`）。
///
/// 三个进程各写各的：混在一起时时间线互相穿插，而排查"终端为什么死了"
/// 恰恰要对照 core 与 holder 两边各自的完整记录。
pub fn holder_log_path() -> Option<std::path::PathBuf> {
    dirs::config_dir().map(|d| d.join("deepterm").join("holder.log"))
}

/// 装上 `env_logger` 的基础过滤规则（两个进程共用）。
///
/// 只设级别与噪音模块，不碰输出目标——由调用方决定写文件还是 stderr。
pub fn base_log_builder(default_level: log::LevelFilter) -> env_logger::Builder {
    let mut builder = env_logger::Builder::from_default_env();
    builder
        .filter_level(default_level)
        .filter_module("russh", log::LevelFilter::Warn)
        // 终端应用大量使用 shell integration/OSC，vte 对每条未处理的 OSC
        // 都打一条 DEBUG；这是噪音，不是异常。
        .filter_module("vte::ansi", log::LevelFilter::Warn)
        // macOS 的 .AppleSystemUIFont 存在重复注册的字体条目，gpui 的文本系统
        // 每次启动都会为此打 WARN（上游已知噪音，gpui 为固定 rev 的 git 依赖），
        // 静音到 Error 级别。
        .filter_module("gpui_macos", log::LevelFilter::Error)
        // gpui 每帧都在打 a11y 树更新（实测一次会话 6.9 万行），会把日志文件
        // 撑爆并冲掉真正有用的线索。
        .filter_module("gpui::window", log::LevelFilter::Warn);
    builder
}

/// 安装 panic hook：把 panic 的线程、位置、消息和强制捕获的栈写进日志文件。
///
/// 为什么必须有：GUI 进程从 Finder 启动时 stderr 指向 `/dev/null`，Rust
/// 默认 hook 打印的 panic 消息直接丢失；而 `extern "C"` 回调里的 panic 在
/// `.ips` 崩溃报告里只剩 `panic_cannot_unwind`，没有消息也没有调用方。
/// 之前几次崩溃因此完全无法定位。hook 返回后运行时照常 abort，不改变行为。
///
/// 两个二进制都该装：`deepcore` 是常驻进程，它崩了更难被注意到——没有
/// 窗口、没有 stderr，只剩日志里这一条。
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("unnamed");
        let thread_id = thread.id();
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic payload>");
        // `force_capture` 不受 RUST_BACKTRACE 影响：release 版默认不打印栈，
        // 这里必须无条件抓取。
        let backtrace = std::backtrace::Backtrace::force_capture();
        log::error!(
            "=== PANIC === thread={thread_name} ({thread_id:?}) at {location}: {message}\n{backtrace}"
        );
        log::logger().flush();
    }));
}

/// 默认日志级别：debug 构建给 Debug，release 给 Info。
///
/// 之前 release 也硬编码 Debug，单次会话能写出几十 MB，真正的问题反而被
/// DEBUG 淹没。需要排查时用 `RUST_LOG` 覆盖。
pub fn default_level() -> log::LevelFilter {
    if cfg!(debug_assertions) {
        log::LevelFilter::Debug
    } else {
        log::LevelFilter::Info
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "deepterm-log-test-{}-{tag}.log",
            std::process::id()
        ))
    }

    #[test]
    fn log_caps_itself_and_keeps_only_tail() {
        let path = temp_path("cap");
        let _ = std::fs::remove_file(&path);
        {
            let mut log = CappedLog::open(path.clone()).expect("open log");
            // 写入超过一个上限，且每行带标记，方便确认留下的是末尾。
            let line = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";
            let lines = (MAX_LOG_BYTES as usize / line.len()) + 128;
            for _ in 0..lines {
                log.write_all(line).expect("write log");
            }
            log.flush().expect("flush");
        }
        let len = std::fs::metadata(&path).expect("metadata").len();
        assert!(len <= MAX_LOG_BYTES, "日志必须被裁到上限内，实际 {len}");
        assert!(
            len >= KEEP_LOG_BYTES as u64 / 2,
            "裁尾后仍应保留一段崩溃上下文，实际 {len}"
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn open_removes_legacy_deepterm_log_1() {
        let path = temp_path("legacy");
        let backup = path.with_extension("log.1");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&backup);
        std::fs::write(&backup, b"old").expect("write legacy");
        let log = CappedLog::open(path.clone()).expect("open log");
        drop(log);
        assert!(!backup.exists(), "旧的 deepterm.log.1 应被清理");
        let _ = std::fs::remove_file(path);
    }

    /// **裁剪失败不能让每次 write 都重试一次全文件操作。**
    ///
    /// 回归价值：旧写法在 `trim_to_tail()` 失败时只 `let _ =` 掉错误，
    /// `len` 于是永远停在超限状态——**每一条日志都会重试一次
    /// read(1 MiB) + write_all**。日志越写越慢，最坏是每条日志读一兆字节。
    ///
    /// 这里用一个不可写的目录模拟"裁剪必定失败"：把路径指向一个目录，
    /// `std::fs::read` 会报错。断言失败被吞掉后 `len` 仍被对齐到真实长度。
    #[test]
    fn a_failed_trim_does_not_retry_on_every_write() {
        let dir = std::env::temp_dir().join(format!("deepterm-logdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let real = dir.join("x.log");
        let mut log = CappedLog::open(real).expect("open");
        // 把 `path` 指向**目录**：`trim_to_tail` 第一步就是 `fs::read(&self.path)`，
        // 读目录必然失败，于是稳定地走"裁剪失败"这条分支。
        log.path = dir.clone();
        log.len = MAX_LOG_BYTES + 1;
        log.write_all(b"one\n").expect("write after overflow");
        // 关键：`len` 必须**回落到上限以内**。旧写法只吞掉错误、继续累加，
        // `len` 于是永远大于上限 —— 之后每一条日志都会重试一次全文件读。
        assert!(
            log.len <= MAX_LOG_BYTES,
            "裁剪失败后 len 必须对齐到真实文件长度（应 ≤ 上限），\
             否则每条日志都重试全文件读（实际 {}，上限 {}）",
            log.len,
            MAX_LOG_BYTES
        );
        drop(log);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 两个进程的日志必须分文件。
    ///
    /// 混在一起时，GUI 的裁尾会把守护进程的历史挤掉——而这恰恰是排查
    /// "终端为什么没恢复"时最需要的那段。
    #[test]
    fn the_two_processes_log_to_different_files() {
        let (Some(app), Some(core)) = (app_log_path(), core_log_path()) else {
            return; // 无 HOME 的环境跳过
        };
        assert_ne!(app, core);
        assert!(app.to_string_lossy().contains("deepterm.log"));
        assert!(core.to_string_lossy().contains("deepcore.log"));
    }
}
