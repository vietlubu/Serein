# Threat model

Community extensions add an untrusted-code boundary. Wasmi runs without imports,
WASI or native handles, with compilation, fuel, stack, linear-memory and output
limits. Only explicitly granted, user-selected context crosses that boundary.
The host renders validated descriptions and requires Apply for composer changes;
plugins cannot dispatch arbitrary Discord commands. Optional app snapshots have
separate grants for account/conversation context, channel directory, ordinary loaded
timeline rows, members, presence, voice state, read state and local reading settings.
The host exposes bounded data only, never credentials or raw media. Typed navigation,
clipboard, notice, existing-call and reading-setting proposals require explicit user
confirmation and revalidation in the ordinary host control path. Background handlers
cannot emit proposals. Permission/account changes invalidate copied app context;
voice actions also bind the original call request. Catalog downloads use a separate
credential-free client with bounded bodies, validated/pinned public DNS results,
redirect checks and expected hashes/lengths. Consent binds the reviewed flag and
exact artifact hash, so a cancelled local import cannot substitute for a catalog
release. Catalog review and hashes do not eliminate host/runtime vulnerabilities
or protect against a compromised catalog maintainer. Local extension data is
unencrypted; same-user filesystem tampering is outside the Wasm sandbox.

Protect session credentials, private messages, draft integrity, account isolation and platform permissions. Trust Discord as the service endpoint, but validate transport origins, lengths and response shapes. Server authorization is authoritative.

Credentials are non-serializable, non-Clone, redacted, zeroized in owned Rust buffers where practical, and saved through the OS credential store by default. The explicit Storage opt-in permits bounded unencrypted login files when an OS save fails; see [storage policy](storage-policy.md). Same-user software, administrators and backups can read those files. Temporary copies exist inside HTTP/WebSocket/JS/platform engines; no universal memory-erasure claim is made. A password is never entered into a Rust form. The login bridge is limited to its own newly-created Discord webview and never searches other apps or profiles.

Threats addressed: redirected Authorization leakage, header injection, bot-session substitution, oversized REST/WebSocket input, partial-update corruption, stale session callbacks, uncontrolled queues, automatic ambiguous-write retries, disk account mixing, plaintext-token files without explicit consent and background data collection.

Open risks: unofficial Discord account policy; third-party login page or platform-engine compromise; native dependency supply chain; untested embedded challenge/QR handoff; local users/backups reading unencrypted SQLite; sophisticated permissions/event gaps; incomplete event/subscription coverage; Markdown/font/accessibility coverage; and OS keychain denial/unavailability. No encryption is downgraded for voice; voice is unavailable.

Do not report secrets or raw HTTP/Gateway payloads. Error UI uses fixed categories. Default tests use synthetic markers and local transports. No live network account testing in CI.

Dependency audit policy uses `cargo audit --deny warnings`. ZIP parsing is pinned to
9.0.5 to address RUSTSEC-2026-0367/0368/0369; updater extraction still rejects links
and special files and never invokes bulk archive extraction. Narrow informational
exceptions in `.cargo/audit.toml` cover `ttf-parser` and the standalone `zvariant`,
`zvariant_derive` and `zbus_names` crates. The latter were folded into zbus 6; our
pinned zbus 5 and upstream portal, accessibility, tray and Secret Service dependencies
still require them. These are maintenance warnings, not ignored vulnerabilities.
Reassess these exceptions when the upstream dependency stack migrates to zbus 6.
The audit configuration ignores `RUSTSEC-2026-0387`, which currently affects `crypto-bigint` 0.5.5
(timing variability in operations intended to be constant-time). The affected paths are DAVE
P-256 signing-key generation and MLS key-package validation in `crates/discord-voice`. The DAVE
path arrives via `davey` -> `p256 0.13` -> `elliptic-curve` -> `crypto-bigint`; the MLS path arrives
via `openmls` -> `openmls_rust_crypto` -> `hpke-rs-rust-crypto` -> `p256 0.13` / `p384 0.13`. The upstream
dependencies have not yet migrated to `crypto-bigint >=0.7.6`. The voice subsystem owner maintains
this acceptance until both paths use compatible patched releases. It also ignores
`RUSTSEC-2026-0620`, an arithmetic bug in the AVX-512 backend of `curve25519-dalek` 4.1.3
(via `openmls` -> `ed25519-dalek` / `x25519-dalek`). Version 4.x enables that backend only on
nightly; Serein builds on the pinned stable toolchain, so the affected code is not compiled. The
fix is 5.1.0, which the dalek 2.x crates do not accept yet. These are the only vulnerability
exceptions. The other ignores in `.cargo/audit.toml` are informational "unmaintained" notices for
transitive crates without an independent update path: `ttf-parser` (RUSTSEC-2026-0192, via
`winit` -> `sctk-adwaita` -> `ab_glyph` -> `owned_ttf_parser`, so a newer egui pin does not remove
it) and `zvariant`, `zbus_names` and `zvariant_derive` (RUSTSEC-2026-0370 to -0372, via zbus 5). The audit also reports yanked crates, so a withdrawn release shows up as a warning.

The direct `pulldown-cmark` pin is now 0.13.6, addressing RUSTSEC-2026-0433's quadratic
nested-image wikilink parsing. Serein uses the default parser or enables only strikethrough;
it does not enable the affected `ENABLE_WIKILINKS` option. The patched release is used
without adding an advisory exception. See the [upstream fix](https://github.com/pulldown-cmark/pulldown-cmark/pull/1186).

Explicit public attachment hosting adds Catbox as a third-party recipient of one
user-selected file only after per-file consent. Anyone with its returned link can
read the unchanged file and embedded metadata; there is no private-hosting or remote
erasure guarantee. The independent fixed-origin credential-free transport refuses
redirects/retries, bounds streams/responses and validates returned file URLs. Consent
binds the stable selection key, filename/size and original session/conversation;
replaced selections and stale sessions cannot silently upload another file or
insert into another draft.
A concurrent writer restoring identical metadata remains outside observable file
change detection. The dialog offers explicit Copy/Add actions and never sends a
Discord message automatically. Cancellation can leave remote bytes without a link.

Explicit message translation adds Google's unofficial `translate.googleapis.com` endpoint, or
the owner-configured OpenAI-compatible endpoint, as a third-party recipient of the text of one
message per Globe click. Nothing is translated automatically or in the background. The
credential-free transport is separate from Discord transports, refuses redirects/retries and
bounds request and response sizes. The optional API key is read from the OS credential store
only for that request and is sent only over HTTPS, or plain HTTP to loopback hosts.

## Local agent control IPC

Opt-in local control (`serein-ctl`) adds a new same-user trust boundary and is off by
default. When enabled in **Settings > Agent Control**, Serein listens on a dedicated
socket/pipe separate from `discord-ipc-*`: on Unix, a `0600` domain socket inside a
`0700` per-user directory checked across ancestors with `peer_cred` UID verification;
on Windows, a Named Pipe with a current-user DACL and remote clients rejected. No
loopback HTTP/WebSocket listener is opened. Same-user processes share the OS user
boundary, so a local session token file would add no protection against them.

Because read messages may be forwarded to external LLM providers, access is denied by
default for every conversation until explicitly added to the per-account allowlist
(capped at 128 channel IDs). Allowing a parent Text, Announcement, Forum, or Media
channel automatically grants access to all existing and future same-guild threads
whose `parent_id` matches it without consuming extra allowlist slots; categories do
not inherit, and Forum/Media containers themselves cannot be read or sent directly
(only watched for posts/threads or used to inspect their threads). An optional
per-account `allow_all` toggle (**Allow all accessible conversations**, off by
default) grants access to every conversation the account can view, including private
direct messages, with a warning notice; disabling it later preserves the saved explicit
allowlist. Allowlist checks gate `channels`, `inbox`, `messages`, `wait`, `send`,
`forward`, `create_thread`, and `download_attachment` uniformly, returning
`not_allowed` for excluded conversations. While local control is enabled, Serein keeps
up to 32 guilds containing allowed conversations (or viewable guilds under `allow_all`)
subscribed via Gateway `op: 37` so new messages and threads arrive live.
`download_attachment` also requires history-read permission, never returns raw signed
Discord CDN URLs in JSON metadata, and never accepts or writes caller-supplied
filesystem paths inside Serein. Serein validates the CDN object URL with
`downloads::original_url`, downloads credential-free with redirects disabled and
`Accept-Encoding: identity` (capped at 25 MiB and 2 concurrent downloads), refreshes an
expired cached URL at most once via exact-match message history lookup, and streams
length-prefixed binary chunks (`<= 64 KiB`) over IPC so `serein-ctl` writes within the
caller's own sandbox using a private `.partial` file and atomic publication (rejecting
symlinks and non-regular files). `forward` requires **both** the source and destination
conversations to be allowlisted (preventing cross-channel exfiltration) and uses
Discord's unofficial web-client `message_reference` (`type: 1`) with empty
`allowed_mentions`. By default, every `send`, `forward`, and `create_thread` request is
**staged** non-blockingly as a highlighted draft card above the destination
conversation's composer (bounded to 16 drafts, kept separate from `state.drafts` and
`state.reply`, never auto-focused, never submitted on plain `Enter`, and editable
before sending). When the destination conversation is not visibly focused on screen and
OS notifications are enabled, Serein posts a sanitized, byte-bounded `notify_draft`
alert (`<= 256`-byte title, `<= 512`-byte body) without stealing window focus; clicking
it opens the destination conversation. Users may opt into `agent_control_auto_send` in
**Settings > Agent Control** to skip staging for allowed conversations, which carries
prompt-injection risk when agents read untrusted chat text; even with direct sending
enabled, messages containing `@everyone` or `@here` are always staged for review in
Serein. Threads created via `create_thread` are registered without hijacking the open
UI pane and inherit access automatically when their parent channel is allowed (without
consuming extra allowlist slots). Credentials, cookies, and raw HTTP/Gateway payloads
never cross the IPC boundary. Send, forward, and thread-creation outcomes expose
`staged`, `throttled`, `needs_verification` (captcha, for sends/forwards), and `unknown`
separately with `retry_safe: false` so callers never retry staged, ambiguous, or
challenged writes automatically. Staged drafts, pending requests, cursors, waits, and
in-flight attachment streams are bound to the active session generation and account ID
and are cancelled or pruned immediately on logout, account switch, connection stop,
disable, `allow_all` disable, or allowlist removal (including parent channel removal
for inherited threads and source channel removal for `forward`).

CLI + skill is preferred over mounting a global MCP server because Serein's own summary
and translation helper invokes `omp -p --no-tools` (`apps/desktop/src/ai.rs`), where
`--no-tools` still exposes configured MCP tools to a process reading untrusted chat
text.
