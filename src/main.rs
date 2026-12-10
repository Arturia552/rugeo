//! Binary entrypoint for `rugeo`: config loading, structured tracing, server startup, and graceful shutdown.

use std::future::Future;
use std::process::ExitCode;
use std::sync::Arc;

use rugeo::{
    AppError, AppResult, AppState, Config, GeoEngine, LogFormat, LoggingConfig, MmdbStore,
    build_router, spawn_updater_task,
};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    let config = match Config::load() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("failed to load configuration: {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = init_logging(&config.logging) {
        eprintln!("failed to initialize logging: {err}");
        return ExitCode::FAILURE;
    }

    tracing::info!(
        bind_addr = %config.server.bind_addr(),
        mmdb_path = %config.mmdb.path.display(),
        update_mode = %config.update_mode(),
        log_level = %config.logging.level,
        log_format = %config.logging.format,
        "starting rugeo server"
    );

    if let Err(err) = serve_until(config, wait_for_shutdown_signal()).await {
        tracing::error!(error = %err, "rugeo server exited with error");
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

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let updater_handle = spawn_updater_task(mmdb_store.clone(), config.mmdb.clone(), shutdown_rx);

    let app = build_router(AppState::new(geo_engine, mmdb_store));
    tracing::info!(
        %local_addr,
        update_mode = %config.update_mode(),
        "http server listening"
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
        tracing::error!(error = %err, "mmdb updater background task panicked during shutdown");
    }

    serve_result?;
    tracing::info!("rugeo server stopped gracefully");
    Ok(())
}

async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %err, "failed to listen for SIGINT/Ctrl-C signal");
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
                tracing::error!(error = %err, "failed to install SIGTERM signal handler");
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

    tracing::info!(
        signal,
        "received shutdown signal, initiating graceful shutdown"
    );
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
            tracing::debug!(request_id = 1, "debug event");
            tracing::info!(endpoint = "/health", status = 200, "info event");
            tracing::warn!(reason = "degraded", "warn event");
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
            !compact.contains("debug event"),
            "info filter dropped debug"
        );
        assert!(compact.contains("info event"), "compact output: {compact}");
        assert!(compact.contains("warn event"), "compact output: {compact}");

        let pretty = capture_log_output(&LoggingConfig {
            level: "warn".to_owned(),
            format: LogFormat::Pretty,
        });
        assert!(!pretty.contains("info event"), "warn filter dropped info");
        assert!(pretty.contains("warn event"), "pretty output: {pretty}");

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
    }
}
