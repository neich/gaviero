//! Which paths a shell command writes, as far as its text tells.
//!
//! Used by [`crate::agent_guard::write_rail`] to keep agents from writing
//! outside the workspace and the scratch folders. Like
//! [`super::shell_words`] it only looks at the text: nothing is run and the
//! disk is not read.
//!
//! The command is followed from front to back: `cd`, subshells and variables
//! the command sets count from where they stand. A path that depends on a
//! value gaviero cannot know (`$(…)`, an unset variable) is left out, so the
//! list holds no guesses.
//!
//! Not seen: what a program or script writes by itself (`python3 job.py`,
//! `make install` in the workspace, package caches).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::policy::{assigned_name, loop_values, program_name, writes_a_file};
use super::shell_words::{self, Piece, Segment, Word};
use crate::scope_enforcer::resolve_read_folder;

/// Words one word may stand for.
const WORD_LIMIT: usize = 64;
/// Words one command may hold after the shell's expansions.
const WORDS_LIMIT: usize = 4_096;
/// Simple commands one command text may hold.
const SEGMENT_LIMIT: usize = 4_096;
/// Levels of `bash -c '…'` in each other.
const NESTING_LIMIT: usize = 4;

/// Stands for a value that is not known.
const UNKNOWN: char = '\0';

/// Variables that tell a program where to put its files.
const FOLDER_VARIABLES: &[&str] = &[
    "CARGO_TARGET_DIR",
    "GOTMPDIR",
    "TEMP",
    "TMP",
    "TMPDIR",
];

/// Long options that name what a program writes, whatever the program.
const OUTPUT_OPTIONS: &[&str] = &[
    "--artifact-dir",
    "--build-dir",
    "--out",
    "--out-dir",
    "--outdir",
    "--outfile",
    "--output",
    "--output-dir",
    "--output-file",
    "--target-dir",
];

/// Programs whose `-o` names the file they write.
const O_WRITES: &[&str] = &[
    "c++", "cc", "clang", "clang++", "g++", "gcc", "go", "ld", "pandoc", "rustc", "sort", "strip",
    "zstd",
];

/// Shells that run their `-c` text here, on this machine.
const SHELLS: &[&str] = &["ash", "bash", "dash", "fish", "ksh", "mksh", "sh", "zsh"];

/// Programs that run their arguments somewhere else.
const ELSEWHERE: &[&str] = &["adb", "docker", "kubectl", "lxc", "mosh", "podman", "ssh"];

/// The absolute paths `command` writes when it runs in `cwd`.
pub(crate) fn command_writes(command: &str, cwd: &Path) -> Vec<PathBuf> {
    let home = dirs::home_dir();
    command_writes_with(
        command,
        cwd,
        &|name| std::env::var(name).ok(),
        home.as_deref(),
    )
}

/// [`command_writes`] with the environment and the home folder passed in.
fn command_writes_with(
    command: &str,
    cwd: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut follower = Follower {
        env,
        home,
        state: State {
            cwd: Some(cwd.to_path_buf()),
            before: Vec::new(),
            variables: BTreeMap::new(),
        },
        segments_left: SEGMENT_LIMIT,
        out: Vec::new(),
    };
    follower.run_text(command, 0);
    follower.out
}

/// What the shell knows at one point of the command.
#[derive(Clone)]
struct State {
    /// `None` after a `cd` to a place that is not known.
    cwd: Option<PathBuf>,
    /// Folders `popd` goes back to.
    before: Vec<Option<PathBuf>>,
    /// Values the command set. An empty list: set to something unknown.
    variables: BTreeMap<String, Vec<String>>,
}

struct Follower<'a> {
    env: &'a dyn Fn(&str) -> Option<String>,
    home: Option<&'a Path>,
    state: State,
    segments_left: usize,
    out: Vec<PathBuf>,
}

impl Follower<'_> {
    fn run_text(&mut self, text: &str, level: usize) {
        if level > NESTING_LIMIT {
            return;
        }
        // The state outside each open parenthesis.
        let mut outside: Vec<State> = Vec::new();
        for segment in shell_words::scan_whole(text).segments {
            let Some(left) = self.segments_left.checked_sub(1) else {
                return;
            };
            self.segments_left = left;
            while outside.len() < segment.depth {
                outside.push(self.state.clone());
            }
            while outside.len() > segment.depth
                && let Some(state) = outside.pop()
            {
                self.state = state;
            }
            self.run(&segment, level);
            if segment.end == ")"
                && let Some(state) = outside.pop()
            {
                self.state = state;
            }
        }
        if let Some(state) = outside.into_iter().next() {
            self.state = state;
        }
    }

    fn run(&mut self, segment: &Segment, level: usize) {
        for redirect in segment.redirects.iter().filter(|r| writes_a_file(r)) {
            if let Some(target) = &redirect.target {
                for text in self.texts(target) {
                    self.wrote(&text);
                }
            }
        }
        if let Some((name, values)) = loop_values(segment) {
            let values = values.iter().flat_map(|word| self.texts(word)).collect();
            self.set(&name, values);
            return;
        }
        let mut words = Vec::new();
        for word in &segment.words {
            words.extend(self.texts(word));
            if words.len() > WORDS_LIMIT {
                return;
            }
        }
        self.command(&words, &segment.here, level);
    }

    /// One command: its words after the shell's expansions, and the
    /// here-documents it reads.
    fn command(&mut self, words: &[String], here: &[String], level: usize) {
        let assignments = words
            .iter()
            .take_while(|word| assigned_name(word).is_some())
            .count();
        for word in &words[..assignments] {
            self.assignment(word, assignments == words.len());
        }
        let words = &words[assignments..];
        let Some(program) = words.first() else {
            return;
        };
        let args = &words[1..];
        let program = program_name(program);
        match program {
            // Words that stand before a command.
            "{" | "}" | "!" | "builtin" | "command" | "do" | "elif" | "else" | "exec" | "if"
            | "nohup" | "setsid" | "then" | "time" | "until" | "while" => {
                let skip = args.iter().take_while(|a| a.starts_with('-')).count();
                self.command(&args[skip..], here, level);
            }
            // `function name { …`: the body counts where it is written.
            "function" => self.command(args.get(1..).unwrap_or_default(), here, level),
            "env" | "nice" | "ionice" | "stdbuf" | "sudo" | "timeout" | "xargs" => {
                self.wrapped(program, args, here, level);
            }
            "declare" | "export" | "local" | "readonly" | "typeset" => {
                for word in args.iter().filter(|word| assigned_name(word).is_some()) {
                    self.assignment(word, true);
                }
            }
            "read" | "unset" | "mapfile" | "readarray" => {
                for name in args.iter().filter(|name| shell_words::is_name(name)) {
                    self.set(name, Vec::new());
                }
            }
            "cd" | "pushd" | "popd" => self.go(program, args),
            "eval" => self.run_text(&args.join(" "), level + 1),
            _ if SHELLS.contains(&program) => {
                let parsed = Args::parse(args, "co", &["init-file", "rcfile"]);
                // `bash -c '…'` runs on its own: what it sets ends with it.
                let outside = self.state.clone();
                if let Some(text) = parsed.value("-c") {
                    self.run_text(&text, level + 1);
                } else if parsed.operands.is_empty() {
                    for body in here {
                        self.run_text(body, level + 1);
                    }
                }
                self.state = outside;
            }
            _ if ELSEWHERE.contains(&program) => {
                // `docker cp box:/a /b` is the one that writes here.
                if args.first().is_some_and(|sub| sub == "cp") {
                    self.copies(&Args::parse(&args[1..], "", &[]));
                }
            }
            _ => {
                self.program(program, args, level);
                self.named_outputs(program, args);
            }
        }
    }

    /// Programs that run the command behind their own options.
    fn wrapped(&mut self, program: &str, args: &[String], here: &[String], level: usize) {
        let takes_value: &[&str] = match program {
            "env" => &["-u", "-C", "-S"],
            "nice" => &["-n"],
            "ionice" => &["-c", "-n", "-p"],
            "stdbuf" => &["-i", "-o", "-e"],
            "sudo" => &["-C", "-D", "-g", "-h", "-p", "-T", "-u"],
            "timeout" => &["-k", "-s"],
            _ => &["-a", "-d", "-E", "-I", "-L", "-n", "-P", "-s"],
        };
        let mut at = 0;
        while let Some(arg) = args.get(at).filter(|arg| arg.starts_with('-')) {
            at += if takes_value.contains(&arg.as_str()) { 2 } else { 1 };
        }
        // `timeout 5 …`
        at += usize::from(program == "timeout");
        let options = &args[..at.min(args.len())];
        let mut words = args[options.len()..].to_vec();
        let puts_in_place = |o: &String| o.starts_with("-I") || o.starts_with("--replace");
        if program == "xargs" && !words.is_empty() && !options.iter().any(puts_in_place) {
            // The names come from its input.
            words.push(UNKNOWN.to_string());
        }
        self.command(&words, here, level);
    }

    /// `NAME=value`. `stays`: it counts for the commands behind it too.
    fn assignment(&mut self, word: &str, stays: bool) {
        let Some((name, value)) = word.split_once('=') else {
            return;
        };
        let appends = name.ends_with('+');
        let name = name.trim_end_matches('+');
        let value = self.with_home(value);
        if FOLDER_VARIABLES.contains(&name) && !appends {
            self.wrote(&value);
        }
        if stays {
            let known = !appends && !value.contains(UNKNOWN);
            self.set(name, if known { vec![value] } else { Vec::new() });
        }
    }

    fn set(&mut self, name: &str, mut values: Vec<String>) {
        values.retain(|value| !value.contains(UNKNOWN));
        values.truncate(WORD_LIMIT);
        self.state.variables.insert(name.to_string(), values);
    }

    fn go(&mut self, program: &str, args: &[String]) {
        let target = args.iter().find(|arg| !arg.starts_with('-') || *arg == "-");
        let next = match (program, target.map(String::as_str)) {
            ("popd", _) => {
                self.state.cwd = self.state.before.pop().flatten();
                return;
            }
            (_, Some("-")) => None,
            (_, Some(target)) => self.path(target),
            (_, None) => self.home.map(Path::to_path_buf),
        };
        let before = std::mem::replace(&mut self.state.cwd, next);
        if program == "pushd" {
            self.state.before.push(before);
        }
    }

    /// What the shell makes of a word. An unknown value is [`UNKNOWN`].
    fn texts(&self, word: &Word) -> Vec<String> {
        let Some(words) = shell_words::expand_braces(word, WORD_LIMIT) else {
            return vec![UNKNOWN.to_string()];
        };
        let mut out = Vec::new();
        for word in words {
            let mut texts = vec![String::new()];
            for (at, piece) in word.pieces.iter().enumerate() {
                let values = match piece {
                    Piece::Quoted(text) => vec![text.clone()],
                    Piece::Bare(text) if at == 0 => vec![self.with_home(text)],
                    Piece::Bare(text) => vec![text.clone()],
                    Piece::Var { name, .. } => self.values(name),
                    Piece::Unknown => vec![UNKNOWN.to_string()],
                };
                if texts.len() * values.len() > WORD_LIMIT {
                    return vec![UNKNOWN.to_string()];
                }
                texts = texts
                    .iter()
                    .flat_map(|text| values.iter().map(move |value| format!("{text}{value}")))
                    .collect();
            }
            out.extend(texts);
        }
        out
    }

    fn values(&self, name: &str) -> Vec<String> {
        let known = if name == "PWD" {
            let cwd = self.state.cwd.as_ref();
            cwd.map(|cwd| vec![cwd.to_string_lossy().into_owned()])
        } else if let Some(values) = self.state.variables.get(name) {
            Some(values.clone())
        } else {
            (self.env)(name).map(|value| vec![value])
        };
        known
            .filter(|values| !values.is_empty())
            .unwrap_or_else(|| vec![UNKNOWN.to_string()])
    }

    /// `text` with a leading `~` replaced by the home folder.
    fn with_home(&self, text: &str) -> String {
        let Some(rest) = text.strip_prefix('~') else {
            return text.to_string();
        };
        match self.home {
            Some(home) if rest.is_empty() || rest.starts_with('/') => {
                format!("{}{rest}", home.display())
            }
            _ => UNKNOWN.to_string(),
        }
    }

    /// The path a text names, from the folder the command is in. `None` when
    /// its start is not known. An unknown value further on does not matter:
    /// `/tmp/log-$(date)` is in `/tmp`.
    fn path(&self, text: &str) -> Option<PathBuf> {
        if text.is_empty() || text.starts_with(UNKNOWN) {
            return None;
        }
        let text = text.replace(UNKNOWN, "_");
        let text = text.strip_prefix("file://").unwrap_or(&text);
        // Not `resolve_read_folder` on the text alone: a quoted `~` is a name.
        let path = match &self.state.cwd {
            _ if Path::new(text).is_absolute() => PathBuf::from(text),
            Some(cwd) => cwd.join(text),
            None => return None,
        };
        resolve_read_folder(&path.to_string_lossy(), Path::new("/"))
    }

    fn wrote(&mut self, text: &str) {
        if let Some(path) = self.path(text)
            && !is_stream(&path)
            && !self.out.contains(&path)
        {
            self.out.push(path);
        }
    }

    fn wrote_all(&mut self, texts: &[String]) {
        for text in texts {
            self.wrote(text);
        }
    }

    /// The folder the command is in.
    fn wrote_here(&mut self) {
        self.wrote(".");
    }

    /// Run `command` as if it stood in `folder`.
    fn within(&mut self, folder: Option<&str>, command: impl FnOnce(&mut Self)) {
        let Some(folder) = folder else {
            return command(self);
        };
        let next = self.path(folder);
        let before = std::mem::replace(&mut self.state.cwd, next);
        command(self);
        self.state.cwd = before;
    }

    /// `cp`, `ln`, `rsync`, …: the last name is where it all goes.
    fn copies(&mut self, args: &Args) {
        if let Some(folder) = args.value("-t").or_else(|| args.value("--target-directory")) {
            self.wrote(&folder);
        } else if let [_, .., last] = args.operands.as_slice()
            && !is_remote(last)
        {
            self.wrote(last);
        }
    }

    /// What `program` writes by its own rules.
    fn program(&mut self, program: &str, args: &[String], level: usize) {
        match program {
            "tee" | "mkdir" | "rmdir" | "rm" | "unlink" | "mkfifo" => {
                self.wrote_all(&Args::parse(args, "m", &["mode"]).operands);
            }
            "touch" => {
                let args = Args::parse(args, "drt", &["date", "reference", "time"]);
                self.wrote_all(&args.operands);
            }
            "truncate" | "shred" | "fallocate" => {
                let args = Args::parse(args, "lnors", &["iterations", "length", "reference", "size"]);
                self.wrote_all(&args.operands);
            }
            "chmod" | "chown" | "chgrp" => {
                let args = Args::parse(args, "", &[]);
                self.wrote_all(args.operands.get(1..).unwrap_or_default());
            }
            // A move also takes the files away from where they were.
            "mv" => {
                let args = Args::parse(args, "St", &["suffix", "target-directory"]);
                self.wrote_all(&args.operands);
                self.copies(&args);
            }
            "cp" => self.copies(&Args::parse(args, "St", &["suffix", "target-directory"])),
            "install" => {
                let long = ["group", "mode", "owner", "suffix", "target-directory"];
                let args = Args::parse(args, "gmoSt", &long);
                if args.has("-d") || args.has("--directory") {
                    self.wrote_all(&args.operands);
                } else {
                    self.copies(&args);
                }
            }
            "ln" => {
                let args = Args::parse(args, "St", &["suffix", "target-directory"]);
                if args.operands.len() == 1 && !args.has("-t") && !args.has("--target-directory") {
                    self.wrote_here();
                } else {
                    self.copies(&args);
                }
            }
            "rsync" => {
                let long = ["exclude", "exclude-from", "files-from", "filter", "include", "rsh"];
                let args = Args::parse(args, "efBT", &long);
                if !args.has("-n") && !args.has("--dry-run") {
                    self.copies(&args);
                }
            }
            "scp" | "sftp" => self.copies(&Args::parse(args, "cDFiJloPSX", &[])),
            "ffmpeg" => {
                if let [_, .., last] = args {
                    self.wrote(last);
                }
            }
            "dd" => {
                let files: Vec<String> = args
                    .iter()
                    .filter_map(|arg| arg.strip_prefix("of=").map(str::to_string))
                    .collect();
                self.wrote_all(&files);
            }
            "curl" => self.curl(args),
            "wget" => self.wget(args),
            "tar" | "bsdtar" | "gtar" => self.tar(args),
            "unzip" => {
                let args = Args::parse(args, "dPx", &[]);
                if !["-l", "-p", "-t", "-v", "-Z"].iter().any(|flag| args.has(flag)) {
                    match args.value("-d") {
                        Some(folder) => self.wrote(&folder),
                        None => self.wrote_here(),
                    }
                }
            }
            "zip" => {
                let args = Args::parse(args, "bnPtx", &[]);
                self.wrote_all(args.operands.get(..1).unwrap_or_default());
            }
            "bunzip2" | "bzip2" | "gunzip" | "gzip" | "unxz" | "xz" => {
                let args = Args::parse(args, "ST", &["suffix", "threads"]);
                let reads = ["-c", "-l", "-t", "--stdout", "--to-stdout", "--list", "--test"];
                if !reads.iter().any(|flag| args.has(flag)) {
                    self.wrote_all(&args.operands);
                }
            }
            "sed" | "perl" => self.edits_in_place(program, args),
            "patch" => {
                let args = Args::parse(args, "BdDFgiopYz", &["directory", "input", "output"]);
                let folder = args.value("-d").or_else(|| args.value("--directory"));
                if !args.has("--dry-run") {
                    self.within(folder.as_deref(), Self::wrote_here);
                }
            }
            "mktemp" => {
                let args = Args::parse(args, "p", &["suffix"]);
                let folder = args.value("-p").or_else(|| args.value("--tmpdir"));
                let in_temp = folder.is_some() || args.has("-t") || args.has("--tmpdir");
                match folder.filter(|folder| !folder.is_empty()) {
                    Some(folder) => self.wrote(&folder),
                    None if in_temp => {}
                    None => self.wrote_all(&args.operands),
                }
            }
            "find" => self.find(args, level),
            "git" => self.git(args),
            "python" | "python3" | "pypy3" => {
                if let Some(at) = args.iter().position(|arg| arg == "-m") {
                    let module = args.get(at + 1).map_or("", String::as_str);
                    let rest = args.get(at + 2..).unwrap_or_default();
                    match module {
                        "venv" | "virtualenv" => self.program("virtualenv", rest, level),
                        "pip" => self.program("pip", rest, level),
                        _ => {}
                    }
                }
            }
            "virtualenv" => {
                let args = Args::parse(args, "p", &["prompt", "python", "upgrade-deps"]);
                self.wrote_all(&args.operands);
            }
            "pip" | "pip3" => {
                let args = Args::parse(args, "dcert", &["dest", "prefix", "root", "target"]);
                let places = ["-t", "--target", "--prefix", "--root", "-d", "--dest"];
                for folder in places.iter().filter_map(|place| args.value(place)) {
                    self.wrote(&folder);
                }
            }
            "uv" => self.uv(args, level),
            "cargo" => self.cargo(args),
            "bun" | "npm" | "pnpm" | "yarn" => {
                let args = Args::parse(args, "C", &["cwd", "dir", "prefix"]);
                let places = ["-C", "--cwd", "--dir", "--prefix"];
                let folder = places.iter().find_map(|place| args.value(place));
                let writes = [
                    "add", "build", "ci", "i", "init", "install", "link", "pack", "remove", "rm",
                    "uninstall", "up", "update", "upgrade", "version",
                ];
                let sub = args.operands.first().map(String::as_str);
                let global = args.has("-g") || args.has("--global");
                let installs = sub.is_some_and(|sub| writes.contains(&sub))
                    || (program == "yarn" && sub.is_none());
                if installs && !global {
                    self.within(folder.as_deref(), Self::wrote_here);
                }
            }
            "make" | "gmake" | "ninja" => {
                let args = Args::parse(args, "Cfjklo", &["directory", "file"]);
                let folder = args.value("-C").or_else(|| args.value("--directory"));
                if !args.has("-n") && !args.has("--dry-run") {
                    self.within(folder.as_deref(), Self::wrote_here);
                }
            }
            "cmake" => {
                let args = Args::parse(args, "BDGS", &["build", "install", "prefix"]);
                for place in ["-B", "--build", "--prefix"] {
                    if let Some(folder) = args.value(place) {
                        self.wrote(&folder);
                    }
                }
            }
            _ => {}
        }
    }

    fn curl(&mut self, args: &[String]) {
        let long = [
            "cookie", "cookie-jar", "connect-timeout", "data", "data-binary", "data-raw",
            "data-urlencode", "dump-header", "form", "header", "max-time", "output", "output-dir",
            "proxy", "request", "retry", "retry-delay", "upload-file", "url", "user",
            "user-agent", "write-out",
        ];
        let args = Args::parse(args, "AbcCdDeEFHKmoPQrTuUwxXyYz", &long);
        let folder = args.value("--output-dir");
        let files = ["-o", "--output", "-D", "--dump-header", "-c", "--cookie-jar"];
        self.within(folder.as_deref(), |this| {
            for file in files.iter().flat_map(|flag| args.values(flag)) {
                if file != "-" {
                    this.wrote(&file);
                }
            }
            if ["-O", "--remote-name", "--remote-name-all"].iter().any(|flag| args.has(flag)) {
                this.wrote_here();
            }
        });
    }

    fn wget(&mut self, args: &[String]) {
        let long = [
            "append-output", "directory-prefix", "header", "output-document", "output-file",
            "post-data", "timeout", "tries", "user-agent", "wait",
        ];
        let args = Args::parse(args, "aAeDiIlOoPQRtTUwX", &long);
        for flag in ["-o", "--output-file", "-a", "--append-output"] {
            if let Some(file) = args.value(flag) {
                self.wrote(&file);
            }
        }
        let document = args.value("-O").or_else(|| args.value("--output-document"));
        let folder = args.value("-P").or_else(|| args.value("--directory-prefix"));
        match (document, folder) {
            (Some(file), _) if file == "-" => {}
            (Some(file), _) => self.wrote(&file),
            (None, Some(folder)) => self.wrote(&folder),
            (None, None) if args.has("--spider") || args.operands.is_empty() => {}
            (None, None) => self.wrote_here(),
        }
    }

    fn tar(&mut self, args: &[String]) {
        let mut args = args.to_vec();
        // `tar xzf a.tgz`
        if let Some(first) = args.first_mut()
            && !first.starts_with('-')
        {
            first.insert(0, '-');
        }
        let long = ["directory", "exclude", "file", "files-from", "strip-components", "transform"];
        let args = Args::parse(&args, "bCfHIKLNTVX", &long);
        let any = |flags: &[&str]| flags.iter().any(|flag| args.has(flag));
        if any(&["-x", "--extract", "--get"]) && !any(&["-O", "--to-stdout"]) {
            match args.value("-C").or_else(|| args.value("--directory")) {
                Some(folder) => self.wrote(&folder),
                None => self.wrote_here(),
            }
        } else if any(&["-c", "--create", "-r", "--append", "-u", "--update"])
            && let Some(file) = args.value("-f").or_else(|| args.value("--file"))
            && file != "-"
            && !is_remote(&file)
        {
            self.wrote(&file);
        }
    }

    fn edits_in_place(&mut self, program: &str, args: &[String]) {
        let (short, long): (&str, &[&str]) = match program {
            "sed" => ("efl", &["expression", "file", "line-length"]),
            _ => ("eEI", &[]),
        };
        let args = Args::parse(args, short, long);
        if !args.has("-i") && !args.has("--in-place") {
            return;
        }
        let script = ["-e", "-E", "-f", "--expression", "--file"];
        // For `sed`, `-E` is the kind of pattern.
        let named = script
            .iter()
            .any(|flag| args.has(flag) && !(program == "sed" && *flag == "-E"));
        self.wrote_all(args.operands.get(usize::from(!named)..).unwrap_or_default());
    }

    fn find(&mut self, args: &[String], level: usize) {
        let starts: Vec<String> = args
            .iter()
            .skip_while(|arg| matches!(arg.as_str(), "-H" | "-L" | "-P"))
            .take_while(|arg| !arg.starts_with('-') && !matches!(arg.as_str(), "(" | "!"))
            .cloned()
            .collect();
        let starts = if starts.is_empty() { vec![".".to_string()] } else { starts };
        let mut rest = args.iter().enumerate();
        while let Some((at, arg)) = rest.next() {
            match arg.as_str() {
                "-delete" => self.wrote_all(&starts),
                "-fprint" | "-fprint0" | "-fprintf" | "-fls" => {
                    if let Some(file) = args.get(at + 1) {
                        self.wrote(file);
                    }
                }
                "-exec" | "-execdir" | "-ok" | "-okdir" => {
                    let behind = &args[at + 1..];
                    let len = behind
                        .iter()
                        .position(|arg| matches!(arg.as_str(), ";" | "+"))
                        .unwrap_or(behind.len());
                    for start in &starts {
                        let words: Vec<String> = behind[..len]
                            .iter()
                            .map(|word| word.replace("{}", start))
                            .collect();
                        let outside = self.state.clone();
                        self.command(&words, &[], level + 1);
                        self.state = outside;
                    }
                    for _ in 0..len {
                        rest.next();
                    }
                }
                _ => {}
            }
        }
    }

    fn git(&mut self, args: &[String]) {
        let mut folder: Option<String> = None;
        let mut at = 0;
        while let Some(arg) = args.get(at).filter(|arg| arg.starts_with('-')) {
            let value = args.get(at + 1);
            match arg.as_str() {
                "-C" => {
                    folder = match (folder, value) {
                        (Some(before), Some(value)) if !Path::new(value).is_absolute() => {
                            Some(format!("{before}/{value}"))
                        }
                        (_, value) => value.cloned(),
                    };
                    at += 2;
                }
                "-c" | "--exec-path" | "--git-dir" | "--namespace" | "--work-tree" => at += 2,
                _ => at += 1,
            }
        }
        let Some(sub) = args.get(at) else {
            return;
        };
        let rest = &args[at + 1..];
        self.within(folder.as_deref(), |this| this.git_command(sub, rest));
    }

    fn git_command(&mut self, sub: &str, args: &[String]) {
        match sub {
            "clone" => {
                let long = [
                    "branch", "config", "depth", "filter", "jobs", "origin", "reference",
                    "separate-git-dir", "server-option", "shallow-exclude", "shallow-since",
                    "template", "upload-pack",
                ];
                let args = Args::parse(args, "bcjou", &long);
                match args.operands.get(1) {
                    Some(folder) => self.wrote(folder),
                    None => self.wrote_here(),
                }
            }
            "init" => {
                let long = ["initial-branch", "object-format", "separate-git-dir", "template"];
                let args = Args::parse(args, "b", &long);
                match args.operands.first() {
                    Some(folder) => self.wrote(folder),
                    None => self.wrote_here(),
                }
            }
            "worktree" => {
                let args = Args::parse(args, "bB", &["reason"]);
                let names = args.operands.get(1..).unwrap_or_default();
                match args.operands.first().map(String::as_str) {
                    // Behind the folder comes a commit.
                    Some("add") => self.wrote_all(names.get(..1).unwrap_or_default()),
                    Some("move" | "remove") => self.wrote_all(names),
                    _ => {}
                }
            }
            "archive" | "format-patch" => {
                let args = Args::parse(args, "o", &["output", "output-directory"]);
                for flag in ["-o", "--output", "--output-directory"] {
                    if let Some(place) = args.value(flag) {
                        self.wrote(&place);
                    }
                }
            }
            "bundle" => {
                if let [create, file, ..] = args
                    && create == "create"
                {
                    self.wrote(file);
                }
            }
            "stash" if matches!(args.first().map(String::as_str), Some("list" | "show")) => {}
            "add" | "am" | "apply" | "checkout" | "cherry-pick" | "clean" | "commit" | "fetch"
            | "gc" | "merge" | "mv" | "pull" | "rebase" | "reset" | "restore" | "revert" | "rm"
            | "stash" | "switch" => self.wrote_here(),
            _ => {}
        }
    }

    fn uv(&mut self, args: &[String], level: usize) {
        match args.first().map(String::as_str) {
            Some("venv") => {
                let args = Args::parse(&args[1..], "p", &["prompt", "python"]);
                match args.operands.first() {
                    Some(folder) => self.wrote(folder),
                    None => self.wrote_here(),
                }
            }
            Some("init") => {
                let args = Args::parse(&args[1..], "p", &["name", "python"]);
                match args.operands.first() {
                    Some(folder) => self.wrote(folder),
                    None => self.wrote_here(),
                }
            }
            Some("pip") => self.program("pip", &args[1..], level),
            Some("add" | "lock" | "remove" | "sync") => {
                let args = Args::parse(&args[1..], "", &["directory", "project"]);
                let folder = args.value("--project").or_else(|| args.value("--directory"));
                self.within(folder.as_deref(), Self::wrote_here);
            }
            _ => {}
        }
    }

    fn cargo(&mut self, args: &[String]) {
        let long = [
            "bin", "color", "config", "example", "features", "jobs", "manifest-path",
            "message-format", "name", "package", "path", "profile", "root", "target",
            "target-dir", "test", "vcs",
        ];
        let args = Args::parse(args, "CFjpZ", &long);
        let operands: Vec<&String> = args
            .operands
            .iter()
            .filter(|operand| !operand.starts_with('+'))
            .collect();
        let manifest = args.value("--manifest-path");
        let beside = manifest.as_deref().and_then(|file| Path::new(file).parent());
        let folder = args.value("-C").or_else(|| {
            beside
                .filter(|folder| !folder.as_os_str().is_empty())
                .map(|folder| folder.to_string_lossy().into_owned())
        });
        match operands.first().map(|sub| sub.as_str()) {
            Some("new" | "init") => match operands.get(1) {
                Some(folder) => self.wrote(folder),
                None => self.wrote_here(),
            },
            Some("install") => {
                if let Some(folder) = args.value("--root") {
                    self.wrote(&folder);
                }
            }
            Some(
                "add" | "b" | "bench" | "build" | "c" | "check" | "clean" | "clippy" | "d" | "doc"
                | "fix" | "fmt" | "generate-lockfile" | "nextest" | "r" | "remove" | "rm" | "run"
                | "t" | "test" | "update" | "vendor",
            ) => self.within(folder.as_deref(), Self::wrote_here),
            _ => {}
        }
    }

    /// Options that name an output for any program (`--out-dir x`). Only a
    /// value that looks like a path counts: `--output json` is a format.
    fn named_outputs(&mut self, program: &str, args: &[String]) {
        let is_output = |option: &str| {
            OUTPUT_OPTIONS.contains(&option) || (option == "-o" && O_WRITES.contains(&program))
        };
        for (at, arg) in args.iter().enumerate() {
            let (option, value) = match arg.split_once('=') {
                Some((option, value)) => (option, Some(value.to_string())),
                None => (arg.as_str(), args.get(at + 1).cloned()),
            };
            if is_output(option)
                && let Some(value) = value.filter(|value| value.contains('/'))
            {
                self.wrote(&value);
            }
        }
    }
}

/// `host:path`, as `scp` and `rsync` write it.
fn is_remote(name: &str) -> bool {
    name.split('/').next().is_some_and(|start| start.contains(':'))
}

/// Not a file on disk: `/dev/null`, a terminal, an open stream.
fn is_stream(path: &Path) -> bool {
    let path = path.to_string_lossy();
    matches!(
        path.as_ref(),
        "/dev/full" | "/dev/null" | "/dev/ptmx" | "/dev/stderr" | "/dev/stdin" | "/dev/stdout"
            | "/dev/tty" | "/dev/zero"
    ) || ["/dev/fd/", "/dev/pts/", "/dev/tcp/", "/dev/udp/", "/proc/"]
        .iter()
        .any(|folder| path.starts_with(folder))
}

/// A program's arguments, taken apart the usual way: options may stand
/// between the names, short ones may share a dash, `--` ends them.
struct Args {
    options: Vec<(String, Option<String>)>,
    operands: Vec<String>,
}

impl Args {
    /// `short` and `long` are the options that take a value.
    fn parse(args: &[String], short: &str, long: &[&str]) -> Self {
        let mut out = Self {
            options: Vec::new(),
            operands: Vec::new(),
        };
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            if arg == "--" {
                out.operands.extend(rest.cloned());
                break;
            }
            if let Some(name) = arg.strip_prefix("--") {
                let (name, value) = match name.split_once('=') {
                    Some((name, value)) => (name, Some(value.to_string())),
                    None if long.contains(&name) => (name, rest.next().cloned()),
                    None => (name, None),
                };
                out.options.push((format!("--{name}"), value));
                continue;
            }
            let Some(letters) = arg.strip_prefix('-').filter(|rest| !rest.is_empty()) else {
                out.operands.push(arg.clone());
                continue;
            };
            for (at, letter) in letters.char_indices() {
                let behind = &letters[at + letter.len_utf8()..];
                if short.contains(letter) {
                    let value = if behind.is_empty() {
                        rest.next().cloned()
                    } else {
                        Some(behind.to_string())
                    };
                    out.options.push((format!("-{letter}"), value));
                    break;
                }
                out.options.push((format!("-{letter}"), None));
                // `-i.bak`: the rest is a suffix.
                if letter == 'i' && behind.starts_with('.') {
                    break;
                }
            }
        }
        out
    }

    fn has(&self, option: &str) -> bool {
        self.options.iter().any(|(name, _)| name == option)
    }

    /// The value given last.
    fn value(&self, option: &str) -> Option<String> {
        self.values(option).pop()
    }

    fn values(&self, option: &str) -> Vec<String> {
        self.options
            .iter()
            .filter(|(name, _)| name == option)
            .filter_map(|(_, value)| value.clone())
            .collect()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// What `command` writes when it runs in `/ws`.
    fn writes(command: &str) -> Vec<String> {
        let env = |name: &str| match name {
            "HOME" => Some("/home/me".to_string()),
            "SCRATCH" => Some("/scratch".to_string()),
            _ => None,
        };
        let home = Path::new("/home/me");
        command_writes_with(command, Path::new("/ws"), &env, Some(home))
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }

    #[track_caller]
    fn check(command: &str, expected: &[&str]) {
        assert_eq!(writes(command), expected, "{command}");
    }

    #[test]
    fn redirects() {
        check("echo a > /tmp/x", &["/tmp/x"]);
        check("echo a >> out/x 2>&1", &["/ws/out/x"]);
        check("cargo test 2> /tmp/err | tail", &["/tmp/err", "/ws"]);
        check("cmd &> ~/log", &["/home/me/log"]);
        check("ls > /dev/null 2>&1", &[]);
        check("ls 2>/dev/stderr >/dev/tty", &[]);
        check("cat < /etc/hosts", &[]);
        check("(echo a; echo b) > /tmp/both", &["/tmp/both"]);
        check("echo a > '~/x'", &["/ws/~/x"]);
        check("echo 'a > /tmp/x'", &[]);
        check("git commit -m \"note > /tmp/x\"", &["/ws"]);
    }

    #[test]
    fn here_documents_are_text_unless_a_shell_reads_them() {
        check("cat > /tmp/a.py <<'EOF'\ncp a /etc/b > /etc/c\nEOF\ntouch b", &["/tmp/a.py", "/ws/b"]);
        check("cat <<-EOF | tee notes\n\trm /etc/a\n\tEOF\ntouch b", &["/ws/notes", "/ws/b"]);
        check("bash <<EOF\ntouch /tmp/a\nEOF", &["/tmp/a"]);
        check(
            "git -C /other commit -m \"$(cat <<'EOF'\nwrite > /tmp/x\nEOF\n)\"",
            &["/other"],
        );
    }

    #[test]
    fn folders_are_followed() {
        check("cd /tmp && touch a", &["/tmp/a"]);
        check("(cd /tmp && ls); touch a", &["/ws/a"]);
        check("((cd /tmp)); (touch a)", &["/ws/a"]);
        check("x=$(cd /tmp && pwd); touch a", &["/ws/a"]);
        check("cd sub; cd ..; cd ..; touch a", &["/a"]);
        check("pushd /tmp; touch a; popd; touch b", &["/tmp/a", "/ws/b"]);
        check("cd \"$(mktemp -d)\" && touch a", &[]);
        check("cd; touch a", &["/home/me/a"]);
        check("cd - && touch a", &[]);
        check("bash -c 'cd /tmp; touch a'; touch b", &["/tmp/a", "/ws/b"]);
    }

    #[test]
    fn values_are_followed_and_unknown_ones_left_out() {
        check("D=/tmp/x; mkdir -p $D && touch \"$D/a\"", &["/tmp/x", "/tmp/x/a"]);
        check("D=$(mktemp -d); touch $D/a", &[]);
        check("touch $NOT_SET/a", &[]);
        check("touch $SCRATCH/a ${HOME}/b", &["/scratch/a", "/home/me/b"]);
        check("touch /tmp/a-$(date +%s).log", &["/tmp/a-_.log"]);
        check("cp a \"$(pwd)/out\"", &[]);
        check("cp \"$(which rg)\" /tmp/rg", &["/tmp/rg"]);
        check("cp `which rg` /tmp/rg", &["/tmp/rg"]);
        check("for d in /tmp/a b; do mkdir $d; done", &["/tmp/a", "/ws/b"]);
        check("mkdir -p /tmp/{a,b}", &["/tmp/a", "/tmp/b"]);
        check("export D=/tmp; touch $D/a", &["/tmp/a"]);
        check("read D; touch $D/a", &[]);
        check("touch \"$PWD/a\"", &["/ws/a"]);
    }

    #[test]
    fn temporary_folder_variables() {
        check("CARGO_TARGET_DIR=/tmp/t cargo build", &["/tmp/t", "/ws"]);
        check("export TMPDIR=~/tmp", &["/home/me/tmp"]);
        check("env TMPDIR=/tmp make", &["/tmp", "/ws"]);
        check("NAME=/tmp/t ls", &[]);
        check("mktemp -d", &[]);
        check("mktemp -p /tmp", &["/tmp"]);
        check("mktemp --tmpdir=/var/tmp a.XXX", &["/var/tmp"]);
        check("mktemp /tmp/a.XXXX", &["/tmp/a.XXXX"]);
        check("mktemp -t a.XXXX", &[]);
    }

    #[test]
    fn files_and_folders() {
        check("ls | tee -a /tmp/a b", &["/tmp/a", "/ws/b"]);
        check("touch -r ref /tmp/a", &["/tmp/a"]);
        check("mkdir -p -m 700 /tmp/a", &["/tmp/a"]);
        check("rm -r /tmp/a b", &["/tmp/a", "/ws/b"]);
        check("chmod +x /tmp/a", &["/tmp/a"]);
        check("mv /tmp/a b", &["/tmp/a", "/ws/b"]);
        check("cp /etc/hosts .", &["/ws"]);
        check("cp a b /tmp/", &["/tmp"]);
        check("cp -t /tmp a b", &["/tmp"]);
        check("ln -s /usr/lib/a", &["/ws"]);
        check("ln -s /usr/lib/a lib", &["/ws/lib"]);
        check("install -Dm755 a /usr/local/bin/a", &["/usr/local/bin/a"]);
        check("rsync -a --exclude target src/ /tmp/copy/", &["/tmp/copy"]);
        check("rsync -a src/ host:/srv/", &[]);
        check("scp host:/etc/a /tmp/a", &["/tmp/a"]);
        check("dd if=/dev/zero of=/tmp/a bs=1M", &["/tmp/a"]);
        check("sed -i 's/a/b/' /etc/a b", &["/etc/a", "/ws/b"]);
        check("sed -i.bak -e 's/a/b/' /etc/a", &["/etc/a"]);
        check("sed -n '1,5p' /etc/a", &[]);
        check("perl -pi -e 's/a/b/' /etc/a", &["/etc/a"]);
        check("gzip /tmp/a", &["/tmp/a"]);
        check("gunzip -c /tmp/a.gz", &[]);
    }

    #[test]
    fn downloads_and_archives() {
        check("curl -fsSLo /tmp/a https://x.test/a", &["/tmp/a"]);
        check("curl -s https://x.test/a -o a", &["/ws/a"]);
        check("curl --output-dir /tmp -O https://x.test/a", &["/tmp"]);
        check("curl -s https://x.test/a", &[]);
        check("wget https://x.test/a", &["/ws"]);
        check("wget -qO- https://x.test/a", &[]);
        check("wget -q -O /tmp/a https://x.test/a", &["/tmp/a"]);
        check("wget -P /tmp https://x.test/a", &["/tmp"]);
        check("tar xzf a.tgz -C /tmp", &["/tmp"]);
        check("tar -xzf a.tgz", &["/ws"]);
        check("tar czf /tmp/a.tgz -C /etc .", &["/tmp/a.tgz"]);
        check("tar tzf /tmp/a.tgz", &[]);
        check("tar cf - . | (cd /tmp && tar xf -)", &["/tmp"]);
        check("unzip -q a.zip -d /tmp/a", &["/tmp/a"]);
        check("unzip -l /tmp/a.zip", &[]);
        check("docker cp box:/a /tmp/a", &["/tmp/a"]);
    }

    #[test]
    fn git_and_tools() {
        check("git clone --depth 1 https://x.test/a", &["/ws"]);
        check("git clone https://x.test/a /tmp/a", &["/tmp/a"]);
        check("cd /tmp && git clone https://x.test/a", &["/tmp"]);
        check("git worktree add -b topic ../topic main", &["/topic"]);
        check("git worktree list", &[]);
        check("git -C /other status && git -C /other log", &[]);
        check("git -C /other checkout main", &["/other"]);
        check("git -C /other stash list", &[]);
        check("git diff --output=/tmp/a.diff", &["/tmp/a.diff"]);
        check("git archive -o /tmp/a.tar HEAD", &["/tmp/a.tar"]);
        check("python3 -m venv /tmp/venv", &["/tmp/venv"]);
        check("uv venv /tmp/venv", &["/tmp/venv"]);
        check("pip install --target /tmp/libs a", &["/tmp/libs"]);
        check("cargo new /tmp/a", &["/tmp/a"]);
        check("cargo build --target-dir /tmp/t", &["/ws", "/tmp/t"]);
        check("cargo +nightly test --manifest-path /other/Cargo.toml", &["/other"]);
        check("cd /other && cargo metadata", &[]);
        check("npm install --prefix /tmp/a b", &["/tmp/a"]);
        check("make -C /other", &["/other"]);
        check("make -n -C /other", &[]);
        check("gcc a.c -o /tmp/a", &["/tmp/a"]);
        check("rustc a.rs --out-dir /tmp/out", &["/tmp/out"]);
        check("kubectl get pods --output json", &[]);
        check("gh api x --output json", &[]);
    }

    #[test]
    fn commands_inside_commands() {
        check("timeout 5 cp a /tmp/a", &["/tmp/a"]);
        check("sudo -u me cp a /tmp/a", &["/tmp/a"]);
        check("function f { touch /tmp/a; }; f", &["/tmp/a"]);
        check("f() { touch /tmp/a; }; f", &["/tmp/a"]);
        check("nohup touch /tmp/a &", &["/tmp/a"]);
        check("if true; then touch /tmp/a; fi", &["/tmp/a"]);
        check("bash -lc \"cp a /tmp/a\"", &["/tmp/a"]);
        check("eval 'touch /tmp/a'", &["/tmp/a"]);
        check("ls | xargs rm", &[]);
        check("ls /tmp | xargs -I{} cp {} /tmp/b", &["/tmp/b"]);
        check("ls | xargs cp -t /tmp/b", &["/tmp/b"]);
        check("ls | xargs cp /etc/a", &[]);
        check("find /tmp/a -name b -delete", &["/tmp/a"]);
        check("find /tmp/a -exec rm {} \\;", &["/tmp/a"]);
        check("find . -name '*.rs' -exec grep -l x {} +", &[]);
        check("ssh host 'touch /tmp/a'", &[]);
        check("docker run box sh -c 'touch /tmp/a'", &[]);
        check("rg 'cp a /tmp/b' src", &[]);
        check("echo \"rm -r /tmp/a\"", &[]);
    }

    #[test]
    fn odd_text_does_not_panic() {
        for text in ["", "(", ")", "$(", "`", "a <<", "a <<E", "a <<E\n", "cp", "git -C", "find -exec",
            "tar", "\"$(a", "a $(b `c", "timeout", "xargs -n", "dd of=", "curl -o", "-- -", "> "]
        {
            writes(text);
        }
    }
}
