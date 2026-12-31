//! The helper's side: answer the kernel, and note what is written.
//!
//! Every traced write waits for this loop. It must answer each one, whatever
//! goes wrong, and it must not end while a traced process lives.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use super::filter::{self, Received};
use super::{TRACE_VERSION, TraceConfig, TraceLine, TraceStatus};
use crate::turn_capture::ledger::path_key;
use crate::turn_capture::now_ns;
use crate::turn_capture::walk::{CaptureScope, PathFilter, Place};
use crate::write_claims::Before;

/// How long the ignore rules are read anew for every call after an ignore file
/// was opened for writing: the new text arrives only after the open.
const RULES_SETTLE: Duration = Duration::from_secs(5);

/// How many links a path may lead through (the kernel's limit).
const MAX_LINKS: usize = 40;

/// Trace until the host has closed its end and no traced process is left.
pub(crate) fn run(sock: OwnedFd) -> io::Result<()> {
    let mut buf = vec![0u8; filter::MESSAGE_MAX];
    let config = match filter::receive(sock.as_raw_fd(), &mut buf, 0) {
        Received::Message(n, _) => {
            serde_json::from_slice::<TraceConfig>(buf.get(..n).unwrap_or_default())?
        }
        Received::Nothing | Received::Closed => return Ok(()),
    };
    if config.version != TRACE_VERSION {
        return Err(io::Error::other("the write tracer is from another version"));
    }
    let mut trace = Trace::new(config)?;
    filter::send(sock.as_raw_fd(), filter::READY, None)?;
    trace.serve(sock, &mut buf);
    trace.append(&TraceLine::End);
    Ok(())
}

struct Trace {
    filter: PathFilter,
    objects_dir: PathBuf,
    file: File,
    budget: AtomicU64,
    /// Ignored folders already noted.
    noted: HashSet<PathBuf>,
    /// By the new name: what a program could not rename, because it is on
    /// another file system. It copies that next.
    copied: HashMap<PathBuf, PathBuf>,
    status: TraceStatus,
    /// When an ignore file was last opened for writing.
    rules_changed: Option<Instant>,
    /// Our mount namespace, and the devices the roots are on.
    mounts: Option<PathBuf>,
    devices: Vec<u64>,
}

/// A reported call, with the paths it is about.
enum Call {
    /// Opens or truncates a file.
    Write(Option<PathBuf>),
    /// Creates, replaces or removes a name.
    Name(Option<PathBuf>),
    /// The old name, the new one, and the flags.
    Rename(Option<PathBuf>, Option<PathBuf>, u32),
    Other,
}

impl Trace {
    fn new(config: TraceConfig) -> io::Result<Self> {
        let scope = CaptureScope {
            roots: config.roots,
            excludes: config.excludes,
            include_ignored: config.include_ignored,
        };
        Ok(Self {
            file: super::open_trace(&config.trace_file)?,
            objects_dir: config.objects_dir,
            budget: AtomicU64::new(0),
            noted: HashSet::new(),
            copied: HashMap::new(),
            status: TraceStatus::default(),
            rules_changed: None,
            mounts: std::fs::read_link("/proc/self/ns/mnt").ok(),
            devices: scope
                .roots
                .iter()
                .filter_map(|r| std::fs::metadata(r).ok())
                .map(|m| m.dev())
                .collect(),
            filter: PathFilter::new(&scope),
        })
    }

    fn serve(&mut self, sock: OwnedFd, buf: &mut [u8]) {
        let mut sock = Some(sock);
        // One per traced command.
        let mut listeners: Vec<OwnedFd> = Vec::new();
        loop {
            let mut fds: Vec<libc::pollfd> = sock
                .iter()
                .chain(&listeners)
                .map(|fd| libc::pollfd {
                    fd: fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect();
            if fds.is_empty() {
                return;
            }
            // SAFETY: a valid array of `pollfd` and its length.
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
                if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    // Not expected. Try again, without filling a processor.
                    std::thread::sleep(Duration::from_millis(10));
                }
                continue;
            }
            for ready in fds.iter().filter(|fd| fd.revents != 0) {
                if sock.as_ref().is_some_and(|s| s.as_raw_fd() == ready.fd) {
                    match filter::receive(ready.fd, buf, libc::MSG_DONTWAIT) {
                        Received::Message(_, listener) => {
                            self.message(ready.fd, buf.first(), listener, &mut listeners);
                        }
                        Received::Nothing => {}
                        Received::Closed => sock = None,
                    }
                } else if ready.revents & libc::POLLIN != 0 {
                    self.call(ready.fd);
                } else {
                    // The last process with this filter is gone.
                    listeners.retain(|l| l.as_raw_fd() != ready.fd);
                }
            }
        }
    }

    fn message(
        &mut self,
        sock: RawFd,
        kind: Option<&u8>,
        listener: Option<OwnedFd>,
        listeners: &mut Vec<OwnedFd>,
    ) {
        match (kind.copied(), listener) {
            (Some(filter::ATTACHED), Some(listener)) => {
                self.status.attached += 1;
                listeners.push(listener);
            }
            (Some(filter::ASK), _) => {
                if let Ok(answer) = serde_json::to_vec(&self.status) {
                    let _ = filter::send(sock, &answer, None);
                }
            }
            // `FAILED`, or a listener that got lost on the way.
            _ => self.status.failed += 1,
        }
    }

    /// Handle one reported call, and let it continue.
    fn call(&mut self, listener: RawFd) {
        // SAFETY: all-zero is a valid `seccomp_notif`, and what the kernel asks for.
        let mut notif: libc::seccomp_notif = unsafe { std::mem::zeroed() };
        // SAFETY: `notif` is the structure this request fills.
        if unsafe { libc::ioctl(listener, filter::NOTIF_RECV, &mut notif) } != 0 {
            return; // the caller was killed meanwhile
        }
        let work = std::panic::AssertUnwindSafe(|| self.note(listener, &notif));
        if std::panic::catch_unwind(work).is_err() {
            self.lose("the tracer had an internal error".into());
        }
        let answer = libc::seccomp_notif_resp {
            id: notif.id,
            val: 0,
            error: 0,
            flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
        };
        // SAFETY: `answer` is the structure this request reads. It fails only
        // when the caller was killed.
        unsafe { libc::ioctl(listener, filter::NOTIF_SEND, &answer) };
    }

    fn note(&mut self, listener: RawFd, notif: &libc::seccomp_notif) {
        let call = self.read_call(notif.pid, &notif.data);
        // SAFETY: the request reads the id. Zero means the caller still waits,
        // so what was read is its memory and not that of a new process with
        // the same number.
        if unsafe { libc::ioctl(listener, filter::NOTIF_ID_VALID, &notif.id) } != 0 {
            return;
        }
        match call {
            Ok(Call::Write(Some(path))) => {
                let from = self.is_copy_of(&path);
                self.touch(&path, false, from.as_deref());
            }
            Ok(Call::Name(Some(path))) => self.touch(&path, false, None),
            Ok(Call::Rename(from, to, flags)) => {
                let folder = [&from, &to].into_iter().flatten().any(|p| is_folder(p));
                let exchange = flags & libc::RENAME_EXCHANGE != 0;
                // `mv x folder` tries this first, and then moves x into it. And
                // each attempt to put a folder into itself would double the
                // names that the files in it can have had.
                if let (Some(from), Some(to)) = (&from, &to)
                    && folder
                    && (is_in_itself(from, to) || !exchange && cannot_replace(from, to, flags))
                {
                    return;
                }
                // Taking something out of a folder that no review lists is no
                // work in there. The line of the new name says it all.
                let mut place = |path: &Option<PathBuf>| {
                    path.as_deref().map(|path| self.filter.place_as(path, folder))
                };
                let is_from = place(&from).filter(|_| !exchange);
                let comes_in = place(&to) == Some(Place::Listed)
                    && is_from.as_ref().is_some_and(|place| *place != Place::Listed);
                let is_taken_out = comes_in && matches!(is_from, Some(Place::Ignored(_)));
                if let Some(path) = from.as_deref().filter(|_| !is_taken_out) {
                    self.touch(path, folder, None);
                }
                if let Some(path) = &to {
                    self.touch(path, folder, from.as_deref().filter(|_| !exchange));
                }
                if let Some((from, to)) = from.zip(to).filter(|_| comes_in)
                    && on_other_device(&from, &to)
                {
                    self.copied.insert(to, from);
                }
            }
            Ok(Call::Write(None) | Call::Name(None) | Call::Other) => {}
            Err(e) => self.lose(format!("a path could not be read: {e}")),
        }
    }

    /// Which file `path` becomes a copy of, by a program that could not rename
    /// that one (`mv` from another file system).
    fn is_copy_of(&mut self, path: &Path) -> Option<PathBuf> {
        let to = path.ancestors().find(|to| self.copied.contains_key(*to))?.to_path_buf();
        if to == path {
            return self.copied.remove(&to).filter(|from| from.is_file());
        }
        // In a folder.
        let from = self.copied.get(&to)?;
        if !from.exists() {
            self.copied.remove(&to); // it has moved
            return None;
        }
        Some(from.join(path.strip_prefix(&to).ok()?)).filter(|from| from.is_file())
    }

    /// `path` is about to change. `folder`: a renamed folder, or the new name
    /// of one. `from`: its old name.
    fn touch(&mut self, path: &Path, folder: bool, from: Option<&Path>) {
        // A folder that is only removed is empty, and opening one for writing
        // makes a file without a name in it, which gets its name later.
        if !folder && is_folder(path) {
            return;
        }
        if folder || self.rules_changed.is_some_and(|at| at.elapsed() < RULES_SETTLE) {
            self.filter.forget();
        }
        if path.file_name().is_some_and(|n| n == ".gitignore" || n == ".ignore") {
            self.rules_changed = Some(Instant::now());
        }
        let place = self.filter.place_as(path, folder);
        let is_listed = |path: &Path| self.filter.place_as(path, folder) == Place::Listed;
        let line = match place {
            Place::Outside => return,
            // A skipped folder can hold listed files: `.gaviero` does.
            Place::Skipped if !folder => return,
            // When a listed file goes in there, its new name tells which one it
            // is that comes out again.
            Place::Ignored(top) if !from.is_some_and(is_listed) => {
                if self.noted.contains(&top) {
                    return;
                }
                let key = path_key(&top);
                self.noted.insert(top);
                TraceLine::Ignored { key, at_ns: now_ns() }
            }
            Place::Listed | Place::Skipped | Place::Ignored(_) => {
                let (mut before, stored, dir) =
                    super::save_before(&self.objects_dir, path, &self.budget);
                if dir && from.is_some() {
                    // Only an empty folder can be replaced: no file was there.
                    before = Before::Absent;
                }
                let made_ns = from.filter(|_| !folder).and_then(|from| {
                    // A copy does not say itself that it can be an old file.
                    super::made_ns(from).or(on_other_device(from, path).then_some(0))
                });
                TraceLine::Touch {
                    // The claim key: `path` is resolved already ([`real`]).
                    key: path_key(path),
                    before,
                    dir: dir || folder,
                    stored,
                    from: from.map(path_key),
                    made_ns,
                    at_ns: now_ns(),
                }
            }
        };
        self.append(&line);
    }

    fn append(&mut self, line: &TraceLine) {
        if let Err(e) = super::append_line(&mut self.file, line) {
            self.lose(format!("the trace could not be written: {e}"));
        }
    }

    fn lose(&mut self, why: String) {
        self.status.lost.get_or_insert(why);
    }

    fn read_call(&mut self, pid: u32, data: &libc::seccomp_data) -> io::Result<Call> {
        let call = libc::c_long::from(data.nr);
        let [a, b, c, d, e, _] = data.args;
        let cwd = libc::AT_FDCWD as u64;
        Ok(match call {
            libc::SYS_openat => Call::Write(self.path(pid, a, b, true)?),
            libc::SYS_open | libc::SYS_creat | libc::SYS_truncate => {
                Call::Write(self.path(pid, cwd, a, true)?)
            }
            libc::SYS_openat2 => match read_flags(pid, c)? {
                Some(flags) if flags & u64::from(filter::WRITE_FLAGS) != 0 => {
                    Call::Write(self.path(pid, a, b, true)?)
                }
                _ => Call::Other,
            },
            libc::SYS_rename => {
                Call::Rename(self.path(pid, cwd, a, false)?, self.path(pid, cwd, b, false)?, 0)
            }
            libc::SYS_renameat | libc::SYS_renameat2 => {
                let flags = if call == libc::SYS_renameat2 { e as u32 } else { 0 };
                Call::Rename(self.path(pid, a, b, false)?, self.path(pid, c, d, false)?, flags)
            }
            libc::SYS_unlink | libc::SYS_mknod => Call::Name(self.path(pid, cwd, a, false)?),
            libc::SYS_unlinkat | libc::SYS_mknodat => Call::Name(self.path(pid, a, b, false)?),
            libc::SYS_link | libc::SYS_symlink => Call::Name(self.path(pid, cwd, b, false)?),
            libc::SYS_linkat => Call::Name(self.path(pid, c, d, false)?),
            libc::SYS_symlinkat => Call::Name(self.path(pid, b, c, false)?),
            _ => Call::Other,
        })
    }

    /// The file a path argument names. `None`: the call will fail by itself,
    /// or the path is one we do not have. `follow`: a link as the last part is
    /// followed, too.
    fn path(&mut self, pid: u32, dirfd: u64, at: u64, follow: bool) -> io::Result<Option<PathBuf>> {
        let Some(raw) = read_text(pid, at)?.filter(|raw| !raw.is_empty()) else {
            return Ok(None);
        };
        let mut path = PathBuf::from(std::ffi::OsString::from_vec(raw));
        if path.is_relative() {
            let base = match dirfd as i32 {
                libc::AT_FDCWD => format!("/proc/{pid}/cwd"),
                fd => format!("/proc/{pid}/fd/{fd}"),
            };
            match std::fs::read_link(base) {
                Ok(base) => path = base.join(path),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        let path = of_process(pid, path);
        Ok(self.is_ours(pid, &path).then(|| real(&path, follow)))
    }

    /// Whether `path` leads the process to the same folder as us. A sandbox
    /// can show it other files there, or our files under other paths.
    fn is_ours(&mut self, pid: u32, path: &Path) -> bool {
        let mounts = std::fs::read_link(format!("/proc/{pid}/ns/mnt")).ok();
        if mounts.is_none() || mounts == self.mounts {
            return true;
        }
        let folder = path.parent().unwrap_or(path);
        let inside = Path::new(&format!("/proc/{pid}/root"))
            .join(folder.strip_prefix("/").unwrap_or(folder));
        let Ok(theirs) = std::fs::metadata(inside) else {
            return true; // not there: the call fails
        };
        let same = std::fs::metadata(folder)
            .is_ok_and(|ours| (ours.dev(), ours.ino()) == (theirs.dev(), theirs.ino()));
        if !same && self.devices.contains(&theirs.dev()) {
            self.lose("a sandboxed program uses other paths".into());
        }
        same
    }
}

fn is_folder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Whether `from` can only be copied to `to`, not renamed.
fn on_other_device(from: &Path, to: &Path) -> bool {
    let device = |path: &Path| std::fs::symlink_metadata(path).ok().map(|m| m.dev());
    let of_folder = to.parent().and_then(device);
    device(from).zip(of_folder).is_some_and(|(from, to)| from != to)
}

/// Whether one of the two is in the other. The kernel never renames then, and
/// never lets them change places.
fn is_in_itself(from: &Path, to: &Path) -> bool {
    from != to && (from.starts_with(to) || to.starts_with(from))
}

/// Whether renaming `from` to `to`, one of which is a folder, fails because
/// of what is there: only a folder replaces a folder, and only an empty one.
fn cannot_replace(from: &Path, to: &Path, flags: u32) -> bool {
    if std::fs::symlink_metadata(to).is_err() {
        return false;
    }
    let in_use = || std::fs::read_dir(to).is_ok_and(|mut found| found.next().is_some());
    flags & libc::RENAME_NOREPLACE != 0 || !is_folder(from) || !is_folder(to) || in_use()
}

/// Read the memory of a process. `Ok(0)`: nothing is there, so the call it is
/// making will fail.
fn read_memory(pid: u32, at: u64, out: &mut [u8]) -> io::Result<usize> {
    match File::open(format!("/proc/{pid}/mem"))?.read_at(out, at) {
        Err(e) if e.raw_os_error() == Some(libc::EIO) => Ok(0),
        other => other,
    }
}

/// A text argument, without its final zero byte.
fn read_text(pid: u32, mut at: u64) -> io::Result<Option<Vec<u8>>> {
    const PAGE: u64 = 4096;
    let mut text = Vec::new();
    while text.len() < libc::PATH_MAX as usize {
        // Up to the end of the page: the next one may not exist.
        let mut chunk = vec![0u8; (PAGE - at % PAGE) as usize];
        let n = read_memory(pid, at, &mut chunk)?;
        if n == 0 {
            return Ok(None);
        }
        chunk.truncate(n);
        if let Some(end) = chunk.iter().position(|b| *b == 0) {
            chunk.truncate(end);
            text.append(&mut chunk);
            return Ok(Some(text));
        }
        text.append(&mut chunk);
        at += n as u64;
    }
    Ok(None) // longer than any path may be
}

/// The flags of an `openat2` call: the first field of its structure.
fn read_flags(pid: u32, at: u64) -> io::Result<Option<u64>> {
    let mut flags = [0u8; 8];
    let n = read_memory(pid, at, &mut flags)?;
    Ok((n == flags.len()).then(|| u64::from_ne_bytes(flags)))
}

/// Paths that mean something else to every process.
fn of_process(pid: u32, path: PathBuf) -> PathBuf {
    let own = |rest: &Path| Path::new(&format!("/proc/{pid}")).join(rest);
    for (name, fd) in [("/dev/stdin", "fd/0"), ("/dev/stdout", "fd/1"), ("/dev/stderr", "fd/2")] {
        if path == Path::new(name) {
            return own(Path::new(fd));
        }
    }
    for (prefix, below) in [("/proc/self", ""), ("/proc/thread-self", ""), ("/dev/fd", "fd")] {
        if let Ok(rest) = path.strip_prefix(prefix) {
            return own(&Path::new(below).join(rest));
        }
    }
    path
}

/// Where `path` really is.
fn real(path: &Path, follow: bool) -> PathBuf {
    let mut path = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        if follow && let Ok(real) = std::fs::canonicalize(&path) {
            return real;
        }
        let folder = path.parent().and_then(|f| std::fs::canonicalize(f).ok());
        let (Some(folder), Some(name)) = (folder, path.file_name()) else {
            return path;
        };
        let here = folder.join(name);
        // A link to a file that is not there yet: writing creates that file.
        match std::fs::read_link(&here) {
            Ok(target) if follow => path = folder.join(target),
            _ => return here,
        }
    }
    path
}
