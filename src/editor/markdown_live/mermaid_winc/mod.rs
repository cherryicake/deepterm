//! Winc 风格纯 Rust Mermaid 渲染引擎（解析 + 9 类图表布局 + 矢量 SVG 输出）。
//!
//! 移植自 Winc (`winc-preview/src/markdown/mermaid` + `winc-typeset/src/diagram`)：
//! - 支持 flowchart / graph（含 subgraph、Sugiyama 分层 + 正交折线路由 + 窄栏自动折行）、
//!   stateDiagram、sequenceDiagram、pie、classDiagram、erDiagram、mindmap、gitGraph、gantt。
//! - 配色由画布色、正文色、强调色按深浅主题比例平滑混合（`Look::new`），与编辑器主题浑然一体。
//! - 输出零 `<foreignObject>` 的纯净矢量 SVG，无缝接入 DeepTerm 既有缓存/防抖/缩放/全宽管线；
//!   未覆盖的图类型返回 `None`，自动回退到 `merman 0.11`。

#![allow(dead_code)]

use std::fmt::Write as _;
use std::sync::Arc;

use gpui::{Hsla, Rgba};

pub(crate) mod canvas;
pub(crate) mod diagram;
pub(crate) mod parser;

/// RGBA 颜色（0.0..=1.0）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Color {
    pub(crate) r: f32,
    pub(crate) g: f32,
    pub(crate) b: f32,
    pub(crate) a: f32,
}

impl Color {
    pub(crate) const fn hex(rgb: u32) -> Self {
        Self {
            r: ((rgb >> 16) & 0xff) as f32 / 255.0,
            g: ((rgb >> 8) & 0xff) as f32 / 255.0,
            b: (rgb & 0xff) as f32 / 255.0,
            a: 1.0,
        }
    }

    pub(crate) fn from_hsla(c: Hsla) -> Self {
        let rgba: Rgba = c.into();
        Self {
            r: rgba.r.clamp(0.0, 1.0),
            g: rgba.g.clamp(0.0, 1.0),
            b: rgba.b.clamp(0.0, 1.0),
            a: rgba.a.clamp(0.0, 1.0),
        }
    }

    pub(crate) fn to_hsla(self) -> Hsla {
        Rgba {
            r: self.r,
            g: self.g,
            b: self.b,
            a: self.a,
        }
        .into()
    }

    pub(crate) fn alpha(self, a: f32) -> Self {
        Self {
            a: (self.a * a).clamp(0.0, 1.0),
            ..self
        }
    }

    fn hex_rgb(self) -> String {
        let r = (self.r.clamp(0.0, 1.0) * 255.0).round() as u8;
        let g = (self.g.clamp(0.0, 1.0) * 255.0).round() as u8;
        let b = (self.b.clamp(0.0, 1.0) * 255.0).round() as u8;
        format!("#{r:02x}{g:02x}{b:02x}")
    }
}

/// 逻辑像素矩形。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rect {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) w: f32,
    pub(crate) h: f32,
}

impl Rect {
    pub(crate) const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub(crate) fn right(self) -> f32 {
        self.x + self.w
    }

    pub(crate) fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub(crate) fn inset(self, dx: f32, dy: f32) -> Self {
        Self::new(
            self.x + dx,
            self.y + dy,
            (self.w - dx * 2.0).max(0.0),
            (self.h - dy * 2.0).max(0.0),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Font {
    pub(crate) size: f32,
    pub(crate) bold: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Stroke {
    Line(f32, f32, f32, f32),
    Circle(f32, f32, f32),
    Arc(f32, f32, f32, f32, f32),
}

impl Stroke {
    /// 圆角矩形的四条直线边与四个圆角弧。
    pub(crate) fn rounded_rect(r: Rect, radius: f32) -> [Stroke; 8] {
        use std::f32::consts::{FRAC_PI_2, PI};
        let rad = radius.min(r.w / 2.0).min(r.h / 2.0).max(0.0);
        let (x0, y0, x1, y1) = (r.x, r.y, r.right(), r.bottom());
        [
            Stroke::Line(x0 + rad, y0, x1 - rad, y0),
            Stroke::Arc(x1 - rad, y0 + rad, rad, -FRAC_PI_2, 0.0),
            Stroke::Line(x1, y0 + rad, x1, y1 - rad),
            Stroke::Arc(x1 - rad, y1 - rad, rad, 0.0, FRAC_PI_2),
            Stroke::Line(x1 - rad, y1, x0 + rad, y1),
            Stroke::Arc(x0 + rad, y1 - rad, rad, FRAC_PI_2, PI),
            Stroke::Line(x0, y1 - rad, x0, y0 + rad),
            Stroke::Arc(x0 + rad, y0 + rad, rad, PI, PI + FRAC_PI_2),
        ]
    }
}

pub(crate) fn polyline(points: &[(f32, f32)]) -> Vec<Stroke> {
    points
        .windows(2)
        .map(|w| Stroke::Line(w[0].0, w[0].1, w[1].0, w[1].1))
        .collect()
}

#[derive(Debug, Clone)]
pub(crate) enum Item {
    Text {
        x: f32,
        baseline: f32,
        text: String,
        font: Font,
        color: Color,
        centered: bool,
    },
    Fill {
        rect: Rect,
        color: Color,
        radius: f32,
    },
    Corners {
        rect: Rect,
        color: Color,
        radii: [f32; 4],
    },
    Path {
        rect: Rect,
        strokes: Arc<[Stroke]>,
        width: f32,
        color: Color,
    },
    Polygon {
        rect: Rect,
        points: Arc<[(f32, f32)]>,
        color: Color,
    },
}

impl Item {
    pub(crate) fn path(strokes: Vec<Stroke>, width: f32, color: Color) -> Self {
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        let mut grow = |x: f32, y: f32, r: f32| {
            (x0, y0, x1, y1) = (x0.min(x - r), y0.min(y - r), x1.max(x + r), y1.max(y + r));
        };
        for &stroke in &strokes {
            match stroke {
                Stroke::Line(ax, ay, bx, by) => {
                    grow(ax, ay, 0.0);
                    grow(bx, by, 0.0);
                }
                Stroke::Circle(cx, cy, r) | Stroke::Arc(cx, cy, r, ..) => grow(cx, cy, r),
            }
        }
        let rect = if x0 > x1 {
            Rect::new(0.0, 0.0, 0.0, 0.0)
        } else {
            let half = width / 2.0;
            Rect::new(x0 - half, y0 - half, x1 - x0 + width, y1 - y0 + width)
        };
        Item::Path {
            rect,
            strokes: strokes.into(),
            width,
            color,
        }
    }

    pub(crate) fn polygon(points: Vec<(f32, f32)>, color: Color) -> Self {
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &(x, y) in &points {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
        let rect = if x0 > x1 {
            Rect::new(0.0, 0.0, 0.0, 0.0)
        } else {
            Rect::new(x0, y0, x1 - x0, y1 - y0)
        };
        Item::Polygon {
            rect,
            points: points.into(),
            color,
        }
    }

    pub(crate) fn span_x(&self) -> (f32, f32) {
        match self {
            Item::Text {
                x,
                text,
                font,
                centered,
                ..
            } => {
                let w = measure_line_width(text, font.size, font.bold);
                if *centered {
                    (*x - w / 2.0, *x + w / 2.0)
                } else {
                    (*x, *x + w)
                }
            }
            Item::Fill { rect, .. }
            | Item::Corners { rect, .. }
            | Item::Path { rect, .. }
            | Item::Polygon { rect, .. } => (rect.x, rect.right()),
        }
    }

    pub(crate) fn span_y(&self) -> (f32, f32) {
        match self {
            Item::Text { baseline, font, .. } => (baseline - font.size, baseline + font.size * 0.3),
            Item::Fill { rect, .. }
            | Item::Corners { rect, .. }
            | Item::Path { rect, .. }
            | Item::Polygon { rect, .. } => (rect.y, rect.bottom()),
        }
    }

    pub(crate) fn moved(&self, dx: f32, dy: f32, _char_offset: usize) -> Self {
        match self {
            Item::Text {
                x,
                baseline,
                text,
                font,
                color,
                centered,
            } => Item::Text {
                x: x + dx,
                baseline: baseline + dy,
                text: text.clone(),
                font: *font,
                color: *color,
                centered: *centered,
            },
            Item::Fill {
                rect,
                color,
                radius,
            } => Item::Fill {
                rect: Rect::new(rect.x + dx, rect.y + dy, rect.w, rect.h),
                color: *color,
                radius: *radius,
            },
            Item::Corners { rect, color, radii } => Item::Corners {
                rect: Rect::new(rect.x + dx, rect.y + dy, rect.w, rect.h),
                color: *color,
                radii: *radii,
            },
            Item::Path {
                rect,
                strokes,
                width,
                color,
            } => {
                let shifted: Vec<Stroke> = strokes
                    .iter()
                    .map(|&s| match s {
                        Stroke::Line(ax, ay, bx, by) => {
                            Stroke::Line(ax + dx, ay + dy, bx + dx, by + dy)
                        }
                        Stroke::Circle(cx, cy, r) => Stroke::Circle(cx + dx, cy + dy, r),
                        Stroke::Arc(cx, cy, r, a, b) => Stroke::Arc(cx + dx, cy + dy, r, a, b),
                    })
                    .collect();
                Item::Path {
                    rect: Rect::new(rect.x + dx, rect.y + dy, rect.w, rect.h),
                    strokes: shifted.into(),
                    width: *width,
                    color: *color,
                }
            }
            Item::Polygon {
                rect,
                points,
                color,
            } => {
                let shifted: Vec<(f32, f32)> =
                    points.iter().map(|&(x, y)| (x + dx, y + dy)).collect();
                Item::Polygon {
                    rect: Rect::new(rect.x + dx, rect.y + dy, rect.w, rect.h),
                    points: shifted.into(),
                    color: *color,
                }
            }
        }
    }
}

/// 独立排版好的文字片段。
pub(crate) struct Piece {
    pub(crate) items: Vec<Item>,
    pub(crate) height: f32,
}

/// 轻量布局上下文（替代 Winc `Cx`，仅提供图表排版所需的文字测量、折行和粘贴）。
pub(crate) struct Cx {
    pub(crate) base: f32,
}

impl Cx {
    pub(crate) fn new(base: f32) -> Self {
        Self { base }
    }

    pub(crate) fn paste(
        &mut self,
        piece: &Piece,
        dx: f32,
        dy: f32,
        char_offset: usize,
        out: &mut Vec<Item>,
    ) {
        out.extend(piece.items.iter().map(|i| i.moved(dx, dy, char_offset)));
    }

    pub(crate) fn paste_centered(
        &mut self,
        piece: &Piece,
        cx: f32,
        dy: f32,
        out: &mut Vec<Item>,
    ) {
        for item in &piece.items {
            match item {
                Item::Text {
                    baseline,
                    text,
                    font,
                    color,
                    ..
                } => out.push(Item::Text {
                    x: cx,
                    baseline: baseline + dy,
                    text: text.clone(),
                    font: *font,
                    color: *color,
                    centered: true,
                }),
                other => out.push(other.moved(cx, dy, 0)),
            }
        }
    }

    pub(crate) fn layout_text_block(
        &self,
        text: &str,
        size: f32,
        color: Color,
        max_w: f32,
        bold: bool,
    ) -> (Piece, f32, f32) {
        if text.is_empty() {
            return (
                Piece {
                    items: Vec::new(),
                    height: 0.0,
                },
                0.0,
                0.0,
            );
        }
        let max_w = max_w.max(size * 1.5);
        let line_h = size * 1.35;
        let mut lines: Vec<(String, f32)> = Vec::new();

        for raw_line in text.split('\n') {
            let wrapped = wrap_line(raw_line, size, bold, max_w);
            if wrapped.is_empty() {
                lines.push((String::new(), 0.0));
            } else {
                lines.extend(wrapped);
            }
        }

        let block_w = lines
            .iter()
            .map(|(_, w)| *w)
            .fold(0.0f32, f32::max)
            .ceil();
        let block_h = lines.len() as f32 * line_h;
        let font = Font { size, bold };
        let mut items = Vec::with_capacity(lines.len());
        for (i, (line_str, lw)) in lines.into_iter().enumerate() {
            if line_str.is_empty() {
                continue;
            }
            let x = ((block_w - lw) / 2.0).max(0.0);
            let baseline = i as f32 * line_h + size * 1.02;
            items.push(Item::Text {
                x,
                baseline,
                text: line_str,
                font,
                color,
                centered: false,
            });
        }
        (
            Piece {
                items,
                height: block_h,
            },
            block_w,
            block_h,
        )
    }
}

fn char_width(c: char, size: f32, bold: bool) -> f32 {
    let base = if c.is_ascii() {
        match c {
            ' ' => 0.28,
            'i' | 'l' | 'I' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' | '`' => 0.28,
            'f' | 'j' | 'r' | 't' | '(' | ')' | '[' | ']' | '{' | '}' | '-' | '/' | '\\' => 0.36,
            'W' | 'M' | '@' | '%' | 'm' | 'w' => 0.80,
            'A'..='Z' => 0.64,
            _ => 0.53,
        }
    } else if is_wide_char(c) {
        1.02
    } else {
        0.60
    };
    let mult = if bold { 1.05 } else { 1.0 };
    size * base * mult
}

fn is_wide_char(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x2FFFD
    )
}

fn measure_line_width(s: &str, size: f32, bold: bool) -> f32 {
    s.chars().map(|c| char_width(c, size, bold)).sum()
}

fn wrap_line(line: &str, size: f32, bold: bool, max_w: f32) -> Vec<(String, f32)> {
    let full_w = measure_line_width(line, size, bold);
    if full_w <= max_w || line.is_empty() {
        return vec![(line.to_string(), full_w)];
    }

    let mut out: Vec<(String, f32)> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0.0f32;

    // Split into wrappable tokens: whitespace runs, CJK single chars, or Latin word chunks.
    let mut tokens: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut mode = 0u8; // 0=none, 1=space, 2=word
    for (idx, ch) in line.char_indices() {
        if ch.is_whitespace() {
            if mode == 2 {
                tokens.push(&line[start..idx]);
                start = idx;
            }
            mode = 1;
        } else if is_wide_char(ch) {
            if mode != 0 {
                tokens.push(&line[start..idx]);
            }
            let end = idx + ch.len_utf8();
            tokens.push(&line[idx..end]);
            start = end;
            mode = 0;
        } else {
            if mode == 1 {
                tokens.push(&line[start..idx]);
                start = idx;
            } else if mode == 0 {
                start = idx;
            }
            mode = 2;
        }
    }
    if mode != 0 && start < line.len() {
        tokens.push(&line[start..]);
    }

    for tok in tokens {
        let tw = measure_line_width(tok, size, bold);
        if cur.is_empty() {
            if tok.chars().all(char::is_whitespace) {
                continue;
            }
            if tw <= max_w {
                cur.push_str(tok);
                cur_w = tw;
            } else {
                // Hard-break an overly long word.
                for ch in tok.chars() {
                    let cw = char_width(ch, size, bold);
                    if !cur.is_empty() && cur_w + cw > max_w {
                        out.push((std::mem::take(&mut cur), cur_w));
                        cur_w = 0.0;
                    }
                    cur.push(ch);
                    cur_w += cw;
                }
            }
        } else if cur_w + tw <= max_w {
            cur.push_str(tok);
            cur_w += tw;
        } else {
            let trimmed = cur.trim_end().to_string();
            let trimmed_w = measure_line_width(&trimmed, size, bold);
            out.push((trimmed, trimmed_w));
            cur.clear();
            cur_w = 0.0;
            if tok.chars().all(char::is_whitespace) {
                continue;
            }
            if tw <= max_w {
                cur.push_str(tok);
                cur_w = tw;
            } else {
                for ch in tok.chars() {
                    let cw = char_width(ch, size, bold);
                    if !cur.is_empty() && cur_w + cw > max_w {
                        out.push((std::mem::take(&mut cur), cur_w));
                        cur_w = 0.0;
                    }
                    cur.push(ch);
                    cur_w += cw;
                }
            }
        }
    }
    if !cur.is_empty() {
        let trimmed = cur.trim_end().to_string();
        let trimmed_w = measure_line_width(&trimmed, size, bold);
        out.push((trimmed, trimmed_w));
    }
    out
}

/// 主入口：使用 Winc 引擎把 Mermaid 源码排版为原生矢量绘制项 `(items, width, height)`。
/// 由 `canvas::MermaidCanvasElement` 直接在 GPUI paint 阶段绘制，不经过 SVG 栅格化。
/// 若源码不是 Mermaid 或属于 Winc 尚未支持的图类型，返回 `None`（由调用方回退 `merman`）。
pub(crate) fn render_items(
    source: &str,
    text: Hsla,
    page: Hsla,
    accent: Hsla,
    is_dark: bool,
    max_width: f32,
) -> Option<(Vec<Item>, f32, f32)> {
    let text_c = Color::from_hsla(text);
    let page_c = Color::from_hsla(page);
    let accent_c = Color::from_hsla(accent);
    let look = diagram::Look::new(text_c, page_c, accent_c, is_dark);
    let mut cx = Cx::new(16.0);
    cx.render_diagram(source, look, max_width)
}

/// 调试 / 导出用入口：输出纯净矢量 SVG（无 `<foreignObject>`）。
pub(crate) fn render_svg(
    source: &str,
    text: Hsla,
    page: Hsla,
    accent: Hsla,
    is_dark: bool,
    max_width: f32,
    font_stack: &str,
) -> Option<String> {
    let page_c = Color::from_hsla(page);
    let (items, w, h) = render_items(source, text, page, accent, is_dark, max_width)?;
    Some(items_to_svg(&items, w, h, page_c, font_stack))
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn fill_attrs(c: Color) -> String {
    if c.a < 0.999 {
        format!("fill=\"{}\" fill-opacity=\"{:.3}\"", c.hex_rgb(), c.a)
    } else {
        format!("fill=\"{}\"", c.hex_rgb())
    }
}

fn stroke_attrs(c: Color, width: f32) -> String {
    if c.a < 0.999 {
        format!(
            "stroke=\"{}\" stroke-opacity=\"{:.3}\" stroke-width=\"{width:.2}\" stroke-linecap=\"round\" stroke-linejoin=\"round\"",
            c.hex_rgb(),
            c.a
        )
    } else {
        format!(
            "stroke=\"{}\" stroke-width=\"{width:.2}\" stroke-linecap=\"round\" stroke-linejoin=\"round\"",
            c.hex_rgb()
        )
    }
}

fn corners_path(r: Rect, radii: [f32; 4]) -> String {
    let [tl, tr, br, bl] = radii;
    let max_r = (r.w / 2.0).min(r.h / 2.0).max(0.0);
    let (tl, tr, br, bl) = (
        tl.min(max_r),
        tr.min(max_r),
        br.min(max_r),
        bl.min(max_r),
    );
    let (x0, y0, x1, y1) = (r.x, r.y, r.right(), r.bottom());
    format!(
        "M {:.2} {:.2} L {:.2} {:.2} A {:.2} {:.2} 0 0 1 {:.2} {:.2} L {:.2} {:.2} A {:.2} {:.2} 0 0 1 {:.2} {:.2} L {:.2} {:.2} A {:.2} {:.2} 0 0 1 {:.2} {:.2} L {:.2} {:.2} A {:.2} {:.2} 0 0 1 {:.2} {:.2} Z",
        x0 + tl,
        y0,
        x1 - tr,
        y0,
        tr,
        tr,
        x1,
        y0 + tr,
        x1,
        y1 - br,
        br,
        br,
        x1 - br,
        y1,
        x0 + bl,
        y1,
        bl,
        bl,
        x0,
        y1 - bl,
        x0,
        y0 + tl,
        tl,
        tl,
        x0 + tl,
        y0
    )
}

fn items_to_svg(items: &[Item], width: f32, height: f32, bg: Color, font_stack: &str) -> String {
    let mut svg = String::with_capacity(items.len() * 96 + 256);
    let bg_hex = bg.hex_rgb();
    let escaped_font = escape_xml(font_stack);
    let _ = writeln!(
        svg,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width:.1}\" height=\"{height:.1}\" viewBox=\"0 0 {width:.1} {height:.1}\" style=\"background-color:{bg_hex};\">"
    );
    let _ = writeln!(
        svg,
        "<rect x=\"0\" y=\"0\" width=\"{width:.1}\" height=\"{height:.1}\" fill=\"{bg_hex}\"/>"
    );

    for item in items {
        match item {
            Item::Fill {
                rect,
                color,
                radius,
            } => {
                let fa = fill_attrs(*color);
                if *radius > 0.01 {
                    let _ = writeln!(
                        svg,
                        "<rect x=\"{:.2}\" y=\"{:.2}\" width=\"{:.2}\" height=\"{:.2}\" rx=\"{:.2}\" ry=\"{:.2}\" {fa}/>",
                        rect.x, rect.y, rect.w, rect.h, radius, radius
                    );
                } else {
                    let _ = writeln!(
                        svg,
                        "<rect x=\"{:.2}\" y=\"{:.2}\" width=\"{:.2}\" height=\"{:.2}\" {fa}/>",
                        rect.x, rect.y, rect.w, rect.h
                    );
                }
            }
            Item::Corners { rect, color, radii } => {
                let d = corners_path(*rect, *radii);
                let fa = fill_attrs(*color);
                let _ = writeln!(svg, "<path d=\"{d}\" {fa}/>");
            }
            Item::Polygon { points, color, .. } => {
                if points.len() < 3 {
                    continue;
                }
                let mut pts = String::with_capacity(points.len() * 14);
                for (i, &(x, y)) in points.iter().enumerate() {
                    if i > 0 {
                        pts.push(' ');
                    }
                    let _ = write!(pts, "{x:.2},{y:.2}");
                }
                let fa = fill_attrs(*color);
                let _ = writeln!(svg, "<polygon points=\"{pts}\" {fa}/>");
            }
            Item::Path {
                strokes,
                width,
                color,
                ..
            } => {
                let sa = stroke_attrs(*color, *width);
                let mut path_d = String::new();
                for &s in strokes.iter() {
                    match s {
                        Stroke::Line(ax, ay, bx, by) => {
                            let _ = write!(path_d, "M{ax:.2} {ay:.2}L{bx:.2} {by:.2}");
                        }
                        Stroke::Circle(cx, cy, r) => {
                            let _ = writeln!(
                                svg,
                                "<circle cx=\"{cx:.2}\" cy=\"{cy:.2}\" r=\"{r:.2}\" fill=\"none\" {sa}/>"
                            );
                        }
                        Stroke::Arc(cx, cy, r, start, end) => {
                            let sx = cx + r * start.cos();
                            let sy = cy + r * start.sin();
                            let ex = cx + r * end.cos();
                            let ey = cy + r * end.sin();
                            let large = if (end - start).abs() > std::f32::consts::PI {
                                1
                            } else {
                                0
                            };
                            let sweep = if end >= start { 1 } else { 0 };
                            let _ = writeln!(
                                svg,
                                "<path d=\"M{sx:.2} {sy:.2}A{r:.2} {r:.2} 0 {large} {sweep} {ex:.2} {ey:.2}\" fill=\"none\" {sa}/>"
                            );
                        }
                    }
                }
                if !path_d.is_empty() {
                    let _ = writeln!(svg, "<path d=\"{path_d}\" fill=\"none\" {sa}/>");
                }
            }
            Item::Text {
                x,
                baseline,
                text,
                font,
                color,
                centered,
            } => {
                let weight = if font.bold { " font-weight=\"600\"" } else { "" };
                let anchor = if *centered { " text-anchor=\"middle\"" } else { "" };
                let fa = fill_attrs(*color);
                let _ = writeln!(
                    svg,
                    "<text x=\"{x:.2}\" y=\"{baseline:.2}\"{anchor} font-family=\"{escaped_font}\" font-size=\"{:.2}\"{weight} {fa}>{}</text>",
                    font.size,
                    escape_xml(text)
                );
            }
        }
    }

    svg.push_str("</svg>\n");
    svg
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::rgb;

    const TEST_FONT: &str = "system-ui, \"PingFang SC\", sans-serif";

    fn dark_palette() -> (Hsla, Hsla, Hsla, bool) {
        (
            rgb(0xcdd6f4).into(),
            rgb(0x1e1e2e).into(),
            rgb(0x89b4fa).into(),
            true,
        )
    }

    fn light_palette() -> (Hsla, Hsla, Hsla, bool) {
        (
            rgb(0x1f2328).into(),
            rgb(0xffffff).into(),
            rgb(0x0969da).into(),
            false,
        )
    }

    #[test]
    fn renders_all_nine_winc_diagram_types_as_valid_usvg() {
        let cases = [
            (
                "flowchart",
                "flowchart TD\n    A[开始阶段] --> B{条件判断}\n    B -->|是| C[(数据库)]\n    B -->|否| D([结束])",
            ),
            (
                "state",
                "stateDiagram-v2\n    [*] --> Idle\n    Idle --> Running : start\n    Running --> [*]",
            ),
            (
                "sequence",
                "sequenceDiagram\n    participant C as 客户端\n    participant S as 服务端\n    C->>S: 请求数据\n    Note over S: 鉴权与查询\n    S-->>C: 返回 JSON",
            ),
            (
                "pie",
                "pie title 模块占比\n    \"编辑器\" : 45\n    \"终端\" : 35\n    \"SSH\" : 20",
            ),
            (
                "class",
                "classDiagram\n    class Animal {\n        +String name\n        +eat()\n    }\n    class Dog {\n        +bark()\n    }\n    Animal <|-- Dog",
            ),
            (
                "er",
                "erDiagram\n    CUSTOMER ||--o{ ORDER : places\n    ORDER ||--|{ LINE_ITEM : contains",
            ),
            (
                "mindmap",
                "mindmap\n  root((DeepTerm))\n    Markdown\n      实时预览\n      Mermaid\n    Terminal\n      GPU渲染",
            ),
            (
                "git",
                "gitGraph\n    commit id: \"init\"\n    branch feat\n    checkout feat\n    commit id: \"winc-mermaid\"\n    checkout main\n    merge feat",
            ),
            (
                "gantt",
                "gantt\n    title 迭代计划\n    dateFormat YYYY-MM-DD\n    section 渲染\n    移植引擎 :done, a1, 2026-04-01, 2d\n    回归验证 :active, a2, after a1, 1d",
            ),
        ];

        for (name, diagram) in cases {
            for (theme_name, (text, page, accent, is_dark)) in
                [("dark", dark_palette()), ("light", light_palette())]
            {
                let svg = render_svg(diagram, text, page, accent, is_dark, 740.0, TEST_FONT)
                    .unwrap_or_else(|| panic!("{name} ({theme_name}) 应由 Winc 引擎渲染"));
                assert!(
                    !svg.contains("<foreignObject"),
                    "{name} ({theme_name}) 不得包含 foreignObject"
                );
                assert!(svg.contains("<text"), "{name} ({theme_name}) 必须包含 <text>");
                let tree = usvg::Tree::from_data(svg.as_bytes(), &usvg::Options::default())
                    .unwrap_or_else(|e| panic!("{name} ({theme_name}) usvg 解析失败：{e}"));
                let sz = tree.size();
                assert!(
                    sz.width() > 20.0 && sz.height() > 20.0,
                    "{name} ({theme_name}) 尺寸异常：{}x{}",
                    sz.width(),
                    sz.height()
                );
            }
        }
    }

    #[test]
    fn unsupported_diagrams_return_none_for_merman_fallback() {
        let (text, page, accent, is_dark) = dark_palette();
        for src in [
            "xychart-beta\n    title \"发布量\"\n    x-axis [1, 2, 3]\n    bar [10, 20, 30]",
            "just plain markdown text",
            "",
        ] {
            assert!(
                render_svg(src, text, page, accent, is_dark, 740.0, TEST_FONT).is_none(),
                "{src:?} 应返回 None 以便回退 merman"
            );
        }
    }

    #[test]
    fn workflow_with_cycles_routes_cleanly() {
        let diag = r#"flowchart TD
    A["改 my_policy"] --> B{"模型可用?"}
    B -->|否| C["换端点 / 等配额"]
    C --> B
    B -->|是| D["离线自检"]
    D --> E{"通过?"}
    E -->|否| A
    E -->|是| F["构建 → 部署 → 评测"]
    F --> G["保留或回环"]"#;
        let (text, page, accent, is_dark) = dark_palette();
        let svg = render_svg(diag, text, page, accent, is_dark, 740.0, TEST_FONT)
            .expect("workflow diagram should render");
        assert!(svg.contains("text-anchor=\"middle\""));
        assert!(!svg.contains("<foreignObject"));
        let _ = usvg::Tree::from_data(svg.as_bytes(), &usvg::Options::default())
            .expect("valid usvg");
        if std::env::var_os("DUMP_MERMAID_SVG").is_some() {
            let _ = std::fs::write("/tmp/deepterm_mermaid_preview.svg", &svg);
        }
    }

    #[test]
    fn dense_styled_arch_flowchart_renders_natively_with_styles() {
        let diag = r#"flowchart TB
    subgraph host["宿主机（唯一发布端口的容器是 ingress）"]
        subgraph ingress_box["ingress · Nginx"]
            ING_API["listen :8000<br/>平台 API"]
            ING_GW["listen :8050<br/>LLM 网关"]
        end

        API["platform-api<br/>:8000<br/>矿工 / 验证者签名 API"]
        COORD["run-coordinator<br/>:8000<br/>出题 / 派单 / 收卷 / 发布"]
        RES["results<br/>:8000<br/>榜单 / 激励"]
        META["metagraph<br/>:8000<br/>唯一链连接 · 不连 PG"]
        GW1["gateway-1<br/>:8050"]
        GW2["gateway-2<br/>:8050"]
        RESTARTER["auto-run-restarter<br/>无端口 · 重试 worker"]
        PG[("PostgreSQL<br/>共享 schema")]
    end

    subgraph ext["外部依赖（不在本仓库部署）"]
        FLEET["sandbox fleet<br/>:8001"]
        S3[("S3 对象存储")]
        DH["Docker Hub"]
        HF["Hugging Face"]
        OPENROUTER["OpenRouter<br/>LLM provider"]
        SSM["AWS SSM<br/>密钥"]
        CHAIN[("Bittensor 链<br/>netuid 114")]
    end

    CALLER["矿工 / 验证者 / 运维 / 前端<br/>签名 HTTP"]
    AGENT["sandbox 内的 agent / proxy<br/>LLM 流式请求"]

    CALLER -->|":8000"| ING_API
    AGENT -->|":8050"| ING_GW

    ING_API -->|"/api/private/sandbox/*"| COORD
    ING_API -->|"/api/private/frontend/*<br/>/api/private/incentives/*"| RES
    ING_API -->|"其余路径"| API
    ING_GW --> GW1
    ING_GW --> GW2

    API --> PG
    COORD --> PG
    RES --> PG
    GW1 --> PG
    GW2 --> PG
    RESTARTER --> PG

    API -.->|"缓存快照"| META
    RES -.->|"缓存快照"| META

    COORD ==>|"POST /run_compact_bench_task"| FLEET
    FLEET -.->|"POST 回调 report"| COORD
    FLEET -->|"上传 artifact"| S3
    COORD -->|"presign + 写 patch"| S3
    API -->|"脚本落盘"| S3
    COORD -->|"镜像同步 / 可见性翻转"| DH
    COORD -->|"任务行同步"| HF
    GW1 --> OPENROUTER
    GW2 --> OPENROUTER
    GW1 -->|"读 miner key"| SSM
    GW2 -->|"读 miner key"| SSM
    META <-->|"同步 / 设权重"| CHAIN

    classDef public stroke-width:4px
    classDef state stroke-width:2px
    classDef external stroke-width:2px,stroke-dasharray:5 5
    classDef worker stroke-width:3px

    class ING_API,ING_GW public
    class PG,S3,CHAIN state
    class FLEET,DH,HF,OPENROUTER,SSM external
    class RESTARTER worker"#;
        let (text, page, accent, is_dark) = dark_palette();
        let (items, w, h) = render_items(diag, text, page, accent, is_dark, 960.0)
            .expect("多子图 + classDef 的大型架构图应由 Winc 原生矢量引擎排版");
        assert!(w > 200.0 && h > 200.0, "尺寸异常：{w}x{h}");
        let has_thick_4 = items
            .iter()
            .any(|it| matches!(it, Item::Path { width, .. } if (*width - 4.0).abs() < 0.01));
        assert!(has_thick_4, "public classDef (stroke-width:4px) 必须生效");
        let has_worker_3 = items
            .iter()
            .any(|it| matches!(it, Item::Path { width, .. } if (*width - 3.0).abs() < 0.01));
        assert!(has_worker_3, "worker classDef (stroke-width:3px) 必须生效");
        let has_dashed_border = items.iter().any(|it| {
            matches!(
                it,
                Item::Path { strokes, width, .. } if (*width - 2.0).abs() < 0.01 && strokes.len() > 12
            )
        });
        assert!(has_dashed_border, "external classDef (stroke-dasharray:5 5) 必须生效");
    }
}
