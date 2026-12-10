//! Lock-free MMDB storage, health metadata snapshots, and GeoIP2/GeoLite2 City IP lookups.

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use arc_swap::ArcSwap;
use jiff::Timestamp;
use jiff::fmt::temporal::DateTimePrinter;
use maxminddb::{MaxMindDbError, Reader, WithinOptions, geoip2};
use serde::{Deserialize, Serialize};

use crate::config::{MmdbConfig, UpdateMode};
use crate::error::{AppError, AppResult};
use crate::updater::MmdbUpdater;

const DATA_SECTION_SEPARATOR_SIZE: usize = 16;
const MAX_VALIDATION_SAMPLE_NETWORKS: usize = 256;

/// Geolocation fields extracted from a GeoLite2-City / GeoIP2-City MMDB record.
#[derive(Debug, Clone, PartialEq)]
pub struct MmdbLookup {
    /// Two-letter ISO 3166-1 alpha-2 country code (`country.iso_code`).
    pub country_code: Option<String>,
    /// English country name (`country.names["en"]`).
    pub country_name_en: Option<String>,
    /// Simplified Chinese country name (`country.names["zh-CN"]`).
    pub country_name_zh: Option<String>,
    /// IANA time zone identifier (`location.time_zone`).
    pub time_zone: Option<String>,
    /// Geographic coordinates as `(latitude, longitude)` when both values are present and valid.
    pub coordinates: Option<(f64, f64)>,
}

impl MmdbLookup {
    /// Returns latitude when coordinates are available.
    #[must_use]
    pub fn latitude(&self) -> Option<f64> {
        self.coordinates.map(|(lat, _)| lat)
    }

    /// Returns longitude when coordinates are available.
    #[must_use]
    pub fn longitude(&self) -> Option<f64> {
        self.coordinates.map(|(_, lon)| lon)
    }
}

/// Health and lifecycle metadata snapshot for the active MMDB store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MmdbHealthInfo {
    /// Whether a validated MMDB reader is currently loaded.
    pub loaded: bool,
    /// Database type reported in MMDB metadata (for example, `"GeoLite2-City"`).
    pub database_type: Option<String>,
    /// Database build timestamp derived from MMDB `build_epoch`.
    pub build_time: Option<Timestamp>,
    /// Timestamp when the currently active MMDB snapshot was loaded into memory.
    pub loaded_at: Option<Timestamp>,
    /// Effective MMDB update mode derived from configuration.
    pub update_mode: UpdateMode,
    /// Timestamp of the most recent remote update attempt.
    pub last_attempt_at: Option<Timestamp>,
    /// Timestamp of the most recent successful remote update.
    pub last_success_at: Option<Timestamp>,
    /// Redacted error message from the most recent failed update attempt, cleared on success.
    pub last_error: Option<String>,
}

impl MmdbHealthInfo {
    /// Formats the most recent database timestamp as RFC 3339 UTC for health responses.
    ///
    /// Prefers `last_success_at`, falling back to `loaded_at` and then `build_time`.
    #[must_use]
    pub fn mmdb_updated_at_rfc3339(&self) -> Option<String> {
        self.last_success_at
            .or(self.loaded_at)
            .or(self.build_time)
            .map(format_rfc3339_secs)
    }

    fn unloaded(update_mode: UpdateMode) -> Self {
        Self {
            loaded: false,
            database_type: None,
            build_time: None,
            loaded_at: None,
            update_mode,
            last_attempt_at: None,
            last_success_at: None,
            last_error: None,
        }
    }
}

/// Immutable point-in-time snapshot combining an optional MMDB reader and health metadata.
#[derive(Debug)]
pub struct MmdbSnapshot {
    reader: Option<Arc<Reader<Vec<u8>>>>,
    health: MmdbHealthInfo,
}

impl MmdbSnapshot {
    fn unloaded(update_mode: UpdateMode) -> Self {
        Self {
            reader: None,
            health: MmdbHealthInfo::unloaded(update_mode),
        }
    }

    /// Returns `true` when an MMDB reader is present in this snapshot.
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.reader.is_some()
    }

    /// Returns the health metadata associated with this snapshot.
    #[must_use]
    pub fn health(&self) -> &MmdbHealthInfo {
        &self.health
    }

    /// Returns a shared reference to the underlying MMDB reader, if loaded.
    #[must_use]
    pub fn reader(&self) -> Option<&Reader<Vec<u8>>> {
        self.reader.as_deref()
    }
}

/// Thread-safe, lock-free MMDB store supporting hot swaps via `ArcSwap<MmdbSnapshot>`.
#[derive(Debug, Clone)]
pub struct MmdbStore {
    snapshot: Arc<ArcSwap<MmdbSnapshot>>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<MmdbLookup>();
    assert_send_sync::<MmdbHealthInfo>();
    assert_send_sync::<MmdbSnapshot>();
    assert_send_sync::<MmdbStore>();
};

impl MmdbStore {
    /// Creates an empty, unloaded store configured with the given [`UpdateMode`].
    #[must_use]
    pub fn new(update_mode: UpdateMode) -> Self {
        Self {
            snapshot: Arc::new(ArcSwap::from_pointee(MmdbSnapshot::unloaded(update_mode))),
        }
    }

    /// Validates raw MMDB bytes in memory and creates a loaded [`MmdbStore`].
    ///
    /// # Errors
    /// Returns [`AppError::Mmdb`] if the payload is empty, malformed, or fails structural checks.
    pub fn from_bytes(bytes: Vec<u8>, update_mode: UpdateMode) -> AppResult<Self> {
        let reader = load_validated_reader(bytes)?;
        let store = Self::new(update_mode);
        store.install_local_reader(reader, Timestamp::now());
        Ok(store)
    }

    /// Reads and validates a local MMDB file from disk and creates a loaded [`MmdbStore`].
    ///
    /// # Errors
    /// Returns [`AppError::Mmdb`] if the file cannot be read or is not a valid MMDB database.
    pub fn from_file(path: impl AsRef<Path>, update_mode: UpdateMode) -> AppResult<Self> {
        let path = path.as_ref();
        let bytes = fs::read(path).map_err(|err| {
            AppError::Mmdb(format!(
                "failed to read mmdb file '{}': {err}",
                path.display()
            ))
        })?;
        Self::from_bytes(bytes, update_mode)
    }

    /// Initializes the store at service startup according to `[mmdb]` configuration.
    ///
    /// Prefers loading the local file at `config.path`. When the local file is missing or
    /// corrupted:
    /// - In [`UpdateMode::StaticLocal`], returns an error so startup exits cleanly.
    /// - In [`UpdateMode::MaxmindOfficial`] or [`UpdateMode::CustomUrl`], performs an initial
    ///   remote download, validates in memory, atomically persists to disk, and activates it.
    ///
    /// # Errors
    /// Returns [`AppError::Config`] if `config` is invalid, or [`AppError::Mmdb`] if neither
    /// local loading nor the initial remote download produces a valid MMDB database.
    pub async fn initialize_from_config(config: &MmdbConfig) -> AppResult<Self> {
        config.validate()?;

        if config.is_update_degraded() {
            tracing::warn!(
                path = %config.path.display(),
                "已开启 MMDB 自动更新但未配置 MaxMind 凭证或自定义下载地址，已自动降级为 static_local 静态模式"
            );
        }

        let update_mode = config.update_mode();
        if let Some(store) = try_load_local_store(config, update_mode).await? {
            return Ok(store);
        }

        let updater = MmdbUpdater::new(config.update.timeout())?;
        Self::initialize_from_remote(config, &updater).await
    }

    #[cfg(test)]
    pub(crate) async fn initialize_from_config_with_updater(
        config: &MmdbConfig,
        updater: &MmdbUpdater,
    ) -> AppResult<Self> {
        config.validate()?;

        let update_mode = config.update_mode();
        if let Some(store) = try_load_local_store(config, update_mode).await? {
            return Ok(store);
        }

        Self::initialize_from_remote(config, updater).await
    }

    async fn initialize_from_remote(config: &MmdbConfig, updater: &MmdbUpdater) -> AppResult<Self> {
        let update_mode = config.update_mode();
        tracing::info!(
            path = %config.path.display(),
            %update_mode,
            "开始执行首次 MMDB 远程下载"
        );
        let store = Self::new(update_mode);
        updater.update_once(&store, config).await.map_err(|err| {
            let detail = match err {
                AppError::Mmdb(msg) => msg,
                other => other.to_string(),
            };
            tracing::error!(
                path = %config.path.display(),
                %update_mode,
                error = %detail,
                "首次 MMDB 远程下载失败"
            );
            AppError::Mmdb(format!(
                "initial mmdb download failed for '{}': {detail}",
                config.path.display()
            ))
        })?;
        let health = store.health_info();
        let build_time = format_optional_time(health.build_time);
        tracing::info!(
            path = %config.path.display(),
            %update_mode,
            database_type = health.database_type.as_deref().unwrap_or("unknown"),
            build_time = build_time.as_deref().unwrap_or("unknown"),
            "首次 MMDB 远程下载并加载完成"
        );
        Ok(store)
    }

    /// Looks up geolocation metadata for `ip` using the currently active MMDB snapshot.
    ///
    /// Returns `Ok(None)` when the IP address has no matching record in the database.
    ///
    /// # Errors
    /// Returns [`AppError::ServiceUnavailable`] if no database is loaded yet, or
    /// [`AppError::Mmdb`] if decoding the MMDB record fails.
    pub fn lookup_ip(&self, ip: IpAddr) -> AppResult<Option<MmdbLookup>> {
        let snapshot = self.snapshot.load();
        let Some(reader) = snapshot.reader() else {
            return Err(AppError::ServiceUnavailable(
                "mmdb database is not loaded".to_owned(),
            ));
        };

        let lookup = match reader.lookup(ip) {
            Ok(result) => result,
            // Treat IPv6 lookups in an IPv4-only database as a normal miss.
            Err(MaxMindDbError::InvalidInput { .. }) => {
                tracing::debug!(%ip, "当前 MMDB 仅支持 IPv4，跳过 IPv6 查询并返回未命中");
                return Ok(None);
            }
            Err(err) => {
                tracing::error!(%ip, error = %err, "MMDB 查询 IP 失败");
                return Err(AppError::Mmdb(format!("failed to look up ip {ip}: {err}")));
            }
        };

        let Some(city) = lookup.decode::<geoip2::City<'_>>().map_err(|err| {
            tracing::error!(%ip, error = %err, "MMDB 解码 IP 记录失败");
            AppError::Mmdb(format!("failed to decode mmdb record for {ip}: {err}"))
        })?
        else {
            return Ok(None);
        };

        let coordinates = match (city.location.latitude, city.location.longitude) {
            (Some(lat), Some(lon))
                if lat.is_finite()
                    && lon.is_finite()
                    && (-90.0..=90.0).contains(&lat)
                    && (-180.0..=180.0).contains(&lon) =>
            {
                Some((lat, lon))
            }
            _ => None,
        };

        Ok(Some(MmdbLookup {
            country_code: non_empty_owned(city.country.iso_code),
            country_name_en: non_empty_owned(city.country.names.english),
            country_name_zh: non_empty_owned(city.country.names.simplified_chinese),
            time_zone: non_empty_owned(city.location.time_zone),
            coordinates,
        }))
    }

    /// Returns a cloned snapshot of current MMDB health and update lifecycle metadata.
    #[must_use]
    pub fn health_info(&self) -> MmdbHealthInfo {
        self.snapshot.load().health.clone()
    }

    /// Returns a shared handle to the current immutable [`MmdbSnapshot`].
    #[must_use]
    pub fn snapshot(&self) -> Arc<MmdbSnapshot> {
        self.snapshot.load_full()
    }

    /// Validates new MMDB bytes in memory and atomically hot-swaps the active reader.
    ///
    /// On validation failure, the previously loaded snapshot remains untouched.
    ///
    /// # Errors
    /// Returns [`AppError::Mmdb`] if the payload fails MMDB validation.
    pub fn reload_from_bytes(&self, bytes: Vec<u8>) -> AppResult<()> {
        let size_bytes = bytes.len();
        let reader = load_validated_reader(bytes)?;
        self.install_local_reader(reader, Timestamp::now());
        let health = self.health_info();
        let build_time = format_optional_time(health.build_time);
        tracing::info!(
            database_type = health.database_type.as_deref().unwrap_or("unknown"),
            build_time = build_time.as_deref().unwrap_or("unknown"),
            size_bytes,
            "MMDB 数据库已完成内存热切换"
        );
        Ok(())
    }

    /// Reads, validates, and atomically hot-swaps the active reader from a local file.
    ///
    /// On read or validation failure, the previously loaded snapshot remains untouched.
    ///
    /// # Errors
    /// Returns [`AppError::Mmdb`] if reading or validating the file fails.
    pub fn reload_from_file(&self, path: impl AsRef<Path>) -> AppResult<()> {
        let path = path.as_ref();
        let bytes = fs::read(path).map_err(|err| {
            AppError::Mmdb(format!(
                "failed to read mmdb file '{}': {err}",
                path.display()
            ))
        })?;
        self.reload_from_bytes(bytes)
    }

    fn install_local_reader(&self, reader: Reader<Vec<u8>>, loaded_at: Timestamp) {
        let database_type = reader.metadata().database_type.clone();
        let build_time = build_time_from_epoch(reader.metadata().build_epoch);
        let reader = Arc::new(reader);

        self.snapshot.rcu(|current| MmdbSnapshot {
            reader: Some(Arc::clone(&reader)),
            health: MmdbHealthInfo {
                loaded: true,
                database_type: Some(database_type.clone()),
                build_time,
                loaded_at: Some(loaded_at),
                update_mode: current.health.update_mode,
                last_attempt_at: current.health.last_attempt_at,
                last_success_at: current.health.last_success_at,
                last_error: None,
            },
        });
    }

    pub(crate) fn swap_validated_reader(
        &self,
        reader: Reader<Vec<u8>>,
        attempted_at: Timestamp,
        succeeded_at: Timestamp,
    ) {
        let database_type = reader.metadata().database_type.clone();
        let build_time = build_time_from_epoch(reader.metadata().build_epoch);
        let reader = Arc::new(reader);

        self.snapshot.rcu(|current| MmdbSnapshot {
            reader: Some(Arc::clone(&reader)),
            health: MmdbHealthInfo {
                loaded: true,
                database_type: Some(database_type.clone()),
                build_time,
                loaded_at: Some(succeeded_at),
                update_mode: current.health.update_mode,
                last_attempt_at: Some(attempted_at),
                last_success_at: Some(succeeded_at),
                last_error: None,
            },
        });
    }

    pub(crate) fn record_update_failure(&self, attempted_at: Timestamp, error_message: String) {
        self.snapshot.rcu(|current| {
            let mut health = current.health.clone();
            health.last_attempt_at = Some(attempted_at);
            health.last_error = Some(error_message.clone());
            MmdbSnapshot {
                reader: current.reader.clone(),
                health,
            }
        });
    }
}

async fn try_load_local_store(
    config: &MmdbConfig,
    update_mode: UpdateMode,
) -> AppResult<Option<MmdbStore>> {
    let started = Instant::now();
    tracing::info!(
        path = %config.path.display(),
        %update_mode,
        "开始加载本地 MMDB 数据库"
    );

    match tokio::fs::read(&config.path).await {
        Ok(bytes) => {
            let size_bytes = bytes.len();
            let reader_result = tokio::task::spawn_blocking(move || load_validated_reader(bytes))
                .await
                .map_err(|err| AppError::Internal(format!("mmdb load task failed: {err}")))?;

            match reader_result {
                Ok(reader) => {
                    let store = MmdbStore::new(update_mode);
                    store.install_local_reader(reader, Timestamp::now());
                    let health = store.health_info();
                    let build_time = format_optional_time(health.build_time);
                    tracing::info!(
                        path = %config.path.display(),
                        database_type = health.database_type.as_deref().unwrap_or("unknown"),
                        build_time = build_time.as_deref().unwrap_or("unknown"),
                        size_bytes,
                        elapsed_ms = started.elapsed().as_millis(),
                        update_mode = %health.update_mode,
                        "本地 MMDB 数据库加载成功"
                    );
                    Ok(Some(store))
                }
                Err(err) => {
                    if update_mode == UpdateMode::StaticLocal {
                        tracing::error!(
                            path = %config.path.display(),
                            error = %err,
                            "本地 MMDB 数据库校验失败且远程更新已禁用"
                        );
                        return Err(AppError::Mmdb(format!(
                            "local mmdb '{}' is invalid and remote updates are disabled: {err}",
                            config.path.display()
                        )));
                    }
                    tracing::warn!(
                        path = %config.path.display(),
                        %update_mode,
                        error = %err,
                        "本地 MMDB 数据库校验失败，将尝试执行首次远程下载"
                    );
                    Ok(None)
                }
            }
        }
        Err(io_err) if io_err.kind() == ErrorKind::NotFound => {
            if update_mode == UpdateMode::StaticLocal {
                tracing::error!(
                    path = %config.path.display(),
                    "本地 MMDB 文件不存在且远程更新已禁用"
                );
                return Err(AppError::Mmdb(format!(
                    "local mmdb '{}' does not exist and remote updates are disabled",
                    config.path.display()
                )));
            }
            tracing::info!(
                path = %config.path.display(),
                %update_mode,
                "本地 MMDB 文件不存在，将尝试执行首次远程下载"
            );
            Ok(None)
        }
        Err(io_err) => {
            if update_mode == UpdateMode::StaticLocal {
                tracing::error!(
                    path = %config.path.display(),
                    error = %io_err,
                    "静态模式下读取本地 MMDB 文件失败"
                );
                return Err(AppError::Mmdb(format!(
                    "failed to read local mmdb '{}' in static_local mode: {io_err}",
                    config.path.display()
                )));
            }
            tracing::warn!(
                path = %config.path.display(),
                %update_mode,
                error = %io_err,
                "读取本地 MMDB 文件失败，将尝试执行首次远程下载"
            );
            Ok(None)
        }
    }
}

/// Validates MMDB bytes in memory without taking ownership of the buffer.
pub(crate) fn validate_mmdb_slice(bytes: &[u8]) -> AppResult<()> {
    if bytes.is_empty() {
        return Err(AppError::Mmdb("mmdb payload is empty".to_owned()));
    }

    let reader = Reader::from_source(bytes)
        .map_err(|err| AppError::Mmdb(format!("invalid mmdb database: {err}")))?;
    let meta = reader.metadata();
    if meta.database_type.trim().is_empty() {
        return Err(AppError::Mmdb(
            "invalid mmdb metadata: database_type is empty".to_owned(),
        ));
    }

    let sep_start = (meta.node_count as usize)
        .checked_mul(usize::from(meta.record_size) / 4)
        .ok_or_else(|| {
            AppError::Mmdb("invalid mmdb metadata: search tree size overflow".to_owned())
        })?;
    let sep_end = sep_start
        .checked_add(DATA_SECTION_SEPARATOR_SIZE)
        .ok_or_else(|| {
            AppError::Mmdb("invalid mmdb metadata: separator offset overflow".to_owned())
        })?;
    let separator = bytes.get(sep_start..sep_end).ok_or_else(|| {
        AppError::Mmdb("invalid mmdb database: truncated data section separator".to_owned())
    })?;
    if separator.iter().any(|&b| b != 0) {
        return Err(AppError::Mmdb(
            "invalid mmdb database: non-zero byte in data section separator".to_owned(),
        ));
    }

    validate_reader_records(&reader)?;
    tracing::debug!(
        size_bytes = bytes.len(),
        database_type = %meta.database_type,
        node_count = meta.node_count,
        ip_version = meta.ip_version,
        "MMDB 内存结构与抽样校验通过"
    );
    Ok(())
}

/// Validates MMDB bytes in memory and constructs an owning [`Reader<Vec<u8>>`].
pub(crate) fn load_validated_reader(bytes: Vec<u8>) -> AppResult<Reader<Vec<u8>>> {
    validate_mmdb_slice(&bytes)?;
    Reader::from_source(bytes)
        .map_err(|err| AppError::Mmdb(format!("invalid mmdb database: {err}")))
}

fn validate_reader_records<S: AsRef<[u8]>>(reader: &Reader<S>) -> AppResult<()> {
    let networks = reader
        .networks(WithinOptions::default())
        .map_err(|err| AppError::Mmdb(format!("mmdb validation failed to scan tree: {err}")))?;

    let mut seen_offsets = HashSet::new();
    for entry in networks.take(MAX_VALIDATION_SAMPLE_NETWORKS) {
        let lookup = entry.map_err(|err| {
            AppError::Mmdb(format!("mmdb validation encountered corrupt entry: {err}"))
        })?;
        if let Some(offset) = lookup.offset()
            && seen_offsets.insert(offset)
        {
            let _ = lookup.decode::<geoip2::City<'_>>().map_err(|err| {
                AppError::Mmdb(format!(
                    "mmdb validation failed to decode record at offset {offset}: {err}"
                ))
            })?;
        }
    }

    let mut probe_ips = vec![
        IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
    ];
    if reader.metadata().ip_version == 6 {
        probe_ips.push(IpAddr::V6(Ipv6Addr::new(
            0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888,
        )));
    }

    for ip in probe_ips {
        let lookup = reader.lookup(ip).map_err(|err| {
            AppError::Mmdb(format!("mmdb validation lookup failed for {ip}: {err}"))
        })?;
        let _ = lookup.decode::<geoip2::City<'_>>().map_err(|err| {
            AppError::Mmdb(format!("mmdb validation decode failed for {ip}: {err}"))
        })?;
    }

    Ok(())
}

fn non_empty_owned(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn build_time_from_epoch(build_epoch: u64) -> Option<Timestamp> {
    i64::try_from(build_epoch)
        .ok()
        .and_then(|secs| Timestamp::from_second(secs).ok())
}

pub(crate) fn format_rfc3339_secs(ts: Timestamp) -> String {
    static PRINTER: DateTimePrinter = DateTimePrinter::new().precision(Some(0));
    PRINTER.timestamp_to_string(&ts)
}

fn format_optional_time(ts: Option<Timestamp>) -> Option<String> {
    ts.map(format_rfc3339_secs)
}

#[cfg(test)]
pub(crate) mod test_mmdb {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::DATA_SECTION_SEPARATOR_SIZE;

    const METADATA_START_MARKER: &[u8] = b"\xab\xcd\xefMaxMind.com";
    const TYPE_STRING: u8 = 2;
    const TYPE_DOUBLE: u8 = 3;
    const TYPE_UINT16: u8 = 5;
    const TYPE_UINT32: u8 = 6;
    const TYPE_MAP: u8 = 7;
    const TYPE_UINT64: u8 = 9;
    const TYPE_ARRAY: u8 = 11;

    #[derive(Debug, Clone, Default)]
    pub(crate) struct TestCityRecord {
        pub country_code: Option<&'static str>,
        pub country_name_en: Option<&'static str>,
        pub country_name_zh: Option<&'static str>,
        pub time_zone: Option<&'static str>,
        pub latitude: Option<f64>,
        pub longitude: Option<f64>,
    }

    #[derive(Clone, Copy, Debug)]
    enum TrieChild {
        Empty,
        Node(usize),
        Data(usize),
    }

    #[derive(Debug, Clone)]
    enum Value<'a> {
        Str(&'a str),
        Double(f64),
        Uint16(u16),
        Uint32(u32),
        Uint64(u64),
        Array(Vec<Value<'a>>),
        Map(Vec<(&'a str, Value<'a>)>),
    }

    /// Lightweight in-memory MMDB v2 builder for GeoIP2/GeoLite2 City unit tests.
    pub(crate) struct TestMmdbBuilder {
        database_type: String,
        build_epoch: u64,
        ip_version: u16,
        nodes: Vec<[TrieChild; 2]>,
        data_section: Vec<u8>,
    }

    impl TestMmdbBuilder {
        pub(crate) fn new(database_type: impl Into<String>, build_epoch: u64) -> Self {
            Self::with_ip_version(database_type, build_epoch, 6)
        }

        pub(crate) fn new_ipv4_only(database_type: impl Into<String>, build_epoch: u64) -> Self {
            Self::with_ip_version(database_type, build_epoch, 4)
        }

        fn with_ip_version(
            database_type: impl Into<String>,
            build_epoch: u64,
            ip_version: u16,
        ) -> Self {
            assert!(ip_version == 4 || ip_version == 6);
            Self {
                database_type: database_type.into(),
                build_epoch,
                ip_version,
                nodes: vec![[TrieChild::Empty, TrieChild::Empty]],
                data_section: Vec::new(),
            }
        }

        pub(crate) fn insert_ipv4(
            mut self,
            ip: Ipv4Addr,
            prefix_len: u8,
            record: TestCityRecord,
        ) -> Self {
            assert!(prefix_len > 0 && prefix_len <= 32);
            let offset = self.append_city_record(&record);
            let raw = u128::from(u32::from(ip));
            if self.ip_version == 6 {
                insert_prefix(&mut self.nodes, raw, 96 + prefix_len, offset);
            } else {
                insert_prefix(&mut self.nodes, raw << 96, prefix_len, offset);
            }
            self
        }

        pub(crate) fn insert_ipv6(
            mut self,
            ip: Ipv6Addr,
            prefix_len: u8,
            record: TestCityRecord,
        ) -> Self {
            assert_eq!(self.ip_version, 6, "cannot insert ipv6 into ipv4-only db");
            assert!(prefix_len > 0 && prefix_len <= 128);
            let offset = self.append_city_record(&record);
            insert_prefix(&mut self.nodes, u128::from(ip), prefix_len, offset);
            self
        }

        fn append_city_record(&mut self, record: &TestCityRecord) -> usize {
            let offset = self.data_section.len();
            let mut root = Vec::new();

            let mut country_fields = Vec::new();
            if let Some(code) = record.country_code {
                country_fields.push(("iso_code", Value::Str(code)));
            }
            let mut names_fields = Vec::new();
            if let Some(en) = record.country_name_en {
                names_fields.push(("en", Value::Str(en)));
            }
            if let Some(zh) = record.country_name_zh {
                names_fields.push(("zh-CN", Value::Str(zh)));
            }
            if !names_fields.is_empty() {
                country_fields.push(("names", Value::Map(names_fields)));
            }
            if !country_fields.is_empty() {
                root.push(("country", Value::Map(country_fields)));
            }

            let mut location_fields = Vec::new();
            if let Some(lat) = record.latitude {
                location_fields.push(("latitude", Value::Double(lat)));
            }
            if let Some(lon) = record.longitude {
                location_fields.push(("longitude", Value::Double(lon)));
            }
            if let Some(tz) = record.time_zone {
                location_fields.push(("time_zone", Value::Str(tz)));
            }
            if !location_fields.is_empty() {
                root.push(("location", Value::Map(location_fields)));
            }

            encode_value(&mut self.data_section, &Value::Map(root));
            offset
        }

        pub(crate) fn build(self) -> Vec<u8> {
            let node_count = self.nodes.len();
            let encode_child = |child: TrieChild| -> u32 {
                match child {
                    TrieChild::Empty => node_count as u32,
                    TrieChild::Node(idx) => idx as u32,
                    TrieChild::Data(offset) => {
                        (node_count + DATA_SECTION_SEPARATOR_SIZE + offset) as u32
                    }
                }
            };

            let mut out = Vec::new();
            for [left, right] in &self.nodes {
                let l = encode_child(*left).to_be_bytes();
                let r = encode_child(*right).to_be_bytes();
                out.extend_from_slice(&l[1..4]);
                out.extend_from_slice(&r[1..4]);
            }

            out.extend_from_slice(&[0u8; DATA_SECTION_SEPARATOR_SIZE]);
            out.extend_from_slice(&self.data_section);
            out.extend_from_slice(METADATA_START_MARKER);

            let metadata = Value::Map(vec![
                ("binary_format_major_version", Value::Uint16(2)),
                ("binary_format_minor_version", Value::Uint16(0)),
                ("build_epoch", Value::Uint64(self.build_epoch)),
                ("database_type", Value::Str(&self.database_type)),
                (
                    "description",
                    Value::Map(vec![("en", Value::Str("rugeo unit test MMDB"))]),
                ),
                ("ip_version", Value::Uint16(self.ip_version)),
                (
                    "languages",
                    Value::Array(vec![Value::Str("en"), Value::Str("zh-CN")]),
                ),
                ("node_count", Value::Uint32(node_count as u32)),
                ("record_size", Value::Uint16(24)),
            ]);
            encode_value(&mut out, &metadata);
            out
        }
    }

    fn insert_prefix(
        nodes: &mut Vec<[TrieChild; 2]>,
        bits: u128,
        prefix_len: u8,
        data_offset: usize,
    ) {
        let mut node_idx = 0usize;
        for depth in 0..usize::from(prefix_len) {
            let bit = ((bits >> (127 - depth)) & 1) as usize;
            if depth + 1 == usize::from(prefix_len) {
                nodes[node_idx][bit] = TrieChild::Data(data_offset);
            } else {
                match nodes[node_idx][bit] {
                    TrieChild::Node(next) => node_idx = next,
                    TrieChild::Empty => {
                        let next = nodes.len();
                        nodes.push([TrieChild::Empty, TrieChild::Empty]);
                        nodes[node_idx][bit] = TrieChild::Node(next);
                        node_idx = next;
                    }
                    TrieChild::Data(existing) => {
                        let next = nodes.len();
                        nodes.push([TrieChild::Data(existing), TrieChild::Data(existing)]);
                        nodes[node_idx][bit] = TrieChild::Node(next);
                        node_idx = next;
                    }
                }
            }
        }
    }

    fn encode_control(out: &mut Vec<u8>, type_num: u8, size: usize) {
        let size_bits = if size < 29 {
            size as u8
        } else if size < 285 {
            29
        } else if size < 65_821 {
            30
        } else {
            31
        };

        if type_num >= 8 {
            out.push(size_bits);
            out.push(type_num - TYPE_MAP);
        } else {
            out.push((type_num << 5) | size_bits);
        }

        if (29..285).contains(&size) {
            out.push((size - 29) as u8);
        } else if (285..65_821).contains(&size) {
            let rem = (size - 285) as u16;
            out.extend_from_slice(&rem.to_be_bytes());
        } else if size >= 65_821 {
            let rem = (size - 65_821) as u32;
            out.extend_from_slice(&rem.to_be_bytes()[1..4]);
        }
    }

    fn encode_uint(out: &mut Vec<u8>, type_num: u8, be_bytes: &[u8]) {
        let first_non_zero = be_bytes
            .iter()
            .position(|&b| b != 0)
            .unwrap_or(be_bytes.len());
        let trimmed = &be_bytes[first_non_zero..];
        encode_control(out, type_num, trimmed.len());
        out.extend_from_slice(trimmed);
    }

    fn encode_value(out: &mut Vec<u8>, value: &Value<'_>) {
        match value {
            Value::Str(s) => {
                encode_control(out, TYPE_STRING, s.len());
                out.extend_from_slice(s.as_bytes());
            }
            Value::Double(v) => {
                encode_control(out, TYPE_DOUBLE, 8);
                out.extend_from_slice(&v.to_be_bytes());
            }
            Value::Uint16(v) => encode_uint(out, TYPE_UINT16, &v.to_be_bytes()),
            Value::Uint32(v) => encode_uint(out, TYPE_UINT32, &v.to_be_bytes()),
            Value::Uint64(v) => encode_uint(out, TYPE_UINT64, &v.to_be_bytes()),
            Value::Array(items) => {
                encode_control(out, TYPE_ARRAY, items.len());
                for item in items {
                    encode_value(out, item);
                }
            }
            Value::Map(entries) => {
                encode_control(out, TYPE_MAP, entries.len());
                for (k, v) in entries {
                    encode_control(out, TYPE_STRING, k.len());
                    out.extend_from_slice(k.as_bytes());
                    encode_value(out, v);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::test_mmdb::{TestCityRecord, TestMmdbBuilder};
    use super::*;

    static TEST_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let seq = TEST_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("rugeo-{prefix}-{}-{seq}", std::process::id()));
            fs::create_dir_all(&path).expect("create test temp dir");
            Self { path }
        }

        fn file(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_v1_bytes() -> Vec<u8> {
        TestMmdbBuilder::new("GeoLite2-City", 1_700_000_000)
            .insert_ipv4(
                Ipv4Addr::new(8, 8, 8, 8),
                32,
                TestCityRecord {
                    country_code: Some("US"),
                    country_name_en: Some("United States"),
                    country_name_zh: Some("美国"),
                    time_zone: Some("America/Chicago"),
                    latitude: Some(37.751),
                    longitude: Some(-97.822),
                },
            )
            .insert_ipv6(
                "2400:3200::1".parse::<Ipv6Addr>().expect("valid ipv6"),
                128,
                TestCityRecord {
                    country_code: Some("CN"),
                    country_name_en: Some("China"),
                    country_name_zh: Some("中国"),
                    time_zone: None,
                    latitude: Some(30.2936),
                    longitude: Some(120.1614),
                },
            )
            .insert_ipv4(
                Ipv4Addr::new(198, 51, 100, 10),
                32,
                TestCityRecord {
                    country_code: Some("JP"),
                    country_name_en: Some("Japan"),
                    country_name_zh: None,
                    time_zone: None,
                    latitude: None,
                    longitude: None,
                },
            )
            .build()
    }

    fn sample_v2_bytes() -> Vec<u8> {
        TestMmdbBuilder::new("GeoIP2-City", 1_710_000_000)
            .insert_ipv4(
                Ipv4Addr::new(8, 8, 8, 8),
                32,
                TestCityRecord {
                    country_code: Some("DE"),
                    country_name_en: Some("Germany"),
                    country_name_zh: Some("德国"),
                    time_zone: Some("Europe/Berlin"),
                    latitude: Some(50.1109),
                    longitude: Some(8.6821),
                },
            )
            .insert_ipv4(
                Ipv4Addr::new(1, 1, 1, 1),
                32,
                TestCityRecord {
                    country_code: Some("AU"),
                    country_name_en: Some("Australia"),
                    country_name_zh: Some("澳大利亚"),
                    time_zone: Some("Australia/Sydney"),
                    latitude: Some(-33.8688),
                    longitude: Some(151.2093),
                },
            )
            .build()
    }

    #[test]
    fn test_mmdb_builder_passes_strict_maxminddb_verify() {
        let bytes = sample_v1_bytes();
        let reader = Reader::from_source(bytes).expect("construct reader");
        reader.verify().expect("synthetic mmdb must pass verify()");
    }

    #[test]
    fn load_lookup_partial_fields_and_misses() {
        let store = MmdbStore::from_bytes(sample_v1_bytes(), UpdateMode::StaticLocal)
            .expect("load valid mmdb");

        let health = store.health_info();
        assert!(health.loaded);
        assert_eq!(health.database_type.as_deref(), Some("GeoLite2-City"));
        assert_eq!(
            health.build_time,
            Timestamp::from_second(1_700_000_000).ok()
        );
        assert!(health.loaded_at.is_some());
        assert_eq!(health.update_mode, UpdateMode::StaticLocal);
        assert!(health.last_attempt_at.is_none());
        assert!(health.last_success_at.is_none());
        assert!(health.last_error.is_none());
        assert!(health.mmdb_updated_at_rfc3339().is_some());

        // Full IPv4 GeoLite2-City record.
        let us = store
            .lookup_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
            .expect("lookup 8.8.8.8")
            .expect("record must exist");
        assert_eq!(us.country_code.as_deref(), Some("US"));
        assert_eq!(us.country_name_en.as_deref(), Some("United States"));
        assert_eq!(us.country_name_zh.as_deref(), Some("美国"));
        assert_eq!(us.time_zone.as_deref(), Some("America/Chicago"));
        assert_eq!(us.coordinates, Some((37.751, -97.822)));
        assert_eq!(us.latitude(), Some(37.751));
        assert_eq!(us.longitude(), Some(-97.822));

        // IPv6 record missing time_zone but carrying coordinates for upstream tzf-rs fallback.
        let cn = store
            .lookup_ip("2400:3200::1".parse().expect("valid ipv6"))
            .expect("lookup ipv6")
            .expect("record must exist");
        assert_eq!(cn.country_code.as_deref(), Some("CN"));
        assert_eq!(cn.country_name_en.as_deref(), Some("China"));
        assert_eq!(cn.country_name_zh.as_deref(), Some("中国"));
        assert_eq!(cn.time_zone, None);
        assert_eq!(cn.coordinates, Some((30.2936, 120.1614)));

        // Partial record without coordinates or zh-CN name.
        let jp = store
            .lookup_ip(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10)))
            .expect("lookup 198.51.100.10")
            .expect("record must exist");
        assert_eq!(jp.country_code.as_deref(), Some("JP"));
        assert_eq!(jp.country_name_en.as_deref(), Some("Japan"));
        assert_eq!(jp.country_name_zh, None);
        assert_eq!(jp.time_zone, None);
        assert_eq!(jp.coordinates, None);

        // Unmapped IP returns Ok(None).
        let miss = store
            .lookup_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)))
            .expect("lookup miss");
        assert!(miss.is_none());
    }

    #[test]
    fn unloaded_store_returns_service_unavailable() {
        let store = MmdbStore::new(UpdateMode::CustomUrl);
        let health = store.health_info();
        assert!(!health.loaded);
        assert!(health.database_type.is_none());
        assert!(health.build_time.is_none());
        assert!(health.loaded_at.is_none());
        assert!(health.mmdb_updated_at_rfc3339().is_none());

        let err = store
            .lookup_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
            .expect_err("unloaded store must fail lookup");
        assert!(matches!(err, AppError::ServiceUnavailable(_)));
    }

    #[test]
    fn ipv6_lookup_in_ipv4_only_db_returns_none_miss() {
        let bytes = TestMmdbBuilder::new_ipv4_only("GeoLite2-City", 1_700_000_000)
            .insert_ipv4(
                Ipv4Addr::new(8, 8, 8, 8),
                32,
                TestCityRecord {
                    country_code: Some("US"),
                    ..Default::default()
                },
            )
            .build();
        let store = MmdbStore::from_bytes(bytes, UpdateMode::StaticLocal).expect("load ipv4 db");
        assert_eq!(
            store
                .lookup_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
                .expect("v4 lookup")
                .expect("v4 hit")
                .country_code
                .as_deref(),
            Some("US")
        );
        let v6_miss = store
            .lookup_ip("2001:4860:4860::8888".parse().expect("ipv6"))
            .expect("ipv6 in ipv4-only db should be Ok(None)");
        assert!(v6_miss.is_none());
    }

    #[test]
    fn hot_swap_switches_snapshot_and_corrupt_reload_keeps_previous_db() {
        let store =
            MmdbStore::from_bytes(sample_v1_bytes(), UpdateMode::CustomUrl).expect("load v1 mmdb");
        let old_snapshot = store.snapshot();

        // Corrupt reload must fail and leave v1 active.
        let err = store
            .reload_from_bytes(b"not-a-valid-mmdb".to_vec())
            .expect_err("corrupt payload must fail");
        assert!(matches!(err, AppError::Mmdb(_)));
        assert_eq!(
            store
                .lookup_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
                .expect("lookup v1")
                .expect("hit")
                .country_code
                .as_deref(),
            Some("US")
        );
        assert_eq!(
            store.health_info().database_type.as_deref(),
            Some("GeoLite2-City")
        );

        // Valid hot swap immediately activates v2 while old snapshot handle stays readable.
        store
            .reload_from_bytes(sample_v2_bytes())
            .expect("hot swap to v2");
        let health = store.health_info();
        assert!(health.loaded);
        assert_eq!(health.database_type.as_deref(), Some("GeoIP2-City"));
        assert_eq!(
            health.build_time,
            Timestamp::from_second(1_710_000_000).ok()
        );

        let swapped = store
            .lookup_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
            .expect("lookup v2")
            .expect("hit");
        assert_eq!(swapped.country_code.as_deref(), Some("DE"));
        assert_eq!(swapped.country_name_zh.as_deref(), Some("德国"));

        let added = store
            .lookup_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)))
            .expect("lookup 1.1.1.1")
            .expect("hit");
        assert_eq!(added.country_code.as_deref(), Some("AU"));

        // Previously held snapshot still reflects v1 safely.
        assert_eq!(
            old_snapshot.health().database_type.as_deref(),
            Some("GeoLite2-City")
        );
    }

    #[test]
    fn corrupt_separator_is_rejected() {
        let mut bytes = sample_v1_bytes();
        let reader = Reader::from_source(bytes.as_slice()).expect("valid reader");
        let sep_start = (reader.metadata().node_count as usize)
            * (usize::from(reader.metadata().record_size) / 4);
        bytes[sep_start + 3] = 0xFF;

        let err = MmdbStore::from_bytes(bytes, UpdateMode::StaticLocal)
            .expect_err("non-zero separator byte must fail validation");
        assert!(matches!(err, AppError::Mmdb(_)));
    }

    #[tokio::test]
    async fn initialize_from_config_loads_local_and_fails_static_local_when_missing_or_corrupt() {
        let dir = TempDir::new("mmdb-init");
        let db_path = dir.file("GeoLite2-City.mmdb");

        // Missing file in static_local mode must error.
        let mut cfg = MmdbConfig {
            path: db_path.clone(),
            ..MmdbConfig::default()
        };
        cfg.update.enabled = false;
        let err = MmdbStore::initialize_from_config(&cfg)
            .await
            .expect_err("missing static_local file must fail");
        assert!(matches!(err, AppError::Mmdb(_)));

        // Corrupt file in static_local mode must error.
        fs::write(&db_path, b"corrupted data").expect("write corrupt file");
        let err = MmdbStore::initialize_from_config(&cfg)
            .await
            .expect_err("corrupt static_local file must fail");
        assert!(matches!(err, AppError::Mmdb(_)));

        // Valid local file loads without network access.
        fs::write(&db_path, sample_v1_bytes()).expect("write valid file");
        let store = MmdbStore::initialize_from_config(&cfg)
            .await
            .expect("load valid local mmdb");
        assert!(store.health_info().loaded);
        assert_eq!(
            store
                .lookup_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
                .expect("lookup")
                .expect("hit")
                .country_code
                .as_deref(),
            Some("US")
        );
    }
}
