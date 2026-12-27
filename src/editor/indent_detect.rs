//! 缩进自动探测与 `.editorconfig` 解析。
//!
//! 优先级：`.editorconfig` 显式配置 > 文本内容统计探测 > 编辑器默认配置。

use std::path::{Path, PathBuf};

use crate::components::input::TabSize;

/// 缩进配置来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndentSource {
    EditorConfig,
    Detected,
    Default,
}

/// 探测或解析得到的缩进与行尾策略。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedIndentConfig {
    pub tab_size: TabSize,
    pub source: IndentSource,
    /// `.editorconfig` 指定的换行符（`lf` / `crlf` / `cr`），未指定为 `None`。
    pub end_of_line: Option<EndOfLine>,
    pub trim_trailing_whitespace: Option<bool>,
    pub insert_final_newline: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndOfLine {
    Lf,
    CrLf,
    Cr,
}

/// 综合 `.editorconfig` 与文本内容，解析文件的缩进配置。
pub fn resolve_indent_config(
    file_path: Option<&Path>,
    content: &str,
    fallback: TabSize,
) -> ResolvedIndentConfig {
    let ec = file_path.and_then(parse_editorconfig_for_file);
    if let Some(ec) = ec {
        let has_indent_rule = ec.indent_style.is_some() || ec.indent_size.is_some() || ec.tab_width.is_some();
        if has_indent_rule {
            let hard_tabs = match ec.indent_style {
                Some(EditorConfigIndentStyle::Tab) => true,
                Some(EditorConfigIndentStyle::Space) => false,
                None => fallback.hard_tabs,
            };
            let tab_size = match (ec.indent_size, ec.tab_width) {
                (Some(EditorConfigIndentSize::Number(n)), _) => n.clamp(1, 16),
                (Some(EditorConfigIndentSize::Tab), Some(tw)) => tw.clamp(1, 16),
                (Some(EditorConfigIndentSize::Tab), None) => fallback.tab_size,
                (None, Some(tw)) => tw.clamp(1, 16),
                (None, None) => fallback.tab_size,
            };
            return ResolvedIndentConfig {
                tab_size: TabSize {
                    tab_size,
                    hard_tabs,
                },
                source: IndentSource::EditorConfig,
                end_of_line: ec.end_of_line,
                trim_trailing_whitespace: ec.trim_trailing_whitespace,
                insert_final_newline: ec.insert_final_newline,
            };
        }
        // `.editorconfig` 命中但未定义缩进字段：缩进仍走内容探测，其余字段保留。
        let detected = detect_indent_from_text(content);
        let (tab_size, source) = match detected {
            Some(ts) => (ts, IndentSource::Detected),
            None => (fallback, IndentSource::Default),
        };
        return ResolvedIndentConfig {
            tab_size,
            source,
            end_of_line: ec.end_of_line,
            trim_trailing_whitespace: ec.trim_trailing_whitespace,
            insert_final_newline: ec.insert_final_newline,
        };
    }

    if let Some(ts) = detect_indent_from_text(content) {
        return ResolvedIndentConfig {
            tab_size: ts,
            source: IndentSource::Detected,
            end_of_line: None,
            trim_trailing_whitespace: None,
            insert_final_newline: None,
        };
    }

    ResolvedIndentConfig {
        tab_size: fallback,
        source: IndentSource::Default,
        end_of_line: None,
        trim_trailing_whitespace: None,
        insert_final_newline: None,
    }
}

/// 统计前 500 行非空代码的缩进模式（参考 VS Code / Winc 缩进探测算法）。
///
/// 无法可靠判断时（如空文件、全顶格代码）返回 `None`。
pub fn detect_indent_from_text(content: &str) -> Option<TabSize> {
    const MAX_SAMPLE_LINES: usize = 500;
    let mut tab_lines: usize = 0;
    let mut space_lines: usize = 0;
    // 统计相邻行缩进差值直方图（仅关注 2..=8 之间的常见缩进宽度）
    let mut diff_counts = [0usize; 9];
    let mut prev_spaces: Option<usize> = None;
    let mut sampled = 0usize;

    for line in content.lines() {
        if sampled >= MAX_SAMPLE_LINES {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        sampled += 1;

        let bytes = line.as_bytes();
        if bytes.first() == Some(&b'\t') {
            tab_lines += 1;
            prev_spaces = None;
            continue;
        }

        let leading_spaces = bytes.iter().take_while(|&&b| b == b' ').count();
        if leading_spaces > 0 {
            space_lines += 1;
            // 跳过块注释续行（如 ` * foo` 造成的 +1 偏移）
            if !(leading_spaces == 1 && trimmed.starts_with('*')) {
                if let Some(prev) = prev_spaces {
                    let diff = leading_spaces.abs_diff(prev);
                    if (2..=8).contains(&diff) {
                        diff_counts[diff] += 1;
                    }
                } else if (2..=8).contains(&leading_spaces) {
                    diff_counts[leading_spaces] += 1;
                }
            }
            prev_spaces = Some(leading_spaces);
        } else {
            prev_spaces = Some(0);
        }
    }

    if tab_lines == 0 && space_lines == 0 {
        return None;
    }

    if tab_lines > space_lines {
        return Some(TabSize {
            tab_size: 4,
            hard_tabs: true,
        });
    }

    // 在常见宽度 [2, 4, 3, 8, 6] 中择优；2 与 4 票数相近时若 2 明显存在则优先 2。
    let candidates = [2usize, 4, 3, 8, 6];
    let mut best_width = 4usize;
    let mut best_score = 0usize;
    for &w in &candidates {
        let score = diff_counts[w];
        if score > best_score {
            best_score = score;
            best_width = w;
        }
    }
    if best_score == 0 {
        return None;
    }

    Some(TabSize {
        tab_size: best_width,
        hard_tabs: false,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditorConfigIndentStyle {
    Tab,
    Space,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditorConfigIndentSize {
    Number(usize),
    Tab,
}

#[derive(Default, Debug, Clone)]
struct EditorConfigProps {
    indent_style: Option<EditorConfigIndentStyle>,
    indent_size: Option<EditorConfigIndentSize>,
    tab_width: Option<usize>,
    end_of_line: Option<EndOfLine>,
    trim_trailing_whitespace: Option<bool>,
    insert_final_newline: Option<bool>,
}

/// 沿目录树向上查找 `.editorconfig`（遇 `root = true` 停止），按从顶层到最近目录的顺序合并属性。
fn parse_editorconfig_for_file(file_path: &Path) -> Option<EditorConfigProps> {
    let mut configs: Vec<(PathBuf, String)> = Vec::new();
    let mut dir = file_path.parent();
    while let Some(current) = dir {
        let candidate = current.join(".editorconfig");
        if candidate.is_file() {
            if let Ok(text) = std::fs::read_to_string(&candidate) {
                let is_root = is_editorconfig_root(&text);
                configs.push((current.to_path_buf(), text));
                if is_root {
                    break;
                }
            }
        }
        dir = current.parent();
    }

    if configs.is_empty() {
        return None;
    }

    // 顶层先应用，近层覆盖顶层。
    configs.reverse();
    let mut merged = EditorConfigProps::default();
    let mut any_matched = false;
    for (config_dir, text) in configs {
        let rel = file_path
            .strip_prefix(&config_dir)
            .unwrap_or(file_path)
            .to_string_lossy()
            .replace('\\', "/");
        if apply_editorconfig_text(&text, &rel, &mut merged) {
            any_matched = true;
        }
    }
    any_matched.then_some(merged)
}

fn is_editorconfig_root(text: &str) -> bool {
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            // `root` 仅在顶层 preamble 有效
            break;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim().eq_ignore_ascii_case("root") && v.trim().eq_ignore_ascii_case("true") {
                return true;
            }
        }
    }
    false
}

fn apply_editorconfig_text(text: &str, rel_path: &str, out: &mut EditorConfigProps) -> bool {
    let mut in_matching_section = false;
    let mut matched_any = false;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') && line.len() >= 2 {
            let pattern = &line[1..line.len() - 1];
            in_matching_section = editorconfig_glob_match(pattern, rel_path);
            if in_matching_section {
                matched_any = true;
            }
            continue;
        }
        if !in_matching_section {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().to_ascii_lowercase();
        match key.as_str() {
            "indent_style" => match val.as_str() {
                "tab" => out.indent_style = Some(EditorConfigIndentStyle::Tab),
                "space" => out.indent_style = Some(EditorConfigIndentStyle::Space),
                "unset" => out.indent_style = None,
                _ => {}
            },
            "indent_size" => match val.as_str() {
                "tab" => out.indent_size = Some(EditorConfigIndentSize::Tab),
                "unset" => out.indent_size = None,
                other => {
                    if let Ok(n) = other.parse::<usize>() {
                        if n > 0 {
                            out.indent_size = Some(EditorConfigIndentSize::Number(n));
                        }
                    }
                }
            },
            "tab_width" => match val.as_str() {
                "unset" => out.tab_width = None,
                other => {
                    if let Ok(n) = other.parse::<usize>() {
                        if n > 0 {
                            out.tab_width = Some(n);
                        }
                    }
                }
            },
            "end_of_line" => match val.as_str() {
                "lf" => out.end_of_line = Some(EndOfLine::Lf),
                "crlf" => out.end_of_line = Some(EndOfLine::CrLf),
                "cr" => out.end_of_line = Some(EndOfLine::Cr),
                "unset" => out.end_of_line = None,
                _ => {}
            },
            "trim_trailing_whitespace" => match val.as_str() {
                "true" => out.trim_trailing_whitespace = Some(true),
                "false" => out.trim_trailing_whitespace = Some(false),
                "unset" => out.trim_trailing_whitespace = None,
                _ => {}
            },
            "insert_final_newline" => match val.as_str() {
                "true" => out.insert_final_newline = Some(true),
                "false" => out.insert_final_newline = Some(false),
                "unset" => out.insert_final_newline = None,
                _ => {}
            },
            _ => {}
        }
    }
    matched_any
}

/// 兼容 `.editorconfig` 规范的轻量 glob 匹配器（支持 `*`, `**`, `?`, `{a,b}`）。
pub(crate) fn editorconfig_glob_match(pattern: &str, rel_path: &str) -> bool {
    let target = if pattern.contains('/') {
        rel_path.trim_start_matches('/')
    } else {
        rel_path.rsplit('/').next().unwrap_or(rel_path)
    };
    let pat = pattern.trim_start_matches('/');
    expand_braces(pat)
        .into_iter()
        .any(|expanded| glob_match_inner(expanded.as_bytes(), target.as_bytes()))
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(open) = pattern.find('{') else {
        return vec![pattern.to_string()];
    };
    let mut depth = 0usize;
    let mut close = None;
    for (idx, ch) in pattern[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(open + idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close) = close else {
        return vec![pattern.to_string()];
    };
    let prefix = &pattern[..open];
    let inner = &pattern[open + 1..close];
    let suffix = &pattern[close + 1..];
    let mut results = Vec::new();
    for alt in inner.split(',') {
        let combined = format!("{prefix}{alt}{suffix}");
        results.extend(expand_braces(&combined));
    }
    results
}

fn glob_match_inner(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;
    let mut star_allow_slash = false;

    while ti < text.len() {
        if pi + 1 < pat.len() && pat[pi] == b'*' && pat[pi + 1] == b'*' {
            while pi < pat.len() && pat[pi] == b'*' {
                pi += 1;
            }
            star_pi = Some(pi);
            star_ti = ti;
            star_allow_slash = true;
        } else if pi < pat.len() && pat[pi] == b'*' {
            pi += 1;
            star_pi = Some(pi);
            star_ti = ti;
            star_allow_slash = false;
        } else if pi < pat.len() && (pat[pi] == b'?' && text[ti] != b'/' || pat[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            if !star_allow_slash && text[star_ti] == b'/' {
                return false;
            }
            star_ti += 1;
            ti = star_ti;
            pi = sp;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_two_space_indent() {
        let src = "fn main() {\n  let a = 1;\n  if a > 0 {\n    println!(\"{a}\");\n  }\n}\n";
        let detected = detect_indent_from_text(src).expect("should detect 2 spaces");
        assert!(!detected.hard_tabs);
        assert_eq!(detected.tab_size, 2);
    }

    #[test]
    fn detect_four_space_indent() {
        let src = "fn main() {\n    let a = 1;\n    if a > 0 {\n        println!(\"{a}\");\n    }\n}\n";
        let detected = detect_indent_from_text(src).expect("should detect 4 spaces");
        assert!(!detected.hard_tabs);
        assert_eq!(detected.tab_size, 4);
    }

    #[test]
    fn detect_tab_indent() {
        let src = "package main\nfunc main() {\n\tfmt.Println(\"hi\")\n\tif true {\n\t\treturn\n\t}\n}\n";
        let detected = detect_indent_from_text(src).expect("should detect hard tabs");
        assert!(detected.hard_tabs);
    }

    #[test]
    fn editorconfig_glob_supports_braces_and_paths() {
        assert!(editorconfig_glob_match("*.{ts,tsx,js}", "src/app.tsx"));
        assert!(!editorconfig_glob_match("*.{ts,tsx,js}", "src/app.rs"));
        assert!(editorconfig_glob_match("src/**/*.rs", "src/editor/mod.rs"));
        assert!(editorconfig_glob_match("Makefile", "Makefile"));
    }

    #[test]
    fn editorconfig_overrides_detected_indent() {
        let dir = std::env::temp_dir().join(format!(
            "deepterm_ec_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(
            dir.join(".editorconfig"),
            "root = true\n\n[*]\nindent_style = space\nindent_size = 4\n\n[*.{ts,json}]\nindent_size = 2\nend_of_line = lf\n",
        )
        .unwrap();
        let file = dir.join("sub/index.ts");
        std::fs::write(&file, "function f() {\n    return 1;\n}\n").unwrap();

        let resolved = resolve_indent_config(
            Some(&file),
            "function f() {\n    return 1;\n}\n",
            TabSize::default(),
        );
        assert_eq!(resolved.source, IndentSource::EditorConfig);
        assert_eq!(resolved.tab_size.tab_size, 2);
        assert!(!resolved.tab_size.hard_tabs);
        assert_eq!(resolved.end_of_line, Some(EndOfLine::Lf));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
