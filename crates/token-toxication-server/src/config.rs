use std::{net::SocketAddr, path::PathBuf, time::Duration};

use clap::{Args, ValueEnum};

use crate::error::ConfigError;

pub const LETS_ENCRYPT_PRODUCTION_DIRECTORY: &str =
    "https://acme-v02.api.letsencrypt.org/directory";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HttpsMode {
    /// Serve plain HTTP on bind-addr.
    Off,
    /// Serve HTTPS on bind-addr from certificate and private-key files.
    #[value(name = "cert-files")]
    CertFiles,
    /// Serve HTTPS on bind-addr with ACME HTTP-01 managed certificates.
    #[value(name = "acme-http-01")]
    AcmeHttp01,
}

#[derive(Debug, Clone)]
pub enum HttpsConfig {
    Off,
    CertFiles {
        cert_path: PathBuf,
        key_path: PathBuf,
    },
    AcmeHttp01(AcmeHttp01Config),
}

#[derive(Debug, Clone)]
pub struct AcmeHttp01Config {
    pub identifier: String,
    pub email: String,
    pub http_bind_addr: SocketAddr,
    pub cert_dir: PathBuf,
    pub directory_url: String,
}

#[derive(Debug, Clone, Args)]
pub struct Config {
    #[arg(long, env = "TT_BIND_ADDR", default_value = "0.0.0.0:3000")]
    pub bind_addr: SocketAddr,

    #[arg(long, env = "TT_HTTPS_MODE", value_enum, default_value = "off")]
    pub https_mode: HttpsMode,

    #[arg(long, env = "TT_TLS_CERT_PATH")]
    pub tls_cert_path: Option<PathBuf>,

    #[arg(long, env = "TT_TLS_KEY_PATH")]
    pub tls_key_path: Option<PathBuf>,

    #[arg(long, env = "TT_ACME_IDENTIFIER")]
    pub acme_identifier: Option<String>,

    #[arg(long, env = "TT_ACME_EMAIL")]
    pub acme_email: Option<String>,

    #[arg(long, env = "TT_ACME_HTTP_BIND_ADDR", default_value = "0.0.0.0:80")]
    pub acme_http_bind_addr: SocketAddr,

    #[arg(
        long,
        env = "TT_ACME_ALLOW_NONSTANDARD_HTTP_PORT",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub acme_allow_nonstandard_http_port: bool,

    #[arg(long, env = "TT_ACME_CERT_DIR", default_value = "data/acme")]
    pub acme_cert_dir: PathBuf,

    #[arg(
        long,
        env = "TT_ACME_DIRECTORY_URL",
        default_value = LETS_ENCRYPT_PRODUCTION_DIRECTORY
    )]
    pub acme_directory_url: String,

    #[arg(
        long,
        env = "TT_DATABASE_PATH",
        default_value = "data/token-toxication.sqlite3"
    )]
    pub database_path: PathBuf,

    #[arg(long, env = "TT_STATIC_DIR", default_value = "apps/admin/dist")]
    pub static_dir: PathBuf,

    /// Label shown in the admin UI and used as the client setup provider ID to
    /// tell deployments apart. Empty means unset.
    #[arg(
        long,
        env = "TT_INSTANCE_NAME",
        default_value = "",
        value_parser = parse_instance_name
    )]
    pub instance_name: String,

    /// HTTP/1 header and between-request idle deadline, not a request execution timeout.
    #[arg(long, env = "TT_HTTP_HEADER_TIMEOUT_SECS", default_value_t = 60)]
    pub http_header_timeout_secs: u64,

    #[arg(
        long,
        env = "TT_RELAY_STREAM_IDLE_TIMEOUT_SECS",
        default_value_t = 1_800
    )]
    pub relay_stream_idle_timeout_secs: u64,

    #[arg(long, env = "TT_RELAY_STREAM_MAX_DURATION_SECS", default_value_t = 900)]
    pub relay_stream_max_duration_secs: u64,

    /// Deadline for one upstream TCP and TLS connection attempt.
    #[arg(long, env = "TT_UPSTREAM_CONNECT_TIMEOUT_SECS", default_value_t = 10)]
    pub upstream_connect_timeout_secs: u64,

    /// Maximum age of a pooled upstream connection before a fresh connection is dialed.
    #[arg(
        long,
        env = "TT_UPSTREAM_CONNECTION_MAX_LIFETIME_SECS",
        default_value_t = 300
    )]
    pub upstream_connection_max_lifetime_secs: u64,

    #[arg(long, env = "TT_ADMIN_USERNAME", default_value = "admin")]
    pub admin_username: String,

    #[arg(
        long,
        env = "TT_ADMIN_PASSWORD",
        default_value = "change-this-password"
    )]
    pub admin_password: String,

    #[arg(long, env = "TT_API_KEY_PREFIX", default_value = "tokentoxication-")]
    pub api_key_prefix: String,

    #[arg(
        long,
        env = "TT_ALLOW_DEFAULT_ADMIN_PASSWORD",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub allow_default_admin_password: bool,
}

/// Instance names become client provider IDs, config keys, file names, and env
/// var suffixes, so only a portable slug is accepted.
fn parse_instance_name(value: &str) -> Result<String, String> {
    let valid_chars = value
        .bytes()
        .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'));
    let valid_edges = value
        .bytes()
        .next()
        .zip(value.bytes().last())
        .is_some_and(|(first, last)| first.is_ascii_alphanumeric() && last.is_ascii_alphanumeric());
    if value.is_empty() || (value.len() <= 32 && valid_chars && valid_edges) {
        Ok(value.to_owned())
    } else {
        Err("use 1-32 lowercase letters, digits, '-' or '_', starting and ending with a letter or digit".to_owned())
    }
}

impl Config {
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.https_config().map(|_| ())
    }

    pub fn https_config(&self) -> Result<HttpsConfig, ConfigError> {
        if self.http_header_timeout_secs == 0 {
            return Err(ConfigError::ZeroHttpHeaderTimeout);
        }
        self.validate_relay_timeouts()?;
        self.validate_upstream_timeouts()?;
        match self.https_mode {
            HttpsMode::Off => Ok(HttpsConfig::Off),
            HttpsMode::CertFiles => {
                let cert_path = self
                    .tls_cert_path
                    .as_ref()
                    .ok_or(ConfigError::MissingTlsCertPath)?;
                let key_path = self
                    .tls_key_path
                    .as_ref()
                    .ok_or(ConfigError::MissingTlsKeyPath)?;
                if !cert_path.exists() {
                    return Err(ConfigError::MissingTlsCertFile {
                        path: cert_path.clone(),
                    });
                }
                if !key_path.exists() {
                    return Err(ConfigError::MissingTlsKeyFile {
                        path: key_path.clone(),
                    });
                }
                Ok(HttpsConfig::CertFiles {
                    cert_path: cert_path.clone(),
                    key_path: key_path.clone(),
                })
            }
            HttpsMode::AcmeHttp01 => {
                let identifier = self
                    .acme_identifier
                    .as_deref()
                    .ok_or(ConfigError::MissingAcmeIdentifier)?;
                if identifier.trim().is_empty() {
                    return Err(ConfigError::EmptyAcmeIdentifier);
                }
                let email = self
                    .acme_email
                    .as_deref()
                    .ok_or(ConfigError::MissingAcmeEmail)?;
                if email.trim().is_empty() {
                    return Err(ConfigError::EmptyAcmeEmail);
                }
                if self.bind_addr == self.acme_http_bind_addr {
                    return Err(ConfigError::DuplicateAcmeAndServiceListener);
                }
                if self.acme_http_bind_addr.port() != 80 && !self.acme_allow_nonstandard_http_port {
                    return Err(ConfigError::NonstandardAcmeHttpPort);
                }
                Ok(HttpsConfig::AcmeHttp01(AcmeHttp01Config {
                    identifier: identifier.trim().to_string(),
                    email: email.trim().to_string(),
                    http_bind_addr: self.acme_http_bind_addr,
                    cert_dir: self.acme_cert_dir.clone(),
                    directory_url: self.acme_directory_url.clone(),
                }))
            }
        }
    }

    pub fn warn_if_default_admin_password(&self) {
        if self.admin_password == "change-this-password" && !self.allow_default_admin_password {
            tracing::warn!(
                "using default admin password; set TT_ADMIN_PASSWORD before exposing this service"
            );
        }
    }

    pub fn http_header_timeout(&self) -> Duration {
        Duration::from_secs(self.http_header_timeout_secs)
    }

    pub fn relay_stream_idle_timeout(&self) -> Duration {
        Duration::from_secs(self.relay_stream_idle_timeout_secs)
    }

    pub fn relay_stream_max_duration(&self) -> Duration {
        Duration::from_secs(self.relay_stream_max_duration_secs)
    }

    pub fn upstream_connect_timeout(&self) -> Duration {
        Duration::from_secs(self.upstream_connect_timeout_secs)
    }

    pub fn upstream_connection_max_lifetime(&self) -> Duration {
        Duration::from_secs(self.upstream_connection_max_lifetime_secs)
    }

    fn validate_upstream_timeouts(&self) -> Result<(), ConfigError> {
        if self.upstream_connect_timeout_secs == 0 {
            return Err(ConfigError::ZeroUpstreamConnectTimeout);
        }
        if self.upstream_connection_max_lifetime_secs == 0 {
            return Err(ConfigError::ZeroUpstreamConnectionMaxLifetime);
        }
        Ok(())
    }

    fn validate_relay_timeouts(&self) -> Result<(), ConfigError> {
        if self.relay_stream_idle_timeout_secs == 0 {
            return Err(ConfigError::ZeroRelayStreamIdleTimeout);
        }
        if self.relay_stream_max_duration_secs == 0 {
            return Err(ConfigError::ZeroRelayStreamMaxDuration);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, path::PathBuf};

    use clap::{CommandFactory, Parser};

    use super::{Config, HttpsMode, LETS_ENCRYPT_PRODUCTION_DIRECTORY, parse_instance_name};
    use crate::error::ConfigError;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        config: Config,
    }

    #[test]
    fn http_header_timeout_is_configurable_with_a_60_second_default() {
        let command = TestCli::command();
        let argument = command
            .get_arguments()
            .find(|argument| argument.get_id() == "http_header_timeout_secs")
            .expect("the listener deadline must be configurable");
        assert_eq!(argument.get_default_values(), &["60"]);
        let config = TestCli::try_parse_from(["server", "--http-header-timeout-secs", "5"])
            .unwrap()
            .config;
        assert_eq!(
            config.http_header_timeout(),
            std::time::Duration::from_secs(5)
        );
        assert!(config.validate().is_ok());
    }

    #[test]
    fn http_header_timeout_must_be_positive_in_every_tls_mode() {
        for mode in [HttpsMode::Off, HttpsMode::CertFiles, HttpsMode::AcmeHttp01] {
            let mut config = test_config();
            config.https_mode = mode;
            config.http_header_timeout_secs = 0;
            assert!(matches!(
                config.validate(),
                Err(ConfigError::ZeroHttpHeaderTimeout)
            ));
        }
    }

    fn test_config() -> Config {
        Config {
            bind_addr: "127.0.0.1:3000".parse().unwrap(),
            https_mode: HttpsMode::Off,
            tls_cert_path: None,
            tls_key_path: None,
            acme_identifier: None,
            acme_email: None,
            acme_http_bind_addr: "127.0.0.1:80".parse::<SocketAddr>().unwrap(),
            acme_allow_nonstandard_http_port: false,
            acme_cert_dir: PathBuf::from("data/acme"),
            acme_directory_url: LETS_ENCRYPT_PRODUCTION_DIRECTORY.to_string(),
            database_path: PathBuf::from("data/token-toxication.sqlite3"),
            static_dir: PathBuf::from("apps/admin/dist"),
            instance_name: String::new(),
            http_header_timeout_secs: 60,
            relay_stream_idle_timeout_secs: 1_800,
            relay_stream_max_duration_secs: 900,
            upstream_connect_timeout_secs: 10,
            upstream_connection_max_lifetime_secs: 300,
            admin_username: "admin".to_string(),
            admin_password: "change-this-password".to_string(),
            api_key_prefix: "tokentoxication-".to_string(),
            allow_default_admin_password: false,
        }
    }

    #[test]
    fn instance_name_accepts_only_portable_slugs() {
        for name in ["", "tokyo", "tokyo-prod", "custom_name", "a", "node1"] {
            assert_eq!(parse_instance_name(name).as_deref(), Ok(name));
        }
        for name in ["Tokyo", "东京", "tokyo prod", "-tokyo", "tokyo_", "a.b"] {
            assert!(
                parse_instance_name(name).is_err(),
                "{name:?} should be rejected"
            );
        }
        assert!(parse_instance_name(&"a".repeat(32)).is_ok());
        assert!(parse_instance_name(&"a".repeat(33)).is_err());
    }

    #[test]
    fn off_mode_allows_empty_tls_config() {
        assert!(test_config().validate().is_ok());
    }

    #[test]
    fn cert_files_mode_requires_cert_and_key_paths() {
        let mut config = test_config();
        config.https_mode = HttpsMode::CertFiles;
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("--tls-cert-path is required"));
    }

    #[test]
    fn acme_http01_mode_requires_identifier_and_email() {
        let mut config = test_config();
        config.https_mode = HttpsMode::AcmeHttp01;
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("--acme-identifier is required"));

        config.acme_identifier = Some("127.0.0.1".to_string());
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("--acme-email is required"));
    }

    #[test]
    fn acme_http01_mode_rejects_same_listener() {
        let mut config = test_config();
        config.https_mode = HttpsMode::AcmeHttp01;
        config.acme_identifier = Some("127.0.0.1".to_string());
        config.acme_email = Some("ops@example.com".to_string());
        config.acme_http_bind_addr = config.bind_addr;
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("must be different"));
    }

    #[test]
    fn acme_http01_mode_rejects_nonstandard_http_port_by_default() {
        let mut config = test_config();
        config.https_mode = HttpsMode::AcmeHttp01;
        config.acme_identifier = Some("127.0.0.1".to_string());
        config.acme_email = Some("ops@example.com".to_string());
        config.acme_http_bind_addr = "127.0.0.1:8080".parse().unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("must listen on port 80"));
    }

    #[test]
    fn acme_http01_mode_allows_nonstandard_http_port_with_escape_hatch() {
        let mut config = test_config();
        config.https_mode = HttpsMode::AcmeHttp01;
        config.acme_identifier = Some("127.0.0.1".to_string());
        config.acme_email = Some("ops@example.com".to_string());
        config.acme_http_bind_addr = "127.0.0.1:8080".parse().unwrap();
        config.acme_allow_nonstandard_http_port = true;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn relay_timeouts_must_be_positive() {
        let mut config = test_config();
        config.relay_stream_idle_timeout_secs = 0;
        assert!(matches!(
            config.validate(),
            Err(ConfigError::ZeroRelayStreamIdleTimeout)
        ));

        let mut config = test_config();
        config.relay_stream_max_duration_secs = 0;
        assert!(matches!(
            config.validate(),
            Err(ConfigError::ZeroRelayStreamMaxDuration)
        ));
    }

    #[test]
    fn upstream_timeouts_are_configurable_with_connection_guarding_defaults() {
        let command = TestCli::command();
        let connect = command
            .get_arguments()
            .find(|argument| argument.get_id() == "upstream_connect_timeout_secs")
            .expect("the upstream connect deadline must be configurable");
        assert_eq!(connect.get_default_values(), &["10"]);
        let lifetime = command
            .get_arguments()
            .find(|argument| argument.get_id() == "upstream_connection_max_lifetime_secs")
            .expect("the pooled connection lifetime must be configurable");
        assert_eq!(lifetime.get_default_values(), &["300"]);

        let config = TestCli::try_parse_from([
            "server",
            "--upstream-connect-timeout-secs",
            "4",
            "--upstream-connection-max-lifetime-secs",
            "45",
        ])
        .unwrap()
        .config;
        assert_eq!(
            config.upstream_connect_timeout(),
            std::time::Duration::from_secs(4)
        );
        assert_eq!(
            config.upstream_connection_max_lifetime(),
            std::time::Duration::from_secs(45)
        );
        assert!(config.validate().is_ok());
    }

    #[test]
    fn upstream_timeouts_must_be_positive() {
        let mut config = test_config();
        config.upstream_connect_timeout_secs = 0;
        assert!(matches!(
            config.validate(),
            Err(ConfigError::ZeroUpstreamConnectTimeout)
        ));

        let mut config = test_config();
        config.upstream_connection_max_lifetime_secs = 0;
        assert!(matches!(
            config.validate(),
            Err(ConfigError::ZeroUpstreamConnectionMaxLifetime)
        ));
    }
}
