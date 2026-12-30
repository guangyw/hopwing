# Hopwing security review

## Boundary

Hopwing is designed for one trusted local OS user. Other local users, hostile listeners,
browser DNS rebinding, malformed request bodies, poisoned credential paths, and remote
upstreams are untrusted. Root and malicious code running as the same user are out of scope
because they can already read process environments and private files.

## Inbound controls

The server applies controls before dispatch:

1. `Host` must resolve to loopback and any `Origin` must also be loopback.
2. Every path except `/` and `/health` requires the configured proxy bearer through
   `Authorization: Bearer` or `x-api-key`. Gemini endpoints and `/v1/models` also
   accept `x-goog-api-key` for the same local key.
3. Key comparison uses `subtle::ConstantTimeEq`.
4. Declared and streamed request bodies above 32 MiB are rejected by default.
   `HOPWING_MAX_BODY_BYTES=0` disables this protection against memory exhaustion
   without disabling authentication, image limits, or Content-Length validation.

CLI startup rejects keys shorter than 32 characters or with fewer than five distinct
characters. Server binding is restricted to loopback.

The unauthenticated health route reveals only liveness, build identity, a keyed configuration
identifier and port. Listener reuse requires:

```text
HMAC-SHA256(proxy_key, "<port>:<random challenge>")
```

The key is neither sent in the health URL nor placed on subprocess argument vectors. The
configuration identifier is an HMAC keyed by that local proxy key, so it detects credential
rotation without exposing a reusable credential digest.

## Credential handling

Credential directories are `0700` and files are `0600`. Writes use a private temporary file,
`fsync`, and atomic replacement, so a pre-planted destination symlink is replaced rather
than followed. Readers reject symlinks and non-regular files.

Copilot refresh tokens are serialized with a bounded nonblocking file lock. A rotated token
is persisted before session exchange, preventing a process crash from leaving only the
spent predecessor. Credential values are never logged.

Client launchers target loopback. Copilot session endpoints must use HTTPS on
`githubcopilot.com` or a subdomain.

## Failure posture

- Bad local credentials return `401`.
- The Rust server rejects missing or invalid keys before binding.
- Copilot/provider credential failures return `502`, never a misleading local `401`.
- Generation requests are not automatically retried.
- Streaming upstream status is checked before local success is committed.
- Upstream SSE frames are bounded, parsed only when complete, and fail closed on malformed
  JSON, type mismatches, or truncated frames.
- Stream cleanup releases HTTP responses and concurrency slots on normal completion,
  errors, cancellation, and unpolled response drops.

## Known limitations

- Remote image URLs bypass local image hardening because the upstream fetches them.
- EXIF removal and resizing are metadata/resource controls, not prompt-injection defenses.
- Inline text visible in an image is not filtered for prompt injection.
- Credentials use private files rather than an OS keychain to keep headless Linux
  operation reliable.
- Same-user malware and privileged platform operators can read process memory or files and
  are outside the stated threat model.
