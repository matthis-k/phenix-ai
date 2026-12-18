# Contributing to Phenix AI

See the [shared Phenix guide](https://github.com/matthis-k/phenix/blob/dev/CONTRIBUTING.md#from-report-to-acceptance)
for reports and review. Search open and closed issues and PRs before filing.
Use an issue for a bug or feature request. Describe the outcome you need.
An example is enough to start.

For a concrete change, branch from verified `dev` and target `dev` in the PR.
Link relevant issues, explain what changed and report checks and gaps.
Keep feedback on the same PR. See [integration and releases](https://github.com/matthis-k/phenix/blob/dev/CONTRIBUTING.md#work-in-parallel).

## Phenix AI-specific checks

Read [AGENTS.md](AGENTS.md), the [foundation specification](docs/fbp-design.md), and the [CI operations guide](docs/infrastructure.md) before changing architecture or infrastructure. Keep the kernel responsible for generic execution and plugins responsible for domain behavior and authoritative live state. Prefer maintained protocol crates at adapter boundaries. Verify the affected contract, authority and lifecycle semantics, including cancellation, failure, recovery and selected product compositions. For a replacement, verify the release and downstream package contracts before switching the baseline; do not retain parallel compatibility implementations merely to split the work.
