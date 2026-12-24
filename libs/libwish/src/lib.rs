use anyhow::Result;
use reqwest::{
    Body, Method, Response, StatusCode,
    header::{self, HeaderMap, HeaderValue},
};
use std::str::FromStr;
use std::time::Duration;
use url::Url;
use webrtc::peer_connection::{RTCIceServer, RTCSessionDescription};

mod endpoint;

pub use endpoint::{parse_whep_url, parse_whip_url, redact_url};

/// Default overall per-request timeout. Bounded so a peer that accepts the
/// connection but never answers cannot wedge callers (e.g. a WHEP source's
/// reconnect loop or `stop()`). The budget stays above liveion's default
/// on-demand source start wait (`on_demand_start_timeout_ms`, default 10
/// s): a WHIP/WHEP subscribe against a cold on-demand stream is
/// legitimately held that long before the answer arrives, so a tighter
/// timeout would fail healthy pulls. Callers talking to a potentially
/// colder upstream (e.g. chained on-demand WHEP pulls) raise this via
/// [`Client::with_timeout`].
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct Client {
    pub url: String,
    pub session_url: Option<String>,
    pub default_headers: HeaderMap,
    /// Overall per-request timeout; see [`DEFAULT_REQUEST_TIMEOUT`].
    pub timeout: Duration,
    /// Deferred error from endpoint URL/token normalization, surfaced on the
    /// first async call (`wish` / `remove_resource`) so `Client::new`/`build`
    /// remain infallible while never leaking credentials or dropping auth.
    endpoint_error: Option<String>,
}

impl Client {
    /// Build the `Authorization: Bearer <token>` header map for a token.
    ///
    /// Returns an error instead of panicking when the token contains
    /// characters that are invalid in a header value (e.g. control
    /// characters) — a malformed token is a configuration error, and a
    /// panic here would kill the caller's task silently.
    pub fn get_auth_header_map(token: Option<String>) -> Result<Option<HeaderMap>> {
        let mut header_map = HeaderMap::new();
        if let Some(auth_token) = token {
            header_map.insert(
                header::AUTHORIZATION,
                format!("Bearer {auth_token}").parse()?,
            );
            Ok(Some(header_map))
        } else {
            Ok(None)
        }
    }

    /// Build an `Authorization` header map from a verbatim header value.
    /// Same error contract as [`Self::get_auth_header_map`].
    pub fn get_authorization_header_map(
        authorization: Option<String>,
    ) -> Result<Option<HeaderMap>> {
        let Some(authorization) = authorization else {
            return Ok(None);
        };
        let mut header_map = HeaderMap::new();
        header_map.insert(header::AUTHORIZATION, authorization.parse()?);
        Ok(Some(header_map))
    }

    pub fn new(url: String, default_headers: Option<HeaderMap>) -> Self {
        let (url, default_headers, endpoint_error) =
            normalize_endpoint(url, default_headers.unwrap_or_default());
        Client {
            url,
            session_url: None,
            default_headers,
            timeout: DEFAULT_REQUEST_TIMEOUT,
            endpoint_error,
        }
    }

    pub fn build(
        url: String,
        session_url: Option<String>,
        default_headers: Option<HeaderMap>,
    ) -> Self {
        let (url, default_headers, mut endpoint_error) =
            normalize_endpoint(url, default_headers.unwrap_or_default());
        let (session_url, default_headers) = match session_url {
            Some(s_url) => {
                let (norm_s_url, headers, s_err) = normalize_endpoint(s_url, default_headers);
                if endpoint_error.is_none() {
                    endpoint_error = s_err;
                }
                (Some(norm_s_url), headers)
            }
            None => (None, default_headers),
        };
        Client {
            url,
            session_url,
            default_headers,
            timeout: DEFAULT_REQUEST_TIMEOUT,
            endpoint_error,
        }
    }

    /// Override the overall per-request timeout (see
    /// [`DEFAULT_REQUEST_TIMEOUT`] for why the default is 30 s).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Return the effective `Authorization` header value (caller-supplied or
    /// extracted from userinfo during `whep(s)`/`whip(s)` URL normalization).
    pub fn authorization_header(&self) -> Option<String> {
        self.default_headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    }

    pub async fn wish(
        &mut self,
        sdp: String,
    ) -> Result<(RTCSessionDescription, Vec<RTCIceServer>)> {
        if let Some(err) = &self.endpoint_error {
            anyhow::bail!("{err}");
        }
        let mut header_map = self.default_headers.clone();
        header_map.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str("application/sdp")?,
        );
        let response = request(self.url.clone(), "POST", header_map, sdp, self.timeout).await?;
        if response.status() != StatusCode::CREATED {
            return Err(anyhow::anyhow!(get_response_error(response).await));
        }
        let session_url = response
            .headers()
            .get(header::LOCATION)
            .ok_or_else(|| anyhow::anyhow!("Response missing location header"))?
            .to_str()?
            .to_owned();
        let mut url = Url::parse(self.url.as_str())?;
        match Url::parse(session_url.as_str()) {
            Ok(url) => {
                self.session_url = Some(url.into());
            }
            Err(_) => {
                url.set_path(session_url.as_str());
                self.session_url = Some(url.into());
            }
        }
        let ice_servers = Self::parse_ide_servers(&response)?;
        let sdp =
            RTCSessionDescription::answer(String::from_utf8(response.bytes().await?.to_vec())?)?;
        Ok((sdp, ice_servers))
    }

    fn parse_ide_servers(response: &Response) -> Result<Vec<RTCIceServer>> {
        let links = response.headers().get_all(header::LINK);
        let mut ice_servers = vec![];
        for link in links {
            let mut link = link.to_str()?.to_owned();
            link = link.replacen(':', "://", 1);
            let link_header = parse_link_header::parse_with_rel(&link)?;
            for (rel, mut link) in link_header {
                if &rel != "ice-server" {
                    continue;
                }

                ice_servers.push(
                    RTCIceServer::default()
                        .with_urls(vec![link.raw_uri.to_string().replacen("://", ":", 1)])
                        .with_username(link.params.remove("username").unwrap_or("".to_owned()))
                        .with_credential(link.params.remove("credential").unwrap_or("".to_owned())),
                )
            }
        }
        Ok(ice_servers)
    }

    pub async fn remove_resource(&self) -> Result<()> {
        if let Some(err) = &self.endpoint_error {
            anyhow::bail!("{err}");
        }
        let session_url = self
            .session_url
            .clone()
            .ok_or(anyhow::anyhow!("there is no resource url"))?;
        let header_map = self.default_headers.clone();
        let response = request(session_url, "DELETE", header_map, "", self.timeout).await?;
        if response.status() != StatusCode::NO_CONTENT {
            Err(anyhow::anyhow!(get_response_error(response).await))
        } else {
            Ok(())
        }
    }
}

async fn get_response_error(response: Response) -> String {
    format!(
        "[HTTP] {}\n==> Body BEGIN\n{}\n==> Body END",
        response.status(),
        response.text().await.unwrap(),
    )
}

/// Map a `whep(s)://` / `whip(s)://` endpoint URL onto the `http(s)://` URL
/// reqwest can POST to; any other URL (already `http(s)://`, or an
/// unsupported scheme that must fail at request time) passes through
/// unchanged. A Bearer token carried as userinfo (`whep://token@host/…`)
/// moves into the `Authorization` header unless the caller already supplied
/// one. Malformed endpoint URLs are redacted immediately and their error is
/// deferred until the first request, so credentials never leak through `self.url`
/// or downstream request-error logs.
fn normalize_endpoint(url: String, mut headers: HeaderMap) -> (String, HeaderMap, Option<String>) {
    let parse = match url.split_once("://") {
        Some((scheme, _))
            if scheme.eq_ignore_ascii_case("whep") || scheme.eq_ignore_ascii_case("wheps") =>
        {
            parse_whep_url
        }
        Some((scheme, _))
            if scheme.eq_ignore_ascii_case("whip") || scheme.eq_ignore_ascii_case("whips") =>
        {
            parse_whip_url
        }
        _ => return (url, headers, None),
    };
    match parse(&url) {
        Ok((http_url, token)) => {
            if let Some(token) = token
                && !headers.contains_key(header::AUTHORIZATION)
            {
                match HeaderValue::from_str(&format!("Bearer {token}")) {
                    Ok(value) => {
                        headers.insert(header::AUTHORIZATION, value);
                    }
                    Err(_) => {
                        return (
                            http_url,
                            headers,
                            Some("invalid Bearer token in endpoint URL".to_string()),
                        );
                    }
                }
            }
            (http_url, headers, None)
        }
        Err(err) => (redact_url(&url), headers, Some(err.to_string())),
    }
}

async fn request<T: Into<Body>>(
    url: String,
    method: &str,
    headers: HeaderMap,
    body: T,
    timeout: Duration,
) -> Result<Response> {
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .build()?;
    client
        .request(Method::from_str(method)?, url)
        .headers(headers)
        .body(body)
        .send()
        .await
        .map_err(|e| e.into())
}

#[cfg(test)]
mod tests {
    use http::header;
    use http::response::Builder;
    use reqwest::Response;

    use crate::{Client, normalize_endpoint};

    #[test]
    fn test_from_http_response() {
        let response = Builder::new()
            .header(header::LINK, r#"<stun:stun.22333.fun>; rel="ice-server""#)
            .header(header::LINK, r#"<stun:stun.l.google.com:19302>; rel="ice-server""#)
            .header(header::LINK, r#"<turn:turn.22333.fun>; rel="ice-server"; username="live777_username"; credential="live777_password""#)
            .body("")
            .unwrap();
        let response = Response::from(response);

        let ice_servers = Client::parse_ide_servers(&response).unwrap();
        assert_eq!(ice_servers.len(), 3);
        assert_eq!(
            ice_servers.first().unwrap().urls.first().unwrap(),
            "stun:stun.22333.fun"
        );
        assert_eq!(
            ice_servers.get(1).unwrap().urls.first().unwrap(),
            "stun:stun.l.google.com:19302"
        );

        assert_eq!(
            ice_servers.get(2).unwrap().urls.first().unwrap(),
            "turn:turn.22333.fun"
        );
        assert_eq!(ice_servers.get(2).unwrap().username, "live777_username");
        assert_eq!(ice_servers.get(2).unwrap().credential, "live777_password");
    }

    #[test]
    fn normalize_maps_endpoint_schemes() {
        let (url, _, err) = normalize_endpoint(
            "whep://example.com:7777/whep/cam1".to_string(),
            Default::default(),
        );
        assert!(err.is_none());
        assert_eq!(url, "http://example.com:7777/whep/cam1");
        let (url, _, err) = normalize_endpoint(
            "whips://example.com/whip/cam1".to_string(),
            Default::default(),
        );
        assert!(err.is_none());
        assert_eq!(url, "https://example.com/whip/cam1");
    }

    #[test]
    fn normalize_passes_through_http_and_unknown_schemes() {
        let (url, _, err) = normalize_endpoint(
            "http://example.com:7777/whep/cam1".to_string(),
            Default::default(),
        );
        assert!(err.is_none());
        assert_eq!(url, "http://example.com:7777/whep/cam1");
        let (url, _, err) = normalize_endpoint(
            "https://example.com/whip/cam1".to_string(),
            Default::default(),
        );
        assert!(err.is_none());
        assert_eq!(url, "https://example.com/whip/cam1");
    }

    #[test]
    fn normalize_moves_userinfo_token_into_authorization_header() {
        let (url, headers, err) = normalize_endpoint(
            "whep://secret@example.com/whep/cam1".to_string(),
            Default::default(),
        );
        assert!(err.is_none());
        assert_eq!(url, "http://example.com/whep/cam1");
        assert_eq!(headers.get(header::AUTHORIZATION).unwrap(), "Bearer secret");
    }

    #[test]
    fn normalize_keeps_caller_supplied_authorization() {
        let mut headers = http::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer caller".parse().unwrap());
        let (url, headers, err) =
            normalize_endpoint("whep://secret@example.com/whep/cam1".to_string(), headers);
        assert!(err.is_none());
        assert_eq!(url, "http://example.com/whep/cam1");
        assert_eq!(headers.get(header::AUTHORIZATION).unwrap(), "Bearer caller");
    }

    fn poll_immediate<F: std::future::Future>(fut: F) -> F::Output {
        use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        const VTABLE: RawWakerVTable =
            RawWakerVTable::new(|p| RawWaker::new(p, &VTABLE), |_| {}, |_| {}, |_| {});
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        let fut = std::pin::pin!(fut);
        match fut.poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("expected immediate Poll::Ready"),
        }
    }

    #[test]
    fn normalize_rejects_password_and_redacts_url() {
        let mut client = Client::new("whep://user:s3cret@example.com/whep/cam1".to_string(), None);
        assert!(!client.url.contains("s3cret"));
        assert!(!client.url.contains("user"));
        let err = poll_immediate(client.wish(String::new())).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("password"), "unexpected error: {msg}");
        assert!(!msg.contains("s3cret"), "error leaked password: {msg}");
    }

    #[test]
    fn normalize_rejects_invalid_header_token() {
        let mut client = Client::new(
            "whep://s3cret%0Avalue@example.com/whep/cam1".to_string(),
            None,
        );
        assert!(!client.default_headers.contains_key(header::AUTHORIZATION));
        let err = poll_immediate(client.wish(String::new())).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("invalid Bearer token"),
            "unexpected error: {msg}"
        );
        assert!(!msg.contains("s3cret"), "error leaked token: {msg}");
    }

    #[test]
    fn build_normalizes_and_redacts_session_url() {
        let client = Client::build(
            "http://example.com/whep/cam1".to_string(),
            Some("whep://secret@example.com/session/1".to_string()),
            None,
        );
        assert_eq!(
            client.session_url.as_deref(),
            Some("http://example.com/session/1")
        );
        assert_eq!(
            client.default_headers.get(header::AUTHORIZATION).unwrap(),
            "Bearer secret"
        );

        let client = Client::build(
            "http://example.com/whep/cam1".to_string(),
            Some("whep://user:s3cret@example.com/session/1".to_string()),
            None,
        );
        let session_url = client.session_url.as_deref().unwrap();
        assert!(
            !session_url.contains("s3cret"),
            "session_url leaked: {session_url}"
        );
        assert!(
            !session_url.contains("user"),
            "session_url leaked: {session_url}"
        );
        let err = poll_immediate(client.remove_resource()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("password"), "unexpected error: {msg}");
        assert!(!msg.contains("s3cret"), "error leaked password: {msg}");
    }

    #[test]
    fn authorization_header_reflects_normalized_or_caller_header() {
        let client = Client::new("whip://s3cret@example.com/whip/cam1".to_string(), None);
        assert_eq!(
            client.authorization_header().as_deref(),
            Some("Bearer s3cret")
        );

        let mut headers = http::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer caller".parse().unwrap());
        let client = Client::new(
            "whip://s3cret@example.com/whip/cam1".to_string(),
            Some(headers),
        );
        assert_eq!(
            client.authorization_header().as_deref(),
            Some("Bearer caller")
        );

        let client = Client::new("http://example.com/whip/cam1".to_string(), None);
        assert_eq!(client.authorization_header(), None);
    }
}
