//! Minimal HTML subset for live markdown rendering.
//!
//! Reads the raw source lines of an HTML block (see `Block::Html`) and
//! produces a small, theme-independent model that the view turns into GPUI
//! elements. The parser is a whitelist: unknown tags are ignored while their
//! inner text is kept, comments are dropped, `script`/`style` are kept as raw
//! weak text (never executed), and attributes are parsed without building a
//! DOM. Modeled after `winc-preview/src/markdown/html.rs`.

/// Horizontal alignment carried by `<p align>`, `<div align>`, `<center>` and
/// headings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Align {
    #[default]
    None,
    Left,
    Center,
    Right,
}

/// Explicit image width/height. `Percent` is stored in basis points
/// (`percent * 100`, so `100%` is `10_000`) to stay `Eq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HLength {
    Px(u32),
    Percent(u32),
}

impl HLength {
    /// Width as a fraction of the container (only for percentages).
    pub fn fraction(self) -> Option<f32> {
        match self {
            HLength::Px(_) => None,
            HLength::Percent(bp) => Some(bp as f32 / 10_000.0),
        }
    }
}

/// Inline text styling produced by HTML tags / `style` attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HStyle {
    pub strong: bool,
    pub emphasis: bool,
    pub strike: bool,
    pub code: bool,
    pub underline: bool,
    pub mark: bool,
    pub sup: bool,
    pub sub: bool,
    pub small: bool,
    /// RGBA foreground from `style="color:…"` or `<font color>`.
    pub fg: Option<[u8; 4]>,
    /// RGBA background from `style="background…"`.
    pub bg: Option<[u8; 4]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HImage {
    pub url: String,
    pub alt: String,
    pub title: Option<String>,
    pub width: Option<HLength>,
    pub height: Option<HLength>,
    /// `<a href>` wrapping this image, if any.
    pub link: Option<String>,
    /// 0-based source line offset inside the HTML block.
    pub line: usize,
    /// `<img ...>` 标签在该行内的字节范围（含尖括号），用于宽度改写。
    pub tag_range: std::ops::Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HInline {
    Text {
        text: String,
        style: HStyle,
        link: Option<String>,
    },
    Break,
    Image(HImage),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HBlock {
    Paragraph {
        align: Align,
        /// Source line offset inside the block (0-based).
        line: usize,
        inlines: Vec<HInline>,
    },
    Heading {
        level: u8,
        align: Align,
        line: usize,
        inlines: Vec<HInline>,
    },
    Rule,
    Details {
        /// Stable index within this HTML block (keys the collapse state).
        id: usize,
        open: bool,
        summary: Vec<HInline>,
        blocks: Vec<HBlock>,
        line: usize,
    },
    Code {
        lang: Option<String>,
        text: String,
    },
    /// Raw `script`/`style` block, rendered as dimmed source text.
    Raw {
        tag: &'static str,
        text: String,
    },
}

/// Result of parsing one HTML block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HtmlDoc {
    pub blocks: Vec<HBlock>,
    /// `(lowercased id, source line offset)` for every `<a id/name=…>`.
    pub anchors: Vec<(String, usize)>,
    /// `(source line offset, level, plain text)` for `<h1>`–`<h6>` blocks.
    pub headings: Vec<(usize, u8, String)>,
}

/// Parse an HTML block's source text (lines joined with `\n`).
pub fn parse(src: &str) -> HtmlDoc {
    let mut p = Parser {
        src,
        pos: 0,
        blocks: Vec::new(),
        details: Vec::new(),
        leaf: None,
        aligns: Vec::new(),
        styles: vec![HStyle::default()],
        links: Vec::new(),
        anchors: Vec::new(),
        headings: Vec::new(),
        details_count: 0,
        sources: (None, None),
    };
    p.run();
    p.finish_leaf();
    // Any unclosed details frame falls back to a normal block so content is
    // never dropped.
    while let Some(frame) = p.details.pop() {
        let summary = frame.summary.unwrap_or_else(default_summary);
        p.push_block(HBlock::Details {
            id: frame.id,
            open: frame.open,
            summary,
            blocks: frame.blocks,
            line: frame.line,
        });
    }
    HtmlDoc {
        blocks: p.blocks,
        anchors: p.anchors,
        headings: p.headings,
    }
}

/// Plain text of an inline sequence (used for headings/outlines).
pub fn plain_text(inlines: &[HInline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            HInline::Text { text, .. } => out.push_str(text),
            HInline::Break => out.push(' '),
            HInline::Image(img) => {
                if !img.alt.is_empty() {
                    out.push_str(&img.alt);
                }
            }
        }
    }
    out.trim().to_string()
}

/// All `<a id>` / `<a name>` anchors in raw source lines, paired with their
/// line offset. Useful for anchor jumps even when a block is parsed in pieces.
pub fn anchor_ids(src: &str) -> Vec<(String, usize)> {
    let doc = parse(src);
    doc.anchors
}

enum LeafKind {
    Paragraph { align: Align },
    Heading { level: u8, align: Align },
    Summary,
}

struct Leaf {
    kind: LeafKind,
    line: usize,
    inlines: Vec<HInline>,
}

struct DetailsFrame {
    id: usize,
    open: bool,
    summary: Option<Vec<HInline>>,
    blocks: Vec<HBlock>,
    line: usize,
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    blocks: Vec<HBlock>,
    details: Vec<DetailsFrame>,
    leaf: Option<Leaf>,
    aligns: Vec<Align>,
    styles: Vec<HStyle>,
    links: Vec<Option<String>>,
    anchors: Vec<(String, usize)>,
    headings: Vec<(usize, u8, String)>,
    details_count: usize,
    sources: (Option<String>, Option<String>),
}

impl<'a> Parser<'a> {
    fn run(&mut self) {
        while self.pos < self.src.len() {
            let rest = &self.src[self.pos..];
            if rest.starts_with("<!--") {
                if let Some(end) = rest[4..].find("-->") {
                    self.pos += 4 + end + 3;
                } else {
                    self.pos = self.src.len();
                }
                continue;
            }
            if starts_with_tag(rest, "script") {
                self.raw_tag("script");
                continue;
            }
            if starts_with_tag(rest, "style") {
                self.raw_tag("style");
                continue;
            }
            if starts_with_tag(rest, "pre") {
                self.pre();
                continue;
            }
            if rest.starts_with('<')
                && opens_tag(&rest[1..])
                && let Some(end) = tag_end(self.src, self.pos + 1)
            {
                let tag = &self.src[self.pos + 1..end - 1];
                let tag_pos = self.pos;
                let tag_line = self.line_at(tag_pos);
                let line_start = self.src[..tag_pos]
                    .rfind('\n')
                    .map_or(0, |i| i + 1);
                let tag_range = tag_pos - line_start..end - line_start;
                self.pos = end;
                self.tag(tag, tag_pos, tag_line, tag_range);
                continue;
            }
            // Text up to the next `<`. Skip one char first so a literal `<`
            // that did not start a valid tag is kept as text.
            let start = self.pos;
            let first = rest.chars().next().map_or(1, char::len_utf8);
            let end = rest[first..]
                .find('<')
                .map_or(self.src.len(), |i| start + first + i);
            let text = &self.src[start..end];
            self.pos = end;
            self.push_text(text);
        }
    }

    fn line_at(&self, pos: usize) -> usize {
        let end = pos.min(self.src.len());
        self.src.as_bytes()[..end]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
    }

    fn push_block(&mut self, block: HBlock) {
        if let Some(frame) = self.details.last_mut() {
            frame.blocks.push(block);
        } else {
            self.blocks.push(block);
        }
    }

    fn ensure_leaf(&mut self) {
        if self.leaf.is_some() {
            return;
        }
        let align = self.aligns.last().copied().unwrap_or(Align::None);
        self.leaf = Some(Leaf {
            kind: LeafKind::Paragraph { align },
            line: self.line_at(self.pos),
            inlines: Vec::new(),
        });
    }

    fn start_leaf(&mut self, kind: LeafKind) {
        self.finish_leaf();
        self.leaf = Some(Leaf {
            kind,
            line: self.line_at(self.pos),
            inlines: Vec::new(),
        });
    }

    fn finish_leaf(&mut self) {
        let Some(leaf) = self.leaf.take() else {
            return;
        };
        let inlines = normalize_inlines(leaf.inlines);
        match leaf.kind {
            LeafKind::Summary => {
                if let Some(frame) = self.details.last_mut() {
                    frame.summary = Some(inlines);
                } else if !inlines.is_empty() {
                    self.push_block(HBlock::Paragraph {
                        align: Align::None,
                        line: leaf.line,
                        inlines,
                    });
                }
            }
            LeafKind::Paragraph { align } => {
                if !inlines.is_empty() {
                    self.push_block(HBlock::Paragraph {
                        align,
                        line: leaf.line,
                        inlines,
                    });
                }
            }
            LeafKind::Heading { level, align } => {
                if !inlines.is_empty() {
                    self.headings
                        .push((leaf.line, level, plain_text(&inlines)));
                    self.push_block(HBlock::Heading {
                        level,
                        align,
                        line: leaf.line,
                        inlines,
                    });
                }
            }
        }
    }

    fn current_link(&self) -> Option<String> {
        self.links.last().cloned().flatten()
    }

    fn push_text(&mut self, raw: &str) {
        let text = collapse(&decode_entities(raw));
        if text.is_empty() {
            return;
        }
        let only_space = text.chars().all(|c| c == ' ');
        if only_space {
            if self.leaf.is_none() {
                return;
            }
        } else {
            self.ensure_leaf();
        }
        let style = self.styles.last().copied().unwrap_or_default();
        let link = self.current_link();
        let Some(leaf) = self.leaf.as_mut() else {
            return;
        };
        // Leading space: drop at the start of a line / after `<br>`, and
        // collapse doubles when joining with a previous text chunk.
        let mut text = text;
        let at_line_start = matches!(leaf.inlines.last(), None | Some(HInline::Break));
        if at_line_start {
            text = text.trim_start_matches(' ').to_string();
        } else if text.starts_with(' ')
            && let Some(HInline::Text { text: prev, .. }) = leaf.inlines.last()
            && prev.ends_with(' ')
        {
            text = text.trim_start_matches(' ').to_string();
        }
        if text.is_empty() {
            return;
        }
        if let Some(HInline::Text {
            text: prev,
            style: ps,
            link: pl,
        }) = leaf.inlines.last_mut()
            && *ps == style
            && *pl == link
        {
            prev.push_str(&text);
        } else {
            leaf.inlines.push(HInline::Text { text, style, link });
        }
    }

    fn push_inline(&mut self, inline: HInline) {
        self.ensure_leaf();
        if let Some(leaf) = self.leaf.as_mut() {
            leaf.inlines.push(inline);
        }
    }

    fn raw_tag(&mut self, tag: &'static str) {
        self.finish_leaf();
        let rest = &self.src[self.pos..];
        let lower = rest.to_ascii_lowercase();
        let close = format!("</{tag}");
        let end = match lower.find(&close) {
            Some(i) => match self.src[self.pos + i..].find('>') {
                Some(j) => self.pos + i + j + 1,
                None => self.src.len(),
            },
            None => self.src.len(),
        };
        let text = self.src[self.pos..end].to_string();
        self.pos = end;
        self.push_block(HBlock::Raw { tag, text });
    }

    fn pre(&mut self) {
        let Some(open) = tag_end(self.src, self.pos + 1) else {
            self.pos += 1;
            return;
        };
        let open_tag = &self.src[self.pos + 1..open - 1];
        let mut lang = attribute(open_tag, "class");
        let lower = self.src[open..].to_ascii_lowercase();
        let close_at = lower.find("</pre>");
        let (body_end, after) = match close_at {
            Some(i) => (open + i, open + i + "</pre>".len()),
            None => (self.src.len(), self.src.len()),
        };
        let body = &self.src[open..body_end];
        let mut code = String::new();
        let mut s = body;
        while let Some(i) = s.find('<') {
            code.push_str(&s[..i]);
            if !opens_tag(&s[i + 1..]) {
                code.push('<');
                s = &s[i + 1..];
                continue;
            }
            let Some(end) = tag_end(s, i + 1) else {
                s = "";
                break;
            };
            if lang.is_none() {
                lang = attribute(&s[i + 1..end - 1], "class");
            }
            s = &s[end..];
        }
        code.push_str(s);
        let code = decode_entities(&code);
        let code = code.strip_prefix('\n').unwrap_or(&code);
        let lang = lang.and_then(|c| {
            c.split_whitespace()
                .find_map(|c| c.strip_prefix("language-").or_else(|| c.strip_prefix("lang-")))
                .map(str::to_owned)
        });
        self.pos = after;
        self.finish_leaf();
        self.push_block(HBlock::Code {
            lang,
            text: code.trim_end_matches('\n').to_string(),
        });
    }

    fn parse_image(
        &mut self,
        tag: &str,
        line: usize,
        tag_range: std::ops::Range<usize>,
    ) -> HImage {
        let style = attribute(tag, "style")
            .map(|s| css_size(&s))
            .unwrap_or_default();
        let width = style
            .0
            .or_else(|| attribute(tag, "width").and_then(|w| length(&w)));
        let height = style
            .1
            .or_else(|| attribute(tag, "height").and_then(|h| length(&h)));
        let url = self
            .sources
            .0
            .take()
            .or_else(|| attribute(tag, "src"))
            .unwrap_or_default();
        HImage {
            url,
            alt: attribute(tag, "alt").unwrap_or_default(),
            title: attribute(tag, "title").filter(|t| !t.is_empty()),
            width,
            height,
            link: self.current_link(),
            line,
            tag_range,
        }
    }

    fn tag(
        &mut self,
        tag: &str,
        tag_pos: usize,
        tag_line: usize,
        tag_range: std::ops::Range<usize>,
    ) {
        let trimmed = tag.trim();
        let closing = trimmed.starts_with('/');
        let self_closing = trimmed.trim_end().ends_with('/');
        let name: String = trimmed
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();

        match (name.as_str(), closing) {
            ("br", _) => {
                self.push_break();
            }
            ("img", false) => {
                let image = self.parse_image(tag, tag_line, tag_range);
                self.push_inline(HInline::Image(image));
            }
            ("a", false) => {
                if let Some(id) = attribute(tag, "id").or_else(|| attribute(tag, "name"))
                    && !id.is_empty()
                {
                    self.anchors.push((id.to_lowercase(), tag_line));
                }
                if self_closing {
                    return;
                }
                let href = attribute(tag, "href");
                self.links.push(href);
            }
            ("a", true) => {
                self.links.pop();
            }
            ("source", false) => {
                let url = attribute(tag, "srcset").and_then(|s| {
                    s.split([',', ' '])
                        .find(|u| !u.is_empty())
                        .map(str::to_owned)
                });
                let media = attribute(tag, "media").unwrap_or_default();
                let media = media.to_ascii_lowercase();
                if media.contains("dark") {
                    self.sources.1 = url;
                } else if media.contains("light") {
                    self.sources.0 = url;
                }
            }
            ("picture", true) => {
                self.sources = (None, None);
            }
            ("sup", false) if !self_closing => self.push_style_flag(|s| s.sup = true),
            ("sub", false) if !self_closing => self.push_style_flag(|s| s.sub = true),
            ("sup" | "sub", true) => self.pop_style(),
            ("b" | "strong", false) if !self_closing => {
                self.push_style_flag(|s| s.strong = true)
            }
            ("i" | "em", false) if !self_closing => {
                self.push_style_flag(|s| s.emphasis = true)
            }
            ("s" | "del" | "strike", false) if !self_closing => {
                self.push_style_flag(|s| s.strike = true)
            }
            ("code" | "kbd" | "tt" | "samp", false) if !self_closing => {
                self.push_style_flag(|s| s.code = true)
            }
            ("u" | "ins", false) if !self_closing => {
                self.push_style_flag(|s| s.underline = true)
            }
            ("mark", false) if !self_closing => self.push_style_flag(|s| s.mark = true),
            ("small", false) if !self_closing => self.push_style_flag(|s| s.small = true),
            ("span", false) if !self_closing => {
                let (fg, bg) = tag_colors(tag, false);
                self.push_style(|mut s| {
                    if fg.is_some() {
                        s.fg = fg;
                    }
                    if bg.is_some() {
                        s.bg = bg;
                    }
                    s
                });
            }
            ("font", false) if !self_closing => {
                let (fg, bg) = tag_colors(tag, true);
                self.push_style(|mut s| {
                    if fg.is_some() {
                        s.fg = fg;
                    }
                    if bg.is_some() {
                        s.bg = bg;
                    }
                    s
                });
            }
            (
                "b" | "strong" | "i" | "em" | "s" | "del" | "strike" | "code" | "kbd" | "tt"
                | "samp" | "u" | "ins" | "mark" | "small" | "span" | "font",
                true,
            ) => {
                self.pop_style();
            }
            (heading, false) if is_heading(heading) => {
                let level = heading.as_bytes()[1] - b'0';
                self.finish_leaf();
                self.push_align(tag, false);
                let align = self.aligns.last().copied().unwrap_or(Align::None);
                self.start_leaf(LeafKind::Heading { level, align });
            }
            (heading, true) if is_heading(heading) => {
                self.finish_leaf();
                self.pop_align();
            }
            ("summary", false) => {
                self.start_leaf(LeafKind::Summary);
            }
            ("summary", true) => {
                self.finish_leaf();
            }
            ("details", false) => {
                self.finish_leaf();
                let open = attribute(tag, "open").is_some() || has_flag(tag, "open");
                let id = self.details_count;
                self.details_count += 1;
                self.details.push(DetailsFrame {
                    id,
                    open,
                    summary: None,
                    blocks: Vec::new(),
                    line: self.line_at(tag_pos),
                });
            }
            ("details", true) => {
                self.finish_leaf();
                if let Some(frame) = self.details.pop() {
                    let summary = frame.summary.unwrap_or_else(default_summary);
                    let block = HBlock::Details {
                        id: frame.id,
                        open: frame.open,
                        summary,
                        blocks: frame.blocks,
                        line: frame.line,
                    };
                    self.push_block(block);
                }
            }
            ("p" | "div" | "center", closing) => {
                self.finish_leaf();
                if closing {
                    self.pop_align();
                } else {
                    self.push_align(tag, name == "center");
                }
            }
            ("hr", _) => {
                self.finish_leaf();
                self.push_block(HBlock::Rule);
            }
            // Containers outside the styled subset: still split leaves so
            // their inner text is never run together, and keep the text.
            (
                "table" | "thead" | "tbody" | "tfoot" | "tr" | "td" | "th" | "ul" | "ol" | "li"
                | "blockquote" | "dl" | "dt" | "dd",
                _,
            ) => {
                self.finish_leaf();
            }
            _ => {}
        }
    }

    fn push_break(&mut self) {
        self.ensure_leaf();
        if let Some(leaf) = self.leaf.as_mut() {
            leaf.inlines.push(HInline::Break);
        }
    }

    fn push_style(&mut self, edit: impl FnOnce(HStyle) -> HStyle) {
        let mut style = self.styles.last().copied().unwrap_or_default();
        style = edit(style);
        if self.styles.len() > 256 {
            // Defensive cap against pathological input.
            return;
        }
        self.styles.push(style);
    }

    fn push_style_flag(&mut self, edit: impl FnOnce(&mut HStyle)) {
        self.push_style(|mut s| {
            edit(&mut s);
            s
        });
    }

    fn pop_style(&mut self) {
        if self.styles.len() > 1 {
            self.styles.pop();
        }
    }

    fn push_align(&mut self, tag: &str, center: bool) {
        let outer = self.aligns.last().copied().unwrap_or(Align::None);
        let align = match attribute(tag, "align")
            .map(|a| a.to_ascii_lowercase())
            .as_deref()
        {
            _ if center => Align::Center,
            Some("center") => Align::Center,
            Some("right") => Align::Right,
            Some("left") => Align::Left,
            _ => outer,
        };
        if self.aligns.len() < 64 {
            self.aligns.push(align);
        }
    }

    fn pop_align(&mut self) {
        self.aligns.pop();
    }
}

fn default_summary() -> Vec<HInline> {
    vec![HInline::Text {
        text: "Details".to_string(),
        style: HStyle::default(),
        link: None,
    }]
}

fn normalize_inlines(inlines: Vec<HInline>) -> Vec<HInline> {
    // 1. Trim spaces around breaks and at both ends, and drop stray breaks.
    let mut out: Vec<HInline> = Vec::new();
    for inline in inlines {
        match inline {
            HInline::Text {
                mut text,
                style,
                link,
            } => {
                if matches!(out.last(), None | Some(HInline::Break)) {
                    text = text.trim_start_matches(' ').to_string();
                }
                if text.is_empty() {
                    continue;
                }
                if let Some(HInline::Text {
                    text: prev,
                    style: ps,
                    link: pl,
                }) = out.last_mut()
                    && *ps == style
                    && *pl == link
                {
                    prev.push_str(&text);
                } else {
                    out.push(HInline::Text { text, style, link });
                }
            }
            HInline::Break => {
                trim_trailing_space(&mut out);
                if matches!(out.last(), None | Some(HInline::Break)) {
                    continue;
                }
                out.push(HInline::Break);
            }
            HInline::Image(image) => {
                // Drop a bare separator space on either side of an image:
                // layout uses flex gaps between inline items.
                if matches!(
                    out.last(),
                    Some(HInline::Text { text, .. }) if text == " "
                ) {
                    out.pop();
                }
                out.push(HInline::Image(image));
            }
        }
    }
    trim_trailing_space(&mut out);
    while matches!(out.last(), Some(HInline::Break)) {
        out.pop();
    }
    let mut cleaned = Vec::with_capacity(out.len());
    let mut i = 0;
    while i < out.len() {
        if let Some(HInline::Text { text, .. }) = out.get(i)
            && text == " "
        {
            let prev_img = matches!(out.get(i.wrapping_sub(1)), Some(HInline::Image(_)))
                && i > 0;
            let next_img = matches!(out.get(i + 1), Some(HInline::Image(_)));
            if prev_img || next_img {
                i += 1;
                continue;
            }
        }
        cleaned.push(out[i].clone());
        i += 1;
    }
    cleaned
}

fn trim_trailing_space(out: &mut Vec<HInline>) {
    if let Some(HInline::Text { text, .. }) = out.last_mut() {
        let trimmed = text.trim_end_matches(' ').len();
        text.truncate(trimmed);
        if text.is_empty() {
            out.pop();
        }
    }
}

// ---- HTML syntax helpers (ported from Winc) ---------------------------------

fn starts_with_tag(rest: &str, name: &str) -> bool {
    let Some(head) = rest.get(..1 + name.len()) else {
        return false;
    };
    if !head.eq_ignore_ascii_case(&format!("<{name}")) {
        return false;
    }
    rest[1 + name.len()..]
        .chars()
        .next()
        .is_some_and(|c| c == '>' || c == '/' || c.is_whitespace())
}

fn is_heading(name: &str) -> bool {
    matches!(name.as_bytes(), [b'h', b'1'..=b'6'])
}

/// `<` 之后的文字 `after` 是否开始一个标签：与 HTML 相同，`<` 后紧跟字母（标签名）、`/`、`!`
/// 或 `?` 时才是标签，否则 `<` 是文字中的字符（如代码中的 `a < b`）。
pub(crate) fn opens_tag(after: &str) -> bool {
    after.starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?'))
}

/// 返回从 `from` 起结束标签的 `>` 之后的位置；属性值的引号之内的 `>` 不结束标签。
///
/// 与 HTML 相同，只有紧跟在 `=`（中间可有空白）之后的引号括起属性值；属性名和不加引号的属性值
/// 中的引号是普通字符（如 `alt=it's`）。
pub(crate) fn tag_end(text: &str, from: usize) -> Option<usize> {
    let mut chars = text[from..].char_indices();
    let mut value = false;
    while let Some((i, c)) = chars.next() {
        match c {
            '>' => return Some(from + i + 1),
            '"' | '\'' if value => {
                chars.find(|&(_, q)| q == c)?;
            }
            '=' => {
                value = true;
                continue;
            }
            c if value && c.is_whitespace() => continue,
            _ => {}
        }
        value = false;
    }
    None
}

/// 取 HTML 标签 `tag`（尖括号里的内容）中属性 `key` 的值；引号可有可无。
pub(crate) fn attribute(tag: &str, key: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(key) {
        let at = from + i;
        from = at + key.len();
        // 属性名前面必须是空白，后面（跳过空白）必须是 `=`。
        if !lower[..at].ends_with(|c: char| c.is_whitespace()) {
            continue;
        }
        let Some(value) = tag[from..].trim_start().strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start();
        let value = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..].split(quote).next().unwrap_or_default(),
            _ => value
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or_default(),
        };
        return Some(decode_entities(value));
    }
    None
}

/// 把 HTML 里的连续空白（包括换行）合成一个空格。
fn collapse(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            space = true;
        } else {
            if space {
                out.push(' ');
                space = false;
            }
            out.push(c);
        }
    }
    if space {
        out.push(' ');
    }
    out
}

/// 常见的 HTML 命名字符实体 `&name;` 表示的字符；不认识的名字返回 `None`。
pub(crate) fn named_entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "ensp" => '\u{2002}',
        "emsp" => '\u{2003}',
        "thinsp" => '\u{2009}',
        "shy" => '\u{ad}',
        "zwnj" => '\u{200c}',
        "zwj" => '\u{200d}',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "lsquo" => '‘',
        "rsquo" => '’',
        "sbquo" => '‚',
        "ldquo" => '“',
        "rdquo" => '”',
        "bdquo" => '„',
        "laquo" => '«',
        "raquo" => '»',
        "lsaquo" => '‹',
        "rsaquo" => '›',
        "middot" => '·',
        "bull" => '•',
        "deg" => '°',
        "times" => '×',
        "divide" => '÷',
        "plusmn" => '±',
        "sect" => '§',
        "para" => '¶',
        "dagger" => '†',
        "Dagger" => '‡',
        "prime" => '′',
        "Prime" => '″',
        "euro" => '€',
        "pound" => '£',
        "yen" => '¥',
        "cent" => '¢',
        "iexcl" => '¡',
        "iquest" => '¿',
        "frac12" => '½',
        "frac14" => '¼',
        "frac34" => '¾',
        "larr" => '←',
        "rarr" => '→',
        "uarr" => '↑',
        "darr" => '↓',
        _ => return None,
    })
}

/// 解析 `text`（从 `&` 开始）中紧邻的一个 HTML 字符实体；返回解码字符与消费字节数。
pub(crate) fn decode_entity_at(text: &str) -> Option<(char, usize)> {
    let rest = text.strip_prefix('&')?;
    let end = rest.find(';').filter(|&e| e <= 10)?;
    let name = &rest[..end];
    let c = match name.strip_prefix('#') {
        None => named_entity(name)?,
        Some(number) => {
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code)?
        }
    };
    Some((c, end + 2))
}

/// 换掉常见的 HTML 字符实体和数字实体。
pub(crate) fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest.find(';').filter(|&e| e <= 10);
        let decoded = end.and_then(|e| {
            let name = &rest[1..e];
            let c = match name.strip_prefix('#') {
                None => named_entity(name)?,
                Some(number) => {
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => number.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((c, e))
        });
        match decoded {
            Some((c, e)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn has_flag(tag: &str, name: &str) -> bool {
    tag.split(|c: char| c.is_whitespace() || c == '/')
        .skip(1)
        .any(|word| word.eq_ignore_ascii_case(name))
}

pub(crate) fn tag_colors(tag: &str, allow_color_attr: bool) -> (Option<[u8; 4]>, Option<[u8; 4]>) {
    let (mut fg, mut bg) = (None, None);
    if let Some(style) = attribute(tag, "style") {
        for decl in style.split(';') {
            let Some((key, value)) = decl.split_once(':') else {
                continue;
            };
            let value = value.trim();
            let value = value
                .len()
                .checked_sub("!important".len())
                .filter(|&i| {
                    value.is_char_boundary(i) && value[i..].eq_ignore_ascii_case("!important")
                })
                .map_or(value, |i| value[..i].trim_end());
            match key.trim().to_ascii_lowercase().as_str() {
                "color" => fg = css_color(value).or(fg),
                "background-color" | "background" => bg = css_color(value).or(bg),
                _ => {}
            }
        }
    }
    if allow_color_attr
        && fg.is_none()
        && let Some(raw) = attribute(tag, "color")
    {
        let value = raw.trim();
        fg = css_color(value).or_else(|| {
            (value.len() == 6 && value.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| css_color(&format!("#{value}")))
                .flatten()
        });
    }
    (fg, bg)
}

fn css_size(style: &str) -> (Option<HLength>, Option<HLength>, Option<u32>) {
    let mut out = (None, None, None);
    for decl in style.split(';') {
        let Some((key, value)) = decl.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "width" => out.0 = length(value),
            "height" => out.1 = length(value),
            "zoom" => {
                let percent = match value.strip_suffix('%') {
                    Some(p) => p.trim().parse::<f32>().ok(),
                    None => value.parse::<f32>().ok().map(|z| z * 100.0),
                };
                out.2 = percent.filter(|p| *p > 0.0).map(|p| p.round() as u32);
            }
            _ => {}
        }
    }
    out
}

/// HTML 的宽度/高度属性：像素或百分比。
pub(crate) fn length(value: &str) -> Option<HLength> {
    let value = value.trim();
    if let Some(percent) = value.strip_suffix('%') {
        let percent: f32 = percent.trim().parse().ok()?;
        return (percent > 0.0)
            .then(|| HLength::Percent((percent.min(100.0) * 100.0).round() as u32));
    }
    pixels(value).map(HLength::Px)
}

/// HTML 中写明的尺寸上限（逻辑像素）。
pub(crate) const MAX_PIXELS: f32 = 16_384.0;

pub(crate) fn pixels(value: &str) -> Option<u32> {
    let px: f32 = value
        .trim()
        .trim_end_matches("px")
        .trim()
        .parse()
        .ok()?;
    (px >= 1.0).then(|| px.min(MAX_PIXELS).round() as u32)
}

/// Parse a small CSS color subset: `#rgb[a]`, `#rrggbb[aa]`, `rgb()/rgba()`
/// and common named colors. Returns RGBA bytes.
pub(crate) fn css_color(value: &str) -> Option<[u8; 4]> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let lower = value.to_ascii_lowercase();
    if let Some(hex) = lower.strip_prefix('#') {
        let digits: Vec<u8> = hex
            .bytes()
            .map(|b| (b as char).to_digit(16).map(|d| d as u8))
            .collect::<Option<Vec<_>>>()?;
        return match digits.len() {
            3 => Some([
                digits[0] * 17,
                digits[1] * 17,
                digits[2] * 17,
                255,
            ]),
            4 => Some([
                digits[0] * 17,
                digits[1] * 17,
                digits[2] * 17,
                digits[3] * 17,
            ]),
            6 => Some([
                digits[0] * 16 + digits[1],
                digits[2] * 16 + digits[3],
                digits[4] * 16 + digits[5],
                255,
            ]),
            8 => Some([
                digits[0] * 16 + digits[1],
                digits[2] * 16 + digits[3],
                digits[4] * 16 + digits[5],
                digits[6] * 16 + digits[7],
            ]),
            _ => None,
        };
    }
    if let Some(args) = lower
        .strip_prefix("rgb(")
        .or_else(|| lower.strip_prefix("rgba("))
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<&str> = args
            .split(|c: char| c == ',' || c == '/' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .collect();
        if parts.len() < 3 {
            return None;
        }
        let channel = |s: &str| -> Option<u8> {
            if let Some(p) = s.trim().strip_suffix('%') {
                p.trim()
                    .parse::<f32>()
                    .ok()
                    .map(|v| (v.clamp(0.0, 100.0) * 2.55).round() as u8)
            } else {
                s.trim().parse::<f32>().ok().map(|v| v.clamp(0.0, 255.0).round() as u8)
            }
        };
        let r = channel(parts[0])?;
        let g = channel(parts[1])?;
        let b = channel(parts[2])?;
        let a = parts.get(3).and_then(|s| {
            if let Some(p) = s.trim().strip_suffix('%') {
                p.trim()
                    .parse::<f32>()
                    .ok()
                    .map(|v| (v.clamp(0.0, 100.0) * 2.55).round() as u8)
            } else {
                s.trim()
                    .parse::<f32>()
                    .ok()
                    .map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
            }
        });
        return Some([r, g, b, a.unwrap_or(255)]);
    }
    let named = match lower.as_str() {
        "black" => [0, 0, 0, 255],
        "white" => [255, 255, 255, 255],
        "red" => [255, 0, 0, 255],
        "green" => [0, 128, 0, 255],
        "blue" => [0, 0, 255, 255],
        "yellow" => [255, 255, 0, 255],
        "orange" => [255, 165, 0, 255],
        "purple" => [128, 0, 128, 255],
        "gray" | "grey" => [128, 128, 128, 255],
        "silver" => [192, 192, 192, 255],
        "maroon" => [128, 0, 0, 255],
        "navy" => [0, 0, 128, 255],
        "teal" => [0, 128, 128, 255],
        "aqua" | "cyan" => [0, 255, 255, 255],
        "fuchsia" | "magenta" => [255, 0, 255, 255],
        "lime" => [0, 255, 0, 255],
        "olive" => [128, 128, 0, 255],
        "pink" => [255, 192, 203, 255],
        "brown" => [165, 42, 42, 255],
        "gold" => [255, 215, 0, 255],
        "violet" => [238, 130, 238, 255],
        "indigo" => [75, 0, 130, 255],
        "transparent" => [0, 0, 0, 0],
        _ => return None,
    };
    Some(named)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(s: &str) -> HtmlDoc {
        parse(s)
    }

    #[test]
    fn parses_centered_icon_block() {
        let doc = parse_str(
            "<p align=\"center\">\n  <img src=\"assets/icon.png\" width=\"88\" alt=\"DeepTerm\" />\n</p>",
        );
        assert_eq!(doc.blocks.len(), 1);
        let HBlock::Paragraph { align, inlines, .. } = &doc.blocks[0] else {
            panic!("expected paragraph: {:?}", doc.blocks);
        };
        assert_eq!(*align, Align::Center);
        assert_eq!(inlines.len(), 1);
        let HInline::Image(img) = &inlines[0] else {
            panic!("expected image");
        };
        assert_eq!(img.url, "assets/icon.png");
        assert_eq!(img.alt, "DeepTerm");
        assert_eq!(img.width, Some(HLength::Px(88)));
        assert_eq!(img.link, None);
    }

    #[test]
    fn parses_heading_and_inline_styles() {
        let doc = parse_str("<h1 align=\"center\">DeepTerm</h1>");
        assert_eq!(doc.blocks.len(), 1);
        let HBlock::Heading {
            level,
            align,
            inlines,
            ..
        } = &doc.blocks[0]
        else {
            panic!("expected heading");
        };
        assert_eq!(*level, 1);
        assert_eq!(*align, Align::Center);
        assert_eq!(plain_text(inlines), "DeepTerm");
        assert_eq!(doc.headings, vec![(0, 1, "DeepTerm".to_string())]);

        let doc = parse_str(
            "<p align=\"center\">\n  <strong>A &amp; B</strong><br />\n  终端 C\n</p>",
        );
        let HBlock::Paragraph { inlines, .. } = &doc.blocks[0] else {
            panic!("expected paragraph");
        };
        assert_eq!(inlines.len(), 3);
        assert!(matches!(
            &inlines[0],
            HInline::Text { text, style, .. } if text == "A & B" && style.strong
        ));
        assert_eq!(inlines[1], HInline::Break);
        assert!(matches!(&inlines[2], HInline::Text { text, .. } if text == "终端 C"));
    }

    #[test]
    fn parses_link_wrapped_badge_and_multi_images() {
        let doc = parse_str(
            "<p align=\"center\">\n  <a href=\"https://example.com/ci\">\n    <img src=\"https://example.com/badge.svg\" alt=\"CI\" />\n  </a>\n  <img src=\"https://example.com/rust.svg\" alt=\"Rust\" />\n</p>",
        );
        let HBlock::Paragraph { inlines, .. } = &doc.blocks[0] else {
            panic!("expected paragraph");
        };
        let HInline::Image(first) = &inlines[0] else {
            panic!("expected first image: {inlines:?}");
        };
        assert_eq!(first.link.as_deref(), Some("https://example.com/ci"));
        let HInline::Image(second) = &inlines[1] else {
            panic!("expected second image: {inlines:?}");
        };
        assert_eq!(second.link, None);
        assert_eq!(second.alt, "Rust");
    }

    #[test]
    fn parses_details_and_anchors() {
        let doc = parse_str(
            "<details open>\n<summary>Title</summary>\n<p>Body</p>\n</details>\n<a id=\"intro\"></a>",
        );
        assert!(matches!(
            &doc.blocks[0],
            HBlock::Details { open: true, summary, blocks, .. }
                if plain_text(summary) == "Title" && blocks.len() == 1
        ));
        assert_eq!(doc.anchors, vec![("intro".to_string(), 4)]);
    }

    #[test]
    fn strips_comments_keeps_unknown_text_and_raw_script() {
        let doc = parse_str("<!-- hidden --><foo>bar</foo><script>alert(1)</script>");
        assert_eq!(doc.blocks.len(), 2);
        let HBlock::Paragraph { inlines, .. } = &doc.blocks[0] else {
            panic!("expected paragraph");
        };
        assert_eq!(plain_text(inlines), "bar");
        assert!(matches!(&doc.blocks[1], HBlock::Raw { tag: "script", text } if text.contains("alert(1)")));
    }

    #[test]
    fn decodes_entities_and_parses_sizes() {
        assert_eq!(decode_entities("a &amp; b &#x41; &#66; &nbsp;"), "a & b A B \u{a0}");
        assert_eq!(length("88"), Some(HLength::Px(88)));
        assert_eq!(length("100%"), Some(HLength::Percent(10_000)));
        assert_eq!(pixels("120px"), Some(120));
        assert_eq!(pixels("0"), None);
        assert_eq!(css_color("#ff0000"), Some([255, 0, 0, 255]));
        assert_eq!(css_color("rgb(0, 128, 255)"), Some([0, 128, 255, 255]));
        assert_eq!(css_color("red"), Some([255, 0, 0, 255]));
    }

    #[test]
    fn parses_span_colors_and_unknown_tags() {
        let doc = parse_str("<p><span style=\"color: #123456; background-color: #abcdef\">hi</span></p>");
        let HBlock::Paragraph { inlines, .. } = &doc.blocks[0] else {
            panic!("expected paragraph");
        };
        assert!(matches!(
            &inlines[0],
            HInline::Text { text, style, .. }
                if text == "hi"
                    && style.fg == Some([0x12, 0x34, 0x56, 255])
                    && style.bg == Some([0xab, 0xcd, 0xef, 255])
        ));
    }
}
