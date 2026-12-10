//! Axum HTTP router, shared application state, and REST API handlers for `rugeo`.

use std::net::IpAddr;
use std::sync::Arc;

use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use tower_http::LatencyUnit;
use tower_http::trace::{DefaultMakeSpan, DefaultOnFailure, DefaultOnResponse, TraceLayer};
use tracing::Level;

use crate::error::{AppError, AppResult};
use crate::geo::GeoEngine;
use crate::mmdb::MmdbStore;
use crate::model::{GeoLookupResponse, HealthResponse, IpLookupResponse};

const MAX_REFLECTED_INPUT_LEN: usize = 64;

/// Shared application state injected into HTTP route handlers.
#[derive(Debug, Clone)]
pub struct AppState {
    geo_engine: Arc<GeoEngine>,
    mmdb_store: MmdbStore,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync + 'static>() {}
    assert_send_sync::<AppState>();
};

impl AppState {
    /// Creates a new [`AppState`] combining the offline geo engine and lock-free MMDB store.
    #[must_use]
    pub fn new(geo_engine: Arc<GeoEngine>, mmdb_store: MmdbStore) -> Self {
        Self {
            geo_engine,
            mmdb_store,
        }
    }

    /// Returns a reference to the offline reverse geolocation and timezone engine.
    #[must_use]
    pub fn geo_engine(&self) -> &GeoEngine {
        &self.geo_engine
    }

    /// Returns a reference to the lock-free MMDB store.
    #[must_use]
    pub fn mmdb_store(&self) -> &MmdbStore {
        &self.mmdb_store
    }
}

/// Builds the Axum [`Router`] with `/v1/ip`, `/v1/geo`, `/health`, JSON 404 fallback,
/// and structured HTTP request tracing.
///
/// Intentionally mounts no authentication, rate-limiting, or CORS middleware.
pub fn build_router(state: AppState) -> Router {
    let trace_layer = TraceLayer::new_for_http()
        .make_span_with(DefaultMakeSpan::new().level(Level::INFO))
        .on_response(
            DefaultOnResponse::new()
                .level(Level::INFO)
                .latency_unit(LatencyUnit::Millis),
        )
        .on_failure(
            DefaultOnFailure::new()
                .level(Level::ERROR)
                .latency_unit(LatencyUnit::Millis),
        );

    Router::new()
        .route("/v1/ip", get(handle_ip_lookup))
        .route("/v1/geo", get(handle_geo_lookup))
        .route("/health", get(handle_health))
        .fallback(handle_not_found)
        .with_state(state)
        .layer(trace_layer)
}

async fn handle_ip_lookup(
    State(state): State<AppState>,
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> AppResult<Json<IpLookupResponse>> {
    let pairs = extract_query_pairs(query)?;
    let ip = parse_ip_query(&pairs)?;

    let record = state
        .mmdb_store
        .lookup_ip(ip)?
        .ok_or_else(|| AppError::NotFound(format!("no geolocation record found for ip {ip}")))?;

    let (lat, lon) = match record.coordinates {
        Some((lat, lon)) => (Some(lat), Some(lon)),
        None => (None, None),
    };

    // Enrich missing MMDB timezone via offline GeoEngine when valid coordinates exist.
    let time_zone = match record.time_zone {
        Some(tz) => Some(tz),
        None => record
            .coordinates
            .and_then(|(lat, lon)| state.geo_engine.lookup_timezone(lat, lon)),
    };

    let has_any_field = lat.is_some()
        || lon.is_some()
        || record.country_code.is_some()
        || record.country_name_en.is_some()
        || record.country_name_zh.is_some()
        || time_zone.is_some();

    if !has_any_field {
        return Err(AppError::NotFound(format!(
            "no geolocation record found for ip {ip}"
        )));
    }

    Ok(Json(IpLookupResponse {
        ip: ip.to_string(),
        lat,
        lon,
        country_code: record.country_code,
        country_name_en: record.country_name_en,
        country_name_zh: record.country_name_zh,
        time_zone,
    }))
}

async fn handle_geo_lookup(
    State(state): State<AppState>,
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> AppResult<Json<GeoLookupResponse>> {
    let pairs = extract_query_pairs(query)?;
    let (lat, lon) = parse_geo_query(&pairs)?;
    let result = state.geo_engine.lookup_geo(lat, lon)?;
    Ok(Json(result.into()))
}

async fn handle_health(State(state): State<AppState>) -> (StatusCode, Json<HealthResponse>) {
    let info = state.mmdb_store.health_info();
    let (status_code, status) = if info.loaded {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "degraded")
    };

    let response = HealthResponse {
        status: status.to_owned(),
        mmdb_loaded: info.loaded,
        update_mode: info.update_mode,
        mmdb_updated_at: info.mmdb_updated_at_rfc3339(),
    };

    (status_code, Json(response))
}

async fn handle_not_found() -> AppError {
    AppError::NotFound("route not found".to_owned())
}

fn extract_query_pairs(
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> AppResult<Vec<(String, String)>> {
    query
        .map(|Query(pairs)| pairs)
        .map_err(|err| AppError::BadRequest(format!("invalid query string: {}", err.body_text())))
}

fn extract_required_param<'a>(pairs: &'a [(String, String)], name: &str) -> AppResult<&'a str> {
    let mut found: Option<&'a str> = None;
    for (key, value) in pairs {
        if key == name {
            if found.is_some() {
                return Err(AppError::BadRequest(format!(
                    "duplicate query parameter '{name}'"
                )));
            }
            found = Some(value.as_str());
        }
    }
    found.ok_or_else(|| AppError::BadRequest(format!("missing required query parameter '{name}'")))
}

fn parse_ip_query(pairs: &[(String, String)]) -> AppResult<IpAddr> {
    let raw = extract_required_param(pairs, "ip")?;
    if raw.is_empty() {
        return Err(AppError::InvalidIp(
            "query parameter 'ip' must not be empty".to_owned(),
        ));
    }
    raw.parse::<IpAddr>().map_err(|_| {
        if raw.len() <= MAX_REFLECTED_INPUT_LEN {
            AppError::InvalidIp(format!("invalid IP address '{raw}'"))
        } else {
            AppError::InvalidIp("invalid IP address".to_owned())
        }
    })
}

fn parse_geo_query(pairs: &[(String, String)]) -> AppResult<(f64, f64)> {
    let lat_raw = extract_required_param(pairs, "lat")?;
    let lon_raw = extract_required_param(pairs, "lon")?;
    let lat = parse_coordinate(lat_raw, "lat")?;
    let lon = parse_coordinate(lon_raw, "lon")?;
    Ok((lat, lon))
}

fn parse_coordinate(raw: &str, name: &str) -> AppResult<f64> {
    if raw.is_empty() {
        return Err(AppError::InvalidCoordinates(format!(
            "query parameter '{name}' must not be empty"
        )));
    }
    raw.parse::<f64>().map_err(|_| {
        if raw.len() <= MAX_REFLECTED_INPUT_LEN {
            AppError::InvalidCoordinates(format!(
                "invalid {name} coordinate '{raw}': expected a finite number"
            ))
        } else {
            AppError::InvalidCoordinates(format!(
                "invalid {name} coordinate: expected a finite number"
            ))
        }
    })
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    #[test]
    fn parse_ip_query_handles_valid_missing_duplicate_and_invalid() {
        let v4 = parse_ip_query(&[("ip".to_owned(), "8.8.8.8".to_owned())]).expect("valid ipv4");
        assert_eq!(v4, IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)));

        let v6 = parse_ip_query(&[
            ("other".to_owned(), "ignored".to_owned()),
            ("ip".to_owned(), "2400:3200::1".to_owned()),
        ])
        .expect("valid ipv6");
        assert_eq!(
            v6,
            IpAddr::V6("2400:3200::1".parse::<Ipv6Addr>().expect("parse ipv6"))
        );

        assert!(matches!(parse_ip_query(&[]), Err(AppError::BadRequest(_))));
        assert!(matches!(
            parse_ip_query(&[
                ("ip".to_owned(), "8.8.8.8".to_owned()),
                ("ip".to_owned(), "1.1.1.1".to_owned()),
            ]),
            Err(AppError::BadRequest(_))
        ));
        assert!(matches!(
            parse_ip_query(&[("ip".to_owned(), String::new())]),
            Err(AppError::InvalidIp(_))
        ));
        assert!(matches!(
            parse_ip_query(&[("ip".to_owned(), "not-an-ip".to_owned())]),
            Err(AppError::InvalidIp(_))
        ));
        assert!(matches!(
            parse_ip_query(&[("ip".to_owned(), "8.8.8.8:80".to_owned())]),
            Err(AppError::InvalidIp(_))
        ));
    }

    #[test]
    fn parse_geo_query_handles_valid_missing_duplicate_and_non_numeric() {
        let (lat, lon) = parse_geo_query(&[
            ("lat".to_owned(), "39.9289".to_owned()),
            ("lon".to_owned(), "116.3883".to_owned()),
        ])
        .expect("valid coords");
        assert_eq!(lat, 39.9289);
        assert_eq!(lon, 116.3883);

        assert!(matches!(
            parse_geo_query(&[("lon".to_owned(), "116.3883".to_owned())]),
            Err(AppError::BadRequest(_))
        ));
        assert!(matches!(
            parse_geo_query(&[("lat".to_owned(), "39.9289".to_owned())]),
            Err(AppError::BadRequest(_))
        ));
        assert!(matches!(
            parse_geo_query(&[
                ("lat".to_owned(), "10".to_owned()),
                ("lat".to_owned(), "20".to_owned()),
                ("lon".to_owned(), "30".to_owned()),
            ]),
            Err(AppError::BadRequest(_))
        ));
        assert!(matches!(
            parse_geo_query(&[
                ("lat".to_owned(), "abc".to_owned()),
                ("lon".to_owned(), "30".to_owned()),
            ]),
            Err(AppError::InvalidCoordinates(_))
        ));
        assert!(matches!(
            parse_geo_query(&[
                ("lat".to_owned(), String::new()),
                ("lon".to_owned(), "30".to_owned()),
            ]),
            Err(AppError::InvalidCoordinates(_))
        ));
    }
}
