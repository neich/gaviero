//! The versions of one file in a turn's window, and who made each.
//!
//! Where an earlier version comes back, so do the steps that had led to it,
//! and the others are undone. So every text has a path of steps from what the
//! file held before the turn: a line keeps its author, whoever took it out of
//! the file and put it back. But what its author took back themselves is of
//! whoever makes it again.
//!
//! What was undone can also come back in a file that has moved on since. Then
//! its steps count again, with the one that undid them, and
//! [`super::authors::Weave`] follows the lines through them.

use std::collections::{HashMap, HashSet};

use super::authors::Author;

/// The hash of what a file holds; `None` = there is no file.
pub(super) type Content<'a> = Option<&'a str>;

/// How many of the latest undone changes a new text is compared with.
const MAX_UNDONE: usize = 32;

/// How many of the texts are kept that one author passed on the way.
const MAX_ON_THE_WAY: usize = 32;

struct Version<'a> {
    by: Author,
    text: Content<'a>,
    /// What its author made of it at once.
    went_on: Option<usize>,
    /// Its author has undone it. When it comes back, it is of who brings it.
    given_up: bool,
    /// Somebody had undone it, and the turn's agent put it back.
    put_back: bool,
    /// Its author got to it from a file that was there before the turn, which
    /// they had given this name: what that held.
    moved_here: Option<&'a str>,
}

/// One version, for [`Kept`].
#[derive(Clone)]
pub(super) struct Step<'a> {
    pub author: Author,
    pub text: Content<'a>,
    /// See [`super::changeset::AuthorStep::moved_here`].
    pub moved_here: bool,
}

/// `by` went back to the text `to`, and `versions` were no longer in the file.
struct Undone<'a> {
    versions: Vec<usize>,
    by: Author,
    to: Content<'a>,
}

pub(super) struct Versions<'a, R> {
    /// The content with a hash; `None` = not known.
    read: R,
    before: Content<'a>,
    all: Vec<Version<'a>>,
    /// The versions that led to each text, the oldest first.
    paths: HashMap<Content<'a>, Vec<usize>>,
    now: Content<'a>,
    undone: Vec<Undone<'a>>,
}

/// What [`Versions::kept`] tells.
pub(super) struct Kept<'a> {
    /// Who made each version, and what it is. Neighbours have different
    /// authors, but for one who changed a file that they had moved here.
    pub steps: Vec<Step<'a>>,
    /// One of them had been undone, and the turn's agent put it back.
    pub put_back: bool,
}

impl<'a, R: Fn(&str) -> Option<Vec<u8>>> Versions<'a, R> {
    pub fn new(before: Content<'a>, read: R) -> Self {
        let paths = HashMap::from([(before, Vec::new())]);
        Self { read, before, all: Vec::new(), paths, now: before, undone: Vec::new() }
    }

    /// `author` made the file each of `texts`, one after the other. Only the
    /// last one is a version: what an author takes back at once is no change
    /// (`git stash; git stash pop`). `moved_here`: which of them a file from
    /// before the turn held when `author` gave it this name.
    pub fn add(&mut self, author: &Author, texts: &[Content<'a>], moved_here: Option<usize>) {
        let Some((&text, earlier)) = texts.split_last().filter(|(last, _)| **last != self.now)
        else {
            return;
        };
        let held = moved_here.and_then(|i| texts[i]);
        if self.paths.contains_key(&text) && !self.was_given_up(author, text) {
            self.go_back(author, text);
            let last = self.paths[&text].last().map(|i| &mut self.all[*i]);
            if let Some(last) = last.filter(|last| last.by == *author) {
                last.moved_here = last.moved_here.or(held);
            }
            return;
        }
        let on_the_way = self.on_the_way(author, earlier, moved_here);
        let from = self.made_from(text, earlier);
        if from != self.now {
            self.go_back(author, from);
        }
        let mut path = self.paths[&self.now].clone();
        for i in (0..self.undone.len()).rev().take(MAX_UNDONE) {
            self.bring_back(i, &mut path, text);
        }
        let held = held.or(self.replaced_by(author, &mut path));
        let last = self.new_version(author, text, held);
        path.push(last);
        self.paths.insert(text, path);
        self.now = text;

        // Somebody can take back only the last of the author's changes.
        for (text, mut path, held) in on_the_way {
            let version = self.new_version(author, text, held);
            self.all[version].went_on = Some(last);
            path.push(version);
            self.paths.entry(text).or_insert(path);
        }
    }

    fn new_version(
        &mut self,
        by: &Author,
        text: Content<'a>,
        moved_here: Option<&'a str>,
    ) -> usize {
        let (by, went_on, given_up, put_back) = (by.clone(), None, false, false);
        self.all.push(Version { by, text, went_on, given_up, put_back, moved_here });
        self.all.len() - 1
    }

    /// `author` goes on from the end of `path`: when the last version there is
    /// theirs, the new one replaces it. Tells its `moved_here`.
    fn replaced_by(&self, author: &Author, path: &mut Vec<usize>) -> Option<&'a str> {
        let theirs = path.pop_if(|last| self.all[*last].by == *author)?;
        self.all[theirs].moved_here
    }

    /// The text that `author` made `text` from, after they had made the file
    /// each of `earlier`. They can have put an older version back and then gone
    /// on from it: the nearest one is the one they changed, the last of them
    /// first.
    fn made_from(&self, text: Content<'a>, earlier: &[Content<'a>]) -> Content<'a> {
        let known = earlier.iter().rev().filter(|older| self.paths.contains_key(older)).copied();
        let known: Vec<Content> = known.chain([self.now]).collect();
        match known[..] {
            [only] => only,
            _ => known.into_iter().min_by_key(|older| self.lines_apart(*older, text)).unwrap(),
        }
    }

    /// The latest of the new texts among `texts`, with the versions of others
    /// that had led to them, and their `moved_here`.
    fn on_the_way(
        &self,
        author: &Author,
        texts: &[Content<'a>],
        moved_here: Option<usize>,
    ) -> Vec<(Content<'a>, Vec<usize>, Option<&'a str>)> {
        let new = |i: &usize| !self.paths.contains_key(&texts[*i]);
        let path = |i: usize| {
            let mut path = self.paths[&self.made_from(texts[i], &texts[..i])].clone();
            let before = self.replaced_by(author, &mut path);
            let held = moved_here.filter(|moved| *moved <= i).and_then(|moved| texts[moved]);
            (texts[i], path, held.or(before))
        };
        (0..texts.len()).rev().filter(new).take(MAX_ON_THE_WAY).map(path).collect()
    }

    /// Whether `author`, by going back to `back`, makes a change again that
    /// somebody else had made on the way to it and taken back since. Then it
    /// is not undone but made once more.
    fn was_given_up(&self, author: &Author, back: Content<'a>) -> bool {
        let (path, to_now) = (&self.paths[&back], &self.paths[&self.now]);
        let text = |path: &[usize], i: usize| {
            i.checked_sub(1).map_or(self.before, |i| self.all[path[i]].text)
        };
        // What came after `back`: who made which text of which other one.
        let mut since: Vec<(&Author, Content, Content)> = Vec::new();
        if !to_now.starts_with(path) {
            // Its author went on from it at once.
            let Some((&last, stem)) = path.split_last() else { return false };
            let Some(next) = self.all[last].went_on.filter(|next| to_now.get(stem.len()) == Some(next))
            else {
                return false;
            };
            if !to_now.starts_with(stem) {
                return false;
            }
            since.push((&self.all[last].by, back, self.all[next].text));
        }
        let later = path.len()..to_now.len();
        since.extend(later.map(|i| (&self.all[to_now[i]].by, text(to_now, i), text(to_now, i + 1))));
        let made = |by: &Author, i: usize| self.all[path[i]].by == *by;
        since.retain(|(by, ..)| *by != author && (0..path.len()).any(|i| made(by, i)));
        if since.is_empty() {
            return false;
        }

        let read = |text: Content| text.and_then(|text| (self.read)(text)).unwrap_or_default();
        // The lines that only the second text has, and those only the first has.
        let change = |from: Content, to: Content| -> [HashSet<Vec<u8>>; 2] {
            let (from, to) = (read(from), read(to));
            let (from, to) = (lines(&from), lines(&to));
            [to.difference(&from), from.difference(&to)].map(|only| only.map(|l| l.to_vec()).collect())
        };
        let again = change(self.now, back);
        since.iter().any(|&(by, from, to)| {
            let [mut put_back, mut taken_out] = change(from, to);
            taken_out.retain(|line| again[0].contains(line));
            put_back.retain(|line| again[1].contains(line));
            let any_left = !taken_out.is_empty() || !put_back.is_empty();
            any_left
                && (0..path.len()).filter(|&i| made(by, i)).any(|i| {
                    let [came, went] = change(text(path, i), text(path, i + 1));
                    !came.is_disjoint(&taken_out) || !went.is_disjoint(&put_back)
                })
        })
    }

    fn go_back(&mut self, author: &Author, back: Content<'a>) {
        let (path, to_now) = (&self.paths[&back], &self.paths[&self.now]);
        let gone: Vec<usize> = to_now.iter().copied().filter(|i| !path.contains(i)).collect();
        let latest = path.last().copied();
        // One that its author went on from is not on the way itself.
        let stands_for = |i: usize| self.all[i].went_on.filter(|v| to_now.contains(v)).unwrap_or(i);
        let led_to_now = latest.is_none_or(|i| to_now.contains(&stands_for(i)));
        let only_undone = led_to_now && to_now.starts_with(&path[..path.len().saturating_sub(1)]);
        gone.iter().for_each(|i| self.all[*i].put_back = false);
        if led_to_now
            && let Some(&last) = gone.last()
            && self.all[last].by == *author
        {
            // Not what they had made before: somebody else has gone on from it.
            self.all[last].given_up = true;
        }
        if let Some(latest) = latest {
            let latest = &mut self.all[latest];
            if std::mem::take(&mut latest.given_up) {
                latest.by = author.clone();
            }
            latest.put_back |= *author == Author::Own && !led_to_now;
        }
        if only_undone {
            self.undone.push(Undone { versions: gone, by: author.clone(), to: back });
        }
        self.now = back;
    }

    /// When `text` has something again that is among what was undone, that
    /// belongs to the path which leads to it, and so does its undoing.
    fn bring_back(&mut self, undone: usize, path: &mut Vec<usize>, text: Content<'a>) {
        let Undone { versions, by, to } = &self.undone[undone];
        let to_path = &self.paths[to];
        let Some(&last) = versions.last() else { return };
        // Its author can have gone on from the text before: then that is not
        // on the path itself.
        let (stem, stands_for) = match to_path.split_last() {
            Some((before, stem)) if !path.contains(before) => (stem, Some(*before)),
            _ => (&to_path[..], None),
        };
        let author = |i: usize| &self.all[i].by;
        let goes_on = |before: usize| {
            path.get(stem.len()).is_some_and(|next| author(*next) == author(before))
        };
        if !path.starts_with(stem)
            || !stands_for.is_none_or(goes_on)
            || versions.iter().any(|v| path.contains(v))
            || !self.has_again(text, self.all[last].text, *to)
        {
            return;
        }
        let at = stem.len();
        let mut again: Vec<usize> = stands_for.into_iter().chain(versions.iter().copied()).collect();
        let (by, to) = (by.clone(), *to);
        again.push(self.new_version(&by, to, None));
        path.splice(at..at, again);
    }

    /// Whether `text`, made from the present one, has a line again that came
    /// with `undone` and went when that was undone `to` the text before. Or,
    /// when only lines had gone with `undone`, lacks one of them again.
    fn has_again(&self, text: Content, undone: Content, to: Content) -> bool {
        let read = |text: Content| text.map_or(Some(Vec::new()), |text| (self.read)(text));
        let all = [text, undone, self.now, to].map(read);
        let [Some(text), Some(undone), Some(now), Some(to)] = &all else { return false };
        let [text, undone, now, to] = [text, undone, now, to].map(|text| lines(text));
        let mut came = undone.difference(&to).peekable();
        if came.peek().is_some() {
            return came.any(|line| text.contains(line) && !now.contains(line));
        }
        to.difference(&undone).any(|line| now.contains(line) && !text.contains(line))
    }

    /// How many lines are in only one of the two texts.
    fn lines_apart(&self, one: Content, other: Content) -> usize {
        let read = |text: Content| text.map_or(Some(Vec::new()), |text| (self.read)(text));
        let (Some(one), Some(other)) = (read(one), read(other)) else { return usize::MAX };
        let mut more: HashMap<&[u8], isize> = HashMap::new();
        one.split(|b| *b == b'\n').for_each(|line| *more.entry(line).or_default() += 1);
        other.split(|b| *b == b'\n').for_each(|line| *more.entry(line).or_default() -= 1);
        more.values().map(|n| n.unsigned_abs()).sum()
    }

    pub fn kept(mut self) -> Kept<'a> {
        let path = self.paths.remove(&self.now).unwrap_or_default();
        let put_back = path.iter().any(|i| self.all[*i].put_back);
        let mut steps: Vec<Step> = Vec::with_capacity(path.len());
        for version in path.iter().map(|i| &self.all[*i]) {
            let step = |text, moved_here| Step { author: version.by.clone(), text, moved_here };
            // One that was given up can have got its neighbour's author.
            steps.pop_if(|last| last.author == version.by && !last.moved_here);
            let is_there = steps.last().is_some_and(|last| last.author == version.by);
            if let Some(held) = version.moved_here.filter(|_| !is_there) {
                steps.push(step(Some(held), true));
            }
            if version.moved_here.is_none_or(|held| version.text != Some(held)) {
                steps.push(step(version.text, false));
            }
        }
        Kept { steps, put_back }
    }
}

/// It has a letter or a digit: a brace or an empty line is in many files.
pub(super) fn says_something(line: &[u8]) -> bool {
    line.iter().any(|b| b.is_ascii_alphanumeric() || !b.is_ascii())
}

/// The lines of `text` that say something.
pub(super) fn lines(text: &[u8]) -> HashSet<&[u8]> {
    text.split(|b| *b == b'\n').filter(|line| says_something(line)).collect()
}
