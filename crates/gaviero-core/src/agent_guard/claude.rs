//! Claude Code: the read policy as a `--settings` layer.
//!
//! Passed at command-line precedence (above project/user files, below
//! managed settings), so `.gaviero/settings.json` decides without writing a
//! provider file. Verified live on Claude Code 2.1.306 (2026-10-31): `Read`
//! deny rules from `--settings` block the Read tool, Claude's Grep tool and
//! `cat`; `permissions.blockReadsOutsideWorkingDirectories` also covers Bash;
//! `grep -r` still leaks, which the `PostToolUse` Bash hook
//! (`gaviero-cli --hook claude:post-tool-use`) redacts.
//!
//! Rule anchors follow the Claude docs: unanchored `**/x` is relative to the
//! session cwd, `//c/…` is absolute (Windows paths normalize to `/c/…`),
//! `~/…` is the home directory. A `Read(!glob)` carve-out only reaches
//! unanchored rules from the same source, so `sensitivePaths.allow`
//! exemptions do not apply inside sibling roots.
//!
//! The outside-read block has a price: Claude cannot tell what a `for` loop,
//! `python3 -c`, `eval` or `cd X && a; b` reads, so it asks about those too,
//! with a safety check no allow rule can clear ([`PermissionReason::is_outside_read_check`]).
//! gaviero answers such a request itself when its own shell policy clears the
//! command and every path the command names lies in Claude's working
//! directories ([`answer_read_check`]); a read outside still reaches the user.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::acp::protocol::PermissionReason;
use crate::agent_session::tool_agent::policy::ToolPolicy;
use crate::scope_enforcer::{
    BLOCKED, ENV_TEMPLATE_SUFFIXES, GAVIERO_STATE_FLOOR, GAVIERO_STATE_FLOOR_PREFIXES,
    HOME_FLOOR, READ_ONLY_EXTRA_EXTENSIONS, READ_ONLY_EXTRA_NAMES, READ_ONLY_EXTRA_SUFFIX_PATHS,
    SensitivePolicy,
};

/// `C:\x\y` → `c/x/y`; `/home/x` → `home/x`. Prefix with `//` for an
/// absolute Claude rule.
pub fn claude_posix_root(root: &Path) -> String {
    let s = root.to_string_lossy().replace('\\', "/");
    let bytes = s.as_bytes();
    let s = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        format!("{}{}", s[..1].to_ascii_lowercase(), &s[2..])
    } else {
        s
    };
    s.trim_start_matches('/').trim_end_matches('/').to_string()
}

/// The `Read(...)` deny and carve-out rules for `workspace_root` plus its
/// sibling roots, compiled from [`SensitivePolicy::resolve`].
pub fn claude_read_rules(workspace_root: &Path, additional_roots: &[&Path]) -> Vec<String> {
    let policy = SensitivePolicy::resolve(workspace_root);
    let roots: Vec<String> = additional_roots
        .iter()
        .filter(|r| !r.as_os_str().is_empty() && **r != workspace_root)
        .map(|r| claude_posix_root(r))
        .collect();
    let mut rules: Vec<String> = Vec::new();
    let mut everywhere = |tail: &str| {
        rules.push(format!("Read(**/{tail})"));
        for root in &roots {
            rules.push(format!("Read(//{root}/**/{tail})"));
        }
    };
    for name in BLOCKED.iter().chain(READ_ONLY_EXTRA_NAMES.iter()) {
        everywhere(name);
        everywhere(&format!("{name}/**"));
    }
    for ext in READ_ONLY_EXTRA_EXTENSIONS {
        everywhere(&format!("*.{ext}"));
    }
    everywhere(".env.*");
    for seq in READ_ONLY_EXTRA_SUFFIX_PATHS {
        everywhere(&seq.join("/"));
    }
    for (seq, _) in HOME_FLOOR {
        let tail = seq.join("/");
        // `~/.gaviero/remote` is a directory.
        rules.push(format!("Read(~/{tail})"));
        rules.push(format!("Read(~/{tail}/**)"));
    }
    let primary = claude_posix_root(workspace_root);
    // The settings file's own `.gaviero` (beside the `*.gaviero-workspace`
    // file in workspace mode) is readable through `read_only_folders`; its
    // state floor is denied like every root's.
    let settings_root = policy
        .settings_dir()
        .and_then(Path::parent)
        .map(claude_posix_root);
    for root in std::iter::once(&primary)
        .chain(roots.iter())
        .chain(settings_root.iter())
    {
        for (entry, _) in GAVIERO_STATE_FLOOR {
            rules.push(format!("Read(//{root}/.gaviero/{entry})"));
            rules.push(format!("Read(//{root}/.gaviero/{entry}/**)"));
        }
        for (prefix, _) in GAVIERO_STATE_FLOOR_PREFIXES {
            rules.push(format!("Read(//{root}/.gaviero/{prefix}*)"));
        }
    }
    for glob in policy.read_deny() {
        rules.push(format!("Read({glob})"));
    }
    // Committed `.env` templates stay readable, as in the block-list.
    for suffix in ENV_TEMPLATE_SUFFIXES {
        rules.push(format!("Read(!**/.env{suffix})"));
    }
    for glob in policy.allow_globs() {
        rules.push(format!("Read(!{glob})"));
    }
    rules.sort();
    rules.dedup();
    rules
}

/// `Edit(...)` denies that keep each `agent.permissions.read.extraFolders`
/// entry read-only. Claude applies `Edit` rules to every built-in tool that
/// edits files (Edit, Write, MultiEdit, NotebookEdit); Bash is not covered.
pub fn claude_read_only_folder_rules(read_only: &[&Path]) -> Vec<String> {
    read_only
        .iter()
        .map(|folder| format!("Edit(//{}/**)", claude_posix_root(folder)))
        .collect()
}

/// The full `--settings` JSON for one Claude session. `read_only` is
/// [`super::read_only_folders`]: the caller also passes each one as
/// `--add-dir`, which lets reads through the outside-workspace block, while
/// these rules refuse edits there and keep the sensitive-file denies.
pub fn claude_session_settings(
    workspace_root: &Path,
    additional_roots: &[&Path],
    read_only: &[&Path],
    skip_native_instructions: bool,
    block_outside: bool,
    cli_binary: &str,
) -> Value {
    let anchored: Vec<&Path> = additional_roots
        .iter()
        .chain(read_only.iter())
        .copied()
        .collect();
    let mut deny = claude_read_rules(workspace_root, &anchored);
    deny.extend(claude_read_only_folder_rules(read_only));
    let mut root = json!({
        "permissions": {
            "deny": deny,
            "blockReadsOutsideWorkingDirectories": block_outside,
        },
        "hooks": {
            "PostToolUse": [{
                "matcher": "Bash",
                "hooks": [{
                    "type": "command",
                    "command": cli_binary,
                    "args": ["--hook", "claude:post-tool-use"],
                    "timeout": 30,
                    "onFailure": "block",
                }],
            }],
        },
    });
    if skip_native_instructions
        && let Ok(Value::Object(extra)) =
            serde_json::from_str::<Value>(&crate::instructions::claude_settings_arg())
        && let Some(obj) = root.as_object_mut()
    {
        for (k, v) in extra {
            obj.insert(k, v);
        }
    }
    root
}

/// Add the hook that checks where edits and shell commands write
/// ([`super::write_rail`]) to a [`claude_session_settings`] document. Claude
/// has no rule for this: `Edit(...)` rules cannot name "everywhere else", and
/// none of them covers Bash.
pub fn with_write_hook(mut settings: Value, cli_binary: &str) -> Value {
    settings["hooks"]["PreToolUse"] = json!([{
        "matcher": "Bash|Write|Edit|MultiEdit|NotebookEdit",
        "hooks": [{
            "type": "command",
            "command": cli_binary,
            "args": ["--hook", "claude:pre-tool-use"],
            "timeout": 30,
            "onFailure": "block",
        }],
    }]);
    settings
}

/// `agent.permissions.read.blockOutsideWorkspace` from the settings
/// governing `root` ([`crate::workspace::LayeredSettings`]), like
/// [`SensitivePolicy::resolve`]. Default `true`, and `true` whenever a
/// settings layer does not parse.
pub fn read_block_outside(root: &Path) -> bool {
    let settings = crate::workspace::LayeredSettings::for_folder(root);
    if !settings.broken().is_empty() {
        return true;
    }
    settings
        .get(crate::workspace::settings::AGENT_PERMISSIONS_READ_BLOCK_OUTSIDE)
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// User-level `~/.claude/settings.json` allow rules that pre-approve file or
/// shell access, bypassing gaviero's permission prompts. (Deny rules from
/// `.gaviero/settings.json` still apply; Claude evaluates deny first.)
pub fn user_allow_overlaps(home: &Path) -> Vec<String> {
    let Some(doc) = std::fs::read_to_string(home.join(".claude").join("settings.json"))
        .ok()
        .and_then(|body| serde_json::from_str::<Value>(&body).ok())
    else {
        return Vec::new();
    };
    doc.pointer("/permissions/allow")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .filter(|rule| {
                    let tool = rule.split('(').next().unwrap_or(rule).trim();
                    matches!(tool, "Read" | "Grep" | "Glob" | "Bash")
                })
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

// ── Answering read checks inside the workspace ──────────────────────────────

/// What gaviero does with one Claude permission request ([`answer_read_check`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadCheckAnswer {
    /// Answer "allow" without asking: an outside-read check on a Bash
    /// command the shell policy clears, every path of which is inside.
    Allow,
    /// Ask the user: the command reads (or may read) outside the working
    /// directories. Carries the sentence the prompt adds ([`outside_note`]).
    Outside(String),
    /// Ask the user: not a request gaviero answers (the reason says why).
    Pass(String),
}

/// Decide whether gaviero answers a Claude `can_use_tool` request itself.
///
/// Only Bash outside-read checks qualify ([`PermissionReason::is_outside_read_check`]),
/// only when gaviero's shell policy would run the command unprompted (not
/// denylisted; `Bash` approved or the command allowlisted), and only when
/// [`bash_reads_stay_inside`] finds every path inside `working_dirs`
/// (the session's `--add-dir` set).
pub fn answer_read_check(
    tool_name: &str,
    reason: &PermissionReason,
    input: &Value,
    policy: &ToolPolicy,
    bash_approved: bool,
    working_dirs: &[PathBuf],
) -> ReadCheckAnswer {
    if tool_name != "Bash" {
        return ReadCheckAnswer::Pass(format!("{tool_name} is not Bash"));
    }
    if !reason.is_outside_read_check() {
        return ReadCheckAnswer::Pass("not an outside-read check".to_string());
    }
    let command = input.get("command").and_then(Value::as_str).unwrap_or("");
    if command.trim().is_empty() {
        return ReadCheckAnswer::Pass("no command".to_string());
    }
    if let Some(why) = policy.deny_reason(command) {
        return ReadCheckAnswer::Pass(why);
    }
    if !bash_approved && !policy.matches_allowlist(command) {
        return ReadCheckAnswer::Pass(
            "Bash is not approved and the command is not allowlisted".to_string(),
        );
    }
    let home = dirs::home_dir();
    match bash_reads_stay_inside(
        command,
        reason.blocked_path.as_deref(),
        working_dirs,
        home.as_deref(),
    ) {
        Ok(()) => ReadCheckAnswer::Allow,
        Err(subject) => {
            let home = home.map(|h| h.to_string_lossy().into_owned());
            ReadCheckAnswer::Outside(outside_note(command, &subject, home.as_deref()))
        }
    }
}

/// `Ok(())` when every path a Bash command names lies inside `working_dirs`;
/// otherwise `Err` with the first offending path or variable.
///
/// Lexical and conservative — anything it cannot place inside counts as
/// outside: `blocked_path` (when Claude named one); every absolute token,
/// `~` path and `$HOME` (quoted text included, so `python3 -c
/// "open('/etc/x')"` is seen, except the `/` of a quoted `]/[`:
/// [`blank_bracketed_slashes`]), `.` / `..` resolved; relative tokens that
/// climb above their start (`..`, `../x`); `cd` alone and `cd -`; and every
/// `$VAR` outside single quotes the command does not assign itself (`PWD`
/// excepted). `/dev/null` and the std streams are not reads. A program
/// that computes a path at run time (`python3 script.py`) is not seen —
/// the same residual Claude's own check has.
pub fn bash_reads_stay_inside(
    command: &str,
    blocked_path: Option<&str>,
    working_dirs: &[PathBuf],
    home: Option<&Path>,
) -> Result<(), String> {
    let windows = cfg!(windows);
    let roots: Vec<String> = working_dirs
        .iter()
        .filter_map(|d| shell_path_key(&d.to_string_lossy(), windows))
        .collect();
    let home = home.map(|h| h.to_string_lossy().into_owned());
    reads_stay_inside(command, blocked_path, &roots, home.as_deref(), windows)
}

/// `dirs` plus, where it differs, each one's canonical form (symlinks
/// resolved, Windows' `\\?\` prefix dropped), so a `blocked_path` Claude
/// reports resolved still matches. Order kept, duplicates removed.
pub fn with_canonical_forms(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::with_capacity(dirs.len() * 2);
    for dir in dirs {
        let canonical = std::fs::canonicalize(&dir).ok().map(strip_verbatim);
        for path in std::iter::once(dir).chain(canonical) {
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    if let Some(rest) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\"))
        && !rest.starts_with(r"UNC\")
    {
        return PathBuf::from(rest);
    }
    path
}

/// Paths a command may name without reading anyone's data.
const DEVICE_PATHS: &[&str] = &["/dev/null", "/dev/stdin", "/dev/stdout", "/dev/stderr", "/dev/tty"];

/// `${NAME}` (a bare name, no operator).
static BRACED_VAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").expect("valid regex"));
/// `$HOME`, not `$HOMEDIR`.
static HOME_VAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$HOME\b").expect("valid regex"));
/// `NAME=` / `export NAME=` / `(i=` at the start of a word.
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[\s;&|(])(?:(?:export|local|readonly|declare|typeset)\s+(?:-[A-Za-z]+\s+)*)?([A-Za-z_][A-Za-z0-9_]*)\+?=",
    )
    .expect("valid regex")
});
/// `for NAME in` / `select NAME in`.
static LOOP_VAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:for|select)\s+([A-Za-z_][A-Za-z0-9_]*)\s+in\b").expect("valid regex")
});
/// `read [-flags] NAME…`.
static READ_VARS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bread((?:\s+-[A-Za-z]+)*)((?:\s+[A-Za-z_][A-Za-z0-9_]*)+)").expect("valid regex")
});
/// `cd` with no argument (home) or `cd -` (the previous directory).
static CD_AWAY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[;&|(\n])\s*cd(?:\s+-)?\s*(?:$|[;&|)\n])").expect("valid regex")
});

fn reads_stay_inside(
    command: &str,
    blocked_path: Option<&str>,
    roots: &[String],
    home: Option<&str>,
    windows: bool,
) -> Result<(), String> {
    let inside = |key: &str| roots.iter().any(|root| super::within(key, root));
    if let Some(path) = blocked_path {
        match shell_path_key(path, windows) {
            Some(key) if inside(&key) => {}
            _ => return Err(path.to_string()),
        }
    }

    let command = normalize_vars(command, home);
    if let Some(found) = CD_AWAY.find(&command) {
        return Err(found.as_str().trim_matches(|c: char| !c.is_alphanumeric() && c != '-').to_string());
    }
    let assigned = assigned_names(&command);
    if let Some(name) = unquoted_var_refs(&command)
        .into_iter()
        .find(|name| *name != "PWD" && !assigned.contains(name))
    {
        return Err(format!("${name}"));
    }

    for token in blank_bracketed_slashes(&command).split(is_path_delimiter) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let candidate: Cow<str> = if token == "~" || token.starts_with("~/") {
            match home {
                Some(home) => Cow::Owned(format!("{home}{}", &token[1..])),
                None => return Err(token.to_string()),
            }
        } else if token.len() > 1
            && token.starts_with('~')
            && token[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        {
            // `~user/…`: another user's home.
            return Err(token.to_string());
        } else {
            Cow::Borrowed(token)
        };
        match shell_path_key(&candidate, windows) {
            Some(key) => {
                let device = DEVICE_PATHS.contains(&key.as_str()) || key.starts_with("/dev/fd/");
                if !device && !inside(&key) {
                    return Err(token.to_string());
                }
            }
            None => {
                if relative_climbs_out(&candidate, windows) {
                    return Err(token.to_string());
                }
            }
        }
    }
    Ok(())
}

/// Token boundaries for path scanning: shell words and operators, quotes,
/// brace / glob brackets, `,` and `=` (so `--out=/x`, `P=/x` and
/// `open('/x')` all yield `/x`). `:` is not one — `C:/x` stays whole.
fn is_path_delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            ';' | '&' | '|' | '<' | '>' | '(' | ')' | '{' | '}' | '[' | ']' | ',' | '=' | '\'' | '"' | '`'
        )
}

/// `command` with the lone `/` of a quoted `]/[` blanked: splitting at the
/// brackets would leave a `/` token, the root folder, out of text like
/// `'[..x]/[x..]'`. Even run by an inner shell, a `/` right after `]`
/// continues a relative glob (`[ab]/[cd]`). Not so after `)` and `}`: they
/// may close an expansion that is empty (`$(true)/[e]tc`), so those stay.
fn blank_bracketed_slashes(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let (mut single, mut double) = (false, false);
    let mut prev = '\0';
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if !single => {
                out.push(c);
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                    prev = escaped;
                }
                continue;
            }
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            _ => {}
        }
        let text = (single || double) && c == '/' && prev == ']' && chars.peek() == Some(&'[');
        out.push(if text { ' ' } else { c });
        prev = c;
    }
    out
}

/// What the permission prompt says about `subject`, the path or variable
/// [`bash_reads_stay_inside`] stopped at. A lone `/` is usually a slash in
/// quoted text, and naming it as a path reads like a request for the whole
/// drive, so it is shown with the text around it and what Allow covers.
fn outside_note(command: &str, subject: &str, home: Option<&str>) -> String {
    if shell_path_key(subject, cfg!(windows)).as_deref() != Some("") {
        return format!("outside the workspace: {subject}");
    }
    let allow = "Allow runs only this command and opens no folder.";
    let command = normalize_vars(command, home);
    // Same length as `command`, so offsets fit both.
    let scanned = blank_bracketed_slashes(&command);
    let found = scanned.match_indices(subject).map(|(at, _)| at).find(|&at| {
        scanned[..at].chars().next_back().is_none_or(is_path_delimiter)
            && scanned[at + subject.len()..].chars().next().is_none_or(is_path_delimiter)
    });
    match found {
        Some(at) => format!(
            "gaviero cannot tell if the \"{subject}\" in `{}` is the root folder or just text. {allow}",
            text_around(&command, at, at + subject.len())
        ),
        None => format!("it may read the root folder ({subject}). {allow}"),
    }
}

/// `text[start..end]` with up to 24 characters on each side, on one line;
/// `…` marks a cut. `start` and `end` are character boundaries.
fn text_around(text: &str, start: usize, end: usize) -> String {
    const SIDE: usize = 24;
    let from = text[..start].char_indices().rev().take(SIDE).last().map_or(start, |(i, _)| i);
    let to = text[end..].char_indices().nth(SIDE).map_or(text.len(), |(i, _)| end + i);
    let shown = text[from..to].replace(['\n', '\r', '\t'], " ");
    let (head, tail) = (
        if from > 0 { "…" } else { "" },
        if to < text.len() { "…" } else { "" },
    );
    format!("{head}{}{tail}", shown.trim())
}

/// `${NAME}` → `$NAME`, `$(pwd)` / `` `pwd` `` → `$PWD`, `$HOME` → `home`.
fn normalize_vars(command: &str, home: Option<&str>) -> String {
    let command = command.replace("$(pwd)", "$PWD").replace("`pwd`", "$PWD");
    let command = BRACED_VAR.replace_all(&command, "$$${1}").into_owned();
    match home {
        Some(home) => HOME_VAR
            .replace_all(&command, regex::NoExpand(home))
            .into_owned(),
        None => command,
    }
}

/// Variables the command assigns itself: `NAME=…`, `for NAME in`, `read NAME`.
fn assigned_names(command: &str) -> Vec<&str> {
    let mut names: Vec<&str> = ASSIGNMENT
        .captures_iter(command)
        .chain(LOOP_VAR.captures_iter(command))
        .filter_map(|caps| caps.get(1).map(|m| m.as_str()))
        .collect();
    for caps in READ_VARS.captures_iter(command) {
        if let Some(list) = caps.get(2) {
            names.extend(list.as_str().split_whitespace());
        }
    }
    names
}

/// `$NAME` / `${NAME…}` references the shell expands: outside single quotes,
/// not backslash-escaped. Special parameters (`$?`, `$1`, `$@`) are skipped.
fn unquoted_var_refs(command: &str) -> Vec<&str> {
    let bytes = command.as_bytes();
    let mut refs = Vec::new();
    let (mut single, mut double) = (false, false);
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if !single => {
                i += 2;
                continue;
            }
            b'\'' if !double => single = !single,
            b'"' if !single => double = !double,
            b'$' if !single => {
                let mut j = i + 1;
                if bytes.get(j) == Some(&b'{') {
                    j += 1;
                }
                let start = j;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if j > start && !bytes[start].is_ascii_digit() {
                    refs.push(&command[start..j]);
                }
                i = j.max(i + 1);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    refs
}

/// Comparison key of an absolute shell path (`/` separators, `.` and `..`
/// resolved, no trailing `/`); `None` when the token is not absolute. On
/// Windows `C:\x`, `C:/x` and Git Bash's `/c/x` all become `c:/x`, and the
/// key is case-folded — the same form roots get here.
fn shell_path_key(path: &str, windows: bool) -> Option<String> {
    let path: Cow<str> = if windows {
        Cow::Owned(path.replace('\\', "/"))
    } else {
        Cow::Borrowed(path)
    };
    let bytes = path.as_bytes();
    let drive_letter = |i: usize| bytes.get(i).filter(|b| b.is_ascii_alphabetic());
    let (prefix, rest): (String, &str) = if windows
        && let (Some(letter), Some(b':')) = (drive_letter(0), bytes.get(1))
    {
        let rest = &path[2..];
        if !rest.is_empty() && !rest.starts_with('/') {
            return None; // `C:foo` is drive-relative.
        }
        (format!("{}:", letter.to_ascii_lowercase() as char), rest)
    } else if windows
        && bytes.first() == Some(&b'/')
        && let Some(letter) = drive_letter(1)
        && matches!(bytes.get(2), None | Some(b'/'))
    {
        (format!("{}:", letter.to_ascii_lowercase() as char), &path[2..])
    } else if path.starts_with('/') {
        (String::new(), &path[..])
    } else {
        return None;
    };
    let mut parts: Vec<&str> = Vec::new();
    for component in rest.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let key = format!("{prefix}/{}", parts.join("/"));
    let key = key.trim_end_matches('/');
    Some(if windows {
        key.to_ascii_lowercase()
    } else {
        key.to_string()
    })
}

/// A relative token that leaves its starting directory: more `..` than
/// names before them, or any `..` after a `$VAR` (whose value is unknown).
fn relative_climbs_out(token: &str, windows: bool) -> bool {
    let token: Cow<str> = if windows {
        Cow::Owned(token.replace('\\', "/"))
    } else {
        Cow::Borrowed(token)
    };
    let var_rooted = token.starts_with('$');
    let mut depth: i32 = 0;
    for component in token.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if var_rooted || depth < 0 {
                    return true;
                }
            }
            _ => depth += 1,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deny(v: &Value) -> Vec<String> {
        v["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn claude_session_settings_denies_env_and_agent_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let v = claude_session_settings(dir.path(), &[], &[], false, true, "gaviero-cli");
        let rules = deny(&v);
        assert!(rules.contains(&"Read(**/.env)".to_string()));
        assert!(rules.contains(&"Read(~/.codex/auth.json)".to_string()));
        assert!(rules.contains(&"Read(**/*.pem)".to_string()));
        assert!(rules.contains(&"Read(!**/.env.example)".to_string()));
        assert_eq!(v["permissions"]["blockReadsOutsideWorkingDirectories"], true);
        assert!(v.get("claudeMdExcludes").is_none());
    }

    #[test]
    fn claude_session_settings_anchors_state_floor_at_each_root() {
        let dir = tempfile::tempdir().unwrap();
        let sibling = Path::new(r"C:\x\y");
        let v = claude_session_settings(dir.path(), &[sibling], &[], false, false, "gaviero-cli");
        let rules = deny(&v);
        assert!(rules.contains(&"Read(//c/x/y/.gaviero/history/**)".to_string()));
        assert!(rules.contains(&"Read(//c/x/y/**/.env)".to_string()));
        assert_eq!(v["permissions"]["blockReadsOutsideWorkingDirectories"], false);
    }

    #[test]
    fn claude_session_settings_keeps_read_only_folders_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let docs = Path::new(r"C:\ref\docs");
        let v = claude_session_settings(dir.path(), &[], &[docs], false, true, "x");
        let rules = deny(&v);
        assert!(rules.contains(&"Edit(//c/ref/docs/**)".to_string()));
        assert!(rules.contains(&"Read(//c/ref/docs/**/.env)".to_string()));
        assert!(!rules.iter().any(|r| r.starts_with("Read(//c/ref/docs/**)")));
    }

    #[test]
    fn claude_rules_follow_the_workspace_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        let (root, app, lib) = crate::agent_guard::tests::workspace_layout(dir.path());
        std::fs::write(
            root.join(".gaviero/settings.json"),
            r#"{"agent":{"permissions":{"read":{"deny":["root-only/**"],
                "blockOutsideWorkspace":false}}}}"#,
        )
        .unwrap();
        assert!(!read_block_outside(&app));
        // The repo layer overrides the workspace layer.
        std::fs::write(
            app.join(".gaviero/settings.json"),
            r#"{"agent":{"permissions":{"read":{"blockOutsideWorkspace":true}}}}"#,
        )
        .unwrap();
        assert!(read_block_outside(&app));

        let settings_dir = root.join(".gaviero");
        let v = claude_session_settings(&app, &[&lib], &[&settings_dir], false, true, "x");
        let rules = deny(&v);
        let posix = claude_posix_root(&root);
        assert!(rules.contains(&"Read(root-only/**)".to_string()));
        assert!(rules.contains(&format!("Edit(//{posix}/.gaviero/**)")));
        assert!(rules.contains(&format!("Read(//{posix}/.gaviero/history/**)")));
        assert!(rules.contains(&format!("Read(//{posix}/.gaviero/memory.db*)")));
        assert!(!rules.contains(&format!("Read(//{posix}/.gaviero/settings.json)")));
    }

    #[test]
    fn claude_session_settings_carries_exemptions_and_read_denies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        std::fs::write(
            dir.path().join(".gaviero/settings.json"),
            r#"{"agent":{"permissions":{
                "sensitivePaths":{"allow":["tests/fixtures/**"]},
                "read":{"deny":["private/**"]}}}}"#,
        )
        .unwrap();
        let rules = deny(&claude_session_settings(dir.path(), &[], &[], false, true, "x"));
        assert!(rules.contains(&"Read(!tests/fixtures/**)".to_string()));
        assert!(rules.contains(&"Read(private/**)".to_string()));
    }

    #[test]
    fn claude_session_settings_wires_the_bash_hook() {
        let dir = tempfile::tempdir().unwrap();
        let v = claude_session_settings(dir.path(), &[], &[], false, true, "C:/bin/gaviero-cli.exe");
        let hook = &v["hooks"]["PostToolUse"][0];
        assert_eq!(hook["matcher"], "Bash");
        assert_eq!(hook["hooks"][0]["command"], "C:/bin/gaviero-cli.exe");
        assert_eq!(
            hook["hooks"][0]["args"],
            json!(["--hook", "claude:post-tool-use"])
        );
        assert_eq!(hook["hooks"][0]["onFailure"], "block");
    }

    #[test]
    fn claude_session_settings_merges_native_instruction_excludes() {
        let dir = tempfile::tempdir().unwrap();
        let v = claude_session_settings(dir.path(), &[], &[], true, true, "x");
        assert!(v["claudeMdExcludes"].is_array());
        assert!(v["permissions"]["deny"].is_array());
    }

    #[test]
    fn claude_posix_root_normalizes_drive_and_unix_paths() {
        assert_eq!(claude_posix_root(Path::new(r"C:\Users\a")), "c/Users/a");
        assert_eq!(claude_posix_root(Path::new("/home/a/")), "home/a");
    }

    #[test]
    fn read_block_outside_defaults_true_and_reads_settings() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_block_outside(dir.path()));
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        std::fs::write(
            dir.path().join(".gaviero/settings.json"),
            r#"{"agent":{"permissions":{"read":{"blockOutsideWorkspace":false}}}}"#,
        )
        .unwrap();
        assert!(!read_block_outside(dir.path()));
    }

    #[test]
    fn user_allow_overlaps_lists_file_and_shell_rules() {
        let dir = tempfile::tempdir().unwrap();
        assert!(user_allow_overlaps(dir.path()).is_empty());
        std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
        std::fs::write(
            dir.path().join(".claude/settings.json"),
            r#"{"permissions":{"allow":["Bash(cat:*)","Read","WebFetch","mcp__x__y","Glob(**)"]}}"#,
        )
        .unwrap();
        assert_eq!(
            user_allow_overlaps(dir.path()),
            vec!["Bash(cat:*)", "Read", "Glob(**)"]
        );
    }

    // ── answering outside-read checks ──────────────────────────────────────

    fn unix_check(command: &str) -> Result<(), String> {
        let roots = vec!["/w/app".to_string(), "/w/lib".to_string(), "/scratch".to_string()];
        reads_stay_inside(command, None, &roots, Some("/home/u"), false)
    }

    #[test]
    fn commands_claude_cannot_resolve_pass_when_every_path_is_inside() {
        // The probe's prompts (Claude Code 2.1.332) and real-session shapes.
        for command in [
            "for f in src/*; do echo $f; done",
            "python3 -I -c \"print(1)\"",
            "cd /w/app/src && ls; ls",
            "cd /w/app && sed -n 1,2p src/a.txt | cut -c1-3",
            "echo $'\\x68\\x69'",
            "eval \"ls src\"",
            "bash -c \"ls src\"",
            "ls {src,.}",
            "X=src; ls $X",
            "cd /w/app/paper && python3 -I make.py; echo \"exit=$?\"; diff -r s0/G1 s1/G1 | grep '^[<>]' | head -40",
            "cd /w/app/paper && grep -n 'requires `@Valid`\\|drop it' PLAN.md; sed -n 1160,1172p PLAN.md",
            "cd /w/app/exp && tail -c 300 DEVIATIONS.md; echo; echo ---",
            "ls src 2>/dev/null; ls src &>/dev/null",
            "cat /w/lib/../app/x.txt",
            "while IFS= read -r line; do echo \"$line\"; done < src/a.txt",
            "ls $PWD/src && echo ${PWD} $(pwd)",
            "awk '{print $NF}' src/a.txt",
            "git log --oneline HEAD~3..HEAD",
            "cat /scratch/clone/README.md",
            "P=/w/app; RUN=$P/exp; ls $RUN/artifacts",
            "for ((i=0; i<3; i++)); do echo $i; done",
            "cd src && cat a/../b.txt",
        ] {
            assert_eq!(unix_check(command), Ok(()), "{command}");
        }
    }

    #[test]
    fn reads_outside_or_unresolved_are_left_to_the_user() {
        for (command, subject) in [
            ("ls /usr/share", "/usr/share"),
            ("cat /w/app/../../etc/passwd", "/w/app/../../etc/passwd"),
            ("ls /w/application", "/w/application"),
            ("ls ..", ".."),
            ("cat ../secret", "../secret"),
            ("ls ~", "~"),
            ("cat ~/.bashrc", "~/.bashrc"),
            ("ls $HOME/x", "/home/u/x"),
            ("ls ${HOME}", "/home/u"),
            ("cat ~root/x", "~root/x"),
            ("python3 -c \"open('/etc/hosts').read()\"", "/etc/hosts"),
            ("SG=/home/u/exam; for m in a b; do ls $SG/$m; done", "/home/u/exam"),
            ("ls $TMPDIR", "$TMPDIR"),
            ("echo \"$OTHER/x\"", "$OTHER"),
            ("cd; ls", "cd"),
            ("cd - && ls", "cd -"),
            ("ls $(pwd)/../x", "$PWD/../x"),
            ("ls /", "/"),
        ] {
            assert_eq!(unix_check(command), Err(subject.to_string()), "{command}");
        }
    }

    #[test]
    fn a_slash_between_square_brackets_in_quotes_is_text() {
        for command in [
            // The label that asked for `/` (2026-12-15).
            "cd /w/app && c(){ printf '%s ' \"$1\"; shift; rg -c \"$@\" src; }; c 'range slice [..x]/[x..]' -e 'x'",
            "echo \"[a]/[b]\"",
            "echo 'é [a]/[b]/[c]' src/a.txt",
        ] {
            assert_eq!(unix_check(command), Ok(()), "{command}");
        }
        for (command, subject) in [
            // A real root, quoted or not, also next to such a label.
            ("ls '/'", "/"),
            ("python3 -c \"import os; os.listdir('/')\"", "/"),
            ("bash -c \"ls /\"", "/"),
            ("echo '[a]/[b]'; ls /", "/"),
            ("echo '[a]/[b]' /etc/hosts", "/etc/hosts"),
            // `)` and `}` may close an expansion that is empty: `/[e]tc`.
            ("bash -c 'ls $(true)/[e]tc'", "/"),
            ("bash -c 'ls ${X:-}/[e]tc'", "/"),
            // Only the lone slash, and only in quotes.
            ("echo '[a]/etc[b]'", "/etc"),
            ("ls [a]/[b]", "/"),
            ("echo it\\'s [a]/[b]", "/"),
        ] {
            assert_eq!(unix_check(command), Err(subject.to_string()), "{command}");
        }
    }

    #[test]
    fn a_lone_slash_is_shown_in_its_text_not_as_the_whole_drive() {
        // The labels that asked for "outside the workspace: /" (2026-12-15).
        let command = "c(){ rg -c \"$@\" src; }; c 'slice [..x]/[x..]' -e x; \
                       c 'R4 send is_err / channels' -e 'mpsc'";
        assert_eq!(unix_check(command), Err("/".to_string()));
        let note = outside_note(command, "/", None);
        assert!(note.contains("send is_err / channels"), "{note}");
        assert!(note.contains("just text"), "{note}");
        assert!(note.contains("only this command"), "{note}");
        assert!(!note.contains("outside the workspace: /"), "{note}");

        // A really named root reads the same way: the user sees the command.
        assert!(outside_note("ls /", "/", None).contains("`ls /`"));
        // Cut at characters, on one line.
        let long = format!("echo '{}\n / {}'", "é".repeat(60), "ñ".repeat(60));
        let note = outside_note(&long, "/", None);
        assert!(note.contains("é  / ñ") && note.contains('…'), "{note}");
        // Claude named the root itself and the text does not show it.
        assert!(outside_note("python3 x.py", "/", None).contains("root folder"));
        // Any other path or variable is named as before.
        assert_eq!(
            outside_note("cat /etc/hosts", "/etc/hosts", None),
            "outside the workspace: /etc/hosts"
        );
        assert_eq!(outside_note("ls $X", "$X", None), "outside the workspace: $X");
    }

    #[test]
    fn blocked_path_decides_first() {
        let roots = vec!["/w/app".to_string()];
        assert_eq!(
            reads_stay_inside("ls x", Some("/usr/share"), &roots, None, false),
            Err("/usr/share".to_string())
        );
        // Reported inside (e.g. through a symlinked root): the command decides.
        assert_eq!(reads_stay_inside("ls x", Some("/w/app/x"), &roots, None, false), Ok(()));
        // No home known: `~` cannot be placed.
        assert_eq!(
            reads_stay_inside("ls ~/x", None, &roots, None, false),
            Err("~/x".to_string())
        );
    }

    #[test]
    fn windows_paths_compare_by_drive_and_case() {
        let roots: Vec<String> = [r"C:\Users\N\ws", r"D:\scratch"]
            .iter()
            .filter_map(|r| shell_path_key(r, true))
            .collect();
        assert_eq!(roots, vec!["c:/users/n/ws", "d:/scratch"]);
        let check = |c: &str| reads_stay_inside(c, None, &roots, Some(r"C:\Users\N"), true);
        assert_eq!(check("ls /c/Users/N/ws/src"), Ok(()));
        assert_eq!(check("cat C:/users/n/WS/a.txt"), Ok(()));
        assert_eq!(check(r"type C:\Users\N\ws\a.txt"), Ok(()));
        assert_eq!(check("ls /d/scratch/clone"), Ok(()));
        assert_eq!(check("ls /c/Windows"), Err("/c/Windows".to_string()));
        assert_eq!(check("ls D:/data"), Err("D:/data".to_string()));
        assert_eq!(check("cat ~/x"), Err("~/x".to_string()));
        assert_eq!(check("cat ..\\x"), Err("..\\x".to_string()));
    }

    fn read_check() -> PermissionReason {
        PermissionReason {
            kind: Some("safetyCheck".to_string()),
            suppress_always_allow: true,
            ..PermissionReason::default()
        }
    }

    fn bash(command: &str) -> Value {
        json!({ "command": command, "description": "probe" })
    }

    #[test]
    fn answer_read_check_allows_only_cleared_bash_inside() {
        let dirs = vec![PathBuf::from("/w/app")];
        let policy = ToolPolicy {
            denylist: vec!["git push --force".to_string()],
            ..ToolPolicy::default()
        };
        let answer = |tool: &str, reason: &PermissionReason, command: &str, approved: bool| {
            answer_read_check(tool, reason, &bash(command), &policy, approved, &dirs)
        };
        let loop_inside = "for f in /w/app/*; do echo $f; done";

        assert_eq!(answer("Bash", &read_check(), loop_inside, true), ReadCheckAnswer::Allow);
        assert_eq!(
            answer("Bash", &read_check(), "for f in /etc/*; do echo $f; done", true),
            ReadCheckAnswer::Outside("outside the workspace: /etc/*".to_string())
        );
        // Not approved: only an allowlisted command (default allowlist) qualifies.
        assert!(matches!(
            answer("Bash", &read_check(), loop_inside, false),
            ReadCheckAnswer::Pass(_)
        ));
        assert_eq!(
            answer("Bash", &read_check(), "ls /w/app | head -5", false),
            ReadCheckAnswer::Allow
        );
        // The shell denylist still wins.
        assert!(matches!(
            answer("Bash", &read_check(), "cd /w/app && git push --force; ls", true),
            ReadCheckAnswer::Pass(_)
        ));
        // Other tools and other checks are left alone.
        assert!(matches!(
            answer("Read", &read_check(), loop_inside, true),
            ReadCheckAnswer::Pass(_)
        ));
        let sensitive_write = PermissionReason {
            message: Some("… which is a sensitive file.".to_string()),
            blocked_path: Some("/w/app/.claude/x".to_string()),
            suppress_always_allow: false,
            ..read_check()
        };
        assert!(matches!(
            answer("Bash", &sensitive_write, "echo x > .claude/x", true),
            ReadCheckAnswer::Pass(_)
        ));
        assert!(matches!(
            answer("Bash", &PermissionReason::default(), "ls", true),
            ReadCheckAnswer::Pass(_)
        ));
    }

    #[test]
    fn with_canonical_forms_adds_resolved_roots_once() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let dirs = with_canonical_forms(vec![
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            missing.clone(),
        ]);
        let canonical = std::fs::canonicalize(dir.path()).map(strip_verbatim).unwrap();
        assert_eq!(dirs.iter().filter(|d| **d == dir.path()).count(), 1);
        assert!(dirs.contains(&canonical));
        assert!(dirs.contains(&missing));
    }
}
