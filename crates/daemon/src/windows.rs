//! Windows 上替代 Unix socket 的传输：命名管道。
//!
//! # 为什么不是"本地 TCP 端口"
//!
//! 命名管道在 Windows 上有两件事是 TCP 给不了的：
//!
//! 1. **对象级 ACL**。管道可以按用户 SID 设访问控制，别的用户连不上；
//!    `127.0.0.1:port` 对同机所有用户开放，等于把终端交给全机。
//! 2.（这里没用到但相关）管道句柄可以被子进程继承，将来要做句柄传递时
//!    不用换协议。
//!
//! # 形态
//!
//! 同一份二进制在两端都用 `ReadFile`/`WriteFile` 读写，所以 `Stream`
//! 直接实现 `Read + Write`，与 `UnixStream` 的接口对齐——`protocol.rs`
//! 的收帧/发帧代码完全不用改。这是刻意的：分帧逻辑跨平台一致才不会有
//! "Linux 上好好的、Windows 上粘包"这类只在一边出现的 bug。
//!
//! # ⚠️ 未在 Windows 上编译或运行过
//!
//! 开发环境是 Linux，既没有 `x86_64-pc-windows-msvc` 目标、也没有可用的
//! Windows 机器，所以这个文件**一次都没有被 rustc 编译过**。
//!
//! 已经做的核对：按 `windows` 0.52 的源码逐个对齐了 API 签名
//! （`CreateNamedPipeW` 的首参是 `FILE_FLAGS_AND_ATTRIBUTES` 包装类型、
//! `ReadFile`/`WriteFile` 收 `Option<&mut [u8]>` 而不是裸指针、
//! `ConnectNamedPipe`/`ReadFile` 需要 `Win32_System_IO` feature 等），
//! Cargo.toml 里的 feature 清单也据此补全了。
//!
//! 首次在 Windows 上构建时预计还要修的（按可能性排序）：
//!
//! 1. `PIPE_ACCESS_DUPLEX` 的类型转换——0.52 里它是 `FILE_FLAGS_AND_ATTRIBUTES`；
//! 2. `DuplicateHandle` 的参数顺序与 `DUPLICATE_SAME_ACCESS` 的传入形态；
//! 3. `error.raw_os_error()` 与 `WIN32_ERROR` 的比较写法。
//!
//! 这些都是编译期问题，不会静默产生错误行为——跑一次 `cargo check
//! --target x86_64-pc-windows-msvc` 就能全部暴露。

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
};
use windows::Win32::System::Threading::CreateEventW;
use windows::core::PCWSTR;

/// 管道名前缀。完整名字是 `\\.\pipe\deepterm-<用户>-<会话>`。
pub const PIPE_PREFIX: &str = r"\\.\pipe\deepterm";

/// 取一个 `windows` 错误里的**裸 Win32 错误码**。
///
/// # 为什么不能直接用 `io::Error::raw_os_error()`
///
/// `io::Error::from(windows::core::Error)` 的实现是
/// `from_raw_os_error(error.code().0)`，而 `Error::code()` 是 **HRESULT**：
/// `from_win32` 会把 Win32 码包成 `0x8007xxxx`。于是
///
/// ```ignore
/// io::Error::from(e).raw_os_error() == Some(ERROR_PIPE_CONNECTED.0 as i32)
/// ```
///
/// 永远不成立（`0x80070217 != 535`）。这里把低 16 位取出来还原成裸码。
///
/// 只对 Win32 API 失败有意义；COM 的 HRESULT 不会走这些分支。
fn win32_code(error: &windows::core::Error) -> u32 {
    (error.code().0 as u32) & 0xFFFF
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 一条命名管道连接。
pub struct Stream {
    handle: HANDLE,
}

// 不需要 `unsafe impl Send`：`HANDLE` 在 windows crate 里是
// `#[repr(transparent)] Copy` 的 `isize` 包装，本身 `Send + Sync`，
// 因此 `Stream` 自动 `Send`。之前手写的断言让编译器不再替我们检查，
// 将来给 `Stream` 加非 `Send` 字段时不会有任何提示。
//
// 保留下面的编译期断言，把「管道句柄可以跨线程使用」这个前提钉在代码里：
// Win32 文档允许跨线程使用句柄，只要不同时对同一句柄做重叠 IO——本类型
// 都是同步读写，且由 `&mut self` 保证独占。
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Stream>();
};

impl Stream {
    fn from_handle(handle: HANDLE) -> Self {
        Self { handle }
    }

    /// 复制一份句柄，供读写两个线程各持一份。
    ///
    /// 与 `UnixStream::try_clone` 对应。用 `DuplicateHandle` 而不是共享
    /// 同一个句柄：两个线程各持己有句柄，`&mut self` 的独占语义才成立。
    pub fn try_clone_handle(&self) -> io::Result<Self> {
        // `DuplicateHandle` 挂在 `Foundation` 下而不是 `Threading`：
        // 它同时服务句柄/进程/线程，windows crate 把它放在公共类型那一层。
        use windows::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
        use windows::Win32::System::Threading::GetCurrentProcess;

        let mut out = HANDLE::default();
        // SAFETY:源句柄有效；目标进程是当前进程；`out` 是有效出参。
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.handle,
                GetCurrentProcess(),
                &mut out,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        }
        .map_err(io::Error::from)?;
        Ok(Self::from_handle(out))
    }

    /// 连到已有的管道。
    pub fn connect(path: &str) -> io::Result<Self> {
        let name = wide(path);
        // 命名管道的实例由服务端**逐个创建**（见 `Listener::accept`），
        // 因此在两次 `accept` 之间会短暂出现"没有实例"的窗口，此时
        // `CreateFileW` 报 `ERROR_FILE_NOT_FOUND(2)` 而不是
        // `ERROR_PIPE_BUSY(231)`。
        //
        // 两种错误都必须重试，否则冷启动时客户端会因为恰好撞进这个窗口
        // 而误判"守护进程不存在"。这里只覆盖**极短**的实例轮换窗口：
        // `bind` 会立刻建一个实例，`accept` 在交接后马上补下一个，空窗
        // 通常只有几十微秒。总预算 600ms 足够，又不至于让"确实没有守护
        // 进程"的场景卡住（`connect_existing` 的调用方要求快速失败）。
        for _ in 0..12 {
            // SAFETY:`name` 以 NUL 结尾且存活到调用结束。
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(name.as_ptr()),
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            };
            match handle {
                Ok(handle) if handle != INVALID_HANDLE_VALUE => {
                    return Ok(Self::from_handle(handle));
                }
                _ => {
                    let err = io::Error::last_os_error();
                    let code = err.raw_os_error();
                    let retryable = code == Some(ERROR_PIPE_BUSY.0 as i32)
                        || code == Some(ERROR_FILE_NOT_FOUND.0 as i32);
                    if !retryable {
                        return Err(err);
                    }
                    // 管道忙时等对面 `ConnectNamedPipe`；实例还没建好时
                    // 直接短睡。`WaitNamedPipeW` 对"不存在"的名字会立刻
                    // 返回，所以两种都靠下面的 sleep 兜底。
                    if code == Some(ERROR_PIPE_BUSY.0 as i32) {
                        // SAFETY: `name` 是本函数内的 NUL 结尾宽字符串
                        // （`wide` 生成），生命周期覆盖调用；该 API 不保留
                        // 该指针。
                        let _ = unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), 50) };
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "命名管道一直忙，连不上",
        ))
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let handle = self.handle;
        Stream::overlapped_io(handle, |overlapped| {
            let mut read = 0u32;
            // SAFETY:`buf` 是本次调用独占的可变切片；`read` 是有效出参；
            // 句柄由 `self` 持有且未关闭；`overlapped` 在本次调用期间存活。
            let result = unsafe { ReadFile(handle, Some(buf), Some(&mut read), Some(overlapped)) };
            (result, read)
        })
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let handle = self.handle;
        Stream::overlapped_io(handle, |overlapped| {
            let mut written = 0u32;
            // SAFETY:`buf` 在调用期间有效；`written` 是有效出参；句柄未关闭；
            // `overlapped` 在本次调用期间存活。
            let result =
                unsafe { WriteFile(handle, Some(buf), Some(&mut written), Some(overlapped)) };
            (result, written)
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        // 管道是字节流，没有用户态缓冲要冲。
        Ok(())
    }
}

impl Stream {
    /// 用 OVERLAPPED 执行一次 I/O 并同步等待它完成。
    ///
    /// # 为什么必须用 OVERLAPPED
    ///
    /// Windows 的命名管道在**同步**模式下，同一个文件对象上的 I/O 是
    /// **串行**的：一条线程阻塞在 `ReadFile` 时，另一条线程对同一个
    /// 文件对象的 `WriteFile` 会一直排队。
    ///
    /// `DuplicateHandle` 复制的是**同一个文件对象**，所以"克隆一个句柄给
    /// 写线程"并不能绕开它。`deepcore connect` 正好是"读线程 + 写线程"
    /// 的结构：主线程阻塞读 core 的回复，stdin 线程要写首帧——两者互相
    /// 等待，首帧永远发不出去。实测表现为握手永久挂起、GUI 等满 15 秒。
    ///
    /// 改用 `FILE_FLAG_OVERLAPPED` 后，每次 I/O 携带自己的 `OVERLAPPED`
    /// 上下文和事件，内核不再按文件对象串行化，两个方向可以真正并发。
    fn overlapped_io(
        handle: HANDLE,
        operation: impl FnOnce(*mut OVERLAPPED) -> (windows::core::Result<()>, u32),
    ) -> io::Result<usize> {
        // 手动重置事件：本次 I/O 完成时内核置位，我们等它并手动清零。
        // SAFETY:参数都是常量/空指针，返回值是新建的事件句柄。
        let event =
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(io::Error::from)?;

        // SAFETY: `OVERLAPPED` 是全零即合法的初始状态（偏移与内部字段）。
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event;

        let (result, bytes) = operation(&mut overlapped);

        let outcome = match result {
            Ok(()) => Ok(bytes as usize),
            Err(e) => {
                // `ERROR_IO_PENDING` 不是失败：操作已经开始，等事件即可。
                if win32_code(&e) == ERROR_IO_PENDING.0 {
                    let mut transferred = 0u32;
                    // SAFETY:句柄有效；`overlapped` 与事件由本函数持有且
                    // 存活到调用结束；`transferred` 是有效出参。
                    let waited =
                        unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, true) };
                    match waited {
                        Ok(()) => Ok(transferred as usize),
                        Err(e) => Err(io::Error::from(e)),
                    }
                } else {
                    Err(io::Error::from(e))
                }
            }
        };

        // SAFETY:事件由本函数创建，尚未交给任何其他人。
        let _ = unsafe { CloseHandle(event) };
        outcome
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.handle != INVALID_HANDLE_VALUE {
            // SAFETY:句柄来自 `CreateFileW` / `CreateNamedPipeW`，未重复关闭。
            let _ = unsafe { CloseHandle(self.handle) };
        }
    }
}

/// 服务端的管道监听器。
///
/// # 为什么 `bind` 就要创建第一个实例
///
/// 命名管道的实例是**按需创建**的：`CreateFileW` 只有在某个实例已经
/// `CreateNamedPipeW` 之后才能连上，否则报 `ERROR_FILE_NOT_FOUND(2)`。
///
/// 旧实现把创建推迟到 `accept()` 里，于是客户端必须恰好赶在
/// `CreateNamedPipeW` 之后、`ConnectNamedPipe` 之前连上——窗口只有几微秒。
/// 现实中客户端几乎总是错过它，然后：
///
/// 1. `Stream::connect` 收到 "找不到文件"，重试 50 × 100ms ≈ 5 秒；
/// 2. 上一层的 `connect_to_core` 在 `STARTUP_TIMEOUT` 内反复重试；
/// 3. 全部失败后 GUI 退回进程内终端。
///
/// 用户看到的就是"双击图标要等 15 秒才出窗口"。
///
/// 现在 `bind` 创建第一个实例并挂在这里，`accept` 阻塞等它被连上，
/// 取走后立刻补建下一个——保证任何时刻都至少有一个可用实例。
pub struct Listener {
    path: String,
    /// 已创建、等待客户端连接的**唯一**实例。
    ///
    /// 必须严格保持"同时只有一个监听实例"：Windows 会把客户端挂到任意一个
    /// 监听中的实例上，而 `ConnectNamedPipe` 只能接住**它指定的那个**。
    /// 多留一个空闲实例，客户端就可能连到它上面，而这个实例永远不会被
    /// `ConnectNamedPipe` 接住——数据写进去后再也没人读。
    pending: std::sync::Mutex<Option<HANDLE>>,
}

impl Listener {
    /// 绑定一个管道名，并立即创建第一个实例。
    ///
    /// 必须在这里就建：`CreateNamedPipeW` 之前管道名根本不存在，
    /// `CreateFileW` 会报"系统找不到指定的文件"。core 启动后还要先接管
    /// 旧 holder（数秒），如果等到那时才建实例，客户端在这段时间里全都
    /// 连不上，只能干等到超时。
    pub fn bind(path: &str) -> io::Result<Self> {
        let first = create_instance(path)?;
        Ok(Self {
            path: path.to_string(),
            pending: std::sync::Mutex::new(Some(first)),
        })
    }

    /// 等一个客户端连上来。
    ///
    /// 顺序是**先连接、后补建**：
    ///
    /// 1. 取出唯一那个空闲实例；
    /// 2. `ConnectNamedPipe` 等它被连上；
    /// 3. 连上之后才创建下一个。
    ///
    /// 反过来（先补建再等）会让两个实例同时处于监听状态，客户端连到新的
    /// 那个，而本函数在老的那个上死等——两端各连各的实例，首帧写进管道
    /// 后再也没人读，表现为握手永久挂起。
    pub fn accept(&self) -> io::Result<Stream> {
        let handle = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match pending.take() {
                Some(handle) => handle,
                None => create_instance(&self.path)?,
            }
        };

        // 管道带 `FILE_FLAG_OVERLAPPED`，必须在调用 `ConnectNamedPipe` 之前
        // 构造并传入带有 manual-reset 事件的 `OVERLAPPED`，否则内核未绑定该
        // 结构体，后续 `GetOverlappedResult` 会触发未定义行为或永久挂起。
        // SAFETY: 参数均为常量/空指针，返回新建的事件句柄。
        let event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(event) => event,
            Err(e) => {
                // SAFETY: 句柄有效，尚未交给 `Stream`。
                let _ = unsafe { CloseHandle(handle) };
                return Err(io::Error::from(e));
            }
        };
        // SAFETY: `OVERLAPPED` 全零初始化合法。
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event;

        // SAFETY: 句柄刚由 `CreateNamedPipeW` 创建，有效且未关闭；`overlapped`
        // 与 `event` 存活到下方的 `GetOverlappedResult` 返回。
        let connected = unsafe { ConnectNamedPipe(handle, Some(&mut overlapped)) };
        let wait_result = match connected {
            Ok(()) => Ok(()),
            Err(e) => {
                let code = win32_code(&e);
                if code == ERROR_IO_PENDING.0 {
                    let mut transferred = 0u32;
                    // SAFETY: `overlapped` 已通过 `ConnectNamedPipe` 注册给内核，
                    // 且与 `event` 一起存活至本次同步等待返回。
                    unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, true) }
                        .map_err(io::Error::from)
                } else if code == ERROR_PIPE_CONNECTED.0 {
                    // `ERROR_PIPE_CONNECTED` 表示客户端在 `ConnectNamedPipe`
                    // 之前就已经连上来了——这是**成功**，不是失败。
                    // 必须比较裸 Win32 码：`io::Error::from(e)` 携带的是 HRESULT
                    // (`0x80070217`) 而非 `535`。
                    Ok(())
                } else {
                    Err(io::Error::from(e))
                }
            }
        };
        // SAFETY: 事件由本函数创建，且异步操作已完成或未挂起。
        let _ = unsafe { CloseHandle(event) };

        if let Err(err) = wait_result {
            // SAFETY: 句柄有效，尚未交给 `Stream`。
            let _ = unsafe { DisconnectNamedPipe(handle) };
            let _ = unsafe { CloseHandle(handle) };
            return Err(err);
        }

        // 交接完成后立刻补上下一个，尽量缩短"没有实例"的窗口。
        let next = create_instance(&self.path);
        if let Ok(next) = next {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(old) = pending.replace(next) {
                // SAFETY:这是我们自己创建、尚未交给任何 `Stream` 的实例。
                let _ = unsafe { CloseHandle(old) };
            }
        }

        Ok(Stream::from_handle(handle))
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let handle = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle
            && handle != INVALID_HANDLE_VALUE
        {
            // SAFETY: 该句柄由 `create_instance` 创建、从未交给 `Stream`。
            let _ = unsafe { CloseHandle(handle) };
        }
    }
}

/// 仅允许管道属主（当前用户）与 LocalSystem 访问的受保护 DACL。
///
/// `D:P` 阻断默认继承，`(A;;GA;;;OW)` 将完全控制权授予对象属主，
/// `(A;;GA;;;SY)` 保留 SYSTEM 访问权限；同机其他普通用户无法打开该管道。
const OWNER_ONLY_SDDL: &str = "D:P(A;;GA;;;OW)(A;;GA;;;SY)";

/// 创建一个待连接的管道实例。
///
/// **必须带 `FILE_FLAG_OVERLAPPED`**：同步模式下同一文件对象上的读与写会
/// 被内核串行化，导致"一个线程阻塞读时另一个线程写不出去"（详见
/// [`Stream::overlapped_io`]）。这个标志只能在创建端和服务端**两边都设**
/// 时才生效——只要有一边是同步模式，序列化就仍然存在。
fn create_instance(path: &str) -> io::Result<HANDLE> {
    let name = wide(path);
    let sddl = wide(OWNER_ONLY_SDDL);
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` 以 NUL 结尾且存活至调用结束；成功时由系统分配 `sd`，
    // 下面在 `CreateNamedPipeW` 返回后立刻用 `LocalFree` 释放。
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(io::Error::from)?;

    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };

    // SAFETY: `name` 以 NUL 结尾，`sa` 与其指向的 `sd` 存活至调用结束。
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(
                PIPE_ACCESS_DUPLEX.0 | FILE_FLAG_OVERLAPPED.0,
            ),
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            Some(&sa),
        )
    };
    // SAFETY: `sd.0` 由 `ConvertStringSecurityDescriptorToSecurityDescriptorW`
    // 分配，且 `CreateNamedPipeW` 已返回，不再引用该描述符。
    let _ = unsafe { LocalFree(HLOCAL(sd.0)) };

    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 管道名必须落在 `\\.\pipe\` 下，否则 `CreateNamedPipeW` 直接失败。
    #[test]
    fn the_pipe_prefix_is_a_valid_namespace() {
        assert!(PIPE_PREFIX.starts_with(r"\\.\pipe\"));
    }

    /// 宽字符串必须以 NUL 结尾，否则 API 会读到越界。
    #[test]
    fn wide_strings_are_nul_terminated() {
        let w = wide("abc");
        assert_eq!(w.last(), Some(&0));
        assert_eq!(&w[..3], &[b'a' as u16, b'b' as u16, b'c' as u16]);
    }

    /// 端到端：一条命名管道上的完整往返。
    ///
    /// 这条测试是**传输层的唯一真相**。Windows 的命名管道有两处极易错的
    /// 细节，而且都不会在 Linux 上暴露：
    ///
    /// 1. `ConnectNamedPipe` 在客户端先连上时返回 `ERROR_PIPE_CONNECTED`，
    ///    那是成功；比较时必须用裸 Win32 码（HRESULT 包装会失配）。
    /// 2. `DuplicateHandle` 出的句柄与源句柄指向**同一个管道实例**，
    ///    读写必须真的互通。
    #[test]
    fn a_pipe_round_trips_bytes() {
        let name = format!(
            r"\\.\pipe\deepterm-test-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let listener = Listener::bind(&name).expect("bind");

        let server = std::thread::spawn(move || {
            let mut stream = listener.accept().expect("accept");
            let mut buf = [0u8; 4];
            use std::io::Read as _;
            stream.read_exact(&mut buf).expect("server read");
            assert_eq!(&buf, b"ping");
            use std::io::Write as _;
            stream.write_all(b"pong").expect("server write");
            stream.flush().expect("server flush");
        });

        // 客户端可能比 accept 先到，`connect` 内部已经有重试。
        let mut client = Stream::connect(&name).expect("connect");
        use std::io::{Read as _, Write as _};
        client.write_all(b"ping").expect("client write");
        client.flush().expect("client flush");
        let mut reply = [0u8; 4];
        client.read_exact(&mut reply).expect("client read");
        assert_eq!(&reply, b"pong");

        server.join().expect("server thread");
    }

    /// 复制出的句柄必须与源句柄共享同一条管道。
    #[test]
    fn a_duplicated_handle_shares_the_pipe() {
        let name = format!(
            r"\\.\pipe\deepterm-clone-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let listener = Listener::bind(&name).expect("bind");

        let server = std::thread::spawn(move || {
            let mut stream = listener.accept().expect("accept");
            use std::io::{Read as _, Write as _};
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).expect("server read");
            stream.write_all(&buf).expect("server echo");
            stream.flush().expect("server flush");
        });

        let mut read_half = Stream::connect(&name).expect("connect");
        let mut write_half = read_half.try_clone_handle().expect("duplicate");
        use std::io::{Read as _, Write as _};
        // **写端用复制出来的句柄**，读端用原句柄：这与 `connect.rs` 的
        // 用法一致（stdin 线程写克隆、主线程读原件）。
        write_half.write_all(b"ping").expect("write via clone");
        write_half.flush().expect("flush via clone");
        let mut reply = [0u8; 4];
        read_half.read_exact(&mut reply).expect("read via original");
        assert_eq!(&reply, b"ping");

        server.join().expect("server thread");
    }
}
