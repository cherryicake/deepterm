//! Link / image destination completion for the live Markdown editor.
//!
//! Pure logic: given the current line and caret, detect an unclosed `](...`
//! destination (`#` switches to heading-anchor mode), enumerate matching
//! document-relative files (images only for `![...](`) or headings, and
//! compute the replacement. The view owns rendering/keyboard/menu state.
//! Modeled after Winc `app/preview/markdown/suggest.rs` (adapted to the
//! single-buffer live editor).

use std::path::{Path, PathBuf};

use crate::editor::image_viewer::is_image_file;
use crate::editor::markdown_live::links::Slugger;

/// Max rows listed in the completion bar.
pub const MAX_ROWS: usize = 8;
/// Safety cap for directory walking.
const MAX_FILES: usize = 4000;
const MAX_DEPTH: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestMode {
    /// `[text](query` — any file.
    Link,
    /// `![alt](query` — image files only.
    Image,
    /// `[text](#query` — heading anchors.
    Anchor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestContext {
    pub mode: SuggestMode,
    /// Query text after `](` (or after `#` in anchor mode).
    pub query: String,
    /// Char-column range on the line to replace when accepting a suggestion.
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// Main label shown in the list.
    pub label: String,
    /// Secondary right-aligned hint (slug / kind).
    pub detail: String,
    /// Text replacing [`SuggestContext::start..end`].
    pub insert: String,
}

/// Detect an unclosed `](` before `cursor_col` (char columns).
pub fn context(line: &str, cursor_col: usize) -> Option<SuggestContext> {
    let chars: Vec<char> = line.chars().collect();
    let cursor = cursor_col.min(chars.len());
    if cursor < 2 {
        return None;
    }
    // Last `](` ending before the caret.
    let mut open = None;
    for i in (0..cursor - 1).rev() {
        if chars[i] == ']' && chars[i + 1] == '(' {
            open = Some(i);
            break;
        }
    }
    let close_bracket = open?;
    let start = close_bracket + 2;
    // Already closed before the caret → not completing this destination.
    if chars[start..cursor].contains(&')') {
        return None;
    }
    // Find the matching `[` of the link/image text.
    let mut bracket = None;
    let mut depth = 0i32;
    for i in (0..close_bracket).rev() {
        match chars[i] {
            ']' => depth += 1,
            '[' => {
                if depth == 0 {
                    bracket = Some(i);
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    let bracket = bracket?;
    let is_image = bracket > 0 && chars[bracket - 1] == '!';
    let raw: String = chars[start..cursor].iter().collect();
    let (mode, query) = if !is_image && raw.starts_with('#') {
        (SuggestMode::Anchor, raw[1..].to_string())
    } else if is_image {
        (SuggestMode::Image, raw)
    } else {
        (SuggestMode::Link, raw)
    };
    Some(SuggestContext {
        mode,
        query,
        start,
        end: cursor,
    })
}

/// Enumerate document-relative file suggestions under `base`.
pub fn file_suggestions(base: &Path, query: &str, mode: SuggestMode) -> Vec<Suggestion> {
    if matches!(mode, SuggestMode::Anchor) {
        return Vec::new();
    }
    let images_only = matches!(mode, SuggestMode::Image);
    let files = walk_files(base, images_only);
    rank(files, query)
        .into_iter()
        .map(|path| Suggestion {
            detail: String::new(),
            insert: escape_destination(&path),
            label: path,
        })
        .collect()
}

/// Heading-anchor suggestions from document outline entries.
pub fn heading_suggestions(headings: &[(usize, u8, String)], query: &str) -> Vec<Suggestion> {
    let q = query.trim().to_lowercase();
    let mut slugger = Slugger::new();
    let mut out = Vec::new();
    for (_, level, title) in headings {
        let slug = slugger.slug(title);
        let hit = q.is_empty()
            || title.to_lowercase().contains(&q)
            || slug.to_lowercase().contains(&q);
        if hit {
            out.push(Suggestion {
                label: title.clone(),
                detail: format!("H{} #{slug}", level.min(&6)),
                insert: format!("#{slug}"),
            });
            if out.len() >= MAX_ROWS {
                break;
            }
        }
    }
    out
}

/// Replace [`SuggestContext::start..end`] with `insert`; returns `(new_line,
/// new_cursor_char_col)`, preserving any closing `)` after the caret.
pub fn apply(line: &str, ctx: &SuggestContext, insert: &str) -> (String, usize) {
    let chars: Vec<char> = line.chars().collect();
    let start = ctx.start.min(chars.len());
    let end = ctx.end.min(chars.len()).max(start);
    let mut out = String::new();
    out.extend(&chars[..start]);
    out.push_str(insert);
    out.extend(&chars[end..]);
    (out, start + insert.chars().count())
}

fn escape_destination(path: &str) -> String {
    if path
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '(' | ')'))
    {
        format!("<{path}>")
    } else {
        path.to_string()
    }
}

fn walk_files(base: &Path, images_only: bool) -> Vec<String> {
    fn walk(
        dir: &Path,
        base: &Path,
        depth: usize,
        images_only: bool,
        out: &mut Vec<String>,
    ) {
        if depth > MAX_DEPTH || out.len() >= MAX_FILES {
            return;
        }
        let Ok(read) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<(String, PathBuf, bool)> = read
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                let path = e.path();
                let is_dir = path.is_dir();
                // Skip hidden files/dirs and heavy build/VCS dirs.
                if name.starts_with('.') {
                    return None;
                }
                if is_dir && matches!(name.as_str(), "node_modules" | "target" | "dist" | "build")
                {
                    return None;
                }
                Some((name, path, is_dir))
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (_name, path, is_dir) in entries {
            if out.len() >= MAX_FILES {
                return;
            }
            if is_dir {
                walk(&path, base, depth + 1, images_only, out);
            } else if !images_only || is_image_file(&path) {
                if let Ok(rel) = path.strip_prefix(base) {
                    let s = rel
                        .components()
                        .filter_map(|c| c.as_os_str().to_str())
                        .collect::<Vec<_>>()
                        .join("/");
                    if !s.is_empty() {
                        out.push(s);
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(base, base, 0, images_only, &mut out);
    out
}

fn rank(mut paths: Vec<String>, query: &str) -> Vec<String> {
    if query.is_empty() {
        paths.sort_by_key(|p| (p.split('/').count(), p.clone()));
        paths.truncate(MAX_ROWS);
        return paths;
    }
    let q = query.to_lowercase();
    let mut scored: Vec<(i32, String)> = paths
        .drain(..)
        .filter_map(|p| fuzzy_score(&p.to_lowercase(), &q).map(|s| (s, p)))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(MAX_ROWS);
    scored.into_iter().map(|(_, path)| path).collect()
}

/// Higher is better; `None` when `query` does not match as substring or
/// subsequence.
fn fuzzy_score(hay: &str, query: &str) -> Option<i32> {
    if let Some(pos) = hay.find(query) {
        let base = if pos == 0 { 1000 } else { 500 };
        return Some(base - pos as i32 - (hay.len() as i32) / 2);
    }
    let mut hi = hay.chars().peekable();
    let mut gaps = 0i32;
    for qc in query.chars() {
        let mut found = false;
        while let Some(c) = hi.next() {
            if c == qc {
                found = true;
                break;
            }
            gaps += 1;
        }
        if !found {
            return None;
        }
    }
    Some(100 - gaps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_detects_link_image_and_anchor() {
        let c = context("[doc](assets/gu", 15).expect("link ctx");
        assert_eq!(c.mode, SuggestMode::Link);
        assert_eq!(c.query, "assets/gu");
        assert_eq!((c.start, c.end), (6, 15));

        let c = context("![alt](pic", 10).expect("image ctx");
        assert_eq!(c.mode, SuggestMode::Image);
        assert_eq!(c.query, "pic");

        let c = context("[x](#get", 8).expect("anchor ctx");
        assert_eq!(c.mode, SuggestMode::Anchor);
        assert_eq!(c.query, "get");
        assert_eq!(c.start, 4);

        // Already closed destination / plain text never triggers.
        assert_eq!(context("[x](a)", 6), None);
        assert_eq!(context("no link here", 5), None);
        assert_eq!(context("[x]()", 4).map(|c| c.query), Some(String::new()));
    }

    #[test]
    fn apply_replaces_query_and_keeps_closing_paren() {
        let line = "[doc](assets/gu)";
        let ctx = context(line, 15).unwrap();
        let (new, col) = apply(line, &ctx, "assets/guide.md");
        assert_eq!(new, "[doc](assets/guide.md)");
        assert_eq!(col, 6 + "assets/guide.md".chars().count());
    }

    #[test]
    fn heading_suggestions_slug_and_filter() {
        let headings = vec![
            (0, 1, "Intro".to_string()),
            (2, 2, "Getting Started".to_string()),
            (4, 2, "Getting Started".to_string()),
        ];
        let all = heading_suggestions(&headings, "");
        assert_eq!(all.len(), 3);
        assert_eq!(all[1].insert, "#getting-started");
        assert_eq!(all[2].insert, "#getting-started-1");
        let filtered = heading_suggestions(&headings, "start");
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].detail, "H2 #getting-started");
    }

    #[test]
    fn file_suggestions_filter_and_escape_spaces() {
        let dir = std::env::temp_dir().join(format!("dt-suggest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("assets/sub")).unwrap();
        std::fs::write(dir.join("assets/guide.md"), b"x").unwrap();
        std::fs::write(dir.join("assets/pic one.png"), b"x").unwrap();
        std::fs::write(dir.join("assets/sub/deep.png"), b"x").unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();

        let all = file_suggestions(&dir, "assets", SuggestMode::Link);
        assert!(all.iter().any(|s| s.insert == "assets/guide.md"));
        let imgs = file_suggestions(&dir, "pic", SuggestMode::Image);
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].insert, "<assets/pic one.png>");
        assert_eq!(imgs[0].label, "assets/pic one.png");
        let deep = file_suggestions(&dir, "deep", SuggestMode::Image);
        assert_eq!(deep[0].insert, "assets/sub/deep.png");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
