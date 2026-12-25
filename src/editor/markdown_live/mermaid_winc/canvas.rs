//! Winc 风格 GPUI 原生矢量画布元素：直接把 `Vec<Item>` 绘制到 GPUI GPU 渲染管线。
//!
//! 不经过 SVG 字符串序列化与位图栅格化：
//! - 矩形 / 圆角框：`window.paint_quad`
//! - 多边形 / 箭头 / 菱形：`gpui::PathBuilder::fill()` + `window.paint_path`
//! - 折线 / 圆弧 / 圆：`gpui::PathBuilder::stroke(...)` + `window.paint_path`
//! - 文字：`window.text_system().shape_line(...)` + CoreText 原生绘制
//!
//! 无论卡片处于默认宽度、全宽适配还是 25%–400% 缩放态，所有文字与矢量线条均按当前窗口
//! 物理像素实时渲染，彻底消除位图缩放导致的模糊。

use std::sync::Arc;

use gpui::{
    App, Bounds, Corners, Element, ElementId, Font, FontWeight, GlobalElementId, Hsla,
    InspectorElementId, LayoutId, PathBuilder, Pixels, SharedString, Style, TextAlign, TextRun,
    Window, fill, point, px, size,
};

use super::{Item, Stroke};

/// 直接在 GPUI 中绘制 Winc Mermaid 矢量项的自定义元素。
pub(crate) struct MermaidCanvasElement {
    items: Arc<[Item]>,
    natural_w: f32,
    natural_h: f32,
    display_w: f32,
    display_h: f32,
    bg: Hsla,
}

impl MermaidCanvasElement {
    pub(crate) fn new(
        items: Arc<[Item]>,
        natural_w: f32,
        natural_h: f32,
        display_w: f32,
        display_h: f32,
        bg: Hsla,
    ) -> Self {
        Self {
            items,
            natural_w: natural_w.max(1.0),
            natural_h: natural_h.max(1.0),
            display_w: display_w.max(1.0),
            display_h: display_h.max(1.0),
            bg,
        }
    }
}


impl Element for MermaidCanvasElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    crate::impl_source_location_none!();

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = px(self.display_w).into();
        style.size.height = px(self.display_h).into();
        style.flex_shrink = 0.0;
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let bw = bounds.size.width.as_f32().max(1.0);
        let bh = bounds.size.height.as_f32().max(1.0);
        let scale = (bw / self.natural_w).min(bh / self.natural_h);
        let draw_w = self.natural_w * scale;
        let draw_h = self.natural_h * scale;
        let ox = bounds.origin.x + px((bw - draw_w) * 0.5);
        let oy = bounds.origin.y + px((bh - draw_h) * 0.5);

        // 先铺一层与排版时 `page` 一致的画布底色，确保边标签底色遮罩与背景无缝融合。
        window.paint_quad(fill(bounds, self.bg));

        for item in self.items.iter() {
            match item {
                Item::Fill {
                    rect,
                    color,
                    radius,
                } => {
                    let r = Bounds::new(
                        point(ox + px(rect.x * scale), oy + px(rect.y * scale)),
                        size(px(rect.w * scale), px(rect.h * scale)),
                    );
                    let mut quad = fill(r, color.to_hsla());
                    if *radius > 0.01 {
                        quad = quad.corner_radii(px(*radius * scale));
                    }
                    window.paint_quad(quad);
                }
                Item::Corners { rect, color, radii } => {
                    let r = Bounds::new(
                        point(ox + px(rect.x * scale), oy + px(rect.y * scale)),
                        size(px(rect.w * scale), px(rect.h * scale)),
                    );
                    let quad = fill(r, color.to_hsla()).corner_radii(Corners {
                        top_left: px(radii[0] * scale),
                        top_right: px(radii[1] * scale),
                        bottom_right: px(radii[2] * scale),
                        bottom_left: px(radii[3] * scale),
                    });
                    window.paint_quad(quad);
                }
                Item::Polygon { points, color, .. } => {
                    if points.len() < 3 {
                        continue;
                    }
                    let mut builder = PathBuilder::fill();
                    builder.move_to(point(
                        ox + px(points[0].0 * scale),
                        oy + px(points[0].1 * scale),
                    ));
                    for &(x, y) in &points[1..] {
                        builder.line_to(point(ox + px(x * scale), oy + px(y * scale)));
                    }
                    builder.close();
                    if let Ok(path) = builder.build() {
                        window.paint_path(path, color.to_hsla());
                    }
                }
                Item::Path {
                    strokes,
                    width,
                    color,
                    ..
                } => {
                    paint_strokes(
                        strokes,
                        (*width * scale).max(0.75),
                        color.to_hsla(),
                        ox,
                        oy,
                        scale,
                        window,
                    );
                }
                Item::Text {
                    x,
                    baseline,
                    text,
                    font,
                    color,
                    centered,
                } => {
                    if text.is_empty() {
                        continue;
                    }
                    let font_size = (font.size * scale).max(1.0);
                    let gpui_font = Font {
                        weight: if font.bold {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        },
                        ..Default::default()
                    };
                    let run = TextRun {
                        len: text.len(),
                        font: gpui_font,
                        color: color.to_hsla(),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    let shaped = window.text_system().shape_line(
                        SharedString::from(text.clone()),
                        px(font_size),
                        &[run],
                        None,
                    );
                    let draw_x = if *centered {
                        ox + px(*x * scale) - shaped.width() / 2.0
                    } else {
                        ox + px(*x * scale)
                    };
                    let draw_y = oy + px(*baseline * scale) - shaped.ascent;
                    let line_h = (shaped.ascent + shaped.descent).max(px(font_size));
                    let _ = shaped.paint(
                        point(draw_x, draw_y),
                        line_h,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }
            }
        }
    }
}

/// 将一组 `Stroke` 描边直接绘制到 GPUI 矢量路径。
///
/// 相连的折线段会自动串接在同一 subpath 内，保证拐角连续无缺口；圆弧与整圆按弧长细分
/// 成平滑折线。
fn paint_strokes(
    strokes: &[Stroke],
    stroke_w: f32,
    color: Hsla,
    ox: Pixels,
    oy: Pixels,
    scale: f32,
    window: &mut Window,
) {
    if strokes.is_empty() {
        return;
    }
    let pt = |x: f32, y: f32| point(ox + px(x * scale), oy + px(y * scale));
    let mut builder = PathBuilder::stroke(px(stroke_w));
    let mut cursor: Option<(f32, f32)> = None;
    let mut has_any = false;

    for &stroke in strokes {
        match stroke {
            Stroke::Line(ax, ay, bx, by) => {
                if (bx - ax).hypot(by - ay) < 1e-4 {
                    continue;
                }
                let connected = cursor
                    .is_some_and(|(cx, cy)| (cx - ax).abs() < 0.05 && (cy - ay).abs() < 0.05);
                if !connected {
                    builder.move_to(pt(ax, ay));
                }
                builder.line_to(pt(bx, by));
                cursor = Some((bx, by));
                has_any = true;
            }
            Stroke::Circle(cx, cy, r) => {
                if r <= 0.05 {
                    continue;
                }
                let steps = ((r * scale * 0.8).clamp(16.0, 48.0)).round() as usize;
                builder.move_to(pt(cx + r, cy));
                for k in 1..=steps {
                    let a = std::f32::consts::TAU * k as f32 / steps as f32;
                    builder.line_to(pt(cx + r * a.cos(), cy + r * a.sin()));
                }
                builder.close();
                cursor = None;
                has_any = true;
            }
            Stroke::Arc(cx, cy, r, start, end) => {
                if r <= 0.05 || (end - start).abs() < 1e-4 {
                    continue;
                }
                let span = (end - start).abs();
                let steps = ((span * r * scale * 0.4).clamp(6.0, 32.0)).round() as usize;
                let sx = cx + r * start.cos();
                let sy = cy + r * start.sin();
                let connected = cursor
                    .is_some_and(|(px0, py0)| (px0 - sx).abs() < 0.05 && (py0 - sy).abs() < 0.05);
                if !connected {
                    builder.move_to(pt(sx, sy));
                }
                let mut ex = sx;
                let mut ey = sy;
                for k in 1..=steps {
                    let a = start + (end - start) * k as f32 / steps as f32;
                    ex = cx + r * a.cos();
                    ey = cy + r * a.sin();
                    builder.line_to(pt(ex, ey));
                }
                cursor = Some((ex, ey));
                has_any = true;
            }
        }
    }

    if has_any {
        if let Ok(path) = builder.build() {
            window.paint_path(path, color);
        }
    }
}
