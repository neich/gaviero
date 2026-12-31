//! Says while a turn runs which files another agent changes at the same time,
//! from the traces of both ([`crate::write_trace`]).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::journal::{Before, ClaimJournal, ClaimWriter, WriterKind, claim_key};
use crate::turn_capture::authors::Author;
use crate::write_trace::{self, TraceLine};

/// A file that this agent and another one have both changed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SharedWrite {
    /// The other agent's label.
    pub with: String,
    /// Relative to the workspace folder.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum By {
    Own,
    Agent(String),
    /// Never reported: users know what they save themselves.
    Editor,
}

impl By {
    fn agent(&self) -> Option<&str> {
        match self {
            By::Agent(label) => Some(label),
            By::Own | By::Editor => None,
        }
    }
}

/// Somebody was about to change a file.
struct Touch {
    at_ns: i64,
    by: By,
    /// What the file held.
    before: Before,
    /// It is a folder that got this name (`before` is `Absent`) or lost it.
    dir: bool,
}

pub struct SharedWriteWatch {
    journal: ClaimJournal,
    own: Arc<ClaimWriter>,
    /// How much of each trace has been read.
    read: HashMap<PathBuf, u64>,
    /// Files and renamed folders, by key.
    touches: HashMap<String, Vec<Touch>>,
    /// Files that this agent and another one have touched, while it is not
    /// known that both changed them.
    open: BTreeSet<String>,
    /// `(key, other agent)`
    told: HashSet<(String, String)>,
}

impl SharedWriteWatch {
    pub fn new(journal: ClaimJournal, own: Arc<ClaimWriter>) -> Self {
        Self {
            journal,
            own,
            read: HashMap::new(),
            touches: HashMap::new(),
            open: BTreeSet::new(),
            told: HashSet::new(),
        }
    }

    /// The files that this agent and another one have both changed since this
    /// writer started, each once per other agent. Blocks.
    pub fn poll(&mut self) -> Vec<SharedWrite> {
        self.read_on();
        let mut found = Vec::new();
        for key in std::mem::take(&mut self.open) {
            let touches = touches_of(&self.touches, &key);
            let changed = changed_by(&touches, &write_trace::state_now(Path::new(&key)));
            let others: BTreeSet<&str> = touches.iter().filter_map(|t| t.by.agent()).collect();
            // A touch is noted before the write it is about, so what has not
            // changed yet is looked at again.
            let mut wait = false;
            for with in others {
                let pair = (key.clone(), with.to_string());
                if self.told.contains(&pair) {
                    continue;
                }
                if changed.contains(&&By::Own) && changed.iter().any(|by| by.agent() == Some(with))
                {
                    found.push(SharedWrite {
                        with: with.to_string(),
                        path: self.relative(&key),
                    });
                    self.told.insert(pair);
                } else {
                    wait = true;
                }
            }
            if wait {
                self.open.insert(key);
            }
        }
        found.sort();
        found
    }

    /// Take in what was added to the traces since the last call.
    fn read_on(&mut self) {
        let own = self.own.info();
        let snap = self.journal.writers(own.started_ns);
        let mut touched = BTreeSet::new();
        for w in &snap.writers {
            let by = match (snap.owner(own, &w.info), w.info.kind) {
                (Author::Own, _) => By::Own,
                (Author::Other(_), WriterKind::Host) => By::Editor,
                (Author::Other(label), _) => By::Agent(label),
            };
            let trace = self.journal.trace_of(&w.info.id);
            let lines = added_lines(&trace, self.read.entry(trace.clone()).or_default());
            for line in lines {
                let TraceLine::Touch { key, before, dir, at_ns, .. } = line else {
                    continue;
                };
                if at_ns < own.started_ns {
                    continue;
                }
                let touch = Touch { at_ns, by: by.clone(), before, dir };
                self.touches.entry(key.clone()).or_default().push(touch);
                if dir {
                    let below = |file: &&String| Path::new(file).starts_with(&key);
                    touched.extend(self.touches.keys().filter(below).cloned());
                } else {
                    touched.insert(key);
                }
            }
        }
        for key in touched {
            let touches = touches_of(&self.touches, &key);
            let both = touches.iter().any(|t| t.by == By::Own)
                && touches.iter().any(|t| t.by.agent().is_some())
                && touches.iter().any(|t| !t.dir);
            if both {
                self.open.insert(key);
            }
        }
    }

    fn relative(&self, key: &str) -> String {
        let below = |root: &PathBuf| {
            let root = claim_key(root);
            Some(key.strip_prefix(&root)?.strip_prefix('/')?.to_string())
        };
        let roots = &self.own.info().roots;
        roots.iter().find_map(below).unwrap_or_else(|| key.to_string())
    }
}

/// Everyone who touched the file, or a folder it is in, in order.
fn touches_of<'a>(touches: &'a HashMap<String, Vec<Touch>>, key: &str) -> Vec<&'a Touch> {
    let names = Path::new(key).ancestors().filter_map(Path::to_str);
    let mut found: Vec<&Touch> = names
        .flat_map(|name| {
            let touches = touches.get(name).into_iter().flatten();
            touches.filter(move |t| t.dir || name == key)
        })
        .collect();
    found.sort_by_key(|t| t.at_ns);
    found
}

/// Who really changed the file: what the next one found (`now` for the last
/// one) is not what they found.
fn changed_by<'a>(touches: &[&'a Touch], now: &Before) -> Vec<&'a By> {
    let mut changed = Vec::new();
    let mut after = now;
    for t in touches.iter().rev() {
        let did = match &t.before {
            // The file went with its folder.
            Before::Unknown if t.dir => *after == Before::Absent,
            Before::Unknown => true,
            before => before != after,
        };
        if did {
            changed.push(&t.by);
        }
        if !t.dir {
            after = &t.before;
        }
    }
    changed
}

/// The lines of `path` after its first `read` bytes, without one that is only
/// half there.
fn added_lines(path: &Path, read: &mut u64) -> Vec<TraceLine> {
    let mut new = Vec::new();
    let got = std::fs::File::open(path).and_then(|mut file| {
        file.seek(SeekFrom::Start(*read))?;
        file.read_to_end(&mut new)
    });
    let Some(end) = new.iter().rposition(|b| *b == b'\n').filter(|_| got.is_ok()) else {
        return Vec::new();
    };
    *read += end as u64 + 1;
    new[..end]
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect()
}
