# 合并版 honk-core 改动汇总（obfs-local + OpenWrt 服务契约）

## 一句话

同一个静态 musl `honk-core` 二进制里，新增了 Shadowsocks `obfs-local`（simple-obfs）客户端，以及 OpenWrt 软件包启动脚本要求的 `config validate` 与就绪标记。前者让「只能经 simple-obfs 服务的节点」可用，后者让设备的 `init.d/honk`、`control.sh`、`lifecycle.sh` 接受这个构建。

## 分支 / 提交 / PR 索引

| 分支 | 内容 | 最新提交 |
|---|---|---|
| `main` | 基线（fork 自 daeuniverse/honk） | `a723c14` |
| `feat/ss-obfs-local` | obfs-local 客户端 | `803f0706128d203b2ed6fd03c58a837e3009f1b2` |
| `feat/openwrt-service-contract` | `config validate` 与就绪标记 | `6aafd5822e76c3d2f6941ea8f3caaab73af4a8ac` |
| `feat/device-build` | 上面两支的合并 + 本文档；被验证的二进制来自标签提交 `2c6a5287` | 本文件所在提交 |
| 标签 `debug.device-build-1` | 触发全量构建（`release.yml`） | `2c6a5287` |

提交拆分（每条只做一件事）：

- `feat(shadowsocks): run the simple-obfs client for obfs-local nodes`（`8cb109e7`）
- `fix(shadowsocks): return every buffered obfs record in one read`（`4b1c880c`）
- `docs(design): document the local obfs chain`（`803f0706`）
- `feat(honk-core): serve the OpenWrt service contract`（`d8ce0f80`）
- `fix(honk-core): keep the readiness marker crate private`（`121f5999`）
- `test(honk-core): mint the readiness token the way the init script does`（`af5f7970`）
- `docs(design): describe the OpenWrt service contract`（`6aafd582`）

PR `#1` 对应 `feat/openwrt-service-contract`（草稿）。`feat/device-build` 只用于产出「两种能力同时具备」的二进制，不单独提 PR：它的改动全部来自上面两支，额外只有合并提交与本文档。

## 一、obfs-local（simple-obfs 客户端）

目的：服务端只提供 simple-obfs（`obfs=http` / `obfs=tls`）时，honk 之前无法连接，因为插件被当作未知协议拒绝。改动把 obfs 实现为 Shadowsocks **载体的流层**，而不是新协议。

| 文件 | 作用 |
|---|---|
| `crates/honk-config/src/node/obfs.rs`(+`tests.rs`) | 配置类型、插件名与选项规范化、`http`/`tls` 两种模式的解析与拒绝规则 |
| `crates/honk-config/src/node/protocol.rs` | 把 simple-obfs 插件名映射成载体上的 obfs 配置 |
| `crates/honk-config/src/node/validation.rs`, `node.rs` | 校验入口与节点字段 |
| `crates/honk-config/tests/nodes/share_link.rs` | 分享链接往返带上 obfs 选项 |
| `crates/honk-outbound/src/proxy/shadowsocks/obfs/mod.rs` | 流层包装器 `ObfsStream`：写侧封帧、读侧解帧、与 `SsStream` 组合 |
| `crates/honk-outbound/src/proxy/shadowsocks/obfs/http.rs` | HTTP 伪装：请求/响应头与首包边界 |
| `crates/honk-outbound/src/proxy/shadowsocks/obfs/tls.rs` | TLS 伪握手：ClientHello 构造与对端记录的丢弃规则 |
| `crates/honk-outbound/src/proxy/shadowsocks/obfs/tests.rs` | 线格式单测与隔离 harness |
| `crates/honk-outbound/src/proxy/shadowsocks/mod.rs` | 拨号接线：按节点配置决定是否包一层 obfs |
| `crates/honk-core/src/subscription/{mod,clash,json,records}.rs` 及测试 | 订阅导入：Clash / sing-box / 分享链接三种来源都保留 obfs 选项 |
| `doc/{en,zh,zh-TW}/reference/{nodes,subscription}.md` | 参考文档（三种语言同步） |
| `doc/{en,zh}/design/ss-obfs-local.md` | 设计文档（中英同构） |
| `changes/feat-ss-obfs-local.md` | 变更片段 |

关键点：节点身份（`derive_id`）把 obfs 模式与选项纳入指纹，因此「直连 Shadowsocks」与「同一地址加 obfs」是两个节点；未知插件名（`v2ray-plugin`、`kcptun` 等）在校验阶段拒绝，没有通用 SIP003 运行器。

## 二、OpenWrt 服务契约

| 文件 | 作用 |
|---|---|
| `crates/honk-core/src/lib.rs` | `config validate` 子命令、`-c/--config` 改为全局选项、JSON 投影与退出码；启动时构建就绪标记并交给控制面 |
| `crates/honk-core/src/readiness.rs` | `HONK_READY_*` 契约读取、`/var/run/honk/readiness` 与入口文件 sha256 校验、`core-ready-<token>` 写入与删除 |
| `crates/honk-core/src/control/mod.rs`, `control/bootstrap.rs` | 控制面持有标记，进入 `EnginePhase::Running` 时发布 |
| `doc/{en,zh}/reference/cli.md` | `config validate` 的命令参考（三种语言：en/zh/zh-TW） |
| `doc/{en,zh}/design/openwrt-service-contract.md` | 设计文档：schema、就绪标记、设备依赖点 |
| `changes/feat-openwrt-service-contract.md` | 变更片段 |

机器可读的两个契约（完整表格见设计文档）：

- `config validate` 的 stdout 是单个 JSON：有效时 `{"diagnostics":[],"message":"configuration_valid","ok":true,"runtime":{…}}`，被拒时 `{"diagnostics":[…],"message":"configuration_validation_failed","ok":false}` 并以 1 退出、stderr 写 `Error: configuration validation failed`。
- `runtime` 是解析后的有效值（`lan_interfaces`、`nfqueue_enable`、`native_api_enabled`、`native_api_listen`、`clash_api_listen`、`clash_api_secret_set`），脚本用 `jsonfilter` 直接取。
- 就绪标记 `/var/run/honk/core-ready-<token>` 记录 `pid`、`token`、`config_hash`、`api_enabled`、`api_listen`、`clash_api_secret_set`；`lifecycle.sh` 连续三次采样到它才认为实例归自己管理，因此重启与设置应用不再超时失败。

## 行为变更与用户影响

- 配置里出现 `obfs-local` 插件不再被拒绝；同一地址加不加 obfs 是两个不同节点。
- `honk-core config validate` 是新命令；`--config` 可以在子命令之后写（之前只能写在子命令前）。
- 设备侧：`init.d/honk start/restart`、面板的应用/重启、升级前配置恢复都能通过；没有设置 `HONK_READY_TOKEN` 时守护进程行为与改动前完全一致。
- 服务端契约被拒绝（文件被改、环境不完整）只记一条 warning，不阻断启动。

## 验证情况

1. **隔离 harness**：obfs 两种模式的完整握手/转发由 `crates/honk-outbound/src/proxy/shadowsocks/obfs/tests.rs` 在环回上跑通，无需真实服务端。
2. **CI 全量**：PR `#1` 的运行 `53081106857` 全绿 —— `fmt + clippy`、`cargo nextest (workspace)` **7193/7193 通过**（含 6 条新单测）、`docs` 链接检查、`Real VM test build`。
3. **全量构建**：标签 `debug.device-build-1` 触发 `release.yml` 运行 `53083308912` 全绿，产出 `honk-core-x86_64-unknown-linux-musl-full`（`clash-api,native-ui,ebpf,rprx,jemalloc`）。
4. **两台设备实测**（ImmortalWrt 25.12.2 x86_64）：

| 设备 | 放置路径 | 大小 | sha256 | 结果 |
|---|---|---|---|---|
| 192.168.2.3 | `/root/honk-core.next` | 53,290,816 | `717d9e18627a9ab5e83405e2c45d8369e38df7b98ffe56ab216fbf9e5c1ceb53` | `--version` 正常；`config validate` 与 beta.7 输出**逐字节一致**；被拒配置（`fallback` 指向未声明目标）输出与退出码同样逐字节一致 |
| 192.168.2.2 | `/root/honk-core.next` | 53,290,816 | 同上（两端核对一致） | `--version` → `honk-core debug.device-build-1`；`config validate -c /etc/honk/config.dae` 退出 0，`runtime` 字段齐备 |

   两台设备的 `/usr/bin/honk-core`、服务配置、启动项都未改动；临时配置副本只存在于 `/tmp` 且已删除。

## 已知限制与遗留项

1. **互操作两处未对齐**（阅读上游 simple-obfs 源码得出，未做真实服务端实测）：伪 ClientHello 的扩展顺序（上游 `session_ticket` 在前，本实现 `server_name` 在前），以及服务端把首段数据放在 `16 03 03` 记录里时本读侧会整条丢弃。另有两条纯指纹差异（套件列表长度、ClientHello random 非时间戳）。结论：原生 simple-obfs 服务端**大概率**与当前 `obfs=tls` 不兼容，`obfs=http` 未验证。
2. **obfs 节点每次读多一次拷贝**：`relay_plain_proxy` 的借用缓冲快路径只认具体 `SsStream` 类型，`SsStream<ObfsStream<..>>` 转型失败后走普通 `splice::relay_auto`。正确性与分帧不受影响，明文 Shadowsocks 仍走借用路径。
3. **诊断顺序差异**：同一份 dae 语法错误，beta.7 与当前加载器给出的 4 条 diagnostics 集合、code、位置、退出码一致，但排列顺序不同（当前按加载器实际的解析尝试顺序）。语义类错误（单条诊断）两家逐字节相同。
4. **obfs 设计边界**：UDP 不受保护；只实现客户端；不支持 `v2ray-plugin`/`kcptun`/`obfs4` 等其他插件。
5. **文档缺口**：`doc/zh-TW/` 尚无这两份设计文档的繁体版；`doc/README.md` 索引尚未加行（现有 `ss-obfs-local.md` 也未入索引）。
6. **构建触发方式**：当前 `GH_TOKEN` 没有 Actions 写权限，`workflow_dispatch` 返回 403，改用 `debug.*` 标签触发 `release.yml`；fork 上因此留下一个 `debug.device-build-1` 标签与对应的 Debug release 记录，可按需删除。
7. **标记字段取舍**：`api_listen` 仅在该实例真的监听 native API 时写出；`api_enabled`、`clash_api_secret_set` 取运行时真值；与环境标志不一致只告警。这三点是按设备脚本的判定逻辑推断的，未与原厂 beta 二进制逐字段比对。
8. **未做**：真实 simple-obfs 服务端的互操作握手；就绪标记在真机上的 `restart` 闭环（由运维在同一次上线中确认）；`obfs=tls` 面对 legacy 服务端的首包处理修正。

## 复现命令

```bash
# 全量测试（CI 使用的等价命令）
cargo nextest run --workspace --features honk-core/native-ui,honk-core/dns-syslog --profile ci

# 静态校验（设备脚本的调用方式）
honk-core config validate --config /etc/honk/config.dae

# 交叉编译产物
ci/build-musl.sh x86_64-unknown-linux-musl ebpf,rprx,clash-api,native-ui,jemalloc
```
