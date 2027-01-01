use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

pub struct ApiError(pub StatusCode, pub &'static str);
pub type Result<T> = std::result::Result<T, ApiError>;

pub const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND, "Transfer or link unavailable");
pub const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST, "Invalid manifest or chunk length");
pub const BUSY: ApiError = ApiError(StatusCode::TOO_MANY_REQUESTS, "Transfer service is busy");
pub const CONFLICT: ApiError = ApiError(
    StatusCode::CONFLICT,
    "Some chunks still need to be uploaded",
);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.0, Json(json!({ "error": self.1 }))).into_response();
        if self.0 == StatusCode::TOO_MANY_REQUESTS {
            response
                .headers_mut()
                .insert("retry-after", axum::http::HeaderValue::from_static("1"));
        }
        response
    }
}

pub fn internal(error: impl std::fmt::Display) -> ApiError {
    tracing::error!(%error, "storage or service operation failed");
    ApiError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Transfer service encountered an error",
    )
}
