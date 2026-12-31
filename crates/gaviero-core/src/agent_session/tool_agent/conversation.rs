//! The messages of one turn, and how they are kept inside the model's
//! context window.
//!
//! No tokenizer is at hand, so the size is estimated from the characters; the
//! ratio is corrected with every prompt size the server reports. When a
//! request would nearly fill the window, the loop shortens the conversation:
//! first the oldest tool results go ([`Conversation::clear_old_results`]),
//! then a summary by the model takes the place of everything but the current
//! request and the last few rounds ([`Conversation::replace_with_summary`]),
//! or, when there is none, the oldest parts are dropped
//! ([`Conversation::drop_oldest`]).
//!
//! Everything here works by position. Call ids are never compared: a server
//! may give every call the same one.

use std::ops::Range;

use serde_json::{Value, json};

use super::transcript::Transcript;

/// Part of the window that may be in use before the conversation is shortened.
const COMPACT_AT: f64 = 0.80;
/// What shortening aims at.
const COMPACT_TO: f64 = 0.60;
/// Above this part the summary request itself might not fit.
const SUMMARY_NEEDS_ROOM: f64 = 0.95;
/// Part of the window a summary may take.
const SUMMARY_MAX: f64 = 0.20;
/// Part of the window for the rounds that are kept beside a summary.
const KEPT_ROUNDS_MAX: f64 = 0.40;
/// Rounds at the end whose tool results are not cleared.
const KEEP_ROUNDS: usize = 3;
/// After shortening, the part of the window that must fill up again before the
/// next time, so that a conversation which stays large is not summarised
/// before every request.
const REFILL: f64 = 0.05;

/// Tokens per character before the server has reported a prompt size.
const TOKENS_PER_CHAR: f64 = 0.29;
/// What an image counts. Its base64 text says nothing about its tokens.
const IMAGE_TOKENS: f64 = 1_500.0;

/// Takes the place of a tool result that was dropped.
pub(crate) const CLEARED_RESULT: &str = "[This tool result was removed to free up context. \
Run the tool again if you need it.]";

/// The messages of the running turn: system, earlier turns, the current
/// request, and what the loop has added since.
pub(crate) struct Conversation {
    messages: Vec<Value>,
    /// The model's context window in tokens. `None`: never shortened.
    window: Option<usize>,
    tokens_per_char: f64,
    /// Characters of the tool schemas sent with every request.
    tool_chars: usize,
    /// Index of the current user message.
    turn_start: usize,
    /// Bytes at the start of the current request's text that hold the summary
    /// put in front of it.
    summary_len: usize,
    /// Set by a shortening: the estimate that has to be passed before the next.
    again_above: f64,
    /// Where a chat keeps these messages for its next turn. What is done to
    /// them here is done to the saved ones too.
    transcript: Option<Transcript>,
}

impl From<Vec<Value>> for Conversation {
    fn from(messages: Vec<Value>) -> Self {
        Self::new(messages, None)
    }
}

impl Conversation {
    /// `messages` ends with the current request.
    pub fn new(messages: Vec<Value>, window: Option<usize>) -> Self {
        let turn_start = messages
            .iter()
            .rposition(|m| role(m) == "user")
            .unwrap_or_default();
        Self {
            messages,
            window: window.filter(|w| *w > 0),
            tokens_per_char: TOKENS_PER_CHAR,
            tool_chars: 0,
            turn_start,
            summary_len: 0,
            again_above: 0.0,
            transcript: None,
        }
    }

    /// Save the messages of this turn. `transcript` has already given the
    /// earlier ones and knows the current request.
    pub fn saved_to(mut self, transcript: Option<Transcript>) -> Self {
        self.transcript = transcript;
        self
    }

    /// The schemas that go with every request count too.
    pub fn set_tools(&mut self, schemas: &[Value]) {
        self.tool_chars = schemas.iter().map(|s| s.to_string().chars().count()).sum();
    }

    pub fn push(&mut self, message: Value) {
        if let Some(transcript) = &mut self.transcript {
            transcript.push(&message);
        }
        self.messages.push(message);
    }

    /// A message of the loop itself, such as a nudge: the next turn does not
    /// get to see it.
    pub fn push_unsaved(&mut self, message: Value) {
        self.messages.push(message);
    }

    #[cfg(test)]
    pub fn messages(&self) -> &[Value] {
        &self.messages
    }

    /// The messages to send, with `instruction` as a last user message.
    pub fn request(&self, instruction: Option<&str>) -> Vec<Value> {
        let mut messages = self.messages.clone();
        messages.extend(instruction.map(|text| json!({ "role": "user", "content": text })));
        messages
    }

    /// The tokens a request with these messages is likely to take.
    pub fn estimate(&self) -> f64 {
        self.tokens(&self.messages) + self.tool_chars as f64 * self.tokens_per_char
    }

    fn tokens(&self, messages: &[Value]) -> f64 {
        let size = Size::of(messages);
        size.chars as f64 * self.tokens_per_char + size.images as f64 * IMAGE_TOKENS
    }

    /// Learn from the size the server counted for these messages.
    pub fn calibrate(&mut self, prompt_tokens: usize) {
        let size = Size::of(&self.messages);
        let chars = size.chars + self.tool_chars;
        if prompt_tokens == 0 || chars == 0 {
            return;
        }
        let text_tokens = prompt_tokens as f64 - size.images as f64 * IMAGE_TOKENS;
        self.tokens_per_char = (text_tokens / chars as f64).clamp(0.1, 1.0);
    }

    /// Without a known window there is nothing to fit the messages into.
    pub fn can_be_shortened(&self) -> bool {
        self.window.is_some()
    }

    /// Whether the next request has to be shortened first.
    pub fn is_nearly_full(&self) -> bool {
        self.window.is_some_and(|window| {
            self.estimate() > (COMPACT_AT * window as f64).max(self.again_above)
        })
    }

    /// The server refused these messages as too long, and counted
    /// `prompt_tokens` of them when it says so: the estimate was too low.
    pub fn refused(&mut self, prompt_tokens: Option<usize>) {
        let Some(window) = self.window else {
            return;
        };
        match prompt_tokens {
            Some(counted) => {
                self.calibrate(counted);
                // What was refused is an upper bound for the real window.
                self.window = Some(window.min(counted.max(1)));
            }
            None => {
                let before = self.tokens_per_char;
                self.calibrate(window);
                self.tokens_per_char = self.tokens_per_char.max(before);
            }
        }
    }

    /// How large the messages may be after shortening. After a refusal the
    /// estimate may be below the usual target: then they shrink all the same.
    pub fn target(&self, refused: bool) -> f64 {
        let window = self.window.unwrap_or(usize::MAX) as f64;
        COMPACT_TO * if refused { window.min(self.estimate()) } else { window }
    }

    /// Whether there is anything beside the system message and the request.
    pub fn has_history(&self) -> bool {
        self.messages.len() > self.head() + 1
    }

    /// First step: replace the oldest tool results, and drop the reasoning
    /// that led to them, until the estimate is at most `target`. The results
    /// of the last [`KEEP_ROUNDS`] rounds stay. Returns how many tool messages
    /// were passed, counted from the first one.
    pub fn clear_old_results(&mut self, target: f64) -> usize {
        let rounds = self.rounds(0);
        let mut cleared = 0;
        for round in rounds.iter().take(rounds.len().saturating_sub(KEEP_ROUNDS)) {
            if self.estimate() <= target {
                break;
            }
            cleared += round.len() - 1;
            clear_round(&mut self.messages[round.clone()]);
        }
        if let Some(transcript) = &mut self.transcript {
            transcript.clear_results(cleared);
        }
        cleared
    }

    /// Drop the oldest turns when the request for a summary might not fit.
    /// Returns whether any was dropped.
    pub fn make_room_for_summary(&mut self) -> bool {
        let Some(window) = self.window.map(|w| w as f64) else {
            return false;
        };
        self.estimate() > SUMMARY_NEEDS_ROOM * window
            && self.drop_old_turns(COMPACT_AT * window)
    }

    /// Second step: `summary` takes the place of the earlier turns and of this
    /// turn's rounds, except the last ones that fit. It goes in front of the
    /// current request. `false`, and nothing changed, when it is empty or too
    /// long to help.
    pub fn replace_with_summary(&mut self, summary: &str) -> bool {
        let summary = summary.trim();
        let Some(window) = self.window.map(|w| w as f64) else {
            return false;
        };
        let tokens = summary.chars().count() as f64 * self.tokens_per_char;
        if summary.is_empty() || tokens > SUMMARY_MAX * window {
            return false;
        }

        let mut kept: Vec<Range<usize>> = Vec::new();
        let mut room = KEPT_ROUNDS_MAX * window;
        for round in self.rounds(self.turn_start).into_iter().rev().take(KEEP_ROUNDS) {
            room -= self.tokens(&self.messages[round.clone()]);
            if room < 0.0 {
                break;
            }
            kept.push(round);
        }

        let mut request = self.messages[self.turn_start].clone();
        let lead = format!("{}\n\n", summary_block(summary));
        put_in_front(&mut request, self.summary_len, &lead);
        let mut messages: Vec<Value> = self.messages[..self.head()].to_vec();
        self.turn_start = messages.len();
        self.summary_len = lead.len();
        messages.push(request);
        for round in kept.into_iter().rev() {
            messages.extend_from_slice(&self.messages[round]);
        }
        self.messages = messages;
        if let Some(transcript) = &mut self.transcript {
            transcript.summarised(summary, &self.messages[self.turn_start + 1..]);
        }
        true
    }

    /// Instead of a summary: drop the oldest turns, then the oldest rounds of
    /// the current one, until the estimate is at most `target`. The system
    /// message and the current request stay.
    pub fn drop_oldest(&mut self, target: f64) {
        self.drop_old_turns(target);
        let mut dropped = 0;
        while self.estimate() > target {
            let Some(round) = self.rounds(self.turn_start).into_iter().next() else {
                break;
            };
            self.messages.drain(round);
            dropped += 1;
        }
        if let Some(transcript) = &mut self.transcript {
            transcript.drop_rounds(dropped);
        }
    }

    /// Remember where a shortening ended.
    pub fn shortened(&mut self) {
        self.again_above = self.estimate() + REFILL * self.window.unwrap_or_default() as f64;
    }

    /// Drop whole turns from before the current one, oldest first, until the
    /// estimate is at most `limit`. Returns whether any was dropped.
    fn drop_old_turns(&mut self, limit: f64) -> bool {
        let head = self.head();
        let before = self.turn_start;
        let mut dropped = 0;
        while self.turn_start > head && self.estimate() > limit {
            dropped += usize::from(role(&self.messages[head]) == "user");
            let next = (head + 1..self.turn_start)
                .find(|i| role(&self.messages[*i]) == "user")
                .unwrap_or(self.turn_start);
            self.messages.drain(head..next);
            self.turn_start -= next - head;
        }
        if let Some(transcript) = &mut self.transcript {
            transcript.drop_turns(dropped);
        }
        self.turn_start < before
    }

    /// Number of leading system messages that always stay.
    fn head(&self) -> usize {
        usize::from(self.messages.first().is_some_and(|m| role(m) == "system"))
    }

    /// The rounds from `start` on: an assistant message with tool calls and
    /// the results that follow it.
    fn rounds(&self, start: usize) -> Vec<Range<usize>> {
        let mut rounds = Vec::new();
        let mut i = start;
        while i < self.messages.len() {
            let begin = i;
            i += 1;
            if !has_tool_calls(&self.messages[begin]) {
                continue;
            }
            while self.messages.get(i).is_some_and(|m| role(m) == "tool") {
                i += 1;
            }
            rounds.push(begin..i);
        }
        rounds
    }
}

/// How a summary stands in a user message, in front of what the user wrote.
pub(crate) fn summary_block(summary: &str) -> String {
    format!("<conversation_summary>\n{summary}\n</conversation_summary>")
}

/// Clear the results of one round. The reasoning before them goes too: it is
/// about results that are gone.
fn clear_round(round: &mut [Value]) {
    for message in round {
        if role(message) == "tool" {
            message["content"] = json!(CLEARED_RESULT);
        } else {
            message["reasoning_content"] = json!("");
        }
    }
}

/// Replace the first `old_len` bytes of a user message's text by `lead`. The
/// images beside the text stay.
fn put_in_front(message: &mut Value, old_len: usize, lead: &str) {
    let content = &mut message["content"];
    let text = match content {
        Value::Array(parts) => match parts.iter().position(|p| p["type"] == "text") {
            Some(i) => &mut parts[i]["text"],
            None => {
                parts.insert(0, json!({ "type": "text", "text": lead }));
                return;
            }
        },
        text => text,
    };
    let own = text.as_str().and_then(|t| t.get(old_len..)).unwrap_or_default();
    *text = json!(format!("{lead}{own}"));
}

pub(crate) fn role(message: &Value) -> &str {
    message["role"].as_str().unwrap_or_default()
}

pub(crate) fn has_tool_calls(message: &Value) -> bool {
    message["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty())
}

/// What is counted of a message: every text in it, and its images by number.
#[derive(Default)]
struct Size {
    chars: usize,
    images: usize,
}

impl Size {
    fn of(messages: &[Value]) -> Self {
        let mut size = Self::default();
        messages.iter().for_each(|m| size.add(m));
        size
    }

    fn add(&mut self, value: &Value) {
        match value {
            Value::String(text) => self.chars += text.chars().count(),
            Value::Array(items) => items.iter().for_each(|v| self.add(v)),
            Value::Object(fields) if fields.contains_key("image_url") => self.images += 1,
            Value::Object(fields) => fields.values().for_each(|v| self.add(v)),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Value {
        json!({ "role": "user", "content": text })
    }

    fn answer(text: &str) -> Value {
        json!({ "role": "assistant", "content": text, "reasoning_content": "" })
    }

    /// One round: two calls with the same id (as some servers send them) and
    /// their results.
    fn round(name: &str, result_chars: usize) -> Vec<Value> {
        let call = json!({
            "id": "call", "type": "function",
            "function": { "name": name, "arguments": "{}" }
        });
        let result = |n: usize| {
            json!({
                "role": "tool", "tool_call_id": "call",
                "content": format!("{name}/{n} {}", "r".repeat(result_chars / 2)),
            })
        };
        vec![
            json!({
                "role": "assistant", "content": Value::Null,
                "reasoning_content": format!("why {name}"),
                "tool_calls": [call.clone(), call],
            }),
            result(1),
            result(2),
        ]
    }

    /// system, `turns` earlier text turns, the request, `rounds` rounds.
    fn messages(turns: usize, turn_chars: usize, rounds: usize, round_chars: usize) -> Vec<Value> {
        let mut all = vec![json!({ "role": "system", "content": "sys" })];
        for i in 0..turns {
            all.push(user(&format!("q{i} {}", "q".repeat(turn_chars / 2))));
            all.push(answer(&format!("a{i} {}", "a".repeat(turn_chars / 2))));
        }
        all.push(user("the request"));
        for i in 0..rounds {
            all.extend(round(&format!("tool{i}"), round_chars));
        }
        all
    }

    /// One token per character makes the numbers below easy to follow.
    fn conversation(messages: Vec<Value>, window: usize) -> Conversation {
        let mut conversation = Conversation::new(messages, Some(window));
        conversation.tokens_per_char = 1.0;
        conversation
    }

    /// system → user → … and every tool result directly after a call that
    /// has as many calls as there are results.
    #[track_caller]
    fn assert_valid(conversation: &Conversation) {
        let all = conversation.messages();
        assert_eq!(role(&all[0]), "system");
        assert_eq!(role(&all[1]), "user", "{all:#?}");
        assert_eq!(role(&all[conversation.turn_start]), "user");
        assert!(
            all[conversation.turn_start].to_string().contains("the request"),
            "the current request stays: {all:#?}"
        );
        let mut open = 0;
        for message in &all[1..] {
            if role(message) == "tool" {
                assert!(open > 0, "a result without a call: {all:#?}");
                open -= 1;
                continue;
            }
            assert_eq!(open, 0, "a call without a result: {all:#?}");
            open = message["tool_calls"].as_array().map_or(0, Vec::len);
        }
        assert_eq!(open, 0, "a call without a result: {all:#?}");
    }

    fn cleared(conversation: &Conversation) -> Vec<bool> {
        conversation
            .messages()
            .iter()
            .filter(|m| role(m) == "tool")
            .map(|m| m["content"] == CLEARED_RESULT)
            .collect()
    }

    #[test]
    fn without_a_window_nothing_is_ever_full() {
        let conversation = Conversation::from(messages(50, 100_000, 0, 0));
        assert!(!conversation.is_nearly_full());
    }

    /// 80 % of the window is the limit, tool schemas included.
    #[test]
    fn it_is_nearly_full_above_80_percent() {
        let mut conversation = conversation(vec![user(&"x".repeat(7_990))], 10_000);
        assert!(!conversation.is_nearly_full());
        conversation.set_tools(&[json!({ "name": "x".repeat(50) })]);
        assert!(conversation.is_nearly_full());
    }

    /// The oldest results go first, and only as many as needed.
    #[test]
    fn old_results_go_first_and_only_as_many_as_needed() {
        let mut conversation = conversation(messages(0, 0, 8, 1_000), 10_000);
        assert!(conversation.is_nearly_full());
        let target = conversation.target(false);
        let passed = conversation.clear_old_results(target);
        assert!(conversation.estimate() <= 6_000.0, "{}", conversation.estimate());
        assert_eq!(passed % 2, 0, "whole rounds");
        let cleared = cleared(&conversation);
        assert_eq!(cleared.iter().filter(|c| **c).count(), passed);
        assert!(cleared[..passed].iter().all(|c| *c));
        assert!(passed < 10, "it stopped at the target: {passed}");
        assert_eq!(conversation.messages()[2]["reasoning_content"], "");
        assert_eq!(conversation.messages()[23]["reasoning_content"], "why tool7");
        assert_valid(&conversation);
    }

    /// However full it is, the last three rounds keep their results.
    #[test]
    fn the_last_three_rounds_keep_their_results() {
        let mut conversation = conversation(messages(2, 100, 5, 4_000), 10_000);
        assert_eq!(conversation.clear_old_results(0.0), 4);
        assert_eq!(
            cleared(&conversation),
            [true, true, true, true, false, false, false, false, false, false]
        );
        assert_eq!(conversation.clear_old_results(0.0), 4, "again: the same ones");
        assert_valid(&conversation);

        let mut three = super::tests::conversation(messages(0, 0, 3, 9_000), 10_000);
        assert_eq!(three.clear_old_results(0.0), 0);
    }

    /// The summary takes the place of the earlier turns and rounds; the
    /// request and the newest rounds stay.
    #[test]
    fn a_summary_replaces_what_came_before() {
        let mut conversation = conversation(messages(3, 1_000, 5, 1_500), 10_000);
        assert!(conversation.replace_with_summary("  we did things \n"));
        assert_valid(&conversation);
        assert_eq!(conversation.turn_start, 1);
        assert_eq!(
            conversation.messages()[1]["content"],
            "<conversation_summary>\nwe did things\n</conversation_summary>\n\nthe request"
        );
        // 40 % of the window holds two rounds of 1,500 characters.
        let kept: Vec<&Value> = conversation.messages()[2..].iter().collect();
        assert_eq!(kept.len(), 6, "{kept:#?}");
        assert_eq!(kept[0]["reasoning_content"], "why tool3");
        assert_eq!(kept[3]["reasoning_content"], "why tool4");
        assert!(conversation.estimate() < 6_000.0);

        // The next one takes the place of the first, not a place beside it.
        assert!(conversation.replace_with_summary("we did more"));
        assert_eq!(
            conversation.messages()[1]["content"],
            "<conversation_summary>\nwe did more\n</conversation_summary>\n\nthe request"
        );
        assert_valid(&conversation);
    }

    /// At most three rounds are kept, however small they are, and none when
    /// the last one alone is too large.
    #[test]
    fn a_summary_keeps_at_most_three_rounds() {
        let mut small = conversation(messages(0, 0, 6, 10), 10_000);
        assert!(small.replace_with_summary("s"));
        assert_eq!(small.messages().len(), 2 + 9);
        assert_valid(&small);

        let mut large = conversation(messages(0, 0, 2, 6_000), 10_000);
        assert!(large.replace_with_summary("s"));
        assert_eq!(large.messages().len(), 2);
        assert_valid(&large);
    }

    #[test]
    fn an_empty_or_long_summary_is_refused() {
        let mut conversation = conversation(messages(3, 100, 2, 100), 10_000);
        let before = conversation.messages().to_vec();
        assert!(!conversation.replace_with_summary(" \n"));
        assert!(!conversation.replace_with_summary(&"s".repeat(2_001)));
        assert_eq!(conversation.messages(), before);
        assert!(conversation.replace_with_summary(&"s".repeat(2_000)));
    }

    /// The images of the current request stay beside the summary, and count
    /// as images, not by the length of their base64 text.
    #[test]
    fn images_stay_and_do_not_count_by_their_length() {
        let mut all = messages(1, 100, 0, 0);
        let last = all.len() - 1;
        all[last] = json!({ "role": "user", "content": [
            { "type": "text", "text": "the request" },
            { "type": "image_url",
              "image_url": { "url": format!("data:image/png;base64,{}", "A".repeat(900_000)) } },
        ] });
        let mut conversation = conversation(all, 10_000);
        let estimate = conversation.estimate();
        assert!((1_500.0..2_000.0).contains(&estimate), "{estimate}");
        assert!(!conversation.is_nearly_full());

        assert!(conversation.replace_with_summary("before"));
        let content = &conversation.messages()[1]["content"];
        assert_eq!(
            content[0]["text"],
            "<conversation_summary>\nbefore\n</conversation_summary>\n\nthe request"
        );
        assert_eq!(content[1]["type"], "image_url");
        assert_valid(&conversation);

        // The image's tokens are not put on the characters.
        conversation.tokens_per_char = 0.29;
        let chars = Size::of(conversation.messages()).chars;
        conversation.calibrate(1_500 + chars / 2);
        assert!((0.45..=0.5).contains(&conversation.tokens_per_char));
    }

    /// Above 95 % the request for the summary might not fit: whole turns go
    /// first, the oldest one first.
    #[test]
    fn whole_turns_make_room_for_the_summary() {
        let mut conversation = conversation(messages(10, 1_000, 0, 0), 10_000);
        assert!(conversation.make_room_for_summary());
        assert!(conversation.estimate() <= 8_000.0);
        assert_valid(&conversation);
        let first = conversation.messages()[1]["content"].as_str().unwrap().to_string();
        assert!(first.starts_with("q3 ") || first.starts_with("q2 "), "{first:.10}");
        let before = conversation.messages().len();
        assert!(!conversation.make_room_for_summary(), "there is room now");
        assert_eq!(conversation.messages().len(), before);
    }

    /// Without a summary: old turns, then old rounds, never the request.
    #[test]
    fn dropping_takes_turns_then_rounds() {
        let mut conversation = conversation(messages(4, 1_000, 6, 1_000), 10_000);
        conversation.drop_oldest(7_000.0);
        assert_valid(&conversation);
        assert_eq!(conversation.turn_start, 1, "the turns went first");
        let left = conversation.rounds(0).len();
        assert_eq!(left, 6, "7,000 holds all six rounds");
        conversation.drop_oldest(3_000.0);
        assert_valid(&conversation);
        assert_eq!(conversation.messages()[2]["reasoning_content"], "why tool4");
        conversation.drop_oldest(0.0);
        assert_eq!(conversation.messages().len(), 2);
        assert_valid(&conversation);
        assert!(!conversation.has_history());
    }

    /// Many old question and answer pairs in a small window: the recent ones
    /// are what is left.
    #[test]
    fn many_old_pairs_in_a_small_window_keep_the_recent_ones() {
        let mut conversation = conversation(messages(10, 2_000, 0, 0), 8_192);
        assert!(conversation.is_nearly_full());
        let target = conversation.target(false);
        conversation.drop_oldest(target);
        assert_valid(&conversation);
        assert_eq!(conversation.messages().len(), 1 + 2 * 2 + 1, "two pairs are left");
        assert!(conversation.messages()[2]["content"].as_str().unwrap().starts_with("a8 "));
    }

    /// The server's own count corrects the ratio, within bounds.
    #[test]
    fn a_reported_size_corrects_the_estimate() {
        let mut conversation = Conversation::new(messages(5, 2_000, 0, 0), Some(100_000));
        let chars = Size::of(conversation.messages()).chars;
        conversation.calibrate(chars / 2);
        assert!((conversation.estimate() - chars as f64 / 2.0).abs() < 2.0);
        conversation.calibrate(chars * 9);
        assert_eq!(conversation.tokens_per_char, 1.0);
        conversation.calibrate(1);
        assert_eq!(conversation.tokens_per_char, 0.1);
        conversation.calibrate(0);
        assert_eq!(conversation.tokens_per_char, 0.1, "no count, nothing learned");
    }

    /// Refused although the estimate was low: it is brought up to what the
    /// server said, or to the whole window, and the target lies below it.
    #[test]
    fn a_refusal_makes_the_messages_shrink() {
        let mut counted = Conversation::new(messages(5, 2_000, 0, 0), Some(60_000));
        assert!(!counted.is_nearly_full());
        counted.refused(Some(9_000));
        assert!((counted.estimate() - 9_000.0).abs() < 5.0, "{}", counted.estimate());
        assert_eq!(counted.window, Some(9_000), "the real window is smaller still");
        assert!(counted.target(true) <= 5_400.0);

        let mut silent = Conversation::new(messages(5, 2_000, 0, 0), Some(8_000));
        silent.refused(None);
        assert!((silent.estimate() - 8_000.0).abs() < 5.0, "{}", silent.estimate());
        assert!(silent.target(true) < silent.estimate());
    }

    /// Whatever is done to the messages, the next turn reads from the file
    /// what this one last sent.
    #[test]
    fn the_saved_messages_follow_every_shortening() {
        use crate::acp::session::TranscriptOptions;
        use crate::context_planner::ReplayPayload;
        use crate::context_planner::ledger::Role;

        type Change = fn(&mut Conversation);
        let changes: [(&str, Change); 5] = [
            ("nothing", |_| {}),
            ("results", |c| assert!(c.clear_old_results(0.0) > 0)),
            ("summary", |c| assert!(c.replace_with_summary("so far"))),
            ("two summaries", |c| {
                assert!(c.replace_with_summary("so far"));
                round("later", 10).into_iter().for_each(|m| c.push(m));
                assert!(c.replace_with_summary("further"));
            }),
            ("dropped", |c| {
                c.drop_oldest(1_500.0);
                assert_eq!(c.turn_start, 1);
            }),
        ];
        for (name, change) in changes {
            let dir = tempfile::tempdir().unwrap();
            let options = |turn: &str, replayed: &[(usize, &str)]| TranscriptOptions {
                path: dir.path().join("c.transcript.jsonl"),
                turn_id: turn.into(),
                replayed: replayed.iter().map(|(i, t)| (*i, t.to_string())).collect(),
            };
            let entry = |role, text: &str| (role, text.to_string());

            let mut first = Transcript::open(&options("t1", &[]));
            first.begin("the first request");
            for i in 0..2 {
                round(&format!("early{i}"), 200).iter().for_each(|m| first.push(m));
            }
            first.push(&answer("the first answer"));

            let mut second = Transcript::open(&options("t2", &[(0, "t1")]));
            let mut messages = vec![json!({ "role": "system", "content": "sys" })];
            messages.extend(second.history(Some(&ReplayPayload {
                entries: vec![entry(Role::User, "u1"), entry(Role::Assistant, "a1")],
            })));
            messages.push(user("the request"));
            second.begin("the request");
            let mut now = conversation(messages, 10_000).saved_to(Some(second));
            for i in 0..4 {
                round(&format!("tool{i}"), 400).into_iter().for_each(|m| now.push(m));
            }
            change(&mut now);
            assert_valid(&now);
            now.push(answer("the answer"));

            let mut third = Transcript::open(&options("t3", &[(0, "t1"), (2, "t2")]));
            let mut read = third.history(Some(&ReplayPayload {
                entries: vec![
                    entry(Role::User, "u1"),
                    entry(Role::Assistant, "a1"),
                    entry(Role::User, "u2"),
                    entry(Role::Assistant, "a2"),
                ],
            }));
            if name == "dropped" {
                // The text of a dropped turn is all that is left of it.
                assert_eq!(read[0], user("u1"));
                read.drain(..2);
            }
            assert_eq!(read, now.messages()[1..], "{name}");
        }
    }

    /// What stays large after shortening is not shortened again before every
    /// request, only when it has grown.
    #[test]
    fn a_conversation_that_stays_large_waits_for_more() {
        let mut conversation = conversation(vec![user(&"x".repeat(9_000))], 10_000);
        assert!(conversation.is_nearly_full());
        conversation.shortened();
        assert!(!conversation.is_nearly_full());
        conversation.push(answer(&"y".repeat(600)));
        assert!(conversation.is_nearly_full());
    }
}
