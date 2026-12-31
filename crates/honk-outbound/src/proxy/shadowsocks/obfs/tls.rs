//! `obfs=tls` wire shaping: a fake TLS 1.2 ClientHello that carries the first
//! payload inside its `session_ticket` extension, one application-data record
//! per write, and the peer's fake handshake dropped from the reply.
//!
//! Peer wire format: <https://github.com/shadowsocks/simple-obfs>.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use rand::Rng as _;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Body ceiling of one TLS record, shared by the first-payload split, the
/// write framing and the read parser.
pub(super) const MAX_TLS_RECORD: usize = 16384;

/// Record header: content type, legacy record version, big-endian body length.
const RECORD_HEADER: usize = 5;

/// Record types simple-obfs puts on the wire.
const HANDSHAKE: u8 = 0x16;
const CHANGE_CIPHER_SPEC: u8 = 0x14;
const APPLICATION_DATA: u8 = 0x17;

/// Carrier bytes moved per read while a record is still incomplete.
const READ_CHUNK: usize = 4 * 1024;

/// Cipher suites of the fake ClientHello. The peer never parses them, so the
/// list only has to match its own length field and look like a browser's.
const CIPHER_SUITES: [u8; 28] = [
    0xc0, 0x2b, 0xc0, 0x2f, 0xc0, 0x2c, 0xc0, 0x30, 0xcc, 0xa9, 0xcc, 0xa8, 0xc0, 0x13, 0xc0, 0x14,
    0x00, 0x9c, 0x00, 0x9d, 0x00, 0x2f, 0x00, 0x35, 0x00, 0x9f, 0x00, 0x9e,
];

/// ClientHello bytes in front of the extensions: record header, handshake
/// header, version, random, session id, cipher suites, compression methods and
/// the extensions length.
const HELLO_LEAD: usize = RECORD_HEADER + 4 + 2 + 32 + 1 + 32 + 2 + CIPHER_SUITES.len() + 2 + 2;

/// Handshake body in front of the extensions.
const HELLO_BODY_LEAD: usize = HELLO_LEAD - RECORD_HEADER - 4;

/// SNI extension framing around the host name: extension type, extension
/// length, list length, name type and name length.
const SNI_FRAME: usize = 4 + 2 + 1 + 2;

/// `session_ticket` extension framing around the payload: type and length.
const TICKET_FRAME: usize = 4;

/// The fake ClientHello of one connection, up to the payload-dependent parts.
pub(super) struct ClientHelloSpec {
    pub(super) host: String,
    pub(super) random: [u8; 32],
    pub(super) session_id: [u8; 32],
}

impl ClientHelloSpec {
    /// Draw the per-connection material (hello random, session id).
    pub(super) fn new(host: String) -> Self {
        let mut rng = rand::rng();
        let mut random = [0u8; 32];
        rng.fill_bytes(&mut random);
        let mut session_id = [0u8; 32];
        rng.fill_bytes(&mut session_id);
        Self {
            host,
            random,
            session_id,
        }
    }

    /// ClientHello bytes outside its `session_ticket` payload.
    fn overhead(&self) -> usize {
        HELLO_LEAD + SNI_FRAME + TICKET_FRAME + self.host.len()
    }

    /// Longest first payload one ClientHello record can still carry.
    fn ticket_capacity(&self) -> usize {
        MAX_TLS_RECORD - self.overhead()
    }

    /// The ClientHello record carrying `ticket` in `session_ticket`.
    fn encode(&self, ticket: &[u8]) -> Vec<u8> {
        let host = self.host.as_bytes();
        let extensions = SNI_FRAME + host.len() + TICKET_FRAME + ticket.len();
        let body = HELLO_BODY_LEAD + extensions;
        let mut out = Vec::with_capacity(RECORD_HEADER + 4 + body);
        out.extend_from_slice(&[HANDSHAKE, 0x03, 0x01]);
        out.extend_from_slice(&((4 + body) as u16).to_be_bytes());
        out.push(0x01); // ClientHello
        out.extend_from_slice(&[(body >> 16) as u8, (body >> 8) as u8, body as u8]);
        out.extend_from_slice(&[0x03, 0x03]);
        out.extend_from_slice(&self.random);
        out.push(self.session_id.len() as u8);
        out.extend_from_slice(&self.session_id);
        out.extend_from_slice(&(CIPHER_SUITES.len() as u16).to_be_bytes());
        out.extend_from_slice(&CIPHER_SUITES);
        out.extend_from_slice(&[0x01, 0x00]); // compression_methods = [null]
        out.extend_from_slice(&(extensions as u16).to_be_bytes());
        out.extend_from_slice(&[0x00, 0x00]); // server_name
        out.extend_from_slice(&((host.len() + 5) as u16).to_be_bytes());
        out.extend_from_slice(&((host.len() + 3) as u16).to_be_bytes());
        out.push(0x00); // host_name
        out.extend_from_slice(&(host.len() as u16).to_be_bytes());
        out.extend_from_slice(host);
        out.extend_from_slice(&[0x00, 0x23]); // session_ticket
        out.extend_from_slice(&(ticket.len() as u16).to_be_bytes());
        out.extend_from_slice(ticket);
        out
    }
}

/// Puts the first payload into a fake ClientHello, then frames every write as
/// an application-data record.
pub(super) struct RecordWriter {
    spec: ClientHelloSpec,
    /// The ClientHello record, built from the first payload.
    hello: Vec<u8>,
    /// Bytes of `hello` accepted by the carrier.
    hello_pos: usize,
    /// First-payload bytes the ClientHello record accounts for.
    hello_covered: usize,
    hello_sent: bool,
    /// Header of the record in flight and the bytes of it already accepted.
    header: [u8; RECORD_HEADER],
    header_pos: usize,
    /// Body length of the record in flight and the bytes already accepted.
    body_len: usize,
    body_pos: usize,
}

impl RecordWriter {
    pub(super) fn new(spec: ClientHelloSpec) -> Self {
        Self {
            spec,
            hello: Vec::new(),
            hello_pos: 0,
            hello_covered: 0,
            hello_sent: false,
            header: [0; RECORD_HEADER],
            header_pos: 0,
            body_len: 0,
            body_pos: 0,
        }
    }

    /// `Ready(Ok(n))` means `n` bytes of `payload` are on the wire; a shorter
    /// `n` leaves the rest of this write for the caller's retry.
    pub(super) fn poll_write<W: AsyncWrite + Unpin>(
        &mut self,
        inner: &mut W,
        cx: &mut Context<'_>,
        payload: &[u8],
    ) -> Poll<io::Result<usize>> {
        if payload.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if !self.hello_sent {
            if self.hello.is_empty() {
                let capacity = self.spec.ticket_capacity();
                let ticket = &payload[..payload.len().min(capacity)];
                self.hello = self.spec.encode(ticket);
                self.hello_covered = ticket.len();
            }
            while self.hello_pos < self.hello.len() {
                match Pin::new(&mut *inner).poll_write(cx, &self.hello[self.hello_pos..]) {
                    Poll::Ready(Ok(0)) => return Poll::Ready(Err(write_zero())),
                    Poll::Ready(Ok(n)) => self.hello_pos += n,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                }
            }
            self.hello_sent = true;
            return Poll::Ready(Ok(self.hello_covered));
        }
        self.poll_records(inner, cx, payload)
    }

    fn poll_records<W: AsyncWrite + Unpin>(
        &mut self,
        inner: &mut W,
        cx: &mut Context<'_>,
        payload: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut consumed = 0;
        let mut rest = payload;
        loop {
            if self.body_len == 0 {
                if rest.is_empty() {
                    return Poll::Ready(Ok(consumed));
                }
                let len = rest.len().min(MAX_TLS_RECORD);
                self.header = [APPLICATION_DATA, 0x03, 0x03, 0, 0];
                self.header[3..].copy_from_slice(&(len as u16).to_be_bytes());
                self.header_pos = 0;
                self.body_len = len;
                self.body_pos = 0;
            }
            while self.header_pos < RECORD_HEADER {
                match Pin::new(&mut *inner).poll_write(cx, &self.header[self.header_pos..]) {
                    Poll::Ready(Ok(0)) => return Poll::Ready(Err(write_zero())),
                    Poll::Ready(Ok(n)) => self.header_pos += n,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return progress(consumed),
                }
            }
            // `rest` starts at this record's first byte on a fresh record and
            // at the record's first unsent byte after a partial one.
            while self.body_pos < self.body_len {
                let body = &rest[self.body_pos..self.body_len];
                match Pin::new(&mut *inner).poll_write(cx, body) {
                    Poll::Ready(Ok(0)) => return Poll::Ready(Err(write_zero())),
                    Poll::Ready(Ok(n)) => self.body_pos += n,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return progress(consumed),
                }
            }
            consumed += self.body_len;
            rest = &rest[self.body_len..];
            self.body_len = 0;
            self.body_pos = 0;
            self.header_pos = RECORD_HEADER;
        }
    }
}

/// Drops the peer's fake handshake, then hands up application-data records.
pub(super) struct RecordReader {
    /// Carrier bytes not yet turned into a record, from `wire_pos`.
    wire: Vec<u8>,
    wire_pos: usize,
    /// Data payloads waiting for the caller, from `pending_pos`.
    pending: Vec<u8>,
    pending_pos: usize,
    /// The peer's first application-data record is its fake encrypted
    /// handshake, so it is dropped instead of handed up.
    fake_data_seen: bool,
}

impl RecordReader {
    pub(super) fn new() -> Self {
        Self {
            wire: Vec::new(),
            wire_pos: 0,
            pending: Vec::new(),
            pending_pos: 0,
            fake_data_seen: false,
        }
    }

    pub(super) fn poll_read<R: AsyncRead + Unpin>(
        &mut self,
        inner: &mut R,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        ready!(self.poll_fill(inner, cx))?;
        if self.pending_pos < self.pending.len() {
            let n = out.remaining().min(self.pending.len() - self.pending_pos);
            out.put_slice(&self.pending[self.pending_pos..self.pending_pos + n]);
            self.pending_pos += n;
            if self.pending_pos == self.pending.len() {
                self.pending.clear();
                self.pending_pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(inner).poll_read(cx, out)
    }

    /// Buffers every data record already on hand, or reaches a clean end of
    /// stream.
    fn poll_fill<R: AsyncRead + Unpin>(
        &mut self,
        inner: &mut R,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if self.wire_pos > 0 {
                self.wire.drain(..self.wire_pos);
                self.wire_pos = 0;
            }
            // Drain every complete record the buffer holds before asking the
            // carrier for more, so one `poll_read` hands up all the data this
            // read made available instead of only its first data record.
            while self.parse_record()? {}
            if self.pending_pos < self.pending.len() {
                return Poll::Ready(Ok(()));
            }
            let start = self.wire.len();
            self.wire.resize(start + READ_CHUNK, 0);
            let (polled, filled) = {
                let mut buf = ReadBuf::new(&mut self.wire[start..]);
                let polled = Pin::new(&mut *inner).poll_read(cx, &mut buf);
                (polled, buf.filled().len())
            };
            self.wire.truncate(start + filled);
            match polled {
                Poll::Ready(Ok(())) if filled == 0 => {
                    // A partial record at the end of the stream is a truncated
                    // reply, not a clean end.
                    return if self.wire.is_empty() {
                        Poll::Ready(Ok(()))
                    } else {
                        Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "obfs tls record is truncated",
                        )))
                    };
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    /// Turns one complete buffered record into data (or nothing), reporting
    /// `false` while the record is still incomplete.
    fn parse_record(&mut self) -> io::Result<bool> {
        let wire = &self.wire[self.wire_pos..];
        if wire.len() < RECORD_HEADER {
            return Ok(false);
        }
        let len = u16::from_be_bytes([wire[3], wire[4]]) as usize;
        if len > MAX_TLS_RECORD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "obfs tls record is too long",
            ));
        }
        let end = RECORD_HEADER + len;
        if wire.len() < end {
            return Ok(false);
        }
        let body = &wire[RECORD_HEADER..end];
        match wire[0] {
            APPLICATION_DATA if self.fake_data_seen => self.pending.extend_from_slice(body),
            APPLICATION_DATA => self.fake_data_seen = true,
            HANDSHAKE | CHANGE_CIPHER_SPEC => {}
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("obfs tls record type {other:#04x}"),
                ));
            }
        }
        self.wire_pos += end;
        Ok(true)
    }
}

fn write_zero() -> io::Error {
    io::Error::new(
        io::ErrorKind::WriteZero,
        "obfs tls record: carrier accepted no bytes",
    )
}

/// Park with the bytes already on the wire, or wait for the carrier.
fn progress(consumed: usize) -> Poll<io::Result<usize>> {
    if consumed > 0 {
        Poll::Ready(Ok(consumed))
    } else {
        Poll::Pending
    }
}
