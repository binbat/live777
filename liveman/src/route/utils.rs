use anyhow::{Error, anyhow};
use http::header;
use reqwest::header::HeaderMap;
use tracing::{error, trace};

use api::request::Cascade;

use crate::store::Server;

#[derive(Debug)]
pub enum CascadeIssueError {
    /// The source node no longer owns the stream. Once a hop was healthy,
    /// this is normal meeting teardown rather than a retryable failure.
    SourceStreamGone,
    Other(Error),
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

pub async fn cascade_push(
    public: String,
    proxy_token: Option<String>,
    client: reqwest::Client,
    server_src: Server,
    server_dst: Server,
    stream: String,
) -> Result<(), CascadeIssueError> {
    let mut headers = HeaderMap::new();
    headers.append(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let url = format!("{}{}", server_src.url, api::path::cascade(&stream));
    let body = serde_json::to_string(&Cascade {
        target_url: Some(format!(
            "{}{}",
            public,
            api::path::whip_with_node(&stream, &server_dst.alias)
        )),
        token: proxy_token,
        source_url: None,
    })
    .unwrap();
    trace!(stream, source = %server_src.alias, destination = %server_dst.alias, "issuing cascade push");

    // The node's /api/cascade route sits behind liveion's auth middleware;
    // without this every issue 401s once the node configures auth.tokens.
    let mut req = client.post(url.clone()).headers(headers).body(body);
    if !server_src.token.is_empty() {
        req = req.bearer_auth(&server_src.token);
    }
    let response = req
        .send()
        .await
        .map_err(|error| CascadeIssueError::Other(error.into()))?;

    if response.status().is_success() {
        Ok(())
    } else if response.status() == reqwest::StatusCode::NOT_FOUND {
        Err(CascadeIssueError::SourceStreamGone)
    } else {
        error!(
            "url: {:?}, [{:?}], response: {:?}",
            url,
            response.status(),
            response
                .text()
                .await
                .map_err(|error| CascadeIssueError::Other(error.into()))?
        );
        Err(CascadeIssueError::Other(anyhow!("http status not success")))
    }
}

pub async fn session_delete(
    client: reqwest::Client,
    server: Server,
    stream: String,
    session: String,
) -> Result<(), Error> {
    let url = format!("{}/session/{}/{}", server.url, stream, session);

    let mut req = client.delete(url);
    if !server.token.is_empty() {
        req = req.bearer_auth(&server.token);
    }
    let response = req.send().await?;

    if response.status().is_success() {
        Ok(())
    } else {
        error!("{:?} {:?}", response.status(), response.text().await?);
        Err(anyhow!("http status not success"))
    }
}
pub async fn cascade_pull(
    client: reqwest::Client,
    server_src: Server,
    server_dst: Server,
    stream: String,
) -> Result<(), Error> {
    let mut headers = HeaderMap::new();
    headers.append(header::CONTENT_TYPE, "application/json".parse().unwrap());

    let url = format!("{}{}", server_dst.url, api::path::cascade(&stream));

    let body = serde_json::to_string(&Cascade {
        source_url: Some(format!("{}/whep/{}", server_src.url, stream)),
        token: Some(server_src.token.clone()),
        target_url: None,
    })
    .unwrap();

    trace!("cascade pull request: {:?}", body);

    // The POST goes to the destination node (its token authorizes the call);
    // the source node's token travels in the body for the WHEP leg itself.
    let mut req = client.post(url.clone()).headers(headers).body(body);
    if !server_dst.token.is_empty() {
        req = req.bearer_auth(&server_dst.token);
    }
    let response = req.send().await?;

    if response.status().is_success() {
        Ok(())
    } else {
        error!(
            "url: {:?}, [{:?}], response: {:?}",
            url,
            response.status(),
            response.text().await?
        );
        Err(anyhow!("http status not success"))
    }
}

#[cfg(test)]
mod tests {
    use axum::{Router, http::StatusCode};
    use tokio::net::TcpListener;

    use super::*;

    async fn source_responding(status: StatusCode) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().fallback(move || async move { status });
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Server {
            alias: "source".to_string(),
            url: format!("http://{address}"),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn push_classifies_source_http_outcomes() {
        let destination = Server {
            alias: "destination".to_string(),
            ..Default::default()
        };

        let gone = cascade_push(
            "http://liveman".to_string(),
            None,
            reqwest::Client::new(),
            source_responding(StatusCode::NOT_FOUND).await,
            destination.clone(),
            "camera".to_string(),
        )
        .await;
        assert!(matches!(gone, Err(CascadeIssueError::SourceStreamGone)));

        let failed = cascade_push(
            "http://liveman".to_string(),
            None,
            reqwest::Client::new(),
            source_responding(StatusCode::INTERNAL_SERVER_ERROR).await,
            destination.clone(),
            "camera".to_string(),
        )
        .await;
        assert!(matches!(failed, Err(CascadeIssueError::Other(_))));

        let accepted = cascade_push(
            "http://liveman".to_string(),
            None,
            reqwest::Client::new(),
            source_responding(StatusCode::NO_CONTENT).await,
            destination,
            "camera".to_string(),
        )
        .await;
        assert!(accepted.is_ok());
    }
}
