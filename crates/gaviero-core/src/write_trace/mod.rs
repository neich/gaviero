//! Write tracing — which files the processes of one agent write, and what was
//! in them before.
//!
//! **How it works** (Linux on x86_64). [`WriteTracer::attach`] makes a command
//! install a seccomp filter before it starts. Its children and background
//! processes inherit the filter. The kernel then stops every call that opens a
//! file for writing, renames or removes one, and reports it to a helper
//! process (`gaviero-cli --write-tracer`). The helper reads the path, saves the
//! content the file has at that moment, appends a [`TraceLine`] and lets the
//! call continue unchanged. Nothing is guessed from times.
//! [`crate::write_claims`] keeps one trace per writer; a turn's review reads
//! all of them ([`crate::turn_capture`]).
//!
//! **The helper must outlive the processes it traces.** When it is gone the
//! kernel has nobody to ask and fails every traced call with `ENOSYS`: the
//! agent and what it left running could no longer write a file. That is why it
//! is a process in a session of its own and not a thread of the TUI, why an
//! error never ends its loop, and why it stays until the last traced process
//! is gone, also when the TUI ended long before.
//!
//! **What counts.** A trace is used only when it is complete
//! ([`crate::write_claims::TraceState`]). Whatever the helper cannot follow
//! marks it as lost, and the review then goes by the claims alone, as it did
//! before there were traces.
//!
//! **Limits.**
//! - Linux on x86_64 only.
//! - A traced process cannot gain rights: `sudo` and other setuid programs
//!   fail in it. The kernel allows an unprivileged filter only on that
//!   condition.
//! - A traced process gets no `io_uring`: the call that sets it up fails with
//!   `ENOSYS`, as on a system without it, because files opened through it are
//!   not reported. Programs that can do without it, like Node, do so.
//! - Not traced: containers run by a daemon (Docker), daemons that already
//!   ran, and 32-bit programs. The helper does not notice them, so the trace
//!   still counts as complete.
//! - Opening a file is what gets reported, not each write to it. A program
//!   that keeps a file open while another agent writes it can have its later
//!   lines counted for that agent, and what a program outside gaviero changes
//!   in a file that an agent also changes can count as that agent's.
//! - Another agent that could not be traced is known by its claims alone. What
//!   it wrote with a shell command reads as a program outside gaviero.
//! - A line that one agent added and another one rewrote is the second one's.
//! - A file with several names (hard links) is known only under the name that
//!   was written.
//! - A tracer inside a traced process cannot attach (`EBUSY`). The command
//!   runs, and the outer tracer sees its writes.
//! - The helper must be allowed to read the memory of the processes; with
//!   `kernel.yama.ptrace_scope` at 1 or higher every trace is lost.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::turn_capture::MAX_BLOB_BYTES;
use crate::turn_capture::store::{atomic_write, hash_bytes};
use crate::turn_capture::walk;
use crate::write_claims::Before;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod filter;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod helper;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod host;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use host::WriteTracer;
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub use unsupported::WriteTracer;

/// Whether this system can trace.
pub const SUPPORTED: bool = cfg!(all(target_os = "linux", target_arch = "x86_64"));

/// Version of [`TraceConfig`] and [`TraceLine`]. The helper refuses another
/// one: it can come from another build than the program that starts it.
pub const TRACE_VERSION: u32 = 1;

/// How many bytes of old contents one trace keeps. They are in the journal
/// folder, which is usually in memory.
pub(crate) const OBJECTS_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// What the helper is told when it starts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceConfig {
    pub version: u32,
    /// Where the [`TraceLine`]s go.
    pub trace_file: PathBuf,
    /// Where the old contents go, each under its SHA-256.
    pub objects_dir: PathBuf,
    /// The capture scope ([`crate::turn_capture::walk::CaptureScope`]).
    pub roots: Vec<PathBuf>,
    pub excludes: Vec<String>,
    pub include_ignored: Vec<String>,
}

/// One line of a trace file. Keys are [`crate::write_claims::claim_key`]s.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum TraceLine {
    /// A file is about to be written, replaced or removed.
    Touch {
        key: String,
        /// Its state just before.
        before: Before,
        /// It is a folder that is being renamed: everything in it moves.
        #[serde(default)]
        dir: bool,
        /// The old content is in the objects folder.
        #[serde(default)]
        stored: bool,
        /// It gets this name in a rename: the key it had. The line before is
        /// about that one, but there is none when the review does not list it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        /// When the file `from` was made ([`made_ns`]). 0: it is on another file
        /// system, which does not say. Not of a folder.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        made_ns: Option<i64>,
        at_ns: i64,
    },
    /// Something was written in this folder (or to this file), which the
    /// review does not list. Noted once, and not when something was only moved
    /// between there and a name that the review lists: that has a `Touch`.
    Ignored { key: String, at_ns: i64 },
    /// Nothing follows: the last traced process is gone.
    End,
}

/// What the helper answers when asked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceStatus {
    /// Commands whose filter works.
    pub attached: u32,
    /// Commands that could not install it, so they run untraced.
    pub failed: u32,
    /// Why the trace has a gap, if it has one.
    #[serde(default)]
    pub lost: Option<String>,
}

/// The state of `path` right now, for a write that is about to happen:
/// `(before, stored, dir)`. The content of a regular file goes to
/// `objects_dir`, until `budget` (bytes used so far) reaches
/// [`OBJECTS_MAX_BYTES`]; after that only its hash is known.
pub(crate) fn save_before(
    objects_dir: &Path,
    path: &Path,
    budget: &AtomicU64,
) -> (Before, bool, bool) {
    let (state, bytes, dir) = look_at(path);
    let stored = match &state {
        Before::Hash(hash) => store(objects_dir, hash, &bytes, budget),
        _ => false,
    };
    (state, stored, dir)
}

/// What [`save_before`] would note about `path` now.
pub(crate) fn state_now(path: &Path) -> Before {
    look_at(path).0
}

/// When the file `path` was made ([`walk::made_ns`]): that tells whether what is
/// in it can be older than a turn, also when no trace names what is done in the
/// place it is in. `None`: it is a folder, or the system does not say.
pub(crate) fn made_ns(path: &Path) -> Option<i64> {
    let meta = std::fs::symlink_metadata(path).ok().filter(|meta| !meta.is_dir())?;
    walk::made_ns(&meta)
}

/// The state of `path`, its content when that has a hash, and whether it is a
/// folder.
fn look_at(path: &Path) -> (Before, Vec<u8>, bool) {
    use io::ErrorKind::{NotADirectory, NotFound};
    let without = |state| (state, Vec::new(), false);
    let absent = |e: &io::Error| matches!(e.kind(), NotFound | NotADirectory);
    // Asked first: opening a pipe would wait for its other end.
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if absent(&e) => return without(Before::Absent),
        Err(_) => return without(Before::Unknown),
    };
    if meta.is_dir() {
        return (Before::Unknown, Vec::new(), true);
    }
    if meta.is_symlink() {
        // For the capture a link is no file, so nothing is there yet.
        return without(Before::Absent);
    }
    if !meta.is_file() || meta.len() > MAX_BLOB_BYTES {
        return without(Before::Unknown);
    }
    let mut bytes = Vec::new();
    match File::open(path).and_then(|f| f.take(MAX_BLOB_BYTES + 1).read_to_end(&mut bytes)) {
        Ok(_) if bytes.len() as u64 <= MAX_BLOB_BYTES => {}
        Err(e) if absent(&e) => return without(Before::Absent),
        _ => return without(Before::Unknown),
    }
    (Before::Hash(hash_bytes(&bytes)), bytes, false)
}

fn store(objects_dir: &Path, hash: &str, bytes: &[u8], budget: &AtomicU64) -> bool {
    let object = objects_dir.join(hash);
    if object.is_file() {
        return true;
    }
    let size = bytes.len() as u64;
    if budget.fetch_add(size, Ordering::Relaxed) + size > OBJECTS_MAX_BYTES {
        budget.fetch_sub(size, Ordering::Relaxed);
        return false;
    }
    std::fs::create_dir_all(objects_dir).is_ok() && atomic_write(&object, bytes).is_ok()
}

/// Open a trace file for [`append_line`].
pub(crate) fn open_trace(path: &Path) -> io::Result<File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// [`append_lines`] for one line.
pub(crate) fn append_line(file: &mut File, line: &TraceLine) -> io::Result<()> {
    append_lines(file, std::slice::from_ref(line))
}

/// Append lines in one piece: the helper and gaviero write to the same file.
pub(crate) fn append_lines(file: &mut File, lines: &[TraceLine]) -> io::Result<()> {
    let mut text = String::new();
    for line in lines {
        text += &serde_json::to_string(line)?;
        text.push('\n');
    }
    file.write_all(text.as_bytes())
}

/// `gaviero-cli --write-tracer`: trace until the last traced process is gone.
/// Stdin is the socket [`WriteTracer::start`] holds the other end of.
pub fn run_helper_on_stdin() -> anyhow::Result<()> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use std::os::fd::AsFd as _;
        helper::run(io::stdin().as_fd().try_clone_to_owned()?)?;
        Ok(())
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    anyhow::bail!("write tracing works only on Linux on x86_64")
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
mod unsupported {
    use std::io;
    use std::path::Path;

    use super::{TraceConfig, TraceStatus};

    /// Write tracing is not available here; none can be started.
    pub struct WriteTracer(std::convert::Infallible);

    impl WriteTracer {
        pub fn start(_helper: &Path, _config: &TraceConfig) -> io::Result<Self> {
            Err(io::ErrorKind::Unsupported.into())
        }

        pub fn attach(&self, _cmd: &mut tokio::process::Command) {
            match self.0 {}
        }

        pub fn alive(&self) -> bool {
            match self.0 {}
        }

        pub fn status(&self) -> Option<TraceStatus> {
            match self.0 {}
        }
    }
}
