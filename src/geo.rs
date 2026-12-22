//! Thread-safe offline reverse geolocation and timezone lookup engine.
//!
//! Combines `country-boundaries` (offline ISO country polygons) with `tzf-rs`
//! (`DefaultFinder`) so a single [`GeoEngine`] instance can be shared across HTTP
//! handlers via `std::sync::Arc`.

use std::fmt;
use std::time::Instant;

use country_boundaries::{BOUNDARIES_ODBL_360X180, CountryBoundaries, LatLon};
use serde::{Deserialize, Serialize};
use tzf_rs::DefaultFinder;

use crate::error::AppError;
use crate::iso_country::lookup_country;
use crate::model::GeoLookupResponse;

/// Minimum valid WGS-84 latitude in degrees.
const MIN_LAT: f64 = -90.0;
/// Maximum valid WGS-84 latitude in degrees.
const MAX_LAT: f64 = 90.0;
/// Minimum valid WGS-84 longitude in degrees.
const MIN_LON: f64 = -180.0;
/// Maximum valid WGS-84 longitude in degrees.
const MAX_LON: f64 = 180.0;

/// Result of a reverse coordinate lookup for `(lat, lon)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeoLookupResult {
    pub lat: f64,
    pub lon: f64,
    pub country_code: Option<String>,
    pub country_name_en: Option<String>,
    pub country_name_zh: Option<String>,
    pub time_zone: Option<String>,
}

impl From<GeoLookupResult> for GeoLookupResponse {
    fn from(result: GeoLookupResult) -> Self {
        Self {
            lat: result.lat,
            lon: result.lon,
            country_code: result.country_code,
            country_name_en: result.country_name_en,
            country_name_zh: result.country_name_zh,
            time_zone: result.time_zone,
        }
    }
}

/// Thread-safe offline reverse geolocation and timezone engine shareable via `Arc`.
///
/// Public methods take coordinates in `(lat, lon)` order. Internally, `tzf-rs`
/// (`DefaultFinder::get_tz_name`) expects `(lon, lat)` order and this engine performs
/// that ordering conversion consistently on every timezone lookup.
pub struct GeoEngine {
    boundaries: CountryBoundaries,
    tz_finder: DefaultFinder,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync + 'static>() {}
    assert_send_sync::<GeoEngine>();
};

impl fmt::Debug for GeoEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeoEngine")
            .field("tz_data_version", &self.tz_finder.data_version())
            .finish_non_exhaustive()
    }
}

impl GeoEngine {
    /// Initializes the offline country boundary index and bundled `tzf-rs` timezone finder.
    ///
    /// Construction expands the bundled polygon indices and is relatively expensive; build
    /// once at startup and share via `Arc<GeoEngine>`.
    ///
    /// # Errors
    /// Returns [`AppError::Internal`] if the bundled `country-boundaries` dataset fails to decode.
    pub fn new() -> Result<Self, AppError> {
        let started = Instant::now();
        tracing::info!("开始加载离线国家边界与时区引擎");

        let boundaries =
            CountryBoundaries::from_reader(BOUNDARIES_ODBL_360X180).map_err(|err| {
                tracing::error!(error = %err, "加载离线国家边界数据集失败");
                AppError::Internal(format!("failed to load country boundaries dataset: {err}"))
            })?;
        let tz_finder = DefaultFinder::new();

        tracing::info!(
            tz_data_version = tz_finder.data_version(),
            elapsed_ms = started.elapsed().as_millis(),
            "离线国家边界与时区引擎加载完成"
        );

        Ok(Self {
            boundaries,
            tz_finder,
        })
    }

    /// Resolves country metadata and IANA timezone for a `(lat, lon)` coordinate pair.
    ///
    /// Coordinates are validated as finite numbers within `lat` in `[-90, 90]` and `lon` in
    /// `[-180, 180]`. Country boundaries are queried via `country-boundaries` to extract a
    /// two-letter ISO 3166-1 alpha-2 code and bilingual names; timezone lookup calls `tzf-rs`
    /// in `(lon, lat)` order.
    ///
    /// Partial hits (such as open-ocean points with a nautical timezone but no country) succeed
    /// with missing fields set to `None`.
    ///
    /// # Errors
    /// - Returns [`AppError::InvalidCoordinates`] when `lat` or `lon` is non-finite or out of range.
    /// - Returns [`AppError::NotFound`] when neither a country nor a timezone matches the point.
    pub fn lookup_geo(&self, lat: f64, lon: f64) -> Result<GeoLookupResult, AppError> {
        validate_coordinates(lat, lon)?;

        let position =
            LatLon::new(lat, lon).map_err(|err| AppError::InvalidCoordinates(err.to_string()))?;
        let ids = self.boundaries.ids(position);
        let country_code = extract_iso_country_code(&ids);
        let time_zone = self.lookup_timezone_unchecked(lat, lon);

        assemble_geo_result(lat, lon, country_code, time_zone)
    }

    /// Resolves only the IANA timezone name for `(lat, lon)`, for direct reuse when enriching
    /// IP lookup records that include coordinates without a timezone.
    ///
    /// Internally queries `tzf-rs` using `(lon, lat)` parameter order.
    /// Returns `None` if `lat` or `lon` is non-finite, out of range (`[-90, 90]` / `[-180, 180]`),
    /// or not covered by any timezone polygon.
    #[must_use]
    pub fn lookup_timezone(&self, lat: f64, lon: f64) -> Option<String> {
        validate_coordinates(lat, lon).ok()?;
        self.lookup_timezone_unchecked(lat, lon)
    }

    fn lookup_timezone_unchecked(&self, lat: f64, lon: f64) -> Option<String> {
        // tzf-rs expects (longitude, latitude) parameter order.
        let tz = self.tz_finder.get_tz_name(lon, lat);
        if tz.is_empty() {
            None
        } else {
            Some(tz.to_owned())
        }
    }
}

pub(crate) fn validate_coordinates(lat: f64, lon: f64) -> Result<(), AppError> {
    if !lat.is_finite() {
        return Err(AppError::InvalidCoordinates(
            "lat must be a finite number".to_owned(),
        ));
    }
    if !lon.is_finite() {
        return Err(AppError::InvalidCoordinates(
            "lon must be a finite number".to_owned(),
        ));
    }
    if !(MIN_LAT..=MAX_LAT).contains(&lat) {
        return Err(AppError::InvalidCoordinates(format!(
            "lat {lat} must be within [{MIN_LAT}, {MAX_LAT}]"
        )));
    }
    if !(MIN_LON..=MAX_LON).contains(&lon) {
        return Err(AppError::InvalidCoordinates(format!(
            "lon {lon} must be within [{MIN_LON}, {MAX_LON}]"
        )));
    }
    Ok(())
}

fn is_iso_alpha2(code: &str) -> bool {
    let bytes = code.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1].is_ascii_alphabetic()
}

fn extract_iso_country_code(ids: &[&str]) -> Option<String> {
    // country-boundaries orders matching region IDs from smallest to largest,
    // so the first exact two-letter ASCII code is the most specific ISO country/region.
    if let Some(code) = ids.iter().copied().find(|id| is_iso_alpha2(id)) {
        return Some(code.to_ascii_uppercase());
    }

    // Fallback: if only ISO 3166-2 subdivision codes (e.g. "US-TX") appear, use their prefix.
    ids.iter()
        .filter_map(|id| id.split_once('-').map(|(prefix, _)| prefix))
        .find(|prefix| is_iso_alpha2(prefix))
        .map(str::to_ascii_uppercase)
}

fn assemble_geo_result(
    lat: f64,
    lon: f64,
    country_code: Option<String>,
    time_zone: Option<String>,
) -> Result<GeoLookupResult, AppError> {
    if country_code.is_none() && time_zone.is_none() {
        tracing::debug!(lat, lon, "该经纬度未匹配到国家或时区");
        return Err(AppError::NotFound(format!(
            "no country or timezone found for coordinates ({lat}, {lon})"
        )));
    }

    let (country_name_en, country_name_zh) = country_code
        .as_deref()
        .and_then(lookup_country)
        .map_or((None, None), |names| {
            (Some(names.en.to_owned()), Some(names.zh.to_owned()))
        });

    tracing::trace!(
        lat,
        lon,
        country_code = ?country_code,
        time_zone = ?time_zone,
        "离线地理引擎反查完成"
    );

    Ok(GeoLookupResult {
        lat,
        lon,
        country_code,
        country_name_en,
        country_name_zh,
        time_zone,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, LazyLock};
    use std::thread;

    use super::*;

    static ENGINE: LazyLock<Arc<GeoEngine>> =
        LazyLock::new(|| Arc::new(GeoEngine::new().expect("initialize GeoEngine")));

    fn engine() -> Arc<GeoEngine> {
        Arc::clone(&ENGINE)
    }

    #[test]
    fn land_coordinates_return_country_bilingual_names_and_timezone() {
        let eng = engine();
        let cases = [
            (
                "Beijing",
                39.9289,
                116.3883,
                "CN",
                "China",
                "中国",
                "Asia/Shanghai",
            ),
            (
                "Shanghai",
                31.1139,
                121.3547,
                "CN",
                "China",
                "中国",
                "Asia/Shanghai",
            ),
            (
                "US Central",
                34.4200,
                -97.8674,
                "US",
                "United States",
                "美国",
                "America/Chicago",
            ),
            (
                "Japan Kanto",
                36.4432,
                139.4382,
                "JP",
                "Japan",
                "日本",
                "Asia/Tokyo",
            ),
            (
                "UK",
                52.0152,
                -0.9671,
                "GB",
                "United Kingdom",
                "英国",
                "Europe/London",
            ),
            (
                "Hong Kong",
                22.3173,
                114.1594,
                "HK",
                "Hong Kong",
                "中国香港",
                "Asia/Hong_Kong",
            ),
        ];

        for (label, lat, lon, code, en, zh, tz) in cases {
            let result = eng
                .lookup_geo(lat, lon)
                .unwrap_or_else(|err| panic!("{label} lookup failed: {err}"));
            assert_eq!(result.lat, lat, "{label} lat");
            assert_eq!(result.lon, lon, "{label} lon");
            assert_eq!(result.country_code.as_deref(), Some(code), "{label} code");
            assert_eq!(result.country_name_en.as_deref(), Some(en), "{label} en");
            assert_eq!(result.country_name_zh.as_deref(), Some(zh), "{label} zh");
            assert_eq!(result.time_zone.as_deref(), Some(tz), "{label} time_zone");

            let response: GeoLookupResponse = result.clone().into();
            assert_eq!(response.lat, result.lat);
            assert_eq!(response.lon, result.lon);
            assert_eq!(response.country_code, result.country_code);
            assert_eq!(response.country_name_en, result.country_name_en);
            assert_eq!(response.country_name_zh, result.country_name_zh);
            assert_eq!(response.time_zone, result.time_zone);
        }
    }

    #[test]
    fn open_ocean_returns_partial_hit_with_timezone_only() {
        let eng = engine();

        let gulf_of_guinea = eng
            .lookup_geo(0.0, 0.0)
            .expect("Gulf of Guinea should return partial hit");
        assert_eq!(gulf_of_guinea.lat, 0.0);
        assert_eq!(gulf_of_guinea.lon, 0.0);
        assert_eq!(gulf_of_guinea.country_code, None);
        assert_eq!(gulf_of_guinea.country_name_en, None);
        assert_eq!(gulf_of_guinea.country_name_zh, None);
        assert_eq!(gulf_of_guinea.time_zone.as_deref(), Some("Etc/GMT"));

        let pacific = eng
            .lookup_geo(0.0, -140.0)
            .expect("Central Pacific should return partial hit");
        assert_eq!(pacific.country_code, None);
        assert_eq!(pacific.country_name_en, None);
        assert_eq!(pacific.country_name_zh, None);
        assert!(
            pacific
                .time_zone
                .as_deref()
                .is_some_and(|tz| tz.starts_with("Etc/GMT")),
            "expected nautical timezone in Central Pacific, got {:?}",
            pacific.time_zone
        );
    }

    #[test]
    fn boundary_coordinates_are_accepted_without_validation_error() {
        let eng = engine();
        let boundary_points = [
            (90.0, 0.0),
            (-90.0, 0.0),
            (0.0, 180.0),
            (0.0, -180.0),
            (90.0, 180.0),
            (-90.0, -180.0),
            (90.0, -180.0),
            (-90.0, 180.0),
            (0.0, 0.0),
            (-0.0, -0.0),
        ];

        for (lat, lon) in boundary_points {
            match eng.lookup_geo(lat, lon) {
                Ok(result) => {
                    assert_eq!(result.lat, lat);
                    assert_eq!(result.lon, lon);
                    assert!(
                        result.country_code.is_some() || result.time_zone.is_some(),
                        "Ok result at ({lat}, {lon}) must have country or timezone"
                    );
                    if result.country_code.is_none() {
                        assert_eq!(result.country_name_en, None);
                        assert_eq!(result.country_name_zh, None);
                    }
                }
                Err(AppError::NotFound(_)) => {}
                Err(other) => {
                    panic!("boundary point ({lat}, {lon}) returned unexpected error: {other}");
                }
            }
        }
    }

    #[test]
    fn invalid_coordinates_fail_validation() {
        let eng = engine();
        let invalid_points = [
            (f64::NAN, 0.0),
            (0.0, f64::NAN),
            (f64::NAN, f64::NAN),
            (f64::INFINITY, 0.0),
            (f64::NEG_INFINITY, 0.0),
            (0.0, f64::INFINITY),
            (0.0, f64::NEG_INFINITY),
            (90.0001, 0.0),
            (-90.0001, 0.0),
            (0.0, 180.0001),
            (0.0, -180.0001),
            (91.0, 181.0),
            (-91.0, -181.0),
        ];

        for (lat, lon) in invalid_points {
            let err = eng
                .lookup_geo(lat, lon)
                .expect_err(&format!("expected InvalidCoordinates for ({lat}, {lon})"));
            assert!(
                matches!(err, AppError::InvalidCoordinates(_)),
                "expected InvalidCoordinates for ({lat}, {lon}), got {err:?}"
            );
            assert_eq!(
                eng.lookup_timezone(lat, lon),
                None,
                "expected None timezone for invalid ({lat}, {lon})"
            );
        }
    }

    #[test]
    fn lookup_timezone_respects_lon_lat_order_and_reuses_validation() {
        let eng = engine();

        // Swapping (lat, lon) = (52.0152, -0.9671) into tzf-rs would land in the Indian Ocean
        // instead of the UK, verifying the (lon, lat) conversion.
        assert_eq!(
            eng.lookup_timezone(52.0152, -0.9671).as_deref(),
            Some("Europe/London")
        );
        assert_eq!(
            eng.lookup_timezone(39.9289, 116.3883).as_deref(),
            Some("Asia/Shanghai")
        );
        assert_eq!(eng.lookup_timezone(0.0, 0.0).as_deref(), Some("Etc/GMT"));
        assert_eq!(eng.lookup_timezone(f64::NAN, 116.3883), None);
        assert_eq!(eng.lookup_timezone(95.0, 0.0), None);
        assert_eq!(eng.lookup_timezone(0.0, -181.0), None);
    }

    #[test]
    fn complete_miss_and_partial_hit_assembly_semantics() {
        let miss = assemble_geo_result(0.0, 0.0, None, None)
            .expect_err("complete miss must return NotFound");
        assert!(matches!(miss, AppError::NotFound(_)));

        let country_only = assemble_geo_result(31.23, 121.47, Some("CN".to_owned()), None)
            .expect("country-only partial hit must succeed");
        assert_eq!(country_only.country_code.as_deref(), Some("CN"));
        assert_eq!(country_only.country_name_en.as_deref(), Some("China"));
        assert_eq!(country_only.country_name_zh.as_deref(), Some("中国"));
        assert_eq!(country_only.time_zone, None);

        let unknown_code =
            assemble_geo_result(0.0, 0.0, Some("ZZ".to_owned()), Some("Etc/GMT".to_owned()))
                .expect("unknown ISO code should keep code and leave names None");
        assert_eq!(unknown_code.country_code.as_deref(), Some("ZZ"));
        assert_eq!(unknown_code.country_name_en, None);
        assert_eq!(unknown_code.country_name_zh, None);
        assert_eq!(unknown_code.time_zone.as_deref(), Some("Etc/GMT"));
    }

    #[test]
    fn extract_iso_country_code_handles_subdivisions_and_case() {
        assert_eq!(
            extract_iso_country_code(&["US-TX", "US"]).as_deref(),
            Some("US")
        );
        assert_eq!(
            extract_iso_country_code(&["CN-SH", "CN"]).as_deref(),
            Some("CN")
        );
        assert_eq!(
            extract_iso_country_code(&["HK", "CN"]).as_deref(),
            Some("HK")
        );
        assert_eq!(extract_iso_country_code(&["us-ca"]).as_deref(), Some("US"));
        assert_eq!(extract_iso_country_code(&["123", "A-1"]), None);
        assert_eq!(extract_iso_country_code(&[]), None);
    }

    #[test]
    fn engine_is_shareable_across_threads_via_arc() {
        let shared = engine();
        let handles: Vec<_> = [
            (39.9289, 116.3883, Some("CN"), Some("Asia/Shanghai")),
            (36.4432, 139.4382, Some("JP"), Some("Asia/Tokyo")),
            (0.0, 0.0, None, Some("Etc/GMT")),
        ]
        .into_iter()
        .map(|(lat, lon, expected_code, expected_tz)| {
            let eng = Arc::clone(&shared);
            thread::spawn(move || {
                let res = eng.lookup_geo(lat, lon).expect("concurrent lookup");
                assert_eq!(res.country_code.as_deref(), expected_code);
                assert_eq!(res.time_zone.as_deref(), expected_tz);
                assert_eq!(eng.lookup_timezone(lat, lon).as_deref(), expected_tz);
            })
        })
        .collect();

        for handle in handles {
            handle.join().expect("worker thread panicked");
        }
    }
}
