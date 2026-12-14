//! The one error type HTTP handlers return.

use std::borrow::Cow;

use axum::Json;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use tokio::task_local;

task_local! {
    /// `METHOD /path` of the request being served; set by [`label_request`].
    static REQUEST: String;
}

/// Names the request in the log lines of the [`ApiError`]s answered under it:
/// `.layer(axum::middleware::from_fn(label_request))`. For servers without a
/// `tower_http::trace::TraceLayer`, whose request span names it already. The
/// path only, so the query string never reaches the log.
pub async fn label_request(request: Request, next: Next) -> Response {
    let label = format!("{} {}", request.method(), request.uri().path());
    REQUEST.scope(label, next.run(request)).await
}

/// Responder for `tower_http::catch_panic::CatchPanicLayer`: log the cause,
/// answer with a generic 500 that leaks nothing.
pub fn panic_response(err: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let detail = err
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| err.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload");
    tracing::error!(panic = %detail, "handler panicked");
    ApiError::internal("internal server error").into_response()
}

/// An HTTP error: the status and the message the client sees.
///
/// [`IntoResponse`] renders it as `{"error": "<message>"}` and logs it: 500 at
/// `error`, other 5xx at `warn`, 4xx at `debug`.
#[derive(Debug, Clone)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self { status, message: message.into() }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, message)
    }

    pub fn unprocessable_entity(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, message)
    }

    pub fn too_many_requests(message: impl Into<String>) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }

    pub fn bad_gateway(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, message)
    }

    pub fn service_unavailable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, message)
    }

    pub fn gateway_timeout(message: impl Into<String>) -> Self {
        Self::new(StatusCode::GATEWAY_TIMEOUT, message)
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// 500 loudly; the other 5xx are upstreams being down; 4xx are the client's.
fn log_level(status: StatusCode) -> Option<tracing::Level> {
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        Some(tracing::Level::ERROR)
    } else if status.is_server_error() {
        Some(tracing::Level::WARN)
    } else if status.is_client_error() {
        Some(tracing::Level::DEBUG)
    } else {
        None
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status.as_u16();
        let label = REQUEST.try_with(Clone::clone).map(tracing::field::display);
        let request: &dyn tracing::field::Value = if let Ok(label) = &label { label } else { &tracing::field::Empty };
        match log_level(self.status) {
            Some(tracing::Level::ERROR) => {
                tracing::error!(request = request, status = status, error = %self.message, "request failed");
            }
            Some(tracing::Level::WARN) => {
                tracing::warn!(request = request, status = status, error = %self.message, "request failed");
            }
            Some(_) => tracing::debug!(request = request, status = status, error = %self.message, "request rejected"),
            None => {}
        }
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        Self::internal(format!("database error: {e}"))
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self::internal(format!("{e:#}"))
    }
}

/// The `error` field of an [`ApiError`] body, or the body itself when it has none.
pub fn error_message(body: &str) -> Cow<'_, str> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value["error"].as_str().map(str::to_string))
        .map_or_else(|| Cow::Borrowed(body.trim()), Cow::Owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use std::sync::Arc;

    async fn rendered(error: ApiError) -> (StatusCode, String, String) {
        let response = error.into_response();
        let content_type =
            response.headers().get(axum::http::header::CONTENT_TYPE).unwrap().to_str().unwrap().to_string();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, content_type, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn renders_as_json_with_a_single_error_key() {
        let (status, content_type, body) = rendered(ApiError::not_found("project 'x' not found")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(content_type, "application/json");
        assert_eq!(body, r#"{"error":"project 'x' not found"}"#);
    }

    #[test]
    fn constructors_map_to_their_status() {
        let cases = [
            (ApiError::bad_request("m"), StatusCode::BAD_REQUEST),
            (ApiError::unauthorized("m"), StatusCode::UNAUTHORIZED),
            (ApiError::forbidden("m"), StatusCode::FORBIDDEN),
            (ApiError::not_found("m"), StatusCode::NOT_FOUND),
            (ApiError::conflict("m"), StatusCode::CONFLICT),
            (ApiError::payload_too_large("m"), StatusCode::PAYLOAD_TOO_LARGE),
            (ApiError::unprocessable_entity("m"), StatusCode::UNPROCESSABLE_ENTITY),
            (ApiError::too_many_requests("m"), StatusCode::TOO_MANY_REQUESTS),
            (ApiError::internal("m"), StatusCode::INTERNAL_SERVER_ERROR),
            (ApiError::bad_gateway("m"), StatusCode::BAD_GATEWAY),
            (ApiError::service_unavailable("m"), StatusCode::SERVICE_UNAVAILABLE),
            (ApiError::gateway_timeout("m"), StatusCode::GATEWAY_TIMEOUT),
        ];
        for (error, status) in cases {
            assert_eq!(error.status(), status);
            assert_eq!(error.message(), "m");
        }
        assert_eq!(ApiError::new(StatusCode::IM_A_TEAPOT, "m").status(), StatusCode::IM_A_TEAPOT);
    }

    #[test]
    fn display_is_the_message() {
        assert_eq!(ApiError::bad_request("nope").to_string(), "nope");
    }

    #[test]
    fn sqlx_errors_are_internal_with_the_database_message() {
        let error = ApiError::from(sqlx::Error::Protocol("boom".into()));
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.message(), "database error: encountered unexpected or invalid data: boom");
    }

    #[test]
    fn anyhow_errors_are_internal_and_keep_their_causes() {
        let error =
            ApiError::from(anyhow::Error::new(std::io::Error::other("disk full")).context("failed to write env"));
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.message(), "failed to write env: disk full");
    }

    #[test]
    fn only_failures_are_logged() {
        assert_eq!(log_level(StatusCode::OK), None);
        assert_eq!(log_level(StatusCode::INTERNAL_SERVER_ERROR), Some(tracing::Level::ERROR));
        assert_eq!(log_level(StatusCode::NOT_IMPLEMENTED), Some(tracing::Level::WARN));
        assert_eq!(log_level(StatusCode::BAD_GATEWAY), Some(tracing::Level::WARN));
        assert_eq!(log_level(StatusCode::SERVICE_UNAVAILABLE), Some(tracing::Level::WARN));
        assert_eq!(log_level(StatusCode::GATEWAY_TIMEOUT), Some(tracing::Level::WARN));
        assert_eq!(log_level(StatusCode::UNAUTHORIZED), Some(tracing::Level::DEBUG));
        assert_eq!(log_level(StatusCode::NOT_FOUND), Some(tracing::Level::DEBUG));
    }

    #[test]
    fn error_message_reads_the_error_field_or_returns_the_body() {
        assert_eq!(error_message(r#"{"error":"nope"}"#), "nope");
        assert_eq!(error_message("plain text\r\n"), "plain text");
        assert_eq!(
            error_message(r#"{"ok":false,"error":{"message":"nested"}}"#),
            r#"{"ok":false,"error":{"message":"nested"}}"#
        );
        assert_eq!(error_message(""), "");
    }

    /// In-memory sink for `tracing_subscriber::fmt`.
    #[derive(Clone, Default)]
    struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn log_lines_name_the_request() {
        async fn missing() -> Result<(), ApiError> {
            Err(ApiError::not_found("nothing here"))
        }
        async fn broken() -> Result<(), ApiError> {
            Err(ApiError::internal("disk on fire"))
        }
        let buffer = LogBuffer::default();
        // tracing caches per log site, process-wide, whether it is enabled, and
        // whichever thread gets there first decides. A thread-local subscriber
        // loses that race to the tests that run without one, so this is global.
        tracing_subscriber::fmt()
            .with_writer({
                let buffer = buffer.clone();
                move || buffer.clone()
            })
            .with_env_filter(tracing_subscriber::EnvFilter::new("litebin_common::error=debug"))
            .with_ansi(false)
            .try_init()
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

        let _ = ApiError::internal("off the request path").into_response();
        runtime.block_on(async {
            let app = axum::Router::new()
                .route("/missing", axum::routing::get(missing))
                .route("/broken", axum::routing::post(broken))
                .layer(axum::middleware::from_fn(label_request));
            for (method, path) in [("GET", "/missing?token=secret"), ("POST", "/broken")] {
                let request = Request::builder().method(method).uri(path).body(axum::body::Body::empty()).unwrap();
                let _ = tower::ServiceExt::oneshot(app.clone(), request).await;
            }
        });

        let lines = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert!(lines.contains("request failed status=500 error=off the request path"), "{lines}");
        assert!(
            lines.contains(
                "ERROR litebin_common::error: request failed request=POST /broken status=500 error=disk on fire"
            ),
            "{lines}"
        );
        let rejected = lines.lines().find(|line| line.contains("request=GET /missing")).unwrap();
        assert!(
            rejected.contains(
                "DEBUG litebin_common::error: request rejected request=GET /missing status=404 error=nothing here"
            ),
            "{rejected}"
        );
        assert!(!rejected.contains("secret"), "the query string must not be logged: {rejected}");
    }
}
