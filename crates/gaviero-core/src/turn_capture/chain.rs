//! Whose change is it? Decided from the write traces of everyone who was at
//! work ([`crate::write_trace`]). Only a turn whose own trace is complete can
//! ask: a file that its trace does not name was not changed by its agent.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Instant;

use super::authors::{Author, Weave};
use super::changeset::{AuthorStep, BlobRef, FileChange};
use super::store::BlobStore;
use super::versions::{Content, Kept, Step, Versions, lines, says_something};
use super::walk::mtime_ns;
use super::MAX_BLOB_BYTES;
use crate::write_claims::{Before, JournalSnapshot, WriterInfo, WriterKind};
use crate::write_trace::TraceLine;

/// Who changed a file that nobody with a trace touched.
pub const OUTSIDE: &str = "a program outside gaviero";

/// A file with more versions than this is shared as a whole.
const MAX_STEPS: usize = 64;

/// The same when it changed hands more often than this, whatever is left.
const MAX_RUNS: usize = 1024;

/// A file with more files in its past than this is shared as a whole.
/// [`Chains::past`] calls itself for each of them, on a thread's 2 MiB stack.
const MAX_LIVES: usize = 256;

/// More texts than this are not read to find out which file came out of a
/// folder that the review does not list ([`Chains::who_came`]). One that was
/// not changed there is found without reading.
const MAX_COMPARISONS: usize = 1000;

/// With more names than this to look at, the time counts as over
/// ([`Chains::is_late`]): before it is, they would fill the memory.
const MAX_NAMES: usize = 300_000;

/// The time that a file was written can be this much behind the clock of the
/// traces.
const FILE_CLOCK_NS: i64 = 10_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Traced {
    /// Only the turn's agent changed it.
    Own,
    /// The turn's agent has no part in the file as it is now.
    Foreign(String),
    Shared {
        /// Sorted, each once.
        with: Vec<String>,
        /// Empty when the versions are not all known.
        steps: Vec<AuthorStep>,
    },
}

/// Somebody was about to change a file.
#[derive(Clone, Copy)]
struct Touch<'a> {
    /// Its own in [`Chains`].
    id: usize,
    at_ns: i64,
    /// Index into [`Chains::authors`].
    by: usize,
    /// What the file held; `None` = not known.
    before: Option<Content<'a>>,
    /// It was a folder above the file that got or lost its name.
    dir: bool,
    /// The file went on under another name.
    moves_on: bool,
    /// It gave the name to a file that was there before the turn.
    moved_here: bool,
    /// It made the file where there was none. That goes on from an earlier
    /// one, whose last text is `before`.
    goes_on: bool,
}

impl Touch<'_> {
    /// One that does not say what it found.
    fn unknown(id: usize, at_ns: i64, by: usize) -> Self {
        let (before, moves_on, moved_here, goes_on) = (None, false, false, false);
        Self { id, at_ns, by, before, dir: false, moves_on, moved_here, goes_on }
    }

    /// A folder above the file lost its name, and it is not known whether the file
    /// was still in there.
    fn says_nothing(&self) -> bool {
        self.dir && self.before.is_none()
    }
}

/// A touch that left something else than it found.
struct Change<'a> {
    at_ns: i64,
    /// Index into [`Chains::authors`].
    by: usize,
    found: Content<'a>,
    left: Content<'a>,
}

/// A file or a folder got another name.
struct Move<'a> {
    at_ns: i64,
    /// The key it had, until `left_ns`.
    from: &'a str,
    left_ns: i64,
    /// What the file held, where that is known.
    held: Content<'a>,
    /// The trace has a line of its own for `from`.
    has_line: bool,
    /// The file says itself that it was made in the turn, or that it was not
    /// ([`crate::write_trace::made_ns`]). `None`: nothing says that.
    is_new: Option<bool>,
    /// It is a folder.
    dir: bool,
    /// The name it had between `left_ns` and `at_ns`, in a folder that the
    /// review does not list ([`Chains::with_hidden_moves`]).
    hidden: Option<String>,
}

impl<'a> Move<'a> {
    /// Of the file `from`, through a folder that the review does not list. What
    /// the file says of its age there is of the last version.
    fn joined(
        at_ns: i64,
        from: &'a str,
        left_ns: i64,
        held: Content<'a>,
        hidden: Option<String>,
    ) -> Self {
        Self { at_ns, from, left_ns, held, has_line: true, is_new: None, dir: false, hidden }
    }
}

/// A file or a folder lost its name to another one, whatever had that.
struct Departure<'a> {
    left_ns: i64,
    /// The key it has since `at_ns`.
    to: &'a str,
    at_ns: i64,
    /// Who took it out of a folder that the review does not list: the trace has
    /// no line of its own for the old name then.
    taken: Option<Touch<'a>>,
    /// See [`Move::hidden`].
    hidden: Option<String>,
}

/// A file from where it came up to where it is asked for, under all its names.
struct Life<'a> {
    /// Everyone who touched it, each finding what the one before left.
    touches: Vec<Touch<'a>>,
    /// The first of them made it. Otherwise it was there all along.
    made: bool,
    /// The name it came up with.
    name: String,
    /// Each other name, with the touch that first gave it that name. It is by
    /// who did so since the file last had the name it came up with.
    names: Vec<(String, Touch<'a>)>,
    /// What it held at some time, the oldest first.
    texts: Vec<&'a str>,
}

/// The version that a file goes on from which was made in the turn.
struct Older<'a> {
    /// A name that both had.
    name: String,
    /// Everyone who touched it, without who took it away.
    touches: Vec<Touch<'a>>,
    /// What it held last.
    text: &'a str,
    /// Who took it away.
    last: Touch<'a>,
    /// The first of its versions is from before the turn.
    is_old: bool,
}

/// A file had this name from the first time on, until the second one.
type Stay = (String, i64, i64);

/// A name right after a time.
type Place = (String, i64);

/// How a file from before the turn lost the name it had then.
struct Story<'a> {
    /// Everyone who touched it, to the one who gave it the name it has now, or
    /// who removed it or put another file in its place.
    touches: Vec<Touch<'a>>,
    /// The name it has now; `None` = there is no such file anymore.
    name: Option<String>,
    /// Who can have moved it out of the workspace, see [`Chains::exits`].
    exits: Vec<Touch<'a>>,
}

/// What has the name that a file had before the turn which is not there anymore.
#[derive(Clone, Copy, PartialEq, Eq)]
enum There {
    /// The next version of it.
    Next,
    /// The same, but somebody else removed the first one, under another name: it
    /// was the backup of an edit (`sed -i.bak`), or the edit left things out
    /// that were only there.
    Edited,
    Another,
}

/// What became of a file that got another name.
struct Followed<'a> {
    /// Everyone who touched it, to the one who removed it.
    touches: Vec<Touch<'a>>,
    /// The name it has now, if it is not gone.
    name: Option<String>,
    /// How many of `touches` came before it got that name.
    named: usize,
}

/// The name that a file had before the turn.
#[derive(Clone)]
struct FirstName {
    name: String,
    /// The review lists that name, so a trace names whoever made the file there.
    is_listed: bool,
    /// It was there before the turn: it said so itself when it got another name
    /// ([`Move::is_new`]).
    was_there: bool,
    /// A new file has taken its place since then (`sed -i`), or can have done so
    /// in a folder that the review does not list.
    again: bool,
}

/// A file that went away from the name `key`, and no trace says where to: it was
/// removed, or it went into a folder that the review does not list. When a
/// folder above it went away as well, nothing says which touch took the file
/// with it: then there is one of these for each that can have done it.
struct Vanished<'a> {
    key: &'a str,
    /// The same for all that are about one file.
    file: usize,
    left_ns: i64,
    /// Those of the touch.
    id: usize,
    by: usize,
    /// What it held then, if that is known.
    held: Content<'a>,
    /// The last text that is known of it.
    last: Content<'a>,
    /// The end of `key` that it has below the folder that went away with it.
    /// Empty when it went by itself.
    below: &'a str,
    /// `key` itself is in a folder that the review does not list. Whoever took
    /// the file away from there left no word.
    is_hidden: bool,
}

/// All that vanished.
#[derive(Default)]
struct AllVanished<'a> {
    /// The one that left first comes first.
    files: Vec<Vanished<'a>>,
    /// Indexes into `files`, by the key that each had before the turn.
    by_first: HashMap<String, Vec<usize>>,
    /// The same by [`Vanished::held`].
    by_text: HashMap<&'a str, Vec<usize>>,
    /// The [`Vanished::file`] of each that came out of such a folder again.
    back: HashSet<usize>,
}

/// The file `from`, in a folder that the review does not list, got the name `to`,
/// by itself or in a folder.
struct CameOut<'a> {
    to: &'a str,
    from: String,
    left_ns: i64,
    at_ns: i64,
    /// The [`Touch::id`] of the file in whose place it was put.
    over: Option<usize>,
    /// What the file held that a trace puts there. It can have been replaced.
    known: Content<'a>,
}

/// A name that a file which differs from the turn's baseline has or had.
pub(super) struct Name {
    pub key: String,
    /// What the file with that name held before the turn. `None`: there was no
    /// such file, or it is the same now.
    pub before: Option<Before>,
    /// What it holds now, see [`Chains::now`].
    pub now: Before,
}

/// Which file of the turn's baseline one is that is there now.
pub(super) enum First {
    /// The one with this key.
    Listed(String),
    /// It is older than the turn, and was where the review does not look.
    Unlisted,
}

/// What [`Chains::past`] has found so far.
struct Search<'a> {
    /// By name, and the last touch that counts.
    known: HashMap<(String, i64), Vec<Touch<'a>>>,
    /// How many more lives to look at.
    left: usize,
}

type Touches<'a> = HashMap<&'a str, Vec<Touch<'a>>>;

/// The traces of one turn's window, by file.
pub(super) struct Chains<'a> {
    snap: &'a JournalSnapshot,
    /// Where the turn keeps contents.
    store: &'a BlobStore,
    /// Who each writer of `snap` is for the turn.
    authors: Vec<Author>,
    /// The turn that each writer worked for, if it is another agent's.
    turns: Vec<Option<&'a WriterInfo>>,
    files: Touches<'a>,
    /// Renamed folders, under both names. They stand for every file in them.
    folders: Touches<'a>,
    /// What the review did not list when it was written.
    ignored: Touches<'a>,
    /// To a name that nothing had. By that name.
    moves: HashMap<&'a str, Vec<Move<'a>>>,
    /// Files that took the place of another one. By the [`Touch::id`] of that.
    moves_over: HashMap<usize, Move<'a>>,
    /// By the old name.
    departures: HashMap<&'a str, Vec<Departure<'a>>>,
    /// When a file or folder lost a name and got another one that is known.
    went_on: HashSet<i64>,
    /// What everyone says that they left in a file, and when.
    claims: HashMap<&'a str, Vec<(i64, Content<'a>)>>,
    started_ns: i64,
    scan_ns: i64,
    /// What a file holds at the end of the turn; `Absent` when the review does
    /// not list it.
    now: &'a dyn Fn(&str) -> Before,
    /// Which one of the baseline a file is, if the file itself says that.
    first: &'a dyn Fn(&str) -> Option<First>,
    /// See [`Self::names`].
    names: &'a [Name],
    /// What [`Self::first_version`] has found, by its first two arguments.
    first_versions: RefCell<HashMap<(String, i64), Option<FirstName>>>,
    /// What [`Self::had_nothing`] has found.
    nothing: RefCell<HashMap<Place, bool>>,
    /// See [`Self::is_late`].
    until: Option<Instant>,
    late: Cell<bool>,
}

impl<'a> Chains<'a> {
    /// `snap` starts at `started_ns`; at `scan_ns` the turn began to read what
    /// is in its files `now`.
    pub fn new(
        snap: &'a JournalSnapshot,
        store: &'a BlobStore,
        own: &WriterInfo,
        started_ns: i64,
        scan_ns: i64,
        now: &'a dyn Fn(&str) -> Before,
    ) -> Self {
        let author = |w: &WriterInfo| match snap.other_starter(own, w) {
            None => Author::Own,
            Some(top) if top.ended_ns.is_some_and(|e| e < started_ns) => {
                Author::Other(format!("a process {} left running", top.label))
            }
            Some(top) => Author::Other(top.label.clone()),
        };
        // What the user does in the editor is in no review at all.
        let turn = |w: &'a WriterInfo| {
            snap.other_starter(own, w).filter(|top| top.kind != WriterKind::Host)
        };
        let mut chains = Self {
            snap,
            store,
            authors: snap.writers.iter().map(|w| author(&w.info)).collect(),
            turns: snap.writers.iter().map(|w| turn(&w.info)).collect(),
            files: HashMap::new(),
            folders: HashMap::new(),
            ignored: HashMap::new(),
            moves: HashMap::new(),
            moves_over: HashMap::new(),
            departures: HashMap::new(),
            went_on: HashSet::new(),
            claims: HashMap::new(),
            started_ns,
            scan_ns,
            now,
            first: &|_| None,
            names: &[],
            first_versions: RefCell::default(),
            nothing: RefCell::default(),
            until: None,
            late: Cell::new(false),
        };
        let mut id = 0;
        for (by, w) in snap.writers.iter().enumerate() {
            let mut first_touch: HashMap<&str, i64> = HashMap::new();
            let mut previous: Option<(&str, i64, Option<Content>)> = None;
            for line in &w.trace {
                id += 1;
                match line {
                    TraceLine::Touch { key, before, dir, from, made_ns, at_ns, .. } => {
                        let (key, at_ns) = (key.as_str(), *at_ns);
                        let before = match before {
                            Before::Unknown => None,
                            Before::Absent => Some(None),
                            Before::Hash(h) => Some(Some(h.as_str())),
                        };
                        if let Some(from) = from {
                            let left = previous.filter(|(key, ..)| key == from);
                            let left_file = chains.files.get_mut(from.as_str());
                            if let Some(touch) = left_file.and_then(|touches| touches.last_mut())
                                && left.is_some_and(|(_, left_ns, _)| left_ns == touch.at_ns)
                            {
                                touch.moves_on = true;
                            }
                            let taken = left.is_none().then(|| Touch::unknown(id, at_ns, by));
                            id += 1;
                            let (left_ns, held) = left.map_or((at_ns, None), |l| (l.1, l.2));
                            let left = Departure { left_ns, to: key, at_ns, taken, hidden: None };
                            chains.departures.entry(from.as_str()).or_default().push(left);
                            chains.went_on.insert(left_ns);
                            let moved = Move {
                                at_ns,
                                from,
                                left_ns,
                                held: held.flatten(),
                                has_line: taken.is_none(),
                                // The clock of a local file system is never
                                // ahead: an old file does not count as new.
                                is_new: made_ns.map(|made| made >= started_ns),
                                dir: *dir,
                                hidden: None,
                            };
                            if before == Some(None) {
                                chains.moves.entry(key).or_default().push(moved);
                            } else if !dir {
                                chains.moves_over.insert(id, moved);
                            }
                        }
                        // One that came there has not left yet.
                        previous = from.is_none().then_some((key, at_ns, before));
                        let touches = if *dir {
                            &mut chains.folders
                        } else {
                            let first = first_touch.entry(key).or_insert(at_ns);
                            *first = (*first).min(at_ns);
                            &mut chains.files
                        };
                        let touch = Touch { before, dir: *dir, ..Touch::unknown(id, at_ns, by) };
                        touches.entry(key).or_default().push(touch);
                    }
                    TraceLine::Ignored { key, at_ns } => {
                        let touch = Touch::unknown(id, *at_ns, by);
                        chains.ignored.entry(key).or_default().push(touch);
                    }
                    TraceLine::End => {}
                }
            }
            // A claim follows the write it is about. One whose write the
            // trace does not have comes from a writer without a trace.
            for c in &w.claims {
                id += 1;
                let key = c.key.as_str();
                chains.claims.entry(key).or_default().push((c.at_ns, c.after.as_deref()));
                if first_touch.get(key).is_none_or(|first| *first > c.at_ns) {
                    let touch = Touch::unknown(id, c.at_ns, by);
                    chains.files.entry(key).or_default().push(touch);
                }
            }
        }
        chains.claims.values_mut().for_each(|claims| claims.sort_by_key(|(at_ns, _)| *at_ns));
        chains
    }

    /// Give up at that time.
    pub fn until(mut self, until: Instant) -> Self {
        self.until = Some(until);
        self
    }

    /// Whether the time is over. How long a search takes that asks this can
    /// double with each time that a folder gets another name. It then ends where
    /// it is, and nothing that is found counts ([`Self::gave_up`]).
    pub fn is_late(&self) -> bool {
        let late = self.late.get() || self.until.is_some_and(|until| Instant::now() >= until);
        self.late.set(late);
        late
    }

    /// A search ended because the time was over.
    pub fn gave_up(&self) -> bool {
        self.late.get()
    }

    /// Those of `touches`, the ones of a file that is gone, who can have moved a
    /// folder above it out of the workspace with the file in it: all since
    /// somebody last found it. A trace does not say whether a move failed, so
    /// the first one is not always who did it. None when somebody touched the
    /// file itself: then everyone is told already ([`fill`]).
    fn exits<'c>(&self, touches: &[Touch<'c>]) -> Vec<Touch<'c>> {
        let found = |t: &Touch| t.before.flatten().is_some();
        let since = match touches.iter().all(|t| t.dir) {
            true => touches.iter().rposition(found).map_or(0, |i| i + 1),
            false => touches.len(),
        };
        let there = touches[since..].iter().take_while(|t| t.before.is_none());
        there.filter(|t| !self.went_on.contains(&t.at_ns)).copied().collect()
    }

    /// The last thing somebody said that they left in the file `key`, from
    /// `since` on and before `until`.
    fn claimed(&self, key: &str, since: i64, until: i64) -> Option<(i64, Content<'a>)> {
        let claims = self.claims.get(key)?;
        let last = claims.partition_point(|(at_ns, _)| *at_ns < until).checked_sub(1)?;
        claims.get(last).copied().filter(|(at_ns, _)| *at_ns >= since)
    }

    /// Join the two halves of each move through a folder that the review does
    /// not list: a trace names neither the place there to which a file goes nor
    /// the file that comes out of it. `names`: see [`Self::names`]; `first`: see
    /// the field.
    pub fn with_hidden_moves(
        mut self,
        names: &'a [Name],
        first: &'a dyn Fn(&str) -> Option<First>,
    ) -> Self {
        (self.names, self.first) = (names, first);
        let came_out = self.came_out();
        if came_out.is_empty() {
            return self;
        }
        let (mut vanished, mut listed) = (self.vanished(), 0);
        // Found without the moves that come now.
        self.first_versions.get_mut().clear();
        let mut comparisons = MAX_COMPARISONS;
        for came in came_out {
            if self.is_late() {
                break;
            }
            // Each of them can change what came to a name.
            self.nothing.get_mut().clear();
            // The names that a file had before are known once the moves up to
            // then are joined.
            while let Some(v) = vanished.files.get(listed).filter(|v| v.left_ns < came.left_ns) {
                if let Some(first) = self.first_name(v.key, v.left_ns, &mut { MAX_LIVES }) {
                    vanished.by_first.entry(first.name).or_default().push(listed);
                }
                if let Some(held) = v.held {
                    vanished.by_text.entry(held).or_default().push(listed);
                }
                listed += 1;
            }
            let Some(i) = self.who_came(&came, &vanished, &mut comparisons) else { continue };
            let v = &vanished.files[i];
            vanished.back.insert(v.file);
            let (from, left_ns, held) = (v.key, v.left_ns, v.held);
            let mut touches = self.files.get_mut(from).into_iter().flatten();
            touches.find(|t| t.id == v.id).into_iter().for_each(|t| t.moves_on = true);
            if let Some(known) = came.known {
                // It took the place of the file that was there.
                let Some(name) = self.name(&came.from) else { continue };
                let (to, at_ns, id) = (name.key.as_str(), came.left_ns - 1, usize::MAX - i);
                let touch = Touch { before: Some(Some(known)), ..Touch::unknown(id, at_ns, v.by) };
                self.files.entry(to).or_default().push(touch);
                self.moves_over.insert(id, Move::joined(at_ns, from, left_ns, held, None));
                let left = Departure { left_ns, to, at_ns, taken: None, hidden: None };
                self.departures.entry(from).or_default().push(left);
                continue;
            }
            let taken = with_folders(&came.from)
                .filter_map(|name| self.departures.get(name))
                .flatten()
                .find(|left| left.at_ns == came.at_ns)
                .and_then(|left| left.taken);
            let (to, at_ns, hidden) = (came.to, came.at_ns, Some(came.from));
            let left = Departure { left_ns, to, at_ns, taken, hidden: hidden.clone() };
            let moved = Move::joined(at_ns, from, left_ns, held, hidden);
            match came.over {
                Some(id) => drop(self.moves_over.insert(id, moved)),
                // Before the one that names the hidden place.
                None => self.moves.entry(to).or_default().insert(0, moved),
            }
            self.departures.entry(from).or_default().push(left);
        }
        self.nothing.get_mut().clear();
        self
    }

    /// The names of `files` and of all that somebody touched, sorted, and those
    /// that they had before or got since with a folder above them: a trace
    /// names only the folder then. `files`: all that differ from the baseline,
    /// with what each held in that.
    pub fn names(&self, files: impl Iterator<Item = (String, Before)>) -> Vec<Name> {
        let mut found: BTreeMap<String, Option<Before>> =
            self.files.keys().map(|key| (key.to_string(), None)).collect();
        found.extend(files.map(|(key, before)| (key, Some(before))));
        let mut later: HashMap<String, i64> = HashMap::new();
        let mut open: Vec<(String, i64)> =
            found.keys().map(|key| (key.clone(), i64::MIN)).collect();
        while let Some((name, since)) = open.pop() {
            if self.has_too_many(later.len()) {
                break;
            }
            if later.get(&name).is_some_and(|known| *known <= since) {
                continue;
            }
            for folder in with_folders(&name) {
                let left = self.departures.get(folder).into_iter().flatten();
                let left = left.filter(|left| left.left_ns > since);
                let to = |to: &str| format!("{to}{}", &name[folder.len()..]);
                open.extend(left.map(|left| (to(left.to), left.at_ns)));
            }
            later.insert(name, since);
        }
        let earlier = self.names_before(found.keys().cloned().collect());
        for name in later.into_keys().chain(earlier.into_keys()) {
            found.entry(name).or_default();
        }
        let name = |(key, before): (String, _)| Name { now: (self.now)(&key), key, before };
        found.into_iter().map(name).collect()
    }

    fn name(&self, key: &str) -> Option<&'a Name> {
        let i = self.names.binary_search_by(|name| name.key.as_str().cmp(key)).ok()?;
        self.names.get(i)
    }

    /// Whether to stop looking for names, with so many found.
    fn has_too_many(&self, names: usize) -> bool {
        if names > MAX_NAMES {
            self.late.set(true);
        }
        self.is_late()
    }

    /// `keys` and every name that a file with one of them can have had before,
    /// each with the time until which it can have had it.
    fn names_before(&self, keys: Vec<String>) -> HashMap<String, i64> {
        let mut names: HashMap<String, i64> = HashMap::new();
        let mut open: Vec<(String, i64)> = keys.into_iter().map(|key| (key, i64::MAX)).collect();
        while let Some((name, until)) = open.pop() {
            if self.has_too_many(names.len()) {
                break;
            }
            if names.get(&name).is_none_or(|known| *known < until) {
                open.extend(self.moves_to(&name, until).map(|(m, from)| (from, m.left_ns)));
                names.insert(name, until);
            }
        }
        names
    }

    /// What the file held that a trace puts under the name `key`, in a folder
    /// that the review does not list, right before `until`. `None`: there is no
    /// such file; `Some(None)`: that is not known.
    fn placed(&self, key: &str, until: i64) -> Option<Content<'a>> {
        let here = self.under_name(key, until);
        let last = here.last()?;
        let mut left = with_folders(key).filter_map(|name| self.departures.get(name)).flatten();
        if left.any(|left| left.left_ns == last.at_ns) {
            return None; // it has gone on from there
        }
        if let Some((_, left)) = self.claimed(key, last.at_ns, until) {
            return left.map(Some);
        }
        let mut moves = self.moves_to(key, until);
        if let Some((m, _)) = moves.find(|(m, _)| m.at_ns == last.at_ns && !m.dir) {
            return Some(m.held);
        }
        // A folder can have come there without such a file.
        let was_there = |first: &str| {
            let before = self.name(first).and_then(|name| name.before.as_ref());
            before.is_some_and(|before| *before != Before::Absent)
        };
        let was_in_folder = || match self.first_name(key, until, &mut { MAX_LIVES }) {
            Some(first) => was_there(&first.name),
            None => true, // made since
        };
        (here.iter().any(|t| !t.dir) || was_in_folder()).then_some(None)
    }

    /// The files that came out of a folder which the review does not list, the
    /// first one first.
    fn came_out(&self) -> Vec<CameOut<'a>> {
        let mut found = Vec::new();
        let mut add = |to: &'a str, from: String, m: &Move, over: Option<usize>| {
            if !with_folders(&from).any(|folder| self.ignored.contains_key(folder)) {
                return;
            }
            let known = match self.placed(&from, m.left_ns) {
                Some(None) => return,
                known => known.flatten(),
            };
            found.push(CameOut { to, from, left_ns: m.left_ns, at_ns: m.at_ns, over, known });
        };
        for (&to, moves) in &self.moves {
            for m in moves {
                if self.is_late() {
                    return found;
                }
                if !m.dir {
                    add(to, m.from.to_string(), m, None);
                    continue;
                }
                let names = self.names.iter().map(|name| &name.key);
                let inside = names.filter_map(|key| Some((key, key.strip_prefix(to)?)));
                for (key, rest) in inside.filter(|(_, rest)| rest.starts_with('/')) {
                    add(key, format!("{}{rest}", m.from), m, None);
                }
            }
        }
        for (&to, touches) in &self.files {
            for t in touches {
                if let Some(m) = self.moves_over.get(&t.id) {
                    add(to, m.from.to_string(), m, Some(t.id));
                }
            }
        }
        found.sort_by_key(|came| came.at_ns);
        found
    }

    /// Which one of `vanished` came out as `came`: the same file, as far as that
    /// can be seen. Otherwise the one with the same text or, when it can have
    /// been changed there, with much of it. One of which no text is known: that
    /// has the same place in its folder.
    fn who_came(
        &self,
        came: &CameOut,
        vanished: &AllVanished,
        comparisons: &mut usize,
    ) -> Option<usize> {
        let ignored = with_folders(&came.from).filter_map(|folder| self.ignored.get(folder));
        let was_there: Vec<&Author> = ignored
            .flatten()
            .filter(|t| t.at_ns < came.at_ns)
            .map(|t| self.author(t))
            .collect();
        let files = &vanished.files;
        let can_be = |i: &usize| {
            let v = &files[*i];
            let has_left = v.left_ns < came.left_ns && !vanished.back.contains(&v.file);
            has_left && (v.is_hidden || was_there.contains(&&self.authors[v.by]))
        };
        // One that has another place in its folder than it had when that went
        // away is seldom the one.
        let latest = |i: &usize| (came.from.ends_with(files[*i].below), files[*i].left_ns);
        let latest_of = |these: Option<&Vec<usize>>| {
            these.into_iter().flatten().copied().filter(can_be).max_by_key(latest)
        };
        let held = match self.found_after(came.to, came.at_ns) {
            Some(None) => return None, // no such file came
            held => held.flatten(),
        };
        if came.known.is_some_and(|known| held.is_none_or(|held| held == known)) {
            return None; // the one that a trace puts there
        }
        let first = self.name_now(came.to, came.at_ns).and_then(|name| (self.first)(&name));
        if let Some(First::Listed(first)) = first {
            // Which file it is does not depend on its text.
            return latest_of(vanished.by_first.get(&first));
        }
        let same = held.and_then(|held| vanished.by_text.get(held));
        if let Some(First::Unlisted) = first {
            return latest_of(same).filter(|i| files[*i].is_hidden);
        }
        let all = || (0..files.len()).filter(can_be);
        let has_its_place = |v: &Vanished| !v.below.is_empty() && came.from.ends_with(v.below);
        let is_unknown = |i: &usize| files[*i].last.is_none() && has_its_place(&files[*i]);
        let unknown = || all().filter(is_unknown).max_by_key(latest);
        let Some(held) = held else { return unknown() };
        let same = latest_of(same);
        if same.is_some() || came.known.is_some() {
            return same;
        }
        let in_common = |i: usize| {
            let last = files[i].last?;
            *comparisons = comparisons.checked_sub(1)?;
            let lines = self.common_lines(&[held], last).0;
            let (has_place, left_ns) = latest(&i);
            self.much_in_common(last, held).then_some((has_place, lines, left_ns, i))
        };
        match all().filter_map(in_common).max() {
            Some((true, .., i)) => Some(i),
            // A few lines are in many files.
            elsewhere => unknown().or(elsewhere.map(|(.., i)| i)),
        }
    }

    /// The name that the file has now which got the name `key` at `at_ns`, if it
    /// is still that file.
    fn name_now(&self, key: &str, at_ns: i64) -> Option<String> {
        let is_another = |t: &Touch| t.before == Some(None) || self.moves_over.contains_key(&t.id);
        let (mut name, mut since) = (key.to_string(), at_ns);
        loop {
            let next = self.next_departure(&name, since);
            let until = next.as_ref().map_or(i64::MAX, |(left, _)| left.left_ns);
            let here = self.under_name(&name, i64::MAX);
            let mut here = here.iter().filter(|t| t.at_ns > since && t.at_ns <= until);
            if here.any(is_another) {
                return None;
            }
            let Some((left, to)) = next else {
                return ((self.now)(&name) != Before::Absent).then_some(name);
            };
            (name, since) = (to, left.at_ns);
        }
    }

    /// What `name` became, and when, if a folder above it got another name at
    /// `left_ns`.
    fn went_along(&self, name: &str, left_ns: i64) -> Option<(String, i64)> {
        with_folders(name).find_map(|folder| {
            let left = self.departures.get(folder)?.iter().find(|left| left.left_ns == left_ns)?;
            Some((format!("{}{}", left.to, &name[folder.len()..]), left.at_ns))
        })
    }

    /// Whether it is certain that there was no file `name` right after `since`.
    fn had_nothing(&self, name: &str, since: i64) -> bool {
        let start = (name.to_string(), since);
        let mut known = self.nothing.borrow_mut();
        let mut open = vec![start.clone()];
        // Each place with the one that led to it.
        let mut seen: HashMap<Place, Option<Place>> = HashMap::from([(start, None)]);
        while let Some(place) = open.pop() {
            if self.is_late() {
                return false;
            }
            let next = match known.get(&place) {
                Some(true) => continue,
                Some(false) => None,
                None => self.nothing_if(&place),
            };
            let Some(next) = next else {
                // Then it is not certain of any that led there.
                let mut at = Some(place);
                while let Some(place) = at {
                    at = seen.remove(&place).flatten();
                    known.insert(place, false);
                }
                return false;
            };
            for to in next {
                if !seen.contains_key(&to) {
                    seen.insert(to.clone(), Some(place.clone()));
                    open.push(to);
                }
            }
        }
        known.extend(seen.into_keys().map(|place| (place, true)));
        true
    }

    /// There was no file at a place, a name right after a time, if there was
    /// none at these either. `None`: there can have been one.
    fn nothing_if(&self, (name, since): &Place) -> Option<Vec<Place>> {
        // In a folder that the review does not list, files come and go without a
        // line.
        let is_hidden = with_folders(name).any(|folder| {
            let mut left = self.departures.get(folder).into_iter().flatten();
            self.ignored.contains_key(folder)
                || left.any(|left| left.left_ns > *since && left.taken.is_some())
        });
        if is_hidden {
            return None;
        }
        let here = self.under_name(name, i64::MAX);
        let Some(t) = here.iter().find(|t| t.at_ns > *since) else {
            // The review does not list every file that is there.
            let is_there = || std::fs::symlink_metadata(name).is_ok();
            let is_gone = (self.now)(name) == Before::Absent && !is_there();
            return is_gone.then(Vec::new);
        };
        if !t.says_nothing() {
            return (t.before == Some(None)).then(Vec::new);
        }
        // Its folder went on with it. If that failed, it is still here.
        let next = self.went_along(name, t.at_ns)?;
        Some(vec![next, (name.clone(), t.at_ns)])
    }

    /// Whether `t` can have done anything to the file `name`. Not who gave a
    /// folder above it another name when the file did not come there: it was gone
    /// from the folder by then, or the folder did not come there either.
    fn has_part(&self, name: &str, t: &Touch) -> bool {
        let went = t.says_nothing().then(|| self.went_along(name, t.at_ns)).flatten();
        !went.is_some_and(|(to, at_ns)| self.had_nothing(&to, at_ns))
    }

    /// What the file `name` held after `since`: what the next one found, or what
    /// is there now, also when it went on under another name. `None`: that is
    /// not known, as in a folder that the review does not list.
    fn found_after(&self, name: &str, since: i64) -> Option<Content<'a>> {
        let (mut name, mut since) = (name.to_string(), since);
        loop {
            let next = self.next_departure(&name, since);
            let until = next.as_ref().map_or(i64::MAX, |(left, _)| left.left_ns);
            let later = self.under_name(&name, i64::MAX).into_iter();
            let mut later = later.filter(|t| t.at_ns > since && t.at_ns <= until);
            if let Some(t) = later.find(|t| !(t.dir && t.before.is_none())) {
                return t.before;
            }
            let Some((left, to)) = next else {
                let is_hidden = with_folders(&name).any(|name| self.ignored.contains_key(name));
                return match self.name(&name).map(|name| &name.now) {
                    Some(Before::Hash(hash)) => Some(Some(hash)),
                    Some(Before::Unknown) => None,
                    _ => (!is_hidden && (self.now)(&name) == Before::Absent).then_some(None),
                };
            };
            (name, since) = (to, left.at_ns);
        }
    }

    /// See [`Vanished`].
    fn vanished(&self) -> AllVanished<'a> {
        let (mut found, mut file) = (Vec::new(), 0);
        for Name { key, before, now } in self.names {
            if self.is_late() {
                break;
            }
            let here = self.under_name(key, i64::MAX);
            let has_moved = with_folders(key).any(|name| self.departures.contains_key(name));
            let is_hidden = with_folders(key).any(|name| self.ignored.contains_key(name));
            // From each one that says something to the next one that does.
            let mut start = 0;
            while let Some(first) = here.get(start) {
                let next = here[start + 1..].iter().position(|t| !t.says_nothing());
                let end = next.map_or(here.len(), |i| start + 1 + i);
                let since = if first.says_nothing() { i64::MIN } else { first.at_ns };
                let (run, next) = (&here[start..end], here.get(end));
                start = end;
                let is_there = match next {
                    Some(next) => next.before != Some(None),
                    None => *now != Before::Absent,
                };
                let was_there = match before {
                    Some(before) => *before != Before::Absent,
                    None => is_hidden || *now != Before::Absent,
                };
                let never_was = since == i64::MIN && !was_there;
                if is_there || never_was || (has_moved && self.found_after(key, since) != Some(None)) {
                    continue;
                }
                let until = next.map_or(i64::MAX, |next| next.at_ns);
                // What the first of them left there, if it says that.
                let claim = self.claimed(key, since, until);
                let left = claim.and_then(|(_, text)| text);
                file += 1;
                for t in run {
                    let went_to = |folder: &str| {
                        let mut left = self.departures.get(folder).into_iter().flatten();
                        left.any(|left| left.left_ns == t.at_ns)
                    };
                    if with_folders(key).any(went_to) {
                        break;
                    }
                    let held = match t.at_ns == since {
                        true if is_hidden && left.is_some() => left,
                        // It made the file, or something else of it.
                        true if t.before == Some(None) || left.is_some() => continue,
                        true => t.before.flatten(),
                        false if since == i64::MIN => match before {
                            Some(Before::Hash(hash)) => Some(hash.as_str()),
                            _ => None,
                        },
                        false => left,
                    };
                    let earlier = || self.life(key, t.at_ns, None).texts.last().copied();
                    let last = held.or(first.before.flatten()).or_else(earlier);
                    let is_this = |name: &&str| {
                        let mut touches = self.folders.get(name).into_iter().flatten();
                        touches.any(|folder| folder.id == t.id)
                    };
                    let folder = with_folders(key).filter(|_| t.dir).find(is_this).unwrap_or(key);
                    let left_ns = match claim.filter(|_| is_hidden && t.at_ns == since) {
                        Some((at_ns, _)) => at_ns + 1, // some time after that
                        None => t.at_ns,
                    };
                    let (id, by, below) = (t.id, t.by, &key[folder.len()..]);
                    found.push(Vanished { key, file, left_ns, id, by, held, last, below, is_hidden });
                }
            }
        }
        found.sort_by_key(|v| v.left_ns);
        AllVanished { files: found, ..Default::default() }
    }

    /// Everyone who touched what had the name `key` before `until`, in order.
    fn under_name(&self, key: &str, until: i64) -> Vec<Touch<'a>> {
        let mut found = self.files.get(key).cloned().unwrap_or_default();
        for name in with_folders(key) {
            let folders = self.folders.get(name).into_iter().flatten();
            // There was no file with the name of a folder.
            let before = |t: &Touch<'a>| t.before.or((name == key).then_some(None));
            found.extend(folders.map(|t| Touch { before: before(t), ..*t }));
        }
        found.retain(|t| t.at_ns < until);
        found.sort_by_key(|t| t.at_ns);
        found
    }

    /// What moved to `key` before `until`, by itself or in a folder, and the
    /// key it had there.
    fn moves_to(&self, key: &str, until: i64) -> impl Iterator<Item = (&Move<'a>, String)> {
        with_folders(key)
            .flat_map(move |name| {
                let moves = self.moves.get(name).into_iter().flatten();
                moves.map(move |m| (m, format!("{}{}", m.from, &key[name.len()..])))
            })
            .filter(move |(m, _)| m.at_ns < until)
    }

    /// Who can have changed or removed a file during its `stays` without a word
    /// on it: of a folder that the review does not list, a trace tells only that
    /// its agent changed something there. `held` is what the file held when the
    /// first of them began; that says who only if nobody else was there.
    fn unseen<'c>(&self, stays: &[Stay], held: Content<'c>) -> Vec<Touch<'c>>
    where
        'a: 'c,
    {
        let mut found: Vec<Touch<'c>> = Vec::new();
        for (name, since, until) in stays {
            let was_at_work = |t: &&Touch| {
                let ended = self.snap.writers[t.by].info.ended_ns;
                t.at_ns < *until && ended.is_none_or(|ended| ended > *since)
            };
            let ignored = with_folders(name).filter_map(|folder| self.ignored.get(folder));
            // The first time that the agent was there can be before the file was.
            let there = ignored.flatten().filter(was_at_work);
            found.extend(there.map(|t| Touch { at_ns: t.at_ns.max(*since), ..*t }));
        }
        found.sort_by_key(|t| t.at_ns);
        let by_one = found.iter().all(|t| self.author(t) == self.author(&found[0]));
        let held = held.filter(|_| by_one).map(Some);
        found.iter_mut().for_each(|t| t.before = held);
        found
    }

    /// Whether anybody can have written to the file that is `key` now, under
    /// whatever name, since then.
    fn is_written_since(key: &str, since: i64) -> bool {
        let meta = std::fs::symlink_metadata(key);
        meta.is_ok_and(|meta| mtime_ns(&meta) >= since - FILE_CLOCK_NS)
    }

    /// Whether the file that is `key` now can be the one that had the name
    /// `name` right before `until`, as far as the file itself says that.
    fn can_be(&self, key: &str, name: &str, until: i64) -> bool {
        let first = || self.first_name(name, until, &mut { MAX_LIVES }).map(|first| first.name);
        let is_listed = |name: &str| self.name(name).is_some_and(|name| name.before.is_some());
        match (self.first)(key) {
            Some(First::Listed(is)) => first().is_some_and(|first| first == is),
            Some(First::Unlisted) => first().is_some_and(|first| !is_listed(&first)),
            None => true,
        }
    }

    /// Everyone who touched anything that can have become the file `key`, with
    /// no word on what they found: for a file with too long a past.
    fn everyone(&self, key: &str) -> Vec<Touch<'a>> {
        let names = self.names_before(vec![key.to_string()]);
        let mut found: Vec<Touch> =
            names.iter().flat_map(|(name, until)| self.under_name(name, *until)).collect();
        found.iter_mut().for_each(|t| t.before = None);
        found.sort_by_key(|t| t.at_ns);
        found
    }

    /// The life of the file that had the name `key` right before `until`. `text`
    /// is what it held then, if that is known.
    fn life(&self, key: &str, until: i64, text: Content<'a>) -> Life<'a> {
        let (mut name, last, mut until) = (key.to_string(), until, until);
        let (mut touches, mut names, mut texts) = (Vec::new(), Vec::new(), Vec::new());
        // `held`: what it held before `here`.
        let mut add = |here: &[Touch<'a>], held: Content<'a>| -> Content<'a> {
            touches.extend(here.iter().rev());
            texts.extend(here.iter().rev().filter_map(|t| t.before.flatten()).chain(held));
            texts.last().copied()
        };
        // Back in time, to the last touch that found nothing under the name.
        // `next`: what the file held at the end of that.
        let mut next = text;
        // Everyone who moved it, and where to.
        let mut movers: Vec<(String, usize)> = Vec::new();
        let made = loop {
            if self.is_late() {
                break false;
            }
            let here = self.under_name(&name, until);
            let first = here.iter().rposition(|t| t.before == Some(None));
            let moved = first.and_then(|i| {
                self.moves_to(&name, until).find(|(m, _)| m.at_ns == here[i].at_ns)
            });
            // The last thing that is told of the file: it came there.
            let came = match (&moved, here.last()) {
                (Some((m, _)), Some(t)) if t.at_ns == m.at_ns => Some(*m),
                (_, Some(t)) => self.moves_over.get(&t.id),
                _ => None,
            };
            if let Some(m) = came {
                // What a file held that came with its folder is not known, but
                // it can be older than that.
                let is_as_it_came = match (m.held, next) {
                    (Some(held), Some(next)) => held == next,
                    (Some(_), None) => true,
                    (None, _) if last < i64::MAX => false,
                    (None, _) => {
                        !Self::is_written_since(key, m.at_ns) && self.can_be(key, &name, until)
                    }
                };
                if !is_as_it_came {
                    add(&self.unseen(&[(name.clone(), m.at_ns, until)], m.held), None);
                }
            }
            let Some(i) = first else {
                add(&here, None);
                break false;
            };
            let Some((m, from)) = moved else {
                add(&here[i..], None);
                break true;
            };
            add(&here[i + 1..], None);
            // The same for the way that it came.
            let mut later = here[i + 1..].iter();
            let came_with = later.find(|t| !t.dir).map_or(next, |t| t.before.flatten());
            if let Some(hidden) = &m.hidden
                && (m.held.is_none() || m.held != came_with)
            {
                add(&self.unseen(&[(hidden.clone(), m.left_ns, m.at_ns)], m.held), None);
            }
            next = add(&[], m.held).or(next);
            names.retain(|(later, _)| *later != name);
            movers.push((name.clone(), here[i].by));
            names.push((name, here[i]));
            (name, until) = (from, m.left_ns);
        };
        names.retain(|(later, _)| *later != name);
        // When it got its first name back, all moves before that are undone. It
        // has the others from who moved it since.
        let since = movers.iter().position(|(to, _)| *to == name).unwrap_or(movers.len());
        for (named, first) in &mut names {
            if let Some((_, by)) = movers[..since].iter().rev().find(|(to, _)| to == named) {
                first.by = *by;
            }
        }
        let is_written = || last < i64::MAX || Self::is_written_since(key, self.started_ns);
        if !made && until < i64::MAX && is_written() {
            // It can have come out of a folder that the review does not list.
            // Then nothing says who wrote it there. What it held then counts as
            // text of who gave it the name `key`.
            let unseen = self.unseen(&[(name.clone(), i64::MIN, until)], None);
            let mover = names.iter().find(|(name, _)| name == key);
            let mover = mover.map(|(_, mover)| self.author(mover));
            if unseen.iter().any(|t| Some(self.author(t)) != mover) {
                add(&unseen, None);
            }
        }
        touches.reverse();
        names.reverse();
        texts.reverse();
        Life { touches, made, name, names, texts }
    }

    /// Everyone who had a part in the file that had the name `key` right
    /// before `until`, in order, each finding what the one before left.
    /// `text` is what it held then. `None`: it has too long a past.
    ///
    /// Before the life of that file comes what else had the name. When the
    /// file was made in the turn, it can go on from an earlier text: programs
    /// write a new version beside the old one and put it in its place, or
    /// remove the old one first. That is the last text under one of its names,
    /// if they have lines in common ([`Self::is_next`]): the name where a
    /// version of the file was before (`git stash pop` brings one back), else
    /// the text with the most of its lines. Without such a text, the name where
    /// a version of the file was before still counts: all its lines had been
    /// replaced in between.
    fn past(
        &self,
        key: &str,
        until: i64,
        text: Content<'a>,
        search: &mut Search<'a>,
    ) -> Option<Vec<Touch<'a>>> {
        let Some(last) = self.under_name(key, until).last().map(|t| t.at_ns) else {
            return Some(Vec::new());
        };
        let known = (key.to_string(), last);
        if let Some(past) = search.known.get(&known) {
            return Some(past.clone());
        }
        search.left = search.left.checked_sub(1).filter(|_| !self.is_late())?;

        let mut life = self.life(key, until, text);
        life.texts.extend(text);
        let mover = life.names.iter().find(|(name, _)| name == key);
        let mover = mover.map(|(_, mover)| Touch { moved_here: !life.made, ..*mover });
        let mut past = Vec::new();
        if let Some(begin) = mover.or(life.touches.first().copied().filter(|_| life.made)) {
            past = self.past(key, begin.at_ns, None, search)?;
        }
        let older = |name: &str, since: i64| self.past(name, since, None, search);
        let older = self.older_version(&life, older)?;
        if let (Some(older), Some(made)) = (&older, life.touches.first_mut()) {
            (made.before, made.moves_on) = (Some(Some(older.text)), older.last.moves_on);
            made.goes_on = true;
        }
        match older {
            Some(older) if older.name == key => past = older.touches,
            Some(older) => match last_in_both(&past, &older.touches) {
                // The file has had this name before: it goes on from there.
                Some((here, there)) => {
                    past.truncate(here + 1);
                    past.extend(&older.touches[there + 1..]);
                }
                None => {
                    past.extend(mover.map(|t| Touch { moved_here: older.is_old, ..t }));
                    past.extend(older.touches);
                }
            },
            None => past.extend(mover),
        }
        past.extend(life.touches);
        search.known.insert(known, past.clone());
        Some(past)
    }

    /// The version that the file with this `life` goes on from, when that was
    /// made in the turn. `touches`: those of all that had a name before a time;
    /// `None` when they are too many, and then so is the result.
    fn older_version(
        &self,
        life: &Life<'a>,
        mut touches: impl FnMut(&str, i64) -> Option<Vec<Touch<'a>>>,
    ) -> Option<Option<Older<'a>>> {
        let Some(made) = life.touches.first().filter(|_| life.made) else { return Some(None) };
        let (mut most, mut found) = ((false, (0, 0), false), None);
        let names = life.names.iter().map(|(name, since)| (name, since));
        for (name, since) in names.chain([(&life.name, made)]) {
            let mut older = touches(name, since.at_ns)?;
            // One that went on under another name does not come back here, and
            // an empty one says nothing.
            let has_lines = |version| self.common_lines(&[version], version) > (0, 0);
            let mut gone = older.iter().filter(|t| !t.moves_on).filter_map(|t| t.before.flatten());
            let comes_back = gone.any(|v| life.texts.contains(&v) && has_lines(v));
            let is_old = older.first().is_some_and(|t| t.moved_here || t.before != Some(None));
            let Some((text, last)) = cut_to_last_text(&mut older) else { continue };
            let common = self.common_lines(&life.texts, text);
            let rank = (comes_back && common > (0, 0), common, comes_back);
            let by_one = [made.by, since.by, last.by];
            if rank > most && (comes_back || self.is_next(by_one, &life.texts, text)) {
                most = rank;
                found = Some(Older { name: name.clone(), touches: older, text, last, is_old });
            }
        }
        Some(found)
    }

    /// Whether a new file, put where there was none anymore, is the next version
    /// of the one that had been there: they have lines in common, and it is all
    /// of one author. What somebody else puts there is another file, unless
    /// nothing of the first one is missing. `by` (indexes into
    /// [`Self::authors`]): who made the new file, who put it there, and who had
    /// taken the first one away. `texts`: what the new one held; `old`: the
    /// last text of the first one.
    fn is_next(&self, by: [usize; 3], texts: &[&str], old: &str) -> bool {
        let same_author = by.iter().all(|one| self.authors[*one] == self.authors[by[0]]);
        texts.iter().any(|text| {
            self.common_lines(&[text], old) > (0, 0)
                && (same_author || self.has_all_lines(text, old))
        })
    }

    /// Whether `text` has each line of `old` that says something.
    fn has_all_lines(&self, text: &str, old: &str) -> bool {
        let (Some(text), Some(old)) = (self.text(text), self.text(old)) else { return false };
        let (text, old) = (count_lines(&text), count_lines(&old));
        let mut old = old.iter().filter(|(line, _)| says_something(line));
        old.all(|(line, n)| text.get(line).is_some_and(|there| there >= n))
    }

    /// How many lines the first and the last of `texts` have from `old`.
    fn common_lines(&self, texts: &[&str], old: &str) -> (usize, usize) {
        let Some(old) = self.text(old) else { return (0, 0) };
        let common = |hash: Option<&&str>| {
            hash.and_then(|hash| self.text(hash)).map_or(0, |new| lines_from(&old, &new))
        };
        (common(texts.first()), common(texts.last()))
    }

    /// Everyone who touched the file `key` before the turn read it, in order.
    fn touches<'c>(&'c self, key: &str, change: &'c FileChange) -> Vec<Touch<'c>> {
        let read = content(change.after.as_ref());
        let mut search = Search { known: HashMap::new(), left: MAX_LIVES };
        let mut found = match self.past(key, i64::MAX, read.flatten(), &mut search) {
            Some(past) => without_failed_renames(past, read),
            None => self.everyone(key),
        };
        if found.iter().any(|t| self.has_part(key, t)) {
            found.retain(|t| self.has_part(key, t));
        } else {
            found.truncate(1);
        }
        // Under the new name of the folder somebody found what the file held then,
        // or it was gone already.
        let with_folder = found.iter().all(|t| t.dir); // it went away with the last
        while !with_folder
            && read == Some(None)
            && let Some(t) = found.last_mut().filter(|t| t.says_nothing())
            && self.went_along(key, t.at_ns).is_some()
        {
            match self.found_after(key, t.at_ns - 1) {
                Some(None) => drop(found.pop()),
                held => {
                    t.before = held;
                    found = without_failed_renames(found, read);
                    break;
                }
            }
        }
        // Nobody wrote the lines of a file from before the turn, also when it was
        // moved over this one: who deletes one of them is shown that.
        for t in &mut found {
            t.moved_here |= self.is_moved_over(t);
        }
        // A folder's line does not say what its files held.
        if let Some(first) = found.first_mut().filter(|t| t.dir) {
            first.before = content(change.before.as_ref());
        }
        self.cut_to_scan(&mut found, read);
        let ignored = with_folders(key).filter_map(|name| self.ignored.get(name));
        found.extend(ignored.flatten().copied());
        found
    }

    /// The file was `read` some time after `scan_ns`. Whoever found it as it
    /// was read then came later.
    fn cut_to_scan(&self, touches: &mut Vec<Touch>, read: Option<Content>) {
        let later = |t: &Touch| t.at_ns > self.scan_ns && t.before == read && read.is_some();
        if let Some(i) = touches.iter().position(later) {
            touches.truncate(i);
        }
    }

    fn author(&self, t: &Touch) -> &Author {
        &self.authors[t.by]
    }

    /// The turn's agent was about to change the file at least once.
    pub fn touched_by_own(&self, key: &str, change: &FileChange) -> bool {
        let later = self.taken_away(key, change).map(|story| story.touches);
        let mut touches = self.touches(key, change).into_iter().chain(later.unwrap_or_default());
        touches.any(|t| *self.author(&t) == Author::Own)
    }

    /// Whose change is `change`? `key` is the [`crate::write_claims::claim_key`]
    /// of its path. The contents of the steps go to the store.
    pub fn decide(&self, key: &str, change: &FileChange) -> Traced {
        let touches = self.touches(key, change);
        // Somebody can have given the file another name, and somebody else can
        // be why there is none under that name either.
        let later = self.taken_away(key, change);
        let there = later
            .as_ref()
            .filter(|_| change.after.is_some())
            .map(|story| self.is_there_now(key, story, &touches, change));
        if let Some((story, There::Another)) = later.as_ref().zip(there)
            && let Some(traced) = self.decide_removed(story, &touches, change)
        {
            return traced;
        }
        let traced = self.decide_by(&touches, change);
        if !matches!(traced, Traced::Foreign(_)) {
            return traced;
        }
        // Also when another version has the old name by now: the review of the
        // new name does not show what is missing there.
        if let Some(story) = &later
            && (matches!(there, None | Some(There::Edited)) || self.has_lost_lines(story, change))
            && let Some(traced) = self.decide_removed(story, &touches, change)
        {
            return match there {
                // Who wrote a line is not in the one history or the other.
                Some(There::Edited) => self.as_a_whole(&[&story.touches[..], &touches].concat()),
                _ => traced,
            };
        }
        if let Some(back) = self.brought_back(key, &touches, change)
            && let told @ (Traced::Own | Traced::Shared { .. }) = self.decide_by(&back, change)
        {
            return told;
        }
        if self.brings_unseen(key, &touches, change) {
            return self.as_a_whole(&touches);
        }
        traced
    }

    /// The turn's agent put the file from before the turn back under its name
    /// `key`, in the place of another one: everyone who touched it since the turn
    /// began. What was done to it elsewhere is not in `touches`, those of the
    /// name.
    fn brought_back<'c>(
        &'c self,
        key: &str,
        touches: &[Touch<'c>],
        change: &'c FileChange,
    ) -> Option<Vec<Touch<'c>>> {
        let named = touches.iter().rfind(|t| t.moved_here)?;
        let held = change.before.as_ref().filter(|_| *self.author(named) == Author::Own)?;
        let Followed { mut touches, name, .. } = self.followed(key, held)?;
        fill(&mut touches, held);
        (name? == key).then_some(touches)
    }

    /// Those of `touches`, the ones of a name, that came after `story`: that is
    /// of the file which had the name before the turn.
    fn since<'t, 'c>(story: &Story, touches: &'t [Touch<'c>]) -> &'t [Touch<'c>] {
        let gone: HashSet<usize> = story.touches.iter().map(|t| t.id).collect();
        let since = touches.iter().rposition(|t| gone.contains(&t.id)).map_or(0, |i| i + 1);
        let since = &touches[since..];
        // Before somebody makes the next file, its folder can get another name.
        let made = since.iter().position(|t| !t.says_nothing());
        &since[made.unwrap_or(since.len())..]
    }

    /// Who can have removed the file that `story` is of, when it is gone: the last
    /// of its touches. If that is a folder's, nothing says that the file was
    /// still in there, so the one before it, too.
    fn who_removed<'s, 'c>(story: &'s Story<'c>) -> &'s [Touch<'c>] {
        let touches = &story.touches;
        let mut from = touches.len().saturating_sub(1);
        while from > 0 && touches[from].says_nothing() {
            let before = &touches[from - 1];
            if before.moves_on || before.dir && before.before.is_some() {
                break; // the file went on from there
            }
            from -= 1;
        }
        &touches[from..]
    }

    /// What has the name `key` now, of a file that had it before the turn and of
    /// which `story` tells that it got another name or is gone. `touches`: those
    /// of the name.
    fn is_there_now<'c>(
        &'c self,
        key: &str,
        story: &Story<'c>,
        touches: &[Touch<'c>],
        change: &'c FileChange,
    ) -> There {
        let is_gone = story.name.is_none();
        let mut since = Self::since(story, touches);
        // Another file can have had the name before this one came back.
        if let Some(back) = since.iter().rposition(|t| t.moved_here) {
            let now = content(change.after.as_ref()).flatten();
            let first = self.first_version(key, i64::MAX, now, &mut { MAX_LIVES });
            if first.is_some_and(|first| first.name == key) {
                since = &since[back + 1..];
                if since.is_empty() {
                    return There::Next;
                }
            }
        }
        match since.first() {
            // It took the place of the first one.
            Some(made) if made.before != Some(None) && !made.goes_on => There::Next,
            Some(made) if made.goes_on => {
                let gone = Self::who_removed(story);
                let by_one = !gone.is_empty()
                    && gone.iter().all(|gone| self.author(made) == self.author(gone));
                match by_one || self.has_all_of_it(change) {
                    false if is_gone => There::Edited,
                    _ => There::Next,
                }
            }
            _ if !is_gone && self.goes_on(change) => There::Next,
            _ => There::Another,
        }
    }

    /// Whether the file from before the turn has not all of its lines under its
    /// new name. The review shows it as a new file there.
    fn has_lost_lines(&self, story: &Story, change: &FileChange) -> bool {
        let old = content(change.before.as_ref()).flatten();
        story.name.as_ref().is_some_and(|name| match ((self.now)(name), old) {
            (Before::Hash(now), Some(old)) => !self.has_all_lines(&now, old),
            _ => true,
        })
    }

    /// Whose change is it that the file from before the turn is gone? `story`:
    /// what became of it; `touches`: those of the name, which another file can
    /// have by now. `None`: the turn's agent has no part in that.
    fn decide_removed<'c>(
        &self,
        story: &Story<'c>,
        touches: &[Touch<'c>],
        change: &'c FileChange,
    ) -> Option<Traced> {
        let made = story.touches.len();
        let later = Self::since(story, touches);
        let is_own = |t: &Touch| *self.author(t) == Author::Own;
        if story.exits.iter().any(is_own) && !story.exits.iter().all(is_own) {
            // Nothing says which one of them it was.
            let later = if change.after.is_some() { later } else { &[] };
            return Some(self.as_a_whole(&[&story.exits[..], later].concat()));
        }
        let mut story = story.touches.clone();
        if change.after.is_some() {
            // The other file comes after that.
            story.extend(later);
            story.iter_mut().skip(made).take(1).for_each(|made| made.before = Some(None));
        }
        match self.decide_by(&story, change) {
            Traced::Foreign(_) => None,
            Traced::Shared { steps, .. }
                if change.after.is_some() && self.mixes_files(change, &steps) =>
            {
                Some(self.as_a_whole(&story))
            }
            traced => Some(traced),
        }
    }

    /// The file is still the one from before the turn, and what got another
    /// name was a copy (`sed -i.bak`).
    fn goes_on(&self, change: &FileChange) -> bool {
        texts_of(change).is_some_and(|(old, new)| self.much_in_common(old, new))
    }

    /// The file has every line that it had before the turn.
    fn has_all_of_it(&self, change: &FileChange) -> bool {
        texts_of(change).is_some_and(|(old, new)| self.has_all_lines(new, old))
    }

    /// One of the two texts has half of its lines from the other.
    fn much_in_common(&self, old: &str, new: &str) -> bool {
        let texts = self.text(old).zip(self.text(new));
        texts.is_some_and(|(old, new)| have_much_in_common(&old, &new))
    }

    /// A line is in both of the `old` texts and in none of the `new` ones.
    fn is_line_lost(&self, old: [&str; 2], new: [&str; 2]) -> bool {
        let texts: Option<Vec<Vec<u8>>> =
            old.iter().chain(&new).map(|hash| self.text(hash)).collect();
        texts.is_some_and(|texts| {
            let has: Vec<HashSet<&[u8]>> = texts.iter().map(|text| lines(text)).collect();
            let is_in = |i: usize, line: &[u8]| has[i].contains(line);
            has[0].iter().any(|line| is_in(1, line) && !is_in(2, line) && !is_in(3, line))
        })
    }

    /// Another file has the name by now, and a reject would put lines of the
    /// first one into it.
    fn mixes_files(&self, change: &FileChange, steps: &[AuthorStep]) -> bool {
        let weave = weave(self.store, change.before.as_ref(), steps);
        weave.is_some_and(|weave| weave.has_removed_old() && weave.without_own().is_ok())
    }

    /// What is known when the versions are not.
    fn as_a_whole(&self, touches: &[Touch]) -> Traced {
        let with = sorted(touches.iter().map(|t| self.author(t)));
        Traced::Shared { with, steps: Vec::new() }
    }

    /// Whether the review of who made a change does not show it, and the
    /// turn's agent is why it is under the name `key`:
    ///
    /// - It was not there when their turn had ended. The agent put it back,
    ///   made it again or gave the file that name after that.
    /// - It was there already when their turn began. The agent had made it
    ///   before that, and they made it again when it was gone. This counts
    ///   also when the file has got the name `key` since.
    fn brings_unseen<'c>(
        &'c self,
        key: &str,
        touches: &[Touch<'c>],
        change: &'c FileChange,
    ) -> bool {
        let (Some(before), Some(after)) =
            (content(change.before.as_ref()), content(change.after.as_ref()))
        else {
            return false;
        };
        let known = |mut found: Vec<Touch<'c>>| {
            for t in found.iter_mut().filter(|t| t.before.is_none()) {
                // Its folder went away, and is back with what it held.
                let mut later = touches.iter().filter(|later| later.at_ns >= t.at_ns);
                t.before = Some(later.find_map(|later| later.before.flatten()).or(after));
            }
            found
        };
        // Who changed what is under the name, whatever file that was.
        let mut here = self.under_name(key, i64::MAX);
        self.cut_to_scan(&mut here, Some(after));
        let here = known(here);
        let named = here.iter().rfind(|t| t.before == Some(None)).copied();
        let here = self.steps(&here, after);
        // And who changed the file.
        let file = known(touches.to_vec());
        let held_first = file.first().and_then(|t| t.before.flatten());
        let file = self.steps(&file, after);
        let mut ways = vec![(&here, before)];
        if self.life(key, i64::MAX, None).name != key {
            ways.push((&file, held_first));
        }
        let own = |step: &Change| self.authors[step.by] == Author::Own;
        let own_steps = ways.iter().flat_map(|(steps, _)| steps.iter()).filter(|step| own(step));
        let Some(first) = own_steps.map(|step| step.at_ns).min() else { return false };
        // In a turn that ended or began since.
        let theirs: Vec<&Change> = file
            .iter()
            .filter(|step| {
                let turn = self.turns[step.by];
                turn.is_some_and(|turn| turn.ended_ns.is_some() || turn.started_ns >= first)
            })
            .collect();
        if theirs.is_empty() {
            return false;
        }

        let mut lines: HashMap<Content, Vec<u8>> = HashMap::new();
        let around = file.iter().chain(&here).flat_map(|step| [step.found, step.left]);
        for text in around.chain([before, after, held_first]) {
            if !lines.contains_key(&text) {
                let Some(known) = text.map_or(Some(Vec::new()), |hash| self.text(hash)) else {
                    // Not known: then it has to be looked at.
                    return true;
                };
                lines.insert(text, known);
            }
        }
        let counts: HashMap<Content, LineCounts> = lines
            .iter()
            .map(|(text, known)| (*text, text.map(|_| count_lines(known)).unwrap_or_default()))
            .collect();
        let count = |text: Content, line: &[u8]| counts[&text].get(line).copied().unwrap_or(0);
        // Whether a line became more or less.
        let turn = |from: Content, to: Content, line: &[u8]| count(to, line).cmp(&count(from, line));
        ways.iter().flat_map(|way| theirs.iter().map(move |step| (way, step))).any(|(way, step)| {
            let (steps, before) = *way;
            let by_name = std::ptr::eq(steps, &here);
            let Some(turn_of) = &self.turns[step.by] else { return false };
            let gave_the_name = |t: Touch| {
                let namer = self.turns[t.by];
                t.at_ns > turn_of.started_ns && namer.is_some_and(|namer| namer.id == turn_of.id)
            };
            if !by_name && named.is_some_and(gave_the_name) {
                // Their review lists the file under this name.
                return false;
            }
            let until = |ns: i64| steps.partition_point(|step| step.at_ns <= ns);
            // What was there after the first `n` steps.
            let held = |n: usize| steps.get(n).map_or(after, |step| step.found);
            let earlier = &steps[..until(turn_of.started_ns)];
            // From what to what their review goes.
            let began = held(earlier.len());
            let ended = turn_of.ended_ns.map_or(after, |ns| held(until(ns)));
            let mut lines = counts[&step.found].keys().chain(counts[&step.left].keys());
            lines.any(|line| {
                let theirs = turn(step.found, step.left, line);
                if theirs == Ordering::Equal || turn(before, after, line) != theirs {
                    return false;
                }
                if turn(ended, after, line) == theirs {
                    let mut same = steps.iter().rev().filter(|s| turn(s.found, s.left, line) == theirs);
                    return by_name && same.next().is_some_and(own);
                }
                // An empty line or a brace is in many changes that have
                // nothing else in common. It counts when their review does not
                // list the file at all.
                let says_enough = began == ended || says_something(line);
                // What somebody removes only to write it again is one step.
                let mut by_one = earlier.chunk_by(|one, next| one.by == next.by);
                says_enough
                    && turn(before, began, line) == theirs
                    && turn(began, ended, line) != theirs
                    && by_one.any(|run| {
                        own(&run[0]) && turn(run[0].found, run[run.len() - 1].left, line) == theirs
                    })
            })
        })
    }

    /// The touches that changed something; the last one left `after`.
    fn steps<'c>(&self, touches: &[Touch<'c>], after: Content<'c>) -> Vec<Change<'c>> {
        let left = touches.iter().skip(1).map(|t| t.before.flatten()).chain([after]);
        let steps = touches.iter().zip(left).map(|(t, left)| {
            Change { at_ns: t.at_ns, by: t.by, found: t.before.flatten(), left }
        });
        steps.filter(|step| step.found != step.left).collect()
    }

    /// The name that the file `key`, or an earlier version of it, had before the
    /// turn, if that was another one. And whether only the file itself says
    /// ([`super::walk::made_ns`]) if it was there before the turn. Otherwise it
    /// was, or nothing says that it was not.
    pub fn came_from(&self, key: &str) -> Option<(String, bool)> {
        let now = match self.name(key).map(|name| &name.now) {
            Some(Before::Hash(hash)) => Some(hash.as_str()),
            _ => None,
        };
        let first = self.first_version(key, i64::MAX, now, &mut { MAX_LIVES })?;
        // One that the review lists, and that no trace says who made, is of a
        // program outside gaviero.
        let says_itself = !first.is_listed && !first.was_there && !first.again;
        (first.name != key).then_some((first.name, says_itself))
    }

    /// The name that the file `key`, as it was right before `until`, had before
    /// the turn. `None`: it was made since. `left`: how many more files that took
    /// the place of another one to look at.
    fn first_name(&self, key: &str, until: i64, left: &mut usize) -> Option<FirstName> {
        let (mut name, mut until) = (key.to_string(), until);
        let (mut is_listed, mut is_new, mut again) = (true, None, false);
        // Back in time, from name to name.
        'names: loop {
            if self.is_late() {
                return None;
            }
            for t in self.under_name(&name, until).iter().rev() {
                if t.before == Some(None) {
                    let (m, from) = self.moves_to(&name, until).find(|(m, _)| m.at_ns == t.at_ns)?;
                    let is_unseen = m.hidden.is_some()
                        || with_folders(&name).any(|name| self.ignored.contains_key(name));
                    if is_unseen {
                        // Nothing says what was done to it in there.
                        (is_new, again) = (None, true);
                    }
                    (is_listed, is_new) = (self.is_listed(m, &from), m.is_new.or(is_new));
                    (name, until) = (from, m.left_ns);
                    continue 'names;
                }
                if let Some(mut first) = self.moved_over(t, left) {
                    first.again |= again;
                    return Some(first);
                }
                if self.moves_over.contains_key(&t.id) {
                    // Another version, with an age of its own.
                    (is_new, again) = (None, true);
                }
            }
            return self.with_age(FirstName { name, is_listed, was_there: false, again }, is_new);
        }
    }

    /// Whether the review lists the name `from` that `m` took a file from. What
    /// gaviero moves has a line for that name wherever it was.
    fn is_listed(&self, m: &Move, from: &str) -> bool {
        m.has_line && !with_folders(from).any(|name| self.ignored.contains_key(name))
    }

    /// `is_new`: see [`Move::is_new`], of the file that had the name `first`.
    /// `None`: it was made in the turn.
    fn with_age(&self, first: FirstName, is_new: Option<bool>) -> Option<FirstName> {
        let had_file = || {
            let before = self.name(&first.name).and_then(|name| name.before.as_ref());
            before.is_some_and(|before| *before != Before::Absent)
        };
        match is_new {
            Some(true) if !first.was_there && !first.is_listed && !had_file() => None,
            _ => Some(FirstName { was_there: first.was_there || is_new == Some(false), ..first }),
        }
    }

    /// The same, also when the file is a later version of the one that had the
    /// name. `text`: what it held right before `until`.
    fn first_version(
        &self,
        key: &str,
        until: i64,
        text: Content<'a>,
        left: &mut usize,
    ) -> Option<FirstName> {
        let first = self.first_name(key, until, left);
        if first.is_some() {
            return first;
        }
        let known = (key.to_string(), until);
        if let Some(first) = self.first_versions.borrow().get(&known) {
            return first.clone();
        }
        *left = left.checked_sub(1)?;
        let mut life = self.life(key, until, text);
        life.texts.extend(text);
        if !life.made {
            // Only the file itself says that it was made in the turn. By whom:
            // as far as is known, by who brought it. What had its first name
            // before is not looked at: that can be the file itself.
            let mover = life.names.first().map(|(_, mover)| *mover);
            life.touches.splice(0..0, mover.map(|t| Touch { at_ns: i64::MIN, ..t }));
            life.made = true;
        }
        let older = self.older_version(&life, |name, since| Some(self.under_name(name, since)));
        let first = older.flatten().and_then(|older| {
            self.first_version(&older.name, older.last.at_ns, Some(older.text), left)
        });
        let first = first.map(|first| FirstName { again: true, ..first });
        self.first_versions.borrow_mut().insert(known, first.clone());
        first
    }

    /// `t` put a file from before the turn, or a later version of it, in the
    /// place of another one: the name it had then. Any other file is a new
    /// version of the one whose place it takes (`sed -i`).
    fn moved_over(&self, t: &Touch, left: &mut usize) -> Option<FirstName> {
        let m = self.moves_over.get(&t.id)?;
        *left = left.checked_sub(1)?;
        let mut first = self.first_version(m.from, m.left_ns, m.held, left)?;
        first.is_listed &= first.name != m.from || self.is_listed(m, m.from);
        let is_new = m.is_new.filter(|_| !first.again);
        self.with_age(first, is_new)
    }

    fn is_moved_over(&self, t: &Touch) -> bool {
        self.moved_over(t, &mut { MAX_LIVES }).is_some()
    }

    /// What has become of the file that `change` deletes, when it got another
    /// name: everyone who touched it since the turn began, to the one who gave
    /// it the name it has now, or who removed it. When another file has the old
    /// name by now, only if the last of them is the turn's agent or it is
    /// gone: otherwise its new name tells everything.
    fn taken_away<'c>(&'c self, key: &str, change: &'c FileChange) -> Option<Story<'c>> {
        let held = change.before.as_ref()?;
        let Followed { mut touches, mut name, named } = self.followed(key, held)?;
        if name.is_some() {
            touches.truncate(named);
        }
        if let Some(i) = touches.iter().position(|t| self.is_moved_over(t)) {
            // Another file took its place there, and has the later names.
            touches.truncate(i + 1);
            name = None;
        }
        let moved_by_own = || touches.last().is_some_and(|t| *self.author(t) == Author::Own);
        let is_told = |name: &String| name == key || !moved_by_own();
        if change.after.is_some() && name.as_ref().is_some_and(is_told) {
            return None;
        }
        let exits = if name.is_none() { self.exits(&touches) } else { Vec::new() };
        fill(&mut touches, held);
        Some(Story { touches, name, exits })
    }

    /// Whose change is it that the turn's agent put something else in the place
    /// of the file `key` when it had another name? `None`: nobody did, or
    /// `is_told` knows of what the file held then, by its name now and the
    /// hash. The name can hold again what it held before the turn, and then the
    /// review does not list it.
    pub fn replaced<'c>(
        &'c self,
        key: &str,
        change: &'c FileChange,
        is_told: impl Fn(&str, &str) -> bool,
    ) -> Option<Traced> {
        let held = change.before.as_ref()?;
        let Followed { mut touches, name, .. } = self.followed(key, held)?;
        let name = name.filter(|name| name != key)?;
        let Before::Hash(now) = (self.now)(&name) else { return None };
        fill(&mut touches, held);
        // Of a file too large to keep only the hash from before the turn is known.
        let found = |t: &Touch<'c>| match t.before {
            None if self.is_moved_over(t) => held.sha256.as_deref(),
            known => known.flatten(),
        };
        let texts: Vec<Option<&str>> = touches.iter().map(found).collect();
        // Another file from before the turn, a text that has little of it, or one
        // without a line that was there before the turn, and is gone.
        let by_another = |t: &Touch, text: &str, next: &str| {
            let is_lost = |old: &String| self.is_line_lost([old, text], [next, &now]);
            self.is_moved_over(t)
                || !self.much_in_common(text, next)
                || held.sha256.as_ref().is_some_and(is_lost)
        };
        let last = (0..touches.len()).rev().find(|&i| {
            let (Some(text), later) = (texts[i], &texts[i + 1..]) else { return false };
            *self.author(&touches[i]) == Author::Own
                && text != now
                && !later.contains(&Some(text))
                && !is_told(&name, text)
                && by_another(&touches[i], text, later.iter().flatten().next().unwrap_or(&&*now))
        })?;
        touches.truncate(last + 1);
        let story = Story { touches, name: None, exits: Vec::new() };
        let touches = self.touches(key, change);
        if change.after.is_some()
            && self.is_there_now(key, &story, &touches, change) == There::Next
        {
            return None;
        }
        self.decide_removed(&story, &touches, change)
    }

    /// See [`Self::taken_away`]. `held`: what the file held before the turn.
    /// `None`: it got no other name.
    fn followed<'c>(&'c self, key: &str, held: &'c BlobRef) -> Option<Followed<'c>> {
        let (mut name, mut since) = (key.to_string(), i64::MIN);
        let (mut touches, mut departed) = (Vec::<Touch<'c>>::new(), 0);
        // Where it can have been removed without a word on it.
        let mut stays: Vec<Stay> = Vec::new();
        loop {
            let next = self.next_departure(&name, since);
            let until = next.as_ref().map_or(i64::MAX, |(left, _)| left.left_ns + 1);
            let mut here = self.under_name(&name, until);
            here.retain(|t| t.at_ns > since && self.has_part(&name, t));
            for (i, mut t) in here.iter().copied().enumerate() {
                // Somebody made a file where there was none anymore. It goes on
                // from the one that was there when it has lines of that again.
                let had = |t: &Touch<'c>| Some((*t, t.before.flatten()?));
                let untouched = || {
                    let last = touches.last().filter(|_| touches.iter().all(|t| t.dir));
                    last.copied().zip(held.sha256.as_deref())
                };
                if t.before == Some(None)
                    && let Some((gone, had)) =
                        touches.iter().rev().find_map(had).or_else(untouched)
                {
                    // Until that one is gone, too.
                    let later = &here[i + 1..];
                    let until = later.iter().position(|t| t.before == Some(None));
                    let last = match (self.now)(&name) {
                        Before::Hash(hash) if next.is_none() && until.is_none() => Some(hash),
                        _ => None,
                    };
                    let later = &later[..until.unwrap_or(later.len())];
                    let made = later.iter().filter_map(|t| t.before.flatten());
                    // Also when it went on in a folder: then nobody says here
                    // what it held.
                    let made = made.chain(self.found_after(&name, t.at_ns).flatten());
                    let made: Vec<&str> = made.chain(last.as_deref()).collect();
                    let is_next = || {
                        // A file from before the turn is another one.
                        let life = self.life(&name, t.at_ns + 1, None);
                        let maker = life.touches.first().filter(|_| life.made);
                        maker.is_some_and(|by| self.is_next([by.by, t.by, gone.by], &made, had))
                    };
                    if !made.contains(&had) && !is_next() {
                        if departed == 0 {
                            return None;
                        }
                        let stay = (name, since, t.at_ns);
                        if let Some(by) = self.removed_unseen(&touches, departed, stays, stay, held) {
                            touches = by;
                        }
                        return Some(Followed { touches, name: None, named: departed });
                    }
                    // The lines that it still has are of who wrote them.
                    t = Touch { before: Some(Some(had)), goes_on: true, ..t };
                }
                if !t.dir && t.before.is_some_and(|text| text.is_some()) {
                    stays.clear();
                }
                touches.push(t);
            }
            let Some((left, to)) = next else {
                if departed == 0 {
                    return None;
                }
                let mut is_gone = (self.now)(&name) == Before::Absent;
                if is_gone {
                    let stay = (name.clone(), since, until);
                    if let Some(by) = self.removed_unseen(&touches, departed, stays, stay, held) {
                        let last = touches.iter().rev().find_map(|t| t.before.flatten());
                        let last = last.or(held.sha256.as_deref());
                        is_gone = !self.is_still_at(&name, key, last);
                        if is_gone {
                            touches = by;
                        }
                    }
                }
                let name = Some(name).filter(|_| !is_gone);
                return Some(Followed { touches, name, named: departed });
            };
            let is_folder = |t: &&mut Touch| {
                t.dir && t.before.is_none() && t.at_ns == left.left_ns
            };
            if let Some(t) = touches.last_mut().filter(is_folder) {
                // What the file held then, unless it was gone already.
                t.before = self.found_after(&name, t.at_ns - 1).filter(|held| held.is_some());
            }
            let last = (name, since, left.left_ns);
            if let Some(taken) = left.taken {
                // It found what is known of the file if that came out again, or
                // nobody else was there.
                let (mut since, mut text) = (left.left_ns, None);
                if let Some(moved) = touches.last().filter(|t| !t.dir && t.at_ns == since) {
                    text = moved.before.flatten();
                } else if let Some(known) = self.last_left(&touches, departed, &last, held) {
                    (since, _, text) = known;
                } else if let Some(t) = touches.last()
                    && self.author(t) == self.author(&taken)
                {
                    // What it did with the file in between is its own as well.
                    text = t.before.flatten();
                }
                let stay = match &left.hidden {
                    Some(hidden) => (hidden.clone(), left.left_ns, left.at_ns),
                    None => (last.0.clone(), since, left.left_ns),
                };
                let is_same = |text: &&str| {
                    let mut unseen = self.unseen(&[stay], None).into_iter();
                    self.found_after(&to, left.at_ns) == Some(Some(*text))
                        || unseen.all(|t| self.author(&t) == self.author(&taken))
                };
                touches.push(Touch { before: text.filter(is_same).map(Some), ..taken });
            }
            departed = touches.len();
            // A folder above it can have gone on without the file.
            match to == left.to {
                true => stays.clear(),
                false => stays.push(last),
            }
            (name, since) = (to, left.at_ns);
        }
    }

    /// Whether the file that had the name `key` before the turn, and the text
    /// `last` at some time, can be the one that is at `name`, which the review
    /// does not list.
    fn is_still_at(&self, name: &str, key: &str, last: Content) -> bool {
        match (self.first)(name) {
            Some(First::Listed(first)) => first == key,
            Some(First::Unlisted) => false,
            // Made since: another one, or a new version of it (`sed -i`).
            None => match (std::fs::metadata(name), last.and_then(|last| self.text(last))) {
                (Ok(meta), Some(last)) if meta.is_file() && meta.len() <= MAX_BLOB_BYTES => {
                    std::fs::read(name).is_ok_and(|now| have_much_in_common(&last, &now))
                }
                (meta, _) => meta.is_ok(),
            },
        }
    }

    /// What a file holds in the last place of its `touches`, those from `departed`
    /// on, as far as they say, since when, and how many of them came before
    /// that. The others are of folders above it. `None`: the last one who was at
    /// the file itself does not say what became of it.
    fn last_left<'c>(
        &'c self,
        touches: &[Touch<'c>],
        departed: usize,
        (name, since, until): &Stay,
        held: &'c BlobRef,
    ) -> Option<(i64, usize, Content<'c>)> {
        if let Some(i) = touches[departed..].iter().rposition(|t| !t.dir) {
            let i = departed + i;
            let (at_ns, text) = self.claimed(name, touches[i].at_ns, *until)?;
            return text.map(|text| (at_ns, i + 1, Some(text)));
        }
        // Who gave it another name, or a folder above it, changed nothing in it.
        // What anybody else did after they found it is not known.
        let mut text = held.sha256.as_deref();
        for (i, t) in touches.iter().enumerate() {
            let has_moved = t.dir || t.moves_on || i + 1 == departed;
            text = match (t.before, has_moved) {
                (Some(Some(found)), true) => Some(found),
                (None, true) if t.dir => text,
                _ => None,
            };
        }
        Some((*since, departed, text))
    }

    /// A file was gone from its last place when `last` ended. `touches`: everyone
    /// who touched it, from `departed` on there; `stays`: where it had been
    /// before since somebody last found it; `held`: what it held before the
    /// turn. The touches with those who can have removed it without a word on
    /// it, or `None` when nobody can.
    fn removed_unseen<'c>(
        &'c self,
        touches: &[Touch<'c>],
        departed: usize,
        mut stays: Vec<Stay>,
        last: Stay,
        held: &'c BlobRef,
    ) -> Option<Vec<Touch<'c>>> {
        let (since, known, text) = self.last_left(touches, departed, &last, held)?;
        if known > departed {
            stays.clear();
        }
        // The folders can have been touched with the file or after it was gone.
        let (name, _, mut until) = last;
        let (known, folders) = touches.split_at(known);
        let with_it = folders.iter().position(|t| t.before == Some(None));
        if let Some(i) = with_it {
            until = until.min(folders[i].at_ns);
        }
        let folders = &folders[..with_it.unwrap_or(folders.len())];
        stays.push((name, since, until));
        let mut unseen = self.unseen(&stays, text);
        let first = self.author(unseen.first()?);
        if folders.iter().any(|t| self.author(t) != first) {
            unseen.iter_mut().for_each(|t| t.before = None);
        }
        Some([known, folders, &unseen].concat())
    }

    /// When the file `name` next got another name after `since`, by itself or
    /// in a folder, and the name it has then.
    fn next_departure(&self, name: &str, since: i64) -> Option<(&Departure<'a>, String)> {
        if self.is_late() {
            return None; // which ends the way from name to name
        }
        // With the end of the name that the file has below the folder.
        let left = with_folders(name).flat_map(|folder| {
            let left = self.departures.get(folder).into_iter().flatten();
            left.map(move |d| (d, &name[folder.len()..]))
        });
        let mut left: Vec<_> = left.filter(|(d, _)| d.left_ns > since).collect();
        left.sort_by_key(|(d, _)| d.left_ns);
        // A rename that failed leaves the file where it is, and brings nothing to
        // the other name. A folder's line tells the first only when nothing had
        // its name.
        let has_left = |d: &Departure| {
            let says = |t: &Touch| t.at_ns > d.left_ns && !(t.dir && t.before.is_none());
            match self.under_name(name, i64::MAX).into_iter().find(says) {
                Some(next) => next.before == Some(None),
                None => (self.now)(name) == Before::Absent,
            }
        };
        let left = left.into_iter().filter(|(d, _)| has_left(d));
        let mut left = left.map(|(d, rest)| (d, format!("{}{rest}", d.to)));
        left.find(|(d, to)| !self.had_nothing(to, d.at_ns))
    }

    fn decide_by(&self, touches: &[Touch], change: &FileChange) -> Traced {
        if touches.is_empty() {
            return match self.who_left(change).map(label) {
                Some(None) => Traced::Own,
                other => Traced::Foreign(other.flatten().unwrap_or(OUTSIDE).into()),
            };
        }
        let Some(latest) = touches.iter().rev().find_map(|t| label(self.author(t))) else {
            return Traced::Own;
        };
        let by_own = touches.iter().any(|t| *self.author(t) == Author::Own);
        let as_a_whole = || match by_own {
            true => self.as_a_whole(touches),
            false => Traced::Foreign(latest.into()),
        };

        let (Some(before), Some(after)) =
            (content(change.before.as_ref()), content(change.after.as_ref()))
        else {
            return as_a_whole();
        };
        if touches.iter().any(|t| t.before.is_none()) {
            return as_a_whole();
        }
        let Some(Kept { steps, put_back }) = self.versions(touches, before, after) else {
            return as_a_whole();
        };
        let last = steps.iter().rev().find_map(|step| label(&step.author));
        let own = steps.iter().any(|step| step.author == Author::Own);
        if put_back && !own {
            // Written by others, but in the file again because of this turn.
            return as_a_whole();
        }
        let latest = match (own, last) {
            (true, None) => return Traced::Own,
            // Not who only opened it last.
            (false, last) => return Traced::Foreign(last.unwrap_or(latest).into()),
            (true, Some(last)) => last,
        };
        if change.binary || steps.len() > MAX_STEPS {
            return as_a_whole();
        }
        let Some(loaded) = self.load(change, &steps) else {
            return as_a_whole();
        };
        let Some(weave) = weave(self.store, change.before.as_ref(), &loaded) else {
            return as_a_whole();
        };
        let others = weave.others();
        if !weave.has_own() {
            // The others have replaced everything the turn changed.
            return match weave.has_put_back() {
                true => as_a_whole(),
                false if others.contains(latest) => Traced::Foreign(latest.into()),
                false => Traced::Foreign(others.first().copied().unwrap_or(latest).into()),
            };
        }
        if others.is_empty() {
            return Traced::Own;
        }
        let with = others.into_iter().map(str::to_string).collect();
        Traced::Shared { with, steps: loaded }
    }

    /// Who left just what is in this new file, which no trace names: a program
    /// outside gaviero has renamed the file they wrote.
    fn who_left(&self, change: &FileChange) -> Option<&Author> {
        let new = change.after.as_ref().filter(|b| b.size > 0 && change.before.is_none())?;
        let new = new.sha256.as_deref()?;
        let claims = self.snap.writers.iter().zip(&self.authors).flat_map(|(w, author)| {
            w.claims.iter().map(move |claim| (claim, author))
        });
        claims
            .filter(|(claim, _)| claim.after.as_deref() == Some(new))
            .max_by_key(|(claim, _)| claim.at_ns)
            .map(|(_, author)| author)
    }

    /// The versions from `before` to `after`. `None`: far too many.
    fn versions<'c>(
        &self,
        touches: &[Touch<'c>],
        before: Content<'c>,
        after: Content<'c>,
    ) -> Option<Kept<'c>> {
        // A touch says what was there before it, the next one what it left.
        let found = |i: usize| touches.get(i).map_or(after, |t| t.before.flatten());
        let outside = Author::Other(OUTSIDE.into());
        let mut chain = vec![(&outside, found(0), false)];
        let left = |(i, t)| (self.author(t), found(i + 1), t.moved_here);
        chain.extend(touches.iter().enumerate().map(left));
        // Who only opened it made no version.
        let mut last = before;
        chain.retain(|(_, text, _)| std::mem::replace(&mut last, *text) != *text);

        let mut versions = Versions::new(before, |hash| self.text(hash));
        for (n, run) in chain.chunk_by(|(one, ..), (next, ..)| one == next).enumerate() {
            if n >= MAX_RUNS {
                return None;
            }
            let texts: Vec<Content> = run.iter().map(|(_, text, _)| *text).collect();
            let moved_here = run.iter().rposition(|(.., moved_here)| *moved_here);
            versions.add(run[0].0, &texts, moved_here);
        }
        Some(versions.kept())
    }

    /// The content with this hash, from the turn or from a trace.
    fn text(&self, hash: &str) -> Option<Vec<u8>> {
        let mut objects = self.snap.writers.iter().map(|w| w.objects_dir.join(hash));
        let kept = self.store.get(hash).ok();
        kept.or_else(|| objects.find_map(|object| std::fs::read(object).ok()))
    }

    /// Get the content with this hash into the store.
    fn fetch(&self, hash: &str) -> Option<BlobRef> {
        let bytes = self.text(hash)?;
        // Also when it is there already: that keeps it from being collected
        // before the review is saved.
        (self.store.put(&bytes).ok()? == hash).then(|| BlobRef {
            sha256: Some(hash.to_string()),
            size: bytes.len() as u64,
            stored: true,
            mode: None,
        })
    }

    /// `steps` with their contents in the store.
    fn load(&self, change: &FileChange, steps: &[Step]) -> Option<Vec<AuthorStep>> {
        let mut loaded = Vec::with_capacity(steps.len());
        for Step { author, text, moved_here } in steps {
            let after = match text {
                Some(hash) => Some(self.fetch(hash)?),
                None => None,
            };
            loaded.push(AuthorStep { author: author.clone(), after, moved_here: *moved_here });
        }
        // The same content, and the file's mode with it.
        loaded.last_mut()?.after = change.after.clone();
        Some(loaded)
    }
}

/// A folder's line does not say what the file held: what the next one found,
/// or what it had `held` all along.
fn fill<'a>(touches: &mut [Touch<'a>], held: &'a BlobRef) {
    let mut next = content(Some(held)).filter(|_| touches.iter().all(|t| t.dir));
    for t in touches.iter_mut().rev() {
        match (t.dir, t.before) {
            (true, None) => t.before = next,
            // The folder got this name, with the file as it was.
            (true, Some(None)) => continue,
            _ => {}
        }
        next = t.before;
    }
}

/// What the file last held, and who took that away; `touches` are then those
/// that led to it, without the ones that removed it. `None` when that is not
/// known.
fn cut_to_last_text<'a>(touches: &mut Vec<Touch<'a>>) -> Option<(&'a str, Touch<'a>)> {
    let i = touches.iter().rposition(|t| t.before != Some(None))?;
    let last = touches[i];
    touches.truncate(i);
    Some((last.before.flatten()?, last))
}

/// Where the last touch of `older` that is in `past` too stands in both. A
/// folder's touch stands for many files and says nothing.
///
/// Before it, `older` can know of somebody that `past` does not. That is lost,
/// and it takes a file moved to and fro between the same names by several
/// agents (about 1 in 40,000 of the scenes of `long_histories`).
fn last_in_both(past: &[Touch], older: &[Touch]) -> Option<(usize, usize)> {
    let places: HashMap<usize, usize> =
        past.iter().enumerate().filter(|(_, t)| !t.dir).map(|(i, t)| (t.id, i)).collect();
    older.iter().enumerate().rev().find_map(|(i, t)| Some((*places.get(&t.id)?, i)))
}

/// Drop the touches of folders that did not lose their name after all: the
/// next one (`read` after the last) still finds the file.
fn without_failed_renames<'a>(touches: Vec<Touch<'a>>, read: Option<Content>) -> Vec<Touch<'a>> {
    let mut there = matches!(read, Some(Some(_)));
    let mut kept: Vec<Touch> = Vec::with_capacity(touches.len());
    for t in touches.into_iter().rev() {
        if !(there && t.dir && t.before.is_none()) {
            there = matches!(t.before, Some(Some(_)));
            kept.push(t);
        }
    }
    kept.reverse();
    kept
}

/// How many lines `new` has from `old`.
fn lines_from(old: &[u8], new: &[u8]) -> usize {
    let old = lines(old);
    new.split(|b| *b == b'\n').filter(|line| old.contains(line)).count()
}

/// See [`Chains::much_in_common`].
fn have_much_in_common(old: &[u8], new: &[u8]) -> bool {
    let fewest = lines_from(old, old).min(lines_from(new, new));
    fewest > 0 && 2 * lines_from(old, new) >= fewest
}

/// Who wrote each line of a file that went from `before` through `steps`;
/// `None` when a content is missing or no text.
pub(super) fn weave(
    store: &BlobStore,
    before: Option<&BlobRef>,
    steps: &[AuthorStep],
) -> Option<Weave> {
    let text = |side: Option<&BlobRef>| -> Option<Option<String>> {
        let Some(blob) = side else {
            return Some(None);
        };
        let bytes = store.get(blob.sha256.as_deref()?).ok()?;
        String::from_utf8(bytes).ok().filter(|t| !t.contains('\0')).map(Some)
    };
    let mut weave = Weave::new(text(before)?.as_deref());
    for step in steps {
        let (author, after) = (step.author.clone(), text(step.after.as_ref())?);
        match after.as_deref() {
            Some(held) if step.moved_here => weave.moved_here(author, held),
            after => weave.step(author, after),
        }
    }
    Some(weave)
}

/// How often each line is in a text.
type LineCounts<'a> = HashMap<&'a [u8], usize>;

/// A line end stands for the file itself: no line has one in it.
pub(super) fn count_lines(text: &[u8]) -> LineCounts<'_> {
    let mut counts = LineCounts::from([(&b"\n"[..], 1)]);
    text.split(|b| *b == b'\n').for_each(|line| *counts.entry(line).or_default() += 1);
    counts
}

/// `key` and the folders above it.
fn with_folders(key: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(key), |path| path.rfind('/').map(|i| &path[..i]))
}

/// `None` = not known.
fn content(side: Option<&BlobRef>) -> Option<Content<'_>> {
    match side {
        None => Some(None),
        Some(b) => b.sha256.as_deref().map(Some),
    }
}

/// The hashes of what the file held before the turn and what it holds now.
fn texts_of(change: &FileChange) -> Option<(&str, &str)> {
    change.before.as_ref()?.sha256.as_deref().zip(change.after.as_ref()?.sha256.as_deref())
}

fn label(author: &Author) -> Option<&str> {
    match author {
        Author::Own => None,
        Author::Other(label) => Some(label),
    }
}

fn sorted<'a>(authors: impl Iterator<Item = &'a Author>) -> Vec<String> {
    let labels: BTreeSet<&str> = authors.filter_map(label).collect();
    labels.into_iter().map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn_capture::ChangeKind;
    use crate::turn_capture::store::hash_bytes;
    use crate::write_claims::{Claim, WriterKind, WriterRecord};

    const KEY: &str = "/ws/f.txt";

    fn before(text: Option<&str>) -> Before {
        text.map_or(Before::Absent, |t| Before::Hash(hash_bytes(t.as_bytes())))
    }

    fn info(id: &str) -> WriterInfo {
        WriterInfo {
            id: id.into(),
            kind: WriterKind::ChatTurn,
            label: id.into(),
            pid: 1,
            roots: Vec::new(),
            started_ns: 0,
            ended_ns: None,
            conv: None,
            parent: None,
        }
    }

    fn change(
        store: &BlobStore,
        key: &str,
        before: Option<impl AsRef<str>>,
        after: Option<impl AsRef<str>>,
    ) -> FileChange {
        let blob = |text: &str| BlobRef {
            sha256: Some(store.put(text.as_bytes()).unwrap()),
            size: text.len() as u64,
            stored: true,
            mode: Some(0o755),
        };
        FileChange {
            path: key.into(),
            root: "/ws".into(),
            rel: key.trim_start_matches("/ws/").into(),
            kind: ChangeKind::Modified,
            before: before.as_ref().map(|text| blob(text.as_ref())),
            after: after.as_ref().map(|text| blob(text.as_ref())),
            revertible: true,
            binary: after.is_some_and(|text| text.as_ref().contains('\0')),
            overlap_with: vec![],
            maybe_from: vec![],
            shared_with: vec![],
            steps: vec![],
            place: None,
            only_copy_of: None,
        }
    }

    /// Decide a change from "0" to `after` of a turn that ran from 0 and read
    /// its files from 100 on. `touches`: who, what was there, when.
    fn decide(after: &str, touches: &[(&str, Before, i64)]) -> Traced {
        decide_with(after, touches, None)
    }

    /// `claimed`: when "b" said that it had written the file.
    fn decide_with(
        after: &str,
        touches: &[(&str, Before, i64)],
        claimed: Option<i64>,
    ) -> Traced {
        let tmp = tempfile::tempdir().unwrap();
        let store = BlobStore::new(tmp.path().join("objects"));
        let writer = |id: &str| WriterRecord {
            info: info(id),
            effective_end_ns: None,
            claims: claimed
                .filter(|_| id == "b")
                .map(|at_ns| Claim { key: KEY.into(), before: Before::Unknown, after: None, at_ns })
                .into_iter()
                .collect(),
            trace: touches
                .iter()
                .filter(|(who, ..)| *who == id)
                .map(|(_, before, at_ns)| TraceLine::Touch {
                    key: KEY.into(),
                    before: before.clone(),
                    dir: false,
                    stored: true,
                    from: None,
                    made_ns: None,
                    at_ns: *at_ns,
                })
                .collect(),
            objects_dir: tmp.path().join("kept"),
        };
        std::fs::create_dir(tmp.path().join("kept")).unwrap();
        let texts = (0..200).map(|n| n.to_string());
        for text in texts.chain(["0\n1".to_string(), "0\n2".to_string()]) {
            std::fs::write(tmp.path().join("kept").join(hash_bytes(text.as_bytes())), &text)
                .unwrap();
        }
        let snap = JournalSnapshot { writers: ["own", "b", "c"].map(writer).into(), earlier: vec![] };
        let change = change(&store, KEY, Some("0"), Some(after));
        let own = &snap.writers[0].info;
        let traced = Chains::new(&snap, &store, own, 0, 100, &|_| Before::Absent).decide(KEY, &change);
        if let Traced::Shared { steps, .. } = &traced
            && let Some(last) = steps.last()
        {
            assert_eq!(last.after, change.after, "with the file's mode");
        }
        traced
    }

    fn at(who: &'static str, text: &str, at_ns: i64) -> (&'static str, Before, i64) {
        (who, before(Some(text)), at_ns)
    }

    fn whole() -> Traced {
        Traced::Shared { with: vec!["b".into()], steps: vec![] }
    }

    #[test]
    fn texts_in_any_script_have_lines_in_common() {
        let common = |old: &str, new: &str| have_much_in_common(old.as_bytes(), new.as_bytes());
        assert!(common("первая\nвторая\n", "первая\nдругая\n"));
        assert!(!common("первая\n{\n}\n", "другая\n{\n}\n"), "a brace says nothing");
    }

    #[test]
    fn a_write_that_found_what_the_turn_read_came_later() {
        // Read at 120, between the two.
        assert_eq!(decide("1", &[at("own", "0", 10), at("b", "1", 130)]), Traced::Own);
        // Read after the other's write.
        let Traced::Shared { steps, .. } = decide("2", &[at("own", "0", 10), at("b", "1", 110)])
        else {
            panic!("both are in the file");
        };
        assert_eq!(steps.len(), 2);
    }

    /// Its writer has no trace, so the claim is all there is.
    #[test]
    fn a_claim_made_while_the_turn_reads_its_files_counts() {
        assert_eq!(decide_with("2", &[at("own", "0", 10)], Some(110)), whole());
        assert_eq!(decide_with("2", &[], Some(110)), Traced::Foreign("b".into()));
    }

    #[test]
    fn a_version_that_comes_back_undoes_what_came_since() {
        // The turn took back what the other one had changed, and vice versa.
        let own = [at("own", "0", 1), at("b", "1", 2), at("own", "2", 3)];
        assert_eq!(decide("1", &own), Traced::Own);
        let other = [at("b", "0", 1), at("own", "1", 2), at("b", "2", 3)];
        assert_eq!(decide("1", &other), Traced::Foreign("b".into()));
        // One that only opened the file last did not change it.
        let opened = [at("own", "0", 1), at("own", "0", 2), at("b", "0", 3), at("own", "1", 4)];
        assert_eq!(decide("1", &opened), Traced::Foreign("b".into()));
    }

    #[test]
    fn what_was_undone_before_does_not_count() {
        let undone = [at("b", "0", 1), at("b", "5", 2), at("own", "0", 3)];
        assert_eq!(decide("1", &undone), Traced::Own);
        // The other's two steps are gone, and so is the turn's own.
        let own_undone = [at("own", "0", 1), at("own", "1", 2), at("b", "0", 3)];
        assert_eq!(decide("2", &own_undone), Traced::Foreign("b".into()));
    }

    #[test]
    fn what_was_taken_away_and_put_back_keeps_its_author() {
        let stashed = [at("own", "0", 1), at("b", "1", 2), at("b", "0", 3)];
        assert_eq!(decide("1", &stashed), Traced::Own);
        let stashed = [at("b", "0", 1), at("own", "1", 2), at("own", "0", 3)];
        assert_eq!(decide("1", &stashed), Traced::Foreign("b".into()));
        // Another change came before it was put back.
        let changed = [("own", "0"), ("b", "0\n1"), ("b", "0"), ("b", "0\n2")];
        let both = decide_in_order("0\n1\n2", &changed);
        assert!(matches!(both, Traced::Shared { steps, .. } if steps.len() == 2));
    }

    /// `touches`: who, and what was there; one after the other.
    fn decide_in_order(after: &str, touches: &[(&'static str, &str)]) -> Traced {
        let touches: Vec<_> = (1..).zip(touches).map(|(n, (who, text))| at(who, text, n)).collect();
        decide(after, &touches)
    }

    #[test]
    fn a_version_comes_back_with_those_who_made_it() {
        // Another one undid the turn's change, and a third put it back.
        let own = [("own", "0"), ("b", "1"), ("c", "0")];
        assert_eq!(decide_in_order("1", &own), Traced::Own);
        // There was another version in between.
        let own = [("own", "0"), ("b", "1"), ("c", "0"), ("b", "5")];
        assert_eq!(decide_in_order("1", &own), Traced::Own);
        // Both had a part in the version that came back.
        let both = [("b", "0"), ("own", "3"), ("c", "4"), ("b", "0")];
        let Traced::Shared { with, steps } = decide_in_order("4", &both) else {
            panic!("two wrote it");
        };
        assert_eq!(with, ["b"]);
        let authors: Vec<_> = steps.iter().map(|s| &s.author).collect();
        assert_eq!(authors, [&Author::Other("b".into()), &Author::Own]);
        // Nothing of it is the turn's.
        let others = [("b", "0"), ("own", "1"), ("c", "2"), ("own", "0"), ("c", "2")];
        assert_eq!(decide_in_order("1", &others), Traced::Foreign("b".into()));
    }

    /// The one who wrote it may have ended while it was not in the file, and
    /// then no other review shows it.
    #[test]
    fn who_puts_back_what_was_undone_is_shown_it() {
        let put_back = [("b", "0"), ("c", "1"), ("own", "0")];
        let expected = Traced::Shared { with: vec!["b".into(), "c".into()], steps: vec![] };
        assert_eq!(decide_in_order("1", &put_back), expected);
        let put_back = [("b", "0"), ("c", "1"), ("b", "2"), ("own", "0")];
        assert_eq!(decide_in_order("1", &put_back), expected);
        // It was not undone: the turn's agent only took away what came later.
        let later = [("b", "0"), ("c", "1"), ("own", "2")];
        assert_eq!(decide_in_order("1", &later), Traced::Foreign("b".into()));
    }

    #[test]
    fn a_version_somebody_took_back_themselves_is_of_who_makes_it_again() {
        let theirs = [("own", "0"), ("own", "1"), ("b", "0")];
        assert_eq!(decide_in_order("1", &theirs), Traced::Foreign("b".into()));
        let own = [("b", "0"), ("b", "1"), ("own", "0")];
        assert_eq!(decide_in_order("1", &own), Traced::Own);
    }

    /// The same when others had ended without it, with their last look at it.
    #[test]
    fn who_brings_back_what_no_other_review_shows_is_shown_it() {
        let whole = |with: &[&str]| Traced::Shared {
            with: with.iter().map(|who| who.to_string()).collect(),
            steps: vec![],
        };
        let of_b = || Traced::Foreign("b".into());
        // Undone by the turn itself, by a third one, and made anew.
        let itself = [("b", "1b 2 3 4 5"), ("own", "1 2 3 4 5"), ("own", "1b 2 3 4 5")];
        let third = [("b", "1b 2 3 4 5"), ("c", "2 3 4 5"), ("own", "1b 2 3 4 5")];
        let twice = [("b", "1 1 2 3 4 5"), ("own", "1 2 3 4 5"), ("own", "1 1 2 3 4 5")];
        for (made, with) in [(itself, &["b"][..]), (third, &["b", "c"]), (twice, &["b"])] {
            assert_eq!(decide_ended(&made, &[]), of_b(), "both are at work");
            assert_eq!(decide_ended(&made, &[("b", 1)]), of_b(), "it was there: {made:?}");
            assert_eq!(decide_ended(&made, &[("b", 2)]), whole(with), "{made:?}");
            assert_eq!(decide_ended(&made, &[("b", 3)]), of_b(), "it was there again: {made:?}");
        }
        // Somebody else brought it back, and the turn only something else.
        let by_c = [
            ("own", "1 2 3 4 5x"), ("b", "1b 2 3 4 5x"), ("c", "1 2 3 4 5x"), ("c", "1b 2 3 4 5x"),
            ("own", "1b 2 3 4 5"),
        ];
        assert_eq!(decide_ended(&by_c, &[("b", 3)]), of_b());
        // What it brought back is not in the file now.
        let gone = [("b", "1b 2 3 4 5b"), ("own", "1 2 3 4 5b"), ("own", "1b 2 3 4 5b"), ("own", "1 2 3 4 5b")];
        assert_eq!(decide_ended(&gone, &[("b", 2)]), of_b());
    }

    /// What was in the file when a turn began is no change in its review.
    #[test]
    fn who_made_what_another_turn_began_with_is_shown_it() {
        let whole = |with: &[&str]| Traced::Shared {
            with: with.iter().map(|who| who.to_string()).collect(),
            steps: vec![],
        };
        let of_b = || Traced::Foreign("b".into());
        let began = |made: &[(&str, &str)], b: usize| decide_turns(made, &[("b", b, None)]).0;
        // The turn made it and took it back, and "b" made it again.
        let again = [("own", "1x 2 3 4 5"), ("own", "1 2 3 4 5"), ("b", "1x 2 3 4 5")];
        assert_eq!(began(&again, 0), of_b(), "its review shows it");
        assert_eq!(began(&again, 1), whole(&["b"]));
        assert_eq!(began(&again, 2), of_b(), "its review shows it: it was gone again");
        assert_eq!(decide_turns(&again, &[("b", 1, Some(3))]).0, whole(&["b"]));
        // A line taken out, with "b" changing another one.
        let gone = [("own", "2 3 4 5"), ("own", "1 2 3 4 5"), ("b", "2 3 4 5b")];
        assert_eq!(began(&gone, 0), of_b());
        assert_eq!(began(&gone, 1), whole(&["b"]));
        // Twice: only the turn can show it.
        let twice = [&again[..], &[("own", "1 2 3 4 5"), ("own", "1x 2 3 4 5")]].concat();
        assert_eq!(decide_turns(&twice, &[("b", 1, Some(3))]).0, whole(&["b"]));
        // "c" had made it: then it is for the review of "c".
        let by_c = [("own", "1 2 3 4 5x"), ("c", "1c 2 3 4 5"), ("c", "1 2 3 4 5"), ("b", "1c 2 3 4 5")];
        assert_eq!(began(&by_c, 2), of_b());
        // The two have nothing in common but an empty line or a brace.
        let braces = [("own", "1 2 3 4 5 x } "), ("own", "1 2 3 4 5"), ("b", "1 2 3 4 5 y } ")];
        assert_eq!(began(&braces, 1), of_b());
    }

    /// [`decide_lines`] when some ended after so many of the changes.
    fn decide_ended(made: &[(&str, &str)], ended: &[(&str, usize)]) -> Traced {
        let turns: Vec<_> = ended.iter().map(|(who, after)| (*who, 0, Some(*after))).collect();
        decide_turns(made, &turns).0
    }

    /// A file of the five lines `1` to `5`, and what everyone made of it.
    fn decide_lines(made: &[(&str, &str)]) -> (Traced, Option<String>) {
        decide_turns(made, &[])
    }

    /// `turns`: who began and ended after how many of the changes. The others
    /// began at once and are still at work.
    fn decide_turns(
        made: &[(&str, &str)],
        turns: &[(&str, usize, Option<usize>)],
    ) -> (Traced, Option<String>) {
        let tmp = tempfile::tempdir().unwrap();
        let store = BlobStore::new(tmp.path().join("objects"));
        let mut scene = Scene::new(0);
        let start = "1\n2\n3\n4\n5\n".to_string();
        scene.files.insert("/ws/f", start.clone());
        let index = |who: &str| ["own", "b", "c"].iter().position(|name| *name == who).unwrap();
        for (who, text) in made {
            scene.touch(index(who), "/ws/f", None);
            scene.files.insert("/ws/f", format!("{}\n", text.replace(' ', "\n")));
        }
        let mut snap = scene.snapshot(tmp.path());
        for (who, began, ended) in turns {
            // One tick per change.
            let info = &mut snap.writers[index(who)].info;
            (info.started_ns, info.ended_ns) = (*began as i64, ended.map(|after| after as i64));
        }
        let change = change(&store, "/ws/f", Some(&start), scene.files.get("/ws/f"));
        let now = |key: &str| scene.now_in(key);
        let chains = Chains::new(&snap, &store, &snap.writers[0].info, 0, i64::MAX, &now);
        let traced = chains.decide("/ws/f", &change);
        let rejected = match &traced {
            Traced::Shared { steps, .. } if !steps.is_empty() => {
                let weave = weave(&store, change.before.as_ref(), steps).unwrap();
                weave.without_own().ok().flatten().map(|text| text.trim_end().replace('\n', " "))
            }
            _ => None,
        };
        (traced, rejected)
    }

    #[test]
    fn a_change_that_comes_back_in_a_file_that_moved_on_is_of_who_made_it() {
        // Undone, another line changed, and put back.
        let undone = [("own", "1x 2 3 4 5"), ("b", "1 2 3 4 5"), ("c", "1 2 3 4 5c")];
        let (traced, _) = decide_lines(&undone);
        assert_eq!(traced, Traced::Foreign("c".into()));
        let back = [&undone[..], &[("b", "1x 2 3 4 5c")]].concat();
        let (traced, rejected) = decide_lines(&back);
        assert!(matches!(traced, Traced::Shared { with, .. } if with == ["c"]));
        assert_eq!(rejected.as_deref(), Some("1 2 3 4 5c"));
        // The same with a line that was only removed.
        let removed = [("own", "2 3 4 5"), ("b", "1 2 3 4 5"), ("c", "1 2 3 4 5c"), ("b", "2 3 4 5c")];
        let (traced, rejected) = decide_lines(&removed);
        assert!(matches!(traced, Traced::Shared { with, .. } if with == ["c"]));
        assert_eq!(rejected.as_deref(), Some("1 2 3 4 5c"));

        // Another one had rewritten the turn's line, and that was taken back
        // when the turn had gone on.
        let rewritten =
            [("own", "1x 2 3 4 5"), ("b", "1b 2 3 4 5"), ("own", "1b 2 3 4 5x"), ("c", "1x 2 3 4 5x")];
        assert_eq!(decide_lines(&rewritten).0, Traced::Own);

        // Two had a part in what was undone.
        let two = [("own", "1x 2 3 4 5"), ("b", "1x 2b 3 4 5"), ("c", "1 2 3 4 5")];
        let two = [&two[..], &[("c", "1 2 3 4 5c"), ("b", "1 2 3b 4 5c"), ("c", "1x 2b 3b 4 5c")]].concat();
        let (traced, rejected) = decide_lines(&two);
        assert!(matches!(traced, Traced::Shared { with, .. } if with == ["b", "c"]));
        assert_eq!(rejected.as_deref(), Some("1 2b 3b 4 5c"));
    }

    /// Whoever makes that text again made what is new in it.
    #[test]
    fn a_text_that_its_author_went_on_from_is_not_theirs_alone() {
        let made_again = [
            // One of two lines taken back, and changed once more.
            (["1x 2 3 4 5y", "1 2 3 4 5y"], "1x 2 3 4 5y", Some("1 2 3 4 5y")),
            // A line removed, another one added, and the first put back.
            (["2 3 4 5", "1 2 3 4 5y"], "2 3 4 5y", Some("1 2 3 4 5y")),
            (["0 2 3 4 5", "0 1 2 3 4 5"], "0 2 3 4 5", Some("0 1 2 3 4 5")),
            // The first value once more, after the second one. What "b" had
            // there is not in the file, so there is nothing to go back to.
            (["1x 2 3 4 5", "1y 2 3 4 5"], "1x 2 3 4 5", None),
        ];
        for ([first, then], again, without) in made_again {
            let (traced, rejected) = decide_lines(&[("b", first), ("b", then), ("own", again)]);
            assert!(matches!(&traced, Traced::Shared { with, .. } if with == &["b"]), "{again}: {traced:?}");
            assert_eq!(rejected.as_deref(), without, "{again}");
            // And whoever made it first still sees that it is their file, too.
            let (traced, _) = decide_lines(&[("own", first), ("own", then), ("b", again)]);
            assert!(matches!(&traced, Traced::Shared { with, .. } if with == &["b"]), "{again}: {traced:?}");
        }
    }

    #[test]
    fn who_undoes_only_the_last_change_of_another_one_leaves_the_others_theirs() {
        let twice = [("own", "1x 2 3 4 5"), ("own", "1x 2 3 4 5x"), ("b", "1x 2 3 4 5")];
        assert_eq!(decide_lines(&twice).0, Traced::Own);
        let more = [&twice[..], &[("c", "1x 2 3c 4 5")]].concat();
        let (traced, rejected) = decide_lines(&more);
        assert!(matches!(traced, Traced::Shared { with, .. } if with == ["c"]), "{rejected:?}");
        assert_eq!(rejected.as_deref(), Some("1 2 3c 4 5"));
        // Who undid it has no part in the file.
        let twice = [("b", "1x 2 3 4 5"), ("b", "1x 2 3 4 5x"), ("own", "1x 2 3 4 5")];
        assert_eq!(decide_lines(&twice).0, Traced::Foreign("b".into()));
    }

    #[test]
    fn who_puts_a_change_back_in_a_file_that_moved_on_is_shown_it() {
        let undone = [("b", "1b 2 3 4 5"), ("c", "1 2 3 4 5"), ("c", "1 2 3 4 5c")];
        let put_back = [&undone[..], &[("own", "1b 2 3 4 5c")]].concat();
        let expected = Traced::Shared { with: vec!["b".into(), "c".into()], steps: vec![] };
        assert_eq!(decide_lines(&put_back).0, expected);
        // With a change of its own, that is all a reject takes back.
        let and_more = [&put_back[..], &[("own", "1b 2 3x 4 5c")]].concat();
        let (traced, rejected) = decide_lines(&and_more);
        assert!(matches!(traced, Traced::Shared { with, .. } if with == ["b", "c"]));
        assert_eq!(rejected.as_deref(), Some("1b 2 3 4 5c"));
        // Its author had undone it: then it is the turn's.
        let given_up = [("b", "1b 2 3 4 5"), ("c", "1b 2 3 4 5c"), ("b", "1 2 3 4 5c")];
        for (more, after) in [("1 2 3 4 5c", "1b 2 3 4 5c"), ("1 2 3c 4 5c", "1b 2 3c 4 5c")] {
            let (traced, rejected) = decide_lines(&[&given_up[..], &[("c", more), ("own", after)]].concat());
            assert!(matches!(traced, Traced::Shared { with, .. } if with == ["c"]));
            assert_eq!(rejected.as_deref(), Some(more));
        }
    }

    #[test]
    fn who_goes_on_from_a_version_they_put_back_made_only_what_is_new() {
        // Two lines each: what "b" put back is of the turn, the rest of "b".
        let own = [("own", "0"), ("b", "1"), ("c", "0"), ("c", "1")];
        let Traced::Shared { with, steps } = decide_in_order("1\n7", &own) else {
            panic!("the first line is the turn's");
        };
        assert_eq!(with, ["c"]);
        let authors: Vec<_> = steps.iter().map(|s| &s.author).collect();
        assert_eq!(authors, [&Author::Own, &Author::Other("c".into())]);
    }

    /// Three agents at work in a few files that they edit, replace, move,
    /// remove and put back to an earlier text, in the ways programs do. Every
    /// line is there once and starts with the name of who wrote it (`0` =
    /// before the turns).
    struct Scene {
        seed: u64,
        now: i64,
        files: std::collections::BTreeMap<&'static str, String>,
        /// What each file held since it has its name, and who made it that:
        /// the present text is the last.
        texts: HashMap<&'static str, Vec<(usize, String)>>,
        /// Contents by hash.
        contents: HashMap<String, String>,
        traces: [Vec<TraceLine>; 3],
        /// Lines that whoever wrote them has removed.
        given_up: HashSet<String>,
        /// When each turn began.
        started: [i64; 3],
        /// Whose turns have begun and not ended.
        running: Vec<usize>,
        /// When the others ended.
        ended: [Option<i64>; 3],
        /// For a failure: who was about to change what, and what it held.
        story: String,
    }

    const NAMES: [&str; 5] = ["/ws/f", "/ws/g", "/ws/h", "/ws/f.bak", "/ws/old"];
    const NOBODY: usize = 3;

    impl Scene {
        fn new(seed: u64) -> Self {
            let text = |key| (1..=5).map(|n| format!("0-{key}-{n}\n")).collect();
            Self {
                seed,
                now: 0,
                files: NAMES[..3].iter().map(|key| (*key, text(*key))).collect(),
                texts: NAMES[..3].iter().map(|key| (*key, vec![(NOBODY, text(*key))])).collect(),
                contents: HashMap::new(),
                traces: Default::default(),
                given_up: HashSet::new(),
                started: [0; 3],
                running: vec![0, 1, 2],
                ended: [None; 3],
                story: String::new(),
            }
        }

        /// What the agents' traces say, with the contents in `kept`.
        fn snapshot(&self, kept: &std::path::Path) -> JournalSnapshot {
            for (hash, text) in &self.contents {
                std::fs::write(kept.join(hash), text).unwrap();
            }
            let writer = |(who, id): (usize, &str)| WriterRecord {
                info: WriterInfo {
                    started_ns: self.started[who],
                    ended_ns: self.ended[who],
                    ..info(id)
                },
                effective_end_ns: None,
                claims: Vec::new(),
                trace: self.traces[who].clone(),
                objects_dir: kept.to_path_buf(),
            };
            JournalSnapshot {
                writers: ["a", "b", "c"].into_iter().enumerate().map(writer).collect(),
                earlier: vec![],
            }
        }

        /// Who changed what is under the name `key`, from what to what. What
        /// one of them did before the next one came is one change.
        fn made(&self, key: &str) -> Vec<(usize, Option<&String>, Option<&String>)> {
            let mut touches: Vec<(i64, usize, Option<&String>)> = Vec::new();
            for (who, trace) in self.traces.iter().enumerate() {
                for line in trace {
                    let TraceLine::Touch { key: of, before, at_ns, .. } = line else { continue };
                    if of == key {
                        let found = match before {
                            Before::Hash(hash) => Some(&self.contents[hash]),
                            _ => None,
                        };
                        touches.push((*at_ns, who, found));
                    }
                }
            }
            touches.sort_by_key(|(at_ns, ..)| *at_ns);
            let mut made: Vec<(usize, Option<&String>, Option<&String>)> = Vec::new();
            for (_, who, found) in touches {
                match made.last_mut() {
                    Some(last) if last.0 == who => {}
                    last => {
                        if let Some(last) = last {
                            last.2 = found;
                        }
                        made.push((who, found, None));
                    }
                }
            }
            if let Some(last) = made.last_mut() {
                last.2 = self.files.get(key);
            }
            made
        }

        /// One of those whose turn has not ended.
        fn anyone(&mut self) -> usize {
            let i = self.pick(self.running.len());
            self.running[i]
        }

        fn pick(&mut self, n: usize) -> usize {
            self.seed = self.seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.seed >> 33) as usize % n
        }

        /// What the turn lists when it reads its files.
        fn now_in(&self, key: &str) -> Before {
            before(self.files.get(key).map(String::as_str))
        }

        fn state(&mut self, key: &str) -> Before {
            let Some(text) = self.files.get(key).cloned() else { return Before::Absent };
            let hash = hash_bytes(text.as_bytes());
            self.contents.insert(hash.clone(), text);
            Before::Hash(hash)
        }

        fn touch(&mut self, who: usize, key: &str, from: Option<&str>) {
            self.now += 1;
            let line = TraceLine::Touch {
                key: key.into(),
                before: self.state(key),
                dir: false,
                stored: true,
                from: from.map(str::to_string),
                made_ns: None,
                at_ns: self.now,
            };
            self.traces[who].push(line);
            let (who, held) = (["a", "b", "c"][who], self.files.get(key).map(|t| t.replace('\n', " ")));
            self.story += &format!("{} {who}: {key} from {from:?}, held {held:?}\n", self.now);
        }

        fn rename(&mut self, who: usize, from: &'static str, to: &'static str) {
            self.touch(who, from, None);
            self.touch(who, to, Some(from));
            let text = self.files.remove(from).unwrap();
            let author = self.texts.remove(from).map_or(who, |texts| texts.last().unwrap().0);
            self.texts.insert(to, vec![(author, text.clone())]);
            self.files.insert(to, text);
        }

        fn remove(&mut self, who: usize, key: &'static str) {
            self.touch(who, key, None);
            self.texts.remove(key);
            self.files.remove(key);
        }

        /// `text` with a line added, replaced or removed.
        fn edited(&mut self, who: usize, text: &str) -> String {
            let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
            self.now += 1;
            let new = format!("{}-{}", ["a", "b", "c"][who], self.now);
            let at = self.pick(lines.len() + 1);
            match self.pick(4) {
                0 if at < lines.len() => drop(lines.remove(at)),
                1 if at < lines.len() => lines[at] = new,
                _ => lines.insert(at, new),
            }
            lines.iter().map(|l| format!("{l}\n")).collect()
        }

        /// An earlier text of the file `key` that somebody else has found
        /// there, so that it can be put back. Not one with a line that is in
        /// another file now, or that its own author has removed: the line then
        /// is not of the one whose name it has.
        fn earlier(&mut self, key: &str) -> Option<String> {
            let texts = self.texts.get(key)?.clone();
            let found = texts.windows(2).filter(|next| next[0].0 != next[1].0).map(|next| &next[0].1);
            let fitting: Vec<&String> = found.filter(|text| self.can_come_back(key, text)).collect();
            let one = self.pick(fitting.len().max(1));
            fitting.get(one).map(|text| text.to_string())
        }

        /// No line that would be back in `key` is in another file now, or was
        /// removed by its own author.
        fn can_come_back(&self, key: &str, text: &str) -> bool {
            let has = |text: &str, line: &str| text.lines().any(|l| l == line);
            let elsewhere = |line: &str| {
                self.files.iter().any(|(other, text)| *other != key && has(text, line))
            };
            let texts = &self.texts[key];
            let removed_by_its_author = |line: &str| {
                let i = texts.iter().rposition(|(_, text)| has(text, line)).unwrap();
                let who = texts[i + 1].0;
                self.given_up.contains(line)
                    || line.starts_with(["a-", "b-", "c-"].get(who).unwrap_or(&"-"))
            };
            let present = &self.files[key];
            let mut gone = text.lines().filter(|line| !has(present, line));
            text != present && gone.all(|l| !elsewhere(l) && !removed_by_its_author(l))
        }

        /// [`Self::step`], and keep the lines that whoever wrote them removed.
        fn play(&mut self) {
            let lines = |scene: &Self| -> HashSet<String> {
                scene.files.values().flat_map(|text| text.lines()).map(str::to_string).collect()
            };
            let (before, touched) = (lines(self), self.traces.each_ref().map(Vec::len));
            self.step();
            let after = lines(self);
            for (who, name) in ["a-", "b-", "c-"].iter().enumerate() {
                if self.traces[who].len() > touched[who] {
                    let removed = before.difference(&after).filter(|line| line.starts_with(name));
                    self.given_up.extend(removed.cloned());
                }
            }
        }

        /// The file `key` without what one of the agents did to it, as a
        /// reject in a review leaves it.
        fn without_one(&mut self, key: &str) -> Option<String> {
            let rejected = self.pick(3);
            let texts = self.texts.get(key)?;
            let mut weave = Weave::new(Some(&texts[0].1));
            for (who, text) in &texts[1..] {
                let author = match *who == rejected {
                    true => Author::Own,
                    false => Author::Other(who.to_string()),
                };
                weave.step(author, Some(text));
            }
            weave.without_own().ok()?.filter(|text| self.can_come_back(key, text))
        }

        fn step(&mut self) {
            const TMP: &str = "/ws/tmp";
            let who = self.anyone();
            let key = NAMES[self.pick(NAMES.len())];
            let Some(text) = self.files.get(key).cloned() else {
                self.touch(who, key, None);
                let text = self.edited(who, "");
                self.texts.insert(key, vec![(who, text.clone())]);
                self.files.insert(key, text);
                return;
            };
            let how = self.pick(11);
            if how >= 9 {
                let back = if how == 9 { self.earlier(key) } else { self.without_one(key) };
                if let Some(text) = back {
                    self.touch(who, key, None);
                    self.texts.get_mut(key).unwrap().push((who, text.clone()));
                    self.files.insert(key, text);
                }
                return;
            }
            if how < 6 {
                let new = self.edited(who, &text);
                let mut texts = self.texts[key].clone();
                texts.push((who, new.clone()));
                if how < 2 {
                    self.touch(who, key, None);
                    self.files.insert(key, new);
                    self.texts.insert(key, texts);
                    return;
                }
                self.touch(who, TMP, None);
                self.files.insert(TMP, new);
                match how {
                    2 | 3 => {}
                    4 => self.remove(who, key),
                    // `sed -i.bak`, and what was there is gone.
                    _ if key != "/ws/f.bak" => {
                        if self.files.contains_key("/ws/f.bak") {
                            self.remove(who, "/ws/f.bak");
                        }
                        self.rename(who, key, "/ws/f.bak");
                    }
                    _ => {}
                }
                self.rename(who, TMP, key);
                self.texts.insert(key, texts);
                if how == 5 && self.pick(2) == 0 && self.files.contains_key("/ws/f.bak") {
                    self.remove(who, "/ws/f.bak");
                }
                return;
            }
            match how {
                6 => self.remove(who, key),
                _ => {
                    let to = NAMES[self.pick(NAMES.len())];
                    if to == key {
                        return;
                    }
                    if self.files.contains_key(to) {
                        self.remove(who, to);
                    }
                    self.rename(who, key, to);
                    // Changed there, by anyone, and back again.
                    if how == 8 {
                        let other = self.anyone();
                        let new = self.files[to].clone();
                        let new = self.edited(other, &new);
                        self.touch(other, to, None);
                        self.texts.insert(to, vec![(other, new.clone())]);
                        self.files.insert(to, new);
                        self.rename(who, to, key);
                    }
                }
            }
        }
    }

    #[test]
    fn no_review_and_no_reject_loses_a_line_of_another_agent() {
        let (_, shared, taken_apart) = play(1..=400, 10);
        println!("{taken_apart} of {shared} shared files could be taken apart");
        assert!(taken_apart > 200, "{taken_apart} of {shared}");
    }

    /// Scenes of `long_histories` in which another file was followed than the one
    /// that has the name: the backup of an edit, or one that had the name before
    /// the file came back.
    #[test]
    fn a_file_that_goes_on_from_the_old_one_is_not_taken_for_another() {
        for seed in [280, 12_525, 15_762, 29_732, 36_197, 36_223] {
            play(seed..=seed, 45);
        }
    }

    /// Then those who only knew it under an older name are named too.
    #[test]
    fn a_file_made_again_very_often_is_shared_as_a_whole() {
        let (tmp, mut scene) = (tempfile::tempdir().unwrap(), Scene::new(0));
        let old = scene.files["/ws/f"].clone();
        scene.touch(1, "/ws/g", None);
        scene.files.insert("/ws/g", "b-1\n".into());
        scene.remove(0, "/ws/f");
        scene.rename(0, "/ws/g", "/ws/f");
        for n in 0..4 * MAX_LIVES {
            scene.remove(0, "/ws/f");
            scene.touch(0, "/ws/f", None);
            scene.files.insert("/ws/f", format!("a-{n}\n"));
        }
        let store = BlobStore::new(tmp.path().join("objects"));
        let snap = scene.snapshot(tmp.path());
        let now = |key: &str| scene.now_in(key);
        let chains = Chains::new(&snap, &store, &snap.writers[0].info, 0, i64::MAX, &now);
        let change = change(&store, "/ws/f", Some(&old), scene.files.get("/ws/f"));
        assert_eq!(chains.decide("/ws/f", &change), whole());
    }

    #[test]
    #[ignore = "25 s on six cores; for changes to how a file's past is worked out"]
    fn long_histories() {
        let first: u64 = std::env::var("SEED").map_or(1, |s| s.parse().unwrap());
        std::thread::scope(|scope| {
            for start in (first..first + 30_000).step_by(5_000) {
                scope.spawn(move || println!("{:?}", play(start..=start + 4_999, 45)));
            }
        });
    }

    /// Each seed plays one scene of 3 to 3 + `longest` steps, and every agent
    /// reviews it. How many files were shared as a whole, how many by lines,
    /// and how many of those a reject could take apart.
    fn play(seeds: std::ops::RangeInclusive<u64>, longest: u64) -> (usize, usize, usize) {
        let tmp = tempfile::tempdir().unwrap();
        let store = BlobStore::new(tmp.path().join("objects"));
        let kept = tmp.path().join("kept");
        std::fs::create_dir(&kept).unwrap();
        let (mut whole, mut shared, mut taken_apart) = (0, 0, 0);
        for seed in seeds {
            let mut scene = Scene::new(seed);
            let before = scene.files.clone();
            for _ in 0..3 + seed % longest {
                scene.play();
            }
            let snap = scene.snapshot(&kept);
            let now = |key: &str| scene.now_in(key);
            for own in &snap.writers {
                let chains = Chains::new(&snap, &store, &own.info, 0, i64::MAX, &now);
                let is_own = |line: &&str| line.starts_with(&format!("{}-", own.info.id));
                for key in NAMES {
                    let (old, new) = (before.get(key), scene.files.get(key));
                    if old == new {
                        continue;
                    }
                    let change = change(&store, key, old, new);
                    let lines: Vec<&str> = new.map_or(vec![], |t| t.lines().collect());
                    let others: Vec<&str> =
                        lines.iter().copied().filter(|l| !is_own(l) && !l.starts_with('0')).collect();
                    let story = &scene.story;
                    let told =
                        || format!("seed {seed}, turn {}, {key}: {lines:?}\n{story}", own.info.id);
                    match chains.decide(key, &change) {
                        Traced::Foreign(_) => {
                            assert!(!lines.iter().any(is_own), "left out: {}", told());
                        }
                        Traced::Own => assert!(others.is_empty(), "taken for its own: {}", told()),
                        // As a whole, after very many moves.
                        Traced::Shared { with, steps } if steps.is_empty() => {
                            whole += 1;
                            let named = |l: &&str| with.iter().any(|who| l.starts_with(who));
                            assert!(others.iter().all(named), "{with:?}, {}", told());
                        }
                        Traced::Shared { steps, .. } => {
                            shared += 1;
                            let weave = weave(&store, change.before.as_ref(), &steps)
                                .unwrap_or_else(|| panic!("not known: {}", told()));
                            let Ok(left) = weave.without_own() else { continue };
                            taken_apart += 1;
                            let left = left.unwrap_or_default();
                            let left: Vec<&str> = left.lines().collect();
                            assert!(!left.iter().any(is_own), "still there: {left:?}, {}", told());
                            assert!(others.iter().all(|l| left.contains(l)), "{left:?}, {}", told());
                        }
                    }
                }
            }
        }
        (whole, shared, taken_apart)
    }

    /// The agents end one after the other, and each reviews what is in the
    /// files then. A line that came into a file or left it is in a review.
    #[test]
    fn what_is_in_the_files_at_the_end_is_in_a_review() {
        assert_eq!(play_with_early_ends(1..=1_000, 10, false), Vec::<String>::new());
    }

    /// The same when some begin later. Their reviews compare with what was in
    /// the files then, so a line has to be in a review only when that of
    /// somebody who made it, or took it out, compares two texts that differ in
    /// it.
    #[test]
    fn what_an_agent_made_is_in_a_review_when_others_begin_later() {
        assert_eq!(play_with_early_ends(2_001..=3_000, 10, true), Vec::<String>::new());
    }

    /// `LATE=1`: some begin later.
    #[test]
    #[ignore = "for changes to how a file's past is worked out"]
    fn long_histories_with_early_ends() {
        let first: u64 = std::env::var("SEED").map_or(1, |s| s.parse().unwrap());
        let late = std::env::var("LATE").is_ok();
        let untold = std::thread::scope(|scope| {
            let parts = (first..first + 30_000).step_by(5_000);
            let parts = parts.map(|start| {
                scope.spawn(move || play_with_early_ends(start..=start + 4_999, 45, late))
            });
            let parts: Vec<_> = parts.collect();
            parts.into_iter().flat_map(|part| part.join().unwrap()).collect::<Vec<_>>()
        });
        println!("{} lines in no review", untold.len());
        assert!(untold.is_empty(), "{}", untold[0]);
    }

    /// What no review tells.
    fn play_with_early_ends(
        seeds: std::ops::RangeInclusive<u64>,
        longest: u64,
        late: bool,
    ) -> Vec<String> {
        let tmp = tempfile::tempdir().unwrap();
        let store = BlobStore::new(tmp.path().join("objects"));
        let kept = tmp.path().join("kept");
        std::fs::create_dir(&kept).unwrap();
        let mut untold = Vec::new();
        for seed in seeds {
            let mut scene = Scene::new(seed);
            let start = scene.files.clone();
            // What was in the files when each began.
            let mut before = [start.clone(), start.clone(), start.clone()];
            if late {
                scene.running.truncate(1);
            }
            let mut to_begin: Vec<usize> = (scene.running.len()..3).collect();
            // The reviews: who, a file, what it held before and after, and
            // whether it is listed.
            let mut reviews: Vec<(usize, &str, Option<String>, Option<String>, bool)> = Vec::new();
            for _ in 0..3 {
                for _ in 0..1 + scene.pick(1 + longest as usize / 3) {
                    if !to_begin.is_empty() && (scene.running.is_empty() || scene.pick(3) == 0) {
                        let who = to_begin.remove(0);
                        scene.now += 1;
                        scene.started[who] = scene.now;
                        scene.running.push(who);
                        scene.story += &format!("{} {who} begins\n", scene.now);
                        before[who] = scene.files.clone();
                    }
                    scene.play();
                }
                let who = scene.anyone();
                let mut snap = scene.snapshot(&kept);
                let own = snap.writers[who].info.clone();
                snap.writers.retain(|w| match w.info.ended_ns {
                    Some(ended) => ended >= own.started_ns,
                    None => true,
                });
                for w in &mut snap.writers {
                    w.trace.retain(|line| match line {
                        TraceLine::Touch { at_ns, .. } => *at_ns >= own.started_ns,
                        _ => true,
                    });
                }
                let now = |key: &str| scene.now_in(key);
                let chains = Chains::new(&snap, &store, &own, own.started_ns, i64::MAX, &now);
                for key in NAMES {
                    let (old, new) = (before[who].get(key), scene.files.get(key));
                    if old != new {
                        let traced = chains.decide(key, &change(&store, key, old, new));
                        let is_listed = !matches!(traced, Traced::Foreign(_));
                        reviews.push((who, key, old.cloned(), new.cloned(), is_listed));
                    }
                }
                scene.now += 1;
                scene.ended[who] = Some(scene.now);
                scene.running.retain(|running| *running != who);
                scene.story += &format!("{} {who} ends\n", scene.now);
            }
            let has = |text: Option<&String>, line: &str| {
                text.is_some_and(|text| text.lines().any(|l| l == line))
            };
            for key in NAMES {
                let (old, new) = (start.get(key), scene.files.get(key));
                let made = scene.made(key);
                for line in [old, new].into_iter().flatten().flat_map(|text| text.lines()) {
                    let is_there = has(new, line);
                    if has(old, line) == is_there {
                        continue;
                    }
                    let differs = |old: Option<&String>, new: Option<&String>| {
                        has(old, line) != is_there && has(new, line) == is_there
                    };
                    let compares = |who: usize| {
                        made.iter().any(|(by, old, new)| *by == who && differs(*old, *new))
                    };
                    let mut of_line =
                        reviews.iter().filter(|r| r.1 == key && differs(r.2.as_ref(), r.3.as_ref()));
                    let told = of_line.clone().any(|review| review.4);
                    if !told && (!late || of_line.any(|review| compares(review.0))) {
                        untold.push(format!("seed {seed}, {key}, {line}: {new:?}\n{}", scene.story));
                    }
                }
            }
        }
        untold
    }

    #[test]
    fn a_file_whose_versions_are_not_known_is_shared_as_a_whole() {
        let unknown = ("b", Before::Unknown, 20);
        assert_eq!(decide("1", &[at("own", "0", 10), unknown]), whole());
        assert_eq!(decide("1", &[at("own", "0", 10), at("b", "lost", 20)]), whole());
        assert_eq!(decide("1\0", &[at("own", "0", 10), at("b", "1", 20)]), whole());
        let many = |n: i64| -> Vec<_> {
            (0..n).map(|i| at(["own", "b"][i as usize % 2], &i.to_string(), i)).collect()
        };
        assert_eq!(decide("199", &many(65)), whole());
        assert!(matches!(decide("199", &many(64)), Traced::Shared { steps, .. } if steps.len() == 64));
    }
}
