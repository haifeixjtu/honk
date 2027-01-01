# OpenWrt service contract

## Status

Implemented and verified against a real ImmortalWrt 25.12.2 x86_64 router. The contract exists because the OpenWrt package drives the daemon from shell: `init.d/honk`, `/usr/share/honk/control.sh` and `/usr/share/honk/lifecycle.sh` treat `honk-core` as a managed service and refuse to start, restart or report it without two things a plain `honk-core` build did not publish.

## Scope

Two additions, both in `honk-core`:

1. `honk-core config validate` — a static admission check the scripts run before they start anything.
2. The `core-ready-<token>` marker — proof that the process that started is the one that loaded the file that was validated.

Nothing else about the daemon changes. A build without the environment the script exports behaves exactly as before.

## `config validate`

```text
honk-core config validate [--config PATH]
```

`--config`/`-c` is a global option, so the argument may follow the subcommand, which is how the scripts call it. The default stays `/etc/honk/config.dae`. Validation runs the same loader as startup (`load_operator_config`, then the packet-build admission) and stops before the datapath, the state db and every listener, so it is safe to run against a live gateway.

It requires `--store file` (`configuration validation requires file mode`) and a `.dae` entry (`configuration file must use the .dae extension`); both failures exit non-zero without a JSON body.

### Output

One JSON object on stdout, nothing on stderr, exit 0:

```json
{"diagnostics":[],"message":"configuration_valid","ok":true,"runtime":{"clash_api_listen":"","clash_api_secret_set":false,"lan_interfaces":["br-lan"],"native_api_enabled":true,"native_api_listen":"127.0.0.1:9527","nfqueue_enable":true}}
```

A rejected configuration prints `ok:false` with no `runtime` object, writes `Error: configuration validation failed` to stderr and exits 1:

```json
{"diagnostics":[{"code":"unknown-routing-target","column":null,"line":null,"message":"routing target is not a declared group or builtin","setting":"routing.fallback"}],"message":"configuration_validation_failed","ok":false}
```

Keys are emitted in a fixed order (`diagnostics`, `message`, `ok`, `runtime`; the runtime keys are alphabetical) because the object is built through `serde_json`'s default sorted map. Treat the shape, the field names and the exit code as the interface; the scripts read `runtime` with `jsonfilter` and ignore the rest.

### `runtime`

The effective post-parse values, not the raw source, so a caller never re-parses the file:

| Field | Source |
|---|---|
| `clash_api_listen` | `experimental.clash_api.external_controller`; empty when the Clash API is off |
| `clash_api_secret_set` | `experimental.clash_api.secret` non-empty |
| `lan_interfaces` | `global.lan_interface` |
| `native_api_enabled` | `experimental.native_api.enabled` |
| `native_api_listen` | `experimental.native_api.listen`, default `127.0.0.1:9527` even when the API is off |
| `nfqueue_enable` | `global.nfqueue_enable` after normalization, so an XDP or TUN datapath reports `false` |

### Diagnostics

Each element is `{code, column, line, message, setting}`. `line` and `column` are `null` when the finding has no source span; `column` is 1-based and counts bytes. A rejection is listed first, then the findings that led to it; the terminal copy the loader appends would repeat that first entry and is dropped.

For a dae syntax error the list is the set of parse attempts the loader made. The 2026-12 beta build listed them in a different order than the current loader; the entries, codes, spans and exit code match.

## Readiness marker

`init.d/honk` mints a token per start, records `<token> <sha256-of-config>` in `/var/run/honk/readiness`, and exports:

```
HONK_READY_TOKEN HONK_READY_CONFIG_HASH HONK_READY_API_ENABLED
HONK_READY_API_LISTEN HONK_READY_CLASH_API_LISTEN HONK_READY_CLASH_API_SECRET_SET
```

`honk-core` consumes it (`crate::readiness`):

1. Without `HONK_READY_TOKEN` there is no contract and no marker.
2. The token must be lowercase hex and dashes; the hash and both state flags must be present, otherwise the contract is rejected with the matching message (`readiness config hash is missing`, `readiness API state is missing`, `readiness Clash API state is missing`).
3. `/var/run/honk/readiness` must name this token and hash, and the SHA-256 of the entry file must still equal `HONK_READY_CONFIG_HASH` — a configuration edited between validation and start never gets a marker.
4. Once the startup epoch reaches `EnginePhase::Running` the daemon writes `/var/run/honk/core-ready-<token>` (0600 in the script's 0700 directory) with one `key=value` per line:

   ```
   pid=<pid>
   token=<token>
   config_hash=<hash>
   api_enabled=<true|false>
   api_listen=<host:port>
   clash_api_secret_set=<true|false>
   ```

   `api_enabled` and `clash_api_secret_set` come from the parsed configuration and `api_listen` is written only when the native API actually listens; `HONK_READY_*` supplies presence and the start identity, never the reported values. A disagreement between the script's flags and the parsed file is logged and the marker still reports the runtime truth.
5. The file is removed when the process drops the marker, and the next start deletes the previous token's file.

A rejection is logged as a warning and the daemon keeps serving: a managed gateway must not fail to boot because a marker could not be proven.

## Device dependencies

| Script | Depends on |
|---|---|
| `init.d/honk` | `config validate --config "$HONK_CONFIG"` exit 0; `jsonfilter` over `runtime.native_api_enabled`, `native_api_listen`, `clash_api_listen`, `clash_api_secret_set`; `HONK_READY_*` handed to the daemon |
| `control.sh` | the same command before a settings apply, plus `runtime.nfqueue_enable` |
| `lifecycle.sh` | `pid`/`token`/`config_hash`/`api_enabled`/`clash_api_secret_set` in the marker for three consecutive ticks before "started"; `api_listen` to wait for the listener to close |
| `preupgrade-restore.sh` | `config validate` before restoring a backup |

## Tests

- `validated_configuration_matches_the_service_report` pins the whole valid document, field order included.
- `rejected_configuration_names_the_setting_and_exits_non_zero` pins the rejected document and the exit-code path.
- `config_validate_accepts_the_service_argument_order_and_default_path` pins `--config` after the subcommand and the `/etc/honk/config.dae` default.
- `configuration_validation_reports_runtime_values_from_the_parsed_file` proves each `runtime` value comes from the file.
- `marker_names_the_runtime_state_of_this_process` and `marker_refuses_a_configuration_that_changed_after_validation` cover the marker body and the hash gate.

Device verification used two routers; see the build summary for the observed output.
