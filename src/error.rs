//! Unified application error type and flat JSON HTTP error responses.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use thiserror::Error;

use crate::model::ErrorResponse;

/// Convenience result alias using [`AppError`].
pub type AppResult<T> = Result<T, AppError>;

/// Unified error type shared across configuration, geo lookup, updater, and HTTP handlers.
#[must_use]
#[derive(Debug, Error)]
pub enum AppError {
    /// Generic malformed request parameter or syntax error (HTTP 400).
    #[error("bad request: {0}")]
    BadRequest(String),

    /// Invalid IP address input (HTTP 400).
    #[error("invalid ip address: {0}")]
    InvalidIp(String),

    /// Invalid latitude or longitude input (HTTP 400).
    #[error("invalid coordinates: {0}")]
    InvalidCoordinates(String),

    /// Requested record or route does not exist (HTTP 404).
    #[error("not found: {0}")]
    NotFound(String),

    /// Required runtime dependency such as MMDB is not ready (HTTP 503).
    #[error("service unavailable: {0}")]
    ServiceUnavailable(String),

    /// Configuration loading, parsing, or validation error (HTTP 500).
    #[error("configuration error: {0}")]
    Config(String),

    /// MMDB read, decode, or update error (HTTP 500).
    #[error("mmdb error: {0}")]
    Mmdb(String),

    /// Filesystem or transport I/O error (HTTP 500).
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Unexpected internal error (HTTP 500).
    #[error("internal error: {0}")]
    Internal(String),
}

const _: () = {
    const fn assert_error_bounds<T: std::error::Error + Send + Sync + 'static>() {}
    assert_error_bounds::<AppError>();
};

impl AppError {
    /// Returns the HTTP status code mapped to this error variant.
    #[must_use]
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) | Self::InvalidIp(_) | Self::InvalidCoordinates(_) => {
                StatusCode::BAD_REQUEST
            }
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Config(_) | Self::Mmdb(_) | Self::Io(_) | Self::Internal(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }

    /// Returns the stable machine-readable error code for JSON error payloads.
    #[must_use]
    pub fn error_code(&self) -> &'static str {
        match self {
            Self::BadRequest(_) => "bad_request",
            Self::InvalidIp(_) => "invalid_ip",
            Self::InvalidCoordinates(_) => "invalid_coordinates",
            Self::NotFound(_) => "not_found",
            Self::ServiceUnavailable(_) => "service_unavailable",
            Self::Config(_) | Self::Mmdb(_) | Self::Io(_) | Self::Internal(_) => "internal_error",
        }
    }

    /// Returns the safe client-facing error message without leaking internal 500 details.
    #[must_use]
    pub fn client_message(&self) -> String {
        match self {
            Self::BadRequest(msg)
            | Self::InvalidIp(msg)
            | Self::InvalidCoordinates(msg)
            | Self::NotFound(msg)
            | Self::ServiceUnavailable(msg) => {
                let trimmed = msg.trim();
                if trimmed.is_empty() {
                    self.error_code().replace('_', " ")
                } else {
                    trimmed.to_owned()
                }
            }
            Self::Config(_) | Self::Mmdb(_) | Self::Io(_) | Self::Internal(_) => {
                "internal server error".to_owned()
            }
        }
    }

    /// Converts this error into the flat [`ErrorResponse`] DTO.
    #[must_use]
    pub fn to_error_response(&self) -> ErrorResponse {
        ErrorResponse::new(self.error_code(), self.client_message())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        match status {
            StatusCode::INTERNAL_SERVER_ERROR => {
                tracing::error!(
                    status = status.as_u16(),
                    error_code = self.error_code(),
                    error = %self,
                    "请求处理失败，发生服务端内部错误"
                );
            }
            StatusCode::SERVICE_UNAVAILABLE => {
                tracing::warn!(
                    status = status.as_u16(),
                    error_code = self.error_code(),
                    error = %self,
                    "请求处理失败，服务当前不可用"
                );
            }
            _ => {
                tracing::debug!(
                    status = status.as_u16(),
                    error_code = self.error_code(),
                    error = %self,
                    "请求返回客户端错误"
                );
            }
        }

        (status, Json(self.to_error_response())).into_response()
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use axum::routing::get;
    use http_body_util::BodyExt;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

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

    fn assert_flat_error_json(json: &Value, expected_error: &str, expected_message: &str) {
        let obj = json.as_object().expect("error body must be a JSON object");
        assert_eq!(obj.len(), 2, "error body must only have error and message");
        assert_eq!(
            obj.get("error").and_then(Value::as_str),
            Some(expected_error)
        );
        assert_eq!(
            obj.get("message").and_then(Value::as_str),
            Some(expected_message)
        );
    }

    #[tokio::test]
    async fn client_and_unavailable_errors_map_to_expected_flat_json() {
        let cases = [
            (
                AppError::BadRequest("missing lat parameter".to_owned()),
                StatusCode::BAD_REQUEST,
                "bad_request",
                "missing lat parameter",
            ),
            (
                AppError::InvalidIp("not-an-ip".to_owned()),
                StatusCode::BAD_REQUEST,
                "invalid_ip",
                "not-an-ip",
            ),
            (
                AppError::InvalidCoordinates("lat must be within -90..=90".to_owned()),
                StatusCode::BAD_REQUEST,
                "invalid_coordinates",
                "lat must be within -90..=90",
            ),
            (
                AppError::NotFound("no record for 127.0.0.1".to_owned()),
                StatusCode::NOT_FOUND,
                "not_found",
                "no record for 127.0.0.1",
            ),
            (
                AppError::ServiceUnavailable("mmdb database is not loaded".to_owned()),
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "mmdb database is not loaded",
            ),
        ];

        for (err, expected_status, expected_code, expected_message) in cases {
            let (status, content_type, json) = read_json_response(err.into_response()).await;
            assert_eq!(status, expected_status);
            assert!(
                content_type.starts_with("application/json"),
                "unexpected content-type: {content_type}"
            );
            assert_flat_error_json(&json, expected_code, expected_message);
        }
    }

    #[tokio::test]
    async fn internal_errors_map_to_500_without_leaking_details() {
        let cases = [
            AppError::Config("secret license_key=abc123 failed".to_owned()),
            AppError::Mmdb("corrupt header at /srv/private/db.mmdb".to_owned()),
            AppError::from(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "/etc/secret",
            )),
            AppError::Internal("db pointer panic detail".to_owned()),
        ];

        for err in cases {
            let (status, content_type, json) = read_json_response(err.into_response()).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert!(
                content_type.starts_with("application/json"),
                "unexpected content-type: {content_type}"
            );
            assert_flat_error_json(&json, "internal_error", "internal server error");
        }
    }

    #[test]
    fn empty_client_message_falls_back_to_readable_error_code() {
        let err = AppError::InvalidIp("   ".to_owned());
        assert_eq!(err.client_message(), "invalid ip");
    }

    #[tokio::test]
    async fn axum_router_renders_app_error_response() {
        async fn fail_not_found() -> AppResult<Json<Value>> {
            Err(AppError::NotFound("ip not found".to_owned()))
        }

        async fn fail_unavailable() -> AppResult<Json<Value>> {
            Err(AppError::ServiceUnavailable("mmdb unavailable".to_owned()))
        }

        let app = Router::new()
            .route("/not-found", get(fail_not_found))
            .route("/unavailable", get(fail_unavailable));

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/not-found")
                    .body(Body::empty())
                    .expect("build request"),
            )
            .await
            .expect("service call");
        let (status, _, json) = read_json_response(resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_flat_error_json(&json, "not_found", "ip not found");

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/unavailable")
                    .body(Body::empty())
                    .expect("build request"),
            )
            .await
            .expect("service call");
        let (status, _, json) = read_json_response(resp).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_flat_error_json(&json, "service_unavailable", "mmdb unavailable");
    }
}
