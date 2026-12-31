//! Canonical SIP003 `obfs-local` (simple-obfs) options for Shadowsocks nodes.
//!
//! Share links and subscription records keep `plugin` and `plugin_opts` in the
//! spelling they arrived in, so this module is the one place that decides
//! whether a plugin is supported and what its options select. Peer wire format:
//! <https://github.com/shadowsocks/simple-obfs>.

use super::ShadowsocksConfig;

/// Request target of the fake HTTP request when `obfs-uri` is absent.
const DEFAULT_URI: &str = "/";

/// A rejected node value: the key that supplied it, and the reason.
type OptionError = (&'static str, &'static str);

const PLUGIN_FIELD: &str = "plugin";
const OPTIONS_FIELD: &str = "plugin_opts";

/// Longest accepted `obfs-host`; the peer appends `:port` inside a fixed
/// 256-byte buffer, so a longer name would be truncated into a bad header.
const MAX_HOST_LEN: usize = 249;
/// Longest accepted `obfs-uri`.
const MAX_URI_LEN: usize = 255;

/// SIP003's binary name, its upstream project name, and Clash's plugin alias.
const OBFS_PLUGINS: [&str; 3] = ["obfs-local", "simple-obfs", "obfs"];

/// Whether the plugin name is the simple-obfs plugin honk dials itself.
///
/// The argument may be a bare name or a whole SIP002 `name;options` string, so
/// only the part before the semicolon is compared. Share links and every
/// subscription dialect ask this one question.
pub fn is_supported_obfs_plugin(name: &str) -> bool {
    let name = plugin_name(name);
    !name.is_empty()
        && OBFS_PLUGINS
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
}

/// The plugin name without inline options or surrounding whitespace.
fn plugin_name(plugin: &str) -> &str {
    plugin
        .split_once(';')
        .map_or(plugin, |(name, _)| name)
        .trim()
}

/// Obfuscation the peer applies to the Shadowsocks TCP stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObfsMode {
    /// Fake HTTP request and response headers around the payload.
    Http,
    /// Fake TLS ClientHello and application-data records around the payload.
    Tls,
}

impl ObfsMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Tls => "tls",
        }
    }

    fn parse(value: &str) -> Result<Self, OptionError> {
        if value.eq_ignore_ascii_case("http") {
            Ok(Self::Http)
        } else if value.eq_ignore_ascii_case("tls") {
            Ok(Self::Tls)
        } else {
            Err((OPTIONS_FIELD, "obfs mode must be http or tls"))
        }
    }
}

/// Canonical `obfs-local` options, independent of the spelling that configured them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObfsOptions {
    pub mode: ObfsMode,
    /// `obfs-host`; `None` uses the node's server host.
    pub host: Option<String>,
    /// `obfs-uri`; `None` means `/`. HTTP mode only.
    pub uri: Option<String>,
}

impl ObfsOptions {
    /// Host header and SNI filler, falling back to the dialed server host.
    pub fn host_or<'a>(&'a self, server_host: &'a str) -> &'a str {
        self.host.as_deref().unwrap_or(server_host)
    }

    /// Request target of the fake HTTP request line.
    pub fn uri_or_default(&self) -> &str {
        self.uri.as_deref().unwrap_or(DEFAULT_URI)
    }
}

impl ShadowsocksConfig {
    /// Canonical obfuscation, or `None` when the node dials plain Shadowsocks.
    ///
    /// Each error names the node key that supplied the rejected value.
    pub fn obfs_options(&self) -> Result<Option<ObfsOptions>, OptionError> {
        let Some(plugin) = nonempty(self.plugin.as_deref()) else {
            // Options without a plugin select no wire change; they stay metadata.
            return Ok(None);
        };
        // SIP002 links sometimes keep the whole `name;options` string in `plugin`.
        let name = plugin_name(plugin);
        let inline = nonempty(plugin.split_once(';').map(|(_, options)| options));
        if name.is_empty() {
            return Err((PLUGIN_FIELD, "plugin name must not be empty"));
        }
        if !is_supported_obfs_plugin(name) {
            return Err((
                PLUGIN_FIELD,
                "unsupported Shadowsocks plugin; only obfs-local is supported",
            ));
        }
        let stored = nonempty(self.plugin_opts.as_deref());
        if inline.is_some() && stored.is_some() {
            return Err((
                OPTIONS_FIELD,
                "plugin and plugin_opts both carry obfs options",
            ));
        }
        let mut mode = None;
        let mut host = None;
        let mut uri = None;
        for entry in inline.or(stored).unwrap_or_default().split(';') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let Some((key, value)) = entry.split_once('=') else {
                return Err((OPTIONS_FIELD, "plugin option must be key=value"));
            };
            let value = value.trim();
            match key.trim() {
                "obfs" | "mode" => {
                    let parsed = ObfsMode::parse(value)?;
                    assign(&mut mode, parsed, "conflicting obfs mode")?;
                }
                "obfs-host" | "host" => {
                    let parsed = obfs_host(value)?;
                    assign(&mut host, parsed, "conflicting obfs host")?;
                }
                "obfs-uri" | "uri" => {
                    let parsed = obfs_uri(value)?;
                    assign(&mut uri, parsed, "conflicting obfs uri")?;
                }
                _ => return Err((OPTIONS_FIELD, "unsupported obfs plugin option")),
            }
        }
        let mode = mode.unwrap_or(ObfsMode::Http);
        if mode == ObfsMode::Tls && uri.is_some() {
            return Err((OPTIONS_FIELD, "obfs-uri requires the http obfs mode"));
        }
        Ok(Some(ObfsOptions { mode, host, uri }))
    }
}

/// Trim a stored claim, treating whitespace-only values as absent.
fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Retain one alias claim, accepting repeats of the same value.
fn assign<T: PartialEq>(
    slot: &mut Option<T>,
    value: T,
    conflict: &'static str,
) -> Result<(), OptionError> {
    match slot {
        None => {
            *slot = Some(value);
            Ok(())
        }
        Some(previous) if *previous == value => Ok(()),
        Some(_) => Err((OPTIONS_FIELD, conflict)),
    }
}

/// A bare host name: the peer appends the port itself and splices this into
/// the `Host` header and SNI extension.
fn obfs_host(value: &str) -> Result<String, OptionError> {
    if value.is_empty() {
        return Err((OPTIONS_FIELD, "obfs-host must not be empty"));
    }
    if value.len() > MAX_HOST_LEN
        || value
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
        || value.contains([':', '/'])
    {
        return Err((OPTIONS_FIELD, "obfs-host must be a bare host name"));
    }
    Ok(value.to_owned())
}

/// A request target: it is spliced into the fake request line, so whitespace
/// and control bytes are refused.
fn obfs_uri(value: &str) -> Result<String, OptionError> {
    if !value.starts_with('/') {
        return Err((OPTIONS_FIELD, "obfs-uri must start with /"));
    }
    if value.len() > MAX_URI_LEN
        || value
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err((OPTIONS_FIELD, "obfs-uri must not contain whitespace"));
    }
    Ok(value.to_owned())
}

#[cfg(test)]
mod tests;
