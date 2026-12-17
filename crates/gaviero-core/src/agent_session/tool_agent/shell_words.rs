//! A reader for shell commands: which words and redirects a command holds.
//!
//! It only looks at the text. It never touches the disk or the environment,
//! and it runs nothing. The shell policy ([`super::policy`]) uses it to find
//! the files a command names and the parts that need a question first.
//!
//! It is not a full shell parser. Whatever it cannot read with certainty sets
//! [`Scan::unclear`], and the rest of the text is still read as well as it
//! can be, so a file named after the unclear part is found too.

/// One command text, taken apart.
#[derive(Debug, Default)]
pub(crate) struct Scan {
    pub segments: Vec<Segment>,
    /// Set when the text cannot be read with certainty.
    pub unclear: Option<&'static str>,
}

/// One simple command of a compound one.
#[derive(Debug, Default)]
pub(crate) struct Segment {
    pub words: Vec<Word>,
    pub redirects: Vec<Redirect>,
    /// What ended it: "", "&&", "||", ";", "|", "|&", "&", "\n", "(", ")".
    /// The inside of a substitution starts after "(" and ends with ")".
    pub end: &'static str,
    /// How many parentheses and backticks are open around it.
    pub depth: usize,
    /// The bodies of its here-documents ([`scan_whole`] only).
    pub here: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Redirect {
    pub op: String,
    /// `None` when nothing follows the operator.
    pub target: Option<Word>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Word {
    pub pieces: Vec<Piece>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Piece {
    /// Literal: quoted or escaped. `*`, `{`, `~` mean nothing here.
    Quoted(String),
    /// Bare text: globs, braces and a leading `~` are live.
    Bare(String),
    Var {
        name: String,
        /// `$NAME`, not `${NAME}`. The shell expands braces first, so one
        /// right behind it can still add to the name: `$A{b,c}` is `$Ab $Ac`.
        open: bool,
    },
    /// `${x:-y}`, `$1`, `$@`, `$*`, `$!`, a substitution.
    Unknown,
}

impl Word {
    /// The word's text when every piece is literal or bare text.
    pub fn text(&self) -> Option<String> {
        let mut out = String::new();
        for piece in &self.pieces {
            match piece {
                Piece::Quoted(text) | Piece::Bare(text) => out.push_str(text),
                Piece::Var { .. } | Piece::Unknown => return None,
            }
        }
        Some(out)
    }

    fn push_char(&mut self, c: char, quoted: bool) {
        if let Some(Piece::Var { name, open: true }) = self.pieces.last_mut()
            && !quoted
            && is_name_char(c)
        {
            name.push(c);
            return;
        }
        match (self.pieces.last_mut(), quoted) {
            (Some(Piece::Quoted(text)), true) | (Some(Piece::Bare(text)), false) => text.push(c),
            (_, true) => self.pieces.push(Piece::Quoted(c.to_string())),
            (_, false) => self.pieces.push(Piece::Bare(c.to_string())),
        }
    }
}

fn is_name_char(c: char) -> bool {
    c == '_' || c.is_ascii_alphanumeric()
}

/// `text` as a shell variable name.
pub(crate) fn is_name(text: &str) -> bool {
    text.chars().all(is_name_char) && !text.starts_with(|c: char| c.is_ascii_digit())
        && !text.is_empty()
}

/// Take a command text apart.
pub(crate) fn scan(command: &str) -> Scan {
    let mut scanner = Scanner {
        chars: command.chars().collect(),
        ..Scanner::default()
    };
    scanner.run();
    scanner.out
}

/// Like [`scan`], with every command in one piece: what stands behind a
/// substitution stays in the segment it was cut from, and the commands inside
/// the substitution come before it, as the shell runs them. The text of a
/// here-document is no command; it is in [`Segment::here`].
pub(crate) fn scan_whole(command: &str) -> Scan {
    let mut scanner = Scanner {
        chars: command.chars().collect(),
        whole: true,
        ..Scanner::default()
    };
    scanner.run();
    scanner.out
}

/// An open `(` or backtick.
struct Open {
    /// What closes it: `)` or a backtick.
    close: char,
    /// A substitution, not a plain subshell.
    substitution: bool,
    /// Whether it was opened inside double quotes.
    in_double: bool,
    /// What was being read when a substitution started ([`scan_whole`]).
    outer: Option<Outer>,
}

/// A command a substitution stands in, as far as it was read.
struct Outer {
    segment: Segment,
    word: Option<Word>,
    pending: Option<String>,
}

/// A here-document whose text starts on the next line.
struct HereDocument {
    /// Position of its command in [`Scan::segments`].
    segment: usize,
    /// The line that ends the text.
    delimiter: String,
    /// `<<-`: tabs before that line do not count.
    skip_tabs: bool,
}

#[derive(Default)]
struct Scanner {
    chars: Vec<char>,
    pos: usize,
    in_double: bool,
    open: Vec<Open>,
    word: Option<Word>,
    /// A redirect operator waiting for its target.
    pending: Option<String>,
    segment: Segment,
    /// Set by [`scan_whole`].
    whole: bool,
    /// Here-documents whose text has not started yet.
    here: Vec<HereDocument>,
    out: Scan,
}

impl Scanner {
    /// Go on with the command a closed substitution was cut from.
    fn resume(&mut self, outer: Option<Outer>) {
        if let Some(outer) = outer {
            self.segment = outer.segment;
            self.word = outer.word;
            self.pending = outer.pending;
        }
    }

    /// Step over the text of the here-documents that start on this line.
    fn here_documents(&mut self) {
        for document in std::mem::take(&mut self.here) {
            let mut body = String::new();
            while self.pos < self.chars.len() {
                let rest = &self.chars[self.pos..];
                let len = rest.iter().position(|c| *c == '\n').unwrap_or(rest.len());
                let line: String = rest[..len].iter().collect();
                self.pos = (self.pos + len + 1).min(self.chars.len());
                let bare = if document.skip_tabs {
                    line.trim_start_matches('\t')
                } else {
                    line.as_str()
                };
                if bare == document.delimiter {
                    break;
                }
                body.push_str(&line);
                body.push('\n');
            }
            if let Some(segment) = self.out.segments.get_mut(document.segment) {
                segment.here.push(body);
            }
        }
    }

    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.pos + ahead).copied()
    }

    fn unclear(&mut self, why: &'static str) {
        self.out.unclear.get_or_insert(why);
    }

    fn word(&mut self) -> &mut Word {
        self.word.get_or_insert_default()
    }

    fn end_word(&mut self) {
        let Some(word) = self.word.take() else {
            return;
        };
        match self.pending.take() {
            Some(op) => self.segment.redirects.push(Redirect {
                op,
                target: Some(word),
            }),
            None => self.segment.words.push(word),
        }
    }

    fn end_redirect_without_target(&mut self) {
        if let Some(op) = self.pending.take() {
            self.segment.redirects.push(Redirect { op, target: None });
        }
    }

    /// Close the segment. An empty one is dropped, except before a lone `&`:
    /// `(a) &` still starts something in the background.
    fn end_segment(&mut self, end: &'static str) {
        self.end_word();
        self.end_redirect_without_target();
        let mut segment = std::mem::take(&mut self.segment);
        if segment.words.is_empty() && segment.redirects.is_empty() && end != "&" {
            return;
        }
        segment.end = end;
        segment.depth = self.open.len();
        if self.whole {
            let at = self.out.segments.len();
            let documents = segment.redirects.iter().filter_map(|redirect| {
                let skip_tabs = match redirect.op.as_str() {
                    "<<" => false,
                    "<<-" => true,
                    _ => return None,
                };
                Some(HereDocument {
                    segment: at,
                    delimiter: redirect.target.as_ref()?.text()?,
                    skip_tabs,
                })
            });
            self.here.extend(documents);
        }
        self.out.segments.push(segment);
    }

    fn run(&mut self) {
        // Right after a substitution the text goes on in the same word, so a
        // `#` there starts no comment.
        let mut glued = false;
        while let Some(c) = self.peek(0) {
            let was_glued = std::mem::take(&mut glued);
            if self.in_double {
                self.double_quoted(c);
                continue;
            }
            match c {
                ' ' | '\t' => {
                    self.pos += 1;
                    self.end_word();
                }
                '\n' => {
                    self.operator(1, "\n");
                    self.here_documents();
                }
                ';' => self.operator(1, ";"),
                '|' => match self.peek(1) {
                    Some('|') => self.operator(2, "||"),
                    Some('&') => self.operator(2, "|&"),
                    _ => self.operator(1, "|"),
                },
                '&' => match (self.peek(1), self.peek(2)) {
                    (Some('&'), _) => self.operator(2, "&&"),
                    (Some('>'), Some('>')) => self.redirect("&>>"),
                    (Some('>'), _) => self.redirect("&>"),
                    _ => self.operator(1, "&"),
                },
                '<' | '>' => self.angle(c),
                '(' => {
                    let before = self.word.as_ref().and_then(|word| word.pieces.last());
                    if let Some(Piece::Bare(text)) = before
                        && text.ends_with(['?', '*', '+', '@', '!'])
                    {
                        self.unclear("an extended pattern");
                    }
                    self.operator(1, "(");
                    self.open.push(Open {
                        close: ')',
                        substitution: false,
                        in_double: false,
                        outer: None,
                    });
                }
                ')' => {
                    self.operator(1, ")");
                    if self.open.last().is_some_and(|o| o.close == ')')
                        && let Some(open) = self.open.pop()
                    {
                        self.in_double = open.in_double;
                        glued = open.substitution;
                        self.resume(open.outer);
                    }
                }
                '`' => glued = self.backtick(),
                '\'' => self.single_quoted(),
                '"' => {
                    self.pos += 1;
                    self.open_quote();
                    self.in_double = true;
                }
                '\\' => self.escape(),
                '$' => self.dollar(),
                '#' if self.word.is_none() && !was_glued => {
                    self.unclear("a comment");
                    while self.peek(0).is_some_and(|c| c != '\n') {
                        self.pos += 1;
                    }
                }
                _ => {
                    self.pos += 1;
                    self.word().push_char(c, false);
                }
            }
        }
        if self.in_double {
            self.unclear("an unterminated quote");
        }
        if !self.open.is_empty() {
            self.unclear("an unclosed parenthesis");
        }
        self.end_segment("");
        while let Some(open) = self.open.pop() {
            self.resume(open.outer);
            self.end_segment("");
        }
    }

    fn operator(&mut self, len: usize, end: &'static str) {
        self.pos += len;
        self.end_segment(end);
    }

    /// `<` or `>` outside quotes.
    fn angle(&mut self, first: char) {
        match (first, self.peek(1), self.peek(2)) {
            (_, Some('('), _) => {
                self.pos += 2;
                self.substitution(')');
            }
            ('<', Some('<'), Some('<')) => self.redirect("<<<"),
            ('<', Some('<'), Some('-')) => {
                self.unclear("a here-document");
                self.redirect("<<-");
            }
            ('<', Some('<'), _) => {
                self.unclear("a here-document");
                self.redirect("<<");
            }
            ('<', Some('>'), _) => self.redirect("<>"),
            ('<', Some('&'), _) => self.redirect("<&"),
            ('>', Some('>'), _) => self.redirect(">>"),
            ('>', Some('|'), _) => self.redirect(">|"),
            ('>', Some('&'), _) => self.redirect(">&"),
            ('<', ..) => self.redirect("<"),
            _ => self.redirect(">"),
        }
    }

    fn redirect(&mut self, op: &str) {
        self.pos += op.chars().count();
        // `2>`: the number names a stream, it is no argument. `2&>` is one.
        let is_stream = !op.starts_with('&')
            && self.word.as_ref().is_some_and(|word| {
                matches!(word.pieces.as_slice(),
                    [Piece::Bare(text)] if text.chars().all(|c| c.is_ascii_digit()))
            });
        if is_stream {
            self.word = None;
        }
        self.end_word();
        self.end_redirect_without_target();
        self.pending = Some(op.to_string());
    }

    /// A quote starts a word even when nothing is in it (`''`).
    fn open_quote(&mut self) {
        let word = self.word();
        if !matches!(word.pieces.last(), Some(Piece::Quoted(_))) {
            word.pieces.push(Piece::Quoted(String::new()));
        }
    }

    fn single_quoted(&mut self) {
        self.pos += 1;
        self.open_quote();
        while let Some(c) = self.peek(0) {
            self.pos += 1;
            if c == '\'' {
                return;
            }
            self.word().push_char(c, true);
        }
        self.unclear("an unterminated quote");
    }

    fn double_quoted(&mut self, c: char) {
        match c {
            '"' => {
                self.pos += 1;
                self.in_double = false;
            }
            '\\' => match self.peek(1) {
                Some('\n') => self.pos += 2,
                Some(next @ ('$' | '`' | '"' | '\\')) => {
                    self.pos += 2;
                    self.word().push_char(next, true);
                }
                _ => {
                    self.pos += 1;
                    self.word().push_char('\\', true);
                }
            },
            '$' => self.dollar(),
            '`' => {
                self.backtick();
            }
            _ => {
                self.pos += 1;
                self.word().push_char(c, true);
            }
        }
    }

    /// A backslash outside quotes.
    fn escape(&mut self) {
        match self.peek(1) {
            Some('\n') => self.pos += 2,
            Some(next) => {
                self.pos += 2;
                self.word().push_char(next, true);
            }
            None => {
                self.pos += 1;
                self.word().push_char('\\', true);
            }
        }
    }

    /// Start a substitution. Its opening characters are already read.
    fn substitution(&mut self, close: char) {
        self.unclear("command substitution");
        self.word().pieces.push(Piece::Unknown);
        let outer = if self.whole {
            Some(Outer {
                segment: std::mem::take(&mut self.segment),
                word: self.word.take(),
                pending: self.pending.take(),
            })
        } else {
            self.end_segment("(");
            None
        };
        self.open.push(Open {
            close,
            substitution: true,
            in_double: std::mem::take(&mut self.in_double),
            outer,
        });
    }

    /// A backtick closes the innermost open one, else it opens one.
    /// True when it closed one.
    fn backtick(&mut self) -> bool {
        self.pos += 1;
        match self.open.iter().rposition(|open| open.close == '`') {
            Some(at) => {
                self.end_segment(")");
                self.in_double = self.open[at].in_double;
                let outer = self.open[at].outer.take();
                self.open.truncate(at);
                self.resume(outer);
                true
            }
            None => {
                self.substitution('`');
                false
            }
        }
    }

    fn dollar(&mut self) {
        let Some(next) = self.peek(1) else {
            self.pos += 1;
            let quoted = self.in_double;
            self.word().push_char('$', quoted);
            return;
        };
        match next {
            '(' => {
                self.pos += 2;
                self.substitution(')');
            }
            '{' => {
                self.pos += 2;
                self.braced_variable();
            }
            '\'' | '"' if !self.in_double => {
                // `$'…'` has escapes of its own. The quote is read next.
                self.pos += 1;
                self.unclear("a $'…' or $\"…\" string");
            }
            '?' | '$' | '#' => {
                self.pos += 2;
                self.word().push_char('0', true);
            }
            // `$!` is empty as long as nothing runs in the background.
            '0'..='9' | '@' | '*' | '!' => {
                self.pos += 2;
                self.word().pieces.push(Piece::Unknown);
            }
            c if c == '_' || c.is_ascii_alphabetic() => {
                self.pos += 1;
                let mut name = String::new();
                while let Some(c) = self.peek(0)
                    && is_name_char(c)
                {
                    name.push(c);
                    self.pos += 1;
                }
                let open = !self.in_double;
                self.variable(name, open);
            }
            _ => {
                if !self.in_double && matches!(next, ',' | '}') {
                    // `{$,a}HOME` is `$HOME aHOME`.
                    self.unclear("a $ at the end of a part in braces");
                }
                self.pos += 1;
                let quoted = self.in_double;
                self.word().push_char('$', quoted);
            }
        }
    }

    fn variable(&mut self, name: String, open: bool) {
        // `$_` is the last word of the command before, not a fixed value.
        let piece = if name == "_" {
            Piece::Unknown
        } else {
            Piece::Var { name, open }
        };
        self.word().pieces.push(piece);
    }

    /// `${…}`, after its `${`.
    fn braced_variable(&mut self) {
        let start = self.pos;
        let mut depth = 0usize;
        let mut in_double = false;
        while let Some(c) = self.peek(0) {
            match c {
                '\\' => self.pos += 1,
                '"' => in_double = !in_double,
                '\'' if !in_double && !self.in_double => {
                    self.pos += 1;
                    while self.peek(0).is_some_and(|c| c != '\'') {
                        self.pos += 1;
                    }
                }
                '$' if self.peek(1) == Some('{') => {
                    self.pos += 1;
                    depth += 1;
                }
                '}' if !in_double && depth > 0 => depth -= 1,
                '}' if !in_double => break,
                _ => {}
            }
            self.pos += 1;
        }
        // An escape at the very end steps past the text.
        let end = self.pos.min(self.chars.len());
        let inside: String = self.chars[start..end].iter().collect();
        if end == self.chars.len() {
            self.unclear("an unterminated ${…}");
        }
        self.pos = end + 1;
        if inside.contains("$(") || inside.contains('`') {
            self.unclear("command substitution");
        }
        if is_name(&inside) {
            self.variable(inside, false);
        } else {
            self.word().pieces.push(Piece::Unknown);
        }
    }
}

/// One character of a word, or a piece that stands for a value.
#[derive(Clone)]
enum Unit {
    Char(char, bool),
    Value(Piece),
}

/// Characters a word's alternatives may have together.
const UNIT_LIMIT: usize = 100_000;

/// The word's alternatives after brace expansion, `None` past `limit` or when
/// they are too long together.
///
/// Only bare characters count: `"{a,b}"` stays as it is. A brace without its
/// partner, or with neither a comma nor a range inside, is plain text.
pub(crate) fn expand_braces(word: &Word, limit: usize) -> Option<Vec<Word>> {
    let has_brace = word
        .pieces
        .iter()
        .any(|piece| matches!(piece, Piece::Bare(text) if text.contains('{')));
    if !has_brace {
        return (limit > 0).then(|| vec![word.clone()]);
    }
    let mut units = Vec::new();
    for piece in &word.pieces {
        match piece {
            Piece::Quoted(text) if !text.is_empty() => {
                units.extend(text.chars().map(|c| Unit::Char(c, true)));
            }
            Piece::Bare(text) => units.extend(text.chars().map(|c| Unit::Char(c, false))),
            // An empty quote too: it ends the name before it (`$A{'',b}c`).
            value => units.push(Unit::Value(value.clone())),
        }
    }
    let mut done = Vec::new();
    // Last in, first out: the alternatives come out in the shell's order.
    let mut waiting = vec![units];
    // A range can have a single value (`{1..1}`), so the steps have a limit
    // of their own.
    let mut steps = 0;
    let mut size = 0;
    while let Some(units) = waiting.pop() {
        let Some(group) = first_group(&units) else {
            done.push(word_from(units));
            continue;
        };
        steps += 1;
        let alternatives = group.alternatives(&units, limit)?;
        if steps > limit * 2 || done.len() + waiting.len() + alternatives.len() > limit {
            return None;
        }
        for middle in alternatives.into_iter().rev() {
            let mut next = units[..group.start].to_vec();
            next.extend(middle);
            next.extend_from_slice(&units[group.end + 1..]);
            size += next.len();
            if size > UNIT_LIMIT {
                return None;
            }
            waiting.push(next);
        }
    }
    Some(done)
}

fn word_from(units: Vec<Unit>) -> Word {
    let mut word = Word::default();
    for unit in units {
        match unit {
            Unit::Char(c, quoted) => word.push_char(c, quoted),
            Unit::Value(piece) => word.pieces.push(piece),
        }
    }
    word
}

/// A `{…}` that expands. The fields are positions in the word.
struct Group {
    start: usize,
    end: usize,
    commas: Vec<usize>,
}

/// The leftmost brace pair that expands.
fn first_group(units: &[Unit]) -> Option<Group> {
    let mut open: Vec<Group> = Vec::new();
    let mut first: Option<Group> = None;
    for (at, unit) in units.iter().enumerate() {
        match unit {
            Unit::Char('{', false) => open.push(Group {
                start: at,
                end: at,
                commas: Vec::new(),
            }),
            Unit::Char(',', false) => {
                if let Some(group) = open.last_mut() {
                    group.commas.push(at);
                }
            }
            Unit::Char('}', false) => {
                let Some(mut group) = open.pop() else {
                    continue;
                };
                group.end = at;
                let expands = !group.commas.is_empty()
                    || Range::parse(&units[group.start + 1..group.end]).is_some();
                if expands && first.as_ref().is_none_or(|f| group.start < f.start) {
                    first = Some(group);
                }
            }
            _ => {}
        }
    }
    first
}

impl Group {
    /// What the group stands for, `None` past `limit`.
    fn alternatives(&self, units: &[Unit], limit: usize) -> Option<Vec<Vec<Unit>>> {
        if self.commas.is_empty() {
            return Range::parse(&units[self.start + 1..self.end])?.values(limit);
        }
        if self.commas.len() >= limit {
            return None;
        }
        let mut out = Vec::with_capacity(self.commas.len() + 1);
        let mut from = self.start + 1;
        for &to in self.commas.iter().chain(std::iter::once(&self.end)) {
            out.push(units[from..to].to_vec());
            from = to + 1;
        }
        Some(out)
    }
}

/// `1..9`, `01..10..2`, `a..z`.
struct Range {
    from: i64,
    to: i64,
    step: i64,
    letters: bool,
    /// Width numbers are filled to with zeros.
    width: usize,
}

impl Range {
    fn parse(units: &[Unit]) -> Option<Self> {
        // Longer than any three numbers: no range.
        if units.len() > 64 {
            return None;
        }
        let text: String = units
            .iter()
            .map(|unit| match unit {
                Unit::Char(c, false) => Some(*c),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let mut parts = text.split("..");
        let (from, to) = (parts.next()?, parts.next()?);
        let step: i64 = match parts.next() {
            Some(step) => step.parse().ok()?,
            None => 1,
        };
        if parts.next().is_some() {
            return None;
        }
        let letter = |part: &str| {
            let mut chars = part.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii_alphabetic() => Some(i64::from(u32::from(c))),
                _ => None,
            }
        };
        let step = step.checked_abs()?.max(1);
        if let (Some(from), Some(to)) = (letter(from), letter(to)) {
            return Some(Self {
                from,
                to,
                step,
                letters: true,
                width: 0,
            });
        }
        let zeros = |part: &str| {
            let digits = part.trim_start_matches(['-', '+']);
            digits.len() > 1 && digits.starts_with('0')
        };
        let width = if zeros(from) || zeros(to) {
            from.len().max(to.len())
        } else {
            0
        };
        Some(Self {
            from: from.parse().ok()?,
            to: to.parse().ok()?,
            step,
            letters: false,
            width,
        })
    }

    fn values(&self, limit: usize) -> Option<Vec<Vec<Unit>>> {
        let steps = self.from.abs_diff(self.to) / self.step.unsigned_abs();
        if steps >= limit as u64 {
            return None;
        }
        let mut out = Vec::new();
        for n in 0..=steps as i64 {
            let offset = n.checked_mul(self.step)?;
            let value = if self.from <= self.to {
                self.from.checked_add(offset)?
            } else {
                self.from.checked_sub(offset)?
            };
            let text = if self.letters {
                char::from(u8::try_from(value).ok()?).to_string()
            } else {
                format!("{value:0width$}", width = self.width)
            };
            out.push(text.chars().map(|c| Unit::Char(c, false)).collect());
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(text: &str) -> Piece {
        Piece::Quoted(text.to_string())
    }

    fn b(text: &str) -> Piece {
        Piece::Bare(text.to_string())
    }

    /// `$name`
    fn v(name: &str) -> Piece {
        Piece::Var {
            name: name.to_string(),
            open: true,
        }
    }

    /// `${name}`, or any in double quotes
    fn vb(name: &str) -> Piece {
        Piece::Var {
            name: name.to_string(),
            open: false,
        }
    }

    use Piece::Unknown as U;

    /// The second word of `cat <text>`, which must be all there is.
    fn one_word(text: &str) -> (Vec<Piece>, Option<&'static str>) {
        let scan = scan(&format!("cat {text}"));
        assert_eq!(scan.segments.len(), 1, "{text}: {scan:?}");
        let segment = &scan.segments[0];
        assert_eq!(segment.words.len(), 2, "{text}: {scan:?}");
        assert!(segment.redirects.is_empty(), "{text}: {scan:?}");
        (segment.words[1].pieces.clone(), scan.unclear)
    }

    fn clear_word(text: &str, pieces: &[Piece]) {
        assert_eq!(one_word(text), (pieces.to_vec(), None), "{text}");
    }

    /// Words as text (`?` for a value), redirects as `op target`, and the end.
    fn shape(command: &str) -> Vec<(Vec<String>, Vec<String>, &'static str)> {
        let text = |word: &Word| {
            word.pieces
                .iter()
                .map(|piece| match piece {
                    Piece::Quoted(text) | Piece::Bare(text) => text.clone(),
                    Piece::Var { name, .. } => format!("${name}"),
                    Piece::Unknown => "?".to_string(),
                })
                .collect::<String>()
        };
        scan(command)
            .segments
            .iter()
            .map(|segment| {
                let redirects = segment
                    .redirects
                    .iter()
                    .map(|r| match &r.target {
                        Some(target) => format!("{} {}", r.op, text(target)),
                        None => format!("{} -none-", r.op),
                    })
                    .collect();
                (
                    segment.words.iter().map(text).collect(),
                    redirects,
                    segment.end,
                )
            })
            .collect()
    }

    fn row(
        words: &[&str],
        redirects: &[&str],
        end: &'static str,
    ) -> (Vec<String>, Vec<String>, &'static str) {
        let owned = |list: &[&str]| list.iter().map(|s| s.to_string()).collect();
        (owned(words), owned(redirects), end)
    }

    #[test]
    fn quotes_and_escapes() {
        clear_word("'a b'", &[q("a b")]);
        clear_word(r"'a\n$X'", &[q(r"a\n$X")]);
        clear_word("''", &[q("")]);
        clear_word(r#""a b""#, &[q("a b")]);
        clear_word(r#""it's""#, &[q("it's")]);
        clear_word(r#""my dir/.env""#, &[q("my dir/.env")]);
        // In double quotes a backslash escapes only these.
        clear_word(r#""\$X \` \" \\""#, &[q(r#"$X ` " \"#)]);
        clear_word(r#""a\nb\.c""#, &[q(r"a\nb\.c")]);
        clear_word("\"a\\\nb\"", &[q("ab")]);
        // Outside quotes it escapes everything.
        clear_word(r".e\nv", &[b(".e"), q("n"), b("v")]);
        clear_word(r"a\ b", &[b("a"), q(" "), b("b")]);
        clear_word(r"\*", &[q("*")]);
        clear_word("a\\\nb", &[b("ab")]);
        clear_word("a\\", &[b("a"), q("\\")]);
        clear_word(".e''nv", &[b(".e"), q(""), b("nv")]);
        clear_word(r#"-del""ete"#, &[b("-del"), q(""), b("ete")]);
        clear_word(r#"'a'"b"c"#, &[q("ab"), b("c")]);
    }

    #[test]
    fn variables() {
        clear_word("$HOME/.x", &[v("HOME"), b("/.x")]);
        clear_word("${HOME}x", &[vb("HOME"), b("x")]);
        clear_word(r#""$A b""#, &[q(""), vb("A"), q(" b")]);
        clear_word(r#""${A}b""#, &[q(""), vb("A"), q("b")]);
        clear_word("a$B_1-c", &[b("a"), v("B_1"), b("-c")]);
        for unknown in [
            "${X:-.env}",
            "${X%.txt}",
            "${#X}",
            "${X[0]}",
            "${X:-${Y}}",
            "${X:-'}'}",
            r"${X:-\}}",
            "$1",
            "$9",
            "$0",
            "$@",
            "$*",
            "$!",
            "$_",
            "${_}",
        ] {
            clear_word(unknown, &[U]);
        }
        clear_word("${X:-a}.b", &[U, b(".b")]);
        clear_word(r#""${X:-"a}"}b""#, &[q(""), U, q("b")]);
        for number in ["$?", "$$", "$#"] {
            clear_word(number, &[q("0")]);
        }
        // No variable: a plain dollar sign.
        clear_word("$", &[b("$")]);
        clear_word("a$/b", &[b("a$/b")]);
        clear_word("$é", &[b("$é")]);
        clear_word(r#""5$""#, &[q("5$")]);
        clear_word("'foo$'", &[q("foo$")]);
    }

    #[test]
    fn substitutions_are_unclear_and_their_inside_is_read() {
        let unclear = Some("command substitution");
        for (command, rows) in [
            (
                "echo $(cat .env) b",
                vec![
                    row(&["echo", "?"], &[], "("),
                    row(&["cat", ".env"], &[], ")"),
                    row(&["b"], &[], ""),
                ],
            ),
            (
                "echo `cat .env` b",
                vec![
                    row(&["echo", "?"], &[], "("),
                    row(&["cat", ".env"], &[], ")"),
                    row(&["b"], &[], ""),
                ],
            ),
            (
                r#"echo "a $(cat ".e nv") b" c"#,
                vec![
                    row(&["echo", "a ?"], &[], "("),
                    row(&["cat", ".e nv"], &[], ")"),
                    row(&[" b", "c"], &[], ""),
                ],
            ),
            (
                r#"echo "a `cat b` c""#,
                vec![
                    row(&["echo", "a ?"], &[], "("),
                    row(&["cat", "b"], &[], ")"),
                    row(&[" c"], &[], ""),
                ],
            ),
            (
                "diff <(cat a) >(cat b)",
                vec![
                    row(&["diff", "?"], &[], "("),
                    row(&["cat", "a"], &[], ")"),
                    row(&["?"], &[], "("),
                    row(&["cat", "b"], &[], ")"),
                ],
            ),
            (
                "a $(b $(c d) e) f",
                vec![
                    row(&["a", "?"], &[], "("),
                    row(&["b", "?"], &[], "("),
                    row(&["c", "d"], &[], ")"),
                    row(&["e"], &[], ")"),
                    row(&["f"], &[], ""),
                ],
            ),
            (
                "cat < $(a)",
                vec![row(&["cat"], &["< ?"], "("), row(&["a"], &[], ")")],
            ),
        ] {
            assert_eq!(shape(command), rows, "{command}");
            assert_eq!(scan(command).unclear, unclear, "{command}");
        }
        // Inside `${…}` it is only noticed.
        assert_eq!(one_word("${X:-$(cat a)}"), (vec![U], unclear));
        assert_eq!(one_word("${X:-`cat a`}"), (vec![U], unclear));
    }

    #[test]
    fn what_cannot_be_read_is_unclear() {
        let dollar_quote = Some("a $'…' or $\"…\" string");
        assert_eq!(one_word("$'a b'"), (vec![q("a b")], dollar_quote));
        assert_eq!(one_word("$\"a b\""), (vec![q("a b")], dollar_quote));
        let quote = Some("an unterminated quote");
        assert_eq!(one_word("\"a b"), (vec![q("a b")], quote));
        assert_eq!(one_word("'a b"), (vec![q("a b")], quote));
        assert_eq!(
            one_word("${X:-a b"),
            (vec![U], Some("an unterminated ${…}"))
        );
        assert_eq!(scan("(ls").unclear, Some("an unclosed parenthesis"));
        assert_eq!(scan("ls a@(b|c)").unclear, Some("an extended pattern"));

        for op in ["<<", "<<-"] {
            let command = format!("cat {op}EOF\na b\nEOF");
            assert_eq!(scan(&command).unclear, Some("a here-document"));
            assert_eq!(
                shape(&command),
                [
                    row(&["cat"], &[&format!("{op} EOF")], "\n"),
                    row(&["a", "b"], &[], "\n"),
                    row(&["EOF"], &[], ""),
                ]
            );
        }

        assert_eq!(scan("ls # don't\ncat a").unclear, Some("a comment"));
        assert_eq!(
            shape("ls # don't\ncat a"),
            [row(&["ls"], &[], "\n"), row(&["cat", "a"], &[], "")]
        );
        // No comment in the middle of a word.
        clear_word("a#b", &[b("a#b")]);
        clear_word("''#b", &[q(""), b("#b")]);
        assert_eq!(
            shape("echo $(a)#b; cat c"),
            [
                row(&["echo", "?"], &[], "("),
                row(&["a"], &[], ")"),
                row(&["#b"], &[], ";"),
                row(&["cat", "c"], &[], ""),
            ]
        );
    }

    #[test]
    fn segments_end_at_every_operator() {
        for (command, end) in [
            ("a x&&b", "&&"),
            ("a x||b", "||"),
            ("a x;b", ";"),
            ("a x|b", "|"),
            ("a x|&b", "|&"),
            ("a x&b", "&"),
            ("a x\nb", "\n"),
        ] {
            let rows = [row(&["a", "x"], &[], end), row(&["b"], &[], "")];
            assert_eq!(shape(command), rows, "{command:?}");
            assert_eq!(scan(command).unclear, None, "{command:?}");
        }
        assert_eq!(shape("a &"), [row(&["a"], &[], "&")]);
        // The `&` of a subshell is not lost with its empty segment.
        assert_eq!(
            shape("(a) & b"),
            [
                row(&["a"], &[], ")"),
                row(&[], &[], "&"),
                row(&["b"], &[], ""),
            ]
        );
        assert_eq!(shape(" ; ;"), []);
        assert_eq!(
            shape(r#"rg "a && b" 'c > d'"#),
            [row(&["rg", "a && b", "c > d"], &[], "")]
        );
    }

    /// Per segment of [`scan_whole`]: how many words, its first word, how
    /// deep it stands, the files it is redirected to, its here-documents.
    fn whole(command: &str) -> Vec<(usize, String, usize, usize, Vec<String>)> {
        scan_whole(command)
            .segments
            .into_iter()
            .map(|segment| {
                let first = match segment.words.first().map(|word| word.pieces.as_slice()) {
                    Some([Piece::Bare(text) | Piece::Quoted(text)]) => text.clone(),
                    _ => String::new(),
                };
                let redirects = segment.redirects.len();
                (segment.words.len(), first, segment.depth, redirects, segment.here)
            })
            .collect()
    }

    #[test]
    fn a_whole_scan_keeps_each_command_in_one_piece() {
        let none = Vec::<String>::new;
        // The inner command first, then all four words of the outer one.
        assert_eq!(
            whole("cp \"$(ls a)/b\" c d > e; f"),
            [
                (2, "ls".to_string(), 1, 0, none()),
                (4, "cp".to_string(), 0, 1, none()),
                (1, "f".to_string(), 0, 0, none()),
            ]
        );
        // A here-document belongs to its command and is no command itself.
        assert_eq!(
            whole("cat > a <<'E' && b\ntouch c\nE\nd"),
            [
                (1, "cat".to_string(), 0, 2, vec!["touch c\n".to_string()]),
                (1, "b".to_string(), 0, 0, none()),
                (1, "d".to_string(), 0, 0, none()),
            ]
        );
        assert_eq!(whole("(cd a; b)")[1], (1, "b".to_string(), 1, 0, none()));
    }

    #[test]
    fn redirects() {
        for op in [
            ">", ">>", ">|", "<", "<>", "<<<", ">&", "<&", "&>", "&>>",
        ] {
            let target = format!("{op} f");
            for command in [format!("a x{op}f y"), format!("a x {op} f y")] {
                let rows = [row(&["a", "x", "y"], &[&target], "")];
                assert_eq!(shape(&command), rows, "{command}");
                assert_eq!(scan(&command).unclear, None, "{command}");
            }
            let nothing = format!("{op} -none-");
            assert_eq!(shape(&format!("a {op}")), [row(&["a"], &[&nothing], "")]);
        }
        // A number right before it names a stream; after a space, or before
        // `&>`, it is an argument.
        assert_eq!(shape("a 2>f"), [row(&["a"], &["> f"], "")]);
        assert_eq!(shape("a 2 >f"), [row(&["a", "2"], &["> f"], "")]);
        assert_eq!(shape("a 2&>f"), [row(&["a", "2"], &["&> f"], "")]);
        assert_eq!(shape("a x2>f"), [row(&["a", "x2"], &["> f"], "")]);
        assert_eq!(shape("a >f>g"), [row(&["a"], &["> f", "> g"], "")]);
        assert_eq!(
            shape("cargo test 2>&1 | tail -n 20"),
            [
                row(&["cargo", "test"], &[">& 1"], "|"),
                row(&["tail", "-n", "20"], &[], ""),
            ]
        );
        assert_eq!(
            shape("a &>/dev/null"),
            [row(&["a"], &["&> /dev/null"], "")]
        );
    }

    #[test]
    fn letters_of_several_bytes_are_safe_next_to_everything() {
        for op in [
            "&&", "||", ";", "|", "|&", "&", "\n", ">", ">>", ">|", "<", "<>", "<<", "<<-", "<<<",
            ">&", "<&", "&>", "&>>", "$(", ")", "(", "`", "<(", ">(", "'", "\"", "$'", "$\"", "\\",
            "$", "${", "}", "#", "{", ",", "..", " ", "\t",
        ] {
            for command in [
                format!("é{op}é"),
                format!("é {op} é"),
                format!("{op}é"),
                format!("é{op}"),
                op.to_string(),
            ] {
                let scan = scan(&command);
                let count = scan
                    .segments
                    .iter()
                    .flat_map(|s| s.words.iter().chain(s.redirects.iter().flat_map(|r| &r.target)))
                    .flat_map(|word| expand_braces(word, 8).unwrap())
                    .flat_map(|word| word.pieces)
                    .map(|piece| match piece {
                        Piece::Quoted(text) | Piece::Bare(text) => text.matches('é').count(),
                        _ => 0,
                    })
                    .sum::<usize>();
                // Lost only behind a comment or inside an open `${`.
                let lost = scan.unclear == Some("a comment") || op == "${";
                assert!(
                    count == command.matches('é').count() || lost,
                    "{command:?}: {scan:?}"
                );
            }
        }
    }

    fn expanded(text: &str) -> Vec<String> {
        let scan = scan(text);
        assert_eq!(scan.segments[0].words.len(), 1, "{text}: {scan:?}");
        expand_braces(&scan.segments[0].words[0], 256)
            .unwrap()
            .iter()
            .map(|word| word.text().unwrap())
            .collect()
    }

    #[test]
    fn braces_expand_as_in_bash() {
        // The right side is what bash prints.
        for (text, words) in [
            (".env{,.local}", ".env .env.local"),
            (".e{n,x}v", ".env .exv"),
            ("{x,y}{1,2}", "x1 x2 y1 y2"),
            ("a{,{b,c}d}", "a abd acd"),
            ("{a,{b,c}", "{a,b {a,c"),
            ("{a,b}}", "a} b}"),
            ("{a}", "{a}"),
            ("{}", "{}"),
            ("a,b", "a,b"),
            ("{1..3}", "1 2 3"),
            ("{3..1}", "3 2 1"),
            ("{01..03}", "01 02 03"),
            ("{-01..1}", "-01 000 001"),
            ("{1..7..3}", "1 4 7"),
            ("{1..2..0}", "1 2"),
            ("{a..c}", "a b c"),
            ("{c..a}", "c b a"),
            ("{1..a}", "{1..a}"),
            (r#"{a,"b,c"}"#, "a b,c"),
            ("{a,'}'}", "a }"),
            (r"\{a,b}", "{a,b}"),
            ("'{a,b}'", "{a,b}"),
            (r#"{a","b}"#, "{a,b}"),
        ] {
            let words: Vec<&str> = words.split(' ').collect();
            assert_eq!(expanded(text), words, "{text}");
        }
    }

    #[test]
    fn braces_keep_values_and_quoting() {
        for (text, alternatives) in [
            (r#"{"$A","*"}x"#, [vec![q(""), vb("A"), b("x")], vec![q("*"), b("x")]]),
            ("${A}{b,c}", [vec![vb("A"), b("b")], vec![vb("A"), b("c")]]),
            // Braces come first, so the name of a variable can grow.
            ("$A{b,-c}", [vec![v("Ab")], vec![v("A"), b("-c")]]),
            ("{$A,b}x", [vec![v("Ax")], vec![b("bx")]]),
            ("$A{'b',1}c", [vec![v("A"), q("b"), b("c")], vec![v("A1c")]]),
            ("$A{'',1}c", [vec![v("A"), q(""), b("c")], vec![v("A1c")]]),
        ] {
            let scan = scan(text);
            let expanded = expand_braces(&scan.segments[0].words[0], 8).unwrap();
            let pieces: Vec<Vec<Piece>> = expanded.into_iter().map(|w| w.pieces).collect();
            assert_eq!(pieces, alternatives, "{text}");
        }
        assert!(scan("echo {$,a}HOME").unclear.is_some());
        assert!(scan("echo {a,$}HOME").unclear.is_some());
    }

    #[test]
    fn brace_expansion_has_a_limit() {
        let word = |text: &str| scan(text).segments.remove(0).words.remove(0);
        assert_eq!(expand_braces(&word("{1..256}"), 256).unwrap().len(), 256);
        assert!(expand_braces(&word("{1..257}"), 256).is_none());
        assert!(expand_braces(&word("{1..9999}"), 256).is_none());
        assert!(expand_braces(&word(&"{a,b}".repeat(8)), 256).is_some());
        assert!(expand_braces(&word(&"{a,b}".repeat(9)), 256).is_none());
        assert!(expand_braces(&word(&"{1..1}".repeat(600)), 256).is_none());
        let long = "a".repeat(50_000);
        assert!(expand_braces(&word(&format!("{long}{{a,b,c}}")), 256).is_none());
        // Numbers at the edge of what fits.
        let max = i64::MAX;
        for text in [
            format!("{{1..{max}}}"),
            format!("{{-{max}..{max}}}"),
            format!("{{-{max}..{max}..{max}}}"),
        ] {
            assert!(expand_braces(&word(&text), 256).is_none(), "{text}");
        }
        // Deep nesting is plain text here, and no stack is used for it.
        let deep = "{".repeat(50_000) + &"}".repeat(50_000);
        assert_eq!(expand_braces(&word(&deep), 256).unwrap().len(), 1);
    }
}
