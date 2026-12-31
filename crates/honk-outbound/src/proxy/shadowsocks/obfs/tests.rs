//! Wire-format tests for simple-obfs shaping (`obfs=http` and `obfs=tls`).

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use honk_config::node::{Node, OutboundConfig, ShadowsocksConfig};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpListener;

use super::ObfsConfig;
use super::ObfsStream;
use super::http::RequestSpec;
use super::tls::{ClientHelloSpec, MAX_TLS_RECORD};
use crate::proxy::TcpOutbound;
use crate::proxy::shadowsocks::ShadowsocksHandler;
use crate::test_support::{
    TCP_TARGET, TCP_TARGET_HEADER, assert_legacy_bulk_echo, mock_legacy_tcp_server,
};

/// Salt length of the legacy cipher these tests dial with.
const SALT_LEN: usize = 16;

/// Host the fake ClientHello advertises, from `obfs-host`.
const TLS_HOST: &str = "cdn.example";

/// ClientHello bytes outside `obfs-host` and the `session_ticket` payload:
/// record and handshake headers, version, random, session id, cipher suites,
/// compression methods and both extension frames.
const HELLO_FRAME: usize = 123;

/// Fixed part of the fake ClientHello, in wire order.
const HELLO_VERSION: std::ops::Range<usize> = 9..11;
const HELLO_RANDOM: std::ops::Range<usize> = 11..43;
const HELLO_SESSION_ID_LEN: usize = 43;
const HELLO_SESSION_ID: std::ops::Range<usize> = 44..76;
const HELLO_SUITES_LEN: usize = 76;
const HELLO_SUITES: std::ops::Range<usize> = 78..106;
const HELLO_COMPRESSION: std::ops::Range<usize> = 106..108;
const HELLO_EXTENSIONS_LEN: usize = 108;
const HELLO_EXTENSIONS: usize = 110;

fn spec() -> RequestSpec {
    RequestSpec {
        host: "cdn.example".into(),
        port: 8388,
        uri: "/media".into(),
        key: [7; 16],
        user_agent: "curl/7.88.1".into(),
    }
}

fn http_stream<S>(inner: S, spec: RequestSpec) -> ObfsStream<S> {
    ObfsStream::new(inner, ObfsConfig::Http(spec))
}

fn hello_spec() -> ClientHelloSpec {
    ClientHelloSpec {
        host: TLS_HOST.into(),
        random: [0x11; 32],
        session_id: [0x22; 32],
    }
}

fn tls_stream<S>(inner: S) -> ObfsStream<S> {
    ObfsStream::new(inner, ObfsConfig::Tls(hello_spec()))
}

/// One TLS record as the peer frames it.
fn record(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![kind, 0x03, 0x03];
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn be16(bytes: &[u8], at: usize) -> usize {
    u16::from_be_bytes([bytes[at], bytes[at + 1]]) as usize
}

/// Longest first payload a single ClientHello record can carry.
fn ticket_capacity() -> usize {
    MAX_TLS_RECORD - HELLO_FRAME - TLS_HOST.len()
}

fn expected_request(payload_len: usize) -> Vec<u8> {
    use base64::Engine as _;
    let key = base64::engine::general_purpose::STANDARD.encode([7u8; 16]);
    format!(
        "GET /media HTTP/1.1\r\n\
         Host: cdn.example:8388\r\n\
         User-Agent: curl/7.88.1\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\n\
         Content-Length: {payload_len}\r\n\
         \r\n"
    )
    .into_bytes()
}

/// Writer that accepts at most `limit` bytes per `poll_write`.
struct LimitedWriter {
    written: Vec<u8>,
    limit: usize,
}

impl LimitedWriter {
    fn new(limit: usize) -> Self {
        Self {
            written: Vec::new(),
            limit,
        }
    }
}

impl AsyncWrite for LimitedWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let n = buf.len().min(this.limit);
        this.written.extend_from_slice(&buf[..n]);
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Reader that hands out one scripted chunk per read and stalls, with an
/// immediate wake, in between: no chunk can share a poll with its neighbour.
struct ScriptReader {
    chunks: std::collections::VecDeque<Vec<u8>>,
    stalled: bool,
}

impl ScriptReader {
    fn new(chunks: Vec<Vec<u8>>) -> Self {
        Self {
            chunks: chunks.into(),
            stalled: false,
        }
    }

    /// The same stream split into fragments of 1, 2 and 3 bytes.
    fn fragmented(wire: &[u8]) -> Self {
        let mut chunks = Vec::new();
        let mut at = 0;
        let mut step = 1;
        while at < wire.len() {
            let end = (at + step).min(wire.len());
            chunks.push(wire[at..end].to_vec());
            at = end;
            step = if step == 3 { 1 } else { step + 1 };
        }
        Self::new(chunks)
    }
}

impl AsyncRead for ScriptReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.stalled {
            this.stalled = false;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let Some(chunk) = this.chunks.pop_front() else {
            return Poll::Ready(Ok(()));
        };
        let n = chunk.len().min(out.remaining());
        out.put_slice(&chunk[..n]);
        if n < chunk.len() {
            this.chunks.push_front(chunk[n..].to_vec());
        }
        this.stalled = true;
        Poll::Ready(Ok(()))
    }
}

fn node(server: std::net::SocketAddr, plugin_opts: Option<&str>) -> Node {
    Node {
        name: "test-ss-obfs".into(),
        address: server.ip().to_string(),
        port: server.port(),
        outbound: OutboundConfig::Shadowsocks(ShadowsocksConfig {
            encryption: Some("aes-128-gcm".into()),
            password: Some("test-password".into()),
            plugin: plugin_opts.map(|_| "obfs-local".to_owned()),
            plugin_opts: plugin_opts.map(str::to_owned),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn obfs_config(plugin_opts: &str) -> ShadowsocksConfig {
    ShadowsocksConfig {
        plugin: Some("obfs-local".into()),
        plugin_opts: Some(plugin_opts.to_owned()),
        ..Default::default()
    }
}

/// Fake obfs server: drop the request header, answer with a fake response,
/// then behave as the plain Shadowsocks server for the rest of the stream.
async fn mock_http_obfs_server(
    mut server: tokio::net::TcpStream,
    request_tx: tokio::sync::oneshot::Sender<Vec<u8>>,
) {
    let mut request = Vec::new();
    let mut byte = [0u8; 1];
    while !request.ends_with(b"\r\n\r\n") {
        server.read_exact(&mut byte).await.unwrap();
        request.push(byte[0]);
    }
    server
        .write_all(
            b"HTTP/1.1 101 Switching Protocols\r\n\
              Upgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
        )
        .await
        .unwrap();
    let _ = request_tx.send(request);
    mock_legacy_tcp_server(server, &TCP_TARGET_HEADER).await;
}

#[tokio::test]
async fn the_first_payload_carries_the_fake_request_for_its_own_length() {
    for payload_len in [1usize, 16_384] {
        let payload = vec![0xa5u8; payload_len];
        let mut stream = http_stream(LimitedWriter::new(usize::MAX), spec());
        stream.write_all(&payload).await.unwrap();
        let wire = stream.inner.written;
        let request = expected_request(payload_len);
        assert_eq!(&wire[..request.len()], &request[..], "length {payload_len}");
        assert_eq!(&wire[request.len()..], &payload[..], "length {payload_len}");
    }
}

#[tokio::test]
async fn a_request_written_in_pieces_sends_the_same_bytes_as_one_write() {
    let payload = vec![0x5au8; 300];
    let mut once = http_stream(LimitedWriter::new(usize::MAX), spec());
    once.write_all(&payload).await.unwrap();
    let mut drip = http_stream(LimitedWriter::new(1), spec());
    drip.write_all(&payload).await.unwrap();
    assert_eq!(once.inner.written, drip.inner.written);
    assert_eq!(
        drip.inner.written.len(),
        expected_request(payload.len()).len() + payload.len()
    );
}

#[test]
fn the_host_header_omits_the_default_http_port() {
    let mut spec = spec();
    spec.port = 80;
    let request = String::from_utf8(spec.encode(1)).unwrap();
    assert!(request.contains("\r\nHost: cdn.example\r\n"), "{request}");
}

#[tokio::test]
async fn a_response_header_split_across_reads_is_stripped_exactly_once() {
    let payload = b"ss salt and first chunk";
    let response = b"HTTP/1.1 200 OK\r\nServer: nginx\r\n\r\n".to_vec();
    let cut = response.len() - 2;
    // The marker's tail and the first reply bytes arrive in one read.
    let mut last = response[cut..].to_vec();
    last.extend_from_slice(payload);
    let reader = ScriptReader::new(vec![
        response[..10].to_vec(),
        response[10..cut].to_vec(),
        last,
    ]);

    let mut stream = http_stream(reader, spec());
    let mut got = vec![0u8; payload.len()];
    stream.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, payload);

    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "{rest:?}");
}

#[tokio::test]
async fn one_read_returns_only_the_payload_behind_the_header() {
    let expected = b"first blocksecond block";
    let mut wire = b"HTTP/1.1 200 OK\r\nConnection: Upgrade\r\n\r\n".to_vec();
    wire.extend_from_slice(expected);
    let mut stream = http_stream(ScriptReader::new(vec![wire]), spec());

    let mut buf = vec![0u8; expected.len()];
    let n = stream.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], &expected[..]);
    assert_eq!(n, expected.len());
}

#[tokio::test]
async fn a_plain_node_dials_without_obfs() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        mock_legacy_tcp_server(stream, &TCP_TARGET_HEADER).await;
    });

    let target = TCP_TARGET.parse().unwrap();
    let mut stream = ShadowsocksHandler::new()
        .dial(&node(server, None), target, None, Duration::from_secs(3))
        .await
        .unwrap();
    assert_legacy_bulk_echo(&mut stream.stream).await;
}

#[tokio::test]
async fn an_obfs_node_wraps_the_dial_in_a_fake_http_upgrade() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = listener.local_addr().unwrap();
    let (request_tx, request_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        mock_http_obfs_server(stream, request_tx).await;
    });

    let target = TCP_TARGET.parse().unwrap();
    let node = node(
        server,
        Some("obfs=http;obfs-host=cdn.example;obfs-uri=/probe"),
    );
    let mut stream = ShadowsocksHandler::new()
        .dial(&node, target, None, Duration::from_secs(3))
        .await
        .unwrap();
    assert_legacy_bulk_echo(&mut stream.stream).await;

    let request = String::from_utf8(request_rx.await.unwrap()).unwrap();
    assert!(request.starts_with("GET /probe HTTP/1.1\r\n"), "{request}");
    assert!(
        request.contains(&format!("\r\nHost: cdn.example:{}\r\n", server.port())),
        "{request}"
    );
    // The first payload is the cipher salt, so the declared length is its own.
    assert!(
        request.contains(&format!("\r\nContent-Length: {SALT_LEN}\r\n")),
        "{request}"
    );
    assert!(request.contains("\r\nSec-WebSocket-Key: "), "{request}");
}

#[tokio::test]
async fn the_first_payload_rides_the_session_ticket_of_a_fake_client_hello() {
    let payload = vec![0xa5u8; 300];
    let mut stream = tls_stream(LimitedWriter::new(usize::MAX));
    stream.write_all(&payload).await.unwrap();
    let wire = stream.inner.written;

    let hello_len = be16(&wire, 3) + 5;
    assert_eq!(hello_len, wire.len(), "nothing trails the ClientHello");
    assert_eq!(hello_len, HELLO_FRAME + TLS_HOST.len() + payload.len());
    assert_eq!(&wire[..3], &[0x16, 0x03, 0x01], "record header");
    assert_eq!(wire[5], 0x01, "ClientHello handshake");
    let body_len =
        (usize::from(wire[6]) << 16) | (usize::from(wire[7]) << 8) | usize::from(wire[8]);
    assert_eq!(body_len, hello_len - 9, "handshake body length");
    assert_eq!(&wire[HELLO_VERSION], &[0x03, 0x03], "client_version");
    assert_eq!(&wire[HELLO_RANDOM], &[0x11; 32], "hello random");
    assert_eq!(wire[HELLO_SESSION_ID_LEN], 0x20, "session id length");
    assert_eq!(&wire[HELLO_SESSION_ID], &[0x22; 32], "session id");

    assert_eq!(
        be16(&wire, HELLO_SUITES_LEN),
        0x001c,
        "cipher suites length"
    );
    let suites = &wire[HELLO_SUITES];
    assert_eq!(suites.len(), 28);
    let mut seen = std::collections::HashSet::new();
    for pair in suites.chunks(2) {
        assert!(seen.insert([pair[0], pair[1]]), "duplicate cipher suite");
    }
    assert_eq!(seen.len(), 14, "cipher suite count");
    assert_eq!(&wire[HELLO_COMPRESSION], &[0x01, 0x00], "compression");

    let extensions = be16(&wire, HELLO_EXTENSIONS_LEN);
    assert_eq!(
        extensions,
        hello_len - HELLO_EXTENSIONS,
        "extensions length"
    );

    let sni = HELLO_EXTENSIONS;
    assert_eq!(&wire[sni..sni + 2], &[0x00, 0x00], "server_name type");
    assert_eq!(
        be16(&wire, sni + 2),
        TLS_HOST.len() + 5,
        "server_name length"
    );
    assert_eq!(be16(&wire, sni + 4), TLS_HOST.len() + 3, "name list length");
    assert_eq!(wire[sni + 6], 0x00, "host_name type");
    assert_eq!(be16(&wire, sni + 7), TLS_HOST.len(), "host name length");
    let host_at = sni + 9;
    assert_eq!(
        &wire[host_at..host_at + TLS_HOST.len()],
        TLS_HOST.as_bytes()
    );

    let ticket_at = host_at + TLS_HOST.len();
    assert_eq!(
        &wire[ticket_at..ticket_at + 2],
        &[0x00, 0x23],
        "ticket type"
    );
    assert_eq!(be16(&wire, ticket_at + 2), payload.len(), "ticket length");
    assert_eq!(&wire[ticket_at + 4..], &payload[..], "ticket payload");
}

#[tokio::test]
async fn a_first_payload_larger_than_the_hello_overflows_into_data_records() {
    let capacity = ticket_capacity();
    for (len, overflow) in [(1usize, 0usize), (capacity, 0), (capacity + 1, 1)] {
        let payload = vec![0x5au8; len];
        let mut stream = tls_stream(LimitedWriter::new(usize::MAX));
        stream.write_all(&payload).await.unwrap();
        let wire = stream.inner.written;

        let hello_len = be16(&wire, 3) + 5;
        assert_eq!(hello_len, HELLO_FRAME + TLS_HOST.len() + len - overflow);
        assert!(
            hello_len <= MAX_TLS_RECORD,
            "hello record stays under the cap"
        );
        let ticket_at = HELLO_EXTENSIONS + 9 + TLS_HOST.len();
        assert_eq!(be16(&wire, ticket_at + 2), len - overflow, "ticket length");

        let expected = if overflow == 0 {
            Vec::new()
        } else {
            record(0x17, &payload[len - overflow..])
        };
        assert_eq!(&wire[hello_len..], &expected[..], "overflow framing");
    }
}

#[tokio::test]
async fn a_large_write_is_framed_in_maximum_sized_records() {
    let payload: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
    let mut stream = tls_stream(LimitedWriter::new(usize::MAX));
    // The first write only completes the ClientHello, so the framing below
    // starts on a record boundary.
    stream.write_all(b"salt").await.unwrap();
    let mark = stream.inner.written.len();
    stream.write_all(&payload).await.unwrap();
    let framed = &stream.inner.written[mark..];

    let mut at = 0;
    let mut off = 0;
    let mut lengths = Vec::new();
    while at < framed.len() {
        assert_eq!(&framed[at..at + 3], &[0x17, 0x03, 0x03], "record {at}");
        let len = be16(framed, at + 3);
        assert!(len <= MAX_TLS_RECORD);
        assert_eq!(&framed[at + 5..at + 5 + len], &payload[off..off + len]);
        lengths.push(len);
        at += 5 + len;
        off += len;
    }
    assert_eq!(lengths, vec![MAX_TLS_RECORD, MAX_TLS_RECORD, 7_232]);
    assert_eq!(off, payload.len());
    assert_eq!(at, payload.len() + 5 * lengths.len());
}

#[tokio::test]
async fn a_tls_write_dripped_in_single_bytes_sends_the_same_records() {
    let payload = vec![0x5au8; 40_000];
    let mut once = tls_stream(LimitedWriter::new(usize::MAX));
    once.write_all(&payload).await.unwrap();
    let mut drip = tls_stream(LimitedWriter::new(1));
    drip.write_all(&payload).await.unwrap();
    assert_eq!(once.inner.written, drip.inner.written);
    // The hello packed every byte the record ceiling allowed.
    assert_eq!(be16(&drip.inner.written, 3) + 5, MAX_TLS_RECORD);
}

#[tokio::test]
async fn a_reply_split_into_tiny_fragments_is_reassembled() {
    let data = b"ss salt and the first reply block";
    let mut wire = record(0x16, b"fake server hello");
    wire.extend_from_slice(&record(0x14, &[0x01]));
    wire.extend_from_slice(&record(0x17, b"fake finished"));
    wire.extend_from_slice(&record(0x17, data));

    let mut stream = tls_stream(ScriptReader::fragmented(&wire));
    let mut got = vec![0u8; data.len()];
    stream.read_exact(&mut got).await.unwrap();
    assert_eq!(&got[..], &data[..]);

    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "{rest:?}");
}

#[tokio::test]
async fn one_read_skips_the_fake_handshake_and_returns_only_the_payload() {
    let first = b"first reply block";
    let second = b"second reply block";
    let mut wire = record(0x16, b"fake server hello");
    wire.extend_from_slice(&record(0x14, &[0x01]));
    wire.extend_from_slice(&record(0x17, b"fake finished"));
    wire.extend_from_slice(&record(0x17, first));
    wire.extend_from_slice(&record(0x17, second));
    let mut stream = tls_stream(ScriptReader::new(vec![wire]));

    let mut buf = vec![0u8; first.len() + second.len()];
    let n = stream.read(&mut buf).await.unwrap();
    assert_eq!(n, buf.len());
    assert_eq!(&buf[..first.len()], &first[..]);
    assert_eq!(&buf[first.len()..], &second[..]);
}

async fn read_error<R: AsyncRead + Unpin>(reader: R) -> io::Error {
    let mut stream = tls_stream(reader);
    let mut buf = [0u8; 64];
    stream.read(&mut buf).await.unwrap_err()
}

#[tokio::test]
async fn malformed_records_are_rejected() {
    let mut too_long = vec![0x17, 0x03, 0x03];
    too_long.extend_from_slice(&((MAX_TLS_RECORD + 1) as u16).to_be_bytes());
    let error = read_error(ScriptReader::new(vec![too_long])).await;
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);

    let error = read_error(ScriptReader::new(vec![record(0x15, b"alert")])).await;
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);

    let mut truncated = vec![0x17, 0x03, 0x03, 0x00, 0x0a];
    truncated.extend_from_slice(b"1234");
    let error = read_error(ScriptReader::new(vec![truncated])).await;
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);

    let error = read_error(ScriptReader::new(vec![vec![0x17, 0x03]])).await;
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn tls_mode_refuses_an_obfs_uri_and_http_mode_accepts_it() {
    let Err(error) =
        ObfsConfig::for_node(&obfs_config("obfs=tls;obfs-uri=/probe"), "ss.example", 8388)
    else {
        panic!("obfs=tls must refuse obfs-uri");
    };
    assert!(error.to_string().contains("obfs-uri"), "{error}");

    assert!(
        ObfsConfig::for_node(
            &obfs_config("obfs=http;obfs-uri=/probe"),
            "ss.example",
            8388
        )
        .unwrap()
        .is_some()
    );
    assert!(
        ObfsConfig::for_node(
            &obfs_config("obfs=tls;obfs-host=cdn.example"),
            "ss.example",
            8388
        )
        .unwrap()
        .is_some()
    );
    assert!(
        ObfsConfig::for_node(&ShadowsocksConfig::default(), "ss.example", 8388)
            .unwrap()
            .is_none()
    );
}
