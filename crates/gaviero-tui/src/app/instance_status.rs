//! This TUI's machine-wide status beacon (core `instance_status`): what the
//! session host's Overview tab and other gaviero processes read about it.
//! Built from `App` state after every event and handed to the beacon's own
//! writer thread only when it changed — the event loop never touches disk.

use std::path::Path;

use gaviero_core::instance_status::{
    ConvState, ConvStatus, InstanceStatus, StatusBeacon, StatusDir, SwarmStatus,
};

use super::App;

impl App {
    /// Start publishing. `target` is what the user opened (the
    /// `.gaviero-workspace` file, else the folder). Every TUI publishes,
    /// editor-only and outside a session host included.
    pub(crate) fn start_status_beacon(&mut self, target: &Path) {
        let Some(dir) = StatusDir::machine_default() else {
            return;
        };
        let canonical = |p: &Path| {
            std::fs::canonicalize(p)
                .map(|c| gaviero_core::util::fs::simplify_path(&c))
                .unwrap_or_else(|_| p.to_path_buf())
        };
        let roots: Vec<_> = self.workspace.roots().iter().map(|r| canonical(r)).collect();
        let state_root = roots.first().cloned().unwrap_or_else(|| canonical(target));
        let name = target
            .file_stem()
            .filter(|_| target.extension().is_some_and(|e| e == "gaviero-workspace"))
            .or_else(|| target.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut status = InstanceStatus::new(canonical(target), state_root, roots, name);
        status.in_session_host = std::env::var_os(crate::session_host::HOST_ENV).is_some();
        let now = gaviero_core::instance_status::now_ms();
        let status = self.fill_instance_status(status, now);
        self.status_template = Some(status.clone());
        self.status_beacon = Some(StatusBeacon::start(dir, status));
    }

    /// Publish the current status when it changed since the last publish.
    pub(crate) fn publish_status(&mut self) {
        if self.status_beacon.is_none() {
            return;
        }
        let Some(template) = self.status_template.clone() else {
            return;
        };
        let now = gaviero_core::instance_status::now_ms();
        let status = self.fill_instance_status(template, now);
        // The phone's digest has its own change check (and the note).
        self.publish_remote_status(&status);
        if self.status_template.as_ref() == Some(&status) {
            return;
        }
        self.status_template = Some(status.clone());
        if let Some(beacon) = &self.status_beacon {
            beacon.publish(status);
        }
    }

    /// Stamp the beacon ended (normal exit path).
    pub(crate) fn end_status_beacon(&mut self) {
        if let Some(mut beacon) = self.status_beacon.take() {
            beacon.end();
        }
    }

    /// The beacon for this `App` now, from a template carrying identity.
    #[cfg(test)]
    pub(crate) fn instance_status(&mut self, now_ms: i64) -> InstanceStatus {
        let template = self.status_template.clone().unwrap_or_else(|| {
            let root = self
                .workspace
                .roots()
                .first()
                .map(|r| r.to_path_buf())
                .unwrap_or_default();
            InstanceStatus::new(root.clone(), root.clone(), vec![root], String::new())
        });
        self.fill_instance_status(template, now_ms)
    }

    fn fill_instance_status(&mut self, mut status: InstanceStatus, now_ms: i64) -> InstanceStatus {
        status.editor_only = self.editor_only;
        status.thread = self.last_thread.clone();
        status.conversations.clear();
        status.swarm = None;
        if self.editor_only {
            self.conv_clock.retain(&[]);
            return status;
        }
        let reviewed: Vec<&str> = self
            .pending_turn_reviews
            .iter()
            .filter_map(|r| r.set.conv_id.as_deref())
            .collect();
        let mut ids: Vec<&str> = Vec::new();
        for conv in &self.chat_state.conversations {
            let state = match &conv.pending_permission {
                Some(p) if p.is_ask_user_question() => ConvState::WaitingQuestion,
                Some(_) => ConvState::WaitingPermission,
                None if reviewed.contains(&conv.id.as_str()) => ConvState::Review,
                None if conv.is_streaming
                    || conv.background_agents.iter().any(|a| !a.finished) =>
                {
                    ConvState::Working
                }
                None => ConvState::Idle,
            };
            let (since, last_end) = self.conv_clock.observe(&conv.id, state, now_ms);
            status.conversations.push(ConvStatus {
                id: conv.id.clone(),
                title: conv.title.clone(),
                state,
                state_since_ms: since,
                last_turn_end_ms: last_end,
                background_agents: conv
                    .background_agents
                    .iter()
                    .filter(|a| !a.finished)
                    .count()
                    .min(u16::MAX as usize) as u16,
            });
            ids.push(&conv.id);
        }
        self.conv_clock.retain(&ids);
        let swarm = &self.swarm_dashboard;
        if swarm.running || swarm.record.is_some() {
            let counts = swarm.counts();
            let clamp = |n: usize| n.min(u16::MAX as usize) as u16;
            status.swarm = Some(SwarmStatus {
                label: swarm.script_label.clone(),
                running: swarm.running,
                done: clamp(counts.done),
                failed: clamp(counts.failed),
                total: clamp(swarm.agents.len()),
                cost_usd: swarm.estimated_cost_usd,
                started_ms: 0,
            });
        }
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Workspace;
    use tokio::sync::mpsc;

    fn app(dir: &Path) -> App {
        std::fs::create_dir_all(dir.join(".gaviero")).unwrap();
        std::fs::write(dir.join(".gaviero/settings.json"), "{}").unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        App::new(Workspace::single_folder(dir.to_path_buf()), tx)
    }

    fn cleanup(dir: &Path) {
        if let Some(state_dir) = gaviero_core::session_state::state_dir_for(dir) {
            let _ = std::fs::remove_dir_all(state_dir);
        }
    }

    fn permission(input: serde_json::Value) -> crate::panels::agent_chat::PendingPermission {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        crate::panels::agent_chat::PendingPermission::new("Bash".into(), "run".into(), input, tx)
    }

    #[test]
    fn instance_status_maps_conversation_states() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        let id = app.chat_state.conversations[0].id.clone();
        let state = |app: &mut App, now| app.instance_status(now).conversations[0].state;
        assert_eq!(state(&mut app, 100), ConvState::Idle);
        app.chat_state.conversations[0].is_streaming = true;
        assert_eq!(state(&mut app, 200), ConvState::Working);
        app.chat_state.conversations[0].pending_permission =
            Some(permission(serde_json::json!({"command": "ls"})));
        assert_eq!(state(&mut app, 300), ConvState::WaitingPermission);
        app.chat_state.conversations[0].pending_permission = Some(permission(serde_json::json!({
            "questions": [{"question": "Which?", "header": "H", "multiSelect": false,
                           "options": [{"label": "A", "description": "a"}, {"label": "B", "description": "b"}]}]
        })));
        assert_eq!(state(&mut app, 400), ConvState::WaitingQuestion);
        app.chat_state.conversations[0].pending_permission = None;
        app.chat_state.conversations[0].is_streaming = false;
        let set = gaviero_core::turn_capture::TurnChangeSet {
            turn_id: "t1".into(),
            conv_id: Some(id.clone()),
            started_at_ms: 0,
            ended_at_ms: 1,
            outcome: gaviero_core::turn_capture::TurnOutcome::Completed,
            files: Vec::new(),
            warnings: Vec::new(),
            auto_reverted: Vec::new(),
            left_out: Vec::new(),
        };
        app.pending_turn_reviews
            .push(gaviero_core::turn_capture::PendingReview::new(set));
        let s = app.instance_status(500);
        assert_eq!(s.conversations[0].state, ConvState::Review);
        // Leaving the turn for review stamps its end.
        assert_eq!(s.conversations[0].last_turn_end_ms, Some(500));
        assert_eq!(s.conversations[0].id, id);
        cleanup(dir.path());
    }

    #[test]
    fn editor_only_instance_status_has_no_conversations() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        app.enter_editor_only();
        let s = app.instance_status(1);
        assert!(s.editor_only);
        assert!(s.conversations.is_empty());
        cleanup(dir.path());
    }
}
