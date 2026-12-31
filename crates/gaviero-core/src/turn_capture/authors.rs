//! Whose line is this? — a file's history during one turn as a *weave*.
//!
//! Every line that ever was in the file is kept once, with the step that added
//! it and the step that removed it. That answers both questions a review of a
//! file shared with another agent asks: who made each changed line
//! ([`Weave::rows`]), and what the file is without this turn's changes
//! ([`Weave::without_own`]).

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use similar::{Algorithm, DiffOp, capture_diff_slices_deadline};

/// Who made a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "by", content = "label")]
pub enum Author {
    /// The turn under review.
    Own,
    /// Anyone else, by label (`chat 'Fix tests'`, `editor`).
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowChange {
    Context,
    Added,
    Removed,
}

/// One row of the labelled diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub change: RowChange,
    /// The line without its line ending.
    pub text: String,
    /// Who made the change; `None` on a context row.
    pub author: Option<Author>,
}

/// The turn's changes cannot be taken back without damaging `with`'s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entangled {
    pub with: String,
    /// The first lines both changed; empty when it is the file as a whole
    /// (one created or deleted it, the other changed it).
    pub lines: Vec<String>,
}

/// Lines named in an [`Entangled`].
const ENTANGLED_LINES: usize = 3;

/// Past this a diff is finished roughly: still right, but not the shortest.
const DIFF_TIME: Duration = Duration::from_secs(1);

struct WovenLine {
    id: usize,
    /// With its line ending.
    text: String,
    /// Index into `steps`; `None` = there before the turn.
    added: Option<usize>,
    removed: Option<usize>,
    /// The step that had removed it, until somebody else put it back.
    undone: Option<usize>,
    /// Somebody else's change that a third one had undone, and that is in the
    /// file again because of the turn's agent.
    put_back: bool,
    /// It was there before the turn, in a file with another name: `added` only
    /// brought it here.
    old: bool,
}

impl WovenLine {
    fn new(id: usize, text: &str, added: Option<usize>) -> Self {
        let text = text.into();
        Self { id, text, added, removed: None, undone: None, put_back: false, old: false }
    }

    /// It was made and removed within the turn: nothing is left to review.
    fn came_and_went(&self) -> bool {
        self.added.is_some() && self.removed.is_some() && !self.old
    }

    /// The step that wrote it.
    fn written(&self) -> Option<usize> {
        self.added.filter(|_| !self.old)
    }
}

pub struct Weave {
    lines: Vec<WovenLine>,
    steps: Vec<Author>,
    existed: bool,
    exists: bool,
    /// Steps that created or deleted the file.
    presence: Vec<usize>,
    next_id: usize,
    /// Lines put where others had been removed: `(new line ids, removed line
    /// ids)`. Nothing says which of the two came first in the file.
    unclear: Vec<(std::ops::Range<usize>, HashSet<usize>)>,
}

impl Weave {
    /// `before`: the file when the turn started; `None` = it did not exist.
    pub fn new(before: Option<&str>) -> Self {
        let lines: Vec<WovenLine> = split(before)
            .enumerate()
            .map(|(id, text)| WovenLine::new(id, text, None))
            .collect();
        Self {
            next_id: lines.len(),
            lines,
            steps: Vec::new(),
            existed: before.is_some(),
            exists: before.is_some(),
            presence: Vec::new(),
            unclear: Vec::new(),
        }
    }

    /// `author` gave the file this name. It holds what it held before the turn
    /// under another one.
    pub fn moved_here(&mut self, author: Author, held: &str) {
        let step = self.steps.len();
        self.step(author, Some(held));
        self.lines.iter_mut().filter(|l| l.added == Some(step)).for_each(|l| l.old = true);
    }

    /// `author` turned the file's last version into `after`.
    pub fn step(&mut self, author: Author, after: Option<&str>) {
        let step = self.steps.len();
        self.steps.push(author);
        if self.exists != after.is_some() {
            self.presence.push(step);
            self.exists = after.is_some();
        }
        // Positions of the lines still in the file.
        let live: Vec<usize> = (0..self.lines.len())
            .filter(|&i| self.lines[i].removed.is_none())
            .collect();
        let new: Vec<&str> = split(after).collect();
        let ops = {
            let old: Vec<&str> = live.iter().map(|&i| self.lines[i].text.as_str()).collect();
            let deadline = Instant::now().checked_add(DIFF_TIME);
            capture_diff_slices_deadline(Algorithm::Myers, &old, &new, deadline)
        };
        // Where in the old text we are. Taken from the order of the operations:
        // `similar` 2.7.0 leaves an insert's own `old_index` (and a delete's
        // `new_index`) stale when it slides one past equal lines.
        let mut old = 0;
        // New lines, by the woven position they go in front of.
        let mut inserts: Vec<(usize, usize, std::ops::Range<usize>)> = Vec::new();
        for op in ops {
            let mut gone = &live[..0];
            match op {
                DiffOp::Equal { len, .. } => {
                    old += len;
                    continue;
                }
                DiffOp::Insert { .. } => {}
                DiffOp::Delete { old_len, .. } | DiffOp::Replace { old_len, .. } => {
                    gone = &live[old..old + old_len];
                    for &i in gone {
                        self.lines[i].removed = Some(step);
                    }
                    old += old_len;
                }
            }
            let behind = |old: usize| old.checked_sub(1).map_or(0, |i| live[i] + 1);
            let next = live.get(old).copied().unwrap_or(self.lines.len());
            let gap = behind(old - gone.len())..next;
            // What takes the place of an unclear line is as unclear as that.
            let replaces = |new: &std::ops::Range<usize>| gone.iter().any(|&i| new.contains(&self.lines[i].id));
            let unclear = self.unclear.iter().filter(|(new, _)| replaces(new));
            let as_before: HashSet<usize> = unclear.flat_map(|(_, beside)| beside).copied().collect();
            let back = self.comes_back(step, gap.clone(), gone, &new[op.new_range()]);
            // What is new, between the lines that are back.
            let mut first = behind(old);
            let mut from = op.new_range().start;
            for i in 0..=back.len() {
                let here = back.get(i).map(|(at, n)| (*at, op.new_range().start + n));
                let (at, to) = match here {
                    Some(here) => here,
                    None if back.is_empty() => (self.place(first, next), op.new_range().end),
                    None => (first, op.new_range().end),
                };
                if from < to {
                    let id = self.next_id;
                    self.next_id += to - from;
                    let around = if back.is_empty() { first..at } else { gap.clone() };
                    let removed = |l: &&WovenLine| l.removed.is_some_and(|s| s != step);
                    let mut beside = as_before.clone();
                    beside.extend(self.lines[around].iter().filter(removed).map(|l| l.id));
                    if !beside.is_empty() {
                        self.unclear.push((id..self.next_id, beside));
                    }
                    inserts.push((at, id, from..to));
                }
                (first, from) = (at + 1, to + 1);
            }
        }
        for (at, id, range) in inserts.into_iter().rev() {
            let woven = new[range]
                .iter()
                .enumerate()
                .map(|(i, text)| WovenLine::new(id + i, text, Some(step)));
            self.lines.splice(at..at, woven);
        }
    }

    /// `step` put `text` in place of the lines `gone`, somewhere in `gap`: no
    /// other line in it is in the file. Lines that had been removed there and
    /// are in `text` are back: they stay the lines of who wrote them, unless
    /// that one had removed them. What they had replaced is again removed by
    /// them. Returns these lines, with their place in `text`.
    fn comes_back(
        &mut self,
        step: usize,
        gap: std::ops::Range<usize>,
        gone: &[usize],
        text: &[&str],
    ) -> Vec<(usize, usize)> {
        let by_own = self.own(Some(step));
        if text.is_empty() {
            // The lines that a step had removed, and put nothing in their place.
            for &i in gone {
                let undone = self.lines[i].undone.take();
                let only_removed = |s: &usize| self.lines[gap.clone()].iter().all(|l| l.added != Some(*s));
                if let Some(again) = undone.filter(only_removed) {
                    self.lines[i].removed = Some(again);
                    self.lines[i].put_back = by_own && !self.own(undone);
                }
            }
            return Vec::new();
        }
        let back = self.found_again(step, gap, text);
        let mut makers = HashSet::new();
        for &(i, _) in &back {
            let Some(removal) = self.lines[i].removed else { continue };
            let maker = self.lines[i].written();
            let same_author = self.steps[removal] == self.steps[step];
            let given_up = maker.is_some_and(|s| self.steps[s] == self.steps[removal]);
            // Then `step` only takes away what came later.
            let replaced = gone.iter().any(|&i| self.lines[i].added == Some(removal));
            let put_back = by_own && !replaced && !given_up && self.other(maker).is_some();
            let line = &mut self.lines[i];
            (line.removed, line.put_back) = (None, put_back);
            line.undone = (!same_author).then_some(removal);
            if given_up && !same_author {
                line.added = Some(step);
            } else {
                makers.extend(maker);
            }
        }
        for &i in gone {
            if let Some(again) = self.lines[i].undone.take().filter(|s| makers.contains(s)) {
                self.lines[i].removed = Some(again);
                self.lines[i].put_back = by_own && !self.own(Some(again));
            }
        }
        back
    }

    /// The lines in `gap` that were removed before `step` and that `text` has
    /// in the same order, each with its place in `text`. Lines that say nothing
    /// (`}`) count only beside one that does, or when they are the whole text:
    /// they are found anywhere.
    fn found_again(
        &self,
        step: usize,
        gap: std::ops::Range<usize>,
        text: &[&str],
    ) -> Vec<(usize, usize)> {
        let dead: Vec<usize> = gap.filter(|&i| self.lines[i].removed != Some(step)).collect();
        let old: Vec<&str> = dead.iter().map(|&i| self.lines[i].text.as_str()).collect();
        let deadline = Instant::now().checked_add(DIFF_TIME);
        let (mut at, mut n) = (0, 0);
        let mut found = Vec::new();
        for op in capture_diff_slices_deadline(Algorithm::Myers, &old, text, deadline) {
            if let DiffOp::Equal { len, .. } = op {
                let lines = &text[n..n + len];
                let says_something = |line: &&str| line.contains(char::is_alphanumeric);
                if len == text.len() || lines.iter().any(says_something) {
                    found.extend((0..len).map(|i| (dead[at + i], n + i)));
                }
            }
            (at, n) = (at + op.old_range().len(), n + op.new_range().len());
        }
        found
    }

    /// Where new text goes between two neighbours that hold only lines
    /// removed earlier (`first..next`). Lines that `next` replaced stay with
    /// it; whatever is left in front of the new text has no known order.
    fn place(&self, first: usize, next: usize) -> usize {
        let replaced_by = self.lines.get(next).and_then(|l| l.added);
        let mut at = next;
        while at > first && replaced_by.is_some() && self.lines[at - 1].removed == replaced_by {
            at -= 1;
        }
        at
    }

    fn own(&self, step: Option<usize>) -> bool {
        step.is_some_and(|s| self.steps[s] == Author::Own)
    }

    /// The label of `step` when somebody else made it.
    fn other(&self, step: Option<usize>) -> Option<&str> {
        match step.map(|s| &self.steps[s]) {
            Some(Author::Other(label)) => Some(label),
            _ => None,
        }
    }

    /// The turn left something in the file, or took something out of it.
    pub fn has_own(&self) -> bool {
        self.presence.iter().any(|&s| self.own(Some(s)))
            || self.lines.iter().any(|l| {
                !l.came_and_went() && (self.own(l.added) || self.own(l.removed))
            })
    }

    /// The turn took out lines that the file had before the turn.
    pub fn has_removed_old(&self) -> bool {
        self.lines.iter().any(|l| l.added.is_none() && self.own(l.removed))
    }

    /// How many lines from before the turn are in the file because the turn gave
    /// it this name: [`Self::without_own`] takes them away.
    pub fn brought_old(&self) -> usize {
        let brought = |l: &&WovenLine| l.old && l.removed.is_none() && self.own(l.added);
        self.lines.iter().filter(brought).count()
    }

    /// The turn put back what somebody had taken away from its author.
    pub fn has_put_back(&self) -> bool {
        let is_changed = |l: &WovenLine| l.added.is_some() || l.removed.is_some();
        self.lines.iter().any(|l| l.put_back && is_changed(l) && !l.came_and_went())
    }

    /// Everybody else who left something in the file or took something out of
    /// it, or whose changes the turn's do not come apart from.
    pub fn others(&self) -> std::collections::BTreeSet<&str> {
        let mut others: std::collections::BTreeSet<&str> =
            self.presence.iter().filter_map(|&s| self.other(Some(s))).collect();
        for l in &self.lines {
            if !l.came_and_went() || self.own(l.added) || self.own(l.removed) {
                others.extend(self.other(l.added).or(self.other(l.removed)));
            }
            if l.old {
                others.extend(self.other(l.removed));
            }
        }
        others
    }

    /// First version to last version, each changed line with its author. A
    /// line that was added and removed again in between is not listed.
    pub fn rows(&self) -> Vec<Row> {
        self.lines
            .iter()
            .filter_map(|l| {
                let (change, step) = match (l.added, l.removed) {
                    (None, None) => (RowChange::Context, None),
                    (Some(s), None) => (RowChange::Added, Some(s)),
                    (None, Some(s)) => (RowChange::Removed, Some(s)),
                    // A new file can have it, too: one that was moved here.
                    (Some(_), Some(s)) if l.old => (RowChange::Removed, Some(s)),
                    (Some(_), Some(_)) => return None,
                };
                Some(Row {
                    change,
                    text: l.text.trim_end_matches(['\n', '\r']).to_string(),
                    author: step.map(|s| self.steps[s].clone()),
                })
            })
            .collect()
    }

    /// Lines that keep the turn's changes and somebody else's from coming apart.
    fn entangled_lines(&self) -> Option<Entangled> {
        let mut found: Vec<(&str, &str)> = Vec::new();
        // One of the two changed what the other had written.
        for l in &self.lines {
            let label = match (self.own(l.added), self.own(l.removed)) {
                (true, false) => self.other(l.removed),
                (false, true) => self.other(l.written()),
                _ => None,
            };
            found.extend(label.map(|label| (label, l.text.as_str())));
        }
        // Somebody else's lines in the middle of lines the turn added.
        let visible: Vec<&WovenLine> = self.lines.iter().filter(|l| l.removed.is_none()).collect();
        let mut i = 0;
        while i < visible.len() {
            let run = visible[i..].iter().take_while(|l| self.other(l.written()).is_some()).count();
            let own_at = |i: Option<usize>| {
                i.and_then(|i| visible.get(i)).is_some_and(|l| self.own(l.added))
            };
            if run > 0 && own_at(i.checked_sub(1)) && own_at(Some(i + run)) {
                found.extend(
                    visible[i..i + run]
                        .iter()
                        .filter_map(|l| Some((self.other(l.added)?, l.text.as_str()))),
                );
            }
            i += run.max(1);
        }
        // Somebody else's lines where the turn had removed some: which came
        // first is not known.
        for (new, beside) in &self.unclear {
            let Some(label) = visible
                .iter()
                .find(|l| new.contains(&l.id))
                .and_then(|l| self.other(l.added))
            else {
                continue;
            };
            found.extend(
                self.lines
                    .iter()
                    .filter(|l| beside.contains(&l.id) && self.own(l.removed) && !self.own(l.added))
                    .map(|l| (label, l.text.as_str())),
            );
        }
        let with = found.first()?.0.to_string();
        let mut lines: Vec<String> = Vec::new();
        for (_, text) in found {
            let text = text.trim();
            if !text.is_empty() && !lines.iter().any(|l| l == text) && lines.len() < ENTANGLED_LINES {
                lines.push(text.to_string());
            }
        }
        Some(Entangled { with, lines })
    }

    /// The file with this turn's changes taken back and everybody else's kept;
    /// `Ok(None)` = the file goes away (the turn created it).
    pub fn without_own(&self) -> Result<Option<String>, Entangled> {
        if let Some(entangled) = self.entangled_lines() {
            return Err(entangled);
        }

        // Creating or deleting the file is a change of every line in it.
        let own_presence = self.presence.iter().any(|&s| self.own(Some(s)));
        if own_presence || !self.exists {
            let other_step = self.presence.iter().find_map(|&s| self.other(Some(s)));
            let other_line = (!self.existed)
                .then(|| self.lines.iter().find_map(|l| self.other(l.added)))
                .flatten();
            if let Some(with) = other_step.or(other_line)
                && self.has_own()
            {
                return Err(Entangled { with: with.into(), lines: Vec::new() });
            }
        }
        let existed_without_own = if own_presence { self.existed } else { self.exists };
        if !existed_without_own {
            return Ok(None);
        }

        let mut out = String::new();
        for l in &self.lines {
            if !self.own(l.added) && (l.removed.is_none() || self.own(l.removed)) {
                // Only the last line of a file may lack its line ending.
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&l.text);
            }
        }
        Ok(Some(out))
    }
}

fn split(text: Option<&str>) -> std::str::SplitInclusive<'_, char> {
    text.unwrap_or_default().split_inclusive('\n')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn other(l: &str) -> Author {
        Author::Other(l.into())
    }

    fn weave(before: Option<&str>, steps: &[(Author, Option<&str>)]) -> Weave {
        let mut w = Weave::new(before);
        for (a, t) in steps {
            w.step(a.clone(), *t);
        }
        w
    }

    /// The two ends of the diff, rebuilt from its rows.
    fn ends(w: &Weave) -> (Vec<String>, Vec<String>) {
        let side = |skip: RowChange| {
            w.rows().into_iter().filter(|r| r.change != skip).map(|r| r.text).collect()
        };
        (side(RowChange::Added), side(RowChange::Removed))
    }

    fn lines(t: &str) -> Vec<String> {
        t.lines().map(str::to_string).collect()
    }

    #[test]
    fn labels_each_line_and_undoes_only_its_own() {
        let v0 = "a\nb\nc\nd\ne\n";
        let v1 = "a\nB\nc\nd\ne\n"; // own
        let v2 = "a\nB\nc\nd\ne\nnew\n"; // B
        let v3 = "a\nB\nc\ne\nnew\n"; // own
        let w = weave(
            Some(v0),
            &[(Author::Own, Some(v1)), (other("B"), Some(v2)), (Author::Own, Some(v3))],
        );
        let got: Vec<(RowChange, String, Option<Author>)> =
            w.rows().into_iter().map(|r| (r.change, r.text, r.author)).collect();
        use RowChange::*;
        assert_eq!(
            got,
            vec![
                (Context, "a".into(), None),
                (Removed, "b".into(), Some(Author::Own)),
                (Added, "B".into(), Some(Author::Own)),
                (Context, "c".into(), None),
                (Removed, "d".into(), Some(Author::Own)),
                (Context, "e".into(), None),
                (Added, "new".into(), Some(other("B"))),
            ]
        );
        assert!(w.has_own());
        assert_eq!(w.without_own().unwrap().as_deref(), Some("a\nb\nc\nd\ne\nnew\n"));
    }

    #[test]
    fn refuses_when_one_changed_what_the_other_wrote() {
        let steps = [(Author::Own, Some("a\nx\nc\n")), (other("B"), Some("a\ny\nc\n"))];
        let e = weave(Some("a\nb\nc\n"), &steps).without_own().unwrap_err();
        assert_eq!((e.with.as_str(), e.lines), ("B", vec!["x".to_string()]));
        // The other way round too.
        let steps = [(other("B"), Some("a\nx\nc\n")), (Author::Own, Some("a\ny\nc\n"))];
        let e = weave(Some("a\nb\nc\n"), &steps).without_own().unwrap_err();
        assert_eq!((e.with.as_str(), e.lines), ("B", vec!["x".to_string()]));
    }

    #[test]
    fn a_file_created_or_deleted_by_one_and_changed_by_the_other() {
        // Own created it, B added a line: neither can go alone.
        let w = weave(None, &[(Author::Own, Some("a\n")), (other("B"), Some("a\nb\n"))]);
        assert_eq!(w.without_own().unwrap_err().lines, Vec::<String>::new());
        // B created it, own added a line.
        let w = weave(None, &[(other("B"), Some("a\n")), (Author::Own, Some("a\nb\n"))]);
        assert_eq!(w.without_own().unwrap().as_deref(), Some("a\n"));
        // Own alone.
        let w = weave(None, &[(Author::Own, Some("a\n"))]);
        assert_eq!(w.without_own().unwrap(), None);
        // B removed a line, own deleted the file: B's version comes back.
        let w = weave(Some("a\nb\n"), &[(other("B"), Some("a\n")), (Author::Own, None)]);
        assert_eq!(w.without_own().unwrap().as_deref(), Some("a\n"));
        // Own removed a line, B deleted the file.
        let w = weave(Some("a\nb\n"), &[(Author::Own, Some("a\n")), (other("B"), None)]);
        assert_eq!(w.without_own().unwrap_err().with, "B");
        // An empty file created by own.
        let w = weave(None, &[(Author::Own, Some(""))]);
        assert!(w.has_own());
        assert_eq!(w.without_own().unwrap(), None);
    }

    #[test]
    fn a_line_without_its_ending_never_joins_the_next() {
        let w = weave(
            Some("a"),
            &[(Author::Own, Some("a\nown")), (other("B"), Some("top\na\nown"))],
        );
        assert_eq!(w.without_own().unwrap().as_deref(), Some("top\na"));
        let w = weave(
            Some("a\n"),
            &[(other("B"), Some("a\nb")), (Author::Own, Some("own\na\nb"))],
        );
        assert_eq!(w.without_own().unwrap().as_deref(), Some("a\nb"));
    }

    #[test]
    fn refuses_when_the_result_would_be_a_guess() {
        // B wrote into the middle of a block the turn added.
        let w = weave(
            Some("top\nend\n"),
            &[
                (Author::Own, Some("top\nfn f() {\n}\nend\n")),
                (other("B"), Some("top\nfn f() {\nbody\n}\nend\n")),
            ],
        );
        assert_eq!(w.without_own().unwrap_err().lines, vec!["body".to_string()]);
        // B wrote where the turn had removed a line.
        let steps = [(Author::Own, Some("a\nc\n")), (other("B"), Some("a\nx\nc\n"))];
        assert_eq!(weave(Some("a\nb\nc\n"), &steps).without_own().unwrap_err().lines, vec!["b".to_string()]);
        // Right above or below a line the turn replaced the order is known.
        for (v2, back) in [("a\nx\nB\nc\n", "a\nx\nb\nc\n"), ("a\nB\nx\nc\n", "a\nb\nx\nc\n")] {
            let steps = [(Author::Own, Some("a\nB\nc\n")), (other("B"), Some(v2))];
            assert_eq!(weave(Some("a\nb\nc\n"), &steps).without_own().unwrap().as_deref(), Some(back));
        }
    }

    #[test]
    fn nothing_of_the_turn_is_left() {
        let w = weave(
            Some("a\n"),
            &[(Author::Own, Some("a\nx\n")), (Author::Own, Some("a\n")), (other("B"), Some("a\nb\n"))],
        );
        assert!(!w.has_own());
        assert_eq!(w.without_own().unwrap().as_deref(), Some("a\nb\n"));
    }

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    /// Two agents edit their own halves of one file in turns: taking one's
    /// changes back must give exactly the file the other would have made alone.
    #[test]
    fn undo_equals_the_other_agent_working_alone() {
        for seed in 1..=20000u64 {
            let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut n = 0;
            let mut fresh = |r: &mut Rng| {
                n += 1;
                // Often a line that is in the file many times.
                if r.below(3) == 0 { "}\n".to_string() } else { format!("l{n}\n") }
            };
            // The marker is the only line both halves share a border with.
            let mut halves: [Vec<String>; 2] = [
                (0..r.below(8)).map(|_| fresh(&mut r)).collect(),
                (0..r.below(8)).map(|_| fresh(&mut r)).collect(),
            ];
            let start = halves.clone();
            let join = |a: &[String], b: &[String]| {
                format!("{}=== marker ===\n{}", a.concat(), b.concat())
            };
            let before = join(&halves[0], &halves[1]);
            let mut w = Weave::new(Some(&before));
            for _ in 0..1 + r.below(8) {
                let who = r.below(2);
                for _ in 0..1 + r.below(3) {
                    let len = halves[who].len();
                    if len > 0 && r.below(2) == 0 {
                        halves[who].remove(r.below(len));
                    } else {
                        let line = fresh(&mut r);
                        halves[who].insert(r.below(len + 1), line);
                    }
                }
                let author = if who == 0 { Author::Own } else { other("B") };
                w.step(author, Some(&join(&halves[0], &halves[1])));
            }
            let after = join(&halves[0], &halves[1]);
            assert_eq!(ends(&w), (lines(&before), lines(&after)), "seed {seed}");
            assert_eq!(
                w.without_own().unwrap().unwrap(),
                join(&start[0], &halves[1]),
                "seed {seed}"
            );
        }
    }

    /// Any edits at all: the diff's two ends are the real first and last
    /// version, and undoing the only author's changes gives the first one.
    #[test]
    fn rows_always_rebuild_both_ends() {
        for seed in 1..=2000u64 {
            let mut r = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03));
            let text = |r: &mut Rng| -> Option<String> {
                (r.below(8) > 0).then(|| {
                    let mut t: String =
                        (0..r.below(10)).map(|_| format!("{}\n", ["a", "b", "c", "}"][r.below(4)])).collect();
                    if r.below(4) == 0 {
                        t.pop();
                    }
                    t
                })
            };
            let before = text(&mut r);
            let mut w = Weave::new(before.as_deref());
            let mut only_own = Weave::new(before.as_deref());
            let mut only_b = Weave::new(before.as_deref());
            let mut last = before.clone();
            for _ in 0..1 + r.below(5) {
                last = text(&mut r);
                let author = if r.below(2) == 0 { Author::Own } else { other("B") };
                w.step(author, last.as_deref());
                only_own.step(Author::Own, last.as_deref());
                only_b.step(other("B"), last.as_deref());
            }
            let _ = w.without_own();
            assert_eq!(
                ends(&w),
                (lines(before.as_deref().unwrap_or("")), lines(last.as_deref().unwrap_or(""))),
                "seed {seed}"
            );
            assert_eq!(only_own.without_own().unwrap(), before, "seed {seed}");
            assert_eq!(only_b.without_own().unwrap(), last, "seed {seed}");
            assert!(!only_b.has_own());
        }
    }
}
