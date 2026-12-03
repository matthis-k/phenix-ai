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
The default fixture has in-memory history; persistent fixtures support session/load.
Physical I/O preemption is not implemented. The fixture ignores working-directory authority rather than
implicitly granting access. P2 uses the same frontend without special wiring.

Clients normally render their own live prompts. A client that wants the
runtime to render only admitted prompts can opt in by sending
`clientCapabilities._meta["io.github.matthis-k.phenix-ai/liveUserMessage"] = true` in
`initialize`. If the agent confirms the same key under
`agentCapabilities._meta`, it sends one decoded `user_message_chunk` before
the first assistant or tool update. Replay includes user messages with or
without this opt-in.

For a real OpenAI model, select an explicit credential source and a
launcher-owned private directory on Unix:

```sh
mkdir -m 700 -p "${XDG_STATE_HOME:-$HOME/.local/state}/phenix-ai/sessions"
phenix-agent acp-openai local "${XDG_STATE_HOME:-$HOME/.local/state}/phenix-ai/sessions" MODEL env:OPENAI_API_KEY
```

Each ACP session receives its own SQLite conversation under a newly created
private directory. No client-controlled working directory or session ID is
used as a storage path. Provider selection via ACP is not enabled; local file tools require explicit grants.

Persistent fixtures accept an optional private session root:
```sh
phenix-agent acp-fake local /path/to/private/session-root
```

With a private root the server advertises session/load and restores committed
turns across process restart, including user messages and tool exchanges.
The root has one exclusive launcher owner (OS-released file lock); the caller
must use a trusted root and the same profile/provider configuration. Replay
reconstructs text chunks from the durable transcript, not the original packet
timing. Replay tool IDs are deterministic within replay and have a separate
namespace from live IDs. Interrupted attempts retain the last durable tool
boundary. Inspect tool-bearing interruptions with `phenix-agent recovery list`
and acknowledge the inspected revision before sending a new prompt.

ACP and native turns share the launcher's [turn limits](../phenix-agent-cli/README.md#turn-limits).

### Host-granted local tools

The terminal and ACP OpenAI launchers accept optional `alias=/absolute/file`
arguments after the key environment variable. The read-text plugin is selected
only when grants are supplied; it receives pre-opened regular file handles
and a 128 KiB read bound. The model sees aliases, not the configured paths.
The launcher configuration and its filesystem paths must be trusted.

```sh
phenix-agent acp-openai local /private/session-root MODEL env:OPENAI_API_KEY notes=/absolute/notes.txt
```

The deterministic `acp-read-fixture notes=/absolute/notes.txt` entrypoint
exercises real file reads through ACP without using a network provider.
This slice does not grant arbitrary directory traversal, writes or shell execution.

Each open ACP session has its own turn driver and owned-job worker. A second
prompt in the same session receives a busy response. Another session can open,
replay and complete its prompt while a native callback is blocked. Cancellation
is scoped to the requested session. A running callback may finish after the
cancellation response, and its own session can wait for it.

Session creation and load resolve the client directory through the host.
Replay requires the stored [session binding](../phenix-agent-cli/README.md#restoring-a-conversation).

The credential source syntax and management commands are shared with the native launcher; see its README. No secret is accepted through ACP prompt content.

OpenRouter uses `acp-openrouter` with the same launcher argument shape and an explicitly selected OpenRouter credential. See the native launcher README for protocol limits.
