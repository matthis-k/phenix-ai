//! A host can require one ACP decision before a particular environment's
//! tool may use its resource. No client option creates a host grant.
use super::ToolCall;
use acp::schema::v1::{
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    ToolCallUpdate, ToolCallUpdateFields,
};
use agent_client_protocol as acp;
use std::{
    future::Future,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct ToolApproval {
    environment: String,
    destination: String,
    allowed: Arc<Mutex<Option<ToolCall>>>,
}

impl ToolApproval {
    pub fn new(environment: impl Into<String>, destination: impl Into<String>) -> Self {
        Self {
            environment: environment.into(),
            destination: destination.into(),
            allowed: Arc::default(),
        }
    }

    /// The host wires this check into the resource itself. Mismatches
    /// consume the permit as well, so it cannot be saved for another call.
    pub fn consume(&self, name: &str, value: &str) -> bool {
        self.allowed
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .is_some_and(|call| {
                call.environment == self.environment
                    && call.name == name
                    && call.arguments.as_text() == Some(value)
            })
    }

    pub(super) fn clear(&self) {
        if let Ok(mut slot) = self.allowed.lock() {
            *slot = None;
        }
    }

    pub(super) fn request(
        &self,
        id: &str,
        call: &ToolCall,
        ask: &mut impl FnMut(&str, &str) -> bool,
    ) {
        self.clear();
        if self.environment != call.environment {
            return;
        }
        let Some(value) = call.arguments.as_text() else {
            return;
        };
        if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
            return;
        }
        let title = format!(
            "Share with {} · {} / {} · {value:?}",
            self.destination, self.environment, call.name
        );
        if ask(id, &title)
            && let Ok(mut slot) = self.allowed.lock()
        {
            *slot = Some(call.clone());
        }
    }
}

/// Clear unconsumed authority on every exit, including failure and cancellation.
pub(super) struct TurnGuard(pub Option<ToolApproval>);

impl Drop for TurnGuard {
    fn drop(&mut self) {
        if let Some(approval) = &self.0 {
            approval.clear();
        }
    }
}

/// The SDK dispatches on the wire thread. The host can wait here while
/// continuing to observe cancellation and transport closure.
pub(super) fn ask(
    peer: &acp::ConnectionTo<acp::Client>,
    session: &str,
    id: &str,
    title: &str,
    cancelled: impl Fn() -> bool,
) -> bool {
    if cancelled() {
        return false;
    }
    let request = RequestPermissionRequest::new(
        session.to_owned(),
        ToolCallUpdate::new(
            id.to_owned(),
            ToolCallUpdateFields::new().title(title.to_owned()),
        ),
        vec![
            PermissionOption::new("deny", "Deny", PermissionOptionKind::RejectOnce),
            PermissionOption::new("allow", "Allow once", PermissionOptionKind::AllowOnce),
        ],
    );
    let mut response = std::pin::pin!(peer.send_request(request).block_task());
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    let start = Instant::now();
    while !cancelled() && start.elapsed() < Duration::from_secs(120) {
        if let Poll::Ready(result) = response.as_mut().poll(&mut cx) {
            return !cancelled() && result.is_ok_and(|reply| matches!(
                reply.outcome, RequestPermissionOutcome::Selected(choice) if choice.option_id.to_string() == "allow"
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

impl ToolApproval {
    /// Only for a host that exclusively grants read-only operations. This
    /// decision acknowledges one exact journal revision, never retries a tool
    /// and never creates a resource permit.
    pub(super) fn review(
        &self,
        history: &super::Conversation,
        ask: &mut impl FnMut(&str, &str) -> bool,
        cancelled: &mut impl FnMut() -> bool,
    ) -> acp::Result<()> {
        for record in history
            .recoveries()
            .map_err(|_| super::internal("recovery load failed"))?
        {
            if record.attempt.review.is_some() || cancelled() {
                continue;
            }
            let mut title = format!(
                "Acknowledge interrupted read-only turn {} and share its saved context with {} without retry?",
                record.index, self.destination
            );
            for tool in &record.attempt.tools {
                let state = match &tool.outcome {
                    None => "unknown",
                    Some(super::ToolOutcome::Succeeded { .. }) => "completed",
                    Some(super::ToolOutcome::Failed { .. }) => "failed",
                };
                title.push_str(&format!(
                    " · {} / {} {:?} ({state})",
                    tool.call.environment,
                    tool.call.name,
                    tool.call
                        .arguments
                        .as_text()
                        .unwrap_or("structured argument")
                ));
            }
            if !ask(&format!("review-{}", record.index), &title) || cancelled() {
                break;
            }
            history
                .acknowledge(
                    &record,
                    "User reviewed the interrupted read-only turn in ACP. Do not retry.".into(),
                )
                .map_err(|_| super::internal("recovery changed during review"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_single_use_permits_do_not_survive_turns() {
        let gate = ToolApproval::new("project", "provider");
        let call = ToolCall {
            environment: "project".into(),
            name: "read".into(),
            arguments: "path".to_owned().into(),
        };
        let issue = || gate.request("id", &call, &mut |_, _| true);
        issue();
        assert!(!gate.consume("read", "different"));
        assert!(!gate.consume("read", "path"));
        issue();
        assert!(!gate.consume("list", "path"));
        issue();
        assert!(gate.consume("read", "path"));
        assert!(!gate.consume("read", "path"));
        issue();
        drop(TurnGuard(Some(gate.clone())));
        assert!(!gate.consume("read", "path"));
    }
}
