//! Claim-level tests for SIP003 `obfs-local` normalization.

use super::{DEFAULT_URI, MAX_HOST_LEN, MAX_URI_LEN, ObfsMode, is_supported_obfs_plugin};
use crate::node::{Node, ShadowsocksConfig};

fn config(plugin: Option<&str>, options: Option<&str>) -> ShadowsocksConfig {
    ShadowsocksConfig {
        plugin: plugin.map(str::to_owned),
        plugin_opts: options.map(str::to_owned),
        ..ShadowsocksConfig::default()
    }
}

#[test]
fn plain_shadowsocks_has_no_obfuscation() {
    assert_eq!(config(None, None).obfs_options(), Ok(None));
    // Options without a plugin select no wire change.
    assert_eq!(config(None, Some("obfs=tls")).obfs_options(), Ok(None));
}

#[test]
fn obfs_local_defaults_to_http_mode() {
    let options = config(Some("obfs-local"), None)
        .obfs_options()
        .unwrap()
        .unwrap();
    assert_eq!(options.mode, ObfsMode::Http);
    assert_eq!(options.host, None);
    assert_eq!(options.uri, None);
    assert_eq!(options.host_or("ss.example"), "ss.example");
    assert_eq!(options.uri_or_default(), DEFAULT_URI);
}

#[test]
fn obfs_options_accept_sip003_and_clash_spellings() {
    let sip003 = config(
        Some("obfs-local"),
        Some("obfs=http;obfs-host=cdn.example;obfs-uri=/media"),
    )
    .obfs_options()
    .unwrap()
    .unwrap();
    assert_eq!(sip003.mode, ObfsMode::Http);
    assert_eq!(sip003.host.as_deref(), Some("cdn.example"));
    assert_eq!(sip003.uri.as_deref(), Some("/media"));
    assert_eq!(sip003.host_or("ss.example"), "cdn.example");

    let clash = config(Some("obfs"), Some("mode=tls;host=cdn.example"))
        .obfs_options()
        .unwrap()
        .unwrap();
    assert_eq!(clash.mode, ObfsMode::Tls);
    assert_eq!(clash.host.as_deref(), Some("cdn.example"));
    assert_eq!(clash.uri, None);

    for name in ["simple-obfs", "Obfs-Local", " obfs "] {
        assert!(
            config(Some(name), None).obfs_options().unwrap().is_some(),
            "{name}"
        );
    }
}

#[test]
fn inline_plugin_options_are_parsed() {
    let options = config(Some("obfs-local;obfs=tls;host=cdn.example"), None)
        .obfs_options()
        .unwrap()
        .unwrap();
    assert_eq!(options.mode, ObfsMode::Tls);
    assert_eq!(options.host.as_deref(), Some("cdn.example"));
}

#[test]
fn repeated_alias_claims_must_agree() {
    let options = config(
        Some("obfs-local"),
        Some("obfs=http;mode=http;host=a;host=a"),
    )
    .obfs_options()
    .unwrap()
    .unwrap();
    assert_eq!(options.mode, ObfsMode::Http);
    assert_eq!(options.host.as_deref(), Some("a"));
}

#[test]
fn unsupported_plugin_names_are_rejected() {
    for name in ["v2ray-plugin", "kcptun", "obfs4"] {
        let error = config(Some(name), None).obfs_options().unwrap_err();
        assert_eq!(error.0, "plugin", "{name}");
    }
    let empty = config(Some(";obfs=http"), None).obfs_options().unwrap_err();
    assert_eq!(empty.0, "plugin");
}

#[test]
fn plugin_names_are_recognized_ahead_of_their_inline_options() {
    for name in [
        "obfs-local",
        "simple-obfs",
        "obfs",
        " Obfs ",
        "obfs-local;obfs=http",
        "obfs;mode=tls",
    ] {
        assert!(is_supported_obfs_plugin(name), "{name}");
    }
    for name in [
        "",
        " ",
        ";obfs=http",
        "v2ray-plugin",
        "obfs-local2",
        "v2ray-plugin;obfs=http",
    ] {
        assert!(!is_supported_obfs_plugin(name), "{name}");
    }
}

#[test]
fn invalid_obfs_options_are_rejected() {
    for options in [
        "obfs=bogus",
        "obfs",
        "obfs=http;unknown=1",
        "obfs=http;mode=tls",
        "obfs=http;host=cdn.example;obfs-host=other.example",
        "obfs=tls;obfs-uri=/media",
        "obfs=http;obfs-uri=media",
        "obfs=http;obfs-uri=/a b",
        "obfs=http;obfs-host=",
        "obfs=http;obfs-host=cdn example",
        "obfs=http;obfs-host=cdn.example:8080",
        "obfs=http;obfs-host=cdn.example/path",
    ] {
        let error = config(Some("obfs-local"), Some(options))
            .obfs_options()
            .unwrap_err();
        assert_eq!(error.0, "plugin_opts", "{options}");
    }
}

#[test]
fn obfs_option_lengths_are_bounded() {
    let long_host = format!("obfs=http;obfs-host={}", "a".repeat(MAX_HOST_LEN + 1));
    let long_uri = format!("obfs=http;obfs-uri=/{}", "a".repeat(MAX_URI_LEN));
    for options in [long_host.as_str(), long_uri.as_str()] {
        let error = config(Some("obfs-local"), Some(options))
            .obfs_options()
            .unwrap_err();
        assert_eq!(error.0, "plugin_opts", "{options}");
    }
}

#[test]
fn inline_and_stored_options_conflict() {
    let error = config(Some("obfs-local;obfs=http"), Some("obfs=tls"))
        .obfs_options()
        .unwrap_err();
    assert_eq!(error.0, "plugin_opts");
}

#[test]
fn a_configured_plugin_changes_node_identity() {
    let plain = Node::from_share_link("ss://YWVzLTI1Ni1nY206cGFzcw@ss.example:8388#ss").unwrap();
    let obfs = Node::from_share_link(
        "ss://YWVzLTI1Ni1nY206cGFzcw@ss.example:8388?plugin=obfs-local%3Bobfs%3Dhttp#ss",
    )
    .unwrap();
    let tuned = Node::from_share_link(
        "ss://YWVzLTI1Ni1nY206cGFzcw@ss.example:8388?plugin=obfs-local%3Bobfs%3Dhttp%3Bobfs-host%3Dcdn.example#ss",
    )
    .unwrap();
    assert!(!plain.identity_material().contains("plugin"));
    assert_ne!(plain.id, obfs.id);
    assert_ne!(obfs.id, tuned.id);
}

#[test]
fn equivalent_spellings_share_one_node_identity() {
    let separate = Node::from_share_link(
        "ss://YWVzLTI1Ni1nY206cGFzcw@ss.example:8388?plugin=obfs-local&plugin-opts=obfs%3Dhttp%3Bobfs-host%3Dcdn.example#ss",
    )
    .unwrap();
    let combined = Node::from_share_link(
        "ss://YWVzLTI1Ni1nY206cGFzcw@ss.example:8388?plugin=obfs-local%3Bobfs%3Dhttp%3Bobfs-host%3Dcdn.example#ss",
    )
    .unwrap();
    assert_eq!(separate.id, combined.id);
    assert_eq!(
        combined.to_share_link().unwrap(),
        separate.to_share_link().unwrap()
    );
}

#[test]
fn node_validation_rejects_unknown_plugins() {
    let error = Node::from_share_link(
        "ss://YWVzLTI1Ni1nY206cGFzcw@ss.example:8388?plugin=v2ray-plugin%3Btls#ss",
    )
    .unwrap_err();
    assert!(
        matches!(error, crate::ConfigError::Validation(_)),
        "{error}"
    );
}
