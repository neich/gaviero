//! Which gaviero produced a turn or a run.
//!
//! A log line that says `claude:opus` does not say which model that was, nor
//! which gaviero build and prompts steered it. The [`HarnessStamp`] stored
//! with every chat turn (HISTORY) and swarm run record answers the second
//! question, [`resolve_model_spec`] the first.
//!
//! The stamp is for logs only. It must never feed
//! `context_planner::PlannerFingerprint`: a changed value there drops the
//! provider session.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::swarm::backend::shared::{default_editor_system_prompt, resolve_claude_cli_model};
use crate::swarm::backend::{Capabilities, RetrievalToolset};

/// What a build without a commit calls itself.
const UNKNOWN_BUILD: &str = "dev";

/// Hex digits kept of a digest. Enough to tell versions apart by eye.
const DIGEST_LEN: usize = 12;

/// Which gaviero produced a turn or a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessStamp {
    /// Commit of the installed build, `-dirty` with uncommitted changes, or `dev`.
    pub build: String,
    /// Digest of gaviero's editor prompt ([`editor_prompt_digest`]).
    pub editor_prompt: String,
    /// Digest of the injected GAVIERO.md files, when any is in scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

impl HarnessStamp {
    /// The stamp for a turn or run on these workspace roots. `build` is the
    /// binary's own `option_env!("GAVIERO_BUILD")`. Reads the GAVIERO.md
    /// files of the roots, but walks no tree.
    pub fn collect(build: Option<&str>, primary: &Path, additional: &[PathBuf]) -> Self {
        Self {
            build: build_label(build),
            editor_prompt: editor_prompt_digest().to_string(),
            instructions: crate::instructions::injected_digest(primary, additional),
        }
    }

    /// `build f7ae50a2 · editor prompt 0123456789ab · GAVIERO.md 0123456789ab`,
    /// ending in `no GAVIERO.md` when there is none.
    pub fn describe(&self) -> String {
        let instructions = match &self.instructions {
            Some(digest) => format!("GAVIERO.md {digest}"),
            None => "no GAVIERO.md".to_string(),
        };
        format!(
            "build {} · editor prompt {} · {instructions}",
            self.build, self.editor_prompt
        )
    }
}

/// How a build names itself: the id the build scripts set, a full commit id
/// (CI sets one) cut to 8 digits, or `dev` when there is none.
pub fn build_label(raw: Option<&str>) -> String {
    let raw = raw.unwrap_or_default().trim();
    if raw.is_empty() {
        UNKNOWN_BUILD.to_string()
    } else if raw.len() == 40 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        raw[..8].to_string()
    } else {
        raw.to_string()
    }
}

/// Digest of gaviero's own editor prompt. The same for every provider,
/// workspace and setting, so it changes only when the prompt's text does.
pub fn editor_prompt_digest() -> &'static str {
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST.get_or_init(|| short_digest(editor_prompt_variants().iter().map(String::as_str)))
}

/// The editor prompt for four fixed capability sets. Between them they
/// contain every literal of `default_editor_system_prompt`; a new branch
/// there needs a variant here.
fn editor_prompt_variants() -> [String; 4] {
    [
        Capabilities {
            tool_use: true,
            retrieval: RetrievalToolset {
                graph_and_memory: true,
                symbols: true,
                exposed: vec![],
            },
            ..Default::default()
        },
        Capabilities {
            tool_use: true,
            supports_file_blocks: true,
            ..Default::default()
        },
        Capabilities::default(),
        Capabilities {
            tool_use: true,
            retrieval: RetrievalToolset {
                exposed: vec!["symbol_search".into()],
                ..Default::default()
            },
            ..Default::default()
        },
    ]
    .map(|capabilities| default_editor_system_prompt(&capabilities))
}

/// The concrete `provider:model` sent for a requested spec. Only Claude has
/// aliases that gaviero pins itself; every other spec is returned as it is.
pub fn resolve_model_spec(spec: &str) -> String {
    match spec.strip_prefix("claude:") {
        Some(model) => format!("claude:{}", resolve_claude_cli_model(model)),
        None => spec.to_string(),
    }
}

/// First 12 hex digits of the SHA-256 over the parts, each ended by a zero
/// byte so that moving text between parts changes the digest.
pub fn short_digest<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    let mut hex = format!("{:x}", hasher.finalize());
    hex.truncate(DIGEST_LEN);
    hex
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::backend::shared::{
        FILE_NAMES_CONVENTION, OPUS_ALIAS_CLI_MODEL, SHELL_COMMANDS_CONVENTION,
        TURN_ANNOTATIONS_CONVENTION,
    };

    #[test]
    fn a_full_commit_id_is_shortened() {
        let full = "f7ae50a238d65276ff4e219581261ab56c1ff7b8";
        assert_eq!(build_label(Some(full)), "f7ae50a2");
        // What deploy.sh sets is kept, and so is anything that only looks alike.
        assert_eq!(build_label(Some("f7ae50a2-dirty\n")), "f7ae50a2-dirty");
        let not_hex = "g".repeat(40);
        assert_eq!(build_label(Some(&not_hex)), not_hex);
    }

    #[test]
    fn no_build_id_reads_dev() {
        assert_eq!(build_label(None), "dev");
        assert_eq!(build_label(Some("  ")), "dev");
    }

    #[test]
    fn claude_aliases_resolve_to_the_id_sent() {
        assert_eq!(
            resolve_model_spec("claude:opus"),
            format!("claude:{OPUS_ALIAS_CLI_MODEL}")
        );
        assert_eq!(
            resolve_model_spec("claude:opus[1m]"),
            format!("claude:{OPUS_ALIAS_CLI_MODEL}[1m]")
        );
        for unchanged in ["codex:gpt-6.1-sol", "claude:claude-sonnet-4-6"] {
            assert_eq!(resolve_model_spec(unchanged), unchanged);
        }
    }

    #[test]
    fn the_prompt_digest_covers_every_convention() {
        let digested = editor_prompt_variants().concat();
        for text in [
            SHELL_COMMANDS_CONVENTION,
            FILE_NAMES_CONVENTION,
            TURN_ANNOTATIONS_CONVENTION,
            "use the symbol tools below",
        ] {
            assert!(digested.contains(text), "not digested: {text}");
        }
        assert_eq!(editor_prompt_digest().len(), DIGEST_LEN);
        // Where a text ends is part of the digest.
        assert_ne!(short_digest(["ab", "c"]), short_digest(["a", "bc"]));
    }

    #[test]
    fn a_stamp_without_instructions_omits_the_field() {
        let mut stamp = HarnessStamp {
            build: "f7ae50a2".into(),
            editor_prompt: "0123456789ab".into(),
            instructions: None,
        };
        let json = serde_json::to_string(&stamp).unwrap();
        assert!(!json.contains("instructions"), "{json}");
        assert_eq!(serde_json::from_str::<HarnessStamp>(&json).unwrap(), stamp);
        assert_eq!(
            stamp.describe(),
            "build f7ae50a2 · editor prompt 0123456789ab · no GAVIERO.md"
        );

        stamp.instructions = Some("ba9876543210".into());
        assert_eq!(
            stamp.describe(),
            "build f7ae50a2 · editor prompt 0123456789ab · GAVIERO.md ba9876543210"
        );
    }

    /// The digest in the first `- Editor prompt:` line below `## Entries`:
    /// the newest one, since entries are added at the top.
    fn newest_recorded_prompt(record: &str) -> Option<&str> {
        record
            .lines()
            .skip_while(|line| line.trim() != "## Entries")
            .find_map(|line| line.trim().strip_prefix("- Editor prompt: `"))?
            .split('`')
            .next()
    }

    #[test]
    fn the_first_editor_prompt_line_after_entries_counts() {
        let record = "# Harness changes\n\n\
                      - Editor prompt: `intro0000000`\n\n\
                      ## Entries\n\n\
                      ### 2026-12-20 — Newer\n\n\
                      - Area: prompt\n\
                      - Editor prompt: `newer0000000`\n\
                      - Status: open\n\n\
                      ### 2026-12-16 — Older\n\n\
                      - Editor prompt: `older0000000`\n";
        assert_eq!(newest_recorded_prompt(record), Some("newer0000000"));
        assert_eq!(newest_recorded_prompt("- Editor prompt: `intro0000000`\n"), None);
    }

    /// Nobody changes the editor prompt without writing down why. Going back
    /// to an older prompt needs an entry too, so only the newest one counts.
    #[test]
    fn the_newest_recorded_editor_prompt_is_the_current_one() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/harness-changes.md");
        let record = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let found = newest_recorded_prompt(&record).unwrap_or("none");
        let current = editor_prompt_digest();
        assert!(
            found == current,
            "the editor prompt changed (digest {current}, newest entry has {found}). Add an entry \
             at the top of docs/harness-changes.md that says what changed and what you expect, \
             with the line: - Editor prompt: `{current}`"
        );
    }
}
