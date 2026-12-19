# Agent guidance

This repository owns the AI runtime, graph semantics and first-party compositions. Check client and editor consumers for protocol or package changes.

## Issues and pull requests

- Answer questions directly. Before filing, search open and closed issues and PRs in the owning and affected repositories. Reuse the matching thread.
- Report bugs and feature requests in issues with the expected outcome. For bugs, comment there with reproduction evidence and the cause or remaining uncertainty.
- Branch from verified `dev`. Open a PR to `dev` for a concrete diff. Link issues with `Refs owner/repo#N`. Keep review fixes on that PR. Report checks and gaps.
- Local work can proceed offline. Follow the [shared guide](https://github.com/matthis-k/phenix/blob/dev/CONTRIBUTING.md#from-report-to-acceptance) when publishing. Merge only with delegated authority. Keep issues open until acceptance on `main`.
- Before promotion, [reconcile documentation](https://github.com/matthis-k/phenix/blob/dev/CONTRIBUTING.md#reconcile-documentation). Squash topics into `dev` and releases into `main`. Merge `main` back into `dev` normally.

## Before changing code

- [Glossary](GLOSSARY.md): read when naming concepts, designing interfaces, or discussing domain behavior. Use its terms in code and conversation. Check proposed definitions against the code and resolve contradictions before editing the glossary.
- [Foundation specification](docs/fbp-design.md): read when changing library boundaries, graph semantics, host authority, lifecycle, or agent composition. Update the affected requirement when intent changes.
- [CI operations](docs/infrastructure.md): read when changing Nix checks, dependencies, or GitHub workflows.

- Prefer maintained upstream Rust crates for standard protocols throughout the project (including HTTP, SSE, JSON-RPC, ACP, OAuth, SSH, and provider API SDKs). Keep protocol dependencies at their adapters; preserve Phenix-owned contracts, authority, cancellation, and lifecycle. Before introducing a handwritten protocol implementation, document why suitable crates cannot satisfy the required behavior. Test the replacement against the existing contracts and remove the superseded implementation rather than retaining a fallback.

## Documentation

- Put API contracts, invariants, examples, and local rationale in the owning Rust code. Prefer doctests and regression tests for examples and guarantees.
- Keep durable requirements in the foundation specification and domain definitions in the glossary. Read existing material before adding a file. Replace obsolete text and link to Git history for historical context.
- Keep requirements and investigation findings on issues, review implementation choices in PRs and store verification logs and benchmark samples in CI artifacts. Do not commit progress ledgers or acceptance diaries.
- Write for lookup: use the canonical term, exact symbol, short sentences, and descriptive links. Give each document one purpose. Keep task-specific detail behind a pointer. Store facts that require judgment, not facts an agent can read from source or configuration.
- Use an architecture decision record only for a costly, surprising choice between real alternatives. Keep the central requirement authoritative and link to the decision.

Before completing a change, check every affected contract against its source or test. Remove superseded references and duplicate descriptions. Run the applicable checks from the flake; report any you could not run in the PR.

When editing documentation, apply [writing-for-agents](https://github.com/mattpocock/skills/tree/main/skills/productivity/writing-for-agents), [domain-modeling](https://github.com/mattpocock/skills/tree/main/skills/engineering/domain-modeling), and [technical-writing](https://github.com/cursor/plugins/tree/main/pstack/skills/technical-writing), including its [unslop](https://github.com/cursor/plugins/tree/main/pstack/skills/unslop) pass.

## Code review

For Rust changes, apply the [Phenix quality guide](https://github.com/matthis-k/phenix/blob/dev/docs/code-quality.md).
Keep product policy in plugins and protocol details in adapters. Trace cancellation and failure through the public contract before generalizing it.
Use the `code-quality` artifact to investigate warnings. Its findings are advisory.
