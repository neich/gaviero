//! `Agent` tool — a sub-agent with one task: the same loop again, with a
//! conversation of its own, in the same folders and under the same rules.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Tool, ToolCtx, ToolOutcome, ToolRegistry};
use crate::agent_session::tool_agent::ApiClient;
use crate::agent_session::tool_agent::agent_loop::{LoopLimits, run_agent_loop};
use crate::agent_session::tool_agent::conversation::Conversation;
use crate::observer::{AcpObserver, ToolCallOutcome};

const GENERAL: &str = "general-purpose";
const EXPLORE: &str = "Explore";

const PROMPT: &str = "You are a sub-agent: another agent gave you one task and waits for you.
Work on your own until the task is done. Nobody reads what you write on the way.
Only your last message goes back, so put into it everything the task asks for: what you found, \
with file paths and line numbers, what you changed, and what you could not find out or do.
Do what the task says and nothing beyond it.";

const EXPLORE_PROMPT: &str = "You only read: you have no tool that changes a file or runs a \
command. Look in several places and under other names before you say that something is not there.";

/// Runs a sub-agent with what its parent runs with. Built for one turn, after
/// every other tool.
pub(crate) struct AgentTool {
    pub client: Arc<dyn ApiClient>,
    /// Told which tools the sub-agent uses.
    pub observer: Arc<dyn AcpObserver>,
    pub model: String,
    pub effort: Option<String>,
    /// The context size of the model, when it is known.
    pub window: Option<usize>,
    pub limits: LoopLimits,
    pub cancel: CancellationToken,
    /// The parent's tools, without this one: a sub-agent starts no other.
    pub tools: ToolRegistry,
    /// What gaviero adds to every system prompt ([`instructions`]).
    pub instructions: String,
}

/// The project's instructions and the folders outside the workspace, as
/// gaviero adds them to a system prompt.
pub(crate) fn instructions(root: &Path, additional: &[PathBuf], read: &[PathBuf]) -> String {
    crate::instructions::append_to_system_prompt_with_grants(String::new(), root, additional, read)
}

/// Whether `Explore` goes without the tool: it changes something, runs
/// something, asks the user, or belongs to a server that may do any of these.
fn is_not_for_exploring(name: &str) -> bool {
    matches!(
        name,
        "Write" | "Edit" | "MultiEdit" | "Bash" | "BashOutput" | "KillShell" | "AskUserQuestion"
    ) || name == crate::mcp::TOOL_MEMORY_FLAG
        || name.starts_with("mcp__")
}

#[async_trait::async_trait]
impl Tool for AgentTool {
    fn name(&self) -> &str {
        "Agent"
    }

    fn schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "Agent",
                "description": "Give one task to a sub-agent and wait for its answer. It works in the same folders but does not see this conversation, so the prompt must hold everything it has to know and say what it should report. Only its last message comes back. Use it for work that takes many steps whose details you do not need, such as a search through many files.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "description": { "type": "string", "description": "The task in three to five words, for the user." },
                        "prompt": { "type": "string", "description": "The whole task." },
                        "subagent_type": { "type": "string", "enum": [GENERAL, EXPLORE], "description": "'Explore' only reads: for finding and understanding things. 'general-purpose' (the default) has your tools." }
                    },
                    "required": ["description", "prompt"]
                }
            }
        })
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutcome {
        let text = |name: &str| args.get(name).and_then(|v| v.as_str()).map(str::trim);
        let Some(task) = text("prompt").filter(|t| !t.is_empty()) else {
            return ToolOutcome::error("missing required argument 'prompt'");
        };
        let (tools, mut system) = match text("subagent_type").filter(|t| !t.is_empty()) {
            None | Some(GENERAL) => (self.tools.clone(), PROMPT.to_string()),
            Some(EXPLORE) => (
                self.tools.without(is_not_for_exploring),
                format!("{PROMPT}\n{EXPLORE_PROMPT}"),
            ),
            Some(other) => {
                return ToolOutcome::error(format!(
                    "'subagent_type' is {GENERAL} or {EXPLORE}, not '{other}'"
                ));
            }
        };
        system.push_str(&self.instructions);
        let messages = vec![
            json!({ "role": "system", "content": system }),
            json!({ "role": "user", "content": task }),
        ];
        // The parent compares the turn's cost with its ceiling after the call.
        let limits = LoopLimits { cost_ceiling_usd: None, ..self.limits.clone() };
        // Its background commands are its own, and end with it.
        let ctx = ToolCtx { background: Default::default(), ..ctx.clone() };

        let outcome = run_agent_loop(
            self.client.as_ref(),
            &tools,
            &ctx,
            &Progress(self.observer.as_ref()),
            &self.model,
            self.effort.as_deref(),
            Conversation::new(messages, self.window),
            &limits,
            &self.cancel,
        )
        .await;
        for command in ctx.background.stop_all().await {
            tracing::info!("stopped when the sub-agent ended: {command}");
        }

        let mut result = match outcome.error {
            None => ToolOutcome::ok(outcome.answer),
            Some(error) => {
                let mut text = format!("the sub-agent stopped: {error}");
                if !outcome.visible.trim().is_empty() {
                    text.push_str(&format!("\nIt wrote until then:\n{}", outcome.visible.trim()));
                }
                ToolOutcome::error(text)
            }
        };
        result.cost_usd = outcome.total_cost_usd;
        result
    }
}

/// Shows which tools a sub-agent uses. Its text, its tokens and the size of
/// its context would count as the parent's.
struct Progress<'a>(&'a dyn AcpObserver);

impl AcpObserver for Progress<'_> {
    fn on_tool_call_started(&self, tool: &str) {
        self.0.on_tool_call_started(tool);
    }
    fn on_tool_call_completed(&self, outcome: &ToolCallOutcome<'_>) {
        self.0.on_tool_call_completed(outcome);
    }
    fn on_streaming_status(&self, status: &str) {
        self.0.on_streaming_status(status);
    }
    fn on_stream_chunk(&self, _: &str) {}
    fn on_message_complete(&self, _: &str, _: &str) {}
    fn on_proposal_deferred(&self, _: &Path, _: Option<&str>, _: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_session::tool_agent::agent_loop::LoopOutcome;
    use crate::agent_session::tool_agent::snapshot::TurnSnapshot;
    use crate::agent_session::tool_agent::tools::ToolRegistry;
    use crate::agent_session::tool_agent::{ApiEvent, ApiRequest, ToolCall};
    use crate::observer::ReasoningPart;
    use crate::swarm::backend::{StopReason, TokenUsage};
    use futures::Stream;
    use std::pin::Pin;
    use std::sync::Mutex;

    /// Answers with one of `replies` after another, then never again, and
    /// keeps the requests.
    #[derive(Default)]
    struct Script {
        replies: Mutex<Vec<Vec<ApiEvent>>>,
        seen: Mutex<Vec<ApiRequest>>,
    }

    #[async_trait::async_trait]
    impl ApiClient for Script {
        async fn complete(
            &self,
            request: ApiRequest,
        ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<ApiEvent>> + Send>>> {
            self.seen.lock().unwrap().push(request);
            let next = {
                let mut replies = self.replies.lock().unwrap();
                (!replies.is_empty()).then(|| replies.remove(0))
            };
            match next {
                Some(events) => Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok)))),
                None => Ok(Box::pin(futures::stream::pending())),
            }
        }
    }

    fn call(name: &str, args: Value) -> ApiEvent {
        ApiEvent::ToolCall(ToolCall { id: "c".into(), name: name.into(), args })
    }

    fn says(text: &str) -> ApiEvent {
        ApiEvent::Text(text.into())
    }

    fn costs(usd: f64) -> ApiEvent {
        ApiEvent::Usage(TokenUsage {
            input_tokens: 7,
            output_tokens: 1,
            cost_usd: Some(usd),
            duration_ms: None,
        })
    }

    /// Everything a parent's observer is told.
    #[derive(Default)]
    struct Seen(Mutex<Vec<String>>);

    impl Seen {
        fn note(&self, what: String) {
            self.0.lock().unwrap().push(what);
        }
    }

    impl AcpObserver for Seen {
        fn on_stream_chunk(&self, text: &str) {
            self.note(format!("text {text}"));
        }
        fn on_reasoning(&self, _: ReasoningPart<'_>) {
            self.note("reasoning".into());
        }
        fn on_tool_call_started(&self, summary: &str) {
            self.note(format!("started {summary}"));
        }
        fn on_tool_call_completed(&self, outcome: &ToolCallOutcome<'_>) {
            self.note(format!("completed {}", outcome.name));
        }
        fn on_turn_token_usage(&self, _: &crate::acp::protocol::TokenUsage) {
            self.note("tokens".into());
        }
        fn on_streaming_status(&self, _: &str) {}
        fn on_message_complete(&self, _: &str, _: &str) {
            self.note("message".into());
        }
        fn on_proposal_deferred(&self, _: &Path, _: Option<&str>, _: &str) {}
    }

    struct Turn {
        client: Arc<Script>,
        observer: Arc<Seen>,
        cancel: CancellationToken,
        dir: tempfile::TempDir,
        ctx: ToolCtx,
        tools: ToolRegistry,
    }

    fn turn(replies: Vec<Vec<ApiEvent>>) -> Turn {
        let dir = tempfile::tempdir().unwrap();
        let names = ["Read", "Grep", "Write", "Edit", "MultiEdit", "Bash", "WebFetch"];
        let mut tools = ToolRegistry::from_names(&names.map(String::from));
        tools.extend_ask();
        let ctx = ToolCtx {
            workspace_root: dir.path().to_path_buf(),
            additional_roots: vec![],
            scope: Default::default(),
            snapshot: Some(Arc::new(tokio::sync::Mutex::new(TurnSnapshot::new()))),
            policy: Default::default(),
            auto_approve: true,
            observer: None,
            sensitive: Default::default(),
            claims: None,
            background: Default::default(),
        };
        Turn {
            client: Arc::new(Script { replies: Mutex::new(replies), ..Default::default() }),
            observer: Default::default(),
            cancel: CancellationToken::new(),
            dir,
            ctx,
            tools,
        }
    }

    impl Turn {
        fn agent(&self) -> AgentTool {
            AgentTool {
                client: self.client.clone(),
                observer: self.observer.clone(),
                model: "m".into(),
                effort: Some("high".into()),
                window: None,
                limits: LoopLimits::default(),
                cancel: self.cancel.clone(),
                tools: self.tools.clone(),
                instructions: "\n\nPROJECT RULES".into(),
            }
        }

        /// The parent's turn.
        async fn run(&self) -> LoopOutcome {
            let mut tools = self.tools.clone();
            tools.push(self.agent());
            let messages = vec![
                json!({ "role": "system", "content": "parent" }),
                json!({ "role": "user", "content": "go" }),
            ];
            run_agent_loop(
                self.client.as_ref(),
                &tools,
                &self.ctx,
                self.observer.as_ref(),
                "m",
                Some("high"),
                messages,
                &LoopLimits::default(),
                &self.cancel,
            )
            .await
        }

        /// The tools offered in each request.
        fn offered(&self) -> Vec<Vec<String>> {
            let seen = self.client.seen.lock().unwrap();
            let name = |t: &Value| t["function"]["name"].as_str().unwrap().to_string();
            seen.iter().map(|r| r.tools.iter().map(name).collect()).collect()
        }
    }

    fn task(kind: Option<&str>) -> Value {
        let mut args = json!({ "description": "do it", "prompt": "THE TASK" });
        if let Some(kind) = kind {
            args["subagent_type"] = json!(kind);
        }
        args
    }

    #[tokio::test]
    async fn a_sub_agent_works_in_the_parents_turn_and_returns_its_last_message() {
        let write = json!({ "file_path": "new.txt", "contents": "x" });
        let turn = turn(vec![
            vec![says("I ask. "), call("Agent", task(None)), costs(1.0)],
            vec![
                ApiEvent::Reasoning("hm".into()),
                says("LOOKING"),
                call("Write", write),
                costs(0.25),
            ],
            vec![says(" wrote new.txt "), costs(0.5)],
            vec![says("all done"), costs(2.0)],
        ]);
        let outcome = turn.run().await;
        assert_eq!(outcome.error, None);
        assert_eq!(outcome.visible, "I ask. all done");
        assert_eq!(outcome.answer, "all done");
        assert_eq!(outcome.total_cost_usd, 3.75);

        let written = turn.dir.path().join("new.txt");
        assert!(written.exists());
        let snapshot = turn.ctx.snapshot.as_ref().unwrap().lock().await;
        assert_eq!(snapshot.touched_paths(), [written]);

        {
            let seen = turn.client.seen.lock().unwrap();
            // The sub-agent knows its task and the project's rules, no more.
            let first = &seen[1].messages;
            let system = first[0]["content"].as_str().unwrap();
            assert!(system.starts_with(PROMPT) && system.ends_with("PROJECT RULES"), "{system}");
            assert_eq!(first[1..], [json!({ "role": "user", "content": "THE TASK" })]);
            assert_eq!(seen[1].reasoning_effort.as_deref(), Some("high"));
            let result = seen[3].messages.last().unwrap();
            assert_eq!(result["role"], "tool");
            assert_eq!(result["content"], "wrote new.txt");
        }
        // The parent shows the sub-agent's tools, not its text or tokens.
        assert_eq!(
            *turn.observer.0.lock().unwrap(),
            [
                "text I ask. ",
                "tokens",
                "started Task: do it",
                "started Write new.txt",
                "completed Write",
                "completed Agent",
                "text all done",
                "tokens"
            ]
        );
        // Every tool of the parent but `Agent`.
        let offered = turn.offered();
        assert_eq!(offered[0].last().unwrap(), "Agent");
        assert_eq!(offered[1], offered[0][..offered[0].len() - 1]);
    }

    #[tokio::test]
    async fn explore_only_reads() {
        let mut turn = turn(vec![vec![says("found")], vec![says("found")]]);
        let remote = |name: &'static str| Box::new(Named(name)) as Box<dyn Tool>;
        turn.tools.extend_remote(vec![
            remote("memory_search"),
            remote("memory_flag"),
            remote("mcp__files__delete"),
        ]);
        let out = turn.agent().run(task(Some("Explore")), &turn.ctx).await;
        assert_eq!((out.content.as_str(), out.is_error), ("found", false));
        assert_eq!(turn.offered()[0], ["Read", "Grep", "WebFetch", "memory_search"]);
        let system = turn.client.seen.lock().unwrap()[0].messages[0]["content"].to_string();
        assert!(system.contains("You only read"), "{system}");

        turn.agent().run(task(Some("general-purpose")), &turn.ctx).await;
        assert!(turn.offered()[1].contains(&"Bash".to_string()));
        for args in [task(Some("Plan")), json!({ "description": "x", "prompt": " " })] {
            let out = turn.agent().run(args, &turn.ctx).await;
            assert!(out.is_error, "{}", out.content);
        }
        let out = turn.agent().run(task(Some("Plan")), &turn.ctx).await;
        assert!(out.content.contains("general-purpose or Explore"), "{}", out.content);
        assert_eq!(turn.offered().len(), 2);
    }

    struct Named(&'static str);
    #[async_trait::async_trait]
    impl Tool for Named {
        fn name(&self) -> &str {
            self.0
        }
        fn schema(&self) -> Value {
            json!({ "type": "function", "function": { "name": self.0 } })
        }
        async fn run(&self, _: Value, _: &ToolCtx) -> ToolOutcome {
            ToolOutcome::ok("")
        }
    }

    #[tokio::test]
    async fn a_sub_agent_that_fails_says_what_it_had() {
        let turn = turn(vec![
            vec![says("half of it"), call("Read", json!({ "file_path": "none" })), costs(0.5)],
            vec![costs(0.25), ApiEvent::Error("server gone".into())],
        ]);
        let out = turn.agent().run(task(None), &turn.ctx).await;
        assert!(out.is_error);
        assert_eq!(
            out.content,
            "Error: the sub-agent stopped: server gone\nIt wrote until then:\nhalf of it"
        );
        assert_eq!(out.cost_usd, 0.75);
    }

    /// They are not the parent's: it neither sees nor inherits them.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_background_commands_of_a_sub_agent_end_with_it() {
        let command = "while :; do echo x >> ticks; sleep 0.05; done";
        let start = json!({ "command": command, "run_in_background": true });
        let asks = |secs: u64| call("BashOutput", json!({ "bash_id": "bash_1", "wait_secs": secs }));
        let turn = turn(vec![
            vec![call("Agent", task(None))],
            vec![call("Bash", start)],
            vec![asks(1)],
            vec![says("started it")],
            vec![asks(0)],
            vec![says("done")],
        ]);
        assert_eq!(turn.run().await.answer, "done");
        let written = || std::fs::metadata(turn.dir.path().join("ticks")).unwrap().len();
        let at_end = written();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(written(), at_end);
        let seen = turn.client.seen.lock().unwrap();
        let result = |request: usize| seen[request].messages.last().unwrap()["content"].to_string();
        assert!(result(3).contains("running"), "{}", result(3));
        assert!(result(5).contains("none was started in this turn"), "{}", result(5));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_sub_agent_leaves_its_parents_background_commands_alone() {
        let start = json!({ "command": "sleep 30", "run_in_background": true });
        let asks = || call("BashOutput", json!({ "bash_id": "bash_1" }));
        let turn = turn(vec![
            vec![call("Bash", start)],
            vec![call("Agent", task(None))],
            vec![asks()],
            vec![says("not mine")],
            vec![asks()],
            vec![says("done")],
        ]);
        assert_eq!(turn.run().await.answer, "done");
        let seen = turn.client.seen.lock().unwrap();
        let result = |request: usize| seen[request].messages.last().unwrap()["content"].to_string();
        assert!(result(3).contains("none was started in this turn"), "{}", result(3));
        assert!(result(5).contains("running"), "{}", result(5));
    }

    /// The second request is never answered: only a cancel ends the turn.
    #[tokio::test]
    async fn a_cancel_ends_the_sub_agent_and_its_parent() {
        let turn = turn(vec![vec![call("Agent", task(None)), ApiEvent::Done(StopReason::ToolUse)]]);
        let stop = async {
            while turn.client.seen.lock().unwrap().len() < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            turn.cancel.cancel();
        };
        let both = async { tokio::join!(turn.run(), stop).0 };
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), both).await.unwrap();
        assert_eq!(outcome.error.as_deref(), Some("turn cancelled"));
        assert_eq!(turn.client.seen.lock().unwrap().len(), 2);
    }
}
