# Hopwing design

## Goals

Axum handles local routing and reqwest handles upstream I/O. Hopwing selects the
upstream protocol before applying any protocol-specific transformations.

The standalone proxy keeps all three launchers and bidirectional Chat/Responses bridges.
The local catalog describes routing capabilities, not entitlement to an upstream model.

## Rust runtime

`rust/main.rs` is the proxy entry point. Axum accepts
loopback traffic. A pooled reqwest client uses rustls and system roots, does not
follow redirects, and sends model requests only to the validated Copilot endpoint.
Login and refresh retain the private file formats and lock names used by older
installations. Launchers verify a port-bound health challenge, build fingerprint
and keyed configuration identifier before reusing the listener.

`rust/policy.rs` applies the selected model's compatibility adjustments.
`rust/bridge/` translates mismatched protocols, using Chat as the intermediate
dialect. `rust/sse.rs` reads on downstream demand: there is no unbounded producer
queue. Dropping the response releases its upstream connection and request permit.
Native responses retain their wire bytes except for alias or item-ID corrections.

Runtime behavior:

- JSON requests are buffered for validation, routing and image handling. The body
  cap defaults to 32 MiB, with `0` explicitly opting out. To bound concurrent
  request memory as well, set a positive `HOPWING_MAX_CONCURRENCY`. Rust acquires
  the permit before reading the body and holds it through streaming.
- A single SSE frame is limited to 8 MiB. Buffered upstream replies and aggregated
  Chat tool streams are capped at 32 MiB. Translation limits retained text and
  tool arguments to 16 MiB, with at most 1,024 calls and 65,536 argument fragments.
  A missing finish reason on translated Chat streams is an error, even with `[DONE]`.
- Native Messages forwards Anthropic, Claude, Stainless and Accept metadata,
  not arbitrary client headers. Token counts are advisory, not used to reject generations.
- Standalone `run` requires a running server and installed clients. The managed
  shell wrappers continue to handle installation, upgrades and fallback startup.

`cargo test --locked` uses synthetic data and local upstreams. The loopback upstream
override is compiled only for tests. The suite replays synthetic HTTP exchanges
captured from the previous Python implementation in
`tests/http_contracts.json`, including upstream request bodies and downstream events.
One intentionally stricter case rejects a ping mislabeled as `message_stop`.
`tests/managed_install.py` exercises installation, upgrades and removal in a disposable home.
Live Copilot sign-in and real client workflows are separate rollout checks.

## Runtime graph

```text
client
  -> loopback host, origin, key and body checks
  -> protocol router
  -> protocol bridge (only when needed)
  -> upstream-specific compatibility adjustments
  -> image hardening
  -> Copilot auth + shared client
  -> native reply or translated reply / stream framing
```

`server::App` shares a Copilot authenticator, connection pool, session tracker and
optional concurrency limit across requests. Each translated stream owns its own
protocol state and output IDs.

The server binds a listening socket once and passes it directly to Axum. Development
fallback changes the port used in the health proof; managed services never change ports.
On macOS the interactive LaunchAgent starts at load. Setup retries registration while the
old job exits, without treating a visible stopping job as success or killing the fresh job.

## Protocol routing

| Inbound protocol | Copilot chat model | Copilot Responses model |
|---|---|---|
| Anthropic Messages | native for registered Claude models, otherwise Chat translation | Chat-to-Responses bridge |
| OpenAI Chat | direct Chat | Chat-to-Responses bridge |
| OpenAI Responses | Responses-to-Chat bridge | native Responses |
| Gemini GenerateContent | Neon only, via Chat | unsupported |

Only the Copilot Chat path merges leading system instructions into the first user turn.
The Responses bridge uses the upstream `instructions` field instead. Native Claude
requests retain Anthropic content blocks and client metadata. Local credentials,
hop-by-hop headers and overrides of proxy-generated headers are not forwarded.

## Streaming

Every upstream stream is opened and status-checked before a local `200` is committed.
A managed stream owns its optional semaphore slot until the response body is dropped,
even if it is never polled. Partial usage already received is saved on cancellation.

All upstream SSE is bounded to 8 MiB per complete frame, dispatches only after a blank-line
delimiter, combines multi-line `data:` fields, and rejects malformed JSON or truncated frames.
Native Chat and Responses streams extract usage while parsing each frame once.
Unchanged frames retain the original comments, event names, IDs and line endings.
The first ID seen for each output index is reused in deltas and snapshots, with a fresh
mapping per response. A Chat `[DONE]` marker alone cannot complete a translated tool call.
Bridges emit complete lifecycle sequences:

- Anthropic `message_start`, content blocks, final usage, and `message_stop`;
- Responses created/in-progress, item/content deltas and done events, then
  completed/incomplete/failed;
- OpenAI Chat chunks followed by exactly one `[DONE]`.

Committed stream failures produce a generic visible error and a protocol-valid terminator.
Prompts, completions, headers, and error bodies are not logged.

## Authentication

`Auth::session` follows this ladder:

1. fresh in-memory or private cached Copilot session;
2. exchange the cached Copilot device-flow GitHub App user token;
3. serialize refresh-token use with an inter-process `flock`;
4. persist rotated OAuth material before the fallible Copilot exchange;
5. run device flow only in an explicitly interactive process.

The session's `endpoints.api` is accepted only when it uses HTTPS on
`githubcopilot.com` or a subdomain. Otherwise the configured Copilot base is used.
An upstream 401/403 invalidates the matching cached session without replaying a request
or deleting a newer session. A 60-second grace period prevents repeated minting for a
new session that lacks permission to use a model.

## Models and limits

The typed registry is the source for routing, client catalogs, and
context-state limits. Alias resolution checks exact names before longest-prefix aliases.
Unregistered models keep their original name and inbound protocol on Chat, Responses
and Messages. There is no speculative retry on another endpoint. Gemini accepts Neon only.

Only explicit `/v1/messages/count_tokens` requests estimate input tokens. Generation
routes leave context enforcement to Copilot and translate output-limit field names
without raising, lowering, or inventing budgets. Usage reporting uses upstream counts.
Request byte caps and image safety checks remain independent of model limits.

## Images

Inline base64 JPEG, PNG, GIF, and WEBP content is decoded off-loop under byte, dimension,
pixel, and decoder allocation limits. Images are resized to a 1,024-pixel longest side,
metadata is removed, and opaque images are encoded as JPEG. Transparent images stay
PNG up to 1 MiB; larger PNGs are composited onto white before JPEG compression.
This size target selects the encoding, not whether to accept the image. Base64 image
data is never tokenized as prompt text.
Remote URLs remain upstream-managed.
