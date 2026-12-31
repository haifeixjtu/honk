//! simple-obfs (`obfs-local`) shaping for the Shadowsocks TCP carrier.
//!
//! `obfs=http` introduces the first payload with a fake HTTP upgrade request
//! and drops the fake response header before the cipher reads its reply;
//! `obfs=tls` carries the first payload inside a fake TLS ClientHello and
//! frames every later write as an application-data record. Peer wire format:
//! <https://github.com/shadowsocks/simple-obfs>.

mod http;
#[cfg(test)]
mod tests;
mod tls;

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use honk_config::node::{ObfsMode, ShadowsocksConfig};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

use super::stream::SsTransport;
use crate::transport_quality::tcp::TcpPressure;

/// Obfuscation selected by one node, resolved once before the carrier dials.
pub(super) enum ObfsConfig {
    Http(http::RequestSpec),
    Tls(tls::ClientHelloSpec),
}

impl ObfsConfig {
    /// `Ok(None)` when the node dials plain Shadowsocks; an unusable plugin
    /// configuration is an error, never a silent fallback.
    pub(super) fn for_node(
        config: &ShadowsocksConfig,
        server_host: &str,
        port: u16,
    ) -> anyhow::Result<Option<Self>> {
        let Some(options) = config
            .obfs_options()
            .map_err(|(key, reason)| anyhow::anyhow!("Shadowsocks node {key}: {reason}"))?
        else {
            return Ok(None);
        };
        let host = options.host_or(server_host).to_owned();
        match options.mode {
            ObfsMode::Http => Ok(Some(Self::Http(http::RequestSpec::new(
                host,
                port,
                options.uri_or_default().to_owned(),
            )))),
            ObfsMode::Tls => {
                // The configuration layer already refuses this combination.
                if options.uri.is_some() {
                    anyhow::bail!("shadowsocks obfs=tls does not accept obfs-uri");
                }
                Ok(Some(Self::Tls(tls::ClientHelloSpec::new(host))))
            }
        }
    }
}

/// Write half of the shaping, by mode.
enum Writing {
    Http(http::RequestHeader),
    Tls(tls::RecordWriter),
}

impl Writing {
    fn poll_write<W: AsyncWrite + Unpin>(
        &mut self,
        inner: &mut W,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self {
            Self::Http(state) => state.poll_write(inner, cx, buf),
            Self::Tls(state) => state.poll_write(inner, cx, buf),
        }
    }
}

/// Read half of the shaping, by mode.
enum Reading {
    Http(http::ResponseHeader),
    Tls(tls::RecordReader),
}

impl Reading {
    fn poll_read<R: AsyncRead + Unpin>(
        &mut self,
        inner: &mut R,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self {
            Self::Http(state) => state.poll_read(inner, cx, out),
            Self::Tls(state) => state.poll_read(inner, cx, out),
        }
    }
}

/// A carrier that speaks simple-obfs around the cipher stream.
pub(super) struct ObfsStream<S> {
    inner: S,
    write: Writing,
    read: Reading,
}

impl<S> ObfsStream<S> {
    pub(super) fn new(inner: S, config: ObfsConfig) -> Self {
        let (write, read) = match config {
            ObfsConfig::Http(spec) => (
                Writing::Http(http::RequestHeader::new(spec)),
                Reading::Http(http::ResponseHeader::new()),
            ),
            ObfsConfig::Tls(spec) => (
                Writing::Tls(tls::RecordWriter::new(spec)),
                Reading::Tls(tls::RecordReader::new()),
            ),
        };
        Self { inner, write, read }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ObfsStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.read.poll_read(&mut this.inner, cx, out)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ObfsStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.write.poll_write(&mut this.inner, cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

/// Read half of a split [`ObfsStream`].
pub(super) struct ObfsRead<R> {
    inner: R,
    state: Reading,
}

impl<R: AsyncRead + Unpin> AsyncRead for ObfsRead<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.state.poll_read(&mut this.inner, cx, out)
    }
}

/// Write half of a split [`ObfsStream`].
pub(super) struct ObfsWrite<W> {
    inner: W,
    state: Writing,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ObfsWrite<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.state.poll_write(&mut this.inner, cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

impl<S: SsTransport> SsTransport for ObfsStream<S> {
    type Read = ObfsRead<S::Read>;
    type Write = ObfsWrite<S::Write>;

    fn into_parts(self) -> (Self::Read, Self::Write, TcpPressure) {
        let Self { inner, write, read } = self;
        let (read_half, write_half, pressure) = inner.into_parts();
        (
            ObfsRead {
                inner: read_half,
                state: read,
            },
            ObfsWrite {
                inner: write_half,
                state: write,
            },
            pressure,
        )
    }

    fn socket(write: &Self::Write) -> Option<&TcpStream> {
        S::socket(&write.inner)
    }
}
