//! Windows 命名管道传输层的**跨进程**往返验证（不走 GUI，不拉 holder）。
//!
//! 这是本次"双击图标要等 15 秒"事故的回归测试。当时的故障链是：
//!
//! 1. `accept()` 把 `ConnectNamedPipe` 的 `ERROR_PIPE_CONNECTED` 当成失败
//!    （`io::Error::from` 把 Win32 码包成 HRESULT，`raw_os_error()` 比不中），
//!    成功连接被 `DisconnectNamedPipe` + `CloseHandle` 丢掉；
//! 2. 管道实例只在 `accept()` 里创建，客户端撞进"没有实例"的窗口就报
//!    "找不到文件"，`Stream::connect` 又不重试这个错误；
//! 3. `Listener` 预建了额外的监听实例，客户端被挂到它上面，而
//!    `ConnectNamedPipe` 在另一个实例上死等。
//!
//! 三条都会让首帧写进管道后再也没人读。这里用两个真实进程锁住它们。
//!
#![cfg(windows)]

use std::io::{Read, Write};

/// 服务端子进程：`windows_pipe_e2e server <pipe-name>`。
///
/// 用独立进程而不是线程：同一进程里两个句柄互连时，很多实例配对的错误
/// 会自愈（句柄表相同、内核路径更短），测不出真实问题。
#[test]
fn server_mode() {
    let Ok(name) = std::env::var("DEEPTERM_PIPE_E2E_SERVER") else {
        return; // 不是辅助进程
    };
    let listener = daemon::transport::bind(std::path::Path::new(&name)).expect("bind");
    let mut stream = listener.accept().expect("accept");
    let mut request = [0u8; 4];
    stream.read_exact(&mut request).expect("read request");
    assert_eq!(&request, b"ping");
    stream.write_all(b"pong").expect("write reply");
    stream.flush().expect("flush reply");
}

/// 客户端：真实的两进程往返。
#[test]
fn a_real_cross_process_round_trip() {
    let name = format!(
        r"\\.\pipe\deepterm-e2e-{}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let exe = std::env::current_exe().expect("test binary path");

    let server = std::process::Command::new(&exe)
        .env("DEEPTERM_PIPE_E2E_SERVER", &name)
        .args(["--exact", "server_mode", "--nocapture"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn server");

    // 给服务端子进程时间完成 `bind`。生产代码里客户端本来就要重试，
    // 这里不等的话会测到"实例还没建好"而不是真正的配对逻辑。
    std::thread::sleep(std::time::Duration::from_millis(800));

    let mut client =
        daemon::transport::connect(std::path::Path::new(&name)).expect("client connect");
    client.write_all(b"ping").expect("write");
    client.flush().expect("flush");
    let mut reply = [0u8; 4];
    client.read_exact(&mut reply).expect("read reply");
    assert_eq!(&reply, b"pong");

    let output = server.wait_with_output().expect("wait server");
    assert!(
        output.status.success(),
        "server failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
