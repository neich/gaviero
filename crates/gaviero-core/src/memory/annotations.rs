//! `<turn_annotations>` sidecar parsing and stripping (Tier A / A1).
//!
//! The LLM is taught (via a system-prompt convention) to end every chat
//! response with a JSON block of the shape:
//!
//! ```text
//! <turn_annotations>
//! {
//!   "v": 1,
//!   "flags": [
//!     { "type": "decision", "importance": 0.8, "scope": "repo",
//!       "text": "...", "refs": ["src/foo.rs:L42"] }
//!   ],
//!   "session_thread": "investigating worktree cleanup races",
//!   "open_questions": ["what if a swarm agent panics mid-worktree?"]
//! }
//! </turn_annotations>
//! ```
//!
//! This module's job is to:
//! * **Find** the block by its delimiter pair — tolerating prose before it.
//! * **Parse** the JSON envelope into a typed `TurnAnnotations`, dropping
//!   gracefully to `None` on malformed payloads (never error the turn).
//! * **Strip** the block from the response text so it's never shown to
//!   the user.
//!
//! The writer task (S2) consumes the parsed annotations when handling
//! `WriterMessage::TurnComplete` and produces `LlmAnnotated` memories.

use serde::{Deserialize, Serialize};

const OPEN_TAG: &str = "<turn_annotations>";
const CLOSE_TAG: &str = "</turn_annotations>";

/// Current schema version. Bump when the JSON shape changes.
pub const CURRENT_VERSION: u32 = 1;

/// Hard cap on `flags` per turn — matches extractor's own cap so the
/// combined signal channel can't flood the store. Excess are dropped
/// with a warning log upstream.
pub const MAX_FLAGS_PER_TURN: usize = 5;

/// Minimum importance for a flag to survive parse. Matches
/// `extractor::MIN_IMPORTANCE` — the rubric is shared.
pub const MIN_IMPORTANCE: f32 = 0.3;

/// Importance cap applied to flags from very short turns (<30s elapsed
/// from user send to LLM reply). Risk-mitigation against importance
/// inflation — a 10-second Q&A can't claim architectural-level 0.95.
pub const SHORT_TURN_IMPORTANCE_CAP: f32 = 0.7;
pub const SHORT_TURN_THRESHOLD_MS: u64 = 30_000;

/// One LLM-self-flagged memory candidate. Same shape family as
/// [`crate::memory::extractor::ExtractedMemory`] so the writer task can
/// treat them symmetrically modulo `source_kind`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnnotationFlag {
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
    pub importance: f32,
    #[serde(default = "default_scope")]
    pub scope: String,
    #[serde(default)]
    pub refs: Vec<String>,
    /// Short refs (8 hex characters, see `retrieval::memory_ref`) of stored
    /// memories this flag shows to be wrong or out of date; the writer
    /// retires them in favour of this one. A malformed value is read as
    /// empty, never as a parse error.
    #[serde(default, deserialize_with = "string_or_list")]
    pub supersedes: Vec<String>,
}

fn default_scope() -> String {
    "repo".to_string()
}

/// A string → one item; an array → its string items; anything else →
/// empty. Never fails, so one odd field cannot cost the whole block.
pub(crate) fn string_or_list<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::String(s) => vec![s],
        serde_json::Value::Array(items) => items
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    })
}

/// Parsed `<turn_annotations>` envelope. `v` is the schema version —
/// parsers ignore blocks whose version is newer than they understand.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnAnnotations {
    #[serde(default = "default_version")]
    pub v: u32,
    #[serde(default)]
    pub flags: Vec<AnnotationFlag>,
    #[serde(default)]
    pub session_thread: Option<String>,
    #[serde(default)]
    pub open_questions: Vec<String>,
    /// Ids of pinned follow-ups (`f3`) the agent says it finished. Only
    /// marks them "done?" on the Overview; the user confirms.
    #[serde(
        default,
        deserialize_with = "string_or_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub follow_ups_done: Vec<String>,
}

fn default_version() -> u32 {
    CURRENT_VERSION
}

/// Outcome of scanning an assistant response. `stripped` is the text
/// that should flow to the user (with the annotations block removed).
/// `annotations` is `Some` when a block was successfully parsed.
#[derive(Debug, Clone)]
pub struct ParsedResponse {
    pub stripped: String,
    pub annotations: Option<TurnAnnotations>,
    /// Present-but-malformed: the block delimiters were found or a
    /// trailing opener was emitted without its closing delimiter.
    /// Callers should log a warning and emit a metric — prompt may need
    /// iteration.
    pub parse_error: Option<String>,
}

/// Scan `response` for a `<turn_annotations>...</turn_annotations>`
/// block, parse it, and return a `ParsedResponse` with the block
/// stripped from the text.
///
/// Robustness: scans for the **last** occurrence of the delimiter pair
/// so the convention's place-at-end nature survives mid-response
/// explanations of the tag. Lines starting with ``` are skipped on the
/// outer pass so fenced-code examples don't match.
///
/// A trailing, unfenced, standalone opener without a matching close is
/// also stripped. This quarantines truncated sidecars and leaked
/// provider/tool markup so neither reaches the user nor flows into the
/// memory extractor, which runs only for turns without a parseable block.
pub fn parse_and_strip(response: &str) -> ParsedResponse {
    let (start, end) = match find_annotation_span(response) {
        Some(span) => span,
        None => {
            if let Some(start) = find_unclosed_annotation_start(response) {
                let body_end = body_end_before_annotation(response, start);
                return ParsedResponse {
                    stripped: response[..body_end].to_string(),
                    annotations: None,
                    parse_error: Some(format!("missing closing {CLOSE_TAG} delimiter")),
                };
            }

            return ParsedResponse {
                stripped: response.to_string(),
                annotations: None,
                parse_error: None,
            };
        }
    };

    let inner_start = start + OPEN_TAG.len();
    let inner_end = end;
    let inner = response[inner_start..inner_end].trim();

    // Strip the block (and the whitespace separating it from the body)
    // from the response text so it never surfaces to the user.
    let body_end = body_end_before_annotation(response, start);
    let after = end + CLOSE_TAG.len();
    let mut stripped = String::with_capacity(response.len() - (after - start));
    stripped.push_str(&response[..body_end]);
    if after < response.len() {
        // Preserve any trailing content after the block (rare, but the
        // LLM might emit one final period).
        stripped.push_str(response[after..].trim_end());
    }

    // Parse the inner JSON. Malformed → annotations=None with a
    // parse_error so the caller can record a metric.
    match serde_json::from_str::<TurnAnnotations>(inner) {
        Ok(mut parsed) => {
            // Version gate: ignore future-version blocks until we
            // update the parser.
            if parsed.v > CURRENT_VERSION {
                return ParsedResponse {
                    stripped,
                    annotations: None,
                    parse_error: Some(format!(
                        "unknown annotations version {}, expected <= {}",
                        parsed.v, CURRENT_VERSION
                    )),
                };
            }
            // Filter + cap flags; also drop any without non-empty text.
            parsed
                .flags
                .retain(|f| f.importance >= MIN_IMPORTANCE && !f.text.trim().is_empty());
            parsed.flags.truncate(MAX_FLAGS_PER_TURN);
            ParsedResponse {
                stripped,
                annotations: Some(parsed),
                parse_error: None,
            }
        }
        Err(e) => ParsedResponse {
            stripped,
            annotations: None,
            parse_error: Some(e.to_string()),
        },
    }
}

/// Apply the short-turn importance cap in place. Writer task calls this
/// with the elapsed turn duration; unit-tested here.
pub fn apply_short_turn_cap(flags: &mut [AnnotationFlag], elapsed_ms: u64) {
    if elapsed_ms >= SHORT_TURN_THRESHOLD_MS {
        return;
    }
    for f in flags {
        if f.importance > SHORT_TURN_IMPORTANCE_CAP {
            f.importance = SHORT_TURN_IMPORTANCE_CAP;
        }
    }
}

/// Find the outermost `<turn_annotations>...</turn_annotations>` span
/// that is **not** inside a fenced-code block. Returns
/// `(offset_of_open_tag, offset_of_close_tag)` — the close tag offset
/// points at the `<` of `</turn_annotations>`.
///
/// Strategy:
/// 1. Pick the LAST close tag (sidecar convention places it trailing).
/// 2. Collect every non-fenced open-tag offset before that close.
/// 3. Walk those candidates EARLIEST → LATEST and accept the first one
///    whose enclosed body parses as JSON.
///
/// The earliest-first walk is important: when a flag's `text` field
/// literally contains the substring `<turn_annotations>` (e.g. a memory
/// note documenting the sidecar convention), the latest open before
/// the real close is the in-body literal — not the wrapper open. Walking
/// earliest first finds the real wrapper, whose body parses as JSON
/// despite the literal substring being just a string value inside.
///
/// If no candidate yields a JSON-valid body we fall back to the LATEST
/// non-fenced open paired with the close — preserves prior behaviour
/// for malformed-JSON sidecars (`parse_and_strip` still surfaces a
/// `parse_error` and strips the block so it never reaches the user).
/// If no non-fenced open exists for a given close, retry with the next
/// earlier close.
fn find_annotation_span(response: &str) -> Option<(usize, usize)> {
    let mut search_end = response.len();
    loop {
        let close_off = response[..search_end].rfind(CLOSE_TAG)?;
        let candidates: Vec<usize> = response[..close_off]
            .match_indices(OPEN_TAG)
            .filter(|(off, _)| !is_inside_fence(response, *off))
            .map(|(off, _)| off)
            .collect();
        if candidates.is_empty() {
            // Every open tag before this close is fenced. Retry from
            // before this close.
            search_end = close_off;
            continue;
        }
        for &open_off in &candidates {
            let body = &response[open_off + OPEN_TAG.len()..close_off];
            if serde_json::from_str::<serde_json::Value>(body.trim()).is_ok() {
                return Some((open_off, close_off));
            }
        }
        // No candidate produced JSON-valid output. Use the latest
        // candidate so a malformed-JSON sidecar still gets stripped
        // from the visible text (parse_and_strip records a parse_error).
        let latest = *candidates.last().unwrap();
        return Some((latest, close_off));
    }
}

/// Find the last unfenced opener occupying its own line.
///
/// This is only called after `find_annotation_span` has established that
/// no delimiter pair exists. Requiring a standalone tag prevents an
/// ordinary inline mention such as "the `<turn_annotations>` tag" from
/// truncating visible prose.
fn find_unclosed_annotation_start(response: &str) -> Option<usize> {
    response
        .match_indices(OPEN_TAG)
        .filter(|(off, _)| !is_inside_fence(response, *off))
        .map(|(off, _)| off)
        .filter(|off| is_standalone_tag(response, *off, OPEN_TAG))
        .last()
}

/// Return the end of the visible body immediately before an annotation
/// opener, dropping the whitespace that separated the two.
///
/// All trailing whitespace goes, not just one newline: the block is
/// conventionally emitted after a blank line, so `body\n\n<tag>` is the
/// ordinary shape and removing a single LF would leave a stray trailing
/// newline on every reply. Whitespace here is pure separator — the
/// sidecar is always last — so there is nothing meaningful to preserve.
fn body_end_before_annotation(response: &str, start: usize) -> usize {
    response[..start].trim_end().len()
}

/// True when `tag` is the only non-whitespace content on its line.
fn is_standalone_tag(response: &str, position: usize, tag: &str) -> bool {
    let line_start = response[..position]
        .rfind('\n')
        .map_or(0, |offset| offset + 1);
    let line_end = response[position..]
        .find('\n')
        .map_or(response.len(), |offset| position + offset);

    response[line_start..line_end].trim() == tag
}

/// True iff `position` falls inside a triple-backtick fenced code block,
/// detected by counting line-leading ``` openers before `position`.
fn is_inside_fence(response: &str, position: usize) -> bool {
    let mut fences = 0usize;
    let mut i = 0usize;
    while i < position {
        let line_start = i;
        let nl = response[i..position].find('\n').map(|n| i + n);
        let line_end = nl.unwrap_or(position);
        let line = &response[line_start..line_end];
        if line.trim_start().starts_with("```") {
            fences += 1;
        }
        match nl {
            Some(pos) => i = pos + 1,
            None => break,
        }
    }
    !fences.is_multiple_of(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(flag_extra: &str) -> String {
        format!(
            "Done.\n<turn_annotations>\n{{\"v\": 1, \"flags\": [{{\"type\": \"decision\", \
             \"importance\": 0.8, \"scope\": \"repo\", \"text\": \"use the gate\"{flag_extra}}}]}}\n\
             </turn_annotations>"
        )
    }

    #[test]
    fn supersedes_accepts_string_or_list() {
        let one = parse_and_strip(&block(r#", "supersedes": "a1b2c3d4""#));
        assert_eq!(one.annotations.unwrap().flags[0].supersedes, ["a1b2c3d4"]);
        let list = parse_and_strip(&block(r#", "supersedes": ["a1b2c3d4", 7, "0f0f0f0f"]"#));
        assert_eq!(
            list.annotations.unwrap().flags[0].supersedes,
            ["a1b2c3d4", "0f0f0f0f"]
        );
        let none = parse_and_strip(&block(""));
        assert!(none.annotations.unwrap().flags[0].supersedes.is_empty());
    }

    #[test]
    fn malformed_supersedes_keeps_the_block() {
        for odd in [r#", "supersedes": 42"#, r#", "supersedes": {"x": 1}"#, r#", "supersedes": null"#] {
            let parsed = parse_and_strip(&block(odd));
            assert!(parsed.parse_error.is_none(), "{odd}: {:?}", parsed.parse_error);
            let ann = parsed.annotations.expect("block still parsed");
            assert_eq!(ann.flags.len(), 1, "{odd}");
            assert!(ann.flags[0].supersedes.is_empty(), "{odd}");
            assert_eq!(parsed.stripped, "Done.");
        }
    }

    #[test]
    fn parse_and_strip_happy_path() {
        let resp = "Here's your answer.\n\n<turn_annotations>\n\
                    {\"v\":1,\"flags\":[{\"type\":\"decision\",\"text\":\"use git2\",\
                    \"importance\":0.9,\"scope\":\"repo\"}],\
                    \"session_thread\":\"git2 vs shell git\",\
                    \"open_questions\":[\"what about rebasing?\"]}\n\
                    </turn_annotations>";
        let p = parse_and_strip(resp);
        assert!(p.parse_error.is_none());
        let ann = p.annotations.expect("annotations parsed");
        assert_eq!(ann.flags.len(), 1);
        assert_eq!(ann.session_thread.as_deref(), Some("git2 vs shell git"));
        assert_eq!(ann.open_questions.len(), 1);
        assert!(!p.stripped.contains("<turn_annotations>"));
        // Exact, not `contains`: the separator whitespace before the
        // block must not survive into the user-visible reply.
        assert_eq!(p.stripped, "Here's your answer.");
    }

    #[test]
    fn parse_and_strip_drops_a_crlf_separator() {
        let resp = "Here's your answer.\r\n\r\n<turn_annotations>\r\n\
                    {\"v\":1,\"flags\":[]}\r\n\
                    </turn_annotations>";
        let p = parse_and_strip(resp);

        assert!(p.parse_error.is_none());
        assert_eq!(p.stripped, "Here's your answer.");
    }

    #[test]
    fn parse_and_strip_keeps_content_after_the_block_separated() {
        let resp = "Body text.\n\n<turn_annotations>\n\
                    {\"v\":1,\"flags\":[]}\n\
                    </turn_annotations>\nOne final period.";
        let p = parse_and_strip(resp);

        assert!(p.parse_error.is_none());
        assert_eq!(p.stripped, "Body text.\nOne final period.");
    }

    #[test]
    fn parse_and_strip_missing_block_returns_original() {
        let resp = "plain response, no annotations";
        let p = parse_and_strip(resp);
        assert_eq!(p.stripped, resp);
        assert!(p.annotations.is_none());
        assert!(p.parse_error.is_none());
    }

    #[test]
    fn parse_and_strip_malformed_json_is_reported_not_fatal() {
        let resp = "reply\n<turn_annotations>\nnot even json\n</turn_annotations>";
        let p = parse_and_strip(resp);
        assert!(p.annotations.is_none());
        assert!(p.parse_error.is_some(), "should record parse_error");
        assert!(!p.stripped.contains("<turn_annotations>"));
    }

    #[test]
    fn parse_and_strip_unclosed_sidecar_is_reported_and_quarantined() {
        let resp = r#"Visible reply.

<turn_annotations>
{"v":1,"flags":[{"type":"decision","importance":0.85,"scope":"repo","text":"wrong recommendation"}]}
</parameter></invoke>"#;
        let p = parse_and_strip(resp);

        assert!(p.annotations.is_none());
        assert_eq!(
            p.parse_error.as_deref(),
            Some("missing closing </turn_annotations> delimiter")
        );
        assert_eq!(p.stripped, "Visible reply.");
        assert!(!p.stripped.contains("wrong recommendation"));
        assert!(!p.stripped.contains("</parameter></invoke>"));
    }

    #[test]
    fn parse_and_strip_ignores_unclosed_example_inside_code_fence() {
        let resp = r#"Example:
```
<turn_annotations>
{"flags":[]}
```
Visible reply."#;
        let p = parse_and_strip(resp);

        assert_eq!(p.stripped, resp);
        assert!(p.annotations.is_none());
        assert!(p.parse_error.is_none());
    }

    #[test]
    fn parse_and_strip_ignores_inline_open_tag_mention() {
        let resp = "Document the <turn_annotations> tag in the parser guide.";
        let p = parse_and_strip(resp);

        assert_eq!(p.stripped, resp);
        assert!(p.annotations.is_none());
        assert!(p.parse_error.is_none());
    }

    #[test]
    fn parse_and_strip_drops_low_importance_flags() {
        let resp = "reply\n<turn_annotations>\n\
                    {\"flags\":[\
                    {\"type\":\"lesson\",\"text\":\"low\",\"importance\":0.1,\"scope\":\"run\"},\
                    {\"type\":\"decision\",\"text\":\"keep\",\"importance\":0.8,\"scope\":\"repo\"}\
                    ]}\n</turn_annotations>";
        let ann = parse_and_strip(resp).annotations.unwrap();
        assert_eq!(ann.flags.len(), 1);
        assert_eq!(ann.flags[0].text, "keep");
    }

    #[test]
    fn parse_and_strip_caps_at_max_flags() {
        let mut flags = String::new();
        for _ in 0..10 {
            flags.push_str(r#"{"type":"decision","text":"x","importance":0.9,"scope":"repo"},"#);
        }
        flags.pop();
        let resp =
            format!("reply\n<turn_annotations>\n{{\"flags\":[{flags}]}}\n</turn_annotations>");
        let ann = parse_and_strip(&resp).annotations.unwrap();
        assert_eq!(ann.flags.len(), MAX_FLAGS_PER_TURN);
    }

    #[test]
    fn parse_and_strip_ignores_example_inside_code_fence() {
        // The LLM sometimes explains the convention inside a fenced
        // code block. That occurrence must NOT be parsed as the real
        // annotations — only the trailing unfenced block counts.
        let resp = "Here's how the tag looks:\n\
                    ```\n\
                    <turn_annotations>\n\
                    {\"flags\":[]}\n\
                    </turn_annotations>\n\
                    ```\n\
                    Now my actual reply, followed by real flags:\n\
                    <turn_annotations>\n\
                    {\"flags\":[{\"type\":\"decision\",\"text\":\"real\",\
                    \"importance\":0.9,\"scope\":\"repo\"}]}\n\
                    </turn_annotations>";
        let p = parse_and_strip(resp);
        let ann = p.annotations.unwrap();
        assert_eq!(ann.flags.len(), 1);
        assert_eq!(ann.flags[0].text, "real");
        // The fenced example block survives (it's inside ``` so not the
        // parsed block). The real block below is stripped.
        assert!(p.stripped.contains("```"));
        assert!(
            !p.stripped.contains("\"real\""),
            "real block must be stripped"
        );
    }

    #[test]
    fn parse_and_strip_pairs_outer_wrapper_when_body_contains_literal_open_tag() {
        // Regression: a flag's `text` field contains the literal substring
        // `<turn_annotations>` (as in a memory note documenting the
        // sidecar convention). The previous rfind-anchored open detection
        // mis-paired the close with the in-body literal, truncating the
        // visible reply at the literal and over-keeping the prefix.
        let resp = "Here is my reply.\n\n<turn_annotations>\n\
            {\"v\":1,\"flags\":[{\"type\":\"gotcha\",\"importance\":0.8,\
            \"scope\":\"repo\",\"text\":\"agents append <turn_annotations> sidecars\"}]}\n\
            </turn_annotations>";
        let p = parse_and_strip(resp);
        let ann = p.annotations.expect("real wrapper must parse");
        assert_eq!(ann.flags.len(), 1);
        assert!(ann.flags[0].text.contains("sidecars"));
        // Visible reply must include all of the prose preceding the
        // wrapper and none of the sidecar body — including the literal
        // substring inside the flag's text field.
        assert!(p.stripped.contains("Here is my reply."));
        assert!(!p.stripped.contains("\"flags\""));
        assert!(!p.stripped.contains("sidecars"));
    }

    #[test]
    fn parse_and_strip_pairs_outer_wrapper_with_two_in_body_literals() {
        // Two literal `<turn_annotations>` substrings inside the wrapper
        // body must not shadow the real outer open.
        let resp = "Reply text.\n<turn_annotations>\n\
            {\"v\":1,\"flags\":[\
            {\"type\":\"convention\",\"importance\":0.5,\"scope\":\"repo\",\
            \"text\":\"first <turn_annotations> mention\"},\
            {\"type\":\"gotcha\",\"importance\":0.7,\"scope\":\"repo\",\
            \"text\":\"second <turn_annotations> mention\"}\
            ]}\n</turn_annotations>";
        let p = parse_and_strip(resp);
        let ann = p.annotations.expect("real wrapper must parse");
        assert_eq!(ann.flags.len(), 2);
        assert!(p.stripped.contains("Reply text."));
        assert!(!p.stripped.contains("\"flags\""));
    }

    #[test]
    fn parse_and_strip_rejects_future_version() {
        let resp = "<turn_annotations>\n{\"v\":999,\"flags\":[]}\n</turn_annotations>";
        let p = parse_and_strip(resp);
        assert!(p.annotations.is_none());
        assert!(p.parse_error.is_some());
    }

    #[test]
    fn short_turn_cap_is_applied() {
        let mut flags = vec![AnnotationFlag {
            kind: "decision".to_string(),
            text: "x".to_string(),
            importance: 0.95,
            scope: "repo".to_string(),
            refs: vec![],
            supersedes: vec![],
        }];
        apply_short_turn_cap(&mut flags, 10_000);
        assert!((flags[0].importance - SHORT_TURN_IMPORTANCE_CAP).abs() < 1e-6);

        // Long turns unaffected.
        let mut flags2 = vec![AnnotationFlag {
            kind: "decision".to_string(),
            text: "x".to_string(),
            importance: 0.95,
            scope: "repo".to_string(),
            refs: vec![],
            supersedes: vec![],
        }];
        apply_short_turn_cap(&mut flags2, 60_000);
        assert!((flags2[0].importance - 0.95).abs() < 1e-6);
    }
}
