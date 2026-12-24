//! Failures that the user can fix. Provider response text never reaches them.
use phenix_agent::model::ModelProblem;

pub(crate) const SIGN_IN: ModelProblem =
    ModelProblem("The provider did not accept this account. Sign in again, then send again.");
pub(crate) const NO_MODEL: ModelProblem =
    ModelProblem("This account cannot use this model. Choose another model.");
pub(crate) const LIMITED: ModelProblem = ModelProblem(
    "This account reached its usage limit. Choose another model or account, or wait until it resets.",
);
pub(crate) const TOO_LONG: ModelProblem =
    ModelProblem("The conversation is too long for this model. Start a new one.");
