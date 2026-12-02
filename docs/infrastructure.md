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

## Nix store cache

The shared Actions cache groups snapshots by Nix system and CI strategy,
not lockfile contents. The pinned planner hashes the configured key files
(an empty list here), strategy and strategy options. The reusable matrix
workflow appends the commit SHA to the primary key and restores compatible
prefixes. This preserves a distinct save key for each commit while allowing
unchanged Nix store paths to be reused across Cargo and flake lock changes.
Exact derivation/output paths and exact-head acceptance evidence remain
mandatory; restoring a snapshot is not a successful check.

GitHub's branch-scoped cache visibility still applies: a PR can restore a
visible base/default-branch snapshot, but cannot publish into that branch's
cache or read an unrelated sibling PR cache. The current matrix writer has no
explicit prebuild targets and the shards restore read-only, so the policy
alone does not establish a warm-cache speedup. Measure restored paths,
archive transfer and actual build work before claiming an improvement.
Revise `cache.keyPrefix` deliberately for incompatible store policies.

## Regenerate the workflow

Read the pinned [CI backend documentation](https://github.com/matthis-k/phenix-flake-ci/blob/e83c6029afc0140a242ae8240dbff6efe5979725/docs/ci-backends.md) and [flake CI README](https://github.com/matthis-k/phenix-flake-ci/blob/e83c6029afc0140a242ae8240dbff6efe5979725/README.md) before changing the workflow.

`lib.flakeCiWorkflow` uses the documented `mkFlakeCiWorkflow` API with the
locked input's `rev` for both reusable-workflow references. After changing
the policy or pin, regenerate `.github/workflows/flake-ci.yml` from
`nix eval --raw .#lib.flakeCiWorkflow`. The workflow synchronization check
guards against drift. No remote builders or credentials are configured.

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
