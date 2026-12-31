//! Writes the host performs itself (editor saves, review reverts).
//!
//! A turn's end scan sees every change in the tree, including ones the user
//! made in the editor while the agent ran and reverts applied by another
//! conversation's review. The host records those writes here, and a change
//! whose post-turn content matches a host write made during the turn is not
//! attributed to the agent.
//!
//! A file that the host only gave another name can hold what the agent made of
//! it. So the ledger knows the names that a file had, and compares what it
//! holds with what it held before the turn ([`HostWriteLedger::explains`]).
//!
//! The entries name each file by where it really is, whatever links led the
//! host there; [`super::walk::Places`] says where the file of a review is.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::store::hash_bytes;
use super::{RACY_WINDOW_NS, now_ns};
use crate::write_claims::real_path;

/// How long an entry stays relevant. Turns longer than this lose attribution
/// for older host writes, which only means the change shows up in review.
const LEDGER_TTL_NS: i64 = 6 * 60 * 60 * 1_000_000_000;

#[derive(Debug, Clone)]
struct Entry {
    key: String,
    /// Content hash written; `None` = the host deleted the file.
    sha256: Option<String>,
    at_ns: i64,
    how: How,
}

/// How the path came to hold what it holds.
#[derive(Debug, Clone)]
enum How {
    Written,
    /// A file was moved here.
    MovedHere {
        /// The names it had, the oldest first, and when it lost each.
        names: Vec<(PathBuf, i64)>,
        /// It holds what the host wrote there.
        written: bool,
        /// Since when it holds what it does, if that is known.
        since_ns: Option<i64>,
    },
    /// The file that was here has this name now.
    MovedTo(PathBuf),
    /// Nothing was here when the host was about to write.
    WasGone,
}

#[derive(Debug, Default)]
pub struct HostWriteLedger {
    entries: Mutex<Vec<Entry>>,
}

impl HostWriteLedger {
    /// Record that the host wrote `content` to `path` (`None` = removed it).
    pub fn record(&self, path: &Path, content: Option<&[u8]>) {
        self.record_name(&real_path(path), content.map(hash_bytes));
    }

    /// Record that the host left `sha256` under the name `name`, in which no
    /// link is followed.
    pub(super) fn record_name(&self, name: &Path, sha256: Option<String>) {
        self.push(vec![Entry { key: path_key(name), sha256, at_ns: now_ns(), how: How::Written }]);
    }

    /// Record that nothing has the name `name`, in which no link is followed:
    /// the host is about to write there.
    pub(super) fn record_gone(&self, name: &Path) {
        let gone = Entry { key: path_key(name), sha256: None, at_ns: now_ns(), how: How::WasGone };
        self.push(vec![gone]);
    }

    /// Record that the host gave the file `from`, which holds `sha256`, the
    /// name `to`. `changed_ns`: when that file had last changed.
    pub(super) fn record_move(
        &self,
        from: &Path,
        to: &Path,
        sha256: Option<String>,
        changed_ns: Option<i64>,
    ) {
        let (from, to) = (&*real_path(from), &*real_path(to));
        let latest = self.latest(&path_key(from), i64::MIN);
        let is_as_left = latest.as_ref().is_some_and(|e| e.sha256 == sha256);
        let (mut names, written, since_ns) = match latest.map(|e| e.how) {
            Some(How::Written) => (Vec::new(), is_as_left, changed_ns),
            // A new name is a change of the file, too.
            Some(How::MovedHere { names, written, since_ns }) => {
                (names, written && is_as_left, if is_as_left { since_ns } else { changed_ns })
            }
            _ => (Vec::new(), false, changed_ns),
        };
        let at_ns = now_ns();
        names.push((from.to_path_buf(), at_ns));
        let how = How::MovedHere { names, written, since_ns };
        let gone = How::MovedTo(to.to_path_buf());
        self.push(vec![
            Entry { key: path_key(from), sha256: None, at_ns, how: gone },
            Entry { key: path_key(to), sha256, at_ns, how },
        ]);
    }

    fn push(&self, new: Vec<Entry>) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let cutoff = now_ns() - LEDGER_TTL_NS;
        entries.retain(|e| e.at_ns >= cutoff);
        entries.extend(new);
    }

    /// What the host did to the path at or after `since_ns`, in order.
    fn since(&self, key: &str, since_ns: i64) -> Vec<Entry> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.iter().filter(|e| e.key == key && e.at_ns >= since_ns).cloned().collect()
    }

    /// The last thing the host did to the path at or after `since_ns`.
    fn latest(&self, key: &str, since_ns: i64) -> Option<Entry> {
        let did = |e: &Entry| !matches!(e.how, How::WasGone);
        self.since(key, since_ns).into_iter().rev().find(did)
    }

    /// Did the host itself leave `path` holding `sha256` at or after `since_ns`?
    pub fn attributes(&self, path: &Path, sha256: Option<&str>, since_ns: i64) -> bool {
        self.left(&real_path(path), sha256, since_ns)
    }

    /// [`Self::attributes`] for the file that really is, or was, at `name`.
    pub(super) fn left(&self, name: &Path, sha256: Option<&str>, since_ns: i64) -> bool {
        // The *latest* host write to the path decides: an older matching write
        // followed by a different one does not explain the current bytes.
        self.latest(&path_key(name), since_ns).is_some_and(|e| e.sha256.as_deref() == sha256)
    }

    /// Is all that has become of `start` since `since_ns` the host's own doing?
    /// `before` and `now` tell the hash of what a path held then and holds now.
    /// Every path is where the file really is or was.
    ///
    /// A file with a new name must hold what it did under the one it had then,
    /// or what the host itself has written there. A name that its file has left
    /// is told by what became of the file: a reject of the change under the new
    /// name needs the old one with it. And when a name was free because an
    /// agent had removed what was there, that is not the host's doing
    /// ([`Self::has_its_file`]).
    pub(super) fn explains(
        &self,
        start: &Path,
        since_ns: i64,
        before: impl Fn(&Path) -> Option<String>,
        now: impl Fn(&Path) -> Option<String>,
    ) -> bool {
        let latest = self.latest(&path_key(start), since_ns);
        latest.is_some_and(|e| e.is_the_hosts(start, since_ns, &before, &now))
            && self.has_its_file(start, since_ns, &before, &now)
    }

    /// Whether the file that had the name `start` at `since_ns` still had it
    /// each time the host wrote there or gave the name to another file, unless
    /// the host itself had taken it away. When it has another name by now, it
    /// must hold what the host left in it, and that name must have been free
    /// for it in the same way.
    pub(super) fn has_its_file(
        &self,
        start: &Path,
        since_ns: i64,
        before: impl Fn(&Path) -> Option<String>,
        now: impl Fn(&Path) -> Option<String>,
    ) -> bool {
        let mut seen: Vec<PathBuf> = Vec::new();
        let mut name = start.to_path_buf();
        while before(&name).is_some() {
            let (to, last) = match self.fate(&name, since_ns) {
                Fate::Removed => return true,
                Fate::Taken => return false,
                Fate::Has(to, last) => (to, last),
            };
            if to == name {
                return true;
            }
            if !last.is_the_hosts(&to, since_ns, &before, &now) {
                return false;
            }
            seen.push(std::mem::replace(&mut name, to));
            if seen.contains(&name) {
                return true;
            }
        }
        true
    }

    /// What has become of the file that had the name `name` at `since_ns`, as
    /// far as the host can tell.
    fn fate(&self, name: &Path, since_ns: i64) -> Fate {
        let (mut name, mut since) = (name.to_path_buf(), since_ns);
        let mut last = Entry {
            key: path_key(&name),
            sha256: None,
            at_ns: since_ns,
            how: How::WasGone,
        };
        // Each step leads to a later entry.
        'names: loop {
            let mut entries = self.since(&path_key(&name), since).into_iter().peekable();
            if since > since_ns
                && let Some(came) = entries.next_if(|e| matches!(e.how, How::MovedHere { .. }))
            {
                last = came;
            }
            for e in entries {
                match e.how {
                    How::Written if e.sha256.is_none() => return Fate::Removed,
                    How::Written => last = e,
                    How::MovedHere { .. } | How::WasGone => return Fate::Taken,
                    How::MovedTo(to) => {
                        (name, since) = (to, e.at_ns);
                        continue 'names;
                    }
                }
            }
            return Fate::Has(name, last);
        }
    }
}

impl Entry {
    /// Is what `name` holds now all the host's doing? This is the last thing
    /// the host did there. See [`HostWriteLedger::explains`] for the others.
    fn is_the_hosts(
        &self,
        name: &Path,
        since_ns: i64,
        before: impl Fn(&Path) -> Option<String>,
        now: impl Fn(&Path) -> Option<String>,
    ) -> bool {
        let as_before = |names: &[(PathBuf, i64)], held_since: Option<i64>| {
            // The name that the file had at `since_ns`.
            let first = names.iter().find(|(_, left_ns)| *left_ns >= since_ns);
            match first.map(|(first, _)| before(first)) {
                Some(Some(held)) => self.sha256.as_ref() == Some(&held),
                // It was where nobody looked.
                Some(None) => held_since.is_some_and(|at| at < since_ns - RACY_WINDOW_NS),
                None => false,
            }
        };
        now(name) == self.sha256
            && match &self.how {
                How::Written | How::MovedTo(_) => true,
                How::MovedHere { names, written, since_ns } => {
                    *written || as_before(names, *since_ns)
                }
                How::WasGone => false,
            }
    }
}

/// See [`HostWriteLedger::fate`].
enum Fate {
    /// Somebody else has removed it or given it another name.
    Taken,
    /// The host has removed it.
    Removed,
    /// It has this name, and that is the last thing the host did to it.
    Has(PathBuf, Entry),
}

/// Normalized comparison key: `/` separators, case-folded on Windows.
pub(crate) fn path_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) { s.to_lowercase() } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_write_decides() {
        let ledger = HostWriteLedger::default();
        let p = Path::new("/ws/a.txt");
        let t0 = now_ns() - 1;
        ledger.record(p, Some(b"one"));
        assert!(ledger.attributes(p, Some(&hash_bytes(b"one")), t0));
        ledger.record(p, Some(b"two"));
        assert!(!ledger.attributes(p, Some(&hash_bytes(b"one")), t0));
        assert!(ledger.attributes(p, Some(&hash_bytes(b"two")), t0));
        ledger.record(p, None);
        assert!(ledger.attributes(p, None, t0));
        assert!(!ledger.attributes(Path::new("/ws/b.txt"), None, t0));
    }
}
