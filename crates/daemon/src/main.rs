//! 终端守护进程 `deepcore`。
//!
//! # 它解决什么问题
//!
//! deepterm 关掉窗口后，终端里的程序要继续跑。做法是把 PTY 从 GUI 进程里
//! 搬出来：`deepcore` 常驻并持有所有 PTY，GUI 只是挂接上去看和打字。
//! 窗口关掉 → GUI 的连接断掉 → PTY 还在 `deepcore` 手里 → 程序不知道
//! 有人走了，继续跑。
//!
//! 设计细节见 `docs/DESIGN_TERMINAL_PERSISTENCE.md`。
//!
//! # 为什么是独立二进制而不是 `deepterm __daemon`
//!
//! 1. **生命周期独立**。GUI 崩溃、被系统杀掉、升级重装，都不该牵动守护进程。
//!    同一个二进制时，进程管理器把它俩当一回事（比如 `pkill deepterm`
//!    会连守护进程一起杀掉，而这恰恰是它要活过的那件事）。
//! 2. **不链接图形栈**。作为 `deepterm` 的子命令时，守护进程和 GUI 共用
//!    同一份二进制，里面带着 GPUI、wgpu、字体栈。它永远用不到这些，
//!    却要为此付出启动时间与内存。
//! 3. **权限与打包边界清楚**。`deepcore` 单独一个文件，便于单独设
//!    capability（Windows）或放进 systemd user unit（Linux）。
//!
//! 代价是版本一致性要靠约定保证：GUI 连上时用 `ping` 拿版本号，对不上
//! 就重新拉起（见 `daemon::client`）。

use support::logging::{self, CappedLog};

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // 版本查询走最短路径：远端部署探针会在别的机器上跑 `--version`，
    // 那里可能没有可写的 HOME、没有图形环境，任何多余的初始化都可能
    // 让它失败——而探针失败会被判成"这个二进制不兼容"，把用户引到
    // 错误的方向上。
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("deepcore {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    // **core / holder / stdio 桥都可能创建 PTY**，所以三个身份都要清理
    // 启动环境里的配色压制变量——否则被 core 拉起的那部分终端仍是单色，
    // 而 GUI 那条路已经正常，排查时更难看出规律。
    //
    // 放在版本查询之后、任何线程与 PTY 之前：`remove_var` 要求此刻没有其它
    // 线程在并发读写环境表。
    support::color_env::strip_inherited_color_opt_outs();

    // macOS: a launchd launcher forks here and receives the pre-launch
    // environment/limits before any threads exist. Holders also disclaim their
    // privacy responsibility here, before creating PTYs.
    let launchd_core = daemon::platform::daemon_startup();

    // 守护进程的日志单独一份：和 GUI 混写会互相裁尾，
    // 而排查"终端为什么没恢复"正需要两边的时间线各自完整。
    let mut builder = logging::base_log_builder(logging::default_level());
    // holder 单独一个日志文件：它和 core 是两个进程，混写会让时间线
    // 互相穿插，而排查"终端为什么死了"最需要两者各自完整。
    let is_holder_arg = daemon::holder::is_holder_invocation(&args);
    let mut log_path = None;
    let configured = if is_holder_arg {
        logging::holder_log_path()
    } else {
        logging::core_log_path()
    };
    if let Some(path) = configured {
        match CappedLog::open(path.clone()) {
            Ok(file) => {
                builder.target(env_logger::Target::Pipe(Box::new(file)));
                log_path = Some(path);
            }
            Err(e) => {
                eprintln!("deepcore: cannot open log file {}: {e}", path.display());
            }
        }
    }
    builder.init();
    // 守护进程更要装：它崩了没有窗口、没有 stderr，只剩日志这一条线索。
    logging::install_panic_hook();

    log::info!("=== deepcore 启动 ===");
    if let Some(path) = log_path {
        log::info!("日志文件: {}", path.display());
    }

    // 以 holder 身份运行？它不是"另一个程序"，只是同一份代码的另一种
    // 职责：持 PTY 而不是做协调。见 `daemon::holder` 的模块文档。
    let is_holder = !launchd_core && daemon::holder::is_holder_invocation(&args);
    let is_connect = !launchd_core && daemon::connect::is_connect_invocation(&args);

    let result = if is_holder {
        log::info!("=== deepcore 以 holder 身份启动 ===");
        daemon::holder::run()
    } else if is_connect {
        log::info!("=== deepcore 以 stdio 桥接身份启动 ===");
        daemon::connect::run()
    } else {
        log::info!("=== deepcore 以 core 身份启动 ===");
        // A direct start is moved into launchd before it serves. On success this
        // process exits and the launchd child becomes the core; a failure keeps
        // the direct process with the inherited coalition.
        daemon::platform::prepare_core();
        daemon::listen::run()
    };

    match result {
        Ok(()) => log::info!("=== deepcore 正常退出 ==="),
        Err(e) => {
            log::error!("守护进程启动失败: {e}");
            eprintln!("deepcore: {e}");
            std::process::exit(1);
        }
    }
}
