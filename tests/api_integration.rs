//! End-to-end integration tests for `rugeo` HTTP endpoints, error semantics,
//! proxy header isolation, partial hits, hot swaps, and graceful shutdown.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use jiff::Timestamp;
use jiff::tz::{TimeZone, offset};
use rugeo::config::NonPublicIpConfig;
use rugeo::{
    AppState, GeoEngine, GeoLookupResponse, HealthResponse, IpLookupResponse, MmdbConfig,
    MmdbStore, UpdateMode, build_router, spawn_updater_task,
};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tower::ServiceExt;

static GEO_ENGINE: LazyLock<Arc<GeoEngine>> =
    LazyLock::new(|| Arc::new(GeoEngine::new().expect("initialize GeoEngine")));

fn geo_engine() -> Arc<GeoEngine> {
    Arc::clone(&GEO_ENGINE)
}

async fn read_json_response(response: Response) -> (StatusCode, String, Value) {
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect response body")
        .to_bytes();
    let json: Value = serde_json::from_slice(&bytes).expect("parse JSON response body");
    (status, content_type, json)
}

fn assert_flat_keys(json: &Value, expected_keys: &[&str]) {
    let obj = json.as_object().expect("response body must be JSON object");
    for (key, value) in obj {
        assert!(
            !value.is_object() && !value.is_array(),
            "field '{key}' must remain flat, got {value}"
        );
    }
    let actual: BTreeSet<String> = obj.keys().cloned().collect();
    let expected: BTreeSet<String> = expected_keys.iter().map(|k| (*k).to_owned()).collect();
    assert_eq!(actual, expected, "unexpected JSON keys in {json}");
}

fn assert_flat_error(json: &Value, expected_code: &str) {
    assert_flat_keys(json, &["error", "message"]);
    assert_eq!(
        json.get("error").and_then(Value::as_str),
        Some(expected_code),
        "unexpected error code in {json}"
    );
    let message = json
        .get("message")
        .and_then(Value::as_str)
        .expect("message must be a string");
    assert!(
        !message.trim().is_empty(),
        "error message must not be empty in {json}"
    );
}

fn assert_no_cors_headers(response: &Response) {
    for name in response.headers().keys() {
        assert!(
            !name.as_str().starts_with("access-control-"),
            "unexpected CORS header '{name}' on response"
        );
    }
}

async fn send_get(app: &Router, uri: &str) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(uri)
                .body(Body::empty())
                .expect("build GET request"),
        )
        .await
        .expect("service call")
}

fn fixture_v1_mmdb() -> Vec<u8> {
    mmdb_fixture::Builder::new("GeoLite2-City", 1_700_000_000)
        // Full IPv4 record.
        .insert_ipv4(
            Ipv4Addr::new(8, 8, 8, 8),
            32,
            mmdb_fixture::CityRecord {
                country_code: Some("US"),
                country_name_en: Some("United States"),
                country_name_zh: Some("美国"),
                time_zone: Some("America/Chicago"),
                latitude: Some(37.751),
                longitude: Some(-97.822),
            },
        )
        // IPv6 record missing time_zone with valid Beijing coordinates for GeoEngine fallback.
        .insert_ipv6(
            "2400:3200::1".parse::<Ipv6Addr>().expect("valid ipv6"),
            128,
            mmdb_fixture::CityRecord {
                country_code: Some("CN"),
                country_name_en: Some("China"),
                country_name_zh: Some("中国"),
                time_zone: None,
                latitude: Some(39.9289),
                longitude: Some(116.3883),
            },
        )
        // IPv6 record with explicit MMDB time_zone that must not be overwritten by GeoEngine.
        .insert_ipv6(
            "2001:4860:4860::8888"
                .parse::<Ipv6Addr>()
                .expect("valid ipv6"),
            128,
            mmdb_fixture::CityRecord {
                country_code: Some("US"),
                country_name_en: Some("United States"),
                country_name_zh: Some("美国"),
                time_zone: Some("America/Los_Angeles"),
                latitude: Some(39.9289),
                longitude: Some(116.3883),
            },
        )
        // Partial hit: country code & EN name only, no zh-CN, no coordinates, no time_zone.
        .insert_ipv4(
            Ipv4Addr::new(8, 8, 4, 10),
            32,
            mmdb_fixture::CityRecord {
                country_code: Some("JP"),
                country_name_en: Some("Japan"),
                country_name_zh: None,
                time_zone: None,
                latitude: None,
                longitude: None,
            },
        )
        // Partial hit: open-ocean coordinates only (no country, no MMDB time_zone -> GeoEngine enriches Etc/GMT).
        .insert_ipv4(
            Ipv4Addr::new(8, 8, 4, 20),
            32,
            mmdb_fixture::CityRecord {
                country_code: None,
                country_name_en: None,
                country_name_zh: None,
                time_zone: None,
                latitude: Some(0.0),
                longitude: Some(0.0),
            },
        )
        // Partial hit: time_zone only.
        .insert_ipv4(
            Ipv4Addr::new(8, 8, 4, 30),
            32,
            mmdb_fixture::CityRecord {
                country_code: None,
                country_name_en: None,
                country_name_zh: None,
                time_zone: Some("UTC"),
                latitude: None,
                longitude: None,
            },
        )
        // Empty record: exists in trie but carries zero geolocation fields -> must return 404.
        .insert_ipv4(
            Ipv4Addr::new(8, 8, 4, 40),
            32,
            mmdb_fixture::CityRecord::default(),
        )
        // Loopback entry used to prove TCP peer IP is never read when query param is missing.
        .insert_ipv4(
            Ipv4Addr::LOCALHOST,
            32,
            mmdb_fixture::CityRecord {
                country_code: Some("ZZ"),
                country_name_en: Some("Loopback"),
                country_name_zh: None,
                time_zone: Some("UTC"),
                latitude: None,
                longitude: None,
            },
        )
        .build()
}

fn fixture_v2_mmdb() -> Vec<u8> {
    mmdb_fixture::Builder::new("GeoIP2-City", 1_720_000_000)
        .insert_ipv4(
            Ipv4Addr::new(8, 8, 8, 8),
            32,
            mmdb_fixture::CityRecord {
                country_code: Some("DE"),
                country_name_en: Some("Germany"),
                country_name_zh: Some("德国"),
                time_zone: Some("Europe/Berlin"),
                latitude: Some(50.1109),
                longitude: Some(8.6821),
            },
        )
        .build()
}

fn build_test_app(store: MmdbStore) -> Router {
    build_router(AppState::new(geo_engine(), store))
}

#[test]
fn with_non_public_ip_requires_an_iana_time_zone() {
    let build = |time_zone| {
        AppState::with_non_public_ip(
            geo_engine(),
            MmdbStore::new(UpdateMode::StaticLocal),
            NonPublicIpConfig {
                time_zone,
                ..Default::default()
            },
        )
    };

    assert!(matches!(
        build(TimeZone::fixed(offset(8))),
        Err(rugeo::AppError::Config(_))
    ));
    build(TimeZone::get("Asia/Tokyo").unwrap()).expect("accept a named IANA time zone");
}

#[tokio::test]
async fn non_public_ips_use_the_default_zone_without_mmdb() {
    let app = build_test_app(MmdbStore::new(UpdateMode::StaticLocal));
    for ip in [
        "10.0.0.1",
        "172.31.255.255",
        "192.168.1.1",
        "127.0.0.1",
        "169.254.1.1",
        "100.64.0.1",
        "0.0.0.0",
        "224.0.0.1",
        "255.255.255.255",
        "192.0.2.1",
        "198.18.0.1",
        "::",
        "::1",
        "fd00::1",
        "fe80::1",
        "ff02::1",
        "2001:db8::1",
        "::ffff:192.168.1.1",
    ] {
        let (status, _, json) =
            read_json_response(send_get(&app, &format!("/v1/ip?ip={ip}")).await).await;
        assert_eq!(status, StatusCode::OK, "{ip}");
        assert_eq!(
            json,
            serde_json::json!({
                "ip": ip, "time_zone": "Asia/Shanghai", "utc_offset": "UTC+8",
                "lat": 31.2304, "lon": 121.4737, "country_code": "CN",
                "country_name_en": "China", "country_name_zh": "中国"
            })
        );
    }
}

#[tokio::test]
async fn non_public_zone_overrides_loopback_record_but_not_public_ips() {
    let store = MmdbStore::from_bytes(fixture_v1_mmdb(), UpdateMode::StaticLocal).unwrap();
    let config = rugeo::Config::from_toml_str(
        "[non_public_ip]\nlat = 27.7172\nlon = 85.3240\ntime_zone = 'Asia/Kathmandu'",
    )
    .unwrap();
    let app = build_router(
        AppState::with_non_public_ip(geo_engine(), store, config.non_public_ip).unwrap(),
    );
    let (status, _, json) = read_json_response(send_get(&app, "/v1/ip?ip=127.0.0.1").await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["time_zone"], "Asia/Kathmandu");
    assert_eq!(json["utc_offset"], "UTC+05:45");
    assert_eq!(json["country_code"], "NP");
    assert_eq!(json["lat"], 27.7172);
    assert_eq!(json["lon"], 85.324);
    let (status, _, json) =
        read_json_response(send_get(&app, "/v1/ip?ip=::ffff:8.8.8.8").await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["time_zone"], "America/Chicago");
    assert!(json.get("utc_offset").is_none());
}

#[tokio::test]
async fn ip_lookup_full_hit_and_timezone_enrichment() {
    let store =
        MmdbStore::from_bytes(fixture_v1_mmdb(), UpdateMode::StaticLocal).expect("load v1 mmdb");
    let app = build_test_app(store);

    // 1. Full IPv4 record.
    let (status, content_type, json) =
        read_json_response(send_get(&app, "/v1/ip?ip=8.8.8.8").await).await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type.starts_with("application/json"));
    assert_flat_keys(
        &json,
        &[
            "ip",
            "lat",
            "lon",
            "country_code",
            "country_name_en",
            "country_name_zh",
            "time_zone",
        ],
    );
    let dto: IpLookupResponse = serde_json::from_value(json).expect("decode IpLookupResponse");
    assert_eq!(dto.ip, "8.8.8.8");
    assert_eq!(dto.lat, Some(37.751));
    assert_eq!(dto.lon, Some(-97.822));
    assert_eq!(dto.country_code.as_deref(), Some("US"));
    assert_eq!(dto.country_name_en.as_deref(), Some("United States"));
    assert_eq!(dto.country_name_zh.as_deref(), Some("美国"));
    assert_eq!(dto.time_zone.as_deref(), Some("America/Chicago"));

    // 2. IPv6 record missing time_zone is enriched via GeoEngine::lookup_timezone.
    for uri in [
        "/v1/ip?ip=2400%3A3200%3A%3A1",
        "/v1/ip?ip=2400:3200:0:0:0:0:0:1",
    ] {
        let (status, _, json) = read_json_response(send_get(&app, uri).await).await;
        assert_eq!(status, StatusCode::OK, "uri {uri}");
        let dto: IpLookupResponse = serde_json::from_value(json).expect("decode IpLookupResponse");
        assert_eq!(dto.ip, "2400:3200::1");
        assert_eq!(dto.lat, Some(39.9289));
        assert_eq!(dto.lon, Some(116.3883));
        assert_eq!(dto.country_code.as_deref(), Some("CN"));
        assert_eq!(dto.country_name_en.as_deref(), Some("China"));
        assert_eq!(dto.country_name_zh.as_deref(), Some("中国"));
        assert_eq!(dto.time_zone.as_deref(), Some("Asia/Shanghai"));
    }

    // 3. Existing MMDB time_zone is preserved without being overwritten by GeoEngine.
    let (status, _, json) =
        read_json_response(send_get(&app, "/v1/ip?ip=2001:4860:4860::8888").await).await;
    assert_eq!(status, StatusCode::OK);
    let dto: IpLookupResponse = serde_json::from_value(json).expect("decode IpLookupResponse");
    assert_eq!(dto.ip, "2001:4860:4860::8888");
    assert_eq!(dto.time_zone.as_deref(), Some("America/Los_Angeles"));
}

#[tokio::test]
async fn ip_lookup_partial_hits_and_404_distinction() {
    let store =
        MmdbStore::from_bytes(fixture_v1_mmdb(), UpdateMode::StaticLocal).expect("load v1 mmdb");
    let app = build_test_app(store);

    // Partial hit: country code and EN name only.
    let (status, _, json) = read_json_response(send_get(&app, "/v1/ip?ip=8.8.4.10").await).await;
    assert_eq!(status, StatusCode::OK);
    assert_flat_keys(
        &json,
        &[
            "ip",
            "lat",
            "lon",
            "country_code",
            "country_name_en",
            "country_name_zh",
            "time_zone",
        ],
    );
    let jp: IpLookupResponse = serde_json::from_value(json).expect("decode partial JP");
    assert_eq!(jp.ip, "8.8.4.10");
    assert_eq!(jp.lat, None);
    assert_eq!(jp.lon, None);
    assert_eq!(jp.country_code.as_deref(), Some("JP"));
    assert_eq!(jp.country_name_en.as_deref(), Some("Japan"));
    assert_eq!(jp.country_name_zh, None);
    assert_eq!(jp.time_zone, None);

    // Partial hit: coordinates only, enriched with nautical timezone via GeoEngine.
    let (status, _, json) = read_json_response(send_get(&app, "/v1/ip?ip=8.8.4.20").await).await;
    assert_eq!(status, StatusCode::OK);
    let ocean: IpLookupResponse = serde_json::from_value(json).expect("decode partial ocean");
    assert_eq!(ocean.lat, Some(0.0));
    assert_eq!(ocean.lon, Some(0.0));
    assert_eq!(ocean.country_code, None);
    assert_eq!(ocean.country_name_en, None);
    assert_eq!(ocean.country_name_zh, None);
    assert_eq!(ocean.time_zone.as_deref(), Some("Etc/GMT"));

    // Partial hit: time_zone only.
    let (status, _, json) = read_json_response(send_get(&app, "/v1/ip?ip=8.8.4.30").await).await;
    assert_eq!(status, StatusCode::OK);
    let tz_only: IpLookupResponse = serde_json::from_value(json).expect("decode tz-only");
    assert_eq!(tz_only.lat, None);
    assert_eq!(tz_only.lon, None);
    assert_eq!(tz_only.country_code, None);
    assert_eq!(tz_only.time_zone.as_deref(), Some("UTC"));

    // Empty MMDB record (all geolocation fields null) -> 404.
    let (status, _, json) = read_json_response(send_get(&app, "/v1/ip?ip=8.8.4.40").await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_flat_error(&json, "not_found");

    // Unmapped IP -> 404.
    let (status, _, json) = read_json_response(send_get(&app, "/v1/ip?ip=9.9.9.9").await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_flat_error(&json, "not_found");

    // IPv6 query against an IPv4-only MMDB -> 404 (not 500).
    let v4_only_bytes = mmdb_fixture::Builder::new_ipv4_only("GeoLite2-City", 1_700_000_000)
        .insert_ipv4(
            Ipv4Addr::new(8, 8, 8, 8),
            32,
            mmdb_fixture::CityRecord {
                country_code: Some("US"),
                ..Default::default()
            },
        )
        .build();
    let v4_only_app = build_test_app(
        MmdbStore::from_bytes(v4_only_bytes, UpdateMode::StaticLocal).expect("load v4-only db"),
    );
    let (status, _, json) =
        read_json_response(send_get(&v4_only_app, "/v1/ip?ip=2400:3200::1").await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_flat_error(&json, "not_found");
}

#[tokio::test]
async fn ip_lookup_400_error_semantics() {
    let store =
        MmdbStore::from_bytes(fixture_v1_mmdb(), UpdateMode::StaticLocal).expect("load v1 mmdb");
    let app = build_test_app(store);

    let cases = [
        ("/v1/ip", "bad_request"),
        ("/v1/ip?other=8.8.8.8", "bad_request"),
        ("/v1/ip?ip=8.8.8.8&ip=1.1.1.1", "bad_request"),
        ("/v1/ip?ip=", "invalid_ip"),
        ("/v1/ip?ip=%20%20", "invalid_ip"),
        ("/v1/ip?ip=not-an-ip", "invalid_ip"),
        ("/v1/ip?ip=999.999.999.999", "invalid_ip"),
        ("/v1/ip?ip=8.8.8.8:8080", "invalid_ip"),
        ("/v1/ip?ip=8.8.8.8/24", "invalid_ip"),
        ("/v1/ip?ip=%208.8.8.8", "invalid_ip"),
    ];

    for (uri, expected_code) in cases {
        let (status, content_type, json) = read_json_response(send_get(&app, uri).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "uri {uri}");
        assert!(
            content_type.starts_with("application/json"),
            "uri {uri} content-type: {content_type}"
        );
        assert_flat_error(&json, expected_code);
    }
}

#[tokio::test]
async fn ip_lookup_ignores_proxy_headers_and_peer_source_ip() {
    let store =
        MmdbStore::from_bytes(fixture_v1_mmdb(), UpdateMode::StaticLocal).expect("load v1 mmdb");
    let app = build_test_app(store);

    // 1. Missing ?ip= with every common proxy header populated -> still 400 bad_request.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/ip")
        .header("x-forwarded-for", "8.8.8.8, 1.1.1.1")
        .header("x-real-ip", "8.8.8.8")
        .header("forwarded", "for=8.8.8.8;proto=https")
        .header("cf-connecting-ip", "8.8.8.8")
        .header("true-client-ip", "8.8.8.8")
        .body(Body::empty())
        .expect("build request");
    let (status, _, json) = read_json_response(app.clone().oneshot(req).await.expect("call")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_flat_error(&json, "bad_request");

    // 2. Explicit ?ip= takes precedence and proxy headers are completely ignored.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/ip?ip=8.8.4.10")
        .header("x-forwarded-for", "8.8.8.8")
        .header("x-real-ip", "8.8.8.8")
        .header("forwarded", "for=8.8.8.8")
        .body(Body::empty())
        .expect("build request");
    let (status, _, json) = read_json_response(app.clone().oneshot(req).await.expect("call")).await;
    assert_eq!(status, StatusCode::OK);
    let dto: IpLookupResponse = serde_json::from_value(json).expect("decode response");
    assert_eq!(dto.ip, "8.8.4.10");
    assert_eq!(dto.country_code.as_deref(), Some("JP"));

    // 3. Unmapped ?ip= with proxy headers pointing to a known IP -> still 404 not_found.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/ip?ip=9.9.9.9")
        .header("x-forwarded-for", "8.8.8.8")
        .header("x-real-ip", "8.8.8.8")
        .body(Body::empty())
        .expect("build request");
    let (status, _, json) = read_json_response(app.clone().oneshot(req).await.expect("call")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_flat_error(&json, "not_found");

    // 4. Real TCP connection from 127.0.0.1 (which IS in fixture_v1_mmdb!) proves peer IP is ignored.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral tcp listener");
    let addr = listener.local_addr().expect("listener local addr");
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                while !*shutdown_rx.borrow() {
                    if shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await
            .expect("serve test app");
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build reqwest client");

    let missing_resp = client
        .get(format!("http://{addr}/v1/ip"))
        .header("x-forwarded-for", "8.8.8.8")
        .header("x-real-ip", "8.8.8.8")
        .header("forwarded", "for=8.8.8.8")
        .send()
        .await
        .expect("send request without ip query");
    assert_eq!(missing_resp.status(), StatusCode::BAD_REQUEST);
    let missing_body: Value =
        serde_json::from_slice(&missing_resp.bytes().await.expect("read body"))
            .expect("parse json");
    assert_flat_error(&missing_body, "bad_request");

    let explicit_resp = client
        .get(format!("http://{addr}/v1/ip?ip=8.8.8.8"))
        .header("x-forwarded-for", "127.0.0.1")
        .header("x-real-ip", "127.0.0.1")
        .send()
        .await
        .expect("send request with explicit ip");
    assert_eq!(explicit_resp.status(), StatusCode::OK);
    let explicit_dto: IpLookupResponse =
        serde_json::from_slice(&explicit_resp.bytes().await.expect("read body"))
            .expect("decode IpLookupResponse");
    assert_eq!(explicit_dto.ip, "8.8.8.8");
    assert_eq!(explicit_dto.country_code.as_deref(), Some("US"));

    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(5), server_handle)
        .await
        .expect("server shuts down in time")
        .expect("server task did not panic");
}

#[tokio::test]
async fn geo_lookup_full_partial_validation_and_boundary_behavior() {
    let store =
        MmdbStore::from_bytes(fixture_v1_mmdb(), UpdateMode::StaticLocal).expect("load v1 mmdb");
    let app = build_test_app(store);

    // 1. Land full hits.
    let land_cases = [
        (
            "/v1/geo?lat=39.9289&lon=116.3883",
            39.9289,
            116.3883,
            "CN",
            "China",
            "中国",
            "Asia/Shanghai",
        ),
        (
            "/v1/geo?lat=34.4200&lon=-97.8674",
            34.4200,
            -97.8674,
            "US",
            "United States",
            "美国",
            "America/Chicago",
        ),
        (
            "/v1/geo?lat=52.0152&lon=-0.9671",
            52.0152,
            -0.9671,
            "GB",
            "United Kingdom",
            "英国",
            "Europe/London",
        ),
        (
            "/v1/geo?lat=22.3173&lon=114.1594",
            22.3173,
            114.1594,
            "HK",
            "Hong Kong",
            "中国香港",
            "Asia/Hong_Kong",
        ),
    ];

    for (uri, lat, lon, code, en, zh, tz) in land_cases {
        let (status, content_type, json) = read_json_response(send_get(&app, uri).await).await;
        assert_eq!(status, StatusCode::OK, "uri {uri}");
        assert!(content_type.starts_with("application/json"));
        assert_flat_keys(
            &json,
            &[
                "lat",
                "lon",
                "country_code",
                "country_name_en",
                "country_name_zh",
                "time_zone",
            ],
        );
        let dto: GeoLookupResponse = serde_json::from_value(json).expect("decode geo response");
        assert_eq!(dto.lat, lat);
        assert_eq!(dto.lon, lon);
        assert_eq!(dto.country_code.as_deref(), Some(code));
        assert_eq!(dto.country_name_en.as_deref(), Some(en));
        assert_eq!(dto.country_name_zh.as_deref(), Some(zh));
        assert_eq!(dto.time_zone.as_deref(), Some(tz));
    }

    // 2. Open ocean partial hits (timezone present, country fields null).
    let (status, _, json) = read_json_response(send_get(&app, "/v1/geo?lat=0&lon=0").await).await;
    assert_eq!(status, StatusCode::OK);
    let gulf: GeoLookupResponse = serde_json::from_value(json).expect("decode gulf");
    assert_eq!(gulf.lat, 0.0);
    assert_eq!(gulf.lon, 0.0);
    assert_eq!(gulf.country_code, None);
    assert_eq!(gulf.country_name_en, None);
    assert_eq!(gulf.country_name_zh, None);
    assert_eq!(gulf.time_zone.as_deref(), Some("Etc/GMT"));

    let (status, _, json) =
        read_json_response(send_get(&app, "/v1/geo?lat=0&lon=-140").await).await;
    assert_eq!(status, StatusCode::OK);
    let pacific: GeoLookupResponse = serde_json::from_value(json).expect("decode pacific");
    assert_eq!(pacific.country_code, None);
    assert_eq!(pacific.country_name_en, None);
    assert_eq!(pacific.country_name_zh, None);
    assert!(
        pacific
            .time_zone
            .as_deref()
            .is_some_and(|tz| tz.starts_with("Etc/GMT")),
        "expected nautical timezone, got {:?}",
        pacific.time_zone
    );

    // 3. Invalid & missing parameters -> 400 with flat error JSON.
    let invalid_cases = [
        ("/v1/geo", "bad_request"),
        ("/v1/geo?lat=39.9289", "bad_request"),
        ("/v1/geo?lon=116.3883", "bad_request"),
        ("/v1/geo?lat=10&lat=20&lon=30", "bad_request"),
        ("/v1/geo?lat=10&lon=20&lon=30", "bad_request"),
        ("/v1/geo?lat=&lon=0", "invalid_coordinates"),
        ("/v1/geo?lat=0&lon=", "invalid_coordinates"),
        ("/v1/geo?lat=abc&lon=0", "invalid_coordinates"),
        ("/v1/geo?lat=0&lon=xyz", "invalid_coordinates"),
        ("/v1/geo?lat=90.0001&lon=0", "invalid_coordinates"),
        ("/v1/geo?lat=-90.0001&lon=0", "invalid_coordinates"),
        ("/v1/geo?lat=0&lon=180.0001", "invalid_coordinates"),
        ("/v1/geo?lat=0&lon=-180.0001", "invalid_coordinates"),
        ("/v1/geo?lat=NaN&lon=0", "invalid_coordinates"),
        ("/v1/geo?lat=0&lon=NaN", "invalid_coordinates"),
        ("/v1/geo?lat=inf&lon=0", "invalid_coordinates"),
        ("/v1/geo?lat=-inf&lon=0", "invalid_coordinates"),
        ("/v1/geo?lat=0&lon=infinity", "invalid_coordinates"),
    ];
    for (uri, expected_code) in invalid_cases {
        let (status, content_type, json) = read_json_response(send_get(&app, uri).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "uri {uri}");
        assert!(content_type.starts_with("application/json"));
        assert_flat_error(&json, expected_code);
    }

    // 4. Valid boundary coordinates must never return 400 or 500; they return either 200 or 404.
    let boundary_uris = [
        "/v1/geo?lat=90&lon=0",
        "/v1/geo?lat=-90&lon=0",
        "/v1/geo?lat=0&lon=180",
        "/v1/geo?lat=0&lon=-180",
        "/v1/geo?lat=-0.0&lon=-0.0",
    ];
    for uri in boundary_uris {
        let (status, _, json) = read_json_response(send_get(&app, uri).await).await;
        match status {
            StatusCode::OK => {
                assert_flat_keys(
                    &json,
                    &[
                        "lat",
                        "lon",
                        "country_code",
                        "country_name_en",
                        "country_name_zh",
                        "time_zone",
                    ],
                );
                let dto: GeoLookupResponse =
                    serde_json::from_value(json).expect("decode boundary geo");
                assert!(
                    dto.country_code.is_some() || dto.time_zone.is_some(),
                    "200 response for {uri} must have country or timezone"
                );
            }
            StatusCode::NOT_FOUND => {
                assert_flat_error(&json, "not_found");
            }
            other => panic!("unexpected status {other} for boundary {uri}: {json}"),
        }
    }
}

#[tokio::test]
async fn health_endpoint_unloaded_degradation_and_hot_swap() {
    // 1. Loaded stores across all three UpdateMode variants.
    for (mode, expected_mode_str) in [
        (UpdateMode::StaticLocal, "static_local"),
        (UpdateMode::CustomUrl, "custom_url"),
        (UpdateMode::MaxmindOfficial, "maxmind_official"),
    ] {
        let store = MmdbStore::from_bytes(fixture_v1_mmdb(), mode).expect("load store");
        let app = build_test_app(store);
        let (status, content_type, json) =
            read_json_response(send_get(&app, "/health").await).await;
        assert_eq!(status, StatusCode::OK);
        assert!(content_type.starts_with("application/json"));
        assert_flat_keys(
            &json,
            &["status", "mmdb_loaded", "update_mode", "mmdb_updated_at"],
        );
        assert_eq!(json["update_mode"], expected_mode_str);
        let health: HealthResponse = serde_json::from_value(json).expect("decode HealthResponse");
        assert_eq!(health.status, "ok");
        assert!(health.mmdb_loaded);
        assert_eq!(health.update_mode, mode);
        let updated_at = health
            .mmdb_updated_at
            .as_deref()
            .expect("loaded store must report mmdb_updated_at");
        updated_at
            .parse::<Timestamp>()
            .expect("mmdb_updated_at must be valid RFC3339");
    }

    // 2. Unloaded store: /health -> 503 degraded, /v1/ip -> 503, /v1/geo -> still 200.
    let unloaded_store = MmdbStore::new(UpdateMode::CustomUrl);
    let unloaded_app = build_test_app(unloaded_store);

    let (status, _, json) = read_json_response(send_get(&unloaded_app, "/health").await).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_flat_keys(
        &json,
        &["status", "mmdb_loaded", "update_mode", "mmdb_updated_at"],
    );
    let degraded: HealthResponse = serde_json::from_value(json).expect("decode degraded health");
    assert_eq!(degraded.status, "degraded");
    assert!(!degraded.mmdb_loaded);
    assert_eq!(degraded.update_mode, UpdateMode::CustomUrl);
    assert_eq!(degraded.mmdb_updated_at, None);

    let (status, _, json) =
        read_json_response(send_get(&unloaded_app, "/v1/ip?ip=8.8.8.8").await).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_flat_error(&json, "service_unavailable");

    let (status, _, json) =
        read_json_response(send_get(&unloaded_app, "/v1/geo?lat=39.9289&lon=116.3883").await).await;
    assert_eq!(status, StatusCode::OK);
    let geo: GeoLookupResponse = serde_json::from_value(json).expect("decode geo while unloaded");
    assert_eq!(geo.country_code.as_deref(), Some("CN"));

    // 3. Hot swap immediately updates served IP lookups without restarting router.
    let store =
        MmdbStore::from_bytes(fixture_v1_mmdb(), UpdateMode::CustomUrl).expect("load v1 mmdb");
    let app = build_test_app(store.clone());

    let (status, _, json) = read_json_response(send_get(&app, "/v1/ip?ip=8.8.8.8").await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["country_code"], "US");

    store
        .reload_from_bytes(fixture_v2_mmdb())
        .expect("hot swap to v2");

    let (status, _, json) = read_json_response(send_get(&app, "/v1/ip?ip=8.8.8.8").await).await;
    assert_eq!(status, StatusCode::OK);
    let swapped: IpLookupResponse = serde_json::from_value(json).expect("decode swapped response");
    assert_eq!(swapped.country_code.as_deref(), Some("DE"));
    assert_eq!(swapped.country_name_en.as_deref(), Some("Germany"));
    assert_eq!(swapped.country_name_zh.as_deref(), Some("德国"));
    assert_eq!(swapped.time_zone.as_deref(), Some("Europe/Berlin"));
}

#[tokio::test]
async fn no_auth_cors_middleware_and_json_404_fallback() {
    let store =
        MmdbStore::from_bytes(fixture_v1_mmdb(), UpdateMode::StaticLocal).expect("load v1 mmdb");
    let app = build_test_app(store);

    // Unauthenticated requests with Origin header succeed and emit no CORS headers.
    for uri in [
        "/health",
        "/v1/ip?ip=8.8.8.8",
        "/v1/geo?lat=39.9289&lon=116.3883",
    ] {
        let req = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header(header::ORIGIN, "https://example.com")
            .body(Body::empty())
            .expect("build request");
        let resp = app.clone().oneshot(req).await.expect("service call");
        assert_eq!(resp.status(), StatusCode::OK, "uri {uri}");
        assert_no_cors_headers(&resp);
    }

    // Preflight OPTIONS is not handled by CORS middleware.
    let preflight = Request::builder()
        .method(Method::OPTIONS)
        .uri("/v1/ip")
        .header(header::ORIGIN, "https://example.com")
        .header("access-control-request-method", "GET")
        .body(Body::empty())
        .expect("build preflight request");
    let resp = app.clone().oneshot(preflight).await.expect("service call");
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_no_cors_headers(&resp);

    // Unknown routes return flat JSON 404.
    for uri in ["/does-not-exist", "/v1/unknown"] {
        let (status, content_type, json) = read_json_response(send_get(&app, uri).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "uri {uri}");
        assert!(content_type.starts_with("application/json"));
        assert_flat_error(&json, "not_found");
    }
}

#[tokio::test]
async fn server_and_updater_shut_down_gracefully() {
    let store =
        MmdbStore::from_bytes(fixture_v1_mmdb(), UpdateMode::StaticLocal).expect("load v1 mmdb");
    let mut mmdb_cfg = MmdbConfig::default();
    mmdb_cfg.update.enabled = false;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral listener");
    let addr = listener.local_addr().expect("local addr");

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let updater_handle = spawn_updater_task(store.clone(), mmdb_cfg, shutdown_rx.clone());
    let app = build_test_app(store);

    let mut server_shutdown_rx = shutdown_rx;
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                while !*server_shutdown_rx.borrow() {
                    if server_shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await
            .expect("axum serve must exit cleanly");
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build client");

    let health_resp = client
        .get(format!("http://{addr}/health"))
        .send()
        .await
        .expect("GET /health");
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health: HealthResponse =
        serde_json::from_slice(&health_resp.bytes().await.expect("read body"))
            .expect("decode HealthResponse");
    assert_eq!(health.status, "ok");
    assert!(health.mmdb_loaded);

    let geo_resp = client
        .get(format!("http://{addr}/v1/geo?lat=39.9289&lon=116.3883"))
        .send()
        .await
        .expect("GET /v1/geo");
    assert_eq!(geo_resp.status(), StatusCode::OK);

    shutdown_tx.send(true).expect("broadcast shutdown");

    tokio::time::timeout(Duration::from_secs(5), server_handle)
        .await
        .expect("HTTP server must stop gracefully")
        .expect("HTTP server task must not panic");
    tokio::time::timeout(Duration::from_secs(5), updater_handle)
        .await
        .expect("updater task must stop gracefully")
        .expect("updater task must not panic");
}

mod mmdb_fixture {
    use std::net::{Ipv4Addr, Ipv6Addr};

    const DATA_SECTION_SEPARATOR_SIZE: usize = 16;
    const METADATA_START_MARKER: &[u8] = b"\xab\xcd\xefMaxMind.com";
    const TYPE_STRING: u8 = 2;
    const TYPE_DOUBLE: u8 = 3;
    const TYPE_UINT16: u8 = 5;
    const TYPE_UINT32: u8 = 6;
    const TYPE_MAP: u8 = 7;
    const TYPE_UINT64: u8 = 9;
    const TYPE_ARRAY: u8 = 11;

    #[derive(Debug, Clone, Default)]
    pub struct CityRecord {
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

    pub struct Builder {
        database_type: String,
        build_epoch: u64,
        ip_version: u16,
        nodes: Vec<[TrieChild; 2]>,
        data_section: Vec<u8>,
    }

    impl Builder {
        pub fn new(database_type: impl Into<String>, build_epoch: u64) -> Self {
            Self::with_ip_version(database_type, build_epoch, 6)
        }

        pub fn new_ipv4_only(database_type: impl Into<String>, build_epoch: u64) -> Self {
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

        pub fn insert_ipv4(mut self, ip: Ipv4Addr, prefix_len: u8, record: CityRecord) -> Self {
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

        pub fn insert_ipv6(mut self, ip: Ipv6Addr, prefix_len: u8, record: CityRecord) -> Self {
            assert_eq!(self.ip_version, 6, "cannot insert ipv6 into ipv4-only db");
            assert!(prefix_len > 0 && prefix_len <= 128);
            let offset = self.append_city_record(&record);
            insert_prefix(&mut self.nodes, u128::from(ip), prefix_len, offset);
            self
        }

        fn append_city_record(&mut self, record: &CityRecord) -> usize {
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

        pub fn build(self) -> Vec<u8> {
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
                    Value::Map(vec![("en", Value::Str("rugeo integration test MMDB"))]),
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
