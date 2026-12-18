# deepterm Markdown Live 编辑器改进方案

对比基线：`docs/markdown-showcase.md` 与 Winc（`crates/winc-preview/src/markdown*`、
`crates/winc-app/src/app/preview/markdown/`、`crates/winc-typeset`）。
目标：在不推翻单缓冲 live 架构的前提下，补齐可用性缺口、同步文档、并为重型交互建立可持续的模块边界。

---

## 0. 范围与非目标

**范围**

- P0 可用性闭环：链接/锚点/wikilink 跳转、脚注、`on_enter` 交互补齐。
- P1 写作体验：行内格式体系与快捷键、选区工具栏、代码块 Wrap/行号、标题折叠、Slash 增强。
- P1 内容排版：`[TOC]`、标题索引、front matter 呈现、HTML 子集、公式真实排版。
- P2 交互增强：智能粘贴、图片缩放、全屏图表查看、路径补全、块菜单（拖拽后置）。
- 文档止血：`docs/markdown-showcase.md` 虚标项处理。
- 架构：`view.rs`（15,176 行）按职责拆分；验证与回归保护。

**非目标（本期不做，保留为独立议题）**

- 源码/预览分栏（只读预览 tab 已按产品决策删除）。
- 多光标。

> 注：live 内 Vim 模式已按 Winc 架构接入——独立 crate `crates/vim`（`engine.rs`）通过
> `VimHost` 抽象同时适配代码编辑器（`InputState`）与 Markdown 实时编辑器
> （`LiveMarkdownView`）复用，二者共用同一套 action、motion/object/operator、
> 寄存器与 undo 分组逻辑，不再维护第二套实现。
- 将 `EditorModel` 从行表快照迁移到 rope/增量文本（收益需先有性能数据支撑）。
- 引入 LaTeX 编译、EPUB 阅读等 Winc 周边能力。

---

## 1. 现状关键锚点

| 主题 | deepterm 位置 | 备注 |
|---|---|---|
| 链接点击死事件 | `src/editor/markdown_live/view.rs:78` 定义 `LinkClick`；`:3305-3311` emit；`src/editor/editor.rs:1530-1538` 仅订阅 `Change` | 全仓无订阅者 |
| 安全打开外部 URL | `src/editor/markdown_element.rs:836,1345` 已用 `crate::utils::safe_open::open_url_safely` | 直接复用 |
| 脚注引用 | `inline.rs:781-810` `mark_footnotes`；定义不渲染（`inline.rs:783,1434`） | 只有 chip 样式 |
| 公式近似 | `element.rs:165-195` 斜体/主题色；`inline.rs:919-950` 仅同一行闭合；块公式 `layout.rs` 近似居中 | 无结构排版 |
| Front matter | `layout.rs:199-201` `mono_dim`；`view.rs:6712` | 纯等宽源码 |
| `[TOC]` | 仅旧预览 `src/editor/markdown_parser.rs:240-276` `expand_toc` | live 无 |
| Enter 交互 | `interactions.rs:127-149` `on_enter`（`in_code` 直接换行） | 无围栏闭合/空引用退出等 |
| 行内格式切换 | `view.rs:3936,3949` 只有 `**`/`*` 两个 toggle | 无 `~~`/`==`/`` ` `` |
| 代码块复制的 2s 反馈 | `view.rs:4213-4223` `mark_code_block_copied`（已实现） | 文档属实 |
| 代码块 Wrap | 无实现（`element.rs:367` Nowrap） | 文档虚标 |
| 标题 hover `#` 锚点 | 无实现（仅 `wide_anchors`，`view.rs:5109`） | 文档虚标 |
| 语言徽章 | `view.rs:6934-6947` 只读 | 不可点击 |
| 设置文档 | `src/settings/content.rs` 顶层只有 `theme/font/editor/terminal/vim/lsp` | 无 Markdown 分节 |
| Slash 菜单 | `interactions.rs:576-699` 固定命令表 | 无最近使用/网格/模板 |

---

## 2. 总体策略

```mermaid
flowchart LR
    P0["Phase 0 文档止血<br/>0.5d"] --> P1["Phase 1 P0 闭环<br/>链接/脚注/Enter<br/>4-6d"]
    P1 --> P2["Phase 2 写作体验<br/>格式/工具栏/Wrap/Slash<br/>5-7d"]
    P2 --> P3["Phase 3 排版与内容<br/>TOC/折叠/FrontMatter/HTML<br/>6-9d"]
    P3 --> P4["Phase 4 公式与智能交互<br/>公式/粘贴/缩放/全屏/补全<br/>11-18d"]
    P4 --> P5["Phase 5 块菜单与架构拆分<br/>持续"]
```

原则：

1. **先接通已存在的能力**：链接、旧版 `open_url_safely`、旧 `expand_toc`、`reveal` 机制都已具备，优先复用而不是新造。
2. **每个 Phase 可独立发布**：不把大改（公式、块拖拽）压在首个迭代里。
3. **虚拟块能力统一设计**：标题折叠、底部脚注汇总、`[TOC]`、多行公式共用「展示行 ≠ 缓冲行」基础设施，先做一件事验证模型，再复用。
4. **文档即验收清单**：每完成一项同步更新 `docs/markdown-showcase.md`；虚标项在 Phase 0 先修口径。

---

## 3. 分阶段任务

### Phase 0 — 文档止血与回归基线（0.5 人日）

| 任务 | 改动点 | 验收 |
|---|---|---|
| 0.1 修正 showcase 虚标 | `docs/markdown-showcase.md:8,10,97,102,108,120,152,166-167,202,432`：删除「标题 hover `#` 锚点」「Wrap/NoWrap」，明确站内锚点未实现，或标注为规划中 | 文档描述与 `view.rs` 能力逐条一致 |
| 0.2 基线测试确认 | `cargo test markdown_live`（关注已有 inline/layout/view 测试）；补充一份手工冒烟清单 | CI 全绿，作为后续回归基线 |

---

### Phase 1 — P0 可用性闭环（约 4–6 人日）

#### 1.1 链接 / 锚点 / wikilink 跳转（1.5–2d）

**现状**：`LiveViewEvent::LinkClick(String)` 无订阅者；行内解析 `inline.rs:498-541` 已产出链接目标，wikilink 也已写入 links。

**设计**

- 在 `view.rs` 点击处理（`:3290-3312`）先做目标分类，把「文档内跳转」留在 view 内部完成，只把外部目标抛给 `editor.rs`：
  - `#slug` → `self.scroll_to_heading(slug)`（依赖 1.2 的标题索引）。
  - 资源协议判断（`http://`、`https://`）→ 保留 `LiveViewEvent::LinkClick(target)`。
  - `file:`/`javascript:`/`mailto:`/其他未知 scheme → 丢弃并给状态条提示（安全，沿用 `safe_open` 仅 http/https 白名单）。
  - 相对路径 → 由 `editor.rs` 解析相对文档目录后走现有「打开文件」通道。
  - wikilink `[[target|alias]]`：目标不带扩展时补 `.md`，先查文档目录，再查工作区根（上限若干层或索引），找不到给一次性提示。
- `editor.rs:1530-1538` 订阅 match 增加 `LinkClick` 分支：
  - 复用 `crate::utils::safe_open::open_url_safely` 打开外链（`markdown_element.rs:836` 同款）。
  - 本地文件：文档目录 + 目标路径规范化（拒绝 `..` 越界或二次确认），复用已有 tab 打开/聚焦逻辑。
- 维护「点击 vs 拖选」阈值，避免拖拽选词触发跳转（沿用现有 mouse-down/up 判定）。

**改动文件**

- `src/editor/markdown_live/view.rs`（事件定义与点击分支）
- `src/editor/editor.rs`（订阅与打开逻辑）
- 新增 `src/editor/markdown_live/links.rs`（目标分类/解析纯函数 + 单测）

**验收**

- 点击 `https://…` 用系统浏览器打开；`#标题` 滚动到对应标题；相对 `.md` 打开并聚焦；wikilink 可跳转；坏目标无崩溃有提示。
- 只读模式（`read_only`）点击有效，编辑模式 Cmd+Click 有效。
- 安全单测：`javascript:`、`file://`、目录穿越路径被拒。

#### 1.2 文档标题索引与 slug（1d，可与 1.1 合并）

- 在 plan 阶段维护 `HeadingIndex`：`Vec<HeadingEntry { line, level, text, slug }>`，随脏区增量更新；slug 规则对齐 GFM（小写、去标点、空格转 `-`、保留 CJK、重名追加 `-1/-2`）。
- 复用方：`#anchor` 跳转、`[TOC]`（Phase 3）、hover 大纲（若已有大纲可复用显示）。
- 锚点滚动：按 `line → geometry row` 计算 y，动画或直接 `scroll_to`，并把光标放到标题行。
- 文件：`layout.rs` 或新增 `outline.rs`/`anchors.rs` + `view.rs` 调用；单测覆盖中英文标题、重复标题、含链接/行内代码的标题。

#### 1.3 脚注（MVP 1.5–2d，底部汇总后置 Phase 3）

**MVP（原地样式 + 双向跳转，不改展示行模型）**

- `block.rs`：识别最多 3 空格缩进的 `[^label]: 内容` 为 `Block::FootnoteDef { label, content }`（多行延续按缩进/空行规则，首版支持单行）。
- `layout.rs`：新增 `RowKind::FootnoteDef`；光标不在行内时隐藏 `[^label]:` 标记、展示编号 `[n]` + 内容（风格类似 Winc），光标进入后 `reveal` 显示原文。
- 编号：按首次引用顺序全局编号（`inline.rs` 输出 label，view/plan 汇总 refs 顺序）；未被引用定义按文档顺序排在后面。
- `inline.rs`：引用 chip 由「label 文本」改为上标数字（或保留可配置视觉），标记可点击。
- 点击：引用 → 跳到对应定义行并高亮；定义行尾渲染 `↩` 按钮 → 跳回首个引用。通过 `LiveViewEvent` 或 view 内 `anchor` 目标（如 `fn:label`）实现。
- 测试：`inline.rs:1430` 旧单测改为期望定义被识别；新增编号顺序、未解析引用保持字面量、重复引用、跳转目标单测。

**后续（Phase 3 虚拟块）**：把所有定义行聚合到文末脚注区，需要「展示行 ≠ 缓冲行」模型，与 `[TOC]`、折叠共用。

#### 1.4 `on_enter` 交互对齐（0.5–1d）

`interactions.rs:127-149` 当前能力很薄，补齐：

- 围栏代码块：光标在开围栏行按 Enter → 自动补全 `\n\n```` 成对围栏并定位到中间；代码块内 Enter 保持当前行缩进（`in_code` 不再无条件 `newline`）。
- 块引用：`> ` 空行按 Enter 移除全部引用标记退出（当前 `continuation` 会继续生成 `> `）。
- 嵌套列表：续接 marker 保留父级缩进语义；列表项内 Shift+Enter 行内换行（若已有则仅核对）。
- 有序列表：空项退出后后续同级列表编号规则核对（与 `numbering_marker` 对齐）。
- 所有分支补 `interactions.rs` 单测。

**Phase 1 总验收**：链接/锚点/脚注/wikilink 可跳转，Enter 行为覆盖常见块；`docs/markdown-showcase.md` 更新对应 ✅。

---

### Phase 2 — 写作体验（约 5–7 人日）

#### 2.1 行内格式体系统一（1.5d）— ✅ 已完成（2026-12-17）

- 将 `view.rs:3936,3949` 的 `toggle_wrap(m, "**"/"*")` 泛化为 `markdown_live/format.rs`：
  - 支持 `**`、`*`、`~~`、`==`、`` ` ``、链接 `[]()`。
  - 语义对齐 Winc `crates/winc-preview/src/markdown/format.rs`：
    - 选区已包裹 → 去掉标记；未包裹 → 包裹。
    - 标记内侧空格外移（`** word **` 修正为 `**word** `）。
    - 空选区：插入成对标记，光标置于中间；已有对称标记在光标两侧时「跳过」闭合标记。
  - 「命中词」无选区时对当前词/整行生效（与当前 Cmd+B 行为一致即可，写测试固定）。
- 快捷键与命令：
  - 现有：Cmd+B 加粗、Cmd+I 斜体、Cmd+K 链接。
  - 新增建议（需对 `src/keymap` 现有绑定做冲突检查）：Cmd+E 行内代码、Cmd+Shift+X 删除线、Cmd+Shift+H 高亮（或按 macOS/Typora 习惯最终拍板）。
  - 在命令面板注册 `Markdown: 格式化…` 系列动作，与 `keymap/mod.rs` 模块注册机制一致。
- 落地：`markdown_live/format.rs` 完整移植 Winc `toggle`/`active`（含 `***` 复合标记、首尾空格外移、空选区成对/跳过/移除）+ `toggle_wrap` 模型包装；`view.rs` 接入 Cmd+E（表格内仍选格，表格外切换代码）/ Cmd+Shift+X 删除线 / Cmd+Shift+H 高亮，源码块按字面插入；单测覆盖空选区、标记移除、空格外移与模型往返。

#### 2.2 选区格式工具栏（1d）— ✅ 已完成（2026-12-17，单行选区）

- 参考 `crates/winc-app/src/app/preview/markdown/toolbar.rs`：
  - 当 live view 获得焦点且选区非空时，在选区几何上方浮出横向按钮条（Bold/Italic/Strike/Code/Highlight/Link）。
  - 按钮点击不抢焦点（`on_mouse_down` 清理/记忆选区），先固定锚点位置避免选区变形后工具栏跳动。
  - 选区折叠、视图失焦、文档切换立即隐藏。
- 设置项：`selectionToolbar`（默认开，见 2.5）。
- 改动：`view.rs`（overlay 渲染与几何）、`format.rs`（动作复用）、测试（模拟选区后工具栏出现/点击后文本变化）。
- 落地：基于上一帧 `row_layouts` 计算选区首行/末列窗口坐标（选区签名变化时额外补一帧修正位置），浮层按钮 B/I/S/`</>`/H/链接 复用 `format.rs` 动作且 `stop_propagation` 不抢焦点；非聚焦/只读/折叠选区/表格选区不显示；当前仅单行选区显示（多行工具栏待补）；gpui 集成测试覆盖出现、点击加粗、折叠后隐藏。

#### 2.3 代码块 Wrap 切换 + 行号（1d）— ✅ 已完成（2026-12-17）

- 代码块卡片头部增加按钮（现 `view.rs:6934-6947` 修改语言徽章旁）：
  - `自动换行` toggle：每块状态 `HashSet<usize>`/按块 key，类似 `copied_code_blocks`（切文档/重排时清理策略复用）。
  - 换行开启时渲染由单行 `overflow_x_scroll` 转为软换行（模型换行/宽度约束），关闭回到横向滚动；复制始终原始文本。
  - 补 `docs/markdown-showcase.md:97-120` 所称「Wrap」行为与实现一致。
- 行号：按块开关，左侧 gutter 行号列（复用代码块高亮行结构）；设置项 `codeLineNumbers` 默认关。
- 顺带把语言徽章做成可点击下拉（对齐 Winc `code.rs:37-50`），选择后改写围栏语言并保持撤销栈一致。
- 落地：卡片右上角延迟显示「换行」「行号」按块 toggle（开启后按钮常显/高亮，切文档清空）；wrap 态取消横向滚动并让文本按宽度折行，行号态渲染右侧对齐 gutter 与等宽代码行（行号 + 换行可叠加）；语言徽章 `RUST ▾` 点击弹 `PopupMenu`（21 种常用语言 + 纯文本），改写围栏首行且保留光标/选区、单步撤销；测试覆盖长行换行高度增长、行号开关、语言改写与清空。

#### 2.4 标题折叠（1.5–2d，可移入 Phase 3 与虚拟块一起做）

- 状态：按文档存 `HashSet<FoldKey>`；key 用 `(level, slug)` 而非裸行号（编辑后行号漂移），plan 时校验 key 仍存在并清理。
- 展示：plan/geometry 跳过折叠区间内（下一个同级或更高级标题之前）的行；在折叠标题行右侧显示 `… N 行` 提示。
- 光标进入折叠区间时自动展开（对齐 Winc「光标所在节始终显示」）或阻止导航并提示，二选一（建议自动展开，少惊讶）。
- 折叠箭头：标题左侧 gutter，仅 hover 标题时显示；点击切换，不触发文字光标。
- 交互：折叠后目录/锚点跳转到被折叠标题时先展开该节再滚动。
- 测试：折叠后行几何、光标移入展开、编辑增行后 key 稳定、跨文档切换状态独立。

#### 2.5 Markdown 设置分节（0.5d）— ✅ 已完成（2026-12-18）

- `SettingsContent` 新增 `markdown: MarkdownContent`（注册到 `SettingsStore` 与 `assets/default_settings.json`）：
  - `focus_mode` / `typewriter_mode` / `soft_breaks` / `selection_toolbar` / `code_wrap` / `code_line_numbers` / `heading_numbers` / `image_name_template`
- LiveMarkdownView 新建时读取该快照（无 store 回退默认）；选区工具栏受 `selection_toolbar` 控制；图片落盘使用 `image_name_template`（`${filename}`/`${date}`/`${time}`）。
- 状态条新增「专注」「打字机」「编号」切换芯片（分别控制淡化非光标块、光标行居中滚动、标题/目录自动编号）。

#### 2.6 Slash 菜单增强（0.5–1d）— ✅ 已完成（2026-12-18）

- `interactions.rs` `SLASH_COMMANDS` 加分类；补充：数学块（`$$\n\n$$`）、分隔线、引用、脚注、Mermaid 各图模板（flowchart/sequence/gantt/class/state/pie）。
- 增加最近使用（内存 `RECENT = 3`，按命令 id 记，文档会话间不落盘可选）；菜单前部网格「快捷项」+ 下方列表，对齐 Winc `slash.rs:11-21,296-325`。
- 键盘：Up/Down/Enter/Esc/Tab 补全，过滤匹配继续支持拼音别名。
- 落地：已补数学块、脚注、Mermaid 六个模板；空查询时渲染为 3 列网格（`live-slash-bar`），最近使用最多 3 项排在网格前（`slash_recent`，选择后置顶）；↑↓/Enter/Tab/Esc/拼音过滤沿用原逻辑。

**Phase 2 总验收**：所有行内格式可通过工具栏/快捷键双向切换；代码块有 Wrap/行号/语言切换；标题可折叠；设置分节可读可写；Slash 覆盖常用块。

#### 2.7 Winc 对照：行内粒度揭示与稳定布局 — ✅ 已完成（2026-12-18）

- 对照 Winc `winc-preview/src/markdown/reveal.rs`：光标所在段落/标题保持渲染排版，只显示光标**接触到**的行内元素自身标记（如 `**`、`` ` ``、`[text](url)` 的括号/地址），其余标记继续隐藏；嵌套元素只显示光标实际接触的构造；标题 `#`/引用 `>` 前缀仅当光标触到前缀（含内容起点）时显示；列表符号始终由容器装饰。
- deepterm 落地：
  - `layout.rs::plan_edit` + `Builder.touch_caret` + `inline.rs::marker_visible_for_caret`（含边界/元素内判定），`reveal.rs::raw_reveal_line` 仅对 TOC、纯图片行、callout 开行、脚注定义及代码/公式/frontmatter/HTML 等源码块保留整行原文揭示。
  - 选区中非光标行保持渲染态；整文档源码模式（`Cmd+/`）仍全量显示标记。
  - 增量 planner 将旧/新光标行（光标列变化）和 `show_source` 切换纳入重排，避免光标在同一行内移动时标记不更新。
  - 表格工具栏改为绝对定位浮层（Winc 同款叠加层思路）：常规在表格上方 `top: -30px`，离视口顶部放不下时贴表格上沿内侧 `top: 2px`（绘制顺序排在 grid 之后保证可点，命中框不被后绘兄弟盖住）；进入/离开表格不再把表格向下挤/往上拉；「尺寸」弹层位置随浮层状态调整（上方时 `top: 2`，内侧时 `top: 30`）。
  - 回归：`layout::plan_edit_tests`、`reveal::granular_reveal_tests`、`live_reveal_stability_tests`（渲染态保持、光标列重排、表格外框位置不随工具栏显隐变化且按钮可点）。

---

### Phase 3 — 排版与内容（约 6–9 人日）

#### 3.1 虚拟块/虚拟行基础设施（1.5–2d，前置）

目标：解决「`[TOC]`/底部脚注/折叠/多行公式」共同需要的展示层能力。

- 当前 plan 是「一行缓冲行 → 一行 PlannedRow」。引入受控扩展（按侵入性从小到大选）：
  - 方案 A（推荐先做）：**块级卡片**——继续一行一个 PlannedRow，但对特殊块（如 `[TOC]` 单行段落）把该行渲染为自定义高度卡片（参照 Mermaid 卡片路径，`view.rs:6780+`），内部多行由卡片自绘并做点击命中。适合 `[TOC]`、块公式；不解决底部脚注聚合。
  - 方案 B（脚注聚合/折叠复用）：**展示行列表与缓冲行解耦**——`PlanGeometry` 维护 `display_row → buffer_line` 映射，允许一个缓冲行渲染多展示行（脚注聚合/换行文本）或隐藏行（折叠）。改动面覆盖 geometry、hit-test、滚动定位、IME 注册，需专项设计评审后再做。
- 决策点：先落 A 满足 TOC/公式/折叠，脚注底部汇总等 B 或产品确认为「原地脚注」即可。

#### 3.2 `[TOC]` 渲染（1d）— ✅ 已完成（2026-12-17）

- 识别「仅含 `[TOC]`」的段落块（大小写不敏感），行内渲染为目录卡片：按 `HeadingIndex` 嵌套缩进、可点击跳转（复用 1.2）。
- 光标进入该行时 `reveal` 显示 `[TOC]` 原文可编辑；光标离开回到目录卡片。
- 标题变化时目录随 `HeadingIndex` 增量刷新（不整文档重排）。
- 复用旧 `markdown_parser.rs:240-276` 的测试用例迁移为 live 单测。
- 落地：`Group::Para` 识别 `[TOC]` 单行，非 reveal 态渲染 `toc_card`（标题层级缩进/配色、点击条目 `jump_to_line`、点击卡片回到 `[TOC]` 源行）；`outline_entries` 同步纳入 HTML 标题；单测覆盖识别/渲染冒烟。

#### 3.3 Front matter 呈现（0.5–1d）— ✅ 已完成（2026-12-17）

- `Block::FrontMatter` 行解析简单 YAML `key: value`（数组/多行块首版按原样行呈现即可）。
- 光标在 front matter 外：`---` 分隔线隐藏；每个 `key` 用粗体/主题色，`:` 弱化，值与对齐列（按当前段最大 key 宽度对齐或固定列），视觉上近似键值表。
- 光标进入 front matter：`reveal` 显示全部原文（可编辑，字节映射不变）。
- 不在编辑层重排文本，避免破坏光标/撤销语义；仅做样式与对齐。
- 落地：新增 `Group::FrontMatter` 整块分组；非 reveal 态隐藏 `---`/`...` 分隔线，按本段最长 key 估算对齐列宽渲染键值卡片（key accent 加粗、`:` 弱化、续行/数组项按值行弱化）；点击任意行落光标到对应源行并整块 reveal 为源码；单测覆盖 `front_matter_kv` 解析、分组与渲染冒烟。

#### 3.4 HTML 子集（1.5–2d）— ✅ 已完成（2026-12-17）

- 行内别名映射（不改变缓冲文本，靠标记隐藏/样式）：
  - `<kbd>`、`<sup>`、`<sub>`、`<mark>`、`<del>`、`<u>`、`<em>`、`<strong>`、`<code>`、`<br>`/`<br/>`、`<a href>`、`<img src alt width height>`、`<span style="color/background">`（受限解析）。
  - 未知标签保留内部文字、仅弱化/隐藏标签本身；先做「钝化显示」保底必须保留，避免吃掉正文。
- 块级：`<details><summary>`（可折叠卡片，与折叠状态模型共用）、`<p align>` / `<div align>`、`<a id="...">` 注册锚点。
- 实体解码（`&amp; &lt; &gt; &nbsp; …`）补到 inline 扫描器。
- 图片：`<img>` 走现有 `md_image.rs` 管线，支持 width/height/百分比（同时成为图片缩放的输出语法，见 4.2）。
- 安全：白名单解析、不解析 `script/style` 内部为内容表现（原样弱化）。
- 落地：`markdown_live/html.rs` 块级解析（7 组单测）+ 行内 pass（`inline.rs::mark_html_tags`）与 `layout::Builder` 实体解码/`<br>`/行内 `<img>` alt；`Group::Html` 富渲染（对齐/标题/图片/链接/`details`/代码/`script` 弱化）；`jump_to_anchor`/`outline_entries` 纳入 HTML 锚点与标题；README 1–23 验收测试。

#### 3.5 公式真实排版（4–5d，可作为 Phase 4 首个任务）— ✅ 已落地结构化基础版（2026-12-18；矩阵/重音等完整 TeX 子集仍可扩展）

- **步骤 1：解析与结构（1d）**
  - 行内数学允许跨行（到下一个 `$`，不跨空行）、转义 `\$`、货币 `$5` 误判抑制；块级 `$$` 汇总为单个 `MathBlock` 卡片（替换现在逐行样式）。
  - 抽取 `markdown_live/math.rs`：TeX 子集解析为节点树（普通/运算符/关系/上下标/分式/根号/括号定界/矩阵类环境 `matrix|pmatrix|bmatrix|cases|aligned`/`\text`/重音/箭头/希腊字母与常用符号）。
- **步骤 2：排版后端 spike（0.5–1d）**
  - 方案 A：参考 Winc `winc-typeset/src/math.rs` 的 box 模型，自研轻量布局 → 输出 SVG，复用 Mermaid 已有 SVG 渲染/缓存/防抖/缩放链路（`mermaid.rs`、`view.rs:6780+`）。
  - 方案 B：评估引入维护中的 TeX 渲染 crate（离线可用性、体积、字体、许可证）。
  - 决策以 spike 结果为准，默认倾向 A（可控、无新重依赖）。
- **步骤 3：渲染与缓存（2d）**
  - SVG/布局缓存按 `(tex, font_size, color)` 键控；失败回退当前近似样式（保证永不可见坏块）。
  - 宽屏/缩放/复制源码等行为与 Mermaid 卡片对齐。
- **验收**：分式、根号、上下标、括号缩放、矩阵、`\text`、希腊字母、重音正确；深浅主题颜色随动；单测覆盖解析树，渲染做快照/冒烟。
- 落地（2026-12-18）：新增 `markdown_live/math.rs` TeX 子集解析 → `MathNode` AST（`Fraction`/`Sqrt`/`Sup`/`Sub`/`SupSub`/`Accent`/`Matrix`/`Row`/`Text`，希腊字母与常用运算符映射，未知命令回退字面文字）；`RowKind::Math` 非 reveal 态用 GPUI flex 盒子渲染分式横线/根号上划线/上下标偏移/重音标记/矩阵网格与括号/主题文字色，reveal 态仍为可编辑源码；解析单测覆盖分式/根号/上下标/`\text`/重音/矩阵/未知命令回退。

#### 3.6 底部脚注汇总（可选，1d）— ✅ MVP 已落地（2026-12-18）

- 文档末尾渲染「脚注」卡片（`live-footnote-summary`）：按首次引用顺序编号汇总定义正文，点击条目跳转到对应定义行；源码模式（`Cmd+/`）隐藏。
- 定义行仍保留原位置（原地脚注 + 底部汇总双份）；后续若实现展示行隐藏模型再把定义行折叠进汇总区。

**Phase 3 总验收**：TOC 可渲染可点击；front matter 非编辑态为对齐键值视图；常用 HTML 表达生效；公式具备结构化排版与失败回退。

---

### Phase 4 — 交互增强（约 8–13 人日，可拆多迭代）

| 任务 | 估算 | 设计要点 | 验收 |
|---|---|---|---|
| 4.1 智能粘贴 | 1.5d | 新建 `markdown_live/paste.rs`：选区粘 URL → `[选中文字](url)`；空行图片 URL → `![](url)`；TSV → GFM 表格（复用表格 prettify）；剪贴板 HTML → Markdown 子集转换（h1-6/p/strong/em/code/a/img/ul/ol/li/blockquote/pre/br/简单表格） | 各类粘贴场景单测 + 手工验证（✅ 2026-12-17：`paste.rs` 已落地 URL 选区包裹 / 空行图片 URL / TSV→GFM 表格；GPUI `ClipboardItem` 不暴露 HTML，HTML 转换待平台支持） |
| 4.2 图片拖拽缩放 | 1.5d | 选中图片出现在右侧把手，拖动显示尺寸预览，松手改源为 `<img src width>` 或百分比（依赖 3.4 `<img>` 支持）；右键菜单可设 25/50/75/100%/原始尺寸 | 松开后源文本改写且可撤销；跨主题重渲染正常（✅ 2026-12-18：`image_resize.rs` 纯逻辑 + Markdown 纯图片行改写 `<img>` / HTML `<img>` 属性改写与清尺寸；hover 图片右侧把手 on_drag + 拖拽尺寸胶囊预览 + 松手单步撤销；右键 25/50/75/100%/原始尺寸；md 纯图片行与 HTML `<img>` 均支持，带列表/引用/标题前缀的图片行暂不显示把手） |
| 4.3 全屏图表查看 | — | ❌ 已放弃（2026-12-18 按用户反馈彻底移除按钮/查看器及相关代码，不再实施） | — |
| 4.4 链接/图片路径补全 | 2d | 新建 `suggest.rs`，复用 Slash 弹层定位：`](` 后列文档目录文件相对路径，图片模式只列图片；`#` 调 `HeadingIndex` 列标题写 slug；支持 `/` 分段、模糊匹配、Enter/Tab 上屏、Esc 关闭；带空格路径用 `<...>` 包裹 | 目录枚举/过滤/上屏单测；键盘导航与 IME 不冲突（✅ 2026-12-18：`markdown_live/suggest.rs` 纯逻辑 + 底部补全条 + 链接/图片/锚点三模式 + 模糊打分 + 空格 `<...>` 包裹 + Enter/Tab/Esc/↑↓；单元与 gpui 集成测试覆盖） |
| 4.5 专注模式/打字机模式 | 1d | 基于 2.5 设置：专注模式淡化非当前段/块的文字（透明度变更绘制）；打字机模式滚动使光标行居中（复用滚动补偿逻辑）；命令面板/设置项开关 | 开关切换即时生效；滚动不抖动；退出恢复（✅ 2026-12-18：设置默认值 + 状态条「专注」「打字机」芯片；专注模式非当前行元素 opacity 0.3；打字机模式 `correct_caret_scroll` 以光标行垂直居中为目标滚动） |
| 4.6 标题自动编号 | 1d | 按 `HeadingIndex` 算 `1 / 1.1 / 1.1.1`，显示在标题前缀（虚显，不改源文）；TOC 同步显示；是否显示走设置与命令切换 | 增删标题编号即时重算；标题文本选择/复制不受影响（虚显不占缓冲）（✅ 2026-12-18：`heading_number_map` 层级编号，状态条「编号」+ 设置 `heading_numbers` 控制，标题行与 TOC 卡片显示编号） |
| 4.7 块菜单（MVP） | — | ❌ 已放弃（2026-12-18 按用户反馈彻底删除 `⠿` gutter 把手、块菜单、`block_ops` 及相关状态/浮层，不再实施） | — |
| 4.8 块拖拽 | — | ❌ 随 gutter 把手/块菜单一并放弃（2026-12-18） | — |
| 4.9 配置模板（可选） | 0.5d | 图片粘贴目录/命名模板 `${filename}`/`${date}`（对齐 Winc `config.rs:300-310`） | 设置读写 + 落盘命名验证（✅ 2026-12-18：`markdown.image_name_template` 支持 `${filename}`/`${date}`/`${time}`，非法文件名字符替换为 `-`，空值回退 `image`；`images.rs` 单测覆盖） |

> 4.7/4.8 体量大，建议单独立项评审；若排期紧，先交付 4.1–4.5。

---

### Phase 5 — 架构与长期（持续，穿插进行）

1. **拆分 `view.rs`**（15,176 行）：按职责抽出 `code_card.rs`、`mermaid_card.rs`、`table_ui.rs`、`outline.rs`、`search_ui.rs`、`ime.rs`、`slash_ui.rs`；每次在改对应功能时顺手迁移，不单独做纯搬迁大 PR。
2. **`interactions.rs` 扩展**：拆分为 `enter.rs`、`format.rs`、`slash.rs`、`table_nav.rs`，与 `format.rs`、`paste.rs` 等纯逻辑模块一致保持「纯函数 + 单测」。
3. **增量 plan 不变量测试**：对「编辑 → plan」与「全量重算 plan」做随机化/diff 测试（尤其折叠、虚拟块、锚点索引引入后），防止增量缓存与真实状态漂移。
4. **性能基线**：为 1k/5k/20k 行文档建立 keystroke→plan→render 帧时间基线；只有当模型被证明是瓶颈时再评估 rope/增量文本。
5. **双轨收敛**：旧 `markdown.rs`/`markdown_element.rs`/`markdown_parser.rs` 仅剩 hover 浮层与 `expand_toc` 使用；TOC/链接完成后把 hover 浮层切到复用 live 的行内解析/样式，删除重复实现，消除口径漂移。
6. **文档纪律**：`docs/markdown-showcase.md` 每项功能必须链接到实现位置或测试，改动功能同 PR 更新。

---

## 4. 里程碑与排期建议

| 里程碑 | 内容 | 估算 | 交付价值 |
|---|---|---|---|
| M0 | Phase 0 文档止血 | 0.5d | 对外口径可信 |
| M1 | Phase 1 链接/锚点/wikilink + 脚注 MVP + Enter 补齐 | 4–6d | 消除「点了没反应」类硬伤 |
| M2 | Phase 2 格式体系/快捷键/工具栏 + 代码块 Wrap/行号/语言 + Slash + 设置分节 | 5–7d | 日常写作效率对齐主流 |
| M3 | Phase 3 TOC + front matter + HTML 子集 +（标题折叠） | 4–6d | 内容表达补齐 |
| M4 | Phase 4 公式排版 spike + 实现 | 4–5d | 最大视觉短板修复 |
| M5 | Phase 4 智能粘贴/图片缩放/全屏/路径补全/专注模式 | 7–9d | 体验完整度 |
| M6 | 块菜单（+拖拽单独评估）、架构拆分 | 持续 | 高级编辑与可维护性 |

**关键路径**：`1.2 标题索引` → `1.1 链接锚点`/`3.2 TOC`；`3.1 虚拟块/卡片` → `3.2 TOC`/`3.5 公式`；`3.4 HTML img` → `4.2 图片缩放`。

**先做（投入小收益大）**：1.1/1.2 链接锚点、1.4 Enter 补齐、2.1 格式体系、2.6 Slash、3.2 TOC、0.1 文档止血。
**可后置**：块拖拽、底部脚注聚合、图片缩放、标题编号、配置模板。

---

## 5. 验证与验收策略

- **单测**：纯逻辑新模块（links/format/anchors/math parse/paste/suggest）全覆盖；`interactions.rs` 每个 Enter/Tab 分支。
- **视图测试**：沿用 `markdown_live/view.rs` 内嵌 gpui 测试模式，新增：点击跳转、脚注往返、折叠展开、工具栏、Wrap 切换、TOC 点击、公式回退。
- **回归**：`cargo test` 全量 + `cargo clippy`；手工冒烟按 `docs/markdown-showcase.md` 清单逐项勾。
- **不变量**：
  - 任何隐藏标记的渲染都必须满足「光标移入该行即 `reveal` 原文」。
  - 所有改写源文操作必须一步撤销可恢复，且改写后重新分类符合预期。
  - 解析/渲染失败绝不吞内容、不 panic（公式/HTML/Mermaid 均需回退路径）。
- **安全**：外链统一走 `safe_open`；文件打开路径限制在文档目录/工作区并规范化；HTML 白名单、不执行脚本。

---

## 6. 风险与开放问题

| 风险/问题 | 说明 | 缓解 |
|---|---|---|
| 虚拟块/折叠触及行映射核心 | `PlanGeometry`、hit-test、光标映射、IME 注册都假设缓冲行与展示行一一对应 | 先用块级卡片（方案 A）跑通 TOC/公式；方案 B 单独立设计评审 |
| 行内格式与 reveal 冲突 | 隐藏/添加标记可能破坏字节映射或选区 | 统一用现有 `segs`/`link_at` 映射方式；新增分支必须写「光标进入可编辑原文」测试 |
| 公式排版工作量 | TeX 子集边界容易膨胀 | 限定首版语法白名单，失败回退旧样式；spike 后确认方案 |
| 编辑后折叠/锚点 key 失效 | 行号漂移 | 使用内容型 key（slug/标题文本），每轮 plan 校验清理 |
| 设置结构变更 | 用户配置兼容 | 沿用 `#[serde(default)]` 与 `merge_from` 约定，补序列化测试 |
| Winc 代码参考的许可证 | 方案多处引用 Winc 行为/算法 | 参考实现前确认许可证兼容；优先按行为规格自行实现，不直接拷贝代码 |
| 产品口径 | 分栏预览、多光标/Vim 不在本期 | 立项时确认非目标，避免范围蔓延 |

**待拍板的小决策（不阻塞开工）**

1. Cmd+Shift+X / Cmd+E / Cmd+Shift+H 等快捷键与现有 keymap 的冲突取舍。
2. 脚注最终形态：原地脚注（MVP 长期）还是文末汇总（需虚拟行）。
3. 公式后端：自研 SVG 排版 vs 引入 TeX crate（spike 后决定）。
4. 标题折叠首次交互：光标进入自动展开（建议）还是禁止进入。
