//! Flat JSON response DTOs shared across geo lookup, health, and error endpoints.

use serde::{Deserialize, Serialize};

use crate::config::UpdateMode;

/// Flat JSON response for IP geolocation lookups.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpLookupResponse {
    pub ip: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub utc_offset: Option<String>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub country_code: Option<String>,
    pub country_name_en: Option<String>,
    pub country_name_zh: Option<String>,
    pub time_zone: Option<String>,
}

/// Flat JSON response for reverse coordinate geolocation lookups.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeoLookupResponse {
    pub lat: f64,
    pub lon: f64,
    pub country_code: Option<String>,
    pub country_name_en: Option<String>,
    pub country_name_zh: Option<String>,
    pub time_zone: Option<String>,
}

/// Flat JSON response for service health checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub mmdb_loaded: bool,
    pub update_mode: UpdateMode,
    pub mmdb_updated_at: Option<String>,
}

/// Flat JSON response for HTTP error payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
    pub message: String,
}

impl ErrorResponse {
    /// Creates an error response payload from an error code and human-readable message.
    #[must_use]
    pub fn new(error: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::Value;

    use super::*;

    fn object_keys(value: &Value) -> BTreeSet<String> {
        let map = value
            .as_object()
            .expect("serialized DTO must be a JSON object");
        for (key, val) in map {
            assert!(
                !val.is_object() && !val.is_array(),
                "DTO field '{key}' must stay flat, got {val}"
            );
        }
        map.keys().cloned().collect()
    }

    #[test]
    fn ip_lookup_response_matches_flat_contract() {
        let dto = IpLookupResponse {
            ip: "8.8.8.8".to_owned(),
            utc_offset: None,
            lat: Some(37.751),
            lon: Some(-97.822),
            country_code: Some("US".to_owned()),
            country_name_en: Some("United States".to_owned()),
            country_name_zh: Some("美国".to_owned()),
            time_zone: Some("America/Chicago".to_owned()),
        };

        let value = serde_json::to_value(&dto).expect("serialize IpLookupResponse");
        let expected: BTreeSet<String> = [
            "ip",
            "lat",
            "lon",
            "country_code",
            "country_name_en",
            "country_name_zh",
            "time_zone",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(object_keys(&value), expected);

        let decoded: IpLookupResponse =
            serde_json::from_value(value).expect("deserialize IpLookupResponse");
        assert_eq!(decoded, dto);
    }

    #[test]
    fn geo_lookup_response_matches_flat_contract() {
        let dto = GeoLookupResponse {
            lat: 31.2304,
            lon: 121.4737,
            country_code: Some("CN".to_owned()),
            country_name_en: Some("China".to_owned()),
            country_name_zh: Some("中国".to_owned()),
            time_zone: Some("Asia/Shanghai".to_owned()),
        };

        let value = serde_json::to_value(&dto).expect("serialize GeoLookupResponse");
        let expected: BTreeSet<String> = [
            "lat",
            "lon",
            "country_code",
            "country_name_en",
            "country_name_zh",
            "time_zone",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(object_keys(&value), expected);

        let decoded: GeoLookupResponse =
            serde_json::from_value(value).expect("deserialize GeoLookupResponse");
        assert_eq!(decoded, dto);
    }

    #[test]
    fn health_response_matches_flat_contract() {
        let dto = HealthResponse {
            status: "ok".to_owned(),
            mmdb_loaded: true,
            update_mode: UpdateMode::MaxmindOfficial,
            mmdb_updated_at: Some("2026-12-10T05:00:00Z".to_owned()),
        };

        let value = serde_json::to_value(&dto).expect("serialize HealthResponse");
        let expected: BTreeSet<String> =
            ["status", "mmdb_loaded", "update_mode", "mmdb_updated_at"]
                .into_iter()
                .map(str::to_owned)
                .collect();
        assert_eq!(object_keys(&value), expected);
        assert_eq!(value["update_mode"], "maxmind_official");

        let decoded: HealthResponse =
            serde_json::from_value(value).expect("deserialize HealthResponse");
        assert_eq!(decoded, dto);
    }

    #[test]
    fn error_response_matches_flat_contract() {
        let dto = ErrorResponse::new("invalid_ip", "invalid IP address");

        let value = serde_json::to_value(&dto).expect("serialize ErrorResponse");
        let expected: BTreeSet<String> = ["error", "message"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(object_keys(&value), expected);
        assert_eq!(value["error"], "invalid_ip");
        assert_eq!(value["message"], "invalid IP address");
    }
}
