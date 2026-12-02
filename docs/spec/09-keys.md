# Spec: Keys (crate `ekeys`)

Status: draft, steps 1–4 built
Source: #RUST-48

One end-to-end encrypted credential store, linked the same way into eDE, Rerusted, Exponential desktop and the CLI daemon. Providers are swappable modules behind one interface. The product is called **Keys**; the crate is `ekeys` (decided 2026-12-02). It works P2P only: no server is needed, and a server, when one is used, relays or backs up sealed blobs and sees neither values nor names.

The fixtures in [`fixtures/ekeys/`](../../fixtures/ekeys/) are the spec. Where this text and a fixture disagree, the fixture wins and the text is fixed.

## Rules

- **Secrets are used, never read.** A consumer asks the core to *use* a key: for one host or git remote, for one signature, for one TOTP code, handed to one named sink. Only `reveal` hands a value back, and only behind the sealed prompt.
- **Default deny.** Nothing may do anything with a key unless a rule allows it.
- **Every attempt is recorded,** allowed or denied, before the value is used. When the record cannot be written, the value is not used (fail closed).
- **No plaintext cache.** The core holds a value only for the duration of one operation; it is zeroed when dropped. Providers keep values sealed at rest and in memory where they can.
- **Time and I/O are inputs.** The core reads no clock: every request carries its `now`.

## Architecture

```mermaid
flowchart LR
  subgraph consumers["consumers"]
    git["git credential helper"]
    ssh["ssh-agent"]
    ede["eDE (later): Secret Service, NM agent"]
    ci["CI runner (later)"]
  end
  core["ekeys core: Keys (router, policy, audit)"]
  prompt["sealed prompt (eDE)"]
  subgraph providers["providers, in lookup order"]
    vault["Local vault (E2E, P2P)"]
    kp["KeePassXC (browser protocol, read-only)"]
    bw["Bitwarden (MCP, later)"]
    os["OS keyring (later)"]
  end
  log["signed team log (identity)"]
  consumers --> core
  core <--> prompt
  core --> providers
  vault <--> log
  core -- "audit" --> log
```

## Item model

An item is metadata plus one secret value. Metadata is what `list` returns; the value never leaves the core except through the operations below.

| Kind | `kind` | Value | Operations |
|---|---|---|---|
| Login | `login` | password (UTF-8); `username` in the metadata | `use`, `present`, `reveal` |
| Token | `token` | token (UTF-8) | `use`, `present`, `reveal` |
| SSH key | `ssh_key` | Ed25519 seed, 32 bytes; `public` in the metadata | `sign`, `reveal` |
| Signing key | `signing_key` | Ed25519 seed, 32 bytes; `public` in the metadata | `sign`, `reveal` |
| TOTP | `totp` | the shared secret (bytes); `totp` parameters in the metadata | `totp`, `reveal` |
| Note | `note` | text (UTF-8) | `present`, `reveal` |

Metadata (`Meta`): `id` (provider-unique), `provider`, `name`, `kind`, `scope` (`local`, `user` or `{"team": "<hex>"}`), `hosts` (globs the item is bound to), `remotes` (normalised git remotes it is bound to), `labels`, `username`, `public` (`ssh-ed25519 AAAA…` for keys, derived from the seed by the provider), `totp` (`digits`, `period`, `algorithm`: `sha1`, `sha256`, `sha512`), `revision` (from 1, +1 per put), `updated` (the `now` of the last put).

A bound item (non-empty `hosts` or `remotes`) is used only for a target it is bound to, whatever the policy says: a host matches one of `hosts`; a remote matches one of `remotes`, or its host one of `hosts`. Sinks are not bound.

Git remotes are normalised to `host/path` before anything compares them: scheme, user, port, a trailing `.git` and `/` are dropped, the host is lower-cased. `https://github.com/Niach/rerusted.git`, `git@github.com:Niach/rerusted.git` and `ssh://git@github.com:22/Niach/rerusted` are all `github.com/Niach/rerusted`. Fixture: `remotes.json`.

## Policy: key × who × where

Fixture: `policy.json`.

- **Who** asks, written `kind:id`: `agent:<session>`, `app:<widget>`, `ci:<repo>/<job>`, `repo:<owner>/<name>`, `device:<device>`. A device is the person at that device. The shell sets who from the connection it serves (a session's socket, a widget's port, the seat); an asker never names itself.
- **Where** the value goes, written `kind:value`: `host:<host>`, `remote:<host>/<path>`, `sink:<name>`. `sign`, `totp`, `put`, `rotate` and `share` usually have no where.
- **Actions:** `use`, `sign`, `totp`, `present`, `reveal`, `put`, `rotate`, `share`, `list`.
- **A rule** names items (`*`, `name:<glob>`, `label:<label>`, `kind:<kind>`, `scope:<local|user|team>`, `provider:<id>`), who (`*` or a `kind:<glob>`), where (a list of patterns; empty means anywhere, including no where), actions (`*` for all), an `effect` (`allow`, the default, or `deny`) and `prompt` (ask on the sealed prompt first). Globs know only `*`, which matches any run of characters, `/` and `.` included; hosts compare without case.
- **Deciding:** a matching deny rule denies (`denied_by_rule`). Otherwise a matching allow rule without `prompt` allows. Otherwise a matching allow rule with `prompt` asks. Otherwise it is denied (`no_rule`). A rule with a where matches only a request with a target that one of its patterns matches.
- **List** shows an item to whoever any allow rule names for it, for any action and any where, unless a deny rule for `list` names them.
- **Reveal** is for a person only (`device:*`); an agent, app, CI job or repo is denied (`reveal_needs_person`) whatever the rules. When the rules let a person reveal, the sealed prompt is asked anyway.
- **The sealed prompt** is a hook (`SealedPrompt`) that only the root of a shell installs (on eDE: drawn outside every capture, no agent can click it). Without one, everything that needs a prompt is denied (`no_prompt`); a declined prompt is `declined`.

Deny reasons: `no_rule`, `denied_by_rule`, `not_bound`, `wrong_kind`, `reveal_needs_person`, `no_prompt`, `declined`, `not_found`, `read_only`.

## Consumer interface

`Keys` is the core. It holds the providers in lookup order, the policy, the audit sink, the sealed prompt and the sinks. Every call takes an `Ask { who, now }`. Fixture: `consumer.json`, replayed against four setups (memory provider; local vault; local vault read on a second device after sync; local vault restored from its entries).

| Call | Returns |
|---|---|
| `list(ask)` | metadata of the items the asker may see, providers in lookup order, by name within one |
| `find(ask, action, where, kinds)` | the first item, in lookup order, of one of `kinds`, bound to `where` and not denied |
| `use_secret(ask, item, where, f)` | runs `f(&Value)`; the value is dropped right after. For `login` and `token` |
| `sign(ask, item, where?, data)` | an Ed25519 signature (64 bytes) |
| `totp(ask, item)` | the code at `ask.now` (RFC 6238) |
| `present(ask, item, sink)` | hands the value to the sink registered under that name |
| `reveal(ask, item)` | the value, for a person behind the sealed prompt |
| `put(ask, provider, draft)` | the new item's metadata |
| `rotate(ask, item, value?)` | the new metadata; with no value an SSH or signing key gets a new seed and a login a new password; tokens, TOTP and notes need one |
| `share(ask, item, team)` | copies the item into a team scope of the first provider that holds it; metadata of the copy |

## Provider interface

A Rust trait now, shaped so that it maps one to one onto the WIT world in [`crates/ekeys/wit/ekeys.wit`](../../crates/ekeys/wit/ekeys.wit) (native, WASM or MCP later).

- `info()`: id, name, whether it is writable, the scopes it holds.
- `list()`: metadata of every item. No values.
- `get(id)`: the value. Called only by the core, inside a checked operation.
- `put(put)`: creates (`id` empty) or replaces an item; returns its metadata with the new revision.
- `watch(cursor)`: what changed since `cursor` (added, updated, removed), and the next cursor. Polled; a stream later.

Providers in lookup order (decided 2026-12-02): local vault, KeePassXC, Bitwarden (MCP), OS keyring. A read-only provider answers `put` with `read_only`.

## Audit

Every attempt of `use`, `sign`, `totp`, `present`, `reveal`, `put`, `rotate` and `share` writes one record: `at`, `who`, `action`, `item` (`provider/id`), `where`, `outcome` (`allowed`, `approved` after a prompt, or `denied:<reason>`). The record is written before the value is used. The local vault writes it into the signed log of the item's space (a team item's into the team log, so the team sees it; a user item's into the user space; a local item's stays on the device).

## Local vault

The default provider: end-to-end encrypted, P2P only.

- **Spaces.** A `user` item lives in the user space: a team in the signed team log (`identity`) whose members are the user's own devices, which let each other in and take each other out ([`02-identity-scopes-sync.md`](02-identity-scopes-sync.md)). A `team` item lives in that team's log. A `local` item lives on this device only and has no replication endpoint.
- **Keys from the identity.** The epoch keys of a space are the team keys of its log: made by a device, sealed per member device with HPKE to the sealing key derived from the device's seed, which is certified up to the user key of the 24 words. A `local` item's key derives from the device seed.
- **Item keys.** Each item revision has its own key:
  - space items: `SHA-256("rerusted/keys/item/1" ‖ epoch key ‖ team ‖ id ‖ revision as u64 BE)`, the id as its UTF-8 bytes;
  - local items: `SHA-256("rerusted/keys/local/1" ‖ device seed ‖ id ‖ revision as u64 BE)`.
- **Values** are XChaCha20-Poly1305 under the item key with a random 24-byte nonce. Associated data: `"rerusted/keys/value/1" ‖ team (32 zero bytes for local) ‖ id ‖ revision as u64 BE ‖ kind as one byte` (login 0, token 1, ssh_key 2, signing_key 3, totp 4, note 5). Test vectors: `crates/ekeys/tests/vectors/vault-v1.txt`, computed in Python (PyNaCl).
- **Records.** What the vault writes into a log's payload is JSON with `"v": 1`: `item` (id, revision, metadata, the epoch's key id, nonce, ciphertext), `audit` (one audit record) or `epoch` (empty, makes the log rotate when no key is held by exactly the members). The team log encrypts the payload once more under the epoch key, so a relay sees neither names nor values; what the log keeps decrypted in memory is metadata and the value's ciphertext.
- **Which revision wins.** The highest revision; between two equal revisions of two devices, the lower author id, then the higher payload number.
- **Removing a device rotates the epoch.** Revoking one of the user's devices (or removing a member from a team space) makes the log rotate the team key; the device that did it re-seals every item of that space under the new epoch. The removed device keeps what it had already been able to read: a revoked device's values are to be rotated, which the vault marks (`exposed` list) but cannot do by itself.
- **Sync** is the team log's: heights and entries over any transport (eNet/iroh later). Restoring a vault from the entries and the device seed gives the same items.

## KeePassXC provider

Read-only logins from a running KeePassXC (`ekeys::keepassxc`), through the browser-integration protocol that KeePassXC-Browser speaks. Fixture: `keepassxc.json`, computed with PyNaCl by `crates/ekeys/tests/vectors/keepassxc.py`; the provider must send those bytes exactly.

- **Transport.** KeePassXC 2.7 and later listen on `$XDG_RUNTIME_DIR/app/org.keepassxc.KeePassXC/org.keepassxc.KeePassXC.BrowserServer`. On that socket a message is bare JSON, one object after another; the 4-byte length prefix of native messaging is only between a browser and `keepassxc-proxy`, which this crate does not need. The caller picks the socket: the crate reads no environment. A `Transport` (send, receive, reset) carries whole messages, so the protocol logic is tested without a socket. KeePassXC may push a notification (`database-locked`, `database-unlocked`) before an answer; it is skipped by its `action`.
- **Session.** Per connection: `change-public-keys` in the clear with a new X25519 key, a client id and a nonce; KeePassXC answers with its key. Every later message is sealed with NaCl `crypto_box` (X25519, XSalsa20-Poly1305). A request carries nonce `n`; its answer must carry `n + 1` (little-endian increment) outside and inside the sealed part, or it is refused (a replayed answer does not open). The next request takes `n + 2`.
- **Association.** `associate` sends a new id key; KeePassXC asks the person to confirm and name it, and keeps the id key in the database's custom data as `KPXC_BROWSER_<name>`. The association (`{"id", "key"}`, the key in base64) is the caller's to persist: the provider returns it and takes it back (`with_association`), and writes nothing anywhere. Whoever holds it may ask for logins while the database is open, so it is as secret as a password. Each new connection checks it with `test-associate`.
- **Items.** The protocol has no "list all": `list` asks `get-logins` for `https://<host>` for each host the provider is configured with. An item's id is the entry's UUID (lower-case hex), its kind `login`, its scope `local`, its `username` the entry's user name, its `hosts` the configured hosts it was returned for (KeePassXC does not send the entry's URL). `get` asks the item's first host again and returns the password. "No logins found" (error 15) is an empty answer; a locked database (error 1) or any other error makes the provider unavailable for that call, and the session is dropped.
- **Watch** polls `list` and diffs it against the last poll: added, updated (another name, user name or hosts, or another password: compared by a salted hash that stays in memory), removed. A revision starts at 1 and counts the updates this provider saw; `updated` is 0, since KeePassXC does not say.
- **Read-only.** `info().writable` is false; `put` answers `read_only`, and so do `put` and `rotate` through the core.
- **Not used:** `get-totp` returns the current code, not the shared secret, which a `totp` item needs, so TOTP entries are not offered. KeePassXC 2.8's `get-database-entries` lists every entry, but only behind a setting the person must turn on; a later option.
- **Headless test.** `tests/keepassxc_real.rs` (ignored by default) starts a KeePassXC on a throwaway database with its own `HOME`, XDG directories, `TMPDIR` and user name, `QT_QPA_PLATFORM=offscreen`, `--minimized` (showing its window crashes KeePassXC 2.8.0 offscreen) and no session bus, in a short directory (a socket path must fit the 108 bytes of `sun_path`). The `associate` dialog cannot be clicked headless, so the database is imported from XML that already holds the association in its custom data; `AlwaysAllowAccess` in the throwaway config confirms access to entries.

## Consumers (stubs)

- **git credential helper** (`consumers::git`): reads git's `key=value` lines; `get` asks for the target `remote:<host>/<path>` (or `host:<host>` without a path), finds a `login` or `token` in lookup order and writes `username` and `password`. `store` and `erase` are ignored: Keys is changed through `put`, not by git. A coding agent's shell can run `git credential fill`; until tokens are injected at the network edge, a rule that lets an agent `use` a token lets it read it.
- **ssh-agent** (`consumers::ssh_agent`): the agent protocol's `REQUEST_IDENTITIES` (the `ssh_key` items the asker may `sign` with) and `SIGN_REQUEST` (Ed25519) over a stream; everything else is `FAILURE`. Built on `list` and `sign`: the seed stays in the core.

## Not yet

- OS keyring and Bitwarden providers; writing to KeePassXC (`set-login`), and its TOTP secrets.
- The sealed prompt itself, on eDE; the Secret Service and NetworkManager agent.
- CI secrets sealed to the runner's install key.
- Hardware unlock (TPM, FIDO2 hmac-secret); locking memory against swap.
- A store for the vault's entries and the device seed at rest.
