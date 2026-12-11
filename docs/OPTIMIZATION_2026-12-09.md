# 优化记录（2026-12-09）

延续 `docs/OPTIMIZATION_2026-11-06.md` 的选题标准：**热点路径、根因明确、
单点可改、行为不变、可用现有测试/分配探针复验**。本轮只看两件事：

1. markdown 实时编辑器每帧（`LiveMarkdownView::render`）里还有哪些 O(文档) 工作；
2. 代码编辑器每次击键（`Editor::file_is_dirty` 等）里还有哪些全文档拷贝。

> 关于「100 倍」：本轮没有、也不应该有一个笼统的「整条路径快 100 倍」的数字。
> 逐项实测得到的量级是——状态条统计 **1020×**（0.298 ms → 0.0003 ms，
> 20k 行）、忽略行尾的基线比较 **分配 2.8 MB → 128 B**（720 KB 文档）。
> 这两项是真正被删除的 O(文档) 工作；帧路径的其余部分（gpui 布局/绘制、
> 逐行 `TextRun` 构建）仍是线性的，见「没做 / 后续可做」。

---

## 一、本轮基线

| 检查 | 结果 |
|---|---|
| `cargo test --lib` | 1751 passed / 3 ignored / 0 failed |
| `cargo fmt --all --check` | 通过 |
| `cargo clippy --lib --tests` | 与改动前一致（`too_many_arguments` × 8、`elided_lifetimes` × 2、两条既有 unused import），无新增 |
| `cargo bench --bench markdown_live` | `frame_type_{1k,5k,20k}` = 1.10 / 1.35 / 2.99 ms |

三条基准的关键读数是**斜率**：`frame_type_5k / frame_type_1k = 1.22`，
`frame_type_20k / frame_type_1k = 2.71`——插入单个字符的帧成本随文档规模上升，
说明帧路径里仍有 O(文档) 项。

---

## 二、改动清单

| 优先级 | 位置 | 问题 | 结果 |
|---|---|---|---|
| P1 | `markdown_live/view.rs` `render` | 状态条每帧遍历全文数非空白字符 | 按行记账，击键只重算脏行（**1020×**） |
| P1 | `editor.rs` `content_matches_baseline` | live 标签比较两侧各 `replace('\r',"")` 造全文副本 | 改为零分配流式比较（**2.8 MB → 128 B**） |
| P1 | `editor.rs` `file_is_dirty` | live 分支 `state.value()` 复制整份影子文档 | 改为 `InputState::text_eq_ignoring_cr`（零拷贝） |

### P1：状态条每帧数全文

`LiveMarkdownView::render` 的状态条（`行 N, 列 M` · `共 X 字 · Y 行`）
原本这样统计：

```rust
for line in self.buffer.lines() {
    chars += line.chars().filter(|c| !c.is_whitespace()).count();
}
```

`stat_cache` 的键是 `(text_version, selection)`，而 `text_version` 每次真实
编辑都会变——也就是说**每次击键**都要完整遍历一遍文档。20k 行（约 25 万字符）
实测 0.298 ms，比该帧其余工作加起来还贵，而它只是显示一个字数。

**做法**：`StatCache` 从元组改成结构体，新增 `line_chars: Vec<u32>`
（每行非空白字符数）。文本变了就只重算**模型上报的脏行**：

```rust
Some(range) => {
    let start = range.start.min(line_count);
    let end = (range.end + 1).min(line_count);
    for i in start..end {
        let n = lines[i].chars().filter(|c| !c.is_whitespace()).count() as u32;
        let slot = &mut cache.line_chars[i];
        cache.chars = cache.chars - *slot as usize + n as usize;
        *slot = n;
    }
}
```

- `dirty_range()` 返回 `None`（撤销 / 重做 / 整篇替换）时退回全量重算；
- 行数变了（换文档 / 插删行）整表重建；
- 纯选区变化只重算选区字数，连文本都不碰。

**实测（release，20k 行 / 约 25 万字符）**

| 口径 | 耗时 |
|---|---:|
| 全量重算（旧） | 0.2979 ms |
| 增量重算（新） | 0.0003 ms |

比率 **1020×**。回归测试 `status_bar_counts_match_full_recount` 既做
「增量 == 全量」的逐字对照（200 行与 20k 行各跑 24 步插入/退格/换行），
也用分配口径钉住「一次击键后的重算不构造中间字符串/Vec」（< 1 KiB）。

### P1：忽略 `\r` 的基线比较会复制整份文档

live markdown 标签的模型口径剥掉所有 `\r`（`markdown_live::model::split_lines`），
而磁盘基线保留原始行尾，因此 `file_is_dirty` 必须按「忽略 `\r`」比较。
旧实现是：

```rust
text == original || (is_live && text.replace('\r', "") == original.replace('\r', ""))
```

两侧各造一份全文副本。720 KB 文档实测 **分配 2.8 MB / 18 次**，而这条路径
每次击键（`file_is_dirty`）与每次保存前预检都会走。

**做法**：新增零分配的 `eq_ignoring_cr(a, b)`。`\r` 在正常文本里稀疏，所以按
「到下一个 `\r` 为止的整段」用 `&[u8]` 相等比较（编译器内联成 `memcmp`）：

```rust
let n = (next_a - i).min(next_b - j);
if a[i..i + n] != b[j..j + n] {
    return false;
}
```

这里踩了两个坑，都写进了注释：

1. **不要逐字节过两个 `filter` 迭代器**——每字节一次分支，720 KB 文档实测
   慢约 2 倍（1.15 ms vs 0.55 ms），白白丢掉 `memcmp` 的向量化；
2. **下一个 `\r` 的位置必须缓存**——每轮重扫剩余长度，在「一侧完全没有 `\r`」
   （即影子文本那一侧）时退化成 O(n²)：128 KB 文档实测 133 ms，缓存后 116 µs。

**实测（release，720 KB 文档，两侧仅行尾不同）**

| 口径 | 耗时 | 分配 |
|---|---:|---:|
| `replace` 双侧（旧） | 0.61 ms | 2,842,663 B / 18 次 |
| `eq_ignoring_cr`（新） | 0.56 ms | **128 B / 1 次** |

耗时接近（`replace` 走的是 SIMD memchr，本来就快），真正的收益是**分配量
降了约 2.2 万倍**，且与文档规模无关——脏检查不再触碰堆。

**回归测试**：`content_matches_baseline_matches_reference_semantics`
用 2000 组确定性伪随机输入（空串、纯 `\r`、CRLF 混排、多字节、长度不等）
对旧语义做差分对照，并用分配探针钉住 live 分支不再造副本。

### P1：`file_is_dirty` 的 live 分支复制影子文档

`state.value()` 内部是 `Rope::to_string()` + `SharedString::new`，即每次脏检查
复制一整份文档。live 分支改用新增的
`InputState::text_eq_ignoring_cr`（见下），语义不变（同样忽略 `\r`），
但不再构造 `String`。

`InputState` 侧的实现走 ropey 的 chunk 迭代，与模型层共用同一套游标判据：

```rust
pub fn text_eq_ignoring_cr(&self, other: &str) -> bool {
    Self::rope_eq_ignoring_cr(&self.text, other)
}
```

**注意一个容易搞错的点**（已在 `file_is_dirty` 注释里写明）：live 标签的文档
**真值**在 `LiveMarkdownView` 的 buffer 上，但恢复标签页时 live 视图是用**草稿
内容**构造的，它自己的 `original` 就是那份草稿（`is_dirty()` 恒为 false）。
真正的磁盘基线在 `file.original_content` 上，所以脏检查必须比较**影子
`InputState`**，不能图省事去读 live 视图的版本号——那会把「恢复回来的未保存
草稿」误判成干净（`restored_live_tab_crlf_baseline_dirty_state` 正是守这条）。

---

## 三、没做 / 后续可做

1. **帧路径的线性项**。基准里 `frame_type_*` 仍随文档规模上升
   （1k → 20k 行：1.10 → 2.99 ms）。profile 显示大头在 gpui 自己的
   `Div` 元素树布局/绘制与 `LiveLine` 的逐行 `TextRun` 构建，不是本轮这三处。
   要再降一个量级需要换渲染策略（例如把整段视口合成一个 `StyledText`，
   而不是每行一个 element），属于独立一轮的设计改动。
2. **`PlanGeometry` 仍在块结构变化时全量重建**（20k 行约 1.4 ms）。普通
   段落编辑已经不会触发（见 `planned_rows` 的 `blocks_changed` /
   `kinds_changed` 门控），但表格重排、标题增删会。增量重建几何是可行的
   下一步。
3. **`--release` 测试编译耗时**。本轮几次全量 `cargo test --release` 编译
   都在 10 分钟以上，测量时容易和后台编译抢核。若要把这些数字进 CI，
   建议单独一个 bench job 而不是塞进单测。

---

## 四、验证记录

```bash
cargo fmt --all                                   # 通过
cargo test --lib                                  # 1751 passed / 3 ignored / 0 failed
cargo clippy --lib --tests                        # 与基线一致，无新增
```

改动文件（4 个，+774 / −325）：

| 文件 | 改动 |
|---|---|
| `src/editor/markdown_live/view.rs` | `StatCache` 结构化 + `status_bar_counts` 增量记账；新增 `status_bar_tests` |
| `src/components/input/state.rs` | 新增 `text_eq_ignoring_cr` / `rope_eq_ignoring_cr` |
| `src/components/input/state_tests.rs` | 零分配口径 + 随机差分对照 |
| `src/editor/editor.rs` | `content_matches_baseline` 零分配化；`file_is_dirty` 不再复制影子文档；差分测试 |
