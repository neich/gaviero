//! Chat memory helpers: builds finalized turn transcripts and schedules
//! conversation-run consolidation through the memory writer.

use gaviero_core::memory::consolidation::Consolidator;
use gaviero_core::memory::repo_id_for_folder;

use super::App;
use crate::panels::agent_chat::ChatRole;

/// Build a full `user → assistant` transcript for the most recent turn of
/// `conv_id`. Returns `None` when the conversation has no preceding user
/// message (system-only message) or the assistant text is empty — same
/// skip conditions as `store_chat_turn`.
///
/// Used by the controller to feed `WriterMessage::TurnComplete` to the
/// per-turn extractor (Tier S / S3). Transcript shape is deliberately
/// plain so the extractor prompt can parse it reliably.
pub(crate) fn build_turn_transcript(
    app: &App,
    conv_id: &str,
    assistant_content: &str,
) -> Option<String> {
    let conv = app
        .chat_state
        .conversations
        .iter()
        .find(|c| c.id == conv_id)?;

    let user_text = conv
        .messages
        .iter()
        .rev()
        .find(|m| m.role == ChatRole::User)
        .map(|m| m.content.as_str())?;

    let assistant_text = assistant_content.trim();
    if assistant_text.is_empty() {
        return None;
    }

    Some(format!("USER: {user_text}\n\nASSISTANT: {assistant_text}"))
}

/// The folder whose repo (and module) memories a chat turn reads and
/// writes: the focused editor tab's workspace folder, else the primary
/// one. Chat injection (reads, at dispatch) and the post-turn writer
/// (writes, at turn end) both call this so they hash the same folder; a
/// turn with no tab inside a folder used to write repo rows it could
/// never read back.
pub(crate) fn memory_scope_folder<'a>(
    focused: Option<&'a std::path::Path>,
    primary: &'a std::path::Path,
) -> &'a std::path::Path {
    focused.unwrap_or(primary)
}

/// Run `Consolidator::consolidate_run` for the given conversation id.
///
/// Mirrors the post-swarm consolidation pass: promotes durable turns up-scope
/// and deletes the conversation's run-scope rows (unpromoted rows are
/// discarded). Fires when a conversation is closed. `session` is the
/// opt-in session-consolidator request (`memory.session.consolidateOnClose`),
/// run first so it reads the run rows before triage deletes them.
pub(crate) fn consolidate_conversation(
    app: &App,
    conv_id: &str,
    session: Option<super::commands::SessionConsolidation>,
) {
    let Some(ref memory) = app.memory else {
        return;
    };
    let Some(ref writer) = app.memory_writer else {
        return;
    };
    let Some(workspace_root) = app
        .graph_workspace_root
        .clone()
        .or_else(|| app.workspace.roots().first().map(|p| p.to_path_buf()))
    else {
        return;
    };

    let repo_id = repo_id_for_folder(&workspace_root);
    let run_id = conv_id.to_string();
    let mem = memory.clone();
    let writer = writer.clone();
    let skills_emit = gaviero_core::skills::emit::EmitSettings::from_workspace(
        &app.workspace,
        Some(&workspace_root),
    );
    let turns = app.turn_capture.clone();

    tokio::spawn(async move {
        // The ack (`Queued`) arrives after the session consolidator's prep
        // has read the run rows; its later apply works on content
        // snapshots, so the triage below may delete them.
        if let Some(s) = session {
            match s.run().await {
                Ok(r) => tracing::info!("session consolidation on close: {r:?}"),
                Err(e) => tracing::warn!("session consolidation on close failed: {e}"),
            }
        }
        let consolidator = Consolidator::with_stores_and_writer(mem.clone(), writer);
        match consolidator.consolidate_run(&run_id, &repo_id).await {
            Ok(report) => {
                tracing::info!(
                    "consolidated conv {}: promoted={} pruned={}",
                    run_id,
                    report.promoted,
                    report.pruned
                );
                use gaviero_core::skills::emit::{EmitOutcome, emit_after_consolidation};
                match emit_after_consolidation(&workspace_root, mem.as_ref(), &skills_emit).await {
                    // gaviero's own files: no turn that runs has made them.
                    Ok(EmitOutcome::Written { paths, .. }) => {
                        paths.iter().for_each(|path| turns.record_host_state(path));
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!("skills.emit after conversation consolidation failed: {error}");
                    }
                }
            }
            Err(e) => {
                tracing::warn!("consolidate_run failed for {}: {}", run_id, e);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::memory_scope_folder;
    use std::path::Path;

    #[test]
    fn memory_scope_folder_prefers_the_focused_folder() {
        let primary = Path::new("/ws/gaviero");
        let focused = Path::new("/ws/gaviero-flutter");
        assert_eq!(memory_scope_folder(Some(focused), primary), focused);
    }

    #[test]
    fn memory_scope_folder_falls_back_to_the_primary_folder() {
        let primary = Path::new("/ws/gaviero");
        assert_eq!(memory_scope_folder(None, primary), primary);
    }
}
