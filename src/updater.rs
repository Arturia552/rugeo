//! MMDB remote downloader, archive extractor, atomic disk persister, and periodic update scheduler.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use jiff::Timestamp;
use maxminddb::Reader;
use reqwest::{Client, Url};
use tar::Archive;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::config::{MmdbConfig, MmdbUpdateConfig, UpdateMode};
use crate::error::{AppError, AppResult};
use crate::mmdb::{MmdbStore, format_rfc3339_secs, validate_mmdb_slice};

const MAXMIND_DOWNLOAD_BASE_URL: &str = "https://download.maxmind.com";
const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
const REDACTED: &str = "[REDACTED]";
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
/// Upper bound on downloaded HTTP payload size (512 MiB).
const MAX_DOWNLOAD_BYTES: usize = 512 * 1024 * 1024;
/// Upper bound on decompressed `.mmdb` payload size (512 MiB).
const MAX_MMDB_BYTES: usize = 512 * 1024 * 1024;
/// Upper bound on total decompressed bytes read from a gzip/tar.gz stream (528 MiB).
const MAX_ARCHIVE_DECOMPRESSED_BYTES: usize = MAX_MMDB_BYTES + 16 * 1024 * 1024;
const TAR_BLOCK_SIZE: usize = 512;
/// Cap initial vector pre-allocation to avoid trusting oversized headers/tar metadata.
const MAX_INITIAL_ALLOC_BYTES: usize = 16 * 1024 * 1024;
const MAX_TEMP_FILE_ATTEMPTS: usize = 64;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Downloads, extracts, validates, persists, and hot-swaps MMDB databases.
#[derive(Debug, Clone)]
pub struct MmdbUpdater {
    client: Client,
    loopback_client: Client,
    maxmind_base_url: String,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<MmdbUpdater>();
};

impl MmdbUpdater {
    /// Creates an [`MmdbUpdater`] configured with the given HTTP request timeout.
    ///
    /// # Errors
    /// Returns [`AppError::Mmdb`] if the underlying HTTP client fails to initialize.
    pub fn new(timeout: Duration) -> AppResult<Self> {
        Self::with_maxmind_base_url(timeout, MAXMIND_DOWNLOAD_BASE_URL)
    }

    pub(crate) fn with_maxmind_base_url(
        timeout: Duration,
        maxmind_base_url: impl Into<String>,
    ) -> AppResult<Self> {
        let client = Client::builder()
            .timeout(timeout)
            .user_agent(USER_AGENT)
            .build()
            .map_err(|err| AppError::Mmdb(format!("failed to build mmdb http client: {err}")))?;

        let loopback_client = Client::builder()
            .timeout(timeout)
            .user_agent(USER_AGENT)
            .no_proxy()
            .build()
            .map_err(|err| {
                AppError::Mmdb(format!("failed to build loopback mmdb http client: {err}"))
            })?;

        Ok(Self {
            client,
            loopback_client,
            maxmind_base_url: maxmind_base_url.into(),
        })
    }

    /// Executes a single remote update cycle and hot-swaps `store` on success.
    ///
    /// Flow: download -> extract `.mmdb` (if `.tar.gz` or `.mmdb.gz`) -> validate in memory ->
    /// write temp file in the target directory & atomic rename -> `ArcSwap` hot swap.
    ///
    /// On any failure, the previously active reader in `store` and any existing file on disk
    /// are left untouched, and `store` records a credential-redacted error summary.
    ///
    /// # Errors
    /// Returns [`AppError::Mmdb`] if remote updates are disabled or any update step fails.
    pub async fn update_once(&self, store: &MmdbStore, config: &MmdbConfig) -> AppResult<()> {
        let attempted_at = Timestamp::now();
        match self.perform_update(config).await {
            Ok(reader) => {
                let succeeded_at = Timestamp::now();
                store.swap_validated_reader(reader, attempted_at, succeeded_at);
                Ok(())
            }
            Err(err) => {
                let sanitized = sanitize_error_message(&error_detail(&err), &config.update);
                store.record_update_failure(attempted_at, sanitized.clone());
                Err(AppError::Mmdb(sanitized))
            }
        }
    }

    async fn perform_update(&self, config: &MmdbConfig) -> AppResult<Reader<Vec<u8>>> {
        let target = DownloadTarget::from_config(&config.update, &self.maxmind_base_url)?;
        let raw_payload = self.download_payload(&target, &config.update).await?;
        let target_path = config.path.clone();

        tokio::task::spawn_blocking(move || {
            let mmdb_bytes = extract_mmdb_bytes(raw_payload)?;
            validate_mmdb_slice(&mmdb_bytes)?;
            persist_mmdb_atomically(&target_path, &mmdb_bytes)?;
            Reader::from_source(mmdb_bytes)
                .map_err(|err| AppError::Mmdb(format!("failed to build mmdb reader: {err}")))
        })
        .await
        .map_err(|err| AppError::Internal(format!("mmdb update worker failed: {err}")))?
    }

    async fn download_payload(
        &self,
        target: &DownloadTarget,
        update_cfg: &MmdbUpdateConfig,
    ) -> AppResult<Vec<u8>> {
        let client = if is_loopback_url(&target.url) {
            &self.loopback_client
        } else {
            &self.client
        };
        let redacted_url = redact_url(&target.url);
        let started = Instant::now();
        tracing::info!(url = %redacted_url, "开始下载远程 MMDB 文件");

        let mut request = client.get(target.url.clone());
        if let Some(auth) = &target.basic_auth {
            request = request.basic_auth(&auth.account_id, Some(&auth.license_key));
        }

        let mut response = request.send().await.map_err(|err| {
            let safe_err = sanitize_error_message(&err.without_url().to_string(), update_cfg);
            AppError::Mmdb(format!("request to {redacted_url} failed: {safe_err}"))
        })?;

        let status = response.status();
        if !status.is_success() {
            return Err(AppError::Mmdb(format!(
                "download from {redacted_url} failed with HTTP {status}"
            )));
        }

        if let Some(content_length) = response.content_length()
            && content_length > MAX_DOWNLOAD_BYTES as u64
        {
            return Err(AppError::Mmdb(format!(
                "download from {redacted_url} exceeds maximum allowed size of {MAX_DOWNLOAD_BYTES} bytes"
            )));
        }

        let initial_cap = response
            .content_length()
            .and_then(|len| usize::try_from(len).ok())
            .unwrap_or(0)
            .min(MAX_INITIAL_ALLOC_BYTES);
        let mut payload = Vec::with_capacity(initial_cap);

        while let Some(chunk) = response.chunk().await.map_err(|err| {
            let safe_err = sanitize_error_message(&err.without_url().to_string(), update_cfg);
            AppError::Mmdb(format!(
                "reading response body from {redacted_url} failed: {safe_err}"
            ))
        })? {
            if payload.len().saturating_add(chunk.len()) > MAX_DOWNLOAD_BYTES {
                return Err(AppError::Mmdb(format!(
                    "download from {redacted_url} exceeded maximum allowed size of {MAX_DOWNLOAD_BYTES} bytes"
                )));
            }
            payload.extend_from_slice(&chunk);
        }

        if payload.is_empty() {
            return Err(AppError::Mmdb(format!(
                "download from {redacted_url} returned an empty body"
            )));
        }

        tracing::info!(
            url = %redacted_url,
            size_bytes = payload.len(),
            elapsed_ms = started.elapsed().as_millis(),
            "远程 MMDB 文件下载完成"
        );

        Ok(payload)
    }
}

/// Spawns the background periodic MMDB updater task controlled by `shutdown_rx`.
///
/// In [`UpdateMode::StaticLocal`], the task logs that remote updates are inactive and exits
/// immediately. In remote modes, it waits for `config.update.interval()` between update cycles,
/// preserves the previously loaded database on failure, never logs credentials, and terminates
/// promptly when `shutdown_rx` signals `true` or its sender is dropped.
#[must_use]
pub fn spawn_updater_task(
    store: MmdbStore,
    config: MmdbConfig,
    shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let interval = config.update.interval();
    spawn_updater_task_inner(
        store,
        config,
        interval,
        MAXMIND_DOWNLOAD_BASE_URL.to_owned(),
        shutdown_rx,
    )
}

pub(crate) fn spawn_updater_task_inner(
    store: MmdbStore,
    config: MmdbConfig,
    interval: Duration,
    maxmind_base_url: String,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mode = config.update_mode();
        if mode == UpdateMode::StaticLocal {
            if config.is_update_degraded() {
                tracing::warn!(
                    path = %config.path.display(),
                    "MMDB 定时更新任务未启动：已开启更新但未配置 MaxMind 凭证或自定义下载地址"
                );
            } else {
                tracing::info!(
                    path = %config.path.display(),
                    "当前为 static_local 静态模式，MMDB 定时更新任务未启用"
                );
            }
            return;
        }

        let updater =
            match MmdbUpdater::with_maxmind_base_url(config.update.timeout(), maxmind_base_url) {
                Ok(updater) => updater,
                Err(err) => {
                    let sanitized = sanitize_error_message(&error_detail(&err), &config.update);
                    store.record_update_failure(Timestamp::now(), sanitized.clone());
                    tracing::error!(
                        %mode,
                        error = %sanitized,
                        "初始化 MMDB 更新 HTTP 客户端失败，定时更新任务已停止"
                    );
                    return;
                }
            };

        tracing::info!(
            %mode,
            interval_secs = interval.as_secs(),
            path = %config.path.display(),
            "MMDB 定时更新任务已启动"
        );

        loop {
            tokio::select! {
                biased;
                () = wait_for_shutdown(&mut shutdown_rx) => {
                    tracing::info!("MMDB 定时更新任务收到停机信号，正在退出");
                    break;
                }
                () = tokio::time::sleep(interval) => {}
            }

            tracing::info!(
                %mode,
                path = %config.path.display(),
                "到达更新周期，开始执行 MMDB 远程更新"
            );

            tokio::select! {
                biased;
                () = wait_for_shutdown(&mut shutdown_rx) => {
                    tracing::info!("收到停机信号，已取消进行中的 MMDB 更新周期");
                    break;
                }
                result = updater.update_once(&store, &config) => {
                    match result {
                        Ok(()) => {
                            let health = store.health_info();
                            let build_time = health.build_time.map(format_rfc3339_secs);
                            tracing::info!(
                                %mode,
                                path = %config.path.display(),
                                database_type = health.database_type.as_deref().unwrap_or("unknown"),
                                build_time = build_time.as_deref().unwrap_or("unknown"),
                                "MMDB 数据库定时更新并热切换成功"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                %mode,
                                path = %config.path.display(),
                                error = %err,
                                "MMDB 定时更新失败，继续保留当前已加载的数据库"
                            );
                        }
                    }
                }
            }
        }
    })
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    while shutdown_rx.changed().await.is_ok() {
        if *shutdown_rx.borrow() {
            return;
        }
    }
}

struct BasicAuthCredentials {
    account_id: String,
    license_key: String,
}

struct DownloadTarget {
    url: Url,
    basic_auth: Option<BasicAuthCredentials>,
}

impl DownloadTarget {
    fn from_config(update_cfg: &MmdbUpdateConfig, maxmind_base_url: &str) -> AppResult<Self> {
        match update_cfg.update_mode() {
            UpdateMode::MaxmindOfficial => {
                let account_id = update_cfg.maxmind_account_id().ok_or_else(|| {
                    AppError::Config(
                        "mmdb.update.maxmind_account_id is required in maxmind_official mode"
                            .to_owned(),
                    )
                })?;
                let license_key = update_cfg.maxmind_license_key().ok_or_else(|| {
                    AppError::Config(
                        "mmdb.update.maxmind_license_key is required in maxmind_official mode"
                            .to_owned(),
                    )
                })?;
                let edition_id = update_cfg.maxmind_edition_id.trim();
                if edition_id.is_empty() {
                    return Err(AppError::Config(
                        "mmdb.update.maxmind_edition_id must not be empty".to_owned(),
                    ));
                }

                let url = build_maxmind_download_url(maxmind_base_url, edition_id)?;
                Ok(Self {
                    url,
                    basic_auth: Some(BasicAuthCredentials {
                        account_id: account_id.to_owned(),
                        license_key: license_key.to_owned(),
                    }),
                })
            }
            UpdateMode::CustomUrl => {
                let raw_url = update_cfg.custom_url().ok_or_else(|| {
                    AppError::Config(
                        "mmdb.update.custom_url is required in custom_url mode".to_owned(),
                    )
                })?;
                let url = Url::parse(raw_url).map_err(|_| {
                    AppError::Config(format!(
                        "invalid mmdb.update.custom_url: {}",
                        redact_url_str(raw_url)
                    ))
                })?;
                Ok(Self {
                    url,
                    basic_auth: None,
                })
            }
            UpdateMode::StaticLocal => Err(AppError::Mmdb(
                "remote mmdb update is disabled in static_local mode".to_owned(),
            )),
        }
    }
}

fn build_maxmind_download_url(base_url: &str, edition_id: &str) -> AppResult<Url> {
    let mut url = Url::parse(base_url)
        .map_err(|err| AppError::Mmdb(format!("invalid MaxMind base URL: {err}")))?;
    url.path_segments_mut()
        .map_err(|()| AppError::Mmdb("MaxMind base URL cannot have path segments".to_owned()))?
        .pop_if_empty()
        .extend(["geoip", "databases", edition_id, "download"]);
    url.query_pairs_mut().append_pair("suffix", "tar.gz");
    Ok(url)
}

fn extract_mmdb_bytes(raw_payload: Vec<u8>) -> AppResult<Vec<u8>> {
    if raw_payload.starts_with(&GZIP_MAGIC) {
        extract_mmdb_from_gzip(&raw_payload)
    } else {
        Ok(raw_payload)
    }
}

fn read_up_to(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(total)
}

fn is_valid_tar_header(block: &[u8]) -> bool {
    if block.len() < TAR_BLOCK_SIZE || block.iter().all(|&b| b == 0) {
        return false;
    }
    let Ok(checksum_str) = std::str::from_utf8(&block[148..156]) else {
        return false;
    };
    let trimmed = checksum_str.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    let Ok(expected) = u32::from_str_radix(trimmed, 8) else {
        return false;
    };
    let actual: u32 = block
        .iter()
        .enumerate()
        .map(|(idx, &b)| {
            if (148..156).contains(&idx) {
                u32::from(b' ')
            } else {
                u32::from(b)
            }
        })
        .sum();
    actual == expected
}

fn extract_mmdb_from_gzip(compressed_bytes: &[u8]) -> AppResult<Vec<u8>> {
    let mut decoder =
        GzDecoder::new(compressed_bytes).take((MAX_ARCHIVE_DECOMPRESSED_BYTES as u64) + 1);
    let mut first_block = [0u8; TAR_BLOCK_SIZE];
    let first_len = read_up_to(&mut decoder, &mut first_block)
        .map_err(|err| AppError::Mmdb(format!("failed to decompress gzip payload: {err}")))?;

    if first_len == 0 {
        return Err(AppError::Mmdb(
            "decompressed gzip payload is empty".to_owned(),
        ));
    }

    if is_valid_tar_header(&first_block[..first_len]) {
        return extract_mmdb_from_tar(first_block[..first_len].chain(decoder));
    }

    let mut buf = Vec::with_capacity(
        compressed_bytes
            .len()
            .saturating_mul(2)
            .max(first_len)
            .min(MAX_INITIAL_ALLOC_BYTES),
    );
    buf.extend_from_slice(&first_block[..first_len]);

    let remaining_limit = (MAX_MMDB_BYTES as u64).saturating_sub(first_len as u64) + 1;
    decoder
        .take(remaining_limit)
        .read_to_end(&mut buf)
        .map_err(|err| AppError::Mmdb(format!("failed to decompress gzip mmdb payload: {err}")))?;

    if buf.len() > MAX_MMDB_BYTES {
        return Err(AppError::Mmdb(format!(
            "decompressed mmdb payload exceeds maximum allowed size of {MAX_MMDB_BYTES} bytes"
        )));
    }

    tracing::debug!(size_bytes = buf.len(), "已解压 gzip 格式 MMDB 文件");
    Ok(buf)
}

fn extract_mmdb_from_tar<R: Read>(reader: R) -> AppResult<Vec<u8>> {
    let mut archive = Archive::new(reader);
    let entries = archive
        .entries()
        .map_err(|err| AppError::Mmdb(format!("failed to read tar.gz archive entries: {err}")))?;

    for entry in entries {
        let entry = entry
            .map_err(|err| AppError::Mmdb(format!("failed to read tar.gz archive entry: {err}")))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|err| AppError::Mmdb(format!("failed to decode tar.gz entry path: {err}")))?;
        let is_mmdb = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mmdb"));
        let is_apple_double = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("._"));
        if !is_mmdb || is_apple_double {
            continue;
        }

        let entry_path = path.into_owned();

        let declared_size = entry.size();
        if declared_size > MAX_MMDB_BYTES as u64 {
            return Err(AppError::Mmdb(format!(
                "extracted mmdb entry exceeds maximum allowed size of {MAX_MMDB_BYTES} bytes"
            )));
        }

        let initial_cap = usize::try_from(declared_size)
            .unwrap_or(0)
            .min(MAX_INITIAL_ALLOC_BYTES);
        let mut buf = Vec::with_capacity(initial_cap);
        let mut limited = entry.take((MAX_MMDB_BYTES as u64) + 1);
        limited.read_to_end(&mut buf).map_err(|err| {
            AppError::Mmdb(format!(
                "failed to decompress mmdb entry from tar.gz archive: {err}"
            ))
        })?;
        if buf.len() > MAX_MMDB_BYTES {
            return Err(AppError::Mmdb(format!(
                "extracted mmdb entry exceeds maximum allowed size of {MAX_MMDB_BYTES} bytes"
            )));
        }
        tracing::debug!(
            entry = %entry_path.display(),
            size_bytes = buf.len(),
            "已从 tar.gz 归档中提取 MMDB 文件"
        );
        return Ok(buf);
    }

    Err(AppError::Mmdb(
        "tar.gz archive does not contain a .mmdb file".to_owned(),
    ))
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn create_unique_temp_file(parent: &Path, base_name: &str) -> AppResult<(PathBuf, File)> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_FILE_ATTEMPTS {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{base_name}.{pid}.{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(AppError::Mmdb(format!(
                    "failed to create temporary mmdb file '{}': {err}",
                    candidate.display()
                )));
            }
        }
    }

    Err(AppError::Mmdb(format!(
        "failed to allocate unique temporary mmdb file in '{}'",
        parent.display()
    )))
}

fn persist_mmdb_atomically(target_path: &Path, bytes: &[u8]) -> AppResult<()> {
    let parent = match target_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent).map_err(|err| {
        AppError::Mmdb(format!(
            "failed to create mmdb directory '{}': {err}",
            parent.display()
        ))
    })?;

    let base_name = target_path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("mmdb");

    let (tmp_path, mut file) = create_unique_temp_file(parent, base_name)?;
    let mut guard = TempFileGuard::new(tmp_path.clone());

    file.write_all(bytes).map_err(|err| {
        AppError::Mmdb(format!(
            "failed to write temporary mmdb file '{}': {err}",
            tmp_path.display()
        ))
    })?;
    file.sync_all().map_err(|err| {
        AppError::Mmdb(format!(
            "failed to sync temporary mmdb file '{}': {err}",
            tmp_path.display()
        ))
    })?;
    // Close handle before renaming so replacement succeeds on Windows as well as POSIX.
    drop(file);

    fs::rename(&tmp_path, target_path).map_err(|err| {
        AppError::Mmdb(format!(
            "failed to atomically replace '{}' with '{}': {err}",
            target_path.display(),
            tmp_path.display()
        ))
    })?;
    guard.disarm();
    tracing::info!(
        path = %target_path.display(),
        size_bytes = bytes.len(),
        "新版本 MMDB 已原子写入本地磁盘"
    );
    Ok(())
}

fn is_loopback_url(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn redact_url(url: &Url) -> String {
    let scheme = url.scheme();
    let host = url.host_str().unwrap_or("");
    let port_part = url.port().map_or_else(String::new, |p| format!(":{p}"));
    let authority = if !url.username().is_empty() || url.password().is_some() {
        format!("{REDACTED}@{host}{port_part}")
    } else {
        format!("{host}{port_part}")
    };
    let path = url.path();
    if url.query().is_some() {
        format!("{scheme}://{authority}{path}?{REDACTED}")
    } else {
        format!("{scheme}://{authority}{path}")
    }
}

fn redact_url_str(raw: &str) -> String {
    if let Ok(parsed) = Url::parse(raw) {
        return redact_url(&parsed);
    }

    let Some((scheme, rest)) = raw.split_once("://") else {
        return REDACTED.to_owned();
    };
    let before_fragment = rest.split_once('#').map_or(rest, |(head, _)| head);
    let (without_query, has_query) = match before_fragment.split_once('?') {
        Some((head, _)) => (head, true),
        None => (before_fragment, false),
    };
    let (authority, path) = match without_query.find('/') {
        Some(idx) => (&without_query[..idx], &without_query[idx..]),
        None => (without_query, ""),
    };
    let redacted_authority = match authority.rsplit_once('@') {
        Some((_, host)) => format!("{REDACTED}@{host}"),
        None => authority.to_owned(),
    };
    if has_query {
        format!("{scheme}://{redacted_authority}{path}?{REDACTED}")
    } else {
        format!("{scheme}://{redacted_authority}{path}")
    }
}

fn error_detail(err: &AppError) -> String {
    match err {
        AppError::Mmdb(msg) | AppError::Config(msg) | AppError::Internal(msg) => msg.clone(),
        other => other.to_string(),
    }
}

fn sanitize_error_message(message: &str, update_cfg: &MmdbUpdateConfig) -> String {
    let mut sanitized = message.to_owned();

    if let Some(raw_url) = update_cfg.custom_url() {
        let redacted = redact_url_str(raw_url);
        sanitized = sanitized.replace(raw_url, &redacted);
        if let Ok(parsed) = Url::parse(raw_url) {
            if let Some(password) = parsed.password()
                && !password.is_empty()
            {
                sanitized = sanitized.replace(password, REDACTED);
            }
            if !parsed.username().is_empty() && parsed.username().len() >= 3 {
                sanitized = sanitized.replace(parsed.username(), REDACTED);
            }
            if let Some(query) = parsed.query()
                && !query.is_empty()
            {
                sanitized = sanitized.replace(query, REDACTED);
            }
        }
    }

    if let Some(license_key) = update_cfg.maxmind_license_key() {
        sanitized = sanitized.replace(license_key, REDACTED);
    }
    if let Some(account_id) = update_cfg.maxmind_account_id()
        && account_id.len() >= 3
    {
        sanitized = sanitized.replace(account_id, REDACTED);
    }

    sanitized
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::Query;
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tokio::net::TcpListener;

    use super::*;
    use crate::mmdb::test_mmdb::{TestCityRecord, TestMmdbBuilder};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rugeo-updater-{prefix}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create updater test temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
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

    struct MockServer {
        base_url: String,
        handle: JoinHandle<()>,
    }

    impl MockServer {
        async fn start(app: Router) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock server");
            let addr = listener.local_addr().expect("mock server local addr");
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                base_url: format!("http://{addr}"),
                handle,
            }
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    fn v1_mmdb() -> Vec<u8> {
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
            .build()
    }

    fn v2_mmdb() -> Vec<u8> {
        TestMmdbBuilder::new("GeoLite2-City", 1_720_000_000)
            .insert_ipv4(
                Ipv4Addr::new(8, 8, 8, 8),
                32,
                TestCityRecord {
                    country_code: Some("SG"),
                    country_name_en: Some("Singapore"),
                    country_name_zh: Some("新加坡"),
                    time_zone: Some("Asia/Singapore"),
                    latitude: Some(1.3521),
                    longitude: Some(103.8198),
                },
            )
            .build()
    }

    fn build_gz(content: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(content).expect("write gzip payload");
        encoder.finish().expect("finish gzip stream")
    }

    fn build_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (path, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, *path, *content)
                .expect("append tar entry");
        }
        let encoder = builder.into_inner().expect("finish tar archive");
        encoder.finish().expect("finish gzip stream")
    }

    fn encode_base64(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
            let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
            let triple = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(triple & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    fn list_tmp_files(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .expect("read test dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "tmp"))
            .collect()
    }

    #[tokio::test]
    async fn custom_url_raw_mmdb_update_persists_atomically_and_hot_swaps() {
        let dir = TempDir::new("raw-mmdb");
        let db_path = dir.file("GeoLite2-City.mmdb");
        let v1 = v1_mmdb();
        let v2 = v2_mmdb();
        fs::write(&db_path, &v1).expect("seed v1");

        let v2_body = v2.clone();
        let app = Router::new().route(
            "/db.mmdb",
            get(move || {
                let body = v2_body.clone();
                async move { (StatusCode::OK, body) }
            }),
        );
        let server = MockServer::start(app).await;

        let mut cfg = MmdbConfig {
            path: db_path.clone(),
            ..MmdbConfig::default()
        };
        cfg.update.custom_url = Some(format!("{}/db.mmdb", server.base_url));

        let store = MmdbStore::from_file(&db_path, cfg.update_mode()).expect("load v1");
        let updater = MmdbUpdater::new(Duration::from_secs(5)).expect("create updater");
        updater
            .update_once(&store, &cfg)
            .await
            .expect("raw mmdb update must succeed");

        let lookup = store
            .lookup_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
            .expect("lookup v2")
            .expect("hit");
        assert_eq!(lookup.country_code.as_deref(), Some("SG"));
        assert_eq!(lookup.country_name_zh.as_deref(), Some("新加坡"));

        let health = store.health_info();
        assert!(health.loaded);
        assert_eq!(
            health.build_time,
            Timestamp::from_second(1_720_000_000).ok()
        );
        assert!(health.last_attempt_at.is_some());
        assert!(health.last_success_at.is_some());
        assert!(health.last_error.is_none());

        assert_eq!(fs::read(&db_path).expect("read persisted file"), v2);
        assert!(list_tmp_files(dir.path()).is_empty(), "temp file leaked");
    }

    #[tokio::test]
    async fn custom_url_gzip_mmdb_update_decompresses_persists_and_hot_swaps() {
        let dir = TempDir::new("gzip-mmdb");
        let db_path = dir.file("GeoLite2-City.mmdb");
        let v1 = v1_mmdb();
        let v2 = v2_mmdb();
        let v2_gz = build_gz(&v2);
        fs::write(&db_path, &v1).expect("seed v1");

        let v2_gz_body = v2_gz.clone();
        let app = Router::new().route(
            "/GeoLite2-City.mmdb.gz",
            get(move || {
                let body = v2_gz_body.clone();
                async move { (StatusCode::OK, body) }
            }),
        );
        let server = MockServer::start(app).await;

        let mut cfg = MmdbConfig {
            path: db_path.clone(),
            ..MmdbConfig::default()
        };
        cfg.update.custom_url = Some(format!("{}/GeoLite2-City.mmdb.gz", server.base_url));

        let store = MmdbStore::from_file(&db_path, cfg.update_mode()).expect("load v1");
        let updater = MmdbUpdater::new(Duration::from_secs(5)).expect("create updater");
        updater
            .update_once(&store, &cfg)
            .await
            .expect("gzip mmdb update must succeed");

        let lookup = store
            .lookup_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
            .expect("lookup v2")
            .expect("hit");
        assert_eq!(lookup.country_code.as_deref(), Some("SG"));
        assert_eq!(lookup.country_name_zh.as_deref(), Some("新加坡"));
        assert_eq!(fs::read(&db_path).expect("read persisted file"), v2);
        assert!(list_tmp_files(dir.path()).is_empty(), "temp file leaked");
    }

    #[tokio::test]
    async fn maxmind_official_tar_gz_update_verifies_basic_auth_and_extracts_nested_mmdb() {
        let dir = TempDir::new("official-targz");
        let db_path = dir.file("nested").join("GeoLite2-City.mmdb");

        let v2 = v2_mmdb();
        let archive = build_tar_gz(&[
            ("GeoLite2-City_20261210/README.txt", b"readme"),
            ("GeoLite2-City_20261210/._GeoLite2-City.mmdb", b"not-mmdb"),
            ("GeoLite2-City_20261210/GeoLite2-City.mmdb", &v2),
        ]);

        let expected_auth = format!(
            "Basic {}",
            encode_base64(b"acct-987654:license-secret-token")
        );
        let expected_auth_clone = expected_auth.clone();
        let archive_clone = archive.clone();

        let app = Router::new()
            .route(
                "/geoip/databases/GeoLite2-City/download",
                get(
                    move |headers: HeaderMap,
                          Query(params): Query<std::collections::HashMap<String, String>>| {
                        let expected = expected_auth_clone.clone();
                        async move {
                            let auth = headers
                                .get(header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok());
                            if auth != Some(expected.as_str()) {
                                return StatusCode::UNAUTHORIZED.into_response();
                            }
                            if params.get("suffix").map(String::as_str) != Some("tar.gz") {
                                return StatusCode::BAD_REQUEST.into_response();
                            }
                            (StatusCode::FOUND, [(header::LOCATION, "/cdn/archive.tar.gz")])
                                .into_response()
                        }
                    },
                ),
            )
            .route(
                "/cdn/archive.tar.gz",
                get(move || {
                    let body = archive_clone.clone();
                    async move { (StatusCode::OK, body) }
                }),
            );
        let server = MockServer::start(app).await;

        let mut cfg = MmdbConfig {
            path: db_path.clone(),
            ..MmdbConfig::default()
        };
        cfg.update.maxmind_account_id = Some("acct-987654".to_owned());
        cfg.update.maxmind_license_key = Some("license-secret-token".to_owned());
        cfg.update.maxmind_edition_id = "GeoLite2-City".to_owned();

        let updater = MmdbUpdater::with_maxmind_base_url(Duration::from_secs(5), &server.base_url)
            .expect("create official updater");

        // Startup with missing local file should download via MaxMind Official API and persist.
        let store = MmdbStore::initialize_from_config_with_updater(&cfg, &updater)
            .await
            .expect("initial official download must succeed");

        assert!(store.health_info().loaded);
        assert_eq!(store.health_info().update_mode, UpdateMode::MaxmindOfficial);
        assert!(store.health_info().last_success_at.is_some());
        assert_eq!(
            store
                .lookup_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
                .expect("lookup")
                .expect("hit")
                .country_code
                .as_deref(),
            Some("SG")
        );
        assert_eq!(fs::read(&db_path).expect("persisted extracted mmdb"), v2);
    }

    #[tokio::test]
    async fn startup_recovers_corrupt_local_file_via_custom_url_and_fails_when_remote_fails() {
        let dir = TempDir::new("startup-recovery");
        let db_path = dir.file("GeoLite2-City.mmdb");
        fs::write(&db_path, b"corrupted-local-file").expect("seed corrupt local file");

        let v1 = v1_mmdb();
        let archive = build_tar_gz(&[("GeoLite2-City.mmdb", &v1)]);
        let archive_clone = archive.clone();

        let app = Router::new()
            .route(
                "/good.tar.gz",
                get(move || {
                    let body = archive_clone.clone();
                    async move { (StatusCode::OK, body) }
                }),
            )
            .route("/fail", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }));
        let server = MockServer::start(app).await;

        // Remote failure when local file is corrupt must fail startup.
        let mut fail_cfg = MmdbConfig {
            path: db_path.clone(),
            ..MmdbConfig::default()
        };
        fail_cfg.update.custom_url = Some(format!("{}/fail", server.base_url));
        let err = MmdbStore::initialize_from_config(&fail_cfg)
            .await
            .expect_err("startup must fail if local is corrupt and initial fetch fails");
        assert!(matches!(err, AppError::Mmdb(_)));

        // Valid remote archive recovers the corrupt local file on startup.
        let mut ok_cfg = MmdbConfig {
            path: db_path.clone(),
            ..MmdbConfig::default()
        };
        ok_cfg.update.custom_url = Some(format!("{}/good.tar.gz", server.base_url));
        let store = MmdbStore::initialize_from_config(&ok_cfg)
            .await
            .expect("startup must recover corrupt local file from remote");
        assert!(store.health_info().loaded);
        assert_eq!(fs::read(&db_path).expect("recovered mmdb"), v1);
    }

    #[tokio::test]
    async fn corrupt_remote_payloads_keep_old_db_and_disk_file_intact() {
        let dir = TempDir::new("corrupt-fallback");
        let db_path = dir.file("GeoLite2-City.mmdb");
        let v1 = v1_mmdb();
        fs::write(&db_path, &v1).expect("seed v1");

        let bad_gzip: Vec<u8> = vec![0x1f, 0x8b, 0x08, 0x00, 0xde, 0xad, 0xbe, 0xef];
        let corrupt_gz_mmdb = build_gz(b"not-valid-mmdb");
        let tar_without_mmdb = build_tar_gz(&[("README.txt", b"only docs")]);
        let tar_with_corrupt_mmdb = build_tar_gz(&[("GeoLite2-City.mmdb", b"not-valid-mmdb")]);

        let app = Router::new()
            .route(
                "/bad-raw",
                get(|| async { (StatusCode::OK, "<html>502</html>") }),
            )
            .route(
                "/bad-gzip",
                get(move || {
                    let body = bad_gzip.clone();
                    async move { (StatusCode::OK, body) }
                }),
            )
            .route(
                "/corrupt-gz",
                get(move || {
                    let body = corrupt_gz_mmdb.clone();
                    async move { (StatusCode::OK, body) }
                }),
            )
            .route(
                "/no-mmdb",
                get(move || {
                    let body = tar_without_mmdb.clone();
                    async move { (StatusCode::OK, body) }
                }),
            )
            .route(
                "/corrupt-in-tar",
                get(move || {
                    let body = tar_with_corrupt_mmdb.clone();
                    async move { (StatusCode::OK, body) }
                }),
            );
        let server = MockServer::start(app).await;

        let store = MmdbStore::from_file(&db_path, UpdateMode::CustomUrl).expect("load v1");
        let updater = MmdbUpdater::new(Duration::from_secs(5)).expect("create updater");

        for endpoint in [
            "/bad-raw",
            "/bad-gzip",
            "/corrupt-gz",
            "/no-mmdb",
            "/corrupt-in-tar",
        ] {
            let mut cfg = MmdbConfig {
                path: db_path.clone(),
                ..MmdbConfig::default()
            };
            cfg.update.custom_url = Some(format!("{}{endpoint}", server.base_url));

            let err = updater
                .update_once(&store, &cfg)
                .await
                .expect_err(&format!("{endpoint} must fail validation"));
            assert!(matches!(err, AppError::Mmdb(_)));

            // Previous DB remains active and on-disk file stays identical.
            assert_eq!(
                store
                    .lookup_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
                    .expect("lookup old db")
                    .expect("hit")
                    .country_code
                    .as_deref(),
                Some("US"),
                "failed endpoint {endpoint} must not disturb old reader"
            );
            assert_eq!(fs::read(&db_path).expect("read disk file"), v1);
            assert!(store.health_info().last_attempt_at.is_some());
            assert!(store.health_info().last_error.is_some());
            assert!(list_tmp_files(dir.path()).is_empty());
        }
    }

    #[tokio::test]
    async fn failed_updates_never_leak_credentials_or_url_secrets() {
        let dir = TempDir::new("redaction");
        let db_path = dir.file("GeoLite2-City.mmdb");
        fs::write(&db_path, v1_mmdb()).expect("seed v1");

        let app = Router::new()
            .route(
                "/geoip/databases/GeoLite2-City/download",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::UNAUTHORIZED)
                        .body(Body::from(
                            "invalid account acct-secret-999 license key-top-secret",
                        ))
                        .expect("build 401 response")
                }),
            )
            .route("/mirror/db.mmdb", get(|| async { StatusCode::FORBIDDEN }));
        let server = MockServer::start(app).await;

        // 1. Official mode HTTP 401 must never leak account_id or license_key.
        let store_official =
            MmdbStore::from_file(&db_path, UpdateMode::MaxmindOfficial).expect("load v1");
        let mut official_cfg = MmdbConfig {
            path: db_path.clone(),
            ..MmdbConfig::default()
        };
        official_cfg.update.maxmind_account_id = Some("acct-secret-999".to_owned());
        official_cfg.update.maxmind_license_key = Some("key-top-secret".to_owned());

        let updater = MmdbUpdater::with_maxmind_base_url(Duration::from_secs(5), &server.base_url)
            .expect("create updater");
        let err = updater
            .update_once(&store_official, &official_cfg)
            .await
            .expect_err("401 must fail");
        let err_text = err.to_string();
        let health_err = store_official
            .health_info()
            .last_error
            .expect("last_error set");
        for text in [&err_text, &health_err] {
            assert!(
                !text.contains("acct-secret-999"),
                "account_id leaked: {text}"
            );
            assert!(
                !text.contains("key-top-secret"),
                "license_key leaked: {text}"
            );
        }

        // 2. Custom URL with embedded credentials + query token (both HTTP error and connect error).
        let store_custom = MmdbStore::from_file(&db_path, UpdateMode::CustomUrl).expect("load v1");
        let host_port = server
            .base_url
            .strip_prefix("http://")
            .expect("http mock server");
        let mut custom_cfg = MmdbConfig {
            path: db_path.clone(),
            ..MmdbConfig::default()
        };
        custom_cfg.update.custom_url = Some(format!(
            "http://alice_user:super_pass@{host_port}/mirror/db.mmdb?token=query_secret_val"
        ));

        let err = updater
            .update_once(&store_custom, &custom_cfg)
            .await
            .expect_err("403 must fail");
        let err_text = err.to_string();
        let health_err = store_custom
            .health_info()
            .last_error
            .expect("last_error set");
        for text in [&err_text, &health_err] {
            assert!(!text.contains("alice_user"), "username leaked: {text}");
            assert!(!text.contains("super_pass"), "password leaked: {text}");
            assert!(
                !text.contains("query_secret_val"),
                "query token leaked: {text}"
            );
            assert!(text.contains(REDACTED), "expected redaction marker: {text}");
        }

        // 3. Transport/connect error with embedded URL credentials must also stay redacted.
        let closed_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let closed_addr = closed_listener.local_addr().expect("ephemeral local addr");
        drop(closed_listener);

        let mut connect_fail_cfg = MmdbConfig {
            path: db_path,
            ..MmdbConfig::default()
        };
        connect_fail_cfg.update.custom_url = Some(format!(
            "http://bob_user:bob_secret_pw@{closed_addr}/db.mmdb?api_key=bob_query_secret"
        ));
        let err = updater
            .update_once(&store_custom, &connect_fail_cfg)
            .await
            .expect_err("connection refused must fail");
        let err_text = err.to_string();
        let health_err = store_custom
            .health_info()
            .last_error
            .expect("last_error set");
        for text in [&err_text, &health_err] {
            assert!(!text.contains("bob_user"), "username leaked: {text}");
            assert!(!text.contains("bob_secret_pw"), "password leaked: {text}");
            assert!(
                !text.contains("bob_query_secret"),
                "query secret leaked: {text}"
            );
            assert!(text.contains(REDACTED), "expected redaction marker: {text}");
        }
    }

    #[tokio::test]
    async fn periodic_updater_keeps_old_db_on_error_recovers_on_next_tick_and_stops_on_shutdown() {
        let dir = TempDir::new("periodic-task");
        let db_path = dir.file("GeoLite2-City.mmdb");
        fs::write(&db_path, v1_mmdb()).expect("seed v1");

        let v2_archive = build_tar_gz(&[("GeoLite2-City_20261210/GeoLite2-City.mmdb", &v2_mmdb())]);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);

        let app = Router::new().route(
            "/periodic.tar.gz",
            get(move || {
                let n = calls_clone.fetch_add(1, Ordering::SeqCst);
                let body = v2_archive.clone();
                async move {
                    if n == 0 {
                        StatusCode::INTERNAL_SERVER_ERROR.into_response()
                    } else {
                        (StatusCode::OK, body).into_response()
                    }
                }
            }),
        );
        let server = MockServer::start(app).await;

        let mut cfg = MmdbConfig {
            path: db_path.clone(),
            ..MmdbConfig::default()
        };
        cfg.update.custom_url = Some(format!("{}/periodic.tar.gz", server.base_url));

        let store = MmdbStore::from_file(&db_path, cfg.update_mode()).expect("load v1");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let handle = spawn_updater_task_inner(
            store.clone(),
            cfg,
            Duration::from_millis(30),
            server.base_url.clone(),
            shutdown_rx,
        );

        // Wait until first failed tick and subsequent successful tick complete.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if store.health_info().last_success_at.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "expected at least 2 ticks"
        );
        let health = store.health_info();
        assert!(health.last_success_at.is_some());
        assert!(
            health.last_error.is_none(),
            "error must clear after recovery"
        );
        assert_eq!(
            store
                .lookup_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
                .expect("lookup")
                .expect("hit")
                .country_code
                .as_deref(),
            Some("SG")
        );

        shutdown_tx.send(true).expect("send shutdown");
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("updater task must exit promptly on shutdown")
            .expect("updater task must not panic");
    }

    #[tokio::test]
    async fn static_local_updater_task_exits_immediately() {
        let mut cfg = MmdbConfig::default();
        cfg.update.enabled = false;
        let store = MmdbStore::new(UpdateMode::StaticLocal);
        let (_tx, rx) = watch::channel(false);

        let handle = spawn_updater_task(store, cfg, rx);
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("static_local updater should exit immediately")
            .expect("task must not panic");
    }
}
