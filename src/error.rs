use std::fmt;

use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::security::SecurityError;

pub type Result<T> = std::result::Result<T, GatewayError>;

#[derive(Debug)]
pub enum GatewayError {
    BadRequest(String),
    Forbidden(String),
    NotFound(String),
    BadGateway(String),
    GatewayTimeout(String),
    ServiceUnavailable(String),
    Internal(String),
}

impl GatewayError {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::BadGateway(_) => StatusCode::BAD_GATEWAY,
            Self::GatewayTimeout(_) => StatusCode::GATEWAY_TIMEOUT,
            Self::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadRequest(message)
            | Self::Forbidden(message)
            | Self::NotFound(message)
            | Self::BadGateway(message)
            | Self::GatewayTimeout(message)
            | Self::ServiceUnavailable(message)
            | Self::Internal(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for GatewayError {}

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = format!("{}\n", self);
        (
            status,
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            body,
        )
            .into_response()
    }
}

impl From<SecurityError> for GatewayError {
    fn from(value: SecurityError) -> Self {
        GatewayError::Forbidden(value.to_string())
    }
}

impl From<crate::security::ssrf::SsrfError> for GatewayError {
    fn from(value: crate::security::ssrf::SsrfError) -> Self {
        GatewayError::Forbidden(value.to_string())
    }
}

impl From<std::io::Error> for GatewayError {
    fn from(value: std::io::Error) -> Self {
        GatewayError::BadGateway(format!("upstream I/O error: {value}"))
    }
}

impl From<crate::gateway::connector::ConnectError> for GatewayError {
    fn from(value: crate::gateway::connector::ConnectError) -> Self {
        use crate::gateway::connector::ConnectError;
        match &value {
            ConnectError::NotAuthorized(_)
            | ConnectError::BlockedAddress { .. }
            | ConnectError::NoAddresses { .. } => GatewayError::Forbidden(value.to_string()),
            ConnectError::Timeout => GatewayError::GatewayTimeout(value.to_string()),
            _ => GatewayError::BadGateway(value.to_string()),
        }
    }
}
