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
}
