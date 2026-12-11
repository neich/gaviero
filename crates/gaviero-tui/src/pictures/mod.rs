//! Pictures in the kitty terminal: image files, typeset equations, PDF pages.
//!
//! [`Pictures`] knows every picture the screen asked for. A picture is named
//! by a [`Key`]; asking for one ([`Pictures::get`]) never blocks: an unknown
//! one is noted as wanted, the main loop runs its [`Job`] on a worker thread
//! and the result comes back as `Event::PictureDone`. The picture is then
//! sent to the terminal ([`kitty`]) and shown by placeholder cells, which the
//! render code paints like any other cell.
//!
//! With pictures off ([`Pictures::off`], every terminal but kitty) nothing is
//! ever loaded or sent, and the screen is what it was before pictures existed.

pub(crate) mod image_file;
pub(crate) mod kitty;
pub(crate) mod math;
pub(crate) mod pdf;

#[cfg(test)]
mod off_baseline;
#[cfg(test)]
pub(crate) mod testkit;
#[cfg(test)]
pub(crate) mod tests;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::event::Event;

/// Overrides whether pictures are shown: `0` off, `1`..=`255` on with that
/// slot (a session host gives each tab its own; see [`kitty::slot_range`]).
pub(crate) const PICTURES_ENV: &str = "GAVIERO_PICTURES";

/// Decoded bytes kept in the terminal. kitty itself drops the oldest pictures
/// beyond 320 MB, shared by everything drawing in that window.
const BUDGET: u64 = 128 * 1024 * 1024;

/// Jobs running at once.
const MAX_RUNNING: usize = 2;

/// How long a PDF page has to be wanted before it is made: dragging the edge
/// of the window asks for every width in between.
const PAGE_SETTLE: Duration = Duration::from_millis(150);

/// Cell size assumed when the terminal does not tell.
const DEFAULT_CELL_PX: (u16, u16) = (10, 20);

/// What picture is wanted, and at what size.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    /// An image file. `target` is the path as the document writes it;
    /// `base` the folder it is relative to; `latex` adds what LaTeX leaves
    /// out (the extension); `max` the most columns and rows it may take.
    File {
        target: String,
        base: Option<PathBuf>,
        latex: bool,
        max: (u16, u16),
    },
    /// A formula ([`math::normalise`], after its document's macros), drawn
    /// two columns in on a page of `max_cols`.
    Math { latex: String, max_cols: u16 },
    /// A page of a PDF file, from 1. Its size is known beforehand
    /// ([`Pictures::reserve`]).
    Page { path: PathBuf, page: u32, cols: u16 },
}

/// A picture that can be painted: its id and size in cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Placed {
    pub id: u32,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lookup {
    Ready(Placed),
    Waiting,
    /// Why there is no picture.
    Failed(String),
}

/// A picture ready to send.
#[derive(Debug)]
pub(crate) struct Image {
    pub png: Vec<u8>,
    pub cols: u16,
    pub rows: u16,
}

/// Work for a worker thread.
pub(crate) enum Job {
    Picture(PictureJob),
    /// Read the page sizes of the PDF at this path.
    PdfPages(PathBuf),
}

/// Make one picture.
pub(crate) struct PictureJob {
    id: u32,
    key: Key,
    /// Its size in cells, if that is known beforehand.
    size: Option<(u16, u16)>,
    cell_px: (u16, u16),
    allowed: Arc<Vec<PathBuf>>,
}

/// What a [`PictureJob`] came to.
#[derive(Debug)]
pub(crate) struct Done {
    id: u32,
    key: Key,
    cell_px: (u16, u16),
    /// The file it read, under every spelling a change may be reported by.
    paths: Vec<PathBuf>,
    result: Result<Image, String>,
}

/// Whether pictures can be shown, and the slot their ids come from.
pub(crate) fn support(gaviero_pictures: Option<&str>, term: Option<&str>) -> Option<u8> {
    match gaviero_pictures {
        Some(value) => value.parse().ok().filter(|&slot| slot > 0),
        None => (term == Some("xterm-kitty")).then_some(0),
    }
}

/// [`support`] for this process's environment.
pub(crate) fn support_here() -> Option<u8> {
    let var = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
    support(var(PICTURES_ENV).as_deref(), var("TERM").as_deref())
}

enum State {
    /// Asked for, size not known yet.
    Loading,
    /// Known size; its image may or may not be in the terminal.
    Ready { cols: u16, rows: u16 },
    Failed(String),
}

struct Entry {
    key: Key,
    state: State,
    /// Since when its image has been wanted.
    wanted: Option<Instant>,
    running: bool,
    /// Its image is in the terminal.
    sent: bool,
    /// Frame it was last painted in.
    touched: u64,
    paths: Vec<PathBuf>,
}

struct Inner {
    /// `None`: pictures are off.
    slot: Option<u8>,
    cell_px: (u16, u16),
    allowed: Arc<Vec<PathBuf>>,
    /// Every picture known, by id; `keys` finds the id.
    entries: BTreeMap<u32, Entry>,
    keys: HashMap<Key, u32>,
    /// The next id's lower 16 bits.
    next: u32,
    frame: u64,
    running: usize,
    /// PDF files whose pages are to be read, and those being read.
    pdfs_wanted: BTreeSet<PathBuf>,
    pdfs_running: BTreeSet<PathBuf>,
    /// Files that changed while a job was running: what it read may be old.
    changed_meanwhile: Vec<PathBuf>,
    outbox: Vec<u8>,
    budget: u64,
    generation: u64,
    epoch: u64,
}

pub(crate) struct Pictures {
    /// `RefCell`: the render path asks for and touches pictures through
    /// `&self`, and the TUI is single-threaded (like `Buffer::fold_cache`).
    inner: RefCell<Inner>,
}

impl Pictures {
    fn with_slot(slot: Option<u8>, cell_px: (u16, u16)) -> Self {
        Self {
            inner: RefCell::new(Inner {
                slot,
                cell_px,
                allowed: Arc::default(),
                entries: BTreeMap::new(),
                keys: HashMap::new(),
                next: 1,
                frame: 0,
                running: 0,
                pdfs_wanted: BTreeSet::new(),
                pdfs_running: BTreeSet::new(),
                changed_meanwhile: Vec::new(),
                outbox: Vec::new(),
                budget: BUDGET,
                generation: 0,
                epoch: 0,
            }),
        }
    }

    /// No pictures.
    pub fn off() -> Self {
        Self::with_slot(None, DEFAULT_CELL_PX)
    }

    /// Pictures if this terminal can show them. Only `main` asks: no test may
    /// depend on the terminal it runs in.
    pub fn detect() -> Self {
        let pictures = Self::with_slot(support_here(), DEFAULT_CELL_PX);
        if pictures.on() {
            pictures.refresh_cell_px();
        }
        pictures
    }

    #[cfg(test)]
    pub fn for_test(slot: u8, cell_px: (u16, u16)) -> Self {
        Self::with_slot(Some(slot), cell_px)
    }

    pub fn on(&self) -> bool {
        self.inner.borrow().slot.is_some()
    }

    /// The folders pictures may come from, besides the document's own.
    pub fn set_allowed(&self, folders: Vec<PathBuf>) {
        self.inner.borrow_mut().allowed = Arc::new(folders);
    }

    /// Ask the terminal how large its cells are. A new size (the font was
    /// zoomed) drops every picture: they were made for the old one.
    pub fn refresh_cell_px(&self) {
        let px = match crossterm::terminal::window_size() {
            Ok(size) => cell_px_of(size.columns, size.rows, size.width, size.height),
            Err(_) => None,
        };
        self.set_cell_px(px.unwrap_or(DEFAULT_CELL_PX));
    }

    fn set_cell_px(&self, cell_px: (u16, u16)) {
        let mut inner = self.inner.borrow_mut();
        if inner.cell_px != cell_px {
            inner.cell_px = cell_px;
            inner.drop_all();
        }
    }

    pub fn cell_px(&self) -> (u16, u16) {
        self.inner.borrow().cell_px
    }

    /// The picture for `key`, or that it is being made.
    pub fn get(&self, key: &Key) -> Lookup {
        let mut inner = self.inner.borrow_mut();
        if inner.slot.is_none() {
            return Lookup::Failed("pictures are off".to_string());
        }
        if let Some(&id) = inner.keys.get(key) {
            return match &inner.entries[&id].state {
                State::Loading => Lookup::Waiting,
                State::Ready { cols, rows } => Lookup::Ready(Placed {
                    id,
                    cols: *cols,
                    rows: *rows,
                }),
                State::Failed(why) => Lookup::Failed(why.clone()),
            };
        }
        let id = inner.add(key.clone(), State::Loading);
        inner.want(id);
        Lookup::Waiting
    }

    /// Room for a picture whose size is known beforehand. Nothing is loaded
    /// until a row of it is painted ([`touch`](Self::touch)).
    pub fn reserve(&self, key: Key, cols: u16, rows: u16) -> Placed {
        let mut inner = self.inner.borrow_mut();
        let mut known = inner.keys.get(&key).copied();
        // Of another size: the file has changed since.
        if let Some(id) = known
            && let State::Ready { cols: c, rows: r } = inner.entries[&id].state
            && (c, r) != (cols, rows)
        {
            inner.drop_where_id(id);
            known = None;
        }
        let id = known.unwrap_or_else(|| inner.add(key, State::Ready { cols, rows }));
        Placed { id, cols, rows }
    }

    /// Why the picture for `key` could not be made, if it was tried.
    pub fn failure(&self, key: &Key) -> Option<String> {
        let inner = self.inner.borrow();
        match &inner.entries.get(inner.keys.get(key)?)?.state {
            State::Failed(why) => Some(why.clone()),
            _ => None,
        }
    }

    /// Read the page sizes of the PDF at `path`: `Event::PdfPages` will have
    /// them.
    pub fn want_pdf(&self, path: &Path) {
        let mut inner = self.inner.borrow_mut();
        if inner.slot.is_some() {
            inner.pdfs_wanted.insert(path.to_path_buf());
        }
    }

    /// The pages of `path` have been read.
    pub fn pdf_read(&self, path: &Path) {
        let mut inner = self.inner.borrow_mut();
        if inner.pdfs_running.remove(path) {
            inner.job_ended();
        }
    }

    /// The file picture `id` shows.
    pub fn path_of(&self, id: u32) -> Option<PathBuf> {
        self.inner.borrow().entries.get(&id)?.paths.first().cloned()
    }

    /// A row of picture `id` is being painted: keep it in the terminal, and
    /// send its image if it is not there.
    pub fn touch(&self, id: u32) {
        let mut inner = self.inner.borrow_mut();
        let frame = inner.frame;
        let Some(entry) = inner.entries.get_mut(&id) else {
            return;
        };
        entry.touched = frame;
        if !entry.sent && matches!(entry.state, State::Ready { .. }) {
            inner.want(id);
        }
    }

    /// Before a frame is drawn: make room in the terminal by deleting the
    /// images seen least recently, never one of the last frame.
    pub fn begin_frame(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.evict();
        inner.frame += 1;
    }

    /// The jobs to start now.
    pub fn take_jobs(&self, now: Instant) -> Vec<Job> {
        let mut inner = self.inner.borrow_mut();
        let mut jobs = inner.take_pdf_jobs();
        let frame = inner.frame;
        for id in inner.wanted_ids() {
            if inner.running >= MAX_RUNNING {
                break;
            }
            let (cell_px, allowed) = (inner.cell_px, inner.allowed.clone());
            let Some(entry) = inner.entries.get_mut(&id) else {
                continue;
            };
            let size = match entry.state {
                State::Ready { cols, rows } => Some((cols, rows)),
                _ => None,
            };
            // Wanted to be painted again, but scrolled away since.
            if size.is_some() && entry.touched != frame {
                entry.wanted = None;
                continue;
            }
            let wanted_for = entry.wanted.map(|since| now.saturating_duration_since(since));
            if matches!(entry.key, Key::Page { .. }) && wanted_for < Some(PAGE_SETTLE) {
                continue;
            }
            entry.wanted = None;
            entry.running = true;
            jobs.push(Job::Picture(PictureJob {
                id,
                key: entry.key.clone(),
                size,
                cell_px,
                allowed,
            }));
            inner.running += 1;
        }
        jobs
    }

    /// Take in a finished job.
    pub fn done(&self, done: Done) {
        let mut inner = self.inner.borrow_mut();
        let outdated = done.paths.iter().any(|p| inner.changed_meanwhile.contains(p));
        inner.job_ended();
        inner.take_in(done, outdated);
    }

    /// `path` changed on disk: whatever shows it has to be read again.
    pub fn forget(&self, path: &Path) {
        let mut inner = self.inner.borrow_mut();
        if inner.running > 0 && !inner.changed_meanwhile.iter().any(|p| p == path) {
            inner.changed_meanwhile.push(path.to_path_buf());
        }
        inner.drop_where(|entry| entry.paths.iter().any(|p| p == path));
    }

    /// Look again for the files that could not be shown.
    pub fn forget_failed(&self) {
        self.inner
            .borrow_mut()
            .drop_where(|entry| entry.is_of_file() && matches!(entry.state, State::Failed(_)));
    }

    /// Read the files outside `folders` again: nothing watches those.
    pub fn forget_outside(&self, folders: &[&Path]) {
        self.inner.borrow_mut().drop_where(|entry| {
            !entry.paths.is_empty()
                && !entry
                    .paths
                    .iter()
                    .any(|p| folders.iter().any(|f| p.starts_with(f)))
        });
    }

    /// Bytes to write to the terminal before the next frame.
    pub fn take_outbox(&self) -> Vec<u8> {
        std::mem::take(&mut self.inner.borrow_mut().outbox)
    }

    /// Delete every picture this process may have in the terminal.
    pub fn clear_terminal(&self) {
        let mut inner = self.inner.borrow_mut();
        if let Some((lo, hi)) = inner.slot.map(kitty::slot_range) {
            inner.outbox.extend(kitty::delete_range(lo, hi));
        }
    }

    /// Goes up when a picture that was being made is ready or has failed.
    pub fn generation(&self) -> u64 {
        self.inner.borrow().generation
    }

    /// Goes up when ids given out earlier are no longer valid.
    pub fn epoch(&self) -> u64 {
        self.inner.borrow().epoch
    }

    #[cfg(test)]
    pub fn set_budget(&self, bytes: u64) {
        self.inner.borrow_mut().budget = bytes;
    }

    /// Run the jobs due, on this thread.
    #[cfg(test)]
    pub fn run_due(&self) -> Vec<Event> {
        let now = Instant::now() + Duration::from_secs(1);
        self.take_jobs(now).into_iter().map(Job::run).collect()
    }

    /// Run every picture job due, on this thread, until none is left.
    #[cfg(test)]
    pub fn run_jobs(&self) -> usize {
        let mut ran = 0;
        loop {
            let events = self.run_due();
            if events.is_empty() {
                return ran;
            }
            for event in events {
                ran += 1;
                match event {
                    Event::PictureDone(done) => self.done(*done),
                    other => panic!("a picture job ended in {other:?}"),
                }
            }
        }
    }
}

/// Cell size from what the terminal reports, `None` when it does not know.
pub(crate) fn cell_px_of(columns: u16, rows: u16, width: u16, height: u16) -> Option<(u16, u16)> {
    let px = (width.checked_div(columns)?, height.checked_div(rows)?);
    (px.0 > 0 && px.1 > 0).then_some(px)
}

impl Entry {
    fn is_of_file(&self) -> bool {
        matches!(self.key, Key::File { .. } | Key::Page { .. })
    }
}

impl Inner {
    fn take_pdf_jobs(&mut self) -> Vec<Job> {
        let due: Vec<PathBuf> = self
            .pdfs_wanted
            .difference(&self.pdfs_running)
            .take(MAX_RUNNING.saturating_sub(self.running))
            .cloned()
            .collect();
        for path in &due {
            self.pdfs_wanted.remove(path);
            self.pdfs_running.insert(path.clone());
            self.running += 1;
        }
        due.into_iter().map(Job::PdfPages).collect()
    }

    fn job_ended(&mut self) {
        self.running = self.running.saturating_sub(1);
        if self.running == 0 {
            self.changed_meanwhile.clear();
        }
    }

    fn add(&mut self, key: Key, state: State) -> u32 {
        if self.next > 0xFFFF {
            self.drop_all();
            self.next = 1;
        }
        let id = u32::from(self.slot.unwrap_or(0)) << 16 | self.next;
        self.next += 1;
        self.keys.insert(key.clone(), id);
        self.entries.insert(
            id,
            Entry {
                key,
                state,
                wanted: None,
                running: false,
                sent: false,
                touched: self.frame,
                paths: Vec::new(),
            },
        );
        id
    }

    fn want(&mut self, id: u32) {
        if let Some(entry) = self.entries.get_mut(&id)
            && !entry.running
        {
            entry.wanted.get_or_insert_with(Instant::now);
        }
    }

    fn wanted_ids(&self) -> Vec<u32> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.wanted.is_some())
            .map(|(&id, _)| id)
            .collect()
    }

    /// Forget every picture. The ids in use so far mean nothing any more.
    fn drop_all(&mut self) {
        if let Some(slot) = self.slot
            && self.entries.values().any(|entry| entry.sent)
        {
            let (lo, hi) = kitty::slot_range(slot);
            self.outbox.extend(kitty::delete_range(lo, hi));
        }
        self.entries.clear();
        self.keys.clear();
        self.epoch += 1;
    }

    fn drop_where(&mut self, gone: impl Fn(&Entry) -> bool) {
        let ids: Vec<u32> = self
            .entries
            .iter()
            .filter(|(_, entry)| gone(entry))
            .map(|(&id, _)| id)
            .collect();
        for &id in &ids {
            if let Some(entry) = self.entries.remove(&id) {
                self.keys.remove(&entry.key);
                if entry.sent {
                    self.outbox.extend(kitty::delete(id));
                }
            }
        }
        if !ids.is_empty() {
            self.epoch += 1;
        }
    }

    /// Decoded size of an image in the terminal.
    fn cost(&self, entry: &Entry) -> u64 {
        match entry.state {
            State::Ready { cols, rows } if entry.sent => {
                let (w, h) = self.cell_px;
                u64::from(cols) * u64::from(w) * u64::from(rows) * u64::from(h) * 4
            }
            _ => 0,
        }
    }

    fn evict(&mut self) {
        let mut total: u64 = self.entries.values().map(|entry| self.cost(entry)).sum();
        while total > self.budget {
            let oldest = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.sent && entry.touched < self.frame)
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(&id, entry)| (id, self.cost(entry)));
            let Some((id, cost)) = oldest else {
                break;
            };
            total -= cost;
            self.outbox.extend(kitty::delete(id));
            if let Some(entry) = self.entries.get_mut(&id) {
                entry.sent = false;
            }
        }
    }

    fn take_in(&mut self, done: Done, outdated: bool) {
        let (cell_px, frame) = (self.cell_px, self.frame);
        let Some(entry) = self.entries.get_mut(&done.id) else {
            return;
        };
        if entry.key != done.key || done.cell_px != cell_px {
            return;
        }
        entry.running = false;
        entry.paths = done.paths;
        // The file changed while it was read.
        if outdated {
            match entry.state {
                State::Loading => self.want(done.id),
                _ => self.drop_where_id(done.id),
            }
            return;
        }
        let was_loading = matches!(entry.state, State::Loading);
        match done.result {
            Ok(image) => {
                match entry.state {
                    State::Ready { cols, rows } if (cols, rows) != (image.cols, image.rows) => {
                        // Sent again with another size: what was laid out
                        // for the old one is wrong now.
                        self.drop_where_id(done.id);
                        return;
                    }
                    _ => {}
                }
                entry.state = State::Ready {
                    cols: image.cols,
                    rows: image.rows,
                };
                entry.sent = true;
                entry.touched = frame;
                self.outbox
                    .extend(kitty::transmit(done.id, image.cols, image.rows, &image.png));
            }
            Err(why) => {
                tracing::debug!("picture {:?}: {why}", entry.key);
                entry.state = State::Failed(why);
                if !was_loading {
                    self.epoch += 1;
                }
            }
        }
        if was_loading {
            self.generation += 1;
        }
    }

    fn drop_where_id(&mut self, id: u32) {
        let Some(key) = self.entries.get(&id).map(|entry| entry.key.clone()) else {
            return;
        };
        self.drop_where(|entry| entry.key == key);
    }
}

thread_local! {
    static RUNNING_JOB: Cell<bool> = const { Cell::new(false) };
}

/// Whether this thread is running a [`Job`], whose panics are caught: the
/// panic hook must then leave the terminal alone.
pub(crate) fn running_job() -> bool {
    RUNNING_JOB.get()
}

/// `work`'s result, or `Err` when it panics.
fn guarded<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    RUNNING_JOB.set(true);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    RUNNING_JOB.set(false);
    result.unwrap_or_else(|_| Err("cannot be drawn".to_string()))
}

impl Job {
    /// Do the work. Blocks (file reads, decoding, other programs): for a
    /// worker thread.
    pub fn run(self) -> Event {
        match self {
            Self::Picture(job) => job.run(),
            Self::PdfPages(path) => {
                let result = guarded(|| pdf::pages(&path));
                Event::PdfPages { path, result }
            }
        }
    }
}

impl PictureJob {
    fn run(self) -> Event {
        let mut paths = Vec::new();
        let result = guarded(|| match &self.key {
            Key::File {
                target,
                base,
                latex,
                max,
            } => {
                let wanted = image_file::Wanted {
                    target,
                    base: base.as_deref(),
                    latex: *latex,
                    allowed: &self.allowed,
                };
                image_file::find(&wanted, &mut paths)
                    .and_then(|path| image_file::load(&path, *max, self.cell_px))
            }
            Key::Math { latex, max_cols } => math::typeset(latex, *max_cols, self.cell_px),
            Key::Page { path, page, cols } => {
                paths = image_file::spellings(path);
                let (cols, rows) = self.size.unwrap_or((*cols, 1));
                let width = u32::from(cols) * u32::from(self.cell_px.0);
                let png = image_file::small_enough(pdf::page_png(path, *page, width)?)?;
                Ok(Image { png, cols, rows })
            }
        });
        Event::PictureDone(Box::new(Done {
            id: self.id,
            key: self.key,
            cell_px: self.cell_px,
            paths,
            result,
        }))
    }
}
