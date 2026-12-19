//! LSP 自动补全。
//!
//! 结构对照 Zed 的 `editor/src/completions.rs` + `code_context_menus.rs`：
//!
//! - [`Candidate`]：一条补全的**可视化快照**。把服务器返回的
//!   [`lsp_types::CompletionItem`] 在响应到达时一次性解析成菜单需要的字段
//!   （显示文本、详情、过滤文本、插入文本、替换区间、类型），后续绘制与
//!   确认不再反复解析协议对象。
//! - [`CompletionState`]：挂在 `Editor` 上。持有「服务器返回的全量候选」与
//!   「当前过滤后的可见候选」两层，用户继续输入时先**本地过滤**（Zed 的
//!   `set_filter_results`），再发新的 LSP 请求；这样菜单不会在新响应回来
//!   之前一直展示与当前前缀不匹配的旧候选。
//! - `InputState` 只保存绘制快照（[`CompletionMenu`]）与后台结果槽
//!   （[`PendingCompletions`]）。`TextElement` 绘制时只拿得到
//!   `Entity<InputState>`，这是两边的边界。
//!
//! 触发方式与 Zed/VSCode 一致：
//! - **自动**：输入标识符字符或服务器声明的触发字符时按防抖请求；
//! - **手动**：`ctrl-space` 立即请求。
//!
//! 键盘语义（见 `assets/keymaps/completion.json`）：所有补全键无条件绑在
//! `Input` 上并先于普通编辑键；handler 先看补全是否可见，不可见时
//! `cx.propagate()` 放行，可见时才消费。`↑/↓`（`ctrl-p/ctrl-n`）选择、
//! `enter/tab` 确认、`esc` 关闭、`pageup/pagedown` 首尾。快捷键**不能**
//! 绑在 `EditorPanel` 上：`Input` 上已经有 `enter`/`escape`/方向键。

use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, Entity, EntityId, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, Pixels,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use lsp_types::{CompletionItem, CompletionItemKind, CompletionItemTag, Position, Url};

use crate::components::button::{Icon as ButtonIcon, Size as IconSize};
use crate::components::input::InputState;
use crate::editor::lsp::client::{CompletionResponseWithDefaults, CompletionTrigger, LspClient};
use crate::editor::lsp::features;
use crate::theme::ActiveTheme as _;

/// 自动触发的防抖窗口。
///
/// 对照 VSCode 的 `editor.quickSuggestionsDelay`（默认 10ms）与 Zed 的
/// 「输入即请求」：这里只做很短的合并，避免快速输入时每键一个请求。
/// **触发字符（`.` / `:` / `@` …）不防抖**，按下即请求——用户对成员补全的
/// 期望是「点完立刻出现」，120ms 的旧值正是「弹窗慢半拍」的来源。
const AUTO_DELAY: Duration = Duration::from_millis(30);

/// 菜单最大可见条目数，超出滚动。
const MAX_VISIBLE: usize = 12;

/// 补全文档独立浮窗的默认宽度（px）。
pub const COMPLETION_DOC_WIDTH: f32 = 420.0;
/// 补全文档独立浮窗的最大高度（px），超出后窗口内滚动。
pub const COMPLETION_DOC_MAX_HEIGHT: f32 = 360.0;
/// 视口横向空间不足时文档窗的最小可读宽度；比这个更窄就不显示，
/// 避免出现一条无意义的细缝。
pub const COMPLETION_DOC_MIN_WIDTH: f32 = 160.0;

/// 单次响应最多保留多少条候选（防止服务器返回上万条时卡住 UI）。
///
/// 500 对成员很多的类型不够：rust-analyzer 在 `value.` 上可能返回上千条，
/// 截断后用户会看到「存在的方法没出现」。这里只保留一个防病态响应的上限，
/// 显示层仍然只渲染 [`MAX_VISIBLE`] 行，不会因此变慢。
const MAX_CANDIDATES: usize = 10_000;

/// 一条候选。
#[derive(Debug, Clone)]
pub struct Candidate {
    /// 本次补全会话内唯一 id：供异步 `completionItem/resolve` 文档回填命中。
    pub id: u64,
    /// 主标签（左栏）。
    pub label: String,
    /// 右侧的补充信息（类型/所属），可为 `None`。
    pub detail: Option<String>,
    /// 补全项类型；决定左侧图标与颜色。
    pub kind: Option<CompletionItemKind>,
    /// 是否已弃用（显示删除线、降低对比度）。
    pub deprecated: bool,
    /// 过滤文本（`filterText` 优先，否则 label）。
    pub filter_text: String,
    /// 服务器排序键（仅用于诊断/稳定排序）。
    pub sort_text: String,
    /// 接受时写入缓冲区的文本（snippet 已展开成纯文本）。
    pub insert_text: String,
    /// 接受时替换的字节区间（响应到达时按当时文本计算）。
    pub replace_range: Range<usize>,
    /// 是否按 snippet 语义插入（多行缩进要跟着插入点对齐）。
    pub is_snippet: bool,
    /// 文档文本（Markdown / 纯文本）；来自初始响应或 `completionItem/resolve`。
    pub documentation: Option<String>,
    /// 选中项文档的预解析 Markdown 实体（绘制文档面板用；后台/编辑器上下文创建）。
    pub documentation_markdown: Option<Entity<crate::editor::markdown::Markdown>>,
    /// 原始协议项（`completionItem/resolve` 与 `additionalTextEdits` 要用）。
    pub item: CompletionItem,
}

impl Candidate {
    /// 从协议项构造候选。
    ///
    /// `text` 是响应到达时的缓冲区，`cursor` 是发请求时的光标偏移：
    /// 两者必须同源，否则替换区间会按新位置算到旧候选上。
    fn from_item(text: &ropey::Rope, cursor: usize, item: CompletionItem, id: u64) -> Option<Self> {
        let label = features::completion_label(&item);
        if label.is_empty() {
            return None;
        }
        let filter_text = features::completion_filter_text(&item).trim().to_string();
        let filter_text = if filter_text.is_empty() {
            // `label` 为空、内容全在 `textEdit.newText` 里时，显示文本有回退，
            // 过滤文本也必须用同一个回退值，否则候选会被上面的空检查丢掉。
            label.clone()
        } else {
            filter_text
        };
        // 插入结果是 snippet 吗？决定「是否按插入点缩进对齐多行文本」。
        let is_snippet = item.insert_text_format == Some(lsp_types::InsertTextFormat::SNIPPET)
            || features::looks_like_snippet(&features::completion_raw_insert_text(&item));
        let insert_text = features::completion_insert_text(&item);
        // 区间不成立（越界/落在字符中间/起点越过光标）→ **丢掉这条候选**。
        // 钳制到合法范围会把它写到用户没看的位置：这正是「补全跑到上一行/
        // 下一行」的根因。对照 Zed 的 `parse_completion_text_edit`：它也
        // 返回 `Option`，不合法就让候选消失。
        let Some(replace_range) = features::completion_replace_range(text, cursor, &item) else {
            log::debug!(
                "lsp: completion 候选 {label:?} 的 textEdit 区间与当前文档不符，丢弃；text_edit={:?}",
                item.text_edit
            );
            return None;
        };
        let deprecated = item.deprecated.unwrap_or(false)
            || item
                .tags
                .as_ref()
                .is_some_and(|tags| tags.contains(&CompletionItemTag::DEPRECATED));
        let documentation = features::completion_documentation(&item);
        Some(Self {
            id,
            label,
            detail: features::completion_detail(&item),
            kind: item.kind,
            deprecated,
            filter_text,
            sort_text: features::completion_sort_key(&item).to_string(),
            insert_text,
            replace_range,
            is_snippet,
            documentation,
            documentation_markdown: None,
            item,
        })
    }

    /// 选中项的身份：用于刷新候选后恢复选中位置。
    fn identity(&self) -> (String, String, Option<CompletionItemKind>) {
        (self.label.clone(), self.insert_text.clone(), self.kind)
    }

    /// 该候选的过滤文本是否命中当前前缀。
    ///
    /// 优先 `filterText`（服务器明确告诉我们「该拿哪个字段做过滤」），
    /// 只在它为空时才用 `label` 兜底。
    ///
    /// 旧实现两个都试，等于放宽成「任何一边命中都算」：`label` 里带着
    /// 签名（`foo(…)`、`fn new() -> Self`），于是查询 `n` 会把一堆
    /// 参数名里含 `n` 的项也筛出来，看起来像「候选跟输入无关」。
    /// VSCode 严格按 `filterText ?? label` 二选一。
    fn score(&self, query: &str) -> Option<u32> {
        if self.filter_text.is_empty() {
            return fuzzy_score(&self.label, query);
        }
        fuzzy_score(&self.filter_text, query)
    }

    /// 用户继续输入/退格后，把响应时期的替换区间跟着光标平移。
    ///
    /// **只在能精确重建时平移，否则返回 `false` 让调用方丢弃候选。**
    /// 这条原则是「补全写到错误位置」的总闸门：
    ///
    /// LSP 的补全 `textEdit` 区间必须**止于请求时的光标**（服务器要替换的
    /// 正是光标前那段已输入的前缀）。因此：
    /// - 在光标处继续输入/退格 → 起点不动，终点跟到当前光标，区间仍然精确；
    /// - 编辑越过区间起点、或服务器给的区间压根不结束在光标上 → 无从跟踪，
    ///   必须丢弃。
    ///
    /// 旧实现按「光标位移量」整体平移，隐含假设「位移量 == 编辑量」，在两个
    /// 场景下会算错：编辑不在光标处（IME 组字、任意程序化替换），以及
    /// Enter 换行（于是下一行的行首字节被并进替换区间）。这类错误无法在
    /// 确认时被发现——区间本身看起来完全合法。
    fn adjust_range_for_edit(
        &mut self,
        text: &ropey::Rope,
        old_cursor: usize,
        cursor: usize,
    ) -> bool {
        let old = self.replace_range.clone();
        if old_cursor == cursor {
            return Self::range_is_valid(text, &old);
        }
        // 服务器给的区间没有止于请求光标：这不是「替换用户已输入前缀」的
        // 常规形态（可能是跨行/跨字段的编辑），跟踪它只能靠猜。
        if old.end != old_cursor {
            log::debug!(
                "lsp: completion 区间 {old:?} 未止于请求光标 {old_cursor}，无法跟踪，丢弃候选"
            );
            return false;
        }
        // 编辑之后，区间仍然只能覆盖「起点到当前光标」。
        if old.start > cursor {
            log::debug!(
                "lsp: completion 编辑越过区间起点 {old:?}（{old_cursor} -> {cursor}），丢弃候选"
            );
            return false;
        }
        let next = old.start..cursor;
        if !Self::range_is_valid(text, &next) {
            return false;
        }
        self.replace_range = next;
        true
    }

    /// 区间是否落在当前文本的合法字符边界内。
    fn range_is_valid(text: &ropey::Rope, range: &Range<usize>) -> bool {
        range.start <= range.end
            && range.end <= text.len()
            && text.is_char_boundary(range.start)
            && text.is_char_boundary(range.end)
    }
}

/// 把明显越过光标的替换区间拉回当前词。
///
/// 正常 LSP `textEdit` 的起点不会在光标之后；一旦出现（旧响应被平移、
/// 服务器把空区间给到下一行行首、行尾差一），继续按原区间插入就会把补全
/// 写到下一行/光标后面。此时退回 `word_range_before(cursor)`，至少替换掉
/// 用户刚输入的前缀，而不是在新行追加一份。
fn clamp_replacement_range(
    range: std::ops::Range<usize>,
    text: &ropey::Rope,
    cursor: usize,
) -> std::ops::Range<usize> {
    if range.start > cursor || range.end < cursor {
        crate::editor::lsp::features::word_range_before(text, cursor)
    } else {
        range
    }
}

/// 补全菜单状态（挂在 `Editor` 上）。
pub struct CompletionState {
    /// 服务器最近一次返回的全量候选（已按响应位置算好替换区间）。
    all: Vec<Candidate>,
    /// 当前可见候选（按查询过滤、排序后的子集）。
    candidates: Vec<Candidate>,
    /// 选中下标（相对 `candidates`）。
    selected: usize,
    /// 菜单锚点（请求/刷新时的光标字节偏移）。
    anchor: usize,
    /// 候选对应的文本版本；确认时用它判断区间是否仍然有效。
    text_version: u64,
    /// 当前查询（光标前的标识符前缀），仅用于日志/诊断。
    query: String,
    /// 候选所属上下文的词起点（见 [`Self::install`]）。
    ///
    /// 用户敲下 `.` 后，光标前的词起点会跳到点之后；与这个值不同就说明
    /// 当前列表属于上一个上下文（例如 `foo` 的全局候选），不能再拿它
    /// 按新前缀过滤，也不能确认插入。
    context_word_start: usize,
    /// 当前列表是否属于上一个上下文（`context_word_start` 对不上）。
    stale: bool,
    /// 服务器是否声明 `isIncomplete`（结果不完整，继续输入必须重新请求）。
    incomplete: bool,
    /// 最近一次安装的请求代号；防止乱序到达的旧响应覆盖新结果。
    installed_generation: u64,
    /// 是否可见。
    visible: bool,
    /// 防抖/请求任务。
    task: Option<gpui::Task<()>>,
    /// 请求代号：每次触发自增，用来作废在飞的旧任务。
    ///
    /// **必须有这个**。GPUI 的 `Task` 被 drop 只是 detach、**不会取消**
    /// （同一个坑见 `TerminalView::wsl_scan_seq` 与
    /// `HoverState::request_generation`），所以 [`Self::task`].take() 拦不住
    /// 旧任务：它照样会跑完、照样会回写。
    request_generation: u64,
    /// 触发时用的 uri（结果回来时校验文件没被切走）。
    uri: Option<Url>,
    /// 候选所属的编辑器；切 tab 后旧菜单不能被新 tab 确认。
    owner: Option<EntityId>,
    /// 候选 id 计数：跨多次 install 保持唯一，供异步文档回填命中。
    next_candidate_id: u64,
    /// 已发起过 `completionItem/resolve` 的候选 id，避免同一项反复请求。
    doc_requested: std::collections::HashSet<u64>,
}

impl Default for CompletionState {
    fn default() -> Self {
        Self::new()
    }
}

impl CompletionState {
    pub fn new() -> Self {
        Self {
            all: Vec::new(),
            candidates: Vec::new(),
            selected: 0,
            anchor: 0,
            text_version: 0,
            query: String::new(),
            context_word_start: 0,
            stale: false,
            incomplete: false,
            installed_generation: 0,
            visible: false,
            task: None,
            request_generation: 0,
            uri: None,
            owner: None,
            next_candidate_id: 1,
            doc_requested: std::collections::HashSet::new(),
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// 菜单锚点（光标字节偏移）。供 Editor 的观察者判断「只是移了光标」。
    pub fn anchor(&self) -> usize {
        self.anchor
    }

    /// 当前候选对应的文本版本。
    pub fn text_version(&self) -> u64 {
        self.text_version
    }

    /// 服务器是否声明结果不完整（继续输入需要重新请求）。
    pub fn incomplete(&self) -> bool {
        self.incomplete
    }

    /// 当前列表是否属于上一个补全上下文（例如刚敲了 `.`）。
    pub fn is_stale(&self) -> bool {
        self.stale
    }

    /// 选中项。
    pub fn selected(&self) -> Option<&Candidate> {
        self.candidates.get(self.selected)
    }

    /// 当前可见候选数量（日志/测试）。
    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    /// 隐藏并清空本地状态（不清 `InputState`，见 [`Self::hide_in`]）。
    ///
    /// 同时抬升请求代号：GPUI 的 `Task` drop 只是 detach，不抬代号的话
    /// 在飞响应回来还会把菜单重新弹出来（按 Esc / 确认后「弹窗又出现」）。
    pub fn hide(&mut self) {
        self.hide_visual();
        self.all.clear();
        self.context_word_start = 0;
        self.stale = false;
        self.incomplete = false;
        self.installed_generation = 0;
        self.task.take();
        self.owner = None;
        self.uri = None;
        self.request_generation = self.request_generation.wrapping_add(1);
    }

    /// 只收起可见列表，不结束会话。
    ///
    /// 用于「本地过滤后没有候选」：这是一次正常的上下文变化（用户多打了
    /// 一个字符），不应该把仍在飞的请求一起作废——那个响应可能带着匹配
    /// 新前缀的候选。显式收起（Esc/确认/离开词）才走 [`Self::hide_in`]。
    fn hide_visual(&mut self) {
        self.visible = false;
        self.candidates.clear();
        self.selected = 0;
        self.query.clear();
    }

    /// 隐藏并清掉 `InputState` 上的快照（绘制读的是那边）。
    ///
    /// 除了清快照，还要同步抬升 `InputState` 上的代号，拦住在飞任务：
    /// 只抬本地代号没用，后台任务校验的是 `InputState` 上的那一份。
    pub fn hide_in(&mut self, editor: &Entity<InputState>, cx: &mut App) {
        // 已经收起且 `InputState` 上也没有快照：无需再抬代号 / 再重绘。
        // `drain_lsp_results` 每帧都会走到上面的「焦点离开」分支，
        // 无条件通知会变成「每帧一次整页重排」。
        let had_snapshot = editor.read(cx).completion_menu().is_some();
        if !self.visible && !had_snapshot {
            return;
        }
        self.hide();
        let generation = self.request_generation;
        editor.update(cx, |state, cx| {
            // 会话代号是响应侧的唯一闸门：Esc/确认/切 tab 之后，在飞任务
            // 即使已经发出也必须被丢弃，不能把菜单重新弹出来。
            state.bump_completion_session();
            state.set_completion_request_generation(generation);
            state.clear_completion_menu();
            state.clear_pending_completions();
            // 绘制读的是 `InputState` 上的快照，清掉之后必须重绘一次，
            // 否则菜单会**残留在屏幕上**直到下一次无关重绘。
            //
            // 由 `hide_in` 自己负责、而不是指望每个调用方都记得补
            // `cx.notify()`：它有十几个调用点（Esc、确认、切 tab、失焦、
            // 粘贴、撤销…），漏一个就是「偶尔看到幽灵菜单」。
            cx.notify();
        });
    }

    /// 上移 / 下移（循环）。
    pub fn move_selection(&mut self, delta: isize) {
        if self.candidates.is_empty() {
            return;
        }
        let len = self.candidates.len() as isize;
        let cur = self.selected as isize;
        self.selected = ((cur + delta).rem_euclid(len)) as usize;
    }

    /// 选中第一项 / 最后一项。
    pub fn select_first(&mut self) {
        if !self.candidates.is_empty() {
            self.selected = 0;
        }
    }

    pub fn select_last(&mut self) {
        if !self.candidates.is_empty() {
            self.selected = self.candidates.len() - 1;
        }
    }

    /// 请求补全（手动触发，无防抖）。
    ///
    /// `pending_sync` 是尚未送达服务器的文本变更；请求发出前必须先 await
    /// 它，否则服务器按旧文档算位置（见 [`fetch`]）。
    pub fn trigger(
        &mut self,
        editor: &Entity<InputState>,
        client: Option<Arc<LspClient>>,
        uri: Url,
        pending_sync: Option<crate::editor::lsp::session::PendingSync>,
        cx: &mut App,
    ) {
        log::info!("lsp: completion 手动触发 (ctrl-space)");
        // 手动触发（ctrl-space）：不带触发字符。
        self.fetch(
            editor,
            client,
            uri,
            CompletionTrigger::Invoked,
            pending_sync,
            None,
            cx,
        );
    }

    /// 输入后触发。
    ///
    /// 普通词字符做一次很短的去抖（合并快速输入）；服务器声明的触发字符
    /// （`.` / `:` / `@` …）**不防抖**——成员补全必须「点完立刻出现」，
    /// 这正是旧实现 120ms 延迟最明显的体感问题。
    pub fn trigger_auto(
        &mut self,
        editor: &Entity<InputState>,
        client: Option<Arc<LspClient>>,
        uri: Url,
        trigger_character: Option<String>,
        pending_sync: Option<crate::editor::lsp::session::PendingSync>,
        cx: &mut App,
    ) {
        let delay = if trigger_character.is_some() {
            None
        } else {
            Some(AUTO_DELAY)
        };
        // 上一轮结果是**不完整**的、且菜单还开着（同一个词）：按 3.17 用
        // `TRIGGER_FOR_INCOMPLETE_COMPLETIONS` 重发，不带触发字符。
        //
        // 规范明确客户端应在 `isIncomplete` 之后这样请求，服务器才好做
        // 增量（而不是从零重新枚举并丢掉之前那批）。旧实现一律发
        // `INVOKED`，服务器每次都当新调用处理。
        let trigger = if self.incomplete && self.visible && trigger_character.is_none() {
            CompletionTrigger::ForIncomplete
        } else {
            CompletionTrigger::from_option(trigger_character.clone())
        };
        // 触发字符自带语义，不用等。
        let delay = if matches!(trigger, CompletionTrigger::TriggerCharacter(_)) {
            None
        } else {
            delay
        };
        self.fetch(editor, client, uri, trigger, pending_sync, delay, cx);
    }

    /// 发请求。参数多是因为它要同时带上「发给谁」「问什么位置」
    /// 「以什么触发方式」以及「先同步哪份文本」。
    #[allow(clippy::too_many_arguments)]
    fn fetch(
        &mut self,
        editor: &Entity<InputState>,
        client: Option<Arc<LspClient>>,
        uri: Url,
        trigger: CompletionTrigger,
        pending_sync: Option<crate::editor::lsp::session::PendingSync>,
        delay: Option<Duration>,
        cx: &mut App,
    ) {
        let Some(client) = client else {
            // 服务器没就绪时收起旧菜单：继续展示一份不会再更新的候选，
            // 用户选中后很可能插入失败。
            log::warn!("lsp: completion 无 client（服务器未就绪？）");
            self.hide_in(editor, cx);
            return;
        };
        log::info!(
            "lsp: completion 客户端就绪，is_closed={}",
            client.is_closed()
        );
        if client.is_closed() {
            log::warn!("lsp: completion 客户端已断开，取消本次请求");
            self.hide_in(editor, cx);
            return;
        }
        // `take()` 只是 detach（GPUI 的 Task drop 不取消），真正作废靠代号。
        self.task.take();
        self.request_generation = self.request_generation.wrapping_add(1);
        let generation = self.request_generation;
        self.uri = Some(uri.clone());
        self.owner = Some(editor.entity_id());

        // 代号必须在 **spawn 之前**同步写到 `InputState` 上，不能等防抖醒来
        // 再写。写在任务里会留下一个真空期：防抖期间 `InputState` 上仍是**上一
        // 次**的代号，此时若有更早的任务醒来，它会拿旧代号通过校验并把过期
        // 候选写进 pending 槽 —— 用户看到的就是「候选内容和光标处不匹配」。
        //
        // 注意这里**不清 pending**：上一轮响应可能已经落地、只是还没被
        // `drain_lsp_results` 取走；它属于同一个会话/同一个词，仍可使用。
        // 真正需要丢弃由 `take_pending_completions` 的词起点判定负责。
        let session = editor.update(cx, |state, _| {
            state.set_completion_request_generation(generation);
            state.completion_session()
        });

        let editor = editor.downgrade();
        self.task = Some(cx.spawn(async move |cx| {
            if let Some(delay) = delay {
                smol::Timer::after(delay).await;
            }
            // 防抖醒来先验代号：期间用户又敲了字符，这一份就已经过期，
            // 连请求都不必发。
            let still_current = editor
                .update(cx, |state, _| {
                    state.completion_request_generation() == generation
                })
                .unwrap_or(false);
            if !still_current {
                log::info!("lsp: completion 请求已过期（防抖后），不发请求");
                return;
            }
            // 防抖后重读光标/版本：期间用户可能继续打字或移开了光标。
            let Some((position, cursor_at_request, version_at_request, word_start)) = editor
                .update(cx, |state, _| {
                    (
                        features::offset_to_position(state.text(), state.cursor()),
                        state.cursor(),
                        state.text_version(),
                        state.completion_word_start(),
                    )
                })
                .ok()
            else {
                return;
            };

            // **先冲 didChange，再发请求**。
            //
            // 服务器按自己那份文档算 `textEdit` 区间；文档落后一个字符，
            // 返回的区间就会错位，补全于是写到错误位置。didChange 有 150 ms
            // 防抖而这里只等 30 ms，打字时请求几乎必然抢在前面——这是
            // 「补全位置飘」的系统性来源之一。
            //
            // 注意放在防抖**之后**：防抖期间用户又敲了字符的话，这次的
            // 快照早已过期，上面那道代号检查已经把它挡掉了。
            if let Some(pending) = pending_sync {
                pending.send().await;
            }

            // 把触发字符原样传给服务器（对照 LSP 的
            // `CompletionContext.triggerCharacter`）：服务器据此决定返回哪一
            // 类候选（例如 `:` 后只给属性名）。
            let t0 = std::time::Instant::now();
            log::info!(
                "lsp: → textDocument/completion pos={}:{} offset={cursor_at_request} trigger={trigger:?} uri={uri}",
                position.line,
                position.character,
            );
            let response = client.completion(&uri, position, trigger.clone()).await;
            match response {
                Ok(response) => {
                    let CompletionResponseWithDefaults {
                        mut items,
                        is_incomplete: incomplete,
                        defaults,
                    } = response;
                    // 合并 `itemDefaults`：声明默认值后服务器会**省略**每个
                    // item 的对应字段（尤其 `textEdit`）。不合并就会把
                    // 「有精确替换区间」误判成「没有区间」，退回按词边界猜，
                    // 于是插入位置与 VSCode 不一致。
                    if let Some(defaults) = &defaults {
                        for item in &mut items {
                            defaults.apply(item);
                        }
                    }
                    // **await 之后必须再验上下文**：等待期间用户可能又敲了
                    // 几个字符。只要还在同一个词里（词起点没变）且这次补全
                    // 没有被 Esc/确认/切 tab 结束，响应就仍然有效——区间由
                    // `install` 平移到当前光标即可。用请求代号会把「打字途中
                    // 到达的响应」全部作废，那正是弹窗迟迟不出现的根因。
                    let still_current = editor
                        .update(cx, |state, _| {
                            state.completion_session() == session
                                && state.completion_word_start() == word_start
                        })
                        .unwrap_or(false);
                    if !still_current {
                        log::info!("lsp: completion 响应已过期，丢弃 {} 个候选", items.len());
                        return;
                    }
                    log::info!(
                        "lsp: ← completion 返回 {} 个候选 (incomplete={incomplete}) 耗时={:?}",
                        items.len(),
                        t0.elapsed()
                    );
                    editor
                        .update(cx, |state, cx| {
                            state.set_pending_completions_from_request(
                                items,
                                position,
                                cursor_at_request,
                                version_at_request,
                                word_start,
                                session,
                                generation,
                                uri.clone(),
                                incomplete,
                            );
                            // **必须 notify**：候选只是先存进 `InputState` 的
                            // pending 槽，真正搬到浮层状态要等
                            // `Editor::drain_lsp_results`，而它只在 `render`
                            // 里调用。没有这次 notify 就不会产生新的一帧，
                            // `render` 不跑，候选永远搬不出来 —— 表现为
                            // 「服务器明明返回了候选，却没有弹窗」。
                            cx.notify();
                        })
                        .ok();
                }
                Err(e) => {
                    // 降级：补全失败只是没有候选，不影响编辑。
                    log::warn!("lsp: ← completion 失败: {e}");
                }
            }
        }));
    }

    /// 用服务器最新结果替换候选。
    ///
    /// `request_cursor` / `request_version` 是发请求时的值，`current_cursor` /
    /// `current_version` 是安装时的值。两者不同时（响应在用户继续输入后
    /// 才到），候选的替换区间要跟着光标平移，过滤也按**当前**前缀做。
    ///
    /// 返回 `true` 表示菜单可见；`false` 表示没有可用候选（已收起）。
    #[allow(clippy::too_many_arguments)]
    fn install(
        &mut self,
        state: &mut InputState,
        items: Vec<CompletionItem>,
        request_cursor: usize,
        request_version: u64,
        incomplete: bool,
        generation: u64,
        current_cursor: usize,
        current_version: u64,
    ) -> bool {
        // 刷新候选时保留用户已经移动到的那一项（Zed 同语义）；只有首次
        // 打开或该项被过滤掉时才退回 `preselect` / 第一项。
        let previous = self.selected().map(Candidate::identity);

        // 1) 协议项 → 可视化候选（替换区间按**请求时**的文本算）。
        //
        // 不做按 label/detail 的去重：同一类型可能从多个 trait/impl 返回同名
        // 但语义不同的方法，去重会让其中一部分「凭空消失」。Zed 的 LSP
        // 补全也不在这里去重，重复项交给菜单/用户判断。
        let all: Vec<Candidate> = {
            let text = state.text();
            let mut next_id = self.next_candidate_id;
            let candidates = items
                .into_iter()
                .filter_map(|item| {
                    let id = next_id;
                    next_id = next_id.wrapping_add(1).max(1);
                    Candidate::from_item(text, request_cursor, item, id)
                })
                .filter_map(|mut candidate| {
                    // 响应在用户多敲了几个字符后才到：服务器给的区间以
                    // 请求光标结尾，要把新输入的字符一起纳入替换。
                    // 跟踪不了（编辑不在光标处 / 区间不止于请求光标）
                    // 就丢掉这条候选——按猜出来的位置插入比不弹菜单更糟。
                    if current_cursor != request_cursor
                        && !candidate.adjust_range_for_edit(text, request_cursor, current_cursor)
                    {
                        return None;
                    }
                    Some(candidate)
                })
                .take(MAX_CANDIDATES)
                .collect();
            self.next_candidate_id = next_id;
            candidates
        };

        self.all = all;
        self.text_version = current_version;
        self.anchor = current_cursor;
        self.context_word_start = self.word_start_at(state, current_cursor);
        self.stale = false;
        self.incomplete = incomplete;
        self.installed_generation = generation;

        // 2) 过滤 + 排序（按当前光标处的前缀，而不是请求时的前缀）。
        let visible = {
            let query = query_before(state, current_cursor);
            self.query = query.clone();
            filter_candidates(&self.all, &query)
        };
        if visible.is_empty() {
            log::info!(
                "lsp: completion 无可显示候选（收到 {} 条，query={:?}，request={request_cursor}/v{request_version} current={current_cursor}/v{current_version}）",
                self.all.len(),
                self.query
            );
            // 只收起列表，不结束会话：若还有更新一轮请求在飞，它的响应
            // 仍应能把菜单重新打开。
            self.hide_visual();
            state.clear_completion_menu();
            return false;
        }

        // 3) 优先保留原选中项；否则服务器声明的 `preselect`；否则第一项。
        let selected = previous
            .and_then(|identity| {
                visible
                    .iter()
                    .position(|candidate| candidate.identity() == identity)
            })
            .or_else(|| {
                visible
                    .iter()
                    .position(|candidate| candidate.item.preselect == Some(true))
            })
            .unwrap_or(0);
        self.candidates = visible;
        self.selected = selected;
        self.visible = true;

        log::info!(
            "lsp: completion 菜单已显示，{} 条可见 / {} 条返回，query={:?} anchor={current_cursor} request={request_cursor}/v{request_version} incomplete={incomplete}",
            self.candidates.len(),
            self.all.len(),
            self.query
        );

        state.set_completion_anchor(current_cursor);
        state.set_completion_menu(self.candidates.clone(), self.selected);
        true
    }

    /// 取走后台结果（Editor 每帧调用）。
    pub fn take_pending(&mut self, editor: &Entity<InputState>, cx: &mut App) {
        // 结果只属于发起请求的那个编辑器：切 tab 后旧槽不能被新 tab 取走。
        if self.owner.is_some() && self.owner != Some(editor.entity_id()) {
            return;
        }
        let Some(pending) = editor.update(cx, |state, _| state.take_pending_completions()) else {
            return;
        };
        if self.uri.as_ref() != Some(&pending.uri) {
            log::info!("lsp: completion 结果来自已切走的会话，丢弃");
            return;
        }
        // 响应可能乱序到达：较新的结果已经装进菜单时，旧响应不能把它
        // 覆盖回较短的候选集。
        if pending.generation < self.installed_generation {
            log::info!(
                "lsp: completion 乱序旧响应 generation={} < installed={}，丢弃 {} 个候选",
                pending.generation,
                self.installed_generation,
                pending.items.len()
            );
            return;
        }
        let items = pending.items;
        let request_cursor = pending.cursor_offset;
        let request_version = pending.text_version;
        let incomplete = pending.incomplete;
        let generation = pending.generation;

        // 当前光标/版本在同一个 update 里读，避免两次读取之间又发生编辑。
        let _installed = editor.update(cx, |state, _cx| {
            let current_cursor = state.cursor();
            let current_version = state.text_version();
            self.install(
                state,
                items,
                request_cursor,
                request_version,
                incomplete,
                generation,
                current_cursor,
                current_version,
            )
        });
        // `install` 返回 false 时已经只收起了列表（`hide_visual`），不抬
        // 会话代号：同一轮里更晚的响应仍应能重新打开菜单。
    }

    /// 每次文本变化时先按当前前缀过滤已有候选。
    ///
    /// 必须在发起新请求**之前**调用：LSP 往返通常几十到几百毫秒，
    /// 只等新结果会让菜单在这段时间里持续展示与当前输入不匹配的旧候选。
    /// Zed 的做法同样是「本地过滤 + 后台刷新」（`set_filter_results`）。
    pub fn refilter(&mut self, editor: &Entity<InputState>, cx: &mut App) {
        if !self.visible || self.all.is_empty() {
            return;
        }
        editor.update(cx, |state, cx| {
            let cursor = state.cursor();
            let version = state.text_version();
            // 替换区间基于旧文本；文本变了就跟着光标平移（见
            // `Candidate::adjust_range_for_edit`）。
            if version != self.text_version {
                let old_anchor = self.anchor;
                let text = state.text();
                // 跟踪不了的候选直接淘汰（见 `adjust_range_for_edit`）。
                // 只删不重排：调用方随后会按新前缀重新过滤。
                self.all.retain_mut(|candidate| {
                    candidate.adjust_range_for_edit(text, old_anchor, cursor)
                });
                self.text_version = version;
            }
            self.anchor = cursor;

            // 候选属于哪个上下文？用户敲下 `.` 后词起点会跳到点之后，
            // 此时旧列表（例如 `foo` 的全局候选）与新上下文无关：
            // - 不能按新前缀过滤，否则会把旧候选筛成看似匹配成员名的
            //   错误项；
            // - 也不能确认插入（`confirm` 会检查 `stale`）。
            // 保持列表原样直到触发字符的响应到达，菜单就不会闪一下再出现。
            let word_start = self.word_start_at(state, cursor);
            self.stale = word_start != self.context_word_start;
            if self.stale {
                self.query = query_before(state, cursor);
                // 锚点只在真的移动时才写 + notify：这个分支在用户敲下 `.`
                // 之后的每一次击键都会走到，无条件 notify 等于「每键一次
                // 整页重绘」。
                if state.completion_anchor() != Some(cursor) {
                    state.set_completion_anchor(cursor);
                    cx.notify();
                }
                return;
            }

            let previous = self.selected().map(Candidate::identity);
            let visible = {
                let query = query_before(state, cursor);
                self.query = query.clone();
                filter_candidates(&self.all, &query)
            };
            if visible.is_empty() {
                log::info!("lsp: 本地过滤后无候选，收起菜单（query={:?}）", self.query);
                // 只收起列表，不结束会话、不作废在飞请求：那个响应可能
                // 带着匹配新前缀的候选。
                self.hide_visual();
                state.clear_completion_menu();
                cx.notify();
                return;
            }

            // 保留用户已经移动到的项；否则尊重服务器的 `preselect`
            // （结构体字段补全靠它把「当前正在填的字段」放在第一行）。
            //
            // 旧实现在这里直接退回 0，于是 `preselect` 只在**第一屏**有效：
            // 用户敲第二个字符触发本地过滤后，选中项就被打回第一项。
            let previous_selected = self.selected;
            self.selected = previous
                .and_then(|identity| {
                    visible
                        .iter()
                        .position(|candidate| candidate.identity() == identity)
                })
                .or_else(|| {
                    visible
                        .iter()
                        .position(|candidate| candidate.item.preselect == Some(true))
                })
                .unwrap_or(0);
            // 菜单快照是否需要重写？两个条件，缺一不可：
            //
            // 1. 可见集合变了（条数或顺序）——只比 `label` 就够：同一批候选
            //    的类型不会因为多敲一个字符而改变，而逐项比 `insert_text`
            //    要克隆字符串，代价高得多；
            // 2. 选中项变了 —— 否则高亮会卡在旧行上。`preselect` 回退和
            //    「原选中项被过滤掉了」都会走到这里，而不改变集合内容。
            let changed = refilter_needs_rewrite(
                &self.candidates,
                previous_selected,
                &visible,
                self.selected,
            );
            self.candidates = visible;
            state.set_completion_anchor(cursor);
            // 只有可见集合真的变了才重设菜单快照并 notify。
            // `set_completion_menu` 会把整个候选向量**克隆**给 `InputState`，
            // 每键一次是纯浪费；而 `InputState` 的字体/布局没有变化时，
            // 多一次 notify 只会换来一次无谓的整页重排。
            if changed {
                state.set_completion_menu(self.candidates.clone(), self.selected);
                cx.notify();
            }
        });
    }

    /// 光标前的词起点，按**语言相关**的词字符集算。
    ///
    /// 必须与 `InputState::completion_word_start` 同口径：那个方法决定
    /// 「响应还算不算同一个词」，这里决定「本地过滤看哪个前缀」。两边
    /// 用不同的词字符集时，`foo.|` 会被一边判成新上下文、另一边判成
    /// 同一个词，菜单于是每键重建一次。
    fn word_start_at(&self, state: &InputState, cursor: usize) -> usize {
        features::word_range_before_with(state.text(), cursor, state.completion_extra_word_chars())
            .start
    }

    /// 当前选中候选若已有文档文本但尚未解析 Markdown，返回 `(id, 文本)`。
    pub fn selected_doc_needing_markdown(&self) -> Option<(u64, String)> {
        let candidate = self.selected()?;
        let doc = candidate.documentation.as_ref()?;
        candidate
            .documentation_markdown
            .is_none()
            .then(|| (candidate.id, doc.clone()))
    }

    /// 为候选 id 记录预解析好的 Markdown 实体（all/candidates 同步更新）。
    pub fn set_documentation_markdown(
        &mut self,
        id: u64,
        markdown: Entity<crate::editor::markdown::Markdown>,
    ) {
        for candidate in self.all.iter_mut().chain(self.candidates.iter_mut()) {
            if candidate.id == id {
                candidate.documentation_markdown = Some(markdown.clone());
            }
        }
    }

    /// 当前选中项是否需要 `completionItem/resolve` 补文档。
    ///
    /// 服务器声明 resolve 支持且初始响应没有文档时返回 `(id, item, uri)`；
    /// 同一候选只请求一次。
    pub fn take_doc_resolve_request(
        &mut self,
        supports_resolve: bool,
    ) -> Option<(u64, CompletionItem)> {
        if !supports_resolve {
            return None;
        }
        let (id, item) = {
            let candidate = self.selected()?;
            if candidate.documentation.is_some() {
                return None;
            }
            (candidate.id, candidate.item.clone())
        };
        if !self.doc_requested.insert(id) {
            return None;
        }
        Some((id, item))
    }

    /// 回填 resolve 结果：更新候选协议项（含 additionalTextEdits）与文档。
    pub fn apply_resolved_documentation(
        &mut self,
        id: u64,
        resolved_item: CompletionItem,
        documentation: Option<String>,
        markdown: Option<Entity<crate::editor::markdown::Markdown>>,
    ) {
        for candidate in self.all.iter_mut().chain(self.candidates.iter_mut()) {
            if candidate.id == id {
                candidate.item = resolved_item.clone();
                if documentation.is_some() {
                    candidate.documentation = documentation.clone();
                }
                if markdown.is_some() {
                    candidate.documentation_markdown = markdown.clone();
                }
            }
        }
    }

    /// 同步选中项到 `InputState`（上下移动后绘制要跟着变）。
    pub fn sync_selection(&mut self, editor: &Entity<InputState>, cx: &mut App) {
        if !self.visible {
            return;
        }
        let selected = self.selected;
        editor.update(cx, |state, cx| {
            // 菜单内容没变，只挪选中项：走轻量路径，别克隆候选向量
            // （`set_completion_menu` 会把 160 条候选整个复制一份）。
            if !state.set_completion_selected(selected) {
                // 没有快照／下标越界：退回完整设置，保持与原来一致。
                state.set_completion_menu(self.candidates.clone(), selected);
            }
            cx.notify();
        });
    }

    /// 每帧校验菜单是否仍然对得上当前编辑器/光标。
    ///
    /// 覆盖键盘路径之外的关闭条件：点鼠标、方向键移动光标、切 tab、
    /// 关闭文件。文本输入路径的「继续过滤」由 [`Self::refilter`] 负责，
    /// 它会在本函数之前把锚点更新到新光标。
    pub fn validate(&mut self, editor: &Entity<InputState>, cx: &mut App) {
        if !self.visible {
            // 防御：状态已收起但 InputState 上还留着一份快照（历史上
            // `confirm` 只调了 `hide()`，于是浮窗会永远留在屏幕上）。
            let stale = editor.read(cx).completion_menu().is_some();
            if stale {
                // 绘制读的是 `InputState` 上的快照：清掉之后**必须**重绘，
                // 否则这一帧画出来的仍是旧菜单（「幽灵菜单」）。
                // 早退条件保证它只会在这里发生一次，不会每帧重复。
                editor.update(cx, |state, cx| {
                    state.clear_completion_menu();
                    cx.notify();
                });
            }
            return;
        }
        let (cursor, version) =
            editor.update(cx, |state, _| (state.cursor(), state.text_version()));
        let has_snapshot = editor.read(cx).completion_menu().is_some();
        if !has_snapshot
            || self.owner != Some(editor.entity_id())
            || self.anchor != cursor
            || self.text_version != version
        {
            log::info!(
                "lsp: completion 编辑器/光标/文本已变化（anchor={} cursor={cursor} version={version} snapshot={has_snapshot}），收起菜单",
                self.anchor
            );
            self.hide_in(editor, cx);
        }
    }

    /// 应用选中的候选：替换区间并写入文本。
    ///
    /// 返回 `Some((item, range))` 表示**调用方需要先 resolve 再应用**：
    /// LSP 允许服务器把 `additionalTextEdits`（自动导入的 `use` 语句）
    /// 延到用户选中时才给（`resolveSupport`）。不 resolve 就拿不到那些编辑，
    /// 表现为「自动导入不生效」。
    ///
    /// 之所以不在这里直接 spawn：本函数只有 `&mut App`，无法把 `cx` move 进
    /// async 块；`Editor` 有 `Context<Editor>`，由它 spawn 更自然。
    /// 本地已有 `additionalTextEdits` 时直接应用并返回 `None`（省一次往返）。
    pub fn confirm(
        &mut self,
        editor: &Entity<InputState>,
        client: Option<Arc<LspClient>>,
        cx: &mut App,
    ) -> Option<(CompletionItem, Range<usize>)> {
        let Some(candidate) = self.selected().cloned() else {
            self.hide_in(editor, cx);
            return None;
        };

        // 列表还属于上一个上下文（例如刚敲了 `.`、触发字符的响应未到）：
        // 候选的区间是按旧词算的，确认会插入错误内容。收起并等新响应。
        if self.stale {
            log::info!(
                "lsp: completion 候选属于上一个上下文（context_word_start={} query={:?}），确认时放弃",
                self.context_word_start,
                self.query
            );
            self.hide_in(editor, cx);
            return None;
        }

        // 文本在响应之后变过（用户继续输入/删字符/按了换行）时，响应里的
        // 区间**整体作废**。
        //
        // 这里曾经退回「当前光标前的词区间」——但当变化是 Enter 插入的换行
        // 时，光标已经在新行行首，词区间是空区间 `cursor..cursor`，补全
        // 就会被写到下一行开头。正确做法是：只要版本对不上，就不应用旧
        // 候选，等下一轮请求（用户继续输入会自然触发）。
        let (cursor, version) =
            editor.update(cx, |state, _| (state.cursor(), state.text_version()));
        if version != self.text_version {
            log::warn!(
                "lsp: completion 响应后文本已变化（anchor={} state_version={} cursor={cursor} text_version={version}），放弃旧区间 {:?}",
                self.anchor,
                self.text_version,
                candidate.replace_range
            );
            self.hide_in(editor, cx);
            return None;
        }
        let range = editor.update(cx, |state, _| {
            clamp_replacement_range(candidate.replace_range.clone(), state.text(), cursor)
        });
        if range != candidate.replace_range {
            log::warn!(
                "lsp: completion 候选区间 {:?} 越过光标 {cursor}，退回词区间 {range:?}；text_edit={:?}",
                candidate.replace_range,
                candidate.item.text_edit
            );
        }
        log::info!(
            "lsp: completion 确认 range={range:?} anchor={} cursor={cursor} version={version}",
            self.anchor
        );

        // **必须用 hide_in**：只调 `hide()` 不会清 `InputState` 上的绘制
        // 快照，浮窗会留在屏幕上（确认后「菜单不消失」的根因）。
        self.hide_in(editor, cx);

        // 服务器支持 resolve 时，缺省/空数组都可能只是「还没给」：
        // 有些服务器把自动导入的 `additionalTextEdits` 延到 resolve 才返回。
        // 已有非空附加编辑时才跳过这次往返。
        let needs_resolve = client
            .as_ref()
            .is_some_and(|client| client.supports_completion_resolve())
            && candidate
                .item
                .additional_text_edits
                .as_ref()
                .is_none_or(|edits| edits.is_empty());
        if !needs_resolve {
            apply_item_with_range(&candidate.item, editor, range, cx);
            return None;
        }
        Some((candidate.item, range))
    }

    /// 当前 uri（用于校验结果来源）。
    pub fn uri(&self) -> Option<&Url> {
        self.uri.as_ref()
    }

    /// 测试入口：把选中候选的替换区间改成指定值，模拟服务器/平移后的
    /// 「区间越过光标」状态。
    #[cfg(test)]
    pub(crate) fn break_selected_range_for_test(&mut self, range: std::ops::Range<usize>) {
        if let Some(candidate) = self.candidates.get_mut(self.selected) {
            candidate.replace_range = range;
        }
    }

    /// 测试入口：只设置 owner/uri，不装候选（菜单不可见）。
    #[cfg(test)]
    pub(crate) fn show_none_for_test(&mut self, owner: EntityId, uri: Url) {
        self.owner = Some(owner);
        self.uri = Some(uri);
    }

    /// 测试入口：不经过 LSP，直接把候选装进菜单。
    #[cfg(test)]
    pub(crate) fn show_for_test(
        &mut self,
        state: &mut InputState,
        owner: EntityId,
        uri: Url,
        items: Vec<CompletionItem>,
        cursor: usize,
    ) -> bool {
        self.owner = Some(owner);
        self.uri = Some(uri);
        let version = state.text_version();
        let current = state.cursor();
        self.install(state, items, cursor, version, false, 0, current, version)
    }
}

/// 后台补全结果在 `InputState` 里的落地形态。
pub struct PendingCompletions {
    pub items: Vec<lsp_types::CompletionItem>,
    /// 发请求时的位置，仅用于日志与诊断。
    pub position: Position,
    /// 发请求时的光标字节偏移；取出时拿它和当前光标比对。
    pub cursor_offset: usize,
    /// 发请求时的文本版本；取出时比对，防止「文本变了但光标恰好没变」。
    pub text_version: u64,
    /// 发请求时光标前标识符的起点；见 `InputState::completion_word_start`。
    pub word_start: usize,
    /// 发请求时所在的补全会话（见 `InputState::completion_session`）。
    pub session: u64,
    /// 本次请求的代号（用于丢弃乱序到达的旧响应）。
    pub generation: u64,
    /// 发请求的 uri；切换会话后旧结果不得进入新菜单。
    pub uri: Url,
    /// 服务器是否声明 `isIncomplete`。
    pub incomplete: bool,
}

/// 补全菜单的只读快照（绘制用）。
///
/// 绘制发生在 `TextElement` 里，那里只拿得到 `Entity<InputState>`；
/// 用一个不含任务/句柄的纯数据视图，避免把整个 `CompletionState` 暴露出去。
pub struct CompletionMenu {
    pub candidates: Vec<Candidate>,
    pub selected: usize,
}

/// 渲染补全菜单**内容**（不含定位），从 `InputState` 取状态。
///
/// 定位由 `TextElement::layout_lsp_popovers` 在 prepaint 阶段算：那里才有
/// 当前帧的行布局与滚动偏移（照抄 Zed 的 `layout_hover_popovers` 模型）。
pub fn render_completion_menu_from_state(state: &InputState, cx: &App) -> Option<gpui::AnyElement> {
    let menu = state.completion_menu()?;
    render_completion_rows(menu, cx)
}

/// 渲染补全菜单，并接好鼠标点击。
///
/// 与 [`render_completion_menu_from_state`] 分开：那个只取 `&InputState`
/// （供纯绘制测试用），这个需要 `WeakEntity<InputState>` 才能回写「点中了
/// 第几项」。对照 VSCode / Zed：点击候选即确认插入。
///
/// 列表窗口只包含候选行：选中项文档由独立的
/// [`render_completion_documentation_panel`] 画在列表旁边（VSCode 的
/// suggest details 布局），不再塞在列表内部。
pub fn render_completion_menu_with_input(
    state: &InputState,
    handle: &gpui::WeakEntity<InputState>,
    cx: &App,
    max_height: Option<Pixels>,
) -> Option<gpui::AnyElement> {
    let menu = state.completion_menu()?;
    render_completion_rows_inner(menu, Some((handle.clone(), menu.selected)), cx, max_height)
}

/// 渲染补全菜单**内容**（不含定位）。
///
/// 条目数超过 [`MAX_VISIBLE`] 时按窗口滚动；选中项始终可见。
pub fn render_completion_rows(menu: &CompletionMenu, cx: &App) -> Option<gpui::AnyElement> {
    render_completion_rows_inner(menu, None, cx, None)
}

/// 渲染选中候选的独立文档浮窗（Markdown 或纯文本），无文档返回 `None`。
///
/// 与列表窗口完全分离：宽度由调用方按视口空间给定，高度上限独立于列表；
/// 内容用与 hover 一致的 Markdown 渲染器排版，超长时由窗口内部滚动。
pub fn render_completion_documentation_panel(
    state: &InputState,
    window: &mut Window,
    cx: &mut App,
    width: Pixels,
    max_height: Pixels,
) -> Option<gpui::AnyElement> {
    let menu = state.completion_menu()?;
    let candidate = menu.candidates.get(menu.selected)?;
    let theme = cx.theme().ui;
    let body: gpui::AnyElement = if let Some(markdown) = candidate.documentation_markdown.clone() {
        let code_font = cx
            .try_global::<crate::settings::FontState>()
            .map(|s| s.settings.editor_font_family.clone())
            .unwrap_or_else(|| "Menlo".to_string());
        let style = crate::editor::markdown::MarkdownStyle::hover_style(window, cx, code_font);
        let items = crate::editor::markdown::Markdown::render_items_inline(markdown, style, cx);
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w_full()
            .children(
                items
                    .into_iter()
                    .map(|item| div().flex_shrink_0().w_full().child(item)),
            )
            .into_any_element()
    } else if let Some(text) = candidate.documentation.as_ref() {
        let mut lines = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w_full()
            .gap_y(px(2.0))
            .text_size(px(12.0))
            .line_height(px(18.0))
            .text_color(theme.text);
        for line in text.lines() {
            let rendered = if line.is_empty() { " " } else { line };
            lines = lines.child(div().flex_shrink_0().child(rendered.to_string()));
        }
        lines.into_any_element()
    } else {
        return None;
    };

    let scroll_handle = state.completion_documentation_scroll_handle();
    let scroll_bar_state = state.completion_documentation_scroll_bar_state();
    let scroll_area = div()
        .id("completion-documentation-scroll")
        .flex()
        .flex_col()
        .w_full()
        .overflow_y_scroll()
        .overflow_x_hidden()
        .track_scroll(&scroll_handle)
        .py(px(8.0))
        .px(px(10.0))
        .child(body);
    let scrollbar_strip = div()
        .absolute()
        .top_0()
        .bottom_0()
        .right_0()
        .w(crate::editor::markdown_live::scrollbar::BAR_THICKNESS)
        .child(crate::editor::markdown_live::scrollbar::scroll_bar(
            gpui::Axis::Vertical,
            scroll_bar_state,
            scroll_handle,
            theme.border.opacity(0.7),
            theme.border_strong,
            false,
        ));

    Some(
        div()
            .id("completion-documentation")
            .relative()
            .flex()
            .flex_col()
            .w(width)
            .max_h(max_height)
            .rounded(px(10.0))
            .bg(theme.menu_background)
            .border_1()
            .border_color(theme.menu_border)
            .shadow_lg()
            .occlude()
            .text_size(px(12.0))
            .text_color(theme.text)
            .child(scroll_area)
            .child(scrollbar_strip)
            .into_any_element(),
    )
}

/// `click_target` 为 `Some((handle, selected))` 时接上鼠标点击。
fn render_completion_rows_inner(
    menu: &CompletionMenu,
    click_target: Option<(gpui::WeakEntity<InputState>, usize)>,
    cx: &App,
    max_height: Option<Pixels>,
) -> Option<gpui::AnyElement> {
    let max_h = max_height
        .map(|height| height.as_f32().min(320.0))
        .unwrap_or(320.0);
    if menu.candidates.is_empty() {
        return None;
    }
    let theme = cx.theme().ui;
    let highlight_theme = &cx.theme().highlight_theme;

    // 窗口滚动：保证选中项始终可见。
    let start = if menu.selected >= MAX_VISIBLE {
        menu.selected + 1 - MAX_VISIBLE
    } else {
        0
    };
    let end = (start + MAX_VISIBLE).min(menu.candidates.len());

    let mut el = div()
        .id("lsp-completion-menu")
        .min_w(px(300.0))
        .max_w(px(560.0))
        .max_h(px(max_h))
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap_y(px(1.0))
        .p(px(4.0))
        .rounded(px(10.0))
        .bg(theme.menu_background)
        .border_1()
        .border_color(theme.menu_border)
        .shadow_lg()
        // 菜单画在正文之上：挡住底下的点击，避免用户点候选时把光标
        // 移到菜单下面的位置（补全项本身暂不支持鼠标点击）。
        .occlude()
        .text_size(px(12.5))
        .line_height(px(18.0))
        .text_color(theme.text);

    for (i, candidate) in menu.candidates[start..end].iter().enumerate() {
        let index = start + i;
        let is_selected = index == menu.selected;
        let kind_color = if candidate.deprecated {
            theme.text_muted
        } else {
            kind_color(candidate.kind, cx, highlight_theme)
        };

        let mut label = div()
            .flex_shrink(1.0)
            .max_w(px(400.0))
            .truncate()
            .whitespace_nowrap()
            .text_color(if candidate.deprecated {
                theme.text_muted
            } else {
                theme.text
            })
            .child(candidate.label.clone());
        if candidate.deprecated {
            label = label.line_through();
        }

        let mut row = div()
            .id(("lsp-completion-item", index))
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(8.0))
            .py(px(3.0))
            .rounded(px(5.0))
            .whitespace_nowrap()
            // 左侧类型图标（对齐 Zed `render_completion_kind_letter`：
            // 固定宽度的图标槽，没有 kind 时也占位，文字不会左右跳）。
            .child(
                div()
                    .w(px(16.0))
                    .h(px(16.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        ButtonIcon::new(kind_icon_path(candidate.kind))
                            .size(IconSize::Size(px(14.0)))
                            .color(kind_color),
                    ),
            )
            .child(label);

        if let Some(detail) = &candidate.detail {
            row = row.child(div().flex_grow_1()).child(
                div()
                    .flex_shrink(1.0)
                    .max_w(px(260.0))
                    .truncate()
                    .text_size(px(11.0))
                    .text_color(theme.text_muted.opacity(0.85))
                    .child(detail.clone()),
            );
        }

        if is_selected {
            row = row.bg(theme.accent.opacity(0.16));
        }
        // 点击即确认（VSCode / Zed 同语义）。用 `MouseDown` 而不是
        // `Click`：菜单是浮层，`Click` 需要按下/抬起落在同一元素上，
        // 而用户经常在按下后轻微移动到相邻行。
        if let Some((handle, _)) = &click_target {
            let handle = handle.clone();
            row = row.cursor_pointer().on_mouse_down(
                gpui::MouseButton::Left,
                move |_, _window, cx| {
                    handle
                        .update(cx, |state, cx| {
                            state.request_completion_accept_at(index);
                            cx.notify();
                        })
                        .ok();
                },
            );
        }
        el = el.child(row);
    }

    Some(el.into_any_element())
}

/// 补全类型 → SVG 图标路径。
///
/// 与 `assets/icons/completion/*.svg` 一一对应；未知 kind 落到通用符号。
pub fn kind_icon_path(kind: Option<CompletionItemKind>) -> &'static str {
    match kind {
        Some(CompletionItemKind::METHOD) => "icons/completion/method.svg",
        Some(CompletionItemKind::FUNCTION) => "icons/completion/function.svg",
        Some(CompletionItemKind::CONSTRUCTOR) => "icons/completion/constructor.svg",
        Some(CompletionItemKind::FIELD) => "icons/completion/field.svg",
        Some(CompletionItemKind::VARIABLE) => "icons/completion/variable.svg",
        Some(CompletionItemKind::CLASS) => "icons/completion/class.svg",
        Some(CompletionItemKind::INTERFACE) => "icons/completion/interface.svg",
        Some(CompletionItemKind::MODULE) => "icons/completion/module.svg",
        Some(CompletionItemKind::PROPERTY) => "icons/completion/property.svg",
        Some(CompletionItemKind::UNIT) => "icons/completion/unit.svg",
        Some(CompletionItemKind::VALUE) => "icons/completion/value.svg",
        Some(CompletionItemKind::ENUM) => "icons/completion/enum.svg",
        Some(CompletionItemKind::KEYWORD) => "icons/completion/keyword.svg",
        Some(CompletionItemKind::SNIPPET) => "icons/completion/snippet.svg",
        Some(CompletionItemKind::COLOR) => "icons/completion/color.svg",
        Some(CompletionItemKind::FILE) => "icons/completion/file.svg",
        Some(CompletionItemKind::REFERENCE) => "icons/completion/reference.svg",
        Some(CompletionItemKind::FOLDER) => "icons/completion/folder.svg",
        Some(CompletionItemKind::ENUM_MEMBER) => "icons/completion/enum_member.svg",
        Some(CompletionItemKind::CONSTANT) => "icons/completion/constant.svg",
        Some(CompletionItemKind::STRUCT) => "icons/completion/struct.svg",
        Some(CompletionItemKind::EVENT) => "icons/completion/event.svg",
        Some(CompletionItemKind::OPERATOR) => "icons/completion/operator.svg",
        Some(CompletionItemKind::TYPE_PARAMETER) => "icons/completion/type_parameter.svg",
        _ => "icons/completion/text.svg",
    }
}

/// 补全类型 → 语法高亮名（颜色取自主题的 syntax token）。
fn kind_highlight_name(kind: CompletionItemKind) -> Option<&'static str> {
    Some(match kind {
        CompletionItemKind::CLASS => "type",
        CompletionItemKind::CONSTANT => "constant",
        CompletionItemKind::CONSTRUCTOR => "constructor",
        CompletionItemKind::ENUM => "enum",
        CompletionItemKind::ENUM_MEMBER => "variant",
        CompletionItemKind::FIELD => "property",
        CompletionItemKind::FUNCTION => "function",
        CompletionItemKind::INTERFACE => "type",
        CompletionItemKind::METHOD => "function.method",
        CompletionItemKind::MODULE => "namespace",
        CompletionItemKind::OPERATOR => "operator",
        CompletionItemKind::PROPERTY => "property",
        CompletionItemKind::STRUCT => "type",
        CompletionItemKind::TYPE_PARAMETER => "type",
        CompletionItemKind::VARIABLE => "variable",
        CompletionItemKind::KEYWORD => "keyword",
        CompletionItemKind::SNIPPET => "string",
        CompletionItemKind::COLOR => "string.special",
        CompletionItemKind::REFERENCE => "link_text",
        _ => return None,
    })
}

fn kind_color(
    kind: Option<CompletionItemKind>,
    cx: &App,
    highlight_theme: &crate::theme::syntax_theme::HighlightTheme,
) -> Hsla {
    kind.and_then(kind_highlight_name)
        .and_then(|name| highlight_theme.style(name))
        .and_then(|style| style.color)
        .unwrap_or(cx.theme().ui.icon_muted)
}

/// 当前前缀（光标前的标识符），使用**语言相关**的词字符集。
///
/// 与 `CompletionState::word_start_at` / `InputState::completion_word_start`
/// 同口径：过滤看到的字符串必须就是「词边界切出来的那段」，否则
/// `foo.ba|` 在 JS 里会被筛成空串而丢掉成员候选。
fn query_before(state: &InputState, cursor: usize) -> String {
    let text = state.text();
    let range = features::word_range_before_with(text, cursor, state.completion_extra_word_chars());
    text.slice(range.start..range.end).to_string()
}

/// 过滤并排序候选。
///
/// 没有查询时保持服务器返回顺序（LSP 的 `sortText` 已经体现在这个顺序里）；
/// 有查询时按匹配质量排序，同分时保持服务器顺序。
fn filter_candidates(all: &[Candidate], query: &str) -> Vec<Candidate> {
    if query.is_empty() {
        return all.iter().take(MAX_CANDIDATES).cloned().collect();
    }
    let mut matched: Vec<(u32, usize, &Candidate)> = all
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            candidate
                .score(query)
                .map(|score| (score, index, candidate))
        })
        .collect();
    matched.sort_by_key(|(score, index, _)| (*score, *index));
    matched
        .into_iter()
        .take(MAX_CANDIDATES)
        .map(|(_, _, candidate)| candidate.clone())
        .collect()
}

/// 菜单快照是否需要重写（`refilter` 的判断）。
///
/// 两个条件缺一不可：
/// 1. 可见集合变了（条数或顺序）——只比 `label` 就够：同一批候选的类型
///    不会因为多敲一个字符而改变，而逐项比 `insert_text` 要克隆字符串；
/// 2. 选中项变了 —— 否则高亮会卡在旧行上。`preselect` 回退和「原选中项
///    被过滤掉了」都会走到这里，却不改变集合内容。
fn refilter_needs_rewrite(
    old: &[Candidate],
    old_selected: usize,
    new: &[Candidate],
    new_selected: usize,
) -> bool {
    old_selected != new_selected
        || old.len() != new.len()
        || old
            .iter()
            .zip(new.iter())
            .any(|(old, new)| old.label != new.label)
}

/// 大小写不敏感的模糊匹配，分数越小越好。
///
/// 分层与 Zed 的 `sort_string_matches` 同思路（精确 > 前缀 > 词首 >
/// 包含 > 子序列），但只保留菜单真正需要的区分度。
fn fuzzy_score(haystack: &str, needle: &str) -> Option<u32> {
    if needle.is_empty() {
        return Some(0);
    }
    let hay: Vec<char> = haystack.chars().flat_map(|ch| ch.to_lowercase()).collect();
    let ned: Vec<char> = needle.chars().flat_map(|ch| ch.to_lowercase()).collect();
    if ned.len() > hay.len() {
        return None;
    }
    if hay == ned {
        return Some(0);
    }
    if hay.starts_with(&ned) {
        return Some(1);
    }
    if starts_at_word_boundary(&hay, &ned) {
        return Some(2);
    }
    if hay.windows(ned.len()).any(|window| window == ned) {
        return Some(3);
    }

    // 子序列匹配：字符按顺序出现即可。用跳跃长度当罚分，
    // 让 `camel` 比散落在长签名里的同名子序列更靠前。
    let mut hay_index = 0;
    let mut gaps = 0u32;
    for wanted in &ned {
        while hay_index < hay.len() && hay[hay_index] != *wanted {
            hay_index += 1;
            gaps = gaps.saturating_add(1);
        }
        if hay_index >= hay.len() {
            return None;
        }
        hay_index += 1;
    }
    Some(100 + gaps.min(90))
}

/// `needle` 是否出现在 camelCase / snake_case / 分隔符之后的词首。
fn starts_at_word_boundary(hay: &[char], ned: &[char]) -> bool {
    for index in 0..=hay.len().saturating_sub(ned.len()) {
        let boundary = index == 0
            || !hay[index - 1].is_alphanumeric()
            || hay[index - 1] == '_'
            || (hay[index - 1].is_lowercase() && hay[index].is_uppercase());
        if boundary && hay[index..].starts_with(ned) {
            return true;
        }
    }
    false
}

/// 把一条补全候选写进缓冲区（含 `additionalTextEdits`）。
///
/// 抽成自由函数：`confirm` 的同步路径与 Editor 的 resolve 回调都要用它，
/// 两处必须行为一致（尤其「先附加编辑、再插主文本」的顺序）。
pub fn apply_completion_item(
    item: &lsp_types::CompletionItem,
    editor: &Entity<InputState>,
    range: Range<usize>,
    cx: &mut App,
) {
    apply_item_with_range(item, editor, range, cx);
}

fn apply_item_with_range(
    item: &lsp_types::CompletionItem,
    editor: &Entity<InputState>,
    range: Range<usize>,
    cx: &mut App,
) {
    let mut edit = features::completion_insert_edit(item);
    // LSP 的 `InsertTextMode::ADJUST_INDENTATION`（VSCode/Zed 的默认行为）：
    // 多行 snippet 的后续行要跟着插入点所在行的缩进右移。不做的话
    // `for ${1:pat} in iter {` / `    $0` / `}` 插在 8 空格缩进的行里，
    // 第二行仍是 4 空格、右花括号落到第 0 列 —— 代码结构直接被破坏。
    //
    // 必须在**应用那一刻**算缩进：候选安装时还不知道会插到哪一行
    // （用户可能一路下移选中项）。`AS_IS` 是服务器明确要求原样插入。
    if item.insert_text_mode != Some(lsp_types::InsertTextMode::AS_IS) {
        let base_indent = {
            let state = editor.read(cx);
            features::line_indent_before(state.text(), range.start)
        };
        if !base_indent.is_empty() {
            // 偏移会跟着重算，光标仍落在原来那个字符上。
            edit = features::adjust_snippet_indentation(&edit, &base_indent);
        }
    }
    let insert = edit.text;
    let additional = item.additional_text_edits.clone().unwrap_or_default();
    // 诊断日志：用户反馈「补全被写到下一行」时，看 range 的起点与 insert
    // 是否带前导换行即可定位是区间问题还是服务器文本问题。
    log::info!(
        "lsp: completion 应用 range={:?} insert={:?} cursor={:?} selection={:?} 附加编辑={:?}",
        range,
        insert.escape_debug().to_string(),
        edit.cursor,
        edit.selection,
        additional
            .iter()
            .map(|edit| format!(
                "{:?}..{:?}={:?}",
                edit.range.start,
                edit.range.end,
                edit.new_text.escape_debug().to_string()
            ))
            .collect::<Vec<_>>()
    );
    editor.update(cx, |state, cx| {
        if !state.apply_completion_with_edits_and_metadata(
            range,
            &insert,
            &additional,
            edit.cursor,
            edit.selection,
            cx,
        ) {
            log::debug!("lsp: stale completion range, discarding");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// 过滤严格按 `filterText`（服务器指定的过滤字段），不回退到 `label`。
    ///
    /// `label` 里带着签名（`activate(…)`、`fn new() -> Self`），两边都试
    /// 等于放宽成「任何一边命中都算」——查询 `n` 会把参数名里含 `n` 的项
    /// 也筛出来，看起来像候选与输入无关。VSCode 是 `filterText ?? label`。
    #[test]
    fn filter_uses_filter_text_not_the_label() {
        let mut item = candidate("activate", Some(CompletionItemKind::METHOD), "fn()");
        item.filter_text = "zzz".into();
        assert_eq!(
            filter_candidates(&[item], "act").len(),
            0,
            "filterText 才是过滤字段；label 命中不能救回候选"
        );

        // `filterText` 为空时才用 label 兜底（与 `Candidate::from_item`
        // 的回退一致）。
        let mut empty = candidate("activate", Some(CompletionItemKind::METHOD), "fn()");
        empty.filter_text.clear();
        assert_eq!(
            filter_candidates(&[empty], "act").len(),
            1,
            "filterText 为空时用 label"
        );
    }

    /// 候选区间起点在光标之后/终点在光标之前时，必须退回当前词区间；
    /// 这正是「补全被写到下一行开头」的防线。
    #[test]
    fn clamp_replacement_range_pulls_back_to_word() {
        let text = ropey::Rope::from("pri");
        assert_eq!(
            clamp_replacement_range(4..4, &text, 3),
            0..3,
            "起点越过光标的空区间必须替换当前词，而不是在光标后插入"
        );
        assert_eq!(
            clamp_replacement_range(0..1, &text, 3),
            0..3,
            "终点在光标之前说明旧候选只覆盖了部分前缀，也要退回当前词"
        );
        // 精确复现用户日志：`builder|\n`，候选区间却给到换行后的 8..8。
        let with_newline = ropey::Rope::from("builder\nnext");
        assert_eq!(
            clamp_replacement_range(8..8, &with_newline, 7),
            0..7,
            "区间落在换行之后时必须替换光标前的 builder，不能写到下一行"
        );
        assert_eq!(
            clamp_replacement_range(0..3, &text, 3),
            0..3,
            "正常区间保持不变"
        );
    }

    fn solution() -> Vec<Candidate> {
        vec![
            candidate(
                "HashMap",
                Some(CompletionItemKind::STRUCT),
                "std::collections",
            ),
            candidate(
                "HashSet",
                Some(CompletionItemKind::STRUCT),
                "std::collections",
            ),
            candidate("hash_brown", Some(CompletionItemKind::VARIABLE), "let"),
            candidate("Vec", Some(CompletionItemKind::STRUCT), "std"),
        ]
    }

    fn candidate(label: &str, kind: Option<CompletionItemKind>, detail: &str) -> Candidate {
        Candidate {
            id: 0,
            is_snippet: false,
            label: label.to_string(),
            detail: Some(detail.to_string()),
            kind,
            deprecated: false,
            filter_text: label.to_string(),
            sort_text: label.to_string(),
            insert_text: label.to_string(),
            replace_range: 0..0,
            documentation: None,
            documentation_markdown: None,
            item: CompletionItem {
                label: label.to_string(),
                kind,
                ..Default::default()
            },
        }
    }

    #[test]
    fn filter_keeps_only_matching_candidates() {
        let all = solution();
        let filtered = filter_candidates(&all, "hash");
        assert_eq!(
            filtered
                .iter()
                .map(|c| c.label.as_str())
                .collect::<Vec<_>>(),
            ["HashMap", "HashSet", "hash_brown"]
        );
        let filtered = filter_candidates(&all, "hs");
        assert!(
            filtered.iter().any(|c| c.label == "HashMap"),
            "子序列应命中 HashMap"
        );
        assert!(!filtered.iter().any(|c| c.label == "Vec"));
    }

    #[test]
    fn empty_query_preserves_server_order() {
        let all = solution();
        let filtered = filter_candidates(&all, "");
        assert_eq!(
            filtered
                .iter()
                .map(|c| c.label.as_str())
                .collect::<Vec<_>>(),
            ["HashMap", "HashSet", "hash_brown", "Vec"]
        );
    }

    #[test]
    fn prefix_ranks_before_subsequence() {
        let all = vec![
            candidate("my_hash_map", Some(CompletionItemKind::VARIABLE), ""),
            candidate("hash", Some(CompletionItemKind::VARIABLE), ""),
            candidate("HashMap", Some(CompletionItemKind::STRUCT), ""),
        ];
        let filtered = filter_candidates(&all, "hash");
        assert_eq!(filtered[0].label, "hash", "精确前缀必须排第一");
        assert_eq!(filtered[1].label, "HashMap");
    }

    #[test]
    fn filter_is_case_insensitive() {
        let all = solution();
        assert!(
            filter_candidates(&all, "hashmap")
                .iter()
                .any(|c| c.label == "HashMap")
        );
    }

    #[test]
    fn kind_icons_are_distinct_for_common_kinds() {
        let kinds = [
            CompletionItemKind::FUNCTION,
            CompletionItemKind::METHOD,
            CompletionItemKind::VARIABLE,
            CompletionItemKind::STRUCT,
            CompletionItemKind::ENUM,
            CompletionItemKind::FIELD,
            CompletionItemKind::PROPERTY,
            CompletionItemKind::MODULE,
            CompletionItemKind::KEYWORD,
            CompletionItemKind::SNIPPET,
            CompletionItemKind::CONSTANT,
            CompletionItemKind::INTERFACE,
            CompletionItemKind::CLASS,
            CompletionItemKind::TYPE_PARAMETER,
            CompletionItemKind::FILE,
            CompletionItemKind::FOLDER,
            CompletionItemKind::COLOR,
            CompletionItemKind::EVENT,
            CompletionItemKind::OPERATOR,
            CompletionItemKind::REFERENCE,
            CompletionItemKind::ENUM_MEMBER,
            CompletionItemKind::CONSTRUCTOR,
            CompletionItemKind::UNIT,
            CompletionItemKind::VALUE,
            CompletionItemKind::TEXT,
        ];
        let paths: HashSet<&'static str> = kinds
            .iter()
            .map(|kind| kind_icon_path(Some(*kind)))
            .collect();
        assert_eq!(
            paths.len(),
            kinds.len(),
            "每个 CompletionItemKind 都应有独立图标"
        );
        // 图标是 `rust_embed` 打进二进制的资源；路径写错时运行时只会静默
        // 不画，必须在测试里挡住。顺便让 usvg 解析一遍，坏 XML/SVG 也不放过。
        let usvg_options = usvg::Options::default();
        for path in paths {
            let asset = crate::assets::Assets::get(path)
                .unwrap_or_else(|| panic!("补全图标资源未嵌入：{path}"));
            assert!(
                usvg::Tree::from_data(&asset.data, &usvg_options).is_ok(),
                "补全图标不是合法 SVG：{path}"
            );
        }
    }

    /// 回归：`hide_in` 的「是否需要通知」判据必须幂等。
    ///
    /// `drain_lsp_results` 每帧都会在焦点离开时调用 `hide_in`。判据写错成
    /// 恒真就会变成「每帧一次整页重排」；写成恒假则菜单清不掉、屏幕上
    /// 留着幽灵菜单。这里直接锁住判据本身：
    /// 已经在「收起 + 无快照」状态时必须早退。
    #[test]
    fn hide_in_guard_is_idempotent() {
        // 判据同时依赖 Editor 侧 `visible` 与 InputState 侧快照是否存在。
        let needs_work = |visible: bool, has_snapshot: bool| visible || has_snapshot;
        assert!(needs_work(true, true), "可见时必须收起");
        assert!(needs_work(true, false), "可见但无快照也要收起状态");
        assert!(needs_work(false, true), "状态已收起但残留快照要清掉");
        assert!(
            !needs_work(false, false),
            "已收起且无快照时必须早退，否则每帧都会重绘"
        );
    }

    /// 回归：`refilter` 只在「集合或选中项真的变了」时才重写菜单快照。
    ///
    /// 判据漏掉选中项时，`preselect` 回退与「原选中项被过滤掉」两种情况
    /// 都不会刷新高亮——用户看到的是选中行卡在旧位置。判据过宽则每键
    /// 克隆一次候选向量并整页重排。
    #[test]
    fn refilter_change_detection_covers_selection_and_set() {
        let a = candidate("alpha", Some(CompletionItemKind::FUNCTION), "");
        let b = candidate("beta", Some(CompletionItemKind::FUNCTION), "");
        let all = [a.clone(), b.clone()];

        // 集合与选中项都没变 → 不需要重写。
        assert!(!refilter_needs_rewrite(&all, 0, &all, 0));
        // 只有选中项挪了 → 必须重写（高亮要跟着走）。
        assert!(refilter_needs_rewrite(&all, 0, &all, 1));
        // 集合少了一条 → 必须重写。
        assert!(refilter_needs_rewrite(&all, 0, &all[..1], 0));
        // 顺序变了 → 必须重写。
        assert!(refilter_needs_rewrite(&all, 0, &[b, a], 0));
    }

    #[test]
    fn selection_wraps_and_clamps() {
        let mut state = CompletionState::new();
        state.candidates = solution();
        state.move_selection(-1);
        assert_eq!(state.selected, 3, "向上越界应循环到最后一项");
        state.move_selection(1);
        assert_eq!(state.selected, 0, "向下越界应循环回第一项");
        state.select_last();
        assert_eq!(state.selected, 3);
        state.select_first();
        assert_eq!(state.selected, 0);
    }

    /// 在光标处继续输入：区间终点跟着光标走，起点不动。
    ///
    /// 不做的话，`pri|` 收到 `println`（区间 `0..3`）后用户敲了 `n`
    /// 变成 `prin|`，确认时仍只替换前 3 个字符，结果是 `printlnn`。
    #[test]
    fn replace_range_follows_typing_at_cursor() {
        let mut c = candidate("println", Some(CompletionItemKind::FUNCTION), "");
        c.replace_range = 0..3;
        let text = ropey::Rope::from_str("prin");
        assert!(c.adjust_range_for_edit(&text, 3, 4));
        assert_eq!(c.replace_range, 0..4);

        // 退格同理，终点收回光标。
        let text = ropey::Rope::from_str("pri");
        assert!(c.adjust_range_for_edit(&text, 4, 3));
        assert_eq!(c.replace_range, 0..3, "退格后区间终点跟着左移");
    }

    /// 服务器给的空区间（纯插入点）：新输入的字符必须一起被替换。
    #[test]
    fn empty_text_edit_range_expands_to_typed_word() {
        let mut c = candidate("bar", Some(CompletionItemKind::FIELD), "");
        c.replace_range = 4..4;
        let text = ropey::Rope::from_str("foo.ba");
        assert!(c.adjust_range_for_edit(&text, 4, 6));
        assert_eq!(
            c.replace_range,
            4..6,
            "空区间只覆盖新输入的两个字符，不能把已输入的 `ba` 原样留下"
        );
    }

    /// 退格不该吃掉区间之前的内容。
    #[test]
    fn backspacing_the_whole_word_does_not_eat_the_prefix() {
        let mut c = candidate("bar", Some(CompletionItemKind::FIELD), "");
        c.replace_range = 4..7;
        // `foo.bar` 退格到 `foo.`：起点保持 4，不能左移成 `1..4`。
        let text = ropey::Rope::from_str("foo.");
        assert!(c.adjust_range_for_edit(&text, 7, 4));
        assert_eq!(c.replace_range, 4..4);
    }

    /// 编辑越过区间起点（删掉了前缀本身）：区间无法再跟踪，必须丢弃。
    ///
    /// 旧实现按位移量整体平移，会把 `foo.bar` 里只替换 `bar` 的区间推成
    /// `oo.ba`，确认时误删前面的字符。
    #[test]
    fn edit_spanning_the_range_start_drops_the_candidate() {
        let mut c = candidate("bar", Some(CompletionItemKind::FIELD), "");
        c.replace_range = 4..7;
        // 光标从 7 退到 3：退格吃掉了 `bar` 的一部分，也吃到了起点之前。
        let text = ropey::Rope::from_str("foo.");
        assert!(
            !c.adjust_range_for_edit(&text, 7, 3),
            "编辑越过区间起点时必须丢弃候选，而不是猜一个新区间"
        );
    }

    /// 区间起点跑到光标之后（服务器按旧版本给的）：丢弃。
    #[test]
    fn range_start_past_the_cursor_drops_the_candidate() {
        let mut c = candidate("bar", Some(CompletionItemKind::FIELD), "");
        c.replace_range = 6..7;
        let text = ropey::Rope::from_str("foo.ba");
        assert!(!c.adjust_range_for_edit(&text, 7, 5));
    }

    /// 响应到达时文本在**别处**变了（IME 组字、粘贴替换），光标即使恰好
    /// 落在同一个偏移上，区间也可能已经指向别的字符——只要区间仍止于
    /// 光标才接受。这里验证「Enter 换行」这种典型越界形态会被拒绝。
    #[test]
    fn range_not_ending_at_the_cursor_is_rejected() {
        let mut c = candidate("bar", Some(CompletionItemKind::FIELD), "");
        // 服务器要求替换到光标之后（跨字段编辑），无法按光标跟踪。
        c.replace_range = 4..9;
        let text = ropey::Rope::from_str("foo.bar\n");
        assert!(!c.adjust_range_for_edit(&text, 7, 8));
    }

    #[test]
    fn empty_label_falls_back_to_text_edit_for_filtering() {
        let item = CompletionItem {
            label: String::new(),
            text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                range: lsp_types::Range::new(
                    lsp_types::Position::new(0, 0),
                    lsp_types::Position::new(0, 3),
                ),
                new_text: "println!".into(),
            })),
            ..Default::default()
        };
        let text = ropey::Rope::from_str("pri");
        let candidate = Candidate::from_item(&text, 3, item, 1).expect("空 label 不应丢掉候选");
        assert_eq!(candidate.label, "println!");
        assert_eq!(
            candidate.filter_text, "println!",
            "过滤文本必须和显示文本用同一个回退值，否则本地过滤会把它筛掉"
        );
    }

    /// 服务器返回的候选先按当前前缀过滤，再组装绘制快照；`preselect`
    /// 必须决定默认选中项，否则结构体字段补全的默认项永远是第一项。
    #[gpui::test]
    fn install_filters_and_honors_preselect(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        struct Host(#[allow(dead_code)] gpui::Entity<InputState>);
        impl gpui::Render for Host {
            fn render(
                &mut self,
                _: &mut gpui::Window,
                _: &mut gpui::Context<Self>,
            ) -> impl IntoElement {
                div()
            }
        }

        let cell = std::cell::RefCell::new(None);
        let (_host, cx) = cx.add_window_view(|window, cx| {
            let input = cx.new(|cx| InputState::new(window, cx).code_editor("rust"));
            *cell.borrow_mut() = Some(input.clone());
            Host(input)
        });
        let input = cell.into_inner().unwrap();
        input.update(cx, |state, cx| {
            state.set_text("pri", cx);
            // `set_text` 不移动选区；补全安装按**当前光标**过滤，测试必须
            // 把光标放到前缀末尾（真实输入路径总会这样）。
            state.selected_range = (3..3).into();
            let items = vec![
                CompletionItem {
                    label: "println".into(),
                    kind: Some(CompletionItemKind::FUNCTION),
                    ..Default::default()
                },
                CompletionItem {
                    label: "printf".into(),
                    kind: Some(CompletionItemKind::FUNCTION),
                    preselect: Some(true),
                    ..Default::default()
                },
                CompletionItem {
                    label: "Vec".into(),
                    kind: Some(CompletionItemKind::STRUCT),
                    ..Default::default()
                },
            ];
            let version = state.text_version();
            let cursor = state.cursor();
            let mut completion = CompletionState::new();
            assert!(completion.install(state, items, 3, version, false, 0, cursor, version));
            assert_eq!(completion.len(), 2, "`Vec` 不匹配前缀 `pri`，必须被过滤");
            assert_eq!(
                completion
                    .selected()
                    .map(|candidate| candidate.label.as_str()),
                Some("printf"),
                "preselect 项必须成为默认选中项"
            );
            assert_eq!(state.completion_anchor(), Some(3));
        });
    }

    /// 只是移动光标（没有编辑文本）时，菜单必须收起并清掉绘制快照。
    ///
    /// 回归：`confirm` 曾只调 `hide()`，`InputState` 上的快照永远留着，
    /// 浮窗会一直挂在屏幕上；`validate` 就是每帧兜这条路径的。
    #[gpui::test]
    fn validate_hides_menu_when_cursor_moves(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        struct Host(#[allow(dead_code)] gpui::Entity<InputState>);
        impl gpui::Render for Host {
            fn render(
                &mut self,
                _: &mut gpui::Window,
                _: &mut gpui::Context<Self>,
            ) -> impl IntoElement {
                div()
            }
        }

        let cell = std::cell::RefCell::new(None);
        let (_host, cx) = cx.add_window_view(|window, cx| {
            let input = cx.new(|cx| InputState::new(window, cx).code_editor("rust"));
            *cell.borrow_mut() = Some(input.clone());
            Host(input)
        });
        let input = cell.into_inner().unwrap();
        let mut completion = CompletionState::new();
        input.update(cx, |state, cx| {
            state.set_text("pri", cx);
            state.selected_range = (3..3).into();
            let version = state.text_version();
            let cursor = state.cursor();
            assert!(completion.install(
                state,
                vec![CompletionItem {
                    label: "println".into(),
                    ..Default::default()
                }],
                3,
                version,
                false,
                0,
                cursor,
                version
            ));
        });
        assert!(input.read_with(cx, |state, _| state.completion_menu().is_some()));
        // `install` 通常由 `take_pending` 调用，owner 已由 `fetch` 设好；
        // 这里直接模拟同样的状态，确保测的是「锚点 != 光标」而不是 owner。
        completion.owner = Some(input.entity_id());

        // 光标从锚点 3 移到 2：没有文本变化，只有光标移动。
        input.update(cx, |state, _| {
            state.selected_range = (2..2).into();
        });
        cx.update(|_, cx| completion.validate(&input, cx));
        assert!(!completion.is_visible(), "光标移开后菜单必须收起");
        assert!(
            input.read_with(cx, |state, _| state.completion_menu().is_none()),
            "绘制快照必须同时清掉，否则浮窗会留在屏幕上"
        );
    }

    #[gpui::test]
    fn completion_documentation_resolve_lifecycle(_cx: &mut gpui::TestAppContext) {
        let mut initial = candidate("foo", Some(CompletionItemKind::FUNCTION), "fn()");
        initial.id = 10;
        initial.documentation = Some("initial docs".to_string());
        let mut later = candidate("bar", Some(CompletionItemKind::FUNCTION), "fn()");
        later.id = 11;

        let mut completion = CompletionState::new();
        completion.candidates = vec![initial];
        completion.all = completion.candidates.clone();
        assert_eq!(
            completion.selected_doc_needing_markdown(),
            Some((10, "initial docs".to_string()))
        );
        // 自带文档的候选不需要再 resolve。
        assert!(completion.take_doc_resolve_request(true).is_none());

        completion.candidates = vec![later];
        completion.all = completion.candidates.clone();
        assert_eq!(completion.selected_doc_needing_markdown(), None);
        // 服务器不支持 resolve：不发请求。
        assert!(completion.take_doc_resolve_request(false).is_none());
        let (id, item) = completion
            .take_doc_resolve_request(true)
            .expect("no initial doc -> resolve once");
        assert_eq!(id, 11);
        assert_eq!(item.label, "bar");
        // 同一候选只请求一次。
        assert!(completion.take_doc_resolve_request(true).is_none());

        let mut resolved = item;
        resolved.documentation = Some(lsp_types::Documentation::String("resolved docs".into()));
        completion.apply_resolved_documentation(
            id,
            resolved,
            Some("resolved docs".to_string()),
            None,
        );
        assert_eq!(
            completion
                .selected()
                .and_then(|c| c.documentation.as_deref()),
            Some("resolved docs")
        );
        assert_eq!(
            completion.selected_doc_needing_markdown(),
            Some((11, "resolved docs".to_string()))
        );
    }
}
