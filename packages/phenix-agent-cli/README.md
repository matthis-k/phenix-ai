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
environment variable name and conversation SQLite path:

```sh
./result/bin/phenix-agent openai local ./conversation.sqlite MODEL OPENAI_API_KEY
```

Use a private directory for the database; it contains plaintext prompts and
responses. Use `:memory:` for ephemeral history. One process should own each
database. The real-provider mode has no tool grants by default, no remote
environment, and no automatic credential fallback. Provider access is billed
according to the configured API account, not a ChatGPT subscription.

This is a synchronous native driver, not a production ACP launcher or a
cancellable worker reactor. The protocol adapter must reuse the same native
turn and conversation contracts rather than parse this terminal output.
