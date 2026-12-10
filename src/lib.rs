//! Core configuration, error handling, geolocation engine, HTTP API, MMDB store/updater, and response models for `rugeo`.

pub mod config;
pub mod error;
pub mod geo;
pub mod http;
pub mod iso_country;
pub mod mmdb;
pub mod model;
pub mod updater;

pub use config::{
    CONFIG_ENV_VAR, Config, DEFAULT_CONFIG_PATH, LogFormat, LoggingConfig, MmdbConfig,
    MmdbUpdateConfig, ServerConfig, UpdateMode, resolve_config_path, resolve_config_path_from_env,
};
pub use error::{AppError, AppResult};
pub use geo::{GeoEngine, GeoLookupResult};
pub use http::{AppState, build_router};
pub use iso_country::{CountryNames, lookup_country, lookup_country_en, lookup_country_zh};
pub use mmdb::{MmdbHealthInfo, MmdbLookup, MmdbSnapshot, MmdbStore};
pub use model::{ErrorResponse, GeoLookupResponse, HealthResponse, IpLookupResponse};
pub use updater::{MmdbUpdater, spawn_updater_task};
