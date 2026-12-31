use crate::types::{DiffHunk, HunkType};
use similar::{ChangeTag, DiffableStr, TextDiff};

/// The lines that the ranges of a [`DiffHunk`] count, each with its end: `\n`,
/// `\r\n` or a `\r` alone.
pub fn split_lines(text: &str) -> Vec<&str> {
    text.tokenize_lines()
}

/// Add whole lines to `text`. Its last line, when that has no end, came last in
/// one of two versions and gets one here.
pub(crate) fn push_lines(text: &mut String, lines: &str) {
    if !lines.is_empty() && !text.is_empty() && !text.ends_with(['\n', '\r']) {
        text.push('\n');
    }
    text.push_str(lines);
}

/// Compute diff hunks between original and proposed file content.
/// Returns a list of DiffHunks with 0-indexed line ranges.
pub fn compute_hunks(original: &str, proposed: &str) -> Vec<DiffHunk> {
    let diff = TextDiff::from_lines(original, proposed);
    let mut hunks = Vec::new();

    // Counted here: the place `similar` gives for the empty side of an insert
    // or a delete is not the right one after it has slid the operation past
    // equal lines.
    let (mut old_at, mut new_at) = (0, 0);
    for op in diff.ops() {
        let original_range = (old_at, old_at + op.old_range().len());
        let proposed_range = (new_at, new_at + op.new_range().len());
        (old_at, new_at) = (original_range.1, proposed_range.1);

        let hunk_type = match op.tag() {
            similar::DiffTag::Insert => HunkType::Added,
            similar::DiffTag::Delete => HunkType::Removed,
            similar::DiffTag::Replace => HunkType::Modified,
            similar::DiffTag::Equal => continue,
        };

        let original_text: String = diff
            .iter_changes(op)
            .filter(|c| c.tag() != ChangeTag::Insert)
            .map(|c| c.to_string_lossy().into_owned())
            .collect();

        let proposed_text: String = diff
            .iter_changes(op)
            .filter(|c| c.tag() != ChangeTag::Delete)
            .map(|c| c.to_string_lossy().into_owned())
            .collect();

        hunks.push(DiffHunk {
            original_range,
            proposed_range,
            original_text,
            proposed_text,
            hunk_type,
        });
    }

    hunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_no_changes() {
        let hunks = compute_hunks("hello\n", "hello\n");
        assert!(hunks.is_empty());
    }

    #[test]
    fn test_added_lines() {
        let original = "line1\nline3\n";
        let proposed = "line1\nline2\nline3\n";
        let hunks = compute_hunks(original, proposed);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].hunk_type, HunkType::Added);
        assert!(hunks[0].proposed_text.contains("line2"));
    }

    #[test]
    fn test_removed_lines() {
        let original = "line1\nline2\nline3\n";
        let proposed = "line1\nline3\n";
        let hunks = compute_hunks(original, proposed);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].hunk_type, HunkType::Removed);
        assert!(hunks[0].original_text.contains("line2"));
    }

    #[test]
    fn test_modified_lines() {
        let original = "fn old() {}\n";
        let proposed = "fn new() {}\n";
        let hunks = compute_hunks(original, proposed);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].hunk_type, HunkType::Modified);
        assert!(hunks[0].original_text.contains("old"));
        assert!(hunks[0].proposed_text.contains("new"));
    }

    #[test]
    fn test_multiple_hunks() {
        let original = "aaa\nbbb\nccc\nddd\neee\nfff\n";
        let proposed = "aaa\nBBB\nccc\nddd\nEEE\nfff\n";
        let hunks = compute_hunks(original, proposed);
        assert_eq!(hunks.len(), 2);
    }

    #[test]
    fn test_ranges_are_correct() {
        let original = "a\nb\nc\n";
        let proposed = "a\nB\nc\n";
        let hunks = compute_hunks(original, proposed);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].original_range, (1, 2)); // line "b" is index 1
        assert_eq!(hunks[0].proposed_range, (1, 2));
    }

    /// An empty side says where its lines are missing, also when several
    /// equal lines make more than one place possible.
    #[test]
    fn ranges_lead_from_one_text_to_the_other() {
        for (original, proposed) in random_pairs() {
            let (old, new) = (split_lines(&original), split_lines(&proposed));
            let told = || format!("{original:?} to {proposed:?}");
            let (mut old_at, mut new_at) = (0, 0);
            for h in compute_hunks(&original, &proposed) {
                let ((o, o_end), (n, n_end)) = (h.original_range, h.proposed_range);
                assert_eq!(old[old_at..o], new[new_at..n], "{}", told());
                assert_eq!(old[o..o_end].concat(), h.original_text, "{}", told());
                assert_eq!(new[n..n_end].concat(), h.proposed_text, "{}", told());
                (old_at, new_at) = (o_end, n_end);
            }
            assert_eq!(old[old_at..], new[new_at..], "{}", told());
        }
    }
}

/// Pairs of small texts of a few lines that come again and again, with all
/// line ends, and with and without one at the end. `SEED` = first seed,
/// `TEXTS` = how many.
#[cfg(test)]
pub(crate) fn random_pairs() -> impl Iterator<Item = (String, String)> {
    let number = |name, default| std::env::var(name).map_or(default, |n| n.parse().unwrap());
    let (mut state, texts): (u64, u64) = (number("SEED", 1), number("TEXTS", 20_000));
    let mut pick = move |n: usize| {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (state >> 33) as usize % n
    };
    let mut text = move |end: &str| {
        let mut text = String::new();
        for _ in 0..pick(12) {
            text += ["", "a", "b", "}"][pick(4)];
            text += if end.is_empty() { ["\n", "\r\n", "\r"][pick(3)] } else { end };
        }
        if pick(3) == 0 {
            text += "end";
        }
        text
    };
    (0..texts).map(move |n| {
        let end = ["\n", "\r\n", ""][n as usize % 3];
        (text(end), text(end))
    })
}
