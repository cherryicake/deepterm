//! TeX-like box layout and GPUI painting for display / inline math.
//!
//! The parser in [`super::math`] annotates symbols with TeX atom classes. This
//! module lays a parsed tree out into a baseline-relative box (width + height
//! above/below the baseline + positioned paint items) following simplified
//! TeX rules: relation / binary spacing, display-style big operators with
//! centered limits, fractions around the math axis, radicals, scripts,
//! accents and aligned grids. Text is shaped with the system math font
//! (`STIX Two Math`) so variables use real math italics and operators scale
//! like a typeset formula.

use gpui::{
    App, Bounds, Element, ElementId, Font, GlobalElementId, Hsla, InspectorElementId, LayoutId,
    Pixels, ShapedLine, SharedString, Style, TextRun, Window, fill, point, px, size,
};

use crate::editor::markdown_live::math::{Accent, Class, Font as MathFont, MathNode, parse};

/// Font used for math symbols/variables when available (bundled by macOS).
const MATH_FAMILY: &str = "STIX Two Math";
const MONO_FAMILY: &str = "Menlo";

const SCALE: f32 = 1.1;
/// Maximum glyph scale factor for tall delimiters before switching to vector strokes.
const GLYPH_STRETCH: f32 = 2.2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Display,
    Text,
    Script,
    Tiny,
}

impl Level {
    fn scale(self) -> f32 {
        match self {
            Level::Display | Level::Text => 1.0,
            Level::Script => 0.7,
            Level::Tiny => 0.5,
        }
    }

    fn script(self) -> Level {
        match self {
            Level::Display | Level::Text => Level::Script,
            _ => Level::Tiny,
        }
    }

    fn frac(self) -> Level {
        match self {
            Level::Display => Level::Text,
            Level::Text => Level::Script,
            _ => Level::Tiny,
        }
    }
}

#[derive(Clone, Copy)]
struct Env {
    level: Level,
    color: Hsla,
    error: Hsla,
}

/// One positioned paint operation. Coordinates are relative to the formula's
/// left edge and baseline (`y` positive goes down).
#[derive(Clone)]
pub(crate) enum MathPaint {
    Text {
        x: f32,
        y: f32,
        line: Box<ShapedLine>,
        size: f32,
    },
    Fill {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: Hsla,
    },
    Line {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        thickness: f32,
        color: Hsla,
    },
}

impl MathPaint {
    fn shifted(&self, dx: f32, dy: f32) -> Self {
        match self {
            MathPaint::Text { x, y, line, size } => MathPaint::Text {
                x: x + dx,
                y: y + dy,
                line: line.clone(),
                size: *size,
            },
            MathPaint::Fill { x, y, w, h, color } => MathPaint::Fill {
                x: x + dx,
                y: y + dy,
                w: *w,
                h: *h,
                color: *color,
            },
            MathPaint::Line {
                x0,
                y0,
                x1,
                y1,
                thickness,
                color,
            } => MathPaint::Line {
                x0: x0 + dx,
                y0: y0 + dy,
                x1: x1 + dx,
                y1: y1 + dy,
                thickness: *thickness,
                color: *color,
            },
        }
    }
}

/// Laid-out formula box. `asc` above baseline, `desc` below; both positive.
#[derive(Default, Clone)]
pub(crate) struct MathBox {
    pub w: f32,
    pub asc: f32,
    pub desc: f32,
    pub items: Vec<MathPaint>,
}

impl MathBox {
    fn put(&mut self, other: MathBox, x: f32, y: f32) {
        self.asc = self.asc.max(other.asc - y);
        self.desc = self.desc.max(other.desc + y);
        self.w = self.w.max(x + other.w);
        for item in other.items {
            self.items.push(item.shifted(x, y));
        }
    }

    /// Logical size `(width, height)`.
    pub(crate) fn size(&self) -> (f32, f32) {
        (self.w.max(1.0), (self.asc + self.desc).max(1.0))
    }
}

#[derive(Clone)]
struct Laid {
    b: MathBox,
    class: Class,
}

impl Laid {
    fn new(b: MathBox, class: Class) -> Self {
        Self { b, class }
    }
}

/// Layout `node` at `base_size` logical pixels. `display` is true for block
/// formulas (big operators get display sizes and stacked limits).
pub(crate) fn layout_node(
    node: &MathNode,
    base_size: f32,
    display: bool,
    color: Hsla,
    error: Hsla,
    window: &Window,
) -> MathBox {
    let mut t = Typesetter {
        window,
        size: base_size * SCALE,
    };
    let level = if display { Level::Display } else { Level::Text };
    t.node(
        node,
        Env {
            level,
            color,
            error,
        },
    )
    .b
}

/// Parse + layout a TeX string.
pub(crate) fn layout_math(
    tex: &str,
    base_size: f32,
    display: bool,
    color: Hsla,
    error: Hsla,
    window: &Window,
) -> MathBox {
    layout_node(&parse(tex), base_size, display, color, error, window)
}

/// Custom element that paints a [`MathBox`] at the origin of its bounds.
pub(crate) struct MathElement {
    box_: MathBox,
}

impl MathElement {
    pub(crate) fn new(box_: MathBox) -> Self {
        Self { box_ }
    }
}

impl Element for MathElement {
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
        let (w, h) = self.box_.size();
        let mut style = Style::default();
        style.size.width = px(w).into();
        style.size.height = px(h).into();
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
        let base_x = bounds.origin.x;
        let base_y = bounds.origin.y + px(self.box_.asc);
        for item in &self.box_.items {
            match item {
                MathPaint::Text { x, y, line, size } => {
                    let ascent = line.ascent;
                    let descent = line.descent;
                    let line_h = if ascent + descent > px(0.) {
                        ascent + descent
                    } else {
                        px(*size)
                    };
                    let origin = point(base_x + px(*x), base_y + px(*y) - ascent);
                    let _ = line.paint(origin, line_h, gpui::TextAlign::Left, None, window, cx);
                }
                MathPaint::Fill { x, y, w, h, color } => {
                    let rect = Bounds::new(
                        point(base_x + px(*x), base_y + px(*y)),
                        size(px(*w), px(*h)),
                    );
                    window.paint_quad(fill(rect, *color));
                }
                MathPaint::Line {
                    x0,
                    y0,
                    x1,
                    y1,
                    thickness,
                    color,
                } => {
                    let p0 = (base_x.as_f32() + x0, base_y.as_f32() + y0);
                    let p1 = (base_x.as_f32() + x1, base_y.as_f32() + y1);
                    paint_stroke(p0, p1, *thickness, *color, window);
                }
            }
        }
    }
}

fn paint_stroke(
    (x0, y0): (f32, f32),
    (x1, y1): (f32, f32),
    thickness: f32,
    color: Hsla,
    window: &mut Window,
) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = (dx * dx + dy * dy).sqrt();
    if len <= 0.001 {
        return;
    }
    let nx = -dy / len * thickness * 0.5;
    let ny = dx / len * thickness * 0.5;
    let mut builder = gpui::PathBuilder::fill();
    builder.move_to(point(px(x0 + nx), px(y0 + ny)));
    builder.line_to(point(px(x1 + nx), px(y1 + ny)));
    builder.line_to(point(px(x1 - nx), px(y1 - ny)));
    builder.line_to(point(px(x0 - nx), px(y0 - ny)));
    builder.close();
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

struct Typesetter<'a> {
    window: &'a Window,
    /// Base font size at Display / Text level.
    size: f32,
}

impl Typesetter<'_> {
    fn size(&self, level: Level) -> f32 {
        self.size * level.scale()
    }

    fn axis(&self, level: Level) -> f32 {
        self.size(level) * 0.25
    }

    fn rule(&self, level: Level) -> f32 {
        (self.size(level) * 0.045).max(0.8)
    }

    fn node(&mut self, node: &MathNode, env: Env) -> Laid {
        match node {
            MathNode::Row(nodes) => Laid::new(self.hlist(nodes, env, false), Class::Ord),
            MathNode::Sym(text, class, font) => Laid::new(self.glyphs(text, *font, env), *class),
            MathNode::Frac {
                num,
                den,
                bar,
                force,
            } => self.frac(num, den, *bar, *force, env),
            MathNode::Sqrt { index, body } => self.sqrt(index.as_deref(), body, env),
            MathNode::Scripts { base, sup, sub } => {
                self.scripts(base, sup.as_deref(), sub.as_deref(), env)
            }
            MathNode::Op { text, big, limits } => self.op(text, *big, *limits, env),
            MathNode::Fence { left, body, right } => {
                let body = self.node(body, env).b;
                let target = self.fence_height(&body, env.level);
                let left = self.delimiter(left, target, env);
                let right = self.delimiter(right, target, env);
                let mut out = MathBox::default();
                let lw = left.w;
                let bw = body.w;
                out.put(left, 0.0, 0.0);
                out.put(body, lw, 0.0);
                out.put(right, lw + bw, 0.0);
                Laid::new(out, Class::Ord)
            }
            MathNode::Accent { accent, base } => self.accent(*accent, base, env),
            MathNode::Matrix {
                rows,
                align,
                left,
                right,
                gap,
                display,
            } => Laid::new(
                self.grid(rows, align, left, right, *gap, *display, env),
                Class::Ord,
            ),
            MathNode::Space(mu) => Laid::new(
                MathBox {
                    w: self.size(env.level) * f32::from(*mu) / 18.0,
                    ..MathBox::default()
                },
                Class::Ord,
            ),
            MathNode::Error(text) => {
                let env = Env {
                    color: env.error,
                    ..env
                };
                Laid::new(self.glyphs(text, MathFont::Text, env), Class::Ord)
            }
        }
    }

    /// Shape a symbol run; maps to Unicode math alphanumerics so italic /
    /// bold / monospace math letters render like TeX without synthetic italics.
    fn glyphs(&self, text: &str, font: MathFont, env: Env) -> MathBox {
        let size = self.size(env.level);
        let shown: String = text.chars().map(|c| map_math_letter(c, font)).collect();
        let shaped_font = math_font(font);
        self.shape_box(&shown, &shaped_font, size, env.color)
    }

    fn shape_box(&self, text: &str, font: &Font, size: f32, color: Hsla) -> MathBox {
        let owned: SharedString = text.to_string().into();
        let run = TextRun {
            len: text.len(),
            font: font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = self
            .window
            .text_system()
            .shape_line(owned, px(size), &[run], None);
        let w = line.width().as_f32();
        let asc = line.ascent.as_f32();
        let desc = line.descent.as_f32();
        MathBox {
            w,
            asc,
            desc,
            items: vec![MathPaint::Text {
                x: 0.0,
                y: 0.0,
                line: Box::new(line),
                size,
            }],
        }
    }

    fn hlist(&mut self, nodes: &[MathNode], env: Env, lead: bool) -> MathBox {
        let mut laid: Vec<Laid> = nodes.iter().map(|n| self.node(n, env)).collect();
        // Leading + / - and + / - after an operator/open are unary: no
        // binary-operator spacing.
        for i in 0..laid.len() {
            if laid[i].class != Class::Bin {
                continue;
            }
            let prev = if i == 0 {
                (!lead).then_some(Class::Bin)
            } else {
                Some(laid[i - 1].class)
            };
            let next = laid.get(i + 1).map(|l| l.class);
            let unary = prev.is_some_and(|p| {
                matches!(
                    p,
                    Class::Bin | Class::Op | Class::Rel | Class::Open | Class::Punct
                )
            });
            if unary || next.is_none_or(|n| matches!(n, Class::Rel | Class::Close | Class::Punct)) {
                laid[i].class = Class::Ord;
            }
        }
        let script = matches!(env.level, Level::Script | Level::Tiny);
        let mu = self.size(env.level) / 18.0;
        let mut out = MathBox::default();
        let mut x = 0.0;
        let mut prev = lead.then_some(Class::Ord);
        for item in laid {
            if let Some(p) = prev {
                x += spacing(p, item.class, script) * mu;
            }
            prev = Some(item.class);
            let w = item.b.w;
            out.put(item.b, x, 0.0);
            x += w;
        }
        out.w = out.w.max(x);
        out
    }

    fn frac(
        &mut self,
        num: &MathNode,
        den: &MathNode,
        bar: bool,
        force: Option<bool>,
        env: Env,
    ) -> Laid {
        let level = match (force, env.level) {
            (Some(true), _) => Level::Display,
            (Some(false), Level::Display) => Level::Text,
            (_, level) => level,
        };
        let inner = Env {
            level: level.frac(),
            ..env
        };
        let n = self.node(num, inner).b;
        let d = self.node(den, inner).b;
        let (s, t, axis) = (self.size(level), self.rule(level), self.axis(level));
        let display = level == Level::Display;
        let pad = s * 0.12;
        let w = n.w.max(d.w) + pad * 2.0;
        let (mut u, mut v) = if display {
            (s * 0.677, s * 0.686)
        } else {
            (s * 0.394, s * 0.345)
        };
        if bar {
            let gap = if display { t * 3.0 } else { t };
            u = u.max(axis + t / 2.0 + gap + n.desc);
            v = v.max(d.asc - axis + t / 2.0 + gap);
        } else {
            let clear = if display { t * 7.0 } else { t * 3.0 };
            let gap = (u - n.desc) - (d.asc - v);
            if gap < clear {
                u += (clear - gap) / 2.0;
                v += (clear - gap) / 2.0;
            }
        }
        let mut out = MathBox::default();
        let (nw, dw) = (n.w, d.w);
        out.put(n, (w - nw) / 2.0, -u);
        out.put(d, (w - dw) / 2.0, v);
        out.w = w;
        if bar {
            out.items.push(MathPaint::Fill {
                x: pad / 2.0,
                y: -axis - t / 2.0,
                w: w - pad,
                h: t,
                color: env.color,
            });
            out.asc = out.asc.max(axis + t);
        } else {
            // \binom: wrap the stack in parentheses.
            let target = self.fence_height(&out, level);
            let left = self.delimiter("(", target, Env { level, ..env });
            let right = self.delimiter(")", target, Env { level, ..env });
            let mut wrapped = MathBox::default();
            let lw = left.w;
            wrapped.put(left, 0.0, 0.0);
            wrapped.put(out, lw, 0.0);
            let x = wrapped.w;
            wrapped.put(right, x, 0.0);
            return Laid::new(wrapped, Class::Ord);
        }
        Laid::new(out, Class::Ord)
    }

    fn sqrt(&mut self, index: Option<&MathNode>, body: &MathNode, env: Env) -> Laid {
        let b = self.node(body, env).b;
        let (s, t) = (self.size(env.level), self.rule(env.level));
        let phi = if env.level == Level::Display {
            s * 0.25
        } else {
            t
        };
        let clearance = t + phi / 4.0;
        let body_top = b.asc.max(s * 0.45);
        let top = -(body_top + clearance) - t / 2.0;
        let bottom = b.desc.max(s * 0.05) + s * 0.05;
        let h = bottom - top;
        let rw = (s * 0.42 + h * 0.12).min(s * 0.9);
        let index = index.map(|i| {
            self.node(
                i,
                Env {
                    level: Level::Tiny,
                    ..env
                },
            )
            .b
        });
        let shift = index.as_ref().map_or(0.0, |i| (i.w - rw * 0.55).max(0.0));
        let x = |v: f32| v + shift;
        let p0 = (x(0.0), top + h * 0.62);
        let p1 = (x(rw * 0.22), top + h * 0.54);
        let p2 = (x(rw * 0.5), bottom);
        let p3 = (x(rw), top);
        let end = x(rw) + s * 0.08 + b.w + s * 0.06;
        let body_x = x(rw) + s * 0.08;
        let mut out = MathBox::default();
        out.put(b, body_x, 0.0);
        let stroke = |x0, y0, x1, y1, th: f32| MathPaint::Line {
            x0,
            y0,
            x1,
            y1,
            thickness: th,
            color: env.color,
        };
        out.items.push(stroke(p0.0, p0.1, p1.0, p1.1, t));
        out.items.push(stroke(p1.0, p1.1, p2.0, p2.1, t * 1.9));
        out.items.push(stroke(p2.0, p2.1, p3.0, p3.1, t));
        out.items.push(stroke(p3.0, p3.1, end, p3.1, t));
        if let Some(i) = index {
            let y = top + h * 0.5 - i.desc;
            let ix = x(rw * 0.55) - i.w;
            out.put(i, ix, y);
        }
        out.w = out.w.max(end);
        out.asc = out.asc.max(-top + t);
        out.desc = out.desc.max(bottom);
        Laid::new(out, Class::Ord)
    }

    fn scripts(
        &mut self,
        base: &MathNode,
        sup: Option<&MathNode>,
        sub: Option<&MathNode>,
        env: Env,
    ) -> Laid {
        let stacked = match base {
            MathNode::Op { limits, .. } => limits.unwrap_or(env.level == Level::Display),
            _ => false,
        };
        let laid = self.node(base, env);
        let s = self.size(env.level);
        if stacked {
            let gap = s * 0.15;
            return Laid::new(self.limits(laid.b, sup, sub, gap, env), laid.class);
        }
        let b = laid.b;
        let script = Env {
            level: env.level.script(),
            ..env
        };
        let ss = self.size(script.level);
        let t = self.rule(env.level);
        let up = sup.map(|n| self.node(n, script).b);
        let down = sub.map(|n| self.node(n, script).b);
        let mut u = 0.0;
        let mut v = 0.0;
        if let Some(up) = &up {
            let min = if env.level == Level::Display {
                0.413
            } else {
                0.363
            };
            u = (b.asc - ss * 0.38).max(s * min).max(up.desc + s * 0.11);
        }
        if let Some(down) = &down {
            v = (b.desc + ss * 0.05).max(s * 0.15).max(down.asc - s * 0.36);
        }
        if let (Some(up), Some(down)) = (&up, &down) {
            v = v.max(s * 0.247);
            let gap = (u - up.desc) - (down.asc - v);
            if gap < t * 4.0 {
                v += t * 4.0 - gap;
                let psi = s * 0.36 - (u - up.desc);
                if psi > 0.0 {
                    u += psi;
                    v -= psi;
                }
            }
        }
        let kern = if italic_letter(base) { s * 0.05 } else { 0.0 };
        let bw = b.w;
        let mut out = MathBox::default();
        out.put(b, 0.0, 0.0);
        let mut right = bw;
        if let Some(up) = up {
            right = right.max(bw + kern + up.w);
            out.put(up, bw + kern, -u);
        }
        if let Some(down) = down {
            right = right.max(bw + down.w);
            out.put(down, bw, v);
        }
        out.w = right + s * 0.05;
        Laid::new(out, laid.class)
    }

    fn limits(
        &mut self,
        base: MathBox,
        over: Option<&MathNode>,
        under: Option<&MathNode>,
        gap: f32,
        env: Env,
    ) -> MathBox {
        let script = Env {
            level: env.level.script(),
            ..env
        };
        let s = self.size(env.level);
        let over = over.map(|n| self.node(n, script).b);
        let under = under.map(|n| self.node(n, script).b);
        Self::stack_boxes(base, over, under, gap, s)
    }

    fn stack_boxes(
        base: MathBox,
        over: Option<MathBox>,
        under: Option<MathBox>,
        gap: f32,
        s: f32,
    ) -> MathBox {
        let w = base
            .w
            .max(over.as_ref().map_or(0.0, |b| b.w))
            .max(under.as_ref().map_or(0.0, |b| b.w));
        let (base_asc, base_desc, bw) = (base.asc, base.desc, base.w);
        let mut out = MathBox::default();
        out.put(base, (w - bw) / 2.0, 0.0);
        if let Some(o) = over {
            let y = -(base_asc + gap.max(s * 0.2 - o.desc) + o.desc);
            let ow = o.w;
            out.put(o, (w - ow) / 2.0, y);
            out.asc += s * 0.05;
        }
        if let Some(u) = under {
            let y = base_desc + gap.max(s * 0.6 - u.asc).min(s * 0.4) + u.asc;
            let uw = u.w;
            out.put(u, (w - uw) / 2.0, y);
            out.desc += s * 0.05;
        }
        out.w = w;
        out
    }

    /// Big operators (`\sum`, `\int`) scale up in display style and center
    /// around the math axis.
    fn op(&mut self, text: &str, big: bool, limits: Option<bool>, env: Env) -> Laid {
        if !big {
            let _ = limits;
            return Laid::new(self.glyphs(text, MathFont::Roman, env), Class::Op);
        }
        let integral = text
            .chars()
            .any(|c| matches!(c, '∫' | '∬' | '∭' | '∮' | '∯'));
        let factor = match (env.level == Level::Display, integral) {
            (true, true) => 2.0,
            (true, false) => 1.45,
            (false, true) => 1.2,
            (false, false) => 1.05,
        };
        let s = self.size(env.level);
        let big_size = s * factor;
        let glyph = self.shape_box(text, &math_font(MathFont::Roman), big_size, env.color);
        let (asc, desc, w) = (glyph.asc, glyph.desc, glyph.w);
        let dy = (asc - desc) / 2.0 - self.axis(env.level);
        let mut out = MathBox::default();
        out.put(
            MathBox {
                w,
                asc,
                desc,
                items: glyph.items,
            },
            0.0,
            dy,
        );
        out.w = w + if integral { s * 0.1 } else { 0.0 };
        Laid::new(out, Class::Op)
    }

    fn accent(&mut self, accent: Accent, body: &MathNode, env: Env) -> Laid {
        let b = self.node(body, env).b;
        let (s, t) = (self.size(env.level), self.rule(env.level));
        let single = single_glyph(body);
        let skew = if italic_letter(body) { s * 0.06 } else { 0.0 };
        let cx = b.w / 2.0 + skew;
        let (asc, desc, bw) = (b.asc.max(s * 0.45), b.desc, b.w);
        let mut out = MathBox::default();
        out.put(b, 0.0, 0.0);
        let color = env.color;
        let top = -(asc + s * 0.1);
        let narrow = |w: f32| if single { s * 0.45 } else { w.max(s * 0.45) };
        match accent {
            Accent::Bar => {
                let w = if single { s * 0.45 } else { bw };
                let x = if single { cx - w / 2.0 } else { 0.0 };
                out.items.push(MathPaint::Fill {
                    x,
                    y: top - t,
                    w,
                    h: t,
                    color,
                });
                out.asc = out.asc.max(-top + t);
            }
            Accent::Underline => {
                let y = desc + s * 0.1;
                out.items.push(MathPaint::Fill {
                    x: 0.0,
                    y,
                    w: bw,
                    h: t,
                    color,
                });
                out.desc = out.desc.max(y + t);
            }
            Accent::Hat => {
                let w = narrow(bw.min(s * 3.0));
                let h = s * 0.13 + w * 0.04;
                let stroke = |x0, y0, x1, y1| MathPaint::Line {
                    x0,
                    y0,
                    x1,
                    y1,
                    thickness: t,
                    color,
                };
                out.items.push(stroke(cx - w / 2.0, top, cx, top - h));
                out.items.push(stroke(cx, top - h, cx + w / 2.0, top));
                out.asc = out.asc.max(-top + h + t);
            }
            Accent::Tilde => {
                let w = narrow(bw.min(s * 3.0));
                let h = s * 0.07;
                let mut points = Vec::new();
                for k in 0..=12 {
                    let f = k as f32 / 12.0;
                    let y = top - h - (f * std::f32::consts::TAU).sin() * h;
                    points.push((cx - w / 2.0 + f * w, y));
                }
                for pair in points.windows(2) {
                    out.items.push(MathPaint::Line {
                        x0: pair[0].0,
                        y0: pair[0].1,
                        x1: pair[1].0,
                        y1: pair[1].1,
                        thickness: t * 1.1,
                        color,
                    });
                }
                out.asc = out.asc.max(-top + h * 2.0 + t);
            }
            Accent::Vec => {
                let w = if single { s * 0.5 } else { bw };
                let (x0, x1) = if single {
                    (cx - w / 2.0, cx + w / 2.0)
                } else {
                    (0.0, bw)
                };
                let y = top - s * 0.08;
                let head = s * 0.13;
                let spread = head * 0.7;
                out.items.push(MathPaint::Line {
                    x0,
                    y0: y,
                    x1,
                    y1: y,
                    thickness: t,
                    color,
                });
                out.items.push(MathPaint::Line {
                    x0: x1,
                    y0: y,
                    x1: x1 - head,
                    y1: y - spread,
                    thickness: t,
                    color,
                });
                out.items.push(MathPaint::Line {
                    x0: x1,
                    y0: y,
                    x1: x1 - head,
                    y1: y + spread,
                    thickness: t,
                    color,
                });
                out.asc = out.asc.max(-y + head);
            }
            Accent::Dot => {
                let dot = self.glyphs("·", MathFont::Roman, env);
                let dx = cx - dot.w / 2.0;
                let dy = top - dot.asc - s * 0.02;
                out.put(dot, dx, dy);
                out.asc = out.asc.max(-(dy - 0.0));
            }
        }
        Laid::new(out, Class::Ord)
    }

    fn fence_height(&self, body: &MathBox, level: Level) -> f32 {
        let axis = self.axis(level);
        let delta = (body.asc - axis).max(body.desc + axis);
        (delta * 2.0 * 0.901).max(delta * 2.0 - self.size(level) * 0.5)
    }

    fn delimiter(&mut self, delim: &str, target: f32, env: Env) -> MathBox {
        let s = self.size(env.level);
        if delim.is_empty() {
            return MathBox {
                w: s * 0.12,
                ..MathBox::default()
            };
        }
        let glyph = self.glyphs(delim, MathFont::Roman, env);
        let natural = glyph.asc + glyph.desc;
        if target <= natural * 1.1 || natural <= 0.0 {
            return glyph;
        }
        let axis = self.axis(env.level);
        let (top, bottom) = (-axis - target / 2.0, -axis + target / 2.0);
        let t = self.rule(env.level);
        if target > natural * GLYPH_STRETCH
            && let Some((w, segments, width)) = drawn_delimiter(delim, top, bottom, s, t)
        {
            let items = segments
                .into_iter()
                .map(|((x0, y0), (x1, y1))| MathPaint::Line {
                    x0,
                    y0,
                    x1,
                    y1,
                    thickness: width,
                    color: env.color,
                })
                .collect();
            return MathBox {
                w,
                asc: -top,
                desc: bottom,
                items,
            };
        }
        let factor = (target / natural).min(GLYPH_STRETCH);
        let big = self.shape_box(
            delim,
            &math_font(MathFont::Roman),
            s * factor,
            env.color,
        );
        let dy = (big.asc - big.desc) / 2.0 - axis;
        let mut out = MathBox::default();
        out.put(big, 0.0, dy);
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn grid(
        &mut self,
        rows: &[Vec<MathNode>],
        align: &[char],
        left: &str,
        right: &str,
        gap: bool,
        display: bool,
        env: Env,
    ) -> MathBox {
        let level = if display {
            env.level
        } else {
            match env.level {
                Level::Display => Level::Text,
                level => level,
            }
        };
        let cell_env = Env { level, ..env };
        let s = self.size(level);
        let aligned = !gap;
        let cells: Vec<Vec<MathBox>> = rows
            .iter()
            .map(|row| {
                row.iter()
                    .enumerate()
                    .map(|(j, cell)| {
                        let nodes = match cell {
                            MathNode::Row(nodes) => nodes.as_slice(),
                            other => std::slice::from_ref(other),
                        };
                        self.hlist(nodes, cell_env, aligned && j % 2 == 1)
                    })
                    .collect()
            })
            .collect();
        let cols = cells.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths = vec![0f32; cols];
        for row in &cells {
            for (j, cell) in row.iter().enumerate() {
                widths[j] = widths[j].max(cell.w);
            }
        }
        let gap_for = |j: usize| {
            if j == 0 {
                0.0
            } else if !aligned {
                s
            } else if j.is_multiple_of(2) {
                s * 2.0
            } else {
                0.0
            }
        };
        let align_for = |j: usize| {
            if aligned {
                align.get(j % align.len().max(1)).copied().unwrap_or('c')
            } else {
                align
                    .get(j)
                    .or_else(|| align.last())
                    .copied()
                    .unwrap_or('c')
            }
        };
        let row_gap = if display { s * 0.25 } else { s * 0.15 };
        let heights: Vec<(f32, f32)> = cells
            .iter()
            .map(|row| {
                row.iter().fold((s * 0.72, s * 0.3), |(a, d), c| {
                    (a.max(c.asc), d.max(c.desc))
                })
            })
            .collect();
        let total: f32 = heights.iter().map(|(a, d)| a + d).sum::<f32>()
            + row_gap * heights.len().saturating_sub(1) as f32;
        let axis = self.axis(level);
        let mut body = MathBox::default();
        let mut y = -axis - total / 2.0;
        for (row, &(a, d)) in cells.into_iter().zip(&heights) {
            let baseline = y + a;
            let mut x = 0.0;
            for (j, cell) in row.into_iter().enumerate() {
                x += gap_for(j);
                let room = widths[j] - cell.w;
                let dx = match align_for(j) {
                    'l' => 0.0,
                    'r' => room,
                    _ => room / 2.0,
                };
                body.put(cell, x + dx, baseline);
                x += widths[j];
            }
            y = baseline + d + row_gap;
        }
        body.w = (0..cols).map(|j| gap_for(j) + widths[j]).sum();
        body.asc = body.asc.max(axis + total / 2.0);
        body.desc = body.desc.max(total / 2.0 - axis);
        if left.is_empty() && right.is_empty() {
            return body;
        }
        let target = total + s * 0.2;
        let pad = s * 0.15;
        let left = if left.is_empty() {
            MathBox::default()
        } else {
            self.delimiter(left, target, env)
        };
        let right = if right.is_empty() {
            MathBox::default()
        } else {
            self.delimiter(right, target, env)
        };
        let mut out = MathBox::default();
        let lw = left.w;
        out.put(left, 0.0, 0.0);
        let bw = body.w;
        out.put(body, lw + pad, 0.0);
        out.put(right, lw + pad * 2.0 + bw, 0.0);
        out
    }
}

fn spacing(left: Class, right: Class, script: bool) -> f32 {
    use Class::{Bin, Close, Op, Open, Ord, Punct, Rel};
    let space: i8 = match (left, right) {
        (Ord, Op) | (Op, Ord) | (Op, Op) | (Close, Op) => 1,
        (Ord | Close, Bin) | (Bin, Ord | Op | Open) => -2,
        (Ord | Op | Close, Rel) | (Rel, Ord | Op | Open) => -3,
        (Punct, _) => -1,
        _ => 0,
    };
    match space {
        s if s < 0 && script => 0.0,
        1 | -1 => 3.0,
        -2 => 4.0,
        -3 => 5.0,
        _ => 0.0,
    }
}

fn italic_letter(node: &MathNode) -> bool {
    match node {
        MathNode::Sym(text, _, MathFont::Italic | MathFont::BoldItalic) => {
            text.chars().count() == 1
        }
        MathNode::Row(nodes) if nodes.len() == 1 => italic_letter(&nodes[0]),
        _ => false,
    }
}

fn single_glyph(node: &MathNode) -> bool {
    match node {
        MathNode::Sym(text, ..) => text.chars().count() == 1,
        MathNode::Row(nodes) if nodes.len() == 1 => single_glyph(&nodes[0]),
        _ => false,
    }
}

fn math_font(font: MathFont) -> Font {
    let family = match font {
        MathFont::Text => return Font::default(),
        MathFont::Mono => MONO_FAMILY,
        _ => MATH_FAMILY,
    };
    Font {
        family: family.into(),
        ..Default::default()
    }
}

/// Map a single letter/digit to its Unicode mathematical alphanumeric
/// counterpart (matching TeX math italic / bold / mono alphabets).
fn map_math_letter(c: char, font: MathFont) -> char {
    let at = |base: u32, off: u32| char::from_u32(base + off).unwrap_or(c);
    let upper = c.is_ascii_uppercase().then(|| c as u32 - 'A' as u32);
    let lower = c.is_ascii_lowercase().then(|| c as u32 - 'a' as u32);
    let digit = c.is_ascii_digit().then(|| c as u32 - '0' as u32);
    match font {
        MathFont::Italic => match (upper, lower) {
            (Some(i), _) => at(0x1D434, i),
            (_, Some(_)) if c == 'h' => 'ℎ',
            (_, Some(i)) => at(0x1D44E, i),
            _ => match c {
                'α'..='ω' => at(0x1D6FC, c as u32 - 'α' as u32),
                _ => c,
            },
        },
        MathFont::Bold => match (upper, lower, digit) {
            (Some(i), ..) => at(0x1D400, i),
            (_, Some(i), _) => at(0x1D41A, i),
            (.., Some(i)) => at(0x1D7CE, i),
            _ => c,
        },
        MathFont::BoldItalic => match (upper, lower, digit) {
            (Some(i), ..) => at(0x1D468, i),
            (_, Some(i), _) => at(0x1D482, i),
            (.., Some(i)) => at(0x1D7CE, i),
            _ => c,
        },
        MathFont::Mono => match (upper, lower, digit) {
            (Some(i), ..) => at(0x1D670, i),
            (_, Some(i), _) => at(0x1D68A, i),
            (.., Some(i)) => at(0x1D7F6, i),
            _ => c,
        },
        MathFont::Roman | MathFont::Text => c,
    }
}

type Segment = ((f32, f32), (f32, f32));

fn polyline_segments(points: &[(f32, f32)]) -> Vec<Segment> {
    points.windows(2).map(|w| (w[0], w[1])).collect()
}

fn quadratic_bezier(a: (f32, f32), c: (f32, f32), b: (f32, f32), n: usize) -> Vec<(f32, f32)> {
    (0..=n)
        .map(|k| {
            let t = k as f32 / n as f32;
            let u = 1.0 - t;
            (
                u * u * a.0 + 2.0 * u * t * c.0 + t * t * b.0,
                u * u * a.1 + 2.0 * u * t * c.1 + t * t * b.1,
            )
        })
        .collect()
}

/// Vector-drawn tall delimiters when glyph scaling exceeds [`GLYPH_STRETCH`].
/// Mirrors Winc's `drawn_delimiter` so tall matrices and `cases` stay crisp.
fn drawn_delimiter(
    delim: &str,
    top: f32,
    bottom: f32,
    s: f32,
    t: f32,
) -> Option<(f32, Vec<Segment>, f32)> {
    let mid = (top + bottom) / 2.0;
    let h = bottom - top;
    let w = (s * 0.3 + h * 0.04).min(s * 0.6);
    let flip = |points: Vec<(f32, f32)>| -> Vec<(f32, f32)> {
        points.into_iter().map(|(x, y)| (w - x, y)).collect()
    };
    let segments = match delim {
        "(" | ")" => {
            let points = quadratic_bezier((w * 0.85, top), (0.0, mid), (w * 0.85, bottom), 24);
            polyline_segments(&if delim == "(" { points } else { flip(points) })
        }
        "[" | "]" | "⌊" | "⌋" | "⌈" | "⌉" => {
            let (x0, x1) = (w * 0.3, w * 0.8);
            let up = !matches!(delim, "⌊" | "⌋");
            let down = !matches!(delim, "⌈" | "⌉");
            let mut points = Vec::new();
            if up {
                points.push((x1, top));
            }
            points.push((x0, top));
            points.push((x0, bottom));
            if down {
                points.push((x1, bottom));
            }
            let points = if matches!(delim, "]" | "⌋" | "⌉") {
                flip(points)
            } else {
                points
            };
            polyline_segments(&points)
        }
        "{" | "}" => {
            let (x0, x1, x2) = (w * 0.1, w * 0.45, w * 0.85);
            let r = (h * 0.08).min(s * 0.3);
            let mut points = quadratic_bezier((x2, top), (x1, top), (x1, top + r), 6);
            points.extend(quadratic_bezier((x1, mid - r), (x1, mid), (x0, mid), 6));
            points.extend(quadratic_bezier((x0, mid), (x1, mid), (x1, mid + r), 6));
            points.extend(quadratic_bezier((x1, bottom - r), (x1, bottom), (x2, bottom), 6));
            polyline_segments(&if delim == "{" { points } else { flip(points) })
        }
        "|" | "∣" => vec![((w / 2.0, top), (w / 2.0, bottom))],
        "‖" => vec![
            ((w * 0.35, top), (w * 0.35, bottom)),
            ((w * 0.65, top), (w * 0.65, bottom)),
        ],
        "⟨" | "⟩" => {
            let points = vec![(w * 0.8, top), (w * 0.2, mid), (w * 0.8, bottom)];
            polyline_segments(&if delim == "⟨" { points } else { flip(points) })
        }
        "/" => vec![((w, top), (0.0, bottom))],
        "\\" => vec![((0.0, top), (w, bottom))],
        _ => return None,
    };
    Some((w, segments, t * 1.2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    fn host(cx: &mut TestAppContext) -> &mut VisualTestContext {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
        });
        let (_view, vcx) = cx.add_window_view(|_window, _cx| {
            struct Host;
            impl gpui::Render for Host {
                fn render(
                    &mut self,
                    _: &mut Window,
                    _: &mut gpui::Context<Self>,
                ) -> impl gpui::IntoElement {
                    gpui::div()
                }
            }
            Host
        });
        vcx
    }

    #[gpui::test]
    fn layout_sum_stacks_limits_and_fraction(cx: &mut TestAppContext) {
        let cx = host(cx);
        cx.update(|window, cx| {
            let color = gpui::black();
            let node = parse(r"\sum_{i=1}^n i = \frac{n(n+1)}{2}");
            let b = layout_node(&node, 15.0, true, color, gpui::red(), window);
            assert!(b.w > 60.0, "formula should have natural width: {}", b.w);
            // Display \sum with limits should be taller than the bare glyph.
            assert!(b.asc > 24.0, "display sum+frac ascent: {}", b.asc);
            assert!(b.desc > 12.0, "display sum+frac descent: {}", b.desc);
            // Must contain a fraction bar and text glyphs.
            assert!(b.items.iter().any(|i| matches!(i, MathPaint::Text { .. })));
            assert!(b.items.iter().any(|i| matches!(i, MathPaint::Fill { .. })));
            let _ = (window, cx);
        });
    }

    #[gpui::test]
    fn layout_combines_multiline_tex_into_one_formula(cx: &mut TestAppContext) {
        let cx = host(cx);
        cx.update(|window, _cx| {
            let color = gpui::black();
            let single = layout_math(
                r"\sum_{i=1}^n i = \frac{n(n+1)}{2}",
                15.0,
                true,
                color,
                gpui::red(),
                window,
            );
            let multi = layout_math(
                "\\sum_{i=1}^n i = \\frac{n(n+1)}{2}\n\\int_0^\\infty e^{-x} dx = 1\n\\sqrt{a^2 + b^2} = c",
                15.0,
                true,
                color,
                gpui::red(),
                window,
            );
            assert!(multi.w > single.w * 2.0, "lines join into one wide formula");
            assert!(multi.asc > 20.0 && multi.desc > 10.0);
        });
    }

    #[gpui::test]
    fn layout_sqrt_bar_covers_only_radicand(cx: &mut TestAppContext) {
        let cx = host(cx);
        cx.update(|window, _cx| {
            let color = gpui::black();
            let sqrt_only =
                layout_math(r"\sqrt{a^2 + b^2}", 15.0, true, color, gpui::red(), window);
            let with_eq = layout_math(
                r"\sqrt{a^2 + b^2} = c",
                15.0,
                true,
                color,
                gpui::red(),
                window,
            );
            assert!(with_eq.w > sqrt_only.w);
            // The radical's horizontal top bar is one of the Line items; its
            // end should not stretch over "= c".
            let bar_end = sqrt_only
                .items
                .iter()
                .filter_map(|item| match item {
                    MathPaint::Line { x0, y0, x1, y1, .. } if (*y0 - y1).abs() < 0.01 => {
                        Some((*x0).max(*x1))
                    }
                    _ => None,
                })
                .fold(0.0f32, f32::max);
            assert!(
                bar_end <= sqrt_only.w + 0.5 && bar_end > sqrt_only.w * 0.5,
                "sqrt bar should stop at radicand edge: {bar_end} vs w={}",
                sqrt_only.w
            );
        });
    }

    #[gpui::test]
    fn layout_sqrt_emits_all_four_radical_strokes_with_thick_downstroke(cx: &mut TestAppContext) {
        let cx = host(cx);
        cx.update(|window, _cx| {
            let b = layout_math(r"\sqrt{x}", 15.0, true, gpui::black(), gpui::red(), window);
            let lines: Vec<_> = b
                .items
                .iter()
                .filter_map(|item| match item {
                    MathPaint::Line {
                        x0,
                        y0,
                        x1,
                        y1,
                        thickness,
                        ..
                    } => Some((*x0, *y0, *x1, *y1, *thickness)),
                    _ => None,
                })
                .collect();
            assert_eq!(lines.len(), 4, "radical must have 4 strokes: {lines:?}");
            // p1 -> p2 is the downward stroke (y1 > y0) and should be the thickest stroke.
            let down = lines[1];
            let diag = lines[2];
            assert!(down.3 > down.1, "second stroke must go downward");
            assert!(diag.3 < diag.1, "third stroke must go upward");
            assert!(
                down.4 > diag.4 * 1.5,
                "downstroke should be thicker than upward diagonal: {} vs {}",
                down.4,
                diag.4
            );
        });
    }

    #[gpui::test]
    fn layout_tall_matrix_uses_vector_delimiters(cx: &mut TestAppContext) {
        let cx = host(cx);
        cx.update(|window, _cx| {
            let b = layout_math(
                r"\begin{pmatrix} a \\ b \\ c \\ d \end{pmatrix}",
                15.0,
                true,
                gpui::black(),
                gpui::red(),
                window,
            );
            let line_count = b
                .items
                .iter()
                .filter(|item| matches!(item, MathPaint::Line { .. }))
                .count();
            assert!(
                line_count >= 40,
                "4-row pmatrix delimiters should switch to vector strokes, got {line_count}"
            );
        });
    }
}
