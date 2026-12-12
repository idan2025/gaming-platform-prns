# Engine pin

The decision to fork is `PLAN.md` §7. This file records *what is pinned*, *what
the fork changes*, and *how to move the pin* — the three things §7 says must live
next to the dependency.

## The pin

| | |
| --- | --- |
| Fork | `https://github.com/idan2025/Prns` (fork of `KenAKAFrosty/Prns`) |
| Branch | `platform/main-2026-12-12` |
| Rev | `9a09b112b70abad8951fc46749c80bae6cea4b87` |
| Base | upstream **`main` at `04ecaef60`** (`v0.3.8-hotfix.1` plus website-deploy commits; crates report `0.3.8`) |
| Declared in | `Cargo.toml` `[workspace.dependencies]` |

**The platform and `svencoop-prns` no longer run the same engine tree.** The
standalone app's vendored copy (`/home/pi/svencoop-prns-clone/vendor`) is still
upstream `v0.3.7` plus the two patches below; the platform moved to
`hotfix.5` on 2026-09-23, to untagged upstream `main` on 2026-10-06, and to
`main` past `v0.3.8-hotfix.1` on 2026-12-12. The old pins (`platform/0.3.7` at
`33f0a839`, `platform/0.3.7-hotfix.5` at `71e02528`, `platform/main-2026-10-06`
at `fe63af99`) are kept on the fork so those trees stay reproducible.

That makes the wire-compatibility requirement in `PLAN.md` §5 something to
*measure*, not something inherited. It was measured before the move, with the
v0.1.10 `sc-rns-bridge` binary built from `svencoop-prns-clone` (its `src/` is
unchanged since the `v0.1.10` tag) against a `game-bridge` built on this pin,
over a TCP interface, with a UDP echo server standing in for the game:

| Server | Client | Discovered by announce | 32 / 600 / 1400 B round-trip |
| --- | --- | --- | --- |
| v0.1.10 (`v0.3.7`) | platform (`hotfix.5`) | yes | all three |
| platform (`hotfix.5`) | v0.1.10 (`v0.3.7`) | yes | all three |
| v0.1.10 (`v0.3.7`) | platform (`main` `fe63af99`) | yes | all three |
| platform (`main` `fe63af99`) | v0.1.10 (`v0.3.7`) | yes | all three |
| v0.1.10 (`v0.3.7`) | platform (`main` `9a09b112`) | yes | all three |
| platform (`main` `9a09b112`) | v0.1.10 (`v0.3.7`) | yes | all three |

(The `fe63af99` rows were run 2026-10-06, `sc-rns-bridge` built from
`svencoop-prns-clone` at `1efb4a5`, whose `src/` and `vendor/` are unchanged
since `v0.1.10`. The `9a09b112` rows were run 2026-12-12 from the same
`1efb4a5`.)

No test in `cargo test` crosses engine versions, so **repeat that run before
every pin move** — a green suite on one engine proves nothing about the other.

## What the fork adds

One commit on top of upstream `main` (`04ecaef60`). It began as an unrecorded edit inside
the vendored copy in `svencoop-prns` (`c9ec90b` and earlier); as a real commit it
rebases onto a future Prns release with conflicts shown instead of silently
lost.

### Retired: `c393bae7` — expose announce `app_data` on `Diagnostic::AnnounceHeard`

**Upstream carries this now**, as `app_data: &'a [u8]`
(`prns-runtime/core/src/runtime/event.rs:145` at `fe63af99`), so the patch was
dropped rather than rebased. The only caller change was a borrow: the field is
a slice, not an owned buffer. What follows is kept because it is why the field
matters.

`prns-runtime/core/src/runtime/event.rs`, plus a `..` in the tokio impl's
`tracing_events.rs`.

Upstream's `AnnounceHeard` carries `{destination, hops, source_interface}` only.
The destination hash is one-way, so an announce listener cannot recover the
announcer's aspect, identity, or name from it. **Without this patch there is no
server browser** — see `PLAN.md` §3.1. The field is `AnnounceAppDataBytes`
(owned, capped at 316 B) and is already covered by the announce's own Ed25519
signature, so the metadata is tamper-evident for free (`PLAN.md` §3.2).

Plausibly useful upstream; worth offering as a PR.

### `fe63af99` — size the link plaintext cap for game-sized datagrams

(`33f0a839` on `platform/0.3.7`, `71e02528` on `platform/0.3.7-hotfix.5`;
cherry-picked onto each base without conflict. It now sits at `link.rs:28`.)
Still needed: upstream `main` and `trunk` both still size it off
`BROADCAST_MTU` (`prns-core/src/engine/commands/link.rs:23`).

`prns-core/src/engine/commands/link.rs`.

```
upstream: MAX_SEND_TO_LINK_PLAINTEXT_LEN = link_mdu(BROADCAST_MTU = 500) =  431
fork:     MAX_SEND_TO_LINK_PLAINTEXT_LEN = link_mdu(2048)                = 1967
```

with `link_mdu(mtu) = ((mtu - IFAC_MIN_LEN(1) - HEADER_MIN_LEN(19) -
TOKEN_OVERHEAD(48)) / 16) * 16 - 1` (`prns-core/src/routing/links/data.rs:35`,
constants in `prns-core/src/wire/limits.rs:22,26` and `crypto/token.rs:18`).

`BROADCAST_MTU` is the floor for broadcast-class packets, not a ceiling for
links — a link negotiates its own MTU and TCP interfaces go far higher
(`MAX_LINK_MTU = 524288`, `routing/links/mod.rs:27`). At 431 B every ~1400 B
GoldSrc datagram needs application-layer fragmentation.

**Consequence for the docs: `1967` is a fact about this fork, not about Prns.**
Anyone reading upstream and expecting 1967 gets 431. It is only a buffer size on
the caller-facing `SendToLinkPayload`, so an unpatched peer still interoperates —
it simply cannot send more than 431 B per call.

`crates/game-bridge/src/lib.rs` holds a `const _: () = assert!(...)` on this
constant, so a pin that loses the patch fails the build rather than quietly
turning `MAX_CHUNK = 1900` into a fragmentation storm. The `app_data` patch is
guarded by a test in the same file.

## Prns *is* on crates.io — and it changes nothing

`PLAN.md` §7 originally justified the fork partly with "Prns is not published on
crates.io". That premise is false: `personal-rns`, `prns-core` and `prns-runtime`
are all published, `0.3.7` included (crates.io, first published 2026-08-08).

The decision stands anyway, on the reason §7 already calls load-bearing: **we
patch the engine.** A registry cannot host our patches. What crates.io does buy
is an alternative *mechanism* — depend on the published versions and redirect
them with

```toml
[patch.crates-io]
personal-rns = { git = "https://github.com/idan2025/Prns.git", rev = "..." }
```

That is worth adopting if a third-party crate ever pulls `personal-rns` from the
registry into our tree (a `[patch]` unifies it; a plain git dep would give us two
copies of the engine and a type mismatch). Until then the direct git dep is
simpler and states the truth: we do not run a published version.

## Moving the pin

1. `git -C /home/pi/prns-fork fetch upstream --tags`
2. Branch `platform/<new tag>` from the tag and cherry-pick the link-cap commit
   — expect a conflict only in `link.rs`; anywhere else means upstream
   restructured and the patch needs rewriting, not merging. Keep the old branch:
   the rev in an old `Cargo.lock` must stay fetchable.
3. Rebuild here; the compile-time assertion and the `app_data` test are the
   gate, then the cross-engine run above.
4. **Then decide separately whether `svencoop-prns` follows.** It may keep its
   `vendor/` copy indefinitely (`PLAN.md` §7). Moving the platform's engine while
   the standalone stays on `v0.3.7` puts the two on different engine trees, which
   is exactly when the §5 wire-compatibility rules stop being free.
5. Update the rev, the base tag, and the diff evidence in this file.

### What moving to `hotfix.5` cost

- **`RemoteControl`.** Every `PrnsNodeRecipe` now takes a `remote_control`
  field, and `RequestEndpoint::handle` receives the node. Every role sets
  `RemoteControlService::Unavailable`: a node's control surface is the agent's
  uplink, not a second one the operator did not ask for.
- **Stack.** The node future no longer fits the 2 MiB `std::thread` default in a
  debug build — `browse_discovery`, `reticulum_query` and `uplink_roundtrip`
  died with `fatal runtime error: stack overflow`. `game_bridge::NODE_THREAD_STACK`
  (16 MiB) is applied to all three node threads.
- **Crypto crates.** The engine moved to `ed25519-dalek`/`x25519-dalek` 3.x.
  None of our crates names either directly, so `Cargo.lock` holds one copy.

### What moving to untagged `main` cost (2026-10-06)

Upstream had not tagged a release past `hotfix.5`, so this pin is a `main`
commit rather than a tag; the branch is named for the date instead.

- **`RemoteControlNodeSetup`.** `PrnsNodeRecipe.remote_control` now takes a
  `RemoteControlNodeSetup` rather than a bare `RemoteControlService`
  (`prns-runtime/core/src/runtime/remote_control.rs:665`). Every role wraps the
  same `RemoteControlService::Unavailable` in `RemoteControlNodeSetup::new`,
  which pairs it with `NoRemoteControlHostControls` — remote control stays off.
  The `RemoteControlHostControls` bound once feared from `trunk` did not land as
  a requirement: `new` supplies the no-op controls.
- Nothing else: `cargo test`, clippy, `scripts/live_roundtrip.py`, the launcher
  (`cargo check` in `launcher/src-tauri`) and the cross-engine run above all
  passed without further change.

### What moving to `main` past `v0.3.8-hotfix.1` cost (2026-12-12)

Upstream's 41 commits since `d2c799d9a` change no source in the crates we
build (`prns-core`, `prns-runtime`, `prns-interfaces/impls/tokio`,
`personal-rns`): they are Heltec V3 firmware, release tooling, the website, and
dependency bumps. The link-cap commit cherry-picked without a conflict.

- **Minimum Rust 1.96.** `prns-interfaces-tokio` now declares
  `rust-version = "1.96"` (`prns-core` 1.95), so ours moved from 1.90 to 1.96
  in `Cargo.toml` and `launcher/src-tauri/Cargo.toml`. CI and the Dockerfile
  build on the latest stable, so nothing else changed.
- **`rustls` 0.23.46** is upstream's advisory floor; all three of our
  lockfiles already had it. The lockfiles changed only in the engine's rev.
- Nothing else: `cargo test`, clippy, `scripts/live_roundtrip.py`, the
  launcher (`cargo check`), the hosted overlay's agent and index tests, and
  the cross-engine run above all passed.

## Offline builds

A pinned git rev needs the network on a first build, which is awkward for a
project selling offline mesh operation (`PLAN.md` §7). Not solved yet. Release
builds will need `cargo vendor` output or a warm registry+git cache; the
Cargo.lock in this repo pins every transitive crate, so the remaining variable is
only the git checkout.
