# Native agent executable

Build with `nix build .#phenix-agent` or `cargo build -p phenix-agent-cli`.

The native line-oriented frontend reads one prompt per line and writes streaming
text to stdout. A newline is written only after successful settlement and
conversation append. Errors terminate the process; previously streamed output
and tool effects are not rolled back. It is not a machine framing protocol.

Offline smoke (both profiles use the ordinary composed loop and a deterministic
tool roundtrip, not a live remote environment):

```sh
printf 'hello\n' | ./result/bin/phenix-agent fake local :memory:
printf 'hello\n' | ./result/bin/phenix-agent fake advanced :memory:
```

Real OpenAI text inference uses an explicitly selected model, existing
credential source and conversation SQLite path:

```sh
./result/bin/phenix-agent openai local ./conversation.sqlite MODEL env:OPENAI_API_KEY
```

Use a private directory for the database; it contains plaintext prompts and
responses. Use `:memory:` for ephemeral history. One process should own each
database. The real-provider mode has no tool grants by default, no remote
environment, and no automatic credential fallback. Provider access is billed
according to the configured API account, not a ChatGPT subscription.

The terminal frontend remains synchronous. The independent ACP frontend uses
the same native turn and conversation contracts, not terminal text parsing.

### Turn limits

Both frontends accept host limits before the command. For example,
`phenix-agent --max-tool-calls=8 --max-output-bytes=65536 acp-fake local`
allows eight tool calls and 64 KiB of assistant text per turn. Set
`--max-tool-calls=0` for text-only turns.

All four turn limits are off by default. Each flag enables only its own limit.
Use `--max-jobs-without-progress=N` to cap consecutive jobs between nonempty
text deltas or tool requests, and `--max-jobs=N` for an absolute job ceiling.
Zero is an active turn limit. A new turn receives a fresh budget. The launcher
applies no default ceiling to the number or size of journaled turns.

For a real provider, independently enable a positive completion-token ceiling,
request or response byte budget, or transfer deadline with `--provider-max-tokens=N`,
`--provider-request-bytes=N`, `--provider-response-bytes=N`, or
`--provider-timeout-seconds=N`. Individual SSE frames are bounded to 1 MiB.

### Credential sources

Select exactly one source for either frontend:

- `env:OPENAI_API_KEY`: read the named environment variable per provider request.
- `file:/absolute/private-directory/key`: Unix private file slot, plaintext at
  rest; use a trusted directory with mode 0700.
- `keyring:openai.personal`: Linux Secret Service slot; requires an unlocked
  desktop keyring.

Store or rotate a key by piping its exact bytes (no newline) from a trusted
secret prompt to `phenix-agent credential save <source>`. The command refuses
interactive stdin so it does not echo typed secrets. Do not put keys in
command-line arguments. Remove a stored key with
`phenix-agent credential clear <source>`. Neither command accepts env sources.
No fallback, automatic login or OAuth provider flow is implied.

### Provider authoring

Provider declarations live in `src/providers.rs`. A compatible provider is
composed from a trusted endpoint, an explicit request authentication method and
a protocol adapter. The shared `phenix-provider` crate validates connection and
protocol selection and delegates model construction to the existing native
`Model` contribution. Discovery is independently replaceable. Provider login
and account lifecycle are separate from request authorization; this launcher
still selects one credential source explicitly. The host binds that source to
one exact committed provider plugin revision, connection and local account
ID through a `ProviderFactory`. Each authorization constructs an independent
`ProviderInstance` with its own grant ID. Clones share that grant. Account
IDs may be persisted by a host; optional display labels are metadata only.
One ACP launcher reuses its authorized instance across sessions, while model
backends remain session-local. The current CLI generates an ephemeral account
ID and supplies no label; it does not persist account metadata. An instance
explicitly selects a protocol for discovery or model creation. Revoking an instance denies future request authorization across its
clones but leaves other instances and the shared credential source unchanged.
Already authorized requests may finish. Protocol adapters receive only a narrow
request authority for relative routes within the connection, not raw secrets.
New model and discovery construction rejects stale or foreign plugin revisions.
Local account metadata is not a remotely verified account identity and is not
emitted by the CLI catalog command. Routing and account pools are outside the
provider abstraction.

### Built-in provider declarations

`phenix-agent providers` lists the loaded provider IDs. Every declaration uses
the same explicit host selection, account/instance lifecycle, credential source
and native model contribution. The terminal and ACP launchers use the same
inventory; adding a standard bearer-auth compatible endpoint does not require
editing either frontend, the graph, or credential management.

These declarations target the documented Chat Completions interfaces, not every
model or feature a provider advertises. Live interoperability remains unverified.
In particular, reasoning continuation, parallel tool calls, provider-specific
request parameters, usage reporting and native protocol support require separate
acceptance. A catalog lists observations, not executable offers.

| Provider ID | API base | Catalog route declared |
| --- | --- | --- |
| openai | `https://api.openai.com/v1` | yes |
| openrouter | `https://openrouter.ai/api/v1` | yes |
| opencode-zen | `https://opencode.ai/inference` | yes |
| opencode-go | `https://opencode.ai/inference/go` | yes |
| deepseek | `https://api.deepseek.com` | yes |
| groq | `https://api.groq.com/openai/v1` | yes |
| gemini | `https://generativelanguage.googleapis.com/v1beta/openai` | yes |
| mistral | `https://api.mistral.ai/openai/v1` (public preview) | no |
| together | `https://api.together.ai/v1` | no |
| cerebras | `https://api.cerebras.ai/v1` | no |
| zai | `https://api.z.ai/api/paas/v4` | no |
| ovhcloud-anonymous | `https://oai.endpoints.kepler.ai.cloud.ovh.net/v1` | no |

The last five use explicit model IDs until their discovery format and route
are validated. Gemini's compatibility endpoint is beta and does not replace
a native GenerateContent adapter. References for the additional endpoints:

- https://api-docs.deepseek.com/api/create-chat-completion/
- https://console.groq.com/docs/openai
- https://ai.google.dev/gemini-api/docs/openai
- https://docs.mistral.ai/inference/conversations/chat-completion
- https://docs.together.ai/docs/inference/openai-compatibility
- https://inference-docs.cerebras.ai/resources/openai
- https://docs.z.ai/guides/capabilities/mcp-call

Example using a declared provider and an explicitly selected compatible model:

```sh
phenix-agent groq local :memory: MODEL env:GROQ_API_KEY
phenix-agent acp-deepseek local /private/session-root MODEL env:DEEPSEEK_API_KEY
```

OpenAI Responses, Anthropic Messages, and Gemini GenerateContent remain distinct
protocol work, not new endpoint declarations. ChatGPT subscription auth requires
its own supported login lifecycle. xAI's current Responses interface is a
target of the Responses adapter rather than adding a new legacy integration.

### Anonymous live smoke test

OVHcloud documents anonymous access and lists Olala-v1.0-mini-7A1B as free.
Use an explicitly anonymous connection (never a dummy or fallback API key).
Send only synthetic prompts; do not grant any local tools for this smoke test.

```sh
printf 'Reply with a short greeting.\n' | phenix-agent \
  --provider-timeout-seconds=60 --provider-response-bytes=1048576 \
  ovhcloud-anonymous local :memory: Olala-v1.0-mini-7A1B anonymous
```

The standalone **Provider Live Smoke** workflow builds the exact candidate
and performs one request. It is not part of the offline flake check.
A completed nonempty stream passes; exit 75 means an inconclusive upstream
HTTP 429/5xx, known DNS/connect failure or an explicit transfer deadline
(including after response bytes arrive), and emits a SKIPPED notice rather
than claiming compatibility. Exit 75 remains a failed turn, never a successful
partial response. TLS, protocol, premature EOF, authentication, configuration
and cleanup failures are failures, not skips. Do not retry
automatically or use this test to infer that other models work. Anonymous
access is rate-limited to two requests per minute per IP and model.

References:
- https://docs.ovhcloud.com/en/guides/public-cloud/ai-machine-learning/ai-endpoints-getting-started
- https://www.ovhcloud.com/en/public-cloud/ai-endpoints/catalog/olala-v1-0-mini-7a1b/

### Credential verification

```sh
phenix-agent verify openrouter env:OPENROUTER_API_KEY
```

OpenRouter uses its authenticated current-key endpoint, not the public model
catalog. A successful response is an observation about the credential at that
moment, not model entitlement or a persistent login state. HTTP 401 is a
credential rejection; transport failures and other HTTP errors remain errors.
Providers without a declared verification method report unsupported. No
inference request, credential mutation or retry is performed.

### Model catalog observation

Use the selected provider and credential source to request its reported model IDs:

```sh
phenix-agent models openai env:OPENAI_API_KEY
phenix-agent models openrouter env:OPENROUTER_API_KEY
phenix-agent models opencode-go env:OPENCODE_GO_API_KEY
phenix-agent models opencode-zen env:OPENCODE_API_KEY
```

The command returns JSON with the plugin/revision, provider, connection,
protocol and sorted model IDs. The
catalog endpoint is fixed by the provider declaration, not derived from user or
model input. Optional `--provider-timeout-seconds` and `--provider-response-bytes`
apply to this request. A catalog response is an observation, not proof of
inference entitlement, available quota, protocol compatibility or an authenticated
ACP connection. Some providers offer public catalogs. No model is implicitly
selected and no session or credentials are changed. The manually selected
Chat Completions model has no asserted model-specific capabilities: the
adapter's support for streaming, tools and usage does not establish that the
remote model supports these features.

### OpenRouter

Both launchers also support an explicitly selected OpenRouter Chat Completions
model and its own credential source:

```sh
phenix-agent openrouter local :memory: PROVIDER/MODEL env:OPENROUTER_API_KEY
phenix-agent acp-openrouter local /private/session-root PROVIDER/MODEL env:OPENROUTER_API_KEY
```

The same bounded sequential text/tool SSE adapter is reused, with a fixed
OpenRouter HTTPS endpoint and distinct provider identity. Select a compatible
model; reasoning-state replay, parallel tool calls and alternate protocols
are not supported by this adapter. Use a separate session root when switching
provider configuration. Endpoint and request format reference:
https://openrouter.ai/docs/api/api-reference/chat/send-chat-completion-request
Live provider calls have not been exercised in CI.

### Workspace read access (Linux)

Explicitly grant a trusted workspace directory using `workspace=/absolute/root`
after the credential source. This selects a separate ordinary tool plugin:
`workspace-list` enumerates directory names and `workspace-read` reads UTF-8
files up to 128 KiB. The client cwd is not a grant. Kernel openat2 beneath-root
resolution denies symlinks, absolute/parent paths and mount crossings; there
is no fallback on unsupported kernels. The host must choose a root whose
contents are appropriate to send to the selected model provider (including
hidden files and hardlinks). No writes or command execution are granted.

### Explicit file editing

Use `workspace-write=/absolute/root` instead of `workspace=/absolute/root` to
add the independently granted `workspace-edit` tool. It takes a relative path,
nonempty old text and replacement text; the old text must occur exactly once,
including overlapping matches. Existing regular UTF-8 files only, with one
hardlink and a 128 KiB limit before and after. Edits preserve the inode; a
cooperating file lock serializes calls. This is not atomic crash-safe editing
or a CAS against non-cooperating editors; an I/O error can leave partial changes.
Use version control and a trusted workspace. No deletion or commands.

The same explicit write grant adds `workspace-create` for a relative path and
UTF-8 text (128 KiB limit) in an existing directory. A temporary sibling file
is written and synced, then published with Linux no-replace rename. Existing
entries (including symlinks) are never overwritten. New files use mode 0600
subject to umask. Publication can succeed even if directory sync subsequently
fails; a crash before rename can leave a temporary file. No implicit directory
creation. As with editing, a trusted workspace is required; directory handles
retain authority if a directory is renamed by another process.

### Approved commands (Linux)

An explicit workspace grant can additionally select fixed command aliases:

```sh
phenix-agent openrouter local :memory: PROVIDER/MODEL env:OPENROUTER_API_KEY \
  workspace-write=/absolute/project 'command:check=["/absolute/path/to/cargo","check"]'
```

The model sees the alias `check`, not authority to supply new executable names,
arguments, shell expressions or environment variables. Commands run with the
host user's OS authority, not inside a filesystem sandbox. Only PATH is inherited;
API-key variables are not passed directly. Select trusted commands and workspace
contents; build scripts can execute arbitrary code with the user's permissions.
The runner caps stdout and stderr at 64 KiB each and sets a 60-second deadline.
Timeout/error kills the direct child and attempts to kill its process group
before reaping. A daemonized descendant may escape; commands must not daemonize.
ACP cancellation retires the activation and signals the command runner to stop.
The direct child and its process group are terminated on observed cancellation;
this remains cooperative, not arbitrary native callback preemption.

### OpenCode Console (Zen) and Go

The launcher also accepts `opencode-zen` and `opencode-go`, or their
`acp-`-prefixed forms. Each is an explicit endpoint and provider identity,
with independently selected credentials. The Go endpoint is separate to avoid
silently routing subscription requests to the balance-billed Console endpoint.

```sh
phenix-agent opencode-go local :memory: glm-5.3 env:OPENCODE_GO_API_KEY
phenix-agent acp-opencode-zen local /private/session-root kimi-k3 env:OPENCODE_API_KEY
```

These commands use the current Console inference URLs, not the older Zen
URLs. The environment variable names above are launcher choices, not implicit
credential lookup. Select models compatible with the shared sequential Chat
Completions tool and SSE format. No support for Responses or Messages native
protocols is implied. Live calls and billing-source behavior need verification.
See https://opencode.ai/docs/console/api/inference/ and
https://opencode.ai/docs/console/go/ for current API details.
