//! Binary entrypoint for `rugeo`: config loading, structured tracing, server startup, and graceful shutdown.

use std::future::Future;
use std::process::ExitCode;
use std::sync::Arc;

use rugeo::{
    AppError, AppResult, AppState, Config, GeoEngine, LogFormat, LoggingConfig, MmdbStore,
    build_router, resolve_config_path_from_env, spawn_updater_task,
};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    let config_path = match resolve_config_path_from_env() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("解析配置文件路径失败: {err}");
            return ExitCode::FAILURE;
        }
    };

    let config = match Config::from_file(&config_path) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("加载配置文件失败: {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = init_logging(&config.logging) {
        eprintln!("初始化日志系统失败: {err}");
        return ExitCode::FAILURE;
    }

    tracing::info!(
        config_path = %config_path.display(),
        bind_addr = %config.server.bind_addr(),
        mmdb_path = %config.mmdb.path.display(),
        update_mode = %config.update_mode(),
        log_level = %config.logging.level,
        log_format = %config.logging.format,
        "配置加载完成，正在启动 rugeo 服务"
    );

    if let Err(err) = serve_until(config, wait_for_shutdown_signal()).await {
        tracing::error!(error = %err, "rugeo 服务异常退出");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn build_env_filter(logging: &LoggingConfig) -> AppResult<EnvFilter> {
    EnvFilter::try_new(logging.level.trim()).map_err(|err| {
        AppError::Config(format!("invalid logging.level '{}': {err}", logging.level))
    })
}

fn init_logging(logging: &LoggingConfig) -> AppResult<()> {
    let filter = build_env_filter(logging)?;
    let builder = tracing_subscriber::fmt().with_env_filter(filter);

    let init_result = match logging.format {
        LogFormat::Compact => builder.compact().try_init(),
        LogFormat::Pretty => builder.pretty().try_init(),
        LogFormat::Json => builder.json().try_init(),
    };

    init_result.map_err(|err| {
        AppError::Internal(format!("failed to initialize tracing subscriber: {err}"))
    })
}

async fn serve_until<F>(config: Config, shutdown: F) -> AppResult<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let mmdb_store = MmdbStore::initialize_from_config(&config.mmdb).await?;
    let geo_engine = tokio::task::spawn_blocking(GeoEngine::new)
        .await
        .map_err(|err| AppError::Internal(format!("geo engine init task failed: {err}")))??;
    let geo_engine = Arc::new(geo_engine);

    let bind_addr = config.server.bind_addr();
    let listener = TcpListener::bind(&bind_addr).await.map_err(|err| {
        AppError::Internal(format!(
            "failed to bind tcp listener on '{bind_addr}': {err}"
        ))
    })?;
    let local_addr = listener.local_addr()?;

    let state =
        AppState::with_non_public_ip(geo_engine, mmdb_store.clone(), config.non_public_ip.clone())?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let updater_handle = spawn_updater_task(mmdb_store, config.mmdb.clone(), shutdown_rx);

    let app = build_router(state);
    tracing::info!(
        %local_addr,
        update_mode = %config.update_mode(),
        "HTTP 服务已启动并开始监听"
    );

    let signal_tx = shutdown_tx.clone();
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.await;
            let _ = signal_tx.send(true);
        })
        .await
        .map_err(AppError::from);

    let _ = shutdown_tx.send(true);
    if let Err(err) = updater_handle.await {
        tracing::error!(error = %err, "停机过程中 MMDB 后台更新任务发生 panic");
    }

    serve_result?;
    tracing::info!("rugeo 服务已优雅停止");
    Ok(())
}

async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %err, "监听 SIGINT/Ctrl-C 信号失败");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                tracing::error!(error = %err, "注册 SIGTERM 信号处理器失败");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    let signal = tokio::select! {
        () = ctrl_c => "SIGINT",
        () = terminate => "SIGTERM",
    };

    tracing::info!(signal, "收到停机信号，开始优雅停机");
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use serde_json::Value;
    use tracing_subscriber::fmt::MakeWriter;

    use super::*;

    #[derive(Clone, Default)]
    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

    struct BufferGuard(Arc<Mutex<Vec<u8>>>);

    impl io::Write for BufferGuard {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("log buffer lock poisoned")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for SharedBuffer {
        type Writer = BufferGuard;

        fn make_writer(&'a self) -> Self::Writer {
            BufferGuard(Arc::clone(&self.0))
        }
    }

    impl SharedBuffer {
        fn contents(&self) -> String {
            let bytes = self.0.lock().expect("log buffer lock poisoned");
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }

    fn capture_log_output(logging: &LoggingConfig) -> String {
        let buffer = SharedBuffer::default();
        let filter = build_env_filter(logging).expect("valid filter");
        let builder = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(buffer.clone());

        let emit = || {
            tracing::debug!(request_id = 1, "调试日志事件");
            tracing::info!(endpoint = "/health", status = 200, "信息日志事件");
            tracing::warn!(reason = "degraded", "告警日志事件");
        };

        match logging.format {
            LogFormat::Compact => {
                let subscriber = builder.compact().finish();
                tracing::subscriber::with_default(subscriber, emit);
            }
            LogFormat::Pretty => {
                let subscriber = builder.pretty().finish();
                tracing::subscriber::with_default(subscriber, emit);
            }
            LogFormat::Json => {
                let subscriber = builder.json().finish();
                tracing::subscriber::with_default(subscriber, emit);
            }
        }

        buffer.contents()
    }

    #[test]
    fn logging_formats_and_level_filtering_work() {
        let compact = capture_log_output(&LoggingConfig {
            level: "info".to_owned(),
            format: LogFormat::Compact,
        });
        assert!(
            !compact.contains("调试日志事件"),
            "info filter dropped debug"
        );
        assert!(
            compact.contains("信息日志事件"),
            "compact output: {compact}"
        );
        assert!(
            compact.contains("告警日志事件"),
            "compact output: {compact}"
        );

        let pretty = capture_log_output(&LoggingConfig {
            level: "warn".to_owned(),
            format: LogFormat::Pretty,
        });
        assert!(!pretty.contains("信息日志事件"), "warn filter dropped info");
        assert!(pretty.contains("告警日志事件"), "pretty output: {pretty}");

        let json_out = capture_log_output(&LoggingConfig {
            level: "debug".to_owned(),
            format: LogFormat::Json,
        });
        let lines: Vec<&str> = json_out.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 3, "expected 3 json log lines, got: {json_out}");
        for line in lines {
            let parsed: Value = serde_json::from_str(line).expect("each line must be valid JSON");
            assert!(parsed.get("level").is_some(), "missing level: {line}");
            assert!(parsed.get("fields").is_some(), "missing fields: {line}");
        }
        assert!(json_out.contains("调试日志事件"), "json output: {json_out}");
        assert!(json_out.contains("信息日志事件"), "json output: {json_out}");
        assert!(json_out.contains("告警日志事件"), "json output: {json_out}");
    }
}
