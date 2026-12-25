//! 数式の TeX サブセット。外部パーサも TeX エンジンも使わない。

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MathExpr {
    Row(Vec<MathExpr>),
    Ident(String),
    Number(String),
    Operator(String),
    Function(String),
    Roman(String),
    Space(String),
    SubSup {
        base: Box<MathExpr>,
        sub: Option<Box<MathExpr>>,
        sup: Option<Box<MathExpr>>,
    },
    Frac {
        num: Box<MathExpr>,
        den: Box<MathExpr>,
    },
    Sqrt {
        index: Option<Box<MathExpr>>,
        body: Box<MathExpr>,
    },
}

struct Parser<'a> {
    chars: &'a [char],
    i: usize,
    keep_spaces: bool,
}

pub fn parse_tex(src: &str) -> MathExpr {
    let chars: Vec<char> = src.chars().collect();
    let mut parser = Parser {
        chars: &chars,
        i: 0,
        keep_spaces: false,
    };
    flatten(parser.parse_row(None))
}

/// 試験用プレーンテキスト。例: a^2 → a²、\int_0^1 → ∫₀¹、\frac{1}{2} → ½
pub fn plain(src: &str) -> String {
    plain_expr(&parse_tex(src))
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.i).copied()
    }

    fn skip_spaces(&mut self) {
        if self.keep_spaces {
            return;
        }
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.i += 1;
        }
    }

    fn parse_row(&mut self, closer: Option<char>) -> Vec<MathExpr> {
        let mut items = Vec::new();
        loop {
            if !self.keep_spaces {
                self.skip_spaces();
            }
            let Some(c) = self.peek() else {
                break;
            };
            if closer == Some(c) {
                break;
            }
            if c == '^' || c == '_' {
                let base = items.pop().unwrap_or_else(|| MathExpr::Row(Vec::new()));
                items.push(self.attach_scripts(base));
                continue;
            }
            let start = self.i;
            match self.parse_atom() {
                Some(atom) => match self.attach_scripts(atom) {
                    MathExpr::Row(inner) => items.extend(inner),
                    other => items.push(other),
                },
                None => {
                    if self.i == start {
                        break;
                    }
                }
            }
        }
        items
    }

    fn parse_group(&mut self) -> Vec<MathExpr> {
        self.i += 1;
        let items = self.parse_row(Some('}'));
        if self.peek() == Some('}') {
            self.i += 1;
        }
        items
    }

    fn parse_group_or_atom(&mut self) -> MathExpr {
        if !self.keep_spaces {
            self.skip_spaces();
        }
        match self.peek() {
            Some('{') => flatten(self.parse_group()),
            Some(_) => match self.parse_atom() {
                Some(atom) => self.attach_scripts(atom),
                None => MathExpr::Row(Vec::new()),
            },
            None => MathExpr::Row(Vec::new()),
        }
    }

    fn parse_atom(&mut self) -> Option<MathExpr> {
        let c = self.peek()?;
        match c {
            '{' => Some(flatten(self.parse_group())),
            '}' => None,
            '\\' => self.parse_command(),
            '^' | '_' => None,
            c if c.is_whitespace() => {
                if self.keep_spaces {
                    self.i += 1;
                    Some(MathExpr::Space(" ".into()))
                } else {
                    None
                }
            }
            c if c.is_ascii_digit()
                || (c == '.'
                    && self
                        .chars
                        .get(self.i + 1)
                        .is_some_and(|d| d.is_ascii_digit())) =>
            {
                Some(self.parse_number())
            }
            c if c.is_alphabetic() => {
                self.i += 1;
                Some(self.char_atom(c))
            }
            _ => {
                self.i += 1;
                Some(MathExpr::Operator(c.to_string()))
            }
        }
    }

    fn parse_number(&mut self) -> MathExpr {
        let mut s = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || c == '.' {
                s.push(c);
                self.i += 1;
            } else {
                break;
            }
        }
        MathExpr::Number(s)
    }

    fn char_atom(&self, c: char) -> MathExpr {
        if c.is_ascii_digit() {
            MathExpr::Number(c.to_string())
        } else if c.is_alphabetic() {
            MathExpr::Ident(c.to_string())
        } else {
            MathExpr::Operator(c.to_string())
        }
    }

    fn attach_scripts(&mut self, base: MathExpr) -> MathExpr {
        let mut sub = None;
        let mut sup = None;
        loop {
            self.skip_spaces();
            match self.peek() {
                Some('_') if sub.is_none() => {
                    self.i += 1;
                    sub = Some(Box::new(self.parse_script_arg()));
                }
                Some('^') if sup.is_none() => {
                    self.i += 1;
                    sup = Some(Box::new(self.parse_script_arg()));
                }
                _ => break,
            }
        }
        if sub.is_none() && sup.is_none() {
            base
        } else {
            MathExpr::SubSup {
                base: Box::new(base),
                sub,
                sup,
            }
        }
    }

    fn parse_script_arg(&mut self) -> MathExpr {
        self.skip_spaces();
        match self.peek() {
            Some('{') => flatten(self.parse_group()),
            Some('\\') => self.parse_command().unwrap_or_else(|| MathExpr::Row(Vec::new())),
            Some(c) if c != '}' && c != '^' && c != '_' => {
                self.i += 1;
                self.char_atom(c)
            }
            _ => MathExpr::Row(Vec::new()),
        }
    }

    fn parse_command(&mut self) -> Option<MathExpr> {
        if self.peek() != Some('\\') {
            return None;
        }
        self.i += 1;
        let Some(c) = self.peek() else {
            return None;
        };
        if c.is_ascii_alphabetic() {
            let mut name = String::new();
            while let Some(ch) = self.peek() {
                if ch.is_ascii_alphabetic() {
                    name.push(ch);
                    self.i += 1;
                } else {
                    break;
                }
            }
            self.dispatch_named(&name)
        } else {
            self.i += 1;
            match c {
                ',' | ';' | ':' => Some(MathExpr::Space(" ".into())),
                '!' => None,
                '{' => Some(MathExpr::Operator("{".into())),
                '}' => Some(MathExpr::Operator("}".into())),
                _ => Some(MathExpr::Operator(c.to_string())),
            }
        }
    }

    fn dispatch_named(&mut self, name: &str) -> Option<MathExpr> {
        match name {
            "frac" => {
                let num = Box::new(self.parse_group_or_atom());
                let den = Box::new(self.parse_group_or_atom());
                Some(MathExpr::Frac { num, den })
            }
            "sqrt" => Some(self.parse_sqrt()),
            "left" | "right" => self.take_delimiter(),
            "mathrm" => Some(romanize(self.parse_group_or_atom())),
            "text" => {
                self.skip_spaces();
                let old = self.keep_spaces;
                self.keep_spaces = true;
                let inner = if self.peek() == Some('{') {
                    flatten(self.parse_group())
                } else {
                    match self.parse_atom() {
                        Some(atom) => self.attach_scripts(atom),
                        None => MathExpr::Row(Vec::new()),
                    }
                };
                self.keep_spaces = old;
                Some(romanize(inner))
            }
            "quad" => Some(MathExpr::Space(" ".into())),
            "sin" | "cos" | "tan" | "log" | "ln" | "exp" | "lim" | "max" | "min" => {
                Some(MathExpr::Function(name.to_string()))
            }
            _ => {
                if let Some(expr) = greek_or_symbol(name) {
                    return Some(expr);
                }
                let mut items = vec![MathExpr::Roman(name.to_string())];
                self.skip_spaces();
                if self.peek() == Some('{') {
                    items.extend(self.parse_group());
                }
                Some(flatten(items))
            }
        }
    }

    fn parse_sqrt(&mut self) -> MathExpr {
        self.skip_spaces();
        let index = if self.peek() == Some('[') {
            self.i += 1;
            let inner = self.parse_row(Some(']'));
            if self.peek() == Some(']') {
                self.i += 1;
            }
            Some(Box::new(flatten(inner)))
        } else {
            None
        };
        let body = Box::new(self.parse_group_or_atom());
        MathExpr::Sqrt { index, body }
    }

    fn take_delimiter(&mut self) -> Option<MathExpr> {
        self.skip_spaces();
        match self.peek() {
            Some('.') => {
                self.i += 1;
                None
            }
            Some('\\') => self.parse_command(),
            Some(c) => {
                self.i += 1;
                Some(MathExpr::Operator(c.to_string()))
            }
            None => None,
        }
    }
}

fn flatten(mut items: Vec<MathExpr>) -> MathExpr {
    if items.len() == 1 {
        if let Some(expr) = items.pop() {
            return expr;
        }
    }
    MathExpr::Row(items)
}

fn romanize(expr: MathExpr) -> MathExpr {
    match expr {
        MathExpr::Ident(s) | MathExpr::Function(s) => MathExpr::Roman(s),
        MathExpr::Row(items) => MathExpr::Row(items.into_iter().map(romanize).collect()),
        MathExpr::SubSup { base, sub, sup } => MathExpr::SubSup {
            base: Box::new(romanize(*base)),
            sub: sub.map(|e| Box::new(romanize(*e))),
            sup: sup.map(|e| Box::new(romanize(*e))),
        },
        MathExpr::Frac { num, den } => MathExpr::Frac {
            num: Box::new(romanize(*num)),
            den: Box::new(romanize(*den)),
        },
        MathExpr::Sqrt { index, body } => MathExpr::Sqrt {
            index: index.map(|e| Box::new(romanize(*e))),
            body: Box::new(romanize(*body)),
        },
        other => other,
    }
}

fn greek_or_symbol(name: &str) -> Option<MathExpr> {
    let ident = match name {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ε",
        "theta" => "θ",
        "lambda" => "λ",
        "mu" => "μ",
        "pi" => "π",
        "sigma" => "σ",
        "phi" => "φ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Phi" => "Φ",
        "Omega" => "Ω",
        _ => "",
    };
    if !ident.is_empty() {
        return Some(MathExpr::Ident(ident.into()));
    }
    let op = match name {
        "int" => "∫",
        "sum" => "∑",
        "prod" => "∏",
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "pm" => "±",
        "times" => "×",
        "cdot" => "·",
        "div" => "÷",
        "leq" => "≤",
        "geq" => "≥",
        "neq" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "in" => "∈",
        "subset" => "⊂",
        "rightarrow" | "to" => "→",
        "leftarrow" => "←",
        "Rightarrow" => "⇒",
        "ldots" => "…",
        "cdots" => "⋯",
        "ell" => "ℓ",
        _ => return None,
    };
    Some(MathExpr::Operator(op.into()))
}

fn plain_expr(expr: &MathExpr) -> String {
    match expr {
        MathExpr::Row(items) => plain_row(items),
        MathExpr::Ident(s)
        | MathExpr::Number(s)
        | MathExpr::Operator(s)
        | MathExpr::Function(s)
        | MathExpr::Roman(s)
        | MathExpr::Space(s) => s.clone(),
        MathExpr::SubSup { base, sub, sup } => {
            let mut s = plain_expr(base);
            if let Some(sub) = sub {
                s.push_str(&script_plain(&plain_expr(sub), false));
            }
            if let Some(sup) = sup {
                s.push_str(&script_plain(&plain_expr(sup), true));
            }
            s
        }
        MathExpr::Frac { num, den } => {
            let n = plain_expr(num);
            let d = plain_expr(den);
            if let Some(sym) = vulgar_fraction(&n, &d) {
                sym.to_string()
            } else {
                format!("{n}/{d}")
            }
        }
        MathExpr::Sqrt { index, body } => {
            let b = plain_expr(body);
            match index {
                None => format!("√{b}"),
                Some(idx) => {
                    let i = plain_expr(idx);
                    let mapped = script_plain(&i, true);
                    if mapped.starts_with('^') {
                        format!("{i}√{b}")
                    } else {
                        format!("{mapped}√{b}")
                    }
                }
            }
        }
    }
}

fn needs_fn_space(expr: &MathExpr) -> bool {
    matches!(
        expr,
        MathExpr::Ident(_)
            | MathExpr::Number(_)
            | MathExpr::Frac { .. }
            | MathExpr::Sqrt { .. }
            | MathExpr::SubSup { .. }
    )
}

fn plain_row(items: &[MathExpr]) -> String {
    let mut s = String::new();
    for (i, item) in items.iter().enumerate() {
        if i > 0 && matches!(items[i - 1], MathExpr::Function(_)) && needs_fn_space(item) {
            s.push(' ');
        }
        s.push_str(&plain_expr(item));
    }
    s
}

fn script_plain(text: &str, sup: bool) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut mapped = String::new();
    let mut ok = true;
    for c in text.chars() {
        if let Some(m) = map_script(c, sup) {
            mapped.push(m);
        } else {
            ok = false;
            break;
        }
    }
    if ok {
        mapped
    } else if text.chars().count() == 1 {
        if sup {
            format!("^{text}")
        } else {
            format!("_{text}")
        }
    } else if sup {
        format!("^{{{text}}}")
    } else {
        format!("_{{{text}}}")
    }
}

fn map_script(c: char, sup: bool) -> Option<char> {
    if sup {
        Some(match c {
            '0' => '⁰',
            '1' => '¹',
            '2' => '²',
            '3' => '³',
            '4' => '⁴',
            '5' => '⁵',
            '6' => '⁶',
            '7' => '⁷',
            '8' => '⁸',
            '9' => '⁹',
            '+' => '⁺',
            '-' => '⁻',
            '(' => '⁽',
            ')' => '⁾',
            'n' => 'ⁿ',
            'i' => 'ⁱ',
            _ => return None,
        })
    } else {
        Some(match c {
            '0' => '₀',
            '1' => '₁',
            '2' => '₂',
            '3' => '₃',
            '4' => '₄',
            '5' => '₅',
            '6' => '₆',
            '7' => '₇',
            '8' => '₈',
            '9' => '₉',
            '+' => '₊',
            '-' => '₋',
            '(' => '₍',
            ')' => '₎',
            _ => return None,
        })
    }
}

fn vulgar_fraction(num: &str, den: &str) -> Option<char> {
    Some(match (num, den) {
        ("1", "2") => '½',
        ("1", "3") => '⅓',
        ("2", "3") => '⅔',
        ("1", "4") => '¼',
        ("3", "4") => '¾',
        ("1", "5") => '⅕',
        ("2", "5") => '⅖',
        ("3", "5") => '⅗',
        ("4", "5") => '⅘',
        ("1", "6") => '⅙',
        ("5", "6") => '⅚',
        ("1", "8") => '⅛',
        ("3", "8") => '⅜',
        ("5", "8") => '⅝',
        ("7", "8") => '⅞',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_is_safe() {
        assert_eq!(parse_tex(""), MathExpr::Row(Vec::new()));
        assert_eq!(plain(""), "");
    }

    #[test]
    fn superscripts_use_unicode() {
        assert_eq!(plain("a^2+b^2=c^2"), "a²+b²=c²");
    }

    #[test]
    fn integral_sub_sup_and_frac() {
        let s = plain(r"\int_0^1 x\,dx = \frac{1}{2}");
        assert!(s.contains("∫₀¹"), "{s}");
        assert!(s.contains("x dx") || s.contains("x  dx"), "{s}");
        assert!(s.contains('½') || s.contains("1/2"), "{s}");
    }

    #[test]
    fn frac_plain_joins_with_slash() {
        assert_eq!(plain(r"\frac{a}{b}"), "a/b");
    }

    #[test]
    fn sqrt_plain_uses_radical() {
        let s = plain(r"\sqrt{2}");
        assert!(s.contains('√'), "{s}");
        assert!(s.contains('2'), "{s}");
    }

    #[test]
    fn greek_letters() {
        assert_eq!(plain(r"\alpha\beta"), "αβ");
    }

    #[test]
    fn sin_keeps_function_name() {
        let s = plain(r"\sin x");
        assert!(s.contains("sin"), "{s}");
    }

    #[test]
    fn mathrm_is_roman() {
        let s = plain(r"\mathrm{ab}");
        assert!(s.contains("ab"), "{s}");
    }

    #[test]
    fn left_right_keep_delimiters() {
        assert_eq!(plain(r"\left(\right)"), "()");
        assert_eq!(plain(r"\left\{x\right\}"), "{x}");
        assert_eq!(plain(r"\left.\right."), "");
    }

    #[test]
    fn unknown_command_does_not_panic() {
        let s = plain(r"\fooBar");
        assert!(s.contains("fooBar"), "{s}");
        let s = plain(r"\fooBar{z}");
        assert!(s.contains("fooBar"), "{s}");
        assert!(s.contains('z'), "{s}");
    }

    #[test]
    fn consecutive_sub_sup_share_base() {
        assert_eq!(
            parse_tex(r"\int_0^1"),
            MathExpr::SubSup {
                base: Box::new(MathExpr::Operator("∫".into())),
                sub: Some(Box::new(MathExpr::Number("0".into()))),
                sup: Some(Box::new(MathExpr::Number("1".into()))),
            }
        );
        assert_eq!(plain(r"\int_0^1"), "∫₀¹");
    }

    #[test]
    fn text_keeps_spaces() {
        assert_eq!(plain(r"\text{hello world}"), "hello world");
    }

    #[test]
    fn common_symbols_and_uppercase_greek() {
        assert_eq!(plain(r"\Gamma\Delta\sum\prod\infty\pm\times\leq\neq\to"), "ΓΔ∑∏∞±×≤≠→");
        assert_eq!(plain(r"\partial\nabla\cdot\div\geq\approx\equiv\in\subset\leftarrow\Rightarrow\ldots\cdots\ell"), "∂∇·÷≥≈≡∈⊂←⇒…⋯ℓ");
        assert_eq!(plain(r"\sqrt[3]{8}"), "³√8");
    }
}
