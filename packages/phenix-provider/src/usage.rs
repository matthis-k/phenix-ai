//! Opt-in usage reports: how much of its limits an account has left.
use crate::ObservationContext;
use phenix_agent::model::status::QuotaWindow;
use phenix_graph::Failure;

/// Reads the limits of the selected account, without inference. A connection
/// that declares no reporter has unknown usage, which is not the same as none.
///
/// Leave out every limit whose use the provider did not state. An empty list
/// means that no limit applies to this account.
pub trait UsageReporter: Send + Sync {
    fn report(&self, context: ObservationContext<'_>) -> Result<Vec<QuotaWindow>, Failure>;
}

/// Whole units left, for [`QuotaWindow::remaining`]. Rounds down, but never to
/// zero: zero means that the limit is reached.
///
/// ```
/// # use phenix_provider::units_left;
/// assert_eq!(units_left(60.9), 60);
/// assert_eq!(units_left(0.4), 1);
/// assert_eq!(units_left(-3.0), 0);
/// ```
pub fn units_left(left: f64) -> u64 {
    if left > 0.0 {
        (left.floor() as u64).max(1)
    } else {
        0
    }
}

/// Unix seconds of an RFC 3339 time, as providers state a reset.
///
/// ```
/// # use phenix_provider::unix_time;
/// assert_eq!(unix_time("2026-12-26T05:00:00+00:00"), Some(1_798_261_200));
/// assert_eq!(unix_time("tomorrow"), None);
/// ```
pub fn unix_time(time: &str) -> Option<u64> {
    let time: jiff::Timestamp = time.parse().ok()?;
    time.as_second().try_into().ok()
}
