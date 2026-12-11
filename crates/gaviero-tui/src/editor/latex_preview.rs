//! LaTeX → markdown for the `.tex` preview (Alt+P).
//!
//! Walks the buffer's tree-sitter LaTeX tree and writes the markdown the chat
//! renderer already draws, plus a map from every buffer line to the markdown
//! line it became. `render::layout_preview` composes that map with its own,
//! so everything the markdown preview does — scroll sync, the Alt+P
//! handoff, folding at headings, diff tints, find, links — works unchanged.
//!
//! Each source line becomes at most one markdown line, except where a block
//! construct (heading, list item, caption, fence, table) has to start a line
//! of its own. A line holding only markup that shows nothing (`\label`,
//! `\begin{itemize}`, a comment) disappears; a blank line stays a paragraph
//! break. The preamble is skipped when the file has a `document`
//! environment; its `\title` / `\author` / `\date` show at `\maketitle`.
//!
//! It is a reading aid, not a typesetter: math becomes one line of Unicode
//! (`latex_math`), sections are numbered, `\ref` resolves to section /
//! figure / table / equation numbers, and unknown commands show their last
//! argument.

use std::collections::HashMap;

use gaviero_core::{Node, Parser, Tree};

use super::latex_math;
use super::markdown::PreviewSource;

/// Convert a `.tex` buffer. `tree` is the buffer's own parse of `source`;
/// without one the source is parsed here.
pub fn to_markdown(source: &str, tree: Option<&Tree>) -> PreviewSource {
    convert(source, tree, false)
}

/// [`to_markdown`] for a terminal that shows pictures: a figure is an image
/// line (`![image: plot](<plot>)`) and an equation a [`MATH_FENCE`] of its
/// source, which `chat_markdown::Rich` turns into pictures, or back into what
/// [`to_markdown`] writes.
pub fn to_rich_markdown(source: &str, tree: Option<&Tree>) -> PreviewSource {
    let mut out = convert(source, tree, true);
    if let Some((preamble, _)) = source.split_once("\\begin{document}") {
        out.graphics = graphics_folders(preamble);
    }
    out.macros = crate::pictures::math::collect_macros(source);
    out
}

/// The language of the code fence that holds an equation's LaTeX. Its number
/// follows, if it has one.
pub(crate) const MATH_FENCE: &str = "gaviero-math";

/// The rows of Unicode text [`to_markdown`] shows for the equation `body`,
/// which is its whole source, `\[ … \]` or `\begin{…} … \end{…}` included.
pub(crate) fn unicode_rows(body: &str, number: Option<usize>) -> Vec<String> {
    let body = body.trim();
    let inner = [("\\[", "\\]"), ("$$", "$$")]
        .into_iter()
        .find_map(|(open, close)| body.strip_prefix(open)?.strip_suffix(close))
        .or_else(|| {
            let (_, rest) = body.strip_prefix("\\begin")?.split_once('}')?;
            Some(&rest[..rest.rfind("\\end")?])
        });
    let rows = equation_rows(inner.unwrap_or(body), number);
    rows.into_iter().map(|(_, text)| text).collect()
}

/// The rows of the display math `math`, each with the offset it starts at.
fn equation_rows(math: &str, number: Option<usize>) -> Vec<(usize, String)> {
    let mut rows: Vec<(usize, String)> = math_rows(math)
        .into_iter()
        .map(|(offset, row)| (offset, latex_math::to_unicode(row)))
        .filter(|(_, text)| !text.is_empty())
        .collect();
    if let (Some(n), Some(last)) = (number, rows.last_mut()) {
        last.1.push_str(&format!("   ({n})"));
    }
    rows
}

/// The folders of `\graphicspath{{a/}{b/}}`.
fn graphics_folders(preamble: &str) -> Vec<String> {
    let preamble = without_comments(preamble);
    let Some((_, rest)) = preamble.split_once("\\graphicspath") else {
        return Vec::new();
    };
    let mut folders = Vec::new();
    let mut rest = rest.trim_start().strip_prefix('{').unwrap_or("").trim_start();
    while let Some((folder, after)) = rest.strip_prefix('{').and_then(|r| r.split_once('}')) {
        folders.push(folder.trim().to_string());
        rest = after.trim_start();
    }
    folders
}

/// `source` with its `%` comments left out.
pub(crate) fn without_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    for line in source.split_inclusive('\n') {
        let mut escaped = false;
        let comment = line.find(|c| {
            let starts = c == '%' && !escaped;
            escaped = c == '\\' && !escaped;
            starts
        });
        out.push_str(&line[..comment.unwrap_or(line.len())]);
    }
    out
}

fn convert(source: &str, tree: Option<&Tree>, rich: bool) -> PreviewSource {
    let parsed;
    let tree = match tree {
        Some(tree) => tree,
        None => match parse(source) {
            Some(tree) => {
                parsed = tree;
                &parsed
            }
            None => return PreviewSource::markdown(source.to_string()),
        },
    };
    let mut converter = Converter::new(source);
    converter.rich = rich;
    converter.document(tree.root_node());
    converter.finish()
}

fn parse(source: &str) -> Option<Tree> {
    let language = gaviero_core::tree_sitter::language_for_extension("tex")?;
    let mut parser = Parser::new();
    parser.set_language(&language).ok()?;
    parser.parse(source, None)
}

/// Nodes that show nothing.
const SKIP: &[&str] = &[
    "line_comment",
    "block_comment",
    "comment_environment",
    "comment",
    "class_include",
    "package_include",
    "new_command_definition",
    "old_command_definition",
    "let_command_definition",
    "environment_definition",
    "paired_delimiter_definition",
    "theorem_definition",
    "label_definition",
    "label_number",
    "glossary_entry_definition",
    "acronym_definition",
    "color_definition",
    "color_set_definition",
    "tikz_library_import",
    "bibstyle_include",
    "counter_addition",
    "counter_declaration",
    "counter_definition",
    "counter_increment",
    "counter_typesetting",
    "counter_value",
    "counter_within_declaration",
    "counter_without_declaration",
    "key_value_pair",
    "sagesilent_environment",
];

/// Environments shown as a fenced block of their raw lines.
const CODE_KINDS: &[&str] = &[
    "verbatim_environment",
    "listing_environment",
    "minted_environment",
    "pycode_environment",
    "luacode_environment",
    "sageblock_environment",
    "asy_environment",
    "asydef_environment",
];

/// Commands whose arguments are lengths, names or settings, never text.
const SKIP_ARGS: &[&str] = &[
    "hspace",
    "vspace",
    "vskip",
    "hskip",
    "kern",
    "setlength",
    "addtolength",
    "settowidth",
    "setcounter",
    "addtocounter",
    "stepcounter",
    "refstepcounter",
    "pagestyle",
    "thispagestyle",
    "pagenumbering",
    "bibliographystyle",
    "graphicspath",
    "color",
    "pagecolor",
    "linespread",
    "setstretch",
    "fontsize",
    "rule",
    "phantom",
    "hphantom",
    "vphantom",
    "enlargethispage",
    "captionsetup",
    "newgeometry",
    "geometry",
    "hypersetup",
    "includeonly",
    "thanks",
    "nocite",
    "index",
    "glossary",
    "markboth",
    "markright",
    "addcontentsline",
    "cline",
    "cmidrule",
    "lstset",
    "setminted",
    "tikzset",
    "pgfplotsset",
    "theoremstyle",
    "DeclareMathOperator",
    "usetheme",
    "usecolortheme",
    "setbeamertemplate",
    "setbeamercolor",
    "SI",
    "si",
    "label",
];

/// Environments whose body is a drawing, shown as one placeholder line.
const PICTURES: &[&str] = &[
    "tikzpicture",
    "pgfpicture",
    "picture",
    "circuitikz",
    "tikzcd",
    "forest",
];

const TABULARS: &[&str] = &[
    "tabular",
    "tabularx",
    "tabulary",
    "longtable",
    "array",
    "supertabular",
    "xtabular",
    "tblr",
    "longtblr",
    "NiceTabular",
];

const DISPLAY_MATH: &[&str] = &[
    "equation",
    "align",
    "alignat",
    "gather",
    "multline",
    "flalign",
    "eqnarray",
    "displaymath",
    "dmath",
    "split",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum List {
    Itemize,
    Enumerate(usize),
    Description,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Float {
    Figure,
    Table,
}

/// Section depth of a heading node kind: `\part` 0 … `\subparagraph` 6.
fn section_level(kind: &str) -> Option<usize> {
    Some(match kind {
        "part" => 0,
        "chapter" => 1,
        "section" => 2,
        "subsection" => 3,
        "subsubsection" => 4,
        "paragraph" => 5,
        "subparagraph" => 6,
        _ => return None,
    })
}

fn list_kind(name: &str) -> Option<List> {
    Some(match name {
        "itemize" | "compactitem" | "asparaitem" | "inparaitem" => List::Itemize,
        "enumerate" | "compactenum" | "asparaenum" | "inparaenum" => List::Enumerate(0),
        "description" | "compactdesc" | "asparadesc" => List::Description,
        _ => return None,
    })
}

fn float_kind(name: &str) -> Option<Float> {
    Some(match name {
        "figure" | "wrapfigure" | "subfigure" | "SCfigure" | "sidewaysfigure" => Float::Figure,
        "table" | "wraptable" | "subtable" | "sidewaystable" => Float::Table,
        _ => return None,
    })
}

fn theorem_title(name: &str) -> Option<&'static str> {
    Some(match name {
        "theorem" | "thm" => "Theorem",
        "lemma" | "lem" => "Lemma",
        "proposition" | "prop" => "Proposition",
        "corollary" | "cor" => "Corollary",
        "definition" | "defn" | "def" => "Definition",
        "remark" | "rem" => "Remark",
        "example" | "ex" | "examp" => "Example",
        "proof" => "Proof",
        "claim" => "Claim",
        "conjecture" | "conj" => "Conjecture",
        "note" => "Note",
        "exercise" => "Exercise",
        "problem" | "prob" => "Problem",
        "solution" | "sol" => "Solution",
        "assumption" => "Assumption",
        "hypothesis" => "Hypothesis",
        "observation" | "obs" => "Observation",
        "notation" => "Notation",
        "fact" => "Fact",
        "question" => "Question",
        "answer" => "Answer",
        _ => return None,
    })
}

/// Section, figure, table and equation numbers, counted the way LaTeX does
/// for the common classes. The pre-pass and the conversion each run one,
/// in the same document order, so `\ref` sees the numbers the headings get.
#[derive(Debug, Default, Clone)]
struct Counters {
    /// Shallowest heading level in the document: it becomes `#`.
    min_level: usize,
    /// Shallowest numbered level (chapter … subsubsection) in the document.
    base_level: usize,
    sections: [usize; 7],
    parts: usize,
    appendix: bool,
    figures: usize,
    tables: usize,
    equations: usize,
}

impl Counters {
    /// Step the counter of a heading; its number, unless it is unnumbered.
    fn section(&mut self, level: usize, starred: bool) -> Option<String> {
        if starred || level > 4 {
            return None;
        }
        if level == 0 {
            self.parts += 1;
            return Some(self.parts.to_string());
        }
        let base = self.base_level.clamp(1, level);
        self.sections[level] += 1;
        for deeper in &mut self.sections[level + 1..] {
            *deeper = 0;
        }
        let parts: Vec<String> = (base..=level)
            .map(|l| {
                let n = self.sections[l];
                if l == base && self.appendix {
                    appendix_letter(n)
                } else {
                    n.to_string()
                }
            })
            .collect();
        Some(parts.join("."))
    }

    fn start_appendix(&mut self) {
        self.appendix = true;
        let base = self.base_level.max(1);
        for counter in &mut self.sections[base..] {
            *counter = 0;
        }
    }

    fn caption(&mut self, float: Option<Float>) -> Option<usize> {
        match float? {
            Float::Figure => {
                self.figures += 1;
                Some(self.figures)
            }
            Float::Table => {
                self.tables += 1;
                Some(self.tables)
            }
        }
    }
}

fn appendix_letter(n: usize) -> String {
    match n {
        1..=26 => char::from(b'A' + (n - 1) as u8).to_string(),
        n => n.to_string(),
    }
}

/// A `tabular` being collected: cells split on `&`, rows on `\\`.
#[derive(Debug, Default)]
struct Table {
    rows: Vec<(Vec<String>, usize)>,
    cells: Vec<String>,
    origin: Option<usize>,
}

struct Converter<'s> {
    src: &'s str,
    /// Pictures can be shown ([`to_rich_markdown`]).
    rich: bool,
    /// Byte offset of each buffer line's start.
    line_starts: Vec<usize>,
    /// Markdown lines with the buffer row each one came from.
    out: Vec<(String, usize)>,
    cur: String,
    cur_row: usize,
    /// Byte offset being converted; rows of new content come from it.
    at: usize,
    /// The current line held markup that showed nothing: if nothing else
    /// shows on it either, the line is dropped rather than kept blank.
    dropped: bool,
    /// Depth of `> ` quoting.
    quote: usize,
    /// > 0: line breaks become spaces (titles, captions, table cells).
    inline: usize,
    /// > 0: no typography (`--` → `–`, quotes): `\texttt`, URLs.
    raw: usize,
    pending_accent: Option<char>,
    /// Nodes starting before this offset were consumed raw (`\verb|…|`).
    skip_to: usize,
    lists: Vec<List>,
    table: Option<Table>,
    float: Option<Float>,
    counters: Counters,
    refs: HashMap<String, String>,
    title: Option<String>,
    authors: Option<String>,
    date: Option<String>,
}

impl<'s> Converter<'s> {
    fn new(src: &'s str) -> Self {
        let line_starts = std::iter::once(0)
            .chain(src.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Self {
            src,
            rich: false,
            line_starts,
            out: Vec::new(),
            cur: String::new(),
            cur_row: 0,
            at: 0,
            dropped: false,
            quote: 0,
            inline: 0,
            raw: 0,
            pending_accent: None,
            skip_to: 0,
            lists: Vec::new(),
            table: None,
            float: None,
            counters: Counters::default(),
            refs: HashMap::new(),
            title: None,
            authors: None,
            date: None,
        }
    }

    // ── Source access ──────────────────────────────────────────────

    fn slice(&self, from: usize, to: usize) -> &'s str {
        self.src.get(from..to.min(self.src.len())).unwrap_or("")
    }

    fn text_of(&self, node: Node) -> &'s str {
        self.slice(node.start_byte(), node.end_byte())
    }

    fn row_of(&self, byte: usize) -> usize {
        self.line_starts.partition_point(|&s| s <= byte).saturating_sub(1)
    }

    /// The inside of a `{…}` / `[…]` group node.
    fn group_inner(&self, node: Node) -> (usize, usize) {
        let text = self.text_of(node);
        let from = node.start_byte() + usize::from(text.starts_with(['{', '[']));
        let to = node.end_byte() - usize::from(text.len() > 1 && text.ends_with(['}', ']']));
        (from, to.max(from))
    }

    fn group_text(&self, node: Node) -> &'s str {
        let (from, to) = self.group_inner(node);
        self.slice(from, to).trim()
    }

    fn env_name(&self, env: Node) -> &'s str {
        env.child_by_field_name("begin")
            .and_then(|b| b.child_by_field_name("name"))
            .map_or("", |n| self.group_text(n))
    }

    // ── Output ─────────────────────────────────────────────────────

    fn begin_content(&mut self) {
        let needs_table_row = self.table.as_ref().is_some_and(|t| t.origin.is_none());
        if !self.cur.is_empty() && !needs_table_row {
            return;
        }
        let row = self.row_of(self.at);
        if self.cur.is_empty() {
            self.cur_row = row;
        }
        if let Some(table) = &mut self.table {
            table.origin.get_or_insert(row);
        }
    }

    fn space(&mut self) {
        if !self.cur.is_empty() && !self.cur.ends_with(' ') {
            self.cur.push(' ');
        }
    }

    /// Markup, pushed as it is.
    fn push_raw(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.begin_content();
        self.cur.push_str(s);
    }

    fn text(&mut self, s: &str) {
        for c in s.chars() {
            self.text_char(c);
        }
    }

    /// One character of prose, with TeX's typography and the pending accent.
    fn text_char(&mut self, c: char) {
        if c.is_whitespace() || (c == '~' && self.raw == 0) {
            self.space();
            return;
        }
        let c = match self.pending_accent.take() {
            Some(accent) => compose(accent, c),
            None => c,
        };
        self.begin_content();
        if self.raw > 0 {
            self.cur.push(c);
            return;
        }
        let merge = |cur: &mut String, prev: char, with: char| {
            if cur.ends_with(prev) {
                cur.pop();
                cur.push(with);
                true
            } else {
                false
            }
        };
        match c {
            '`' => {
                if !merge(&mut self.cur, '‘', '“') {
                    self.cur.push('‘');
                }
            }
            '\'' => {
                if !merge(&mut self.cur, '’', '”') {
                    self.cur.push('’');
                }
            }
            '-' => {
                if !merge(&mut self.cur, '–', '—') && !merge(&mut self.cur, '-', '–') {
                    self.cur.push('-');
                }
            }
            // `*` would open markdown emphasis.
            '*' => self.cur.push('∗'),
            c => self.cur.push(c),
        }
    }

    fn push_line(&mut self, text: String, row: usize) {
        let row = self.out.last().map_or(row, |&(_, last)| row.max(last));
        let prefix = "> ".repeat(self.quote);
        self.out.push((format!("{prefix}{text}"), row));
    }

    /// End the current line at a source line break.
    fn finish_line(&mut self) {
        let content = std::mem::take(&mut self.cur);
        let content = content.trim_end();
        let dropped = std::mem::replace(&mut self.dropped, false);
        if !content.is_empty() {
            self.push_line(content.to_string(), self.cur_row);
            return;
        }
        // A blank line: a paragraph break, once, and only after content.
        if dropped || self.out.last().is_none_or(|(l, _)| l.is_empty()) {
            return;
        }
        let row = self.row_of(self.at);
        let row = self.out.last().map_or(row, |&(_, last)| row.max(last));
        self.out.push((String::new(), row));
    }

    /// Start a new line for a block construct (heading, item, caption).
    fn break_line(&mut self) {
        if self.inline > 0 {
            self.space();
            return;
        }
        if self.cur.trim().is_empty() {
            self.cur.clear();
        } else {
            self.finish_line();
        }
        self.dropped = true;
    }

    /// A whole line of a block (fence, table row), from buffer row `row`.
    fn block_line(&mut self, text: &str, row: usize) {
        if self.inline > 0 {
            self.space();
            self.push_raw(text.trim());
            return;
        }
        self.push_line(text.to_string(), row);
    }

    /// Convert `f`'s output into a string on one line instead of emitting it.
    fn capture(&mut self, f: impl FnOnce(&mut Self)) -> String {
        let cur = std::mem::take(&mut self.cur);
        let saved = (
            self.cur_row,
            self.at,
            self.dropped,
            self.pending_accent.take(),
            self.table.take(),
        );
        self.inline += 1;
        f(self);
        self.inline -= 1;
        let out = std::mem::replace(&mut self.cur, cur);
        (
            self.cur_row,
            self.at,
            self.dropped,
            self.pending_accent,
            self.table,
        ) = saved;
        out.trim().to_string()
    }

    fn capture_group(&mut self, node: Node) -> String {
        let (from, to) = self.group_inner(node);
        self.capture(|c| c.body(node, from, to))
    }

    fn capture_raw(&mut self, node: Node) -> String {
        self.raw += 1;
        let text = self.capture_group(node);
        self.raw -= 1;
        text
    }

    fn finish(mut self) -> PreviewSource {
        self.at = self.src.len();
        self.finish_line();
        while self.out.last().is_some_and(|(l, _)| l.is_empty()) {
            self.out.pop();
        }
        let mut line_map = Vec::with_capacity(self.line_starts.len());
        let mut next = 0;
        for row in 0..self.line_starts.len() {
            while next < self.out.len() && self.out[next].1 < row {
                next += 1;
            }
            line_map.push(next);
        }
        let text = self
            .out
            .iter()
            .map(|(line, _)| line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        PreviewSource {
            line_map: Some(line_map),
            ..PreviewSource::markdown(text)
        }
    }

    // ── Walk ───────────────────────────────────────────────────────

    fn document(&mut self, root: Node<'_>) {
        let doc = find_document(root, self);
        let (scope, from, to) = match doc {
            Some(doc) => {
                self.preamble(root, doc.start_byte());
                let from = doc
                    .child_by_field_name("begin")
                    .map_or(doc.start_byte(), |b| b.end_byte());
                let to = doc
                    .child_by_field_name("end")
                    .map_or(doc.end_byte(), |e| e.start_byte());
                (doc, from, to)
            }
            None => (root, root.start_byte(), self.src.len()),
        };
        let mut numbering = Numbering {
            src: self,
            counters: Counters::default(),
            refs: HashMap::new(),
            float: None,
            min_level: None,
            base_level: None,
        };
        let mut label = String::new();
        numbering.levels(scope, from, to);
        numbering.counters.min_level = numbering.min_level.unwrap_or(2);
        numbering.counters.base_level = numbering.base_level.unwrap_or(2);
        numbering.scan(scope, from, to, &mut label);
        let (min_level, base_level, refs) = (
            numbering.counters.min_level,
            numbering.counters.base_level,
            numbering.refs,
        );
        self.refs = refs;
        self.counters = Counters {
            min_level,
            base_level,
            ..Counters::default()
        };
        self.at = from;
        self.body(scope, from, to);
    }

    /// Pick up `\title`, `\author` and `\date` before `\begin{document}`.
    fn preamble(&mut self, node: Node, limit: usize) {
        let mut cursor = node.walk();
        let children: Vec<Node> = node.named_children(&mut cursor).collect();
        for child in children {
            if child.start_byte() >= limit {
                break;
            }
            match child.kind() {
                "title_declaration" | "author_declaration" => self.visit(child),
                "generic_command" if self.command_name(child) == "date" => self.visit(child),
                "ERROR" => self.preamble(child, limit),
                _ => {}
            }
        }
    }

    /// Visit the named children of `node` inside `from..to`, copying the
    /// source between them (spaces, punctuation, line breaks).
    fn body(&mut self, node: Node, from: usize, to: usize) {
        let mut pos = from;
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.start_byte() < from || child.start_byte() >= to {
                continue;
            }
            // Most nodes are words: the gap copies them with the spaces.
            if matches!(child.kind(), "word" | "operator") {
                continue;
            }
            if child.end_byte() <= self.skip_to {
                pos = pos.max(child.end_byte());
                continue;
            }
            self.gap(pos, child.start_byte());
            if child.start_byte() < self.skip_to {
                // Straddles text read raw (`\verb|…|`): only its tail shows.
                self.body(child, child.start_byte(), child.end_byte());
            } else {
                self.visit(child);
            }
            pos = pos.max(child.end_byte());
        }
        self.gap(pos, to);
    }

    /// Source text between nodes: whitespace, punctuation the grammar leaves
    /// out of the tree, and syntax tokens (braces, `$`, command names) that
    /// show nothing.
    fn gap(&mut self, from: usize, to: usize) {
        let from = from.max(self.skip_to);
        if from >= to {
            return;
        }
        let text = self.slice(from, to);
        let mut chars = text.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            self.at = from + i;
            match c {
                '\n' => {
                    if self.inline > 0 {
                        self.space();
                    } else {
                        self.finish_line();
                    }
                }
                '{' | '}' | '$' => self.dropped = true,
                '\\' => {
                    self.dropped = true;
                    if chars.peek().is_some_and(|&(_, n)| n.is_ascii_alphabetic()) {
                        while chars.peek().is_some_and(|&(_, n)| n.is_ascii_alphabetic() || n == '*') {
                            chars.next();
                        }
                    } else {
                        chars.next();
                    }
                }
                '%' => {
                    self.dropped = true;
                    while chars.peek().is_some_and(|&(_, n)| n != '\n') {
                        chars.next();
                    }
                }
                c => self.text_char(c),
            }
        }
    }

    fn visit(&mut self, node: Node) {
        self.at = node.start_byte();
        let kind = node.kind();
        if SKIP.contains(&kind) || kind.starts_with("brack_group") {
            self.dropped = true;
            return;
        }
        if let Some(level) = section_level(kind) {
            return self.section(node, level);
        }
        if CODE_KINDS.contains(&kind) {
            return self.code_block(node, "");
        }
        match kind {
            "generic_command" => self.command(node),
            "generic_environment" => self.environment(node),
            "math_environment" => {
                let name = self.env_name(node);
                self.math_environment(node, name);
            }
            "inline_formula" => {
                let text = self.text_of(node);
                let (open, close) = if text.starts_with("\\(") { (2, 2) } else { (1, 1) };
                let inner = self.slice(node.start_byte() + open, node.end_byte().saturating_sub(close));
                self.push_raw(&latex_math::to_unicode(inner));
            }
            "displayed_equation" => {
                // `\[ … \]` or `$$ … $$`: two bytes each side.
                let from = node.start_byte() + 2;
                let to = node.end_byte().saturating_sub(2).max(from);
                self.display_math(node, from, to, node.end_byte(), None);
            }
            "enum_item" => self.item(node),
            "caption" => self.caption(node),
            "delimiter" => {
                if self.table.is_some() && self.text_of(node) == "&" {
                    self.cell();
                } else {
                    self.space();
                }
            }
            "hyperlink" => self.hyperlink(node),
            "citation" => {
                let keys = node
                    .child_by_field_name("keys")
                    .map_or(String::new(), |k| join_list(self.group_text(k)));
                self.push_raw(&format!("[{keys}]"));
            }
            "label_reference" | "label_reference_range" => self.reference(node),
            "color_reference" => match node.child_by_field_name("text") {
                Some(text) => {
                    let (from, to) = self.group_inner(text);
                    self.body(text, from, to);
                }
                None => self.dropped = true,
            },
            "title_declaration" => {
                self.title = node.child_by_field_name("text").map(|t| self.capture_group(t));
                self.dropped = true;
            }
            "author_declaration" => {
                let mut cursor = node.walk();
                let names: Vec<Node> = node
                    .child_by_field_name("authors")
                    .map(|list| list.named_children(&mut cursor).filter(|a| a.kind() == "author").collect())
                    .unwrap_or_default();
                let names: Vec<String> = names
                    .into_iter()
                    .map(|a| self.capture(|c| c.body(a, a.start_byte(), a.end_byte())))
                    .filter(|a| !a.is_empty())
                    .collect();
                self.authors = Some(names.join(", "));
                self.dropped = true;
            }
            "graphics_include" | "svg_include" | "inkscape_include" => {
                self.include(node, "image");
            }
            "latex_include" | "import_include" | "verbatim_include" => self.include(node, "input"),
            "bibtex_include" | "biblatex_include" => self.include(node, "bibliography"),
            _ => self.body(node, node.start_byte(), node.end_byte()),
        }
    }

    fn include(&mut self, node: Node, what: &str) {
        let path = node
            .child_by_field_name("path")
            .or_else(|| node.child_by_field_name("paths"))
            .map_or("", |p| self.group_text(p));
        let own_line =
            self.inline == 0 && self.quote == 0 && self.lists.is_empty() && self.table.is_none();
        if self.rich && own_line && what == "image" && !path.contains(['<', '>', '\n']) {
            self.break_line();
            self.at = node.start_byte();
            self.push_raw(&format!("![image: {path}](<{path}>)"));
            self.break_line();
            return;
        }
        self.push_raw(&format!("[{what}: {path}]"));
    }

    fn hyperlink(&mut self, node: Node) {
        let uri = node
            .child_by_field_name("uri")
            .map_or("", |u| self.group_text(u))
            .to_string();
        let label = node.child_by_field_name("label").map(|l| self.capture_group(l));
        match label {
            Some(label) if !label.is_empty() => self.push_raw(&format!("[{label}]({uri})")),
            _ => self.push_raw(&uri),
        }
    }

    fn reference(&mut self, node: Node) {
        let command = self.text_of(node);
        let eqref = command.starts_with("\\eqref");
        // No pages in a preview: `\pageref` keeps its label.
        let pageref = command.starts_with("\\pageref");
        let mut cursor = node.walk();
        let labels: Vec<String> = node
            .named_children(&mut cursor)
            .flat_map(|group| {
                let mut c = group.walk();
                group
                    .named_children(&mut c)
                    .map(|l| self.text_of(l).trim().to_string())
                    .collect::<Vec<_>>()
            })
            .collect();
        let shown: Vec<String> = labels
            .iter()
            .map(|label| match self.refs.get(label) {
                _ if pageref => format!("[{label}]"),
                Some(n) if eqref => format!("({n})"),
                Some(n) => n.clone(),
                None => format!("[{label}]"),
            })
            .collect();
        self.push_raw(&shown.join(", "));
    }

    fn command_name(&self, node: Node) -> &'s str {
        let name = node
            .child_by_field_name("command")
            .map_or("", |n| self.text_of(n));
        name.strip_prefix('\\').unwrap_or(name)
    }

    fn command(&mut self, node: Node) {
        let name = self.command_name(node);
        let mut cursor = node.walk();
        let args: Vec<Node> = node.children_by_field_name("arg", &mut cursor).collect();
        let first = args.first().copied();
        let wrap = |c: &mut Self, mark: &str, raw: bool| {
            let Some(arg) = first else { return };
            let text = if raw { c.capture_raw(arg) } else { c.capture_group(arg) };
            if !text.is_empty() {
                c.push_raw(&format!("{mark}{text}{mark}"));
            }
        };
        match name {
            "textbf" | "mathbf" | "bm" | "boldsymbol" => wrap(self, "**", false),
            "emph" | "textit" | "textsl" | "mathit" => wrap(self, "*", false),
            "texttt" | "code" | "path" => wrap(self, "`", true),
            "verb" | "verb*" | "lstinline" | "mintinline" => self.inline_verbatim(node, name),
            "footnote" | "footnotetext" | "marginpar" | "todo" => {
                if let Some(arg) = args.last() {
                    let text = self.capture_group(*arg);
                    self.space();
                    self.push_raw(&format!("({text})"));
                }
            }
            "maketitle" => self.make_title(),
            "date" => {
                self.date = first.map(|a| self.capture_group(a));
                self.dropped = true;
            }
            "title" => {
                self.title = first.map(|a| self.capture_group(a));
                self.dropped = true;
            }
            "author" => {
                self.authors = first.map(|a| self.capture_group(a));
                self.dropped = true;
            }
            "\\" | "newline" | "linebreak" | "tabularnewline" | "cr" => {
                // `\\[2pt]`: the spacing is not text.
                let rest = self.slice(node.end_byte(), self.src.len());
                if rest.starts_with('[')
                    && let Some(close) = rest.find(']')
                    && !rest[..close].contains('\n')
                {
                    self.skip_to = node.end_byte() + close + 1;
                }
                if self.table.is_some() {
                    self.end_row();
                } else {
                    self.break_line();
                }
            }
            "par" => self.break_line(),
            "appendix" => {
                self.counters.start_appendix();
                self.dropped = true;
            }
            "frametitle" => {
                if let Some(arg) = first {
                    let text = self.capture_group(arg);
                    self.break_line();
                    self.at = node.start_byte();
                    self.push_raw(&format!("**{text}**"));
                    self.break_line();
                }
            }
            "bibitem" => {
                let key = args.last().map_or("", |a| self.group_text(*a)).to_string();
                self.break_line();
                self.at = node.start_byte();
                self.push_raw(&format!("- [{key}] "));
            }
            "item" => {
                // An `\item` the grammar did not make an `enum_item`.
                self.break_line();
                self.at = node.start_byte();
                let marker = self.item_marker(None);
                self.push_raw(&marker);
            }
            name if accent_char(name).is_some() => {
                let accent = accent_char(name).unwrap_or('\'');
                match first {
                    Some(arg) => {
                        let text = self.capture_group(arg);
                        let mut chars = text.chars();
                        if let Some(base) = chars.next() {
                            self.push_raw(&compose(accent, base).to_string());
                            self.text(chars.as_str());
                        }
                    }
                    None => self.pending_accent = Some(accent),
                }
            }
            name if SKIP_ARGS.contains(&name) => self.dropped = true,
            name => match text_symbol(name) {
                Some(" ") => self.space(),
                Some(symbol) => {
                    if symbol.is_empty() {
                        self.dropped = true;
                    } else {
                        self.push_raw(symbol);
                    }
                }
                // Unknown: its last argument is usually the text.
                None => match args.last() {
                    Some(arg) => {
                        let (from, to) = self.group_inner(*arg);
                        self.body(*arg, from, to);
                    }
                    None => self.dropped = true,
                },
            },
        }
    }

    /// `\verb|x|`, `\lstinline{x}`: read straight from the source, since
    /// the grammar does not know their delimiters.
    fn inline_verbatim(&mut self, node: Node, name: &str) {
        // `\lstinline{x}`, `\mintinline{lang}{x}`: the grammar took the braces.
        let mut cursor = node.walk();
        let last_arg = node.children_by_field_name("arg", &mut cursor).last();
        if let Some(arg) = last_arg {
            let code = self.group_text(arg);
            self.push_raw(&format!("`{code}`"));
            return;
        }
        let mut start = node.end_byte();
        let rest = self.slice(start, self.src.len());
        let mut rest_chars = rest.char_indices();
        // `\mintinline{lang}{x}` and `\lstinline[opts]|x|`: skip to the code.
        let mut offset = 0;
        if name == "mintinline" {
            offset = rest.find('}').map_or(0, |i| i + 1);
        } else if rest.starts_with('[') {
            offset = rest.find(']').map_or(0, |i| i + 1);
        }
        if offset > 0 {
            start += offset;
            rest_chars = self.slice(start, self.src.len()).char_indices();
        }
        let Some((_, open)) = rest_chars.next() else { return };
        let close = if open == '{' { '}' } else { open };
        let body_start = start + open.len_utf8();
        let body = self.slice(body_start, self.src.len());
        let Some(len) = body.find([close, '\n']) else { return };
        if !body[len..].starts_with(close) {
            return;
        }
        self.push_raw(&format!("`{}`", &body[..len]));
        self.skip_to = body_start + len + close.len_utf8();
    }

    fn make_title(&mut self) {
        self.break_line();
        let lines = [
            self.title.clone().filter(|t| !t.is_empty()).map(|t| format!("**{t}**")),
            self.authors.clone().filter(|a| !a.is_empty()).map(|a| format!("*{a}*")),
            self.date.clone().filter(|d| !d.is_empty()),
        ];
        for line in lines.into_iter().flatten() {
            self.push_raw(&line);
            self.break_line();
        }
    }

    fn section(&mut self, node: Node, level: usize) {
        let command = 1 + node.kind().len();
        let starred = self.src.as_bytes().get(node.start_byte() + command) == Some(&b'*');
        let title_node = node.child_by_field_name("text");
        let title = title_node.map(|t| self.capture_group(t)).unwrap_or_default();
        let number = self.counters.section(level, starred);
        let depth = (level.saturating_sub(self.counters.min_level) + 1).min(6);
        let heading = match number {
            Some(n) if level == 0 => format!("Part {n}: {title}"),
            Some(n) => format!("{n} {title}"),
            None => title,
        };
        self.break_line();
        self.at = node.start_byte();
        self.push_raw(&format!("{} {heading}", "#".repeat(depth)));
        self.break_line();
        let from = title_node.map_or(node.start_byte() + command, |t| t.end_byte());
        self.body(node, from, node.end_byte());
    }

    fn item_marker(&mut self, label: Option<String>) -> String {
        let depth = self.lists.len().max(1);
        let indent = "  ".repeat(depth - 1);
        match (label, self.lists.last_mut()) {
            (Some(label), _) => format!("{indent}- **{label}** "),
            (None, Some(List::Enumerate(n))) => {
                *n += 1;
                if depth == 1 {
                    format!("{n}. ")
                } else {
                    format!("{indent}- {n}. ")
                }
            }
            _ => format!("{indent}- "),
        }
    }

    fn item(&mut self, node: Node) {
        let label_node = node.child_by_field_name("label");
        let label = label_node.map(|l| self.capture_group(l));
        self.break_line();
        self.at = node.start_byte();
        let marker = self.item_marker(label);
        self.push_raw(&marker);
        let from = label_node.map_or(node.start_byte() + "\\item".len(), |l| l.end_byte());
        self.body(node, from, node.end_byte());
    }

    fn caption(&mut self, node: Node) {
        let text = node
            .child_by_field_name("long")
            .map(|l| self.capture_group(l))
            .unwrap_or_default();
        let line = match (self.float, self.counters.caption(self.float)) {
            (Some(Float::Figure), Some(n)) => format!("*Figure {n}: {text}*"),
            (Some(Float::Table), Some(n)) => format!("*Table {n}: {text}*"),
            _ => format!("*{text}*"),
        };
        self.break_line();
        self.at = node.start_byte();
        self.push_raw(&line);
        self.break_line();
    }

    fn environment(&mut self, node: Node) {
        let name = self.env_name(node);
        let base = name.trim_end_matches('*');
        let begin = node.child_by_field_name("begin");
        let end = node.child_by_field_name("end");
        let mut from = begin.map_or(node.start_byte(), |b| b.end_byte());
        let to = end.map_or(node.end_byte(), |e| e.start_byte()).max(from);
        let end_at = end.map_or(node.end_byte(), |e| e.start_byte());

        // Arguments written right after `\begin{name}` (`{|l|r|}`, `{0.5\textwidth}`).
        let mut args = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.start_byte() < from {
                continue;
            }
            let is_group = child.kind().starts_with("curly_group") || child.kind().starts_with("brack_group");
            if !is_group || child.start_byte() != from {
                break;
            }
            args.push(child);
            from = child.end_byte();
        }
        self.dropped = true;

        if DISPLAY_MATH.contains(&base) {
            self.math_environment(node, name);
            return;
        }
        if let Some(kind) = list_kind(base) {
            self.lists.push(kind);
            self.body(node, from, to);
            self.lists.pop();
            self.at = end_at;
            self.break_line();
            return;
        }
        if TABULARS.contains(&base) {
            self.tabular(node, from, to, end_at);
            return;
        }
        if PICTURES.contains(&base) {
            self.break_line();
            self.push_raw(&format!("[{base}]"));
            self.break_line();
            return;
        }
        if matches!(base, "Verbatim" | "BVerbatim" | "LVerbatim" | "filecontents") || name == "verbatim*" {
            self.code_block(node, "");
            return;
        }
        if base == "abstract" {
            self.break_line();
            self.push_raw("**Abstract**");
            self.break_line();
            self.quote += 1;
            self.body(node, from, to);
            self.at = end_at;
            self.break_line();
            self.quote -= 1;
            return;
        }
        if matches!(base, "quote" | "quotation" | "verse" | "displayquote") {
            self.break_line();
            self.quote += 1;
            self.body(node, from, to);
            self.at = end_at;
            self.break_line();
            self.quote -= 1;
            return;
        }
        if base == "thebibliography" {
            self.break_line();
            self.push_raw("**References**");
            self.break_line();
            self.body(node, from, to);
            self.at = end_at;
            self.break_line();
            return;
        }
        if base == "frame" {
            self.break_line();
            if let Some(&title) = args.iter().find(|a| a.kind().starts_with("curly_group")) {
                let title = self.capture_group(title);
                self.push_raw(&format!("**{title}**"));
                self.break_line();
            }
            self.body(node, from, to);
            self.at = end_at;
            self.break_line();
            return;
        }
        if let Some(title) = theorem_title(base) {
            let option = begin
                .and_then(|b| b.child_by_field_name("options"))
                .map(|o| self.capture_group(o))
                .filter(|o| !o.is_empty());
            self.break_line();
            match option {
                Some(option) => self.push_raw(&format!("**{title} ({option}).** ")),
                None => self.push_raw(&format!("**{title}.** ")),
            }
            self.body(node, from, to);
            self.at = end_at;
            self.break_line();
            return;
        }
        let float = float_kind(base);
        let saved = self.float;
        if float.is_some() {
            self.float = float;
        }
        self.body(node, from, to);
        self.float = saved;
        self.at = end_at;
        self.dropped = true;
    }

    fn math_environment(&mut self, node: Node, name: &str) {
        let from = node
            .child_by_field_name("begin")
            .map_or(node.start_byte(), |b| b.end_byte());
        let to = node
            .child_by_field_name("end")
            .map_or(node.end_byte(), |e| e.start_byte())
            .max(from);
        let number = (name == "equation").then(|| {
            self.counters.equations += 1;
            self.counters.equations
        });
        let end = node.child_by_field_name("end").map_or(node.end_byte(), |e| e.start_byte());
        self.display_math(node, from, to, end, number);
    }

    /// Display math as a fence: its source where pictures can be shown, else
    /// one line of Unicode per `\\` row. `from..to` is the inside of `node`,
    /// `end` where its closing command starts.
    fn display_math(&mut self, node: Node, from: usize, to: usize, end: usize, number: Option<usize>) {
        let math = self.slice(from, to);
        if self.inline > 0 {
            self.space();
            self.push_raw(&latex_math::to_unicode(math));
            return;
        }
        let start = node.start_byte();
        self.break_line();
        if self.rich && self.quote == 0 {
            let number = number.map_or(String::new(), |n| format!(" {n}"));
            self.block_line(&format!("```{MATH_FENCE}{number}"), self.row_of(start));
            for (i, line) in self.text_of(node).split('\n').enumerate() {
                self.block_line(line.trim_end_matches('\r'), self.row_of(start) + i);
            }
        } else {
            self.block_line("```", self.row_of(start));
            for (offset, text) in equation_rows(math, number) {
                self.block_line(&text, self.row_of(from + offset));
            }
        }
        self.block_line("```", self.row_of(end));
        self.at = end;
        self.dropped = true;
    }

    /// Verbatim-like environments: a fence of their raw lines.
    fn code_block(&mut self, node: Node, language: &str) {
        let begin = node.child_by_field_name("begin");
        let end = node.child_by_field_name("end");
        let from = begin.map_or(node.start_byte(), |b| b.end_byte());
        let to = end.map_or(node.end_byte(), |e| e.start_byte()).max(from);
        let mut language = language.to_string();
        if let Some(lang) = begin.and_then(|b| b.child_by_field_name("language")) {
            language = self.group_text(lang).to_string();
        }
        let code = self.slice(from, to);
        let pieces: Vec<&str> = code.split('\n').collect();
        if self.inline > 0 {
            self.space();
            self.push_raw(&format!("`{}`", code.trim()));
            return;
        }
        // `\begin{lstlisting}[language=C]`: the options share the begin line.
        if let Some(first) = pieces.first()
            && let Some(options) = first.trim().strip_prefix('[')
            && let Some(lang) = options.split([',', ']']).find_map(|kv| kv.trim().strip_prefix("language="))
            && language.is_empty()
        {
            language = lang.trim().to_string();
        }
        self.break_line();
        self.block_line(&format!("```{language}"), self.row_of(node.start_byte()));
        let first_row = self.row_of(from);
        let last = pieces.len().saturating_sub(1);
        for (i, piece) in pieces.iter().enumerate() {
            let piece = piece.trim_end_matches('\r');
            let edge = i == 0 || (i == last && pieces.len() > 1);
            if edge && (piece.trim().is_empty() || (i == 0 && piece.trim_start().starts_with('['))) {
                continue;
            }
            self.block_line(piece, first_row + i);
        }
        let end_at = end.map_or(node.end_byte(), |e| e.start_byte());
        self.block_line("```", self.row_of(end_at));
        self.at = end_at;
        self.dropped = true;
    }

    fn tabular(&mut self, node: Node, from: usize, to: usize, end_at: usize) {
        if self.inline > 0 || self.table.is_some() {
            self.body(node, from, to);
            return;
        }
        self.break_line();
        self.table = Some(Table::default());
        self.inline += 1;
        self.body(node, from, to);
        self.inline -= 1;
        self.end_row();
        let table = self.table.take().unwrap_or_default();
        self.cur.clear();
        let columns = table.rows.iter().map(|(cells, _)| cells.len()).max().unwrap_or(0);
        for (i, (cells, row)) in table.rows.iter().enumerate() {
            let line = table_row(cells, columns);
            self.block_line(&line, *row);
            if i == 0 {
                self.block_line(&table_row(&vec!["---".to_string(); columns], columns), *row);
            }
        }
        self.at = end_at;
        self.dropped = true;
    }

    fn cell(&mut self) {
        let text = std::mem::take(&mut self.cur).trim().replace('|', "¦");
        let at = self.row_of(self.at);
        if let Some(table) = &mut self.table {
            table.origin.get_or_insert(at);
            table.cells.push(text);
        }
    }

    fn end_row(&mut self) {
        self.cell();
        if let Some(table) = &mut self.table {
            let cells = std::mem::take(&mut table.cells);
            let origin = table.origin.take().unwrap_or(0);
            if cells.iter().any(|c| !c.is_empty()) {
                table.rows.push((cells, origin));
            }
        }
    }
}

fn table_row(cells: &[String], columns: usize) -> String {
    let mut line = String::from("|");
    for i in 0..columns.max(1) {
        line.push(' ');
        line.push_str(cells.get(i).map_or("", String::as_str));
        line.push_str(" |");
    }
    line
}

/// `\begin{document}` at the top level (or inside a top-level parse error).
fn find_document<'t>(node: Node<'t>, c: &Converter) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    let children: Vec<Node<'t>> = node.named_children(&mut cursor).collect();
    for child in children {
        match child.kind() {
            "generic_environment" if c.env_name(child) == "document" => return Some(child),
            "ERROR" => {
                if let Some(doc) = find_document(child, c) {
                    return Some(doc);
                }
            }
            _ => {}
        }
    }
    None
}

/// `a, b` from a `{a,b}` key list.
fn join_list(keys: &str) -> String {
    keys.split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Split display math on its top-level `\\` (not inside braces or a nested
/// `\begin…\end`, where they separate matrix rows), with each row's offset.
fn math_rows(math: &str) -> Vec<(usize, &str)> {
    let bytes = math.as_bytes();
    let mut rows = Vec::new();
    let (mut depth, mut envs, mut start, mut i) = (0i32, 0i32, 0usize, 0usize);
    while i < bytes.len() {
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            b'\\' if math[i..].starts_with("\\begin") => envs += 1,
            b'\\' if math[i..].starts_with("\\end") => envs -= 1,
            b'\\' if bytes.get(i + 1) == Some(&b'\\') && depth <= 0 && envs <= 0 => {
                rows.push((start, &math[start..i]));
                i += 2;
                // `\\[2pt]`
                if bytes.get(i) == Some(&b'[')
                    && let Some(close) = math[i..].find(']')
                {
                    i += close + 1;
                }
                start = i;
                continue;
            }
            b'\\' => i += 1, // skip the escaped character (`\{`, `\\` inside groups)
            _ => {}
        }
        i += 1;
    }
    rows.push((start, &math[start.min(math.len())..]));
    rows.into_iter()
        .map(|(offset, row)| {
            // Rows usually start on their own line: count from there.
            let lead = row.len() - row.trim_start().len();
            (offset + lead, row)
        })
        .collect()
}

/// The accent a one-character (or letter) accent command puts on.
fn accent_char(name: &str) -> Option<char> {
    Some(match name {
        "'" => '\'',
        "`" => '`',
        "\"" => '"',
        "^" => '^',
        "~" => '~',
        "=" => '=',
        "." => '.',
        "u" => 'u',
        "v" => 'v',
        "H" => 'H',
        "c" => 'c',
        "r" => 'r',
        "k" => 'k',
        _ => return None,
    })
}

/// `base` with `accent`, precomposed: the preview draws one char per cell,
/// so a combining mark would replace its letter instead of sitting on it.
fn compose(accent: char, base: char) -> char {
    let base = match base {
        'ı' => 'i',
        'ȷ' => 'j',
        c => c,
    };
    let (from, to) = match accent {
        '\'' => ("aeiouyAEIOUYcnsrzlCNSRZL", "áéíóúýÁÉÍÓÚÝćńśŕźĺĆŃŚŔŹĹ"),
        '`' => ("aeiouAEIOU", "àèìòùÀÈÌÒÙ"),
        '"' => ("aeiouyAEIOUY", "äëïöüÿÄËÏÖÜŸ"),
        '^' => ("aeiouAEIOUcgshjwyCGSHJWY", "âêîôûÂÊÎÔÛĉĝŝĥĵŵŷĈĜŜĤĴŴŶ"),
        '~' => ("anoiuANOIU", "ãñõĩũÃÑÕĨŨ"),
        '=' => ("aeiouAEIOU", "āēīōūĀĒĪŌŪ"),
        '.' => ("czegCZEGI", "ċżėġĊŻĖĠİ"),
        'u' => ("agiuAGIU", "ăğĭŭĂĞĬŬ"),
        'v' => ("csznrdteCSZNRDTE", "čšžňřďťěČŠŽŇŘĎŤĚ"),
        'H' => ("ouOU", "őűŐŰ"),
        'c' => ("cstgCSTG", "çşţģÇŞŢĢ"),
        'r' => ("auAU", "åůÅŮ"),
        'k' => ("aeiuAEIU", "ąęįųĄĘĮŲ"),
        _ => return base,
    };
    from.chars()
        .position(|c| c == base)
        .and_then(|i| to.chars().nth(i))
        .unwrap_or(base)
}

/// Text-mode commands that stand for a character (or nothing).
fn text_symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        "LaTeX" => "LaTeX",
        "LaTeXe" => "LaTeX2ε",
        "TeX" => "TeX",
        "BibTeX" => "BibTeX",
        "XeLaTeX" => "XeLaTeX",
        "LuaLaTeX" => "LuaLaTeX",
        "ldots" | "dots" | "textellipsis" => "…",
        "S" => "§",
        "P" => "¶",
        "ss" => "ß",
        "ae" => "æ",
        "AE" => "Æ",
        "oe" => "œ",
        "OE" => "Œ",
        "o" => "ø",
        "O" => "Ø",
        "aa" => "å",
        "AA" => "Å",
        "l" => "ł",
        "L" => "Ł",
        "i" => "ı",
        "j" => "ȷ",
        "copyright" | "textcopyright" => "©",
        "textregistered" => "®",
        "texttrademark" => "™",
        "dag" | "textdagger" => "†",
        "ddag" | "textdaggerdbl" => "‡",
        "textbullet" => "•",
        "textendash" => "–",
        "textemdash" => "—",
        "textquoteleft" => "‘",
        "textquoteright" => "’",
        "textquotedblleft" => "“",
        "textquotedblright" => "”",
        "euro" | "texteuro" => "€",
        "pounds" | "textsterling" => "£",
        "textdegree" | "degree" => "°",
        "textbackslash" => "\\",
        "textasciitilde" => "~",
        "textasciicircum" => "^",
        "textbar" => "|",
        "textless" => "<",
        "textgreater" => ">",
        "textunderscore" => "_",
        "guillemotleft" | "guillemetleft" => "«",
        "guillemotright" | "guillemetright" => "»",
        "textperthousand" => "‰",
        "checkmark" => "✓",
        "textmu" => "µ",
        "%" => "%",
        "&" => "&",
        "$" => "$",
        "_" => "_",
        "#" => "#",
        "{" => "{",
        "}" => "}",
        " " | "," | ";" | ":" | ">" | "quad" | "qquad" | "enspace" | "thinspace" | "space"
        | "nobreakspace" => " ",
        "@" | "-" | "/" | "!" | "today" => "",
        _ => return None,
    })
}

/// The pre-pass: heading levels in use, and the number each `\label` gets.
struct Numbering<'a, 's> {
    src: &'a Converter<'s>,
    counters: Counters,
    refs: HashMap<String, String>,
    float: Option<Float>,
    min_level: Option<usize>,
    base_level: Option<usize>,
}

impl Numbering<'_, '_> {
    /// Shallowest heading and numbered levels used. Headings only sit in
    /// the document, other headings, environments and parse errors.
    fn levels(&mut self, node: Node, from: usize, to: usize) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.start_byte() < from || child.start_byte() >= to {
                continue;
            }
            let kind = child.kind();
            if let Some(level) = section_level(kind) {
                self.min_level = Some(self.min_level.map_or(level, |m| m.min(level)));
                if (1..=4).contains(&level) {
                    self.base_level = Some(self.base_level.map_or(level, |m| m.min(level)));
                }
            } else if !matches!(kind, "generic_environment" | "ERROR") {
                continue;
            }
            self.levels(child, child.start_byte(), child.end_byte());
        }
    }

    /// Number headings, captions and equations in document order; record
    /// what each `\label` refers to (the innermost numbered thing before it,
    /// scoped by environments like LaTeX's `\@currentlabel`).
    fn scan(&mut self, node: Node, from: usize, to: usize, label: &mut String) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.start_byte() < from || child.start_byte() >= to {
                continue;
            }
            let kind = child.kind();
            if matches!(
                kind,
                "word" | "operator" | "delimiter" | "command_name" | "inline_formula" | "displayed_equation"
            ) {
                continue;
            }
            if kind == "label_definition" {
                let name = child
                    .child_by_field_name("name")
                    .map_or("", |n| self.src.group_text(n));
                if !label.is_empty() && !name.is_empty() {
                    self.refs.insert(name.to_string(), label.clone());
                }
                continue;
            }
            if SKIP.contains(&kind) || CODE_KINDS.contains(&kind) {
                continue;
            }
            if let Some(level) = section_level(kind) {
                let command = 1 + kind.len();
                let starred = self.src.src.as_bytes().get(child.start_byte() + command) == Some(&b'*');
                if let Some(n) = self.counters.section(level, starred) {
                    *label = n;
                }
                self.scan(child, child.start_byte(), child.end_byte(), label);
                continue;
            }
            match kind {
                "generic_environment" | "math_environment" => {
                    let name = self.src.env_name(child);
                    let base = name.trim_end_matches('*');
                    if PICTURES.contains(&base) {
                        continue;
                    }
                    let mut inner = label.clone();
                    if name == "equation" {
                        self.counters.equations += 1;
                        inner = self.counters.equations.to_string();
                    }
                    let saved = self.float;
                    if let Some(float) = float_kind(base) {
                        self.float = Some(float);
                    }
                    self.scan(child, child.start_byte(), child.end_byte(), &mut inner);
                    self.float = saved;
                }
                "caption" => {
                    if let Some(n) = self.counters.caption(self.float) {
                        *label = n.to_string();
                    }
                    // `\caption{…\label{fig:x}}`
                    self.scan(child, child.start_byte(), child.end_byte(), label);
                }
                "generic_command" if self.src.command_name(child) == "appendix" => {
                    self.counters.start_appendix();
                }
                _ => self.scan(child, child.start_byte(), child.end_byte(), label),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{to_markdown, to_rich_markdown};

    fn convert(src: &str) -> (String, Vec<usize>) {
        let out = to_markdown(src, None);
        (out.text, out.line_map.expect("LaTeX always maps its lines"))
    }

    fn md(src: &str) -> String {
        convert(src).0
    }

    #[test]
    fn preamble_is_skipped_and_the_title_shows_at_maketitle() {
        let src = "\\documentclass{article}\n\\usepackage{amsmath}\n\\title{A Test}\n\\author{Ada \\and Alan}\n\\date{2026}\n\\begin{document}\n\\maketitle\nHello.\n\\end{document}\n";
        assert_eq!(md(src), "**A Test**\n*Ada, Alan*\n2026\nHello.");
    }

    #[test]
    fn sections_are_numbered_headings_and_refs_resolve() {
        let src = "\\section{Intro}\\label{sec:a}\nText.\n\\subsection{More}\\label{sec:b}\nSee \\ref{sec:b} and \\ref{sec:a} and \\ref{nope}.\n\\section*{Unnumbered}\n\\section{Two}\n";
        assert_eq!(
            md(src),
            "# 1 Intro\nText.\n## 1.1 More\nSee 1.1 and 1 and [nope].\n# Unnumbered\n# 2 Two"
        );
    }

    #[test]
    fn appendix_letters_the_top_level() {
        let src = "\\section{A}\n\\appendix\n\\section{Extra}\n\\subsection{Sub}\n";
        assert_eq!(md(src), "# 1 A\n# A Extra\n## A.1 Sub");
    }

    #[test]
    fn inline_markup_typography_and_escapes() {
        let src = "Plain \\textbf{bold}, \\emph{it}, \\texttt{a--b} and \\href{https://x.org}{site}.\n``double'' and `single'; dashes -- and ---; \\% \\& \\$ \\_ \\#; caf\\'e na\\\"ive \\v{c}\n";
        assert_eq!(
            md(src),
            "Plain **bold**, *it*, `a--b` and [site](https://x.org).\n“double” and ‘single’; dashes – and —; % & $ _ #; café naïve č"
        );
    }

    #[test]
    fn lists_nest_and_number() {
        let src = "\\begin{itemize}\n  \\item One\n  \\item Two\n  \\begin{enumerate}\n    \\item A\n    \\item B\n  \\end{enumerate}\n\\end{itemize}\n\\begin{enumerate}\n\\item X\n\\item Y\n\\end{enumerate}\n\\begin{description}\n\\item[Term] Def.\n\\end{description}\n";
        assert_eq!(
            md(src),
            "- One\n- Two\n  - 1. A\n  - 2. B\n1. X\n2. Y\n- **Term** Def."
        );
    }

    #[test]
    fn math_inline_display_and_numbered_equations() {
        let src = "Inline $\\alpha + \\beta \\leq \\gamma$.\n\\begin{equation}\\label{eq:e}\n  E = mc^2\n\\end{equation}\nBy \\eqref{eq:e}.\n\\begin{align}\n  a &= b \\\\\n  c &= d\n\\end{align}\n\\[ x^2 \\]\n";
        assert_eq!(
            md(src),
            "Inline α + β ≤ γ.\n```\nE = mc²   (1)\n```\nBy (1).\n```\na = b\nc = d\n```\n```\nx²\n```"
        );
    }

    #[test]
    fn tables_become_markdown_tables_with_captions() {
        let src = "\\begin{table}\n\\begin{tabular}{|l|r|}\n\\hline\nName & Value \\\\\n\\hline\nalpha & 1 \\\\\n\\end{tabular}\n\\caption{Small.}\\label{tab:s}\n\\end{table}\nSee Table~\\ref{tab:s}.\n";
        assert_eq!(
            md(src),
            "| Name | Value |\n| --- | --- |\n| alpha | 1 |\n*Table 1: Small.*\nSee Table 1."
        );
    }

    #[test]
    fn verbatim_quote_abstract_and_theorems() {
        let src = "\\begin{verbatim}\nfn main() { % kept }\n\n  x\n\\end{verbatim}\n\\begin{quote}\nQuoted.\n\\end{quote}\n\\begin{abstract}\nShort.\n\\end{abstract}\n\\begin{theorem}[Pythagoras]\nTrue.\n\\end{theorem}\n";
        assert_eq!(
            md(src),
            "```\nfn main() { % kept }\n\n  x\n```\n> Quoted.\n**Abstract**\n> Short.\n**Theorem (Pythagoras).**\nTrue."
        );
    }

    #[test]
    fn comments_and_markup_only_lines_vanish_but_blank_lines_stay() {
        let src = "First.\n% a comment\n\\label{x}\n\nSecond.\n\n\n\nThird.\n";
        assert_eq!(md(src), "First.\n\nSecond.\n\nThird.");
    }

    #[test]
    fn every_buffer_line_maps_in_order() {
        let src = "\\documentclass{article}\n\\begin{document}\n\\section{A}\nText\n% gone\n\\begin{itemize}\n\\item x\n\\end{itemize}\n\\begin{equation}\nx\n\\end{equation}\n\\end{document}\nafter\n";
        let (text, map) = convert(src);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(map.len(), src.split('\n').count());
        assert!(map.windows(2).all(|w| w[0] <= w[1]), "{map:?}");
        // `\section{A}` (line 2) is the heading, `Text` (3) its line, the
        // comment (4) maps to the next shown line, `\item x` (6) its item.
        assert_eq!(lines[map[2]], "# 1 A");
        assert_eq!(lines[map[3]], "Text");
        assert_eq!(lines[map[4]], "- x");
        assert_eq!(lines[map[6]], "- x");
        assert_eq!(lines[map[8]], "```");
        assert_eq!(lines[map[9]], "x   (1)");
        // Preamble lines map to the top, lines after the document past the end.
        assert_eq!(map[0], 0);
        assert_eq!(map[13], lines.len());
    }

    #[test]
    fn rich_sources_keep_the_line_map() {
        let src = "\\documentclass{article}\n\\graphicspath{{figs/}{img/}}\n\\newcommand{\\R}{\\mathbb{R}}\n\\begin{document}\n\\section{A}\nText \\includegraphics{inline} more.\n\n\\begin{figure}\n  \\centering\n  \\includegraphics[width=\\textwidth]{plot}\n  \\caption{Plot}\n\\end{figure}\n\\begin{align}\n  a &= b \\\\\n  % a comment\n  c &= d\n\\end{align}\nText: \\[ x^2 \\] and $y$.\n\\begin{itemize}\n\\item \\includegraphics{small}\n\\item $$ z $$\n\\end{itemize}\n\\begin{equation}\nE = mc^2\n\\end{equation}\n\\begin{quote}\n\\[ q \\]\n\\end{quote}\nEnd.\n\\end{document}\n";
        let out = to_rich_markdown(src, None);
        let lines: Vec<&str> = out.text.lines().collect();
        let map = out.line_map.expect("LaTeX always maps its lines");
        assert_eq!(map.len(), src.split('\n').count());
        assert!(map.windows(2).all(|w| w[0] <= w[1]), "{map:?}");
        for (row, want) in [
            (4, "# 1 A"),
            (9, "![image: plot](<plot>)"),
            (10, "*Figure 1: Plot*"),
            (19, "- [image: small]"),
            (28, "End."),
        ] {
            assert_eq!(lines[map[row]], want, "line {row}\n{}", out.text);
        }
        assert_eq!(out.graphics, ["figs/", "img/"]);

        // Without pictures nothing of it shows.
        let plain = to_markdown(src, None);
        assert!(!plain.text.contains("!["), "{}", plain.text);
        assert!(plain.graphics.is_empty());
    }

    #[test]
    fn inline_verbatim_keeps_the_rest_of_the_line() {
        let src = "Text \\verb|a{b}| and \\lstinline{x_1} code.\\\\[2pt]\nNext.\n";
        assert_eq!(md(src), "Text `a{b}` and `x_1` code.\nNext.");
    }

    #[test]
    fn labels_inside_captions_and_pagerefs() {
        let src = "\\begin{figure}\n\\caption{A plot\\label{fig:p}}\n\\end{figure}\nFigure~\\ref{fig:p} on p.~\\pageref{fig:p}.\n";
        assert_eq!(md(src), "*Figure 1: A plot*\nFigure 1 on p. [fig:p].");
    }

    #[test]
    fn no_document_environment_converts_the_whole_file() {
        assert_eq!(md("\\section{Only}\nBody.\n"), "# 1 Only\nBody.");
        assert_eq!(md(""), "");
    }

    #[test]
    fn broken_input_does_not_panic() {
        for src in [
            "\\begin{itemize}\n\\item x",
            "\\section{",
            "$x",
            "\\[ a",
            "\\begin{tabular}{l}\na & b",
            "\\verb|abc",
            "}}}{{{",
            "\\begin{verbatim}",
            "\\'",
        ] {
            let (_, map) = convert(src);
            assert_eq!(map.len(), src.split('\n').count(), "{src:?}");
        }
    }
}
