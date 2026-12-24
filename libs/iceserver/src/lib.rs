#[cfg(feature = "cloudflare")]
pub mod cloudflare;

#[cfg(feature = "coturn")]
pub mod coturn;

use rtc::peer_connection::transport::RTCIceServer;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::str::FromStr;
use tracing::warn;
use webrtc::error::Error;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct IceServer {
    #[serde(default)]
    pub urls: Vec<String>,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub credential: String,
}

impl FromStr for IceServer {
    type Err = String;

    /// Parse one server spec: `<url>[,<username>[,<credential>]]`.
    ///
    /// An empty (or blank) string yields an entry without URLs, which
    /// [`to_rtc_ice_servers`] drops — this is how CLI flags express "no ICE
    /// servers" (host candidates only).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.is_empty() {
            return Ok(IceServer::default());
        }
        let mut parts = s.splitn(3, ',');
        let url = parts.next().unwrap_or_default().trim().to_string();
        let username = parts.next().unwrap_or_default().trim().to_string();
        let credential = parts.next().unwrap_or_default().trim().to_string();
        let server = IceServer {
            urls: vec![url],
            username,
            credential,
        };
        server
            .validate()
            .map_err(|e| format!("invalid ICE server '{s}': {e}"))?;
        Ok(server)
    }
}

impl IceServer {
    pub(crate) fn parse_url(&self, url_str: &str) -> webrtc::error::Result<rtc_ice::url::Url> {
        rtc_ice::url::Url::parse_url(url_str)
    }

    pub fn validate(&self) -> webrtc::error::Result<()> {
        self.urls()?;
        Ok(())
    }

    fn urls(&self) -> webrtc::error::Result<Vec<rtc_ice::url::Url>> {
        let mut urls = vec![];

        for url_str in &self.urls {
            let mut url = self.parse_url(url_str)?;
            if url.scheme == rtc_ice::url::SchemeType::Turn
                || url.scheme == rtc_ice::url::SchemeType::Turns
            {
                // https://www.w3.org/TR/webrtc/#set-the-configuration (step #11.3.2)
                if self.username.is_empty() || self.credential.is_empty() {
                    return Err(Error::ErrNoTurnCredentials);
                }
                url.username.clone_from(&self.username);
                url.password.clone_from(&self.credential);
            }

            urls.push(url);
        }

        Ok(urls)
    }

    /// Parse, validate, and normalize all URLs. Invalid URLs are logged and skipped.
    fn normalized_urls(&self) -> Vec<String> {
        let mut result = Vec::new();
        for url_str in &self.urls {
            if url_str.trim().is_empty() {
                warn!("ICE server: skipping empty URL");
                continue;
            }
            match self.parse_url(url_str) {
                Ok(url) => {
                    // Normalize to scheme:host:port format so the ICE agent
                    // receives a consistent address (e.g. stun:host:3478).
                    result.push(url.to_string());
                }
                Err(e) => {
                    warn!("ICE server: skipping invalid URL '{url_str}': {e}");
                }
            }
        }
        result
    }

    fn rtc_urls(&self) -> Vec<String> {
        self.normalized_urls()
            .into_iter()
            .filter(|url_str| match self.parse_url(url_str) {
                Ok(url) if ice_server_host_resolves_to_benchmarking_ip(&url) => {
                    warn!(
                        "ICE server: skipping URL '{url_str}' because host resolves to 198.18.0.0/15, likely a proxy/VPN fake-ip address"
                    );
                    false
                }
                _ => true,
            })
            .collect()
    }
}

fn ice_server_host_resolves_to_benchmarking_ip(url: &rtc_ice::url::Url) -> bool {
    match (url.host.as_str(), url.port).to_socket_addrs() {
        Ok(addrs) => {
            let addrs = addrs.collect::<Vec<_>>();
            !addrs.is_empty() && addrs.iter().all(|addr| is_benchmarking_ip(addr.ip()))
        }
        Err(_) => false,
    }
}

fn is_benchmarking_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_benchmarking_ipv4(ip),
        IpAddr::V6(_) => false,
    }
}

fn is_benchmarking_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)
}

impl From<IceServer> for RTCIceServer {
    fn from(val: IceServer) -> Self {
        let urls = val.rtc_urls();
        RTCIceServer::default()
            .with_urls(urls)
            .with_username(val.username)
            .with_credential(val.credential)
    }
}

pub fn format_iceserver(urls: Vec<String>, username: String, password: String) -> IceServer {
    IceServer {
        urls,
        username,
        credential: password,
    }
}

/// Convert configured ICE servers into runtime `RTCIceServer`s, dropping
/// entries without URLs (an entry with no URLs disables ICE gathering).
pub fn to_rtc_ice_servers(servers: Vec<IceServer>) -> Vec<RTCIceServer> {
    servers
        .into_iter()
        .filter(|server| !server.urls.is_empty())
        .map(Into::into)
        .collect()
}

// Shared `--ice-server` and `--ice-addr` CLI flags for the livetwo-based
// tools, meant to be flattened into a clap parser struct so every tool exposes
// the same flags with the same help text and defaults:
//
// ```ignore
// #[derive(clap::Parser)]
// struct Args {
//     #[command(flatten)]
//     ice: iceserver::IceServerArgs,
// }
// ```
//
// NOTE: this must stay a plain `//` comment — a doc comment on the struct
// would be picked up by clap and printed in the tool's `--help` output.
#[cfg(feature = "clap")]
#[derive(clap::Args)]
pub struct IceServerArgs {
    /// ICE server used for offer gathering, repeatable; format
    /// `<url>[,<username>[,<credential>]]`. Defaults to none — host
    /// candidates only (WHIP/WHEP endpoints advertise their own ICE servers
    /// via Link headers). Pass an empty string to explicitly disable ICE
    /// servers.
    #[arg(long = "ice-server", value_name = "SPEC")]
    pub ice_servers: Vec<IceServer>,

    /// Local bind address(es) for ICE host candidates, repeatable (or
    /// comma-separated); format `[udp://|tcp://](<ip>:<port>|auto)` (bare
    /// address or `auto` defaults to UDP). Examples: `udp://127.0.0.1:0`,
    /// `tcp://127.0.0.1:0`, `udp://auto`, `tcp://auto`. Defaults to `udp://auto`.
    #[arg(long = "ice-addr", value_name = "ADDR", value_parser = parse_ice_addr_arg)]
    pub ice_addrs: Vec<String>,
}

#[cfg(feature = "clap")]
fn parse_ice_addr_arg(raw: &str) -> Result<String, String> {
    api::webrtc::validate_webrtc_ice_client_addr_arg(raw).map(|()| raw.to_string())
}

#[cfg(feature = "clap")]
impl IceServerArgs {
    /// Convert the parsed specs into runtime `RTCIceServer`s. The list is
    /// empty by default (an empty spec `--ice-server ""` is dropped too), so
    /// this yields an empty list — host candidates only.
    pub fn to_rtc_ice_servers(&self) -> Vec<RTCIceServer> {
        to_rtc_ice_servers(self.ice_servers.clone())
    }

    /// Resolve `--ice-addr` entries into local UDP/TCP bind addresses.
    /// Defaults to `"udp://auto"` when no `--ice-addr` flag was passed.
    pub fn resolve_ice_addrs(&self) -> api::webrtc::IceClientAddrs {
        api::webrtc::resolve_webrtc_ice_client_addrs(&self.ice_addrs)
            .expect("ICE addresses validated by clap")
    }
}

pub fn link_header(ice_servers: Vec<IceServer>) -> Vec<String> {
    ice_servers
        .into_iter()
        .flat_map(|server| {
            let mut username = server.username;
            let mut credential = server.credential;
            if !username.is_empty() {
                username = string_encoder(&username);
                credential = string_encoder(&credential);
            }
            server.urls.into_iter().map(move |url| {
                let mut link = format!("<{url}>; rel=\"ice-server\"");
                if !username.is_empty() {
                    link = format!(
                        "{}; username=\"{}\"; credential=\"{}\"",
                        link, username, credential
                    );
                }
                link
            })
        })
        .collect()
}

fn string_encoder(s: &impl ToString) -> String {
    let s = serde_json::to_string(&s.to_string()).unwrap();
    s[1..s.len() - 1].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- validate() ---

    #[test]
    fn validate_stun_with_port() {
        let s = IceServer {
            urls: vec!["stun:stun.l.google.com:19302".into()],
            ..Default::default()
        };
        assert!(s.validate().is_ok());
    }

    #[test]
    fn validate_stun_without_port() {
        let s = IceServer {
            urls: vec!["stun:stun.22333.fun".into()],
            ..Default::default()
        };
        assert!(s.validate().is_ok());
    }

    #[test]
    fn validate_turn_with_credentials() {
        let s = IceServer {
            urls: vec!["turn:turn.example.com:3478".into()],
            username: "user".into(),
            credential: "pass".into(),
        };
        assert!(s.validate().is_ok());
    }

    #[test]
    fn validate_turn_without_credentials_fails() {
        let s = IceServer {
            urls: vec!["turn:turn.example.com:3478".into()],
            ..Default::default()
        };
        assert!(s.validate().is_err());
    }

    #[test]
    fn validate_invalid_scheme_fails() {
        let s = IceServer {
            urls: vec!["http:example.com".into()],
            ..Default::default()
        };
        assert!(s.validate().is_err());
    }

    #[test]
    fn validate_double_slash_fails() {
        let s = IceServer {
            urls: vec!["stun://stun.l.google.com:19302".into()],
            ..Default::default()
        };
        assert!(s.validate().is_err());
    }

    // --- Default ports ---

    #[test]
    fn stun_default_port_3478() {
        let urls = IceServer {
            urls: vec!["stun:stun.example.com".into()],
            ..Default::default()
        }
        .normalized_urls();
        assert_eq!(urls, vec!["stun:stun.example.com:3478"]);
    }

    #[test]
    fn turn_default_port_3478() {
        let urls = IceServer {
            urls: vec!["turn:turn.example.com".into()],
            username: "u".into(),
            credential: "c".into(),
        }
        .normalized_urls();
        assert_eq!(urls, vec!["turn:turn.example.com:3478?transport=udp"]);
    }

    #[test]
    fn stuns_default_port_5349() {
        let urls = IceServer {
            urls: vec!["stuns:stun.example.com".into()],
            ..Default::default()
        }
        .normalized_urls();
        assert_eq!(urls, vec!["stuns:stun.example.com:5349"]);
    }

    #[test]
    fn turns_default_port_5349() {
        let urls = IceServer {
            urls: vec!["turns:turn.example.com".into()],
            username: "u".into(),
            credential: "c".into(),
        }
        .normalized_urls();
        assert_eq!(urls, vec!["turns:turn.example.com:5349?transport=tcp"]);
    }

    // --- TURN transport query preservation ---

    #[test]
    fn turn_transport_udp_preserved() {
        let urls = IceServer {
            urls: vec!["turn:turn.example.com:3478?transport=udp".into()],
            username: "u".into(),
            credential: "c".into(),
        }
        .normalized_urls();
        assert_eq!(urls, vec!["turn:turn.example.com:3478?transport=udp"]);
    }

    #[test]
    fn turn_transport_tcp_preserved() {
        let urls = IceServer {
            urls: vec!["turn:turn.example.com:3478?transport=tcp".into()],
            username: "u".into(),
            credential: "c".into(),
        }
        .normalized_urls();
        assert_eq!(urls, vec!["turn:turn.example.com:3478?transport=tcp"]);
    }

    #[test]
    fn turns_transport_tcp_preserved() {
        let urls = IceServer {
            urls: vec!["turns:turn.example.com?transport=tcp".into()],
            username: "u".into(),
            credential: "c".into(),
        }
        .normalized_urls();
        assert_eq!(urls, vec!["turns:turn.example.com:5349?transport=tcp"]);
    }

    // --- IPv6 bracket preservation ---

    #[test]
    fn stun_ipv6_loopback() {
        let urls = IceServer {
            urls: vec!["stun:[::1]:3478".into()],
            ..Default::default()
        }
        .normalized_urls();
        assert_eq!(urls, vec!["stun:[::1]:3478"]);
    }

    #[test]
    fn turn_ipv6_global() {
        let urls = IceServer {
            urls: vec!["turn:[2001:db8::1]:3478?transport=udp".into()],
            username: "u".into(),
            credential: "c".into(),
        }
        .normalized_urls();
        assert_eq!(urls, vec!["turn:[2001:db8::1]:3478?transport=udp"]);
    }

    #[test]
    fn stun_ipv6_default_port() {
        let urls = IceServer {
            urls: vec!["stun:[::1]".into()],
            ..Default::default()
        }
        .normalized_urls();
        assert_eq!(urls, vec!["stun:[::1]:3478"]);
    }

    // --- Filter invalid URLs ---

    #[test]
    fn normalized_urls_skips_invalid() {
        let server = IceServer {
            urls: vec![
                "stun:stun.l.google.com:19302".into(),
                "stun://invalid.example.com".into(),
                "".into(),
                "stun:stun.22333.fun".into(),
            ],
            ..Default::default()
        };
        let urls = server.normalized_urls();
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0], "stun:stun.l.google.com:19302");
        assert_eq!(urls[1], "stun:stun.22333.fun:3478");
    }

    #[test]
    fn normalized_urls_skips_benchmarking_fake_ip() {
        let server = IceServer {
            urls: vec![
                "stun:198.18.0.19:19302".into(),
                "stun:stun.example.com:3478".into(),
            ],
            ..Default::default()
        };
        let urls = server.normalized_urls();
        assert_eq!(
            urls,
            vec!["stun:198.18.0.19:19302", "stun:stun.example.com:3478"]
        );
    }

    #[test]
    fn rtc_urls_skip_benchmarking_fake_ip() {
        let server = IceServer {
            urls: vec![
                "stun:198.18.0.19:19302".into(),
                "stun:203.0.113.1:3478".into(),
            ],
            ..Default::default()
        };
        let urls = server.rtc_urls();
        assert_eq!(urls, vec!["stun:203.0.113.1:3478"]);
    }

    #[test]
    fn empty_urls_produces_empty_result() {
        let server = IceServer {
            urls: vec![],
            ..Default::default()
        };
        assert!(server.normalized_urls().is_empty());
    }

    // --- Credential passthrough ---

    #[test]
    fn from_ice_server_preserves_credentials() {
        let server = IceServer {
            urls: vec!["turn:203.0.113.1:3478?transport=tcp".into()],
            username: "myuser".into(),
            credential: "mysecret".into(),
        };
        let rtc: RTCIceServer = server.into();
        assert_eq!(rtc.urls, vec!["turn:203.0.113.1:3478?transport=tcp"]);
        assert_eq!(rtc.username, "myuser");
        assert_eq!(rtc.credential, "mysecret");
    }

    #[test]
    fn from_ice_server_normalizes_urls() {
        let server = IceServer {
            urls: vec!["stun:203.0.113.1".into(), "stun:203.0.113.2:19302".into()],
            ..Default::default()
        };
        let rtc: RTCIceServer = server.into();
        assert_eq!(rtc.urls.len(), 2);
        assert_eq!(rtc.urls[0], "stun:203.0.113.1:3478");
        assert_eq!(rtc.urls[1], "stun:203.0.113.2:19302");
        assert!(rtc.username.is_empty());
        assert!(rtc.credential.is_empty());
    }

    // --- FromStr (CLI spec) ---

    #[test]
    fn from_str_plain_stun() {
        let server: IceServer = "stun:stun.l.google.com:19302".parse().unwrap();
        assert_eq!(server.urls, vec!["stun:stun.l.google.com:19302"]);
        assert!(server.username.is_empty());
        assert!(server.credential.is_empty());
    }

    #[test]
    fn from_str_turn_with_credentials() {
        let server: IceServer = "turn:turn.example.com:3478,user,pass".parse().unwrap();
        assert_eq!(server.urls, vec!["turn:turn.example.com:3478"]);
        assert_eq!(server.username, "user");
        assert_eq!(server.credential, "pass");
    }

    #[test]
    fn from_str_trims_all_fields() {
        let server: IceServer = " turn:turn.example.com:3478 , user , pass "
            .parse()
            .unwrap();
        assert_eq!(server.urls, vec!["turn:turn.example.com:3478"]);
        assert_eq!(server.username, "user");
        assert_eq!(server.credential, "pass");
    }

    #[test]
    fn from_str_turn_with_transport_query() {
        let server: IceServer = "turn:turn.example.com:3478?transport=tcp,user,pass"
            .parse()
            .unwrap();
        assert_eq!(
            server.urls,
            vec!["turn:turn.example.com:3478?transport=tcp"]
        );
        assert_eq!(server.username, "user");
        assert_eq!(server.credential, "pass");
    }

    #[test]
    fn from_str_empty_disables_ice_servers() {
        for input in ["", "  "] {
            let server: IceServer = input.parse().unwrap();
            assert!(server.urls.is_empty());
        }
    }

    #[test]
    fn from_str_turn_without_credentials_fails() {
        assert!("turn:turn.example.com:3478".parse::<IceServer>().is_err());
    }

    #[test]
    fn from_str_invalid_url_fails() {
        assert!("http:example.com".parse::<IceServer>().is_err());
    }

    #[test]
    fn to_rtc_ice_servers_drops_entries_without_urls() {
        let servers = vec![
            IceServer::default(),
            IceServer {
                urls: vec!["stun:203.0.113.1".into()],
                ..Default::default()
            },
        ];
        let rtc = to_rtc_ice_servers(servers);
        assert_eq!(rtc.len(), 1);
        assert_eq!(rtc[0].urls, vec!["stun:203.0.113.1:3478"]);
    }

    #[cfg(feature = "clap")]
    #[test]
    fn parse_ice_addr_arg_validates_entries() {
        for valid in [
            "auto",
            "udp://auto",
            "tcp://auto",
            "127.0.0.1:0",
            "udp://127.0.0.1:0",
            "tcp://[::1]:0",
            "udp://127.0.0.1:0,tcp://127.0.0.1:0",
        ] {
            assert_eq!(parse_ice_addr_arg(valid), Ok(valid.to_string()));
        }
        for invalid in [
            "",
            "  ",
            "http://127.0.0.1:0",
            "not-an-addr",
            "0.0.0.0:0",
            "udp://0.0.0.0:0",
            "tcp://[::]:0",
        ] {
            assert!(
                parse_ice_addr_arg(invalid).is_err(),
                "expected error for '{invalid}'"
            );
        }
    }

    #[cfg(feature = "clap")]
    #[test]
    fn ice_server_args_resolve_ice_addrs() {
        let default_args = IceServerArgs {
            ice_servers: Vec::new(),
            ice_addrs: Vec::new(),
        };
        let resolved_default = default_args.resolve_ice_addrs();
        assert!(!resolved_default.udp.is_empty());
        assert!(resolved_default.tcp.is_empty());

        let udp_args = IceServerArgs {
            ice_servers: Vec::new(),
            ice_addrs: vec!["udp://127.0.0.1:0".to_string()],
        };
        assert_eq!(
            udp_args.resolve_ice_addrs(),
            api::webrtc::IceClientAddrs::loopback_udp()
        );

        let tcp_args = IceServerArgs {
            ice_servers: Vec::new(),
            ice_addrs: vec!["tcp://127.0.0.1:0".to_string()],
        };
        assert_eq!(
            tcp_args.resolve_ice_addrs(),
            api::webrtc::IceClientAddrs::loopback_tcp()
        );

        let dual_args = IceServerArgs {
            ice_servers: Vec::new(),
            ice_addrs: vec![
                "udp://127.0.0.1:0".to_string(),
                "tcp://127.0.0.1:0".to_string(),
            ],
        };
        assert_eq!(
            dual_args.resolve_ice_addrs(),
            api::webrtc::IceClientAddrs {
                udp: vec!["127.0.0.1:0".parse().unwrap()],
                tcp: vec!["127.0.0.1:0".parse().unwrap()],
            }
        );
    }
}
