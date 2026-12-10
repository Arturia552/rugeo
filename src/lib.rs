//! Core configuration, error handling, and response models for the `rugeo` service.

pub mod config;
pub mod error;
pub mod model;

pub use config::{
    CONFIG_ENV_VAR, Config, DEFAULT_CONFIG_PATH, LogFormat, LoggingConfig, MmdbConfig,
    MmdbUpdateConfig, ServerConfig, UpdateMode, resolve_config_path, resolve_config_path_from_env,
};
pub use error::{AppError, AppResult};
pub use model::{ErrorResponse, GeoLookupResponse, HealthResponse, IpLookupResponse};
