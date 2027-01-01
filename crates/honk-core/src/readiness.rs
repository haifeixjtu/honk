//! procd readiness marker for the OpenWrt service script.
//!
//! The init script mints a token, records `<token> <sha256-of-config>` in
//! `/var/run/honk/readiness`, and passes the same pair inside `HONK_READY_*`.
//! `/var/run/honk/core-ready-<token>` is the only proof that this process
//! loaded that configuration and reached a serving runtime: the lifecycle
//! helper treats an instance as managed only while the marker names its PID,
//! token, config hash and listener state. Without the environment the daemon
//! runs exactly as before, so a direct invocation needs no marker.

use std::path::{Path, PathBuf};

use honk_config::Config;
use tracing::warn;

const READINESS_DIR: &str = "/var/run/honk";
const READINESS_FILE: &str = "readiness";
const MARKER_PREFIX: &str = "core-ready-";
const TOKEN_ENV: &str = "HONK_READY_TOKEN";
const CONFIG_HASH_ENV: &str = "HONK_READY_CONFIG_HASH";
const API_ENABLED_ENV: &str = "HONK_READY_API_ENABLED";
const CLASH_API_SECRET_SET_ENV: &str = "HONK_READY_CLASH_API_SECRET_SET";

/// What the service script recorded for this start.
pub(crate) struct Contract {
    token: String,
    config_hash: String,
    api_enabled: bool,
    clash_api_secret_set: bool,
}

impl Contract {
    /// `None` when the script did not ask for a marker.
    fn from_env() -> Option<Self> {
        // The script always exports a token; without one there is no contract.
        std::env::var_os(TOKEN_ENV)?;
        let token = non_empty(TOKEN_ENV);
        let config_hash = non_empty(CONFIG_HASH_ENV);
        let api_enabled = flag(API_ENABLED_ENV);
        let clash_api_secret_set = flag(CLASH_API_SECRET_SET_ENV);
        match (token, config_hash, api_enabled, clash_api_secret_set) {
            (Some(token), Some(config_hash), Some(api_enabled), Some(clash_api_secret_set)) => {
                Some(Self {
                    token,
                    config_hash,
                    api_enabled,
                    clash_api_secret_set,
                })
            }
            _ => {
                // A partially exported contract proves nothing; say which part is
                // missing instead of publishing a marker the helper would trust.
                let missing = if non_empty(TOKEN_ENV).is_none() {
                    "readiness token is missing"
                } else if non_empty(CONFIG_HASH_ENV).is_none() {
                    "readiness config hash is missing"
                } else if flag(API_ENABLED_ENV).is_none() {
                    "readiness API state is missing"
                } else {
                    "readiness Clash API state is missing"
                };
                warn!(missing, "ignoring the service readiness contract");
                None
            }
        }
    }
}

fn non_empty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn flag(name: &str) -> Option<bool> {
    match non_empty(name)?.as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// The published marker; dropping it withdraws the file.
pub(crate) struct Marker {
    path: PathBuf,
    body: String,
}

impl Marker {
    /// `None` when this start has no contract, or when the recorded start
    /// cannot be confirmed. A gateway must keep booting without a marker.
    pub(crate) fn from_env(config_path: &Path, config: &Config) -> Option<Self> {
        let contract = Contract::from_env()?;
        match Self::build(contract, config_path, config, Path::new(READINESS_DIR)) {
            Ok(marker) => Some(marker),
            Err(error) => {
                warn!(%error, "service readiness contract rejected");
                None
            }
        }
    }

    fn build(
        contract: Contract,
        config_path: &Path,
        config: &Config,
        directory: &Path,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            contract
                .token
                .chars()
                .all(|character| matches!(character, '0'..='9' | 'a'..='f' | '-')),
            "readiness token is malformed"
        );
        let recorded = std::fs::read_to_string(directory.join(READINESS_FILE))?;
        let mut fields = recorded.split_whitespace();
        anyhow::ensure!(
            fields.next() == Some(contract.token.as_str())
                && fields.next() == Some(contract.config_hash.as_str()),
            "readiness file does not describe this start"
        );
        anyhow::ensure!(
            crate::configuration::digest(&std::fs::read(config_path)?) == contract.config_hash,
            "configuration changed after the service validated it"
        );

        let api_enabled = config.experimental.native_api.enabled;
        let clash_api_secret_set = !config.experimental.clash_api.secret.is_empty();
        if api_enabled != contract.api_enabled {
            warn!(
                reported = contract.api_enabled,
                runtime = api_enabled,
                "readiness API state disagrees with the parsed configuration"
            );
        }
        if clash_api_secret_set != contract.clash_api_secret_set {
            warn!(
                reported = contract.clash_api_secret_set,
                runtime = clash_api_secret_set,
                "readiness Clash API state disagrees with the parsed configuration"
            );
        }

        use std::fmt::Write as _;
        let mut body = String::new();
        writeln!(body, "pid={}", std::process::id()).expect("writing to a String is infallible");
        writeln!(body, "token={}", contract.token).expect("writing to a String is infallible");
        writeln!(body, "config_hash={}", contract.config_hash)
            .expect("writing to a String is infallible");
        writeln!(body, "api_enabled={api_enabled}").expect("writing to a String is infallible");
        if api_enabled {
            writeln!(body, "api_listen={}", config.experimental.native_api.listen)
                .expect("writing to a String is infallible");
        }
        writeln!(body, "clash_api_secret_set={clash_api_secret_set}")
            .expect("writing to a String is infallible");
        Ok(Self {
            path: directory.join(format!("{MARKER_PREFIX}{}", contract.token)),
            body,
        })
    }

    /// Publishers report a failed write once; the runtime keeps serving.
    pub(crate) fn publish(&self) {
        if let Err(error) = self.write() {
            warn!(path = %self.path.display(), %error, "readiness marker publish failed");
        }
    }

    fn write(&self) -> std::io::Result<()> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&self.path)?;
        file.write_all(self.body.as_bytes())?;
        file.sync_all()
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::{Contract, Marker, READINESS_FILE};
    use honk_config::Config;

    /// The init script mints the token from `/proc/sys/kernel/random/uuid`.
    const TOKEN: &str = "3f2a1b4c-5d6e-7f80-9a1b-2c3d4e5f6071";

    fn contract(directory: &std::path::Path, config: &[u8]) -> Contract {
        let hash = crate::configuration::digest(config);
        std::fs::write(directory.join(READINESS_FILE), format!("{TOKEN} {hash}\n")).unwrap();
        Contract {
            token: TOKEN.into(),
            config_hash: hash,
            api_enabled: true,
            clash_api_secret_set: false,
        }
    }

    #[test]
    fn marker_names_the_runtime_state_of_this_process() {
        let directory = tempfile::tempdir().unwrap();
        let entry = directory.path().join("config.dae");
        std::fs::write(&entry, b"global {}\n").unwrap();
        let mut config = Config::default();
        config.experimental.native_api.enabled = true;
        config.experimental.native_api.listen = "127.0.0.1:7788".into();

        let marker = Marker::build(
            contract(directory.path(), b"global {}\n"),
            &entry,
            &config,
            directory.path(),
        )
        .unwrap();
        let path = directory.path().join(format!("core-ready-{TOKEN}"));
        marker.publish();
        let body = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            body,
            format!(
                "pid={}\ntoken={TOKEN}\nconfig_hash={}\napi_enabled=true\napi_listen=127.0.0.1:7788\nclash_api_secret_set=false\n",
                std::process::id(),
                crate::configuration::digest(b"global {}\n"),
            )
        );

        drop(marker);
        assert!(!path.exists());
    }

    #[test]
    fn marker_refuses_a_configuration_that_changed_after_validation() {
        let directory = tempfile::tempdir().unwrap();
        let entry = directory.path().join("config.dae");
        std::fs::write(&entry, b"global {}\n").unwrap();
        let error = Marker::build(
            contract(directory.path(), b"global { log_level: info }\n"),
            &entry,
            &Config::default(),
            directory.path(),
        )
        .err()
        .expect("a changed configuration must not publish a marker");
        assert!(
            error
                .to_string()
                .contains("configuration changed after the service validated it"),
            "{error}"
        );
        assert!(
            !directory
                .path()
                .join(format!("core-ready-{TOKEN}"))
                .exists()
        );
    }
}
