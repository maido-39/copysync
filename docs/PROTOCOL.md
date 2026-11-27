# CopySync Wire Protocol (v1)

This document is the source of truth for how clients talk to the CopySync server.
The Go definitions live in `server/internal/protocol` and `server/internal/model`.

## Transport

Two channels, both over the same self-signed **HTTPS** listener (default `:8443`):

1. **Control channel** — a WebSocket at `GET /ws`. Carries small JSON frames:
   clipboard metadata, presence, acks. Each frame is a JSON **envelope**.
2. **Blob channel** — plain HTTPS at `/blob/{id}` (`PUT`/`GET`/`HEAD`). Carries
   large payloads (images, files, rich text) so they never block the control
   channel. (Implemented in server Pass B.)

Clients **pin** the server's self-signed certificate by its **SPKI SHA-256**
fingerprint (base64), delivered during pairing. Every later TLS connection must
match the pin.

## Envelope

Every control-channel frame is:

```json
{ "t": "<type>", "d": { ... } }
```

`t` is the message type; `d` is the type-specific payload.

## Control messages

### `hello` (client → server) — first frame after connecting
| field | type | notes |
|---|---|---|
| `deviceId` | string | issued at pairing |
| `deviceName` | string | human-readable, unique |
| `token` | string | long-lived bearer token from pairing |
| `platform` | string | `windows`/`linux`/`android`/… (informational) |
| `proto` | int | protocol version (currently `1`) |

### `hello_ok` (server → client) — handshake accepted
| field | type | notes |
|---|---|---|
| `serverId` | string | stable server id |
| `serverName` | string | human-readable server name |
| `e2e` | bool | whether E2E mode is enabled |
| `you` | Device | the caller's own device record |
| `roster` | DeviceInfo[] | all paired devices + online flags |
| `maxMsg` | int | max control-frame size in bytes |
| `blobCap` | int | max blob size in bytes |
| `onDemandThreshold` | int | files ≤ this are uploaded eagerly; larger ones are advertised on demand |
| `pools` | string[] | share pools available on this server (always includes `default`) |
| `pool` | string | the caller's current pool |

After `hello_ok`, the server immediately replays any **queued** clips (see
*Offline queue*), then live traffic begins.

Clients MUST honour the advertised limits before sending (the server cannot
answer an oversized frame with an error — it closes the socket, code 1009):
a `clip` frame larger than `maxMsg` is refused locally and the user is told; a
file larger than `blobCap` is not advertised. When `e2e` is `true` and the
client has no passphrase, every plaintext clip will be `rejected` — clients
warn the user up front rather than letting copies silently go nowhere.

### `hello_err` (server → client) — handshake rejected, then close
`{ "code": "...", "message": "..." }` — codes: `bad_hello`, `unauthorized`.

### `clip` (both directions) — a clipboard item
| field | type | notes |
|---|---|---|
| `id` | string | client-generated unique id (idempotency) |
| `originDeviceId` | string | set/over-written by the server to the authenticated sender |
| `seq` | uint64 | per-origin monotonic counter |
| `ts` | RFC3339 | client time (advisory; server fills if zero) |
| `mime` | string[] | ordered MIME preferences, e.g. `["image/png","text/plain"]` |
| `inlineText` | string? | inline text payload (base64 ciphertext when E2E) |
| `html` | string? | rich-text (`text/html`) variant of the same clip (base64 ciphertext when E2E); clients that support it set both the HTML and the plain-text fallback |
| `blobId` | string? | content address (`sha256:<hex>`) for large payloads |
| `name` | string? | filename hint for file payloads |
| `onDemand` | bool? | `true` ⇒ bytes not uploaded; the origin holds them and uploads on a `blob_request` |
| `size` | int | payload size in bytes |
| `sha256` | string | hash of the payload (plaintext if E2E off, ciphertext if on) |
| `targets` | `"all"` \| string[] | recipients: all paired devices, or explicit ids |
| `enc` | object? | present ⇒ payload is E2E ciphertext `{alg,keyId}`; nonce is prepended to the ciphertext and `sha256`/`blobId` are over the ciphertext |
| `group` | string? | ties the clips of ONE copy together (several files, a folder): a receiver puts every member of a group on its clipboard at once (Windows CF_HDROP list, Android multi-item clip) instead of each replacing the last. Members of a copied folder carry a relative `name` (`Folder/sub/a.txt`); receivers sanitise every component and recreate the tree |
| `queued` | bool? | **server-set** on clips replayed from the offline queue; receivers apply them without one notification per clip. Ignored (cleared) on ingest |

The server relays a `clip` to its targets (excluding the origin) and **queues**
it for any offline targets.

### `ack` (server → client) — disposition of a sent clip
`{ "id": "...", "status": "relayed"|"queued"|"rejected", "queuedFor": [ids], "message": "..." }`

`message` is set on `rejected` and is machine-readable: `e2e_required` (E2E is
enforced and the clip carried plaintext) or `bad_blob_id` (`blobId` is not a
well-formed `sha256:<64 hex>`). Clients surface a rejection to the user; a
`relayed`/`queued` ack is also how a sender knows a text clip really reached the
server (a successful socket write alone does not — the link may be half-open).
Desktop clients keep recently sent text clips until acked and re-send the
≤60s-old ones after a reconnect.

### `token_rotate` (server → client) — a re-issued bearer token
`{ "token": "..." }` — sent right after `hello_ok` when the device's token is
older than the server's `tokenRotateDays`. The client MUST persist the new token
before its next connection. The server keeps the previous token valid (a grace
hash) until the device first authenticates with the new one, so a client that
crashes between receiving and persisting is never locked out; it simply gets a
fresh `token_rotate` on the next connect.

### `blob_request` (server → client) — upload an on-demand blob now
`{ "id": "sha256:<hex>" }` — sent to the **origin** of an on-demand clip when
another device requests its bytes. The origin responds by `PUT`ting the blob.

### `presence` (server → client) — roster delta
`{ "device": Device, "online": bool }`

### `roster` (server → client) — full roster
`{ "devices": DeviceInfo[] }`

### `error` (server → client) — non-fatal
`{ "code": "...", "message": "..." }`

### Types
- **Device**: `{ id, name, platform, createdAt, lastSeenAt, revoked }`
- **DeviceInfo**: Device + `{ online: bool }`

## Echo-loop suppression (client responsibility)

When a client writes a received clip to its OS clipboard, the OS fires a change
event that would otherwise be re-broadcast forever. Each client must:

1. Record the `sha256` of the last item it **wrote** to the OS clipboard.
2. Ignore an inbound `clip` whose `sha256` equals that value.
3. Not re-broadcast a local change equal to one it just received.

The server preserves `originDeviceId` + `seq` so duplicates can be dropped
idempotently by `(originDeviceId, seq, sha256)`.

## Offline queue ("clipboard queuing")

If a target device is offline, the server stores the `clip` in a **bounded
per-device FIFO queue** with a **count threshold** (`queueDepthPerDevice`,
default 20 — only the newest are kept) and an **age threshold**
(`queueItemTtlSeconds`, default 3600 — enforced at delivery, not only by the
periodic purge), so a device back after a long absence gets the last hour's
newest few clips, not days of backlog. Servers whose stored settings still hold
the old defaults (200 / 72 h) are migrated automatically. Replayed items are
marked `queued: true`. Clients apply the same idea to what THEY copied while
offline (desktop: newest per kind, ≤ 1 h; Android: ≤ 20, ≤ 1 h). On the device's next
`hello`, the server replays the queued clips in order — the first batch before
any live clip, the rest paged in behind it — and removes each item from the
store **only after its frame has been written to the device's socket**. A
connection that drops mid-replay therefore loses nothing: the unwritten tail is
replayed on the next connect. A clip routed to the device in the window between
the replay and its registration is picked up by the same mechanism instead of
waiting for yet another reconnect. Oldest items are trimmed when the depth cap
is exceeded. (Delivery is at-least-once; receivers deduplicate by content hash.)

## Release channel (desktop self-update)

`GET /releases/{name}` serves `<data>/releases/` to **paired devices only**
(device bearer token, pinned TLS). `latest.json`:

```json
{"version": "0.2.0", "notes": "", "assets": [
  {"platform": "windows-x86_64", "app": "copysync-agent", "file": "copysync-agent-0.2.0-windows-x86_64.exe",
   "sha256": "<hex>", "size": 123}]}
```

`platform` is `<os>-<arch>` (Rust `std::env::consts`). Desktop hosts check at
start + every 6 h; when `version` is newer than theirs they download their own
executables (the native agent also its sibling GUI), verify size + sha256,
swap them in place (a running Windows exe is renamed to `.old`) and relaunch.
`scripts/release.sh VERSION --publish <data>` produces and publishes a release
(manifest written last). Disable on a client with `COPYSYNC_NO_AUTO_UPDATE=1`.

## Blob channel (server Pass B)

Large payloads are content-addressed by `sha256`:
- `PUT /blob/{id}` — upload; the server verifies the body hashes to `{id}` and
  enforces the `blobCap`. Auth: `Authorization: Bearer <deviceToken>`.
- `GET /blob/{id}` — download. `HEAD /blob/{id}` — existence/size check.

A `clip` with a `blobId` is queued for offline devices with its blob **pinned**
(refcounted) so garbage collection cannot remove a blob a device still needs.

### On-demand large files (reference + pull)

Files larger than `onDemandThreshold` are **not uploaded** when copied. The origin
sends a `clip` with `blobId`, `name`, `size` and `onDemand: true`, and keeps the
bytes locally. When another device wants them, its `GET /blob/{id}` misses on the
server, which then sends a `blob_request` to the origin and **long-polls** (up to
60s) until the origin `PUT`s the blob, then streams it to the requester and caches
it (later requesters are served directly). If the origin is offline, `GET` returns
`404`; if it doesn't deliver in time, `504`.

## End-to-end encryption (optional, client-side)

When devices share a passphrase, each derives a 32-byte group key with
**Argon2id(passphrase, salt = sha256("copysync-e2e|" + serverId))** — the server
never sees the passphrase, so it cannot derive the key. Before sending, a client
seals the payload with **AES-256-GCM** as `nonce(12) ‖ ciphertext‖tag` (AES-GCM
is native on both the Go stdlib and the Android JDK, so clients interoperate
without a third-party AEAD library):
- text → `inlineText` = base64(nonce‖ct), and `sha256` = sha256(ciphertext);
- files → the blob bytes ARE the sealed blob and `blobId = sha256(ciphertext)`.

`enc = { alg, keyId }` marks the clip (`keyId` = first 16 hex of sha256(key), for
fast mismatch detection). `alg` names the AEAD framing of the payload:

| `alg` | framing | used for |
|---|---|---|
| `aes-256-gcm` | one GCM message: `nonce(12) ‖ ct‖tag(16)` | text/HTML, and blobs ≤ 4 MiB |
| `aes-256-gcm-chunked` | streamed, see below | blobs > 4 MiB (files, large images) |

**Chunked framing** (`aes-256-gcm-chunked`). One GCM message needs the whole
plaintext *and* ciphertext in memory, so a 2 GB E2E file used to cost ~4 GB of
RAM on the sender and again on the receiver. The chunked format seals the stream
1 MiB at a time (constant memory on both sides) and binds every chunk to its
index and a final flag, so a truncated, reordered or spliced blob fails to
decrypt instead of silently yielding a shorter/different file:

```
header   = prefix(8 random) ‖ chunkSize(u32 BE)          (12 bytes)
nonce_i  = prefix ‖ u32 BE(i)                            (12 bytes)
aad_i    = u32 BE(i) ‖ final(0x00 | 0x01)                (5 bytes)
chunk_i  = AES-256-GCM(key, nonce_i, aad_i, pt_i)        (len(pt_i) + 16 bytes)
```

Every chunk but the last carries exactly `chunkSize` plaintext bytes; the last
carries `0..=chunkSize` and is flagged final (an empty plaintext is one final
chunk of 16 tag bytes). Senders use `chunkSize = 1 MiB`; receivers accept any
header value in `1..=16 MiB` (memory-DoS guard) and reject anything else. The
sender picks the framing by plaintext size (`> 4 MiB ⇒ chunked`); receivers
dispatch on `enc.alg` and accept both, so clips from older clients (which only
ever send `aes-256-gcm`) keep decrypting. `blobId`/`sha256` are over the framed
ciphertext as before. All three clients seal large files disk-to-disk and
stream them over the blob channel (`Content-Length` set), and the desktop
downloads large non-image blobs straight to disk and decrypts them there. Because the server already never
inspects payloads, it relays and stores **only ciphertext** — it is
zero-knowledge for *content*. Receivers with the matching key decrypt; others
see only ciphertext. Server-originated admin broadcast is disabled while E2E is
on, and a plaintext clip sent to an E2E-enforcing server is `rejected`
(`e2e_required`).

What the server still sees under E2E (metadata): the clip `id`/`seq`/`ts`, the
origin and targets, `mime`, `size`, the ciphertext hash, and — for files — the
file **name** (`name` is not encrypted by any client). The admin monitor masks
it; treat file names as metadata when choosing them.

All three clients (Go `copyctl`, the Rust desktop core, Android) implement the
same KDF/AEAD and are held to the shared test vectors in
`testdata/protocol-vectors.json` (see TESTING.md).

## Discovery (mDNS / DNS-SD)

The server advertises itself on the local link as a DNS-SD service so clients can
find it without a typed IP:

- **Service type:** `_copysync._tcp` (domain `local.`)
- **Instance name:** the server name
- **Port:** the HTTPS listener port
- **TXT records:** `id=<serverId>`, `name=<serverName>`, `proto=1`

A client browses `_copysync._tcp.local.`, resolves an instance to host + port, and
offers `https://<host>:<port>` as a pairing target. Discovery only fills in the
address; the SPKI pin and OTP still come from the pairing payload/QR, so trust is
unchanged. mDNS is **link-local** — it does not cross a VPN/WireGuard tunnel or
VLAN, so a remote server must still be entered by IP. (copyctl: `copyctl discover`;
Android: the "같은 네트워크에서 서버 검색" button on the pairing screen.)

## Pairing

1. An admin mints a one-time pairing code in the admin UI (`POST /admin/pairing`).
   The code is `"<nameplate>-<secret>"` — e.g. `042-12345678`: the 3-digit
   **nameplate is public** (it only selects the pairing session), the 8-digit
   **secret is the password**. The UI shows the code and a QR whose payload is
   `{ serverId, serverName, host, port, spkiPin, otp }` (`otp` = the full code).
2. The device pairs by one of two paths:
   - **Pinned claim** (QR / manual pin): `POST /pair/claim { otp, deviceName,
     platform }` over a connection pinned to the out-of-band `spkiPin`. Returns
     `{ deviceId, token, serverId, serverName, e2e }` exactly once.
   - **SPAKE2 claim** (no pin at hand): the code itself authenticates the server
     via SPAKE2 (RFC 9382, P-256 / SHA-256 / HKDF-SHA256 / HMAC-SHA256):
     ```
     POST /pair/spake2/start  { nameplate, deviceName, pA }        → { sid, serverId, pB, confB }
     POST /pair/spake2/finish { sid, confA, platform }              → { sealed }
     ```
     `pA = w·M + x·G`, `pB = w·N + y·G` (65-byte uncompressed SEC1, base64),
     with `w = Argon2id(secret, salt = sha256("copysync-spake2|" + serverId + "|" + nameplate),
     t=1, m=64 MiB, p=4, 64 bytes) mod n`. Identities: `A = deviceName`,
     `B = serverId` (the device reads the public id from `GET /pair/serverinfo`
     first and checks the `start` reply repeats it). Transcript and key schedule
     exactly as the RFC (8-byte little-endian lengths; `Ke ‖ Ka = SHA-256(TT)`;
     `KcA ‖ KcB = HKDF(Ka, "ConfirmationKeys")`; `confA/confB = HMAC(KcA/KcB, TT)`).
     The device verifies `confB` **before** sending `confA`; the server verifies
     `confA`, consumes the code, and answers with the claim result
     `{ deviceId, token, serverId, serverName, spkiPin, e2e }` **sealed**
     under `Ke` (AES-128-GCM, `nonce(12) ‖ ct‖tag`, AAD = `sid`). The device
     stores `spkiPin` and pins every later connection to it.
     Properties: an on-path attacker on the unauthenticated first connection
     cannot pass confirmation, cannot read the token/pin, and learns nothing
     about the code beyond one online guess per `start` (each `start` yields a
     `confB` the caller can test exactly one guess against). Sessions live 90 s,
     are single-use, at most 64 in flight and 3 per code; a code is **burnt**
     after 5 `start`s or 3 failed `confA`s (an honest retry or two still fits). `GET /pair/serverinfo`'s `spkiPin` is informational only.
3. All three clients (`copyctl pair` without `--pin`, the desktop agent/GUI/Tauri
   with an empty pin field, Android manual pairing without a pin) use the SPAKE2
   path; the QR flow keeps the pinned claim. Golden vectors for `W()` and a
   fixed-scalar exchange live in `testdata/protocol-vectors.json` (`spake2`);
   the Go and Kotlin implementations are additionally checked against the RFC's
   own P-256 test vector.

## Security model (MVP)

- **Transport**: self-signed TLS + SPKI-pin. The pin is delivered out of band (QR / admin UI) or learnt authenticated through the SPAKE2 pairing exchange — there is no trust-on-first-use path.
- **Device auth**: bearer token (HMAC-stored) presented in `hello` and on the
  blob channel.
- **Admin**: session cookie (HttpOnly/Secure/SameSite=Strict) + bcrypt; forced
  password change on first login; CSRF header on mutating requests; rate-limited
  login and pairing.

## Stage 3 status

Implemented: E2E (AES-256-GCM, passphrase-derived group key — see above),
chunked/streaming AEAD for large E2E files (`aes-256-gcm-chunked`, additive: an
`enc.alg` value, so `proto` stays `1`; receivers accept both framings) and
bearer-token rotation (`token_rotate`).

Pairing without an out-of-band pin uses **SPAKE2 (RFC 9382)** with the pairing
code as the password (see Pairing). The QR / mDNS flows still carry the pin and
use the pinned claim. There is no trust-on-first-use path left in any client.

## Versioning

`proto` is bumped on incompatible changes. Servers accept clients with the same
major `proto`; unknown frame types are ignored for forward compatibility.
