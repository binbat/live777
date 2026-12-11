use axum::{
    Json,
    response::{IntoResponse, Response},
};
use http::StatusCode;
use serde::Serialize;

#[derive(Serialize)]
struct ErrorBody {
    code: &'static str,
    message: String,
}

#[derive(Debug)]
pub enum AppError {
    UnknownNode,
    NodeUnhealthy,
    NoAvailableNode,
    RequestProxyError,
    ResourceNotFound,
    ResourceAlreadyExists,
    InternalServerError(anyhow::Error),
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            AppError::InternalServerError(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                err.to_string(),
            ),
            AppError::RequestProxyError => (
                StatusCode::BAD_GATEWAY,
                "upstream_unavailable",
                "upstream node request failed".to_string(),
            ),
            AppError::UnknownNode => (
                StatusCode::NOT_FOUND,
                "unknown_node",
                "requested media node does not exist".to_string(),
            ),
            AppError::NodeUnhealthy => (
                StatusCode::SERVICE_UNAVAILABLE,
                "node_unhealthy",
                "requested media node is unhealthy".to_string(),
            ),
            AppError::NoAvailableNode => (
                StatusCode::SERVICE_UNAVAILABLE,
                "no_available_node",
                "no available node".to_string(),
            ),
            AppError::ResourceNotFound => (
                StatusCode::NOT_FOUND,
                "resource_not_found",
                "resource not exists".to_string(),
            ),
            AppError::ResourceAlreadyExists => (
                StatusCode::CONFLICT,
                "resource_already_exists",
                "resource already exists".to_string(),
            ),
        };
        (status, Json(ErrorBody { code, message })).into_response()
    }
}

impl<E> From<E> for AppError
where
    E: Into<anyhow::Error>,
{
    fn from(err: E) -> Self {
        AppError::InternalServerError(err.into())
    }
}
