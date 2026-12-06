use super::Agent;
use crate::logging;
use crate::message::{Message, ToolDefinition};

/// Whether `messages` ends the first *real* user turn of a session.
///
/// The immutable session-context snapshot is stored with `Role::User`, so a
/// naive count of user messages sees 2 on the very first turn. That made the
/// skill router skip its inline wait and defer every decision to a turn that,
/// for one-shot runs, never arrives, so an accepted suggestion was computed and
/// then silently dropped. Exclude the snapshot.
fn is_first_user_turn(messages: &[Message]) -> bool {
    messages
        .iter()
        .filter(|m| {
            m.role == crate::message::Role::User
                && !m.content.iter().any(|block| {
                    matches!(
                        block,
                        crate::message::ContentBlock::Text { text, .. }
                            if text.starts_with(jcode_base::session::SESSION_CONTEXT_PREFIX)
                    )
                })
        })
        .count()
        <= 1
}

impl Agent {
    pub(crate) fn runtime_skills_snapshot(&self) -> serde_json::Value {
        let registry = self.current_skills_snapshot();
        let mut loaded = registry.list();
        loaded.sort_by(|a, b| a.name.cmp(&b.name));
        let skills: Vec<_> = loaded
            .iter()
            .map(|skill| {
                serde_json::json!({
                    "name": skill.name, "description": skill.description,
                    "path": skill.path, "allowed_tools": skill.allowed_tools,
                })
            })
            .collect();
        let endorsed: Vec<_> = crate::skill::endorsed_skills().iter().map(|skill| serde_json::json!({
            "name": skill.name, "description": skill.description, "category": skill.category,
            "source": skill.source, "install": skill.install, "installed": registry.contains(skill.name),
        })).collect();
        serde_json::json!({"skills": skills, "endorsed": endorsed, "active_skill": self.active_skill})
    }

    pub(crate) fn runtime_agent_model_overrides(&self) -> serde_json::Value {
        serde_json::json!(self.session.agent_model_overrides)
    }

    pub(crate) async fn runtime_context_snapshot(&self) -> serde_json::Value {
        let mut context = self.debug_context().await;
        context["messages"] = serde_json::json!(self.session.visible_conversation_messages());
        context["context_window"] = serde_json::json!(self.provider_context_window());
        context
    }

    /// Explicitly prepare/freeze the same tool surface used by provider turns.
    /// Unlike `debug_context`, this may update the tool cache. It never calls a provider.
    pub async fn prepare_debug_context(&mut self) -> serde_json::Value {
        let prepared_tools = self.tool_definitions().await;
        let mut context = self.debug_context().await;
        context["prepared_tools"] = serde_json::json!(prepared_tools);
        context
    }

    /// Inspect the next request's static context without inference, prewarming,
    /// or locking a new tool snapshot. Pending memory is deliberately not consumed.
    pub async fn debug_context(&self) -> serde_json::Value {
        let prompt = self.build_system_prompt_split(None);
        let current_tools = self.tool_definitions_for_debug().await;
        let effective_tools = self.locked_tools.as_ref().unwrap_or(&current_tools);
        let locked_tool_names = self.locked_tools.as_ref().map(|tools| {
            tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>()
        });
        serde_json::json!({
            "session_id": self.session.id,
            "working_dir": self.session.working_dir,
            "mode": if self.is_desktop_selfdev() { "desktop" }
                else if self.session.is_canary { "cli" } else { "regular" },
            "is_canary": self.session.is_canary,
            "system_prompt": {
                "static": prompt.static_part,
                "dynamic": prompt.dynamic_part,
                "pending_memory_included": false,
            },
            "tools_locked": self.locked_tools.is_some(),
            "locked_tool_names": locked_tool_names,
            "effective_tools": effective_tools,
            "current_tools": current_tools,
        })
    }

    pub(super) fn log_prompt_prefix_accounting(
        &self,
        split: &crate::prompt::SplitSystemPrompt,
        tools: &[ToolDefinition],
    ) {
        let system_tokens = split.estimated_tokens();
        let tool_tokens = ToolDefinition::aggregate_prompt_token_estimate(tools);
        let prefix_tokens = system_tokens + tool_tokens;
        logging::info(&format!(
            "Prompt prefix estimate: total={} tokens (system={} tools={})",
            prefix_tokens, system_tokens, tool_tokens
        ));
    }

    pub(super) fn build_memory_prompt_nonblocking_shared(
        &self,
        messages: std::sync::Arc<[Message]>,
        _memory_event_tx: Option<crate::memory::MemoryEventSink>,
    ) -> Option<crate::memory::PendingMemory> {
        if !self.memory_enabled {
            return None;
        }

        let session_id = &self.session.id;

        let fresh_user_turn = crate::message::ends_with_fresh_user_turn(&messages);
        let pending = if fresh_user_turn {
            crate::memory::take_pending_memory_for_project(
                session_id,
                self.session.working_dir.as_deref(),
            )
        } else {
            None
        };

        // Use the persistent memory-agent pipeline as the single source of truth.
        // Running both this and the legacy MemoryManager background retrieval path
        // can prepare overlapping pending prompts for the same turn, which makes
        // memory injection feel overly aggressive.
        // Relevance results are consumed only at the start of a fresh user turn.
        // Enqueuing again after every tool result runs the local embedding model
        // for each provider continuation without creating an additional injection
        // opportunity. One update per user turn keeps memory current while avoiding
        // redundant 512-token inference during tool-heavy agent loops.
        if fresh_user_turn {
            crate::memory_agent::update_context_sync_with_dir(
                session_id,
                messages,
                self.session.working_dir.clone(),
            );
        }

        pending
    }

    /// Skill-router (decision model) counterpart of the memory pipeline: on a
    /// fresh user turn, consume last turn's suggestion (if any) and kick off
    /// the next one in the background. Returns the skill prompt to inject.
    /// No-op unless `agents.skill_suggestion_backend` is enabled.
    pub(super) fn skill_router_nonblocking(
        &self,
        messages: &[Message],
    ) -> Option<crate::skill_router::PendingSuggestion> {
        if self.provider.owns_agent_loop()
            || crate::skill_router::SkillRouterConfig::from_config().is_none()
        {
            return None;
        }
        if !crate::message::ends_with_fresh_user_turn(messages) {
            return None;
        }
        let session_id = self.session.id.clone();
        let pending = crate::skill_router::take_pending(&session_id);
        let skills = self.current_skills_snapshot();
        let candidates: Vec<crate::skill_router::SkillCandidate> = skills
            .list()
            .into_iter()
            .map(|skill| crate::skill_router::SkillCandidate {
                name: skill.name.clone(),
                description: skill.description.clone(),
            })
            .collect();
        let first_turn = is_first_user_turn(messages);
        let suggestion = if first_turn && pending.is_none() {
            crate::skill_router::suggest_inline(session_id, messages, candidates)
        } else {
            crate::skill_router::spawn_suggestion(session_id, messages, candidates);
            pending
        };
        // Do not re-suggest the skill the user already activated.
        suggestion.filter(|p| self.active_skill.as_deref() != Some(p.skill.as_str()))
    }

    /// Render an accepted suggestion as an ephemeral user-role reminder, the
    /// same shape memory injection uses so the transcript stays cache-friendly.
    pub(super) fn skill_router_injection_message(
        &self,
        suggestion: &crate::skill_router::PendingSuggestion,
    ) -> Option<Message> {
        let skills = self.current_skills_snapshot();
        let skill = skills.get(&suggestion.skill)?;
        let body = format!(
            "<system-reminder>\nSuggested skill for this request: `/{}` (confidence {:.0}%). \
Its instructions follow; apply them if they fit, otherwise ignore.\n\n{}\n</system-reminder>",
            skill.name,
            suggestion.decision.confidence * 100.0,
            skill.get_prompt()
        );
        Some(Message::user(&body))
    }

    /// Build split system prompt for better caching
    /// Returns static (cacheable) and dynamic (not cached) parts separately
    pub(super) fn build_system_prompt_split(
        &self,
        memory_prompt: Option<&str>,
    ) -> crate::prompt::SplitSystemPrompt {
        if let Some(ref override_prompt) = self.session.system_prompt {
            return crate::prompt::SplitSystemPrompt {
                static_part: self.append_session_system_prompt(override_prompt.clone()),
                dynamic_part: crate::screen_context::dynamic_prompt(self.session_id()),
            };
        }

        // The active skill prompt is announced once in the transcript when the
        // skill is activated (see `announce_active_skill`). Keeping it out of
        // the system prompt means switching skills never invalidates the cache.
        let skill_prompt: Option<String> = None;

        // Frozen per session so skill installs never rewrite the cached
        // system prefix. Later installs are announced in the transcript.
        let available_skills = &self.prompt_skills_snapshot;

        let working_dir = self
            .session
            .working_dir
            .as_ref()
            .map(std::path::PathBuf::from);

        let (mut split, _context_info) = crate::prompt::build_system_prompt_split_with_agents_md(
            skill_prompt.as_deref(),
            available_skills,
            self.session.is_canary,
            memory_prompt,
            working_dir.as_deref(),
            self.agents_md_snapshot.clone(),
        );

        split.static_part = self.append_session_system_prompt(split.static_part);
        split
            .dynamic_part
            .push_str(&crate::screen_context::dynamic_prompt(self.session_id()));
        split
    }

    pub(super) fn is_jarvis_root(&self, config: &crate::protocol::SessionToolConfig) -> bool {
        self.session.parent_id.is_none()
            && config.custom.iter().any(|tool| tool.name == "speak")
            && config
                .system_prompt_append
                .as_deref()
                .is_some_and(|p| p.lines().any(|line| line == "## Jarvis voice interaction"))
    }

    fn append_session_system_prompt(&self, mut prompt: String) -> String {
        if let Some(config) = crate::tool::sdk::config(self.session_id())
            && let Some(append) = &config.system_prompt_append
        {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(append);
            if self.is_jarvis_root(&config) {
                prompt.push_str("\n\n");
                prompt.push_str(include_str!("jarvis_coordinator.md").trim());
            }
        }
        prompt
    }

    /// Non-blocking memory prompt - takes pending result and spawns check for next turn
    #[cfg(test)]
    pub(super) fn build_memory_prompt_nonblocking(
        &self,
        messages: &[Message],
        _memory_event_tx: Option<crate::memory::MemoryEventSink>,
    ) -> Option<crate::memory::PendingMemory> {
        self.build_memory_prompt_nonblocking_shared(messages.to_vec().into(), _memory_event_tx)
    }
}

#[cfg(test)]
mod first_turn_tests {
    use super::*;
    use crate::message::Message;

    fn session_context() -> Message {
        Message::user(&format!(
            "{}\nDate: 2026-09-23\n</system-reminder>",
            jcode_base::session::SESSION_CONTEXT_PREFIX
        ))
    }

    /// Regression: the session-context snapshot is a `Role::User` message, so
    /// counting user messages naively reported 2 on the first real turn. The
    /// skill router then skipped its inline wait and dropped the suggestion.
    #[test]
    fn session_context_snapshot_does_not_consume_the_first_turn() {
        let messages = vec![
            session_context(),
            Message::user("extract tables from a PDF"),
        ];
        assert!(
            is_first_user_turn(&messages),
            "the leading session-context snapshot must not count as a user turn"
        );
    }

    #[test]
    fn a_real_second_user_turn_is_not_the_first_turn() {
        let messages = vec![
            session_context(),
            Message::user("first"),
            Message::assistant_text("reply"),
            Message::user("second"),
        ];
        assert!(!is_first_user_turn(&messages));
    }

    #[test]
    fn a_lone_user_message_is_the_first_turn() {
        assert!(is_first_user_turn(&[Message::user("hello")]));
    }
}
