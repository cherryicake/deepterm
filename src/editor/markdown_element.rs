use std::ops::Range;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, ClipboardItem, Div, EdgesRefinement, Entity, IntoElement, Length,
    ParentElement, SharedString, Stateful, StyleRefinement, Styled, StyledText, TextRun,
    TextStyleRefinement, div, px, svg,
};

use super::markdown_selectable::SelectableText;
use crate::assets::Icon;
use crate::theme::ActiveTheme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CalloutKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl CalloutKind {
    fn from_marker(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "[!NOTE]" => Some(Self::Note),
            "[!TIP]" => Some(Self::Tip),
            "[!IMPORTANT]" => Some(Self::Important),
            "[!WARNING]" => Some(Self::Warning),
            "[!CAUTION]" => Some(Self::Caution),
            _ => None,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Note => "NOTE",
            Self::Tip => "TIP",
            Self::Important => "IMPORTANT",
            Self::Warning => "WARNING",
            Self::Caution => "CAUTION",
        }
    }

    fn accent_color(&self, cx: &gpui::App) -> gpui::Hsla {
        let ui = &cx.theme().ui;
        match self {
            Self::Note => ui.accent,
            Self::Tip => ui.success,
            Self::Important => gpui::rgb(0x8250DF).into(), // purple
            Self::Warning => ui.warning,
            Self::Caution => ui.error,
        }
    }

    fn bg_color(&self, cx: &gpui::App) -> gpui::Hsla {
        self.accent_color(cx)
            .opacity(if cx.theme().appearance.is_dark() {
                0.18
            } else {
                0.13
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CalloutState {
    Pending,
    NotCallout,
    Kind(CalloutKind),
}

#[derive(Clone, Debug)]
struct ImageState {
    url: String,
    alt: String,
    runs: Vec<TextRun>,
}

use super::markdown::{HighlightCache, Markdown, MarkdownStyle, highlight_code_runs, list_bullet};
use super::markdown_parser::{ColumnAlign, MarkdownEvent, MarkdownTag, MarkdownTagEnd};

pub enum AnyDiv {
    Div(Div),
    Stateful(Stateful<Div>),
}

impl From<Div> for AnyDiv {
    fn from(value: Div) -> Self {
        Self::Div(value)
    }
}

impl From<Stateful<Div>> for AnyDiv {
    fn from(value: Stateful<Div>) -> Self {
        Self::Stateful(value)
    }
}

impl Styled for AnyDiv {
    fn style(&mut self) -> &mut StyleRefinement {
        match self {
            Self::Div(div) => div.style(),
            Self::Stateful(div) => div.style(),
        }
    }
}

impl ParentElement for AnyDiv {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        match self {
            Self::Div(div) => div.extend(elements),
            Self::Stateful(div) => div.extend(elements),
        }
    }
}

struct DivStackEntry {
    div: AnyDiv,
    children: Vec<AnyElement>,
}

impl DivStackEntry {
    fn new(div: impl Into<AnyDiv>) -> Self {
        Self {
            div: div.into(),
            children: Vec::new(),
        }
    }

    fn push_child(&mut self, child: AnyElement) {
        self.children.push(child);
    }
}

#[derive(Clone, Default)]
struct PendingLine {
    text: String,
    runs: Vec<TextRun>,
}

struct TableState {
    alignments: Vec<ColumnAlign>,
    /// 每个单元格保留文本与样式 runs（加粗/斜体等），渲染时逐格重建 StyledText。
    rows: Vec<Vec<PendingLine>>,
    current_row: Vec<PendingLine>,
}

struct LinkState {
    url: String,
    text: String,
    runs: Vec<TextRun>,
}

pub struct MarkdownElementBuilder {
    style: MarkdownStyle,
    div_stack: Vec<DivStackEntry>,
    pending_line: PendingLine,
    text_style_stack: Vec<TextStyleRefinement>,
    code_block_language: Vec<Option<String>>,
    code_block_content: Vec<String>,
    code_block_ids: Vec<usize>,
    list_stack: Vec<Option<u64>>,
    table: TableState,
    blockquote_depth: usize,
    heading_level: u8,
    pending_task: Option<(bool, Range<usize>)>,
    link_state: Option<LinkState>,
    image_state: Option<ImageState>,
    blockquote_callouts: Vec<CalloutState>,
    task_done_stack: Vec<bool>,
    copied_code_blocks: std::collections::HashSet<usize>,
    markdown: Entity<Markdown>,
    highlight_cache: HighlightCache,
    item_ix: usize,
    fragment_counter: usize,
    pending_fragments: Vec<(usize, String)>,
    /// 文档级图片缓存（后台加载 + 按解析后身份缓存位图）。
    image_cache: Entity<crate::editor::md_image::ImageCache>,
    /// 相对图片引用的查找上下文（文档目录 + 项目根兜底）。
    image_ctx: crate::editor::md_image::ImageContext,
}

impl MarkdownElementBuilder {
    pub(crate) fn new_with_item(
        style: MarkdownStyle,
        copied_code_blocks: std::collections::HashSet<usize>,
        markdown: Entity<Markdown>,
        highlight_cache: HighlightCache,
        item_ix: usize,
        image_cache: Entity<crate::editor::md_image::ImageCache>,
        image_ctx: crate::editor::md_image::ImageContext,
    ) -> Self {
        let mut base_div = div();
        base_div.style().refine(&style.container_style);
        Self {
            style,
            div_stack: vec![DivStackEntry::new(base_div)],
            pending_line: PendingLine::default(),
            text_style_stack: Vec::new(),
            code_block_language: Vec::new(),
            code_block_content: Vec::new(),
            code_block_ids: Vec::new(),
            list_stack: Vec::new(),
            table: TableState {
                alignments: Vec::new(),
                rows: Vec::new(),
                current_row: Vec::new(),
            },
            blockquote_depth: 0,
            heading_level: 0,
            pending_task: None,
            link_state: None,
            image_state: None,
            blockquote_callouts: Vec::new(),
            task_done_stack: Vec::new(),
            copied_code_blocks,
            markdown,
            highlight_cache,
            item_ix,
            fragment_counter: 0,
            pending_fragments: Vec::new(),
            image_cache,
            image_ctx,
        }
    }

    pub fn build(
        mut self,
        events: &[(Range<usize>, MarkdownEvent)],
        cx: &mut gpui::App,
    ) -> Vec<AnyElement> {
        let markdown_end = events.last().map(|(r, _)| r.end).unwrap_or(0);
        for (range, event) in events {
            self.process_event(range.clone(), event.clone(), markdown_end, cx);
        }
        self.flush_text();
        while self.div_stack.len() > 1 {
            self.pop_div();
        }
        for (id, text) in std::mem::take(&mut self.pending_fragments) {
            self.markdown.read(cx).register_fragment(id, text);
        }
        self.div_stack
            .pop()
            .map(|entry| entry.children)
            .unwrap_or_default()
    }

    fn process_event(
        &mut self,
        range: Range<usize>,
        event: MarkdownEvent,
        markdown_end: usize,
        cx: &mut gpui::App,
    ) {
        match event {
            MarkdownEvent::Start(tag) => match tag {
                MarkdownTag::Paragraph => {
                    // 段落：flex_wrap 保留行内混排。
                    // 段间距与行高来自样式（见 `MarkdownStyle::paragraph_spacing`
                    // / `paragraph_line_height`），不再硬编码 —— 阅读版式与
                    // hover 卡片要用同一套渲染器表达不同疏密。
                    self.push_div(
                        div()
                            .w_full()
                            .flex()
                            .flex_wrap()
                            .my(self.style.paragraph_spacing)
                            .line_height(self.style.paragraph_line_height_value()),
                        &range,
                        markdown_end,
                    );
                    if self.blockquote_depth > 0 {
                        self.push_text_style(self.style.block_quote.clone());
                    }
                }
                MarkdownTag::Heading(level) => {
                    self.heading_level = level;
                    // 标题：逐级递减边距，收紧行高，H1/H2 带分割线
                    let mut heading = match level {
                        1 => div().mt_8().mb_4().pb_2(),
                        2 => div().mt_7().mb_3().pb_2(),
                        3 => div().mt_6().mb_3(),
                        4 => div().mt_6().mb_2(),
                        _ => div().mt_4().mb_2(),
                    };
                    heading = heading
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_start()
                        .group("heading");
                    heading.style().refine(&self.style.heading);
                    if let Some(refinement) = self
                        .style
                        .heading_level_styles
                        .get(level as usize - 1)
                        .cloned()
                        .flatten()
                    {
                        heading.style().refine(&StyleRefinement {
                            text: refinement,
                            ..Default::default()
                        });
                    }
                    if level <= 2
                        && let Some(color) = self.style.heading_border_color
                    {
                        heading = heading.border_b_1().border_color(color);
                    }
                    self.push_div(heading, &range, markdown_end);
                }
                MarkdownTag::CodeBlock(info) => {
                    self.code_block_language.push(if info.language.is_empty() {
                        None
                    } else {
                        Some(info.language.clone())
                    });
                    self.code_block_content.push(String::new());
                    let code_block_id = range.start;
                    self.code_block_ids.push(code_block_id);
                    let has_language = self
                        .code_block_language
                        .last()
                        .and_then(|l| l.as_ref())
                        .is_some();
                    let mut outer = div()
                        .group("code-block")
                        // 测试探针：代码块卡片本体（hover 样式下也应存在，
                        // 只是没有 chrome）。
                        .debug_selector(|| "md-code-block".into())
                        .relative()
                        .w_full()
                        .rounded(px(8.0))
                        .overflow_hidden();
                    outer.style().refine(&self.style.code_block);
                    self.push_div(outer, &range, markdown_end);
                    // 代码块默认**不换行**（长签名横向滚动，与 Zed 一致），
                    // 但**尊重样式自己的设置**：hover 卡片只有 520~680px 宽，
                    // 又没有可见的横向滚动条，不换行就等于「长内容渲染不出来」。
                    //
                    // 所以判据是 `style.code_block.text.white_space`：live 编辑器的
                    // `MarkdownStyle::themed` 不设这一项（保持 Nowrap，行为不变），
                    // 而 `hover_style` 显式设成 `Normal` 来要求换行。
                    //
                    // 此前这里是无条件 `Nowrap`，把样式里给的设置直接丢掉了。
                    let wrap =
                        self.style.code_block.text.white_space == Some(gpui::WhiteSpace::Normal);
                    let mut inner = div().id(format!("code-inner-{}", code_block_id));
                    // 换行时不能留 `overflow_x_scroll`：不换行才有横向内容，
                    // 留着它会让 GPUI 把超宽内容当可滚动区，鼠标一进去就变成
                    // 横滚而不是纵滚。
                    inner = if wrap {
                        inner.overflow_hidden()
                    } else {
                        inner.overflow_x_scroll()
                    };
                    // 语言徽章会占住卡片顶部，给内容留出 24px 的顶距；没有
                    // chrome（hover 浮层）时内容直接从顶部开始。
                    if has_language && self.style.code_block_chrome {
                        inner = inner.pt(px(24.0));
                    }
                    self.push_div(inner, &range, markdown_end);
                    let mut code_text_style = self.style.code_block.text.clone();
                    if !wrap {
                        code_text_style.white_space = Some(gpui::WhiteSpace::Nowrap);
                    }
                    self.push_text_style(code_text_style);
                }
                MarkdownTag::List(start) => {
                    self.list_stack.push(start);
                    // 列表：每级 24px 缩进
                    self.push_div(div().pl_6().my_2(), &range, markdown_end);
                }
                MarkdownTag::Item => {
                    self.push_div(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap_1()
                            .w_full()
                            .mb(self.style.paragraph_spacing / 2.0)
                            .line_height(self.style.paragraph_line_height_value()),
                        &range,
                        markdown_end,
                    );
                    let task_info = self.pending_task.clone();
                    let (bullet, is_task, is_checked) = match task_info {
                        Some((checked, _)) => (
                            if checked {
                                "☑".to_string()
                            } else {
                                "☐".to_string()
                            },
                            true,
                            checked,
                        ),
                        None => {
                            // 有序列表：先读当前编号再自增。`last_mut` 已经拿到
                            // `&mut Option<usize>`，无需再 `unwrap` 一次。
                            if let Some(Some(last)) = self.list_stack.last_mut() {
                                let s = format!("{}.", *last);
                                *last += 1;
                                (s, false, false)
                            } else {
                                ("•".to_string(), false, false)
                            }
                        }
                    };
                    self.pending_task = None;
                    // 记录该项是否为已完成任务，用于 Item 结束时弹出删除线样式
                    self.task_done_stack.push(is_checked);
                    if is_checked {
                        self.push_text_style(TextStyleRefinement {
                            color: Some(cx.theme().ui.text_muted),
                            strikethrough: Some(gpui::StrikethroughStyle {
                                thickness: px(1.),
                                color: Some(cx.theme().ui.text_muted.opacity(0.6)),
                            }),
                            ..Default::default()
                        });
                    }
                    let bullet_el: AnyDiv = if is_task {
                        let checkbox = if is_checked {
                            div()
                                .size(px(16.))
                                .rounded(px(4.))
                                .debug_selector(|| "md-list-task-box".to_string())
                                .bg(cx.theme().ui.success)
                                .border_1()
                                .border_color(cx.theme().ui.success)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    svg()
                                        .size(px(10.))
                                        .text_color(gpui::white())
                                        .path(Icon::Check.path()),
                                )
                                .into_any_element()
                        } else {
                            div()
                                .size(px(16.))
                                .rounded(px(4.))
                                .debug_selector(|| "md-list-task-box".to_string())
                                .border_1()
                                .border_color(cx.theme().ui.text_muted.opacity(0.35))
                                .bg(gpui::transparent_black())
                                .into_any_element()
                        };
                        div()
                            .w(px(22.))
                            .h(self.style.paragraph_line_height_px)
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .debug_selector(|| "md-list-task-gutter".to_string())
                            .child(checkbox)
                            .into()
                    } else if bullet == "•" {
                        list_bullet(
                            self.style.paragraph_line_height_px,
                            self.style.base_font_size_px,
                            cx.theme().ui.accent,
                        )
                        .into()
                    } else {
                        // 有序列表数字：右对齐，缩短与正文距离
                        div()
                            .w(px(24.))
                            .flex()
                            .justify_end()
                            .flex_shrink_0()
                            .text_size(px(14.))
                            .font_weight(gpui::FontWeight(500.))
                            .pr(px(4.))
                            .child(bullet)
                            .text_color(cx.theme().ui.text_muted)
                            .into()
                    };
                    self.push_div(bullet_el, &range, markdown_end);
                    self.pop_div();
                    // 列表项正文容器：`flex_basis: auto`（不是 0）——
                    // 基数为 0 时，**内容宽度的测量**拿不到文本的自然宽度，
                    // 整张 hover 卡片会塌成「项目符号 + 内边距」那么宽
                    //（实测 66px）。`flex_grow` 仍让它在最终布局里吃满剩余
                    // 宽度，`min_w_0` 允许长文本收缩换行。
                    self.push_div(
                        div().flex_grow(1.).flex_shrink(1.).min_w_0(),
                        &range,
                        markdown_end,
                    );
                }
                MarkdownTag::BlockQuote => {
                    self.blockquote_depth += 1;
                    self.blockquote_callouts.push(CalloutState::Pending);
                    // 引用卡片：左 3px 边框，淡底圆角
                    let quote_bg = if cx.theme().appearance.is_dark() {
                        cx.theme().ui.text.opacity(0.05)
                    } else {
                        cx.theme().ui.text.opacity(0.03)
                    };
                    let mut block = div().my_3().py_3().pr_4().rounded(px(6.0)).bg(quote_bg);
                    block.style().refine(&StyleRefinement {
                        padding: gpui::EdgesRefinement {
                            left: Some(gpui::DefiniteLength::Absolute(
                                gpui::AbsoluteLength::Pixels(px(20.)),
                            )),
                            ..Default::default()
                        },
                        border_widths: gpui::EdgesRefinement {
                            left: Some(gpui::AbsoluteLength::Pixels(px(3.))),
                            ..Default::default()
                        },
                        border_color: Some(self.style.block_quote_border_color),
                        ..Default::default()
                    });
                    self.push_div(block, &range, markdown_end);
                    self.push_text_style(self.style.block_quote.clone());
                }
                MarkdownTag::Table(aligns) => {
                    self.table.alignments = aligns;
                    self.table.rows.clear();
                    self.table.current_row.clear();
                    let col_count = self.table.alignments.len().max(1);
                    // 表格：外层滚动 + 内层 grid，圆角 8px
                    let table_border =
                        cx.theme()
                            .ui
                            .border
                            .opacity(if cx.theme().appearance.is_dark() {
                                0.28
                            } else {
                                0.22
                            });
                    let outer = div()
                        .id(format!("table-outer-{}", range.start))
                        .w_full()
                        .mt_6()
                        .mb_4()
                        .overflow_x_scroll()
                        .rounded(px(8.0))
                        .border(px(1.0))
                        .border_color(table_border)
                        .bg(cx.theme().ui.panel_background.opacity(0.5));
                    let grid = div()
                        .grid()
                        .grid_cols(col_count as u16)
                        .w_full()
                        .rounded(px(8.0))
                        .overflow_hidden();
                    self.push_div(outer, &range, markdown_end);
                    self.push_div(grid, &range, markdown_end);
                }
                MarkdownTag::TableHead => {
                    self.table.current_row.clear();
                }
                MarkdownTag::TableRow => {
                    self.table.current_row.clear();
                }
                MarkdownTag::TableCell => {}
                MarkdownTag::Emphasis => {
                    self.push_text_style(TextStyleRefinement {
                        font_style: Some(gpui::FontStyle::Italic),
                        ..Default::default()
                    });
                }
                MarkdownTag::Strong => {
                    self.push_text_style(TextStyleRefinement {
                        font_weight: Some(gpui::FontWeight::BOLD),
                        ..Default::default()
                    });
                }
                // 上标/下标：gpui 单行单字号无基线升降，用主题色区分
                //（与 live `runs_for_row` 同色，见 `inline::mark_sup_sub`）。
                MarkdownTag::Sup => {
                    self.push_text_style(TextStyleRefinement {
                        color: Some(cx.theme().ui.accent),
                        ..Default::default()
                    });
                }
                MarkdownTag::Sub => {
                    self.push_text_style(TextStyleRefinement {
                        color: Some(cx.theme().ui.accent.opacity(0.7)),
                        ..Default::default()
                    });
                }
                // 定义列表术语：加粗段落；释义见 DefItem。
                MarkdownTag::DefTerm => {
                    self.push_div(
                        div()
                            .w_full()
                            .flex()
                            .flex_wrap()
                            .my(self.style.paragraph_spacing)
                            .line_height(self.style.paragraph_line_height_value()),
                        &range,
                        markdown_end,
                    );
                    self.push_text_style(TextStyleRefinement {
                        font_weight: Some(gpui::FontWeight::BOLD),
                        ..Default::default()
                    });
                }
                // 定义列表释义：首行缩进的普通段落。
                MarkdownTag::DefItem => {
                    self.push_div(
                        div()
                            .w_full()
                            .flex()
                            .flex_wrap()
                            .my(self.style.paragraph_spacing)
                            .ml_6()
                            .line_height(self.style.paragraph_line_height_value()),
                        &range,
                        markdown_end,
                    );
                }
                MarkdownTag::Strikethrough => {
                    self.push_text_style(TextStyleRefinement {
                        strikethrough: Some(gpui::StrikethroughStyle {
                            thickness: px(1.0),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                }
                MarkdownTag::Link { dest_url } => {
                    self.flush_text();
                    self.link_state = Some(LinkState {
                        url: dest_url.clone(),
                        text: String::new(),
                        runs: Vec::new(),
                    });
                    self.push_text_style(self.style.link.clone());
                }
                MarkdownTag::Image { dest_url } => {
                    self.flush_text();
                    self.image_state = Some(ImageState {
                        url: dest_url.clone(),
                        alt: String::new(),
                        runs: Vec::new(),
                    });
                    // 图片 alt 文本走 image_state 收集，不直接进 pending_line
                }
            },
            MarkdownEvent::End(tag_end) => match tag_end {
                MarkdownTagEnd::Paragraph => {
                    if self.blockquote_depth > 0 {
                        self.pop_text_style();
                    }
                    self.pop_div();
                }
                MarkdownTagEnd::Heading(_) => {
                    self.heading_level = 0;
                    let anchor = div()
                        .ml_2()
                        .flex_shrink_0()
                        .text_size(px(13.))
                        .text_color(cx.theme().ui.text_muted.opacity(0.35))
                        .invisible()
                        .group_hover("heading", |s| s.visible())
                        .child("#")
                        .into_any_element();
                    self.append_child(anchor);
                    self.pop_div();
                }
                MarkdownTagEnd::CodeBlock => {
                    self.trim_trailing_newline();
                    self.pop_div();
                    let content = self.code_block_content.pop().unwrap_or_default();
                    let code_block_id = self.code_block_ids.pop().unwrap_or_default();
                    let language = self.code_block_language.last().cloned().flatten();

                    // 卡片 chrome（语言徽章 + 复制按钮）只给 live 卡片；
                    // hover 浮层（`code_block_chrome = false`）只渲染代码高亮
                    // 本身，不标语言、不给复制入口。
                    if self.style.code_block_chrome {
                        let copy_id = gpui::ElementId::Name(SharedString::from(format!(
                            "copy-{}",
                            code_block_id
                        )));

                        if let Some(lang) = language {
                            let label = div()
                                .debug_selector(|| "md-code-lang".into())
                                .absolute()
                                .top(px(7.0))
                                .left(px(12.0))
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.0))
                                .bg(cx.theme().ui.text.opacity(0.06))
                                .text_size(px(10.0))
                                .font_weight(gpui::FontWeight(600.))
                                .text_color(cx.theme().ui.text_muted)
                                .child(lang.to_uppercase())
                                .into_any_element();
                            self.append_child(label);
                        }

                        let is_copied = self.copied_code_blocks.contains(&code_block_id);
                        let copy_content = content.clone();
                        let markdown_copy = self.markdown.clone();
                        let copy_btn = div()
                            .id(copy_id)
                            .debug_selector(|| "md-code-copy".into())
                            .px_2()
                            .py_1()
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .invisible()
                            .group_hover("code-block", |style| style.visible())
                            .child(if is_copied {
                                svg()
                                    .size(px(16.0))
                                    .text_color(cx.theme().ui.success)
                                    .path(Icon::Check.path())
                            } else {
                                svg()
                                    .size(px(16.0))
                                    .text_color(cx.theme().ui.text_muted)
                                    .path(Icon::Copy.path())
                            })
                            .on_click(move |_: &ClickEvent, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    copy_content.clone(),
                                ));
                                markdown_copy.update(cx, |markdown, cx| {
                                    markdown.mark_code_block_copied(code_block_id, cx);
                                });
                            })
                            .into_any_element();

                        let buttons = div()
                            .absolute()
                            .top(px(6.0))
                            .right(px(6.0))
                            .flex()
                            .rounded(px(6.0))
                            .bg(cx.theme().editor_background())
                            .border_1()
                            .border_color(cx.theme().ui.border.opacity(0.18))
                            .shadow_sm()
                            .child(copy_btn)
                            .into_any_element();
                        self.append_child(buttons);
                    }

                    self.pop_text_style();
                    self.code_block_language.pop();
                    self.pop_div();
                }
                MarkdownTagEnd::List(_) => {
                    self.list_stack.pop();
                    self.pop_div();
                }
                MarkdownTagEnd::Item => {
                    self.pop_div();
                    self.pop_div();
                    // 若该项为已完成任务，弹出此前压入的删除线样式
                    if self.task_done_stack.pop() == Some(true) {
                        self.pop_text_style();
                    }
                }
                MarkdownTagEnd::BlockQuote => {
                    self.blockquote_depth = self.blockquote_depth.saturating_sub(1);
                    self.blockquote_callouts.pop();
                    self.pop_text_style();
                    self.pop_div();
                }
                MarkdownTagEnd::Table => {
                    self.render_table(cx);
                    self.pop_div();
                    self.pop_div();
                }
                MarkdownTagEnd::TableHead => {
                    self.table.rows.push(self.table.current_row.clone());
                }
                MarkdownTagEnd::TableRow => {
                    self.table.rows.push(self.table.current_row.clone());
                }
                MarkdownTagEnd::TableCell => {
                    // 整个 pending_line 入格（含样式 runs），避免丢失加粗/斜体等
                    let line = std::mem::take(&mut self.pending_line);
                    self.table.current_row.push(line);
                }
                MarkdownTagEnd::Emphasis
                | MarkdownTagEnd::Strong
                | MarkdownTagEnd::Strikethrough
                | MarkdownTagEnd::Sup
                | MarkdownTagEnd::Sub => {
                    self.pop_text_style();
                }
                MarkdownTagEnd::DefTerm => {
                    self.pop_text_style();
                    self.pop_div();
                }
                MarkdownTagEnd::DefItem => {
                    self.pop_div();
                }
                MarkdownTagEnd::Link => {
                    self.pop_text_style();
                    if let Some(link) = self.link_state.take() {
                        let styled_text = StyledText::new(link.text).with_runs(link.runs);
                        let url = link.url.clone();
                        let url_for_id = SharedString::from(url.clone());
                        let is_external = url.starts_with("http://") || url.starts_with("https://");
                        // 链接文本必须和正文一样能折行：裸 `StyledText` 是
                        // flex item，默认按 max-content 取宽 —— 长链接会整行
                        // 溢出卡片、被 `overflow_x_hidden` 裁掉。这里套一层
                        // `min_w_0 + max_w_full`（与 `flush_text` 同款），并让
                        // 链接容器自己也受段落宽度约束、文本可收缩。
                        let text_wrap = div()
                            .min_w_0()
                            .max_w_full()
                            .child(styled_text)
                            .into_any_element();
                        let link_el = div()
                            .id(url_for_id)
                            // 测试探针：链接整块（文本 + 外链箭头）。
                            .debug_selector(|| "md-link".into())
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .max_w_full()
                            .cursor_pointer()
                            .on_click(move |_: &ClickEvent, _, _cx| {
                                // 关键安全：仅允许 http/https 直接打开，
                                // file:// 与自定义 Scheme 默认拦截（见 safe_open 模块）。
                                crate::utils::safe_open::open_url_safely(&url);
                            })
                            .child(text_wrap)
                            .when(is_external, |this| {
                                this.child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(cx.theme().ui.accent.opacity(0.6))
                                        .child("↗"),
                                )
                            })
                            .into_any_element();
                        self.append_child(link_el);
                    }
                }
                MarkdownTagEnd::Image => {
                    if let Some(img_state) = self.image_state.take() {
                        let alt_runs = if img_state.runs.is_empty() {
                            None
                        } else {
                            Some(img_state.runs.clone())
                        };
                        let card = self.image_card(&img_state.url, &img_state.alt, alt_runs, cx);
                        self.append_child(card);
                    }
                }
            },
            MarkdownEvent::Text(text) => {
                if let Some(CalloutState::Pending) = self.blockquote_callouts.last().cloned() {
                    if let Some((kind, remainder)) = Self::parse_callout(&text) {
                        *self.blockquote_callouts.last_mut().unwrap() = CalloutState::Kind(kind);
                        let accent = kind.accent_color(cx);
                        let bg = kind.bg_color(cx);
                        // 目标为 blockquote 外层容器（倒数第二层，若当前在段落内），而非当前段落
                        let bq_idx = if self.div_stack.len() >= 3 {
                            self.div_stack.len() - 2
                        } else {
                            self.div_stack.len() - 1
                        };
                        if let Some(entry) = self.div_stack.get_mut(bq_idx) {
                            entry.div.style().refine(&StyleRefinement {
                                border_color: Some(accent),
                                background: Some(bg.into()),
                                border_widths: EdgesRefinement {
                                    left: Some(gpui::AbsoluteLength::Pixels(px(4.))),
                                    ..Default::default()
                                },
                                ..Default::default()
                            });
                            let header = div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .mb_2()
                                .text_size(px(12.))
                                .font_weight(gpui::FontWeight(700.))
                                .text_color(accent)
                                .child(div().size(px(10.)).rounded_full().bg(accent))
                                .child(kind.label().to_string())
                                .into_any_element();
                            entry.push_child(header);
                        } else {
                            // 回退：追加到当前容器
                            let header = div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .mb_2()
                                .text_size(px(12.))
                                .font_weight(gpui::FontWeight(700.))
                                .text_color(accent)
                                .child(div().size(px(8.)).rounded_full().bg(accent))
                                .child(kind.label().to_string())
                                .into_any_element();
                            self.append_child(header);
                        }
                        self.pop_text_style();
                        self.push_text_style(TextStyleRefinement {
                            color: Some(cx.theme().ui.text),
                            ..Default::default()
                        });
                        if let Some(rem) = remainder {
                            self.push_text(&rem, &range, cx);
                        }
                        return;
                    } else {
                        *self.blockquote_callouts.last_mut().unwrap() = CalloutState::NotCallout;
                    }
                }
                self.push_text(&text, &range, cx);
            }
            MarkdownEvent::Code(code) => {
                self.push_text_style(self.style.inline_code.clone());
                self.push_text_raw(&code, &range, cx);
                self.pop_text_style();
            }
            // 脚注引用：主题色芯片（Typora 上标样式近似；定义行按普通段落渲染）。
            MarkdownEvent::FootnoteRef(label) => {
                self.push_text_style(TextStyleRefinement {
                    color: Some(cx.theme().ui.accent),
                    ..Default::default()
                });
                self.push_text(&format!("[{label}]"), &range, cx);
                self.pop_text_style();
            }
            // HTML 块钝化显示（Typora 灰底源码）：不执行，只读展示。
            MarkdownEvent::Html(html) => {
                self.push_text_style(self.style.inline_code.clone());
                self.push_text_raw(&html, &range, cx);
                self.pop_text_style();
            }
            MarkdownEvent::SoftBreak => {
                self.push_text(" ", &range, cx);
            }
            MarkdownEvent::HardBreak => {
                self.push_text("\n", &range, cx);
            }
            MarkdownEvent::Rule => {
                self.flush_text();
                // Winc §Rule: `0.25 × body` thick, border color, outer margins 1.5×.
                let base = f32::from(self.style.base_font_size_px);
                let h = MarkdownStyle::rule_thickness(base);
                let margin = MarkdownStyle::rule_spacing(base);
                let rule = div()
                    .h(px(h))
                    .w_full()
                    .mt(px(margin))
                    .mb(px(margin))
                    .bg(self.style.rule_color)
                    .into_any_element();
                self.append_child(rule);
            }
            MarkdownEvent::TaskListMarker(checked) => {
                self.pending_task = Some((checked, range));
            }
            MarkdownEvent::InlineMath(math) => {
                // KaTeX 近似：斜体行内容，分隔符已由 parser 剥离。
                self.push_text_style(TextStyleRefinement {
                    font_style: Some(gpui::FontStyle::Italic),
                    ..Default::default()
                });
                self.push_text_raw(&math, &range, cx);
                self.pop_text_style();
            }
            MarkdownEvent::DisplayMath(math) => {
                // 独立行公式：居中 + 16px 斜体 + 上下留白。
                self.flush_text();
                self.push_div(
                    div()
                        .w_full()
                        .flex()
                        .justify_center()
                        .my(self.style.paragraph_spacing)
                        .line_height(self.style.paragraph_line_height_value()),
                    &range,
                    markdown_end,
                );
                self.push_text_style(TextStyleRefinement {
                    font_style: Some(gpui::FontStyle::Italic),
                    font_size: Some(px(16.).into()),
                    ..Default::default()
                });
                self.push_text_raw(&math, &range, cx);
                self.pop_text_style();
                self.pop_div();
            }
        }
    }

    fn push_text_style(&mut self, style: TextStyleRefinement) {
        self.text_style_stack.push(style);
    }

    fn pop_text_style(&mut self) {
        self.text_style_stack.pop();
    }

    fn text_style(&self) -> gpui::TextStyle {
        let mut style = self.style.base_text_style.clone();
        for refinement in &self.text_style_stack {
            style.refine(refinement);
        }
        style
    }

    /// Push text with `:shortcode:` emoji swapped for glyphs (Typora).
    /// Code spans/blocks and formulas use [`Self::push_text_raw`] instead.
    fn push_text(&mut self, text: &str, range: &Range<usize>, cx: &mut gpui::App) {
        if !text.contains(':') {
            self.push_text_raw(text, range, cx);
            return;
        }
        let replaced = replace_shortcodes(text);
        self.push_text_raw(&replaced, range, cx);
    }

    fn push_text_raw(&mut self, text: &str, range: &Range<usize>, cx: &mut gpui::App) {
        if self.image_state.is_some() {
            let run = self.text_style().to_run(text.len());
            if let Some(img) = self.image_state.as_mut() {
                img.alt.push_str(text);
                img.runs.push(run);
            }
            return;
        }
        if self.link_state.is_some() {
            let run = self.text_style().to_run(text.len());
            if let Some(link) = self.link_state.as_mut() {
                link.text.push_str(text);
                link.runs.push(run);
            }
            return;
        }
        if self
            .code_block_language
            .last()
            .and_then(|l| l.as_ref())
            .is_some()
        {
            self.push_code_text(text, range, cx);
            return;
        }
        if !self.code_block_language.is_empty()
            && let Some(content) = self.code_block_content.last_mut()
        {
            content.push_str(text);
        }
        let style = self.text_style();
        self.pending_line.text.push_str(text);
        self.pending_line.runs.push(style.to_run(text.len()));
    }

    fn push_code_text(&mut self, text: &str, range: &Range<usize>, cx: &mut gpui::App) {
        let style = self.text_style();
        // 关键防御：非代码块误调用或栈状态不一致时不得 panic，
        // 降级为普通文本，保证渲染路径永不崩溃。
        let Some(lang_opt) = self.code_block_language.last() else {
            self.pending_line.text.push_str(text);
            self.pending_line.runs.push(style.to_run(text.len()));
            return;
        };
        let Some(language) = lang_opt.clone() else {
            self.pending_line.text.push_str(text);
            self.pending_line.runs.push(style.to_run(text.len()));
            return;
        };
        let key = (language.clone(), range.clone());
        let mut cache = self.highlight_cache.borrow_mut();
        let cached = cache
            .entry(key)
            .or_insert_with(|| highlight_code_runs(text, &language, &style, cx.theme()));
        self.pending_line.runs.extend(cached.iter().cloned());
        self.pending_line.text.push_str(text);
        if let Some(content) = self.code_block_content.last_mut() {
            content.push_str(text);
        }
    }

    fn trim_trailing_newline(&mut self) {
        if self.pending_line.text.ends_with('\n') {
            self.pending_line.text.pop();
            if let Some(last_run) = self.pending_line.runs.last_mut() {
                last_run.len -= 1;
            }
        }
    }

    fn fragment_id(&mut self) -> usize {
        const SHIFT: usize = 20;
        let id = (self.item_ix << SHIFT) | self.fragment_counter;
        self.fragment_counter += 1;
        id
    }

    fn flush_text(&mut self) {
        if self.pending_line.text.is_empty() {
            return;
        }
        let PendingLine { text, runs } = std::mem::take(&mut self.pending_line);
        let frag_id = self.fragment_id();
        self.pending_fragments.push((frag_id, text.clone()));
        self.append_child(
            div()
                // 测试探针：文本片段（含内联代码/链接之外的普通文本）。
                // 单段落内容时 `debug_bounds("md-frag")` 就是这一段的盒子。
                .debug_selector(|| "md-frag".into())
                .min_w_0()
                // 段落是 `flex().flex_wrap()`：纯文本片段本身也是 flex item，
                // 默认按 max-content 取宽。没有这条上限时，一段很长的注释会
                // 以自然宽度占满一整行并溢出卡片，`flex_wrap` 只会在片段之间
                // 换行，不会在文字内部折行。`max_w_full` 把片段宽度夹到容器
                // 宽度，`StyledText` 才能拿到定宽并真正换行。
                .max_w_full()
                .child(
                    SelectableText::new(
                        SharedString::from(format!("sel-{}", frag_id)),
                        SharedString::from(text),
                        runs,
                        frag_id,
                        self.markdown.clone(),
                    )
                    .into_any_element(),
                )
                .into_any_element(),
        );
    }

    fn append_child(&mut self, child: AnyElement) {
        if let Some(entry) = self.div_stack.last_mut() {
            entry.push_child(child);
        }
    }

    fn push_div(&mut self, div: impl Into<AnyDiv>, range: &Range<usize>, markdown_end: usize) {
        let mut div = div.into();
        self.flush_text();

        if range.start == 0 {
            div.style().refine(&StyleRefinement {
                margin: EdgesRefinement {
                    top: Some(Length::Definite(px(0.0).into())),
                    ..Default::default()
                },
                ..Default::default()
            });
        }

        if range.end == markdown_end {
            div.style().refine(&StyleRefinement {
                margin: EdgesRefinement {
                    bottom: Some(Length::Definite(px(0.0).into())),
                    ..Default::default()
                },
                ..Default::default()
            });
        }

        self.div_stack.push(DivStackEntry::new(div));
    }

    fn pop_div(&mut self) {
        self.flush_text();
        if let Some(entry) = self.div_stack.pop() {
            let div = match entry.div {
                AnyDiv::Div(div) => div.children(entry.children).into_any_element(),
                AnyDiv::Stateful(div) => div.children(entry.children).into_any_element(),
            };
            if let Some(parent) = self.div_stack.last_mut() {
                parent.push_child(div);
            }
        }
    }

    fn render_table(&mut self, cx: &mut gpui::App) {
        if self.table.rows.is_empty() {
            return;
        }
        let col_count = self.table.alignments.len().max(1);
        let base_style = self.style.base_text_style.clone();
        let alignments = self.table.alignments.clone();
        let border_color = cx
            .theme()
            .ui
            .border
            .opacity(if cx.theme().appearance.is_dark() {
                0.28
            } else {
                0.22
            });
        let elevated_bg = cx.theme().ui.elevated_background;
        let panel_bg = cx.theme().ui.panel_background;
        // Notion 表头：略深的底色 + 加粗感（由 cell runs 的 strong 承担），斑马纹保留

        let rows = self.table.rows.clone();
        let mut children = Vec::new();
        for (row_idx, row) in rows.iter().enumerate() {
            let is_header = row_idx == 0;
            for col in 0..col_count {
                let cell = row.get(col);
                let cell_text = cell.map(|c| c.text.as_str()).unwrap_or("");
                let mut cell_div = div().px_3().py_2().text_size(px(14.));
                let has_left_divider = col > 0;
                let has_top_divider = row_idx > 0;
                if has_left_divider || has_top_divider {
                    cell_div = cell_div.border_color(border_color);
                    if has_left_divider {
                        cell_div = cell_div.border_l(px(1.0));
                    }
                    if has_top_divider {
                        cell_div = cell_div.border_t(px(1.0));
                    }
                }
                if is_header {
                    cell_div = cell_div.bg(elevated_bg);
                } else if row_idx % 2 == 0 {
                    cell_div = cell_div.bg(panel_bg);
                }
                match alignments.get(col).unwrap_or(&ColumnAlign::None) {
                    ColumnAlign::Left => cell_div = cell_div.justify_start(),
                    ColumnAlign::Center => cell_div = cell_div.justify_center(),
                    ColumnAlign::Right => cell_div = cell_div.justify_end(),
                    ColumnAlign::None => {}
                }
                let cell_runs = cell
                    .map(|c| c.runs.clone())
                    .filter(|runs| !runs.is_empty())
                    .unwrap_or_else(|| vec![base_style.to_run(cell_text.len())]);
                // 表格单元格支持选中复制
                let frag_id = self.fragment_id();
                let cell_text_owned = cell_text.to_string();
                self.pending_fragments
                    .push((frag_id, cell_text_owned.clone()));
                let selectable = SelectableText::new(
                    SharedString::from(format!("sel-cell-{}", frag_id)),
                    SharedString::from(cell_text_owned),
                    cell_runs,
                    frag_id,
                    self.markdown.clone(),
                );
                cell_div = cell_div.child(selectable);
                children.push(cell_div.into_any_element());
            }
        }

        for child in children {
            self.append_child(child);
        }
    }

    /// Notion 风格的图片卡片（含 caption）：实时编辑器与 hover 浮层共用，
    /// 保证两处样式一致。
    /// `alt` 为空时回退显示 url；`alt_runs` 保留 alt 文本的加粗/斜体（若有）。
    ///
    /// 图片由 [`crate::editor::md_image::ImageCache`] 后台加载并缓存：渲染路径
    /// 只查缓存（本地多做一次 `metadata`），绝不在这里同步读盘/发请求。
    /// 图片显示尺寸（Winc 口径）：宽度贴自然宽并夹到可用列宽 `max_width`，
    /// 高度严格按自然宽高比推导。返回精确 `(width, height)`，渲染时用
    /// `ObjectFit::Fill` 填满该盒，因此不会出现上下黑边。
    pub(crate) fn fit_image_size(natural: (u32, u32), max_width: f32) -> (f32, f32) {
        let nw = natural.0.max(1) as f32;
        let nh = natural.1.max(1) as f32;
        let width = nw.min(max_width.max(1.0)).max(1.0);
        let height = (width * nh / nw).max(1.0);
        (width, height)
    }

    pub(crate) fn image_card_slot(
        url: &str,
        alt_text: &str,
        alt_runs: Option<Vec<TextRun>>,
        state: crate::editor::md_image::SlotState,
        max_width: f32,
        cx: &mut gpui::App,
    ) -> AnyElement {
        use crate::editor::md_image::SlotState;
        match state {
            SlotState::Ready(image, size) => Self::image_card_inner(
                url,
                alt_text,
                None,
                Some((image, size)),
                None,
                max_width,
                cx,
            ),
            SlotState::Loading => Self::image_card_inner(
                url,
                alt_text,
                alt_runs,
                None,
                Some("加载中…"),
                max_width,
                cx,
            ),
            SlotState::Failed => Self::image_card_inner(
                url,
                alt_text,
                alt_runs,
                None,
                Some("图片无法加载"),
                max_width,
                cx,
            ),
            SlotState::Unsupported => {
                Self::image_card_inner(url, alt_text, alt_runs, None, None, max_width, cx)
            }
        }
    }

    /// 查文档级图片缓存，返回该 URL 对应的卡片。
    fn image_card(
        &self,
        url: &str,
        alt_text: &str,
        alt_runs: Option<Vec<TextRun>>,
        cx: &mut gpui::App,
    ) -> AnyElement {
        let ctx = &self.image_ctx;
        let state = self
            .image_cache
            .update(cx, |cache, cx| cache.slot(url, ctx, cx));
        Self::image_card_slot(url, alt_text, alt_runs, state, 640.0, cx)
    }

    fn image_card_inner(
        url: &str,
        alt_text: &str,
        alt_runs: Option<Vec<TextRun>>,
        maybe_image: Option<(std::sync::Arc<gpui::Image>, (u32, u32))>,
        hint: Option<&'static str>,
        max_width: f32,
        cx: &mut gpui::App,
    ) -> AnyElement {
        let alt = if alt_text.is_empty() {
            url.to_string()
        } else {
            alt_text.to_string()
        };
        // 尝试构造一个 Notion 风格的图片卡片：圆角 8 + 细边框 + 失败占位
        let border = cx.theme().ui.border.opacity(0.18);
        let url_for_click = url.to_string();
        let url_for_id = SharedString::from(url.to_string());
        // Natural logical size, fitted to the available column width by width
        // only (Winc image layout). Height is derived from the true aspect
        // ratio and the image is painted to fill that exact box, so it can
        // never show letterbox bars top/bottom.
        let ready_size = maybe_image
            .as_ref()
            .map(|(_, (w, h))| Self::fit_image_size((*w, *h), max_width));
        // 外壳统一样式，内部按是否加载成功分支
        let image_card: AnyElement = {
            let card_width = ready_size.map(|(w, _)| w).unwrap_or(max_width.max(1.0));
            let shell = div()
                .id(url_for_id.clone())
                .flex()
                .flex_col()
                .items_center()
                .my_4()
                .w(px(card_width))
                .max_w(px(max_width.max(1.0)))
                .flex_shrink_0()
                .rounded(px(8.))
                .border(px(1.))
                .border_color(border)
                .overflow_hidden()
                .bg(cx.theme().ui.panel_background)
                .cursor_pointer()
                .on_click({
                    let url = url_for_click.clone();
                    move |_: &ClickEvent, _, _cx| {
                        // 关键安全：图片点击同样走白名单，防止 file:// 泄露。
                        crate::utils::safe_open::open_url_safely(&url);
                    }
                });
            if let Some((img_arc, _)) = maybe_image {
                let (_display_w, display_h) = ready_size.unwrap_or((1.0, 1.0));
                shell
                    .child(
                        div()
                            .w_full()
                            .h(px(display_h))
                            .flex()
                            .justify_center()
                            .bg(cx.theme().ui.elevated_background)
                            .child(
                                gpui::img(img_arc.clone())
                                    .w_full()
                                    .h_full()
                                    .object_fit(gpui::ObjectFit::Fill),
                            ),
                    )
                    .into_any_element()
            } else {
                shell
                    .child(
                        div()
                            .w_full()
                            .px_4()
                            .py_6()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .bg(cx.theme().ui.elevated_background)
                            .child(div().text_size(px(18.)).child("🖼"))
                            .child({
                                let txt = alt.clone();
                                let mut t = div().text_size(px(13.)).text_color(cx.theme().ui.text);
                                if let Some(runs) = alt_runs.clone() {
                                    t = t.child(StyledText::new(txt).with_runs(runs));
                                } else {
                                    t = t.child(txt);
                                }
                                t
                            })
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(cx.theme().ui.text_muted)
                                    .child(url.to_string()),
                            )
                            .when_some(hint, |this, hint| {
                                this.child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(cx.theme().ui.text_muted.opacity(0.8))
                                        .child(hint),
                                )
                            }),
                    )
                    .into_any_element()
            }
        };
        // 若有 alt 标题单独一行 caption
        let caption = if alt_text.is_empty() || alt_text == url {
            None
        } else {
            Some(
                div()
                    .px_3()
                    .py_2()
                    .text_size(px(12.))
                    .text_color(cx.theme().ui.text_muted)
                    .child(alt_text.to_string())
                    .into_any_element(),
            )
        };
        let card: AnyElement = image_card;
        // caption 放在卡片下方外部，保持 Notion 图注风格
        if let Some(cap) = caption {
            let width = ready_size.map(|(w, _)| w).unwrap_or(max_width.max(1.0));
            // 将卡片与 caption 包一层（宽度贴合图片，不撑出多余黑边）
            div()
                .flex()
                .flex_col()
                .w(px(width))
                .max_w(px(max_width.max(1.0)))
                .flex_shrink_0()
                .child(card)
                .child(cap)
                .into_any_element()
        } else {
            card
        }
    }

    fn parse_callout(text: &str) -> Option<(CalloutKind, Option<String>)> {
        let trimmed = text.trim();
        if let Some(kind) = CalloutKind::from_marker(trimmed) {
            return Some((kind, None));
        }
        if trimmed.starts_with("[!")
            && let Some(end) = trimmed.find(']')
        {
            let marker = &trimmed[..=end];
            if let Some(kind) = CalloutKind::from_marker(marker) {
                let rest = trimmed[end + 1..].trim_start();
                let remainder = if rest.is_empty() {
                    None
                } else {
                    Some(rest.to_string())
                };
                return Some((kind, remainder));
            }
        }
        None
    }
}

/// Swap `:shortcode:` tokens for emoji glyphs (preview only; the live
/// editor styles tokens instead to keep its byte mapping exact).
fn replace_shortcodes(text: &str) -> String {
    use crate::editor::markdown_live::emoji::find_shortcode;
    if !text.contains(':') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0usize;
    while at < text.len() {
        let Some(rel) = text[at..].find(':') else {
            break;
        };
        let pos = at + rel;
        if let Some((range, glyph)) = find_shortcode(text, pos) {
            out.push_str(&text[at..range.start]);
            out.push_str(glyph);
            at = range.end;
        } else {
            out.push_str(&text[at..=pos]);
            at = pos + 1;
        }
    }
    out.push_str(&text[at..]);
    out
}

#[cfg(test)]
mod fit_image_size_tests {
    use super::MarkdownElementBuilder;

    #[test]
    fn image_fits_width_and_preserves_aspect_ratio() {
        // 大图：宽度夹到可用列宽，高度按原始宽高比等比缩小，避免上下黑边。
        let (w, h) = MarkdownElementBuilder::fit_image_size((1600, 800), 640.0);
        assert_eq!(w, 640.0);
        assert_eq!(h, 320.0);
        // 小图不放大，宽度保持自然像素。
        let (w, h) = MarkdownElementBuilder::fit_image_size((120, 80), 640.0);
        assert_eq!((w, h), (120.0, 80.0));
        // 竖图在窄列内也按比例缩高。
        let (w, h) = MarkdownElementBuilder::fit_image_size((400, 1000), 400.0);
        assert_eq!((w, h), (400.0, 1000.0));
        let (w, h) = MarkdownElementBuilder::fit_image_size((400, 1000), 200.0);
        assert_eq!((w, h), (200.0, 500.0));
        // 退化输入不产生 0 尺寸。
        let (w, h) = MarkdownElementBuilder::fit_image_size((0, 0), 0.0);
        assert!(w >= 1.0 && h >= 1.0);
    }
}
