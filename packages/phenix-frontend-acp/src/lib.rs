//! Ordinary ACP frontend contribution and official SDK transport.
use phenix_agent::{
    AgentEvent, CONTRACTS_PLUGIN, LOOP_PLUGIN, PROMPT_CONTRACT, ToolCall, ToolOutcome, ToolResult,
    conversation::{Conversation, ConversationPoll},
    frontend::{TurnLimitExceeded, TurnLimits, worker::JobWorker},
    harness::Extension,
    model::ModelProblem,
    prompt_contract,
};
use phenix_graph::{
    InputKey, NetworkError,
    compose::{NetworkPatch, PatchBuilder, PatchComponent},
};
use phenix_kernel::{Contribution, ImportSpec, Key, host::KernelHost};
use phenix_plugin::{Failure, PluginInstance, Registrar};
use std::num::NonZeroUsize;

use acp::schema::v1::{
    ContentBlock, ContentChunk, PromptRequest, PromptResponse, SessionNotification, SessionUpdate,
    StopReason, TextContent, ToolCall as WireToolCall, ToolCallContent, ToolCallStatus,
    ToolCallUpdate, ToolCallUpdateFields,
};
use agent_client_protocol as acp;

mod approval;
pub use approval::ToolApproval;
mod management;
#[cfg(test)]
mod tests;
mod transport;
pub use agent_client_protocol::schema::v1::{ListSessionsResponse, SessionInfo};
pub use agent_client_protocol::{Error as ManagementError, Result as ManagementResult};
pub use management::{AccountSelector, Management, UsageQuery};
pub use transport::{SessionAction, serve, serve_with_management};

const OWNER: &str = "phenix.frontend.acp";
const RECOVERY: &str = "io.github.matthis-k.phenix-ai/recovery";
const INPUT: &str = "acp-sdk-prompt";
const IMPORT: ImportSpec = ImportSpec::new("prompt", CONTRACTS_PLUGIN, PROMPT_CONTRACT);

/// Only validated protocol content can construct this ingress payload.
#[derive(Clone)]
struct PromptText(String);

struct AcpFrontend;

fn patch(prompt: &str) -> Result<NetworkPatch, NetworkError> {
    let mut patch = PatchBuilder::new(NonZeroUsize::new(1).unwrap());
    let prompt = PatchComponent::at(prompt, prompt_contract().required().clone());
    let decode = patch.map("acp-sdk-decode", |input: PromptText| input.0);
    patch.connect(&decode.output, &prompt.input(InputKey::new("input"))?)?;
    patch.expose_input(INPUT, &decode.input);
    Ok(patch.finish())
}

impl PluginInstance for AcpFrontend {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), Failure> {
        Contribution::dynamic("main", |context| {
            let prompt = IMPORT.bind(context)?;
            Ok(patch(prompt.path())?)
        })
        .require(&IMPORT)
        .register(registrar)
    }
}

/// The host selects this contribution explicitly. It receives the same
/// prompt offer and native event/feedback driver available to other clients.
pub fn extension() -> Extension {
    Extension::new(OWNER, AcpFrontend, |options, _| {
        let import = Key::new(OWNER, "prompt");
        let offer = Key::new(LOOP_PLUGIN, "prompt");
        if let Some(allow) = &mut options.imports.allow {
            allow.insert((import.clone(), offer.clone()));
        }
        options.imports.selections.insert(import, offer);
        options
            .composition
            .entry(Key::new(OWNER, "main"))
            .or_default()
            .grants
            .extend(patch("agent-prompt")?.footprints());
        Ok(())
    })
}

fn invalid(message: &str) -> acp::Error {
    acp::Error::invalid_params().data(message)
}

fn internal(message: &str) -> acp::Error {
    acp::Error::internal_error().data(message)
}

fn decode(request: PromptRequest) -> acp::Result<PromptText> {
    let mut texts = Vec::with_capacity(request.prompt.len());
    for block in request.prompt {
        match block {
            ContentBlock::Text(text) => texts.push(text.text),
            ContentBlock::ResourceLink(link) => {
                texts.push(format!("Resource link: {} ({})", link.name, link.uri));
            }
            _ => return Err(invalid("unsupported ACP content block")),
        }
    }
    let text = texts.join("\n");
    if text.is_empty() || text.len() > 128 * 1024 {
        return Err(invalid("empty or oversized prompt"));
    }
    Ok(PromptText(text))
}

/// Per-session host-owned composition and conversation. The protocol cannot
/// choose providers, tool grants or storage paths.
pub struct Session {
    host: KernelHost,
    history: Conversation,
    turn_number: u64,
    echo_live_user: bool,
    approval: Option<ToolApproval>,
    unavailable: fn(&(dyn std::error::Error + 'static)) -> bool,
    limits: TurnLimits,
}

impl Session {
    pub fn new(host: KernelHost, history: Conversation, limits: TurnLimits) -> Self {
        Self {
            host,
            history,
            turn_number: 0,
            echo_live_user: false,
            approval: None,
            unavailable: |_| false,
            limits,
        }
    }

    /// Only for read-only compositions with a matching resource gate.
    /// Enables explicit review of interrupted attempts through ACP.
    pub fn with_read_only_approval(mut self, approval: ToolApproval) -> Self {
        self.approval = Some(approval);
        self
    }

    /// Let the launcher recognize transient upstream failures without
    /// exposing error text, provider response bodies or credentials to ACP.
    pub fn with_unavailability_check(
        mut self,
        check: fn(&(dyn std::error::Error + 'static)) -> bool,
    ) -> Self {
        self.unavailable = check;
        self
    }

    /// Replay committed history without executing a graph or reading a provider.
    /// Chunk boundaries may differ from live streaming; tool order is retained.
    fn replay(
        &self,
        session: &str,
        mut notify: impl FnMut(SessionNotification) -> acp::Result<()>,
    ) -> acp::Result<()> {
        let records = self
            .history
            .read_history()
            .map_err(|_| internal("history load failed"))?;
        for (index, record) in records.turns.into_iter().enumerate() {
            let mut projection = Projection::new(session.to_owned(), index as u64 + 1);
            notify(projection.user_message(record.prompt))?;
            let mut cursor = 0;
            for exchange in record.tools {
                let position = exchange.position as usize;
                if position > cursor {
                    let text = record.assistant[cursor..position].to_owned();
                    if let Some(update) = projection.event(AgentEvent::Delta(text))? {
                        notify(update)?;
                    }
                }
                if let Some(update) =
                    projection.event(AgentEvent::ToolRequested(exchange.call.clone()))?
                {
                    notify(update)?;
                }
                notify(projection.finish_exchange(&exchange.call, &exchange.outcome)?)?;
                cursor = position;
            }
            if cursor < record.assistant.len()
                && let Some(update) =
                    projection.event(AgentEvent::Delta(record.assistant[cursor..].to_owned()))?
            {
                notify(update)?;
            }
        }
        for recovery in records.recoveries {
            // A recovery is a journal notice, never a continuation of the
            // last answer. Give ordinary ACP clients a message boundary too.
            let mut meta = serde_json::Map::new();
            meta.insert(RECOVERY.into(), true.into());
            let chunk = ContentChunk::new(ContentBlock::Text(TextContent::new(recovery.summary())))
                .message_id(acp::schema::v1::MessageId::new(format!(
                    "recovery:{}",
                    recovery.index
                )))
                .meta(meta);
            notify(SessionNotification::new(
                session.to_owned(),
                SessionUpdate::AgentMessageChunk(chunk),
            ))?;
        }
        Ok(())
    }

    fn prompt(
        &mut self,
        request: PromptRequest,
        worker: &mut JobWorker,
        mut cancelled: impl FnMut() -> bool,
        mut ask: impl FnMut(&str, &str) -> bool,
        mut notify: impl FnMut(SessionNotification) -> acp::Result<()>,
    ) -> acp::Result<PromptResponse> {
        let session = request.session_id.to_string();
        let input = decode(request)?;
        if let Some(gate) = &self.approval {
            gate.review(&self.history, &mut ask, &mut cancelled)?;
            if cancelled() {
                return Ok(PromptResponse::new(StopReason::Cancelled));
            }
        }
        self.history
            .require_recovered()
            .map_err(|error| invalid(&error.to_string()))?;
        if cancelled() {
            return Ok(PromptResponse::new(StopReason::Cancelled));
        }
        self.turn_number = self
            .turn_number
            .checked_add(1)
            .ok_or_else(|| internal("turn limit"))?;
        let guard = approval::TurnGuard(self.approval.clone());
        let mut stats = TurnStats::default();
        let mut projection = Projection::live(session, self.turn_number);
        let generation = self
            .host
            .active()
            .ok_or_else(|| internal("no active composition"))?;
        let ingress = generation
            .compiled()
            .bind_ingress(INPUT, InputKey::<PromptText>::new(INPUT))
            .map_err(|_| internal("ACP contribution unavailable"))?;
        let text = input.0.clone();
        let mut user_update = self.echo_live_user.then(|| input.0.clone());
        // Register before admission/polling; Graph latches wakes that race
        // with Waiting. The frontend owns only waiting and cancellation.
        let mut wake = generation
            .with_session(|session| session.wake_listener())
            .map_err(|_| internal("could not subscribe to agent progress"))?;
        let mut turn = self
            .history
            .begin_with(&generation, &ingress, input, text, self.limits)
            .map_err(|_| internal("could not admit prompt"))?;
        loop {
            if cancelled() {
                turn.cancel().map_err(|_| internal("cancel failed"))?;
                return Ok(PromptResponse::new(StopReason::Cancelled));
            }
            if let Some(text) = user_update.take() {
                notify(projection.user_message(text))?;
            }
            match turn.poll().map_err(|error| {
                if let Some(problem) = ModelProblem::from_error(error.as_ref()) {
                    let mut data = serde_json::json!({
                        "format": "phenix.basic.error.v1", "code": "ModelFailed",
                        "message": problem.message(),
                    });
                    if problem.is_usage_limit() {
                        data["usage_limit"] = true.into();
                    }
                    return acp::Error::internal_error().data(data);
                }
                match TurnLimitExceeded::from_error(error.as_ref()) {
                    Some(limit) => internal(&limit.to_string()),
                    None if (self.unavailable)(error.as_ref()) => acp::Error::internal_error()
                        .data(serde_json::json!({
                            "format": "phenix.provider.error.v1", "code": "Unavailable",
                        })),
                    None => internal("agent turn failed"),
                }
            })? {
                ConversationPoll::Events(events) => {
                    for event in events {
                        stats.observe(&event);
                        if let Some(update) = projection.event(event)? {
                            let requested = matches!(update.update, SessionUpdate::ToolCall(_));
                            notify(update)?;
                            if requested
                                && let Some(gate) = &guard.0
                                && let Some((id, call)) = &projection.pending
                            {
                                gate.request(id, call, &mut ask);
                            }
                        }
                    }
                }
                ConversationPoll::ToolFinished(result) => {
                    stats.tools += 1;
                    if result.outcome().failure().is_some() {
                        stats.failed += 1;
                    }
                    notify(projection.finished(result)?)?;
                }
                ConversationPoll::Job(job) => {
                    let Some(completion) = worker
                        .execute(job, &mut cancelled)
                        .map_err(|_| internal("owned job worker failed"))?
                    else {
                        turn.cancel().map_err(|_| internal("cancel failed"))?;
                        return Ok(PromptResponse::new(StopReason::Cancelled));
                    };
                    turn.complete_job(completion)
                        .map_err(|_| internal("agent completion refused"))?;
                }
                ConversationPoll::Complete => {
                    if projection.pending.is_some() {
                        return Err(internal("unpaired tool notification"));
                    }
                    let mut response = PromptResponse::new(StopReason::EndTurn);
                    if guard.0.is_some() {
                        response.meta = Some(stats.metadata());
                    }
                    return Ok(response);
                }
                ConversationPoll::Waiting => {
                    wake.wait_timeout(std::time::Duration::from_millis(10));
                }
                ConversationPoll::Observation { .. } => {
                    return Err(internal("unexpected frontend capture"));
                }
            }
        }
    }
}

#[derive(Default)]
struct TurnStats {
    tools: u64,
    failed: u64,
    input: Option<u64>,
    output: Option<u64>,
}

impl TurnStats {
    fn observe(&mut self, event: &AgentEvent) {
        if let AgentEvent::ProviderStatus(report) = event
            && let Some(usage) = &report.status.usage
        {
            self.input = usage.input_tokens;
            self.output = usage.output_tokens;
        }
    }

    fn metadata(self) -> serde_json::Map<String, serde_json::Value> {
        let mut meta = serde_json::Map::new();
        meta.insert(
            "io.github.matthis-k.phenix-ai/turn".into(),
            serde_json::json!({
                "toolCalls": self.tools, "failedTools": self.failed,
                "lastInputTokens": self.input, "lastOutputTokens": self.output,
            }),
        );
        meta
    }
}

struct Projection {
    session: String,
    turn: u64,
    sequence: u64,
    pending: Option<(String, ToolCall)>,
    prefix: String,
}

impl Projection {
    fn new(session: String, turn: u64) -> Self {
        Self {
            session,
            turn,
            sequence: 0,
            pending: None,
            prefix: "history".into(),
        }
    }

    fn live(session: String, turn: u64) -> Self {
        let mut projection = Self::new(session, turn);
        projection.prefix = format!("live-{}", std::process::id());
        projection
    }

    fn notification(&self, update: SessionUpdate) -> SessionNotification {
        SessionNotification::new(self.session.clone(), update)
    }

    fn user_message(&self, text: String) -> SessionNotification {
        self.notification(SessionUpdate::UserMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(text)),
        )))
    }

    fn event(&mut self, event: AgentEvent) -> acp::Result<Option<SessionNotification>> {
        let update = match event {
            AgentEvent::Delta(text) => SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text(TextContent::new(text)),
            )),
            AgentEvent::ToolRequested(call) => {
                if self.pending.is_some() {
                    return Err(internal("unpaired tool request"));
                }
                self.sequence += 1;
                let id = format!("{}:{}:{}", self.prefix, self.turn, self.sequence);
                let title = format!("{} ({})", call.name, call.environment);
                self.pending = Some((id.clone(), call));
                SessionUpdate::ToolCall(
                    WireToolCall::new(id, title).status(ToolCallStatus::Pending),
                )
            }
            AgentEvent::ModelInfo(_) | AgentEvent::ProviderStatus(_) | AgentEvent::Completed => {
                return Ok(None);
            }
        };
        Ok(Some(self.notification(update)))
    }

    fn finished(&mut self, result: ToolResult) -> acp::Result<SessionNotification> {
        self.finish_exchange(result.invocation().call(), result.outcome())
    }

    fn finish_exchange(
        &mut self,
        actual: &ToolCall,
        outcome: &ToolOutcome,
    ) -> acp::Result<SessionNotification> {
        let (id, call) = self
            .pending
            .take()
            .ok_or_else(|| internal("unsolicited tool result"))?;
        if &call != actual {
            return Err(internal("mismatched tool result"));
        }
        let (status, text) = match outcome {
            ToolOutcome::Failed { reason, .. } => (ToolCallStatus::Failed, reason.to_owned()),
            ToolOutcome::Succeeded { output } => (
                ToolCallStatus::Completed,
                output
                    .as_text()
                    .unwrap_or("Structured tool result")
                    .to_owned(),
            ),
        };
        let fields =
            ToolCallUpdateFields::new()
                .status(status)
                .content(vec![ToolCallContent::from(ContentBlock::Text(
                    TextContent::new(text),
                ))]);
        Ok(
            self.notification(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                id, fields,
            ))),
        )
    }
}
