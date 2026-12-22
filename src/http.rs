//! Axum HTTP router, shared application state, and REST API handlers for `rugeo`.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{Request, Response, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use jiff::{Timestamp, tz::TimeZone};
use tower_http::classify::ServerErrorsFailureClass;
use tower_http::trace::TraceLayer;
use tracing::Span;

use crate::config::NonPublicIpConfig;
use crate::error::{AppError, AppResult};
use crate::geo::{GeoEngine, GeoLookupResult};
use crate::mmdb::MmdbStore;
use crate::model::{GeoLookupResponse, HealthResponse, IpLookupResponse};

const MAX_REFLECTED_INPUT_LEN: usize = 64;

/// Shared application state injected into HTTP route handlers.
#[derive(Debug, Clone)]
pub struct AppState {
    geo_engine: Arc<GeoEngine>,
    mmdb_store: MmdbStore,
    non_public_time_zone: TimeZone,
    non_public_location: Arc<GeoLookupResult>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync + 'static>() {}
    assert_send_sync::<AppState>();
};

impl AppState {
    /// Creates a new [`AppState`] combining the offline geo engine and lock-free MMDB store.
    #[must_use]
    pub fn new(geo_engine: Arc<GeoEngine>, mmdb_store: MmdbStore) -> Self {
        Self::with_non_public_ip(geo_engine, mmdb_store, NonPublicIpConfig::default())
            .expect("valid default location")
    }

    pub fn with_non_public_ip(
        geo_engine: Arc<GeoEngine>,
        mmdb_store: MmdbStore,
        config: NonPublicIpConfig,
    ) -> AppResult<Self> {
        config.validate_time_zone()?;
        let location = geo_engine.lookup_geo(config.lat, config.lon)?;
        Ok(Self {
            geo_engine,
            mmdb_store,
            non_public_time_zone: config.time_zone,
            non_public_location: Arc::new(location),
        })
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
        .make_span_with(|request: &Request<Body>| {
            tracing::info_span!(
                "http_request",
                method = %request.method(),
                uri = %request.uri(),
            )
        })
        .on_request(|_request: &Request<Body>, _span: &Span| {
            tracing::debug!("收到 HTTP 请求");
        })
        .on_response(
            |response: &Response<Body>, latency: Duration, _span: &Span| {
                tracing::info!(
                    status = response.status().as_u16(),
                    latency_ms = latency.as_millis(),
                    "HTTP 请求处理完成"
                );
            },
        )
        .on_failure(
            |error: ServerErrorsFailureClass, latency: Duration, _span: &Span| {
                tracing::error!(
                    classification = %error,
                    latency_ms = latency.as_millis(),
                    "HTTP 请求处理失败"
                );
            },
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

    if !is_public_ip(ip) {
        let location = &state.non_public_location;
        let zone = &state.non_public_time_zone;
        let offset = zone.to_offset(Timestamp::now());
        let utc_offset = if offset.seconds() % 3600 == 0 {
            format!("UTC{:+}", offset.seconds() / 3600)
        } else {
            format!("UTC{offset}")
        };
        return Ok(Json(IpLookupResponse {
            ip: ip.to_string(),
            time_zone: zone.iana_name().map(str::to_owned),
            utc_offset: Some(utc_offset),
            lat: Some(location.lat),
            lon: Some(location.lon),
            country_code: location.country_code.clone(),
            country_name_en: location.country_name_en.clone(),
            country_name_zh: location.country_name_zh.clone(),
        }));
    }

    let Some(record) = state.mmdb_store.lookup_ip(ip.to_canonical())? else {
        tracing::debug!(%ip, "MMDB 未命中该 IP 记录");
        return Err(AppError::NotFound(format!(
            "no geolocation record found for ip {ip}"
        )));
    };

    let (lat, lon) = match record.coordinates {
        Some((lat, lon)) => (Some(lat), Some(lon)),
        None => (None, None),
    };

    // Enrich missing MMDB timezone via offline GeoEngine when valid coordinates exist.
    let time_zone = match record.time_zone {
        Some(tz) => Some(tz),
        None => record.coordinates.and_then(|(lat, lon)| {
            let enriched = state.geo_engine.lookup_timezone(lat, lon);
            if let Some(ref tz) = enriched {
                tracing::debug!(
                    %ip,
                    lat,
                    lon,
                    time_zone = %tz,
                    "MMDB 记录缺少时区，已通过离线引擎补齐"
                );
            }
            enriched
        }),
    };

    let has_any_field = lat.is_some()
        || lon.is_some()
        || record.country_code.is_some()
        || record.country_name_en.is_some()
        || record.country_name_zh.is_some()
        || time_zone.is_some();

    if !has_any_field {
        tracing::debug!(%ip, "MMDB 记录不包含有效地理字段，返回未命中");
        return Err(AppError::NotFound(format!(
            "no geolocation record found for ip {ip}"
        )));
    }

    tracing::debug!(
        %ip,
        country_code = ?record.country_code,
        time_zone = ?time_zone,
        "IP 地理信息查询成功"
    );

    Ok(Json(IpLookupResponse {
        ip: ip.to_string(),
        utc_offset: None,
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
    tracing::debug!(
        lat,
        lon,
        country_code = ?result.country_code,
        time_zone = ?result.time_zone,
        "经纬度地理信息反查成功"
    );
    Ok(Json(result.into()))
}

async fn handle_health(State(state): State<AppState>) -> (StatusCode, Json<HealthResponse>) {
    let info = state.mmdb_store.health_info();
    let (status_code, status) = if info.loaded {
        tracing::debug!(update_mode = %info.update_mode, "健康检查通过");
        (StatusCode::OK, "ok")
    } else {
        tracing::warn!(
            update_mode = %info.update_mode,
            "健康检查返回降级状态：MMDB 数据库尚未加载"
        );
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
    tracing::debug!("请求路径未匹配任何路由");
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

// Global unicast ranges with exceptions from the IANA special-purpose registries.
fn is_public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(addr) => {
            !addr.is_private()
                && !addr.is_loopback()
                && !addr.is_link_local()
                && !addr.is_documentation()
                && !matches!(
                    addr.octets(),
                    [0 | 224..=255, ..]
                        | [100, 64..=127, ..]
                        | [192, 0, 0, 0..=8 | 11..=255]
                        | [192, 88, 99, _]
                        | [198, 18 | 19, ..]
                )
        }
        IpAddr::V6(addr) => match addr.segments() {
            [0x64, 0xff9b, 0, 0, 0, 0, ..] => true,
            [0x2001, 1, 0, 0, 0, 0, 0, 1..=3]
            | [0x2001, 3 | 0x20..=0x3f, ..]
            | [0x2001, 4, 0x112, ..] => true,
            [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002, ..] | [0x3fff, 0..=0xfff, ..] => false,
            [0x2000..=0x3fff, ..] => true,
            _ => false,
        },
    }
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
    fn public_addresses_outside_special_ranges_still_use_mmdb() {
        for ip in [
            "100.63.255.255",
            "100.128.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "192.0.0.9",
            "192.0.0.10",
            "2001:1::1",
            "2001:3::1",
            "64:ff9b::808:808",
        ] {
            assert!(is_public_ip(ip.parse().unwrap()), "{ip}");
        }
    }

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
