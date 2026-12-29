//! Smart paste transformations for the live Markdown editor.
//!
//! Pure string functions; the view decides when to apply them (table-cell
//! pastes keep priority, image bytes/paths are handled before text paste).
//!
//! - Clipboard URL pasted over a single-line selection → `[selection](url)`.
//! - Clipboard image URL pasted on an empty line → `![](url)`.
//! - Tab-separated rows → GFM table (header = first row).
//!
//! Clipboard HTML isn't exposed by GPUI's `ClipboardItem` (only string /
//! image / external paths), so that branch is intentionally omitted.

/// Transform clipboard text for the given selection (if any) and cursor
/// line. Returns the text to insert (replacing the selection).
pub fn transform(clip: &str, selected: Option<&str>, cursor_line: &str) -> String {
    if let Some(sel) = selected
        && let Some(wrapped) = wrap_selection_link(sel, clip)
    {
        return wrapped;
    }
    if let Some(table) = tsv_to_table(clip) {
        return table;
    }
    if selected.is_none()
        && cursor_line.trim().is_empty()
        && let Some(url) = image_url(clip)
    {
        return format!("![]({url})");
    }
    clip.to_string()
}

/// Clip is a single http(s) URL (or `www.` shorthand): returns the normalized URL.
fn single_url(clip: &str) -> Option<String> {
    let t = clip.trim();
    if t.is_empty() || t.chars().any(char::is_whitespace) || t.contains('\n') {
        return None;
    }
    if t.starts_with("http://") || t.starts_with("https://") {
        Some(t.to_string())
    } else if t.starts_with("www.") && t.len() > 4 {
        Some(format!("https://{t}"))
    } else {
        None
    }
}

/// Selected single-line text + clipboard URL → `[selected](url)`.
pub fn wrap_selection_link(selected: &str, clip: &str) -> Option<String> {
    if selected.is_empty() || selected.trim().is_empty() || selected.contains('\n') {
        return None;
    }
    let url = single_url(clip)?;
    Some(format!("[{selected}]({url})"))
}

/// Clipboard image URL for empty-line paste (`![](url)`).
pub fn image_url(clip: &str) -> Option<String> {
    let url = single_url(clip)?;
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(&url)
        .to_ascii_lowercase();
    let is_image = [
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".bmp", ".ico",
    ]
    .iter()
    .any(|ext| path.ends_with(ext));
    is_image.then_some(url)
}

/// Convert tab-separated clipboard text to a GFM table. `None` when the text
/// has no tabs / fewer than two columns.
pub fn tsv_to_table(clip: &str) -> Option<String> {
    let text = clip.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<&str> = text.split('\n').collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() || !lines.iter().any(|l| l.contains('\t')) {
        return None;
    }
    let mut rows: Vec<Vec<String>> = lines
        .iter()
        .map(|line| line.split('\t').map(|c| c.trim().to_string()).collect())
        .collect();
    let mut cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    while cols > 1
        && rows
            .iter()
            .all(|r| r.get(cols - 1).is_none_or(|c| c.is_empty()))
    {
        cols -= 1;
    }
    if cols < 2 {
        return None;
    }
    for row in &mut rows {
        row.resize(cols, String::new());
    }
    let cell = |s: &str| s.replace('|', "\\|").replace('\n', "<br>");
    let mut out = String::new();
    let push_row = |out: &mut String, row: &[String]| {
        out.push('|');
        for c in row {
            out.push(' ');
            out.push_str(&cell(c));
            out.push_str(" |");
        }
        out.push('\n');
    };
    push_row(&mut out, &rows[0]);
    out.push('|');
    for _ in 0..cols {
        out.push_str(" --- |");
    }
    out.push('\n');
    for row in &rows[1..] {
        push_row(&mut out, row);
    }
    Some(out.trim_end_matches('\n').to_string())
}

/// Read HTML from the macOS system clipboard (`public.html`), if present.
///
/// GPUI's `ClipboardItem` only exposes plain string / image / file paths, so on
/// macOS we query `the clipboard as «class HTML»` and decode its hex payload.
#[cfg(target_os = "macos")]
pub fn read_clipboard_html() -> Option<String> {
    let output = std::process::Command::new("osascript")
        .args(["-e", "the clipboard as «class HTML»"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8(output.stdout).ok()?;
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("«data HTML")
        .and_then(|s| s.strip_suffix('»'))?;
    if hex.len() < 2 || hex.len() % 2 != 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    let raw_bytes = hex.as_bytes();
    for pair in raw_bytes.chunks_exact(2) {
        let hi = hex_val(pair[0])?;
        let lo = hex_val(pair[1])?;
        bytes.push((hi << 4) | lo);
    }
    String::from_utf8(bytes).ok()
}

#[cfg(not(target_os = "macos"))]
pub fn read_clipboard_html() -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Convert rich clipboard HTML into clean Markdown when the HTML contains
/// meaningful structural or inline formatting tags.
pub fn html_to_markdown(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let has_rich = [
        "<h1", "<h2", "<h3", "<h4", "<h5", "<h6", "<strong", "<b>", "<b ", "<em", "<i>", "<i ",
        "<del", "<s>", "<a ", "<ul", "<ol", "<blockquote", "<pre", "<code", "<table", "<img",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if !has_rich {
        return None;
    }

    let cleaned = strip_tag_block(
        &strip_tag_block(&strip_tag_block(html, "head"), "style"),
        "script",
    );

    let mut out = String::with_capacity(cleaned.len());
    let mut i = 0usize;
    let bytes = cleaned.as_bytes();
    let mut in_pre = false;
    let mut in_code = false;
    let mut in_blockquote = false;
    let mut list_stack: Vec<Option<usize>> = Vec::new();
    let mut link_href_stack: Vec<String> = Vec::new();
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut in_table = false;
    let mut cur_row: Vec<String> = Vec::new();
    let mut cur_cell: Option<String> = None;

    let push_text =
        |s: &str, out: &mut String, in_table: bool, cur_cell: &mut Option<String>| {
            if in_table {
                if let Some(cell) = cur_cell.as_mut() {
                    cell.push_str(s);
                }
            } else {
                out.push_str(s);
            }
        };

    while i < bytes.len() {
        if bytes[i] == b'<' {
            if cleaned[i..].starts_with("<!--") {
                if let Some(end) = cleaned[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                }
                break;
            }
            let Some(rel_end) = cleaned[i + 1..].find('>') else {
                break;
            };
            let tag_raw = &cleaned[i + 1..i + 1 + rel_end];
            i += rel_end + 2;

            let trimmed = tag_raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('?') {
                continue;
            }
            let closing = trimmed.starts_with('/');
            let body = if closing {
                trimmed[1..].trim()
            } else {
                trimmed.trim_end_matches('/').trim()
            };
            let name_end = body
                .find(|c: char| c.is_whitespace() || c == '/')
                .unwrap_or(body.len());
            let name = body[..name_end].to_ascii_lowercase();
            let attrs = &body[name_end..];

            match (name.as_str(), closing) {
                ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", false) => {
                    ensure_blank_line(&mut out);
                    let lvl = name.as_bytes()[1] - b'0';
                    for _ in 0..lvl {
                        out.push('#');
                    }
                    out.push(' ');
                }
                ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", true) => {
                    ensure_newline(&mut out);
                    out.push('\n');
                }
                ("p" | "div", false) => {
                    if !in_table && !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                ("p" | "div", true) => {
                    if !in_table && !out.is_empty() && !out.ends_with("\n\n") {
                        ensure_newline(&mut out);
                        if name == "p" {
                            out.push('\n');
                        }
                    }
                }
                ("br", _) => {
                    if in_table {
                        push_text("<br>", &mut out, in_table, &mut cur_cell);
                    } else {
                        out.push('\n');
                    }
                }
                ("hr", _) => {
                    ensure_blank_line(&mut out);
                    out.push_str("---\n\n");
                }
                ("strong" | "b", _) => {
                    push_text("**", &mut out, in_table, &mut cur_cell);
                }
                ("em" | "i", _) => {
                    push_text("*", &mut out, in_table, &mut cur_cell);
                }
                ("del" | "s" | "strike", _) => {
                    push_text("~~", &mut out, in_table, &mut cur_cell);
                }
                ("pre", false) => {
                    ensure_blank_line(&mut out);
                    out.push_str("```\n");
                    in_pre = true;
                }
                ("pre", true) => {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str("```\n\n");
                    in_pre = false;
                }
                ("code", false) => {
                    if !in_pre {
                        push_text("`", &mut out, in_table, &mut cur_cell);
                        in_code = true;
                    }
                }
                ("code", true) => {
                    if !in_pre && in_code {
                        push_text("`", &mut out, in_table, &mut cur_cell);
                        in_code = false;
                    }
                }
                ("a", false) => {
                    let href = extract_html_attr(attrs, "href").unwrap_or_default();
                    link_href_stack.push(href);
                    push_text("[", &mut out, in_table, &mut cur_cell);
                }
                ("a", true) => {
                    let href = link_href_stack.pop().unwrap_or_default();
                    if href.is_empty() {
                        push_text("]", &mut out, in_table, &mut cur_cell);
                    } else {
                        push_text(&format!("]({href})"), &mut out, in_table, &mut cur_cell);
                    }
                }
                ("img", false) => {
                    if let Some(src) = extract_html_attr(attrs, "src") {
                        let alt = extract_html_attr(attrs, "alt").unwrap_or_default();
                        push_text(&format!("![{alt}]({src})"), &mut out, in_table, &mut cur_cell);
                    }
                }
                ("blockquote", false) => {
                    ensure_blank_line(&mut out);
                    in_blockquote = true;
                    out.push_str("> ");
                }
                ("blockquote", true) => {
                    in_blockquote = false;
                    ensure_newline(&mut out);
                    out.push('\n');
                }
                ("ul", false) => {
                    if list_stack.is_empty() {
                        ensure_newline(&mut out);
                    }
                    list_stack.push(None);
                }
                ("ol", false) => {
                    if list_stack.is_empty() {
                        ensure_newline(&mut out);
                    }
                    list_stack.push(Some(1));
                }
                ("ul" | "ol", true) => {
                    list_stack.pop();
                    if list_stack.is_empty() {
                        ensure_newline(&mut out);
                        out.push('\n');
                    }
                }
                ("li", false) => {
                    ensure_newline(&mut out);
                    let depth = list_stack.len().saturating_sub(1);
                    for _ in 0..depth {
                        out.push_str("  ");
                    }
                    match list_stack.last_mut() {
                        Some(Some(n)) => {
                            out.push_str(&format!("{}. ", *n));
                            *n += 1;
                        }
                        _ => out.push_str("- "),
                    }
                }
                ("li", true) => {
                    ensure_newline(&mut out);
                }
                ("table", false) => {
                    ensure_blank_line(&mut out);
                    in_table = true;
                    table_rows.clear();
                    cur_row.clear();
                    cur_cell = None;
                }
                ("tr", false) => {
                    if in_table {
                        cur_row.clear();
                    }
                }
                ("th" | "td", false) => {
                    if in_table {
                        cur_cell = Some(String::new());
                    }
                }
                ("th" | "td", true) => {
                    if in_table && let Some(cell) = cur_cell.take() {
                        cur_row.push(cell.trim().replace('|', "\\|"));
                    }
                }
                ("tr", true) => {
                    if in_table && !cur_row.is_empty() {
                        table_rows.push(std::mem::take(&mut cur_row));
                    }
                }
                ("table", true) => {
                    if in_table {
                        in_table = false;
                        if let Some(cols) = table_rows.iter().map(Vec::len).max()
                            && cols > 0
                        {
                            for (ri, mut row) in table_rows.drain(..).enumerate() {
                                row.resize(cols, String::new());
                                out.push('|');
                                for c in &row {
                                    out.push(' ');
                                    out.push_str(c);
                                    out.push_str(" |");
                                }
                                out.push('\n');
                                if ri == 0 {
                                    out.push('|');
                                    for _ in 0..cols {
                                        out.push_str(" --- |");
                                    }
                                    out.push('\n');
                                }
                            }
                            out.push('\n');
                        }
                    }
                }
                _ => {}
            }
        } else {
            let next_tag = cleaned[i..].find('<').map(|p| i + p).unwrap_or(bytes.len());
            let decoded = decode_html_entities(&cleaned[i..next_tag]);
            i = next_tag;
            if in_pre {
                out.push_str(&decoded);
            } else {
                let mut collapsed = String::with_capacity(decoded.len());
                let mut prev_ws = false;
                for ch in decoded.chars() {
                    if ch.is_whitespace() {
                        if !prev_ws {
                            collapsed.push(' ');
                            prev_ws = true;
                        }
                    } else {
                        collapsed.push(ch);
                        prev_ws = false;
                    }
                }
                let text = if out.is_empty() || out.ends_with('\n') || out.ends_with("> ") {
                    collapsed.trim_start()
                } else {
                    collapsed.as_str()
                };
                if !text.is_empty() {
                    if in_blockquote && out.ends_with('\n') {
                        out.push_str("> ");
                    }
                    push_text(text, &mut out, in_table, &mut cur_cell);
                }
            }
        }
    }

    let result = out.trim().to_string();
    (!result.is_empty()).then_some(result)
}

fn ensure_newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn ensure_blank_line(out: &mut String) {
    if out.is_empty() {
        return;
    }
    if !out.ends_with('\n') {
        out.push_str("\n\n");
    } else if !out.ends_with("\n\n") {
        out.push('\n');
    }
}

fn strip_tag_block(html: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut result = html.to_string();
    loop {
        let lower = result.to_ascii_lowercase();
        let Some(start) = lower.find(&open) else {
            break;
        };
        if let Some(rel_end) = lower[start..].find(&close) {
            result.replace_range(start..start + rel_end + close.len(), "");
        } else {
            break;
        }
    }
    result
}

fn extract_html_attr(attrs: &str, key: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let needle = format!("{key}=");
    let pos = lower.find(&needle)?;
    let rest = attrs[pos + needle.len()..].trim_start();
    if let Some(q) = rest.chars().next().filter(|&c| c == '"' || c == '\'') {
        let inner = &rest[1..];
        let end = inner.find(q)?;
        Some(decode_html_entities(&inner[..end]))
    } else {
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '>')
            .unwrap_or(rest.len());
        Some(decode_html_entities(&rest[..end]))
    }
}

fn decode_html_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_over_url_becomes_markdown_link() {
        assert_eq!(
            wrap_selection_link("DeepTerm", "https://github.com/cherryicake/deepterm"),
            Some("[DeepTerm](https://github.com/cherryicake/deepterm)".into())
        );
        assert_eq!(
            wrap_selection_link("site", "https://example.com\n"),
            Some("[site](https://example.com)".into())
        );
        assert_eq!(
            wrap_selection_link("x", "www.example.com"),
            Some("[x](https://www.example.com)".into())
        );
        // Non-URL clipboard / multiline selection are not wrapped.
        assert_eq!(wrap_selection_link("x", "plain text"), None);
        assert_eq!(wrap_selection_link("a\nb", "https://x.dev"), None);
    }

    #[test]
    fn image_url_on_empty_line_inserts_image() {
        let clip = "https://example.com/a.png?raw=1";
        assert_eq!(
            transform(clip, None, "   "),
            "![](https://example.com/a.png?raw=1)"
        );
        assert_eq!(transform(clip, None, "existing"), clip);
        assert_eq!(
            transform("https://example.com/page.html", None, ""),
            "https://example.com/page.html"
        );
    }

    #[test]
    fn tsv_becomes_gfm_table() {
        let tsv = "Name\tAge\nAlice\t30\nBob\t25\n";
        assert_eq!(
            tsv_to_table(tsv).as_deref(),
            Some("| Name | Age |\n| --- | --- |\n| Alice | 30 |\n| Bob | 25 |")
        );
        // Pipes are escaped; ragged rows padded; trailing empty columns pruned.
        assert_eq!(
            tsv_to_table("a|b\tc\t\n1\t\n").as_deref(),
            Some("| a\\|b | c |\n| --- | --- |\n| 1 |  |")
        );
        assert_eq!(tsv_to_table("plain lines\nno tabs"), None);
        assert_eq!(
            tsv_to_table("a\tb"),
            Some("| a | b |\n| --- | --- |".into())
        );
    }

    #[test]
    fn html_to_markdown_converts_headings_inline_lists_and_tables() {
        let html = "<h2>Title</h2><p>Hello <strong>world</strong> and <a href=\"https://x.dev\">link</a>.</p><ul><li>One</li><li>Two</li></ul>";
        let md = html_to_markdown(html).expect("should convert rich html");
        assert!(md.contains("## Title"));
        assert!(md.contains("**world**"));
        assert!(md.contains("[link](https://x.dev)"));
        assert!(md.contains("- One\n- Two"));

        let table_html = "<table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>";
        let table_md = html_to_markdown(table_html).expect("should convert html table");
        assert_eq!(table_md, "| A | B |\n| --- | --- |\n| 1 | 2 |");

        // Plain span without rich tags returns None so normal text paste runs.
        assert_eq!(html_to_markdown("<span>just plain text</span>"), None);
    }
}
