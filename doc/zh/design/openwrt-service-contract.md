# OpenWrt 服务契约

## 状态

已实现，并在真实的 ImmortalWrt 25.12.2 x86_64 路由器上验证。这份契约存在的原因是 OpenWrt 软件包用 shell 驱动守护进程：`init.d/honk`、`/usr/share/honk/control.sh` 和 `/usr/share/honk/lifecycle.sh` 把 `honk-core` 当作受管服务，缺少下面两样东西时会拒绝启动、重启或把它报告为就绪，而这两样都不在普通的 `honk-core` 构建里。

## 范围

两处新增，都在 `honk-core`：

1. `honk-core config validate` —— 脚本在启动任何东西之前执行的静态准入检查。
2. `core-ready-<token>` 标记 —— 证明「启动起来的进程」就是「加载了通过校验的那份配置的进程」。

除此之外守护进程行为不变。没有脚本导出的那些环境变量时，构建的行为与之前完全一样。

## `config validate`

```text
honk-core config validate [--config PATH]
```

`--config`/`-c` 是全局选项，因此可以写在子命令之后，脚本正是这样调用的。默认值仍是 `/etc/honk/config.dae`。校验走与启动相同的加载器（`load_operator_config`，再走 packet 构建准入），并在数据面、状态库和所有监听器之前停下，所以可以对正在运行的网关执行。

它要求 `--store file`（`configuration validation requires file mode`）和 `.dae` 入口（`configuration file must use the .dae extension`）；这两种失败都不输出 JSON 正文，直接非零退出。

### 输出

stdout 只输出一个 JSON 对象，stderr 为空，退出码 0：

```json
{"diagnostics":[],"message":"configuration_valid","ok":true,"runtime":{"clash_api_listen":"","clash_api_secret_set":false,"lan_interfaces":["br-lan"],"native_api_enabled":true,"native_api_listen":"127.0.0.1:9527","nfqueue_enable":true}}
```

被拒绝的配置输出 `ok:false` 且没有 `runtime` 对象，向 stderr 写 `Error: configuration validation failed`，退出码 1：

```json
{"diagnostics":[{"code":"unknown-routing-target","column":null,"line":null,"message":"routing target is not a declared group or builtin","setting":"routing.fallback"}],"message":"configuration_validation_failed","ok":false}
```

键的顺序固定（`diagnostics`、`message`、`ok`、`runtime`；`runtime` 内按字母序），因为对象经 `serde_json` 的默认有序 map 生成。请把形状、字段名和退出码当作接口：脚本用 `jsonfilter` 只取 `runtime`，其余忽略。

### `runtime`

这里是解析后的有效值，而不是源码里的原文，调用方无需二次解析：

| 字段 | 来源 |
|---|---|
| `clash_api_listen` | `experimental.clash_api.external_controller`；未启用 Clash API 时为空串 |
| `clash_api_secret_set` | `experimental.clash_api.secret` 非空 |
| `lan_interfaces` | `global.lan_interface` |
| `native_api_enabled` | `experimental.native_api.enabled` |
| `native_api_listen` | `experimental.native_api.listen`，未启用时仍报默认值 `127.0.0.1:9527` |
| `nfqueue_enable` | 规范化之后的 `global.nfqueue_enable`，因此 XDP 或 TUN 数据面报 `false` |

### 诊断

每个元素是 `{code, column, line, message, setting}`。没有源码位置的发现，`line` 与 `column` 为 `null`；`column` 从 1 起算、按字节计。拒绝原因排在第一条，其后才是导致它的发现；加载器追加的那份终态副本会与第一条重复，因此被丢弃。

dae 语法错误时，列表是加载器实际尝试过的解析路径集合。2026-12 的 beta 构建排列顺序与当前加载器不同；条目、code、位置和退出码一致。

## 就绪标记

`init.d/honk` 每次启动生成一个 token，把 `<token> <配置的 sha256>` 写入 `/var/run/honk/readiness`，并导出：

```
HONK_READY_TOKEN HONK_READY_CONFIG_HASH HONK_READY_API_ENABLED
HONK_READY_API_LISTEN HONK_READY_CLASH_API_LISTEN HONK_READY_CLASH_API_SECRET_SET
```

`honk-core` 消费它（`crate::readiness`）：

1. 没有 `HONK_READY_TOKEN` 就没有契约、也不写标记。
2. token 必须是小写十六进制与短横线；hash 与两个状态标志必须存在，否则按对应文案拒绝契约（`readiness config hash is missing`、`readiness API state is missing`、`readiness Clash API state is missing`）。
3. `/var/run/honk/readiness` 必须写明这个 token 与 hash，且入口文件的 SHA-256 仍等于 `HONK_READY_CONFIG_HASH` —— 在校验与启动之间被改过的配置永远不会拿到标记。
4. 启动纪元到达 `EnginePhase::Running` 后，写入 `/var/run/honk/core-ready-<token>`（脚本建的 0700 目录下 0600），每行一个 `key=value`：

   ```
   pid=<pid>
   token=<token>
   config_hash=<hash>
   api_enabled=<true|false>
   api_listen=<host:port>
   clash_api_secret_set=<true|false>
   ```

   `api_enabled` 与 `clash_api_secret_set` 取自解析后的配置，`api_listen` 只在该实例真的在监听 native API 时才写；`HONK_READY_*` 只提供「有没有契约」和本次启动的身份，不提供上报值。脚本标志与解析结果不一致时记一条日志，标记仍报告运行时真相。
5. 进程丢弃标记时删除文件；下一次启动会清掉上一个 token 的文件。

契约被拒绝时只记一条 warning，守护进程照常服务：受管网关不能因为标记无法证明就起不来。

## 设备依赖点

| 脚本 | 依赖 |
|---|---|
| `init.d/honk` | `config validate --config "$HONK_CONFIG"` 退出码 0；用 `jsonfilter` 取 `runtime.native_api_enabled`、`native_api_listen`、`clash_api_listen`、`clash_api_secret_set`；把 `HONK_READY_*` 传给守护进程 |
| `control.sh` | 应用设置前跑同一条命令，并额外取 `runtime.nfqueue_enable` |
| `lifecycle.sh` | 连续三次采样到标记里的 `pid`/`token`/`config_hash`/`api_enabled`/`clash_api_secret_set` 才判定「已启动」；用 `api_listen` 等待监听器关闭 |
| `preupgrade-restore.sh` | 恢复备份前跑 `config validate` |

## 测试

- `validated_configuration_matches_the_service_report` 钉住整个有效文档，包括字段顺序。
- `rejected_configuration_names_the_setting_and_exits_non_zero` 钉住被拒文档与退出码路径。
- `config_validate_accepts_the_service_argument_order_and_default_path` 钉住子命令之后的 `--config` 与 `/etc/honk/config.dae` 默认值。
- `configuration_validation_reports_runtime_values_from_the_parsed_file` 证明每个 `runtime` 值都来自文件。
- `marker_names_the_runtime_state_of_this_process` 与 `marker_refuses_a_configuration_that_changed_after_validation` 覆盖标记正文与 hash 闸门。

真机验证用了两台路由器；实测输出见构建汇总文档。
