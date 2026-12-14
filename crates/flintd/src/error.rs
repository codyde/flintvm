//! API errors with a one-line message, a machine code and an actionable hint.

#[derive(Debug, Clone)]
pub struct DaemonError {
    pub status: axum::http::StatusCode,
    pub body: flint_api::ApiErrorBody,
}

impl DaemonError {
    pub fn new(status: axum::http::StatusCode, message: impl Into<String>, code: &str) -> Self {
        Self {
            status,
            body: flint_api::ApiErrorBody::new(message, code),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(axum::http::StatusCode::BAD_REQUEST, message, "bad_request")
    }

    pub fn not_found(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            status: axum::http::StatusCode::NOT_FOUND,
            body: flint_api::ApiErrorBody::new(message, "not_found").with_hint(hint),
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(axum::http::StatusCode::CONFLICT, message, "conflict")
    }

    pub fn unavailable(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            status: axum::http::StatusCode::PRECONDITION_FAILED,
            body: flint_api::ApiErrorBody::new(message, "unavailable").with_hint(hint),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            message,
            "internal",
        )
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.body = self.body.with_hint(hint);
        self
    }
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.body.error)
    }
}

impl std::error::Error for DaemonError {}

impl axum::response::IntoResponse for DaemonError {
    fn into_response(self) -> axum::response::Response {
        (self.status, axum::Json(self.body)).into_response()
    }
}

impl From<crate::store::StoreError> for DaemonError {
    fn from(e: crate::store::StoreError) -> Self {
        DaemonError::internal(e.0)
    }
}

impl From<std::io::Error> for DaemonError {
    fn from(e: std::io::Error) -> Self {
        DaemonError::internal(format!("io: {e}"))
    }
}

pub type DResult<T> = std::result::Result<T, DaemonError>;
