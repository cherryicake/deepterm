//! 进程内通用的原子写文件工具：先写同目录临时文件，再 rename 覆盖目标。
//!
//! 统一 `workspace::persistence`、`theme` 等所有落盘点的写入标准，
//! 避免各处自写一套导致行为漂移（此前主题偏好是直写 `fs::write`，
//! 崩溃时可能留下截断 JSON）。

use std::io;
use std::path::Path;

/// 原子写入：临时文件名含 pid + 纳秒时间戳，同进程快速连续写、
/// 以及多窗口（不同 pid）并发写都不会碰撞同一个 tmp 路径。
pub fn atomic_write(path: &Path, content: &[u8]) -> io::Result<()> {
    atomic_write_private(path, content, false)
}

/// 带权限控制的原子写入。`private` 为 true 时在 Unix 上以 0600 创建，
/// 用于可能含凭据或机器配置的文件。
pub fn atomic_write_private(path: &Path, content: &[u8], private: bool) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), nanos));
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        if private {
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(content)?;
        file.flush()?;
        if private {
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = private;
        std::fs::write(&tmp, content)?;
    }
    std::fs::rename(&tmp, path)
}
