# Maintain Nix CI

The flake's `checks.x86_64-linux` defines the check inventory. List the current checks with `nix flake show`. The pinned `phenix-flake-ci` discovers that inventory; `ci/flake-check-config.nix` controls scheduling.

## Dependency reuse

Each Rust check receives only its transitive Cargo path-dependency source
closure, including dev/build dependencies. Workspace members are narrowed in
a generated root manifest. Offline Cargo metadata prunes local lock records
before locked commands execute; registry dependencies come exclusively from
the shared `importCargoLock` vendor derivation. Tests use the debug profile;
only the smoke artifact uses the release profile. Compiled Cargo target
directories are not shared across independent checks. The vendor derivation
is shared, but this is not a claim of shared compiled Rust dependencies.

New explicit workspace members and direct path dependencies are discovered
from Cargo manifests, including new shared schema and integration crates.
The dependency reader expects direct dependency tables. Extend it before adding target-specific or inherited workspace dependencies.
Fixtures are retained without an extension allowlist. All nested `target`
and `.git` directories are excluded. Root documentation does not enter Rust source closures. Documentation inside a crate can affect that crate's checks. Shared lockfile changes conservatively invalidate
Rust checks. Changes to another member's manifest only affect checks whose
closure or generated workspace policy actually changes.

Run `python3 ci/verify-invalidation.py` to compare real derivation paths after
isolated source mutations. It never edits the working tree. The test verifies
documentation independence and graph/storage source isolation.

## Launcher plugin selection

`nix/agent-plugins.nix` implements the `plugins` override of `phenix-agent`. The
`agent-plugins` check builds a trimmed selection with an outside data plugin and
the outside crate in `verification/agent-plugin`, in the debug profile. That
crate locks one package the workspace lacks; keep it that way so the check
covers lock merging. See [the override's usage](../packages/phenix-agent-cli/README.md#select-plugins-with-nix).

## What runs when

The [lifecycle](https://github.com/matthis-k/phenix-flake-ci/blob/dev/docs/lifecycle.md#how-much-ci-runs) sets how much CI each stage runs. Here:

- **PRs** run the source checks, every flake check except the `deferredChecks` in `ci/flake-check-config.nix` and, for the paths they touch, the concurrency and provider acceptance workflows (`fbp-q5-*`, `fbp-provider-sdk`).
- **Pushes to `dev`** run every flake check on the remote builders, and the benchmarks for the paths they touch. Promotion to `main` requires every one of these runs to pass.
- **Before merging a risky change**, run the CI workflow or a benchmark manually on the branch. Manual runs are always full.

## Regenerate the workflow

`ci/maintenance.nix` declares the source checks and how CI builds the flake
checks; see [CI for a Phenix repository](https://github.com/matthis-k/phenix-flake-ci/blob/dev/docs/ci.md).
After changing the
declaration or the phenix-flake-ci pin, regenerate the workflow:

```sh
nix eval --raw .#packages.x86_64-linux.phenix-maintenance.phenixMaintenance.ci.github.workflow \
  > .github/workflows/ci.yml
```

The `workflow-sync` source check fails when the two differ.

## Run checks locally

Run the relevant checks:

```sh
nix flake check
nix build .#kernel-smoke
./result/bin/kernel-smoke
nix shell --inputs-from path:. nixpkgs#python3 -c python3 ci/verify-invalidation.py
```

For newly created, untracked infrastructure files, use `path:.` instead of
`.` while evaluating locally; Git flakes do not include untracked files.
