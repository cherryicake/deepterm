//! Link targets, heading anchors, and local path resolution for the live
//! markdown editor.
//!
//! Pure functions only (no GPUI, no filesystem access) so every rule is
//! unit-testable and shared by the view (anchor jumps) and the editor
//! (external URLs / local files).

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

/// Prefix the inline parser records for `[[wikilink]]` targets so they stay
/// distinguishable from ordinary `[text](target)` links.
pub const WIKILINK_PREFIX: &str = "wikilink:";

/// What a raw link target points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    /// In-document heading anchor (`#slug`), without the leading `#`.
    Anchor(String),
    /// External URL opened in the system browser (`http` / `https`).
    External(String),
    /// Document-relative local path (`docs/guide.md`, `./a.md#section`).
    Relative(String),
    /// `[[wikilink]]` target (raw, `wikilink:` prefix stripped).
    Wikilink(String),
    /// Unsafe or unsupported target; carries a short Chinese reason.
    Rejected(&'static str),
}

/// Classify a link target produced by the inline parser.
///
/// Security posture mirrors `safe_open`:
/// - only `http://` / `https://` are allowed externally (`file:`, `javascript:`,
///   `mailto:` and custom schemes are rejected);
/// - local paths must stay relative and may not contain `..` components;
/// - anchors must be non-empty.
pub fn classify(raw: &str) -> LinkTarget {
    let target = raw.trim();
    if target.is_empty() {
        return LinkTarget::Rejected("空链接");
    }
    if target.chars().any(|c| c.is_control()) {
        return LinkTarget::Rejected("链接包含非法字符");
    }
    if let Some(rest) = target.strip_prefix(WIKILINK_PREFIX) {
        let rest = rest.trim();
        if rest.is_empty() {
            return LinkTarget::Rejected("空 wikilink");
        }
        if !is_safe_relative(rest) {
            return LinkTarget::Rejected("不安全的 wikilink 路径");
        }
        return LinkTarget::Wikilink(rest.to_string());
    }
    if let Some(anchor) = target.strip_prefix('#') {
        let anchor = percent_decode(anchor.trim());
        if anchor.trim().is_empty() {
            return LinkTarget::Rejected("空锚点");
        }
        return LinkTarget::Anchor(anchor);
    }
    if target.starts_with("//") {
        return LinkTarget::Rejected("不支持的协议相对链接");
    }
    if let Some(scheme) = scheme_of(target) {
        let lower = scheme.to_ascii_lowercase();
        if lower == "http" || lower == "https" {
            return LinkTarget::External(target.to_string());
        }
        return LinkTarget::Rejected("仅允许 http/https 外链");
    }
    if !is_safe_relative(target) {
        return LinkTarget::Rejected("仅支持文档内相对路径");
    }
    LinkTarget::Relative(target.to_string())
}

/// Extract the URI scheme of `s` when it starts with `scheme:`.
fn scheme_of(s: &str) -> Option<&str> {
    let idx = s.find(':')?;
    // A `/`, `?` or `#` before the colon means the colon is part of a path.
    if s[..idx].contains(['/', '?', '#']) {
        return None;
    }
    let scheme = &s[..idx];
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    chars
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        .then_some(scheme)
}

/// Whether `target` is a relative path without leading `/`, `~`, drive
/// prefixes, or `..` components (checked raw and percent-decoded).
fn is_safe_relative(target: &str) -> bool {
    let check = |s: &str| {
        let trimmed = s.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('/')
            || trimmed.starts_with('\\')
            || trimmed.starts_with('~')
        {
            return false;
        }
        !trimmed
            .split(['/', '\\'])
            .any(|seg| seg == ".." || seg.contains('\0'))
    };
    check(target) && check(&percent_decode(target))
}

/// Minimal percent-decoding for paths/anchors (`%20` → space, UTF-8 bytes).
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Resolve a document-relative link target against `doc_dir`.
///
/// Fragments/queries are stripped, `%XX` escapes decoded, and any absolute or
/// parent-escaping path returns `None`. No filesystem access happens here.
pub fn resolve_relative_path(doc_dir: &Path, target: &str) -> Option<PathBuf> {
    let path_part = target.split(['#', '?']).next().unwrap_or("");
    let decoded = percent_decode(path_part.trim());
    if !is_safe_relative(&decoded) {
        return None;
    }
    let mut out = doc_dir.to_path_buf();
    for comp in Path::new(&decoded).components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (out != doc_dir).then_some(out)
}

/// Resolve a `[[wikilink]]` target against `doc_dir`, appending `.md` when the
/// target carries no extension. Rejects absolute/traversal paths.
pub fn resolve_wikilink_path(doc_dir: &Path, target: &str) -> Option<PathBuf> {
    let raw = target.split('#').next().unwrap_or("").trim();
    if !is_safe_relative(raw) || !is_safe_relative(&percent_decode(raw)) {
        return None;
    }
    let mut path = resolve_relative_path(doc_dir, raw)?;
    if path.extension().is_none() {
        let mut name = path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        name.push(".md");
        path.set_file_name(name);
    }
    Some(path)
}

/// GitHub-style heading slug: lowercase, keep Unicode alphanumerics plus
/// `-`/`_`, turn whitespace into `-`, drop other punctuation.
pub fn slugify(text: &str) -> String {
    let mut out = String::new();
    for ch in text.trim().chars() {
        if ch.is_alphanumeric() || ch == '-' || ch == '_' {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        } else if ch.is_whitespace() {
            out.push('-');
        }
    }
    out
}

/// Assigns unique slugs in document order (`x`, `x-1`, `x-2`, …).
#[derive(Debug, Default)]
pub struct Slugger {
    counts: HashMap<String, usize>,
    used: HashSet<String>,
}

impl Slugger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Slugify `text`, disambiguating duplicates with a `-N` suffix.
    pub fn slug(&mut self, text: &str) -> String {
        let base = slugify(text);
        let count = self.counts.entry(base.clone()).or_insert(0);
        loop {
            let candidate = if *count == 0 {
                base.clone()
            } else {
                format!("{base}-{count}")
            };
            *count += 1;
            if self.used.insert(candidate.clone()) {
                break candidate;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_external_links() {
        assert_eq!(
            classify("https://example.com/a?b=1#c"),
            LinkTarget::External("https://example.com/a?b=1#c".into())
        );
        assert_eq!(
            classify("  http://example.com "),
            LinkTarget::External("http://example.com".into())
        );
        // Unsupported schemes are rejected.
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "vscode://file/etc/passwd",
            "mailto:a@b.com",
            "data:text/html,<script>",
        ] {
            assert!(
                matches!(classify(bad), LinkTarget::Rejected(_)),
                "{bad} must be rejected"
            );
        }
    }

    #[test]
    fn classifies_anchors_relative_and_wikilinks() {
        assert_eq!(classify("#section"), LinkTarget::Anchor("section".into()));
        assert_eq!(
            classify("#%E6%A0%87%E9%A2%98"),
            LinkTarget::Anchor("标题".into())
        );
        assert!(matches!(classify("#"), LinkTarget::Rejected(_)));
        assert_eq!(
            classify("docs/guide.md"),
            LinkTarget::Relative("docs/guide.md".into())
        );
        assert_eq!(
            classify("./a.md#part"),
            LinkTarget::Relative("./a.md#part".into())
        );
        assert_eq!(
            classify("wikilink:Home"),
            LinkTarget::Wikilink("Home".into())
        );
        assert_eq!(
            classify("wikilink:folder/Page"),
            LinkTarget::Wikilink("folder/Page".into())
        );
        assert_eq!(classify(""), LinkTarget::Rejected("空链接"));
    }

    #[test]
    fn rejects_path_traversal_and_absolute_paths() {
        for bad in [
            "../secret.md",
            "a/../../b.md",
            "a\\..\\b.md",
            "%2e%2e/secret.md",
            "/etc/passwd",
            "~/notes.md",
            "wikilink:../escape",
            "wikilink:/abs",
            "wikilink:",
        ] {
            assert!(
                matches!(classify(bad), LinkTarget::Rejected(_)),
                "{bad} must be rejected"
            );
        }
    }

    #[test]
    fn resolves_relative_paths_safely() {
        let dir = Path::new("/tmp/notes");
        assert_eq!(
            resolve_relative_path(dir, "guide.md"),
            Some(PathBuf::from("/tmp/notes/guide.md"))
        );
        assert_eq!(
            resolve_relative_path(dir, "./sub/a%20b.md#heading"),
            Some(PathBuf::from("/tmp/notes/sub/a b.md"))
        );
        assert_eq!(resolve_relative_path(dir, "../outside.md"), None);
        assert_eq!(resolve_relative_path(dir, "a/../../outside.md"), None);
        assert_eq!(resolve_relative_path(dir, "/abs.md"), None);
        assert_eq!(resolve_relative_path(dir, "#only-anchor"), None);
        assert_eq!(resolve_relative_path(dir, ""), None);
    }

    #[test]
    fn resolves_wikilinks_with_md_extension() {
        let dir = Path::new("/tmp/notes");
        assert_eq!(
            resolve_wikilink_path(dir, "Home"),
            Some(PathBuf::from("/tmp/notes/Home.md"))
        );
        assert_eq!(
            resolve_wikilink_path(dir, "sub/Page#part"),
            Some(PathBuf::from("/tmp/notes/sub/Page.md"))
        );
        assert_eq!(
            resolve_wikilink_path(dir, "Page.md"),
            Some(PathBuf::from("/tmp/notes/Page.md"))
        );
        assert_eq!(resolve_wikilink_path(dir, "../Page"), None);
        assert_eq!(resolve_wikilink_path(dir, "/Page"), None);
    }

    #[test]
    fn slugs_follow_github_rules() {
        assert_eq!(slugify("Hello, World!"), "hello-world");
        assert_eq!(slugify("1. 标题层级 · 含悬停锚点"), "1-标题层级--含悬停锚点");
        assert_eq!(slugify("foo_bar `code`"), "foo_bar-code");
        assert_eq!(slugify("   spaced   out  "), "spaced---out");
    }

    #[test]
    fn slugger_disambiguates_duplicates() {
        let mut s = Slugger::new();
        assert_eq!(s.slug("Section"), "section");
        assert_eq!(s.slug("Section"), "section-1");
        assert_eq!(s.slug("Section 1"), "section-1-1");
        assert_eq!(s.slug("Section"), "section-2");
    }
}
