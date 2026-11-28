//! The status digest this TUI reports to its remote hub (protocol 1.12,
//! `InstanceInfo.status`): conversation counts and one headline, shown on
//! the phone's instance row. The headline is the only conversation content
//! the instance directory carries (Plan C invariant 14, narrowed), so it is
//! secret-scanned, stripped of absolute paths and cut to
//! [`HEADLINE_MAX_CHARS`].

use std::time::{Duration, Instant};

use gaviero_core::instance_status::{ConvState, InstanceStatus};
use gaviero_remote::dto::InstanceStatusDigest;

use super::App;

/// Longest headline, in characters.
pub(crate) const HEADLINE_MAX_CHARS: usize = 80;
/// How often the project note is re-read for the headline.
const NOTE_EVERY: Duration = Duration::from_secs(30);

/// Counts and headline for `status`. Headline priority: the oldest wait
/// (permission, then question by age), then the oldest review, then the
/// user's `note`, then the agent's latest thread.
pub(crate) fn status_digest(status: &InstanceStatus, note: Option<&str>) -> InstanceStatusDigest {
    let count = |pred: fn(ConvState) -> bool| {
        status.conversations.iter().filter(|c| pred(c.state)).count() as u32
    };
    let oldest = |pred: fn(ConvState) -> bool| {
        status
            .conversations
            .iter()
            .filter(|c| pred(c.state))
            .min_by_key(|c| c.state_since_ms)
    };
    let title = |t: &str| if t.trim().is_empty() { "chat".to_string() } else { t.trim().to_string() };
    let headline = if let Some(c) = oldest(ConvState::is_waiting) {
        Some(match c.state {
            ConvState::WaitingQuestion => format!("Question · {}", title(&c.title)),
            _ => format!("Waiting: permission · {}", title(&c.title)),
        })
    } else if let Some(c) = oldest(|s| s == ConvState::Review) {
        Some(format!("Review · {}", title(&c.title)))
    } else {
        note.map(str::to_string)
            .filter(|n| !n.trim().is_empty())
            .or_else(|| status.thread.clone())
    };
    InstanceStatusDigest {
        working: count(|s| s == ConvState::Working),
        waiting: count(ConvState::is_waiting),
        review: count(|s| s == ConvState::Review),
        headline: headline
            .map(|h| scrub_headline(&h))
            .filter(|h| !h.is_empty()),
    }
}

/// One line for the instance directory: secrets redacted, absolute paths
/// reduced to their last component, whitespace collapsed, at most
/// [`HEADLINE_MAX_CHARS`] characters (cut on a character boundary).
pub(crate) fn scrub_headline(text: &str) -> String {
    let (redacted, _) = gaviero_core::secret_scan::redact(text);
    let words: Vec<String> = redacted.split_whitespace().map(scrub_word).collect();
    let line = words.join(" ");
    if line.chars().count() <= HEADLINE_MAX_CHARS {
        return line;
    }
    let mut cut: String = line.chars().take(HEADLINE_MAX_CHARS - 1).collect();
    cut.push('…');
    cut
}

fn scrub_word(word: &str) -> String {
    let core = word.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | ',' | ';' | '`' | '[' | ']'));
    if !is_absolute_path(core) {
        return word.to_string();
    }
    let last = core
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    word.replacen(core, last, 1)
}

fn is_absolute_path(s: &str) -> bool {
    let b = s.as_bytes();
    (s.starts_with('/') && s.len() > 1)
        || s.starts_with("~/")
        || s.starts_with("\\\\")
        || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
}

impl App {
    /// Send the remote hub this instance's digest when it changed. The
    /// project note is re-read at most every [`NOTE_EVERY`].
    pub(crate) fn publish_remote_status(&mut self, status: &InstanceStatus) {
        let Some(handle) = &self.remote.handle else {
            return;
        };
        let stale = self
            .note_cache
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= NOTE_EVERY);
        if stale {
            let dir = gaviero_core::overview::card_dir_for(&status.target);
            self.note_cache = Some((Instant::now(), gaviero_core::overview::read_note(&dir)));
        }
        let note = self.note_cache.as_ref().and_then(|(_, n)| n.as_deref());
        let digest = status_digest(status, note);
        if self.last_digest.as_ref() == Some(&digest) {
            return;
        }
        if handle
            .try_send(gaviero_remote::server::HubInput::Status(Some(digest.clone())))
            .is_ok()
        {
            self.last_digest = Some(digest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gaviero_core::instance_status::ConvStatus;
    use std::path::PathBuf;

    fn status(convs: Vec<(&str, ConvState, i64)>, thread: Option<&str>) -> InstanceStatus {
        let mut s = InstanceStatus::new(PathBuf::from("/w"), PathBuf::from("/w"), vec![], "w".into());
        s.conversations = convs
            .into_iter()
            .enumerate()
            .map(|(i, (title, state, since))| ConvStatus {
                id: format!("c{i}"),
                title: title.into(),
                state,
                state_since_ms: since,
                last_turn_end_ms: None,
                background_agents: 0,
            })
            .collect();
        s.thread = thread.map(str::to_string);
        s
    }

    #[test]
    fn headline_priority_order() {
        let s = status(
            vec![
                ("Busy", ConvState::Working, 1),
                ("Later ask", ConvState::WaitingQuestion, 50),
                ("Early perm", ConvState::WaitingPermission, 10),
                ("Rev", ConvState::Review, 5),
            ],
            Some("thread"),
        );
        let d = status_digest(&s, Some("note"));
        assert_eq!((d.working, d.waiting, d.review), (1, 2, 1));
        assert_eq!(d.headline.as_deref(), Some("Waiting: permission · Early perm"));
        let s = status(vec![("Ask", ConvState::WaitingQuestion, 1)], None);
        assert_eq!(status_digest(&s, None).headline.as_deref(), Some("Question · Ask"));
        let s = status(vec![("Rev", ConvState::Review, 5), ("Idle", ConvState::Idle, 1)], Some("t"));
        assert_eq!(status_digest(&s, Some("note")).headline.as_deref(), Some("Review · Rev"));
        let s = status(vec![("Idle", ConvState::Idle, 1)], Some("Refactoring the parser"));
        assert_eq!(status_digest(&s, Some("next: tests")).headline.as_deref(), Some("next: tests"));
        assert_eq!(status_digest(&s, None).headline.as_deref(), Some("Refactoring the parser"));
        assert_eq!(status_digest(&s, Some("  ")).headline.as_deref(), Some("Refactoring the parser"));
        let s = status(vec![], None);
        assert_eq!(status_digest(&s, None).headline, None);
    }

    #[test]
    fn headline_redacts_and_scrubs_paths() {
        let out = scrub_headline("fix /home/alice/secret-proj/src/main.rs and ~/notes/todo.md");
        assert_eq!(out, "fix main.rs and todo.md");
        let out = scrub_headline(r"see (C:\Users\bob\work\app.rs), D:/x/y/");
        assert_eq!(out, "see (app.rs), y");
        assert!(!out.contains("bob"));
        let key = "sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"; // pragma: allowlist secret
        let out = scrub_headline(&format!("token {key} leaked"));
        assert!(!out.contains("ABCDEFGHIJKLMNOP"), "{out}");
        // Relative paths and plain words stay.
        assert_eq!(scrub_headline("edit src/lib.rs now"), "edit src/lib.rs now");
        assert_eq!(scrub_headline("a\nmulti\tline  text"), "a multi line text");
    }

    #[test]
    fn headline_cuts_at_char_boundary() {
        let long = "é".repeat(200);
        let out = scrub_headline(&long);
        assert_eq!(out.chars().count(), HEADLINE_MAX_CHARS);
        assert!(out.ends_with('…'));
        let exact = "x".repeat(HEADLINE_MAX_CHARS);
        assert_eq!(scrub_headline(&exact), exact);
    }
}
