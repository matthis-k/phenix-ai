//! Host policy for one frontend turn. Count output in UTF-8 bytes and tool
//! requests in rounds. Polling, waiting and observing captures spend no jobs.
use crate::AgentEvent;

/// Each host-selected ceiling applies independently. The default has no run budget.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnLimits {
    pub max_output_bytes: Option<usize>,
    /// Maximum announced tool calls. Durable conversations also enforce this
    /// at dispatch, including for models that omit the announcement.
    pub max_tool_calls: Option<usize>,
    /// Consecutive jobs allowed between nonempty text deltas or tool requests.
    /// Empty deltas, metadata and auxiliary observations do not refill it.
    pub max_jobs_without_progress: Option<usize>,
    /// Optional absolute ceiling for hosts that need a scheduler-work bound.
    pub max_jobs: Option<usize>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TurnLimitExceeded {
    OutputBytes,
    ToolCalls,
    JobsWithoutProgress,
    TotalJobs,
}
impl TurnLimitExceeded {
    /// Recover the primary limit across driver and graph failure boundaries.
    /// Inspect only these known wrappers so unrelated plugin errors stay opaque.
    pub fn from_error<'a>(mut error: &'a (dyn std::error::Error + 'static)) -> Option<&'a Self> {
        while error.is::<super::TurnFailure>() || error.is::<phenix_graph::Failure>() {
            error = error.source()?;
        }
        error.downcast_ref()
    }
}
impl std::fmt::Display for TurnLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::OutputBytes => "turn output byte limit exceeded",
            Self::ToolCalls => "turn tool call limit exceeded",
            Self::JobsWithoutProgress => "turn job limit exceeded without model progress",
            Self::TotalJobs => "turn step budget exhausted",
        })
    }
}
impl std::error::Error for TurnLimitExceeded {}

pub(super) struct TurnBudget {
    remaining: TurnLimits,
    max_jobs_without_progress: Option<usize>,
}

impl TurnBudget {
    pub(super) fn new(limits: TurnLimits) -> Self {
        Self {
            remaining: limits,
            max_jobs_without_progress: limits.max_jobs_without_progress,
        }
    }
    pub(super) fn job(&mut self) -> Result<(), TurnLimitExceeded> {
        spend(
            &mut self.remaining.max_jobs,
            1,
            TurnLimitExceeded::TotalJobs,
        )?;
        spend(
            &mut self.remaining.max_jobs_without_progress,
            1,
            TurnLimitExceeded::JobsWithoutProgress,
        )
    }
    pub(super) fn event(&mut self, event: &AgentEvent) -> Result<(), TurnLimitExceeded> {
        match event {
            AgentEvent::Delta(text) if !text.is_empty() => {
                spend(
                    &mut self.remaining.max_output_bytes,
                    text.len(),
                    TurnLimitExceeded::OutputBytes,
                )?;
            }
            AgentEvent::ToolRequested(_) => {
                spend(
                    &mut self.remaining.max_tool_calls,
                    1,
                    TurnLimitExceeded::ToolCalls,
                )?;
            }
            _ => return Ok(()),
        }
        self.remaining.max_jobs_without_progress = self.max_jobs_without_progress;
        Ok(())
    }
}

fn spend(
    remaining: &mut Option<usize>,
    amount: usize,
    exceeded: TurnLimitExceeded,
) -> Result<(), TurnLimitExceeded> {
    if let Some(left) = remaining {
        *left = left.checked_sub(amount).ok_or(exceeded)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolCall;

    #[test]
    fn opting_into_one_ceiling_leaves_the_other_counters_disabled() {
        let mut budget = TurnBudget::new(TurnLimits {
            max_jobs: Some(5_001),
            ..Default::default()
        });
        for _ in 0..5_000 {
            budget.job().unwrap();
        }
        let call = AgentEvent::ToolRequested(ToolCall {
            name: "echo".into(),
            environment: "local".into(),
            arguments: "data".into(),
        });
        for _ in 0..65 {
            budget.event(&call).unwrap();
        }
        budget
            .event(&AgentEvent::Delta("a".repeat(2 * 1024 * 1024 + 1)))
            .unwrap();
        budget.job().unwrap();
        assert_eq!(budget.job(), Err(TurnLimitExceeded::TotalJobs));
    }
}
