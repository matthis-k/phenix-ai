# Native agent executable

Build with `nix build .#phenix-agent` or `cargo build -p phenix-agent-cli`.

The native line-oriented frontend reads one prompt per line and writes streaming
text to stdout. A newline is written only after successful settlement and
conversation append. Errors terminate the process; previously streamed output
and tool effects are not rolled back. It is not a machine framing protocol.

Offline smoke (both profiles use the ordinary composed loop and a deterministic
tool roundtrip, not a live remote environment):

```sh
printf 'hello\n' | ./result/bin/phenix-agent run --frontend terminal --profile local --provider fake --database :memory:
printf 'hello\n' | ./result/bin/phenix-agent run --frontend terminal --profile advanced --provider fake --database :memory:
```

Real OpenAI text inference uses an explicitly selected model, existing
credential source and conversation SQLite path:

```sh
./result/bin/phenix-agent run --frontend terminal --profile local --provider openai \
  --connection api --protocol chat-completions --model MODEL \
  --credential env:OPENAI_API_KEY --database ./conversation.sqlite
```

Use a private directory for the database; it contains plaintext prompts and
responses. Use `:memory:` for ephemeral history. One process should own each
database. The real-provider mode has no tool grants by default, no remote
environment, and no automatic credential fallback. Provider access is billed
according to the configured API account, not a ChatGPT subscription.

The terminal frontend remains synchronous. The independent ACP frontend uses
the same native turn and conversation contracts, not terminal text parsing.

### Command structure

Use `phenix-agent --help` or `phenix-agent run --help`. All runtime
choices are named options. Provider and protocol IDs are resolved by the host,
not Clap enum values. Remote requests require explicit connection, model,
protocol and credential selections. The current launcher composes terminal
or ACP with the built-in profiles. For ACP fixtures use `--ephemeral` or a
private `--session-root`. There is no positional compatibility grammar.
Workspace and file grants are independent options; no grants are implicit.

### Restore a preselected session

Use the original workspace, provider, connection, protocol, model, and tool
grants. A mismatch prevents restore before the frontend can use the history.
The binding does not contain credential values, command arguments, or Unix
filesystem paths. Turn limits can change without changing the binding.

On Unix, the default workspace identity uses the directory device and inode.
Use `--workspace-id ID` when you need to move the workspace to a different
filesystem. Supply the same ID at creation and restore. With a workspace
grant, ACP must still name that directory. Otherwise, when you set an ID,
ACP must name the launcher's working directory. File aliases bind to the
opened files, so replacing a file can still prevent restore.

To adopt a populated journal without a binding, verify its original
configuration, then start with `--adopt-unbound-session`. Remove the flag
after adoption. The flag never overrides a mismatch. Managed ACP uses its
own project and account binding and rejects both flags.

### Turn limits

Both frontends accept named host limits on the run command. For example,
`phenix-agent run --frontend acp --profile local --provider fake --ephemeral --max-tool-calls=8 --max-output-bytes=65536`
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
secret prompt to `phenix-agent credential save --source SOURCE`. The command refuses
interactive stdin so it does not echo typed secrets. Do not put keys in
command-line arguments. Remove a stored key with
`phenix-agent credential clear --source SOURCE`. Neither command accepts env sources.
No fallback, automatic login or OAuth provider flow is implied.

### Provider authoring

To add or remove a provider, edit [`plugins.json`](plugins.json) and rebuild.
See [Plugin manifest](#plugin-manifest). A provider is composed from a trusted endpoint, an explicit request authentication method and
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

### Plugin manifest

`plugins.json` selects the plugins compiled into the launcher. It is an object
keyed by plugin name. Each value is either `plugin`, a Rust entry point that can
contribute anything, or `provider`, data for one provider. No entry is required,
and an empty object is valid. The order of entries does not matter.

An endpoint that speaks an existing protocol is data:

```json
{
  "provider.example": {
    "provider": {
      "id": "example",
      "endpoint": "https://api.example.com/v1",
      "auth": "bearer",
      "protocol": {
        "chat-completions": { "route": "chat/completions", "catalog": "models" }
      }
    }
  }
}
```

- `auth` is `"bearer"`, `"anonymous"` or `{ "header": "x-api-key" }`.
- `protocol` maps protocol IDs to their options. A loaded plugin must offer each one.
- The connection ID is always `api`.

`protocols.basic` offers the default protocols:

- `chat-completions` takes `route`, and `catalog` if the provider has a model
  catalog in the OpenAI format. Set `parallel_tool_calls_parameter` to `false` if
  the endpoint rejects that field.
- `responses` takes no options. It is the ChatGPT account variant, not a general
  Responses adapter.

A `plugin` entry names a `fn() -> Result<impl PluginInstance, Failure>` and the
Cargo package that owns it. Add the package to this crate's dependencies:

```json
{
  "provider.example": {
    "plugin": { "package": "example-provider", "entry": "example_provider::definition" }
  }
}
```

A plugin offers a provider by contributing a `ProviderDefinition`, and a protocol
by contributing a `ProtocolFactory`. A provider that is only useful with its own
protocol can embed it with `ProtocolDefinition::new`.

Unknown keys fail the build. Invalid endpoints, unknown protocol options, missing
or ambiguous protocols and duplicate provider IDs fail when the plugins load; run `phenix-agent provider list` to check them.
Durable sessions are bound to the provider ID, so changing it prevents their
restore.

### Select plugins with Nix

The `phenix-agent` package takes a `plugins` function from the committed
manifest to the one to build. Use ordinary attribute set operations:

```nix
phenix-agent.override {
  plugins =
    defaults:
    lib.getAttrs [ "protocols.basic" "provider.openai" "provider.openrouter" ] defaults
    // {
      "provider.example" = {
        plugin = {
          src = inputs.example-provider;
          package = "example-provider";
          entry = "example_provider::definition";
        };
      };
    };
}
```

Use `defaults: removeAttrs defaults [ "provider.zai" ]` to drop one plugin, or
`_: { }` for none. A data entry has the same fields as in `plugins.json` and
needs no `src`.

`src` is the crate's root, for a package outside this repository. The build:

- replaces its `phenix-*` dependencies with the launcher's own copies, so it must
  compile against the launcher's revision;
- takes third-party crates from its `Cargo.lock`, except where the launcher
  already locks a compatible version. Commit that lock if the plugin adds any;
- reads only its `[dependencies]` and `[build-dependencies]`. It cannot inherit
  fields from a Cargo workspace, and Phenix crates in target-specific tables
  are not replaced.

Outside plugins are trusted native code. Dropping `provider.openai` removes the
provider but still compiles its package, which holds the Chat Completions
adapter and ChatGPT sign-in.

### Default providers

`phenix-agent provider list` lists the loaded provider IDs. Every declaration uses
the same explicit host selection, account/instance lifecycle, credential source
and native model contribution. The terminal and ACP launchers use the same
inventory.

The API connections use Chat Completions. The managed ChatGPT connection uses Responses. Live interoperability remains unverified.
In particular, reasoning continuation, parallel tool calls, provider-specific
request parameters, usage reporting and native protocol support require separate
acceptance. A catalog lists observations, not executable offers.

Providers without a `catalog` use explicit model IDs until their discovery format
and route are validated. Mistral's endpoint is a public preview. Gemini's compatibility endpoint is beta and does not replace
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
phenix-agent run --frontend terminal --profile local --provider groq \
  --connection api --protocol chat-completions --model MODEL \
  --credential env:GROQ_API_KEY --database :memory:
phenix-agent run --frontend acp --profile local --provider deepseek \
  --connection api --protocol chat-completions --model MODEL \
  --credential env:DEEPSEEK_API_KEY --session-root /private/session-root
```

OpenAI Responses, Anthropic Messages, and Gemini GenerateContent remain distinct
protocol work, not new endpoint declarations. ChatGPT subscription auth requires
its own supported login lifecycle. xAI's current Responses interface is a
target of the Responses adapter rather than adding a new legacy integration.

### Claude through Claude Code

The `claude-code` provider runs your installed Claude Code (`claude -p`) once per
turn. Claude Code signs in and contacts Anthropic itself. Phenix never sees
the credential, so the connection counts as anonymous. Install Claude Code, run
`claude` in a terminal and sign in first. Phenix does not offer that sign-in:
[Anthropic does not permit it in third-party applications](https://code.claude.com/docs/en/legal-and-compliance).

```sh
printf 'Reply with a short greeting.\n' | phenix-agent run --frontend terminal --profile local \
  --provider claude-code --connection local --protocol claude-code --model sonnet \
  --credential anonymous --database :memory:
```

For managed or Advanced ACP, grant each model you want to offer, for example
`--grant-anonymous-model claude-code/local/claude-code/sonnet`. Model IDs are the
aliases or full names that `claude --model` accepts.

- A signed-in Claude plan pays through its limits. If `ANTHROPIC_API_KEY` is set
  where Phenix starts, Claude Code bills that key instead.
- Claude Code runs without its own tools, project files, hooks, plugins or MCP
  servers, and does not store the session. It still tells the model the working
  directory and platform.
- Claude can request the Phenix tools you granted. Phenix asks for approval and
  runs them as for any other model. Claude Code reaches them through an MCP
  server on 127.0.0.1 that exists for that turn and requires a random token. If
  an organization policy blocks MCP servers, the turn fails with a message.
- `--provider-timeout-seconds` restarts after each tool, so waiting for your
  approval does not count.
- Phenix sends the conversation as JSON text with `@` escaped. Otherwise, Claude
  Code would attach any file named as `@path` in a prompt or an earlier answer.

### Anonymous live smoke test

OVHcloud documents anonymous access and lists Olala-v1.0-mini-7A1B as free.
Use an explicitly anonymous connection (never a dummy or fallback API key).
Send only synthetic prompts; do not grant any local tools for this smoke test.

```sh
printf 'Reply with a short greeting.\n' | phenix-agent run --frontend terminal --profile local --provider ovhcloud-anonymous \
  --connection api --protocol chat-completions --model Olala-v1.0-mini-7A1B \
  --credential anonymous --database :memory: \
  --provider-timeout-seconds=60 --provider-response-bytes=1048576
```

The standalone **Provider Live Smoke** workflow uses OpenRouter on trusted
main revisions. It sends a synthetic prompt to `openrouter/free` with the
repository secret `OPENROUTER_API_KEY`. Missing credentials skip live
verification. Pull requests and offline checks need no provider credentials.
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
phenix-agent provider verify --provider openrouter --connection api --credential env:OPENROUTER_API_KEY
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
phenix-agent provider models --provider openai --connection api --protocol chat-completions --credential env:OPENAI_API_KEY
phenix-agent provider models --provider openrouter --connection api --protocol chat-completions --credential env:OPENROUTER_API_KEY
phenix-agent provider models --provider opencode-go --connection api --protocol chat-completions --credential env:OPENCODE_GO_API_KEY
phenix-agent provider models --provider opencode-zen --connection api --protocol chat-completions --credential env:OPENCODE_API_KEY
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
phenix-agent run --frontend terminal --profile local --provider openrouter \
  --connection api --protocol chat-completions --model PROVIDER/MODEL \
  --credential env:OPENROUTER_API_KEY --database :memory:
phenix-agent run --frontend acp --profile local --provider openrouter \
  --connection api --protocol chat-completions --model PROVIDER/MODEL \
  --credential env:OPENROUTER_API_KEY --session-root /private/session-root
```

The same bounded sequential text/tool SSE adapter is reused, with a fixed
OpenRouter HTTPS endpoint and distinct provider identity. Select a compatible
model; reasoning-state replay, parallel tool calls and alternate protocols
are not supported by this adapter. Use a separate session root when switching
provider configuration. Endpoint and request format reference:
https://openrouter.ai/docs/api/api-reference/chat/send-chat-completion-request
Live provider calls have not been exercised in CI.

### Workspace read access (Linux)

Explicitly grant a trusted workspace directory using `--workspace /absolute/root`. This selects a separate ordinary tool plugin:
`workspace-list` enumerates directory names and `workspace-read` reads UTF-8
files up to 128 KiB. The client cwd is not a grant. Kernel openat2 beneath-root
resolution denies symlinks, absolute/parent paths and mount crossings; there
is no fallback on unsupported kernels. The host must choose a root whose
contents are appropriate to send to the selected model provider (including
hidden files and hardlinks). No writes or command execution are granted.

### Explicit file editing

Use `--workspace-write /absolute/root` instead of `--workspace /absolute/root` to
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
phenix-agent run --frontend terminal --profile local --provider openrouter \
  --connection api --protocol chat-completions --model PROVIDER/MODEL \
  --credential env:OPENROUTER_API_KEY --database :memory: \
  --workspace-write /absolute/project --command 'check=["/absolute/path/to/cargo","check"]'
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

Select `opencode-zen` or `opencode-go` using the provider option in either frontend. Each is an explicit endpoint and provider identity,
with independently selected credentials. The Go endpoint is separate to avoid
silently routing subscription requests to the balance-billed Console endpoint.

```sh
phenix-agent run --frontend terminal --profile local --provider opencode-go \
  --connection api --protocol chat-completions --model glm-5.3 \
  --credential env:OPENCODE_GO_API_KEY --database :memory:
phenix-agent run --frontend acp --profile local --provider opencode-zen \
  --connection api --protocol chat-completions --model kimi-k3 \
  --credential env:OPENCODE_API_KEY --session-root /private/session-root
```

These commands use the current Console inference URLs, not the older Zen
URLs. The environment variable names above are launcher choices, not implicit
credential lookup. Select models compatible with the shared sequential Chat
Completions tool and SSE format. No support for Responses or Messages native
protocols is implied. Live calls and billing-source behavior need verification.
See https://opencode.ai/docs/console/api/inference/ and
https://opencode.ai/docs/console/go/ for current API details.


### Verified credential enrollment

`phenix-agent provider list --details` reports declared connections, protocols
and verification support, not authenticated accounts or usable model offers.

A native management client may submit exact secret bytes over stdin to
`phenix-agent provider authenticate --provider openrouter --connection api
--credential keyring:openrouter.personal`. This stages the proposed key in
memory and verifies it remotely before replacing the named OS Secret Service
slot. Rejection, unavailable verification, cancellation, or unsupported
verification leaves the existing slot unchanged. No environment variable or
plaintext fallback is needed. A private file slot remains an explicit host
choice. OpenRouter checks its current-key endpoint and OpenAI checks the authenticated API model catalog. Successful enrollment is not quota or model entitlement
proof. A subsequent run selects the exact same credential source.

The managed Neovim launcher uses the native enrollment operation with its
own account slots. Use `:Phenix auth` to enroll a key in that launcher.


### Managed ACP authentication boundary

A trusted launcher may start ACP without a preselected provider, model,
session root or credential environment variable:

```sh
phenix-agent run --frontend acp --profile managed \
  --credential-store keyring \
  --grant-account openrouter/api/df1f6b8c-04d9-4c62-9d73-2cdafc3db6b2=Personal
```

The example UUID is illustrative; the real host must supply its own stable
account UUID. The launcher grants an exact provider/connection/account.
The runtime derives its credential slot from that complete identity. The
existing ACP authentication UI can enumerate only granted actionable
authentication methods, submit a key, query provider verification and
remove the local credential. Arbitrary slot names and paths are not
accepted over ACP. A regular inference launcher has no management grant.

With an additional explicitly granted private `--session-root`, the host
can compose a new session from a verified account catalog. The existing
`_phenix/providers/models` request returns paged observations. The standard
ACP `session/new` request must include
`_meta["io.github.matthis-k.phenix-ai/modelSelection"]` containing exactly
`provider_id`, `connection_id`, `profile_id`, `protocol_id`, `model_id`
and `revision` from that catalog. Stale or unoffered selections are denied.
The host verifies the exact credential again before composing, and refuses
a changed credential on subsequent requests. Local credential removal or
replacement revokes current instances. Removing an API key only deletes its
local copy. ChatGPT sign-out also attempts to revoke the renewable session.


For an installed editor launcher, use `--grant-provider openrouter/api`
instead of hardcoding a UUID. The launcher must grant an existing private
`--session-root`. Under that root's exclusive lock, Phenix creates/reuses
one stable local account identity per explicitly granted connection.
The registry contains UUID metadata only; the secret stays in the credential store.
This initially provisions one Personal profile per connection; additional
independent account identities can be explicitly granted. No automatic
provider routing or account pool is involved.

### Shared Basic and Advanced accounts

`--credential-store` decides where the secrets of managed accounts go:

| Value | Storage |
| --- | --- |
| `keyring` (recommended) | The unlocked desktop keyring (Linux Secret Service) |
| `file` | `.credentials/` in the session root, one mode 0600 file per account |
| `auto` | The keyring where one exists, otherwise files |

Files are **not encrypted**: anyone who can read your files, or a backup of them,
can use the account. `auto` never writes a file because a keyring is locked; unlock
it instead. After you add a keyring, `auto` moves each secret there when it next
changes, for example when you sign in again. To check that nothing is left in a
file, list `.credentials/`.

Use the following grants for either managed preset. Choose a provider in `:Phenix auth`. The browser must share the
host's loopback interface.

| Grant | Authentication | Inference |
| --- | --- | --- |
| `--grant-provider openai/api` | OpenAI API key | Chat Completions |
| `--grant-provider openai/chatgpt` | Sign in with ChatGPT | Account-specific models via streaming Responses |
| `--grant-provider openrouter/api` | OpenRouter API key | Chat Completions |

The ChatGPT grant uses one local registration per launcher root. The host
checks PKCE, state, signed identity and plan permission before enrollment.
The ACP client sees a browser URL and an attempt ID. Tokens stay in the
credential store. Refresh keeps the enrollment. Signing in again creates a fresh
enrollment and invalidates earlier sessions. Raw key import, environment
binding and direct terminal credential selection are disabled for ChatGPT.
The Responses connection sends the selected history with `store: false`.
See [Sign in with ChatGPT](https://developers.openai.com/siwc/token-sharing-open-source).

### Anonymous model selection and replay

To offer one remote model without a key, run the launcher from your project.
Use an existing private directory for `--session-root`.

```sh
phenix-agent run --frontend acp --profile managed --session-root /private/sessions \
  --grant-anonymous-model ovhcloud-anonymous/api/chat-completions/Olala-v1.0-mini-7A1B
```

You can combine this grant with `--grant-provider openrouter/api --credential-store auto`.
ACP advertises the anonymous choices under
`agentCapabilities._meta["io.github.matthis-k.phenix-ai/anonymousModels"]`.
Send one complete choice as the `modelSelection` value on `session/new`.
Only that explicit selection enables anonymous inference. The provider
receives your prompts and chat history. The managed launcher grants no tools.

### Advanced ACP on Linux

Launch from the project directory. Keep session storage private and outside
the project. Select a model with tool calling support in the ACP client.

```sh
phenix-agent run --frontend acp --profile advanced --workspace "$(pwd -P)" \
  --session-root /private/sessions --max-tool-calls 8 \
  --credential-store auto --grant-provider openrouter/api \
  --grant-provider openai/api --grant-provider openai/chatgpt
```

The same anonymous grant works for model selection. Actual tool use depends
on the selected model. Advanced adds these tools to the provider request.

| Environment | Operation | Authority |
| --- | --- | --- |
| project | workspace-list | Approve one directory listing, up to 512 names |
| project | workspace-read | Approve one UTF-8 file, up to 128 KiB |
| local | history-search | Search completed messages in this chat, up to six excerpts |

Review the provider, root and relative path before allowing a request.
Approval shares that result with the provider and saves it in plaintext in
the conversation. The result can remain in future context. Denying a new
read does not remove previously shared content. Project reads reject links
and mount crossings. This preset accepts no command or write grants.

The model receives the latest 12 completed turns and reviewed interruptions.
The client can replay the full history. An interrupted tool attempt requires
explicit review before the next prompt. Review never repeats the operation.
Both presets can share an account store. Run one launcher per session root
at a time. Listing and reopening require the original preset.

### Change the model of a conversation

Send `session/load` with a new model selection in the same `_meta` field that
`session/new` uses. The capability `io.github.matthis-k.phenix-ai/modelSwitch`
announces this. The host checks the selection as for a new chat, binds the
journal to the new model and replays the history. The new provider receives the
earlier conversation, including approved project reads, with the next prompt. A
running turn is never interrupted: the request fails with "this session is busy".

### Read usage limits

`_phenix/session/usage` with a `session_id` reports how much the account of that
session has left. It asks no model. The capability
`io.github.matthis-k.phenix-ai/usageReports` announces it.

```json
{"reported": true, "observed_at": 1798106400, "windows": [
  {"id": "seven_day", "label": "week", "scope": "subscription", "model": null,
   "unit": "percent", "limit": 100, "remaining": 60, "resets_at": 1798261200}]}
```

Each window is one limit. `remaining: 0` means that it is reached. A limit with a
`model` applies only to models whose name contains that text. Times are Unix
seconds. Unknown values are null. `reported: false` means that the provider did
not opt in, so its usage is unknown.

| Provider | Source |
| --- | --- |
| Claude Code | Plan limits, as in its `/usage` |
| OpenRouter | Budgets of the API key, not the credit balance |

ChatGPT documents no way to read usage. When it refuses a prompt because of a
limit, the error data has `"usage_limit": true`.

A provider opts in with `ConnectionDefinition::with_usage`.

### Reopen managed and Advanced conversations

Use `session/list` to find conversations in the launcher's project.
Follow `nextCursor` for more results. Listing reads local binding metadata
only. A listed chat can still fail verification when you open it.
Use `session/load` with the original session ID and working directory.
The conversation database contains plaintext chat history and a binding to
the session ID, directory device and inode, provider, connection, protocol,
model and access type. A directory rename on the same filesystem preserves
this identity. Copying a project requires a new chat.

For keyed chats the host also checks the profile and a random enrollment
ID, verifies the key again and checks the current model catalog. Each
successful import writes a new ID together with the key in Secret Service.
Replacing or clearing the key prevents replay of earlier chats until you
choose a model for them again. Re-enter
keys from older managed previews through `:Phenix auth`. The launcher
refuses to adopt earlier journals without a binding.
