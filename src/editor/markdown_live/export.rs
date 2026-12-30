//! Markdown export (HTML / PDF), plain-text / HTML clipboard formatting,
//! and Typora-style document statistics.

use std::path::{Path, PathBuf};

use pulldown_cmark::{Event, Options, Parser, TagEnd, html};

/// Detailed document statistics displayed in the status bar popover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DocumentStats {
    /// CJK ideographs + Latin/numeric words.
    pub words: usize,
    /// Total Unicode scalar values (excluding `\r`).
    pub chars_with_spaces: usize,
    /// Non-whitespace Unicode scalar values.
    pub chars_without_spaces: usize,
    /// Non-empty paragraph blocks separated by blank lines.
    pub paragraphs: usize,
    /// Line count (`>= 1` for non-empty documents).
    pub lines: usize,
    /// Estimated reading time in minutes (at ~300 words/min, min 1 when non-empty).
    pub reading_minutes: usize,
}

/// Compute Typora-style word/character/paragraph/reading-time statistics.
pub fn compute_stats(markdown: &str) -> DocumentStats {
    if markdown.is_empty() {
        return DocumentStats::default();
    }
    let lines = markdown.split('\n').count();
    let mut chars_with_spaces = 0usize;
    let mut chars_without_spaces = 0usize;
    let mut words = 0usize;
    let mut in_latin_word = false;

    for ch in markdown.chars() {
        if ch == '\r' {
            continue;
        }
        chars_with_spaces += 1;
        if !ch.is_whitespace() {
            chars_without_spaces += 1;
        }
        if is_cjk(ch) {
            if in_latin_word {
                words += 1;
                in_latin_word = false;
            }
            words += 1;
        } else if ch.is_alphanumeric() || ch == '_' {
            in_latin_word = true;
        } else if in_latin_word {
            words += 1;
            in_latin_word = false;
        }
    }
    if in_latin_word {
        words += 1;
    }

    let mut paragraphs = 0usize;
    let mut in_para = false;
    for line in markdown.lines() {
        if line.trim().is_empty() {
            in_para = false;
        } else if !in_para {
            paragraphs += 1;
            in_para = true;
        }
    }

    let reading_minutes = if words == 0 {
        0
    } else {
        words.div_ceil(300)
    };

    DocumentStats {
        words,
        chars_with_spaces,
        chars_without_spaces,
        paragraphs,
        lines,
        reading_minutes,
    }
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
            | 0xF900..=0xFAFF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}

fn cmark_options() -> Options {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_FOOTNOTES);
    opts.insert(Options::ENABLE_HEADING_ATTRIBUTES);
    opts
}

/// Convert Markdown into a semantic HTML fragment (for "Copy as HTML").
pub fn markdown_to_html_fragment(markdown: &str) -> String {
    let parser = Parser::new_ext(markdown, cmark_options());
    let mut out = String::with_capacity(markdown.len() * 2);
    html::push_html(&mut out, parser);
    out
}

/// Strip Markdown syntax and return readable plain text (for "Copy as Plain Text").
pub fn markdown_to_plain_text(markdown: &str) -> String {
    let parser = Parser::new_ext(markdown, cmark_options());
    let mut out = String::with_capacity(markdown.len());
    for event in parser {
        match event {
            Event::Text(t) | Event::Code(t) => out.push_str(&t),
            Event::SoftBreak => out.push('\n'),
            Event::HardBreak => out.push('\n'),
            Event::Rule => {
                if !out.ends_with('\n') && !out.is_empty() {
                    out.push('\n');
                }
                out.push_str("---\n");
            }
            Event::TaskListMarker(checked) => {
                out.push_str(if checked { "[x] " } else { "[ ] " });
            }
            Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::Item
                | TagEnd::BlockQuote(_)
                | TagEnd::CodeBlock
                | TagEnd::TableRow,
            ) => {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            Event::End(TagEnd::TableCell) => {
                out.push('\t');
            }
            _ => {}
        }
    }
    out.trim_end_matches('\n').to_string()
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Render a standalone, print-ready HTML document with Typora/GitHub typography.
pub fn markdown_to_standalone_html(
    markdown: &str,
    title: &str,
    dark: bool,
    reading_width_px: f32,
) -> String {
    let body = markdown_to_html_fragment(markdown);
    let safe_title = escape_html(title);
    let width = reading_width_px.clamp(560.0, 1400.0).round() as u32;
    let (bg, fg, muted, border, code_bg, accent) = if dark {
        ("#1c1c1e", "#f2f2f7", "#98989d", "#3a3a3c", "#2c2c2e", "#0a84ff")
    } else {
        ("#ffffff", "#1d1d1f", "#6e6e73", "#d2d2d7", "#f5f5f7", "#0066cc")
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>{safe_title}</title>
<style>
  :root {{
    color-scheme: {scheme};
    --bg: {bg};
    --fg: {fg};
    --muted: {muted};
    --border: {border};
    --code-bg: {code_bg};
    --accent: {accent};
  }}
  * {{ box-sizing: border-box; }}
  body {{
    margin: 0;
    padding: 40px 24px 72px;
    background: var(--bg);
    color: var(--fg);
    font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "PingFang SC", "Helvetica Neue", sans-serif;
    font-size: 15px;
    line-height: 1.65;
  }}
  main {{
    max-width: {width}px;
    margin: 0 auto;
  }}
  h1, h2, h3, h4, h5, h6 {{
    font-weight: 600;
    line-height: 1.3;
    margin: 1.4em 0 0.6em;
  }}
  h1 {{ font-size: 2em; padding-bottom: 0.3em; border-bottom: 1px solid var(--border); }}
  h2 {{ font-size: 1.5em; padding-bottom: 0.25em; border-bottom: 1px solid var(--border); }}
  h3 {{ font-size: 1.25em; }}
  p {{ margin: 0.65em 0; }}
  a {{ color: var(--accent); text-decoration: none; }}
  a:hover {{ text-decoration: underline; }}
  code {{
    font-family: "SF Mono", Menlo, Monaco, Consolas, monospace;
    font-size: 0.88em;
    background: var(--code-bg);
    padding: 0.15em 0.35em;
    border-radius: 4px;
  }}
  pre {{
    background: var(--code-bg);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 14px 16px;
    overflow-x: auto;
    line-height: 1.55;
  }}
  pre code {{ background: none; padding: 0; border-radius: 0; }}
  blockquote {{
    margin: 0.8em 0;
    padding: 0.2em 1em;
    border-left: 3px solid var(--border);
    color: var(--muted);
  }}
  table {{
    border-collapse: collapse;
    width: 100%;
    margin: 1em 0;
  }}
  th, td {{
    border: 1px solid var(--border);
    padding: 6px 12px;
    text-align: left;
  }}
  th {{ background: var(--code-bg); font-weight: 600; }}
  img {{ max-width: 100%; height: auto; border-radius: 6px; }}
  hr {{ border: none; border-top: 1px solid var(--border); margin: 1.6em 0; }}
  ul, ol {{ padding-left: 1.6em; }}
  li {{ margin: 0.25em 0; }}
  @media print {{
    body {{ background: #ffffff; color: #000000; padding: 0; }}
    main {{ max-width: 100%; }}
    pre, blockquote, table {{ break-inside: avoid; }}
  }}
</style>
</head>
<body>
<main>
{body}
</main>
</body>
</html>
"#,
        scheme = if dark { "dark" } else { "light" },
    )
}

/// Outcome of a PDF export attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PdfExportOutcome {
    /// Native PDF written directly to the target path.
    WrittenPdf(PathBuf),
    /// No headless PDF renderer was available; wrote a print-ready HTML file
    /// and opened it in the system browser for Cmd+P -> Save as PDF.
    OpenedPrintHtml(PathBuf),
}

/// Export standalone HTML to PDF using an installed headless browser or
/// CLI converter, falling back to opening a print-ready HTML file.
pub fn export_pdf_from_html(html: &str, output_pdf: &Path) -> Result<PdfExportOutcome, String> {
    let tmp_html = std::env::temp_dir().join(format!(
        "deepterm-export-{}.html",
        std::process::id()
    ));
    std::fs::write(&tmp_html, html).map_err(|e| format!("写入临时 HTML 失败: {e}"))?;

    // 1. Try Chromium-family headless browsers on macOS / PATH.
    let browsers = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    ];
    let file_url = format!("file://{}", tmp_html.display());
    let out_arg = format!("--print-to-pdf={}", output_pdf.display());
    for bin in browsers {
        if !Path::new(bin).exists() {
            continue;
        }
        let status = std::process::Command::new(bin)
            .args([
                "--headless=new",
                "--disable-gpu",
                "--no-pdf-header-footer",
                &out_arg,
                &file_url,
            ])
            .status();
        if matches!(status, Ok(s) if s.success()) && output_pdf.exists() {
            let _ = std::fs::remove_file(&tmp_html);
            return Ok(PdfExportOutcome::WrittenPdf(output_pdf.to_path_buf()));
        }
    }

    // 2. Try `wkhtmltopdf` if available on PATH.
    if let Ok(status) = std::process::Command::new("wkhtmltopdf")
        .arg(&tmp_html)
        .arg(output_pdf)
        .status()
        && status.success()
        && output_pdf.exists()
    {
        let _ = std::fs::remove_file(&tmp_html);
        return Ok(PdfExportOutcome::WrittenPdf(output_pdf.to_path_buf()));
    }

    // 3. Fallback: write a sibling print-ready `.html` and open it in the
    // default browser so the user can Cmd+P -> Save as PDF.
    let fallback_html = output_pdf.with_extension("html");
    std::fs::write(&fallback_html, html)
        .map_err(|e| format!("写出打印 HTML 失败: {e}"))?;
    let _ = std::fs::remove_file(&tmp_html);
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg(&fallback_html)
            .spawn();
    }
    Ok(PdfExportOutcome::OpenedPrintHtml(fallback_html))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_counts_cjk_latin_paragraphs_and_reading_time() {
        let doc = "# 标题一\n\nHello world 你好世界\n\n第二段内容";
        let s = compute_stats(doc);
        // 标题一(3) + Hello(1) + world(1) + 你好世界(4) + 第二段内容(5) = 14
        assert_eq!(s.words, 14);
        assert_eq!(s.paragraphs, 3);
        assert_eq!(s.lines, 5);
        assert_eq!(s.reading_minutes, 1);
        assert!(s.chars_with_spaces > s.chars_without_spaces);
    }

    #[test]
    fn html_fragment_and_standalone_render_gfm() {
        let md = "# Title\n\n- [x] Done\n\n**bold** and `code`\n";
        let frag = markdown_to_html_fragment(md);
        assert!(frag.contains("<h1>Title</h1>"));
        assert!(frag.contains("<strong>bold</strong>"));
        assert!(frag.contains("<code>code</code>"));
        assert!(frag.contains("type=\"checkbox\""));

        let doc = markdown_to_standalone_html(md, "My <Doc>", false, 820.0);
        assert!(doc.contains("<title>My &lt;Doc&gt;</title>"));
        assert!(doc.contains("max-width: 820px;"));
        assert!(doc.contains("@media print"));
    }

    #[test]
    fn plain_text_strips_markdown_markers() {
        let md = "# Heading\n\n**Bold** *italic* [link](https://example.com) `code`\n";
        let plain = markdown_to_plain_text(md);
        assert_eq!(plain, "Heading\nBold italic link code");
    }
}
