//! Plain-language summaries of a project's recent work, written by a model,
//! for the session host's Overview.
//!
//! **What is summarised.** The same segments the recap covers
//! ([`super::recap::select_segments`]): the most recently active stretch of
//! work since a `/reset`, plus up to four earlier ones from the 48 h before
//! it, from every conversation of the project. Each segment gets its own
//! summary — a one-line headline (the card) and a few sentences (the summary
//! view) — keyed by the segment's id, so a project's summary shows which
//! conversation each part comes from.
//!
//! **When the model is called.** Once per segment and content: a finished
//! segment is summarised once and cached; the open one again only after new
//! turns ended in it ([`plan_summary`] decides, [`summarize`] calls,
//! [`record_summary`] stores). A failed attempt is retried after
//! [`RETRY_AFTER_MS`], or at once when forced. Turns still running are left
//! out until they end.
//!
//! **Where.** The cache is machine-local — `$GAVIERO_OVERVIEW_DIR`, else
//! `<data local dir>/gaviero/overview` — one JSON file per card, never inside
//! a workspace. The model runs with that folder as its working directory and
//! a read-only tool surface, so it sees no project instructions or MCP
//! servers and can change nothing.
//!
//! **Settings** (the project's settings cascade, [`SummaryConfig`]):
//! `overview.summary.enabled` (default `true`; `false` keeps the project's
//! HISTORY away from any model) and `overview.summary.model` (default
//! [`DEFAULT_SUMMARY_MODEL`]). Secrets are redacted from the prompt.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::recap::{
    RawTurn, Segment, annotations_of, collapse, cut, read_conversations, select_segments,
};
use crate::history::TurnStatus;
use crate::memory::annotations::parse_and_strip;
use crate::swarm::backend::{AgentBackend, CompletionRequest, executor, shared};
use crate::workspace::{LayeredSettings, settings};

/// The model that writes summaries unless `overview.summary.model` says
/// otherwise: cheap, but not the cheapest.
pub const DEFAULT_SUMMARY_MODEL: &str = "claude:sonnet";
/// Overrides the machine-local cache folder (tests).
pub const OVERVIEW_DIR_ENV: &str = "GAVIERO_OVERVIEW_DIR";
/// A failed segment is not tried again for this long unless forced.
pub const RETRY_AFTER_MS: i64 = 10 * 60 * 1000;
/// One model call may take this long before it counts as failed.
pub const SUMMARY_TIMEOUT: Duration = Duration::from_secs(240);
/// Longest headline kept.
pub const HEADLINE_CHARS: usize = 120;
/// Longest summary kept.
pub const SUMMARY_CHARS: usize = 1200;

/// Newest turns of a segment the prompt shows in full; older ones get one
/// line each.
const DETAILED_TURNS: usize = 30;
const PROMPT_CHARS: usize = 600;
const BRIEF_PROMPT_CHARS: usize = 160;
const RESPONSE_CHARS: usize = 1500;
const NOTE_CHARS: usize = 200;
const FALLBACK_CHARS: usize = 160;
const STORE_VERSION: u32 = 1;

const SYSTEM_PROMPT: &str = "You summarise a developer's recent work with coding agents for a \
dashboard. Answer with one JSON object and nothing else. Do not use any tools.";

/// Whether, and with which model, one project's summaries are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryConfig {
    pub enabled: bool,
    /// `provider:model`.
    pub model: String,
}

impl Default for SummaryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            model: DEFAULT_SUMMARY_MODEL.to_string(),
        }
    }
}

impl SummaryConfig {
    /// From the settings cascade governing `state_root` (user, workspace,
    /// folder).
    pub fn for_project(state_root: &Path) -> Self {
        let layers = LayeredSettings::for_folder(state_root);
        let enabled = layers
            .get(settings::OVERVIEW_SUMMARY_ENABLED)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let model = layers
            .get(settings::OVERVIEW_SUMMARY_MODEL)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(DEFAULT_SUMMARY_MODEL)
            .to_string();
        Self { enabled, model }
    }
}

/// What the model wrote about one segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentSummary {
    pub headline: String,
    pub summary: String,
    /// The `provider:model` that wrote it.
    pub model: String,
    pub built_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SummaryState {
    /// Covers every finished turn of the segment.
    Ready(SegmentSummary),
    /// Written before the segment's newest turns; an update is due.
    Outdated(SegmentSummary),
    /// Not summarised yet (or no turn of it has finished).
    Pending,
    /// The last attempt failed and there is no earlier summary.
    Failed(String),
    /// Summaries are off for this project.
    Off,
}

impl SummaryState {
    /// The summary to show, current or not.
    pub fn summary(&self) -> Option<&SegmentSummary> {
        match self {
            Self::Ready(s) | Self::Outdated(s) => Some(s),
            _ => None,
        }
    }
}

/// One segment of a project's summary.
#[derive(Debug, Clone, PartialEq)]
pub struct SummaryItem {
    /// `<conv id>/<first turn id>`, as [`super::SegmentRecap::id`].
    pub id: String,
    pub conv_id: String,
    /// The conversation's title.
    pub title: String,
    /// Starts at a recorded `/reset`.
    pub reset: bool,
    pub start_ms: i64,
    pub end_ms: i64,
    pub turns: usize,
    /// The newest agent `session_thread`, else the newest prompt: shown
    /// until a summary exists.
    pub fallback: String,
    pub state: SummaryState,
    /// Why the last attempt failed, also when an older summary is shown.
    pub error: Option<String>,
}

/// One project's summary: its segments, most recently active first.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectSummary {
    pub card_key: PathBuf,
    pub enabled: bool,
    pub model: String,
    pub items: Vec<SummaryItem>,
    pub built_ms: i64,
}

impl ProjectSummary {
    /// The oldest segment's start: the window the summary covers.
    pub fn since_ms(&self) -> Option<i64> {
        self.items.iter().map(|i| i.start_ms).min()
    }

    /// Segments still waiting for the model.
    pub fn pending(&self) -> usize {
        self.items
            .iter()
            .filter(|i| matches!(i.state, SummaryState::Pending | SummaryState::Outdated(_)))
            .count()
    }
}

/// One model call to make.
#[derive(Debug, Clone, PartialEq)]
pub struct SummaryJob {
    pub card_key: PathBuf,
    /// The segment's id.
    pub id: String,
    /// What the summary will cover: `<finished turns>:<newest finished turn id>`.
    pub content_key: String,
    pub model: String,
    /// When the segment was last active (newest work first).
    pub end_ms: i64,
    pub prompt: String,
}

// ── Cache ────────────────────────────────────────────────────────

/// The machine-local summary cache: one file per card.
#[derive(Debug, Clone)]
pub struct SummaryStore {
    dir: PathBuf,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoreFile {
    #[serde(default)]
    v: u32,
    #[serde(default)]
    card_key: PathBuf,
    /// Segment id → what is known about it.
    #[serde(default)]
    segments: BTreeMap<String, StoredSegment>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredSegment {
    /// The content the summary covers.
    #[serde(default)]
    content_key: String,
    #[serde(default)]
    summary: Option<SegmentSummary>,
    #[serde(default)]
    failed: Option<Failure>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Failure {
    content_key: String,
    model: String,
    error: String,
    at_ms: i64,
}

impl SummaryStore {
    pub fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// `$GAVIERO_OVERVIEW_DIR`, else `<data local dir>/gaviero/overview`.
    pub fn machine_default() -> Option<Self> {
        if let Some(v) = std::env::var_os(OVERVIEW_DIR_ENV).filter(|v| !v.is_empty()) {
            return Some(Self::at(PathBuf::from(v)));
        }
        Some(Self::at(dirs::data_local_dir()?.join("gaviero").join("overview")))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, card_key: &Path) -> PathBuf {
        let digest = Sha256::digest(card_key.to_string_lossy().as_bytes());
        let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        self.dir.join(format!("summaries-{hex}.json"))
    }

    fn load(&self, card_key: &Path) -> StoreFile {
        std::fs::read_to_string(self.path(card_key))
            .ok()
            .and_then(|text| serde_json::from_str::<StoreFile>(&text).ok())
            .filter(|f| f.card_key == card_key)
            .unwrap_or_default()
    }

    fn save(&self, card_key: &Path, file: &mut StoreFile) -> Result<()> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        file.v = STORE_VERSION;
        file.card_key = card_key.to_path_buf();
        let body = serde_json::to_vec_pretty(file)?;
        crate::turn_capture::store::atomic_write(&self.path(card_key), &body)
    }
}

// ── Planning ─────────────────────────────────────────────────────

/// The turns of a segment a summary covers: those that ended.
fn finished<'a>(seg: &'a Segment<'_>) -> Vec<&'a RawTurn> {
    seg.turns.iter().filter(|t| t.ended_ms.is_some()).collect()
}

fn content_key(done: &[&RawTurn]) -> Option<String> {
    done.last().map(|t| format!("{}:{}", done.len(), t.turn_id))
}

fn fallback_text(seg: &Segment<'_>) -> String {
    let thread = seg.turns.iter().rev().find_map(|t| {
        annotations_of(t)
            .and_then(|a| a.session_thread)
            .map(|s| collapse(&s))
            .filter(|s| !s.is_empty())
    });
    let text = thread.unwrap_or_else(|| {
        seg.turns
            .iter()
            .rev()
            .map(|t| collapse(&t.prompt))
            .find(|p| !p.is_empty())
            .unwrap_or_default()
    });
    cut(&text, FALLBACK_CHARS)
}

/// The summary of the project under `state_root` as the cache has it now,
/// and the model calls that would bring it up to date (newest segment
/// first). `force` retries failed segments at once. Entries for segments
/// no longer covered are dropped from the cache.
pub fn plan_summary(
    store: &SummaryStore,
    card_key: &Path,
    name: &str,
    state_root: &Path,
    config: &SummaryConfig,
    now_ms: i64,
    force: bool,
) -> (ProjectSummary, Vec<SummaryJob>) {
    let convs = read_conversations(state_root);
    let segments = select_segments(&convs, now_ms);
    let mut file = store.load(card_key);
    if !segments.is_empty() {
        let before = file.segments.len();
        file.segments.retain(|id, _| segments.iter().any(|s| &s.id == id));
        if file.segments.len() != before
            && let Err(e) = store.save(card_key, &mut file)
        {
            tracing::warn!("overview summary cache: {e:#}");
        }
    }

    let mut items = Vec::with_capacity(segments.len());
    let mut jobs = Vec::new();
    for seg in &segments {
        let done = finished(seg);
        let key = content_key(&done);
        let stored = file.segments.get(&seg.id);
        let summary = stored.and_then(|s| s.summary.clone());
        let failure = stored
            .and_then(|s| s.failed.as_ref())
            .filter(|f| Some(&f.content_key) == key.as_ref() && f.model == config.model);
        let up_to_date = stored.is_some_and(|s| Some(&s.content_key) == key.as_ref());
        let mut error = failure.map(|f| f.error.clone());
        let state = if !config.enabled {
            error = None;
            SummaryState::Off
        } else if let Some(current) = summary.clone().filter(|_| up_to_date) {
            error = None;
            SummaryState::Ready(current)
        } else {
            let waiting = failure.is_some_and(|f| !force && now_ms - f.at_ms < RETRY_AFTER_MS);
            if let Some(content) = key.clone().filter(|_| !waiting) {
                jobs.push(SummaryJob {
                    card_key: card_key.to_path_buf(),
                    id: seg.id.clone(),
                    content_key: content,
                    model: config.model.clone(),
                    end_ms: seg.end_ms(),
                    prompt: segment_prompt(name, seg, &done),
                });
            }
            match (summary, failure) {
                (Some(s), _) => SummaryState::Outdated(s),
                (None, Some(f)) if waiting => SummaryState::Failed(f.error.clone()),
                (None, _) => SummaryState::Pending,
            }
        };
        items.push(SummaryItem {
            id: seg.id.clone(),
            conv_id: seg.conv_id.to_string(),
            title: seg.title.to_string(),
            reset: seg.reset,
            start_ms: seg.start_ms(),
            end_ms: seg.end_ms(),
            turns: seg.turns.len(),
            fallback: fallback_text(seg),
            state,
            error,
        });
    }
    jobs.sort_by(|a, b| b.end_ms.cmp(&a.end_ms));
    let summary = ProjectSummary {
        card_key: card_key.to_path_buf(),
        enabled: config.enabled,
        model: config.model.clone(),
        items,
        built_ms: now_ms,
    };
    (summary, jobs)
}

/// Store what one model call produced: the summary, or why it failed (an
/// earlier summary of the segment is kept then).
pub fn record_summary(
    store: &SummaryStore,
    job: &SummaryJob,
    result: Result<(String, String), String>,
    now_ms: i64,
) -> Result<()> {
    let mut file = store.load(&job.card_key);
    let entry = file.segments.entry(job.id.clone()).or_default();
    match result {
        Ok((headline, summary)) => {
            entry.content_key = job.content_key.clone();
            entry.summary = Some(SegmentSummary {
                headline,
                summary,
                model: job.model.clone(),
                built_ms: now_ms,
            });
            entry.failed = None;
        }
        Err(error) => {
            entry.failed = Some(Failure {
                content_key: job.content_key.clone(),
                model: job.model.clone(),
                error,
                at_ms: now_ms,
            });
        }
    }
    store.save(&job.card_key, &mut file)
}

// ── Prompt ───────────────────────────────────────────────────────

fn when(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%a %d %b %H:%M").to_string())
        .unwrap_or_else(|| "?".to_string())
}

/// `text` cut to `max` chars, keeping its start and its end.
fn head_tail(text: &str, max: usize) -> String {
    let n = text.chars().count();
    if n <= max {
        return text.to_string();
    }
    let head = max * 2 / 3;
    let tail = max - head;
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(n - tail).collect();
    format!("{start} … {end}")
}

fn status_text(status: TurnStatus) -> &'static str {
    match status {
        TurnStatus::Complete => "complete",
        TurnStatus::Failed => "failed",
        TurnStatus::Cancelled => "cancelled",
        TurnStatus::Incomplete => "not finished",
    }
}

fn files_text(t: &RawTurn) -> Option<String> {
    if t.files == 0 {
        return None;
    }
    let mut out = format!("{} file{} changed", t.files, if t.files == 1 { "" } else { "s" });
    if t.kept + t.reverted > 0 {
        out.push_str(&format!(" ({} kept, {} reverted)", t.kept, t.reverted));
    } else if !t.reviewed {
        out.push_str(" (not reviewed)");
    }
    Some(out)
}

/// The prompt for one segment: what it is, how to answer, then its finished
/// turns — the newest [`DETAILED_TURNS`] in full (request, the agent's note,
/// an excerpt of the reply, its decisions and open questions), older ones
/// in one line. Secrets are redacted.
pub(crate) fn segment_prompt(project: &str, seg: &Segment<'_>, done: &[&RawTurn]) -> String {
    let mut out = String::new();
    out.push_str(&format!("Project: {project}\n"));
    out.push_str(&format!("Conversation: \"{}\"\n", seg.title));
    let origin = if seg.reset {
        format!("Started with a fresh context (/reset) on {}", when(seg.start_ms()))
    } else {
        format!("From the conversation's earliest recorded turn, {}", when(seg.start_ms()))
    };
    out.push_str(&format!(
        "{origin}; {} finished turn{}, last active {}.\n\n",
        done.len(),
        if done.len() == 1 { "" } else { "s" },
        when(seg.end_ms())
    ));
    out.push_str(
        "Summarise this stretch of work for the developer who did it, so they can pick it up again later.\n\
         - Plain, simple language: what was done and why, what was decided, what is still open or waiting for them.\n\
         - No code, no markdown, no file paths unless one is the point.\n\
         - \"headline\": one line of at most 90 characters saying what was done.\n\
         - \"summary\": 2 to 5 short sentences.\n\
         Reply with only this JSON object: {\"headline\": \"...\", \"summary\": \"...\"}\n\n\
         The turns, oldest first. \"User\" is the developer's request; \"Agent\" is an excerpt of the agent's reply.\n",
    );
    let detailed_from = done.len().saturating_sub(DETAILED_TURNS);
    for (i, t) in done.iter().enumerate() {
        let mut head = format!("\n## Turn {} · {} · {}", i + 1, when(t.started_ms), status_text(t.status));
        if let Some(files) = files_text(t) {
            head.push_str(&format!(" · {files}"));
        }
        out.push_str(&head);
        out.push('\n');
        let ann = annotations_of(t);
        let thread = ann
            .as_ref()
            .and_then(|a| a.session_thread.as_deref())
            .map(collapse)
            .filter(|s| !s.is_empty());
        if i < detailed_from {
            out.push_str(&format!("User: {}\n", cut(&collapse(&t.prompt), BRIEF_PROMPT_CHARS)));
            if let Some(thread) = thread {
                out.push_str(&format!("Agent's note: {}\n", cut(&thread, NOTE_CHARS)));
            }
            continue;
        }
        out.push_str(&format!("User: {}\n", cut(&collapse(&t.prompt), PROMPT_CHARS)));
        if let Some(thread) = thread {
            out.push_str(&format!("Agent's note: {}\n", cut(&thread, NOTE_CHARS)));
        }
        if let Some(response) = t.response.as_deref() {
            let body = collapse(&parse_and_strip(response).stripped);
            if !body.is_empty() {
                out.push_str(&format!("Agent: {}\n", head_tail(&body, RESPONSE_CHARS)));
            }
        }
        if let Some(ann) = &ann {
            let decisions: Vec<String> = ann
                .flags
                .iter()
                .filter(|f| f.kind.trim().eq_ignore_ascii_case("decision"))
                .map(|f| cut(&collapse(&f.text), NOTE_CHARS))
                .filter(|s| !s.is_empty())
                .collect();
            if !decisions.is_empty() {
                out.push_str(&format!("Decisions: {}\n", decisions.join(" | ")));
            }
            let open: Vec<String> = ann
                .open_questions
                .iter()
                .map(|q| cut(&collapse(q), NOTE_CHARS))
                .filter(|s| !s.is_empty())
                .collect();
            if !open.is_empty() {
                out.push_str(&format!("Still open: {}\n", open.join(" | ")));
            }
        }
    }
    crate::secret_scan::redact(&out).0
}

// ── Model call ───────────────────────────────────────────────────

#[derive(Deserialize)]
struct ModelReply {
    #[serde(default)]
    headline: String,
    #[serde(default)]
    summary: String,
}

/// `(headline, summary)` from the model's reply: the JSON object it was
/// asked for, else its first line and the rest.
pub fn parse_summary(text: &str) -> Result<(String, String)> {
    if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}'))
        && start < end
        && let Ok(reply) = serde_json::from_str::<ModelReply>(&text[start..=end])
    {
        return finish(&reply.headline, &reply.summary);
    }
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("```"));
    let headline = lines
        .next()
        .map(|l| l.trim_start_matches('#').replace("**", ""))
        .unwrap_or_default();
    let rest: Vec<&str> = lines.collect();
    finish(&headline, &rest.join(" "))
}

fn finish(headline: &str, summary: &str) -> Result<(String, String)> {
    let summary = cut(&collapse(summary), SUMMARY_CHARS);
    let mut headline = collapse(headline);
    if headline.is_empty() {
        headline = summary
            .split_inclusive(['.', '!', '?'])
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
    }
    let headline = cut(&headline, HEADLINE_CHARS);
    if headline.is_empty() && summary.is_empty() {
        anyhow::bail!("the model returned no summary");
    }
    Ok((headline, summary))
}

/// Ask `job.model` for the summary, from `cwd` (the cache folder).
pub async fn summarize(job: &SummaryJob, cwd: &Path) -> Result<(String, String)> {
    let backend = shared::create_backend_for_model(&job.model, None)?;
    summarize_with(backend.as_ref(), job, cwd).await
}

/// [`summarize`] with a given backend. The request offers only `Read`:
/// an empty tool list would leave a Claude subprocess its whole default
/// set, and the prompt carries transcript text.
pub async fn summarize_with(
    backend: &dyn AgentBackend,
    job: &SummaryJob,
    cwd: &Path,
) -> Result<(String, String)> {
    std::fs::create_dir_all(cwd).with_context(|| format!("creating {}", cwd.display()))?;
    // A backend without system prompts gets the instructions up front.
    let (prompt, system_prompt) = if backend.capabilities().supports_system_prompt {
        (job.prompt.clone(), Some(SYSTEM_PROMPT.to_string()))
    } else {
        (format!("{SYSTEM_PROMPT}\n\n{}", job.prompt), None)
    };
    let request = CompletionRequest {
        prompt,
        system_prompt,
        workspace_root: cwd.to_path_buf(),
        additional_roots: Vec::new(),
        allowed_tools: vec!["Read".to_string()],
        file_attachments: Vec::new(),
        conversation_history: Vec::new(),
        file_refs: Vec::new(),
        effort: None,
        extra: Vec::new(),
        max_tokens: None,
        auto_approve: true,
        suppress_hooks: true,
        file_scope: crate::types::FileScope::default(),
        tool_policy: None,
        exposed_tools: None,
        write_gate: None,
        claims: None,
        mcp: None,
    };
    let outcome = tokio::time::timeout(
        SUMMARY_TIMEOUT,
        executor::complete_to_text(backend, request, None),
    )
    .await
    .map_err(|_| anyhow::anyhow!("no answer within {} s", SUMMARY_TIMEOUT.as_secs()))??;
    parse_summary(&outcome.text)
}
