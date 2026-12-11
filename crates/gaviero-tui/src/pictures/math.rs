//! Equations as pictures: LaTeX display math, typeset by RaTeX. It runs in a
//! [`Job`](super::Job), off the main thread.
//!
//! RaTeX reads one formula, not a document: [`normalise`] takes out what only
//! a document has (numbers, labels, environments), [`collect_macros`] hands
//! it the document's own commands.

use image::ExtendedColorType;
use ratex_layout::{LayoutOptions, to_display_list, validate_layout};
use ratex_render::{RenderOptions, render_to_png};
use ratex_types::color::Color;
use ratex_types::math_style::MathStyle;

use super::{Image, image_file, kitty};
use crate::editor::latex_preview::without_comments;
use crate::theme;

/// Letter size, in rows of text.
const EM_PER_CELL: f32 = 0.9;

/// Smallest size an equation shrinks to when it is too wide. Below it the
/// Unicode text reads better.
const MIN_SCALE: f32 = 0.6;

/// Pixels left free around the equation.
const PADDING: f32 = 2.0;

/// Most bytes of macro definitions.
const MAX_MACROS: usize = 64 * 1024;

/// Typeset `latex`, at most `max_cols - 2` columns wide (it is drawn two
/// columns in).
pub(super) fn typeset(latex: &str, max_cols: u16, cell_px: (u16, u16)) -> Result<Image, String> {
    let ast = ratex_parser::parser::parse(latex).map_err(|e| e.to_string())?;
    let options = LayoutOptions::default().with_style(MathStyle::Display).with_color(text_color());
    let laid_out = ratex_layout::layout(&ast, &options);
    validate_layout(&laid_out)?;
    let list = to_display_list(&laid_out);
    let (em_w, em_h) = (list.width as f32, (list.height + list.depth) as f32);
    if !(em_w > 0.0 && em_h > 0.0) {
        return Err("empty".to_string());
    }

    let (cell_w, cell_h) = (u32::from(cell_px.0), u32::from(cell_px.1));
    let room = (u32::from(max_cols.min(kitty::MAX_CELLS)).saturating_sub(2) * cell_w) as f32;
    let full = EM_PER_CELL * cell_h as f32;
    // One pixel less: the picture's width is rounded up.
    let font_size = full.min((room - 2.0 * PADDING - 1.0) / em_w);
    if font_size < MIN_SCALE * full {
        return Err("too wide".to_string());
    }
    if em_h * font_size + 2.0 * PADDING > (u32::from(kitty::MAX_CELLS) * cell_h) as f32 {
        return Err("too tall".to_string());
    }
    let png = render_to_png(
        &list,
        &RenderOptions {
            font_size,
            padding: PADDING,
            background_color: Color::new(0.0, 0.0, 0.0, 0.0),
            font_dir: String::new(),
            device_pixel_ratio: 1.0,
        },
    )?;
    let drawn = image::load_from_memory(&png).map_err(|e| e.to_string())?.into_rgba8();

    // On a canvas of whole cells: kitty then shows it pixel for pixel.
    let (cols, rows) = (drawn.width().div_ceil(cell_w), drawn.height().div_ceil(cell_h));
    let mut canvas = image::RgbaImage::new(cols * cell_w, rows * cell_h);
    let top = (canvas.height() - drawn.height()) / 2;
    image::imageops::replace(&mut canvas, &drawn, 0, i64::from(top));
    let (w, h) = canvas.dimensions();
    Ok(Image {
        png: image_file::png(canvas.as_raw(), w, h, ExtendedColorType::Rgba8)?,
        cols: cols as u16,
        rows: rows as u16,
    })
}

/// The editor's text colour.
fn text_color() -> Color {
    match theme::TEXT_FG {
        ratatui::style::Color::Rgb(r, g, b) => {
            let part = |c: u8| f32::from(c) / 255.0;
            Color::rgb(part(r), part(g), part(b))
        }
        _ => Color::WHITE,
    }
}

/// A display equation as a document writes it, as one formula RaTeX reads.
pub(crate) fn normalise(source: &str, number: Option<usize>) -> String {
    let source = without_comments(source);
    let mut math = without_labels(source.trim()).trim().to_string();
    for (open, close) in [("$$", "$$"), ("\\[", "\\]")] {
        let inner = math.strip_prefix(open).and_then(|rest| rest.strip_suffix(close));
        if let Some(inner) = inner {
            math = inner.trim().to_string();
        }
    }
    if let Some((name, body)) = outer_environment(&math) {
        let (starless, body) = (name.trim_end_matches('*'), body.trim());
        let inside = |env: &str, args: &str| format!("\\begin{{{env}}}{args}{body}\\end{{{env}}}");
        let rewritten = match starless {
            "equation" | "displaymath" | "math" => Some(body.to_string()),
            "align" | "flalign" => Some(inside("aligned", "")),
            "alignat" => Some(inside("alignedat", "")),
            "gather" | "multline" => Some(inside("gathered", "")),
            "eqnarray" => Some(inside("array", "{rcl}")),
            _ => None,
        };
        if let Some(rewritten) = rewritten {
            math = rewritten;
        }
    }
    let numbered = ["\\tag", "\\notag", "\\nonumber"].iter().any(|command| math.contains(command));
    match number {
        Some(n) if !numbered => format!("{math}\\tag{{{n}}}"),
        _ => math,
    }
}

/// `math` with its `\label{…}` left out.
fn without_labels(math: &str) -> String {
    let mut out = String::with_capacity(math.len());
    let mut rest = math;
    while let Some(at) = rest.find("\\label") {
        out.push_str(&rest[..at]);
        let mut scan = Scan { src: rest, at: at + "\\label".len() };
        scan.spaces();
        match scan.group() {
            Some(_) => rest = &rest[scan.at..],
            // `\labels`, or an unclosed one.
            None => {
                out.push_str("\\label");
                rest = &rest[at + "\\label".len()..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// `(name, body)` when `math` is one environment.
fn outer_environment(math: &str) -> Option<(&str, &str)> {
    let (name, rest) = math.strip_prefix("\\begin{")?.split_once('}')?;
    let body = rest.strip_suffix('}')?.strip_suffix(name)?.strip_suffix("\\end{")?;
    Some((name, body))
}

/// The commands a document defines before `\begin{document}`, one `\def` per
/// line.
pub(crate) fn collect_macros(source: &str) -> String {
    let Some((preamble, _)) = source.split_once("\\begin{document}") else {
        return String::new();
    };
    let preamble = without_comments(preamble);
    let mut scan = Scan { src: &preamble, at: 0 };
    let mut out = String::new();
    while let Some(command) = scan.next_command() {
        let definition = match command {
            "newcommand" | "renewcommand" | "providecommand" | "DeclareRobustCommand" => {
                scan.new_command()
            }
            "DeclareMathOperator" => scan.operator(),
            "def" => scan.def(),
            _ => continue,
        };
        let Some(definition) = definition else {
            continue;
        };
        if out.len() + definition.len() + 1 > MAX_MACROS {
            break;
        }
        out.push_str(&definition);
        out.push('\n');
    }
    out
}

/// A walk through LaTeX source.
struct Scan<'s> {
    src: &'s str,
    at: usize,
}

impl<'s> Scan<'s> {
    fn rest(&self) -> &'s str {
        &self.src[self.at..]
    }

    fn spaces(&mut self) {
        self.at = self.src.len() - self.rest().trim_start().len();
    }

    fn eat(&mut self, c: char) -> bool {
        let found = self.rest().starts_with(c);
        if found {
            self.at += c.len_utf8();
        }
        found
    }

    /// The name of the command that starts here: letters, or one other sign.
    fn command(&mut self) -> Option<&'s str> {
        let name = self.rest().strip_prefix('\\')?;
        let first = name.chars().next()?;
        let len = match name.find(|c: char| !c.is_ascii_alphabetic()) {
            Some(0) => first.len_utf8(),
            Some(len) => len,
            None => name.len(),
        };
        self.at += 1 + len;
        Some(&name[..len])
    }

    /// Go on to the next command, past it, and give its name.
    fn next_command(&mut self) -> Option<&'s str> {
        loop {
            self.at += self.rest().find('\\')?;
            match self.command() {
                Some(name) => return Some(name),
                // A backslash at the very end.
                None => self.at = self.src.len(),
            }
        }
    }

    /// The inside of the `{…}` that starts here.
    fn group(&mut self) -> Option<&'s str> {
        self.enclosed('{', '}')
    }

    /// The inside of the `[…]` that starts here.
    fn option(&mut self) -> Option<&'s str> {
        self.enclosed('[', ']')
    }

    fn enclosed(&mut self, open: char, close: char) -> Option<&'s str> {
        let inner = self.rest().strip_prefix(open)?;
        let (mut depth, mut escaped) = (0, false);
        for (i, c) in inner.char_indices() {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                c if c == close && depth == 0 => {
                    self.at += open.len_utf8() + i + close.len_utf8();
                    return Some(&inner[..i]);
                }
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
        }
        None
    }

    /// The command being defined: `{\x}` or `\x`.
    fn defined(&mut self) -> Option<&'s str> {
        self.spaces();
        if !self.rest().starts_with('{') {
            return self.command();
        }
        let group = self.group()?.trim();
        let mut name = Scan { src: group, at: 0 };
        let command = name.command()?;
        name.rest().is_empty().then_some(command)
    }

    /// The rest of `\newcommand`: `{\x}[n]{body}`.
    fn new_command(&mut self) -> Option<String> {
        self.eat('*');
        let name = self.defined()?;
        self.spaces();
        let args = match self.option() {
            Some(count) => count.trim().parse().ok()?,
            None => 0,
        };
        self.spaces();
        // A default for the first argument: `\def` cannot say that.
        if self.rest().starts_with('[') {
            return None;
        }
        definition(name, args, self.group()?)
    }

    /// The rest of `\DeclareMathOperator`: `{\x}{body}`.
    fn operator(&mut self) -> Option<String> {
        let star = if self.eat('*') { "*" } else { "" };
        let name = self.defined()?;
        self.spaces();
        let body = self.group()?;
        definition(name, 0, &format!("\\operatorname{star}{{{body}}}"))
    }

    /// The rest of `\def`: `\x#1#2{body}`.
    fn def(&mut self) -> Option<String> {
        self.spaces();
        let name = self.command()?;
        let mut args = 0;
        while self.rest().starts_with(&format!("#{}", args + 1)) {
            args += 1;
            self.at += 2;
        }
        self.spaces();
        definition(name, args, self.group()?)
    }
}

/// `\def\x#1#2{body}`, `None` when the body uses arguments there are none of:
/// RaTeX would refuse every formula for it.
fn definition(name: &str, args: usize, body: &str) -> Option<String> {
    let mut rest = body;
    while let Some((before, after)) = rest.split_once('#') {
        let escaped = before.len() - before.trim_end_matches('\\').len();
        if escaped % 2 == 0 {
            let arg = after.chars().next()?.to_digit(10)? as usize;
            if arg == 0 || arg > args {
                return None;
            }
        }
        rest = after;
    }
    let params: String = (1..=args).map(|n| format!("#{n}")).collect();
    Some(format!("\\def\\{name}{params}{{{body}}}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CELL: (u16, u16) = (10, 20);

    #[test]
    fn environments_are_rewritten() {
        for (source, number, want) in [
            ("$$ x^2 $$", None, "x^2"),
            ("\\[\n  x^2\n\\]", None, "x^2"),
            ("$$x$$", Some(3), "x\\tag{3}"),
            ("\\begin{equation}\\label{eq:a}\n E = mc^2\n\\end{equation}", Some(1), "E = mc^2\\tag{1}"),
            ("\\begin{equation*}x\\end{equation*}", None, "x"),
            ("\\begin{displaymath}x\\end{displaymath}", None, "x"),
            ("\\begin{math}x\\end{math}", None, "x"),
            (
                "\\begin{align}\n a &= b \\\\\n c &= d \\label {eq:{x}}\n\\end{align}",
                None,
                "\\begin{aligned}a &= b \\\\\n c &= d\\end{aligned}",
            ),
            ("\\begin{align*}a\\end{align*}", None, "\\begin{aligned}a\\end{aligned}"),
            ("\\begin{flalign*}a\\end{flalign*}", None, "\\begin{aligned}a\\end{aligned}"),
            ("$$\\begin{align}a\\end{align}$$", None, "\\begin{aligned}a\\end{aligned}"),
            (
                "\\begin{alignat}{2}a&b\\end{alignat}",
                None,
                "\\begin{alignedat}{2}a&b\\end{alignedat}",
            ),
            ("\\begin{gather}a\\end{gather}", None, "\\begin{gathered}a\\end{gathered}"),
            ("\\begin{multline*}a\\end{multline*}", None, "\\begin{gathered}a\\end{gathered}"),
            ("\\begin{eqnarray}a&=&b\\end{eqnarray}", None, "\\begin{array}{rcl}a&=&b\\end{array}"),
            // Others stay, and so does one that is only part of the formula.
            ("\\[\\begin{cases}a\\end{cases}\\]", None, "\\begin{cases}a\\end{cases}"),
            ("\\begin{align}a\\end{align} + 1", None, "\\begin{align}a\\end{align} + 1"),
            // Numbers only where there is none.
            ("$$x \\tag{A}$$", Some(1), "x \\tag{A}"),
            ("$$x \\notag$$", Some(1), "x \\notag"),
            ("$$x \\nonumber$$", Some(1), "x \\nonumber"),
            // A comment must not swallow the number.
            ("$$x % energy\n$$", Some(2), "x\\tag{2}"),
            ("$$50\\% x$$", None, "50\\% x"),
        ] {
            assert_eq!(normalise(source, number), want, "{source:?}");
        }
    }

    #[test]
    fn macros_become_defs() {
        for (preamble, want) in [
            ("\\newcommand{\\R}{\\mathbb{R}}", "\\def\\R{\\mathbb{R}}\n"),
            ("\\newcommand\\R{\\mathbb{R}}", "\\def\\R{\\mathbb{R}}\n"),
            ("\\newcommand*{\\R} {x}", "\\def\\R{x}\n"),
            ("\\renewcommand{\\vec}[1]{\\mathbf{#1}}", "\\def\\vec#1{\\mathbf{#1}}\n"),
            ("\\providecommand{\\p}[2]{#1_{#2}}", "\\def\\p#1#2{#1_{#2}}\n"),
            ("\\DeclareRobustCommand{\\x}{y}", "\\def\\x{y}\n"),
            ("\\DeclareMathOperator{\\tr}{tr}", "\\def\\tr{\\operatorname{tr}}\n"),
            ("\\DeclareMathOperator*{\\am}{arg\\,min}", "\\def\\am{\\operatorname*{arg\\,min}}\n"),
            ("\\def\\norm#1{\\|#1\\|}", "\\def\\norm#1{\\|#1\\|}\n"),
            ("\\def\\a{x}\\def\\b{y}", "\\def\\a{x}\n\\def\\b{y}\n"),
            ("\\newcommand{\\set}[1]{\\{#1\\}}", "\\def\\set#1{\\{#1\\}}\n"),
            // Skipped: a default, a commented-out one, an unclosed one,
            // an argument that is not there.
            ("\\newcommand{\\d}[2][x]{#1#2}", ""),
            ("% \\newcommand{\\no}{x}\n\\newcommand{\\yes}{x} % why", "\\def\\yes{x}\n"),
            ("\\newcommand{\\x}{\\mathbb{R}", ""),
            ("\\newcommand{\\x}[1]{#2}", ""),
            ("\\def\\x#1.{y}", ""),
            ("\\usepackage{amsmath}\\newtheorem{thm}{Theorem}\\let\\a\\b", ""),
        ] {
            let source = format!("{preamble}\n\\begin{{document}}\\newcommand{{\\late}}{{x}}");
            assert_eq!(collect_macros(&source), want, "{preamble:?}");
        }
        assert_eq!(collect_macros("\\newcommand{\\R}{x}"), "", "no document, no preamble");
        let many = "\\newcommand{\\abcdefgh}{0123456789}\n".repeat(5_000);
        let macros = collect_macros(&format!("{many}\\begin{{document}}"));
        assert!(macros.len() <= MAX_MACROS && macros.ends_with("}\n"), "{}", macros.len());
    }

    /// `(cols, rows, pixels)` of a formula.
    fn set(latex: &str, max_cols: u16) -> Result<(u16, u16, image::RgbaImage), String> {
        let image = typeset(latex, max_cols, CELL)?;
        let pixels = image::load_from_memory(&image.png).unwrap().into_rgba8();
        Ok((image.cols, image.rows, pixels))
    }

    #[test]
    fn a_formula_becomes_a_picture() {
        for latex in [
            "x^2",
            "\\def\\R{\\mathbb{R}}\n\\def\\v#1{\\mathbf{#1}}\nf: \\R^n \\to \\v{y}",
            "\\frac{\\partial f}{\\partial x} = \\int_0^1 \\sum_{i=1}^n x_i\\,dx\\tag{4}",
            &normalise("\\begin{align}\n a &= b \\\\\n c &= d\\label{x}\n\\end{align}", None),
            &normalise("\\begin{eqnarray}a&=&b\\end{eqnarray}", Some(2)),
        ] {
            let (cols, rows, pixels) = set(latex, 80).unwrap_or_else(|e| panic!("{latex}: {e}"));
            assert!(cols > 0 && cols <= 78 && rows > 0, "{latex}: {cols}x{rows}");
            let size = (u32::from(cols * CELL.0), u32::from(rows * CELL.1));
            assert_eq!(pixels.dimensions(), size, "{latex}");
            assert!(pixels.pixels().any(|p| p.0[3] == 255), "{latex}: something is drawn");
            let (w, h) = size;
            for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
                assert_eq!(pixels.get_pixel(x, y).0[3], 0, "{latex}: ({x}, {y})");
            }
        }
    }

    #[test]
    fn typeset_errors_are_reported() {
        for latex in ["\\nosuchcommand{x}", "{x", "", "  ", "\\begin{foo}x\\end{foo}", "\\frac{1}"] {
            let error = set(latex, 80).err();
            assert!(error.as_deref().is_some_and(|e| !e.is_empty()), "{latex:?}: {error:?}");
        }
        assert_eq!(set("", 80).unwrap_err(), "empty");
        assert!(set("\\nosuchcommand{x}", 80).unwrap_err().contains("nosuchcommand"));
        // Nothing a document holds may crash the thread.
        let deep = "{".repeat(20_000) + &"}".repeat(20_000);
        assert!(set(&deep, 80).is_err());
        assert!(set("\\def\\x{\\x\\x}\\x", 80).is_err());
    }

    #[test]
    fn a_wide_equation_shrinks_then_falls_back() {
        let wide = ["a+b"; 20].join("+");
        let (cols, rows, _) = set(&wide, 297).unwrap();
        let room = cols + 2;
        assert_eq!(set(&wide, room).map(|(c, r, _)| (c, r)), Ok((cols, rows)));
        // A little too wide: smaller letters.
        let narrow = cols * 4 / 5;
        let (shrunk, shrunk_rows, _) = set(&wide, narrow).unwrap();
        assert!(shrunk <= narrow - 2 && shrunk + 4 >= narrow - 2, "{shrunk} in {narrow}");
        assert!(shrunk_rows <= rows);
        // Far too wide.
        assert_eq!(set(&wide, cols / 2).unwrap_err(), "too wide");
        assert_eq!(set("x", 1).unwrap_err(), "too wide");
    }
}
