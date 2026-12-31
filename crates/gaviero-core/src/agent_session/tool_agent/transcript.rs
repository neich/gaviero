//! What a chat keeps of each turn's tool calls and results.
//!
//! The chat's own messages hold text only, and every turn runs in a new
//! session. Without this file the next turn would not know what a tool
//! returned a moment ago. It lies beside the saved conversation
//! ([`crate::session_state::transcript_path`]), never in the workspace, with
//! mode 0600 and with secrets redacted.
//!
//! One JSON object per line, in the order of the turns:
//!
//! * `{"turn":ID,"user":TEXT}`: what the user wrote, with the skills and files
//!   that came with it, without the graph and memory blocks;
//! * `{"turn":ID,"message":{…}}`: an assistant message or a tool result;
//! * `{"turn":ID,"summary":TEXT}`: takes the place of every turn before this
//!   one and of this turn's messages up to here.
//!
//! The host says which turns the next request replays
//! ([`TranscriptOptions::replayed`]). Records of any other turn are dropped,
//! so a reset or an undone turn leaves nothing behind.

use std::collections::VecDeque;
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;
use serde_json::{Value, json};

use crate::acp::session::TranscriptOptions;
use crate::context_planner::ReplayPayload;
use crate::context_planner::ledger::Role;
use crate::secret_scan;

use super::conversation::{CLEARED_RESULT, has_tool_calls, role, summary_block};
use super::replay::replay_message;

/// Result of a call the turn did not get to finish.
const NO_RESULT: &str = "[No result: the turn was stopped before this call finished.]";

/// Last message of a turn that ended without an answer.
const NO_ANSWER: &str = "[The turn was stopped here before an answer was given.]";

#[derive(Clone, Debug, PartialEq)]
enum Record {
    User(String),
    Summary(String),
    Message(Value),
}

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    turn: String,
    record: Record,
}

impl Entry {
    fn parse(line: &str) -> Option<Self> {
        let mut line: Value = serde_json::from_str(line).ok()?;
        let turn = line.get("turn")?.as_str()?.to_string();
        let text = |v: &Value| v.as_str().map(str::to_string);
        let record = if let Some(user) = line.get("user") {
            Record::User(text(user)?)
        } else if let Some(summary) = line.get("summary") {
            Record::Summary(text(summary)?)
        } else {
            let message = line.get_mut("message")?.take();
            if !matches!(role(&message), "assistant" | "tool") {
                return None;
            }
            Record::Message(message)
        };
        Some(Self { turn, record })
    }

    fn line(&self) -> String {
        let turn = &self.turn;
        let line = match &self.record {
            Record::User(text) => json!({ "turn": turn, "user": text }),
            Record::Summary(text) => json!({ "turn": turn, "summary": text }),
            Record::Message(message) => json!({ "turn": turn, "message": message }),
        };
        format!("{line}\n")
    }

    fn message(&self) -> Option<&Value> {
        match &self.record {
            Record::Message(message) => Some(message),
            _ => None,
        }
    }
}

/// The saved messages of a chat, as the current turn sees and extends them.
pub(crate) struct Transcript {
    path: PathBuf,
    /// The current turn.
    turn: String,
    /// Index of a user entry in the replay, and its turn.
    replayed: Vec<(usize, String)>,
    /// What the file holds.
    entries: Vec<Entry>,
    /// One per user message of the request, oldest first: its turn when the
    /// request holds that turn's records, `None` when it holds only the text.
    sent: Vec<Option<String>>,
    /// What the user wrote for the current turn.
    user_text: String,
    /// The current turn is in the file.
    begun: bool,
    /// Writing failed once: nothing more is saved, the turn goes on.
    broken: bool,
}

impl Transcript {
    /// Read the file and bring it in line with the turns that will be
    /// replayed. A turn that was cut off is completed, so that the request
    /// made from it is one a server accepts. Nothing here fails: at worst the
    /// turn starts with the text the chat has.
    pub fn open(options: &TranscriptOptions) -> Self {
        let text = match std::fs::read(&options.path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) => {
                if e.kind() != ErrorKind::NotFound {
                    tracing::warn!("cannot read {}: {e}", options.path.display());
                }
                String::new()
            }
        };
        let mut found: Vec<Entry> = text.lines().filter_map(Entry::parse).collect();

        let mut entries: Vec<Entry> = Vec::new();
        let wanted = options.replayed.iter().map(|(_, id)| id);
        for id in wanted.chain(std::iter::once(&options.turn_id)) {
            let (of_turn, rest): (Vec<_>, Vec<_>) =
                found.into_iter().partition(|e| e.turn == *id);
            found = rest;
            let of_turn = repaired(id, of_turn);
            if of_turn.iter().any(|e| matches!(e.record, Record::Summary(_))) {
                // It covers every turn before this one.
                entries.clear();
            }
            entries.extend(of_turn);
        }

        let mut transcript = Self {
            path: options.path.clone(),
            turn: options.turn_id.clone(),
            replayed: options.replayed.clone(),
            entries,
            sent: Vec::new(),
            user_text: String::new(),
            begun: false,
            broken: false,
        };
        if transcript.render() != text {
            transcript.rewrite();
        }
        transcript
    }

    /// The messages of the earlier turns, for the request: the records of
    /// every replayed turn that has some, the text of the others.
    pub fn history(&mut self, replay: Option<&ReplayPayload>) -> Vec<Value> {
        let entries = replay.map(|r| r.entries.as_slice()).unwrap_or_default();
        let summarised = |id: &String| {
            self.entries
                .iter()
                .any(|e| e.turn == *id && matches!(e.record, Record::Summary(_)))
        };
        // Everything before a summary is in the summary.
        let start = self
            .replayed
            .iter()
            .filter(|(_, id)| summarised(id))
            .map(|(index, _)| *index)
            .max()
            .unwrap_or_default();

        let mut messages = Vec::new();
        let mut sent = Vec::new();
        let mut has_records = false;
        for (i, (entry_role, text)) in entries.iter().enumerate().skip(start) {
            match entry_role {
                Role::User => {
                    let turn = self.turn_at(i);
                    has_records = turn.is_some();
                    match &turn {
                        Some(turn) => messages.extend(self.messages_of(turn, text)),
                        None => messages.push(replay_message(entry_role, text)),
                    }
                    sent.push(turn);
                }
                // Its text is in the records already.
                Role::Assistant if has_records => {}
                _ => messages.push(replay_message(entry_role, text)),
            }
        }
        self.sent = sent;
        messages
    }

    /// The turn of the user entry `index`, when it has records.
    fn turn_at(&self, index: usize) -> Option<String> {
        let (_, turn) = self.replayed.iter().find(|(at, _)| *at == index)?;
        self.entries.iter().any(|e| e.turn == *turn).then(|| turn.clone())
    }

    /// A turn's records as messages. `text` is the user's, should its own
    /// record be missing.
    fn messages_of(&self, turn: &str, text: &str) -> Vec<Value> {
        let mut user = text.to_string();
        let mut summary = None;
        let mut messages = Vec::new();
        for entry in self.entries.iter().filter(|e| e.turn == turn) {
            match &entry.record {
                Record::User(text) => user = text.clone(),
                Record::Summary(text) => summary = Some(text),
                Record::Message(message) => messages.push(message.clone()),
            }
        }
        if let Some(summary) = summary {
            user = format!("{}\n\n{user}", summary_block(summary));
        }
        messages.insert(0, json!({ "role": "user", "content": user }));
        messages
    }

    /// The current turn starts with this text of the user.
    pub fn begin(&mut self, user_text: &str) {
        self.user_text = secret_scan::redact(user_text).0;
        self.sent.push(Some(self.turn.clone()));
        let before = self.entries.len();
        self.entries.retain(|e| e.turn != self.turn);
        if self.entries.len() < before {
            // The same turn once more: it starts over.
            self.rewrite();
        }
        self.append(Record::User(self.user_text.clone()));
        self.begun = true;
    }

    /// Save a message of the current turn.
    pub fn push(&mut self, message: &Value) {
        self.append(Record::Message(redacted(message)));
    }

    /// The first `n` tool results of the request were cleared.
    pub fn clear_results(&mut self, n: usize) {
        let mut left = n;
        let mut call: Option<usize> = None;
        for i in 0..self.entries.len() {
            if left == 0 {
                break;
            }
            if !self.is_sent(&self.entries[i].turn) {
                continue;
            }
            let Record::Message(message) = &mut self.entries[i].record else {
                continue;
            };
            if role(message) != "tool" {
                call = Some(i);
                continue;
            }
            message["content"] = json!(CLEARED_RESULT);
            left -= 1;
            if let Some(i) = call.take()
                && let Record::Message(message) = &mut self.entries[i].record
            {
                message["reasoning_content"] = json!("");
            }
        }
        if left < n {
            self.rewrite();
        }
    }

    /// `summary` took the place of everything in the request but the user's
    /// text and `kept`.
    pub fn summarised(&mut self, summary: &str, kept: &[Value]) {
        let (summary, _) = secret_scan::redact(summary);
        let turn = self.turn.clone();
        self.entries.retain(|e| e.turn != turn);
        let mut records = if self.entries.iter().all(|e| self.is_sent(&e.turn)) {
            self.entries.clear();
            vec![Record::User(self.user_text.clone()), Record::Summary(summary)]
        } else {
            // This turn ran without the earlier ones, so the summary does not
            // speak for them.
            let user = format!("{}\n\n{}", summary_block(&summary), self.user_text);
            vec![Record::User(user)]
        };
        records.extend(kept.iter().map(|m| Record::Message(redacted(m))));
        self.entries.extend(records.into_iter().map(|record| Entry {
            turn: turn.clone(),
            record,
        }));
        self.sent = vec![Some(turn)];
        self.rewrite();
    }

    /// The oldest `n` turns of the request were dropped.
    pub fn drop_turns(&mut self, n: usize) {
        let dropped: Vec<Option<String>> = self.sent.drain(..n.min(self.sent.len())).collect();
        let before = self.entries.len();
        self.entries
            .retain(|e| !dropped.iter().flatten().any(|turn| *turn == e.turn));
        if self.entries.len() < before {
            self.rewrite();
        }
    }

    /// The oldest `n` rounds of the current turn were dropped.
    pub fn drop_rounds(&mut self, n: usize) {
        for _ in 0..n {
            let is_call = |e: &Entry| e.turn == self.turn && e.message().is_some_and(has_tool_calls);
            let Some(start) = self.entries.iter().position(is_call) else {
                break;
            };
            let results = self.entries[start + 1..]
                .iter()
                .take_while(|e| e.message().is_some_and(|m| role(m) == "tool"))
                .count();
            self.entries.drain(start..=start + results);
        }
        if n > 0 {
            self.rewrite();
        }
    }

    fn is_sent(&self, turn: &str) -> bool {
        self.sent.iter().flatten().any(|sent| sent == turn)
    }

    fn render(&self) -> String {
        self.entries.iter().map(Entry::line).collect()
    }

    fn append(&mut self, record: Record) {
        let entry = Entry {
            turn: self.turn.clone(),
            record,
        };
        if self.is_saving() {
            let written = self.append_line(&entry.line());
            self.check(written);
        }
        self.entries.push(entry);
    }

    /// A file that is gone in the middle of the turn belongs to a chat the
    /// user closed: it is not made again.
    fn is_saving(&self) -> bool {
        !self.broken && !(self.begun && !self.path.exists())
    }

    fn append_line(&self, line: &str) -> Result<()> {
        self.create_folder()?;
        let mut options = std::fs::OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(&self.path)?.write_all(line.as_bytes())?;
        Ok(())
    }

    /// Write the whole file again, in one step for anyone who reads it.
    fn rewrite(&mut self) {
        if self.is_saving() {
            let written = self.replace_file();
            self.check(written);
        }
    }

    fn replace_file(&self) -> Result<()> {
        // `tempfile` creates it with mode 0600.
        let mut file = tempfile::NamedTempFile::new_in(self.create_folder()?)?;
        file.write_all(self.render().as_bytes())?;
        file.persist(&self.path)?;
        Ok(())
    }

    fn create_folder(&self) -> Result<&std::path::Path> {
        let folder = self.path.parent().context("no parent folder")?;
        std::fs::create_dir_all(folder)?;
        Ok(folder)
    }

    fn check(&mut self, written: Result<()>) {
        if let Err(e) = written {
            tracing::warn!(
                "cannot save this chat's tool calls to {}, going on without: {e:#}",
                self.path.display()
            );
            self.broken = true;
        }
    }
}

/// The records of one turn, made into something that can be sent: every call
/// has its result, every result its call, and the last word is the model's.
fn repaired(turn: &str, entries: Vec<Entry>) -> Vec<Entry> {
    if entries.is_empty() {
        return entries;
    }
    let mut head: Vec<Record> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    // Ids of the calls whose result has not come yet.
    let mut open: VecDeque<Value> = VecDeque::new();
    for entry in entries {
        let message = match entry.record {
            Record::User(text) => {
                head.insert(0, Record::User(text));
                continue;
            }
            Record::Summary(text) => {
                // Only what comes after it counts.
                head.retain(|r| matches!(r, Record::User(_)));
                head.push(Record::Summary(text));
                messages.clear();
                open.clear();
                continue;
            }
            Record::Message(message) => message,
        };
        if role(&message) == "tool" {
            if open.pop_front().is_some() {
                messages.push(message);
            }
            continue;
        }
        close_calls(&mut messages, &mut open);
        let calls = message["tool_calls"].as_array().cloned().unwrap_or_default();
        open.extend(calls.into_iter().map(|call| call["id"].clone()));
        messages.push(message);
    }
    close_calls(&mut messages, &mut open);
    let answered = messages
        .last()
        .is_some_and(|m| role(m) == "assistant" && !has_tool_calls(m));
    if !answered {
        messages.push(json!({
            "role": "assistant", "content": NO_ANSWER, "reasoning_content": "",
        }));
    }
    head.into_iter()
        .chain(messages.into_iter().map(Record::Message))
        .map(|record| Entry {
            turn: turn.to_string(),
            record,
        })
        .collect()
}

fn close_calls(messages: &mut Vec<Value>, open: &mut VecDeque<Value>) {
    messages.extend(open.drain(..).map(|id| {
        json!({ "role": "tool", "tool_call_id": id, "content": NO_RESULT })
    }));
}

/// A copy of `message` without secrets. The arguments of a call are JSON in a
/// string: they are looked at as JSON, and stay JSON.
fn redacted(message: &Value) -> Value {
    let mut message = message.clone();
    for_each_arguments(&mut message, |arguments| {
        if let Ok(mut parsed) = serde_json::from_str::<Value>(arguments)
            && !secret_scan::redact_json(&mut parsed).is_empty()
        {
            *arguments = parsed.to_string();
        }
    });
    secret_scan::redact_json(&mut message);
    for_each_arguments(&mut message, |arguments| {
        if serde_json::from_str::<Value>(arguments).is_err() {
            *arguments = "{}".to_string();
        }
    });
    if role(&message) == "tool"
        && let Some(Value::String(content)) = message.get_mut("content")
    {
        *content = content.split_inclusive('\n').map(redacted_line).collect();
    }
    message
}

/// The number that `Read` and `Grep` put before a line of a file.
static LINE_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?: *\d+\t|.*?:\d+:)").expect("valid regex"));

/// A `NAME=value` line is a secret only from the start of a line on, so it is
/// looked at without its number.
fn redacted_line(line: &str) -> String {
    match LINE_NUMBER.find(line) {
        Some(number) => {
            let (number, text) = line.split_at(number.end());
            format!("{number}{}", secret_scan::redact(text).0)
        }
        None => line.to_string(),
    }
}

fn for_each_arguments(message: &mut Value, change: impl Fn(&mut String)) {
    let calls = message.get_mut("tool_calls").and_then(Value::as_array_mut);
    for call in calls.into_iter().flatten() {
        if let Some(Value::String(arguments)) = call.pointer_mut("/function/arguments") {
            change(arguments);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn options(dir: &Path, turn: &str, replayed: &[(usize, &str)]) -> TranscriptOptions {
        TranscriptOptions {
            path: dir.join("conversations/c1.transcript.jsonl"),
            turn_id: turn.to_string(),
            replayed: replayed.iter().map(|(i, id)| (*i, id.to_string())).collect(),
        }
    }

    fn file(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("conversations/c1.transcript.jsonl")).unwrap()
    }

    fn call(reasoning: &str, arguments: &str) -> Value {
        json!({
            "role": "assistant", "content": Value::Null, "reasoning_content": reasoning,
            "tool_calls": [{
                "id": "call", "type": "function",
                "function": { "name": "Read", "arguments": arguments }
            }],
        })
    }

    fn result(text: &str) -> Value {
        json!({ "role": "tool", "tool_call_id": "call", "content": text })
    }

    fn answer(text: &str) -> Value {
        json!({ "role": "assistant", "content": text, "reasoning_content": "so" })
    }

    fn replay(entries: &[(Role, &str)]) -> ReplayPayload {
        ReplayPayload {
            entries: entries.iter().map(|(r, t)| (*r, t.to_string())).collect(),
        }
    }

    /// Record one whole turn: a call, its result, the answer.
    fn record_turn(dir: &Path, turn: &str, replayed: &[(usize, &str)], replay: &ReplayPayload) {
        let mut transcript = Transcript::open(&options(dir, turn, replayed));
        transcript.history(Some(replay));
        transcript.begin(&format!("ask {turn}"));
        transcript.push(&call(&format!("think {turn}"), "{\"file_path\":\"a.rs\"}"));
        transcript.push(&result(&format!("contents for {turn}")));
        transcript.push(&answer(&format!("answer {turn}")));
    }

    #[test]
    fn a_turn_comes_back_with_its_calls_results_and_reasoning() {
        let dir = tempfile::tempdir().unwrap();
        record_turn(dir.path(), "t1", &[], &replay(&[]));

        let mut next = Transcript::open(&options(dir.path(), "t2", &[(0, "t1")]));
        let messages = next.history(Some(&replay(&[
            (Role::User, "ask t1 as shown"),
            (Role::Assistant, "answer as shown"),
        ])));
        assert_eq!(
            messages,
            vec![
                json!({ "role": "user", "content": "ask t1" }),
                call("think t1", "{\"file_path\":\"a.rs\"}"),
                result("contents for t1"),
                answer("answer t1"),
            ]
        );
    }

    /// Turns another provider ran have no records: their text stands in, in
    /// the right place.
    #[test]
    fn turns_with_and_without_records_keep_their_order() {
        let dir = tempfile::tempdir().unwrap();
        record_turn(dir.path(), "t1", &[], &replay(&[]));
        let before = replay(&[
            (Role::User, "u1"),
            (Role::Assistant, "a1"),
            (Role::User, "asked claude"),
            (Role::Assistant, "claude said"),
        ]);
        record_turn(dir.path(), "t3", &[(0, "t1"), (2, "t2")], &before);

        let mut next = Transcript::open(&options(
            dir.path(),
            "t4",
            &[(0, "t1"), (2, "t2"), (4, "t3")],
        ));
        let messages = next.history(Some(&replay(&[
            (Role::User, "u1"),
            (Role::Assistant, "a1"),
            (Role::User, "asked claude"),
            (Role::Assistant, "claude said"),
            (Role::User, "u3"),
            (Role::Assistant, "a3"),
        ])));
        let texts: Vec<&str> = messages
            .iter()
            .map(|m| m["content"].as_str().unwrap_or("(call)"))
            .collect();
        assert_eq!(
            texts,
            [
                "ask t1", "(call)", "contents for t1", "answer t1",
                "asked claude", "claude said",
                "ask t3", "(call)", "contents for t3", "answer t3",
            ]
        );
        assert_eq!(messages[5]["reasoning_content"], "", "replayed text carries the key too");
    }

    /// Cancelled between a call and its result, and before an answer: both
    /// are filled in, in the file as well as in the request.
    #[test]
    fn a_turn_that_was_cut_off_is_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let mut transcript = Transcript::open(&options(dir.path(), "t1", &[]));
        transcript.begin("ask");
        let mut two = call("", "{}");
        let first = two["tool_calls"][0].clone();
        two["tool_calls"].as_array_mut().unwrap().push(first);
        transcript.push(&two);
        transcript.push(&result("the first one's"));
        drop(transcript);
        // And the last line was only half written.
        let path = dir.path().join("conversations/c1.transcript.jsonl");
        let mut text = std::fs::read(&path).unwrap();
        text.extend_from_slice(b"{\"turn\":\"t1\",\"message\":{\"role\":\"to\xc3");
        std::fs::write(&path, text).unwrap();

        let mut next = Transcript::open(&options(dir.path(), "t2", &[(0, "t1")]));
        let messages = next.history(Some(&replay(&[(Role::User, "ask")])));
        assert_eq!(messages.len(), 5, "{messages:#?}");
        assert_eq!(messages[2]["content"], "the first one's");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["content"], NO_RESULT);
        assert_eq!(messages[4]["content"], NO_ANSWER);
        assert_eq!(messages[4]["reasoning_content"], "");

        let saved = file(dir.path());
        assert_eq!(saved.lines().count(), 5);
        assert!(saved.contains(NO_RESULT) && saved.contains(NO_ANSWER), "{saved}");
        assert!(saved.lines().all(|l| Entry::parse(l).is_some()));
    }

    /// `/reset` replays nothing: nothing of the old turns stays behind.
    #[test]
    fn a_reset_empties_the_file() {
        let dir = tempfile::tempdir().unwrap();
        record_turn(dir.path(), "t1", &[], &replay(&[]));
        assert!(file(dir.path()).contains("contents for t1"));
        let mut next = Transcript::open(&options(dir.path(), "t2", &[]));
        assert_eq!(file(dir.path()), "");
        assert!(next.history(None).is_empty());
    }

    /// A turn that runs without the history must not lose it for the next.
    #[test]
    fn a_turn_without_history_keeps_the_records() {
        let dir = tempfile::tempdir().unwrap();
        record_turn(dir.path(), "t1", &[], &replay(&[]));

        let mut lone = Transcript::open(&options(dir.path(), "t2", &[(0, "t1")]));
        assert!(lone.history(None).is_empty());
        lone.begin("alone");
        lone.push(&call("", "{}"));
        lone.push(&result("own"));
        // What is cleared and summed up is its own, not the first turn's.
        lone.clear_results(1);
        assert!(file(dir.path()).contains("contents for t1"));
        assert!(!file(dir.path()).contains("own"));
        lone.summarised("did it", &[]);
        lone.push(&answer("done"));

        let mut next = Transcript::open(&options(dir.path(), "t3", &[(0, "t1"), (2, "t2")]));
        let messages = next.history(Some(&replay(&[
            (Role::User, "u1"),
            (Role::Assistant, "a1"),
            (Role::User, "alone"),
            (Role::Assistant, "done"),
        ])));
        assert_eq!(messages.len(), 6);
        assert_eq!(messages[2]["content"], "contents for t1");
        assert_eq!(
            messages[4]["content"],
            "<conversation_summary>\ndid it\n</conversation_summary>\n\nalone"
        );
    }

    /// A summary leaves out everything that came before it.
    #[test]
    fn a_summary_takes_the_place_of_what_was_before() {
        let dir = tempfile::tempdir().unwrap();
        record_turn(dir.path(), "t1", &[], &replay(&[]));
        let before = replay(&[(Role::User, "u1"), (Role::Assistant, "a1")]);
        let mut transcript = Transcript::open(&options(dir.path(), "t2", &[(0, "t1")]));
        transcript.history(Some(&before));
        transcript.begin("ask t2");
        transcript.push(&call("old", "{}"));
        transcript.push(&result("gone"));
        transcript.push(&call("new", "{}"));
        transcript.push(&result("kept"));
        transcript.summarised("the story so far", &[call("new", "{}"), result("kept")]);
        transcript.push(&answer("answer t2"));

        let saved = file(dir.path());
        assert!(!saved.contains("contents for t1") && !saved.contains("gone"), "{saved}");

        let mut next = Transcript::open(&options(dir.path(), "t3", &[(0, "t1"), (2, "t2")]));
        let messages = next.history(Some(&replay(&[
            (Role::User, "u1"),
            (Role::Assistant, "a1"),
            (Role::User, "u2"),
            (Role::Assistant, "a2"),
        ])));
        assert_eq!(
            messages,
            vec![
                json!({
                    "role": "user",
                    "content": "<conversation_summary>\nthe story so far\n\
                                </conversation_summary>\n\nask t2",
                }),
                call("new", "{}"),
                result("kept"),
                answer("answer t2"),
            ]
        );
    }

    /// The file and the request count tool results the same way, so what was
    /// cleared in one is cleared in the other.
    #[test]
    fn cleared_results_and_dropped_parts_leave_the_file_too() {
        let dir = tempfile::tempdir().unwrap();
        record_turn(dir.path(), "t1", &[], &replay(&[]));
        let before = replay(&[(Role::User, "u1"), (Role::Assistant, "a1")]);
        let mut transcript = Transcript::open(&options(dir.path(), "t2", &[(0, "t1")]));
        transcript.history(Some(&before));
        transcript.begin("ask t2");
        for i in 0..3 {
            transcript.push(&call(&format!("why {i}"), "{}"));
            transcript.push(&result(&format!("result {i}")));
        }
        transcript.clear_results(2);
        let saved = file(dir.path());
        assert_eq!(saved.matches(CLEARED_RESULT).count(), 2);
        for gone in ["contents for t1", "think t1", "result 0", "why 0"] {
            assert!(!saved.contains(gone), "{gone}: {saved}");
        }
        for stays in ["answer t1", "why 1", "result 1", "result 2"] {
            assert!(saved.contains(stays), "{stays}: {saved}");
        }

        transcript.drop_turns(1);
        assert!(!file(dir.path()).contains("answer t1"));
        transcript.drop_rounds(2);
        let saved = file(dir.path());
        assert_eq!(saved.lines().count(), 3, "{saved}");
        assert!(saved.contains("ask t2") && saved.contains("why 2") && saved.contains("result 2"));
    }

    /// Secrets are redacted in results, in what the user wrote, and inside
    /// the JSON of a call's arguments, which stays JSON.
    #[test]
    fn no_secret_is_saved() {
        let key = format!("sk-ant-{}", "a1B2".repeat(10));
        let pem = format!(
            "-----BEGIN RSA {0} KEY-----\nMIIEow\n-----END RSA {0} KEY-----",
            "PRIVATE"
        );
        let dir = tempfile::tempdir().unwrap();
        let mut transcript = Transcript::open(&options(dir.path(), "t1", &[]));
        transcript.begin(&format!("use {key}"));
        transcript.push(&call("", &json!({ "file_path": "k.pem", "content": pem }).to_string()));
        transcript.push(&result(&format!("token is {key}")));
        transcript.summarised(&format!("the key is {key}"), &[result(&key)]);
        transcript.push(&call("", &json!({ "file_path": "k.pem", "content": pem }).to_string()));

        let saved = file(dir.path());
        assert!(!saved.contains(&key), "{saved}");
        assert!(!saved.contains("MIIEow"), "{saved}");
        assert!(saved.contains("[REDACTED:anthropic-api-key]"));
        let last = Entry::parse(saved.lines().last().unwrap()).unwrap();
        let arguments = last.message().unwrap()["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap()
            .to_string();
        let arguments: Value = serde_json::from_str(&arguments).unwrap();
        assert_eq!(arguments["file_path"], "k.pem");
        assert_eq!(arguments["content"], "[REDACTED:private-key-block]");
    }

    /// `NAME=value` counts at the start of a line only: neither a line number
    /// nor the JSON of a call's arguments may hide that start.
    #[test]
    fn a_password_line_is_found_in_every_form() {
        let line = format!("export DB_{}=hunter2-hunter2", "PASSWORD");
        for shown in [
            line.clone(),
            format!("     1\tHOST=db\n    12\t{line}\n    13\tPORT=1\n"),
            format!("deploy/.env:3:{line}\ndeploy/.env:4:PORT=1"),
        ] {
            let saved = redacted(&result(&shown))["content"].as_str().unwrap().to_string();
            assert!(!saved.contains("hunter2"), "{saved}");
            assert_eq!(saved.lines().count(), shown.lines().count(), "{saved}");
            assert_eq!(saved.contains("PORT=1"), shown.contains("PORT=1"), "{saved}");
        }

        let written = json!({ "file_path": ".env", "content": format!("HOST=db\n{line}\nPORT=1") });
        let saved = redacted(&call("", &written.to_string()));
        let arguments = saved["tool_calls"][0]["function"]["arguments"].as_str().unwrap();
        let arguments: Value = serde_json::from_str(arguments).unwrap();
        let content = arguments["content"].as_str().unwrap();
        assert!(content.starts_with("HOST=db\n[REDACTED:"), "{content}");
        assert!(content.ends_with("]\nPORT=1"), "{content}");
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_can_read_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conversations/c1.transcript.jsonl");
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let mut transcript = Transcript::open(&options(dir.path(), "t1", &[]));
        transcript.begin("ask");
        assert_eq!(mode(), 0o600, "created by appending");
        transcript.summarised("s", &[]);
        assert_eq!(mode(), 0o600, "written again");
    }

    /// Closing a chat does not stop its agent, and must not leave a file.
    #[test]
    fn a_chat_closed_during_its_turn_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let options = options(dir.path(), "t1", &[]);
        let mut transcript = Transcript::open(&options);
        transcript.begin("ask");
        std::fs::remove_file(&options.path).unwrap();
        transcript.push(&answer("a"));
        transcript.summarised("s", &[]);
        assert!(!options.path.exists());
    }

    /// A folder that cannot be written costs the saving, not the turn.
    #[test]
    fn a_write_error_stops_the_saving_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("conversations"), "a file, not a folder").unwrap();
        let mut transcript = Transcript::open(&options(dir.path(), "t1", &[]));
        transcript.begin("ask");
        assert!(transcript.broken);
        transcript.push(&answer("a"));
        transcript.clear_results(1);
        transcript.summarised("s", &[]);
    }
}
