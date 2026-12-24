//! 守护进程与 GUI 的桥接：把会话的字节流泵进 `Terminal` 实体。
//!
//! # 为什么这个文件不在 `daemon/` 里
//!
//! [`pump_into`] 同时依赖两边：守护进程的
//! [`Session`](crate::daemon::session::Session) 和 GUI 的
//! [`Terminal`](crate::terminal::Terminal)。而 `Terminal` 是 `gpui::Entity`，
//! 整个函数还要 `gpui::App` / `AsyncApp`。
//!
//! 把它放在 `daemon/session.rs` 里，等于让守护进程模块依赖 GPUI——而
//! `deepcore`（守护进程二进制）必须能在没有 GPUI 的情况下构建。这是它在
//! musl 上交叉编译失败的根因之一：`deepterm` lib 里的 `gpui` 依赖会把
//! fontconfig / x11 / wayland 这些 C 库一起拉进来。
//!
//! 放在 `terminal_view/`（GUI 侧）之后，`daemon/` 里不再有任何 `gpui` 引用，
//! 守护进程逻辑可以被独立成无 GUI 的 crate。它只服务 `TerminalView` 的
//! 挂接路径，所以与视图实现放在同一个模块目录下，而不是 `src/` 根目录。

use gpui::{App, Entity};

use crate::daemon::protocol::Kind;
use crate::daemon::session::{
    OUTPUT_TURN_BUDGET, Session, SessionHandle, attach, is_missing_terminal_error,
};
use crate::terminal::Terminal;

/// 重挂退避：与 `daemon::machines` 的拨号退避一致。连接暂时失败时快速
/// 重试，长时间断网后降到低频，避免每个终端各烧一条重连风暴。
const RECONNECT_MIN: std::time::Duration = std::time::Duration::from_millis(300);
const RECONNECT_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// 单轮输出消费内攒够该字节数就提前归还一次流控信用（远小于守护进程 1 MiB 窗口），
/// 其余小帧合并到本轮结束一次性归还，减少高频刷屏时的 Credit IPC 帧数。
const CREDIT_COALESCE_BYTES: u64 = 64 * 1024;

fn flush_credit(session: &Session, pending: &mut u64) {
    if *pending > 0 {
        let grant = (*pending).min(u32::MAX as u64) as u32;
        session.credit(grant);
        *pending -= grant as u64;
    }
}

/// 把一个已挂接的会话接到终端实体上：开一条泵任务，把字节喂给 `Terminal`。
///
/// 返回的句柄不需要保留——任务随实体一起被丢弃。但**调用方要负责在实体
/// 销毁时 `detach`**，否则守护进程会一直往一个没人读的 channel 发数据
/// （虽然它会因发送失败自行清理，但那要等下一次输出）。
pub(super) fn pump_into(
    session: Session,
    terminal: Entity<Terminal>,
    handle: SessionHandle,
    cx: &mut App,
) {
    let address = session.address.clone();
    let terminal = terminal.downgrade();
    handle.bind(session.clone());

    cx.spawn(async move |cx: &mut gpui::AsyncApp| {
        // 当前挂接的 channel 与它的输出流，每轮重连后更新。
        let mut incoming = session.subscribe_output();
        let mut current = session;
        let mut reconnect_delay = RECONNECT_MIN;

        'outer: loop {
            // 等第一帧（真正阻塞，没数据时任务睡眠，不占 CPU）。
            //
            // 流断了要走到下面的重连分支，**不能**静默退出：终端会永久
            // 冻结在最后一屏，用户以为程序卡死了。
            let mut stream_lost = false;

            // **每轮只吃一个时间片**，然后让出一次事件循环。
            //
            // 这条是防"UI 被输出饿死"的关键。原来写的是
            // `while let Ok(frame) = incoming.recv().await { ... }` —— 只要
            // 还有数据就一路转下去，中间**从不 yield**。nvim 滚动/重绘时
            // 输出是连续的，这个循环于是永不返回：同一条任务链上的重绘、
            // 光标动画、滚动条推进全都拿不到执行机会，用户看到的就是
            // "界面卡住不动"。
            //
            // herdr 用 `output_turn`（`terminal.rs:24`）做同一件事：攒够
            // 一个 6ms 的时间片就把控制权交还出去。
            let mut turn_credit: u64 = 0;
            match incoming.recv().await {
                Ok(first) => {
                    let deadline = std::time::Instant::now() + OUTPUT_TURN_BUDGET;
                    let mut pending = Some(first);
                    loop {
                        let frame = match pending.take() {
                            Some(frame) => frame,
                            None => {
                                // 时间片用完就停手，剩下的留给下一轮。
                                if std::time::Instant::now() >= deadline {
                                    break;
                                }
                                match incoming.try_recv() {
                                    Ok(frame) => frame,
                                    // 队列空 ≠ 断线：只是这一轮读完了。
                                    Err(async_channel::TryRecvError::Empty) => break,
                                    // 接收端真的没了：守护进程崩溃/被更新，
                                    // 必须走重连，而不是当成"时间片结束"。
                                    Err(async_channel::TryRecvError::Closed) => {
                                        stream_lost = true;
                                        break;
                                    }
                                }
                            }
                        };

                        match frame.kind {
                            Kind::Data => {
                                let data = frame.payload;
                                let len = data.len();
                                if terminal
                                    .update(cx, |terminal, cx| {
                                        terminal.handle_remote_data(&data, cx);
                                    })
                                    .is_err()
                                {
                                    // 视图没了：停止观看，但**不要**结束终端。
                                    log::debug!("终端 {address} 的视图已销毁，停止挂接");
                                    break 'outer;
                                }
                                // 合并归还流控信用：守护进程侧每个挂接者初始只有 1 MiB 额度，
                                // 攒够 64 KiB 立即回执，其余小帧在本轮结束时一次性归还，
                                // 兼顾流控及时性与高频输出时的 IPC 帧数。
                                turn_credit = turn_credit.saturating_add(len as u64);
                                if turn_credit >= CREDIT_COALESCE_BYTES {
                                    flush_credit(&current, &mut turn_credit);
                                }
                            }
                            Kind::Meta => {
                                // 守护进程报来的前台进程信息。挂接式终端没有
                                // PTY fd，客户端自己算不出这个，只能靠它。
                                if let Ok(meta) = serde_json::from_slice::<
                                    crate::daemon::terminal::TerminalMeta,
                                >(&frame.payload)
                                {
                                    let _ = terminal.update(cx, |terminal, cx| {
                                        terminal.apply_daemon_meta(meta, cx);
                                    });
                                }
                            }
                            Kind::Close => {
                                // 程序真的退出了（不是我们看不到）。
                                log::info!("终端 {address} 的程序已退出");
                                let _ = terminal.update(cx, |terminal, cx| {
                                    terminal.handle_program_exit(cx);
                                });
                                break 'outer;
                            }
                            Kind::Lost => {
                                // 与 holder 的观看链路断了：终端里的程序未必退出，
                                // 走下面的重连分支重新 attach（而不是当成程序退出）。
                                log::warn!("终端 {address} 的 holder 连接丢失，尝试重新挂接");
                                stream_lost = true;
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                Err(_) => stream_lost = true,
            }

            if !stream_lost {
                flush_credit(&current, &mut turn_credit);
                // 时间片用完 / 队列已空：交还控制权，然后回到外层继续等数据。
                //
                // 正常的时间片结束**不能**落进下面的重连分支：那会让每个
                // 终端每 300ms 无谓重连一次，三个终端把 CPU 空转到 120%。
                // 这个 bug 是加时间片时引入的，因此用 `stream_lost` 把
                // 「队列空了」与「接收端没了」区分开。
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(0))
                    .await;
                continue 'outer;
            }

            // 走到这里说明流断了——通常是与守护进程的连接没了。
            //
            // **不能**就这样静默停下：终端会永远冻结在最后一屏，用户以为
            // 程序卡死了。要试着挂接回去；守护进程重启过的话原来的地址
            // 已经不存在，`attach` 会返回 not_found，那时才真的放弃。
            log::warn!("终端 {address} 的挂接流断开，尝试重新挂接");
            // Herdr 在流丢失后保持终端视图，由窗口轮询对**同一地址**持续
            // reattach；这里在泵任务内做等价退避重挂。网络、机器运行时和
            // 本地 core 都可能按不同节奏恢复，只尝试一次仍会让终端永久停在
            // 最后一屏。
            handle.clear();
            loop {
                // 视图已经关掉就没必要继续拨号；也避免任务在标签关闭后永久
                // 持有重试循环。
                if terminal.update(cx, |_, _| {}).is_err() {
                    break 'outer;
                }
                // 给守护进程/机器运行时一点时间恢复。`attach` 是阻塞 RPC，
                // 首次重拨还可能等 SSH 握手，必须放在后台 executor。
                cx.background_executor().timer(reconnect_delay).await;
                let attach_address = address.clone();
                let attached = cx
                    .background_executor()
                    .spawn(async move { attach(&attach_address, None) })
                    .await;
                match attached {
                    Ok(fresh) => {
                        log::info!("已重新挂接终端 {address}");
                        // 先登记新 channel，**再**替换 `incoming`。顺序反了会
                        // 让旧接收端立刻关闭并再次进入重连分支，形成风暴。
                        //
                        // 用 `attach` 而不是 `attach_with_history`：本地 VT
                        // 已保留断开前的回滚，再次回放会让历史成倍增长。
                        let next = fresh.subscribe_output();
                        if fresh.channel != current.channel {
                            current.unsubscribe_output();
                        }
                        handle.bind(fresh.clone());
                        incoming = next;
                        current = fresh;
                        reconnect_delay = RECONNECT_MIN;
                        break;
                    }
                    Err(e) if is_missing_terminal_error(&e) => {
                        log::warn!("终端 {address} 已不存在，停止重挂: {e}");
                        // 程序确实不在了，不能把“连接失败”伪装成仍在重连。
                        let _ = terminal.update(cx, |terminal, cx| {
                            terminal.handle_connection_lost(cx);
                        });
                        handle.clear();
                        break 'outer;
                    }
                    Err(e) => {
                        log::warn!(
                            "终端 {address} 暂时无法重新挂接: {e}；{}ms 后重试",
                            reconnect_delay.as_millis()
                        );
                        reconnect_delay = (reconnect_delay * 2).min(RECONNECT_MAX);
                    }
                }
            }
        }

        // 只 detach 最后一次握着的那个 channel；之前的都随连接一起没了。
        // detach 会走控制面 RPC，不能在 UI 线程等一个可能已经失联的 core。
        let last = current.clone();
        cx.background_executor()
            .spawn(async move { last.detach() })
            .await;
        log::debug!("终端 {address} 的挂接任务结束");
    })
    .detach();
}
