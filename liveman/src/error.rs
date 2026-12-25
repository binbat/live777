use axum::response::{IntoResponse, Response};
use http::StatusCode;

#[derive(Debug)]
pub enum AppError {
    UnknownNode,
    NodeUnhealthy,
    NoAvailableNode,
    RequestProxyError,
    BadRequest(String),
    ResourceNotFound,
    Forbidden,
    ResourceAlreadyExists,
    UpstreamError(StatusCode, String),
    InternalServerError(anyhow::Error),
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        match self {
            AppError::InternalServerError(err) => {
                (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response()
            }
            AppError::RequestProxyError => (
                StatusCode::BAD_GATEWAY,
                "upstream node request failed".to_string(),
            )
                .into_response(),
            AppError::UnknownNode => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "requested media node does not exist".to_string(),
            )
                .into_response(),
            AppError::NodeUnhealthy => (
                StatusCode::BAD_GATEWAY,
                "requested media node is unhealthy".to_string(),
            )
                .into_response(),
            AppError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg).into_response(),
            AppError::NoAvailableNode => (
                StatusCode::SERVICE_UNAVAILABLE,
                "no available node".to_string(),
            )
                .into_response(),
            AppError::ResourceNotFound => {
                (StatusCode::NOT_FOUND, "resource not exists".to_string()).into_response()
            }
            AppError::Forbidden => (StatusCode::FORBIDDEN, "Don't permission").into_response(),
            AppError::ResourceAlreadyExists => {
                (StatusCode::CONFLICT, "resource already exists".to_string()).into_response()
            }
            AppError::UpstreamError(status, body) => (status, body).into_response(),
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use http::header;
    use http_body_util::BodyExt;

    async fn unpack(err: AppError) -> (StatusCode, String, String) {
        let response = err.into_response();
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        (status, content_type, text)
    }

    #[tokio::test]
    async fn app_error_variants_return_plain_text_and_distinct_statuses() {
        let cases = [
            (
                AppError::BadRequest("bad input".to_string()),
                StatusCode::BAD_REQUEST,
                "bad input",
            ),
            (
                AppError::UnknownNode,
                StatusCode::UNPROCESSABLE_ENTITY,
                "requested media node does not exist",
            ),
            (
                AppError::NodeUnhealthy,
                StatusCode::BAD_GATEWAY,
                "requested media node is unhealthy",
            ),
            (
                AppError::RequestProxyError,
                StatusCode::BAD_GATEWAY,
                "upstream node request failed",
            ),
            (
                AppError::NoAvailableNode,
                StatusCode::SERVICE_UNAVAILABLE,
                "no available node",
            ),
            (
                AppError::ResourceNotFound,
                StatusCode::NOT_FOUND,
                "resource not exists",
            ),
            (
                AppError::Forbidden,
                StatusCode::FORBIDDEN,
                "Don't permission",
            ),
            (
                AppError::ResourceAlreadyExists,
                StatusCode::CONFLICT,
                "resource already exists",
            ),
            (
                AppError::UpstreamError(StatusCode::TOO_MANY_REQUESTS, "rate limited".to_string()),
                StatusCode::TOO_MANY_REQUESTS,
                "rate limited",
            ),
            (
                AppError::InternalServerError(anyhow::anyhow!("db boom")),
                StatusCode::INTERNAL_SERVER_ERROR,
                "db boom",
            ),
        ];

        for (error, expected_status, expected_body) in cases {
            let (status, content_type, body) = unpack(error).await;
            assert_eq!(status, expected_status);
            assert!(
                content_type.starts_with("text/plain"),
                "expected text/plain content-type for {expected_status}, got {content_type}"
            );
            assert_eq!(body, expected_body);
        }
    }
}
