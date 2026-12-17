//! Image resize source rewriting for the live Markdown editor.
//!
//! Pure text transforms (modeled after Winc `markdown/resize.rs`):
//! - markdown image-only lines → `<img>` tags with a written width;
//! - existing `<img>` tags → rewrite/remove `width` / `height` attributes
//!   (and size declarations in `style`), preserving every other attribute.

use std::ops::Range;

/// Width written into an `<img>` tag (`Percent` = basis points, so 100% = 10_000).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Width {
    Px(u32),
    /// Percentage as basis points (`25%` = 2500).
    Percent(u32),
}

impl Width {
    pub fn attr_value(self) -> String {
        match self {
            Width::Px(px) => px.to_string(),
            Width::Percent(bp) => {
                let pct = bp as f32 / 100.0;
                if (pct.fract()).abs() < 0.001 {
                    format!("{}%", pct.round() as u32)
                } else {
                    format!("{pct}%")
                }
            }
        }
    }
}

/// Escape text for a double-quoted HTML attribute.
pub fn html_attr(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Build an `<img src=… alt=… width=…>` tag.
pub fn img_tag(src: &str, alt: &str, width: Option<Width>) -> String {
    let mut out = format!(
        "<img src=\"{}\" alt=\"{}\"",
        html_attr(src),
        html_attr(alt)
    );
    if let Some(w) = width {
        out.push_str(&format!(" width=\"{}\"", w.attr_value()));
    }
    out.push('>');
    out
}

/// Rewrite an `<img ...>` tag (raw slice including `<img` and the closing `>` /
/// `/>`). `width = None` removes written sizes (width/height attrs + CSS size
/// declarations). Returns `None` if `raw` is not an `<img>` tag or unchanged.
pub fn resize_html_img_tag(raw: &str, width: Option<Width>) -> Option<String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("<img") {
        return None;
    }
    let next = lower[4..].chars().next();
    if !next.is_some_and(|c| c.is_whitespace() || c == '/' || c == '>') {
        return None;
    }
    let close_start = trimmed.rfind('>')?;
    let inner_end = close_start;
    let self_closing = trimmed[..inner_end].trim_end().ends_with('/');
    let inner = trimmed[4..inner_end].trim_end_matches('/');
    let close = if self_closing { " />" } else { ">" };
    let mut kept = String::new();
    for attr in attributes(inner) {
        let name = attr.name.to_ascii_lowercase();
        match name.as_str() {
            "width" | "height" => continue,
            "style" => {
                let style = without_css_size(attr.value.as_deref().unwrap_or_default());
                if !style.is_empty() {
                    kept.push_str(" style=\"");
                    kept.push_str(&html_attr(&style));
                    kept.push('"');
                }
                continue;
            }
            _ => {}
        }
        kept.push(' ');
        kept.push_str(attr.raw.trim());
    }
    let mut out = format!("<img{kept}");
    if let Some(w) = width {
        out.push_str(&format!(" width=\"{}\"", w.attr_value()));
    }
    out.push_str(close);
    (out != trimmed).then_some(out)
}

struct Attribute<'a> {
    raw: &'a str,
    name: &'a str,
    value: Option<String>,
}

fn attributes(inner: &str) -> Vec<Attribute<'_>> {
    let bytes = inner.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && !b"=/>".contains(&bytes[i]) {
            i += 1;
        }
        let name = &inner[name_start..i];
        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        let mut value = None;
        if bytes.get(j) == Some(&b'=') {
            j += 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let (v, end) = match bytes.get(j) {
                Some(&q @ (b'"' | b'\'')) => {
                    let end = inner[j + 1..]
                        .find(q as char)
                        .map_or(inner.len(), |k| j + 1 + k);
                    (&inner[j + 1..end], (end + 1).min(inner.len()))
                }
                _ => {
                    let end = inner[j..]
                        .find(|c: char| c.is_whitespace())
                        .map_or(inner.len(), |k| j + k);
                    (&inner[j..end], end)
                }
            };
            value = Some(v.to_owned());
            i = end;
        }
        if name.is_empty() {
            i = i.max(start + 1);
            continue;
        }
        out.push(Attribute {
            raw: &inner[start..i],
            name,
            value,
        });
    }
    out
}

fn without_css_size(style: &str) -> String {
    style
        .split(';')
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .filter(|d| {
            let name = d
                .split(':')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            !matches!(name.as_str(), "width" | "height" | "zoom")
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Replace a byte range within `line` with `new_tag`; `None` when the range is
/// invalid / not on UTF-8 boundaries.
pub fn replace_range(line: &str, range: Range<usize>, new_tag: &str) -> Option<String> {
    if range.start > range.end
        || range.end > line.len()
        || !line.is_char_boundary(range.start)
        || !line.is_char_boundary(range.end)
    {
        return None;
    }
    let mut out = String::with_capacity(line.len() + new_tag.len());
    out.push_str(&line[..range.start]);
    out.push_str(new_tag);
    out.push_str(&line[range.end..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_img_tag_and_escapes_attrs() {
        assert_eq!(
            img_tag("a b.png", "x & \"y\"", Some(Width::Px(320))),
            "<img src=\"a b.png\" alt=\"x &amp; &quot;y&quot;\" width=\"320\">"
        );
        assert_eq!(
            Width::Percent(10_000).attr_value(),
            "100%"
        );
        assert_eq!(Width::Percent(2500).attr_value(), "25%");
    }

    #[test]
    fn rewrites_html_img_tag_width_and_removes_size() {
        let raw = "<img src=\"a.png\" alt=\"A\" width=\"88\" />";
        assert_eq!(
            resize_html_img_tag(raw, Some(Width::Px(120))).as_deref(),
            Some("<img src=\"a.png\" alt=\"A\" width=\"120\" />")
        );
        assert_eq!(
            resize_html_img_tag(raw, None).as_deref(),
            Some("<img src=\"a.png\" alt=\"A\" />")
        );
        let with_style = "<img src=\"a.png\" style=\"width: 50%; height: 20px; border-radius: 4px\" height=\"10\">";
        assert_eq!(
            resize_html_img_tag(with_style, Some(Width::Percent(5000))).as_deref(),
            Some("<img src=\"a.png\" style=\"border-radius: 4px\" width=\"50%\">")
        );
        assert_eq!(resize_html_img_tag("<div>x</div>", None), None);
    }

    #[test]
    fn replace_range_checks_boundaries() {
        assert_eq!(
            replace_range("ab<img src=\"x\">cd", 2..15, "Z").as_deref(),
            Some("abZcd")
        );
        assert_eq!(replace_range("abc", 2..9, "Z"), None);
    }
}
