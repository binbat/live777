use anyhow::{Error, anyhow};
use http::header;
use reqwest::header::HeaderMap;
use tracing::{error, trace};

use api::request::Cascade;

use crate::store::Server;

pub async fn cascade_push(
    public: String,
    client: reqwest::Client,
    server_src: Server,
    server_dst: Server,
    stream: String,
) -> Result<(), Error> {
    let mut headers = HeaderMap::new();
    headers.append(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let url = format!("{}{}", server_src.url, api::path::cascade(&stream));
    let body = serde_json::to_string(&Cascade {
        target_url: Some(format!(
            "{}{}",
            public,
            api::path::whip_with_node(&stream, &server_dst.alias)
        )),
        token: None,
        source_url: None,
    })
    .unwrap();
    trace!("{:?}", body);

    // The node's /api/cascade route sits behind liveion's auth middleware;
    // without this every issue 401s once the node configures auth.tokens.
    let mut req = client.post(url.clone()).headers(headers).body(body);
    if !server_src.token.is_empty() {
        req = req.bearer_auth(&server_src.token);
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

pub async fn session_delete(
    client: reqwest::Client,
    server: Server,
    stream: String,
    session: String,
) -> Result<(), Error> {
    let url = format!("{}{}", server.url, api::path::session(&stream, &session));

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
        source_url: Some(format!("{}{}", server_src.url, api::path::whep(&stream))),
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    use super::*;

    async fn mock_node() -> (String, oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (request_tx, request_rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            request_tx.send(request).unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        });
        (format!("http://{addr}"), request_rx)
    }

    #[tokio::test]
    async fn session_delete_encodes_stream_and_session() {
        let (url, request_rx) = mock_node().await;
        session_delete(
            reqwest::Client::new(),
            Server {
                url,
                ..Default::default()
            },
            "%63am1".to_string(),
            "s%1".to_string(),
        )
        .await
        .unwrap();
        let request = request_rx.await.unwrap();
        assert!(
            request.starts_with("DELETE /session/%2563am1/s%251 HTTP/1.1\r\n"),
            "unexpected request: {request}"
        );
    }

    #[tokio::test]
    async fn cascade_pull_encodes_api_and_source_urls() {
        let (url, request_rx) = mock_node().await;
        let server = Server {
            url: url.clone(),
            ..Default::default()
        };
        cascade_pull(
            reqwest::Client::new(),
            server.clone(),
            server,
            "%63am1".to_string(),
        )
        .await
        .unwrap();
        let request = request_rx.await.unwrap();
        assert!(
            request.starts_with("POST /api/cascade/%2563am1 HTTP/1.1\r\n"),
            "unexpected request: {request}"
        );
        assert!(
            request.contains(&format!("{url}/whep/%2563am1")),
            "unexpected request: {request}"
        );
    }
}
