//! Host policy for one frontend turn. Count output in UTF-8 bytes and tool
//! requests in rounds. Polling, waiting and observing captures spend no jobs.
use crate::AgentEvent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnLimits {
    pub max_output_bytes: usize,
    /// Maximum announced tool calls. Durable conversations also enforce this
    /// at dispatch, including for models that omit the announcement.
    pub max_tool_calls: usize,
    /// Consecutive jobs allowed between nonempty text deltas or tool requests.
    /// Empty deltas, metadata and auxiliary observations do not refill it.
    pub max_jobs_without_progress: usize,
    /// Optional absolute ceiling for hosts that need a scheduler-work bound.
    pub max_jobs: Option<usize>,
}

impl Default for TurnLimits {
    fn default() -> Self {
        Self {
            max_output_bytes: 2 * 1024 * 1024,
            max_tool_calls: 64,
            max_jobs_without_progress: 4096,
            max_jobs: None,
        }
    }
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
    max_jobs_without_progress: usize,
}

impl TurnBudget {
    pub(super) fn new(limits: TurnLimits) -> Self {
        Self {
            remaining: limits,
            max_jobs_without_progress: limits.max_jobs_without_progress,
        }
    }
    pub(super) fn job(&mut self) -> Result<(), TurnLimitExceeded> {
        if let Some(jobs) = &mut self.remaining.max_jobs {
            *jobs = jobs.checked_sub(1).ok_or(TurnLimitExceeded::TotalJobs)?;
        }
        self.remaining.max_jobs_without_progress = self
            .remaining
            .max_jobs_without_progress
            .checked_sub(1)
            .ok_or(TurnLimitExceeded::JobsWithoutProgress)?;
        Ok(())
    }
    pub(super) fn event(&mut self, event: &AgentEvent) -> Result<(), TurnLimitExceeded> {
        match event {
            AgentEvent::Delta(text) if !text.is_empty() => {
                self.remaining.max_output_bytes = self
                    .remaining
                    .max_output_bytes
                    .checked_sub(text.len())
                    .ok_or(TurnLimitExceeded::OutputBytes)?;
            }
            AgentEvent::ToolRequested(_) => {
                self.remaining.max_tool_calls = self
                    .remaining
                    .max_tool_calls
                    .checked_sub(1)
                    .ok_or(TurnLimitExceeded::ToolCalls)?;
            }
            _ => return Ok(()),
        }
        self.remaining.max_jobs_without_progress = self.max_jobs_without_progress;
        Ok(())
    }
}
