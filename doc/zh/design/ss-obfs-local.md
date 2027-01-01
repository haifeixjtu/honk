# Shadowsocks obfs-local（simple-obfs）客户端

指定 SIP003 `obfs-local` 插件的 Shadowsocks 节点，现在会经过一层字节级伪装。这层伪装把 Shadowsocks 密文流包装成一次 HTTP 升级请求或一条 TLS 会话，位置在密文流和 TCP socket 之间，节点模型的其他部分一概不变。

客户端同时实现了 `obfs=http` 和 `obfs=tls`。不提供服务端、不支持 UDP，也不支持第二种插件。

## 状态

| 项目 | 值 |
| --- | --- |
| 分支 | `feat/ss-obfs-local` |
| 提交 | `8cb109e`（功能）、`4b1c880`（粘包记录读取修复） |
| CI | GitHub Actions `release.yml`，run `52981016946`：`1895 passed / 0 failed`，18 个 job 全绿，产出 12 个矩阵构建 |
| 更早一次 CI | `52977508550` 产生了 `left: 17 / right: 35` 失败，由 `4b1c880` 修复 |
| 配置单测 | 13 个，位于 `crates/honk-config/src/node/obfs/tests.rs` |
| 线格式单测 | 15 个，位于 `crates/honk-outbound/src/proxy/shadowsocks/obfs/tests.rs` |
| 隔离 harness | 14 passed，位于仓库外，通过 `#[path]` 编译真实的 `http.rs`、`tls.rs`、`mod.rs` |
| 真机检查 | ImmortalWrt 25.12.2，x86_64；`x86_64-unknown-linux-musl` 静态二进制，53,270,208 字节，sha256 `b2abc5fb…807c7`，`/root/honk-obfs-local`，`--help` 正常输出 |
| 未验证 | 通过支持 obfs 的服务端完成真实拨号与转发，两种模式都没有 |

面向用户的约定已经写在[节点参考](../reference/nodes.md)和[订阅参考](../reference/subscription.md)里。本文描述的是那些句子背后的设计。

## 范围

包含：

- 在 `crates/honk-config/src/node/obfs.rs` 中，把 SIP002 的 `plugin` 与 `plugin_opts` 规范化为三个受支持插件名的语义。
- 在配置加载阶段校验这些选项，入口是 `crates/honk-config/src/node/validation.rs` 的 `Node::validate_protocol_inner`。
- 节点身份：在 `crates/honk-config/src/node/protocol.rs` 的 `Node::dial_shape_fingerprint` 中，让同一组选项无论怎么写都只算一个节点 ID。
- 字节伪装层本身，位于 `crates/honk-outbound/src/proxy/shadowsocks/obfs/`，以及它在 `crates/honk-outbound/src/proxy/shadowsocks/mod.rs` 中的三个接线点。
- 订阅准入，让 obfs 节点不再在导入时被跳过。

刻意不包含：插件的服务端、UDP 伪装、`v2ray-plugin`、`kcptun` 和其余 SIP003 插件，以及对节点 wire 格式或协议表的任何改动。

## 为什么做成流层而不是新协议

插件是某个 Shadowsocks 节点的属性，不是一种协议。本节记录为什么实现留在 Shadowsocks 出站内部。

### 协议槽位是固定的

honk 的节点模型是封闭枚举加固定事实表。新增一个协议不是局部改动，而是全线扩列：

| 面 | 位置 | 新增协议要付出的代价 |
| --- | --- | --- |
| 节点枚举与变体 | `crates/honk-config/src/node/protocol.rs` | 一个新的 `NodeProtocol` 变体与 `OutboundConfig` 变体，以及所有穷尽匹配 |
| 扁平 wire 形态 | `crates/honk-config/src/node/wire.rs`，`FLAT_NODE_FIELDS` | 新字段名、往返映射，以及针对其他协议的拒绝规则 |
| 能力表 | `crates/honk-outbound/src/descriptor.rs`，`ProtocolDescriptor` | 新增一行，填 `supports_udp`、池化、裸 TCP 复用、generation runtime 和分享 scheme |
| 分发 | `crates/honk-outbound/src/proxy/` 与 `ProxyRegistry` | 一个注册 handler，要满足 `TcpOutbound`，声明 UDP 还要满足 `PacketOutbound` |
| 分享链接 | `crates/honk-config/src/share_link/` | scheme、query 映射、编码器和丢失规则 |
| 订阅 | `crates/honk-core/src/subscription/` | Clash、SIP008、sing-box 和客户端记录各加一个分支 |
| 身份 | `Node::derive_id` | 一段指纹贡献外加兼容性说明 |
| 控制面 | `crates/honk-core/src/control/` | 所有投影节点的地方都要读写新字段 |

流层包装只碰一个节点类型、一条拨号路径和一份字节布局。它不新增变体、不新增 wire 字段、不新增描述符行、不新增分享 scheme。

### 与 Shadowsocks 载体的组合关系

obfs 不承载应用字节，它伪装的是 Shadowsocks 编解码器已经产出的字节。密文层负责 salt、子密钥派生和分块帧，伪装层负责首个请求或包在密文外面的记录帧。两层正交且顺序相接，正好就是一个 `AsyncRead`/`AsyncWrite` 包装器：

- 现有 `SsStream<T>` 编解码器原样复用——`cipher_stream` 对 `SsTransport` 泛型，所以 legacy 与 2022 两套前导码可以跑在包装器之上；
- 包装器自己也实现 `SsTransport`，因此 `into_parts`、`socket` 和 `TcpPressure` 采样都能穿过它继续工作；
- 连接池、组评分、健康探测、链式拨号和 relay 看到的都是普通的 `ProxyStream`。

做成两个协议槽位在事实层面也说不通。`obfs=http` 与 `obfs=tls` 只差一条连接的头几个字节，是同一插件的两种模式，不是两种协议。而 obfs 完全保护不了数据报：新协议行必须声明 `supports_udp` 为 false，可它的节点依然在发原生 Shadowsocks UDP，描述符表无法表达这种混合节点。

### 代价对比

| 关注点 | 新协议 | 流层包装（所选方案） |
| --- | --- | --- |
| `NodeProtocol` 变体 | 一个，若按模式拆则两个 | 无 |
| wire 字段 | 新增，并要给其他协议加拒绝规则 | 无；`plugin`/`plugin_opts` 本来就有 |
| 描述符行 | 每种模式一行 | 无 |
| 分享 scheme | 一个，外加编码器和丢失规则 | 无；SIP002 本来就带 `plugin` |
| 身份兼容 | 新的指纹贡献加 ID 迁移方案 | 只做加法，且对无插件节点不生效 |
| UDP 的真实性 | 必须报「无 UDP」，但 UDP 实际可用 | 不变：UDP 原样透传，不加伪装 |
| 新增代码 | handler、注册表、描述符、链接代码 | 约 1,000 行生产代码（`obfs.rs` 218 行，`obfs/` 821 行），另有约 800 行测试 |
| 新增插件名的影响 | 若 obfs 是协议，则什么也不用改 | 同样不用改；插件名允许列表是唯一的闸门 |

包装方案剩下的代价，是 `honk-config` 里一层很薄的规范化与校验壳，以及下面描述的三个拨号接线点。

## 分层与数据流

```mermaid
flowchart TD
    N[带插件的 Shadowsocks 节点] --> R["ObfsConfig::for_node"]
    R -->|"Ok(None)：无插件"| P["SsStream over T"]
    R -->|"Ok(Some)：有插件"| D["ObfsStream over T"]
    D --> E["SsStream over ObfsStream"]
    P --> X[ProxyStream]
    E --> X
    X --> Y["honk-core relay"]
    T["T = TcpStream，或 dial_over 的装箱载体"] -.-> P
    T -.-> D
```

解析在每次拨号时做一次，且早于密文层写入任何字节：`ObfsConfig::for_node` 读取节点的 `obfs_options()`，把服务端 host 和端口折进去做缺省填充，返回 `Ok(None)` 或一个按模式的 spec。随后 `ObfsStream::new` 构造对应的写侧与读侧状态，所以一条连接不会再解析配置。

`obfs=http` 的线上字节：

```text
首包
  GET /<uri> HTTP/1.1 CRLF
  Host: <obfs-host>[:port] CRLF
  User-Agent: curl/7.<n> CRLF
  Upgrade: websocket CRLF
  Connection: Upgrade CRLF
  Sec-WebSocket-Key: <16 个随机字节的 base64> CRLF
  Content-Length: <紧随其后的载荷精确字节数> CRLF
  CRLF
  <载荷>
后续写
  <载荷>
```

`obfs=tls` 的线上字节：

```text
首包
  16 03 01 <u16 记录体长度>           记录头，HANDSHAKE
    01 <u24 记录体长度>                ClientHello
    03 03                              握手版本
    <32 个随机字节>                    random
    20 <32 个随机字节>                 session_id
    <u16 28> <28 字节密码套件>         固定列表
    01 00                              compression_methods = [null]
    <u16 扩展区长度>
      00 00 <u16> <u16> 00 <u16 n> <n 字节>   server_name = obfs-host
      00 23 <u16 长度> <载荷>                 session_ticket = 载荷
后续写
  17 03 03 <u16 记录体长度>            APPLICATION_DATA，记录体 <= 16384
  <载荷片段>
```

两种模式下，伪装层看到的首个载荷都不是应用数据，而是 Shadowsocks 的前导码：legacy 路径先写随机 salt，2022 路径先写 salt 加加密的内层头。这也是为什么 `http` 连接的 `Content-Length` 等于 salt 长度——仓内测试 `an_obfs_node_wraps_the_dial_in_a_fake_http_upgrade` 断言的正是这一点。

## 配置：规范化与校验

`crates/honk-config/src/node/obfs.rs` 是唯一决定「插件是否受支持、选项是什么意思」的地方。分享链接、各订阅方言、dae 配置面和校验最终都走到这里，而模块不在节点里改写收到的写法——规范化是按需推导出来的，不写回。

### 插件名与书写形态

`is_supported_obfs_plugin(name)` 只比较第一个 `;` 之前的部分，去掉首尾空白后，以大小写不敏感的方式与 `obfs-local`、`simple-obfs`、`obfs` 比较。同一个函数服务四个订阅导入器，所以「这个节点归不归我们」在全仓只有一个答案。

同一组选项的两种写法都被接受：

| 写法 | 例子 |
| --- | --- |
| 内联在 `plugin` 里 | `plugin = "obfs-local;obfs=http;obfs-host=cdn.example"` |
| 独立键 | `plugin = "obfs-local"`，`plugin_opts = "obfs=http;obfs-host=cdn.example"` |

SIP002 链接两种都可能出现，所以 `crates/honk-config/src/share_link/options.rs` 会把 `plugin` 在第一个 `;` 处拆成 `plugin` 加 `plugin_opts`，并把 `plugin-opts` 和 `plugin_opts` 都当作独立形态的 query 名接受。配置层随后重新合并它们：先解析内联的剩余部分，取不到再回落到 `plugin_opts`。

### 选项键、别名与缺省值

| 选项 | 接受的键 | 缺省值 | 说明 |
| --- | --- | --- | --- |
| 模式 | `obfs=`、`mode=` | `http` | `http` 或 `tls`，大小写不敏感 |
| Host | `obfs-host=`、`host=` | 该节点的服务端地址 | 同时用作 `Host` 头与 SNI |
| URI | `obfs-uri=`、`uri=` | `/` | 伪请求的请求目标，仅 `http` 模式 |

不同别名重复声明但取值一致时被接受。`obfs.rs` 里的 `assign` 保留第一个值，拒绝第二个不同的值，所以 `obfs=http;mode=http` 合法，而 `obfs=http;mode=tls` 不合法。空的 `key=` 条目被跳过，没有 `=` 的条目不合法。

`ObfsOptions::host_or` 与 `uri_or_default` 在拨号时应用这两个缺省值，因为 host 的缺省值依赖节点。CLI 和 API 永远看不到被物化的缺省值，存储的节点保持 `None`。

### 拒绝项

下面每一条都发生在配置校验阶段，在任何 socket 存在之前。`obfs_options()` 返回的元组会指明是哪个字段带上了坏值：名字问题报 `plugin`，其余一律报 `plugin_opts`。

| 条件 | 报错文本 | 字段 |
| --- | --- | --- |
| Trim 后插件名为空，例如 `";obfs=http"` | `plugin name must not be empty` | `plugin` |
| 插件名不是那三个之一 | `unsupported Shadowsocks plugin; only obfs-local is supported` | `plugin` |
| 内联选项与存储的 `plugin_opts` 同时存在 | `plugin and plugin_opts both carry obfs options` | `plugin_opts` |
| 某个选项条目没有 `=` | `plugin option must be key=value` | `plugin_opts` |
| 选项键不属于那六个 | `unsupported obfs plugin option` | `plugin_opts` |
| 模式值既非 `http` 也非 `tls` | `obfs mode must be http or tls` | `plugin_opts` |
| 两个别名给出不同的模式、host 或 URI | `conflicting obfs mode`、`conflicting obfs host`、`conflicting obfs uri` | `plugin_opts` |
| 模式为 `tls` 且设置了 URI | `obfs-uri requires the http obfs mode` | `plugin_opts` |
| Host 为空 | `obfs-host must not be empty` | `plugin_opts` |
| Host 超过 249 字节，或含空白、控制字节、`:`、`/` | `obfs-host must be a bare host name` | `plugin_opts` |
| URI 不以 `/` 开头 | `obfs-uri must start with /` | `plugin_opts` |
| URI 超过 255 字节，或含空白、控制字节 | `obfs-uri must not contain whitespace` | `plugin_opts` |

两个长度上限不是为了好看。上游对端把 host 名拼进一个固定的 256 字节缓冲区，并自己追加 `:port`，更长的名字会被截断成坏掉的头；而这两个值都会被原样拼进请求行或 SNI 扩展，所以空白和控制字节是拒绝而不是转义。

名字问题早于任何选项被读取，所以写成 `plugin = "v2ray-plugin;tls"` 的节点报的是插件，而不是它的选项。

有一种组合刻意不算错误：只有 `plugin_opts` 而没有 `plugin`。选项没有指定插件，也就不选择任何线上变化；`obfs_options()` 返回 `Ok(None)`，节点带着这段元数据按明文 Shadowsocks 拨号。保留而不删除，是为了让分享链接和订阅的往返不丢字段。订阅准入更严格，会把这类节点当作不支持的插件处理（见[五个闸门](#五个闸门)）。

### 校验在哪里执行

`Node::validate_protocol_inner` 会为每个 Shadowsocks 节点调用 `obfs_options()`，并把错误元组转成 `ValidationFailure`，最终成为分类为 `Validation`、code 为 `invalid-config-value` 的 `DetailedConfigError`，字段路径按报出的键扩展。加载配置文件、导入分享链接和刷新订阅都要经过这个函数，所以不存在绕过校验直接拨号的路径。

拨号路径会再查一次：`ObfsConfig::for_node` 把同一个元组映射成 `anyhow` 错误。绕过校验的节点因此是拨号失败，而不是回落到明文 Shadowsocks——这正是 `obfs/mod.rs` 注释里记录的那条「never a silent fallback」不变量。

## 节点身份

`Node::derive_id` 是唯一的身份来源，`OutboundConfig::dial_shape_fingerprint` 贡献的是「节点如何拨号」那部分配置形态。obfs 扩展了这份贡献，并且写成对任何不使用它的节点都不可见。

### 规范化后的指纹字段

对 Shadowsocks 节点，指纹在既有字段之后追加：

```text
|obfs:<http|tls>[|obfs-host:<host>][|obfs-uri:<uri>]
```

只追加规范化后的值，这正是两种写法能一致的原因：

- `plugin = "obfs-local;obfs=http;host=cdn.example"`；
- `plugin = "obfs-local"`，`plugin_opts = "obfs=http;host=cdn.example"`。

两者都规范化成模式 `http`、host `cdn.example`、无 URI，于是推导出同一个 ID。走缺省值的选项不贡献任何字节，所以只写 `obfs-local` 和写 `obfs-local;obfs=http` 也是同一个节点，这与它们完全相同的线上行为一致。

取值会经过 `identity_field`，它转义 `|` 和 `\`，所以带竖线的 URI 无法伪造字段边界。`obfs-uri` 虽然只影响伪请求行也被计入：两个发送不同请求目标的节点，在线上就是不同的节点。

### 三种结果

| `obfs_options()` | 指纹 | 结果 |
| --- | --- | --- |
| `Ok(None)`——没有插件，或有选项而无插件 | 不追加任何内容 | ID 与插件功能出现之前逐字节相同；存量配置里没有任何节点改变 |
| `Ok(Some(options))` | 上面的规范化字段 | 插件节点获得一次新 ID，可以接受，因为它此前根本拨不通 |
| `Err(..)` | 原始的 `\|plugin:` 与 `\|plugin-opts:` 值 | 两个坏法不同的节点保持两个 ID |

错误分支是为诊断服务的，不是为拨号。没有它，所有被拒节点会塌缩成同一个指纹，校验就会对第二个报「duplicate endpoint identity」，把真实原因盖住。有了它，每个不可用节点各自被报一次，并点明插件问题。

### 为什么规范化不是可选项

分享链接编码器会改写写法。在 `crates/honk-config/src/share_link/encode.rs` 中，`plugin` 不含 `;` 且 `plugin_opts` 非空的节点会被写成单个 `plugin=<name>;<options>` 参数；其他组合写成 `plugin` 加 `plugin-opts`。导入时再把合并形态拆回两个字段。

`crates/honk-config/tests/nodes/share_link.rs` 里的 `share_links_round_trip_all_ten_protocols_and_reject_lossy_fields` 钉住的正是这次改写：它对每条编码后的链接重新导入，要求 `outbound` 和 `derive_id()` 都不变；该测试末尾还构造了一个内联写法的节点，编码、再导入，要求 `outbound` 不变。若身份取自原始的 `plugin`/`plugin_opts` 字符串，同一组选项就会变成两个节点——两个 ID、两条订阅条目、两个组成员，以及一条本该属于单个节点的重复 ID 告警。

`crates/honk-config/src/node/obfs/tests.rs` 的 `equivalent_spellings_share_one_node_identity` 直接断言这条性质，覆盖 ID 和编码后的链接；`a_configured_plugin_changes_node_identity` 断言其反面：无插件节点的身份material 中不含 `plugin` 文本，而加上插件会改变 ID。

## obfs 流层

```mermaid
flowchart LR
    subgraph W[写侧]
        WW["Writing::Http(RequestHeader) 或 Writing::Tls(RecordWriter)"] --> WI[载体]
    end
    subgraph R[读侧]
        RI[载体] --> RR["Reading::Http(ResponseHeader) 或 Reading::Tls(RecordReader)"]
    end
```

### 共享包装器

`ObfsStream<S>` 持有载体、一份写侧状态和一份读侧状态。两个状态都是覆盖两种模式的小枚举，所以分派是对字段的 match，不是 vtable。`AsyncRead`/`AsyncWrite` 转发到当前状态，`poll_flush`/`poll_shutdown` 则原样转发给载体——伪装层从不把写入缓存起来等以后发，因此 flush 就是载体的 flush。

`split` 产出 `ObfsRead<R>` 与 `ObfsWrite<W>`，把同一份状态带到拆分后的两半。包装器能对编解码器保持透明，靠的是 `SsTransport` 实现：

| 方法 | 行为 |
| --- | --- |
| `into_parts` | 通过载体自己的 `SsTransport` 拆分，把读状态移进 `ObfsRead`、写状态移进 `ObfsWrite`，并把载体的 `TcpPressure` 原样返回 |
| `socket` | 返回载体的物理 socket，因此 `SsStream` 的压力观测采样到的仍是真实 TCP socket，而不是包装器 |

编解码器完全不需要知道有个包装器存在。

### obfs=http 写侧

`RequestSpec` 持有拨号时抽取的每连接材料：host、端口、请求目标、16 字节随机 WebSocket key，以及随机的 `curl/7.<70..99>.<0..9>` user agent。`RequestHeader` 持有已编码的请求和一个写游标，并在首个非空载荷到来时才惰性构造请求，因为 `Content-Length` 必须等于那个载荷的精确长度。

状态机：

1. 空载荷直接返回 `Ready(Ok(0))`，不碰载体。
2. 还没有编码请求时，按本次载荷长度编码一个。
3. 写入请求剩余字节并推进游标。载体接受 0 字节是 `WriteZero`；`Pending` 原样返回，让调用方挂起。
4. 请求全部发出后写载荷，返回被接受的字节数。

游标让一个部分写出的请求可以续写，所以分片接受请求头的载体产出的字节流与一次接受完的完全相同。第 4 步返回的载荷计数就是调用方 `write_all` 重试时携带的进度，因此请求头写短了绝不会导致载荷字节被重复计数。

`Host` 头在服务端端口不是 80 时追加 `:<port>`，与浏览器行为一致；请求目标就是配置的 `obfs-uri`，缺省 `/`。

### obfs=http 读侧

`ResponseHeader` 在密文层看到第一个字节之前丢弃对端的伪响应头，然后交出其后的内容。

状态：一个 `pending` 缓冲区、读游标 `pos`、扫描水位 `scanned`，以及 `done` 标记。

1. 在 `pending` 未扫描部分里找 `\r\n\r\n`。命中则把 `pos` 设到标记之后并置 `done`。
2. 未命中时保留末尾三个字节（标记可能跨越下次读取），然后追加一次 512 字节读取。
3. 累积到 8192 字节仍无标记是 `InvalidData`（`obfs response header is too long`）；标记之前遇到流结束是 `UnexpectedEof`（`obfs response header is truncated`）。
4. `done` 之后先服务缓冲区里的字节，缓冲排空后直接读载体。

水位是标记检测能跨多次读取保持正确的原因：可能仍然组成 `\r\n\r\n` 的尾部会被重扫，它之前的部分不会被重扫。

### obfs=tls 写侧

`ClientHelloSpec` 持有 host 和两个 32 字节随机值（handshake random 与 session ID）。`RecordWriter` 持有已编码的 hello、它的写游标、hello 已经覆盖了多少载荷字节，以及在建记录的头部与记录体游标。

记录布局常量就在写侧旁边：`MAX_TLS_RECORD` 为 16384，`RECORD_HEADER` 为 5，伪 hello 使用记录版本 `0x0301` 与握手版本 `0x0303`、32 字节 session ID、固定 28 字节密码套件列表（14 个套件），以及按此顺序排列的两个扩展：`server_name`（`0x0000`）携带 `obfs-host`，随后 `session_ticket`（`0x0023`）携带载荷。

写状态机：

1. 首个非空写：按 `16384 - overhead()` 计算 `ticket_capacity()`，其中 `overhead()` 是固定 hello 前导（110 字节）、SNI 框架（9）、ticket 框架（4）与 host 名之和。取 `min(payload.len(), capacity)` 字节作为 ticket，编码 hello，通过游标写出。
2. hello 全部被接受后返回 `Ready(Ok(hello_covered))`。载荷更大的调用方带着剩余部分重试，此时走记录路径。
3. 记录路径：只要还有载荷，就开一条记录体长度为 `min(remaining, 16384)` 的记录，写 `17 03 03 <len>`，再写记录体，并把记录体字节计为已消费。
4. 记录中途遇到 `Pending`：已有字节被接受时返回 `Ready(Ok(consumed))`，一个字节都没接受时返回 `Pending`，所以大写入绝不会报告它没做到过的进度。

帧游标（`header_pos`、`body_pos`、`body_len`）能跨越短写存活，所以逐字节接受的载体产出的字节与一次接受完的完全相同。`a_tls_write_dripped_in_single_bytes_sends_the_same_records` 钉住这一点。

### obfs=tls 读侧

`RecordReader` 持有两个缓冲区：`wire` 收纳尚未切帧的载体字节，`pending` 收纳尚未上交的已解码载荷，另有一个 `fake_data_seen` 标记。

1. `poll_fill` 先整理 `wire`，再解析缓冲区里所有完整记录，之后——仅当 `pending` 仍为空——才从载体再读一块并循环。
2. `parse_record` 需要五个头部字节，拒绝声明长度超过 16384 的记录（`obfs tls record is too long`），记录体不完整时继续等，然后按内容类型分派：
   - 第一条之后的 `0x17` 追加进 `pending`；
   - 第一条 `0x17` 是对端的伪加密握手，丢弃；
   - `0x16` 与 `0x14` 丢弃；
   - 其他类型是 `InvalidData`（`obfs tls record type 0x..`）。
3. `poll_read` 让 `poll_fill` 填充，然后把 `pending` 中至多 `out.remaining()` 字节拷出去。
4. 流结束且 `wire` 为空是正常结束；流结束时留下不完整记录是 `UnexpectedEof`（`obfs tls record is truncated`）。

两条性质对正确性至关重要：

- **一次调用交回所有完整记录。** 解析会一直循环到没有完整记录为止，然后才去读载体。早先的版本每次读取只解析一条记录，于是一个承载 35 字节载荷、跨两条记录的报文段只上交了 17 字节，剩下 18 字节留给下一次 poll。CI 全量抓到它，报错正是 `left: 17 / right: 35`；`4b1c880` 是修复，`a_reply_split_into_tiny_fragments_is_reassembled` 与 harness 的粘包用例一起钉住它。`pending` 不是「攒满再给」的缓冲：只要调用方有空间就立刻排空。
- **不会漏出未切帧的字节。** 与 HTTP 读侧在请求头之后直接透传载体不同，TLS 读侧永远不交出没切过帧的字节；`pending` 为空时它去读更多，而一条永远补不齐的记录是错误而不是载荷。

### 帧上限与首包边界

| 量 | 值 | 位置 |
| --- | --- | --- |
| TLS 记录体上限 | 16384 | `MAX_TLS_RECORD`，写侧分帧、首包切分与读侧解析共用 |
| 不含 host 的 hello 开销 | 123 字节 | 5 记录头 + 4 握手头 + 2 版本 + 32 random + 1 session-id 长度 + 32 session id + 2 套件长度 + 28 套件 + 2 压缩方法 + 2 扩展区长度，再加 SNI 框架 9 与 ticket 框架 4 |
| ticket 容量 | `16384 - 123 - host.len()` | 推导得出，不可配置 |
| `obfs-host` 上限 | 249 字节 | `MAX_HOST_LEN` |
| 伪 HTTP 响应头上限 | 8192 字节 | `MAX_RESPONSE_HEADER` |

首包边界有两种情形，都有仓内测试覆盖：

| 首包 | 结果 |
| --- | --- |
| 恰好 `ticket_capacity()` 字节 | 一条记录体正好 16384 字节的 hello 记录；本次写不产生 `17` 记录，写侧把载荷长度报为已覆盖 |
| 多出 1 字节 | hello 覆盖 `ticket_capacity()` 字节并报为已消费；调用方重试，剩下的 1 字节成为首条 `17 03 03 00 01` 记录 |

因为首个载荷是 Shadowsocks 前导码，实际首包就是 16 字节（legacy AES-128）、32 字节（legacy AES-256/ChaCha）或更长（2022，salt 加内层头）的一段字节——在任何现实的 `obfs-host` 下都落在一条 hello 之内。

## 拨号接线

### 三个入口

`ShadowsocksHandler` 有三条获取服务端载体的路径，三者都先解析 obfs，然后共用同一段中继收尾：

| 入口 | 载体 | 伪装层解析时机 |
| --- | --- | --- |
| `dial` | `crate::util::connect_proxy` 得到的 `TcpStream` | 连接之前，所以坏选项不会开出 socket |
| `dial_with_tcp` | 调用方已经连好的 `TcpStream` | 写前导码之前 |
| `dial_over` | 链式跳提供的 `Box<dyn AsyncReadWrite>` | 写前导码之前 |

`start_relay` 把可选的 `ObfsConfig` 作为最后一个参数，`cipher_stream` 则被抽了出来，让两个分支跑同一份前导码代码：

```rust
let stream: Box<dyn AsyncReadWrite> = match obfs {
    None => Box::new(Self::cipher_stream(method, password, server, header).await?),
    Some(config) => {
        let server = obfs::ObfsStream::new(server, config);
        Box::new(Self::cipher_stream(method, password, server, header).await?)
    }
};
```

`cipher_stream` 仍然对 `SsTransport` 泛型，所以 legacy 分支（`salt`、`write_all_sealed` 写请求头、再 `SsStream::new_legacy`）与 2022 分支（`aead2022::dial_stream`）都没因包装器而改变；差别只在于实例化出的 `T`。

### 无插件路径

对没有插件的节点，`ObfsConfig::for_node` 返回 `Ok(None)`，走第一个分支。这是设计约束，不是风格上的巧合：

- 得到的值仍然是 `SsStream<T>`，所以 `shadowsocks/mod.rs` 里的 `buffered_duplex` 依然能向下转型到 `SsStream<TcpStream>` 与 `SsStream<Box<dyn AsyncReadWrite>>`；只有插件要求时才发生包装；
- 该路径上没有额外分配、没有额外装箱、没有枚举状态——装箱流本来就是 handler 返回的形态，新增的工作只是每次拨号一次 `match`，不是每字节或每次 poll 一次；
- 包装器自身的开销出现在它存在时：多一层 `ObfsStream`，以及每次 poll 里对写侧与读侧状态各一次 match。

仓内测试 `an_obfs_node_wraps_the_dial_in_a_fake_http_upgrade` 与 `a_plain_node_dials_without_obfs` 断言了这两半：obfs 节点的首字节是伪请求，明文节点的首字节是原始 salt。

### 中继与压力采样

有两个后果值得记录，因为它们在数据路径上可见：

- **压力采样照常工作。** `SsStream` 通过 `T::socket(&write_half)` 观测 `TcpPressure`。`ObfsStream` 的 `SsTransport::socket` 转发给载体，所以 `dial` 与 `dial_with_tcp` 下传输质量信号读的仍是真实 socket。`dial_over` 的载体是装箱流，明文路径在那里本来也返回 `None`，因此没有变化。
- **借用缓冲的中继路径不会被走到。** `honk-core` 的 `relay_plain_proxy` 优先使用 `proxy.buffered_duplex_mut()`，而它只认得两个具体的 `SsStream` 类型。obfs 连接是 `SsStream<ObfsStream<..>>`，转型失败，中继于是走普通的 `splice::relay_auto` 路径、使用调用方缓冲，而不是借用编解码器已解密的缓冲。代价是 obfs 节点每次读多一次拷贝；正确性与分帧都不受影响，明文 Shadowsocks 仍保留原有的借用路径。

## 订阅导入

### 五个闸门

一个 obfs 节点要通过五道彼此独立的过滤，顺序如下：

| # | 位置 | 通过条件 | 不通过时 |
| --- | --- | --- | --- |
| 1 | `crates/honk-core/src/subscription.rs`，`AdmissionOwner::emit` 经 `names_unsupported_plugin` | 节点的插件受支持，或者既无插件也无选项 | 告警 `unsupported-subscription-entry`：`subscription node uses an unsupported proxy plugin; ignored`，节点被丢弃 |
| 2 | `crates/honk-core/src/subscription/clash.rs`，`plugin_name` / `plugin_options` | `plugin` 是 simple-obfs；选项可以是 mapping 或字符串 | `proxy plugins are unsupported`，条目被跳过 |
| 3 | `crates/honk-core/src/subscription/json.rs`（SIP008） | `plugin` 是 simple-obfs | `proxy plugins are unsupported`，条目被跳过 |
| 4 | `crates/honk-core/src/subscription/json/sing_box.rs` | `plugin` 是 simple-obfs | `proxy plugins are unsupported`，为条目记录错误 |
| 5 | `crates/honk-core/src/subscription/records.rs`（Quantumult X 与 Named） | `plugin` 是 simple-obfs | `Shadowsocks plugins are unsupported`，条目被跳过 |

四个导入器都问 `is_supported_obfs_plugin`，所以允许列表只有一个所有者。Clash 是唯一需要转换的方言：它的 `plugin-opts` 是一个 mapping，条目按 mapping 自身顺序拼成以 `;` 连接的 `key=value`。所以常见的 `plugin: obfs` 配 `plugin-opts: {mode: tls, host: cdn.example}` 会落成 `plugin_opts = "mode=tls;host=cdn.example"`——键按原样保留，是 `obfs.rs` 的别名表让 `mode=`/`host=` 与 `obfs=`/`obfs-host=` 等价。没有任何方言会把插件改写成规范的 SIP003 拼法。

闸门 1 在最外层，也最容易漏。它在导入器之后对每个被接纳的节点再跑一遍，所以一个放行了 obfs 的导入器，如果这个函数不认识允许列表，节点仍会在这里被丢弃，而且告警文本还不一样。这就是本次改动必须落在五处的原因：导入器决定「这条条目是不是我们的」，准入决定「这个节点能不能用」。

### 保持不变的行为

- 其他任何插件名保留原文与级别：`unsupported-subscription-entry`、warning 级别、跳过该条目、继续导入其余条目。
- 只有 `plugin_opts` 而没有 `plugin` 的条目会被闸门 1 和 Clash、SIP008、sing-box、记录四个导入器跳过，尽管配置层把它当作惰性元数据接受。导入更严格是刻意的：一条订阅条目带着它没指名的插件的选项，更可能是抽取错误而不是有意为之。
- 重复检测、条目序号、128 条诊断截断，以及 `empty-subscription-body` 结果都不变。

## 行为变更与兼容性

| 节点类别 | 之前 | 之后 |
| --- | --- | --- |
| 无插件、无选项 | 明文 Shadowsocks | 完全一致：相同 ID、相同拨号类型路径、相同身份材料 |
| 只有 `plugin_opts` | 存储元数据，明文拨号 | 配置层完全一致，节点仍按明文拨号；但订阅导入会跳过这类条目 |
| `obfs-local`、`simple-obfs`、`obfs` | 仅作元数据；节点按明文 Shadowsocks 拨号，对着伪装服务端必然失败 | 经伪装层拨号；ID 变化；五道闸门全部放行并可导入 |
| 其他任何插件，例如 `v2ray-plugin` | 仅作元数据；节点按明文 Shadowsocks 拨号 | **配置校验失败**；移除该插件前节点无法加载 |

最后一行是破坏性变更，也是本次唯一的破坏性变更。部署里若在分享链接、订阅或配置文件中带着这类节点，升级后会加载失败；升级前它能加载，只是悄悄做了错事。失败信息会点明字段与原因，例如 `plugin: unsupported Shadowsocks plugin; only obfs-local is supported`，并且以校验诊断而不是解析错误的形式报出。

给运维的几点结论：

- **ID。** 无插件节点逐字节保留原 ID，所以按 ID 索引的组、过滤器、缓存与会话池不受影响。插件节点会拿到新 ID，但它们此前根本拨不通，不会作废任何可用状态。同一组选项的两种写法共用一个 ID，所以服务端在两写法之间来回变也不会产生重复节点。
- **UDP。** 不变、不伪装：Shadowsocks UDP 流仍然使用原生 Shadowsocks UDP 帧。因此一个 obfs 节点在同一组连接里，TCP 被伪装而 UDP 是明文。
- **中继。** obfs 连接走 `relay_auto` 而不是借用缓冲路径；明文连接不受影响。
- **预热与池化状态。** 包装器里没有任何跨连接缓存；每次拨号都构造全新的 spec 与全新的随机材料。

## 测试与验证

### 配置单测

`crates/honk-config/src/node/obfs/tests.rs` 有 13 个测试：

| 测试 | 钉住什么 |
| --- | --- |
| `plain_shadowsocks_has_no_obfuscation` | 无插件、以及有选项无插件时返回 `Ok(None)` |
| `obfs_local_defaults_to_http_mode` | `http` 缺省与两个访问器的缺省值 |
| `obfs_options_accept_sip003_and_clash_spellings` | `obfs=`/`obfs-host=`/`obfs-uri=` 与 `mode=`/`host=`，外加 `simple-obfs`、`Obfs-Local`、` obfs ` 三种名字 |
| `inline_plugin_options_are_parsed` | 内联写法混合别名 |
| `repeated_alias_claims_must_agree` | 一致的重复声明被接受 |
| `unsupported_plugin_names_are_rejected` | `v2ray-plugin`、`kcptun`、`obfs4` 与空名 |
| `plugin_names_are_recognized_ahead_of_their_inline_options` | 共享判定函数，含带尾随选项的形态 |
| `invalid_obfs_options_are_rejected` | 十二个畸形选项串，每个都断言报 `plugin_opts` |
| `obfs_option_lengths_are_bounded` | `MAX_HOST_LEN` 与 `MAX_URI_LEN` 的边界 |
| `inline_and_stored_options_conflict` | 两种写法同时给出的拒绝 |
| `a_configured_plugin_changes_node_identity` | 明文、obfs、带调参三个节点 ID 互不相同；明文节点的身份材料中不含 `plugin` |
| `equivalent_spellings_share_one_node_identity` | 两种写法同一个 ID、同一条编码链接 |
| `node_validation_rejects_unknown_plugins` | 拒绝以 `ConfigError::Validation` 形式浮出 |

本机说明：完整 `honk-config` 测试套件在 Windows 上跑不起来。`config.rs` 使用 `libc::getifaddrs`，因此有 33 + 25 个既有用例因 POSIX 绝对路径失败，与本次改动无关；CI 在 `ubuntu-24.04` 上跑完整套件。

### 线格式单测

`crates/honk-outbound/src/proxy/shadowsocks/obfs/tests.rs` 有 15 个测试和一个 mock HTTP obfs 服务端。覆盖：请求携带首包的精确长度；分片写与一次写产出相同字节；缺省 HTTP 端口被省略；跨多次读取拆分的响应头只被剥一次；一次读取只返回请求头之后的载荷；明文节点拨号时不带 obfs；obfs 节点的拨号产出伪升级请求；首包骑在 session ticket 上；超过 hello 容量的首包溢出到数据记录；大写入按最大记录分帧；逐字节写产出相同记录；被切成极碎片的应答能重组；一次读取跳过伪握手；畸形记录被拒；`obfs=tls` 拒绝 `obfs-uri` 而 `http` 接受。

### 隔离 harness

伪装层另外在仓库外被一个小 harness 验证过：它通过 `#[path]` 编译真实的 `http.rs`、`tls.rs`、`mod.rs`，所以被测代码就是发布代码，不是副本。14 个用例通过，覆盖逐字节部分写、3 字节分片的半包读、一次调用读全的粘包、1 与 16384 两个 `Content-Length` 边界、跳过伪握手，以及错帧与超长记录的报错。harness 不在仓库内；上文的仓内测试才是 CI 会跑的回归网。

### CI 全量

`release.yml` 的 `cargo test (workspace)` job 在 `ubuntu-24.04` 上运行 `cargo test --workspace --no-fail-fast`。`feat/ss-obfs-local` 上的 run `52981016946` 报告 `1895 passed / 0 failed`，18 个 job 全绿，产出 12 个矩阵构建。

该分支的第一次 run `52977508550` 失败，而且失败是真的：一次本应返回 35 字节的读取只返回了 17，因为 `poll_fill` 每次调用只解析一条记录，而一个报文段里装着两条。`4b1c880` 把循环改成读完所有完整记录再读下一次。这正是本例中 CI 全量的价值：单测和 harness 都覆盖了分帧规则，只有真实 TCP 流上的随机切分才产生了那个能暴露 bug 的裂口。

### 真机检查

在 ImmortalWrt 25.12.2 x86_64 上，`x86_64-unknown-linux-musl` 静态二进制（53,270,208 字节，sha256 `b2abc5fb…807c7`）被传到 `/root/honk-obfs-local`；两端字节数与 sha256 一致，`chmod +x` 后 `--help` 正常输出，证明该 musl ELF 在目标上可执行。加载 obfs 节点并验证真实握手与转发**尚未**执行，两种模式都没有。那是运维的下一步；在它跑起来之前，本客户端的互操作状态是「未对任何服务端验证」。

## 已知限制与互操作风险

该线格式的上游对端是 <https://github.com/shadowsocks/simple-obfs>。下面把「读该实现可以确认的差异」和「完全没有测过」分开列出。

### 已确认的上游差异

1. **伪 ClientHello 的扩展顺序。** 上游把 `session_ticket` 放在扩展区最前；本实现先写 `server_name`、后写 `session_ticket`。按固定偏移取 ticket 的服务端——上游布局允许这种写法——找不到我们的 ticket。后果：原生 simple-obfs 服务端大概率与现在的 `obfs=tls` 不兼容。该结论来自阅读上游源码，而非互操作实测。
2. **服务端首条数据记录的类型。** 上游把第一段真实数据放在 `16 03 03` 记录里。本读侧对 `0x16` 一律整条丢弃，所以面对这类服务端会丢掉第一段数据——很可能就是 legacy 的应答 salt，随后密文前导码就会失败。结论同上；若互操作要求修正，方向是把伪握手之后的首条 `0x16` 当作数据处理，但这需要真实服务端才能定死。
3. **密码套件列表长度。** 伪 hello 给出 14 个套件（28 字节），上游是 28 个。对端不解析该列表，所以这只是指纹观感差异。
4. **ClientHello random。** 这里的头四个字节不是 UNIX 时间戳；上游遵循 TLS 1.2 惯例。同样只是观感差异，因为没有对端会解析 hello。

### 尚未验证

5. **没有真实服务端，两种模式都是。** `obfs=http` 与 `obfs=tls` 只有单测和隔离 harness 覆盖。两者都还没有走完一次握手，也没有通过支持 obfs 的服务端转发过一个字节，所以这个客户端的状态是「照规范成形，未经互操作证明」。
6. **对服务端分帧的假设。** HTTP 读侧要求对端先给出完整响应头再有密文；TLS 读侧要求对端的伪握手符合上面的丢弃规则。两者都还没有从真实对端观测过。

### 设计上排除

7. **UDP 不受保护。** obfs 节点的 Shadowsocks UDP 在双向都是原生 Shadowsocks UDP，不加任何伪装。这类节点的 UDP 流与明文 Shadowsocks UDP 一样可见，没有任何选项能改变这点。
8. **只做客户端。** honk 不实现 obfs 服务端，因此无法接受 obfs 客户端。用两个 honk 互连并使用该插件的部署不受支持。
9. **不支持其他插件。** `v2ray-plugin`、`kcptun`、`obfs4` 等在校验阶段即被拒绝；这里没有通用 SIP003 插件运行器，而加上它是另一套设计，不是一次配置改动。
