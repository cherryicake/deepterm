use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    Action, Animation, AnimationExt as _, AnyElement, App, Bounds, Context, Div, ElementId, Entity,
    FocusHandle, Hsla, IntoElement, MouseButton, Pixels, Point, Render, ScrollHandle, SharedString,
    Stateful, TextRun, TextStyle, Transformation, Window, actions, div, ease_in_out,
    ease_out_quint, percentage, px, rgb, svg,
};

use crate::agent::{AgentStatus, CLIAgent};
use crate::assets::Icon;
use crate::components::menu::{ContextMenuExt, PopupMenu};
use crate::theme::{ActiveTheme, UiTheme};
use crate::workspace::panel::DraggedPanel;

actions!(
    tab_context_menu,
    [
        CopyTabAddress,
        DuplicateTab,
        ReconnectTab,
        LegacyReconnectTab
    ]
);

/// 以 tab id 为参数的回调（点击、关闭、复制地址、复制标签页、重连等）。
type TabCallback = Rc<dyn Fn(SharedString, &mut Window, &mut App) + Send + Sync>;
/// 可选 [`TabCallback`]。
type OptionalTabCallback = Option<TabCallback>;
/// 无参数回调（如新建标签页）。
pub type NewTabCallback = Rc<dyn Fn(&mut Window, &mut App) + Send + Sync>;
/// Tab 重排回调：参数为被拖拽的 tab 与插入位（before 语义）。
type TabReorderCallback = Rc<dyn Fn(DraggedTab, usize, &mut App) + Send + Sync>;
/// Panel 拖放到 TabBar 的回调：参数为被拖放的 panel 与可选的插入位。
type PanelDropCallback =
    Rc<dyn Fn(DraggedPanel, Option<usize>, &mut Window, &mut App) + Send + Sync>;
/// 右键菜单构建回调：接收一个空 `PopupMenu`，返回填充好菜单项的 `PopupMenu`。
type ContextMenuCallback =
    Rc<dyn Fn(SharedString, PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu>;

/// 拖拽的 Tab 数据
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraggedTab {
    pub tab_id: SharedString,
    pub from_index: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TabReorderPreview {
    dragged_tab: DraggedTab,
    /// 插入位（before 语义）：拖拽结果为「插入到重排前的第 insert_slot 个位置」，
    /// 取值范围 [0, tabs.len()]（等于 len 表示追加到末尾）。
    insert_slot: usize,
}

#[derive(Clone, Debug, PartialEq)]
struct PanelDropPreview {
    insert_index: usize,
    tab_label: SharedString,
    /// 被拖入的面板在标签里会显示成什么程序方块。
    ///
    /// 插入预览必须和落成后的那个标签长得一样，否则拖到一半看到的宽度、
    /// 图标都不是最终结果。
    program: TileProgram,
}

/// sRGB 分量 → 线性光（0.04045 是 sRGB 传递函数的分段点）。
fn linearize(v: f32) -> f32 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// sRGB 相对亮度（WCAG 定义）：0 = 黑，1 = 白。
fn relative_luminance(color: gpui::Rgba) -> f32 {
    0.2126 * linearize(color.r) + 0.7152 * linearize(color.g) + 0.0722 * linearize(color.b)
}

/// WCAG 对比度：1.0 = 完全同色，21 = 纯黑对纯白。
fn contrast_ratio(a: gpui::Rgba, b: gpui::Rgba) -> f32 {
    let (x, y) = (relative_luminance(a), relative_luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// tty7 的圆盘边界规则：sRGB 相对亮度对比小于 1.25 时描边。
fn agent_disc_needs_edge(fill: u32, surface: gpui::Hsla) -> bool {
    contrast_ratio(rgb(fill), surface.into()) < 1.25
}

/// 两个颜色在 OKLab 空间的欧氏距离（≈ ΔE）；用于判断"能不能看出区别"。
///
/// 为什么不用亮度对比度（[`agent_disc_needs_edge`] 用的那套）：那个衡量的是
/// "前景在背景上够不够清楚"，对**色相**差异不敏感。两个等亮度但色相相反的颜色
/// 亮度比是 1.0，却一眼能分开——文字扫光正是这种情形（高亮色与基色同为前景，
const TAB_REORDER_ANIMATION_DURATION_MS: u64 = 155;
const TAB_REORDER_FALLBACK_WIDTH_PX: f32 = 160.0;
const TAB_REORDER_DRAGGED_TAB_OPACITY: f32 = 0.0;
const TAB_DRAG_PREVIEW_MIN_WIDTH_PX: f32 = 48.0;
const TAB_DRAG_PREVIEW_PADDING_X_PX: f32 = 12.0;

// ── 编辑器标签栏（紧凑模式）─────────────────────────────────────────────
//
// 取自 Winc 顶栏的文件标签：宽度贴合文件名（80–180），当前标签是一块实心
// 胶囊，未选中的标签之间用一条短竖线分隔；关闭按钮固定在右端、悬停或选中
// 时才出现，有未保存改动时改为一个灰点。终端标签栏不用这套尺寸，它走
// herdr 的托盘样式（见 [`TabBar::render_tray`]）。
/// 标签高度。编辑器标签栏总高 30，上下各留 2。
const EDITOR_TAB_HEIGHT_PX: f32 = 26.0;
/// 标签间距；分隔竖线画在间距正中。
const EDITOR_TAB_GAP_PX: f32 = 4.0;
/// 标签圆角：与终端标签同款胶囊。26 高配 13 圆角，左右两端是完整的半圆。
const EDITOR_TAB_RADIUS_PX: f32 = 13.0;
/// 标签最小 / 最大宽度：宽度贴合文件名，太长时截短。
const EDITOR_TAB_MIN_WIDTH_PX: f32 = 80.0;
const EDITOR_TAB_MAX_WIDTH_PX: f32 = 180.0;
const _: () = assert!(EDITOR_TAB_MIN_WIDTH_PX < EDITOR_TAB_MAX_WIDTH_PX);
/// 左内边距、文件图标、图标与文字之间的间距。
const EDITOR_TAB_PADDING_LEFT_PX: f32 = 10.0;
const EDITOR_TAB_ICON_SIZE_PX: f32 = 16.0;
const EDITOR_TAB_ICON_GAP_PX: f32 = 7.0;
/// 文字与右端关闭槽之间的间距。
const EDITOR_TAB_CLOSE_GAP_PX: f32 = 6.0;
/// 关闭按钮的点击区域与图形大小。
const EDITOR_TAB_CLOSE_SIZE_PX: f32 = 16.0;
const EDITOR_TAB_CLOSE_GLYPH_PX: f32 = 11.0;
/// 右端留白；关闭按钮不贴边。
const EDITOR_TAB_PADDING_RIGHT_PX: f32 = 6.0;
/// 文件名文本的最大宽度：由标签最大宽度减去图标、关闭槽和内边距得到。
const EDITOR_TAB_LABEL_MAX_PX: f32 = EDITOR_TAB_MAX_WIDTH_PX
    - EDITOR_TAB_PADDING_LEFT_PX
    - EDITOR_TAB_ICON_SIZE_PX
    - EDITOR_TAB_ICON_GAP_PX
    - EDITOR_TAB_CLOSE_GAP_PX
    - EDITOR_TAB_CLOSE_SIZE_PX
    - EDITOR_TAB_PADDING_RIGHT_PX;
/// 标签之间竖线的高度。
const EDITOR_TAB_DIVIDER_HEIGHT_PX: f32 = 14.0;
/// 未保存改动圆点的直径。
const EDITOR_TAB_MODIFIED_DOT_PX: f32 = 6.0;
/// 标签文字大小。
const EDITOR_TAB_TEXT_PX: f32 = 13.0;
const ICON_SIZE_PX: f32 = 16.0;
const AGENT_DOT_SIZE_PX: f32 = 6.0;

const NEW_TAB_BUTTON_SIZE_PX: f32 = 32.0;

// ── herdr Terminals LAYOUT 的托盘尺寸 ──────────────────────────────────────
/// 托盘高度（标签自身高度 = 托盘高度 - 上下各 3px 内边距 = 30）。
const TRAY_HEIGHT_PX: f32 = 36.0;
/// 标签在托盘里的实际高度 = `TRAY_HEIGHT_PX - TRAY_PADDING_PX * 2`。
///
/// 单独列出来是因为拖拽预览要按同一个高度画：预览没有托盘可依靠，
/// 必须自己把这个高度写死，否则两处会各算各的。
const TRAY_TAB_HEIGHT_PX: f32 = TRAY_HEIGHT_PX - TRAY_PADDING_PX * 2.0;
/// 托盘内边距。
const TRAY_PADDING_PX: f32 = 3.0;
/// 终端标签胶囊底边到标题栏底边的距离：托盘（36 高）在标题栏（44 高）里
/// 垂直居中，下方余量 (44−36)/2 = 4；胶囊底距托盘底还有托盘内 padding 3。
/// 工作区顶部留白 = `ISLAND_MARGIN_PX` − 本值，使「标签底 → Panel 顶」与
/// 「Panel → 窗口边缘」一致（见 `workspace.rs` 内容区 `.pt`）。
pub const TRAY_BOTTOM_INSET_PX: f32 =
    (crate::workspace::title_bar::TITLE_BAR_HEIGHT_PX - TRAY_HEIGHT_PX) / 2.0 + TRAY_PADDING_PX;
// 「标签胶囊底 → Panel 顶」的总间距 = ISLAND_MARGIN_PX，由托盘自带间距 +
// 工作区顶部补差组成。托盘自带间距若超过 ISLAND_MARGIN_PX，补差会被
// .max(0.0) 截断，总间距就悄悄大于卡片到其他边缘的距离。编译期守住。
const _: () = assert!(TRAY_BOTTOM_INSET_PX > 0.0);
const _: () = assert!(TRAY_BOTTOM_INSET_PX <= crate::theme::ISLAND_MARGIN_PX);
/// 托盘圆角。
const TRAY_RADIUS_PX: f32 = 16.0;
/// 标签间距。
const TRAY_GAP_PX: f32 = 3.0;
/// 标签宽度：等宽 + `flex_shrink(1)`，标签条不会随内容抖动。
pub const TAB_WIDTH_PX: f32 = 260.0;
/// 标签最小宽度：可被压缩，但不能压到看不见（再多标签也保证图标 + 名字）。
const TAB_MIN_WIDTH_PX: f32 = 96.0;
/// 标签圆角（比托盘小一档，形成「槽里嵌胶囊」的层次）。
const TAB_RADIUS_TRAY_PX: f32 = 13.0;
/// 标签文字大小。
const TAB_TEXT_PX: f32 = 13.0;
/// 标签名字段的最大宽度：超过就省略，保证目录段总有位置。
const TAB_TITLE_MAX_PX: f32 = 150.0;
/// 程序方块边长。
const TILE_SIZE_PX: f32 = 26.0;
/// 叠放最下层相对单方块的比例。
///
/// 层次靠**逐层递进的缩放**表达（见 [`TILE_STACK_SCALE_STEP`]），不靠描边：
/// 给每层描边会在深色主题上叠出一圈黑边，看着像贴纸，也不扁平。
const TILE_STACK_SCALE: f32 = 0.84;
/// 每往上一层放大的比例。最上层接近满尺寸，读作「被拿到最前面」。
const TILE_STACK_SCALE_STEP: f32 = 0.07;
/// 叠放错位：每多一层向右偏这么多。约等于方块的四分之一，露出的是**图形
/// 边角**而不是半个方块——再多就认不出底下那个程序了。
const TILE_STACK_STEP_PX: f32 = 5.0;
/// 叠放最多显示几个。再多只留最上（选中）的那几层：一个标签里有 8 个分屏
/// 时画 8 个既看不清又挤掉标题。
const TILE_STACK_MAX: usize = 3;
/// 叠放层在 panel 切换时的过渡时长。短于标签重排（155ms）——
/// 切 panel 是"点一下"的动作，动画只用来交代"哪一层上来了"，
/// 拖久了会觉得卡。
const TILE_STACK_ANIM_MS: u64 = 130;
/// 方块内图形的边长。
const TILE_GLYPH_PX: f32 = 15.0;

/// 托盘标签的**视觉快照**：把「一个标签长什么样」从交互里剥出来。
///
/// 存在的理由：拖拽时跟随光标的预览必须和原标签**逐项一致**（宽度、高度、
/// 圆角、程序方块、两段文字、状态点）。两处各写一遍必然漂移——改了托盘样式
/// 忘了改预览，拖动中就露出一个旧样式的幽灵标签。所以两边都从这份快照出发，
/// 走同一个 [`render_tray_tab_body`]。
#[derive(Clone, Debug, PartialEq)]
pub struct TrayTabVisual {
    /// 左侧程序方块的内容（多个 panel 时这是**最上层**那个，也是状态点
    /// 与扫光所代表的那个）。
    pub program: TileProgram,
    /// 横向叠放的全部程序方块（从下到上）。只有一个时与 `program` 相同。
    ///
    /// 叠放是 herdr 没有的：它的标签对应单个终端；deepterm 的标签可以是
    /// 多个分屏 panel，把各自的程序方块错开叠起来，一眼能看出「这个标签
    /// 里有几个东西在跑」，选中的那个在最上层。
    pub tiles: Vec<TileProgram>,
    /// 名字段。
    pub title: SharedString,
    /// 目录段（空串表示不画）。
    pub cwd: SharedString,
    /// 有未保存改动（灰点）。
    pub is_modified: bool,
    /// 需要看一眼（红点）。
    pub needs_attention: bool,
    /// 方块右上角的 agent 回合状态点；`None` 不画。
    pub dot: Option<AgentStatus>,
    /// agent 是否正在输出。
    ///
    /// 视觉上**不再有任何体现**（herdr 的标签是静态的）；它留在快照里是为了
    /// 让拖拽预览等派生视图与原标签保持同一份数据，不必各自再取一次。
    pub streaming: bool,
    /// 扫光用的品牌色（`Icon::AgentIcon::accent_rgb`）。
    pub agent_accent_rgb: Option<u32>,
    /// 选中态：选中用「抬起底色 + 描边」，未选中用托盘底。
    pub is_active: bool,
    /// 标签宽度（拖拽预览按同一个值画）。
    pub width: Pixels,
    /// 动画元素 id 前缀：同一个标签的扫光 / 转圈在托盘与预览里不能共用 id。
    pub animation_key: SharedString,
}

impl TrayTabVisual {
    /// 从终端视图构造：面板标题栏拖拽时用，与顶部标签栏同一份视觉来源。
    ///
    /// 顶部标签栏的 `TabBar::tray_tab_visual` 是从 `TabItem` 取的，而面板没有
    /// `TabItem`——它手里只有 `TerminalView`。两者都从 `terminal_view` 的同一组
    /// 方法（`tab_title_parts` / `foreground_program` / `agent_tab_state`）取值，
    /// 所以同一条终端无论从顶部还是从面板标题栏拖起来，画面都一致。
    pub fn from_terminal_view(
        view: &crate::terminal_view::terminal_view::TerminalView,
        is_active: bool,
        width: Pixels,
        animation_key: impl Into<SharedString>,
        cx: &App,
    ) -> Self {
        let (title, cwd) = view.tab_title_parts(cx);
        let program = view.foreground_program(cx);
        let (agent, status) = view.agent_tab_state(cx);
        // 与 `TabItem::tile_program` 同构：程序表给什么就用什么，没有就退回
        // agent 自己的图标（面板在这里没有 OS 图标可用）。
        let tile = TileProgram {
            icon: program
                .icon
                .clone()
                .or_else(|| agent.map(|agent| agent.icon_path().to_string())),
            name: program.name.clone(),
            tile: program
                .tile
                .or_else(|| agent.map(|agent| agent.accent_rgb())),
            color: program
                .color
                .or_else(|| agent.map(|agent| agent.icon_rgb())),
            tint: program.is_tinted() || agent.is_some(),
        };
        Self {
            program: tile.clone(),
            tiles: vec![tile],
            title: title.into(),
            cwd: cwd.into(),
            is_modified: false,
            needs_attention: false,
            dot: agent.map(|_| status),
            streaming: view.agent_output_streaming(cx),
            agent_accent_rgb: agent.map(|agent| agent.accent_rgb()),
            is_active,
            width,
            animation_key: animation_key.into(),
        }
    }
}

/// 拖拽预览视图。
pub struct DragPreview {
    pub tab_label: SharedString,
    pub drag_offset: Point<Pixels>,
    pub preview_width: Pixels,
    /// 终端标签的拖拽预览：带完整视觉，画出来与原标签一致。
    ///
    /// `None` 是 panel 标题栏的拖拽（分屏面板），那里没有程序方块，
    /// 沿用旧的一行文字胶囊。
    tray: Option<TrayTabVisual>,
}

impl DragPreview {
    pub fn new(
        tab_label: SharedString,
        drag_offset: Point<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        Self {
            preview_width: Self::measure_width(window, &tab_label, cx),
            tab_label,
            drag_offset,
            tray: None,
        }
    }

    /// 终端标签的拖拽预览：视觉与托盘里那一枚完全一致。
    ///
    /// 只多两样东西——略微的透明度与一层阴影，用来区分「被拖着的那个」
    /// 和「还留在托盘里的那个」。
    ///
    /// 宽度取标签在托盘里**实际**占的宽度（可能已被压缩），不是名义上的
    /// 260：否则窄窗口里拖动，落点判定按 260 算、预览按 260 画，而原标签
    /// 只有 120，视觉上对不上。
    pub fn tab(visual: TrayTabVisual, width: Pixels, drag_offset: Point<Pixels>) -> Self {
        Self {
            preview_width: width,
            tab_label: visual.title.clone(),
            drag_offset,
            tray: Some(visual),
        }
    }

    fn measure_width(window: &mut Window, label: &SharedString, cx: &mut App) -> Pixels {
        let font_size = px(14.0);

        let shaped_line = window.text_system().shape_line(
            label.clone(),
            font_size,
            &[TextRun {
                len: label.len(),
                font: TextStyle::default().font(),
                color: cx.theme().ui.text,
                ..Default::default()
            }],
            None,
        );

        px(
            (shaped_line.width.as_f32() + TAB_DRAG_PREVIEW_PADDING_X_PX * 2.0)
                .max(TAB_DRAG_PREVIEW_MIN_WIDTH_PX),
        )
    }
}

impl Render for DragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;

        // 终端标签：与托盘里那一枚走同一个 body 渲染器，只有外层定位不同。
        if let Some(mut visual) = self.tray.clone() {
            // body 自己按 `visual.width` 定宽；外层再兜一层同样的宽度，
            // 保证「预览宽度 = 标签宽度」这件事只有一处真值。
            visual.width = self.preview_width;
            let tray = TabBar::tray_colors(theme);
            return div()
                .pl(self.drag_offset.x - self.preview_width / 2.0)
                .pt(self.drag_offset.y - px(TRAY_TAB_HEIGHT_PX) / 2.0)
                .child(
                    div()
                        .w(self.preview_width)
                        .h(px(TRAY_TAB_HEIGHT_PX))
                        // **必须补上托盘底色**：未选中的标签自身是透明底，
                        // 在托盘里靠托盘的颜色托着；脱离托盘以后不加这层，
                        // 就只剩图标和文字浮在桌面上，正是"文字在飘"的来源。
                        // 选中标签会再叠自己的抬起底色，所以两种状态都与原样一致。
                        .rounded(px(TAB_RADIUS_TRAY_PX))
                        .bg(tray.tray)
                        // 阴影给"被拿起来"的那一层浮起感；透明度只轻微下调，
                        // 过低的 opacity 会把同色系的方块和文字一起洗淡。
                        .opacity(0.98)
                        .shadow_md()
                        .child(render_tray_tab_body(&visual, tray, theme, None, false)),
                );
        }

        let preview_width = self.preview_width;
        let preview_height = px(30.0);

        div()
            // 将预览中心对齐到鼠标位置
            .pl(self.drag_offset.x - preview_width / 2.0)
            .pt(self.drag_offset.y - preview_height / 2.0)
            .child(
                div()
                    .w(preview_width)
                    .h(preview_height)
                    .px(px(TAB_DRAG_PREVIEW_PADDING_X_PX))
                    .flex()
                    .items_center()
                    .rounded(px(8.0))
                    .bg(theme.elevated_background)
                    .border_1()
                    .border_color(theme.border_strong)
                    .opacity(0.96)
                    .shadow_md()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.text)
                            .child(self.tab_label.clone()),
                    ),
            )
    }
}
/// 画一个托盘标签的**全部视觉**：底色 / 描边 / 圆角 / 程序方块 / 两段文字 /
/// 状态点 / 转圈 / 关闭槽占位。
///
/// 托盘里的真标签与拖拽时跟随光标的预览都调用它——这是两者视觉一致的唯一
/// 保证。`interactive` 只影响 hover 高亮（预览不需要，它跟着光标走）。
///
/// 返回 `Div`（不是 `AnyElement`）：托盘那边还要往上挂 id / 交互回调，
/// 包成 `AnyElement` 就接不回去了。
fn render_tray_tab_body(
    visual: &TrayTabVisual,
    tray: TrayColors,
    theme: UiTheme,
    close: Option<AnyElement>,
    interactive: bool,
) -> Div {
    let is_active = visual.is_active;
    let title_color = if is_active { tray.text } else { tray.muted };
    let cwd_color = tray.dim;

    let label = div()
        .flex()
        .flex_row()
        .flex_1()
        .min_w_0()
        .gap(px(6.0))
        .items_center()
        // 两个语义圆点：灰点 = 未保存改动，红点 = 「需要你看一眼」
        // （后台铃 / agent 跑完一回合）。
        .when(visual.is_modified, |this| {
            this.child(
                div()
                    .size(px(6.0))
                    .flex_none()
                    .rounded_full()
                    .bg(if is_active {
                        tray.muted
                    } else {
                        tray.muted.opacity(0.7)
                    }),
            )
        })
        .when(visual.needs_attention, |this| {
            this.child(
                div()
                    .size(px(7.0))
                    .flex_none()
                    .rounded_full()
                    .bg(theme.error),
            )
        })
        // herdr 把名字设为 `flex_none`、目录设 `truncate`：先保证「这是什么」
        // 完整，再让「在哪儿」在剩余宽度里省略。名字本身也留一个最大宽度，
        // 否则一个超长进程名会把目录段整段挤没。
        //
        // 这里**没有**任何"正在工作"的动效：herdr 的标签只是一块静态方块
        // 加点，agent 在干活也不让文字闪。动效会把注意力从"我要切到哪个
        // 标签"引开，而状态点已经足够表达"它在忙"。
        .child(
            div()
                .flex_none()
                .max_w(px(TAB_TITLE_MAX_PX))
                .min_w_0()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(TAB_TEXT_PX))
                        .text_color(title_color)
                        .child(visual.title.clone()),
                ),
        )
        .when(!visual.cwd.is_empty(), |this| {
            this.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TAB_TEXT_PX))
                    .text_color(cwd_color)
                    .child(visual.cwd.clone()),
            )
        });

    let mut body = div()
        .h_full()
        .w(visual.width)
        .flex_shrink_1()
        .min_w(px(TAB_MIN_WIDTH_PX))
        .pl(px(5.0))
        .pr(px(12.0))
        .gap(px(9.0))
        .flex()
        .flex_row()
        .items_center()
        .rounded(px(TAB_RADIUS_TRAY_PX))
        .border_1()
        .when(is_active, |this| {
            this.bg(tray.selected).border_color(tray.selected_edge)
        })
        .when(!is_active, |this| {
            let this = this.border_color(gpui::transparent_black());
            if interactive {
                this.hover(move |style| style.bg(tray.hover))
            } else {
                this
            }
        })
        .child(TabBar::render_program_tiles(
            &visual.tiles,
            visual.dot,
            tray,
            theme,
        ))
        .child(label);

    body = match close {
        Some(close) => body.child(close),
        // 预览里没有关闭按钮，但**留同样的宽度**：两边文字能截断到同样长度，
        // 拖动时标签不会突然变长。
        None => body.child(div().flex_none().w(px(16.0)).h(px(16.0))),
    };
    body
}

/// 一次「前台状态」快照：agent 身份 + 回合状态 + 程序外观。
///
/// 三者都来自同一次前台探测，必须一起写入标签：分开传（`set_tab_agent` 再
/// 跟一个 `modify_tab` 改程序）会在两帧之间出现「图标是 vim、状态点还是
/// agent 的」这种撕裂组合。参数超过 7 个也会被 clippy 拦，聚成结构体后
/// 调用点读起来也清楚。
#[derive(Clone, Debug, Default)]
pub struct TabAgentSnapshot {
    /// 前台 CLI agent；`None` = 前台不是 agent（或 agent 已退出）。
    pub agent: Option<CLIAgent>,
    /// agent 的回合状态（只在 `agent` 为 `Some` 时有意义）。
    pub status: AgentStatus,
    /// 此刻是否真的在输出（见 [`TabItem::agent_streaming`]）。
    pub streaming: bool,
    /// agent 退出后图标回落成什么（由调用方决定）。
    pub fallback: Option<Icon>,
    /// 前台程序快照；`None` = 这一帧没有新信息，保持原值。
    pub program: Option<crate::programs::Program>,
}

/// 标签左侧方块的内容（herdr terminals-bar 的 `tile()`）。
///
/// 与 [`crate::programs::Program`] 分开：这里是**渲染视图**——图标可能来自
/// 程序表，也可能回落成标签自带的 `Icon`（恢复会话时还没有程序快照）。
#[derive(Clone, Debug, PartialEq)]
pub struct TileProgram {
    /// 图标路径（`icons/programs/vim.svg` 或 `icons/macos.svg`）。
    pub icon: Option<String>,
    /// 显示名，目前用于无障碍与拖拽预览。
    pub name: String,
    /// 方块底色（程序表里的品牌色）。
    pub tile: Option<u32>,
    /// 单色图形的颜色。
    pub color: Option<u32>,
    /// 是否按 `color` 着色（单色 mask）；否则当彩色图片画。
    pub tint: bool,
}

impl TileProgram {
    /// 从程序表解析结果构造方块。
    pub fn from_program(program: &crate::programs::Program) -> Self {
        Self {
            icon: program.icon.clone(),
            name: program.name.clone(),
            tile: program.tile,
            color: program.color,
            tint: program.is_tinted(),
        }
    }
}

/// 标签页项
#[derive(Clone)]
pub struct TabItem {
    pub id: SharedString,
    pub label: SharedString,
    pub icon: Option<Icon>,
    pub is_modified: bool,
    pub is_remote: bool,
    pub is_loading: bool,
    /// 需要关注（后台 tab 的终端响了铃 / 发了通知）：显示小红点，
    /// tab 激活时自动清除（见 [`TabBar::set_active_tab`]）。
    pub needs_attention: bool,
    /// 前台 CLI agent 的回合状态（`Working` / `Waiting` / `Done`）。
    ///
    /// 只有 [`Self::icon`] 是 `Icon::AgentIcon` 时才有意义，但有意不做成
    /// 二选一的枚举：状态本身会频繁变化（`ToolComplete` 一个回合能触发几十次）
    /// 而 agent 身份通常不变，解耦之后 `set_tab_agent` 可以在身份不动时
    /// 只更新状态点，不必重建整个图标。
    ///
    /// `None` 表示「没有 agent」，此时不画状态点。
    pub agent_status: Option<AgentStatus>,
    /// 标签的目录段（herdr terminals-bar 的 `where`）：弱化色画在名字之后。
    ///
    /// 空串表示没有可显示的目录。与 [`Self::label`] 同源（都来自
    /// `TerminalView::tab_title_parts`），只是拆成了两段。
    pub cwd_label: SharedString,
    /// 前台程序快照：标签左侧方块的图标、底色与名字都来自它。
    ///
    /// `None` 表示「还不知道」（恢复会话、刚建标签、编辑器标签）——此时方块
    /// 退回主题色 + 既有 `icon`，不要凭空编一个程序名。
    pub program: Option<crate::programs::Program>,
    /// 这个标签里**每个 panel** 正在跑的程序（按面板顺序），供叠放渲染。
    ///
    /// herdr 的标签永远对应一个终端，所以它的 `tile()` 只画一个方块；
    /// deepterm 的标签可以容纳多个分屏 panel，于是把它们的程序方块横向
    /// 叠起来——一眼能看出「这个标签里有几个东西在跑」。
    ///
    /// 空表示没有面板程序信息（编辑器标签、恢复会话的旧状态），此时退回
    /// 单个 `program` 方块。顺序即绘制顺序，最后一个在最上层。
    pub tiles: Vec<TileProgram>,
    /// 这个 agent 此刻是否**真的在输出**（`Working` + 最近有 PTY 输出）。
    ///
    /// 与 [`Self::agent_status`] 分开：`Working` 是回合状态，会被迟到的
    /// `Stop`（或不发 `Stop` 的 agent）拖住，而这个字段反映「屏幕真的在动」。
    ///
    /// 标签**不**用它做任何动效（与 herdr 一致，见 `is_agent_streaming`）。
    /// 保留它是因为它是终端层上报的事实，后续要用来做排序/提示时不必重新探测。
    pub agent_streaming: bool,
}

impl TabItem {
    /// agent 是否处于「正在输出」状态：`Working` 是回合状态，`agent_streaming`
    /// 才是「屏幕真的在动」，两者都为真才算。
    ///
    /// 标签栏**不再**拿它做扫光/转圈动画：herdr 的标签是静态的，动效会把
    /// 注意力从「切到哪个标签」引开。这个判定仍有价值——静默的 agent 不该
    /// 被当成在忙，将来做排序、提示或日志时可以直接用，不必重新探测。
    pub fn is_agent_streaming(&self) -> bool {
        self.agent_streaming && self.agent_status == Some(AgentStatus::Working)
    }

    pub fn new(id: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            is_modified: false,
            is_remote: false,
            is_loading: false,
            needs_attention: false,
            cwd_label: SharedString::default(),
            program: None,
            tiles: Vec::new(),
            agent_status: None,
            agent_streaming: false,
        }
    }

    /// 标签上要画的全部程序方块：多个 panel 时横向叠放，**选中的那个排在最后**
    /// （绘制顺序的最后 = 视觉最上层）。
    ///
    /// 没有 `tiles` 时退回单个 `program`（与 herdr 的单终端标签一致）。
    pub fn stacked_tiles(&self, selected_index: Option<usize>) -> Vec<TileProgram> {
        if self.tiles.is_empty() {
            return vec![self.tile_program()];
        }
        let mut tiles = self.tiles.clone();
        // 把选中的那个挪到末尾：重叠渲染时后面的盖住前面的。
        if let Some(index) = selected_index.filter(|index| *index < tiles.len()) {
            let selected = tiles.remove(index);
            tiles.push(selected);
        }
        tiles
    }

    /// 标签左侧方块上要画的程序（herdr 的「program tile」）。
    ///
    /// 没有程序快照时回落成「用现有 `icon` + 主题色」的假程序，
    /// 保证所有调用点都能无分支地画方块。
    pub fn tile_program(&self) -> TileProgram {
        match &self.program {
            Some(program) => TileProgram {
                icon: program
                    .icon
                    .clone()
                    .or_else(|| self.icon.map(|icon| icon.path().to_string())),
                name: program.name.clone(),
                tile: program.tile,
                color: program.color,
                tint: program.is_tinted(),
            },
            None => TileProgram {
                icon: self.icon.map(|icon| icon.path().to_string()),
                name: self.label.to_string(),
                tile: None,
                color: None,
                tint: true,
            },
        }
    }

    pub fn with_loading(mut self, loading: bool) -> Self {
        self.is_loading = loading;
        self
    }

    pub fn with_modified(mut self, modified: bool) -> Self {
        self.is_modified = modified;
        self
    }

    pub fn with_icon(mut self, icon: Option<Icon>) -> Self {
        self.icon = icon;
        self
    }

    pub fn with_is_remote(mut self, is_remote: bool) -> Self {
        self.is_remote = is_remote;
        self
    }

    /// 当前 agent 的品牌色；不是 agent 图标时为 `None`。
    ///
    /// 品牌色已经存在 [`Icon::AgentIcon::accent_rgb`] 里（圆盘底色用的就是它），
    /// 这里只是把它取出来给文字扫光复用——**不**在渲染层重新查一遍
    /// `CLIAgent`，那样会多一个"图标是 A、颜色按 B 画"的错配来源。
    fn agent_accent_rgb(&self) -> Option<u32> {
        match self.icon {
            Some(Icon::AgentIcon { accent_rgb, .. }) => Some(accent_rgb),
            _ => None,
        }
    }
}

/// 纯重排核心：把 `dragged_id` 对应标签移动到「重排前列表的第 `insert_slot` 个插入位」。
/// 返回拖拽标签的重排前索引；无实际移动或标签不存在时返回 None。
fn apply_reorder(tabs: &mut Vec<TabItem>, dragged_id: &str, insert_slot: usize) -> Option<usize> {
    let from_index = tabs.iter().position(|t| t.id == dragged_id)?;
    let final_index = TabBar::final_index_for_slot(from_index, insert_slot);

    if from_index == final_index || final_index >= tabs.len() {
        return None;
    }

    let tab = tabs.remove(from_index);
    tabs.insert(final_index, tab);
    Some(from_index)
}

/// 中点判定（纯函数）：`content_x` 位于哪个 tab 中点左侧，就插入到哪个索引之前。
fn insert_slot_for_content_x(content_x: Pixels, tab_bounds: &[Bounds<Pixels>]) -> usize {
    for (index, bounds) in tab_bounds.iter().enumerate() {
        let midpoint = bounds.left() + bounds.size.width / 2.0;
        if content_x < midpoint {
            return index;
        }
    }

    tab_bounds.len()
}

/// 纯函数：重排预览期间第 `index` 个标签的水平位移。
/// 拖拽标签右移时，[from+1, to] 区间的标签左移让位；左移时 [to, from-1] 区间右移。
fn reorder_offset(from_index: usize, to_index: usize, index: usize, shift_width: f32) -> f32 {
    if to_index > from_index {
        if index > from_index && index <= to_index {
            -shift_width
        } else {
            0.0
        }
    } else if to_index < from_index {
        if index >= to_index && index < from_index {
            shift_width
        } else {
            0.0
        }
    } else {
        0.0
    }
}

/// agent 状态点的填充方式。
///
/// `Waiting` 必须与 `Done` 有**形状**差异，而不只是颜色差异：两者的颜色是
/// 琥珀与绿，正是红绿色觉最难分辨的一对，而这一对恰好是「要不要过去看一眼」
/// 的决定性问题。填充圆点与空心圆环在小尺寸下也能一眼分开。
/// 约束来源见 `AgentStatus::dot_rgb` 的注释（agent/cli_agent.rs）。
#[derive(Debug, PartialEq, Eq)]
enum AgentDot {
    Filled,
    /// 空心圆环：只描边，中心透出图标底色。
    Hollow,
}

/// 纯函数：`AgentStatus` → `(颜色, 填充方式)`；`None` 表示不画点。
///
/// 颜色从 `dot_rgb()` 取而不是写死在这里，保证与 agent 模块对状态颜色的定义
/// 不会各说各话。`Idle` 天然落到 `None`——agent 开着但没干活时图标本身
/// 已经说明了它的存在，再点一个点只是噪声。
fn agent_dot(status: AgentStatus) -> Option<(u32, AgentDot)> {
    let (rgb, dot) = match status {
        AgentStatus::Idle => return None,
        AgentStatus::Working => (status.dot_rgb()?, AgentDot::Filled),
        AgentStatus::Waiting => (status.dot_rgb()?, AgentDot::Hollow),
        AgentStatus::Done => (status.dot_rgb()?, AgentDot::Filled),
    };
    Some((rgb, dot))
}

/// 纯函数：标签行里要不要画「需关注」红点。
///
/// 抽出来是为了能直接测这个二选一逻辑——它此前写成内联的
/// `needs_attention && !is_modified`，加上 agent 那一维后条件变三条，
/// 内联形式只能靠读代码确认。
///
/// 两条规则：
/// - 没在等你看（`needs_attention == false`）→ 不画；
/// - 有未保存改动 → 让位给「未保存」灰点，两个点挤在一起会都看不清。
///
/// # 为什么 agent 有状态点时**不**让位
///
/// 曾经这里还有第三条：agent 状态点已画出时红点让位，理由是"两个点讲同一件事"。
/// 那条规则让本函数与 `workspace::should_mark_unread` 互相抵消——后者只在
/// `Working → Done` 边沿点亮红点，而那一刻 `agent_status` 必然是 `Done`
/// （状态点可见），于是红点**永远画不出来**，`needs_attention` 成了死标志。
///
/// 两者其实不重复，是两个维度：
/// - 图标上的状态点回答「agent 现在/最近在干什么」，**不会**因为用户看过而消失；
/// - 文字边的红点回答「你有没有看过这次完成」，**激活该 tab 即清除**
///   （见 [`TabBar::set_active_tab`]）。
///
/// 后台 tab 上"跑完了、你还没看"这件事正需要后者：图标很小、非激活时还是
/// 弱化的，状态点本身不足以把人叫回来。后台铃（`PanelEvent::BellRang`）用的是
/// 同一个标志、同一个红点，语义一致。
fn should_show_attention_dot(tab: &TabItem) -> bool {
    tab.needs_attention && !tab.is_modified
}

/// 编辑器标签左侧是否画分隔竖线。
///
/// 竖线画在 `index` 与 `index - 1` 两个标签之间的空隙里，所以只有**两边都是
/// 普通标签**时才画：当前标签、悬停标签有底色，竖线贴着胶囊会显得脏；拖动中
/// 的标签让位动画会带着竖线一起动，看起来像在抖。第一个标签左侧没有邻居。
fn should_draw_tab_divider(
    index: usize,
    tabs: &[TabItem],
    active_tab_id: Option<&SharedString>,
    hovered_tab_id: Option<&SharedString>,
    dragged_tab_id: Option<&SharedString>,
) -> bool {
    if index == 0 {
        return false;
    }
    let (Some(prev), Some(tab)) = (tabs.get(index - 1), tabs.get(index)) else {
        return false;
    };

    let is_decorated = |id: &SharedString| {
        active_tab_id == Some(id) || hovered_tab_id == Some(id) || dragged_tab_id == Some(id)
    };
    !is_decorated(&prev.id) && !is_decorated(&tab.id)
}

/// 标签栏组件
pub struct TabBar {
    id: ElementId,
    pub tabs: Vec<TabItem>,
    pub active_tab_id: Option<SharedString>,
    transparent_bg: bool,
    compact: bool,
    /// 本栏是否接受 agent 状态（图标 / 状态点 / 文字扫光）。
    ///
    /// 默认 `true`：终端栏是 agent 状态唯一的归属。编辑器栏由
    /// [`TabBar::set_accepts_agent_state`] 显式关掉，见
    /// [`TabBar::set_tab_agent`] 的「只作用于终端标签」一节。
    ///
    /// 有意**不**从 `compact` 推断：紧凑模式是视觉属性（编辑器栏恰好也用它
    /// 对齐高度），拿它当语义开关会让「以后给终端栏开紧凑模式」这种纯样式
    /// 改动悄悄关掉 agent 状态。
    accepts_agent_state: bool,
    on_tab_click: OptionalTabCallback,
    on_tab_close: OptionalTabCallback,
    on_new_tab: Option<NewTabCallback>,
    /// 重排回调：`insert_slot` 为重排前列表中的插入位（before 语义）。
    /// 回调触发时 TabBar 自身的 tabs 已完成重排，消费方只需同步自己的平行结构
    /// （如 editor 的 open_files），不要再对 tab_bar.tabs 重复应用。
    on_tab_reorder: Option<TabReorderCallback>,
    /// Panel 拖拽到 TabBar 的回调
    on_panel_drop: Option<PanelDropCallback>,
    focus_handle: FocusHandle,
    /// 滚动句柄，用于控制水平滚动；子元素 bounds（内容坐标）与视口
    /// （窗口坐标）均从此句柄读取
    scroll_handle: ScrollHandle,
    /// 当前 Tab 重排预览
    reorder_preview: Option<TabReorderPreview>,
    /// 上一次 Tab 重排预览，用于做补间动画
    previous_reorder_preview: Option<TabReorderPreview>,
    /// 重排动画序号
    reorder_animation_epoch: usize,
    /// 当前 Panel 拖入 TabBar 的插入预览
    panel_drop_preview: Option<PanelDropPreview>,
    /// 当前悬停的标签 ID
    hovered_tab_id: Option<SharedString>,
    /// 右键菜单的目标标签 ID
    context_menu_tab_id: Option<SharedString>,
    /// 拷贝地址回调
    on_tab_copy_address: OptionalTabCallback,
    /// 复制标签页回调
    on_tab_duplicate: OptionalTabCallback,
    /// 重新连接回调
    on_tab_reconnect: OptionalTabCallback,
    /// 显式切到旧 SSH 兼容模式并重连
    on_tab_reconnect_legacy: OptionalTabCallback,
    /// 右键菜单构建回调（由调用方设置，tab_id 为右键点击的标签 ID）
    on_context_menu: Option<ContextMenuCallback>,
    /// 顶部「空间胶囊」的文案（herdr 的 space picker）：标签页组名。
    ///
    /// `None` = 不显示胶囊（编辑器栏、或调用方没接线）。
    workspace_chip_label: Option<SharedString>,
    /// 点击胶囊的回调（打开标签页组选择器）。
    on_workspace_chip: Option<NewTabCallback>,
}

impl TabBar {
    fn build(id: ElementId, focus_handle: FocusHandle, tabs: Vec<TabItem>) -> Self {
        let active_tab_id = tabs.first().map(|tab| tab.id.clone());
        Self {
            id,
            tabs,
            active_tab_id,
            transparent_bg: false,
            compact: false,
            // 默认接受：终端栏不显式设置，编辑器栏主动关掉。
            accepts_agent_state: true,
            on_tab_click: None,
            on_tab_close: None,
            on_new_tab: None,
            on_tab_reorder: None,
            on_panel_drop: None,
            hovered_tab_id: None,
            focus_handle,
            scroll_handle: ScrollHandle::new(),
            reorder_preview: None,
            previous_reorder_preview: None,
            reorder_animation_epoch: 0,
            panel_drop_preview: None,
            context_menu_tab_id: None,
            on_tab_copy_address: None,
            on_tab_duplicate: None,
            on_tab_reconnect: None,
            on_tab_reconnect_legacy: None,
            on_context_menu: None,
            workspace_chip_label: None,
            on_workspace_chip: None,
        }
    }

    pub fn new(id: impl Into<ElementId>, cx: &mut App) -> Entity<Self> {
        let focus_handle = cx.focus_handle();
        cx.new(|_cx| Self::build(id.into(), focus_handle, Vec::new()))
    }

    pub fn new_with_tabs(
        id: impl Into<ElementId>,
        cx: &mut App,
        tabs: Vec<TabItem>,
    ) -> Entity<Self> {
        let focus_handle = cx.focus_handle();
        cx.new(|_cx| Self::build(id.into(), focus_handle, tabs))
    }

    /// 编辑器悬浮面板使用透明背景以透出玻璃材质
    pub fn set_transparent_bg(&mut self, transparent: bool, cx: &mut Context<Self>) {
        if self.transparent_bg != transparent {
            self.transparent_bg = transparent;
            cx.notify();
        }
    }

    /// 编辑器紧凑模式：降低标签高度并微调内边距，使文字与终端标签对齐
    pub fn set_compact(&mut self, compact: bool, cx: &mut Context<Self>) {
        if self.compact != compact {
            self.compact = compact;
            cx.notify();
        }
    }

    /// 关掉/打开本栏的 agent 状态接收。
    ///
    /// 编辑器栏必须调用 `set_accepts_agent_state(false)`：它显示的是文件，
    /// 不是跑着 agent 的终端。见 [`TabBar::set_tab_agent`] 的「只作用于终端标签」。
    pub fn set_accepts_agent_state(&mut self, accepts: bool, cx: &mut Context<Self>) {
        if self.accepts_agent_state != accepts {
            self.accepts_agent_state = accepts;
            cx.notify();
        }
    }

    pub fn is_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window)
    }

    pub fn clear_tabs(&mut self, cx: &mut Context<Self>) {
        self.tabs.clear();
        self.active_tab_id = None;
        self.context_menu_tab_id = None;
        cx.notify();
    }

    pub fn on_tab_click<F>(&mut self, callback: F)
    where
        F: Fn(SharedString, &mut Window, &mut App) + Send + Sync + 'static,
    {
        self.on_tab_click = Some(Rc::new(callback));
    }

    pub fn on_tab_close<F>(&mut self, callback: F)
    where
        F: Fn(SharedString, &mut Window, &mut App) + Send + Sync + 'static,
    {
        self.on_tab_close = Some(Rc::new(callback));
    }

    pub fn on_new_tab<F>(&mut self, callback: F)
    where
        F: Fn(&mut Window, &mut App) + Send + Sync + 'static,
    {
        self.on_new_tab = Some(Rc::new(callback));
    }

    /// 设置重排回调。`insert_slot` 为重排前列表中的插入位（before 语义），
    /// 取值范围 [0, tabs.len()]；TabBar 自身已同步完成重排。
    pub fn on_tab_reorder<F>(&mut self, callback: F)
    where
        F: Fn(DraggedTab, usize, &mut App) + Send + Sync + 'static,
    {
        self.on_tab_reorder = Some(Rc::new(callback));
    }

    /// 设置 Panel 拖拽到 TabBar 的回调
    pub fn on_panel_drop<F>(&mut self, callback: F)
    where
        F: Fn(DraggedPanel, Option<usize>, &mut Window, &mut App) + Send + Sync + 'static,
    {
        self.on_panel_drop = Some(Rc::new(callback));
    }

    /// 拷贝地址回调
    pub fn on_tab_copy_address<F>(&mut self, callback: F)
    where
        F: Fn(SharedString, &mut Window, &mut App) + Send + Sync + 'static,
    {
        self.on_tab_copy_address = Some(Rc::new(callback));
    }

    /// 复制标签页回调
    pub fn on_tab_duplicate<F>(&mut self, callback: F)
    where
        F: Fn(SharedString, &mut Window, &mut App) + Send + Sync + 'static,
    {
        self.on_tab_duplicate = Some(Rc::new(callback));
    }

    /// 重新连接回调
    pub fn on_tab_reconnect<F>(&mut self, callback: F)
    where
        F: Fn(SharedString, &mut Window, &mut App) + Send + Sync + 'static,
    {
        self.on_tab_reconnect = Some(Rc::new(callback));
    }

    /// 旧 SSH 兼容模式重连回调
    pub fn on_tab_reconnect_legacy<F>(&mut self, callback: F)
    where
        F: Fn(SharedString, &mut Window, &mut App) + Send + Sync + 'static,
    {
        self.on_tab_reconnect_legacy = Some(Rc::new(callback));
    }

    /// 右键菜单构建回调（由调用方设置）
    pub fn on_context_menu<F>(&mut self, callback: F)
    where
        F: Fn(SharedString, PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
    {
        self.on_context_menu = Some(Rc::new(callback));
    }

    /// 设置顶部「空间胶囊」：文案 + 点击回调；`None` 表示不显示。
    pub fn set_workspace_chip(
        &mut self,
        label: Option<SharedString>,
        on_click: Option<NewTabCallback>,
        cx: &mut Context<Self>,
    ) {
        let changed = self.workspace_chip_label != label
            || self.on_workspace_chip.is_some() != on_click.is_some();
        self.workspace_chip_label = label;
        self.on_workspace_chip = on_click;
        if changed {
            cx.notify();
        }
    }

    /// 当前胶囊文案（接线方切换 workspace 时用它保留/改写入口）。
    pub fn workspace_chip_label(&self) -> Option<&SharedString> {
        self.workspace_chip_label.as_ref()
    }

    /// 获取右键菜单的目标标签 ID
    pub fn context_menu_tab_id(&self) -> Option<SharedString> {
        self.context_menu_tab_id.clone()
    }

    /// 记录本次右键菜单归属的 tab（由菜单构建闭包调用，见 render_tab）。
    pub(crate) fn set_context_menu_tab(&mut self, tab_id: SharedString) {
        self.context_menu_tab_id = Some(tab_id);
    }

    pub fn add_tab(&mut self, tab: TabItem, cx: &mut Context<Self>) {
        let is_first = self.tabs.is_empty();
        self.tabs.push(tab);
        cx.notify();
        // 滚动到最新添加的标签（最右边）
        // 首个标签不要调用 scroll_to_item(0)，避免 ScrollHandle 未初始化时触发默认偏移
        if !is_first {
            let last_index = self.tabs.len().saturating_sub(1);
            self.scroll_handle.scroll_to_item(last_index);
        }
    }

    pub fn remove_tab(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(index) = self.tabs.iter().position(|t| t.id.as_ref() == id) {
            self.tabs.remove(index);

            // 更新活动标签
            if self.active_tab_id.as_ref().map(|s| s.as_ref()) == Some(id) {
                self.active_tab_id = if index < self.tabs.len() {
                    Some(self.tabs[index].id.clone())
                } else if !self.tabs.is_empty() {
                    Some(self.tabs[self.tabs.len() - 1].id.clone())
                } else {
                    None
                };
            }
        }

        // 右键菜单目标已不存在，避免后续 action 作用到过期 id
        if self.context_menu_tab_id.as_deref() == Some(id) {
            self.context_menu_tab_id = None;
        }
        cx.notify();
    }

    pub fn set_active_tab(&mut self, id: impl Into<SharedString>, cx: &mut Context<Self>) {
        let new_id: SharedString = id.into();
        let changed = self.active_tab_id.as_ref() != Some(&new_id);
        if changed {
            // 先按 id 定位，再写入状态：避免「刚写进 Some 又立刻 unwrap 取回」。
            if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == new_id) {
                // 激活即清铃：后台响铃 / 通知产生的小红点，切过来后视为已读。
                tab.needs_attention = false;
            }
            let index = self.tabs.iter().position(|t| t.id == new_id);
            self.active_tab_id = Some(new_id);
            // 溢出时把新激活的标签滚动到可见区域（最小滚动策略）
            if let Some(index) = index {
                self.scroll_handle.scroll_to_item(index);
            }
            cx.notify();
        }
    }

    /// 原地修改单个标签，避免重建整个 tabs Vec
    pub fn modify_tab(
        &mut self,
        tab_id: &str,
        f: impl FnOnce(&mut TabItem),
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            f(tab);
            cx.notify();
        }
    }

    /// 更新标签的 agent 图标与回合状态点，返回该标签**原先**的状态。
    ///
    /// 返回值是改之前的状态，而不是 `bool`：调用方需要判断
    /// `Working → Done` 这个**边沿**来决定要不要点亮「需关注」红点。只看
    /// 「现在是不是 Done」会在每次 `Stop` 重复点亮，也会在切回 tab 后
    /// 因为残留的 `Done` 反复点亮。
    ///
    /// `agent` 为 `None`（agent 已退出）时图标回落到 `fallback`，由调用方
    /// 决定「这台 tab 本来该显示什么」——`TabBar` 无从知道该 tab 是
    /// Workspace 还是连了哪台远端机器。
    ///
    /// 状态与图标都没变时直接返回、不 `cx.notify()`：`ToolComplete` 会在
    /// 一个回合里触发几十次，而它多数时候只是把 `Working` 写成 `Working`。
    ///
    /// `tab_id` 不存在时返回 `None`。
    ///
    /// # 只作用于终端标签
    ///
    /// agent 状态只属于**跑着 agent 的终端**。编辑器标签（同一窗口里的
    /// 另一个 `TabBar`）不该出现 agent 图标、状态点或扫光——那里显示的是
    /// 文件名与保存状态，混进 agent 身份只会让人误以为「这个文件在跑 agent」。
    ///
    /// 这条边界由 [`TabBar::accepts_agent_state`] 保证，而不是靠调用方自觉：
    /// 编辑器栏显式关掉接收后，本方法直接返回、不改动任何标签。有意**不**
    /// 断言失败——「编辑器不显示 agent 状态」正是期望行为，不是需要崩溃的错误。
    pub fn set_tab_agent(
        &mut self,
        tab_id: &str,
        snapshot: TabAgentSnapshot,
        cx: &mut Context<Self>,
    ) -> Option<AgentStatus> {
        if !self.accepts_agent_state {
            return None;
        }

        let TabAgentSnapshot {
            agent,
            status,
            streaming,
            fallback,
            program,
        } = snapshot;
        let tab = self.tabs.iter_mut().find(|t| t.id == tab_id)?;

        // 没有 agent 就没有状态点，也不必记住状态：留着会让「agent 退出后
        // 又启动另一个 agent」这一串事件里出现一个陈旧的 Done。
        let status = agent.is_some().then_some(status);
        let icon = match agent {
            Some(agent) => Some(Icon::AgentIcon {
                path: agent.icon_path(),
                rgb: agent.icon_rgb(),
                accent_rgb: agent.accent_rgb(),
            }),
            None => fallback,
        };

        // 图标与程序方块现在各司其职：图标保留给**列表/侧栏**等旧调用点，
        // 标签本体画的是 `program`（herdr 的程序表，含 shell/vim/htop 等
        // 非 agent 程序）。两者都由同一次前台探测产出，一起更新才不会错位。
        let program_changed = program.as_ref() != tab.program.as_ref();

        let previous = tab.agent_status;
        if tab.agent_status == status
            && tab.icon == icon
            && tab.agent_streaming == streaming
            && !program_changed
        {
            return previous;
        }

        tab.agent_status = status;
        tab.icon = icon;
        tab.agent_streaming = streaming;
        if let Some(program) = program {
            tab.program = Some(program);
        }

        cx.notify();
        previous
    }

    /// 用「每个 panel 正在跑的程序」刷新一个标签的方块叠列与标题。
    ///
    /// `panels` 是**已经按面板顺序排好的程序**（选中项在末尾，见调用方），
    /// `title`/`cwd` 取自选中那个 panel。这是「多终端合成一个标签」的显示
    /// 规则：herdr 一个标签对应一个终端，deepterm 一个标签可以是分屏，
    /// 所以用叠放图标 + 选中 panel 的标题来表达「这一格是什么」。
    pub fn set_tab_panels(
        &mut self,
        tab_id: &str,
        panels: Vec<TileProgram>,
        title: SharedString,
        cwd: SharedString,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) else {
            return;
        };
        let changed = tab.tiles != panels || tab.label != title || tab.cwd_label != cwd;
        if !changed {
            return;
        }
        tab.tiles = panels;
        tab.label = title;
        tab.cwd_label = cwd;
        // 注意：不动 `tab.program`。它由现有的 `TabLabelChanged` /
        // `AgentStateChanged` 事件维护，代表"这台标签的前台程序"，
        // 还带着 `shell` / `agent` / `process` 这些叠放列表里放不下的语义。
        // 渲染时"最上层是哪个"由 `stacked_tiles` 的排序决定，不靠它。
        cx.notify();
    }

    pub fn active_tab_id(&self) -> Option<&SharedString> {
        self.active_tab_id.as_ref()
    }

    fn handle_tab_drag_move(
        &mut self,
        event: &gpui::DragMoveEvent<DraggedTab>,
        cx: &mut Context<Self>,
    ) {
        let position = event.event.position;
        if !self.tab_list_viewport().contains(&position) {
            self.clear_tab_reorder_preview(cx);
            return;
        }

        let dragged = event.drag(cx).clone();
        // 拖拽源可能来自另一个 TabBar（同窗口内终端栏与编辑器栏并存），
        // 只对本栏存在的标签生成重排预览
        if !self.tabs.iter().any(|t| t.id == dragged.tab_id) {
            self.clear_tab_reorder_preview(cx);
            return;
        }

        let insert_slot = self.tab_insert_slot_for_position(position);
        self.set_tab_reorder_preview(&dragged, insert_slot, cx);
    }

    fn handle_panel_drag_move(
        &mut self,
        event: &gpui::DragMoveEvent<DraggedPanel>,
        cx: &mut Context<Self>,
    ) {
        let position = event.event.position;
        if !self.tab_list_viewport().contains(&position) {
            self.clear_panel_drop_preview(cx);
            return;
        }

        let dragged: &DraggedPanel = event.drag(cx);
        let insert_index = self.tab_insert_slot_for_position(position);
        self.set_panel_drop_preview(
            insert_index,
            dragged.tab_label.clone(),
            dragged.tile_program(),
            cx,
        );
    }

    /// 滚动容器视口（窗口坐标），拖拽命中判定用
    fn tab_list_viewport(&self) -> Bounds<Pixels> {
        self.scroll_handle.bounds()
    }

    /// 各 tab 的布局边界（内容坐标，不含滚动偏移），
    /// 直接读取 ScrollHandle 记录的子元素 bounds。
    /// 滚动容器的子元素 = 各 tab（+ 可选的 panel 插入预览，需跳过）。
    fn current_tab_bounds(&self) -> Vec<Bounds<Pixels>> {
        let preview_index = self.panel_drop_preview.as_ref().map(|p| p.insert_index);
        let child_count = self.tabs.len() + usize::from(preview_index.is_some());
        let mut bounds = Vec::with_capacity(self.tabs.len());
        for child_index in 0..child_count {
            if Some(child_index) == preview_index {
                continue;
            }
            if let Some(tab_bounds) = self.scroll_handle.bounds_for_item(child_index) {
                bounds.push(tab_bounds);
            }
        }
        bounds
    }

    fn set_tab_reorder_preview(
        &mut self,
        dragged_tab: &DraggedTab,
        insert_slot: usize,
        cx: &mut Context<Self>,
    ) {
        let next_preview = TabReorderPreview {
            dragged_tab: dragged_tab.clone(),
            insert_slot: insert_slot.min(self.tabs.len()),
        };

        if self.reorder_preview.as_ref() == Some(&next_preview) {
            return;
        }

        self.panel_drop_preview = None;
        self.previous_reorder_preview = self.reorder_preview.clone();
        self.reorder_preview = Some(next_preview);
        self.reorder_animation_epoch += 1;
        cx.notify();
    }

    fn clear_tab_reorder_preview(&mut self, cx: &mut Context<Self>) {
        if self.reorder_preview.is_none() {
            return;
        }

        self.previous_reorder_preview = self.reorder_preview.take();
        self.reorder_animation_epoch += 1;
        cx.notify();
    }

    fn set_panel_drop_preview(
        &mut self,
        insert_index: usize,
        tab_label: SharedString,
        program: TileProgram,
        cx: &mut Context<Self>,
    ) {
        let next_preview = PanelDropPreview {
            insert_index: insert_index.min(self.tabs.len()),
            tab_label,
            program,
        };

        if self.panel_drop_preview.as_ref() == Some(&next_preview) {
            return;
        }

        self.reorder_preview = None;
        self.previous_reorder_preview = None;
        self.panel_drop_preview = Some(next_preview);
        cx.notify();
    }

    fn clear_panel_drop_preview(&mut self, cx: &mut Context<Self>) {
        if self.panel_drop_preview.is_none() {
            return;
        }

        self.panel_drop_preview = None;
        cx.notify();
    }

    fn reset_tab_reorder_preview(&mut self, cx: &mut Context<Self>) {
        if self.reorder_preview.is_none() && self.previous_reorder_preview.is_none() {
            return;
        }

        self.reorder_preview = None;
        self.previous_reorder_preview = None;
        self.reorder_animation_epoch += 1;
        cx.notify();
    }

    fn reset_panel_drop_preview(&mut self, cx: &mut Context<Self>) {
        if self.panel_drop_preview.is_none() {
            return;
        }

        self.panel_drop_preview = None;
        cx.notify();
    }

    /// 将「原列表插入位」换算为 remove+insert 后的最终索引。
    /// insert_slot > from 时插入位在拖拽标签之后，移除后目标元素左移一位。
    fn final_index_for_slot(from_index: usize, insert_slot: usize) -> usize {
        if insert_slot > from_index {
            insert_slot - 1
        } else {
            insert_slot
        }
    }

    /// 就地应用重排：`insert_slot` 为重排前列表中的插入位（before 语义）。
    /// 返回拖拽标签的重排前索引；无实际移动或标签不存在时返回 None。
    fn apply_tab_reorder(&mut self, dragged_tab: &DraggedTab, insert_slot: usize) -> Option<usize> {
        apply_reorder(&mut self.tabs, &dragged_tab.tab_id, insert_slot)
    }

    /// 中点判定：指针位于哪个 tab 中点左侧，就插入到哪个索引之前。
    /// 位置为窗口坐标，需换算到内容坐标后与布局 bounds 比较。
    fn tab_insert_slot_for_position(&self, position: Point<Pixels>) -> usize {
        let offset = self.scroll_handle.offset();
        let content_x = position.x - offset.x;
        insert_slot_for_content_x(content_x, &self.current_tab_bounds())
    }

    fn reorder_preview_has_effect(preview: &TabReorderPreview, tab_count: usize) -> bool {
        let from_index = preview.dragged_tab.from_index;
        if from_index >= tab_count {
            return false;
        }

        let final_index = Self::final_index_for_slot(from_index, preview.insert_slot);
        final_index < tab_count && final_index != from_index
    }

    fn dragged_tab_shift_width(&self, preview: &TabReorderPreview) -> f32 {
        self.current_tab_bounds()
            .get(preview.dragged_tab.from_index)
            .map(|bounds| {
                let width: f32 = bounds.size.width.into();
                // 重排让位的距离必须包含真实的标签间距：编辑器栏是 4，
                // 终端托盘是 3。差这 1px，重排时让位的标签会与落点差一点，
                // 累积在多个标签上就是肉眼可见的错位。
                let gap = if self.compact {
                    EDITOR_TAB_GAP_PX
                } else {
                    TRAY_GAP_PX
                };
                width + gap
            })
            .unwrap_or(TAB_REORDER_FALLBACK_WIDTH_PX)
    }

    fn tab_offset_for_preview(&self, preview: Option<&TabReorderPreview>, index: usize) -> f32 {
        let Some(preview) = preview else {
            return 0.0;
        };

        if !Self::reorder_preview_has_effect(preview, self.tabs.len()) {
            return 0.0;
        }

        let from_index = preview.dragged_tab.from_index;
        let to_index = Self::final_index_for_slot(from_index, preview.insert_slot);
        let shift = self.dragged_tab_shift_width(preview);
        reorder_offset(from_index, to_index, index, shift)
    }

    fn tab_opacity_for_preview(&self, preview: Option<&TabReorderPreview>, index: usize) -> f32 {
        let Some(preview) = preview else {
            return 1.0;
        };

        if Self::reorder_preview_has_effect(preview, self.tabs.len())
            && index == preview.dragged_tab.from_index
        {
            TAB_REORDER_DRAGGED_TAB_OPACITY
        } else {
            1.0
        }
    }
}

crate::impl_focusable!(TabBar);

impl TabBar {
    /// 右键菜单动作的统一监听器：取用并清除 `context_menu_tab_id`，
    /// 避免过期 id 被后续 action 误用。
    fn context_menu_action_listener<A: Action>(
        cx: &Context<Self>,
        callback: OptionalTabCallback,
    ) -> impl Fn(&A, &mut Window, &mut App) + 'static {
        cx.listener(move |this, _: &A, window, cx| {
            let tab_id = this.context_menu_tab_id.take();
            if let (Some(callback), Some(tab_id)) = (callback.as_ref(), tab_id) {
                callback(tab_id, window, cx);
            }
        })
    }

    /// 标签列表滚动容器：拖拽/落点处理 + 标签与插入预览子元素
    fn render_tab_list(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let on_tab_reorder = self.on_tab_reorder.clone();
        let on_panel_drop = self.on_panel_drop.clone();
        let panel_drop_preview = self.panel_drop_preview.clone();
        let theme = cx.theme().ui;
        // 当前标签的胶囊底色直接取终端标签那一套（`tray.selected`，悬停用
        // `tray.hover`）：两处标签栏因此永远是同一块颜色，不靠两套主题令牌
        // 各自漂移。
        let tray = Self::tray_colors(theme);
        let dragged_id = self
            .reorder_preview
            .as_ref()
            .map(|preview| preview.dragged_tab.tab_id.clone());

        let mut children: Vec<AnyElement> =
            Vec::with_capacity(self.tabs.len() + usize::from(panel_drop_preview.is_some()));
        for index in 0..=self.tabs.len() {
            if let Some(preview) = panel_drop_preview
                .as_ref()
                .filter(|preview| preview.insert_index == index)
            {
                children.push(Self::render_panel_drop_preview(
                    theme,
                    Self::tray_colors(theme),
                    preview,
                    px(TAB_WIDTH_PX),
                ));
            }
            if let Some(tab) = self.tabs.get(index) {
                let show_divider = should_draw_tab_divider(
                    index,
                    &self.tabs,
                    self.active_tab_id.as_ref(),
                    self.hovered_tab_id.as_ref(),
                    dragged_id.as_ref(),
                );
                children.push(self.render_tab(tab, index, tray, show_divider, cx));
            }
        }

        div()
            .id("tab-list-container")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(EDITOR_TAB_GAP_PX))
            .h_full()
            .on_drag_move::<DraggedPanel>(cx.listener(|this, event, _window, cx| {
                this.handle_panel_drag_move(event, cx);
            }))
            .on_drag_move::<DraggedTab>(cx.listener(|this, event, _window, cx| {
                this.handle_tab_drag_move(event, cx);
            }))
            // 拖拽重排：由 drag_move 维护的中点插入位直接应用。
            // 抖动兜底：GPUI 的拖拽启动阈值只有 2px（逻辑像素），在 1x 外接屏上
            // 等于 2 个物理像素，手部微抖就会把一次点击变成拖拽——on_click 被
            // 取消，而落点仍在原位、重排又是 no-op，看起来就是“点了没反应”
            // （还会短暂闪出跟随鼠标的拖拽预览）。此时落点无实际位移，等价于
            // 一次点击，直接补发 on_tab_click。
            .on_drop(cx.listener({
                let on_tab_reorder = on_tab_reorder.clone();
                let on_tab_click = self.on_tab_click.clone();
                move |this, dragged: &DraggedTab, window, cx| {
                    cx.stop_propagation();

                    let insert_slot = this
                        .reorder_preview
                        .as_ref()
                        .filter(|preview| preview.dragged_tab.tab_id == dragged.tab_id)
                        .map(|preview| preview.insert_slot);

                    // 只对本栏仍存在的标签补点击：外来 TabBar 的拖拽、已关闭的
                    // 标签一律放行，避免把未知 id 喂给 on_tab_click。
                    let is_own_tab = this.tabs.iter().any(|t| t.id == dragged.tab_id);
                    let fire_click_as_fallback = |window: &mut Window, cx: &mut Context<TabBar>| {
                        if is_own_tab && let Some(ref on_click) = on_tab_click {
                            on_click(dragged.tab_id.clone(), window, cx);
                        }
                    };

                    if let Some(insert_slot) = insert_slot {
                        let did_reorder = this.apply_tab_reorder(dragged, insert_slot);
                        this.reset_tab_reorder_preview(cx);

                        if let Some(ref callback) = on_tab_reorder
                            && did_reorder.is_some()
                        {
                            callback(dragged.clone(), insert_slot, cx);
                        } else if did_reorder.is_none() {
                            fire_click_as_fallback(window, cx);
                        }
                    } else {
                        this.clear_tab_reorder_preview(cx);
                        // 拖拽启动后没有任何 drag_move（抖动极小、按下后原地释放）：
                        // 同样视为点击。
                        fire_click_as_fallback(window, cx);
                    }
                }
            }))
            .on_drop(cx.listener({
                let on_panel_drop = on_panel_drop.clone();
                move |this, dragged: &DraggedPanel, window, cx| {
                    let insert_index = this
                        .panel_drop_preview
                        .as_ref()
                        .map(|preview| preview.insert_index);

                    this.reset_panel_drop_preview(cx);
                    cx.stop_propagation();

                    if let Some(ref callback) = on_panel_drop {
                        callback(dragged.clone(), insert_index, window, cx);
                    }
                }
            }))
            .flex_1()
            .overflow_x_scroll()
            .track_scroll(&self.scroll_handle)
            .children(children)
    }

    /// 渲染单个编辑器标签（含重排补间动画包装）。
    ///
    /// 视觉对齐 Winc 顶栏：当前标签是与终端标签同款的实心胶囊
    /// （`tray.selected`，圆角 13，不画高亮描边），未选中标签悬停时铺终端
    /// 标签同款的 `tray.hover`；相邻的普通标签之间画一条短竖线，当前 /
    /// 悬停 / 拖动中的标签两侧不画（它们自己已经有底色，竖线会粘在底色上）。
    /// 宽度贴合文件名，右端固定留出关闭槽，标签不会因为悬停而左右跳动。
    fn render_tab(
        &self,
        tab: &TabItem,
        index: usize,
        tray: TrayColors,
        show_divider: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().ui;
        let tab_id = tab.id.clone();
        let is_active = self.active_tab_id.as_ref() == Some(&tab.id);
        let is_hovered = self.hovered_tab_id.as_ref() == Some(&tab.id);
        let label = tab.label.clone();

        let start_offset =
            self.tab_offset_for_preview(self.previous_reorder_preview.as_ref(), index);
        let end_offset = self.tab_offset_for_preview(self.reorder_preview.as_ref(), index);
        let start_opacity =
            self.tab_opacity_for_preview(self.previous_reorder_preview.as_ref(), index);
        let end_opacity = self.tab_opacity_for_preview(self.reorder_preview.as_ref(), index);

        let divider_color = theme.text_subtle.opacity(0.5);
        let debug_selector_id = tab_id.clone();
        let tab_inner = div()
            .id(tab_id.clone())
            .debug_selector(move || debug_selector_id.to_string())
            .relative()
            .h(px(EDITOR_TAB_HEIGHT_PX))
            .min_w(px(EDITOR_TAB_MIN_WIDTH_PX))
            .max_w(px(EDITOR_TAB_MAX_WIDTH_PX))
            .pl(px(EDITOR_TAB_PADDING_LEFT_PX))
            .pr(px(EDITOR_TAB_PADDING_RIGHT_PX))
            .flex()
            .flex_shrink_0()
            .items_center()
            .rounded(px(EDITOR_TAB_RADIUS_PX))
            .border_1()
            // 编辑器选中标签不画高亮描边，只靠底色浮起来；保留 1px 透明
            // 边框占位，悬停 / 选中切换时内容不会横向跳 1px。
            .border_color(gpui::transparent_black())
            .bg(if is_active {
                tray.selected
            } else {
                gpui::transparent_black()
            })
            .when(!is_active, move |this| {
                // 悬停与当前标签共用终端那一套颜色：`tray.hover` /
                // `tray.selected`。两处标签栏的交互反馈因此完全一致。
                this.hover(move |style| style.bg(tray.hover))
            })
            .when(show_divider, move |this| {
                this.child(
                    div()
                        .absolute()
                        .left(px(-(EDITOR_TAB_GAP_PX / 2.0 + 0.5)))
                        .top(px(
                            (EDITOR_TAB_HEIGHT_PX - EDITOR_TAB_DIVIDER_HEIGHT_PX) / 2.0
                        ))
                        .w(px(1.0))
                        .h(px(EDITOR_TAB_DIVIDER_HEIGHT_PX))
                        .bg(divider_color),
                )
            })
            .on_hover(cx.listener({
                let tab_id = tab_id.clone();
                move |this, hovered: &bool, _window, cx| {
                    let next = hovered.then(|| tab_id.clone());
                    if this.hovered_tab_id != next {
                        this.hovered_tab_id = next;
                        cx.notify();
                    }
                }
            }))
            .on_drag(
                DraggedTab {
                    tab_id: tab_id.clone(),
                    from_index: index,
                },
                {
                    let label = label.clone();
                    move |_drag_data, position, window, cx| {
                        cx.stop_propagation();
                        let preview = DragPreview::new(label.clone(), position, window, cx);
                        cx.new(move |_cx| preview)
                    }
                },
            )
            .child(self.render_tab_icon_slot(tab, is_active, cx))
            .child(Self::render_tab_label(tab, is_active, theme))
            .child(Self::render_tab_close_slot(
                tab,
                is_active,
                is_hovered,
                theme,
                tray,
                self.on_tab_close.clone(),
                cx,
            ))
            .on_click(cx.listener({
                let on_tab_click = self.on_tab_click.clone();
                let tab_id = tab_id.clone();
                move |_this, _event: &gpui::ClickEvent, window, cx| {
                    if let Some(ref callback) = on_tab_click {
                        callback(tab_id.clone(), window, cx);
                    }
                }
            }))
            // 左键：阻止冒泡到 TitleBar 触发窗口拖拽
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            // 中键关闭标签（浏览器/终端通用习惯）
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener({
                    let on_tab_close = self.on_tab_close.clone();
                    let tab_id = tab_id.clone();
                    move |_this, _event, window, cx| {
                        if let Some(ref callback) = on_tab_close {
                            callback(tab_id.clone(), window, cx);
                        }
                    }
                }),
            )
            // 注意：这里曾经有个手动 Right 监听器负责记录被右键的 tab，
            // 但 ContextMenu 包装器在 window 层先收到右键并 stop_propagation，
            // 行内监听器永远收不到——记录点已搬进下方构建闭包（自带 tab_id）。
            .context_menu(format!("tab-menu-{}", tab_id), {
                let tab_id = tab_id.clone();
                let on_context_menu = self.on_context_menu.clone();
                // 注意：ContextMenu 包装器在 window 层先收到右键并 stop_propagation，
                // 上面的行内 Right 监听器收不到事件——这里是唯一可靠的记录点：
                // 构建闭包自带本次右键的 tab_id（defer 一帧后执行，无竞态）。
                let tabs = cx.entity();
                move |menu: PopupMenu, window, cx| {
                    tabs.update(cx, |bar, _| {
                        bar.context_menu_tab_id = Some(tab_id.clone());
                    });
                    if let Some(ref cb) = on_context_menu {
                        cb(tab_id.clone(), menu, window, cx)
                    } else {
                        menu
                    }
                }
            });

        let needs_animation = start_offset != end_offset || start_opacity != end_opacity;
        if needs_animation {
            let animation_id = format!("tab-reorder-{}-{}", tab_id, self.reorder_animation_epoch);

            div()
                .child(tab_inner)
                .flex_shrink_0()
                .with_animation(
                    animation_id,
                    Animation::new(Duration::from_millis(TAB_REORDER_ANIMATION_DURATION_MS))
                        .with_easing(ease_out_quint()),
                    move |this, delta| {
                        let offset = start_offset + (end_offset - start_offset) * delta;
                        let opacity = start_opacity + (end_opacity - start_opacity) * delta;
                        this.left(px(offset)).opacity(opacity)
                    },
                )
                .into_any_element()
        } else {
            tab_inner.into_any_element()
        }
    }

    /// 标签左侧的图标 / loading 槽位。
    ///
    /// 关闭按钮已经搬到标签右端（见 [`Self::render_tab_close_slot`]），这里
    /// 只负责图标：悬停时图标不会消失，标签的宽度也就不会因为鼠标移入而
    /// 变化。槽位固定 16px，没有图标时也占位，保证所有标签的文字起点一致。
    fn render_tab_icon_slot(
        &self,
        tab: &TabItem,
        is_active: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().ui;
        let icon = tab.icon;
        let icon_color = if is_active {
            theme.text
        } else {
            theme.text_muted
        };

        let content = if tab.is_loading {
            svg()
                .size(px(EDITOR_TAB_ICON_SIZE_PX))
                .text_color(icon_color)
                .path(Icon::Loader.path())
                .with_animation(
                    format!("tab-loading-{}", tab.id),
                    Animation::new(Duration::from_millis(800))
                        .repeat()
                        .with_easing(ease_in_out),
                    |this, delta| {
                        this.with_transformation(Transformation::rotate(percentage(delta)))
                    },
                )
                .into_any_element()
        } else if let Some(Icon::AgentIcon {
            path,
            rgb,
            accent_rgb,
        }) = icon
        {
            // agent 图标压过一切：跑着 agent 的 tab，「这是哪个 agent、它现在
            // 在干嘛」永远比「什么类型的 panel」更重要。这个分支必须排在下面
            // 的通用 icon 分支之前——`AgentIcon` 也是一个 `Icon`。
            //
            // 编辑器栏会拒绝 agent 状态（`set_accepts_agent_state(false)`），
            // 这里保留通用处理只是为了 TabBar 的两种渲染路径共用同一套图标
            // 语义，不表示编辑器标签会出现 agent。
            let surface = if is_active {
                theme.tab_active_background
            } else {
                theme.tab_bar_background
            };
            Self::render_agent_icon_slot(
                path,
                rgb,
                accent_rgb,
                tab.agent_status,
                surface,
                theme.border,
            )
        } else if let Some(icon) = icon {
            svg()
                .size(px(EDITOR_TAB_ICON_SIZE_PX))
                .text_color(icon_color)
                .path(icon.path())
                .into_any_element()
        } else {
            div().into_any_element()
        };

        div()
            .flex_none()
            .w(px(EDITOR_TAB_ICON_SIZE_PX))
            .h(px(EDITOR_TAB_ICON_SIZE_PX))
            .flex()
            .items_center()
            .justify_center()
            .child(content)
            .into_any_element()
    }

    /// agent 图标 + 右下角状态点。
    ///
    /// 与 tty7 一致：品牌色圆盘承载单色剪影，不能把圆盘色当成图形色。
    ///
    /// 状态点用 `absolute()` 压在图标右下角：不占布局空间，所以图标仍然
    /// 居中在自己的 16px 槽位里，有没有状态点都不会让标签左右抖动。
    fn render_agent_icon_slot(
        path: &'static str,
        rgb_value: u32,
        accent_rgb: u32,
        status: Option<AgentStatus>,
        surface: gpui::Hsla,
        border: gpui::Hsla,
    ) -> AnyElement {
        let dot = status.and_then(agent_dot);

        div()
            .relative()
            .size(px(ICON_SIZE_PX))
            .child(
                div()
                    .size(px(ICON_SIZE_PX))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(rgb(accent_rgb))
                    .when(agent_disc_needs_edge(accent_rgb, surface), |disc| {
                        disc.border_1().border_color(border)
                    })
                    .child(
                        svg()
                            .size(px(ICON_SIZE_PX * 0.54))
                            .text_color(rgb(rgb_value))
                            .path(path),
                    ),
            )
            .when_some(dot, |this, (dot_rgb_value, shape)| {
                this.child(
                    div()
                        .absolute()
                        .right_0()
                        .bottom_0()
                        .size(px(AGENT_DOT_SIZE_PX))
                        .rounded_full()
                        // Hollow：只描边、中心透明，与实心点形成形状差异。
                        // 描边宽度取 1px——6px 的环再粗就糊成实心了。
                        .when(shape == AgentDot::Filled, |this| {
                            this.bg(rgb(dot_rgb_value))
                        })
                        .when(shape == AgentDot::Hollow, |this| {
                            this.border_1().border_color(rgb(dot_rgb_value))
                        }),
                )
            })
            .into_any_element()
    }

    /// 标签文件名：宽度贴合内容，最长到 [`EDITOR_TAB_LABEL_MAX_PX`]，超出截短。
    ///
    /// 不再在文字前画未保存圆点：圆点和关闭按钮共用右端槽位（见
    /// [`Self::render_tab_close_slot`]），这是 Winc 顶栏的做法——文件名
    /// 从图标右侧一个固定位置开始，切换标签时文字不会左右跳。
    fn render_tab_label(tab: &TabItem, is_active: bool, theme: UiTheme) -> Div {
        div()
            .ml(px(EDITOR_TAB_ICON_GAP_PX))
            .min_w_0()
            .max_w(px(EDITOR_TAB_LABEL_MAX_PX))
            .truncate()
            .text_size(px(EDITOR_TAB_TEXT_PX))
            .text_color(if is_active {
                theme.text
            } else {
                theme.text_muted
            })
            .child(tab.label.clone())
    }

    /// 标签右端槽位：需关注红点 / 未保存灰点 / 关闭按钮 / 空位，共用同一块宽度。
    ///
    /// 规则与 Winc 顶栏一致：
    /// - 有「需关注」（后台铃 / agent 跑完一回合）且鼠标不在标签上 → 红点；
    /// - 有未保存改动且鼠标不在标签上 → 灰点（当前标签也显示，提示未保存）；
    /// - 否则，悬停或当前标签 → 关闭按钮；
    /// - 其余情况留空，但**占同样的宽度**，标签不会因为悬停而变宽。
    fn render_tab_close_slot(
        tab: &TabItem,
        is_active: bool,
        is_hovered: bool,
        theme: UiTheme,
        tray: TrayColors,
        on_tab_close: OptionalTabCallback,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab_id = tab.id.clone();
        let show_attention = should_show_attention_dot(tab);
        let show_close = is_hovered || is_active;
        let show_modified = tab.is_modified && !is_hovered;

        let content = if show_attention && !is_hovered {
            div()
                .size(px(EDITOR_TAB_MODIFIED_DOT_PX))
                .flex_none()
                .rounded_full()
                .bg(theme.error)
                .into_any_element()
        } else if show_modified {
            div()
                .size(px(EDITOR_TAB_MODIFIED_DOT_PX))
                .flex_none()
                .rounded_full()
                .bg(if is_active {
                    theme.text
                } else {
                    theme.text_muted.opacity(0.7)
                })
                .into_any_element()
        } else if show_close {
            div()
                .id(format!("tab-close-{}", tab_id))
                .debug_selector(|| "tab-close".into())
                .size(px(EDITOR_TAB_CLOSE_SIZE_PX))
                .flex_none()
                .rounded(px(4.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |style| style.bg(tray.hover))
                .child(
                    svg()
                        .size(px(EDITOR_TAB_CLOSE_GLYPH_PX))
                        .text_color(if is_active {
                            theme.text
                        } else {
                            theme.text_muted
                        })
                        .path(Icon::WindowClose.path()),
                )
                // 必须在 mouse_down 上直接关闭并停冒泡：标签整块挂了
                // `.on_drag`，按下后只要指针抖动超过 2px（1x 屏上是 2 个
                // 物理像素）就会升级成拖标签，`on_click` 被取消、松手落在
                // 原标签又按「拖拽回原位补点击」处理，于是关闭按钮点不动。
                // 在按下时停传播并触发关闭，既阻止父标签进入拖拽候选，也
                // 避免抖动导致关闭失效。
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(move |_this, _event: &gpui::MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        if let Some(ref callback) = on_tab_close {
                            callback(tab_id.clone(), window, cx);
                        }
                    }),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };

        div()
            .ml_auto()
            .pl(px(EDITOR_TAB_CLOSE_GAP_PX))
            .flex_none()
            .w(px(EDITOR_TAB_CLOSE_GAP_PX + EDITOR_TAB_CLOSE_SIZE_PX))
            .h(px(EDITOR_TAB_CLOSE_SIZE_PX))
            .flex()
            .items_center()
            .justify_center()
            .child(content)
            .into_any_element()
    }

    /// Panel 拖入时的插入位置预览
    fn render_panel_drop_preview(
        theme: UiTheme,
        tray: TrayColors,
        preview: &PanelDropPreview,
        tab_width: Pixels,
    ) -> AnyElement {
        // 插入预览就是"落成后的那个标签"：同一个 body、同宽同高同圆角，
        // 只把底色换成淡淡的强调色、整体降一点透明度表示"还没落地"。
        //
        // 这张预览原来是一个自制的窄胶囊（高 30、宽随文字、圆角 8），
        // 与托盘标签完全不是一个东西——拖到标签中间时会看到一条明显的
        // 窄条，落点宽度也按它算，所以插进去以后标签宽度全乱。
        let visual = TrayTabVisual {
            program: preview.program.clone(),
            tiles: vec![preview.program.clone()],
            title: preview.tab_label.clone(),
            cwd: SharedString::default(),
            is_modified: false,
            needs_attention: false,
            dot: None,
            streaming: false,
            agent_accent_rgb: None,
            // 关键：与普通标签一样**不是选中态**，宽度取**托盘里标签的
            // 实际宽度**而不是名义 260——多标签时标签会被压缩到 96px 下限，
            // 预览却按 260 画，插进去之前看到的就是一条比谁都宽的黑洞。
            is_active: false,
            width: tab_width,
            animation_key: SharedString::from(format!("panel-drop-{}", preview.insert_index)),
        };
        div()
            .id(format!("panel-drop-preview-{}", preview.insert_index))
            .opacity(0.65)
            .child(render_tray_tab_body(&visual, tray, theme, None, false))
            .into_any_element()
    }

    /// 新建标签按钮 - 放在滚动区域外面，始终可见
    fn render_new_tab_button(theme: UiTheme, on_new_tab: NewTabCallback) -> Stateful<Div> {
        div()
            .id("new-tab-btn")
            .w(px(NEW_TAB_BUTTON_SIZE_PX))
            .h(px(NEW_TAB_BUTTON_SIZE_PX))
            .flex()
            .flex_shrink_0()
            .ml_1()
            .mr_3()
            .items_center()
            .justify_center()
            .rounded(px(999.0))
            .cursor_pointer()
            .hover(move |style| style.bg(theme.tab_hover_background))
            .child(
                svg()
                    .size(px(ICON_SIZE_PX))
                    .text_color(theme.icon_muted)
                    .path(Icon::Plus.path()),
            )
            .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                on_new_tab(window, cx);
            })
    }
}

impl TabBar {
    /// 紧凑模式（编辑器标签栏）的渲染：Winc 顶栏风格的文件标签。
    ///
    /// 终端标签栏换成 herdr 的托盘样式（见 [`Self::render_tray`]）之后，
    /// 编辑器栏保持文件标签的形态：它显示的是文件，不是「终端里跑着什么程序」，
    /// 套用程序方块与 260px 宽标签只会让人误读。
    fn render_compact(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().ui;
        let on_panel_drop = self.on_panel_drop.clone();

        let new_tab_button = self
            .on_new_tab
            .clone()
            .map(|on_new_tab| Self::render_new_tab_button(theme, on_new_tab));

        div()
            .id(self.id.clone())
            .h_full()
            .w_full()
            .flex()
            .items_center()
            // 标签栏背景：编辑器悬浮面板内需透明以透出玻璃材质；窗口标题栏
            // 场景与 island 的 frame 底色一致，不能在标题栏上盖一块异色。
            .bg(if self.transparent_bg {
                gpui::transparent_black()
            } else {
                cx.theme().island_frame_background()
            })
            .overflow_hidden()
            .pt(if self.compact {
                px(2.0)
            } else if self.transparent_bg {
                px(4.)
            } else {
                px(5.)
            })
            .pb(if self.compact {
                px(2.0)
            } else if self.transparent_bg {
                px(4.)
            } else {
                px(3.)
            })
            // 阻止 TabBar 区域的鼠标事件冒泡到 TitleBar，防止触发窗口拖拽
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|_, _, _, cx| {
                    cx.stop_propagation();
                }),
            )
            // TabBar 整体接受 DraggedPanel drop（落点在标签列表之外时的兜底）
            .on_drop(cx.listener({
                let on_panel_drop = on_panel_drop.clone();
                move |this, dragged: &DraggedPanel, window, cx| {
                    let insert_index = this
                        .panel_drop_preview
                        .as_ref()
                        .map(|preview| preview.insert_index);
                    this.reset_panel_drop_preview(cx);
                    if let Some(ref callback) = on_panel_drop {
                        callback(dragged.clone(), insert_index, window, cx);
                    }
                }
            }))
            .on_action(Self::context_menu_action_listener::<CopyTabAddress>(
                cx,
                self.on_tab_copy_address.clone(),
            ))
            .on_action(Self::context_menu_action_listener::<DuplicateTab>(
                cx,
                self.on_tab_duplicate.clone(),
            ))
            .on_action(Self::context_menu_action_listener::<ReconnectTab>(
                cx,
                self.on_tab_reconnect.clone(),
            ))
            .on_action(Self::context_menu_action_listener::<LegacyReconnectTab>(
                cx,
                self.on_tab_reconnect_legacy.clone(),
            ))
            .child(
                // 外层容器：横向布局滚动区 + 新建按钮
                div()
                    .id("tab-bar-outer")
                    .flex()
                    .flex_row()
                    .items_center()
                    .h_full()
                    .w_full()
                    .child(self.render_tab_list(cx))
                    .children(new_tab_button),
            )
            .into_any_element()
    }

    /// herdr Terminals LAYOUT 的顶栏标签：一条可横向滚动的「托盘」，
    /// 里面是间距 3px、圆角 13px 的标签，选中的那块抬起来。
    ///
    /// 与旧版标签栏的区别（都是 herdr 的取舍，不是随手改的尺寸）：
    /// - 标签**等宽**（`w(260)` + `flex_shrink(1)` + `min_w(0)`）：外壳不随内容
    ///   抖动，切换标签时标签条不会左右蹦；这也是 herdr 敢把 cwd 画在标签里的前提。
    /// - 选中态靠**底色 + 1px 描边**，未选中只有 hover 时的一点高光，两者不会
    ///   看成同一种状态。
    /// - 左侧方块是「程序」（vim / node / claude），不是「操作系统」：图标、
    ///   底色、名字全部来自 `crate::programs`，与 herdr 的 `tile()` 一致。
    /// - 关闭按钮**常驻占位、hover 才显形**，且与程序方块分处两端：herdr 是
    ///   让方块在被悬停时变成 X，但那会让「点标签左侧」变成「关掉这个标签」，
    ///   手一抖就关掉正在看的东西，这里有意不跟。
    fn render_tray(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().ui;
        let tray = Self::tray_colors(theme);
        let on_panel_drop = self.on_panel_drop.clone();

        // 插入预览要占「落成后那个标签」的位置与宽度。标签在托盘里会被
        // 压缩（多标签时贴着 `TAB_MIN_WIDTH_PX` 下限），所以取已有标签的
        // 实际布局宽度；一个标签都没有时退回名义宽度。
        let tab_width = self
            .current_tab_bounds()
            .first()
            .map(|bounds| bounds.size.width)
            .filter(|width| *width > px(0.0))
            .unwrap_or(px(TAB_WIDTH_PX));

        let mut tabs: Vec<AnyElement> =
            Vec::with_capacity(self.tabs.len() + usize::from(self.panel_drop_preview.is_some()));
        // `0..=len`：插入位可以等于 `len`（追加到末尾）。少遍历这一格，
        // 拖到最右边时预览根本不画，用户会以为"拖不进去"。
        for index in 0..=self.tabs.len() {
            if let Some(preview) = self
                .panel_drop_preview
                .as_ref()
                .filter(|preview| preview.insert_index == index)
            {
                tabs.push(Self::render_panel_drop_preview(
                    theme, tray, preview, tab_width,
                ));
            }
            if let Some(tab) = self.tabs.get(index) {
                tabs.push(self.render_tray_tab(tab, index, tray, cx));
            }
        }

        div()
            .id(self.id.clone())
            .h_full()
            .w_full()
            .flex()
            .items_center()
            .gap(px(8.0))
            // 左键不冒泡到标题栏：否则点标签会先被标题栏当成「按在拖拽区」，
            // 触发窗口移动（macOS 上还会抢走双击）。
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_drop(cx.listener({
                let on_panel_drop = on_panel_drop.clone();
                move |this, dragged: &DraggedPanel, window, cx| {
                    let insert_index = this
                        .panel_drop_preview
                        .as_ref()
                        .map(|preview| preview.insert_index);
                    this.reset_panel_drop_preview(cx);
                    if let Some(ref callback) = on_panel_drop {
                        callback(dragged.clone(), insert_index, window, cx);
                    }
                }
            }))
            .on_action(Self::context_menu_action_listener::<CopyTabAddress>(
                cx,
                self.on_tab_copy_address.clone(),
            ))
            .on_action(Self::context_menu_action_listener::<DuplicateTab>(
                cx,
                self.on_tab_duplicate.clone(),
            ))
            .on_action(Self::context_menu_action_listener::<ReconnectTab>(
                cx,
                self.on_tab_reconnect.clone(),
            ))
            .on_action(Self::context_menu_action_listener::<LegacyReconnectTab>(
                cx,
                self.on_tab_reconnect_legacy.clone(),
            ))
            // 左侧「空间胶囊」：herdr 用一个胶囊显示当前 space 并点开选择器。
            // deepterm 的对应概念是**标签页组**，胶囊显示组名、点开分组选择器。
            // 没接回调时整块不出现（例如单组场景），保持标签条贴左。
            .when_some(
                self.on_workspace_chip
                    .clone()
                    .zip(self.workspace_chip_label.clone()),
                |this, (callback, label)| {
                    this.child(
                        div()
                            .id("workspace-chip")
                            .flex_none()
                            .h(px(30.0))
                            .pl(px(10.0))
                            .pr(px(12.0))
                            .gap(px(8.0))
                            .flex()
                            .items_center()
                            .rounded_full()
                            .bg(tray.chip)
                            .cursor_pointer()
                            .hover(move |style| style.bg(tray.hover))
                            .child(
                                svg()
                                    .size(px(15.0))
                                    .text_color(tray.dim)
                                    .path(Icon::Stack.path()),
                            )
                            .child(
                                div()
                                    .max_w(px(160.0))
                                    .truncate()
                                    .text_size(px(13.0))
                                    .text_color(tray.text)
                                    .child(label),
                            )
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(move |_event, window, cx| {
                                cx.stop_propagation();
                                callback(window, cx);
                            }),
                    )
                },
            )
            .child(
                // 托盘：标签列表的底，`p(3)` + `gap(3)` + 圆角 16 —— herdr 的
                // 「一条胶囊槽里嵌着胶囊标签」。
                div()
                    .id("tab-tray")
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_shrink_1()
                    .min_w_0()
                    // 高度取「36 与父高度」的较小者：标题栏标准高 44，托盘 36；
                    // 但若被塞进更矮的容器（测试窗口、紧凑布局）也不能溢出，
                    // 否则垂直居中后内容被裁掉、标签点不中。
                    .h(px(TRAY_HEIGHT_PX))
                    .max_h_full()
                    .p(px(TRAY_PADDING_PX))
                    .gap(px(TRAY_GAP_PX))
                    .flex_nowrap()
                    .rounded(px(TRAY_RADIUS_PX))
                    .bg(tray.tray)
                    // 溢出滚动**挂在托盘自身**：它宽度是内容推出来的（`flex_shrink_1`
                    // + `min_w_0` 才是上限），套一层 `flex_1` 的内层容器会让托盘在
                    // 「内容宽度 ↔ 弹性子项宽度」之间循环求解，实测解出来是 0 宽，
                    // 标签永远点不到。
                    .overflow_x_scroll()
                    .track_scroll(&self.scroll_handle)
                    .on_drag_move::<DraggedPanel>(cx.listener(|this, event, _window, cx| {
                        this.handle_panel_drag_move(event, cx);
                    }))
                    .on_drag_move::<DraggedTab>(cx.listener(|this, event, _window, cx| {
                        this.handle_tab_drag_move(event, cx);
                    }))
                    .on_drop(cx.listener({
                        let on_tab_reorder = self.on_tab_reorder.clone();
                        let on_tab_click = self.on_tab_click.clone();
                        move |this, dragged: &DraggedTab, window, cx| {
                            cx.stop_propagation();
                            let insert_slot = this
                                .reorder_preview
                                .as_ref()
                                .filter(|preview| preview.dragged_tab.tab_id == dragged.tab_id)
                                .map(|preview| preview.insert_slot);
                            let is_own_tab = this.tabs.iter().any(|t| t.id == dragged.tab_id);
                            let fire_click_as_fallback =
                                |window: &mut Window, cx: &mut Context<TabBar>| {
                                    if is_own_tab && let Some(ref on_click) = on_tab_click {
                                        on_click(dragged.tab_id.clone(), window, cx);
                                    }
                                };
                            if let Some(insert_slot) = insert_slot {
                                let did_reorder = this.apply_tab_reorder(dragged, insert_slot);
                                this.reset_tab_reorder_preview(cx);
                                if let Some(ref callback) = on_tab_reorder
                                    && did_reorder.is_some()
                                {
                                    callback(dragged.clone(), insert_slot, cx);
                                } else if did_reorder.is_none() {
                                    fire_click_as_fallback(window, cx);
                                }
                            } else {
                                this.clear_tab_reorder_preview(cx);
                                fire_click_as_fallback(window, cx);
                            }
                        }
                    }))
                    .children(tabs),
            )
            // 托盘右侧的弹性留白：标签条不铺满整行，空隙留给窗口拖拽
            // （TitleBar 的拖拽区在 TabBar 之后，这里只是不让标签条吃掉它）。
            // `min_w_0` 是必须的：否则这块留白会把托盘挤到最小内容宽度以下。
            .child(div().flex_1().min_w_0().h_full())
            // 右侧「新建标签」图标按钮（herdr 的 iconButton）。
            //
            // herdr 在这个位置还有第二个按钮（命令面板 `app.palette`）。
            // deepterm 没有命令面板，硬凑一个按钮只会多出一个来路不明的
            // 图标——设置入口本来就在侧边栏，这里不复制一份。
            .when_some(self.on_new_tab.clone(), |this, callback| {
                this.child(Self::render_tray_icon_button(
                    "tm-new",
                    Icon::Plus,
                    tray,
                    callback,
                ))
            })
            .into_any_element()
    }

    /// 托盘右侧的图标按钮（herdr 的 `iconButton`）：17px 图形、7px 内边距、
    /// 8px 圆角，hover 时浮出一块底色。
    fn render_tray_icon_button(
        id: &'static str,
        icon: Icon,
        tray: TrayColors,
        on_click: NewTabCallback,
    ) -> AnyElement {
        div()
            .id(id)
            .flex_none()
            .p(px(7.0))
            .rounded(px(8.0))
            .cursor_pointer()
            .hover(move |style| style.bg(tray.chip))
            .child(svg().size(px(17.0)).text_color(tray.dim).path(icon.path()))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |_event, window, cx| {
                cx.stop_propagation();
                on_click(window, cx);
            })
            .into_any_element()
    }

    /// 托盘里的单个标签（herdr `terminals-bar` 的 `tab()`）。
    ///
    /// 布局：`[程序方块] [名字 (flex_none)] [目录 (truncate)]`，右侧 hover 时
    /// 让方块变成关闭按钮——与 herdr「图标位置显示关闭」的取舍一致：不额外
    /// 占宽，标签等宽也不抖。
    fn render_tray_tab(
        &self,
        tab: &TabItem,
        index: usize,
        tray: TrayColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().ui;
        let tab_id = tab.id.clone();
        let is_active = self.active_tab_id.as_ref() == Some(&tab.id);
        let is_hovered = self.hovered_tab_id.as_ref() == Some(&tab_id);

        let start_offset =
            self.tab_offset_for_preview(self.previous_reorder_preview.as_ref(), index);
        let end_offset = self.tab_offset_for_preview(self.reorder_preview.as_ref(), index);
        let start_opacity =
            self.tab_opacity_for_preview(self.previous_reorder_preview.as_ref(), index);
        let end_opacity = self.tab_opacity_for_preview(self.reorder_preview.as_ref(), index);

        // 标签本体**永远按名义宽度参与布局**（`TAB_WIDTH_PX` + `flex_shrink`），
        // 由托盘去压缩它。绝不能拿"上一帧量到的宽度"回填给自己：
        // 那是个自我固化的反馈环——一旦某帧被压到 96px，之后每帧都按
        // 96px 起算，`flex_shrink` 再也压不回 260，标签就永远窄着。
        // （曾经这么写过，表现是插入/删除标签后整排宽度再也回不去。）
        let visual = self.tray_tab_visual(tab, px(TAB_WIDTH_PX));

        // 只有**拖拽预览**需要实际宽度：它是脱离托盘的独立视图，没有
        // flex 容器帮它收缩，必须自己拿准上一帧的布局宽度，才不会比原标签宽。
        let actual_width = self
            .current_tab_bounds()
            .get(index)
            .map(|bounds| bounds.size.width)
            .filter(|width| *width > px(0.0))
            .unwrap_or(px(TAB_WIDTH_PX));
        let mut drag_visual = visual.clone();
        // 预览里的动画键加后缀：同一个标签在托盘与预览里同时存在，扫光 / 转圈
        // 的动画 id 必须唯一，否则两处争同一份动画状态。
        drag_visual.animation_key = SharedString::from(format!("drag-{}", tab_id));

        // 关闭槽是唯一带交互的部分：交给共用 body；预览里传 None，
        // 但 body 会留同样宽的空位，保证两边文字截断长度一致。
        let close = Self::render_tray_close_slot(
            tab_id.clone(),
            is_active,
            is_hovered,
            tray,
            self.on_tab_close.clone(),
            cx,
        );

        let tab_inner = render_tray_tab_body(&visual, tray, theme, Some(close), true)
            .id(tab_id.clone())
            .cursor_pointer()
            .on_hover(cx.listener({
                let tab_id = tab_id.clone();
                move |this, hovered: &bool, _window, cx| {
                    let next = hovered.then(|| tab_id.clone());
                    if this.hovered_tab_id != next {
                        this.hovered_tab_id = next;
                        cx.notify();
                    }
                }
            }))
            .on_drag(
                DraggedTab {
                    tab_id: tab_id.clone(),
                    from_index: index,
                },
                move |_drag_data, position, _window, cx| {
                    cx.stop_propagation();
                    let visual = drag_visual.clone();
                    let width = actual_width;
                    cx.new(move |_cx| DragPreview::tab(visual, width, position))
                },
            )
            .on_click(cx.listener({
                let on_tab_click = self.on_tab_click.clone();
                let tab_id = tab_id.clone();
                move |_this, _event: &gpui::ClickEvent, window, cx| {
                    if let Some(ref callback) = on_tab_click {
                        callback(tab_id.clone(), window, cx);
                    }
                }
            }))
            // 左键：阻止冒泡到标题栏触发窗口拖拽
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            // 中键关闭（浏览器/终端通用习惯）
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener({
                    let on_tab_close = self.on_tab_close.clone();
                    let tab_id = tab_id.clone();
                    move |_this, _event, window, cx| {
                        if let Some(ref callback) = on_tab_close {
                            callback(tab_id.clone(), window, cx);
                        }
                    }
                }),
            )
            .context_menu(format!("tab-menu-{}", tab_id), {
                let tab_id = tab_id.clone();
                let on_context_menu = self.on_context_menu.clone();
                let tabs = cx.entity();
                move |menu: PopupMenu, window, cx| {
                    tabs.update(cx, |bar, _| {
                        bar.context_menu_tab_id = Some(tab_id.clone());
                    });
                    if let Some(ref cb) = on_context_menu {
                        cb(tab_id.clone(), menu, window, cx)
                    } else {
                        menu
                    }
                }
            });

        let needs_animation = start_offset != end_offset || start_opacity != end_opacity;
        if needs_animation {
            let animation_id = format!("tab-reorder-{}-{}", tab_id, self.reorder_animation_epoch);
            return div()
                .child(tab_inner)
                .flex_shrink_0()
                .with_animation(
                    animation_id,
                    Animation::new(Duration::from_millis(TAB_REORDER_ANIMATION_DURATION_MS))
                        .with_easing(ease_out_quint()),
                    move |this, delta| {
                        let offset = start_offset + (end_offset - start_offset) * delta;
                        let opacity = start_opacity + (end_opacity - start_opacity) * delta;
                        this.left(px(offset)).opacity(opacity)
                    },
                )
                .into_any_element();
        }
        tab_inner.into_any_element()
    }

    /// 把一个标签的「长什么样」抽成快照：托盘渲染与拖拽预览共用。
    ///
    /// `width` 由调用方给：标签在托盘里允许被压缩，预览要按同一个宽度画，
    /// 否则一松手就「变宽了」。
    fn tray_tab_visual(&self, tab: &TabItem, width: Pixels) -> TrayTabVisual {
        // agent 回合状态点压在程序方块右上角（herdr 的 `tile()` 同款）。
        //
        // 「有没有方块」要看 `tiles`，不能只看 `tab.program`：标签现在画的是
        // `tiles`（多面板时是叠放列表），而 `tab.program` 只由旧的
        // `TabLabelChanged` / `AgentStateChanged` 事件维护，
        // `set_tab_panels` 有意不碰它。此前这里只判 `program.is_some()`，
        // 于是走过新路径的标签 `program` 为空、状态点永远画不出来。
        let has_tile = !tab.tiles.is_empty()
            || tab.program.is_some()
            || matches!(tab.icon, Some(Icon::AgentIcon { .. }));
        let dot = has_tile.then_some(tab.agent_status).flatten();
        // 叠放顺序由 `stacked_tiles` 定：选中的 panel 在最后 = 最上层。
        // 这里没有"面板选中索引"的信息（`TabBar` 只认识标签），所以按
        // `tiles` 的原序叠放；调用方（workspace）在写入 `tiles` 时已经把
        // 选中的那个排到了末尾。
        let tiles = tab.stacked_tiles(None);
        TrayTabVisual {
            program: tiles.last().cloned().unwrap_or_else(|| tab.tile_program()),
            tiles,
            title: tab.label.clone(),
            cwd: tab.cwd_label.clone(),
            is_modified: tab.is_modified,
            needs_attention: should_show_attention_dot(tab),
            dot,
            streaming: tab.is_agent_streaming(),
            agent_accent_rgb: tab.agent_accent_rgb(),
            is_active: self.active_tab_id.as_ref() == Some(&tab.id),
            width,
            animation_key: SharedString::from(format!("tray-{}", tab.id)),
        }
    }

    /// hover 时方块位置显示关闭按钮（herdr / 旧版 deepterm 的共同取舍：
    /// 不额外占宽，标签等宽不抖）。
    fn render_tray_close_slot(
        tab_id: SharedString,
        is_active: bool,
        is_hovered: bool,
        tray: TrayColors,
        on_tab_close: OptionalTabCallback,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .id(format!("tab-close-{}", tab_id))
            .flex_none()
            .w(px(16.0))
            .h(px(16.0))
            .rounded(px(4.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            // 常驻占位、hover 才显形：占位恒定，标签不会因为「鼠标移上来」
            // 改变宽度（那会让整排标签左右跳）。
            .opacity(if is_hovered { 1.0 } else { 0.0 })
            .hover(move |style| style.bg(tray.hover))
            .child(
                svg()
                    .size(px(12.0))
                    .text_color(if is_active { tray.text } else { tray.muted })
                    .path(Icon::XmarkCircleFill.path()),
            )
            // 在 mouse_down 上直接关闭并停冒泡：标签挂了 `.on_drag`，按下后
            // 指针轻微抖动就会升级成拖拽并取消 click，导致关闭按钮偶发失灵。
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |_this, _event: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    if let Some(ref callback) = on_tab_close {
                        callback(tab_id.clone(), window, cx);
                    }
                }),
            )
            .into_any_element()
    }

    /// herdr terminals-bar 的托盘颜色：标签条自己是一张 island 卡片，
    /// 选中的标签从这张卡片上「浮」出来。
    ///
    /// island 布局下标题栏底色是 `island_frame_background()`（从卡片色往
    /// 纯黑派生、对比度有保证），托盘因此直接取卡片色 `app_background`——
    /// 与终端 / 编辑器 Panel 同一套「卡片叠在 frame 上」的关系，不会再
    /// 出现「托盘压深一档后与 frame 几乎同色」的问题。
    ///
    /// 五档颜色全部从主题令牌推导，不写死 herdr 的 `#1d1f22` / `#34373c`
    /// 那套 hex：deepterm 有 31 个明暗主题，写死会在一半主题上糊掉。
    /// 托盘的四个层次：**同色相、只动明度**的渐变阶梯。
    ///
    /// 这是这块配色的核心约束。曾经的做法是各层取不同用途的主题令牌
    /// （托盘 = `app_background` 压深、选中 = `elevated_background`、
    /// 悬停 = 另一套半透明覆盖），结果四层的**色相并不一致**：
    /// monokai 的应用背景是 `#272822`（H70 暖褐绿）、`elevated_background`
    /// 是 `#48483e`（H60），rose-pine-dawn 更是差 22°。于是「黑褐色的底上
    /// 浮出一块黑绿色的标签」，看着像两套配色拼在一起。
    ///
    /// 令牌是按各自用途调的（`elevated_background` 表示「抬起一档」、
    /// `tab_active_background` 是旧标签栏的选中态），拿来拼托盘必然跑色。
    /// 所以这里改成只从 `app_background` 取色相与饱和度，明度按
    /// 「应用背景 → 托盘 → 悬停 → 选中」单向递增，层级靠亮度而非换色建立。
    fn tray_colors(theme: UiTheme) -> TrayColors {
        let dark = theme.text.l > 0.5;
        let app = theme.app_background;

        // 托盘底 = 卡片色。标题栏已是更深的 frame 色（由
        // `island_frame_background` 保证对比度），托盘不再需要自己压深；
        // 它与终端 / 编辑器 Panel 一样，靠「卡片色 vs frame」获得层次。
        let tray = app;

        // 悬停与选中：都在托盘之上继续同向提亮，形成两级台阶。
        // 台阶高度不同（选中比悬停更亮），所以「悬停」和「已选中」不会混淆。
        let hover = Self::step_lightness(tray, tray, 1.06, dark, 0.026);
        let selected = Self::step_lightness(tray, tray, 1.13, dark, 0.055);

        TrayColors {
            tray,
            selected,
            // 描边：从边框色微调，只用于选中标签的 1px 边缘高光。
            selected_edge: if dark {
                theme.border.blend(gpui::rgba(0xffffff14).into())
            } else {
                theme.border.blend(gpui::rgba(0x00000014).into())
            },
            hover,
            // 胶囊（左侧分组按钮）与右侧图标按钮的底：比托盘再亮一点，
            // 与悬停同档——它们和「悬停中的标签」在视觉上是同一层。
            chip: Self::step_lightness(tray, tray, 1.10, dark, 0.045),
            text: theme.text,
            muted: theme.text_muted,
            // 目录段：比标题淡，但不能淡到看不见（macos26-light 的
            // `icon_muted` 对托盘底只有 1.33，目录名基本消失）。
            dim: Self::ensure_readable(theme.icon_muted, theme.text, tray, 2.4),
        }
    }

    /// 只改明度、保持色相与饱和度。`delta` 为正提亮、为负压暗。
    ///
    /// 托盘各层必须同色相才能构成「渐变」；`blend` 是与某个颜色逐通道混合，
    /// 混白会明显掉饱和度（颜色发灰）、混黑会发闷，多次叠加后与主背景
    /// 就不再像同一套色了。
    fn shift_lightness(color: Hsla, delta: f32) -> Hsla {
        Hsla {
            l: (color.l + delta).clamp(0.0, 1.0),
            ..color
        }
    }

    /// 沿「与托盘相反的方向」逐档提亮，直到对比度达标。
    ///
    /// 暗色主题往亮推、亮色主题往暗推——这样层级永远是「离背景更远」，
    /// 且不影响色相。
    fn step_lightness(color: Hsla, against: Hsla, min_ratio: f32, dark: bool, start: f32) -> Hsla {
        let direction = if dark { 1.0 } else { -1.0 };
        let mut delta = start;
        // 最多 20 档（≈0.24 明度差）：足够覆盖纯黑/纯白背景，又不会跑满。
        for _ in 0..20 {
            let candidate = Self::shift_lightness(color, direction * delta);
            if Self::contrast_ratio(candidate, against) >= min_ratio {
                return candidate;
            }
            delta += 0.012;
        }
        Self::shift_lightness(color, direction * delta)
    }

    /// 文字色可读性兜底：不够对比时朝 `toward` 靠拢（通常传正文色）。
    ///
    /// 用于 `dim` / `muted` 这类「本意是淡一档」的令牌——淡到看不见就失去
    /// 了作用，但也不能直接换成正文色（那就没有层次了）。
    fn ensure_readable(color: Hsla, toward: Hsla, against: Hsla, min_ratio: f32) -> Hsla {
        if Self::contrast_ratio(color, against) >= min_ratio {
            return color;
        }
        for step in 1..=20 {
            let candidate = color.blend(toward.opacity(step as f32 * 0.05));
            if Self::contrast_ratio(candidate, against) >= min_ratio {
                return candidate;
            }
        }
        toward
    }

    /// 色相（0–360）。低饱和度的颜色色相不可靠，返回 `None`。
    ///
    /// 只被配色测试使用：把「看起来像不像同一套色」变成可断言的数字。
    #[cfg(test)]
    fn hue_of(color: Hsla) -> Option<f32> {
        // 饱和度低于 4% 时色相基本是噪声（纯灰的色相取决于哪两个通道
        // 恰好最大，同一块灰换个取整就会跳到别的值）。
        if color.s < 0.04 {
            return None;
        }
        Some(color.h)
    }

    /// 两个色相之间的最短角距（考虑 360° 环绕）。
    #[cfg(test)]
    fn hue_drift(a: Option<f32>, b: Option<f32>) -> Option<f32> {
        let (a, b) = (a?, b?);
        let diff = (a - b).abs() % 360.0;
        Some(diff.min(360.0 - diff))
    }

    /// WCAG 相对亮度对比度。用于把「看得出来吗」变成可断言的数字。
    fn contrast_ratio(a: Hsla, b: Hsla) -> f32 {
        let (la, lb) = (Self::relative_luminance(a), Self::relative_luminance(b));
        let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    fn relative_luminance(color: Hsla) -> f32 {
        let rgba = gpui::Rgba::from(color);
        let lin = |c: f32| {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(rgba.r) + 0.7152 * lin(rgba.g) + 0.0722 * lin(rgba.b)
    }

    /// 面板标题栏的图标：**单色、无底色**，与顶部标签栏的彩色方块刻意不同。
    ///
    /// herdr 就是这么做的：顶部标签栏（`terminals-bar`）的 `tile()` 是
    /// 「品牌底色 + 15px 图形」的实心方块；而面板标题栏（`pane`）的
    /// `icon(p.program, 14, t.dim)` 只画图形本身，颜色取主题的弱化文字色。
    ///
    /// 这不是疏漏而是层次：顶部是**导航**，需要靠色块快速辨认；面板标题栏
    /// 是**当前正在看的那一个**，再摆一块高饱和色块只会和内容抢注意力。
    ///
    /// 彩色 logo（Claude / Codex 等 `tint == false`）仍然按原样显示——
    /// 把它们染成单色反而认不出是谁。
    pub fn render_pane_header_icon(tiles: &[TileProgram], color: Hsla) -> AnyElement {
        // 没有程序信息时返回**零宽**占位：父容器带 `gap`，若给个有宽度的
        // 空盒子，标题会被凭空推开一段。
        let Some(tile) = tiles.last() else {
            return div().flex_none().w(px(0.0)).into_any_element();
        };
        let size = 14.0;
        match tile.icon.as_ref() {
            Some(path) if tile.tint => svg()
                .flex_none()
                .size(px(size))
                .text_color(color)
                .path(SharedString::from(path.clone()))
                .into_any_element(),
            Some(path) => gpui::img(SharedString::from(path.clone()))
                .w(px(size))
                .h(px(size))
                .into_any_element(),
            // 没有图标：给一个方块占位，避免标题文字左右抖动。
            None => div()
                .flex_none()
                .size(px(size))
                .rounded(px(3.0))
                .bg(color.opacity(0.35))
                .into_any_element(),
        }
    }

    /// 小尺寸版本，给侧边栏这类行高 28px 的位置用。
    ///
    /// 托盘里的方块是 26px；侧边栏的图标位只有 16px，直接塞进去会被裁掉
    /// 或者把行撑高。这里按比例缩到 18px、错位 4px，多 panel 时同样叠放，
    /// 只是更紧凑。
    pub fn render_program_tiles_small(tiles: &[TileProgram], theme: UiTheme) -> AnyElement {
        let tray = Self::tray_colors(theme);
        let size = 18.0;
        let step_px = 4.0;
        let visible = tiles.len().min(TILE_STACK_MAX);
        let shown = &tiles[tiles.len() - visible..];

        if visible <= 1 {
            let Some(tile) = shown.first() else {
                return div().size(px(size)).into_any_element();
            };
            return Self::render_tile_at(tile, size, 0.62, None, false, tray, theme);
        }

        let width = px(size) + px(step_px) * (visible as f32 - 1.0);
        let mut stack = div().relative().flex_none().w(width).h(px(size));
        for (index, tile) in shown.iter().enumerate() {
            stack = stack.child(
                div()
                    .absolute()
                    .left(px(step_px) * index as f32)
                    .top_0()
                    // 小尺寸下不做动画：侧边栏会随切换重绘，短寿命的动画
                    // 只是无谓的开销，也会让列表看起来在抖。
                    .child(Self::render_tile_at(
                        tile, size, 0.62, None, false, tray, theme,
                    )),
            );
        }
        stack.into_any_element()
    }

    fn render_program_tiles(
        tiles: &[TileProgram],
        status: Option<AgentStatus>,
        tray: TrayColors,
        theme: UiTheme,
    ) -> AnyElement {
        let visible = tiles.len().min(TILE_STACK_MAX);
        // 只保留最后 `visible` 个：最后那个是选中项，必须完整可见。
        let shown = &tiles[tiles.len() - visible..];

        let single = shown.first().cloned().unwrap_or(TileProgram {
            icon: None,
            name: String::new(),
            tile: None,
            color: None,
            tint: true,
        });
        if visible <= 1 {
            return Self::render_program_tile(&single, status, tray, theme);
        }

        let step = px(TILE_STACK_STEP_PX);
        // 最高的一层（最上层）最大。
        let top_px =
            TILE_SIZE_PX * (TILE_STACK_SCALE + TILE_STACK_SCALE_STEP * (visible as f32 - 1.0));
        // 整叠宽度：最后一层完整、前面每层各让出 `step`。
        let width = px(top_px) + step * (visible as f32 - 1.0);
        // 高度取满尺寸的槽位：叠放的方块比单个略小，但**占位高度不变**，
        // 否则标签里的文字基线会随 panel 数量上下跳。
        let slot = px(TILE_SIZE_PX);

        let mut stack = div()
            .relative()
            .flex_none()
            .w(width)
            .h(slot)
            .flex()
            .items_center();

        for (index, tile) in shown.iter().enumerate() {
            let is_top = index + 1 == visible;
            // 从下到上逐层放大：这是唯一的层次线索，不加任何描边。
            let layer_px = TILE_SIZE_PX * (TILE_STACK_SCALE + TILE_STACK_SCALE_STEP * index as f32);
            // 过渡：新上来的那层从左侧小幅滑入并淡入，其余层同时把位置
            // 让到位。动画 id 带上程序名，切 panel 时新旧两层拿到不同的
            // id，才会各自播放一次而不是直接跳变。
            let anim_id = format!("stack-{}", tile.name);
            let target_left = step * index as f32;
            stack = stack.child(
                // 定位交给动画闭包统一设置：闭包里的 `left` 会覆盖外层的，
                // 两处都写等于让「起点」和「终点」各说各话。
                div()
                    .absolute()
                    // 竖向居中：叠放整体比槽位矮一点，居中才不会看着像浮在上面。
                    .top(px((TILE_SIZE_PX - layer_px) / 2.0))
                    .size(px(layer_px))
                    .with_animation(
                        anim_id,
                        Animation::new(Duration::from_millis(TILE_STACK_ANIM_MS))
                            .with_easing(ease_out_quint()),
                        move |this, delta| {
                            // 从左侧 4px 处滑入 + 淡入，落到目标位置。
                            let dx = px(4.0) * (1.0 - delta);
                            this.left(target_left + dx).opacity(0.55 + 0.45 * delta)
                        },
                    )
                    // 后画的盖住先画的：越靠后越上层。
                    .child(Self::render_tile_at(
                        tile,
                        layer_px,
                        TILE_GLYPH_PX / TILE_SIZE_PX,
                        is_top.then_some(status).flatten(),
                        // 不描边：层次全靠缩放递进与位移，保持扁平。
                        false,
                        tray,
                        theme,
                    )),
            );
        }
        stack.into_any_element()
    }

    /// 叠放中的一层：缩小的程序方块。
    ///
    /// `is_top` 为真时多一圈与托盘同色的细边，把最上层从下层方块里「摘」
    /// 出来。下层不描边：每层都描边就会显得边框很厚、外面还多一圈黑边。
    /// 单个程序方块（herdr 的 `tile()`）：26px 圆角方块，品牌底色 + 图形，
    /// agent 有回合状态时在右上角压一个状态点。
    fn render_program_tile(
        program: &TileProgram,
        status: Option<AgentStatus>,
        tray: TrayColors,
        theme: UiTheme,
    ) -> AnyElement {
        Self::render_tile_at(
            program,
            TILE_SIZE_PX,
            TILE_GLYPH_PX / TILE_SIZE_PX,
            status,
            false,
            tray,
            theme,
        )
    }

    /// 在任意尺寸下画一个程序方块——**所有**方块渲染的唯一实现。
    ///
    /// 托盘单方块、托盘叠放层、侧边栏/标题栏小方块都走它：三种尺寸下
    /// 圆角、描边、图形着色、状态点必须长得一样，各写一份必然漂移。
    ///
    /// - `glyph_ratio`：图形占方块的比例（26px 方块里是 15/26）。
    /// - `ring`：是否描一圈托盘色的边。只有叠放的最上层需要——它把方块
    ///   从下层里「摘」出来；下层与单方块都不描边，否则会显厚、像贴纸。
    fn render_tile_at(
        tile: &TileProgram,
        size: f32,
        glyph_ratio: f32,
        status: Option<AgentStatus>,
        ring: bool,
        tray: TrayColors,
        theme: UiTheme,
    ) -> AnyElement {
        let fill: Hsla = tile
            .tile
            .map(|value| rgb(value).into())
            .unwrap_or(tray.chip);
        let glyph_px = size * glyph_ratio;

        let glyph: AnyElement = match tile.icon.as_ref() {
            Some(path) if tile.tint => svg()
                .size(px(glyph_px))
                .text_color(tile.color.map(|v| rgb(v).into()).unwrap_or(theme.text))
                .path(SharedString::from(path.clone()))
                .into_any_element(),
            Some(path) => gpui::img(SharedString::from(path.clone()))
                .w(px(glyph_px))
                .h(px(glyph_px))
                .into_any_element(),
            None => div().into_any_element(),
        };

        // 圆角随尺寸收缩：26px 用 7，18px 用 5——大圆角在小方块上会显得
        // 像药丸，反而模糊了"这是个程序图标"。
        let radius = if size >= 24.0 {
            7.0
        } else if size >= 20.0 {
            6.0
        } else {
            5.0
        };
        let dot_size = if size >= 24.0 { 11.0 } else { 9.0 };

        div()
            .relative()
            .flex_none()
            .size(px(size))
            .rounded(px(radius))
            .when(ring, |this| this.border_2().border_color(tray.tray))
            .bg(fill)
            .flex()
            .items_center()
            .justify_center()
            .child(glyph)
            .when_some(status.and_then(agent_dot), |this, (dot_rgb, shape)| {
                this.child(
                    div()
                        .absolute()
                        // herdr 是 `top(-4).right(-4)` + 2px 描边，把点从方块上
                        // 「摘」出来；小尺寸下收一点，避免压到相邻层。
                        .top(px(if size >= 24.0 { -4.0 } else { -3.0 }))
                        .right(px(if size >= 24.0 { -4.0 } else { -3.0 }))
                        .size(px(dot_size))
                        .rounded_full()
                        .border_2()
                        .border_color(tray.tray)
                        .when(shape == AgentDot::Filled, |this| this.bg(rgb(dot_rgb)))
                        .when(shape == AgentDot::Hollow, |this| {
                            this.border_1().border_color(rgb(dot_rgb))
                        }),
                )
            })
            .into_any_element()
    }
}

/// 托盘样式的颜色集合（见 [`TabBar::tray_colors`]）。
#[derive(Clone, Copy)]
struct TrayColors {
    tray: Hsla,
    selected: Hsla,
    selected_edge: Hsla,
    hover: Hsla,
    chip: Hsla,
    text: Hsla,
    muted: Hsla,
    dim: Hsla,
}

impl Render for TabBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 紧凑模式就是编辑器标签栏：那边走 Winc 顶栏的文件标签，
        // 终端栏走 herdr 的托盘样式。
        if self.compact {
            return self.render_compact(window, cx).into_any_element();
        }
        self.render_tray(cx).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn agent_disc_edge_preserves_low_contrast_brands() {
        assert!(agent_disc_needs_edge(0x000000, rgb(0x101010).into()));
        assert!(agent_disc_needs_edge(0xFFFFFF, rgb(0xF8F8F8).into()));
        assert!(!agent_disc_needs_edge(0x000000, rgb(0xFFFFFF).into()));
        assert!(!agent_disc_needs_edge(0xFFFFFF, rgb(0x000000).into()));
        assert!(agent_disc_needs_edge(0x000000, rgb(0x1D1D1D).into()));
        assert!(!agent_disc_needs_edge(0x000000, rgb(0x1E1E1E).into()));
    }

    use gpui::{point, size};

    fn make_tabs(ids: &[&str]) -> Vec<TabItem> {
        ids.iter().map(|id| TabItem::new(*id, *id)).collect()
    }

    fn ids(tabs: &[TabItem]) -> Vec<String> {
        tabs.iter().map(|t| t.id.to_string()).collect()
    }

    fn preview(from_index: usize, insert_slot: usize) -> TabReorderPreview {
        TabReorderPreview {
            dragged_tab: DraggedTab {
                tab_id: format!("tab-{from_index}").into(),
                from_index,
            },
            insert_slot,
        }
    }

    #[test]
    fn final_index_for_slot_uses_before_semantics() {
        // slot == from 或 from+1：插入位仍在自身位置，等价无移动
        assert_eq!(TabBar::final_index_for_slot(0, 0), 0);
        assert_eq!(TabBar::final_index_for_slot(0, 1), 0);
        // slot > from+1：移除自身后目标位左移一位
        assert_eq!(TabBar::final_index_for_slot(0, 2), 1);
        assert_eq!(TabBar::final_index_for_slot(0, 3), 2);
        assert_eq!(TabBar::final_index_for_slot(1, 3), 2);
        // slot < from：插入位即最终索引
        assert_eq!(TabBar::final_index_for_slot(2, 0), 0);
        assert_eq!(TabBar::final_index_for_slot(2, 3), 2);
    }

    #[test]
    fn apply_reorder_moves_tabs_to_insert_slot() {
        // 右移：A 拖到末尾 [A,B,C] -> [B,C,A]
        let mut tabs = make_tabs(&["a", "b", "c"]);
        assert_eq!(apply_reorder(&mut tabs, "a", 3), Some(0));
        assert_eq!(ids(&tabs), ["b", "c", "a"]);

        // 左移：C 拖到开头 [A,B,C] -> [C,A,B]
        let mut tabs = make_tabs(&["a", "b", "c"]);
        assert_eq!(apply_reorder(&mut tabs, "c", 0), Some(2));
        assert_eq!(ids(&tabs), ["c", "a", "b"]);

        // 跨一位右移：B 拖到 C 之后 [A,B,C] -> [A,C,B]
        let mut tabs = make_tabs(&["a", "b", "c"]);
        assert_eq!(apply_reorder(&mut tabs, "b", 3), Some(1));
        assert_eq!(ids(&tabs), ["a", "c", "b"]);
    }

    #[test]
    fn apply_reorder_no_op_cases() {
        let mut tabs = make_tabs(&["a", "b", "c"]);

        // slot == from：无移动
        assert_eq!(apply_reorder(&mut tabs, "b", 1), None);
        // slot == from + 1：插入位在自身之后，等价无移动
        assert_eq!(apply_reorder(&mut tabs, "b", 2), None);
        assert_eq!(apply_reorder(&mut tabs, "a", 1), None);
        assert_eq!(ids(&tabs), ["a", "b", "c"]);

        // 标签不存在
        assert_eq!(apply_reorder(&mut tabs, "zzz", 0), None);
        // 空列表
        let mut empty: Vec<TabItem> = Vec::new();
        assert_eq!(apply_reorder(&mut empty, "a", 0), None);
    }

    #[test]
    fn reorder_preview_has_effect_matches_final_position_change() {
        assert!(!TabBar::reorder_preview_has_effect(&preview(1, 1), 3));
        assert!(!TabBar::reorder_preview_has_effect(&preview(1, 2), 3));
        assert!(TabBar::reorder_preview_has_effect(&preview(1, 3), 3));
        assert!(TabBar::reorder_preview_has_effect(&preview(1, 0), 3));
        // from 越界
        assert!(!TabBar::reorder_preview_has_effect(&preview(3, 0), 3));
        // 最终索引越界
        assert!(!TabBar::reorder_preview_has_effect(&preview(0, 5), 3));
    }

    #[test]
    fn insert_slot_uses_tab_midpoints() {
        let bounds: Vec<Bounds<Pixels>> = (0..3)
            .map(|i| Bounds {
                origin: point(px(i as f32 * 100.0), px(0.0)),
                size: size(px(100.0), px(30.0)),
            })
            .collect();

        assert_eq!(insert_slot_for_content_x(px(-10.0), &bounds), 0);
        assert_eq!(insert_slot_for_content_x(px(49.0), &bounds), 0);
        // 恰在中点上：视为越过中点，插入到下一个位置
        assert_eq!(insert_slot_for_content_x(px(50.0), &bounds), 1);
        assert_eq!(insert_slot_for_content_x(px(149.0), &bounds), 1);
        assert_eq!(insert_slot_for_content_x(px(150.0), &bounds), 2);
        assert_eq!(insert_slot_for_content_x(px(249.0), &bounds), 2);
        // 最后一个中点之后：追加到末尾
        assert_eq!(insert_slot_for_content_x(px(250.0), &bounds), 3);
        assert_eq!(insert_slot_for_content_x(px(1000.0), &bounds), 3);
        // 无标签：只能插入到 0
        assert_eq!(insert_slot_for_content_x(px(10.0), &[]), 0);
    }

    /// 分隔竖线只出现在两个普通标签之间：当前 / 悬停 / 拖动中的标签两侧
    /// 都不能画（它们有底色，竖线会贴上去），第一个标签左侧本来就没有邻居。
    #[test]
    fn editor_dividers_skip_decorated_tabs() {
        let tabs = make_tabs(&["a", "b", "c", "d"]);
        let active = SharedString::from("b");
        let hovered = SharedString::from("c");
        let dragged = SharedString::from("b");

        assert!(!should_draw_tab_divider(0, &tabs, None, None, None));
        assert!(should_draw_tab_divider(1, &tabs, None, None, None));
        assert!(should_draw_tab_divider(2, &tabs, None, None, None));

        // b 当前：a|b、b|c 都不画，c|d 照常。
        assert!(!should_draw_tab_divider(
            1,
            &tabs,
            Some(&active),
            None,
            None
        ));
        assert!(!should_draw_tab_divider(
            2,
            &tabs,
            Some(&active),
            None,
            None
        ));
        assert!(should_draw_tab_divider(3, &tabs, Some(&active), None, None));

        // c 悬停：b|c、c|d 不画；a|b 仍可画。
        assert!(should_draw_tab_divider(
            1,
            &tabs,
            None,
            Some(&hovered),
            None
        ));
        assert!(!should_draw_tab_divider(
            2,
            &tabs,
            None,
            Some(&hovered),
            None
        ));
        assert!(!should_draw_tab_divider(
            3,
            &tabs,
            None,
            Some(&hovered),
            None
        ));

        // 拖动中的标签与悬停/当前同样处理。
        assert!(!should_draw_tab_divider(
            1,
            &tabs,
            None,
            None,
            Some(&dragged)
        ));
        assert!(!should_draw_tab_divider(
            2,
            &tabs,
            None,
            None,
            Some(&dragged)
        ));

        // 索引越界不画，也不 panic。
        assert!(!should_draw_tab_divider(4, &tabs, None, None, None));
        assert!(!should_draw_tab_divider(1, &[], None, None, None));
    }

    /// 编辑器标签的宽度预算必须自洽：左内边距 + 图标 + 间距 + 最长文件名 +
    /// 关闭槽 + 右内边距恰好等于最大宽度。任何一项调整后没同步这一条，
    /// 长文件名就会把关闭按钮挤出胶囊，或者标签整体超过上限。
    #[test]
    fn editor_tab_width_budget_adds_up() {
        assert_eq!(
            EDITOR_TAB_PADDING_LEFT_PX
                + EDITOR_TAB_ICON_SIZE_PX
                + EDITOR_TAB_ICON_GAP_PX
                + EDITOR_TAB_LABEL_MAX_PX
                + EDITOR_TAB_CLOSE_GAP_PX
                + EDITOR_TAB_CLOSE_SIZE_PX
                + EDITOR_TAB_PADDING_RIGHT_PX,
            EDITOR_TAB_MAX_WIDTH_PX
        );
        // 26 的标签放进 30 高的标签栏，上下各留 2（见 `render_compact`）。
        assert_eq!(EDITOR_TAB_HEIGHT_PX + 2.0 * 2.0, 30.0);
        // 胶囊与终端标签同款圆角；26 高配 13，两端正好是完整半圆。
        assert_eq!(EDITOR_TAB_RADIUS_PX, TAB_RADIUS_TRAY_PX);
        assert_eq!(EDITOR_TAB_RADIUS_PX, EDITOR_TAB_HEIGHT_PX / 2.0);
    }

    #[test]
    fn reorder_offset_shifts_only_moved_interval() {
        // 右移 A(0)->2：区间 (0, 2] 左移让位，拖拽标签自身不动
        assert_eq!(reorder_offset(0, 2, 0, 10.0), 0.0);
        assert_eq!(reorder_offset(0, 2, 1, 10.0), -10.0);
        assert_eq!(reorder_offset(0, 2, 2, 10.0), -10.0);
        assert_eq!(reorder_offset(0, 2, 5, 10.0), 0.0);

        // 左移 C(2)->0：区间 [0, 2) 右移让位
        assert_eq!(reorder_offset(2, 0, 0, 10.0), 10.0);
        assert_eq!(reorder_offset(2, 0, 1, 10.0), 10.0);
        assert_eq!(reorder_offset(2, 0, 2, 10.0), 0.0);

        // 无移动：全部为 0
        assert_eq!(reorder_offset(1, 1, 0, 10.0), 0.0);
        assert_eq!(reorder_offset(1, 1, 1, 10.0), 0.0);
    }

    /// 右键 tab → 构建出右键菜单；菜单项 Action 派发必须到达 TabBar 的
    /// on_action 处理器（终端标签：拷贝地址/复制标签页/重新连接）。
    ///
    /// 回归测试：右键链路涉及三段接力（手动 Right 记录 tab id → ContextMenu
    /// 浮层开菜单 → Action 派发到 TabBar 根），任一段断裂菜单即“不起作用”。
    struct MenuProbeHost {
        bar: Entity<TabBar>,
    }

    impl Render for MenuProbeHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            // 固定 400x30 顶左布局：首个 tab 落在 (0..~150, 0..30)。
            div().w(px(400.)).h(px(30.)).child(self.bar.clone())
        }
    }

    #[gpui::test]
    fn working_sweep_keeps_tab_background_stable(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);
        let mut tab = TabItem::new("sweep-probe", "opencode: ~/Documents/工作区/deepterm");
        tab.agent_status = Some(AgentStatus::Working);
        let bar = cx.update(|cx| TabBar::new_with_tabs("sweep-bar", cx, vec![tab]));
        let window = cx.open_window(size(px(600.), px(40.)), {
            let bar = bar.clone();
            move |_, _| MenuProbeHost { bar: bar.clone() }
        });
        cx.run_until_parked();
        let capture = |cx: &mut gpui::TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                window.draw(cx).clear(cx);
                window
                    .painted_quads()
                    .into_iter()
                    .map(|quad| {
                        // Ignore submission order; compare the actual visible rectangle,
                        // clipping, background and border submitted to the renderer.
                        format!(
                            "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
                            quad.bounds,
                            quad.content_mask,
                            quad.background,
                            quad.border_color,
                            quad.corner_radii,
                            quad.border_widths
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap()
        };
        let baseline = capture(cx);
        assert!(
            !baseline.is_empty(),
            "probe must paint a real tab background"
        );
        for frame in 1..=16 {
            cx.executor().advance_clock(Duration::from_millis(150));
            cx.run_until_parked();
            assert_eq!(
                capture(cx),
                baseline,
                "background changed on sweep frame {frame}"
            );
        }
        bar.update(cx, |bar, cx| {
            bar.tabs[0].agent_status = Some(AgentStatus::Done);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(
            capture(cx),
            baseline,
            "leaving Working changed tab geometry or background"
        );
    }

    #[gpui::test]
    fn tab_right_click_opens_menu_and_action_reaches_handler(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);

        let menu_built = std::sync::Arc::new(std::sync::Mutex::new(false));
        let action_tab = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));

        let bar = cx.update(|cx| {
            TabBar::new_with_tabs(
                "test-tab-bar",
                cx,
                vec![
                    TabItem::new("t1", "Terminal 1"),
                    TabItem::new("t2", "Terminal 2"),
                ],
            )
        });
        bar.update(cx, |bar, _| {
            let built = menu_built.clone();
            bar.on_context_menu(move |tab_id, menu, _window, _cx| {
                *built.lock().unwrap() = true;
                menu.menu(format!("probe-{tab_id}"), Box::new(CopyTabAddress))
            });
            let fired = action_tab.clone();
            bar.on_tab_copy_address(move |tab_id, _window, _cx| {
                *fired.lock().unwrap() = Some(tab_id.to_string());
            });
        });

        let window = cx.open_window(gpui::size(px(400.), px(30.)), {
            let bar = bar.clone();
            move |_, _| MenuProbeHost { bar: bar.clone() }
        });
        let handle: gpui::AnyWindowHandle = window.into();
        let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
        cx.run_until_parked();

        // 首个 tab 内右键单击。
        let pos = point(px(30.), px(15.));
        cx.simulate_mouse_down(pos, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(pos, MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();

        assert!(
            *menu_built.lock().unwrap(),
            "tab 右键必须构建出右键菜单（开菜单链路断裂）"
        );
        // 右键必须同时记下 tab id，供菜单动作回调使用。
        let recorded = bar.update(cx, |bar, _| bar.context_menu_tab_id());
        assert_eq!(recorded.as_deref(), Some("t1"), "右键必须记下被点的 tab id");

        // 菜单项派发 Action：必须到达 TabBar 根的 on_action 处理器。
        cx.update(|window, cx| {
            window.dispatch_action(Box::new(CopyTabAddress), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            action_tab.lock().unwrap().as_deref(),
            Some("t1"),
            "菜单 Action 派发必须到达 TabBar 处理器"
        );

        // 收尾：点空白处关闭菜单，否则 PopupMenu 实体泄漏（测试会报 leaked handles）。
        let outside = point(px(350.), px(15.));
        cx.simulate_mouse_down(outside, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(outside, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
    }

    /// 回归：1x 外接屏上 GPUI 的 2px 拖拽阈值等于 2 个物理像素，物理鼠标按压
    /// 微抖就会把一次点击误启动成拖拽——`on_click` 被取消，而落点仍在原位、
    /// 重排又是 no-op，看起来就是“点了没反应”（还会短暂闪出跟随鼠标的拖拽
    /// 预览）。此时原位 drop 必须把这次落点补发为一次点击。
    #[gpui::test]
    fn jittered_press_still_fires_tab_click(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);

        let clicked = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let reordered = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

        let bar = cx.update(|cx| {
            TabBar::new_with_tabs(
                "test-tab-bar-jitter",
                cx,
                vec![
                    TabItem::new("t1", "Terminal 1"),
                    TabItem::new("t2", "Terminal 2"),
                ],
            )
        });
        bar.update(cx, |bar, _| {
            let fired = clicked.clone();
            bar.on_tab_click(move |tab_id, _window, _cx| {
                *fired.lock().unwrap() = Some(tab_id.to_string());
            });
            let moved = reordered.clone();
            bar.on_tab_reorder(move |dragged, _slot, _cx| {
                moved.lock().unwrap().push(dragged.tab_id.to_string());
            });
        });

        let window = cx.open_window(gpui::size(px(400.), px(30.)), {
            let bar = bar.clone();
            move |_, _| MenuProbeHost { bar: bar.clone() }
        });
        let handle: gpui::AnyWindowHandle = window.into();
        let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
        cx.run_until_parked();

        // 对照：干净点击必须触发切换（既有行为不断裂）。
        let pos = point(px(30.), px(15.));
        cx.simulate_mouse_move(pos, None, gpui::Modifiers::none());
        cx.run_until_parked();
        cx.simulate_click(pos, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(clicked.lock().unwrap().as_deref(), Some("t1"));
        *clicked.lock().unwrap() = None;

        // 抖动点击：按下后移动 5px（超过 GPUI 2px 拖拽阈值）再释放。
        // 修复前：误启动拖拽 → click 被取消 → drop 又是原位 no-op → 无任何回调。
        let down = point(px(30.), px(15.));
        let up = point(px(34.), px(18.));
        cx.simulate_mouse_move(down, None, gpui::Modifiers::none());
        cx.run_until_parked();
        cx.simulate_mouse_down(down, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        cx.simulate_mouse_move(up, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        cx.simulate_mouse_up(up, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();

        assert_eq!(
            clicked.lock().unwrap().as_deref(),
            Some("t1"),
            "抖动导致的原位 drop 必须补发 tab 点击"
        );
        assert!(reordered.lock().unwrap().is_empty(), "原位落点不得触发重排");
        let order: Vec<String> = bar.update(cx, |bar, _| {
            bar.tabs.iter().map(|t| t.id.to_string()).collect()
        });
        assert_eq!(order, ["t1", "t2"]);
    }

    /// 编辑器标签的布局契约：高度锁 26，宽度贴合文件名且停在 80–180 之间。
    ///
    /// 这不是像素洁癖：宽度如果跟着 hover / 关闭按钮出现而变化，切 tab 时
    /// 整排标签会左右跳；上限如果失守，一个超长文件名会把后面的标签全挤出
    /// 可视区。
    #[gpui::test]
    fn editor_tabs_are_content_sized_and_capped(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);
        let bar = cx.update(|cx| {
            let bar = TabBar::new_with_tabs(
                "editor-tab-layout-bar",
                cx,
                vec![
                    TabItem::new("short", "a.rs"),
                    TabItem::new("long", "a_really_long_file_name_that_must_be_truncated.rs"),
                ],
            );
            bar.update(cx, |bar, cx| bar.set_compact(true, cx));
            bar
        });
        let window = cx.open_window(size(px(400.), px(30.)), {
            let bar = bar.clone();
            move |_, _| MenuProbeHost { bar: bar.clone() }
        });
        let handle: gpui::AnyWindowHandle = window.into();
        let mut visual = gpui::VisualTestContext::from_window(handle, cx);
        visual.run_until_parked();

        let short = visual.debug_bounds("short").expect("短标签应有布局");
        let long = visual.debug_bounds("long").expect("长标签应有布局");

        assert_eq!(short.size.height, px(EDITOR_TAB_HEIGHT_PX));
        assert_eq!(long.size.height, px(EDITOR_TAB_HEIGHT_PX));
        assert!(
            short.size.width >= px(EDITOR_TAB_MIN_WIDTH_PX),
            "短标签宽度不得低于下限：{:?}",
            short.size.width
        );
        assert!(
            short.size.width < px(EDITOR_TAB_MAX_WIDTH_PX),
            "短标签应按内容收窄，而不是直接顶到上限：{:?}",
            short.size.width
        );
        assert_eq!(
            long.size.width,
            px(EDITOR_TAB_MAX_WIDTH_PX),
            "超长文件名必须停在最大宽度"
        );
    }

    // ===== agent 状态点（阶段 4）=====

    /// `Waiting` 必须与 `Done` 有形状差异，而不只是颜色差异。
    ///
    /// 这是一个**无障碍回归护栏**：两者的颜色是琥珀与绿，正是红绿色觉最难
    /// 分辨的一对，而这一对恰好决定「要不要过去看一眼」。如果哪天有人为了
    /// 「看起来更统一」把 Waiting 也改成实心，这个测试必须挡住。
    #[test]
    fn agent_dot_shapes_distinguish_waiting_from_done() {
        use AgentStatus::*;

        let (waiting_rgb, waiting_shape) = agent_dot(Waiting).expect("Waiting 必须有状态点");
        let (done_rgb, done_shape) = agent_dot(Done).expect("Done 必须有状态点");
        let (_, working_shape) = agent_dot(Working).expect("Working 必须有状态点");

        assert_eq!(waiting_shape, AgentDot::Hollow, "Waiting 必须是空心圆环");
        assert_eq!(done_shape, AgentDot::Filled);
        assert_eq!(working_shape, AgentDot::Filled);

        // 形状与颜色两个维度都不能重合，否则红绿色觉用户只剩颜色可依赖。
        assert_ne!(waiting_shape, done_shape);
        assert_ne!(waiting_rgb, done_rgb);

        // Idle 不画点：agent 开着但没干活，图标本身已经说明它的存在。
        assert_eq!(agent_dot(Idle), None);
    }

    /// agent 状态点要真的画在方块右上角。
    ///
    /// 这条曾经失效过：`dot` 的取值条件只判 `tab.program.is_some()`，而标签
    /// 现在画的是 `tiles`、`set_tab_panels` 又有意不碰 `program`，于是走过
    /// 新路径的标签 `program` 为空 —— 状态点永远不画，agent 在跑也看不出来。
    #[gpui::test]
    fn stacked_tiles_still_carry_the_agent_status_dot(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);

        let mut tab = TabItem::new("t", "claude");
        tab.tiles = vec![TileProgram::from_program(&crate::programs::of(
            Some("claude-code"),
            &[],
        ))];
        // 关键：`program` 保持为 `None`，模拟"只经由 tiles 拿到方块"的新路径。
        assert!(tab.program.is_none());
        tab.agent_status = Some(AgentStatus::Working);

        let bar = cx.update(|cx| TabBar::new_with_tabs("dot-bar", cx, vec![tab.clone()]));
        let visual = bar.read_with(cx, |bar, _| {
            bar.tray_tab_visual(&bar.tabs[0], px(TAB_WIDTH_PX))
        });
        assert_eq!(
            visual.dot,
            Some(AgentStatus::Working),
            "有程序方块时 agent 状态点必须带出来"
        );

        // 没有任何方块信息时不该画点（空方块上点一个点没有信息量）。
        let bare = TabItem {
            agent_status: Some(AgentStatus::Working),
            ..TabItem::new("bare", "x")
        };
        let bar2 = cx.update(|cx| TabBar::new_with_tabs("dot-bar-2", cx, vec![bare]));
        let visual2 = bar2.read_with(cx, |bar, _| {
            bar.tray_tab_visual(&bar.tabs[0], px(TAB_WIDTH_PX))
        });
        assert_eq!(visual2.dot, None, "没有方块就不该有状态点");
    }

    /// 状态点颜色必须来自 `AgentStatus::dot_rgb()`，不能在本模块另起一套。
    #[test]
    fn agent_dot_color_comes_from_status() {
        use AgentStatus::*;

        for status in [Working, Waiting, Done] {
            let expected = status.dot_rgb().expect("这三个状态都该有颜色");
            let (rgb_value, _) = agent_dot(status).expect("都该有状态点");
            assert_eq!(rgb_value, expected, "{status:?} 的颜色与 dot_rgb 不一致");
        }
    }

    /// 托盘标签的方块取自程序表（herdr 的 `tile()`）；没有程序快照时
    /// 退回标签自带的 `Icon`，不能画出一个空方块。
    #[test]
    fn tile_program_prefers_program_table_and_falls_back_to_icon() {
        let mut tab = TabItem::new("t", "vim").with_icon(Some(Icon::Terminal));
        // 没有程序快照：用标签自带图标，底色留给主题。
        let fallback = tab.tile_program();
        assert_eq!(
            fallback.icon.as_deref(),
            Some(Icon::Terminal.path().as_ref())
        );
        assert_eq!(fallback.tile, None);
        assert!(fallback.tint, "回落时按单色 mask 着色，跟随主题文字色");

        // 有程序快照：图标/底色/名字全部来自程序表。
        tab.program = Some(crate::programs::of(None, &["vim".to_string()]));
        let from_table = tab.tile_program();
        assert_eq!(
            from_table.icon.as_deref(),
            Some("icons/programs/vim.svg"),
            "程序表里的 vim 必须有它自己的图标"
        );
        assert_eq!(from_table.tile, Some(0x019733), "Vim 的品牌绿");
        assert_eq!(from_table.name, "Vim");
    }

    /// 单色程序（`tint`）与彩色程序（Claude / Codex 这类自带配色的 logo）
    /// 必须分别走 SVG 着色与图片两条渲染路径。
    #[test]
    fn tile_program_distinguishes_tinted_and_picture_icons() {
        let tinted = crate::programs::of(None, &["python".to_string()]);
        assert!(tinted.is_tinted(), "python 的图标是单色 mask");
        assert!(!tinted.icon.clone().unwrap().is_empty());

        let picture = crate::programs::of(Some("claude-code"), &[]);
        assert!(!picture.is_tinted(), "Claude 的 logo 自带彩色，不能当 mask");
        assert_eq!(picture.tile, Some(0x1C1D21));
    }

    /// 两段式标签：名字与目录分开存，空目录不占位（herdr 的 `where`）。
    #[test]
    fn cwd_label_stays_empty_when_unknown() {
        let mut tab = TabItem::new("t", "zsh");
        assert!(tab.cwd_label.is_empty());
        tab.cwd_label = "~/Documents/deepterm".into();
        assert_eq!(tab.cwd_label.as_ref(), "~/Documents/deepterm");
    }

    /// 拖拽跟随的预览必须与托盘里的标签**同宽同高同圆角**——用户看到的是
    /// 「把这个标签拿起来」，不是「弹出一个别的框」。
    ///
    /// 这里钉的是可测的那部分：预览视图的宽度字段直接取标签实际宽度，
    /// 且视觉快照（方块 / 标题 / 目录 / 选中态）原样带过去。
    #[gpui::test]
    fn drag_preview_keeps_tab_geometry_and_visual(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);
        let bar = cx.update(|cx| {
            let mut tab = TabItem::new("t1", "vim");
            tab.program = Some(crate::programs::of(None, &["vim".to_string()]));
            tab.cwd_label = "~/Documents/deepterm".into();
            let bar = TabBar::new_with_tabs("preview-bar", cx, vec![tab]);
            bar.update(cx, |bar, _| {
                bar.active_tab_id = Some("t1".into());
            });
            bar
        });

        // 视觉快照与托盘里那一枚同源。
        let visual = bar.read_with(cx, |bar, _| bar.tray_tab_visual(&bar.tabs[0], px(180.0)));
        assert_eq!(visual.title.as_ref(), "vim");
        assert_eq!(visual.cwd.as_ref(), "~/Documents/deepterm");
        assert!(visual.is_active, "被拖的那个通常就是当前标签");
        assert_eq!(visual.program.tile, Some(0x019733));

        // 预览按标签实际宽度构造，不是名义 260。
        let preview = DragPreview::tab(visual, px(180.0), point(px(40.0), px(30.0)));
        assert_eq!(preview.preview_width, px(180.0));
        assert!(
            preview.tray.is_some(),
            "终端标签的预览必须走托盘视觉，不能退回旧的文字胶囊"
        );
    }

    /// 标签本体必须按**名义宽度**参与布局，不能把"上一帧量到的宽度"回填给自己。
    ///
    /// 那是个自我固化的反馈环：某帧被 `flex_shrink` 压到 96px 以后，下一帧
    /// 以 96px 为基准重新布局，`flex_shrink` 再没有余量把它撑回 260——标签
    /// 就永远窄着，插入/删除标签后整排宽度再也回不去。
    ///
    /// 拖拽预览是另一回事：它脱离托盘、没有 flex 容器帮它收缩，必须自己
    /// 拿准实际宽度。两者不能共用同一个取值。
    #[gpui::test]
    fn tab_layout_width_is_nominal_not_measured(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);
        let tabs: Vec<TabItem> = (0..3)
            .map(|i| TabItem::new(format!("t{i}"), format!("tab {i}")))
            .collect();
        let bar = cx.update(|cx| TabBar::new_with_tabs("width-bar", cx, tabs));

        // `tray_tab_visual` 收到的宽度就是 body 的 `w(..)`；托盘渲染走名义宽度。
        let visual = bar.read_with(cx, |bar, _| {
            bar.tray_tab_visual(&bar.tabs[0], px(TAB_WIDTH_PX))
        });
        assert_eq!(
            visual.width,
            px(TAB_WIDTH_PX),
            "标签本体必须按名义宽度布局，否则 flex_shrink 会把它永久压窄"
        );

        // 下限必须小于名义宽度，否则"可压缩"这件事本身就不成立。
        assert!(
            px(TAB_MIN_WIDTH_PX) < px(TAB_WIDTH_PX),
            "TAB_MIN_WIDTH_PX 必须小于 TAB_WIDTH_PX，否则 flex_shrink 无从生效"
        );
    }

    /// 插入预览必须和落成后的标签**同宽同高同圆角**，且宽度跟随托盘的
    /// 实际标签宽度——多标签时标签会被压缩到 96px，预览却按 260 画的话，
    /// 插进去之前看到的就是一条比谁都宽的黑洞。
    ///
    /// 这里钉住三条不变量（都是上一版真实踩过的）：
    /// 1. 预览与标签共用同一个 body（圆角/高度/方块都来自 `TrayTabVisual`）；
    /// 2. 预览宽度由调用方传入，不是内部写死；
    /// 3. 预览不是选中态（不会画出「抬起」的底色，以免看起来像已存在）。
    #[test]
    fn panel_drop_preview_matches_tab_geometry() {
        let program = TabItem::new("probe", "vim").tile_program();
        let preview = PanelDropPreview {
            insert_index: 1,
            tab_label: "vim".into(),
            program: program.clone(),
        };

        // body 的高度与圆角来自常量，预览与标签共用同一套。
        // 注意高度**恰好**等于旧胶囊的 30px（36 - 3×2 = 30）——这是巧合，
        // 不是"没有改动"：真正变的是圆角、方块、两段文字与底色。
        assert_eq!(TRAY_TAB_HEIGHT_PX, TRAY_HEIGHT_PX - TRAY_PADDING_PX * 2.0);
        assert_eq!(
            TAB_RADIUS_TRAY_PX, EDITOR_TAB_RADIUS_PX,
            "编辑器当前标签与终端标签共用同款胶囊圆角"
        );

        // 预览保留程序方块：插进标签栏后显示什么，拖动中就显示什么。
        assert_eq!(preview.program.name, program.name);
        assert_eq!(preview.tab_label.as_ref(), "vim");
    }

    /// 两条拖拽入口必须画出**同一个**标签：顶部标签栏拖的是 `TabItem`，
    /// 面板标题栏拖的是 `TerminalView`，但落到预览上必须是同一套视觉。
    ///
    /// 这条钉住的是「视觉来源」而不是像素：两边的方块、标题、目录、状态点
    /// 都必须来自 `TerminalView` 的同一组方法。历史 bug 正是面板那条走了
    /// 另一条渲染分支（单行文字胶囊），同一个终端从两处拖起来长得不一样。
    #[gpui::test]
    fn panel_and_tab_drag_share_one_visual(cx: &mut gpui::TestAppContext) {
        use crate::terminal::Terminal;
        use crate::terminal_view::terminal_view::TerminalView;

        cx.update(crate::theme::init);
        cx.update(crate::sidebar_view::font_settings::FontState::init);

        let view = cx.new(|cx| {
            let terminal = Terminal::new_headless(cx, 200);
            TerminalView::build_headless(cx, terminal)
        });
        cx.run_until_parked();

        // 面板那条：从 TerminalView 直接构造视觉。
        let from_panel = view.read_with(cx, |view, cx| {
            TrayTabVisual::from_terminal_view(view, true, px(TAB_WIDTH_PX), "panel-probe", cx)
        });

        // 顶部那条的等价输入：把同一个视图的标题/程序塞进一个 TabItem，
        // 走 TabBar 的视觉提取。
        let (title, cwd) = view.read_with(cx, |view, cx| view.tab_title_parts(cx));
        let program = view.read_with(cx, |view, cx| view.foreground_program(cx));
        let mut tab = TabItem::new("probe", title.clone());
        tab.cwd_label = cwd.clone().into();
        tab.program = Some(program.clone());
        let bar = cx.update(|cx| TabBar::new_with_tabs("probe-bar", cx, vec![tab]));
        let from_tab = bar.read_with(cx, |bar, _| {
            bar.tray_tab_visual(&bar.tabs[0], px(TAB_WIDTH_PX))
        });

        // 同一条终端：名字 / 目录 / 程序方块必须逐项相等。
        assert_eq!(from_panel.title, from_tab.title, "两处拖拽的标题必须一致");
        assert_eq!(from_panel.cwd, from_tab.cwd, "两处拖拽的目录必须一致");
        assert_eq!(
            from_panel.program.icon, from_tab.program.icon,
            "两处拖拽的程序图标必须一致"
        );
        assert_eq!(
            from_panel.program.tile, from_tab.program.tile,
            "两处拖拽的方块底色必须一致"
        );
        assert_eq!(from_panel.dot, from_tab.dot, "两处拖拽的状态点必须一致");
        assert_eq!(
            from_panel.streaming, from_tab.streaming,
            "两处拖拽的扫光状态必须一致"
        );

        // 高度：预览必须按**标签在托盘里的实际高度**画（托盘高减去上下
        // 内边距），不是托盘外框高度——直接用 36 会让预览比原标签高 6px。
        assert_eq!(TRAY_TAB_HEIGHT_PX, TRAY_HEIGHT_PX - TRAY_PADDING_PX * 2.0);
    }

    /// 31 个内置主题下，托盘的关键对比度都必须站得住。
    ///
    /// `tray_colors` 全部从主题令牌推导，而令牌是按**各自的用途**调的
    /// （`elevated_background` 表示「抬起一档」、`icon_muted` 表示「禁用」），
    /// 直接拿来当托盘色会在部分主题上失效。实测过的两类具体故障：
    ///
    /// - 6 个主题的 `elevated_background` 与背景同色 → 选中标签与托盘底
    ///   只差 1.01–1.04，看不出当前标签是哪个；
    /// - `icon_muted` 在 macos26-light 上对托盘底只有 1.33 → 目录名消失。
    ///
    /// 所以这里对每个主题跑真实的推导，把「看得出来吗」钉成数字。
    #[test]
    fn tray_colors_stay_readable_across_all_builtin_themes() {
        let themes = crate::theme::load_builtin_themes_for_tests();
        assert!(themes.len() >= 30, "内置主题数量异常：{}", themes.len());

        let mut failures = Vec::new();
        for app in &themes {
            let theme = app.ui;
            let tray = TabBar::tray_colors(theme);

            // 选中的标签必须能从托盘底里「浮」出来。
            let sel = TabBar::contrast_ratio(tray.selected, tray.tray);
            if sel < 1.08 {
                failures.push(format!("{}: 选中标签对托盘底仅 {sel:.2}", app.id));
            }
            // 未选中标签的标题必须读得清。
            let muted = TabBar::contrast_ratio(tray.muted, tray.tray);
            if muted < 2.5 {
                failures.push(format!("{}: 未选中标签文字对托盘底仅 {muted:.2}", app.id));
            }
            // 目录段比标题淡一档，但也不能淡到看不见。
            let dim = TabBar::contrast_ratio(tray.dim, tray.tray);
            if dim < 2.0 {
                failures.push(format!("{}: 目录段对托盘底仅 {dim:.2}", app.id));
            }
            // 托盘是一张 island 卡片：必须能从标题栏的 frame 底色里分出来
            // （否则整条标签栏糊进标题栏）。frame 由 island_frame_background
            // 派生，对比度在所有内置主题下都有保证。
            let frame = app.island_frame_background();
            let tray_vs_frame = TabBar::contrast_ratio(tray.tray, frame);
            if tray_vs_frame < 1.04 {
                failures.push(format!("{}: 托盘对 frame 仅 {tray_vs_frame:.2}", app.id));
            }
            // 悬停与选中必须是两级**不同**的台阶，否则分不清「悬停中」
            // 和「已选中」。方向也要对：选中比悬停更远离背景。
            let hover_vs_tray = TabBar::contrast_ratio(tray.hover, tray.tray);
            if hover_vs_tray < 1.04 {
                failures.push(format!("{}: 悬停对托盘底仅 {hover_vs_tray:.2}", app.id));
            }
            if hover_vs_tray >= sel {
                failures.push(format!(
                    "{}: 悬停({hover_vs_tray:.2}) 不比选中({sel:.2})更弱，两级台阶分不开",
                    app.id
                ));
            }
            // **色相一致性**：四个层次必须同属一个色系。
            //
            // 这是「黑褐色背景上浮出黑绿色标签」那类突兀感的量化标准——
            // 曾经的实现各层取不同用途的令牌，monokai 的 Δhue 到 10°、
            // rose-pine-dawn 到 22°，看起来像两套配色拼在一起。
            let base = TabBar::hue_of(theme.app_background);
            for (name, color) in [
                ("托盘", tray.tray),
                ("悬停", tray.hover),
                ("选中", tray.selected),
            ] {
                if let Some(drift) = TabBar::hue_drift(base, TabBar::hue_of(color))
                    && drift > 3.0
                {
                    failures.push(format!(
                        "{}: {name}相对应用背景色相漂移 {drift:.1}°",
                        app.id
                    ));
                }
            }
            // 选中标签上的文字。
            let text = TabBar::contrast_ratio(tray.text, tray.selected);
            if text < 3.0 {
                failures.push(format!("{}: 选中标签文字仅 {text:.2}", app.id));
            }
        }
        assert!(
            failures.is_empty(),
            "托盘配色问题：\n{}",
            failures.join("\n")
        );
    }

    /// 预览不能只有一个"浮动"的方块和文字：未选中标签本身是透明底，在托盘里
    /// 靠托盘托着，脱离托盘后必须自己补一层底色，否则看起来就是文字在飘。
    ///
    /// 这里钉住的是「补底色这件事必须发生」这个不变量——托盘底色与选中标签
    /// 底色必须不同，否则补上去也看不出来。
    #[gpui::test]
    fn preview_has_a_surface_not_just_text(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);
        let theme = cx.update(|cx| cx.theme().ui);
        let tray = TabBar::tray_colors(theme);
        assert_ne!(
            tray.tray, tray.selected,
            "托盘底与选中标签底必须不同：预览靠补托盘底来避免「文字浮空」"
        );
        assert_ne!(
            tray.tray, tray.hover,
            "hover 高光不能与托盘底同色，否则悬停提示看不见"
        );
    }

    /// 编辑器标签栏必须拒绝 agent 状态——agent 只属于跑着它的终端标签。
    ///
    /// 同一窗口里有**两个** `TabBar`：终端栏（`tab-bar`）与编辑器栏
    /// （`editor-tab-bar`）。两者共用同一套渲染代码，所以「agent 不波及编辑器」
    /// 不能靠「编辑器不调用 `set_tab_agent`」这个约定——那只在没人改动时才成立。
    /// 这条钉住真正的边界：编辑器栏显式关掉接收后，即使把 agent 状态喂给它，
    /// 也必须原样拒绝（不改图标、不设状态点）。
    #[gpui::test]
    fn editor_tab_bar_rejects_agent_state(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);
        let bar = cx.update(|cx| {
            TabBar::new_with_tabs(
                "editor-tab-bar",
                cx,
                vec![TabItem::new("file-1", "main.rs")],
            )
        });
        bar.update(cx, |bar, cx| bar.set_accepts_agent_state(false, cx));

        let outcome = bar.update(cx, |bar, cx| {
            bar.set_tab_agent(
                "file-1",
                TabAgentSnapshot {
                    agent: Some(CLIAgent::Claude),
                    status: AgentStatus::Working,
                    streaming: true,
                    ..Default::default()
                },
                cx,
            )
        });

        assert_eq!(outcome, None, "编辑器栏必须拒绝 agent 状态");
        bar.read_with(cx, |bar, _| {
            let tab = &bar.tabs[0];
            assert_eq!(tab.agent_status, None, "编辑器标签不该有 agent 状态点");
            assert!(
                !matches!(tab.icon, Some(Icon::AgentIcon { .. })),
                "编辑器标签不该被换成 agent 图标，实际是 {:?}",
                tab.icon
            );
        });
    }

    /// 终端标签栏必须接受 agent 状态——上一条的对照，防止守卫写成「一律拒绝」。
    #[gpui::test]
    fn terminal_tab_bar_accepts_agent_state(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);
        let bar = cx.update(|cx| {
            TabBar::new_with_tabs("tab-bar", cx, vec![TabItem::new("tab-1", "claude")])
        });
        assert!(
            bar.read_with(cx, |bar, _| bar.accepts_agent_state),
            "终端栏默认必须接受 agent 状态"
        );

        bar.update(cx, |bar, cx| {
            bar.set_tab_agent(
                "tab-1",
                TabAgentSnapshot {
                    agent: Some(CLIAgent::Claude),
                    status: AgentStatus::Working,
                    streaming: true,
                    ..Default::default()
                },
                cx,
            );
        });

        bar.read_with(cx, |bar, _| {
            let tab = &bar.tabs[0];
            assert_eq!(tab.agent_status, Some(AgentStatus::Working));
            assert!(matches!(tab.icon, Some(Icon::AgentIcon { .. })));
        });
    }

    /// `TabItem` 的品牌色必须来自图标本身携带的 `accent_rgb`。
    ///
    /// 渲染层若自己再查一次 `CLIAgent`，就多了一个「图标画的是 A、扫光按 B 取色」
    /// 的错配来源。这里锁住两者同源。
    #[test]
    fn tab_item_brand_color_comes_from_its_icon() {
        use crate::agent::CLIAgent;

        let tab = TabItem {
            icon: Some(Icon::AgentIcon {
                path: CLIAgent::Claude.icon_path(),
                rgb: CLIAgent::Claude.icon_rgb(),
                accent_rgb: CLIAgent::Claude.accent_rgb(),
            }),
            ..TabItem::new("t", "terminal")
        };
        assert_eq!(
            tab.agent_accent_rgb(),
            Some(CLIAgent::Claude.accent_rgb()),
            "品牌色必须与图标携带的 accent_rgb 一致"
        );

        // 非 agent 图标没有品牌色（普通终端 / 编辑器 tab）。
        let plain = TabItem::new("t2", "terminal");
        assert_eq!(plain.agent_accent_rgb(), None);
    }

    /// 「需关注」红点的让位规则。
    #[test]
    fn attention_dot_yields_to_modified_only() {
        let base = |needs_attention, is_modified| TabItem {
            needs_attention,
            is_modified,
            ..TabItem::new("t", "terminal")
        };

        // 没在等你看 → 不画。
        assert!(!should_show_attention_dot(&base(false, false)));

        // 普通的「后台响了铃」→ 画。
        assert!(should_show_attention_dot(&base(true, false)));

        // 有未保存改动 → 让位给灰点。
        assert!(!should_show_attention_dot(&base(true, true)));
    }

    /// 「正在输出」的判定看真实输出，不看回合状态。
    ///
    /// `Working` 是 agent 上报的回合状态，可能被迟到的 `Stop`（旧版 opencode
    /// 桥接甚至没有映射回合结束事件）拖住几十分钟；扫光若只看它，agent
    /// 安静下来后还会继续转。
    #[test]
    fn streaming_requires_real_output_not_just_working() {
        use crate::agent::AgentStatus;

        let working = TabItem {
            agent_status: Some(AgentStatus::Working),
            agent_streaming: false,
            ..TabItem::new("t", "terminal")
        };
        assert!(
            !working.is_agent_streaming(),
            "Working 但已停止输出时不算在输出"
        );

        let streaming = TabItem {
            agent_streaming: true,
            ..working
        };
        assert!(
            streaming.is_agent_streaming(),
            "Working 且正在输出时算在输出"
        );

        let done = TabItem {
            agent_status: Some(AgentStatus::Done),
            agent_streaming: true,
            ..TabItem::new("t", "terminal")
        };
        assert!(
            !done.is_agent_streaming(),
            "回合已结束时即便有残余输出也不算在输出"
        );
    }

    /// **组合断言**：agent 跑完后，红点标志必须真的能画出来。
    ///
    /// 这条是本模块最容易「两半都对、合起来错」的地方：`workspace::should_mark_unread`
    /// 只认 `Working → Done` 边沿，而那一刻 `agent_status` 必然是 `Done`。
    /// 若 `should_show_attention_dot` 在"有 agent 状态点"时让位（曾经如此），
    /// 标志被点亮后**永远画不出来**——两个纯函数各自都有测试，却没有任何一条
    /// 覆盖它们的组合。这里显式把两边接起来断言。
    #[test]
    fn done_edge_flag_actually_renders_a_dot() {
        use crate::workspace::workspace::should_mark_unread;
        use AgentStatus::*;

        // 后台 tab：agent 从 Working 走到 Done。
        let previous = Some(Working);
        let next = Done;
        let is_active = false;
        assert!(
            should_mark_unread(previous, next, is_active),
            "前提：后台 tab 的 Working → Done 边沿应点亮标志"
        );

        // 标志点亮后的 tab 状态：Done 让 `agent_dot` 返回 `Some`（绿实心点可见）。
        let tab = TabItem {
            needs_attention: true,
            is_modified: false,
            agent_status: Some(next),
            ..TabItem::new("t", "terminal")
        };
        assert!(
            agent_dot(next).is_some(),
            "前提：Done 确实有图标状态点，所以旧的让位规则会吞掉红点"
        );
        assert!(
            should_show_attention_dot(&tab),
            "agent 跑完点亮的红点必须真的画出来，不能被图标状态点吞掉"
        );

        // 用户切过去看过 → 标志被清（`set_active_tab` 的语义），红点随之消失。
        let viewed = TabItem {
            needs_attention: false,
            ..tab
        };
        assert!(
            !should_show_attention_dot(&viewed),
            "看过之后红点必须消失，否则「未读」语义就没了"
        );
    }

    /// 叠放必须「扁平」：每层缩放后**小于**单个方块，层间只靠位移分开，
    /// 且顶层缩放不能小于下层的字号可辨下限。
    ///
    /// 用户反馈过两版问题：一是每层都描边 → 边框很厚、外面还有一圈黑边；
    /// 二是错位太大 → 叠得又宽又散。这条把几何与「只有顶层描边」钉住。
    #[test]
    fn stacked_tiles_stay_flat_and_compact() {
        // 用「实际渲染出来的尺寸」断言，而不是对常量本身下结论——
        // 后者编译期就恒真，改坏了也拦不住。
        let layers: Vec<f32> = (0..TILE_STACK_MAX)
            .map(|i| TILE_SIZE_PX * (TILE_STACK_SCALE + TILE_STACK_SCALE_STEP * i as f32))
            .collect();

        // 每层都比单方块小，否则叠起来比单个还大，"折叠"感就没了。
        let biggest = layers.iter().copied().fold(0.0_f32, f32::max);
        assert!(
            biggest <= TILE_SIZE_PX + 0.5,
            "叠放层 {biggest}px 不应超过单个方块 {TILE_SIZE_PX}px"
        );
        // 缩得不能太狠：18px 以下图形就糊了。
        let smallest = layers.iter().copied().fold(f32::MAX, f32::min);
        assert!(
            smallest >= 18.0,
            "最小的叠放层 {smallest}px 太小，图形会糊成一团"
        );
        // 后一层必须比前一层大：层次全靠缩放递进（叠放层一律不描边）。
        for pair in layers.windows(2) {
            assert!(
                pair[1] > pair[0],
                "叠放层必须逐层放大，{:?} 没有递增",
                layers
            );
        }
        // 错位要明显小于最小层宽，否则叠出来是一串而不是一叠。
        assert!(
            TILE_STACK_STEP_PX < smallest / 2.0,
            "错位 {}px 相对 {smallest}px 的层宽太大，会显得又宽又散",
            TILE_STACK_STEP_PX
        );
        // 整叠宽度仍要明显窄于两个并排方块，才值得用"叠"。
        let width = biggest + TILE_STACK_STEP_PX * (TILE_STACK_MAX as f32 - 1.0);
        assert!(
            width < TILE_SIZE_PX * 2.0,
            "{width}px 的整叠已超过两个方块宽，叠放失去意义"
        );
        // 层数上限不能是 1：那就等于没做叠放。
        assert!(layers.len() >= 2, "叠放至少要能容纳两层");
    }

    /// 新建的终端标签**第一帧**就该有程序方块，不能等终端吐出标题/PWD。
    ///
    /// herdr 没有这个空窗：它的标签视觉是从已存在的 pane 里 `lead()` 出来的，
    /// 天然总有 `program`。deepterm 的标签是独立实体，不在创建时主动填
    /// `tiles` 就是空的——表现就是「新标签没图标，点一下才出现」。
    #[gpui::test]
    fn fresh_tab_has_a_program_tile_before_any_output(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);

        // 一个刚建出来、还没跑过命令的 shell：`foreground_program` 应回落到
        // shell 程序本身，而不是空。
        let shell_program = crate::programs::of(None, &["bash".to_string()]);
        // 键是 `shell`（图标/底色都来自条目），名字保留具体 shell 名
        // （bash / zsh / fish）——标题里要区分是哪个 shell，而 herdr 的
        // `tile()` 用的也只是条目的 icon/tile，不看 name。
        assert_eq!(shell_program.key, "shell", "bash 属于 shell 类别");
        assert!(shell_program.shell, "shell 标记必须置上");
        assert_eq!(shell_program.name, "bash", "名字保留具体 shell");
        assert!(
            shell_program.icon.is_some(),
            "shell 条目必须带图标，否则新标签画不出方块"
        );
        assert!(shell_program.tile.is_some(), "shell 条目必须带方块底色");

        let mut tab = TabItem::new("fresh", "bash");
        let tile = TileProgram::from_program(&shell_program);
        tab.tiles = vec![tile.clone()];

        // 叠放列表非空 → `render_program_tiles` 会画出一个方块。
        assert_eq!(tab.stacked_tiles(None).len(), 1);
        assert_eq!(
            tab.stacked_tiles(None)[0].icon,
            tile.icon,
            "首个方块必须就是 shell 的图标"
        );

        // 反向确认：没有 `tiles` 时才会退化成「无方块」——这正是修复前的状态。
        let bare = TabItem::new("bare", "bash");
        assert!(bare.tiles.is_empty());

        // 空 argv（终端刚建、还没跑任何命令）必须直接落到 shell 条目：
        // 这是「新标签第一帧就有 Bash 图标」的数据前提。若这里返回空
        // Program，无论 workspace 那边怎么刷新都画不出方块。
        let fresh = crate::programs::of(None, &[]);
        assert_eq!(fresh.key, "shell", "空 argv 应解析成 shell");
        assert!(fresh.shell);
        assert!(
            fresh.icon.is_some() && fresh.tile.is_some(),
            "shell 条目必须同时有图标与底色，否则第一帧是空方块"
        );
    }

    /// 一个标签里有多个 panel 时，程序方块按「叠放」渲染：选中的那个在
    /// **最后**（绘制顺序的最后 = 视觉最上层），其余保持面板顺序。
    ///
    /// 这是"多终端合成一格"的核心显示规则，坏掉的表现是：切了 panel 但
    /// 标签上的图标不跟着换到最前面，或者干脆只显示一个方块。
    #[test]
    fn stacked_tiles_put_the_selected_panel_on_top() {
        let vim = crate::programs::of(None, &["vim".to_string()]);
        let node = crate::programs::of(None, &["node".to_string()]);
        let claude = crate::programs::of(Some("claude-code"), &[]);

        let mut tab = TabItem::new("t", "vim");
        tab.tiles = vec![
            TileProgram::from_program(&vim),
            TileProgram::from_program(&node),
            TileProgram::from_program(&claude),
        ];

        // 没有选中信息：原序。
        let plain = tab.stacked_tiles(None);
        assert_eq!(plain.len(), 3);
        assert_eq!(plain[0].name, vim.name);
        assert_eq!(plain[2].name, claude.name);

        // 选中中间那个（node）：它被挪到末尾 = 最上层。
        let stacked = tab.stacked_tiles(Some(1));
        assert_eq!(stacked.len(), 3, "叠放不能丢方块");
        assert_eq!(
            stacked.last().map(|t| t.name.as_str()),
            Some(node.name.as_str()),
            "选中的 panel 必须排在最上层"
        );
        assert_eq!(stacked[0].name, vim.name, "其余保持相对顺序");
        assert_eq!(stacked[1].name, claude.name);

        // 越界的选中索引不该 panic，也不该丢东西。
        let out_of_range = tab.stacked_tiles(Some(99));
        assert_eq!(out_of_range.len(), 3);

        // 一个 panel 都没有 `tiles` 时退回单个 program 方块。
        let single = TabItem::new("t2", "zsh");
        assert_eq!(single.stacked_tiles(None).len(), 1);
    }

    /// 发行版 OS 图标已整体移除：`RemoteOS::icon()` 只给通用图标，
    /// 且 `assets/icons/` 下不再有那些发行版 logo。
    #[test]
    fn os_logos_are_gone_from_the_bundle() {
        use gpui::AssetSource as _;
        for stale in [
            "icons/macos.svg",
            "icons/ubuntu.svg",
            "icons/debian.svg",
            "icons/centos.svg",
            "icons/arch.svg",
            "icons/windows.svg",
            "icons/linuxmint.svg",
            "icons/fedora.svg",
            "icons/rhel.svg",
            "icons/opensuse.svg",
            "icons/manjaro.svg",
            "icons/linux.svg",
            "icons/workspace.svg",
        ] {
            assert!(
                crate::assets::Assets.load(stale).is_err()
                    || matches!(crate::assets::Assets.load(stale), Ok(None)),
                "{stale} 应当已从资源里删除"
            );
        }
    }

    /// 面板标题栏与右键菜单用到的图标必须真的在资源里。
    ///
    /// 这类失效很隐蔽：路径写错时 gpui 只是画不出东西，不报错、不 panic，
    /// 表现得就是「按钮在、图标没了」。所以直接查 `Assets`，而不是只断言
    /// 路径字符串长得对。
    #[test]
    fn pane_and_menu_icons_resolve_to_embedded_assets() {
        for path in [
            Icon::SplitRight.path(),
            Icon::SplitDown.path(),
            Icon::Zoom.path(),
            Icon::Unzoom.path(),
            Icon::PanelRight.path(),
            Icon::Square.path(),
            // 菜单里直接用的字面量路径（`MenuIcon::new` 要 `&'static str`）。
            SharedString::new_static("icons/panel-right.svg"),
            SharedString::new_static("icons/square.svg"),
            SharedString::new_static("icons/search-xmark.svg"),
        ] {
            assert!(
                crate::assets::Assets::get(path.as_ref()).is_some(),
                "{path} 不在嵌入资源里"
            );
        }
    }

    /// 每个 `CLIAgent` 的图标都必须在嵌入资源里真实存在。
    ///
    /// 这是最容易悄无声息失效的一环：`icon_path()` 返回一个不存在的路径时
    /// gpui 只是画不出东西，不报错、不 panic，tab 上就是空一块。所以直接拿
    /// `Assets::get` 查一遍，而不是只断言路径字符串长得对。
    #[test]
    fn every_agent_icon_resolves_to_an_embedded_asset() {
        for agent in CLIAgent::ALL {
            let icon = Icon::AgentIcon {
                path: agent.icon_path(),
                rgb: agent.icon_rgb(),
                accent_rgb: agent.accent_rgb(),
            };
            let path = icon.path();
            assert!(
                crate::assets::Assets::get(path.as_ref()).is_some(),
                "{agent:?} 的图标 {path} 不在嵌入资源里"
            );
        }
    }
}
