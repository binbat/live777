use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use axum::extract::Request;
use axum::response::{IntoResponse, Response};
use http::{HeaderValue, StatusCode, Uri, header};
use http_body_util::BodyExt;
use tracing::{Span, error, trace};

use api::recorder::{
    AckRecordingsRequest, AckRecordingsResponse, DeleteRecordingsRequest, DeleteRecordingsResponse,
    PullRecordingsRequest, PullRecordingsResponse, RecordStatusResponse, StartRecordRequest,
    StartRecordResponse,
};
use api::request::Cascade;
use api::response::{ServerInfo, Stream};

use crate::error::AppError;
use crate::node::NodeHandle;

#[derive(Debug)]
pub(crate) enum CascadeIssueError {
    /// The source node no longer owns the stream (`404 Not Found`). Once a hop
    /// was healthy, this represents normal teardown instead of a retryable
    /// failure.
    SourceStreamGone,
    Other(anyhow::Error),
}

impl std::fmt::Display for CascadeIssueError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceStreamGone => formatter.write_str("source stream no longer exists"),
            Self::Other(error) => std::fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for CascadeIssueError {}

#[derive(Debug)]
pub(crate) enum DeleteStreamOutcome {
    Deleted,
    Conflict(String),
}

pub(crate) enum ProbeStreamsOutcome {
    Ok(Vec<Stream>, Duration),
    InvalidBody(Duration, anyhow::Error),
    Unreachable(anyhow::Error),
}

#[derive(Clone)]
pub(crate) struct NodeClient {
    request_client: reqwest::Client,
    probe_client: reqwest::Client,
    stream_client: reqwest::Client,
}

impl NodeClient {
    pub(crate) fn new(request_client: reqwest::Client, probe_client: reqwest::Client) -> Self {
        let stream_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .unwrap();
        Self {
            request_client,
            probe_client,
            stream_client,
        }
    }

    pub(crate) fn with_stream_client(mut self, stream_client: reqwest::Client) -> Self {
        self.stream_client = stream_client;
        self
    }

    #[cfg(feature = "usage")]
    pub(crate) fn request_client(&self) -> &reqwest::Client {
        &self.request_client
    }

    pub(crate) async fn probe_streams(&self, node: &NodeHandle) -> ProbeStreamsOutcome {
        let start = Instant::now();
        let url = format!("{}{}", node.url, api::path::streams(""));
        let mut req = self.probe_client.get(url);
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(err) => return ProbeStreamsOutcome::Unreachable(err.into()),
        };
        let status = resp.status();
        let body = match resp.text().await {
            Ok(body) => body,
            Err(err) => return ProbeStreamsOutcome::Unreachable(err.into()),
        };
        let rtt = start.elapsed();
        if !status.is_success() {
            return ProbeStreamsOutcome::InvalidBody(
                rtt,
                anyhow!("node {} streams returned status {status}", node.alias),
            );
        }
        match serde_json::from_str::<Vec<Stream>>(&body) {
            Ok(streams) => ProbeStreamsOutcome::Ok(streams, rtt),
            Err(err) => ProbeStreamsOutcome::InvalidBody(rtt, err.into()),
        }
    }

    pub(crate) async fn fetch_streams(&self, node: &NodeHandle) -> Result<Vec<Stream>> {
        let url = format!("{}{}", node.url, api::path::streams(""));
        let mut req = self.request_client.get(url);
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!(
                "node {} streams returned status {}",
                node.alias,
                resp.status()
            ));
        }
        Ok(resp.json::<Vec<Stream>>().await?)
    }

    pub(crate) async fn probe_info(&self, node: &NodeHandle) -> Option<(ServerInfo, Duration)> {
        let start = Instant::now();
        let mut req = self
            .request_client
            .get(format!("{}{}", node.url, api::path::INFO));
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let info = resp.json::<ServerInfo>().await.ok()?;
        Some((info, start.elapsed()))
    }

    pub(crate) async fn create_stream(
        &self,
        node: &NodeHandle,
        stream: &str,
    ) -> crate::result::Result<()> {
        let mut req =
            self.request_client
                .post(format!("{}{}", node.url, api::path::streams(stream)));
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        let resp = req.send().await.map_err(|_| AppError::RequestProxyError)?;
        if resp.status().is_success() {
            return Ok(());
        }
        if resp.status() == StatusCode::CONFLICT {
            return Err(AppError::ResourceAlreadyExists);
        }
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let message = if body.is_empty() {
            format!("node {} create stream failed with {status}", node.alias)
        } else {
            body
        };
        Err(AppError::UpstreamError(status, message))
    }

    pub(crate) async fn delete_stream(
        &self,
        node: &NodeHandle,
        stream: &str,
    ) -> Result<DeleteStreamOutcome> {
        let mut req =
            self.request_client
                .delete(format!("{}{}", node.url, api::path::streams(stream)));
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        let resp = req.send().await?;
        if resp.status().is_success() || resp.status() == StatusCode::NOT_FOUND {
            return Ok(DeleteStreamOutcome::Deleted);
        }
        if resp.status() == StatusCode::CONFLICT {
            let body = resp.text().await.unwrap_or_default();
            return Ok(DeleteStreamOutcome::Conflict(body));
        }
        Err(anyhow!(
            "node {} delete stream returned status {}",
            node.alias,
            resp.status()
        ))
    }

    pub(crate) async fn delete_session(
        &self,
        node: &NodeHandle,
        stream: &str,
        session: &str,
    ) -> Result<()> {
        let mut req = self.request_client.delete(format!(
            "{}{}",
            node.url,
            api::path::session(stream, session)
        ));
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        let resp = req.send().await?;
        if resp.status().is_success() || resp.status() == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            error!(?status, body = %text, "cascade session delete failed");
            Err(anyhow!("http status {status}"))
        }
    }

    pub(crate) async fn issue_cascade_push(
        &self,
        src: &NodeHandle,
        dst_alias: &str,
        stream: &str,
        public_url: &str,
        proxy_token: Option<String>,
    ) -> std::result::Result<(), CascadeIssueError> {
        let url = format!("{}{}", src.url, api::path::cascade(stream));
        let payload = Cascade {
            target_url: Some(format!(
                "{}{}",
                public_url.trim_end_matches('/'),
                api::path::whip_with_node(stream, dst_alias)
            )),
            token: proxy_token,
            source_url: None,
        };
        trace!(
            stream,
            source = %src.alias,
            destination = dst_alias,
            "issuing cascade push"
        );
        let mut req = self.request_client.post(&url).json(&payload);
        if !src.token.is_empty() {
            req = req.bearer_auth(&src.token);
        }
        let resp = req
            .send()
            .await
            .map_err(|err| CascadeIssueError::Other(err.into()))?;
        if resp.status().is_success() {
            Ok(())
        } else if resp.status() == StatusCode::NOT_FOUND {
            Err(CascadeIssueError::SourceStreamGone)
        } else {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            error!(%url, %status, %body, "cascade push failed");
            Err(CascadeIssueError::Other(anyhow!("http status {status}")))
        }
    }

    pub(crate) async fn issue_cascade_pull(
        &self,
        src: &NodeHandle,
        dst: &NodeHandle,
        stream: &str,
    ) -> std::result::Result<(), CascadeIssueError> {
        let url = format!("{}{}", dst.url, api::path::cascade(stream));
        let payload = Cascade {
            source_url: Some(format!("{}{}", src.url, api::path::whep(stream))),
            token: Some(src.token.clone()),
            target_url: None,
        };
        trace!(
            stream,
            source = %src.alias,
            destination = %dst.alias,
            "issuing cascade pull"
        );
        let mut req = self.request_client.post(&url).json(&payload);
        if !dst.token.is_empty() {
            req = req.bearer_auth(&dst.token);
        }
        let resp = req
            .send()
            .await
            .map_err(|err| CascadeIssueError::Other(err.into()))?;
        if resp.status().is_success() {
            Ok(())
        } else {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            error!(%url, %status, %body, "cascade pull failed");
            Err(CascadeIssueError::Other(anyhow!("http status {status}")))
        }
    }

    pub(crate) async fn proxy_http(
        &self,
        node: &NodeHandle,
        mut req: Request,
    ) -> crate::result::Result<Response> {
        Span::current().record("target_addr", node.url.clone());
        retarget_request(&mut req, node)?;

        let (headers, body) = req.into_parts();
        let body = body
            .collect()
            .await
            .map_err(|_| AppError::BadRequest("failed to read request body".to_string()))?
            .to_bytes();
        let req: Request<axum::body::Bytes> = Request::from_parts(headers, body);
        let req = reqwest::Request::try_from(req)
            .map_err(|_| AppError::BadRequest("invalid proxy request".to_string()))?;

        let resp = self
            .request_client
            .execute(req)
            .await
            .map_err(|_| AppError::RequestProxyError)?;
        Ok(http::Response::from(resp).into_response())
    }

    pub(crate) async fn get_record_status(
        &self,
        node: &NodeHandle,
        stream: &str,
    ) -> Result<Option<RecordStatusResponse>> {
        let mut req = self
            .request_client
            .get(format!("{}{}", node.url, api::path::record(stream)));
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!(
                "record status request failed with {}",
                resp.status()
            ));
        }
        Ok(Some(resp.json::<RecordStatusResponse>().await?))
    }

    pub(crate) async fn start_record(
        &self,
        node: &NodeHandle,
        stream: &str,
        body: &StartRecordRequest,
    ) -> Result<std::result::Result<Option<StartRecordResponse>, (StatusCode, String)>> {
        let mut req = self
            .request_client
            .post(format!("{}{}", node.url, api::path::record(stream)))
            .json(body);
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let message = resp
                .text()
                .await
                .ok()
                .filter(|text| !text.trim().is_empty())
                .unwrap_or_else(|| format!("record start failed: {status}"));
            return Ok(Err((status, message)));
        }
        Ok(Ok(resp.json::<StartRecordResponse>().await.ok()))
    }

    pub(crate) async fn stop_record(&self, node: &NodeHandle, stream: &str) -> Result<bool> {
        let mut req =
            self.request_client
                .delete(format!("{}{}", node.url, api::path::record(stream)));
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        let resp = req.send().await?;
        Ok(resp.status().is_success())
    }

    pub(crate) async fn pull_recordings(
        &self,
        node: &NodeHandle,
        query: &PullRecordingsRequest,
    ) -> Result<PullRecordingsResponse> {
        let mut req = self
            .request_client
            .get(format!("{}{}", node.url, api::path::recordings()))
            .query(query);
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        let resp = req.send().await?;
        if resp.status() == StatusCode::NOT_IMPLEMENTED {
            return Ok(PullRecordingsResponse {
                sessions: Vec::new(),
                last_ts: None,
            });
        }
        if !resp.status().is_success() {
            return Err(anyhow!("record_sync pull failed with {}", resp.status()));
        }
        Ok(resp.json::<PullRecordingsResponse>().await?)
    }

    pub(crate) async fn ack_recordings(
        &self,
        node: &NodeHandle,
        body: &AckRecordingsRequest,
    ) -> Result<StatusCode> {
        let mut req = self
            .request_client
            .patch(format!("{}{}", node.url, api::path::recordings_ack()))
            .json(body);
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        Ok(req.send().await?.status())
    }

    pub(crate) async fn ack_recordings_full(
        &self,
        node: &NodeHandle,
        body: &AckRecordingsRequest,
    ) -> Result<AckRecordingsResponse> {
        let mut req = self
            .request_client
            .patch(format!("{}{}", node.url, api::path::recordings_ack()))
            .json(body);
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        let resp = req.send().await?;
        if resp.status() == StatusCode::NOT_IMPLEMENTED {
            return Ok(AckRecordingsResponse { acked: 0 });
        }
        if !resp.status().is_success() {
            return Err(anyhow!("recordings ack failed with {}", resp.status()));
        }
        Ok(resp.json::<AckRecordingsResponse>().await?)
    }

    pub(crate) async fn delete_recordings(
        &self,
        node: &NodeHandle,
        body: &DeleteRecordingsRequest,
    ) -> Result<StatusCode> {
        let mut req = self
            .request_client
            .delete(format!("{}{}", node.url, api::path::recordings_delete()))
            .json(body);
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        Ok(req.send().await?.status())
    }

    pub(crate) async fn delete_recordings_full(
        &self,
        node: &NodeHandle,
        body: &DeleteRecordingsRequest,
    ) -> Result<DeleteRecordingsResponse> {
        let mut req = self
            .request_client
            .delete(format!("{}{}", node.url, api::path::recordings_delete()))
            .json(body);
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        let resp = req.send().await?;
        if resp.status() == StatusCode::NOT_IMPLEMENTED {
            return Ok(DeleteRecordingsResponse {
                deleted: 0,
                removed_dirs: 0,
            });
        }
        if !resp.status().is_success() {
            return Err(anyhow!("recordings delete failed with {}", resp.status()));
        }
        Ok(resp.json::<DeleteRecordingsResponse>().await?)
    }

    pub(crate) async fn cable_inject(
        &self,
        node: &NodeHandle,
        stream: &str,
        label: &str,
        session: Option<&str>,
        body: &api::request::CableMessageInject,
    ) -> crate::result::Result<
        std::result::Result<api::response::CableMessageInjected, (StatusCode, String)>,
    > {
        let mut req = self
            .request_client
            .post(format!(
                "{}{}",
                node.url,
                api::path::stream_cable_messages(stream, label)
            ))
            .json(body);
        if let Some(session) = session {
            req = req.query(&[("session", session)]);
        }
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        let resp = req.send().await.map_err(|_| AppError::RequestProxyError)?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Ok(Err((status, text)));
        }
        let injected = resp
            .json::<api::response::CableMessageInjected>()
            .await
            .map_err(|err| AppError::InternalServerError(err.into()))?;
        Ok(Ok(injected))
    }

    pub(crate) async fn cable_messages_sse(
        &self,
        node: &NodeHandle,
        stream: &str,
        label: &str,
    ) -> crate::result::Result<reqwest::Response> {
        let mut req = self.stream_client.get(format!(
            "{}{}",
            node.url,
            api::path::stream_cable_messages(stream, label)
        ));
        if !node.token.is_empty() {
            req = req.bearer_auth(&node.token);
        }
        req.send().await.map_err(|_| AppError::RequestProxyError)
    }
}

pub(crate) fn retarget_request(
    req: &mut Request,
    target: &NodeHandle,
) -> crate::result::Result<()> {
    let path = req.uri().path();
    let path_query = req
        .uri()
        .path_and_query()
        .map(|v| v.as_str())
        .unwrap_or(path);
    let uri = format!("{}{}", target.url.trim_end_matches('/'), path_query);
    *req.uri_mut() =
        Uri::try_from(uri).map_err(|_| AppError::BadRequest("invalid target URI".to_string()))?;
    // Strip incoming Host belonging to Liveman / reverse proxy so reqwest
    // derives Host from the rewritten node URI.
    req.headers_mut().remove(header::HOST);
    req.headers_mut().remove(header::AUTHORIZATION);
    if !target.token.is_empty() {
        req.headers_mut().insert(
            &header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", target.token))?,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::{Json, Router, http::StatusCode, routing::post};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::config::UpdateMode;
    use crate::node::NodeKind;

    fn node(alias: &str, url: String) -> NodeHandle {
        NodeHandle {
            alias: alias.into(),
            token: "node-token".into(),
            url,
            kind: NodeKind::Static,
            mode: UpdateMode::Sse,
            pub_max: u16::MAX,
            sub_max: u16::MAX,
            online: true,
        }
    }

    #[test]
    fn retargeting_removes_original_virtual_host_and_replaces_auth() {
        let mut request = Request::builder()
            .uri("https://meet.example/whip/stream-1?nodes=media-cd")
            .header(header::HOST, "meet.example")
            .header(header::AUTHORIZATION, "Bearer browser-token")
            .body(axum::body::Body::empty())
            .unwrap();
        let target = node("media", "https://media-cd.example:10443/live777".into());

        retarget_request(&mut request, &target).unwrap();

        assert_eq!(
            request.uri(),
            "https://media-cd.example:10443/live777/whip/stream-1?nodes=media-cd"
        );
        assert!(!request.headers().contains_key(header::HOST));
        assert_eq!(
            request.headers().get(header::AUTHORIZATION).unwrap(),
            "Bearer node-token"
        );
    }

    #[tokio::test]
    async fn delete_session_and_cascade_pull_encode_segments() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}");
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            tx.send(String::from_utf8_lossy(&buf[..n]).into_owned())
                .unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        });

        let client = NodeClient::new(reqwest::Client::new(), reqwest::Client::new());
        let handle = node("src", url);
        client
            .delete_session(&handle, "%63am1", "s%1")
            .await
            .unwrap();
        let request = rx.await.unwrap();
        assert!(
            request.starts_with("DELETE /session/%2563am1/s%251 HTTP/1.1\r\n"),
            "unexpected request: {request}"
        );
    }

    #[tokio::test]
    async fn push_classifies_source_http_outcomes_and_trims_public_url() {
        use std::sync::{Arc, Mutex};

        let captured = Arc::new(Mutex::new(None::<String>));
        let captured_route = captured.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new()
            .route(
                "/api/cascade/{stream}",
                post(move |Json(payload): Json<Cascade>| {
                    let captured = captured_route.clone();
                    async move {
                        *captured.lock().unwrap() = payload.target_url;
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .fallback(|| async { StatusCode::NOT_FOUND });
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let client = NodeClient::new(reqwest::Client::new(), reqwest::Client::new());
        let src = node("source", format!("http://{addr}"));
        client
            .issue_cascade_push(
                &src,
                "destination",
                "%63am1",
                "https://ice.example:10443/liveman/",
                Some("jwt".into()),
            )
            .await
            .unwrap();
        assert_eq!(
            captured.lock().unwrap().as_deref(),
            Some("https://ice.example:10443/liveman/api/whip/destination/%2563am1")
        );

        let missing_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let missing_addr = missing_listener.local_addr().unwrap();
        let missing_router = Router::new().fallback(|| async { StatusCode::NOT_FOUND });
        tokio::spawn(async move {
            axum::serve(missing_listener, missing_router).await.unwrap();
        });
        let missing_src = node("missing-src", format!("http://{missing_addr}"));
        let gone = client
            .issue_cascade_push(&missing_src, "destination", "room", "http://liveman", None)
            .await;
        assert!(matches!(gone, Err(CascadeIssueError::SourceStreamGone)));
    }
}
