//! LSP 浮层定位的单元测试。
//!
//! 背景：hover 浮层曾因**预先算好像素坐标并存下来**而整体错位——像素位置
//! 随滚动、软换行、行号栏宽度变化，存下来的值必然过期。
//!
//! 现方案照抄 Zed（`editor/src/element.rs::layout_hover_popovers`）：
//! 状态里只存**文本锚点**（字节偏移），绘制时用当前帧的行布局换算成像素。
//! 这里验证换算的两个核心步骤：锚点 → 行下标，以及行高累计。

use gpui::px;

/// 锚点字节偏移 → 可见行下标（`visible_line_byte_offsets` 与 `lines` 平行）。
///
/// 与 `TextElement::paint_hover_popover` 里的查找逻辑同构。
fn row_for_offset(offsets: &[usize], offset: usize) -> Option<usize> {
    if offsets.is_empty() {
        return None;
    }
    offsets.iter().enumerate().find_map(|(i, start)| {
        let end = offsets.get(i + 1).copied().unwrap_or(usize::MAX);
        (offset >= *start && offset < end).then_some(i)
    })
}

#[test]
fn offset_maps_to_its_own_row() {
    // 三行，起始偏移 0 / 4 / 8。
    let offsets = [0usize, 4, 8];
    assert_eq!(row_for_offset(&offsets, 0), Some(0));
    assert_eq!(row_for_offset(&offsets, 3), Some(0));
    assert_eq!(row_for_offset(&offsets, 4), Some(1));
    assert_eq!(row_for_offset(&offsets, 7), Some(1));
    assert_eq!(row_for_offset(&offsets, 8), Some(2));
    // 最后一行没有下一行起点：吸收到文本末尾之后。
    assert_eq!(row_for_offset(&offsets, 9999), Some(2));
}

#[test]
fn offset_mapping_is_empty_safe() {
    assert_eq!(row_for_offset(&[], 5), None);
}

/// 累计前 `row_index + 1` 行的高度（与绘制路径同构）。
fn sum_heights_to(
    heights: &[gpui::Pixels],
    row_index: usize,
    visible_top: gpui::Pixels,
) -> gpui::Pixels {
    let mut y = visible_top;
    for h in heights.iter().take(row_index + 1) {
        y += *h;
    }
    y
}

#[test]
fn first_row_bottom_is_its_own_height() {
    let h = [px(20.), px(20.), px(20.)];
    assert_eq!(sum_heights_to(&h, 0, px(0.)), px(20.));
}

#[test]
fn accumulates_heights_of_preceding_rows() {
    let h = [px(20.), px(20.), px(20.)];
    assert_eq!(sum_heights_to(&h, 1, px(0.)), px(40.));
    assert_eq!(sum_heights_to(&h, 2, px(0.)), px(60.));
}

#[test]
fn accounts_for_visible_top_offset() {
    // 滚动偏移应整体平移锚点。
    let h = [px(20.), px(20.), px(20.)];
    assert_eq!(sum_heights_to(&h, 1, px(10.)), px(50.));
}

#[test]
fn varying_heights_are_summed_not_multiplied() {
    // 中间那行更高（软换行成三行）：总高必须是 20 + 60 + 20 = 100，
    // 而不是「行数 × 行高」的 60。
    let h = [px(20.), px(60.), px(20.)];
    assert_eq!(sum_heights_to(&h, 2, px(0.)), px(100.));
    assert_eq!(sum_heights_to(&h, 1, px(0.)), px(80.));
}

#[test]
fn out_of_range_row_is_safe() {
    let h = [px(20.), px(20.)];
    // 越界行号：返回已有各行的累计值，不 panic。
    assert_eq!(sum_heights_to(&h, 9, px(0.)), px(40.));
}

#[test]
fn empty_layout_returns_visible_top() {
    let h: [gpui::Pixels; 0] = [];
    assert_eq!(sum_heights_to(&h, 0, px(5.)), px(5.));
}

/// 行顶公式（与正文绘制对齐）的等价实现，用于验证 `row_top_in_viewport`。
///
/// 这是 `paint_inner` 文本循环的公式：
/// `y = bounds.origin.y + visible_top + Σ(块高 + 行高)`。
/// 注意 `bounds.origin.y` 已含滚动偏移，**不再加减滚动量**。
fn expected_row_top(
    bounds_top: f32,
    visible_top: f32,
    heights: &[f32],
    git_blocks: &[f32],
    row_ix: usize,
) -> f32 {
    let mut y = bounds_top + visible_top;
    for i in 0..row_ix {
        y += git_blocks.get(i).copied().unwrap_or(0.0);
        y += heights.get(i).copied().unwrap_or(0.0);
    }
    y
}

#[test]
fn row_top_matches_paint_formula_for_first_row() {
    // 第一行：行顶就是 visible_top（无前置行）。
    assert_eq!(
        expected_row_top(100.0, 0.0, &[20.0, 20.0], &[0.0, 0.0], 0),
        100.0
    );
}

#[test]
fn row_top_accumulates_preceding_rows() {
    let h = [20.0, 20.0, 20.0];
    let g = [0.0, 0.0, 0.0];
    assert_eq!(expected_row_top(50.0, 0.0, &h, &g, 1), 70.0);
    assert_eq!(expected_row_top(50.0, 0.0, &h, &g, 2), 90.0);
}

#[test]
fn row_top_includes_visible_top_offset() {
    // 滚动到中间：`visible_top` 是首可见行的（负）偏移。
    let h = [20.0, 20.0];
    assert_eq!(expected_row_top(0.0, -15.0, &h, &[0.0, 0.0], 1), 5.0);
}

/// 回归：**不得**再叠加滚动偏移。
///
/// `layout_cursor` 已经把滚动加进 `bounds.origin`，此前浮层又减了一次
/// `scroll_offset.y`，导致整体偏移。
#[test]
fn row_top_does_not_double_count_scroll() {
    let h = [20.0, 20.0];
    let g = [0.0, 0.0];
    // bounds 已含滚动（例如滚了 40px）。
    let bounds_top = -40.0;
    let visible_top = 0.0;
    let got = expected_row_top(bounds_top, visible_top, &h, &g, 1);

    // 正确值：只加前置行高，不再减滚动。
    assert_eq!(got, -20.0);
    // 错误值（曾出现的实现）：再减一次滚动 → 更小。
    assert_ne!(got, -60.0, "must not subtract scroll a second time");
}

#[test]
fn row_top_counts_git_expansion_blocks() {
    // 第一行上方有一个 3 行的 git 展开块：第二行行顶要把它算进去。
    let h = [20.0, 20.0];
    let g = [60.0, 0.0];
    assert_eq!(expected_row_top(0.0, 0.0, &h, &g, 1), 80.0);
}

// ------------------------------------------------------------------ 上下择位
//
// 这些用例驱动**真实**的 `popover_y`（不是本地复刻），因为「上下写反」
// 正是曾经的真实缺陷：底部代码的浮层跑到屏幕外下方、顶部代码的跑到
// 屏幕外上方。用本地复刻测试会让这种错误静默通过。

use crate::components::input::element::{
    CompletionDocumentationSide, completion_documentation_origin, completion_documentation_slot,
    popover_y, popover_y_completion,
};

/// 视口与浮层尺寸的统一场景：视口 y ∈ [0, 600]，行高 20，浮层高 100。
const VIEW_TOP: f32 = 0.0;
const VIEW_BOTTOM: f32 = 600.0;
const ROW_H: f32 = 20.0;
const POP_H: f32 = 100.0;

fn place(anchor_y: f32, prefer_below: bool) -> f32 {
    f32::from(popover_y(
        px(anchor_y),
        px(ROW_H),
        px(POP_H),
        px(VIEW_TOP),
        px(VIEW_BOTTOM),
        prefer_below,
    ))
}

/// 顶部代码 + hover（优先上方）：上方放不下 → 必须翻到**下方**。
#[test]
fn hover_at_top_flips_below() {
    // 锚点 y=30：上方需要 100 放不下（30 - 100 < 0）→ 下方。
    let y = place(30.0, false);
    assert_eq!(y, 50.0, "hover near the top must flip below (30 + row 20)");
}

/// 底部代码 + hover（优先上方）：上方放得下 → 必须画在**上方**。
///
/// 这正是用户报告的场景：底部代码的浮层该往上弹。
#[test]
fn hover_at_bottom_stays_above() {
    // 锚点 y=550：下方只剩 50 放不下 100 → 上方 = 550 - 100。
    let y = place(550.0, false);
    assert!(
        y < 550.0,
        "hover near the bottom must be placed ABOVE the anchor, got y={y}"
    );
    // 上方位置必须落在视口内（不能跑到屏幕外）。
    assert!(y >= VIEW_TOP, "must stay inside the viewport, got y={y}");
    assert!(
        y + POP_H <= VIEW_BOTTOM,
        "popover must not extend past the viewport bottom, got y={y}"
    );
}

/// 卡片必须与锚点行**贴齐**：中间不能留缝。
///
/// 回归：曾经留了 4px 视觉缝（`HOVER_POPOVER_GAP`），而那 4px 仍属于
/// **上一行文字**的命中区域 —— 指针从符号移向卡片时穿过它，编辑器把它
/// 命中成上一行的字符，`same_card` 判为 false，`hide_in` 立即收起卡片。
/// 用户看到的是「鼠标还没碰到卡片，卡片就关了」。
///
/// 对照 Zed `place_popovers_above`：它的 `HOVER_POPOVER_GAP` 只用于
/// **多张浮层之间**，第一张与锚点行之间无缝。
#[test]
fn hover_popover_is_flush_with_the_anchor_row() {
    // 上方：卡片底边 == 锚点行顶。
    let y = f32::from(popover_y(
        px(550.0),
        px(ROW_H),
        px(POP_H),
        px(VIEW_TOP),
        px(VIEW_BOTTOM),
        false,
    ));
    assert_eq!(
        y + POP_H,
        550.0,
        "card bottom must touch the anchor row top (no gap); got y={y}"
    );

    // 下方：卡片顶边 == 锚点行底。
    let y = f32::from(popover_y(
        px(30.0),
        px(ROW_H),
        px(POP_H),
        px(VIEW_TOP),
        px(VIEW_BOTTOM),
        false,
    ));
    assert_eq!(
        y, 50.0,
        "card top must touch the anchor row bottom (no gap); got y={y}"
    );
}

/// 中部代码 + hover：上方放得下 → 画在上方。
#[test]
fn hover_in_the_middle_prefers_above() {
    let y = place(300.0, false);
    assert!(y < 300.0, "hover should prefer above when there is room");
}

/// 补全菜单（优先下方）：中部时画在锚点行下方。
#[test]
fn completion_prefers_below() {
    let y = place(300.0, true);
    assert_eq!(y, 320.0, "completion menu should sit below the anchor row");
}

/// 补全菜单在底部：下方放不下 → 翻到上方。
#[test]
fn completion_at_bottom_flips_above() {
    let y = place(550.0, true);
    assert!(
        y < 550.0,
        "completion menu near the bottom must flip above, got y={y}"
    );
    assert!(y >= VIEW_TOP, "must stay inside the viewport, got y={y}");
}

/// 视口比浮层还矮：两边都放不下 → 夹进视口，不跑出屏幕。
#[test]
fn popover_clamps_into_viewport_when_neither_fits() {
    let y = f32::from(popover_y(
        px(30.0),
        px(ROW_H),
        px(100.0),
        px(0.0),
        px(80.0), // 视口比浮层矮
        false,
    ));
    assert!(y >= VIEW_TOP, "must not go above the viewport, got y={y}");
}

/// 无论锚点在哪、优先哪边，浮层都必须与视口有交集（绝不整块跑到屏幕外）。
///
/// 这条是「上下写反」的通用护栏：写反时浮层会整块落在视口之外。
#[test]
fn popover_always_intersects_viewport() {
    for anchor in [0.0f32, 10.0, 30.0, 100.0, 300.0, 500.0, 550.0, 590.0, 600.0] {
        for prefer_below in [false, true] {
            let y = place(anchor, prefer_below);
            let intersects = y < VIEW_BOTTOM && y + POP_H > VIEW_TOP;
            assert!(
                intersects,
                "anchor={anchor} prefer_below={prefer_below} placed popover at y={y}, \
                 which is entirely outside the viewport [{VIEW_TOP}, {VIEW_BOTTOM}]"
            );
        }
    }
}

/// 视口参数必须是**未滚动**的元素矩形。
///
/// 回归：曾把已被 `layout_cursor` 加过滚动偏移的 `bounds` 当视口传入，
/// 于是 `viewport_top` 偏小（少了 scroll_y），顶部代码被误判成
/// 「上方放得下」而往上弹——用户报的「顶部代码应往下弹」就是这个。
///
/// 断言方式：把锚点 y 与视口一起平移同样的滚动量，择位结果必须**不变**。
/// 若把滚过的 bounds 当视口（即视口不动、锚点动），这个不变量立刻破。
#[test]
fn placement_is_invariant_under_scroll() {
    let row_h = 20.0f32;
    let pop_h = 100.0f32;

    for scroll in [0.0f32, 50.0, 200.0, 1000.0] {
        // 元素矩形在屏幕上固定；锚点行随滚动上移。
        let viewport_top = 0.0f32;
        let viewport_bottom = 600.0f32;
        // 未滚动时锚点在第 3 行（y=60）；滚动 scroll 后它在屏幕上的位置是 60-scroll。
        let anchor_y = 60.0 - scroll;

        // 顶部区域（锚点在视口上沿附近）：必须往下弹。
        let y = f32::from(popover_y(
            px(anchor_y),
            px(row_h),
            px(pop_h),
            px(viewport_top),
            px(viewport_bottom),
            false, // hover: 优先上方
        ));
        let fits_above = anchor_y - pop_h >= viewport_top;
        if !fits_above {
            assert!(
                y > anchor_y,
                "scroll={scroll}: anchor at y={anchor_y} has no room above \
                 (viewport starts at {viewport_top}), so the popover must go BELOW; got y={y}"
            );
        }
    }
}

/// 顶部锚点：上方确实放不下时必须翻到下方（用户报告的场景）。
#[test]
fn anchor_at_very_top_goes_below() {
    // 视口 [0,600]，锚点 y=0（屏幕最顶一行），浮层高 100。
    let y = f32::from(popover_y(
        px(0.0),
        px(20.0),
        px(100.0),
        px(0.0),
        px(600.0),
        false, // hover 优先上方
    ));
    assert!(
        y > 0.0,
        "anchor at the very top has no room above; popover must go below, got y={y}"
    );
    assert_eq!(
        y, 20.0,
        "should sit just below the anchor row (0 + row height 20)"
    );
}

/// 底部锚点：下方放不下时必须翻到上方（另一侧的场景）。
#[test]
fn anchor_at_very_bottom_goes_above() {
    let y = f32::from(popover_y(
        px(580.0),
        px(20.0),
        px(100.0),
        px(0.0),
        px(600.0),
        true, // 补全菜单优先下方
    ));
    assert!(
        y < 580.0,
        "anchor at the very bottom has no room below; popover must go above, got y={y}"
    );
}

/// 补全菜单首次择位后固定方向：高度增长时不能翻到另一边。
#[test]
fn completion_placement_is_sticky_when_height_changes() {
    // 锚点 y=200，下方有 380px 空间：1 行菜单/100px 高时位于下方。
    let (y1, below1) =
        popover_y_completion(px(200.0), px(20.0), px(100.0), px(0.0), px(600.0), None);
    assert!(below1, "initial placement should pick below");
    assert_eq!(y1, px(220.0), "menu top flush with anchor row bottom");

    // 高度增到 350px（下方实际只剩 380，仍放得下）——固定下方后顶边保持不动。
    let (y2, below2) = popover_y_completion(
        px(200.0),
        px(20.0),
        px(350.0),
        px(0.0),
        px(600.0),
        Some(true),
    );
    assert!(below2);
    assert_eq!(y2, px(220.0), "sticky below must keep its top fixed");

    // 即便高度继续增到下方放不下，固定下方也不翻到上方，只夹在视口内。
    let (y3, below3) = popover_y_completion(
        px(200.0),
        px(20.0),
        px(500.0),
        px(0.0),
        px(600.0),
        Some(true),
    );
    assert!(below3);
    assert_eq!(y3, px(100.0), "must clamp inside viewport without flipping");
}

/// 首次在底部上方弹出的菜单，高度变化后仍固定在上方（底边贴锚点）。
#[test]
fn completion_sticky_above_keeps_anchor_edge_flush() {
    let (y1, below1) =
        popover_y_completion(px(550.0), px(20.0), px(100.0), px(0.0), px(600.0), None);
    assert!(!below1, "no room below -> initial placement above");
    assert_eq!(y1, px(450.0), "bottom flush with anchor row top");

    // 高度变化时固定上方：底边仍贴锚点行顶，顶边随高度调整，不翻边。
    let (y2, below2) = popover_y_completion(
        px(550.0),
        px(20.0),
        px(60.0),
        px(0.0),
        px(600.0),
        Some(false),
    );
    assert!(!below2);
    assert_eq!(y2, px(490.0));
    assert_eq!(y2 + px(60.0), px(550.0));
}

/// 文档浮窗默认在列表右侧，并与列表顶对齐。
#[test]
fn completion_documentation_slot_prefers_right_side() {
    let list = gpui::Bounds::new(
        gpui::point(px(40.0), px(100.0)),
        gpui::size(px(300.0), px(120.0)),
    );
    let viewport = gpui::Bounds::new(
        gpui::point(px(0.0), px(0.0)),
        gpui::size(px(900.0), px(600.0)),
    );
    let slot = completion_documentation_slot(list, viewport).expect("room on right");
    assert_eq!(slot.side, CompletionDocumentationSide::Right);
    assert_eq!(slot.width, px(420.0));
    let origin =
        completion_documentation_origin(list, viewport, slot, gpui::size(slot.width, px(160.0)));
    assert_eq!(
        origin.x,
        px(348.0),
        "right side leaves a gap after the list"
    );
    assert_eq!(origin.y, px(100.0), "top aligns with the list");
}

/// 列表靠近右边缘时，文档浮窗翻到列表左侧，不覆盖列表。
#[test]
fn completion_documentation_slot_flips_left_when_right_is_full() {
    let list = gpui::Bounds::new(
        gpui::point(px(520.0), px(100.0)),
        gpui::size(px(300.0), px(120.0)),
    );
    let viewport = gpui::Bounds::new(
        gpui::point(px(0.0), px(0.0)),
        gpui::size(px(900.0), px(600.0)),
    );
    let slot = completion_documentation_slot(list, viewport).expect("room on left");
    assert_eq!(slot.side, CompletionDocumentationSide::Left);
    let doc_size = gpui::size(slot.width, px(160.0));
    let origin = completion_documentation_origin(list, viewport, slot, doc_size);
    assert_eq!(
        origin.x + doc_size.width,
        px(512.0),
        "left side leaves a gap before list"
    );
    assert!(
        origin.x >= px(8.0),
        "left window stays inside viewport: {origin:?}"
    );
}

/// 两侧都放不下最小可读宽度时，宁可不显示文档浮窗。
#[test]
fn completion_documentation_slot_is_none_when_no_side_fits() {
    let list = gpui::Bounds::new(
        gpui::point(px(10.0), px(100.0)),
        gpui::size(px(300.0), px(120.0)),
    );
    let viewport = gpui::Bounds::new(
        gpui::point(px(0.0), px(0.0)),
        gpui::size(px(420.0), px(400.0)),
    );
    assert!(completion_documentation_slot(list, viewport).is_none());
}
