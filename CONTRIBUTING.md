# Contributing to Phenix

## Development workflow

These rules apply equally to human and AI contributors. Issues track problems, requirements, decisions and outstanding work; branches isolate development and experimentation; commits organize implementation steps; pull requests (PRs) review, verify and integrate changes; milestones group issues toward larger objectives and releases. Keep `main` as the authoritative development baseline.

## Issue usage guide

### When to create issues

Create issues for user reports and feedback, bugs and regressions, feature requests and requirements, architectural changes and investigations, experimental features, technical debt and deferred improvements, and significant performance or usability problems. Search existing issues first; avoid duplicates and unnecessary issues for trivial, immediately resolved changes.

### User reports

Treat maintainer and other user reports as issues, not merely conversational feedback or PR comments.

- Record every actionable finding and preserve the original requirements and observations.
- Split reports containing independent findings into sub-issues under a tracking issue; link existing issues instead of creating duplicates.
- Record reproduction steps, screenshots, measurements, tested revision and relevant environment details where available.
- Distinguish confirmed defects from suspected causes. Do not silently discard, reinterpret or mark unresolved findings as completed.
- If a report concerns an existing unmerged PR, link the issue and correct the implementation within that PR.

### Issue structure and management

Each substantive issue should contain the problem and motivation, expected outcome, actual behavior where applicable, requirements and constraints, acceptance criteria, scope and non-goals, dependencies and blockers, and related issues, PRs and evidence.

- Maintain one distinct objective per actionable issue. Use parent issues and sub-issues for complex objectives, milestones for release coordination and labels for categorization.
- Record significant decisions and scope changes; keep the issue description current.
- Track deferred findings as separate issues rather than losing them in PR discussions.
- Close an issue only after its acceptance criteria are satisfied, its implementation is integrated into `main`, and required verification is complete. If physical user testing is required, keep the issue open until that verification is completed.
- Use `Refs #123` for partial implementations and `Closes #123` only when merging the PR fully resolves the issue without outstanding acceptance requirements.
- Document explicitly rejected, abandoned or superseded issues.

## Pull request usage guide

### When to create a PR

Create a PR for a meaningful, cohesive implementation that can be reviewed and safely integrated. Before opening one, search related issues and existing PRs, establish semantic scope, identify genuine dependencies and define verification requirements. Every substantive PR must reference its corresponding issues.

### Scope and size

- Optimize for reviewability, correctness and cohesion.
- Include implementation, tests, documentation and necessary corrections. Use commits for individual implementation increments; separate unrelated work.
- Prefer approximately 100–400 changed lines where practical. Reconsider decomposition above 800 lines; explain why changes exceeding 1,000 lines should remain together.
- These thresholds are guidance, not hard limits. Generated code, mechanical migrations and inherently cohesive changes warrant exceptions.
- Write descriptive commits; preserve meaningful history and do not rewrite shared branch history without coordination.

### Existing PRs

- Correct implementation defects, review findings, CI failures and missing tests or documentation in the originating unmerged PR.
- Reopen suitable closed, unmerged PRs when appropriate. Avoid replacement PRs and overlapping implementations.
- Create separate corrective PRs for defects discovered after merging.

### Branching and stacking

- Branch from the latest `main` by default; develop independent changes on independent branches.
- Stack PRs only for genuine technical dependencies. Keep stacks short and explicitly document dependencies.
- Ensure every layer has a meaningful purpose and appropriate verification; integrate completed layers promptly in dependency order.
- Avoid introducing unnecessary compatibility mechanisms solely to facilitate decomposition.

### Complex and experimental development

Complex experimental features may use a dedicated development branch and one draft PR.

During exploration:

- Maintain a tracking issue with objectives and acceptance criteria.
- Use commits for experiments, prototypes and iterations.
- Record important architectural decisions and rejected approaches.
- Avoid premature PR decomposition.

Once stabilized:

- Remove experimental leftovers and review architectural boundaries.
- Decompose into cohesive, independently mergeable PRs where practical.
- Use a single larger PR with structured commits and a review guide when decomposition would compromise correctness or reviewability.

Experimental branches must not become indefinite parallel development baselines.

### PR descriptions

Every substantive PR should document purpose and linked issues, implementation summary, architectural decisions, dependencies, verification results, known limitations, breaking changes and relevant security or performance implications. Keep descriptions accurate as implementations evolve.

### Verification and review

- Include tests for changed behavior and regression tests for defects.
- Verify affected architectural boundaries; provide benchmark evidence for performance claims and visual evidence for relevant UI changes.
- Verify CI against the exact revision intended for merging and disclose checks that could not be performed.
- Resolve blocking review findings. Never weaken verification merely to obtain passing CI.
- Passing CI is necessary but does not independently establish correctness.

### Merging and integration

- Keep incomplete work in draft PRs. Merge completed and verified changes promptly, subject to repository review and acceptance gates.
- Integrate prerequisites before dependents. Preserve meaningful commit history and necessary ancestry.
- Verify inclusion before closing superseded PRs; keep unresolved requirements tracked as issues.
- Do not use open PRs as a substitute for issue tracking.

## Decision guide

| Situation | Action |
| --- | --- |
| User reports a problem or requests a feature | Create or update issue |
| Report contains multiple findings | Tracking issue and sub-issues |
| Investigate an uncertain approach | Research issue and experimental branch |
| Implement an independent change | PR |
| Implement a dependent change | Stacked PR |
| Iterate on implementation | Commit |
| Correct an unmerged implementation | Update existing PR |
| Discover an unrelated defect | Separate issue |
| Fix a merged defect | Corrective PR linked to issue |
| Defer a requirement | Keep or create an issue |
| Complete verified implementation | Merge PR subject to acceptance gates |
| Satisfy all acceptance criteria | Close issue |

**Guiding principle:** Track work through issues, explore through branches, iterate through commits, review through pull requests, and integrate through main.

## Phenix AI-specific checks

Read [AGENTS.md](AGENTS.md), the [foundation specification](docs/fbp-design.md), and the [CI operations guide](docs/infrastructure.md) before changing architecture or infrastructure. Keep the kernel responsible for generic execution and plugins responsible for domain behavior and authoritative live state. Prefer maintained protocol crates at adapter boundaries. Verify the affected contract, authority and lifecycle semantics, including cancellation, failure, recovery and selected product compositions. For a replacement, verify the release and downstream package contracts before switching the baseline; do not retain parallel compatibility implementations merely to split the work.
