//! Durable attempt evidence. A missing outcome means unknown, never rollback.
use super::{Conversation, ToolCall, ToolExchange, ToolOutcome, TurnRecord};
use phenix_graph::ContractValue;
use phenix_storage::{Codec, Error, Result, Revision, Revisioned, Schema};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Debug, PartialEq, Eq, ContractValue)]
#[contract(schema = "agent.conversation.tool-attempt")]
pub struct ToolAttempt {
    pub position: u64,
    pub call: ToolCall,
    pub outcome: Option<ToolOutcome>,
}

/// The dataset key is the durable turn-attempt index; a tool's ordinal within
/// this record completes its identity. Keys are never reused or removed.
/// `complete` requires native settlement. `review` acknowledges an interrupted
/// turn without pretending that an unknown tool outcome succeeded or failed.
/// An attempt with no durable tool intent is automatically reviewed; recording
/// the first intent clears that review before a tool can be dispatched.
#[derive(Clone, Debug, PartialEq, Eq, ContractValue)]
#[contract(schema = "agent.conversation.attempt")]
pub struct TurnAttempt {
    pub prompt: String,
    pub assistant: String,
    pub tools: Vec<ToolAttempt>,
    pub complete: bool,
    pub review: Option<String>,
}

pub struct ConversationCodec;
impl Codec for ConversationCodec {
    type Value = TurnAttempt;
    fn schema(&self) -> Schema {
        TurnAttempt::schema()
    }
    fn encode(&self, value: &TurnAttempt) -> Result<Vec<u8>> {
        Ok(value.encode())
    }
    fn decode(&self, bytes: &[u8]) -> Result<TurnAttempt> {
        TurnAttempt::decode(bytes).map_err(|cause| Error::CodecCause {
            summary: "decode conversation attempt",
            cause: Box::new(cause),
        })
    }
}

#[derive(Clone, Debug)]
pub struct Recovery {
    pub index: usize,
    pub revision: Revision,
    pub attempt: TurnAttempt,
}

/// Completed turns and interruption evidence read together in journal order
/// within each group. Reads do not execute or acknowledge an attempt.
#[derive(Default)]
pub struct ConversationHistory {
    pub turns: Vec<TurnRecord>,
    pub recoveries: Vec<Recovery>,
}

impl TurnAttempt {
    fn into_completed(self) -> TurnRecord {
        TurnRecord {
            prompt: self.prompt,
            assistant: self.assistant,
            tools: self
                .tools
                .into_iter()
                .map(|tool| ToolExchange {
                    position: tool.position,
                    call: tool.call,
                    outcome: tool.outcome.expect("validated completed attempt"),
                })
                .collect(),
        }
    }
}

impl Recovery {
    /// Data for the frontend/model, not a tool invocation or retry instruction.
    pub fn summary(&self) -> String {
        let mut text = format!(
            "Interrupted turn {}\nPrompt: {}\nPartial answer: {}",
            self.index, self.attempt.prompt, self.attempt.assistant
        );
        for (index, tool) in self.attempt.tools.iter().enumerate() {
            let outcome = match &tool.outcome {
                None => "UNKNOWN: execution may have changed external state".to_owned(),
                Some(ToolOutcome::Succeeded { output }) => format!(
                    "succeeded: {}",
                    output
                        .as_text()
                        .unwrap_or("structured output retained in journal")
                ),
                Some(ToolOutcome::Failed { reason, .. }) => {
                    format!("failed (partial effects are possible): {reason}")
                }
            };
            text.push_str(&format!(
                "\nTool {index} {}/{}: {outcome}",
                tool.call.environment, tool.call.name
            ));
        }
        text.push_str(&format!(
            "\nReview: {}",
            self.attempt
                .review
                .as_deref()
                .unwrap_or("REQUIRED before another turn")
        ));
        text
    }
}

fn invalid(message: &str) -> Error {
    Error::Codec(message.into())
}

impl Conversation {
    fn validate_attempt(&self, record: &TurnAttempt) -> Result<()> {
        if self
            .max_turn_bytes
            .is_some_and(|max| record.encode().len() > max)
        {
            return Err(invalid("conversation turn exceeds byte limit"));
        }
        if record.complete && record.review.is_some() {
            return Err(invalid("completed turn cannot be an interrupted review"));
        }
        let mut previous = 0;
        for (index, tool) in record.tools.iter().enumerate() {
            let position =
                usize::try_from(tool.position).map_err(|_| invalid("invalid tool position"))?;
            if position < previous || !record.assistant.is_char_boundary(position) {
                return Err(invalid("invalid tool position"));
            }
            if tool.outcome.is_none() && (record.complete || index + 1 != record.tools.len()) {
                return Err(invalid("invalid unfinished tool attempt"));
            }
            previous = position;
        }
        Ok(())
    }

    /// Return the next contiguous index and validate every visited attempt.
    fn scan(
        &self,
        mut visit: impl FnMut(usize, Revisioned<TurnAttempt>) -> Result<()>,
    ) -> Result<usize> {
        let limit = self.max_turns.unwrap_or(usize::MAX);
        for index in 0..limit {
            let Some(record) = self.session.get_revisioned(
                &self.address,
                &index.to_string(),
                &ConversationCodec,
            )?
            else {
                return Ok(index);
            };
            self.validate_attempt(&record.value)?;
            visit(index, record)?;
        }
        Ok(limit)
    }

    fn visit_history(
        &self,
        mut complete: impl FnMut(TurnAttempt),
        mut interrupted: impl FnMut(Recovery),
    ) -> Result<()> {
        self.scan(|index, record| {
            if record.value.complete {
                complete(record.value);
            } else {
                interrupted(Recovery {
                    index,
                    revision: record.revision,
                    attempt: record.value,
                });
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Read both projections in one traversal before exposing either to a client.
    pub fn read_history(&self) -> Result<ConversationHistory> {
        let mut history = ConversationHistory::default();
        self.visit_history(
            |record| history.turns.push(record.into_completed()),
            |r| history.recoveries.push(r),
        )?;
        Ok(history)
    }

    pub fn load(&self) -> Result<Vec<TurnRecord>> {
        let mut turns = Vec::new();
        self.visit_history(|record| turns.push(record.into_completed()), |_| {})?;
        Ok(turns)
    }

    /// All incomplete turns, including explicitly reviewed ones. An absent
    /// outcome stays unknown after review. Callers must never retry it implicitly.
    pub fn recoveries(&self) -> Result<Vec<Recovery>> {
        let mut recoveries = Vec::new();
        self.visit_history(|_| {}, |r| recoveries.push(r))?;
        Ok(recoveries)
    }

    fn next_recovered_index(&self) -> Result<usize> {
        self.scan(|index, record| {
            if !record.value.complete && record.value.review.is_none() {
                return Err(invalid(&format!(
                    "interrupted turn {index} requires recovery review before another turn"
                )));
            }
            Ok(())
        })
    }

    pub fn require_recovered(&self) -> Result<()> {
        self.next_recovered_index().map(|_| ())
    }

    /// Explicit operator reconciliation, conditional on the inspected revision.
    /// The host must retire the old driver and account for outstanding native
    /// effects first. This is acknowledgement, not cancellation or fencing.
    pub fn acknowledge(&self, recovery: &Recovery, note: String) -> Result<()> {
        if note.trim().is_empty()
            || note.len() > 4096
            || self.max_turns.is_some_and(|max| recovery.index >= max)
        {
            return Err(invalid("invalid recovery acknowledgement"));
        }
        if self
            .active
            .lock()
            .map_err(|_| Error::Poisoned)?
            .upgrade()
            .is_some()
        {
            return Err(invalid("cannot review an active turn"));
        }
        let stored = self
            .session
            .get_revisioned(
                &self.address,
                &recovery.index.to_string(),
                &ConversationCodec,
            )?
            .ok_or_else(|| invalid("recovery record missing"))?;
        let mut record = stored.value;
        if record.complete || record.review.is_some() {
            return Err(invalid("turn is already complete or reviewed"));
        }
        record.review = Some(note);
        self.validate_attempt(&record)?;
        self.session.compare_exchange(
            &self.address,
            &recovery.index.to_string(),
            Some(&recovery.revision),
            &record,
            &ConversationCodec,
        )?;
        Ok(())
    }

    pub fn append(&self, index: usize, turn: &TurnRecord) -> Result<()> {
        if index != self.next_recovered_index()? || self.max_turns.is_some_and(|max| index >= max) {
            return Err(invalid("conversation append index unavailable"));
        }
        let record = TurnAttempt {
            prompt: turn.prompt.clone(),
            assistant: turn.assistant.clone(),
            tools: turn
                .tools
                .iter()
                .map(|tool| ToolAttempt {
                    position: tool.position,
                    call: tool.call.clone(),
                    outcome: Some(tool.outcome.clone()),
                })
                .collect(),
            complete: true,
            review: None,
        };
        self.validate_attempt(&record)?;
        self.session.compare_exchange(
            &self.address,
            &index.to_string(),
            None,
            &record,
            &ConversationCodec,
        )?;
        Ok(())
    }

    pub(super) fn start_attempt(
        &self,
        prompt: String,
        max_tool_calls: Option<usize>,
    ) -> Result<Arc<Active>> {
        let mut slot = self.active.lock().map_err(|_| Error::Poisoned)?;
        if slot.upgrade().is_some() {
            return Err(invalid("conversation driver is still active"));
        }
        let index = self.next_recovered_index()?;
        if self.max_turns.is_some_and(|max| index >= max) {
            return Err(invalid("conversation capacity exhausted"));
        }
        let record = TurnAttempt {
            prompt,
            assistant: String::new(),
            tools: Vec::new(),
            complete: false,
            // Until an intent is committed, no tool can have been dispatched.
            // This changes to None in the same write that records that intent.
            review: Some("Interrupted before any tool dispatch.".into()),
        };
        self.validate_attempt(&record)?;
        let revision = self.session.compare_exchange(
            &self.address,
            &index.to_string(),
            None,
            &record,
            &ConversationCodec,
        )?;
        let bytes = record.encode().len();
        let active = Arc::new(Active {
            conversation: self.clone(),
            index,
            closed: AtomicBool::new(false),
            max_tool_calls,
            state: Mutex::new(State {
                record,
                revision,
                bytes,
            }),
        });
        *slot = Arc::downgrade(&active);
        Ok(active)
    }

    pub(super) fn active_attempt(&self) -> Result<Arc<Active>> {
        self.active
            .lock()
            .map_err(|_| Error::Poisoned)?
            .upgrade()
            .ok_or_else(|| invalid("no active durable conversation turn"))
    }
}

pub(super) struct Active {
    conversation: Conversation,
    index: usize,
    state: Mutex<State>,
    closed: AtomicBool,
    max_tool_calls: Option<usize>,
}
struct State {
    record: TurnAttempt,
    revision: Revision,
    bytes: usize,
}

impl Active {
    fn save(&self, state: &mut State) -> Result<()> {
        self.conversation.validate_attempt(&state.record)?;
        state.revision = self.conversation.session.compare_exchange(
            &self.conversation.address,
            &self.index.to_string(),
            Some(&state.revision),
            &state.record,
            &ConversationCodec,
        )?;
        state.bytes = state.record.encode().len();
        Ok(())
    }
    pub(super) fn delta(&self, text: &str) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| Error::Poisoned)?;
        if self.closed.load(Ordering::Acquire) {
            return Err(invalid("conversation turn is closed"));
        }
        let bytes = state.bytes.saturating_add(text.len());
        if self
            .conversation
            .max_turn_bytes
            .is_some_and(|max| bytes > max)
        {
            return Err(invalid("conversation turn exceeds byte limit"));
        }
        state.record.assistant.push_str(text);
        state.bytes = bytes;
        Ok(())
    }
    pub(super) fn dispatch(
        &self,
        call: &ToolCall,
    ) -> std::result::Result<(), phenix_graph::Failure> {
        let write_error =
            |error| phenix_graph::Failure::external("could not persist tool intent", error);
        let mut state = self
            .state
            .lock()
            .map_err(|_| write_error(Error::Poisoned))?;
        if self.closed.load(Ordering::Acquire)
            || state
                .record
                .tools
                .last()
                .is_some_and(|tool| tool.outcome.is_none())
        {
            return Err(phenix_graph::Failure::application_message(
                "tool dispatch without an available journal slot",
            ));
        }
        if self
            .max_tool_calls
            .is_some_and(|max| state.record.tools.len() >= max)
        {
            let limit = crate::frontend::TurnLimitExceeded::ToolCalls;
            return Err(phenix_graph::Failure::external(limit.to_string(), limit));
        }
        let position = state.record.assistant.len() as u64;
        state.record.review = None;
        state.record.tools.push(ToolAttempt {
            position,
            call: call.clone(),
            outcome: None,
        });
        self.save(&mut state).map_err(write_error)
    }
    pub(super) fn feedback(&self, result: &crate::ToolResult) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| Error::Poisoned)?;
        if self.closed.load(Ordering::Acquire) {
            return Err(invalid("conversation turn is closed"));
        }
        let tool = state
            .record
            .tools
            .last_mut()
            .ok_or_else(|| invalid("tool outcome without durable intent"))?;
        if tool.outcome.is_some() || &tool.call != result.invocation().call() {
            return Err(invalid("journal tool feedback mismatch"));
        }
        tool.outcome = Some(result.outcome().clone());
        self.save(&mut state)
    }
    pub(super) fn complete(&self) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| Error::Poisoned)?;
        if self.closed.swap(true, Ordering::AcqRel) {
            return Err(invalid("conversation turn is closed"));
        }
        state.record.complete = true;
        state.record.review = None;
        self.save(&mut state)
    }
    pub(super) fn cancel(&self) {
        // Never wait for the journal mutex or Storage here. A callback already
        // writing may finish, but native retirement rejects its late emission.
        // The last committed boundary remains sufficient recovery evidence.
        self.closed.store(true, Ordering::Release);
    }
}
