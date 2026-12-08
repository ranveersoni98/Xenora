# Deterministic local user profiles

`xenora-profile` is an original host-side fixture model for local user and
profile state. It is informed only by public Microsoft XUser documentation. It
is not the guest `xgameruntime` ABI and has no Xbox Live, network, account UI,
authentication-token, real Microsoft account or privilege capability.

The crate forbids unsafe code. It uses the workspace's Unix libc binding for no-follow, nonblocking opens.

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

## Persistent settings

A `GuestProfileStore` keeps a display name and up to 256 typed settings in
one dedicated host directory. Values can be booleans, integers, UTF-8 strings,
or bytes. String and byte values are bounded to 64 KiB, and the original
`XNPROF01` file is bounded to 1 MiB. Its CRC-32 detects accidental corruption.
Explicit saves synchronize a temporary file before publishing the replacement.
Named profile selection reads only the stored file. The named profile's
`locale` and `region` settings must be valid UTF-8 fixture values before a
replacement can be saved.

## Named local profiles for CLI runs

Choose an absolute host profile root and create a named profile for synthetic
guest runs.

```sh
export XENORA_PROFILE_ROOT="$HOME/Library/Application Support/Xenora/profiles"
xenora profiles create player-one --display-name "Player One" --locale en-US --region US
xenora profiles list
xenora profiles inspect player-one
XENORA_LOCAL_PROFILE=player-one xenora run --experimental --pe application.exe --gdk-runtime synthetic
```

Profile keys use 1 to 64 lowercase ASCII letters, digits, underscores or
hyphens. `local-fixture-user` is reserved for the built-in profile. The
management commands' `--root` option takes precedence over the environment.
Create writes one `guest-profile.xnpr` in the key's own directory on a
filesystem with hard-link support and refuses an existing key. List and
inspect read existing profiles. Creation reserves
the key's directory before publishing the file. An interrupted create can
leave an incomplete directory. Locale and region
default to `en-US` and `US`. See the settings format above for the bound on
each value.

A worker reads the selected profile before the guest adds its user. The
profile supplies the classic and modern gamertag. User handles have
session-local IDs, while the named profile's key supplies a stable synthetic
identity across worker processes. Local saves follow the profile key and
the title's service configuration ID. Changes to a profile's display name
leave its save ownership tied to the key. An unset `XENORA_LOCAL_PROFILE` uses
the built-in `XenoraLocal` profile and its existing save namespace. A missing,
corrupt, or invalid explicitly selected profile fails `XUserAddAsync`.

Both profile settings are host environment variables. Values passed with
guest `--env` do not affect host profile selection. One profile is selected
per worker. Consult the public distinction between a session-local ID and an
Xbox services identity in [Microsoft's XUser documentation](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xuser/structs/xuserlocalid?view=gdk-2510).

## Explicit unsupported operations

The following operations always fail with `Unsupported` rather than fabricating
capability or consent:

- account-picker or sign-in UI;
- Xbox Live network authentication;
- authenticated Xbox services tokens;
- account issue resolution UI;
- multiplayer, communications, user-generated-content or authentication
  privilege elevation.

The partial guest `XUser` service uses synthetic local identities. The host
profile store contains local fixture settings. Guest account UI, profile change
notifications and profile-to-controller assignment remain unsupported.

## Verification

Run:

```sh
cargo test --locked -p xenora-profile
cargo test --locked -p xenora --test save_root
cargo clippy --locked -j 4 -p xenora-profile --all-targets -- -D warnings
```

The integration suite covers deterministic defaults, gamertag components,
exact and short output buffers, malformed fixtures, duplicate keys, duplicate
handles and comparison, independent expiry, directory expiry, explicit network
and privilege failure, handle-table exhaustion/reuse and concurrent duplicate
queries. The named-profile tests exercise exact typed settings, private
create-only publication, corrupt and symlinked storage, and read-only
selection. The ordinary CLI tests run original PE guests in fresh workers
to check gamertags and save isolation across profiles and titles. Evidence
is local Apple Silicon host evidence only.
