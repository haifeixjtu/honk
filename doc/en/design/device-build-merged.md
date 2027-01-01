# Merged honk-core build: what changed (obfs-local + OpenWrt service contract)

## In one sentence

One static musl `honk-core` now carries a Shadowsocks `obfs-local` (simple-obfs) client and the `config validate` command plus readiness marker the OpenWrt package requires. The first makes nodes that only speak simple-obfs reachable; the second lets the router's `init.d/honk`, `control.sh` and `lifecycle.sh` accept this build.

## Branch, commit and PR index

| Branch | Contents | Latest commit |
|---|---|---|
| `main` | baseline (fork of daeuniverse/honk) | `a723c14` |
| `feat/ss-obfs-local` | obfs-local client | `803f0706128d203b2ed6fd03c58a837e3009f1b2` |
| `feat/openwrt-service-contract` | `config validate` and the readiness marker | `6aafd5822e76c3d2f6941ea8f3caaab73af4a8ac` |
| `feat/device-build` | the two branches merged, plus this document; the verified binary came from tagged commit `2c6a5287` | the commit holding this file |
| tag `debug.device-build-1` | triggers the full build (`release.yml`) | `2c6a5287` |

Commits, one concern each:

- `feat(shadowsocks): run the simple-obfs client for obfs-local nodes` (`8cb109e7`)
- `fix(shadowsocks): return every buffered obfs record in one read` (`4b1c880c`)
- `docs(design): document the local obfs chain` (`803f0706`)
- `feat(honk-core): serve the OpenWrt service contract` (`d8ce0f80`)
- `fix(honk-core): keep the readiness marker crate private` (`121f5999`)
- `test(honk-core): mint the readiness token the way the init script does` (`af5f7970`)
- `docs(design): describe the OpenWrt service contract` (`6aafd582`)

PR `#1` tracks `feat/openwrt-service-contract` (draft). `feat/device-build` exists only to produce the binary that has both capabilities; it adds nothing beyond a merge commit and this document, so it has no PR of its own.

## Part 1: obfs-local (simple-obfs client)

Why: when the server only offers simple-obfs (`obfs=http` / `obfs=tls`), honk used to reject the plugin as an unknown protocol. The change implements obfs as a **stream layer over the Shadowsocks carrier**, not as a new protocol.

| File | Purpose |
|---|---|
| `crates/honk-config/src/node/obfs.rs` (+`tests.rs`) | configuration types, plugin-name and option normalization, `http`/`tls` parsing and rejection rules |
| `crates/honk-config/src/node/protocol.rs` | maps a simple-obfs plugin name onto carrier obfs settings |
| `crates/honk-config/src/node/validation.rs`, `node.rs` | validation entry points and node fields |
| `crates/honk-config/tests/nodes/share_link.rs` | share-link round trip carries the obfs options |
| `crates/honk-outbound/src/proxy/shadowsocks/obfs/mod.rs` | the `ObfsStream` wrapper: frame on write, deframe on read, composed with `SsStream` |
| `crates/honk-outbound/src/proxy/shadowsocks/obfs/http.rs` | HTTP disguise: headers and the first-payload boundary |
| `crates/honk-outbound/src/proxy/shadowsocks/obfs/tls.rs` | TLS pseudo-handshake: ClientHello construction and the record-discard rules |
| `crates/honk-outbound/src/proxy/shadowsocks/obfs/tests.rs` | wire-format unit tests and the isolated harness |
| `crates/honk-outbound/src/proxy/shadowsocks/mod.rs` | dial wiring: wrap the carrier when the node asks for it |
| `crates/honk-core/src/subscription/{mod,clash,json,records}.rs` and tests | subscription import keeps obfs options for Clash, sing-box and share links |
| `doc/{en,zh,zh-TW}/reference/{nodes,subscription}.md` | reference docs, all three languages |
| `doc/{en,zh}/design/ss-obfs-local.md` | design doc (English and Chinese) |
| `changes/feat-ss-obfs-local.md` | changelog fragment |

Key points: node identity (`derive_id`) includes the obfs mode and its options, so "direct Shadowsocks" and "same address with obfs" are two nodes; unknown plugins (`v2ray-plugin`, `kcptun`, …) are rejected during validation because there is no general SIP003 runner.

See [the obfs design](./ss-obfs-local.md).

## Part 2: OpenWrt service contract

| File | Purpose |
|---|---|
| `crates/honk-core/src/lib.rs` | the `config validate` subcommand, `-c/--config` promoted to a global option, the JSON projection and exit code; builds the readiness marker at startup and hands it to the control plane |
| `crates/honk-core/src/readiness.rs` | `HONK_READY_*` contract, `/var/run/honk/readiness` and entry-file SHA-256 checks, `core-ready-<token>` write and removal |
| `crates/honk-core/src/control/mod.rs`, `control/bootstrap.rs` | the control plane holds the marker and publishes it at `EnginePhase::Running` |
| `doc/{en,zh,zh-TW}/reference/cli.md` | command reference for `config validate` |
| `doc/{en,zh}/design/openwrt-service-contract.md` | design doc: schema, readiness marker, device dependencies |
| `changes/feat-openwrt-service-contract.md` | changelog fragment |

The two machine-readable contracts (full tables in the design doc):

- `config validate` prints one JSON object: `{"diagnostics":[],"message":"configuration_valid","ok":true,"runtime":{…}}` when valid, `{"diagnostics":[…],"message":"configuration_validation_failed","ok":false}` with exit 1 and `Error: configuration validation failed` on stderr when rejected.
- `runtime` holds the effective post-parse values (`lan_interfaces`, `nfqueue_enable`, `native_api_enabled`, `native_api_listen`, `clash_api_listen`, `clash_api_secret_set`) so the scripts read them with `jsonfilter` instead of re-parsing.
- `/var/run/honk/core-ready-<token>` records `pid`, `token`, `config_hash`, `api_enabled`, `api_listen`, `clash_api_secret_set`; `lifecycle.sh` treats the instance as managed only after three consecutive ticks see it, so restarts and settings applies no longer time out.

See [the service contract design](./openwrt-service-contract.md).

## Behaviour and user impact

- `obfs-local` in a configuration is accepted instead of rejected; the same address with and without obfs is two distinct nodes.
- `honk-core config validate` is new, and `--config` may now follow the subcommand (it used to be accepted only before it).
- On the router: `init.d/honk start/restart`, panel applies and pre-upgrade restores now pass.
- Without `HONK_READY_TOKEN` the daemon behaves exactly as before; a rejected contract logs one warning and never blocks startup.

## Verification

1. **Isolated harness**: both obfs modes complete handshake and forwarding over loopback in `crates/honk-outbound/src/proxy/shadowsocks/obfs/tests.rs`, no real server needed.
2. **Full CI**: PR `#1` run `53081106857` is green — `fmt + clippy`, `cargo nextest (workspace)` **7193/7193** (including 6 new tests), the `docs` link check and `Real VM test build`.
3. **Full release build**: tag `debug.device-build-1` ran `release.yml` `53083308912` green, producing `honk-core-x86_64-unknown-linux-musl-full` (`clash-api,native-ui,ebpf,rprx,jemalloc`).
4. **Two routers** (ImmortalWrt 25.12.2 x86_64):

| Device | Path | Size | SHA-256 | Result |
|---|---|---|---|---|
| 192.168.2.3 | `/root/honk-core.next` | 53,290,816 | `717d9e18627a9ab5e83405e2c45d8369e38df7b98ffe56ab216fbf9e5c1ceb53` | `--version` works; `config validate` is **byte-identical** to the beta.7 output; a rejected configuration (`fallback` naming an undeclared target) is byte-identical too, exit code included |
| 192.168.2.2 | `/root/honk-core.next` | 53,290,816 | same (checked on both ends) | `--version` → `honk-core debug.device-build-1`; `config validate -c /etc/honk/config.dae` exits 0 with every `runtime` field present |

   `/usr/bin/honk-core`, the service configuration and the boot entries were left untouched on both; temporary configuration copies existed only under `/tmp` and were deleted.

## Known limits and follow-ups

1. **Two interoperability gaps** (read from the upstream simple-obfs source, not measured against a real server): the pseudo-ClientHello extension order (upstream puts `session_ticket` first, this client puts `server_name` first), and a server that puts its first data record inside `16 03 03` loses that record because the read side discards `0x16` wholesale. Two further differences are fingerprint-only (cipher-suite list length, ClientHello random not a timestamp). Consequence: a native simple-obfs server is **probably** incompatible with the current `obfs=tls`; `obfs=http` is unverified.
2. **One extra copy per read on obfs nodes**: the borrowed-buffer fast path in `relay_plain_proxy` only recognizes the concrete `SsStream` types, so `SsStream<ObfsStream<..>>` falls back to `splice::relay_auto`. Correctness and framing are unaffected; plain Shadowsocks keeps the borrowed path.
3. **Diagnostics order differs**: for one dae syntax error the two builds report the same four diagnostics, codes, spans and exit code, but in a different order (the current loader's own attempt order). A semantic single-diagnostic rejection is byte-identical between them.
4. **obfs design boundaries**: UDP is unprotected; client only; no `v2ray-plugin`/`kcptun`/`obfs4`.
5. **Documentation gaps**: `doc/zh-TW/` has no Traditional Chinese copy of the two new design pages, and `doc/README.md` has no index rows for them (the existing `ss-obfs-local.md` is unindexed too).
6. **Build trigger**: the current `GH_TOKEN` has no Actions write permission, so `workflow_dispatch` returns 403 and a `debug.*` tag drives `release.yml` instead. That leaves tag `debug.device-build-1` and its Debug release entry on the fork; both can be deleted.
7. **Marker field choices**: `api_listen` is written only while the instance really listens on the native API; `api_enabled` and `clash_api_secret_set` come from the runtime truth; a disagreement with the script's flags is only logged. These three are inferred from the device scripts' decision logic, not compared field by field with the vendor beta binary.
8. **Not done**: interop against a real simple-obfs server; the readiness marker's restart loop on a device (operations confirms it during the same rollout); the `obfs=tls` first-record fix for legacy servers.

## Reproduction

```bash
# the workspace gate CI uses
cargo nextest run --workspace --features honk-core/native-ui,honk-core/dns-syslog --profile ci

# how the router calls it
honk-core config validate --config /etc/honk/config.dae

# the cross build
ci/build-musl.sh x86_64-unknown-linux-musl ebpf,rprx,clash-api,native-ui,jemalloc
```
