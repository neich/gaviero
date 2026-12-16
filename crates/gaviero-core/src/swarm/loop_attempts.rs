//! The list of earlier loop passes that did not pass, for `{{ATTEMPTS}}`.
//!
//! `{{GATE_FEEDBACK}}` tells an agent what the previous pass broke. It does
//! not say what was tried before that, and it never carries a judge's
//! reason. An agent that cannot see its refused attempts tends to propose
//! them again, so a prompt may ask for the list.
//!
//! The list is opt-in (only a prompt that contains the placeholder gets
//! it), in memory, and kept for one run. This module only describes and
//! renders attempts; the loop in `pipeline.rs` decides what is one.

use super::loop_gate::GateFailure;

/// Placeholder an author puts in a loop agent's or judge's prompt to get
/// the earlier passes that did not pass.
pub(crate) const ATTEMPTS_PLACEHOLDER: &str = "{{ATTEMPTS}}";

/// What the placeholder becomes when no earlier pass failed.
pub(crate) const NO_ATTEMPTS: &str = "(none)";

/// Newest entries kept in the rendered list.
const MAX_LISTED: usize = 10;

/// Characters of an older entry's reason.
const LINE_CAP: usize = 240;

/// Characters of the newest entry's reason.
const LATEST_CAP: usize = 2000;

/// What marks the line of a gate's output that names the problem.
const TELLING: [&str; 6] = ["FAILED", "FAIL", "panicked", "error:", "error[", "Error:"];

/// One loop pass that did not pass, and what stopped it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LoopAttempt {
    iteration: u32,
    /// ``gate `cargo test` (exit status: 101)`` or `the judge`.
    stopped_by: String,
    reason: String,
    /// Judge blockers, one line each; empty for a gate.
    details: Vec<String>,
}

impl LoopAttempt {
    /// A pass stopped by a command or a verification check.
    ///
    /// Keeps one line of the gate's output: `{{GATE_FEEDBACK}}` already
    /// carries the rest to the next pass.
    pub(crate) fn from_gate(iteration: u32, failure: &GateFailure) -> Self {
        let stopped_by = format!("gate `{}` ({})", failure.probe, failure.status);
        Self {
            iteration,
            stopped_by: cut(&one_line(&stopped_by), LINE_CAP),
            reason: telling_line(&failure.output),
            details: Vec::new(),
        }
    }

    /// A pass the judge refused.
    pub(crate) fn from_judge(iteration: u32, reason: &str, blockers: Vec<String>) -> Self {
        let details: Vec<String> = blockers
            .iter()
            .map(|b| one_line(b))
            .filter(|b| !b.is_empty())
            .collect();
        let reason = match reason.trim() {
            "" if details.is_empty() => "no reason given",
            reason => reason,
        };
        Self {
            iteration,
            stopped_by: "the judge".to_string(),
            reason: reason.to_string(),
            details,
        }
    }

    /// One line, for every entry but the newest.
    fn render_short(&self) -> String {
        let reason = if self.reason.is_empty() {
            self.details.first().map(String::as_str).unwrap_or_default()
        } else {
            &self.reason
        };
        self.headline(&cut(&one_line(reason), LINE_CAP))
    }

    /// The newest entry: its reason as written, then every detail.
    fn render_full(&self) -> String {
        let mut out = self.headline(&cut(&self.reason, LATEST_CAP));
        for detail in &self.details {
            out.push_str("\n  - ");
            out.push_str(detail);
        }
        out
    }

    fn headline(&self, reason: &str) -> String {
        let mut out = format!(
            "- Iteration {} did not pass: {}",
            self.iteration, self.stopped_by
        );
        if !reason.is_empty() {
            out.push_str(": ");
            out.push_str(reason);
        }
        out
    }
}

/// The attempts as a Markdown list, oldest first. Empty string for an
/// empty slice.
pub(crate) fn render_attempts(attempts: &[LoopAttempt]) -> String {
    let Some((newest, older)) = attempts.split_last() else {
        return String::new();
    };
    let left_out = attempts.len().saturating_sub(MAX_LISTED);
    let mut lines: Vec<String> = Vec::new();
    if left_out > 0 {
        lines.push(format!("- ({left_out} earlier attempts left out)"));
    }
    lines.extend(older[left_out..].iter().map(LoopAttempt::render_short));
    lines.push(newest.render_full());
    lines.join("\n")
}

/// The line of a gate's output that names the problem: the first that
/// looks like a failure, else the last one that is not empty.
fn telling_line(output: &str) -> String {
    let lines = || output.lines().map(str::trim).filter(|l| !l.is_empty());
    lines()
        .find(|line| TELLING.iter().any(|mark| line.contains(mark)))
        .or_else(|| lines().rfind(|line| !is_truncation_note(line)))
        .unwrap_or_default()
        .to_string()
}

/// The note `truncate_gate_output` puts after a cut output. It is not the
/// gate's own text and names no problem.
fn is_truncation_note(line: &str) -> bool {
    line.starts_with("[… ") && line.ends_with(" chars truncated]")
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Keep the first `cap` characters and mark the cut.
fn cut(text: &str, cap: usize) -> String {
    match text.char_indices().nth(cap) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(output: &str) -> GateFailure {
        GateFailure {
            probe: "cargo test".to_string(),
            status: "exit status: 101".to_string(),
            output: output.to_string(),
        }
    }

    fn judged(iteration: u32, reason: &str) -> LoopAttempt {
        LoopAttempt::from_judge(iteration, reason, Vec::new())
    }

    #[test]
    fn an_empty_list_renders_nothing() {
        assert_eq!(render_attempts(&[]), "");
    }

    #[test]
    fn a_gate_entry_names_the_failing_line() {
        let output = "running 2 tests\ntest a ... ok\n  test b ... FAILED\n\nfailures: b\n";
        let attempt = LoopAttempt::from_gate(1, &failure(output));

        assert_eq!(
            render_attempts(&[attempt]),
            "- Iteration 1 did not pass: gate `cargo test` (exit status: 101): test b ... FAILED"
        );
    }

    #[test]
    fn a_gate_without_a_telling_line_uses_the_last_one() {
        let attempt = LoopAttempt::from_gate(1, &failure("first\nnot there yet\n\n"));
        assert_eq!(attempt.reason, "not there yet");

        // The note about a cut output is gaviero's, not the gate's.
        let cut_output = super::super::loop_gate::truncate_gate_output("plain\nmore text", 7);
        assert!(cut_output.ends_with("truncated]"), "{cut_output:?}");
        let attempt = LoopAttempt::from_gate(1, &failure(&cut_output));
        assert_eq!(attempt.reason, "m");

        // No output at all: the line ends after what stopped the pass.
        let attempt = LoopAttempt::from_gate(1, &failure("\n"));
        assert_eq!(
            render_attempts(&[attempt]),
            "- Iteration 1 did not pass: gate `cargo test` (exit status: 101)"
        );
    }

    #[test]
    fn older_judge_entries_are_one_line_and_the_newest_is_whole() {
        let long = format!("first line\nsecond   line {}", "x".repeat(400));
        let rendered = render_attempts(&[judged(1, &long), judged(2, &long)]);

        let (older, newest) = rendered
            .split_once("\n- Iteration 2 ")
            .expect("both entries are listed");
        assert!(!older.contains('\n'), "an older entry is one line: {older}");
        let reason = older
            .strip_prefix("- Iteration 1 did not pass: the judge: ")
            .expect("the older entry's headline");
        assert!(reason.starts_with("first line second line xxx"));
        assert_eq!(reason.chars().count(), LINE_CAP + 1);
        assert!(reason.ends_with('…'));
        assert_eq!(newest, format!("did not pass: the judge: {long}"));

        // The newest one has a limit too.
        let rendered = render_attempts(&[judged(1, &"y".repeat(LATEST_CAP + 50))]);
        assert_eq!(rendered.matches('y').count(), LATEST_CAP);
        assert!(rendered.ends_with('…'));
    }

    #[test]
    fn blockers_follow_the_newest_entry() {
        let blockers = vec!["alpha / risks: too\nhigh".to_string(), "beta: fine".into()];
        let attempts = [
            LoopAttempt::from_judge(1, "", blockers.clone()),
            LoopAttempt::from_judge(2, "still split", blockers.clone()),
        ];
        assert_eq!(
            render_attempts(&attempts),
            "- Iteration 1 did not pass: the judge: alpha / risks: too high\n\
             - Iteration 2 did not pass: the judge: still split\n  \
             - alpha / risks: too high\n  \
             - beta: fine"
        );

        // Blockers without a reason: the headline ends after the judge.
        assert_eq!(
            render_attempts(&[LoopAttempt::from_judge(3, "  ", blockers[1..].to_vec())]),
            "- Iteration 3 did not pass: the judge\n  - beta: fine"
        );
    }

    #[test]
    fn an_empty_judge_reason_is_said() {
        assert_eq!(
            render_attempts(&[judged(4, " \n")]),
            "- Iteration 4 did not pass: the judge: no reason given"
        );
    }

    #[test]
    fn only_the_newest_ten_are_listed() {
        let attempts: Vec<LoopAttempt> = (1..=13).map(|n| judged(n, "no")).collect();

        let ten = render_attempts(&attempts[..10]);
        assert_eq!(ten.lines().count(), 10);
        assert!(ten.starts_with("- Iteration 1 did not pass"));

        let all = render_attempts(&attempts);
        let lines: Vec<&str> = all.lines().collect();
        assert_eq!(lines.len(), 11);
        assert_eq!(lines[0], "- (3 earlier attempts left out)");
        assert!(lines[1].starts_with("- Iteration 4 "));
        assert!(lines[10].starts_with("- Iteration 13 "));
    }

    #[test]
    fn cuts_respect_multibyte_text() {
        let reason = "€".repeat(LATEST_CAP + 1);
        let rendered = render_attempts(&[judged(1, &reason), judged(2, &reason)]);

        let (older, newest) = rendered.split_once('\n').expect("two entries");
        assert_eq!(older.matches('€').count(), LINE_CAP);
        assert_eq!(newest.matches('€').count(), LATEST_CAP);
    }
}
