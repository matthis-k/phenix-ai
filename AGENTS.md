# Agent instructions

## Reports and changes

This repository owns the AI runtime, graph semantics, and first-party compositions. Check client and editor consumers before changing a package or protocol.

- Before filing or editing, read the [shared guide](https://github.com/matthis-k/phenix/blob/dev/CONTRIBUTING.md) and local requirements. Check actual ownership. Search open and closed issues and PRs across the owner and consumers. Return the canonical link and next step.
- Track an actionable problem and acceptance on the issue. Propose a concrete diff against `dev` with `Refs owner/repo#N`. Use the guide's engineering practices and verify affected behavior.
- Before a checkpoint, [review documentation](https://github.com/matthis-k/phenix/blob/dev/CONTRIBUTING.md#reconcile-documentation) against the selected revisions.
- If the link fails, read `CONTRIBUTING.md` from a verified local checkout of `matthis-k/phenix` at `dev`. If unavailable, report the gap, continue local investigation and defer filing or promotion until you can check the policy.

## Before changing code

- [Contribution guidelines](CONTRIBUTING.md): follow the issue, branch, PR, verification and integration workflow. User reports belong in issues.

- [Glossary](GLOSSARY.md): read when naming concepts, designing interfaces, or discussing domain behavior. Use its terms in code and conversation. Check proposed definitions against the code and resolve contradictions before editing the glossary.
- [Foundation specification](docs/fbp-design.md): read when changing library boundaries, graph semantics, host authority, lifecycle, or agent composition. Update the affected requirement when intent changes.
- [CI operations](docs/infrastructure.md): read when changing Nix checks, dependencies, or GitHub workflows.

- Prefer maintained upstream Rust crates for standard protocols throughout the project (including HTTP, SSE, JSON-RPC, ACP, OAuth, SSH, and provider API SDKs). Keep protocol dependencies at their adapters; preserve Phenix-owned contracts, authority, cancellation, and lifecycle. Before introducing a handwritten protocol implementation, document why suitable crates cannot satisfy the required behavior. Test the replacement against the existing contracts and remove the superseded implementation rather than retaining a fallback.

## Documentation

- Put API contracts, invariants, examples, and local rationale in the owning Rust code. Prefer doctests and regression tests for examples and guarantees.
- Keep durable requirements in the foundation specification and domain definitions in the glossary. Read existing material before adding a file. Replace obsolete text and link to Git history for historical context.
- Put proposals, alternatives, and reviews in PR discussions, remaining tasks in issues, and verification logs and benchmark samples in CI artifacts. Do not commit progress ledgers or acceptance diaries.
- Write for lookup: use the canonical term, exact symbol, short sentences, and descriptive links. Give each document one purpose. Keep task-specific detail behind a pointer. Store facts that require judgment, not facts an agent can read from source or configuration.
- Use an architecture decision record only for a costly, surprising choice between real alternatives. Keep the central requirement authoritative and link to the decision.

Before completing a change, check every affected contract against its source or test. Remove superseded references and duplicate descriptions. Run the applicable checks from the flake; report any you could not run in the PR.

When editing documentation, apply [writing-for-agents](https://github.com/mattpocock/skills/tree/main/skills/productivity/writing-for-agents), [domain-modeling](https://github.com/mattpocock/skills/tree/main/skills/engineering/domain-modeling), and [technical-writing](https://github.com/cursor/plugins/tree/main/pstack/skills/technical-writing), including its [unslop](https://github.com/cursor/plugins/tree/main/pstack/skills/unslop) pass.
