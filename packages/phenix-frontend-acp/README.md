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
production provider configuration and physical I/O preemption are not
implemented. The fixture ignores working-directory authority rather than
implicitly granting access. P2 uses the same frontend without special wiring.
