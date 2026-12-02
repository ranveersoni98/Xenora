# Deterministic local user profiles

`xenora-profile` is an original host-side fixture model for local user and
profile state. It is informed only by public Microsoft XUser documentation. It
is not the guest `xgameruntime` ABI and has no Xbox Live, network, account UI,
authentication-token, real Microsoft account or privilege capability.

The crate has `#![forbid(unsafe_code)]` and no external dependencies.

## Local users and identifiers

A `LocalUserDirectory` is one deterministic game-session fixture containing 1
to 16 validated local users. User order assigns session-local IDs beginning at
one. Handles can query those IDs, but callers must not persist them across
sessions. This follows the public documentation's warning that a local ID is a
game-session identifier rather than a cross-session identity.

Every fixture also has a caller-chosen `fixture_key`. The key exists only so
tests and host middleware can distinguish synthetic fixture users. It is not an
Xbox services ID, XUID, Microsoft account identifier or proof of sign-in.

The built-in fixture is intentionally explicit synthetic data:

- fixture key: `local-fixture-user`
- gamertag: `XenoraLocal`
- locale: `en-US`
- region: `US`

These values are defaults for deterministic tests, not a claim about the host
user, a real Xbox account or the machine's actual locale.

## Gamertags, locale and region

The model exposes modern, modern-suffix, unique-modern and classic gamertag
components using the public component vocabulary. Unique modern appends
`#suffix` only when a nonempty suffix exists. Rust callers can retrieve an
owned UTF-8 string, query its exact byte count or copy it into a caller buffer.
The copy API reports `InsufficientBuffer` before writing anything when the
buffer is short; it does not append a C terminator because it is not the guest
ABI.

Fixture validation bounds components to nonempty UTF-8 without control
characters, at most 64 bytes for modern/classic components and at most 16
ASCII digits for a suffix. Locale tags are bounded ASCII alphanumeric/hyphen
strings. Regions are two uppercase ASCII letters or three digits. These are
Xenora fixture bounds, not claimed Xbox enrollment or gamertag rules.

## Handles and concurrency

`user_handle` opens a closeable handle. `duplicate` creates another handle to
the same user, and `same_user` compares whether two live handles refer to one
user. Closing one duplicate does not close another. Closing the directory
expires every derived handle. One directory supports at most 256 live handles;
closed or dropped handles return their slots. User data is immutable after
validation, so concurrent queries and duplication are race-free.

## Explicit unsupported operations

The following operations always fail with `Unsupported` rather than fabricating
capability or consent:

- account-picker or sign-in UI;
- Xbox Live network authentication;
- authenticated Xbox services tokens;
- account issue resolution UI;
- multiplayer, communications, user-generated-content or authentication
  privilege elevation.

No real account data is read. No network request is made. No guest `XUser`
service registration exists yet; integration remains a separate coordinated
runtime hook.

## Verification

Run:

```sh
cargo test --locked -p xenora-profile
cargo clippy --locked -j 4 -p xenora-profile --all-targets -- -D warnings
```

The integration suite covers deterministic defaults, gamertag components,
exact and short output buffers, malformed fixtures, duplicate keys, duplicate
handles and comparison, independent expiry, directory expiry, explicit network
and privilege failure, handle-table exhaustion/reuse and concurrent duplicate
queries. Evidence is local Apple Silicon host evidence only.
