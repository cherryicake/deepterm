//! Lightweight TeX-subset math parser for the live Markdown editor.
//!
//! The parser produces a class-annotated tree (ternary relation/binary/operator
//! spacing, big operators with limits, scripts, fractions, roots, grids). The
//! box layout and painting live in [`super::math_layout`].

/// TeX atom class, used for spacing between adjacent symbols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Class {
    Ord,
    Op,
    Bin,
    Rel,
    Open,
    Close,
    Punct,
}

/// Mathematical font/style of a symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Font {
    Italic,
    Roman,
    Bold,
    BoldItalic,
    Mono,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Accent {
    Hat,
    Tilde,
    Bar,
    Underline,
    Vec,
    Dot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MathNode {
    Row(Vec<MathNode>),
    Sym(String, Class, Font),
    Frac {
        num: Box<MathNode>,
        den: Box<MathNode>,
        bar: bool,
        force: Option<bool>,
    },
    Sqrt {
        index: Option<Box<MathNode>>,
        body: Box<MathNode>,
    },
    Scripts {
        base: Box<MathNode>,
        sup: Option<Box<MathNode>>,
        sub: Option<Box<MathNode>>,
    },
    /// Big operator (`\sum`, `\int`, …): `limits` is `Some(true)` for
    /// above/below, `Some(false)` for side scripts, `None` for the default
    /// (display-level sum/prod stack; integrals and functions stay side).
    Op {
        text: String,
        big: bool,
        limits: Option<bool>,
    },
    Fence {
        left: String,
        body: Box<MathNode>,
        right: String,
    },
    Accent {
        accent: Accent,
        base: Box<MathNode>,
    },
    Matrix {
        rows: Vec<Vec<MathNode>>,
        align: Vec<char>,
        left: String,
        right: String,
        gap: bool,
        display: bool,
    },
    /// Horizontal space in mu (1/18 em); negative values are valid.
    Space(i16),
    /// Unrecognized command: rendered in the error color, plain text keeps the
    /// command name without the leading backslash.
    Error(String),
}

impl MathNode {
    pub fn plain_text(&self) -> String {
        match self {
            MathNode::Row(items) => items.iter().map(MathNode::plain_text).collect(),
            MathNode::Sym(t, ..) | MathNode::Op { text: t, .. } | MathNode::Error(t) => t.clone(),
            MathNode::Frac { num, den, .. } => {
                format!("{}/{}", num.plain_text(), den.plain_text())
            }
            MathNode::Sqrt { body, .. } => format!("√({})", body.plain_text()),
            MathNode::Scripts { base, sup, sub } => {
                let mut s = base.plain_text();
                if let Some(sub) = sub {
                    s.push('_');
                    s.push_str(&sub.plain_text());
                }
                if let Some(sup) = sup {
                    s.push('^');
                    s.push_str(&sup.plain_text());
                }
                s
            }
            MathNode::Fence { left, body, right } => {
                format!("{}{}{}", left, body.plain_text(), right)
            }
            MathNode::Accent { accent, base } => {
                let mark = match accent {
                    Accent::Hat => "^",
                    Accent::Tilde => "~",
                    Accent::Bar => "¯",
                    Accent::Underline => "_",
                    Accent::Vec => "→",
                    Accent::Dot => "·",
                };
                format!("{}({})", mark, base.plain_text())
            }
            MathNode::Matrix { rows, .. } => rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(MathNode::plain_text)
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .collect::<Vec<_>>()
                .join(";"),
            MathNode::Space(_) => String::new(),
        }
    }
}

const MAX_DEPTH: usize = 100;

pub fn parse(src: &str) -> MathNode {
    let chars: Vec<char> = src.chars().collect();
    let mut p = Parser {
        chars: &chars,
        pos: 0,
        right: String::new(),
        depth: 0,
    };
    let rows = p.rows();
    let columns = rows.iter().any(|r| r.len() > 1);
    if rows.len() == 1 && !columns {
        let mut row = rows.into_iter().next().unwrap_or_default();
        return match row.len() {
            1 => row.pop().unwrap_or_else(empty_row),
            _ => MathNode::Row(row),
        };
    }
    let align = if columns { vec!['r', 'l'] } else { vec!['c'] };
    MathNode::Row(vec![MathNode::Matrix {
        rows,
        align,
        left: String::new(),
        right: String::new(),
        gap: false,
        display: true,
    }])
}

fn empty_row() -> MathNode {
    MathNode::Row(Vec::new())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Brace,
    Bracket,
    Right,
    Cell,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Done,
    Column,
    Line,
}

struct Parser<'a> {
    chars: &'a [char],
    pos: usize,
    right: String,
    depth: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.pos += 1;
        }
    }

    fn rows(&mut self) -> Vec<Vec<MathNode>> {
        let mut rows: Vec<Vec<MathNode>> = vec![Vec::new()];
        loop {
            let (cell, end) = self.row(Stop::Cell);
            if let Some(row) = rows.last_mut() {
                row.push(cell);
            }
            match end {
                End::Column => {}
                End::Line => rows.push(Vec::new()),
                End::Done => break,
            }
        }
        if rows.len() > 1
            && rows
                .last()
                .is_some_and(|r| r.len() == 1 && r[0] == empty_row())
        {
            rows.pop();
        }
        rows
    }

    fn row(&mut self, stop: Stop) -> (MathNode, End) {
        if self.depth >= MAX_DEPTH {
            return (self.rest(), End::Done);
        }
        self.depth += 1;
        let nodes = self.nodes(stop);
        self.depth -= 1;
        nodes
    }

    fn nodes(&mut self, stop: Stop) -> (MathNode, End) {
        let mut nodes: Vec<MathNode> = Vec::new();
        loop {
            self.skip_space();
            let Some(c) = self.peek() else {
                return (MathNode::Row(nodes), End::Done);
            };
            self.pos += 1;
            match c {
                '}' if stop == Stop::Brace => break,
                ']' if stop == Stop::Bracket => break,
                '&' if stop == Stop::Cell => return (MathNode::Row(nodes), End::Column),
                '{' => {
                    let (group, _) = self.row(Stop::Brace);
                    nodes.push(group);
                }
                '^' | '_' => {
                    let arg = self.argument();
                    attach(&mut nodes, c == '^', arg);
                }
                '\'' => {
                    let mut primes = String::from("′");
                    while self.peek() == Some('\'') {
                        self.pos += 1;
                        primes.push('′');
                    }
                    let base = nodes.pop().unwrap_or_else(empty_row);
                    nodes.push(MathNode::Row(vec![
                        base,
                        MathNode::Sym(primes, Class::Ord, Font::Roman),
                    ]));
                }
                '\\' => {
                    let name = self.command();
                    match name.as_str() {
                        "\\" if stop == Stop::Cell => {
                            if self.peek() == Some('[') {
                                self.skip_to(']');
                            }
                            return (MathNode::Row(nodes), End::Line);
                        }
                        "end" if stop == Stop::Cell => {
                            self.group_text();
                            return (MathNode::Row(nodes), End::Done);
                        }
                        "right" if stop == Stop::Right => {
                            self.right = self.delimiter();
                            return (MathNode::Row(nodes), End::Done);
                        }
                        "displaystyle" | "textstyle" | "scriptstyle" => {
                            let (rest, end) = self.row(stop);
                            nodes.push(rest);
                            return (MathNode::Row(nodes), end);
                        }
                        "limits" | "nolimits" => {
                            if let Some(MathNode::Op { limits, .. }) = nodes.last_mut() {
                                *limits = Some(name == "limits");
                            }
                        }
                        _ => {
                            let node = self.command_node(&name);
                            nodes.push(node);
                        }
                    }
                }
                c => nodes.push(symbol(c)),
            }
        }
        (MathNode::Row(nodes), End::Done)
    }

    fn rest(&mut self) -> MathNode {
        let text = self.chars[self.pos..].iter().collect();
        self.pos = self.chars.len();
        MathNode::Error(text)
    }

    fn skip_to(&mut self, close: char) {
        while let Some(c) = self.peek() {
            self.pos += 1;
            if c == close {
                break;
            }
        }
    }

    fn command(&mut self) -> String {
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
            self.pos += 1;
        }
        if self.pos == start && self.pos < self.chars.len() {
            self.pos += 1;
        }
        let name: String = self.chars[start..self.pos].iter().collect();
        if self.peek() == Some('*') && name.chars().all(|c| c.is_ascii_alphabetic()) {
            self.pos += 1;
            return name + "*";
        }
        name
    }

    fn group_text(&mut self) -> String {
        self.skip_space();
        if self.peek() != Some('{') {
            return self
                .peek()
                .map(|c| {
                    self.pos += 1;
                    c.to_string()
                })
                .unwrap_or_default();
        }
        self.pos += 1;
        let start = self.pos;
        let mut depth = 1usize;
        while let Some(c) = self.peek() {
            self.pos += 1;
            match c {
                '\\' => self.pos += 1,
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return self.chars[start..self.pos - 1].iter().collect();
                    }
                }
                _ => {}
            }
        }
        self.chars[start..].iter().collect()
    }

    fn argument(&mut self) -> MathNode {
        self.skip_space();
        let Some(c) = self.peek() else {
            return empty_row();
        };
        if c == '\\' && self.depth >= MAX_DEPTH {
            return self.rest();
        }
        self.pos += 1;
        match c {
            '{' => self.row(Stop::Brace).0,
            '\\' => {
                let name = self.command();
                self.depth += 1;
                let node = self.command_node(&name);
                self.depth -= 1;
                node
            }
            c => symbol(c),
        }
    }

    fn optional(&mut self) -> Option<MathNode> {
        self.skip_space();
        (self.peek() == Some('[')).then(|| {
            self.pos += 1;
            self.row(Stop::Bracket).0
        })
    }

    fn delimiter(&mut self) -> String {
        self.skip_space();
        let Some(c) = self.peek() else {
            return String::new();
        };
        self.pos += 1;
        if c != '\\' {
            return if c == '.' {
                String::new()
            } else {
                c.to_string()
            };
        }
        let name = self.command();
        match name.as_str() {
            "{" | "lbrace" => "{".into(),
            "}" | "rbrace" => "}".into(),
            "|" | "Vert" | "lVert" | "rVert" => "‖".into(),
            "vert" | "lvert" | "rvert" => "|".into(),
            "langle" => "⟨".into(),
            "rangle" => "⟩".into(),
            "lfloor" => "⌊".into(),
            "rfloor" => "⌋".into(),
            "lceil" => "⌈".into(),
            "rceil" => "⌉".into(),
            "backslash" => "\\".into(),
            _ => lookup(&name)
                .map(|(s, ..)| s.to_owned())
                .unwrap_or_default(),
        }
    }

    fn command_node(&mut self, name: &str) -> MathNode {
        let boxed = Box::new;
        match name {
            "frac" | "dfrac" | "tfrac" | "cfrac" | "binom" => {
                let num = self.argument();
                let den = self.argument();
                let force = match name {
                    "dfrac" | "cfrac" => Some(true),
                    "tfrac" => Some(false),
                    _ => None,
                };
                MathNode::Frac {
                    num: boxed(num),
                    den: boxed(den),
                    bar: name != "binom",
                    force,
                }
            }
            "sqrt" => {
                let index = self.optional().map(Box::new);
                MathNode::Sqrt {
                    index,
                    body: boxed(self.argument()),
                }
            }
            "left" => {
                let left = self.delimiter();
                let (body, _) = self.row(Stop::Right);
                MathNode::Fence {
                    left,
                    body: boxed(body),
                    right: std::mem::take(&mut self.right),
                }
            }
            "right" => MathNode::Error("right".into()),
            "text" | "textrm" | "textnormal" | "mbox" | "textup" | "hbox" => {
                MathNode::Sym(self.group_text().replace('~', " "), Class::Ord, Font::Text)
            }
            "textbf" => MathNode::Sym(self.group_text(), Class::Ord, Font::Bold),
            "textit" | "emph" => MathNode::Sym(self.group_text(), Class::Ord, Font::Italic),
            "texttt" => MathNode::Sym(self.group_text(), Class::Ord, Font::Mono),
            "operatorname" => MathNode::Op {
                text: self.group_text(),
                big: false,
                limits: Some(!name.ends_with('*')),
            },
            "mathrm" => restyle(self.argument(), Font::Roman),
            "mathit" => restyle(self.argument(), Font::Italic),
            "mathbf" => restyle(self.argument(), Font::Bold),
            "boldsymbol" => restyle(self.argument(), Font::BoldItalic),
            "mathtt" => restyle(self.argument(), Font::Mono),
            "mathsf" => restyle(self.argument(), Font::Text),
            "hat" | "widehat" => MathNode::Accent {
                accent: Accent::Hat,
                base: boxed(self.argument()),
            },
            "tilde" | "widetilde" => MathNode::Accent {
                accent: Accent::Tilde,
                base: boxed(self.argument()),
            },
            "bar" | "overline" => MathNode::Accent {
                accent: Accent::Bar,
                base: boxed(self.argument()),
            },
            "underline" => MathNode::Accent {
                accent: Accent::Underline,
                base: boxed(self.argument()),
            },
            "vec" | "overrightarrow" => MathNode::Accent {
                accent: Accent::Vec,
                base: boxed(self.argument()),
            },
            "dot" => MathNode::Accent {
                accent: Accent::Dot,
                base: boxed(self.argument()),
            },
            "begin" => self.environment(),
            "end" => {
                self.group_text();
                empty_row()
            }
            "," | "thinspace" => MathNode::Space(3),
            ":" | ">" | "medspace" => MathNode::Space(4),
            ";" | "thickspace" => MathNode::Space(5),
            "!" | "negthinspace" => MathNode::Space(0),
            "quad" => MathNode::Space(18),
            "qquad" => MathNode::Space(36),
            "enspace" => MathNode::Space(9),
            " " | "space" | "nobreakspace" => MathNode::Space(4),
            "hspace" | "hspace*" | "kern" => {
                self.group_text();
                MathNode::Space(6)
            }
            "not" => {
                let next = self.argument();
                match next {
                    MathNode::Sym(text, class, font) => MathNode::Sym(negate(&text), class, font),
                    other => MathNode::Row(vec![
                        other,
                        MathNode::Sym("\u{338}".into(), Class::Rel, Font::Roman),
                    ]),
                }
            }
            _ => match lookup(name) {
                Some((text, kind)) => match kind {
                    Kind::Sym(class, font) => MathNode::Sym(text.to_owned(), class, font),
                    Kind::BigOp(limits) => MathNode::Op {
                        text: text.to_owned(),
                        big: true,
                        limits: (!limits).then_some(false),
                    },
                    Kind::Func(limits) => MathNode::Op {
                        text: text.to_owned(),
                        big: false,
                        limits: (!limits).then_some(false),
                    },
                },
                None => MathNode::Error(name.to_owned()),
            },
        }
    }

    fn environment(&mut self) -> MathNode {
        let name = self.group_text();
        let name = name.trim_end_matches('*');
        let mut align: Vec<char> = Vec::new();
        if matches!(name, "array" | "alignat" | "subarray") {
            let spec = self.group_text();
            align = spec
                .chars()
                .filter(|c| matches!(c, 'l' | 'c' | 'r'))
                .collect();
        }
        let rows = self.rows();
        let (left, right) = match name {
            "pmatrix" => ("(", ")"),
            "bmatrix" => ("[", "]"),
            "Bmatrix" => ("{", "}"),
            "vmatrix" => ("|", "|"),
            "Vmatrix" => ("‖", "‖"),
            "cases" | "dcases" => ("{", ""),
            "rcases" => ("", "}"),
            _ => ("", ""),
        };
        let aligned = matches!(
            name,
            "aligned" | "align" | "alignat" | "alignedat" | "split" | "eqnarray" | "flalign"
        );
        if align.is_empty() {
            align = match name {
                "cases" | "dcases" | "rcases" => vec!['l', 'l'],
                _ if aligned => vec!['r', 'l'],
                _ => vec!['c'],
            };
        }
        MathNode::Matrix {
            rows,
            align,
            left: left.into(),
            right: right.into(),
            gap: !aligned,
            display: aligned || matches!(name, "gather" | "gathered" | "equation" | "dcases"),
        }
    }
}

fn attach(nodes: &mut Vec<MathNode>, sup: bool, arg: MathNode) {
    let base = nodes.pop().unwrap_or_else(empty_row);
    let node = match base {
        MathNode::Scripts { base, sup: up, sub } => {
            let (up, sub) = if sup {
                (Some(merge(up, arg)), sub)
            } else {
                (up, Some(merge(sub, arg)))
            };
            MathNode::Scripts { base, sup: up, sub }
        }
        base => {
            let arg = Some(Box::new(arg));
            if sup {
                MathNode::Scripts {
                    base: Box::new(base),
                    sup: arg,
                    sub: None,
                }
            } else {
                MathNode::Scripts {
                    base: Box::new(base),
                    sup: None,
                    sub: arg,
                }
            }
        }
    };
    nodes.push(node);
}

fn merge(old: Option<Box<MathNode>>, new: MathNode) -> Box<MathNode> {
    Box::new(match old {
        Some(old) => MathNode::Row(vec![*old, new]),
        None => new,
    })
}

fn symbol(c: char) -> MathNode {
    let (text, class, font) = match c {
        'a'..='z' | 'A'..='Z' => (c.to_string(), Class::Ord, Font::Italic),
        '+' => ("+".into(), Class::Bin, Font::Roman),
        '-' => ("−".into(), Class::Bin, Font::Roman),
        '*' => ("∗".into(), Class::Bin, Font::Roman),
        '=' | '<' | '>' | ':' => (c.to_string(), Class::Rel, Font::Roman),
        '(' | '[' => (c.to_string(), Class::Open, Font::Roman),
        ')' | ']' => (c.to_string(), Class::Close, Font::Roman),
        ',' | ';' => (c.to_string(), Class::Punct, Font::Roman),
        '~' => (" ".into(), Class::Ord, Font::Roman),
        _ => (c.to_string(), Class::Ord, Font::Roman),
    };
    MathNode::Sym(text, class, font)
}

fn restyle(node: MathNode, font: Font) -> MathNode {
    match node {
        MathNode::Sym(text, class, old) => {
            let keep = old == Font::Roman && matches!(class, Class::Bin | Class::Rel);
            MathNode::Sym(text, class, if keep { old } else { font })
        }
        MathNode::Row(nodes) => {
            MathNode::Row(nodes.into_iter().map(|n| restyle(n, font)).collect())
        }
        MathNode::Scripts { base, sup, sub } => MathNode::Scripts {
            base: Box::new(restyle(*base, font)),
            sup,
            sub,
        },
        other => other,
    }
}

fn negate(s: &str) -> String {
    match s {
        "=" => "≠",
        "<" => "≮",
        ">" => "≯",
        "≤" => "≰",
        "≥" => "≱",
        "∈" => "∉",
        "⊂" => "⊄",
        "⊃" => "⊅",
        "⊆" => "⊈",
        "⊇" => "⊉",
        "≡" => "≢",
        "∼" => "≁",
        "≈" => "≉",
        "≅" => "≇",
        "∣" | "|" => "∤",
        "∥" => "∦",
        _ => return format!("{s}\u{338}"),
    }
    .to_owned()
}

#[derive(Clone, Copy)]
enum Kind {
    Sym(Class, Font),
    BigOp(bool),
    Func(bool),
}

fn lookup(name: &str) -> Option<(&'static str, Kind)> {
    use Class::{Bin, Close, Open, Ord, Punct, Rel};
    use Font::{Italic, Roman};
    let sym = |class| Kind::Sym(class, Roman);
    let it = |class| Kind::Sym(class, Italic);
    Some(match name {
        // Greek letters.
        "alpha" => ("α", it(Ord)),
        "beta" => ("β", it(Ord)),
        "gamma" => ("γ", it(Ord)),
        "delta" => ("δ", it(Ord)),
        "epsilon" => ("ϵ", it(Ord)),
        "varepsilon" => ("ε", it(Ord)),
        "zeta" => ("ζ", it(Ord)),
        "eta" => ("η", it(Ord)),
        "theta" => ("θ", it(Ord)),
        "vartheta" => ("ϑ", it(Ord)),
        "iota" => ("ι", it(Ord)),
        "kappa" => ("κ", it(Ord)),
        "lambda" => ("λ", it(Ord)),
        "mu" => ("μ", it(Ord)),
        "nu" => ("ν", it(Ord)),
        "xi" => ("ξ", it(Ord)),
        "omicron" => ("ο", it(Ord)),
        "pi" => ("π", it(Ord)),
        "varpi" => ("ϖ", it(Ord)),
        "rho" => ("ρ", it(Ord)),
        "varrho" => ("ϱ", it(Ord)),
        "sigma" => ("σ", it(Ord)),
        "varsigma" => ("ς", it(Ord)),
        "tau" => ("τ", it(Ord)),
        "upsilon" => ("υ", it(Ord)),
        "phi" => ("ϕ", it(Ord)),
        "varphi" => ("φ", it(Ord)),
        "chi" => ("χ", it(Ord)),
        "psi" => ("ψ", it(Ord)),
        "omega" => ("ω", it(Ord)),
        "Gamma" => ("Γ", sym(Ord)),
        "Delta" => ("Δ", sym(Ord)),
        "Theta" => ("Θ", sym(Ord)),
        "Lambda" => ("Λ", sym(Ord)),
        "Xi" => ("Ξ", sym(Ord)),
        "Pi" => ("Π", sym(Ord)),
        "Sigma" => ("Σ", sym(Ord)),
        "Upsilon" => ("Υ", sym(Ord)),
        "Phi" => ("Φ", sym(Ord)),
        "Psi" => ("Ψ", sym(Ord)),
        "Omega" => ("Ω", sym(Ord)),
        // Ordinary symbols.
        "infty" => ("∞", sym(Ord)),
        "partial" => ("∂", sym(Ord)),
        "nabla" => ("∇", sym(Ord)),
        "forall" => ("∀", sym(Ord)),
        "exists" => ("∃", sym(Ord)),
        "emptyset" | "varnothing" => ("∅", sym(Ord)),
        "hbar" | "hslash" => ("ℏ", sym(Ord)),
        "ell" => ("ℓ", sym(Ord)),
        "Re" => ("ℜ", sym(Ord)),
        "Im" => ("ℑ", sym(Ord)),
        "aleph" => ("ℵ", sym(Ord)),
        "angle" => ("∠", sym(Ord)),
        "triangle" => ("△", sym(Ord)),
        "prime" => ("′", sym(Ord)),
        "degree" | "circ" => ("∘", sym(Bin)),
        "ldots" | "dots" => ("…", sym(Ord)),
        "cdots" => ("⋯", sym(Ord)),
        "vdots" => ("⋮", sym(Ord)),
        "ddots" => ("⋱", sym(Ord)),
        "surd" => ("√", sym(Ord)),
        "%" => ("%", sym(Ord)),
        "$" => ("$", sym(Ord)),
        "#" => ("#", sym(Ord)),
        "&" => ("&", sym(Ord)),
        "_" => ("_", sym(Ord)),
        "{" | "lbrace" => ("{", sym(Open)),
        "}" | "rbrace" => ("}", sym(Close)),
        "|" | "Vert" => ("‖", sym(Ord)),
        "lVert" => ("‖", sym(Open)),
        "rVert" => ("‖", sym(Close)),
        "lvert" => ("|", sym(Open)),
        "rvert" => ("|", sym(Close)),
        "vert" | "mid" => ("∣", sym(Rel)),
        "backslash" | "setminus" => ("∖", sym(Bin)),
        "langle" => ("⟨", sym(Open)),
        "rangle" => ("⟩", sym(Close)),
        "lfloor" => ("⌊", sym(Open)),
        "rfloor" => ("⌋", sym(Close)),
        "lceil" => ("⌈", sym(Open)),
        "rceil" => ("⌉", sym(Close)),
        "checkmark" => ("✓", sym(Ord)),
        "star" => ("⋆", sym(Bin)),
        "dagger" => ("†", sym(Bin)),
        "ddagger" => ("‡", sym(Bin)),
        "colon" => (":", sym(Punct)),
        // Binary operators.
        "pm" => ("±", sym(Bin)),
        "mp" => ("∓", sym(Bin)),
        "times" => ("×", sym(Bin)),
        "div" => ("÷", sym(Bin)),
        "cdot" | "centerdot" => ("⋅", sym(Bin)),
        "ast" => ("∗", sym(Bin)),
        "bullet" => ("∙", sym(Bin)),
        "oplus" => ("⊕", sym(Bin)),
        "ominus" => ("⊖", sym(Bin)),
        "otimes" => ("⊗", sym(Bin)),
        "oslash" => ("⊘", sym(Bin)),
        "odot" => ("⊙", sym(Bin)),
        "cup" => ("∪", sym(Bin)),
        "cap" => ("∩", sym(Bin)),
        "sqcup" => ("⊔", sym(Bin)),
        "sqcap" => ("⊓", sym(Bin)),
        "vee" | "lor" => ("∨", sym(Bin)),
        "wedge" | "land" => ("∧", sym(Bin)),
        "uplus" => ("⊎", sym(Bin)),
        "wr" => ("≀", sym(Bin)),
        "diamond" => ("⋄", sym(Bin)),
        // Relations.
        "le" | "leq" => ("≤", sym(Rel)),
        "ge" | "geq" => ("≥", sym(Rel)),
        "leqslant" => ("⩽", sym(Rel)),
        "geqslant" => ("⩾", sym(Rel)),
        "ne" | "neq" => ("≠", sym(Rel)),
        "ll" => ("≪", sym(Rel)),
        "gg" => ("≫", sym(Rel)),
        "approx" => ("≈", sym(Rel)),
        "sim" => ("∼", sym(Rel)),
        "simeq" => ("≃", sym(Rel)),
        "cong" => ("≅", sym(Rel)),
        "equiv" => ("≡", sym(Rel)),
        "propto" => ("∝", sym(Rel)),
        "doteq" => ("≐", sym(Rel)),
        "in" => ("∈", sym(Rel)),
        "notin" => ("∉", sym(Rel)),
        "ni" | "owns" => ("∋", sym(Rel)),
        "subset" => ("⊂", sym(Rel)),
        "supset" => ("⊃", sym(Rel)),
        "subseteq" => ("⊆", sym(Rel)),
        "supseteq" => ("⊇", sym(Rel)),
        "parallel" => ("∥", sym(Rel)),
        "perp" => ("⊥", sym(Rel)),
        "vdash" => ("⊢", sym(Rel)),
        "dashv" => ("⊣", sym(Rel)),
        "models" => ("⊨", sym(Rel)),
        "to" | "rightarrow" => ("→", sym(Rel)),
        "gets" | "leftarrow" => ("←", sym(Rel)),
        "leftrightarrow" => ("↔", sym(Rel)),
        "Rightarrow" | "implies" => ("⇒", sym(Rel)),
        "Leftarrow" | "impliedby" => ("⇐", sym(Rel)),
        "Leftrightarrow" | "iff" => ("⇔", sym(Rel)),
        "longrightarrow" => ("⟶", sym(Rel)),
        "longleftarrow" => ("⟵", sym(Rel)),
        "mapsto" => ("↦", sym(Rel)),
        "uparrow" => ("↑", sym(Rel)),
        "downarrow" => ("↓", sym(Rel)),
        "updownarrow" => ("↕", sym(Rel)),
        "nearrow" => ("↗", sym(Rel)),
        "searrow" => ("↘", sym(Rel)),
        "swarrow" => ("↙", sym(Rel)),
        "nwarrow" => ("↖", sym(Rel)),
        // Big operators.
        "sum" => ("∑", Kind::BigOp(true)),
        "prod" => ("∏", Kind::BigOp(true)),
        "coprod" => ("∐", Kind::BigOp(true)),
        "bigcup" => ("⋃", Kind::BigOp(true)),
        "bigcap" => ("⋂", Kind::BigOp(true)),
        "bigvee" => ("⋁", Kind::BigOp(true)),
        "bigwedge" => ("⋀", Kind::BigOp(true)),
        "bigoplus" => ("⨁", Kind::BigOp(true)),
        "bigotimes" => ("⨂", Kind::BigOp(true)),
        "bigodot" => ("⨀", Kind::BigOp(true)),
        "biguplus" => ("⨄", Kind::BigOp(true)),
        "bigsqcup" => ("⨆", Kind::BigOp(true)),
        "int" => ("∫", Kind::BigOp(false)),
        "iint" => ("∬", Kind::BigOp(false)),
        "iiint" => ("∭", Kind::BigOp(false)),
        "oint" => ("∮", Kind::BigOp(false)),
        "oiint" => ("∯", Kind::BigOp(false)),
        // Functions.
        "lim" => ("lim", Kind::Func(true)),
        "limsup" => ("lim sup", Kind::Func(true)),
        "liminf" => ("lim inf", Kind::Func(true)),
        "max" => ("max", Kind::Func(true)),
        "min" => ("min", Kind::Func(true)),
        "sup" => ("sup", Kind::Func(true)),
        "inf" => ("inf", Kind::Func(true)),
        "det" => ("det", Kind::Func(true)),
        "gcd" => ("gcd", Kind::Func(true)),
        "sin" => ("sin", Kind::Func(false)),
        "cos" => ("cos", Kind::Func(false)),
        "tan" => ("tan", Kind::Func(false)),
        "cot" => ("cot", Kind::Func(false)),
        "sec" => ("sec", Kind::Func(false)),
        "csc" => ("csc", Kind::Func(false)),
        "sinh" => ("sinh", Kind::Func(false)),
        "cosh" => ("cosh", Kind::Func(false)),
        "tanh" => ("tanh", Kind::Func(false)),
        "arcsin" => ("arcsin", Kind::Func(false)),
        "arccos" => ("arccos", Kind::Func(false)),
        "arctan" => ("arctan", Kind::Func(false)),
        "log" => ("log", Kind::Func(false)),
        "ln" => ("ln", Kind::Func(false)),
        "exp" => ("exp", Kind::Func(false)),
        "arg" => ("arg", Kind::Func(false)),
        "deg" => ("deg", Kind::Func(false)),
        "mod" | "bmod" => ("mod", Kind::Func(false)),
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
        assert!(matches!(items[0], MathNode::Frac { .. }));
        assert!(matches!(items[2], MathNode::Sqrt { .. }));
    }

    #[test]
    fn parses_accents_and_matrices() {
        let node = parse(r"\hat{x} + \vec{v}");
        assert_eq!(node.plain_text(), "^(x)+→(v)");
        let m = parse(r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}");
        assert_eq!(m.plain_text(), "a,b;c,d");
        let MathNode::Row(items) = &m else { panic!() };
        assert!(matches!(
            &items[0],
            MathNode::Matrix { left, right, .. } if left == "(" && right == ")"
        ));
    }

    #[test]
    fn sup_sub_combine_and_text_preserves_spaces() {
        let node = parse(r"x_a^2 + \text{hello world}");
        assert_eq!(node.plain_text(), "x_a^2+hello world");
        assert_eq!(parse(r"\frac12").plain_text(), "1/2");
        assert_eq!(parse(r"\unknown + 1").plain_text(), "unknown+1");
        assert_eq!(parse(r"\frac{a}").plain_text(), "a/");
    }

    #[test]
    fn big_ops_keep_display_limits_defaults() {
        let sum = parse(r"\sum_{i=1}^n i");
        let MathNode::Row(items) = &sum else { panic!() };
        match &items[0] {
            MathNode::Scripts { base, sup, sub } => {
                assert!(matches!(
                    **base,
                    MathNode::Op {
                        big: true,
                        limits: None,
                        ..
                    }
                ));
                assert!(sup.is_some() && sub.is_some());
            }
            other => panic!("unexpected: {other:?}"),
        }
        let int = parse(r"\int_0^\infty e^{-x} dx = 1");
        let MathNode::Row(items) = &int else { panic!() };
        match &items[0] {
            MathNode::Scripts { base, .. } => {
                assert!(matches!(
                    **base,
                    MathNode::Op {
                        big: true,
                        limits: Some(false),
                        ..
                    }
                ));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn newlines_are_whitespace_not_row_breaks() {
        let node = parse("a = b\n+ c");
        assert_eq!(node.plain_text(), "a=b+c");
    }
}
