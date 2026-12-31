//! `obfs=http` wire shaping: a fake upgrade request in front of the outbound
//! cipher stream and a fake response header in front of its reply.
//!
//! The peer emits the request header and the first payload as one run of
//! bytes, and answers with a whole HTTP response header before any cipher
//! text. Nothing else is wrapped in either direction.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use base64::Engine as _;
use rand::{Rng as _, RngExt as _};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Terminates the fake request and response headers on both sides.
const HEADER_END: &[u8] = b"\r\n\r\n";

/// Bytes moved per carrier read while looking for the response header end.
const READ_CHUNK: usize = 512;

/// A longer fake response header means the peer is not speaking `obfs=http`.
const MAX_RESPONSE_HEADER: usize = 8 * 1024;

/// The fake request for one connection, up to the payload-dependent lines.
pub(super) struct RequestSpec {
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) uri: String,
    pub(super) key: [u8; 16],
    pub(super) user_agent: String,
}

impl RequestSpec {
    /// Draw the per-connection material (websocket key, curl version).
    pub(super) fn new(host: String, port: u16, uri: String) -> Self {
        let mut rng = rand::rng();
        let mut key = [0u8; 16];
        rng.fill_bytes(&mut key);
        let major: u8 = rng.random_range(70..=99);
        let minor: u8 = rng.random_range(0..=9);
        Self {
            host,
            port,
            uri,
            key,
            user_agent: format!("curl/7.{major}.{minor}"),
        }
    }

    /// The request header that introduces a first payload of `payload` bytes.
    pub(super) fn encode(&self, payload: usize) -> Vec<u8> {
        let mut host = self.host.clone();
        if self.port != 80 {
            host.push(':');
            host.push_str(&self.port.to_string());
        }
        let key = base64::engine::general_purpose::STANDARD.encode(self.key);
        let user_agent = &self.user_agent;
        let uri = &self.uri;
        format!(
            "GET {uri} HTTP/1.1\r\n\
             Host: {host}\r\n\
             User-Agent: {user_agent}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Content-Length: {payload}\r\n\
             \r\n"
        )
        .into_bytes()
    }
}

/// Puts the fake request in front of the first payload, then passes bytes through.
///
/// The header can only be built once the first payload is known, because its
/// `Content-Length` is that payload's exact length.
pub(super) struct RequestHeader {
    spec: RequestSpec,
    /// Empty until the first payload arrives.
    header: Vec<u8>,
    /// Bytes of `header` already accepted by the carrier.
    sent: usize,
}

impl RequestHeader {
    pub(super) fn new(spec: RequestSpec) -> Self {
        Self {
            spec,
            header: Vec::new(),
            sent: 0,
        }
    }

    /// `Ready(Ok(n))` means `n` bytes of `payload` reached the carrier; the
    /// remainder of the header may still be pending, and the caller retries
    /// with the same payload.
    pub(super) fn poll_write<W: AsyncWrite + Unpin>(
        &mut self,
        inner: &mut W,
        cx: &mut Context<'_>,
        payload: &[u8],
    ) -> Poll<io::Result<usize>> {
        if payload.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if self.header.is_empty() {
            self.header = self.spec.encode(payload.len());
        }
        while self.sent < self.header.len() {
            match Pin::new(&mut *inner).poll_write(cx, &self.header[self.sent..]) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "obfs request header: carrier accepted no bytes",
                    )));
                }
                Poll::Ready(Ok(n)) => self.sent += n,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        Pin::new(inner).poll_write(cx, payload)
    }
}

/// Discards the fake response header before the cipher sees a single byte.
///
/// Bytes read past the header end belong to the reply and stay buffered here.
pub(super) struct ResponseHeader {
    /// Carrier bytes not yet handed up; the reply starts at `pos` once done.
    pending: Vec<u8>,
    /// Next byte of `pending` to hand up.
    pos: usize,
    /// Portion of `pending` already searched for the header end.
    scanned: usize,
    /// The header end was found and `pos` marks the first reply byte.
    done: bool,
}

impl ResponseHeader {
    pub(super) fn new() -> Self {
        Self {
            pending: Vec::with_capacity(READ_CHUNK),
            pos: 0,
            scanned: 0,
            done: false,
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
        ready!(self.poll_skip_header(inner, cx))?;
        if self.pos < self.pending.len() {
            let n = out.remaining().min(self.pending.len() - self.pos);
            out.put_slice(&self.pending[self.pos..self.pos + n]);
            self.pos += n;
            if self.pos == self.pending.len() {
                self.pending.clear();
                self.pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(inner).poll_read(cx, out)
    }

    fn poll_skip_header<R: AsyncRead + Unpin>(
        &mut self,
        inner: &mut R,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        while !self.done {
            if let Some(end) = header_end(&self.pending[self.scanned..]) {
                self.pos = self.scanned + end;
                self.scanned = self.pos;
                self.done = true;
                return Poll::Ready(Ok(()));
            }
            // Keep the bytes that may still straddle the marker.
            self.scanned = self.pending.len().saturating_sub(HEADER_END.len() - 1);
            if self.pending.len() >= MAX_RESPONSE_HEADER {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "obfs response header is too long",
                )));
            }
            let start = self.pending.len();
            self.pending.resize(start + READ_CHUNK, 0);
            let (polled, filled) = {
                let mut buf = ReadBuf::new(&mut self.pending[start..]);
                let polled = Pin::new(&mut *inner).poll_read(cx, &mut buf);
                (polled, buf.filled().len())
            };
            self.pending.truncate(start + filled);
            match polled {
                Poll::Ready(Ok(())) if filled == 0 => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "obfs response header is truncated",
                    )));
                }
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        Poll::Ready(Ok(()))
    }
}

/// Offset just past the header terminator in `haystack`, if it is there.
fn header_end(haystack: &[u8]) -> Option<usize> {
    haystack
        .windows(HEADER_END.len())
        .position(|window| window == HEADER_END)
        .map(|at| at + HEADER_END.len())
}
