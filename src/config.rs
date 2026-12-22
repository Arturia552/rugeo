//! TOML configuration loading, validation, update mode resolution, and secret-redacted logging.

use std::ffi::OsStr;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, fmt, fs};

use jiff::tz::TimeZone;
use reqwest::Url;
use serde::{Deserialize, Deserializer, Serialize};
use tracing_subscriber::EnvFilter;

use crate::error::{AppError, AppResult};

/// Environment variable overriding the default configuration file path.
pub const CONFIG_ENV_VAR: &str = "RUGEO_CONFIG";
/// Default configuration file path used when neither CLI flag nor environment variable is set.
pub const DEFAULT_CONFIG_PATH: &str = "config.toml";
/// Default HTTP bind host.
pub const DEFAULT_HOST: &str = "0.0.0.0";
/// Default HTTP listen port.
pub const DEFAULT_PORT: u16 = 8080;
/// Default local MMDB file path.
pub const DEFAULT_MMDB_PATH: &str = "data/GeoLite2-City.mmdb";
/// Default MMDB auto-update interval in hours.
pub const DEFAULT_UPDATE_INTERVAL_HOURS: u64 = 24;
/// Default MMDB download timeout in seconds.
pub const DEFAULT_UPDATE_TIMEOUT_SECS: u64 = 60;
/// Default MaxMind GeoLite2 edition identifier.
pub const DEFAULT_MAXMIND_EDITION_ID: &str = "GeoLite2-City";
/// Default tracing log level filter.
pub const DEFAULT_LOG_LEVEL: &str = "info";

const REDACTED: &str = "[REDACTED]";
const VALID_LOG_LEVELS: [&str; 6] = ["trace", "debug", "info", "warn", "error", "off"];

/// Effective MMDB update strategy derived from `[mmdb.update]` configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateMode {
    /// Download updates from MaxMind official API using account ID and license key.
    MaxmindOfficial,
    /// Download updates from a user-supplied HTTP/HTTPS URL.
    CustomUrl,
    /// Disable remote updates and serve only from the local MMDB file.
    StaticLocal,
}

impl UpdateMode {
    /// Returns the canonical snake_case representation of this mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MaxmindOfficial => "maxmind_official",
            Self::CustomUrl => "custom_url",
            Self::StaticLocal => "static_local",
        }
    }
}

impl fmt::Display for UpdateMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Output format for `tracing-subscriber` logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    /// Compact single-line text format.
    #[default]
    #[serde(alias = "text")]
    Compact,
    /// Multi-line developer-friendly pretty format.
    Pretty,
    /// Structured JSON lines format.
    Json,
}

impl LogFormat {
    /// Returns the canonical snake_case representation of this log format.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Pretty => "pretty",
            Self::Json => "json",
        }
    }
}

impl fmt::Display for LogFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Root application configuration loaded from TOML.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub non_public_ip: NonPublicIpConfig,
    pub mmdb: MmdbConfig,
    pub logging: LoggingConfig,
}

impl Config {
    /// Resolves the config path from process args and `RUGEO_CONFIG`, then loads and validates it.
    ///
    /// # Errors
    /// Returns [`AppError::Config`] if CLI arguments are malformed, the file cannot be read or
    /// parsed as TOML, or startup validation fails.
    pub fn load() -> AppResult<Self> {
        let path = resolve_config_path_from_env()?;
        Self::from_file(&path)
    }

    /// Resolves the config path from explicit CLI args and env value, then loads and validates it.
    ///
    /// # Errors
    /// Returns [`AppError::Config`] if arguments are invalid, the file cannot be read or parsed,
    /// or validation fails.
    pub fn load_with<I, S>(args: I, env_value: Option<&OsStr>) -> AppResult<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let path = resolve_config_path(args, env_value)?;
        Self::from_file(&path)
    }

    /// Reads, parses, and validates a TOML configuration file from disk.
    ///
    /// # Errors
    /// Returns [`AppError::Config`] if reading, TOML decoding, or validation fails.
    pub fn from_file(path: impl AsRef<Path>) -> AppResult<Self> {
        let path = path.as_ref();
        let content = fs::read_to_string(path).map_err(|err| {
            AppError::Config(format!(
                "failed to read config file '{}': {err}",
                path.display()
            ))
        })?;
        Self::from_toml_str(&content).map_err(|err| {
            AppError::Config(format!("invalid config file '{}': {err}", path.display()))
        })
    }

    /// Parses and validates a TOML configuration string.
    ///
    /// # Errors
    /// Returns [`AppError::Config`] if TOML decoding or startup validation fails.
    pub fn from_toml_str(content: &str) -> AppResult<Self> {
        let config: Self = toml::from_str(content)
            .map_err(|err| AppError::Config(format!("failed to parse TOML config: {err}")))?;
        config.validate()?;
        Ok(config)
    }

    /// Validates all configuration sections for startup readiness.
    ///
    /// # Errors
    /// Returns [`AppError::Config`] describing the first invalid setting encountered.
    pub fn validate(&self) -> AppResult<()> {
        self.server.validate()?;
        crate::geo::validate_coordinates(self.non_public_ip.lat, self.non_public_ip.lon)
            .map_err(|err| AppError::Config(format!("non_public_ip: {err}")))?;
        self.non_public_ip.validate_time_zone()?;
        self.mmdb.validate()?;
        self.logging.validate()?;
        Ok(())
    }

    /// Returns the effective MMDB update mode derived from `[mmdb.update]`.
    #[must_use]
    pub fn update_mode(&self) -> UpdateMode {
        self.mmdb.update_mode()
    }

    /// Returns `true` when updates are enabled in config but degraded to `static_local`
    /// because neither MaxMind official credentials nor a custom URL was supplied.
    #[must_use]
    pub fn is_update_degraded(&self) -> bool {
        self.mmdb.is_update_degraded()
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NonPublicIpConfig {
    pub lat: f64,
    pub lon: f64,
    #[serde(deserialize_with = "deserialize_time_zone")]
    pub time_zone: TimeZone,
}

fn deserialize_time_zone<'de, D: Deserializer<'de>>(deserializer: D) -> Result<TimeZone, D::Error> {
    let name = String::deserialize(deserializer)?;
    TimeZone::get(&name).map_err(serde::de::Error::custom)
}

impl Default for NonPublicIpConfig {
    fn default() -> Self {
        Self {
            lat: 31.2304,
            lon: 121.4737,
            time_zone: TimeZone::get("Asia/Shanghai").expect("bundled Asia/Shanghai time zone"),
        }
    }
}

impl NonPublicIpConfig {
    pub(crate) fn validate_time_zone(&self) -> AppResult<()> {
        if self.time_zone.iana_name().is_none() {
            return Err(AppError::Config(
                "non_public_ip.time_zone must be a valid IANA time zone".to_owned(),
            ));
        }
        Ok(())
    }
}

/// HTTP server bind configuration (`[server]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.to_owned(),
            port: DEFAULT_PORT,
        }
    }
}

impl ServerConfig {
    /// Formats the host and port for binding a TCP listener, bracketing IPv6 addresses.
    #[must_use]
    pub fn bind_addr(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Validates bind host and listen port.
    ///
    /// # Errors
    /// Returns [`AppError::Config`] if `host` is not a valid IP address or `localhost`, or if
    /// `port` is zero.
    pub fn validate(&self) -> AppResult<()> {
        if self.host.is_empty() || self.host.trim() != self.host {
            return Err(AppError::Config(
                "server.host must not be empty or contain surrounding whitespace".to_owned(),
            ));
        }
        let valid_host =
            self.host.parse::<IpAddr>().is_ok() || self.host.eq_ignore_ascii_case("localhost");
        if !valid_host {
            return Err(AppError::Config(format!(
                "server.host '{}' must be a valid IP address or 'localhost'",
                self.host
            )));
        }
        if self.port == 0 {
            return Err(AppError::Config(
                "server.port must be greater than 0".to_owned(),
            ));
        }
        Ok(())
    }
}

/// MMDB database configuration (`[mmdb]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MmdbConfig {
    pub path: PathBuf,
    pub update: MmdbUpdateConfig,
}

impl Default for MmdbConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from(DEFAULT_MMDB_PATH),
            update: MmdbUpdateConfig::default(),
        }
    }
}

impl MmdbConfig {
    /// Returns the effective MMDB update mode.
    #[must_use]
    pub fn update_mode(&self) -> UpdateMode {
        self.update.update_mode()
    }

    /// Returns `true` if remote updates were enabled but degraded to `static_local`.
    #[must_use]
    pub fn is_update_degraded(&self) -> bool {
        self.update.is_degraded_to_static_local()
    }

    /// Validates MMDB path and update settings.
    ///
    /// # Errors
    /// Returns [`AppError::Config`] if `path` is empty or `[mmdb.update]` validation fails.
    pub fn validate(&self) -> AppResult<()> {
        if self.path.as_os_str().is_empty() || self.path.to_string_lossy().trim().is_empty() {
            return Err(AppError::Config("mmdb.path must not be empty".to_owned()));
        }
        self.update.validate()
    }
}

/// MMDB automatic update settings (`[mmdb.update]`) with secret-redacted [`fmt::Debug`].
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MmdbUpdateConfig {
    pub enabled: bool,
    pub interval_hours: u64,
    pub timeout_secs: u64,
    pub maxmind_edition_id: String,
    #[serde(deserialize_with = "deserialize_trimmed_option")]
    pub maxmind_account_id: Option<String>,
    #[serde(deserialize_with = "deserialize_trimmed_option")]
    pub maxmind_license_key: Option<String>,
    #[serde(deserialize_with = "deserialize_trimmed_option")]
    pub custom_url: Option<String>,
}

impl Default for MmdbUpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_hours: DEFAULT_UPDATE_INTERVAL_HOURS,
            timeout_secs: DEFAULT_UPDATE_TIMEOUT_SECS,
            maxmind_edition_id: DEFAULT_MAXMIND_EDITION_ID.to_owned(),
            maxmind_account_id: None,
            maxmind_license_key: None,
            custom_url: None,
        }
    }
}

impl fmt::Debug for MmdbUpdateConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MmdbUpdateConfig")
            .field("enabled", &self.enabled)
            .field("interval_hours", &self.interval_hours)
            .field("timeout_secs", &self.timeout_secs)
            .field("maxmind_edition_id", &self.maxmind_edition_id)
            .field(
                "maxmind_account_id",
                &self.maxmind_account_id().map(|_| REDACTED),
            )
            .field(
                "maxmind_license_key",
                &self.maxmind_license_key().map(|_| REDACTED),
            )
            .field("custom_url", &self.custom_url().map(redact_url))
            .finish()
    }
}

impl MmdbUpdateConfig {
    /// Returns the update polling interval as a [`Duration`].
    #[must_use]
    pub fn interval(&self) -> Duration {
        Duration::from_secs(self.interval_hours.saturating_mul(3600))
    }

    /// Returns the download request timeout as a [`Duration`].
    #[must_use]
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs)
    }

    /// Returns the trimmed MaxMind account ID if configured and non-empty.
    #[must_use]
    pub fn maxmind_account_id(&self) -> Option<&str> {
        non_empty_trimmed(self.maxmind_account_id.as_deref())
    }

    /// Returns the trimmed MaxMind license key if configured and non-empty.
    #[must_use]
    pub fn maxmind_license_key(&self) -> Option<&str> {
        non_empty_trimmed(self.maxmind_license_key.as_deref())
    }

    /// Returns the trimmed custom MMDB download URL if configured and non-empty.
    #[must_use]
    pub fn custom_url(&self) -> Option<&str> {
        non_empty_trimmed(self.custom_url.as_deref())
    }

    /// Resolves the active [`UpdateMode`] with precedence:
    /// `maxmind_official` > `custom_url` > `static_local` (or `static_local` when disabled).
    #[must_use]
    pub fn update_mode(&self) -> UpdateMode {
        if !self.enabled {
            return UpdateMode::StaticLocal;
        }
        if self.maxmind_account_id().is_some() && self.maxmind_license_key().is_some() {
            return UpdateMode::MaxmindOfficial;
        }
        if self.custom_url().is_some() {
            return UpdateMode::CustomUrl;
        }
        UpdateMode::StaticLocal
    }

    /// Returns `true` when updates are enabled but degrade to `static_local` due to missing source.
    #[must_use]
    pub fn is_degraded_to_static_local(&self) -> bool {
        self.enabled && self.update_mode() == UpdateMode::StaticLocal
    }

    /// Validates update intervals, credentials, edition ID, and custom URL format.
    ///
    /// # Errors
    /// Returns [`AppError::Config`] if any update setting is invalid or half-configured.
    pub fn validate(&self) -> AppResult<()> {
        if self.interval_hours == 0 {
            return Err(AppError::Config(
                "mmdb.update.interval_hours must be greater than 0".to_owned(),
            ));
        }
        if self.timeout_secs == 0 {
            return Err(AppError::Config(
                "mmdb.update.timeout_secs must be greater than 0".to_owned(),
            ));
        }

        if let Some(url) = self.custom_url() {
            validate_http_url(url)?;
        }

        if self.enabled {
            let has_account = self.maxmind_account_id().is_some();
            let has_license = self.maxmind_license_key().is_some();
            if has_account != has_license {
                return Err(AppError::Config(
                    "mmdb.update.maxmind_account_id and mmdb.update.maxmind_license_key must both be set"
                        .to_owned(),
                ));
            }
            if has_account && self.maxmind_edition_id.trim().is_empty() {
                return Err(AppError::Config(
                    "mmdb.update.maxmind_edition_id must not be empty in maxmind_official mode"
                        .to_owned(),
                ));
            }
        }

        Ok(())
    }
}

/// Logging configuration (`[logging]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingConfig {
    pub level: String,
    pub format: LogFormat,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: DEFAULT_LOG_LEVEL.to_owned(),
            format: LogFormat::default(),
        }
    }
}

impl LoggingConfig {
    /// Validates that `level` is a valid log level or `EnvFilter` directive list.
    ///
    /// # Errors
    /// Returns [`AppError::Config`] if `level` is empty or contains an invalid directive.
    pub fn validate(&self) -> AppResult<()> {
        let trimmed = self.level.trim();
        if trimmed.is_empty() {
            return Err(AppError::Config(
                "logging.level must not be empty".to_owned(),
            ));
        }

        for directive in trimmed.split(',') {
            let directive = directive.trim();
            if directive.is_empty() {
                return Err(AppError::Config(format!(
                    "logging.level '{}' contains an empty directive",
                    self.level
                )));
            }
            let level_part = match directive.split_once('=') {
                Some((target, level)) => {
                    if target.trim().is_empty() {
                        return Err(AppError::Config(format!(
                            "logging.level '{}' has an empty target before '='",
                            self.level
                        )));
                    }
                    level.trim()
                }
                None => directive,
            };
            if !is_valid_log_level(level_part) {
                return Err(AppError::Config(format!(
                    "logging.level '{}' contains unsupported level '{level_part}'",
                    self.level
                )));
            }
        }

        EnvFilter::try_new(trimmed).map_err(|err| {
            AppError::Config(format!("invalid logging.level '{}': {err}", self.level))
        })?;
        Ok(())
    }
}

/// Resolves the configuration file path from process arguments and the `RUGEO_CONFIG` env var.
///
/// # Errors
/// Returns [`AppError::Config`] if `--config` / `-c` is present with a missing or empty value.
pub fn resolve_config_path_from_env() -> AppResult<PathBuf> {
    let env_value = env::var_os(CONFIG_ENV_VAR);
    resolve_config_path(env::args_os().skip(1), env_value.as_deref())
}

/// Resolves the configuration file path using precedence:
/// `--config` / `-c` CLI flag > `RUGEO_CONFIG` environment variable > `config.toml`.
///
/// # Errors
/// Returns [`AppError::Config`] if `--config` / `-c` is present with a missing or empty value.
pub fn resolve_config_path<I, S>(args: I, env_value: Option<&OsStr>) -> AppResult<PathBuf>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cli_path: Option<PathBuf> = None;
    let mut iter = args.into_iter();

    while let Some(arg) = iter.next() {
        let arg_os = arg.as_ref();
        if arg_os == "--" {
            break;
        }
        if arg_os == "--config" || arg_os == "-c" {
            let value = iter.next().ok_or_else(|| {
                AppError::Config(format!(
                    "missing config path after {}",
                    arg_os.to_string_lossy()
                ))
            })?;
            cli_path = Some(validate_cli_path(arg_os, value.as_ref())?);
            continue;
        }
        if let Some(arg_str) = arg_os.to_str()
            && let Some(value) = arg_str
                .strip_prefix("--config=")
                .or_else(|| arg_str.strip_prefix("-c="))
        {
            cli_path = Some(validate_cli_path(arg_os, OsStr::new(value))?);
        }
    }

    if let Some(path) = cli_path {
        return Ok(path);
    }

    if let Some(env_os) = env_value
        && !env_os.is_empty()
        && !env_os.to_string_lossy().trim().is_empty()
    {
        return Ok(PathBuf::from(env_os));
    }

    Ok(PathBuf::from(DEFAULT_CONFIG_PATH))
}

fn validate_cli_path(flag: &OsStr, value: &OsStr) -> AppResult<PathBuf> {
    if value.is_empty() || value.to_string_lossy().trim().is_empty() {
        return Err(AppError::Config(format!(
            "config path for {} must not be empty",
            flag.to_string_lossy()
        )));
    }
    Ok(PathBuf::from(value))
}

fn deserialize_trimmed_option<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }))
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn is_valid_log_level(level: &str) -> bool {
    VALID_LOG_LEVELS
        .iter()
        .any(|valid| level.eq_ignore_ascii_case(valid))
}

fn validate_http_url(raw: &str) -> AppResult<()> {
    if raw
        .chars()
        .any(|c| c.is_ascii_whitespace() || c.is_control())
    {
        return Err(AppError::Config(
            "mmdb.update.custom_url must not contain whitespace or control characters".to_owned(),
        ));
    }

    let parsed = Url::parse(raw)
        .map_err(|_| AppError::Config("mmdb.update.custom_url is not a valid URL".to_owned()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::Config(
            "mmdb.update.custom_url must start with 'http://' or 'https://'".to_owned(),
        ));
    }
    if !parsed.has_host() {
        return Err(AppError::Config(
            "mmdb.update.custom_url must include a non-empty host".to_owned(),
        ));
    }
    Ok(())
}

fn redact_url(raw: &str) -> String {
    if let Ok(parsed) = Url::parse(raw) {
        let scheme = parsed.scheme();
        let host = parsed.host_str().unwrap_or("");
        let port_part = parsed.port().map_or_else(String::new, |p| format!(":{p}"));
        let authority = if !parsed.username().is_empty() || parsed.password().is_some() {
            format!("{REDACTED}@{host}{port_part}")
        } else {
            format!("{host}{port_part}")
        };
        let path = parsed.path();
        return if parsed.query().is_some() {
            format!("{scheme}://{authority}{path}?{REDACTED}")
        } else {
            format!("{scheme}://{authority}{path}")
        };
    }

    REDACTED.to_owned()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempConfigFile {
        path: PathBuf,
    }

    impl TempConfigFile {
        fn new(content: &str) -> Self {
            let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "rugeo-config-test-{}-{seq}.toml",
                std::process::id()
            ));
            fs::write(&path, content).expect("write temporary config file");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempConfigFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    #[test]
    fn empty_toml_uses_valid_defaults_and_degrades_to_static_local() {
        let cfg = Config::from_toml_str("").expect("parse empty config");
        assert_eq!(cfg.server.host, "0.0.0.0");
        assert_eq!(cfg.server.port, 8080);
        assert_eq!(
            cfg.non_public_ip.time_zone.iana_name(),
            Some("Asia/Shanghai")
        );
        assert_eq!(cfg.server.bind_addr(), "0.0.0.0:8080");
        assert_eq!(cfg.mmdb.path, PathBuf::from("data/GeoLite2-City.mmdb"));
        assert!(cfg.mmdb.update.enabled);
        assert_eq!(cfg.mmdb.update.interval_hours, 24);
        assert_eq!(cfg.mmdb.update.interval(), Duration::from_secs(24 * 3600));
        assert_eq!(cfg.mmdb.update.timeout_secs, 60);
        assert_eq!(cfg.mmdb.update.timeout(), Duration::from_secs(60));
        assert_eq!(cfg.mmdb.update.maxmind_edition_id, "GeoLite2-City");
        assert_eq!(cfg.logging.level, "info");
        assert_eq!(cfg.logging.format, LogFormat::Compact);
        assert_eq!(cfg.update_mode(), UpdateMode::StaticLocal);
        assert!(cfg.is_update_degraded());
    }

    #[test]
    fn validates_non_public_ip_defaults() {
        let cfg = Config::from_toml_str("[non_public_ip]\ntime_zone = 'UTC'").unwrap();
        assert_eq!(cfg.non_public_ip.time_zone.iana_name(), Some("UTC"));
        for field in ["time_zone = 'Invalid/Zone'", "lat = 91.0", "lon = -181.0"] {
            assert!(Config::from_toml_str(&format!("[non_public_ip]\n{field}")).is_err());
        }
    }

    #[test]
    fn full_toml_parses_all_sections_cleanly() {
        let raw = r#"
[server]
host = "::1"
port = 9090

[mmdb]
path = "/var/lib/rugeo/GeoLite2-City.mmdb"

[mmdb.update]
enabled = true
interval_hours = 12
timeout_secs = 45
maxmind_edition_id = "GeoLite2-City"
maxmind_account_id = "123456"
maxmind_license_key = "secret_key_value"
custom_url = "https://mirror.example.com/GeoLite2-City.mmdb"

[logging]
level = "info,rugeo=debug,tower_http=warn"
format = "json"
"#;

        let cfg = Config::from_toml_str(raw).expect("parse full config");
        assert_eq!(cfg.server.bind_addr(), "[::1]:9090");
        assert_eq!(
            cfg.mmdb.path,
            PathBuf::from("/var/lib/rugeo/GeoLite2-City.mmdb")
        );
        assert_eq!(cfg.mmdb.update.interval_hours, 12);
        assert_eq!(cfg.mmdb.update.timeout_secs, 45);
        assert_eq!(cfg.mmdb.update.maxmind_account_id(), Some("123456"));
        assert_eq!(
            cfg.mmdb.update.maxmind_license_key(),
            Some("secret_key_value")
        );
        assert_eq!(cfg.update_mode(), UpdateMode::MaxmindOfficial);
        assert!(!cfg.is_update_degraded());
        assert_eq!(cfg.logging.format, LogFormat::Json);
    }

    #[test]
    fn example_template_parses_and_validates() {
        let cfg = Config::from_toml_str(include_str!("../config.example.toml"))
            .expect("config.example.toml must be valid");
        assert_eq!(cfg.update_mode(), UpdateMode::CustomUrl);
        assert!(!cfg.is_update_degraded());
        assert_eq!(
            cfg.mmdb.update.custom_url(),
            Some("https://cdn.jsdelivr.net/npm/geolite2-city/GeoLite2-City.mmdb.gz")
        );
    }

    #[test]
    fn rejects_cors_configuration_sections_and_fields() {
        let with_cors_section = r#"
[server]
host = "127.0.0.1"
port = 8080

[cors]
allow_origins = ["*"]
"#;
        let err = Config::from_toml_str(with_cors_section).expect_err("must reject [cors]");
        assert!(matches!(err, AppError::Config(_)));

        let with_server_cors = r#"
[server]
host = "127.0.0.1"
port = 8080
cors_origins = ["*"]
"#;
        let err = Config::from_toml_str(with_server_cors).expect_err("must reject server cors");
        assert!(matches!(err, AppError::Config(_)));
    }

    #[test]
    fn update_mode_precedence_and_degradation() {
        // MaxMind official takes precedence even if custom_url is also set.
        let official = Config::from_toml_str(
            r#"
[mmdb.update]
enabled = true
maxmind_account_id = "1001"
maxmind_license_key = "key-xyz"
custom_url = "https://mirror.example.com/db.mmdb"
"#,
        )
        .expect("official config");
        assert_eq!(official.update_mode(), UpdateMode::MaxmindOfficial);
        assert!(!official.is_update_degraded());

        // Custom URL mode when MaxMind credentials are absent/blank.
        let custom = Config::from_toml_str(
            r#"
[mmdb.update]
enabled = true
maxmind_account_id = ""
maxmind_license_key = "   "
custom_url = "https://mirror.example.com/GeoLite2-City.tar.gz"
"#,
        )
        .expect("custom url config");
        assert_eq!(custom.update_mode(), UpdateMode::CustomUrl);
        assert!(!custom.is_update_degraded());

        // Degraded mode: enabled = true but neither official credentials nor custom_url set.
        let degraded = Config::from_toml_str(
            r#"
[mmdb.update]
enabled = true
maxmind_account_id = ""
maxmind_license_key = ""
custom_url = ""
"#,
        )
        .expect("degraded config");
        assert_eq!(degraded.update_mode(), UpdateMode::StaticLocal);
        assert!(degraded.is_update_degraded());

        // Explicit static_local when disabled, even if credentials exist.
        let disabled = Config::from_toml_str(
            r#"
[mmdb.update]
enabled = false
maxmind_account_id = "1001"
maxmind_license_key = "key-xyz"
"#,
        )
        .expect("disabled update config");
        assert_eq!(disabled.update_mode(), UpdateMode::StaticLocal);
        assert!(!disabled.is_update_degraded());
    }

    #[test]
    fn update_mode_serializes_to_expected_snake_case() {
        assert_eq!(
            serde_json::to_string(&UpdateMode::MaxmindOfficial).expect("serialize"),
            "\"maxmind_official\""
        );
        assert_eq!(
            serde_json::to_string(&UpdateMode::CustomUrl).expect("serialize"),
            "\"custom_url\""
        );
        assert_eq!(
            serde_json::to_string(&UpdateMode::StaticLocal).expect("serialize"),
            "\"static_local\""
        );
    }

    #[test]
    fn validation_rejects_invalid_settings() {
        let invalid_cases = [
            ("[server]\nport = 0\n", "zero port"),
            ("[server]\nhost = \"\"\n", "empty host"),
            ("[server]\nhost = \"http://127.0.0.1\"\n", "scheme in host"),
            ("[mmdb]\npath = \"   \"\n", "blank mmdb path"),
            ("[mmdb.update]\ninterval_hours = 0\n", "zero interval"),
            ("[mmdb.update]\ntimeout_secs = 0\n", "zero timeout"),
            (
                "[mmdb.update]\nenabled = true\nmaxmind_account_id = \"123\"\n",
                "missing license key",
            ),
            (
                "[mmdb.update]\nenabled = true\nmaxmind_license_key = \"abc\"\n",
                "missing account id",
            ),
            (
                "[mmdb.update]\nenabled = true\nmaxmind_account_id = \"123\"\nmaxmind_license_key = \"abc\"\nmaxmind_edition_id = \" \"\n",
                "blank edition id",
            ),
            (
                "[mmdb.update]\ncustom_url = \"ftp://mirror.example.com/db.mmdb\"\n",
                "unsupported custom_url scheme",
            ),
            (
                "[mmdb.update]\ncustom_url = \"https://\"\n",
                "missing custom_url host",
            ),
            (
                "[mmdb.update]\ncustom_url = \"https://:8080/db.mmdb\"\n",
                "empty custom_url host with port",
            ),
            (
                "[mmdb.update]\ncustom_url = \"https://mirror.example.com:99999/db.mmdb\"\n",
                "out-of-range custom_url port",
            ),
            (
                "[mmdb.update]\ncustom_url = \"https://[::1/db.mmdb\"\n",
                "malformed ipv6 custom_url host",
            ),
            (
                "[mmdb.update]\ncustom_url = \"https://example.com/a b.mmdb\"\n",
                "whitespace in custom_url",
            ),
            ("[logging]\nlevel = \"\"\n", "empty log level"),
            ("[logging]\nlevel = \"verbose\"\n", "unknown log level"),
            (
                "[logging]\nlevel = \"info,rugeo=verbose\"\n",
                "invalid target log level",
            ),
            ("[logging]\nformat = \"xml\"\n", "unknown log format"),
        ];

        for (toml_str, label) in invalid_cases {
            let err = Config::from_toml_str(toml_str)
                .expect_err(&format!("expected validation failure for {label}"));
            assert!(
                matches!(err, AppError::Config(_)),
                "case '{label}' returned unexpected error: {err:?}"
            );
        }
    }

    #[test]
    fn resolves_config_path_priority() {
        let env_path = OsStr::new("/etc/rugeo/env.toml");

        // CLI --config beats env and default.
        let p = resolve_config_path(["--config", "/tmp/cli.toml"], Some(env_path))
            .expect("resolve --config");
        assert_eq!(p, PathBuf::from("/tmp/cli.toml"));

        // CLI --config=<path> beats env.
        let p = resolve_config_path(["--config=/tmp/eq.toml"], Some(env_path))
            .expect("resolve --config=");
        assert_eq!(p, PathBuf::from("/tmp/eq.toml"));

        // CLI -c and -c= beat env.
        let p = resolve_config_path(["-c", "/tmp/short.toml"], Some(env_path)).expect("resolve -c");
        assert_eq!(p, PathBuf::from("/tmp/short.toml"));
        let p =
            resolve_config_path(["-c=/tmp/short-eq.toml"], Some(env_path)).expect("resolve -c=");
        assert_eq!(p, PathBuf::from("/tmp/short-eq.toml"));

        // Env beats default when CLI flag is absent.
        let p = resolve_config_path::<[&str; 0], &str>([], Some(env_path)).expect("resolve env");
        assert_eq!(p, PathBuf::from("/etc/rugeo/env.toml"));

        // Blank env falls back to default config.toml.
        let p = resolve_config_path::<[&str; 0], &str>([], Some(OsStr::new("   ")))
            .expect("resolve blank env");
        assert_eq!(p, PathBuf::from(DEFAULT_CONFIG_PATH));

        // Neither CLI nor env resolves to default config.toml.
        let p = resolve_config_path::<[&str; 0], &str>([], None).expect("resolve default");
        assert_eq!(p, PathBuf::from(DEFAULT_CONFIG_PATH));

        // Missing or empty CLI flag value returns an error.
        assert!(resolve_config_path(["--config"], Some(env_path)).is_err());
        assert!(resolve_config_path(["-c"], Some(env_path)).is_err());
        assert!(resolve_config_path(["--config="], Some(env_path)).is_err());
        assert!(resolve_config_path(["-c="], Some(env_path)).is_err());
        assert!(resolve_config_path(["--config", "  "], Some(env_path)).is_err());
    }

    #[test]
    fn load_with_reads_selected_file_and_errors_when_missing() {
        let cli_file = TempConfigFile::new("[server]\nport = 8181\n");
        let env_file = TempConfigFile::new("[server]\nport = 8282\n");

        let from_cli = Config::load_with(
            [OsStr::new("-c"), cli_file.path().as_os_str()],
            Some(env_file.path().as_os_str()),
        )
        .expect("load from CLI path");
        assert_eq!(from_cli.server.port, 8181);

        let from_env = Config::load_with::<[&str; 0], &str>([], Some(env_file.path().as_os_str()))
            .expect("load from env path");
        assert_eq!(from_env.server.port, 8282);

        let missing = Config::from_file(env::temp_dir().join("rugeo-nonexistent-config-file.toml"))
            .expect_err("missing file must error");
        assert!(matches!(missing, AppError::Config(_)));
    }

    #[test]
    fn debug_output_redacts_secrets_and_url_credentials() {
        let cfg = Config::from_toml_str(
            r#"
[server]
host = "127.0.0.1"
port = 8080

[mmdb.update]
enabled = true
maxmind_account_id = "acct-987654"
maxmind_license_key = "super-secret-license-token"
custom_url = "https://alice:topsecret@mirror.example.com:8443/GeoLite2-City.tar.gz?token=querysecret"
"#,
        )
        .expect("parse config with secrets");

        let debug = format!("{cfg:?}");
        assert!(!debug.contains("acct-987654"), "account_id leaked: {debug}");
        assert!(
            !debug.contains("super-secret-license-token"),
            "license_key leaked: {debug}"
        );
        assert!(!debug.contains("alice"), "url username leaked: {debug}");
        assert!(!debug.contains("topsecret"), "url password leaked: {debug}");
        assert!(
            !debug.contains("querysecret"),
            "url query token leaked: {debug}"
        );
        assert!(
            debug.contains(REDACTED),
            "expected redaction marker: {debug}"
        );
        assert!(
            debug.contains(
                "https://[REDACTED]@mirror.example.com:8443/GeoLite2-City.tar.gz?[REDACTED]"
            ),
            "expected redacted custom_url: {debug}"
        );
        assert!(
            debug.contains("127.0.0.1"),
            "non-secret host missing: {debug}"
        );
    }
}
