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
    let before_fragment = s.split(['#', '?']).next().unwrap_or(s);
    let idx = before_fragment.find(':')?;
    // A `/`, `?` or `#` before the colon means the colon is part of a path.
    if before_fragment[..idx].contains(['/', '?', '#']) {
        return None;
    }
    let scheme = &before_fragment[..idx];
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return None;
    }
    // `path.rs:12` / `path.rs:12:3`: a colon followed only by line/column
    // digits is a code location, not a URI scheme.
    let rest = &before_fragment[idx + 1..];
    if !rest.is_empty()
        && rest
            .split(':')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some(scheme)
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

/// Parsed document-relative target, including optional code location and/or
/// heading anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLinkPath {
    /// Decoded relative path (for local callers this is joined to the document
    /// directory and becomes an absolute path string; for remote callers it
    /// is the POSIX remote path).
    pub path: String,
    pub line: Option<u32>,
    pub col: Option<u32>,
    pub anchor: Option<String>,
}

/// Strip a trailing `:line` or `:line:col` code location from a path part.
fn strip_line_suffix(raw: &str) -> (&str, Option<u32>, Option<u32>) {
    let raw = raw.trim();
    let Some((before_last, last)) = raw.rsplit_once(':') else {
        return (raw, None, None);
    };
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !is_digits(last) {
        return (raw, None, None);
    }
    if let Some((path, prev)) = before_last.rsplit_once(':')
        && !path.is_empty()
        && is_digits(prev)
    {
        return (path, prev.parse::<u32>().ok(), last.parse::<u32>().ok());
    }
    if before_last.is_empty() {
        return (raw, None, None);
    }
    (before_last, last.parse::<u32>().ok(), None)
}

/// Parse a `#L12`, `#L12C3` (or `#L12-L20`) code fragment; returns `None` when
/// it is an ordinary heading anchor.
fn parse_code_fragment(fragment: &str) -> Option<(u32, Option<u32>)> {
    let rest = fragment
        .strip_prefix('L')
        .or_else(|| fragment.strip_prefix('l'))?;
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if digits == 0 {
        return None;
    }
    let line = rest[..digits].parse::<u32>().ok()?;
    let tail = &rest[digits..];
    if tail.is_empty() {
        return Some((line, None));
    }
    if let Some(range_tail) = tail.strip_prefix('-') {
        // `L10-L20`: keep the start line.
        let r = range_tail
            .strip_prefix('L')
            .or_else(|| range_tail.strip_prefix('l'))?;
        if !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()) {
            return Some((line, None));
        }
        return None;
    }
    let col_tail = tail.strip_prefix('C').or_else(|| tail.strip_prefix('c'))?;
    if col_tail.is_empty() || !col_tail.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let col = col_tail.parse::<u32>().ok()?;
    Some((line, Some(col)))
}

fn parse_fragment(fragment: &str) -> (Option<String>, Option<u32>, Option<u32>) {
    let decoded = percent_decode(fragment);
    let trimmed = decoded.trim();
    if let Some((line, col)) = parse_code_fragment(trimmed) {
        return (None, Some(line), col);
    }
    if trimmed.is_empty() {
        return (None, None, None);
    }
    (Some(trimmed.to_string()), None, None)
}

/// Parse a relative link target into its decoded path plus optional line/col
/// (`path.rs:12`, `path.rs:12:3`, or `#L12` / `#L12C3`) and heading anchor.
pub fn parse_relative_target(raw: &str) -> Option<ResolvedLinkPath> {
    let raw = raw.trim();
    let (before_fragment, fragment) = match raw.split_once('#') {
        Some((path, fragment)) => (path, Some(fragment)),
        None => (raw, None),
    };
    let before_query = before_fragment
        .split_once('?')
        .map_or(before_fragment, |(p, _)| p);
    let (path_raw, line, col) = strip_line_suffix(before_query);
    if path_raw.is_empty() || !is_safe_relative(path_raw) {
        return None;
    }
    let decoded = percent_decode(path_raw);
    if decoded.trim().is_empty() || !is_safe_relative(&decoded) {
        return None;
    }
    let (anchor, frag_line, frag_col) = fragment.map(parse_fragment).unwrap_or((None, None, None));
    Some(ResolvedLinkPath {
        path: decoded,
        line: line.or(frag_line),
        col: col.or(frag_col),
        anchor,
    })
}

/// Resolve a relative target against a local `doc_dir`, returning the absolute
/// path plus optional line/col/anchor. Rejects absolute/traversal paths.
pub fn resolve_relative_target(doc_dir: &Path, target: &str) -> Option<ResolvedLinkPath> {
    let mut parsed = parse_relative_target(target)?;
    let mut out = doc_dir.to_path_buf();
    for comp in Path::new(&parsed.path).components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if out == doc_dir {
        return None;
    }
    parsed.path = out.to_string_lossy().into_owned();
    Some(parsed)
}

fn join_remote_target(doc_dir: &str, mut parsed: ResolvedLinkPath) -> Option<ResolvedLinkPath> {
    let absolute = doc_dir.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    if !doc_dir.is_empty() && doc_dir != "/" {
        for part in doc_dir.split('/').filter(|p| !p.is_empty()) {
            if part == ".." {
                return None;
            }
            parts.push(part);
        }
    }
    for part in parsed.path.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            p => parts.push(p),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join("/");
    parsed.path = if absolute {
        format!("/{joined}")
    } else {
        joined
    };
    Some(parsed)
}

/// Resolve a relative target against a remote POSIX `doc_dir`.
pub fn resolve_remote_target(doc_dir: &str, target: &str) -> Option<ResolvedLinkPath> {
    let parsed = parse_relative_target(target)?;
    join_remote_target(doc_dir, parsed)
}

/// Resolve a `[[wikilink]]` target against a remote POSIX directory, appending
/// `.md` when the target has no extension.
pub fn resolve_remote_wikilink_target(doc_dir: &str, target: &str) -> Option<ResolvedLinkPath> {
    let mut parsed = parse_relative_target(target)?;
    if Path::new(&parsed.path).extension().is_none() {
        parsed.path.push_str(".md");
    }
    join_remote_target(doc_dir, parsed)
}

/// Resolve a document-relative link target against `doc_dir`.
///
/// Fragments/queries are stripped, `%XX` escapes decoded, and any absolute or
/// parent-escaping path returns `None`. No filesystem access happens here.
pub fn resolve_relative_path(doc_dir: &Path, target: &str) -> Option<PathBuf> {
    let mut parsed = parse_relative_target(target)?;
    let mut out = doc_dir.to_path_buf();
    for comp in Path::new(&parsed.path).components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if out == doc_dir {
        return None;
    }
    parsed.path = out.to_string_lossy().into_owned();
    Some(PathBuf::from(parsed.path))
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
    fn classifies_code_file_links_with_line_locations() {
        assert_eq!(
            classify("src/main.rs:12"),
            LinkTarget::Relative("src/main.rs:12".into())
        );
        assert_eq!(
            classify("src/main.rs:12:3"),
            LinkTarget::Relative("src/main.rs:12:3".into())
        );
        assert_eq!(
            classify("src/main.rs#L12C3"),
            LinkTarget::Relative("src/main.rs#L12C3".into())
        );
        // Real schemes still classify as external / rejected.
        assert_eq!(
            classify("https://example.com:8080/a"),
            LinkTarget::External("https://example.com:8080/a".into())
        );
        // Matching file resolution with location metadata.
        let dir = Path::new("/tmp/notes");
        let t = resolve_relative_target(dir, "sub/main.rs:12:3").unwrap();
        assert_eq!(t.path, "/tmp/notes/sub/main.rs");
        assert_eq!((t.line, t.col), (Some(12), Some(3)));
        assert_eq!(t.anchor, None);
        let t = resolve_relative_target(dir, "sub/main.rs#L7C2").unwrap();
        assert_eq!(t.path, "/tmp/notes/sub/main.rs");
        assert_eq!((t.line, t.col), (Some(7), Some(2)));
        let t = resolve_relative_target(dir, "guide.md#section-2").unwrap();
        assert_eq!(t.path, "/tmp/notes/guide.md");
        assert_eq!(t.anchor.as_deref(), Some("section-2"));
        assert!(resolve_relative_target(dir, "../escape.rs:12").is_none());
        // Remote POSIX resolution.
        let t = resolve_remote_target("/home/me/docs", "src/main.rs:4:5").unwrap();
        assert_eq!(t.path, "/home/me/docs/src/main.rs");
        assert_eq!((t.line, t.col), (Some(4), Some(5)));
        assert!(resolve_remote_target("/home/me/docs", "../escape.rs").is_none());
        let t = resolve_remote_wikilink_target("/home/me/docs", "sub/Page#part").unwrap();
        assert_eq!(t.path, "/home/me/docs/sub/Page.md");
        assert_eq!(t.anchor.as_deref(), Some("part"));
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
        assert_eq!(
            slugify("1. 标题层级 · 含悬停锚点"),
            "1-标题层级--含悬停锚点"
        );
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
