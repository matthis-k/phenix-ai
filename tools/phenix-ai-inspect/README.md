# phenix-ai-inspect

Operates Phenix AI from outside, over ACP, and shows what it did. An agent
drives it through MCP. CI plays the scenario files such sessions leave behind,
without a model.

Phenix AI always runs with the offline provider, in a temporary workspace, and
without the caller's environment. That is why a step may allow a permission
request: nothing real is behind it. Real providers and projects are out of reach.

## MCP server

`.mcp.json` offers it to agents started in this repository. Run
`nix build .#phenix-ai-inspect` once before; the first build includes Phenix AI.
Restart the server to pick up a change. For a faster loop, point it at a Cargo
build:

```console
nix run .#phenix-ai-inspect -- --agent target/debug/phenix-agent
```

| Tool | Purpose |
|---|---|
| `start` | Choose the profile, files, limits and durability |
| `act` | Run steps, stop at the first failure, return the state |
| `inspect` | The state, the compiled network, or every ACP event |
| `save_scenario` | Write the session to `scenarios/`, after two fresh runs reproduced it |
| `replay_scenario` | Run a file as CI does |

## Files

```json
{
  "version": 1,
  "name": "permission-denied",
  "description": "A denied read reveals nothing",
  "start": {"profile": "advanced", "files": {"sample.txt": "secret"}},
  "steps": [
    {"do": "prompt", "text": "read", "permission": "deny"},
    {"do": "expect", "state": {"tools.0.status": "failed", "answer": {"not": {"contains": "secret"}}}}
  ]
}
```

Steps are `prompt` (`text`, `permission`: `deny`, `allow` or `cancel`),
`restart`, which kills the process and needs `"durable": true`, and `expect`.
Any step takes a `note`. Unknown fields are errors, and a file needs at least
one `expect`.

`expect` compares paths in the state with a value or with the rules `at_least`,
`at_most`, `contains` and `not`. The state holds `stop`, `error`, `answer`,
`tools` and `permissions` of the last turn, `turns`, what a restart `replayed`,
and the process paths of the `graph`.

Play files with `phenix-ai-inspect --agent PATH --scenario FILE`.

A saved scenario records what Phenix AI did, which may be the bug. Whoever adds
one decides that its expectations are right.
