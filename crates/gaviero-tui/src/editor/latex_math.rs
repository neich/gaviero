//! LaTeX math → one line of Unicode, for the `.tex` preview.
//!
//! An approximation in the spirit of vimtex's conceal and pylatexenc's
//! `latex2text`: symbols become their Unicode characters, `^` / `_` use the
//! superscript / subscript letters when every character has one (else
//! `^(…)`), `\frac{a}{b}` reads `a/b`, `\sqrt{x}` reads `√x`. Nothing is laid
//! out in two dimensions. Accents (`\hat{x}`) keep only their base: the
//! preview draws one char per cell, and a combining mark would overwrite it.

/// Convert the body of a formula (without its `$` / `\[` delimiters).
pub fn to_unicode(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut parser = Math {
        s: &chars,
        i: 0,
        envs: 0,
    };
    let out = parser.seq(None);
    collapse_spaces(&out)
}

struct Math<'a> {
    s: &'a [char],
    i: usize,
    /// `\begin{…}` nesting (matrices, cases): `\\` there separates rows.
    envs: usize,
}

impl Math<'_> {
    fn peek(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }

    /// Everything up to `close` (consumed) or the end of the input.
    fn seq(&mut self, close: Option<char>) -> String {
        let mut out = String::new();
        while let Some(c) = self.peek() {
            if Some(c) == close {
                self.i += 1;
                return out;
            }
            self.i += 1;
            match c {
                '{' => out.push_str(&self.seq(Some('}'))),
                '}' => {} // unbalanced: drop it
                '^' | '_' => {
                    let arg = self.atom();
                    out.push_str(&script(&arg, c == '^'));
                }
                '\\' => out.push_str(&self.command()),
                '&' | '~' => out.push(' '),
                '*' => out.push('∗'),
                '\'' => out.push('′'),
                c if c.is_whitespace() => out.push(' '),
                c => out.push(c),
            }
        }
        out
    }

    /// One argument: a `{group}`, a command, or a single character.
    fn atom(&mut self) -> String {
        while self.peek().is_some_and(char::is_whitespace) {
            self.i += 1;
        }
        let Some(c) = self.peek() else {
            return String::new();
        };
        self.i += 1;
        match c {
            '{' => self.seq(Some('}')),
            '\\' => self.command(),
            '\'' => "′".to_string(),
            c => c.to_string(),
        }
    }

    /// A `[…]` optional argument right here, if any.
    fn optional(&mut self) -> Option<String> {
        let save = self.i;
        while self.peek().is_some_and(char::is_whitespace) {
            self.i += 1;
        }
        if self.peek() != Some('[') {
            self.i = save;
            return None;
        }
        self.i += 1;
        let start = self.i;
        while self.peek().is_some_and(|c| c != ']') {
            self.i += 1;
        }
        let inner: String = self.s[start..self.i].iter().collect();
        self.i = (self.i + 1).min(self.s.len());
        Some(to_unicode(&inner))
    }

    /// The command after a `\` (already consumed).
    fn command(&mut self) -> String {
        let Some(first) = self.peek() else {
            return String::new();
        };
        let name: String = if first.is_ascii_alphabetic() {
            let start = self.i;
            while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
                self.i += 1;
            }
            self.s[start..self.i].iter().collect()
        } else {
            self.i += 1;
            first.to_string()
        };
        match name.as_str() {
            "frac" | "dfrac" | "tfrac" | "cfrac" => {
                let (a, b) = (self.atom(), self.atom());
                format!("{}/{}", paren(&a), paren(&b))
            }
            "binom" | "dbinom" | "tbinom" => {
                let (n, k) = (self.atom(), self.atom());
                format!("C({n}, {k})")
            }
            "sqrt" => {
                let index = self.optional();
                let arg = self.atom();
                let root = match index.as_deref() {
                    None | Some("") => "√".to_string(),
                    Some("3") => "∛".to_string(),
                    Some("4") => "∜".to_string(),
                    Some(n) => format!("{}√", script(n, true)),
                };
                format!("{root}{}", paren(&arg))
            }
            "mathbb" | "Bbb" => self.atom().chars().map(double_struck).collect(),
            // Font, accent and box commands: their argument is what shows.
            "mathrm" | "mathit" | "mathbf" | "mathsf" | "mathtt" | "mathcal" | "mathscr"
            | "mathfrak" | "boldsymbol" | "bm" | "text" | "textrm" | "textit" | "textbf"
            | "textsf" | "texttt" | "textnormal" | "mbox" | "operatorname" | "hat" | "bar"
            | "vec" | "tilde" | "dot" | "ddot" | "widehat" | "widetilde" | "overline"
            | "underline" | "overrightarrow" | "overleftarrow" | "mathring" | "check"
            | "breve" | "acute" | "grave" | "ensuremath" | "underbrace" | "overbrace" => {
                self.atom()
            }
            "left" | "right" | "middle" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr"
            | "Bigl" | "Bigr" | "biggl" | "biggr" | "Biggl" | "Biggr" => {
                // `\left.` is an invisible delimiter.
                if self.peek() == Some('.') {
                    self.i += 1;
                }
                String::new()
            }
            "label" | "tag" | "eqref" | "ref" | "hspace" | "vspace" | "phantom" | "hphantom"
            | "vphantom" => {
                self.atom();
                String::new()
            }
            "nonumber" | "notag" | "displaystyle" | "textstyle" | "scriptstyle"
            | "scriptscriptstyle" | "limits" | "nolimits" | "!" | "allowbreak" => String::new(),
            "," | ":" | ";" | ">" | " " | "quad" | "qquad" | "enspace" | "thinspace" => {
                " ".to_string()
            }
            "\\" | "cr" => {
                if self.envs > 0 {
                    ROW_BREAK.to_string()
                } else {
                    " ".to_string()
                }
            }
            "begin" => {
                let env = self.atom();
                self.envs += 1;
                if env == "array" {
                    self.atom(); // column spec
                }
                match env.trim_end_matches('*') {
                    "pmatrix" => "(",
                    "bmatrix" => "[",
                    "Bmatrix" => "{",
                    "vmatrix" => "|",
                    "Vmatrix" => "‖",
                    "cases" => "{ ",
                    _ => "",
                }
                .to_string()
            }
            "end" => {
                let env = self.atom();
                self.envs = self.envs.saturating_sub(1);
                match env.trim_end_matches('*') {
                    "pmatrix" => ")",
                    "bmatrix" => "]",
                    "Bmatrix" => "}",
                    "vmatrix" => "|",
                    "Vmatrix" => "‖",
                    _ => "",
                }
                .to_string()
            }
            "not" => {
                let next = self.atom();
                match next.as_str() {
                    "=" => "≠",
                    "∈" => "∉",
                    "≡" => "≢",
                    "⊂" => "⊄",
                    "⊆" => "⊈",
                    "∼" => "≁",
                    "≤" => "≰",
                    "≥" => "≱",
                    "∃" => "∄",
                    _ => return format!("¬{next}"),
                }
                .to_string()
            }
            "pmod" => format!(" (mod {})", self.atom()),
            "bmod" | "mod" => " mod ".to_string(),
            name => match symbol(name) {
                Some(s) => s.to_string(),
                None if is_function_name(name) => name.to_string(),
                None => format!("\\{name}"),
            },
        }
    }
}

/// `s` as a fraction or root operand: bare when it is one token, else in
/// parentheses so `\frac{n+1}{2}` reads `(n+1)/2`.
fn paren(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() <= 1 || s.chars().all(|c| c.is_alphanumeric() || c == '.') {
        s.to_string()
    } else {
        format!("({s})")
    }
}

/// `arg` as a superscript (`sup`) or subscript: Unicode script characters
/// when every character has one, else `^x` / `^(…)`.
fn script(arg: &str, sup: bool) -> String {
    let arg: String = arg.chars().filter(|c| !c.is_whitespace()).collect();
    if arg.is_empty() {
        return String::new();
    }
    // Primes are already raised.
    if arg.chars().all(|c| matches!(c, '′' | '″' | '‴')) {
        return arg;
    }
    let mapped: Option<String> = arg
        .chars()
        .map(|c| if sup { superscript(c) } else { subscript(c) })
        .collect();
    match mapped {
        Some(s) => s,
        None => {
            let mark = if sup { '^' } else { '_' };
            if arg.chars().count() == 1 {
                format!("{mark}{arg}")
            } else {
                format!("{mark}({arg})")
            }
        }
    }
}

fn superscript(c: char) -> Option<char> {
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
        '-' | '−' => '⁻',
        '=' => '⁼',
        '(' => '⁽',
        ')' => '⁾',
        'a' => 'ᵃ',
        'b' => 'ᵇ',
        'c' => 'ᶜ',
        'd' => 'ᵈ',
        'e' => 'ᵉ',
        'f' => 'ᶠ',
        'g' => 'ᵍ',
        'h' => 'ʰ',
        'i' => 'ⁱ',
        'j' => 'ʲ',
        'k' => 'ᵏ',
        'l' => 'ˡ',
        'm' => 'ᵐ',
        'n' => 'ⁿ',
        'o' => 'ᵒ',
        'p' => 'ᵖ',
        'r' => 'ʳ',
        's' => 'ˢ',
        't' => 'ᵗ',
        'u' => 'ᵘ',
        'v' => 'ᵛ',
        'w' => 'ʷ',
        'x' => 'ˣ',
        'y' => 'ʸ',
        'z' => 'ᶻ',
        'A' => 'ᴬ',
        'B' => 'ᴮ',
        'D' => 'ᴰ',
        'E' => 'ᴱ',
        'G' => 'ᴳ',
        'H' => 'ᴴ',
        'I' => 'ᴵ',
        'J' => 'ᴶ',
        'K' => 'ᴷ',
        'L' => 'ᴸ',
        'M' => 'ᴹ',
        'N' => 'ᴺ',
        'O' => 'ᴼ',
        'P' => 'ᴾ',
        'R' => 'ᴿ',
        'T' => 'ᵀ',
        'U' => 'ᵁ',
        'V' => 'ⱽ',
        'W' => 'ᵂ',
        'β' => 'ᵝ',
        'γ' => 'ᵞ',
        'δ' => 'ᵟ',
        'θ' => 'ᶿ',
        'φ' | 'ϕ' => 'ᵠ',
        'χ' => 'ᵡ',
        '′' => '′',
        _ => return None,
    })
}

fn subscript(c: char) -> Option<char> {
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
        '-' | '−' => '₋',
        '=' => '₌',
        '(' => '₍',
        ')' => '₎',
        'a' => 'ₐ',
        'e' => 'ₑ',
        'h' => 'ₕ',
        'i' => 'ᵢ',
        'j' => 'ⱼ',
        'k' => 'ₖ',
        'l' => 'ₗ',
        'm' => 'ₘ',
        'n' => 'ₙ',
        'o' => 'ₒ',
        'p' => 'ₚ',
        'r' => 'ᵣ',
        's' => 'ₛ',
        't' => 'ₜ',
        'u' => 'ᵤ',
        'v' => 'ᵥ',
        'x' => 'ₓ',
        'β' => 'ᵦ',
        'γ' => 'ᵧ',
        'ρ' => 'ᵨ',
        'φ' | 'ϕ' => 'ᵩ',
        'χ' => 'ᵪ',
        _ => return None,
    })
}

/// `\mathbb` letters; anything else stays as it is.
fn double_struck(c: char) -> char {
    match c {
        'C' => 'ℂ',
        'H' => 'ℍ',
        'N' => 'ℕ',
        'P' => 'ℙ',
        'Q' => 'ℚ',
        'R' => 'ℝ',
        'Z' => 'ℤ',
        'A'..='Z' => char::from_u32(0x1D538 + (c as u32 - 'A' as u32)).unwrap_or(c),
        '1' => '𝟙',
        c => c,
    }
}

fn is_function_name(name: &str) -> bool {
    matches!(
        name,
        "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "arcsin" | "arccos" | "arctan" | "sinh"
            | "cosh" | "tanh" | "coth" | "log" | "ln" | "lg" | "exp" | "lim" | "liminf"
            | "limsup" | "sup" | "inf" | "max" | "min" | "det" | "dim" | "ker" | "deg" | "gcd"
            | "lcm" | "arg" | "Pr" | "hom" | "tr" | "rank" | "argmax" | "argmin"
    )
}

/// Unicode for a math symbol command (without its backslash).
fn symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        // Greek
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ϵ",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "ϕ",
        "varphi" => "φ",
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
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        // Relations
        "leq" | "le" => "≤",
        "geq" | "ge" => "≥",
        "leqslant" => "⩽",
        "geqslant" => "⩾",
        "neq" | "ne" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "ll" => "≪",
        "gg" => "≫",
        "lesssim" => "≲",
        "gtrsim" => "≳",
        "prec" => "≺",
        "succ" => "≻",
        "preceq" => "⪯",
        "succeq" => "⪰",
        "subset" => "⊂",
        "supset" => "⊃",
        "subseteq" => "⊆",
        "supseteq" => "⊇",
        "subsetneq" => "⊊",
        "supsetneq" => "⊋",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "perp" => "⊥",
        "parallel" => "∥",
        "mid" => "∣",
        "vdash" => "⊢",
        "models" => "⊨",
        "doteq" => "≐",
        "asymp" => "≍",
        // Binary operators
        "pm" => "±",
        "mp" => "∓",
        "times" => "×",
        "div" => "÷",
        "cdot" => "⋅",
        "ast" => "∗",
        "star" => "⋆",
        "circ" => "∘",
        "bullet" => "∙",
        "oplus" => "⊕",
        "ominus" => "⊖",
        "otimes" => "⊗",
        "odot" => "⊙",
        "cup" => "∪",
        "cap" => "∩",
        "setminus" => "∖",
        "wedge" | "land" => "∧",
        "vee" | "lor" => "∨",
        "neg" | "lnot" => "¬",
        "sqcup" => "⊔",
        "sqcap" => "⊓",
        "uplus" => "⊎",
        "dagger" => "†",
        "ddagger" => "‡",
        // Arrows
        "to" | "rightarrow" => "→",
        "leftarrow" | "gets" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" => "⇔",
        "implies" => "⟹",
        "impliedby" => "⟸",
        "iff" => "⟺",
        "mapsto" => "↦",
        "longrightarrow" => "⟶",
        "longleftarrow" => "⟵",
        "longmapsto" => "⟼",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "updownarrow" => "↕",
        "Uparrow" => "⇑",
        "Downarrow" => "⇓",
        "nearrow" => "↗",
        "searrow" => "↘",
        "hookrightarrow" => "↪",
        "hookleftarrow" => "↩",
        "rightleftharpoons" => "⇌",
        // Big operators
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "bigcup" => "⋃",
        "bigcap" => "⋂",
        "bigoplus" => "⨁",
        "bigotimes" => "⨂",
        "bigvee" => "⋁",
        "bigwedge" => "⋀",
        "bigsqcup" => "⨆",
        // Delimiters
        "langle" => "⟨",
        "rangle" => "⟩",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "lvert" | "rvert" | "vert" => "|",
        "lVert" | "rVert" | "Vert" | "|" => "‖",
        "{" | "lbrace" => "{",
        "}" | "rbrace" => "}",
        // Misc
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "emptyset" | "varnothing" => "∅",
        "angle" => "∠",
        "triangle" => "△",
        "aleph" => "ℵ",
        "beth" => "ℶ",
        "hbar" => "ℏ",
        "ell" => "ℓ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "wp" => "℘",
        "prime" => "′",
        "backslash" | "setminusbackslash" => "\\",
        "top" => "⊤",
        "bot" => "⊥",
        "ldots" | "dots" | "dotsc" | "dotsb" => "…",
        "cdots" => "⋯",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "therefore" => "∴",
        "because" => "∵",
        "qed" | "blacksquare" => "∎",
        "square" | "Box" => "□",
        "diamond" => "⋄",
        "checkmark" => "✓",
        "degree" => "°",
        "colon" => ":",
        "surd" => "√",
        "%" => "%",
        "&" => "&",
        "$" => "$",
        "#" => "#",
        "_" => "_",
        _ => return None,
    })
}

/// Stands for a matrix row break until `collapse_spaces` writes it as `; `.
const ROW_BREAK: char = '\u{1}';

/// Runs of spaces become one; no space at either end; matrix rows `a; b`.
fn collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == ROW_BREAK {
            let kept = out.trim_end().len();
            out.truncate(kept);
            out.push_str("; ");
            continue;
        }
        if c == ' ' && (out.is_empty() || out.ends_with(' ')) {
            continue;
        }
        out.push(c);
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::to_unicode;

    #[test]
    fn symbols_scripts_and_spacing() {
        assert_eq!(to_unicode(r"\alpha + \beta \leq \gamma"), "α + β ≤ γ");
        assert_eq!(to_unicode("x^2 + y_i"), "x² + yᵢ");
        assert_eq!(to_unicode(r"E = mc^2 \quad \forall x \in \mathbb{R}"), "E = mc² ∀ x ∈ ℝ");
        assert_eq!(to_unicode(r"\int_0^\infty e^{-x}\,dx = 1"), "∫₀^∞ e⁻ˣ dx = 1");
        assert_eq!(to_unicode(r"a &= b + c \\ d &\to \infty"), "a = b + c d → ∞");
        assert_eq!(to_unicode("f'(x)"), "f′(x)");
    }

    #[test]
    fn fractions_roots_and_big_operators() {
        assert_eq!(to_unicode(r"\sum_{i=0}^{n} i = \frac{n(n+1)}{2}"), "∑ᵢ₌₀ⁿ i = (n(n+1))/2");
        assert_eq!(to_unicode(r"\frac{a}{b}"), "a/b");
        assert_eq!(to_unicode(r"\frac12"), "1/2");
        assert_eq!(to_unicode(r"\sqrt{x^2+y^2}"), "√(x²+y²)");
        assert_eq!(to_unicode(r"\sqrt[3]{x}"), "∛x");
        assert_eq!(to_unicode(r"\binom{n}{k}"), "C(n, k)");
    }

    #[test]
    fn scripts_without_unicode_forms_fall_back() {
        assert_eq!(to_unicode("x_{qz}"), "x_(qz)");
        assert_eq!(to_unicode("x_q"), "x_q");
        assert_eq!(to_unicode(r"e^{i\pi}"), "e^(iπ)");
    }

    #[test]
    fn delimiters_fonts_matrices_and_unknown_commands() {
        assert_eq!(to_unicode(r"\left( \frac{a}{b} \right)"), "( a/b )");
        assert_eq!(to_unicode(r"\left. x \right|"), "x |");
        assert_eq!(to_unicode(r"\mathrm{d}x \text{ for all } x"), "dx for all x");
        assert_eq!(to_unicode(r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}"), "( 1 2; 3 4 )");
        assert_eq!(to_unicode(r"a \not= b, x \not\in A"), "a ≠ b, x ∉ A");
        assert_eq!(to_unicode(r"\sin x + \foo"), "sin x + \\foo");
        assert_eq!(to_unicode(r"x = 1 \label{eq:one}\nonumber"), "x = 1");
        assert_eq!(to_unicode("a*b"), "a∗b");
    }

    #[test]
    fn broken_input_does_not_panic() {
        for src in ["", "{", "}", "x^", r"\frac{a}", r"\sqrt[", r"\", "a_{", r"\left"] {
            let _ = to_unicode(src);
        }
    }
}
