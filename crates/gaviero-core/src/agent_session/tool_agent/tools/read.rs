//! `Read` tool — read a workspace file with `cat -n`-style line numbers.

use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolOutcome};

const DEFAULT_LIMIT: usize = 2000;

/// The most one call returns: about a seventh of a 131,072-token window.
const MAX_BYTES: usize = 65_536;

/// Part of [`MAX_BYTES`] kept free for the line that says where it was cut.
const NOTE_BYTES: usize = 200;

pub struct ReadTool;

#[async_trait::async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "Read"
    }

    fn schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "Read",
                "description": "Read a file from the workspace. Returns the contents with 1-based line numbers (cat -n style), at most 64 KB per call: a longer file ends with a line that says which offset to read on from. Use offset/limit to page through large files.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "file_path": { "type": "string", "description": "Path to the file, relative to the workspace root or absolute within it." },
                        "offset": { "type": "integer", "description": "1-based line to start at (optional)." },
                        "limit": { "type": "integer", "description": "Maximum number of lines to return (optional; default 2000)." }
                    },
                    "required": ["file_path"]
                }
            }
        })
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutcome {
        let Some(file_path) = args.get("file_path").and_then(|v| v.as_str()) else {
            return ToolOutcome::error("missing required argument 'file_path'");
        };
        let path = match ctx.confine_read(file_path) {
            Ok(p) => p,
            Err(e) => return ToolOutcome::error(e.to_string()),
        };
        if let Err(e) = ctx.check_read(&path) {
            return ToolOutcome::error(e.to_string());
        }
        let content = match tokio::fs::read_to_string(&path).await {
            Ok(c) => c,
            Err(e) => return ToolOutcome::error(format!("cannot read '{file_path}': {e}")),
        };

        let offset = args
            .get("offset")
            .and_then(|v| v.as_u64())
            .unwrap_or(1)
            .max(1) as usize;
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_LIMIT);

        let out = numbered(&content, offset, limit);
        if out.is_empty() {
            return ToolOutcome::ok(format!(
                "(file '{file_path}' is empty or offset is past end)"
            ));
        }
        ToolOutcome::ok(out)
    }
}

/// Up to `limit` lines from the 1-based line `offset` on, numbered, in at
/// most [`MAX_BYTES`]. When they do not fit, the text ends after a whole line
/// and a last line says where to read on.
fn numbered(content: &str, offset: usize, limit: usize) -> String {
    let room = MAX_BYTES - NOTE_BYTES;
    let mut out = String::new();
    for (i, line) in content.lines().enumerate().skip(offset - 1).take(limit) {
        let number = i + 1;
        let numbered = format!("{number:>6}\t{line}\n");
        if out.len() + numbered.len() <= room {
            out.push_str(&numbered);
            continue;
        }
        let total = content.lines().count();
        if out.is_empty() {
            // Not even the first line fits.
            out.push_str(&numbered[..numbered.floor_char_boundary(room)]);
            out.push_str(&format!(
                "\n[Cut at 64 KB: line {number} of {total} is longer than that, this is its \
                 beginning."
            ));
            if number < total {
                out.push_str(&format!(" Read on with offset={}.", number + 1));
            }
            out.push(']');
        } else {
            out.push_str(&format!(
                "[Cut at 64 KB: lines {offset}-{i} of {total}. Read on with offset={number}.]"
            ));
        }
        break;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::FileScope;
    use tempfile::tempdir;

    fn ctx_for(root: &std::path::Path) -> ToolCtx {
        ToolCtx {
            workspace_root: root.to_path_buf(),
            additional_roots: vec![],
            scope: FileScope::default(),
            snapshot: None,
            policy: crate::agent_session::tool_agent::policy::ToolPolicy::default(),
            auto_approve: false,
            observer: None,
            sensitive: crate::scope_enforcer::SensitivePolicy::default(),
            claims: None,
            background: Default::default(),
        }
    }

    #[tokio::test]
    async fn reads_with_line_numbers_and_paging() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        let ctx = ctx_for(dir.path());

        let out = ReadTool
            .run(
                json!({ "file_path": "a.txt", "offset": 2, "limit": 2 }),
                &ctx,
            )
            .await;
        assert!(!out.is_error);
        assert!(out.content.contains("     2\ttwo"));
        assert!(out.content.contains("     3\tthree"));
        assert!(!out.content.contains("four"));
    }

    /// The `offset=` a cut-off result names, if it was cut off.
    fn read_on(content: &str) -> Option<usize> {
        let last = content.lines().last()?;
        let (_, rest) = last.strip_prefix("[Cut at 64 KB: ")?.split_once("offset=")?;
        rest.trim_end_matches(".]").parse().ok()
    }

    /// Following the notes gives every line of a long file once.
    #[tokio::test]
    async fn a_long_file_is_read_whole_by_following_the_notes() {
        let dir = tempdir().unwrap();
        let lines: Vec<String> = (1..=3_000)
            .map(|i| format!("line {i} {}", "é".repeat(40)))
            .collect();
        std::fs::write(dir.path().join("long.txt"), lines.join("\n")).unwrap();
        let ctx = ctx_for(dir.path());

        let mut offset = 1;
        let mut read: Vec<String> = Vec::new();
        for _ in 0..10 {
            let out = ReadTool
                .run(json!({ "file_path": "long.txt", "offset": offset }), &ctx)
                .await;
            assert!(!out.is_error);
            assert!(out.content.len() <= MAX_BYTES, "{}", out.content.len());
            read.extend(
                out.content
                    .lines()
                    .filter_map(|l| Some(l.split_once('\t')?.1.to_string())),
            );
            let Some(next) = read_on(&out.content) else {
                break;
            };
            let expected =
                format!("[Cut at 64 KB: lines {offset}-{} of 3000. Read on with offset={next}.]", next - 1);
            assert_eq!(out.content.lines().last(), Some(expected.as_str()));
            assert!(out.content.len() > MAX_BYTES - 500, "it fills the room it has");
            offset = next;
        }
        assert_eq!(read, lines);
    }

    /// One line of 100 KB is cut inside, at a whole character, and the lines
    /// after it can still be reached.
    #[tokio::test]
    async fn one_very_long_line_is_cut_and_said_so() {
        let dir = tempdir().unwrap();
        let long = "é".repeat(50_000);
        std::fs::write(dir.path().join("min.js"), format!("a\n{long}\nz\n")).unwrap();
        let ctx = ctx_for(dir.path());
        let read = |offset: usize| {
            let ctx = &ctx;
            async move {
                ReadTool
                    .run(json!({ "file_path": "min.js", "offset": offset }), ctx)
                    .await
                    .content
            }
        };

        assert_eq!(read_on(&read(1).await), Some(2), "stops before the long line");
        let cut = read(2).await;
        assert!(cut.len() <= MAX_BYTES, "{}", cut.len());
        assert!(cut.starts_with("     2\téé"));
        assert_eq!(
            cut.lines().last(),
            Some(
                "[Cut at 64 KB: line 2 of 3 is longer than that, this is its beginning. \
                 Read on with offset=3.]"
            )
        );
        assert_eq!(read(3).await, "     3\tz\n");

        std::fs::write(dir.path().join("min.js"), &long).unwrap();
        let only = read(1).await;
        assert!(only.ends_with("this is its beginning.]"), "nothing to read on");
    }

    /// What fits is returned as it always was.
    #[tokio::test]
    async fn a_small_file_is_unchanged() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n\ntwo").unwrap();
        let out = ReadTool
            .run(json!({ "file_path": "a.txt" }), &ctx_for(dir.path()))
            .await;
        assert_eq!(out.content, "     1\tone\n     2\t\n     3\ttwo\n");
    }

    #[tokio::test]
    async fn blocks_sensitive_file() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1\n").unwrap();
        let ctx = ctx_for(dir.path());
        let out = ReadTool.run(json!({ "file_path": ".env" }), &ctx).await;
        assert!(out.is_error);
    }

    #[tokio::test]
    async fn rejects_escape() {
        let dir = tempdir().unwrap();
        let ctx = ctx_for(dir.path());
        let out = ReadTool
            .run(json!({ "file_path": "../../etc/passwd" }), &ctx)
            .await;
        assert!(out.is_error);
    }

    #[tokio::test]
    async fn reads_extra_folders_but_writes_stay_confined() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(ws.join(".gaviero")).unwrap();
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("guide.md"), "hello\n").unwrap();
        std::fs::write(docs.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(
            ws.join(".gaviero/settings.json"),
            r#"{"agent":{"permissions":{"read":{"extraFolders":["../docs"]}}}}"#,
        )
        .unwrap();
        let ctx = ToolCtx {
            sensitive: crate::scope_enforcer::SensitivePolicy::resolve(&ws),
            ..ctx_for(&ws)
        };
        let guide = docs.join("guide.md");
        let out = ReadTool
            .run(json!({ "file_path": guide.to_string_lossy() }), &ctx)
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("hello"));
        let env = docs.join(".env");
        let out = ReadTool
            .run(json!({ "file_path": env.to_string_lossy() }), &ctx)
            .await;
        assert!(out.is_error);
        assert!(ctx.confine(&guide.to_string_lossy()).is_err());
    }

    #[tokio::test]
    async fn session_read_folders_are_readable_not_writable() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(ws.join(".gaviero")).unwrap();
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("guide.md"), "hello\n").unwrap();
        std::fs::write(docs.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(ws.join(".gaviero/settings.json"), "{}").unwrap();
        let ctx = ToolCtx {
            sensitive: crate::scope_enforcer::SensitivePolicy::resolve(&ws)
                .with_session_read_folders(std::slice::from_ref(&docs)),
            ..ctx_for(&ws)
        };
        let guide = docs.join("guide.md");
        assert!(ctx.confine_read(&guide.to_string_lossy()).is_ok());
        assert!(ctx.confine(&guide.to_string_lossy()).is_err());
        let out = ReadTool
            .run(json!({ "file_path": guide.to_string_lossy() }), &ctx)
            .await;
        assert!(!out.is_error, "{}", out.content);
        // Sensitive files stay blocked inside a granted folder.
        let env = docs.join(".env");
        let out = ReadTool
            .run(json!({ "file_path": env.to_string_lossy() }), &ctx)
            .await;
        assert!(out.is_error);
        // Without the grant the folder is out of reach.
        let plain = ToolCtx {
            sensitive: crate::scope_enforcer::SensitivePolicy::resolve(&ws),
            ..ctx_for(&ws)
        };
        assert!(plain.confine_read(&guide.to_string_lossy()).is_err());
    }

    #[tokio::test]
    async fn scratch_folders_are_readable_and_writable() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let scratch = dir.path().join("scratch");
        std::fs::create_dir_all(ws.join(".gaviero")).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("notes.md"), "hello\n").unwrap();
        std::fs::write(scratch.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(
            ws.join(".gaviero/settings.json"),
            r#"{"agent":{"permissions":{"scratchFolders":["../scratch"]}}}"#,
        )
        .unwrap();
        let ctx = ToolCtx {
            sensitive: crate::scope_enforcer::SensitivePolicy::resolve(&ws),
            ..ctx_for(&ws)
        };
        let notes = scratch.join("notes.md");
        let out = ReadTool
            .run(json!({ "file_path": notes.to_string_lossy() }), &ctx)
            .await;
        assert!(!out.is_error, "{}", out.content);
        // Sensitive files stay blocked inside a scratch folder.
        let env = scratch.join(".env");
        let out = ReadTool
            .run(json!({ "file_path": env.to_string_lossy() }), &ctx)
            .await;
        assert!(out.is_error);
        // Writes are confined to the workspace plus the scratch folder.
        assert!(ctx.confine(&scratch.join("new/file.rs").to_string_lossy()).is_ok());
        let elsewhere = dir.path().join("elsewhere.txt");
        assert!(ctx.confine(&elsewhere.to_string_lossy()).is_err());
    }

    #[tokio::test]
    async fn reads_the_workspace_settings_file_but_not_its_state() {
        let dir = tempdir().unwrap();
        let (root, app, _lib) = crate::agent_guard::tests::workspace_layout(dir.path());
        std::fs::write(root.join(".gaviero/memory.db"), "x").unwrap();
        let ctx = ToolCtx {
            sensitive: crate::scope_enforcer::SensitivePolicy::resolve(&app),
            ..ctx_for(&app)
        };
        let settings = root.join(".gaviero/settings.json");
        let out = ReadTool
            .run(json!({ "file_path": settings.to_string_lossy() }), &ctx)
            .await;
        assert!(!out.is_error, "{}", out.content);
        let db = root.join(".gaviero/memory.db");
        let out = ReadTool
            .run(json!({ "file_path": db.to_string_lossy() }), &ctx)
            .await;
        assert!(out.is_error);
        assert!(ctx.confine(&settings.to_string_lossy()).is_err());
    }
}
