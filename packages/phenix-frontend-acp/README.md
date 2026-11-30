# ACP frontend

This ordinary P1 frontend contribution uses the official ACP SDK v1 protocol
types and transport. The host supplies each session's composition and
conversation, while the protocol only admits validated prompts through the
selected typed ingress. Tool updates are correlated to the native tool result.
A successful end-turn response follows durable settlement, not merely model
completion.

Run a deterministic local or additional-environment fixture using the launcher:

```sh
phenix-agent acp-fake local
phenix-agent acp-fake advanced
```

These are stdio ACP agents, not interactive terminal commands. This first
slice supports initialize, session/new, session/prompt and session/cancel.
Session histories are isolated in memory in the fixture; session/load,
physical I/O preemption is not implemented. The fixture ignores working-directory authority rather than
implicitly granting access. P2 uses the same frontend without special wiring.

For a real OpenAI model, select an explicit environment key source and a
launcher-owned private directory on Unix:

```sh
mkdir -m 700 -p "${XDG_STATE_HOME:-$HOME/.local/state}/phenix-ai/sessions"
phenix-agent acp-openai local "${XDG_STATE_HOME:-$HOME/.local/state}/phenix-ai/sessions" MODEL OPENAI_API_KEY
```

Each ACP session receives its own SQLite conversation under a newly created
private directory. No client-controlled working directory or session ID is
used as a storage path. Provider selection via ACP and real local tools are not enabled by this launcher yet.

Persistent fixtures accept an optional private session root:
```sh
phenix-agent acp-fake local /path/to/private/session-root
```

With a private root the server advertises session/load and restores committed
turns across process restart, including user messages and tool exchanges.
The root has one exclusive launcher owner (OS-released file lock); the caller
must use a trusted root and the same profile/provider configuration. Replay
reconstructs text chunks from the durable transcript, not the original packet
timing. Replay tool IDs are deterministic within replay but deliberately use
a different namespace from live IDs; cancelled turns are not persisted.
