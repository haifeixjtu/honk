# Shadowsocks obfs-local (simple-obfs) client

A Shadowsocks node that names the SIP003 `obfs-local` plugin now dials through a
byte-level shaper. The shaper makes the Shadowsocks cipher stream look like an
HTTP upgrade request or a TLS session, it sits between the cipher stream and the
TCP socket, and it changes nothing else in the node model.

The client side is implemented for both `obfs=http` and `obfs=tls`. There is no
server side, no UDP support, and no second plugin.

## Status

| Item | Value |
| --- | --- |
| Branch | `feat/ss-obfs-local` |
| Commits | `8cb109e` (feature), `4b1c880` (sticky-record read fix) |
| CI | GitHub Actions `release.yml`, run `52981016946`: `1895 passed / 0 failed`, 18 jobs green, 12 matrix artifacts |
| Earlier CI run | `52977508550` produced the `left: 17 / right: 35` failure that `4b1c880` fixes |
| Config unit tests | 13 in `crates/honk-config/src/node/obfs/tests.rs` |
| Wire-format unit tests | 15 in `crates/honk-outbound/src/proxy/shadowsocks/obfs/tests.rs` |
| Isolated harness | 14 passed, outside the repository, compiles the real `http.rs`, `tls.rs` and `mod.rs` through `#[path]` |
| Device check | ImmortalWrt 25.12.2, x86_64; `x86_64-unknown-linux-musl` static binary, 53,270,208 bytes, sha256 `b2abc5fb…807c7`, `/root/honk-obfs-local`, `--help` runs |
| Not verified | a real dial and relay through an obfs-capable server, in either mode |

The user-facing contract is already documented in the [node
reference](../reference/nodes.md) and the [subscription
reference](../reference/subscription.md). This page describes the design behind
those sentences.

## Scope

In scope:

- Canonical interpretation of SIP002 `plugin` and `plugin_opts` for the three
  accepted plugin names, in `crates/honk-config/src/node/obfs.rs`.
- Validation of those options at configuration load, through
  `Node::validate_protocol_inner` in `crates/honk-config/src/node/validation.rs`.
- Identity, so one option set has one node ID regardless of spelling, in
  `Node::dial_shape_fingerprint` in `crates/honk-config/src/node/protocol.rs`.
- The byte shaper itself, in `crates/honk-outbound/src/proxy/shadowsocks/obfs/`,
  and its three dial wiring points in
  `crates/honk-outbound/src/proxy/shadowsocks/mod.rs`.
- Subscription admission, so obfs nodes survive import instead of being skipped.

Out of scope, deliberately: the plugin's server side, obfuscation of UDP,
`v2ray-plugin`, `kcptun` and every other SIP003 plugin, and any change to the
node wire format or the protocol table.

## Why obfs is a stream layer, not a protocol

The plugin is a property of one Shadowsocks node, not a protocol of its own. This
section records why the implementation stays inside the Shadowsocks outbound.

### Fixed protocol slots

honk's node model is a closed enumeration with a fixed facts table. Adding a
protocol is a wide change, not a local one:

| Surface | Location | What a new protocol costs |
| --- | --- | --- |
| Node enum and variants | `crates/honk-config/src/node/protocol.rs` | a new `NodeProtocol` variant and `OutboundConfig` variant, plus every exhaustive match |
| Flat wire form | `crates/honk-config/src/node/wire.rs`, `FLAT_NODE_FIELDS` | a new field name, round-trip mapping and rejection rules for other protocols |
| Capability table | `crates/honk-outbound/src/descriptor.rs`, `ProtocolDescriptor` | a row for `supports_udp`, pooling, bare-TCP reuse, generation runtime and share schemes |
| Dispatch | `crates/honk-outbound/src/proxy/` and `ProxyRegistry` | a registered handler that satisfies `TcpOutbound` and, if it claims UDP, `PacketOutbound` |
| Share links | `crates/honk-config/src/share_link/` | a scheme, a query mapping, an encoder and a lossiness rule |
| Subscriptions | `crates/honk-core/src/subscription/` | a branch in Clash, SIP008, sing-box and client records |
| Identity | `Node::derive_id` | a fingerprint contribution with a compatibility story |
| Control plane | `crates/honk-core/src/control/` | read and write of the new fields wherever a node is projected |

A stream wrapper touches one node type, one dial path and one byte layout. It
adds no variant, no wire field, no descriptor row and no share scheme.

### Composition with the Shadowsocks carrier

obfs does not carry application bytes; it disguises bytes that the Shadowsocks
codec already produced. The cipher owns salt, subkey derivation and chunk
framing; the shaper owns the first request or the record framing around whatever
the cipher emits. The two layers are orthogonal and sequential, which is exactly
an `AsyncRead`/`AsyncWrite` wrapper:

- the existing `SsStream<T>` codec is reused unmodified — `cipher_stream` is
  generic over `SsTransport`, so the same legacy and 2022 prologues run over the
  wrapper;
- the wrapper implements `SsTransport` too, so `into_parts`, `socket` and the
  `TcpPressure` sampler keep working through it;
- connection pooling, group scoring, health probes, chain dialing and the relay
  all see an ordinary `ProxyStream`.

Two protocol slots would also be wrong on the facts. `obfs=http` and `obfs=tls`
differ only in the first bytes of one connection, so they are one plugin with a
mode, not two protocols. And obfs protects no datagram at all: a new protocol row
would have to declare `supports_udp` false while its nodes still send native
Shadowsocks UDP, which the descriptor table has no way to express for a mixed
node.

### Cost comparison

| Concern | New protocol | Stream wrapper (chosen) |
| --- | --- | --- |
| `NodeProtocol` variant | one, or two for the two modes | none |
| Wire fields | new, plus rejection rules on other protocols | none; `plugin`/`plugin_opts` already existed |
| Descriptor row | one per mode | none |
| Share-link scheme | one, plus encoder and lossiness rules | none; SIP002 already carries `plugin` |
| Identity compatibility | new fingerprint contribution and an ID migration story | additive, and inactive for plugin-free nodes |
| UDP truthfulness | must report "no UDP" while UDP still works | unchanged: UDP is untouched and unshaped |
| New code | handler, registry entry, descriptor, link code | about 1,000 lines of production code (`obfs.rs` 218, `obfs/` 821) plus about 800 lines of tests |
| Effect of a new plugin name | nothing, if obfs is a protocol | nothing; the name allow-list is the only gate |

The residual cost of the wrapper design is a thin normalization and validation
shell in `honk-config`, and the three dial wiring points described below.

## Layering and data flow

```mermaid
flowchart TD
    N[Shadowsocks node with a plugin] --> R["ObfsConfig::for_node"]
    R -->|"Ok(None): no plugin"| P["SsStream over T"]
    R -->|"Ok(Some): plugin"| D["ObfsStream over T"]
    D --> E["SsStream over ObfsStream"]
    P --> X[ProxyStream]
    E --> X
    X --> Y["honk-core relay"]
    T["T = TcpStream, or a boxed carrier for dial_over"] -.-> P
    T -.-> D
```

Resolution happens once per dial, before the cipher writes anything:
`ObfsConfig::for_node` reads the node's `obfs_options()`, folds in the server
host and port for defaulting, and returns either `Ok(None)` or a per-mode spec.
`ObfsStream::new` then builds the matching write and read states, so a connection
never re-parses the configuration.

Bytes on the wire, `obfs=http`:

```text
first write
  GET /<uri> HTTP/1.1 CRLF
  Host: <obfs-host>[:port] CRLF
  User-Agent: curl/7.<n> CRLF
  Upgrade: websocket CRLF
  Connection: Upgrade CRLF
  Sec-WebSocket-Key: <base64 of 16 random bytes> CRLF
  Content-Length: <exact byte length of the payload that follows> CRLF
  CRLF
  <payload>
later writes
  <payload>
```

Bytes on the wire, `obfs=tls`:

```text
first write
  16 03 01 <u16 body length>            record header, HANDSHAKE
    01 <u24 body length>                 ClientHello
    03 03                                hello version
    <32 random bytes>                    random
    20 <32 random bytes>                 session_id
    <u16 28> <28 cipher-suite bytes>     fixed list
    01 00                                compression_methods = [null]
    <u16 extensions length>
      00 00 <u16> <u16> 00 <u16 n> <n bytes>   server_name = obfs-host
      00 23 <u16 length> <payload>             session_ticket = payload
later writes
  17 03 03 <u16 body length>            APPLICATION_DATA, body <= 16384
  <payload slice>
```

In both modes the first payload the shaper sees is the Shadowsocks prologue, not
application data: the legacy path writes the random salt first, the 2022 path
writes the salt plus the encrypted inner header. That is why an `http`
connection's `Content-Length` equals the salt length — the in-crate test
`an_obfs_node_wraps_the_dial_in_a_fake_http_upgrade` asserts exactly that.

## Configuration: normalization and validation

`crates/honk-config/src/node/obfs.rs` is the only place that decides whether a
plugin is supported and what its options mean. Share links, subscription
dialects, the dae configuration surface and validation all end up here, and the
module keeps the incoming spelling untouched in the node — normalization is
derived on demand, not written back.

### Plugin names and spellings

`is_supported_obfs_plugin(name)` compares only the part before the first `;`,
after trimming surrounding whitespace, case-insensitively, against
`obfs-local`, `simple-obfs` and `obfs`. The same function serves the four
subscription importers, so "is this node ours" has one answer everywhere.

Two spellings of the same option set are accepted:

| Spelling | Example |
| --- | --- |
| Inline in `plugin` | `plugin = "obfs-local;obfs=http;obfs-host=cdn.example"` |
| Separate key | `plugin = "obfs-local"`, `plugin_opts = "obfs=http;obfs-host=cdn.example"` |

SIP002 links may use either, so `crates/honk-config/src/share_link/options.rs`
splits `plugin` at its first `;` into `plugin` plus `plugin_opts`, and accepts
`plugin-opts` and `plugin_opts` as query names for the separate form. The config
layer then re-joins them by parsing the inline remainder first and falling back
to `plugin_opts`.

### Option keys, aliases and defaults

| Option | Accepted keys | Default | Notes |
| --- | --- | --- | --- |
| Mode | `obfs=`, `mode=` | `http` | `http` or `tls`, case-insensitive |
| Host | `obfs-host=`, `host=` | the node's server host | used as the `Host` header value and as SNI |
| URI | `obfs-uri=`, `uri=` | `/` | fake request target, `http` only |

Repeated claims through different aliases are accepted when they agree.
`assign` in `obfs.rs` keeps the first value and rejects a second, different one,
so `obfs=http;mode=http` is fine while `obfs=http;mode=tls` is not. Empty
`key=` entries are skipped; an entry without `=` is rejected.

`ObfsOptions::host_or` and `uri_or_default` apply the two defaults at dial time,
because the host default depends on the node. The CLI and API never see a
materialized default; the stored node keeps `None`.

### Rejection rules

Every rejection below happens during configuration validation, before any socket
exists. The tuple returned by `obfs_options()` names the field that carried the
bad value: `plugin` for a name problem, `plugin_opts` for everything else.

| Condition | Message | Field |
| --- | --- | --- |
| Plugin name is empty after trimming, such as `";obfs=http"` | `plugin name must not be empty` | `plugin` |
| Plugin name is not one of the three | `unsupported Shadowsocks plugin; only obfs-local is supported` | `plugin` |
| Inline options and a stored `plugin_opts` are both present | `plugin and plugin_opts both carry obfs options` | `plugin_opts` |
| An option entry has no `=` | `plugin option must be key=value` | `plugin_opts` |
| An option key is not one of the six | `unsupported obfs plugin option` | `plugin_opts` |
| Mode value is neither `http` nor `tls` | `obfs mode must be http or tls` | `plugin_opts` |
| Two aliases claim different modes, hosts or URIs | `conflicting obfs mode`, `conflicting obfs host`, `conflicting obfs uri` | `plugin_opts` |
| Mode is `tls` and a URI is set | `obfs-uri requires the http obfs mode` | `plugin_opts` |
| Host is empty | `obfs-host must not be empty` | `plugin_opts` |
| Host is longer than 249 bytes, or contains whitespace, control bytes, `:` or `/` | `obfs-host must be a bare host name` | `plugin_opts` |
| URI does not start with `/` | `obfs-uri must start with /` | `plugin_opts` |
| URI is longer than 255 bytes, or contains whitespace or control bytes | `obfs-uri must not contain whitespace` | `plugin_opts` |

The two length limits are not cosmetic. The upstream peer splices the host name
into a fixed 256-byte buffer and appends `:port` itself, so a longer name would
be truncated into a broken header; and both values are copied verbatim into a
request line or an SNI extension, which is why whitespace and control bytes are
refused instead of escaped.

A name problem is reported before any option is read, so a node that says
`plugin = "v2ray-plugin;tls"` reports the plugin, not its options.

One combination is deliberately not an error: `plugin_opts` without `plugin`.
The options name no plugin, so they select no wire change; `obfs_options()`
returns `Ok(None)` and the node dials plain Shadowsocks with the metadata intact.
Storing it rather than deleting it keeps share-link and subscription round trips
lossless. Subscription admission is stricter and treats the same node as an
unsupported plugin (see [the five gates](#the-five-gates)).

### Where validation runs

`Node::validate_protocol_inner` calls `obfs_options()` for every Shadowsocks node
and turns the error tuple into a `ValidationFailure`, which becomes a
`DetailedConfigError` with category `Validation`, code `invalid-config-value`,
and the field path extended by the reported key. Loading a configuration file,
importing a share link and refreshing a subscription all pass through that
function, so there is no path that dials a node whose options were never checked.

The dial path repeats the check: `ObfsConfig::for_node` maps the same tuple into
an `anyhow` error. A node that bypasses validation therefore fails its dial
instead of falling back to plain Shadowsocks, which is the invariant the "never
a silent fallback" comment in `obfs/mod.rs` records.

## Node identity

`Node::derive_id` is the sole identity source, and
`OutboundConfig::dial_shape_fingerprint` contributes the configuration shape
that changes how a node dials. obfs extends that contribution, and the extension
is written to be invisible to every node that does not use it.

### Canonical fingerprint fields

For a Shadowsocks node the fingerprint appends, after the existing fields:

```text
|obfs:<http|tls>[|obfs-host:<host>][|obfs-uri:<uri>]
```

Only the normalized value is appended, which is what makes the two spellings
agree:

- `plugin = "obfs-local;obfs=http;host=cdn.example"` and
- `plugin = "obfs-local"`, `plugin_opts = "obfs=http;host=cdn.example"`

derive the same ID, because both normalize to mode `http` with host
`cdn.example` and no URI. A defaulted option contributes nothing, so
`obfs-local` alone and `obfs-local;obfs=http` are also one node, which matches
their identical wire behavior.

Values pass through `identity_field`, which escapes `|` and `\`, so a URI
containing a pipe cannot forge a field boundary. `obfs-uri` is included even
though it only shapes the fake request line: two nodes that send different
request targets are different nodes on the wire.

### The three outcomes

| `obfs_options()` | Fingerprint | Consequence |
| --- | --- | --- |
| `Ok(None)` — no plugin, or options with no plugin | nothing appended | the ID is byte-identical to the pre-plugin ID; no node in an existing configuration changes |
| `Ok(Some(options))` | the canonical fields above | a plugin node gets a new ID once, which is acceptable because it could not dial successfully before |
| `Err(..)` | the raw `\|plugin:` and `\|plugin-opts:` values | two differently broken nodes keep two IDs |

The error arm exists for diagnostics, not for dialing. Without it, every rejected
node would collapse onto the same fingerprint and validation would report
"duplicate endpoint identity" for the second one, hiding the real reason. With
it, each unusable node is reported once, on its own, with the plugin problem
named.

### Why the canonical form is not optional

The share-link encoder rewrites spellings. In
`crates/honk-config/src/share_link/encode.rs`, a node whose `plugin` has no `;`
and whose `plugin_opts` is non-empty is written as one combined
`plugin=<name>;<options>` parameter; every other combination is written as
`plugin` plus `plugin-opts`. Import then splits the combined form back into two
fields.

That rewrite is what `share_links_round_trip_all_ten_protocols_and_reject_lossy_fields`
in `crates/honk-config/tests/nodes/share_link.rs` pins: it re-imports each
encoded link and requires the same `outbound` and the same `derive_id()`, and its
final block builds a node with inline options, encodes it, re-imports it and
requires the `outbound` to be unchanged. An identity derived from the raw
`plugin`/`plugin_opts` strings would make one option set into two nodes —
different IDs, two subscription entries, two group members, and a duplicate-ID
warning where a single node belongs.

`equivalent_spellings_share_one_node_identity` in
`crates/honk-config/src/node/obfs/tests.rs` asserts the property directly, for
both the ID and the encoded link, and `a_configured_plugin_changes_node_identity`
asserts the complement: a plugin-free node's identity material contains no
`plugin` text, and adding a plugin changes the ID.

## The obfs stream

```mermaid
flowchart LR
    subgraph W[write half]
        WW["Writing::Http(RequestHeader) or Writing::Tls(RecordWriter)"] --> WI[carrier]
    end
    subgraph R[read half]
        RI[carrier] --> RR["Reading::Http(ResponseHeader) or Reading::Tls(RecordReader)"]
    end
```

### The shared wrapper

`ObfsStream<S>` holds the carrier, one write state and one read state. Both
states are small enums over the two modes, so dispatch is a match on a field, not
a vtable. `AsyncRead`/`AsyncWrite` forward to the active state, and
`poll_flush`/`poll_shutdown` forward to the carrier unchanged — the shaper never
buffers a write for later, so flush means the carrier's flush.

`split` produces `ObfsRead<R>` and `ObfsWrite<W>`, which carry the same states
across the split. The `SsTransport` implementation is where the wrapper stays
transparent to the codec:

| Method | Behaviour |
| --- | --- |
| `into_parts` | splits the carrier through its own `SsTransport`, moves the read state into `ObfsRead` and the write state into `ObfsWrite`, and returns the carrier's `TcpPressure` unchanged |
| `socket` | returns the carrier's physical socket, so `SsStream`'s pressure observation still samples the real TCP socket, not the wrapper |

Nothing in the codec needs to know that a wrapper exists.

### obfs=http write side

`RequestSpec` holds the per-connection material drawn at dial time: the host, the
port, the request target, a 16-byte random WebSocket key and a random
`curl/7.<70..99>.<0..9>` user agent. `RequestHeader` holds the encoded request
and a write cursor, and builds the request lazily on the first non-empty payload,
because `Content-Length` must equal that payload's exact length.

State machine:

1. Empty payload returns `Ready(Ok(0))` without touching the carrier.
2. With no encoded request yet, encode one for this payload's length.
3. Write the remaining request bytes, advancing the cursor. A zero-byte
   acceptance is `WriteZero`; `Pending` is returned as-is so the caller parks.
4. Once the whole request is out, write the payload and return its accepted
   byte count.

The cursor makes a partially written request resumable, so a carrier that
accepts the header in pieces produces the same byte stream as one that accepts it
whole. The payload count returned in step 4 is what the caller's `write_all`
retries with, which means a short header write never causes payload bytes to be
counted twice.

The `Host` header appends `:<port>` unless the server port is 80, matching what
a browser would send; the request target is the configured `obfs-uri`, default
`/`.

### obfs=http read side

`ResponseHeader` discards the peer's fake response header before the cipher sees
a single byte, then hands up whatever followed it.

State: a `pending` buffer, a read cursor `pos`, a `scanned` watermark and a
`done` flag.

1. Search the unscanned part of `pending` for `\r\n\r\n`. On a hit, set `pos`
   just past it and mark `done`.
2. Without a hit, keep the last three bytes (a marker may straddle the next
   read), then append one 512-byte read.
3. A buffer of 8192 bytes without a marker is `InvalidData`
   (`obfs response header is too long`); end of stream before the marker is
   `UnexpectedEof` (`obfs response header is truncated`).
4. After `done`, serve buffered bytes first, and read the carrier directly once
   the buffer is drained.

The watermark is what makes the marker detection correct across reads: the tail
that could still complete `\r\n\r\n` is rescanned, and nothing before it is.

### obfs=tls write side

`ClientHelloSpec` holds the host and two 32-byte random values (the hello random
and the session ID). `RecordWriter` holds the encoded hello, its write cursor,
how many payload bytes the hello accounted for, and the header and body cursors
of the record in flight.

Record layout constants live next to the writer: `MAX_TLS_RECORD` is 16384,
`RECORD_HEADER` is 5, and the fake hello uses record version `0x0301` with hello
version `0x0303`, a 32-byte session ID, a fixed 28-byte cipher-suite list (14
suites) and the two extensions in this order: `server_name` (`0x0000`) carrying
`obfs-host`, then `session_ticket` (`0x0023`) carrying the payload.

Write state machine:

1. First non-empty write: compute `ticket_capacity()` as
   `16384 - overhead()`, where `overhead()` is the fixed hello lead (110 bytes),
   the SNI framing (9), the ticket framing (4) and the host name. Take
   `min(payload.len(), capacity)` bytes as the ticket, encode the hello, and
   write it out through the cursor.
2. When the hello is fully accepted, return `Ready(Ok(hello_covered))`. A caller
   with a larger payload retries with the remainder, which now takes the record
   path.
3. Record path: while payload remains, start a record whose body length is
   `min(remaining, 16384)`, write `17 03 03 <len>`, then the body, and count the
   body bytes as consumed.
4. `Pending` mid-record returns `Ready(Ok(consumed))` when some bytes are already
   accepted, and `Pending` when none are, so a large write never reports progress
   it did not make.

The frame cursors (`header_pos`, `body_pos`, `body_len`) survive a short write,
so a byte-at-a-time carrier produces byte-identical output to one that takes the
whole write. `a_tls_write_dripped_in_single_bytes_sends_the_same_records` pins
that.

### obfs=tls read side

`RecordReader` holds two buffers: `wire` for carrier bytes not yet framed, and
`pending` for decoded payload not yet handed up, plus a `fake_data_seen` flag.

1. `poll_fill` first compacts `wire`, then parses every complete record already
   buffered, then — only if `pending` is still empty — reads another chunk from
   the carrier and loops.
2. `parse_record` needs five header bytes, rejects a declared body longer than
   16384 (`obfs tls record is too long`), waits while the body is incomplete, and
   then dispatches on the content type:
   - `0x17` after the first one is appended to `pending`;
   - the first `0x17` is the peer's fake encrypted handshake and is dropped;
   - `0x16` and `0x14` are dropped;
   - anything else is `InvalidData` (`obfs tls record type 0x..`).
3. `poll_read` asks `poll_fill` to fill, then copies at most `out.remaining()`
   bytes of `pending`.
4. A clean end of stream with an empty `wire` is a clean end; a partial record at
   end of stream is `UnexpectedEof` (`obfs tls record is truncated`).

Two properties matter for correctness:

- **All complete records per call.** Parsing loops until no complete record
  remains and only then reads the carrier. An earlier revision parsed one record
  per read, so a segment carrying 35 payload bytes across two records handed up
  17 and left 18 for a later poll. The full CI suite caught it as
  `left: 17 / right: 35`; `4b1c880` is the fix, and
  `a_reply_split_into_tiny_fragments_is_reassembled` plus the harness's sticky-read
  case pin it. `pending` is not a "wait until full" buffer: it is drained as soon
  as the caller has room.
- **No unframed bytes escape.** Unlike the HTTP read side, which passes the
  carrier through after the header is gone, the TLS read side never hands up
  bytes it has not framed; when `pending` is empty it reads more, and a record
  that never completes is an error rather than a payload.

### Framing limits and first-payload boundaries

| Quantity | Value | Where |
| --- | --- | --- |
| Maximum TLS record body | 16384 | `MAX_TLS_RECORD`, shared by the write framing, the first-payload split and the read parser |
| Hello overhead without the host | 123 bytes | 5 record header + 4 handshake header + 2 version + 32 random + 1 session-id length + 32 session id + 2 cipher length + 28 ciphers + 2 compression + 2 extensions length, then SNI framing 9 and ticket framing 4 |
| Ticket capacity | `16384 - 123 - host.len()` | derived, never configured |
| Maximum `obfs-host` | 249 bytes | `MAX_HOST_LEN` |
| Maximum fake HTTP response header | 8192 bytes | `MAX_RESPONSE_HEADER` |

The first-payload boundary has two cases, both covered by in-crate tests:

| First payload | Result |
| --- | --- |
| Exactly `ticket_capacity()` | one hello record whose body is exactly 16384 bytes; no `17` record is written for this write, and the writer returns the payload length as covered |
| One byte more | the hello covers `ticket_capacity()` bytes and reports that as consumed; the caller retries, and the remaining byte becomes the first `17 03 03 00 01` record |

Because the Shadowsocks prologue is the first payload, the practical first
payload is a 16-byte (legacy AES-128), 32-byte (legacy AES-256/ChaCha) or larger
(2022, salt plus inner header) run of bytes — always inside one hello for any
realistic `obfs-host`.

## Dial wiring

### Three entry points

`ShadowsocksHandler` has three ways to obtain a server carrier, and all three
resolve obfs and then share one relay tail:

| Entry | Carrier | When the shaper is resolved |
| --- | --- | --- |
| `dial` | `TcpStream` from `crate::util::connect_proxy` | before connecting, so bad options fail without a socket |
| `dial_with_tcp` | a `TcpStream` the caller already connected | before writing the prologue |
| `dial_over` | `Box<dyn AsyncReadWrite>` supplied by a chain hop | before writing the prologue |

`start_relay` takes the optional `ObfsConfig` as its last argument, and
`cipher_stream` was extracted from it so both arms run the same prologue code:

```rust
let stream: Box<dyn AsyncReadWrite> = match obfs {
    None => Box::new(Self::cipher_stream(method, password, server, header).await?),
    Some(config) => {
        let server = obfs::ObfsStream::new(server, config);
        Box::new(Self::cipher_stream(method, password, server, header).await?)
    }
};
```

`cipher_stream` stays generic over `SsTransport`, so the legacy arm
(`salt`, `write_all_sealed` of the request header, then `SsStream::new_legacy`)
and the 2022 arm (`aead2022::dial_stream`) are unchanged by the wrapper; the
only difference is the `T` they are instantiated with.

### The plugin-free path

For a node without a plugin, `ObfsConfig::for_node` returns `Ok(None)` and the
first arm runs. That is a design constraint, not an accident of style:

- the value is still an `SsStream<T>`, so `buffered_duplex` in
  `shadowsocks/mod.rs` keeps downcasting to `SsStream<TcpStream>` and
  `SsStream<Box<dyn AsyncReadWrite>>`; wrapping only happens when a plugin asks
  for it;
- there is no extra allocation, box or enum state on that path — the boxed stream
  is the one the handler already returns, and the only new work is one `match`
  per dial, not per byte or per poll;
- the wrapper's own cost, when present, is one `ObfsStream` layer and a match on
  the write and read states inside each poll.

`an_obfs_node_wraps_the_dial_in_a_fake_http_upgrade` and
`a_plain_node_dials_without_obfs` in the in-crate tests assert both halves: an
obfs node's first bytes are the fake request, and a plain node's are the raw
salt.

### Relay and pressure sampling

Two consequences are worth recording because they are visible to the data path:

- **Pressure sampling still works.** `SsStream` observes `TcpPressure` through
  `T::socket(&write_half)`. `ObfsStream`'s `SsTransport::socket` forwards to the
  carrier, so the transport-quality signal keeps reading the real socket for
  `dial` and `dial_with_tcp`. For `dial_over` the carrier is a boxed stream, and
  the plain path already returned `None` there, so nothing changes.
- **The lending relay path is not taken.** `honk-core`'s `relay_plain_proxy`
  prefers `proxy.buffered_duplex_mut()`, which recognizes only the two concrete
  `SsStream` types. An obfs connection is `SsStream<ObfsStream<..>>`, so the
  downcast fails and the relay uses the ordinary `splice::relay_auto` path with
  caller buffers instead of borrowing the codec's decrypted buffer. This costs
  one copy per read on obfs nodes only; correctness and framing are unaffected,
  and plain Shadowsocks keeps the lending path it had.

## Subscription import

### The five gates

An obfs node has to survive five independent filters, in this order:

| # | Location | Condition | Behaviour when false |
| --- | --- | --- | --- |
| 1 | `crates/honk-core/src/subscription.rs`, `AdmissionOwner::emit` via `names_unsupported_plugin` | the node's plugin is supported, or there is no plugin and no options | warning `unsupported-subscription-entry`: `subscription node uses an unsupported proxy plugin; ignored`, node dropped |
| 2 | `crates/honk-core/src/subscription/clash.rs`, `plugin_name` / `plugin_options` | `plugin` names simple-obfs; options may be a mapping or a string | `proxy plugins are unsupported`, entry skipped |
| 3 | `crates/honk-core/src/subscription/json.rs` (SIP008) | `plugin` names simple-obfs | `proxy plugins are unsupported`, entry skipped |
| 4 | `crates/honk-core/src/subscription/json/sing_box.rs` | `plugin` names simple-obfs | `proxy plugins are unsupported`, error recorded for the entry |
| 5 | `crates/honk-core/src/subscription/records.rs` (Quantumult X and Named) | `plugin` names simple-obfs | `Shadowsocks plugins are unsupported`, entry skipped |

The four importers all ask `is_supported_obfs_plugin`, so the allow-list has one
owner. Clash is the only dialect that needs a conversion: its `plugin-opts` is a
mapping whose entries become `key=value` pairs joined by `;`, in the mapping's
own order. A typical `plugin: obfs` with `plugin-opts: {mode: tls, host:
cdn.example}` therefore lands as `plugin_opts = "mode=tls;host=cdn.example"` — the
keys are kept as authored, and the alias table in `obfs.rs` is what makes
`mode=`/`host=` mean the same as `obfs=`/`obfs-host=`. No dialect rewrites the
plugin into canonical SIP003 spelling.

Gate 1 is the outermost one and the one that is easy to miss. It runs on every
admitted node after the importer, so an importer that allows obfs still has its
nodes dropped there, with a different warning text, unless that function knows
about the allow-list too. This is why the change had to be made in five places:
the importers decide "is this entry for us", and admission decides "is this node
usable".

### Unchanged behaviour

- Any other plugin name keeps the original text and severity:
  `unsupported-subscription-entry` at warning level, entry skipped, remaining
  entries imported.
- `plugin_opts` without `plugin` is skipped by gate 1 and by the Clash, SIP008,
  sing-box and record importers, even though the config layer accepts it as inert
  metadata. Import is stricter on purpose: a subscription entry carrying options
  for a plugin it does not name is more likely mis-extracted than intentional.
- Duplicate detection, entry indexing, diagnostic truncation at 128 entries and
  the `empty-subscription-body` outcome are unchanged.

## Behaviour changes and compatibility

| Node class | Before | After |
| --- | --- | --- |
| No plugin, no options | plain Shadowsocks | identical: same ID, same dial type path, same identity material |
| `plugin_opts` only | stored metadata, plain dial | identical in configuration; the node still dials plain, but subscription import skips such an entry |
| `obfs-local`, `simple-obfs`, `obfs` | metadata only; the node dialed plain Shadowsocks and failed against a shaper server | dials through the shaper; new ID; imported from all five gates |
| Any other plugin, such as `v2ray-plugin` | metadata only; the node dialed plain Shadowsocks | **configuration validation fails**; the node does not load until the plugin is removed |

The last row is a breaking change and the only one. A deployment that carries
such a node in a share link, a subscription or a configuration file will fail to
load it after the upgrade; previously it loaded and silently did the wrong thing.
The failure names the field and the reason, for example
`plugin: unsupported Shadowsocks plugin; only obfs-local is supported`, and it is
reported as a validation diagnostic rather than a parse error.

Consequences worth stating for operators:

- **IDs.** Plugin-free nodes keep their IDs byte for byte, so groups, filters,
  caches and session pools keyed by ID are unaffected. Plugin nodes get new IDs,
  but those nodes could not dial successfully before, so no working state is
  invalidated. The two spellings of one option set share one ID, so a provider
  that changes spelling between fetches does not create a duplicate.
- **UDP.** Unchanged and unshaped: a Shadowsocks UDP flow still uses native
  Shadowsocks UDP framing with no obfuscation. An obfs node therefore has a
  disguised TCP path and a plain UDP path in the same connection set.
- **Relay.** obfs connections take the `relay_auto` path instead of the lending
  path; plain connections are unaffected.
- **Warm and pool state.** Nothing in the wrapper is cached across connections;
  each dial builds a fresh spec with fresh random material.

## Tests and verification

### Config unit tests

`crates/honk-config/src/node/obfs/tests.rs` has 13 tests:

| Test | What it pins |
| --- | --- |
| `plain_shadowsocks_has_no_obfuscation` | `Ok(None)` for no plugin, and for options without a plugin |
| `obfs_local_defaults_to_http_mode` | `http` default, both accessor defaults |
| `obfs_options_accept_sip003_and_clash_spellings` | `obfs=`/`obfs-host=`/`obfs-uri=` and `mode=`/`host=`, plus `simple-obfs`, `Obfs-Local` and ` obfs ` names |
| `inline_plugin_options_are_parsed` | the inline spelling with mixed aliases |
| `repeated_alias_claims_must_agree` | agreeing repeats accepted |
| `unsupported_plugin_names_are_rejected` | `v2ray-plugin`, `kcptun`, `obfs4` and an empty name |
| `plugin_names_are_recognized_ahead_of_their_inline_options` | the shared predicate, including the trailing-options forms |
| `invalid_obfs_options_are_rejected` | twelve malformed option strings, each asserted to report `plugin_opts` |
| `obfs_option_lengths_are_bounded` | `MAX_HOST_LEN` and `MAX_URI_LEN` boundaries |
| `inline_and_stored_options_conflict` | the both-spellings rejection |
| `a_configured_plugin_changes_node_identity` | plain, obfs and tuned nodes have three different IDs; a plain node's identity material has no `plugin` |
| `equivalent_spellings_share_one_node_identity` | one ID and one encoded link for the two spellings |
| `node_validation_rejects_unknown_plugins` | the rejection surfaces as `ConfigError::Validation` |

Local note: the full `honk-config` suite does not run on Windows. `config.rs`
uses `libc::getifaddrs`, so 33 + 25 pre-existing cases fail on POSIX absolute
paths there, unrelated to this change; CI runs the full suite on
`ubuntu-24.04`.

### Wire-format unit tests

`crates/honk-outbound/src/proxy/shadowsocks/obfs/tests.rs` has 15 tests and a
mock HTTP obfs server. They cover: the request carrying the first payload's exact
length; one write in pieces producing the same bytes as one write; the default
HTTP port being omitted; a response header split across reads stripped exactly
once; one read returning only the payload behind the header; a plain node dialing
without obfs; an obfs node's dial producing the fake upgrade; the first payload
riding the session ticket; a payload larger than the hello overflowing into data
records; a large write framed in maximum-size records; a byte-at-a-time write
producing identical records; a reply split into tiny fragments reassembled; one
read skipping the fake handshake; malformed records rejected; and `obfs=tls`
refusing an `obfs-uri` while `http` accepts it.

### Isolated harness

The shaper was additionally exercised outside the repository by a small harness
that compiles the real `http.rs`, `tls.rs` and `mod.rs` through `#[path]`, so the
code under test is the shipped code, not a copy. 14 cases passed, covering
byte-at-a-time partial writes, a 3-byte-fragment half read, a sticky read that
returns everything in one call, `Content-Length` boundaries at 1 and at 16384,
skipping a fake handshake, and errors for a wrong record type and an oversized
record. The harness is not in the tree; the in-crate tests above are the
regression net that CI runs.

### Full CI

`release.yml`'s `cargo test (workspace)` job runs
`cargo test --workspace --no-fail-fast` on `ubuntu-24.04`. Run `52981016946` on
`feat/ss-obfs-local` reported `1895 passed / 0 failed`, with all 18 jobs green and
12 matrix artifacts built.

The first run of that branch, `52977508550`, failed, and the failure was real: a
read that should have returned 35 bytes returned 17, because `poll_fill` parsed
only one record per call and a segment carried two. `4b1c880` changed the loop to
drain every complete record before reading again. This is the case that justifies
the full suite here: the unit tests and the harness both covered the framing
rules, and only a random segmentation over a real TCP stream produced the split
that exposed the bug.

### Device check

On ImmortalWrt 25.12.2 x86_64, the `x86_64-unknown-linux-musl` static binary
(53,270,208 bytes, sha256 `b2abc5fb…807c7`) was transferred to
`/root/honk-obfs-local`; the byte count and sha256 matched on both ends,
`chmod +x` plus `--help` produced normal output, which proves the musl ELF is
executable on that target. Loading an obfs node and verifying the real handshake
and forwarding has **not** been done yet, in either mode. That is the operator's
next step, and until it runs, the interop status of this client is "unverified
against any server".

## Known limits and interoperability risks

The upstream peer for this wire format is
<https://github.com/shadowsocks/simple-obfs>. The items below separate what has
been established by reading that implementation from what has not been tested at
all.

### Confirmed differences from upstream simple-obfs

1. **Extension order in the fake ClientHello.** Upstream builds the extension
   block with `session_ticket` first; this implementation writes `server_name`
   first and `session_ticket` second. A server that reads the ticket from a fixed
   offset — the upstream layout allows that — will not find ours. Consequence: a
   native simple-obfs server is likely incompatible with `obfs=tls` as shipped.
   Established by reading the upstream source, not by an interop run.
2. **Record type of the server's first data record.** Upstream sends the first
   run of real data inside a `16 03 03` record. This reader drops every `0x16`
   record whole, so against such a server the first data record is lost —
   plausibly the legacy response salt, which would then fail the cipher
   prologue. Established the same way; the fix, if interop requires it, is to
   treat the first `0x16` after the fake handshake as data, which needs a real
   server to pin down.
3. **Cipher-suite list length.** The fake hello offers 14 suites (28 bytes);
   upstream offers 28. The peer does not parse the list, so this is a
   fingerprint-only difference.
4. **ClientHello random.** The first four bytes are not a UNIX timestamp here;
   upstream follows the TLS 1.2 convention. Again fingerprint-only, since no
   peer parses the hello.

### Not yet verified

5. **No real server, either mode.** `obfs=http` and `obfs=tls` are covered by
   unit tests and the isolated harness only. Neither has completed a handshake or
   forwarded a byte through an obfs-capable server, so the client is
   "specification-shaped, not interop-proven".
6. **Server-side framing assumptions.** The HTTP read side requires the peer to
   answer with a whole response header before cipher text, and the TLS read side
   requires the peer's fake handshake to fit the drop rules above; neither has
   been observed from a real peer.

### Out of scope by design

7. **UDP is unprotected.** Shadowsocks UDP for an obfs node is native Shadowsocks
   UDP with no obfuscation, in both directions. A UDP flow from such a node is as
   visible as a plain Shadowsocks UDP flow, and no option changes that.
8. **Client only.** honk does not implement the obfs server, so it cannot accept
   obfs clients. A node pairing honk with another honk is not a supported
   deployment for this plugin.
9. **No other plugin.** `v2ray-plugin`, `kcptun`, `obfs4` and the rest are
   rejected at validation; there is no generic SIP003 plugin runner, and adding
   one is a different design, not a configuration change.
