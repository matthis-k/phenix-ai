# Contributing to Phenix AI

Search open and closed issues and PRs before filing. Report bugs and feature
requests as the [shared guide](https://github.com/matthis-k/phenix/blob/dev/CONTRIBUTING.md#from-report-to-acceptance) describes. For a concrete change, open a
PR against `dev` following the [branch and pin lifecycle](https://github.com/matthis-k/phenix-flake-ci/blob/dev/docs/lifecycle.md).

## Phenix AI-specific checks

Read [AGENTS.md](AGENTS.md), the [foundation specification](docs/fbp-design.md), and the [CI operations guide](docs/infrastructure.md) before changing architecture or infrastructure. Keep the kernel responsible for generic execution and plugins responsible for domain behavior and authoritative live state. Prefer maintained protocol crates at adapter boundaries. Verify the affected contract, authority and lifecycle semantics, including cancellation, failure, recovery and selected product compositions. For a replacement, verify the release and downstream package contracts before switching the baseline; do not retain parallel compatibility implementations merely to split the work.
