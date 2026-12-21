# ACP frontend

This shared frontend contribution uses the official ACP SDK v1 protocol
types and transport. The host supplies each session's composition and
conversation, while the protocol only admits validated prompts through the
selected typed ingress. Tool updates are correlated to the native tool result.
A successful end-turn response follows durable settlement, not merely model
completion.

Run a deterministic local or additional-environment fixture using the launcher:

```sh
phenix-agent run --frontend acp --profile local --provider fake --ephemeral
phenix-agent run --frontend acp --profile advanced --provider fake --ephemeral
```

These are stdio ACP agents, not interactive terminal commands. This first
slice supports initialize, session/new, session/prompt and session/cancel.
The default fixture has in-memory history; persistent fixtures support session/load.
The working directory identifies the workspace. It does not grant filesystem access.
The [Advanced launcher](../phenix-agent-cli/README.md#advanced-acp-on-linux)
uses the same ACP frontend for real providers.

A managed Advanced host advertises the project environment, tool names,
approval mode and recent turn count in
`agentCapabilities._meta["io.github.matthis-k.phenix-ai/advanced"]`.
The host requests a one-time decision through `session/request_permission`
before a project tool can open its target. Dismissal, timeout and unknown
choices grant nothing. A separate review of an interrupted read-only turn
can authorize continuation without repeating the call.

An Advanced end-turn response reports completed and failed tool counts and
the last reported input and output token counts under
`_meta["io.github.matthis-k.phenix-ai/turn"]`. Missing token counts are null.
These observations cover the live turn. Replay never repeats a request.

For a real OpenAI model, select an explicit credential source and a
launcher-owned private directory on Unix:

```sh
mkdir -m 700 -p "${XDG_STATE_HOME:-$HOME/.local/state}/phenix-ai/sessions"
phenix-agent run --frontend acp --profile local --provider openai \
  --connection api --protocol chat-completions --model MODEL \
  --credential env:OPENAI_API_KEY --session-root "${XDG_STATE_HOME:-$HOME/.local/state}/phenix-ai/sessions"
```

Each ACP session receives its own SQLite conversation under a newly created
private directory. No client-controlled working directory or session ID is
used as a storage path. The local profile fixes the provider at launch and requires explicit file grants.

Persistent fixtures accept an optional private session root:
```sh
phenix-agent run --frontend acp --profile local --provider fake --session-root /path/to/private/session-root
```

With a private root the server advertises `session/load` and restores committed
turns across process restart, including user messages and tool exchanges.
Use a trusted root. An OS-released lock limits each root to one launcher.
The launcher checks the [durable session binding](../phenix-agent-cli/README.md#restore-a-preselected-session)
before replay, even when the session is already open. Replay
reconstructs text chunks from the durable transcript, not the original packet
timing. Replay tool IDs are deterministic within replay and have a separate
namespace from live IDs. Interrupted attempts retain the last durable tool
boundary. Each recovery summary has a separate ACP message ID and carries
`_meta["io.github.matthis-k.phenix-ai/recovery"] = true`. Display it as a
journal notice, separate from the model's answer.
Inspect tool-bearing interruptions with `phenix-agent recovery list --database PATH`
and acknowledge the inspected revision before sending a new prompt.

ACP and native turns share the launcher's [turn limits](../phenix-agent-cli/README.md#turn-limits).

### Live user-message projection

The optional ACP capability `io.github.matthis-k.phenix-ai/liveUserMessage`
is negotiated through initialize client/agent capability metadata. When both
peers accept it, the host emits one user-message chunk after live turn
admission, before assistant or tool notifications. Ordinary clients receive
no live user echo. Durable replay always emits committed user messages.
The choice is fixed by the first successful initialization; no credential
or tool authority is implied.

### Host-granted local tools

The terminal and ACP OpenAI launchers accept optional `--file alias=/absolute/file`
options. The read-text plugin is selected
only when grants are supplied; it receives pre-opened regular file handles
and a 128 KiB read bound. The model sees aliases, not the configured paths.
The launcher configuration and its filesystem paths must be trusted.

```sh
phenix-agent run --frontend acp --profile local --provider openai \
  --connection api --protocol chat-completions --model MODEL \
  --credential env:OPENAI_API_KEY --session-root /private/session-root --file notes=/absolute/notes.txt
```

The deterministic `run --frontend acp --profile read-fixture --provider fake --ephemeral --file notes=/absolute/notes.txt` entrypoint
exercises real file reads through ACP without using a network provider.
This slice does not grant arbitrary directory traversal, writes or shell execution.

Each open ACP session owns one prompt slot and one bounded native job worker.
Other sessions can run prompts while one session waits for a job or approval.
A cancellation retires the request without waiting for a blocked job to
return. Stale completions and their resources are disposed on the worker;
queued cancelled jobs are skipped. A running native callback or remote
operation is not forcibly stopped, and subsequent work in that session can wait for it.

The credential source syntax and management commands are shared with the native launcher; see its README. No secret is accepted through ACP prompt content.

OpenRouter uses `--provider openrouter` with the same launcher argument shape and an explicitly selected OpenRouter credential. See the native launcher README for protocol limits.
