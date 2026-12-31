//! What gaviero itself changes in the workspace for the user: in the file
//! tree, in the git panel, with the undo of a SWARM run.
//!
//! No trace sees these changes, so they are noted here: what a file held
//! before ([`TurnCapture::host_write_begins`]), and that it was gaviero
//! ([`TurnCapture::record_host_write`]). A turn's review then leaves them out,
//! and follows a file that got another name.
//!
//! The walk does not follow links, but the user's change can go through one,
//! and git makes and removes them: a file is then gone for the review although
//! its name still opens another one. So [`TurnCapture::host_change`] compares
//! what the walk finds under each name that a file has ([`names_of`]).

use std::io;
use std::path::{Path, PathBuf};

use super::TurnCapture;
use super::store::hash_file;
use super::walk::files_in;
use crate::util::fs::canonicalize_simplified;
use crate::write_claims::Before;
use crate::write_trace::state_now;

/// A folder can hold any number of files, and this runs while the user waits.
/// Past this many, only the folder itself is noted: who changed the files is
/// then known, but not what they held.
const MAX_FILES: usize = 1000;

impl TurnCapture {
    /// Run `change`, which must call the function it gets for every file it
    /// is about to change. A file it leaves as it was does not count.
    pub fn host_change<T>(&self, change: impl FnOnce(&mut dyn FnMut(&Path)) -> T) -> T {
        let mut begun: Vec<(PathBuf, Before)> = Vec::new();
        let writer = self.host_writer.get();
        let result = change(&mut |path| {
            for name in names_of(path) {
                if let Some(w) = writer {
                    w.record_name_before(&name);
                }
                let before = found_at(&name);
                if before == Before::Absent {
                    self.ledger.record_gone(&name);
                }
                begun.push((name, before));
            }
        });
        for (name, before) in begun {
            let now = found_at(&name);
            if before == Before::Unknown || now != before {
                let sha256 = hash_of(&name, now);
                self.ledger.record_name(&name, sha256.clone());
                if let Some(w) = writer {
                    w.record_name(&name, sha256);
                }
            }
        }
        result
    }

    /// Give the file or folder `from` the name `to`. `AlreadyExists` when
    /// something has that name: nothing is ever replaced.
    pub fn host_rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let taken = || {
            let message = format!("{} exists already", to.display());
            io::Error::new(io::ErrorKind::AlreadyExists, message)
        };
        let folder = std::fs::symlink_metadata(from)?.is_dir();
        if is_taken(from, to) {
            return Err(taken());
        }
        let moved: Vec<(PathBuf, PathBuf)> = if folder {
            let new_name = |file: &PathBuf| Some(to.join(file.strip_prefix(from).ok()?));
            files_in(from, MAX_FILES).into_iter().filter_map(|f| Some((new_name(&f)?, f))).collect()
        } else {
            vec![(to.to_path_buf(), from.to_path_buf())]
        };
        // The rename itself counts as a change of the file.
        let changed_ns: Vec<Option<i64>> =
            moved.iter().map(|(_, file)| super::changed_at_ns(file)).collect();
        let rename = || rename_to_free_name(from, to);
        let renamed = match self.host_writer.get() {
            Some(w) => w.record_move(from, to, rename),
            None => rename(),
        };
        renamed.map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => taken(),
            _ => e,
        })?;
        for ((now, before), changed_ns) in moved.into_iter().zip(changed_ns) {
            // No claim: it would say that gaviero made what is in the file.
            let sha256 = hash_of(&now, state_now(&now));
            self.ledger.record_move(&before, &now, sha256, changed_ns);
        }
        Ok(())
    }

    /// Remove the file or folder `path`.
    pub fn host_remove(&self, path: &Path) -> io::Result<()> {
        if !std::fs::symlink_metadata(path)?.is_dir() {
            return self.host_change(|about_to_change| {
                about_to_change(path);
                std::fs::remove_file(path)
            });
        }
        let files = files_in(path, MAX_FILES);
        if files.len() == MAX_FILES {
            // The note on the folder counts for each file that ever was in it,
            // also for one that somebody else had removed before.
            self.host_write_begins(path);
        }
        self.host_change(|about_to_change| {
            files.iter().for_each(|file| about_to_change(file));
            std::fs::remove_dir_all(path)
        })
    }

    /// [`Self::record_host_write`] with what the file holds now.
    pub fn record_host_state(&self, path: &Path) {
        self.record_host_write(path, std::fs::read(path).ok().as_deref());
    }
}

/// The names of the file `path`, one for each link on the way that may be
/// followed or not. Which one a review uses depends on where the workspace
/// folder begins.
fn names_of(path: &Path) -> Vec<PathBuf> {
    let mut names: Vec<PathBuf> = Vec::new();
    for folder in path.ancestors().skip(1) {
        let Ok(real) = canonicalize_simplified(folder) else { continue };
        let Ok(rest) = path.strip_prefix(folder) else { continue };
        let name = real.join(rest);
        // Without a link in it, no folder above has one either.
        let done = names.is_empty() && name == path;
        if !names.contains(&name) {
            names.push(name);
        }
        if done {
            break;
        }
    }
    names
}

/// What the walk finds under `name`: nothing where a link leads to.
fn found_at(name: &Path) -> Before {
    match name.parent().map(canonicalize_simplified) {
        Some(Ok(real)) if Some(&*real) != name.parent() => Before::Absent,
        _ => state_now(name),
    }
}

/// [`found_at`], for the ledger: the hash also of a file too large to keep.
pub(super) fn hash_at(name: &Path) -> Option<String> {
    hash_of(name, found_at(name))
}

fn hash_of(name: &Path, found: Before) -> Option<String> {
    match found {
        Before::Hash(hash) => Some(hash),
        Before::Absent => None,
        Before::Unknown => hash_file(name).ok(),
    }
}

/// Something else than `from` has the name `to`.
fn is_taken(from: &Path, to: &Path) -> bool {
    to.symlink_metadata().is_ok() && !is_same_entry(from, to)
}

/// Rename `from`, which fails with `AlreadyExists` when `to` is taken. Linux
/// does that in one step; elsewhere a file made right in between is replaced.
fn rename_to_free_name(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
        let (from, to) = (c_path(from)?, c_path(to)?);
        // SAFETY: both strings end with a zero and live until the call is done.
        let result = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        // Not every file system knows how to do that.
        if !matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) {
            return Err(e);
        }
    }
    if is_taken(from, to) {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    std::fs::rename(from, to)
}

/// `to` is another way to write `from`, where names differ only in their
/// letters' case for the user and not for the file system.
fn is_same_entry(from: &Path, to: &Path) -> bool {
    let canonical = |path| std::fs::canonicalize(path).ok();
    cfg!(any(windows, target_os = "macos"))
        && canonical(from).is_some_and(|path| Some(path) == canonical(to))
}
