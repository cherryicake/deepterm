# Workspace 拆分：让 `deepcore` 不再编译 GUI

2026-12-01

## 1. 问题

`deepcore`（终端守护进程）只用到 `daemon` 与 `logging`，但和 GUI 在同一个
package 里，因此 `cargo build --bin deepcore` 会**编译整个 `deepterm` lib**——
包括 GPUI、fontconfig、x11、wayland 这些 C 依赖。

后果有两个：

- 远端 core 的 `x86_64-unknown-linux-musl` 发布构建在 CI 上**稳定失败**
  （exit 101）。`v0.1.0` 与 `v0.1.1` 的 release 里都没有
  `deepcore-linux-*.tar.gz`，远端自动更新从来没有可下载的源。
- 任何本机 GUI 与远端的版本不一致，都会让客户端判定「需要更新」、更新失败、
  然后**拒绝连接**——用户的远端终端直接断开。

## 2. 目标结构

参照 `../Winc` 的做法：按**领域**切 crate，每个 crate 的 `description`
是一句职责陈述（它同时也是边界契约）。

```
deepterm/                     GUI 程序（bin: deepterm）
crates/
├── support/    基础设施：日志、原子写、路径、编码、WSL 路径翻译
├── vt/         VT 引擎：转义序列、Kitty 图形、屏幕状态、终端环境编码
├── agent/      CLI agent 识别与状态机，含 `programs` 表
├── ssh/        SSH 传输：russh、SFTP、端口转发、远端部署
└── daemon/     终端守护进程（bin: deepcore）
```

依赖方向严格单向：

```mermaid
graph BT
    support --> vt
    support --> agent
    support --> ssh
    vt --> ssh
    vt --> daemon
    agent --> daemon
    ssh --> daemon
    daemon --> app["deepterm (GUI)"]
    vt --> app
    agent --> app
    ssh --> app
    support --> app
```

`deepcore` 现在只依赖 `daemon` 及其下游：**295 个 crate，零 GPUI**（对比
GUI 主包 576 个）。

## 3. 关键决策

### 3.1 `deepcore` 是 `daemon` crate 的 `[[bin]]`，不是独立空壳

参照 `winc-pty`：辅助进程和它服务的库在**同一个 crate** 里，`lib.rs` 给主
程序用、`main.rs` 是进程入口，共用一份代码。

`crates/daemon/Cargo.toml`:

```toml
[[bin]]
name = "deepcore"
path = "src/main.rs"
```

不建 `cli/` 空壳 crate：那只会多一层转发，而 `deepcore` 真正需要的就是
`daemon` 的代码。

### 3.2 `pump_into` 搬出 `daemon`（分层修正）

它原来是 `daemon/session.rs` 里**唯一**的 GPUI 使用者：

```rust
pub fn pump_into(session: Session, terminal: Entity<Terminal>, cx: &mut App)
```

这是纯 GUI 逻辑（把字节泵进 GUI 的 `Terminal` 实体），却住在守护进程模块里。
搬到 `src/terminal_view/daemon_bridge.rs` 后，`daemon/` 零 GPUI；它只服务
`TerminalView` 的挂接路径，所以与视图实现同目录。

顺带做了封装改进：原来直接访问 `session.client.attach_channel(...)`（`client`
是私有字段），改成 `Session` 上的三个语义化方法：

```rust
pub fn subscribe_output(&self) -> async_channel::Receiver<Frame>
pub fn unsubscribe_output(&self)
pub fn credit(&self, bytes: u32)
```

### 3.3 打破 `terminal` ↔ `ssh` 循环依赖

拆分前：

```
terminal/terminal.rs → ssh::{RusshTerminal, SshConnectionConfig, ...}
ssh/russh_terminal.rs → terminal::terminal::{DriverEvent, DriverListener, ZedListener}
ssh/ssh_pty.rs        → terminal::{TerminalBounds, ZedListener}
```

Cargo 不允许 crate 循环。解法：

| 类型 | 处理 |
|---|---|
| `DriverEvent` / `DriverListener` / `ZedListener` | 下移到 `vt::vt_shared`（纯数据/通道） |
| `TerminalBounds` | `ssh_pty` 实际只用 `bounds.window_size(scale)`，改为直接传 `WindowSize` |

### 3.4 `vt_shared`：两侧共用的常量与纯逻辑

`MAX_SYNC_HOLD`、`KITTY_IMAGE_BUDGET`、`configure_local_shell_integration`、
`grid_search_snapshot`、`LineSnapshot`/`SearchSnapshot` 原来在
`terminal/terminal.rs`（`Terminal` 实体，用 `gpui::Context`）里。守护进程也要
用它们，因此全部下移到 `vt::vt_shared`。

**两个常量必须同值**：`KITTY_IMAGE_BUDGET` 不一致时两侧淘汰结果不同，
重连会丢图。

### 3.5 界面专属的东西不进 core

| 位置 | 依赖 | 处理 |
|---|---|---|
| `RemoteOS::icon()` | `assets::Icon`（用 `gpui::AssetSource`） | 改成 `ssh_view::os_icons::RemoteOsIcon` 扩展 trait，调用点不变 |
| `wsl::distro_icon()` | 同上 | 同上 |
| `agent` 的 `every_icon_path_resolves_to_an_embedded_asset` 测试 | `gpui::AssetSource` | 搬到主 crate |
| `alloc_probe` 的两个 TLS 观察者测试 | 需要真实 `#[global_allocator]` | 搬到主 crate（`terminal_memory_tests`） |

### 3.6 lint 策略：分层而非一刀切

```toml
# 根 Cargo.toml：故意不设全局 unsafe_code
[workspace.lints.rust]
# （只注释说明为什么）

[workspace.lints.clippy]
too_many_arguments = "warn"     # 8 处历史遗留
module_inception = "deny"       # 以下均已清零
type_complexity = "deny"
# ...
undocumented_unsafe_blocks = "warn"
```

```toml
# crates/ssh/Cargo.toml 与 crates/agent/Cargo.toml
[lints]
workspace = true
```

```rust
// crates/ssh/src/lib.rs 与 crates/agent/src/lib.rs
#![forbid(unsafe_code)]   // 实测零 unsafe，锁死
```

不照搬 Winc 的全局 `unsafe_code = "deny"`：终端的 PTY 操作天然需要 unsafe
（实测 daemon 50 块、support 16 块、vt 11 块），一刀切只会制造 43 条噪音。
`ssh`/`agent` 实测零 unsafe，用 crate 级 `forbid` 才是有效护栏；同时仍能继承
workspace 的 clippy deny 列表（Cargo 不允许 `[lints] workspace = true` 与局部
`[lints.rust]` 并存，局部覆盖会让整张 clippy 表静默失效）。

## 4. 兼容性：`pub use` 转发

全仓既有路径不变。转发只分两种，**都不再占用 `src/*.rs` 空壳文件**：

```rust
// src/lib.rs —— 整个 crate 挂到本模块命名空间下
pub use ssh;            // crate::ssh::xxx
pub use support as utils; // crate::utils::xxx（保留历史名字）
pub use agent::programs;  // crate::programs::xxx（原 src/programs.rs）
```

> 起初这里是 `src/ssh.rs` 里一行 `pub use ssh::*;` 的写法。`pub use <crate>;`
> 与本模块内的 `pub use <crate>::*;` 在路径解析上等价，却省掉 5 个只为转发
> 而存在的文件——它们不含任何逻辑，却会被 `cargo fmt` / diff 评审逐个打开。

需要**保留**显式转发的是被 `cfg` 门控的项：`pub use ...::*` 不会转发被
`cfg` 去掉的名字，必须逐项写：

```rust
// src/lib.rs
#[cfg(any(test, feature = "alloc-probe"))]
pub use support::alloc_probe;
```

```rust
// src/terminal/kitty/mod.rs
pub use vt::kitty::{animation, clipboard, command, /* ... */};
pub mod render;   // 只有 GUI 需要：GPU 图集与布局
```

这样 20 万行代码的 `use crate::ssh::...` 一句都不用改。

## 5. 验证

| 项目 | 结果 |
|---|---|
| `cargo test --workspace --lib` | **2614 passed, 0 failed** |
| `cargo check --workspace --all-targets` | 0 error |
| `cargo machete` | **0 命中**（未使用依赖由它验证；`cargo check` 只能证明依赖可编译，证明不了被用到） |
| `cargo clippy --workspace --all-targets` | 0 error |
| `cargo fmt --all --check` | 通过 |
| `cargo tree -p daemon \| grep -E "gpui\|fontconfig\|x11\|wayland"` | **0 命中** |
| **`cargo build --release -p daemon --bin deepcore --target x86_64-unknown-linux-musl`** | **成功**（1m 22s，14.9 MB，`statically linked`，无 `INTERP`/`NEEDED`） |

> 这里一度写的是「18 MB，`static-pie`，无 `NEEDED`」，并把它当成了成功证据。
> 那是错的：`static-pie` 带 `INTERP` 段，运行时要找 `/lib/ld-musl-*.so.1`，
> 在干净的远端服务器上直接 SIGSEGV（exit 139）。「无 NEEDED」只是说明它
> 没有动态**库**依赖，完全没覆盖 loader 这一层。详见 §7。

最后一行是这次重构的全部意义所在。

> 测试数 2619 → 2615：删掉了 `ssh::remote_deploy`（375 行死代码，其自带
> 4 条用例）。这不是少测了东西，是那些用例测的代码本来就没有生产调用方。

## 6. 构建脚本的改动

| 文件 | 之前 | 现在 |
|---|---|---|
| `scripts/build-dmg.sh:39` | `cargo build --release --bins` | `cargo build --release -p deepterm -p daemon` |
| `scripts/build-deb.sh:68` | 同上 | 同上 |
| `.github/workflows/release.yml:178` | `--bin deepcore` | `-p daemon --bin deepcore` |
| `.github/workflows/release.yml:109` | `--bin deepterm` | `-p deepterm --bin deepterm` |

产物路径 `target/release/deepcore` **不变**（workspace 共享 `target/`），
脚本里读产物的部分不用改。

`default-members` 也改成了 `[".", "crates/daemon"]`：只写 `["."]` 时裸
`cargo build --release` 不产出 `deepcore`，而打包脚本紧接着就要读它。
GUI 与 core 必须成对产出才能工作，默认值就该反映这一点。

## 7. 拆分之外的清理

拆 crate 的过程会顺带暴露一批**因为模块迁移而失效**的东西，它们不是重构
引入的，而是「原来就没人发现」：

| 清理项 | 规模 | 怎么发现的 |
|---|---|---|
| `crates/ssh/src/remote_deploy.rs` | 375 行 | `grep -rn remote_deploy` 只命中自己的 `pub mod` 声明 |
| `src/terminal/kitty/{animation,clipboard,command,dnd,exec,image,replay,scanner,storage,unicode}.rs` | 10 个文件 | 全目录只有 `mod.rs` 里有 `pub mod render;`，这 10 个**没有任何 `mod` 声明**——`#[path]` 也没有。实测删掉后 `cargo check` 仍 0 error |
| `src/{agent,daemon,programs,ssh,utils}.rs` | 5 个文件 | 内容只有一行 `pub use <crate>::*;`，改为 `lib.rs` 里的 `pub use <crate>;` |
| `src/terminal/{escape_scan,file_link_detector,foreground_argv,link_detector,row_text,vt_shared}.rs` | 6 个文件 | 同上，改为 `pub use vt::{...};` |
| `crates/support` 的 `serde_json`、`crates/vt` 的 `serde_json` | 2 条依赖 | `cargo check` 的 `unused_dependencies` 警告 |
| `src/ssh_view/picker.rs` 的 `distro_icon`、`src/terminal/terminal.rs` 的 `UnboundedSender` | 2 条导入 | `unused import` 警告（前者只在 `cfg(windows)` 下需要） |

`src/lib.rs` 也从 2094 行降到 ~170 行：`AppWindow` 的 1.9k 行实现搬到
`src/workspace/app_window.rs`。

## 8. release 流水线的三个断链

拆分让 `deepcore` 第一次能真正构建出来，但也把发布链路上三个互相掩盖的
问题暴露了出来。它们**都不是重构引入的**，只是此前 core 构建失败得早，
后面的问题没机会显形。

### 8.1 Windows 安装包缺 `deepcore.exe`

`windows/deepterm.iss` 把 `deepterm.exe` 与 `deepcore.exe` 都装进 `{app}`
（客户端按「与自身同目录」找 core），但 workflow 只跑了
`cargo build --bin deepterm`，ISCC 因找不到源文件而失败。
`v0.1.0` / `v0.1.1` 都是这个原因。

### 8.2 任一安装包失败会跳过整个发布

`release.needs: [build, core]`——`build` 是 macOS/Linux/Windows 矩阵
job，Windows 一挂，`Publish Release` 就被跳过，**即使另外两个平台已经
构建成功**。core 决定远端终端能否活过窗口关闭，优先级高于安装包，
已改为 `needs: [core]`。

### 8.3 `deepcore` 是 static-pie，装上就段错误

这是最隐蔽的一个。stable rustc 对 `x86_64-unknown-linux-musl` 默认产出
**static-pie**：

```
INTERP  0x2a8  /lib/ld-musl-x86_64.so.1     ← 有
NEEDED  (空)                                 ← 无
```

CI 原来的检查只 `grep NEEDED`，所以一路绿灯；但它带 `INTERP` 段，运行
时仍要找一个 musl loader，干净的远端服务器上没有就直接 SIGSEGV
（exit 139）。我在真实远端实测确认了这一点。

修复绕了两圈，值得记下来：

- 第一次加 `RUSTFLAGS="-C target-feature=+crt-static"` —— **无效**。
  x86_64-musl 的 target spec 里 `crt-static-default` 本来就是 true，
  所以它是 no-op：编译参数没变，`rust-cache` 缓存的旧 static-pie 被
  原样复用。当时 aarch64 通过、x86_64 失败，正是因为
  `static-position-independent-executables` 只在 x86_64-musl 为 true。
- 第二次加 `-C relocation-model=static` —— 有效。它**改变**了编译参数
  （强制重编，绕开缓存），并从根上消掉 INTERP。

同时把检查改成两条都查，并加了一条**运行时冒烟测试**（同架构才跑）：

```bash
readelf -d "$binary" | grep -q NEEDED   # 动态库依赖
readelf -l "$binary" | grep -q INTERP   # 解释器/loader
"./$binary" --version                    # 真跑一次
```

静态检查能看出链接形式，但只有真跑一次才能证明它没坏——上一版产物正是
通过了所有 `readelf` 检查，却在实际机器上段错误的。

最终产物（远端实测）：

```
statically linked      INTERP=0   NEEDED=0   (no dynamic section)
14.9 MB                deepcore 0.1.2        ← 正常运行
```

## 9. 遗留

- `crates/support/src/wsl.rs` 里 `#[cfg(windows)] #[test] translated_unc_path_is_actually_browsable`
  原本还断言「文件树能枚举该 UNC 路径」，那需要 `file_manager`（GUI 侧）。
  已去掉那两行断言，保留核心的 `unc.is_dir()` 检查。
- 主 crate 的 `src/terminal/mappings/{keys,colors,mouse}.rs` 仍是完整实现
  （不转发）：它们依赖 `gpui::Keystroke` / `Hsla` / `ScrollWheelEvent`，
  属于界面层。

## 10. 2026-12-02 清理

结构审查后的第一批落地项：

- `ssh`/`agent` 改用 `#![forbid(unsafe_code)]` + `[lints] workspace = true`，
  恢复 workspace 的 clippy deny 继承；`undocumented_unsafe_blocks` 升为 `deny`
  （7 条历史告警已清零）。
- 删除未使用依赖：根包 8 条、`support` 1 条、`vt` 2 条、`agent` 1 条、
  `daemon` 6 条（`cargo machete` 复验 0 命中）。
- 删除 `agent` 的 383 个重复图标、根 `assets/programs.json`、根与 `ssh` 的
  shell-integration 副本；shell-integration 的单一来源改为
  `vt::shell_integration`。
- 删除 `cargo-bundle` 的 `resources = ["assets"]`：所有资产都在编译期通过
  rust-embed / `include_str!` 进入二进制，运行期没有按路径读取。
- 断开 `editor → sidebar_view`、`terminal → terminal_view` 两个模块环：
  字体默认值归 `settings`，网格尺寸提示归 `terminal::grid_hint`。
- CI 增加 Linux/Windows 非 GUI crate 检查，以及 musl 目标的
  `cargo check -p daemon --bin deepcore`。
- 验证：`cargo check --workspace --all-targets`、`cargo clippy --workspace
  --all-targets`（0 error）、`cargo test --workspace --lib`（2614 passed）。

