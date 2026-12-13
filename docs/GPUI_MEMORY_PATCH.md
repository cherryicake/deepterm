# gpui 显存优化记录

> **当前状态（2026-12-13）**：本文件里的三处 Metal 补丁**都不在产物里**。
> gpui 已独立成仓并按 `0.3.0` 发布到 crates.io，依赖已改为
> `gpui = "0.3.0"`，原先指向 `../zed-pinned` 的 `[patch]` 已删除；
> 其中「字形 atlas 淘汰」上游 0.3.0 已自带，不需要再打。
> 剩下两处（实例缓冲池 grow-only、SVG 2× 栅格系数）的重做方案见文末。
>
> 保留本文的理由：它记录了每一处问题的**测量依据**与改法，重做时不必重新
> 定位。下面的内容按「当初怎么改的」写，不要当成现状。

## 为什么需要这个补丁

5K 显示器下 GUI 进程的 `phys_footprint` 能到 **1.1 GB**，而同一时刻：

| 进程 | footprint |
|---|---:|
| deepterm（GUI） | 1110 MB |
| deepcore | 2–6 MB |
| deepholder | 10 MB |

`vmmap` 一拆就很清楚，**内存不在 Rust 堆上**：

```
IOSurface                       169 MB   ← 窗口后缓冲（5K 三缓冲）
IOAccelerator                   447 MB   ← Metal 实例缓冲池
IOAccelerator (graphics)        369 MB   ← 字形 atlas 页
owned unmapped (graphics)        67 MB
Malloc Small                     32 MB   ← 我们自己的堆
```

三者都在 gpui 里分配，DeepTerm 没有任何 API 能释放它们。所以这一轮直接改上游。

## 补丁内容（`gpui_apple/src/metal_renderer.rs`）

### 1. 实例缓冲池会缩回去

上游只有 `grow()`：`buffer_size` 从 2 MB 起步、每次翻倍、上限 256 MB，`release()`
把用完的缓冲无条件塞回池子。结果是一次尖峰帧之后，进程会**永久**占着 128 MB × N
（实测 4 块）。

补丁：

- `InstanceBuffer` 新增 `written` 字段，`finish()` 填入**本帧单个缓冲的峰值填充量**
  （跨多个缓冲的帧取 `filled` 里的最大值，否则会被最后一块的偏移量误导）。
- `release()` 只在「用量 ≥ 缓冲一半」时才把缓冲留在池里。
- 连续 `SHRINK_AFTER_UNDERUSED_FRAMES = 3` 帧都没用满，就按「留 4 倍余量」把
  `buffer_size` 缩回（下限 2 MB），并清空池子。用连续计数而不是一帧就缩，是为了
  避免大帧/小帧交替时反复 `reset` + 重新分配。

Metal 在命令缓冲完成前会持有资源引用，所以在 completion handler 里丢缓冲是安全的
（上游 `finish()` 里已有同样的注释与做法）。

### 3. 字形 atlas 按帧老化回收

上游 `AtlasState` 只增不减：`get_or_insert_with` 插入后没有任何淘汰路径，而
`PlatformAtlas::remove` 仅由 `drop_image`（图片）调用——**字形 tile 永远不会被
移除**，于是每个「(字形, 字号)」都永久占 tile，页永远不空、页也就永远不释放。
实测 5K 窗口下这一项能涨到 **369 MB**。

补丁（`gpui/src/platform.rs` + `gpui_apple/src/metal_atlas.rs` + `gpui/src/window.rs`）：

- `AtlasState` 新增 `frame` 与 `used_at_frame`：每次命中/插入记录当前帧号。
- `AtlasState::trim(max_age)` 丢掉超过 `max_age` 帧没用到的 key，并调用
  `backend.remove(tile)`。
- `PlatformAtlas` 增加带默认实现的 `begin_frame()` / `trim()`，`MetalAtlas` 委托实现。
- `Window::draw()` 每帧 `begin_frame()`，每 `ATLAS_TRIM_INTERVAL_FRAMES = 600` 帧
  调一次 `trim(600)`（约 10 秒）。

`MetalAtlasTextures::remove` 本来就会在页内所有 tile 释放后把整张纹理丢掉，
所以这条链路能**真正释放**显存，而不只是停止增长。

### 3b. 按**页**淘汰（关键修正）

第一版 trim 是逐 tile 删的，**完全无效**：`MetalAtlasTextures::remove` 只在页内
`live_atlas_keys` 归零时才丢弃纹理，而逐 tile 淘汰必然在每页留下几个常用字形，
于是页永远不空、纹理永远不释放——实测就是这样涨到 218 MB。

改成按页淘汰：

- `PlatformAtlas::trim_pages(max_age)`（默认回退到 `trim`）
- `MetalAtlas::trim_pages` 枚举后端自己的页（`page_ids()`），对每页收集
  `keys_on_page(id)`，再交给 `AtlasState::trim_page_containing` 判断
  「这一页**所有** key 是否都过期」——全过期才整页删，有一个够新就整页保留
- `Window::draw` 周期调用从 `trim` 换成 `trim_pages`

### 4. 后缓冲从 3 张降到 2 张

`configure_layer` 里写死 `set_maximum_drawable_count(3)`：5K 窗口下就是
3 × 57.8 MB 的 IOSurface。双缓冲足够「渲染一帧、显示一帧」。

实测 5K 窗口下 IOSurface **169 MB → 113 MB**。

### 2. 路径栅格化的中间纹理改成按需分配

`update_drawable_size()` 以前每次 resize 都无条件建一张**窗口尺寸**的 BGRA 纹理
（5K 下 68 MB），而绝大多数帧根本不画路径。

补丁：`update_drawable_size()` 只释放旧的，记下尺寸；真正的分配推迟到
`draw_primitives_to_texture()` 里 `scene.paths` 非空时（`ensure_path_intermediate_textures`）。
两处消费方（`draw_paths_to_intermediate` / `draw_paths_to_intermediate_msaa`）在纹理
缺失时返回「本批没画」而不是让整帧 `Err`——尺寸为 0 的边界情况下宁可少画一批。

## 落地方式（已迁移，见文末「2026-12-11：gpui 独立成仓」一节）

下面这段是**旧**接入方式（patch 指向本地 zed 拷贝）。gpui 独立成仓库并按
`0.3.0` 发布到 crates.io 之后，依赖已改为 `gpui = "0.3.0"`，本地的
`../zed-pinned` 与 `[patch]` 都已移除——**因此下面三处补丁当前不在产物里**。
重新落地的方案见文末。



`../zed-pinned` 是 zed 在 rev `d25fa01ccd788d812f236810b71af4feff6b2e38` 的
`crates/` + `assets/` + 根 `Cargo.toml`/`Cargo.lock` 拷贝（去掉 `.git`，约 90 MB）。
`Cargo.toml` 末尾的 `[patch."https://github.com/zed-industries/zed.git"]` 把依赖图里
**全部十二个** zed crate 指向它——只 patch 一部分会让同一个 crate 同时存在 git 版和
path 版两份，类型对不上。

重建这个目录的办法（升级 gpui rev 时）：

```bash
CK=~/.cargo/git/checkouts/zed-a70e2ad075855582/<rev>
D=../zed-pinned
rm -rf "$D" && mkdir -p "$D"
cp "$CK"/{Cargo.toml,Cargo.lock,rust-toolchain.toml} "$D/"
cp -R "$CK"/.cargo "$CK"/crates "$CK"/assets "$D/"
# 然后把本文档「补丁内容」两节重新应用一遍
```

## 真正的根因：mermaid 图的栅格化（2026-12-11 定位）

「打开远程 md 后内存明显涨、关掉也不回落」的不是远程传输，而是 **mermaid 图的
栅格化**。定位过程用的是日志里真实打开过的那份文件
（`zhousong@192.168.194.4:/home/zhousong/workspace/sn114_workspace/docs/SOMA-code-reading-guide.md`，
134 KB）：它 **16 个 ```mermaid 块、0 张图片**。

两个叠加的放大器：

1. **gpui 把 SVG 按 2× 栅格化**（`gpui/src/svg_renderer.rs` 的
   `SMOOTH_SVG_SCALE_FACTOR = 2.`）。每条边放大一倍 = **面积 4 倍**。
   原来按「自然尺寸 2560²」封顶，实际纹理是 5120² = **100 MB/张**。
2. **pass1 对全部 mermaid 块（含视口外）调 `ensure`**，而
   `MermaidState::end_frame` 会把上一帧 ensure 到的块整批保留。于是
   「一篇 16 张图的文档」= 16 张纹理**同时常驻**。实测这 16 张在旧封顶下
   合计约 **340 MB**，按 2× 折算修正后仍有 **180 MB**。

修法（`src/editor/markdown_live/mermaid.rs` + `view.rs`）：

- 封顶改成按**设备像素**算：`MAX_RASTER_DEVICE_EDGE = 2048`，
  自然尺寸上限 = `(2048/2)²`（把 gpui 的 2× 折回去），单张 ≤ 16 MB。
- pass1 只 ensure **视口内**的块（`mermaid_block_in_window`），配合
  `end_frame` 的两帧 prune，条目离开视口即释放。
- 回退图（重渲染期间继续显示旧图）从「按文档序位置对齐」改成「按**块 id**
  对齐」（`prev_block_images`）——位置对齐正是当初不敢只扫视口的原因，
  按 id 对齐后两者解耦。

回归用例：
`only_visible_mermaid_blocks_are_rendered`（30 个 mermaid 块，只有窗口内那块
算可见；非虚拟化时全可见；空窗口不 panic）。

## 应用侧配套改动（`src/editor/markdown_live/view.rs`）

**虚拟化闸门加了行数判据**（`VIRTUALIZE_ROWS = 4000`）。旧判据只看 group 数：
一个代码栅栏/一张表格都只是**一个** group，却能装上万行，于是「以长代码块为主的
文档」被当成小文档、**每帧整篇建元素**——实测一帧 50 万个图元，正好把 gpui 的实例
缓冲从 2 MB 顶到 128 MB。新判据要求「组少」**且**「行少」才整篇渲染。
回归用例：`long_code_fence_does_not_disable_virtualization`。

### 5. 池子总量上限 + 日志可观测性

- `MAX_POOLED_INSTANCE_BYTES = 160 MiB`：块数上限管不住总量（`buffer_size` 被顶到
  128 MB 后 3 块就是 384 MB），这是最后一道闸。
- 扩容日志带上总量与池内块数。
- **日志保留量从 1 MiB / 末尾 256 KiB 提到 8 MiB / 末尾 4 MiB**：原来的保留窗口
  实测只有 66 分钟，长跑进程里「内存是什么时候涨上去的」这段历史早被裁掉了，
  诊断因此反复失效。

## 验收

- `cargo test --lib`：1756 passed / 0 failed
- 5K 窗口（2560×1410 点）下的足迹：**403 MB → 232 MB**（−42%）
  - `IOSurface` 169 → 113 MB（后缓冲 3→2）
  - `IOAccelerator` 99 → 16 MB（缓冲池保留上限 + 尖峰后缩回）
  - 字形 atlas 由 `trim` 兜底（<600 帧不动的 tile 会被回收）
- 进程日志在池子换档时会打 `increased/shrunk instance buffer size to ...`，
  复现大文档场景时可以据此确认补丁在起作用

## 还剩下的

**字形 atlas 没有淘汰机制**。`AtlasBackend` 只暴露 `insert`/`remove`，而 `remove`
仅由 `drop_image`（图片）调用——渲染过的每个 (字形, 字号) tile 永久驻留。5K 窗口下
这一项实测能到 **369 MB**，是目前最大的一块已知浪费。

要做的话需要：在 `AtlasState::get_or_insert_with` 命中时记录 `last_used_frame`，
定期把存活 tile 拷进新页、丢掉整页都过期的旧页。像素拷贝与 tile 坐标重写都在
`metal_atlas.rs` 里，但需要处理每个 `AtlasTile` 的 id 变化（sprite 实例里存的是
texture id + tile 坐标），改动面比上面两处大得多，因此这一轮没有做。

## 2026-12-11：gpui 独立成仓，依赖已升级到 0.3.0

`gpui` 不再住在 zed 主仓，而是独立仓库 `zed-industries/gpui`，并以 `0.3.0`
发布到 crates.io（tag `v0.3.0`，2026-12-09）。DeepTerm 的依赖已从
`git = zed.git, rev = d25fa01`（2026-10-21）改为 `version = "0.3.0"`，
`[patch]` 与 `../zed-pinned` 已删除。

### 迁移中修掉的 API 变化（38 处编译错误 + 55 处测试错误）

| 变化 | 处理 |
|---|---|
| `impl<T: Element> IntoElement for T` 成为 blanket impl | 删掉 11 处平凡的 `impl IntoElement for X` |
| `Path<Pixels>` → `Path`（且变成不透明类型，没有 `bounds`） | 去掉泛型参数；`powerline` 让 `push_outline` 返回自己写出点集的包围盒 |
| `Modifiers::secondary` / `secondary_key` 需要 `&App` | 新增 `keymap::is_secondary` / `secondary_modifiers`（原生构建下 `cfg!` 等价） |
| `KeyContext::new_with_defaults` 需要 `OperatingSystem` | 新增 `keymap::default_operating_system` / `default_key_context` |
| `Keystroke::parse` 只收 `&'static str`；`secondary-` 需 OS | 新增 `keymap::binding()`（走 `KeyBinding::load`，能解析 `secondary-`），67 处绑定改用它；动态字符串走 `parse_with_os` |
| `App::open_window` 返回 `Task<Result<WindowHandle>>` | 改为 `TaskExt::detach_and_log_err(opened, cx)` |
| `ScrollEvent` 新增 `source` 字段 | 测试里的字面量补 `ScrollSource::Pointer` |

验收：`cargo test --lib` 1757 passed / 0 failed；fmt 干净；clippy 回到既有基线；
release 构建通过，安装后启动 footprint 约 110 MB。

### 三处补丁的现状

上游 0.3.0 **已经自带字形 atlas 淘汰**（`gpui/src/window.rs` 里的
`last_used_frame` / `max_last_used_frame` / `max_inactive_bytes` +
`remove_where`），所以本文件前述的「按页淘汰」补丁**不再需要**。

仍然缺的两处：

1. `InstanceBufferPool` 依旧只有 `grow()`，`release()` 无条件塞回池子
   （`gpui_platform_apple/src/metal_renderer.rs`）——一次大帧之后会长期占着
   128 MB × N。注：应用侧的虚拟化闸门修好之后，实测大帧已消失
   （`grow` 只到 4 MiB），所以这项属于防御性。
2. `SMOOTH_SVG_SCALE_FACTOR = 2` 未变（应用侧的 mermaid 封顶已按 2× 折算）。

若要把这两项重新落地，需要把 `gpui 0.3.0` 的源码拷贝到同级目录（例如
`../gpui-pinned`，由 `cargo vendor` 或从 crates.io 解包），在
`[patch.crates-io]` 下指向它，再按本文件的思路改：
`InstanceBuffer` 记 `written`、`release` 加上限与缩回；`maximum_drawable_count`
按需下调。注意 `gpui_platform_apple` 现在是 **objc2** 绑定（不再是 `metal`
crate），这两处改动的代码形态与旧补丁不同。
