//! Bounded provider-neutral conversation context preserving tool pairing.

use std::collections::VecDeque;

use manacode_core::ResourceLimits;
use manacode_provider::chat::{validate_chat_messages, ChatMessage, ChatRole};

use crate::error::AgentError;

#[derive(Debug, Clone)]
struct ContextGroup {
    messages: Vec<ChatMessage>,
    kind: GroupKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupKind {
    User,
    Assistant,
}

/// Bounded conversation context owned by one agent session.
///
/// System messages are pinned. Conversation groups are added atomically and
/// trimmed from oldest to newest while preserving tool-call/result pairing,
/// the latest user message, and the newest turn.
#[derive(Debug)]
pub struct ContextManager {
    max_messages: usize,
    max_bytes: usize,
    pinned: Vec<ChatMessage>,
    groups: VecDeque<ContextGroup>,
}

impl ContextManager {
    /// Creates a context bound to a validated resource-limit snapshot.
    #[must_use]
    pub fn new(limits: &ResourceLimits) -> Self {
        Self {
            max_messages: limits.agent_context_messages as usize,
            max_bytes: limits.agent_context_bytes as usize,
            pinned: Vec::new(),
            groups: VecDeque::new(),
        }
    }

    /// Adds a pinned system instruction message.
    pub fn push_system(&mut self, content: impl Into<String>) -> Result<(), AgentError> {
        let message = ChatMessage::system(content);
        self.pinned.push(message);
        if !self.fits() {
            self.pinned.pop();
            return Err(AgentError::ContextLimit(
                "system message exceeds context budget",
            ));
        }
        Ok(())
    }

    /// Adds a user message and trims older conversation groups if necessary.
    pub fn push_user(&mut self, content: impl Into<String>) -> Result<(), AgentError> {
        let group = ContextGroup {
            messages: vec![ChatMessage::user(content)],
            kind: GroupKind::User,
        };
        self.groups.push_back(group);
        self.trim();
        if !self.fits() {
            self.groups.pop_back();
            return Err(AgentError::ContextLimit(
                "user message exceeds context budget",
            ));
        }
        Ok(())
    }

    /// Adds one assistant turn plus its optional paired tool results atomically.
    pub fn push_assistant_turn(
        &mut self,
        assistant: ChatMessage,
        results: Vec<ChatMessage>,
    ) -> Result<(), AgentError> {
        validate_turn_pairing(&assistant, &results)?;
        let mut messages = Vec::with_capacity(1 + results.len());
        messages.push(assistant);
        messages.extend(results);
        self.groups.push_back(ContextGroup {
            messages,
            kind: GroupKind::Assistant,
        });
        self.trim();
        if !self.fits() {
            self.groups.pop_back();
            return Err(AgentError::ContextLimit(
                "assistant turn exceeds context budget",
            ));
        }
        Ok(())
    }

    /// Computes a conservative maximum serialized result-content size per tool
    /// result before executing a turn with `tool_count` calls.
    ///
    /// This guarantees that an assistant message and its paired results can be
    /// added atomically after execution without side effects being followed by
    /// a context overflow.
    pub fn tool_result_budget(
        &self,
        assistant: &ChatMessage,
        tool_count: usize,
    ) -> Result<usize, AgentError> {
        if assistant.role != ChatRole::Assistant || assistant.tool_calls.len() != tool_count {
            return Err(AgentError::InvalidRequest(
                "assistant tool call count does not match result budget",
            ));
        }
        let mut kept = Vec::new();
        kept.extend(self.pinned.iter().cloned());
        if let Some(user) = self.latest_user() {
            kept.push(user.clone());
        }
        let fixed_messages = kept.len() + 1;
        if fixed_messages.saturating_add(tool_count) > self.max_messages {
            return Err(AgentError::ContextLimit("tool turn exceeds message limit"));
        }
        kept.push(assistant.clone());
        let fixed_bytes = serialized_bytes(&kept)?;
        let per_result_overhead = 192usize;
        let reserved = tool_count
            .checked_mul(per_result_overhead)
            .ok_or(AgentError::ContextLimit("tool turn size overflow"))?;
        let Some(available) = self
            .max_bytes
            .checked_sub(fixed_bytes)
            .and_then(|remaining| remaining.checked_sub(reserved))
        else {
            return Err(AgentError::ContextLimit("tool turn exceeds byte limit"));
        };
        // Serialized JSON content inside a ChatMessage string may double in
        // size due to quote/backslash escaping. Reserve that factor per result.
        let per_result = available / tool_count / 2;
        if per_result < 64 {
            return Err(AgentError::ContextLimit(
                "tool turn leaves no result budget",
            ));
        }
        Ok(per_result)
    }

    /// Returns the flattened provider-neutral message list.
    #[must_use]
    pub fn messages(&self) -> Vec<ChatMessage> {
        self.pinned
            .iter()
            .cloned()
            .chain(
                self.groups
                    .iter()
                    .flat_map(|group| group.messages.iter().cloned()),
            )
            .collect()
    }

    /// Returns the number of retained messages.
    #[must_use]
    pub fn message_count(&self) -> usize {
        self.pinned.len()
            + self
                .groups
                .iter()
                .map(|group| group.messages.len())
                .sum::<usize>()
    }

    /// Returns the exact serialized byte size of the retained message array.
    pub fn serialized_bytes(&self) -> Result<usize, AgentError> {
        let messages = self.messages();
        serde_json::to_vec(&messages)
            .map(|encoded| encoded.len())
            .map_err(|_| AgentError::Internal("context serialization failed"))
    }

    /// Validates that the retained message list satisfies provider invariants.
    pub fn validate(&self) -> Result<(), AgentError> {
        validate_chat_messages(&self.messages())
            .map_err(|_| AgentError::Internal("context violates provider message invariants"))
    }

    fn latest_user(&self) -> Option<&ChatMessage> {
        self.groups
            .iter()
            .rev()
            .find(|group| group.kind == GroupKind::User)
            .and_then(|group| group.messages.first())
    }

    fn latest_user_index(&self) -> Option<usize> {
        self.groups
            .iter()
            .rposition(|group| group.kind == GroupKind::User)
    }

    fn fits(&self) -> bool {
        self.message_count() <= self.max_messages
            && self
                .serialized_bytes()
                .is_ok_and(|bytes| bytes <= self.max_bytes)
    }

    fn trim(&mut self) {
        while !self.fits() {
            let protected_user = self.latest_user_index();
            let newest = self.groups.len().saturating_sub(1);
            let Some(index) = self
                .groups
                .iter()
                .enumerate()
                .position(|(index, _)| Some(index) != protected_user && index != newest)
            else {
                break;
            };
            self.groups.remove(index);
        }
    }
}

fn validate_turn_pairing(
    assistant: &ChatMessage,
    results: &[ChatMessage],
) -> Result<(), AgentError> {
    if assistant.role != ChatRole::Assistant || assistant.tool_call_id.is_some() {
        return Err(AgentError::InvalidRequest(
            "assistant turn has invalid role",
        ));
    }
    if assistant.tool_calls.len() != results.len() {
        return Err(AgentError::InvalidRequest(
            "tool results must match requested tool calls",
        ));
    }
    for (call, result) in assistant.tool_calls.iter().zip(results) {
        if result.role != ChatRole::Tool || !result.tool_calls.is_empty() {
            return Err(AgentError::InvalidRequest(
                "tool result message has invalid role",
            ));
        }
        if result.tool_name.as_deref() != Some(call.name.as_str()) {
            return Err(AgentError::InvalidRequest(
                "tool result name does not match tool call",
            ));
        }
        if call.id.is_some() {
            if result.tool_call_id != call.id {
                return Err(AgentError::InvalidRequest(
                    "tool result identifier does not match tool call",
                ));
            }
        } else if result.tool_call_id.is_some() {
            return Err(AgentError::InvalidRequest(
                "tool result identifier does not match tool call",
            ));
        }
    }
    Ok(())
}

fn serialized_bytes(messages: &[ChatMessage]) -> Result<usize, AgentError> {
    serde_json::to_vec(messages)
        .map(|encoded| encoded.len())
        .map_err(|_| AgentError::Internal("context serialization failed"))
}

#[cfg(test)]
mod tests {
    use super::ContextManager;
    use crate::error::AgentError;
    use manacode_core::ResourceLimits;
    use manacode_provider::chat::{ChatMessage, ToolCall};
    use serde_json::json;

    fn limits(messages: u16, bytes: u32) -> ResourceLimits {
        ResourceLimits {
            agent_context_messages: messages,
            agent_context_bytes: bytes,
            ..ResourceLimits::default()
        }
    }

    fn tool_turn(content: &str) -> (ChatMessage, Vec<ChatMessage>) {
        let call = ToolCall::new("filesystem.read", json!({"path":"a"})).with_id("call-1");
        let assistant = ChatMessage::assistant_with_tools("", vec![call]);
        let result =
            ChatMessage::tool_result_for_call("call-1", "filesystem.read", content.to_owned());
        (assistant, vec![result])
    }

    #[test]
    fn counts_messages_and_serialized_bytes_within_bounds() {
        let mut context = ContextManager::new(&limits(8, 4096));
        context.push_system("system").unwrap();
        context.push_user("hello").unwrap();
        let (assistant, results) = tool_turn(&json!({"ok": true, "result": "x"}).to_string());
        context
            .push_assistant_turn(assistant.clone(), results.clone())
            .unwrap();
        assert_eq!(context.message_count(), 4);
        assert!(context.serialized_bytes().unwrap() <= 4096);
        context.validate().unwrap();
        let budget = context.tool_result_budget(&assistant, 1).unwrap();
        assert!(budget >= 64);
    }

    #[test]
    fn trims_oldest_groups_without_splitting_tool_pairs() {
        let mut context = ContextManager::new(&limits(5, 4096));
        context.push_system("system").unwrap();
        context.push_user("first").unwrap();
        let (assistant, results) = tool_turn("first-result");
        context.push_assistant_turn(assistant, results).unwrap();
        assert_eq!(context.message_count(), 4);
        context.push_user("second").unwrap();
        // Oldest user + tool pair cannot both remain within 5 messages, so
        // trimming drops the oldest complete group but never splits pairing.
        assert!(context.message_count() <= 5);
        let messages = context.messages();
        for (index, message) in messages.iter().enumerate() {
            if message.role == manacode_provider::chat::ChatRole::Tool {
                assert!(index > 0);
                assert_eq!(
                    messages[index - 1].role,
                    manacode_provider::chat::ChatRole::Assistant
                );
            }
        }
        context.validate().unwrap();
    }

    #[test]
    fn rejects_mismatched_pairing_and_oversized_turns() {
        let mut context = ContextManager::new(&limits(4, 4096));
        context.push_system("system").unwrap();
        context.push_user("hello").unwrap();
        let (assistant, _) = tool_turn("result");
        assert!(matches!(
            context.push_assistant_turn(assistant.clone(), Vec::new()),
            Err(AgentError::InvalidRequest(_))
        ));
        let (_, results) = tool_turn("result");
        let wrong_name = vec![ChatMessage::tool_result_for_call(
            "call-1",
            "filesystem.list",
            "result",
        )];
        assert!(matches!(
            context.push_assistant_turn(assistant.clone(), wrong_name),
            Err(AgentError::InvalidRequest(_))
        ));
        context.push_assistant_turn(assistant, results).unwrap();

        let mut tiny = ContextManager::new(&limits(2, 4096));
        tiny.push_system("system").unwrap();
        tiny.push_user("user").unwrap();
        let (assistant, _) = tool_turn("x");
        assert!(matches!(
            tiny.tool_result_budget(&assistant, 1),
            Err(AgentError::ContextLimit(_))
        ));
    }

    #[test]
    fn huge_result_is_bounded_by_the_budget_contract() {
        let context = ContextManager::new(&limits(8, 4096));
        let (assistant, _) = tool_turn("x");
        let budget = context.tool_result_budget(&assistant, 1).unwrap();
        assert!(budget <= 4096);
    }
}
