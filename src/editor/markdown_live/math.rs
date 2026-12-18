//! Lightweight TeX-subset math parser for the live Markdown editor.
//!
//! Pure AST parsing (fractions, roots, scripts, `\text`, Greek letters and
//! common operators). Rendering to GPUI flex boxes lives in `view.rs`; unknown
//! commands fall back to their literal text so malformed input never breaks
//! the editor.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MathNode {
    Row(Vec<MathNode>),
    Text(String),
    Frac(Box<MathNode>, Box<MathNode>),
    Sqrt(Box<MathNode>),
    Sup(Box<MathNode>, Box<MathNode>),
    Sub(Box<MathNode>, Box<MathNode>),
    SupSub(Box<MathNode>, Box<MathNode>, Box<MathNode>),
}

impl MathNode {
    pub fn plain_text(&self) -> String {
        match self {
            MathNode::Row(items) => items.iter().map(MathNode::plain_text).collect(),
            MathNode::Text(t) => t.clone(),
            MathNode::Frac(a, b) => format!("{}/{}", a.plain_text(), b.plain_text()),
            MathNode::Sqrt(a) => format!("√({})", a.plain_text()),
            MathNode::Sup(b, e) => format!("{}^{}", b.plain_text(), e.plain_text()),
            MathNode::Sub(b, e) => format!("{}_{}", b.plain_text(), e.plain_text()),
            MathNode::SupSub(b, s, e) => {
                format!("{}_{}^{}", b.plain_text(), s.plain_text(), e.plain_text())
            }
        }
    }
}

/// Parse a TeX-subset formula string into a display node tree.
pub fn parse(src: &str) -> MathNode {
    let chars: Vec<char> = src.chars().collect();
    let mut p = Parser { chars: &chars, pos: 0 };
    let nodes = p.seq(None);
    MathNode::Row(nodes)
}

struct Parser<'a> {
    chars: &'a [char],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.pos += 1;
        }
    }

    /// Parse until `stop` (consumed) or end of input.
    fn seq(&mut self, stop: Option<char>) -> Vec<MathNode> {
        let mut out: Vec<MathNode> = Vec::new();
        while let Some(c) = self.peek() {
            if Some(c) == stop {
                self.pos += 1;
                break;
            }
            if c.is_whitespace() {
                self.pos += 1;
                continue;
            }
            match c {
                '^' | '_' => {
                    self.pos += 1;
                    let script = self.atom().unwrap_or(MathNode::Row(Vec::new()));
                    let base = out.pop().unwrap_or(MathNode::Row(Vec::new()));
                    if c == '^' {
                        match base {
                            MathNode::Sub(b, s) => {
                                out.push(MathNode::SupSub(b, s, Box::new(script)));
                            }
                            other => out.push(MathNode::Sup(Box::new(other), Box::new(script))),
                        }
                    } else {
                        match base {
                            MathNode::Sup(b, e) => {
                                out.push(MathNode::SupSub(b, Box::new(script), e));
                            }
                            other => out.push(MathNode::Sub(Box::new(other), Box::new(script))),
                        }
                    }
                }
                '}' => {
                    // Unbalanced closer: drop it rather than looping forever.
                    self.pos += 1;
                }
                _ => {
                    if let Some(node) = self.atom() {
                        out.push(node);
                    } else {
                        self.pos += 1;
                    }
                }
            }
        }
        out
    }

    fn atom(&mut self) -> Option<MathNode> {
        let c = self.peek()?;
        match c {
            '{' => {
                self.pos += 1;
                Some(MathNode::Row(self.seq(Some('}'))))
            }
            '\\' => {
                self.pos += 1;
                let name = self.command_name();
                match name.as_str() {
                    "frac" | "dfrac" | "tfrac" => {
                        let a = self.atom().unwrap_or(MathNode::Row(Vec::new()));
                        let b = self.atom().unwrap_or(MathNode::Row(Vec::new()));
                        Some(MathNode::Frac(Box::new(a), Box::new(b)))
                    }
                    "sqrt" => {
                        // Optional root index `[n]` is consumed and ignored
                        // (rendered as square root).
                        self.skip_ws();
                        if self.peek() == Some('[') {
                            self.pos += 1;
                            let _ = self.seq(Some(']'));
                        }
                        let a = self.atom().unwrap_or(MathNode::Row(Vec::new()));
                        Some(MathNode::Sqrt(Box::new(a)))
                    }
                    "text" | "mathrm" | "mathbf" | "mathit" | "operatorname" => {
                        self.skip_ws();
                        if self.peek() == Some('{') {
                            self.pos += 1;
                            let mut text = String::new();
                            while let Some(c) = self.peek() {
                                self.pos += 1;
                                if c == '}' {
                                    break;
                                }
                                text.push(c);
                            }
                            Some(MathNode::Text(text))
                        } else {
                            Some(MathNode::Text(name))
                        }
                    }
                    "left" | "right" | "big" | "Big" | "bigl" | "bigr" | "displaystyle" => {
                        Some(MathNode::Row(Vec::new()))
                    }
                    "quad" | "qquad" | "," | ";" | ":" | "!" | " " => {
                        Some(MathNode::Text(" ".to_string()))
                    }
                    _ => Some(MathNode::Text(symbol(&name).unwrap_or(&name).to_string())),
                }
            }
            '}' | '^' | '_' => None,
            _ => {
                self.pos += 1;
                Some(MathNode::Text(c.to_string()))
            }
        }
    }

    fn command_name(&mut self) -> String {
        let mut name = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_alphabetic() {
                name.push(c);
                self.pos += 1;
            } else if name.is_empty() && !c.is_whitespace() {
                // Single non-letter command (`\,`, `\{`, ...).
                name.push(c);
                self.pos += 1;
                break;
            } else {
                break;
            }
        }
        name
    }
}

fn symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "rho" => "ρ",
        "sigma" => "σ",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "times" => "×",
        "cdot" => "·",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "neq" | "ne" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "to" | "rightarrow" => "→",
        "leftarrow" => "←",
        "Rightarrow" => "⇒",
        "infty" => "∞",
        "sum" => "∑",
        "prod" => "∏",
        "int" => "∫",
        "partial" => "∂",
        "nab" | "nabla" => "∇",
        "forall" => "∀",
        "exists" => "∃",
        "in" => "∈",
        "notin" => "∉",
        "subset" => "⊂",
        "cup" => "∪",
        "cap" => "∩",
        "ldots" | "dots" => "…",
        "cdots" => "⋯",
        "angle" => "∠",
        "degree" => "°",
        "prime" => "′",
        "{" => "{",
        "}" => "}",
        "%" => "%",
        "$" => "$",
        "#" => "#",
        "&" => "&",
        "_" => "_",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fractions_roots_and_scripts() {
        let node = parse(r"\frac{a+b}{2} + \sqrt{x^2 + y_1} + \alpha");
        let text = node.plain_text();
        assert_eq!(text, "a+b/2+√(x^2+y_1)+α");
        let MathNode::Row(items) = node else { panic!() };
        assert!(matches!(items[0], MathNode::Frac(_, _)));
        assert!(matches!(items[2], MathNode::Sqrt(_)));
    }

    #[test]
    fn sup_sub_combine_and_text_preserves_spaces() {
        let node = parse(r"x_a^2 + \text{hello world}");
        assert_eq!(node.plain_text(), "x_a^2+hello world");
        assert_eq!(parse(r"\frac12").plain_text(), "1/2");
        // Unknown command degrades to literal letters (never panics).
        assert_eq!(parse(r"\unknown + 1").plain_text(), "unknown+1");
        assert_eq!(parse(r"\frac{a}").plain_text(), "a/");
    }
}
