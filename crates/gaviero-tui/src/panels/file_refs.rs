//! File references in agent prose: `src/app.rs:42`, `` `Cargo.toml` ``,
//! `/abs/path/x.md#L3-L9`.
//!
//! Pure text matching, run while the chat lays out a reply, so it never
//! touches the filesystem — whether the file exists is checked when the link
//! is clicked. The rules lean towards missing a reference rather than
//! underlining prose: a match needs a file extension, and a name without a
//! `/` also needs an extension from [`BARE_EXTENSIONS`] (so `app.status`,
//! `e.g.` and `Node.js` stay text).

/// A file reference found in a piece of text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileRef {
    /// Byte range of the reference in the searched text (line suffix
    /// included, trailing punctuation and a leading `@` left out).
    pub start: usize,
    pub end: usize,
    /// Markdown link destination: `path`, or `path#L<line>` (1-based) when
    /// the reference names a line.
    pub href: String,
}

/// Extensions that make a lone `name.ext` (no `/`) a file reference. `js` is
/// left out on purpose: prose names libraries `Node.js`, `Three.js`.
const BARE_EXTENSIONS: &[&str] = &[
    "bash", "bib", "c", "cc", "cfg", "cjs", "cls", "conf", "cpp", "cs", "css", "csv", "dart",
    "fish", "gaviero", "go", "h", "hpp", "htm", "html", "ini", "ipynb", "java", "json", "jsonc",
    "jsx", "kt", "kts", "lock", "log", "lua", "md", "mjs", "nix", "pdf", "php", "png", "proto",
    "ps1", "py", "rb", "rs", "scss", "sh", "sql", "sty", "svelte", "swift", "tex", "toml", "ts",
    "tsx", "txt", "vue", "xml", "yaml", "yml", "zig", "zsh",
];

/// File names without an extension that still count as files.
const BARE_NAMES: &[&str] = &["Dockerfile", "Justfile", "Makefile", "LICENSE"];

/// Every file reference in `text`, in order.
pub(crate) fn find_file_refs(text: &str) -> Vec<FileRef> {
    let mut refs = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some(&(start, c)) = chars.peek() {
        if !is_token_char(c) {
            chars.next();
            continue;
        }
        let mut end = start;
        while let Some(&(i, c)) = chars.peek() {
            if !is_token_char(c) {
                break;
            }
            end = i + c.len_utf8();
            chars.next();
        }
        if let Some(found) = parse_token(text, start, end) {
            refs.push(found);
        }
    }
    refs
}

fn is_token_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '~' | '+' | '@' | ':' | '#')
}

/// `text[start..end]` as a file reference, if it is one.
fn parse_token(text: &str, mut start: usize, mut end: usize) -> Option<FileRef> {
    // Sentence punctuation after a reference is not part of it.
    while end > start && matches!(text.as_bytes()[end - 1], b'.' | b',' | b':' | b';') {
        end -= 1;
    }
    // `@path` is how prompts attach files.
    if text[start..end].starts_with('@') {
        start += 1;
    }
    let token = &text[start..end];
    let (path, line) = split_line_suffix(token)?;
    if !is_file_path(path, line.is_some()) {
        return None;
    }
    let href = match line {
        Some(line) => format!("{path}#L{line}"),
        None => path.to_string(),
    };
    Some(FileRef { start, end, href })
}

/// Split `path:12`, `path:12:5`, `path:12-20`, `path#L12`, `path#L12-L20`
/// into the path and its 1-based line. `None` when a `:` or `#` is followed
/// by anything else (`std::fs`, `https://…`, a heading anchor).
pub(crate) fn split_line_suffix(token: &str) -> Option<(&str, Option<usize>)> {
    if let Some(hash) = token.find('#') {
        let fragment = token[hash + 1..].strip_prefix('L')?;
        let (first, rest) = match fragment.split_once('-') {
            Some((first, rest)) => (first, Some(rest)),
            None => (fragment, None),
        };
        let line = digits(first)?;
        if let Some(rest) = rest {
            digits(rest.strip_prefix('L').unwrap_or(rest))?;
        }
        return Some((&token[..hash], Some(line)));
    }
    let Some(colon) = token.find(':') else {
        return Some((token, None));
    };
    let mut parts = token[colon + 1..].split([':', '-']);
    let line = digits(parts.next()?)?;
    let mut extra = 0;
    for part in parts {
        digits(part)?;
        extra += 1;
    }
    if extra > 2 {
        return None;
    }
    Some((&token[..colon], Some(line)))
}

fn digits(s: &str) -> Option<usize> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Whether `path` reads as a file: its last component has an extension (or
/// is a dotfile / a known extensionless name), and a path without a `/`
/// needs an extension from [`BARE_EXTENSIONS`].
fn is_file_path(path: &str, has_line: bool) -> bool {
    if path.is_empty() || path.starts_with('~') || path.contains("//") || path.ends_with('/') {
        return false;
    }
    let has_slash = path.contains('/');
    let last = path.rsplit('/').next().unwrap_or(path);
    if BARE_NAMES.contains(&last) {
        return has_slash || has_line || last != "LICENSE";
    }
    if has_slash {
        // `docs.rs/ratatui/index.html` is a URL without its scheme: a
        // relative path whose first folder has a dot inside it.
        let first = path.split('/').next().unwrap_or("");
        if !path.starts_with('/') && !first.starts_with('.') && first.contains('.') {
            return false;
        }
        if is_dotfile(last) {
            return true;
        }
    }
    let Some(ext) = extension(last) else {
        return false;
    };
    has_slash || BARE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
}

/// The extension of `name` (`stem.ext`, stem not empty): an ASCII letter
/// then up to nine ASCII letters or digits.
fn extension(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || stem.ends_with('.') || ext.is_empty() || ext.len() > 10 {
        return None;
    }
    let mut bytes = ext.bytes();
    let first = bytes.next()?;
    (first.is_ascii_alphabetic() && bytes.all(|b| b.is_ascii_alphanumeric())).then_some(ext)
}

/// `.gitignore`, `.env.local`: a name starting with a dot, then a letter.
fn is_dotfile(name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|rest| rest.chars().next())
        .is_some_and(|c| c.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(matched text, href)` for every reference in `text`.
    fn found(text: &str) -> Vec<(&str, String)> {
        find_file_refs(text)
            .into_iter()
            .map(|r| (&text[r.start..r.end], r.href))
            .collect()
    }

    #[test]
    fn file_refs_path_with_line_becomes_a_line_link() {
        assert_eq!(
            found("see src/app.rs:42 for it"),
            vec![("src/app.rs:42", "src/app.rs#L42".to_string())]
        );
        assert_eq!(
            found("crates/x/y.rs:12:5"),
            vec![("crates/x/y.rs:12:5", "crates/x/y.rs#L12".to_string())]
        );
        assert_eq!(
            found("(a/b.rs:3-9)"),
            vec![("a/b.rs:3-9", "a/b.rs#L3".to_string())]
        );
        assert_eq!(
            found("crates/x/y.rs#L4-L9"),
            vec![("crates/x/y.rs#L4-L9", "crates/x/y.rs#L4".to_string())]
        );
    }

    #[test]
    fn file_refs_plain_paths_and_known_bare_names() {
        assert_eq!(
            found("/home/u/x.toml and Cargo.toml, README.md."),
            vec![
                ("/home/u/x.toml", "/home/u/x.toml".to_string()),
                ("Cargo.toml", "Cargo.toml".to_string()),
                ("README.md", "README.md".to_string()),
            ]
        );
        assert_eq!(
            found("edit .gaviero/settings.json and foo/.gitignore"),
            vec![
                (".gaviero/settings.json", ".gaviero/settings.json".to_string()),
                ("foo/.gitignore", "foo/.gitignore".to_string()),
            ]
        );
        assert_eq!(found("main.rs:7"), vec![("main.rs:7", "main.rs#L7".to_string())]);
        for name in ["paper.pdf", "plot.png", "run.ipynb"] {
            assert_eq!(found(name), vec![(name, name.to_string())]);
        }
        assert_eq!(
            found("@crates/a/b.rs"),
            vec![("crates/a/b.rs", "crates/a/b.rs".to_string())]
        );
        assert_eq!(
            found("crates/x/Makefile"),
            vec![("crates/x/Makefile", "crates/x/Makefile".to_string())]
        );
        assert_eq!(found("docs/Título.md"), vec![("docs/Título.md", "docs/Título.md".to_string())]);
    }

    #[test]
    fn file_refs_trailing_punctuation_is_not_part_of_the_reference() {
        assert_eq!(
            found("Fixed in src/a.rs: done; also src/b.rs."),
            vec![
                ("src/a.rs", "src/a.rs".to_string()),
                ("src/b.rs", "src/b.rs".to_string()),
            ]
        );
    }

    #[test]
    fn file_refs_prose_and_code_are_not_references() {
        for text in [
            "e.g. this, i.e. that",
            "std::fs::read_to_string",
            "app.status_message and self.foo.bar()",
            "Node.js and Three.js",
            "https://example.com/a/b.rs",
            "and/or, TCP/IP, I/O.",
            "ratatui 0.30 and 1/2.5",
            "src/app",
            "127.0.0.1:8080 and localhost.com:443",
            "docs.rs/ratatui/latest/index.html",
            "~/notes/todo.md",
            "a.rs:foo",
            "LICENSE",
            "x.rs#install",
        ] {
            assert_eq!(found(text), Vec::<(&str, String)>::new(), "{text:?}");
        }
    }
}
